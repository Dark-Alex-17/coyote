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
mod view;

use super::kit::actions::{ActionList, ActionListView};
use super::kit::frame::{HintLadder, HubFrame, hub_frame};
use super::{CLOSE_HINT, OpenOpts, PopupCx, PopupKey, PopupOutcome, RunResult};
use crate::config::RequestContext;
use crate::tui::keys::PopupPane;
use crate::tui::theme::Theme;
use actions::ActionSpec;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::widgets::Widget;

const TITLE: &str = "Mesh";
const COMMAND: &str = "/mesh";
const HINTS: HintLadder = &[&[CLOSE_HINT]];

#[derive(Debug, Default)]
pub(crate) struct Data {}

#[derive(Debug, Default)]
pub(crate) struct Detail {}

pub(crate) async fn load(_ctx: &RequestContext) -> anyhow::Result<Data> {
    Ok(Data::default())
}

pub(crate) async fn load_detail(_ctx: &RequestContext, _key: &str) -> anyhow::Result<Detail> {
    Ok(Detail::default())
}

/// The tab, or the view inside one, the area shows.
#[expect(dead_code, reason = "TASK-1811: the tab strip switches between them")]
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

/// A dialog open over the tab, which takes the keys until it closes.
#[expect(dead_code, reason = "TASK-1811: the tabs' actions open them")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Modal {
    Answer,
    Compose,
    Confirm,
}

pub(crate) struct State {
    /// What the last load read; `None` until the first one lands.
    view: Option<Data>,
    tab: Tab,
    modal: Option<Modal>,
    /// The actions of the dialog open, else of the tab, as of the last
    /// context the area was told of.
    actions: ActionList,
}

impl State {
    pub(crate) fn new(_opts: OpenOpts) -> Self {
        Self {
            view: None,
            tab: Tab::Inbox,
            modal: None,
            actions: ActionList::default(),
        }
    }

    pub(crate) fn set_data(&mut self, data: Data) {
        self.view = Some(data);
    }

    pub(crate) fn set_detail(&mut self, _key: &str, _detail: Detail) {}

    pub(crate) fn on_key(&mut self, key: PopupKey, _cx: &PopupCx) -> PopupOutcome {
        match key {
            PopupKey::Esc => PopupOutcome::Close,
            _ => PopupOutcome::None,
        }
    }

    pub(crate) fn on_context(&mut self, cx: &PopupCx) {
        self.actions = ActionList::new(
            self.action_specs()
                .iter()
                .map(|spec| spec.to_action(&(), cx))
                .collect(),
        );
    }

    #[cfg_attr(not(test), expect(dead_code, reason = "TASK-1813: the tick calls it"))]
    pub(crate) fn on_tick(&mut self, cx: &PopupCx) -> PopupOutcome {
        tabs::contacts::on_tick(cx)
    }

    pub(crate) fn on_result(&mut self, _result: RunResult) {}

    pub(crate) fn pane(&self) -> PopupPane {
        PopupPane::List
    }

    pub(crate) fn render(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        if self.view.is_none() {
            super::draw_loading(frame, area, theme);
            return;
        }
        let buf = frame.buffer_mut();
        let frame = HubFrame {
            title: TITLE,
            command: COMMAND,
            hints: HINTS,
        };
        let body = hub_frame(area, buf, &frame, theme);
        let height = self.actions.height(body.width).min(body.height);
        let actions = Rect {
            y: body.bottom() - height,
            height,
            ..body
        };
        ActionListView {
            actions: &self.actions,
            theme,
        }
        .render(actions, buf);
    }

    pub(crate) fn hint(&self, _width: u16) -> &'static str {
        CLOSE_HINT
    }

    fn action_specs(&self) -> &'static [ActionSpec<()>] {
        match self.modal {
            Some(Modal::Answer) => dialogs::answer::actions(),
            Some(Modal::Compose) => dialogs::compose::actions(),
            Some(Modal::Confirm) => dialogs::confirm::actions(),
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
}

#[cfg(test)]
mod tests {
    use super::super::{Popup, PopupData, PopupId};
    use super::*;
    use crate::config::{AppConfig, AppState, CommandPrefix, WorkingMode};
    use crate::tui::FooterInfo;
    use crate::tui::tests::Harness;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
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
}
