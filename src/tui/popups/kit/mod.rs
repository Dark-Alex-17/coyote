//! The widgets the pop-ups are built from: a filtered list, a detail
//! pane, an action list, a form, a confirmation dialog and the frame
//! around them.

pub(crate) mod actions;
pub(crate) mod detail;
mod dialog;
mod form;
pub(crate) mod frame;
pub(crate) mod list;

#[cfg(test)]
pub(crate) use actions::{Action, ActionList, ActionListView};
pub(crate) use detail::{Banner, BannerKind};
#[cfg(test)]
pub(crate) use detail::{DetailPane, DetailView};
