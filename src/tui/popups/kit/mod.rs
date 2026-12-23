//! The widgets the pop-ups are built from: a filtered list, a detail
//! pane, the list-and-detail hub, a tab strip, an action list, a form, a
//! confirmation dialog and the frame around them.

pub(crate) mod actions;
pub(crate) mod detail;
pub(crate) mod dialog;
pub(crate) mod form;
pub(crate) mod frame;
pub(crate) mod hub;
pub(crate) mod list;
pub(crate) mod tabs;

pub(crate) use detail::{Banner, BannerKind};
