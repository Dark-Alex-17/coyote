//! The roles pop-up: your role files and the built-in roles, each with
//! its model and prompt, and Enter to switch to one.

use super::kit::actions::{Action, ActionList};
use super::kit::detail::{DetailPane, DetailView, Section};
use super::kit::frame::{Fold, HubFrame, hub_frame, hub_panes};
use super::kit::list::{Column, FilterList, FilterListView, ListItem, ListRow};
use super::kit::{Banner, BannerKind};
use super::run::result_banner;
use super::{OpenOpts, PopupCx, PopupKey, PopupOutcome, RunResult};
use crate::config::{RequestContext, Role, RoleLike, StateFlags, paths};
use crate::repl::command_allowed;
use crate::tui::keys::PopupPane;
use crate::tui::notice_center::side_by_side;
use crate::tui::notices::cut;
use crate::tui::theme::Theme;
use crate::utils::home_relative;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use std::cell::RefCell;
use unicode_width::UnicodeWidthStr;

pub(crate) const OPENS_ON_BARE_COMMAND: bool = true;

const TITLE: &str = "Roles";
const COMMAND: &str = "/role · Alt+O r";
/// Hint rows, widest first, their entries two spaces apart: with both
/// panes shown, with only the list, and with the detail opened in its
/// place.
const WIDE_HINTS: [&str; 2] = [
    "↑↓ move  / filter  Enter use  c to composer  ? keys  Esc close", // debris-exempt: the arrows are the keys
    "↑↓ move  Enter use  ? keys  Esc close", // debris-exempt: the arrows are the keys
];
const NARROW_HINTS: [&str; 2] = [
    "↑↓ move  / filter  Enter open  c to composer  ? keys  Esc close", // debris-exempt: the arrows are the keys
    "↑↓ move  Enter open  ? keys  Esc close", // debris-exempt: the arrows are the keys
];
const OPENED_HINTS: [&str; 2] = [
    "Enter use  c to composer  Esc back  ? keys",
    "Enter use  Esc back",
];
const LIST_COLUMNS: u16 = 64;
const COLUMNS: [Column; 4] = [
    Column::fixed("", 1),
    Column::fixed("Role", 15),
    Column::fixed("Model", 24),
    Column::flex("Prompt"),
];
const ACTIVE_MARK: &str = "●";
const UNKNOWN: &str = "-";
const CURRENT_MODEL: &str = "(current model)";
/// Columns of the prompt the detail shows.
const PROMPT_SHOWN: usize = 100;
const EXIT_SESSION: &str = ".exit session";

#[derive(Debug, Default)]
pub(crate) struct Data {
    yours: Vec<RoleEntry>,
    builtin: Vec<RoleEntry>,
    active: Option<String>,
    /// Why `.role` is refused here, if it is.
    use_refusal: Option<Refusal>,
    /// Whether a session is open and `.exit session` may leave it.
    can_exit_session: bool,
}

#[derive(Debug)]
struct RoleEntry {
    name: String,
    /// Where a role file is, home-relative; built-in roles have none.
    path: Option<String>,
    /// `None` when the role's file does not read.
    settings: Option<Settings>,
}

/// A role's own settings as written, before `.role` fills in the current
/// model for one that names none.
#[derive(Debug)]
struct Settings {
    model: Option<String>,
    temperature: Option<f64>,
    tools: Option<Vec<String>>,
    prompt: String,
}

impl Settings {
    fn of(role: &Role) -> Self {
        Self {
            model: role.model_id().map(str::to_string),
            temperature: role.temperature(),
            tools: role.enabled_tools(),
            prompt: role.prompt().to_string(),
        }
    }
}

#[derive(Debug)]
struct Refusal {
    /// The reason the action row shows.
    short: &'static str,
    /// The banner's paragraphs.
    paragraphs: Vec<String>,
}

#[derive(Debug, Default)]
pub(crate) struct Detail {}

pub(crate) async fn load(ctx: &RequestContext) -> anyhow::Result<Data> {
    let (yours, builtin) = ctx.roles_overview();
    let (use_refusal, can_exit_session) =
        session_rules(ctx.state(), ctx.session_name(), ctx.agent_name());
    Ok(Data {
        yours: yours
            .into_iter()
            .map(|(name, role)| RoleEntry {
                path: Some(home_relative(&paths::role_file(&name))),
                settings: role.as_ref().map(Settings::of),
                name,
            })
            .collect(),
        builtin: builtin
            .iter()
            .map(|role| RoleEntry {
                name: role.name().to_string(),
                path: None,
                settings: Some(Settings::of(role)),
            })
            .collect(),
        active: ctx.active_role_name(),
        use_refusal,
        can_exit_session,
    })
}

pub(crate) async fn load_detail(_ctx: &RequestContext, _key: &str) -> anyhow::Result<Detail> {
    Ok(Detail::default())
}

/// Why `.role` is refused under `flags`, if it is, and whether `.exit
/// session` is offered. The yes or no comes from the command table; a
/// session is named before an agent, as it is what the user left last.
fn session_rules(
    flags: StateFlags,
    session: Option<String>,
    agent: Option<String>,
) -> (Option<Refusal>, bool) {
    let can_exit = session.is_some() && command_allowed(EXIT_SESSION, flags);
    if command_allowed(".role", flags) {
        return (None, can_exit);
    }
    let refusal = match session {
        Some(session) => {
            let mut paragraphs = vec![format!(
                "You're in session '{session}'. Roles can't change inside a session."
            )];
            if can_exit {
                paragraphs.push(format!("x exits the session ({EXIT_SESSION})."));
            }
            Some(Refusal {
                short: "in a session",
                paragraphs,
            })
        }
        None => agent.map(|agent| Refusal {
            short: "in an agent",
            paragraphs: vec![format!(
                "You're in agent '{agent}'. Roles can't change inside an agent."
            )],
        }),
    };
    (refusal, can_exit)
}

pub(crate) struct State {
    /// Drawing records the list's page size and selection, and `render`
    /// only gets `&self`.
    list: Box<RefCell<FilterList>>,
    data: Option<Box<Data>>,
    fold: Fold,
    /// The screen width as of the last key, which decides whether a run
    /// result needs the folded detail opened to show.
    width: u16,
    /// What the last refused switch said, until the next key.
    banner: Option<Banner>,
}

impl State {
    pub(crate) fn new(opts: OpenOpts) -> Self {
        let mut list = FilterList::new(COLUMNS.to_vec());
        if let Some(filter) = opts.filter {
            list.set_query(filter);
        }
        Self {
            list: Box::new(RefCell::new(list)),
            data: None,
            fold: Fold::default(),
            width: u16::MAX,
            banner: None,
        }
    }

    /// Lists your roles under one heading and the built-in ones under
    /// another.
    pub(crate) fn set_data(&mut self, data: Data) {
        let mut items = Vec::new();
        for (heading, roles) in [("Yours", &data.yours), ("Built-in", &data.builtin)] {
            if roles.is_empty() {
                continue;
            }
            items.push(ListItem::Group(heading.to_string()));
            items.extend(
                roles
                    .iter()
                    .map(|role| ListItem::Row(role_row(role, data.active.as_deref()))),
            );
        }
        let count = match data.yours.len() + data.builtin.len() {
            1 => "1 role".to_string(),
            count => format!("{count} roles"),
        };
        let active = match &data.active {
            Some(name) => format!("'{name}' active"),
            None => "none active".to_string(),
        };
        let list = self.list.get_mut();
        list.set_items(items);
        list.set_footer(Line::raw(format!("{count} · {active}")));
        self.data = Some(Box::new(data));
    }

    pub(crate) fn set_detail(&mut self, _key: &str, _detail: Detail) {}

    /// Enter switches to the highlighted role unless `.role` is refused
    /// here, `c` puts its line in the composer and `x` leaves the session;
    /// while the filter has the keys they go to it.
    pub(crate) fn on_key(&mut self, key: PopupKey, cx: &PopupCx) -> PopupOutcome {
        self.banner = None;
        self.width = cx.width;
        let Some(data) = self.data.as_deref() else {
            return match key {
                PopupKey::Esc => PopupOutcome::Close,
                _ => PopupOutcome::None,
            };
        };
        let list = self.list.get_mut();
        if list.filtering() {
            list.on_key(key);
            return PopupOutcome::None;
        }
        if self.fold.on_key(key, cx.width) {
            return PopupOutcome::None;
        }
        let role = data.role(list.selected_key());
        let line = role.map(|role| format!(".role {}", role.name));
        match key {
            PopupKey::Enter if data.use_refusal.is_none() => {
                line.map_or(PopupOutcome::None, PopupOutcome::Leave)
            }
            PopupKey::Act('c') => line.map_or(PopupOutcome::None, PopupOutcome::ToComposer),
            PopupKey::Act(_) => ActionList::new(actions(role, data))
                .fire(key)
                .and_then(|action| action.command.clone())
                .map_or(PopupOutcome::None, PopupOutcome::Leave),
            PopupKey::Esc if !list.on_key(key) => PopupOutcome::Close,
            _ => {
                list.on_key(key);
                PopupOutcome::None
            }
        }
    }

    /// Only a refused switch comes back here, as this pop-up runs nothing
    /// itself. The banner sits in the detail pane, so a folded screen
    /// opens it in the list's place.
    pub(crate) fn on_result(&mut self, result: RunResult) {
        self.banner = result_banner(&result);
        if self.banner.is_some() && !side_by_side(self.width) {
            self.fold.detail_open = true;
        }
    }

    pub(crate) fn pane(&self) -> PopupPane {
        if self.list.borrow().filtering() {
            PopupPane::Filter
        } else if self.fold.detail_open {
            PopupPane::Detail
        } else {
            PopupPane::List
        }
    }

    pub(crate) fn render(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let Some(data) = &self.data else {
            super::draw_loading(frame, area, theme);
            return;
        };
        let entries: Vec<Vec<&'static str>> = self
            .hints(area.width)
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
        let panes = hub_panes(
            body,
            area.width,
            LIST_COLUMNS,
            self.fold.detail_open,
            buf,
            theme,
        );
        let mut list = self.list.borrow_mut();
        if let Some(pane) = panes.list {
            FilterListView {
                list: &mut list,
                theme,
            }
            .render(pane, buf);
        }
        if let Some(pane) = panes.detail {
            let role = data.role(list.selected_key());
            DetailView {
                pane: &mut self.detail(role, data),
                actions: Some(&ActionList::new(actions(role, data))),
                theme,
            }
            .render(pane, buf);
        }
    }

    pub(crate) fn hint(&self, width: u16) -> &'static str {
        let hints = self.hints(width);
        hints
            .iter()
            .find(|hint| hint.width() <= usize::from(width))
            .unwrap_or(&hints[hints.len() - 1])
    }

    fn hints(&self, width: u16) -> &'static [&'static str; 2] {
        if side_by_side(width) {
            &WIDE_HINTS
        } else if self.fold.detail_open {
            &OPENED_HINTS
        } else {
            &NARROW_HINTS
        }
    }

    /// The highlighted role's file, settings and prompt, under the last
    /// result or, failing that, why `.role` is refused here.
    fn detail(&self, role: Option<&RoleEntry>, data: &Data) -> DetailPane {
        let refusal = data.use_refusal.as_ref().map(|refusal| Banner {
            kind: BannerKind::Warn,
            paragraphs: refusal.paragraphs.clone(),
        });
        let banner = self.banner.clone().or(refusal);
        let Some(role) = role else {
            let title = if data.yours.is_empty() && data.builtin.is_empty() {
                "No roles"
            } else {
                "No matches"
            };
            let mut pane = DetailPane::new(title);
            pane.set_banner(banner);
            return pane;
        };
        let mut pane = DetailPane::new(role.name.clone());
        if let Some(path) = &role.path {
            pane = pane.subtitle(path.clone());
        }
        pane = match &role.settings {
            Some(settings) => {
                let model = settings.model.as_deref().unwrap_or(CURRENT_MODEL);
                let mut section = Section::new("Settings").field("model", model);
                if let Some(temperature) = settings.temperature {
                    section = section.field("temperature", temperature.to_string());
                }
                if let Some(tools) = &settings.tools {
                    section = section.field("tools", tools.join(", "));
                }
                pane.section(section).section(
                    Section::new("Prompt").text(cut(&one_line(&settings.prompt), PROMPT_SHOWN)),
                )
            }
            None => pane.section(Section::new("Settings").text("Its file can't be read.")),
        };
        pane.set_banner(banner);
        pane
    }
}

impl Data {
    fn role(&self, name: Option<&str>) -> Option<&RoleEntry> {
        let name = name?;
        self.yours
            .iter()
            .chain(&self.builtin)
            .find(|role| role.name == name)
    }
}

/// The actions on the highlighted role, and leaving the session while one
/// is open. `.role` takes the rest of its line as the name, so the name
/// goes in unquoted.
fn actions(role: Option<&RoleEntry>, data: &Data) -> Vec<Action> {
    let mut actions = Vec::new();
    if let Some(role) = role {
        actions.push(Action {
            disabled: data
                .use_refusal
                .as_ref()
                .map(|refusal| refusal.short.to_string()),
            ..Action::new("Enter", format!("use (.role {})", role.name))
        });
    }
    if data.can_exit_session {
        actions.push(Action {
            command: Some(EXIT_SESSION.to_string()),
            ..Action::new("x", "exit the session")
        });
    }
    actions
}

fn role_row(role: &RoleEntry, active: Option<&str>) -> ListRow {
    let mark = if active == Some(role.name.as_str()) {
        ACTIVE_MARK
    } else {
        ""
    };
    let (model, prompt) = match &role.settings {
        Some(settings) => (
            settings
                .model
                .as_deref()
                .unwrap_or(CURRENT_MODEL)
                .to_string(),
            one_line(&settings.prompt),
        ),
        None => (UNKNOWN.to_string(), UNKNOWN.to_string()),
    };
    let cells = [mark.to_string(), role.name.clone(), model, prompt];
    ListRow {
        key: role.name.clone(),
        cells: cells.into_iter().map(Span::raw).collect(),
        faded: false,
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, AppState, WorkingMode};
    use crate::prompt::PromptMemory;
    use crate::testing::TestConfigDirGuard;
    use crate::tui::events::{Clock, ManualClock};
    use crate::tui::popups::run::WAIT_FOR_REPLY;
    use crate::tui::popups::{Popup, PopupId};
    use crate::tui::{App, Command, FooterInfo};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serial_test::serial;
    use std::fs;
    use std::sync::Arc;

    const SIZES: [(u16, u16); 2] = [(120, 36), (80, 24)];
    const WIDE: PopupCx = PopupCx {
        width: 120,
        turn_running: false,
        run_in_flight: false,
    };
    const NARROW: PopupCx = PopupCx { width: 80, ..WIDE };
    const SESSION_REFUSAL: &str =
        "You're in session 'parser-fix'. Roles can't change inside a session.";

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

    fn role(name: &str, model: Option<&str>, prompt: &str) -> RoleEntry {
        RoleEntry {
            name: name.to_string(),
            path: None,
            settings: Some(Settings {
                model: model.map(str::to_string),
                temperature: None,
                tools: None,
                prompt: prompt.to_string(),
            }),
        }
    }

    fn yours(name: &str, model: Option<&str>, prompt: &str) -> RoleEntry {
        RoleEntry {
            path: Some(format!("~/.config/coyote/roles/{name}.md")),
            ..role(name, model, prompt)
        }
    }

    /// The fixture's roles, with `.role` and `.exit session` allowed as
    /// `flags` and `session` have them.
    fn data_in(flags: StateFlags, session: Option<&str>) -> Data {
        let mut reviewer = yours(
            "reviewer",
            Some("claude:claude-sonnet-4"),
            "You review diffs for correctness first, then readability.\n\
             Quote the line you mean, and say why it matters before you suggest a change.",
        );
        if let Some(settings) = &mut reviewer.settings {
            settings.temperature = Some(0.2);
            settings.tools = Some(vec!["fs_read".into(), "execute_command".into()]);
        }
        let (use_refusal, can_exit_session) =
            session_rules(flags, session.map(str::to_string), None);
        Data {
            yours: vec![
                reviewer,
                yours(
                    "writer",
                    Some("gemini:gemini-2.5-pro"),
                    "You write clear user-facing docs.",
                ),
                yours("sql", None, "Answer with one SQL query and nothing else."),
            ],
            builtin: vec![
                role(
                    "shell",
                    None,
                    "Turn the request into one shell command for the user's OS.",
                ),
                role("code", None, "Reply with code only, no explanation."),
            ],
            active: None,
            use_refusal,
            can_exit_session,
        }
    }

    fn data() -> Data {
        data_in(StateFlags::empty(), None)
    }

    fn in_session() -> Data {
        data_in(StateFlags::SESSION, Some("parser-fix"))
    }

    fn loaded(data: Data) -> State {
        let mut state = State::new(OpenOpts { filter: None });
        state.set_data(data);
        state
    }

    /// The Roles pop-up open in `app` with `data`.
    fn open(app: &mut App, data: Data) {
        app.open_popup(PopupId::Roles, None);
        state(app).set_data(data);
    }

    fn state(app: &mut App) -> &mut State {
        match app.open_popup_mut(PopupId::Roles) {
            Some(Popup::Roles(state)) => state,
            _ => panic!("the roles pop-up is not open"),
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

    /// Snapshots the screen at one size, checking the pop-up's border and
    /// the status row show the pop-up's hint for that width whole.
    fn assert_screen(app: &mut App, name: &str, width: u16, height: u16) -> Vec<String> {
        let rows = screen(app, width, height);
        let hint = state(app).hint(width);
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
        rows
    }

    fn assert_screens(app: &mut App, name: &str) {
        for (width, height) in SIZES {
            assert_screen(app, name, width, height);
        }
    }

    #[test]
    fn a_bare_role_command_opens_the_popup() {
        let mut app = app();
        app.set_composer_text(".role");
        assert!(press(&mut app, KeyCode::Enter).is_none());
        assert_eq!(app.top_popup(), Some(PopupId::Roles));
        assert_eq!(app.composer_text(), "");
    }

    #[test]
    fn roles_snapshots() {
        let mut app = app();
        open(&mut app, data());
        assert_screens(&mut app, "roles");
    }

    /// Inside a session the detail says why Enter does nothing and how to
    /// leave; a narrow screen shows it once Enter opens the detail.
    #[test]
    fn roles_in_a_session_snapshots() {
        for (width, height) in SIZES {
            let mut app = app();
            open(&mut app, in_session());
            screen(&mut app, width, height);
            if !side_by_side(width) {
                assert!(press(&mut app, KeyCode::Enter).is_none());
                assert_eq!(state(&mut app).pane(), PopupPane::Detail);
            }
            let rows = assert_screen(&mut app, "roles_in_session", width, height);
            let shown = rows.join(" ");
            assert!(shown.contains("You're in session 'parser-fix'."), "{shown}");
            assert!(shown.contains("x exits the session"), "{shown}");
            assert!(shown.contains("in a session"), "{shown}");
        }
    }

    /// A switch refused while a reply runs shows why in the detail, which
    /// a narrow screen opens for it.
    #[test]
    fn roles_result_banner_snapshots() {
        for (width, height) in SIZES {
            let mut app = app();
            open(&mut app, data());
            screen(&mut app, width, height);
            press(&mut app, KeyCode::Down);
            app.hand_popup_result(PopupId::Roles, String::new(), Some(WAIT_FOR_REPLY.into()));
            let rows = assert_screen(&mut app, "roles_result", width, height);
            assert!(rows.join(" ").contains(WAIT_FOR_REPLY));
            press(&mut app, KeyCode::Down);
            assert!(state(&mut app).banner.is_none());
        }
    }

    #[test]
    fn roles_filtered_snapshots() {
        let mut app = app();
        open(&mut app, data());
        press(&mut app, KeyCode::Char('/'));
        type_text(&mut app, "wr");
        assert_eq!(state(&mut app).pane(), PopupPane::Filter);
        assert_screens(&mut app, "roles_filtered");
    }

    #[test]
    fn the_footer_counts_the_roles_and_names_the_active_one() {
        let mut app = app();
        open(
            &mut app,
            Data {
                active: Some("sql".to_string()),
                ..data()
            },
        );
        let rows = screen(&mut app, 120, 36);
        assert!(
            rows.iter()
                .any(|row| row.contains("5 roles · 'sql' active")),
            "{}",
            rows.join("\n")
        );
        assert!(rows.iter().any(|row| row.contains("● sql")));
    }

    /// `load` reads every file in the roles dir, one that does not read
    /// included, then the built-in roles none of them shadows.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn load_lists_your_roles_before_the_built_in_ones() {
        let guard = TestConfigDirGuard::new("roles-popup-load");
        let dir = paths::roles_dir();
        assert!(dir.starts_with(&guard.path));
        fs::create_dir_all(dir.join("broken.md")).unwrap();
        fs::write(
            dir.join("reviewer.md"),
            "---\nmodel: claude:claude-sonnet-4\ntemperature: 0.2\n\
             enabled_tools: fs_read,execute_command\n---\nYou review diffs.\n",
        )
        .unwrap();
        fs::write(dir.join("code.md"), "Reply with code.\n").unwrap();
        let ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Repl);

        let data = load(&ctx).await.unwrap();

        let names: Vec<&str> = data.yours.iter().map(|role| role.name.as_str()).collect();
        assert_eq!(names, ["broken", "code", "reviewer"]);
        let reviewer = data.role(Some("reviewer")).unwrap();
        assert_eq!(reviewer.path, Some(home_relative(&dir.join("reviewer.md"))));
        let settings = reviewer.settings.as_ref().unwrap();
        assert_eq!(settings.model.as_deref(), Some("claude:claude-sonnet-4"));
        assert_eq!(settings.temperature, Some(0.2));
        assert_eq!(
            settings.tools,
            Some(vec!["fs_read".to_string(), "execute_command".to_string()])
        );
        assert_eq!(one_line(&settings.prompt), "You review diffs.");
        let broken = data.role(Some("broken")).unwrap();
        assert!(broken.settings.is_none());
        let cells: Vec<String> = role_row(broken, None)
            .cells
            .iter()
            .map(|cell| cell.content.to_string())
            .collect();
        assert_eq!(cells, ["", "broken", "-", "-"]);

        let builtin: Vec<&str> = data.builtin.iter().map(|role| role.name.as_str()).collect();
        assert!(builtin.contains(&"shell"), "{builtin:?}");
        assert!(!builtin.contains(&"code"), "{builtin:?}");
        assert!(builtin.is_sorted(), "{builtin:?}");
        assert!(
            data.builtin
                .iter()
                .all(|role| role.path.is_none() && role.settings.is_some())
        );
        assert!(data.active.is_none());
        assert!(data.use_refusal.is_none());
        assert!(!data.can_exit_session);
    }

    #[test]
    fn a_session_or_an_agent_refuses_a_role_and_only_a_session_offers_exit() {
        let (refusal, can_exit) =
            session_rules(StateFlags::SESSION, Some("parser-fix".into()), None);
        let refusal = refusal.unwrap();
        assert_eq!(refusal.short, "in a session");
        assert_eq!(
            refusal.paragraphs,
            [SESSION_REFUSAL, "x exits the session (.exit session)."]
        );
        assert!(can_exit);

        let (refusal, can_exit) = session_rules(StateFlags::AGENT, None, Some("coder".into()));
        let refusal = refusal.unwrap();
        assert_eq!(refusal.short, "in an agent");
        assert_eq!(
            refusal.paragraphs,
            ["You're in agent 'coder'. Roles can't change inside an agent."]
        );
        assert!(!can_exit);

        let (refusal, can_exit) =
            session_rules(StateFlags::SESSION_EMPTY, Some("fresh".into()), None);
        assert!(refusal.is_none());
        assert!(can_exit);

        let (refusal, can_exit) = session_rules(StateFlags::empty(), None, None);
        assert!(refusal.is_none());
        assert!(!can_exit);
    }

    /// Enter leaves with the `.role` line, the name as typed since `.role`
    /// takes the rest of its line; `x` leaves the session, and only while
    /// one is open.
    #[test]
    fn enter_and_x_leave_with_their_lines() {
        let mut fresh = data_in(StateFlags::SESSION_EMPTY, Some("fresh"));
        fresh.yours.insert(0, yours("it's \"my\" role", None, "p"));
        let mut state = loaded(fresh);
        assert!(matches!(
            state.on_key(PopupKey::Enter, &WIDE),
            PopupOutcome::Leave(line) if line == ".role it's \"my\" role"
        ));
        assert!(matches!(
            state.on_key(PopupKey::Act('c'), &WIDE),
            PopupOutcome::ToComposer(line) if line == ".role it's \"my\" role"
        ));
        assert!(matches!(
            state.on_key(PopupKey::Act('x'), &WIDE),
            PopupOutcome::Leave(line) if line == ".exit session"
        ));

        let mut outside = loaded(data());
        assert!(matches!(
            outside.on_key(PopupKey::Act('x'), &WIDE),
            PopupOutcome::None
        ));
        let role = outside.data.as_ref().unwrap().role(Some("reviewer"));
        let keys: Vec<&str> = actions(role, outside.data.as_ref().unwrap())
            .iter()
            .map(|action| action.key)
            .collect();
        assert_eq!(keys, ["Enter"]);
    }

    #[test]
    fn enter_does_nothing_inside_a_session_and_the_action_says_why() {
        let mut state = loaded(in_session());
        assert!(matches!(
            state.on_key(PopupKey::Enter, &WIDE),
            PopupOutcome::None
        ));
        let data = state.data.as_ref().unwrap();
        let use_action = actions(data.role(Some("reviewer")), data).remove(0);
        assert_eq!(use_action.disabled.as_deref(), Some("in a session"));
    }

    /// On a narrow screen Enter opens the detail, the next Enter uses the
    /// role and Esc goes back to the list.
    #[test]
    fn a_folded_enter_opens_the_detail_then_uses_the_role() {
        let mut state = loaded(data());
        assert!(matches!(
            state.on_key(PopupKey::Enter, &NARROW),
            PopupOutcome::None
        ));
        assert_eq!(state.pane(), PopupPane::Detail);
        assert_eq!(state.hint(80), OPENED_HINTS[0]);
        assert!(matches!(
            state.on_key(PopupKey::Enter, &NARROW),
            PopupOutcome::Leave(line) if line == ".role reviewer"
        ));
        assert!(matches!(
            state.on_key(PopupKey::Esc, &NARROW),
            PopupOutcome::None
        ));
        assert_eq!(state.pane(), PopupPane::List);
    }

    /// Every key, in the list, the filter and the opened detail, each
    /// pressed on a fresh pop-up so a key that closes or leaves does not
    /// hide the next.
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
        for pane in [PopupPane::List, PopupPane::Filter, PopupPane::Detail] {
            for &key in &keys {
                let mut state = loaded(data_in(StateFlags::SESSION_EMPTY, Some("fresh")));
                match pane {
                    PopupPane::Filter => state.on_key(PopupKey::Filter, &NARROW),
                    PopupPane::Detail => state.on_key(PopupKey::Enter, &NARROW),
                    _ => PopupOutcome::None,
                };
                assert_eq!(state.pane(), pane);
                assert!(
                    !matches!(state.on_key(key, &NARROW), PopupOutcome::Run(_)),
                    "{key:?} in {pane:?} ran a job"
                );
            }
        }
    }

    /// Esc first leaves and clears the filter, then closes.
    #[test]
    fn esc_clears_the_filter_before_it_closes() {
        let mut state = loaded(data());
        state.on_key(PopupKey::Filter, &WIDE);
        let w = KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE);
        state.on_key(PopupKey::Text(w), &WIDE);
        assert!(matches!(
            state.on_key(PopupKey::Esc, &WIDE),
            PopupOutcome::None
        ));
        assert_eq!(state.pane(), PopupPane::List);
        assert!(matches!(
            state.on_key(PopupKey::Esc, &WIDE),
            PopupOutcome::Close
        ));
    }

    #[test]
    fn the_hint_narrows_with_the_screen() {
        let state = loaded(data());
        assert_eq!(state.hint(120), WIDE_HINTS[0]);
        assert_eq!(state.hint(80), NARROW_HINTS[0]);
        assert_eq!(state.hint(40), NARROW_HINTS[1]);
        assert_eq!(state.hint(10), NARROW_HINTS[1]);
    }
}
