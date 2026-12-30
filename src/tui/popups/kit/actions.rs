//! The actions a row offers: each one's key, label, the command line it
//! runs and why it is disabled, if it is.

use super::frame::{HintLadder, hint_line};
use crate::config::live_prefix;
use crate::config::notices::ELLIPSIS;
use crate::tui::notices::cut;
use crate::tui::popups::PopupKey;
use crate::tui::theme::Theme;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Clear, Widget};
use unicode_width::UnicodeWidthStr;

/// Columns the keys take, then a blank before the labels.
const KEY_COLUMNS: u16 = 8;
/// Blanks a boxed row keeps before its key and after its command.
const BOX_PAD: u16 = 2;
/// Blanks between a boxed row's key, label and command.
const BOX_GAP: u16 = 2;
/// The rule a boxed list draws above its dangerous actions and between its
/// groups.
const DANGER_RULE: &str = "┄"; // debris-exempt: the glyph is drawn
/// The mark before a boxed list's highlighted action.
const HIGHLIGHT_MARK: &str = "▸"; // debris-exempt: the glyph is drawn
/// Where `Action::name` goes in a label.
const NAME_SLOT: &str = "{}";
const CHOOSE: &str = "↑↓ choose"; // debris-exempt: the arrows are the keys
/// A boxed list's bottom border. The `c` it names is the caller's to handle,
/// with the highlighted action's command.
const BOX_HINTS: HintLadder = &[
    &[
        CHOOSE,
        "key or Enter run",
        "c command to composer",
        "Esc close",
    ],
    &[CHOOSE, "Enter run", "c to composer", "Esc close"],
];

/// `line`, a command written with a `.`, as the user types it under the
/// prefix in use.
pub(crate) fn command_line(line: &str) -> String {
    live_prefix().spell(line)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Action {
    /// What the row shows as its key. A single letter is also what fires
    /// it; a longer one only names keys the pop-up handles itself.
    pub(crate) key: &'static str,
    pub(crate) label: String,
    /// What fills the label's `{}` when it is drawn; a label without one
    /// shows as it is.
    pub(crate) name: Option<String>,
    pub(crate) command: Option<String>,
    /// Why the action cannot run here; it is shown in place of the
    /// command and the action does not fire.
    pub(crate) disabled: Option<String>,
    pub(crate) danger: bool,
    /// Whether the action starts a group a boxed list sets apart with a
    /// dashed rule above it.
    pub(crate) rule_above: bool,
}

impl Action {
    pub(crate) fn new(key: &'static str, label: impl Into<String>) -> Self {
        Self {
            key,
            label: label.into(),
            name: None,
            command: None,
            disabled: None,
            danger: false,
            rule_above: false,
        }
    }

    fn fires_on(&self, c: char) -> bool {
        let mut chars = self.key.chars();
        chars.next() == Some(c) && chars.next().is_none()
    }

    fn enabled(&self) -> bool {
        self.disabled.is_none()
    }

    fn text(&self) -> String {
        let prefix = live_prefix();
        let label = self.named_label();
        match (&self.disabled, &self.command) {
            (Some(reason), _) => format!("{label}: {}", prefix.render_hints(reason)),
            (None, Some(command)) => format!("{label} ({})", prefix.spell(command)),
            (None, None) => label,
        }
    }

    /// The label as the user reads it, its name whole.
    pub(crate) fn named_label(&self) -> String {
        self.fitted_label(usize::MAX)
    }

    /// The label with its name filled in, the name alone cut so the label
    /// fits `room` columns. When the rest of the label does not fit even
    /// with no name, the name stays whole and the row cuts the label's end
    /// as it does any other. A cut name that ends the label drops the
    /// label's own ellipsis right after it, so the two marks never touch.
    fn fitted_label(&self, room: usize) -> String {
        let label = live_prefix().render_hints(&self.label).into_owned();
        let Some(name) = &self.name else {
            return label;
        };
        let Some((before, after)) = label.split_once(NAME_SLOT) else {
            return label;
        };
        let words = before.width() + after.width();
        match room.checked_sub(words) {
            Some(left) if name.width() > left => {
                let ends_label = after.strip_suffix(ELLIPSIS) == Some("");
                let (after, left) = match ends_label {
                    true if name.width() > left + 1 => ("", left + 1),
                    true => ("", left),
                    false => (after, left),
                };
                format!("{before}{}{after}", cut(name, left))
            }
            _ => format!("{before}{name}{after}"),
        }
    }

    /// What a boxed row shows at its right: why the action is disabled,
    /// else the command it runs.
    fn right_text(&self) -> String {
        let prefix = live_prefix();
        match (&self.disabled, &self.command) {
            (Some(reason), _) => prefix.render_hints(reason).into_owned(),
            (None, Some(command)) => prefix.spell(command),
            (None, None) => String::new(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ActionList {
    actions: Vec<Action>,
    /// The action a boxed list marks and Enter runs: an enabled one while
    /// there is any.
    highlighted: usize,
}

impl ActionList {
    pub(crate) fn new(actions: Vec<Action>) -> Self {
        let mut list = Self {
            actions,
            highlighted: 0,
        };
        list.reset_highlight();
        list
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

    /// The highlighted action, or None when it is disabled.
    pub(crate) fn highlighted(&self) -> Option<&Action> {
        self.actions
            .get(self.highlighted)
            .filter(|action| action.enabled())
    }

    /// Moves the highlight to the enabled action above on Up or below on
    /// Down, staying put at either end; any other key is not taken.
    pub(crate) fn move_highlight(&mut self, key: PopupKey) -> bool {
        let next = match key {
            PopupKey::Up => self.actions[..self.highlighted]
                .iter()
                .rposition(Action::enabled),
            PopupKey::Down => self
                .actions
                .iter()
                .skip(self.highlighted + 1)
                .position(Action::enabled)
                .map(|at| at + self.highlighted + 1),
            _ => return false,
        };
        if let Some(at) = next {
            self.highlighted = at;
        }
        true
    }

    pub(crate) fn reset_highlight(&mut self) {
        self.highlighted = self.actions.iter().position(Action::enabled).unwrap_or(0);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.actions.is_empty()
    }

    /// Highlights the action `from` highlights, when this list has it
    /// enabled too.
    pub(crate) fn keep_highlight(&mut self, from: &ActionList) {
        let Some(kept) = from.highlighted() else {
            return;
        };
        if let Some(at) = self
            .actions
            .iter()
            .position(|action| action.key == kept.key && action.enabled())
        {
            self.highlighted = at;
        }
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

    /// Where in `within` the list draws as a box: a row above its middle
    /// when there is room, seven eighths of its width, a row per action and
    /// rule inside the border. Nothing at all without actions.
    pub(crate) fn boxed_area(&self, within: Rect) -> Rect {
        let rows = match self.actions.len() {
            0 => 0,
            actions => actions + self.rules(self.rules_drawn(within.height)) + 2,
        };
        let width = u16::try_from(u32::from(within.width) * 7 / 8).unwrap_or(within.width);
        let height = u16::try_from(rows).unwrap_or(u16::MAX).min(within.height);
        Rect {
            x: within.x + (within.width - width) / 2,
            y: within.y + ((within.height - height) / 2).saturating_sub(1),
            width,
            height,
        }
    }

    /// The action a boxed list draws its dashed rule above: the first
    /// dangerous one, when a safe one comes before it.
    fn danger_rule_at(&self) -> Option<usize> {
        self.actions
            .iter()
            .position(|action| action.danger)
            .filter(|&at| at > 0)
    }

    /// The rules a box `height` rows tall, border included, has room for
    /// beside every action. The box cannot scroll, so a short one drops its
    /// group rules and then its danger rule rather than its last actions.
    fn rules_drawn(&self, height: u16) -> Rules {
        [Rules::All, Rules::Danger]
            .into_iter()
            .find(|&drawn| self.actions.len() + self.rules(drawn) + 2 <= usize::from(height))
            .unwrap_or(Rules::None)
    }

    /// Whether a boxed list draws a dashed rule above the action at `at`:
    /// the first dangerous one or one starting a group, past the first row,
    /// when `drawn` includes that kind of rule.
    fn rule_above(&self, at: usize, drawn: Rules) -> bool {
        let danger = self.danger_rule_at() == Some(at);
        at > 0
            && match drawn {
                Rules::All => danger || self.actions[at].rule_above,
                Rules::Danger => danger,
                Rules::None => false,
            }
    }

    /// How many dashed rules a boxed list draws, one per action that has
    /// a rule above it however many reasons it has.
    fn rules(&self, drawn: Rules) -> usize {
        (0..self.actions.len())
            .filter(|&at| self.rule_above(at, drawn))
            .count()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rules {
    All,
    Danger,
    None,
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
            let (key_style, label_style) = styles(action, theme);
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

fn styles(action: &Action, theme: &Theme) -> (Style, Style) {
    match (&action.disabled, action.danger) {
        (Some(_), _) => (theme.faded, theme.faded),
        (None, true) => (theme.hint_key, theme.thread_failed),
        (None, false) => (theme.hint_key, Style::new()),
    }
}

fn columns_of(text: &str) -> u16 {
    u16::try_from(text.width()).unwrap_or(u16::MAX)
}

/// How a boxed row's key and label are drawn: a dangerous action in red
/// throughout, the highlighted one's label in bold.
fn boxed_styles(action: &Action, highlighted: bool, theme: &Theme) -> (Style, Style) {
    let (key, label) = match (&action.disabled, action.danger) {
        (Some(_), _) => (theme.faded, theme.faded),
        (None, true) => (
            theme.thread_failed.add_modifier(Modifier::BOLD),
            theme.thread_failed,
        ),
        (None, false) => (theme.your_turn, Style::new()),
    };
    match highlighted {
        true => (key, label.add_modifier(Modifier::BOLD)),
        false => (key, label),
    }
}

/// The list as a box titled `title`, each command or disabled reason at
/// the right of its action's row, a dashed rule above the dangerous ones
/// and above each group, and the highlighted action marked.
pub(crate) struct BoxedActionsView<'a> {
    pub(crate) actions: &'a ActionList,
    pub(crate) title: &'a str,
    pub(crate) theme: &'a Theme,
}

impl Widget for BoxedActionsView<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let area = area.intersection(*buf.area());
        if area.is_empty() || self.actions.actions.is_empty() {
            return;
        }
        let (list, theme) = (self.actions, self.theme);
        Clear.render(area, buf);
        buf.set_style(area, theme.surface_raised);
        // The border's accent would otherwise show through the title.
        let title_style = Style::new().fg(Color::Reset).add_modifier(Modifier::BOLD);
        let heading = Line::styled(format!(" {} ", self.title), title_style);
        let hints = hint_line(BOX_HINTS, area.width, theme)
            .spans
            .into_iter()
            .map(|span| span.style(theme.faded))
            .collect::<Vec<_>>();
        let block = Block::bordered()
            .border_style(theme.your_turn)
            .title(heading)
            .title_bottom(Line::from(hints));
        let inner = block.inner(area);
        block.render(area, buf);
        let key_columns = list
            .actions
            .iter()
            .map(|action| columns_of(action.key))
            .max()
            .unwrap_or(0);
        let key_x = inner.x + BOX_PAD;
        let label_x = key_x + key_columns + BOX_GAP;
        let right = inner.right().saturating_sub(1);
        let room = right.saturating_sub(label_x);
        let drawn = list.rules_drawn(area.height);
        let mut y = inner.y;
        for (at, action) in list.actions.iter().enumerate() {
            if list.rule_above(at, drawn) && y < inner.bottom() {
                let width = usize::from(inner.width.saturating_sub(2));
                buf.set_stringn(
                    inner.x + 1,
                    y,
                    DANGER_RULE.repeat(width),
                    width,
                    theme.separator,
                );
                y += 1;
            }
            if y >= inner.bottom() {
                return;
            }
            let highlighted = list.highlighted == at && action.enabled();
            if highlighted {
                buf.set_style(
                    Rect {
                        y,
                        height: 1,
                        ..inner
                    },
                    theme.selection,
                );
                buf.set_stringn(inner.x, y, HIGHLIGHT_MARK, 1, theme.your_turn);
            }
            let (key_style, label_style) = boxed_styles(action, highlighted, theme);
            buf.set_stringn(key_x, y, action.key, usize::from(key_columns), key_style);
            let right_text = action.right_text();
            // The command takes at most two thirds of the room, so a
            // narrow box still shows the start of every label.
            let right_columns = columns_of(&right_text).min(room - room / 3);
            let label_room = match right_columns {
                0 => room,
                columns => room.saturating_sub(columns + BOX_GAP),
            };
            let label = action.fitted_label(usize::from(label_room));
            buf.set_stringn(label_x, y, label, usize::from(label_room), label_style);
            buf.set_stringn(
                right - right_columns,
                y,
                right_text,
                usize::from(right_columns),
                theme.faded,
            );
            y += 1;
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

    fn boxed() -> ActionList {
        ActionList::new(vec![
            Action {
                command: Some(".mcp disable filesystem".to_string()),
                ..Action::new("d", "disable")
            },
            Action {
                disabled: Some("not now".to_string()),
                ..Action::new("a", "sign in")
            },
            Action {
                command: Some(".mcp remove filesystem".to_string()),
                danger: true,
                ..Action::new("D", "remove")
            },
        ])
    }

    #[test]
    fn a_boxed_list_sits_a_row_above_the_middle_a_row_per_action_and_rule() {
        let within = Rect::new(0, 0, 64, 10);
        assert_eq!(boxed().boxed_area(within), Rect::new(4, 1, 56, 6));
        assert_eq!(
            boxed().boxed_area(Rect::new(0, 0, 64, 6)),
            Rect::new(4, 0, 56, 6)
        );
        assert_eq!(ActionList::default().boxed_area(within).height, 0);
    }

    #[test]
    fn the_highlight_starts_on_the_first_enabled_action_and_skips_disabled_ones() {
        let mut actions = boxed();
        let key = |actions: &ActionList| actions.highlighted().map(|action| action.key);
        assert_eq!(key(&actions), Some("d"));
        assert!(actions.move_highlight(PopupKey::Up));
        assert_eq!(key(&actions), Some("d"));
        assert!(actions.move_highlight(PopupKey::Down));
        assert_eq!(key(&actions), Some("D"));
        assert!(actions.move_highlight(PopupKey::Down));
        assert_eq!(key(&actions), Some("D"));
        assert!(!actions.move_highlight(PopupKey::Enter));

        let mut rebuilt = boxed();
        rebuilt.keep_highlight(&actions);
        assert_eq!(key(&rebuilt), Some("D"));
        let mut fewer = ActionList::new(vec![Action::new("x", "other")]);
        fewer.keep_highlight(&actions);
        assert_eq!(key(&fewer), Some("x"));
    }

    #[test]
    fn a_boxed_list_titles_its_box_marks_the_highlight_and_sets_each_command_at_the_right() {
        let actions = boxed();
        let area = Rect::new(0, 0, 48, 6);
        let mut buf = Buffer::empty(area);
        BoxedActionsView {
            actions: &actions,
            title: "filesystem: actions",
            theme: &Theme::fallback(true),
        }
        .render(area, &mut buf);
        let lines: Vec<String> = (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect())
            .collect();
        assert!(
            lines[0].starts_with("┌ filesystem: actions ─"),
            "{lines:#?}"
        );
        assert!(lines[1].starts_with("│▸ d  disable  "), "{lines:#?}");
        assert!(
            lines[1].ends_with("  .mcp disable filesystem │"),
            "{lines:#?}"
        );
        assert!(lines[2].starts_with("│  a  sign in  "), "{lines:#?}");
        assert!(lines[2].ends_with("  not now │"), "{lines:#?}");
        assert_eq!(lines[3], format!("│ {} │", DANGER_RULE.repeat(44)));
        assert!(
            lines[4].ends_with("  .mcp remove filesystem │"),
            "{lines:#?}"
        );
        assert!(
            lines[5].starts_with("└ ↑↓ choose  Enter run  c to composer ─"), // debris-exempt: the border and arrows are drawn
            "{lines:#?}"
        );
        assert_eq!(actions.fire(PopupKey::Act('a')), None);
    }

    #[test]
    fn a_boxed_list_sets_each_group_apart_with_a_rule_and_counts_it_in_its_height() {
        let mut actions = boxed();
        actions.actions.insert(
            2,
            Action {
                rule_above: true,
                ..Action::new("g", "grouped")
            },
        );
        actions.actions[0].rule_above = true;
        let within = Rect::new(0, 0, 48, 12);
        let area = actions.boxed_area(within);
        assert_eq!(area.height, 8);
        let mut buf = Buffer::empty(within);
        BoxedActionsView {
            actions: &actions,
            title: "filesystem: actions",
            theme: &Theme::fallback(true),
        }
        .render(area, &mut buf);
        let rule = format!("│ {} │", DANGER_RULE.repeat(usize::from(area.width) - 4));
        let lines: Vec<String> = (area.y..area.bottom())
            .map(|y| {
                (area.x..area.right())
                    .map(|x| buf[(x, y)].symbol())
                    .collect()
            })
            .collect();
        assert!(lines[1].starts_with("│▸ d  disable  "), "{lines:#?}");
        assert!(lines[2].starts_with("│  a  sign in  "), "{lines:#?}");
        assert_eq!(lines[3], rule, "{lines:#?}");
        assert!(lines[4].starts_with("│  g  grouped"), "{lines:#?}");
        assert_eq!(lines[5], rule, "{lines:#?}");
        assert!(lines[6].starts_with("│  D  remove  "), "{lines:#?}");
    }

    #[test]
    fn a_group_starting_on_the_first_dangerous_action_draws_and_counts_one_rule() {
        let mut actions = boxed();
        actions.actions[2].rule_above = true;
        let area = actions.boxed_area(Rect::new(0, 0, 48, 12));
        assert_eq!(area.height, 6);
        let mut buf = Buffer::empty(area);
        BoxedActionsView {
            actions: &actions,
            title: "filesystem: actions",
            theme: &Theme::fallback(true),
        }
        .render(area, &mut buf);
        let rule = format!("│ {} │", DANGER_RULE.repeat(usize::from(area.width) - 4));
        let lines: Vec<String> = (area.y..area.bottom())
            .map(|y| {
                (area.x..area.right())
                    .map(|x| buf[(x, y)].symbol())
                    .collect()
            })
            .collect();
        assert_eq!(
            lines.iter().filter(|line| **line == rule).count(),
            1,
            "{lines:#?}"
        );
        assert_eq!(lines[3], rule, "{lines:#?}");
        assert!(lines[4].starts_with("│  D  remove  "), "{lines:#?}");
    }

    fn boxed_lines(actions: &ActionList, area: Rect) -> Vec<String> {
        let mut buf = Buffer::empty(area);
        BoxedActionsView {
            actions,
            title: "filesystem: actions",
            theme: &Theme::fallback(true),
        }
        .render(area, &mut buf);
        (area.y..area.bottom())
            .map(|y| {
                (area.x..area.right())
                    .map(|x| buf[(x, y)].symbol())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn a_short_box_drops_its_group_rules_then_its_danger_rule_but_no_action() {
        let mut actions = boxed();
        actions.actions[1].rule_above = true;
        assert_eq!(actions.boxed_area(Rect::new(0, 0, 48, 7)).height, 7);

        let area = actions.boxed_area(Rect::new(0, 0, 48, 6));
        assert_eq!(area.height, 6);
        let rule = format!("│ {} │", DANGER_RULE.repeat(usize::from(area.width) - 4));
        let lines = boxed_lines(&actions, area);
        assert!(lines[1].starts_with("│▸ d  disable  "), "{lines:#?}");
        assert!(lines[2].starts_with("│  a  sign in  "), "{lines:#?}");
        assert_eq!(lines[3], rule, "{lines:#?}");
        assert!(lines[4].starts_with("│  D  remove  "), "{lines:#?}");

        let area = actions.boxed_area(Rect::new(0, 0, 48, 5));
        assert_eq!(area.height, 5);
        let lines = boxed_lines(&actions, area);
        assert!(lines[1].starts_with("│▸ d  disable  "), "{lines:#?}");
        assert!(lines[2].starts_with("│  a  sign in  "), "{lines:#?}");
        assert!(lines[3].starts_with("│  D  remove  "), "{lines:#?}");
    }

    fn named(label: &str, name: Option<&str>) -> Action {
        Action {
            name: name.map(str::to_string),
            ..Action::new("b", label)
        }
    }

    #[test]
    fn a_name_fills_the_slot_in_its_label() {
        let action = named("Block {}…", Some("Maki")); // debris-exempt: the ellipsis is drawn
        assert_eq!(action.named_label(), "Block Maki…"); // debris-exempt: the ellipsis is drawn
        assert_eq!(action.text(), "Block Maki…"); // debris-exempt: the ellipsis is drawn
    }

    #[test]
    fn a_narrow_row_cuts_only_the_name() {
        let action = named("Take back {}'s steering grant", Some("Makiko Tanaka"));
        assert_eq!(
            action.fitted_label(40),
            "Take back Makiko Tanaka's steering grant"
        );
        assert_eq!(action.fitted_label(32), "Take back Maki…'s steering grant"); // debris-exempt: the drawn cut mark
        assert_eq!(action.fitted_label(27), "Take back 's steering grant");
        assert_eq!(
            action.fitted_label(10),
            "Take back Makiko Tanaka's steering grant"
        );
    }

    #[test]
    fn a_cut_name_ending_the_label_shows_one_ellipsis_and_one_inside_keeps_the_labels() {
        let action = named("Forget everything about {}…", Some("Makiko Tanaka")); // debris-exempt: the ellipsis is drawn
        assert_eq!(
            action.fitted_label(40),
            "Forget everything about Makiko Tanaka…" // debris-exempt: the ellipsis is drawn
        );
        assert_eq!(action.fitted_label(30), "Forget everything about Makik…"); // debris-exempt: the drawn cut mark
        let action = named("Let {} steer you…", Some("Maki")); // debris-exempt: the ellipsis is drawn
        assert_eq!(action.fitted_label(17), "Let M… steer you…"); // debris-exempt: the drawn cut mark
    }

    #[test]
    fn a_label_without_a_slot_or_a_name_shows_as_it_is() {
        assert_eq!(
            named("Allow again", Some("Maki")).fitted_label(4),
            "Allow again"
        );
        assert_eq!(named("Block {}", None).fitted_label(4), "Block {}");
    }

    #[test]
    fn a_boxed_row_cuts_the_name_to_keep_the_rest_of_its_label() {
        let actions = ActionList::new(vec![Action {
            command: Some(".mesh access block user maki".to_string()),
            ..named("Block {} for good", Some("Makiko Tanaka"))
        }]);
        let lines = boxed_lines(&actions, Rect::new(0, 0, 56, 3));
        assert!(
            lines[1].starts_with("│▸ b  Block Ma… for good  .mesh"), // debris-exempt: the border, mark and cut mark are drawn
            "{lines:#?}"
        );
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
