//! The sessions pop-up: the saved sessions, newest first, a temporary
//! one to start, and the actions that switch to, start, exit and delete
//! them.

use super::kit::Banner;
use super::kit::actions::{Action, ActionList};
use super::kit::detail::{DetailPane, DetailView, Section};
use super::kit::dialog::{Dialog, DialogAnswer, DialogOption, DialogView};
use super::kit::form::{Field, FormState, FormView, Value};
use super::kit::frame::{Fold, HintLadder, HubFrame, hint_line, hub_frame, hub_panes};
use super::kit::list::{Column, FilterList, FilterListView, ListItem, ListRow};
use super::run::{PopupJob, detached_blocked, result_banner, stay_blocked};
use super::{OpenOpts, PopupCx, PopupKey, PopupOutcome, RunResult};
use crate::config::{RequestContext, SessionScope, live_prefix};
use crate::hooks::SessionDeletedHooks;
use crate::tui::cells::{age_text, span_text};
use crate::tui::help::MARGIN;
use crate::tui::keys::PopupPane;
use crate::tui::notice_center::side_by_side;
use crate::tui::theme::Theme;
use crate::utils::home_relative;
use crossterm::event::{KeyCode, KeyModifiers};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Widget};
use std::cell::RefCell;
use std::cmp::Reverse;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

const TITLE: &str = "Sessions";
const COMMAND: &str = "/session · Alt+O s";
const LIST_COLUMNS: u16 = 64;
const CURRENT_MARK: &str = "●";
/// The key of the row that starts a temporary session, which the filter
/// matches; a saved session's key always ends in its scope in brackets.
const TEMP_KEY: &str = "Start a temporary session";
const TEMP_COMMAND: &str = "session";
const EXIT_COMMAND: &str = "exit session";
const SESSION_ACTIONS: &str =
    ".save session, .fork, .compress session, .empty session, .undo, .edit session, .info session";
const NAME: &str = "Name";
const REQUIRED: &str = "Required.";
const FORM_WIDTH: u16 = 56;
const FORM_LABEL_WIDTH: u16 = 6;
/// The borders and a blank inside each of them.
const FORM_CHROME: u16 = 4;
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const MOVE: &str = "↑↓ move"; // debris-exempt: the arrows are the keys
const CHOOSE: &str = "↑↓ choose"; // debris-exempt: the arrows are the keys
const HINTS: HintLadder = &[
    &[
        MOVE,
        "/ filter",
        "Enter open",
        "c to composer",
        "? keys",
        "Esc close",
    ],
    &[MOVE, "Enter open", "Esc close"],
];
const OPENED_HINTS: HintLadder = &[&["Enter open", "Esc back", "? keys"], &["Esc back"]];
const FORM_HINTS: HintLadder = &[&["Enter start", "Esc cancel"]];
const DIALOG_HINTS: HintLadder = &[
    &[CHOOSE, "Enter confirm", "Esc keep"],
    &["Enter confirm", "Esc keep"],
];

#[derive(Debug)]
pub(crate) struct Data {
    entries: Vec<Entry>,
    /// The session this context is in, saved or not.
    current: Option<Current>,
    /// What the ages are measured from.
    now: SystemTime,
    /// Resolved with the list, since `PopupCx` carries no role or agent
    /// and a reload follows every run.
    deleted_hooks: Box<SessionDeletedHooks>,
}

#[derive(Debug, Clone)]
struct Entry {
    name: String,
    scope: SessionScope,
    agent: Option<String>,
    modified: SystemTime,
    path: PathBuf,
    /// Whether it is the file of the session this context is in.
    attached: bool,
}

impl Entry {
    fn key(&self) -> String {
        match &self.agent {
            Some(agent) => format!("{} ({agent}, {})", self.name, self.scope),
            None => format!("{} ({})", self.name, self.scope),
        }
    }

    /// The line Enter submits; `.agent` starts the agent in the session.
    fn line(&self) -> String {
        match &self.agent {
            Some(agent) => command(&format!("agent {agent} {}", self.name)),
            None => command(&format!("{TEMP_COMMAND} {}", self.name)),
        }
    }
}

#[derive(Debug)]
struct Current {
    name: String,
    messages: usize,
    tokens: usize,
    cost: f64,
    role: Option<String>,
}

#[derive(Debug, Default)]
pub(crate) struct Detail {}

pub(crate) async fn load(ctx: &RequestContext) -> anyhow::Result<Data> {
    let entries = ctx
        .session_entries()
        .into_iter()
        .map(|entry| Entry {
            name: entry.name,
            scope: entry.scope,
            agent: entry.agent,
            modified: entry.modified,
            path: entry.path,
            attached: entry.attached,
        })
        .collect();
    let current = ctx.session.as_ref().map(|session| Current {
        name: session.name().to_string(),
        messages: session.messages().len(),
        tokens: session.tokens(),
        cost: session.cost(),
        role: session.role_name().map(str::to_string),
    });
    Ok(Data {
        entries,
        current,
        now: SystemTime::now(),
        deleted_hooks: Box::new(SessionDeletedHooks::resolve(ctx)),
    })
}

pub(crate) async fn load_detail(_ctx: &RequestContext, _key: &str) -> anyhow::Result<Detail> {
    Ok(Detail::default())
}

/// The highlighted row.
#[derive(Clone, Copy)]
enum Row<'a> {
    Temp,
    Saved(&'a Entry),
}

impl Row<'_> {
    fn line(self) -> String {
        match self {
            Row::Temp => command(TEMP_COMMAND),
            Row::Saved(entry) => entry.line(),
        }
    }
}

/// `text` as the REPL takes it under the prefix in use.
fn command(text: &str) -> String {
    format!("{}{text}", live_prefix().display())
}

impl Data {
    fn row(&self, key: Option<&str>) -> Option<Row<'_>> {
        let key = key?;
        if key == TEMP_KEY {
            return Some(Row::Temp);
        }
        self.entries
            .iter()
            .find(|entry| entry.key() == key)
            .map(Row::Saved)
    }

    /// Why `entry` cannot be opened: a global session with a workspace
    /// twin of the same name and agent, which `.session` and `.agent`
    /// open in its place.
    fn shadowing(&self, entry: &Entry) -> Option<String> {
        let twin = entry.scope == SessionScope::Global
            && self.entries.iter().any(|other| {
                other.scope == SessionScope::Workspace
                    && other.name == entry.name
                    && other.agent == entry.agent
            });
        twin.then(|| format!("the workspace session '{}' has the same name", entry.name))
    }
}

/// How long ago `modified` was, as the list shows it.
fn changed(now: SystemTime, modified: SystemTime) -> String {
    let age = now.duration_since(modified).unwrap_or_default();
    if age.as_secs() < 60 {
        "now".to_string()
    } else {
        span_text(age)
    }
}

fn age_group(now: SystemTime, modified: SystemTime) -> &'static str {
    let age = now.duration_since(modified).unwrap_or_default();
    if age < DAY {
        "Today"
    } else if age < 7 * DAY {
        "This week"
    } else {
        "Older"
    }
}

/// The temporary row, then the sessions newest first under the group of
/// their age, or by name with no groups.
fn list_items(data: &Data, by_name: bool) -> Vec<ListItem> {
    let mut items = vec![ListItem::Row(ListRow {
        key: TEMP_KEY.to_string(),
        cells: vec![
            Span::raw(""),
            Span::raw(format!("+ {TEMP_KEY}")),
            Span::raw(""),
            Span::raw(""),
            Span::raw(command(TEMP_COMMAND)),
        ],
        faded: data.current.is_some(),
    })];
    let mut entries: Vec<&Entry> = data.entries.iter().collect();
    if by_name {
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        items.extend(entries.into_iter().map(|entry| entry_row(entry, data.now)));
        return items;
    }
    entries.sort_by_key(|entry| Reverse(entry.modified));
    let mut group = None;
    for entry in entries {
        let age = age_group(data.now, entry.modified);
        if group != Some(age) {
            group = Some(age);
            items.push(ListItem::Group(age.to_string()));
        }
        items.push(entry_row(entry, data.now));
    }
    items
}

fn entry_row(entry: &Entry, now: SystemTime) -> ListItem {
    let mark = if entry.attached { CURRENT_MARK } else { "" };
    ListItem::Row(ListRow {
        key: entry.key(),
        cells: vec![
            Span::raw(mark),
            Span::raw(entry.name.clone()),
            Span::raw(entry.scope.to_string()),
            Span::raw(entry.agent.clone().unwrap_or_else(|| "-".to_string())),
            Span::raw(changed(now, entry.modified)),
        ],
        faded: false,
    })
}

fn delete_job(entry: Entry, hooks: SessionDeletedHooks) -> PopupJob {
    PopupJob::Detached(Box::new(move |_, _| {
        let deleted =
            RequestContext::delete_session_file(&entry.path, &entry.name, entry.scope, &hooks)?;
        let of_agent = entry
            .agent
            .map(|agent| format!(" of agent '{agent}'"))
            .unwrap_or_default();
        Ok(format!("{deleted}{of_agent}."))
    }))
}

pub(crate) struct State {
    /// Drawing records the list's page size and selection, and `render`
    /// only gets `&self`.
    list: Box<RefCell<FilterList>>,
    data: Option<Box<Data>>,
    mode: Mode,
    fold: Fold,
    /// The screen width as of the last context, which decides whether a
    /// run result needs the folded detail opened to show.
    width: u16,
    banner: Option<Banner>,
    by_name: bool,
    /// Why exit, which is sent as a line, cannot start, as of the last
    /// context the pop-up was told of.
    exit_blocked: Option<&'static str>,
    /// Why delete, which only removes a file, cannot start.
    delete_blocked: Option<&'static str>,
}

enum Mode {
    List,
    Name(Box<FormState>),
    Delete {
        entry: Box<Entry>,
        dialog: Box<Dialog>,
    },
}

impl State {
    pub(crate) fn new(opts: OpenOpts) -> Self {
        let mut list = FilterList::new(vec![
            Column::fixed("", 1),
            Column::flex("Session"),
            Column::fixed("Scope", 9),
            Column::fixed("Agent", 10),
            Column::fixed("Changed", 8).right_aligned(),
        ]);
        if let Some(filter) = opts.filter {
            list.set_query(filter);
        }
        Self {
            list: Box::new(RefCell::new(list)),
            data: None,
            mode: Mode::List,
            fold: Fold::default(),
            width: u16::MAX,
            banner: None,
            by_name: false,
            exit_blocked: None,
            delete_blocked: None,
        }
    }

    pub(crate) fn set_data(&mut self, data: Data) {
        self.data = Some(Box::new(data));
        self.relist();
    }

    fn relist(&mut self) {
        let Some(data) = &self.data else {
            return;
        };
        let footer = if self.by_name {
            "sorted by name · s by last change"
        } else {
            "sorted by last change · s by name"
        };
        let list = self.list.get_mut();
        list.set_items(list_items(data, self.by_name));
        list.set_footer(Line::raw(footer));
    }

    pub(crate) fn set_detail(&mut self, _key: &str, _detail: Detail) {}

    pub(crate) fn on_key(&mut self, key: PopupKey, cx: &PopupCx) -> PopupOutcome {
        self.on_context(cx);
        match self.mode {
            Mode::List => self.list_key(key, cx.width),
            Mode::Name(_) => self.name_key(key),
            Mode::Delete { .. } => self.delete_key(key),
        }
    }

    pub(crate) fn on_context(&mut self, cx: &PopupCx) {
        self.exit_blocked = stay_blocked(cx);
        self.delete_blocked = detached_blocked(cx);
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
        match self.mode {
            Mode::Name(_) => PopupPane::Form,
            Mode::Delete { .. } => PopupPane::Dialog,
            Mode::List if self.list.borrow().filtering() => PopupPane::Filter,
            Mode::List if self.fold.detail_open => PopupPane::Detail,
            Mode::List => PopupPane::List,
        }
    }

    pub(crate) fn render(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let Some(data) = &self.data else {
            super::draw_loading(frame, area, theme);
            return;
        };
        let buf = frame.buffer_mut();
        let hints = if !side_by_side(area.width) && self.fold.detail_open {
            OPENED_HINTS
        } else {
            HINTS
        };
        let hub = HubFrame {
            title: TITLE,
            command: COMMAND,
            hints,
        };
        let body = hub_frame(area, buf, &hub, theme);
        let mut list = self.list.borrow_mut();
        let whole_list = Rect {
            width: body.width.saturating_sub(1),
            ..body
        };
        match &self.mode {
            Mode::List => {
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
                    let row = data.row(list.selected_key());
                    DetailView {
                        pane: &mut self.detail(row, data),
                        actions: Some(&ActionList::new(self.actions(row, data))),
                        theme,
                    }
                    .render(pane, buf);
                }
            }
            Mode::Name(form) => {
                FilterListView {
                    list: &mut list,
                    theme,
                }
                .render(whole_list, buf);
                draw_form(form, area, buf, theme);
            }
            Mode::Delete { dialog, .. } => {
                FilterListView {
                    list: &mut list,
                    theme,
                }
                .render(whole_list, buf);
                DialogView { dialog, theme }.render(area, buf);
            }
        }
    }

    pub(crate) fn hint(&self, _width: u16) -> &'static str {
        match self.mode {
            Mode::Name(_) => "Esc cancel",
            Mode::Delete { .. } => "Esc keep",
            Mode::List => super::CLOSE_HINT,
        }
    }

    fn selected(&self) -> Option<String> {
        self.list.borrow().selected_key().map(str::to_string)
    }

    /// Enter runs the highlighted row's Enter action where the detail
    /// shows, and opens the detail on a folded screen; `c` puts that
    /// action's line in the composer and `s` switches the sort.
    fn list_key(&mut self, key: PopupKey, width: u16) -> PopupOutcome {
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
            match key {
                PopupKey::Enter if side_by_side(width) || self.fold.detail_open => {
                    return self.enter();
                }
                PopupKey::Act('c') => return self.to_composer(),
                PopupKey::Act('s') => {
                    self.by_name = !self.by_name;
                    self.relist();
                    return PopupOutcome::None;
                }
                _ => self.fold.on_key(key, width) || list.on_key(key),
            }
        };
        if taken {
            if self.selected() != before {
                self.banner = None;
            }
            return PopupOutcome::None;
        }
        match key {
            PopupKey::Esc => PopupOutcome::Close,
            PopupKey::Act(_) => self.act(key),
            _ => PopupOutcome::None,
        }
    }

    fn enter(&mut self) -> PopupOutcome {
        let Some(data) = &self.data else {
            return PopupOutcome::None;
        };
        let selected = self.selected();
        let Some(row) = data.row(selected.as_deref()) else {
            return PopupOutcome::None;
        };
        if self.actions(Some(row), data)[0].disabled.is_some() {
            return PopupOutcome::None;
        }
        PopupOutcome::Leave(row.line())
    }

    fn to_composer(&self) -> PopupOutcome {
        let Some(data) = &self.data else {
            return PopupOutcome::None;
        };
        let selected = self.selected();
        match data.row(selected.as_deref()) {
            Some(Row::Saved(entry)) if data.shadowing(entry).is_some() => PopupOutcome::None,
            Some(row) => PopupOutcome::ToComposer(row.line()),
            None => PopupOutcome::None,
        }
    }

    fn act(&mut self, key: PopupKey) -> PopupOutcome {
        let Some(data) = &self.data else {
            return PopupOutcome::None;
        };
        let selected = self.selected();
        let row = data.row(selected.as_deref());
        let actions = ActionList::new(self.actions(row, data));
        let Some(fired) = actions.fire(key) else {
            return PopupOutcome::None;
        };
        match (fired.key, row) {
            ("n", _) => {
                let form = FormState::new(vec![Field::text(NAME, "").required()])
                    .label_width(FORM_LABEL_WIDTH);
                self.mode = Mode::Name(Box::new(form));
                PopupOutcome::None
            }
            // Leaving the session is a rewind barrier, so it runs as a typed
            // line with its own command cell, which a pop-up run would not leave.
            ("x", _) => PopupOutcome::Leave(command(EXIT_COMMAND)),
            ("D", Some(Row::Saved(entry))) => {
                let dialog = Box::new(delete_dialog(entry));
                self.mode = Mode::Delete {
                    entry: Box::new(entry.clone()),
                    dialog,
                };
                PopupOutcome::None
            }
            _ => PopupOutcome::None,
        }
    }

    /// Enter or Ctrl+S starts the named session once the name is filled.
    fn name_key(&mut self, key: PopupKey) -> PopupOutcome {
        let Mode::Name(form) = &mut self.mode else {
            return PopupOutcome::None;
        };
        let submit = match key {
            PopupKey::Esc => {
                self.mode = Mode::List;
                return PopupOutcome::None;
            }
            PopupKey::Enter => true,
            PopupKey::Text(event) => {
                event.code == KeyCode::Char('s') && event.modifiers.contains(KeyModifiers::CONTROL)
            }
            _ => false,
        };
        if !submit {
            form.handle(key);
            return PopupOutcome::None;
        }
        if !form.submit() {
            return PopupOutcome::None;
        }
        let name = match form.value(NAME) {
            Some(Value::Text(name)) => name.trim().to_string(),
            _ => String::new(),
        };
        if name.is_empty() {
            form.set_error(NAME, Some(REQUIRED.to_string()));
            return PopupOutcome::None;
        }
        self.mode = Mode::List;
        PopupOutcome::Leave(command(&format!("{TEMP_COMMAND} {name}")))
    }

    /// Closes the dialog and runs the delete, unless another action is
    /// running, which the banner then says.
    fn delete_key(&mut self, key: PopupKey) -> PopupOutcome {
        let Mode::Delete { entry, dialog } = &mut self.mode else {
            return PopupOutcome::None;
        };
        let outcome = match dialog.on_key(key) {
            None => return PopupOutcome::None,
            Some(DialogAnswer::Chose(DELETE)) => match self.delete_blocked {
                Some(reason) => {
                    self.mode = Mode::List;
                    self.on_result(RunResult {
                        output: String::new(),
                        error: Some(reason.to_string()),
                        cancelled: false,
                    });
                    return PopupOutcome::None;
                }
                None => match &self.data {
                    Some(data) => PopupOutcome::Run(delete_job(
                        (**entry).clone(),
                        (*data.deleted_hooks).clone(),
                    )),
                    None => PopupOutcome::None,
                },
            },
            Some(DialogAnswer::Chose(_) | DialogAnswer::Dismissed) => PopupOutcome::None,
        };
        self.mode = Mode::List;
        outcome
    }

    fn detail(&self, row: Option<Row>, data: &Data) -> DetailPane {
        let mut pane = match row {
            None => DetailPane::new("No matches"),
            Some(Row::Temp) => DetailPane::new("Temporary session").subtitle(format!(
                "Not saved unless you save it ({}).",
                command("save session")
            )),
            Some(Row::Saved(entry)) => {
                let mut pane =
                    DetailPane::new(entry.name.clone()).subtitle(home_relative(&entry.path));
                let live = data.current.as_ref().filter(|_| entry.attached);
                pane = match live {
                    Some(current) => pane
                        .status(Span::raw(format!("{CURRENT_MARK} in use")))
                        .section(
                            Section::new("Session")
                                .field("messages", current.messages.to_string())
                                .field("tokens", current.tokens.to_string())
                                .field("cost", format!("${:.2}", current.cost))
                                .field("role", current.role.as_deref().unwrap_or("none")),
                        ),
                    None => pane.section(
                        Section::new("Session")
                            .field("scope", entry.scope.to_string())
                            .field("agent", entry.agent.as_deref().unwrap_or("none"))
                            .field("changed", age_text(data.now, entry.modified)),
                    ),
                };
                pane
            }
        };
        if let Some(current) = &data.current {
            pane = pane.section(
                Section::new(format!("In '{}'", current.name))
                    .text(live_prefix().render_hints(SESSION_ACTIONS)),
            );
        }
        pane.set_banner(self.banner.clone());
        pane
    }

    /// Enter comes first, as `enter` reads it. Inside a session nothing
    /// starts or switches until it is exited, which `x` does.
    fn actions(&self, row: Option<Row>, data: &Data) -> Vec<Action> {
        let Some(row) = row else {
            return Vec::new();
        };
        let inside = data
            .current
            .as_ref()
            .map(|current| format!("you're in '{}'", current.name));
        let enter = match (row, &inside) {
            (Row::Temp, _) => "start",
            (Row::Saved(_), None) => "open",
            (Row::Saved(_), Some(_)) => "switch",
        };
        let shadow = match row {
            Row::Saved(entry) => data.shadowing(entry),
            Row::Temp => None,
        };
        let mut actions = vec![
            Action {
                command: Some(row.line()),
                disabled: inside.clone().or(shadow),
                ..Action::new("Enter", enter)
            },
            Action {
                command: Some(command(&format!("{TEMP_COMMAND} <name>"))),
                disabled: inside,
                ..Action::new("n", "new named session")
            },
        ];
        if let Some(current) = &data.current {
            actions.push(Action {
                command: Some(command(EXIT_COMMAND)),
                disabled: self.exit_blocked.map(str::to_string),
                ..Action::new("x", format!("exit '{}'", current.name))
            });
        }
        if let Row::Saved(entry) = row {
            let disabled = if entry.attached {
                Some("it's the session you're in".to_string())
            } else {
                self.delete_blocked.map(str::to_string)
            };
            actions.push(Action {
                command: Some(command("delete session")),
                disabled,
                danger: true,
                ..Action::new("D", "delete")
            });
        }
        actions
    }
}

/// The delete dialog's option that deletes; the one before it keeps.
const DELETE: usize = 1;

fn delete_dialog(entry: &Entry) -> Dialog {
    let name = &entry.name;
    Dialog::new(
        format!("Delete session '{name}'?"),
        vec![format!(
            "'{}' is removed. This can't be undone.",
            home_relative(&entry.path)
        )],
        vec![
            DialogOption {
                label: "Keep it".to_string(),
                danger: false,
            },
            DialogOption {
                label: format!("Delete '{name}'"),
                danger: true,
            },
        ],
        DIALOG_HINTS,
    )
}

/// The form boxed in the middle of `upper`, as tall as its rows need, on
/// a band of the chrome surface a column wider on each side.
fn draw_form(form: &FormState, upper: Rect, buf: &mut Buffer, theme: &Theme) {
    let room = upper.inner(MARGIN).intersection(*buf.area());
    let width = FORM_WIDTH.min(room.width.saturating_sub(2));
    if width <= FORM_CHROME || room.height <= FORM_CHROME {
        return;
    }
    let fits = |height| {
        let inner = Block::bordered().inner(Rect::new(0, 0, width, height));
        form.scroll_range(inner).is_none()
    };
    let height = (FORM_CHROME + 1..room.height)
        .find(|&height| fits(height))
        .unwrap_or(room.height);
    let area = Rect {
        x: upper.x + (upper.width - width) / 2,
        y: room.y
            + ((room.height - height) / 2)
                .max(1)
                .min(room.height - height),
        width,
        height,
    };
    let inner = Block::bordered().inner(area);
    let block = Block::bordered()
        .title(Span::styled(" New session ", theme.heading))
        .title(
            Line::styled(
                format!(" {} ", command(&format!("{TEMP_COMMAND} <name>"))),
                theme.faded,
            )
            .right_aligned(),
        )
        .title_bottom(hint_line(FORM_HINTS, width, theme));
    let band = Rect {
        x: area.x - 1,
        width: area.width + 2,
        ..area
    }
    .intersection(room);
    Clear.render(band, buf);
    buf.set_style(band, theme.surface_chrome);
    buf.set_style(area, theme.surface_raised);
    block.render(area, buf);
    FormView { state: form, theme }.render(inner, buf);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, AppState, Role, WorkingMode};
    use crate::hooks::{HookDef, HookEvent, HooksMap, test_sink};
    use crate::prompt::ScriptedPrompter;
    use crate::testing::TestConfigDirGuard;
    use crate::tui::popups::Popup;
    use crate::tui::popups::run::{ANOTHER_RUN, BannerKind, DetachedJob, WAIT_FOR_REPLY};
    use crossterm::event::KeyEvent;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serial_test::serial;
    use std::fs;
    use std::sync::Arc;
    use std::time::UNIX_EPOCH;

    /// Rows under the pop-up's area: the hint row, the composer and the
    /// status line of the screen it is drawn over.
    const BELOW_UPPER: u16 = 8;
    const HOUR: Duration = Duration::from_secs(60 * 60);
    const INSIDE: &str = "you're in 'parser-fix'";

    fn now() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_700_000_000)
    }

    fn context(hooks: HooksMap) -> RequestContext {
        let app = AppState {
            config: Arc::new(AppConfig {
                hooks,
                ..AppConfig::default()
            }),
            ..AppState::test_default()
        };
        RequestContext::new(Arc::new(app), WorkingMode::Repl)
    }

    fn entry(name: &str, scope: SessionScope, agent: Option<&str>, age: Duration) -> Entry {
        let dir = match (scope, agent) {
            (SessionScope::Workspace, None) => ".coyote/sessions".to_string(),
            (SessionScope::Global, None) => "~/.config/coyote/sessions".to_string(),
            (SessionScope::Workspace, Some(agent)) => format!(".coyote/agents/{agent}/sessions"),
            (SessionScope::Global, Some(agent)) => {
                format!("~/.local/share/coyote/agents/{agent}/sessions")
            }
        };
        Entry {
            name: name.to_string(),
            scope,
            agent: agent.map(str::to_string),
            modified: now() - age,
            path: PathBuf::from(format!("{dir}/{name}.yaml")),
            attached: false,
        }
    }

    /// Given out of order, so the list's sort is what orders them.
    fn data() -> Data {
        Data {
            entries: vec![
                entry("q3-planning", SessionScope::Global, None, 35 * DAY),
                entry("release-checklist", SessionScope::Global, None, 3 * HOUR),
                entry("launch-blog", SessionScope::Global, Some("writer"), 3 * DAY),
                entry("parser-fix", SessionScope::Workspace, None, HOUR),
                entry("flaky-config-test", SessionScope::Workspace, None, 4 * DAY),
            ],
            current: None,
            now: now(),
            deleted_hooks: Box::new(SessionDeletedHooks::resolve(&context(HooksMap::default()))),
        }
    }

    /// The fixture with `parser-fix` as the session the context is in.
    fn inside_data() -> Data {
        let mut data = data();
        let parser_fix = data
            .entries
            .iter_mut()
            .find(|entry| entry.name == "parser-fix")
            .unwrap();
        parser_fix.attached = true;
        parser_fix.modified = now() - Duration::from_secs(5);
        data.current = Some(Current {
            name: "parser-fix".to_string(),
            messages: 18,
            tokens: 24_100,
            cost: 0.21,
            role: None,
        });
        data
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
        while !state
            .selected()
            .is_some_and(|key| key.starts_with(&format!("{name} (")))
        {
            let before = state.selected();
            press(state, PopupKey::Down);
            assert_ne!(state.selected(), before, "'{name}' is not listed");
        }
    }

    fn type_text(state: &mut State, text: &str) {
        for c in text.chars() {
            press(state, PopupKey::Text(KeyEvent::from(KeyCode::Char(c))));
        }
    }

    fn draw(state: &State, width: u16, height: u16) -> String {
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
        terminal.backend().to_string()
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

    fn leave(outcome: PopupOutcome) -> String {
        match outcome {
            PopupOutcome::Leave(line) => line,
            _ => panic!("the action did not leave"),
        }
    }

    fn detached(outcome: PopupOutcome) -> DetachedJob {
        match outcome {
            PopupOutcome::Run(PopupJob::Detached(job)) => job,
            PopupOutcome::Run(PopupJob::Line(line)) => panic!("the action ran a line: {line}"),
            PopupOutcome::Run(PopupJob::Call(_)) => panic!("the action needs the context"),
            _ => panic!("the action ran nothing"),
        }
    }

    /// Why the highlighted row's action `key` is disabled, if it is.
    fn disabled(state: &State, key: &str) -> Option<String> {
        let data = state.data.as_ref().unwrap();
        let row = data.row(state.selected().as_deref());
        let action = state.actions(row, data).into_iter().find(|a| a.key == key);
        action.expect("the action is listed").disabled
    }

    /// The list as text: a group as `-- name`, a row by its key.
    fn listed(data: &Data, by_name: bool) -> Vec<String> {
        list_items(data, by_name)
            .into_iter()
            .map(|item| match item {
                ListItem::Group(name) => format!("-- {name}"),
                ListItem::Row(row) => row.key,
                ListItem::Styled(row) => row.key,
            })
            .collect()
    }

    #[test]
    fn sessions_come_newest_first_grouped_by_age_and_s_sorts_by_name() {
        assert_eq!(
            listed(&data(), false),
            [
                TEMP_KEY,
                "-- Today",
                "parser-fix (workspace)",
                "release-checklist (global)",
                "-- This week",
                "launch-blog (writer, global)",
                "flaky-config-test (workspace)",
                "-- Older",
                "q3-planning (global)",
            ]
        );
        assert_eq!(
            listed(&data(), true),
            [
                TEMP_KEY,
                "flaky-config-test (workspace)",
                "launch-blog (writer, global)",
                "parser-fix (workspace)",
                "q3-planning (global)",
                "release-checklist (global)",
            ]
        );

        let mut state = state_with(data());
        assert!(draw(&state, 120, 36).contains("sorted by last change · s by name"));
        press(&mut state, PopupKey::Act('s'));
        let by_name = draw(&state, 120, 36);
        assert!(
            by_name.contains("sorted by name · s by last change"),
            "{by_name}"
        );
        assert!(!by_name.contains("── Today"), "{by_name}");
    }

    #[test]
    fn the_list_outside_a_session_offers_a_temporary_one_first() {
        let state = state_with(data());
        let wide = draw(&state, 120, 36);
        assert!(wide.contains("+ Start a temporary session"), "{wide}");
        assert!(wide.contains("start (.session)"), "{wide}");
        assert!(wide.contains("── This week"), "{wide}");
        assert_hint_row_whole(&wide, MOVE);
        insta::assert_snapshot!("sessions_120x36", wide);
        let narrow = draw(&state, 80, 24);
        assert_hint_row_whole(&narrow, MOVE);
        insta::assert_snapshot!("sessions_80x24", narrow);
    }

    #[test]
    fn inside_a_session_the_list_marks_it_and_offers_to_exit() {
        let mut state = state_with(inside_data());
        select(&mut state, "release-checklist");
        let wide = draw(&state, 120, 36);
        assert!(wide.contains("● parser-fix"), "{wide}");
        assert!(wide.contains(&format!("switch: {INSIDE}")), "{wide}");
        assert!(wide.contains("exit 'parser-fix' (.exit session)"), "{wide}");
        assert_hint_row_whole(&wide, MOVE);
        insta::assert_snapshot!("sessions_inside_120x36", wide);

        state.on_context(&cx(80));
        state.on_key(PopupKey::Enter, &cx(80));
        assert_eq!(state.pane(), PopupPane::Detail);
        let folded = draw(&state, 80, 24);
        assert!(folded.contains("exit 'parser-fix'"), "{folded}");
        assert_hint_row_whole(&folded, "Enter open");
        insta::assert_snapshot!("sessions_inside_80x24", folded);
    }

    /// Enter, `n` and `c` carry the raw line the REPL arm takes; `.session`
    /// takes the rest of the line as the name.
    #[test]
    fn each_action_runs_its_job_kind() {
        let mut state = state_with(data());
        assert_eq!(leave(press(&mut state, PopupKey::Enter)), ".session");
        assert!(matches!(
            press(&mut state, PopupKey::Act('c')),
            PopupOutcome::ToComposer(line) if line == ".session"
        ));
        select(&mut state, "release-checklist");
        assert_eq!(
            leave(press(&mut state, PopupKey::Enter)),
            ".session release-checklist"
        );
        select(&mut state, "launch-blog");
        assert_eq!(
            leave(press(&mut state, PopupKey::Enter)),
            ".agent writer launch-blog"
        );

        press(&mut state, PopupKey::Act('n'));
        assert_eq!(state.pane(), PopupPane::Form);
        type_text(&mut state, "it's mine");
        assert_eq!(
            leave(press(&mut state, PopupKey::Enter)),
            ".session it's mine"
        );
        assert_eq!(state.pane(), PopupPane::List);

        press(&mut state, PopupKey::Act('D'));
        assert_eq!(state.pane(), PopupPane::Dialog);
        press(&mut state, PopupKey::Down);
        drop(detached(press(&mut state, PopupKey::Enter)));

        let mut inside = state_with(inside_data());
        assert_eq!(
            leave(press(&mut inside, PopupKey::Act('x'))),
            ".exit session"
        );
    }

    #[test]
    fn an_empty_name_starts_nothing() {
        let mut state = state_with(data());
        press(&mut state, PopupKey::Act('n'));
        type_text(&mut state, "  ");
        assert!(matches!(
            press(&mut state, PopupKey::Enter),
            PopupOutcome::None
        ));
        assert_eq!(state.pane(), PopupPane::Form);
        let wide = draw(&state, 120, 36);
        assert!(wide.contains(REQUIRED), "{wide}");
        press(&mut state, PopupKey::Esc);
        assert_eq!(state.pane(), PopupPane::List);
    }

    #[test]
    fn a_name_with_a_space_reaches_the_session_arm_whole() {
        let mut state = state_with(data());
        press(&mut state, PopupKey::Act('n'));
        type_text(&mut state, "my notes");
        let line = leave(press(&mut state, PopupKey::Enter));
        assert_eq!(line, ".session my notes");
        let (cmd, args) = crate::repl::parse_command(&line, live_prefix()).unwrap();
        assert_eq!((cmd.as_ref(), args), (".session", Some("my notes")));
    }

    /// `.session shared` opens the workspace file, so the global twin's
    /// row must not offer it; delete goes by path and stays.
    #[test]
    fn a_global_session_with_a_workspace_twin_cannot_be_opened() {
        let mut data = data();
        data.entries = vec![
            entry("shared", SessionScope::Workspace, None, HOUR),
            entry("shared", SessionScope::Global, None, 2 * HOUR),
            entry("shared", SessionScope::Global, Some("writer"), 3 * HOUR),
        ];
        let mut state = state_with(data);
        let reason = "the workspace session 'shared' has the same name";

        select(&mut state, "shared");
        assert_eq!(state.selected().as_deref(), Some("shared (workspace)"));
        assert_eq!(disabled(&state, "Enter"), None);
        assert_eq!(leave(press(&mut state, PopupKey::Enter)), ".session shared");

        press(&mut state, PopupKey::Down);
        assert_eq!(state.selected().as_deref(), Some("shared (global)"));
        assert_eq!(disabled(&state, "Enter").as_deref(), Some(reason));
        assert_eq!(disabled(&state, "D"), None);
        assert!(matches!(
            press(&mut state, PopupKey::Enter),
            PopupOutcome::None
        ));
        assert!(matches!(
            press(&mut state, PopupKey::Act('c')),
            PopupOutcome::None
        ));
        let wide = draw(&state, 120, 36);
        assert!(
            wide.contains("open: the workspace session 'shared'"),
            "{wide}"
        );
        press(&mut state, PopupKey::Act('D'));
        assert_eq!(state.pane(), PopupPane::Dialog);
        press(&mut state, PopupKey::Esc);

        press(&mut state, PopupKey::Down);
        assert_eq!(state.selected().as_deref(), Some("shared (writer, global)"));
        assert_eq!(disabled(&state, "Enter"), None);
        assert_eq!(
            leave(press(&mut state, PopupKey::Enter)),
            ".agent writer shared"
        );
    }

    #[test]
    fn inside_a_session_nothing_starts_or_switches_and_its_own_file_stays() {
        let mut state = state_with(inside_data());
        assert_eq!(disabled(&state, "Enter").as_deref(), Some(INSIDE));
        assert_eq!(disabled(&state, "n").as_deref(), Some(INSIDE));
        assert!(matches!(
            press(&mut state, PopupKey::Enter),
            PopupOutcome::None
        ));
        assert!(matches!(
            press(&mut state, PopupKey::Act('n')),
            PopupOutcome::None
        ));
        assert_eq!(state.pane(), PopupPane::List);

        select(&mut state, "parser-fix");
        assert_eq!(
            disabled(&state, "D").as_deref(),
            Some("it's the session you're in")
        );
        assert!(matches!(
            press(&mut state, PopupKey::Act('D')),
            PopupOutcome::None
        ));
        let wide = draw(&state, 120, 36);
        assert!(wide.contains("messages       18"), "{wide}");
        assert!(wide.contains("$0.21"), "{wide}");

        select(&mut state, "release-checklist");
        assert_eq!(disabled(&state, "D"), None);
    }

    /// Delete only removes a file, so a running turn leaves it enabled;
    /// exit needs the context and waits for the reply.
    #[test]
    fn a_running_turn_blocks_exit_but_not_delete() {
        let mut state = state_with(inside_data());
        select(&mut state, "release-checklist");
        let turn = PopupCx {
            turn_running: true,
            ..cx(120)
        };
        state.on_context(&turn);
        assert_eq!(disabled(&state, "x").as_deref(), Some(WAIT_FOR_REPLY));
        assert_eq!(disabled(&state, "D"), None);
        assert!(matches!(
            state.on_key(PopupKey::Act('x'), &turn),
            PopupOutcome::None
        ));
        state.on_key(PopupKey::Act('D'), &turn);
        state.on_key(PopupKey::Down, &turn);
        drop(detached(state.on_key(PopupKey::Enter, &turn)));
    }

    /// The App tells an open pop-up of a turn through `Popup::on_context`.
    #[test]
    fn the_turn_state_hook_recomputes_exit_and_delete() {
        let mut state = state_with(inside_data());
        select(&mut state, "release-checklist");
        let mut popup = Popup::Sessions(state);
        let reasons = |popup: &Popup| {
            let Popup::Sessions(state) = popup else {
                panic!("the pop-up is not Sessions");
            };
            (disabled(state, "x"), disabled(state, "D"))
        };
        popup.on_context(&PopupCx {
            turn_running: true,
            ..cx(120)
        });
        assert_eq!(reasons(&popup), (Some(WAIT_FOR_REPLY.to_string()), None));
        popup.on_context(&PopupCx {
            run_in_flight: true,
            ..cx(120)
        });
        assert_eq!(
            reasons(&popup),
            (Some(ANOTHER_RUN.to_string()), Some(ANOTHER_RUN.to_string()))
        );
        popup.on_context(&cx(120));
        assert_eq!(reasons(&popup), (None, None));
    }

    #[test]
    fn a_result_shows_as_a_banner() {
        let mut state = state_with(data());
        state.on_result(RunResult {
            output: "Deleted global session 'q3-planning'.".to_string(),
            error: None,
            cancelled: false,
        });
        assert_eq!(state.banner.as_ref().unwrap().kind, BannerKind::Ok);
        let wide = draw(&state, 120, 36);
        assert!(
            wide.contains("Deleted global session 'q3-planning'."),
            "{wide}"
        );
    }

    #[test]
    #[serial]
    fn delete_removes_only_the_highlighted_file() {
        let guard = TestConfigDirGuard::new("sessions-popup-delete");
        let global = guard.path.join("sessions");
        let workspace = guard.path.join("workspace-sessions");
        let gone = global.join("shared.yaml");
        let kept = [global.join("other.yaml"), workspace.join("shared.yaml")];
        for path in kept.iter().chain([&gone]) {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "messages: []\n").unwrap();
        }
        let shared = |scope, path: &PathBuf| Entry {
            path: path.clone(),
            ..entry("shared", scope, None, HOUR)
        };
        let mut data = data();
        data.entries = vec![
            shared(SessionScope::Workspace, &kept[1]),
            shared(SessionScope::Global, &gone),
            Entry {
                path: kept[0].clone(),
                ..entry("other", SessionScope::Global, None, 2 * HOUR)
            },
        ];
        let mut state = state_with(data);
        press(&mut state, PopupKey::Down);
        press(&mut state, PopupKey::Down);
        assert_eq!(state.selected().as_deref(), Some("shared (global)"));
        press(&mut state, PopupKey::Act('D'));
        let dialog = draw(&state, 120, 36);
        assert!(dialog.contains("Delete session 'shared'?"), "{dialog}");
        press(&mut state, PopupKey::Down);
        let job = detached(press(&mut state, PopupKey::Enter));

        let refusing = ScriptedPrompter::refusing();
        let output = job(&AppState::test_default(), &refusing).unwrap();

        assert_eq!(output, "Deleted global session 'shared'.");
        assert!(refusing.requests().is_empty());
        assert!(!gone.exists());
        assert!(kept.iter().all(|path| path.exists()));
    }

    #[test]
    #[serial]
    fn delete_fires_session_deleted_with_the_yaml_path() {
        let guard = TestConfigDirGuard::new("sessions-popup-delete-hook");
        let _sink = test_sink::install();
        let marker = "sessions-popup-deleted-v4n";
        let path = guard.path.join("sessions").join("doomed.yaml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "messages: []\n").unwrap();
        let mut hooks = HooksMap::default();
        hooks.insert(
            "session.deleted".to_string(),
            vec![HookDef {
                name: marker.to_string(),
                command: "true".to_string(),
            }],
        );
        let mut ctx = context(hooks);
        ctx.role = Some(Role::new("deleting-role", "Prompt"));
        let mut data = data();
        data.entries = vec![Entry {
            path: path.clone(),
            ..entry("doomed", SessionScope::Global, None, HOUR)
        }];
        data.deleted_hooks = Box::new(SessionDeletedHooks::resolve(&ctx));
        let mut state = state_with(data);
        press(&mut state, PopupKey::Down);
        press(&mut state, PopupKey::Act('D'));
        press(&mut state, PopupKey::Down);
        let job = detached(press(&mut state, PopupKey::Enter));

        job(&AppState::test_default(), &ScriptedPrompter::refusing()).unwrap();

        let captures: Vec<_> = test_sink::snapshot()
            .into_iter()
            .filter(|capture| capture.hook_name == marker)
            .collect();
        assert_eq!(captures.len(), 1, "{captures:?}");
        assert_eq!(captures[0].event, HookEvent::SessionDeleted);
        assert_eq!(
            captures[0].envs["COYOTE_SESSION_PATH"],
            path.display().to_string()
        );
        assert_eq!(
            captures[0].envs.get("COYOTE_ROLE").map(String::as_str),
            Some("deleting-role")
        );
    }
}
