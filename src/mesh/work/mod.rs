#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the worker does not lay out work areas yet")
)]
pub(crate) mod area;
pub(crate) mod constants;
pub(crate) mod fields;
pub(crate) mod isolation;
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the work stores are not wired in yet")
)]
pub(crate) mod store;
