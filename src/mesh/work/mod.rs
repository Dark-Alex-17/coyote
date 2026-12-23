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
    expect(dead_code, reason = "the work stores are not wired in yet")
)]
pub(crate) mod store;
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the task lifecycle is not wired in yet")
)]
pub(crate) mod task;
