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
    use crate::mesh::limits::RefusalReason;
    use crate::mesh::message::PEER_ID_MAX_CHARS;
    use crate::mesh::work::fields::{FailureReason, SessionFlag};
    use crate::mesh::work::grant::UsdAmount;
    use crate::mesh::work::queue::WORK_QUEUE_MAX_BYTES;
    use crate::mesh::work::task::{TaskEvent, TaskRecord, TaskUsage, TerminalOutcome};
    use serde_json::json;

    /// The bytes `record` adds to the queue file, which is written pretty-printed.
    fn queue_file_bytes(record: &TaskRecord) -> usize {
        let file = |tasks: Vec<&TaskRecord>| {
            serde_json::to_vec_pretty(&json!({ "tasks": tasks }))
                .unwrap()
                .len()
        };
        file(vec![record]) - file(Vec::new())
    }

    /// A record with every id at its cap and every number at its widest.
    fn widest_record() -> TaskRecord {
        let id = "i".repeat(PEER_ID_MAX_CHARS);
        let hash = "f".repeat(32);
        let mut record = TaskRecord::admit(
            id.clone(),
            hash.clone(),
            hash,
            id,
            "p".repeat(WORK_PROFILE_MAX_CHARS),
            u64::MAX,
            Some(u64::MAX),
        );
        record.record_usage(TaskUsage {
            tokens: u64::MAX,
            cost_usd: UsdAmount::new(f64::MAX).unwrap(),
            at: u64::MAX,
        });
        record
    }

    #[test]
    fn the_held_bounds_keep_the_queue_file_at_a_quarter_of_its_cap() {
        const { assert!(WORK_HELD_MAX_PER_IDENTITY < WORK_HELD_MAX) };

        let mut widest = 0;
        let mut running = widest_record();
        for event in [
            TaskEvent::Accept {
                session: SessionFlag::Resumed,
                position: Some(u64::MAX),
            },
            TaskEvent::Submit { run_id: u64::MAX },
            TaskEvent::Start {
                started_at: u64::MAX,
            },
            TaskEvent::Cancel {
                deadline: u64::MAX,
                reason: FailureReason::Undecodable,
            },
        ] {
            running.apply(event).unwrap();
            widest = widest.max(queue_file_bytes(&running));
        }
        for reason in RefusalReason::ALL {
            let mut ended = widest_record();
            let outcome = TerminalOutcome::BudgetExhausted {
                reason,
                retry_after: u64::MAX,
            };
            ended.apply(TaskEvent::Finish(outcome)).unwrap();
            widest = widest.max(queue_file_bytes(&ended));
        }

        assert!(widest <= 1024, "{widest}");
        assert!((WORK_HELD_MAX * widest) as u64 <= WORK_QUEUE_MAX_BYTES / 4);
    }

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

    #[test]
    fn every_worker_config_cap_equals_its_wire_cap() {
        use crate::config::mesh_config::{
            WORKER_PARAM_NAME_MAX_CHARS, WORKER_PARAM_VALUE_MAX_CHARS, WORKER_PARAM_VALUES_MAX,
            WORKER_PROFILE_NAME_MAX_CHARS, WORKER_PROFILE_PARAMS_MAX, WORKER_PROFILES_MAX,
        };
        assert_eq!(WORKER_PROFILES_MAX, WORK_PROFILES_MAX);
        assert_eq!(WORKER_PROFILE_NAME_MAX_CHARS, WORK_PROFILE_MAX_CHARS);
        assert_eq!(WORKER_PROFILE_PARAMS_MAX, WORK_PARAMS_MAX);
        assert_eq!(WORKER_PARAM_NAME_MAX_CHARS, WORK_PARAM_NAME_MAX_CHARS);
        assert_eq!(WORKER_PARAM_VALUES_MAX, WORK_PARAM_VALUES_MAX);
        assert_eq!(WORKER_PARAM_VALUE_MAX_CHARS, WORK_PARAM_VALUE_MAX_CHARS);
    }
}
