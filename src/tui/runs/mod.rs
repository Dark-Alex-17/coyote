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

use crate::runs::actions::{ActionReport, RunsAction};
use crate::runs::format::strip_control;
use crate::runs::log::sanitize;
use crate::runs::model::{RunId, RunRecord, RunStatus, RunsSnapshot, finished_view};
use crate::tui::theme::Theme;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::cell::Cell;

/// How many finished runs each group lists; the rest are counted under the
/// table.
const FINISHED_SHOWN: usize = 5;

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
    #[cfg_attr(not(test), expect(dead_code))] // removed once the new-run box reports its submit
    Submitted(RunId),
    /// The open screen's poll could not reach the daemon; the runs are
    /// cleared and this says why.
    Unreachable(String),
}

/// What a key on the runs screen asks the app to do.
pub(super) enum RunsOutcome {
    None,
    Close,
    #[cfg_attr(not(test), expect(dead_code))] // removed once a runs key fills the composer
    SetComposer(String),
    #[cfg_attr(not(test), expect(dead_code))] // removed once the runs action keys perform
    Perform(RunsAction),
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

/// The screen's state, kept while it is closed: the latest snapshot also
/// feeds the footer.
#[derive(Default)]
pub(super) struct RunsScreen {
    snapshot: RunsSnapshot,
    open: bool,
    /// The selected group by name; None lists every group's runs.
    group: Option<String>,
    highlight: Option<RunId>,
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
                self.set_highlight(Some(id));
                self.refresh();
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

    /// `runs 3 ⠋ 1 ⏸` for the footer while any run is running, paused or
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
                (count > 0).then(|| format!("{count} {}", view::status_look(status, theme).0))
            })
            .collect();
        (!parts.is_empty()).then(|| format!("runs {}", parts.join(" ")))
    }

    pub(super) fn move_by(&mut self, delta: i32) {
        self.message = None;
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
        let from = if self.lower == LowerMode::Log && self.scroll.following {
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

    fn toggle_lower(&mut self) {
        self.lower = match self.lower {
            LowerMode::Log => LowerMode::Details,
            LowerMode::Details => LowerMode::Log,
        };
        self.scroll = LowerScroll::default();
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

    /// The selected group's runs in table order, and how many of its
    /// finished runs are left out. The table lists running and paused runs
    /// newest first, then the queue in its order, then the finished runs
    /// that ended last.
    fn rows(&self) -> (Vec<&RunRecord>, usize) {
        let view = finished_view(&self.snapshot.runs, FINISHED_SHOWN);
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
    /// gone falls back to every group, a run that is gone to the first row.
    fn settle(&mut self) {
        if self.group_index() == 0 {
            self.group = None;
        }
        let rows = self.rows().0;
        if !self
            .highlight
            .is_some_and(|id| rows.iter().any(|run| run.id == id))
        {
            self.set_highlight(rows.first().map(|run| run.id));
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

/// What `key` does on the runs screen.
pub(super) fn runs_key(screen: &mut RunsScreen, key: KeyEvent) -> RunsOutcome {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        KeyCode::Esc => return RunsOutcome::Close,
        KeyCode::Char('c') if ctrl => return RunsOutcome::Close,
        KeyCode::Char('r') if alt && !ctrl => return RunsOutcome::Close,
        KeyCode::Char('q') if !ctrl => return RunsOutcome::Close,
        KeyCode::Tab => screen.cycle_focus(false),
        KeyCode::BackTab => screen.cycle_focus(true),
        KeyCode::Down => screen.move_by(1),
        KeyCode::Up => screen.move_by(-1),
        KeyCode::Char('j') if !ctrl && !alt => screen.move_by(1),
        KeyCode::Char('k') if !ctrl && !alt => screen.move_by(-1),
        KeyCode::Char('n') if ctrl && !alt => screen.scroll_lower(1),
        KeyCode::Char('p') if ctrl && !alt => screen.scroll_lower(-1),
        KeyCode::PageDown => screen.page_lower(1),
        KeyCode::PageUp => screen.page_lower(-1),
        KeyCode::End => screen.follow(),
        KeyCode::Char('f') if !ctrl && !alt => screen.follow(),
        KeyCode::Char('i') if !ctrl && !alt => screen.toggle_lower(),
        _ => {}
    }
    RunsOutcome::None
}
