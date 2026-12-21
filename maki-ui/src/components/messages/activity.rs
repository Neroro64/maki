use std::collections::HashSet;

use ratatui::text::Line;

use super::{DisplayMessage, DisplayRole, MessagesPanel, Segment, SegmentCache, notice_style};
use crate::markdown::EXPAND_HINT;

pub(crate) const TRANSCRIPT_MINIMAL: &str = "Transcript: minimal";
pub(crate) const TRANSCRIPT_FULL: &str = "Transcript: full";
pub(crate) const TRANSCRIPT_COMPACT: &str = "Transcript: compact";
const RECENT_ACTIVITY: usize = 2;
const COLLAPSE_HINT: &str = "click to collapse";

#[derive(Default)]
pub(super) enum Fold {
    #[default]
    Visible,
    Header(usize),
    Hidden(usize),
}

impl Fold {
    pub fn hidden(&self) -> bool {
        matches!(self, Self::Hidden(_))
    }
}

#[derive(PartialEq)]
enum Detail {
    Full,
    Compact,
    Minimal,
}

pub(super) struct ActivityFolds {
    detail: Detail,
    expanded: HashSet<usize>,
    live: Option<(bool, bool)>,
    thinking: Fold,
}

impl MessagesPanel {
    pub(crate) fn cycle_transcript(&mut self) -> &'static str {
        self.activity.reset();
        let (detail, status) = match self.activity.detail {
            Detail::Full => (Detail::Compact, TRANSCRIPT_COMPACT),
            Detail::Compact => (Detail::Minimal, TRANSCRIPT_MINIMAL),
            Detail::Minimal => (Detail::Full, TRANSCRIPT_FULL),
        };
        self.activity.detail = detail;
        status
    }
}

impl ActivityFolds {
    pub fn new(collapse: bool) -> Self {
        Self {
            detail: if collapse {
                Detail::Compact
            } else {
                Detail::Full
            },
            expanded: HashSet::new(),
            live: None,
            thinking: Fold::Visible,
        }
    }

    pub fn expand(&mut self, turn: usize) {
        if self.expanded.insert(turn) {
            self.live = None;
        }
    }

    pub fn toggle(&mut self, turn: usize) {
        if !self.expanded.remove(&turn) {
            self.expanded.insert(turn);
        }
        self.live = None;
    }

    pub fn reset(&mut self) {
        self.expanded.clear();
        self.live = None;
        self.thinking = Fold::Visible;
    }

    pub fn refresh(
        &mut self,
        cache: &mut SegmentCache,
        messages: &[DisplayMessage],
        built: usize,
        thinking: bool,
        text: bool,
    ) {
        let built = if self.live.is_none() { 0 } else { built };
        if built == messages.len() && self.live == Some((thinking, text)) {
            return;
        }
        self.live = Some((thinking, text));
        self.thinking = Fold::Visible;
        if self.detail == Detail::Full && built != 0 {
            return;
        }
        let start = messages[..built]
            .iter()
            .rposition(|msg| msg.role == DisplayRole::User)
            .unwrap_or(built);
        for (turn, msg) in messages.iter().enumerate().skip(start) {
            if msg.role == DisplayRole::User {
                self.apply_turn(cache, messages, turn);
            }
        }
    }

    fn apply_turn(&mut self, cache: &mut SegmentCache, messages: &[DisplayMessage], turn: usize) {
        let start = turn + 1;
        let end = messages[start..]
            .iter()
            .position(|msg| msg.role == DisplayRole::User)
            .map_or(messages.len(), |offset| start + offset);
        let (thinking, text) = self
            .live
            .filter(|_| end == messages.len())
            .unwrap_or_default();
        let mut answer_pending = !thinking && !text;
        let keep = match self.detail {
            Detail::Full => usize::MAX,
            Detail::Compact => RECENT_ACTIVITY,
            Detail::Minimal => 0,
        };
        let expanded = self.expanded.contains(&turn);
        let mut steps = usize::from(thinking);
        let mut first = None;
        for index in (start..end).rev() {
            let msg = &messages[index];
            let step = match msg.role {
                DisplayRole::Thinking | DisplayRole::Tool(_) => true,
                DisplayRole::Progress => self.detail == Detail::Minimal,
                DisplayRole::Assistant => self.detail == Detail::Minimal && !answer_pending,
                _ => continue,
            };
            answer_pending =
                answer_pending && msg.role == DisplayRole::Assistant && !msg.images.is_empty();
            let segments = cache.message_segments(index);
            if matches!(segments[0].fold, Fold::Header(_)) {
                segments[0].set_lines(vec![Line::default()]);
            }
            let older = step && steps >= keep;
            if older {
                first = Some(index);
            }
            steps += usize::from(step);
            for segment in segments {
                segment.fold = if older && !expanded {
                    Fold::Hidden(turn)
                } else {
                    Fold::Visible
                };
            }
        }
        if let Some(index) = first {
            self.header(&mut cache.message_segments(index)[0], turn, steps - keep);
        }
        if thinking && self.detail == Detail::Minimal {
            self.thinking = if first.is_none() {
                Fold::Header(turn)
            } else if expanded {
                Fold::Visible
            } else {
                Fold::Hidden(turn)
            };
        }
    }

    fn header(&self, header: &mut Segment, turn: usize, count: usize) {
        let (mark, hint) = if self.expanded.contains(&turn) {
            ("▾", COLLAPSE_HINT)
        } else {
            ("▸", EXPAND_HINT)
        };
        let earlier = if self.detail == Detail::Compact {
            "earlier "
        } else {
            ""
        };
        let noun = if count == 1 { "step" } else { "steps" };
        header.fold = Fold::Header(turn);
        header.set_lines(vec![Line::styled(
            format!("{mark} {count} {earlier}{noun} · {hint}"),
            notice_style().text_style,
        )]);
    }

    pub fn hides_thinking(&self) -> bool {
        match self.thinking {
            Fold::Visible => false,
            Fold::Header(turn) => !self.expanded.contains(&turn),
            Fold::Hidden(_) => true,
        }
    }

    pub fn live_header(&self, cache: &mut SegmentCache, start: usize) {
        if let Fold::Header(turn) = self.thinking {
            self.header(&mut cache.segments_mut()[start], turn, 1);
        }
    }
}
