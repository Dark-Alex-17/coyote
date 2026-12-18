//! A confirmation asked over a pop-up.

use super::frame::{HintLadder, hint_line};
use crate::tui::help::MARGIN;
use crate::tui::notices::cut;
use crate::tui::popups::PopupKey;
use crate::tui::theme::Theme;
use crate::tui::thread_tree::window_start;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::Span;
use ratatui::widgets::{Block, Clear, Widget};

const SELECTED_MARK: &str = "▸";
const CUT_MARK: &str = "…"; // debris-exempt: the glyph marks a body cut short
const WIDTH: u16 = 64;
/// The borders and a blank inside each of them.
const CHROME: u16 = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DialogOption {
    pub(crate) label: String,
    pub(crate) danger: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DialogAnswer {
    /// The option at this index, in the order given.
    Chose(usize),
    Dismissed,
}

/// A question with its options, the first of them selected. A dialog
/// with a dangerous option is framed in the error colour.
#[derive(Debug, Clone)]
pub(crate) struct Dialog {
    title: String,
    body: Vec<String>,
    options: Vec<DialogOption>,
    selected: usize,
    hints: HintLadder<'static>,
}

impl Dialog {
    pub(crate) fn new(
        title: impl Into<String>,
        body: Vec<String>,
        options: Vec<DialogOption>,
        hints: HintLadder<'static>,
    ) -> Self {
        Self {
            title: title.into(),
            body,
            options,
            selected: 0,
            hints,
        }
    }

    pub(crate) fn on_key(&mut self, key: PopupKey) -> Option<DialogAnswer> {
        match key {
            PopupKey::Up => self.selected = self.selected.saturating_sub(1),
            PopupKey::Down => {
                self.selected = (self.selected + 1).min(self.options.len().saturating_sub(1));
            }
            PopupKey::Enter if !self.options.is_empty() => {
                return Some(DialogAnswer::Chose(self.selected));
            }
            PopupKey::Esc => return Some(DialogAnswer::Dismissed),
            _ => {}
        }
        None
    }

    fn danger(&self) -> bool {
        self.options.iter().any(|option| option.danger)
    }

    /// The body wrapped `width` columns wide, a blank, then a row per
    /// option, by the option's index, at most `height` rows of them. The
    /// body is cut before any option is, its last row shown ending in a
    /// mark, and options that do not fit are windowed to keep the selected
    /// one shown.
    fn rows(&self, width: u16, height: usize) -> Vec<Row<'_>> {
        let options = self.options.len().min(height);
        let body_room = height - options;
        let mut rows: Vec<Row> = self
            .body
            .iter()
            .flat_map(|paragraph| textwrap::wrap(paragraph, usize::from(width.max(1))))
            .map(|piece| Row::Text(piece.into_owned()))
            .collect();
        let separated = !rows.is_empty() && options > 0 && body_room >= 2;
        let kept = body_room - usize::from(separated);
        if rows.len() > kept {
            rows.truncate(kept);
            if let Some(Row::Text(last)) = rows.last_mut() {
                let mut marked = cut(last, usize::from(width).saturating_sub(1));
                if !marked.ends_with(CUT_MARK) {
                    marked.push_str(CUT_MARK);
                }
                *last = marked;
            }
        }
        if separated {
            rows.push(Row::Text(String::new()));
        }
        let first = window_start(self.selected, options);
        rows.extend(
            self.options
                .iter()
                .enumerate()
                .skip(first)
                .take(options)
                .map(|(index, option)| Row::Option(index, option)),
        );
        rows
    }
}

enum Row<'a> {
    Text(String),
    Option(usize, &'a DialogOption),
}

/// The dialog centred in `upper`, the screen above the status line, on a
/// band of the chrome surface a column wider on each side.
pub(crate) struct DialogView<'a> {
    pub(crate) dialog: &'a Dialog,
    pub(crate) theme: &'a Theme,
}

impl Widget for DialogView<'_> {
    fn render(self, upper: Rect, buf: &mut Buffer) {
        let room = upper.inner(MARGIN).intersection(*buf.area());
        let width = WIDTH.min(room.width.saturating_sub(2));
        if width <= CHROME || room.height <= CHROME {
            return;
        }
        let dialog = self.dialog;
        let theme = self.theme;
        let text_width = width - CHROME;
        let rows = dialog.rows(text_width, usize::from(room.height - CHROME));
        let height = u16::try_from(rows.len()).unwrap_or(u16::MAX) + CHROME;
        let area = Rect {
            x: upper.x + (upper.width - width) / 2,
            y: room.y
                + ((room.height - height) / 2)
                    .max(1)
                    .min(room.height - height),
            width,
            height,
        };
        let band = Rect {
            x: area.x - 1,
            width: area.width + 2,
            ..area
        }
        .intersection(room);
        Clear.render(band, buf);
        buf.set_style(band, theme.surface_chrome);
        let frame_style = if dialog.danger() {
            theme.thread_failed
        } else {
            Style::new()
        };
        let block = Block::bordered()
            .border_style(frame_style)
            .title(Span::styled(
                format!(" {} ", dialog.title),
                theme.heading.patch(frame_style),
            ))
            .title_bottom(hint_line(dialog.hints, width, theme));
        buf.set_style(area, theme.surface_raised);
        block.render(area, buf);
        let x = area.x + 2;
        for (y, row) in (area.y + 2..area.bottom() - 1).zip(&rows) {
            match row {
                Row::Text(text) => {
                    buf.set_stringn(x, y, text, usize::from(text_width), Style::new());
                }
                Row::Option(index, option) => {
                    let line = Rect::new(x, y, text_width, 1);
                    let selected = *index == dialog.selected;
                    draw_option(buf, line, option, selected, theme);
                }
            }
        }
    }
}

fn draw_option(buf: &mut Buffer, area: Rect, option: &DialogOption, selected: bool, theme: &Theme) {
    let mut style = if option.danger {
        theme.thread_failed
    } else {
        Style::new()
    };
    if selected {
        buf.set_style(area, theme.selection);
        buf.set_stringn(area.x, area.y, SELECTED_MARK, 1, theme.option_highlight);
        style = style.add_modifier(Modifier::BOLD);
    }
    let room = usize::from(area.width.saturating_sub(2));
    buf.set_stringn(area.x + 2, area.y, cut(&option.label, room), room, style);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::popups::kit::frame::{HubFrame, hub_frame};
    use crate::tui::popups::kit::list::{Column, FilterList, FilterListView, ListItem, ListRow};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::text::Line;

    const MOVE: &str = "↑↓ move"; // debris-exempt: the arrows are the keys
    const CHOOSE: &str = "↑↓ choose"; // debris-exempt: the arrows are the keys
    const HUB_HINTS: HintLadder = &[
        &[
            MOVE,
            "/ filter",
            "Enter open",
            "c to composer",
            "? keys",
            "Esc close",
        ],
        &[MOVE, "Enter open", "? keys", "Esc close"],
    ];
    const DIALOG_HINTS: HintLadder = &[&[CHOOSE, "Enter confirm", "Esc keep"]];
    /// Rows under the pop-up's area: the hint row, the composer and the
    /// status line of the screen it is drawn over.
    const BELOW_UPPER: u16 = 8;

    fn vault() -> FilterList {
        let secret = |name: &str, used_by: &str| {
            ListItem::Row(ListRow {
                key: name.to_string(),
                cells: vec![Span::raw(name.to_string()), Span::raw(used_by.to_string())],
                faded: false,
            })
        };
        let mut list = FilterList::new(vec![Column::fixed("Secret", 22), Column::flex("Used by")]);
        list.set_items(vec![
            secret("ANTHROPIC_API_KEY", "client 'claude'"),
            secret("DOCS_TOKEN", "MCP 'docs-search' (header)"),
            secret("GITHUB_TOKEN", "nothing"),
            secret("OPENAI_API_KEY", "client 'openai'"),
        ]);
        list.set_footer(Line::raw("4 secrets · local vault"));
        list.on_key(PopupKey::Down);
        list
    }

    fn delete_docs_token() -> Dialog {
        Dialog::new(
            "Delete 'DOCS_TOKEN'?",
            vec![
                "MCP server 'docs-search' refers to it ({{DOCS_TOKEN}} in a header) and won't start without it."
                    .to_string(),
            ],
            vec![
                DialogOption {
                    label: "Keep it".to_string(),
                    danger: false,
                },
                DialogOption {
                    label: "Delete 'DOCS_TOKEN'".to_string(),
                    danger: true,
                },
            ],
            DIALOG_HINTS,
        )
    }

    fn draw(list: &mut FilterList, dialog: &Dialog, width: u16, height: u16) -> String {
        let theme = Theme::fallback(true);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                let upper = Rect {
                    height: height - BELOW_UPPER,
                    ..frame.area()
                };
                let buf = frame.buffer_mut();
                let frame = HubFrame {
                    title: "Vault",
                    command: "/vault · Alt+O v",
                    hints: HUB_HINTS,
                };
                let body = hub_frame(upper, buf, &frame, &theme);
                let list_area = Rect {
                    width: body.width - 1,
                    ..body
                };
                FilterListView {
                    list,
                    theme: &theme,
                }
                .render(list_area, buf);
                DialogView {
                    dialog,
                    theme: &theme,
                }
                .render(upper, buf);
            })
            .unwrap();
        terminal.backend().to_string()
    }

    #[test]
    fn a_confirmation_sits_over_the_list_with_keep_selected() {
        let mut list = vault();
        let dialog = delete_docs_token();
        insta::assert_snapshot!("vault_delete_120x36", draw(&mut list, &dialog, 120, 36));
        insta::assert_snapshot!("vault_delete_80x24", draw(&mut list, &dialog, 80, 24));
    }

    #[test]
    fn a_short_screen_cuts_the_body_and_keeps_every_option() {
        let mut dialog = delete_docs_token();
        dialog.body = vec!["The header stays in the server's config.".repeat(8)];
        dialog.on_key(PopupKey::Down);
        let area = Rect::new(0, 0, 80, 12);
        let mut buf = Buffer::empty(area);
        DialogView {
            dialog: &dialog,
            theme: &Theme::fallback(true),
        }
        .render(area, &mut buf);
        let screen: String = (0..area.height)
            .flat_map(|y| (0..area.width).map(move |x| (x, y)))
            .map(|cell| buf[cell].symbol())
            .collect();
        assert!(screen.contains("Keep it"));
        assert!(screen.contains("▸ Delete 'DOCS_TOKEN'"));
        assert!(screen.contains(CUT_MARK), "{screen}");
    }

    #[test]
    fn a_cut_body_ends_in_the_mark_and_a_whole_one_does_not() {
        let mut dialog = delete_docs_token();
        dialog.body = (1..=6).map(|n| format!("Line {n}.")).collect();
        let texts = |height| -> Vec<String> {
            dialog
                .rows(40, height)
                .into_iter()
                .filter_map(|row| match row {
                    Row::Text(text) => Some(text),
                    Row::Option(..) => None,
                })
                .collect()
        };
        let cut_third = format!("Line 3.{CUT_MARK}");
        assert_eq!(texts(6), ["Line 1.", "Line 2.", cut_third.as_str(), ""]);
        assert_eq!(
            texts(9),
            [
                "Line 1.", "Line 2.", "Line 3.", "Line 4.", "Line 5.", "Line 6.", ""
            ]
        );
    }

    #[test]
    fn the_keys_choose_an_option_or_dismiss_the_dialog() {
        let mut dialog = delete_docs_token();
        assert_eq!(dialog.on_key(PopupKey::Up), None);
        assert_eq!(dialog.on_key(PopupKey::Enter), Some(DialogAnswer::Chose(0)));
        assert_eq!(dialog.on_key(PopupKey::Down), None);
        assert_eq!(dialog.on_key(PopupKey::Down), None);
        assert_eq!(dialog.on_key(PopupKey::Enter), Some(DialogAnswer::Chose(1)));
        assert_eq!(dialog.on_key(PopupKey::Act('y')), None);
        assert_eq!(dialog.on_key(PopupKey::Esc), Some(DialogAnswer::Dismissed));
    }
}
