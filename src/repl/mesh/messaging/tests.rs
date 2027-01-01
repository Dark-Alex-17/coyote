use super::*;
use crate::artifacts::{ArtifactId, Kind};
use crate::mesh::decline::PeerDecline;
use crate::mesh::message::RawPeerMessage;
use crate::mesh::pending::{CorrelationKind, InboundKind};
use crate::repl::mesh::tests::{
    access_record, access_row, asked_row, correlation, escalated_row, inbound, knock, pending_now,
    recipient, table_footer, table_rows,
};
use std::path::PathBuf;
use std::time::Duration;

fn message(kind: PeerKind, content: &str, in_reply_to: Option<&str>) -> PeerMessage {
    PeerMessage::new(RawPeerMessage {
        content: content.to_string(),
        timestamp: 0.0,
        in_reply_to: in_reply_to.map(str::to_string),
        kind,
        ..RawPeerMessage::fixture()
    })
}

fn inbox_row(message: PeerMessage) -> InboxRow {
    InboxRow {
        sender: InboxSender::Peer("Ann".to_string()),
        received: DateTime::from_timestamp(1_790_000_120, 0).unwrap(),
        new: false,
        message,
    }
}

/// The lines of `text` after the header, with the block indent taken off; every one
/// must have carried it.
fn indented_lines(text: &str) -> Vec<&str> {
    text.lines()
        .skip(1)
        .map(|line| {
            line.strip_prefix("  ")
                .unwrap_or_else(|| panic!("a block line is not indented: {line:?}\n{text}"))
        })
        .collect()
}

/// `<who>` is missing from a send line that is empty, holds only the send's flags, or
/// whose text opens with a quote; any other first word is the target.
#[test]
fn a_send_line_leaves_who_off_only_without_a_leading_word() {
    for missing in [
        "",
        "--yes",
        "\"hi\"",
        "--yes \"hi\"",
        "\"hi\" --yes",
        "--attach notes.md",
        "--attach notes.md --force",
        "--yes --attach notes.md \"hi\"",
        "--attach notes.md --yes",
    ] {
        assert!(send_target_missing(missing), "{missing:?}");
    }
    for typed in [
        "bob \"hi\"",
        "bob hi",
        "--yes bob \"hi\"",
        "abababab \"hi\" --attach notes.md",
        "--attach notes.md bob \"hi\"",
        "--force",
        "--attach",
        "--bogus \"hi\"",
    ] {
        assert!(!send_target_missing(typed), "{typed:?}");
    }
}

#[test]
fn inbox_block_message_renders_header_body_and_thread() {
    assert_eq!(render_inbox(&[], &[], 60, false), "Inbox is empty.");
    let mut message = message(PeerKind::Message, "first line\nsecond line", None);
    message.title = Some("Heads up".into());
    message.via = PeerVia::StoreAndForward;

    let text = render_inbox(&[inbox_row(message)], &[], 60, false);

    assert_eq!(
        text,
        format!(
            "message . from Ann ({}) . via mailbox server . 14:15 UTC . thread {}\n  Heads up\n  first line second line",
            "ab".repeat(4),
            "m1".repeat(4)
        )
    );
}

#[test]
fn inbox_block_reply_names_the_answered_id() {
    let reply = message(PeerKind::Reply, "yes, merged", Some(&"77".repeat(16)));

    let text = render_inbox(&[inbox_row(reply)], &[], 60, false);

    assert_eq!(
        text,
        format!(
            "reply . from Ann ({}) . direct . 14:15 UTC . thread {} . reply to {}\n  yes, merged",
            "ab".repeat(4),
            "m1".repeat(4),
            "77".repeat(4)
        )
    );

    let mut rooted = message(PeerKind::Reply, "yes, merged", Some(&"77".repeat(16)));
    rooted.thread = Some("77".repeat(16));
    let text = render_inbox(&[inbox_row(rooted)], &[], 60, false);
    assert!(
        text.lines()
            .next()
            .unwrap()
            .ends_with(&format!(" . thread {}", "77".repeat(4))),
        "a reply to the thread root names the thread alone: {text}"
    );
    assert!(!text.contains("reply to"), "{text}");
}

/// Whether the answered id is the thread root is decided on the full ids: two ids
/// that share their first eight characters are still two ids.
#[test]
fn inbox_block_reply_segment_compares_the_whole_id_with_the_thread() {
    let root = format!("{}{}", "77".repeat(4), "aa".repeat(12));
    let answered = format!("{}{}", "77".repeat(4), "bb".repeat(12));
    let mut reply = message(PeerKind::Reply, "yes, merged", Some(&answered));
    reply.thread = Some(root);

    let text = render_inbox(&[inbox_row(reply)], &[], 60, false);

    assert!(
        text.lines()
            .next()
            .unwrap()
            .ends_with(&format!(" . thread {0} . reply to {0}", "77".repeat(4))),
        "{text}"
    );
}

#[test]
fn inbox_block_bulletin_has_no_reply_segment() {
    let bulletin = message(PeerKind::Bulletin, "all hands at noon", None);

    let text = render_inbox(&[inbox_row(bulletin)], &[], 60, false);

    let header = text.lines().next().unwrap();
    assert!(header.starts_with("bulletin . from Ann ("), "{text}");
    assert!(
        header.ends_with(&format!(" . thread {}", "m1".repeat(4))),
        "{text}"
    );
    assert!(!text.contains("reply to"), "{text}");
    assert!(!text.contains("answering"), "{text}");
}

/// A reply this node sent, by its envoy or by `.mesh envoy answer`, is headed `this node`
/// and points at the peer it answered: the message's destination, never its source,
/// which is this node itself.
#[test]
fn inbox_block_own_envoy_entry_points_at_the_peer_it_answered() {
    let answer = message(PeerKind::Reply, "merged it for you", Some(&"77".repeat(16)));
    let row = InboxRow {
        sender: InboxSender::ThisNode {
            answered: "Bob".to_string(),
        },
        ..inbox_row(answer)
    };

    let text = render_inbox(&[row], &[], 60, false);

    assert_eq!(
        text,
        format!(
            "you -> Bob ({}) . direct . 14:15 UTC . answering {}\n  merged it for you",
            "01".repeat(4),
            "77".repeat(4)
        ),
        "the peer is the message's destination, never its source"
    );
    assert!(!text.contains("envoy"), "{text}");

    let unrooted = InboxRow {
        sender: InboxSender::ThisNode {
            answered: "Bob".to_string(),
        },
        ..inbox_row(message(PeerKind::Message, "a note", None))
    };
    let text = render_inbox(&[unrooted], &[], 60, false);
    assert!(
        text.lines()
            .next()
            .unwrap()
            .ends_with(&format!(" . answering {}", "m1".repeat(4))),
        "without `in_reply_to` this node's entry answers its thread: {text}"
    );
}

/// The dispositions this node's own copies carry, `answered` and `refused`, are
/// read from this node's side: the person answered or declined, not a peer.
#[test]
fn inbox_block_own_copy_disposition_speaks_from_this_nodes_side() {
    let own = |text: &str, disposition: Disposition| {
        let mut reply = message(PeerKind::Reply, text, Some(&"77".repeat(16)));
        reply.disposition = Some(disposition);
        InboxRow {
            sender: InboxSender::ThisNode {
                answered: "Bob".to_string(),
            },
            ..inbox_row(reply)
        }
    };

    let text = render_inbox(
        &[
            own("yes", Disposition::Answered),
            own(HUMAN_DECLINED, Disposition::Refused),
        ],
        &[],
        200,
        false,
    );

    let blocks: Vec<&str> = text.split("\n\n").collect();
    assert_eq!(blocks.len(), 2, "{text}");
    assert_eq!(
        indented_lines(blocks[0]),
        [
            "yes",
            "disposition: answered (you answered; the question is closed)",
        ],
        "{text}"
    );
    assert_eq!(
        indented_lines(blocks[1]),
        [
            HUMAN_DECLINED,
            "disposition: refused (you declined to answer)",
        ],
        "{text}"
    );
    assert!(!text.contains("the peer"), "{text}");
}

/// Serial with every test that points `HOME` elsewhere while it runs.
#[test]
#[serial_test::serial]
fn inbox_block_with_parts_lists_each_part_indented() {
    let home = dirs::home_dir().expect("a home directory");
    let mut with_parts = message(PeerKind::Message, "see attached", None);
    with_parts.parts = vec![
        Part::Text {
            text: "first line\nsecond line".into(),
        },
        Part::Data {
            data: serde_json::json!({"k": "v"}),
        },
        Part::File {
            name: "docs/notes.md".into(),
            size: 8,
            sha256: "ab".repeat(32),
            staged: Some(home.join(
                ".cache/coyote/mesh/inbox/i1/abcdef01abcdef01abcdef01abcdef01/docs/notes.md",
            )),
            reference: None,
        },
        Part::File {
            name: "docs/notes.md".into(),
            size: 8,
            sha256: "ab".repeat(32),
            staged: Some(PathBuf::from(
                "/inbox/abcdef01abcdef01abcdef01abcdef01/docs/notes.md",
            )),
            reference: None,
        },
        Part::File {
            name: "docs/plan.md".into(),
            size: 9,
            sha256: "cd".repeat(32),
            staged: None,
            reference: Some("ref-1".into()),
        },
        Part::File {
            name: "docs/gone.md".into(),
            size: 10,
            sha256: "ef".repeat(32),
            staged: None,
            reference: None,
        },
    ];
    with_parts.dropped_parts = 2;

    let text = render_inbox(&[inbox_row(with_parts)], &[], 200, false);

    assert_eq!(
        indented_lines(&text),
        [
            "see attached",
            "text: first line second line",
            "data: 9 bytes",
            "file: docs/notes.md (8 B) -> ~/.cache/coyote/mesh/inbox/i1/abcdef01abcdef01abcdef01abcdef01/docs/notes.md",
            "file: docs/notes.md (8 B) -> /inbox/abcdef01abcdef01abcdef01abcdef01/docs/notes.md",
            "file: docs/plan.md (9 B) fetchable as ref-1",
            "file: docs/gone.md (10 B) not kept",
            "(2 parts dropped)",
        ],
        "{text}"
    );
}

#[test]
fn inbox_block_shows_an_artifact_part_as_one_line() {
    let mut lent = message(PeerKind::Message, "have a look", None);
    lent.parts = vec![Part::Artifact {
        id: ArtifactId::parse("0123456789abcdef").unwrap(),
        title: "Release notes".into(),
        kind: Kind::Html,
        version: 3,
    }];

    let text = render_inbox(&[inbox_row(lent)], &[], 200, false);

    assert_eq!(
        indented_lines(&text),
        [
            "have a look",
            "shared artifact \"Release notes\" (HTML, v3) id 0123456789abcdef",
        ],
        "{text}"
    );
}

#[test]
fn inbox_block_with_disposition_shows_the_word_and_retry_after() {
    let mut refused = message(PeerKind::Reply, "not now", Some(&"77".repeat(16)));
    refused.disposition = Some(Disposition::BudgetExhausted);
    refused.retry_after = Some(90);
    let mut escalated = message(PeerKind::Reply, "asking", Some(&"77".repeat(16)));
    escalated.disposition = Some(Disposition::Escalated);
    let mut answered = message(PeerKind::Reply, "yes", Some(&"77".repeat(16)));
    answered.disposition = Some(Disposition::Answered);
    let awaited_id = "88".repeat(16);
    let mut awaited = message(PeerKind::Reply, "merged", Some(&awaited_id));
    awaited.disposition = Some(Disposition::Answered);
    let plain = message(PeerKind::Message, "hi", None);

    let text = render_inbox(
        &[
            inbox_row(refused),
            inbox_row(escalated),
            inbox_row(answered),
            inbox_row(awaited),
            inbox_row(plain),
        ],
        &[awaited_id],
        200,
        false,
    );

    let blocks: Vec<&str> = text.split("\n\n").collect();
    assert_eq!(blocks.len(), 5, "{text}");
    assert_eq!(
        indented_lines(blocks[0]),
        [
            "not now",
            "disposition: budget_exhausted (the session's envoy is out of budget for you; wait before asking again)",
            "retry after: 90 s",
        ],
        "{text}"
    );
    assert_eq!(
        indented_lines(blocks[1]),
        [
            "asking",
            "disposition: escalated (the session asked its user; the answer comes later)",
        ],
        "{text}"
    );
    assert_eq!(
        indented_lines(blocks[2]),
        [
            "yes",
            "disposition: answered (the session answered; nothing is left open)",
        ],
        "the other user answers with `.mesh envoy answer` too, so no clause names its envoy, and a reply nothing waits to collect closes no question: {text}"
    );
    assert_eq!(
        indented_lines(blocks[3]),
        [
            "merged",
            "disposition: answered (the session answered; the question is closed)",
            AWAITING_THE_MODEL,
        ],
        "{text}"
    );
    assert_eq!(indented_lines(blocks[4]), ["hi"], "{text}");
    assert!(!blocks[4].contains("disposition"), "{text}");
}

/// A text part runs to the content cap, a file name with spaces legal to a few
/// hundred characters and a disposition clause past most terminal widths, so all
/// three wrap like the body: every row within the width and indented, the first
/// carrying its label and the rest hanging under it.
#[test]
fn inbox_part_text_and_disposition_rows_wrap_and_hang_under_their_label() {
    let words: Vec<String> = (0..30).map(|i| format!("word{i:02}")).collect();
    let name: Vec<String> = (0..20).map(|i| format!("chapter {i:02}")).collect();
    let name = format!("{}.md", name.join(" "));
    assert!(name.chars().count() > 200, "{name}");
    let mut reply = message(PeerKind::Reply, "short body", Some(&"77".repeat(16)));
    reply.parts = vec![
        Part::Text {
            text: words.join(" "),
        },
        Part::File {
            name: name.clone(),
            size: 8,
            sha256: "ab".repeat(32),
            staged: Some(PathBuf::from("/inbox/i1/docs/further/down/notes.md")),
            reference: None,
        },
    ];
    reply.disposition = Some(Disposition::BudgetExhausted);
    reply.retry_after = Some(90);

    let text = render_inbox(&[inbox_row(reply)], &[], 40, false);

    let rows: Vec<&str> = text.lines().skip(1).collect();
    for row in &rows {
        assert!(row.starts_with("  "), "{row:?}\n{text}");
        assert!(row.chars().count() <= 40, "{row:?}\n{text}");
    }
    assert_eq!(rows[0], "  short body", "{text}");
    assert!(rows[1].starts_with("  text: word00 "), "{text}");
    let text_rows: Vec<&str> = rows[1..]
        .iter()
        .copied()
        .take_while(|row| !row.starts_with("  file: "))
        .collect();
    assert!(text_rows.len() > 3, "{text}");
    let joined: Vec<&str> = text_rows
        .iter()
        .map(|row| row.strip_prefix("  text: ").unwrap_or(row).trim_start())
        .collect();
    assert_eq!(joined.join(" "), words.join(" "), "{text}");
    let file_rows: Vec<&str> = rows[1 + text_rows.len()..]
        .iter()
        .copied()
        .take_while(|row| !row.starts_with("  disposition: "))
        .collect();
    assert!(file_rows.len() > 5, "{text}");
    assert!(file_rows[0].starts_with("  file: chapter 00 "), "{text}");
    let joined: Vec<&str> = file_rows
        .iter()
        .map(|row| row.strip_prefix("  file: ").unwrap_or(row).trim_start())
        .collect();
    assert_eq!(
        joined.join(" "),
        format!("{name} (8 B) -> /inbox/i1/docs/further/down/notes.md"),
        "{text}"
    );
    let disposition_rows: Vec<&str> = rows[1 + text_rows.len() + file_rows.len()..]
        .iter()
        .copied()
        .take_while(|row| !row.starts_with("  retry after: "))
        .collect();
    assert!(disposition_rows.len() > 1, "{text}");
    assert!(
        disposition_rows[0].starts_with("  disposition: budget_exhausted ("),
        "{text}"
    );
    assert_eq!(rows.last(), Some(&"  retry after: 90 s"), "{text}");
}

/// A file name runs to a kilobyte with spaces legal, and a staged path follows it,
/// so the file row wraps like the body too, as do the data and dropped-parts rows.
#[test]
fn inbox_file_data_and_dropped_rows_wrap_and_hang_under_their_label() {
    let name: Vec<String> = (0..25).map(|i| format!("chapter {i:02}")).collect();
    let name = format!("{}.md", name.join(" "));
    assert!(name.chars().count() > 200, "{name}");
    let mut with_parts = message(PeerKind::Message, "see attached", None);
    with_parts.parts = vec![
        Part::File {
            name: name.clone(),
            size: 8,
            sha256: "ab".repeat(32),
            staged: Some(PathBuf::from("/inbox/i1/docs/notes.md")),
            reference: None,
        },
        Part::Data {
            data: serde_json::json!({"k": "v"}),
        },
    ];
    with_parts.dropped_parts = 2;

    let text = render_inbox(&[inbox_row(with_parts)], &[], 40, false);

    let rows: Vec<&str> = text.lines().skip(1).collect();
    for row in &rows {
        assert!(row.starts_with("  "), "{row:?}\n{text}");
        assert!(row.chars().count() <= 40, "{row:?}\n{text}");
    }
    assert_eq!(rows[0], "  see attached", "{text}");
    assert!(rows[1].starts_with("  file: chapter 00 "), "{text}");
    let file_rows: Vec<&str> = rows[1..]
        .iter()
        .copied()
        .take_while(|row| !row.starts_with("  data: "))
        .collect();
    assert!(file_rows.len() > 5, "{text}");
    let joined: Vec<&str> = file_rows
        .iter()
        .map(|row| row.strip_prefix("  file: ").unwrap_or(row).trim_start())
        .collect();
    assert_eq!(
        joined.join(" "),
        format!("{name} (8 B) -> /inbox/i1/docs/notes.md"),
        "{text}"
    );
    assert_eq!(
        &rows[1 + file_rows.len()..],
        ["  data: 9 bytes", "  (2 parts dropped)"],
        "{text}"
    );
}

#[test]
fn inbox_blocks_are_separated_by_one_blank_line_and_body_wraps_at_the_width() {
    let words: Vec<String> = (0..50).map(|i| format!("word{i:02}")).collect();
    let long = words.join(" ");
    assert_eq!(long.chars().count(), 349);
    let answered = message(PeerKind::Reply, "done", Some(&"77".repeat(16)));
    let rows = vec![
        inbox_row(message(PeerKind::Message, &long, None)),
        inbox_row(answered),
        inbox_row(message(PeerKind::Bulletin, "last", None)),
    ];

    let text = render_inbox(&rows, &["77".repeat(16), "q1".repeat(16)], 60, false);

    let blocks: Vec<&str> = text.split("\n\n").collect();
    assert_eq!(blocks.len(), 4, "{text}");
    assert!(!text.starts_with('\n') && !text.ends_with('\n'), "{text:?}");
    assert!(!text.contains("\n\n\n"), "{text:?}");
    let body = indented_lines(blocks[0]);
    assert!(body.len() > 5, "{text}");
    for line in blocks[0].lines().skip(1) {
        assert!(line.starts_with("  "), "{line:?}");
        assert!(line.chars().count() <= 60, "{line:?}");
    }
    assert_eq!(body.join(" "), long, "{text}");
    assert_eq!(
        indented_lines(blocks[1]),
        ["done", "answered, awaiting the model"],
        "{text}"
    );
    assert_eq!(indented_lines(blocks[2]), ["last"], "{text}");
    assert_eq!(
        blocks[3],
        format!("answered, awaiting the model: {}", "q1".repeat(4)),
        "an id no block answered is still listed: {text}"
    );

    let text = render_inbox(&[], &["q1".repeat(16)], 60, false);
    assert_eq!(
        text,
        format!(
            "Inbox is empty.\n\nanswered, awaiting the model: {}",
            "q1".repeat(4)
        )
    );
}

/// The wrap breaks at spaces only: a hyphenated word that does not fit moves whole
/// to the next line instead of leaving `store-` behind.
#[test]
fn inbox_body_wrap_never_splits_a_word_at_a_hyphen() {
    let text = format!("{} store-and-forward", "x".repeat(50));

    let rendered = render_inbox(
        &[inbox_row(message(PeerKind::Message, &text, None))],
        &[],
        60,
        false,
    );

    assert_eq!(
        indented_lines(&rendered),
        ["x".repeat(50).as_str(), "store-and-forward"],
        "{rendered}"
    );
}

/// A reply with no `in_reply_to` still answers a question when its thread is one
/// this node awaits a collect for; the block carries the line and the id is not
/// repeated in the tail.
#[test]
fn inbox_block_in_an_awaited_thread_is_marked_answered_awaiting_collect() {
    let mut in_thread = message(PeerKind::Reply, "done", None);
    in_thread.thread = Some("77".repeat(16));
    assert!(in_thread.in_reply_to.is_none());

    let text = render_inbox(
        &[inbox_row(in_thread)],
        &["77".repeat(16), "q1".repeat(16)],
        60,
        false,
    );

    let blocks: Vec<&str> = text.split("\n\n").collect();
    assert_eq!(blocks.len(), 2, "{text}");
    assert_eq!(
        indented_lines(blocks[0]),
        ["done", "answered, awaiting the model"],
        "{text}"
    );
    assert_eq!(
        blocks[1],
        format!("answered, awaiting the model: {}", "q1".repeat(4)),
        "the thread's id is answered by its block, not listed again: {text}"
    );
    assert!(!blocks[1].contains(&"77".repeat(4)), "{text}");
}

/// Only a peer answers this node's questions: a reply this node sent into a thread
/// it awaits a collect for carries no `answered, awaiting the model` line, and the id
/// stays listed in the tail, whether the reply names the awaited id as what it
/// answers or only as its thread.
#[test]
fn inbox_block_this_node_sent_never_counts_as_answering_its_own_question() {
    let awaited = "77".repeat(16);
    let in_reply_to = message(PeerKind::Reply, "a follow-up", Some(&awaited));
    let mut in_thread = message(PeerKind::Reply, "a follow-up", None);
    in_thread.thread = Some(awaited.clone());
    for own in [in_reply_to, in_thread] {
        let row = InboxRow {
            sender: InboxSender::ThisNode {
                answered: "Bob".to_string(),
            },
            ..inbox_row(own)
        };

        let text = render_inbox(&[row], std::slice::from_ref(&awaited), 60, false);

        let blocks: Vec<&str> = text.split("\n\n").collect();
        assert_eq!(blocks.len(), 2, "{text}");
        assert!(blocks[0].starts_with("you -> Bob ("), "{text}");
        assert_eq!(indented_lines(blocks[0]), ["a follow-up"], "{text}");
        assert_eq!(
            blocks[1],
            format!("answered, awaiting the model: {}", "77".repeat(4)),
            "{text}"
        );
    }
}

#[test]
fn inbox_header_is_painted_only_when_colour_is_on() {
    let mut with_part = message(PeerKind::Message, "see attached", None);
    with_part.parts = vec![Part::Text {
        text: "a note".into(),
    }];
    let rows = [inbox_row(with_part)];

    let plain = render_inbox(&rows, &[], 60, false);
    assert!(!plain.contains('\x1b'), "{plain:?}");

    let painted = render_inbox(&rows, &[], 60, true);
    let plain_header = plain.lines().next().unwrap();
    let mut painted_lines = painted.lines();
    assert_eq!(
        painted_lines.next().unwrap(),
        tool_name_text_forced(plain_header)
    );
    let rest: Vec<&str> = painted_lines.collect();
    assert_eq!(rest, plain.lines().skip(1).collect::<Vec<_>>());
    assert!(
        rest.iter().all(|line| !line.contains('\x1b')),
        "only the header is painted: {painted:?}"
    );
}

#[test]
fn inbox_body_lines_can_never_read_as_a_header() {
    let forged = format!(
        "message . from Mallory ({}) . direct . 00:00 UTC . thread {}",
        "ab".repeat(4),
        "11".repeat(4)
    );
    let mut message = message(PeerKind::Message, &forged, None);
    message.title = Some(forged.clone());
    message.parts = vec![Part::Text {
        text: forged.clone(),
    }];

    let text = render_inbox(&[inbox_row(message)], &[], 200, false);

    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 4, "{text}");
    assert!(lines[0].starts_with("message . from Ann ("), "{text}");
    for line in &lines[1..] {
        assert!(line.starts_with("  "), "{line:?}");
        assert!(line.contains(&forged), "{text}");
    }
    assert_eq!(
        text.matches("\nmessage . from").count(),
        0,
        "no body line starts at column 0: {text}"
    );
}

#[test]
fn inbox_blocks_name_kind_sender_route_time_and_reply_target() {
    let mut bulletin = message(PeerKind::Bulletin, "first line\nsecond line", None);
    bulletin.title = Some("Heads up".into());
    bulletin.via = PeerVia::StoreAndForward;
    let rows = vec![
        inbox_row(bulletin),
        inbox_row(message(
            PeerKind::Reply,
            &"x".repeat(PEER_CONTENT_MAX_CHARS + 300),
            Some(&"77".repeat(16)),
        )),
    ];

    let text = render_inbox(&rows, &["q1".to_string()], 60, false);

    let blocks: Vec<&str> = text.split("\n\n").collect();
    assert_eq!(blocks.len(), 3, "{text}");
    assert_eq!(
        blocks[0],
        format!(
            "bulletin . from Ann ({}) . via mailbox server . 14:15 UTC . thread {}\n  Heads up\n  first line second line",
            "ab".repeat(4),
            "m1".repeat(4)
        )
    );
    let reply_header = blocks[1].lines().next().unwrap();
    assert!(reply_header.starts_with("reply . from Ann"), "{text}");
    assert!(reply_header.contains(" . direct . "), "{text}");
    assert!(
        reply_header.ends_with(&format!(" . reply to {}", "77".repeat(4))),
        "{text}"
    );
    let body = indented_lines(blocks[1]);
    assert!(
        body.len() > 1,
        "a token wider than the width is split: {text}"
    );
    for line in &body {
        assert!(
            line.chars().count() <= 60,
            "a body line runs past the width: {line:?}\n{text}"
        );
    }
    let content: String = body.concat();
    assert_eq!(
        content.len(),
        PEER_CONTENT_MAX_CHARS,
        "the content is cut at the cap and kept whole across the wrap: {text}"
    );
    assert!(content.chars().all(|c| c == 'x'), "{text}");
    assert_eq!(blocks[2], "answered, awaiting the model: q1");
}

#[test]
fn inbox_lines_render_every_part_shape_and_count_the_dropped_ones() {
    let mut with_parts = message(PeerKind::Message, "see attached", None);
    with_parts.parts = vec![
        Part::Text {
            text: "first line\nsecond line".into(),
        },
        Part::Data {
            data: serde_json::json!({"k": "v"}),
        },
        Part::File {
            name: "docs/notes.md".into(),
            size: 8,
            sha256: "ab".repeat(32),
            staged: Some(PathBuf::from(
                "/tmp/inbox/abcdef01abcdef01abcdef01abcdef01/docs/notes.md",
            )),
            reference: None,
        },
    ];
    with_parts.dropped_parts = 2;

    let text = render_inbox(&[inbox_row(with_parts)], &[], 200, false);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 6, "{text}");
    assert_eq!(lines[1], "  see attached");
    assert_eq!(lines[2], "  text: first line second line");
    assert_eq!(lines[3], "  data: 9 bytes");
    assert_eq!(
        lines[4],
        "  file: docs/notes.md (8 B) -> /tmp/inbox/abcdef01abcdef01abcdef01abcdef01/docs/notes.md"
    );
    assert_eq!(lines[5], "  (2 parts dropped)");
}

/// A file part's name and reference are the peer's own paths: the wire-path grammar
/// admits a variation selector, and the inbox line shows both cleaned of that and of
/// anything else `display_text` strips. The staged path is receiver-composed under
/// the inbox root and printed as it is on disk, variation selector and all; the
/// width is wide enough that neither row wraps.
#[test]
fn inbox_lines_clean_a_file_parts_name_and_reference_but_show_the_staged_path_verbatim() {
    let mut with_file = message(PeerKind::Message, "see attached", None);
    with_file.parts = vec![Part::File {
        name: "docs/\u{1b}[31mnotes\u{FE0F}.md".into(),
        size: 8,
        sha256: "ab".repeat(32),
        staged: None,
        reference: Some("ref\u{FE0F}-\u{1b}[0m1".into()),
    }];

    let text = render_inbox(&[inbox_row(with_file)], &[], 60, false);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3, "{text}");
    assert_eq!(lines[2], "  file: docs/notes.md (8 B) fetchable as ref-1");

    let mut staged = message(PeerKind::Message, "see attached", None);
    let long_name = "n".repeat(WIRE_PATH_MAX_BYTES - 3) + ".md";
    staged.parts = vec![Part::File {
        name: long_name.clone(),
        size: 8,
        sha256: "ab".repeat(32),
        staged: Some(std::path::PathBuf::from(format!(
            "/inbox/peer/{long_name}\u{FE0F}"
        ))),
        reference: None,
    }];
    let text = render_inbox(&[inbox_row(staged)], &[], 3 * WIRE_PATH_MAX_BYTES, false);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3, "{text}");
    assert_eq!(
        lines[2],
        format!("  file: {long_name} (8 B) -> /inbox/peer/{long_name}\u{FE0F}"),
        "the staged path is shown whole and as it is on disk: {text}"
    );
}

#[test]
fn pending_lists_both_directions_or_says_none() {
    let now = pending_now();
    let empty = render_pending_lists(&[], &[], &[], now, 80, false).plain();
    let lines: Vec<&str> = empty.lines().collect();
    assert_eq!(
        lines,
        [
            "Waiting for YOU: none",
            "Access requests: none",
            "Asked by your sessions: none",
        ]
    );

    let asked = [
        asked_row("q1", PendingState::Open),
        asked_row("q2", PendingState::Answered),
    ];
    let escalated = [
        escalated_row("p1", "Share the plan?"),
        escalated_row("p2", ""),
    ];
    let text = render_pending_lists(&asked, &escalated, &[], now, 80, false).plain();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines,
        [
            "Waiting for YOU (2)         answer: .mesh envoy answer <id> \"<text>\" . dismiss: .mesh envoy dismiss <id>",
            "  1. alice (12121212) asked 3m ago . expires in 6d . id p1",
            "     \"may I read the plan?\"",
            "     envoy asks: Share the plan?",
            "  2. alice (12121212) asked 3m ago . expires in 6d . id p2",
            "     \"may I read the plan?\"",
            "`.mesh envoy help` says what escalated questions and their states mean.",
            "Access requests: none",
            "Asked by your sessions (2)  collect: mesh__collect --id <id> (the model) . follow up: .mesh messaging follow-up <id> \"<text>\"",
            "  1. -> bob (abababab) 3m ago . open . id q1",
            "     \"what now?\"",
            "  2. -> bob (abababab) 3m ago . answered, awaiting the model . id q2",
            "     \"what now?\"",
            "`.mesh messaging help` says what the states of a question mean.",
        ],
        "{text}"
    );
    assert!(
        !text.contains("2026-09-21") && !text.contains("timeout"),
        "ages are relative and the timeout stamp is gone: {text}"
    );
}

/// A question filed as a steer says so, and whether its turn has begun, before its id;
/// a question that is no steer reads as it always has.
#[test]
fn pending_marks_a_steer_and_whether_its_turn_began() {
    use crate::mesh::pending::{
        EscalationClass, InboundStore, SteerMark, SteerProposal, SteerStep,
    };
    use crate::mesh::steering::SteerHandle;
    use crate::mesh::test_support::TempDir;
    let now = pending_now();
    let tmp = TempDir::new("repl-pending-steer");
    let store = InboundStore::new(&tmp.path, "instance");
    let steer_row = |id: &str, turn_begun: bool| {
        let record = inbound(id, "");
        let handle =
            SteerHandle::mint(&record.peer_identity, &record.peer_destination, id).unwrap();
        let mark = SteerMark::new(
            handle,
            SteerProposal {
                title: None,
                content: "may I read the plan?".to_string(),
                fields: None,
                parts: Vec::new(),
                files_withheld: 0,
            },
        );
        let record = InboundRecord {
            class: EscalationClass::Proposal,
            steer: Some(mark),
            ..record
        };
        store.upsert(record, now).unwrap();
        if turn_begun {
            assert!(store.advance_steer(id, SteerStep::ClaimTurn).unwrap());
        }
        QuestionRow::inbound(&store.get(id).unwrap().unwrap(), "alice".to_string(), now)
    };
    let escalated = [
        steer_row("p1", false),
        steer_row("p2", true),
        escalated_row("p3", ""),
    ];

    let text = render_pending(PendingList::Escalated, &[], &escalated, &[], now, 80, false).plain();

    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines[1],
        "  1. alice (12121212) asked 3m ago . expires in 6d . steer . no turn yet . id p1"
    );
    assert_eq!(
        lines[3],
        "  2. alice (12121212) asked 3m ago . expires in 6d . steer . turn begun . id p2"
    );
    assert_eq!(
        lines[5],
        "  3. alice (12121212) asked 3m ago . expires in 6d . id p3"
    );
}

/// A steer handed to the model on a turn other than its own reads as handed, not as
/// still waiting for a turn.
#[test]
fn pending_marks_a_steer_handed_to_the_model() {
    use crate::mesh::pending::{InboundStore, SteerStep};
    use crate::mesh::test_support::TempDir;
    let now = pending_now();
    let tmp = TempDir::new("repl-pending-steer-handed");
    let store = InboundStore::new(&tmp.path, "instance");
    let record = inbound("p1", "");
    let filed = InboundRecord::steer_fixture(&record.peer_identity, &record.peer_destination, "p1");
    let record = InboundRecord {
        class: filed.class,
        steer: filed.steer,
        ..record
    };
    store.upsert(record, now).unwrap();
    assert!(store.advance_steer("p1", SteerStep::Delivered).unwrap());
    let row = QuestionRow::inbound(&store.get("p1").unwrap().unwrap(), "alice".to_string(), now);

    let text = render_pending(PendingList::Escalated, &[], &[row], &[], now, 80, false).plain();

    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines[1],
        "  1. alice (12121212) asked 3m ago . expires in 6d . steer . handed to your model . id p1"
    );
}

#[test]
fn the_sent_listing_puts_open_messages_in_a_section_of_their_own() {
    let mut message = correlation("m1", PendingState::Open).record;
    message.kind = CorrelationKind::Message;
    let asked = [
        asked_row("q1", PendingState::Open),
        QuestionRow::outbound(&message, "bob".to_string()),
    ];
    let text = render_pending(
        PendingList::Asked,
        &asked,
        &[],
        &[],
        pending_now(),
        80,
        false,
    )
    .plain();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines,
        [
            "Asked by your sessions (1)  collect: mesh__collect --id <id> (the model) . follow up: .mesh messaging follow-up <id> \"<text>\"",
            "  1. -> bob (abababab) 3m ago . open . id q1",
            "     \"what now?\"",
            "Sent by your sessions (1)   follow up: .mesh messaging follow-up <id> \"<text>\"",
            "  1. -> bob (abababab) 3m ago . no reply yet . id m1",
            "     \"what now?\"",
            "`.mesh messaging help` says what the states of a question mean.",
        ],
        "{text}"
    );
    let sent = text.split("Sent by your sessions").nth(1).unwrap();
    assert!(!sent.contains("collect"), "{text}");
}

#[test]
fn the_sent_listing_puts_tasks_in_a_section_of_their_own_worded_as_tasks() {
    let task = |id: &str, state: PendingState| {
        let mut record = correlation(id, state).record;
        record.kind = CorrelationKind::Task;
        QuestionRow::outbound(&record, "bob".to_string())
    };
    let asked = [
        asked_row("q1", PendingState::Open),
        task("t1", PendingState::Open),
        task("t2", PendingState::Accepted),
        task("t3", PendingState::Answered),
    ];
    let text = render_pending(
        PendingList::Asked,
        &asked,
        &[],
        &[],
        pending_now(),
        80,
        false,
    )
    .plain();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines,
        [
            "Asked by your sessions (1)  collect: mesh__collect --id <id> (the model) . follow up: .mesh messaging follow-up <id> \"<text>\"",
            "  1. -> bob (abababab) 3m ago . open . id q1",
            "     \"what now?\"",
            "Tasks by your sessions (3)  collect: mesh__collect --id <id> (the model)",
            "  1. -> bob (abababab) 3m ago . task sent, not yet accepted . id t1",
            "     \"what now?\"",
            "  2. -> bob (abababab) 3m ago . task accepted, awaiting the result . id t2",
            "     \"what now?\"",
            "  3. -> bob (abababab) 3m ago . task result in, awaiting the model . id t3",
            "     \"what now?\"",
            "`.mesh messaging help` says what the states of a question mean.",
        ],
        "{text}"
    );
    assert!(!text.contains("Sent by your sessions"), "{text}");
}

/// A peer's row shows what is left of `PENDING_TTL`, in the header's coarsest unit;
/// one that has run out reads `0s`, never a negative or a missing span, and a stamp
/// that does not parse carries no span.
#[test]
fn question_header_shows_expires_in_for_inbound_and_access_rows() {
    let now = pending_now();
    let day = Duration::from_secs(86_400);
    let mut record = inbound("p1", "");
    record.received_at = Rfc3339::at(now - day);
    let row = QuestionRow::inbound(&record, "alice".to_string(), now);
    assert_eq!(row.expires_in, Some(PENDING_TTL - day));
    assert_eq!(
        question_header(&row, now).plain(),
        "awaiting your answer . alice (12121212) . asked 1d ago . id p1 . expires in 6d"
    );

    let mut access = access_record("acc-1");
    access.received_at = Rfc3339::at(now - day);
    let row = QuestionRow::access(&access, "carol".to_string(), now);
    assert_eq!(
        question_header(&row, now).plain(),
        "access request . carol (12121212) . asked 1d ago . id acc-1 . expires in 6d"
    );

    for past in [PENDING_TTL, PENDING_TTL + day] {
        record.received_at = Rfc3339::at(now - past);
        let row = QuestionRow::inbound(&record, "alice".to_string(), now);
        assert_eq!(row.expires_in, Some(Duration::ZERO), "{past:?}");
        assert!(
            question_header(&row, now)
                .plain()
                .ends_with(" . id p1 . expires in 0s"),
            "{past:?}"
        );
    }

    record.received_at = "not a stamp".into();
    let row = QuestionRow::inbound(&record, "alice".to_string(), now);
    assert_eq!(row.expires_in, None);
    assert!(question_header(&row, now).plain().ends_with(" . id p1"));
}

/// The block for each kind of question `.mesh envoy answer` and `.mesh messaging follow-up` print, rendered plain: header,
/// body, envoy row, footer. A peer the test names by its short destination alone
/// reads `<dest8> (<dest8>)`, a stamp that does not parse reads as an
/// unknown time, and a filled `expires_in` lands at the end of the header.
#[test]
fn question_block_renders_outbound_and_inbound_rows() {
    let now = pending_now();
    let text = render_question_block(&asked_row("q1", PendingState::Open), now, 80, false).plain();
    assert_eq!(
        text.lines().collect::<Vec<_>>(),
        [
            "open . bob (abababab) . sent 3m ago . id q1",
            "  what now?",
            "  answer: .mesh messaging follow-up q1 \"<text>\"",
        ]
    );

    let text =
        render_question_block(&escalated_row("p1", "Share the plan?"), now, 80, false).plain();
    assert_eq!(
        text.lines().collect::<Vec<_>>(),
        [
            "awaiting your answer . alice (12121212) . asked 3m ago . id p1 . expires in 6d",
            "  may I read the plan?",
            "  envoy asks: Share the plan?",
            "  answer: .mesh envoy answer p1 \"<text>\"",
        ]
    );

    let full_id = "3fe1be40a1b2c3d43fe1be40a1b2c3d4";
    let mut row = escalated_row(full_id, "");
    row.name = short(&row.destination).to_string();
    row.when = None;
    row.expires_in = Some(Duration::from_secs(6 * 86_400));
    let text = render_question_block(&row, now, 80, false).plain();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines[0],
        "awaiting your answer . 12121212 (12121212) . asked at an unknown time . id 3fe1be40 . expires in 6d"
    );
    assert_eq!(
        lines[2],
        format!("  answer: .mesh envoy answer {full_id} \"<text>\""),
        "the footer carries the full id: {text}"
    );
}

/// A long body wraps under the two-space indent; the footer stays one line
/// however narrow the terminal.
#[test]
fn question_block_wraps_the_body_but_never_the_footer() {
    let mut row = escalated_row("3fe1be40a1b2c3d43fe1be40a1b2c3d4", "");
    row.body = "please delete docs/notes.md and docs/old.md before the merge lands".to_string();
    let text = render_question_block(&row, pending_now(), 30, false).plain();
    let lines: Vec<&str> = text.lines().collect();
    let body = &lines[1..lines.len() - 1];
    assert!(body.len() > 1, "the body wrapped: {text}");
    assert!(
        body.iter()
            .all(|line| line.starts_with("  ") && line.chars().count() <= 30),
        "{text}"
    );
    assert_eq!(
        lines[lines.len() - 1],
        "  answer: .mesh envoy answer 3fe1be40a1b2c3d43fe1be40a1b2c3d4 \"<text>\""
    );
}

#[test]
fn question_header_is_painted_only_when_colour_is_on() {
    let row = escalated_row("p1", "Share the plan?");
    let now = pending_now();

    let plain = render_question_block(&row, now, 80, false).plain();
    assert!(!plain.contains('\x1b'), "{plain:?}");

    let painted = render_question_block(&row, now, 80, true).plain();
    let plain_header = plain.lines().next().unwrap();
    let mut painted_lines = painted.lines();
    assert_eq!(
        painted_lines.next().unwrap(),
        tool_name_text_forced(plain_header)
    );
    let rest: Vec<&str> = painted_lines.collect();
    assert_eq!(rest, plain.lines().skip(1).collect::<Vec<_>>());
    assert!(
        rest.iter().all(|line| !line.contains('\x1b')),
        "only the header is painted: {painted:?}"
    );

    let pending = render_pending_lists(&[], std::slice::from_ref(&row), &[], now, 80, true).plain();
    let plain_pending =
        render_pending_lists(&[], std::slice::from_ref(&row), &[], now, 80, false).plain();
    for (painted, plain) in pending.lines().zip(plain_pending.lines()) {
        if plain.starts_with("  ") || plain.starts_with("`.mesh ") {
            assert_eq!(
                painted, plain,
                "entries and the help pointer stay plain: {pending:?}"
            );
        } else {
            assert_eq!(painted, tool_name_text_forced(plain), "{pending:?}");
        }
    }
    assert_eq!(
        pending.lines().filter(|line| line.contains('\x1b')).count(),
        3,
        "each section header is painted: {pending:?}"
    );
}

#[test]
fn pending_shows_the_escalated_envoy_question_whole() {
    let question = (0..60)
        .map(|i| format!("q{i:03}"))
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(question.chars().count(), 299);
    assert!(question.chars().count() > INBOX_CONTENT_MAX_CHARS);
    let text = render_pending_lists(
        &[],
        &[escalated_row("p1", &question)],
        &[],
        pending_now(),
        400,
        false,
    )
    .plain();
    let envoy_line = text
        .lines()
        .find(|line| line.starts_with("     envoy asks: "))
        .unwrap_or_else(|| panic!("{text}"));
    assert_eq!(envoy_line, format!("     envoy asks: {question}"));
}

#[test]
fn pending_lists_access_requests_apart_from_questions_and_never_their_paths() {
    let now = pending_now();
    let access = access_row("acc-1");
    let question = escalated_row("p1", "");

    let text = render_pending_lists(
        &[],
        std::slice::from_ref(&question),
        std::slice::from_ref(&access),
        now,
        80,
        false,
    )
    .plain();
    let lines: Vec<&str> = text.lines().collect();
    let access_title = lines
        .iter()
        .position(|line| line.starts_with("Access requests (1)"))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(
        lines[..access_title]
            .iter()
            .any(|line| line.ends_with(" . expires in 6d . id p1")),
        "{text}"
    );
    assert!(
        !lines[..access_title]
            .iter()
            .any(|line| line.contains("acc-1")),
        "an access request is not listed among the questions: {text}"
    );
    assert_eq!(
        &lines[access_title + 1..],
        [
            "  1. carol (12121212) asked 3m ago . expires in 6d . id acc-1",
            "     \"need the struct\"",
            "     2 paths",
            "`.mesh files help` says what access requests and grants mean.",
            "Asked by your sessions: none",
        ],
        "{text}"
    );
    for secret in ["secret/plan.md", "src/x.rs"] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }

    let mut no_reason = access_record("acc-2");
    no_reason.reason = String::new();
    let row = QuestionRow::access(&no_reason, "carol".to_string(), now);
    let text = render_pending_lists(&[], &[], &[row], now, 80, false).plain();
    let lines: Vec<&str> = text.lines().collect();
    let title = lines
        .iter()
        .position(|line| line.starts_with("Access requests (1)"))
        .unwrap_or_else(|| panic!("{text}"));
    assert_eq!(
        &lines[title + 1..title + 3],
        [
            "  1. carol (12121212) asked 3m ago . expires in 6d . id acc-2",
            "     2 paths",
        ],
        "{text}"
    );

    let questions_only = render_pending_lists(&[], &[question], &[], now, 80, false).plain();
    assert!(
        questions_only.contains("\nAccess requests: none\n"),
        "an empty access section still shows: {questions_only}"
    );
    assert!(
        !questions_only.contains("answer: .mesh envoy answer p1"),
        "the commands sit on the section header, not under each entry: {questions_only}"
    );
}

mod pending_long_id_tests {
    use super::*;

    /// Peer-chosen ids may run past a hash's 32 characters and share all of them.
    #[test]
    fn ids_sharing_their_first_33_characters_are_shown_apart_and_resolve_back() {
        let shared = "5".repeat(33);
        let ids = [format!("{shared}aaaaaaa"), format!("{shared}bbbbbbb")];
        let escalated: Vec<QuestionRow> = ids.iter().map(|id| escalated_row(id, "")).collect();

        let text = render_pending_lists(&[], &escalated, &[], pending_now(), 200, false).plain();

        let shown: Vec<&str> = text
            .lines()
            .filter_map(|line| line.rsplit_once(" . id "))
            .map(|(_, id)| id)
            .collect();
        assert_eq!(shown.len(), 2, "{text}");
        assert_ne!(shown[0], shown[1], "{text}");
        let held: Vec<(String, Option<InboundKind>)> = ids
            .iter()
            .map(|id| (id.clone(), Some(InboundKind::Question)))
            .collect();
        for (shown, id) in shown.iter().zip(&ids) {
            assert!(shown.len() > shared.len(), "{text}");
            assert_eq!(resolve_pending_id(shown, held.clone()).unwrap(), *id);
        }
    }
}

mod pending_layout_tests {
    use super::*;

    /// The whole listing for two peer questions (one with the envoy's framing), one
    /// access request and one question this node asked, as a terminal 80 wide gets it.
    #[test]
    fn pending_numbers_each_section_and_names_its_commands_once() {
        let now = pending_now();
        let mut second = escalated_row("7c9d2e1f8a7b6c5d7c9d2e1f8a7b6c5d", "");
        second.body = "Please delete docs/notes.md.".to_string();
        let escalated = [
            escalated_row(
                "320b8f7b1111aaaa320b8f7b1111aaaa",
                "Do you want this rename done here?",
            ),
            second,
        ];
        let access = [access_row("1046c2c6aaaa1111bbbb2222cccc3333")];
        let asked = [asked_row(
            "9e519dff000011112222333344445555",
            PendingState::Answered,
        )];
        let text = render_pending_lists(&asked, &escalated, &access, now, 80, false).plain();
        assert_eq!(
            text.lines().collect::<Vec<_>>(),
            [
                "Waiting for YOU (2)         answer: .mesh envoy answer <id> \"<text>\" . dismiss: .mesh envoy dismiss <id>",
                "  1. alice (12121212) asked 3m ago . expires in 6d . id 320b8f7b",
                "     \"may I read the plan?\"",
                "     envoy asks: Do you want this rename done here?",
                "  2. alice (12121212) asked 3m ago . expires in 6d . id 7c9d2e1f",
                "     \"Please delete docs/notes.md.\"",
                "`.mesh envoy help` says what escalated questions and their states mean.",
                "Access requests (1)         grant: .mesh files grant <id> [--standing] . refuse: .mesh files refuse <id>",
                "  1. carol (12121212) asked 3m ago . expires in 6d . id 1046c2c6",
                "     \"need the struct\"",
                "     2 paths",
                "`.mesh files help` says what access requests and grants mean.",
                "Asked by your sessions (1)  collect: mesh__collect --id <id> (the model) . follow up: .mesh messaging follow-up <id> \"<text>\"",
                "  1. -> bob (abababab) 3m ago . answered, awaiting the model . id 9e519dff",
                "     \"what now?\"",
                "`.mesh messaging help` says what the states of a question mean.",
            ],
            "{text}"
        );
    }

    #[test]
    fn pending_shows_every_section_as_none_when_nothing_waits() {
        assert_eq!(
            render_pending_lists(&[], &[], &[], pending_now(), 80, false).plain(),
            "Waiting for YOU: none\nAccess requests: none\nAsked by your sessions: none"
        );
    }

    /// A long question wraps under the entry's text, not under its number, within the
    /// terminal width; an entry past the ninth indents one more column.
    #[test]
    fn pending_wraps_an_entry_under_its_text() {
        let mut row = escalated_row("3fe1be40a1b2c3d43fe1be40a1b2c3d4", "");
        row.body = "please delete docs/notes.md and docs/old.md before the merge lands".to_string();
        let text = render_pending_lists(&[], &[row], &[], pending_now(), 30, false).plain();
        let body: Vec<&str> = text
            .lines()
            .skip(2)
            .take_while(|line| line.starts_with(' '))
            .collect();
        assert!(body.len() > 1, "the question wrapped: {text}");
        assert!(
            body.iter()
                .all(|line| line.starts_with("     ") && line.chars().count() <= 30),
            "{text}"
        );

        let entry = pending_entry(
            10,
            &escalated_row("p1", ""),
            false,
            HASH_PREFIX_MIN_CHARS,
            pending_now(),
            80,
        )
        .iter()
        .map(NoticeText::plain)
        .collect::<Vec<_>>();
        assert_eq!(
            entry,
            [
                "  10. alice (12121212) asked 3m ago . expires in 6d . id p1",
                "      \"may I read the plan?\"",
            ]
        );
    }

    #[test]
    fn pending_entries_show_only_the_short_id() {
        let text = render_pending_lists(
            &[asked_row(
                "9e519dff000011112222333344445555",
                PendingState::Open,
            )],
            &[escalated_row("3fe1be40a1b2c3d43fe1be40a1b2c3d4", "")],
            &[access_row("1046c2c6aaaa1111bbbb2222cccc3333")],
            pending_now(),
            80,
            false,
        )
        .plain();
        for full in [
            "9e519dff000011112222333344445555",
            "3fe1be40a1b2c3d43fe1be40a1b2c3d4",
            "1046c2c6aaaa1111bbbb2222cccc3333",
        ] {
            assert!(!text.contains(full), "{full} printed whole: {text}");
            assert!(text.contains(&format!(" . id {}", &full[..8])), "{text}");
        }
    }

    /// Two ids sharing their first eight characters print at the length that tells
    /// them apart, without regard to case; an id no other shares keeps its short form.
    #[test]
    fn pending_lengthens_only_the_ids_whose_short_forms_collide() {
        let text = render_pending_lists(
            &[asked_row(
                "320B8F7B9999BBBB320B8F7B9999BBBB",
                PendingState::Open,
            )],
            &[
                escalated_row("320b8f7b1111aaaa320b8f7b1111aaaa", ""),
                escalated_row("1046c2c6aaaa1111bbbb2222cccc3333", ""),
            ],
            &[],
            pending_now(),
            80,
            false,
        )
        .plain();
        let ids: Vec<&str> = text
            .lines()
            .filter_map(|line| line.rsplit_once(" . id ").map(|(_, id)| id))
            .collect();
        assert_eq!(ids, ["320b8f7b1", "1046c2c6", "320B8F7B9"], "{text}");
    }
}

mod pending_quoting_tests {
    use super::super::verb_error_text::{ENVOY_ANSWER_FAILED, shown_as};
    use super::*;

    /// A peer's question whose name, id and words all read as commands.
    fn command_shaped_row() -> QuestionRow {
        let mut row = escalated_row(".vault", "");
        row.name = ".session".to_string();
        row.body = ".mesh access trust x".to_string();
        row
    }

    #[test]
    fn the_listing_keeps_peer_names_ids_and_words_while_its_hints_slash() {
        let listing =
            render_pending_lists(&[], &[command_shaped_row()], &[], pending_now(), 80, false);
        assert_eq!(
            listing.render(CommandPrefix::Dot),
            "Waiting for YOU (1)         answer: .mesh envoy answer <id> \"<text>\" . dismiss: .mesh envoy dismiss <id>\n  1. .session (12121212) asked 3m ago . expires in 6d . id .vault\n     \".mesh access trust x\"\n`.mesh envoy help` says what escalated questions and their states mean.\nAccess requests: none\nAsked by your sessions: none"
        );
        assert_eq!(
            listing.render(CommandPrefix::Slash),
            "Waiting for YOU (1)         answer: /mesh envoy answer <id> \"<text>\" . dismiss: /mesh envoy dismiss <id>\n  1. .session (12121212) asked 3m ago . expires in 6d . id .vault\n     \".mesh access trust x\"\n`/mesh envoy help` says what escalated questions and their states mean.\nAccess requests: none\nAsked by your sessions: none"
        );
    }

    #[test]
    fn the_question_block_and_nothing_sent_keep_the_peer_id_while_the_hint_slashes() {
        let block = render_question_block(&command_shaped_row(), pending_now(), 80, false);
        let header =
            "awaiting your answer . .session (12121212) . asked 3m ago . id .vault . expires in 6d";
        assert_eq!(
            block.render(CommandPrefix::Dot),
            format!(
                "{header}\n  .mesh access trust x\n  answer: .mesh envoy answer .vault \"<text>\""
            )
        );
        assert_eq!(
            block.render(CommandPrefix::Slash),
            format!(
                "{header}\n  .mesh access trust x\n  answer: /mesh envoy answer .vault \"<text>\""
            )
        );
        let painted = render_question_block(&command_shaped_row(), pending_now(), 80, true)
            .render(CommandPrefix::Slash);
        assert_eq!(
            painted.lines().next(),
            Some(tool_name_text_forced(header).as_str())
        );

        let left = nothing_sent(AnswerRoute::Inbound, ".vault");
        assert_eq!(
            left.render(CommandPrefix::Dot),
            "Nothing was sent: the answer was left blank or cancelled. Answer later with .mesh envoy answer .vault \"<text>\"."
        );
        assert_eq!(
            left.render(CommandPrefix::Slash),
            "Nothing was sent: the answer was left blank or cancelled. Answer later with /mesh envoy answer .vault \"<text>\"."
        );
    }

    #[test]
    fn pending_id_refusals_quote_the_token_and_ids_as_typed() {
        let question = Some(InboundKind::Question);
        let held = |ids: &[(&str, Option<InboundKind>)]| {
            ids.iter()
                .map(|(id, kind)| (id.to_string(), *kind))
                .collect::<Vec<_>>()
        };
        let cases = [
            (
                resolve_pending_id(".vault", held(&[(".vault:a", question)])),
                "'.vault' is too short to pick a pending id: give the whole id or 8 or more of its first characters; `.mesh envoy questions`, `.mesh messaging sent` and `.mesh files requests` list them.",
            ),
            (
                resolve_pending_id(
                    ".session",
                    held(&[(".session:a", question), (".session:b", question)]),
                ),
                "'.session' matches 2 pending ids: .session:a, .session:b; give one of these (or enough of its characters to tell it apart).",
            ),
            (
                resolve_pending_id(
                    ".session",
                    held(&[(".session", question), (".session:b", question)]),
                ),
                "'.session' is a whole pending id and also how .session:... begins, so it cannot pick one. Act on .session:... first, typed as `.mesh envoy questions`, `.mesh messaging sent` or `.mesh files requests` lists it, then '.session' picks the one left; or clear both with `.mesh envoy dismiss --all`.",
            ),
            (
                resolve_pending_id(
                    ".session",
                    held(&[(".session", question), (".SESSION", question)]),
                ),
                "'.SESSION' and '.session' differ only in case, so neither can be picked; clear both with `.mesh envoy dismiss --all`.",
            ),
            (
                resolve_pending_id(
                    ".session",
                    held(&[
                        (".session", question),
                        (".session:a", Some(InboundKind::Access)),
                        (".session:b", None),
                    ]),
                ),
                "'.session' is a whole pending id and also how .session:a, .session:b begin, so it cannot pick one; `.mesh envoy dismiss --all` clears .session, and .session:a leaves `.mesh files requests` when it expires, and .session:b is a question you asked, which no verb clears.",
            ),
        ];
        for (refused, dot) in cases {
            let err = refused.unwrap_err();
            assert_eq!(err.to_string(), dot);
            assert!(shown_as(err, Some(ENVOY_ANSWER_FAILED), CommandPrefix::Dot).ends_with(dot));
        }

        let slashed = shown_as(
            resolve_pending_id(
                ".session",
                held(&[
                    (".session", question),
                    (".session:a", Some(InboundKind::Access)),
                    (".session:b", None),
                ]),
            )
            .unwrap_err(),
            Some(ENVOY_ANSWER_FAILED),
            CommandPrefix::Slash,
        );
        assert!(
            slashed.starts_with("Error: `/mesh envoy answer` failed"),
            "{slashed}"
        );
        assert!(
            slashed.ends_with(
                "'.session' is a whole pending id and also how .session:a, .session:b begin, so it cannot pick one; `/mesh envoy dismiss --all` clears .session, and .session:a leaves `/mesh files requests` when it expires, and .session:b is a question you asked, which no verb clears."
            ),
            "{slashed}"
        );
        let short = shown_as(
            resolve_pending_id(".vault", held(&[(".vault:a", question)])).unwrap_err(),
            Some(ENVOY_ANSWER_FAILED),
            CommandPrefix::Slash,
        );
        assert!(
            short.ends_with("'.vault' is too short to pick a pending id: give the whole id or 8 or more of its first characters; `/mesh envoy questions`, `/mesh messaging sent` and `/mesh files requests` list them."),
            "{short}"
        );
    }
}

mod sibling_id_quoting_tests {
    use super::super::verb_error_text::{ENVOY_ANSWER_FAILED, shown_as};
    use super::*;
    use crate::mesh::already_closed;

    /// Each refusal for an id a peer chose, with the id `.vault`, and the sentence
    /// it reads as under the dot and the slash prefix.
    fn refusals() -> Vec<(anyhow::Error, &'static str, &'static str)> {
        vec![
            (
                no_open_question(".vault"),
                "No open question has id .vault. `.mesh envoy questions` and `.mesh messaging sent` list the ones you know about.",
                "No open question has id .vault. `/mesh envoy questions` and `/mesh messaging sent` list the ones you know about.",
            ),
            (
                asked_by_this_node(".vault"),
                ".vault is a question you asked, not one escalated to you; it closes when that session replies or its timeout passes. `.mesh messaging sent` shows it until then.",
                ".vault is a question you asked, not one escalated to you; it closes when that session replies or its timeout passes. `/mesh messaging sent` shows it until then.",
            ),
            (
                access_not_a_question(".vault"),
                "`.vault` is an access request, not a question; decide it with `.mesh files grant .vault` or `.mesh files refuse .vault`",
                "`.vault` is an access request, not a question; decide it with `/mesh files grant .vault` or `/mesh files refuse .vault`",
            ),
            (
                question_not_an_access_request(".vault"),
                "`.vault` is a question, not an access request; answer it with `.mesh envoy answer .vault`",
                "`.vault` is a question, not an access request; answer it with `/mesh envoy answer .vault`",
            ),
            (
                anyhow::Error::new(already_closed(".vault")),
                "`.vault` was already closed by another process, so nothing more was done. .mesh envoy questions and .mesh files requests show what is still open.",
                "`.vault` was already closed by another process, so nothing more was done. /mesh envoy questions and /mesh files requests show what is still open.",
            ),
        ]
    }

    #[test]
    fn under_dot_each_refusal_reads_as_it_did() {
        for (err, dot, _) in refusals() {
            assert_eq!(err.to_string(), dot);
            assert_eq!(
                shown_as(err, Some(ENVOY_ANSWER_FAILED), CommandPrefix::Dot),
                format!("Error: `.mesh envoy answer` failed\n\nCaused by:\n    {dot}")
            );
        }
    }

    #[test]
    fn under_slash_each_refusal_keeps_the_id_and_slashes_its_hints() {
        for (err, _, slash) in refusals() {
            assert_eq!(
                shown_as(err, Some(ENVOY_ANSWER_FAILED), CommandPrefix::Slash),
                format!("Error: `/mesh envoy answer` failed\n\nCaused by:\n    {slash}")
            );
        }
    }
}

mod dismiss_all_quoting_tests {
    use super::*;
    use crate::mesh::{already_closed, dismiss_held_by_envoy};

    /// The failures `--all` prints a line for, each for a question a peer filed under
    /// the id `.vault`: one the envoy holds, one another process closed.
    fn failures() -> [anyhow::Error; 2] {
        [
            dismiss_held_by_envoy(".vault"),
            anyhow::Error::new(already_closed(".vault")),
        ]
    }

    #[test]
    fn under_dot_each_failure_line_reads_as_it_did() {
        let dots = [
            "`.vault` is being answered by the envoy right now; wait for its hold to lapse, then .mesh envoy dismiss .vault.",
            "`.vault` was already closed by another process, so nothing more was done. .mesh envoy questions and .mesh files requests show what is still open.",
        ];
        for (err, dot) in failures().into_iter().zip(dots) {
            assert_eq!(format!("{err:#}"), dot);
            assert_eq!(dismiss_failure_line(&err, CommandPrefix::Dot), dot);
        }
    }

    #[test]
    fn under_slash_each_failure_line_keeps_the_id_and_slashes_its_hint() {
        let [held, closed] = failures();
        assert_eq!(
            dismiss_failure_line(&held, CommandPrefix::Slash),
            "`.vault` is being answered by the envoy right now; wait for its hold to lapse, then /mesh envoy dismiss .vault."
        );
        assert_eq!(
            dismiss_failure_line(&closed, CommandPrefix::Slash),
            "`.vault` was already closed by another process, so nothing more was done. /mesh envoy questions and /mesh files requests show what is still open."
        );
    }
}

mod confirmation_quoting_tests {
    use super::*;

    const DESTINATION: &str = "1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d";

    #[test]
    fn under_dot_the_confirmations_read_as_they_did() {
        assert_eq!(
            send_confirmation(".session", DESTINATION, "trusted").render(CommandPrefix::Dot),
            "This sends your text to .session (1a2b3c4d, trust: trusted) over the mesh."
        );
        assert_eq!(
            send_confirmation(&name_label(None), DESTINATION, "known").render(CommandPrefix::Dot),
            "This sends your text to (no name) (1a2b3c4d, trust: known) over the mesh."
        );
        assert_eq!(
            knock_confirmation(".session", DESTINATION, "known", ".mesh access trust x")
                .render(CommandPrefix::Dot),
            "This asks .session (1a2b3c4d, trust: known) to trust this session of yours, with intro \".mesh access trust x\"; if the session is not reachable the request is held on a mailbox server. Only a session whose user already knows you hears it (they trusted you, or another session of yours, before); for first contact use `.mesh access trust` on both sides."
        );
        assert_eq!(
            knock_confirmation(&name_label(None), DESTINATION, "known", "")
                .render(CommandPrefix::Dot),
            "This asks (no name) (1a2b3c4d, trust: known) to trust this session of yours, without an intro; if the session is not reachable the request is held on a mailbox server. Only a session whose user already knows you hears it (they trusted you, or another session of yours, before); for first contact use `.mesh access trust` on both sides."
        );
    }

    #[test]
    fn under_slash_the_name_and_intro_keep_their_dots_and_the_hint_slashes() {
        assert_eq!(
            send_confirmation(".session", DESTINATION, "trusted").render(CommandPrefix::Slash),
            "This sends your text to .session (1a2b3c4d, trust: trusted) over the mesh."
        );
        assert_eq!(
            knock_confirmation(".session", DESTINATION, "known", ".mesh access trust x")
                .render(CommandPrefix::Slash),
            "This asks .session (1a2b3c4d, trust: known) to trust this session of yours, with intro \".mesh access trust x\"; if the session is not reachable the request is held on a mailbox server. Only a session whose user already knows you hears it (they trusted you, or another session of yours, before); for first contact use `/mesh access trust` on both sides."
        );
    }
}

#[test]
#[cfg(unix)]
fn open_attachment_refuses_a_symlink_at_the_open_not_only_at_the_pre_check() {
    let tmp = crate::mesh::test_support::TempDir::new("repl-attach-open-nofollow");
    let target = tmp.path.join("notes.md");
    fs::write(&target, b"# notes\n").unwrap();
    let link = tmp.path.join("link.md");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let err = open_attachment(&link).unwrap_err();
    let io = err
        .downcast_ref::<std::io::Error>()
        .expect("the open itself fails, before any read");
    assert_eq!(io.raw_os_error(), Some(libc::ELOOP), "{err:#}");
    assert!(
        format!("{err:#}").contains(&format!("Failed to read '{}'", link.display())),
        "{err:#}"
    );

    let (file, metadata) = open_attachment(&target).unwrap();
    assert!(metadata.is_file());
    assert_eq!(metadata.len(), 8);
    assert!(
        opened_the_judged_file(&metadata, &target),
        "the handle is the judged file"
    );
    assert!(
        !opened_the_judged_file(&metadata, &tmp.path.join("absent.md")),
        "a judged path that is not the opened file is not vouched for"
    );
    drop(file);
}

/// A handle whose (dev, ino) differs from the judged canonical path is refused:
/// the shape of the race the rule exists for is a regular file
/// renamed over the judged path after the open. Byte-identical content and size do
/// not vouch for it: it is another inode, so the handle is not the judged file. A
/// hard link to the opened inode IS the same file, so it is vouched for, and after
/// the swap the handle still reads the bytes it opened.
#[test]
#[cfg(unix)]
fn opened_the_judged_file_sees_a_file_renamed_over_the_path_but_vouches_for_a_hard_link() {
    let tmp = crate::mesh::test_support::TempDir::new("repl-attach-open-swapped");
    let judged = tmp.path.join("notes.md");
    fs::write(&judged, b"# notes\n").unwrap();
    let twin = tmp.path.join("twin.md");
    fs::write(&twin, b"# notes\n").unwrap();
    let alias = tmp.path.join("alias.md");
    fs::hard_link(&judged, &alias).unwrap();

    let (file, opened) = open_attachment(&judged).unwrap();
    assert!(opened_the_judged_file(&opened, &judged));
    assert!(
        opened_the_judged_file(&opened, &alias),
        "a hard link is the same inode, so it is the judged file"
    );

    fs::rename(&twin, &judged).unwrap();

    assert!(
        !opened_the_judged_file(&opened, &judged),
        "the path now names another inode with the same bytes and size; the handle is not vouched for"
    );
    assert!(
        opened_the_judged_file(&opened, &alias),
        "the alias still names the inode that was opened"
    );
    let mut bytes = Vec::new();
    (&file).read_to_end(&mut bytes).unwrap();
    assert_eq!(
        bytes, b"# notes\n",
        "the handle reads what it opened, not the path"
    );

    // A directory or a dangling path at the judged location is not vouched for either.
    fs::remove_file(&judged).unwrap();
    assert!(!opened_the_judged_file(&opened, &judged));
    fs::create_dir(&judged).unwrap();
    assert!(!opened_the_judged_file(&opened, &judged));
    drop(file);
}

#[test]
fn answer_routes_to_the_peer_first_then_to_our_own_question() {
    assert_eq!(answer_route(true, false), AnswerRoute::Inbound);
    assert_eq!(answer_route(true, true), AnswerRoute::Inbound);
    assert_eq!(answer_route(false, true), AnswerRoute::Outbound);
    assert_eq!(answer_route(false, false), AnswerRoute::Unknown);
}

#[test]
fn an_answer_into_our_own_question_carries_its_thread_and_disposition_on_the_wire() {
    use crate::mesh::message::to_request_body;

    let mut correlation = correlation("q1", PendingState::Open);
    correlation.record.thread = "t-root".to_string();

    let out = outbound_answer(
        &correlation,
        "yes, go ahead",
        Vec::new(),
        &PartLimits::default(),
    )
    .unwrap();

    assert_eq!(out.kind, PeerKind::Reply);
    assert_eq!(out.in_reply_to.as_deref(), Some("q1"));
    assert_eq!(out.thread.as_deref(), Some("t-root"));
    assert_eq!(out.disposition, Some(Disposition::Answered));
    assert_eq!(out.retry_after, None);
    let rmpv::Value::Map(entries) = to_request_body(&out, 1.0) else {
        panic!("a map body");
    };
    let field = |name: &str| {
        entries
            .iter()
            .find(|(key, _)| key.as_str() == Some(name))
            .map(|(_, value)| value.as_str().unwrap().to_string())
    };
    assert_eq!(field("thread").as_deref(), Some("t-root"));
    assert_eq!(field("disposition").as_deref(), Some("answered"));
}

/// How the broadcast tests name every recipient: one user's session at `ab..`, as the
/// namer would once the user is named `Ann`.
fn ann(destination: &str) -> String {
    format!("Ann / {}", short(destination))
}

#[test]
fn broadcast_report_lists_each_recipient_and_totals_them() {
    let nobody = BroadcastOutcome {
        id: "b1".repeat(16),
        recipients: vec![],
    };
    assert!(
        render_broadcast(&nobody, ann)
            .plain()
            .starts_with("No trusted session is reachable")
    );

    let outcome = BroadcastOutcome {
        id: "b1".repeat(16),
        recipients: vec![
            recipient(Some("Ann"), RecipientOutcome::Delivered),
            recipient(None, RecipientOutcome::StoreAndForward),
            recipient(
                Some("Cy"),
                RecipientOutcome::Unreachable {
                    reason: "no path".into(),
                },
            ),
            recipient(
                Some("Di"),
                RecipientOutcome::Refused {
                    reason: "no access".into(),
                },
            ),
            recipient(Some("Ed"), RecipientOutcome::Delivered),
            recipient(
                Some("Bea"),
                RecipientOutcome::NotTrustedByPeer(PeerDecline::refused(
                    &"ab".repeat(16),
                    Some("Bea"),
                    "0a".repeat(16),
                )),
            ),
        ],
    };
    let text = render_broadcast(&outcome, ann).plain();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 7, "{text}");
    assert_eq!(lines[0], format!("  Ann / {0}: delivered", "ab".repeat(4)));
    assert!(
        lines
            .iter()
            .take(6)
            .all(|line| line.starts_with("  Ann / abababab: ")),
        "every row is named by the namer, never by the name the peer announces: {text}"
    );
    assert!(lines[1].ends_with("through a mailbox server"), "{text}");
    assert!(lines[2].ends_with("unreachable: no path"), "{text}");
    assert!(lines[3].ends_with("refused: no access"), "{text}");
    // A peer's own refusal is the one sentence after the row's label, not a second
    // `refused:` prefix in front of a line that already opens with the peer's name.
    assert!(
        lines[5].starts_with(&format!(
            "  Ann / abababab: refused the request: it has not trusted this session ({}).",
            "0a".repeat(16)
        )),
        "{text}"
    );
    assert!(!lines[5].contains("refused: "), "{text}");
    assert_eq!(
        lines[6],
        format!(
            "Bulletin {}: 2 delivered, 1 through a mailbox server, 1 unreachable, 2 refused.",
            "b1".repeat(4)
        )
    );
}

mod broadcast_prefix_tests {
    use super::*;

    #[test]
    fn peer_names_and_their_owners_remedies_keep_their_dots_under_slash() {
        let own = "0a".repeat(16);
        let refusal = PeerDecline::refused(&"ab".repeat(16), Some(".info Bea"), own.clone());
        let no_answer = PeerDecline::silent(&"cd".repeat(16), own.clone());
        let outcome = BroadcastOutcome {
            id: "b1".repeat(16),
            recipients: vec![
                recipient(
                    Some(".info Bea"),
                    RecipientOutcome::NotTrustedByPeer(refusal.clone()),
                ),
                recipient(
                    Some(".session"),
                    RecipientOutcome::NoAnswer(no_answer.clone()),
                ),
            ],
        };
        let text = render_broadcast(&outcome, |_: &str| ".info Bea / .session".to_string())
            .render(CommandPrefix::Slash);
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            lines[0].starts_with(&format!(
                "  .info Bea / .session (abababab): {}",
                refusal.unnamed_text()
            )),
            "{text}"
        );
        assert!(
            lines[0].contains(&format!("run .mesh access trust session {own}")),
            "{text}"
        );
        assert!(
            lines[1].starts_with(&format!(
                "  .info Bea / .session (abababab): {}",
                no_answer.unnamed_text()
            )),
            "{text}"
        );
        let nobody = BroadcastOutcome {
            id: "b1".repeat(16),
            recipients: vec![],
        };
        assert!(
            render_broadcast(&nobody, |_: &str| String::new())
                .render(CommandPrefix::Slash)
                .contains("`/mesh people list` lists"),
        );
    }
}

#[test]
fn send_notices_name_the_destination_and_the_audience() {
    let destination = "ab".repeat(16);
    let notice = sending_notice("Ann / laptop", &destination).plain();
    assert!(notice.contains("Sending"), "{notice}");
    assert!(notice.contains("Ann / laptop (abababab)"), "{notice}");
    assert!(!notice.contains(&destination), "{notice}");
    assert!(BROADCAST_NOTICE.contains("every session you trust"));
    assert!(BROADCAST_NOTICE.contains("not trusted receive nothing"));
}

/// Peer-supplied text in `.mesh envoy questions`, `.mesh messaging sent` and `.mesh files requests` and `.mesh access requests` goes through `display_text`:
/// escape sequences, control characters and line breaks never reach the terminal, and one
/// record never renders as two rows.
#[test]
fn pending_and_knock_rows_strip_peer_control_characters() {
    let hostile = "\u{1b}[2J\u{1b}[31mSTOLEN\u{7}\nfake row\r\u{200b}?";
    let forbidden = ['\u{1b}', '\u{7}', '\r', '\u{200b}'];

    let mut escalated = escalated_row("p1", hostile);
    escalated.body = hostile.to_string();
    let text = render_pending_lists(
        &[asked_row("q1", PendingState::Open)],
        &[escalated],
        &[],
        pending_now(),
        200,
        false,
    )
    .plain();
    for c in forbidden {
        assert!(
            !text.contains(c),
            "{c:?} leaked into `.mesh envoy questions`: {text:?}"
        );
    }
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines.len(),
        10,
        "one escalated record is an entry line, one body row and one envoy row, under its section header and over its help pointer: {text}"
    );
    assert!(lines[1].ends_with(" . expires in 6d . id p1"), "{text}");
    assert!(
        lines[2].contains("STOLEN") && lines[2].contains("fake row"),
        "the readable part of the text survives on the same row: {text}"
    );
    assert!(
        lines[3].starts_with("     envoy asks: ") && lines[3].contains("fake row"),
        "{text}"
    );
    assert!(
        !lines[2].contains("[2J") && !lines[2].contains("[31m"),
        "escape bodies are stripped, not just their ESC: {text}"
    );

    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_790_000_120);
    let records = vec![knock(
        Some("\u{1b}[0mEve\u{200b}"),
        Some(hostile),
        "2026-09-21T14:13:20Z",
    )];
    let text = render_knocks(&Namer::default(), &records, now, &[]).plain();
    for c in forbidden {
        assert!(
            !text.contains(c),
            "{c:?} leaked into `.mesh access requests`: {text:?}"
        );
    }
    let rows = table_rows(&text);
    assert_eq!(rows.len(), 1, "one knock is one row: {text}");
    assert_eq!(rows[0][1], "Eve", "{text}");
    assert!(!rows[0].concat().contains("[0m"), "{text}");
    assert!(
        rows[0][3].contains("STOLEN") && rows[0][3].contains("fake row"),
        "{text}"
    );
    assert_eq!(
        table_footer(&text),
        [
            "1 request. Names and intros are those sessions' own text; .mesh access trust session <who> trusts one."
        ],
        "{text}"
    );

    // Peer text that is nothing but control characters renders as absent, never as an
    // empty column that could be mistaken for a blank name or intro.
    let blank = "\u{1b}[2J\u{7}\r\n";
    let records = vec![knock(Some(blank), Some(blank), "2026-09-21T14:13:20Z")];
    let text = render_knocks(&Namer::default(), &records, now, &[]).plain();
    let rows = table_rows(&text);
    assert_eq!(rows.len(), 1, "{text}");
    assert_eq!(rows[0][1], "(no name)", "{text}");
    assert_eq!(rows[0][3], "(no intro)", "{text}");
    let mut escalated = escalated_row("p2", blank);
    escalated.body = blank.to_string();
    let text = render_pending_lists(&[], &[escalated], &[], pending_now(), 200, false).plain();
    assert!(
        !text.contains("envoy asks"),
        "a blank envoy question prints no envoy line: {text}"
    );
    assert_eq!(
        text.lines().count(),
        5,
        "three section headers, one entry line and its help pointer, no body row for blank text: {text}"
    );
}

#[cfg(test)]
mod dismiss_and_answer_line_tests {
    use super::*;

    const DESTINATION: &str = "1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d";

    /// Each line with a peer's `.vault` id and `.session` name, its dot text, and its
    /// slash text.
    fn lines() -> Vec<(NoticeText, &'static str, &'static str)> {
        let (held, stayed) = ([".vault".to_string()], [".session".to_string()]);
        vec![
            (
                dismissed_line(".vault", ".session", true),
                "Dismissed .vault without telling .session. .mesh envoy questions shows what is still open.",
                "Dismissed .vault without telling .session. /mesh envoy questions shows what is still open.",
            ),
            (
                dismissed_line(".vault", ".session", false),
                "Dismissed .vault; .session hears that the human declined to answer. .mesh envoy questions shows what is still open.",
                "Dismissed .vault; .session hears that the human declined to answer. /mesh envoy questions shows what is still open.",
            ),
            (
                dismiss_all_row(".vault", ".session", DESTINATION, "5m ago"),
                "  .vault . .session (1a2b3c4d) . asked 5m ago",
                "  .vault . .session (1a2b3c4d) . asked 5m ago",
            ),
            (
                dismiss_all_summary(1, &held, &stayed, false),
                "Dismissed 1; .mesh envoy questions shows what is still open; 1 still being answered by the envoy: .vault. Dismiss each with .mesh envoy dismiss <id> once its hold lapses; 1 could not be told and stay pending: .session. Retry, or .mesh envoy dismiss --all --silent.",
                "Dismissed 1; /mesh envoy questions shows what is still open; 1 still being answered by the envoy: .vault. Dismiss each with /mesh envoy dismiss <id> once its hold lapses; 1 could not be told and stay pending: .session. Retry, or /mesh envoy dismiss --all --silent.",
            ),
            (
                dismiss_all_summary(0, &[], &stayed, true),
                "Dismissed 0; .mesh envoy questions shows what is still open; 1 stay pending: .session. Retry with .mesh envoy dismiss --all --silent.",
                "Dismissed 0; /mesh envoy questions shows what is still open; 1 stay pending: .session. Retry with /mesh envoy dismiss --all --silent.",
            ),
            (
                answered_line(".vault"),
                "Answered .vault.",
                "Answered .vault.",
            ),
            (
                reply_sent_line(
                    "abcdef0123456789",
                    DESTINATION,
                    ".bob / .review",
                    ".vault",
                    "via direct",
                ),
                "Sent abcdef01 to .bob / .review (1a2b3c4d) as a reply to .vault (via direct).",
                "Sent abcdef01 to .bob / .review (1a2b3c4d) as a reply to .vault (via direct).",
            ),
            {
                let now = SystemTime::now();
                let held = SendOutcome {
                    id: "abcdef0123456789".to_string(),
                    via: PeerVia::StoreAndForward,
                    departed: Some(crate::mesh::message::Departure::Left(
                        now - Duration::from_secs(3 * 3600),
                    )),
                };
                (
                    own_reply_sent_line(&held, DESTINATION, ".bob / .review", ".vault", now),
                    "Sent abcdef01 to .bob / .review (1a2b3c4d) as a reply to .vault (through a mailbox server). .bob / .review left 3h ago; held at the mailbox server, delivered to the session that asked when it syncs. .mesh people list shows when it is seen again.",
                    "Sent abcdef01 to .bob / .review (1a2b3c4d) as a reply to .vault (through a mailbox server). .bob / .review left 3h ago; held at the mailbox server, delivered to the session that asked when it syncs. /mesh people list shows when it is seen again.",
                )
            },
        ]
    }

    #[test]
    fn under_dot_each_line_reads_as_it_did() {
        for (text, dot, _) in lines() {
            assert_eq!(text.plain(), dot);
            assert_eq!(text.render(CommandPrefix::Dot), dot);
        }
    }

    #[test]
    fn under_slash_each_line_keeps_the_peer_text_and_slashes_its_hints() {
        for (text, _, slash) in lines() {
            assert_eq!(text.render(CommandPrefix::Slash), slash);
        }
    }
}

#[cfg(test)]
mod sync_ask_line_tests {
    use super::*;

    #[test]
    fn a_deferral_after_an_ask_says_so_and_what_to_run() {
        let report = FetchReport {
            node: "deadbeefdeadbeefdeadbeefdeadbeef".to_string(),
            listed: 1,
            wanted: 1,
            received: 1,
            delivered: 0,
            presence: 0,
            duplicates: 0,
            discarded: 0,
            deferred: 1,
            deferred_after_ask: 1,
            acknowledged: 0,
            left_for_session: 0,
        };
        assert_eq!(
            render_sync(&report),
            "Fetched from mailbox server deadbeef: 1 listed, 1 wanted, 1 received, 0 delivered, 0 duplicates, 0 discarded, 1 deferred: the sender is not known yet; asked the mesh to look for it; the next sync delivers it once the sender is seen, or run .mesh messaging sync in a minute.\n`.mesh messaging help` says what the sync counts mean."
        );
    }

    #[test]
    fn a_partial_ask_gives_the_count_and_picks_the_pronoun_by_it() {
        let mut report = FetchReport {
            node: "deadbeefdeadbeefdeadbeefdeadbeef".to_string(),
            listed: 3,
            wanted: 3,
            received: 3,
            delivered: 0,
            presence: 0,
            duplicates: 0,
            discarded: 0,
            deferred: 3,
            deferred_after_ask: 1,
            acknowledged: 0,
            left_for_session: 0,
        };
        assert_eq!(
            render_sync(&report),
            "Fetched from mailbox server deadbeef: 3 listed, 3 wanted, 3 received, 0 delivered, 0 duplicates, 0 discarded, 3 deferred: for 1 of 3, the sender is not known yet; asked the mesh to look for it; the next sync delivers it once the sender is seen, or run .mesh messaging sync in a minute.\n`.mesh messaging help` says what the sync counts mean."
        );
        report.deferred_after_ask = 3;
        assert_eq!(
            render_sync(&report),
            "Fetched from mailbox server deadbeef: 3 listed, 3 wanted, 3 received, 0 delivered, 0 duplicates, 0 discarded, 3 deferred: the sender is not known yet; asked the mesh to look for it; the next sync delivers them once the senders are seen, or run .mesh messaging sync in a minute.\n`.mesh messaging help` says what the sync counts mean."
        );
    }

    /// Replies left on the node for the session that asked are counted on their own, on
    /// the sync that read them and on the later ones that did not ask for them again.
    #[test]
    fn replies_left_for_another_session_are_counted_apart() {
        let report = FetchReport {
            node: "deadbeefdeadbeefdeadbeefdeadbeef".to_string(),
            listed: 2,
            wanted: 2,
            received: 2,
            delivered: 1,
            presence: 0,
            duplicates: 0,
            discarded: 0,
            deferred: 0,
            deferred_after_ask: 0,
            acknowledged: 1,
            left_for_session: 1,
        };
        assert_eq!(
            render_sync(&report),
            "Fetched from mailbox server deadbeef: 2 listed, 2 wanted, 2 received, 1 delivered, 0 duplicates, 0 discarded, 0 deferred. 1 left on the mailbox server for another of your sessions.\n`.mesh messaging help` says what the sync counts mean."
        );
        let not_asked_again = FetchReport {
            wanted: 0,
            received: 0,
            delivered: 0,
            acknowledged: 0,
            ..report.clone()
        };
        assert_eq!(
            render_sync(&not_asked_again),
            "Nothing new held for you at mailbox server deadbeef: 2 listed, 1 already processed, 1 left on the mailbox server for another of your sessions."
        );
        let only_left = FetchReport {
            listed: 1,
            ..not_asked_again
        };
        assert_eq!(
            render_sync(&only_left),
            "Nothing new held for you at mailbox server deadbeef: 1 listed, 1 left on the mailbox server for another of your sessions."
        );
        let none_served = FetchReport {
            listed: 3,
            wanted: 2,
            ..only_left
        };
        assert_eq!(
            render_sync(&none_served),
            "Mailbox server deadbeef lists 3 messages for you and 2 were asked for, but none were served; run .mesh messaging sync again or check its logs. 1 left on the mailbox server for another of your sessions."
        );
    }

    #[test]
    fn a_fetched_farewell_is_counted_as_presence_after_delivered() {
        let report = FetchReport {
            node: "deadbeefdeadbeefdeadbeefdeadbeef".to_string(),
            listed: 1,
            wanted: 1,
            received: 1,
            delivered: 0,
            presence: 1,
            duplicates: 0,
            discarded: 0,
            deferred: 0,
            deferred_after_ask: 0,
            acknowledged: 1,
            left_for_session: 0,
        };
        assert_eq!(
            render_sync(&report),
            "Fetched from mailbox server deadbeef: 1 listed, 1 wanted, 1 received, 0 delivered, 1 presence, 0 duplicates, 0 discarded, 0 deferred.\n`.mesh messaging help` says what the sync counts mean."
        );
    }
}

#[cfg(test)]
mod broadcast_row_tests {
    use super::*;
    use crate::mesh::decline::PeerDecline;
    use crate::mesh::message::RecipientReport;

    /// A refusal and a silence each get a row that names the session once, by the name
    /// the report uses with its short hash, and both count as refused in the tally line.
    #[test]
    fn refused_and_silent_rows_read_in_full_and_both_count_as_refused() {
        let destination = "ab".repeat(16);
        let own = "cd".repeat(16);
        let row = |outcome: RecipientOutcome| RecipientReport {
            destination: destination.clone(),
            display_name: None,
            outcome,
        };
        let outcome = BroadcastOutcome {
            id: "b1".repeat(16),
            recipients: vec![
                row(RecipientOutcome::NotTrustedByPeer(PeerDecline::refused(
                    &destination,
                    Some("Bea"),
                    own.clone(),
                ))),
                row(RecipientOutcome::NoAnswer(
                    PeerDecline::silent(&destination, own.clone()).named(Some("Bea")),
                )),
            ],
        };

        let text = render_broadcast(&outcome, |_| "Ann / laptop".to_string()).plain();

        assert_eq!(
            text,
            format!(
                "  Ann / laptop (abababab): refused the request: it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). (You do trust them.)\n  Ann / laptop (abababab): no answer: most likely it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session).\nBulletin b1b1b1b1: 0 delivered, 0 through a mailbox server, 0 unreachable, 2 refused."
            )
        );
    }

    /// A throttled peer and one whose wait ran out short of silence each get their own
    /// row and count, never unreachable or refused, and say nothing was stored.
    #[test]
    fn throttled_and_retry_rows_are_counted_apart_from_unreachable() {
        let row = |seed: &str, outcome: RecipientOutcome| RecipientReport {
            destination: seed.repeat(16),
            display_name: None,
            outcome,
        };
        let outcome = BroadcastOutcome {
            id: "b1".repeat(16),
            recipients: vec![
                row("aa", RecipientOutcome::Delivered),
                row(
                    "bb",
                    RecipientOutcome::Throttled {
                        reason: "bbbbbbbb refused it: busy. Try again in a minute.".to_string(),
                    },
                ),
                row(
                    "cc",
                    RecipientOutcome::RetryLater {
                        reason: "The message could not be sent: slow. Try again in a minute"
                            .to_string(),
                    },
                ),
            ],
        };

        let text = render_broadcast(&outcome, |destination| {
            format!("cdcdcdcd / {}", short(destination))
        })
        .plain();

        let expected = format!(
            "  cdcdcdcd / aaaaaaaa: delivered\n  cdcdcdcd / bbbbbbbb: throttled, not stored: refused it: busy. Try again in a minute.\n  cdcdcdcd / cccccccc: not stored: The message could not be sent: slow. Try again in a minute\nBulletin {}: 1 delivered, 0 through a mailbox server, 0 unreachable, 0 refused, 1 throttled, 1 to retry.",
            short(&"b1".repeat(16))
        );
        assert_eq!(text, expected);
    }

    /// An unreachable row whose reason opens on `Session <hash>` for that session drops
    /// those words, since the row already names it. A refused row keeps them, because its
    /// reason goes on with "and this Coyote" and needs its subject; a reason that opens
    /// on anything else, another session's hash included, reads as it stands.
    #[test]
    fn unreachable_rows_name_the_session_once_and_refused_rows_keep_their_subject() {
        let destination = "ab".repeat(16);
        let other = "ef".repeat(16);
        let row = |outcome: RecipientOutcome| RecipientReport {
            destination: destination.clone(),
            display_name: None,
            outcome,
        };
        let unknown = |destination: &str| SendError::UnknownDestination {
            destination: destination.to_string(),
            recently_seen: false,
        };
        let outcome = BroadcastOutcome {
            id: "b1".repeat(16),
            recipients: vec![
                row(RecipientOutcome::Unreachable {
                    reason: unknown(&destination).to_string(),
                }),
                row(RecipientOutcome::Refused {
                    reason: SendError::IncompatibleVersion {
                        destination: destination.clone(),
                        found: Some(9),
                        min: 1,
                        max: 2,
                    }
                    .to_string(),
                }),
                row(RecipientOutcome::Unreachable {
                    reason: unknown(&other).to_string(),
                }),
                row(RecipientOutcome::Unreachable {
                    reason: SendError::NoPropagationNode.to_string(),
                }),
            ],
        };

        let text = render_broadcast(&outcome, |_| "Ann / laptop".to_string()).plain();

        assert_eq!(
            text,
            "  Ann / laptop (abababab): unreachable: could not be reached: no answer came within 5 s while looking for it (a relay that restarted cannot reach it until it is seen again). It may be offline or on a network you cannot reach. Nothing was queued for it: you hold no key for that session yet, and a mailbox server can hold a message for it only once the session has been seen online, which brings its key. Try again after it is seen online; `.mesh people list` shows when it was last seen.\n  Ann / laptop (abababab): refused: Session abababababababababababababababab and this Coyote speak incompatible mesh protocol versions: version 9 was refused by the side that supports 1..=2. One of the two needs upgrading before they can talk; `.mesh people list` names which.\n  Ann / laptop (abababab): unreachable: Session efefefefefefefefefefefefefefefef could not be reached: no answer came within 5 s while looking for it (a relay that restarted cannot reach it until it is seen again). It may be offline or on a network you cannot reach. Nothing was queued for it: you hold no key for that session yet, and a mailbox server can hold a message for it only once the session has been seen online, which brings its key. Try again after it is seen online; `.mesh people list` shows when it was last seen.\n  Ann / laptop (abababab): unreachable: That session is unreachable and no mailbox server is known yet to hold the message for it. Run `.mesh people list` to list the sessions you have seen.\nBulletin b1b1b1b1: 0 delivered, 0 through a mailbox server, 3 unreachable, 1 refused."
        );
    }
}
