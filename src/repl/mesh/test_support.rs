use super::*;
use std::pin::Pin;

/// Accepts exactly what a screen job runs a core as: a boxed future that is `Send` and
/// borrows only its `CoreCx`.
pub(super) fn fits_a_screen_job<F>(_core: F)
where
    F: for<'a> FnOnce(CoreCx<'a>) -> Pin<Box<dyn Future<Output = Result<CoreOutcome>> + Send + 'a>>
        + Send
        + 'static,
{
}
