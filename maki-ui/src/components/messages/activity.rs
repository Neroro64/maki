use std::collections::HashSet;

use ratatui::text::Line;

use super::{DisplayMessage, DisplayRole, MessagesPanel, SegmentCache, notice_style};
use crate::markdown::EXPAND_HINT;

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

#[derive(Default)]
pub(super) struct ActivityFolds {
    expanded: HashSet<usize>,
    live: (bool, bool),
}

impl MessagesPanel {
    pub(super) fn toggle_activity(&mut self, turn: usize) {
        let Some(activity) = &mut self.activity else {
            return;
        };
        if !activity.expanded.remove(&turn) {
            activity.expanded.insert(turn);
        }
        let drawn = &self.messages[..self.cache.msg_count()];
        activity.apply_turn(&mut self.cache, drawn, turn);
    }
}

impl ActivityFolds {
    pub fn refresh(
        &mut self,
        cache: &mut SegmentCache,
        messages: &[DisplayMessage],
        built: usize,
        thinking: bool,
        text: bool,
    ) {
        if built == messages.len() && self.live == (thinking, text) {
            return;
        }
        self.live = (thinking, text);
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

    fn apply_turn(&self, cache: &mut SegmentCache, messages: &[DisplayMessage], turn: usize) {
        let start = turn + 1;
        let end = messages[start..]
            .iter()
            .position(|msg| msg.role == DisplayRole::User)
            .map_or(messages.len(), |offset| start + offset);
        let (thinking, text) = if end == messages.len() {
            self.live
        } else {
            (false, false)
        };
        let mut answer_pending = !thinking && !text;
        let mut remaining = RECENT_ACTIVITY - usize::from(thinking);
        let expanded = self.expanded.contains(&turn);
        let mut earlier = 0;
        let mut first = None;
        for index in (start..end).rev() {
            let msg = &messages[index];
            match msg.role {
                DisplayRole::Assistant if answer_pending => {
                    answer_pending = !msg.images.is_empty();
                    continue;
                }
                DisplayRole::Thinking
                | DisplayRole::Progress
                | DisplayRole::Assistant
                | DisplayRole::Tool(_) => {}
                _ => continue,
            }
            answer_pending = false;
            let segments = cache.message_segments(index);
            if matches!(segments[0].fold, Fold::Header(_)) {
                segments[0].set_lines(vec![Line::default()]);
            }
            let older = remaining == 0;
            if older {
                first = Some(index);
                earlier += 1;
            } else {
                remaining -= 1;
            }
            for segment in segments {
                segment.fold = if older && !expanded {
                    Fold::Hidden(turn)
                } else {
                    Fold::Visible
                };
            }
        }
        if let Some(index) = first {
            let header = &mut cache.message_segments(index)[0];
            let (mark, hint) = if expanded {
                ("▾", COLLAPSE_HINT)
            } else {
                ("▸", EXPAND_HINT)
            };
            let noun = if earlier == 1 { "step" } else { "steps" };
            header.fold = Fold::Header(turn);
            header.set_lines(vec![Line::styled(
                format!("{mark} {earlier} earlier {noun} · {hint}"),
                notice_style().text_style,
            )]);
        }
    }
}
