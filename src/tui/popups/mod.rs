//! The pop-ups drawn over the transcript: one per area a bare command
//! names, plus the sub-pop-ups an area opens over itself. Each lives in
//! its own file with the same shape; this module names them, maps the
//! bare commands to them and dispatches to the one that is open.

mod agent_vars;
mod agents;
mod client_add;
mod clients;
mod kit;
mod mcp;
mod mcp_add;
mod mesh;
mod models;
mod rags;
mod roles;
pub(crate) mod run;
mod sessions;
mod sign_in;
mod skills;
mod tools;
mod vault;

pub(crate) use mesh::online_count;

use super::keys::PopupPane;
use super::theme::Theme;
use crate::config::notices::NoticeSource;
use crate::config::{AppConfig, RequestContext};
use crate::prompt::{PromptAnswer, PromptRequest};
use crossterm::event::KeyEvent;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::{Clear, Paragraph};
#[cfg(test)]
use std::cell::Cell;
use std::sync::mpsc;
use std::time::Duration;

const LOADING: &str = "Loading...";
const CLOSE_HINT: &str = "Esc close";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PopupId {
    Mcp,
    Tools,
    Skills,
    Vault,
    Clients,
    Models,
    Roles,
    Rags,
    Sessions,
    Agents,
    Mesh,
    SignIn,
    McpAdd,
    ClientAdd,
    AgentVars,
}

/// The commands whose bare line opens an area's pop-up, spelled without
/// their sigil.
const BARE_COMMANDS: [(&str, PopupId); 12] = [
    ("mcp", PopupId::Mcp),
    ("tool", PopupId::Tools),
    ("skill", PopupId::Skills),
    ("vault", PopupId::Vault),
    ("client", PopupId::Clients),
    ("model", PopupId::Models),
    ("models", PopupId::Models),
    ("role", PopupId::Roles),
    ("rag", PopupId::Rags),
    ("session", PopupId::Sessions),
    ("agent", PopupId::Agents),
    ("mesh", PopupId::Mesh),
];

/// How an area reads a command line: what it is to show, when the line is
/// its own.
type ClaimsLine = fn(&str) -> Option<String>;

/// The areas that may claim a command line in place of the composer.
const LINE_CLAIMS: [(PopupId, ClaimsLine); 1] = [(PopupId::Mesh, mesh::claims_line)];

#[cfg(test)]
thread_local! {
    static ESC_IGNORED: Cell<bool> = const { Cell::new(false) };
}

impl PopupId {
    /// The area a command named `name` (no sigil, no arguments) opens.
    pub(crate) fn from_command(name: &str) -> Option<Self> {
        BARE_COMMANDS
            .into_iter()
            .find(|(command, _)| *command == name)
            .map(|(_, id)| id)
    }

    /// Whether a bare line of this area's command opens its pop-up
    /// instead of reaching the REPL; the sub-pop-ups have no command.
    pub(crate) fn opens_on_bare_command(self) -> bool {
        !self.opens_over_opener()
    }

    /// Whether this pop-up opens over the one it was opened from, which
    /// closing it gives back; any other replaces the pop-up open.
    pub(crate) fn opens_over_opener(self) -> bool {
        matches!(
            self,
            PopupId::SignIn | PopupId::McpAdd | PopupId::ClientAdd | PopupId::AgentVars
        )
    }
}

/// Makes the open pop-up answer Esc with `PopupOutcome::None` on this
/// thread, as one that backs out of a field would, until the guard drops.
#[cfg(test)]
fn ignore_esc() -> IgnoredEsc {
    ESC_IGNORED.with(|ignored| ignored.set(true));
    IgnoredEsc
}

#[cfg(test)]
struct IgnoredEsc;

/// The words of `text` that read as a command written with a `.`.
#[cfg(test)]
fn dot_commands(text: &str) -> Vec<&str> {
    text.split_whitespace()
        .map(|word| word.trim_start_matches(['(', '\'', '`', '"']))
        .filter(|word| {
            word.strip_prefix('.')
                .is_some_and(|name| name.starts_with(|c: char| c.is_ascii_lowercase()))
        })
        .collect()
}

#[cfg(test)]
impl Drop for IgnoredEsc {
    fn drop(&mut self) {
        ESC_IGNORED.with(|ignored| ignored.set(false));
    }
}

pub(crate) struct OpenOpts {
    pub(crate) filter: Option<String>,
}

/// What an area claimed a command line for, which only that area reads.
pub(crate) struct PopupFocus(String);

/// The area that claims `line`, a command written with a `.`, and what it
/// is to show once open; `None` leaves the line for the composer.
pub(crate) fn open_for_line(line: &str) -> Option<(PopupId, PopupFocus)> {
    LINE_CLAIMS
        .into_iter()
        .find_map(|(id, claims)| claims(line).map(|found| (id, PopupFocus(found))))
}

/// What a pop-up's keys may depend on beyond its own state.
pub(crate) struct PopupCx {
    pub(crate) width: u16,
    pub(crate) turn_running: bool,
    pub(crate) run_in_flight: bool,
}

pub(crate) struct RunResult {
    pub(crate) output: String,
    pub(crate) error: Option<String>,
    pub(crate) cancelled: bool,
}

/// A key as the open pop-up gets it. `Act` carries a letter as typed, so
/// an upper-case action is told from its lower-case one; `Text` is a key
/// for the filter or form field that has the focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PopupKey {
    Act(char),
    Up,
    Down,
    PageUp,
    PageDown,
    Left,
    Right,
    Enter,
    Space,
    Tab,
    BackTab,
    Filter,
    Esc,
    Text(KeyEvent),
}

pub(crate) enum PopupOutcome {
    None,
    Close,
    /// Open another pop-up: a sub-pop-up over this one, an area in its place.
    Open {
        id: PopupId,
        filter: Option<String>,
    },
    /// Load the detail of the row with this key.
    LoadDetail(String),
    /// Run an action and stay open for its result.
    Run(run::PopupJob),
    /// Close and run this command line, `.` or `/` alike, as a typed
    /// command's turn.
    Leave(String),
    /// Close and put this line in the composer.
    ToComposer(String),
}

#[derive(Debug)]
pub(crate) enum PopupData {
    Mcp(mcp::Data),
    Tools(tools::Data),
    Skills(skills::Data),
    Vault(vault::Data),
    Clients(clients::Data),
    Models(models::Data),
    Roles(roles::Data),
    Rags(rags::Data),
    Sessions(sessions::Data),
    Agents(agents::Data),
    Mesh(mesh::Data),
    SignIn(sign_in::Data),
    McpAdd(mcp_add::Data),
    ClientAdd(client_add::Data),
    AgentVars(agent_vars::Data),
}

#[derive(Debug)]
pub(crate) enum PopupDetail {
    Mcp(mcp::Detail),
    Tools(tools::Detail),
    Skills(skills::Detail),
    Vault(vault::Detail),
    Clients(clients::Detail),
    Models(models::Detail),
    Roles(roles::Detail),
    Rags(rags::Detail),
    Sessions(sessions::Detail),
    Agents(agents::Detail),
    Mesh(mesh::Detail),
    SignIn(sign_in::Detail),
    McpAdd(mcp_add::Detail),
    ClientAdd(client_add::Detail),
    AgentVars(agent_vars::Detail),
}

/// Reads what pop-up `id` lists off the UI thread; `filter` is what its
/// `Popup::load_filter` gave.
pub(crate) async fn load(
    id: PopupId,
    ctx: &RequestContext,
    filter: Option<&str>,
) -> anyhow::Result<PopupData> {
    Ok(match id {
        PopupId::Mcp => PopupData::Mcp(mcp::load(ctx).await?),
        PopupId::Tools => PopupData::Tools(tools::load(ctx).await?),
        PopupId::Skills => PopupData::Skills(skills::load(ctx).await?),
        PopupId::Vault => PopupData::Vault(vault::load(ctx).await?),
        PopupId::Clients => PopupData::Clients(clients::load(ctx).await?),
        PopupId::Models => PopupData::Models(models::load(ctx).await?),
        PopupId::Roles => PopupData::Roles(roles::load(ctx).await?),
        PopupId::Rags => PopupData::Rags(rags::load(ctx).await?),
        PopupId::Sessions => PopupData::Sessions(sessions::load(ctx).await?),
        PopupId::Agents => PopupData::Agents(agents::load(ctx).await?),
        PopupId::Mesh => PopupData::Mesh(mesh::load(ctx).await?),
        PopupId::SignIn => PopupData::SignIn(sign_in::load(ctx).await?),
        PopupId::McpAdd => PopupData::McpAdd(mcp_add::load(ctx).await?),
        PopupId::ClientAdd => PopupData::ClientAdd(client_add::load(ctx).await?),
        PopupId::AgentVars => PopupData::AgentVars(agent_vars::load(ctx, filter).await?),
    })
}

/// Reads the detail of the row with `key` in pop-up `id`.
pub(crate) async fn load_detail(
    id: PopupId,
    ctx: &RequestContext,
    key: &str,
) -> anyhow::Result<PopupDetail> {
    Ok(match id {
        PopupId::Mcp => PopupDetail::Mcp(mcp::load_detail(ctx, key).await?),
        PopupId::Tools => PopupDetail::Tools(tools::load_detail(ctx, key).await?),
        PopupId::Skills => PopupDetail::Skills(skills::load_detail(ctx, key).await?),
        PopupId::Vault => PopupDetail::Vault(vault::load_detail(ctx, key).await?),
        PopupId::Clients => PopupDetail::Clients(clients::load_detail(ctx, key).await?),
        PopupId::Models => PopupDetail::Models(models::load_detail(ctx, key).await?),
        PopupId::Roles => PopupDetail::Roles(roles::load_detail(ctx, key).await?),
        PopupId::Rags => PopupDetail::Rags(rags::load_detail(ctx, key).await?),
        PopupId::Sessions => PopupDetail::Sessions(sessions::load_detail(ctx, key).await?),
        PopupId::Agents => PopupDetail::Agents(agents::load_detail(ctx, key).await?),
        PopupId::Mesh => PopupDetail::Mesh(mesh::load_detail(ctx, key).await?),
        PopupId::SignIn => PopupDetail::SignIn(sign_in::load_detail(ctx, key).await?),
        PopupId::McpAdd => PopupDetail::McpAdd(mcp_add::load_detail(ctx, key).await?),
        PopupId::ClientAdd => PopupDetail::ClientAdd(client_add::load_detail(ctx, key).await?),
        PopupId::AgentVars => PopupDetail::AgentVars(agent_vars::load_detail(ctx, key).await?),
    })
}

/// The open pop-up's state.
pub(crate) enum Popup {
    Mcp(mcp::State),
    Tools(tools::State),
    Skills(skills::State),
    Vault(vault::State),
    Clients(clients::State),
    Models(models::State),
    Roles(roles::State),
    Rags(rags::State),
    Sessions(sessions::State),
    Agents(agents::State),
    Mesh(Box<mesh::State>),
    SignIn(sign_in::State),
    McpAdd(mcp_add::State),
    ClientAdd(client_add::State),
    AgentVars(agent_vars::State),
}

impl Popup {
    pub(crate) fn open(id: PopupId, opts: OpenOpts) -> Self {
        match id {
            PopupId::Mcp => Popup::Mcp(mcp::State::new(opts)),
            PopupId::Tools => Popup::Tools(tools::State::new(opts)),
            PopupId::Skills => Popup::Skills(skills::State::new(opts)),
            PopupId::Vault => Popup::Vault(vault::State::new(opts)),
            PopupId::Clients => Popup::Clients(clients::State::new(opts)),
            PopupId::Models => Popup::Models(models::State::new(opts)),
            PopupId::Roles => Popup::Roles(roles::State::new(opts)),
            PopupId::Rags => Popup::Rags(rags::State::new(opts)),
            PopupId::Sessions => Popup::Sessions(sessions::State::new(opts)),
            PopupId::Agents => Popup::Agents(agents::State::new(opts)),
            PopupId::Mesh => Popup::Mesh(Box::new(mesh::State::new(opts))),
            PopupId::SignIn => Popup::SignIn(sign_in::State::new(opts)),
            PopupId::McpAdd => Popup::McpAdd(mcp_add::State::new(opts)),
            PopupId::ClientAdd => Popup::ClientAdd(client_add::State::new(opts)),
            PopupId::AgentVars => Popup::AgentVars(agent_vars::State::new(opts)),
        }
    }

    pub(crate) fn id(&self) -> PopupId {
        match self {
            Popup::Mcp(_) => PopupId::Mcp,
            Popup::Tools(_) => PopupId::Tools,
            Popup::Skills(_) => PopupId::Skills,
            Popup::Vault(_) => PopupId::Vault,
            Popup::Clients(_) => PopupId::Clients,
            Popup::Models(_) => PopupId::Models,
            Popup::Roles(_) => PopupId::Roles,
            Popup::Rags(_) => PopupId::Rags,
            Popup::Sessions(_) => PopupId::Sessions,
            Popup::Agents(_) => PopupId::Agents,
            Popup::Mesh(_) => PopupId::Mesh,
            Popup::SignIn(_) => PopupId::SignIn,
            Popup::McpAdd(_) => PopupId::McpAdd,
            Popup::ClientAdd(_) => PopupId::ClientAdd,
            Popup::AgentVars(_) => PopupId::AgentVars,
        }
    }

    /// What the load of this pop-up's data reads beyond the context: the
    /// agent and session the variables pop-up opened for, so only that
    /// agent is read.
    pub(crate) fn load_filter(&self) -> Option<String> {
        match self {
            Popup::AgentVars(state) => state.load_filter(),
            _ => None,
        }
    }

    /// Whether a notice from `source` leaves what this pop-up shows stale.
    pub(crate) fn reloads_on(&self, source: NoticeSource) -> bool {
        match self {
            Popup::Mesh(_) => source.is_mesh(),
            _ => false,
        }
    }

    /// Hands the pop-up what `open_for_line` found for it to show.
    pub(crate) fn focus(&mut self, focus: PopupFocus) {
        if let Popup::Mesh(state) = self {
            state.focus(focus);
        }
    }

    /// How often this pop-up wants `on_tick` while it is on top, or `None`
    /// when it never does.
    pub(crate) fn refresh_every(&self, config: &AppConfig) -> Option<Duration> {
        match self {
            Popup::Mesh(_) => match config.tui_mesh_card_refresh_minutes {
                0 => None,
                minutes => Some(Duration::from_secs(u64::from(minutes) * 60)),
            },
            _ => None,
        }
    }

    /// Called each time the interval `refresh_every` gave runs out; the
    /// outcome is applied as a key's would be.
    pub(crate) fn on_tick(&mut self, cx: &PopupCx) -> PopupOutcome {
        match self {
            Popup::Mesh(state) => state.on_tick(cx),
            _ => PopupOutcome::None,
        }
    }

    /// The part of the pop-up that has the focus, which decides what its
    /// keys do.
    pub(crate) fn pane(&self) -> PopupPane {
        match self {
            Popup::Mcp(state) => state.pane(),
            Popup::Tools(state) => state.pane(),
            Popup::Skills(state) => state.pane(),
            Popup::Vault(state) => state.pane(),
            Popup::Clients(state) => state.pane(),
            Popup::Models(state) => state.pane(),
            Popup::Roles(state) => state.pane(),
            Popup::Rags(state) => state.pane(),
            Popup::Sessions(state) => state.pane(),
            Popup::Agents(state) => state.pane(),
            Popup::Mesh(state) => state.pane(),
            Popup::SignIn(state) => state.pane(),
            Popup::McpAdd(state) => state.pane(),
            Popup::ClientAdd(state) => state.pane(),
            Popup::AgentVars(state) => state.pane(),
        }
    }

    /// Hands over loaded data. Data loaded for a pop-up that has since
    /// been replaced by another is dropped.
    pub(crate) fn set_data(&mut self, data: PopupData) {
        match (self, data) {
            (Popup::Mcp(state), PopupData::Mcp(data)) => state.set_data(data),
            (Popup::Tools(state), PopupData::Tools(data)) => state.set_data(data),
            (Popup::Skills(state), PopupData::Skills(data)) => state.set_data(data),
            (Popup::Vault(state), PopupData::Vault(data)) => state.set_data(data),
            (Popup::Clients(state), PopupData::Clients(data)) => state.set_data(data),
            (Popup::Models(state), PopupData::Models(data)) => state.set_data(data),
            (Popup::Roles(state), PopupData::Roles(data)) => state.set_data(data),
            (Popup::Rags(state), PopupData::Rags(data)) => state.set_data(data),
            (Popup::Sessions(state), PopupData::Sessions(data)) => state.set_data(data),
            (Popup::Agents(state), PopupData::Agents(data)) => state.set_data(data),
            (Popup::Mesh(state), PopupData::Mesh(data)) => state.set_data(data),
            (Popup::SignIn(state), PopupData::SignIn(data)) => state.set_data(data),
            (Popup::McpAdd(state), PopupData::McpAdd(data)) => state.set_data(data),
            (Popup::ClientAdd(state), PopupData::ClientAdd(data)) => state.set_data(data),
            (Popup::AgentVars(state), PopupData::AgentVars(data)) => state.set_data(data),
            _ => {}
        }
    }

    /// Hands over a row's loaded detail; one for another pop-up is
    /// dropped, as `set_data` drops its data.
    pub(crate) fn set_detail(&mut self, key: &str, detail: PopupDetail) {
        match (self, detail) {
            (Popup::Mcp(state), PopupDetail::Mcp(detail)) => state.set_detail(key, detail),
            (Popup::Tools(state), PopupDetail::Tools(detail)) => state.set_detail(key, detail),
            (Popup::Skills(state), PopupDetail::Skills(detail)) => state.set_detail(key, detail),
            (Popup::Vault(state), PopupDetail::Vault(detail)) => state.set_detail(key, detail),
            (Popup::Clients(state), PopupDetail::Clients(detail)) => {
                state.set_detail(key, detail);
            }
            (Popup::Models(state), PopupDetail::Models(detail)) => state.set_detail(key, detail),
            (Popup::Roles(state), PopupDetail::Roles(detail)) => state.set_detail(key, detail),
            (Popup::Rags(state), PopupDetail::Rags(detail)) => state.set_detail(key, detail),
            (Popup::Sessions(state), PopupDetail::Sessions(detail)) => {
                state.set_detail(key, detail);
            }
            (Popup::Agents(state), PopupDetail::Agents(detail)) => state.set_detail(key, detail),
            (Popup::Mesh(state), PopupDetail::Mesh(detail)) => state.set_detail(key, detail),
            (Popup::SignIn(state), PopupDetail::SignIn(detail)) => state.set_detail(key, detail),
            (Popup::McpAdd(state), PopupDetail::McpAdd(detail)) => state.set_detail(key, detail),
            (Popup::ClientAdd(state), PopupDetail::ClientAdd(detail)) => {
                state.set_detail(key, detail);
            }
            (Popup::AgentVars(state), PopupDetail::AgentVars(detail)) => {
                state.set_detail(key, detail);
            }
            _ => {}
        }
    }

    pub(crate) fn on_key(&mut self, key: PopupKey, cx: &PopupCx) -> PopupOutcome {
        #[cfg(test)]
        if key == PopupKey::Esc && ESC_IGNORED.with(Cell::get) {
            return PopupOutcome::None;
        }
        match self {
            Popup::Mcp(state) => state.on_key(key, cx),
            Popup::Tools(state) => state.on_key(key, cx),
            Popup::Skills(state) => state.on_key(key, cx),
            Popup::Vault(state) => state.on_key(key, cx),
            Popup::Clients(state) => state.on_key(key, cx),
            Popup::Models(state) => state.on_key(key, cx),
            Popup::Roles(state) => state.on_key(key, cx),
            Popup::Rags(state) => state.on_key(key, cx),
            Popup::Sessions(state) => state.on_key(key, cx),
            Popup::Agents(state) => state.on_key(key, cx),
            Popup::Mesh(state) => state.on_key(key, cx),
            Popup::SignIn(state) => state.on_key(key, cx),
            Popup::McpAdd(state) => state.on_key(key, cx),
            Popup::ClientAdd(state) => state.on_key(key, cx),
            Popup::AgentVars(state) => state.on_key(key, cx),
        }
    }

    /// Tells the pop-up the context its keys depend on changed: it opened,
    /// or a turn or an action started or ended.
    pub(crate) fn on_context(&mut self, cx: &PopupCx) {
        match self {
            Popup::Mcp(state) => state.on_context(cx),
            Popup::Tools(state) => state.on_context(cx),
            Popup::Skills(state) => state.on_context(cx),
            Popup::Vault(state) => state.on_context(cx),
            Popup::Clients(state) => state.on_context(cx),
            Popup::Rags(state) => state.on_context(cx),
            Popup::ClientAdd(state) => state.on_context(cx),
            Popup::Roles(state) => state.on_context(cx),
            Popup::Sessions(state) => state.on_context(cx),
            Popup::Mesh(state) => state.on_context(cx),
            _ => {}
        }
    }

    /// Offers a question its running action asked to the pop-up, which
    /// may ask it inside itself; one it does not take is handed back.
    pub(crate) fn take_question(
        &mut self,
        req: Box<PromptRequest>,
        reply: mpsc::Sender<PromptAnswer>,
    ) -> Result<(), (Box<PromptRequest>, mpsc::Sender<PromptAnswer>)> {
        match self {
            Popup::ClientAdd(state) => state.take_question(req, reply),
            Popup::Rags(state) => state.take_question(req, reply),
            Popup::Mesh(state) => state.take_question(req, reply),
            _ => Err((req, reply)),
        }
    }

    /// Offers the warnings a core job raised to the pop-up that ran it;
    /// the caller puts any handed back in the transcript.
    pub(crate) fn on_warnings(&mut self, warnings: Vec<String>) -> Result<(), Vec<String>> {
        match self {
            Popup::Mesh(state) => state.on_warnings(warnings),
            _ => Err(warnings),
        }
    }

    pub(crate) fn on_result(&mut self, result: RunResult) {
        match self {
            Popup::Mcp(state) => state.on_result(result),
            Popup::Tools(state) => state.on_result(result),
            Popup::Skills(state) => state.on_result(result),
            Popup::Vault(state) => state.on_result(result),
            Popup::Clients(state) => state.on_result(result),
            Popup::Models(state) => state.on_result(result),
            Popup::Roles(state) => state.on_result(result),
            Popup::Rags(state) => state.on_result(result),
            Popup::Sessions(state) => state.on_result(result),
            Popup::Agents(state) => state.on_result(result),
            Popup::Mesh(state) => state.on_result(result),
            Popup::SignIn(state) => state.on_result(result),
            Popup::McpAdd(state) => state.on_result(result),
            Popup::ClientAdd(state) => state.on_result(result),
            Popup::AgentVars(state) => state.on_result(result),
        }
    }

    pub(crate) fn render(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        match self {
            Popup::Mcp(state) => state.render(frame, area, theme),
            Popup::Tools(state) => state.render(frame, area, theme),
            Popup::Skills(state) => state.render(frame, area, theme),
            Popup::Vault(state) => state.render(frame, area, theme),
            Popup::Clients(state) => state.render(frame, area, theme),
            Popup::Models(state) => state.render(frame, area, theme),
            Popup::Roles(state) => state.render(frame, area, theme),
            Popup::Rags(state) => state.render(frame, area, theme),
            Popup::Sessions(state) => state.render(frame, area, theme),
            Popup::Agents(state) => state.render(frame, area, theme),
            Popup::Mesh(state) => state.render(frame, area, theme),
            Popup::SignIn(state) => state.render(frame, area, theme),
            Popup::McpAdd(state) => state.render(frame, area, theme),
            Popup::ClientAdd(state) => state.render(frame, area, theme),
            Popup::AgentVars(state) => state.render(frame, area, theme),
        }
    }

    pub(crate) fn hint(&self, width: u16) -> &'static str {
        match self {
            Popup::Mcp(state) => state.hint(width),
            Popup::Tools(state) => state.hint(width),
            Popup::Skills(state) => state.hint(width),
            Popup::Vault(state) => state.hint(width),
            Popup::Clients(state) => state.hint(width),
            Popup::Models(state) => state.hint(width),
            Popup::Roles(state) => state.hint(width),
            Popup::Rags(state) => state.hint(width),
            Popup::Sessions(state) => state.hint(width),
            Popup::Agents(state) => state.hint(width),
            Popup::Mesh(state) => state.hint(width),
            Popup::SignIn(state) => state.hint(width),
            Popup::McpAdd(state) => state.hint(width),
            Popup::ClientAdd(state) => state.hint(width),
            Popup::AgentVars(state) => state.hint(width),
        }
    }
}

/// A pop-up with nothing to show yet: the rows it covers cleared, and
/// a line saying its data is on the way.
fn draw_loading(frame: &mut Frame, area: Rect, theme: &Theme) {
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(Line::styled(LOADING, theme.faded)).style(theme.surface_raised),
        area,
    );
}

/// A sub-pop-up with nothing to show yet: only a strip in the middle of
/// `area` is cleared for the loading line, so its opener stays in sight.
fn draw_loading_strip(frame: &mut Frame, area: Rect, theme: &Theme) {
    let width = u16::try_from(LOADING.len() + 2)
        .unwrap_or(u16::MAX)
        .min(area.width);
    let strip = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + area.height / 2,
        width,
        height: area.height.min(1),
    };
    frame.render_widget(Clear, strip);
    frame.render_widget(
        Paragraph::new(Line::styled(LOADING, theme.faded).centered()).style(theme.surface_raised),
        strip,
    );
}

#[cfg(test)]
mod tests;
