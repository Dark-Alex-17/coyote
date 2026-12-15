//! The widgets the pop-ups are built from: a filtered list, a detail
//! pane, an action list, a form, a confirmation dialog and the frame
//! around them.

mod actions;
mod detail;
mod dialog;
mod form;
mod frame;
mod list;

#[cfg(test)]
pub(crate) use actions::ActionListView;
pub(crate) use actions::{Action, ActionList};
pub(crate) use detail::{Banner, BannerKind};
pub(crate) use detail::{DetailPane, DetailView, Section};
pub(crate) use dialog::{Dialog, DialogAnswer, DialogOption, DialogView};
pub(crate) use form::{Field, FormState, FormView, Secret, Value};
pub(crate) use frame::{Fold, HintLadder, HubFrame, hint_line, hub_frame, hub_panes};
pub(crate) use list::{Column, FilterList, FilterListView, ListItem, ListRow};
