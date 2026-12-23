//! Where mesh notices go while the full-screen UI owns the terminal. With no
//! sink installed the mesh writes them to stderr, which would paint over the
//! screen, so they go to the UI's notice store instead, and to the log.

use super::sink::UiMsg;
use crate::config::CommandPrefix;
use crate::config::notices::NoticeSource;
use crate::mesh::MeshSlot;
use crate::mesh::notify::{NotificationSink, RenderedNotification, Source};
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedSender;

struct NoticeSink {
    slot: Arc<MeshSlot>,
    tx: UnboundedSender<UiMsg>,
}

impl NotificationSink for NoticeSink {
    fn notify(&self, rendered: RenderedNotification) {
        let prefix = self.slot.command_prefix().load();
        let lines = rendered.render_notification_lines(prefix);
        for line in &lines {
            info!("{line}");
        }
        // An escalation marked log-only still files: `is_log_only` says no.
        if rendered.is_log_only() {
            return;
        }
        // The UI has gone once its inbox is closed; the log still has the lines.
        // The next step is kept in the dot form and spelled in the prefix in
        // use when it is put in the composer, which may have changed by then;
        // only an escalation offers one.
        let next_step = rendered
            .is_escalation()
            .then(|| rendered.next_step(CommandPrefix::Dot))
            .flatten();
        let full_lines = rendered.render_full_lines(prefix);
        let _ = self
            .tx
            .send(notice_msg(&rendered, &lines, &full_lines, next_step));
    }
}

/// The store's view of a rendered notification: the lines without the source
/// prefix, which the toast's title stands in for, and the peer it names first
/// as the sender, taken off the front of the text so the toast does not say
/// it twice. The summary comes from the capped `lines` and the body from the
/// uncapped `full_lines`, so an opened notice shows the whole text.
fn notice_msg(
    rendered: &RenderedNotification,
    lines: &[String],
    full_lines: &[String],
    next_step: Option<String>,
) -> UiMsg {
    let source = if rendered.is_escalation() {
        NoticeSource::Escalation
    } else {
        match rendered.source() {
            Source::Mesh => NoticeSource::Mesh,
            Source::Knock => NoticeSource::Knock,
            Source::Message => NoticeSource::Message,
            Source::Reply => NoticeSource::Reply,
            Source::Propagation => NoticeSource::Propagation,
            Source::Access => NoticeSource::Access,
            Source::Relay => NoticeSource::Relay,
            Source::Work => NoticeSource::Mesh,
        }
    };
    let peer = rendered.leading_peer();
    // A notification that renders to nothing still says where it came from.
    let summary = text_lines(rendered, lines)
        .into_iter()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_else(|| source.label().to_string());
    UiMsg::MeshNotice {
        source,
        who: peer.unwrap_or(source.label()).to_string(),
        summary,
        body: text_lines(rendered, full_lines).join("\n"),
        next_step,
    }
}

fn text_lines(rendered: &RenderedNotification, lines: &[String]) -> Vec<String> {
    let prefix = rendered.source().prefix();
    let mut text: Vec<String> = lines
        .iter()
        .map(|line| {
            line.strip_prefix(prefix)
                .map_or(line.as_str(), |rest| rest.strip_prefix(' ').unwrap_or(rest))
                .to_string()
        })
        .collect();
    if let (Some(peer), Some(first)) = (rendered.leading_peer(), text.first_mut())
        && let Some(rest) = first
            .strip_prefix(peer)
            .and_then(|rest| rest.strip_prefix(' '))
    {
        *first = capitalized(rest);
    }
    text
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// Sends the slot's notices to the UI and the log for as long as it lives.
pub(super) struct MeshNoticeLog {
    slot: Arc<MeshSlot>,
}

impl MeshNoticeLog {
    pub(super) fn install(slot: &Arc<MeshSlot>, tx: UnboundedSender<UiMsg>) -> Self {
        slot.set_notifier(Arc::new(NoticeSink {
            slot: Arc::clone(slot),
            tx,
        }) as Arc<dyn NotificationSink>);
        Self {
            slot: Arc::clone(slot),
        }
    }
}

impl Drop for MeshNoticeLog {
    fn drop(&mut self) {
        self.slot.clear_notifier();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::mesh_envoy::escalation_line;
    use crate::mesh::message::PENDING_FULL_TEXT_POINTER;
    use crate::mesh::notify::{
        NOTIFICATION_LINE_MAX_CHARS, NOTIFICATION_MAX_LINES, NoticeText, Notification,
    };
    use crate::testing::{info_snapshot, install_log_collector};
    use serial_test::serial;
    use tokio::sync::mpsc::unbounded_channel;

    #[test]
    #[serial]
    fn notices_go_to_the_log_while_installed() {
        install_log_collector();
        let slot = Arc::new(MeshSlot::default());
        let (tx, _rx) = unbounded_channel();
        let _guard = MeshNoticeLog::install(&slot, tx);

        slot.notify(Notification::new(Source::Mesh, "tui-log-probe-q4z"));

        assert!(
            info_snapshot()
                .iter()
                .any(|line| line.contains("tui-log-probe-q4z")),
            "{:?}",
            info_snapshot()
        );
    }

    #[test]
    #[serial]
    fn the_log_keeps_the_capped_lines_of_a_notice_past_the_caps() {
        install_log_collector();
        let slot = Arc::new(MeshSlot::default());
        let (tx, _rx) = unbounded_channel();
        let _guard = MeshNoticeLog::install(&slot, tx);
        let first = format!(
            "log-cap-q7 {}uncut-tail",
            "x".repeat(NOTIFICATION_LINE_MAX_CHARS)
        );
        let rest: Vec<String> = (1..=NOTIFICATION_MAX_LINES + 4)
            .map(|n| format!("log-cap-q7 line {n}"))
            .collect();

        slot.notify(Notification::new(
            Source::Mesh,
            format!("{first}\n{}", rest.join("\n")),
        ));

        let logged = info_snapshot();
        let kept: Vec<&String> = logged
            .iter()
            .filter(|line| line.starts_with("[mesh] log-cap-q7"))
            .collect();
        let mut expected = vec![format!("[mesh] {}", &first[..NOTIFICATION_LINE_MAX_CHARS])];
        expected.extend(
            rest.iter()
                .take(NOTIFICATION_MAX_LINES - 1)
                .map(|line| format!("[mesh] {line}")),
        );
        assert_eq!(kept, expected.iter().collect::<Vec<_>>());
        assert!(
            logged.iter().any(|line| line == "[mesh] (+5 more lines)"),
            "{logged:?}"
        );
        assert!(
            !logged.iter().any(|line| line.contains("uncut-tail")),
            "{logged:?}"
        );
    }

    #[test]
    fn a_notice_loses_its_prefix_and_names_the_peer_it_opens_with() {
        let slot = Arc::new(MeshSlot::default());
        let (tx, mut rx) = unbounded_channel();
        let _guard = MeshNoticeLog::install(&slot, tx);

        slot.notify(Notification::new(
            Source::Message,
            NoticeText::default()
                .peer("Sam / build-bot")
                .frame(" says: look at CI\nsecond line"),
        ));
        slot.notify(Notification::new(Source::Relay, "relay lost"));

        let Ok(UiMsg::MeshNotice {
            source,
            who,
            summary,
            body,
            next_step,
        }) = rx.try_recv()
        else {
            panic!("no notice for the message");
        };
        assert_eq!(source, NoticeSource::Message);
        assert_eq!(who, "Sam / build-bot");
        assert_eq!(summary, "Says: look at CI");
        assert_eq!(body, "Says: look at CI\nsecond line");
        assert_eq!(next_step, None);
        let Ok(UiMsg::MeshNotice {
            source,
            who,
            summary,
            ..
        }) = rx.try_recv()
        else {
            panic!("no notice for the relay line");
        };
        assert_eq!(source, NoticeSource::Relay);
        assert_eq!(who, "Connection");
        assert_eq!(summary, "relay lost");
    }

    #[test]
    fn a_peer_not_followed_by_a_space_stays_in_the_text() {
        let slot = Arc::new(MeshSlot::default());
        let (tx, mut rx) = unbounded_channel();
        let _guard = MeshNoticeLog::install(&slot, tx);

        slot.notify(Notification::new(
            Source::Message,
            NoticeText::default().peer("Sam").frame("'s build is red"),
        ));

        let Ok(UiMsg::MeshNotice { who, summary, .. }) = rx.try_recv() else {
            panic!("no notice for the message");
        };
        assert_eq!(who, "Sam");
        assert_eq!(summary, "Sam's build is red");
    }

    #[test]
    fn the_body_keeps_the_whole_text_and_the_summary_stays_capped() {
        let slot = Arc::new(MeshSlot::default());
        let (tx, mut rx) = unbounded_channel();
        let _guard = MeshNoticeLog::install(&slot, tx);
        let long = "y".repeat(NOTIFICATION_LINE_MAX_CHARS + 100);
        let rest: Vec<String> = (1..=NOTIFICATION_MAX_LINES + 4)
            .map(|n| format!("line {n}"))
            .collect();

        slot.notify(Notification::new(
            Source::Message,
            NoticeText::default()
                .peer("Sam")
                .frame(format!(" says: {long}\n{}", rest.join("\n"))),
        ));

        let Ok(UiMsg::MeshNotice { summary, body, .. }) = rx.try_recv() else {
            panic!("no notice for the message");
        };
        let kept = NOTIFICATION_LINE_MAX_CHARS - "Sam says: ".len();
        assert_eq!(summary, format!("Says: {}", "y".repeat(kept)));
        assert_eq!(body, format!("Says: {long}\n{}", rest.join("\n")));
        assert!(!body.contains("more lines"), "{body}");
    }

    #[test]
    fn an_escalated_message_files_as_an_escalation() {
        let slot = Arc::new(MeshSlot::default());
        let (tx, mut rx) = unbounded_channel();
        let _guard = MeshNoticeLog::install(&slot, tx);

        slot.notify(Notification::new(Source::Message, "Priya asks: share it?").escalated());

        let Ok(UiMsg::MeshNotice { source, .. }) = rx.try_recv() else {
            panic!("no notice for the escalation");
        };
        assert_eq!(source, NoticeSource::Escalation);
        assert!(source.needs_you());
    }

    #[test]
    #[serial]
    fn a_cut_line_logs_and_sums_up_cut_while_the_body_takes_its_full_form() {
        install_log_collector();
        let slot = Arc::new(MeshSlot::default());
        let (tx, mut rx) = unbounded_channel();
        let _guard = MeshNoticeLog::install(&slot, tx);
        let question = format!("log-full-q8 {}tail-word", "ask ".repeat(60));

        slot.notify(
            Notification::new(Source::Message, escalation_line("Priya", &question, "q-1"))
                .escalated(),
        );

        let logged: Vec<String> = info_snapshot()
            .into_iter()
            .filter(|line| line.contains("log-full-q8"))
            .collect();
        assert_eq!(logged.len(), 1, "{logged:?}");
        assert!(logged[0].contains(PENDING_FULL_TEXT_POINTER), "{logged:?}");
        assert!(!logged[0].contains("tail-word"), "{logged:?}");
        let Ok(UiMsg::MeshNotice { summary, body, .. }) = rx.try_recv() else {
            panic!("no notice for the escalation");
        };
        assert!(summary.contains(PENDING_FULL_TEXT_POINTER), "{summary}");
        assert!(!summary.contains("tail-word"), "{summary}");
        assert_eq!(
            body,
            format!("Asks: {question}; answer with `.mesh envoy answer q-1 \"<text>\"`")
        );
    }

    #[test]
    fn only_an_escalation_files_its_next_step() {
        let slot = Arc::new(MeshSlot::default());
        let (tx, mut rx) = unbounded_channel();
        let _guard = MeshNoticeLog::install(&slot, tx);
        let step = || NoticeText::from(".mesh envoy answer q-1 \"\"");

        slot.notify(Notification::new(Source::Message, "Sam says hi").with_next_step(step()));
        slot.notify(
            Notification::new(Source::Message, "Priya asks: share it?")
                .escalated()
                .with_next_step(step()),
        );

        let Ok(UiMsg::MeshNotice { next_step, .. }) = rx.try_recv() else {
            panic!("no notice for the message");
        };
        assert_eq!(next_step, None);
        let Ok(UiMsg::MeshNotice { next_step, .. }) = rx.try_recv() else {
            panic!("no notice for the escalation");
        };
        assert_eq!(next_step.as_deref(), Some(".mesh envoy answer q-1 \"\""));
    }

    #[test]
    fn a_log_only_notice_files_nothing() {
        let slot = Arc::new(MeshSlot::default());
        let (tx, mut rx) = unbounded_channel();
        let _guard = MeshNoticeLog::install(&slot, tx);

        slot.notify(Notification::new(Source::Message, "envoy escalated to the human").log_only());

        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn an_escalation_marked_log_only_is_filed() {
        let slot = Arc::new(MeshSlot::default());
        let (tx, mut rx) = unbounded_channel();
        let _guard = MeshNoticeLog::install(&slot, tx);

        slot.notify(
            Notification::new(Source::Message, "Priya asks: share it?")
                .log_only()
                .escalated(),
        );

        let Ok(UiMsg::MeshNotice { source, .. }) = rx.try_recv() else {
            panic!("no notice for the escalation");
        };
        assert_eq!(source, NoticeSource::Escalation);
    }

    #[test]
    fn a_notice_with_no_text_sums_up_as_its_source() {
        let slot = Arc::new(MeshSlot::default());
        let (tx, mut rx) = unbounded_channel();
        let _guard = MeshNoticeLog::install(&slot, tx);

        slot.notify(Notification::new(Source::Mesh, ""));

        let Ok(UiMsg::MeshNotice { who, summary, .. }) = rx.try_recv() else {
            panic!("no notice for the empty notification");
        };
        assert_eq!(who, "Mesh");
        assert_eq!(summary, "Mesh");
    }
}
