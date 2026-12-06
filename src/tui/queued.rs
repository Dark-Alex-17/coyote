//! Lines typed while a turn runs. A prompt is offered to the model at its
//! next tool round through the context's notification queue; whatever the
//! model did not get, and every command, is submitted on its own once the
//! turn ends.

use super::bottom_pane::first_line;
use super::theme::Theme;
use crate::events::Event;
use crate::supervisor::notification::{NotificationQueue, SystemNotification};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

/// Entries the preview strip shows under its header; older ones are only
/// counted.
const PREVIEW_ENTRIES: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QueuedLine {
    pub(super) text: String,
    /// The images pasted into the line; its `[Image #N]` names the Nth.
    pub(super) images: Vec<String>,
    /// A command never goes to the model; it waits for the turn to end.
    pub(super) command: bool,
}

impl QueuedLine {
    pub(super) fn prompt(text: impl Into<String>, images: Vec<String>) -> Self {
        Self {
            text: text.into(),
            images,
            command: false,
        }
    }
}

/// Offers `text` and its images to the running turn's model.
pub(super) fn queue_user_message(queue: &NotificationQueue, text: &str, images: Vec<String>) {
    queue.push(SystemNotification::UserMessage {
        text: text.to_string(),
        images,
    });
    crate::events::bus().publish(Event::QueuedInput {
        text: text.to_string(),
    });
}

/// Puts the prompts still waiting on the queue of the turn about to run.
pub(super) fn carry_over(queue: &NotificationQueue, queued: &[QueuedLine]) {
    for line in queued.iter().filter(|line| !line.command) {
        queue.push(SystemNotification::UserMessage {
            text: line.text.clone(),
            images: line.images.clone(),
        });
    }
}

/// Takes the user messages off `queue`, as held prompts, and leaves the
/// task notifications on it for the next turn.
pub(super) fn take_user_messages(queue: &NotificationQueue) -> Vec<QueuedLine> {
    queue
        .take_where(|notification| matches!(notification, SystemNotification::UserMessage { .. }))
        .into_iter()
        .filter_map(|notification| match notification {
            SystemNotification::UserMessage { text, images } => {
                Some(QueuedLine::prompt(text, images))
            }
            SystemNotification::Task { .. } => None,
        })
        .collect()
}

/// Takes the newest copy of the prompt `line` off `queue`, matched by its
/// text and images; false when the driver had already handed it to the
/// model.
pub(super) fn unqueue_user_message(queue: &NotificationQueue, line: &QueuedLine) -> bool {
    queue
        .take_last_where(|notification| match notification {
            SystemNotification::UserMessage { text, images } => {
                *text == line.text && *images == line.images
            }
            SystemNotification::Task { .. } => false,
        })
        .is_some()
}

/// The end-of-turn backstop behind `remove_sent`: a line normally leaves
/// the strip the moment the driver reports it sent, so this pass only
/// catches a report the turn's end overtook. Drains are whole and in
/// order, so the prompts still held appear in `unsent` in order, after
/// anything an interrupt dropped from the strip but not yet from the
/// queue; the match walks both from the newest end and skips those
/// stale leading entries. The commands, never pushed, all stay.
pub(super) fn reconcile_queue(queued: &mut Vec<QueuedLine>, unsent: &[QueuedLine]) {
    let mut unsent = unsent.iter().rev().peekable();
    let mut kept: Vec<QueuedLine> = Vec::with_capacity(queued.len());
    for line in queued.drain(..).rev() {
        if line.command {
            kept.push(line);
            continue;
        }
        if unsent.peek().is_some_and(|prompt| **prompt == line) {
            unsent.next();
            kept.push(line);
        }
    }
    kept.reverse();
    *queued = kept;
}

/// Takes the oldest held prompt reading `text` with `images` off the
/// strip: the model drains in order, so that is the one it was just
/// handed. Commands are never sent and never match.
pub(super) fn remove_sent(queued: &mut Vec<QueuedLine>, text: &str, images: &[String]) {
    if let Some(index) = queued
        .iter()
        .position(|line| !line.command && line.text == text && line.images == images)
    {
        queued.remove(index);
    }
}

/// The header plus the newest entries, up to the cap.
pub(super) fn preview_rows(queued: &[QueuedLine]) -> u16 {
    if queued.is_empty() {
        return 0;
    }
    1 + u16::try_from(queued.len().min(PREVIEW_ENTRIES)).unwrap_or(u16::MAX)
}

/// The strip above the composer: `pending: N`, then the newest entries'
/// first lines with how much follows, in a style apart from the header.
pub(super) struct QueuedPreview<'a> {
    pub(super) queued: &'a [QueuedLine],
    pub(super) theme: &'a Theme,
}

impl Widget for QueuedPreview<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let area = area.intersection(*buf.area());
        let queued = self.queued;
        if area.is_empty() || queued.is_empty() {
            return;
        }
        let shown = queued.len().min(PREVIEW_ENTRIES);
        let mut lines = vec![Line::from(Span::styled(
            format!("pending: {}", queued.len()),
            self.theme.queued_header,
        ))];
        lines.extend(queued[queued.len() - shown..].iter().map(|line| {
            let (first, tail) = first_line(&line.text);
            let shown = if tail.is_empty() {
                first
            } else {
                format!("{first}  {tail}")
            };
            Line::from(Span::styled(shown, self.theme.queued_text))
        }));
        Paragraph::new(lines).render(area, buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt(text: &str) -> QueuedLine {
        QueuedLine::prompt(text, Vec::new())
    }

    fn command(text: &str) -> QueuedLine {
        QueuedLine {
            text: text.to_string(),
            images: Vec::new(),
            command: true,
        }
    }

    fn texts(queued: &[QueuedLine]) -> Vec<&str> {
        queued.iter().map(|line| line.text.as_str()).collect()
    }

    #[test]
    fn the_unsent_suffix_stays_and_the_consumed_prefix_goes() {
        let mut queued = vec![prompt("a"), prompt("b"), prompt("c")];
        reconcile_queue(&mut queued, &[prompt("c")]);
        assert_eq!(texts(&queued), ["c"]);
    }

    #[test]
    fn nothing_left_on_the_queue_means_everything_was_sent() {
        let mut queued = vec![prompt("a"), prompt("b"), prompt("c")];
        reconcile_queue(&mut queued, &[]);
        assert!(queued.is_empty());
    }

    #[test]
    fn stale_leading_entries_on_the_queue_do_not_hide_the_held_prompt() {
        let mut queued = vec![prompt("c")];
        reconcile_queue(&mut queued, &[prompt("a"), prompt("b"), prompt("c")]);
        assert_eq!(texts(&queued), ["c"]);
    }

    #[test]
    fn a_held_command_survives_in_its_place() {
        let mut queued = vec![prompt("a"), command(".cmd"), prompt("b")];
        reconcile_queue(&mut queued, &[prompt("b")]);
        assert_eq!(texts(&queued), [".cmd", "b"]);
        let mut queued = vec![prompt("a"), command(".cmd"), prompt("b")];
        reconcile_queue(&mut queued, &[]);
        assert_eq!(texts(&queued), [".cmd"]);
    }

    #[test]
    fn a_sent_line_takes_the_oldest_matching_prompt_and_skips_commands() {
        let mut queued = vec![command("a"), prompt("a"), prompt("b"), prompt("a")];
        remove_sent(&mut queued, "a", &[]);
        assert_eq!(texts(&queued), ["a", "b", "a"]);
        assert!(queued[0].command);
        remove_sent(&mut queued, "zzz", &[]);
        assert_eq!(texts(&queued), ["a", "b", "a"]);
    }

    #[test]
    fn taking_user_messages_leaves_task_notifications_for_the_next_turn() {
        let queue = NotificationQueue::new();
        queue.push(SystemNotification::user_message("a"));
        queue.push(crate::supervisor::notification::job_notification(
            "job-1", "tool", true,
        ));
        queue.push(SystemNotification::user_message("b"));
        assert_eq!(take_user_messages(&queue), [prompt("a"), prompt("b")]);
        let left = queue.drain();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id(), Some("job-1"));
    }

    #[test]
    fn unqueueing_takes_the_newest_copy_and_reports_a_gone_one() {
        let queue = NotificationQueue::new();
        carry_over(&queue, &[prompt("a"), command(".info"), prompt("b")]);
        assert!(unqueue_user_message(&queue, &prompt("b")));
        assert_eq!(take_user_messages(&queue), [prompt("a")]);
        assert!(!unqueue_user_message(&queue, &prompt("b")));
    }

    #[test]
    fn a_carried_over_prompt_keeps_its_images() {
        let queue = NotificationQueue::new();
        let mut line = prompt("see [Image #1]");
        line.images = vec!["/tmp/shot.png".to_string()];
        carry_over(&queue, &[line]);
        let carried = queue.drain();
        assert_eq!(carried.len(), 1);
        assert_eq!(carried[0].named_images(), ["/tmp/shot.png"]);
    }

    /// Two lines can read the same and name different images; each is
    /// matched by both.
    #[test]
    fn a_prompt_is_matched_by_its_images_as_well_as_its_text() {
        let line = |path: &str| QueuedLine::prompt("see [Image #1]", vec![path.to_string()]);
        let queue = NotificationQueue::new();
        carry_over(&queue, &[line("/tmp/a.png"), line("/tmp/b.png")]);
        assert!(unqueue_user_message(&queue, &line("/tmp/a.png")));
        assert_eq!(take_user_messages(&queue), [line("/tmp/b.png")]);

        let mut queued = vec![line("/tmp/a.png"), line("/tmp/b.png")];
        remove_sent(&mut queued, "see [Image #1]", &["/tmp/b.png".to_string()]);
        assert_eq!(queued, [line("/tmp/a.png")]);
    }

    #[test]
    fn the_preview_counts_everything_and_shows_the_newest_three() {
        let queued: Vec<QueuedLine> = ["one", "two\nmore", "three", "four"]
            .into_iter()
            .map(prompt)
            .collect();
        assert_eq!(preview_rows(&[]), 0);
        assert_eq!(preview_rows(&queued[..1]), 2);
        assert_eq!(preview_rows(&queued), 4);
        let area = Rect::new(0, 0, 12, 4);
        let mut buf = Buffer::empty(area);
        QueuedPreview {
            queued: &queued,
            theme: &Theme::fallback(false),
        }
        .render(area, &mut buf);
        let rows: Vec<String> = (0..4)
            .map(|y| {
                (0..12)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect();
        assert_eq!(rows, ["pending: 4", "two  +1 line", "three", "four"]);
    }
}
