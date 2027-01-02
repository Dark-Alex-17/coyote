//! The mesh area: its tabs, the dialogs it opens over them and the actions
//! each offers. This module owns the dispatch to the tab or dialog open.

mod actions;
#[cfg(test)]
mod coverage_tests;
mod dialogs;
mod filters;
#[cfg(test)]
mod fixtures;
mod glyphs;
mod menu;
mod off;
#[cfg(test)]
mod overlay_tests;
mod status;
#[cfg(test)]
mod status_tests;
#[cfg(test)]
mod steer_tests;
mod tabs;
#[cfg(test)]
mod test_support;
mod tree;
#[cfg(test)]
mod usage_tests;
mod view;
mod views;
pub(crate) use view::online_count;

#[cfg(test)]
pub(crate) use view::{MeshVerbError, say_progress};

use super::kit::actions::{Action, ActionList, BoxedActionsView, command_line};
use super::kit::detail::{Banner, BannerKind, DetailPane};
use super::kit::dialog::{DialogAnswer, DialogView, TypedAnswer, TypedConfirmView};
use super::kit::form::{FormDialog, FormDialogView, FormEvent, FormState};
use super::kit::frame::HintLadder;
use super::kit::hub::{Hub, HubItem};
use super::kit::list::{Column, StyledRow};
use super::kit::tabs::{Tabs, tab_strip};
use super::run::{PopupJob, core_job, result_banner};
use super::{OpenOpts, PopupCx, PopupFocus, PopupKey, PopupOutcome, RunResult};
use crate::config::{AppState, RequestContext};
use crate::prompt::{PromptAnswer, PromptRequest};
use crate::repl::mesh::{CoreCx, ShareMatches, network_list_core, share_matches};
use crate::tui::fold::{fold, toggle, unfold};
use crate::tui::keys::PopupPane;
use crate::tui::notice_center::side_by_side;
use crate::tui::theme::Theme;
use crate::utils::create_abort_signal;
use actions::{ActionSpec, Target};
use dialogs::{Answer, Body, FlowStep, Modal, OpenModal};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use std::cell::RefCell;
use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::SystemTime;
use tabs::{Enter, MenuSpec, TabSpec};
use tree::{Segment, Tone, Tree};
use views::{Pick, draw_views};

pub(crate) use dialogs::answer::claims_line;
pub(crate) use tree::RowKey;
pub(crate) use view::{MeshView, Presence, Standing};

const TITLE: &str = "Mesh";
const COMMAND: &str = "/mesh";
const MOVE: &str = "↑↓ move"; // debris-exempt: the arrows are the keys
const ON_HINTS: HintLadder = &[
    &[
        "Tab next tab",
        MOVE,
        "v other view",
        "Space actions",
        "? keys",
        "Esc close",
    ],
    &["Tab next tab", "Space actions", "Esc close"],
];
const OFF_HINTS: HintLadder = &[
    &[
        "j join",
        "S settings",
        "p public nodes",
        "h health check",
        "Esc close",
    ],
    &["j join", "S settings", "p nodes", "h health", "Esc close"],
];
const DIALOG_HINTS: HintLadder = &[&["Enter choose", "Esc close"]];
const SCROLL: &str = "↑↓ scroll"; // debris-exempt: the arrows are the keys
/// The hint row while the reading pane has the keys and a section `d` opens.
const PANE_HINTS: HintLadder = &[
    &[SCROLL, "d details", "Esc back to the list"],
    &[SCROLL, "Esc back"],
];
const PLAIN_PANE_HINTS: HintLadder = &[&[SCROLL, "Esc back to the list"], &[SCROLL, "Esc back"]];
const STATUS_HINT: &str = "Alt+M = close mesh  ? = keys  Alt+A = notifications";
/// The tab strip's labels, each with the tab or view it opens on.
const STRIP: [(&str, Tab); 5] = [
    ("Inbox", Tab::Inbox),
    ("Requests", Tab::Requests),
    ("Contacts", Tab::Contacts),
    ("Files", Tab::Files),
    ("Me", Tab::Me),
];
const SEARCH_HINT: &str = "/ search";
/// Rows the views or a tab's heading take over the list: a row and a rule.
const HEADER_ROWS: u16 = 2;
const RULE: &str = "─"; // debris-exempt: the rule is drawn
/// The list's width beside the reading pane.
const LIST_COLUMNS: u16 = 55;
const BORDER: [&str; 6] = ["─", "│", "┌", "┐", "└", "┘"]; // debris-exempt: drawn glyphs
const CANCEL: &str = "Cancel";

pub(crate) struct Data {
    view: Box<MeshView>,
    /// When the view was read: what its rows' ages count back from.
    read_at: SystemTime,
    /// The app the view was read from, which a dialog asks a core's
    /// confirmation of as it opens and as its form changes; `None` in the
    /// tests that draw a made-up view.
    app: Option<Arc<AppState>>,
}

impl fmt::Debug for Data {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Data")
            .field("view", &self.view)
            .field("read_at", &self.read_at)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
impl Default for Data {
    fn default() -> Self {
        Self {
            view: Box::default(),
            read_at: SystemTime::UNIX_EPOCH,
            app: None,
        }
    }
}

impl Data {
    fn target<'a>(&'a self, key: Option<&'a RowKey>) -> Target<'a> {
        Target {
            key,
            view: &self.view,
            now: self.read_at,
        }
    }
}

/// How many of the files a share pattern reaches its pane names.
const MATCH_SAMPLE: usize = 3;

#[derive(Debug)]
pub(crate) struct Detail {
    matches: Result<ShareMatches, String>,
}

pub(crate) async fn load(ctx: &RequestContext) -> anyhow::Result<Data> {
    let mut view = view::load(&ctx.app).await?;
    // The context's value wins because `.mesh off` rewrites the in-memory config.
    view.enabled_in_config = ctx.mesh_enabled_in_config;
    if view.on {
        let abort = create_abort_signal();
        let cx = CoreCx {
            app: &ctx.app,
            abort: &abort,
            prompter: ctx.prompter.as_ref(),
        };
        (view.network, view.network_refusal) = view::network_of(network_list_core(&cx).await);
    }
    Ok(Data {
        view: Box::new(view),
        read_at: SystemTime::now(),
        app: Some(Arc::clone(&ctx.app)),
    })
}

/// Walks the share root for what the share pattern `key` reaches, which the view's
/// load leaves out so opening the area never walks the tree. A walk that fails is
/// kept as the reason, for the pane to say.
pub(crate) async fn load_detail(ctx: &RequestContext, key: &str) -> anyhow::Result<Detail> {
    let app = Arc::clone(&ctx.app);
    let pattern = key.to_string();
    let matches = tokio::task::spawn_blocking(move || share_matches(&app, &pattern, MATCH_SAMPLE))
        .await?
        .map_err(|err| format!("{err:#}"));
    Ok(Detail { matches })
}

/// The tab, or the view inside one, the area shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Tab {
    Inbox,
    Sent,
    Requests,
    Contacts,
    Files,
    Downloaded,
    Shares,
    Me,
    Steers,
}

pub(crate) struct State {
    /// What the last load read; `None` until the first one lands.
    view: Option<Data>,
    tabs: Tabs,
    tab: Tab,
    /// Boxed, like `hub`, to keep the pop-up enum's largest variant within
    /// clippy's size limit.
    modal: Option<Box<OpenModal>>,
    /// The dialog set aside under the open one: a form a core's question
    /// is asked over, drawn beneath it, or the form the ways forward from
    /// an untrusted session go back to.
    under: Option<Box<OpenModal>>,
    /// The core's confirmation the open dialog asks, which its closing answers.
    asked: Option<dialogs::confirm::Asked>,
    /// The command line of the core action the frame started last, which the
    /// confirmation its core asks names as doing the same. Kept only until
    /// that confirmation is asked or the action's result returns.
    run_line: Option<String>,
    /// The question the area was opened to answer, until the view it is
    /// looked up in is loaded.
    pending: Option<PopupFocus>,
    tree: Tree,
    folds: HashSet<RowKey>,
    /// Which of the shown tab's filters the list shows, by index.
    filter: usize,
    /// The tabs shown so far, whose first folds are in `folds` already.
    shown_tabs: HashSet<Tab>,
    /// Drawing takes `&self` and the hub keeps its selection as it draws.
    hub: Box<RefCell<Hub<RowKey>>>,
    /// The reading pane last drawn and its row, which the next frame's pane
    /// for that row opens and scrolls as it was.
    pane: Box<RefCell<Option<(RowKey, DetailPane)>>>,
    /// Whether the action menu is open.
    menu: bool,
    /// The action last chosen from the menu, until its result returns or
    /// its dialog closes.
    chosen: Option<menu::Chosen>,
    /// The last action's result, which the status line shows.
    banner: Option<Banner>,
    /// The status line's whole text, while it is open in a dialog.
    status_dialog: Option<Box<super::kit::dialog::Dialog>>,
    /// The actions of the dialog open, else of the tab, as of the last
    /// context the area was told of.
    actions: ActionList,
    /// A job's result dropped the match counts, so the next tick asks for
    /// the highlighted rule's again.
    recount: bool,
    /// A table that stands in for the tab's, so a test drives a
    /// table-sourced action through the keys.
    #[cfg(test)]
    test_actions: Option<&'static [ActionSpec]>,
    /// A spec that stands in for one tab's, so a test sees what the frame
    /// asks that tab for.
    #[cfg(test)]
    test_spec: Option<(Tab, &'static TabSpec)>,
}

impl State {
    pub(crate) fn new(opts: OpenOpts) -> Self {
        let tab = Tab::Inbox;
        let mut hub = Hub::new(
            TITLE,
            COMMAND,
            vec![Column::flex(""), Column::fit("")],
            tabs::spec(tab).list_columns,
        )
        .compact();
        if let Some(filter) = opts.filter {
            hub.set_query(filter);
        }
        Self {
            view: None,
            tabs: Tabs::new(STRIP.len()),
            tab,
            modal: None,
            under: None,
            asked: None,
            run_line: None,
            pending: None,
            tree: Tree::default(),
            folds: HashSet::new(),
            filter: 0,
            shown_tabs: HashSet::new(),
            hub: Box::new(RefCell::new(hub)),
            pane: Box::default(),
            menu: false,
            chosen: None,
            banner: None,
            status_dialog: None,
            actions: ActionList::default(),
            recount: false,
            #[cfg(test)]
            test_actions: None,
            #[cfg(test)]
            test_spec: None,
        }
    }

    /// The counts the last view's panes loaded carry over: what a pattern reaches
    /// does not depend on the rules a reload may have changed. A count that
    /// failed is dropped, so the pane asks for it again.
    pub(crate) fn set_data(&mut self, mut data: Data) {
        if let Some(before) = self.view.take() {
            data.view.share_matches = before.view.share_matches;
            data.view.share_matches.retain(|_, matches| matches.is_ok());
        }
        self.view = Some(data);
        self.rebuild();
        self.answer_pending();
    }

    /// Keeps what the share pattern `key` reaches, which the panes of its rules
    /// show from the next frame on.
    pub(crate) fn set_detail(&mut self, key: &str, detail: Detail) {
        if let Some(data) = &mut self.view {
            data.view
                .share_matches
                .insert(key.to_string(), detail.matches);
        }
    }

    pub(crate) fn on_key(&mut self, key: PopupKey, cx: &PopupCx) -> PopupOutcome {
        if self.modal.is_some() {
            return self.modal_key(key, cx);
        }
        let Some(data) = &self.view else {
            return match key {
                PopupKey::Esc => PopupOutcome::Close,
                _ => PopupOutcome::None,
            };
        };
        let on = data.view.on;
        if !on {
            if let Some(outcome) = self.status_key(key) {
                return outcome;
            }
            return match key {
                PopupKey::Act('j') => PopupOutcome::Leave(command_line(off::JOIN)),
                PopupKey::Act('h') => self.open_local_check(cx),
                PopupKey::Act('S') => {
                    self.open_settings_form(cx);
                    PopupOutcome::None
                }
                PopupKey::Act('p') => self.open_public_find(cx),
                PopupKey::Esc if self.clear_status() => PopupOutcome::None,
                PopupKey::Esc => PopupOutcome::Close,
                _ => PopupOutcome::None,
            };
        }
        if self.hub.get_mut().filtering() {
            self.hub.get_mut().on_key(key, cx.width);
            return PopupOutcome::None;
        }
        if let Some(outcome) = self.status_key(key) {
            return outcome;
        }
        let cleared = key == PopupKey::Esc && self.clear_status();
        let selected = self.selected();
        if let Some(outcome) = self.menu_key(key, cx) {
            return outcome;
        }
        match key {
            PopupKey::Tab | PopupKey::BackTab => self.switch_tab(key, cx),
            PopupKey::Esc | PopupKey::Left if self.hub.get_mut().detail_open() => {
                self.hub.get_mut().set_detail_open(false);
                PopupOutcome::None
            }
            // An Esc that clears a result leaves the area open for the next.
            PopupKey::Esc if cleared => PopupOutcome::None,
            PopupKey::Right if !self.hub.get_mut().detail_open() && self.row_pane().is_some() => {
                self.focus_pane(cx);
                PopupOutcome::None
            }
            PopupKey::Up | PopupKey::Down | PopupKey::PageUp | PopupKey::PageDown
                if self.hub.get_mut().detail_open() =>
            {
                if let Some((_, pane)) = self.pane.get_mut() {
                    pane.on_key(key);
                }
                PopupOutcome::None
            }
            PopupKey::Act('d') => {
                if let Some((shown, pane)) = self.pane.get_mut()
                    && self.hub.get_mut().selected() == Some(&*shown)
                {
                    pane.toggle();
                }
                PopupOutcome::None
            }
            PopupKey::Act('h') => {
                if let Some(parent) = selected.and_then(|at| fold(&self.tree, &mut self.folds, at))
                {
                    self.move_to(parent, cx);
                }
                PopupOutcome::None
            }
            PopupKey::Act('l') if selected.is_some_and(|at| self.tree.has_children(at)) => {
                if let Some(child) = selected.and_then(|at| unfold(&self.tree, &mut self.folds, at))
                {
                    self.move_to(child, cx);
                }
                PopupOutcome::None
            }
            PopupKey::Enter if selected.is_some_and(|at| self.tree.has_children(at)) => {
                if let Some(at) = selected {
                    toggle(&self.tree, &mut self.folds, at);
                }
                PopupOutcome::None
            }
            PopupKey::Enter => match self.on_enter() {
                Some(Enter::Modal(open)) => {
                    self.show_modal(open, cx);
                    PopupOutcome::None
                }
                Some(Enter::Run(core)) => {
                    self.focus_pane(cx);
                    self.clear_status();
                    PopupOutcome::Run(core_job(core))
                }
                None => {
                    self.focus_pane(cx);
                    PopupOutcome::None
                }
            },
            PopupKey::Act('c') => self.first_command(cx).map_or(PopupOutcome::None, |line| {
                PopupOutcome::ToComposer(command_line(&line))
            }),
            PopupKey::Act(c) => {
                let key = self.selected_key();
                let shows = self
                    .view
                    .as_ref()
                    .and_then(|data| (self.spec().shows)(&data.target(key.as_ref()), c));
                if let Some(tab) = shows {
                    return self.show_tab(tab, cx);
                }
                match self.pick_view(c) {
                    Some(Pick::Tab(tab)) => self.show_tab(tab, cx),
                    Some(Pick::Filter(at)) => {
                        self.show_filter(at, cx);
                        PopupOutcome::None
                    }
                    None => self.fire(c, cx),
                }
            }
            key => self.list_key(key, cx),
        }
    }

    pub(crate) fn on_context(&mut self, cx: &PopupCx) {
        let key = self.selected_key();
        let actions = match &self.view {
            Some(data) => {
                let target = data.target(key.as_ref());
                let name = row_name(&target);
                let menu = self.menu_spec();
                let specs = self.action_specs();
                specs
                    .iter()
                    .filter(|spec| menu.is_none_or(|menu| (menu.shown)(&target, spec, cx)))
                    .filter(|spec| !shadowed(specs, spec, &target, cx))
                    .map(|spec| Action {
                        rule_above: menu.is_some_and(|menu| (menu.rule_above)(spec)),
                        name: name.clone(),
                        ..spec.to_action(&target, cx)
                    })
                    .collect()
            }
            None => Vec::new(),
        };
        let mut actions = ActionList::new(actions);
        actions.keep_highlight(&self.actions);
        self.actions = actions;
    }

    pub(crate) fn on_tick(&mut self, cx: &PopupCx) -> PopupOutcome {
        if std::mem::take(&mut self.recount) {
            return self.detail_to_load();
        }
        match &self.view {
            Some(data) => (self.spec().on_tick)(&data.view, cx),
            None => PopupOutcome::None,
        }
    }

    /// A result that printed nothing and failed with nothing shows no status.
    /// The shown tab drops what the job may have made stale, and its panes
    /// count afresh when it says so. An open flow dialog is handed the
    /// result first and decides what the status line shows. A tab that
    /// opens its results shows a successful one whole in a dialog.
    pub(crate) fn on_result(&mut self, result: RunResult) {
        self.back_to_menu_if_cancelled();
        self.run_line = None;
        let after_result = self.spec().after_result;
        if let Some(data) = &mut self.view
            && after_result(&mut data.view)
        {
            self.recount = true;
        }
        let banner = match self.modal.as_mut().map(|open| &mut open.body) {
            Some(Body::Flow(flow)) => match flow.on_result(&result) {
                FlowStep::Stay | FlowStep::Run(_) => return,
                FlowStep::Close(_) => {
                    self.modal = None;
                    result_banner(&result)
                }
                FlowStep::Banner(banner) => {
                    self.modal = None;
                    Some(banner)
                }
            },
            _ => result_banner(&result),
        };
        let opens = self.spec().opens_result
            && banner
                .as_ref()
                .is_some_and(|banner| banner.kind == BannerKind::Ok);
        self.show_status(banner);
        if opens {
            self.open_status();
        }
    }

    /// Shows the warnings a core job raised on the screen's status line,
    /// where the user is looking, rather than in the transcript under it.
    pub(crate) fn on_warnings(&mut self, warnings: Vec<String>) -> Result<(), Vec<String>> {
        if !warnings.is_empty() {
            self.show_status(Some(Banner {
                kind: BannerKind::Warn,
                paragraphs: warnings,
            }));
        }
        Ok(())
    }

    pub(crate) fn pane(&self) -> PopupPane {
        if let Some(open) = &self.modal {
            // A token or a form is typed into fields, so its letters are
            // text, not keys.
            match &open.body {
                Body::Typed(_) | Body::Form(_) => PopupPane::Form,
                Body::Choice(_) => PopupPane::Dialog,
                Body::Flow(flow) => flow.pane(),
            }
        } else if self.status_dialog.is_some() {
            PopupPane::Dialog
        } else if self.view.as_ref().is_some_and(|data| !data.view.on) {
            PopupPane::Page
        } else if self.hub.borrow().filtering() {
            PopupPane::Filter
        } else if self.hub.borrow().detail_open() {
            PopupPane::Detail
        } else {
            PopupPane::List
        }
    }

    pub(crate) fn render(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let Some(data) = &self.view else {
            super::draw_loading(frame, area, theme);
            return;
        };
        let buf = frame.buffer_mut();
        let on = data.view.on;
        let tabs = strip(&data.view);
        let pane_keys = self.hub.borrow().detail_open();
        let hints = if !on {
            OFF_HINTS
        } else if !pane_keys {
            let key = self.selected_key();
            (self.spec().row_hints)(&data.target(key.as_ref())).unwrap_or(self.spec().hints)
        } else if self
            .row_pane()
            .is_some_and(|pane| pane.focused_section().is_some())
        {
            PANE_HINTS
        } else {
            PLAIN_PANE_HINTS
        };
        let views = self.tab.views();
        let heading = self.spec().header;
        let headed = views.is_some() || heading.is_some() || !self.filters().is_empty();
        let mut hub = self.hub.borrow_mut();
        hub.set_command(frame_state(&data.view));
        hub.set_rows(self.hub_rows(theme));
        hub.set_empty(self.spec().empty);
        hub.set_list_header(if headed { HEADER_ROWS } else { 0 });
        let chrome = |body: Rect, buf: &mut Buffer| {
            if body.is_empty() {
                return None;
            }
            // The tab strip and the panes span the frame's whole inner row.
            let inner = Rect {
                x: body.x - 1,
                width: body.width + 1,
                ..body
            };
            let mut below = tab_strip(inner, buf, &tabs, self.tabs.active(), theme);
            if let Some(banner) = &self.banner
                && below.height >= 2
            {
                below.height -= 1;
                let row = Rect {
                    y: below.bottom(),
                    height: 1,
                    ..below
                };
                status::draw_status(row, buf, banner, theme);
            }
            if !on {
                off::render(below, buf, data.view.enabled_in_config, theme);
                return None;
            }
            Some(below)
        };
        let mut shown = None;
        let drawn = hub.render_panes(area, buf, theme, hints, chrome, |key| {
            shown = key.cloned();
            let mut pane = key
                .and_then(|key| {
                    (self.spec().detail)(&data.target(Some(key)), &|tone| tone_style(tone, theme))
                })
                .unwrap_or_else(|| {
                    let title = key
                        .and_then(|key| self.tree.position(key))
                        .map_or(TITLE, |at| self.tree.row(at).text.as_str());
                    let pane = DetailPane::new(title);
                    if headed { pane.ruled() } else { pane }
                });
            if let Some((before_key, before)) = &*self.pane.borrow()
                && key == Some(before_key)
            {
                pane.resume_from(before);
            }
            pane.set_focused(pane_keys);
            (pane, None)
        });
        drop(hub);
        *self.pane.borrow_mut() = shown.zip(drawn.pane);
        if let Some(header) = drawn.list_header {
            match (views, heading) {
                (Some(views), _) => draw_views(header, buf, views, self.tab, theme),
                (None, Some(heading)) => draw_heading(header, buf, heading, theme),
                (None, None) => self.draw_filters(header, buf, theme),
            }
            draw_header_rule(header, drawn.detail, buf, !pane_keys, theme);
        }
        let body = drawn.body;
        accent_border(body, buf, theme);
        if self.menu {
            BoxedActionsView {
                actions: &self.actions,
                title: &self.menu_title(),
                theme,
            }
            .render(self.actions.boxed_area(body), buf);
        }
        if let Some(dialog) = &self.status_dialog {
            DialogView { dialog, theme }.render(area, buf);
        }
        let shown_under = self.under.as_deref().filter(|_| self.asked.is_some());
        for open in shown_under.into_iter().chain(self.modal.as_deref()) {
            match &open.body {
                Body::Choice(dialog) => DialogView { dialog, theme }.render(area, buf),
                Body::Typed(confirm) => TypedConfirmView { confirm, theme }.render(area, buf),
                Body::Form(dialog) => FormDialogView { dialog, theme }.render(area, buf),
                Body::Flow(flow) => flow.render(area, buf, theme),
            }
        }
    }

    pub(crate) fn hint(&self, _width: u16) -> &'static str {
        STATUS_HINT
    }

    /// Asks a confirmation the running core sends as a dialog over the
    /// mesh, while no other dialog is open or over a form, which it sets
    /// aside until it closes; any other question is handed back.
    pub(crate) fn take_question(
        &mut self,
        req: Box<PromptRequest>,
        reply: mpsc::Sender<PromptAnswer>,
    ) -> Result<(), (Box<PromptRequest>, mpsc::Sender<PromptAnswer>)> {
        let on = self.view.as_ref().is_some_and(|data| data.view.on);
        let over_form = self
            .modal
            .as_ref()
            .is_some_and(|open| matches!(open.body, Body::Form(_)));
        let asked = (on && (self.modal.is_none() || over_form))
            .then(|| dialogs::confirm::ask(&req, self.run_line.as_deref()))
            .flatten();
        let Some((open, ask)) = asked else {
            return Err((req, reply));
        };
        self.run_line = None;
        self.menu = false;
        if over_form {
            self.under = self.modal.take();
        }
        self.modal = Some(Box::new(open));
        self.asked = Some(dialogs::confirm::Asked::new(ask, reply));
        // The confirm dialog offers no actions, and with no context to hand
        // `on_context` this is the list it would build.
        self.actions = ActionList::default();
        Ok(())
    }

    fn hub_rows(&self, theme: &Theme) -> Vec<HubItem<RowKey>> {
        self.tree
            .visible(&self.folds)
            .map(|row| HubItem::Styled {
                key: row.key.clone(),
                row: StyledRow {
                    key: row.label.clone(),
                    cells: vec![
                        styled(&row.segments(self.folds.contains(&row.key)), theme),
                        styled(&row.tag, theme),
                    ],
                },
            })
            .collect()
    }

    fn rebuild(&mut self) {
        let list_columns = self.spec().list_columns;
        self.hub.get_mut().set_list_columns(list_columns);
        if let Some(data) = &self.view {
            self.tree = self
                .filtered_tree(data)
                .unwrap_or_else(|| tree::build(&data.view, self.spec(), data.read_at));
            if self.shown_tabs.insert(self.tab) {
                self.folds.extend(self.spec().folded.iter().cloned());
            }
        }
    }

    fn switch_tab(&mut self, key: PopupKey, cx: &PopupCx) -> PopupOutcome {
        if !self.tabs.on_key(key) {
            return PopupOutcome::None;
        }
        self.menu = false;
        self.show_tab(STRIP[self.tabs.active()].1, cx)
    }

    /// Shows `tab` from its first filter with the reading pane closed, and
    /// asks for the detail its highlighted row's pane waits on. The action
    /// menu stays as it was: `v` switches view under an open menu.
    fn show_tab(&mut self, tab: Tab, cx: &PopupCx) -> PopupOutcome {
        self.clear_status();
        self.tab = tab;
        self.filter = 0;
        self.hub.get_mut().set_detail_open(false);
        *self.pane.get_mut() = None;
        self.rebuild();
        self.on_context(cx);
        self.detail_to_load()
    }

    /// The highlighted row's place in the tree.
    fn selected(&self) -> Option<usize> {
        let hub = self.hub.borrow();
        self.tree.position(hub.selected()?)
    }

    fn selected_key(&self) -> Option<RowKey> {
        self.hub.borrow().selected().cloned()
    }

    fn move_to(&mut self, at: usize, cx: &PopupCx) {
        self.hub.get_mut().select(&self.tree.row(at).key);
        self.on_context(cx);
    }

    /// A key the list takes: a move, the filter or the reading pane; Esc
    /// the list has no use for closes the area. A move onto a row whose
    /// pane waits on a detail asks for it.
    fn list_key(&mut self, key: PopupKey, cx: &PopupCx) -> PopupOutcome {
        if self.hub.get_mut().on_key(key, cx.width) {
            self.on_context(cx);
            self.detail_to_load()
        } else if key == PopupKey::Esc {
            PopupOutcome::Close
        } else {
            PopupOutcome::None
        }
    }

    /// Asks for the detail the highlighted row's pane waits on, if any. Right
    /// after a switch of view the hub still holds the old view's row until it
    /// draws, and the first row is the one it will highlight.
    fn detail_to_load(&self) -> PopupOutcome {
        let Some(data) = &self.view else {
            return PopupOutcome::None;
        };
        let key = self
            .selected_key()
            .filter(|key| self.tree.position(key).is_some())
            .or_else(|| {
                self.tree
                    .visible(&self.folds)
                    .next()
                    .map(|row| row.key.clone())
            });
        (self.spec().detail_key)(&data.target(key.as_ref()))
            .map_or(PopupOutcome::None, PopupOutcome::LoadDetail)
    }

    fn spec(&self) -> &'static TabSpec {
        #[cfg(test)]
        if let Some((tab, spec)) = self.test_spec
            && tab == self.tab
        {
            return spec;
        }
        tabs::spec(self.tab)
    }

    /// How the shown tab draws its action menu, while no dialog's actions
    /// stand in for the tab's.
    fn menu_spec(&self) -> Option<&'static MenuSpec> {
        match self.modal {
            Some(_) => None,
            None => self.spec().menu.as_ref(),
        }
    }

    fn on_enter(&self) -> Option<Enter> {
        let key = self.selected_key();
        let data = self.view.as_ref()?;
        (self.spec().on_enter)(&data.target(key.as_ref()))
    }

    /// Gives the reading pane the keys: beside the list when the tab reads
    /// the row there, else in the list's place on a narrow screen.
    fn focus_pane(&mut self, cx: &PopupCx) {
        if !side_by_side(cx.width) {
            self.list_key(PopupKey::Enter, cx);
            return;
        }
        if self.row_pane().is_some() {
            self.hub.get_mut().set_detail_open(true);
        }
    }

    /// The tab's reading pane for the highlighted row, uncoloured.
    fn row_pane(&self) -> Option<DetailPane> {
        let key = self.selected_key();
        let target = self.view.as_ref()?.target(key.as_ref());
        (self.spec().detail)(&target, &|_| Style::new())
    }

    /// The command line of the first action in force that applies to the
    /// highlighted row.
    fn first_command(&self, cx: &PopupCx) -> Option<String> {
        let key = self.selected_key();
        let target = self.view.as_ref()?.target(key.as_ref());
        self.action_specs()
            .iter()
            .filter(|spec| (spec.applies)(&target, cx).is_ok())
            .find_map(|spec| (spec.command)(&target))
    }

    fn action_specs(&self) -> &'static [ActionSpec] {
        #[cfg(test)]
        if let (None, Some(specs)) = (&self.modal, self.test_actions) {
            return specs;
        }
        match &self.modal {
            Some(open) => (open.kind.spec().actions)(),
            None => (self.spec().actions)(),
        }
    }

    /// Runs the enabled action `c` names in the table in force.
    fn fire(&mut self, c: char, cx: &PopupCx) -> PopupOutcome {
        let Some(&Action { key, .. }) = self.actions.fire(PopupKey::Act(c)) else {
            return PopupOutcome::None;
        };
        self.choose_by_key(cx);
        let outcome = self.run_key(key, cx);
        self.keep_choice_if_taken(&outcome, cx);
        outcome
    }

    /// Runs the action shown under `key`: of the actions sharing it, the
    /// first that applies to the highlighted row.
    fn run_key(&mut self, key: &'static str, cx: &PopupCx) -> PopupOutcome {
        let row = self.selected_key();
        let applies = |spec: &&ActionSpec| {
            self.view
                .as_ref()
                .is_some_and(|data| (spec.applies)(&data.target(row.as_ref()), cx).is_ok())
        };
        let keyed = || self.action_specs().iter().filter(|spec| spec.key == key);
        let spec = keyed().find(applies).or_else(|| keyed().next());
        match spec {
            Some(spec) => self.run(spec, cx),
            None => PopupOutcome::None,
        }
    }

    /// What `spec` does: the dialog it opens, else its core as the one kind
    /// of job a mesh action runs, else its command line, asked about first
    /// when it cannot be undone and its core does not ask itself.
    fn run(&mut self, spec: &'static ActionSpec, cx: &PopupCx) -> PopupOutcome {
        // The grant form is built from the core's question, read with the
        // app, which a `Target` does not carry.
        if spec.verb == Some(crate::repl::mesh::Verb::SteeringGrant) {
            self.open_steer_grant(cx);
            return PopupOutcome::None;
        }
        let key = self.selected_key();
        let Some(data) = &self.view else {
            return PopupOutcome::None;
        };
        let target = data.target(key.as_ref());
        if let Some(open) = spec.opens {
            let open = open(&target);
            self.show_modal(open, cx);
            return PopupOutcome::None;
        }
        let command = (spec.command)(&target);
        let outcome = if let Some(core) = (spec.job)(&target) {
            self.run_line = command.as_deref().map(command_line);
            PopupOutcome::Run(core_job(self.watched(core)))
        } else if let Some(call) = (spec.call)(&target) {
            self.run_line = command.as_deref().map(command_line);
            PopupOutcome::Run(PopupJob::Call(call))
        } else if let Some(line) = &command {
            PopupOutcome::Leave(line.clone())
        } else {
            return PopupOutcome::None;
        };
        if spec.danger && !spec.core_confirms {
            let line = command.map(|line| command_line(&line));
            self.show_modal(dialogs::confirm::open(line, outcome), cx);
            return PopupOutcome::None;
        }
        if matches!(outcome, PopupOutcome::Run(_)) {
            self.menu = false;
            self.clear_status();
        }
        outcome
    }

    fn show_modal(&mut self, open: OpenModal, cx: &PopupCx) {
        self.clear_status();
        self.menu = false;
        self.modal = Some(Box::new(open));
        self.on_context(cx);
    }

    /// Routes `key` to the open dialog's body. A letter the options take no
    /// note of fires the dialog's action of that key; `c` asks the dialog
    /// for the highlighted option's command line, unless a core asked it.
    fn modal_key(&mut self, key: PopupKey, cx: &PopupCx) -> PopupOutcome {
        let app = self.view.as_ref().and_then(|data| data.app.clone());
        let Some(open) = self.modal.as_mut() else {
            return PopupOutcome::None;
        };
        let kind = open.kind;
        let row = open.row.as_deref().cloned();
        let answer = match &mut open.body {
            Body::Choice(dialog) => match dialog.on_key(key) {
                Some(DialogAnswer::Chose(i)) => Answer::Chose(i),
                Some(DialogAnswer::Dismissed) => Answer::Dismissed,
                None => {
                    let highlighted = dialog.highlighted();
                    return match key {
                        PopupKey::Act('c') if self.asked.is_none() => {
                            self.answered(kind, row, Answer::Command(highlighted), cx)
                        }
                        PopupKey::Act(c) => self.fire(c, cx),
                        _ => PopupOutcome::None,
                    };
                }
            },
            Body::Typed(confirm) => match confirm.on_key(key) {
                Some(TypedAnswer::Confirmed(token)) => Answer::Typed(token),
                Some(TypedAnswer::Dismissed) => Answer::Dismissed,
                None => return PopupOutcome::None,
            },
            Body::Form(form) => {
                let edits = kind.form_edits();
                if let Some(outcome) = edits.and_then(|edits| (edits.key)(form, key)) {
                    return outcome;
                }
                match form.state.on_key(key) {
                    FormEvent::Submit if form.state.submit() => Answer::Submitted(taken(form)),
                    FormEvent::Picked => Answer::Picked(taken(form)),
                    FormEvent::Unused if key == PopupKey::Esc => Answer::Dismissed,
                    FormEvent::Taken => {
                        if let (Some(edits), Some(app)) = (edits, &app) {
                            (edits.changed)(form, app);
                        }
                        return PopupOutcome::None;
                    }
                    FormEvent::Submit | FormEvent::Unused => return PopupOutcome::None,
                }
            }
            Body::Flow(flow) => {
                return match flow.on_key(key) {
                    FlowStep::Stay => PopupOutcome::None,
                    FlowStep::Run(outcome) => {
                        self.clear_status();
                        self.watched_run(outcome)
                    }
                    FlowStep::Close(outcome) => {
                        self.modal = None;
                        self.on_context(cx);
                        if matches!(outcome, PopupOutcome::None) {
                            self.back_to_menu_if_dismissed(cx);
                        } else {
                            self.keep_choice_if_taken(&outcome, cx);
                        }
                        if matches!(outcome, PopupOutcome::Run(_)) {
                            self.clear_status();
                        }
                        self.watched_run(outcome)
                    }
                    FlowStep::Banner(banner) => {
                        self.modal = None;
                        self.on_context(cx);
                        self.show_status(Some(banner));
                        PopupOutcome::None
                    }
                };
            }
        };
        let Some(open) = self.modal.take() else {
            return PopupOutcome::None;
        };
        self.on_context(cx);
        if let Some(asked) = self.asked.take() {
            let yes = matches!(answer, Answer::Chose(0) | Answer::Typed(_));
            asked.answer(&answer);
            if let Some(under) = self.under.take() {
                let under = *under;
                // A dialog that holds an outcome for a yes is done once the
                // question asked over it is answered yes.
                match (yes, under.on_yes) {
                    (true, Some(outcome)) => return outcome,
                    (_, on_yes) => self.show_modal(OpenModal { on_yes, ..under }, cx),
                }
            }
            return PopupOutcome::None;
        }
        let actions = (open.kind.spec().actions)();
        let dismissed = matches!(answer, Answer::Dismissed);
        let outcome = match (answer, open.on_yes) {
            (Answer::Chose(i), _) if i < actions.len() => self.run(&actions[i], cx),
            (Answer::Chose(0) | Answer::Typed(_), Some(outcome)) => {
                if matches!(outcome, PopupOutcome::Run(_)) {
                    self.clear_status();
                }
                outcome
            }
            (answer, _) => self.answered(open.kind, open.row.map(|row| *row), answer, cx),
        };
        if dismissed {
            self.back_to_menu_if_dismissed(cx);
        } else {
            self.keep_choice_if_taken(&outcome, cx);
        }
        outcome
    }

    /// What the dialog `kind` makes of `answer`: the outcome to hand on,
    /// the dialog it opens next and the one it sets aside under that. It
    /// acts on `row`, else on the highlighted row.
    fn answered(
        &mut self,
        kind: Modal,
        row: Option<RowKey>,
        answer: Answer,
        cx: &PopupCx,
    ) -> PopupOutcome {
        let key = row.or_else(|| self.selected_key());
        let aside = self.under.take();
        let Some(data) = &self.view else {
            return PopupOutcome::None;
        };
        let next = (kind.spec().on_answer)(answer, &data.target(key.as_ref()), aside);
        if let Some(open) = next.open {
            self.show_modal(open, cx);
        }
        self.under = next.aside;
        if matches!(next.outcome, PopupOutcome::Run(_)) {
            self.clear_status();
        }
        self.watched_run(next.outcome)
    }
}

/// Whether `spec` gives way to another of `specs` under the same key that
/// applies to the row when `spec` does not: one key may stand for different
/// actions on different rows, and the row is offered the one it takes.
fn shadowed(specs: &[ActionSpec], spec: &ActionSpec, target: &Target<'_>, cx: &PopupCx) -> bool {
    let applies = |spec: &ActionSpec| (spec.applies)(target, cx).is_ok();
    !applies(spec)
        && specs
            .iter()
            .any(|other| other.key == spec.key && applies(other))
}

/// The name a menu label's `{}` shows: the highlighted person's or
/// session's, as its row draws it.
fn row_name(target: &Target<'_>) -> Option<String> {
    match target.key? {
        RowKey::User { id, .. } => target
            .view
            .people
            .iter()
            .find(|person| person.id == *id)
            .map(|person| tree::printable(&person.name)),
        RowKey::Session(id) => target
            .view
            .session(id)
            .map(|(_, session)| tree::printable(&session.name)),
        _ => None,
    }
}

/// The form `form` held, an empty one left in its place until the dialog
/// that held it closes.
fn taken(form: &mut FormDialog) -> Box<FormDialog> {
    let empty = FormDialog::new(
        String::new(),
        String::new(),
        FormState::new(Vec::new()),
        &[],
    );
    Box::new(std::mem::replace(form, empty))
}

/// The strip's tabs with their badges: what is new or waits on the user.
fn strip(view: &MeshView) -> [(&'static str, usize); 5] {
    STRIP.map(|(label, tab)| (label, (tabs::spec(tab).badge)(view)))
}

/// Whether this session is on the mesh, and as which session, for the
/// frame's top right.
fn frame_state(view: &MeshView) -> String {
    match (&view.me.this, view.on) {
        (_, false) => "off".to_string(),
        (Some(this), true) => format!("on the mesh as {}", tree::printable(&this.name)),
        (None, true) => "on the mesh".to_string(),
    }
}

/// Draws `heading` faded on the top row of `header`, over the list, with
/// the filter's key at the right edge.
fn draw_heading(header: Rect, buf: &mut Buffer, heading: &str, theme: &Theme) {
    let right = header.right();
    let x = header.x + 1;
    let room = usize::from(right.saturating_sub(x));
    let end = buf.set_stringn(x, header.y, heading, room, theme.faded).0;
    let search_width = u16::try_from(SEARCH_HINT.len()).unwrap_or(u16::MAX);
    if let Some(search_x) = right.checked_sub(search_width)
        && search_x > end
    {
        buf.set_string(search_x, header.y, SEARCH_HINT, theme.faded);
    }
}

/// Draws a rule on the second row of `header` as far as the pane, in the
/// accent while the list has the keys. Beside a reading pane the rule
/// meets the pane's own rule across the gap past the divider.
fn draw_header_rule(
    header: Rect,
    detail: Option<Rect>,
    buf: &mut Buffer,
    list_keys: bool,
    theme: &Theme,
) {
    if header.height < 2 {
        return;
    }
    let y = header.y + 1;
    let style = if list_keys {
        theme.your_turn
    } else {
        theme.separator
    };
    // The rule takes in the column after the list too: the blank before the
    // divider beside a pane, the scroll bar's column on a narrow screen.
    let rule = RULE.repeat(usize::from(header.width) + 1);
    buf.set_string(header.x, y, rule, style);
    if let Some(detail) = detail
        && detail.x > 0
    {
        let pane_rule = buf[(detail.x, y)].clone();
        if pane_rule.symbol() == RULE {
            buf[(detail.x - 1, y)] = pane_rule;
        }
    }
}

/// Recolours the border lines of the frame around `body` in the accent,
/// leaving the title, the frame state and the hints drawn over it as they are.
fn accent_border(body: Rect, buf: &mut Buffer, theme: &Theme) {
    let Some(accent) = theme.your_turn.fg else {
        return;
    };
    if body.is_empty() {
        return;
    }
    // The frame draws its border one column and one row out from its
    // inner area, and pads the body one column in from that.
    let outer = Rect {
        x: body.x - 2,
        y: body.y - 1,
        width: body.width + 3,
        height: body.height + 2,
    };
    let rows = [outer.top(), outer.bottom() - 1];
    let columns = [outer.left(), outer.right() - 1];
    let edges = rows
        .into_iter()
        .flat_map(|y| (outer.left()..outer.right()).map(move |x| (x, y)))
        .chain(
            columns
                .into_iter()
                .flat_map(|x| (outer.top()..outer.bottom()).map(move |y| (x, y))),
        );
    for (x, y) in edges {
        let cell = &mut buf[(x, y)];
        if BORDER.contains(&cell.symbol()) {
            cell.set_fg(accent);
        }
    }
}

fn styled(segments: &[Segment], theme: &Theme) -> Line<'static> {
    Line::from(
        segments
            .iter()
            .map(|(text, tone)| Span::styled(text.clone(), tone_style(*tone, theme)))
            .collect::<Vec<_>>(),
    )
}

fn tone_style(tone: Tone, theme: &Theme) -> Style {
    match tone {
        Tone::Standing(standing) => match standing {
            Standing::Me => theme.your_turn,
            Standing::Trusted => theme.thread_completed,
            Standing::Known => theme.your_turn_soft,
            Standing::Untrusted => theme.faded,
            Standing::Blocked => theme.thread_failed,
        }
        .add_modifier(Modifier::BOLD),
        Tone::Presence(presence) => match presence {
            Presence::ThisSession => theme.your_turn,
            Presence::Online => theme.thread_completed,
            Presence::Quiet => theme.your_turn_soft,
            Presence::Left | Presence::Unheard => theme.faded,
        },
        Tone::Text => Style::new(),
        Tone::Name => Style::new().add_modifier(Modifier::BOLD),
        Tone::Faded => theme.faded,
        Tone::New => theme.thread_running,
        Tone::Kind => theme.your_turn,
        Tone::Attention => theme.thread_running.add_modifier(Modifier::BOLD),
        Tone::Envoy => theme.thread_completed,
        Tone::Danger => theme.thread_failed,
        Tone::Delegated => theme.your_turn.remove_modifier(Modifier::BOLD),
    }
}

#[cfg(test)]
mod tests {
    use super::super::kit::dialog::TypedConfirm;
    use super::super::{Popup, PopupData, PopupId};
    use super::tabs::Rows;
    use super::test_support::{CX, draw_state, loaded, open_on, press, select, state_of};
    use super::view::RequestKind;
    use super::*;
    use crate::config::{AppConfig, AppState, CommandPrefix, WorkingMode, paths};
    use crate::repl::mesh::{
        CoreOutcome, LOCAL_HEADING, OFF_LINE_LEAD, OFF_LINE_OFF, OFF_LINE_TAIL,
    };
    use crate::sandbox::SANDBOX_ENV_FLAG;
    use crate::testing::{EnvVarGuard, TestConfigDirGuard};
    use crate::tui::FooterInfo;
    use crate::tui::keys::OverlayKind;
    use crate::tui::tests::Harness;
    use crate::tui::tests::grid::{dark_truecolor_theme, token_grid};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serial_test::serial;
    use std::sync::Arc;

    fn harness_under(command_prefix: CommandPrefix) -> Harness {
        let config = Arc::new(AppConfig {
            highlight: false,
            save_shell_history: false,
            command_prefix,
            ..Default::default()
        });
        let mut harness = Harness::new(120, 36, config, FooterInfo::default());
        harness.app.control = Some(Arc::new(RequestContext::new(
            Arc::new(AppState::test_default()),
            WorkingMode::Repl,
        )));
        harness
    }

    #[test]
    fn a_bare_mesh_line_opens_the_area_and_esc_closes_it() {
        for (prefix, line) in [
            (CommandPrefix::Dot, ".mesh"),
            (CommandPrefix::Slash, "/mesh"),
        ] {
            let mut harness = harness_under(prefix);
            harness.app.set_composer_text(line);
            press(&mut harness, KeyCode::Enter);
            assert_eq!(harness.app.top_popup(), Some(PopupId::Mesh), "{line}");
            press(&mut harness, KeyCode::Esc);
            assert_eq!(harness.app.top_popup(), None, "{line}");
        }
    }

    #[test]
    fn the_loaded_area_draws_a_frame_titled_mesh() {
        let mut harness = Harness::with_control(120, 36);
        harness.app.open_popup(PopupId::Mesh, None);
        let Some(popup @ Popup::Mesh(_)) = harness.app.open_popup_mut(PopupId::Mesh) else {
            panic!("the mesh area is not open");
        };
        popup.set_data(PopupData::Mesh(Data::default()));
        let screen = harness.draw();
        let title = screen
            .lines()
            .find(|row| row.contains(&format!(" {TITLE} ")))
            .unwrap_or_else(|| panic!("no row carries the title:\n{screen}"));
        assert!(title.contains('┌'), "{title}");
        assert!(!screen.contains(super::super::LOADING), "{screen}");
    }

    #[test]
    fn only_the_mesh_area_reloads_on_a_mesh_notice() {
        use crate::config::notices::NoticeSource;
        let mesh = Popup::open(PopupId::Mesh, OpenOpts { filter: None });
        let tools = Popup::open(PopupId::Tools, OpenOpts { filter: None });
        assert!(mesh.reloads_on(NoticeSource::Message));
        assert!(!mesh.reloads_on(NoticeSource::Job));
        assert!(!tools.reloads_on(NoticeSource::Message));
    }

    #[test]
    fn a_tick_on_the_mesh_area_does_nothing_yet() {
        let mut state = State::new(OpenOpts { filter: None });
        let cx = PopupCx {
            width: 120,
            turn_running: false,
            run_in_flight: false,
        };
        let outcome = state.on_tick(&cx);
        assert!(matches!(outcome, PopupOutcome::None));
    }

    /// The whole terminal as a grid of colour tokens, drawn in the theme
    /// whose tokens are all told apart.
    fn token_screen(harness: &mut Harness, width: u16, height: u16) -> String {
        let theme = dark_truecolor_theme();
        harness.app.set_no_color(false);
        harness.app.set_theme(dark_truecolor_theme());
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| harness.app.render(frame)).unwrap();
        token_grid(terminal.backend().buffer(), &theme)
    }

    fn question_key(view: &MeshView) -> RowKey {
        view.requests
            .iter()
            .find(|request| matches!(request.kind, RequestKind::Question { .. }))
            .map(|request| RowKey::Request(request.key.clone()))
            .expect("the fixture asks a question")
    }

    fn shown_keys(state: &State) -> Vec<RowKey> {
        state
            .tree
            .visible(&state.folds)
            .map(|row| row.key.clone())
            .collect()
    }

    #[test]
    fn the_mesh_off_screen_snapshots() {
        for (width, height) in OFF_SIZES {
            let mut harness = open_on(width, height, off_view(false));
            insta::assert_snapshot!(format!("mesh_off_{width}x{height}"), harness.draw());
            insta::assert_snapshot!(
                format!("mesh_off_tokens_{width}x{height}"),
                token_screen(&mut harness, width, height)
            );
            let mut harness = open_on(width, height, off_view(true));
            insta::assert_snapshot!(format!("mesh_off_enabled_{width}x{height}"), harness.draw());
        }
    }

    #[test]
    fn the_narrow_inbox_list_snapshots() {
        let view = fixtures::view();
        let question = question_key(&view);
        for (width, height) in [(120, 36), (80, 24)] {
            let mut harness = open_on(width, height, view.clone());
            harness.draw();
            select(state_of(&mut harness), &question);
            insta::assert_snapshot!(
                format!("narrow_inbox_list_{width}x{height}"),
                harness.draw()
            );
            insta::assert_snapshot!(
                format!("narrow_inbox_list_tokens_{width}x{height}"),
                token_screen(&mut harness, width, height)
            );
        }
    }

    #[test]
    fn the_main_status_row_names_the_keys_while_the_area_is_open() {
        let state = loaded(fixtures::view());
        let hint = state.hint(120);
        for key in ["Alt+M", "?", "Alt+A"] {
            assert!(
                hint.split("  ").any(|entry| entry.starts_with(key)),
                "{hint}"
            );
        }
        let mut harness = open_on(120, 36, fixtures::view());
        let screen = harness.draw();
        assert!(screen.lines().any(|row| row.contains(hint)), "{screen}");
    }

    #[test]
    fn the_mesh_off_keys_join_and_close() {
        let mut state = loaded(fixtures::off());
        match state.on_key(PopupKey::Act('j'), &CX) {
            PopupOutcome::Leave(line) => assert_eq!(line, command_line(off::JOIN)),
            _ => panic!("j does not leave to join"),
        }
        assert!(matches!(
            state.on_key(PopupKey::Esc, &CX),
            PopupOutcome::Close
        ));
    }

    #[test]
    fn the_question_mark_opens_the_key_help_over_the_area() {
        let mut harness = open_on(120, 36, fixtures::view());
        press(&mut harness, KeyCode::Char('?'));
        assert!(matches!(
            harness.app.overlay_kind(),
            Some(OverlayKind::Help)
        ));
    }

    #[test]
    fn tab_walks_the_strip_and_v_switches_the_inbox_view() {
        let mut state = loaded(fixtures::view());
        let mut seen = vec![state.tab];
        for _ in 1..STRIP.len() {
            state.on_key(PopupKey::Tab, &CX);
            seen.push(state.tab);
        }
        assert_eq!(seen, STRIP.map(|(_, tab)| tab).to_vec());
        state.on_key(PopupKey::Tab, &CX);
        assert_eq!(state.tab, Tab::Inbox);
        state.on_key(PopupKey::Act('v'), &CX);
        assert_eq!(state.tab, Tab::Sent);
        assert!(
            shown_keys(&state)
                .iter()
                .any(|key| matches!(key, RowKey::Sent(_)))
        );
        state.on_key(PopupKey::Act('v'), &CX);
        assert_eq!(state.tab, Tab::Steers);
        state.on_key(PopupKey::Act('v'), &CX);
        assert_eq!(state.tab, Tab::Inbox);
    }

    #[test]
    fn v_keeps_the_strip_on_its_tab_and_tab_moves_on_from_there() {
        let mut state = loaded(fixtures::view());
        state.on_key(PopupKey::Act('v'), &CX);
        assert_eq!(state.tab, Tab::Sent);
        assert_eq!(STRIP[state.tabs.active()].1, Tab::Inbox);
        state.on_key(PopupKey::Tab, &CX);
        assert_eq!(state.tab, STRIP[1].1);
        assert_eq!(state.tabs.active(), 1);
    }

    #[test]
    fn no_action_table_claims_a_key_the_frame_keeps() {
        let tables = [
            (tabs::inbox::actions(), true),
            (tabs::sent::actions(), true),
            (tabs::requests::actions(), true),
            (tabs::contacts::actions(), false),
            (tabs::files::actions(), true),
            (tabs::shares::actions(), true),
            (tabs::me::actions(), false),
            (dialogs::answer::actions(), true),
            (dialogs::compose::actions(), true),
            (dialogs::confirm::actions(), true),
        ];
        for (table, keeps_v) in tables {
            for spec in table {
                assert!(
                    !["h", "c", "j"].contains(&spec.key),
                    "{} is the frame's key",
                    spec.key
                );
                assert!(!keeps_v || spec.key != "v", "v switches this view");
            }
        }
    }

    #[test]
    fn v_switches_the_view_only_on_a_tab_that_has_another() {
        for tab in TABS {
            let mut state = loaded(fixtures::view());
            state.tab = tab;
            state.rebuild();
            state.on_key(PopupKey::Act('v'), &CX);
            assert_eq!(state.tab == tab, tab.views().is_none(), "{tab:?}");
        }
    }

    #[test]
    fn h_and_l_and_enter_fold_the_highlighted_group() {
        let mut state = loaded(fixtures::view());
        let group = RowKey::Group(Standing::Trusted);
        select(&mut state, &group);
        let open = shown_keys(&state).len();
        state.on_key(PopupKey::Act('h'), &CX);
        let folded = shown_keys(&state).len();
        assert!(folded < open);
        state.on_key(PopupKey::Act('l'), &CX);
        assert_eq!(shown_keys(&state).len(), open);
        state.on_key(PopupKey::Enter, &CX);
        assert_eq!(shown_keys(&state).len(), folded);
        state.on_key(PopupKey::Enter, &CX);
        assert_eq!(shown_keys(&state).len(), open);
    }

    #[test]
    fn up_and_down_move_the_highlight() {
        let mut state = loaded(fixtures::view());
        draw_state(&state);
        let first = state.hub.get_mut().selected().cloned();
        state.on_key(PopupKey::Down, &CX);
        let second = state.hub.get_mut().selected().cloned();
        assert_ne!(first, second);
        state.on_key(PopupKey::Up, &CX);
        assert_eq!(state.hub.get_mut().selected().cloned(), first);
    }

    #[test]
    fn space_opens_and_closes_the_action_menu() {
        let mut state = loaded(fixtures::view());
        state.on_key(PopupKey::Space, &CX);
        assert!(state.menu);
        assert!(matches!(
            state.on_key(PopupKey::Esc, &CX),
            PopupOutcome::None
        ));
        assert!(!state.menu);
        assert!(matches!(
            state.on_key(PopupKey::Esc, &CX),
            PopupOutcome::Close
        ));
    }

    #[test]
    fn enter_on_a_question_opens_the_answer_dialog_and_esc_dismisses_it() {
        let view = fixtures::view();
        let question = question_key(&view);
        let mut state = loaded(view);
        state.on_key(PopupKey::Tab, &CX);
        assert_eq!(state.tab, Tab::Requests);
        select(&mut state, &question);
        state.on_key(PopupKey::Enter, &CX);
        assert_eq!(
            state.modal.as_ref().map(|open| open.kind),
            Some(Modal::Answer)
        );
        assert_eq!(state.pane(), PopupPane::Dialog);
        state.on_key(PopupKey::Esc, &CX);
        assert!(state.modal.is_none());
    }

    static RUNS_A_CORE: ActionSpec = ActionSpec {
        verb: None,
        key: "x",
        label: "run",
        applies: |_, _| Ok(()),
        command: |_| Some(".mesh status".to_string()),
        opens: None,
        job: |_| {
            Some(Box::new(|_| {
                Box::pin(async {
                    Ok(CoreOutcome {
                        text: "Done.".into(),
                        warnings: Vec::new(),
                    })
                })
            }))
        },
        danger: false,
        core_confirms: false,
        call: |_| None,
    };

    static LEAVES: ActionSpec = ActionSpec {
        verb: None,
        key: "o",
        label: "leave",
        applies: |_, _| Ok(()),
        command: |_| Some(".mesh off".to_string()),
        opens: None,
        job: |_| None,
        danger: true,
        core_confirms: false,
        call: |_| None,
    };

    #[test]
    fn an_action_runs_its_core_as_a_core_job() {
        let mut state = loaded(fixtures::view());
        let outcome = state.run(&RUNS_A_CORE, &CX);
        assert!(matches!(
            outcome,
            PopupOutcome::Run(super::super::run::PopupJob::Core(_))
        ));
    }

    #[test]
    fn a_dangerous_action_asks_first_and_runs_on_yes() {
        let mut state = loaded(fixtures::view());
        assert!(matches!(state.run(&LEAVES, &CX), PopupOutcome::None));
        assert_eq!(
            state.modal.as_ref().map(|open| open.kind),
            Some(Modal::Confirm)
        );
        state.on_key(PopupKey::Up, &CX);
        match state.on_key(PopupKey::Enter, &CX) {
            PopupOutcome::Leave(line) => assert_eq!(line, ".mesh off"),
            _ => panic!("yes does not run the action"),
        }
        assert!(state.modal.is_none());
    }

    #[test]
    fn a_dangerous_action_runs_nothing_on_an_enter_straight_after_it_asks() {
        let mut state = loaded(fixtures::view());
        assert!(matches!(state.run(&LEAVES, &CX), PopupOutcome::None));
        assert!(matches!(
            state.on_key(PopupKey::Enter, &CX),
            PopupOutcome::None
        ));
        assert!(state.modal.is_none());
    }

    #[test]
    fn a_result_with_nothing_printed_shows_no_banner() {
        let mut state = loaded(fixtures::view());
        state.on_result(RunResult {
            output: String::new(),
            error: None,
            cancelled: false,
        });
        assert!(state.banner.is_none());
        state.on_result(RunResult {
            output: String::new(),
            error: Some("refused".to_string()),
            cancelled: false,
        });
        assert!(matches!(
            state.banner.as_ref().map(|banner| banner.kind),
            Some(BannerKind::Error)
        ));
    }

    #[test]
    fn core_warnings_show_as_a_warn_banner() {
        let mut state = loaded(fixtures::view());
        assert_eq!(
            state.on_warnings(vec!["check the link".to_string()]),
            Ok(())
        );
        let banner = state.banner.as_ref().expect("a banner");
        assert!(matches!(banner.kind, BannerKind::Warn));
        assert_eq!(banner.paragraphs, vec!["check the link".to_string()]);
    }

    #[test]
    fn escape_sequences_in_peer_text_never_reach_the_terminal() {
        let mut view = fixtures::view();
        let injected = "\u{1b}[2J\u{1b}]0;owned\u{7}hi\u{9b}31m";
        for received in &mut view.received {
            received.text = injected.to_string();
        }
        let mut harness = open_on(120, 36, view);
        let screen = harness.draw();
        assert!(!screen.contains('\u{1b}'), "{screen:?}");
        assert!(!screen.contains('\u{9b}'), "{screen:?}");
        assert!(!screen.contains('\u{7}'), "{screen:?}");
    }

    fn press_with(harness: &mut Harness, code: KeyCode, modifiers: KeyModifiers) {
        harness.app.handle_key(KeyEvent::new(code, modifiers));
    }

    fn highlighted(state: &mut State) -> Option<RowKey> {
        draw_state(state);
        state.hub.get_mut().selected().cloned()
    }

    fn received(id: &str) -> RowKey {
        RowKey::Received(view::MessageId::new(id))
    }

    /// The first word of each hint on any rung of `ladder`: the key it names.
    pub(super) fn hint_keys(ladder: HintLadder) -> Vec<&'static str> {
        let mut keys = Vec::new();
        for hint in ladder.iter().flat_map(|rung| rung.iter()) {
            let key = hint.split(' ').next().unwrap_or_default();
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        keys
    }

    fn with_table(mut state: State, table: &'static [ActionSpec]) -> State {
        state.test_actions = Some(table);
        state.on_context(&CX);
        state
    }

    #[test]
    fn h_on_a_leaf_or_a_folded_row_climbs_to_its_parent() {
        let mut state = loaded(fixtures::view());
        let session = RowKey::Session(fixtures::session_id("ephemeris"));
        select(&mut state, &received("m-ci"));
        state.on_key(PopupKey::Act('h'), &CX);
        assert_eq!(highlighted(&mut state), Some(session.clone()));
        state.on_key(PopupKey::Act('h'), &CX);
        assert!(state.folds.contains(&session));
        assert_eq!(highlighted(&mut state), Some(session));
        state.on_key(PopupKey::Act('h'), &CX);
        assert!(matches!(
            highlighted(&mut state),
            Some(RowKey::User {
                standing: Standing::Trusted,
                ..
            })
        ));
    }

    #[test]
    fn l_on_an_open_group_descends_to_its_first_child() {
        let mut state = loaded(fixtures::view());
        let group = RowKey::Group(Standing::Trusted);
        select(&mut state, &group);
        state.on_key(PopupKey::Act('h'), &CX);
        state.on_key(PopupKey::Act('l'), &CX);
        assert_eq!(highlighted(&mut state), Some(group.clone()));
        state.on_key(PopupKey::Act('l'), &CX);
        let at = state.tree.position(&group).unwrap();
        assert_eq!(
            highlighted(&mut state),
            Some(state.tree.row(at + 1).key.clone())
        );
        let leaf = received("m-ci");
        select(&mut state, &leaf);
        state.on_key(PopupKey::Act('l'), &CX);
        assert_eq!(highlighted(&mut state), Some(leaf));
    }

    static LEAVES_ON_L: ActionSpec = ActionSpec {
        verb: None,
        key: "l",
        label: "leave",
        applies: |_, _| Ok(()),
        command: |_| Some(".mesh off".to_string()),
        job: |_| None,
        danger: true,
        core_confirms: false,
        call: |_| None,
        opens: None,
    };

    #[test]
    fn l_on_a_row_with_children_unfolds_it_rather_than_firing_the_tabs_l() {
        let mut state = with_table(loaded(fixtures::view()), std::slice::from_ref(&LEAVES_ON_L));
        let group = RowKey::Group(Standing::Trusted);
        select(&mut state, &group);
        state.on_key(PopupKey::Act('h'), &CX);
        assert!(matches!(
            state.on_key(PopupKey::Act('l'), &CX),
            PopupOutcome::None
        ));
        assert!(!state.folds.contains(&group));
        assert!(state.modal.is_none());
        assert_eq!(highlighted(&mut state), Some(group));
    }

    #[test]
    fn l_on_a_row_without_children_fires_the_tabs_l() {
        let mut state = with_table(loaded(fixtures::view()), std::slice::from_ref(&LEAVES_ON_L));
        select(&mut state, &received("m-ci"));
        assert!(matches!(
            state.on_key(PopupKey::Act('l'), &CX),
            PopupOutcome::None
        ));
        assert_eq!(
            state.modal.as_ref().map(|open| open.kind),
            Some(Modal::Confirm)
        );
        state.on_key(PopupKey::Up, &CX);
        match state.on_key(PopupKey::Enter, &CX) {
            PopupOutcome::Leave(line) => assert_eq!(line, ".mesh off"),
            _ => panic!("yes does not run the l action"),
        }
    }

    #[test]
    fn c_puts_the_highlighted_actions_command_in_the_composer() {
        let mut state = with_table(loaded(fixtures::view()), std::slice::from_ref(&RUNS_A_CORE));
        let view = fixtures::view();
        let none = Target {
            key: None,
            view: &view,
            now: fixtures::now(),
        };
        let expected = (RUNS_A_CORE.command)(&none).map(|line| command_line(&line));
        match state.on_key(PopupKey::Act('c'), &CX) {
            PopupOutcome::ToComposer(line) => assert_eq!(Some(line), expected),
            _ => panic!("c does not fill the composer"),
        }
    }

    #[test]
    fn a_table_action_runs_from_its_key() {
        let mut state = with_table(loaded(fixtures::view()), std::slice::from_ref(&RUNS_A_CORE));
        let key = RUNS_A_CORE.key.chars().next().unwrap();
        assert!(matches!(
            state.on_key(PopupKey::Act(key), &CX),
            PopupOutcome::Run(super::super::run::PopupJob::Core(_))
        ));
    }

    const TABS: [Tab; 9] = [
        Tab::Inbox,
        Tab::Sent,
        Tab::Requests,
        Tab::Contacts,
        Tab::Files,
        Tab::Downloaded,
        Tab::Shares,
        Tab::Me,
        Tab::Steers,
    ];

    const PROBE_TITLE: &str = "drawn by the probe";

    /// A spec whose every answer the frame can be seen to use.
    static PROBE: TabSpec = TabSpec {
        actions: || std::slice::from_ref(&RUNS_A_CORE),
        rows: Rows::Tree(|view, now| tree::build(view, tabs::spec(Tab::Inbox), now)),
        hints: ON_HINTS,
        detail: |_, _| Some(DetailPane::new(PROBE_TITLE)),
        detail_key: |_| None,
        on_enter: |target| {
            (target.now == fixtures::now()).then(|| Enter::Modal(dialogs::compose::open(target)))
        },
        on_tick: |_, _| PopupOutcome::Close,
        menu: None,
        header: None,
        folded: &[],
        list_columns: LIST_COLUMNS,
        ..TabSpec::EMPTY
    };

    #[test]
    fn the_frame_asks_the_shown_tabs_spec_for_actions_detail_enter_and_tick() {
        for tab in TABS {
            let mut harness = open_on(120, 36, fixtures::view());
            let state = state_of(&mut harness);
            state.test_spec = Some((tab, &PROBE));
            state.tab = tab;
            state.rebuild();
            state.on_context(&CX);
            let key = RUNS_A_CORE.key.chars().next().unwrap();
            assert!(state.actions.fire(PopupKey::Act(key)).is_some(), "{tab:?}");
            assert!(matches!(state.on_tick(&CX), PopupOutcome::Close), "{tab:?}");
            let leaf = shown_keys(state)
                .into_iter()
                .find(|key| !state.tree.has_children(state.tree.position(key).unwrap()))
                .expect("the probe lists items");
            select(state, &leaf);
            let screen = harness.draw();
            assert!(screen.contains(PROBE_TITLE), "{tab:?}:\n{screen}");
            let state = state_of(&mut harness);
            state.on_key(PopupKey::Enter, &CX);
            assert_eq!(
                state.modal.as_ref().map(|open| open.kind),
                Some(Modal::Compose),
                "{tab:?}"
            );
        }
    }

    static NO_ROWS: TabSpec = TabSpec {
        rows: Rows::Tree(|_, _| Tree::default()),
        ..TabSpec::EMPTY
    };

    const WAITED: &str = "the detail the row waits on";

    /// Contacts as the strip shows it, with every row's pane waiting on a
    /// detail, which no tab the strip lands on does.
    static WAITS_ON_A_DETAIL: TabSpec = TabSpec {
        rows: Rows::Tree(|view, now| tree::build(view, tabs::spec(Tab::Contacts), now)),
        detail_key: |target| target.key.map(|_| WAITED.to_string()),
        ..TabSpec::EMPTY
    };

    fn open_pane(state: &mut State) {
        state.on_key(PopupKey::Right, &CX);
        draw_state(state);
        assert!(state.hub.get_mut().detail_open());
        assert!(state.pane.get_mut().is_some());
    }

    fn assert_reset(state: &mut State) {
        assert_eq!(state.filter, 0);
        assert!(!state.hub.get_mut().detail_open());
        assert!(state.pane.get_mut().is_none());
    }

    #[test]
    fn the_strip_shows_another_tab_reset_and_asks_for_its_rows_detail() {
        let mut state = loaded(fixtures::view());
        state.on_key(PopupKey::Tab, &CX);
        assert_eq!(state.tab, Tab::Requests);
        state.on_key(PopupKey::Act('2'), &CX);
        assert_eq!(state.filter, 1);
        let request = shown_keys(&state)
            .into_iter()
            .find(|key| matches!(key, RowKey::Request(_)))
            .expect("the filter leaves a request");
        select(&mut state, &request);
        open_pane(&mut state);
        state.test_spec = Some((Tab::Contacts, &WAITS_ON_A_DETAIL));
        assert!(matches!(
            state.on_key(PopupKey::Tab, &CX),
            PopupOutcome::LoadDetail(key) if key == WAITED
        ));
        assert_eq!(state.tab, Tab::Contacts);
        assert_reset(&mut state);
    }

    #[test]
    fn v_shows_the_other_view_reset_and_asks_for_its_rows_detail() {
        let mut state = loaded(fixtures::view_with(fixtures::with_downloads));
        for _ in 0..3 {
            state.on_key(PopupKey::Tab, &CX);
        }
        state.on_key(PopupKey::Act('v'), &CX);
        assert_eq!(state.tab, Tab::Downloaded);
        let file = shown_keys(&state)
            .into_iter()
            .find(|key| matches!(key, RowKey::Downloaded(_)))
            .expect("the view holds a download");
        select(&mut state, &file);
        open_pane(&mut state);
        // No view behind `v` offers filters, so the stale one is set by hand.
        state.filter = 1;
        assert!(matches!(
            state.on_key(PopupKey::Act('v'), &CX),
            PopupOutcome::LoadDetail(key) if key == "docs/**"
        ));
        assert_eq!(state.tab, Tab::Shares);
        assert_reset(&mut state);
    }

    #[test]
    fn a_tab_that_builds_its_whole_tree_shows_that_tree() {
        for tab in TABS {
            let mut state = loaded(fixtures::steer_view());
            state.tab = tab;
            state.rebuild();
            assert!(!shown_keys(&state).is_empty(), "{tab:?}");
            state.test_spec = Some((tab, &NO_ROWS));
            state.rebuild();
            assert!(shown_keys(&state).is_empty(), "{tab:?}");
        }
    }

    static MARKS_READ: ActionSpec = ActionSpec {
        verb: None,
        key: "z",
        label: "mark read",
        applies: |target, _| match target.key {
            Some(RowKey::Received(id))
                if target
                    .view
                    .received(id)
                    .is_some_and(|received| received.new) =>
            {
                Ok(())
            }
            _ => Err("nothing new here"),
        },
        command: |_| Some(".mesh messaging inbox".to_string()),
        opens: None,
        job: |_| None,
        danger: false,
        core_confirms: false,
        call: |_| None,
    };

    #[test]
    fn an_action_is_enabled_by_what_the_view_holds_for_the_highlighted_row() {
        for new in [true, false] {
            let view = fixtures::view_with(|view| {
                for received in &mut view.received {
                    received.new = new;
                }
            });
            let mut state = with_table(loaded(view), std::slice::from_ref(&MARKS_READ));
            select(&mut state, &received("m-ci"));
            let outcome = state.on_key(PopupKey::Act('z'), &CX);
            assert_eq!(matches!(outcome, PopupOutcome::Leave(_)), new, "{new}");
        }
    }

    static ASKS_IN_ITS_CORE: ActionSpec = ActionSpec {
        verb: None,
        key: "f",
        label: "forget",
        applies: |_, _| Ok(()),
        command: |_| Some(".mesh access forget ab12cd34".to_string()),
        opens: None,
        job: |_| {
            Some(Box::new(|_| {
                Box::pin(async {
                    Ok(CoreOutcome {
                        text: "Done.".into(),
                        warnings: Vec::new(),
                    })
                })
            }))
        },
        danger: true,
        core_confirms: true,
        call: |_| None,
    };

    #[test]
    fn a_dangerous_action_whose_core_asks_runs_without_the_frames_yes_or_no() {
        let mut state = with_table(
            loaded(fixtures::view()),
            std::slice::from_ref(&ASKS_IN_ITS_CORE),
        );
        assert!(matches!(
            state.on_key(PopupKey::Act('f'), &CX),
            PopupOutcome::Run(super::super::run::PopupJob::Core(_))
        ));
        assert!(state.modal.is_none());
    }

    #[test]
    fn a_typed_confirmation_takes_enter_only_once_the_token_matches() {
        let mut state = loaded(fixtures::view());
        let confirm = TypedConfirm::new(Modal::Confirm.title(), Vec::new(), "forget", DIALOG_HINTS);
        state.show_modal(
            OpenModal {
                kind: Modal::Confirm,
                body: Body::Typed(Box::new(confirm)),
                on_yes: Some(PopupOutcome::Leave(".mesh off".to_string())),
                row: None,
            },
            &CX,
        );
        assert_eq!(state.pane(), PopupPane::Form);
        for c in "forg".chars() {
            state.on_key(PopupKey::Act(c), &CX);
        }
        draw_state(&state);
        assert!(matches!(
            state.on_key(PopupKey::Enter, &CX),
            PopupOutcome::None
        ));
        assert!(state.modal.is_some());
        for c in "et".chars() {
            state.on_key(PopupKey::Act(c), &CX);
        }
        match state.on_key(PopupKey::Enter, &CX) {
            PopupOutcome::Leave(line) => assert_eq!(line, ".mesh off"),
            _ => panic!("the typed token does not confirm"),
        }
        assert!(state.modal.is_none());
    }

    #[test]
    fn page_keys_move_the_highlight_a_page() {
        let mut state = loaded(fixtures::view());
        let first = highlighted(&mut state);
        state.on_key(PopupKey::PageDown, &CX);
        assert_ne!(highlighted(&mut state), first);
        state.on_key(PopupKey::PageUp, &CX);
        assert_eq!(highlighted(&mut state), first);
    }

    #[test]
    fn left_and_r_leave_a_wide_area_as_it_was_and_right_reads_the_row() {
        let mut state = loaded(fixtures::view());
        select(&mut state, &received("m-ci"));
        let row = highlighted(&mut state);
        for key in [PopupKey::Left, PopupKey::Act('r')] {
            assert!(matches!(state.on_key(key, &CX), PopupOutcome::None));
            assert_eq!(state.tab, Tab::Inbox);
            assert_eq!(state.pane(), PopupPane::List);
            assert!(state.modal.is_none());
            assert_eq!(highlighted(&mut state), row);
        }
        assert!(matches!(
            state.on_key(PopupKey::Right, &CX),
            PopupOutcome::None
        ));
        assert_eq!(state.pane(), PopupPane::Detail);
        assert_eq!(highlighted(&mut state), row);
        state.on_key(PopupKey::Left, &CX);
        assert_eq!(state.pane(), PopupPane::List);
    }

    #[test]
    fn back_tab_walks_the_strip_backwards() {
        let mut state = loaded(fixtures::view());
        state.on_key(PopupKey::BackTab, &CX);
        assert_eq!(state.tab, STRIP[STRIP.len() - 1].1);
        state.on_key(PopupKey::Tab, &CX);
        assert_eq!(state.tab, Tab::Inbox);
    }

    #[test]
    fn alt_m_closes_the_area() {
        let mut harness = open_on(120, 36, fixtures::view());
        harness.draw();
        press_with(&mut harness, KeyCode::Char('m'), KeyModifiers::ALT);
        assert_eq!(harness.app.top_popup(), None);
    }

    /// Each key the on-mesh hints name, pressed as the user would.
    #[test]
    fn every_key_the_on_hints_name_does_what_it_says() {
        for key in hint_keys(ON_HINTS) {
            let mut harness = open_on(120, 36, fixtures::view());
            harness.draw();
            let first = state_of(&mut harness).hub.get_mut().selected().cloned();
            match key {
                "Tab" => {
                    press(&mut harness, KeyCode::Tab);
                    assert_ne!(state_of(&mut harness).tab, Tab::Inbox);
                }
                "v" => {
                    press(&mut harness, KeyCode::Char('v'));
                    assert_eq!(state_of(&mut harness).tab, Tab::Sent);
                }
                "Space" => {
                    press(&mut harness, KeyCode::Char(' '));
                    assert!(state_of(&mut harness).menu);
                }
                "?" => {
                    press(&mut harness, KeyCode::Char('?'));
                    assert!(matches!(
                        harness.app.overlay_kind(),
                        Some(OverlayKind::Help)
                    ));
                }
                "Esc" => {
                    press(&mut harness, KeyCode::Esc);
                    assert_eq!(harness.app.top_popup(), None);
                }
                _ if MOVE.starts_with(key) => {
                    press(&mut harness, KeyCode::Down);
                    harness.draw();
                    assert_ne!(
                        state_of(&mut harness).hub.get_mut().selected().cloned(),
                        first
                    );
                }
                key => panic!("no test presses {key}"),
            }
        }
    }

    /// Each key the Inbox's own hints name, pressed on a received message.
    #[test]
    fn every_key_the_inbox_hints_name_does_what_it_says() {
        let leaf = received("m-ci");
        for key in hint_keys(tabs::spec(Tab::Inbox).hints) {
            let mut harness = open_on(120, 36, fixtures::view());
            select(state_of(&mut harness), &leaf);
            harness.draw();
            let runs = |harness: &mut Harness, c: char| {
                let command = harness
                    .app
                    .handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
                assert!(
                    matches!(command, Some(crate::tui::Command::RunPopup(_))),
                    "{c}"
                );
            };
            match key {
                "Tab" => {
                    press(&mut harness, KeyCode::Tab);
                    assert_ne!(state_of(&mut harness).tab, Tab::Inbox);
                }
                "Enter" => {
                    let command = harness
                        .app
                        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                    assert!(matches!(command, Some(crate::tui::Command::RunPopup(_))));
                    assert_eq!(state_of(&mut harness).pane(), PopupPane::Detail);
                }
                "v/1-3" => {
                    press(&mut harness, KeyCode::Char('v'));
                    assert_eq!(state_of(&mut harness).tab, Tab::Sent);
                    press(&mut harness, KeyCode::Char('1'));
                    assert_eq!(state_of(&mut harness).tab, Tab::Inbox);
                    press(&mut harness, KeyCode::Char('2'));
                    assert_eq!(state_of(&mut harness).tab, Tab::Sent);
                    press(&mut harness, KeyCode::Char('3'));
                    assert_eq!(state_of(&mut harness).tab, Tab::Steers);
                }
                "s" => runs(&mut harness, 's'),
                "x" => runs(&mut harness, 'x'),
                "n" => {
                    press(&mut harness, KeyCode::Char('n'));
                    assert!(
                        state_of(&mut harness)
                            .modal
                            .as_ref()
                            .is_some_and(|open| open.kind == Modal::Compose)
                    );
                }
                "Space" => {
                    press(&mut harness, KeyCode::Char(' '));
                    assert!(state_of(&mut harness).menu);
                }
                "?" => {
                    press(&mut harness, KeyCode::Char('?'));
                    assert!(matches!(
                        harness.app.overlay_kind(),
                        Some(OverlayKind::Help)
                    ));
                }
                "Esc" => {
                    press(&mut harness, KeyCode::Esc);
                    assert_eq!(harness.app.top_popup(), None);
                }
                _ if MOVE.starts_with(key) => {
                    press(&mut harness, KeyCode::Down);
                    harness.draw();
                    assert_ne!(state_of(&mut harness).hub.get_mut().selected(), Some(&leaf));
                }
                key => panic!("no test presses {key}"),
            }
        }
    }

    /// Each key the Contacts tab's own hints name, pressed on a session: one
    /// not yet trusted for `t`, else one with a card.
    #[test]
    fn every_key_the_contacts_hints_name_does_what_it_says() {
        for key in hint_keys(tabs::spec(Tab::Contacts).hints) {
            let mut harness = open_on(120, 36, fixtures::view());
            press(&mut harness, KeyCode::Tab);
            press(&mut harness, KeyCode::Tab);
            assert_eq!(state_of(&mut harness).tab, Tab::Contacts);
            let name = if key == "t" { "build-bot" } else { "ephemeris" };
            let leaf = RowKey::Session(fixtures::session_id(name));
            select(state_of(&mut harness), &leaf);
            harness.draw();
            let act = |harness: &mut Harness| {
                let c = key.chars().next().unwrap();
                state_of(harness).on_key(PopupKey::Act(c), &CX)
            };
            match key {
                "Tab" => {
                    press(&mut harness, KeyCode::Tab);
                    assert_ne!(state_of(&mut harness).tab, Tab::Contacts);
                }
                "Enter" => {
                    press(&mut harness, KeyCode::Enter);
                    assert_eq!(state_of(&mut harness).pane(), PopupPane::Detail);
                }
                "n" => {
                    assert!(matches!(act(&mut harness), PopupOutcome::None));
                    assert!(state_of(&mut harness).modal.is_some());
                }
                "t" | "r" => assert!(matches!(act(&mut harness), PopupOutcome::Run(_)), "{key}"),
                "Space" => {
                    press(&mut harness, KeyCode::Char(' '));
                    assert!(state_of(&mut harness).menu);
                }
                "?" => {
                    press(&mut harness, KeyCode::Char('?'));
                    assert!(matches!(
                        harness.app.overlay_kind(),
                        Some(OverlayKind::Help)
                    ));
                }
                "Esc" => {
                    press(&mut harness, KeyCode::Esc);
                    assert_eq!(harness.app.top_popup(), None);
                }
                _ if MOVE.starts_with(key) => {
                    press(&mut harness, KeyCode::Down);
                    harness.draw();
                    assert_ne!(state_of(&mut harness).hub.get_mut().selected(), Some(&leaf));
                }
                key => panic!("no test presses {key}"),
            }
        }
    }

    #[test]
    fn only_inbox_sent_and_contacts_have_hints_of_their_own() {
        for tab in TABS {
            assert_eq!(
                tabs::spec(tab).hints == ON_HINTS,
                !matches!(
                    tab,
                    Tab::Inbox
                        | Tab::Sent
                        | Tab::Contacts
                        | Tab::Files
                        | Tab::Downloaded
                        | Tab::Shares
                        | Tab::Me
                        | Tab::Requests
                        | Tab::Steers
                ),
                "{tab:?}"
            );
        }
    }

    /// Each key the hint row names while the reading pane has the keys, on
    /// a screen short enough that the message overflows the pane.
    #[test]
    fn every_key_the_pane_hints_name_does_what_it_says() {
        let leaf = received("m-ci");
        for key in hint_keys(PANE_HINTS) {
            let mut harness = open_on(120, 24, fixtures::view());
            select(state_of(&mut harness), &leaf);
            press(&mut harness, KeyCode::Enter);
            let screen = harness.draw();
            assert!(screen.contains("Esc back to the list"), "{screen}");
            match key {
                "Esc" => {
                    press(&mut harness, KeyCode::Esc);
                    harness.draw();
                    assert_eq!(harness.app.top_popup(), Some(PopupId::Mesh));
                    assert_eq!(state_of(&mut harness).pane(), PopupPane::List);
                }
                "d" => {
                    press(&mut harness, KeyCode::Char('d'));
                    let screen = harness.draw();
                    assert!(screen.contains("▾ Details"), "{screen}"); // debris-exempt: the open mark is drawn
                }
                _ if SCROLL.starts_with(key) => {
                    let top = harness.draw();
                    press(&mut harness, KeyCode::Down);
                    assert_ne!(harness.draw(), top);
                    let state = state_of(&mut harness);
                    assert_eq!(state.hub.get_mut().selected(), Some(&leaf));
                    assert_eq!(state.pane(), PopupPane::Detail);
                }
                key => panic!("no test presses {key}"),
            }
        }
    }

    #[test]
    fn d_opens_and_closes_the_details_while_the_list_has_the_keys() {
        let mut harness = open_on(120, 36, fixtures::view());
        select(state_of(&mut harness), &received("m-ci"));
        harness.draw();
        for open in [true, false] {
            press(&mut harness, KeyCode::Char('d'));
            let screen = harness.draw();
            assert_eq!(screen.contains("▾ Details"), open, "{screen}"); // debris-exempt: the open mark is drawn
            assert_eq!(state_of(&mut harness).pane(), PopupPane::List);
        }
    }

    #[test]
    fn no_action_table_claims_the_details_key() {
        let tables = [
            tabs::inbox::actions(),
            tabs::sent::actions(),
            tabs::requests::actions(),
            tabs::contacts::actions(),
            tabs::files::actions(),
            tabs::shares::actions(),
            tabs::me::actions(),
        ];
        for spec in tables.into_iter().flatten() {
            assert_ne!(spec.key, "d");
        }
    }

    #[test]
    fn only_tabs_of_views_or_filters_draw_their_switch_over_the_list() {
        for tab in TABS {
            let mut harness = open_on(120, 36, fixtures::view());
            let state = state_of(&mut harness);
            state.tab = tab;
            state.rebuild();
            let screen = harness.draw();
            let count = match tab {
                Tab::Inbox | Tab::Sent | Tab::Steers => 3,
                Tab::Files | Tab::Downloaded | Tab::Shares => 3,
                Tab::Requests => 4,
                Tab::Contacts | Tab::Me => 0,
            };
            // The hint row on the frame's foot names the same keys.
            let above_foot = screen.lines().filter(|row| !row.contains('└')); // debris-exempt: the drawn corner
            for n in 2..=4 {
                let hint = views::switch_hint(n);
                let drawn = above_foot.clone().any(|row| row.contains(&hint));
                assert_eq!(drawn, n == count, "{tab:?} {n}:\n{screen}");
            }
        }
    }

    /// The off page reports a pane with no list, so a bare `j` reaches it
    /// through the real key path and joins, while the Down arrow moves
    /// nothing and leaves the area open; each dialog key opens its dialog.
    #[test]
    #[serial]
    fn on_the_off_page_j_joins_through_the_keys_and_down_does_not() {
        let _config = settings_config("off-page-hint-keys");
        for key in hint_keys(OFF_HINTS) {
            let mut harness = open_on(120, 36, fixtures::off());
            assert_eq!(state_of(&mut harness).pane(), PopupPane::Page);
            match key {
                "j" => {
                    let down = harness
                        .app
                        .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
                    assert_eq!(down, None);
                    assert_eq!(harness.app.top_popup(), Some(PopupId::Mesh));
                    let join = harness
                        .app
                        .handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
                    assert_eq!(
                        join,
                        Some(crate::tui::Command::RunLine(CommandPrefix::canonical(
                            &command_line(off::JOIN)
                        )))
                    );
                    assert_eq!(harness.app.top_popup(), None);
                }
                "Esc" => {
                    press(&mut harness, KeyCode::Esc);
                    assert_eq!(harness.app.top_popup(), None);
                }
                "h" | "S" | "p" => {
                    let c = key.chars().next().unwrap_or_default();
                    press(&mut harness, KeyCode::Char(c));
                    assert_eq!(harness.app.top_popup(), Some(PopupId::Mesh));
                    assert_eq!(opened(state_of(&mut harness)), Some(dialog_of(c)), "{key}");
                }
                key => panic!("no test presses {key}"),
            }
        }
    }

    #[test]
    fn the_area_reports_a_list_pane_once_it_is_on_the_mesh() {
        assert_eq!(
            State::new(OpenOpts { filter: None }).pane(),
            PopupPane::List
        );
        assert_eq!(loaded(fixtures::view()).pane(), PopupPane::List);
        assert_eq!(loaded(fixtures::off()).pane(), PopupPane::Page);
    }

    /// The off page's keys, sent as the keys the pop-up is handed.
    #[test]
    #[serial]
    fn every_key_the_off_hints_name_does_what_it_says() {
        let _config = settings_config("off-page-keys");
        for key in hint_keys(OFF_HINTS) {
            let mut state = loaded(fixtures::off());
            match key {
                "Esc" => assert!(matches!(
                    state.on_key(PopupKey::Esc, &CX),
                    PopupOutcome::Close
                )),
                "j" => assert!(matches!(
                    state.on_key(PopupKey::Act('j'), &CX),
                    PopupOutcome::Leave(_)
                )),
                "h" | "p" => {
                    let c = key.chars().next().unwrap_or_default();
                    let outcome = state.on_key(PopupKey::Act(c), &CX);
                    assert!(matches!(outcome, PopupOutcome::Run(_)), "{key}");
                    assert_eq!(opened(&state), Some(dialog_of(c)), "{key}");
                }
                "S" => {
                    let outcome = state.on_key(PopupKey::Act('S'), &CX);
                    assert!(matches!(outcome, PopupOutcome::None));
                    assert_eq!(opened(&state), Some(Modal::Settings));
                }
                key => panic!("no test presses {key}"),
            }
        }
    }

    /// On the mesh the setup, public nodes and health check keys run nothing
    /// and no hint or action names them.
    #[test]
    fn the_setup_nodes_and_health_keys_are_inert_on_the_mesh() {
        let inert = ['S', 'p', 'h'];
        for key in hint_keys(ON_HINTS) {
            assert!(!inert.iter().any(|c| key == c.to_string()), "{key}");
        }
        let mut state = loaded(fixtures::view());
        draw_state(&state);
        for c in inert {
            assert!(
                state
                    .action_specs()
                    .iter()
                    .all(|spec| spec.key != c.to_string())
            );
            assert!(state.actions.fire(PopupKey::Act(c)).is_none());
            assert!(matches!(
                state.on_key(PopupKey::Act(c), &CX),
                PopupOutcome::None
            ));
            assert!(state.modal.is_none());
            assert!(!state.menu);
        }
    }

    #[test]
    fn tab_switches_nothing_while_the_mesh_is_off() {
        let mut state = loaded(fixtures::off());
        for key in [PopupKey::Tab, PopupKey::BackTab] {
            assert!(matches!(state.on_key(key, &CX), PopupOutcome::None));
            assert_eq!(state.tab, Tab::Inbox);
            assert_eq!(state.tabs.active(), 0);
        }
    }

    const OFF_SIZES: [(u16, u16); 3] = [(80, 24), (120, 36), (160, 48)];

    /// The off page's view with config.yaml's `mesh.enabled` as given.
    fn off_view(enabled_in_config: bool) -> MeshView {
        MeshView {
            enabled_in_config,
            ..fixtures::off()
        }
    }

    fn opened(state: &State) -> Option<Modal> {
        state.modal.as_ref().map(|open| open.kind)
    }

    /// The dialog each of the off page's dialog keys opens.
    fn dialog_of(key: char) -> Modal {
        match key {
            'h' => Modal::Health,
            'p' => Modal::NetworkFind,
            _ => Modal::Settings,
        }
    }

    /// config.yaml with a `mesh:` block in a config dir of its own, which
    /// the settings form opens on while the guards live.
    pub(super) fn settings_config(name: &str) -> (TestConfigDirGuard, EnvVarGuard) {
        let dir = TestConfigDirGuard::new(name);
        let text = "model: openai:gpt-4o\nmesh:\n  display_name: Alex\n  person_name: Alex\n";
        std::fs::write(paths::config_file(), text).unwrap();
        (dir, EnvVarGuard::unset(SANDBOX_ENV_FLAG))
    }

    /// The words inside the frame's side borders in reading order, so a line
    /// wrapped onto the next row reads whole.
    fn framed_words(screen: &str) -> String {
        let border = '│'; // debris-exempt: the frame's drawn border
        let inside: Vec<&str> = screen
            .lines()
            .filter_map(|row| {
                let start = row.find(border)? + border.len_utf8();
                let end = row.rfind(border)?;
                row.get(start..end)
            })
            .collect();
        inside
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// At every size the off page keeps its heading, its first line, each
    /// key's bullet, the setup line and every hint key. While config.yaml
    /// starts the mesh, the first line is the health check's finding and its
    /// next step.
    #[test]
    fn the_off_page_keeps_its_heading_first_line_and_keys_at_every_size() {
        let heading = format!("{OFF_LINE_LEAD}{OFF_LINE_OFF}");
        let joins = OFF_LINE_TAIL.replace('`', "");
        let setup = format!(
            "First time? {} walks you through it.",
            command_line(".mesh setup")
        );
        for (width, height) in OFF_SIZES {
            for enabled in [false, true] {
                let at = format!("{width}x{height}, enabled {enabled}");
                let mut harness = open_on(width, height, off_view(enabled));
                let screen = harness.draw();
                let words = framed_words(&screen);
                assert!(words.contains(&heading), "{at}: {screen}");
                assert!(words.contains(&setup), "{at}: {screen}");
                let set_to_start = words.contains("is set to start but is not running")
                    && words.contains("run .mesh on");
                assert_eq!(words.contains(&joins), !enabled, "{at}: {screen}");
                assert_eq!(set_to_start, enabled, "{at}: {screen}");
                for key in ["j", "S", "p", "h"] {
                    let bullet = format!("{} {key} ", glyphs::BULLET);
                    assert!(screen.contains(&bullet), "{at} {key}: {screen}");
                }
                let border = screen
                    .lines()
                    .find(|row| row.contains('└')) // debris-exempt: the border is drawn
                    .unwrap_or_else(|| panic!("{at}: no bottom border:\n{screen}"));
                for key in hint_keys(OFF_HINTS) {
                    assert!(border.contains(&format!("{key} ")), "{at} {key}: {border}");
                }
            }
        }
    }

    /// Each of the off page's dialog keys opens its dialog over the page at
    /// every size, with the dialog's title shown, and closing it leaves the
    /// page as it was. The finder takes no keys while its lookup runs, so
    /// there Esc reaches it as the app's interrupt: a cancelled result,
    /// whose word on the status line the page's own Esc then clears.
    #[test]
    #[serial]
    fn the_off_page_dialogs_open_over_the_page_and_esc_returns_to_it() {
        let _config = settings_config("off-page-dialogs");
        for (width, height) in OFF_SIZES {
            for c in ['h', 'S', 'p'] {
                let at = format!("{width}x{height} {c}");
                let mut harness = open_on(width, height, fixtures::off());
                let page = harness.draw();
                press(&mut harness, KeyCode::Char(c));
                let screen = harness.draw();
                assert_eq!(opened(state_of(&mut harness)), Some(dialog_of(c)), "{at}");
                assert_ne!(screen, page, "{at}");
                assert!(screen.contains(dialog_of(c).title()), "{at}: {screen}");
                if (width, height) == (120, 36) {
                    let name = format!("{:?}", dialog_of(c)).to_lowercase();
                    insta::assert_snapshot!(format!("mesh_off_dialog_{name}_120x36"), screen);
                }
                if c == 'p' {
                    state_of(&mut harness).on_result(cancelled());
                }
                press(&mut harness, KeyCode::Esc);
                assert_eq!(opened(state_of(&mut harness)), None, "{at}");
                assert_eq!(state_of(&mut harness).pane(), PopupPane::Page, "{at}");
                assert_eq!(harness.draw(), page, "{at}");
            }
        }
    }

    fn cancelled() -> RunResult {
        RunResult {
            output: String::new(),
            error: None,
            cancelled: true,
        }
    }

    /// The health check's box shows the check running with its keys at every
    /// size, and `r` runs it again.
    #[test]
    fn the_off_page_health_check_shows_the_check_and_r_runs_it_again() {
        for (width, height) in OFF_SIZES {
            let at = format!("{width}x{height}");
            let mut harness = open_on(width, height, fixtures::off());
            press(&mut harness, KeyCode::Char('h'));
            let screen = harness.draw();
            for shown in [
                Modal::Health.title(),
                "Checking...",
                "r run again",
                "Esc close",
            ] {
                assert!(screen.contains(shown), "{at} {shown}: {screen}");
            }
            let state = state_of(&mut harness);
            state.on_result(cancelled());
            assert_eq!(opened(state), Some(Modal::Health), "{at}");
            assert!(matches!(
                state.on_key(PopupKey::Act('r'), &CX),
                PopupOutcome::Run(_)
            ));
        }
    }

    /// Once the check `h` starts on the off page finishes, its box over the
    /// page shows the report: the mesh-off failure, its next step and the
    /// summary, at every size.
    #[tokio::test]
    #[serial]
    async fn the_off_page_health_check_shows_the_finished_report() {
        let app = AppState::test_with(|config| config.mesh.enabled = false);
        let failed = format!("{} mesh on: the mesh is off", BannerKind::Error.glyph());
        for (width, height) in OFF_SIZES {
            let at = format!("{width}x{height}");
            let mut harness = open_on(width, height, fixtures::off());
            let command = harness
                .app
                .handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE));
            let Some(crate::tui::Command::RunPopup(run)) = command else {
                panic!("{at}: h starts no run");
            };
            let PopupJob::Core(core) = run.job else {
                panic!("{at}: the check runs no core");
            };
            let abort = create_abort_signal();
            let prompter = crate::prompt::ScriptedPrompter::refusing();
            core(CoreCx {
                app: &app,
                abort: &abort,
                prompter: &prompter,
            })
            .await
            .unwrap();
            state_of(&mut harness).on_result(RunResult {
                output: String::new(),
                error: None,
                cancelled: false,
            });
            let screen = harness.draw();
            assert_eq!(opened(state_of(&mut harness)), Some(Modal::Health), "{at}");
            let words = screen.split_whitespace().collect::<Vec<_>>().join(" ");
            for shown in [
                LOCAL_HEADING,
                &failed,
                "! next step: join with .mesh on",
                "Summary: 1 failed",
            ] {
                assert!(words.contains(shown), "{at} {shown}: {screen}");
            }
            assert!(!words.contains("Checking..."), "{at}: {screen}");
            if (width, height) == (120, 36) {
                let filters = vec![(r"checked \d+s ago", "checked Ns ago")];
                insta::with_settings!({ filters => filters }, {
                    insta::assert_snapshot!("mesh_off_dialog_health_report_120x36", screen);
                });
            }
        }
    }

    /// When config.yaml cannot be edited, `S` opens nothing and the status
    /// line says why, as `.mesh setup` refuses; Esc clears it, then closes.
    #[test]
    #[serial]
    fn on_the_off_page_s_shows_why_the_settings_cannot_open() {
        let _dir = TestConfigDirGuard::new("off-page-settings-refused");
        let _sandbox = EnvVarGuard::set(SANDBOX_ENV_FLAG, "1");
        let refusal = dialogs::settings::open_settings()
            .err()
            .expect("a sandbox refuses the settings");
        let mut state = loaded(fixtures::off());
        assert!(matches!(
            state.on_key(PopupKey::Act('S'), &CX),
            PopupOutcome::None
        ));
        assert_eq!(opened(&state), None);
        let banner = Banner {
            kind: BannerKind::Error,
            paragraphs: vec![refusal],
        };
        assert_eq!(state.banner, Some(banner));
        assert!(matches!(
            state.on_key(PopupKey::Esc, &CX),
            PopupOutcome::None
        ));
        assert!(matches!(
            state.on_key(PopupKey::Esc, &CX),
            PopupOutcome::Close
        ));
    }

    #[test]
    fn the_confirm_and_answer_dialogs_draw_over_the_frame() {
        let view = fixtures::view();
        let question = question_key(&view);
        let mut harness = open_on(120, 36, view);
        harness.draw();
        state_of(&mut harness).run(&LEAVES, &CX);
        let screen = harness.draw();
        assert!(screen.contains(&format!(" {TITLE} ")), "{screen}");
        assert!(screen.contains(Modal::Confirm.title()), "{screen}");
        assert!(screen.contains(CANCEL), "{screen}");
        press(&mut harness, KeyCode::Esc);
        let screen = harness.draw();
        assert!(!screen.contains(Modal::Confirm.title()), "{screen}");

        press(&mut harness, KeyCode::Tab);
        assert_eq!(state_of(&mut harness).tab, Tab::Requests);
        select(state_of(&mut harness), &question);
        press(&mut harness, KeyCode::Enter);
        let screen = harness.draw();
        assert_eq!(state_of(&mut harness).pane(), PopupPane::Dialog);
        assert!(screen.contains(Modal::Answer.title()), "{screen}");
    }

    #[test]
    fn on_a_narrow_screen_enter_opens_a_leafs_detail_and_esc_goes_back() {
        let leaf = received("m-ci");
        let mut harness = open_on(80, 24, fixtures::view());
        harness.draw();
        select(state_of(&mut harness), &leaf);
        for back in [KeyCode::Esc, KeyCode::Left] {
            press(&mut harness, KeyCode::Enter);
            let screen = harness.draw();
            let state = state_of(&mut harness);
            assert_eq!(state.pane(), PopupPane::Detail);
            let sender = fixtures::session_id("ephemeris");
            assert!(screen.contains(sender.short()), "{screen}");
            press(&mut harness, back);
            harness.draw();
            assert_eq!(harness.app.top_popup(), Some(PopupId::Mesh));
            assert_eq!(state_of(&mut harness).pane(), PopupPane::List);
        }
    }

    #[test]
    fn on_a_narrow_screen_right_leaves_a_row_without_a_pane_in_the_list() {
        let person = RowKey::Session(fixtures::session_id("ephemeris"));
        let mut harness = open_on(80, 24, fixtures::view());
        harness.draw();
        select(state_of(&mut harness), &person);
        press(&mut harness, KeyCode::Right);
        harness.draw();
        let state = state_of(&mut harness);
        assert_eq!(state.pane(), PopupPane::List);
        assert_eq!(highlighted(state), Some(person));
    }

    #[test]
    fn enter_on_a_requests_question_opens_only_the_answer_dialog() {
        let question = RowKey::Request(view::RequestKey::Inbound(view::MessageId::new("q3")));
        for (width, height) in [(80, 24), (120, 36)] {
            let mut harness = open_on(width, height, fixtures::view());
            press(&mut harness, KeyCode::Tab);
            assert_eq!(state_of(&mut harness).tab, Tab::Requests);
            select(state_of(&mut harness), &question);
            press(&mut harness, KeyCode::Enter);
            harness.draw();
            let state = state_of(&mut harness);
            assert_eq!(
                state.modal.as_ref().map(|open| open.kind),
                Some(Modal::Answer),
                "{width}x{height}"
            );
            press(&mut harness, KeyCode::Esc);
            harness.draw();
            let state = state_of(&mut harness);
            assert!(state.modal.is_none(), "{width}x{height}");
            assert_eq!(state.pane(), PopupPane::List, "{width}x{height}");
        }
    }

    /// Every source file under `dir`, with its path from the crate root.
    fn sources(dir: &str) -> Vec<(String, String)> {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut pending = vec![root.join(dir)];
        let mut files = Vec::new();
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let name = path
                        .strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    files.push((name, std::fs::read_to_string(&path).unwrap()));
                }
            }
        }
        files
    }

    #[test]
    fn only_the_view_adapter_names_the_mesh_crate_module() {
        let needle = concat!("crate::", "mesh::");
        let named: Vec<String> = sources("src/tui/popups")
            .into_iter()
            .filter(|(path, text)| {
                path != "src/tui/popups/mesh/view.rs"
                    && !path.starts_with("src/tui/popups/mesh/view/")
                    && text.contains(needle)
            })
            .map(|(path, _)| path)
            .collect();
        assert!(named.is_empty(), "{named:?}");
    }

    #[test]
    fn no_mesh_action_builds_a_detached_job() {
        let needle = concat!("PopupJob::", "Detached(");
        let named: Vec<String> = sources("src/tui/popups/mesh")
            .into_iter()
            .filter(|(_, text)| text.contains(needle))
            .map(|(path, _)| path)
            .collect();
        assert!(named.is_empty(), "{named:?}");
    }
}
