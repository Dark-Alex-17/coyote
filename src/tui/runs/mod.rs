//! The runs screen Alt+R opens over the transcript: the run groups on the
//! left, the selected group's runs on the right and, below them, the
//! highlighted run's log or details. What it shows is what the feed last
//! reported; the feed alone talks to the runs daemon, so drawing and keys
//! never wait on it.

mod feed;
mod view;

pub(super) use feed::RunsFeed;
#[cfg(test)]
pub(super) use feed::{BoxFuture, RunsBackend};
pub(super) use view::RunsView;

use crate::repl::runs::{Verb, command_line, completions};
use crate::runs::actions::{ActionReport, RunsAction};
use crate::runs::format::strip_control;
use crate::runs::log::sanitize;
use crate::runs::model::{
    GroupStatus, GroupSummary, RunId, RunRecord, RunStatus, RunsSnapshot, finished_view,
};
use crate::runs::submit::SubmitRequest;
use crate::tui::theme::Theme;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::cell::Cell;

/// How many finished runs each group lists; the rest are counted under the
/// table until `a` shows them all.
const FINISHED_SHOWN: usize = 5;
/// The letters that act on the highlighted run or group without the menu.
const DIRECT_KEYS: [char; 9] = ['p', 's', 'x', 'd', 'r', 'S', 'e', '+', '-'];
/// The command lines a line pasted or edited into the new-run box may
/// start with besides the box's own label; the box drops them.
const CLI_SUBMIT_PREFIXES: [&str; 2] = ["coyote runs submit", "coyote --run"];

/// What the feed and the actions the screen started report back.
#[derive(Debug)]
pub(crate) enum RunsMsg {
    Snapshot(RunsSnapshot),
    /// The newest lines of run `id`'s log, read while it is highlighted.
    LogTail {
        id: RunId,
        lines: Vec<String>,
    },
    ActionDone(ActionReport),
    /// The new-run box queued run `id`.
    Submitted(RunId),
    /// Why the new-run box's submit failed.
    SubmitFailed(String),
    /// The new-run box's text as `$EDITOR` gave it back.
    Edited(String),
    /// The open screen's poll could not reach the daemon; the runs are
    /// cleared and this says why.
    Unreachable(String),
}

/// What a key on the runs screen asks the app to do.
pub(super) enum RunsOutcome {
    None,
    Close,
    SetComposer(String),
    Perform(RunsAction),
    /// Open the key help over the screen.
    Help,
    /// Open the new-run box, prefilled from the app's agent and model.
    NewRun,
    /// Edit this new-run box text in `$EDITOR`.
    OpenEditor(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Pane {
    Groups,
    #[default]
    Runs,
    Lower,
}

/// What the pane under the runs table shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum LowerMode {
    #[default]
    Log,
    Details,
}

/// Where the lower pane is scrolled to. A following log shows its last
/// lines whatever `top` says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LowerScroll {
    top: usize,
    following: bool,
}

impl Default for LowerScroll {
    fn default() -> Self {
        Self {
            top: 0,
            following: true,
        }
    }
}

/// How many lines the lower pane had and how many it showed in the last
/// frame; the scroll keys page and stop by them. Zero rows means the pane
/// was not drawn, so there is nothing to scroll against.
#[derive(Debug, Clone, Copy, Default)]
struct LowerExtent {
    total: usize,
    rows: usize,
}

impl LowerExtent {
    fn bottom(self) -> usize {
        self.total.saturating_sub(self.rows)
    }
}

/// What the actions apply to: one run, or a group as a whole.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    Run(RunId),
    Group(String),
}

impl Target {
    /// The arguments naming the target after a `.runs` verb.
    fn args(&self) -> String {
        match self {
            Target::Run(id) => id.to_string(),
            Target::Group(name) => format!("--group {}", shell_words::quote(name)),
        }
    }
}

/// One thing the actions menu, a letter key or a confirm does. Each knows
/// its key, its `.runs` command line, the action it performs and whether
/// it asks first, so every surface of the screen agrees on them.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Command {
    OpenLog(RunId),
    Details(RunId),
    Start(Target),
    Pause(Target),
    Kill(Target),
    Rerun(RunId),
    Remove(RunId),
    Stash(RunId),
    Enqueue(RunId),
    Clean(String),
    GroupAdd,
    GroupRemove(String),
    Parallel {
        group: String,
        from: usize,
        to: usize,
    },
}

impl Command {
    /// The letter that picks it in the menu; the full log has none, Enter
    /// opens it as the menu's first row.
    fn key(&self) -> Option<char> {
        Some(match self {
            Command::OpenLog(_) => return None,
            Command::Details(_) => 'i',
            Command::Start(_) => 's',
            Command::Pause(_) => 'p',
            Command::Kill(_) => 'x',
            Command::Rerun(_) => 'r',
            Command::Remove(_) | Command::GroupRemove(_) => 'd',
            Command::Stash(_) => 'S',
            Command::Enqueue(_) => 'e',
            Command::Clean(_) => 'C',
            Command::GroupAdd => 'a',
            Command::Parallel { from, to, .. } if to > from => '+',
            Command::Parallel { .. } => '-',
        })
    }

    /// The `.runs` command that does the same, as the menu shows it.
    fn line(&self) -> String {
        match self {
            Command::OpenLog(id) => command_line(Verb::Log, &id.to_string()),
            Command::Details(id) => command_line(Verb::Show, &id.to_string()),
            Command::Start(target) => command_line(Verb::Start, &target.args()),
            Command::Pause(target) => command_line(Verb::Pause, &target.args()),
            Command::Kill(target) => command_line(Verb::Kill, &target.args()),
            Command::Rerun(id) => command_line(Verb::Rerun, &id.to_string()),
            Command::Remove(id) => command_line(Verb::Remove, &id.to_string()),
            Command::Stash(id) => command_line(Verb::Stash, &id.to_string()),
            Command::Enqueue(id) => command_line(Verb::Enqueue, &id.to_string()),
            Command::Clean(group) => {
                command_line(Verb::Clean, &Target::Group(group.clone()).args())
            }
            Command::GroupAdd => command_line(Verb::GroupAdd, "<name>"),
            Command::GroupRemove(group) => {
                command_line(Verb::GroupRemove, &shell_words::quote(group))
            }
            Command::Parallel { group, to, .. } => {
                let group = shell_words::quote(group);
                command_line(Verb::GroupParallel, &format!("{group} {to}"))
            }
        }
    }

    /// What `c` puts in the composer: the command line, or for a new group
    /// its start, ready for the name.
    fn composer_text(&self) -> String {
        match self {
            Command::GroupAdd => format!("{} ", command_line(Verb::GroupAdd, "")),
            _ => self.line(),
        }
    }

    /// Killing and removing cannot be taken back, so they ask first.
    fn confirms(&self) -> bool {
        matches!(
            self,
            Command::Kill(_) | Command::Remove(_) | Command::Clean(_) | Command::GroupRemove(_)
        )
    }

    /// The shared action it performs; None for what the screen does itself.
    fn action(&self) -> Option<RunsAction> {
        let ids_and_group = |target: &Target| match target {
            Target::Run(id) => (vec![*id], None),
            Target::Group(name) => (Vec::new(), Some(name.clone())),
        };
        Some(match self {
            Command::OpenLog(_) | Command::Details(_) | Command::GroupAdd => return None,
            Command::Start(target) => {
                let (ids, group) = ids_and_group(target);
                RunsAction::Start { ids, group }
            }
            Command::Pause(target) => {
                let (ids, group) = ids_and_group(target);
                RunsAction::Pause { ids, group }
            }
            Command::Kill(target) => {
                let (ids, group) = ids_and_group(target);
                RunsAction::Kill { ids, group }
            }
            Command::Rerun(id) => RunsAction::Rerun(vec![*id]),
            Command::Remove(id) => RunsAction::Remove(vec![*id]),
            Command::Stash(id) => RunsAction::Stash(vec![*id]),
            Command::Enqueue(id) => RunsAction::Enqueue(vec![*id]),
            Command::Clean(group) => RunsAction::Clean {
                group: Some(group.clone()),
            },
            Command::GroupRemove(group) => RunsAction::GroupRemove(group.clone()),
            Command::Parallel { group, to, .. } => RunsAction::Parallel {
                group: group.clone(),
                parallel: *to,
            },
        })
    }
}

/// What the menu or a letter key can do to `run` in its current state.
fn run_commands(run: &RunRecord) -> Vec<Command> {
    let id = run.id;
    let target = || Target::Run(id);
    let middle = match run.status {
        RunStatus::Running => vec![
            Command::Pause(target()),
            Command::Kill(target()),
            Command::Rerun(id),
        ],
        RunStatus::Paused => vec![
            Command::Start(target()),
            Command::Kill(target()),
            Command::Rerun(id),
        ],
        RunStatus::Queued | RunStatus::Waiting => vec![
            Command::Start(target()),
            Command::Stash(id),
            Command::Remove(id),
        ],
        RunStatus::Stashed => vec![
            Command::Enqueue(id),
            Command::Start(target()),
            Command::Remove(id),
        ],
        RunStatus::Success
        | RunStatus::Failed
        | RunStatus::Killed
        | RunStatus::SpawnFailed
        | RunStatus::DependencyFailed => vec![Command::Rerun(id), Command::Remove(id)],
    };
    let mut commands = vec![Command::OpenLog(id)];
    commands.extend(middle);
    commands.push(Command::Details(id));
    commands
}

/// What the menu or a letter key can do to a group; None stands for `all`,
/// where only a new group can be made.
fn group_commands(summary: Option<&GroupSummary>) -> Vec<Command> {
    let Some(summary) = summary else {
        return vec![Command::GroupAdd];
    };
    let name = &summary.name;
    let target = || Target::Group(name.clone());
    let parallel = |to| Command::Parallel {
        group: name.clone(),
        from: summary.parallel,
        to,
    };
    let mut commands = vec![match summary.status {
        GroupStatus::Running => Command::Pause(target()),
        GroupStatus::Paused => Command::Start(target()),
    }];
    commands.push(parallel(summary.parallel + 1));
    if summary.parallel > 1 {
        commands.push(parallel(summary.parallel - 1));
    }
    if summary.running > 0 {
        commands.push(Command::Kill(target()));
    }
    if summary.finished > 0 {
        commands.push(Command::Clean(name.clone()));
    }
    commands.push(Command::GroupAdd);
    commands.push(Command::GroupRemove(name.clone()));
    commands
}

/// The actions menu Space opens: what it is for and its rows, read when it
/// opened.
#[derive(Debug, Clone)]
struct Menu {
    /// None for the `all` row of the groups pane.
    target: Option<Target>,
    commands: Vec<Command>,
    selected: usize,
}

impl Menu {
    fn chosen(&self) -> &Command {
        &self.commands[self.selected]
    }
}

/// The new-run box: the arguments typed after `.runs submit`.
#[derive(Debug, Clone, Default)]
struct NewRun {
    text: String,
    /// A byte offset into `text`, on a char boundary.
    cursor: usize,
    /// Whether its submit is on the way to the daemon; Enter waits for it.
    pending: bool,
    /// Why the last parse or submit failed, shown under the text.
    error: Option<String>,
}

impl NewRun {
    fn with_text(text: String) -> Self {
        Self {
            cursor: text.len(),
            text,
            ..Self::default()
        }
    }

    fn insert(&mut self, text: &str) {
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    fn backspace(&mut self) {
        if let Some(c) = self.text[..self.cursor].chars().next_back() {
            self.cursor -= c.len_utf8();
            self.text.remove(self.cursor);
        }
    }

    fn delete(&mut self) {
        if self.cursor < self.text.len() {
            self.text.remove(self.cursor);
        }
    }

    fn left(&mut self) {
        if let Some(c) = self.text[..self.cursor].chars().next_back() {
            self.cursor -= c.len_utf8();
        }
    }

    fn right(&mut self) {
        if let Some(c) = self.text[self.cursor..].chars().next() {
            self.cursor += c.len_utf8();
        }
    }

    /// Completes the word before the cursor as the composer completes it
    /// after `.runs submit`: the one candidate in full, or what all the
    /// candidates share.
    fn complete(&mut self) {
        let before = &self.text[..self.cursor];
        let start = before
            .char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace())
            .map_or(0, |(at, c)| at + c.len_utf8());
        let typed = &before[start..];
        let earlier = shell_words::split(&before[..start]).unwrap_or_else(|_| {
            before[..start]
                .split_whitespace()
                .map(str::to_string)
                .collect()
        });
        let label = submit_label();
        let mut args: Vec<&str> = label.split_whitespace().skip(1).collect();
        args.extend(earlier.iter().map(String::as_str));
        args.push(typed);
        let candidates: Vec<String> = completions(&args)
            .into_iter()
            .map(|(value, _)| value)
            .filter(|value| value.starts_with(typed))
            .collect();
        let fill = match candidates.as_slice() {
            [] => return,
            [one] => {
                let word = shell_words::quote(one.trim_end()).into_owned();
                if word.ends_with('/') {
                    word
                } else {
                    format!("{word} ")
                }
            }
            many => common_prefix(many),
        };
        if fill.len() > typed.len() {
            self.text.replace_range(start..self.cursor, &fill);
            self.cursor = start + fill.len();
        }
    }
}

/// `.runs submit`, the label the new-run box's text follows.
fn submit_label() -> String {
    command_line(Verb::Submit, "")
}

/// `text` as one line for the new-run box, without a leading `.runs
/// submit`, `coyote runs submit` or `coyote --run`, which the box's label
/// already stands for.
fn box_text(text: &str) -> String {
    let line = strip_control(
        &text
            .trim_end_matches(['\r', '\n'])
            .replace(['\r', '\n', '\t'], " "),
    );
    let label = submit_label();
    let trimmed = line.trim_start();
    for prefix in std::iter::once(label.as_str()).chain(CLI_SUBMIT_PREFIXES) {
        if let Some(rest) = trimmed.strip_prefix(prefix)
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            return rest.trim_start().to_string();
        }
    }
    line
}

fn common_prefix(words: &[String]) -> String {
    let mut prefix = String::new();
    for c in words[0].chars() {
        prefix.push(c);
        if !words.iter().all(|word| word.starts_with(&prefix)) {
            prefix.pop();
            break;
        }
    }
    prefix
}

/// The first line of `err` that says something, as the box shows it.
fn error_line(err: &anyhow::Error) -> String {
    let text = format!("{err:#}");
    strip_control(
        text.lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or_default(),
    )
}

/// What sits over the panes and takes the keys before them.
#[derive(Debug, Clone, Default)]
enum Dialog {
    #[default]
    None,
    Menu(Menu),
    /// Asks before `command`; cancelling goes back to the menu it came
    /// from, if any.
    Confirm {
        command: Command,
        back: Option<Menu>,
    },
    NewRun(NewRun),
}

/// The screen's state, kept while it is closed: the latest snapshot also
/// feeds the footer.
#[derive(Default)]
pub(super) struct RunsScreen {
    snapshot: RunsSnapshot,
    open: bool,
    /// The selected group by name; None lists every group's runs.
    group: Option<String>,
    highlight: Option<RunId>,
    /// A run the new-run box just queued, which the next snapshot may not
    /// hold yet; the highlight stays on it until one does.
    awaited: Option<RunId>,
    focus: Pane,
    log_tail: Option<(RunId, Vec<String>)>,
    lower: LowerMode,
    scroll: LowerScroll,
    /// Written by each frame, which alone knows the pane's height.
    extent: Cell<LowerExtent>,
    /// Set by a frame whose side-by-side layout had no room for the lower
    /// pane, so Tab does not focus a pane that is not on screen.
    lower_dropped: Cell<bool>,
    /// What the last action said, shown in the title until a key moves on.
    message: Option<String>,
    /// Why the last poll found no daemon; shown in place of the empty state.
    unreachable: Option<String>,
    dialog: Dialog,
    /// Shown runs must have this in their label, prompt or agent, in any
    /// case.
    filter: String,
    /// Whether keys type into the filter.
    filtering: bool,
    /// Whether every finished run is listed, not only the last few.
    show_all: bool,
    /// Whether the highlighted run's log fills the whole box.
    full_log: bool,
    feed: Option<RunsFeed>,
}

impl RunsScreen {
    pub(super) fn attach(&mut self, feed: RunsFeed) {
        self.feed = Some(feed);
        self.sync_feed();
    }

    pub(super) fn opened(&mut self) {
        self.open = true;
        self.focus = Pane::Runs;
        self.scroll = LowerScroll::default();
        self.message = None;
        self.dialog = Dialog::None;
        self.filter.clear();
        self.filtering = false;
        self.full_log = false;
        self.settle();
        self.sync_feed();
    }

    pub(super) fn closed(&mut self) {
        self.open = false;
        self.sync_feed();
    }

    #[cfg(test)]
    pub(super) fn highlighted(&self) -> Option<RunId> {
        self.highlight
    }

    #[cfg(test)]
    pub(super) fn log_tail(&self) -> Option<&(RunId, Vec<String>)> {
        self.log_tail.as_ref()
    }

    #[cfg(test)]
    pub(super) fn focus(&self) -> Pane {
        self.focus
    }

    #[cfg(test)]
    pub(super) fn following(&self) -> bool {
        self.scroll.following
    }

    pub(super) fn handle(&mut self, msg: RunsMsg) {
        match msg {
            RunsMsg::Snapshot(snapshot) => {
                self.snapshot = snapshot;
                self.unreachable = None;
                if self
                    .awaited
                    .is_some_and(|id| self.snapshot.runs.iter().any(|run| run.id == id))
                {
                    self.awaited = None;
                }
                self.settle();
            }
            RunsMsg::LogTail { id, lines } => {
                let lines: Vec<String> = lines
                    .iter()
                    .map(|line| sanitize(line, true).replace(['\n', '\t'], " "))
                    .collect();
                if let Some((shown, old)) = &self.log_tail
                    && *shown == id
                    && !self.scroll.following
                {
                    self.scroll.top = self.scroll.top.saturating_sub(dropped(old, &lines));
                }
                self.log_tail = Some((id, lines));
            }
            RunsMsg::ActionDone(report) => {
                let said: Vec<String> = report
                    .outcomes
                    .iter()
                    .map(|outcome| strip_control(&outcome.message))
                    .collect();
                self.message = (!said.is_empty()).then(|| said.join("; "));
                self.refresh();
            }
            RunsMsg::Submitted(id) => {
                if matches!(self.dialog, Dialog::NewRun(_)) {
                    self.dialog = Dialog::None;
                }
                self.close_full_log();
                self.focus = Pane::Runs;
                self.awaited = Some(id);
                self.set_highlight(Some(id));
                self.sync_feed();
                self.refresh();
            }
            RunsMsg::SubmitFailed(reason) => match &mut self.dialog {
                Dialog::NewRun(new_run) => {
                    new_run.pending = false;
                    new_run.error = Some(reason);
                }
                _ => self.message = Some(reason),
            },
            RunsMsg::Edited(text) => {
                if let Dialog::NewRun(new_run) = &mut self.dialog {
                    *new_run = NewRun {
                        pending: new_run.pending,
                        ..NewRun::with_text(box_text(&text))
                    };
                }
            }
            RunsMsg::Unreachable(reason) => {
                self.snapshot = RunsSnapshot::default();
                self.unreachable = Some(strip_control(&reason));
                self.settle();
            }
        }
    }

    /// Hands `action` to the feed, which reports `RunsMsg::ActionDone`.
    pub(super) fn perform(&self, action: RunsAction) {
        if let Some(feed) = &self.feed {
            feed.perform(action);
        }
    }

    /// Opens the new-run box on `--group <selected> -a <agent> -m <model>`,
    /// leaving out what is not set.
    pub(super) fn open_new_run(&mut self, agent: Option<&str>, model: &str) {
        let mut args: Vec<String> = Vec::new();
        if let Some(group) = &self.group {
            args.push(Target::Group(group.clone()).args());
        }
        if let Some(agent) = agent {
            args.push(format!("-a {}", shell_words::quote(agent)));
        }
        if !model.is_empty() {
            args.push(format!("-m {}", shell_words::quote(model)));
        }
        let mut text = args.join(" ");
        if !text.is_empty() {
            text.push(' ');
        }
        self.message = None;
        self.dialog = Dialog::NewRun(NewRun::with_text(text));
    }

    /// A paste lands in the new-run box when it is open and is dropped
    /// otherwise.
    pub(super) fn paste(&mut self, text: &str) {
        if let Dialog::NewRun(new_run) = &mut self.dialog {
            new_run.insert(&box_text(text));
        }
    }

    #[cfg(test)]
    pub(super) fn new_run_text(&self) -> Option<&str> {
        match &self.dialog {
            Dialog::NewRun(new_run) => Some(&new_run.text),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(super) fn new_run_error(&self) -> Option<&str> {
        match &self.dialog {
            Dialog::NewRun(new_run) => new_run.error.as_deref(),
            _ => None,
        }
    }

    /// Parses the box's text as `.runs submit` would and hands the submit
    /// to the feed, which reports `RunsMsg::Submitted` or
    /// `RunsMsg::SubmitFailed`; a parse error stays under the text.
    fn submit_new_run(&self, new_run: &mut NewRun) {
        let parsed = shell_words::split(&new_run.text)
            .map_err(anyhow::Error::from)
            .and_then(|tokens| SubmitRequest::from_submit_args(&tokens));
        match parsed {
            Ok(request) => {
                new_run.pending = true;
                new_run.error = None;
                if let Some(feed) = &self.feed {
                    feed.submit(RunsAction::Submit(Box::new(request)));
                }
            }
            Err(err) => new_run.error = Some(error_line(&err)),
        }
    }

    /// `runs ⠋3 ⏸1` for the footer while any run is running, paused or
    /// queued; None otherwise.
    pub(super) fn footer_field(&self, theme: &Theme) -> Option<String> {
        let parts: Vec<String> = [RunStatus::Running, RunStatus::Paused, RunStatus::Queued]
            .into_iter()
            .filter_map(|status| {
                let count = self
                    .snapshot
                    .runs
                    .iter()
                    .filter(|run| run.status == status)
                    .count();
                (count > 0).then(|| format!("{}{count}", view::status_look(status, theme).0))
            })
            .collect();
        (!parts.is_empty()).then(|| format!("runs {}", parts.join(" ")))
    }

    pub(super) fn move_by(&mut self, delta: i32) {
        self.message = None;
        if self.full_log {
            self.scroll_lower(delta);
            return;
        }
        match self.focus {
            Pane::Groups => {
                let last = self.snapshot.groups.len();
                let index = step(self.group_index(), delta, last);
                self.group = index
                    .checked_sub(1)
                    .map(|group| self.snapshot.groups[group].name.clone());
                self.set_highlight(None);
                self.settle();
            }
            Pane::Runs => {
                let ids: Vec<RunId> = self.rows().0.iter().map(|run| run.id).collect();
                if let Some(last) = ids.len().checked_sub(1) {
                    let index = self
                        .highlight
                        .and_then(|id| ids.iter().position(|row| *row == id))
                        .unwrap_or(0);
                    self.set_highlight(Some(ids[step(index, delta, last)]));
                }
            }
            Pane::Lower => self.scroll_lower(delta),
        }
        self.sync_feed();
    }

    /// Moves the focus to the next pane, or the one before when `back`.
    fn cycle_focus(&mut self, back: bool) {
        let next = |pane| match (pane, back) {
            (Pane::Groups, false) | (Pane::Lower, true) => Pane::Runs,
            (Pane::Runs, false) | (Pane::Groups, true) => Pane::Lower,
            (Pane::Lower, false) | (Pane::Runs, true) => Pane::Groups,
        };
        self.focus = next(self.focus);
        if self.focus == Pane::Lower && self.lower_dropped.get() {
            self.focus = next(self.focus);
        }
    }

    /// A new highlight shows its run's log from the bottom, following.
    fn set_highlight(&mut self, id: Option<RunId>) {
        if id != self.highlight {
            self.scroll = LowerScroll::default();
            self.extent.take();
        }
        self.highlight = id;
    }

    /// Scrolls the lower pane `delta` lines. A log follows exactly while the
    /// view rests on its last line, so scrolling up a log that fits the pane
    /// keeps following.
    fn scroll_lower(&mut self, delta: i32) {
        let extent = self.extent.get();
        if extent.rows == 0 {
            return;
        }
        let bottom = extent.bottom();
        let from = if self.lower_mode() == LowerMode::Log && self.scroll.following {
            bottom
        } else {
            self.scroll.top.min(bottom)
        };
        let top = from
            .saturating_add_signed(isize::try_from(delta).unwrap_or(0))
            .min(bottom);
        self.scroll = LowerScroll {
            top,
            following: top == bottom,
        };
    }

    /// Scrolls the lower pane a page, keeping one line of the last in view.
    fn page_lower(&mut self, direction: i32) {
        let rows =
            i32::try_from(self.extent.get().rows.saturating_sub(1).max(1)).unwrap_or(i32::MAX);
        self.scroll_lower(direction.saturating_mul(rows));
    }

    fn follow(&mut self) {
        self.scroll = LowerScroll {
            top: self.extent.get().bottom(),
            following: true,
        };
    }

    /// Swaps the log and the details; from the full log it shows the
    /// details pane.
    fn toggle_lower(&mut self) {
        self.lower = match self.lower_mode() {
            LowerMode::Log => LowerMode::Details,
            LowerMode::Details => LowerMode::Log,
        };
        self.close_full_log();
    }

    /// What the lower pane shows; the full log is always the log.
    fn lower_mode(&self) -> LowerMode {
        if self.full_log {
            LowerMode::Log
        } else {
            self.lower
        }
    }

    fn open_full_log(&mut self) {
        if self.highlight.is_some() {
            self.full_log = true;
            self.scroll = LowerScroll::default();
        }
    }

    fn close_full_log(&mut self) {
        self.full_log = false;
        self.scroll = LowerScroll::default();
    }

    /// The selected group's summary; None while `all` is selected.
    fn selected_summary(&self) -> Option<GroupSummary> {
        let name = self.group.as_ref()?;
        self.snapshot
            .group_summaries()
            .into_iter()
            .find(|summary| &summary.name == name)
    }

    fn highlighted_run(&self) -> Option<&RunRecord> {
        let id = self.highlight?;
        self.snapshot.runs.iter().find(|run| run.id == id)
    }

    /// What the keys act on: the selected group in the groups pane, the
    /// highlighted run elsewhere, and what can be done to it. None when
    /// no run is highlighted.
    fn target_commands(&self) -> Option<(Option<Target>, Vec<Command>)> {
        if self.focus == Pane::Groups && !self.full_log {
            let summary = self.selected_summary();
            let target = summary
                .as_ref()
                .map(|summary| Target::Group(summary.name.clone()));
            return Some((target, group_commands(summary.as_ref())));
        }
        let run = self.highlighted_run()?;
        Some((Some(Target::Run(run.id)), run_commands(run)))
    }

    fn open_menu(&mut self) {
        if let Some((target, commands)) = self.target_commands() {
            self.dialog = Dialog::Menu(Menu {
                target,
                commands,
                selected: 0,
            });
        }
    }

    /// A letter key outside the menu: what the menu would do for that
    /// letter. `+` and `-` in the runs pane act on the highlighted run's
    /// group.
    fn direct(&mut self, key: char) -> RunsOutcome {
        self.message = None;
        let found = if matches!(key, '+' | '-') && self.focus != Pane::Groups {
            self.highlighted_run().map(|run| {
                let summary = self
                    .snapshot
                    .group_summaries()
                    .into_iter()
                    .find(|summary| summary.name == run.group);
                let target = summary
                    .as_ref()
                    .map(|summary| Target::Group(summary.name.clone()));
                (target, group_commands(summary.as_ref()))
            })
        } else {
            self.target_commands()
        };
        let Some((target, commands)) = found else {
            return RunsOutcome::None;
        };
        match commands
            .into_iter()
            .find(|command| command.key() == Some(key))
        {
            Some(command) => self.choose(command, None),
            None => {
                self.message = Some(match &target {
                    None if matches!(key, '+' | '-') => {
                        "Pick a group to change its parallel limit".to_string()
                    }
                    None => format!("{key} does nothing for all groups"),
                    Some(Target::Run(id)) => format!("{key} does nothing for run {id}"),
                    Some(Target::Group(name)) => {
                        format!("{key} does nothing for group {}", strip_control(name))
                    }
                });
                RunsOutcome::None
            }
        }
    }

    /// Does `command`, or asks first when it confirms; `back` is the menu
    /// it was picked from.
    fn choose(&mut self, command: Command, back: Option<Menu>) -> RunsOutcome {
        if command.confirms() {
            self.dialog = Dialog::Confirm { command, back };
            return RunsOutcome::None;
        }
        self.dialog = Dialog::None;
        self.carry_out(command)
    }

    fn carry_out(&mut self, command: Command) -> RunsOutcome {
        match command {
            Command::OpenLog(_) => self.open_full_log(),
            Command::Details(_) => {
                self.close_full_log();
                self.lower = LowerMode::Details;
            }
            Command::GroupAdd => return RunsOutcome::SetComposer(command.composer_text()),
            _ => {
                if let Some(action) = command.action() {
                    return RunsOutcome::Perform(action);
                }
            }
        }
        RunsOutcome::None
    }

    fn toggle_show_all(&mut self) {
        self.show_all = !self.show_all;
        self.settle();
    }

    fn edit_filter(&mut self, edit: impl FnOnce(&mut String)) {
        edit(&mut self.filter);
        self.settle();
    }

    /// The selected group's row in the groups pane, where `all` is the first.
    fn group_index(&self) -> usize {
        self.group
            .as_ref()
            .and_then(|name| {
                self.snapshot
                    .groups
                    .iter()
                    .position(|group| &group.name == name)
            })
            .map_or(0, |index| index + 1)
    }

    /// The selected group's runs that match the filter, in table order, and
    /// how many of its finished runs are left out.
    fn rows(&self) -> (Vec<&RunRecord>, usize) {
        let (rows, hidden) = self.group_rows();
        let needle = self.filter.to_lowercase();
        if needle.is_empty() {
            return (rows, hidden);
        }
        let matches =
            |text: Option<&String>| text.is_some_and(|text| text.to_lowercase().contains(&needle));
        let rows = rows
            .into_iter()
            .filter(|run| {
                matches(run.label.as_ref())
                    || (run.worker.is_none() && matches(run.prompt.as_ref()))
                    || matches(run.agent.as_ref())
            })
            .collect();
        (rows, hidden)
    }

    /// The selected group's runs in table order, filter or not, and how many
    /// of its finished runs are left out. The table lists running and
    /// paused runs newest first, then the queue in its order, then the
    /// finished runs that ended last.
    fn group_rows(&self) -> (Vec<&RunRecord>, usize) {
        let shown = if self.show_all {
            usize::MAX
        } else {
            FINISHED_SHOWN
        };
        let view = finished_view(&self.snapshot.runs, shown);
        let mut rows: Vec<&RunRecord> = view
            .runs
            .into_iter()
            .filter(|run| self.group.as_ref().is_none_or(|group| &run.group == group))
            .collect();
        let stage = |run: &RunRecord| match (run.status.is_finished(), run.started_at) {
            (false, Some(_)) => 0,
            (false, None) => 1,
            (true, _) => 2,
        };
        rows.sort_by(|a, b| {
            stage(a).cmp(&stage(b)).then_with(|| match stage(a) {
                0 => b.id.cmp(&a.id),
                1 => a.id.cmp(&b.id),
                _ => (b.ended_at, b.id).cmp(&(a.ended_at, a.id)),
            })
        });
        let hidden = match &self.group {
            None => view.hidden.values().sum(),
            Some(group) => view.hidden.get(group.as_str()).copied().unwrap_or(0),
        };
        (rows, hidden)
    }

    /// Keeps the selection on what the snapshot still has: a group that is
    /// gone falls back to every group, a run that is gone to the first row,
    /// and a full log with no run left closes.
    fn settle(&mut self) {
        if self.group_index() == 0 {
            self.group = None;
        }
        let rows = self.rows().0;
        if !self
            .highlight
            .is_some_and(|id| self.awaited == Some(id) || rows.iter().any(|run| run.id == id))
        {
            self.set_highlight(rows.first().map(|run| run.id));
        }
        if self.highlight.is_none() {
            self.full_log = false;
        }
        self.sync_feed();
    }

    fn refresh(&self) {
        if let Some(feed) = &self.feed {
            feed.refresh();
        }
    }

    fn sync_feed(&self) {
        if let Some(feed) = &self.feed {
            feed.set_interest(self.open, self.highlight.filter(|_| self.open));
        }
    }
}

/// `index` moved by `delta` within `0..=last`.
fn step(index: usize, delta: i32, last: usize) -> usize {
    index
        .saturating_add_signed(isize::try_from(delta).unwrap_or(0))
        .min(last)
}

/// How many lines at the start of `old` are gone from `new`, a later tail
/// of the same log.
fn dropped(old: &[String], new: &[String]) -> usize {
    (0..old.len())
        .find(|&start| new.starts_with(&old[start..]))
        .unwrap_or(old.len())
}

/// What `key` does on the runs screen. The new-run box, a confirm, then
/// the menu, then filter typing take the key first; Esc backs out of one
/// layer at a time, and Ctrl+C and Alt+R close the screen from any.
pub(super) fn runs_key(screen: &mut RunsScreen, key: KeyEvent) -> RunsOutcome {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let plain = !ctrl && !alt;
    match key.code {
        KeyCode::Char('c') if ctrl => return RunsOutcome::Close,
        KeyCode::Char('r') if alt && !ctrl => return RunsOutcome::Close,
        _ => {}
    }
    match std::mem::take(&mut screen.dialog) {
        Dialog::NewRun(new_run) => return new_run_key(screen, key, new_run),
        Dialog::Confirm { command, back } => return confirm_key(screen, key, command, back),
        Dialog::Menu(menu) => return menu_key(screen, key, menu),
        Dialog::None => {}
    }
    if screen.filtering {
        filter_key(screen, key);
        return RunsOutcome::None;
    }
    match key.code {
        KeyCode::Esc => return back_out(screen),
        KeyCode::Char('q') if plain => return back_out(screen),
        KeyCode::Char('?') if plain => return RunsOutcome::Help,
        KeyCode::Char('n') if plain => return RunsOutcome::NewRun,
        KeyCode::Char(' ') if plain => screen.open_menu(),
        KeyCode::Char(key) if plain && DIRECT_KEYS.contains(&key) => return screen.direct(key),
        KeyCode::Enter if screen.full_log => {}
        KeyCode::Enter if screen.focus == Pane::Groups => screen.focus = Pane::Runs,
        KeyCode::Enter => screen.open_full_log(),
        KeyCode::Char('a') if plain => screen.toggle_show_all(),
        KeyCode::Char('/') if plain => {
            screen.close_full_log();
            screen.focus = Pane::Runs;
            screen.filtering = true;
        }
        KeyCode::Tab => screen.cycle_focus(false),
        KeyCode::BackTab => screen.cycle_focus(true),
        KeyCode::Down => screen.move_by(1),
        KeyCode::Up => screen.move_by(-1),
        KeyCode::Char('j') if plain => screen.move_by(1),
        KeyCode::Char('k') if plain => screen.move_by(-1),
        KeyCode::Char('n') if ctrl && !alt => screen.scroll_lower(1),
        KeyCode::Char('p') if ctrl && !alt => screen.scroll_lower(-1),
        KeyCode::PageDown => screen.page_lower(1),
        KeyCode::PageUp => screen.page_lower(-1),
        KeyCode::End => screen.follow(),
        KeyCode::Char('f') if plain => screen.follow(),
        KeyCode::Char('i') if plain => screen.toggle_lower(),
        _ => {}
    }
    RunsOutcome::None
}

/// Typing into the new-run box: Enter submits unless a submit is already
/// on its way, Tab completes, Ctrl+E hands the text to `$EDITOR` and Esc
/// drops the box.
fn new_run_key(screen: &mut RunsScreen, key: KeyEvent, mut new_run: NewRun) -> RunsOutcome {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        KeyCode::Esc => return RunsOutcome::None,
        KeyCode::Enter if !new_run.pending => screen.submit_new_run(&mut new_run),
        KeyCode::Tab => new_run.complete(),
        KeyCode::Char('e') if ctrl && !alt => {
            let text = new_run.text.clone();
            screen.dialog = Dialog::NewRun(new_run);
            return RunsOutcome::OpenEditor(text);
        }
        KeyCode::Backspace => new_run.backspace(),
        KeyCode::Delete => new_run.delete(),
        KeyCode::Left => new_run.left(),
        KeyCode::Right => new_run.right(),
        KeyCode::Home => new_run.cursor = 0,
        KeyCode::End => new_run.cursor = new_run.text.len(),
        KeyCode::Char(typed) if !ctrl && !alt => new_run.insert(typed.encode_utf8(&mut [0; 4])),
        _ => {}
    }
    screen.dialog = Dialog::NewRun(new_run);
    RunsOutcome::None
}

/// Esc or `q` with nothing over the panes: clears the filter, then leaves
/// the full log, then closes the screen.
fn back_out(screen: &mut RunsScreen) -> RunsOutcome {
    if !screen.filter.is_empty() {
        screen.edit_filter(String::clear);
    } else if screen.full_log {
        screen.close_full_log();
    } else {
        return RunsOutcome::Close;
    }
    RunsOutcome::None
}

fn menu_key(screen: &mut RunsScreen, key: KeyEvent, mut menu: Menu) -> RunsOutcome {
    let plain = !key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    let last = menu.commands.len().saturating_sub(1);
    match key.code {
        KeyCode::Esc => return RunsOutcome::None,
        KeyCode::Char('q') if plain => return RunsOutcome::None,
        KeyCode::Char('?') if plain => {
            screen.dialog = Dialog::Menu(menu);
            return RunsOutcome::Help;
        }
        KeyCode::Up => menu.selected = menu.selected.saturating_sub(1),
        KeyCode::Char('k') if plain => menu.selected = menu.selected.saturating_sub(1),
        KeyCode::Down => menu.selected = (menu.selected + 1).min(last),
        KeyCode::Char('j') if plain => menu.selected = (menu.selected + 1).min(last),
        KeyCode::Char('c') if plain => {
            return RunsOutcome::SetComposer(menu.chosen().composer_text());
        }
        KeyCode::Enter => {
            let command = menu.chosen().clone();
            return screen.choose(command, Some(menu));
        }
        KeyCode::Char(letter) if plain => {
            if let Some(command) = menu
                .commands
                .iter()
                .find(|command| command.key() == Some(letter))
                .cloned()
            {
                return screen.choose(command, Some(menu));
            }
        }
        _ => {}
    }
    screen.dialog = Dialog::Menu(menu);
    RunsOutcome::None
}

fn confirm_key(
    screen: &mut RunsScreen,
    key: KeyEvent,
    command: Command,
    back: Option<Menu>,
) -> RunsOutcome {
    let plain = !key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    match key.code {
        KeyCode::Char('y') if plain => return screen.carry_out(command),
        KeyCode::Char('c') if plain => return RunsOutcome::SetComposer(command.composer_text()),
        KeyCode::Esc => {}
        KeyCode::Char('n' | 'q') if plain => {}
        _ => {
            screen.dialog = Dialog::Confirm { command, back };
            return RunsOutcome::None;
        }
    }
    if let Some(menu) = back {
        screen.dialog = Dialog::Menu(menu);
    }
    RunsOutcome::None
}

/// Typing into the filter: letters edit it, the arrows move the highlight,
/// Enter keeps the filter and Esc clears it.
fn filter_key(screen: &mut RunsScreen, key: KeyEvent) {
    let plain = !key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    match key.code {
        KeyCode::Esc => {
            screen.filtering = false;
            screen.edit_filter(String::clear);
        }
        KeyCode::Enter => screen.filtering = false,
        KeyCode::Up => screen.move_by(-1),
        KeyCode::Down => screen.move_by(1),
        KeyCode::Backspace => screen.edit_filter(|filter| {
            filter.pop();
        }),
        KeyCode::Char(typed) if plain => screen.edit_filter(|filter| filter.push(typed)),
        _ => {}
    }
}
