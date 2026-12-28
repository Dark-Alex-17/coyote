//! The replies a worker sends about a task. Each reply's id derives from the task id, so a
//! resend after a crash carries the id the first send did and the requester drops it.

use crate::mesh::message::{Disposition, OutboundPeer, PartLimits, PeerKind, RawPart, SendError};
use crate::mesh::refusal_reply;
use crate::mesh::work::fields::{AcceptedFields, FailureReason, ProgressFields};
use crate::mesh::work::task::{
    TerminalOutcome, accepted_reply_id, started_notice_id, terminal_reply_id,
};

use serde_json::{Value, json};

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
/// other outcome carries its own text. A refusal reads as the node's own refusal replies
/// do, except that a plain refusal names no wait: waiting does not change how the same
/// task is answered.
pub(crate) fn terminal_reply(
    task_id: &str,
    thread: &str,
    outcome: &TerminalOutcome,
    answer: &str,
) -> Result<OutboundPeer, SendError> {
    let reply = match (outcome, outcome.peer_refusal()) {
        (TerminalOutcome::Refused(_), Some(refusal)) => closing(
            task_id,
            thread,
            refusal.reason.peer_text(refusal.window),
            Some(json!({"refusal": refusal.reason.as_str()})),
            Disposition::Refused,
        )?,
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
    use crate::mesh::work::fields::{FieldsRefusal, SessionFlag};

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
    fn a_profile_refusal_names_its_reason_and_no_wait() {
        for refusal in [FieldsRefusal::NoProfile, FieldsRefusal::InvalidParams] {
            let reply = terminal(&refusal.into());
            assert_eq!(reply.disposition, Some(Disposition::Refused));
            assert_eq!(reply.retry_after, None);
            assert_eq!(reply.fields, Some(json!({"refusal": refusal.as_str()})));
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

    #[cfg(unix)]
    mod over_the_mesh {
        use super::*;
        use crate::mesh::message::{
            LxmfPeer, PeerLxmf, PeerVia, from_request_body, received_reply,
        };
        use crate::mesh::request::{MESSAGE_PATH, OriginName, Reply};
        use crate::mesh::test_support::network::*;
        use crate::mesh::test_support::wait_until;

        /// Node B answers on the link, so the notice goes direct and B sees it once.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn the_started_notice_reaches_the_requester_once_over_a_link() {
            let pair = NodePair::start_with("worker-started-notice-link", |_| {}, trusting_b).await;
            pair.introduce_b_to_a().await;
            let b_instance = pair.responder.desc.address_hash.to_hex_string();
            let notice = started_notice(TASK, THREAD).unwrap();
            pair.recorder_b
                .queue(Script::Reply(Reply::Value(received_reply(&notice.id))));

            let sent = pair
                .node_a
                .send_peer_with(&b_instance, &notice, peer_send_options())
                .await
                .unwrap();

            assert_eq!(sent.via, PeerVia::Direct);
            wait_until("node B to receive the started notice", || {
                pair.recorder_b.seen_on(MESSAGE_PATH).len() == 1
            })
            .await;
            pair.recorder_b
                .assert_only_a_card_fetch_besides(MESSAGE_PATH);
            let (_, body) = pair.recorder_b.seen_on(MESSAGE_PATH).remove(0);
            let received = from_request_body(&body).unwrap();
            assert_eq!(received.kind, PeerKind::Message);
            assert_eq!(received.id, started_notice_id(TASK));
            assert_eq!(received.in_reply_to.as_deref(), Some(TASK));
            assert_eq!(received.thread.as_deref(), Some(THREAD));
            assert_eq!(received.disposition, None);
            assert_eq!(received.fields, Some(json!({"work": {}})));
            pair.stop_node_a().await;
        }

        /// Node B has a path but never answers, so node A stores the notice with the
        /// propagation node, and the node holds exactly that one message.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn the_started_notice_is_stored_once_when_the_requester_is_unreachable() {
            let (pair, mut node) =
                pair_with_propagation_node_trusting("worker-started-notice-stored", trusting_b)
                    .await;
            pair.introduce_b_to_a().await;
            let b_instance = pair.responder.desc.address_hash.to_hex_string();
            pair.recorder_b.queue(Script::Hang);
            let notice = started_notice(TASK, THREAD).unwrap();

            let sent = pair
                .node_a
                .send_peer_with(&b_instance, &notice, peer_send_options())
                .await
                .unwrap();

            assert_eq!(sent.via, PeerVia::StoreAndForward);
            let received = node.next_received().await;
            let stored = stored_peer(
                received.bytes(),
                &pair.responder.identity,
                &pair.a_desc.identity,
            );
            assert_eq!(
                stored,
                PeerLxmf::Peer(Box::new(LxmfPeer {
                    name_hash: OriginName::of(&pair.a_desc.name).0,
                    kind: PeerKind::Message,
                    id: started_notice_id(TASK),
                    in_reply_to: Some(TASK.to_string()),
                    title: Some(String::new()),
                    content: STARTED_TEXT.to_string(),
                    content_lossy: false,
                    fields: Some(json!({"work": {}})),
                    thread: Some(THREAD.to_string()),
                    disposition: None,
                    retry_after: None,
                    parts: Vec::new(),
                    dropped_parts: 0,
                }))
            );
            node.nothing_else_received();
            pair.stop_node_a().await;
            node.stop().await;
        }
    }
}
