mod audio;
mod recognizer;

use std::sync::mpsc::{self, Receiver, Sender};

use color_eyre::Result;
use crossterm::event::{KeyCode, KeyEvent};
use futures::FutureExt;
use tokio::task::spawn_blocking;
use tokio_util::task::AbortOnDropHandle;

use super::{App, InputAt, InputWriter};
use crate::components::keybindings::key;
use crate::repaint::Dirty;

const NO_ANSWER: &str = "No answer to read aloud";
const MODEL_READY: &str = "English speech model ready. Press Ctrl+I to record.";
const DRAFT_CHANGED: &str = "Dictation cancelled: the input changed";
const RECORDING: &str = "[Recording: Ctrl+I stop, Esc cancel]";
const NEED_PROMPT: &str = "Dictation needs a chat prompt";

enum Request {
    Speak(String),
    Dictate(InputAt),
}

enum Stage {
    Speaking,
    Preparing,
    Recording,
    Transcribing,
}

enum Outcome {
    Spoken,
    Installed,
    Text(String),
}

pub(super) struct Speech {
    stage: Stage,
    draft: Option<InputAt>,
    stop: Sender<()>,
    updates: Receiver<Stage>,
    job: AbortOnDropHandle<Result<Outcome>>,
}

impl Speech {
    pub(super) fn label(&self) -> &'static str {
        match self.stage {
            Stage::Speaking => "[Speaking: Ctrl+L stop]",
            Stage::Preparing => "[Loading Whisper (32 MB): Esc cancel]",
            Stage::Recording => RECORDING,
            Stage::Transcribing => "[Transcribing: Esc cancel]",
        }
    }

    fn start(request: Request) -> Self {
        let (stop, rx) = mpsc::channel();
        let (tx, updates) = mpsc::channel();
        let (stage, draft, answer) = match request {
            Request::Speak(text) => (Stage::Speaking, None, Some(text)),
            Request::Dictate(at) => (Stage::Preparing, Some(at), None),
        };
        let job = AbortOnDropHandle::new(tokio::spawn(async move {
            if let Some(text) = answer {
                spawn_blocking(move || audio::speak(text, rx)).await??;
                return Ok(Outcome::Spoken);
            }
            let Some(model) = recognizer::model().await? else {
                return Ok(Outcome::Installed);
            };
            spawn_blocking(move || {
                let samples = audio::record(rx, || {
                    let _ = tx.send(Stage::Recording);
                })?;
                tx.send(Stage::Transcribing)?;
                recognizer::transcribe(model, &samples).map(Outcome::Text)
            })
            .await?
        }));
        Self {
            stage,
            draft,
            stop,
            updates,
            job,
        }
    }
}

impl App {
    pub(super) fn handle_speech_key(&mut self, event: KeyEvent) -> bool {
        let speak = key::SPEAK.matches(event);
        let dictate = key::DICTATE.matches(event);
        if let Some(speech) = &self.speech {
            if event.code == KeyCode::Esc
                || (speak && matches!(speech.stage, Stage::Speaking))
                || (dictate && matches!(speech.stage, Stage::Preparing))
            {
                self.cancel_speech();
            } else if dictate && matches!(speech.stage, Stage::Recording) {
                let _ = speech.stop.send(());
            } else {
                return speak || dictate;
            }
        } else if speak {
            let Some(answer) = self.active_chat().last_answer() else {
                self.flash(NO_ANSWER.into());
                return true;
            };
            self.speech = Some(Speech::start(Request::Speak(answer.to_owned())));
        } else if dictate {
            if self.input_focused() && !self.is_bash_input() {
                self.speech = Some(Speech::start(Request::Dictate(self.input_at())));
            } else {
                self.flash(NEED_PROMPT.into());
            }
        } else {
            return false;
        }
        true
    }

    pub(super) fn poll_speech(&mut self) -> Dirty {
        if let Some(draft) = self.speech.as_ref().and_then(|s| s.draft.as_ref())
            && (!self.input_focused() || *draft != self.input_at())
        {
            self.cancel_speech();
            self.flash(DRAFT_CHANGED.into());
            return Dirty::YES;
        }
        let Some(speech) = &mut self.speech else {
            return Dirty::NO;
        };
        let update = speech.updates.try_iter().last();
        let dirty = Dirty::from(update.is_some());
        if let Some(stage) = update {
            speech.stage = stage;
        }
        if self.typeahead.holding() {
            return dirty;
        }
        let Some(result) = (&mut speech.job).now_or_never() else {
            return dirty;
        };
        self.cancel_speech();
        match result {
            Ok(Ok(Outcome::Spoken)) => {}
            Ok(Ok(Outcome::Installed)) => self.flash(MODEL_READY.into()),
            Ok(Ok(Outcome::Text(text))) if text.is_empty() => {
                self.flash("No speech detected".into())
            }
            Ok(Ok(Outcome::Text(text))) => {
                self.input_box.handle_paste_with_spaces(&text);
                self.input_changed(InputWriter::Anyone);
            }
            Ok(Err(error)) => self.flash(format!("Speech: {error}")),
            Err(_) => self.flash("Speech worker stopped unexpectedly".into()),
        }
        Dirty::YES
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{self, Receiver, TryRecvError};

    use crossterm::event::KeyCode;
    use tokio::task::yield_now;
    use tokio_util::task::AbortOnDropHandle;

    use super::{DRAFT_CHANGED, NEED_PROMPT, NO_ANSWER, Outcome, RECORDING, Speech, Stage};
    use crate::app::tests::{app_with_subagent, press, test_app, type_text};
    use crate::app::{App, Msg};
    use crate::components::keybindings::key;
    use crate::repaint::Dirty;

    const TRANSCRIPT: &str = "a test";

    fn recording(app: &mut App) -> Receiver<()> {
        let (stop, receiver) = mpsc::channel();
        let (_, updates) = mpsc::channel();
        app.speech = Some(Speech {
            stage: Stage::Recording,
            draft: Some(app.input_at()),
            stop,
            updates,
            job: AbortOnDropHandle::new(tokio::spawn(async {
                Ok(Outcome::Text(TRANSCRIPT.into()))
            })),
        });
        receiver
    }

    #[tokio::test]
    async fn dictate_stops_and_inserts_into_draft_without_sending() {
        let mut app = test_app();
        type_text(&mut app, "write");
        let stop = recording(&mut app);
        assert_eq!(app.mode_label().0, RECORDING);
        assert!(app.update(Msg::Key(key::DICTATE.to_key_event())).is_empty());
        assert_eq!(stop.try_recv(), Ok(()));
        while app.speech.as_ref().is_some_and(|s| !s.job.is_finished()) {
            yield_now().await;
        }
        assert_eq!(app.poll_speech(), Dirty::YES);
        assert_eq!(app.input_box.buffer.value(), "write a test");
        assert!(app.speech.is_none());
    }

    #[tokio::test]
    async fn second_shortcut_cancels_before_microphone_access() {
        let mut app = test_app();
        let dictate = key::DICTATE.to_key_event();
        app.update(Msg::Key(dictate));
        assert!(matches!(
            app.speech.as_ref().map(|s| &s.stage),
            Some(Stage::Preparing)
        ));
        app.update(Msg::Key(dictate));
        assert!(app.speech.is_none());
    }

    #[tokio::test]
    async fn editing_during_recording_discards_result() {
        let mut app = test_app();
        let stop = recording(&mut app);
        type_text(&mut app, "changed");
        assert_eq!(app.poll_speech(), Dirty::YES);
        assert_eq!(stop.try_recv(), Err(TryRecvError::Disconnected));
        assert_eq!(app.status_bar.flash_text(), Some(DRAFT_CHANGED));
        assert_eq!(app.input_box.buffer.value(), "changed");
    }

    #[tokio::test]
    async fn escape_and_chat_switch_discard_recording() {
        let mut app = app_with_subagent();
        let stop = recording(&mut app);
        press(&mut app, KeyCode::Esc);
        assert_eq!(stop.try_recv(), Err(TryRecvError::Disconnected));
        let stop = recording(&mut app);
        app.set_active_chat(1);
        assert_eq!(stop.try_recv(), Err(TryRecvError::Disconnected));
        assert_eq!(app.poll_speech(), Dirty::NO);
    }

    #[test]
    fn shortcuts_respect_modal_and_shell_input() {
        let mut app = test_app();
        app.help_modal.toggle();
        app.update(Msg::Key(key::DICTATE.to_key_event()));
        assert!(app.speech.is_none());
        app.close_all_overlays();
        app.update(Msg::Key(key::SPEAK.to_key_event()));
        assert_eq!(app.status_bar.flash_text(), Some(NO_ANSWER));
        type_text(&mut app, "!pwd");
        app.update(Msg::Key(key::DICTATE.to_key_event()));
        assert_eq!(app.status_bar.flash_text(), Some(NEED_PROMPT));
    }
}
