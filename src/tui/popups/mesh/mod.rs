//! The mesh area: its tabs, the dialogs it opens over them and the actions
//! each offers. This module owns the dispatch to the tab or dialog open.

mod actions;
mod dialogs;
#[cfg(test)]
mod fixtures;
mod glyphs;
mod off;
mod tabs;
mod tree;
#[cfg(test)]
mod usage_tests;
mod view;

#[cfg(test)]
pub(crate) use view::say_progress;

use super::kit::actions::{ActionList, ActionListView, command_line};
use super::kit::detail::{Banner, BannerKind, DetailPane};
use super::kit::dialog::{Dialog, DialogAnswer, DialogOption, DialogView};
use super::kit::frame::HintLadder;
use super::kit::hub::{Hub, HubItem};
use super::kit::list::{Column, StyledRow};
use super::kit::tabs::{Tabs, tab_strip};
use super::run::{core_job, result_banner};
use super::{OpenOpts, PopupCx, PopupKey, PopupOutcome, RunResult};
use crate::config::RequestContext;
use crate::tui::fold::{fold, toggle, unfold};
use crate::tui::keys::PopupPane;
use crate::tui::theme::Theme;
use actions::ActionSpec;
use dialogs::Modal;
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use std::cell::RefCell;
use std::collections::HashSet;
use std::time::SystemTime;
use tree::{Segment, Tone, Tree};

pub(crate) use tree::RowKey;
pub(crate) use view::{MeshView, Presence, RequestKind, Standing};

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
const OFF_HINTS: HintLadder = &[&["j join", "Esc close"]];
const DIALOG_HINTS: HintLadder = &[&["Enter choose", "Esc close"]];
const STATUS_HINT: &str = "Alt+M = close mesh  ? = keys  Alt+A = notifications";
/// The tab strip's labels, each with the tab or view it opens on.
const STRIP: [(&str, Tab); 5] = [
    ("Inbox", Tab::Inbox),
    ("Requests", Tab::Requests),
    ("Contacts", Tab::Contacts),
    ("Files", Tab::Files),
    ("Me", Tab::Me),
];
/// The list's width beside the reading pane.
const LIST_COLUMNS: u16 = 55;
/// Room for a row's tags and age at its right edge.
const TAG_COLUMNS: u16 = 18;
const BORDER: [&str; 6] = ["─", "│", "┌", "┐", "└", "┘"]; // debris-exempt: drawn glyphs
const CANCEL: &str = "Cancel";

#[derive(Debug)]
pub(crate) struct Data {
    view: Box<MeshView>,
    /// When the view was read: what its rows' ages count back from.
    read_at: SystemTime,
}

#[cfg(test)]
impl Default for Data {
    fn default() -> Self {
        Self {
            view: Box::default(),
            read_at: SystemTime::UNIX_EPOCH,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Detail {}

pub(crate) async fn load(ctx: &RequestContext) -> anyhow::Result<Data> {
    Ok(Data {
        view: Box::new(view::load(&ctx.app).await?),
        read_at: SystemTime::now(),
    })
}

pub(crate) async fn load_detail(_ctx: &RequestContext, _key: &str) -> anyhow::Result<Detail> {
    Ok(Detail::default())
}

/// The tab, or the view inside one, the area shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Inbox,
    Sent,
    Requests,
    Contacts,
    Files,
    Shares,
    Me,
}

impl Tab {
    /// The tab's other view, which `v` switches to.
    fn other_view(self) -> Self {
        match self {
            Tab::Inbox => Tab::Sent,
            Tab::Sent => Tab::Inbox,
            Tab::Files => Tab::Shares,
            Tab::Shares => Tab::Files,
            tab => tab,
        }
    }
}

/// The dialog open over the tab and the outcome confirming it releases.
struct OpenModal {
    kind: Modal,
    dialog: Dialog,
    on_yes: Option<PopupOutcome>,
}

pub(crate) struct State {
    /// What the last load read; `None` until the first one lands.
    view: Option<Data>,
    tabs: Tabs,
    tab: Tab,
    modal: Option<OpenModal>,
    tree: Tree,
    folds: HashSet<RowKey>,
    /// Drawing takes `&self` and the hub keeps its selection as it draws.
    hub: Box<RefCell<Hub<RowKey>>>,
    /// Whether the action menu is open.
    menu: bool,
    banner: Option<Banner>,
    /// The actions of the dialog open, else of the tab, as of the last
    /// context the area was told of.
    actions: ActionList,
    /// A table that stands in for the tab's, so a test drives a
    /// table-sourced action through the keys.
    #[cfg(test)]
    test_actions: Option<&'static [ActionSpec<Option<RowKey>>]>,
}

impl State {
    pub(crate) fn new(opts: OpenOpts) -> Self {
        let mut hub = Hub::new(
            TITLE,
            COMMAND,
            vec![
                Column::flex(""),
                Column::fixed("", TAG_COLUMNS).right_aligned(),
            ],
            LIST_COLUMNS,
        )
        .compact();
        if let Some(filter) = opts.filter {
            hub.set_query(filter);
        }
        Self {
            view: None,
            tabs: Tabs::new(STRIP.len()),
            tab: Tab::Inbox,
            modal: None,
            tree: Tree::default(),
            folds: HashSet::new(),
            hub: Box::new(RefCell::new(hub)),
            menu: false,
            banner: None,
            actions: ActionList::default(),
            #[cfg(test)]
            test_actions: None,
        }
    }

    pub(crate) fn set_data(&mut self, data: Data) {
        self.view = Some(data);
        self.rebuild();
    }

    pub(crate) fn set_detail(&mut self, _key: &str, _detail: Detail) {}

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
            return match key {
                PopupKey::Act('j') => PopupOutcome::Leave(command_line(off::JOIN)),
                PopupKey::Esc => PopupOutcome::Close,
                _ => PopupOutcome::None,
            };
        }
        if self.hub.get_mut().filtering() {
            self.hub.get_mut().on_key(key, cx.width);
            return PopupOutcome::None;
        }
        let selected = self.selected();
        match key {
            PopupKey::Tab | PopupKey::BackTab => self.switch_tab(key, cx),
            PopupKey::Space => {
                self.menu = !self.menu;
                PopupOutcome::None
            }
            PopupKey::Esc if self.menu => {
                self.menu = false;
                PopupOutcome::None
            }
            PopupKey::Act('h') => {
                if let Some(parent) = selected.and_then(|at| fold(&self.tree, &mut self.folds, at))
                {
                    self.move_to(parent, cx);
                }
                PopupOutcome::None
            }
            PopupKey::Act('l') => {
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
            PopupKey::Enter if self.selected_asks_you() => {
                self.open_modal(Modal::Answer, Vec::new(), None, cx);
                PopupOutcome::None
            }
            PopupKey::Act('v') => {
                self.tab = self.tab.other_view();
                self.rebuild();
                self.on_context(cx);
                PopupOutcome::None
            }
            PopupKey::Act('c') => {
                let row = self.selected_key();
                self.action_specs()
                    .iter()
                    .filter(|spec| (spec.applies)(&row, cx).is_ok())
                    .find_map(|spec| (spec.command)(&row))
                    .map_or(PopupOutcome::None, |line| {
                        PopupOutcome::ToComposer(command_line(&line))
                    })
            }
            PopupKey::Act(c) => self.fire(c, cx),
            key => {
                if self.hub.get_mut().on_key(key, cx.width) {
                    self.on_context(cx);
                    PopupOutcome::None
                } else if key == PopupKey::Esc {
                    PopupOutcome::Close
                } else {
                    PopupOutcome::None
                }
            }
        }
    }

    pub(crate) fn on_context(&mut self, cx: &PopupCx) {
        let row = self.selected_key();
        self.actions = ActionList::new(
            self.action_specs()
                .iter()
                .map(|spec| spec.to_action(&row, cx))
                .collect(),
        );
    }

    #[cfg_attr(not(test), expect(dead_code, reason = "TASK-1813: the tick calls it"))]
    pub(crate) fn on_tick(&mut self, cx: &PopupCx) -> PopupOutcome {
        tabs::contacts::on_tick(cx)
    }

    /// A result that printed nothing and failed with nothing shows no banner.
    pub(crate) fn on_result(&mut self, result: RunResult) {
        self.show_banner(result_banner(&result));
    }

    /// Shows the warnings a core job raised as a warn banner on the screen,
    /// where the user is looking, rather than in the transcript under it.
    #[cfg_attr(not(test), expect(dead_code, reason = "TASK-1813: dispatch calls it"))]
    pub(crate) fn on_warnings(&mut self, warnings: Vec<String>) -> Result<(), Vec<String>> {
        if !warnings.is_empty() {
            self.show_banner(Some(Banner {
                kind: BannerKind::Warn,
                paragraphs: warnings,
            }));
        }
        Ok(())
    }

    pub(crate) fn pane(&self) -> PopupPane {
        if self.modal.is_some() {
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
        let mut hub = self.hub.borrow_mut();
        hub.set_command(frame_state(&data.view));
        hub.set_rows(self.hub_rows(theme));
        let hints = if on { ON_HINTS } else { OFF_HINTS };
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
            let below = tab_strip(inner, buf, &tabs, self.tabs.active(), theme);
            if !on {
                off::render(below, buf, theme);
                return None;
            }
            Some(below)
        };
        let body = hub.render_in(area, buf, theme, hints, chrome, |key| {
            let title = key
                .and_then(|key| self.tree.position(key))
                .map_or(TITLE, |at| self.tree.row(at).text.as_str());
            let mut pane = DetailPane::new(title);
            pane.set_banner(self.banner.clone());
            (pane, None)
        });
        drop(hub);
        accent_border(body, buf, theme);
        if self.menu {
            let height = self.actions.height(body.width).min(body.height);
            ActionListView {
                actions: &self.actions,
                theme,
            }
            .render(
                Rect {
                    y: body.bottom() - height,
                    height,
                    ..body
                },
                buf,
            );
        }
        if let Some(open) = &self.modal {
            DialogView {
                dialog: &open.dialog,
                theme,
            }
            .render(area, buf);
        }
    }

    pub(crate) fn hint(&self, _width: u16) -> &'static str {
        STATUS_HINT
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
        if let Some(data) = &self.view {
            self.tree = tree::build(&data.view, self.tab, data.read_at);
        }
    }

    fn switch_tab(&mut self, key: PopupKey, cx: &PopupCx) -> PopupOutcome {
        if self.tabs.on_key(key) {
            self.tab = STRIP[self.tabs.active()].1;
            self.menu = false;
            self.rebuild();
            self.on_context(cx);
        }
        PopupOutcome::None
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

    fn selected_asks_you(&self) -> bool {
        let hub = self.hub.borrow();
        let (Some(RowKey::Request(key)), Some(data)) = (hub.selected(), &self.view) else {
            return false;
        };
        data.view.requests.iter().any(|request| {
            request.key == *key && matches!(request.kind, RequestKind::Question { .. })
        })
    }

    fn action_specs(&self) -> &'static [ActionSpec<Option<RowKey>>] {
        #[cfg(test)]
        if let (None, Some(specs)) = (&self.modal, self.test_actions) {
            return specs;
        }
        match &self.modal {
            Some(open) => open.kind.actions(),
            None => match self.tab {
                Tab::Inbox => tabs::inbox::actions(),
                Tab::Sent => tabs::sent::actions(),
                Tab::Requests => tabs::requests::actions(),
                Tab::Contacts => tabs::contacts::actions(),
                Tab::Files => tabs::files::actions(),
                Tab::Shares => tabs::shares::actions(),
                Tab::Me => tabs::me::actions(),
            },
        }
    }

    /// Runs the enabled action `c` names in the table in force.
    fn fire(&mut self, c: char, cx: &PopupCx) -> PopupOutcome {
        let Some(action) = self.actions.fire(PopupKey::Act(c)) else {
            return PopupOutcome::None;
        };
        let key = action.key;
        match self.action_specs().iter().find(|spec| spec.key == key) {
            Some(spec) => self.run(spec, cx),
            None => PopupOutcome::None,
        }
    }

    /// What `spec` does: its core as the one kind of job a mesh action runs,
    /// else its command line, asked about first when it cannot be undone.
    fn run(&mut self, spec: &'static ActionSpec<Option<RowKey>>, cx: &PopupCx) -> PopupOutcome {
        let row = self.selected_key();
        let outcome = if let Some(core) = (spec.job)(&row) {
            PopupOutcome::Run(core_job(core))
        } else if let Some(line) = (spec.command)(&row) {
            PopupOutcome::Leave(line)
        } else {
            return PopupOutcome::None;
        };
        if spec.danger {
            let body = (spec.command)(&row).map(|line| command_line(&line));
            self.open_modal(
                Modal::Confirm,
                body.into_iter().collect(),
                Some(outcome),
                cx,
            );
            return PopupOutcome::None;
        }
        if matches!(outcome, PopupOutcome::Run(_)) {
            self.show_banner(None);
        }
        outcome
    }

    fn open_modal(
        &mut self,
        kind: Modal,
        body: Vec<String>,
        on_yes: Option<PopupOutcome>,
        cx: &PopupCx,
    ) {
        let options = match kind {
            Modal::Confirm => vec![
                DialogOption {
                    label: kind.title().to_string(),
                    danger: true,
                },
                DialogOption {
                    label: CANCEL.to_string(),
                    danger: false,
                },
            ],
            Modal::Answer | Modal::Compose => kind
                .actions()
                .iter()
                .map(|spec| DialogOption {
                    label: spec.label.to_string(),
                    danger: spec.danger,
                })
                .collect(),
        };
        self.menu = false;
        self.modal = Some(OpenModal {
            kind,
            dialog: Dialog::new(kind.title(), body, options, DIALOG_HINTS),
            on_yes,
        });
        self.on_context(cx);
    }

    fn modal_key(&mut self, key: PopupKey, cx: &PopupCx) -> PopupOutcome {
        let Some(open) = self.modal.as_mut() else {
            return PopupOutcome::None;
        };
        let Some(answer) = open.dialog.on_key(key) else {
            return match key {
                PopupKey::Act(c) => self.fire(c, cx),
                _ => PopupOutcome::None,
            };
        };
        let Some(open) = self.modal.take() else {
            return PopupOutcome::None;
        };
        self.on_context(cx);
        match (answer, open.kind) {
            (DialogAnswer::Chose(0), Modal::Confirm) => {
                let outcome = open.on_yes.unwrap_or(PopupOutcome::None);
                if matches!(outcome, PopupOutcome::Run(_)) {
                    self.show_banner(None);
                }
                outcome
            }
            (DialogAnswer::Chose(i), kind @ (Modal::Answer | Modal::Compose)) => {
                match kind.actions().get(i) {
                    Some(spec) => self.run(spec, cx),
                    None => PopupOutcome::None,
                }
            }
            _ => PopupOutcome::None,
        }
    }

    /// Shows `banner` in the reading pane and at the foot of the list, where
    /// a narrow screen still shows it.
    fn show_banner(&mut self, banner: Option<Banner>) {
        if banner.is_some() || self.banner.is_some() {
            let text = banner
                .as_ref()
                .map(|banner| banner.paragraphs.join(" "))
                .unwrap_or_default();
            self.hub.get_mut().set_footer(Line::raw(text));
        }
        self.banner = banner;
    }
}

/// The strip's tabs with their badges: what is new or waits on the user.
fn strip(view: &MeshView) -> [(&'static str, usize); 5] {
    STRIP.map(|(label, tab)| {
        let count = match tab {
            Tab::Inbox => view.received.iter().filter(|row| row.new).count() + view.requests.len(),
            Tab::Requests => view.requests.len(),
            _ => 0,
        };
        (label, count)
    })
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
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Popup, PopupData, PopupId};
    use super::*;
    use crate::config::{AppConfig, AppState, CommandPrefix, WorkingMode};
    use crate::repl::mesh::CoreOutcome;
    use crate::tui::FooterInfo;
    use crate::tui::cells::Cell;
    use crate::tui::keys::OverlayKind;
    use crate::tui::tests::Harness;
    use crate::tui::tests::grid::{dark_truecolor_theme, token_grid};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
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

    fn press(harness: &mut Harness, code: KeyCode) {
        harness
            .app
            .handle_key(KeyEvent::new(code, KeyModifiers::NONE));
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

    const CX: PopupCx = PopupCx {
        width: 120,
        turn_running: false,
        run_in_flight: false,
    };

    /// A reply the area is drawn over, as the screen would hold one.
    const BEHIND: &str = "I'll pin the seed and the clock the parser tests read.\n\n\
        **Plan**\n\
        - Seed the fuzz inputs from a fixed value\n\
        - Read the time through the test clock\n\
        \x20 - in the parser helpers\n\
        \x20 - and in the lexer helpers\n\n\
        Running the suite now.";

    fn loaded(view: MeshView) -> State {
        let mut state = State::new(OpenOpts { filter: None });
        state.set_data(Data {
            view: Box::new(view),
            read_at: fixtures::now(),
        });
        state.on_context(&CX);
        state
    }

    fn open_on(width: u16, height: u16, view: MeshView) -> Harness {
        let mut harness = Harness::with_control(width, height);
        harness
            .app
            .transcript
            .push(Cell::user("make the parser tests deterministic"));
        harness
            .app
            .transcript
            .push(Cell::assistant(BEHIND.to_string(), true));
        harness.app.open_popup(PopupId::Mesh, None);
        let Some(popup @ Popup::Mesh(_)) = harness.app.open_popup_mut(PopupId::Mesh) else {
            panic!("the mesh area is not open");
        };
        popup.set_data(PopupData::Mesh(Data {
            view: Box::new(view),
            read_at: fixtures::now(),
        }));
        harness
    }

    fn state_of(harness: &mut Harness) -> &mut State {
        match harness.app.open_popup_mut(PopupId::Mesh) {
            Some(Popup::Mesh(state)) => state,
            _ => panic!("the mesh area is not open"),
        }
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

    /// Draws `state` alone, which hands the hub the rows as they now stand.
    fn draw_state(state: &State) {
        let mut terminal = Terminal::new(TestBackend::new(120, 36)).unwrap();
        terminal
            .draw(|frame| state.render(frame, frame.area(), &Theme::fallback(true)))
            .unwrap();
    }

    /// Moves the highlight down to the row `key` names.
    fn select(state: &mut State, key: &RowKey) {
        for _ in 0..state.tree.visible(&state.folds).count() {
            draw_state(state);
            if state.hub.get_mut().selected() == Some(key) {
                return;
            }
            state.on_key(PopupKey::Down, &CX);
        }
        assert_eq!(state.hub.get_mut().selected(), Some(key));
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
        for (width, height) in [(120, 36), (80, 24)] {
            let mut harness = open_on(width, height, fixtures::off());
            insta::assert_snapshot!(format!("mesh_off_{width}x{height}"), harness.draw());
            insta::assert_snapshot!(
                format!("mesh_off_tokens_{width}x{height}"),
                token_screen(&mut harness, width, height)
            );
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
        for key in ['S', 'p', 'h'] {
            assert!(matches!(
                state.on_key(PopupKey::Act(key), &CX),
                PopupOutcome::None
            ));
        }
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
            tabs::inbox::actions(),
            tabs::sent::actions(),
            tabs::requests::actions(),
            tabs::contacts::actions(),
            tabs::files::actions(),
            tabs::shares::actions(),
            tabs::me::actions(),
            dialogs::answer::actions(),
            dialogs::compose::actions(),
            dialogs::confirm::actions(),
        ];
        for spec in tables.into_iter().flatten() {
            assert!(
                !["h", "l", "v", "c", "j"].contains(&spec.key),
                "{} is the frame's key",
                spec.key
            );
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

    static RUNS_A_CORE: ActionSpec<Option<RowKey>> = ActionSpec {
        verb: None,
        key: "x",
        label: "run",
        applies: |_, _| Ok(()),
        command: |_| Some(".mesh status".to_string()),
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
    };

    static LEAVES: ActionSpec<Option<RowKey>> = ActionSpec {
        verb: None,
        key: "o",
        label: "leave",
        applies: |_, _| Ok(()),
        command: |_| Some(".mesh off".to_string()),
        job: |_| None,
        danger: true,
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
        match state.on_key(PopupKey::Enter, &CX) {
            PopupOutcome::Leave(line) => assert_eq!(line, ".mesh off"),
            _ => panic!("yes does not run the action"),
        }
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
    fn hint_keys(ladder: HintLadder) -> Vec<&'static str> {
        let mut keys = Vec::new();
        for hint in ladder.iter().flat_map(|rung| rung.iter()) {
            let key = hint.split(' ').next().unwrap_or_default();
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        keys
    }

    fn with_table(mut state: State, table: &'static [ActionSpec<Option<RowKey>>]) -> State {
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

    #[test]
    fn c_puts_the_highlighted_actions_command_in_the_composer() {
        let mut state = with_table(loaded(fixtures::view()), std::slice::from_ref(&RUNS_A_CORE));
        let expected = (RUNS_A_CORE.command)(&None).map(|line| command_line(&line));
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
    fn left_right_and_r_leave_a_wide_area_as_it_was() {
        let mut state = loaded(fixtures::view());
        let first = highlighted(&mut state);
        for key in [PopupKey::Left, PopupKey::Right, PopupKey::Act('r')] {
            assert!(matches!(state.on_key(key, &CX), PopupOutcome::None));
            assert_eq!(state.tab, Tab::Inbox);
            assert_eq!(state.pane(), PopupPane::List);
            assert!(state.modal.is_none());
            assert_eq!(highlighted(&mut state), first);
        }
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

    /// The off page reports a pane with no list, so a bare `j` reaches it
    /// through the real key path and joins, while the Down arrow moves
    /// nothing and leaves the area open.
    #[test]
    fn on_the_off_page_j_joins_through_the_keys_and_down_does_not() {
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
    fn every_key_the_off_hints_name_does_what_it_says() {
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
                key => panic!("no test presses {key}"),
            }
        }
    }

    /// The setup, public nodes and health check keys run nothing and no
    /// hint or action names them, on the mesh or off it.
    #[test]
    fn the_keys_left_for_later_are_inert_on_and_off() {
        let later = ['S', 'p', 'h'];
        for ladder in [ON_HINTS, OFF_HINTS] {
            for key in hint_keys(ladder) {
                assert!(!later.iter().any(|c| key == c.to_string()), "{key}");
            }
        }
        for view in [fixtures::off(), fixtures::view()] {
            let mut state = loaded(view);
            draw_state(&state);
            for c in later {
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
            let at = state.tree.position(&leaf).unwrap();
            let text: String = state.tree.row(at).text.chars().take(12).collect();
            assert!(screen.contains(&text), "{screen}");
            press(&mut harness, back);
            harness.draw();
            assert_eq!(harness.app.top_popup(), Some(PopupId::Mesh));
            assert_eq!(state_of(&mut harness).pane(), PopupPane::List);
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
