//! The actions a row offers: each one's key, label, the command line it
//! runs and why it is disabled, if it is.

use crate::config::live_prefix;
use crate::tui::popups::PopupKey;
use crate::tui::theme::Theme;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::widgets::Widget;

/// Columns the keys take, then a blank before the labels.
const KEY_COLUMNS: u16 = 8;

/// `line`, a command written with a `.`, as the user types it under the
/// prefix in use.
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1811: mesh"))]
pub(crate) fn command_line(line: &str) -> String {
    live_prefix().spell(line)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Action {
    /// What the row shows as its key. A single letter is also what fires
    /// it; a longer one only names keys the pop-up handles itself.
    pub(crate) key: &'static str,
    pub(crate) label: String,
    pub(crate) command: Option<String>,
    /// Why the action cannot run here; it is shown in place of the
    /// command and the action does not fire.
    pub(crate) disabled: Option<String>,
    pub(crate) danger: bool,
}

impl Action {
    pub(crate) fn new(key: &'static str, label: impl Into<String>) -> Self {
        Self {
            key,
            label: label.into(),
            command: None,
            disabled: None,
            danger: false,
        }
    }

    fn fires_on(&self, c: char) -> bool {
        let mut chars = self.key.chars();
        chars.next() == Some(c) && chars.next().is_none()
    }

    fn text(&self) -> String {
        let prefix = live_prefix();
        let label = prefix.render_hints(&self.label);
        match (&self.disabled, &self.command) {
            (Some(reason), _) => format!("{label}: {}", prefix.render_hints(reason)),
            (None, Some(command)) => format!("{label} ({})", prefix.spell(command)),
            (None, None) => label.into_owned(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ActionList {
    actions: Vec<Action>,
}

impl ActionList {
    pub(crate) fn new(actions: Vec<Action>) -> Self {
        Self { actions }
    }

    /// The action `key` runs; a disabled one runs nothing.
    pub(crate) fn fire(&self, key: PopupKey) -> Option<&Action> {
        let PopupKey::Act(c) = key else {
            return None;
        };
        self.actions
            .iter()
            .find(|action| action.fires_on(c))
            .filter(|action| action.disabled.is_none())
    }

    /// Rows the list takes `width` columns wide: a rule, then each
    /// action's label wrapped beside its key. None at all without actions.
    pub(crate) fn height(&self, width: u16) -> u16 {
        if self.actions.is_empty() {
            return 0;
        }
        let rows: usize = self
            .actions
            .iter()
            .map(|action| wrapped(action, width).len())
            .sum();
        u16::try_from(rows + 1).unwrap_or(u16::MAX)
    }
}

fn wrapped(action: &Action, width: u16) -> Vec<String> {
    let room = usize::from(width.saturating_sub(KEY_COLUMNS + 1).max(1));
    textwrap::wrap(&action.text(), room)
        .into_iter()
        .map(|piece| piece.into_owned())
        .collect()
}

pub(crate) struct ActionListView<'a> {
    pub(crate) actions: &'a ActionList,
    pub(crate) theme: &'a Theme,
}

impl Widget for ActionListView<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let area = area.intersection(*buf.area());
        if area.is_empty() || self.actions.actions.is_empty() {
            return;
        }
        let theme = self.theme;
        let width = usize::from(area.width);
        buf.set_stringn(area.x, area.y, "─".repeat(width), width, theme.faded);
        let label_x = area.x + KEY_COLUMNS + 1;
        let label_room = usize::from(area.right().saturating_sub(label_x));
        let mut y = area.y + 1;
        for action in &self.actions.actions {
            let (key_style, label_style) = match (&action.disabled, action.danger) {
                (Some(_), _) => (theme.faded, theme.faded),
                (None, true) => (theme.hint_key, theme.thread_failed),
                (None, false) => (theme.hint_key, Style::new()),
            };
            for (i, piece) in wrapped(action, area.width).into_iter().enumerate() {
                if y >= area.bottom() {
                    return;
                }
                if i == 0 {
                    buf.set_stringn(area.x, y, action.key, usize::from(KEY_COLUMNS), key_style);
                }
                buf.set_stringn(label_x, y, piece, label_room, label_style);
                y += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{CommandPrefix, LivePrefix, live_prefix_override};
    use serial_test::serial;

    fn actions() -> ActionList {
        ActionList::new(vec![
            Action {
                command: Some(".mcp disable filesystem".to_string()),
                ..Action::new("d", "disable")
            },
            Action {
                command: Some(".mcp auth filesystem".to_string()),
                disabled: Some("stdio servers don't use OAuth".to_string()),
                ..Action::new("a", "sign in")
            },
            Action {
                command: Some(".edit mcp-config".to_string()),
                ..Action::new("E", "edit mcp.json")
            },
            Action::new("Enter", "open"),
        ])
    }

    fn lines(actions: &ActionList, width: u16) -> Vec<String> {
        let area = Rect::new(0, 0, width, actions.height(width));
        let mut buf = Buffer::empty(area);
        ActionListView {
            actions,
            theme: &Theme::fallback(true),
        }
        .render(area, &mut buf);
        (0..area.height)
            .map(|y| {
                let line: String = (0..area.width).map(|x| buf[(x, y)].symbol()).collect();
                line.trim_end().to_string()
            })
            .collect()
    }

    #[test]
    fn a_disabled_action_shows_its_reason_and_does_not_fire() {
        let actions = actions();
        assert_eq!(
            lines(&actions, 50),
            [
                "─".repeat(50).as_str(),
                "d        disable (.mcp disable filesystem)",
                "a        sign in: stdio servers don't use OAuth",
                "E        edit mcp.json (.edit mcp-config)",
                "Enter    open",
            ]
        );
        assert_eq!(actions.fire(PopupKey::Act('a')), None);
        assert_eq!(
            actions
                .fire(PopupKey::Act('d'))
                .and_then(|action| action.command.as_deref()),
            Some(".mcp disable filesystem")
        );
    }

    /// A capital key is its own action, and a key longer than a letter
    /// is only shown.
    #[test]
    fn only_a_listed_letter_fires_its_action() {
        let actions = actions();
        assert_eq!(actions.fire(PopupKey::Act('e')), None);
        assert_eq!(
            actions.fire(PopupKey::Act('E')).map(|action| action.key),
            Some("E")
        );
        assert_eq!(actions.fire(PopupKey::Enter), None);
        assert_eq!(actions.fire(PopupKey::Act('x')), None);
    }

    #[test]
    fn a_long_label_wraps_under_itself() {
        let actions = actions();
        assert_eq!(actions.height(30), 9);
        assert_eq!(
            lines(&actions, 30)[1..4],
            [
                "d        disable (.mcp disable",
                "         filesystem)",
                "a        sign in: stdio",
            ]
        );
        assert_eq!(ActionList::default().height(30), 0);
    }

    #[test]
    #[serial]
    fn a_command_line_takes_the_prefix_in_use() {
        for (prefix, wanted) in [
            (CommandPrefix::Dot, ".mesh status"),
            (CommandPrefix::Slash, "/mesh status"),
            (CommandPrefix::Both, ".mesh status"),
        ] {
            let live = LivePrefix::default();
            live.store(prefix);
            let _prefix = live_prefix_override::install(live);
            assert_eq!(command_line(".mesh status"), wanted, "{prefix:?}");
        }
    }
}
