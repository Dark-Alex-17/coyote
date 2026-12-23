//! A list-and-detail pop-up body keyed by a typed row key, for areas built on the kit.

use crate::tui::popups::PopupKey;
use crate::tui::popups::kit::actions::ActionList;
use crate::tui::popups::kit::detail::{DetailPane, DetailView};
use crate::tui::popups::kit::frame::{Fold, HintLadder, HubFrame, hub_frame, hub_panes};
use crate::tui::popups::kit::list::{Column, FilterList, FilterListView, ListItem, ListRow};
use crate::tui::theme::Theme;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::Widget;

#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1811: tabs build on it"))]
pub(crate) enum HubItem<D> {
    Group(String),
    /// A row known to the caller by `key`; the row's own text key is what
    /// the filter matches and the selection follows across reloads.
    Row {
        key: D,
        row: ListRow,
    },
}

/// A filtered list beside the detail of its highlighted row, in the hub
/// frame, folding on a narrow screen.
pub(crate) struct Hub<D> {
    title: &'static str,
    command: &'static str,
    list_columns: u16,
    list: FilterList,
    keys: Vec<(String, D)>,
    fold: Fold,
}

#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1811: tabs build on it"))]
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
            command,
            list_columns,
            list: FilterList::new(columns),
            keys: Vec::new(),
            fold: Fold::default(),
        }
    }

    /// Replaces the rows, keeping the selection on its row if it is still
    /// listed.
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
            })
            .collect();
        self.list.set_items(items);
    }

    pub(crate) fn set_footer(&mut self, footer: Line<'static>) {
        self.list.set_footer(footer);
    }

    pub(crate) fn set_query(&mut self, query: String) {
        self.list.set_query(query);
    }

    /// The key of the highlighted row.
    pub(crate) fn selected(&self) -> Option<&D> {
        let selected = self.list.selected_key()?;
        self.keys
            .iter()
            .find(|(text, _)| text == selected)
            .map(|(_, key)| key)
    }

    pub(crate) fn detail_open(&self) -> bool {
        self.fold.detail_open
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
    pub(crate) fn render(
        &mut self,
        upper: Rect,
        buf: &mut Buffer,
        theme: &Theme,
        hints: HintLadder,
        detail: impl FnOnce(Option<&D>) -> (DetailPane, Option<ActionList>),
    ) {
        let frame = HubFrame {
            title: self.title,
            command: self.command,
            hints,
        };
        let body = hub_frame(upper, buf, &frame, theme);
        let panes = hub_panes(
            body,
            upper.width,
            self.list_columns,
            self.fold.detail_open,
            buf,
            theme,
        );
        if let Some(area) = panes.list {
            FilterListView {
                list: &mut self.list,
                theme,
            }
            .render(area, buf);
        }
        if let Some(area) = panes.detail {
            let (mut pane, actions) = detail(self.selected());
            DetailView {
                pane: &mut pane,
                actions: actions.as_ref(),
                theme,
            }
            .render(area, buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::popups::kit::actions::Action;
    use crate::tui::popups::kit::detail::Section;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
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
