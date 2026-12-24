//! A list-and-detail pop-up body keyed by a typed row key, for areas built on the kit.

use crate::tui::popups::PopupKey;
use crate::tui::popups::kit::actions::ActionList;
use crate::tui::popups::kit::detail::{DetailPane, DetailView};
use crate::tui::popups::kit::frame::{Fold, HintLadder, HubFrame, hub_frame, hub_panes};
use crate::tui::popups::kit::list::{
    Column, FilterList, FilterListView, ListItem, ListRow, StyledRow,
};
use crate::tui::theme::Theme;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::Widget;

pub(crate) enum HubItem<D> {
    #[cfg_attr(not(test), expect(dead_code, reason = "TASK-1824: Me tab headings"))]
    Group(String),
    /// A row known to the caller by `key`; the row's own text key is what
    /// the filter matches and the selection follows across reloads.
    #[cfg_attr(not(test), expect(dead_code, reason = "TASK-1824: Me tab settings"))]
    Row { key: D, row: ListRow },
    /// A `Row` whose cells each carry several styles.
    Styled { key: D, row: StyledRow },
}

/// A filtered list beside the detail of its highlighted row, in the hub
/// frame, folding on a narrow screen.
pub(crate) struct Hub<D> {
    title: &'static str,
    command: String,
    list_columns: u16,
    /// Rows kept above the list in its column, for the caller to draw.
    list_header: u16,
    list: FilterList,
    keys: Vec<(String, D)>,
    fold: Fold,
}

/// What a hub drew: its frame's body, the rows kept above the list, the
/// detail's area, and the detail pane as drawn, scrolled where it was.
pub(crate) struct Drawn {
    pub(crate) body: Rect,
    pub(crate) list_header: Option<Rect>,
    pub(crate) detail: Option<Rect>,
    pub(crate) pane: Option<DetailPane>,
}

impl<D> Hub<D> {
    /// `list_columns` is the list's width beside the detail.
    pub(crate) fn new(
        title: &'static str,
        command: &'static str,
        columns: Vec<Column>,
        list_columns: u16,
    ) -> Self {
        Self {
            title,
            command: command.to_string(),
            list_columns,
            list_header: 0,
            list: FilterList::new(columns),
            keys: Vec::new(),
            fold: Fold::default(),
        }
    }

    /// Draws the list in its compact form, as `FilterList::compact` does.
    pub(crate) fn compact(mut self) -> Self {
        self.list = self.list.compact();
        self
    }

    /// Replaces the rows, keeping the selection on its row if it is still
    /// listed. No two rows may share a text key: the typed key of the
    /// selection is looked up by it.
    pub(crate) fn set_rows(&mut self, items: Vec<HubItem<D>>) {
        self.keys.clear();
        let items = items
            .into_iter()
            .map(|item| match item {
                HubItem::Group(heading) => ListItem::Group(heading),
                HubItem::Row { key, row } => {
                    self.keys.push((row.key.clone(), key));
                    ListItem::Row(row)
                }
                HubItem::Styled { key, row } => {
                    self.keys.push((row.key.clone(), key));
                    ListItem::Styled(row)
                }
            })
            .collect();
        debug_assert!(
            self.keys
                .iter()
                .enumerate()
                .all(|(i, (text, _))| self.keys[..i].iter().all(|(seen, _)| seen != text)),
            "two hub rows share a text key"
        );
        self.list.set_items(items);
    }

    pub(crate) fn set_footer(&mut self, footer: Line<'static>) {
        self.list.set_footer(footer);
    }

    pub(crate) fn set_query(&mut self, query: String) {
        self.list.set_query(query);
    }

    /// Replaces what the frame shows at the right of its top border.
    pub(crate) fn set_command(&mut self, command: String) {
        self.command = command;
    }

    pub(crate) fn set_list_header(&mut self, rows: u16) {
        self.list_header = rows;
    }

    /// The key of the highlighted row.
    pub(crate) fn selected(&self) -> Option<&D> {
        let selected = self.list.selected_key()?;
        self.keys
            .iter()
            .find(|(text, _)| text == selected)
            .map(|(_, key)| key)
    }

    /// Highlights the row `key` names, if it is listed.
    pub(crate) fn select(&mut self, key: &D)
    where
        D: PartialEq,
    {
        if let Some((text, _)) = self.keys.iter().find(|(_, listed)| listed == key) {
            self.list.select(text);
        }
    }

    pub(crate) fn detail_open(&self) -> bool {
        self.fold.detail_open
    }

    /// Opens the detail, or gives it back, as Enter and Esc do on a narrow
    /// screen; on a wide one it records which pane has the keys.
    pub(crate) fn set_detail_open(&mut self, open: bool) {
        self.fold.detail_open = open;
    }

    /// Whether the filter has the keys, so letters type into it.
    pub(crate) fn filtering(&self) -> bool {
        self.list.filtering()
    }

    /// Takes the keys the fold or the list has a use for on a screen
    /// `screen_columns` wide. While the filter has the keys only the list
    /// gets them, so Enter closes the filter rather than opening the detail.
    pub(crate) fn on_key(&mut self, key: PopupKey, screen_columns: u16) -> bool {
        if self.list.filtering() {
            return self.list.on_key(key);
        }
        self.fold.on_key(key, screen_columns) || self.list.on_key(key)
    }

    /// Draws the frame with `hints` in `upper`, the list, and the detail
    /// `detail` builds for the highlighted row's key. The detail is built
    /// after the list is drawn, since drawing the list can move the
    /// selection.
    #[cfg(test)]
    pub(crate) fn render(
        &mut self,
        upper: Rect,
        buf: &mut Buffer,
        theme: &Theme,
        hints: HintLadder,
        detail: impl FnOnce(Option<&D>) -> (DetailPane, Option<ActionList>),
    ) {
        self.render_in(upper, buf, theme, hints, |body, _| Some(body), detail);
    }

    /// `render`, with `chrome` drawing what the frame holds above the
    /// panes, such as a tab strip: it is handed the frame's body and gives
    /// back the rows left for the panes, `None` to draw none. Gives back
    /// the frame's body.
    #[cfg(test)]
    pub(crate) fn render_in(
        &mut self,
        upper: Rect,
        buf: &mut Buffer,
        theme: &Theme,
        hints: HintLadder,
        chrome: impl FnOnce(Rect, &mut Buffer) -> Option<Rect>,
        detail: impl FnOnce(Option<&D>) -> (DetailPane, Option<ActionList>),
    ) -> Rect {
        self.render_panes(upper, buf, theme, hints, chrome, detail)
            .body
    }

    /// `render_in`, giving back all it drew.
    pub(crate) fn render_panes(
        &mut self,
        upper: Rect,
        buf: &mut Buffer,
        theme: &Theme,
        hints: HintLadder,
        chrome: impl FnOnce(Rect, &mut Buffer) -> Option<Rect>,
        detail: impl FnOnce(Option<&D>) -> (DetailPane, Option<ActionList>),
    ) -> Drawn {
        let frame = HubFrame {
            title: self.title,
            command: &self.command,
            hints,
        };
        let body = hub_frame(upper, buf, &frame, theme);
        let mut drawn = Drawn {
            body,
            list_header: None,
            detail: None,
            pane: None,
        };
        let Some(panes_area) = chrome(body, buf) else {
            return drawn;
        };
        let panes = hub_panes(
            panes_area,
            upper.width,
            self.list_columns,
            self.fold.detail_open,
            buf,
            theme,
        );
        if let Some(area) = panes.list {
            let rows = self.list_header.min(area.height);
            if rows > 0 {
                drawn.list_header = Some(Rect {
                    height: rows,
                    ..area
                });
            }
            FilterListView {
                list: &mut self.list,
                theme,
            }
            .render(
                Rect {
                    y: area.y + rows,
                    height: area.height - rows,
                    ..area
                },
                buf,
            );
        }
        if let Some(area) = panes.detail {
            let (mut pane, actions) = detail(self.selected());
            DetailView {
                pane: &mut pane,
                actions: actions.as_ref(),
                theme,
            }
            .render(area, buf);
            drawn.detail = Some(area);
            drawn.pane = Some(pane);
        }
        drawn
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::popups::kit::actions::Action;
    use crate::tui::popups::kit::detail::Section;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::Style;
    use ratatui::text::Span;
    use serial_test::serial;

    const MOVE: &str = "↑↓ move"; // debris-exempt: the arrows are the keys
    const WIDE_HINTS: HintLadder = &[
        &[MOVE, "/ filter", "c to composer", "? keys", "Esc close"],
        &[MOVE, "Esc close"],
    ];
    /// Rows under the pop-up's area: the hint row, the composer and the
    /// status line of the screen it is drawn over.
    const BELOW_UPPER: u16 = 8;
    const CLIENTS_120X36: &str =
        include_str!("../snapshots/coyote__tui__popups__clients__tests__clients_120x36.snap");

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Client {
        OpenAi,
        Claude,
        Gemini,
        Local,
    }

    fn row(key: Client, cells: [&str; 5]) -> HubItem<Client> {
        HubItem::Row {
            key,
            row: ListRow {
                key: cells[0].to_string(),
                cells: cells.map(|cell| Span::raw(cell.to_string())).to_vec(),
                faded: false,
            },
        }
    }

    fn clients_hub() -> Hub<Client> {
        let mut hub = Hub::new(
            "Clients",
            "/client · Alt+O c",
            vec![
                Column::fixed("Client", 10),
                Column::fixed("Provider", 17),
                Column::fixed("Auth", 7),
                Column::flex("State"),
                Column::fixed("Models", 6).right_aligned(),
            ],
            60,
        );
        hub.set_rows(vec![
            row(
                Client::OpenAi,
                ["openai", "OpenAI", "API key", "✓ key set", "12"],
            ),
            row(
                Client::Claude,
                ["claude", "Claude", "OAuth", "✓ signed in", "9"],
            ),
            row(
                Client::Gemini,
                ["gemini", "Gemini", "OAuth", "needs sign-in", "7"],
            ),
            row(
                Client::Local,
                ["local", "OpenAI-compatible", "none", "-", "3"],
            ),
        ]);
        hub.set_footer(Line::raw("4 clients · 'openai' = current model's client"));
        hub
    }

    fn gemini_detail() -> (DetailPane, Option<ActionList>) {
        let pane = DetailPane::new("gemini")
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
        (pane, Some(actions))
    }

    /// Draws `hub` and gives back the screen's text and the key the detail
    /// was built for, `None` inside when no detail was drawn.
    fn draw(hub: &mut Hub<Client>, width: u16, height: u16) -> (String, Option<Option<Client>>) {
        let theme = Theme::fallback(true);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut shown = None;
        terminal
            .draw(|frame| {
                let upper = Rect {
                    height: height - BELOW_UPPER,
                    ..frame.area()
                };
                hub.render(upper, frame.buffer_mut(), &theme, WIDE_HINTS, |key| {
                    shown = Some(key.copied());
                    gemini_detail()
                });
            })
            .unwrap();
        (terminal.backend().to_string(), shown)
    }

    #[test]
    #[serial]
    fn a_clients_hub_draws_the_clients_screen() {
        let mut hub = clients_hub();
        assert!(hub.on_key(PopupKey::Down, 120));
        assert!(hub.on_key(PopupKey::Down, 120));
        let (text, shown) = draw(&mut hub, 120, 36);
        let expected = CLIENTS_120X36
            .splitn(3, "---\n")
            .nth(2)
            .expect("the snapshot has an insta header");
        assert_eq!(text.trim_end_matches('\n'), expected.trim_end_matches('\n'));
        assert_eq!(shown, Some(Some(Client::Gemini)));
    }

    #[test]
    fn the_selection_gives_the_typed_key_and_follows_down() {
        let mut hub = clients_hub();
        assert_eq!(hub.selected(), Some(&Client::OpenAi));
        assert!(hub.on_key(PopupKey::Down, 120));
        assert_eq!(hub.selected(), Some(&Client::Claude));

        hub.set_query("local".to_string());
        assert_eq!(hub.selected(), Some(&Client::Local));
        hub.set_query(String::new());
        hub.set_rows(vec![HubItem::Group("Configured".to_string())]);
        assert_eq!(hub.selected(), None);
    }

    fn fruit_hub() -> Hub<u8> {
        let mut hub = Hub::new("Fruit", "/fruit", vec![Column::flex("")], 30);
        hub.set_rows(vec![
            HubItem::Styled {
                key: 1,
                row: StyledRow {
                    key: "apple".to_string(),
                    cells: vec![Line::from(vec![Span::raw("* "), Span::raw("apple")])],
                },
            },
            HubItem::Styled {
                key: 2,
                row: StyledRow {
                    key: "pear".to_string(),
                    cells: vec![Line::raw("pear")],
                },
            },
        ]);
        hub
    }

    /// The screen's rows from column `x` on.
    fn rows_from(buf: &Buffer, x: u16) -> Vec<String> {
        (0..buf.area.height)
            .map(|y| (x..buf.area.width).map(|x| buf[(x, y)].symbol()).collect())
            .collect()
    }

    #[test]
    fn chrome_draws_above_the_panes_inside_the_frame() {
        let mut hub = fruit_hub();
        hub.set_command("ripe".to_string());
        assert!(hub.on_key(PopupKey::Down, 80));
        assert_eq!(hub.selected(), Some(&2));
        let theme = Theme::fallback(true);
        let mut buf = Buffer::empty(Rect::new(0, 0, 80, 16));
        let body = hub.render_in(
            buf.area,
            &mut buf,
            &theme,
            WIDE_HINTS,
            |body, buf| {
                buf.set_string(body.x, body.y, "HEAD", Style::new());
                Some(Rect {
                    y: body.y + 1,
                    height: body.height - 1,
                    ..body
                })
            },
            |_| (DetailPane::new("pear"), None),
        );
        let rows = rows_from(&buf, body.x);
        let top = usize::from(body.y);
        assert!(rows[top - 1].contains(" ripe "), "{}", rows[top - 1]);
        assert!(rows[top].starts_with("HEAD"), "{}", rows[top]);
        assert!(rows[top + 1].starts_with("  * apple"), "{}", rows[top + 1]);
        assert!(rows[top + 2].starts_with("▸ pear"), "{}", rows[top + 2]); // debris-exempt: the fold glyph is drawn
    }

    #[test]
    fn chrome_that_gives_back_no_rows_draws_no_panes() {
        let mut hub = fruit_hub();
        let theme = Theme::fallback(true);
        let mut buf = Buffer::empty(Rect::new(0, 0, 80, 16));
        hub.render_in(
            buf.area,
            &mut buf,
            &theme,
            WIDE_HINTS,
            |_, _| None,
            |_| panic!("no detail is drawn without panes"),
        );
        let rows = rows_from(&buf, 0);
        assert!(rows.iter().any(|row| row.contains(" Fruit ")));
        assert!(!rows.iter().any(|row| row.contains("apple")));
    }

    /// The header rows come out of the list's column only: the detail
    /// beside it starts on the header's top row.
    #[test]
    fn a_list_header_keeps_rows_over_the_list_and_not_the_detail() {
        let mut hub = fruit_hub();
        assert!(hub.on_key(PopupKey::Down, 120));
        let theme = Theme::fallback(true);
        for rows in [0, 2] {
            hub.set_list_header(rows);
            let mut buf = Buffer::empty(Rect::new(0, 0, 120, 16));
            let drawn = hub.render_panes(
                buf.area,
                &mut buf,
                &theme,
                WIDE_HINTS,
                |body, _| Some(body),
                |_| (DetailPane::new("pear"), None),
            );
            let detail = drawn.detail.expect("a wide screen draws the detail");
            assert!(drawn.pane.is_some());
            let screen = rows_from(&buf, drawn.body.x);
            let first = usize::from(drawn.body.y + rows);
            assert!(screen[first].starts_with("  * apple"), "{}", screen[first]);
            assert_eq!(detail.y, drawn.body.y);
            match drawn.list_header {
                Some(header) => {
                    assert_eq!((header.y, header.height), (drawn.body.y, rows));
                }
                None => assert_eq!(rows, 0),
            }
        }
    }

    #[test]
    fn select_highlights_a_listed_row_by_its_key() {
        let mut hub = fruit_hub();
        hub.select(&2);
        assert_eq!(hub.selected(), Some(&2));
        hub.select(&9);
        assert_eq!(hub.selected(), Some(&2));
        hub.select(&1);
        assert_eq!(hub.selected(), Some(&1));
    }

    /// On a narrow screen Enter opens the detail in the list's place and
    /// Esc goes back; while filtering, Enter only closes the filter.
    #[test]
    fn a_narrow_screen_opens_the_detail_on_enter() {
        let mut hub = clients_hub();
        assert!(hub.on_key(PopupKey::Down, 80));
        let (_, shown) = draw(&mut hub, 80, 24);
        assert_eq!(shown, None);

        assert!(hub.on_key(PopupKey::Enter, 80));
        assert!(hub.detail_open());
        let (text, shown) = draw(&mut hub, 80, 24);
        assert_eq!(shown, Some(Some(Client::Claude)));
        assert!(text.contains("Models (7)"), "{text}");
        assert!(!text.contains("OpenAI-compatible"), "{text}");

        assert!(hub.on_key(PopupKey::Esc, 80));
        assert!(!hub.detail_open());
        assert!(hub.on_key(PopupKey::Filter, 80));
        assert!(hub.filtering());
        assert!(hub.on_key(PopupKey::Enter, 80));
        assert!(!hub.filtering());
        assert!(!hub.detail_open());
    }
}
