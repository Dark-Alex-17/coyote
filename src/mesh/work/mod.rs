#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the work stores are not wired in yet")
)]
pub(crate) mod store;
