//! The agents pop-up: each agent with its variables, conversation starters
//! and saved sessions, and Enter to start one, in a new session or a saved
//! one.

use super::kit::actions::{Action, ActionList};
use super::kit::detail::{DetailPane, DetailView, Section};
use super::kit::frame::{Fold, HubFrame, hint_line, hub_frame, hub_panes};
use super::kit::list::{Column, FilterList, FilterListView, ListItem, ListRow};
use super::kit::{Banner, BannerKind};
use super::run::result_banner;
use super::{OpenOpts, PopupCx, PopupId, PopupKey, PopupOutcome, RunResult};
use crate::config::{
    RequestContext, StateFlags, live_prefix, read_session_summary, saved_session_files,
};
use crate::repl::command_allowed;
use crate::tui::help::MARGIN;
use crate::tui::keys::PopupPane;
use crate::tui::notice_center::side_by_side;
use crate::tui::notices::{age, cut};
use crate::tui::theme::Theme;
use crate::tui::thread_tree::window_start;
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Widget};
use std::cell::RefCell;
use std::collections::HashMap;
use std::time::SystemTime;
use unicode_width::UnicodeWidthStr;

const TITLE: &str = "Agents";
const COMMAND: &str = "/agent · Alt+O a"; // debris-exempt: the dot is the separator the frame draws
/// Hint rows, widest first, their entries two spaces apart: with the list
/// shown, and with the detail opened in its place.
const LIST_HINTS: [&str; 2] = [
    "↑↓ move  / filter  Enter open  c to composer  ? keys  Esc close", // debris-exempt: the arrows are the keys
    "↑↓ move  Enter open  ? keys  Esc close", // debris-exempt: the arrows are the keys
];
const OPENED_HINTS: [&str; 2] = [
    "Enter start  c to composer  Esc back  ? keys",
    "Enter start  Esc back",
];
const CHOOSER_HINT: &str = "↑↓ choose  Enter go  Esc back"; // debris-exempt: the arrows are the keys
const LIST_COLUMNS: u16 = 64;
const COLUMNS: [Column; 3] = [
    Column::fixed("Agent", 11),
    Column::flex("Description"),
    Column::fixed("Sessions", 8).right_aligned(),
];
const NO_SESSIONS: &str = "-";
const GRAPH: &str = "graph";
const NEW_SESSION: &str = "New session…"; // debris-exempt: the ellipsis says more is asked next
const RESUME_HEADING: &str = "Resume a saved session";
const SELECTED_MARK: &str = "▸"; // debris-exempt: the glyph is the selection mark
const CHOOSER_WIDTH: u16 = 60;
/// The chooser's borders and a blank inside each of them.
const CHOOSER_CHROME: u16 = 4;
/// The chooser's rows above its sessions: new session, the rule and the
/// heading.
const CHOOSER_HEAD: u16 = 3;
const TARGET_SEPARATOR: char = '\n';

#[derive(Debug, Default)]
pub(crate) struct Data {
    agents: Vec<AgentEntry>,
    running: Option<String>,
    /// Why `.agent` is refused here, if it is.
    start_refusal: Option<Refusal>,
}

#[derive(Debug)]
struct AgentEntry {
    name: String,
    description: String,
    graph: bool,
    path: String,
    /// `None` when the agent's definition file does not read.
    definition: Option<Definition>,
    /// Newest first.
    sessions: Vec<SessionEntry>,
}

impl AgentEntry {
    fn has_variables(&self) -> bool {
        self.definition
            .as_ref()
            .is_some_and(|definition| !definition.variables.is_empty())
    }
}

#[derive(Debug)]
struct Definition {
    variables: Vec<Variable>,
    starters: Vec<String>,
}

#[derive(Debug)]
struct Variable {
    name: String,
    /// A variable without one must be given when the agent starts.
    default: Option<String>,
}

#[derive(Debug, Clone)]
struct SessionEntry {
    name: String,
    /// How long ago it was saved, `None` when that can't be read.
    age: Option<String>,
    /// `None` until the chooser's detail load counts them.
    messages: Option<usize>,
}

impl SessionEntry {
    fn note(&self) -> String {
        let messages = self.messages.map(|count| match count {
            1 => "1 message".to_string(),
            count => format!("{count} messages"),
        });
        let note: Vec<&str> = [self.age.as_deref(), messages.as_deref()]
            .into_iter()
            .flatten()
            .collect();
        note.join(" · ") // debris-exempt: the dot is the note's separator
    }
}

#[derive(Debug)]
struct Refusal {
    /// The reason the action row shows.
    short: &'static str,
    paragraphs: Vec<String>,
}

/// The agent the variables pop-up starts, and the saved session it
/// resumes, if any. It travels as the filter of the pop-up it opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StartTarget {
    pub(crate) agent: String,
    pub(crate) session: Option<String>,
}

impl StartTarget {
    /// The agent and the session joined by a newline, which neither an
    /// agent name nor a session file name holds.
    pub(crate) fn to_filter(&self) -> String {
        match &self.session {
            Some(session) => format!("{}{TARGET_SEPARATOR}{session}", self.agent),
            None => self.agent.clone(),
        }
    }

    pub(crate) fn from_filter(filter: &str) -> Option<Self> {
        let (agent, session) = match filter.split_once(TARGET_SEPARATOR) {
            Some((agent, session)) => (agent, Some(session.to_string())),
            None => (filter, None),
        };
        (!agent.is_empty()).then(|| Self {
            agent: agent.to_string(),
            session,
        })
    }
}

/// The message count of each of an agent's saved sessions, by session name.
#[derive(Debug, Default)]
pub(crate) struct Detail {
    messages: HashMap<String, usize>,
}

pub(crate) async fn load(ctx: &RequestContext) -> anyhow::Result<Data> {
    let now = SystemTime::now();
    let running = ctx.agent_name();
    let start_refusal = start_refusal(
        ctx.state(),
        running.as_deref(),
        ctx.session_name().as_deref(),
    );
    let agents = ctx
        .agent_rows()
        .into_iter()
        .map(|row| AgentEntry {
            name: row.name,
            description: row.description,
            graph: row.graph,
            path: row.path,
            definition: row.definition.map(|definition| Definition {
                variables: definition
                    .variables
                    .into_iter()
                    .map(|(name, default)| Variable { name, default })
                    .collect(),
                starters: definition.starters,
            }),
            sessions: row
                .sessions
                .into_iter()
                .map(|session| SessionEntry {
                    age: session.modified.map(|modified| {
                        let secs = now.duration_since(modified).unwrap_or_default().as_secs();
                        age(i64::try_from(secs).unwrap_or(i64::MAX), 0)
                    }),
                    name: session.name,
                    messages: None,
                })
                .collect(),
        })
        .collect();
    Ok(Data {
        agents,
        running,
        start_refusal,
    })
}

/// Counts the messages of each of agent `key`'s saved sessions, which the
/// list leaves uncounted so it never reads a session file. One that does
/// not read counts none.
pub(crate) async fn load_detail(_ctx: &RequestContext, key: &str) -> anyhow::Result<Detail> {
    let agent = key.to_string();
    let messages = tokio::task::spawn_blocking(move || {
        saved_session_files(&agent)
            .into_iter()
            .map(|file| {
                let count = read_session_summary(&file.path).map_or(0, |summary| summary.messages);
                (file.name, count)
            })
            .collect()
    })
    .await?;
    Ok(Detail { messages })
}

/// Why `.agent` is refused under `flags`, if it is. The yes or no comes
/// from the command table.
fn start_refusal(
    flags: StateFlags,
    running: Option<&str>,
    session: Option<&str>,
) -> Option<Refusal> {
    if command_allowed(".agent", flags) {
        return None;
    }
    let (short, paragraph) = if let Some(agent) = running {
        (
            "in an agent",
            format!("Agent '{agent}' is running. Exit it (.exit agent) to start another."),
        )
    } else if let Some(session) = session {
        (
            "in a session",
            format!("You're in session '{session}'. Agents can't start inside a session."),
        )
    } else if flags.contains(StateFlags::ROLE) {
        (
            "a role is active",
            "Agents can't start while a role is active (.exit role).".to_string(),
        )
    } else {
        (
            "a RAG is in use",
            "Agents can't start while a RAG is in use (.exit rag).".to_string(),
        )
    };
    Some(Refusal {
        short,
        paragraphs: vec![live_prefix().render_hints(&paragraph).into_owned()],
    })
}

/// Starts `agent`, resuming `session` when one is given. An agent with
/// variables opens the variables pop-up to fill them in first. The error
/// is the warning to show when the `.agent` line can't carry the names.
fn start(agent: &str, variables: bool, session: Option<&str>) -> Result<PopupOutcome, String> {
    let line = start_line(agent, session, &[]).ok_or_else(|| unstartable(agent, session))?;
    if variables {
        let target = StartTarget {
            agent: agent.to_string(),
            session: session.map(str::to_string),
        };
        return Ok(PopupOutcome::Open {
            id: PopupId::AgentVars,
            filter: Some(target.to_filter()),
        });
    }
    Ok(PopupOutcome::Leave(line))
}

/// Why `start_line` has no line for `agent` and `session`.
pub(crate) fn unstartable(agent: &str, session: Option<&str>) -> String {
    let text = match session {
        Some(session) if start_line(agent, None, &[]).is_some() => {
            format!("Session '{session}' can't be resumed from here: .agent can't take its name.")
        }
        _ => format!("Agent '{agent}' can't be started from here: .agent can't take its name."),
    };
    live_prefix().render_hints(&text).into_owned()
}

/// The `.agent` line that starts `agent`, resumes `session` and sets
/// `variables`, which the `.agent` arm reads back to the same names and
/// values, or `None` when it can't. The arm splits the agent name off at
/// the first space and reads the rest with `split_args_text`, taking a
/// first word holding `=` for a variable and splitting each variable at
/// its first `=`. So a session with `=` has no line, nor a variable name
/// with one.
pub(crate) fn start_line(
    agent: &str,
    session: Option<&str>,
    variables: &[(&str, &str)],
) -> Option<String> {
    if agent.contains(char::is_whitespace) {
        return None;
    }
    let mut line = format!(".agent {agent}");
    if let Some(session) = session {
        if session.contains('=') {
            return None;
        }
        line.push(' ');
        line.push_str(&line_word(session)?);
    }
    for (name, value) in variables {
        if name.contains('=') {
            return None;
        }
        line.push(' ');
        line.push_str(&line_word(&format!("{name}={value}"))?);
    }
    Some(line)
}

/// `text` as one word `split_args_text` reads back to `text`, or `None`
/// when no word does. It strips only one pair of matching quotes, so text
/// holding both quote kinds has none, and a line break would end the line.
fn line_word(text: &str) -> Option<String> {
    if text.contains(['\n', '\r']) {
        return None;
    }
    let plain = !text.is_empty()
        && text != "--"
        && !text.contains(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '`' | '\\'));
    if plain {
        return Some(text.to_string());
    }
    let quote = ['\'', '"']
        .into_iter()
        .find(|quote| !text.contains(*quote))?;
    Some(format!("{quote}{text}{quote}"))
}

/// Picks between a new session and one of the agent's saved ones.
struct Chooser {
    agent: String,
    variables: bool,
    sessions: Vec<SessionEntry>,
    /// 0 is the new session, then the saved sessions in order.
    selected: usize,
}

impl Chooser {
    fn new_session_note(&self) -> &'static str {
        if self.variables {
            "fill in variables"
        } else {
            "no variables"
        }
    }
}

pub(crate) struct State {
    /// Drawing records the list's page size and selection, and `render`
    /// only gets `&self`.
    list: Box<RefCell<FilterList>>,
    data: Option<Box<Data>>,
    fold: Fold,
    chooser: Option<Chooser>,
    /// The screen width as of the last key, which decides whether a run
    /// result needs the folded detail opened to show.
    width: u16,
    /// The last run result or refused start, until the next key.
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
            chooser: None,
            width: u16::MAX,
            banner: None,
        }
    }

    pub(crate) fn set_data(&mut self, data: Data) {
        let items = data
            .agents
            .iter()
            .map(|agent| ListItem::Row(agent_row(agent)))
            .collect();
        let count = match data.agents.len() {
            1 => "1 agent".to_string(),
            count => format!("{count} agents"),
        };
        let list = self.list.get_mut();
        list.set_items(items);
        list.set_footer(Line::raw(count));
        self.data = Some(Box::new(data));
    }

    /// Fills in the chooser's message counts. A detail for another agent,
    /// or one landing after the chooser closed, is dropped.
    pub(crate) fn set_detail(&mut self, key: &str, detail: Detail) {
        let Some(chooser) = self.chooser.as_mut().filter(|chooser| chooser.agent == key) else {
            return;
        };
        for session in &mut chooser.sessions {
            if let Some(&count) = detail.messages.get(&session.name) {
                session.messages = Some(count);
            }
        }
    }

    /// Enter starts the highlighted agent, through the chooser when it has
    /// saved sessions, whose message counts it then loads, unless `.agent`
    /// is refused here; `c` puts its line in the composer, and `i`, `E` and
    /// `x` act on the running agent. While the filter or the chooser has
    /// the keys they go to it.
    pub(crate) fn on_key(&mut self, key: PopupKey, cx: &PopupCx) -> PopupOutcome {
        self.banner = None;
        self.width = cx.width;
        if self.chooser.is_some() {
            return self.chooser_key(key);
        }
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
        let agent = data.agent(list.selected_key());
        match key {
            PopupKey::Enter if data.start_refusal.is_none() => match agent {
                Some(agent) if !agent.sessions.is_empty() => {
                    self.chooser = Some(Chooser {
                        agent: agent.name.clone(),
                        variables: agent.has_variables(),
                        sessions: agent.sessions.clone(),
                        selected: 0,
                    });
                    PopupOutcome::LoadDetail(agent.name.clone())
                }
                Some(agent) => start(&agent.name, agent.has_variables(), None)
                    .unwrap_or_else(|warning| self.warn(warning)),
                None => PopupOutcome::None,
            },
            PopupKey::Act('c') => agent.map_or(PopupOutcome::None, |agent| {
                start_line(&agent.name, None, &[])
                    .map_or(PopupOutcome::None, PopupOutcome::ToComposer)
            }),
            PopupKey::Act(_) => ActionList::new(actions(agent, data))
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

    /// Only a refused start comes back here, as this pop-up runs nothing
    /// itself.
    pub(crate) fn on_result(&mut self, result: RunResult) {
        self.show_banner(result_banner(&result));
    }

    /// Closes the chooser and warns in the detail pane, starting nothing.
    fn warn(&mut self, warning: String) -> PopupOutcome {
        self.chooser = None;
        self.show_banner(Some(Banner {
            kind: BannerKind::Warn,
            paragraphs: vec![warning],
        }));
        PopupOutcome::None
    }

    /// The banner sits in the detail pane, so a folded screen opens it in
    /// the list's place.
    fn show_banner(&mut self, banner: Option<Banner>) {
        self.banner = banner;
        if self.banner.is_some() && !side_by_side(self.width) {
            self.fold.detail_open = true;
        }
    }

    pub(crate) fn pane(&self) -> PopupPane {
        if self.chooser.is_some() {
            PopupPane::Dialog
        } else if self.list.borrow().filtering() {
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
        let mut list = self.list.borrow_mut();
        if let Some(chooser) = &self.chooser {
            let whole_list = Rect {
                width: body.width.saturating_sub(1),
                ..body
            };
            FilterListView {
                list: &mut list,
                theme,
            }
            .render(whole_list, buf);
            ChooserView { chooser, theme }.render(area, buf);
            return;
        }
        let panes = hub_panes(
            body,
            area.width,
            LIST_COLUMNS,
            self.fold.detail_open,
            buf,
            theme,
        );
        if let Some(pane) = panes.list {
            FilterListView {
                list: &mut list,
                theme,
            }
            .render(pane, buf);
        }
        if let Some(pane) = panes.detail {
            let agent = data.agent(list.selected_key());
            DetailView {
                pane: &mut self.detail(agent, data),
                actions: Some(&ActionList::new(actions(agent, data))),
                theme,
            }
            .render(pane, buf);
        }
    }

    pub(crate) fn hint(&self, width: u16) -> &'static str {
        if self.chooser.is_some() {
            return CHOOSER_HINT;
        }
        let hints = self.hints(width);
        hints
            .iter()
            .find(|hint| hint.width() <= usize::from(width))
            .unwrap_or(&hints[hints.len() - 1])
    }

    fn hints(&self, width: u16) -> &'static [&'static str; 2] {
        if !side_by_side(width) && self.fold.detail_open && self.chooser.is_none() {
            &OPENED_HINTS
        } else {
            &LIST_HINTS
        }
    }

    /// Up and Down move between the new session and the saved ones, Enter
    /// starts the one chosen and Esc goes back to the list.
    fn chooser_key(&mut self, key: PopupKey) -> PopupOutcome {
        let Some(chooser) = &mut self.chooser else {
            return PopupOutcome::None;
        };
        match key {
            PopupKey::Up => chooser.selected = chooser.selected.saturating_sub(1),
            PopupKey::Down => {
                chooser.selected = (chooser.selected + 1).min(chooser.sessions.len());
            }
            PopupKey::Enter => {
                let session = chooser
                    .selected
                    .checked_sub(1)
                    .map(|index| chooser.sessions[index].name.as_str());
                return start(&chooser.agent, chooser.variables, session)
                    .unwrap_or_else(|warning| self.warn(warning));
            }
            PopupKey::Esc => self.chooser = None,
            _ => {}
        }
        PopupOutcome::None
    }

    /// The highlighted agent's definition file, variables and starters,
    /// under the last result or, failing that, why `.agent` is refused
    /// here.
    fn detail(&self, agent: Option<&AgentEntry>, data: &Data) -> DetailPane {
        let refusal = data.start_refusal.as_ref().map(|refusal| Banner {
            kind: BannerKind::Warn,
            paragraphs: refusal.paragraphs.clone(),
        });
        let banner = self.banner.clone().or(refusal);
        let Some(agent) = agent else {
            let title = if data.agents.is_empty() {
                "No agents"
            } else {
                "No matches"
            };
            let mut pane = DetailPane::new(title);
            pane.set_banner(banner);
            return pane;
        };
        let mut pane = DetailPane::new(agent.name.clone()).subtitle(agent.path.clone());
        match &agent.definition {
            Some(definition) => {
                if !definition.variables.is_empty() {
                    let section = definition.variables.iter().fold(
                        Section::new("Variables"),
                        |section, variable| {
                            section.text(match &variable.default {
                                Some(default) => format!("{}  default {default}", variable.name),
                                None => format!("{} *  required", variable.name),
                            })
                        },
                    );
                    pane = pane.section(section);
                }
                if !definition.starters.is_empty() {
                    let section = definition.starters.iter().enumerate().fold(
                        Section::new("Starters"),
                        |section, (index, starter)| {
                            section.text(format!("{}. {}", index + 1, one_line(starter)))
                        },
                    );
                    pane = pane.section(section);
                }
            }
            None => {
                pane = pane.section(Section::new("Definition").text("Its file can't be read."));
            }
        }
        pane.set_banner(banner);
        pane
    }
}

impl Data {
    fn agent(&self, name: Option<&str>) -> Option<&AgentEntry> {
        let name = name?;
        self.agents.iter().find(|agent| agent.name == name)
    }
}

/// Starting the highlighted agent, then the actions on the running agent,
/// which only that agent's row offers.
fn actions(agent: Option<&AgentEntry>, data: &Data) -> Vec<Action> {
    let Some(agent) = agent else {
        return Vec::new();
    };
    let start = if let Some(refusal) = &data.start_refusal {
        Action {
            disabled: Some(refusal.short.to_string()),
            ..Action::new("Enter", "start")
        }
    } else if !agent.sessions.is_empty() {
        Action::new("Enter", "start: new session or resume one")
    } else if agent.has_variables() {
        Action::new("Enter", "start: fill in variables")
    } else {
        Action {
            command: start_line(&agent.name, None, &[]),
            ..Action::new("Enter", "start")
        }
    };
    let not_running = (data.running.as_deref() != Some(agent.name.as_str()))
        .then(|| format!("only while '{}' is running", agent.name));
    let mut actions = vec![start];
    actions.extend(
        [
            ("i", "info", ".info agent"),
            ("E", "edit config", ".edit agent-config"),
            ("x", "exit", ".exit agent"),
        ]
        .map(|(key, label, command)| Action {
            command: Some(command.to_string()),
            disabled: not_running.clone(),
            ..Action::new(key, label)
        }),
    );
    actions
}

fn agent_row(agent: &AgentEntry) -> ListRow {
    let description = one_line(&agent.description);
    let description = match (agent.graph, description.is_empty()) {
        (true, true) => GRAPH.to_string(),
        (true, false) => format!("{GRAPH} · {description}"), // debris-exempt: the dot is the row's separator
        (false, _) => description,
    };
    let sessions = match agent.sessions.len() {
        0 => NO_SESSIONS.to_string(),
        count => count.to_string(),
    };
    let cells = [agent.name.clone(), description, sessions];
    ListRow {
        key: agent.name.clone(),
        cells: cells.into_iter().map(Span::raw).collect(),
        faded: false,
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The chooser centred in `upper`, the screen above the status line, on a
/// band of the chrome surface a column wider on each side, laid out the
/// way the kit's dialog is.
struct ChooserView<'a> {
    chooser: &'a Chooser,
    theme: &'a Theme,
}

impl Widget for ChooserView<'_> {
    fn render(self, upper: Rect, buf: &mut Buffer) {
        let room = upper.inner(MARGIN).intersection(*buf.area());
        let width = CHOOSER_WIDTH.min(room.width.saturating_sub(2));
        if width <= CHOOSER_CHROME || room.height <= CHOOSER_CHROME + CHOOSER_HEAD {
            return;
        }
        let chooser = self.chooser;
        let theme = self.theme;
        let text_width = width - CHOOSER_CHROME;
        let shown = if chooser.sessions.is_empty() {
            0
        } else {
            let room_left = usize::from(room.height - CHOOSER_CHROME - CHOOSER_HEAD);
            chooser.sessions.len().min(room_left)
        };
        let rows = if shown == 0 {
            1
        } else {
            CHOOSER_HEAD + u16::try_from(shown).unwrap_or(u16::MAX)
        };
        let height = rows + CHOOSER_CHROME;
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
        let hints: Vec<&'static str> = CHOOSER_HINT.split("  ").collect();
        let block = Block::bordered()
            .title(Span::styled(
                format!(" Start {} ", chooser.agent),
                theme.heading,
            ))
            .title_bottom(hint_line(&[hints.as_slice()], width, theme));
        buf.set_style(area, theme.surface_raised);
        block.render(area, buf);
        let x = area.x + 2;
        let line = |y| Rect::new(x, y, text_width, 1);
        let y = area.y + 2;
        draw_choice(
            buf,
            line(y),
            NEW_SESSION,
            chooser.new_session_note(),
            chooser.selected == 0,
            theme,
        );
        if shown == 0 {
            return;
        }
        let rule_width = usize::from(text_width);
        buf.set_stringn(x, y + 1, "─".repeat(rule_width), rule_width, theme.faded); // debris-exempt: the rule is drawn
        buf.set_stringn(x, y + 2, RESUME_HEADING, rule_width, theme.heading);
        let first = window_start(chooser.selected.saturating_sub(1), shown);
        for (row, (index, session)) in
            (y + CHOOSER_HEAD..).zip(chooser.sessions.iter().enumerate().skip(first).take(shown))
        {
            draw_choice(
                buf,
                line(row),
                &session.name,
                &session.note(),
                chooser.selected == index + 1,
                theme,
            );
        }
    }
}

/// A choice's label after the selection mark, and its note right-aligned
/// a column in from the end.
fn draw_choice(
    buf: &mut Buffer,
    area: Rect,
    label: &str,
    note: &str,
    selected: bool,
    theme: &Theme,
) {
    let mut style = Style::new();
    if selected {
        buf.set_style(area, theme.selection);
        buf.set_stringn(area.x, area.y, SELECTED_MARK, 1, theme.option_highlight);
        style = style.add_modifier(Modifier::BOLD);
    }
    let note_width = u16::try_from(note.width()).unwrap_or(u16::MAX);
    let note_x = area
        .right()
        .saturating_sub(note_width.saturating_add(1))
        .max(area.x + 2);
    let label_room = usize::from(note_x.saturating_sub(area.x + 3));
    buf.set_stringn(
        area.x + 2,
        area.y,
        cut(label, label_room),
        label_room,
        style,
    );
    let note_room = usize::from(area.right().saturating_sub(note_x));
    buf.set_stringn(note_x, area.y, note, note_room, theme.faded);
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::config::{
        AppConfig, AppState, CommandPrefix, LivePrefix, WorkingMode, live_prefix_override, paths,
    };
    use crate::prompt::PromptMemory;
    use crate::repl::{parse_command, split_args_text};
    use crate::testing::TestConfigDirGuard;
    use crate::tui::events::{Clock, ManualClock};
    use crate::tui::popups::Popup;
    use crate::tui::{App, Command, FooterInfo};
    use crate::utils::home_relative;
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
    /// The oddest name `validate_agent_name` lets an agent have that the
    /// `.agent` arm can read back: it forbids only `/`, `\`, `.` and `..`,
    /// and the arm ends the name at the first space.
    const ODD_AGENT: &str = "it's-\"my\"-agent";
    const ODD_SESSION: &str = "q4 \"draft\"";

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

    fn session(name: &str, age: &str, messages: usize) -> SessionEntry {
        SessionEntry {
            name: name.to_string(),
            age: Some(age.to_string()),
            messages: Some(messages),
        }
    }

    fn agent(name: &str, description: &str, sessions: Vec<SessionEntry>) -> AgentEntry {
        AgentEntry {
            name: name.to_string(),
            description: description.to_string(),
            graph: false,
            path: format!("~/.config/coyote/agents/{name}/config.yaml"),
            definition: Some(Definition {
                variables: Vec::new(),
                starters: Vec::new(),
            }),
            sessions,
        }
    }

    fn writer() -> AgentEntry {
        let variable = |name: &str, default: Option<&str>| Variable {
            name: name.to_string(),
            default: default.map(str::to_string),
        };
        AgentEntry {
            definition: Some(Definition {
                variables: vec![
                    variable("audience", None),
                    variable("tone", Some("friendly")),
                    variable("max_words", Some("800")),
                    variable("output_dir", Some("~/drafts")),
                ],
                starters: vec![
                    "Draft a post from my notes".to_string(),
                    "Tighten this paragraph".to_string(),
                ],
            }),
            ..agent(
                "writer",
                "Drafts posts and docs in your voice",
                vec![
                    session("launch-blog", "3d", 24),
                    session("q4-newsletter", "14d", 9),
                ],
            )
        }
    }

    /// The fixture's agents, with `.agent` allowed as `flags` have it and
    /// `running` the agent in use.
    fn data_in(flags: StateFlags, running: Option<&str>, in_session: Option<&str>) -> Data {
        let sessions = |count: usize| {
            (0..count)
                .map(|i| session(&format!("s{i}"), "1h", 2))
                .collect()
        };
        Data {
            agents: vec![
                agent("coder", "Implements a change end to end", sessions(4)),
                agent(
                    "researcher",
                    "Looks things up and cites sources",
                    sessions(1),
                ),
                writer(),
                AgentEntry {
                    graph: true,
                    path: "~/.config/coyote/agents/triage/graph.yaml".to_string(),
                    ..agent("triage", "sorts incoming issues", Vec::new())
                },
            ],
            running: running.map(str::to_string),
            start_refusal: start_refusal(flags, running, in_session),
        }
    }

    fn data() -> Data {
        data_in(StateFlags::empty(), None, None)
    }

    fn loaded(data: Data) -> State {
        let mut state = State::new(OpenOpts { filter: None });
        state.set_data(data);
        state
    }

    /// `state` with the row of agent `name` highlighted.
    fn highlight(state: &mut State, name: &str) {
        for _ in 0..8 {
            if state.list.get_mut().selected_key() == Some(name) {
                return;
            }
            state.on_key(PopupKey::Down, &WIDE);
        }
        panic!("no row for '{name}'");
    }

    fn open(app: &mut App, data: Data) {
        app.open_popup(PopupId::Agents, None);
        state(app).set_data(data);
    }

    fn state(app: &mut App) -> &mut State {
        match app.open_popup_mut(PopupId::Agents) {
            Some(Popup::Agents(state)) => state,
            _ => panic!("the agents pop-up is not open"),
        }
    }

    fn press(app: &mut App, code: KeyCode) -> Option<Command> {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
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

    /// Snapshots the screen at one size, checking a border and the status
    /// row show the pop-up's hint for that width whole.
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

    fn decoded(outcome: PopupOutcome) -> StartTarget {
        match outcome {
            PopupOutcome::Open {
                id: PopupId::AgentVars,
                filter: Some(filter),
            } => StartTarget::from_filter(&filter).expect("a start target"),
            _ => panic!("the variables pop-up did not open"),
        }
    }

    fn left(outcome: PopupOutcome) -> String {
        match outcome {
            PopupOutcome::Leave(line) => line,
            _ => panic!("the pop-up did not leave"),
        }
    }

    /// The agent name, session and variable words the `.agent` arm reads
    /// from `line`, split as `split_first_arg` and the arm do.
    pub(in crate::tui::popups) fn read_back(
        line: &str,
        is_win: bool,
    ) -> (String, Option<String>, Vec<String>) {
        let (command, args) = parse_command(line, CommandPrefix::Dot).expect("a command");
        assert_eq!(command, ".agent");
        let args = args.expect("an agent name");
        let (agent, rest) = args.split_once(' ').unwrap_or((args, ""));
        let (words, _) = split_args_text(rest.trim(), is_win);
        match words.split_first() {
            Some((first, variables)) if !first.contains('=') => {
                (agent.to_string(), Some(first.clone()), variables.to_vec())
            }
            _ => (agent.to_string(), None, words),
        }
    }

    fn draw(state: &State, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| state.render(frame, frame.area(), &Theme::fallback(true)))
            .unwrap();
        terminal.backend().to_string()
    }

    #[test]
    fn a_bare_agent_command_opens_the_popup() {
        let mut app = app();
        app.set_composer_text(".agent");
        assert!(press(&mut app, KeyCode::Enter).is_none());
        assert_eq!(app.top_popup(), Some(PopupId::Agents));
        assert_eq!(app.composer_text(), "");
    }

    /// The list beside the highlighted agent's variables, starters and
    /// actions; under 100 columns the detail folds away.
    #[test]
    fn agents_snapshots() {
        for (width, height) in SIZES {
            let mut app = app();
            open(&mut app, data());
            highlight(state(&mut app), "writer");
            let rows = assert_screen(&mut app, "agents", width, height);
            let shown = rows.join(" ");
            assert!(shown.contains("4 agents"), "{shown}");
            assert!(shown.contains("graph · sorts incoming issues"), "{shown}");
        }
    }

    /// Enter on an agent with saved sessions opens the chooser over the
    /// list; a narrow screen opens the detail first.
    #[test]
    fn agents_chooser_snapshots() {
        for (width, height) in SIZES {
            let mut app = app();
            open(&mut app, data());
            highlight(state(&mut app), "writer");
            screen(&mut app, width, height);
            if !side_by_side(width) {
                assert!(press(&mut app, KeyCode::Enter).is_none());
                assert_eq!(state(&mut app).pane(), PopupPane::Detail);
            }
            assert!(press(&mut app, KeyCode::Enter).is_none());
            assert_eq!(state(&mut app).pane(), PopupPane::Dialog);
            let rows = assert_screen(&mut app, "agents_chooser", width, height);
            let shown = rows.join(" ");
            assert!(shown.contains("3d · 24 messages"), "{shown}");
            assert!(shown.contains("fill in variables"), "{shown}");
        }
    }

    #[test]
    fn a_start_target_survives_the_filter() {
        for session in [None, Some(ODD_SESSION.to_string())] {
            let target = StartTarget {
                agent: ODD_AGENT.to_string(),
                session,
            };
            assert_eq!(StartTarget::from_filter(&target.to_filter()), Some(target));
        }
        assert_eq!(StartTarget::from_filter(""), None);
    }

    #[test]
    fn the_footer_counts_one_agent_in_the_singular() {
        let mut app = app();
        open(
            &mut app,
            Data {
                agents: vec![writer()],
                ..Data::default()
            },
        );
        let rows = screen(&mut app, 120, 36);
        assert!(rows.iter().any(|row| row.contains("1 agent ")));
    }

    /// An agent with variables goes to the variables pop-up, for a new
    /// session or a saved one; Esc leaves the chooser for the list.
    #[test]
    fn starting_an_agent_with_variables_opens_the_variables_popup() {
        let mut state = loaded(data());
        highlight(&mut state, "writer");
        assert!(matches!(
            state.on_key(PopupKey::Enter, &WIDE),
            PopupOutcome::LoadDetail(agent) if agent == "writer"
        ));
        assert_eq!(state.hint(120), CHOOSER_HINT);
        assert_eq!(
            decoded(state.on_key(PopupKey::Enter, &WIDE)),
            StartTarget {
                agent: "writer".to_string(),
                session: None,
            }
        );
        state.on_key(PopupKey::Down, &WIDE);
        state.on_key(PopupKey::Down, &WIDE);
        state.on_key(PopupKey::Down, &WIDE);
        assert_eq!(
            decoded(state.on_key(PopupKey::Enter, &WIDE)),
            StartTarget {
                agent: "writer".to_string(),
                session: Some("q4-newsletter".to_string()),
            }
        );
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

    /// The variables pop-up gets the names as they are, a space and quotes
    /// included.
    #[test]
    fn an_odd_name_reaches_the_variables_popup_whole() {
        let mut odd = writer();
        odd.name = ODD_AGENT.to_string();
        odd.sessions = vec![session(ODD_SESSION, "2d", 1)];
        let mut state = loaded(Data {
            agents: vec![odd],
            ..Data::default()
        });
        state.on_key(PopupKey::Enter, &WIDE);
        state.on_key(PopupKey::Down, &WIDE);
        assert_eq!(
            decoded(state.on_key(PopupKey::Enter, &WIDE)),
            StartTarget {
                agent: ODD_AGENT.to_string(),
                session: Some(ODD_SESSION.to_string()),
            }
        );
    }

    /// An agent without variables starts with a `.agent` line the arm reads
    /// back to the same agent and session and no variables; with no saved
    /// sessions Enter starts it with no chooser.
    #[test]
    fn an_agent_without_variables_leaves_with_its_line() {
        let sessions = [ODD_SESSION, "it's notes", "notes ROLE", "a\\b`c", "--"];
        let mut state = loaded(Data {
            agents: vec![
                agent(ODD_AGENT, "", Vec::new()),
                agent(
                    "coder",
                    "",
                    sessions.iter().map(|name| session(name, "2d", 1)).collect(),
                ),
            ],
            ..Data::default()
        });
        highlight(&mut state, ODD_AGENT);
        let line = left(state.on_key(PopupKey::Enter, &WIDE));
        for is_win in [false, true] {
            assert_eq!(
                read_back(&line, is_win),
                (ODD_AGENT.to_string(), None, Vec::new())
            );
        }
        highlight(&mut state, "coder");
        assert!(matches!(
            state.on_key(PopupKey::Enter, &WIDE),
            PopupOutcome::LoadDetail(agent) if agent == "coder"
        ));
        assert_eq!(state.pane(), PopupPane::Dialog);
        assert_eq!(left(state.on_key(PopupKey::Enter, &WIDE)), ".agent coder");
        for name in sessions {
            state.on_key(PopupKey::Down, &WIDE);
            let line = left(state.on_key(PopupKey::Enter, &WIDE));
            for is_win in [false, true] {
                assert_eq!(
                    read_back(&line, is_win),
                    ("coder".to_string(), Some(name.to_string()), Vec::new()),
                    "{line}"
                );
            }
        }
    }

    /// A name the `.agent` line can't carry starts nothing: the chooser
    /// closes and the detail warns, opened on a folded screen.
    #[test]
    fn a_name_the_agent_line_cannot_carry_warns_instead() {
        for (agent_name, session_name, warning) in [
            ("coder", "notes ROLE=evil", "Session 'notes ROLE=evil'"),
            ("coder", "it's \"both\"", "Session 'it's \"both\"'"),
            ("my agent", "notes", "Agent 'my agent' can't be started"),
        ] {
            let mut state = loaded(Data {
                agents: vec![agent(agent_name, "", vec![session(session_name, "2d", 1)])],
                ..Data::default()
            });
            state.on_key(PopupKey::Enter, &NARROW);
            state.on_key(PopupKey::Enter, &NARROW);
            state.on_key(PopupKey::Down, &NARROW);
            assert!(matches!(
                state.on_key(PopupKey::Enter, &NARROW),
                PopupOutcome::None
            ));
            assert_eq!(state.pane(), PopupPane::Detail);
            let shown = draw(&state, 80, 24);
            assert!(shown.contains(warning), "{shown}");
        }
        assert_eq!(start_line("my agent", None, &[]), None);
    }

    /// Variables go on the line as `name=value` words the arm reads back
    /// whole, whatever spaces, quotes or `=` a value holds.
    #[test]
    fn variables_go_on_the_line_as_words_the_arm_reads_back() {
        let variables = [
            ("audience", "developers new to the product"),
            ("tone", "it's friendly"),
            ("greeting", "say \"hi\""),
            ("query", "a=b c"),
            ("path", "C:\\drafts\\launch"),
            ("empty", ""),
            ("dashes", "--"),
        ];
        for session in [None, Some("launch blog")] {
            let line = start_line("writer", session, &variables).expect("a line");
            let words: Vec<String> = variables
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect();
            assert_eq!(
                read_back(&line, false),
                ("writer".to_string(), session.map(str::to_string), words),
                "{line}"
            );
        }
        assert_eq!(
            start_line("writer", None, &[("tone", "it's \"both\"")]),
            None
        );
        assert_eq!(start_line("writer", None, &[("tone", "two\nlines")]), None);
        assert_eq!(start_line("writer", None, &[("a=b", "c")]), None);
    }

    /// A run's error shows in the detail's banner; under 100 columns the
    /// detail opens to show it.
    #[test]
    fn a_result_shows_in_the_banner() {
        let mut state = loaded(data());
        state.on_key(PopupKey::Down, &NARROW);
        assert_eq!(state.pane(), PopupPane::List);
        state.on_result(RunResult {
            output: String::new(),
            error: Some("Agent 'coder' failed to start.".to_string()),
            cancelled: false,
        });
        assert!(state.fold.detail_open);
        let shown = draw(&state, 80, 24);
        assert!(shown.contains("Agent 'coder' failed to start."), "{shown}");
    }

    #[test]
    fn c_puts_the_agent_line_in_the_composer() {
        let mut state = loaded(Data {
            start_refusal: start_refusal(StateFlags::SESSION, None, Some("parser-fix")),
            agents: vec![agent(ODD_AGENT, "", Vec::new())],
            ..Data::default()
        });
        assert!(matches!(
            state.on_key(PopupKey::Act('c'), &WIDE),
            PopupOutcome::ToComposer(line) if line == ".agent it's-\"my\"-agent"
        ));
    }

    #[test]
    fn c_sends_nothing_for_an_agent_name_with_whitespace() {
        let mut state = loaded(Data {
            agents: vec![agent("my agent", "", Vec::new())],
            ..Data::default()
        });
        highlight(&mut state, "my agent");
        assert!(matches!(
            state.on_key(PopupKey::Act('c'), &WIDE),
            PopupOutcome::None
        ));
    }

    /// `i`, `E` and `x` act on the running agent, and only on its row.
    #[test]
    fn info_edit_and_exit_leave_only_for_the_running_agent() {
        let mut state = loaded(data_in(StateFlags::AGENT, Some("writer"), None));
        highlight(&mut state, "writer");
        for (key, line) in [
            ('i', ".info agent"),
            ('E', ".edit agent-config"),
            ('x', ".exit agent"),
        ] {
            assert!(
                matches!(
                    state.on_key(PopupKey::Act(key), &WIDE),
                    PopupOutcome::Leave(left) if left == line
                ),
                "{key}"
            );
        }
        highlight(&mut state, "triage");
        for key in ['i', 'E', 'x'] {
            assert!(
                matches!(state.on_key(PopupKey::Act(key), &WIDE), PopupOutcome::None),
                "{key}"
            );
        }
        let data = state.data.as_ref().unwrap();
        let disabled: Vec<Option<String>> = actions(data.agent(Some("triage")), data)
            .into_iter()
            .skip(1)
            .map(|action| action.disabled)
            .collect();
        let reason = Some("only while 'triage' is running".to_string());
        assert_eq!(disabled, [reason.clone(), reason.clone(), reason]);
    }

    /// Inside a session or an agent Enter starts nothing and the action
    /// says why.
    #[test]
    fn enter_does_nothing_where_agent_is_refused() {
        for (flags, running, session, short) in [
            (
                StateFlags::SESSION,
                None,
                Some("parser-fix"),
                "in a session",
            ),
            (StateFlags::AGENT, Some("coder"), None, "in an agent"),
            (StateFlags::ROLE, None, None, "a role is active"),
        ] {
            let mut state = loaded(data_in(flags, running, session));
            highlight(&mut state, "triage");
            assert!(matches!(
                state.on_key(PopupKey::Enter, &WIDE),
                PopupOutcome::None
            ));
            assert_eq!(state.pane(), PopupPane::List);
            let data = state.data.as_ref().unwrap();
            let start = actions(data.agent(Some("triage")), data).remove(0);
            assert_eq!(start.label, "start");
            assert_eq!(start.disabled.as_deref(), Some(short));
        }
    }

    #[test]
    #[serial]
    fn the_popup_shows_every_command_in_the_prefix_in_use() {
        let live = LivePrefix::default();
        live.store(CommandPrefix::Slash);
        let _prefix = live_prefix_override::install(live);
        let mut state = loaded(data_in(StateFlags::AGENT, Some("coder"), None));
        highlight(&mut state, "coder");
        let shown = draw(&state, 120, 36);
        for text in [
            "info (/info agent)",
            "edit config (/edit agent-config)",
            "exit (/exit agent)",
        ] {
            assert!(shown.contains(text), "{text}:\n{shown}");
        }
        assert_eq!(
            super::super::dot_commands(&shown),
            Vec::<&str>::new(),
            "{shown}"
        );

        let refusal = |flags, running| {
            start_refusal(flags, running, None)
                .expect("the start is refused")
                .paragraphs
                .join(" ")
        };
        assert!(refusal(StateFlags::AGENT, Some("coder")).contains("(/exit agent)"));
        assert!(refusal(StateFlags::ROLE, None).contains("(/exit role)"));
        assert!(refusal(StateFlags::RAG, None).contains("(/exit rag)"));
        assert!(unstartable("bad name", None).contains(" /agent can't take its name."));
    }

    /// On a narrow screen Enter opens the detail, the next Enter starts
    /// the agent and Esc goes back to the list.
    #[test]
    fn a_folded_enter_opens_the_detail_then_starts_the_agent() {
        let mut state = loaded(data());
        highlight(&mut state, "triage");
        assert!(matches!(
            state.on_key(PopupKey::Enter, &NARROW),
            PopupOutcome::None
        ));
        assert_eq!(state.pane(), PopupPane::Detail);
        assert_eq!(state.hint(80), OPENED_HINTS[0]);
        assert!(matches!(
            state.on_key(PopupKey::Enter, &NARROW),
            PopupOutcome::Leave(line) if line == ".agent triage"
        ));
        assert!(matches!(
            state.on_key(PopupKey::Esc, &NARROW),
            PopupOutcome::None
        ));
        assert_eq!(state.pane(), PopupPane::List);
    }

    #[test]
    fn the_hint_narrows_with_the_screen() {
        let state = loaded(data());
        assert_eq!(state.hint(120), LIST_HINTS[0]);
        assert_eq!(state.hint(80), LIST_HINTS[0]);
        assert_eq!(state.hint(40), LIST_HINTS[1]);
    }

    /// Writes `contents` to `path`, last modified `secs` ago.
    fn saved_ago(path: &std::path::Path, contents: &[u8], secs: u64) {
        fs::write(path, contents).unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - std::time::Duration::from_secs(secs))
            .unwrap();
    }

    /// A named pipe at `path`. Opening it blocks until a writer opens it,
    /// which none does, so a load that paints beside one never opened it.
    #[cfg(unix)]
    pub(crate) fn mkfifo(path: &std::path::Path) {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo {}", path.display());
    }

    /// Runs `load` on a thread and runtime of its own and waits ten seconds
    /// for it, so a load stuck opening a named pipe fails the test rather
    /// than hanging it. The stuck thread is left behind.
    pub(crate) async fn load_within_timeout<T, F>(
        load: impl FnOnce(RequestContext) -> F + Send + 'static,
    ) -> T
    where
        T: Send + 'static,
        F: Future<Output = anyhow::Result<T>>,
    {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Repl);
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let _ = sender.send(runtime.block_on(load(ctx)));
        });
        tokio::time::timeout(std::time::Duration::from_secs(10), receiver)
            .await
            .expect("the load did not finish within 10 s")
            .expect("the load panicked")
            .unwrap()
    }

    /// Agent `writer` with four saved sessions, one of them not YAML and
    /// one not text, and agent `triage`, defined by a graph.yaml, with none.
    fn agents_on_disk() {
        let dir = paths::agents_data_dir();
        fs::create_dir_all(dir.join("writer")).unwrap();
        fs::write(
            paths::agent_config_file("writer"),
            "name: writer\ndescription: Drafts posts\ninstructions: hi\n\
             variables:\n  - name: audience\n    description: who reads it\n\
             \x20 - name: tone\n    description: how it sounds\n    default: friendly\n\
             conversation_starters:\n  - Draft a post\n",
        )
        .unwrap();
        let sessions = paths::agent_sessions_dir("writer");
        fs::create_dir_all(&sessions).unwrap();
        saved_ago(
            &sessions.join("old.yaml"),
            b"model: dryrun:dry-model\nmessages:\n  - role: user\n    content: a\n",
            3 * 86_400,
        );
        saved_ago(
            &sessions.join("new.yaml"),
            b"model: dryrun:dry-model\nmessages:\n  - role: user\n    content: a\n\
             \x20 - role: assistant\n    content: b\n",
            0,
        );
        saved_ago(
            &sessions.join("broken.yaml"),
            b"messages: [unclosed\n",
            3_600,
        );
        saved_ago(
            &sessions.join("garbled.yaml"),
            &[0xff, 0xfe, 0x00],
            2 * 86_400,
        );
        fs::create_dir_all(dir.join("triage")).unwrap();
        fs::write(
            paths::agent_graph_file("triage"),
            "description: Sorts issues\nconversation_starters:\n  - Sort these\n",
        )
        .unwrap();
    }

    fn notes(sessions: &[SessionEntry]) -> Vec<(&str, String)> {
        sessions
            .iter()
            .map(|session| (session.name.as_str(), session.note()))
            .collect()
    }

    fn chooser_notes(state: &State) -> Vec<(&str, String)> {
        notes(
            &state
                .chooser
                .as_ref()
                .expect("the chooser is open")
                .sessions,
        )
    }

    /// `load` reads each agent's config.yaml or graph.yaml and lists its
    /// saved sessions newest first, by name and age alone: a session file
    /// that does not read or parse is listed all the same, as none is read.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn load_reads_each_agent_and_its_saved_sessions() {
        let guard = TestConfigDirGuard::new("agents-popup-load");
        assert!(paths::agents_data_dir().starts_with(&guard.path));
        agents_on_disk();
        let ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Repl);

        let data = load(&ctx).await.unwrap();

        let names: Vec<&str> = data
            .agents
            .iter()
            .map(|agent| agent.name.as_str())
            .collect();
        assert_eq!(names, ["triage", "writer"]);
        let writer = data.agent(Some("writer")).unwrap();
        assert!(!writer.graph);
        assert_eq!(writer.description, "Drafts posts");
        assert_eq!(
            writer.path,
            home_relative(&paths::agent_config_file("writer"))
        );
        let definition = writer.definition.as_ref().unwrap();
        let variables: Vec<(&str, Option<&str>)> = definition
            .variables
            .iter()
            .map(|variable| (variable.name.as_str(), variable.default.as_deref()))
            .collect();
        assert_eq!(variables, [("audience", None), ("tone", Some("friendly"))]);
        assert_eq!(definition.starters, ["Draft a post"]);
        assert_eq!(
            notes(&writer.sessions),
            [
                ("new", "now".to_string()),
                ("broken", "1h".to_string()),
                ("garbled", "2d".to_string()),
                ("old", "3d".to_string()),
            ]
        );
        let triage = data.agent(Some("triage")).unwrap();
        assert!(triage.graph);
        assert!(triage.sessions.is_empty());
        assert_eq!(triage.definition.as_ref().unwrap().starters, ["Sort these"]);
        assert_eq!(
            agent_row(triage)
                .cells
                .iter()
                .map(|cell| cell.content.to_string())
                .collect::<Vec<_>>(),
            ["triage", "graph · Sorts issues", "-"]
        );
        assert!(data.running.is_none());
        assert!(data.start_refusal.is_none());
    }

    /// The chooser shows each session's age until its detail load counts
    /// the messages; a detail for another agent, or one landing after the
    /// chooser closed, changes nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn the_chooser_counts_the_messages_of_the_agent_it_opened_for() {
        let _guard = TestConfigDirGuard::new("agents-popup-detail");
        agents_on_disk();
        let ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Repl);
        let mut state = loaded(load(&ctx).await.unwrap());
        highlight(&mut state, "writer");
        assert!(matches!(
            state.on_key(PopupKey::Enter, &WIDE),
            PopupOutcome::LoadDetail(agent) if agent == "writer"
        ));
        let pending = [
            ("new", "now".to_string()),
            ("broken", "1h".to_string()),
            ("garbled", "2d".to_string()),
            ("old", "3d".to_string()),
        ];
        assert_eq!(chooser_notes(&state), pending);

        state.set_detail(
            "triage",
            Detail {
                messages: HashMap::from([("new".to_string(), 99)]),
            },
        );
        assert_eq!(chooser_notes(&state), pending);

        state.set_detail("writer", load_detail(&ctx, "writer").await.unwrap());
        assert_eq!(
            chooser_notes(&state),
            [
                ("new", "now · 2 messages".to_string()), // debris-exempt: the note's separator
                ("broken", "1h · 0 messages".to_string()), // debris-exempt: the note's separator
                ("garbled", "2d · 0 messages".to_string()), // debris-exempt: the note's separator
                ("old", "3d · 1 message".to_string()),   // debris-exempt: the note's separator
            ]
        );

        state.on_key(PopupKey::Esc, &WIDE);
        state.set_detail("writer", load_detail(&ctx, "writer").await.unwrap());
        assert!(state.chooser.is_none());
        state.on_key(PopupKey::Enter, &WIDE);
        assert_eq!(chooser_notes(&state), pending);
    }

    /// Twenty agents whose every saved session is a named pipe, beside a
    /// session that is not YAML and one nobody may read: the list loads and
    /// shows each session by name and age, as it opens no session file.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn load_lists_every_session_without_opening_one() {
        use std::os::unix::fs::PermissionsExt;

        let _guard = TestConfigDirGuard::new("agents-popup-pipes");
        let agents: Vec<String> = (0..20).map(|n| format!("agent-{n:02}")).collect();
        let pipes: Vec<String> = (0..10).map(|n| format!("pipe-{n}")).collect();
        for agent in &agents {
            fs::create_dir_all(paths::agent_sessions_dir(agent)).unwrap();
            fs::write(
                paths::agent_config_file(agent),
                format!("name: {agent}\ndescription: Agent {agent}\ninstructions: hi\n"),
            )
            .unwrap();
            for pipe in &pipes {
                mkfifo(&paths::agent_sessions_dir(agent).join(format!("{pipe}.yaml")));
            }
        }
        let first = paths::agent_sessions_dir(&agents[0]);
        saved_ago(
            &first.join("torn.yaml"),
            b"messages: [unclosed\n",
            2 * 86_400,
        );
        let locked = first.join("locked.yaml");
        saved_ago(&locked, b"messages: []\n", 3 * 86_400);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

        let data = load_within_timeout(|ctx| async move { load(&ctx).await }).await;

        let names: Vec<&str> = data
            .agents
            .iter()
            .map(|agent| agent.name.as_str())
            .collect();
        assert_eq!(names, agents);
        for agent in &data.agents {
            let mut listed: Vec<&str> = agent
                .sessions
                .iter()
                .filter(|session| session.name.starts_with("pipe-"))
                .map(|session| session.name.as_str())
                .collect();
            listed.sort_unstable();
            assert_eq!(listed, pipes, "{}", agent.name);
            assert!(
                agent.sessions.iter().all(|session| session.age.is_some()),
                "{}: {:?}",
                agent.name,
                notes(&agent.sessions)
            );
        }
        let first = notes(&data.agents[0].sessions);
        assert_eq!(
            first[10..],
            [("torn", "2d".to_string()), ("locked", "3d".to_string())]
        );
    }

    /// A named pipe among an agent's sessions counts no messages and keeps
    /// no other session from being counted.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn load_detail_counts_around_a_named_pipe() {
        let _guard = TestConfigDirGuard::new("agents-popup-detail-pipe");
        agents_on_disk();
        mkfifo(&paths::agent_sessions_dir("writer").join("pipe.yaml"));

        let detail =
            load_within_timeout(|ctx| async move { load_detail(&ctx, "writer").await }).await;

        assert_eq!(
            detail.messages,
            HashMap::from([
                ("new".to_string(), 2),
                ("old".to_string(), 1),
                ("broken".to_string(), 0),
                ("garbled".to_string(), 0),
                ("pipe".to_string(), 0),
            ])
        );
    }
}
