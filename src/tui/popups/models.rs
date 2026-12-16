//! The models pop-up: the chat models `.model` offers, by client, and
//! Enter to switch to one.

use super::kit::Banner;
use super::kit::detail::{DetailPane, DetailView};
use super::kit::frame::{HubFrame, hub_frame};
use super::kit::list::{Column, FilterList, FilterListView, ListItem, ListRow};
use super::run::result_banner;
use super::{OpenOpts, PopupCx, PopupKey, PopupOutcome, RunResult};
use crate::client::Model;
use crate::config::RequestContext;
use crate::tui::keys::PopupPane;
use crate::tui::theme::Theme;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use std::cell::RefCell;
use unicode_width::UnicodeWidthStr;

pub(crate) const OPENS_ON_BARE_COMMAND: bool = true;

const TITLE: &str = "Models";
const COMMAND: &str = "/model · Alt+O o";
/// Hint rows, widest first, their entries two spaces apart.
const HINTS: [&str; 2] = [
    "↑↓ move  / filter  Enter use  c to composer  ? keys  Esc close", // debris-exempt: the arrows are the keys
    "↑↓ move  Enter use  ? keys  Esc close", // debris-exempt: the arrows are the keys
];
/// The narrowest list that keeps the prices and reasoning levels; a
/// narrower one gives their room to the model ids.
const FULL_LIST_COLUMNS: u16 = 100;
const COLUMNS: [Column; 8] = [
    Column::fixed("", 1),
    Column::flex("Model"),
    Column::fixed("Context", 8).right_aligned(),
    Column::fixed("Output", 7).right_aligned(),
    Column::fixed("$/M in", 7)
        .right_aligned()
        .hidden_below(FULL_LIST_COLUMNS),
    Column::fixed("$/M out", 7)
        .right_aligned()
        .hidden_below(FULL_LIST_COLUMNS),
    Column::fixed("Can", 6),
    Column::fixed("Reasoning", 16).hidden_below(FULL_LIST_COLUMNS),
];
const CURRENT_MARK: &str = "●";
const UNKNOWN: &str = "-";
const NEEDS_SIGN_IN: &str = " (needs sign-in)";
/// The banner's pane draws an untitled header row and a blank before it.
const BANNER_LEAD_ROWS: u16 = 2;

#[derive(Debug, Default)]
pub(crate) struct Data {
    models: Vec<Model>,
    current: String,
    /// What a switch applies to, as `session 'name'`; `None` for the
    /// context's own model.
    scope: Option<String>,
    /// Clients set up for OAuth that have no saved token.
    signed_out: Vec<String>,
}

#[derive(Debug, Default)]
pub(crate) struct Detail {}

pub(crate) async fn load(ctx: &RequestContext) -> anyhow::Result<Data> {
    Ok(Data {
        models: ctx.chat_models(),
        current: ctx.current_model().id(),
        scope: ctx.model_switch_scope(),
        signed_out: ctx.clients_needing_sign_in(),
    })
}

pub(crate) async fn load_detail(_ctx: &RequestContext, _key: &str) -> anyhow::Result<Detail> {
    Ok(Detail::default())
}

pub(crate) struct State {
    loaded: bool,
    current: String,
    scope: Option<String>,
    /// What the last refused switch said, until the next key.
    banner: Option<Banner>,
    // The kit's list draws through `&mut`, keeping the page size for the
    // next key, while a pop-up draws through `&self`. Boxed to keep this
    // pop-up's variant of `Popup` small.
    list: Box<RefCell<FilterList>>,
}

impl State {
    pub(crate) fn new(opts: OpenOpts) -> Self {
        let mut list = FilterList::new(COLUMNS.to_vec()).ranked();
        if let Some(filter) = opts.filter {
            list.set_query(filter);
        }
        Self {
            loaded: false,
            current: String::new(),
            scope: None,
            banner: None,
            list: Box::new(RefCell::new(list)),
        }
    }

    /// Lists the models grouped by client, each run of one client's
    /// models under its heading, keeping the order `.model` completes
    /// them in.
    pub(crate) fn set_data(&mut self, data: Data) {
        let mut items = Vec::new();
        let mut client = None;
        for model in &data.models {
            if client != Some(model.client_name()) {
                client = Some(model.client_name());
                let mut heading = model.client_name().to_string();
                if data
                    .signed_out
                    .iter()
                    .any(|name| name == model.client_name())
                {
                    heading.push_str(NEEDS_SIGN_IN);
                }
                items.push(ListItem::Group(heading));
            }
            items.push(ListItem::Row(model_row(model, &data.current)));
        }
        self.list.get_mut().set_items(items);
        self.current = data.current;
        self.scope = data.scope;
        self.loaded = true;
    }

    /// The current model, how to switch and what a switch applies to,
    /// leaving out how to switch when the whole line does not fit.
    fn footer(&self, width: u16) -> Line<'static> {
        let current = format!("current {}", self.current);
        let scope = self
            .scope
            .as_ref()
            .map(|scope| format!(" · applies to {scope}"))
            .unwrap_or_default();
        let full = format!("{current} · Enter use (.model <id>){scope}");
        if full.width() <= usize::from(width) {
            Line::raw(full)
        } else {
            Line::raw(format!("{current}{scope}"))
        }
    }

    pub(crate) fn set_detail(&mut self, _key: &str, _detail: Detail) {}

    /// Enter switches to the highlighted model and `c` puts its line in
    /// the composer; while the filter has the keys they go to it.
    pub(crate) fn on_key(&mut self, key: PopupKey, _cx: &PopupCx) -> PopupOutcome {
        self.banner = None;
        let list = self.list.get_mut();
        if !self.loaded {
            return match key {
                PopupKey::Esc => PopupOutcome::Close,
                _ => PopupOutcome::None,
            };
        }
        if list.filtering() {
            list.on_key(key);
            return PopupOutcome::None;
        }
        let line = list.selected_key().map(|id| format!(".model {id}"));
        match key {
            PopupKey::Enter => line.map_or(PopupOutcome::None, PopupOutcome::Leave),
            PopupKey::Act('c') => line.map_or(PopupOutcome::None, PopupOutcome::ToComposer),
            PopupKey::Esc if !list.on_key(key) => PopupOutcome::Close,
            _ => {
                list.on_key(key);
                PopupOutcome::None
            }
        }
    }

    /// Only a refused switch comes back here, as this pop-up runs nothing
    /// itself.
    pub(crate) fn on_result(&mut self, result: RunResult) {
        self.banner = result_banner(&result);
    }

    pub(crate) fn pane(&self) -> PopupPane {
        if self.list.borrow().filtering() {
            PopupPane::Filter
        } else {
            PopupPane::List
        }
    }

    /// The list in the hub frame, with the banner under it while there
    /// is one.
    pub(crate) fn render(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        if !self.loaded {
            super::draw_loading(frame, area, theme);
            return;
        }
        let entries: Vec<Vec<&'static str>> = HINTS
            .iter()
            .map(|hint| hint.split("  ").collect())
            .collect();
        let ladder: Vec<&[&'static str]> = entries.iter().map(Vec::as_slice).collect();
        let buf = frame.buffer_mut();
        let hub = HubFrame {
            title: TITLE,
            command: COMMAND,
            hints: &ladder,
        };
        let body = hub_frame(area, buf, &hub, theme);
        let mut list_area = Rect {
            width: body.width.saturating_sub(1),
            ..body
        };
        if let Some(banner) = &self.banner {
            let wanted = usize::from(BANNER_LEAD_ROWS) + banner.paragraphs.len();
            let rows = u16::try_from(wanted)
                .unwrap_or(u16::MAX)
                .min(body.height / 2);
            list_area.height -= rows;
            let mut pane = DetailPane::new("");
            pane.set_banner(Some(banner.clone()));
            DetailView {
                pane: &mut pane,
                actions: None,
                theme,
            }
            .render(
                Rect {
                    y: list_area.bottom(),
                    height: rows,
                    ..body
                },
                buf,
            );
        }
        let mut list = self.list.borrow_mut();
        list.set_footer(self.footer(list_area.width));
        FilterListView {
            list: &mut list,
            theme,
        }
        .render(list_area, buf);
    }

    pub(crate) fn hint(&self, width: u16) -> &'static str {
        let width = usize::from(width);
        HINTS
            .iter()
            .find(|hint| hint.width() <= width)
            .unwrap_or(&HINTS[HINTS.len() - 1])
    }
}

fn model_row(model: &Model, current: &str) -> ListRow {
    let id = model.id();
    let mark = if id == current { CURRENT_MARK } else { "" };
    let prices = model.prices_for(0);
    let reasoning = model.reasoning_levels().join(" ");
    let cells = [
        mark.to_string(),
        id.clone(),
        tokens(model.max_input_tokens()),
        tokens(
            model
                .max_output_tokens()
                .and_then(|max| usize::try_from(max).ok()),
        ),
        price(prices.input),
        price(prices.output),
        model.capability_glyphs(),
        if reasoning.is_empty() {
            UNKNOWN.to_string()
        } else {
            reasoning
        },
    ];
    ListRow {
        key: id,
        cells: cells.into_iter().map(Span::raw).collect(),
        faded: false,
    }
}

/// `1M`, `65k`, or the plain count under a thousand.
fn tokens(count: Option<usize>) -> String {
    match count {
        None => UNKNOWN.to_string(),
        Some(count) if count >= 1_000_000 => format!("{}M", count / 1_000_000),
        Some(count) if count >= 1_000 => format!("{}k", count / 1_000),
        Some(count) => count.to_string(),
    }
}

/// Dollars per million tokens, to the cent.
fn price(price: Option<f64>) -> String {
    price.map_or_else(|| UNKNOWN.to_string(), |price| format!("{price:.2}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::ModelData;
    use crate::config::{AppConfig, AppState, WorkingMode};
    use crate::prompt::PromptMemory;
    use crate::tui::events::{Clock, ManualClock};
    use crate::tui::popups::run::WAIT_FOR_REPLY;
    use crate::tui::popups::{Popup, PopupId};
    use crate::tui::{App, Command, FooterInfo};
    use crate::utils::fuzzy_filter;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::sync::Arc;

    const SIZES: [(u16, u16); 2] = [(120, 36), (80, 24)];
    const CX: PopupCx = PopupCx {
        width: 120,
        turn_running: false,
        run_in_flight: false,
    };

    fn app() -> App {
        let config = Arc::new(AppConfig {
            highlight: false,
            save_shell_history: false,
            ..Default::default()
        });
        let footer = FooterInfo {
            model: "openai:gpt-4.1".to_string(),
            ..FooterInfo::default()
        };
        let clock = Arc::new(ManualClock::new()) as Arc<dyn Clock>;
        let mut app = App::new(clock, config, Arc::new(PromptMemory::default()), footer).unwrap();
        app.set_no_color(true);
        app.control = Some(Arc::new(RequestContext::new(
            Arc::new(AppState::test_default()),
            WorkingMode::Repl,
        )));
        app
    }

    fn chat(
        name: &str,
        context: usize,
        output: isize,
        prices: (f64, f64),
        reasoning: &[&str],
    ) -> ModelData {
        ModelData {
            max_input_tokens: Some(context),
            max_output_tokens: Some(output),
            input_price: Some(prices.0),
            output_price: Some(prices.1),
            supports_vision: true,
            supports_function_calling: true,
            reasoning_levels: reasoning.iter().map(|level| level.to_string()).collect(),
            ..ModelData::new(name)
        }
    }

    fn models() -> Vec<Model> {
        let reasoning = ["low", "medium", "high"];
        let mut models = Model::from_config(
            "openai",
            &[
                chat("gpt-4.1", 1_047_576, 32_768, (2.0, 8.0), &[]),
                ModelData::new("gpt-legacy"),
            ],
        );
        models.extend(Model::from_config(
            "gemini",
            &[
                chat(
                    "gemini-2.5-flash",
                    1_048_576,
                    65_536,
                    (0.3, 2.5),
                    &reasoning,
                ),
                chat("gemini-2.0-flash", 1_048_576, 8_192, (0.1, 0.4), &[]),
                chat("gemini-2.0-flash-lite", 1_048_576, 8_192, (0.075, 0.3), &[]),
                chat(
                    "gemini-2.5-pro",
                    1_048_576,
                    65_536,
                    (1.25, 10.0),
                    &reasoning,
                ),
            ],
        ));
        models.extend(Model::from_config(
            "openrouter",
            &[chat(
                "google/gemini-2.5-flash",
                1_048_576,
                65_536,
                (0.3, 2.5),
                &reasoning,
            )],
        ));
        models
    }

    fn data() -> Data {
        Data {
            models: models(),
            current: "openai:gpt-4.1".to_string(),
            scope: Some("session 'parser-fix'".to_string()),
            signed_out: vec!["gemini".to_string()],
        }
    }

    fn loaded(filter: Option<&str>) -> State {
        let mut state = State::new(OpenOpts {
            filter: filter.map(str::to_string),
        });
        state.set_data(data());
        state
    }

    /// The keys of the rows shown, top to bottom, read by moving down
    /// from the first.
    fn shown_keys(state: &mut State) -> Vec<String> {
        let list = state.list.get_mut();
        let mut keys: Vec<String> = list
            .selected_key()
            .map(str::to_string)
            .into_iter()
            .collect();
        loop {
            list.on_key(PopupKey::Down);
            let key = list.selected_key().map(str::to_string);
            if key.as_ref() == keys.last() {
                return keys;
            }
            keys.extend(key);
        }
    }

    /// The Models pop-up open in `app` with the fixture's data.
    fn open(app: &mut App) {
        app.open_popup(PopupId::Models, None);
        state(app).set_data(data());
    }

    fn state(app: &mut App) -> &mut State {
        match app.open_popup_mut(PopupId::Models) {
            Some(Popup::Models(state)) => state,
            _ => panic!("the models pop-up is not open"),
        }
    }

    fn press(app: &mut App, code: KeyCode) -> Option<Command> {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            press(app, KeyCode::Char(c));
        }
    }

    fn screen(app: &mut App, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect()
            })
            .collect()
    }

    /// The rows as they show, a double-width symbol taking the cell it
    /// hides as well.
    fn shown_screen(app: &mut App, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                let mut row = String::new();
                let mut x = 0;
                while x < buffer.area.width {
                    let symbol = buffer[(x, y)].symbol();
                    row.push_str(symbol);
                    x += u16::try_from(symbol.width().max(1)).unwrap();
                }
                row
            })
            .collect()
    }

    /// Snapshots the screen at both sizes, checking the pop-up's border
    /// and the status row show `hint` whole.
    fn assert_screens(app: &mut App, name: &str, hint: &str) {
        for (width, height) in SIZES {
            let rows = screen(app, width, height);
            let framed = format!(" {hint} ");
            assert!(
                rows.iter().any(|row| row.contains(&framed)),
                "the frame's hint is cut:\n{}",
                rows.join("\n")
            );
            assert!(
                rows.iter().any(|row| row.trim() == hint),
                "the status row's hint is cut:\n{}",
                rows.join("\n")
            );
            insta::assert_snapshot!(format!("{name}_{width}x{height}"), rows.join("\n"));
        }
    }

    #[test]
    fn a_bare_model_command_opens_the_popup() {
        let mut app = app();
        app.set_composer_text(".model");
        assert!(press(&mut app, KeyCode::Enter).is_none());
        assert_eq!(app.top_popup(), Some(PopupId::Models));
        assert_eq!(app.composer_text(), "");
    }

    #[test]
    fn models_unfiltered_snapshots() {
        let mut app = app();
        open(&mut app);
        assert_screens(&mut app, "models", HINTS[0]);
    }

    #[test]
    fn models_filtered_snapshots() {
        let mut app = app();
        open(&mut app);
        press(&mut app, KeyCode::Char('/'));
        type_text(&mut app, "flash");
        assert_eq!(state(&mut app).pane(), PopupPane::Filter);
        assert_screens(&mut app, "models_filtered", HINTS[0]);
    }

    /// A switch refused while a reply runs shows why inside the pop-up,
    /// which stays open.
    #[test]
    fn models_result_banner_snapshots() {
        let mut app = app();
        open(&mut app);
        app.hand_popup_result(PopupId::Models, String::new(), Some(WAIT_FOR_REPLY.into()));
        assert_screens(&mut app, "models_result", HINTS[0]);
        press(&mut app, KeyCode::Down);
        assert!(state(&mut app).banner.is_none());
    }

    /// Every row's `Can` and `Reasoning` cells start at the columns of
    /// their labels, whatever the width of the glyphs before them. The
    /// rows are read top to bottom, in the fixture's order. The narrow
    /// width hides `Reasoning`, so only `Can` is checked there.
    #[test]
    fn the_capability_and_reasoning_columns_line_up() {
        let mut app = app();
        open(&mut app);
        for (width, height) in SIZES {
            let rows = shown_screen(&mut app, width, height);
            let column_of = |row: &str, text: &str| {
                let at = row
                    .find(text)
                    .unwrap_or_else(|| panic!("{text:?} in {row:?}"));
                row[..at].width()
            };
            let header_at = rows.iter().position(|row| row.contains(" Can ")).unwrap();
            let header = &rows[header_at];
            let can = column_of(header, " Can ") + 1;
            let reasoning = header
                .contains("Reasoning")
                .then(|| column_of(header, "Reasoning"));
            assert_eq!(reasoning.is_some(), width >= 120, "{header}");
            let model_rows = rows[header_at + 1..]
                .iter()
                .take_while(|row| !row.contains("current "))
                .filter(|row| {
                    !row.contains("── ") && !row.trim().trim_matches('│').trim().is_empty()
                });
            let mut checked = 0;
            for (model, row) in models().iter().zip(model_rows) {
                let glyphs = model.capability_glyphs();
                let levels = model.reasoning_levels().join(" ");
                let levels = if levels.is_empty() { "-" } else { &levels };
                let cells_from = |column: usize| {
                    let mut start = 0;
                    for (at, _) in row.char_indices() {
                        if row[..at].width() >= column {
                            start = at;
                            break;
                        }
                    }
                    &row[start..]
                };
                assert!(cells_from(can).starts_with(&glyphs), "{width}: {row}");
                if let Some(reasoning) = reasoning {
                    assert!(cells_from(reasoning).starts_with(levels), "{width}: {row}");
                }
                checked += 1;
            }
            assert!(
                checked >= 5,
                "{width}x{height} showed {checked} model rows:\n{}",
                rows.join("\n")
            );
        }
    }

    #[test]
    fn the_rows_group_by_client_and_show_their_figures() {
        let mut app = app();
        open(&mut app);
        let rows: Vec<String> = shown_screen(&mut app, 120, 36)
            .iter()
            .map(|row| row.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
        let shown = |text: &str| rows.iter().any(|row| row.contains(text));
        assert!(shown("── gemini (needs sign-in) ──"));
        assert!(shown("── openrouter ──"));
        assert!(shown("── openai ──"));
        assert!(shown(
            "gemini:gemini-2.5-flash 1M 65k 0.30 2.50 👁 ⚒ 🧠 low medium high"
        ));
        assert!(shown("gemini:gemini-2.0-flash-lite 1M 8k 0.07 0.30 👁 ⚒ -"));
        assert!(shown("● openai:gpt-4.1"));
        assert!(shown("openai:gpt-legacy - - - - -"));
        assert!(shown(
            "current openai:gpt-4.1 · Enter use (.model <id>) · applies to session 'parser-fix'"
        ));
        let narrow = shown_screen(&mut app, 80, 24);
        assert!(
            narrow.iter().any(
                |row| row.contains("current openai:gpt-4.1 · applies to session 'parser-fix' ")
            ),
            "{}",
            narrow.join("\n")
        );
    }

    #[test]
    fn short_counts_and_prices() {
        assert_eq!(tokens(Some(1_048_576)), "1M");
        assert_eq!(tokens(Some(65_536)), "65k");
        assert_eq!(tokens(Some(8_192)), "8k");
        assert_eq!(tokens(Some(999)), "999");
        assert_eq!(tokens(None), "-");
        assert_eq!(price(Some(0.3)), "0.30");
        assert_eq!(price(Some(10.0)), "10.00");
        assert_eq!(price(None), "-");
    }

    /// With a filter the rows run in the order `.model` completion offers
    /// for the same text: `fuzzy_filter` over each model's id and
    /// description, as `RequestContext::repl_complete` builds them.
    #[test]
    fn a_filter_lists_the_models_in_the_completion_order() {
        for query in ["flash", "gem25", "gpt", "2.0"] {
            let rows: Vec<(String, Option<String>)> = models()
                .iter()
                .map(|model| (model.id(), Some(model.description())))
                .collect();
            let completion: Vec<String> = fuzzy_filter(rows, |row| row.0.as_str(), query)
                .into_iter()
                .map(|row| row.0)
                .collect();
            assert!(completion.len() >= 2, "{query} matches too little");
            let mut state = loaded(None);
            state.list.get_mut().set_query(query.to_string());
            assert_eq!(shown_keys(&mut state), completion, "{query}");
        }
    }

    #[test]
    fn a_filter_from_the_opener_is_set_on_open() {
        let mut state = loaded(Some("openrouter:"));
        assert_eq!(
            shown_keys(&mut state),
            ["openrouter:google/gemini-2.5-flash"]
        );
        assert_eq!(state.pane(), PopupPane::List);
    }

    /// Enter is a Leave with the `.model` line and `c` a ToComposer with
    /// it; no action runs a `PopupJob`. The id goes in as it is, since
    /// the `.model` command takes the rest of its line unquoted.
    #[test]
    fn enter_uses_the_model_and_c_puts_its_line_in_the_composer() {
        let mut state = loaded(None);
        let mut odd = Model::from_config("local", &[ModelData::new("my \"odd\" model")]);
        let mut data = data();
        data.models.append(&mut odd);
        state.set_data(data);
        let list = state.list.get_mut();
        list.set_query("odd".to_string());

        assert!(matches!(
            state.on_key(PopupKey::Enter, &CX),
            PopupOutcome::Leave(line) if line == ".model local:my \"odd\" model"
        ));
        assert!(matches!(
            state.on_key(PopupKey::Act('c'), &CX),
            PopupOutcome::ToComposer(line) if line == ".model local:my \"odd\" model"
        ));
    }

    /// Every key, in the list and in the filter, each pressed on a fresh
    /// pop-up so a key that closes or leaves does not hide the next.
    #[test]
    fn no_key_runs_a_popup_job() {
        let text = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
        let keys: Vec<PopupKey> = [
            PopupKey::Enter,
            PopupKey::Space,
            PopupKey::Tab,
            PopupKey::BackTab,
            PopupKey::Up,
            PopupKey::Down,
            PopupKey::PageUp,
            PopupKey::PageDown,
            PopupKey::Left,
            PopupKey::Right,
            PopupKey::Filter,
            PopupKey::Esc,
            PopupKey::Text(text),
        ]
        .into_iter()
        .chain(('!'..='~').map(PopupKey::Act))
        .collect();
        for pane in [PopupPane::List, PopupPane::Filter] {
            for &key in &keys {
                let mut state = loaded(None);
                if pane == PopupPane::Filter {
                    state.on_key(PopupKey::Filter, &CX);
                }
                assert_eq!(state.pane(), pane);
                assert!(
                    !matches!(state.on_key(key, &CX), PopupOutcome::Run(_)),
                    "{key:?} in {pane:?} ran a job"
                );
            }
        }
    }

    /// A filtered Enter hands the keys back to the list, and the next
    /// Enter sends the top match's `.model` line.
    #[test]
    fn enter_after_a_filter_sends_the_top_match() {
        let top = shown_keys(&mut loaded(Some("flash"))).remove(0);
        let mut app = app();
        open(&mut app);
        press(&mut app, KeyCode::Char('/'));
        type_text(&mut app, "flash");
        assert!(press(&mut app, KeyCode::Enter).is_none());
        assert!(matches!(
            press(&mut app, KeyCode::Enter),
            Some(Command::Submit(line, files)) if line == format!(".model {top}") && files.is_empty()
        ));
    }

    /// Esc first leaves and clears the filter, then closes; letters typed
    /// into the filter are never actions.
    #[test]
    fn esc_clears_the_filter_before_it_closes() {
        let mut state = loaded(None);
        assert!(matches!(
            state.on_key(PopupKey::Filter, &CX),
            PopupOutcome::None
        ));
        let c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE);
        assert!(matches!(
            state.on_key(PopupKey::Text(c), &CX),
            PopupOutcome::None
        ));
        assert!(matches!(
            state.on_key(PopupKey::Esc, &CX),
            PopupOutcome::None
        ));
        assert_eq!(state.pane(), PopupPane::List);
        assert!(matches!(
            state.on_key(PopupKey::Esc, &CX),
            PopupOutcome::Close
        ));
    }

    #[test]
    fn the_hint_narrows_with_the_screen() {
        let state = loaded(None);
        assert_eq!(state.hint(120), HINTS[0]);
        assert_eq!(state.hint(40), HINTS[1]);
        assert_eq!(state.hint(10), HINTS[1]);
    }
}
