#[cfg_attr(
    not(test),
    expect(dead_code, reason = "no caller until the status card carries work")
)]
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
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the worker does not compile profiles yet")
)]
pub(crate) mod profile;
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "no caller until the worker accepts tasks")
)]
pub(crate) mod sessions;
pub(crate) mod store;
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the task lifecycle is not wired in yet")
)]
pub(crate) mod task;
