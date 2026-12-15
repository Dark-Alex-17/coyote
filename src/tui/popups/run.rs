//! The jobs a pop-up's actions run.
#![allow(dead_code)] // `TASK-1138` replaces this placeholder

use crate::config::RequestContext;
use std::future::Future;
use std::pin::Pin;

/// An action built in an area's file; its `Ok` text becomes the pop-up's
/// ok banner.
pub(crate) type TypedJob = Box<
    dyn for<'a> FnOnce(
            &'a mut RequestContext,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<String>> + Send + 'a>>
        + Send,
>;

pub(crate) enum PopupJob {
    /// A REPL line, run exactly as if it had been typed.
    Line(String),
    Call(TypedJob),
}
