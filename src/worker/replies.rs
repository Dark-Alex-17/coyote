//! The replies a worker sends about a task. Each reply's id derives from the task id, so a
//! resend after a crash carries the id the first send did and the requester drops it.

use crate::mesh::message::{Disposition, OutboundPeer, PartLimits, PeerKind, RawPart, SendError};
use crate::mesh::refusal_reply;
use crate::mesh::work::fields::{AcceptedFields, FailureReason, ProgressFields};
use crate::mesh::work::task::{
    TerminalOutcome, accepted_reply_id, started_notice_id, terminal_reply_id,
};

use serde_json::Value;

const ACCEPTED_TEXT: &str = "This session took on the task; its result follows in a later reply.";
const STARTED_TEXT: &str = "This session started the task; its result follows in a later reply.";

pub(crate) fn accepted_reply(
    task_id: &str,
    thread: &str,
    accepted: AcceptedFields,
) -> Result<OutboundPeer, SendError> {
    let reply = closing(
        task_id,
        thread,
        ACCEPTED_TEXT,
        Some(accepted.to_fields()),
        Disposition::Accepted,
    )?;
    Ok(OutboundPeer {
        id: accepted_reply_id(task_id),
        ..reply
    })
}

/// The progress notice sent once the task's run starts. It is a `message` in reply to the
/// task rather than a `reply`, so it carries no disposition and closes nothing.
pub(crate) fn started_notice(task_id: &str, thread: &str) -> Result<OutboundPeer, SendError> {
    let notice = OutboundPeer::new(
        PeerKind::Message,
        STARTED_TEXT,
        None,
        Some(task_id),
        Some(ProgressFields::default().to_fields()),
    )?
    .with_thread(Some(thread.to_string()))?;
    Ok(OutboundPeer {
        id: started_notice_id(task_id),
        ..notice
    })
}

/// The one reply that closes a task. `answer` is the text of an `Answered` outcome; every
/// other outcome carries its own text. A refusal reads exactly as the node's own refusal
/// replies do.
pub(crate) fn terminal_reply(
    task_id: &str,
    thread: &str,
    outcome: &TerminalOutcome,
    answer: &str,
) -> Result<OutboundPeer, SendError> {
    let reply = match (outcome, outcome.peer_refusal()) {
        (_, Some(refusal)) => refusal_reply(task_id, Some(thread), &refusal)?,
        (TerminalOutcome::Failed(reason), None) => closing(
            task_id,
            thread,
            failure_text(*reason),
            Some(reason.to_fields()),
            Disposition::Failed,
        )?,
        (_, None) => closing(task_id, thread, answer, None, outcome.disposition())?,
    };
    Ok(OutboundPeer {
        id: terminal_reply_id(task_id),
        ..reply
    })
}

/// `terminal_reply` for an `Answered` outcome that carries `parts`, refused when a part
/// breaks a rule under `limits`.
pub(crate) fn answered_reply(
    task_id: &str,
    thread: &str,
    answer: &str,
    parts: Vec<RawPart>,
    limits: &PartLimits,
) -> Result<OutboundPeer, SendError> {
    let reply = OutboundPeer::with_parts(
        PeerKind::Reply,
        answer,
        None,
        Some(task_id),
        None,
        parts,
        limits,
    )?
    .with_thread(Some(thread.to_string()))?
    .with_disposition(TerminalOutcome::Answered {}.disposition(), None);
    Ok(OutboundPeer {
        id: terminal_reply_id(task_id),
        ..reply
    })
}

fn closing(
    task_id: &str,
    thread: &str,
    content: &str,
    fields: Option<Value>,
    disposition: Disposition,
) -> Result<OutboundPeer, SendError> {
    Ok(
        OutboundPeer::new(PeerKind::Reply, content, None, Some(task_id), fields)?
            .with_thread(Some(thread.to_string()))?
            .with_disposition(disposition, None),
    )
}

fn failure_text(reason: FailureReason) -> &'static str {
    match reason {
        FailureReason::RunTimeout => "The task ran past its time limit and was stopped.",
        FailureReason::Cancelled => "The task was cancelled.",
        FailureReason::Truncated => {
            "The task's text was cut short on the way here, so it was not run."
        }
        FailureReason::Undecodable => {
            "The task's text arrived as bytes that are not UTF-8, so it was not run."
        }
        FailureReason::Expired => "The task expired before it could run.",
        FailureReason::Interrupted => "The task was interrupted when this session restarted.",
        FailureReason::Error => "This session could not run the task.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::limits::RefusalReason;
    use crate::mesh::work::constants::WORK_RETRY_AFTER_CAPACITY;
    use crate::mesh::work::fields::{FieldsRefusal, SessionFlag};
    use serde_json::json;

    const TASK: &str = "t0001abc";
    const THREAD: &str = "th0001abc";

    fn terminal(outcome: &TerminalOutcome) -> OutboundPeer {
        terminal_reply(TASK, THREAD, outcome, "The build passes now.").unwrap()
    }

    fn every_outcome() -> Vec<TerminalOutcome> {
        let mut outcomes = vec![
            TerminalOutcome::Answered {},
            FieldsRefusal::NoProfile.into(),
            FieldsRefusal::InvalidParams.into(),
            TerminalOutcome::BudgetExhausted {
                reason: RefusalReason::TokenCeiling,
                retry_after: 7_200,
            },
        ];
        outcomes.extend(FailureReason::ALL.map(TerminalOutcome::from));
        outcomes
    }

    #[test]
    fn every_reply_closes_the_task_on_its_thread_under_a_stable_id() {
        for outcome in every_outcome() {
            let first = terminal(&outcome);
            let again = terminal(&outcome);
            assert_eq!(first.id, again.id, "{outcome:?}");
            assert_eq!(first.id, terminal_reply_id(TASK), "{outcome:?}");
            assert_eq!(first.kind, PeerKind::Reply);
            assert_eq!(first.in_reply_to.as_deref(), Some(TASK));
            assert_eq!(first.thread.as_deref(), Some(THREAD));
            assert_eq!(
                first.disposition,
                Some(outcome.disposition()),
                "{outcome:?}"
            );
            assert!(!first.content.is_empty(), "{outcome:?}");
        }
    }

    #[test]
    fn the_accepted_reply_carries_the_session_under_an_id_of_its_own() {
        let accepted = AcceptedFields {
            session: SessionFlag::Resumed,
            queue_position: None,
        };
        let reply = accepted_reply(TASK, THREAD, accepted).unwrap();

        assert_eq!(reply.id, accepted_reply(TASK, THREAD, accepted).unwrap().id);
        assert_ne!(reply.id, terminal_reply_id(TASK));
        assert_eq!(reply.disposition, Some(Disposition::Accepted));
        assert_eq!(reply.retry_after, None);
        assert_eq!(reply.in_reply_to.as_deref(), Some(TASK));
        assert_eq!(reply.thread.as_deref(), Some(THREAD));
        assert_eq!(reply.fields, Some(json!({"work": {"session": "resumed"}})));
    }

    #[test]
    fn the_started_notice_is_a_message_on_the_tasks_thread_under_an_id_of_its_own() {
        let notice = started_notice(TASK, THREAD).unwrap();

        assert_eq!(notice.id, started_notice(TASK, THREAD).unwrap().id);
        assert_eq!(notice.id, started_notice_id(TASK));
        assert_eq!(notice.kind, PeerKind::Message);
        assert_eq!(notice.disposition, None);
        assert_eq!(notice.retry_after, None);
        assert_eq!(notice.in_reply_to.as_deref(), Some(TASK));
        assert_eq!(notice.thread.as_deref(), Some(THREAD));
        assert_eq!(notice.content, STARTED_TEXT);
        assert_eq!(notice.fields, Some(json!({"work": {}})));
    }

    #[test]
    fn an_answer_carries_its_text_and_no_fields() {
        let reply = terminal(&TerminalOutcome::Answered {});
        assert_eq!(reply.content, "The build passes now.");
        assert_eq!(reply.fields, None);
        assert_eq!(reply.retry_after, None);
    }

    #[test]
    fn a_failure_names_its_reason_in_the_work_fields() {
        for reason in FailureReason::ALL {
            let reply = terminal(&reason.into());
            assert_eq!(reply.disposition, Some(Disposition::Failed));
            assert_eq!(
                reply.fields,
                Some(json!({"work": {"failure": reason.as_str()}})),
                "{reason:?}"
            );
            assert_eq!(reply.content, failure_text(reason));
        }
    }

    #[test]
    fn a_profile_refusal_waits_out_capacity() {
        for refusal in [FieldsRefusal::NoProfile, FieldsRefusal::InvalidParams] {
            let reply = terminal(&refusal.into());
            assert_eq!(reply.disposition, Some(Disposition::Refused));
            assert_eq!(reply.retry_after, Some(WORK_RETRY_AFTER_CAPACITY as u32));
            assert_eq!(
                reply.fields,
                Some(json!({
                    "refusal": refusal.as_str(),
                    "retry_after_secs": WORK_RETRY_AFTER_CAPACITY,
                }))
            );
        }
    }

    #[test]
    fn a_ceiling_names_the_day_window_and_waits_until_it_ends() {
        for (reason, day_text) in [
            (
                RefusalReason::TokenCeiling,
                "This session has spent as many model tokens on you as it allows in the last 24 hours; try again when the day is up.",
            ),
            (
                RefusalReason::CostCeiling,
                "This session has spent as much on you as it allows in the last 24 hours; try again when the day is up.",
            ),
        ] {
            let reply = terminal(&TerminalOutcome::BudgetExhausted {
                reason,
                retry_after: 82_800,
            });
            assert_eq!(reply.disposition, Some(Disposition::BudgetExhausted));
            assert_eq!(reply.content, day_text);
            assert_eq!(reply.retry_after, Some(82_800));
            assert_eq!(
                reply.fields,
                Some(json!({"refusal": reason.as_str(), "retry_after_secs": 82_800}))
            );
        }
    }
}
