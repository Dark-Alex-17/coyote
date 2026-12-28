use super::*;
use crate::config::{CommandPrefix, LivePrefix, live_prefix_override};
use crate::mesh::test_support::Compatibility;
use crate::repl::mesh::test_support::fits_a_screen_job;
use crate::repl::mesh::tests::{
    PEERS_SNAPSHOT, deny_record, fixed_now, key_change_line_of, key_change_lines, knock, peer,
    render_peers, row_separator, snapshot_namer, table_footer, table_header, table_rows,
};
use serial_test::serial;
use std::time::Duration;

#[test]
#[serial]
fn status_progress_line_keeps_a_hint_shaped_peer_name_under_every_prefix() {
    let destination = "ab".repeat(16);
    let expected = "Asking ann / .info (abababab) for its status card; Ctrl-C cancels...";
    for prefix in [
        CommandPrefix::Dot,
        CommandPrefix::Slash,
        CommandPrefix::Both,
    ] {
        let live = LivePrefix::default();
        live.store(prefix);
        let _prefix = live_prefix_override::install(live);
        let _capture = capture::install();
        say_status_progress("ann / .info", &destination);
        assert_eq!(
            capture::lines(),
            [(capture::Stream::Out, expected.to_string())],
            "{prefix}"
        );
    }
}

#[test]
fn peers_marks_a_stale_row_and_explains_the_state() {
    let now = SystemTime::now();
    assert!(
        render_peers(&[], now)
            .plain()
            .starts_with("No users or sessions seen yet")
    );
    let old = PeerRecord {
        destination_hash: "ef".repeat(16),
        identity_hash: "01".repeat(16),
        compatibility: Compatibility::Incompatible { found: 9 },
        ..peer(Some("Old"), PEER_STALE_AFTER.as_secs(), now)
    };
    let rows = vec![
        PeerRow::Heard(
            peer(Some("Ann"), 5, now),
            "trusted",
            None,
            HeardFacts::default(),
        ),
        PeerRow::Heard(old, "blocked (session)", None, HeardFacts::default()),
        PeerRow::Heard(
            peer(None, 30, now),
            "untrusted",
            None,
            HeardFacts::default(),
        ),
    ];
    let text = render_peers(&rows, now).plain();
    assert_eq!(
        table_header(&text),
        [
            "user",
            "session",
            "trust",
            "hops",
            "last seen",
            "state",
            "user ID / address"
        ],
        "{text}"
    );
    let rows = table_rows(&text);
    assert_eq!(rows.len(), 3, "{text}");
    assert_eq!(
        rows[0][0], "cdcdcdcd",
        "an announced name is not a user's: {text}"
    );
    assert_eq!(rows[0][2], "trusted", "{text}");
    assert_eq!(rows[0][4], "5s ago", "{text}");
    assert_eq!(rows[0][5], "", "a current row has no state: {text}");
    assert_eq!(rows[0][6], "cdcdcdcd / abababab", "{text}");
    let stale = "(stale: not seen for 2 heartbeats; forgotten after about 3 h)";
    assert_eq!(rows[2][2], "blocked (session)", "{text}");
    assert_eq!(rows[2][4], "2h ago", "{text}");
    assert_eq!(
        rows[2][5],
        format!("{stale}\nincompatible: speaks protocol 9, this Coyote supports 1..=1"),
        "the state cell carries the marker, then the compatibility line: {text}"
    );
    assert_eq!(
        rows[1][0], "cdcdcdcd",
        "rows of one user are grouped: {text}"
    );
    assert_eq!(
        table_footer(&text),
        [
            "2 users and 3 sessions.",
            "`.mesh people help` says what the columns, states and names mean.",
        ],
        "{text}"
    );
    assert_eq!(
        people_meaning("stale"),
        "Silent for 2+ hourly heartbeats; dropped after about 3 h.",
        "the people help counts heartbeats from the constants"
    );
    assert_eq!(
        PEER_STALE_AFTER.as_secs() / HEARTBEAT_PERIOD_SECS,
        2,
        "the marker and the legend count heartbeats from the constants"
    );
    assert_eq!(
        PEER_TTL.as_secs(),
        3 * HEARTBEAT_PERIOD_SECS,
        "three slack-carrying heartbeats, so the age-out reads `about 3 h`"
    );
    assert_eq!(HEARTBEAT_SECS, 3600, "the legend says `hourly`");

    let detail = render_peer_detail(
        &"ab".repeat(16),
        Some(&peer(Some("Old"), PEER_STALE_AFTER.as_secs(), now)),
        None,
        None,
        &KnockLookup::NotKnocked,
        "trusted",
        now,
    )
    .plain();
    assert!(
        detail.contains(&format!("\nlast seen: 2h ago {stale}\n")),
        "{detail}"
    );
}

/// The whole `.mesh people list` text for another session of the owner's, one of the owner's
/// sessions that has ended, a current trusted row whose key changed, a row with no
/// route, a current successor, the stale row it supersedes and a stale row of its own:
/// the sample the Commands page carries. The test
/// harness renders without a terminal, so the table takes its content width.
#[test]
fn peers_table_snapshot() {
    let now = fixed_now();
    let row = |name: Option<&str>, dest: &str, identity: &str, seen_secs_ago: u64| PeerRecord {
        destination_hash: dest.repeat(4),
        identity_hash: identity.repeat(4),
        ..peer(name, seen_secs_ago, now)
    };
    let held = |hops: u8| HeardFacts {
        hops: Some(hops),
        ..HeardFacts::default()
    };
    let rows = vec![
        PeerRow::Heard(
            row(Some("laptop"), "2c3d4e5f", "8b9c0d1e", 3),
            "trusted",
            None,
            held(1),
        ),
        PeerRow::Heard(
            row(Some("laptop"), "6a7b8c9d", "8b9c0d1e", 300),
            "trusted",
            None,
            HeardFacts {
                no_route: true,
                own_gone: true,
                ..held(1)
            },
        ),
        PeerRow::Heard(
            row(Some("alice"), "1a2b3c4d", "9f8e7d6c", 12),
            "trusted",
            Some(KeyChangeMark {
                change: KeyChange {
                    seen_identity: "2b3c4d5e".repeat(4),
                    at: now - Duration::from_secs(300),
                },
                new_destination: Some("6d7e8f9a".repeat(4)),
                denied: false,
                identity_grants_all: false,
            }),
            held(1),
        ),
        PeerRow::Heard(
            row(Some("bob"), "7c8d9e0f", "4a5b6c7d", 40),
            "trusted",
            None,
            HeardFacts {
                no_route: true,
                ..HeardFacts::default()
            },
        ),
        PeerRow::Heard(
            row(
                Some("bob"),
                "3b4c5d6e",
                "4a5b6c7d",
                PEER_STALE_AFTER.as_secs(),
            ),
            "trusted",
            None,
            held(1),
        ),
        PeerRow::Heard(
            row(None, "5e6f7a8b", "0c1d2e3f", PEER_STALE_AFTER.as_secs()),
            "untrusted",
            None,
            held(2),
        ),
    ];
    assert_eq!(
        super::render_peers(&rows, &snapshot_namer(), now, CommandPrefix::Dot).plain(),
        PEERS_SNAPSHOT.replace(
            "{row separator}",
            &row_separator(&[12, 16, 11, 6, 11, 188, 21])
        )
    );
}

/// The people help and the deny-only row spell the standings from `TRUST_LABELS`:
/// the trust rows of the people help are the five, in order, each with its meaning in
/// the help, and a deny-only row carries the blocked-session word and no other.
#[test]
fn the_trust_legend_and_the_deny_only_row_use_only_the_trust_label_words() {
    let words: Vec<&str> = trust_concepts().iter().map(|(word, _)| *word).collect();
    assert_eq!(words, TRUST_LABELS);
    let help = render_group_help("people");
    for (word, meaning) in trust_concepts() {
        assert_eq!(people_meaning(word), meaning);
        assert!(help.contains(meaning), "{word}: {help}");
    }

    let record = deny_record(&"ab".repeat(16), Some(&"cd".repeat(16)));
    let text = render_peers(&[PeerRow::DenyOnly(record, None)], SystemTime::now()).plain();
    let row = &table_rows(&text)[0];
    assert_eq!(deny_only_label(), "blocked (session)");
    assert_eq!(row[2], deny_only_label(), "{text}");
    let found: Vec<&&str> = TRUST_LABELS
        .iter()
        .filter(|label| row.iter().any(|cell| cell.contains(*label)))
        .collect();
    assert_eq!(found, [&deny_only_label()], "{text}");
}

/// A stale row whose identity announced again from another destination, under the same
/// name when both rows carry one, is marked by its successor and not as stale; the
/// successor carries no marker. A row still announcing is never superseded, so two live
/// sessions under one identity both render plainly with their ages. A same-identity row
/// under a different name is another instance, not a successor, and a row without a
/// name cannot disagree. `.mesh people info` prints the same marker on its `last seen` line.
#[test]
fn peers_marks_a_superseded_row_by_its_successor() {
    let now = SystemTime::now();
    let at = |destination: &str, name: Option<&str>, seen_secs_ago: u64| PeerRecord {
        destination_hash: destination.repeat(16),
        ..peer(name, seen_secs_ago, now)
    };
    let superseded = "(superseded by 12121212: same user seen on a new session)";

    let live = at("ef", Some("Bob"), 40);
    let new = at("12", Some("Bob"), 5);
    let old = at("ef", Some("Bob"), PEER_STALE_AFTER.as_secs());
    let rows = vec![
        PeerRow::Heard(new.clone(), "trusted", None, HeardFacts::default()),
        PeerRow::Heard(live.clone(), "trusted", None, HeardFacts::default()),
    ];
    let text = render_peers(&rows, now).plain();
    let rows = table_rows(&text);
    assert_eq!(
        (rows[0][4].as_str(), rows[0][5].as_str()),
        ("5s ago", ""),
        "the successor carries no marker: {text}"
    );
    assert_eq!(
        (rows[1][4].as_str(), rows[1][5].as_str()),
        ("40s ago", ""),
        "two live sessions under one identity: neither is superseded: {text}"
    );
    assert!(!text.contains("superseded by"), "{text}");

    let rows = vec![
        PeerRow::Heard(new.clone(), "trusted", None, HeardFacts::default()),
        PeerRow::Heard(old.clone(), "trusted", None, HeardFacts::default()),
    ];
    let text = render_peers(&rows, now).plain();
    let rows = table_rows(&text);
    assert_eq!(
        (rows[1][4].as_str(), rows[1][5].as_str()),
        ("2h ago", superseded),
        "superseded wins over stale: {text}"
    );
    assert!(!rows[1].concat().contains("stale"), "{text}");

    let renamed = at("12", Some("Carol"), 5);
    let rows = vec![
        PeerRow::Heard(renamed, "trusted", None, HeardFacts::default()),
        PeerRow::Heard(old.clone(), "trusted", None, HeardFacts::default()),
    ];
    let text = render_peers(&rows, now).plain();
    assert!(
        !text.contains("superseded by"),
        "a different name is another instance: {text}"
    );

    let nameless = at("12", None, 5);
    let rows = vec![
        PeerRow::Heard(nameless, "trusted", None, HeardFacts::default()),
        PeerRow::Heard(old.clone(), "trusted", None, HeardFacts::default()),
    ];
    let text = render_peers(&rows, now).plain();
    assert!(
        table_rows(&text)[1][5] == superseded,
        "a nameless successor still supersedes: {text}"
    );

    let detail = render_peer_detail(
        &old.destination_hash,
        Some(&old),
        None,
        Some(&new),
        &KnockLookup::NotKnocked,
        "trusted",
        now,
    )
    .plain();
    assert!(
        detail.contains(&format!("\nlast seen: 2h ago {superseded}\n")),
        "{detail}"
    );
    assert!(!detail.contains("stale"), "{detail}");
    let detail = render_peer_detail(
        &live.destination_hash,
        Some(&live),
        None,
        None,
        &KnockLookup::NotKnocked,
        "trusted",
        now,
    )
    .plain();
    assert!(
        detail.contains("\nlast seen: 40s ago\n"),
        "no successor, no marker: {detail}"
    );
    let left = PeerRecord {
        left_at: Some(now - Duration::from_secs(3 * 60)),
        ..old.clone()
    };
    let detail = render_peer_detail(
        &left.destination_hash,
        Some(&left),
        None,
        None,
        &KnockLookup::NotKnocked,
        "trusted",
        now,
    )
    .plain();
    assert!(
        detail.contains(&format!(
            "\nlast seen: 2h ago {}\n",
            left_state(now, now - Duration::from_secs(3 * 60))
        )),
        "a farewell outranks stale: {detail}"
    );
    assert!(
        detail.contains("(left 3m ago: it said it was leaving the mesh)"),
        "{detail}"
    );
    let detail = render_peer_detail(
        &left.destination_hash,
        Some(&left),
        None,
        Some(&new),
        &KnockLookup::NotKnocked,
        "trusted",
        now,
    )
    .plain();
    assert!(
        detail.contains(&format!("\nlast seen: 2h ago {superseded}\n")),
        "superseded outranks a farewell: {detail}"
    );
}

#[test]
fn deny_only_destinations_are_appended_as_blocked_instance_rows() {
    let now = SystemTime::now();
    let heard = peer(Some("Ann"), 5, now);
    let unseen = "77".repeat(16);
    let bound = "88".repeat(16);
    let records = vec![
        deny_record(&unseen, None),
        deny_record(&heard.destination_hash, None),
        deny_record(&bound, Some(&"99".repeat(16))),
    ];
    let heard_hashes = vec![heard.destination_hash.clone()];
    let mut rows = vec![PeerRow::Heard(
        heard.clone(),
        "trusted",
        None,
        HeardFacts::default(),
    )];
    rows.extend(unheard_rows(
        records,
        &heard_hashes,
        &[],
        |_| "trusted",
        |_| false,
    ));
    assert_eq!(
        rows.len(),
        3,
        "the heard destination's deny is not a second row"
    );
    let text = render_peers(&rows, now).plain();
    let rows = table_rows(&text);
    assert_eq!(rows[1][0], crate::mesh::people::UNNAMED, "{text}");
    assert_eq!(rows[1][1], "77".repeat(4), "{text}");
    assert_eq!(rows[1][2], "blocked (session)", "{text}");
    assert_eq!(rows[1][4], "never", "{text}");
    assert_eq!(rows[1][6], format!("- / {}", "77".repeat(4)), "{text}");
    assert!(!rows[1].concat().contains("trusted"), "{text}");
    assert_eq!(rows[2][1], "88".repeat(4), "{text}");
    assert_eq!(
        rows[2][6],
        format!("{} / {}", "99".repeat(4), "88".repeat(4)),
        "a deny bound to an identity shows it: {text}"
    );
    assert_eq!(
        table_footer(&text),
        [
            "3 users and 3 sessions.",
            "`.mesh people help` says what the columns, states and names mean.",
        ],
        "{text}"
    );
}

/// Ann's identity grants only listed instances, so the old key goes with
/// `.mesh access revoke <destination>`; Dee's grants every destination, which makes
/// that revoke a refusal, so the line names `access block` for the old key and
/// `access revoke --identity` for the grant. Bob's denied record keeps its refusal,
/// lifted by `access unblock`, erased by `access forget`.
#[test]
fn peers_marks_a_record_whose_instance_was_announced_under_another_identity() {
    let now = SystemTime::now();
    let seen_identity = "77".repeat(16);
    let new_destination = "88".repeat(16);
    let rows = vec![
        PeerRow::Heard(
            peer(Some("Ann"), 5, now),
            "trusted",
            Some(KeyChangeMark {
                change: KeyChange {
                    seen_identity: seen_identity.clone(),
                    at: now - Duration::from_secs(120),
                },
                new_destination: Some(new_destination.clone()),
                denied: false,
                identity_grants_all: false,
            }),
            HeardFacts::default(),
        ),
        PeerRow::Heard(
            peer(Some("Bob"), 5, now),
            "blocked (session)",
            Some(KeyChangeMark {
                change: KeyChange {
                    seen_identity: seen_identity.clone(),
                    at: now,
                },
                new_destination: None,
                denied: true,
                identity_grants_all: false,
            }),
            HeardFacts::default(),
        ),
        PeerRow::Heard(
            peer(Some("Cy"), 5, now),
            "trusted",
            None,
            HeardFacts::default(),
        ),
        PeerRow::Heard(
            peer(Some("Dee"), 5, now),
            "trusted",
            Some(KeyChangeMark {
                change: KeyChange {
                    seen_identity: seen_identity.clone(),
                    at: now - Duration::from_secs(120),
                },
                new_destination: Some(new_destination.clone()),
                denied: false,
                identity_grants_all: true,
            }),
            HeardFacts::default(),
        ),
    ];
    let text = render_peers(&rows, now).plain();
    let rows = table_rows(&text);
    assert_eq!(rows.len(), 4, "{text}");
    let marks = key_change_lines(&text);
    assert_eq!(
        marks.len(),
        3,
        "one plain line per marked row, in row order: {text}"
    );
    let dest8 = "ab".repeat(4);
    assert_eq!(rows[0][0], "cd".repeat(4), "{text}");
    assert_eq!(rows[0][5], "", "the mark leaves the state cell: {text}");
    let ann = &marks[0];
    assert!(
        ann.starts_with(&format!(
            "{dest8} key changed: seen under the key of user {} 2m ago",
            short(&seen_identity)
        )),
        "{text}"
    );
    assert!(
        ann.contains(&format!("the grant stays with user {}", "cd".repeat(4))),
        "{text}"
    );
    assert!(
        ann.contains(&format!(
            "then .mesh access trust session {new_destination}; "
        )),
        "{text}"
    );
    assert!(
        ann.contains(&format!(
            "; otherwise .mesh access block user {seen_identity}; "
        )),
        "the block exit names the full seen identity: {text}"
    );
    assert!(
        ann.ends_with(&format!(
            ".mesh access revoke session {} stops serving the old key",
            "ab".repeat(16)
        )),
        "{text}"
    );
    assert_eq!(rows[1][0], "cd".repeat(4), "{text}");
    assert_eq!(rows[1][5], "", "{text}");
    let bob = &marks[1];
    assert!(bob.starts_with(&format!("{dest8} key changed: ")), "{text}");
    assert!(
        bob.contains(&format!(
            "; the old key stays refused under user {}. If they changed their key",
            "cd".repeat(4)
        )),
        "a heard denied row says the old key keeps a refusal, not a grant: {text}"
    );
    assert!(
        bob.ends_with(&format!(
            "then .mesh access trust session <its new session once seen>; otherwise .mesh access block user {seen_identity}; .mesh access unblock session {} lifts the block, .mesh access forget user {} erases the old key, the block on it included",
            "ab".repeat(16),
            "cd".repeat(16)
        )),
        "a mark without a heard new destination still says what to do, and a denied row's lift is unblock: {text}"
    );
    assert_eq!(rows[2][0], "cd".repeat(4), "{text}");
    assert_eq!(rows[2][5], "", "an unmarked row has an empty state: {text}");
    assert_eq!(rows[3][0], "cd".repeat(4), "{text}");
    assert_eq!(rows[3][5], "", "{text}");
    let dee = &marks[2];
    assert!(dee.starts_with(&format!("{dest8} key changed: ")), "{text}");
    assert!(
        dee.contains(&format!("the grant stays with user {}", "cd".repeat(4))),
        "{text}"
    );
    assert!(
        dee.ends_with(&format!(
            "; otherwise .mesh access block user {seen_identity}; .mesh access block session {} refuses the old key, .mesh access revoke user {} withdraws the grant",
            "ab".repeat(16),
            "cd".repeat(16)
        )),
        "an identity granted every destination cannot have one instance untrusted, so the old key is blocked and the grant withdrawn: {text}"
    );
    let footer = table_footer(&text);
    assert_eq!(
        footer.len(),
        5,
        "three mark lines, then the count and the help pointer: {text}"
    );
    assert!(footer[3].starts_with("1 user and 4 sessions."), "{text}");
}

#[test]
fn peers_lists_a_marked_record_after_its_row_aged_out() {
    let now = SystemTime::now();
    let old_destination = "77".repeat(16);
    let bound_identity = "88".repeat(16);
    let seen_identity = "99".repeat(16);
    let mut successor = peer(Some("Tia again"), 5, now);
    successor.identity_hash = seen_identity.clone();
    let mut record = deny_record(&old_destination, Some(&bound_identity));
    record.denied = false;
    record.label = Some("Tia".to_string());
    record.last_seen_at = now - PEER_STALE_AFTER;
    record.key_changed = Some(KeyChange {
        seen_identity: seen_identity.clone(),
        at: now - Duration::from_secs(3600),
    });
    let mut unlabeled = record.clone();
    unlabeled.hash = "66".repeat(16);
    unlabeled.label = None;
    let mut unmarked = deny_record(&"55".repeat(16), None);
    unmarked.denied = false;
    let heard = vec![successor.destination_hash.clone()];
    let successors = vec![(old_destination.clone(), &successor)];

    let mut rows = vec![PeerRow::Heard(
        successor.clone(),
        "untrusted",
        None,
        HeardFacts::default(),
    )];
    rows.extend(unheard_rows(
        vec![record.clone(), unlabeled, unmarked],
        &heard,
        &successors,
        |_| "trusted",
        |_| false,
    ));
    assert_eq!(rows.len(), 3, "a record without a mark is not a row");

    let text = render_peers(&rows, now).plain();
    let rows = table_rows(&text);
    assert_eq!(rows[1][0], "88".repeat(4), "{text}");
    assert_eq!(rows[1][1], "77".repeat(4), "{text}");
    assert_eq!(
        rows[1][6],
        format!("{} / {}", "88".repeat(4), "77".repeat(4)),
        "{text}"
    );
    assert_eq!(rows[1][2], "trusted", "{text}");
    assert_eq!(
        (rows[1][3].as_str(), rows[1][4].as_str()),
        ("-", "2h ago"),
        "no hops for a row nobody heard: {text}"
    );
    assert_eq!(rows[1][5], NOT_HEARD_STATE, "{text}");
    let marks = key_change_lines(&text);
    assert_eq!(marks.len(), 2, "{text}");
    assert!(
        marks[0].starts_with(&format!(
            "{} key changed: seen under the key of user {} 1h ago; the grant stays with user {}",
            short(&old_destination),
            short(&seen_identity),
            short(&bound_identity)
        )),
        "{text}"
    );
    assert!(
        marks[0].contains(&format!(
            "then .mesh access trust session {}; otherwise .mesh access block user {seen_identity}; .mesh access revoke session {old_destination} stops serving the old key",
            successor.destination_hash
        )),
        "the exits name the heard successor, the full seen identity and the full old hash: {text}"
    );
    assert_eq!(rows[2][1], "66".repeat(4), "{text}");
    assert_eq!(rows[2][5], NOT_HEARD_STATE, "{text}");
    assert!(marks[1].starts_with("66666666 key changed: "), "{text}");
    assert!(
        marks[1].contains(&format!(
            "then .mesh access trust session <its new session once seen>; otherwise .mesh access block user {seen_identity}; .mesh access revoke "
        )),
        "a mark whose successor is not heard still says what to do: {text}"
    );
    assert!(
        table_footer(&text)[2].starts_with("2 users and 3 sessions."),
        "{text}"
    );

    let heard_again = vec![old_destination.clone()];
    assert!(
        unheard_rows(
            vec![record],
            &heard_again,
            &successors,
            |_| "trusted",
            |_| false
        )
        .is_empty(),
        "a heard destination carries its mark on its own row"
    );
}

#[test]
fn a_marked_records_label_is_sanitised_like_any_peer_name() {
    use crate::mesh::people::{People, PersonEntry};
    let now = SystemTime::now();
    let label = "Tia\u{1b}[31m\nX";
    let mut record = deny_record(&"77".repeat(16), Some(&"88".repeat(16)));
    record.denied = false;
    record.key_changed = Some(KeyChange {
        seen_identity: "99".repeat(16),
        at: now - Duration::from_secs(60),
    });
    let mut entries = BTreeMap::new();
    entries.insert(
        "88".repeat(16),
        PersonEntry {
            advertised: Some(label.to_string()),
            ..PersonEntry::default()
        },
    );
    let namer = Namer::new(People::new(&entries, &[]), None, Default::default());

    let rows = unheard_rows(vec![record], &[], &[], |_| "trusted", |_| false);
    let text = super::render_peers(&rows, &namer, now, CommandPrefix::Dot).plain();

    let rows = table_rows(&text);
    assert_eq!(rows.len(), 1, "{text:?}");
    let shown = display_text(label, crate::mesh::card::NAME_MAX_CHARS).unwrap();
    assert_eq!(rows[0][0], shown, "{text:?}");
    assert!(!text.contains('\u{1b}'), "{text:?}");
    assert!(!text.contains("[31m"), "{text:?}");
}

#[test]
fn peers_lists_a_denied_and_marked_unheard_record_once_as_blocked_instance() {
    let now = SystemTime::now();
    let old_destination = "77".repeat(16);
    let seen_identity = "99".repeat(16);
    let mut record = deny_record(&old_destination, Some(&"88".repeat(16)));
    record.key_changed = Some(KeyChange {
        seen_identity: seen_identity.clone(),
        at: now - Duration::from_secs(120),
    });

    let rows = unheard_rows(vec![record], &[], &[], |_| "trusted", |_| false);
    assert_eq!(
        rows.len(),
        1,
        "a denied record with a mark is one row, not two"
    );

    let text = render_peers(&rows, now).plain();
    let rows = table_rows(&text);
    assert_eq!(rows.len(), 1, "{text}");
    assert_eq!(
        rows[0][0],
        "88".repeat(4),
        "the user the deny is bound to: {text}"
    );
    assert_eq!(rows[0][2], "blocked (session)", "{text}");
    assert!(!rows[0].concat().contains("trusted"), "{text}");
    assert_eq!(rows[0][5], "", "{text}");
    let mark = key_change_line_of(&text);
    assert!(
        mark.starts_with(&format!(
            "{} key changed: seen under the key of user {} 2m ago; the old key stays refused under user {}",
            short(&old_destination),
            short(&seen_identity),
            "88".repeat(4)
        )),
        "the deny row still shows the mark, and what stays with the old key is a refusal: {text}"
    );
    assert!(!text.contains("the grant stays"), "{text}");
    assert!(
        mark.ends_with(&format!(
            "otherwise .mesh access block user {seen_identity}; .mesh access unblock session {old_destination} lifts the block, .mesh access forget user {} erases the old key, the block on it included",
            "88".repeat(16)
        )),
        "a block is lifted by unblocking the old destination, heard or not, and erased with the identity: {text}"
    );
    assert!(
        table_footer(&text)[1].starts_with("1 user and 1 session."),
        "{text}"
    );
}

/// A marked row of every kind puts its remedy under the table, led by its own `dest`,
/// and never in the `state` cell, so the cell stays narrow and the hashes in the
/// remedy are never split by the table.
#[test]
fn peers_prints_every_key_change_as_a_plain_line_under_the_table_led_by_its_dest() {
    let now = SystemTime::now();
    let mark = |denied: bool| KeyChangeMark {
        change: KeyChange {
            seen_identity: "99".repeat(16),
            at: now - Duration::from_secs(60),
        },
        new_destination: None,
        denied,
        identity_grants_all: false,
    };
    let mut heard = peer(Some("Ann"), PEER_STALE_AFTER.as_secs(), now);
    heard.destination_hash = "11".repeat(16);
    heard.compatibility = Compatibility::Incompatible { found: 9 };
    let mut unheard = deny_record(&"33".repeat(16), Some(&"88".repeat(16)));
    unheard.denied = false;
    let rows = vec![
        PeerRow::Heard(heard, "trusted", Some(mark(false)), HeardFacts::default()),
        PeerRow::Heard(
            peer(Some("Cy"), 5, now),
            "trusted",
            None,
            HeardFacts::default(),
        ),
        PeerRow::DenyOnly(deny_record(&"22".repeat(16), None), Some(mark(true))),
        PeerRow::MarkedOnly(unheard, "trusted", mark(false)),
    ];

    let text = render_peers(&rows, now).plain();

    let rows = table_rows(&text);
    assert_eq!(rows.len(), 4, "{text}");
    for row in &rows {
        assert!(
            !row[6].contains("key changed"),
            "the state cell holds the marker and the compatibility line only: {text}"
        );
    }
    assert!(
        rows[0][5].starts_with("(stale:") && rows[0][5].contains("\nincompatible:"),
        "{text}"
    );
    assert_eq!(
        key_change_lines(&text)
            .iter()
            .map(|line| line.split_once(" key changed: ").map(|(dest8, _)| dest8))
            .collect::<Vec<_>>(),
        [Some("11111111"), Some("22222222"), Some("33333333")],
        "one line per marked row, in row order, each led by the row's dest: {text}"
    );
    let footer = table_footer(&text);
    assert_eq!(footer.len(), 5, "{text}");
    assert_eq!(footer[3], "3 users and 4 sessions.", "{text}");
    assert_eq!(
        footer[4],
        help_pointer("people", "the columns, states and names"),
        "{text}"
    );
}

#[test]
fn peer_detail_covers_a_peer_a_knocker_and_both() {
    let now = SystemTime::now();
    let destination = "ab".repeat(16);
    let known = peer(Some("Ann"), 5, now);
    let text = render_peer_detail(
        &destination,
        Some(&known),
        None,
        None,
        &KnockLookup::NotKnocked,
        "trusted",
        now,
    )
    .plain();
    assert!(
        text.starts_with(&format!("session address: {destination}\n")),
        "{text}"
    );
    assert!(text.contains("trust: trusted"), "{text}");
    assert!(text.contains("asked to be trusted: no"), "{text}");

    let text = render_peer_detail(
        &destination,
        Some(&known),
        None,
        None,
        &KnockLookup::Unreadable,
        "trusted",
        now,
    )
    .plain();
    assert!(
        text.contains(
            "asked to be trusted: unknown (the list of requests to be trusted is unreadable)"
        ),
        "{text}"
    );

    let knocker = knock(
        Some("Bea"),
        Some("hi\nthere\u{1b}[31m"),
        "2026-09-21T14:13:20Z",
    );
    // A knocker has no peer row, so its trust word is the one its identity earns:
    // `untrusted` for an identity the list knows nothing of, `known` for one trusted
    // through another instance.
    for label in ["untrusted", "known"] {
        let text = render_peer_detail(
            &destination,
            None,
            None,
            None,
            &KnockLookup::Knocked(knocker.clone()),
            label,
            now,
        )
        .plain();
        assert!(
            text.contains(&format!(
                "trust: {label} (seen only in its request to be trusted)"
            )),
            "{text}"
        );
        assert_eq!(text.matches("trust:").count(), 1, "{text}");
        assert!(text.contains("name: Bea"), "{text}");
        assert!(text.contains("intro: hi there"), "{text}");
        assert!(!text.contains('\u{1b}'), "{text}");
    }

    let knocker = knock(Some("Bea"), Some("hi"), "2026-09-21T14:13:20Z");
    let text = render_peer_detail(
        &destination,
        Some(&known),
        None,
        None,
        &KnockLookup::Knocked(knocker),
        "untrusted",
        now,
    )
    .plain();
    assert_eq!(text.matches("user ID:").count(), 1, "{text}");
    assert!(text.contains("name: Ann"), "{text}");
    assert!(
        text.contains("asked to be trusted:") && text.contains("intro: hi"),
        "{text}"
    );
}

/// `.mesh people info` offers the sessions seen, newest first, then every user known;
/// a session only the trust list holds is not offered, and neither are you.
#[test]
fn info_offers_the_sessions_seen_then_the_users_known() {
    let now = fixed_now();
    let session = |identity: &str, destination: &str, last_seen| SessionStanding {
        identity: Some(identity.to_string()),
        destination: destination.to_string(),
        last_seen,
        trusted: false,
        own_grant: true,
        blocked: false,
        user_blocked: false,
    };
    let user = |identity: &str, blocked| UserStanding {
        identity: identity.to_string(),
        trusted_all: false,
        blocked,
    };
    let sessions = [
        session(
            &"34".repeat(16),
            &"12".repeat(16),
            Some(now - Duration::from_secs(600)),
        ),
        session(&"34".repeat(16), &"56".repeat(16), None),
        session(
            &"9f8e7d6c".repeat(4),
            &"1a2b3c4d".repeat(4),
            Some(now - Duration::from_secs(3)),
        ),
    ];
    let users = [
        user(&"9f8e7d6c".repeat(4), false),
        user(&"34".repeat(16), true),
        user(&"8b9c0d1e".repeat(4), false),
    ];
    assert_eq!(
        info_choices(&snapshot_namer(), &sessions, &users, now),
        [
            (
                "Coworker A / review (1a2b3c4d), seen 3s ago".to_string(),
                "1a2b3c4d".repeat(4)
            ),
            (
                "34343434 / 12121212, seen 10m ago".to_string(),
                "12".repeat(16)
            ),
            ("34343434 (34343434)".to_string(), "34".repeat(16)),
            ("Coworker A (9f8e7d6c)".to_string(), "9f8e7d6c".repeat(4)),
        ]
    );
}

/// A row waiting on your reply code ends its `state` cell on the waiting line, under
/// any other state it has; a session no other row lists gets a row of its own; a row
/// with nothing waiting is left as it was.
#[test]
fn a_row_waiting_on_your_reply_code_says_so_last_in_its_state() {
    let now = SystemTime::now();
    let mut stale = peer(Some("Ann"), PEER_STALE_AFTER.as_secs(), now);
    stale.destination_hash = "11".repeat(16);
    let waiting = |row: PeerRow| PeopleRow {
        row,
        awaiting_reply: Some(now - Duration::from_secs(60)),
    };
    let rows = [
        waiting(PeerRow::Heard(
            stale,
            "trusted",
            None,
            HeardFacts::default(),
        )),
        waiting(PeerRow::AwaitingOnly {
            destination: "22".repeat(16),
            identity: Some("33".repeat(16)),
            trust: "trusted",
        }),
        PeopleRow {
            row: PeerRow::Heard(
                PeerRecord {
                    identity_hash: "ef".repeat(16),
                    ..peer(None, 5, now)
                },
                "trusted",
                None,
                HeardFacts::default(),
            ),
            awaiting_reply: None,
        },
    ];

    let text = render_people(&rows, &Namer::default(), now, CommandPrefix::Dot).plain();

    let cells = table_rows(&text);
    let stale_state = &cells[0][5];
    assert!(stale_state.starts_with("(stale: "), "{text}");
    assert!(
        stale_state.ends_with(")\n(waiting for them to accept your reply code)"),
        "{text}"
    );
    assert_eq!(
        cells[1][2..],
        [
            "trusted",
            "-",
            "-",
            "(not seen)\n(waiting for them to accept your reply code)",
            "33333333 / 22222222",
        ],
        "{text}"
    );
    assert_eq!(cells[2][5], "", "{text}");
    assert!(
        !text.contains(KEY_CHANGED_LEAD),
        "an awaiting row has no footer: {text}"
    );
}

/// `.mesh people info <session>` puts the waiting line right after `trust:`.
#[test]
fn the_session_detail_says_it_is_waiting_right_after_its_trust() {
    let now = SystemTime::now();
    let lines = peer_detail_lines(
        &"ab".repeat(16),
        Some(&peer(Some("Ann"), 5, now)),
        None,
        None,
        &KnockLookup::NotKnocked,
        "trusted",
        now,
    );

    let text = joined_text(with_awaiting_reply(lines), "\n").plain();

    assert!(
        text.contains("\ntrust: trusted\nwaiting for them to accept your reply code\nprotocol: "),
        "{text}"
    );
}

/// `.mesh people info <user>` ends a waiting session's line on the wait.
#[test]
fn the_user_detail_ends_a_waiting_sessions_line_on_the_wait() {
    let destination = "ab".repeat(16);
    let line = |awaiting| {
        user_session_line(
            "Ann / laptop".to_string(),
            &destination,
            "trusted",
            "last seen 5s ago",
            awaiting,
        )
        .plain()
    };

    assert_eq!(
        line(true),
        format!(
            "  Ann / laptop . {destination} . trusted . last seen 5s ago . waiting for them to accept your reply code"
        )
    );
    assert_eq!(
        line(false),
        format!("  Ann / laptop . {destination} . trusted . last seen 5s ago")
    );
}

#[test]
fn the_async_people_cores_fit_a_screen_job() {
    fits_a_screen_job(|cx| Box::pin(async move { people_list_core(&cx).await }));
    fits_a_screen_job(|cx| {
        Box::pin(async move { people_info_core(&cx, &InfoSubject::User(String::new())).await })
    });
    fits_a_screen_job(|cx| Box::pin(async move { people_status_core(&cx, "", "").await }));
    fits_a_screen_job(|cx| Box::pin(async move { people_name_core(&cx, "", None).await }));
}

#[cfg(unix)]
mod with_a_node {
    use super::*;
    use crate::config::AppState;
    use crate::mesh::hex_lower;
    use crate::mesh::test_support::{PeerSighting, started_runtime};
    use crate::testing::TestConfigDirGuard;
    use crate::utils::create_abort_signal;
    use std::future::Future;

    fn run_async<F: Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    #[test]
    #[serial]
    fn a_people_core_prints_nothing_and_returns_its_text() {
        let _guard = TestConfigDirGuard::new("repl-mesh-people-core-quiet");
        let _capture = capture::install();
        run_async(async {
            let started = started_runtime("repl-mesh-people-core-quiet").await;
            let app = AppState::test_with(|_| {});
            app.mesh.install(started.runtime.clone()).unwrap();
            let abort = create_abort_signal();
            let cx = CoreCx {
                app: &app,
                abort: &abort,
                prompter: &crate::prompt::ScriptedPrompter::refusing(),
            };
            let identity = hex_lower(&[0x3c; 16]);

            let named = people_name_core(&cx, &identity, Some("Zed")).await.unwrap();
            assert!(capture::lines().is_empty(), "{:?}", capture::lines());
            assert!(named.warnings.is_empty());
            assert!(named.text.plain().contains("Zed"), "{}", named.text);

            let cleared = people_name_core(&cx, &identity, None).await.unwrap();
            assert!(capture::lines().is_empty(), "{:?}", capture::lines());
            assert!(cleared.warnings.is_empty());
            assert_ne!(cleared.text, NoticeText::default());
        });
    }

    #[test]
    #[serial]
    fn session_name_apply_labels_a_session_and_refuses_a_label_another_own_session_has() {
        let _guard = TestConfigDirGuard::new("repl-mesh-session-name-core");
        let _capture = capture::install();
        run_async(async {
            let started = started_runtime("repl-mesh-session-name-core").await;
            let runtime = started.runtime.clone();
            let app = AppState::test_with(|_| {});
            app.mesh.install(runtime.clone()).unwrap();
            let abort = create_abort_signal();
            let cx = CoreCx {
                app: &app,
                abort: &abort,
                prompter: &crate::prompt::ScriptedPrompter::refusing(),
            };
            runtime.rename_session("probe");
            let me = runtime.fingerprint().to_string();
            let own = runtime.current_destination_hash();
            assert_eq!(
                runtime.own_sessions().get(&own).map(String::as_str),
                Some("probe")
            );
            let other = hex_lower(&[0x6d; 16]);
            let label = |runtime: &MeshRuntime| {
                runtime
                    .namer()
                    .people()
                    .session(&me, &other)
                    .map(|alias| alias.text.clone())
            };

            let labelled = session_name_apply(&cx, &me, &other, Some("build")).unwrap();
            assert!(capture::lines().is_empty(), "{:?}", capture::lines());
            assert!(labelled.warnings.is_empty());
            assert_eq!(label(&runtime).as_deref(), Some("build"));

            let Err(err) = session_name_apply(&cx, &me, &other, Some(" PROBE ")) else {
                panic!("a label another own session has is refused");
            };
            assert_eq!(err.to_string(), NAME_TAKEN);
            assert_eq!(label(&runtime).as_deref(), Some("build"));
        });
    }

    #[test]
    #[serial]
    fn people_name_core_refuses_your_own_user_and_stores_nothing() {
        let _guard = TestConfigDirGuard::new("repl-mesh-people-name-core-self");
        let _capture = capture::install();
        run_async(async {
            let started = started_runtime("repl-mesh-people-name-core-self").await;
            let runtime = started.runtime.clone();
            let app = AppState::test_with(|_| {});
            app.mesh.install(runtime.clone()).unwrap();
            let abort = create_abort_signal();
            let cx = CoreCx {
                app: &app,
                abort: &abort,
                prompter: &crate::prompt::ScriptedPrompter::refusing(),
            };
            let me = runtime.fingerprint().to_string();

            assert!(people_name_core(&cx, &me, Some("Zed")).await.is_err());
            assert!(capture::lines().is_empty(), "{:?}", capture::lines());
            assert!(runtime.namer().people().person(&me).is_none());
        });
    }

    #[test]
    #[serial]
    fn info_core_returns_an_unreadable_knock_cache_as_a_warning() {
        let _guard = TestConfigDirGuard::new("repl-mesh-people-core-knocks");
        let _capture = capture::install();
        run_async(async {
            let started = started_runtime("repl-mesh-people-core-knocks").await;
            let app = AppState::test_with(|_| {});
            app.mesh.install(started.runtime.clone()).unwrap();
            let abort = create_abort_signal();
            let cx = CoreCx {
                app: &app,
                abort: &abort,
                prompter: &crate::prompt::ScriptedPrompter::refusing(),
            };
            let known = hex_lower(&[0x5a; 16]);
            started.runtime.peers().observe(
                PeerSighting {
                    destination_hash: known.clone(),
                    identity_hash: hex_lower(&[0x5b; 16]),
                    name_hash: String::new(),
                    public_key: None,
                    display_name: Some("Kay".to_string()),
                    protocol_version: 1,
                },
                SystemTime::now(),
            );
            let cache_path = started.runtime.knock_gate().cache().path().to_path_buf();
            std::fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
            std::fs::write(&cache_path, "{this is not a knock record\n").unwrap();

            let outcome = people_info_core(&cx, &InfoSubject::Session(known.clone()))
                .await
                .unwrap();
            assert!(capture::lines().is_empty(), "{:?}", capture::lines());
            assert!(outcome.text.plain().contains(&known), "{}", outcome.text);
            assert_eq!(outcome.warnings.len(), 1, "{:?}", outcome.warnings);
            assert!(
                !outcome.text.plain().contains(&outcome.warnings[0].plain()),
                "{}",
                outcome.text
            );
        });
    }
}
