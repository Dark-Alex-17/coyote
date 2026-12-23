use super::*;
use std::pin::Pin;

/// Accepts exactly what a screen job runs a core as: a boxed future that is `Send` and
/// borrows only its `CoreCx`.
pub(in crate::repl::mesh) fn fits_a_screen_job<F>(_core: F)
where
    F: for<'a> FnOnce(CoreCx<'a>) -> Pin<Box<dyn Future<Output = Result<CoreOutcome>> + Send + 'a>>
        + Send
        + 'static,
{
}

#[test]
fn the_config_and_status_cores_fit_a_screen_job() {
    fits_a_screen_job(|cx| Box::pin(async move { status_core(&cx, Consent::Yes).await }));
    fits_a_screen_job(|cx| {
        Box::pin(async move { status_objective_core(&cx, Some("ship it"), Consent::Yes).await })
    });
    fits_a_screen_job(|cx| {
        Box::pin(async move { status_objective_core(&cx, None, Consent::Yes).await })
    });
    fits_a_screen_job(|cx| Box::pin(async move { show_config_core(&cx, Consent::Yes).await }));
    fits_a_screen_job(|cx| {
        Box::pin(async move {
            rotate_identity_core(&cx, Consent::Token("rotate-key".to_string())).await
        })
    });
}
