//! The work protocol's fixed limits and defaults (spec Appendix B), each defined once.

#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "no caller until the worker and requester read these limits"
    )
)]

pub(crate) const WORK_PROFILE_MAX_CHARS: usize = 32;
pub(crate) const WORK_PROFILES_MAX: usize = 16;
pub(crate) const WORK_PARAMS_MAX: usize = 8;
pub(crate) const WORK_PARAM_NAME_MAX_CHARS: usize = 32;
pub(crate) const WORK_PARAM_VALUES_MAX: usize = 8;
pub(crate) const WORK_PARAM_VALUE_MAX_CHARS: usize = 32;
pub(crate) const WORK_CARD_MAX_BYTES: usize = 4096;
pub(crate) const WORK_MAX_CONCURRENT_DEFAULT: usize = 1;
pub(crate) const WORK_MAX_QUEUED_PER_IDENTITY_DEFAULT: usize = 4;
pub(crate) const WORK_QUEUE_MAX: usize = 16;
pub(crate) const WORK_MAX_TOKENS_PER_WINDOW_DEFAULT: u64 = 2_000_000;
/// US dollars; 0.0 is no cost ceiling.
pub(crate) const WORK_MAX_COST_PER_WINDOW_DEFAULT: f64 = 0.0;
pub(crate) const WORK_WINDOW_SECS: u64 = 86_400;
pub(crate) const WORK_RUN_TIMEOUT_DEFAULT_SECS: u64 = 3_600;
/// Seconds a requester refused for capacity is told to wait.
pub(crate) const WORK_RETRY_AFTER_CAPACITY: u64 = 600;
pub(crate) const WORK_PROGRESS_MIN_INTERVAL_SECS: u64 = 60;
pub(crate) const WORK_CANCEL_GRACE_SECS: u64 = 30;
pub(crate) const WORK_SESSION_MAX_PER_IDENTITY: usize = 8;
pub(crate) const WORK_SESSION_TTL_SECS: u64 = 2_592_000;
pub(crate) const WORK_ARTIFACT_GRANT_TTL_SECS: u64 = 604_800;
pub(crate) const WORK_ARTIFACT_GRANT_USES: usize = 3;
pub(crate) const WORK_ARTIFACT_MAX_BYTES_PER_IDENTITY: u64 = 268_435_456;

/// Records the work queue holds, tombstones included, before it admits no more. Not a
/// spec value: a record stays under 1 KiB with every id at its cap, so this keeps the
/// queue file at a quarter of `WORK_QUEUE_MAX_BYTES` and a cancel or tombstone always fits.
pub(crate) const WORK_HELD_MAX: usize = 4_096;
/// The same bound for one requester identity, so one requester cannot fill the queue.
pub(crate) const WORK_HELD_MAX_PER_IDENTITY: usize = 512;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_constant_holds_its_spec_value() {
        assert_eq!(WORK_PROFILE_MAX_CHARS, 32);
        assert_eq!(WORK_PROFILES_MAX, 16);
        assert_eq!(WORK_PARAMS_MAX, 8);
        assert_eq!(WORK_PARAM_NAME_MAX_CHARS, 32);
        assert_eq!(WORK_PARAM_VALUES_MAX, 8);
        assert_eq!(WORK_PARAM_VALUE_MAX_CHARS, 32);
        assert_eq!(WORK_CARD_MAX_BYTES, 4096);
        assert_eq!(WORK_MAX_CONCURRENT_DEFAULT, 1);
        assert_eq!(WORK_MAX_QUEUED_PER_IDENTITY_DEFAULT, 4);
        assert_eq!(WORK_QUEUE_MAX, 16);
        assert_eq!(WORK_MAX_TOKENS_PER_WINDOW_DEFAULT, 2_000_000);
        assert_eq!(WORK_MAX_COST_PER_WINDOW_DEFAULT, 0.0);
        assert_eq!(WORK_WINDOW_SECS, 86_400);
        assert_eq!(WORK_RUN_TIMEOUT_DEFAULT_SECS, 3_600);
        assert_eq!(WORK_RETRY_AFTER_CAPACITY, 600);
        assert_eq!(WORK_PROGRESS_MIN_INTERVAL_SECS, 60);
        assert_eq!(WORK_CANCEL_GRACE_SECS, 30);
        assert_eq!(WORK_SESSION_MAX_PER_IDENTITY, 8);
        assert_eq!(WORK_SESSION_TTL_SECS, 2_592_000);
        assert_eq!(WORK_ARTIFACT_GRANT_TTL_SECS, 604_800);
        assert_eq!(WORK_ARTIFACT_GRANT_USES, 3);
        assert_eq!(WORK_ARTIFACT_MAX_BYTES_PER_IDENTITY, 268_435_456);
    }
}
