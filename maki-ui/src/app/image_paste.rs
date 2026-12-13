use std::path::PathBuf;
use std::thread;

use crate::{clipboard, image};
use maki_agent::{ImageMediaType, ImageSource};
use tokio::sync::oneshot::error::TryRecvError;
use tokio::sync::oneshot::{self, Receiver};
use tokio::task::spawn_blocking;

use crate::repaint::Dirty;

use super::{App, Msg};

const IMAGE_NOT_SUPPORTED_MSG: &str = "Model does not support image input";
pub(super) const READING_CLIPBOARD_MSG: &str = "Reading clipboard...";
const IMAGE_ATTACHED_MSG: &str = "Image attached";
const NO_TEXT_NO_VISION_MSG: &str =
    "clipboard has no text, and the model does not support image input";

pub(crate) enum PastedContent {
    Images(Vec<ImageSource>),
    Text(String),
}

/// What a paste read off the UI thread hands back.
pub(crate) enum PasteRead {
    Content(PastedContent),
    /// The path a paste named is not a readable image: the text it came from
    /// goes into the input, and the error says why the image did not.
    UnreadableImage {
        text: String,
        error: String,
    },
}

/// Tries an image first for a vision model, keeping its error if text fails too.
fn pick_paste(
    vision: bool,
    read_image: impl FnOnce() -> Result<ImageSource, String>,
    read_text: impl FnOnce() -> Option<String>,
) -> Result<PastedContent, String> {
    let image = if vision {
        read_image()
    } else {
        Err(NO_TEXT_NO_VISION_MSG.into())
    };
    image
        .map(|source| PastedContent::Images(vec![source]))
        .or_else(|e| read_text().map(PastedContent::Text).ok_or(e))
}

/// Runs a blocking read on its own thread: a clipboard owner may be slow or
/// hung, and the UI thread must not wait on it, nor the blocking pool keep a
/// thread for a read that never returns.
pub(super) fn spawn_read<T: Send + 'static>(
    read: impl FnOnce() -> T + Send + 'static,
) -> Receiver<T> {
    let (tx, rx) = oneshot::channel();
    thread::spawn(move || {
        let _ = tx.send(read());
    });
    rx
}

/// A reader that died without an answer goes too, or a paste gated on the
/// list being empty would stay off for the rest of the session.
pub(super) fn take_ready<T>(receivers: &mut Vec<Receiver<T>>) -> Option<T> {
    let mut ready = None;
    receivers.retain_mut(|rx| {
        if ready.is_some() {
            return true;
        }
        match rx.try_recv() {
            Ok(value) => {
                ready = Some(value);
                false
            }
            Err(TryRecvError::Empty) => true,
            Err(TryRecvError::Closed) => false,
        }
    });
    ready
}

impl App {
    pub(super) fn start_file_image_paste(
        &mut self,
        paths: Vec<(PathBuf, ImageMediaType)>,
        text: &str,
    ) {
        if !self.state.model.supports_vision() {
            self.status_bar.flash(IMAGE_NOT_SUPPORTED_MSG.into());
            self.insert_paste_text(text);
            return;
        }
        self.status_bar.flash(match paths.as_slice() {
            [(path, _)] => format!("Reading {}...", path.display()),
            _ => format!("Reading {} images...", paths.len()),
        });
        let (tx, rx) = oneshot::channel();
        let text = text.to_owned();
        spawn_blocking(move || {
            let mut images = Vec::with_capacity(paths.len());
            for (path, media_type) in paths {
                match image::load_file_image(&path, media_type) {
                    Ok(source) => images.push(source),
                    Err(error) => {
                        let _ = tx.send(Ok(PasteRead::UnreadableImage { text, error }));
                        return;
                    }
                }
            }
            let _ = tx.send(Ok(PasteRead::Content(PastedContent::Images(images))));
        });
        self.paste_rx.push(rx);
    }

    /// We only get `Ctrl+V` or an empty paste when the terminal could not
    /// paste for us, so we read the clipboard ourselves.
    pub(super) fn start_clipboard_paste(&mut self) {
        let vision = self.state.model.supports_vision();
        self.paste_rx.push(spawn_read(move || {
            pick_paste(vision, image::load_clipboard_image, clipboard::read_text)
                .map(PasteRead::Content)
        }));
        self.status_bar.flash(READING_CLIPBOARD_MSG.into());
    }

    pub fn poll_paste(&mut self) -> Dirty {
        let mut dirty = Dirty::NO;
        while let Some(result) = take_ready(&mut self.paste_rx) {
            dirty = Dirty::YES;
            match result {
                Ok(PasteRead::Content(PastedContent::Text(text))) => {
                    self.status_bar.clear_flash();
                    let actions = self.update(Msg::Paste(text));
                    self.pending_actions.extend(actions);
                }
                Ok(PasteRead::Content(PastedContent::Images(images))) => {
                    if !self.state.model.supports_vision() {
                        self.status_bar.flash(IMAGE_NOT_SUPPORTED_MSG.into());
                    } else {
                        let flash = match images.len() {
                            1 => IMAGE_ATTACHED_MSG.to_owned(),
                            n => format!("{n} images attached"),
                        };
                        for source in images {
                            self.input_box.attach_image(source);
                        }
                        self.status_bar.flash(flash);
                    }
                }
                Ok(PasteRead::UnreadableImage { text, error }) => {
                    self.status_bar.flash(format!("Paste failed: {error}"));
                    self.insert_paste_text(&text);
                }
                Err(e) => self.status_bar.flash(format!("Paste failed: {e}")),
            }
        }
        dirty
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use test_case::test_case;

    use super::*;

    const IMAGE_ERR: &str = "no image";
    const TEXT: &str = "copied";

    #[derive(Debug, PartialEq)]
    enum Pasted {
        Image,
        Text,
        Error(String),
    }

    #[test_case(true,  true,  true  => Pasted::Image                              ; "vision_prefers_image")]
    #[test_case(true,  false, true  => Pasted::Text                               ; "vision_falls_back_to_text")]
    #[test_case(true,  false, false => Pasted::Error(IMAGE_ERR.into())            ; "vision_keeps_image_error")]
    #[test_case(false, true,  true  => Pasted::Text                               ; "text_model_takes_text")]
    #[test_case(false, true,  false => Pasted::Error(NO_TEXT_NO_VISION_MSG.into()) ; "text_model_says_why_image_failed")]
    fn pick_paste_falls_back(vision: bool, has_image: bool, has_text: bool) -> Pasted {
        let read_image = || {
            if has_image {
                Ok(ImageSource::new(ImageMediaType::Png, Arc::from("")))
            } else {
                Err(IMAGE_ERR.into())
            }
        };
        let read_text = || has_text.then(|| TEXT.into());
        match pick_paste(vision, read_image, read_text) {
            Ok(PastedContent::Images(_)) => Pasted::Image,
            Ok(PastedContent::Text(_)) => Pasted::Text,
            Err(e) => Pasted::Error(e),
        }
    }

    #[test]
    fn take_ready_drops_a_reader_that_died() {
        let (_, died) = oneshot::channel();
        let (answer, answered) = oneshot::channel();
        let (_reading, pending) = oneshot::channel();
        answer.send(TEXT).unwrap();
        let mut receivers = vec![died, answered, pending];

        assert_eq!(take_ready(&mut receivers), Some(TEXT));
        assert_eq!(take_ready(&mut receivers), None);
        assert_eq!(receivers.len(), 1);
    }
}
