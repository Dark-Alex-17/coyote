//! The MCP servers pop-up.

use super::kit::Banner;
use super::kit::actions::{Action, ActionList};
use super::kit::detail::{DetailPane, DetailView, Section};
use super::kit::frame::{Fold, HintLadder, HubFrame, hub_frame, hub_panes};
use super::kit::list::{Column, FilterList, FilterListView, ListItem, ListRow};
use super::run::{PopupJob, result_banner, stay_blocked};
use super::{OpenOpts, PopupCx, PopupId, PopupKey, PopupOutcome, RunResult};
use crate::config::{
    McpListing, McpServerDetail, McpServerRow, McpToolAccess, RequestContext, live_prefix,
};
use crate::mcp::manage::{AddOutcome, McpAddSpec, add_server};
use crate::tui::keys::PopupPane;
use crate::tui::theme::Theme;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use std::cell::RefCell;
use std::collections::HashMap;

const TITLE: &str = "MCP servers";
const COMMAND: &str = "/mcp · Alt+O m";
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
const NO_COUNT: &str = "-";
const NOT_OAUTH: &str = "stdio servers don't use OAuth";
const UNQUOTABLE: &str = "its name has both ' and \" in it";
const NOT_LOADED: &str = "Restart coyote to load it";

#[derive(Debug, Default)]
pub(crate) struct Data {
    servers: Vec<McpServerRow>,
    /// Where enabling and disabling a server writes; `None` for the
    /// global settings.
    scope: Option<String>,
    /// The running servers' details.
    details: Vec<McpServerDetail>,
}

#[derive(Debug, Default)]
pub(crate) struct Detail {
    /// `None` when the server is not running.
    server: Option<McpServerDetail>,
}

pub(crate) async fn load(ctx: &RequestContext) -> anyhow::Result<Data> {
    let mut servers = ctx.mcp_overview();
    let mut details = Vec::new();
    // A server whose listing fails still shows its row, without detail.
    for server in servers.iter_mut().filter(|server| server.running) {
        if let Ok(detail) = ctx.mcp_server_detail(&server.name).await {
            server.tool_count = Some(detail.tools.len());
            details.push(detail);
        }
    }
    Ok(Data {
        servers,
        scope: ctx.mcp_scope_label(),
        details,
    })
}

pub(crate) async fn load_detail(ctx: &RequestContext, key: &str) -> anyhow::Result<Detail> {
    if !ctx.mcp_server_running(key) {
        return Ok(Detail::default());
    }
    Ok(Detail {
        server: Some(ctx.mcp_server_detail(key).await?),
    })
}

/// `name` quoted the way the `.mcp` arms unquote it: in single quotes, or
/// in double quotes when it has a single quote. A name with both kinds
/// cannot be quoted.
fn quoted(name: &str) -> Option<String> {
    if !name.contains('\'') {
        Some(format!("'{name}'"))
    } else if !name.contains('"') {
        Some(format!("\"{name}\""))
    } else {
        None
    }
}

fn command(text: &str) -> String {
    format!("{}{text}", live_prefix().display())
}

/// The REPL line running `.mcp <verb>` on `name`, if it can be quoted.
fn mcp_line(verb: &str, name: &str) -> Option<String> {
    quoted(name).map(|name| command(&format!("mcp {verb} {name}")))
}

/// Writes `spec` to its mcp.json without the context, so it may run
/// beside a turn. An overwrite asks first, inside the pop-up.
pub(crate) fn add_server_job(spec: McpAddSpec) -> PopupJob {
    PopupJob::Detached(Box::new(move |app, prompter| {
        let name = &spec.name;
        Ok(match add_server(&spec, &app.vault, prompter)? {
            AddOutcome::Added(path) => format!(
                "MCP server '{name}' added to {}.\nRestart coyote to load it.",
                path.display()
            ),
            AddOutcome::Declined => format!("Kept the existing MCP server '{name}'."),
        })
    }))
}

/// Whether the server runs, leaving out the secrets it lacks.
fn run_state(server: &McpServerRow) -> &'static str {
    if server.running {
        "running"
    } else if server.restart_needed {
        "restart needed"
    } else if server.needs_sign_in {
        "needs sign-in"
    } else if server.enabled_here {
        "not running"
    } else {
        "off"
    }
}

fn state_text(server: &McpServerRow) -> String {
    match server.missing_secrets.as_slice() {
        [] => run_state(server).to_string(),
        [secret] => format!("missing secret '{secret}'"),
        secrets => format!("missing secrets '{}'", secrets.join("', '")),
    }
}

fn enabled_mark(server: &McpServerRow) -> &'static str {
    if server.enabled_here { "●" } else { "○" }
}

fn is_stdio(server: &McpServerRow) -> bool {
    server.transport == Some("stdio")
}

fn list_row(server: &McpServerRow) -> ListItem {
    let tools = server
        .tool_count
        .map_or_else(|| NO_COUNT.to_string(), |count| count.to_string());
    let cells = [
        enabled_mark(server).to_string(),
        server.name.clone(),
        server.transport.unwrap_or(NO_COUNT).to_string(),
        state_text(server),
        tools,
    ];
    ListItem::Row(ListRow {
        key: server.name.clone(),
        cells: cells.into_iter().map(Span::raw).collect(),
        faded: !server.enabled_here,
    })
}

/// A collapsible section for something the server declares, headed with
/// how many it listed; `None` when it does not declare it.
fn listing_section(heading: &str, listing: McpListing) -> Option<Section> {
    match listing {
        McpListing::NotDeclared => None,
        McpListing::Failed => Some(Section::collapsible(format!("{heading} (list failed)"))),
        McpListing::Listed(count) => Some(Section::collapsible(format!("{heading} ({count})"))),
    }
}

fn resources_section(detail: &McpServerDetail) -> Option<Section> {
    let section = listing_section("Resources", detail.resources)?;
    Some(match detail.resource_templates {
        McpListing::Listed(0) | McpListing::NotDeclared => section,
        McpListing::Listed(1) => section.right("+1 template"),
        McpListing::Listed(count) => section.right(format!("+{count} templates")),
        McpListing::Failed => section.right("templates: list failed"),
    })
}

fn tools_section(detail: &McpServerDetail) -> Section {
    let heading = format!("Tools ({})", detail.tools.len());
    detail
        .tools
        .iter()
        .fold(Section::collapsible(heading), |section, tool| {
            let about = match &tool.access {
                McpToolAccess::Allowed(_) => tool.description.clone(),
                McpToolAccess::Hidden(layer) => format!("hidden by the {layer} layer"),
            };
            section.line(Line::from(vec![
                Span::raw(tool.name.clone()),
                Span::raw(format!("  {about}")),
            ]))
        })
}

fn server_section(
    server: &McpServerRow,
    detail: Option<&McpServerDetail>,
    scope: Option<&str>,
) -> Option<Section> {
    let mut section = Section::new("Server");
    let mut empty = true;
    // A remote server's URL is already in the subtitle.
    if is_stdio(server) {
        if let Some(target) = &server.target {
            section = section.field("command", target.clone());
            empty = false;
        }
        if server.enabled_here
            && let Some(scope) = scope
        {
            section = section.field("enabled in", scope.to_string());
            empty = false;
        }
    }
    if let Some(detail) = detail {
        let layers: Vec<String> = detail
            .filter_layers
            .iter()
            .map(|(source, patterns)| format!("{source}: {}", patterns.join(" | ")))
            .collect();
        let layers = if layers.is_empty() {
            "(none, all tools allowed)".to_string()
        } else {
            layers.join("; ")
        };
        section = section.field("filter layers", layers);
        empty = false;
    }
    (!empty).then_some(section)
}

/// Why the server is not running, for one that is not.
fn not_running_text(server: &McpServerRow) -> &'static str {
    if server.restart_needed {
        "Not running: restart coyote to load it."
    } else if server.needs_sign_in {
        "Not running: sign in first."
    } else if server.enabled_here {
        "Not running."
    } else {
        "Not running: enable it first."
    }
}

fn detail_pane(
    server: &McpServerRow,
    detail: Option<&McpServerDetail>,
    scope: Option<&str>,
) -> DetailPane {
    // The missing secrets show in the list row and in the refusal banner.
    let mut pane = DetailPane::new(server.name.clone()).status(Span::raw(format!(
        "{} {}",
        enabled_mark(server),
        run_state(server)
    )));
    if let Some(transport) = server.transport {
        pane = match &server.target {
            Some(url) if !is_stdio(server) => pane.subtitle(format!("{transport} · {url}")),
            _ => pane.subtitle(transport),
        };
    }
    if let Some(section) = server_section(server, detail, scope) {
        pane = pane.section(section);
    }
    let Some(detail) = detail else {
        if server.running {
            return pane.section(
                Section::new("Capabilities").text("Running; its capabilities could not be listed."),
            );
        }
        if !server.missing_secrets.is_empty() {
            return pane;
        }
        return pane.section(Section::new("Capabilities").text(not_running_text(server)));
    };
    pane = pane.section(tools_section(detail));
    if let Some(section) = resources_section(detail) {
        pane = pane.section(section);
    }
    match listing_section("Prompts", detail.prompts) {
        Some(section) => pane.section(section),
        None => pane,
    }
}

fn empty_pane(text: &str) -> DetailPane {
    DetailPane::new(TITLE).section(Section::new("No servers").text(text))
}

pub(crate) struct State {
    servers: Option<Vec<McpServerRow>>,
    scope: Option<String>,
    details: HashMap<String, McpServerDetail>,
    /// The banner of the last action's result, by the server it ran on.
    /// A result no server's action brought back, such as an add's, has no
    /// server and shows whichever server is selected. Boxed, like the
    /// views below, to keep the variant small.
    banner: Option<Box<(Option<String>, Banner)>>,
    /// The server the action in flight runs on.
    pending: Option<String>,
    /// Why an action that runs on the context cannot start, as of the
    /// last context the pop-up was told of.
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
            Column::fixed("", 1),
            Column::fixed("Server", 13),
            Column::fixed("Kind", 5),
            Column::flex("State"),
            Column::fixed("Tools", 5).right_aligned(),
        ]);
        if let Some(filter) = opts.filter {
            list.set_query(filter);
        }
        Self {
            servers: None,
            scope: None,
            details: HashMap::new(),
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
        let Data {
            servers,
            scope,
            details,
        } = data;
        let (enabled, off): (Vec<&McpServerRow>, Vec<&McpServerRow>) =
            servers.iter().partition(|server| server.enabled_here);
        let mut items = Vec::new();
        for (heading, group) in [("Enabled here", enabled), ("Not enabled", off)] {
            if !group.is_empty() {
                items.push(ListItem::Group(heading.to_string()));
                items.extend(group.into_iter().map(list_row));
            }
        }
        let running = servers.iter().filter(|server| server.running).count();
        let mut footer = format!("{} configured · {running} running", servers.len());
        if let Some(scope) = &scope {
            footer.push_str(&format!(" · applies to {scope}"));
        }
        let list = self.list.get_mut();
        list.set_items(items);
        list.set_footer(Line::raw(footer));
        self.details = details
            .into_iter()
            .map(|detail| (detail.name.clone(), detail))
            .collect();
        self.servers = Some(servers);
        self.scope = scope;
        self.rebuild_detail();
    }

    pub(crate) fn set_detail(&mut self, key: &str, detail: Detail) {
        match detail.server {
            Some(server) => self.details.insert(key.to_string(), server),
            None => self.details.remove(key),
        };
        if self.selected_key().as_deref() == Some(key) {
            self.rebuild_detail();
        }
    }

    pub(crate) fn on_key(&mut self, key: PopupKey, cx: &PopupCx) -> PopupOutcome {
        self.on_context(cx);
        if self.servers.is_none() {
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
        if let PopupKey::Act(c) = key {
            return self.act(c);
        }
        match key {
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
        let server = self.pending.take();
        self.banner = result_banner(&result).map(|banner| Box::new((server, banner)));
        let Some((server, banner)) = self.banner.as_deref() else {
            return;
        };
        if server.is_some() && self.selected_key() != *server {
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
        if self.servers.is_none() {
            super::draw_loading(frame, area, theme);
            return;
        }
        let screen_columns = frame.area().width;
        let actions = ActionList::new(self.actions());
        let buf = frame.buffer_mut();
        let frame = HubFrame {
            title: TITLE,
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

    fn selected(&self) -> Option<&McpServerRow> {
        let key = self.selected_key()?;
        self.servers
            .as_ref()?
            .iter()
            .find(|server| server.name == key)
    }

    fn focus_detail(&mut self, focused: bool) {
        self.detail_focused = focused;
        self.fold.detail_open = focused;
        self.detail.get_mut().set_focused(focused);
    }

    /// Hands `key` to the list; a move to another server shows its
    /// detail and asks for it fresh when the server runs.
    fn list_key(&mut self, key: PopupKey) -> PopupOutcome {
        let before = self.selected_key();
        self.list.get_mut().on_key(key);
        let after = self.selected_key();
        if after == before {
            return PopupOutcome::None;
        }
        self.rebuild_detail();
        match self.selected() {
            Some(server) if server.running => PopupOutcome::LoadDetail(server.name.clone()),
            _ => PopupOutcome::None,
        }
    }

    fn rebuild_detail(&mut self) {
        let mut pane = match self.selected() {
            Some(server) => detail_pane(
                server,
                self.details.get(&server.name),
                self.scope.as_deref(),
            ),
            None if self.servers.as_ref().is_some_and(Vec::is_empty) => {
                empty_pane("No MCP servers are configured.")
            }
            None => empty_pane("No server matches the filter."),
        };
        pane.set_focused(self.detail_focused);
        let key = self.selected_key();
        pane.set_banner(
            self.banner
                .as_deref()
                .filter(|(server, _)| server.is_none() || *server == key)
                .map(|(_, banner)| banner.clone()),
        );
        *self.detail.get_mut() = pane;
    }

    /// The rows under the detail: the pane's own keys while it has focus,
    /// else the list's actions. With focus, a server showing a result
    /// banner or missing secrets keeps its e/d/a and v rows too, since the
    /// banner's text names those keys.
    fn actions(&self) -> Vec<Action> {
        if !self.detail_focused {
            return self.list_actions();
        }
        let key = self.selected_key();
        let has_banner = self
            .banner
            .as_deref()
            .is_some_and(|(server, _)| server.is_some() && *server == key);
        let has_missing = self
            .selected()
            .is_some_and(|server| !server.missing_secrets.is_empty());
        let server_rows = if has_banner || has_missing {
            self.list_actions()
                .into_iter()
                .filter(|action| matches!(action.key, "e" | "d" | "a" | "v"))
                .collect()
        } else {
            Vec::new()
        };
        let detail = self.detail.borrow();
        let toggle = detail.focused_section().map(|(heading, open)| {
            let verb = if open { "collapse" } else { "expand" };
            let name = heading.split_once(" (").map_or(heading, |(name, _)| name);
            Action::new("Enter", format!("{verb} {name}"))
        });
        server_rows
            .into_iter()
            .chain(toggle)
            .chain([
                Action::new("↑↓ PgUp", "scroll"), // debris-exempt: the arrows are the keys
                Action::new("←", "back to the list"), // debris-exempt: the arrow is the key
            ])
            .collect()
    }

    /// The selected server's actions, each one that runs on the context
    /// disabled while the context is away. These keys fire while the
    /// detail has focus too. The arrow and Enter rows name keys `on_key`
    /// handles; neither fires an action.
    fn list_actions(&self) -> Vec<Action> {
        let mut actions = Vec::new();
        if let Some(server) = self.selected() {
            if server.running {
                let into = "into this pane: expand tools, resources, prompts";
                actions.push(Action::new("→", into)); // debris-exempt: the arrow is the key
            }
            let stay = |verb: &str, label: &str, key: &'static str, reason: Option<&str>| {
                let line = mcp_line(verb, &server.name);
                let disabled = reason
                    .or(server.restart_needed.then_some(NOT_LOADED))
                    .or(line.is_none().then_some(UNQUOTABLE))
                    .or(self.blocked);
                Action {
                    command: line,
                    disabled: disabled.map(str::to_string),
                    ..Action::new(key, label)
                }
            };
            let toggle = if server.enabled_here {
                stay("disable", "disable", "d", None)
            } else {
                stay("enable", "enable", "e", None)
            };
            // A server left out for missing secrets has no loaded entry to
            // sign in with until its secrets are in the vault.
            let signs_in = server.transport.is_some() && server.missing_secrets.is_empty();
            let sign_in = signs_in.then(|| {
                let not_oauth = is_stdio(server).then_some(NOT_OAUTH);
                stay("auth", "sign in", "a", not_oauth)
            });
            if server.needs_sign_in && !server.running {
                actions.extend(sign_in);
                actions.push(toggle);
            } else {
                actions.push(toggle);
                actions.extend(sign_in);
            }
            if let Some(secret) = server.missing_secrets.first() {
                actions.push(Action::new(
                    "v",
                    format!("add '{secret}' to the vault (opens Vault)"),
                ));
            }
            if !server.running && !server.needs_sign_in {
                actions.push(Action {
                    disabled: Some("not running".to_string()),
                    ..Action::new("Enter", "resources, prompts and tools")
                });
            }
        }
        actions.push(Action {
            command: Some(command("mcp add")),
            ..Action::new("n", "add a server")
        });
        actions.push(Action {
            command: Some(command("edit mcp-config")),
            ..Action::new("E", "edit mcp.json")
        });
        actions
    }

    fn act(&mut self, c: char) -> PopupOutcome {
        let actions = self.list_actions();
        if c == 'c' {
            return actions
                .into_iter()
                .filter(|action| matches!(action.key, "e" | "d" | "a"))
                .find_map(|action| action.command)
                .map_or(PopupOutcome::None, PopupOutcome::ToComposer);
        }
        let actions = ActionList::new(actions);
        let Some(action) = actions.fire(PopupKey::Act(c)) else {
            return PopupOutcome::None;
        };
        match (action.key, action.command.clone()) {
            ("e" | "d" | "a", Some(line)) => {
                self.pending = self.selected_key();
                self.banner = None;
                self.detail.get_mut().set_banner(None);
                PopupOutcome::Run(PopupJob::Line(line))
            }
            ("n", _) => PopupOutcome::Open {
                id: PopupId::McpAdd,
                filter: None,
            },
            ("v", _) => PopupOutcome::Open {
                id: PopupId::Vault,
                filter: self
                    .selected()
                    .and_then(|server| server.missing_secrets.first().cloned()),
            },
            ("E", Some(line)) => PopupOutcome::Leave(line),
            _ => PopupOutcome::None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::test_fixtures::{FixtureServer, add_fixture_server};
    use crate::config::{
        AppConfig, AppState, CommandPrefix, LivePrefix, McpRuntime, McpToolDetail, WorkingMode,
        live_prefix_override,
    };
    use crate::mcp::{McpServer, McpServersConfig, McpTransportType};
    use crate::testing::TestConfigDirGuard;
    use crate::tui::popups::run::{ANOTHER_RUN, WAIT_FOR_REPLY};
    use crate::tui::popups::{self, PopupData};
    use crate::utils::create_abort_signal;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serial_test::serial;
    use std::sync::Arc;

    /// Rows under the pop-up's area: the hint row, the composer and the
    /// status line of the screen it is drawn over.
    const BELOW_UPPER: u16 = 8;
    const SQLITE_SECRET: &str = "SQLITE_DB_PATH";

    fn cx(width: u16) -> PopupCx {
        PopupCx {
            width,
            turn_running: false,
            run_in_flight: false,
        }
    }

    fn row(name: &str, transport: Option<&'static str>) -> McpServerRow {
        McpServerRow {
            name: name.to_string(),
            enabled_here: false,
            transport,
            target: None,
            running: false,
            tool_count: None,
            missing_secrets: Vec::new(),
            needs_sign_in: false,
            restart_needed: false,
        }
    }

    fn detail(name: &str, tools: &[(&str, &str)]) -> McpServerDetail {
        McpServerDetail {
            name: name.to_string(),
            transport: "stdio",
            serves_tools: true,
            resources: McpListing::NotDeclared,
            resource_templates: McpListing::NotDeclared,
            prompts: McpListing::NotDeclared,
            filter_layers: Vec::new(),
            tools: tools
                .iter()
                .map(|(name, about)| McpToolDetail {
                    name: name.to_string(),
                    description: about.to_string(),
                    access: McpToolAccess::Allowed(Vec::new()),
                })
                .collect(),
            dead_patterns: Vec::new(),
        }
    }

    fn hub_data() -> Data {
        let filesystem = McpServerRow {
            enabled_here: true,
            target: Some("mcp-fs --root ~/notes".to_string()),
            running: true,
            tool_count: Some(14),
            ..row("filesystem", Some("stdio"))
        };
        let docs = McpServerRow {
            enabled_here: true,
            target: Some("https://docs.example.com/mcp".to_string()),
            running: true,
            tool_count: Some(3),
            ..row("docs-search", Some("http"))
        };
        let github = McpServerRow {
            enabled_here: true,
            target: Some("https://mcp.example.com/github".to_string()),
            needs_sign_in: true,
            ..row("github", Some("http"))
        };
        let sqlite = McpServerRow {
            missing_secrets: vec![SQLITE_SECRET.to_string()],
            target: Some("mcp-sqlite --db {{SQLITE_DB_PATH}}".to_string()),
            ..row("sqlite", Some("stdio"))
        };
        let filesystem_detail = McpServerDetail {
            resources: McpListing::Listed(3),
            resource_templates: McpListing::Listed(1),
            prompts: McpListing::Listed(2),
            ..detail(
                "filesystem",
                &[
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
                ],
            )
        };
        Data {
            servers: vec![
                filesystem,
                docs,
                github,
                sqlite,
                row("notes", Some("sse")),
                row("browser", Some("stdio")),
            ],
            scope: Some("session 'parser-fix'".to_string()),
            details: vec![
                filesystem_detail,
                detail(
                    "docs-search",
                    &[("search", ""), ("fetch", ""), ("cite", "")],
                ),
            ],
        }
    }

    fn hub() -> State {
        let mut state = State::new(OpenOpts { filter: None });
        state.set_data(hub_data());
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

    fn select(state: &mut State, name: &str, width: u16) {
        for _ in 0..8 {
            if state.selected_key().as_deref() == Some(name) {
                return;
            }
            press(state, PopupKey::Down, width);
        }
        panic!("no row for {name:?}");
    }

    fn line(outcome: PopupOutcome) -> String {
        match outcome {
            PopupOutcome::Run(PopupJob::Line(line)) => line,
            _ => panic!("not a REPL line run"),
        }
    }

    fn missing_secret_message() -> String {
        let ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Repl);
        ctx.mcp_missing_secrets_message("sqlite", &[SQLITE_SECRET.to_string()])
    }

    #[test]
    fn snapshot_mcp_list() {
        for (width, height) in [(120, 36), (80, 24)] {
            let state = hub();
            insta::assert_snapshot!(
                format!("mcp_list_{width}x{height}"),
                text(&draw(&state, width, height))
            );
        }
    }

    #[test]
    fn snapshot_mcp_detail_expanded() {
        for (width, height) in [(120, 36), (80, 24)] {
            let mut state = hub();
            press(&mut state, PopupKey::Enter, width);
            press(&mut state, PopupKey::Enter, width);
            insta::assert_snapshot!(
                format!("mcp_detail_expanded_{width}x{height}"),
                text(&draw(&state, width, height))
            );
        }
    }

    #[test]
    #[serial]
    fn the_popup_shows_every_command_in_the_prefix_in_use() {
        let live = LivePrefix::default();
        live.store(CommandPrefix::Slash);
        let _prefix = live_prefix_override::install(live);
        let mut state = hub();
        let shown = text(&draw(&state, 120, 36));
        for wanted in [
            "disable (/mcp disable 'filesystem')",
            "add a server (/mcp add)",
            "edit mcp.json (/edit mcp-config)",
        ] {
            assert!(shown.contains(wanted), "{wanted}:\n{shown}");
        }
        assert_eq!(popups::dot_commands(&shown), Vec::<&str>::new(), "{shown}");

        select(&mut state, "github", 120);
        let shown = text(&draw(&state, 120, 36));
        assert!(shown.contains("sign in (/mcp auth 'github')"), "{shown}");
        assert_eq!(popups::dot_commands(&shown), Vec::<&str>::new(), "{shown}");
    }

    #[test]
    fn snapshot_mcp_sign_in_failed() {
        for (width, height) in [(120, 36), (80, 24)] {
            let mut state = hub();
            select(&mut state, "github", width);
            let run = line(press(&mut state, PopupKey::Act('a'), width));
            assert_eq!(run, ".mcp auth 'github'");
            state.on_result(RunResult {
                output: String::new(),
                error: Some(
                    "Sign-in failed: the provider returned access_denied.\n\
                     Nothing was saved. Press a to try again."
                        .to_string(),
                ),
                cancelled: false,
            });
            insta::assert_snapshot!(
                format!("mcp_sign_in_failed_{width}x{height}"),
                text(&draw(&state, width, height))
            );
        }
    }

    #[test]
    fn snapshot_mcp_missing_secret() {
        for (width, height) in [(120, 36), (80, 24)] {
            let mut state = hub();
            select(&mut state, "sqlite", width);
            let run = line(press(&mut state, PopupKey::Act('e'), width));
            assert_eq!(run, ".mcp enable 'sqlite'");
            state.on_result(RunResult {
                output: String::new(),
                error: Some(missing_secret_message()),
                cancelled: false,
            });
            insta::assert_snapshot!(
                format!("mcp_missing_secret_{width}x{height}"),
                text(&draw(&state, width, height))
            );
        }
    }

    #[test]
    fn a_missing_secret_refusal_offers_the_vault_on_v() {
        let mut state = hub();
        select(&mut state, "sqlite", 120);
        press(&mut state, PopupKey::Act('e'), 120);
        state.on_result(RunResult {
            output: String::new(),
            error: Some(missing_secret_message()),
            cancelled: false,
        });
        let screen = text(&draw(&state, 120, 36));
        assert!(screen.contains("has no secret named"), "{screen}");
        assert!(screen.contains("v        add 'SQLITE_DB_PATH'"), "{screen}");
        match press(&mut state, PopupKey::Act('v'), 120) {
            PopupOutcome::Open {
                id: PopupId::Vault,
                filter,
            } => assert_eq!(filter.as_deref(), Some(SQLITE_SECRET)),
            _ => panic!("v must open the vault"),
        }
    }

    #[test]
    fn the_vault_row_stays_beside_a_refusal_at_80_columns() {
        let mut state = hub();
        select(&mut state, "sqlite", 80);
        press(&mut state, PopupKey::Act('e'), 80);
        state.on_result(RunResult {
            output: String::new(),
            error: Some(missing_secret_message()),
            cancelled: false,
        });
        let screen = text(&draw(&state, 80, 24));
        assert!(screen.contains("has no secret named"), "{screen}");
        assert!(screen.contains("add 'SQLITE_DB_PATH'"), "{screen}");
    }

    #[test]
    fn the_sign_in_row_stays_beside_a_failed_sign_in_at_80_columns() {
        let mut state = hub();
        select(&mut state, "github", 80);
        press(&mut state, PopupKey::Act('a'), 80);
        state.on_result(RunResult {
            output: String::new(),
            error: Some("Sign-in failed. Press a to try again.".to_string()),
            cancelled: false,
        });
        let screen = text(&draw(&state, 80, 24));
        assert!(screen.contains("Press a to try again"), "{screen}");
        assert!(screen.contains("sign in"), "{screen}");
        assert!(state.actions().iter().any(|action| action.key == "a"));
    }

    #[test]
    fn a_running_server_without_a_detail_says_its_listing_failed() {
        let running = McpServerRow {
            enabled_here: true,
            running: true,
            ..row("probe", Some("stdio"))
        };
        let mut state = State::new(OpenOpts { filter: None });
        state.set_data(Data {
            servers: vec![running],
            scope: None,
            details: vec![detail("probe", &[("ping", "")])],
        });
        assert!(!text(&draw(&state, 120, 36)).contains("could not be listed"));
        state.set_detail("probe", Detail { server: None });
        let screen = text(&draw(&state, 120, 36));
        assert!(
            screen.contains("Running; its capabilities could not be listed."),
            "{screen}"
        );
        assert!(!screen.contains("Not running"), "{screen}");

        let mut state = State::new(OpenOpts { filter: None });
        state.set_data(Data {
            servers: vec![McpServerRow {
                enabled_here: true,
                running: true,
                ..row("probe", Some("stdio"))
            }],
            scope: None,
            details: Vec::new(),
        });
        let screen = text(&draw(&state, 120, 36));
        assert!(
            screen.contains("Running; its capabilities could not be listed."),
            "{screen}"
        );
    }

    #[test]
    fn each_action_builds_its_job() {
        let mut state = hub();
        assert_eq!(
            line(press(&mut state, PopupKey::Act('d'), 120)),
            ".mcp disable 'filesystem'"
        );
        state.on_result(RunResult {
            output: String::new(),
            error: None,
            cancelled: false,
        });
        assert!(matches!(
            press(&mut state, PopupKey::Act('a'), 120),
            PopupOutcome::None
        ));
        assert!(matches!(
            press(&mut state, PopupKey::Act('n'), 120),
            PopupOutcome::Open {
                id: PopupId::McpAdd,
                filter: None
            }
        ));
        assert!(matches!(
            press(&mut state, PopupKey::Act('E'), 120),
            PopupOutcome::Leave(line) if line == ".edit mcp-config"
        ));
        assert!(matches!(
            press(&mut state, PopupKey::Act('c'), 120),
            PopupOutcome::ToComposer(line) if line == ".mcp disable 'filesystem'"
        ));
    }

    #[test]
    fn built_lines_quote_a_name_with_a_space_and_a_quote() {
        let names = [("my db", "'my db'"), ("it's db", "\"it's db\"")];
        for (name, quoted) in names {
            for (enabled_here, key, verb) in [(false, 'e', "enable"), (true, 'd', "disable")] {
                let mut state = State::new(OpenOpts { filter: None });
                state.set_data(Data {
                    servers: vec![McpServerRow {
                        enabled_here,
                        ..row(name, Some("http"))
                    }],
                    ..Data::default()
                });
                assert_eq!(
                    line(press(&mut state, PopupKey::Act(key), 120)),
                    format!(".mcp {verb} {quoted}")
                );
                state.on_result(RunResult {
                    output: String::new(),
                    error: None,
                    cancelled: false,
                });
                assert_eq!(
                    line(press(&mut state, PopupKey::Act('a'), 120)),
                    format!(".mcp auth {quoted}")
                );
            }
        }
    }

    #[test]
    fn c_copies_only_the_selected_servers_own_command() {
        let mut state = State::new(OpenOpts { filter: None });
        state.set_data(Data {
            servers: vec![row("it's \"db\"", Some("http"))],
            ..Data::default()
        });
        assert!(matches!(
            press(&mut state, PopupKey::Act('c'), 120),
            PopupOutcome::None
        ));
        let mut state = State::new(OpenOpts { filter: None });
        state.set_data(Data::default());
        assert!(matches!(
            press(&mut state, PopupKey::Act('c'), 120),
            PopupOutcome::None
        ));
    }

    #[test]
    fn the_arrow_and_enter_rows_fire_nothing() {
        let mut state = hub();
        let screen = text(&draw(&state, 120, 36));
        assert!(screen.contains("into this pane"), "{screen}");
        assert!(matches!(
            press(&mut state, PopupKey::Act('→'), 120), // debris-exempt: the arrow is the key
            PopupOutcome::None
        ));
        select(&mut state, "notes", 120);
        let actions = state.actions();
        let enter = actions.iter().find(|action| action.key == "Enter");
        assert!(
            enter.is_some_and(|row| row.command.is_none() && row.disabled.is_some()),
            "{enter:?}"
        );
    }

    #[test]
    fn a_name_with_both_quotes_disables_its_actions() {
        let mut state = State::new(OpenOpts { filter: None });
        state.set_data(Data {
            servers: vec![row("it's \"db\"", Some("http"))],
            ..Data::default()
        });
        assert!(matches!(
            press(&mut state, PopupKey::Act('e'), 120),
            PopupOutcome::None
        ));
        let screen = text(&draw(&state, 120, 36));
        assert!(screen.contains(UNQUOTABLE), "{screen}");
    }

    #[test]
    fn a_server_written_since_startup_needs_a_restart_before_its_actions() {
        let mut state = State::new(OpenOpts { filter: None });
        state.set_data(Data {
            servers: vec![McpServerRow {
                restart_needed: true,
                ..row("probe-new", Some("http"))
            }],
            ..Data::default()
        });
        for key in ['e', 'a'] {
            assert!(matches!(
                press(&mut state, PopupKey::Act(key), 120),
                PopupOutcome::None
            ));
        }
        let screen = text(&draw(&state, 120, 36));
        assert!(screen.contains("restart needed"), "{screen}");
        assert!(
            screen.contains(&format!("enable: {NOT_LOADED}")),
            "{screen}"
        );
        assert!(
            screen.contains(&format!("sign in: {NOT_LOADED}")),
            "{screen}"
        );
    }

    #[test]
    fn stay_actions_show_why_they_are_blocked() {
        for (turn_running, run_in_flight, reason) in
            [(true, false, WAIT_FOR_REPLY), (false, true, ANOTHER_RUN)]
        {
            let mut state = hub();
            let busy = PopupCx {
                width: 120,
                turn_running,
                run_in_flight,
            };
            assert!(matches!(
                state.on_key(PopupKey::Act('d'), &busy),
                PopupOutcome::None
            ));
            let screen = text(&draw(&state, 120, 36));
            assert!(screen.contains(&format!("disable: {reason}")), "{screen}");
        }
    }

    #[test]
    fn the_end_of_a_run_clears_the_block_it_set() {
        let mut state = hub();
        line(press(&mut state, PopupKey::Act('d'), 120));
        state.on_context(&PopupCx {
            run_in_flight: true,
            ..cx(120)
        });
        let screen = text(&draw(&state, 120, 36));
        assert!(screen.contains(ANOTHER_RUN), "{screen}");
        state.set_data(hub_data());
        let screen = text(&draw(&state, 120, 36));
        assert!(screen.contains(ANOTHER_RUN), "{screen}");
        state.on_result(RunResult {
            output: String::new(),
            error: None,
            cancelled: false,
        });
        state.on_context(&cx(120));
        let screen = text(&draw(&state, 120, 36));
        assert!(!screen.contains(ANOTHER_RUN), "{screen}");
    }

    #[test]
    fn a_turn_ending_clears_its_block() {
        let mut state = hub();
        let busy = PopupCx {
            turn_running: true,
            ..cx(120)
        };
        state.on_context(&busy);
        let screen = text(&draw(&state, 120, 36));
        assert!(screen.contains(WAIT_FOR_REPLY), "{screen}");
        state.on_context(&cx(120));
        let screen = text(&draw(&state, 120, 36));
        assert!(!screen.contains(WAIT_FOR_REPLY), "{screen}");
    }

    #[test]
    fn a_result_banner_stays_with_the_server_it_ran_on() {
        let mut state = hub();
        assert_eq!(
            line(press(&mut state, PopupKey::Act('d'), 120)),
            ".mcp disable 'filesystem'"
        );
        press(&mut state, PopupKey::Down, 120);
        assert_eq!(state.selected_key().as_deref(), Some("docs-search"));
        state.on_result(RunResult {
            output: String::new(),
            error: Some("Disabling failed.".to_string()),
            cancelled: false,
        });
        let screen = text(&draw(&state, 120, 36));
        assert!(!screen.contains("Disabling failed."), "{screen}");
        press(&mut state, PopupKey::Up, 120);
        let screen = text(&draw(&state, 120, 36));
        assert!(screen.contains("Disabling failed."), "{screen}");
    }

    #[test]
    fn enter_on_an_empty_list_keeps_the_list_focused() {
        let mut state = State::new(OpenOpts { filter: None });
        state.set_data(Data::default());
        for key in [PopupKey::Enter, PopupKey::Right] {
            press(&mut state, key, 120);
            assert!(matches!(state.pane(), PopupPane::List));
        }
    }

    fn app_state(servers: &[&str], blocked: &[(&str, &str)], enabled: &[&str]) -> AppState {
        let stdio = |name: &&str| {
            (
                name.to_string(),
                McpServer {
                    transport_type: McpTransportType::Stdio,
                    command: Some("echo".to_string()),
                    args: None,
                    env: None,
                    cwd: None,
                    url: None,
                    headers: None,
                    oauth: None,
                    allowed_tools: None,
                    initialize_timeout: None,
                },
            )
        };
        AppState {
            config: Arc::new(AppConfig {
                enabled_mcp_servers: Some(enabled.iter().map(|name| name.to_string()).collect()),
                ..AppConfig::default()
            }),
            mcp_config: Some(McpServersConfig {
                mcp_servers: servers.iter().map(stdio).collect(),
                blocked: blocked
                    .iter()
                    .map(|(name, secret)| (name.to_string(), vec![secret.to_string()]))
                    .collect(),
            }),
            ..AppState::test_default()
        }
    }

    #[test]
    fn the_focused_detail_lists_its_own_keys_and_the_list_keys_still_fire() {
        let mut state = hub();
        press(&mut state, PopupKey::Enter, 120);
        let keys = |state: &State| -> Vec<(&'static str, String)> {
            state
                .actions()
                .into_iter()
                .map(|action| (action.key, action.label))
                .collect()
        };
        assert_eq!(keys(&state)[0], ("Enter", "expand Tools".to_string()));
        press(&mut state, PopupKey::Enter, 120);
        assert_eq!(
            keys(&state)
                .iter()
                .map(|(_, label)| label.as_str())
                .collect::<Vec<_>>(),
            ["collapse Tools", "scroll", "back to the list"]
        );
        assert!(
            state
                .actions()
                .iter()
                .all(|action| action.command.is_none())
        );
        assert_eq!(
            line(press(&mut state, PopupKey::Act('d'), 120)),
            ".mcp disable 'filesystem'"
        );
    }

    #[test]
    fn a_built_enable_line_reaches_toggle_mcp_server_unquoted() {
        let name = "it's db";
        let mut state = State::new(OpenOpts { filter: None });
        state.set_data(Data {
            servers: vec![row(name, Some("stdio"))],
            ..Data::default()
        });
        let run = line(press(&mut state, PopupKey::Act('e'), 120));
        let arg = run.strip_prefix(".mcp enable ").expect("an enable line");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let app = app_state(&[name], &[], &[name]);
        let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Repl);
        runtime
            .block_on(ctx.toggle_mcp_server("enable", arg, create_abort_signal()))
            .expect("an enabled server enables again");

        let app = app_state(&[], &[(name, SQLITE_SECRET)], &[]);
        let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Repl);
        let refusal = runtime
            .block_on(ctx.toggle_mcp_server("enable", arg, create_abort_signal()))
            .unwrap_err()
            .to_string();
        assert_eq!(
            refusal,
            ctx.mcp_missing_secrets_message(name, &[SQLITE_SECRET.to_string()])
        );
    }

    #[test]
    #[serial]
    fn the_popup_loads_configured_servers_and_shows_them() {
        let _config = TestConfigDirGuard::new("mcp-popup-load");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let app = app_state(
            &["filesystem", "browser"],
            &[("sqlite", SQLITE_SECRET)],
            &["filesystem"],
        );
        let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Repl);
        let (data, _server) = runtime.block_on(async {
            let mut mcp = McpRuntime::new();
            let server = add_fixture_server(
                &mut mcp,
                "filesystem",
                FixtureServer {
                    tool_names: vec!["read_file", "write_file"],
                    ..Default::default()
                },
            )
            .await;
            ctx.tool_scope.mcp_runtime = mcp;
            (
                popups::load(PopupId::Mcp, &ctx, None).await.unwrap(),
                server,
            )
        });
        assert!(matches!(data, PopupData::Mcp(_)));
        let mut popup = popups::Popup::open(PopupId::Mcp, OpenOpts { filter: None });
        popup.set_data(data);

        let theme = Theme::fallback(true);
        let mut terminal = Terminal::new(TestBackend::new(120, 36)).unwrap();
        terminal
            .draw(|frame| popup.render(frame, frame.area(), &theme))
            .unwrap();
        let screen = text(&terminal);
        for shown in [
            "Enabled here",
            "Not enabled",
            "● filesystem",
            "○ browser",
            "○ sqlite",
            "missing secret",
            "Tools (2)",
            "3 configured · 1 running",
        ] {
            assert!(screen.contains(shown), "{shown:?} not in:\n{screen}");
        }
        let filesystem = screen
            .lines()
            .find(|line| line.contains("● filesystem"))
            .unwrap();
        assert!(filesystem.contains("running"), "{filesystem}");
        assert!(filesystem.contains(" 2 "), "{filesystem}");
    }
}
