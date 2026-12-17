//! The tools pop-up.

use super::kit::actions::{Action, ActionList};
use super::kit::detail::{DetailPane, DetailView, Section};
use super::kit::frame::{Fold, HintLadder, HubFrame, hub_frame, hub_panes};
use super::kit::list::{Column, FilterList, FilterListView, ListItem, ListRow};
use super::kit::{Banner, BannerKind};
use super::run::{PopupJob, result_banner, stay_blocked};
use super::{OpenOpts, PopupCx, PopupKey, PopupOutcome, RunResult};
use crate::config::{McpToolAccess, RequestContext, ToolRow, ToolSource, live_prefix};
use crate::tui::keys::PopupPane;
use crate::tui::plain_text;
use crate::tui::theme::Theme;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use std::cell::RefCell;

pub(crate) const OPENS_ON_BARE_COMMAND: bool = true;

const TITLE: &str = "Tools";
const COMMAND: &str = "/tool · Alt+O t";
const MOVE: &str = "↑↓ move"; // debris-exempt: the arrows are the keys
const HINTS: HintLadder = &[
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
const STATUS_HINT: &str = "Esc close  ? keys";
const LIST_COLUMNS: u16 = 62;
const MCP_TOOL: &str = "toggle its server in /mcp";

#[derive(Debug, Default)]
pub(crate) struct Data {
    tools: Vec<ToolRow>,
    /// Where toggling a tool writes.
    scope: String,
}

#[cfg(test)]
impl Data {
    /// One enabled built-in tool, toggled in the local state file.
    pub(crate) fn with_built_in_tool(name: &str) -> Self {
        Self {
            tools: vec![ToolRow {
                name: name.to_string(),
                source: ToolSource::BuiltIn,
                enabled: true,
                description: String::new(),
                via_alias: None,
                alias_refusal: None,
            }],
            scope: "local state".to_string(),
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Detail {}

pub(crate) async fn load(ctx: &RequestContext) -> anyhow::Result<Data> {
    let mut tools = ctx.tools_overview()?;
    // A server whose listing fails lists none of its tools.
    for server in ctx
        .mcp_overview()
        .into_iter()
        .filter(|server| server.running)
    {
        let Ok(detail) = ctx.mcp_server_detail(&server.name).await else {
            continue;
        };
        tools.extend(detail.tools.into_iter().map(|tool| {
            ToolRow {
                enabled: server.enabled_here && matches!(tool.access, McpToolAccess::Allowed(_)),
                description: tool
                    .description
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_string(),
                source: ToolSource::Mcp(server.name.clone()),
                via_alias: None,
                alias_refusal: None,
                name: tool.name,
            }
        }));
    }
    Ok(Data {
        tools,
        scope: ctx.tools_scope_label(),
    })
}

pub(crate) async fn load_detail(_ctx: &RequestContext, _key: &str) -> anyhow::Result<Detail> {
    Ok(Detail::default())
}

/// What the list knows a row by: an MCP tool's name may also be a
/// built-in's.
fn row_key(tool: &ToolRow) -> String {
    match &tool.source {
        ToolSource::Mcp(server) => format!("{server}/{}", tool.name),
        ToolSource::Alias(_) | ToolSource::BuiltIn => tool.name.clone(),
    }
}

fn command(text: &str) -> String {
    format!("{}{text}", live_prefix().display())
}

/// The `.tool` verb that flips the tool.
fn toggle_verb(tool: &ToolRow) -> &'static str {
    if tool.enabled { "disable" } else { "enable" }
}

fn mark(tool: &ToolRow) -> &'static str {
    if tool.enabled { "[x]" } else { "[ ]" }
}

fn tool_count(count: usize) -> String {
    if count == 1 {
        "1 tool".to_string()
    } else {
        format!("{count} tools")
    }
}

fn note(tool: &ToolRow) -> String {
    match (&tool.source, &tool.via_alias) {
        (ToolSource::Alias(tools), _) => format!("alias of {}", tool_count(tools.len())),
        (_, Some(alias)) => format!("via alias '{alias}'"),
        _ => String::new(),
    }
}

fn list_row(tool: &ToolRow) -> ListItem {
    let cells = [mark(tool).to_string(), tool.name.clone(), note(tool)];
    ListItem::Row(ListRow {
        key: row_key(tool),
        cells: cells.into_iter().map(Span::raw).collect(),
        faded: !tool.enabled,
    })
}

fn subtitle(tool: &ToolRow) -> String {
    let source = match &tool.source {
        ToolSource::Alias(tools) => {
            let names: Vec<String> = tools.iter().map(|name| format!("'{name}'")).collect();
            return format!("Alias of {}", names.join(", "));
        }
        ToolSource::BuiltIn => "Built-in".to_string(),
        ToolSource::Mcp(server) => format!("MCP server '{server}'"),
    };
    if tool.description.is_empty() {
        source
    } else {
        format!("{source} · {}", tool.description)
    }
}

fn refusal_banner(tool: &ToolRow) -> Option<Banner> {
    let refusal = tool.alias_refusal.as_deref()?;
    Some(Banner {
        kind: BannerKind::Error,
        paragraphs: vec![plain_text(refusal)],
    })
}

fn detail_pane(tool: &ToolRow, scope: &str) -> DetailPane {
    let state = if tool.enabled { "on" } else { "off" };
    let pane = DetailPane::new(tool.name.clone())
        .status(Span::raw(state))
        .subtitle(subtitle(tool));
    if matches!(tool.source, ToolSource::Mcp(_)) {
        return pane;
    }
    let mut section = Section::new("Where it's set").field("layer", scope.to_string());
    if let Some(alias) = &tool.via_alias {
        section = section.field("enabled by", format!("alias '{alias}'"));
    }
    pane.section(section)
}

fn empty_pane(text: &str) -> DetailPane {
    DetailPane::new(TITLE).section(Section::new("No tools").text(text))
}

pub(crate) struct State {
    tools: Option<Vec<ToolRow>>,
    scope: String,
    /// The banner of the last toggle's result, by the row it ran on.
    banner: Option<Box<(String, Banner)>>,
    /// The row the toggle in flight runs on.
    pending: Option<String>,
    /// Why a toggle cannot start, as of the last context the pop-up was
    /// told of.
    blocked: Option<&'static str>,
    // The kit's views draw through `&mut`, keeping the page size and the
    // scroll for the next key, while a pop-up draws through `&self`. Boxed
    // to keep this pop-up's variant of `Popup` small.
    list: Box<RefCell<FilterList>>,
    detail: Box<RefCell<DetailPane>>,
    fold: Fold,
    detail_focused: bool,
    /// The screen's width as of the last context, which decides whether
    /// a result has to open the folded detail to be seen.
    screen_columns: u16,
}

impl State {
    pub(crate) fn new(opts: OpenOpts) -> Self {
        let mut list = FilterList::new(vec![
            Column::fixed("", 3),
            Column::fixed("Tool", 32),
            Column::flex(""),
        ]);
        if let Some(filter) = opts.filter {
            list.set_query(filter);
        }
        Self {
            tools: None,
            scope: String::new(),
            banner: None,
            pending: None,
            blocked: None,
            list: Box::new(RefCell::new(list)),
            detail: Box::new(RefCell::new(DetailPane::new(TITLE))),
            fold: Fold::default(),
            detail_focused: false,
            screen_columns: 0,
        }
    }

    pub(crate) fn set_data(&mut self, data: Data) {
        let Data { tools, scope } = data;
        let mut items = Vec::new();
        let mut heading = None;
        for tool in &tools {
            let group = match &tool.source {
                ToolSource::Alias(_) => "Aliases".to_string(),
                ToolSource::BuiltIn => "Built-in".to_string(),
                ToolSource::Mcp(server) => format!("MCP · '{server}'"),
            };
            if heading.as_ref() != Some(&group) {
                items.push(ListItem::Group(group.clone()));
                heading = Some(group);
            }
            items.push(list_row(tool));
        }
        let list = self.list.get_mut();
        list.set_items(items);
        list.set_footer(Line::raw(format!("Space toggle · applies to {scope}")));
        self.tools = Some(tools);
        self.scope = scope;
        self.rebuild_detail();
    }

    pub(crate) fn set_detail(&mut self, _key: &str, _detail: Detail) {}

    pub(crate) fn on_key(&mut self, key: PopupKey, cx: &PopupCx) -> PopupOutcome {
        self.on_context(cx);
        if self.tools.is_none() {
            return match key {
                PopupKey::Esc => PopupOutcome::Close,
                _ => PopupOutcome::None,
            };
        }
        if self.list.get_mut().filtering() {
            return self.list_key(key);
        }
        let key = match key {
            PopupKey::Right if !self.detail_focused => PopupKey::Enter,
            key => key,
        };
        if matches!(key, PopupKey::Enter) && !self.detail_focused && self.selected().is_none() {
            return PopupOutcome::None;
        }
        if self.fold.on_key(key, cx.width) {
            self.focus_detail(self.fold.detail_open);
            return PopupOutcome::None;
        }
        match key {
            PopupKey::Space if !self.detail_focused => self.toggle(),
            PopupKey::Act('c') if !self.detail_focused => self
                .toggle_action()
                .and_then(|action| action.command)
                .map_or(PopupOutcome::None, PopupOutcome::ToComposer),
            PopupKey::Left | PopupKey::Esc if self.detail_focused => {
                self.focus_detail(false);
                PopupOutcome::None
            }
            _ if self.detail_focused => {
                self.detail.get_mut().on_key(key);
                PopupOutcome::None
            }
            PopupKey::Enter => {
                self.focus_detail(true);
                PopupOutcome::None
            }
            PopupKey::Esc if !self.list.get_mut().on_key(key) => PopupOutcome::Close,
            _ => self.list_key(key),
        }
    }

    pub(crate) fn on_context(&mut self, cx: &PopupCx) {
        self.blocked = stay_blocked(cx);
        self.screen_columns = cx.width;
    }

    pub(crate) fn on_result(&mut self, result: RunResult) {
        let Some(row) = self.pending.take() else {
            return;
        };
        self.banner = result_banner(&result).map(|banner| Box::new((row, banner)));
        let Some((row, banner)) = self.banner.as_deref() else {
            return;
        };
        if self.selected_key().as_ref() != Some(row) {
            return;
        }
        self.detail.get_mut().set_banner(Some(banner.clone()));
        if self.fold.on_key(PopupKey::Enter, self.screen_columns) {
            self.focus_detail(true);
        }
    }

    pub(crate) fn pane(&self) -> PopupPane {
        if self.list.borrow().filtering() {
            PopupPane::Filter
        } else if self.detail_focused {
            PopupPane::Detail
        } else {
            PopupPane::List
        }
    }

    pub(crate) fn render(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        if self.tools.is_none() {
            super::draw_loading(frame, area, theme);
            return;
        }
        let screen_columns = frame.area().width;
        let actions = ActionList::new(self.actions());
        let title = format!("{TITLE} · {}", self.scope);
        let buf = frame.buffer_mut();
        let frame = HubFrame {
            title: &title,
            command: COMMAND,
            hints: HINTS,
        };
        let body = hub_frame(area, buf, &frame, theme);
        let panes = hub_panes(
            body,
            screen_columns,
            LIST_COLUMNS,
            self.fold.detail_open,
            buf,
            theme,
        );
        if let Some(area) = panes.list {
            FilterListView {
                list: &mut self.list.borrow_mut(),
                theme,
            }
            .render(area, buf);
        }
        if let Some(area) = panes.detail {
            DetailView {
                pane: &mut self.detail.borrow_mut(),
                actions: Some(&actions),
                theme,
            }
            .render(area, buf);
        }
    }

    pub(crate) fn hint(&self, _width: u16) -> &'static str {
        STATUS_HINT
    }

    fn selected_key(&self) -> Option<String> {
        self.list.borrow().selected_key().map(str::to_string)
    }

    fn selected(&self) -> Option<&ToolRow> {
        let key = self.selected_key()?;
        self.tools
            .as_ref()?
            .iter()
            .find(|tool| row_key(tool) == key)
    }

    fn focus_detail(&mut self, focused: bool) {
        self.detail_focused = focused;
        self.fold.detail_open = focused;
        self.detail.get_mut().set_focused(focused);
    }

    fn list_key(&mut self, key: PopupKey) -> PopupOutcome {
        let before = self.selected_key();
        self.list.get_mut().on_key(key);
        if self.selected_key() != before {
            self.rebuild_detail();
        }
        PopupOutcome::None
    }

    fn rebuild_detail(&mut self) {
        let key = self.selected_key();
        let mut pane = match self.selected() {
            Some(tool) => {
                let mut pane = detail_pane(tool, &self.scope);
                let result = self
                    .banner
                    .as_deref()
                    .filter(|(row, _)| Some(row) == key.as_ref())
                    .map(|(_, banner)| banner.clone());
                pane.set_banner(result.or_else(|| refusal_banner(tool)));
                pane
            }
            None if self.tools.as_ref().is_some_and(Vec::is_empty) => {
                empty_pane("No tools are declared.")
            }
            None => empty_pane("No tool matches the filter."),
        };
        pane.set_focused(self.detail_focused);
        *self.detail.get_mut() = pane;
    }

    /// The selected tool's toggle, disabled while the context is away or
    /// when `.tool` cannot toggle it.
    fn toggle_action(&self) -> Option<Action> {
        let tool = self.selected()?;
        let mcp = matches!(tool.source, ToolSource::Mcp(_));
        let line = command(&format!("tool {} {}", toggle_verb(tool), tool.name));
        let disabled = mcp.then_some(MCP_TOOL).or(self.blocked);
        Some(Action {
            command: (!mcp).then_some(line),
            disabled: disabled.map(str::to_string),
            ..Action::new("Space", "toggle")
        })
    }

    /// The rows under the detail: the pane's own keys while it has focus,
    /// else the toggle.
    fn actions(&self) -> Vec<Action> {
        if self.detail_focused {
            return vec![
                Action::new("↑↓ PgUp", "scroll"), // debris-exempt: the arrows are the keys
                Action::new("←", "back to the list"), // debris-exempt: the arrow is the key
            ];
        }
        self.toggle_action().into_iter().collect()
    }

    fn toggle(&mut self) -> PopupOutcome {
        let Some(tool) = self.selected() else {
            return PopupOutcome::None;
        };
        if self
            .toggle_action()
            .is_none_or(|action| action.disabled.is_some())
        {
            return PopupOutcome::None;
        }
        let job = toggle_job(toggle_verb(tool), tool.name.clone());
        self.pending = self.selected_key();
        self.banner = None;
        self.detail.get_mut().set_banner(None);
        PopupOutcome::Run(job)
    }
}

/// Runs `.tool <verb> <name>` on the context. The `.tool` arm takes its
/// argument as typed, so the job calls its core instead of sending a line.
fn toggle_job(verb: &'static str, name: String) -> PopupJob {
    PopupJob::Call(Box::new(move |ctx| {
        Box::pin(async move { ctx.toggle_tool_message(verb, &name) })
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, AppState, Role, RoleLike, WorkingMode};
    use crate::function::FunctionDeclaration;
    use crate::tui::popups::run::{ANOTHER_RUN, WAIT_FOR_REPLY};
    use indexmap::IndexMap;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::sync::Arc;

    /// Rows under the pop-up's area: the hint row, the composer and the
    /// status line of the screen it is drawn over.
    const BELOW_UPPER: u16 = 8;

    fn cx(width: u16) -> PopupCx {
        PopupCx {
            width,
            turn_running: false,
            run_in_flight: false,
        }
    }

    fn tool(name: &str, source: ToolSource, enabled: bool) -> ToolRow {
        ToolRow {
            name: name.to_string(),
            source,
            enabled,
            description: String::new(),
            via_alias: None,
            alias_refusal: None,
        }
    }

    /// A context whose role turns on the 'fs' alias and `execute_command`.
    fn ctx() -> RequestContext {
        let mapping_tools: IndexMap<String, String> =
            [("fs".to_string(), "fs_read,fs_write,fs_ls".to_string())]
                .into_iter()
                .collect();
        let app = AppState {
            config: Arc::new(AppConfig {
                mapping_tools,
                ..AppConfig::default()
            }),
            ..AppState::test_default()
        };
        let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Repl);
        for (name, description) in [
            ("fs_read", "Read a file from disk"),
            ("fs_write", "Write a file"),
            ("fs_ls", "List a directory"),
            ("execute_command", "Run a shell command"),
            ("web_search", "Search the web"),
        ] {
            ctx.tool_scope
                .functions
                .append_declaration(FunctionDeclaration {
                    name: name.to_string(),
                    description: description.to_string(),
                    parameters: Default::default(),
                    agent: false,
                });
        }
        let mut role = Role::new("parser-fix", "p");
        role.set_enabled_tools(Some(vec!["fs".to_string(), "execute_command".to_string()]));
        ctx.role = Some(role);
        ctx
    }

    fn block_on<T>(future: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    fn loaded(ctx: &RequestContext) -> State {
        let mut data = block_on(load(ctx)).unwrap();
        let mut filesystem_stat = tool(
            "filesystem_stat",
            ToolSource::Mcp("filesystem".to_string()),
            false,
        );
        filesystem_stat.description = "Size, dates and type of a path".to_string();
        data.tools.push(filesystem_stat);
        let mut state = State::new(OpenOpts { filter: None });
        state.set_data(data);
        state
    }

    fn draw(state: &State, width: u16, height: u16) -> Terminal<TestBackend> {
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

    fn text(terminal: &Terminal<TestBackend>) -> String {
        terminal.backend().to_string()
    }

    fn press(state: &mut State, key: PopupKey, width: u16) -> PopupOutcome {
        state.on_key(key, &cx(width))
    }

    fn select(state: &mut State, key: &str, width: u16) {
        for _ in 0..12 {
            if state.selected_key().as_deref() == Some(key) {
                return;
            }
            press(state, PopupKey::Down, width);
        }
        panic!("no row for {key:?}");
    }

    fn call(outcome: PopupOutcome) -> super::super::run::TypedJob {
        match outcome {
            PopupOutcome::Run(PopupJob::Call(job)) => job,
            _ => panic!("not a call on the context"),
        }
    }

    fn run(job: super::super::run::TypedJob, ctx: &mut RequestContext) -> RunResult {
        match block_on(job(ctx)) {
            Ok(output) => RunResult {
                output,
                error: None,
                cancelled: false,
            },
            Err(error) => RunResult {
                output: String::new(),
                error: Some(error.to_string()),
                cancelled: false,
            },
        }
    }

    fn enabled(state: &State, key: &str) -> bool {
        state
            .tools
            .iter()
            .flatten()
            .find(|tool| row_key(tool) == key)
            .unwrap()
            .enabled
    }

    #[test]
    fn snapshot_tools() {
        let ctx = ctx();
        for (width, height) in [(120, 36), (80, 24)] {
            let mut state = loaded(&ctx);
            select(&mut state, "execute_command", width);
            insta::assert_snapshot!(
                format!("tools_{width}x{height}"),
                text(&draw(&state, width, height))
            );
        }
    }

    #[test]
    fn snapshot_tools_alias_refusal() {
        for (width, height) in [(120, 36), (80, 24)] {
            let mut ctx = ctx();
            let mut state = loaded(&ctx);
            select(&mut state, "fs_read", width);
            let result = run(call(press(&mut state, PopupKey::Space, width)), &mut ctx);
            state.on_result(result);
            insta::assert_snapshot!(
                format!("tools_alias_refusal_{width}x{height}"),
                text(&draw(&state, width, height))
            );
        }
    }

    #[test]
    fn the_alias_refusal_shows_before_and_after_a_toggle() {
        let mut ctx = ctx();
        let mut state = loaded(&ctx);
        select(&mut state, "fs_read", 120);
        let refusal = ctx
            .toggle_tool_message("disable", "fs_read")
            .unwrap_err()
            .to_string();
        let head = &refusal[..refusal.find(" in ").unwrap()];
        let screen = text(&draw(&state, 120, 36));
        assert!(screen.contains(head), "{screen}");
        let result = run(call(press(&mut state, PopupKey::Space, 120)), &mut ctx);
        assert_eq!(result.error.as_deref(), Some(refusal.as_str()));
        state.on_result(result);
        let screen = text(&draw(&state, 120, 36));
        assert!(screen.contains(head), "{screen}");
        assert!(enabled(&state, "fs_read"));
    }

    #[test]
    fn a_toggle_flips_the_row_after_reload() {
        let mut ctx = ctx();
        let mut state = loaded(&ctx);
        for (key, was) in [("execute_command", true), ("web_search", false)] {
            select(&mut state, key, 120);
            assert_eq!(enabled(&state, key), was);
            let result = run(call(press(&mut state, PopupKey::Space, 120)), &mut ctx);
            assert_eq!(result.error, None);
            state.on_result(result);
            state.set_data(block_on(load(&ctx)).unwrap());
            assert_eq!(enabled(&state, key), !was, "{key}");
            assert_eq!(state.selected_key().as_deref(), Some(key));
        }
        let screen = text(&draw(&state, 120, 36));
        assert!(
            screen.contains("Enabled tool 'web_search' (role)."),
            "{screen}"
        );
    }

    #[test]
    fn each_action_builds_its_job() {
        let mut state = loaded(&ctx());
        select(&mut state, "execute_command", 120);
        assert!(matches!(
            press(&mut state, PopupKey::Space, 120),
            PopupOutcome::Run(PopupJob::Call(_))
        ));
        state.on_result(RunResult {
            output: String::new(),
            error: None,
            cancelled: false,
        });
        assert!(matches!(
            press(&mut state, PopupKey::Act('c'), 120),
            PopupOutcome::ToComposer(line) if line == ".tool disable execute_command"
        ));
    }

    #[test]
    fn an_mcp_tool_has_no_toggle() {
        let mut state = loaded(&ctx());
        select(&mut state, "filesystem/filesystem_stat", 120);
        assert!(matches!(
            press(&mut state, PopupKey::Space, 120),
            PopupOutcome::None
        ));
        assert!(matches!(
            press(&mut state, PopupKey::Act('c'), 120),
            PopupOutcome::None
        ));
        let screen = text(&draw(&state, 120, 36));
        assert!(screen.contains(&format!("toggle: {MCP_TOOL}")), "{screen}");
    }

    #[test]
    fn the_focused_detail_ignores_the_copy_key() {
        let mut state = loaded(&ctx());
        select(&mut state, "execute_command", 120);
        press(&mut state, PopupKey::Enter, 120);
        assert!(matches!(
            press(&mut state, PopupKey::Act('c'), 120),
            PopupOutcome::None
        ));
        press(&mut state, PopupKey::Left, 120);
        assert!(matches!(
            press(&mut state, PopupKey::Act('c'), 120),
            PopupOutcome::ToComposer(line) if line == ".tool disable execute_command"
        ));
    }

    #[test]
    fn the_server_and_the_alias_tools_are_quoted() {
        let mut state = loaded(&ctx());
        select(&mut state, "fs", 120);
        let screen = text(&draw(&state, 120, 36));
        assert!(screen.contains("MCP · 'filesystem'"), "{screen}");
        assert!(
            screen.contains("Alias of 'fs_read', 'fs_write', 'fs_ls'"),
            "{screen}"
        );
    }

    #[test]
    fn the_toggle_shows_why_it_is_blocked() {
        for (turn_running, run_in_flight, reason) in
            [(true, false, WAIT_FOR_REPLY), (false, true, ANOTHER_RUN)]
        {
            let mut state = loaded(&ctx());
            select(&mut state, "execute_command", 120);
            let busy = PopupCx {
                width: 120,
                turn_running,
                run_in_flight,
            };
            assert!(matches!(
                state.on_key(PopupKey::Space, &busy),
                PopupOutcome::None
            ));
            let screen = text(&draw(&state, 120, 36));
            assert!(screen.contains(&format!("toggle: {reason}")), "{screen}");
        }
    }

    #[test]
    fn a_turn_ending_clears_its_block() {
        let mut state = loaded(&ctx());
        state.on_context(&PopupCx {
            turn_running: true,
            ..cx(120)
        });
        let screen = text(&draw(&state, 120, 36));
        assert!(screen.contains(WAIT_FOR_REPLY), "{screen}");
        state.on_context(&cx(120));
        let screen = text(&draw(&state, 120, 36));
        assert!(!screen.contains(WAIT_FOR_REPLY), "{screen}");
    }

    #[test]
    fn the_title_names_the_write_layer() {
        let state = loaded(&ctx());
        let screen = text(&draw(&state, 120, 36));
        assert!(screen.contains("Tools · role 'parser-fix'"), "{screen}");
    }
}
