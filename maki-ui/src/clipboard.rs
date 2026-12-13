use std::sync::Arc;
use std::thread;

use crate::terminal::{self, ClipboardRoute};
use arboard::Clipboard;
#[cfg(target_os = "linux")]
use arboard::{GetExtLinux, LinuxClipboardKind, SetExtLinux};
use tokio::sync::oneshot::{self, Receiver};

pub(crate) enum CopyResult {
    Copied,
    Noop,
}

/// Reads the PRIMARY selection, the one middle-click pastes. Only Linux has
/// one, and on Wayland only when the compositor offers it. Blocks until the
/// app owning the selection answers, so never call it on the UI thread.
#[cfg(target_os = "linux")]
pub(crate) fn read_primary_selection() -> Option<String> {
    let mut clipboard = Clipboard::new().ok()?;
    let text = clipboard
        .get()
        .clipboard(LinuxClipboardKind::Primary)
        .text()
        .ok()?;
    (!text.is_empty()).then_some(text)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn read_primary_selection() -> Option<String> {
    None
}

/// Blocks, so never call it on the UI thread.
pub(crate) fn read_text() -> Option<String> {
    let text = Clipboard::new().ok()?.get_text().ok()?;
    (!text.is_empty()).then_some(text)
}

/// A native write and the text it carried, handed back for the OSC 52
/// fallback, which writes to the terminal and so stays on the UI thread.
pub(crate) type CopyReply = (String, Result<(), String>);

#[cfg(test)]
const NATIVE_UNAVAILABLE: &str = "native clipboard unavailable";

type NativeCopy = dyn Fn(&str) -> Result<(), String> + Send + Sync;

pub(crate) struct ClipboardState {
    native: Arc<NativeCopy>,
    route: ClipboardRoute,
}

impl ClipboardState {
    pub(crate) fn new() -> Self {
        Self {
            native: Arc::new(copy_native),
            route: terminal::caps().clipboard,
        }
    }

    /// Copies through the terminal alone, so a test never writes to the
    /// desktop's clipboard.
    #[cfg(test)]
    pub(crate) fn terminal_only() -> Self {
        Self {
            native: Arc::new(|_| Err(NATIVE_UNAVAILABLE.into())),
            route: ClipboardRoute::NativeElseOsc52,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_native(
        route: ClipboardRoute,
        native: impl Fn(&str) -> Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            native: Arc::new(native),
            route,
        }
    }

    /// A clipboard owner may be slow or hung, so the native write gets its own
    /// thread, as the reads do. The text goes with it and comes back out.
    pub(crate) fn start_copy(&self, text: String) -> Receiver<CopyReply> {
        let (tx, rx) = oneshot::channel();
        let native = Arc::clone(&self.native);
        thread::spawn(move || {
            let result = native(&text);
            let _ = tx.send((text, result));
        });
        rx
    }

    pub(crate) fn finish_copy(
        &self,
        text: &str,
        native: Result<(), String>,
    ) -> Result<CopyResult, String> {
        Self::copy_text_impl(text, self.route, native, terminal::copy_to_clipboard)
    }

    fn copy_text_impl<G>(
        text: &str,
        route: ClipboardRoute,
        native_result: Result<(), String>,
        osc52: G,
    ) -> Result<CopyResult, String>
    where
        G: FnOnce(&str) -> Result<(), String>,
    {
        if text.is_empty() {
            return Ok(CopyResult::Noop);
        }
        if native_result.is_ok() && route == ClipboardRoute::NativeElseOsc52 {
            return Ok(CopyResult::Copied);
        }
        match (native_result, osc52(text)) {
            (Ok(()), _) | (_, Ok(())) => Ok(CopyResult::Copied),
            (Err(native_err), Err(osc52_err)) => {
                Err(format!("native ({native_err}); osc52 ({osc52_err})"))
            }
        }
    }
}

fn copy_native(text: &str) -> Result<(), String> {
    let mut clipboard = Clipboard::new().map_err(|e| e.to_string())?;

    #[cfg(target_os = "linux")]
    {
        let primary = clipboard
            .set()
            .clipboard(LinuxClipboardKind::Primary)
            .text(text);
        let system = clipboard
            .set()
            .clipboard(LinuxClipboardKind::Clipboard)
            .text(text);
        match (primary, system) {
            (_, Ok(())) | (Ok(()), _) => Ok(()),
            (Err(p), Err(s)) => Err(format!("primary: {p}; clipboard: {s}")),
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        clipboard.set_text(text).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::ClipboardRoute::{NativeAndOsc52, NativeElseOsc52};
    use std::cell::Cell;
    use std::sync::Mutex;
    use std::time::Duration;
    use test_case::test_case;

    const COPY_TEXT: &str = "copied";
    const COPY_TIMEOUT: Duration = Duration::from_secs(30);
    const OFF_THREAD: &str = "the native write must run on its own thread";

    fn ok() -> Result<(), String> {
        Ok(())
    }

    fn failed() -> Result<(), String> {
        Err("failed".into())
    }

    #[test_case(NativeElseOsc52, ok(),     ok()     => (true, false) ; "native_success_skips_osc52")]
    #[test_case(NativeElseOsc52, failed(), ok()     => (true, true)  ; "native_failure_falls_back_to_osc52")]
    #[test_case(NativeAndOsc52,  ok(),     ok()     => (true, true)  ; "both_sends_osc52_after_native_success")]
    #[test_case(NativeAndOsc52,  ok(),     failed() => (true, true)  ; "both_native_success_survives_osc52_failure")]
    #[test_case(NativeAndOsc52,  failed(), ok()     => (true, true)  ; "both_osc52_success_survives_native_failure")]
    #[test_case(NativeAndOsc52,  failed(), failed() => (false, true) ; "both_fails_only_when_both_fail")]
    fn copy_backends(
        route: ClipboardRoute,
        native: Result<(), String>,
        osc52: Result<(), String>,
    ) -> (bool, bool) {
        let osc52_called = Cell::new(false);
        let result = ClipboardState::copy_text_impl("hello", route, native, |_| {
            osc52_called.set(true);
            osc52
        });
        (matches!(result, Ok(CopyResult::Copied)), osc52_called.get())
    }

    #[test]
    fn the_native_write_runs_off_the_calling_thread() {
        let caller = thread::current().id();
        let wrote_on = Arc::new(Mutex::new(None));
        let recorder = Arc::clone(&wrote_on);
        let clipboard = ClipboardState::with_native(NativeElseOsc52, move |_| {
            *recorder.lock().unwrap() = Some(thread::current().id());
            Ok(())
        });

        let (text, result) = maki_lua::test_support::wait_reply(
            clipboard.start_copy(COPY_TEXT.into()),
            COPY_TIMEOUT,
        )
        .expect(OFF_THREAD);

        assert_eq!(text, COPY_TEXT);
        assert!(result.is_ok());
        assert_ne!(*wrote_on.lock().unwrap(), Some(caller), "{OFF_THREAD}");
    }

    #[test_case(NativeElseOsc52 ; "native_else_osc52")]
    #[test_case(NativeAndOsc52  ; "native_and_osc52")]
    fn empty_text_is_noop_and_skips_both_backends(route: ClipboardRoute) {
        let osc52_called = Cell::new(false);
        let result = ClipboardState::copy_text_impl("", route, Ok(()), |_| {
            osc52_called.set(true);
            Ok(())
        });
        assert!(matches!(result, Ok(CopyResult::Noop)));
        assert!(!osc52_called.get(), "empty text must not reach a backend");
    }

    #[test]
    fn both_failing_composes_errors_with_native_first() {
        let result = ClipboardState::copy_text_impl(
            "hello",
            NativeElseOsc52,
            Err("no display".into()),
            |_| Err("stdout closed".into()),
        );
        let Err(msg) = result else {
            panic!("expected Err when both backends fail");
        };
        assert_eq!(msg, "native (no display); osc52 (stdout closed)");
    }

    #[test]
    fn whitespace_only_text_is_not_noop() {
        let osc52_called = Cell::new(false);
        let result = ClipboardState::copy_text_impl(
            "   \n\t",
            NativeElseOsc52,
            Err("no display".into()),
            |_| {
                osc52_called.set(true);
                Ok(())
            },
        );
        assert!(matches!(result, Ok(CopyResult::Copied)));
        assert!(
            osc52_called.get(),
            "whitespace-only text must still be copied"
        );
    }
}
