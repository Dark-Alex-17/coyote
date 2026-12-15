//! The MCP servers pop-up.

use super::{OpenOpts, PopupCx, PopupKey, PopupOutcome, RunResult};
use crate::config::RequestContext;
use crate::tui::keys::PopupPane;
use crate::tui::theme::Theme;
use ratatui::Frame;
use ratatui::layout::Rect;

pub(crate) const OPENS_ON_BARE_COMMAND: bool = false;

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

pub(crate) struct State {}

impl State {
    pub(crate) fn new(_opts: OpenOpts) -> Self {
        Self {}
    }

    pub(crate) fn set_data(&mut self, _data: Data) {}

    pub(crate) fn set_detail(&mut self, _key: &str, _detail: Detail) {}

    pub(crate) fn on_key(&mut self, key: PopupKey, _cx: &PopupCx) -> PopupOutcome {
        match key {
            PopupKey::Esc => PopupOutcome::Close,
            _ => PopupOutcome::None,
        }
    }

    pub(crate) fn on_result(&mut self, _result: RunResult) {}

    pub(crate) fn pane(&self) -> PopupPane {
        PopupPane::List
    }

    pub(crate) fn render(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        super::draw_loading(frame, area, theme);
    }

    pub(crate) fn hint(&self, _width: u16) -> &'static str {
        super::CLOSE_HINT
    }
}
