#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the worker does not lay out work areas yet")
)]
pub(crate) mod area;
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "no caller until the worker admits tasks")
)]
pub(crate) mod budget;
pub(crate) mod card;
pub(crate) mod constants;
pub(crate) mod fields;
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "no caller until the trust file stores work grants"
    )
)]
pub(crate) mod grant;
pub(crate) mod isolation;
pub(crate) mod profile;
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "no caller until a command edits the worker profiles")
)]
pub(crate) mod profile_edit;
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "no caller until the worker admits tasks")
)]
pub(crate) mod queue;
pub(crate) mod requester;
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "no caller until the worker accepts tasks")
)]
pub(crate) mod sessions;
pub(crate) mod store;
pub(crate) mod task;
