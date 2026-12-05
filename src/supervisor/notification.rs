use fmt::{Debug, Formatter};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fmt;

pub(crate) const USER_MESSAGE_EVENT: &str = "user_message";
/// What a tool result's notifications tell the model when background tasks
/// have finished.
pub(crate) const TASK_NOTIFICATION_INSTRUCTION: &str =
    "Background tasks have finished; collect each result with its next_action command.";

macro_rules! replying_keeps_the_turn {
    () => {
        "Replying does not end your turn: write the reply, then keep working in the same response."
    };
}

macro_rules! thinking_is_hidden {
    () => {
        "Write the reply as response text; your thinking is not shown to the user. "
    };
}

macro_rules! mid_turn_reply_rule {
    () => {
        concat!(
            "Reply to it in text now, before any other tool call. ",
            thinking_is_hidden!(),
            replying_keeps_the_turn!()
        )
    };
}

/// How the model must answer a message the user typed mid-turn.
pub(crate) const MID_TURN_REPLY_RULE: &str = mid_turn_reply_rule!();
/// `MID_TURN_REPLY_RULE` for several messages at once.
const MID_TURN_REPLY_RULE_PLURAL: &str = concat!(
    "Reply to them in text now, before any other tool call. ",
    thinking_is_hidden!(),
    replying_keeps_the_turn!()
);

/// Heads the user turn that carries a single mid-turn message.
pub(crate) const USER_TURN_HEADER: &str = concat!(
    "[The user sent you this message while you were working. ",
    mid_turn_reply_rule!(),
    "]"
);
/// `USER_TURN_HEADER` for `count` messages, numbered below it.
pub(crate) fn user_turn_header_plural(count: usize) -> String {
    format!(
        "[The user sent you these {count} messages while you were working, oldest first. \
         {MID_TURN_REPLY_RULE_PLURAL}]"
    )
}
/// `USER_TURN_HEADER` without the reply instruction, for a message an
/// earlier round already asked the model to answer.
pub(crate) const USER_TURN_RECORD_HEADER: &str =
    "[Earlier in this turn the user sent this message while you were working.]";
/// `USER_TURN_RECORD_HEADER` for `count` messages, numbered below it.
pub(crate) fn user_turn_record_header_plural(count: usize) -> String {
    format!(
        "[Earlier in this turn the user sent these {count} messages while you were working, \
         oldest first.]"
    )
}

/// What a tool result's notifications tell the model when the user typed a
/// message mid-turn.
pub(crate) const USER_MESSAGE_INSTRUCTION: &str = concat!(
    "The user sent you a message while you were working (its text is in \
     system_notifications). ",
    mid_turn_reply_rule!()
);
/// `USER_MESSAGE_INSTRUCTION` for a message whose images ride on the result.
pub(crate) const USER_MESSAGE_WITH_IMAGES_INSTRUCTION: &str = concat!(
    "The user sent you a message while you were working (its text is in \
     system_notifications; its images are attached to this result). ",
    mid_turn_reply_rule!()
);
/// `USER_MESSAGE_INSTRUCTION` for a message with images, sent to a model
/// that takes no user content after tool results (see
/// `Model::accepts_user_after_tool`). The chat-completions and Gemini
/// serializers then drop the images while Claude, Bedrock and Responses keep
/// them in the tool result, so the wording holds either way.
pub(crate) const USER_MESSAGE_IMAGES_MAY_BE_DROPPED_INSTRUCTION: &str = concat!(
    "The user sent you a message while you were working (its text is in \
     system_notifications; its images may not have been sent to this model). ",
    mid_turn_reply_rule!()
);

/// One entry of the `system_notifications` channel, delivered to the context
/// that owns the queue by merging onto the last tool result of a batch.
#[derive(Clone)]
pub enum SystemNotification {
    /// A background task reached a terminal state.
    Task {
        event: &'static str,
        id: String,
        tool_or_agent: String,
        status: &'static str,
        next_action: String,
    },
    /// Text the user typed while a turn was running, handed to the model at
    /// the next tool-round boundary, with the paths of the images pasted
    /// into it; its `[Image #N]` names the Nth.
    UserMessage { text: String, images: Vec<String> },
}

impl SystemNotification {
    #[cfg(test)]
    pub fn user_message(text: impl Into<String>) -> Self {
        Self::UserMessage {
            text: text.into(),
            images: Vec::new(),
        }
    }

    pub fn to_value(&self) -> Value {
        match self {
            Self::Task {
                event,
                id,
                tool_or_agent,
                status,
                next_action,
            } => json!({
                "event": event,
                "id": id,
                "tool_or_agent": tool_or_agent,
                "status": status,
                "next_action": next_action,
            }),
            Self::UserMessage { text, .. } => {
                let mut value = json!({
                    "event": USER_MESSAGE_EVENT,
                    "text": text,
                });
                let images = self.named_images().len();
                if images > 0 {
                    value["images"] = json!(images);
                }
                value
            }
        }
    }

    /// The pasted images a user message's placeholders name, once per
    /// placeholder and in the order they appear, as a line sent after the
    /// turn attaches them. Empty for a task event.
    pub fn named_images(&self) -> Vec<&str> {
        self.numbered_images()
            .into_iter()
            .map(|(_, path)| path)
            .collect()
    }

    /// `named_images`, each with the N of the `[Image #N]` that named it.
    pub fn numbered_images(&self) -> Vec<(usize, &str)> {
        match self {
            Self::UserMessage { text, images } => {
                crate::repl::recorded_placeholder_indices(text, images.len())
                    .map(|(_, index)| (index + 1, images[index].as_str()))
                    .collect()
            }
            Self::Task { .. } => Vec::new(),
        }
    }

    #[cfg(test)]
    pub fn event(&self) -> &'static str {
        match self {
            Self::Task { event, .. } => event,
            Self::UserMessage { .. } => USER_MESSAGE_EVENT,
        }
    }

    /// The task id a notification points the model at; a user message has none.
    pub fn id(&self) -> Option<&str> {
        match self {
            Self::Task { id, .. } => Some(id),
            Self::UserMessage { .. } => None,
        }
    }
}

pub fn job_notification(id: &str, tool: &str, success: bool) -> SystemNotification {
    SystemNotification::Task {
        event: if success {
            "job_completed"
        } else {
            "job_failed"
        },
        id: id.to_string(),
        tool_or_agent: tool.to_string(),
        status: if success { "success" } else { "failed" },
        next_action: format!("job__collect --id {id} for output"),
    }
}

pub fn agent_notification(id: &str, agent_name: &str, success: bool) -> SystemNotification {
    SystemNotification::Task {
        event: if success {
            "agent_completed"
        } else {
            "agent_failed"
        },
        id: id.to_string(),
        tool_or_agent: agent_name.to_string(),
        status: if success { "success" } else { "failed" },
        next_action: format!("agent__collect --id {id} for output"),
    }
}

/// Completion events for background work started by ONE context. Unlike the
/// escalation queue (shared, root-owned), every context owns a fresh queue:
/// a queue shared between parent and child would race their drains and
/// deliver one context's events into the other's transcript.
pub struct NotificationQueue {
    pending: parking_lot::Mutex<Vec<SystemNotification>>,
}

impl NotificationQueue {
    pub fn new() -> Self {
        Self {
            pending: parking_lot::Mutex::new(Vec::new()),
        }
    }

    pub fn push(&self, notification: SystemNotification) {
        self.pending.lock().push(notification);
    }

    pub fn drain(&self) -> Vec<SystemNotification> {
        std::mem::take(&mut *self.pending.lock())
    }

    /// Whether a message the user sent mid-turn is waiting for the model.
    pub fn has_user_message(&self) -> bool {
        self.pending
            .lock()
            .iter()
            .any(|notification| matches!(notification, SystemNotification::UserMessage { .. }))
    }

    /// Removes and returns, in order, the entries `take` accepts; the rest
    /// stay in place. One lock, so a concurrent drain sees either the whole
    /// queue or the kept remainder, never a half-moved one.
    pub fn take_where(
        &self,
        mut take: impl FnMut(&SystemNotification) -> bool,
    ) -> Vec<SystemNotification> {
        let mut pending = self.pending.lock();
        let mut taken = Vec::new();
        let mut index = 0;
        while index < pending.len() {
            if take(&pending[index]) {
                taken.push(pending.remove(index));
            } else {
                index += 1;
            }
        }
        taken
    }

    /// Removes and returns the newest entry `matches` accepts, if any.
    pub fn take_last_where(
        &self,
        matches: impl FnMut(&SystemNotification) -> bool,
    ) -> Option<SystemNotification> {
        let mut pending = self.pending.lock();
        let index = pending.iter().rposition(matches)?;
        Some(pending.remove(index))
    }

    pub fn take_ids(&self, ids: &HashSet<&str>) -> Vec<SystemNotification> {
        let mut pending = self.pending.lock();
        let (taken, kept) = std::mem::take(&mut *pending)
            .into_iter()
            .partition(|n| n.id().is_some_and(|id| ids.contains(id)));
        *pending = kept;
        taken
    }
}

impl Default for NotificationQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl Debug for NotificationQueue {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let count = self.pending.lock().len();
        f.debug_struct("NotificationQueue")
            .field("pending_count", &count)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_message_instructions_end_with_the_mid_turn_reply_rule() {
        assert_eq!(
            MID_TURN_REPLY_RULE,
            "Reply to it in text now, before any other tool call. Write the reply as response \
             text; your thinking is not shown to the user. Replying does not end your turn: \
             write the reply, then keep working in the same response."
        );
        assert!(MID_TURN_REPLY_RULE.contains("your thinking is not shown to the user"));
        assert!(MID_TURN_REPLY_RULE_PLURAL.contains("your thinking is not shown to the user"));
        assert!(USER_MESSAGE_INSTRUCTION.ends_with(MID_TURN_REPLY_RULE));
        assert!(USER_MESSAGE_WITH_IMAGES_INSTRUCTION.ends_with(MID_TURN_REPLY_RULE));
        assert!(USER_MESSAGE_IMAGES_MAY_BE_DROPPED_INSTRUCTION.ends_with(MID_TURN_REPLY_RULE));
        assert!(
            USER_MESSAGE_WITH_IMAGES_INSTRUCTION.contains("its images are attached to this result")
        );
        assert!(
            USER_MESSAGE_IMAGES_MAY_BE_DROPPED_INSTRUCTION
                .contains("its images may not have been sent to this model")
        );
    }

    #[test]
    fn plural_user_turn_headers_name_the_count() {
        assert_eq!(
            user_turn_header_plural(2),
            "[The user sent you these 2 messages while you were working, oldest first. Reply \
             to them in text now, before any other tool call. Write the reply as response text; \
             your thinking is not shown to the user. Replying does not end your turn: write the \
             reply, then keep working in the same response.]"
        );
        assert_eq!(
            user_turn_record_header_plural(3),
            "[Earlier in this turn the user sent these 3 messages while you were working, \
             oldest first.]"
        );
    }

    #[test]
    fn job_notification_success_shape() {
        let event = job_notification("job_a1b2", "execute_command", true);
        assert_eq!(
            event.to_value(),
            json!({
                "event": "job_completed",
                "id": "job_a1b2",
                "tool_or_agent": "execute_command",
                "status": "success",
                "next_action": "job__collect --id job_a1b2 for output",
            })
        );
    }

    #[test]
    fn job_notification_failure_shape() {
        let event = job_notification("job_a1b2", "execute_command", false);
        assert_eq!(event.event(), "job_failed");
        assert_eq!(event.to_value()["status"], "failed");
        assert_eq!(
            event.to_value()["next_action"],
            "job__collect --id job_a1b2 for output"
        );
    }

    #[test]
    fn agent_notification_success_shape() {
        let event = agent_notification("agent_explore_a1b2", "explore", true);
        assert_eq!(
            event.to_value(),
            json!({
                "event": "agent_completed",
                "id": "agent_explore_a1b2",
                "tool_or_agent": "explore",
                "status": "success",
                "next_action": "agent__collect --id agent_explore_a1b2 for output",
            })
        );
    }

    #[test]
    fn agent_notification_failure_shape() {
        let event = agent_notification("agent_explore_a1b2", "explore", false);
        assert_eq!(event.event(), "agent_failed");
        assert_eq!(event.to_value()["status"], "failed");
        assert_eq!(
            event.to_value()["next_action"],
            "agent__collect --id agent_explore_a1b2 for output"
        );
    }

    #[test]
    fn user_message_shape() {
        let event = SystemNotification::user_message("keep going");
        assert_eq!(event.event(), "user_message");
        assert_eq!(event.id(), None);
        assert_eq!(
            serde_json::to_string(&event.to_value()).unwrap(),
            r#"{"event":"user_message","text":"keep going"}"#
        );
    }

    #[test]
    fn a_user_message_counts_the_images_its_placeholders_name() {
        let event = SystemNotification::UserMessage {
            text: "see [Image #2], [Image #1], [Image #2] and [Image #9]".to_string(),
            images: vec!["/tmp/a.png".to_string(), "/tmp/b.png".to_string()],
        };
        assert_eq!(
            event.named_images(),
            ["/tmp/b.png", "/tmp/a.png", "/tmp/b.png"]
        );
        assert_eq!(
            event.numbered_images(),
            [(2, "/tmp/b.png"), (1, "/tmp/a.png"), (2, "/tmp/b.png")]
        );
        assert_eq!(event.to_value()["images"], 3);
        assert!(
            !event.to_value().to_string().contains("/tmp/"),
            "the model is told how many images came, not where they live"
        );

        let unnamed = SystemNotification::UserMessage {
            text: "no placeholder".to_string(),
            images: vec!["/tmp/a.png".to_string()],
        };
        assert!(unnamed.named_images().is_empty());
        assert!(unnamed.to_value().get("images").is_none());
    }

    #[test]
    fn drain_empties_queue_and_preserves_order() {
        let queue = NotificationQueue::new();
        queue.push(job_notification("job_1", "execute_command", true));
        queue.push(job_notification("job_2", "execute_command", false));

        let drained = queue.drain();

        assert_eq!(drained.len(), 2);
        assert_eq!(drained[0].id(), Some("job_1"));
        assert_eq!(drained[1].id(), Some("job_2"));
        assert!(queue.drain().is_empty());
    }

    #[test]
    fn drain_on_empty_queue_is_a_noop() {
        let queue = NotificationQueue::default();
        assert!(queue.drain().is_empty());
    }

    #[test]
    fn take_where_removes_the_accepted_entries_and_keeps_the_rest_in_order() {
        let queue = NotificationQueue::new();
        queue.push(SystemNotification::user_message("a"));
        queue.push(job_notification("job_1", "execute_command", true));
        queue.push(SystemNotification::user_message("b"));
        queue.push(job_notification("job_2", "execute_command", false));

        let taken = queue.take_where(|n| matches!(n, SystemNotification::UserMessage { .. }));

        let texts: Vec<Value> = taken.iter().map(|n| n.to_value()["text"].clone()).collect();
        assert_eq!(texts, [json!("a"), json!("b")]);
        let left = queue.drain();
        assert_eq!(left.len(), 2);
        assert_eq!(left[0].id(), Some("job_1"));
        assert_eq!(left[1].id(), Some("job_2"));
    }

    #[test]
    fn take_last_where_removes_only_the_newest_match() {
        let queue = NotificationQueue::new();
        queue.push(SystemNotification::user_message("a"));
        queue.push(job_notification("job_1", "execute_command", true));
        queue.push(SystemNotification::user_message("a"));

        let taken = queue.take_last_where(|n| matches!(n, SystemNotification::UserMessage { .. }));

        assert_eq!(
            taken.map(|n| n.to_value()["text"].clone()),
            Some(json!("a"))
        );
        let left = queue.drain();
        assert_eq!(left.len(), 2);
        assert_eq!(left[0].id(), None);
        assert_eq!(left[1].id(), Some("job_1"));
        assert!(queue.take_last_where(|_| true).is_none());
    }

    #[test]
    fn take_ids_removes_only_the_named_events() {
        let queue = NotificationQueue::new();
        queue.push(job_notification("job_1", "execute_command", true));
        queue.push(agent_notification("agent_a", "explore", false));
        queue.push(job_notification("job_2", "execute_command", true));

        let taken = queue.take_ids(&HashSet::from(["job_1", "agent_a", "job_9"]));

        assert_eq!(taken.len(), 2);
        assert_eq!(taken[0].id(), Some("job_1"));
        assert_eq!(taken[1].id(), Some("agent_a"));
        let rest = queue.drain();
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].id(), Some("job_2"));
    }
}
