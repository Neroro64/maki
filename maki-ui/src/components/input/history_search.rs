use std::mem;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};

use super::InputBox;
use crate::text_buffer::Prompt;
use crate::theme;

const SEARCH_PROMPT: &str = "bck-i-search: ";

/// The live `Ctrl+R` reverse search. The text it displaced lives in the
/// box's draft slot, where a history recall parks what it covers.
#[derive(Default)]
pub struct HistorySearch {
    query: String,
    cursor: usize,
    /// Matching indices in `InputHistory`, ordered newest-first (timestamp desc).
    matches: Vec<usize>,
    /// Current position in `matches`. `None` when `matches` is empty.
    hit: Option<usize>,
}

impl HistorySearch {
    fn matched_index(&self) -> Option<usize> {
        self.hit.and_then(|h| self.matches.get(h).copied())
    }
}

#[derive(Clone, Copy)]
enum Direction {
    Older,
    Newer,
}

/// What the app does with a key the search was given.
pub enum HistorySearchKey {
    Consumed,
    Accept,
    Abort,
    /// A Ctrl key with no meaning for the search, e.g. quit, so the user is
    /// never trapped in it. The app handles the key as it normally would.
    Passthrough,
    NotSearching,
}

impl InputBox {
    /// `true` when a `Ctrl+R` reverse search owns the keys.
    pub fn in_history_search(&self) -> bool {
        self.search.is_some()
    }

    /// Starts a reverse search. The composing text, its images and marks
    /// become what the search covers, in the draft slot, exactly as a history
    /// recall covers them: `Esc` gives them back, and an accepted match
    /// leaves them there for `Down` to return to. An empty pattern matches
    /// the newest entry at once, so one `Ctrl+R` lands on the last prompt.
    pub fn history_search_start(&mut self) {
        let images = mem::take(&mut self.pending_images);
        let covered = self.buffer.swap_prompt(Prompt::default());
        self.draft = Prompt {
            text: covered.text,
            marks: covered.marks,
            writers: covered.writers,
        };
        self.pending_images = images;
        self.history_index = None;
        self.search = Some(HistorySearch::default());
        self.search_update();
    }

    /// The hint drawn on the box's top border while searching. `None` outside
    /// a search.
    pub fn history_search_hint(&self) -> Option<Line<'static>> {
        let search = self.search.as_ref()?;
        let theme = theme::current();
        let position = search
            .hit
            .map(|hit| format!("{}/{}", hit + 1, search.matches.len()))
            .unwrap_or_else(|| "0/0".to_owned());
        Some(Line::from(vec![
            Span::styled(
                SEARCH_PROMPT,
                theme.input_placeholder.add_modifier(Modifier::BOLD),
            ),
            Span::styled(search.query.clone(), theme.foreground),
            Span::styled(format!(" {position}"), theme.input_placeholder),
        ]))
    }

    /// One key of the search. `Enter` accepts what is displayed, `Esc` and
    /// `Ctrl+G` abort back to the parked text, `Ctrl+R`/`Down` walk to the
    /// older match and `Up` to the newer; a Ctrl key with no meaning for
    /// the search is handed back.
    pub fn history_search_key(&mut self, key: KeyEvent) -> HistorySearchKey {
        use HistorySearchKey as K;
        let Some(search) = self.search.as_mut() else {
            return K::NotSearching;
        };
        let m = key.modifiers;
        let ctrl = m.contains(KeyModifiers::CONTROL) && !m.contains(KeyModifiers::ALT);
        let alt = m.contains(KeyModifiers::ALT) && !m.contains(KeyModifiers::CONTROL);
        let sup = m.contains(KeyModifiers::SUPER);
        match (key.code, ctrl) {
            (KeyCode::Enter, _) => K::Accept,
            (KeyCode::Esc, _) | (KeyCode::Char('g'), true) => K::Abort,
            (KeyCode::Char('r'), true) => {
                self.search_step(Direction::Older);
                K::Consumed
            }
            (KeyCode::Up, false) if !alt && !sup => {
                self.search_step(Direction::Newer);
                K::Consumed
            }
            (KeyCode::Down, false) if !alt && !sup => {
                self.search_step(Direction::Older);
                K::Consumed
            }
            (KeyCode::Char('h'), true) | (KeyCode::Backspace, _) => {
                if let Some((prev, _)) = search.query[..search.cursor].char_indices().next_back() {
                    search.query.remove(prev);
                    search.cursor = prev;
                    self.search_update();
                }
                K::Consumed
            }
            (KeyCode::Delete, _) => {
                if search.cursor < search.query.len() {
                    search.query.remove(search.cursor);
                    self.search_update();
                }
                K::Consumed
            }
            (KeyCode::Left, false) if !alt && !sup => {
                search.cursor = search.query[..search.cursor]
                    .char_indices()
                    .next_back()
                    .map_or(0, |(i, _)| i);
                K::Consumed
            }
            (KeyCode::Right, false) if !alt && !sup => {
                if let Some(ch) = search.query[search.cursor..].chars().next() {
                    search.cursor += ch.len_utf8();
                }
                K::Consumed
            }
            (KeyCode::Char(c), false) if !alt && !sup => {
                search.query.insert(search.cursor, c);
                search.cursor += c.len_utf8();
                self.search_update();
                K::Consumed
            }
            (_, true) => K::Passthrough,
            _ => K::Consumed,
        }
    }

    /// Accepts the displayed match as a plain history recall, so `Up`/`Down`
    /// keep walking from it and the covered draft stays put for `Down`.
    /// Nothing matched: the covered text comes back as the input.
    pub fn history_search_accept(&mut self) {
        let matched = self.search.take().and_then(|s| s.matched_index());
        match matched {
            Some(index) => {
                let entry = self.history_entry(index);
                self.buffer.swap_prompt(entry);
                self.history_index = Some(index);
                self.buffer.move_to_end();
            }
            None => self.history_search_abort(),
        }
    }

    /// Aborts the search: the draft the search covered goes back into the box
    /// the way a recall hands a draft back.
    pub fn history_search_abort(&mut self) {
        self.search = None;
        self.history_index = None;
        self.buffer.swap_prompt(mem::take(&mut self.draft));
        self.draft = Prompt::default();
    }

    /// Recomputes matching entries (newest-first, case-insensitive) and lands
    /// on the latest match, or clears the box if nothing matches.
    fn search_update(&mut self) {
        let Some(search) = self.search.as_mut() else {
            return;
        };
        let needle = search.query.to_lowercase();
        search.matches.clear();
        for i in (0..self.history.len()).rev() {
            if self
                .history
                .get(i)
                .is_some_and(|entry| needle.is_empty() || entry.to_lowercase().contains(&needle))
            {
                search.matches.push(i);
            }
        }
        search.hit = (!search.matches.is_empty()).then_some(0);
        self.display_current_match();
    }

    fn search_step(&mut self, dir: Direction) {
        let Some(search) = self.search.as_mut() else {
            return;
        };
        let Some(hit) = search.hit else {
            return;
        };
        let next = match dir {
            Direction::Older if hit + 1 < search.matches.len() => hit + 1,
            Direction::Newer if hit > 0 => hit - 1,
            _ => return,
        };
        search.hit = Some(next);
        self.display_current_match();
    }

    fn display_current_match(&mut self) {
        let matched = self.search.as_ref().and_then(HistorySearch::matched_index);
        match matched {
            Some(index) => {
                let entry = self.history_entry(index);
                self.buffer.swap_prompt(entry);
                self.buffer.move_to_end();
            }
            None => self.buffer.clear(),
        }
        self.follow_cursor = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::input::tests::{submit_text, type_text};
    use crate::components::key;
    use maki_storage::input_history::InputHistory;

    fn ctrl(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::CONTROL)
    }

    fn search_to(input: &mut InputBox, query: &str) {
        for c in query.chars() {
            input.history_search_key(key(KeyCode::Char(c)));
        }
    }

    #[test]
    fn history_search_start_shows_the_newest_entry() {
        let mut input = InputBox::new(InputHistory::default(), 20);
        submit_text(&mut input, "first");
        submit_text(&mut input, "second");
        type_text(&mut input, "draft");

        input.history_search_start();
        assert!(input.in_history_search());
        assert_eq!(input.buffer.value(), "second");
        assert_eq!(input.draft.text, "draft");

        input.history_search_key(ctrl(KeyCode::Char('r')));
        assert_eq!(input.buffer.value(), "first");
        input.history_search_key(ctrl(KeyCode::Char('r')));
        assert_eq!(input.buffer.value(), "first", "the oldest match holds");

        input.history_search_key(key(KeyCode::Up));
        assert_eq!(input.buffer.value(), "second");

        input.history_search_accept();
        assert!(!input.in_history_search());
        assert_eq!(input.buffer.value(), "second");
        assert_eq!(input.draft.text, "draft");
        input.history_down();
        assert_eq!(input.buffer.value(), "draft");
    }

    #[test]
    fn history_search_types_a_query_and_walks_matches_newest_first() {
        let mut input = InputBox::new(InputHistory::default(), 20);
        submit_text(&mut input, "abc defg oldest");
        submit_text(&mut input, "unrelated prompt");
        submit_text(&mut input, "ABC DEFG middle");
        submit_text(&mut input, "something about a");
        submit_text(&mut input, "prefix AbC dEfG latest");

        input.history_search_start();
        search_to(&mut input, "abc defg");
        assert_eq!(input.buffer.value(), "prefix AbC dEfG latest");

        input.history_search_key(key(KeyCode::Down));
        assert_eq!(input.buffer.value(), "ABC DEFG middle");

        input.history_search_key(key(KeyCode::Down));
        assert_eq!(input.buffer.value(), "abc defg oldest");

        input.history_search_key(key(KeyCode::Down));
        assert_eq!(input.buffer.value(), "abc defg oldest", "clamps at oldest");

        input.history_search_key(key(KeyCode::Up));
        assert_eq!(input.buffer.value(), "ABC DEFG middle");

        input.history_search_key(key(KeyCode::Up));
        assert_eq!(input.buffer.value(), "prefix AbC dEfG latest");

        input.history_search_key(key(KeyCode::Up));
        assert_eq!(
            input.buffer.value(),
            "prefix AbC dEfG latest",
            "clamps at newest"
        );

        input.history_search_key(ctrl(KeyCode::Char('r')));
        assert_eq!(input.buffer.value(), "ABC DEFG middle");
    }

    #[test]
    fn history_search_accepts_shifted_and_utf8_characters() {
        let mut input = InputBox::new(InputHistory::default(), 20);
        submit_text(&mut input, "café Hello?");
        submit_text(&mut input, "other");

        input.history_search_start();
        for c in "café ".chars() {
            input.history_search_key(key(KeyCode::Char(c)));
        }
        input.history_search_key(KeyEvent::new(KeyCode::Char('H'), KeyModifiers::SHIFT));
        for c in "ello".chars() {
            input.history_search_key(key(KeyCode::Char(c)));
        }
        input.history_search_key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::SHIFT));
        assert_eq!(input.buffer.value(), "café Hello?");

        input.history_search_key(key(KeyCode::Left));
        input.history_search_key(key(KeyCode::Delete));
        assert_eq!(input.buffer.value(), "café Hello?");

        for _ in 0..6 {
            input.history_search_key(key(KeyCode::Left));
        }
        input.history_search_key(key(KeyCode::Backspace));
        assert_eq!(input.buffer.value(), "");
    }

    #[test]
    fn history_search_editing_the_query_rematches_from_latest() {
        let mut input = InputBox::new(InputHistory::default(), 20);
        submit_text(&mut input, "alpha");
        submit_text(&mut input, "beta");

        input.history_search_start();
        search_to(&mut input, "alpha");
        assert_eq!(input.buffer.value(), "alpha");

        search_to(&mut input, "z");
        assert_eq!(input.buffer.value(), "", "no match clears the box");

        input.history_search_key(key(KeyCode::Backspace));
        assert_eq!(input.buffer.value(), "alpha", "deleting restores match");

        for _ in 0..5 {
            input.history_search_key(key(KeyCode::Backspace));
        }
        assert_eq!(
            input.buffer.value(),
            "beta",
            "empty query returns to latest entry"
        );

        search_to(&mut input, "gamma");
        assert_eq!(input.buffer.value(), "");
        assert!(matches!(
            input.history_search_key(ctrl(KeyCode::Char('g'))),
            HistorySearchKey::Abort
        ));
        input.history_search_abort();
        assert!(
            input.buffer.value().is_empty(),
            "abort with no draft empties the box"
        );
    }

    #[test]
    fn history_search_abort_gives_the_parked_text_back() {
        let mut input = InputBox::new(InputHistory::default(), 20);
        submit_text(&mut input, "older");
        type_text(&mut input, "work in progress");

        input.history_search_start();
        search_to(&mut input, "older");
        assert_eq!(input.buffer.value(), "older");
        input.history_search_abort();
        assert!(!input.in_history_search());
        assert_eq!(input.buffer.value(), "work in progress");

        input.history_search_start();
        search_to(&mut input, "older");
        assert!(matches!(
            input.history_search_key(ctrl(KeyCode::Char('g'))),
            HistorySearchKey::Abort
        ));
        input.history_search_abort();
        assert_eq!(input.buffer.value(), "work in progress");
    }

    #[test]
    fn history_search_lets_a_ctrl_key_that_is_not_its_own_pass_through() {
        let mut input = InputBox::new(InputHistory::default(), 20);
        submit_text(&mut input, "x");
        input.history_search_start();
        for code in [ctrl(KeyCode::Char('c')), ctrl(KeyCode::Char('d'))] {
            assert!(matches!(
                input.history_search_key(code),
                HistorySearchKey::Passthrough
            ));
        }
        assert!(matches!(
            input.history_search_key(key(KeyCode::Esc)),
            HistorySearchKey::Abort
        ));
    }

    #[test]
    fn history_search_hint_shows_the_query_and_position() {
        let mut input = InputBox::new(InputHistory::default(), 20);
        assert!(input.history_search_hint().is_none());
        submit_text(&mut input, "one");
        submit_text(&mut input, "two");
        submit_text(&mut input, "twenty");
        input.history_search_start();
        search_to(&mut input, "t");
        let render = |input: &InputBox| {
            input
                .history_search_hint()
                .unwrap()
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        };
        assert_eq!(render(&input), format!("{SEARCH_PROMPT}t 1/2"));
        input.history_search_key(key(KeyCode::Down));
        assert_eq!(render(&input), format!("{SEARCH_PROMPT}t 2/2"));
        search_to(&mut input, "zzz");
        assert_eq!(render(&input), format!("{SEARCH_PROMPT}tzzz 0/0"));
    }
}
