//! Answering peers' `/artifact` requests.
#![cfg_attr(
    not(test),
    allow(dead_code, reason = "the request dispatch to this lands later")
)]
