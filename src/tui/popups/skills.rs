//! The skills pop-up: each installed skill, whether it is loaded and what
//! loading it grants, and the action that loads or unloads it.
//! Loaded skills come first, then workspace first within each group.

use super::kit::Banner;
use super::kit::actions::{Action, ActionList};
use super::kit::detail::{DetailPane, DetailView, Section};
use super::kit::frame::{Fold, HintLadder, HubFrame, hub_frame, hub_panes};
use super::kit::list::{Column, FilterList, FilterListView, ListItem, ListRow};
use super::run::{PopupJob, TypedJob, result_banner, stay_blocked};
use super::{OpenOpts, PopupCx, PopupKey, PopupOutcome, RunResult};
use crate::config::{RequestContext, live_prefix};
use crate::tui::keys::PopupPane;
use crate::tui::notice_center::side_by_side;
use crate::tui::theme::Theme;
use crate::utils::create_abort_signal;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use std::cell::RefCell;

pub(crate) const OPENS_ON_BARE_COMMAND: bool = true;

const TITLE: &str = "Skills";
const COMMAND: &str = "/skill · Alt+O k";
const LIST_COLUMNS: u16 = 64;
const LOADED: &str = "●"; // debris-exempt: the glyph is the loaded mark
const NOT_LOADED: &str = "○"; // debris-exempt: the glyph is the unloaded mark
const DISALLOWED: &str = "⊘"; // debris-exempt: the glyph is the disallowed mark
const MOVE: &str = "↑↓ move"; // debris-exempt: the arrows are the keys
const WIDE_HINTS: HintLadder = &[
    &[MOVE, "/ filter", "Enter load/unload", "? keys", "Esc close"],
    &[MOVE, "Esc close"],
];
const NARROW_HINTS: HintLadder = &[
    &[
        MOVE,
        "/ filter",
        "Enter open",
        "Space load/unload",
        "? keys",
        "Esc close",
    ],
    &[MOVE, "Enter open", "Esc close"],
];
const OPENED_HINTS: HintLadder = &[&["Enter load/unload", "Esc back", "? keys"], &["Esc back"]];

#[derive(Debug, Default)]
pub(crate) struct Data {
    skills: Vec<Entry>,
}

#[derive(Debug, Clone)]
struct Entry {
    name: String,
    workspace: bool,
    loaded: bool,
    description: String,
    tools: Vec<String>,
    mcp_servers: Vec<String>,
    path: String,
    disallowed: Option<&'static str>,
}

impl Entry {
    fn mark(&self) -> &'static str {
        match (self.disallowed, self.loaded) {
            (Some(_), _) => DISALLOWED,
            (None, true) => LOADED,
            (None, false) => NOT_LOADED,
        }
    }

    fn scope(&self) -> &'static str {
        if self.workspace {
            "workspace"
        } else {
            "global"
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Detail {}

pub(crate) async fn load(ctx: &RequestContext) -> anyhow::Result<Data> {
    let skills = ctx
        .skill_rows()?
        .into_iter()
        .map(|row| Entry {
            name: row.name,
            workspace: row.workspace,
            loaded: row.loaded,
            description: row.description,
            tools: row.tools,
            mcp_servers: row.mcp_servers,
            path: row.path,
            disallowed: row.disallowed,
        })
        .collect();
    Ok(Data { skills })
}

pub(crate) async fn load_detail(_ctx: &RequestContext, _key: &str) -> anyhow::Result<Detail> {
    Ok(Detail::default())
}

fn command(verb: &str, name: &str) -> String {
    format!("{}skill {verb} {name}", live_prefix().display())
}

/// `.skill load` and `.skill unload` take the rest of the line as the
/// name without unquoting it, so the jobs call what those arms call.
fn load_job(name: String) -> PopupJob {
    let call: TypedJob = Box::new(move |ctx| {
        Box::pin(async move {
            ctx.load_skill_repl(&name, create_abort_signal()).await?;
            Ok(String::new())
        })
    });
    PopupJob::Call(call)
}

fn unload_job(name: String) -> PopupJob {
    let call: TypedJob = Box::new(move |ctx| {
        Box::pin(async move {
            ctx.unload_skill_repl(&name, create_abort_signal()).await?;
            Ok(String::new())
        })
    });
    PopupJob::Call(call)
}

fn list_row(skill: &Entry) -> ListItem {
    let about = skill
        .disallowed
        .map_or_else(|| skill.description.clone(), str::to_string);
    ListItem::Row(ListRow {
        key: skill.name.clone(),
        cells: vec![
            Span::raw(skill.mark()),
            Span::raw(skill.name.clone()),
            Span::raw(skill.scope()),
            Span::raw(about),
        ],
        faded: skill.disallowed.is_some(),
    })
}

fn names_or_none(names: &[String]) -> String {
    if names.is_empty() {
        "none".to_string()
    } else {
        names.join(", ")
    }
}

pub(crate) struct State {
    /// Drawing records the list's page size and selection, and `render`
    /// only gets `&self`.
    list: Box<RefCell<FilterList>>,
    data: Option<Box<Data>>,
    fold: Fold,
    /// The screen width as of the last context, which decides whether a
    /// run result needs the folded detail opened to show.
    width: u16,
    banner: Option<Banner>,
    /// Why load and unload, which run on the context, cannot start, as of
    /// the last context the pop-up was told of.
    blocked: Option<&'static str>,
}

impl State {
    pub(crate) fn new(opts: OpenOpts) -> Self {
        let mut list = FilterList::new(vec![
            Column::fixed("", 1),
            Column::fixed("Skill", 16),
            Column::fixed("From", 9),
            Column::flex("Description"),
        ]);
        if let Some(filter) = opts.filter {
            list.set_query(filter);
        }
        Self {
            list: Box::new(RefCell::new(list)),
            data: None,
            fold: Fold::default(),
            width: u16::MAX,
            banner: None,
            blocked: None,
        }
    }

    pub(crate) fn set_data(&mut self, data: Data) {
        let (loaded, installed): (Vec<&Entry>, Vec<&Entry>) =
            data.skills.iter().partition(|skill| skill.loaded);
        let mut items = Vec::new();
        for (heading, group) in [("Loaded", loaded), ("Installed", installed)] {
            if group.is_empty() {
                continue;
            }
            items.push(ListItem::Group(heading.to_string()));
            items.extend(group.into_iter().map(list_row));
        }
        let loaded_count = data.skills.iter().filter(|skill| skill.loaded).count();
        let footer = format!("{} installed · {loaded_count} loaded", data.skills.len());
        let list = self.list.get_mut();
        list.set_items(items);
        list.set_footer(Line::raw(footer));
        self.data = Some(Box::new(data));
    }

    pub(crate) fn set_detail(&mut self, _key: &str, _detail: Detail) {}

    pub(crate) fn on_key(&mut self, key: PopupKey, cx: &PopupCx) -> PopupOutcome {
        self.on_context(cx);
        if self.data.is_none() {
            return match key {
                PopupKey::Esc => PopupOutcome::Close,
                _ => PopupOutcome::None,
            };
        }
        let before = self.selected();
        let list = self.list.get_mut();
        let taken = if list.filtering() {
            list.on_key(key)
        } else {
            // Space toggles from the folded list too, where Enter opens
            // the detail instead.
            let toggles = match key {
                PopupKey::Space => true,
                PopupKey::Enter => side_by_side(cx.width) || self.fold.detail_open,
                _ => false,
            };
            if toggles {
                return self.toggle();
            }
            self.fold.on_key(key, cx.width) || list.on_key(key)
        };
        if taken {
            if self.selected() != before {
                self.banner = None;
            }
            return PopupOutcome::None;
        }
        match key {
            PopupKey::Esc => PopupOutcome::Close,
            _ => PopupOutcome::None,
        }
    }

    pub(crate) fn on_context(&mut self, cx: &PopupCx) {
        self.blocked = stay_blocked(cx);
        self.width = cx.width;
    }

    /// The banner sits in the detail pane, so a folded screen opens it in
    /// the list's place.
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
        let buf = frame.buffer_mut();
        let hints = if side_by_side(area.width) {
            WIDE_HINTS
        } else if self.fold.detail_open {
            OPENED_HINTS
        } else {
            NARROW_HINTS
        };
        let hub = HubFrame {
            title: TITLE,
            command: COMMAND,
            hints,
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
            let selected = data.skill(list.selected_key());
            DetailView {
                pane: &mut self.detail(selected, data),
                actions: Some(&ActionList::new(self.actions(selected))),
                theme,
            }
            .render(pane, buf);
        }
    }

    pub(crate) fn hint(&self, _width: u16) -> &'static str {
        super::CLOSE_HINT
    }

    fn selected(&self) -> Option<String> {
        self.list.borrow().selected_key().map(str::to_string)
    }

    fn toggle(&mut self) -> PopupOutcome {
        let Some(data) = &self.data else {
            return PopupOutcome::None;
        };
        let selected = self.selected();
        let Some(skill) = data.skill(selected.as_deref()) else {
            return PopupOutcome::None;
        };
        if self.actions(Some(skill))[0].disabled.is_some() {
            return PopupOutcome::None;
        }
        let job = if skill.loaded {
            unload_job(skill.name.clone())
        } else {
            load_job(skill.name.clone())
        };
        self.banner = None;
        PopupOutcome::Run(job)
    }

    fn detail(&self, skill: Option<&Entry>, data: &Data) -> DetailPane {
        let Some(skill) = skill else {
            let title = if data.skills.is_empty() {
                "No skills are installed"
            } else {
                "No matches"
            };
            let mut pane = DetailPane::new(title);
            pane.set_banner(self.banner.clone());
            return pane;
        };
        let status = if skill.loaded { "loaded" } else { "not loaded" };
        let mut pane = DetailPane::new(skill.name.clone())
            .status(Span::raw(format!("{} {status}", skill.mark())))
            .subtitle(format!("{} ({})", skill.path, skill.scope()));
        if !skill.description.is_empty() {
            pane = pane.section(Section::new("Description").text(skill.description.clone()));
        }
        pane = pane.section(
            Section::new("Loading it grants")
                .field("tools", names_or_none(&skill.tools))
                .field("MCP servers", names_or_none(&skill.mcp_servers)),
        );
        pane.set_banner(self.banner.clone());
        pane
    }

    /// The load or unload of the highlighted skill; none without one.
    fn actions(&self, skill: Option<&Entry>) -> Vec<Action> {
        let Some(skill) = skill else {
            return Vec::new();
        };
        let verb = if skill.loaded { "unload" } else { "load" };
        vec![Action {
            command: Some(command(verb, &skill.name)),
            disabled: skill.disallowed.or(self.blocked).map(str::to_string),
            ..Action::new("Enter", verb)
        }]
    }
}

impl Data {
    fn skill(&self, name: Option<&str>) -> Option<&Entry> {
        let name = name?;
        self.skills.iter().find(|skill| skill.name == name)
    }

    /// One global skill `name`, allowed and not loaded.
    #[cfg(test)]
    pub(crate) fn with_skill(name: &str) -> Self {
        Self {
            skills: vec![tests::entry(name, false, false, "")],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, AppState, WorkingMode, paths};
    use crate::testing::{EnvVarGuard, TestConfigDirGuard};
    use crate::tui::popups::Popup;
    use crate::tui::popups::run::{ANOTHER_RUN, WAIT_FOR_REPLY};
    use crate::utils::get_env_name;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serial_test::serial;
    use std::fs;
    use std::sync::Arc;

    /// Pins the skills dir inside the guard too: a skills dir override left
    /// in the environment would otherwise win over the guard's config dir.
    fn isolated(label: &str) -> (TestConfigDirGuard, EnvVarGuard) {
        let guard = TestConfigDirGuard::new(label);
        let skills = EnvVarGuard::set(get_env_name("skills_dir"), guard.path.join("skills"));
        (guard, skills)
    }

    /// Rows under the pop-up's area: the hint row, the composer and the
    /// status line of the screen it is drawn over.
    const BELOW_UPPER: u16 = 8;
    const NOT_ENABLED: &str = "not enabled in this context";
    const SKILLS_OFF: &str = "skills are disabled in this context";

    pub(super) fn entry(name: &str, workspace: bool, loaded: bool, description: &str) -> Entry {
        let path = if workspace {
            format!(".coyote/skills/{name}/SKILL.md")
        } else {
            format!("~/.config/coyote/skills/{name}/SKILL.md")
        };
        Entry {
            name: name.to_string(),
            workspace,
            loaded,
            description: description.to_string(),
            tools: Vec::new(),
            mcp_servers: Vec::new(),
            path,
            disallowed: None,
        }
    }

    fn data() -> Data {
        let mut rust_testing = entry(
            "rust-testing",
            true,
            true,
            "Write and run Rust tests the project's way: cargo nextest, insta snapshots, no network in unit tests.",
        );
        rust_testing.tools = vec!["execute_command".to_string(), "fs_read".to_string()];
        let mut release_notes = entry(
            "release-notes",
            false,
            false,
            "Draft release notes from the changelog",
        );
        release_notes.disallowed = Some(NOT_ENABLED);
        Data {
            skills: vec![
                rust_testing,
                entry(
                    "code-review",
                    false,
                    true,
                    "Review a diff against a checklist of common mistakes",
                ),
                entry("git-workflow", false, false, "Branches, commits and PRs"),
                release_notes,
                entry("writing-docs", false, false, "Write and edit user docs"),
            ],
        }
    }

    fn state_with(data: Data) -> State {
        let mut state = State::new(OpenOpts { filter: None });
        state.set_data(data);
        state
    }

    fn cx(width: u16) -> PopupCx {
        PopupCx {
            width,
            turn_running: false,
            run_in_flight: false,
        }
    }

    fn press(state: &mut State, key: PopupKey) -> PopupOutcome {
        state.on_key(key, &cx(120))
    }

    fn select(state: &mut State, name: &str) {
        while state.selected().as_deref() != Some(name) {
            let before = state.selected();
            press(state, PopupKey::Down);
            assert_ne!(state.selected(), before, "'{name}' is not listed");
        }
    }

    fn terminal(state: &State, width: u16, height: u16) -> Terminal<TestBackend> {
        let theme = Theme::fallback(true);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                let upper = Rect {
                    height: height - BELOW_UPPER,
                    ..frame.area()
                };
                state.render(frame, upper, &theme);
            })
            .unwrap();
        terminal
    }

    fn draw(state: &State, width: u16, height: u16) -> String {
        terminal(state, width, height).backend().to_string()
    }

    fn call(outcome: PopupOutcome) -> TypedJob {
        match outcome {
            PopupOutcome::Run(PopupJob::Call(call)) => call,
            PopupOutcome::Run(PopupJob::Line(line)) => panic!("the action ran a line: {line}"),
            PopupOutcome::Run(PopupJob::Detached(_)) => panic!("the action ran detached"),
            _ => panic!("the action ran nothing"),
        }
    }

    /// Why the highlighted skill's load or unload is disabled, if it is.
    fn disabled(state: &State) -> Option<String> {
        let data = state.data.as_ref().unwrap();
        let skill = data.skill(state.selected().as_deref());
        state.actions(skill).remove(0).disabled
    }

    /// Fails unless the hub's bottom border row starts with `first_hint` and
    /// runs to the corner, so no hint was cut.
    fn assert_hint_row_whole(screen: &str, first_hint: &str) {
        let start = format!(" \u{2514} {first_hint}");
        let hint_row = screen
            .lines()
            .map(|row| row.trim_matches('"'))
            .find(|row| row.starts_with(&start))
            .unwrap_or_else(|| panic!("no whole hub hint row in\n{screen}"));
        assert!(hint_row.trim_end().ends_with('\u{2518}'), "{screen}");
    }

    fn write_skill(name: &str, description: &str) {
        let file = paths::skill_file(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(
            &file,
            format!("---\ndescription: {description}\nenabled_tools: fs_read\n---\nBody.\n"),
        )
        .unwrap();
    }

    fn context(config: AppConfig) -> RequestContext {
        let app = AppState {
            config: Arc::new(config),
            ..AppState::test_default()
        };
        RequestContext::new(Arc::new(app), WorkingMode::Repl)
    }

    #[test]
    fn the_list_groups_loaded_skills_and_shows_what_the_highlighted_one_grants() {
        let state = state_with(data());
        let wide = draw(&state, 120, 36);
        assert!(wide.contains("── Loaded"), "{wide}");
        assert!(wide.contains("── Installed"), "{wide}");
        assert!(wide.contains("5 installed · 2 loaded"), "{wide}");
        assert!(wide.contains("Loading it grants"), "{wide}");
        assert!(wide.contains("execute_command, fs_read"), "{wide}");
        assert!(
            wide.contains("unload (.skill unload rust-testing)"),
            "{wide}"
        );
        assert_hint_row_whole(&wide, MOVE);
        insta::assert_snapshot!("skills_120x36", wide);
        let narrow = draw(&state, 80, 24);
        assert_hint_row_whole(&narrow, MOVE);
        insta::assert_snapshot!("skills_80x24", narrow);
    }

    #[test]
    fn workspace_skills_come_first_within_each_group() {
        let mut state = state_with(Data {
            skills: vec![
                entry("ws-new", true, false, ""),
                entry("ws-on", true, true, ""),
                entry("g-on", false, true, ""),
                entry("g-new", false, false, ""),
            ],
        });
        let mut order = vec![state.selected().unwrap()];
        loop {
            press(&mut state, PopupKey::Down);
            let now = state.selected().unwrap();
            if order.contains(&now) {
                break;
            }
            order.push(now);
        }
        assert_eq!(order, ["ws-on", "g-on", "ws-new", "g-new"]);
    }

    #[test]
    fn a_disallowed_row_is_drawn_faded_and_an_allowed_one_is_not() {
        let state = state_with(data());
        let terminal = terminal(&state, 120, 36);
        let buffer = terminal.backend().buffer();
        let faded = Theme::fallback(true).faded.add_modifier;
        assert!(!faded.is_empty());
        let cell_of = |text: &str| {
            (0..buffer.area.height)
                .find_map(|y| {
                    let row: String = (0..buffer.area.width)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect();
                    let byte = row.find(text)?;
                    Some((u16::try_from(row[..byte].chars().count()).unwrap(), y))
                })
                .unwrap_or_else(|| panic!("'{text}' is not drawn"))
        };
        for text in ["release-notes", NOT_ENABLED] {
            assert!(buffer[cell_of(text)].modifier.contains(faded), "{text}");
        }
        for text in ["git-workflow", "Branches, commits and PRs"] {
            assert!(!buffer[cell_of(text)].modifier.contains(faded), "{text}");
        }
    }

    #[test]
    fn a_disallowed_skill_is_greyed_with_its_reason() {
        let mut state = state_with(data());
        select(&mut state, "release-notes");
        assert_eq!(disabled(&state).as_deref(), Some(NOT_ENABLED));
        assert!(matches!(
            press(&mut state, PopupKey::Enter),
            PopupOutcome::None
        ));
        assert!(matches!(
            press(&mut state, PopupKey::Space),
            PopupOutcome::None
        ));
        let wide = draw(&state, 120, 36);
        assert!(wide.contains("⊘ release-notes"), "{wide}");
        assert!(wide.contains(&format!("load: {NOT_ENABLED}")), "{wide}");
        insta::assert_snapshot!("skills_disallowed_120x36", wide);

        state.on_context(&cx(80));
        state.on_key(PopupKey::Enter, &cx(80));
        assert_eq!(state.pane(), PopupPane::Detail);
        let folded = draw(&state, 80, 24);
        assert!(folded.contains(&format!("load: {NOT_ENABLED}")), "{folded}");
        assert_hint_row_whole(&folded, "Enter load/unload");
        insta::assert_snapshot!("skills_disallowed_80x24", folded);
    }

    #[test]
    fn load_and_unload_run_on_the_context() {
        let mut state = state_with(data());
        drop(call(press(&mut state, PopupKey::Enter)));
        select(&mut state, "git-workflow");
        drop(call(press(&mut state, PopupKey::Space)));
    }

    #[test]
    fn on_a_folded_screen_enter_opens_the_detail_and_space_loads() {
        let mut state = state_with(data());
        select(&mut state, "git-workflow");
        let narrow = cx(80);
        assert!(matches!(
            state.on_key(PopupKey::Enter, &narrow),
            PopupOutcome::None
        ));
        assert_eq!(state.pane(), PopupPane::Detail);
        drop(call(state.on_key(PopupKey::Enter, &narrow)));
        state.on_key(PopupKey::Esc, &narrow);
        assert_eq!(state.pane(), PopupPane::List);
        drop(call(state.on_key(PopupKey::Space, &narrow)));
    }

    #[test]
    fn a_running_turn_or_action_blocks_load_and_unload() {
        let mut state = state_with(data());
        let turn = PopupCx {
            turn_running: true,
            ..cx(120)
        };
        assert!(matches!(
            state.on_key(PopupKey::Enter, &turn),
            PopupOutcome::None
        ));
        assert_eq!(disabled(&state).as_deref(), Some(WAIT_FOR_REPLY));
        let busy = PopupCx {
            run_in_flight: true,
            ..cx(120)
        };
        state.on_context(&busy);
        assert_eq!(disabled(&state).as_deref(), Some(ANOTHER_RUN));
        state.on_context(&cx(120));
        assert_eq!(disabled(&state), None);
    }

    /// The App tells an open pop-up of a turn through `Popup::on_context`.
    #[test]
    fn the_turn_state_hook_recomputes_the_block() {
        let mut popup = Popup::Skills(state_with(data()));
        let reason = |popup: &Popup| {
            let Popup::Skills(state) = popup else {
                panic!("the pop-up is not Skills");
            };
            disabled(state)
        };
        popup.on_context(&PopupCx {
            turn_running: true,
            ..cx(120)
        });
        assert_eq!(reason(&popup).as_deref(), Some(WAIT_FOR_REPLY));
        popup.on_context(&cx(120));
        assert_eq!(reason(&popup), None);
    }

    #[test]
    fn a_result_shows_in_the_banner() {
        let mut state = state_with(data());
        state.on_result(RunResult {
            output: "Unloaded skill 'rust-testing'.\n".to_string(),
            error: None,
            cancelled: false,
        });
        let wide = draw(&state, 120, 36);
        assert!(wide.contains("Unloaded skill 'rust-testing'."), "{wide}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn load_then_unload_round_trips() {
        let _guard = isolated("skills-popup-round-trip");
        write_skill("alpha", "Alpha things");
        let mut ctx = context(AppConfig::default());
        let mut state = state_with(load(&ctx).await.unwrap());
        assert!(draw(&state, 120, 36).contains("load (.skill load alpha)"));

        call(press(&mut state, PopupKey::Enter))(&mut ctx)
            .await
            .unwrap();
        let data = load(&ctx).await.unwrap();
        assert!(data.skills[0].loaded);
        state.set_data(data);
        let wide = draw(&state, 120, 36);
        assert!(wide.contains("unload (.skill unload alpha)"), "{wide}");
        assert!(wide.contains("fs_read"), "{wide}");

        call(press(&mut state, PopupKey::Enter))(&mut ctx)
            .await
            .unwrap();
        assert!(!load(&ctx).await.unwrap().skills[0].loaded);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn load_reads_the_reason_a_context_refuses_a_skill() {
        let _guard = isolated("skills-popup-refused");
        write_skill("alpha", "Alpha things");
        write_skill("beta", "Beta things");
        let reasons = |data: &Data| {
            data.skills
                .iter()
                .map(|skill| (skill.name.clone(), skill.disallowed))
                .collect::<Vec<_>>()
        };

        let allowlisted = context(AppConfig {
            enabled_skills: Some(vec!["alpha".to_string()]),
            ..AppConfig::default()
        });
        let data = load(&allowlisted).await.unwrap();
        assert_eq!(
            reasons(&data),
            [
                ("alpha".to_string(), None),
                ("beta".to_string(), Some(NOT_ENABLED))
            ]
        );
        let mut state = state_with(data);
        select(&mut state, "beta");
        assert_eq!(disabled(&state).as_deref(), Some(NOT_ENABLED));
        assert!(draw(&state, 120, 36).contains("⊘ beta"));

        let off = context(AppConfig {
            skills_enabled: false,
            ..AppConfig::default()
        });
        let data = load(&off).await.unwrap();
        assert_eq!(
            reasons(&data),
            [
                ("alpha".to_string(), Some(SKILLS_OFF)),
                ("beta".to_string(), Some(SKILLS_OFF))
            ]
        );
        let mut state = state_with(data);
        assert_eq!(disabled(&state).as_deref(), Some(SKILLS_OFF));
        assert!(matches!(
            press(&mut state, PopupKey::Enter),
            PopupOutcome::None
        ));
    }
}
