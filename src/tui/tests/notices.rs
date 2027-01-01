use super::mesh_host::pass_through;
use super::*;
use crate::config::CommandPrefix;
use crate::config::mesh_envoy::{EscalatedTo, answer_command, escalation_line};
use crate::config::notices::{
    BODY_MAX_BYTES, ELLIPSIS, NOTICES_MAX, Notice, NoticeChange, NoticeStore,
};
use crate::config::{RunNotifications, RunsConfig};
use crate::hooks::HookEvent;
use crate::mesh::MeshSlot;
use crate::mesh::Rfc3339;
use crate::mesh::idle::{IdleNotify, NoticeOrigin};
use crate::mesh::message::{
    Disposition, Filing, PEER_CONTENT_MAX_CHARS, PeerKind, PeerMessage, PeerVia,
};
use crate::mesh::notify::{
    NOTIFICATION_LINE_MAX_CHARS, NOTIFICATION_MAX_LINES, Notification, Source,
};
use crate::mesh::pending::{
    CorrelationKind, DEFAULT_COLLECT_TIMEOUT, PENDING_RECORD_VERSION, PendingRecord, PendingState,
};
use crate::runs::model::test_support::record;
use crate::runs::model::{RunRecord, RunStatus};
use crate::tui::mesh_log::MeshNoticeLog;
use crate::tui::notices::{
    TOAST_FADE, TOAST_MIN_COLUMNS, TOAST_QUEUE_MAX, TOAST_SHOW, TOAST_TEXT_LINES, TOAST_WIDTH,
    source_style,
};
use crate::tui::redirect::FdRedirect;

/// Column of the toast's left border on an 80 column frame, and the
/// sender's row.
const TOAST_X: u16 = 80 - TOAST_WIDTH - 1;
const SENDER_ROW: u16 = 1;

fn file(harness: &mut Harness, source: NoticeSource, who: &str, summary: &str) {
    harness.app.handle_msg(UiMsg::MeshNotice {
        source,
        who: who.to_string(),
        summary: summary.to_string(),
        body: summary.to_string(),
        next_step: None,
    });
}

fn file_three(harness: &mut Harness) {
    file(
        harness,
        NoticeSource::Propagation,
        "Mail sync",
        "Fetched 2 messages that arrived while you were away.",
    );
    file(
        harness,
        NoticeSource::Reply,
        "Lee / laptop",
        "Answered your question about the release date.",
    );
    file(
        harness,
        NoticeSource::Message,
        "Sam / build-bot",
        "Can you look at the CI failure on the parser branch? It has been red since this morning and blocks the release.",
    );
}

/// What the envoy does when it puts a peer's question to the human with no
/// idle driver installed, as under the full-screen UI: its own escalation
/// line, then the record of the escalation. Whatever the slot's notifier
/// sends on lands in the harness's store.
fn escalate_through_the_slot(harness: &mut Harness, who: &str, question: &str) {
    let slot = Arc::new(MeshSlot::default());
    let (tx, mut rx) = unbounded_channel();
    let _log = MeshNoticeLog::install(&slot, tx);
    slot.push_idle_escalation(
        IdleNotify {
            source: Source::Message,
            origin: NoticeOrigin::Peer("abababab".to_string()),
            text: escalation_line(who, question, "q-1"),
            model_note: None,
            progress: false,
        },
        answer_command("q-1"),
    );
    slot.record_envoy_escalated(peer_message(PeerKind::Ask, question), EscalatedTo::Human);
    while let Ok(msg) = rx.try_recv() {
        harness.app.handle_msg(msg);
    }
}

fn peer_message(kind: PeerKind, content: &str) -> PeerMessage {
    PeerMessage {
        source_identity: "ab".repeat(16),
        source_destination: "cd".repeat(16),
        destination: "01".repeat(16),
        title: None,
        content: content.to_string(),
        fields: None,
        timestamp: 1_700_000_000.0,
        message_id: "q-1".to_string(),
        in_reply_to: None,
        kind,
        via: PeerVia::Direct,
        thread: None,
        disposition: None,
        retry_after: None,
        parts: Vec::new(),
        dropped_parts: 0,
        content_truncated: false,
        content_lossy: false,
    }
}

fn toast_shown(harness: &Harness) -> bool {
    let buffer = harness.terminal.backend().buffer();
    buffer
        .area
        .width
        .checked_sub(TOAST_WIDTH + 1)
        .is_some_and(|x| buffer[(x, 0)].symbol() == "┌")
}

fn sender_dim(harness: &Harness) -> bool {
    let buffer = harness.terminal.backend().buffer();
    buffer[(TOAST_X + 1, SENDER_ROW)]
        .modifier
        .contains(Modifier::DIM)
}

/// The footer's needs-you mark, the last `●` on the bottom row.
fn footer_mark(harness: &Harness) -> ratatui::buffer::Cell {
    let buffer = harness.terminal.backend().buffer();
    let row = buffer.area.height - 1;
    (0..buffer.area.width)
        .rev()
        .map(|x| &buffer[(x, row)])
        .find(|cell| cell.symbol() == "●")
        .expect("the footer shows the mark")
        .clone()
}

/// A footer whose fields leave too little room on an 80 column frame for
/// the notice field's label, but enough for its dot and count.
fn crowded_footer() -> FooterInfo {
    FooterInfo {
        who: Some("reviewer".to_string()),
        model: "openai:test-model".to_string(),
        session: Some("parser-fix".to_string()),
    }
}

#[test]
fn a_toast_shows_the_newest_notice_and_counts_the_rest() {
    for (width, height) in [(80, 24), (40, 20)] {
        let mut harness = Harness::standalone(width, height);
        file_three(&mut harness);
        let frame = harness.draw();
        assert_welcome_snapshot(&format!("toast_more_{width}x{height}"), &frame);
        if width == 80 {
            assert!(row_text(&harness, 0).contains("✉ Message"), "{frame}");
            assert!(row_text(&harness, 0).contains(" now "), "{frame}");
            assert!(row_text(&harness, 1).contains("Sam / build-bot"), "{frame}");
            assert!(frame.contains(ELLIPSIS), "{frame}");
            assert!(frame.contains("+2 more . Alt+A"), "{frame}");
            assert!(frame.contains("notifications ● 3"), "{frame}");
        } else {
            assert!(!toast_shown(&harness), "{frame}");
        }
    }
}

#[test]
fn a_notice_that_needs_you_carries_the_mark() {
    for (width, height) in [(80, 24), (40, 20)] {
        let mut harness = Harness::standalone(width, height);
        escalate_through_the_slot(
            &mut harness,
            "Priya / reviewer",
            "should the envoy share docs/plan.md?",
        );
        let frame = harness.draw();
        assert_welcome_snapshot(&format!("needs_you_{width}x{height}"), &frame);
        if width == 80 {
            assert!(
                row_text(&harness, 0).contains("? Envoy needs you ●"),
                "{frame}"
            );
            assert!(!frame.contains("more . Alt+A"), "{frame}");
        }
    }
}

/// One escalated question files one notice, the needs-you one from the
/// asking peer; the escalation record's own line is only logged.
#[test]
fn an_escalated_question_files_exactly_one_notice() {
    let mut harness = Harness::standalone(80, 24);
    escalate_through_the_slot(&mut harness, "Priya / reviewer", "share docs/plan.md?");

    let store = harness.app.notices.store();
    assert_eq!(store.unread(), 1);
    assert_eq!(store.unread_needing_you(), 1);
    let filed = store.newest_first();
    assert_eq!(filed[0].source(), NoticeSource::Escalation);
    assert_eq!(filed[0].who(), "Priya / reviewer");
    assert!(
        filed[0].summary().starts_with("Asks: share docs/plan.md?"),
        "{}",
        filed[0].summary()
    );
}

/// Alt+A opens the list over the transcript and reads every notice in it;
/// the mute is left as it was.
#[test]
fn alt_a_at_the_composer_opens_the_list_and_reads_it() {
    let mut harness = Harness::standalone(80, 24);
    file(&mut harness, NoticeSource::Knock, "Jo", "knocks");
    assert_eq!(harness.app.notices.store().unread(), 1);

    assert!(harness.press_event(alt(KeyCode::Char('a'))).is_none());

    let after = harness.draw();
    assert_eq!(
        harness.app.layer(),
        Layer::Overlay(OverlayKind::Notices),
        "{after}"
    );
    assert!(after.contains("Notifications"), "{after}");
    assert!(after.contains("Jo: knocks"), "{after}");
    assert_eq!(harness.app.notices.store().unread(), 0);
    assert!(!after.contains("(muted)"), "{after}");
}

/// `.notifications` opens the list and reads it as Alt+A does, under the
/// active prefix, between turns and during one, and is never handed on
/// as a line to run or hold.
#[test]
fn the_notifications_command_opens_the_list_instead_of_reaching_the_repl() {
    for (prefix, line) in [
        (CommandPrefix::Dot, ".notifications"),
        (CommandPrefix::Slash, "/notifications"),
    ] {
        let config = Arc::new(AppConfig {
            command_prefix: prefix,
            ..(*plain_config()).clone()
        });
        let mut harness = Harness::new(80, 24, config, FooterInfo::default());
        file(&mut harness, NoticeSource::Knock, "Jo", "knocks");
        harness.type_text(line);
        assert_eq!(harness.press(KeyCode::Enter), None, "{line}");
        assert_eq!(harness.app.composer_text(), "");
        assert_eq!(
            harness.app.layer(),
            Layer::Overlay(OverlayKind::Notices),
            "{line}"
        );
        assert!(harness.draw().contains("Jo: knocks"), "{line}");
        assert_eq!(harness.app.notices.store().unread(), 0, "{line}");
        harness.press(KeyCode::Esc);
        assert!(harness.app.overlay.is_none(), "{line}");

        harness.app.begin_turn("work", false);
        file(&mut harness, NoticeSource::Knock, "Sam", "knocks too");
        harness.type_text(line);
        assert_eq!(harness.press(KeyCode::Enter), None, "{line}");
        assert!(harness.app.queued.is_empty(), "{line}");
        assert_eq!(
            harness.app.layer(),
            Layer::Overlay(OverlayKind::Notices),
            "{line}"
        );
        assert_eq!(harness.app.notices.store().unread(), 0, "{line}");
    }
}

/// A macro named `notifications` shadows the command: the line goes to
/// the REPL as typed, sent between turns and held during one, no list
/// opens, and the macro's cell gets no tip.
#[test]
fn a_notifications_macro_takes_the_notifications_command() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.macros = vec![(
        NOTIFICATIONS_COMMAND.to_string(),
        "my notifications".to_string(),
    )];
    harness.type_text(".notifications");
    assert_eq!(
        harness.press(KeyCode::Enter),
        Some(Command::Submit(".notifications".to_string(), Vec::new()))
    );
    assert!(harness.app.overlay.is_none());

    harness.app.begin_turn(".notifications", true);
    harness.app.end_turn(
        true,
        &TurnOutcome {
            captured: "the macro ran\n".to_string(),
            ..TurnOutcome::default()
        },
    );
    assert!(matches!(
        harness.app.transcript.cells().last(),
        Some(Cell::Command { hint: None, .. })
    ));

    harness.app.begin_turn("work", false);
    harness.type_text(".notifications");
    assert_eq!(harness.press(KeyCode::Enter), None);
    assert!(harness.app.overlay.is_none());
    assert_eq!(
        harness
            .app
            .queued
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>(),
        [".notifications"]
    );
}

#[test]
fn a_toast_in_its_last_moments_is_drawn_dim() {
    for (width, height) in [(80, 24), (40, 20)] {
        let mut harness = Harness::standalone(width, height);
        file(
            &mut harness,
            NoticeSource::Job,
            "job_4f2a",
            "cargo test --all finished",
        );
        harness.render();
        harness.clock.advance(TOAST_SHOW - TOAST_FADE);
        let frame = harness.draw();
        assert_welcome_snapshot(&format!("fading_{width}x{height}"), &frame);
        if width == 80 {
            assert!(toast_shown(&harness), "{frame}");
            assert!(sender_dim(&harness), "{frame}");
        }
    }
}

#[test]
fn a_muted_footer_says_so_and_no_toast_is_drawn() {
    for (width, height) in [(80, 24), (40, 20)] {
        let mut harness = Harness::standalone(width, height);
        harness.press_event(alt(KeyCode::Char('z')));
        if width == 80 {
            let frame = harness.draw();
            assert!(frame.contains("notifications ● 0 (muted)"), "{frame}");
        }
        file(
            &mut harness,
            NoticeSource::Knock,
            "Jo",
            "Wants to message you.",
        );
        let frame = harness.draw();
        assert_welcome_snapshot(&format!("muted_footer_{width}x{height}"), &frame);
        assert!(!toast_shown(&harness), "{frame}");
        if width == 80 {
            assert!(frame.contains("notifications ● 1 (muted)"), "{frame}");
        }
    }
}

#[test]
fn a_crowded_footer_drops_the_label_before_the_mute() {
    for (width, height) in [(80, 24), (40, 20)] {
        let mut harness = Harness::new(width, height, plain_config(), crowded_footer());
        harness.press_event(alt(KeyCode::Char('z')));
        file(&mut harness, NoticeSource::Job, "job_1", "done");
        let frame = harness.draw();
        assert_welcome_snapshot(&format!("narrow_footer_{width}x{height}"), &frame);
        assert!(
            !row_text(&harness, height - 1).contains("notifications"),
            "{frame}"
        );
        if width == 80 {
            assert!(
                row_text(&harness, height - 1).contains(" . ● 1 (muted)"),
                "{frame}"
            );
        }
    }
    let mut harness = Harness::new(70, 24, plain_config(), crowded_footer());
    harness.press_event(alt(KeyCode::Char('z')));
    file(&mut harness, NoticeSource::Job, "job_1", "done");
    let frame = harness.draw();
    assert!(row_text(&harness, 23).contains("jobs 0 . ● 1"), "{frame}");
    assert!(!frame.contains("(muted)"), "{frame}");
}

#[test]
fn no_toast_is_drawn_under_sixty_columns() {
    for (width, height) in [(TOAST_MIN_COLUMNS - 1, 24), (40, 20)] {
        let mut harness = Harness::standalone(width, height);
        file_three(&mut harness);
        let frame = harness.draw();
        assert_welcome_snapshot(&format!("under_60_{width}x{height}"), &frame);
        assert!(!toast_shown(&harness), "{frame}");
        assert!(!frame.contains("more . Alt+A"), "{frame}");
    }
}

#[test]
fn a_toast_is_drawn_at_sixty_columns() {
    let mut harness = Harness::standalone(TOAST_MIN_COLUMNS, 24);
    file_three(&mut harness);
    let frame = harness.draw();
    assert!(toast_shown(&harness), "{frame}");
    assert!(frame.contains("+2 more . Alt+A"), "{frame}");
}

/// Whether the toast's card spans the top row at the top right of a
/// transcript `transcript_width` columns wide.
fn toast_beside_the_panel(harness: &Harness, transcript_width: u16) -> bool {
    let buffer = harness.terminal.backend().buffer();
    let left = transcript_width - TOAST_WIDTH - 1;
    buffer[(left, 0)].symbol() == "┌" && buffer[(left + TOAST_WIDTH - 1, 0)].symbol() == "┐"
}

fn open_the_todo_panel(harness: &mut Harness) {
    harness
        .app
        .handle_msg(UiMsg::TodoUpdated(todo_list("", todo_items())));
    harness.app.handle_key(ctrl(KeyCode::Char('x')));
    assert!(harness.app.todo.visible());
}

/// The toast draws over the transcript beside the todo panel, so the panel's
/// columns read as they do with no toast at all.
#[test]
fn a_toast_stays_clear_of_the_todo_panel_over_a_transcript_of_sixty_columns_or_more() {
    let (width, height) = (100, 24);
    let transcript_width = width - TodoPanel::width_beside(width).unwrap();
    assert!(transcript_width >= TOAST_MIN_COLUMNS);
    let mut bare = Harness::standalone(width, height);
    open_the_todo_panel(&mut bare);
    bare.draw();
    let mut harness = Harness::standalone(width, height);
    open_the_todo_panel(&mut harness);
    file(&mut harness, NoticeSource::Reply, "Lee", "answered");
    let frame = harness.draw();

    assert!(
        toast_beside_the_panel(&harness, transcript_width),
        "{frame}"
    );
    let panel_rows = |harness: &Harness| -> Vec<String> {
        let buffer = harness.terminal.backend().buffer();
        (0..8)
            .map(|y| {
                (transcript_width..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect()
            })
            .collect()
    };
    assert_eq!(panel_rows(&harness), panel_rows(&bare), "{frame}");
}

/// The width rule applies to the transcript the toast draws over: with the
/// todo panel leaving it under sixty columns the toast is hidden and its
/// clock stands still until the transcript is wide enough again.
#[test]
fn a_toast_is_hidden_with_its_clock_paused_over_a_transcript_under_sixty_columns() {
    let mut harness = Harness::standalone(80, 24);
    toast_one_second_in(&mut harness);
    open_the_todo_panel(&mut harness);
    let narrow = 80 - TodoPanel::width_beside(80).unwrap();
    assert!(narrow < TOAST_MIN_COLUMNS);
    for _ in 0..2 {
        harness.render();
        harness.app.frame_drawn();
        let frame = harness.draw();
        assert!(!frame.contains("answered"), "{frame}");
        assert_eq!(harness.app.frames.due_at(), None);
        harness.clock.advance(Duration::from_secs(60));
    }

    harness.resize(100, 24);
    harness.render();
    harness.app.frame_drawn();
    let wide = 100 - TodoPanel::width_beside(100).unwrap();
    assert!(toast_beside_the_panel(&harness, wide), "{}", harness.draw());
    let resumed_at = harness.clock.now();
    assert_eq!(
        harness.app.frames.due_at(),
        Some(resumed_at + TOAST_SHOW - TOAST_FADE - Duration::from_secs(1))
    );
}

/// Below the rows the card needs no toast is drawn and none is waited for.
#[test]
fn no_toast_is_drawn_or_waited_for_on_a_frame_too_short_for_it() {
    let mut harness = Harness::standalone(80, 8);
    file(&mut harness, NoticeSource::Reply, "Lee", "answered");
    harness.render();
    harness.app.frame_drawn();
    let frame = harness.draw();
    assert!(!toast_shown(&harness), "{frame}");
    assert!(!frame.contains("answered"), "{frame}");
    assert_eq!(harness.app.frames.due_at(), None);
}

/// The field shows the dot and the whole count or nothing, never a count
/// cut short.
#[test]
fn the_footer_field_drops_out_rather_than_cut_a_two_digit_count() {
    let mut harness = Harness::standalone(80, 24);
    for n in 0..12 {
        file(&mut harness, NoticeSource::Job, &format!("job_{n}"), "done");
    }
    let text = |room: usize| -> String {
        harness
            .app
            .notices
            .footer_spans(room, &harness.app.theme)
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    };
    // Every character of the field is one column wide.
    let bare = " . ● 12";
    assert_eq!(text(bare.chars().count()), bare);
    assert_eq!(text(bare.chars().count() - 1), "");
}

/// A three line body shows its first two lines, the second cut.
#[test]
fn a_toast_shows_the_body_in_two_lines() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.handle_msg(UiMsg::MeshNotice {
        source: NoticeSource::Access,
        who: "Kim".to_string(),
        summary: "Kim asks to read files".to_string(),
        body: "Kim asks to read files\nsrc/main.rs\nsrc/lib.rs".to_string(),
        next_step: None,
    });
    let frame = harness.draw();
    assert!(
        row_text(&harness, 2).contains("Kim asks to read files"),
        "{frame}"
    );
    assert!(row_text(&harness, 3).contains("src/main.rs"), "{frame}");
    assert!(row_text(&harness, 3).contains(ELLIPSIS), "{frame}");
    assert!(!frame.contains("src/lib.rs"), "{frame}");
}

#[test]
fn a_toast_with_no_body_shows_the_summary() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.handle_msg(UiMsg::MeshNotice {
        source: NoticeSource::Mesh,
        who: "Mesh".to_string(),
        summary: "mesh is on".to_string(),
        body: String::new(),
        next_step: None,
    });
    let frame = harness.draw();
    assert!(row_text(&harness, 2).contains("mesh is on"), "{frame}");
}

/// A notification past the line and length caps still toasts in
/// `TOAST_TEXT_LINES` rows of text, the last cut.
#[test]
fn a_toast_of_a_notice_past_the_caps_keeps_to_its_rows() {
    let mut harness = Harness::standalone(80, 24);
    let slot = Arc::new(MeshSlot::default());
    let (tx, mut rx) = unbounded_channel();
    let _log = MeshNoticeLog::install(&slot, tx);
    let long = "word ".repeat(NOTIFICATION_LINE_MAX_CHARS / 4);
    let rest: Vec<String> = (1..=NOTIFICATION_MAX_LINES + 4)
        .map(|n| format!("line {n}"))
        .collect();
    slot.notify(Notification::new(
        Source::Message,
        format!("{long}\n{}", rest.join("\n")),
    ));
    while let Ok(msg) = rx.try_recv() {
        harness.app.handle_msg(msg);
    }

    let frame = harness.draw();
    let last_text_row = 1 + u16::try_from(TOAST_TEXT_LINES).unwrap();
    let buffer = harness.terminal.backend().buffer();
    assert_eq!(
        buffer[(TOAST_X, last_text_row + 1)].symbol(),
        "└",
        "{frame}"
    );
    assert!(
        row_text(&harness, last_text_row).contains(ELLIPSIS),
        "{frame}"
    );
    assert!(!frame.contains("line 1"), "{frame}");
}

/// Past the cap the oldest waiting toasts are dropped from the queue; the
/// store still counts them.
#[test]
fn the_toast_queue_keeps_only_the_newest() {
    let mut harness = Harness::standalone(80, 24);
    let filed = TOAST_QUEUE_MAX + 3;
    for n in 0..filed {
        file(
            &mut harness,
            NoticeSource::Message,
            "Sam",
            &format!("message {n}"),
        );
    }
    let frame = harness.draw();
    assert!(
        frame.contains(&format!("+{TOAST_QUEUE_MAX} more . Alt+A")),
        "{frame}"
    );
    assert!(
        frame.contains(&format!("notifications ● {filed}")),
        "{frame}"
    );
    for _ in 0..=TOAST_QUEUE_MAX {
        assert!(toast_shown(&harness), "{}", harness.draw());
        harness.clock.advance(TOAST_SHOW);
        harness.render();
    }
    assert!(!toast_shown(&harness), "{}", harness.draw());
}

#[test]
fn a_waiting_toast_that_needs_you_outlasts_a_burst_of_job_notices() {
    let mut harness = Harness::standalone(80, 24);
    file(&mut harness, NoticeSource::Job, "job_0", "done");
    harness.render();
    file(&mut harness, NoticeSource::Knock, "Jo", "knocks");
    for n in 1..=10 {
        file(&mut harness, NoticeSource::Job, &format!("job_{n}"), "done");
    }

    let mut senders = Vec::new();
    while toast_shown(&harness) {
        senders.push(row_text(&harness, SENDER_ROW));
        harness.clock.advance(TOAST_SHOW);
        harness.render();
    }
    assert_eq!(senders.len(), 1 + TOAST_QUEUE_MAX, "{senders:?}");
    assert!(
        senders.last().is_some_and(|row| row.contains("Jo")),
        "{senders:?}"
    );
    assert_eq!(harness.app.notices.store().unread(), 12);
}

#[test]
fn muting_takes_down_the_toast_on_screen_and_the_footer_still_counts() {
    let mut harness = Harness::standalone(80, 24);
    file(&mut harness, NoticeSource::Reply, "Lee", "answered");
    harness.render();
    assert!(toast_shown(&harness));
    harness.press_event(alt(KeyCode::Char('z')));
    let frame = harness.draw();
    assert!(!toast_shown(&harness), "{frame}");
    assert!(frame.contains("notifications ● 1 (muted)"), "{frame}");
}

#[test]
fn the_toast_takes_its_source_colour_and_the_mark_its_own() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.set_no_color(false);
    file(
        &mut harness,
        NoticeSource::Escalation,
        "Priya",
        "Priya asks: share it?",
    );
    let frame = harness.draw();
    let theme = &harness.app.theme;
    let buffer = harness.terminal.backend().buffer();
    let glyph = &buffer[(TOAST_X + 1, 0)];
    assert_eq!(glyph.fg, theme.notice_attention.fg.unwrap(), "{frame}");
    assert!(glyph.modifier.contains(Modifier::BOLD), "{frame}");
    let mark = (TOAST_X..80)
        .map(|x| &buffer[(x, 0)])
        .find(|cell| cell.symbol() == "●")
        .expect("the title carries the mark");
    assert_eq!(mark.fg, theme.notice_needs_you.fg.unwrap(), "{frame}");
    let sender = &buffer[(TOAST_X + 1, SENDER_ROW)];
    assert!(sender.modifier.contains(Modifier::BOLD), "{frame}");
    assert!(!sender.modifier.contains(Modifier::DIM), "{frame}");
}

#[test]
fn the_footer_mark_is_lit_only_while_an_unread_notice_needs_you() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.set_no_color(false);
    file(&mut harness, NoticeSource::Job, "job_1", "done");
    harness.render();
    assert_eq!(
        footer_mark(&harness).fg,
        harness.app.theme.faded.fg.unwrap()
    );
    file(&mut harness, NoticeSource::Knock, "Jo", "knocks");
    harness.render();
    let mark = footer_mark(&harness);
    let lit = harness.app.theme.notice_needs_you;
    assert_eq!(mark.fg, lit.fg.unwrap());
    assert!(mark.modifier.contains(Modifier::BOLD));
}

#[test]
fn under_no_color_the_footer_keeps_its_glyph_and_drops_the_colour() {
    let mut harness = Harness::standalone(80, 24);
    file(&mut harness, NoticeSource::Knock, "Jo", "knocks");
    harness.render();
    assert!(row_text(&harness, 23).contains(" . notifications ● 1"));
    let mark = footer_mark(&harness);
    assert_eq!(mark.fg, Color::Reset);
    assert!(mark.modifier.contains(Modifier::BOLD));
}

#[test]
fn nothing_shows_in_the_footer_with_no_unread_notice() {
    let mut harness = Harness::standalone(80, 24);
    let frame = harness.draw();
    assert!(!frame.contains("notifications"), "{frame}");
}

/// Five seconds each, the last 600 ms dim, the next one after it, and the
/// clock standing still while a pop-up covers the transcript; every change
/// is asked for as a frame, with no input.
#[test]
fn each_toast_shows_for_five_seconds_fades_and_gives_way() {
    let mut harness = Harness::standalone(80, 24);
    file(&mut harness, NoticeSource::Reply, "Lee", "first");
    file(&mut harness, NoticeSource::Mesh, "Mesh", "second");
    harness.render();
    harness.app.frame_drawn();
    let shown_at = harness.clock.now();
    assert!(row_text(&harness, 0).contains("◆ Mesh"));
    assert!(!sender_dim(&harness));
    assert_eq!(
        harness.app.frames.due_at(),
        Some(shown_at + TOAST_SHOW - TOAST_FADE)
    );

    harness
        .clock
        .advance(TOAST_SHOW - TOAST_FADE - Duration::from_millis(1));
    harness.render();
    assert!(!sender_dim(&harness));

    harness.clock.advance(Duration::from_millis(1));
    harness.render();
    harness.app.frame_drawn();
    assert!(row_text(&harness, 0).contains("◆ Mesh"));
    assert!(sender_dim(&harness));
    assert_eq!(harness.app.frames.due_at(), Some(shown_at + TOAST_SHOW));

    harness.clock.advance(TOAST_FADE / 2);
    harness.press(KeyCode::Char('?'));
    harness.render();
    harness.app.frame_drawn();
    assert!(!toast_shown(&harness));
    assert_eq!(harness.app.frames.due_at(), None);
    harness.clock.advance(Duration::from_secs(60));
    harness.render();
    harness.press(KeyCode::Esc);
    harness.render();
    harness.app.frame_drawn();
    assert!(row_text(&harness, 0).contains("◆ Mesh"));
    assert!(sender_dim(&harness));
    let resumed_at = harness.clock.now();
    assert_eq!(
        harness.app.frames.due_at(),
        Some(resumed_at + TOAST_FADE / 2)
    );

    harness.clock.advance(TOAST_FADE / 2);
    harness.render();
    assert!(row_text(&harness, 0).contains("↩ Reply"));
    assert!(!sender_dim(&harness));
    assert!(!row_text(&harness, 4).contains("more"));

    harness.clock.advance(TOAST_SHOW);
    harness.render();
    harness.app.frame_drawn();
    assert!(!toast_shown(&harness));
    assert_eq!(harness.app.frames.due_at(), None);
    assert!(harness.draw().contains("notifications ● 2"));
}

/// A toast one second into its showing.
fn toast_one_second_in(harness: &mut Harness) {
    file(harness, NoticeSource::Reply, "Lee", "answered");
    harness.render();
    harness.app.frame_drawn();
    harness.clock.advance(Duration::from_secs(1));
    harness.render();
}

/// With something covering the toast for a minute, no toast is drawn and
/// no frame is asked for on its behalf.
fn assert_toast_paused_for_a_minute(harness: &mut Harness) {
    harness.render();
    harness.app.frame_drawn();
    assert!(!toast_shown(harness), "{}", harness.draw());
    assert_eq!(harness.app.frames.due_at(), None);
    harness.clock.advance(Duration::from_secs(60));
    harness.render();
    harness.app.frame_drawn();
    assert!(!toast_shown(harness), "{}", harness.draw());
    assert_eq!(harness.app.frames.due_at(), None);
}

/// Once uncovered, the toast picks up one second in, where it stopped.
fn assert_toast_resumed_one_second_in(harness: &mut Harness) {
    harness.render();
    harness.app.frame_drawn();
    assert!(toast_shown(harness), "{}", harness.draw());
    assert!(!sender_dim(harness));
    let resumed_at = harness.clock.now();
    assert_eq!(
        harness.app.frames.due_at(),
        Some(resumed_at + TOAST_SHOW - TOAST_FADE - Duration::from_secs(1))
    );
}

/// The pager stops the toast's clock as a pop-up does, and asks for no
/// frame on its behalf while it is up.
#[test]
fn the_toast_clock_stands_still_under_the_pager() {
    let mut harness = Harness::standalone(80, 24);
    toast_one_second_in(&mut harness);
    harness.app.open_pager(Pager::root());
    assert_toast_paused_for_a_minute(&mut harness);
    harness.press(KeyCode::Char('q'));
    assert!(harness.app.pager().is_none());
    assert_toast_resumed_one_second_in(&mut harness);
}

#[test]
fn the_toast_clock_stands_still_under_a_confirm_prompt() {
    let mut harness = Harness::standalone(80, 24);
    toast_one_second_in(&mut harness);
    let asker = ask_on_a_thread(&mut harness, confirm_request(None));
    assert_toast_paused_for_a_minute(&mut harness);
    harness.press(KeyCode::Esc);
    assert_eq!(asker.join().unwrap().unwrap(), PromptAnswer::Cancelled);
    assert!(harness.app.prompts.is_empty());
    assert_toast_resumed_one_second_in(&mut harness);
}

#[test]
fn the_toast_clock_stands_still_under_the_history_search_band() {
    let mut harness = Harness::standalone(80, 24);
    toast_one_second_in(&mut harness);
    harness.app.handle_key(ctrl(KeyCode::Char('r')));
    assert!(matches!(harness.app.view, View::HistorySearch(_)));
    assert_toast_paused_for_a_minute(&mut harness);
    harness.press(KeyCode::Esc);
    assert!(matches!(harness.app.view, View::Composer));
    assert_toast_resumed_one_second_in(&mut harness);
}

#[test]
fn notices_filed_while_muted_never_toast() {
    let mut harness = Harness::standalone(80, 24);
    harness.press_event(alt(KeyCode::Char('z')));
    file(&mut harness, NoticeSource::Knock, "Jo", "knocks");
    harness.render();
    harness.press_event(alt(KeyCode::Char('z')));
    let frame = harness.draw();
    assert!(!toast_shown(&harness), "{frame}");
    assert!(frame.contains("notifications ● 1"), "{frame}");
    assert!(!frame.contains("(muted)"), "{frame}");
}

#[test]
fn a_finished_job_files_a_notice_and_no_cell() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.handle_msg(UiMsg::JobFinished {
        job_id: "job_unknown".to_string(),
        tool: "execute_command".to_string(),
        ok: false,
        error: Some("exit 1".to_string()),
        root: true,
    });
    harness.app.handle_msg(UiMsg::JobFinished {
        job_id: "job_2".to_string(),
        tool: "web_search".to_string(),
        ok: true,
        error: None,
        root: true,
    });

    let store = harness.app.notices.store();
    assert_eq!(store.unread(), 2);
    assert_eq!(store.unread_needing_you(), 0);
    let newest_first = store.newest_first();
    assert_eq!(newest_first[0].summary(), "web_search finished");
    assert_eq!(newest_first[0].source(), NoticeSource::Job);
    assert_eq!(newest_first[1].source(), NoticeSource::JobFailed);
    assert_eq!(newest_first[1].who(), "job_unknown");
    assert_eq!(newest_first[1].summary(), "execute_command failed: exit 1");
    assert!(harness.app.transcript.welcome_only());
}

/// A child's job still ends its row and the prompts it asked, but files no
/// notice: only the root's jobs are the user's to hear about.
#[test]
fn a_child_s_finished_job_ends_its_row_and_files_no_notice() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.handle_msg(UiMsg::JobStarted {
        job_id: "job_child".to_string(),
        tool: "execute_command".to_string(),
    });
    harness.app.handle_msg(UiMsg::JobFinished {
        job_id: "job_child".to_string(),
        tool: "execute_command".to_string(),
        ok: false,
        error: Some("exit 1".to_string()),
        root: false,
    });

    assert_eq!(harness.app.notices.store().unread(), 0);
    let frame = harness.draw();
    assert!(!toast_shown(&harness), "{frame}");
    assert!(frame.contains("job_child  failed"), "{frame}");
}

#[test]
fn a_failed_job_notice_sums_up_in_the_error_s_first_line() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.handle_msg(UiMsg::JobFinished {
        job_id: "job_1".to_string(),
        tool: "execute_command".to_string(),
        ok: false,
        error: Some("exit 1\nstderr: boom".to_string()),
        root: true,
    });
    harness.app.handle_msg(UiMsg::JobFinished {
        job_id: "job_2".to_string(),
        tool: "web_search".to_string(),
        ok: false,
        error: None,
        root: true,
    });

    let newest_first = harness.app.notices.store().newest_first();
    assert!(
        newest_first
            .iter()
            .all(|notice| notice.source() == NoticeSource::JobFailed)
    );
    assert_eq!(newest_first[0].summary(), "web_search failed");
    assert_eq!(newest_first[0].body(), "web_search failed");
    assert_eq!(newest_first[1].summary(), "execute_command failed: exit 1");
    assert_eq!(
        newest_first[1].body(),
        "execute_command failed: exit 1\nstderr: boom"
    );
}

/// The capture is process-wide, so the harness's own reports land in it
/// too; only the probe text is looked for, and the rest is passed through.
#[test]
#[serial]
fn a_mesh_notice_lands_in_the_store_and_prints_nothing() {
    let mut harness = Harness::standalone(80, 24);
    let slot = Arc::new(MeshSlot::default());
    let (tx, mut rx) = unbounded_channel();
    let _log = MeshNoticeLog::install(&slot, tx);

    let guard = FdRedirect::begin(|_| {}).unwrap();
    slot.notify(Notification::new(
        Source::Knock,
        "notice-probe-k7w asks to be trusted",
    ));
    let captured = guard.finish();
    pass_through(&captured);

    assert!(!captured.contains("notice-probe-k7w"), "{captured}");
    while let Ok(msg) = rx.try_recv() {
        harness.app.handle_msg(msg);
    }
    let store = harness.app.notices.store();
    assert_eq!(store.unread(), 1);
    assert_eq!(store.unread_needing_you(), 1);
    let filed = store.newest_first();
    assert_eq!(filed[0].source(), NoticeSource::Knock);
    assert_eq!(filed[0].who(), "Contact request");
    assert_eq!(filed[0].summary(), "notice-probe-k7w asks to be trusted");
    assert!(harness.app.transcript.welcome_only());
}

/// What the exit path does before the exit work saves: the notices filed
/// during the run join the context's session.
#[test]
fn a_notice_filed_during_the_run_is_in_the_saved_session() {
    let mut ctx = chat_ctx();
    let mut session = Session::default();
    session.set_name("notices".to_string());
    ctx.session = Some(session);
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    file(
        &mut harness,
        NoticeSource::Access,
        "Kim",
        "Asks to read src/",
    );
    assert!(ctx.notices.is_empty());

    let shown = harness.app.notices.store().clone();
    harness.app.notices.sync_with(&mut ctx);

    let session = ctx.session.as_ref().unwrap();
    assert!(!session.dirty());
    assert!(!session.incidental_dirty());
    let yaml = serde_yaml::to_string(session).unwrap();
    assert!(yaml.contains("notifications:"), "{yaml}");
    assert!(yaml.contains("Asks to read src/"), "{yaml}");
    assert_eq!(shown, ctx.notices);
}

/// Opening the list reads what it shows. That marks the session
/// incidentally dirty, so a file it already has keeps the reads without the
/// exit asking to save.
#[test]
fn reading_notices_in_the_list_marks_the_session_incidentally_with_them_read() {
    let mut ctx = chat_ctx();
    let mut session = Session::default();
    session.set_name("notices".to_string());
    ctx.session = Some(session);
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    file(&mut harness, NoticeSource::Knock, "Jo", "knocks");
    harness.app.notices.sync_with(&mut ctx);
    assert!(!ctx.session.as_ref().unwrap().dirty());
    assert!(!ctx.session.as_ref().unwrap().incidental_dirty());

    open_the_list(&mut harness);
    harness.app.notices.sync_with(&mut ctx);

    let session = ctx.session.as_ref().unwrap();
    assert!(session.incidental_dirty());
    assert!(!session.dirty());
    let yaml = serde_yaml::to_string(session).unwrap();
    assert!(yaml.contains("read: true"), "{yaml}");
}

/// More filed while the context is away than the store holds: the newest
/// reach it.
#[test]
fn past_the_cap_the_newest_pending_notices_reach_the_context() {
    let mut ctx = chat_ctx();
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    let filed = NOTICES_MAX + 2;
    for n in 0..filed {
        file(
            &mut harness,
            NoticeSource::Job,
            "job_1",
            &format!("job {n} done"),
        );
    }

    harness.app.notices.sync_with(&mut ctx);

    assert_eq!(ctx.notices.unread(), NOTICES_MAX);
    let summaries: Vec<&str> = ctx
        .notices
        .newest_first()
        .into_iter()
        .map(|notice| notice.summary())
        .collect();
    assert_eq!(summaries[0], format!("job {} done", filed - 1));
    assert_eq!(summaries[NOTICES_MAX - 1], "job 2 done");
}

#[test]
fn notices_a_session_brings_back_are_counted_but_never_toast() {
    let mut ctx = chat_ctx();
    let mut session = Session::default();
    session.set_name("restored".to_string());
    let mut restored = NoticeStore::default();
    restored.apply(NoticeChange::Filed(Notice::new(
        NoticeSource::Knock,
        "Jo",
        "knocked",
        "",
        1,
    )));
    session.sync_notices(&restored);
    ctx.session = Some(session);
    ctx.notices = restored;
    let mut harness = Harness::for_ctx(&ctx);

    harness.app.sync_from_ctx(&mut ctx);
    let frame = harness.draw();

    assert!(!toast_shown(&harness), "{frame}");
    assert!(frame.contains("notifications ● 1"), "{frame}");
}

fn open_the_list(harness: &mut Harness) {
    assert!(harness.press_event(alt(KeyCode::Char('a'))).is_none());
    assert_eq!(harness.app.layer(), Layer::Overlay(OverlayKind::Notices));
}

/// The idle hint names the list's chord only while a notice is unread, after
/// the threads chord, and a narrow frame drops the entries after it first.
#[test]
fn the_idle_hint_names_the_notices_chord_only_while_one_is_unread() {
    let status = |harness: &Harness, width: u16| {
        harness
            .app
            .status_text(width)
            .map(|line| line.to_string())
            .unwrap_or_default()
    };
    let with_notices = "? = keys  Alt+T = tasks  Alt+S = threads  Alt+A = notifications  Alt+R = runs  Alt+X = todo";
    let mut harness = Harness::standalone(100, 24);
    assert_eq!(status(&harness, 100), IDLE_STATUS_WITH_HELP);

    file(&mut harness, NoticeSource::Job, "job_1", "done");
    assert_eq!(status(&harness, 100), with_notices);
    assert!(harness.draw().contains(with_notices));
    let without_todo =
        "? = keys  Alt+T = tasks  Alt+S = threads  Alt+A = notifications  Alt+R = runs";
    assert_eq!(status(&harness, without_todo.len() as u16), without_todo);
    assert_eq!(
        status(&harness, without_todo.len() as u16 - 1),
        "? = keys  Alt+T = tasks  Alt+S = threads  Alt+A = notifications"
    );
    harness.type_text("draft");
    assert_eq!(
        status(&harness, 100),
        "Alt+T = tasks  Alt+S = threads  Alt+A = notifications  Alt+R = runs  Alt+X = todo  Alt+M = mesh"
    );
    press_ctrl(&mut harness, 'c');

    open_the_list(&mut harness);
    harness.press(KeyCode::Esc);
    assert_eq!(status(&harness, 100), IDLE_STATUS_WITH_HELP);
    assert!(harness.draw().contains(IDLE_STATUS_WITH_HELP));
}

fn open_the_selected(harness: &mut Harness) {
    harness.press(KeyCode::Enter);
    assert!(
        matches!(
            harness.app.layer(),
            Layer::Overlay(OverlayKind::Notice(NoticeFocus::Body))
        ),
        "{}",
        harness.draw()
    );
}

/// Three notices read by a first look at the list, then two filed after
/// it closed, the newest needing the user.
fn file_read_and_unread(harness: &mut Harness) {
    file_three(harness);
    open_the_list(harness);
    harness.press(KeyCode::Esc);
    file(
        harness,
        NoticeSource::Job,
        "job_4f2a",
        "cargo test --all finished",
    );
    file(
        harness,
        NoticeSource::Knock,
        "Jo / desk",
        "Wants to message you.",
    );
}

/// A message whose body runs well past the rows an opened notice has.
fn file_a_long_message(harness: &mut Harness) {
    let steps: Vec<String> = (1..=30)
        .map(|n| format!("- step {n} of the release"))
        .collect();
    harness.app.handle_msg(UiMsg::MeshNotice {
        source: NoticeSource::Message,
        who: "Sam / build-bot".to_string(),
        summary: "Sent the release checklist".to_string(),
        body: format!("Sent the **release checklist**:\n\n{}", steps.join("\n")),
        next_step: None,
    });
}

/// The cell where `needle` starts on row `y`.
fn cell_at(harness: &Harness, y: u16, needle: &str) -> ratatui::buffer::Cell {
    let buffer = harness.terminal.backend().buffer();
    let symbols: Vec<&str> = (0..buffer.area.width)
        .map(|x| buffer[(x, y)].symbol())
        .collect();
    let wanted: Vec<String> = needle.chars().map(String::from).collect();
    let x = symbols
        .windows(wanted.len())
        .position(|window| window.iter().zip(&wanted).all(|(a, b)| a == b))
        .unwrap_or_else(|| panic!("{needle:?} is not on row {y}"));
    buffer[(u16::try_from(x).unwrap(), y)].clone()
}

#[test]
fn the_list_shows_unread_read_and_needs_you_rows_newest_first() {
    for (width, height) in [(80, 24), (40, 20)] {
        let mut harness = Harness::standalone(width, height);
        file_read_and_unread(&mut harness);
        open_the_list(&mut harness);
        let frame = harness.draw();
        assert_welcome_snapshot(&format!("notices_list_{width}x{height}"), &frame);
        assert_eq!(harness.app.notices.store().unread(), 0);
        assert!(frame.contains("Notifications"), "{frame}");
        if width == 80 {
            assert!(frame.contains(" 2 unread . 1 need you "), "{frame}");
            assert!(row_text(&harness, 2).contains("▸●"), "{frame}");
            assert!(row_text(&harness, 2).contains("Jo / desk"), "{frame}");
            assert!(row_text(&harness, 3).contains("Job finished"), "{frame}");
            assert!(row_text(&harness, 4).contains("Sam / build-bot"), "{frame}");
            assert!(
                cell_at(&harness, 2, "Jo / desk")
                    .modifier
                    .contains(Modifier::BOLD)
            );
            assert!(
                !cell_at(&harness, 4, "Sam / build-bot")
                    .modifier
                    .contains(Modifier::BOLD)
            );
        }
    }
}

#[test]
fn the_empty_list_says_so() {
    for (width, height) in [(80, 24), (40, 20)] {
        let mut harness = Harness::standalone(width, height);
        open_the_list(&mut harness);
        let frame = harness.draw();
        assert_welcome_snapshot(&format!("notices_empty_{width}x{height}"), &frame);
        assert!(frame.contains("No notifications"), "{frame}");
    }
}

/// New arrivals are drawn unread in the open list and stay unread in the
/// store; the next opening reads them, and draws as unread only what was
/// unread when it opened.
#[test]
fn notices_filed_while_the_list_is_open_stay_unread_until_it_is_reopened() {
    let mut harness = Harness::standalone(80, 24);
    file(&mut harness, NoticeSource::Knock, "Jo", "knocks");
    open_the_list(&mut harness);
    file(&mut harness, NoticeSource::Reply, "Lee", "answered");
    let frame = harness.draw();
    assert_eq!(harness.app.notices.store().unread(), 1);
    assert!(row_text(&harness, 2).contains("Lee: answered"), "{frame}");
    assert!(frame.contains(" 2 unread "), "{frame}");

    harness.press(KeyCode::Esc);
    open_the_list(&mut harness);
    let frame = harness.draw();
    assert_eq!(harness.app.notices.store().unread(), 0);
    assert!(frame.contains(" 1 unread . 1 need you "), "{frame}");
    assert!(
        cell_at(&harness, 2, "Lee: answered")
            .modifier
            .contains(Modifier::BOLD)
    );
    assert!(
        !cell_at(&harness, 3, "Jo: knocks")
            .modifier
            .contains(Modifier::BOLD)
    );
}

#[test]
fn reopening_the_list_with_nothing_unread_queues_no_change() {
    let mut ctx = chat_ctx();
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    file(&mut harness, NoticeSource::Knock, "Jo", "knocks");
    open_the_list(&mut harness);
    harness.press(KeyCode::Esc);
    harness.app.notices.sync_with(&mut ctx);
    assert_eq!(ctx.notices.unread(), 0);
    assert_eq!(harness.app.notices.store().newest_first().len(), 1);

    open_the_list(&mut harness);
    assert!(
        harness.app.notices.pending().is_empty(),
        "{:?}",
        harness.app.notices.pending()
    );
}

#[test]
fn an_opened_notice_sits_over_the_list_on_a_narrow_frame() {
    for (width, height) in [(80, 24), (40, 20)] {
        let mut harness = Harness::standalone(width, height);
        file_read_and_unread(&mut harness);
        open_the_list(&mut harness);
        open_the_selected(&mut harness);
        let frame = harness.draw();
        assert_welcome_snapshot(&format!("notice_open_{width}x{height}"), &frame);
        assert!(frame.contains("Contact request"), "{frame}");
        assert!(frame.contains("Wants to message you."), "{frame}");
        if width == 80 {
            assert!(frame.contains("Notifications"), "{frame}");
            assert!(frame.contains("Esc back"), "{frame}");
        }
    }
}

#[test]
fn an_opened_notice_sits_beside_a_narrowed_list_on_a_wide_frame() {
    let mut harness = Harness::standalone(110, 24);
    file_read_and_unread(&mut harness);
    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    let frame = harness.draw();
    assert_welcome_snapshot("notice_side_110x24", &frame);
    assert!(frame.contains("Notifications"), "{frame}");
    assert!(frame.contains("Wants to message you."), "{frame}");
    assert!(frame.contains("Tab/h focus list  Esc back"), "{frame}");
    assert!(!frame.contains("Esc close"), "{frame}");
}

/// The layout is worked out from the width on every frame, so a resize
/// with a notice open moves it between the two at once.
#[test]
fn a_resize_moves_an_opened_notice_between_beside_and_over_the_list() {
    let mut harness = Harness::standalone(110, 24);
    file_read_and_unread(&mut harness);
    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    let corner = |harness: &Harness, x: u16, y: u16| -> String {
        harness.terminal.backend().buffer()[(x, y)]
            .symbol()
            .to_string()
    };

    let frame = harness.draw();
    assert_eq!(corner(&harness, 44, 1), "┐", "{frame}");
    assert_eq!(corner(&harness, 45, 1), "┌", "{frame}");

    harness.resize(80, 24);
    let frame = harness.draw();
    assert_eq!(corner(&harness, 78, 1), "┐", "{frame}");
    assert_eq!(corner(&harness, 6, 3), "┌", "{frame}");
    assert!(frame.contains("Wants to message you."), "{frame}");
}

#[test]
fn a_long_notice_scrolls_and_shows_the_rows_in_view() {
    let mut harness = Harness::standalone(80, 24);
    file_a_long_message(&mut harness);
    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    let frame = harness.draw();
    assert!(frame.contains(" 1-"), "{frame}");
    for _ in 0..3 {
        harness.press(KeyCode::Char('j'));
    }
    let frame = harness.draw();
    assert_welcome_snapshot("notice_scrolled_80x24", &frame);
    assert!(frame.contains(" 4-"), "{frame}");
    assert!(frame.contains("step 2 of the release"), "{frame}");
    assert!(!frame.contains("Sent the release checklist:"), "{frame}");

    for _ in 0..6 {
        harness.press(KeyCode::PageDown);
    }
    let frame = harness.draw();
    assert!(frame.contains("step 30 of the release"), "{frame}");
    assert!(frame.contains(" 28-34/34 "), "{frame}");
    assert!(
        frame.contains("also viewable with .mesh messaging inbox"),
        "{frame}"
    );
}

/// The ` a-b/n ` in the border of an opened notice.
fn rows_in_view(frame: &str) -> (usize, usize, usize) {
    frame
        .split_whitespace()
        .find_map(|token| {
            let token = token.trim_matches(|c: char| !c.is_ascii_digit());
            let (range, total) = token.split_once('/')?;
            let (start, end) = range.split_once('-')?;
            Some((start.parse().ok()?, end.parse().ok()?, total.parse().ok()?))
        })
        .unwrap_or_else(|| panic!("no range shown:\n{frame}"))
}

/// The row of the frame whose text contains `needle`.
fn row_with(harness: &Harness, needle: &str) -> u16 {
    let height = harness.terminal.backend().buffer().area.height;
    (0..height)
        .find(|&y| row_text(harness, y).contains(needle))
        .unwrap_or_else(|| panic!("{needle:?} is on no row"))
}

fn scroll_to_the_bottom(harness: &mut Harness) -> String {
    harness.draw();
    for _ in 0..20 {
        harness.press(KeyCode::PageDown);
    }
    harness.draw()
}

/// A notification past the caps the toast and the log keep, more lines
/// than they count and a line longer than they cut, opens whole, and its
/// last row in view is the command line under a rule.
#[test]
fn an_opened_notice_shows_the_whole_notification_and_ends_with_its_command() {
    let mut harness = Harness::standalone(80, 24);
    let slot = Arc::new(MeshSlot::default());
    let (tx, mut rx) = unbounded_channel();
    let _log = MeshNoticeLog::install(&slot, tx);
    let items: Vec<String> = (1..=20).map(|n| format!("- item {n}")).collect();
    let long = format!("- {}end-of-the-long-line", "word ".repeat(120));
    slot.notify(Notification::new(
        Source::Message,
        format!("{}\n{long}", items.join("\n")),
    ));
    while let Ok(msg) = rx.try_recv() {
        harness.app.handle_msg(msg);
    }
    let body = harness.app.notices.store().newest_first()[0]
        .body()
        .to_string();
    assert_eq!(body, format!("{}\n{long}", items.join("\n")));

    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    let frame = harness.draw();
    assert!(frame.contains("item 1"), "{frame}");

    let frame = scroll_to_the_bottom(&mut harness);
    let (_, end, total) = rows_in_view(&frame);
    assert_eq!(end, total, "{frame}");
    assert!(frame.contains("end-of-the-long-line"), "{frame}");
    assert!(!frame.contains("more lines"), "{frame}");
    let command = row_with(&harness, "also viewable with .mesh messaging inbox");
    assert!(
        row_text(&harness, command - 1).contains(&"─".repeat(20)),
        "{frame}"
    );
    assert!(
        row_text(&harness, command + 1).contains("j/k scroll"),
        "{frame}"
    );
}

#[test]
fn an_opened_escalation_ends_with_the_command_that_answers_it() {
    let mut harness = Harness::standalone(80, 24);
    escalate_through_the_slot(&mut harness, "Priya / reviewer", "share docs/plan.md?");
    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    let frame = scroll_to_the_bottom(&mut harness);
    let command = row_with(&harness, "answer with .mesh envoy answer q-1 \"\"");
    assert!(
        row_text(&harness, command - 1).contains(&"─".repeat(20)),
        "{frame}"
    );
    assert!(!frame.contains("also viewable with"), "{frame}");
}

#[test]
fn the_command_under_an_opened_notice_is_spelled_in_the_slash_prefix() {
    let config = Arc::new(AppConfig {
        command_prefix: CommandPrefix::Slash,
        ..(*plain_config()).clone()
    });
    let footer = FooterInfo {
        model: "openai:test-model".to_string(),
        ..FooterInfo::default()
    };
    let mut harness = Harness::new(80, 24, config, footer);
    file(&mut harness, NoticeSource::Knock, "Jo", "knocks");
    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    let frame = harness.draw();
    assert!(
        frame.contains("also viewable with /mesh access requests"),
        "{frame}"
    );
}

#[test]
fn a_notice_no_command_shows_again_ends_with_its_text() {
    let mut harness = Harness::standalone(80, 24);
    file(
        &mut harness,
        NoticeSource::Job,
        "job_1",
        "cargo test finished",
    );
    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    let frame = harness.draw();
    assert!(frame.contains("cargo test finished"), "{frame}");
    assert!(!frame.contains("viewable with"), "{frame}");
    assert!(!frame.contains("answer with"), "{frame}");
    let text = row_with(&harness, "│ cargo test finished");
    assert!(
        !row_text(&harness, text + 1).contains(&"─".repeat(20)),
        "{frame}"
    );
}

/// The longest text a peer can send, with the line the mesh frames it in,
/// fits the store whole and opens in full down to the command line.
#[test]
fn a_peer_message_at_the_content_maximum_opens_whole() {
    let mut harness = Harness::standalone(80, 24);
    let slot = Arc::new(MeshSlot::default());
    let (tx, mut rx) = unbounded_channel();
    let _log = MeshNoticeLog::install(&slot, tx);
    let content = format!("{}last-word!", "word ".repeat(798));
    assert_eq!(content.len(), PEER_CONTENT_MAX_CHARS);
    slot.notify(Notification::new(
        Source::Message,
        format!("Sam / build-bot says: {content}"),
    ));
    while let Ok(msg) = rx.try_recv() {
        harness.app.handle_msg(msg);
    }
    let body = harness.app.notices.store().newest_first()[0]
        .body()
        .to_string();
    assert_eq!(body, format!("Sam / build-bot says: {content}"));
    assert!(!body.contains(ELLIPSIS));
    assert!(body.len() < BODY_MAX_BYTES, "{}", body.len());

    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    let frame = scroll_to_the_bottom(&mut harness);
    let (_, end, total) = rows_in_view(&frame);
    assert_eq!(end, total, "{frame}");
    assert!(frame.contains("last-word!"), "{frame}");
    assert!(
        frame.contains("also viewable with .mesh messaging inbox"),
        "{frame}"
    );
}

fn file_from_the_slot(harness: &mut Harness, send: impl FnOnce(&MeshSlot)) {
    let slot = Arc::new(MeshSlot::default());
    let (tx, mut rx) = unbounded_channel();
    let _log = MeshNoticeLog::install(&slot, tx);
    send(&slot);
    while let Ok(msg) = rx.try_recv() {
        harness.app.handle_msg(msg);
    }
}

/// Words past the one-line budget, ending on a word no cut line keeps.
fn long_words(letter: char) -> String {
    let words: Vec<String> = (0..40).map(|i| format!("{letter}{i:03}")).collect();
    format!("{} {letter}-last-word", words.join(" "))
}

/// A peer message past the one-line budget lists cut, with the pointer to
/// the inbox, and opens whole, with no pointer since nothing is missing.
#[test]
fn an_opened_long_message_shows_every_word_and_no_pointer() {
    let mut harness = Harness::standalone(80, 24);
    let content = long_words('m');
    file_from_the_slot(&mut harness, |slot| {
        slot.deliver_peer(peer_message(PeerKind::Message, &content));
    });
    let notice = harness.app.notices.store().newest_first()[0].clone();
    assert!(
        notice
            .summary()
            .ends_with("... (full text: .mesh messaging inbox)"),
        "{}",
        notice.summary()
    );
    assert!(!notice.summary().contains("m-last-word"));
    assert!(notice.body().ends_with(&content), "{}", notice.body());
    assert!(!notice.body().contains("(full text:"), "{}", notice.body());

    let frame = harness.draw();
    let last_text_row = 1 + u16::try_from(TOAST_TEXT_LINES).unwrap();
    assert_eq!(
        harness.terminal.backend().buffer()[(TOAST_X, last_text_row + 1)].symbol(),
        "└", // debris-exempt: the toast border's corner glyph
        "{frame}"
    );
    assert!(!frame.contains("m-last-word"), "{frame}");

    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    let frame = scroll_to_the_bottom(&mut harness);
    assert!(frame.contains("m-last-word"), "{frame}");
    assert!(!frame.contains("(full text:"), "{frame}");
}

/// An escalated question opens whole and keeps the command that answers it,
/// with no pointer to the pending list.
#[test]
fn an_opened_long_escalation_shows_the_whole_question_and_its_answer_command() {
    let mut harness = Harness::standalone(80, 24);
    let question = long_words('q');
    escalate_through_the_slot(&mut harness, "Bea", &question);
    let notice = harness
        .app
        .notices
        .store()
        .newest_first()
        .into_iter()
        .find(|notice| notice.source() == NoticeSource::Escalation)
        .expect("the escalation was filed")
        .clone();
    assert!(
        notice
            .summary()
            .contains("... (full text: .mesh envoy questions); answer with"),
        "{}",
        notice.summary()
    );
    assert!(
        notice.body().ends_with(&format!(
            "{question}; answer with `.mesh envoy answer q-1 \"<text>\"`"
        )),
        "{}",
        notice.body()
    );
    assert!(!notice.body().contains("(full text:"), "{}", notice.body());
}

/// The envoy's exchange names both sides, so at the peer content maximum on
/// each side it is the longest body the mesh files; it still fits the store.
#[test]
fn an_envoy_exchange_at_the_content_maximum_on_both_sides_opens_whole() {
    let mut harness = Harness::standalone(80, 24);
    let asked = format!("{}ask-end!", "ask ".repeat(998));
    let replied = format!("{}rep-end!", "rep ".repeat(998));
    assert_eq!(asked.len(), PEER_CONTENT_MAX_CHARS);
    assert_eq!(replied.len(), PEER_CONTENT_MAX_CHARS);
    file_from_the_slot(&mut harness, |slot| {
        slot.record_envoy_exchange(
            &peer_message(PeerKind::Ask, &asked),
            &replied,
            Filing::Model,
        );
    });
    let notice = harness.app.notices.store().newest_first()[0].clone();
    assert!(
        notice.summary().contains("(full text:"),
        "{}",
        notice.summary()
    );
    let body = notice.body();
    assert!(!body.contains(ELLIPSIS));
    assert!(body.len() < BODY_MAX_BYTES, "{}", body.len());
    assert!(
        body.ends_with(&format!("{asked}; envoy replied: {replied}")),
        "{body}"
    );
}

/// The content maximum counts chars, so four-byte text at that maximum is
/// the most bytes a peer can send; it still opens whole.
#[test]
fn a_four_byte_peer_message_at_the_content_maximum_opens_whole() {
    let mut harness = Harness::standalone(80, 24);
    let content = "\u{10000}".repeat(PEER_CONTENT_MAX_CHARS);
    file_from_the_slot(&mut harness, |slot| {
        slot.deliver_peer(peer_message(PeerKind::Message, &content));
    });
    let body = harness.app.notices.store().newest_first()[0]
        .body()
        .to_string();
    assert!(!body.contains(ELLIPSIS));
    assert!(body.len() <= BODY_MAX_BYTES, "{}", body.len());
    assert!(body.ends_with(&content), "{}", body.len());
}

#[test]
fn a_four_byte_envoy_exchange_at_the_content_maximum_on_both_sides_opens_whole() {
    let mut harness = Harness::standalone(80, 24);
    let asked = "\u{10000}".repeat(PEER_CONTENT_MAX_CHARS);
    let replied = "\u{10001}".repeat(PEER_CONTENT_MAX_CHARS);
    file_from_the_slot(&mut harness, |slot| {
        slot.record_envoy_exchange(
            &peer_message(PeerKind::Ask, &asked),
            &replied,
            Filing::Model,
        );
    });
    let body = harness.app.notices.store().newest_first()[0]
        .body()
        .to_string();
    assert!(!body.contains(ELLIPSIS));
    assert!(body.len() <= BODY_MAX_BYTES, "{}", body.len());
    assert!(
        body.ends_with(&format!("{asked}; envoy replied: {replied}")),
        "{}",
        body.len()
    );
}

/// Esc closes one layer at a time: the opened notice, then the list.
#[test]
fn esc_steps_back_from_the_notice_to_the_list_to_the_composer() {
    for width in [80, 110] {
        let mut harness = Harness::standalone(width, 24);
        file_three(&mut harness);
        harness.draw();
        open_the_list(&mut harness);
        open_the_selected(&mut harness);
        harness.draw();
        if width == 110 {
            harness.press(KeyCode::Tab);
            assert_eq!(
                harness.app.layer(),
                Layer::Overlay(OverlayKind::Notice(NoticeFocus::List))
            );
        }
        harness.press(KeyCode::Esc);
        assert_eq!(harness.app.layer(), Layer::Overlay(OverlayKind::Notices));
        let frame = harness.draw();
        assert!(!frame.contains("Esc back"), "{frame}");
        assert!(frame.contains("D dismiss all"), "{frame}");
        harness.press(KeyCode::Esc);
        assert_eq!(harness.app.layer(), Layer::Composer);
        let frame = harness.draw();
        assert!(!frame.contains("Notifications"), "{frame}");
    }
}

/// Beside the list, the list takes the focus with Tab and the panel shows
/// whichever notice it selects; Enter gives the focus back to the panel.
#[test]
fn moving_the_list_beside_an_opened_notice_changes_the_notice() {
    let mut harness = Harness::standalone(110, 24);
    file_three(&mut harness);
    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    let frame = harness.draw();
    assert!(frame.contains("been red since"), "{frame}");

    harness.press(KeyCode::Tab);
    harness.press(KeyCode::Char('j'));
    let frame = harness.draw();
    assert_eq!(
        harness.app.layer(),
        Layer::Overlay(OverlayKind::Notice(NoticeFocus::List))
    );
    assert!(frame.contains("↩ Lee / laptop"), "{frame}");
    assert!(!frame.contains("been red since"), "{frame}");

    harness.press(KeyCode::Enter);
    assert_eq!(
        harness.app.layer(),
        Layer::Overlay(OverlayKind::Notice(NoticeFocus::Body))
    );
}

/// Over the list on a narrow frame the list cannot take the focus.
#[test]
fn tab_leaves_the_focus_on_a_notice_drawn_over_the_list() {
    let mut harness = Harness::standalone(80, 24);
    file_three(&mut harness);
    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    harness.draw();
    harness.press(KeyCode::Tab);
    assert_eq!(
        harness.app.layer(),
        Layer::Overlay(OverlayKind::Notice(NoticeFocus::Body))
    );
}

#[test]
fn d_dismisses_the_selected_or_opened_notice_and_shift_d_all_of_them() {
    let mut harness = Harness::standalone(80, 24);
    file_three(&mut harness);
    open_the_list(&mut harness);

    harness.press(KeyCode::Char('d'));
    let frame = harness.draw();
    assert_eq!(harness.app.notices.store().newest_first().len(), 2);
    assert!(!frame.contains("Sam / build-bot"), "{frame}");
    assert!(row_text(&harness, 2).contains("▸"), "{frame}");
    assert!(row_text(&harness, 2).contains("Lee / laptop"), "{frame}");

    open_the_selected(&mut harness);
    harness.press(KeyCode::Char('d'));
    assert_eq!(harness.app.layer(), Layer::Overlay(OverlayKind::Notices));
    let remaining = harness.app.notices.store().newest_first();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].who(), "Mail sync");

    harness.press_event(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::SHIFT));
    let frame = harness.draw();
    assert!(harness.app.notices.store().is_empty());
    assert!(frame.contains("No notifications"), "{frame}");
}

/// The changes made while a turn holds the context reach it once it is
/// back, after the notices they name.
#[test]
fn a_notice_read_or_dismissed_while_the_context_is_away_stays_so_once_it_is_back() {
    let mut ctx = chat_ctx();
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    file(&mut harness, NoticeSource::Knock, "Jo", "knocks");
    file(&mut harness, NoticeSource::Reply, "Lee", "answered");
    harness.app.notices.sync_with(&mut ctx);
    assert_eq!(ctx.notices.unread(), 2);

    open_the_list(&mut harness);
    harness.press(KeyCode::Char('d'));
    harness.press(KeyCode::Esc);
    assert_eq!(ctx.notices.unread(), 2);

    let shown = harness.app.notices.store().clone();
    harness.app.notices.sync_with(&mut ctx);

    let kept = ctx.notices.newest_first();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].who(), "Jo");
    assert!(kept[0].read());
    assert_eq!(shown, ctx.notices);
}

/// An escalation through the slot carries the command that answers it, and
/// `c` puts exactly that in the composer, closing both layers and running
/// nothing.
#[test]
fn c_puts_an_escalation_s_answer_command_in_the_composer() {
    let mut harness = Harness::standalone(80, 24);
    escalate_through_the_slot(&mut harness, "Priya / reviewer", "share docs/plan.md?");
    let filed = harness.app.notices.store().newest_first();
    assert_eq!(filed[0].next_step(), Some(".mesh envoy answer q-1 \"\""));

    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    assert!(harness.press(KeyCode::Char('c')).is_none());

    assert_eq!(harness.app.layer(), Layer::Composer);
    assert_eq!(harness.app.composer_text(), ".mesh envoy answer q-1 \"\"");
    let frame = harness.draw();
    assert_welcome_snapshot("notice_command_to_composer_80x24", &frame);
    assert!(!frame.contains("Notifications"), "{frame}");
}

#[test]
fn c_on_a_notice_with_no_command_does_nothing() {
    let mut harness = Harness::standalone(80, 24);
    file(&mut harness, NoticeSource::Reply, "Lee", "answered");
    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    assert!(harness.press(KeyCode::Char('c')).is_none());
    assert_eq!(
        harness.app.layer(),
        Layer::Overlay(OverlayKind::Notice(NoticeFocus::Body))
    );
    assert_eq!(harness.app.composer_text(), "");
}

/// The cursor lands between the empty quotes, so what is typed next is
/// the answer the `.mesh` parser reads.
#[test]
fn c_leaves_the_cursor_between_the_quotes_for_the_answer() {
    let mut harness = Harness::standalone(80, 24);
    escalate_through_the_slot(&mut harness, "Priya / reviewer", "share docs/plan.md?");
    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    harness.press(KeyCode::Char('c'));
    assert_eq!(harness.app.composer_text(), ".mesh envoy answer q-1 \"\"");

    harness.type_text("yes");
    assert_eq!(
        harness.app.composer_text(),
        ".mesh envoy answer q-1 \"yes\""
    );
}

/// A pending question hides the composer, so `c` writes nothing there, as
/// a paste would not. A question arriving closes every view, so the views
/// are put back over it by hand.
#[test]
fn c_under_a_pending_question_leaves_the_hidden_composer_alone() {
    let mut harness = Harness::standalone(80, 24);
    escalate_through_the_slot(&mut harness, "Priya", "share it?");
    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    let overlay = harness.app.overlay.take();
    let overlay_stack = std::mem::take(&mut harness.app.overlay_stack);
    let asker = ask_on_a_thread(&mut harness, confirm_request(None));
    harness.app.overlay = overlay;
    harness.app.overlay_stack = overlay_stack;

    assert!(harness.press(KeyCode::Char('c')).is_none());
    assert_eq!(harness.app.composer_text(), "");
    assert_eq!(
        harness.app.layer(),
        Layer::Overlay(OverlayKind::Notice(NoticeFocus::Body))
    );

    harness.press(KeyCode::Esc);
    harness.press(KeyCode::Esc);
    assert!(matches!(
        harness.app.layer(),
        Layer::Modal(ModalKind::Confirm { .. })
    ));
    harness.press(KeyCode::Esc);
    assert_eq!(asker.join().unwrap().unwrap(), PromptAnswer::Cancelled);
    assert_eq!(harness.app.composer_text(), "");
}

#[test]
fn shift_d_on_an_empty_list_queues_no_change() {
    let mut harness = Harness::standalone(80, 24);
    open_the_list(&mut harness);
    harness.press_event(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::SHIFT));
    assert!(harness.app.notices.pending().is_empty());
}

/// The pager opened over a notice takes the list under it along, so
/// closing the pager leaves no list behind.
#[test]
fn the_pager_opened_over_a_notice_closes_back_to_the_composer() {
    let mut harness = Harness::standalone(80, 24);
    file_three(&mut harness);
    open_the_list(&mut harness);
    open_the_selected(&mut harness);

    harness.app.open_pager(Pager::root());
    assert!(harness.app.pager().is_some());
    harness.app.close_pager();
    assert_eq!(harness.app.layer(), Layer::Composer);
}

#[test]
fn a_failed_job_toasts_as_failed_in_its_own_colour() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.handle_msg(UiMsg::JobFinished {
        job_id: "job_4f2a".to_string(),
        tool: "execute_command".to_string(),
        ok: false,
        error: Some("exit 101".to_string()),
        root: true,
    });
    let frame = harness.draw();
    assert_welcome_snapshot("notice_job_failed_80x24", &frame);
    assert!(row_text(&harness, 0).contains("✗ Job failed"), "{frame}");

    harness.app.set_no_color(false);
    harness.render();
    let glyph = cell_at(&harness, 0, "✗ Job failed");
    assert_eq!(glyph.fg, harness.app.theme.thread_failed.fg.unwrap());
    assert_eq!(glyph.fg, harness.app.theme.notice_failed.fg.unwrap());
}

/// Opening the list reads what is in it, which takes its toasts down, so
/// the toast here is for a notice filed while the list is up: it waits
/// unseen with its clock still under the list and an opened notice, and
/// starts from the beginning once they close.
#[test]
fn the_toast_clock_stands_still_under_the_list_and_an_opened_notice() {
    let mut harness = Harness::standalone(80, 24);
    file(&mut harness, NoticeSource::Job, "job_1", "done");
    open_the_list(&mut harness);
    file(&mut harness, NoticeSource::Reply, "Lee", "answered");
    assert_toast_paused_for_a_minute(&mut harness);
    harness.press(KeyCode::Char('j'));
    open_the_selected(&mut harness);
    assert_toast_paused_for_a_minute(&mut harness);
    harness.press(KeyCode::Esc);
    harness.press(KeyCode::Esc);
    assert_eq!(harness.app.layer(), Layer::Composer);
    harness.render();
    harness.app.frame_drawn();
    assert!(toast_shown(&harness), "{}", harness.draw());
    assert_eq!(
        harness.app.frames.due_at(),
        Some(harness.clock.now() + TOAST_SHOW - TOAST_FADE)
    );
}

/// The job number on the row the selection mark is on.
fn selected_job(harness: &mut Harness) -> usize {
    let frame = harness.draw();
    let height = harness.terminal.backend().buffer().area.height;
    (0..height)
        .map(|y| row_text(harness, y))
        .find(|row| row.contains('▸'))
        .and_then(|row| {
            let (_, after) = row.split_once(": job ")?;
            after.split(' ').next()?.parse().ok()
        })
        .unwrap_or_else(|| panic!("no selected job row:\n{frame}"))
}

#[test]
fn the_list_keys_move_page_and_clamp_the_selection_and_keep_it_in_view() {
    let mut harness = Harness::standalone(80, 24);
    for n in 0..30 {
        file(
            &mut harness,
            NoticeSource::Job,
            "job_1",
            &format!("job {n} done"),
        );
    }
    open_the_list(&mut harness);
    assert_eq!(selected_job(&mut harness), 29);
    harness.press(KeyCode::Char('k'));
    assert_eq!(selected_job(&mut harness), 29);
    harness.press(KeyCode::Char('j'));
    harness.press(KeyCode::Down);
    assert_eq!(selected_job(&mut harness), 27);
    harness.press(KeyCode::Up);
    assert_eq!(selected_job(&mut harness), 28);

    harness.press(KeyCode::PageDown);
    let paged = selected_job(&mut harness);
    assert!(paged < 27, "a page moved only to job {paged}");
    for _ in 0..10 {
        harness.press(KeyCode::PageDown);
    }
    assert_eq!(selected_job(&mut harness), 0);
    harness.press(KeyCode::Char('j'));
    assert_eq!(selected_job(&mut harness), 0);
    let frame = harness.draw();
    assert!(!frame.contains("job 29 done"), "{frame}");

    harness.press(KeyCode::PageUp);
    assert!(selected_job(&mut harness) > 0);

    harness.press(KeyCode::Char('q'));
    assert_eq!(harness.app.layer(), Layer::Composer);
}

#[test]
fn list_rows_colour_the_needs_you_mark_bold_the_unread_label_and_fade_read_rows() {
    let mut harness = Harness::standalone(80, 24);
    file_read_and_unread(&mut harness);
    open_the_list(&mut harness);
    harness.app.set_no_color(false);
    let frame = harness.draw();
    let theme = &harness.app.theme;

    let selection = cell_at(&harness, 2, "▸");
    assert_eq!(selection.fg, theme.notice_frame.fg.unwrap(), "{frame}");
    assert!(selection.modifier.contains(Modifier::BOLD), "{frame}");
    let mark = cell_at(&harness, 2, "●");
    assert_eq!(mark.fg, theme.notice_needs_you.fg.unwrap(), "{frame}");
    let unread_label = cell_at(&harness, 2, "Contact request");
    assert_eq!(
        unread_label.fg,
        source_style(NoticeSource::Knock, theme).fg.unwrap(),
        "{frame}"
    );
    assert!(unread_label.modifier.contains(Modifier::BOLD), "{frame}");

    let faded = theme.faded.fg.unwrap();
    assert_eq!(cell_at(&harness, 4, "Message").fg, faded, "{frame}");
    assert_eq!(cell_at(&harness, 4, "Sam / build-bot").fg, faded, "{frame}");
}

#[test]
fn an_opened_notice_has_an_accent_border_over_or_beside_the_list() {
    for (width, corner) in [(80, (6, 3)), (110, (45, 1))] {
        let mut harness = Harness::standalone(width, 24);
        file_three(&mut harness);
        open_the_list(&mut harness);
        open_the_selected(&mut harness);
        harness.app.set_no_color(false);
        let frame = harness.draw();
        let cell = harness.terminal.backend().buffer()[corner].clone();
        assert_eq!(cell.symbol(), "┌", "{frame}");
        assert_eq!(
            cell.fg,
            harness.app.theme.notice_frame.fg.unwrap(),
            "{frame}"
        );
    }
}

/// The first row of the rows in view, from the ` a-b/34 ` in the border.
fn range_start(frame: &str) -> usize {
    frame
        .split_whitespace()
        .find_map(|token| {
            let token = token.trim_matches(|c: char| !c.is_ascii_digit());
            let (range, total) = token.split_once('/')?;
            (total == "34").then_some(())?;
            range.split_once('-')?.0.parse().ok()
        })
        .unwrap_or_else(|| panic!("no range shown:\n{frame}"))
}

#[test]
fn k_up_and_page_up_scroll_an_opened_notice_back() {
    let mut harness = Harness::standalone(80, 24);
    file_a_long_message(&mut harness);
    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    harness.draw();
    harness.press(KeyCode::PageDown);
    harness.press(KeyCode::PageDown);
    let start = range_start(&harness.draw());
    assert!(start > 3, "{start}");

    harness.press(KeyCode::Char('k'));
    assert_eq!(range_start(&harness.draw()), start - 1);
    harness.press(KeyCode::Up);
    assert_eq!(range_start(&harness.draw()), start - 2);
    harness.press(KeyCode::PageUp);
    let paged = range_start(&harness.draw());
    assert!(paged < start - 2, "{paged}");
    harness.press(KeyCode::PageUp);
    harness.press(KeyCode::PageUp);
    assert_eq!(range_start(&harness.draw()), 1);
}

/// A line far wider than the box wraps onto rows of its own, every word
/// whole, and a text that fits shows no range. A connection notice has no
/// command line under its text to take rows.
#[test]
fn a_long_line_wraps_whole_and_a_text_that_fits_shows_no_range() {
    let words = [
        "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel",
    ];
    let mut harness = Harness::standalone(40, 20);
    harness.app.handle_msg(UiMsg::MeshNotice {
        source: NoticeSource::Relay,
        who: "Sam".to_string(),
        summary: "Long line".to_string(),
        body: words.join(" "),
        next_step: None,
    });
    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    let frame = harness.draw();
    for word in words {
        assert!(frame.contains(word), "{word} is not shown whole:\n{frame}");
    }
    assert!(!frame.contains(ELLIPSIS), "{frame}");
    let top = row_text(&harness, 3);
    assert!(top.contains("┌Connection"), "{frame}");
    assert!(!top.contains('/'), "{frame}");
}

/// Past the label there is no room for the range on a narrow box, so it is
/// left out rather than drawn over the label.
#[test]
fn the_range_is_left_out_where_it_would_cover_the_label() {
    let mut harness = Harness::standalone(24, 20);
    let lines: Vec<String> = (1..=30).map(|n| format!("line {n}")).collect();
    harness.app.handle_msg(UiMsg::MeshNotice {
        source: NoticeSource::Escalation,
        who: "Priya".to_string(),
        summary: "Asks".to_string(),
        body: lines.join("\n\n"),
        next_step: None,
    });
    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    let frame = harness.draw();
    let top = row_text(&harness, 1);
    assert!(top.contains("Envoy needs you"), "{frame}");
    assert!(!top.contains('/'), "{frame}");
    assert!(!frame.contains("line 30"), "{frame}");
}

#[test]
fn the_c_hint_shows_only_on_a_notice_with_a_command() {
    let mut harness = Harness::standalone(80, 24);
    file(&mut harness, NoticeSource::Knock, "Jo", "knocks");
    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    let frame = harness.draw();
    assert!(frame.contains("j/k scroll  d dismiss  Esc back"), "{frame}");
    assert!(!frame.contains("c command"), "{frame}");

    let mut harness = Harness::standalone(80, 24);
    escalate_through_the_slot(&mut harness, "Priya", "share it?");
    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    let frame = harness.draw();
    assert!(frame.contains("c command to composer"), "{frame}");
}

/// Beside an opened notice the pane with the focus says what its keys do,
/// and the other says how to reach it; Esc goes back from either.
#[test]
fn beside_an_opened_notice_the_hints_follow_the_focus() {
    let mut harness = Harness::standalone(110, 24);
    file_three(&mut harness);
    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    let frame = harness.draw();
    assert!(frame.contains("Tab/h focus list  Esc back"), "{frame}");
    assert!(frame.contains("j/k scroll  d dismiss  Esc back"), "{frame}");

    harness.press(KeyCode::Tab);
    let frame = harness.draw();
    assert!(
        frame.contains("j/k move  Enter open  d/D  Esc back"),
        "{frame}"
    );
    assert!(frame.contains("Enter/l focus text  Esc back"), "{frame}");
}

/// Beside the list the panel is narrower than the longest command hint
/// asks, so however wide the frame the short one shows.
#[test]
fn beside_the_list_the_command_hint_is_the_short_one() {
    for width in [110, 180] {
        let mut harness = Harness::standalone(width, 24);
        escalate_through_the_slot(&mut harness, "Priya", "share it?");
        open_the_list(&mut harness);
        open_the_selected(&mut harness);
        let frame = harness.draw();
        assert!(
            frame.contains("j/k scroll  c command  d dismiss  Esc back"),
            "{frame}"
        );
        assert!(!frame.contains("c command to composer"), "{frame}");
    }
}

/// With the focus on the list beside an opened notice, `d` dismisses the
/// selected notice, `D` all of them, and `c` takes the opened one's
/// command.
#[test]
fn beside_an_opened_notice_the_focused_list_acts_on_d_shift_d_and_c() {
    let mut harness = Harness::standalone(110, 24);
    file_three(&mut harness);
    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    harness.draw();
    harness.press(KeyCode::Tab);
    harness.press(KeyCode::Char('j'));
    harness.press(KeyCode::Char('d'));
    assert_eq!(harness.app.layer(), Layer::Overlay(OverlayKind::Notices));
    let left: Vec<&str> = harness
        .app
        .notices
        .store()
        .newest_first()
        .into_iter()
        .map(|notice| notice.who())
        .collect();
    assert_eq!(left, ["Sam / build-bot", "Mail sync"]);

    open_the_selected(&mut harness);
    harness.draw();
    harness.press(KeyCode::Tab);
    harness.press_event(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::SHIFT));
    assert_eq!(harness.app.layer(), Layer::Overlay(OverlayKind::Notices));
    assert!(harness.app.notices.store().is_empty());

    let mut harness = Harness::standalone(110, 24);
    escalate_through_the_slot(&mut harness, "Priya", "share it?");
    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    harness.draw();
    harness.press(KeyCode::Tab);
    assert!(harness.press(KeyCode::Char('c')).is_none());
    assert_eq!(harness.app.layer(), Layer::Composer);
    assert_eq!(harness.app.composer_text(), ".mesh envoy answer q-1 \"\"");
}

/// The row the list's selection mark is on.
fn selected_row(harness: &Harness) -> u16 {
    let height = harness.terminal.backend().buffer().area.height;
    (0..height)
        .find(|&y| row_text(harness, y).contains('▸'))
        .expect("a row is selected")
}

/// Beside an opened notice the wheel moves the list while it has the
/// focus, and scrolls the notice while the notice has it.
#[test]
fn the_wheel_goes_to_the_pane_with_the_focus() {
    let mut harness = Harness::standalone(110, 24);
    file_a_long_message(&mut harness);
    file_a_long_message(&mut harness);
    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    let frame = harness.draw();
    let first_row = selected_row(&harness);
    assert_eq!(range_start(&frame), 1, "{frame}");

    harness.press(KeyCode::Tab);
    harness
        .app
        .handle_input(mouse_at(MouseEventKind::ScrollDown, 10, 5));
    let frame = harness.draw();
    assert_eq!(selected_row(&harness), first_row + 1, "{frame}");
    assert_eq!(range_start(&frame), 1, "{frame}");

    harness.press(KeyCode::Enter);
    harness
        .app
        .handle_input(mouse_at(MouseEventKind::ScrollDown, 60, 5));
    let frame = harness.draw();
    assert_eq!(selected_row(&harness), first_row + 1, "{frame}");
    assert!(range_start(&frame) > 1, "{frame}");
}

/// With the list focused beside a notice, a resize that puts the notice
/// over the list gives the focus back to the notice.
#[test]
fn a_resize_after_tab_gives_the_focus_back_to_the_notice_over_the_list() {
    let mut harness = Harness::standalone(110, 24);
    file_three(&mut harness);
    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    harness.draw();
    harness.press(KeyCode::Tab);
    assert_eq!(
        harness.app.layer(),
        Layer::Overlay(OverlayKind::Notice(NoticeFocus::List))
    );

    harness.resize(80, 24);
    let frame = harness.draw();
    assert_eq!(
        harness.app.layer(),
        Layer::Overlay(OverlayKind::Notice(NoticeFocus::Body)),
        "{frame}"
    );
    assert!(frame.contains("blocks the release"), "{frame}");
    harness.press(KeyCode::Char('j'));
    harness.press(KeyCode::Esc);
    assert_eq!(harness.app.layer(), Layer::Overlay(OverlayKind::Notices));
    harness.press(KeyCode::Esc);
    assert_eq!(harness.app.layer(), Layer::Composer);
}

#[test]
fn shift_d_in_an_opened_notice_closes_it_and_empties_the_list() {
    let mut harness = Harness::standalone(80, 24);
    file_three(&mut harness);
    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    harness.press_event(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::SHIFT));
    let frame = harness.draw();
    assert_eq!(harness.app.layer(), Layer::Overlay(OverlayKind::Notices));
    assert!(harness.app.notices.store().is_empty());
    assert!(frame.contains("No notifications"), "{frame}");
}

/// A notice that needs the user counts in the list's title until it is
/// dismissed, read or not, while the footer's mark is lit only by unread
/// ones.
#[test]
fn the_title_counts_need_you_read_or_not_and_the_footer_mark_only_unread() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.set_no_color(false);
    file(&mut harness, NoticeSource::Knock, "Jo", "knocks");
    open_the_list(&mut harness);
    harness.press(KeyCode::Esc);
    file(&mut harness, NoticeSource::Job, "job_1", "done");
    harness.render();
    assert_eq!(
        footer_mark(&harness).fg,
        harness.app.theme.faded.fg.unwrap()
    );

    open_the_list(&mut harness);
    let frame = harness.draw();
    assert!(frame.contains(" 1 unread . 1 need you "), "{frame}");
    harness.press(KeyCode::Esc);
    open_the_list(&mut harness);
    let frame = harness.draw();
    assert!(frame.contains(" 0 unread . 1 need you "), "{frame}");
}

fn id_from(harness: &Harness, who: &str) -> String {
    harness
        .app
        .notices
        .store()
        .newest_first()
        .into_iter()
        .find(|notice| notice.who() == who)
        .unwrap()
        .id()
        .to_string()
}

fn file_jobs(harness: &mut Harness, who: &str, count: usize) {
    for n in 0..count {
        file(harness, NoticeSource::Job, who, &format!("job {n} done"));
    }
}

/// Dismissals and reads of every notice made while the context is away
/// reach it past a flood of filings, and both stores end equal. The flood
/// is short of the store's cap, so a dismissed notice would still be in the
/// context's store had the dismissal not reached it. The override rules
/// are tested on `PendingNoticeChanges` in `config::notices`.
/// `PendingNoticeChanges` says why equality is claimed only below the cap.
#[test]
fn a_flood_of_filings_after_dismiss_all_or_read_all_keeps_them_in_force() {
    let flood = NOTICES_MAX / 4;
    let mut ctx = chat_ctx();
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    file(&mut harness, NoticeSource::Knock, "Jo", "knocks");
    file(&mut harness, NoticeSource::Reply, "Lee", "answered");
    let (jo, lee) = (id_from(&harness, "Jo"), id_from(&harness, "Lee"));

    open_the_list(&mut harness);
    harness.press_event(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::SHIFT));
    harness.press(KeyCode::Esc);
    file_jobs(&mut harness, "job_1", flood);

    let shown = harness.app.notices.store().clone();
    harness.app.notices.sync_with(&mut ctx);
    assert!(ctx.notices.get(&jo).is_none());
    assert!(ctx.notices.get(&lee).is_none());
    assert_eq!(ctx.notices.newest_first().len(), flood);
    assert_eq!(shown, ctx.notices);

    file(&mut harness, NoticeSource::Knock, "Jo", "knocks again");
    let again = id_from(&harness, "Jo");
    open_the_list(&mut harness);
    harness.press(KeyCode::Esc);
    file_jobs(&mut harness, "job_2", flood);
    let shown = harness.app.notices.store().clone();
    harness.app.notices.sync_with(&mut ctx);
    assert!(ctx.notices.get(&again).unwrap().read());
    assert_eq!(ctx.notices.unread_needing_you(), 0);
    assert_eq!(shown, ctx.notices);
}

/// Single dismissals and reads made while the context is away reach it
/// past floods of filings, and both stores end equal. The override rules
/// are tested on `PendingNoticeChanges` in `config::notices`.
/// `PendingNoticeChanges` says why equality is claimed only below the cap.
#[test]
fn a_flood_between_single_dismissals_and_reads_keeps_them_in_force() {
    let flood = NOTICES_MAX / 4;
    let mut ctx = chat_ctx();
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    file(&mut harness, NoticeSource::Knock, "Jo", "knocks");
    harness.app.notices.sync_with(&mut ctx);
    file(&mut harness, NoticeSource::Reply, "Lee", "answered");
    file(&mut harness, NoticeSource::Message, "Sam", "hello");
    let (jo, lee, sam) = (
        id_from(&harness, "Jo"),
        id_from(&harness, "Lee"),
        id_from(&harness, "Sam"),
    );

    let notices = &mut harness.app.notices;
    notices.change(NoticeChange::read(jo.clone()));
    notices.change(NoticeChange::read(lee.clone()));
    file_jobs(&mut harness, "job_1", flood);
    let notices = &mut harness.app.notices;
    notices.change(NoticeChange::dismissed(lee.clone()));
    notices.change(NoticeChange::read(sam.clone()));
    file_jobs(&mut harness, "job_2", flood);
    harness
        .app
        .notices
        .change(NoticeChange::dismissed(jo.clone()));

    let shown = harness.app.notices.store().clone();
    harness.app.notices.sync_with(&mut ctx);
    assert!(ctx.notices.get(&jo).is_none());
    assert!(ctx.notices.get(&lee).is_none());
    assert!(ctx.notices.get(&sam).unwrap().read());
    assert_eq!(ctx.notices.newest_first().len(), 2 * flood + 1);
    assert_eq!(shown, ctx.notices);
}

/// An unsent draft is not lost to the command: between turns it goes to
/// the history, and during one it is held for the turn with its images.
/// Either way the composer keeps no pasted image for the command.
#[test]
fn c_keeps_an_unsent_draft_in_the_history_or_held_for_the_turn() {
    let command = ".mesh envoy answer q-1 \"\"";
    let draft = "half typed draft [Image #1]";
    let image = "shot.png".to_string();
    let mut harness = Harness::standalone(80, 24);
    escalate_through_the_slot(&mut harness, "Priya", "share it?");
    harness.type_text(draft);
    harness.app.pasted_images = vec![image.clone()];
    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    assert!(harness.press(KeyCode::Char('c')).is_none());
    assert_eq!(harness.app.composer_text(), command);
    assert!(harness.app.pasted_images.is_empty());
    assert_eq!(harness.app.history.prev(""), Some(draft));

    let mut harness = Harness::standalone(80, 24);
    escalate_through_the_slot(&mut harness, "Priya", "share it?");
    harness.app.begin_turn("explain", false);
    harness.type_text(draft);
    harness.app.pasted_images = vec![image.clone()];
    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    assert_eq!(
        harness.press(KeyCode::Char('c')),
        Some(Command::Unqueue {
            held: None,
            draft: Some(QueuedLine::prompt(draft, vec![image.clone()])),
        })
    );
    assert_eq!(harness.app.composer_text(), command);
    assert!(harness.app.pasted_images.is_empty());
    assert_eq!(
        harness.app.queued,
        vec![QueuedLine::prompt(draft, vec![image])]
    );
}

/// A draft whose images the model refuses stays in the composer, on or off
/// a turn, and the refusal shows over the transcript the closed views
/// uncover.
#[test]
fn c_keeps_a_draft_the_model_refuses_and_the_refusal_shows() {
    let refusal = "this model does not accept images";
    for turn in [false, true] {
        let mut harness = Harness::standalone(80, 24);
        escalate_through_the_slot(&mut harness, "Priya", "share it?");
        harness.app.images_refused = Some(refusal.to_string());
        if turn {
            harness.app.begin_turn("explain", false);
        }
        harness.type_text("see [Image #1]");
        harness.app.pasted_images = vec!["shot.png".to_string()];
        open_the_list(&mut harness);
        open_the_selected(&mut harness);
        assert!(harness.press(KeyCode::Char('c')).is_none());
        assert_eq!(harness.app.layer(), Layer::Composer, "turn {turn}");
        assert_eq!(harness.app.composer_text(), "see [Image #1]");
        assert!(harness.app.queued.is_empty());
        let frame = harness.draw();
        assert!(frame.contains(refusal), "turn {turn}:\n{frame}");
    }
}

/// A `.keys` draft is kept as typed, not run: no key help opens over the
/// command, on or off a turn, and the answer still goes between the quotes.
#[test]
fn c_keeps_a_keys_draft_without_opening_the_key_help() {
    for turn in [false, true] {
        let mut harness = Harness::standalone(80, 24);
        escalate_through_the_slot(&mut harness, "Priya", "share it?");
        if turn {
            harness.app.begin_turn("explain", false);
        }
        harness.type_text(".keys");
        open_the_list(&mut harness);
        open_the_selected(&mut harness);
        assert!(harness.press(KeyCode::Char('c')).is_none());
        assert_eq!(harness.app.layer(), Layer::Composer, "turn {turn}");
        assert_eq!(
            harness.app.composer_text(),
            ".mesh envoy answer q-1 \"\"",
            "turn {turn}"
        );
        if turn {
            assert_eq!(
                harness.app.queued,
                vec![QueuedLine {
                    text: ".keys".to_string(),
                    images: Vec::new(),
                    command: true,
                }]
            );
        } else {
            assert!(harness.app.queued.is_empty());
            assert_eq!(harness.app.history.prev(""), Some(".keys"));
        }

        harness.type_text("yes");
        assert_eq!(
            harness.app.composer_text(),
            ".mesh envoy answer q-1 \"yes\"",
            "turn {turn}"
        );
    }
}

/// A notice read or dismissed in the list is not toasted after it.
#[test]
fn notices_seen_in_the_list_are_withdrawn_from_the_toasts() {
    let mut harness = Harness::standalone(80, 24);
    file_three(&mut harness);
    harness.draw();
    assert!(toast_shown(&harness));
    open_the_list(&mut harness);
    harness.press(KeyCode::Esc);
    let frame = harness.draw();
    assert!(!toast_shown(&harness), "read in the list:\n{frame}");

    open_the_list(&mut harness);
    file(&mut harness, NoticeSource::Knock, "Jo", "knocks");
    harness.press(KeyCode::Esc);
    harness.draw();
    assert!(toast_shown(&harness), "the control toast is missing");

    open_the_list(&mut harness);
    file(&mut harness, NoticeSource::Knock, "Kim", "knocks too");
    harness.press(KeyCode::Char('k'));
    harness.press(KeyCode::Char('k'));
    harness.press(KeyCode::Char('d'));
    harness.press(KeyCode::Esc);
    let frame = harness.draw();
    assert!(!toast_shown(&harness), "dismissed in the list:\n{frame}");

    harness.press_event(alt(KeyCode::Char('a')));
    file(&mut harness, NoticeSource::Job, "job_1", "done");
    harness.press_event(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::SHIFT));
    harness.press(KeyCode::Esc);
    let frame = harness.draw();
    assert!(!toast_shown(&harness), "dismissed with D:\n{frame}");
}

/// An opened notice whose notice a session switch took away gives way to
/// the list, which shows the new session's notices.
#[test]
fn an_opened_notice_the_store_no_longer_holds_falls_back_to_the_list() {
    let mut ctx = chat_ctx();
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    file_three(&mut harness);
    harness.app.notices.sync_with(&mut ctx);
    open_the_list(&mut harness);
    open_the_selected(&mut harness);

    let mut other = NoticeStore::default();
    other.apply(NoticeChange::Filed(Notice::new(
        NoticeSource::Job,
        "job_9",
        "from the other session",
        "",
        1,
    )));
    ctx.notices = other;
    harness.app.notices.sync_with(&mut ctx);
    let frame = harness.draw();
    assert_eq!(harness.app.layer(), Layer::Overlay(OverlayKind::Notices));
    assert!(frame.contains("from the other session"), "{frame}");
    assert!(!frame.contains("blocks the release"), "{frame}");
}

/// The left and right columns and the top and bottom rows of the borders
/// of the box titled `label`.
fn box_edges(harness: &Harness, label: &str) -> (u16, u16, u16, u16) {
    let buffer = harness.terminal.backend().buffer();
    let area = buffer.area;
    let spells = |x: u16, y: u16| {
        label
            .chars()
            .zip(x + 1..area.width)
            .all(|(c, x)| buffer[(x, y)].symbol() == c.to_string())
    };
    let (left, top) = (0..area.height)
        .flat_map(|y| (0..area.width).map(move |x| (x, y)))
        .find(|&(x, y)| buffer[(x, y)].symbol() == "┌" && spells(x, y))
        .unwrap_or_else(|| panic!("no box titled {label}"));
    let right = (left + 1..area.width)
        .find(|&x| buffer[(x, top)].symbol() == "┐")
        .expect("the top border ends");
    let bottom = (top + 1..area.height)
        .find(|&y| buffer[(left, y)].symbol() == "└")
        .expect("the left border ends");
    (left, right, top, bottom)
}

/// An unbreakable token and wide characters wrap inside the opened notice
/// and never push its side borders out.
#[test]
fn an_opened_notice_keeps_its_borders_around_long_tokens_and_wide_text() {
    for width in [24, 40] {
        let mut harness = Harness::standalone(width, 20);
        harness.app.handle_msg(UiMsg::MeshNotice {
            source: NoticeSource::Message,
            who: "Sam".to_string(),
            summary: "Tokens".to_string(),
            body: format!(
                "{} 日本語のテキストです日本語のテキストです",
                "x".repeat(90)
            ),
            next_step: None,
        });
        open_the_list(&mut harness);
        open_the_selected(&mut harness);
        let frame = harness.draw();
        let (left, right, top, bottom) = box_edges(&harness, "Message");
        let buffer = harness.terminal.backend().buffer();
        for y in top + 1..bottom {
            assert_eq!(buffer[(left, y)].symbol(), "│", "{width}:\n{frame}");
            assert_eq!(buffer[(right, y)].symbol(), "│", "{width}:\n{frame}");
        }
    }
}

/// The command is kept in the dot form and spelled in the prefix in use
/// when it reaches the composer.
#[test]
fn c_spells_the_command_in_the_slash_prefix() {
    let config = Arc::new(AppConfig {
        command_prefix: CommandPrefix::Slash,
        ..(*plain_config()).clone()
    });
    let footer = FooterInfo {
        model: "openai:test-model".to_string(),
        ..FooterInfo::default()
    };
    let mut harness = Harness::new(80, 24, config, footer);
    escalate_through_the_slot(&mut harness, "Priya", "share it?");
    assert_eq!(
        harness.app.notices.store().newest_first()[0].next_step(),
        Some(".mesh envoy answer q-1 \"\"")
    );
    open_the_list(&mut harness);
    open_the_selected(&mut harness);
    harness.press(KeyCode::Char('c'));
    assert_eq!(harness.app.composer_text(), "/mesh envoy answer q-1 \"\"");
}

fn run_notices(notifications: RunNotifications) -> Harness {
    let config = Arc::new(AppConfig {
        runs: RunsConfig {
            notifications,
            ..RunsConfig::default()
        },
        ..(*plain_config()).clone()
    });
    let footer = FooterInfo {
        model: "openai:test-model".to_string(),
        ..FooterInfo::default()
    };
    Harness::new(80, 24, config, footer)
}

/// Files a notice for one step of run `id`, sent as `UiMsg::RunNotice` as
/// the feed would.
fn file_run(harness: &mut Harness, hook: HookEvent, id: u64, status: RunStatus) {
    harness.app.handle_msg(UiMsg::RunNotice {
        hook,
        run: Box::new(record(id, "default", status)),
    });
}

/// Every run step that may notify, in the order the feed would send them.
fn file_every_run_step(harness: &mut Harness) {
    file_run(harness, HookEvent::RunQueued, 1, RunStatus::Queued);
    file_run(harness, HookEvent::RunCompleted, 2, RunStatus::Success);
    file_run(harness, HookEvent::RunFailed, 3, RunStatus::Failed);
    file_run(harness, HookEvent::RunInterrupted, 4, RunStatus::Killed);
}

fn filed(harness: &Harness) -> Vec<(NoticeSource, String, bool)> {
    let mut notices: Vec<(NoticeSource, String, bool)> = harness
        .app
        .notices
        .store()
        .newest_first()
        .into_iter()
        .map(|notice| (notice.source(), notice.summary().to_string(), notice.read()))
        .collect();
    notices.reverse();
    notices
}

#[test]
fn every_run_step_files_its_notice_when_all_are_asked_for() {
    let mut harness = run_notices(RunNotifications::All);
    file_every_run_step(&mut harness);
    assert_eq!(
        filed(&harness),
        [
            (NoticeSource::Run, "Run 1 queued".to_string(), true),
            (NoticeSource::Run, "Run 2 finished".to_string(), false),
            (NoticeSource::RunFailed, "Run 3 failed".to_string(), false),
            (
                NoticeSource::RunFailed,
                "Run 4 was killed".to_string(),
                false
            ),
        ]
    );
    assert_eq!(harness.app.notices.store().unread(), 3);
}

#[test]
fn failures_files_only_failed_and_killed_runs() {
    let mut harness = run_notices(RunNotifications::Failures);
    file_every_run_step(&mut harness);
    assert_eq!(
        filed(&harness),
        [
            (NoticeSource::RunFailed, "Run 3 failed".to_string(), false),
            (
                NoticeSource::RunFailed,
                "Run 4 was killed".to_string(),
                false
            ),
        ]
    );
}

#[test]
fn off_files_no_run_notice() {
    let mut harness = run_notices(RunNotifications::Off);
    file_every_run_step(&mut harness);
    let frame = harness.draw();
    assert!(harness.app.notices.store().is_empty());
    assert!(!toast_shown(&harness), "{frame}");
}

#[test]
fn the_other_run_steps_file_nothing() {
    let mut harness = run_notices(RunNotifications::All);
    file_run(&mut harness, HookEvent::RunStarted, 1, RunStatus::Running);
    file_run(&mut harness, HookEvent::RunPaused, 1, RunStatus::Paused);
    file_run(&mut harness, HookEvent::RunResumed, 1, RunStatus::Running);
    file_run(&mut harness, HookEvent::RunStashed, 2, RunStatus::Stashed);
    file_run(&mut harness, HookEvent::RunRemoved, 2, RunStatus::Stashed);
    assert!(harness.app.notices.store().is_empty());
}

#[test]
fn a_run_this_ui_queued_toasts_but_is_never_unread() {
    let mut harness = run_notices(RunNotifications::All);
    file_run(&mut harness, HookEvent::RunQueued, 7, RunStatus::Queued);
    let frame = harness.draw();
    assert!(toast_shown(&harness), "{frame}");
    assert!(row_text(&harness, 2).contains("Run 7 queued"), "{frame}");
    assert_eq!(harness.app.notices.store().unread(), 0);
    assert!(!frame.contains("notifications ●"), "{frame}");
}

#[test]
fn a_muted_run_notice_draws_no_toast_but_still_counts() {
    let mut harness = run_notices(RunNotifications::All);
    harness.press_event(alt(KeyCode::Char('z')));
    file_run(&mut harness, HookEvent::RunCompleted, 2, RunStatus::Success);
    let frame = harness.draw();
    assert!(!toast_shown(&harness), "{frame}");
    assert_eq!(harness.app.notices.store().unread(), 1);
    assert!(frame.contains("● 1 (muted)"), "{frame}");
}

#[test]
fn a_finished_run_toasts_in_the_completed_colour() {
    let mut harness = run_notices(RunNotifications::All);
    harness.app.handle_msg(UiMsg::RunNotice {
        hook: HookEvent::RunCompleted,
        run: Box::new(RunRecord {
            label: Some("nightly-tests".to_string()),
            ..record(12, "default", RunStatus::Success)
        }),
    });
    let frame = harness.draw();
    assert_welcome_snapshot("run_finished_toast_80x24", &frame);
    assert!(row_text(&harness, 0).contains("✓ Run"), "{frame}");
    assert!(row_text(&harness, 1).contains("nightly-tests"), "{frame}");
    assert!(row_text(&harness, 2).contains("Run 12 finished"), "{frame}");

    harness.app.set_no_color(false);
    harness.render();
    let glyph = cell_at(&harness, 0, "✓ Run");
    assert_eq!(glyph.fg, harness.app.theme.notice_event.fg.unwrap());
}

#[test]
fn a_failed_run_toasts_in_the_failed_colour() {
    let mut harness = run_notices(RunNotifications::All);
    file_run(&mut harness, HookEvent::RunFailed, 13, RunStatus::Failed);
    let frame = harness.draw();
    assert_welcome_snapshot("run_failed_toast_80x24", &frame);
    assert!(row_text(&harness, 0).contains("✗ Run failed"), "{frame}");
    assert!(row_text(&harness, 1).contains("default"), "{frame}");
    assert!(row_text(&harness, 2).contains("Run 13 failed"), "{frame}");

    harness.app.set_no_color(false);
    harness.render();
    let glyph = cell_at(&harness, 0, "✗ Run failed");
    assert_eq!(glyph.fg, harness.app.theme.notice_failed.fg.unwrap());
}

/// Task `t-1`, sent to the identity `peer_message` sends from.
fn sent_task() -> PendingRecord {
    let now = std::time::SystemTime::now();
    PendingRecord {
        version: PENDING_RECORD_VERSION,
        id: "t-1".to_string(),
        peer_destination: "cd".repeat(16),
        peer_identity: "ab".repeat(16),
        thread: "t-1".to_string(),
        question: "run the tests".to_string(),
        sent_at: Rfc3339::at(now),
        timeout_at: Rfc3339::at(now + DEFAULT_COLLECT_TIMEOUT),
        state: PendingState::Open,
        reply: None,
        kind: CorrelationKind::Task,
        profile: None,
        sent_by: crate::mesh::pending::SentBy::Human,
    }
}

#[test]
fn a_task_s_accepted_answered_and_failed_replies_file_work_notices() {
    let mut harness = Harness::standalone(80, 24);
    file_from_the_slot(&mut harness, |slot| {
        for (id, disposition, fields) in [
            ("r-1", Disposition::Accepted, None),
            ("r-2", Disposition::Answered, None),
            (
                "r-3",
                Disposition::Failed,
                Some(serde_json::json!({ "work": { "failure": "truncated" } })),
            ),
        ] {
            if disposition != Disposition::Answered {
                slot.correlations().open(sent_task()).unwrap();
            }
            let mut reply = peer_message(PeerKind::Reply, "the result");
            reply.message_id = id.to_string();
            reply.in_reply_to = Some("t-1".to_string());
            reply.disposition = Some(disposition);
            reply.fields = fields;
            slot.deliver_peer(reply);
        }
    });

    let store = harness.app.notices.store();
    let filed = store.newest_first();
    assert_eq!(filed.len(), 3);
    assert!(
        filed
            .iter()
            .all(|notice| notice.source() == NoticeSource::Work)
    );
    assert!(
        filed
            .iter()
            .all(|notice| notice.who() == "abababab / cdcdcdcd")
    );
    let summaries: Vec<&str> = filed.iter().map(|notice| notice.summary()).collect();
    assert_eq!(
        summaries,
        [
            "Reports task t-1 failed: truncated",
            "Answered task t-1",
            "Accepted task t-1 (fresh session)",
        ]
    );
    assert_eq!(store.unread_needing_you(), 0);
}

#[test]
fn a_work_notice_toasts_in_the_message_colour_and_keeps_its_glyph_under_no_color() {
    let mut harness = Harness::standalone(80, 24);
    file(
        &mut harness,
        NoticeSource::Work,
        "Sam",
        "Sam answered task t-1",
    );
    let frame = harness.draw();
    assert!(row_text(&harness, 0).contains("⚙ Work"), "{frame}");
    assert_eq!(cell_at(&harness, 0, "⚙ Work").fg, Color::Reset, "{frame}");

    harness.app.set_no_color(false);
    harness.render();
    let theme = &harness.app.theme;
    assert_eq!(
        cell_at(&harness, 0, "⚙ Work").fg,
        source_style(NoticeSource::Work, theme).fg.unwrap()
    );
    assert_eq!(
        source_style(NoticeSource::Work, theme),
        theme.notice_message
    );
}
