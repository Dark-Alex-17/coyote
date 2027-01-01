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
            Source::Work => NoticeSource::Work,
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
    use crate::config::AppConfig;
    use crate::config::mesh_envoy::escalation_line;
    use crate::mesh::message::PENDING_FULL_TEXT_POINTER;
    use crate::mesh::notify::{
        NOTIFICATION_LINE_MAX_CHARS, NOTIFICATION_MAX_LINES, NoticeText, Notification,
    };
    use crate::testing::{info_snapshot, install_log_collector};
    use crate::tui::control::ControlRequest;
    use crate::tui::popups::run::PopupJob;
    use crate::tui::popups::{OpenOpts, Popup, PopupCx, PopupId, PopupOutcome};
    use crate::tui::tests::Harness;
    use crate::tui::theme::Theme;
    use crate::tui::{App, Command, FooterInfo, Overlay, mesh_footer_field};
    use serial_test::serial;
    use std::time::Duration;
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

    fn mesh_area() -> PopupId {
        PopupId::from_command("mesh").expect("the mesh area opens on a bare command")
    }

    fn tools_area() -> PopupId {
        PopupId::from_command("tool").expect("the tools area opens on a bare command")
    }

    fn notice(source: NoticeSource) -> UiMsg {
        UiMsg::MeshNotice {
            source,
            who: "Sam".to_string(),
            summary: "Sam says hi".to_string(),
            body: "Sam says hi".to_string(),
            next_step: None,
        }
    }

    fn popup_loads(app: &mut App) -> Vec<PopupId> {
        app.take_control_requests()
            .into_iter()
            .filter_map(|request| match request {
                ControlRequest::LoadPopup { id, .. } => Some(id),
                _ => None,
            })
            .collect()
    }

    fn opened(id: PopupId) -> Harness {
        let mut harness = Harness::with_control(100, 30);
        harness.app.open_popup(id, None);
        assert_eq!(popup_loads(&mut harness.app), vec![id]);
        harness
    }

    fn run_line(_: &mut Popup, _: &PopupCx) -> PopupOutcome {
        PopupOutcome::Run(PopupJob::Line(".info".to_string()))
    }

    #[test]
    fn a_mesh_notice_reloads_the_open_pop_up_it_leaves_stale() {
        let mut harness = opened(mesh_area());

        harness.app.handle_msg(notice(NoticeSource::Message));
        assert_eq!(popup_loads(&mut harness.app), vec![mesh_area()]);

        harness.app.handle_msg(notice(NoticeSource::Job));
        assert!(popup_loads(&mut harness.app).is_empty());
    }

    #[test]
    fn a_mesh_notice_reloads_a_stale_pop_up_under_another() {
        let mut harness = opened(mesh_area());
        harness
            .app
            .push_overlay(Overlay::Popup(Box::new(Popup::open(
                tools_area(),
                OpenOpts { filter: None },
            ))));

        harness.app.handle_msg(notice(NoticeSource::Mesh));

        assert_eq!(popup_loads(&mut harness.app), vec![mesh_area()]);
    }

    #[test]
    fn a_mesh_notice_leaves_a_pop_up_it_does_not_touch() {
        let mut harness = opened(tools_area());

        harness.app.handle_msg(notice(NoticeSource::Message));

        assert!(popup_loads(&mut harness.app).is_empty());
    }

    #[test]
    fn the_footer_has_no_mesh_field_while_the_mesh_is_off() {
        let slot = Arc::new(MeshSlot::default());
        assert_eq!(mesh_footer_field(&slot), None);

        let mut harness = Harness::with_control(100, 30);
        let without = harness.draw();
        harness.app.mesh = Some(slot);
        let with_slot = harness.draw();

        assert_eq!(with_slot, without);
        assert!(!with_slot.contains("online"), "{with_slot}");
    }

    #[test]
    fn the_mesh_field_is_the_first_the_footer_drops() {
        let footer = FooterInfo {
            model: "m".to_string(),
            session: Some("s".to_string()),
            ..FooterInfo::default()
        };
        let theme = Theme::fallback(true);
        let line = |room: usize| {
            footer
                .line(
                    (1, 2),
                    Some("runs 3".to_string()),
                    Some("mesh 4 online".to_string()),
                    room,
                    &theme,
                )
                .to_string()
        };
        let whole = "m . s . agents 1 . jobs 2 . runs 3 . mesh 4 online";
        let no_mesh = "m . s . agents 1 . jobs 2 . runs 3";
        let no_runs = "m . s . agents 1 . jobs 2";

        assert_eq!(line(whole.len()), whole);
        assert_eq!(line(whole.len() - 1), no_mesh);
        assert_eq!(line(no_mesh.len()), no_mesh);
        assert_eq!(line(no_mesh.len() - 1), no_runs);
    }

    #[test]
    fn only_the_mesh_area_refreshes_and_zero_minutes_turns_it_off() {
        let mesh = Popup::open(mesh_area(), OpenOpts { filter: None });
        let tools = Popup::open(tools_area(), OpenOpts { filter: None });
        let default = AppConfig::default();
        let off = AppConfig {
            tui_mesh_card_refresh_minutes: 0,
            ..AppConfig::default()
        };

        assert_eq!(
            mesh.refresh_every(&default),
            Some(Duration::from_secs(5 * 60))
        );
        assert_eq!(mesh.refresh_every(&off), None);
        assert_eq!(tools.refresh_every(&default), None);
    }

    #[test]
    fn a_due_tick_runs_the_job_the_top_pop_up_answers_with() {
        let mut harness = opened(mesh_area());
        let opened_at = harness.app.clock.now();
        let due = harness
            .app
            .popup_tick_deadline()
            .expect("the mesh area is armed");
        assert_eq!(due, opened_at + Duration::from_secs(5 * 60));
        assert!(harness.app.popup_tick_with(run_line).is_none());

        harness.app.popup_tick = Some((mesh_area(), opened_at));
        let command = harness.app.popup_tick_with(run_line);

        assert!(
            matches!(command, Some(Command::RunPopup(_))),
            "the due tick ran no job"
        );
        assert_eq!(
            harness.app.popup_tick_deadline(),
            Some(opened_at + Duration::from_secs(5 * 60))
        );
    }

    #[test]
    fn a_tick_while_an_action_runs_dispatches_nothing_and_rearms() {
        let mut harness = opened(mesh_area());
        let now = harness.app.clock.now();
        harness.app.popup_tick = Some((mesh_area(), now));
        assert!(harness.app.popup_tick_with(run_line).is_some());
        assert!(harness.app.popup_cx().run_in_flight);

        harness.app.popup_tick = Some((mesh_area(), now));
        let command = harness
            .app
            .popup_tick_with(|_, _| panic!("a tick reached the pop-up while its action ran"));

        assert!(command.is_none());
        assert_eq!(
            harness.app.popup_tick_deadline(),
            Some(now + Duration::from_secs(5 * 60))
        );
    }

    #[test]
    fn closing_the_pop_up_disarms_its_tick() {
        let mut harness = opened(mesh_area());
        assert!(harness.app.popup_tick_deadline().is_some());

        harness.app.pop_overlay();

        assert_eq!(harness.app.popup_tick_deadline(), None);
    }

    #[test]
    fn a_tick_while_a_turn_runs_dispatches_nothing_and_rearms() {
        let mut harness = opened(mesh_area());
        let now = harness.app.clock.now();
        harness.app.begin_turn("hi", false);
        assert!(harness.app.popup_cx().turn_running);

        harness.app.popup_tick = Some((mesh_area(), now));
        let command = harness
            .app
            .popup_tick_with(|_, _| panic!("a tick reached the pop-up while a turn ran"));

        assert!(command.is_none());
        assert_eq!(
            harness.app.popup_tick_deadline(),
            Some(now + Duration::from_secs(5 * 60))
        );
    }

    #[test]
    fn the_longest_refresh_arms_only_when_its_deadline_is_representable() {
        let mut harness = opened(mesh_area());
        harness.app.config = Arc::new(AppConfig {
            tui_mesh_card_refresh_minutes: u32::MAX,
            ..AppConfig::default()
        });
        harness.app.popup_tick = None;
        let now = harness.app.clock.now();
        let expected = now.checked_add(Duration::from_secs(u64::from(u32::MAX) * 60));

        assert_eq!(harness.app.popup_tick_deadline(), expected);

        harness.app.popup_tick = Some((mesh_area(), now));
        let command = harness.app.popup_tick_with(run_line);

        assert_eq!(command.is_some(), expected.is_some());
        assert_eq!(harness.app.popup_tick_deadline(), expected);
    }

    #[cfg(unix)]
    mod live {
        use super::*;
        use crate::mesh::test_support::{PeerSighting, TestNode, fake_hash, loopback_relay};
        use crate::tui::popups::online_count;
        use std::time::SystemTime;

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn the_footer_counts_the_sessions_online_while_the_mesh_runs() {
            let (addr, relay, _) = loopback_relay().await;
            let node = TestNode::new("footer-online")
                .rnsd_port(addr.port())
                .start()
                .await;
            let slot = Arc::new(MeshSlot::default());
            slot.install(node.runtime.clone()).unwrap();
            let now = SystemTime::now();
            for destination in [0xa1, 0xb1] {
                let sighting = PeerSighting {
                    destination_hash: fake_hash(destination),
                    identity_hash: fake_hash(destination + 1),
                    name_hash: String::new(),
                    public_key: None,
                    display_name: None,
                    protocol_version: 1,
                };
                node.runtime.peers().observe(sighting, now);
            }

            let field = mesh_footer_field(&slot).expect("a running mesh has a footer field");
            let online = online_count(&slot);
            assert!(online >= 1, "no session online");
            assert!(field.contains(&online.to_string()), "{field}");
            let mut harness = Harness::with_control(160, 30);
            harness.app.mesh = Some(slot.clone());
            let frame = harness.draw();
            assert!(frame.contains(&field), "{frame}");

            assert!(slot.stop().await.unwrap());
            relay.abort();
        }
    }
}
