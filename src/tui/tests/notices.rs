use super::mesh_host::pass_through;
use super::*;
use crate::config::mesh_envoy::escalation_line;
use crate::config::notices::{ELLIPSIS, NOTICES_MAX, Notice, NoticeStore};
use crate::mesh::MeshSlot;
use crate::mesh::idle::{IdleNotify, Origin};
use crate::mesh::message::{PeerKind, PeerMessage, PeerVia};
use crate::mesh::notify::{Notification, Source};
use crate::tui::mesh_log::MeshNoticeLog;
use crate::tui::notices::{
    TOAST_FADE, TOAST_MIN_COLUMNS, TOAST_QUEUE_MAX, TOAST_SHOW, TOAST_WIDTH,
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
    slot.push_idle_escalation(IdleNotify {
        source: Source::Message,
        origin: Origin::Peer("abababab".to_string()),
        text: escalation_line(who, question, "q-1"),
        model_note: None,
    });
    slot.record_envoy_escalated(
        PeerMessage {
            source_identity: "ab".repeat(16),
            source_destination: "cd".repeat(16),
            destination: "01".repeat(16),
            title: None,
            content: question.to_string(),
            fields: None,
            timestamp: 1_700_000_000.0,
            message_id: "q-1".to_string(),
            in_reply_to: None,
            kind: PeerKind::Ask,
            via: PeerVia::Direct,
            thread: None,
            disposition: None,
            retry_after: None,
            parts: Vec::new(),
            dropped_parts: 0,
        },
        "q-1",
    );
    while let Ok(msg) = rx.try_recv() {
        harness.app.handle_msg(msg);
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
    assert_eq!(filed[0].source, NoticeSource::Escalation);
    assert_eq!(filed[0].who, "Priya / reviewer");
    assert!(
        filed[0].summary.starts_with("Asks: share docs/plan.md?"),
        "{}",
        filed[0].summary
    );
}

/// Alt+A is advertised for the notifications list, which does not exist
/// yet, so it does nothing at all.
#[test]
fn alt_a_at_the_composer_changes_nothing() {
    let mut harness = Harness::standalone(80, 24);
    file(&mut harness, NoticeSource::Knock, "Jo", "knocks");
    let before = harness.draw();
    let store = harness.app.notices.store().clone();
    let layer = harness.app.layer();

    assert!(harness.press_event(alt(KeyCode::Char('a'))).is_none());

    let after = harness.draw();
    assert_eq!(after, before);
    assert_eq!(harness.app.notices.store(), &store);
    assert_eq!(harness.app.layer(), layer);
    assert!(!after.contains("(muted)"), "{after}");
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
        assert!(!frame.contains("notifications"), "{frame}");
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
    harness.app.handle_msg(UiMsg::TodoUpdated(todo_items()));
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
    });
    let frame = harness.draw();
    assert!(row_text(&harness, 2).contains("mesh is on"), "{frame}");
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
    assert_eq!(glyph.fg, theme.notice_orange.fg.unwrap(), "{frame}");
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
    assert_eq!(newest_first[0].summary, "web_search finished");
    assert_eq!(newest_first[1].source, NoticeSource::Job);
    assert_eq!(newest_first[1].who, "job_unknown");
    assert_eq!(newest_first[1].summary, "execute_command failed: exit 1");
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
    assert_eq!(newest_first[0].summary, "web_search failed");
    assert_eq!(newest_first[0].body, "web_search failed");
    assert_eq!(newest_first[1].summary, "execute_command failed: exit 1");
    assert_eq!(
        newest_first[1].body,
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
    assert_eq!(filed[0].source, NoticeSource::Knock);
    assert_eq!(filed[0].who, "Contact request");
    assert_eq!(filed[0].summary, "notice-probe-k7w asks to be trusted");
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

    harness.app.notices.sync_with(&mut ctx);

    let session = ctx.session.as_ref().unwrap();
    assert!(!session.dirty());
    let yaml = serde_yaml::to_string(session).unwrap();
    assert!(yaml.contains("notifications:"), "{yaml}");
    assert!(yaml.contains("Asks to read src/"), "{yaml}");
    assert_eq!(harness.app.notices.store(), &ctx.notices);
}

/// More filed while the context is away than the store holds: the newest
/// reach it.
#[test]
fn past_the_cap_the_newest_unsynced_notices_reach_the_context() {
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
        .map(|notice| notice.summary.as_str())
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
    restored.add(Notice::new(NoticeSource::Knock, "Jo", "knocked", "", 1));
    session.sync_notices(&restored);
    ctx.session = Some(session);
    ctx.notices = restored;
    let mut harness = Harness::for_ctx(&ctx);

    harness.app.sync_from_ctx(&mut ctx);
    let frame = harness.draw();

    assert!(!toast_shown(&harness), "{frame}");
    assert!(frame.contains("notifications ● 1"), "{frame}");
}
