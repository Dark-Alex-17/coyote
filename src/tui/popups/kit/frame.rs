//! The border every pop-up is drawn in, with its title, its command and
//! its key hint.

use crate::config::live_prefix;
use crate::tui::help::MARGIN;
use crate::tui::hint_spans;
use crate::tui::notice_center::side_by_side;
use crate::tui::popups::PopupKey;
use crate::tui::theme::Theme;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Widget};
use unicode_width::UnicodeWidthStr;

/// Hint rows, widest first, each one's entries in the order they drop
/// when even the last row does not fit.
pub(crate) type HintLadder<'a> = &'a [&'a [&'static str]];

const DIVIDER: &str = "│";
/// The corners and a blank inside each of them.
const HINT_CHROME: usize = 4;
/// The screen width a dialog's share of the screen is measured against.
const REFERENCE_COLUMNS: u16 = 120;
/// The narrowest a dialog sized by its share is drawn, so a small screen
/// still gives its lines room; the area it is drawn in caps it.
const SHARE_FLOOR: u16 = 78;

/// The width of a dialog `reference` columns wide on a 120-column screen,
/// taken in the same share of a screen `columns` wide and no narrower than
/// 78 columns. The caller caps it at the room it draws in.
pub(crate) fn share_width(reference: u16, columns: u16) -> u16 {
    let share = u32::from(reference) * u32::from(columns) / u32::from(REFERENCE_COLUMNS);
    u16::try_from(share).unwrap_or(u16::MAX).max(SHARE_FLOOR)
}

/// The bottom border's hint for a box `width` columns wide: the first
/// row of `ladder` that fits whole, else the leading entries of the last
/// row that do, so it never ends in a cut entry.
pub(crate) fn hint_line(ladder: HintLadder, width: u16, theme: &Theme) -> Line<'static> {
    let room = usize::from(width).saturating_sub(HINT_CHROME);
    let Some(entries) = ladder
        .iter()
        .find(|entries| entries_width(entries) <= room)
        .or(ladder.last())
    else {
        return Line::default();
    };
    let spans = hint_spans(entries, room, theme);
    if spans.is_empty() {
        return Line::default();
    }
    let mut line = vec![Span::raw(" ")];
    line.extend(spans);
    line.push(Span::raw(" "));
    Line::from(line)
}

fn entries_width(entries: &[&str]) -> usize {
    let gaps = 2 * entries.len().saturating_sub(1);
    entries.iter().map(|entry| entry.width()).sum::<usize>() + gaps
}

pub(crate) struct HubFrame<'a> {
    pub(crate) title: &'a str,
    /// What opens the pop-up, shown at the right of the top border when
    /// it fits.
    pub(crate) command: &'a str,
    pub(crate) hints: HintLadder<'a>,
}

/// Draws the frame a cell inside `upper`, the screen above the status
/// line, and gives back its body: the rows inside the border, a blank
/// column in from the left one. The column by the right border is left in
/// the body for the panes, which draw a scroll bar there.
pub(crate) fn hub_frame(upper: Rect, buf: &mut Buffer, frame: &HubFrame, theme: &Theme) -> Rect {
    let area = upper.inner(MARGIN).intersection(*buf.area());
    if area.width < 3 || area.height < 3 {
        return Rect::default();
    }
    let title = format!(" {} ", frame.title);
    let command = format!(" {} ", live_prefix().spell(frame.command));
    let fits_command = title.width() + command.width() + HINT_CHROME <= usize::from(area.width);
    let mut block = Block::bordered()
        .title(Span::styled(title, theme.heading))
        .title_bottom(hint_line(frame.hints, area.width, theme));
    if fits_command {
        block = block.title(Line::styled(command, theme.faded).right_aligned());
    }
    let inner = block.inner(area);
    Clear.render(area, buf);
    buf.set_style(area, theme.surface_raised);
    block.render(area, buf);
    Rect {
        x: inner.x + 1,
        width: inner.width.saturating_sub(1),
        ..inner
    }
}

/// Where the list and the detail of its highlighted row go in a body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Panes {
    pub(crate) list: Option<Rect>,
    pub(crate) detail: Option<Rect>,
}

/// Splits `body` into the list, `list_columns` wide, and the detail
/// beside it, with a rule between them, on a screen `screen_columns` wide
/// enough for both. On a narrower one the list takes the body until the
/// detail is opened, which then takes it in the list's place.
pub(crate) fn hub_panes(
    body: Rect,
    screen_columns: u16,
    list_columns: u16,
    detail_open: bool,
    buf: &mut Buffer,
    theme: &Theme,
) -> Panes {
    if !side_by_side(screen_columns) {
        return if detail_open {
            Panes {
                list: None,
                detail: Some(body),
            }
        } else {
            Panes {
                list: Some(Rect {
                    width: body.width.saturating_sub(1),
                    ..body
                }),
                detail: None,
            }
        };
    }
    let list_width = list_columns.min(body.width / 5 * 3);
    let divider_x = body.x + list_width + 1;
    for y in body.top()..body.bottom() {
        buf.set_string(divider_x, y, DIVIDER, theme.faded);
    }
    Panes {
        list: Some(Rect {
            width: list_width,
            ..body
        }),
        detail: Some(Rect {
            x: divider_x + 2,
            width: body.width.saturating_sub(list_width + 3),
            ..body
        }),
    }
}

/// Whether the detail is opened, which on a narrow screen puts it in the
/// list's place.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Fold {
    pub(crate) detail_open: bool,
}

impl Fold {
    /// Enter on the list opens the detail; Left or Esc from the opened
    /// detail goes back to the list. Every other key is left to the pane
    /// that has the focus, and so is every key on a screen `screen_columns`
    /// wide enough to show both panes, where folding would change nothing.
    pub(crate) fn on_key(&mut self, key: PopupKey, screen_columns: u16) -> bool {
        if side_by_side(screen_columns) {
            return false;
        }
        match key {
            PopupKey::Enter if !self.detail_open => self.detail_open = true,
            PopupKey::Left | PopupKey::Esc if self.detail_open => self.detail_open = false,
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::popups::kit::actions::{Action, ActionList};
    use crate::tui::popups::kit::detail::{DetailPane, DetailView, Section};
    use crate::tui::popups::kit::list::{Column, FilterList, FilterListView, ListItem, ListRow};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::Style;

    const MOVE: &str = "↑↓ move"; // debris-exempt: the arrows are the keys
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
    /// Rows under the pop-up's area: the hint row, the composer and the
    /// status line of the screen it is drawn over.
    const BELOW_UPPER: u16 = 8;
    const LIST_COLUMNS: u16 = 60;

    struct Hub {
        frame: HubFrame<'static>,
        list: FilterList,
        detail: DetailPane,
        actions: ActionList,
        fold: Fold,
    }

    fn draw(hub: &mut Hub, width: u16, height: u16, no_color: bool) -> Terminal<TestBackend> {
        let theme = Theme::fallback(no_color);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                let upper = Rect {
                    height: height - BELOW_UPPER,
                    ..frame.area()
                };
                let buf = frame.buffer_mut();
                let body = hub_frame(upper, buf, &hub.frame, &theme);
                let panes = hub_panes(body, width, LIST_COLUMNS, hub.fold.detail_open, buf, &theme);
                if let Some(area) = panes.list {
                    FilterListView {
                        list: &mut hub.list,
                        theme: &theme,
                    }
                    .render(area, buf);
                }
                if let Some(area) = panes.detail {
                    DetailView {
                        pane: &mut hub.detail,
                        actions: Some(&hub.actions),
                        theme: &theme,
                    }
                    .render(area, buf);
                }
            })
            .unwrap();
        terminal
    }

    fn text(terminal: &Terminal<TestBackend>) -> String {
        terminal.backend().to_string()
    }

    fn row(cells: [&str; 5], faded: bool) -> ListItem {
        ListItem::Row(ListRow {
            key: cells[1].to_string(),
            cells: cells.map(|cell| Span::raw(cell.to_string())).to_vec(),
            faded,
        })
    }

    fn mcp_list() -> FilterList {
        let mut list = FilterList::new(vec![
            Column::fixed("", 1),
            Column::fixed("Server", 13),
            Column::fixed("Kind", 5),
            Column::flex("State"),
            Column::fixed("Tools", 5).right_aligned(),
        ]);
        list.set_items(vec![
            ListItem::Group("Enabled here".to_string()),
            row(["●", "filesystem", "stdio", "running", "14"], false),
            row(["●", "docs-search", "http", "running", "3"], false),
            row(["●", "github", "http", "needs sign-in", "-"], false),
            ListItem::Group("Not enabled".to_string()),
            row(
                [
                    "○",
                    "sqlite",
                    "stdio",
                    "missing secret 'SQLITE_DB_PATH'",
                    "-",
                ],
                true,
            ),
            row(["○", "notes", "sse", "off", "-"], true),
            row(["○", "browser", "stdio", "off", "-"], true),
        ]);
        list.set_footer(Line::raw(
            "6 configured · 2 running · applies to session 'parser-fix'",
        ));
        list
    }

    fn filesystem_detail() -> DetailPane {
        let tools = [
            ("read_file", "Read a file's contents"),
            ("write_file", "Create or overwrite a file"),
            ("list_dir", "List a directory"),
            ("move_file", "Move or rename a file"),
            ("search", "Find files by name pattern"),
            ("stat", "Size, dates and type of a path"),
            ("tree", "Directory tree as JSON"),
            ("mkdir", "Create a directory"),
            ("delete_file", "Delete a file"),
            ("copy_file", "Copy a file"),
            ("read_many", "Read several files at once"),
            ("edit_file", "Apply line edits to a file"),
            ("allowed_dirs", "Directories the server may touch"),
            ("watch", "Report changes under a path"),
        ];
        let tools_section = tools.into_iter().fold(
            Section::collapsible("Tools (14)"),
            |section, (name, about)| {
                section.line(Line::from(vec![
                    Span::raw(name),
                    Span::raw(format!("  {about}")),
                ]))
            },
        );
        DetailPane::new("filesystem")
            .status(Span::raw("● running"))
            .subtitle("stdio · user config ~/.config/coyote/mcp.json")
            .section(
                Section::new("Server")
                    .field("command", "mcp-fs --root ~/notes")
                    .field("enabled in", "session 'parser-fix'")
                    .field("filter layers", "(none, all tools allowed)"),
            )
            .section(tools_section)
            .section(Section::collapsible("Resources (3)").right("+1 template"))
            .section(Section::collapsible("Prompts (2)"))
    }

    fn mcp_actions() -> ActionList {
        ActionList::new(vec![
            Action::new("→", "into this pane: expand tools, resources, prompts"), // debris-exempt: the arrow is the key
            Action {
                command: Some(".mcp disable filesystem".to_string()),
                ..Action::new("d", "disable")
            },
            Action {
                disabled: Some("stdio servers don't use OAuth".to_string()),
                ..Action::new("a", "sign in")
            },
            Action {
                command: Some(".mcp add".to_string()),
                ..Action::new("n", "add a server")
            },
            Action {
                command: Some(".edit mcp-config".to_string()),
                ..Action::new("E", "edit mcp.json")
            },
        ])
    }

    fn mcp_hub() -> Hub {
        Hub {
            frame: HubFrame {
                title: "MCP servers",
                command: "/mcp · Alt+O m",
                hints: HUB_HINTS,
            },
            list: mcp_list(),
            detail: filesystem_detail(),
            actions: mcp_actions(),
            fold: Fold::default(),
        }
    }

    fn clients_hub() -> Hub {
        let client = |name: &str, auth: &str, state: &str| {
            ListItem::Row(ListRow {
                key: name.to_string(),
                cells: [name, auth, state]
                    .map(|cell| Span::raw(cell.to_string()))
                    .to_vec(),
                faded: false,
            })
        };
        let mut list = FilterList::new(vec![
            Column::fixed("Client", 8),
            Column::fixed("Auth", 7),
            Column::flex("State"),
        ]);
        list.set_items(vec![
            client("openai", "API key", "✓ key set"),
            client("claude", "OAuth", "✓ signed in"),
            client("gemini", "OAuth", "needs sign-in"),
            client("local", "none", "-"),
        ]);
        list.set_footer(Line::raw("'openai' = current model's client"));
        list.on_key(PopupKey::Down);
        list.on_key(PopupKey::Down);
        let detail = DetailPane::new("gemini")
            .status(Span::raw("needs sign-in"))
            .subtitle("Gemini · OAuth · ~/.config/coyote/config.yaml")
            .section(
                Section::new("Models (7)")
                    .text("gemini-2.5-pro, gemini-2.5-flash, gemini-2.0-flash and 4 more"),
            );
        let actions = ActionList::new(vec![
            Action {
                command: Some(".authenticate gemini".to_string()),
                ..Action::new("a", "sign in")
            },
            Action::new("m", "its models (opens Models, filtered)"),
            Action {
                command: Some(".client add".to_string()),
                ..Action::new("n", "add a client")
            },
            Action {
                command: Some(".client remove gemini".to_string()),
                danger: true,
                ..Action::new("D", "remove")
            },
        ]);
        Hub {
            frame: HubFrame {
                title: "Clients",
                command: "/client · Alt+O c",
                hints: HUB_HINTS,
            },
            list,
            detail,
            actions,
            fold: Fold::default(),
        }
    }

    #[test]
    fn the_hub_shows_the_list_beside_the_detail_and_its_actions() {
        let mut hub = mcp_hub();
        insta::assert_snapshot!("mcp_120x36", text(&draw(&mut hub, 120, 36, true)));
        insta::assert_snapshot!("mcp_80x24", text(&draw(&mut hub, 80, 24, true)));
    }

    /// The detail pane with the focus opens its focused section and
    /// scrolls a page; the bar on its right edge shows where it is.
    #[test]
    fn an_opened_section_scrolls_with_a_bar() {
        let mut hub = Hub {
            fold: Fold { detail_open: true },
            ..mcp_hub()
        };
        hub.detail.set_focused(true);
        hub.actions = ActionList::new(vec![
            Action::new("Enter", "collapse Tools"),
            Action::new("↑↓ PgUp", "scroll"), // debris-exempt: the arrows are the keys
            Action::new("←", "back to the list"), // debris-exempt: the arrow is the key
        ]);
        assert!(hub.detail.on_key(PopupKey::Enter));
        for (width, height) in [(120, 36), (80, 24)] {
            draw(&mut hub, width, height, true);
            assert!(hub.detail.on_key(PopupKey::PageDown));
            insta::assert_snapshot!(
                format!("mcp_tools_scrolled_{width}x{height}"),
                text(&draw(&mut hub, width, height, true))
            );
            assert!(hub.detail.on_key(PopupKey::PageUp));
        }
    }

    /// Under 100 columns the list takes the box, and the opened detail
    /// takes it in the list's place; a wide screen keeps both in view.
    #[test]
    fn a_narrow_screen_folds_the_detail_over_the_list() {
        let mut hub = clients_hub();
        for (width, height) in [(120, 36), (80, 24)] {
            insta::assert_snapshot!(
                format!("clients_{width}x{height}"),
                text(&draw(&mut hub, width, height, true))
            );
            let narrow = !side_by_side(width);
            assert_eq!(hub.fold.on_key(PopupKey::Enter, width), narrow);
            insta::assert_snapshot!(
                format!("clients_opened_{width}x{height}"),
                text(&draw(&mut hub, width, height, true))
            );
            assert_eq!(hub.fold.on_key(PopupKey::Left, width), narrow);
        }
    }

    #[test]
    fn enter_opens_the_detail_in_the_list_place_and_left_or_esc_closes_it() {
        let theme = Theme::fallback(true);
        let mut buf = Buffer::empty(Rect::new(0, 0, 80, 24));
        let body = Rect::new(2, 2, 76, 12);
        let mut panes =
            |fold: Fold| hub_panes(body, 80, LIST_COLUMNS, fold.detail_open, &mut buf, &theme);
        let mut fold = Fold::default();
        assert!(!fold.on_key(PopupKey::Left, 80));
        assert!(!fold.on_key(PopupKey::Esc, 80));
        assert!(!fold.on_key(PopupKey::Down, 80));
        assert!(panes(fold).detail.is_none());
        assert!(panes(fold).list.is_some());

        for back in [PopupKey::Left, PopupKey::Esc] {
            assert!(fold.on_key(PopupKey::Enter, 80));
            assert!(!fold.on_key(PopupKey::Enter, 80));
            assert!(!fold.on_key(PopupKey::Down, 80));
            assert_eq!(
                panes(fold),
                Panes {
                    list: None,
                    detail: Some(body),
                }
            );
            assert!(fold.on_key(back, 80));
            assert_eq!(panes(fold).detail, None);
            assert!(panes(fold).list.is_some());
        }
    }

    #[test]
    fn a_wide_screen_leaves_enter_left_and_esc_to_the_panes() {
        for key in [PopupKey::Enter, PopupKey::Left, PopupKey::Esc] {
            for detail_open in [false, true] {
                let mut fold = Fold { detail_open };
                assert!(!fold.on_key(key, 120));
                assert_eq!(fold, Fold { detail_open });
            }
        }
    }

    #[test]
    fn the_hint_drops_whole_entries_from_its_narrowest_row() {
        let theme = Theme::fallback(true);
        let text = |width| hint_line(HUB_HINTS, width, &theme).to_string();
        assert_eq!(
            text(120),
            " ↑↓ move  / filter  Enter open  c to composer  ? keys  Esc close " // debris-exempt: the arrows are the keys
        );
        assert_eq!(text(60), " ↑↓ move  Enter open  ? keys  Esc close "); // debris-exempt: the arrows are the keys
        assert_eq!(text(30), " ↑↓ move  Enter open "); // debris-exempt: the arrows are the keys
        assert_eq!(text(4), "");
    }

    #[test]
    fn a_dialog_takes_its_share_of_the_screen_but_no_less_than_the_floor() {
        assert_eq!(share_width(84, 120), 84);
        assert_eq!(share_width(84, 160), 112);
        assert_eq!(share_width(80, 240), 160);
        assert_eq!(share_width(84, 100), SHARE_FLOOR);
        assert_eq!(share_width(84, 80), SHARE_FLOOR);
        assert_eq!(share_width(240, u16::MAX), u16::MAX);
    }

    /// With colour the selected row is painted in the selection colour
    /// and the hint's keys in the hint key style.
    #[test]
    fn the_selection_and_the_hint_keys_take_their_theme_styles() {
        let theme = Theme::fallback(false);
        let mut hub = mcp_hub();
        let terminal = draw(&mut hub, 120, 36, false);
        let buffer = terminal.backend().buffer();
        let lines: Vec<String> = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect()
            })
            .collect();
        let selected_y = lines
            .iter()
            .position(|line| line.contains("▸ ● filesystem"))
            .unwrap();
        let selected_x = lines[selected_y].find("filesystem").unwrap();
        let selected_x = u16::try_from(lines[selected_y][..selected_x].chars().count()).unwrap();
        let selected_y = u16::try_from(selected_y).unwrap();
        for x in [3, selected_x, selected_x + 20] {
            assert_eq!(
                buffer[(x, selected_y)].bg,
                theme.selection.bg.unwrap(),
                "column {x}"
            );
        }
        let hint_y = 1 + 36 - BELOW_UPPER - 2 - 1;
        let move_key = &buffer[(3, hint_y)];
        assert_eq!(move_key.symbol(), "↑"); // debris-exempt: the arrow is the key
        assert_eq!(move_key.fg, theme.hint_key.fg.unwrap());
        assert_eq!(
            Style::new().add_modifier(move_key.modifier),
            Style::new().add_modifier(theme.hint_key.add_modifier)
        );
        assert_ne!(theme.hint_key.fg, theme.hint_label.fg);
    }
}
