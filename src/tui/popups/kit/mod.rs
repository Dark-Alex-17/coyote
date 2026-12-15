//! The widgets the pop-ups are built from: a filtered list, a detail
//! pane, an action list, a form, a confirmation dialog and the frame
//! around them.

mod actions;
mod detail;
mod dialog;
mod form;
mod frame;
mod list;

pub(crate) use detail::{Banner, BannerKind};
#[cfg(test)]
pub(crate) use detail::{DetailPane, DetailView};
