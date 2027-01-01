use super::*;
use crate::artifacts::{ArtifactId, Kind};
use crate::config::mesh_config::{DEFAULT_INLINE_MAX_BYTES, MAX_INLINE_FILE_TOTAL};
#[cfg(unix)]
use crate::mesh::announce::PATH_REQUEST_TIMEOUT;
use crate::mesh::decline::PeerDecline;
use crate::mesh::destination_address;
use crate::mesh::events::{MeshEvent, env_value};
use crate::mesh::hex_lower;
use crate::mesh::inbox::InboxStaging;
use crate::mesh::knock::{
    KNOCK_TYPE, KnockIntro, KnockSurface, RecordingSurface as KeyChangeSurface, knock_message,
};
use crate::mesh::limits::{PeerLimitConfig, PeerLimits, PeerRefusal, RefusalReason, RefusalWindow};
#[cfg(unix)]
use crate::mesh::node::MeshRuntime;
use crate::mesh::notify::{MESH_EVENTS_DROPPED_EVENT, MESH_NOTIFICATION_QUEUE_CAPACITY};
use crate::mesh::propagation::{
    OutboundMessage, PropagationError, build_signed_message, lxmf_delivery_hash,
};
use crate::mesh::propagation_fetch::{Delivery, HoldPolicy, InboundMessage, InboundSink};
use crate::mesh::request::{
    AdmittedRequest, Handler, MESSAGE_PATH, NAME_HASH_LEN, OriginName, PathHash, RefusalCode,
    Reply, RequestError, RequestId, short,
};
use crate::mesh::test_support::{TempDir, TrustList};
use crate::mesh::trust::TrustStore;
use crate::mesh::wire_extent::array_items;
use crate::supervisor::mailbox::{Envelope, EnvelopePayload};

use lxmf_core::constants::{
    DESTINATION_LENGTH, FIELD_CUSTOM_DATA, FIELD_CUSTOM_TYPE, SIGNATURE_LENGTH,
};
use lxmf_core::identity::PrivateIdentity as LxmfIdentity;
use parking_lot::Mutex;
use rmpv::Value;
use rns_transport::destination::link::LinkId;
use rns_transport::hash::AddressHash;
use rns_transport::identity::PrivateIdentity;
use rns_transport::rand_core::OsRng;
use sha2::{Digest, Sha256};
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

fn hash_of(seed: &str) -> String {
    let mut bytes = [0u8; 16];
    for (slot, byte) in bytes.iter_mut().zip(seed.bytes()) {
        *slot = byte;
    }
    hex_lower(&bytes)
}

fn raw(content: &str) -> RawPeerMessage {
    RawPeerMessage {
        source_identity: hash_of("identity"),
        source_destination: hash_of("instance"),
        destination: hash_of("me"),
        content: content.to_string(),
        message_id: "id-1".to_string(),
        ..RawPeerMessage::fixture()
    }
}

fn inbound(
    fields: Option<Value>,
    title: Option<Vec<u8>>,
    content: Option<Vec<u8>>,
    source: &str,
) -> InboundMessage {
    InboundMessage {
        transient_id: [1u8; 32],
        message_id: [2u8; 32],
        source_identity_hash: source.to_string(),
        source_delivery_hash: hash_of("delivery"),
        timestamp: 1_700_000_000.0,
        title,
        content,
        fields,
        raw_fields: None,
        stamp_value: None,
    }
}

fn outbound(kind: PeerKind, content: &str) -> OutboundPeer {
    OutboundPeer::new(kind, content, None, None, None).unwrap()
}

fn round_trip(value: &Value) -> Value {
    let mut packed = Vec::new();
    rmpv::encode::write_value(&mut packed, value).unwrap();
    rmpv::decode::read_value(&mut Cursor::new(packed)).unwrap()
}

#[test]
fn new_keeps_every_raw_fixture_value_so_fixture_matches_new_of_raw_fixture() {
    let raw = RawPeerMessage::fixture();
    let msg = PeerMessage::fixture();
    assert_eq!(PeerMessage::new(RawPeerMessage::fixture()), msg);
    assert_eq!(msg.source_identity, raw.source_identity);
    assert_eq!(msg.source_destination, raw.source_destination);
    assert_eq!(msg.destination, raw.destination);
    assert_eq!(msg.title, raw.title);
    assert_eq!(msg.content, raw.content);
    assert_eq!(msg.fields, raw.fields);
    assert_eq!(msg.timestamp, raw.timestamp);
    assert_eq!(msg.message_id, raw.message_id);
    assert_eq!(msg.in_reply_to, raw.in_reply_to);
    assert_eq!(msg.kind, raw.kind);
    assert_eq!(msg.via, raw.via);
    assert_eq!(msg.thread, raw.thread);
    assert_eq!(msg.disposition, raw.disposition);
    assert_eq!(msg.retry_after, raw.retry_after);
    assert!(raw.parts.is_empty());
    assert!(msg.parts.is_empty());
    assert_eq!(msg.dropped_parts, 0);
}

#[test]
fn peer_message_new_caps_and_sanitises_every_peer_string() {
    let deep = (0..PEER_FIELDS_MAX_DEPTH + 1).fold(
        serde_json::json!(1),
        |inner, _| serde_json::json!({ "n": inner }),
    );
    let message = PeerMessage::new(RawPeerMessage {
        title: Some(format!(
            "\u{1b}[31mT\u{1b}[0m{}",
            "t".repeat(PEER_TITLE_MAX_CHARS)
        )),
        content: format!("hi\u{202E}\r\nthere{}", "x".repeat(PEER_CONTENT_MAX_CHARS)),
        fields: Some(deep.clone()),
        message_id: format!("\u{1b}[2J{}", "i".repeat(PEER_ID_MAX_CHARS + 5)),
        in_reply_to: Some("\u{7}".to_string()),
        ..raw("")
    });

    assert_eq!(
        message.title.as_deref().unwrap().chars().count(),
        PEER_TITLE_MAX_CHARS
    );
    assert!(message.title.as_deref().unwrap().starts_with("Tttt"));
    assert!(
        message.content.starts_with("hi  there"),
        "{:?}",
        message.content
    );
    assert_eq!(message.content.chars().count(), PEER_CONTENT_MAX_CHARS);
    assert!(!message.content.contains('\u{202E}'));
    assert_eq!(message.message_id, "i".repeat(PEER_ID_MAX_CHARS));
    assert_eq!(
        message.in_reply_to, None,
        "an id that cleans to nothing is none"
    );
    assert_eq!(
        message.fields, None,
        "too deep is dropped, the message kept"
    );

    let large = serde_json::json!({ "blob": "b".repeat(PEER_FIELDS_MAX_BYTES) });
    assert_eq!(
        PeerMessage::new(RawPeerMessage {
            fields: Some(large),
            ..raw("x")
        })
        .fields,
        None
    );

    let hostile = serde_json::json!({
        "k\u{1b}[1mkey": ["\u{1b}[31mred\u{1b}[0m", { "n": "a\u{200B}b" }],
        "": 7,
        "ok": true,
    });
    let cleaned = PeerMessage::new(RawPeerMessage {
        fields: Some(hostile),
        ..raw("x")
    })
    .fields
    .unwrap();
    assert_eq!(
        cleaned,
        serde_json::json!({ "kkey": ["red", { "n": "ab" }], "": 7, "ok": true })
    );

    let at_depth = (0..PEER_FIELDS_MAX_DEPTH - 1).fold(
        serde_json::json!("leaf"),
        |inner, _| serde_json::json!({ "n": inner }),
    );
    assert!(
        PeerMessage::new(RawPeerMessage {
            fields: Some(at_depth.clone()),
            ..raw("x")
        })
        .fields
        .is_some()
    );

    let blank = PeerMessage::new(raw("  \u{1b}[2J \n"));
    assert_eq!(blank.content, "");
    assert_eq!(
        blank.summary_line(None).plain(),
        format!("{} says: (no text)", &hash_of("instance")[..8])
    );

    for bad_clock in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let message = PeerMessage::new(RawPeerMessage {
            timestamp: bad_clock,
            ..raw("x")
        });
        assert_eq!(message.timestamp, 0.0, "{bad_clock}");
    }
}

#[test]
fn summary_line_names_the_peer_and_keeps_to_one_capped_line() {
    let message = PeerMessage::new(RawPeerMessage {
        kind: PeerKind::Ask,
        content: format!("first line\nsecond {}", "w".repeat(PEER_LINE_MAX_CHARS)),
        ..raw("")
    });
    let line = message.summary_line(Some("Bea\u{1b}[2Jtrice")).plain();
    assert_eq!(
        line, "Beatrice asks: first line second... (full text: .mesh messaging inbox)",
        "the run of w's does not fit beside the first words, so the cut lands after them"
    );

    for (kind, verb) in [
        (PeerKind::Message, "says"),
        (PeerKind::Reply, "replies"),
        (PeerKind::Bulletin, "announces"),
    ] {
        let message = PeerMessage::new(RawPeerMessage { kind, ..raw("yo") });
        assert_eq!(
            message.summary_line(Some("  ")).plain(),
            format!("{} {verb}: yo", &hash_of("instance")[..8])
        );
    }
    let titled = PeerMessage::new(RawPeerMessage {
        title: Some("Subject".into()),
        ..raw("")
    });
    assert_eq!(
        titled.summary_line(None).plain(),
        format!("{} says: Subject", &hash_of("instance")[..8])
    );
}

#[test]
fn summary_line_points_at_the_inbox_only_when_the_words_were_cut() {
    // Eleven-letter words: character 160 falls inside the fourteenth word, so a cut
    // on the budget alone and a cut on the last word boundary differ.
    let long = (0..30)
        .map(|i| format!("word{i:07}"))
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(long.chars().count(), 359);
    assert_eq!(long.chars().nth(PEER_LINE_MAX_CHARS), Some('0'));
    let message = PeerMessage::new(RawPeerMessage {
        content: long,
        ..raw("")
    });
    let line = message.summary_line(Some("Bea")).plain();
    assert!(
        line.ends_with("... (full text: .mesh messaging inbox)"),
        "{line}"
    );
    let words = line
        .strip_prefix("Bea says: ")
        .and_then(|rest| rest.strip_suffix("... (full text: .mesh messaging inbox)"))
        .unwrap();
    let kept = (0..13)
        .map(|i| format!("word{i:07}"))
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(kept.chars().count(), 155);
    assert_eq!(words, kept);
    assert!(words.chars().count() < PEER_LINE_MAX_CHARS, "{words}");
    assert!(words.ends_with(char::is_alphanumeric), "{words}");

    let exact = (0..32)
        .map(|i| format!("w{i:03}"))
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(exact.chars().count(), PEER_LINE_MAX_CHARS - 1);
    let message = PeerMessage::new(RawPeerMessage {
        content: format!("{exact}x"),
        ..raw("")
    });
    let line = message.summary_line(Some("Bea")).plain();
    assert_eq!(line, format!("Bea says: {exact}x"));
    assert!(!line.contains("..."));
}

#[test]
fn a_cut_summary_line_carries_the_whole_words_and_no_pointer_in_full() {
    use crate::config::CommandPrefix;
    use crate::mesh::notify::{Notification, Source};

    let long = (0..30)
        .map(|i| format!("word{i:07}"))
        .collect::<Vec<_>>()
        .join(" ");
    let message = PeerMessage::new(RawPeerMessage {
        content: format!("{long}\u{1b}[2J"),
        ..raw("")
    });
    let text = message.summary_line_with_tail(Some("Bea"), " is in the inbox");
    assert!(
        text.plain()
            .ends_with("... is in the inbox (full text: .mesh messaging inbox)"),
        "{}",
        text.plain()
    );
    let rendered = Notification::new(Source::Message, text).render();
    assert_eq!(
        rendered.render_full_lines(CommandPrefix::Dot),
        [format!("[mesh:message] Bea says: {long} is in the inbox")]
    );
}

/// A message with no content shows its title; admission already holds a title to
/// `PEER_TITLE_MAX_CHARS`, under the line budget, so a title-only line is never cut
/// and never carries the pointer. A content cut whose last kept word ends in
/// punctuation keeps that punctuation before the marker, and the blanks before the
/// word that did not fit (spaces, a tab) all go, so the kept text never ends on one.
#[test]
fn summary_line_keeps_a_title_only_line_whole_and_cuts_content_after_punctuation() {
    let long_title = (0..60)
        .map(|i| format!("t{i:03}"))
        .collect::<Vec<_>>()
        .join(" ");
    let message = PeerMessage::new(RawPeerMessage {
        title: Some(long_title),
        ..raw("")
    });
    const _: () = assert!(PEER_TITLE_MAX_CHARS < PEER_LINE_MAX_CHARS);
    let kept = (0..24)
        .map(|i| format!("t{i:03}"))
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(kept.chars().count(), PEER_TITLE_MAX_CHARS - 1);
    let line = message.summary_line(None).plain();
    assert_eq!(line, format!("{} says: {kept}", &hash_of("instance")[..8]));
    assert!(!line.contains("..."), "{line}");

    let short_title = PeerMessage::new(RawPeerMessage {
        title: Some("short title".to_string()),
        ..raw("")
    });
    assert_eq!(
        short_title.summary_line(Some("Bea")).plain(),
        "Bea says: short title"
    );

    // 150 characters, then a comma, then three spaces and a tab, then a word that
    // straddles the budget: the cut keeps the comma and drops every blank before
    // `...`, and none of the word that did not fit survives.
    let punctuated = format!("{}, \t  {}", "p".repeat(150), "q".repeat(20));
    assert_eq!(punctuated.chars().nth(160), Some('q'));
    let message = PeerMessage::new(RawPeerMessage {
        content: punctuated,
        ..raw("")
    });
    let line = message.summary_line(Some("Bea")).plain();
    assert_eq!(
        line,
        format!(
            "Bea says: {},... (full text: .mesh messaging inbox)",
            "p".repeat(150)
        )
    );
}

mod summary_prefix_tests {
    use super::*;
    use crate::config::CommandPrefix;

    #[test]
    fn the_peers_name_and_words_keep_their_dots_while_the_pointer_slashes() {
        let message = PeerMessage::new(RawPeerMessage {
            content: format!(".session list {}", "w".repeat(PEER_LINE_MAX_CHARS)),
            ..raw("")
        });
        let line = message
            .summary_line_with_tail(Some(".info"), "; run .mesh messaging send")
            .render(CommandPrefix::Slash);
        assert!(line.starts_with(".info says: .session list"), "{line}");
        assert!(
            line.ends_with("...; run /mesh messaging send (full text: /mesh messaging inbox)"),
            "{line}"
        );
    }
}

mod sentence_cut_tests {
    use super::*;

    #[test]
    fn the_full_text_pointer_follows_a_cut_that_lands_after_a_sentence() {
        let sentence = format!("{}.", "p".repeat(150));
        let message = PeerMessage::new(RawPeerMessage {
            content: format!("{sentence} {}", "q".repeat(20)),
            ..raw("")
        });
        assert_eq!(
            message.summary_line(Some("Bea")).plain(),
            format!(
                "Bea says: {}... (full text: .mesh messaging inbox)",
                "p".repeat(150)
            )
        );
    }
}

mod throttle_wording_tests {
    use super::*;

    #[test]
    fn a_throttled_message_names_the_peer_and_says_to_try_again_in_a_minute() {
        let destination = hash_of("busy peer");
        assert_eq!(
            SendError::Throttled {
                destination: destination.clone(),
            }
            .to_string(),
            format!(
                "{} refused it: it is already answering a message from you (one at a time per user). Try again in a minute.",
                &destination[..8]
            )
        );
    }
}

#[test]
fn outbound_refuses_over_long_text_and_bad_fields_and_mints_an_id() {
    let err = OutboundPeer::new(
        PeerKind::Message,
        &"x".repeat(PEER_CONTENT_MAX_CHARS + 1),
        None,
        None,
        None,
    )
    .unwrap_err();
    assert_eq!(
        err,
        SendError::ContentTooLong {
            chars: PEER_CONTENT_MAX_CHARS + 1,
            max: PEER_CONTENT_MAX_CHARS
        }
    );
    assert_eq!(
        err.to_string(),
        format!(
            "The message is {} characters, above the {PEER_CONTENT_MAX_CHARS}-character limit; shorten it and send it again",
            PEER_CONTENT_MAX_CHARS + 1
        )
    );
    let err = OutboundPeer::new(
        PeerKind::Message,
        "hi",
        Some(&"t".repeat(PEER_TITLE_MAX_CHARS + 1)),
        None,
        None,
    )
    .unwrap_err();
    assert_eq!(
        err,
        SendError::TitleTooLong {
            chars: PEER_TITLE_MAX_CHARS + 1,
            max: PEER_TITLE_MAX_CHARS
        }
    );
    assert_eq!(
        err.to_string(),
        format!(
            "The title is {} characters, above the {PEER_TITLE_MAX_CHARS}-character limit; shorten it and send it again",
            PEER_TITLE_MAX_CHARS + 1
        )
    );
    let too_large = serde_json::json!({ "blob": "b".repeat(PEER_FIELDS_MAX_BYTES) });
    let size_tail = format!(
        " (at most {PEER_FIELDS_MAX_DEPTH} levels deep and {PEER_FIELDS_MAX_BYTES} bytes serialised); trim the fields and send it again"
    );
    let err = OutboundPeer::new(PeerKind::Message, "hi", None, None, Some(too_large)).unwrap_err();
    assert!(matches!(err, SendError::InvalidFields(_)));
    assert_eq!(
        err.to_string(),
        format!(
            "The message fields were refused: the fields are too large once serialised{size_tail}"
        )
    );
    let mut too_deep = serde_json::json!(1);
    for _ in 0..=PEER_FIELDS_MAX_DEPTH {
        too_deep = serde_json::json!([too_deep]);
    }
    let err = OutboundPeer::new(PeerKind::Message, "hi", None, None, Some(too_deep)).unwrap_err();
    assert_eq!(
        err.to_string(),
        format!("The message fields were refused: the fields nest too deeply{size_tail}")
    );
    // The id rules are not size rules: their next step names where the id is shown,
    // and the size tail stays off them.
    let err = OutboundPeer::new(
        PeerKind::Reply,
        "hi",
        None,
        Some(&"i".repeat(PEER_ID_MAX_CHARS + 1)),
        None,
    )
    .unwrap_err();
    assert!(matches!(err, SendError::InvalidFields(_)));
    assert_eq!(
        err.to_string(),
        "The message fields were refused: in_reply_to is not a message id; pass the id exactly as `.mesh messaging inbox` or mesh__check_inbox shows it"
    );
    assert_eq!(
        OutboundPeer::new(PeerKind::Message, "hi", None, None, None)
            .unwrap()
            .with_thread(Some("not a wire id".to_string()))
            .unwrap_err()
            .to_string(),
        "The message fields were refused: thread is not a message id; pass the id exactly as `.mesh messaging inbox` or mesh__check_inbox shows it"
    );
    // A reason that carries its own next step (the tool's kind refusals do) gets no
    // second one appended.
    assert_eq!(
        SendError::InvalidFields("kind must be one of two words; omit it").to_string(),
        "The message fields were refused: kind must be one of two words; omit it"
    );
    assert_eq!(
        SendError::InvalidParts("too many parts").to_string(),
        format!(
            "The message parts were refused: too many parts (at most {MAX_PARTS} parts, {MAX_PARTS_BYTES} bytes encoded, {MAX_INLINE_FILE_TOTAL} inline file bytes); fix the part and send it again"
        )
    );
    // The propagation tail is the inner failure's: a retry only where a retry can help.
    let stored = |err: PropagationError| {
        let text = SendError::Propagation(err.clone()).to_string();
        let head =
            format!("That session is unreachable and the message could not be stored: {err}. ");
        text.strip_prefix(&head)
            .unwrap_or_else(|| panic!("{text:?} does not start with {head:?}"))
            .to_string()
    };
    let retry = "Try again in a minute; `.mesh people list` shows when that session was last seen";
    assert_eq!(stored(PropagationError::TransferFailed), retry);
    assert_eq!(stored(PropagationError::VerdictLost { skipped: 3 }), retry);
    assert_eq!(
        stored(PropagationError::Link(RequestError::LinkClosed)),
        retry
    );
    assert_eq!(
        stored(PropagationError::RejectedByNode(RefusalCode::Throttled)),
        retry
    );
    assert_eq!(
        stored(PropagationError::Oversize { len: 9, max: 8 }),
        "The limit is the mailbox server's; shorten the message or send fewer parts so the envelope fits, then send it again"
    );
    assert_eq!(
        stored(PropagationError::StampCostAboveCeiling { cost: 30, max: 26 }),
        "This Coyote mines no stamp above that ceiling; send it once that session is seen again (`.mesh people list`), when it goes over a direct connection and needs no stamp"
    );
    assert_eq!(
        stored(PropagationError::Encode("no key".into())),
        "The message could not be packed by this Coyote, so the mailbox server never saw it; report it"
    );
    assert_eq!(
        stored(PropagationError::RejectedByNode(RefusalCode::InvalidStamp)),
        "The mailbox server refused the stamp; sending it again mines a fresh one"
    );
    assert_eq!(
        stored(PropagationError::RejectedByNode(RefusalCode::InvalidData)),
        "The mailbox server could not read the envelope, so sending it again meets the same answer; report it"
    );
    assert_eq!(
        stored(PropagationError::Link(RequestError::Oversize {
            len: 9,
            max: 8
        })),
        "Shorten the message or send fewer parts so the frame fits the limit, then send it again"
    );
    assert_eq!(
        stored(PropagationError::Link(RequestError::UnsupportedVersion {
            found: Some(9),
            min: 1,
            max: 2
        })),
        "One of the two needs upgrading before they can talk; `.mesh people list` names which"
    );
    assert_eq!(
        stored(PropagationError::Link(RequestError::Refused(
            RefusalCode::NoAccess
        ))),
        "Try again when another mailbox server is seen; `.mesh people list` lists them"
    );
    assert_eq!(
        stored(PropagationError::RejectedByNode(RefusalCode::NoIdentity)),
        "Try again when another mailbox server is seen; `.mesh people list` lists them"
    );
    // This node stopping, or the user cancelling, is not the node being out of reach:
    // neither names a wait, and `.mesh peers` itself refuses on a stopped node.
    assert_eq!(
        stored(PropagationError::Link(RequestError::Shutdown)),
        "This session left the mesh before the message was stored; run `.mesh on`, then send it again"
    );
    assert_eq!(
        stored(PropagationError::Cancelled),
        "Cancelled before the mailbox server confirmed it, so it may have been stored anyway; send it again only if a second copy is acceptable"
    );
    assert_eq!(
        SendError::NotAcknowledged.to_string(),
        format!(
            "That session answered but did not acknowledge the message; it may be running an older Coyote that serves nothing at {MESSAGE_PATH}; ask that session's user to upgrade, then send it again"
        )
    );
    // The link-side tail is the request error's, and the refusal tail the code's.
    assert_eq!(
        SendError::Direct(RequestError::Oversize { len: 9, max: 8 }).to_string(),
        "The message could not be sent: The mesh request payload is 9 bytes, above the 8-byte limit. Shorten the message or send fewer parts so the frame fits the limit, then send it again"
    );
    assert_eq!(
        SendError::Direct(RequestError::Decode("short frame".into())).to_string(),
        "The message could not be sent: Malformed mesh request frame: short frame. That session answered in a form this Coyote could not read; it may run a different Coyote"
    );
    assert_eq!(
        SendError::Direct(RequestError::Send("no interface".into())).to_string(),
        "The message could not be sent: The mesh transport could not send: no interface. Try again; if it repeats, report it"
    );
    assert_eq!(
        SendError::Refused(RefusalCode::NotFound).to_string(),
        "That session refused the message: not found (0xfd). That session has nothing under that name; check it and try again"
    );
    assert_eq!(
        SendError::Refused(RefusalCode::InvalidData).to_string(),
        "That session refused the message: invalid data (0xf4). That session could not read what was sent, so sending it again meets the same answer; report it"
    );

    let cleaned_under_cap = format!(
        "{}{}",
        "\u{200B}".repeat(50),
        "y".repeat(PEER_CONTENT_MAX_CHARS)
    );
    let message = OutboundPeer::new(
        PeerKind::Ask,
        &cleaned_under_cap,
        Some(" \u{1b}[1mTitle\u{1b}[0m "),
        Some(" reply-to "),
        Some(serde_json::json!({ "k": "v\u{1b}[0m" })),
    )
    .unwrap();
    assert_eq!(message.content, "y".repeat(PEER_CONTENT_MAX_CHARS));
    assert_eq!(message.title.as_deref(), Some("Title"));
    assert_eq!(message.in_reply_to.as_deref(), Some("reply-to"));
    assert_eq!(message.fields, Some(serde_json::json!({ "k": "v" })));
    assert_eq!(message.id.len(), 32);
    assert!(message.id.chars().all(|c| c.is_ascii_hexdigit()));
    assert_ne!(message.id, outbound(PeerKind::Ask, "again").id);
    assert_eq!(
        OutboundPeer::new(PeerKind::Message, "x", Some("  "), None, None)
            .unwrap()
            .title,
        None
    );
}

#[test]
fn request_body_round_trips_and_rejects_malformed() {
    let message = OutboundPeer::new(
        PeerKind::Reply,
        "the answer",
        Some("Re: question"),
        Some("q-1"),
        Some(serde_json::json!({ "n": 1, "list": [true, null, 2.5, "s"], "neg": -3 })),
    )
    .unwrap();
    let body = round_trip(&to_request_body(&message, 1_700_000_000.5));
    let decoded = from_request_body(&body).unwrap();
    assert_eq!(
        decoded,
        PeerBody {
            kind: PeerKind::Reply,
            id: message.id.clone(),
            in_reply_to: Some("q-1".into()),
            title: Some("Re: question".into()),
            content: "the answer".into(),
            content_lossy: false,
            fields: message.fields.clone(),
            timestamp: Some(1_700_000_000.5),
            thread: None,
            disposition: Some(Disposition::Answered),
            retry_after: None,
            parts: Vec::new(),
            dropped_parts: 0,
        }
    );
    let bare = from_request_body(&to_request_body(
        &outbound(PeerKind::Bulletin, "all hands"),
        1.0,
    ))
    .unwrap();
    assert_eq!(bare.in_reply_to, None);
    assert_eq!(bare.title, None);
    assert_eq!(bare.fields, None);

    fn good(edit: impl FnOnce(&mut Vec<(Value, Value)>)) -> Value {
        let Value::Map(mut entries) = to_request_body(&outbound(PeerKind::Message, "hi"), 1.0)
        else {
            unreachable!()
        };
        edit(&mut entries);
        Value::Map(entries)
    }
    fn set(entries: &mut Vec<(Value, Value)>, key: &str, value: Value) {
        entries.retain(|(k, _)| k.as_str() != Some(key));
        entries.push((Value::from(key), value));
    }
    fn drop_key(entries: &mut Vec<(Value, Value)>, key: &str) {
        entries.retain(|(k, _)| k.as_str() != Some(key));
    }
    for (what, body, why) in [
        ("not a map", Value::from("ping"), "the body is not a map"),
        ("nil", Value::Nil, "the body is not a map"),
        (
            "no v",
            good(|e| drop_key(e, "v")),
            "v is missing or not the supported version",
        ),
        (
            "wrong v",
            good(|e| set(e, "v", Value::from(2))),
            "v is missing or not the supported version",
        ),
        (
            "bad kind",
            good(|e| set(e, "kind", Value::from("shout"))),
            "kind is missing or unknown",
        ),
        (
            "no id",
            good(|e| drop_key(e, "id")),
            "id is missing, blank, too long or outside the id alphabet",
        ),
        (
            "blank id",
            good(|e| set(e, "id", Value::from(""))),
            "id is missing, blank, too long or outside the id alphabet",
        ),
        (
            "long id",
            good(|e| set(e, "id", Value::from("i".repeat(PEER_ID_MAX_CHARS + 1)))),
            "id is missing, blank, too long or outside the id alphabet",
        ),
        (
            "id with a space",
            good(|e| set(e, "id", Value::from("two words"))),
            "id is missing, blank, too long or outside the id alphabet",
        ),
        (
            "id with a quote",
            good(|e| set(e, "id", Value::from("q\"1"))),
            "id is missing, blank, too long or outside the id alphabet",
        ),
        (
            "non-ASCII id",
            good(|e| set(e, "id", Value::from("idé"))),
            "id is missing, blank, too long or outside the id alphabet",
        ),
        (
            "long in_reply_to",
            good(|e| {
                set(
                    e,
                    "in_reply_to",
                    Value::from("i".repeat(PEER_ID_MAX_CHARS + 1)),
                )
            }),
            "in_reply_to is not a message id",
        ),
        (
            "in_reply_to with a space",
            good(|e| set(e, "in_reply_to", Value::from("q 1"))),
            "in_reply_to is not a message id",
        ),
        (
            "reply without in_reply_to",
            good(|e| set(e, "kind", Value::from("reply"))),
            REPLY_WITHOUT_IN_REPLY_TO,
        ),
        (
            "long title",
            good(|e| {
                set(
                    e,
                    "title",
                    Value::from("t".repeat(PEER_TITLE_MAX_CHARS + 1)),
                )
            }),
            "title is not text or is too long",
        ),
        (
            "no content",
            good(|e| drop_key(e, "content")),
            "content is missing, not text or too long",
        ),
        (
            "long content",
            good(|e| {
                set(
                    e,
                    "content",
                    Value::from("c".repeat(PEER_CONTENT_MAX_CHARS + 1)),
                )
            }),
            "content is missing, not text or too long",
        ),
        (
            "fields not a map",
            good(|e| set(e, "fields", Value::from(3))),
            "fields is not a map",
        ),
    ] {
        assert_eq!(from_request_body(&body), Err(why), "{what}");
    }

    assert_eq!(
        from_request_body(&good(|_| {})).map(|body| body.in_reply_to),
        Ok(None),
        "a message may omit in_reply_to"
    );
    assert_eq!(
        from_request_body(&good(|e| {
            set(e, "kind", Value::from("reply"));
            set(e, "in_reply_to", Value::from("q-1"))
        }))
        .map(|body| body.in_reply_to),
        Ok(Some("q-1".into())),
        "a reply naming its question decodes"
    );
    assert_eq!(
        from_request_body(&good(|e| {
            set(e, "kind", Value::from("bulletin"));
            set(e, "in_reply_to", Value::from("q-1"))
        }))
        .map(|body| (body.kind, body.in_reply_to)),
        Ok((PeerKind::Bulletin, None)),
        "a bulletin's in_reply_to reads as absent"
    );
    assert_eq!(
        from_request_body(&good(|e| {
            set(e, "kind", Value::from("bulletin"));
            set(e, "in_reply_to", Value::from(7))
        })),
        Err("in_reply_to is not a message id"),
        "a bulletin's in_reply_to is still judged before it is dropped"
    );

    for (what, body) in [
        ("no ts", good(|e| drop_key(e, "ts"))),
        ("nil ts", good(|e| set(e, "ts", Value::Nil))),
        ("text ts", good(|e| set(e, "ts", Value::from("1.5")))),
        ("nan ts", good(|e| set(e, "ts", Value::F64(f64::NAN)))),
    ] {
        assert_eq!(
            from_request_body(&body).map(|body| body.timestamp),
            Ok(None),
            "{what} reads as absent"
        );
    }

    let binary_text = good(|e| {
        set(e, "id", Value::Binary(b"bin-id".to_vec()));
        set(e, "kind", Value::Binary(b"bulletin".to_vec()));
        set(e, "content", Value::Binary(vec![0xff, b'h', b'i']));
        set(e, "ts", Value::from(1_700_000_000u64));
    });
    assert_eq!(
        from_request_body(&binary_text).map(|body| body.id),
        Err("kind is missing or unknown"),
        "a bin is not text, so the kind is refused first"
    );

    let unknown_key = good(|e| e.push((Value::from("unknown"), Value::from(1))));
    assert_eq!(
        from_request_body(&unknown_key).map(|body| body.content),
        Ok("hi".to_string()),
        "an unknown key is ignored"
    );

    let deep = (0..PEER_FIELDS_MAX_DEPTH + 1).fold(Value::from(1), |inner, _| {
        Value::Map(vec![(Value::from("n"), inner)])
    });
    let decoded = from_request_body(&good(|e| set(e, "fields", deep.clone()))).unwrap();
    assert_eq!(
        decoded.fields, None,
        "fields too deep are dropped, the message kept"
    );
    let odd = good(|e| {
        set(
            e,
            "fields",
            Value::Map(vec![
                (Value::from(7), Value::Binary(vec![0xab, 0xcd])),
                (Value::from("f"), Value::F32(1.5)),
                (Value::from("nil"), Value::Nil),
            ]),
        )
    });
    assert_eq!(
        from_request_body(&odd).unwrap().fields,
        Some(serde_json::json!({ "7": "abcd", "f": 1.5, "nil": null }))
    );
}

#[test]
fn a_wire_id_is_our_uuid_or_another_short_ascii_token_and_nothing_else() {
    let minted = OutboundPeer::new(PeerKind::Message, "hi", None, None, None)
        .unwrap()
        .id;
    assert_eq!(minted.len(), 32);
    for id in [
        minted.as_str(),
        "Abc-1.2:x",
        "a",
        &"z".repeat(PEER_ID_MAX_CHARS),
    ] {
        assert!(is_wire_id(id), "{id:?}");
    }
    for id in [
        "",
        " ",
        "two words",
        "q\"1",
        "q'1",
        "idé",
        "id\u{1b}[2J",
        "a/b",
        "{}",
        &"z".repeat(PEER_ID_MAX_CHARS + 1),
    ] {
        assert!(!is_wire_id(id), "{id:?}");
    }
    assert!(matches!(
        OutboundPeer::new(PeerKind::Reply, "hi", None, Some("q 1"), None).unwrap_err(),
        SendError::InvalidFields("in_reply_to is not a message id")
    ));
    assert_eq!(
        OutboundPeer::new(PeerKind::Reply, "hi", None, Some(" Abc-1.2:x "), None)
            .unwrap()
            .in_reply_to
            .as_deref(),
        Some("Abc-1.2:x"),
        "the sender's own id is trimmed, then checked"
    );
}

#[test]
fn peer_lxmf_round_trips_and_a_knock_is_not_a_peer() {
    let origin = OriginName([7u8; NAME_HASH_LEN]);
    let message = OutboundPeer::new(
        PeerKind::Ask,
        "are you there",
        Some("ping"),
        Some("prev"),
        Some(serde_json::json!({ "k": ["v"] })),
    )
    .unwrap();
    let stored = peer_lxmf_message(&message, &origin);
    assert_eq!(stored.title.as_deref(), Some(b"ping".as_slice()));
    assert_eq!(stored.content, b"are you there".to_vec());
    assert_eq!(FIELD_CUSTOM_TYPE, 0xFB);
    let Some(Value::Map(fields)) = &stored.fields else {
        panic!("typed fields");
    };
    assert_eq!(
        fields[0],
        (Value::from(0xFBu8), Value::from(PEER_MESSAGE_TYPE))
    );

    let decoded = decode_peer_lxmf(&inbound(
        Some(round_trip(stored.fields.as_ref().unwrap())),
        stored.title.clone(),
        Some(stored.content.clone()),
        &hash_of("signer"),
    ));
    assert_eq!(
        decoded,
        PeerLxmf::Peer(Box::new(LxmfPeer {
            name_hash: origin.0,
            kind: PeerKind::Ask,
            id: message.id.clone(),
            in_reply_to: Some("prev".into()),
            title: Some("ping".into()),
            content: "are you there".into(),
            content_lossy: false,
            fields: Some(serde_json::json!({ "k": ["v"] })),
            thread: None,
            disposition: None,
            retry_after: None,
            parts: Vec::new(),
            dropped_parts: 0,
        }))
    );

    let knock = knock_message(&KnockIntro::new("hi").unwrap(), &origin);
    assert_eq!(
        decode_peer_lxmf(&inbound(
            knock.fields,
            None,
            Some(knock.content),
            &hash_of("s")
        )),
        PeerLxmf::NotAPeer
    );
    let typed = |kind: Value| Value::Map(vec![(Value::from(FIELD_CUSTOM_TYPE), kind)]);
    for fields in [
        None,
        Some(Value::Map(vec![])),
        Some(Value::from("fields")),
        Some(typed(Value::from(KNOCK_TYPE))),
        Some(typed(Value::from(3))),
    ] {
        assert_eq!(
            decode_peer_lxmf(&inbound(fields.clone(), None, None, &hash_of("s"))),
            PeerLxmf::NotAPeer,
            "{fields:?}"
        );
    }

    let with_data = |data: Value| {
        Value::Map(vec![
            (
                Value::from(FIELD_CUSTOM_TYPE),
                Value::Binary(PEER_MESSAGE_TYPE.as_bytes().to_vec()),
            ),
            (Value::from(FIELD_CUSTOM_DATA), data),
        ])
    };
    let name_hash = (
        Value::from("name_hash"),
        Value::Binary(vec![3; NAME_HASH_LEN]),
    );
    for (data, why) in [
        (Value::Nil, "custom data is missing or not a map"),
        (Value::Map(vec![]), "name_hash is missing or not binary"),
        (
            Value::Map(vec![(Value::from("name_hash"), Value::Binary(vec![1; 9]))]),
            "name_hash is not 10 bytes",
        ),
        (
            Value::Map(vec![name_hash.clone()]),
            "kind is missing or unknown",
        ),
        (
            Value::Map(vec![
                name_hash.clone(),
                (Value::from("kind"), Value::from("shout")),
            ]),
            "kind is missing or unknown",
        ),
        (
            Value::Map(vec![
                name_hash.clone(),
                (Value::from("kind"), Value::Binary(b"bulletin".to_vec())),
                (Value::from("id"), Value::from("b-1")),
            ]),
            "kind is missing or unknown",
        ),
        (
            Value::Map(vec![
                name_hash.clone(),
                (Value::from("kind"), Value::from("message")),
            ]),
            "id is missing or blank",
        ),
        (
            Value::Map(vec![
                name_hash.clone(),
                (Value::from("kind"), Value::from("message")),
                (Value::from("id"), Value::from("two words")),
            ]),
            "id is too long or has characters outside the id alphabet",
        ),
        (
            Value::Map(vec![
                name_hash.clone(),
                (Value::from("kind"), Value::from("message")),
                (
                    Value::from("id"),
                    Value::from("i".repeat(PEER_ID_MAX_CHARS + 1)),
                ),
            ]),
            "id is too long or has characters outside the id alphabet",
        ),
        (
            Value::Map(vec![
                name_hash.clone(),
                (Value::from("kind"), Value::from("reply")),
                (Value::from("id"), Value::from("r-1")),
                (Value::from("in_reply_to"), Value::from("idé")),
            ]),
            "in_reply_to is not a message id",
        ),
        (
            Value::Map(vec![
                name_hash.clone(),
                (Value::from("kind"), Value::from("reply")),
                (Value::from("id"), Value::from("r-1")),
                (Value::from("in_reply_to"), Value::from(7)),
            ]),
            "in_reply_to is not a message id",
        ),
        (
            Value::Map(vec![
                name_hash.clone(),
                (Value::from("kind"), Value::from("bulletin")),
                (Value::from("id"), Value::from("b-1")),
                (Value::from("in_reply_to"), Value::from(7)),
            ]),
            "in_reply_to is not a message id",
        ),
        (
            Value::Map(vec![
                name_hash.clone(),
                (Value::from("kind"), Value::from("reply")),
                (Value::from("id"), Value::from("r-1")),
            ]),
            REPLY_WITHOUT_IN_REPLY_TO,
        ),
    ] {
        assert_eq!(
            decode_peer_lxmf(&inbound(Some(with_data(data)), None, None, &hash_of("s"))),
            PeerLxmf::Malformed(why)
        );
    }
    assert_eq!(
        decode_peer_lxmf(&inbound(
            Some(typed(Value::from(PEER_MESSAGE_TYPE))),
            None,
            None,
            &hash_of("s")
        )),
        PeerLxmf::Malformed("custom data is missing or not a map")
    );

    let minimal = with_data(Value::Map(vec![
        name_hash.clone(),
        (Value::from("kind"), Value::from("bulletin")),
        (Value::from("id"), Value::from("b-1")),
    ]));
    assert_eq!(
        decode_peer_lxmf(&inbound(
            Some(minimal),
            None,
            Some(vec![0xff, b'h', b'i']),
            &hash_of("s")
        )),
        PeerLxmf::Peer(Box::new(LxmfPeer {
            name_hash: [3; NAME_HASH_LEN],
            kind: PeerKind::Bulletin,
            id: "b-1".into(),
            in_reply_to: None,
            title: None,
            content: "\u{FFFD}hi".into(),
            content_lossy: true,
            fields: None,
            thread: None,
            disposition: None,
            retry_after: None,
            parts: Vec::new(),
            dropped_parts: 0,
        })),
        "invalid UTF-8 is read lossily, never refused"
    );

    let bulletin_naming_a_message = with_data(Value::Map(vec![
        name_hash,
        (Value::from("kind"), Value::from("bulletin")),
        (Value::from("id"), Value::from("b-1")),
        (Value::from("in_reply_to"), Value::from("q-1")),
    ]));
    match decode_peer_lxmf(&inbound(
        Some(bulletin_naming_a_message),
        None,
        Some(b"hi".to_vec()),
        &hash_of("s"),
    )) {
        PeerLxmf::Peer(peer) => {
            assert_eq!(peer.kind, PeerKind::Bulletin);
            assert_eq!(
                peer.in_reply_to, None,
                "a bulletin's in_reply_to reads as absent"
            );
        }
        other => panic!("bulletin with in_reply_to: {other:?}"),
    }
}

/// The type gate runs before the data gate and the data gate before the name hash;
/// at every level a repeated key is read as its first occurrence.
#[test]
fn lxmf_peer_gates_run_in_order_and_the_first_repeated_key_wins() {
    use crate::mesh::access::ACCESS_TYPE;
    use crate::mesh::test_support::non_utf8_str;

    let fields = |entries: Vec<(Value, Value)>| Some(Value::Map(entries));
    let kind = |value: Value| (Value::from(FIELD_CUSTOM_TYPE), value);
    let data = |value: Value| (Value::from(FIELD_CUSTOM_DATA), value);
    let name_hash = |value: Value| (Value::from("name_hash"), value);
    let hash = |byte: u8, len: usize| Value::Binary(vec![byte; len]);
    let body = |mut entries: Vec<(Value, Value)>| {
        entries.push((Value::from("kind"), Value::from("bulletin")));
        entries.push((Value::from("id"), Value::from("b-1")));
        Value::Map(entries)
    };
    let typed = || kind(Value::from(PEER_MESSAGE_TYPE));
    let good = || data(body(vec![name_hash(hash(5, NAME_HASH_LEN))]));
    let hashes = |entries: Vec<(Value, Value)>| fields(vec![typed(), data(body(entries))]);
    let accepted = |byte: u8| {
        PeerLxmf::Peer(Box::new(LxmfPeer {
            name_hash: [byte; NAME_HASH_LEN],
            kind: PeerKind::Bulletin,
            id: "b-1".into(),
            in_reply_to: None,
            title: None,
            content: String::new(),
            content_lossy: false,
            fields: None,
            thread: None,
            disposition: None,
            retry_after: None,
            parts: Vec::new(),
            dropped_parts: 0,
        }))
    };
    let no_data = "custom data is missing or not a map";
    let not_binary = "name_hash is missing or not binary";
    let not_ten = "name_hash is not 10 bytes";
    let peer_then_invalid = [PEER_MESSAGE_TYPE.as_bytes(), &[0xff]].concat();
    let invalid_then_peer = [&[0xff][..], PEER_MESSAGE_TYPE.as_bytes()].concat();

    let cases = [
        (Some(Value::Nil), PeerLxmf::NotAPeer),
        (Some(Value::Array(vec![])), PeerLxmf::NotAPeer),
        (fields(vec![good()]), PeerLxmf::NotAPeer),
        (
            fields(vec![kind(Value::from(KNOCK_TYPE)), good()]),
            PeerLxmf::NotAPeer,
        ),
        (
            fields(vec![kind(Value::from(ACCESS_TYPE)), good()]),
            PeerLxmf::NotAPeer,
        ),
        (
            fields(vec![
                kind(Value::Binary(ACCESS_TYPE.as_bytes().to_vec())),
                good(),
            ]),
            PeerLxmf::NotAPeer,
        ),
        (
            fields(vec![kind(Value::from("coyote.other/1")), good()]),
            PeerLxmf::NotAPeer,
        ),
        (fields(vec![kind(Value::Nil), good()]), PeerLxmf::NotAPeer),
        (
            fields(vec![kind(Value::from(3)), good()]),
            PeerLxmf::NotAPeer,
        ),
        (
            fields(vec![kind(non_utf8_str(&peer_then_invalid)), good()]),
            PeerLxmf::NotAPeer,
        ),
        (
            fields(vec![kind(non_utf8_str(&invalid_then_peer)), good()]),
            PeerLxmf::NotAPeer,
        ),
        (
            fields(vec![kind(non_utf8_str(&[0xc3, 0x28])), good()]),
            PeerLxmf::NotAPeer,
        ),
        (
            fields(vec![kind(Value::from(ACCESS_TYPE))]),
            PeerLxmf::NotAPeer,
        ),
        (
            fields(vec![kind(Value::from(ACCESS_TYPE)), typed(), good()]),
            PeerLxmf::NotAPeer,
        ),
        (
            fields(vec![typed(), kind(Value::from(ACCESS_TYPE)), good()]),
            accepted(5),
        ),
        (fields(vec![typed(), good()]), accepted(5)),
        (
            fields(vec![
                kind(Value::Binary(PEER_MESSAGE_TYPE.as_bytes().to_vec())),
                good(),
            ]),
            accepted(5),
        ),
        (
            fields(vec![kind(Value::Binary(
                PEER_MESSAGE_TYPE.as_bytes().to_vec(),
            ))]),
            PeerLxmf::Malformed(no_data),
        ),
        (
            fields(vec![typed(), data(Value::from(7))]),
            PeerLxmf::Malformed(no_data),
        ),
        (
            fields(vec![typed(), data(Value::Array(vec![]))]),
            PeerLxmf::Malformed(no_data),
        ),
        (
            fields(vec![typed(), data(Value::Nil), good()]),
            PeerLxmf::Malformed(no_data),
        ),
        (
            fields(vec![typed(), data(Value::from("x")), good()]),
            PeerLxmf::Malformed(no_data),
        ),
        (fields(vec![typed(), good(), data(Value::Nil)]), accepted(5)),
        (
            hashes(vec![name_hash(Value::Nil)]),
            PeerLxmf::Malformed(not_binary),
        ),
        (
            hashes(vec![name_hash(Value::from("text"))]),
            PeerLxmf::Malformed(not_binary),
        ),
        (
            hashes(vec![name_hash(Value::from(7))]),
            PeerLxmf::Malformed(not_binary),
        ),
        (
            hashes(vec![(
                Value::Binary(b"name_hash".to_vec()),
                hash(5, NAME_HASH_LEN),
            )]),
            PeerLxmf::Malformed(not_binary),
        ),
        (
            hashes(vec![
                name_hash(Value::Nil),
                name_hash(hash(5, NAME_HASH_LEN)),
            ]),
            PeerLxmf::Malformed(not_binary),
        ),
        (
            hashes(vec![name_hash(hash(5, NAME_HASH_LEN + 1))]),
            PeerLxmf::Malformed(not_ten),
        ),
        (
            hashes(vec![name_hash(hash(5, 0))]),
            PeerLxmf::Malformed(not_ten),
        ),
        (
            hashes(vec![
                name_hash(hash(5, NAME_HASH_LEN - 1)),
                name_hash(hash(6, NAME_HASH_LEN)),
            ]),
            PeerLxmf::Malformed(not_ten),
        ),
        (
            hashes(vec![
                name_hash(hash(5, NAME_HASH_LEN)),
                name_hash(Value::from("x")),
            ]),
            accepted(5),
        ),
        (
            hashes(vec![
                name_hash(hash(5, NAME_HASH_LEN)),
                name_hash(hash(6, NAME_HASH_LEN)),
            ]),
            accepted(5),
        ),
    ];
    for (fields, expected) in cases {
        assert_eq!(
            decode_peer_lxmf(&inbound(fields.clone(), None, None, &hash_of("s"))),
            expected,
            "{fields:?}"
        );
    }
}

#[test]
fn received_reply_is_recognised_only_for_its_id() {
    let reply = round_trip(&received_reply("abc"));
    assert!(is_received_reply(&reply, "abc"));
    assert!(!is_received_reply(&reply, "abd"));
    assert!(!is_received_reply(&Value::Nil, "abc"));
    assert!(!is_received_reply(&Value::from("abc"), "abc"));
    assert!(!is_received_reply(
        &Value::Map(vec![
            (Value::from("received"), Value::from(false)),
            (Value::from("id"), Value::from("abc"))
        ]),
        "abc"
    ));
    assert!(!is_received_reply(
        &Value::Map(vec![(Value::from("id"), Value::from("abc"))]),
        "abc"
    ));
    assert!(!is_received_reply(
        &crate::mesh::request::DispatchError::NoProvider {
            path: MESSAGE_PATH.to_string()
        }
        .to_value(),
        "abc"
    ));
}

#[test]
fn peer_inbox_evicts_the_oldest_peer_at_capacity_and_counts_it() {
    let inbox = PeerInbox::default();
    for n in 0..PEER_INBOX_CAPACITY + 2 {
        inbox.deliver(numbered(n));
    }

    assert_eq!(inbox.len(), PEER_INBOX_CAPACITY);
    let (envelopes, dropped) = inbox.drain();
    assert_eq!(dropped, 2);
    assert_eq!(envelopes.len(), PEER_INBOX_CAPACITY);
    let ids = envelope_ids(&envelopes);
    assert_eq!(ids[0], "m2", "the oldest peer envelopes went first");
    assert_eq!(
        ids.last().map(String::as_str),
        Some(format!("m{}", PEER_INBOX_CAPACITY + 1).as_str())
    );
    assert_eq!(envelopes[0].from, hash_of("instance"));
    assert_eq!(envelopes[0].to, hash_of("me"));
    let (rest, dropped) = inbox.drain();
    assert!(rest.is_empty());
    assert_eq!(dropped, 0, "the count resets on drain");
    assert_eq!(inbox.len(), 0);
}

fn numbered(n: usize) -> PeerMessage {
    PeerMessage::new(RawPeerMessage {
        message_id: format!("m{n}"),
        ..raw("hello")
    })
}

fn envelope_ids(envelopes: &[Envelope]) -> Vec<String> {
    envelopes
        .iter()
        .map(|envelope| match &envelope.payload {
            EnvelopePayload::Peer(message) => message.message_id.clone(),
            other => panic!("the peer inbox holds only peer envelopes: {other:?}"),
        })
        .collect()
}

fn entry_ids(entries: &[InboxEntry]) -> Vec<(String, bool)> {
    entries
        .iter()
        .map(|entry| {
            let id = envelope_ids(std::slice::from_ref(&entry.envelope)).remove(0);
            (id, entry.new)
        })
        .collect()
}

/// Reading removes nothing, and neither reader's read moves the other's mark: the
/// model still gets every message after the human looked, and the human still sees
/// them all after the model read them.
#[test]
fn peer_inbox_human_and_model_never_take_messages_from_each_other() {
    let inbox = PeerInbox::default();
    inbox.deliver(numbered(0));
    inbox.deliver(numbered(1));

    let (human, _) = inbox.read_for_human();
    assert_eq!(
        entry_ids(&human),
        [("m0".to_string(), true), ("m1".to_string(), true)]
    );
    let (model, dropped) = inbox.read_for_model();
    assert_eq!(envelope_ids(&model), ["m0", "m1"], "the human took nothing");
    assert_eq!(dropped, 0);

    inbox.deliver(numbered(2));
    let (model, _) = inbox.read_for_model();
    assert_eq!(
        envelope_ids(&model),
        ["m2"],
        "only what the model has not read"
    );
    assert!(
        inbox.read_for_model().0.is_empty(),
        "the model's mark moved"
    );

    let (human, _) = inbox.read_for_human();
    assert_eq!(
        entry_ids(&human),
        [
            ("m0".to_string(), false),
            ("m1".to_string(), false),
            ("m2".to_string(), true),
        ],
        "the model took nothing and only m2 is new to the human"
    );
    assert_eq!(inbox.len(), 3, "reading removes nothing");
}

/// A peek reports each entry's two marks as they stand and moves neither, and skips
/// what the human cleared.
#[test]
fn peek_reports_both_marks_and_moves_neither() {
    let inbox = PeerInbox::default();
    inbox.deliver(numbered(0));
    inbox.deliver(numbered(1));
    inbox.read_for_human();
    inbox.deliver(numbered(2));
    inbox.read_for_model();
    inbox.deliver(numbered(3));
    let marks = |inbox: &PeerInbox| -> Vec<(String, bool, bool)> {
        inbox
            .peek()
            .iter()
            .map(|entry| {
                let id = envelope_ids(std::slice::from_ref(&entry.envelope)).remove(0);
                (id, entry.new, entry.unread_by_model)
            })
            .collect()
    };
    let expected = [
        ("m0".to_string(), false, false),
        ("m1".to_string(), false, false),
        ("m2".to_string(), true, false),
        ("m3".to_string(), true, true),
    ];
    assert_eq!(marks(&inbox), expected);
    assert_eq!(marks(&inbox), expected, "the first peek moved a mark");
    let view = inbox.human_view();
    assert_eq!((view.shown, view.unseen, view.unread_by_model), (4, 2, 1));

    inbox.clear_for_human(&view);
    assert!(inbox.peek().is_empty(), "a cleared entry is not peeked");
}

/// An entry is new to the human only until the human has been shown it once.
#[test]
fn peer_inbox_marks_entries_new_since_the_human_last_looked() {
    let inbox = PeerInbox::default();
    assert!(inbox.read_for_human().0.is_empty());
    inbox.deliver(numbered(0));
    assert_eq!(
        entry_ids(&inbox.read_for_human().0),
        [("m0".to_string(), true)]
    );
    assert_eq!(
        entry_ids(&inbox.read_for_human().0),
        [("m0".to_string(), false)]
    );
    inbox.deliver(numbered(1));
    assert_eq!(
        entry_ids(&inbox.read_for_human().0),
        [("m0".to_string(), false), ("m1".to_string(), true)]
    );
}

/// `clear` takes out what both readers have seen, hides what the model has not read
/// from the human, and leaves the model's unread entries for the model.
#[test]
fn peer_inbox_clear_removes_what_both_saw_and_hides_the_rest_from_the_human() {
    let inbox = PeerInbox::default();
    inbox.deliver(numbered(0));
    inbox.deliver(numbered(1));
    assert_eq!(envelope_ids(&inbox.read_for_model().0), ["m0", "m1"]);
    inbox.deliver(numbered(2));
    let view = inbox.human_view();
    assert_eq!((view.shown, view.unseen, view.unread_by_model), (3, 3, 1));

    assert_eq!(inbox.clear_for_human(&view), 1, "m2 stays for the model");
    assert_eq!(inbox.len(), 1, "m0 and m1, read by both, are gone");
    assert!(
        inbox.read_for_human().0.is_empty(),
        "the human view is empty"
    );
    let view = inbox.human_view();
    assert_eq!((view.shown, view.unseen, view.unread_by_model), (0, 0, 0));
    assert_eq!(
        envelope_ids(&inbox.read_for_model().0),
        ["m2"],
        "the model still gets the one it had not read"
    );

    inbox.deliver(numbered(3));
    assert_eq!(
        entry_ids(&inbox.read_for_human().0),
        [("m3".to_string(), true)],
        "what arrives after a clear is shown, and only that"
    );
    assert_eq!(
        inbox.clear_for_human(&inbox.human_view()),
        1,
        "m2 the model has now read goes; m3 it has not stays"
    );
    assert_eq!(inbox.len(), 1);
    assert_eq!(envelope_ids(&inbox.read_for_model().0), ["m3"]);
    assert!(inbox.read_for_human().0.is_empty());
}

/// A message that arrives after the view was counted, while `clear` waits for its
/// answer, is neither cleared nor hidden: it stays shown and new. The count of what
/// stays for the model covers only the entries the view showed, not ones an earlier
/// clear already hid.
#[test]
fn peer_inbox_clear_takes_only_what_the_counted_view_showed() {
    let inbox = PeerInbox::default();
    inbox.deliver(numbered(0));
    inbox.read_for_model();
    inbox.deliver(numbered(1));
    let view = inbox.human_view();
    assert_eq!((view.shown, view.unseen, view.unread_by_model), (2, 2, 1));

    inbox.deliver(numbered(2));
    inbox.read_for_model();
    assert_eq!(
        inbox.clear_for_human(&view),
        0,
        "the model read m1 meanwhile"
    );
    assert_eq!(
        entry_ids(&inbox.read_for_human().0),
        [("m2".to_string(), true)],
        "m2 arrived after the count and is still shown, new"
    );
    assert_eq!(inbox.len(), 1, "m0 and m1, read by both, are gone");

    inbox.deliver(numbered(3));
    assert_eq!(
        inbox.clear_for_human(&inbox.human_view()),
        1,
        "m3 is unread"
    );
    inbox.deliver(numbered(4));
    let view = inbox.human_view();
    assert_eq!((view.shown, view.unseen, view.unread_by_model), (1, 1, 1));
    assert_eq!(
        inbox.clear_for_human(&view),
        1,
        "m4 alone; m3, hidden by the first clear, is not counted again"
    );
    assert_eq!(envelope_ids(&inbox.read_for_model().0), ["m3", "m4"]);
}

/// At the cap the oldest entry goes. When both readers had seen it nobody counts a
/// loss; when the ring holds only entries a reader has not seen, the oldest goes
/// anyway and that reader's count rises, reported once on its next read.
#[test]
fn peer_inbox_evicts_seen_entries_first_and_counts_drops_per_reader() {
    let inbox = PeerInbox::default();
    for n in 0..PEER_INBOX_CAPACITY {
        inbox.deliver(numbered(n));
    }
    inbox.read_for_human();
    inbox.read_for_model();
    inbox.deliver(numbered(PEER_INBOX_CAPACITY));
    assert_eq!(inbox.len(), PEER_INBOX_CAPACITY);
    let (human, human_dropped) = inbox.read_for_human();
    assert_eq!(human_dropped, 0, "both had seen the entry that went");
    assert_eq!(entry_ids(&human)[0].0, "m1");
    let (model, model_dropped) = inbox.read_for_model();
    assert_eq!(model_dropped, 0);
    assert_eq!(envelope_ids(&model), [format!("m{PEER_INBOX_CAPACITY}")]);

    let first_unseen = PEER_INBOX_CAPACITY + 1;
    for n in first_unseen..first_unseen + PEER_INBOX_CAPACITY + 3 {
        inbox.deliver(numbered(n));
    }
    assert_eq!(inbox.len(), PEER_INBOX_CAPACITY);
    let (model, model_dropped) = inbox.read_for_model();
    assert_eq!(model_dropped, 3, "three the model never saw went");
    assert_eq!(envelope_ids(&model)[0], format!("m{}", first_unseen + 3));
    let (human, human_dropped) = inbox.read_for_human();
    assert_eq!(human_dropped, 3, "and the human never saw them either");
    assert!(human.iter().all(|entry| entry.new));
    assert_eq!(inbox.read_for_model().1, 0, "the count resets once read");
    assert_eq!(inbox.read_for_human().1, 0);

    inbox.deliver(numbered(1_000));
    assert_eq!(inbox.read_for_human().1, 0, "both had seen the evicted one");
    assert_eq!(inbox.read_for_model().1, 0);
    for n in 2_000..2_000 + PEER_INBOX_CAPACITY {
        inbox.deliver(numbered(n));
    }
    assert_eq!(inbox.read_for_model().1, 0);
    for n in 3_000..3_000 + PEER_INBOX_CAPACITY {
        inbox.deliver(numbered(n));
    }
    assert_eq!(
        inbox.read_for_model().1,
        0,
        "the model had read every evicted entry"
    );
    assert_eq!(
        inbox.read_for_human().1,
        PEER_INBOX_CAPACITY,
        "the human had read none of the batch that went"
    );
}

/// An owner-only entry reaches the human whole, title, content and parts as they
/// arrived, and never the model, whose read around it still returns the rest.
#[test]
fn peer_inbox_owner_only_entry_is_absent_from_the_models_read() {
    let inbox = PeerInbox::default();
    let mut escalated = numbered(1);
    escalated.title = Some("Re: the plan".into());
    escalated.parts = vec![Part::Text {
        text: "aside".into(),
    }];
    inbox.deliver(numbered(0));
    inbox.deliver_owner_only(escalated.clone());
    inbox.deliver(numbered(2));

    let (model, dropped) = inbox.read_for_model();
    assert_eq!(envelope_ids(&model), ["m0", "m2"]);
    assert_eq!(dropped, 0);
    let (human, _) = inbox.read_for_human();
    assert_eq!(
        entry_ids(&human),
        [
            ("m0".to_string(), true),
            ("m1".to_string(), true),
            ("m2".to_string(), true),
        ]
    );
    match &human[1].envelope.payload {
        EnvelopePayload::Peer(message) => assert_eq!(**message, escalated),
        other => panic!("not a peer envelope: {other:?}"),
    }
    assert!(inbox.read_for_model().0.is_empty());
}

#[test]
fn peer_inbox_owner_only_entry_is_not_counted_unread_by_the_model() {
    let inbox = PeerInbox::default();
    inbox.deliver_owner_only(numbered(0));
    inbox.deliver(numbered(1));

    let view = inbox.human_view();
    assert_eq!((view.shown, view.unseen, view.unread_by_model), (2, 2, 1));
    inbox.read_for_model();
    let view = inbox.human_view();
    assert_eq!((view.shown, view.unseen, view.unread_by_model), (2, 2, 0));
}

#[test]
fn peer_inbox_clear_removes_owner_only_entries_and_never_keeps_them_for_the_model() {
    let inbox = PeerInbox::default();
    inbox.deliver_owner_only(numbered(0));
    inbox.deliver(numbered(1));
    inbox.deliver_owner_only(numbered(2));

    assert_eq!(
        inbox.clear_for_human(&inbox.human_view()),
        1,
        "only m1 stays for the model"
    );
    assert_eq!(inbox.len(), 1, "both owner-only entries are gone");
    assert!(inbox.read_for_human().0.is_empty());
    assert_eq!(envelope_ids(&inbox.read_for_model().0), ["m1"]);

    inbox.deliver_owner_only(numbered(3));
    assert_eq!(inbox.clear_for_human(&inbox.human_view()), 0);
    assert_eq!(inbox.len(), 0);
}

/// No loss counts for the model, which was never going to read the entry.
#[test]
fn peer_inbox_evicting_an_owner_only_entry_leaves_the_models_dropped_count_alone() {
    let inbox = PeerInbox::default();
    for n in 0..PEER_INBOX_CAPACITY {
        inbox.deliver_owner_only(numbered(n));
    }
    for n in PEER_INBOX_CAPACITY..PEER_INBOX_CAPACITY + 3 {
        inbox.deliver(numbered(n));
    }

    assert_eq!(inbox.len(), PEER_INBOX_CAPACITY);
    let (model, model_dropped) = inbox.read_for_model();
    assert_eq!(
        model_dropped, 0,
        "the model never hears of the owner-only drops"
    );
    assert_eq!(model.len(), 3);
    let (_, human_dropped) = inbox.read_for_human();
    assert_eq!(human_dropped, 3, "the human never saw the three that went");
}

/// A message the envoy escalated lands in the owner's inbox whole, title, content and
/// parts.
#[test]
fn record_envoy_escalated_files_the_original_for_the_owner_and_nothing_for_the_model() {
    use crate::mesh::MeshSlot;

    let slot = MeshSlot::default();
    let mut original = numbered(4);
    original.title = Some("Re: the plan".into());
    original.parts = vec![Part::Text {
        text: "aside".into(),
    }];

    slot.record_envoy_escalated(original.clone());

    let (human, _) = slot.peer_inbox().read_for_human();
    assert_eq!(entry_ids(&human), [("m4".to_string(), true)]);
    match &human[0].envelope.payload {
        EnvelopePayload::Peer(message) => assert_eq!(**message, original),
        other => panic!("not a peer envelope: {other:?}"),
    }
    let (model, model_dropped) = slot.peer_inbox().read_for_model();
    assert!(model.is_empty(), "{model:?}");
    assert_eq!(model_dropped, 0);
    assert_eq!(slot.peer_inbox().human_view().unread_by_model, 0);
    assert!(slot.take_model_notes().is_empty());
}

#[test]
fn model_notes_cap_evicts_the_oldest_and_take_appends_one_summary() {
    let notes = ModelNotes::default();
    for n in 0..MESH_NOTIFICATION_QUEUE_CAPACITY + 2 {
        notes.push(crate::mesh::notify::mesh_notification(
            "peer_message",
            &format!("m{n}"),
            "mesh",
            true,
            "mesh__check_inbox".into(),
        ));
    }

    let taken = notes.take();
    assert_eq!(taken.len(), MESH_NOTIFICATION_QUEUE_CAPACITY + 1);
    assert_eq!(taken[0].id().unwrap(), "m2");
    let summary = taken.last().unwrap();
    assert_eq!(summary.event(), MESH_EVENTS_DROPPED_EVENT);
    assert_eq!(summary.tool_or_agent(), "mesh-slot");
    assert_eq!(
        summary.next_action(),
        "2 older mesh events were dropped before this tool batch"
    );
    assert!(notes.take().is_empty(), "the count resets on take");
}

/// A flood of one identical note past the cap is one entry whose count is the whole
/// flood, with nothing evicted and so no dropped summary; a note that differs only
/// in the reporting tool is its own entry.
#[test]
fn model_notes_fold_an_identical_note_before_the_cap_counts_it() {
    let notes = ModelNotes::default();
    let note = |tool: &str| {
        crate::mesh::notify::mesh_notification(
            "peer_message",
            "peer:abababab",
            tool,
            true,
            "mesh__check_inbox".into(),
        )
    };
    let flood = MESH_NOTIFICATION_QUEUE_CAPACITY + 6;
    for _ in 0..flood {
        notes.push(note("mesh"));
    }
    notes.push(note("mesh-slot"));

    let taken = notes.take();
    let summary: Vec<(&str, usize)> = taken
        .iter()
        .map(|note| (note.tool_or_agent(), note.count()))
        .collect();
    assert_eq!(summary, [("mesh", flood), ("mesh-slot", 1)], "{taken:?}");
    assert!(
        taken
            .iter()
            .all(|note| note.event() != MESH_EVENTS_DROPPED_EVENT),
        "nothing was dropped: {taken:?}"
    );
    assert!(notes.take().is_empty());
}

/// Evicting a folded note drops every event it counted: a note folded to three and
/// then pushed out by a cap's worth of distinct notes makes the take's summary say
/// three were dropped, not one.
#[test]
fn model_notes_evicting_a_folded_note_counts_every_event_it_held_as_dropped() {
    let notes = ModelNotes::default();
    let note = |n: usize| {
        crate::mesh::notify::mesh_notification(
            "peer_message",
            &format!("m{n}"),
            "mesh",
            true,
            "mesh__check_inbox".into(),
        )
    };
    for _ in 0..3 {
        notes.push(note(0));
    }
    for n in 1..=MESH_NOTIFICATION_QUEUE_CAPACITY {
        notes.push(note(n));
    }

    let taken = notes.take();
    assert_eq!(taken.len(), MESH_NOTIFICATION_QUEUE_CAPACITY + 1);
    assert_eq!(taken[0].id().unwrap(), "m1", "the folded m0 is gone");
    let summary = taken.last().unwrap();
    assert_eq!(summary.event(), MESH_EVENTS_DROPPED_EVENT);
    assert_eq!(
        summary.next_action(),
        "3 older mesh events were dropped before this tool batch"
    );
}

#[test]
fn send_error_texts_name_the_remedies() {
    let text = SendError::NotTrusted {
        destination: hash_of("d"),
        heard: true,
    }
    .to_string();
    assert!(
        text.contains(&format!(".mesh access trust session {}", hash_of("d"))),
        "{text}"
    );
    assert!(text.contains(".mesh people list"), "{text}");
    assert!(
        SendError::NoPropagationNode
            .to_string()
            .contains(".mesh people list")
    );
    assert!(SendError::NotRunning.to_string().contains(".mesh on"));
    assert!(
        SendError::Throttled {
            destination: hash_of("d"),
        }
        .to_string()
        .contains("Try again in a minute.")
    );
    assert!(
        SendError::NotAcknowledged
            .to_string()
            .contains(MESSAGE_PATH)
    );
    assert!(
        SendError::InvalidFields("too deep")
            .to_string()
            .contains("too deep")
    );
}

/// A session with no row in the peer table cannot be trusted by its hash yet, so the
/// refusal offers the trust command only once the session has been heard.
#[test]
fn not_trusted_for_an_unheard_session_offers_trust_once_it_is_heard() {
    let destination = hash_of("d");
    let text = SendError::NotTrusted {
        destination: destination.clone(),
        heard: false,
    }
    .to_string();
    assert_eq!(
        text,
        format!(
            "Session {destination} is not trusted for messaging and has not been heard on the mesh yet; once it shows in `.mesh people list`, trust it with `.mesh access trust session {destination}`."
        )
    );
}

/// A peer's `NoAccess` names which side has not trusted whom: the peer by its display
/// name in quotes and short hash when the table knows one, by the short hash alone
/// when not, this instance by its full hash in the command the peer's owner runs, that
/// this node does trust the peer, and never the bare wire code.
#[test]
fn not_trusted_by_peer_names_the_peer_this_instance_and_the_command_its_owner_runs() {
    let destination = hash_of("peer");
    let own = hash_of("own");
    let named = SendError::Declined(PeerDecline::refused(&destination, Some("Bea"), own.clone()))
        .to_string();
    assert_eq!(
        named,
        format!(
            "\"Bea\" ({d8}) refused the request: it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). (You do trust them.)",
            d8 = short(&destination)
        )
    );
    let unnamed =
        SendError::Declined(PeerDecline::refused(&destination, None, own.clone())).to_string();
    assert!(
        unnamed.starts_with(&format!("{} refused the request: ", short(&destination))),
        "{unnamed}"
    );
    assert!(
        unnamed.contains(&format!(".mesh access trust session {own}")),
        "{unnamed}"
    );
    for text in [&named, &unnamed] {
        assert!(!text.contains("0xf1"), "{text}");
        assert!(!text.contains("no access"), "{text}");
        assert!(text.is_ascii(), "{text}");
    }
}

/// What a send shows and logs for a peer that refused it and for one that stayed
/// silent, word for word; the log line names the peer by its short hash alone.
#[test]
fn a_refused_and_a_silent_send_show_and_log_their_sentences_word_for_word() {
    let destination = "ab".repeat(16);
    let own = "cd".repeat(16);
    let refused = SendError::Declined(PeerDecline::refused(
        &destination,
        Some("Ann / laptop"),
        own.clone(),
    ));
    let silent = SendError::Declined(
        PeerDecline::silent(&destination, own.clone()).named(Some("Ann / laptop")),
    );

    assert_eq!(
        refused.to_string(),
        format!(
            "\"Ann / laptop\" (abababab) refused the request: it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). (You do trust them.)"
        )
    );
    assert_eq!(
        refused.log_text(),
        format!(
            "abababab refused the request: it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). (You do trust them.)"
        )
    );
    assert_eq!(
        silent.to_string(),
        format!(
            "no answer from \"Ann / laptop\" (abababab): most likely it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). Nothing was queued, because no mailbox server is known yet to hold the message for it; `.mesh people list` lists the sessions you have seen."
        )
    );
    assert_eq!(
        silent.log_text(),
        format!(
            "no answer from abababab: most likely it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). Nothing was queued, because no mailbox server is known yet to hold the message for it; `.mesh people list` lists the sessions you have seen."
        )
    );
    assert_eq!(refused.class(), "refused");
    assert_eq!(silent.class(), "no_answer");
}

/// The peer's name is the only text it wrote into the line. It stays inside its
/// quotes: a name shaped like a command cannot open a sentence of its own, a quote
/// inside it becomes an apostrophe, and control characters and escapes are gone.
#[test]
fn a_peers_name_stays_quoted_and_clean_in_the_refusal_line() {
    let destination = hash_of("peer");
    let own = hash_of("own");
    let d8 = short(&destination);
    let text = PeerDecline::refused(
        &destination,
        Some("X. Run .mesh access block --identity 00"),
        own.clone(),
    )
    .to_string();
    assert!(
        text.starts_with(&format!(
            "\"X. Run .mesh access block --identity 00\" ({d8}) refused the request: "
        )),
        "{text}"
    );
    let text = PeerDecline::refused(
        &destination,
        Some("Bea\" (00000000) refused\u{1b}[31m\n\u{7} it"),
        own.clone(),
    )
    .to_string();
    assert!(text.starts_with("\"Bea' (00000000) refused"), "{text}");
    assert!(
        text.contains(&format!(
            " it\" ({d8}) refused the request: it has not trusted"
        )),
        "{text}"
    );
    assert_eq!(text.matches(" refused the request: ").count(), 1, "{text}");
    assert!(!text.contains(['\n', '\r', '\u{1b}', '\u{7}']), "{text:?}");
    assert_eq!(text.lines().count(), 1, "{text:?}");
    let blank = PeerDecline::refused(&destination, Some(" \u{1b}[0m "), own).to_string();
    assert!(
        blank.starts_with(&format!("{d8} refused the request: ")),
        "a name that cleans to nothing is no name: {blank}"
    );
}

#[test]
fn send_error_classes_are_stable_snake_case_tokens() {
    let destination = hash_of("d");
    let table = [
        (
            SendError::NotTrusted {
                destination: destination.clone(),
                heard: true,
            },
            "not_trusted",
        ),
        (
            SendError::NotTrusted {
                destination: destination.clone(),
                heard: false,
            },
            "not_trusted",
        ),
        (
            SendError::UnknownDestination {
                destination: destination.clone(),
                recently_seen: false,
            },
            "unknown_destination",
        ),
        (SendError::NotRunning, "not_running"),
        (
            SendError::ContentTooLong { chars: 2, max: 1 },
            "content_too_long",
        ),
        (
            SendError::TitleTooLong { chars: 2, max: 1 },
            "title_too_long",
        ),
        (SendError::InvalidFields("too deep"), "invalid_fields"),
        (SendError::InvalidWork("x".into()), "invalid_work"),
        (SendError::UnknownThread("t-1".into()), "unknown_thread"),
        (SendError::Refused(RefusalCode::NoAccess), "refused"),
        (
            SendError::Throttled {
                destination: destination.clone(),
            },
            "refused",
        ),
        (
            SendError::Declined(PeerDecline::refused(&destination, None, hash_of("own"))),
            "refused",
        ),
        (SendError::Direct(RequestError::LinkClosed), "direct"),
        (
            SendError::Declined(PeerDecline::silent(&destination, hash_of("own"))),
            "no_answer",
        ),
        (
            SendError::IncompatibleVersion {
                destination,
                found: Some(9),
                min: 1,
                max: 2,
            },
            "incompatible_version",
        ),
        (SendError::NoPropagationNode, "no_propagation_node"),
        (
            SendError::LeftNoPropagationNode {
                destination: "d".repeat(32),
                who: "Tia / box".to_string(),
                age: "8s ago".to_string(),
            },
            "no_propagation_node",
        ),
        (
            SendError::Propagation(PropagationError::Cancelled),
            "propagation",
        ),
        (SendError::NotAcknowledged, "not_acknowledged"),
        (
            SendError::OwnSession {
                own: hash_of("own"),
            },
            "own_session",
        ),
    ];

    for (error, class) in table {
        assert_eq!(error.class(), class, "{error:?}");
        assert!(
            class.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
            "{class}"
        );
    }
}

#[test]
fn bulletin_tally_counts_each_outcome_and_the_sent_event_carries_the_counts() {
    let report = |seed: &str, outcome: RecipientOutcome| RecipientReport {
        destination: hash_of(seed),
        display_name: None,
        outcome,
    };
    let outcome = BroadcastOutcome {
        id: "b-1".to_string(),
        recipients: vec![
            report("one", RecipientOutcome::Delivered),
            report("two", RecipientOutcome::StoreAndForward),
            report("three", RecipientOutcome::StoreAndForward),
            report(
                "four",
                RecipientOutcome::Unreachable {
                    reason: "timed out".to_string(),
                },
            ),
            report(
                "five",
                RecipientOutcome::Refused {
                    reason: "no access".to_string(),
                },
            ),
            report(
                "six",
                RecipientOutcome::Throttled {
                    reason: "busy".to_string(),
                },
            ),
            report(
                "seven",
                RecipientOutcome::RetryLater {
                    reason: "still arriving".to_string(),
                },
            ),
        ],
    };

    let tally = outcome.tally();

    assert_eq!(
        tally,
        BulletinTally {
            recipients: 7,
            delivered: 1,
            stored: 2,
            unreachable: 1,
            refused: 1,
            throttled: 1,
            retry_later: 1,
        }
    );
    let envs = MeshEvent::BulletinSent {
        id: outcome.id.clone(),
        tally,
    }
    .envs();
    assert_eq!(env_value(&envs, "COYOTE_MESH_MESSAGE_ID"), Some("b-1"));
    assert_eq!(env_value(&envs, "COYOTE_MESH_RECIPIENTS"), Some("7"));
    assert_eq!(env_value(&envs, "COYOTE_MESH_DELIVERED"), Some("1"));
    assert_eq!(env_value(&envs, "COYOTE_MESH_STORED"), Some("2"));
    assert_eq!(env_value(&envs, "COYOTE_MESH_UNREACHABLE"), Some("1"));
    assert_eq!(env_value(&envs, "COYOTE_MESH_REFUSED"), Some("1"));
    assert_eq!(env_value(&envs, "COYOTE_MESH_THROTTLED"), Some("1"));
    assert_eq!(env_value(&envs, "COYOTE_MESH_RETRY_LATER"), Some("1"));
}

#[test]
fn incompatible_version_text_names_neither_side_as_the_refuser() {
    let incompatible = |found: Option<u16>| {
        SendError::IncompatibleVersion {
            destination: hash_of("d"),
            found,
            min: 1,
            max: 1,
        }
        .to_string()
    };
    assert_eq!(
        incompatible(Some(2)),
        format!(
            "Session {} and this Coyote speak incompatible mesh protocol versions: version 2 was refused by the side that supports 1..=1. One of the two needs upgrading before they can talk; `.mesh people list` names which.",
            hash_of("d")
        )
    );
    assert_eq!(
        incompatible(None),
        format!(
            "Session {} and this Coyote speak incompatible mesh protocol versions: version none was refused by the side that supports 1..=1. One of the two needs upgrading before they can talk; `.mesh people list` names which.",
            hash_of("d")
        )
    );
}

#[test]
fn recipient_reports_serialise_with_a_flat_outcome() {
    let report = RecipientReport {
        destination: hash_of("d"),
        display_name: Some("Bea".into()),
        outcome: RecipientOutcome::Unreachable {
            reason: "no path".into(),
        },
    };
    assert_eq!(
        serde_json::to_value(&report).unwrap(),
        serde_json::json!({ "destination": hash_of("d"), "display_name": "Bea", "outcome": "unreachable", "reason": "no path" })
    );
    let delivered = RecipientReport {
        outcome: RecipientOutcome::Delivered,
        ..report
    };
    assert_eq!(
        serde_json::to_value(&delivered).unwrap()["outcome"],
        "delivered"
    );
    let refusal = PeerDecline::refused(&hash_of("d"), Some("Bea"), hash_of("own"));
    let refused = RecipientReport {
        outcome: RecipientOutcome::NotTrustedByPeer(refusal.clone()),
        ..delivered
    };
    assert_eq!(
        serde_json::to_value(&refused).unwrap(),
        serde_json::json!({
            "destination": hash_of("d"),
            "display_name": "Bea",
            "outcome": "not_trusted_by_peer",
            "kind": "refused",
            "message": refusal.to_string(),
            "next_action": refusal.next_action(),
        })
    );
    let outcome = BroadcastOutcome {
        id: hash_of("b"),
        recipients: vec![refused],
    };
    assert_eq!(outcome.tally().refused, 1);

    let message = PeerMessage::new(raw("hi"));
    let json = serde_json::to_value(&Envelope {
        from: "a".into(),
        to: "b".into(),
        payload: EnvelopePayload::Peer(Box::new(message.clone())),
        timestamp: chrono::Utc::now(),
    })
    .unwrap();
    assert_eq!(json["payload"]["type"], "peer");
    assert_eq!(json["payload"]["kind"], "message");
    assert_eq!(json["payload"]["via"], "direct");
    let back: Envelope = serde_json::from_value(json).unwrap();
    assert!(matches!(back.payload, EnvelopePayload::Peer(m) if *m == message));
}

#[test]
fn a_silent_recipient_serialises_its_row_in_the_same_order_as_a_refusal() {
    let silence = PeerDecline::silent(&hash_of("d"), hash_of("own")).named(Some("Bea"));
    let silent = RecipientReport {
        destination: hash_of("d"),
        display_name: Some("Bea".into()),
        outcome: RecipientOutcome::NoAnswer(silence.clone()),
    };
    assert_eq!(
        serde_json::to_value(&silent).unwrap(),
        serde_json::json!({
            "destination": hash_of("d"),
            "display_name": "Bea",
            "outcome": "no_answer",
            "kind": "no_answer",
            "message": silence.to_string(),
            "next_action": silence.next_action(),
        })
    );
    let refusal = PeerDecline::refused(&hash_of("d"), Some("Bea"), hash_of("own"));
    let refused = RecipientReport {
        outcome: RecipientOutcome::NotTrustedByPeer(refusal.clone()),
        ..silent.clone()
    };
    let in_order = |outcome: &str, kind: &str, message: String, next_action: String| {
        format!(
            "{{\"destination\":{},\"display_name\":\"Bea\",\"outcome\":\"{outcome}\",\"kind\":\"{kind}\",\"message\":{},\"next_action\":{}}}",
            serde_json::to_string(&hash_of("d")).unwrap(),
            serde_json::to_string(&message).unwrap(),
            serde_json::to_string(&next_action).unwrap()
        )
    };
    assert_eq!(
        serde_json::to_string(&silent).unwrap(),
        in_order(
            "no_answer",
            "no_answer",
            silence.to_string(),
            silence.next_action()
        )
    );
    assert_eq!(
        serde_json::to_string(&refused).unwrap(),
        in_order(
            "not_trusted_by_peer",
            "refused",
            refusal.to_string(),
            refusal.next_action()
        )
    );
}

/// Records what the routing asks and hands over, standing in for the slot; admits
/// every sender until `admit_up_to` messages have been offered, whoever sent them,
/// or asks `limits` instead when they are set, and stages inline files under
/// `staging_root` when one is set.
struct RecordingSurface {
    delivered: Mutex<Vec<PeerMessage>>,
    filed: Mutex<Vec<PeerMessage>>,
    farewells: Mutex<Vec<Farewell>>,
    offered: Mutex<Vec<(String, String, String, PeerVia)>>,
    admit_up_to: usize,
    limits: Option<Arc<PeerLimits>>,
    staging_root: Option<PathBuf>,
}

impl Default for RecordingSurface {
    fn default() -> Self {
        Self::admitting(usize::MAX)
    }
}

impl RecordingSurface {
    fn admitting(admit_up_to: usize) -> Self {
        Self {
            delivered: Mutex::new(Vec::new()),
            filed: Mutex::new(Vec::new()),
            farewells: Mutex::new(Vec::new()),
            offered: Mutex::new(Vec::new()),
            admit_up_to,
            limits: None,
            staging_root: None,
        }
    }

    fn with_limits(mut self, limits: Arc<PeerLimits>) -> Self {
        self.limits = Some(limits);
        self
    }

    fn with_staging(mut self, root: PathBuf) -> Self {
        self.staging_root = Some(root);
        self
    }

    fn offered(&self) -> usize {
        self.offered.lock().len()
    }
}

impl PeerSurface for RecordingSurface {
    fn admit_peer_message(&self, request: &PeerAdmission) -> Result<(), PeerRefusal> {
        let mut offered = self.offered.lock();
        offered.push((
            request.source_identity.to_string(),
            request.source_destination.to_string(),
            request.message_id.to_string(),
            request.via,
        ));
        if let Some(limits) = &self.limits {
            return limits.admit_message(request.source_identity, Instant::now());
        }
        if offered.len() > self.admit_up_to {
            return Err(PeerRefusal {
                reason: RefusalReason::RateLimited,
                retry_after: Duration::from_secs(1),
                window: RefusalWindow::Hour,
            });
        }
        Ok(())
    }

    fn deliver_peer(&self, message: PeerMessage) {
        self.delivered.lock().push(message);
    }

    fn file_peer(&self, message: PeerMessage) {
        self.filed.lock().push(message);
    }

    fn note_farewell(&self, farewell: Farewell) {
        self.farewells.lock().push(farewell);
    }

    fn local_destination(&self) -> Option<String> {
        Some(hash_of("local"))
    }

    fn inbox_staging(&self) -> Option<InboxStaging> {
        self.staging_root.clone().map(InboxStaging::new)
    }
}

#[derive(Default)]
struct CountingSink {
    messages: Mutex<Vec<InboundMessage>>,
}

impl InboundSink for CountingSink {
    fn deliver(&self, message: InboundMessage) -> Delivery {
        self.messages.lock().push(message);
        Delivery::Delivered
    }
}

#[test]
fn peer_routing_recomputes_the_source_destination_and_drops_untrusted() {
    crate::testing::install_log_collector();
    let identity = hash_of("id-peer-route");
    let origin = OriginName([6u8; NAME_HASH_LEN]);
    let destination = destination_address(
        &origin.0,
        &AddressHash::new_from_hex_string(&identity).unwrap(),
    )
    .to_hex_string();
    let other_origin = OriginName([9u8; NAME_HASH_LEN]);
    let (trust, _tmp) = TrustList::default()
        .destination(&destination, &identity)
        .open("peer-routing");
    let surface = Arc::new(RecordingSurface::default());
    let inner = CountingSink::default();
    let routing = PeerRouting {
        trust: &trust,
        surface: Some(surface.clone() as Arc<dyn PeerSurface>),
        inner: &inner,
    };
    let message =
        OutboundPeer::new(PeerKind::Message, "stored\u{1b}[2J words", None, None, None).unwrap();

    let stored = peer_lxmf_message(&message, &origin);
    routing.deliver(inbound(
        stored.fields.clone(),
        None,
        Some(stored.content.clone()),
        &identity,
    ));
    let from_untrusted_instance = peer_lxmf_message(&message, &other_origin);
    routing.deliver(inbound(
        from_untrusted_instance.fields.clone(),
        None,
        Some(from_untrusted_instance.content.clone()),
        &identity,
    ));
    routing.deliver(inbound(
        stored.fields.clone(),
        None,
        Some(stored.content.clone()),
        &hash_of("stranger"),
    ));
    routing.deliver(inbound(
        Some(Value::Map(vec![(
            Value::from(FIELD_CUSTOM_TYPE),
            Value::from(PEER_MESSAGE_TYPE),
        )])),
        None,
        None,
        &identity,
    ));
    routing.deliver(inbound(
        Some(Value::Map(vec![])),
        None,
        Some(b"plain lxmf".to_vec()),
        &identity,
    ));

    let delivered = surface.delivered.lock();
    assert_eq!(
        delivered.len(),
        1,
        "only the trusted instance's message lands"
    );
    assert_eq!(delivered[0].source_identity, identity);
    assert_eq!(delivered[0].source_destination, destination);
    assert_eq!(delivered[0].destination, hash_of("local"));
    assert_eq!(delivered[0].via, PeerVia::StoreAndForward);
    assert_eq!(delivered[0].message_id, message.id);
    assert_eq!(delivered[0].content, "stored words");
    drop(delivered);
    assert_eq!(
        inner.messages.lock().len(),
        1,
        "only the plain message reaches the inner sink"
    );
    let logs = crate::testing::debug_snapshot();
    assert!(
        logs.iter().any(|line| line
            == &format!(
                "Propagated message from {} dropped: instance {} is not trusted",
                &identity[..8],
                &destination_address(
                    &other_origin.0,
                    &AddressHash::new_from_hex_string(&identity).unwrap()
                )
                .to_hex_string()[..8]
            )),
        "{logs:#?}"
    );
    assert!(logs.iter().any(|line| line
        == &format!(
            "Propagated peer message from {} dropped: custom data is missing or not a map",
            &identity[..8]
        )));
    assert!(
        !logs
            .iter()
            .any(|line| line.contains(&identity) || line.contains(&destination)),
        "the routing logs short hashes only"
    );

    let gone = PeerRouting {
        trust: &trust,
        surface: None,
        inner: &inner,
    };
    gone.deliver(inbound(
        stored.fields.clone(),
        None,
        Some(stored.content),
        &identity,
    ));
    assert_eq!(surface.delivered.lock().len(), 1);
    assert_eq!(
        inner.messages.lock().len(),
        1,
        "a peer message never falls through to the inner sink"
    );
}

/// A farewell from a trusted instance that arrives store-and-forward is taken as
/// presence: it is noted as a departure at the time it was stamped, through the
/// store-and-forward route, and is neither filed nor offered for admission. A plain
/// bulletin on the same route still lands.
#[test]
fn a_stored_farewell_is_taken_as_presence_and_a_plain_stored_bulletin_still_lands() {
    let identity = hash_of("id-stored-farewell");
    let origin = OriginName([5u8; NAME_HASH_LEN]);
    let destination = destination_address(
        &origin.0,
        &AddressHash::new_from_hex_string(&identity).unwrap(),
    )
    .to_hex_string();
    let (trust, _tmp) = TrustList::default()
        .destination(&destination, &identity)
        .open("peer-routing-farewell");
    let surface = Arc::new(RecordingSurface::default());
    let inner = CountingSink::default();
    let routing = PeerRouting {
        trust: &trust,
        surface: Some(surface.clone() as Arc<dyn PeerSurface>),
        inner: &inner,
    };
    let farewell = farewell_message().unwrap();
    assert!(is_farewell(farewell.kind, farewell.fields.as_ref()));
    let stored = peer_lxmf_message(&farewell, &origin);

    routing.deliver(inbound(
        stored.fields.clone(),
        None,
        Some(stored.content.clone()),
        &identity,
    ));

    assert!(surface.delivered.lock().is_empty());
    assert!(surface.filed.lock().is_empty());
    let farewells = surface.farewells.lock().clone();
    assert_eq!(farewells.len(), 1, "{farewells:?}");
    assert_eq!(farewells[0].source_destination, destination);
    assert_eq!(farewells[0].message_id, farewell.id);
    assert_eq!(farewells[0].via, PeerVia::StoreAndForward);
    assert_eq!(
        farewells[0].sent_at,
        UNIX_EPOCH + Duration::from_secs(1_700_000_000)
    );
    assert_eq!(
        surface.offered(),
        0,
        "a farewell is not offered for admission"
    );
    assert!(inner.messages.lock().is_empty());

    let bulletin = peer_lxmf_message(&outbound(PeerKind::Bulletin, "news"), &origin);
    routing.deliver(inbound(
        bulletin.fields.clone(),
        None,
        Some(bulletin.content.clone()),
        &identity,
    ));
    assert_eq!(surface.delivered.lock().len(), 1);
}

/// The farewell with `fields` in place of its own, sent as it is: the sender's caps
/// are not applied.
fn farewell_with_fields(fields: serde_json::Value) -> OutboundPeer {
    OutboundPeer {
        fields: Some(fields),
        ..farewell_message().unwrap()
    }
}

/// `presence: leaving` padded so the fields encode to exactly `len` bytes of msgpack.
fn padded_farewell_fields(len: usize) -> serde_json::Value {
    let padded =
        |pad: usize| serde_json::json!({ "presence": PRESENCE_LEAVING, "pad": "x".repeat(pad) });
    let encoded = |fields: &serde_json::Value| packed_len(&rmpv_from_json(fields));
    let overhead = encoded(&padded(1_000)) - 1_000;
    let fields = padded(len - overhead);
    assert_eq!(encoded(&fields), len, "a str16 header from 256 bytes up");
    fields
}

/// `presence: leaving` at the top level beside a sibling whose leaf sits `depth`
/// levels deep, the fields map itself being the first level.
fn deep_farewell_fields(depth: usize) -> serde_json::Value {
    let deep = (0..depth - 2).fold(
        serde_json::json!("leaf"),
        |inner, _| serde_json::json!({ "n": inner }),
    );
    serde_json::json!({ "presence": PRESENCE_LEAVING, "deep": deep })
}

fn farewell_fields_over_the_caps() -> [(&'static str, serde_json::Value); 2] {
    [
        (
            "too large",
            padded_farewell_fields(PEER_FIELDS_MAX_BYTES + 1),
        ),
        ("too deep", deep_farewell_fields(PEER_FIELDS_MAX_DEPTH + 1)),
    ]
}

fn farewell_fields_at_the_caps() -> [(&'static str, serde_json::Value); 3] {
    [
        ("small", serde_json::json!({ "presence": PRESENCE_LEAVING })),
        (
            "at the size cap",
            padded_farewell_fields(PEER_FIELDS_MAX_BYTES),
        ),
        (
            "at the depth cap",
            deep_farewell_fields(PEER_FIELDS_MAX_DEPTH),
        ),
    ]
}

/// Fields that only say `presence: leaving` once receipt strips the zero-width
/// space out of their text.
fn farewell_fields_cleaned_into_a_farewell() -> [(&'static str, serde_json::Value); 2] {
    [
        (
            "zero-width in the value",
            serde_json::json!({ "presence": "leav\u{200B}ing" }),
        ),
        (
            "zero-width in the key",
            serde_json::json!({ "pre\u{200B}sence": PRESENCE_LEAVING }),
        ),
    ]
}

/// A trusted instance's routing for the farewell cap tests, with the destination it
/// recomputes for `origin`.
fn farewell_cap_trust(
    tag: &str,
    identity: &str,
    origin: &OriginName,
) -> (Arc<TrustStore>, String, TempDir) {
    let destination = destination_address(
        &origin.0,
        &AddressHash::new_from_hex_string(identity).unwrap(),
    )
    .to_hex_string();
    let (trust, tmp) = TrustList::default()
        .destination(&destination, identity)
        .open(tag);
    (trust, destination, tmp)
}

/// A stored bulletin saying `presence: leaving` in fields that break a cap loses
/// those fields on receipt, so it is an ordinary bulletin: offered for admission and
/// delivered without fields, and no departure is noted.
#[test]
fn a_stored_farewell_whose_fields_break_a_cap_lands_as_an_ordinary_bulletin() {
    let identity = hash_of("id-stored-farewell-over");
    let origin = OriginName([5u8; NAME_HASH_LEN]);
    let (trust, destination, _tmp) =
        farewell_cap_trust("peer-routing-farewell-over", &identity, &origin);
    let inner = CountingSink::default();
    for (case, fields) in farewell_fields_over_the_caps() {
        let surface = Arc::new(RecordingSurface::default());
        let routing = PeerRouting {
            trust: &trust,
            surface: Some(surface.clone() as Arc<dyn PeerSurface>),
            inner: &inner,
        };
        let out = farewell_with_fields(fields);
        let stored = peer_lxmf_message(&out, &origin);

        let delivery = routing.deliver(inbound(
            stored.fields.clone(),
            None,
            Some(stored.content.clone()),
            &identity,
        ));

        assert_eq!(delivery, Delivery::Delivered, "{case}");
        assert!(surface.farewells.lock().is_empty(), "{case}");
        assert_eq!(surface.offered(), 1, "{case}: admitted and counted");
        let delivered = surface.delivered.lock();
        assert_eq!(delivered.len(), 1, "{case}");
        assert_eq!(delivered[0].kind, PeerKind::Bulletin, "{case}");
        assert_eq!(delivered[0].message_id, out.id, "{case}");
        assert_eq!(delivered[0].source_destination, destination, "{case}");
        assert_eq!(delivered[0].fields, None, "{case}: the fields are dropped");
        assert!(surface.filed.lock().is_empty(), "{case}");
    }
    assert!(inner.messages.lock().is_empty());
}

/// A stored bulletin whose fields say `presence: leaving` only once cleaned is an
/// ordinary bulletin: offered for admission and delivered with its cleaned fields,
/// and no departure is noted.
#[test]
fn a_stored_bulletin_cleaned_into_a_farewell_lands_as_an_ordinary_bulletin() {
    let identity = hash_of("id-stored-farewell-cleaned");
    let origin = OriginName([5u8; NAME_HASH_LEN]);
    let (trust, destination, _tmp) =
        farewell_cap_trust("peer-routing-farewell-cleaned", &identity, &origin);
    let inner = CountingSink::default();
    for (case, fields) in farewell_fields_cleaned_into_a_farewell() {
        let surface = Arc::new(RecordingSurface::default());
        let routing = PeerRouting {
            trust: &trust,
            surface: Some(surface.clone() as Arc<dyn PeerSurface>),
            inner: &inner,
        };
        let kept = clean_fields(fields.clone()).unwrap();
        let out = farewell_with_fields(fields);
        let stored = peer_lxmf_message(&out, &origin);

        let delivery = routing.deliver(inbound(
            stored.fields.clone(),
            None,
            Some(stored.content.clone()),
            &identity,
        ));

        assert_eq!(delivery, Delivery::Delivered, "{case}");
        assert!(surface.farewells.lock().is_empty(), "{case}");
        assert_eq!(surface.offered(), 1, "{case}: admitted and counted");
        let delivered = surface.delivered.lock();
        assert_eq!(delivered.len(), 1, "{case}");
        assert_eq!(delivered[0].kind, PeerKind::Bulletin, "{case}");
        assert_eq!(delivered[0].message_id, out.id, "{case}");
        assert_eq!(delivered[0].source_destination, destination, "{case}");
        assert_eq!(delivered[0].fields, Some(kept), "{case}");
        assert!(surface.filed.lock().is_empty(), "{case}");
    }
    assert!(inner.messages.lock().is_empty());
}

/// A stored farewell whose fields stay within both caps, right up to the edge, is
/// still presence: noted, never offered, delivered or filed.
#[test]
fn a_stored_farewell_within_the_field_caps_is_still_presence() {
    let identity = hash_of("id-stored-farewell-at");
    let origin = OriginName([5u8; NAME_HASH_LEN]);
    let (trust, destination, _tmp) =
        farewell_cap_trust("peer-routing-farewell-at", &identity, &origin);
    let inner = CountingSink::default();
    for (case, fields) in farewell_fields_at_the_caps() {
        let surface = Arc::new(RecordingSurface::default());
        let routing = PeerRouting {
            trust: &trust,
            surface: Some(surface.clone() as Arc<dyn PeerSurface>),
            inner: &inner,
        };
        let out = farewell_with_fields(fields);
        let stored = peer_lxmf_message(&out, &origin);

        let delivery = routing.deliver(inbound(
            stored.fields.clone(),
            None,
            Some(stored.content.clone()),
            &identity,
        ));

        assert_eq!(delivery, Delivery::Presence, "{case}");
        let farewells = surface.farewells.lock();
        assert_eq!(farewells.len(), 1, "{case}: {farewells:?}");
        assert_eq!(farewells[0].message_id, out.id, "{case}");
        assert_eq!(farewells[0].source_destination, destination, "{case}");
        assert_eq!(surface.offered(), 0, "{case}: not admitted or counted");
        assert!(surface.delivered.lock().is_empty(), "{case}");
        assert!(surface.filed.lock().is_empty(), "{case}");
    }
    assert!(inner.messages.lock().is_empty());
}

/// Only a bulletin whose `fields.presence` is `leaving` is a farewell; the farewell
/// this node sends is one, with its fixed words.
#[test]
fn a_farewell_is_a_bulletin_whose_presence_is_leaving() {
    let leaving = serde_json::json!({ "presence": "leaving" });
    assert!(is_farewell(PeerKind::Bulletin, Some(&leaving)));
    for kind in [PeerKind::Message, PeerKind::Ask, PeerKind::Reply] {
        assert!(!is_farewell(kind, Some(&leaving)), "{kind:?}");
    }
    assert!(!is_farewell(PeerKind::Bulletin, None));
    assert!(!is_farewell(
        PeerKind::Bulletin,
        Some(&serde_json::json!({ "presence": "arriving" }))
    ));
    assert!(!is_farewell(
        PeerKind::Bulletin,
        Some(&serde_json::json!({ "presence": ["leaving"] }))
    ));

    let farewell = farewell_message().unwrap();
    assert_eq!(farewell.kind, PeerKind::Bulletin);
    assert_eq!(farewell.content, "leaving");
    assert_eq!(farewell.fields, Some(leaving));
    assert_eq!(FAREWELL_BUDGET, Duration::from_secs(2));
}

/// A trust list holding `identity` for all destinations and binding `origin` to
/// another identity, with a key-change recorder attached; the store's protection flag
/// is left at its default.
fn colliding_routing(
    tag: &str,
    identity: &str,
    origin: &OriginName,
) -> (Arc<TrustStore>, Arc<KeyChangeSurface>, String, TempDir) {
    let bound_to = hash_of("id-bound-elsewhere");
    let bound = destination_address(
        &origin.0,
        &AddressHash::new_from_hex_string(&bound_to).unwrap(),
    )
    .to_hex_string();
    let (trust, tmp) = TrustList::default()
        .identity(identity, true)
        .destination(&bound, &bound_to)
        .open(tag);
    let surface = Arc::new(KeyChangeSurface::default());
    trust.attach_surface(Arc::downgrade(&surface) as Weak<dyn KnockSurface>);
    (trust, surface, bound, tmp)
}

fn mark_on(trust: &TrustStore, bound: &str) -> Option<String> {
    trust
        .records()
        .into_iter()
        .find(|record| record.hash == bound)
        .and_then(|record| record.key_changed)
        .map(|mark| mark.seen_identity)
}

/// A stored message from an identity trusted for all destinations, naming an instance
/// bound to another identity, is judged as its link request would be: with collision
/// protection off it is delivered, the bound record is marked with the sender as the
/// identity seen, and the human gets one warning.
#[test]
fn a_stored_message_from_a_trusted_for_all_identity_over_a_colliding_record_is_delivered_with_a_warning()
 {
    let identity = hash_of("id-rotated-stored");
    let origin = OriginName([7u8; NAME_HASH_LEN]);
    let (trust, notes, bound, _tmp) =
        colliding_routing("peer-routing-collision-served", &identity, &origin);
    let surface = Arc::new(RecordingSurface::default());
    let inner = CountingSink::default();
    let routing = PeerRouting {
        trust: &trust,
        surface: Some(surface.clone() as Arc<dyn PeerSurface>),
        inner: &inner,
    };
    let stored = peer_lxmf_message(&outbound(PeerKind::Message, "stored"), &origin);

    routing.deliver(inbound(
        stored.fields.clone(),
        None,
        Some(stored.content.clone()),
        &identity,
    ));

    let delivered = surface.delivered.lock();
    assert_eq!(delivered.len(), 1, "{delivered:#?}");
    assert_eq!(delivered[0].source_identity, identity);
    assert_eq!(delivered[0].via, PeerVia::StoreAndForward);
    drop(delivered);
    assert_eq!(mark_on(&trust, &bound), Some(identity.clone()));
    let texts = notes.texts();
    assert_eq!(texts.len(), 1, "{texts:#?}");
    assert!(texts[0].starts_with("warning: "), "{}", texts[0]);
    assert!(texts[0].contains("is served"), "{}", texts[0]);
}

/// The same message under collision protection is dropped as any untrusted instance's
/// is, the record is marked all the same, and the human gets the error.
#[test]
fn collision_protection_refuses_a_stored_message_over_a_colliding_record_with_an_error() {
    crate::testing::install_log_collector();
    let identity = hash_of("id-rotated-refused");
    let origin = OriginName([8u8; NAME_HASH_LEN]);
    let (trust, notes, bound, _tmp) =
        colliding_routing("peer-routing-collision-refused", &identity, &origin);
    trust.set_collision_protection(true);
    let surface = Arc::new(RecordingSurface::default());
    let inner = CountingSink::default();
    let routing = PeerRouting {
        trust: &trust,
        surface: Some(surface.clone() as Arc<dyn PeerSurface>),
        inner: &inner,
    };
    let stored = peer_lxmf_message(&outbound(PeerKind::Message, "stored"), &origin);

    routing.deliver(inbound(
        stored.fields.clone(),
        None,
        Some(stored.content.clone()),
        &identity,
    ));

    assert!(surface.delivered.lock().is_empty());
    assert_eq!(surface.offered(), 0, "admission is never asked");
    assert!(inner.messages.lock().is_empty());
    let dest8 = &destination_address(
        &origin.0,
        &AddressHash::new_from_hex_string(&identity).unwrap(),
    )
    .to_hex_string()[..8];
    let expected = format!(
        "Propagated message from {} dropped: instance {dest8} is not trusted",
        &identity[..8]
    );
    let logs = crate::testing::debug_snapshot();
    assert!(logs.contains(&expected), "{logs:#?}");
    assert_eq!(mark_on(&trust, &bound), Some(identity.clone()));
    let texts = notes.texts();
    assert_eq!(texts.len(), 1, "{texts:#?}");
    assert!(texts[0].starts_with("error: "), "{}", texts[0]);
    assert!(texts[0].contains("is refused"), "{}", texts[0]);
}

/// The store-and-forward message path judges a presence-only rotation as the link
/// does. The sender is trusted for all destinations and names an instance no record
/// carries but the peer table holds under another identity trusted for all
/// destinations. Under `mesh.collision_protection` the message is dropped as any
/// untrusted instance's is, admission is never asked, the human gets one `error:` line
/// naming both identities, nothing is marked (there is no record to mark) and
/// `trust.yaml` keeps its bytes; with protection off the same message is delivered and
/// the path adds no line of its own (the warning for that mode is the announce path's).
#[test]
fn a_stored_message_over_an_instance_heard_under_another_trusted_for_all_identity_is_refused_under_protection()
 {
    crate::testing::install_log_collector();
    let sender = hash_of("id-sender-now");
    let earlier = hash_of("id-heard-earlier");
    let origin = OriginName([0x5b_u8; NAME_HASH_LEN]);
    let (trust, tmp) = TrustList::default()
        .identity(&sender, true)
        .identity(&earlier, true)
        .open("peer-routing-presence-collision-protected");
    let notes = Arc::new(KeyChangeSurface::default());
    trust.attach_surface(Arc::downgrade(&notes) as Weak<dyn KnockSurface>);
    let peers = Arc::new(
        crate::mesh::peers::PeerTable::load(tmp.path.join("peers.json"), SystemTime::now())
            .unwrap(),
    );
    trust.attach_presence(Arc::downgrade(&peers) as Weak<dyn crate::mesh::trust::InstancePresence>);
    let earlier_destination = destination_address(
        &origin.0,
        &AddressHash::new_from_hex_string(&earlier).unwrap(),
    )
    .to_hex_string();
    peers.observe(
        crate::mesh::peers::PeerSighting {
            destination_hash: earlier_destination,
            identity_hash: earlier.clone(),
            name_hash: hex_lower(&origin.0),
            public_key: None,
            display_name: None,
            protocol_version: 1,
        },
        SystemTime::now(),
    );
    let sender_destination = destination_address(
        &origin.0,
        &AddressHash::new_from_hex_string(&sender).unwrap(),
    )
    .to_hex_string();
    let before = std::fs::read(trust.path()).unwrap();
    trust.set_collision_protection(true);
    let (surface, inner) = recorders();

    deliver_stored(&trust, &surface, &inner, &sender, &origin, "first");

    assert!(surface.delivered.lock().is_empty());
    assert_eq!(surface.offered(), 0, "admission is never asked");
    assert!(inner.messages.lock().is_empty());
    let expected = format!(
        "Propagated message from {} dropped: instance {} is not trusted",
        &sender[..8],
        &sender_destination[..8]
    );
    let logs = crate::testing::debug_snapshot();
    assert!(logs.contains(&expected), "{logs:#?}");
    assert!(
        trust
            .records()
            .iter()
            .all(|record| record.key_changed.is_none()),
        "{:#?}",
        trust.records()
    );
    assert_eq!(std::fs::read(trust.path()).unwrap(), before);
    let texts = notes.texts();
    assert_eq!(texts.len(), 1, "{texts:#?}");
    let text = &texts[0];
    assert!(text.starts_with("error: "), "{text}");
    assert!(text.contains(&earlier), "{text}");
    assert!(text.contains(&sender), "{text}");
    assert!(text.contains("is refused when it asks"), "{text}");
    assert!(text.contains("nothing is marked"), "{text}");
    assert!(
        text.contains(&format!(".mesh access trust session {sender_destination}")),
        "{text}"
    );

    deliver_stored(&trust, &surface, &inner, &sender, &origin, "second");
    assert!(
        surface.delivered.lock().is_empty(),
        "the refusal holds per message"
    );
    assert_eq!(notes.texts().len(), 1, "the line is earned once");

    trust.set_collision_protection(false);
    deliver_stored(&trust, &surface, &inner, &sender, &origin, "third");
    let delivered = surface.delivered.lock();
    assert_eq!(delivered.len(), 1, "{delivered:#?}");
    assert_eq!(delivered[0].content, "third");
    assert_eq!(delivered[0].source_identity, sender);
    drop(delivered);
    assert_eq!(
        notes.texts().len(),
        1,
        "protection off: the message path adds no line of its own: {:#?}",
        notes.texts()
    );
    assert!(
        trust
            .records()
            .iter()
            .all(|record| record.key_changed.is_none())
    );
    assert_eq!(std::fs::read(trust.path()).unwrap(), before);
}

/// Recorders for what a routing hands the surface and the inner sink.
fn recorders() -> (Arc<RecordingSurface>, Arc<CountingSink>) {
    (
        Arc::new(RecordingSurface::default()),
        Arc::new(CountingSink::default()),
    )
}

fn deliver_stored(
    trust: &TrustStore,
    surface: &Arc<RecordingSurface>,
    inner: &Arc<CountingSink>,
    identity: &str,
    origin: &OriginName,
    content: &str,
) {
    let routing = PeerRouting {
        trust,
        surface: Some(surface.clone() as Arc<dyn PeerSurface>),
        inner: inner.as_ref(),
    };
    let stored = peer_lxmf_message(&outbound(PeerKind::Message, content), origin);
    routing.deliver(inbound(
        stored.fields.clone(),
        None,
        Some(stored.content.clone()),
        identity,
    ));
}

/// The mark is first-wins: a second stored message from the same rotated identity over
/// the already-marked record is delivered like the first and the human is not told
/// again.
#[test]
fn a_second_stored_message_over_a_marked_record_is_delivered_and_warns_no_more() {
    let identity = hash_of("id-rotated-twice");
    let origin = OriginName([9u8; NAME_HASH_LEN]);
    let (trust, notes, bound, _tmp) =
        colliding_routing("peer-routing-collision-twice", &identity, &origin);
    let (surface, inner) = recorders();

    deliver_stored(&trust, &surface, &inner, &identity, &origin, "first");
    deliver_stored(&trust, &surface, &inner, &identity, &origin, "second");

    let delivered = surface.delivered.lock();
    assert_eq!(delivered.len(), 2, "{delivered:#?}");
    assert_eq!(delivered[0].content, "first");
    assert_eq!(delivered[1].content, "second");
    drop(delivered);
    assert!(inner.messages.lock().is_empty());
    assert_eq!(mark_on(&trust, &bound), Some(identity.clone()));
    let texts = notes.texts();
    assert_eq!(texts.len(), 1, "one line per record: {texts:#?}");
    assert!(texts[0].starts_with("warning: "), "{}", texts[0]);
}

/// An explicit destination allow admits in either mode: the sender's own recomputed
/// destination is on the list, so the old record it supersedes is no collision: the
/// message is delivered under protection too, nothing is marked and nobody is told.
#[test]
fn an_explicit_destination_allow_admits_a_stored_message_under_protection_without_a_mark() {
    for protection in [false, true] {
        let identity = hash_of("id-rotated-allowed");
        let origin = OriginName([10u8; NAME_HASH_LEN]);
        let bound_to = hash_of("id-bound-elsewhere");
        let old = destination_address(
            &origin.0,
            &AddressHash::new_from_hex_string(&bound_to).unwrap(),
        )
        .to_hex_string();
        let new = destination_address(
            &origin.0,
            &AddressHash::new_from_hex_string(&identity).unwrap(),
        )
        .to_hex_string();
        let (trust, _tmp) = TrustList::default()
            .destination(&new, &identity)
            .destination(&old, &bound_to)
            .open("peer-routing-collision-allowed");
        trust.set_collision_protection(protection);
        let notes = Arc::new(KeyChangeSurface::default());
        trust.attach_surface(Arc::downgrade(&notes) as Weak<dyn KnockSurface>);
        let (surface, inner) = recorders();

        deliver_stored(&trust, &surface, &inner, &identity, &origin, "allowed");

        let delivered = surface.delivered.lock();
        assert_eq!(
            delivered.len(),
            1,
            "protection {protection}: {delivered:#?}"
        );
        assert_eq!(delivered[0].source_destination, new);
        drop(delivered);
        assert_eq!(mark_on(&trust, &old), None, "protection {protection}");
        assert_eq!(mark_on(&trust, &new), None, "protection {protection}");
        assert!(
            notes.texts().is_empty(),
            "protection {protection}: {:#?}",
            notes.texts()
        );
    }
}

/// A blocked identity is silence before any record is touched: its stored message over
/// a colliding record is dropped, the record stays clean and the human hears nothing.
#[test]
fn a_blocked_identitys_stored_message_over_a_colliding_record_marks_nothing() {
    let identity = hash_of("id-rotated-blocked");
    let origin = OriginName([11u8; NAME_HASH_LEN]);
    let bound_to = hash_of("id-bound-elsewhere");
    let bound = destination_address(
        &origin.0,
        &AddressHash::new_from_hex_string(&bound_to).unwrap(),
    )
    .to_hex_string();
    let (trust, tmp) = TrustList::default()
        .block(&identity)
        .destination(&bound, &bound_to)
        .open("peer-routing-collision-blocked");
    let notes = Arc::new(KeyChangeSurface::default());
    trust.attach_surface(Arc::downgrade(&notes) as Weak<dyn KnockSurface>);
    let trust_path = crate::mesh::mesh_config_dir(&tmp.path).join("trust.yaml");
    let before = std::fs::read(&trust_path).unwrap();
    let (surface, inner) = recorders();

    deliver_stored(&trust, &surface, &inner, &identity, &origin, "blocked");

    assert!(surface.delivered.lock().is_empty());
    assert_eq!(surface.offered(), 0);
    assert!(inner.messages.lock().is_empty());
    assert_eq!(mark_on(&trust, &bound), None);
    assert!(notes.texts().is_empty(), "{:#?}", notes.texts());
    assert_eq!(
        std::fs::read(&trust_path).unwrap(),
        before,
        "trust.yaml untouched"
    );
}

/// A stranger (no record at all) is silenced before the destination tier on the
/// store-and-forward path: its stored message over a colliding record is dropped and
/// the path neither marks nor tells; the announce is where a stranger's collision is
/// caught.
#[test]
fn a_strangers_stored_message_over_a_colliding_record_is_silent() {
    let identity = hash_of("id-rotated-stranger");
    let origin = OriginName([12u8; NAME_HASH_LEN]);
    let bound_to = hash_of("id-bound-elsewhere");
    let bound = destination_address(
        &origin.0,
        &AddressHash::new_from_hex_string(&bound_to).unwrap(),
    )
    .to_hex_string();
    let (trust, _tmp) = TrustList::default()
        .destination(&bound, &bound_to)
        .open("peer-routing-collision-stranger");
    let notes = Arc::new(KeyChangeSurface::default());
    trust.attach_surface(Arc::downgrade(&notes) as Weak<dyn KnockSurface>);
    let (surface, inner) = recorders();

    deliver_stored(&trust, &surface, &inner, &identity, &origin, "stranger");

    assert!(surface.delivered.lock().is_empty());
    assert_eq!(surface.offered(), 0);
    assert!(inner.messages.lock().is_empty());
    assert_eq!(
        mark_on(&trust, &bound),
        None,
        "a stranger's stored message marked the record; surfaced: {:#?}",
        notes.texts()
    );
    assert!(notes.texts().is_empty(), "{:#?}", notes.texts());
}

/// No collision, no write: a trusted sender whose instance is on no record leaves
/// `trust.yaml` byte for byte and surfaces nothing.
#[test]
fn a_non_colliding_stored_message_writes_no_trust_file_and_tells_nobody() {
    let identity = hash_of("id-plain-sender");
    let origin = OriginName([13u8; NAME_HASH_LEN]);
    let (trust, tmp) = TrustList::default()
        .identity(&identity, true)
        .open("peer-routing-no-collision");
    let notes = Arc::new(KeyChangeSurface::default());
    trust.attach_surface(Arc::downgrade(&notes) as Weak<dyn KnockSurface>);
    let trust_path = crate::mesh::mesh_config_dir(&tmp.path).join("trust.yaml");
    let before = std::fs::read(&trust_path).unwrap();
    let (surface, inner) = recorders();

    deliver_stored(&trust, &surface, &inner, &identity, &origin, "plain");

    assert_eq!(surface.delivered.lock().len(), 1);
    assert!(notes.texts().is_empty(), "{:#?}", notes.texts());
    assert_eq!(
        std::fs::read(&trust_path).unwrap(),
        before,
        "trust.yaml untouched"
    );
}

/// Deny wins first, and a collision is marked in every case: a sender whose own
/// recomputed destination is denied, naming an instance bound to another identity, has
/// its stored message dropped, the bound record marked and one error surfaced.
#[test]
fn a_denied_senders_stored_message_over_a_colliding_record_is_dropped_marked_and_an_error() {
    let identity = hash_of("id-rotated-denied");
    let origin = OriginName([14u8; NAME_HASH_LEN]);
    let bound_to = hash_of("id-bound-elsewhere");
    let bound = destination_address(
        &origin.0,
        &AddressHash::new_from_hex_string(&bound_to).unwrap(),
    )
    .to_hex_string();
    let denied = destination_address(
        &origin.0,
        &AddressHash::new_from_hex_string(&identity).unwrap(),
    )
    .to_hex_string();
    let (trust, _tmp) = TrustList::default()
        .identity(&identity, true)
        .deny(&denied)
        .destination(&bound, &bound_to)
        .open("peer-routing-collision-denied");
    let notes = Arc::new(KeyChangeSurface::default());
    trust.attach_surface(Arc::downgrade(&notes) as Weak<dyn KnockSurface>);
    let (surface, inner) = recorders();

    deliver_stored(&trust, &surface, &inner, &identity, &origin, "denied");

    assert!(surface.delivered.lock().is_empty());
    assert_eq!(surface.offered(), 0);
    assert!(inner.messages.lock().is_empty());
    assert_eq!(mark_on(&trust, &bound), Some(identity.clone()));
    let texts = notes.texts();
    assert_eq!(texts.len(), 1, "{texts:#?}");
    assert!(texts[0].starts_with("error: "), "{}", texts[0]);
    assert!(texts[0].contains("is refused"), "{}", texts[0]);
}

/// The standing gate sits before the protection flag: a stranger's stored message over
/// a colliding record is dropped in either mode, nothing is marked, `trust.yaml` is
/// byte for byte, the human hears nothing, and the drop is logged as an unknown
/// identity rather than an untrusted instance.
#[test]
fn a_strangers_stored_message_is_silent_in_either_mode_and_leaves_trust_yaml_alone() {
    crate::testing::install_log_collector();
    for protection in [false, true] {
        let identity = hash_of("id-rotated-stranger-2");
        let origin = OriginName([15u8; NAME_HASH_LEN]);
        let bound_to = hash_of("id-bound-elsewhere");
        let bound = destination_address(
            &origin.0,
            &AddressHash::new_from_hex_string(&bound_to).unwrap(),
        )
        .to_hex_string();
        let (trust, tmp) = TrustList::default()
            .destination(&bound, &bound_to)
            .open("peer-routing-collision-stranger-modes");
        trust.set_collision_protection(protection);
        let notes = Arc::new(KeyChangeSurface::default());
        trust.attach_surface(Arc::downgrade(&notes) as Weak<dyn KnockSurface>);
        let trust_path = crate::mesh::mesh_config_dir(&tmp.path).join("trust.yaml");
        let before = std::fs::read(&trust_path).unwrap();
        let (surface, inner) = recorders();

        deliver_stored(&trust, &surface, &inner, &identity, &origin, "stranger");

        assert!(
            surface.delivered.lock().is_empty(),
            "protection {protection}"
        );
        assert_eq!(surface.offered(), 0, "protection {protection}");
        assert!(inner.messages.lock().is_empty(), "protection {protection}");
        assert_eq!(mark_on(&trust, &bound), None, "protection {protection}");
        assert!(
            notes.texts().is_empty(),
            "protection {protection}: {:#?}",
            notes.texts()
        );
        assert_eq!(
            std::fs::read(&trust_path).unwrap(),
            before,
            "protection {protection}: trust.yaml untouched"
        );
        let expected = format!(
            "Propagated message from {} dropped: unknown identity",
            &identity[..8]
        );
        let logs = crate::testing::debug_snapshot();
        assert!(
            logs.contains(&expected),
            "protection {protection}: {logs:#?}"
        );
    }
}

/// The drops before the verdict each log their own line: a signer whose hash does not
/// parse is dropped as a malformed peer message, and a blocked identity's message is
/// dropped as blocked under its kind. Neither reaches the surface or the inner sink.
#[test]
fn a_stored_message_from_a_malformed_or_blocked_signer_is_dropped_with_its_own_line() {
    crate::testing::install_log_collector();
    let origin = OriginName([18u8; NAME_HASH_LEN]);
    let malformed = "malformed-signer";
    let blocked = hash_of("zq-blocked-sender");
    let (trust, _tmp) = TrustList::default()
        .block(&blocked)
        .open("peer-routing-pre-verdict-drops");
    let (surface, inner) = recorders();
    let routing = PeerRouting {
        trust: &trust,
        surface: Some(surface.clone() as Arc<dyn PeerSurface>),
        inner: inner.as_ref(),
    };
    let stored = peer_lxmf_message(&outbound(PeerKind::Message, "dropped"), &origin);

    for signer in [malformed, blocked.as_str()] {
        let delivery = routing.deliver(inbound(
            stored.fields.clone(),
            None,
            Some(stored.content.clone()),
            signer,
        ));
        assert_eq!(delivery, Delivery::Dropped, "{signer}");
    }

    assert!(surface.delivered.lock().is_empty());
    assert_eq!(surface.offered(), 0);
    assert!(inner.messages.lock().is_empty());
    let logs = crate::testing::debug_snapshot();
    let expected = format!(
        "Propagated peer message from {} dropped: the signer's hash is malformed",
        &malformed[..8]
    );
    assert!(logs.contains(&expected), "{logs:#?}");
    let expected = format!(
        "Propagated message from {} dropped: blocked identity",
        &blocked[..8]
    );
    assert!(logs.contains(&expected), "{logs:#?}");
}

/// The mark comes before the refusal returns: under collision protection a stored
/// message over a colliding record comes back dropped with the bound record already
/// marked, and the drop is logged as an untrusted instance.
#[test]
fn a_refused_stored_message_over_a_colliding_record_is_marked_and_then_dropped() {
    crate::testing::install_log_collector();
    let identity = hash_of("zq-marked-then-dropped");
    let origin = OriginName([19u8; NAME_HASH_LEN]);
    let (trust, _notes, bound, _tmp) =
        colliding_routing("peer-routing-mark-then-drop", &identity, &origin);
    trust.set_collision_protection(true);
    let (surface, inner) = recorders();
    let routing = PeerRouting {
        trust: &trust,
        surface: Some(surface.clone() as Arc<dyn PeerSurface>),
        inner: inner.as_ref(),
    };
    let stored = peer_lxmf_message(&outbound(PeerKind::Message, "refused"), &origin);

    let delivery = routing.deliver(inbound(
        stored.fields.clone(),
        None,
        Some(stored.content.clone()),
        &identity,
    ));

    assert_eq!(delivery, Delivery::Dropped);
    assert_eq!(mark_on(&trust, &bound), Some(identity.clone()));
    assert!(surface.delivered.lock().is_empty());
    assert_eq!(surface.offered(), 0);
    let dest8 = &destination_address(
        &origin.0,
        &AddressHash::new_from_hex_string(&identity).unwrap(),
    )
    .to_hex_string()[..8];
    let expected = format!(
        "Propagated message from {} dropped: instance {dest8} is not trusted",
        &identity[..8]
    );
    let logs = crate::testing::debug_snapshot();
    assert!(logs.contains(&expected), "{logs:#?}");
}

/// The store-and-forward twin of the link path's identity-changed refusal: an identity
/// trusted for its own instance only, whose stored message names an instance bound to
/// another identity, passes the standing gate, is refused by the verdict, marks the
/// bound record with itself as the identity seen and earns the human one error, in
/// either mode, since protection only widens what an all-destinations identity is
/// refused. Its own grant is untouched: the next stored message under its own instance
/// is delivered and the human is not told again.
#[test]
fn a_destination_tier_senders_stored_message_naming_a_foreign_instance_is_refused_marked_and_an_error()
 {
    for protection in [false, true] {
        let sender = hash_of("id-standing-elsewhere");
        let shared = OriginName([16u8; NAME_HASH_LEN]);
        let own = OriginName([17u8; NAME_HASH_LEN]);
        let bound_to = hash_of("id-bound-elsewhere");
        let bound = destination_address(
            &shared.0,
            &AddressHash::new_from_hex_string(&bound_to).unwrap(),
        )
        .to_hex_string();
        let own_destination =
            destination_address(&own.0, &AddressHash::new_from_hex_string(&sender).unwrap())
                .to_hex_string();
        let (trust, _tmp) = TrustList::default()
            .destination(&bound, &bound_to)
            .destination(&own_destination, &sender)
            .open("peer-routing-collision-standing");
        trust.set_collision_protection(protection);
        let notes = Arc::new(KeyChangeSurface::default());
        trust.attach_surface(Arc::downgrade(&notes) as Weak<dyn KnockSurface>);
        let (surface, inner) = recorders();

        deliver_stored(&trust, &surface, &inner, &sender, &shared, "foreign");

        assert!(
            surface.delivered.lock().is_empty(),
            "protection {protection}"
        );
        assert_eq!(surface.offered(), 0, "protection {protection}");
        assert!(inner.messages.lock().is_empty(), "protection {protection}");
        assert_eq!(
            mark_on(&trust, &bound),
            Some(sender.clone()),
            "protection {protection}: the bound record is marked with the sender"
        );
        assert_eq!(
            mark_on(&trust, &own_destination),
            None,
            "protection {protection}: the sender's own record is not marked"
        );
        let texts = notes.texts();
        assert_eq!(texts.len(), 1, "protection {protection}: {texts:#?}");
        assert!(texts[0].starts_with("error: "), "{}", texts[0]);
        assert!(texts[0].contains("is refused"), "{}", texts[0]);

        deliver_stored(&trust, &surface, &inner, &sender, &own, "mine");

        let delivered = surface.delivered.lock();
        assert_eq!(
            delivered.len(),
            1,
            "protection {protection}: {delivered:#?}"
        );
        assert_eq!(delivered[0].content, "mine");
        assert_eq!(delivered[0].source_destination, own_destination);
        drop(delivered);
        assert_eq!(
            notes.texts().len(),
            1,
            "protection {protection}: no second line: {:#?}",
            notes.texts()
        );
    }
}

/// A session-only grant is standing too: the standing gate on the store-and-forward
/// path lets a peer trusted with `.mesh trust --session` through, its stored message is
/// delivered under its own instance, and the file the session never wrote to stays
/// byte for byte.
#[test]
fn a_session_trusted_senders_stored_message_passes_the_standing_gate() {
    use crate::mesh::peers::{PeerSighting, PeerTable};
    use crate::mesh::test_support::MeshOn;

    let key = PrivateIdentity::new_from_rand(OsRng);
    let identity = key.address_hash().to_hex_string();
    let origin = OriginName([18u8; NAME_HASH_LEN]);
    let destination = destination_address(&origin.0, key.address_hash()).to_hex_string();
    let (trust, tmp) = TrustList::default().open("peer-routing-session-standing");
    let notes = Arc::new(KeyChangeSurface::default());
    trust.attach_surface(Arc::downgrade(&notes) as Weak<dyn KnockSurface>);
    let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_790_000_100);
    let peers = Arc::new(PeerTable::load(tmp.path.join("peers.json"), now).unwrap());
    peers.observe(
        PeerSighting {
            destination_hash: destination.clone(),
            identity_hash: identity.clone(),
            name_hash: hex_lower(&origin.0),
            public_key: None,
            display_name: Some("Bob".to_string()),
            protocol_version: 1,
        },
        now,
    );
    let (surface, inner) = recorders();

    deliver_stored(&trust, &surface, &inner, &identity, &origin, "before");
    assert!(
        surface.delivered.lock().is_empty(),
        "a stranger until the session grant"
    );

    let trust_path = crate::mesh::mesh_config_dir(&tmp.path).join("trust.yaml");
    let before = std::fs::read(&trust_path).unwrap();
    trust
        .trust_destination_for_session(&MeshOn(peers, Mutex::new(Vec::new())), &destination, now)
        .unwrap();
    assert_eq!(std::fs::read(&trust_path).unwrap(), before);

    deliver_stored(&trust, &surface, &inner, &identity, &origin, "after");

    let delivered = surface.delivered.lock();
    assert_eq!(delivered.len(), 1, "{delivered:#?}");
    assert_eq!(delivered[0].content, "after");
    assert_eq!(delivered[0].source_destination, destination);
    assert_eq!(delivered[0].via, PeerVia::StoreAndForward);
    drop(delivered);
    assert!(notes.texts().is_empty(), "{:#?}", notes.texts());
    assert_eq!(
        std::fs::read(&trust_path).unwrap(),
        before,
        "a session grant never reaches the file"
    );
}

/// Admission is asked before a message is delivered on either path, with the
/// sender, its instance, the id and the path, so a refused sender never reaches
/// `deliver_peer`: over the link it hears `Throttled` instead of the
/// acknowledgement and nothing is filed; off a propagation node the message is
/// filed with `file_peer` and the surface owes the sender the typed reply.
#[tokio::test]
async fn both_inbound_paths_ask_admission_before_delivering() {
    let identity = PrivateIdentity::new_from_rand(OsRng);
    let identity_hex = identity.address_hash().to_hex_string();
    let origin = OriginName([6u8; NAME_HASH_LEN]);
    let destination = destination_address(&origin.0, identity.address_hash()).to_hex_string();
    let surface = Arc::new(RecordingSurface::admitting(1));
    let handler = PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
    let request = |content: &str| {
        let out = OutboundPeer::new(PeerKind::Ask, content, None, None, None).unwrap();
        let body = to_request_body(&out, 1_700_000_000.0);
        (
            out.id.clone(),
            AdmittedRequest {
                link_id: LinkId::new_from_rand(OsRng),
                identity: *identity.as_identity(),
                destination_hash: AddressHash::new_from_hex_string(&destination).unwrap(),
                request_id: RequestId::from([1u8; 16]),
                path_hash: PathHash::of(MESSAGE_PATH),
                body_bytes: pack(&body),
                body,
            },
        )
    };

    let (first_id, first) = request("first");
    match handler.handle(first).await {
        Reply::Value(value) | Reply::Settled { value, .. } => {
            assert!(is_received_reply(&value, &first_id), "{value}")
        }
        Reply::Code(code) => panic!("the first message is refused: {code:?}"),
        Reply::Silent => panic!("the first message is not acknowledged"),
    }
    let (second_id, second) = request("second");
    assert!(matches!(
        handler.handle(second).await,
        Reply::Code(RefusalCode::Throttled)
    ));
    assert_eq!(
        *surface.offered.lock(),
        [
            (
                identity_hex.clone(),
                destination.clone(),
                first_id,
                PeerVia::Direct
            ),
            (
                identity_hex.clone(),
                destination.clone(),
                second_id,
                PeerVia::Direct
            ),
        ]
    );
    assert_eq!(surface.delivered.lock().len(), 1);
    assert_eq!(surface.delivered.lock()[0].content, "first");
    assert!(surface.filed.lock().is_empty());

    let (trust, _tmp) = TrustList::default()
        .destination(&destination, &identity_hex)
        .open("peer-routing-admission");
    let inner = CountingSink::default();
    let routing = PeerRouting {
        trust: &trust,
        surface: Some(surface.clone() as Arc<dyn PeerSurface>),
        inner: &inner,
    };
    let out = outbound(PeerKind::Message, "stored");
    let stored = peer_lxmf_message(&out, &origin);
    routing.deliver(inbound(
        stored.fields.clone(),
        None,
        Some(stored.content.clone()),
        &identity_hex,
    ));
    assert_eq!(surface.offered(), 3);
    assert_eq!(
        surface.offered.lock()[2],
        (
            identity_hex.clone(),
            destination.clone(),
            out.id.clone(),
            PeerVia::StoreAndForward
        )
    );
    assert_eq!(
        surface.delivered.lock().len(),
        1,
        "a refused propagated message never reaches deliver_peer"
    );
    let filed = surface.filed.lock();
    assert_eq!(filed.len(), 1);
    assert_eq!(filed[0].message_id, out.id);
    assert_eq!(filed[0].content, "stored");
    assert_eq!(filed[0].via, PeerVia::StoreAndForward);
    drop(filed);
    assert!(inner.messages.lock().is_empty());

    let fresh = Arc::new(RecordingSurface::admitting(1));
    let routing = PeerRouting {
        trust: &trust,
        surface: Some(fresh.clone() as Arc<dyn PeerSurface>),
        inner: &inner,
    };
    for _ in 0..2 {
        routing.deliver(inbound(
            stored.fields.clone(),
            None,
            Some(stored.content.clone()),
            &identity_hex,
        ));
    }
    assert_eq!(fresh.offered(), 2);
    assert_eq!(fresh.delivered.lock().len(), 1);
    assert_eq!(fresh.filed.lock().len(), 1);
}

/// A link message without `ts` is acknowledged and delivered; its clock reads zero,
/// as a non-finite one does.
#[tokio::test]
async fn a_link_message_without_ts_is_acked_and_delivered_with_a_zero_clock() {
    let identity = PrivateIdentity::new_from_rand(OsRng);
    let origin = OriginName([6u8; NAME_HASH_LEN]);
    let destination = destination_address(&origin.0, identity.address_hash()).to_hex_string();
    let surface = Arc::new(RecordingSurface::admitting(1));
    let handler = PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
    let out = OutboundPeer::new(PeerKind::Ask, "no clock", None, None, None).unwrap();
    let Value::Map(mut entries) = to_request_body(&out, 1_700_000_000.0) else {
        unreachable!()
    };
    entries.retain(|(key, _)| key.as_str() != Some("ts"));
    let body = Value::Map(entries);
    let request = AdmittedRequest {
        link_id: LinkId::new_from_rand(OsRng),
        identity: *identity.as_identity(),
        destination_hash: AddressHash::new_from_hex_string(&destination).unwrap(),
        request_id: RequestId::from([1u8; 16]),
        path_hash: PathHash::of(MESSAGE_PATH),
        body_bytes: pack(&body),
        body,
    };

    match handler.handle(request).await {
        Reply::Value(value) | Reply::Settled { value, .. } => {
            assert!(is_received_reply(&value, &out.id), "{value}")
        }
        Reply::Code(code) => panic!("a message without ts is refused: {code:?}"),
        Reply::Silent => panic!("a message without ts is not acknowledged"),
    }
    let delivered = surface.delivered.lock();
    assert_eq!(delivered.len(), 1, "{delivered:#?}");
    assert_eq!(delivered[0].message_id, out.id);
    assert_eq!(delivered[0].content, "no clock");
    assert_eq!(delivered[0].timestamp, 0.0);
}

/// A farewell on a link is acknowledged by id and noted with its sender and the time
/// it arrived, before admission: a surface that would refuse every sender still takes
/// it, and nothing is delivered, filed or counted.
#[tokio::test]
async fn a_link_farewell_is_acked_and_noted_before_admission_and_never_filed() {
    let identity = PrivateIdentity::new_from_rand(OsRng);
    let origin = OriginName([6u8; NAME_HASH_LEN]);
    let destination = destination_address(&origin.0, identity.address_hash()).to_hex_string();
    let surface = Arc::new(RecordingSurface::admitting(0));
    let handler = PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
    let out = farewell_message().unwrap();
    let body = to_request_body(&out, 1_700_000_000.0);
    let request = AdmittedRequest {
        link_id: LinkId::new_from_rand(OsRng),
        identity: *identity.as_identity(),
        destination_hash: AddressHash::new_from_hex_string(&destination).unwrap(),
        request_id: RequestId::from([1u8; 16]),
        path_hash: PathHash::of(MESSAGE_PATH),
        body_bytes: pack(&body),
        body,
    };
    let before = SystemTime::now();

    match handler.handle(request).await {
        Reply::Value(value) | Reply::Settled { value, .. } => {
            assert!(is_received_reply(&value, &out.id), "{value}")
        }
        Reply::Code(code) => panic!("a farewell is refused: {code:?}"),
        Reply::Silent => panic!("a farewell is not acknowledged"),
    }
    let farewells = surface.farewells.lock();
    assert_eq!(farewells.len(), 1, "{farewells:#?}");
    assert_eq!(
        farewells[0].source_identity,
        identity.address_hash().to_hex_string()
    );
    assert_eq!(farewells[0].source_destination, destination);
    assert_eq!(farewells[0].message_id, out.id);
    assert!(farewells[0].received_at >= before);
    assert!(farewells[0].received_at <= SystemTime::now());
    assert_eq!(
        surface.offered(),
        0,
        "a farewell is not admitted or counted"
    );
    assert!(surface.delivered.lock().is_empty());
    assert!(surface.filed.lock().is_empty());
}

/// A farewell from a sender already at 60 of its 60 messages this hour is presence
/// on both routes, against a real limiter: noted, neither refused nor filed, and the
/// window still reads 60. A plain message on each route is then refused, so the
/// limiter is shown to be the one asked.
#[tokio::test]
async fn a_farewell_at_the_hourly_limit_is_presence_on_both_routes_and_never_counted() {
    let identity = PrivateIdentity::new_from_rand(OsRng);
    let identity_hex = identity.address_hash().to_hex_string();
    let origin = OriginName([6u8; NAME_HASH_LEN]);
    let destination = destination_address(&origin.0, identity.address_hash()).to_hex_string();
    let (trust, _tmp) = TrustList::default()
        .destination(&destination, &identity_hex)
        .open("peer-routing-farewell-at-limit");
    let limits = Arc::new(PeerLimits::new(PeerLimitConfig {
        messages_per_hour: 60,
        ..PeerLimitConfig::default()
    }));
    for n in 0..60 {
        assert!(
            limits.admit_message(&identity_hex, Instant::now()).is_ok(),
            "message {n}"
        );
    }
    let messages = || {
        limits
            .window_of(&identity_hex, Instant::now())
            .unwrap()
            .messages
    };
    assert_eq!(messages(), 60);
    let surface = Arc::new(RecordingSurface::default().with_limits(limits.clone()));
    let handler = PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
    let over_link = |out: &OutboundPeer| {
        let body = to_request_body(out, 1_700_000_000.0);
        AdmittedRequest {
            link_id: LinkId::new_from_rand(OsRng),
            identity: *identity.as_identity(),
            destination_hash: AddressHash::new_from_hex_string(&destination).unwrap(),
            request_id: RequestId::from([1u8; 16]),
            path_hash: PathHash::of(MESSAGE_PATH),
            body_bytes: pack(&body),
            body,
        }
    };
    let inner = CountingSink::default();
    let routing = PeerRouting {
        trust: &trust,
        surface: Some(surface.clone() as Arc<dyn PeerSurface>),
        inner: &inner,
    };
    let stored = |out: &OutboundPeer| {
        let lxmf = peer_lxmf_message(out, &origin);
        routing.deliver(inbound(
            lxmf.fields,
            None,
            Some(lxmf.content),
            &identity_hex,
        ))
    };

    let link_farewell = farewell_message().unwrap();
    match handler.handle(over_link(&link_farewell)).await {
        Reply::Value(value) | Reply::Settled { value, .. } => {
            assert!(is_received_reply(&value, &link_farewell.id), "{value}")
        }
        Reply::Code(code) => panic!("a farewell at the limit is refused: {code:?}"),
        Reply::Silent => panic!("a farewell at the limit is not acknowledged"),
    }
    let stored_farewell = farewell_message().unwrap();
    assert!(matches!(stored(&stored_farewell), Delivery::Presence));

    let farewells = surface.farewells.lock().clone();
    assert_eq!(
        farewells
            .iter()
            .map(|farewell| (farewell.message_id.as_str(), farewell.via))
            .collect::<Vec<_>>(),
        [
            (link_farewell.id.as_str(), PeerVia::Direct),
            (stored_farewell.id.as_str(), PeerVia::StoreAndForward),
        ]
    );
    assert_eq!(surface.offered(), 0, "neither farewell reaches the limiter");
    assert!(surface.delivered.lock().is_empty());
    assert!(surface.filed.lock().is_empty());
    assert_eq!(messages(), 60);

    let plain = outbound(PeerKind::Message, "over the limit");
    assert!(matches!(
        handler.handle(over_link(&plain)).await,
        Reply::Code(RefusalCode::Throttled)
    ));
    stored(&plain);
    assert_eq!(surface.offered(), 2);
    assert!(surface.delivered.lock().is_empty());
    assert_eq!(surface.filed.lock().len(), 1);
    assert_eq!(messages(), 60);
}

/// `out` as a `/message` request from a fresh identity's instance under `origin`.
fn link_request(out: &OutboundPeer, origin: &OriginName) -> AdmittedRequest {
    let identity = PrivateIdentity::new_from_rand(OsRng);
    let destination = destination_address(&origin.0, identity.address_hash());
    let body = to_request_body(out, 1_700_000_000.0);
    AdmittedRequest {
        link_id: LinkId::new_from_rand(OsRng),
        identity: *identity.as_identity(),
        destination_hash: destination,
        request_id: RequestId::from([1u8; 16]),
        path_hash: PathHash::of(MESSAGE_PATH),
        body_bytes: pack(&body),
        body,
    }
}

/// A worker's work inbox: records what it is handed and answers `decision`.
struct RecordingWorkInbox {
    routed: Mutex<Vec<(PeerMessage, Origin)>>,
    decision: IntakeDecision,
}

impl WorkInbox for RecordingWorkInbox {
    fn route(&self, message: PeerMessage, origin: Origin) -> IntakeDecision {
        self.routed.lock().push((message, origin));
        self.decision.clone()
    }

    fn reply_owed(&self, _task_id: &str, _reply_id: &str) -> bool {
        true
    }

    fn reply_settled(&self, _task_id: &str, _reply_id: &str) {}
}

/// `inner` on a worker: everything but the work inbox and its followups is delegated
/// to it.
struct WorkerSurface {
    inner: RecordingSurface,
    inbox: Arc<RecordingWorkInbox>,
    followups: Mutex<Vec<(WorkRequester, Followup)>>,
}

impl WorkerSurface {
    fn new(inner: RecordingSurface, decision: IntakeDecision) -> Self {
        Self {
            inner,
            inbox: Arc::new(RecordingWorkInbox {
                routed: Mutex::new(Vec::new()),
                decision,
            }),
            followups: Mutex::new(Vec::new()),
        }
    }

    fn routed(&self) -> Vec<(PeerMessage, Origin)> {
        self.inbox.routed.lock().clone()
    }

    fn followups(&self) -> Vec<(WorkRequester, Followup)> {
        self.followups.lock().clone()
    }
}

impl PeerSurface for WorkerSurface {
    fn admit_peer_message(&self, request: &PeerAdmission) -> Result<(), PeerRefusal> {
        self.inner.admit_peer_message(request)
    }

    fn deliver_peer(&self, message: PeerMessage) {
        self.inner.deliver_peer(message);
    }

    fn file_peer(&self, message: PeerMessage) {
        self.inner.file_peer(message);
    }

    fn note_farewell(&self, farewell: Farewell) {
        self.inner.note_farewell(farewell);
    }

    fn local_destination(&self) -> Option<String> {
        self.inner.local_destination()
    }

    fn work_inbox(&self) -> Option<Arc<dyn WorkInbox>> {
        Some(self.inbox.clone())
    }

    fn send_work_followup(self: Arc<Self>, requester: WorkRequester, followup: Followup) {
        self.followups.lock().push((requester, followup));
    }
}

fn acked() -> IntakeDecision {
    IntakeDecision::Acked {
        ack_id: "ack-1".to_string(),
        followup: None,
    }
}

fn reply_followup() -> Followup {
    Followup {
        reply: OutboundPeer::new(PeerKind::Reply, "taken on", None, Some("q-1"), None).unwrap(),
        refusal: None,
    }
}

fn acked_with_followup() -> IntakeDecision {
    IntakeDecision::Acked {
        ack_id: "ack-1".to_string(),
        followup: Some(Box::new(reply_followup())),
    }
}

fn owed_followup(decision: &IntakeDecision) -> &Followup {
    match decision {
        IntakeDecision::Acked {
            followup: Some(followup),
            ..
        } => followup,
        other => panic!("no followup is owed: {other:?}"),
    }
}

fn task_out() -> OutboundPeer {
    OutboundPeer::new(PeerKind::Task, "build it", None, Some("q-1"), None).unwrap()
}

fn cancel_out(cancel: serde_json::Value) -> OutboundPeer {
    OutboundPeer::new(
        PeerKind::Message,
        "stop",
        None,
        Some("t-1"),
        Some(serde_json::json!({ "work": { "cancel": cancel } })),
    )
    .unwrap()
}

/// The sender `lxmf_data` stores as: `hash_of("s")` under origin 7.
fn stored_sender() -> (OriginName, String) {
    (OriginName([7u8; NAME_HASH_LEN]), hash_of("s"))
}

/// A trust list that allows the instance `stored_sender` names.
fn trusting_stored_sender(tag: &str) -> (Arc<TrustStore>, TempDir) {
    let (origin, identity) = stored_sender();
    let destination = destination_address(
        &origin.0,
        &AddressHash::new_from_hex_string(&identity).unwrap(),
    )
    .to_hex_string();
    TrustList::default()
        .destination(&destination, &identity)
        .open(tag)
}

/// `out` as `stored_sender` would store it on a propagation node.
fn stored(out: &OutboundPeer) -> InboundMessage {
    let (origin, identity) = stored_sender();
    let stored = peer_lxmf_message(out, &origin);
    inbound(stored.fields, stored.title, Some(stored.content), &identity)
}

/// `request` with its body's kind replaced by `kind`.
fn with_kind(mut request: AdmittedRequest, kind: &str) -> AdmittedRequest {
    let Value::Map(entries) = &mut request.body else {
        unreachable!()
    };
    set_entry(entries, "kind", Value::from(kind));
    request.body_bytes = pack(&request.body);
    request
}

async fn worker_link_reply(decision: IntakeDecision, out: &OutboundPeer) -> Reply {
    let surface = Arc::new(WorkerSurface::new(RecordingSurface::default(), decision));
    let handler = PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
    handler.handle(link_request(out, &stored_sender().0)).await
}

fn worker_stored_delivery(decision: IntakeDecision, out: &OutboundPeer) -> Delivery {
    let surface = Arc::new(WorkerSurface::new(RecordingSurface::default(), decision));
    let (trust, _tmp) = trusting_stored_sender("work-inbox-decision");
    let inner = CountingSink::default();
    PeerRouting {
        trust: &trust,
        surface: Some(surface as Arc<dyn PeerSurface>),
        inner: &inner,
    }
    .deliver(stored(out))
}

/// Without a work inbox a `task` is refused exactly as an unknown kind is, on both
/// routes and before admission: `InvalidData` (0xf4) on a link, dropped as malformed
/// when fetched, and never counted against the sender.
#[tokio::test]
async fn a_task_without_a_work_inbox_is_refused_as_an_unknown_kind_on_both_routes_uncounted() {
    let surface = Arc::new(RecordingSurface::default());
    let handler = PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
    let task = task_out();
    let origin = stored_sender().0;

    let Reply::Code(task_code) = handler.handle(link_request(&task, &origin)).await else {
        panic!("a task over a link is not refused");
    };
    let Reply::Code(unknown_code) = handler
        .handle(with_kind(link_request(&task, &origin), "shout"))
        .await
    else {
        panic!("an unknown kind over a link is not refused");
    };
    assert_eq!(task_code, RefusalCode::InvalidData);
    assert_eq!(pack(&task_code.to_wire()), pack(&unknown_code.to_wire()));
    assert_eq!(pack(&task_code.to_wire()), vec![0xcc, 0xf4]);

    let (trust, _tmp) = trusting_stored_sender("task-without-work-inbox");
    let inner = CountingSink::default();
    let routing = PeerRouting {
        trust: &trust,
        surface: Some(surface.clone() as Arc<dyn PeerSurface>),
        inner: &inner,
    };
    let stored_task = stored(&task);
    let stored_unknown = lxmf_data(PeerKind::Message, |data| {
        set_entry(data, "kind", Value::from("shout"));
    });
    assert_eq!(
        decode_received_peer_lxmf(&stored_task).0,
        PeerLxmf::Malformed("kind is missing or unknown")
    );
    assert_eq!(
        decode_received_peer_lxmf(&stored_task).0,
        decode_received_peer_lxmf(&stored_unknown).0
    );
    assert_eq!(routing.deliver(stored_task), Delivery::Dropped);
    assert_eq!(routing.deliver(stored_unknown), Delivery::Dropped);

    assert_eq!(surface.offered(), 0, "never counted");
    assert!(surface.delivered.lock().is_empty());
    assert!(surface.filed.lock().is_empty());
    assert!(inner.messages.lock().is_empty());
}

/// On a worker a `task` is counted once by admission and handed to the work inbox on
/// both routes with its `in_reply_to` dropped, never delivered or filed. The link
/// acknowledges the id the inbox names.
#[tokio::test]
async fn a_task_on_a_worker_is_counted_once_and_routed_to_the_work_inbox_on_both_routes() {
    let surface = Arc::new(WorkerSurface::new(RecordingSurface::default(), acked()));
    let handler = PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
    let task = task_out();
    let before = SystemTime::now();

    match handler
        .handle(link_request(&task, &stored_sender().0))
        .await
    {
        Reply::Value(value) => assert!(is_received_reply(&value, "ack-1"), "{value}"),
        Reply::Settled { .. } | Reply::Code(_) | Reply::Silent => panic!("not acknowledged"),
    }
    assert_eq!(surface.inner.offered(), 1);
    let routed = surface.routed();
    assert_eq!(routed.len(), 1);
    let (message, origin) = &routed[0];
    assert_eq!(
        (
            message.kind,
            message.message_id.as_str(),
            message.in_reply_to.as_deref()
        ),
        (PeerKind::Task, task.id.as_str(), None)
    );
    assert_eq!(message.via, PeerVia::Direct);
    assert_eq!(origin.via, PeerVia::Direct);
    assert!(origin.received_at >= before);

    let (trust, _tmp) = trusting_stored_sender("task-on-worker");
    let inner = CountingSink::default();
    let routing = PeerRouting {
        trust: &trust,
        surface: Some(surface.clone() as Arc<dyn PeerSurface>),
        inner: &inner,
    };
    assert_eq!(routing.deliver(stored(&task)), Delivery::Delivered);
    assert_eq!(surface.inner.offered(), 2);
    let routed = surface.routed();
    assert_eq!(routed.len(), 2);
    let (message, origin) = &routed[1];
    assert_eq!(
        (
            message.kind,
            message.message_id.as_str(),
            message.in_reply_to.as_deref()
        ),
        (PeerKind::Task, task.id.as_str(), None)
    );
    assert_eq!(origin.via, PeerVia::StoreAndForward);
    assert!(origin.received_at >= before);

    assert!(surface.inner.delivered.lock().is_empty());
    assert!(surface.inner.filed.lock().is_empty());
}

/// A task from a sender admission refuses never reaches the work inbox: the link
/// answers `Throttled`, and a fetched one is filed as any refused message is.
#[tokio::test]
async fn a_task_admission_refuses_never_reaches_the_work_inbox() {
    let surface = Arc::new(WorkerSurface::new(RecordingSurface::admitting(0), acked()));
    let handler = PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
    let task = task_out();

    assert!(matches!(
        handler
            .handle(link_request(&task, &stored_sender().0))
            .await,
        Reply::Code(RefusalCode::Throttled)
    ));
    let (trust, _tmp) = trusting_stored_sender("task-refused-on-worker");
    let inner = CountingSink::default();
    let routing = PeerRouting {
        trust: &trust,
        surface: Some(surface.clone() as Arc<dyn PeerSurface>),
        inner: &inner,
    };
    assert_eq!(routing.deliver(stored(&task)), Delivery::Delivered);

    assert_eq!(surface.inner.offered(), 2);
    assert!(surface.routed().is_empty());
    assert_eq!(surface.inner.filed.lock().len(), 1);
    assert!(surface.inner.delivered.lock().is_empty());
}

/// On a worker the hourly message budget, a real limiter here, is spent by task bodies
/// and cancel notices alike: once it is, the next task and the next cancel notice are
/// refused `Throttled` on their link and never reach the work inbox.
#[tokio::test]
async fn the_hourly_message_budget_counts_tasks_and_cancel_notices_on_a_worker() {
    let identity = PrivateIdentity::new_from_rand(OsRng);
    let identity_hex = identity.address_hash().to_hex_string();
    let origin = OriginName([6u8; NAME_HASH_LEN]);
    let destination = destination_address(&origin.0, identity.address_hash());
    let limits = Arc::new(PeerLimits::new(PeerLimitConfig {
        messages_per_hour: 2,
        ..PeerLimitConfig::default()
    }));
    let surface = Arc::new(WorkerSurface::new(
        RecordingSurface::default().with_limits(limits.clone()),
        acked(),
    ));
    let handler = PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
    let over_link = |out: &OutboundPeer| {
        let body = to_request_body(out, 1_700_000_000.0);
        AdmittedRequest {
            link_id: LinkId::new_from_rand(OsRng),
            identity: *identity.as_identity(),
            destination_hash: destination,
            request_id: RequestId::from([1u8; 16]),
            path_hash: PathHash::of(MESSAGE_PATH),
            body_bytes: pack(&body),
            body,
        }
    };
    let cancel = || cancel_out(serde_json::Value::Bool(true));

    for within in [task_out(), cancel()] {
        match handler.handle(over_link(&within)).await {
            Reply::Value(value) => assert!(is_received_reply(&value, "ack-1"), "{value}"),
            Reply::Settled { .. } | Reply::Code(_) | Reply::Silent => {
                panic!("{:?} within the budget is not acknowledged", within.kind)
            }
        }
    }
    for over in [task_out(), cancel()] {
        assert!(
            matches!(
                handler.handle(over_link(&over)).await,
                Reply::Code(RefusalCode::Throttled)
            ),
            "{:?} over the budget is not throttled",
            over.kind
        );
    }

    let routed: Vec<PeerKind> = surface
        .routed()
        .iter()
        .map(|(message, _)| message.kind)
        .collect();
    assert_eq!(routed, [PeerKind::Task, PeerKind::Message]);
    assert_eq!(
        limits
            .window_of(&identity_hex, Instant::now())
            .unwrap()
            .messages,
        2
    );
}

/// A message answering a task with `fields.work.cancel: true` is a cancel notice: a
/// worker hands it to the work inbox on both routes. A node without one delivers it as
/// an ordinary message, and so does a worker when `cancel` is anything but `true`.
#[tokio::test]
async fn a_cancel_notice_reaches_the_work_inbox_on_a_worker_and_is_ordinary_elsewhere() {
    let cancel = cancel_out(serde_json::Value::Bool(true));
    let origin = stored_sender().0;

    let worker = Arc::new(WorkerSurface::new(RecordingSurface::default(), acked()));
    let handler = PeerMessageHandler::new(Arc::downgrade(&worker) as Weak<dyn PeerSurface>);
    match handler.handle(link_request(&cancel, &origin)).await {
        Reply::Value(value) => assert!(is_received_reply(&value, "ack-1"), "{value}"),
        Reply::Settled { .. } | Reply::Code(_) | Reply::Silent => panic!("not acknowledged"),
    }
    let (trust, _tmp) = trusting_stored_sender("cancel-notice");
    let inner = CountingSink::default();
    let routing = PeerRouting {
        trust: &trust,
        surface: Some(worker.clone() as Arc<dyn PeerSurface>),
        inner: &inner,
    };
    assert_eq!(routing.deliver(stored(&cancel)), Delivery::Delivered);
    let routed = worker.routed();
    assert_eq!(
        routed
            .iter()
            .map(|(message, origin)| (
                message.kind,
                message.message_id.as_str(),
                message.in_reply_to.as_deref(),
                origin.via
            ))
            .collect::<Vec<_>>(),
        vec![
            (
                PeerKind::Message,
                cancel.id.as_str(),
                Some("t-1"),
                PeerVia::Direct
            ),
            (
                PeerKind::Message,
                cancel.id.as_str(),
                Some("t-1"),
                PeerVia::StoreAndForward
            ),
        ]
    );
    assert_eq!(worker.inner.offered(), 2);
    assert!(worker.inner.delivered.lock().is_empty());

    let not_a_cancel = cancel_out(serde_json::Value::from("true"));
    match handler.handle(link_request(&not_a_cancel, &origin)).await {
        Reply::Value(value) => assert!(is_received_reply(&value, &not_a_cancel.id), "{value}"),
        Reply::Settled { .. } | Reply::Code(_) | Reply::Silent => panic!("not acknowledged"),
    }
    assert_eq!(worker.routed().len(), 2);
    assert_eq!(worker.inner.delivered.lock().len(), 1);

    let plain = Arc::new(RecordingSurface::default());
    let handler = PeerMessageHandler::new(Arc::downgrade(&plain) as Weak<dyn PeerSurface>);
    match handler.handle(link_request(&cancel, &origin)).await {
        Reply::Value(value) => assert!(is_received_reply(&value, &cancel.id), "{value}"),
        Reply::Settled { .. } | Reply::Code(_) | Reply::Silent => panic!("not acknowledged"),
    }
    let routing = PeerRouting {
        trust: &trust,
        surface: Some(plain.clone() as Arc<dyn PeerSurface>),
        inner: &inner,
    };
    assert_eq!(routing.deliver(stored(&cancel)), Delivery::Delivered);
    let delivered = plain.delivered.lock();
    assert_eq!(delivered.len(), 2);
    for message in delivered.iter() {
        assert_eq!(message.kind, PeerKind::Message);
        assert_eq!(message.in_reply_to.as_deref(), Some("t-1"));
        assert_eq!(
            message.fields,
            Some(serde_json::json!({ "work": { "cancel": true } }))
        );
    }
}

/// A worker hands only tasks and cancel notices to its work inbox: a plain message and
/// an ask in a thread that carries tasks are delivered as ordinary peer messages on both
/// routes.
#[tokio::test]
async fn a_message_or_ask_in_a_task_thread_is_ordinary_on_a_worker() {
    let worker = Arc::new(WorkerSurface::new(RecordingSurface::default(), acked()));
    let handler = PeerMessageHandler::new(Arc::downgrade(&worker) as Weak<dyn PeerSurface>);
    let origin = stored_sender().0;
    let in_thread = |kind: PeerKind| {
        OutboundPeer::new(kind, "how is it going", None, None, None)
            .unwrap()
            .with_thread(Some("th-task".to_string()))
            .unwrap()
    };
    let task = OutboundPeer::new(PeerKind::Task, "build it", None, None, None)
        .unwrap()
        .with_thread(Some("th-task".to_string()))
        .unwrap();
    handler.handle(link_request(&task, &origin)).await;
    assert_eq!(worker.routed().len(), 1);

    let (trust, _tmp) = trusting_stored_sender("worker-thread-messages");
    let inner = CountingSink::default();
    let routing = PeerRouting {
        trust: &trust,
        surface: Some(worker.clone() as Arc<dyn PeerSurface>),
        inner: &inner,
    };
    let mut sent = Vec::new();
    for kind in [PeerKind::Message, PeerKind::Ask] {
        let direct = in_thread(kind);
        match handler.handle(link_request(&direct, &origin)).await {
            Reply::Value(value) | Reply::Settled { value, .. } => {
                assert!(is_received_reply(&value, &direct.id), "{value}")
            }
            Reply::Code(_) | Reply::Silent => panic!("{kind:?} is not acknowledged"),
        }
        let stored_one = in_thread(kind);
        assert_eq!(routing.deliver(stored(&stored_one)), Delivery::Delivered);
        sent.extend([direct.id, stored_one.id]);
    }

    assert_eq!(
        worker.routed().len(),
        1,
        "only the task reached the work inbox"
    );
    let delivered: Vec<String> = worker
        .inner
        .delivered
        .lock()
        .iter()
        .map(|message| message.message_id.clone())
        .collect();
    assert_eq!(delivered, sent);
}

/// The work inbox's decision sets the answer: on a link `Silent` leaves the task
/// unacknowledged, `Refuse` answers `InvalidData` and `Acked` acknowledges the id it
/// names; a fetched task the inbox silences is dropped, any other is delivered.
#[tokio::test]
async fn the_work_inbox_decision_sets_the_link_reply_and_the_stored_delivery() {
    let task = task_out();
    let refuse = IntakeDecision::Refuse(CoreRefusal::unknown_kind());

    assert!(matches!(
        worker_link_reply(IntakeDecision::Silent, &task).await,
        Reply::Silent
    ));
    assert!(matches!(
        worker_link_reply(refuse.clone(), &task).await,
        Reply::Code(RefusalCode::InvalidData)
    ));
    match worker_link_reply(acked(), &task).await {
        Reply::Value(value) => assert!(is_received_reply(&value, "ack-1"), "{value}"),
        Reply::Settled { .. } | Reply::Code(_) | Reply::Silent => panic!("not acknowledged"),
    }

    assert_eq!(
        worker_stored_delivery(IntakeDecision::Silent, &task),
        Delivery::Dropped
    );
    assert_eq!(worker_stored_delivery(refuse, &task), Delivery::Delivered);
    assert_eq!(worker_stored_delivery(acked(), &task), Delivery::Delivered);
}

/// The refusal a worker's intake gives a task from a trusted identity holding no work
/// grant goes out on a link as the very bytes a node that predates work sends for an
/// unknown kind.
#[tokio::test]
async fn a_worker_refusing_an_ungranted_task_sends_the_bytes_a_v1_node_sends_for_an_unknown_kind() {
    let task = task_out();
    let Reply::Code(worker_code) =
        worker_link_reply(IntakeDecision::Refuse(CoreRefusal::unknown_kind()), &task).await
    else {
        panic!("the worker does not refuse the task");
    };
    let v1 = Arc::new(RecordingSurface::default());
    let handler = PeerMessageHandler::new(Arc::downgrade(&v1) as Weak<dyn PeerSurface>);
    let Reply::Code(v1_code) = handler
        .handle(with_kind(link_request(&task, &stored_sender().0), "shout"))
        .await
    else {
        panic!("an unknown kind over a link is not refused");
    };

    assert_eq!(pack(&worker_code.to_wire()), pack(&v1_code.to_wire()));
    assert_eq!(pack(&worker_code.to_wire()), vec![0xcc, 0xf4]);
}

/// On a link the followup waits on the acknowledgement: the reply is settled, and the
/// followup goes to the surface once, when the acknowledgement is sent, to the instance
/// that sent the task.
#[tokio::test]
async fn a_followup_on_a_link_goes_once_the_acknowledgement_is_sent() {
    let surface = Arc::new(WorkerSurface::new(
        RecordingSurface::default(),
        acked_with_followup(),
    ));
    let handler = PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);

    let Reply::Settled { value, settlement } = handler
        .handle(link_request(&task_out(), &stored_sender().0))
        .await
    else {
        panic!("an acknowledgement owing a followup is not settled");
    };
    assert!(is_received_reply(&value, "ack-1"), "{value}");
    assert!(surface.followups().is_empty(), "sent before the ack");

    settlement.sent();
    let followups = surface.followups();
    assert_eq!(followups.len(), 1);
    let (requester, followup) = &followups[0];
    let (task, _) = &surface.routed()[0];
    assert_eq!(
        (
            requester.identity.as_str(),
            requester.destination.as_str(),
            requester.via
        ),
        (
            task.source_identity.as_str(),
            task.source_destination.as_str(),
            PeerVia::Direct
        )
    );
    assert_eq!(followup, owed_followup(&surface.inbox.decision));
}

/// An acknowledgement that never went out still sends its followup: the task is held,
/// and the sender's resend is acknowledged with nothing more.
#[tokio::test]
async fn a_followup_on_a_link_goes_once_even_when_the_acknowledgement_is_not_sent() {
    let surface = Arc::new(WorkerSurface::new(
        RecordingSurface::default(),
        acked_with_followup(),
    ));
    let handler = PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);

    let reply = handler
        .handle(link_request(&task_out(), &stored_sender().0))
        .await;
    assert!(matches!(reply, Reply::Settled { .. }));
    assert!(surface.followups().is_empty());
    drop(reply);
    assert_eq!(surface.followups().len(), 1);
}

/// Store-and-forward has no acknowledgement to wait on, so the followup goes once, as
/// the inbox decides, to the instance the stored task names.
#[test]
fn a_followup_by_store_and_forward_goes_once() {
    let surface = Arc::new(WorkerSurface::new(
        RecordingSurface::default(),
        acked_with_followup(),
    ));
    let (trust, _tmp) = trusting_stored_sender("work-followup-stored");
    let inner = CountingSink::default();
    let routing = PeerRouting {
        trust: &trust,
        surface: Some(surface.clone() as Arc<dyn PeerSurface>),
        inner: &inner,
    };

    assert_eq!(routing.deliver(stored(&task_out())), Delivery::Delivered);
    let followups = surface.followups();
    assert_eq!(followups.len(), 1);
    let (requester, followup) = &followups[0];
    let (task, _) = &surface.routed()[0];
    assert_eq!(requester.identity, stored_sender().1);
    assert_eq!(requester.destination, task.source_destination);
    assert_eq!(requester.via, PeerVia::StoreAndForward);
    assert_eq!(followup, owed_followup(&surface.inbox.decision));
}

/// A task the inbox silences, refuses or acknowledges with nothing owed sends no
/// followup on either route.
#[tokio::test]
async fn no_followup_is_sent_unless_the_inbox_owes_one() {
    let task = task_out();
    for decision in [
        IntakeDecision::Silent,
        IntakeDecision::Refuse(CoreRefusal::unknown_kind()),
        acked(),
    ] {
        let surface = Arc::new(WorkerSurface::new(
            RecordingSurface::default(),
            decision.clone(),
        ));
        let handler = PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
        let reply = handler
            .handle(link_request(&task, &stored_sender().0))
            .await;
        assert!(!matches!(reply, Reply::Settled { .. }), "{decision:?}");
        drop(reply);

        let (trust, _tmp) = trusting_stored_sender("work-no-followup");
        let inner = CountingSink::default();
        PeerRouting {
            trust: &trust,
            surface: Some(surface.clone() as Arc<dyn PeerSurface>),
            inner: &inner,
        }
        .deliver(stored(&task));

        assert_eq!(surface.routed().len(), 2, "{decision:?}");
        assert!(surface.followups().is_empty(), "{decision:?}");
    }
}

#[test]
fn a_cancel_notice_is_a_message_naming_what_it_answers_with_work_cancel_exactly_true() {
    let cancel = serde_json::json!({ "work": { "cancel": true } });
    assert!(is_cancel_notice(
        PeerKind::Message,
        Some("t-1"),
        Some(&cancel)
    ));
    assert!(!is_cancel_notice(PeerKind::Message, None, Some(&cancel)));
    assert!(!is_cancel_notice(
        PeerKind::Reply,
        Some("t-1"),
        Some(&cancel)
    ));
    assert!(!is_cancel_notice(
        PeerKind::Task,
        Some("t-1"),
        Some(&cancel)
    ));
    assert!(!is_cancel_notice(PeerKind::Message, Some("t-1"), None));
    for fields in [
        serde_json::json!({ "work": { "cancel": false } }),
        serde_json::json!({ "work": { "cancel": "true" } }),
        serde_json::json!({ "work": { "cancel": 1 } }),
        serde_json::json!({ "work": true }),
        serde_json::json!({ "cancel": true }),
    ] {
        assert!(
            !is_cancel_notice(PeerKind::Message, Some("t-1"), Some(&fields)),
            "{fields}"
        );
    }
}

/// `accepted` and `failed` read as the worker-lifecycle dispositions on both routes; a
/// word this build does not know still reads as `Answered`.
#[test]
fn accepted_and_failed_dispositions_decode_and_an_unknown_one_reads_as_answered() {
    for (name, expect) in [
        ("accepted", Disposition::Accepted),
        ("failed", Disposition::Failed),
        ("finished", Disposition::Answered),
    ] {
        let reply = |entries: &mut Vec<(Value, Value)>| {
            set_entry(entries, "kind", Value::from("reply"));
            set_entry(entries, "in_reply_to", Value::from("q-1"));
            set_entry(entries, "disposition", Value::from(name));
        };
        assert_eq!(
            from_request_body(&body_entries(PeerKind::Message, reply))
                .unwrap()
                .disposition,
            Some(expect),
            "link: {name}"
        );
        let PeerLxmf::Peer(peer) = decode_peer_lxmf(&lxmf_data(PeerKind::Message, reply)) else {
            panic!("lxmf: {name} is not a peer message");
        };
        assert_eq!(peer.disposition, Some(expect), "lxmf: {name}");
    }
}

/// Even where tasks are accepted, a `task`'s `in_reply_to` is dropped once it has
/// passed the id check, on both routes.
#[test]
fn a_decoded_task_drops_its_in_reply_to() {
    let accepting = DecodeOptions { accept_tasks: true };
    let task = task_out();
    assert_eq!(task.in_reply_to.as_deref(), Some("q-1"));
    let body = to_request_body(&task, 1_700_000_000.0);
    let (decoded, _) =
        from_received_body_with(&ReceivedBody::from_value(&body), accepting).unwrap();
    assert_eq!((decoded.kind, decoded.in_reply_to), (PeerKind::Task, None));
    let (PeerLxmf::Peer(peer), _) = decode_received_peer_lxmf_with(&stored(&task), accepting)
    else {
        panic!("a stored task is not a peer message");
    };
    assert_eq!((peer.kind, peer.in_reply_to), (PeerKind::Task, None));
}

/// A link bulletin saying `presence: leaving` in fields that break a cap loses those
/// fields on receipt, so it is an ordinary bulletin: admitted and counted, delivered
/// without fields and acknowledged, and no departure is noted.
#[tokio::test]
async fn a_link_farewell_whose_fields_break_a_cap_lands_as_an_ordinary_bulletin() {
    let origin = OriginName([6u8; NAME_HASH_LEN]);
    for (case, fields) in farewell_fields_over_the_caps() {
        let surface = Arc::new(RecordingSurface::default());
        let handler = PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
        let out = farewell_with_fields(fields);

        match handler.handle(link_request(&out, &origin)).await {
            Reply::Value(value) | Reply::Settled { value, .. } => {
                assert!(is_received_reply(&value, &out.id), "{case}: {value}")
            }
            Reply::Code(code) => panic!("{case}: refused with {code:?}"),
            Reply::Silent => panic!("{case}: not acknowledged"),
        }
        assert!(surface.farewells.lock().is_empty(), "{case}");
        assert_eq!(surface.offered(), 1, "{case}: admitted and counted");
        let delivered = surface.delivered.lock();
        assert_eq!(delivered.len(), 1, "{case}");
        assert_eq!(delivered[0].kind, PeerKind::Bulletin, "{case}");
        assert_eq!(delivered[0].message_id, out.id, "{case}");
        assert_eq!(delivered[0].fields, None, "{case}: the fields are dropped");
        assert!(surface.filed.lock().is_empty(), "{case}");
    }
}

/// The link handler measures a body on the bytes it arrived as: fields one byte over
/// the cap only because an int was sent as a uint32 are dropped, though their minimal
/// encoding would fit.
#[tokio::test]
async fn a_link_body_is_measured_on_the_bytes_it_arrived_as() {
    let origin = OriginName([6u8; NAME_HASH_LEN]);
    let surface = Arc::new(RecordingSurface::admitting(1));
    let handler = PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
    let out = outbound(PeerKind::Message, "measured as sent");
    let mut request = link_request(&out, &origin);
    let Value::Map(entries) = &request.body else {
        unreachable!()
    };
    let mut fields = vec![0x82, 0xa1, b'n', 0xce, 0, 0, 0, 5];
    fields.extend(pack(&Value::from("blob")));
    fields.extend(pack(&Value::from("b".repeat(PEER_FIELDS_MAX_BYTES - 15))));
    assert_eq!(fields.len(), PEER_FIELDS_MAX_BYTES + 1);
    let mut sent = vec![0x80 | u8::try_from(entries.len() + 1).unwrap()];
    for (key, value) in entries {
        sent.extend(pack(key));
        sent.extend(pack(value));
    }
    sent.extend(pack(&Value::from("fields")));
    sent.extend(fields);
    let decoded = rmpv::decode::read_value(&mut Cursor::new(&sent)).unwrap();
    let (re_encoded, _) = from_received_body(&ReceivedBody::from_value(&decoded)).unwrap();
    assert!(re_encoded.fields.is_some(), "a re-encoding fits the cap");
    request.body = decoded;
    request.body_bytes = sent;

    match handler.handle(request).await {
        Reply::Value(value) | Reply::Settled { value, .. } => {
            assert!(is_received_reply(&value, &out.id), "{value}")
        }
        Reply::Code(code) => panic!("refused with {code:?}"),
        Reply::Silent => panic!("not acknowledged"),
    }
    let delivered = surface.delivered.lock();
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].fields, None, "the fields are dropped");
}

/// A link bulletin whose fields say `presence: leaving` only once cleaned is an
/// ordinary bulletin: admitted and counted, delivered with its cleaned fields and
/// acknowledged, and no departure is noted.
#[tokio::test]
async fn a_link_bulletin_cleaned_into_a_farewell_lands_as_an_ordinary_bulletin() {
    let origin = OriginName([6u8; NAME_HASH_LEN]);
    for (case, fields) in farewell_fields_cleaned_into_a_farewell() {
        let surface = Arc::new(RecordingSurface::default());
        let handler = PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
        let kept = clean_fields(fields.clone()).unwrap();
        let out = farewell_with_fields(fields);

        match handler.handle(link_request(&out, &origin)).await {
            Reply::Value(value) | Reply::Settled { value, .. } => {
                assert!(is_received_reply(&value, &out.id), "{case}: {value}")
            }
            Reply::Code(code) => panic!("{case}: refused with {code:?}"),
            Reply::Silent => panic!("{case}: not acknowledged"),
        }
        assert!(surface.farewells.lock().is_empty(), "{case}");
        assert_eq!(surface.offered(), 1, "{case}: admitted and counted");
        let delivered = surface.delivered.lock();
        assert_eq!(delivered.len(), 1, "{case}");
        assert_eq!(delivered[0].kind, PeerKind::Bulletin, "{case}");
        assert_eq!(delivered[0].message_id, out.id, "{case}");
        assert_eq!(delivered[0].fields, Some(kept), "{case}");
        assert!(surface.filed.lock().is_empty(), "{case}");
    }
}

/// A link farewell whose fields stay within both caps, right up to the edge, is still
/// presence: acknowledged and noted, never admitted, delivered or filed.
#[tokio::test]
async fn a_link_farewell_within_the_field_caps_is_still_presence() {
    let origin = OriginName([6u8; NAME_HASH_LEN]);
    for (case, fields) in farewell_fields_at_the_caps() {
        let surface = Arc::new(RecordingSurface::default());
        let handler = PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
        let out = farewell_with_fields(fields);

        match handler.handle(link_request(&out, &origin)).await {
            Reply::Value(value) | Reply::Settled { value, .. } => {
                assert!(is_received_reply(&value, &out.id), "{case}: {value}")
            }
            Reply::Code(code) => panic!("{case}: refused with {code:?}"),
            Reply::Silent => panic!("{case}: not acknowledged"),
        }
        let farewells = surface.farewells.lock();
        assert_eq!(farewells.len(), 1, "{case}: {farewells:?}");
        assert_eq!(farewells[0].message_id, out.id, "{case}");
        assert_eq!(surface.offered(), 0, "{case}: not admitted or counted");
        assert!(surface.delivered.lock().is_empty(), "{case}");
        assert!(surface.filed.lock().is_empty(), "{case}");
    }
}

/// A link reply that names no `in_reply_to` is refused with `InvalidData` before the
/// surface sees it.
#[tokio::test]
async fn a_link_reply_without_in_reply_to_is_refused_as_invalid_data() {
    let identity = PrivateIdentity::new_from_rand(OsRng);
    let origin = OriginName([6u8; NAME_HASH_LEN]);
    let destination = destination_address(&origin.0, identity.address_hash()).to_hex_string();
    let surface = Arc::new(RecordingSurface::admitting(1));
    let handler = PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
    let out = OutboundPeer::new(PeerKind::Reply, "an answer", None, Some("q-1"), None).unwrap();
    let Value::Map(mut entries) = to_request_body(&out, 1_700_000_000.0) else {
        unreachable!()
    };
    entries.retain(|(key, _)| key.as_str() != Some("in_reply_to"));
    let body = Value::Map(entries);
    let request = AdmittedRequest {
        link_id: LinkId::new_from_rand(OsRng),
        identity: *identity.as_identity(),
        destination_hash: AddressHash::new_from_hex_string(&destination).unwrap(),
        request_id: RequestId::from([1u8; 16]),
        path_hash: PathHash::of(MESSAGE_PATH),
        body_bytes: pack(&body),
        body,
    };

    assert!(matches!(
        handler.handle(request).await,
        Reply::Code(RefusalCode::InvalidData)
    ));
    assert_eq!(surface.offered(), 0);
    assert!(surface.delivered.lock().is_empty());
    assert!(surface.filed.lock().is_empty());
}

/// A propagated reply that names no `in_reply_to` is dropped as malformed, like any
/// other mis-shaped peer message, and never reaches the surface or the inner sink.
#[test]
fn a_propagated_reply_without_in_reply_to_is_dropped_as_malformed() {
    crate::testing::install_log_collector();
    let identity = hash_of("id-peer-bare-reply");
    let origin = OriginName([6u8; NAME_HASH_LEN]);
    let destination = destination_address(
        &origin.0,
        &AddressHash::new_from_hex_string(&identity).unwrap(),
    )
    .to_hex_string();
    let (trust, _tmp) = TrustList::default()
        .destination(&destination, &identity)
        .open("peer-routing-bare-reply");
    let surface = Arc::new(RecordingSurface::default());
    let inner = CountingSink::default();
    let routing = PeerRouting {
        trust: &trust,
        surface: Some(surface.clone() as Arc<dyn PeerSurface>),
        inner: &inner,
    };
    let bare = OutboundPeer::new(PeerKind::Reply, "an answer", None, None, None).unwrap();
    let stored = peer_lxmf_message(&bare, &origin);
    routing.deliver(inbound(
        stored.fields.clone(),
        None,
        Some(stored.content.clone()),
        &identity,
    ));

    assert_eq!(surface.offered(), 0);
    assert!(surface.delivered.lock().is_empty());
    assert!(surface.filed.lock().is_empty());
    assert!(inner.messages.lock().is_empty());
    let logs = crate::testing::debug_snapshot();
    assert!(
        logs.iter().any(|line| line
            == &format!(
                "Propagated peer message from {} dropped: {REPLY_WITHOUT_IN_REPLY_TO}",
                &identity[..8]
            )),
        "{logs:#?}"
    );

    let answered =
        OutboundPeer::new(PeerKind::Reply, "an answer", None, Some("q-1"), None).unwrap();
    let stored = peer_lxmf_message(&answered, &origin);
    routing.deliver(inbound(
        stored.fields.clone(),
        None,
        Some(stored.content),
        &identity,
    ));
    assert_eq!(surface.delivered.lock().len(), 1);
    assert_eq!(
        surface.delivered.lock()[0].in_reply_to.as_deref(),
        Some("q-1")
    );
}

/// Every `ts` the receiver cannot read as a finite number (wrong type, nil, +/-inf,
/// NaN in either float width) is treated as absent on the handler path: the message
/// is acknowledged and delivered with a zero clock, never refused. A finite `ts` of
/// any numeric width is conveyed as sent, and the sender still emits one.
#[tokio::test]
async fn a_link_message_with_an_unreadable_ts_is_acked_and_delivered_with_a_zero_clock() {
    let identity = PrivateIdentity::new_from_rand(OsRng);
    let origin = OriginName([6u8; NAME_HASH_LEN]);
    let destination = destination_address(&origin.0, identity.address_hash()).to_hex_string();
    let out = OutboundPeer::new(PeerKind::Message, "any clock", None, None, None).unwrap();
    let Value::Map(sent) = to_request_body(&out, 1_700_000_000.25) else {
        unreachable!()
    };
    assert!(
        matches!(
            sent.iter().find(|(key, _)| key.as_str() == Some("ts")),
            Some((_, Value::F64(ts))) if *ts == 1_700_000_000.25
        ),
        "the sender still emits ts as an f64: {sent:?}"
    );

    let unreadable = [
        ("bool ts", Value::Boolean(true)),
        ("array ts", Value::Array(vec![Value::from(1)])),
        (
            "map ts",
            Value::Map(vec![(Value::from("s"), Value::from(1))]),
        ),
        ("binary ts", Value::Binary(vec![1, 2])),
        ("+inf ts", Value::F64(f64::INFINITY)),
        ("-inf ts", Value::F64(f64::NEG_INFINITY)),
        ("f32 nan ts", Value::F32(f32::NAN)),
        ("text ts", Value::from("1700000000")),
        ("nil ts", Value::Nil),
    ];
    let conveyed = [
        ("uint ts", Value::from(1_700_000_000u64), 1_700_000_000.0),
        ("negative int ts", Value::from(-5i64), -5.0),
        ("f32 ts", Value::F32(1.5), 1.5),
        ("f64 ts", Value::F64(2.25), 2.25),
    ];
    let cases = unreadable
        .into_iter()
        .map(|(what, ts)| (what, ts, 0.0))
        .chain(conveyed);
    for (what, ts, expected_clock) in cases {
        let surface = Arc::new(RecordingSurface::admitting(1));
        let handler = PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
        let mut entries = sent.clone();
        entries.retain(|(key, _)| key.as_str() != Some("ts"));
        entries.push((Value::from("ts"), ts));
        let body = Value::Map(entries);
        let request = AdmittedRequest {
            link_id: LinkId::new_from_rand(OsRng),
            identity: *identity.as_identity(),
            destination_hash: AddressHash::new_from_hex_string(&destination).unwrap(),
            request_id: RequestId::from([1u8; 16]),
            path_hash: PathHash::of(MESSAGE_PATH),
            body_bytes: pack(&body),
            body,
        };
        match handler.handle(request).await {
            Reply::Value(value) | Reply::Settled { value, .. } => {
                assert!(is_received_reply(&value, &out.id), "{what}: {value}")
            }
            Reply::Code(code) => panic!("{what}: refused {code:?}"),
            Reply::Silent => panic!("{what}: not acknowledged"),
        }
        let delivered = surface.delivered.lock();
        assert_eq!(delivered.len(), 1, "{what}: {delivered:#?}");
        assert_eq!(delivered[0].message_id, out.id, "{what}");
        assert_eq!(delivered[0].timestamp, expected_clock, "{what}");
    }
}

/// `in_reply_to` is optional on a `message` and an `ask` (an interim notice) and
/// judged only when present: a valid id is kept, anything else present (a number,
/// a non-id string) is `InvalidData` on every kind, and `nil` reads as absent as
/// every optional body key does. A `reply` needs one, so `nil` there is refused as
/// missing; a `bulletin` carrying a valid one is not refused and reads it as absent.
#[test]
fn in_reply_to_is_optional_on_a_message_or_ask_required_on_a_reply_and_judged_when_present() {
    fn body(kind: &str, in_reply_to: Option<Value>) -> Value {
        let Value::Map(mut entries) = to_request_body(&outbound(PeerKind::Message, "hi"), 1.0)
        else {
            unreachable!()
        };
        entries.retain(|(k, _)| k.as_str() != Some("kind") && k.as_str() != Some("in_reply_to"));
        entries.push((Value::from("kind"), Value::from(kind)));
        if let Some(value) = in_reply_to {
            entries.push((Value::from("in_reply_to"), value));
        }
        Value::Map(entries)
    }

    for kind in ["message", "ask"] {
        assert_eq!(
            from_request_body(&body(kind, None)).map(|b| b.in_reply_to),
            Ok(None),
            "{kind} without in_reply_to"
        );
        assert_eq!(
            from_request_body(&body(kind, Some(Value::from("q-1")))).map(|b| b.in_reply_to),
            Ok(Some("q-1".to_string())),
            "{kind} naming an earlier message is an interim notice"
        );
    }
    for kind in ["message", "ask", "reply", "bulletin"] {
        for (what, bad) in [
            ("number", Value::from(7)),
            ("blank", Value::from("")),
            ("non-id text", Value::from("q 1")),
        ] {
            assert_eq!(
                from_request_body(&body(kind, Some(bad))),
                Err("in_reply_to is not a message id"),
                "{kind} with a {what} in_reply_to is present and invalid"
            );
        }
    }
    for kind in ["message", "ask", "bulletin"] {
        assert_eq!(
            from_request_body(&body(kind, Some(Value::Nil))).map(|b| b.in_reply_to),
            Ok(None),
            "a nil in_reply_to on a {kind} reads as absent"
        );
    }
    assert_eq!(
        from_request_body(&body("reply", None)),
        Err(REPLY_WITHOUT_IN_REPLY_TO)
    );
    assert_eq!(
        from_request_body(&body("reply", Some(Value::Nil))),
        Err(REPLY_WITHOUT_IN_REPLY_TO),
        "a nil in_reply_to on a reply is a missing one"
    );
    assert_eq!(
        from_request_body(&body("reply", Some(Value::from("q-1")))).map(|b| b.in_reply_to),
        Ok(Some("q-1".to_string()))
    );
    let bulletin = from_request_body(&body("bulletin", Some(Value::from("q-1"))))
        .expect("a bulletin carrying an in_reply_to is not refused");
    assert_eq!(bulletin.kind, PeerKind::Bulletin);
    assert_eq!(
        bulletin.in_reply_to, None,
        "a bulletin's in_reply_to reads as absent"
    );
    assert_eq!(
        from_request_body(&body("bulletin", None)).map(|b| b.in_reply_to),
        Ok(None)
    );
}

/// On the store-and-forward route a `message` or an `ask` without `in_reply_to`
/// decodes, a `reply` naming its question decodes with it, and the sender's clock
/// stays the LXMF timestamp whatever the custom data says.
#[test]
fn a_propagated_message_without_in_reply_to_decodes_and_the_clock_is_the_lxmf_timestamp() {
    let origin = OriginName([6u8; NAME_HASH_LEN]);
    for kind in [PeerKind::Message, PeerKind::Ask, PeerKind::Bulletin] {
        let stored = peer_lxmf_message(&outbound(kind, "stored words"), &origin);
        match decode_peer_lxmf(&inbound(
            stored.fields.clone(),
            None,
            Some(stored.content.clone()),
            &hash_of("s"),
        )) {
            PeerLxmf::Peer(peer) => {
                assert_eq!(peer.kind, kind);
                assert_eq!(peer.in_reply_to, None);
                assert_eq!(peer.content, "stored words");
            }
            other => panic!("{kind:?} without in_reply_to: {other:?}"),
        }
    }
    let answered =
        OutboundPeer::new(PeerKind::Reply, "an answer", None, Some("q-1"), None).unwrap();
    let stored = peer_lxmf_message(&answered, &origin);
    let Some(Value::Map(mut data)) = stored.fields.clone() else {
        panic!("custom data is a map")
    };
    // A `ts` smuggled into the custom data is neither read nor refused.
    if let Some((_, Value::Map(custom))) = data
        .iter_mut()
        .find(|(key, _)| key.as_u64() == Some(u64::from(FIELD_CUSTOM_DATA)))
    {
        custom.push((Value::from("ts"), Value::from("tomorrow")));
    } else {
        panic!("custom data is under FIELD_CUSTOM_DATA: {data:?}");
    }
    let identity = hash_of("id-peer-lxmf-clock");
    let destination = destination_address(
        &origin.0,
        &AddressHash::new_from_hex_string(&identity).unwrap(),
    )
    .to_hex_string();
    let mut message = inbound(
        Some(Value::Map(data)),
        None,
        Some(stored.content),
        &identity,
    );
    message.timestamp = 1_234_567_890.5;
    match decode_peer_lxmf(&message) {
        PeerLxmf::Peer(peer) => {
            assert_eq!(peer.kind, PeerKind::Reply);
            assert_eq!(peer.in_reply_to.as_deref(), Some("q-1"));
        }
        other => panic!("a stored reply naming its question: {other:?}"),
    }
    let (trust, _tmp) = TrustList::default()
        .destination(&destination, &identity)
        .open("peer-routing-lxmf-clock");
    let surface = Arc::new(RecordingSurface::default());
    let inner = CountingSink::default();
    PeerRouting {
        trust: &trust,
        surface: Some(surface.clone() as Arc<dyn PeerSurface>),
        inner: &inner,
    }
    .deliver(message);
    let delivered = surface.delivered.lock();
    assert_eq!(delivered.len(), 1, "{delivered:#?}");
    assert_eq!(delivered[0].in_reply_to.as_deref(), Some("q-1"));
    assert_eq!(delivered[0].timestamp, 1_234_567_890.5);
}

/// A propagated message from a sender over its limit is filed, but its inline
/// files never touch the staging inbox: the throttle is consulted before any peer
/// bytes land on disk, and the dropped part is counted. The same message from an
/// admitted sender is staged, so the fixture is shown to route staging at all.
#[test]
fn a_throttled_propagated_message_is_filed_without_staging_its_inline_files() {
    let tmp = TempDir::new("message-throttled-staging");
    let identity = PrivateIdentity::new_from_rand(OsRng);
    let identity_hex = identity.address_hash().to_hex_string();
    let origin = OriginName([6u8; NAME_HASH_LEN]);
    let destination = destination_address(&origin.0, identity.address_hash()).to_hex_string();
    let (trust, _trust_tmp) = TrustList::default()
        .destination(&destination, &identity_hex)
        .open("peer-routing-throttled-staging");
    let inner = CountingSink::default();
    let out = OutboundPeer::with_parts(
        PeerKind::Message,
        "stored",
        None,
        None,
        None,
        vec![inline_file("docs/notes.md", b"# notes\n".to_vec())],
        &PartLimits::default(),
    )
    .unwrap();
    let stored = peer_lxmf_message(&out, &origin);
    let deliver = |surface: &Arc<RecordingSurface>| {
        PeerRouting {
            trust: &trust,
            surface: Some(surface.clone() as Arc<dyn PeerSurface>),
            inner: &inner,
        }
        .deliver(inbound(
            stored.fields.clone(),
            None,
            Some(stored.content.clone()),
            &identity_hex,
        ));
    };

    let root = tmp.path.join("inbox");
    let throttled = Arc::new(RecordingSurface::admitting(0).with_staging(root.clone()));
    deliver(&throttled);
    assert!(throttled.delivered.lock().is_empty());
    let filed = throttled.filed.lock();
    assert_eq!(filed.len(), 1);
    assert_eq!(filed[0].message_id, out.id);
    assert!(filed[0].parts.is_empty());
    assert_eq!(filed[0].dropped_parts, 1);
    drop(filed);
    assert!(!root.exists(), "{}", root.display());

    let admitted = Arc::new(RecordingSurface::admitting(1).with_staging(root.clone()));
    deliver(&admitted);
    let delivered = admitted.delivered.lock();
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].dropped_parts, 0);
    assert!(matches!(
        delivered[0].parts.as_slice(),
        [Part::File {
            staged: Some(staged),
            ..
        }] if staged.starts_with(dunce::canonicalize(&root).unwrap())
    ));
}

/// A throttled propagated message loses only its inline files: both are counted as
/// dropped and nothing is staged, while its title, content, fields, thread and the
/// parts that are not inline are filed as sent. Nothing is delivered, so no envoy
/// run is started.
#[test]
fn a_throttled_propagated_message_drops_every_inline_file_and_files_the_rest_as_sent() {
    let tmp = TempDir::new("message-throttled-mixed-parts");
    let identity = PrivateIdentity::new_from_rand(OsRng);
    let identity_hex = identity.address_hash().to_hex_string();
    let origin = OriginName([6u8; NAME_HASH_LEN]);
    let destination = destination_address(&origin.0, identity.address_hash()).to_hex_string();
    let (trust, _trust_tmp) = TrustList::default()
        .destination(&destination, &identity_hex)
        .open("peer-routing-throttled-mixed-parts");
    let inner = CountingSink::default();
    let mut out = OutboundPeer::with_parts(
        PeerKind::Message,
        "stored words",
        Some("Weekly notes"),
        None,
        Some(serde_json::json!({ "topic": "release" })),
        vec![
            inline_file("docs/notes.md", b"# notes\n".to_vec()),
            text_part("see the notes and the report"),
            inline_file("docs/plan.md", b"# plan\n".to_vec()),
            RawPart::File {
                name: "report.pdf".into(),
                size: 2048,
                sha256: [9; 32],
                bytes: None,
                reference: Some("shared/report.pdf".into()),
            },
        ],
        &PartLimits::default(),
    )
    .unwrap();
    out.thread = Some("t-7".into());
    let stored = peer_lxmf_message(&out, &origin);
    let root = tmp.path.join("inbox");
    let throttled = Arc::new(RecordingSurface::admitting(0).with_staging(root.clone()));

    PeerRouting {
        trust: &trust,
        surface: Some(throttled.clone() as Arc<dyn PeerSurface>),
        inner: &inner,
    }
    .deliver(inbound(
        stored.fields.clone(),
        stored.title.clone(),
        Some(stored.content.clone()),
        &identity_hex,
    ));

    assert!(throttled.delivered.lock().is_empty());
    assert!(inner.messages.lock().is_empty());
    let filed = throttled.filed.lock();
    assert_eq!(filed.len(), 1, "{filed:#?}");
    assert_eq!(filed[0].message_id, out.id);
    assert_eq!(filed[0].title.as_deref(), Some("Weekly notes"));
    assert_eq!(filed[0].content, "stored words");
    assert_eq!(
        filed[0].fields,
        Some(serde_json::json!({ "topic": "release" }))
    );
    assert_eq!(filed[0].thread.as_deref(), Some("t-7"));
    assert_eq!(filed[0].dropped_parts, 2);
    assert_eq!(
        filed[0].parts,
        [
            Part::Text {
                text: "see the notes and the report".into(),
            },
            Part::File {
                name: "report.pdf".into(),
                size: 2048,
                sha256: hex_lower(&[9; 32]),
                staged: None,
                reference: Some("shared/report.pdf".into()),
            },
        ]
    );
    drop(filed);
    assert!(!root.exists(), "{}", root.display());
}

fn pack(value: &Value) -> Vec<u8> {
    let mut packed = Vec::new();
    rmpv::encode::write_value(&mut packed, value).unwrap();
    packed
}

/// Both routes judge kind, then id, then in_reply_to, then the reply gate, and stop
/// at the first failure; each words the refusal its own way. The link folds every id
/// failure into one text, LXMF tells an absent, blank or non-text id from one that
/// breaks the alphabet or the length.
#[test]
fn each_route_judges_kind_then_id_then_in_reply_to_then_the_reply_gate_in_its_own_words() {
    let link_id = "id is missing, blank, too long or outside the id alphabet";
    let lxmf_missing = "id is missing or blank";
    let lxmf_invalid = "id is too long or has characters outside the id alphabet";
    let kind_text = "kind is missing or unknown";
    let in_reply_to_text = "in_reply_to is not a message id";
    type Edit = fn(&mut Vec<(Value, Value)>);
    let cases: [(&str, Edit, &str, &str); 15] = [
        (
            "bad kind and bad id",
            |e| {
                set_entry(e, "kind", Value::from("shout"));
                set_entry(e, "id", Value::from("two words"));
            },
            kind_text,
            kind_text,
        ),
        (
            "integer kind and integer id",
            |e| {
                set_entry(e, "kind", Value::from(3));
                set_entry(e, "id", Value::from(7));
            },
            kind_text,
            kind_text,
        ),
        (
            "no id",
            |e| e.retain(|(k, _)| k.as_str() != Some("id")),
            link_id,
            lxmf_missing,
        ),
        (
            "blank id",
            |e| set_entry(e, "id", Value::from("")),
            link_id,
            lxmf_missing,
        ),
        (
            "integer id",
            |e| set_entry(e, "id", Value::from(7)),
            link_id,
            lxmf_missing,
        ),
        (
            "long id",
            |e| set_entry(e, "id", Value::from("i".repeat(PEER_ID_MAX_CHARS + 1))),
            link_id,
            lxmf_invalid,
        ),
        (
            "id outside the alphabet",
            |e| set_entry(e, "id", Value::from("two words")),
            link_id,
            lxmf_invalid,
        ),
        (
            "blank id and bad in_reply_to",
            |e| {
                set_entry(e, "id", Value::from(""));
                set_entry(e, "in_reply_to", Value::from(7));
            },
            link_id,
            lxmf_missing,
        ),
        (
            "bad id and bad in_reply_to",
            |e| {
                set_entry(e, "id", Value::from("two words"));
                set_entry(e, "in_reply_to", Value::from("q 1"));
            },
            link_id,
            lxmf_invalid,
        ),
        (
            "reply with a blank id and no in_reply_to",
            |e| {
                set_entry(e, "kind", Value::from("reply"));
                set_entry(e, "id", Value::from(""));
            },
            link_id,
            lxmf_missing,
        ),
        (
            "reply with a bad id and no in_reply_to",
            |e| {
                set_entry(e, "kind", Value::from("reply"));
                set_entry(e, "id", Value::from("two words"));
            },
            link_id,
            lxmf_invalid,
        ),
        (
            "message with a bad in_reply_to",
            |e| set_entry(e, "in_reply_to", Value::from("q 1")),
            in_reply_to_text,
            in_reply_to_text,
        ),
        (
            "reply with a bad in_reply_to",
            |e| {
                set_entry(e, "kind", Value::from("reply"));
                set_entry(e, "in_reply_to", Value::from("q 1"));
            },
            in_reply_to_text,
            in_reply_to_text,
        ),
        (
            "reply with an integer in_reply_to",
            |e| {
                set_entry(e, "kind", Value::from("reply"));
                set_entry(e, "in_reply_to", Value::from(7));
            },
            in_reply_to_text,
            in_reply_to_text,
        ),
        (
            "reply without in_reply_to",
            |e| set_entry(e, "kind", Value::from("reply")),
            REPLY_WITHOUT_IN_REPLY_TO,
            REPLY_WITHOUT_IN_REPLY_TO,
        ),
    ];
    for (what, edit, link_why, lxmf_why) in cases {
        assert_eq!(
            from_request_body(&body_entries(PeerKind::Message, edit)),
            Err(link_why),
            "link: {what}"
        );
        assert_eq!(
            decode_peer_lxmf(&lxmf_data(PeerKind::Message, edit)),
            PeerLxmf::Malformed(lxmf_why),
            "lxmf: {what}"
        );
    }
}

/// A bulletin's in_reply_to is judged like any other and only then dropped, so a
/// good one decodes as absent and a bad one refuses the bulletin, on both routes.
#[test]
fn a_bulletin_drops_a_good_in_reply_to_and_refuses_a_bad_one_on_both_routes() {
    let good = |e: &mut Vec<(Value, Value)>| set_entry(e, "in_reply_to", Value::from("q-1"));
    let bad = |e: &mut Vec<(Value, Value)>| set_entry(e, "in_reply_to", Value::from("q 1"));

    let link = from_request_body(&body_entries(PeerKind::Bulletin, good)).unwrap();
    assert_eq!((link.kind, link.in_reply_to), (PeerKind::Bulletin, None));
    match decode_peer_lxmf(&lxmf_data(PeerKind::Bulletin, good)) {
        PeerLxmf::Peer(peer) => {
            assert_eq!((peer.kind, peer.in_reply_to), (PeerKind::Bulletin, None))
        }
        other => panic!("a bulletin with a good in_reply_to: {other:?}"),
    }

    assert_eq!(
        from_request_body(&body_entries(PeerKind::Bulletin, bad)),
        Err("in_reply_to is not a message id")
    );
    assert_eq!(
        decode_peer_lxmf(&lxmf_data(PeerKind::Bulletin, bad)),
        PeerLxmf::Malformed("in_reply_to is not a message id")
    );
}

/// The link refuses a `fields` that is not a map; LXMF reads any value as JSON.
#[test]
fn link_fields_must_be_a_map_while_lxmf_fields_take_any_value() {
    for (what, fields, json) in [
        ("integer", Value::from(3), serde_json::json!(3)),
        ("text", Value::from("x"), serde_json::json!("x")),
        (
            "array",
            Value::Array(vec![Value::from(1), Value::from("a")]),
            serde_json::json!([1, "a"]),
        ),
    ] {
        assert_eq!(
            from_request_body(&body_entries(PeerKind::Message, |e| {
                set_entry(e, "fields", fields.clone())
            })),
            Err("fields is not a map"),
            "link: {what}"
        );
        match decode_peer_lxmf(&lxmf_data(PeerKind::Message, |e| {
            set_entry(e, "fields", fields.clone())
        })) {
            PeerLxmf::Peer(peer) => assert_eq!(peer.fields, Some(json), "lxmf: {what}"),
            other => panic!("lxmf: {what}: {other:?}"),
        }
    }
}

/// The link handler hands the surface every field it decoded, the sender's
/// identity and instance, this node's destination and the sender's clock.
#[tokio::test]
async fn the_link_handler_hands_over_every_field_it_decoded() {
    let identity = PrivateIdentity::new_from_rand(OsRng);
    let origin = OriginName([6u8; NAME_HASH_LEN]);
    let destination = destination_address(&origin.0, identity.address_hash()).to_hex_string();
    let surface = Arc::new(RecordingSurface::admitting(1));
    let handler = PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
    let out = every_optional_key_reply();
    let body = to_request_body(&out, 1_700_000_000.25);
    let request = AdmittedRequest {
        link_id: LinkId::new_from_rand(OsRng),
        identity: *identity.as_identity(),
        destination_hash: AddressHash::new_from_hex_string(&destination).unwrap(),
        request_id: RequestId::from([1u8; 16]),
        path_hash: PathHash::of(MESSAGE_PATH),
        body_bytes: pack(&body),
        body,
    };

    match handler.handle(request).await {
        Reply::Value(value) | Reply::Settled { value, .. } => {
            assert!(is_received_reply(&value, &out.id), "{value}")
        }
        Reply::Code(code) => panic!("refused: {code:?}"),
        Reply::Silent => panic!("not acknowledged"),
    }
    assert_eq!(
        *surface.delivered.lock(),
        [PeerMessage {
            source_identity: identity.address_hash().to_hex_string(),
            source_destination: destination,
            destination: hash_of("local"),
            title: Some("Re: question".into()),
            content: "the answer".into(),
            fields: Some(serde_json::json!({ "n": 1 })),
            timestamp: 1_700_000_000.25,
            message_id: out.id.clone(),
            in_reply_to: Some("q-1".into()),
            kind: PeerKind::Reply,
            via: PeerVia::Direct,
            thread: Some("t-1".into()),
            disposition: Some(Disposition::Refused),
            retry_after: Some(60),
            parts: vec![Part::Text {
                text: "aside".into()
            }],
            dropped_parts: 0,
            content_truncated: false,
            content_lossy: false,
        }]
    );
}

/// The fetch path hands the surface every field it decoded, the instance recomputed
/// from the origin, this node's destination and the LXMF timestamp as the clock.
#[test]
fn peer_routing_hands_over_every_field_it_decoded() {
    let identity = hash_of("id-peer-every-field");
    let origin = OriginName([6u8; NAME_HASH_LEN]);
    let destination = destination_address(
        &origin.0,
        &AddressHash::new_from_hex_string(&identity).unwrap(),
    )
    .to_hex_string();
    let (trust, _tmp) = TrustList::default()
        .destination(&destination, &identity)
        .open("peer-routing-every-field");
    let surface = Arc::new(RecordingSurface::default());
    let inner = CountingSink::default();
    let out = every_optional_key_reply();
    let stored = peer_lxmf_message(&out, &origin);
    let mut message = inbound(stored.fields, stored.title, Some(stored.content), &identity);
    message.timestamp = 1_234_567_890.5;

    PeerRouting {
        trust: &trust,
        surface: Some(surface.clone() as Arc<dyn PeerSurface>),
        inner: &inner,
    }
    .deliver(message);

    assert_eq!(
        *surface.delivered.lock(),
        [PeerMessage {
            source_identity: identity,
            source_destination: destination,
            destination: hash_of("local"),
            title: Some("Re: question".into()),
            content: "the answer".into(),
            fields: Some(serde_json::json!({ "n": 1 })),
            timestamp: 1_234_567_890.5,
            message_id: out.id.clone(),
            in_reply_to: Some("q-1".into()),
            kind: PeerKind::Reply,
            via: PeerVia::StoreAndForward,
            thread: Some("t-1".into()),
            disposition: Some(Disposition::Refused),
            retry_after: Some(60),
            parts: vec![Part::Text {
                text: "aside".into()
            }],
            dropped_parts: 0,
            content_truncated: false,
            content_lossy: false,
        }]
    );
    assert!(inner.messages.lock().is_empty());
}

/// What the fetch path hands the surface for a stored message whose content is `content`.
fn stored_delivery(content: Vec<u8>) -> PeerMessage {
    let identity = hash_of("id-stored-content");
    let origin = OriginName([6u8; NAME_HASH_LEN]);
    let destination = destination_address(
        &origin.0,
        &AddressHash::new_from_hex_string(&identity).unwrap(),
    )
    .to_hex_string();
    let (trust, _tmp) = TrustList::default()
        .destination(&destination, &identity)
        .open("peer-routing-stored-content");
    let surface = Arc::new(RecordingSurface::default());
    let inner = CountingSink::default();
    let stored = peer_lxmf_message(&outbound(PeerKind::Message, "hi"), &origin);
    PeerRouting {
        trust: &trust,
        surface: Some(surface.clone() as Arc<dyn PeerSurface>),
        inner: &inner,
    }
    .deliver(inbound(stored.fields, None, Some(content), &identity));
    let delivered = surface.delivered.lock();
    assert_eq!(delivered.len(), 1, "{delivered:?}");
    delivered[0].clone()
}

/// What the link handler hands the surface for a body whose `content` is `content`.
async fn link_delivery(content: Value) -> PeerMessage {
    let identity = PrivateIdentity::new_from_rand(OsRng);
    let origin = OriginName([6u8; NAME_HASH_LEN]);
    let destination = destination_address(&origin.0, identity.address_hash()).to_hex_string();
    let surface = Arc::new(RecordingSurface::admitting(1));
    let handler = PeerMessageHandler::new(Arc::downgrade(&surface) as Weak<dyn PeerSurface>);
    let body = body_entries(PeerKind::Message, |entries| {
        set_entry(entries, "content", content)
    });
    let request = AdmittedRequest {
        link_id: LinkId::new_from_rand(OsRng),
        identity: *identity.as_identity(),
        destination_hash: AddressHash::new_from_hex_string(&destination).unwrap(),
        request_id: RequestId::from([1u8; 16]),
        path_hash: PathHash::of(MESSAGE_PATH),
        body_bytes: pack(&body),
        body,
    };
    match handler.handle(request).await {
        Reply::Value(_) | Reply::Settled { .. } => {}
        Reply::Code(code) => panic!("refused: {code:?}"),
        Reply::Silent => panic!("not acknowledged"),
    }
    let delivered = surface.delivered.lock();
    assert_eq!(delivered.len(), 1, "{delivered:?}");
    delivered[0].clone()
}

/// A stored message is capped rather than refused, and says so; the cap counts the
/// cleaned text, so escapes and invisibles that clean away never mark it cut.
#[test]
fn a_stored_message_over_the_content_cap_is_marked_truncated() {
    let over = stored_delivery("x".repeat(PEER_CONTENT_MAX_CHARS + 1).into_bytes());
    assert!(over.content_truncated);
    assert_eq!(over.content, "x".repeat(PEER_CONTENT_MAX_CHARS));

    let at_cap = stored_delivery("x".repeat(PEER_CONTENT_MAX_CHARS).into_bytes());
    assert!(!at_cap.content_truncated);
    assert_eq!(at_cap.content, "x".repeat(PEER_CONTENT_MAX_CHARS));

    let padded = format!(
        "{}{}",
        "\u{200B}\u{1b}[0m".repeat(50),
        "y".repeat(PEER_CONTENT_MAX_CHARS)
    );
    let cleaned_under_cap = stored_delivery(padded.into_bytes());
    assert!(!cleaned_under_cap.content_truncated);
    assert_eq!(
        cleaned_under_cap.content,
        "y".repeat(PEER_CONTENT_MAX_CHARS)
    );
}

/// Content bytes that are not UTF-8 mark the message lossy on the fetch path; a literal
/// U+FFFD the sender wrote in valid UTF-8 does not.
#[test]
fn stored_content_that_is_not_utf8_is_marked_lossy() {
    let lossy = stored_delivery(vec![0xff, b'h', b'i']);
    assert!(lossy.content_lossy);
    assert_eq!(lossy.content, "\u{FFFD}hi");

    let literal = stored_delivery("\u{FFFD}hi".as_bytes().to_vec());
    assert!(!literal.content_lossy);
    assert_eq!(literal.content, "\u{FFFD}hi");

    let plain = stored_delivery(b"hi".to_vec());
    assert!(!plain.content_lossy);
    assert!(!plain.content_truncated);
}

/// The link path marks a `content` str whose bytes are not UTF-8 lossy, and only that.
#[tokio::test]
async fn link_content_that_is_not_utf8_is_marked_lossy() {
    use crate::mesh::test_support::non_utf8_str;

    let lossy = link_delivery(non_utf8_str(&[0xff, b'h', b'i'])).await;
    assert!(lossy.content_lossy);
    assert_eq!(lossy.content, "\u{FFFD}hi");

    let literal = link_delivery(Value::from("\u{FFFD}hi")).await;
    assert!(!literal.content_lossy);
    assert_eq!(literal.content, "\u{FFFD}hi");

    let plain = link_delivery(Value::from("hi")).await;
    assert!(!plain.content_lossy);
    assert!(!plain.content_truncated);
}

/// Unset flags are left out of the JSON, so a pending record or an inbox payload reads
/// as it did before they existed, and a record written before them reads with both unset.
#[test]
fn content_flags_are_absent_from_json_until_set() {
    let message = PeerMessage::new(raw("hi"));
    let json = serde_json::to_value(&message).unwrap();
    let mut keys: Vec<&str> = json
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "content",
            "destination",
            "dropped_parts",
            "fields",
            "in_reply_to",
            "kind",
            "message_id",
            "parts",
            "source_destination",
            "source_identity",
            "thread",
            "timestamp",
            "title",
            "via",
        ]
    );
    let old: PeerMessage = serde_json::from_value(json).unwrap();
    assert!(!old.content_truncated);
    assert!(!old.content_lossy);
    assert_eq!(old, message);

    let flagged = PeerMessage {
        content_truncated: true,
        content_lossy: true,
        ..message
    };
    let json = serde_json::to_value(&flagged).unwrap();
    assert_eq!(json["content_truncated"], serde_json::json!(true));
    assert_eq!(json["content_lossy"], serde_json::json!(true));
    assert_eq!(
        serde_json::from_value::<PeerMessage>(json).unwrap(),
        flagged
    );
}

fn text_part(text: &str) -> RawPart {
    RawPart::Text {
        text: text.to_string(),
    }
}

fn inline_file(name: &str, bytes: Vec<u8>) -> RawPart {
    RawPart::File {
        name: name.to_string(),
        size: bytes.len() as u64,
        sha256: Sha256::digest(&bytes).into(),
        bytes: Some(bytes),
        reference: None,
    }
}

fn with_parts(parts: Vec<RawPart>) -> RawPeerMessage {
    RawPeerMessage {
        parts,
        ..raw("hello")
    }
}

fn staging(tmp: &TempDir) -> InboxStaging {
    InboxStaging::new(tmp.path.join("inbox"))
}

fn body_entries(kind: PeerKind, edit: impl FnOnce(&mut Vec<(Value, Value)>)) -> Value {
    let Value::Map(mut entries) = to_request_body(&outbound(kind, "hi"), 1.0) else {
        unreachable!()
    };
    edit(&mut entries);
    Value::Map(entries)
}

fn set_entry(entries: &mut Vec<(Value, Value)>, key: &str, value: Value) {
    entries.retain(|(k, _)| k.as_str() != Some(key));
    entries.push((Value::from(key), value));
}

/// `body_entries` for the LXMF route: the fetched message with its custom data edited.
fn lxmf_data(kind: PeerKind, edit: impl FnOnce(&mut Vec<(Value, Value)>)) -> InboundMessage {
    let stored = peer_lxmf_message(&outbound(kind, "hi"), &OriginName([7u8; NAME_HASH_LEN]));
    let Some(Value::Map(mut fields)) = stored.fields else {
        unreachable!()
    };
    let Some((_, Value::Map(data))) = fields
        .iter_mut()
        .find(|(key, _)| key.as_u64() == Some(u64::from(FIELD_CUSTOM_DATA)))
    else {
        unreachable!()
    };
    edit(data);
    inbound(
        Some(round_trip(&Value::Map(fields))),
        stored.title,
        Some(stored.content),
        &hash_of("s"),
    )
}

/// Only a reply another session of this identity owns, or a message naming a task it
/// sent and still awaits, is left on the node. A reply finds its owner through the thread
/// as well; a message never does. Every other body is taken: a message (an interim note
/// naming the question, one in a task's thread naming nothing and one naming no task in a
/// thread the other session holds included), a bulletin, an ask, a knock, an access
/// request, a body that is not laid out as a peer message, a reply or task notice this
/// session owns, one from an identity the question or task was not sent to and one nobody
/// owns.
#[test]
fn only_a_reply_or_task_notice_another_session_owns_is_left_on_the_node() {
    use crate::mesh::Rfc3339;
    use crate::mesh::access::{access_message, validate_access};
    use crate::mesh::pending::{
        CorrelationKind, PENDING_RECORD_VERSION, PendingRecord, PendingState, PendingStore, SentBy,
    };
    use crate::mesh::sent_threads::SentThreads;

    let tmp = TempDir::new("message-hold-replies");
    let signer = hash_of("s");
    let now = SystemTime::now();
    let opened = |instance_id: &str, id: &str, kind: CorrelationKind, state: PendingState| {
        PendingStore::new(&tmp.path, instance_id)
            .upsert(
                PendingRecord {
                    version: PENDING_RECORD_VERSION,
                    id: id.to_string(),
                    peer_destination: hash_of("peer"),
                    peer_identity: signer.clone(),
                    thread: format!("t-{id}"),
                    question: "what time is it".to_string(),
                    sent_at: Rfc3339::at(now),
                    timeout_at: Rfc3339::at(now + Duration::from_secs(600)),
                    state,
                    reply: None,
                    kind,
                    profile: None,
                    sent_by: SentBy::Human,
                },
                now,
            )
            .unwrap();
    };
    opened("inst-a", "q-a", CorrelationKind::Ask, PendingState::Open);
    opened("inst-c", "q-c", CorrelationKind::Ask, PendingState::Open);
    opened(
        "inst-a",
        "task-a",
        CorrelationKind::Task,
        PendingState::Accepted,
    );
    opened(
        "inst-c",
        "task-c",
        CorrelationKind::Task,
        PendingState::Open,
    );
    opened(
        "inst-a",
        "task-done",
        CorrelationKind::Task,
        PendingState::Answered,
    );
    SentThreads::open(&tmp.path, "inst-a")
        .unwrap()
        .record_sent("t-task-a")
        .unwrap();
    let policy = RepliesForOtherSessions {
        cache_dir: tmp.path.clone(),
        instance_id: "inst-c".to_string(),
    };
    let origin = OriginName([7u8; NAME_HASH_LEN]);
    let fetched = |stored: OutboundMessage, source: &str| {
        inbound(
            stored.fields.as_ref().map(round_trip),
            stored.title,
            Some(stored.content),
            source,
        )
    };
    let peer = |kind: PeerKind, in_reply_to: Option<&str>| {
        let out = OutboundPeer::new(kind, "hi", None, in_reply_to, None).unwrap();
        fetched(peer_lxmf_message(&out, &origin), &signer)
    };
    let in_thread = |kind: PeerKind, in_reply_to: Option<&str>, thread: &str| {
        let out = OutboundPeer::new(kind, "hi", None, in_reply_to, None)
            .unwrap()
            .with_thread(Some(thread.to_string()))
            .unwrap();
        fetched(peer_lxmf_message(&out, &origin), &signer)
    };

    let left = [
        (
            "a reply to the question",
            peer(PeerKind::Reply, Some("q-a")),
        ),
        (
            "a terminal reply to the task",
            peer(PeerKind::Reply, Some("task-a")),
        ),
        (
            "a progress notice on the task",
            in_thread(PeerKind::Message, Some("task-a"), "t-task-a"),
        ),
        (
            "a reply naming nothing known in a thread the other session holds",
            in_thread(PeerKind::Reply, Some("q-none"), "t-task-a"),
        ),
    ];
    for (what, message) in left {
        let reader = policy.leave_on_node(&message);
        assert!(
            reader
                .as_deref()
                .is_some_and(|reader| reader.contains("inst-a")),
            "{what} is left for the session that sent it: {reader:?}"
        );
    }

    let request = validate_access("acc-1", vec!["docs/a.md".to_string()], "why").unwrap();
    let taken = [
        ("a message", peer(PeerKind::Message, None)),
        (
            "a note on the question",
            peer(PeerKind::Message, Some("q-a")),
        ),
        (
            "a message in the task's thread naming nothing",
            in_thread(PeerKind::Message, None, "t-task-a"),
        ),
        (
            "a message naming no task in a thread the other session holds",
            in_thread(PeerKind::Message, Some("task-none"), "t-task-a"),
        ),
        (
            "a progress notice on this session's task",
            in_thread(PeerKind::Message, Some("task-c"), "t-task-c"),
        ),
        (
            "a progress notice on a task nobody sent",
            peer(PeerKind::Message, Some("task-none")),
        ),
        (
            "a progress notice on a task already answered",
            in_thread(PeerKind::Message, Some("task-done"), "t-task-done"),
        ),
        (
            "a progress notice from another identity",
            fetched(
                peer_lxmf_message(
                    &OutboundPeer::new(PeerKind::Message, "hi", None, Some("task-a"), None)
                        .unwrap(),
                    &origin,
                ),
                &hash_of("someone else"),
            ),
        ),
        ("a bulletin", peer(PeerKind::Bulletin, None)),
        ("an ask", peer(PeerKind::Ask, None)),
        (
            "a knock",
            fetched(
                knock_message(&KnockIntro::new("hi").unwrap(), &origin),
                &signer,
            ),
        ),
        (
            "an access request",
            fetched(access_message(&request, &origin), &signer),
        ),
        (
            "a malformed body",
            lxmf_data(PeerKind::Message, |data| {
                set_entry(data, "kind", Value::from("nonsense"))
            }),
        ),
        ("this session's reply", peer(PeerKind::Reply, Some("q-c"))),
        ("a reply nobody owns", peer(PeerKind::Reply, Some("q-none"))),
        (
            "a reply from another identity",
            fetched(
                peer_lxmf_message(
                    &OutboundPeer::new(PeerKind::Reply, "hi", None, Some("q-a"), None).unwrap(),
                    &origin,
                ),
                &hash_of("someone else"),
            ),
        ),
    ];
    for (what, message) in taken {
        assert_eq!(policy.leave_on_node(&message), None, "{what} is taken here");
    }
}

#[test]
fn an_unknown_part_type_is_skipped_and_the_message_still_lands_with_its_content() {
    let body = body_entries(PeerKind::Message, |entries| {
        set_entry(
            entries,
            "parts",
            Value::Array(vec![
                Value::Map(vec![
                    (Value::from("type"), Value::from("sticker")),
                    (Value::from("id"), Value::from(7)),
                ]),
                Value::from("not a map"),
                Value::Map(vec![
                    (Value::from("type"), Value::from("text")),
                    (Value::from("text"), Value::from("kept")),
                ]),
            ]),
        );
    });
    let decoded = from_request_body(&round_trip(&body)).unwrap();
    assert_eq!(decoded.parts, vec![text_part("kept")]);
    let message = PeerMessage::new(RawPeerMessage {
        parts: decoded.parts,
        ..raw(&decoded.content)
    });
    assert_eq!(message.content, "hi");
    assert_eq!(
        message.parts,
        vec![Part::Text {
            text: "kept".into()
        }]
    );
    assert_eq!(message.dropped_parts, 0);
}

#[test]
fn a_known_part_that_does_not_decode_is_dropped_and_counted_on_the_wire() {
    let too_deep = (0..PEER_FIELDS_MAX_DEPTH + 1).fold(Value::from(1), |inner, _| {
        Value::Map(vec![(Value::from("n"), inner)])
    });
    let body = body_entries(PeerKind::Message, |entries| {
        set_entry(
            entries,
            "parts",
            Value::Array(vec![
                Value::Map(vec![
                    (Value::from("type"), Value::from("data")),
                    (Value::from("data"), too_deep.clone()),
                ]),
                Value::Map(vec![(Value::from("type"), Value::from("text"))]),
                Value::Map(vec![
                    (Value::from("type"), Value::from("file")),
                    (Value::from("name"), Value::from("a.bin")),
                ]),
                Value::Map(vec![(Value::from("type"), Value::from("sticker"))]),
            ]),
        );
    });
    let decoded = from_request_body(&round_trip(&body)).unwrap();
    assert_eq!(decoded.parts, vec![]);
    assert_eq!(
        decoded.dropped_parts, 3,
        "each known type that does not decode counts; the unknown one is skipped"
    );
    let message = PeerMessage::new(RawPeerMessage {
        dropped_parts: decoded.dropped_parts,
        ..raw(&decoded.content)
    });
    assert_eq!(message.content, "hi");
    assert_eq!(message.dropped_parts, 3);
}

fn artifact_part() -> RawPart {
    RawPart::Artifact {
        id: ArtifactId::parse("0123456789abcdef").unwrap(),
        title: "Release notes".to_string(),
        kind: Kind::Html,
        version: 3,
    }
}

fn kept_artifact() -> Part {
    Part::Artifact {
        id: ArtifactId::parse("0123456789abcdef").unwrap(),
        title: "Release notes".to_string(),
        kind: Kind::Html,
        version: 3,
    }
}

#[test]
fn an_artifact_part_round_trips_and_is_kept_as_data() {
    let sent = OutboundPeer::with_parts(
        PeerKind::Message,
        "have a look",
        None,
        None,
        None,
        vec![artifact_part()],
        &PartLimits::default(),
    )
    .unwrap();
    let decoded = from_request_body(&round_trip(&to_request_body(&sent, 1.0))).unwrap();
    assert_eq!(decoded.parts, vec![artifact_part()]);
    assert_eq!(decoded.dropped_parts, 0);
    let message = PeerMessage::new(RawPeerMessage {
        parts: decoded.parts,
        ..raw(&decoded.content)
    });
    assert_eq!(message.content, "have a look");
    assert_eq!(message.parts, vec![kept_artifact()]);
    assert_eq!(message.dropped_parts, 0);
}

#[test]
fn an_artifact_part_with_a_bad_field_is_dropped_and_counted_and_the_text_kept() {
    let Value::Array(good) = encode_parts(&[artifact_part()]) else {
        unreachable!()
    };
    let Value::Map(good) = good[0].clone() else {
        unreachable!()
    };
    for (key, odd) in [
        ("id", Value::from("../x")),
        ("kind", Value::from("exe")),
        ("title", Value::from("a\u{1b}[2Jb")),
        ("title", Value::Nil),
        ("version", Value::from(0u64)),
        ("version", Value::from("3")),
    ] {
        let mut bad = good.clone();
        set_entry(&mut bad, key, odd.clone());
        let body = body_entries(PeerKind::Message, |entries| {
            set_entry(
                entries,
                "parts",
                Value::Array(vec![
                    Value::Map(bad),
                    Value::Map(vec![
                        (Value::from("type"), Value::from("text")),
                        (Value::from("text"), Value::from("kept")),
                    ]),
                ]),
            );
        });
        let decoded = from_request_body(&round_trip(&body)).unwrap();
        assert_eq!(decoded.parts, vec![text_part("kept")], "{key} = {odd:?}");
        assert_eq!(decoded.dropped_parts, 1, "{key} = {odd:?}");
        let message = PeerMessage::new(RawPeerMessage {
            parts: decoded.parts,
            dropped_parts: decoded.dropped_parts,
            ..raw(&decoded.content)
        });
        assert_eq!(message.content, "hi");
        assert_eq!(
            message.parts,
            vec![Part::Text {
                text: "kept".into()
            }]
        );
        assert_eq!(message.dropped_parts, 1, "{key} = {odd:?}");
    }
}

#[test]
fn the_sender_refuses_an_artifact_part_the_receiver_would_drop() {
    let send = |part| {
        OutboundPeer::with_parts(
            PeerKind::Message,
            "have a look",
            None,
            None,
            None,
            vec![part],
            &PartLimits::default(),
        )
    };
    let RawPart::Artifact { id, kind, .. } = artifact_part() else {
        unreachable!()
    };
    for (title, version) in [("a\u{1b}b", 1), ("", 1), ("Notes", 0)] {
        let refused = send(RawPart::Artifact {
            id: id.clone(),
            title: title.to_string(),
            kind,
            version,
        });
        assert!(
            matches!(refused, Err(SendError::InvalidParts(_))),
            "{title:?} v{version}: {refused:?}"
        );
    }
}

/// A pending reply holding an artifact part is written and read back as it was, with no
/// record version bump; a line naming an id or kind this build refuses does not load.
#[test]
fn a_pending_record_holding_an_artifact_part_round_trips_through_the_store() {
    use crate::mesh::Rfc3339;
    use crate::mesh::pending::{
        CorrelationKind, PENDING_RECORD_VERSION, PendingRecord, PendingState, PendingStore, SentBy,
    };

    let tmp = TempDir::new("message-pending-artifact");
    let now = SystemTime::now();
    let reply = PeerMessage::new(RawPeerMessage {
        parts: vec![artifact_part()],
        ..raw("have a look")
    });
    assert_eq!(reply.parts, vec![kept_artifact()]);
    let record = PendingRecord {
        version: PENDING_RECORD_VERSION,
        id: "q-1".to_string(),
        peer_destination: hash_of("peer"),
        peer_identity: hash_of("identity"),
        thread: "q-1".to_string(),
        question: "what changed".to_string(),
        sent_at: Rfc3339::at(now),
        timeout_at: Rfc3339::at(now + Duration::from_secs(600)),
        state: PendingState::Answered,
        reply: Some(reply),
        kind: CorrelationKind::Ask,
        sent_by: SentBy::Human,
        profile: None,
    };
    let store = PendingStore::new(&tmp.path, "inst");
    store.upsert(record.clone(), now).unwrap();
    assert_eq!(store.list(now).unwrap(), vec![record.clone()]);

    let line = serde_json::to_string(&record).unwrap();
    assert!(line.contains(r#""type":"artifact""#), "{line}");
    for refused in [
        line.replace("0123456789abcdef", "../x"),
        line.replace(r#""kind":"html""#, r#""kind":"exe""#),
    ] {
        assert!(
            serde_json::from_str::<PendingRecord>(&refused).is_err(),
            "{refused}"
        );
    }
}

#[test]
fn a_ninth_part_is_dropped_and_counted() {
    let parts = (0..MAX_PARTS + 1)
        .map(|n| text_part(&format!("part {n}")))
        .collect();
    let message = PeerMessage::new(with_parts(parts));
    assert_eq!(message.parts.len(), MAX_PARTS);
    assert_eq!(message.dropped_parts, 1);
    assert_eq!(
        message.parts.last(),
        Some(&Part::Text {
            text: "part 7".into()
        })
    );
}

/// The part cap counts the list as it arrived: an element past the eighth is dropped
/// and counted whatever it holds, while an unknown, non-map or typeless element inside
/// the first eight is still skipped without counting.
#[test]
fn the_part_cap_counts_received_elements_on_both_routes() {
    let unknown = || Value::Map(vec![(Value::from("type"), Value::from("zz"))]);
    let text = |n: usize| {
        Value::Map(vec![
            (Value::from("type"), Value::from("text")),
            (Value::from("text"), Value::from(format!("t{n}"))),
        ])
    };
    let texts = |range: std::ops::Range<usize>| -> Vec<RawPart> {
        range.map(|n| text_part(&format!("t{n}"))).collect()
    };
    let unknowns = |n: usize| std::iter::repeat_with(unknown).take(n);
    let cases: Vec<(&str, Vec<Value>, Vec<RawPart>, u32)> = vec![
        (
            "eight unknown types then a text",
            unknowns(8).chain([text(8)]).collect(),
            vec![],
            1,
        ),
        ("nine texts", (0..9).map(text).collect(), texts(0..8), 1),
        (
            "three unknown types then six texts",
            unknowns(3).chain((3..9).map(text)).collect(),
            texts(3..8),
            1,
        ),
        (
            "a non-map, a typeless map and six unknown types then a text",
            [
                Value::from(7),
                Value::Map(vec![(Value::from("text"), Value::from("no type"))]),
            ]
            .into_iter()
            .chain(unknowns(6))
            .chain([text(8)])
            .collect(),
            vec![],
            1,
        ),
        ("ten unknown types", unknowns(10).collect(), vec![], 2),
        (
            "seven unknown types then a text",
            unknowns(7).chain([text(7)]).collect(),
            texts(7..8),
            0,
        ),
    ];
    for (what, items, kept, dropped) in cases {
        let (parts, dropped_on_link) = decoded_parts(items.clone());
        assert_eq!(parts, kept, "link route: {what}");
        assert_eq!(dropped_on_link, dropped, "link route: {what}");

        let PeerLxmf::Peer(peer) = decode_peer_lxmf(&lxmf_data(PeerKind::Message, |data| {
            set_entry(data, "parts", Value::Array(items));
        })) else {
            panic!("a peer message: {what}");
        };
        assert_eq!(peer.parts, kept, "LXMF route: {what}");
        assert_eq!(peer.dropped_parts, dropped, "LXMF route: {what}");

        let message = PeerMessage::new(RawPeerMessage {
            parts: peer.parts,
            dropped_parts: peer.dropped_parts,
            ..raw("hi")
        });
        assert_eq!(message.parts.len(), kept.len(), "admitted: {what}");
        assert_eq!(message.dropped_parts, dropped, "admitted: {what}");
    }
}

/// The received-array cap (SCOPE.md 16.3, MSG-010/011) counts every
/// element past the eighth whatever its shape, composes with a known part dropped
/// inside the first eight and with the unchanged `MAX_PARTS_BYTES` tail drop, and never
/// refuses the message, on both routes.
#[test]
fn received_part_cap_edges_on_both_routes() {
    let text = |s: String| {
        Value::Map(vec![
            (Value::from("type"), Value::from("text")),
            (Value::from("text"), Value::from(s)),
        ])
    };
    let unknown = || Value::Map(vec![(Value::from("type"), Value::from("zz"))]);
    let wide = "\u{1F600}".repeat(4000);
    let cases: Vec<(&str, Vec<Value>, usize, u32)> = vec![
        ("empty list", vec![], 0, 0),
        (
            "exactly eight texts",
            (0..8).map(|n| text(format!("t{n}"))).collect(),
            8,
            0,
        ),
        (
            "eight texts then a non-map, a typeless map and a string",
            (0..8)
                .map(|n| text(format!("t{n}")))
                .chain([
                    Value::from(7),
                    Value::Map(vec![(Value::from("text"), Value::from("no type"))]),
                    Value::from("loose"),
                ])
                .collect(),
            8,
            3,
        ),
        (
            "a text without text, seven unknown types, then a text",
            [Value::Map(vec![
                (Value::from("type"), Value::from("text")),
                (Value::from("text"), Value::from(7)),
            ])]
            .into_iter()
            .chain(std::iter::repeat_with(unknown).take(7))
            .chain([text("ninth".into())])
            .collect(),
            0,
            2,
        ),
        (
            "a thousand texts",
            (0..1000).map(|n| text(format!("t{n}"))).collect(),
            8,
            992,
        ),
        (
            "nine 16 000-byte texts: one past the cap, then the byte cap drops two from the tail",
            (0..9).map(|_| text(wide.clone())).collect(),
            6,
            3,
        ),
    ];
    for (what, items, kept, dropped) in cases {
        let link = from_request_body(&body_entries(PeerKind::Message, |entries| {
            set_entry(entries, "parts", Value::Array(items.clone()));
        }))
        .unwrap_or_else(|err| panic!("link route refused {what}: {err:?}"));
        let PeerLxmf::Peer(lxmf) = decode_peer_lxmf(&lxmf_data(PeerKind::Message, |data| {
            set_entry(data, "parts", Value::Array(items));
        })) else {
            panic!("LXMF route refused {what}");
        };
        assert_eq!(link.parts, lxmf.parts, "routes agree: {what}");
        assert_eq!(
            link.dropped_parts, lxmf.dropped_parts,
            "routes agree: {what}"
        );
        assert!(
            link.parts.len() <= MAX_PARTS,
            "decoded at most eight: {what}"
        );

        let message = PeerMessage::new(RawPeerMessage {
            parts: lxmf.parts,
            dropped_parts: lxmf.dropped_parts,
            ..raw("hi")
        });
        assert_eq!(message.content, "hi", "content stands alone: {what}");
        assert_eq!(message.parts.len(), kept, "kept: {what}");
        assert_eq!(message.dropped_parts, dropped, "dropped: {what}");
    }
}

#[test]
fn a_text_part_over_the_content_cap_is_dropped() {
    let message = PeerMessage::new(with_parts(vec![
        text_part(&"x".repeat(PEER_CONTENT_MAX_CHARS + 1)),
        text_part("fits"),
    ]));
    assert_eq!(
        message.parts,
        vec![Part::Text {
            text: "fits".into()
        }]
    );
    assert_eq!(message.dropped_parts, 1);
}

#[test]
fn a_data_part_over_the_fields_cap_is_dropped() {
    let message = PeerMessage::new(with_parts(vec![
        RawPart::Data {
            data: serde_json::json!({ "blob": "b".repeat(PEER_FIELDS_MAX_BYTES) }),
        },
        RawPart::Data {
            data: serde_json::json!({ "n": 1 }),
        },
    ]));
    assert_eq!(
        message.parts,
        vec![Part::Data {
            data: serde_json::json!({ "n": 1 })
        }]
    );
    assert_eq!(message.dropped_parts, 1);
}

#[test]
fn an_inline_file_over_inline_max_bytes_is_dropped() {
    let tmp = TempDir::new("message-inline-cap");
    let limits = PartLimits {
        inline_max_bytes: 16,
    };
    let message = PeerMessage::new_with(
        with_parts(vec![
            inline_file("big.bin", vec![1; 17]),
            inline_file("small.bin", vec![2; 16]),
        ]),
        &limits,
        Some(&staging(&tmp)),
    );
    assert_eq!(message.dropped_parts, 1);
    assert!(
        matches!(message.parts.as_slice(), [Part::File { name, .. }] if name == "small.bin"),
        "{:?}",
        message.parts
    );
}

#[test]
fn inline_files_past_the_per_message_total_are_dropped_from_the_second() {
    let tmp = TempDir::new("message-inline-total");
    let half = usize::try_from(MAX_INLINE_FILE_TOTAL / 2 + 1).unwrap();
    let limits = PartLimits {
        inline_max_bytes: MAX_INLINE_FILE_TOTAL,
    };
    let message = PeerMessage::new_with(
        with_parts(vec![
            inline_file("first.bin", vec![1; half]),
            inline_file("second.bin", vec![2; half]),
        ]),
        &limits,
        Some(&staging(&tmp)),
    );
    assert_eq!(message.dropped_parts, 1);
    assert!(
        matches!(message.parts.as_slice(), [Part::File { name, .. }] if name == "first.bin"),
        "{:?}",
        message.parts
    );
}

#[test]
fn a_file_part_whose_sha256_does_not_match_is_dropped_and_the_message_kept() {
    let tmp = TempDir::new("message-sha-mismatch");
    let RawPart::File {
        name, size, bytes, ..
    } = inline_file("a.bin", b"hello".to_vec())
    else {
        unreachable!()
    };
    let message = PeerMessage::new_with(
        with_parts(vec![RawPart::File {
            name,
            size,
            sha256: [0; 32],
            bytes,
            reference: None,
        }]),
        &PartLimits::default(),
        Some(&staging(&tmp)),
    );
    assert_eq!(message.content, "hello");
    assert!(message.parts.is_empty());
    assert_eq!(message.dropped_parts, 1);
}

#[test]
fn a_file_part_named_with_dot_dot_is_dropped() {
    let tmp = TempDir::new("message-dot-dot");
    let message = PeerMessage::new_with(
        with_parts(vec![inline_file("../../.bashrc", b"evil".to_vec())]),
        &PartLimits::default(),
        Some(&staging(&tmp)),
    );
    assert!(message.parts.is_empty());
    assert_eq!(message.dropped_parts, 1);
    assert!(!tmp.path.join("inbox").exists());
}

#[test]
fn an_inline_file_is_staged_under_the_peer_directory_and_the_part_carries_the_path() {
    let tmp = TempDir::new("message-staged");
    let bytes = b"# notes\n".to_vec();
    let raw = with_parts(vec![inline_file("docs/notes.md", bytes.clone())]);
    let peer_dir = raw.source_destination.to_lowercase();
    let message = PeerMessage::new_with(raw, &PartLimits::default(), Some(&staging(&tmp)));
    assert_eq!(message.dropped_parts, 0);
    let [
        Part::File {
            name,
            size,
            sha256,
            staged: Some(staged),
            reference: None,
        },
    ] = message.parts.as_slice()
    else {
        panic!("{:?}", message.parts);
    };
    assert_eq!(name, "docs/notes.md");
    assert_eq!(*size, bytes.len() as u64);
    assert_eq!(*sha256, hex_lower(&Sha256::digest(&bytes)));
    assert!(staged.is_absolute());
    let root = dunce::canonicalize(tmp.path.join("inbox")).unwrap();
    assert_eq!(*staged, root.join(peer_dir).join("docs").join("notes.md"));
    assert_eq!(std::fs::read(staged).unwrap(), bytes);
}

#[test]
fn an_inline_file_with_no_staging_inbox_is_dropped_and_counted() {
    let message = PeerMessage::new_with(
        with_parts(vec![inline_file("a.bin", b"hello".to_vec())]),
        &PartLimits::default(),
        None,
    );
    assert!(message.parts.is_empty());
    assert_eq!(message.dropped_parts, 1);
}

#[test]
fn a_reference_file_part_is_kept_with_its_ref_path() {
    let message = PeerMessage::new(with_parts(vec![RawPart::File {
        name: "report.pdf".into(),
        size: 1 << 30,
        sha256: [9; 32],
        bytes: None,
        reference: Some("shared/report.pdf".into()),
    }]));
    assert_eq!(message.dropped_parts, 0);
    assert_eq!(
        message.parts,
        vec![Part::File {
            name: "report.pdf".into(),
            size: 1 << 30,
            sha256: hex_lower(&[9; 32]),
            staged: None,
            reference: Some("shared/report.pdf".into()),
        }]
    );
}

#[test]
fn parts_that_is_not_a_list_reads_as_no_parts_with_one_dropped_on_both_routes() {
    let body = body_entries(PeerKind::Message, |entries| {
        set_entry(entries, "parts", Value::Map(vec![]));
    });
    let decoded = from_request_body(&round_trip(&body)).unwrap();
    assert_eq!(decoded.content, "hi");
    assert!(decoded.parts.is_empty());
    assert_eq!(decoded.dropped_parts, 1);

    let PeerLxmf::Peer(peer) = decode_peer_lxmf(&lxmf_data(PeerKind::Message, |data| {
        set_entry(data, "parts", Value::from("not a list"));
    })) else {
        panic!("a peer message");
    };
    assert_eq!(peer.content, "hi");
    assert!(peer.parts.is_empty());
    assert_eq!(peer.dropped_parts, 1);

    let message = PeerMessage::new(RawPeerMessage {
        dropped_parts: decoded.dropped_parts,
        ..raw(&decoded.content)
    });
    assert_eq!(message.content, "hi");
    assert_eq!(
        message.dropped_parts, 1,
        "the codec's drop reaches the count"
    );
}

#[test]
fn a_thread_that_is_not_a_wire_id_reads_as_absent_so_the_message_is_its_own_thread() {
    for bad in [
        Value::from("has a space"),
        Value::from(""),
        Value::from("t".repeat(PEER_ID_MAX_CHARS + 1)),
        Value::from(7),
        Value::Map(vec![]),
    ] {
        let body = body_entries(PeerKind::Message, |entries| {
            set_entry(entries, "thread", bad.clone());
        });
        let decoded = from_request_body(&round_trip(&body)).unwrap();
        assert_eq!(decoded.thread, None, "{bad:?}");

        let PeerLxmf::Peer(peer) = decode_peer_lxmf(&lxmf_data(PeerKind::Message, |data| {
            set_entry(data, "thread", bad.clone());
        })) else {
            panic!("{bad:?}: a peer message");
        };
        assert_eq!(peer.thread, None, "{bad:?}");

        let message = PeerMessage::new(RawPeerMessage {
            message_id: decoded.id.clone(),
            thread: decoded.thread,
            ..raw(&decoded.content)
        });
        assert_eq!(message.thread(), decoded.id, "{bad:?}");
    }
}

#[test]
fn an_unknown_disposition_on_a_reply_reads_as_answered() {
    let body = body_entries(PeerKind::Reply, |entries| {
        set_entry(entries, "in_reply_to", Value::from("q-1"));
        set_entry(entries, "disposition", Value::from("shrugged"));
    });
    let decoded = from_request_body(&body).unwrap();
    assert_eq!(decoded.disposition, Some(Disposition::Answered));
}

#[test]
fn kind_and_disposition_names_round_trip_and_match_case_sensitively() {
    // The exhaustive match makes a new variant name itself here; the contains and length
    // checks catch an entry dropped from or swapped in ALL, not a new variant left out of both.
    for kind in [
        PeerKind::Message,
        PeerKind::Ask,
        PeerKind::Reply,
        PeerKind::Bulletin,
        PeerKind::Task,
    ] {
        match kind {
            PeerKind::Message
            | PeerKind::Ask
            | PeerKind::Reply
            | PeerKind::Bulletin
            | PeerKind::Task => {}
        }
        assert!(PeerKind::ALL.contains(&kind), "{kind:?} missing from ALL");
    }
    assert_eq!(PeerKind::ALL.len(), 5);
    assert_eq!(
        PeerKind::ALL.map(PeerKind::wire_name),
        ["message", "ask", "reply", "bulletin", "task"]
    );
    for kind in PeerKind::ALL {
        assert_eq!(PeerKind::from_wire_name(kind.wire_name()), Some(kind));
        assert_eq!(
            serde_json::to_value(kind).unwrap(),
            serde_json::Value::String(kind.wire_name().to_string())
        );
    }
    for disposition in [
        Disposition::Answered,
        Disposition::Escalated,
        Disposition::Refused,
        Disposition::BudgetExhausted,
        Disposition::Accepted,
        Disposition::Failed,
    ] {
        match disposition {
            Disposition::Answered
            | Disposition::Escalated
            | Disposition::Refused
            | Disposition::BudgetExhausted
            | Disposition::Accepted
            | Disposition::Failed => {}
        }
        assert!(
            Disposition::ALL.contains(&disposition),
            "{disposition:?} missing from ALL"
        );
    }
    assert_eq!(Disposition::ALL.len(), 6);
    assert_eq!(
        Disposition::ALL.map(Disposition::wire_name),
        [
            "answered",
            "escalated",
            "refused",
            "budget_exhausted",
            "accepted",
            "failed"
        ]
    );
    for disposition in Disposition::ALL {
        assert_eq!(
            Disposition::from_wire_name(disposition.wire_name()),
            Some(disposition)
        );
        assert_eq!(
            serde_json::to_value(disposition).unwrap(),
            serde_json::Value::String(disposition.wire_name().to_string())
        );
    }
    for name in ["shout", "Ask", "ASK", ""] {
        assert_eq!(PeerKind::from_wire_name(name), None, "{name}");
        let body = body_entries(PeerKind::Message, |entries| {
            set_entry(entries, "kind", Value::from(name));
        });
        assert_eq!(
            from_request_body(&body).map(|_| ()),
            Err("kind is missing or unknown"),
            "{name}"
        );
    }
    for name in ["shrugged", "Refused", "ESCALATED", "budget-exhausted"] {
        assert_eq!(Disposition::from_wire_name(name), None, "{name}");
        let body = body_entries(PeerKind::Reply, |entries| {
            set_entry(entries, "in_reply_to", Value::from("q-1"));
            set_entry(entries, "disposition", Value::from(name));
        });
        let decoded = from_request_body(&body).unwrap();
        assert_eq!(decoded.disposition, Some(Disposition::Answered), "{name}");
    }
}

#[test]
fn a_disposition_on_a_non_reply_is_ignored() {
    let body = body_entries(PeerKind::Ask, |entries| {
        set_entry(entries, "disposition", Value::from("refused"));
        set_entry(entries, "retry_after", Value::from(30));
    });
    let decoded = from_request_body(&body).unwrap();
    assert_eq!(decoded.disposition, None);
    assert_eq!(decoded.retry_after, None);
}

#[test]
fn a_retry_after_is_kept_only_beside_a_refused_or_budget_exhausted_disposition() {
    for (sent, read, kept) in [
        (None, Disposition::Answered, None),
        (Some("answered"), Disposition::Answered, None),
        (Some("shrugged"), Disposition::Answered, None),
        (Some("escalated"), Disposition::Escalated, None),
        (Some("refused"), Disposition::Refused, Some(30)),
        (
            Some("budget_exhausted"),
            Disposition::BudgetExhausted,
            Some(30),
        ),
    ] {
        let with_retry = |entries: &mut Vec<(Value, Value)>| {
            set_entry(entries, "in_reply_to", Value::from("q-1"));
            set_entry(entries, "retry_after", Value::from(30u64));
            if let Some(name) = sent {
                set_entry(entries, "disposition", Value::from(name));
            }
        };
        let decoded = from_request_body(&body_entries(PeerKind::Reply, with_retry)).unwrap();
        assert_eq!(decoded.disposition, Some(read), "{sent:?}");
        assert_eq!(decoded.retry_after, kept, "{sent:?}");

        let PeerLxmf::Peer(peer) = decode_peer_lxmf(&lxmf_data(PeerKind::Reply, with_retry)) else {
            panic!("a peer message");
        };
        assert_eq!(peer.disposition, Some(read), "{sent:?}");
        assert_eq!(peer.retry_after, kept, "{sent:?}");
    }
}

#[test]
fn a_retry_after_past_u32_reads_as_none() {
    let body = body_entries(PeerKind::Reply, |entries| {
        set_entry(entries, "in_reply_to", Value::from("q-1"));
        set_entry(entries, "disposition", Value::from("refused"));
        set_entry(entries, "retry_after", Value::from(u64::from(u32::MAX) + 1));
    });
    let decoded = from_request_body(&body).unwrap();
    assert_eq!(decoded.disposition, Some(Disposition::Refused));
    assert_eq!(decoded.retry_after, None);
}

/// `retry_after` is an unsigned integer that fits in 32 bits: `u32::MAX` itself is
/// kept, a negative number or a float reads as none.
#[test]
fn a_retry_after_is_kept_up_to_u32_max_and_only_as_an_unsigned_integer() {
    for (sent, read) in [
        (Value::from(u64::from(u32::MAX)), Some(u32::MAX)),
        (Value::from(0u64), Some(0)),
        (Value::from(-1i64), None),
        (Value::F64(30.0), None),
        (Value::from("30"), None),
    ] {
        let body = body_entries(PeerKind::Reply, |entries| {
            set_entry(entries, "in_reply_to", Value::from("q-1"));
            set_entry(entries, "disposition", Value::from("refused"));
            set_entry(entries, "retry_after", sent.clone());
        });
        let decoded = from_request_body(&body).unwrap();
        assert_eq!(decoded.retry_after, read, "{sent:?}");
    }
}

/// A key sent twice reads as its first occurrence on both routes, and a nil first
/// occurrence reads as absent and hides the later value.
#[test]
fn a_repeated_body_key_reads_as_its_first_occurrence_even_when_that_is_nil() {
    let body = body_entries(PeerKind::Message, |entries| {
        entries.push((Value::from("content"), Value::from("second")));
        entries.push((Value::from("kind"), Value::from("bulletin")));
        entries.push((Value::from("title"), Value::Nil));
        entries.push((Value::from("title"), Value::from("hidden")));
        entries.push((Value::from("thread"), Value::Nil));
        entries.push((Value::from("thread"), Value::from("t-1")));
    });
    let decoded = from_request_body(&round_trip(&body)).unwrap();
    assert_eq!(decoded.content, "hi");
    assert_eq!(decoded.kind, PeerKind::Message);
    assert_eq!(decoded.title, None);
    assert_eq!(decoded.thread, None);

    let hidden_content = body_entries(PeerKind::Message, |entries| {
        set_entry(entries, "content", Value::Nil);
        entries.push((Value::from("content"), Value::from("hidden")));
    });
    assert_eq!(
        from_request_body(&hidden_content).map(|body| body.content),
        Err("content is missing, not text or too long")
    );
    let hidden_ts = body_entries(PeerKind::Message, |entries| {
        set_entry(entries, "ts", Value::Nil);
        entries.push((Value::from("ts"), Value::F64(5.0)));
    });
    assert_eq!(
        from_request_body(&hidden_ts).map(|body| body.timestamp),
        Ok(None)
    );
    let hidden_version = body_entries(PeerKind::Message, |entries| {
        entries.insert(0, (Value::from("v"), Value::Nil));
    });
    assert_eq!(
        from_request_body(&hidden_version).map(|body| body.content),
        Err("v is missing or not the supported version")
    );
    let reply_retry = body_entries(PeerKind::Reply, |entries| {
        set_entry(entries, "in_reply_to", Value::from("q-1"));
        set_entry(entries, "retry_after", Value::from(30u64));
        entries.push((Value::from("retry_after"), Value::from(60u64)));
        set_entry(entries, "disposition", Value::from("refused"));
        entries.push((Value::from("disposition"), Value::from("declined")));
    });
    let decoded = from_request_body(&reply_retry).unwrap();
    assert_eq!(decoded.retry_after, Some(30));
    assert_eq!(decoded.disposition, Some(Disposition::Refused));

    let mut first_id = String::new();
    let PeerLxmf::Peer(peer) = decode_peer_lxmf(&lxmf_data(PeerKind::Message, |data| {
        first_id = data
            .iter()
            .find(|(key, _)| key.as_str() == Some("id"))
            .and_then(|(_, id)| id.as_str())
            .unwrap()
            .to_string();
        data.push((Value::from("id"), Value::from("second-id")));
        data.push((Value::from("kind"), Value::from("bulletin")));
    })) else {
        panic!("a peer message");
    };
    assert_eq!(peer.id, first_id);
    assert_eq!(peer.kind, PeerKind::Message);
    assert_eq!(
        decode_peer_lxmf(&lxmf_data(PeerKind::Message, |data| {
            set_entry(data, "id", Value::Nil);
            data.push((Value::from("id"), Value::from("later-id")));
        })),
        PeerLxmf::Malformed("id is missing or blank")
    );
}

/// Text on the message route is a `str` only, read lossily: a `str` whose bytes are
/// not UTF-8 is kept with replacement characters, not refused, and a `bin` is the
/// wrong type.
#[test]
fn body_text_is_str_only_read_lossily_including_a_str_that_is_not_utf8() {
    use crate::mesh::test_support::non_utf8_str;

    let body = body_entries(PeerKind::Message, |entries| {
        set_entry(entries, "content", non_utf8_str(&[0xff, b'h', b'i']));
        set_entry(entries, "title", non_utf8_str(&[b't', 0xfe]));
    });
    let decoded = from_request_body(&body).unwrap();
    assert_eq!(decoded.content, "\u{FFFD}hi");
    assert_eq!(decoded.title.as_deref(), Some("t\u{FFFD}"));
    let body = body_entries(PeerKind::Message, |entries| {
        set_entry(entries, "title", Value::Binary(vec![b't', 0xfe]));
    });
    assert_eq!(
        from_request_body(&body).map(|body| body.title),
        Err("title is not text or is too long")
    );
    let body = body_entries(PeerKind::Message, |entries| {
        set_entry(entries, "thread", Value::Binary(b"t-1".to_vec()));
    });
    assert_eq!(from_request_body(&body).map(|body| body.thread), Ok(None));

    assert_eq!(
        decode_peer_lxmf(&lxmf_data(PeerKind::Message, |data| {
            set_entry(data, "id", Value::Binary(b"lx-1".to_vec()));
        })),
        PeerLxmf::Malformed("id is missing or blank")
    );
    assert_eq!(
        decode_peer_lxmf(&lxmf_data(PeerKind::Message, |data| {
            set_entry(data, "kind", Value::Binary(b"ask".to_vec()));
        })),
        PeerLxmf::Malformed("kind is missing or unknown")
    );
    // Set after lxmf_data's round trip, since rmpv writes a str that is not UTF-8 as a bin.
    let mut message = lxmf_data(PeerKind::Message, |_| {});
    let Some(Value::Map(fields)) = &mut message.fields else {
        unreachable!()
    };
    let Some((_, Value::Map(data))) = fields
        .iter_mut()
        .find(|(key, _)| key.as_u64() == Some(u64::from(FIELD_CUSTOM_DATA)))
    else {
        unreachable!()
    };
    set_entry(data, "id", non_utf8_str(&[0xff, b'a']));
    assert_eq!(
        decode_peer_lxmf(&message),
        PeerLxmf::Malformed("id is too long or has characters outside the id alphabet"),
        "a str that is not UTF-8 is read, not taken as missing"
    );
}

fn bin(text: &str) -> Value {
    Value::Binary(text.as_bytes().to_vec())
}

/// A `bin` holding a valid value in a `str` field of a link body takes the action an
/// integer there takes: it is never read as text.
#[test]
fn link_body_str_fields_take_the_wrong_type_action_for_a_bin() {
    for (key, sent, refusal) in [
        ("kind", "message", "kind is missing or unknown"),
        (
            "id",
            "m-1",
            "id is missing, blank, too long or outside the id alphabet",
        ),
        ("in_reply_to", "m-0", "in_reply_to is not a message id"),
        ("title", "t", "title is not text or is too long"),
        ("content", "hi", "content is missing, not text or too long"),
    ] {
        let body = body_entries(PeerKind::Message, |entries| {
            set_entry(entries, key, bin(sent));
        });
        assert_eq!(
            from_request_body(&body).map(|body| body.id),
            Err(refusal),
            "{key}"
        );
    }

    let body = body_entries(PeerKind::Message, |entries| {
        set_entry(entries, "thread", bin("t-1"));
    });
    assert_eq!(
        from_request_body(&body).map(|body| body.thread),
        Ok(None),
        "a bin thread reads as absent"
    );
    let body = body_entries(PeerKind::Reply, |entries| {
        set_entry(entries, "in_reply_to", Value::from("q-1"));
        set_entry(entries, "disposition", bin("refused"));
    });
    assert_eq!(
        from_request_body(&body).map(|body| body.disposition),
        Ok(Some(Disposition::Answered)),
        "a bin disposition reads as answered"
    );

    for (what, part, dropped) in [
        (
            "type",
            Value::Map(vec![
                (Value::from("type"), bin("text")),
                (Value::from("text"), Value::from("x")),
            ]),
            0,
        ),
        (
            "text",
            Value::Map(vec![
                (Value::from("type"), Value::from("text")),
                (Value::from("text"), bin("x")),
            ]),
            1,
        ),
        ("name", file_part(|entries| entries[1].1 = bin("a.bin")), 1),
        (
            "ref.path",
            file_part(|entries| {
                entries[4].1 = Value::Map(vec![(Value::from("path"), bin("shared/a.bin"))]);
            }),
            1,
        ),
    ] {
        assert_eq!(decoded_parts(vec![part]), (vec![], dropped), "part {what}");
    }
}

/// The same holds in the custom data of a stored LXMF message, where the core fields
/// make the message malformed instead of refusing it.
#[test]
fn lxmf_custom_data_str_fields_take_the_wrong_type_action_for_a_bin() {
    for (key, sent, why) in [
        ("kind", "message", "kind is missing or unknown"),
        ("id", "m-1", "id is missing or blank"),
        ("in_reply_to", "m-0", "in_reply_to is not a message id"),
    ] {
        assert_eq!(
            decode_peer_lxmf(&lxmf_data(PeerKind::Message, |data| {
                set_entry(data, key, bin(sent));
            })),
            PeerLxmf::Malformed(why),
            "{key}"
        );
    }

    let peer = |message: InboundMessage| match decode_peer_lxmf(&message) {
        PeerLxmf::Peer(peer) => *peer,
        other => panic!("not a peer message: {other:?}"),
    };
    let thread = peer(lxmf_data(PeerKind::Message, |data| {
        set_entry(data, "thread", bin("t-1"));
    }))
    .thread;
    assert_eq!(thread, None, "a bin thread reads as absent");
    let disposition = peer(lxmf_data(PeerKind::Reply, |data| {
        set_entry(data, "in_reply_to", Value::from("q-1"));
        set_entry(data, "disposition", bin("refused"));
    }))
    .disposition;
    assert_eq!(
        disposition,
        Some(Disposition::Answered),
        "a bin disposition reads as answered"
    );

    for (what, part, dropped) in [
        (
            "type",
            Value::Map(vec![
                (Value::from("type"), bin("text")),
                (Value::from("text"), Value::from("x")),
            ]),
            0,
        ),
        (
            "text",
            Value::Map(vec![
                (Value::from("type"), Value::from("text")),
                (Value::from("text"), bin("x")),
            ]),
            1,
        ),
        ("name", file_part(|entries| entries[1].1 = bin("a.bin")), 1),
        (
            "ref.path",
            file_part(|entries| {
                entries[4].1 = Value::Map(vec![(Value::from("path"), bin("shared/a.bin"))]);
            }),
            1,
        ),
    ] {
        let read = peer(lxmf_data(PeerKind::Message, |data| {
            set_entry(data, "parts", Value::Array(vec![part]));
        }));
        assert_eq!(
            (read.parts, read.dropped_parts),
            (vec![], dropped),
            "part {what}"
        );
    }
}

/// The LXMF title and content slots are LXMF bytes, not msgpack `str` fields: they
/// are read as text, lossily where the bytes are not UTF-8.
#[test]
fn lxmf_title_and_content_slots_are_bytes_read_as_text() {
    let read = |title: &[u8], content: &[u8]| {
        let message = InboundMessage {
            title: Some(title.to_vec()),
            content: Some(content.to_vec()),
            ..lxmf_data(PeerKind::Message, |_| {})
        };
        match decode_peer_lxmf(&message) {
            PeerLxmf::Peer(peer) => (peer.title, peer.content),
            other => panic!("not a peer message: {other:?}"),
        }
    };
    assert_eq!(
        read(b"ping", b"hi"),
        (Some("ping".to_string()), "hi".to_string())
    );
    assert_eq!(
        read(&[b't', 0xfe], &[0xff, b'h', b'i']),
        (Some("t\u{FFFD}".to_string()), "\u{FFFD}hi".to_string())
    );
}

/// `ts` is any finite number, integers included; an infinity reads as absent.
#[test]
fn ts_reads_any_finite_number_and_an_infinity_as_absent() {
    for (sent, read) in [
        (Value::from(-3i64), Some(-3.0)),
        (Value::from(7u64), Some(7.0)),
        (Value::F32(1.5), Some(1.5)),
        (Value::F64(f64::INFINITY), None),
        (Value::F64(f64::NEG_INFINITY), None),
        (Value::Binary(b"1".to_vec()), None),
    ] {
        let body = body_entries(PeerKind::Message, |entries| {
            set_entry(entries, "ts", sent.clone());
        });
        assert_eq!(
            from_request_body(&body).map(|body| body.timestamp),
            Ok(read),
            "{sent:?}"
        );
    }
}

/// Only string keys name a field; an integer key is skipped whatever it holds.
#[test]
fn integer_body_keys_name_nothing() {
    let body = body_entries(PeerKind::Message, |entries| {
        entries.retain(|(key, _)| key.as_str() != Some("content"));
        entries.push((Value::from(0u64), Value::from("hi")));
    });
    assert_eq!(
        from_request_body(&body).map(|body| body.content),
        Err("content is missing, not text or too long")
    );
    let body = body_entries(PeerKind::Message, |entries| {
        entries.insert(0, (Value::from(1u64), Value::from("title")));
    });
    assert_eq!(from_request_body(&body).map(|body| body.title), Ok(None));
}

fn decoded_parts(parts: Vec<Value>) -> (Vec<RawPart>, u32) {
    let body = body_entries(PeerKind::Message, |entries| {
        set_entry(entries, "parts", Value::Array(parts));
    });
    let decoded = from_request_body(&body).unwrap();
    (decoded.parts, decoded.dropped_parts)
}

fn file_part(edit: impl FnOnce(&mut Vec<(Value, Value)>)) -> Value {
    let mut entries = vec![
        (Value::from("type"), Value::from("file")),
        (Value::from("name"), Value::from("a.bin")),
        (Value::from("size"), Value::from(5u64)),
        (Value::from("sha256"), Value::Binary(vec![9; 32])),
        (
            Value::from("ref"),
            Value::Map(vec![(Value::from("path"), Value::from("shared/a.bin"))]),
        ),
    ];
    edit(&mut entries);
    Value::Map(entries)
}

/// Inside a part a repeated key reads as its first occurrence, a nil first occurrence
/// hides the rest, and a `data` part alone keeps a nil as JSON null.
#[test]
fn a_part_reads_its_first_repeated_key_and_a_data_part_keeps_nil_as_null() {
    use crate::mesh::test_support::non_utf8_str;

    let (parts, dropped) = decoded_parts(vec![
        Value::Map(vec![
            (Value::from("type"), Value::from("text")),
            (Value::from("type"), Value::from("sticker")),
            (Value::from("text"), Value::from("first")),
            (Value::from("text"), Value::from("second")),
        ]),
        Value::Map(vec![
            (Value::from("type"), Value::from("data")),
            (Value::from("data"), Value::Nil),
            (Value::from("data"), Value::from(5u64)),
        ]),
        Value::Map(vec![
            (Value::from("type"), Value::from("text")),
            (Value::from("text"), Value::Nil),
            (Value::from("text"), Value::from("hidden")),
        ]),
        Value::Map(vec![
            (Value::from("type"), Value::Nil),
            (Value::from("type"), Value::from("text")),
            (Value::from("text"), Value::from("skipped")),
        ]),
        Value::Map(vec![
            (Value::from(0u64), Value::from("text")),
            (Value::from("text"), Value::from("no type")),
        ]),
    ]);
    assert_eq!(
        parts,
        vec![
            text_part("first"),
            RawPart::Data {
                data: serde_json::Value::Null
            },
        ]
    );
    assert_eq!(dropped, 1, "only the text part whose text is nil counts");

    let (parts, dropped) = decoded_parts(vec![Value::Map(vec![
        (Value::from("type"), Value::from("text")),
        (Value::from("text"), non_utf8_str(&[0xff, b'x'])),
    ])]);
    assert_eq!((parts, dropped), (vec![text_part("\u{FFFD}x")], 0));
    let (parts, dropped) = decoded_parts(vec![Value::Map(vec![
        (Value::from("type"), Value::Binary(b"text".to_vec())),
        (Value::from("text"), Value::from("x")),
    ])]);
    assert_eq!(
        (parts, dropped),
        (vec![], 0),
        "a bin type is no type, so the part is skipped uncounted"
    );
}

/// A file part's `sha256` is a `bin` of exactly 32 bytes; anything else drops the
/// part. Its `ref` map reads its first `path`, and a nil or `bin` first `path` drops it.
#[test]
fn a_file_part_needs_a_32_byte_bin_digest_and_reads_its_ref_path_first_wins() {
    let reference = |part: &RawPart| match part {
        RawPart::File { reference, .. } => reference.clone(),
        other => panic!("{other:?}"),
    };
    let (parts, dropped) = decoded_parts(vec![file_part(|_| {})]);
    assert_eq!(dropped, 0);
    assert_eq!(
        parts.iter().map(reference).collect::<Vec<_>>(),
        [Some("shared/a.bin".to_string())]
    );

    for wrong in [
        Value::Binary(vec![9; 31]),
        Value::Binary(vec![9; 33]),
        Value::from("9".repeat(32)),
        Value::Nil,
    ] {
        let (parts, dropped) = decoded_parts(vec![file_part(|entries| {
            entries[3].1 = wrong.clone();
        })]);
        assert_eq!((parts.len(), dropped), (0, 1), "{wrong:?}");
    }

    let (parts, dropped) = decoded_parts(vec![file_part(|entries| {
        entries.insert(3, (Value::from("sha256"), Value::Binary(vec![1; 31])));
    })]);
    assert_eq!((parts.len(), dropped), (0, 1), "the first digest is read");

    let (parts, dropped) = decoded_parts(vec![file_part(|entries| {
        entries[4].1 = Value::Map(vec![
            (Value::from("path"), Value::from("shared/first")),
            (Value::from("path"), Value::from("shared/second")),
        ]);
    })]);
    assert_eq!(dropped, 0);
    assert_eq!(
        parts.iter().map(reference).collect::<Vec<_>>(),
        [Some("shared/first".to_string())]
    );

    let (parts, dropped) = decoded_parts(vec![file_part(|entries| {
        entries[4].1 = Value::Map(vec![
            (Value::from("path"), Value::Binary(b"shared/first".to_vec())),
            (Value::from("path"), Value::from("shared/second")),
        ]);
    })]);
    assert_eq!((parts.len(), dropped), (0, 1), "a bin first path drops it");

    let (parts, dropped) = decoded_parts(vec![file_part(|entries| {
        entries[4].1 = Value::Map(vec![
            (Value::from("path"), Value::Nil),
            (Value::from("path"), Value::from("shared/hidden")),
        ]);
    })]);
    assert_eq!((parts.len(), dropped), (0, 1));
}

/// The acknowledgement's `id` is a UTF-8 `str` only, `received` is a boolean only, and
/// each key reads as its first occurrence.
#[test]
fn received_reply_reads_a_strict_str_id_and_first_occurrences() {
    let reply = |entries: Vec<(Value, Value)>| Value::Map(entries);
    let received = |value: Value| (Value::from("received"), value);
    let id = |value: Value| (Value::from("id"), value);
    assert!(is_received_reply(
        &reply(vec![received(Value::from(true)), id(Value::from("abc"))]),
        "abc"
    ));
    for (what, entries) in [
        (
            "a bin id",
            vec![
                received(Value::from(true)),
                id(Value::Binary(b"abc".to_vec())),
            ],
        ),
        (
            "an int received",
            vec![received(Value::from(1u64)), id(Value::from("abc"))],
        ),
        (
            "a false first received",
            vec![
                received(Value::from(false)),
                received(Value::from(true)),
                id(Value::from("abc")),
            ],
        ),
        (
            "a nil first received",
            vec![
                received(Value::Nil),
                received(Value::from(true)),
                id(Value::from("abc")),
            ],
        ),
        (
            "another first id",
            vec![
                received(Value::from(true)),
                id(Value::from("abd")),
                id(Value::from("abc")),
            ],
        ),
        (
            "an integer key",
            vec![
                (Value::from(0u64), Value::from(true)),
                id(Value::from("abc")),
            ],
        ),
    ] {
        assert!(!is_received_reply(&reply(entries), "abc"), "{what}");
    }
}

#[test]
fn a_staged_part_serialises_its_path_and_never_bytes() {
    let tmp = TempDir::new("message-staged-json");
    let message = PeerMessage::new_with(
        with_parts(vec![inline_file("a.bin", b"secret bytes".to_vec())]),
        &PartLimits::default(),
        Some(&staging(&tmp)),
    );
    assert_eq!(message.parts.len(), 1);
    let json = serde_json::to_string(&message).unwrap();
    assert!(json.contains("\"staged\""), "{json}");
    assert!(!json.contains("\"bytes\""), "{json}");
    assert!(!json.contains("secret bytes"), "{json}");
}

#[test]
fn a_wire_reader_that_predates_parts_sees_a_plain_v1_body() {
    let out = OutboundPeer::with_parts(
        PeerKind::Reply,
        "the answer",
        None,
        Some("q-1"),
        None,
        vec![text_part("aside")],
        &PartLimits::default(),
    )
    .unwrap()
    .with_thread(Some("t-1".into()))
    .unwrap()
    .with_disposition(Disposition::Refused, Some(60));
    let Value::Map(mut entries) = to_request_body(&out, 1.0) else {
        unreachable!()
    };
    for key in ["parts", "thread", "disposition", "retry_after"] {
        assert!(
            entries.iter().any(|(k, _)| k.as_str() == Some(key)),
            "{key} is on the wire"
        );
        entries.retain(|(k, _)| k.as_str() != Some(key));
    }
    let decoded = from_request_body(&round_trip(&Value::Map(entries))).unwrap();
    assert_eq!(decoded.id, out.id);
    assert_eq!(decoded.content, "the answer");
    assert_eq!(decoded.in_reply_to.as_deref(), Some("q-1"));
    assert_eq!(decoded.thread, None);
    assert_eq!(decoded.disposition, Some(Disposition::Answered));
    assert_eq!(decoded.retry_after, None);
    assert!(decoded.parts.is_empty());
}

/// A reply with every optional key set, for the key-order checks on both routes.
fn every_optional_key_reply() -> OutboundPeer {
    OutboundPeer::with_parts(
        PeerKind::Reply,
        "the answer",
        Some("Re: question"),
        Some("q-1"),
        Some(serde_json::json!({ "n": 1 })),
        vec![text_part("aside")],
        &PartLimits::default(),
    )
    .unwrap()
    .with_thread(Some("t-1".into()))
    .unwrap()
    .with_disposition(Disposition::Refused, Some(60))
}

/// An ask with every optional key set, including the disposition and retry_after the
/// sender's kind guard keeps off a non-reply.
fn every_optional_key_ask() -> OutboundPeer {
    OutboundPeer::with_parts(
        PeerKind::Ask,
        "a question",
        Some("Question"),
        None,
        Some(serde_json::json!({ "n": 1 })),
        vec![text_part("aside")],
        &PartLimits::default(),
    )
    .unwrap()
    .with_thread(Some("t-1".into()))
    .unwrap()
    .with_disposition(Disposition::Refused, Some(60))
}

fn lxmf_custom_data(message: &OutboundPeer) -> Vec<(Value, Value)> {
    let stored = peer_lxmf_message(message, &OriginName([7u8; NAME_HASH_LEN]));
    let Some(Value::Map(mut fields)) = stored.fields else {
        unreachable!()
    };
    let Some(index) = fields
        .iter()
        .position(|(key, _)| key.as_u64() == Some(u64::from(FIELD_CUSTOM_DATA)))
    else {
        unreachable!()
    };
    let (_, Value::Map(data)) = fields.swap_remove(index) else {
        unreachable!()
    };
    data
}

fn lxmf_custom_data_keys(message: &OutboundPeer) -> Vec<String> {
    keys_of(&lxmf_custom_data(message))
}

fn link_entries(message: &OutboundPeer) -> Vec<(Value, Value)> {
    let Value::Map(entries) = to_request_body(message, 1_700_000_000.5) else {
        unreachable!()
    };
    entries
}

fn keys_of(entries: &[(Value, Value)]) -> Vec<String> {
    entries
        .iter()
        .map(|(k, _)| k.as_str().unwrap().to_string())
        .collect()
}

fn entry<'e>(entries: &'e [(Value, Value)], key: &str) -> Option<&'e Value> {
    entries
        .iter()
        .find(|(k, _)| k.as_str() == Some(key))
        .map(|(_, value)| value)
}

#[test]
fn a_reply_with_every_optional_key_is_emitted_in_the_specified_order() {
    fn keys(message: &OutboundPeer) -> Vec<String> {
        let Value::Map(entries) = to_request_body(message, 1.0) else {
            unreachable!()
        };
        entries
            .iter()
            .map(|(k, _)| k.as_str().unwrap().to_string())
            .collect()
    }

    assert_eq!(
        keys(&every_optional_key_reply()),
        [
            "v",
            "kind",
            "id",
            "in_reply_to",
            "thread",
            "title",
            "content",
            "fields",
            "disposition",
            "retry_after",
            "parts",
            "ts",
        ]
    );
    assert_eq!(
        keys(&every_optional_key_ask()),
        [
            "v", "kind", "id", "thread", "title", "content", "fields", "parts", "ts",
        ]
    );
}

#[test]
fn a_reply_with_every_optional_key_rides_lxmf_custom_data_in_the_specified_order() {
    assert_eq!(
        lxmf_custom_data_keys(&every_optional_key_reply()),
        [
            "kind",
            "id",
            "in_reply_to",
            "thread",
            "name_hash",
            "fields",
            "disposition",
            "retry_after",
            "parts",
        ]
    );
    assert_eq!(
        lxmf_custom_data_keys(&every_optional_key_ask()),
        ["kind", "id", "thread", "name_hash", "fields", "parts"]
    );
}

#[test]
fn a_full_reply_carries_every_key_with_its_wire_type_on_both_routes() {
    let message = every_optional_key_reply();
    let fields = rmpv_from_json(message.fields.as_ref().unwrap());
    let parts = encode_parts(&message.parts);
    let kind = Value::from(PeerKind::Reply.wire_name());
    let id = Value::from(message.id.as_str());
    let disposition = Value::from(Disposition::Refused.wire_name());
    let retry_after = Value::from(60u32);
    assert!(matches!(&retry_after, Value::Integer(n) if n.as_u64() == Some(60)));

    assert_eq!(
        link_entries(&message),
        vec![
            (Value::from("v"), Value::from(PEER_WIRE_VERSION)),
            (Value::from("kind"), kind.clone()),
            (Value::from("id"), id.clone()),
            (Value::from("in_reply_to"), Value::from("q-1")),
            (Value::from("thread"), Value::from("t-1")),
            (Value::from("title"), Value::from("Re: question")),
            (Value::from("content"), Value::from("the answer")),
            (Value::from("fields"), fields.clone()),
            (Value::from("disposition"), disposition.clone()),
            (Value::from("retry_after"), retry_after.clone()),
            (Value::from("parts"), parts.clone()),
            (Value::from("ts"), Value::F64(1_700_000_000.5)),
        ]
    );
    assert_eq!(
        lxmf_custom_data(&message),
        vec![
            (Value::from("kind"), kind),
            (Value::from("id"), id),
            (Value::from("in_reply_to"), Value::from("q-1")),
            (Value::from("thread"), Value::from("t-1")),
            (
                Value::from("name_hash"),
                Value::Binary(vec![7u8; NAME_HASH_LEN])
            ),
            (Value::from("fields"), fields),
            (Value::from("disposition"), disposition),
            (Value::from("retry_after"), retry_after),
            (Value::from("parts"), parts),
        ]
    );
}

#[test]
fn a_non_reply_carrying_a_disposition_sends_neither_key_on_either_route() {
    let message =
        outbound(PeerKind::Message, "hi").with_disposition(Disposition::Answered, Some(30));

    assert_eq!(
        keys_of(&link_entries(&message)),
        ["v", "kind", "id", "content", "ts"]
    );
    assert_eq!(lxmf_custom_data_keys(&message), ["kind", "id", "name_hash"]);
}

#[test]
fn a_reply_with_retry_after_but_no_disposition_sends_neither_key_on_either_route() {
    let message = OutboundPeer {
        retry_after: Some(30),
        ..outbound(PeerKind::Reply, "hi")
    };

    assert_eq!(
        keys_of(&link_entries(&message)),
        ["v", "kind", "id", "content", "ts"]
    );
    assert_eq!(lxmf_custom_data_keys(&message), ["kind", "id", "name_hash"]);
}

/// The receiver drops `in_reply_to` on a bulletin; the sender still sends it.
#[test]
fn a_bulletin_keeps_in_reply_to_on_both_routes() {
    let message = OutboundPeer::new(PeerKind::Bulletin, "hi", None, Some("q-1"), None).unwrap();

    for entries in [link_entries(&message), lxmf_custom_data(&message)] {
        assert_eq!(entry(&entries, "in_reply_to"), Some(&Value::from("q-1")));
    }
}

#[test]
fn an_empty_fields_object_is_sent_as_an_empty_map_on_both_routes() {
    let message = OutboundPeer::new(
        PeerKind::Message,
        "hi",
        None,
        None,
        Some(serde_json::json!({})),
    )
    .unwrap();

    for entries in [link_entries(&message), lxmf_custom_data(&message)] {
        assert_eq!(entry(&entries, "fields"), Some(&Value::Map(Vec::new())));
    }
}

#[test]
fn empty_content_is_still_sent_on_the_link() {
    let message = OutboundPeer {
        content: String::new(),
        ..outbound(PeerKind::Message, "hi")
    };

    assert_eq!(
        entry(&link_entries(&message), "content"),
        Some(&Value::from(""))
    );
}

/// Every cap at once: with content, title, both ids, fields and parts of all four
/// shapes (text, data, inline file, reference file) at their caps together, the message
/// still fits under both receivers' bounds and every field survives encode then decode
/// byte-for-byte on both routes.
#[test]
fn a_message_at_every_cap_fits_under_both_receiver_bounds_on_both_routes() {
    const TEXT_PARTS: usize = 4;
    let ts = 1_700_000_000.5;
    let content = "\u{10000}".repeat(PEER_CONTENT_MAX_CHARS);
    let title = "\u{10000}".repeat(PEER_TITLE_MAX_CHARS);
    let in_reply_to = "a".repeat(PEER_ID_MAX_CHARS);
    let thread = "b".repeat(PEER_ID_MAX_CHARS);
    // A fixmap, the `k` key and a str16 header take 6 bytes.
    let fields = serde_json::json!({ "k": "x".repeat(PEER_FIELDS_MAX_BYTES - 6) });
    assert_eq!(packed_len(&rmpv_from_json(&fields)), PEER_FIELDS_MAX_BYTES);
    let name = "n".repeat(1_024);
    let large = usize::try_from(DEFAULT_INLINE_MAX_BYTES).unwrap();
    // The inline total counts payloads only; the bin headers count toward the parts cap.
    let small = usize::try_from(MAX_INLINE_FILE_TOTAL).unwrap() - large;
    let fixed = vec![
        inline_file(&name, vec![0xAB; large]),
        inline_file(&name, vec![0xCD; small]),
        RawPart::Data {
            data: fields.clone(),
        },
        RawPart::File {
            name: "report.pdf".into(),
            size: u64::MAX,
            sha256: [0xEE; 32],
            bytes: None,
            reference: Some(name.clone()),
        },
    ];
    let assemble = |texts: &[String]| {
        let mut parts = fixed.clone();
        parts.extend(texts.iter().map(|text| text_part(text)));
        parts
    };

    // Pad the text parts until the encoded list lands exactly on the cap; a str
    // length prefix grows with its text, so the measure then pad loop runs to a fixpoint.
    let mut texts = vec![String::new(); TEXT_PARTS];
    for _ in 0..16 {
        let len = packed_len(&encode_parts(&assemble(&texts)));
        if len == MAX_PARTS_BYTES {
            break;
        }
        if len < MAX_PARTS_BYTES {
            let short = MAX_PARTS_BYTES - len;
            for (index, text) in texts.iter_mut().enumerate() {
                let share = short / TEXT_PARTS + usize::from(index < short % TEXT_PARTS);
                text.push_str(&"t".repeat(share));
            }
        } else {
            let over = len - MAX_PARTS_BYTES;
            let keep = texts[0].len() - over;
            texts[0].truncate(keep);
        }
    }
    let parts = assemble(&texts);
    assert_eq!(packed_len(&encode_parts(&parts)), MAX_PARTS_BYTES);
    assert!(
        texts
            .iter()
            .all(|text| text.chars().count() <= PEER_CONTENT_MAX_CHARS)
    );
    assert_eq!(parts.len(), MAX_PARTS);

    let build = |parts: Vec<RawPart>| {
        OutboundPeer::with_parts(
            PeerKind::Reply,
            &content,
            Some(&title),
            Some(&in_reply_to),
            Some(fields.clone()),
            parts,
            &PartLimits::default(),
        )
        .and_then(|out| out.with_thread(Some(thread.clone())))
        .map(|out| out.with_disposition(Disposition::Refused, Some(u32::MAX)))
    };
    let out = build(parts.clone()).unwrap();
    assert_eq!(out.content, content);
    assert_eq!(out.title.as_deref(), Some(title.as_str()));
    assert_eq!(out.fields, Some(fields.clone()));
    assert_eq!(out.parts, parts);

    let mut over = texts.clone();
    over[0].push('t');
    assert!(matches!(
        build(assemble(&over)),
        Err(SendError::InvalidParts(_))
    ));

    let body = to_request_body(&out, ts);
    let request_total = packed_len(&Value::Array(vec![
        Value::F64(ts),
        Value::Binary(vec![0; 16]),
        Value::Map(vec![
            (Value::from("name_hash"), Value::Binary(vec![0; 10])),
            (Value::from("body"), body.clone()),
        ]),
    ]));
    assert!(
        request_total < crate::mesh::request::MAX_REQUEST_PAYLOAD_BYTES,
        "A request at every cap packs to {request_total} bytes, bound {}",
        crate::mesh::request::MAX_REQUEST_PAYLOAD_BYTES
    );

    let origin = OriginName([7u8; NAME_HASH_LEN]);
    let stored = peer_lxmf_message(&out, &origin);
    let lxmf_total = packed_len(&Value::Array(vec![
        Value::F64(ts),
        Value::Binary(stored.title.clone().unwrap()),
        Value::Binary(stored.content.clone()),
        stored.fields.clone().unwrap(),
    ])) + 16
        + 16
        + 64;
    assert!(
        lxmf_total < crate::mesh::propagation_fetch::MAX_FETCHED_MESSAGE_BYTES,
        "LXMF message at every cap is {lxmf_total} bytes with its header, bound {}",
        crate::mesh::propagation_fetch::MAX_FETCHED_MESSAGE_BYTES
    );

    let decoded = from_request_body(&round_trip(&body)).unwrap();
    assert_eq!(
        decoded,
        PeerBody {
            kind: PeerKind::Reply,
            id: out.id.clone(),
            in_reply_to: Some(in_reply_to.clone()),
            title: Some(title.clone()),
            content: content.clone(),
            content_lossy: false,
            fields: Some(fields.clone()),
            timestamp: Some(ts),
            thread: Some(thread.clone()),
            disposition: Some(Disposition::Refused),
            retry_after: Some(u32::MAX),
            parts: parts.clone(),
            dropped_parts: 0,
        }
    );
    let rebuilt = OutboundPeer {
        kind: decoded.kind,
        id: decoded.id,
        in_reply_to: decoded.in_reply_to,
        title: decoded.title,
        content: decoded.content,
        fields: decoded.fields,
        parts: decoded.parts,
        thread: decoded.thread,
        disposition: decoded.disposition,
        retry_after: decoded.retry_after,
    };
    assert_eq!(pack(&to_request_body(&rebuilt, ts)), pack(&body));

    let PeerLxmf::Peer(peer) = decode_peer_lxmf(&inbound(
        Some(round_trip(stored.fields.as_ref().unwrap())),
        stored.title.clone(),
        Some(stored.content.clone()),
        &hash_of("signer"),
    )) else {
        panic!("a peer message");
    };
    assert_eq!(
        *peer,
        LxmfPeer {
            name_hash: origin.0,
            kind: PeerKind::Reply,
            id: out.id.clone(),
            in_reply_to: Some(in_reply_to.clone()),
            title: Some(title.clone()),
            content: content.clone(),
            content_lossy: false,
            fields: Some(fields.clone()),
            thread: Some(thread.clone()),
            disposition: Some(Disposition::Refused),
            retry_after: Some(u32::MAX),
            parts: parts.clone(),
            dropped_parts: 0,
        }
    );
    let peer = *peer;
    let rebuilt = OutboundPeer {
        kind: peer.kind,
        id: peer.id,
        in_reply_to: peer.in_reply_to,
        title: peer.title,
        content: peer.content,
        fields: peer.fields,
        parts: peer.parts,
        thread: peer.thread,
        disposition: peer.disposition,
        retry_after: peer.retry_after,
    };
    let restored = peer_lxmf_message(&rebuilt, &origin);
    assert_eq!(restored.title, stored.title);
    assert_eq!(restored.content, stored.content);
    assert_eq!(
        pack(restored.fields.as_ref().unwrap()),
        pack(stored.fields.as_ref().unwrap())
    );
}

/// The sender judges its caps on the bytes it emits: walking what `to_request_body`
/// and the packed LXMF message carry finds exactly the extents `with_parts` measured,
/// so a receiver measuring what arrived agrees with the sender's refusal.
#[test]
fn the_sender_measures_the_extents_both_routes_emit() {
    let out = OutboundPeer::with_parts(
        PeerKind::Message,
        "hi",
        None,
        None,
        Some(serde_json::json!({ "k": "x".repeat(300), "n": 70_000 })),
        vec![
            text_part("aside"),
            RawPart::Data {
                data: serde_json::json!({ "n": 1, "s": "y".repeat(300) }),
            },
            inline_file("a.bin", vec![7; 200]),
            RawPart::File {
                name: "report.pdf".into(),
                size: 70_000,
                sha256: [0xEE; 32],
                bytes: None,
                reference: Some("shared/report.pdf".into()),
            },
        ],
        &PartLimits::default(),
    )
    .unwrap();
    let emitted = WireSizes {
        fields: emitted_fields_len(out.fields.as_ref().unwrap()),
        parts: PartsWire::of_emitted(&out.parts),
    };
    // A fixmap, `k`, a str16 header and 300 bytes, then `n` and a uint32.
    assert_eq!(emitted.fields, 1 + 2 + 3 + 300 + 2 + 5);
    assert_eq!(emitted.parts.header, 1);
    assert_eq!(emitted.parts.sizes[1].data, 1 + 2 + 1 + 2 + 3 + 300);
    assert_eq!(emitted.parts.sizes[2].inline, 200);
    assert_eq!(emitted.parts.sizes[0].data, 0);
    assert_eq!(emitted.parts.sizes[3].inline, 0);

    let sent = pack(&to_request_body(&out, 1.5));
    let decoded = rmpv::decode::read_value(&mut Cursor::new(&sent)).unwrap();
    let (_, link) = from_received_body(&ReceivedBody::received(&decoded, &sent)).unwrap();
    assert_eq!(link, emitted, "the link body as sent");

    let sender = LxmfIdentity::new_from_rand(OsRng);
    let recipient = PrivateIdentity::new_from_rand(OsRng);
    let stored = peer_lxmf_message(&out, &OriginName([7u8; NAME_HASH_LEN]));
    let wire = build_signed_message(
        &sender,
        &lxmf_delivery_hash(recipient.as_identity()),
        &stored,
        1.5,
    )
    .unwrap()
    .pack()
    .unwrap();
    let payload = &wire[2 * DESTINATION_LENGTH + SIGNATURE_LENGTH..];
    let raw_fields = array_items(payload, 4).unwrap()[3].to_vec();
    let message = InboundMessage {
        fields: Some(rmpv::decode::read_value(&mut Cursor::new(&raw_fields)).unwrap()),
        raw_fields: Some(raw_fields),
        ..inbound(None, None, Some(b"hi".to_vec()), &hash_of("s"))
    };
    let (PeerLxmf::Peer(_), lxmf) = decode_received_peer_lxmf(&message) else {
        panic!("a peer message");
    };
    assert_eq!(lxmf, emitted, "the LXMF payload as packed");
}

/// A link body whose bytes are the ones the peer sent counts a non-minimal encoding at
/// the size the peer spent on it, where a `from_value` re-encoding counts the minimal
/// size instead.
#[test]
fn a_received_body_counts_a_non_minimal_encoding_at_the_size_sent() {
    let mut sent = vec![0x85];
    for (name, value) in [
        ("v", Value::from(PEER_WIRE_VERSION)),
        ("kind", Value::from("message")),
        ("id", Value::from("m-1")),
        ("content", Value::from("hi")),
    ] {
        sent.extend(pack(&Value::from(name)));
        sent.extend(pack(&value));
    }
    sent.extend(pack(&Value::from("fields")));
    sent.extend([0x81, 0xd9, 0x01, b'n', 0xce, 0, 0, 0, 5]);
    let decoded = rmpv::decode::read_value(&mut Cursor::new(&sent)).unwrap();

    let (body, as_sent) = from_received_body(&ReceivedBody::received(&decoded, &sent)).unwrap();
    assert_eq!(body.fields, Some(serde_json::json!({ "n": 5 })));
    assert_eq!(as_sent.fields, 1 + 3 + 5);
    let (_, re_encoded) = from_received_body(&ReceivedBody::from_value(&decoded)).unwrap();
    assert_eq!(re_encoded.fields, 1 + 2 + 1);
}

/// The farewell rule judges `fields` on the bytes that arrived: stored fields saying
/// `presence: leaving` that sit one byte over the cap only because the sender wrote an
/// int as a uint32 are dropped, so the bulletin is an ordinary one, while the same
/// fields exactly at the cap as sent are still presence.
#[test]
fn a_stored_farewell_judges_its_fields_on_the_bytes_received() {
    let identity = hash_of("id-stored-farewell-received");
    let origin = OriginName([5u8; NAME_HASH_LEN]);
    let (trust, _destination, _tmp) =
        farewell_cap_trust("peer-routing-farewell-received", &identity, &origin);
    let stored = peer_lxmf_message(&farewell_message().unwrap(), &origin);
    let Some(Value::Map(lxmf)) = stored.fields else {
        unreachable!()
    };
    let fields_as_sent = |len: usize| {
        let with_pad = |pad: usize| {
            let mut fields = vec![0x83];
            fields.extend(pack(&Value::from("presence")));
            fields.extend(pack(&Value::from(PRESENCE_LEAVING)));
            fields.extend(pack(&Value::from("n")));
            fields.extend([0xce, 0, 0, 0, 5]);
            fields.extend(pack(&Value::from("pad")));
            fields.extend(pack(&Value::from("x".repeat(pad))));
            fields
        };
        let fields = with_pad(len - (with_pad(1_000).len() - 1_000));
        assert_eq!(fields.len(), len);
        fields
    };
    let fetched = |fields: Vec<u8>| {
        let mut data = Vec::new();
        let mut entries = 0u8;
        for (key, value) in &lxmf {
            if key.as_u64() != Some(u64::from(FIELD_CUSTOM_DATA)) {
                continue;
            }
            for (name, inner) in value.as_map().unwrap() {
                if name.as_str() == Some("fields") {
                    continue;
                }
                data.extend(pack(name));
                data.extend(pack(inner));
                entries += 1;
            }
        }
        data.extend(pack(&Value::from("fields")));
        data.extend(fields);
        let mut raw = vec![0x82];
        raw.extend(pack(&Value::from(FIELD_CUSTOM_TYPE)));
        raw.extend(pack(&Value::from(PEER_MESSAGE_TYPE)));
        raw.extend(pack(&Value::from(FIELD_CUSTOM_DATA)));
        raw.push(0x80 | (entries + 1));
        raw.extend(data);
        InboundMessage {
            fields: Some(rmpv::decode::read_value(&mut Cursor::new(&raw)).unwrap()),
            raw_fields: Some(raw),
            ..inbound(None, None, Some(stored.content.clone()), &identity)
        }
    };
    let inner = CountingSink::default();

    for (len, farewell) in [
        (PEER_FIELDS_MAX_BYTES, true),
        (PEER_FIELDS_MAX_BYTES + 1, false),
    ] {
        let surface = Arc::new(RecordingSurface::default());
        let routing = PeerRouting {
            trust: &trust,
            surface: Some(surface.clone() as Arc<dyn PeerSurface>),
            inner: &inner,
        };
        let delivery = routing.deliver(fetched(fields_as_sent(len)));
        if farewell {
            assert_eq!(delivery, Delivery::Presence, "{len} bytes as sent");
            assert_eq!(surface.farewells.lock().len(), 1);
        } else {
            assert_eq!(delivery, Delivery::Delivered, "{len} bytes as sent");
            assert!(surface.farewells.lock().is_empty());
            assert_eq!(surface.delivered.lock()[0].fields, None);
        }
    }
    assert!(inner.messages.lock().is_empty());
}

/// Aggregate cap on the receive side: the receiver drops parts from the TAIL until the
/// msgpack-encoded `parts` list fits `MAX_PARTS_BYTES`, counting each; the message and
/// its `content` land. Eight text parts each at the per-part cap pass every per-part
/// rule yet encode past the aggregate cap, so only the aggregate rule can bite.
#[test]
fn a_parts_list_over_the_encoded_cap_sheds_trailing_parts_and_the_sender_refuses_it() {
    let parts: Vec<RawPart> = (0..MAX_PARTS)
        .map(|n| {
            text_part(&format!(
                "{n}{}",
                "\u{10000}".repeat(PEER_CONTENT_MAX_CHARS - 1)
            ))
        })
        .collect();
    let emitted = PartsWire::of_emitted(&parts);
    assert!(
        parts
            .iter()
            .zip(&emitted.sizes)
            .all(|(part, sizes)| part_violation(part, sizes, &PartLimits::default(), 0).is_none()),
        "every part passes its own rule"
    );
    let encoded = packed_len(&encode_parts(&parts));
    assert!(encoded > MAX_PARTS_BYTES, "{encoded} must exceed the cap");

    let message = PeerMessage::new(with_parts(parts.clone()));

    assert_eq!(message.content, "hello", "the message still lands");
    assert!(!message.parts.is_empty(), "something is kept");
    assert!(message.parts.len() < MAX_PARTS, "something is dropped");
    assert_eq!(
        message.dropped_parts as usize,
        MAX_PARTS - message.parts.len(),
        "each dropped part is counted"
    );
    let kept: Vec<RawPart> = parts[..message.parts.len()].to_vec();
    let expected: Vec<Part> = kept
        .iter()
        .map(|part| match part {
            RawPart::Text { text } => Part::Text { text: text.clone() },
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        message.parts, expected,
        "the kept parts are the leading ones, in order"
    );
    assert!(packed_len(&encode_parts(&kept)) <= MAX_PARTS_BYTES);
    assert!(
        packed_len(&encode_parts(&parts[..message.parts.len() + 1])) > MAX_PARTS_BYTES,
        "one more part would not have fit"
    );

    let err = OutboundPeer::with_parts(
        PeerKind::Message,
        "hello",
        None,
        None,
        None,
        parts,
        &PartLimits::default(),
    )
    .unwrap_err();
    assert!(matches!(err, SendError::InvalidParts(_)), "{err:?}");
    let text = err.to_string();
    assert!(text.contains(&MAX_PARTS_BYTES.to_string()), "{text}");
    assert!(text.contains(&MAX_PARTS.to_string()), "{text}");
}

/// A `data` part is capped as `fields` is: 4 096 B serialised AND depth 8. The byte
/// half is checked above; this is the depth half, on both sides.
#[test]
fn a_data_part_nesting_past_the_depth_cap_is_dropped_and_the_sender_refuses_it() {
    let too_deep = (0..PEER_FIELDS_MAX_DEPTH + 1).fold(
        serde_json::json!(1),
        |inner, _| serde_json::json!({ "d": inner }),
    );
    let at_depth = (0..PEER_FIELDS_MAX_DEPTH - 1).fold(
        serde_json::json!(1),
        |inner, _| serde_json::json!({ "d": inner }),
    );
    assert!(
        clean_fields(at_depth.clone()).is_ok(),
        "the control nests to the cap and is admitted"
    );

    let message = PeerMessage::new(with_parts(vec![
        RawPart::Data {
            data: too_deep.clone(),
        },
        RawPart::Data {
            data: at_depth.clone(),
        },
    ]));
    assert_eq!(message.content, "hello");
    assert_eq!(message.parts, vec![Part::Data { data: at_depth }]);
    assert_eq!(message.dropped_parts, 1);

    let err = OutboundPeer::with_parts(
        PeerKind::Message,
        "hello",
        None,
        None,
        None,
        vec![RawPart::Data { data: too_deep }],
        &PartLimits::default(),
    )
    .unwrap_err();
    assert_eq!(
        err,
        SendError::InvalidParts("data part is too large or nests too deeply")
    );
}

/// Hostile part names: traversal, a drive letter, NUL, non-NFC, a reserved name, an
/// absolute path, a backslash, and a dot or empty segment. On receipt the part is
/// dropped and counted BEFORE the inbox root exists and nothing lands in cwd; on send
/// the same name is refused outright, so the receiver never sees it.
#[test]
fn every_hostile_file_name_drops_the_part_before_the_inbox_or_cwd_is_touched() {
    let names: &[&str] = &[
        "../../.bashrc",
        "C:\\x",
        "a\0b",
        "e\u{301}.txt",
        "CON.md",
        "/etc/passwd",
        "docs\\notes.md",
        "docs/./notes.md",
        "docs//notes.md",
    ];
    for name in names {
        let tmp = TempDir::new("message-negative-name");
        let safe_cwd_probe =
            !name.contains('\0') && !name.starts_with("..") && !name.starts_with('/');
        let existed_before = safe_cwd_probe && std::path::Path::new(name).exists();

        let message = PeerMessage::new_with(
            with_parts(vec![inline_file(name, b"payload".to_vec())]),
            &PartLimits::default(),
            Some(&staging(&tmp)),
        );

        assert_eq!(message.content, "hello", "{name:?}: the message lands");
        assert!(message.parts.is_empty(), "{name:?}: {:?}", message.parts);
        assert_eq!(message.dropped_parts, 1, "{name:?}");
        assert!(
            !tmp.path.join("inbox").exists(),
            "{name:?}: the inbox root was created"
        );
        if safe_cwd_probe {
            assert_eq!(
                std::path::Path::new(name).exists(),
                existed_before,
                "{name:?}: cwd was touched"
            );
        }

        let err = OutboundPeer::with_parts(
            PeerKind::Message,
            "hello",
            None,
            None,
            None,
            vec![inline_file(name, b"payload".to_vec())],
            &PartLimits::default(),
        )
        .unwrap_err();
        assert_eq!(
            err,
            SendError::InvalidParts("file part name is not a wire path"),
            "{name:?}"
        );
    }
}

/// `ref.path` is a wire path too, since it is what the receiver will later put on a
/// `/fetch`. Both sides apply the one grammar.
#[test]
fn a_reference_part_whose_ref_path_breaks_the_grammar_is_dropped_and_refused() {
    let reference = |path: &str| RawPart::File {
        name: "report.pdf".into(),
        size: 10,
        sha256: [9; 32],
        bytes: None,
        reference: Some(path.into()),
    };
    for bad in ["../secret", "/etc/passwd", "C:\\share\\x", "a\0b"] {
        let message = PeerMessage::new(with_parts(vec![reference(bad), reference("ok/a.pdf")]));
        assert_eq!(message.dropped_parts, 1, "{bad:?}");
        assert!(
            matches!(
                message.parts.as_slice(),
                [Part::File { reference: Some(path), staged: None, .. }] if path == "ok/a.pdf"
            ),
            "{bad:?}: {:?}",
            message.parts
        );
        let err = OutboundPeer::with_parts(
            PeerKind::Message,
            "hello",
            None,
            None,
            None,
            vec![reference(bad)],
            &PartLimits::default(),
        )
        .unwrap_err();
        assert_eq!(
            err,
            SendError::InvalidParts("file part ref is not a wire path"),
            "{bad:?}"
        );
    }
}

/// Per-part rules, sender half: `OutboundPeer` refuses on EVERY rule the receiver would
/// drop a part for, not only the encoded total. One case per rule; each `Err` names the
/// rule and nothing of the part.
#[test]
fn the_sender_refuses_each_part_rule_the_receiver_would_drop() {
    let limits = PartLimits {
        inline_max_bytes: 16,
    };
    let send = |parts: Vec<RawPart>, limits: &PartLimits| {
        OutboundPeer::with_parts(PeerKind::Message, "hello", None, None, None, parts, limits)
    };

    let nine = (0..MAX_PARTS + 1)
        .map(|n| text_part(&n.to_string()))
        .collect();
    assert_eq!(
        send(nine, &limits).unwrap_err(),
        SendError::InvalidParts("too many parts")
    );

    assert_eq!(
        send(
            vec![text_part(&"x".repeat(PEER_CONTENT_MAX_CHARS + 1))],
            &limits
        )
        .unwrap_err(),
        SendError::InvalidParts("text part is too long")
    );

    assert_eq!(
        send(vec![inline_file("big.bin", vec![1; 17])], &limits).unwrap_err(),
        SendError::InvalidParts("file part is over the inline cap")
    );

    let wide = PartLimits {
        inline_max_bytes: MAX_INLINE_FILE_TOTAL,
    };
    let half = usize::try_from(MAX_INLINE_FILE_TOTAL / 2 + 1).unwrap();
    assert_eq!(
        send(
            vec![
                inline_file("a.bin", vec![1; half]),
                inline_file("b.bin", vec![2; half])
            ],
            &wide
        )
        .unwrap_err(),
        SendError::InvalidParts("file parts are over the per-message inline total")
    );

    let RawPart::File {
        name, size, bytes, ..
    } = inline_file("a.bin", b"hello".to_vec())
    else {
        unreachable!()
    };
    let err = send(
        vec![RawPart::File {
            name,
            size,
            sha256: [0; 32],
            bytes,
            reference: None,
        }],
        &limits,
    )
    .unwrap_err();
    assert_eq!(err, SendError::InvalidParts(SHA256_MISMATCH));
    assert!(!err.to_string().contains("a.bin"), "{err}");

    let wide_data = serde_json::json!({ "k": "x".repeat(PEER_FIELDS_MAX_BYTES) });
    assert_eq!(
        send(vec![RawPart::Data { data: wide_data }], &limits).unwrap_err(),
        SendError::InvalidParts(DATA_PART_RULE)
    );
    let too_deep = (0..PEER_FIELDS_MAX_DEPTH + 1).fold(
        serde_json::json!(1),
        |inner, _| serde_json::json!({ "n": inner }),
    );
    assert_eq!(
        send(vec![RawPart::Data { data: too_deep }], &limits).unwrap_err(),
        SendError::InvalidParts(DATA_PART_RULE)
    );

    for blank in ["", "   ", "\u{1b}[2J", "\u{200B}"] {
        assert_eq!(
            send(vec![text_part(blank)], &limits).unwrap_err(),
            SendError::InvalidParts("text part is blank"),
            "{blank:?}"
        );
    }

    let over_encoded = (0..MAX_PARTS)
        .map(|n| {
            text_part(&format!(
                "{n}{}",
                "\u{10000}".repeat(PEER_CONTENT_MAX_CHARS - 1)
            ))
        })
        .collect();
    assert_eq!(
        send(over_encoded, &limits).unwrap_err(),
        SendError::InvalidParts("parts are too large once encoded")
    );

    // The positive control: the same shapes inside every cap are accepted, stored as
    // the receiver would keep them.
    let ok = send(
        vec![
            text_part("  fits\u{1b}[2J "),
            inline_file("a.bin", vec![1; 16]),
            RawPart::Data {
                data: serde_json::json!({ "n": 1, " k\u{200B}": "\u{1b}[31mred " }),
            },
        ],
        &limits,
    )
    .unwrap();
    assert_eq!(ok.parts[0], text_part("fits"));
    assert_eq!(
        ok.parts[2],
        RawPart::Data {
            data: serde_json::json!({ "n": 1, "k": "red" })
        }
    );
    assert_eq!(ok.parts.len(), 3);
}

/// Round trip at working sizes: text, `data` (a map and a bare JSON null), an
/// inline file and a reference file go through both routes as the same `RawPart`s and
/// re-encode byte-for-byte.
#[test]
fn every_part_shape_round_trips_on_both_routes_byte_for_byte() {
    let parts = vec![
        text_part("first"),
        RawPart::Data {
            data: serde_json::json!({ "n": [1, 2.5, "s", null], "neg": -3 }),
        },
        RawPart::Data {
            data: serde_json::Value::Null,
        },
        inline_file("docs/notes.md", b"# notes\n".to_vec()),
        RawPart::File {
            name: "report.pdf".into(),
            size: 1 << 20,
            sha256: [0xEE; 32],
            bytes: None,
            reference: Some("shared/2024/report.pdf".into()),
        },
    ];
    let out = OutboundPeer::with_parts(
        PeerKind::Message,
        "hello",
        None,
        None,
        None,
        parts.clone(),
        &PartLimits::default(),
    )
    .unwrap();
    let ts = 1_700_000_000.5;

    let body = to_request_body(&out, ts);
    let decoded = from_request_body(&round_trip(&body)).unwrap();
    assert_eq!(decoded.parts, parts);
    assert_eq!(decoded.dropped_parts, 0);
    let rebuilt = OutboundPeer {
        parts: decoded.parts,
        ..out.clone()
    };
    assert_eq!(pack(&to_request_body(&rebuilt, ts)), pack(&body));

    let origin = OriginName([7u8; NAME_HASH_LEN]);
    let stored = peer_lxmf_message(&out, &origin);
    let PeerLxmf::Peer(peer) = decode_peer_lxmf(&inbound(
        Some(round_trip(stored.fields.as_ref().unwrap())),
        stored.title.clone(),
        Some(stored.content.clone()),
        &hash_of("signer"),
    )) else {
        panic!("a peer message");
    };
    assert_eq!(peer.parts, parts);
    assert_eq!(peer.dropped_parts, 0);
    let rebuilt = OutboundPeer {
        parts: peer.parts,
        ..out
    };
    assert_eq!(
        pack(
            peer_lxmf_message(&rebuilt, &origin)
                .fields
                .as_ref()
                .unwrap()
        ),
        pack(stored.fields.as_ref().unwrap())
    );
}

/// The sender normalises `text` and `data` parts BEFORE applying the caps, so a
/// message whose parts are over the char, fields and encoded-size caps only by
/// invisibles the receiver strips anyway is accepted, and what the sender puts on the
/// wire is a fixed point for the receiver on both routes: nothing dropped, every part
/// kept as sent.
#[test]
fn parts_over_a_cap_only_by_invisibles_are_accepted_and_kept_by_the_receiver() {
    let clean_text = "x".repeat(PEER_CONTENT_MAX_CHARS);
    let padded_text = format!("{clean_text}{}", "\u{1b}[2J".repeat(4_000));
    let clean_value = "x".repeat(PEER_FIELDS_MAX_BYTES - 64);
    let padded_value = format!("{clean_value}{}", "\u{200B}".repeat(PEER_FIELDS_MAX_BYTES));

    let mut parts: Vec<RawPart> = (0..MAX_PARTS - 1)
        .map(|_| text_part(&padded_text))
        .collect();
    parts.push(RawPart::Data {
        data: serde_json::json!({ "k": padded_value }),
    });
    assert!(
        padded_text.chars().count() > PEER_CONTENT_MAX_CHARS
            && padded_text.len() * (MAX_PARTS - 1) > MAX_PARTS_BYTES
            && padded_value.len() > PEER_FIELDS_MAX_BYTES,
        "raw, every cap is exceeded"
    );

    let out = OutboundPeer::with_parts(
        PeerKind::Message,
        "hello",
        None,
        None,
        None,
        parts,
        &PartLimits::default(),
    )
    .expect("over the caps only by invisibles");
    assert_eq!(out.parts.len(), MAX_PARTS);
    assert_eq!(out.parts[0], text_part(&clean_text));
    assert_eq!(
        out.parts[MAX_PARTS - 1],
        RawPart::Data {
            data: serde_json::json!({ "k": clean_value })
        }
    );

    let body = to_request_body(&out, 1.0);
    let decoded = from_request_body(&round_trip(&body)).unwrap();
    assert_eq!(decoded.dropped_parts, 0);
    assert_eq!(decoded.parts, out.parts);
    let message = PeerMessage::new(RawPeerMessage {
        parts: decoded.parts,
        ..raw(&decoded.content)
    });
    assert_eq!(message.dropped_parts, 0, "{:?}", message.parts.len());
    assert_eq!(message.parts.len(), MAX_PARTS);
    assert_eq!(
        message.parts[0],
        Part::Text {
            text: clean_text.clone()
        }
    );
    assert_eq!(
        message.parts[MAX_PARTS - 1],
        Part::Data {
            data: serde_json::json!({ "k": clean_value })
        }
    );

    let origin = OriginName([7u8; NAME_HASH_LEN]);
    let stored = peer_lxmf_message(&out, &origin);
    let PeerLxmf::Peer(peer) = decode_peer_lxmf(&inbound(
        Some(round_trip(stored.fields.as_ref().unwrap())),
        stored.title.clone(),
        Some(stored.content.clone()),
        &hash_of("signer"),
    )) else {
        panic!("a peer message");
    };
    assert_eq!(peer.dropped_parts, 0);
    assert_eq!(peer.parts, out.parts);
    let landed = PeerMessage::new(RawPeerMessage {
        parts: peer.parts,
        ..raw(&peer.content)
    });
    assert_eq!(landed.dropped_parts, 0);
    assert_eq!(landed.parts, message.parts);
}

/// The staging path is keyed by the sending peer, so two peers sending a file under
/// the same name each get their own copy under their own `<peer-dest32>` directory,
/// neither suffixed and neither overwriting the other.
#[test]
fn two_peers_sending_the_same_file_name_land_in_separate_directories() {
    let tmp = TempDir::new("message-two-peers");
    let inbox = staging(&tmp);
    let mut from_a = with_parts(vec![inline_file("docs/a.md", b"from a".to_vec())]);
    from_a.source_destination = hash_of("alpha-peer");
    let mut from_b = with_parts(vec![inline_file("docs/a.md", b"from b".to_vec())]);
    from_b.source_destination = hash_of("bravo-peer");

    let a = PeerMessage::new_with(from_a, &PartLimits::default(), Some(&inbox));
    let b = PeerMessage::new_with(from_b, &PartLimits::default(), Some(&inbox));

    assert_eq!((a.dropped_parts, b.dropped_parts), (0, 0));
    let staged_of = |message: &PeerMessage| match message.parts.as_slice() {
        [
            Part::File {
                staged: Some(path), ..
            },
        ] => path.clone(),
        other => panic!("{other:?}"),
    };
    let (path_a, path_b) = (staged_of(&a), staged_of(&b));
    let root = dunce::canonicalize(tmp.path.join("inbox")).unwrap();
    assert_eq!(
        path_a,
        root.join(hash_of("alpha-peer")).join("docs").join("a.md")
    );
    assert_eq!(
        path_b,
        root.join(hash_of("bravo-peer")).join("docs").join("a.md")
    );
    assert_eq!(std::fs::read(&path_a).unwrap(), b"from a");
    assert_eq!(std::fs::read(&path_b).unwrap(), b"from b");
}

/// Staging collision rule (hard-link publish, never overwrite): a second message
/// from the same peer under a taken name lands beside the first as
/// `<stem>-<sha8><ext>`; when that sibling name is also taken by other bytes the part
/// is dropped and counted, the message still lands with its content and neither file
/// on disk changes.
#[test]
fn a_colliding_file_part_is_dropped_and_counted_while_the_message_and_earlier_files_stay() {
    let tmp = TempDir::new("message-collision");
    let inbox = staging(&tmp);
    let limits = PartLimits::default();
    let b_sha: [u8; 32] = Sha256::digest(b"bytes b").into();
    let suffixed = format!("a-{}.md", hex_lower(&b_sha[..4]));

    let first = PeerMessage::new_with(
        with_parts(vec![inline_file("a.md", b"bytes a".to_vec())]),
        &limits,
        Some(&inbox),
    );
    let second = PeerMessage::new_with(
        with_parts(vec![inline_file("a.md", b"bytes b".to_vec())]),
        &limits,
        Some(&inbox),
    );
    let squatter = PeerMessage::new_with(
        with_parts(vec![inline_file(&suffixed, b"bytes c".to_vec())]),
        &limits,
        Some(&inbox),
    );
    let third = PeerMessage::new_with(
        RawPeerMessage {
            message_id: "id-3".to_string(),
            ..with_parts(vec![inline_file("a.md", b"bytes b".to_vec())])
        },
        &limits,
        Some(&inbox),
    );

    let staged_of = |message: &PeerMessage| match message.parts.as_slice() {
        [
            Part::File {
                staged: Some(path), ..
            },
        ] => path.clone(),
        other => panic!("{other:?}"),
    };
    let path_a = staged_of(&first);
    let path_b = staged_of(&second);
    assert_eq!(
        path_b,
        path_a.with_file_name(&suffixed),
        "{}",
        path_b.display()
    );
    assert_eq!(std::fs::read(&path_b).unwrap(), b"bytes b");
    // The squatter's name is the suffixed slot a later "bytes c" would otherwise take
    // beside `a.md`; its own staging reuses the existing identical path only when the
    // bytes match, which they do not here, so it lands under its own hash suffix.
    let path_c = staged_of(&squatter);
    assert_ne!(path_c, path_b);
    assert_eq!(std::fs::read(&path_c).unwrap(), b"bytes c");
    // Identical bytes under a taken name reuse the earlier path with no new file.
    assert_eq!(staged_of(&third), path_b);
    assert_eq!(third.dropped_parts, 0);

    // Now a genuine collision: both `a.md` and its `-<sha8>` sibling hold other bytes.
    let d_sha: [u8; 32] = Sha256::digest(b"bytes d").into();
    let d_suffixed = format!("a-{}.md", hex_lower(&d_sha[..4]));
    let blocker = PeerMessage::new_with(
        with_parts(vec![inline_file(&d_suffixed, b"blocker".to_vec())]),
        &limits,
        Some(&inbox),
    );
    assert_eq!(blocker.dropped_parts, 0);
    let collided = PeerMessage::new_with(
        RawPeerMessage {
            message_id: "id-5".to_string(),
            ..with_parts(vec![inline_file("a.md", b"bytes d".to_vec())])
        },
        &limits,
        Some(&inbox),
    );
    assert_eq!(collided.content, "hello");
    assert_eq!(collided.message_id, "id-5");
    assert!(collided.parts.is_empty(), "{:?}", collided.parts);
    assert_eq!(collided.dropped_parts, 1);
    assert_eq!(std::fs::read(&path_a).unwrap(), b"bytes a");
    assert_eq!(
        std::fs::read(path_a.with_file_name(&d_suffixed)).unwrap(),
        b"blocker"
    );
    let mut names: Vec<_> = std::fs::read_dir(path_a.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert!(
        names.iter().all(|name| !name.starts_with(".tmp-")),
        "{names:?}"
    );
    assert_eq!(names.len(), 4, "{names:?}");
}

/// A bulletin to a trusted, reachable peer (Cee) that only knows this instance's
/// identity: Cee's copy is the peer's own refusal, which the report keeps as such
/// rather than as a transport failure or a wire-code refusal, and the tally counts it
/// refused.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broadcast_reports_a_peer_that_has_not_trusted_this_instance_by_its_own_refusal() {
    use crate::mesh::MeshSlot;
    use crate::mesh::test_support::{PeerStub, started_runtime_on};
    use crate::mesh::trust::TrustOptions;
    use rns_transport::iface::tcp_server::TcpServer;

    let cee = PeerStub::listen(
        "message-broadcast-refusal-cee",
        TcpServer::DEFAULT_CLIENT_MTU,
    )
    .await;
    let started = started_runtime_on("message-broadcast-refusal", cee.port()).await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    let own = runtime.current_destination_hash();
    cee.know_identity(runtime.fingerprint());
    let peers = runtime.peers();
    cee.announce(Some("Cee")).await;
    let destination = cee.destination_hex();
    cee.wait_to_be_filed(&peers, &destination).await;
    runtime
        .trust()
        .trust_destination(
            slot.as_ref(),
            &destination,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    cee.wait_until_reachable(&runtime).await;
    let bulletin = OutboundPeer::new(PeerKind::Bulletin, "to everyone", None, None, None).unwrap();

    let outcome = runtime.broadcast(&bulletin).await.unwrap();

    let expected = vec![RecipientReport {
        destination: cee.destination_hex(),
        display_name: Some("Cee".to_string()),
        outcome: RecipientOutcome::NotTrustedByPeer(PeerDecline::refused(
            &cee.destination_hex(),
            Some(&format!(
                "{} / {}",
                short(&cee.identity_hex()),
                short(&cee.destination_hex())
            )),
            own,
        )),
    }];
    assert_eq!(outcome.recipients, expected);
    let tally = outcome.tally();
    assert_eq!(
        (tally.delivered, tally.refused, tally.unreachable),
        (0, 1, 0)
    );
    assert!(cee.seen().is_empty(), "{:?}", cee.seen());
    assert!(slot.stop().await.unwrap());
    cee.stop().await;
}

/// Files a peer row at `destination` under `identity`, with no key and no path.
#[cfg(unix)]
fn file_peer(runtime: &MeshRuntime, destination: &str, identity: &str) {
    use crate::mesh::peers::PeerSighting;

    runtime.peers().observe(
        PeerSighting {
            destination_hash: destination.to_string(),
            identity_hash: identity.to_string(),
            name_hash: hex_lower(&[7u8; NAME_HASH_LEN]),
            public_key: None,
            display_name: None,
            protocol_version: 1,
        },
        SystemTime::now(),
    );
}

/// Says `destination` left, at a time later than anything the row has heard.
#[cfg(unix)]
fn mark_peer_left(runtime: &MeshRuntime, destination: &str) {
    use crate::mesh::peers::{FarewellTime, LeftMark};

    assert_eq!(
        runtime.peers().mark_left(
            destination,
            FarewellTime::Arrived(SystemTime::now() + Duration::from_secs(60))
        ),
        LeftMark::Marked
    );
}

/// Four pathless peers in destination order, under identities trusted or not before
/// any row is filed: one trusted that said it left, one trusted, one untrusted, and
/// one whose identity is trusted for every destination but whose destination is not
/// a hash. Returns the left and the trusted peer's destinations once the card
/// cadence has handled the grant, since it judges the grantee's rows off-thread and
/// would otherwise land in a caller's `authorize_count` window.
#[cfg(unix)]
async fn file_audience_fixture(
    runtime: &MeshRuntime,
    slot: &crate::mesh::MeshSlot,
) -> (String, String) {
    use crate::mesh::test_support::wait_until;
    use crate::mesh::trust::TrustOptions;

    let trusted_identity = hex_lower(&[0x51; 16]);
    runtime
        .trust()
        .trust_identity(
            slot,
            &trusted_identity,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    let left = hex_lower(&[0xa1; 16]);
    let trusted = hex_lower(&[0xb2; 16]);
    file_peer(runtime, &left, &trusted_identity);
    file_peer(runtime, &trusted, &trusted_identity);
    file_peer(runtime, &hex_lower(&[0xc3; 16]), &hex_lower(&[0x52; 16]));
    file_peer(runtime, "not-a-destination-hash", &trusted_identity);
    mark_peer_left(runtime, &left);
    wait_until("the card cadence to handle the grant", || {
        !runtime.card_cadence().fetch_running(&trusted)
    })
    .await;
    (left, trusted)
}

/// The trusted peers are judged one listed peer at a time, in listing order, and
/// come back with their parsed hashes; an untrusted peer and one whose destination
/// does not parse are left out. With `exclude_left` a peer that said it left is
/// skipped before the trust list is asked about it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trusted_peers_judges_each_peer_in_order_and_skips_a_left_one_unjudged() {
    use crate::mesh::MeshSlot;
    use crate::mesh::test_support::started_runtime;

    let started = started_runtime("message-trusted-peers").await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    let (left, trusted) = file_audience_fixture(&runtime, &slot).await;
    let trust = runtime.trust();

    let before = trust.authorize_count();
    let mut lazy = runtime.trusted_peers(false);
    let first = lazy.next().map(|(peer, _)| peer.destination_hash);
    assert_eq!(first.as_deref(), Some(left.as_str()));
    assert_eq!(
        trust.authorize_count() - before,
        1,
        "only the first peer is judged before it is yielded"
    );
    drop(lazy);

    let before = trust.authorize_count();
    let everyone: Vec<(String, String)> = runtime
        .trusted_peers(false)
        .map(|(peer, hash)| (peer.destination_hash, hash.to_hex_string()))
        .collect();
    assert_eq!(
        everyone,
        [
            (left.clone(), left.clone()),
            (trusted.clone(), trusted.clone())
        ]
    );
    assert_eq!(trust.authorize_count() - before, 4);

    let before = trust.authorize_count();
    let staying: Vec<String> = runtime
        .trusted_peers(true)
        .map(|(peer, _)| peer.destination_hash)
        .collect();
    assert_eq!(staying, [trusted]);
    assert_eq!(
        trust.authorize_count() - before,
        3,
        "the peer that left is never judged"
    );

    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// A farewell asks the trust list about every listed peer that has not said it
/// left, once each, and about the one that left not at all; only the trusted peer
/// with a parseable destination is in its audience.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_farewell_judges_only_the_peers_that_have_not_left() {
    use crate::mesh::MeshSlot;
    use crate::mesh::test_support::started_runtime;

    let started = started_runtime("message-farewell-judged").await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    file_audience_fixture(&runtime, &slot).await;
    let trust = runtime.trust();
    let before = trust.authorize_count();

    let outcome = runtime.send_farewell().await;

    assert_eq!(outcome.audience, 1, "{outcome:?}");
    assert_eq!(
        trust.authorize_count() - before,
        3,
        "TrustStore::authorize calls during the farewell"
    );
    assert!(slot.stop().await.unwrap());
    started.relay_handle.abort();
}

/// A bulletin goes to every trusted peer this node holds a path to, one that said
/// it left included, in listing order, and the broadcast reports them in that order;
/// an untrusted reachable peer, a trusted peer with no path and a trusted identity's
/// row whose destination does not parse are not in its audience.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bulletin_audience_is_the_reachable_trusted_peers_in_listing_order() {
    use crate::mesh::MeshSlot;
    use crate::mesh::test_support::{PeerStub, TransportRelay, started_runtime_on};
    use crate::mesh::trust::TrustOptions;
    use rns_transport::iface::tcp_server::TcpServer;

    let relay = TransportRelay::start().await;
    let mut stubs = Vec::new();
    for tag in ["bea", "cee", "dee"] {
        let stub = PeerStub::listen(
            &format!("message-bulletin-audience-{tag}"),
            TcpServer::DEFAULT_CLIENT_MTU,
        )
        .await;
        relay.dial(stub.port()).await;
        stubs.push(stub);
    }
    let started = started_runtime_on("message-bulletin-audience", relay.port).await;
    let runtime = started.runtime.clone();
    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime.clone()).unwrap();
    let trust = runtime.trust();
    let trusted_identity = hex_lower(&[0x53; 16]);
    trust
        .trust_identity(
            slot.as_ref(),
            &trusted_identity,
            TrustOptions::default(),
            SystemTime::now(),
        )
        .unwrap();
    let peers = runtime.peers();
    for (index, stub) in stubs.iter().enumerate() {
        stub.announce(None).await;
        let destination = stub.destination_hex();
        stub.wait_to_be_filed(&peers, &destination).await;
        if index < 2 {
            trust
                .trust_destination(
                    slot.as_ref(),
                    &destination,
                    TrustOptions::default(),
                    SystemTime::now(),
                )
                .unwrap();
        }
        stub.wait_until_reachable(&runtime).await;
    }
    file_peer(&runtime, &hex_lower(&[0xc4; 16]), &trusted_identity);
    file_peer(&runtime, "not-a-destination-hash", &trusted_identity);
    let (bea, cee) = (stubs[0].destination_hex(), stubs[1].destination_hex());
    mark_peer_left(&runtime, &bea);
    let mut expected = vec![bea, cee];
    expected.sort();

    let audience: Vec<String> = runtime
        .bulletin_audience()
        .await
        .expect("the node is running")
        .into_iter()
        .map(|peer| peer.destination_hash)
        .collect();
    let bulletin = OutboundPeer::new(PeerKind::Bulletin, "to everyone", None, None, None).unwrap();
    let reported: Vec<String> = runtime
        .broadcast(&bulletin)
        .await
        .unwrap()
        .recipients
        .into_iter()
        .map(|report| report.destination)
        .collect();

    assert_eq!(audience, expected);
    assert_eq!(reported, expected);
    assert!(slot.stop().await.unwrap());
    for stub in stubs {
        stub.stop().await;
    }
    relay.stop().await;
}

/// A farewell leg to a peer that came to be marked left after the audience was read
/// is tried over the link as it was listed, and reads no path table first: the
/// farewell is a bulletin, and whether a left peer is routed is read only for a send
/// that is not.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_farewell_leg_to_a_left_peer_is_tried_over_the_link_without_a_path_read() {
    use crate::mesh::MeshSlot;
    use crate::mesh::node::NodeOptions;
    use crate::mesh::test_support::{FakeRnsd, PeerStub, TestNode, TransportRelay, wait_for_peer};
    use rns_transport::iface::tcp_server::TcpServer;

    let relay = TransportRelay::start().await;
    let stub = PeerStub::listen("message-farewell-left-peer", TcpServer::DEFAULT_CLIENT_MTU).await;
    relay.dial(stub.port()).await;
    let to = stub.destination_hex();
    let trusted = TrustList::default().destination(&to, &stub.identity_hex());
    let rnsd = FakeRnsd::holding(vec![AddressHash::new_from_hex_string(&to).unwrap()]).await;
    let rnsd_dir = TempDir::new("message-farewell-left-rnsd");
    let node = TestNode::new("message-farewell-left")
        .rnsd_port(relay.port)
        .options(NodeOptions {
            rnsd: rnsd.locator(&rnsd_dir),
            ..NodeOptions::default()
        })
        .prepare(move |paths| trusted.write(&paths.config_dir))
        .start()
        .await;
    let runtime = node.runtime.clone();
    stub.trust(&runtime.current_destination_hash(), runtime.fingerprint());
    stub.announce(None).await;
    wait_for_peer(&runtime, &to).await;
    mark_peer_left(&runtime, &to);
    let farewell = farewell_message().unwrap();
    let options = PeerSendOptions {
        store_and_forward: true,
        ..PeerSendOptions::default()
    };
    let reads = rnsd.path_table_reads();

    let sent = runtime
        .send_peer_inner(&to, &farewell, options, None, true)
        .await;

    assert_eq!(sent.map(|sent| sent.via), Ok(PeerVia::Direct));
    assert_eq!(stub.seen().len(), 1);
    assert_eq!(rnsd.path_table_reads(), reads, "{:?}", rnsd.asked());

    let slot = Arc::new(MeshSlot::default());
    slot.install(runtime).unwrap();
    assert!(slot.stop().await.unwrap());
    stub.stop().await;
    relay.stop().await;
}

/// A node behind a stand-in rnsd whose row to a trusted stub was learned at
/// `rnsd_learned` (at each read when `None`), with the stub, which announced and was
/// then marked as having said it left; the stub is up and answers.
#[cfg(unix)]
struct LeftPeerBehindRnsd {
    relay: crate::mesh::test_support::TransportRelay,
    stub: crate::mesh::test_support::PeerStub,
    node: crate::mesh::test_support::TestNodeHandle,
    _rnsd: crate::mesh::test_support::FakeRnsd,
    _rnsd_dir: TempDir,
    to: String,
}

#[cfg(unix)]
impl LeftPeerBehindRnsd {
    async fn start(tag: &str, rnsd_learned: Option<SystemTime>) -> Self {
        use crate::mesh::node::NodeOptions;
        use crate::mesh::peers::{FarewellTime, LeftMark};
        use crate::mesh::test_support::{
            FakeRnsd, PeerStub, TestNode, TransportRelay, wait_for_peer,
        };
        use rns_transport::iface::tcp_server::TcpServer;

        let relay = TransportRelay::start().await;
        let stub = PeerStub::listen(&format!("{tag}-stub"), TcpServer::DEFAULT_CLIENT_MTU).await;
        relay.dial(stub.port()).await;
        let to = stub.destination_hex();
        let trusted = TrustList::default().destination(&to, &stub.identity_hex());
        let held = vec![AddressHash::new_from_hex_string(&to).unwrap()];
        let rnsd = match rnsd_learned {
            Some(learned) => FakeRnsd::holding_learned_at(held, learned).await,
            None => FakeRnsd::holding(held).await,
        };
        let rnsd_dir = TempDir::new(&format!("{tag}-rnsd"));
        let node = TestNode::new(tag)
            .rnsd_port(relay.port)
            .options(NodeOptions {
                rnsd: rnsd.locator(&rnsd_dir),
                ..NodeOptions::default()
            })
            .prepare(move |paths| trusted.write(&paths.config_dir))
            .start()
            .await;
        let runtime = &node.runtime;
        stub.trust(&runtime.current_destination_hash(), runtime.fingerprint());
        stub.announce(None).await;
        wait_for_peer(runtime, &to).await;
        assert_eq!(
            runtime
                .peers()
                .mark_left(&to, FarewellTime::Arrived(SystemTime::now())),
            LeftMark::Marked
        );
        Self {
            relay,
            stub,
            node,
            _rnsd: rnsd,
            _rnsd_dir: rnsd_dir,
            to,
        }
    }

    async fn send(&self) -> Result<SendOutcome, SendError> {
        let message =
            OutboundPeer::new(PeerKind::Message, "still there?", None, None, None).unwrap();
        self.node.runtime.send_peer(&self.to, &message).await
    }

    async fn stop(self) {
        use crate::mesh::MeshSlot;

        let slot = Arc::new(MeshSlot::default());
        slot.install(self.node.runtime.clone()).unwrap();
        assert!(slot.stop().await.unwrap());
        self.stub.stop().await;
        self.relay.stop().await;
    }
}

/// A left peer to which rnsd and this node hold only the path they heard before its
/// farewell is not tried over a link, though it is up: the send fails at once for
/// want of a propagation node instead of waiting out a link.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_left_peer_whose_path_was_heard_only_before_its_farewell_is_not_tried() {
    let left = LeftPeerBehindRnsd::start(
        "message-left-old-rnsd-row",
        Some(SystemTime::now() - Duration::from_secs(60)),
    )
    .await;

    let asked = Instant::now();
    let err = left.send().await.unwrap_err();
    let waited = asked.elapsed();

    assert!(
        matches!(&err, SendError::LeftNoPropagationNode { destination, .. } if *destination == left.to),
        "{err:?}"
    );
    assert!(waited < PATH_REQUEST_TIMEOUT, "{waited:?}");
    assert!(left.stub.seen().is_empty(), "no link was tried");
    left.stop().await;
}

/// A left peer whose path rnsd heard after its farewell is reached over the link.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_left_peer_whose_path_rnsd_heard_since_its_farewell_is_reached_over_the_link() {
    let left = LeftPeerBehindRnsd::start("message-left-fresh-rnsd-row", None).await;

    let sent = left.send().await;

    assert_eq!(sent.map(|sent| sent.via), Ok(PeerVia::Direct));
    assert_eq!(left.stub.seen().len(), 1);
    left.stop().await;
}

/// rnsd may keep a row under the time it first learned it, so a path this node heard
/// again after the farewell counts though rnsd's row is older: the peer is reached
/// over the link.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_left_peer_this_node_heard_again_is_reached_though_rnsds_row_is_older() {
    use crate::mesh::test_support::expire_path;

    let left = LeftPeerBehindRnsd::start(
        "message-left-own-path-again",
        Some(SystemTime::now() - Duration::from_secs(60)),
    )
    .await;
    let runtime = &left.node.runtime;
    assert!(
        expire_path(runtime, &left.to).await,
        "a path to the stub was held"
    );
    let hash = AddressHash::new_from_hex_string(&left.to).unwrap();
    let transport = runtime.transport_handle().await.unwrap();
    assert!(
        transport
            .await_path(&hash, PATH_REQUEST_TIMEOUT, None)
            .await,
        "the stub answered the path request"
    );
    assert!(
        runtime
            .peers()
            .get(&left.to)
            .is_some_and(|row| row.left_at.is_some()),
        "a path response does not lift the mark"
    );

    let sent = left.send().await;

    assert_eq!(sent.map(|sent| sent.via), Ok(PeerVia::Direct));
    assert_eq!(left.stub.seen().len(), 1);
    left.stop().await;
}
