use super::*;
use crate::repl::mesh::tests::{
    KNOCKS_SNAPSHOT, fixed_now, knock, snapshot_namer, table_footer, table_header, table_rows,
};
use std::time::Duration;

/// The three reports a delivered knock can end with. A knock stored after the link
/// drew no reply says what a knock is for; a knock stored after the link never came up
/// keeps the plain store-and-forward line, since nothing about trust can be read from
/// a missing path.
#[test]
fn knock_report_tells_a_silent_peer_apart_from_an_unreachable_one() {
    let report =
        |outcome: &KnockOutcome| knock_report("Ida / abcd1234", outcome).render(CommandPrefix::Dot);
    let direct = KnockOutcome {
        via: KnockVia::Direct,
        fallback: None,
    };
    assert_eq!(
        report(&direct),
        "Asked Ida / abcd1234 to trust you directly; its user decides whether to trust you."
    );

    let unanswered = KnockOutcome {
        via: KnockVia::StoreAndForward,
        fallback: Some(KnockFallback::Unanswered),
    };
    assert_eq!(
        report(&unanswered),
        "Asked Ida / abcd1234 to trust you; no answer over the connection, so a mailbox server holds the request until the session fetches it. A request to be trusted is heard only by a session whose user already knows you (they trusted you, or another session of yours, before); for first contact, exchange session addresses and run `.mesh access trust session <who>` on both sides."
    );
    assert!(!report(&unanswered).contains("unreachable"));

    let unreachable = KnockOutcome {
        via: KnockVia::StoreAndForward,
        fallback: Some(KnockFallback::Unreachable),
    };
    assert_eq!(
        report(&unreachable),
        "Asked Ida / abcd1234 to trust you through a mailbox server, which holds the request until the session fetches it."
    );
}

#[test]
fn trust_argument_shapes_are_classified() {
    let hash = "ab".repeat(16);
    let trust_arg = |rest: &str| {
        let (reach, rest) = split_reach(rest);
        parse_mutation_args(rest, "access", "trust").and_then(|args| classify_trust(reach, args))
    };
    let untrust_arg = |rest: &str| {
        let (reach, rest) = split_reach(rest);
        parse_mutation_args(rest, "access", "revoke").and_then(|args| classify_untrust(reach, args))
    };

    let err = untrust_arg("--stale --yes").unwrap_err().to_string();
    assert!(err.contains("--confirm prune-<N>"), "{err}");
    let err = untrust_arg(&format!("--stale {hash}"))
        .unwrap_err()
        .to_string();
    assert!(err.contains(&format!("Unexpected '{hash}'")), "{err}");
    let err = untrust_arg(&format!("user {hash} --stale"))
        .unwrap_err()
        .to_string();
    assert!(err.contains(&format!("Unexpected '{hash}'")), "{err}");
    let err = trust_arg(&format!("session {hash} --dry-run"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("Unexpected '--dry-run'"), "{err}");
    match trust_arg(&format!("user {hash} --yes")).unwrap() {
        Some(TrustArg::Identity { target, yes }) => {
            assert_eq!(target, hash);
            assert!(yes);
        }
        _ => panic!("`user` is the identity shape"),
    }
    assert!(matches!(
        trust_arg(&format!("session {hash}")).unwrap(),
        Some(TrustArg::Destination { target, yes: false }) if target == hash
    ));
    let err = trust_arg(&hash).unwrap_err().to_string();
    assert!(
        err.contains(&format!(".mesh access trust user {hash}"))
            && err.contains(&format!(".mesh access trust session {hash}")),
        "an address with no reach word is refused, naming both: {err}"
    );
    let err = trust_arg(&format!("user {hash} --label x"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("Unexpected '--label'"), "{err}");
    assert!(matches!(
        untrust_arg("--stale --older-than 12h --confirm prune-2").unwrap(),
        Some(UntrustArg::Stale {
            older_than: Some(older_than),
            confirm: Some(confirm),
        }) if older_than == Duration::from_secs(12 * 3_600) && confirm == "prune-2"
    ));
    assert!(trust_arg("--yes").unwrap().is_none());
    assert!(trust_arg("user").unwrap().is_none());

    let err = untrust_arg(&format!("user {hash} --yes"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("--confirm revoke-"), "{err}");
    let err = untrust_arg(&format!("session {hash} --confirm x"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("Unexpected '--confirm'"), "{err}");
    let err = untrust_arg(&format!("session {hash} --dry-run --yes"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("Unexpected '--yes'"), "{err}");
    assert!(matches!(
        untrust_arg(&format!("session {hash} --yes")).unwrap(),
        Some(UntrustArg::Destination {
            target,
            yes: true,
            dry_run: false
        }) if target == hash
    ));
    assert!(matches!(
        untrust_arg(&format!("session {hash} --dry-run")).unwrap(),
        Some(UntrustArg::Destination {
            target,
            yes: false,
            dry_run: true
        }) if target == hash
    ));
    assert!(matches!(
        untrust_arg(&format!("user {hash} --confirm revoke-abababab")).unwrap(),
        Some(UntrustArg::Identity { target, confirm: Some(confirm) })
            if target == hash && confirm == "revoke-abababab"
    ));
}

fn walk_who() -> Who {
    Who {
        user: "80d38ac4".to_string(),
        session: "632c065c".to_string(),
    }
}

/// A nameless request reads `(no name, <age>)` with one pair of brackets; a named one
/// shows the name in their place.
#[test]
fn the_walk_question_names_a_nameless_session_with_one_pair_of_brackets() {
    let now = fixed_now();
    let nameless = knock(None, Some("hi"), "2026-09-21T14:15:12Z");
    assert_eq!(
        knock_question(&walk_who(), &nameless, 1, now),
        "Request to be trusted from 80d38ac4 / 632c065c (no name, 8s ago)"
    );
    let named = knock(Some("Bea"), Some("hi"), "2026-09-21T14:15:12Z");
    assert_eq!(
        knock_question(&walk_who(), &named, 2, now),
        "2 requests to be trusted from 80d38ac4 / 632c065c (Bea, newest 8s ago)"
    );
    let text = render_knocks(&Namer::default(), &[nameless], now, &[]).plain();
    assert!(text.contains("(no name)"), "{text}");
}

/// The walk's trust help says what `.mesh access trust session` says, including the
/// lifted block for a blocked session.
#[test]
fn the_walk_help_says_trusting_lifts_a_block_as_the_trust_verb_does() {
    let who = walk_who();
    let record = knock(None, Some("let me in"), "2026-09-21T14:15:12Z");
    let plain = trust_session_disclosure(&who, false);
    let lifting = trust_session_disclosure(&who, true);
    assert_eq!(
        plain,
        "This trusts 80d38ac4 / 632c065c: that session can message you, ask your envoy and fetch the files you share."
    );
    assert_eq!(lifting, format!("{plain} This also lifts the block on it."));

    let help = knock_help(&who, &record, true);
    assert!(help.contains(&lifting), "{help}");
    assert!(help.contains("Intro: \"let me in\""), "{help}");
    let help = knock_help(&who, &record, false);
    assert!(help.contains(&plain), "{help}");
    assert!(!help.contains("lifts the block"), "{help}");
    assert!(!help.to_lowercase().contains("knock"), "{help}");
}

/// The whole `.mesh access requests` text for two cached knocks and one identity's dropped knocks.
#[test]
fn knocks_table_snapshot() {
    let now = fixed_now();
    let records = vec![
        KnockRecord {
            identity_hash: "0c1d2e3f".repeat(4),
            destination_hash: "5e6f7a8b".repeat(4),
            ..knock(Some("bob"), Some("hello from bob"), "2026-09-21T14:11:20Z")
        },
        KnockRecord {
            identity_hash: "9a8b7c6d".repeat(4),
            destination_hash: "1e2f3a4b".repeat(4),
            ..knock(Some("carol"), None, "2026-09-21T14:03:20Z")
        },
    ];
    let dropped = vec![DroppedKnocks {
        identity_hash: "0c1d2e3f".repeat(4),
        count: 2,
        next_token_in: Duration::from_secs(6 * 60),
    }];
    assert_eq!(
        render_knocks(&Namer::default(), &records, now, &dropped).plain(),
        KNOCKS_SNAPSHOT
    );
}

#[test]
fn knock_listing_shows_label_identity_age_and_intro() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_790_000_120);
    assert!(
        render_knocks(&Namer::default(), &[], now, &[])
            .plain()
            .starts_with("No requests to be trusted")
    );
    let records = vec![
        knock(Some("Bea"), Some("hello there"), "2026-09-21T14:13:20Z"),
        knock(None, None, "not a time"),
    ];
    let text = render_knocks(&Namer::default(), &records, now, &[]).plain();
    assert_eq!(
        table_header(&text),
        ["who", "name", "age", "intro", "user", "session"],
        "{text}"
    );
    let rows = table_rows(&text);
    assert_eq!(rows.len(), 2, "{text}");
    assert_eq!(rows[0][0], "efefefef / 12121212", "{text}");
    assert_eq!(rows[0][1], "Bea", "{text}");
    assert_eq!(rows[0][2], "2m ago", "{text}");
    assert_eq!(rows[0][3], "hello there", "{text}");
    assert_eq!(rows[0][4], "ef".repeat(4), "{text}");
    assert_eq!(rows[0][5], "12".repeat(4), "{text}");
    assert_eq!(rows[1][1], "(no name)", "{text}");
    assert_eq!(rows[1][2], "unknown", "{text}");
    assert_eq!(rows[1][3], "(no intro)", "{text}");
    assert_eq!(
        table_footer(&text),
        [
            "2 requests. Names and intros are those sessions' own text; .mesh access trust session <who> trusts one."
        ],
        "{text}"
    );
}

/// The drop lines follow the footer, one per identity, with the window taken from the
/// refill interval and the wait rounded up to whole minutes; a token already back
/// says so instead of naming a wait. A count at the gate's cap reads `N+`. An identity
/// with a cached knock is served by trusting its newest one; the line names that
/// destination in full, and says when none of its knocks is on file.
#[test]
fn knock_listing_appends_the_rate_limit_drops_per_identity() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_790_000_120);
    let newest = knock(Some("Bea"), Some("hello there"), "2026-09-21T14:13:20Z");
    let mut older = knock(Some("Bea"), None, "2026-09-21T14:03:20Z");
    older.destination_hash = "34".repeat(16);
    let records = vec![newest, older];
    let dropped = vec![
        DroppedKnocks {
            identity_hash: "ab".repeat(16),
            count: 2,
            next_token_in: Duration::from_secs(6 * 60),
        },
        DroppedKnocks {
            identity_hash: "cd".repeat(16),
            count: 1,
            next_token_in: Duration::from_secs(5 * 60 + 1),
        },
        DroppedKnocks {
            identity_hash: "ef".repeat(16),
            count: KNOCK_DROPS_REMEMBERED,
            next_token_in: Duration::ZERO,
        },
    ];
    let text = render_knocks(&Namer::default(), &records, now, &dropped).plain();
    assert_eq!(table_rows(&text).len(), 2, "{text}");
    let footer = table_footer(&text);
    assert_eq!(footer.len(), 4, "{text}");
    assert_eq!(
        footer[0],
        "2 requests. Names and intros are those sessions' own text; .mesh access trust session <who> trusts one.",
        "{text}"
    );
    assert_eq!(
        footer[1],
        "2 request(s) from abababab dropped in the last 10 min (rate limit; next accepted in 6m); none of their requests is on file"
    );
    assert_eq!(
        footer[2],
        "1 request(s) from cdcdcdcd dropped in the last 10 min (rate limit; next accepted in 6m); none of their requests is on file",
        "a second over five minutes rounds up"
    );
    assert_eq!(
        footer[3],
        format!(
            "{KNOCK_DROPS_REMEMBERED}+ request(s) from efefefef dropped in the last 10 min (rate limit; the next one is accepted now); their earlier requests are listed above, .mesh access trust session {} on one of them trusts it",
            "12".repeat(16)
        )
    );
}

/// An identity whose every knock was dropped has nothing in the cache, so the empty
/// sentence still opens the output and its drop line follows.
#[test]
fn knock_listing_shows_drops_under_the_empty_cache_sentence() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_790_000_120);
    let dropped = vec![DroppedKnocks {
        identity_hash: "ab".repeat(16),
        count: 2,
        next_token_in: Duration::from_secs(30),
    }];
    assert_eq!(
        render_knocks(&Namer::default(), &[], now, &dropped).plain(),
        "No requests to be trusted. A session that asks you to trust it appears here.\n2 request(s) from abababab dropped in the last 10 min (rate limit; next accepted in 1m); none of their requests is on file"
    );
}

fn standing(
    identity: Option<&str>,
    destination: &str,
    last_seen: Option<SystemTime>,
) -> SessionStanding {
    SessionStanding {
        identity: identity.map(str::to_string),
        destination: destination.to_string(),
        last_seen,
        trusted: false,
        own_grant: false,
        blocked: false,
        user_blocked: false,
    }
}

fn stranger(identity: &str) -> UserStanding {
    UserStanding {
        identity: identity.to_string(),
        trusted_all: false,
        blocked: false,
    }
}

/// Each session reads `<user> / <session> (<short session address>)` and when it was
/// seen, newest first, one with no peer row last; your own sessions are never offered.
/// A session with no name reads as its address once.
#[test]
fn session_choices_label_the_sessions_newest_first_without_yours() {
    let now = fixed_now();
    let coworker_session = "1a2b3c4d".repeat(4);
    let sessions = [
        standing(
            Some(&"9f8e7d6c".repeat(4)),
            &coworker_session,
            Some(now - Duration::from_secs(120)),
        ),
        standing(None, &"56".repeat(16), None),
        standing(
            Some(&"34".repeat(16)),
            &"12".repeat(16),
            Some(now - Duration::from_secs(5)),
        ),
        standing(Some(&"8b9c0d1e".repeat(4)), &"78".repeat(16), Some(now)),
        standing(None, &"6a7b8c9d".repeat(4), Some(now)),
    ];
    assert_eq!(
        session_choices(&snapshot_namer(), &sessions, |_| true, now),
        [
            (
                "34343434 / 12121212, seen 5s ago".to_string(),
                "12".repeat(16)
            ),
            (
                "Coworker A / review (1a2b3c4d), seen 2m ago".to_string(),
                coworker_session
            ),
            (
                "unnamed / 56565656, not seen this run".to_string(),
                "56".repeat(16)
            ),
        ]
    );
}

/// The short address follows a named session and is not repeated after a nameless one,
/// and two nameless sessions that share it still each carry their full address.
#[test]
fn session_choices_show_the_short_address_once() {
    let now = fixed_now();
    let seen = Some(now - Duration::from_secs(60));
    let named = "1a2b3c4d".repeat(4);
    let nameless = "5aed39bf".repeat(4);
    let first_twin = format!("{}{}", "ab".repeat(4), "01".repeat(12));
    let second_twin = format!("{}{}", "ab".repeat(4), "02".repeat(12));
    let coworker = "9f8e7d6c".repeat(4);
    let stranger = "ad4dd0f0".repeat(4);
    let sessions = [
        standing(Some(&coworker), &named, seen),
        standing(Some(&stranger), &nameless, seen),
        standing(Some(&stranger), &first_twin, seen),
        standing(Some(&stranger), &second_twin, seen),
    ];
    assert_eq!(
        session_choices(&snapshot_namer(), &sessions, |_| true, now),
        [
            (
                "Coworker A / review (1a2b3c4d), seen 1m ago".to_string(),
                named
            ),
            ("ad4dd0f0 / 5aed39bf, seen 1m ago".to_string(), nameless),
            (
                format!("ad4dd0f0 / abababab, seen 1m ago {first_twin}"),
                first_twin.clone()
            ),
            (
                format!("ad4dd0f0 / abababab, seen 1m ago {second_twin}"),
                second_twin.clone()
            ),
        ]
    );
}

/// Users read `<user> (<short user ID>)` in label order; you are never offered.
#[test]
fn user_choices_label_the_users_in_order_without_you() {
    let users = [
        stranger(&"9f8e7d6c".repeat(4)),
        stranger(&"8b9c0d1e".repeat(4)),
        stranger(&"4a5b6c7d".repeat(4)),
    ];
    assert_eq!(
        user_choices(&snapshot_namer(), &users, |_| true),
        [
            ("Bob (4a5b6c7d)".to_string(), "4a5b6c7d".repeat(4)),
            ("Coworker A (9f8e7d6c)".to_string(), "9f8e7d6c".repeat(4)),
        ]
    );
}

/// Two choices that would read alike each carry their full hash, so the pick maps back.
#[test]
fn choices_that_read_alike_carry_their_full_hash() {
    let first = format!("{}{}", "ab".repeat(4), "01".repeat(12));
    let second = format!("{}{}", "ab".repeat(4), "02".repeat(12));
    let users = [
        stranger(&first),
        stranger(&second),
        stranger(&"cd".repeat(16)),
    ];
    assert_eq!(
        user_choices(&Namer::default(), &users, |_| true),
        [
            (format!("abababab (abababab) {first}"), first.clone()),
            (format!("abababab (abababab) {second}"), second.clone()),
            ("cdcdcdcd (cdcdcdcd)".to_string(), "cd".repeat(16)),
        ]
    );
}

/// Each verb offers the sessions and users it can act on: trust the ones not trusted
/// yet, revoke the granted ones, block the ones not blocked, unblock the blocked ones,
/// forget any user, and ask a seen session that neither it nor its user is blocked.
#[test]
fn each_verb_offers_what_it_can_act_on() {
    let now = fixed_now();
    let seen = Some(now - Duration::from_secs(60));
    let session =
        |hex: &str, last_seen| standing(Some(&"0f".repeat(16)), &hex.repeat(16), last_seen);
    let sessions = [
        session("11", seen),
        SessionStanding {
            trusted: true,
            ..session("22", seen)
        },
        SessionStanding {
            trusted: true,
            own_grant: true,
            ..session("33", seen)
        },
        SessionStanding {
            trusted: true,
            own_grant: true,
            ..session("44", None)
        },
        SessionStanding {
            blocked: true,
            ..session("55", seen)
        },
        SessionStanding {
            blocked: true,
            ..session("66", None)
        },
        SessionStanding {
            user_blocked: true,
            ..session("77", seen)
        },
        session("88", None),
    ];
    let offered_sessions = |offered: fn(&SessionStanding) -> bool| -> Vec<String> {
        session_choices(&Namer::default(), &sessions, offered, now)
            .into_iter()
            .map(|(_, hash)| hash[..2].to_string())
            .collect()
    };
    assert_eq!(offered_sessions(TRUST_PICK.sessions), ["11", "55", "77"]);
    assert_eq!(offered_sessions(REVOKE_PICK.sessions), ["33", "44"]);
    assert_eq!(
        offered_sessions(BLOCK_PICK.sessions),
        ["11", "22", "33", "77"]
    );
    assert_eq!(offered_sessions(UNBLOCK_PICK.sessions), ["55", "66"]);
    assert!(offered_sessions(FORGET_PICK.sessions).is_empty());
    assert_eq!(offered_sessions(askable), ["11", "22", "33"]);

    let users = [
        stranger(&"a1".repeat(16)),
        UserStanding {
            trusted_all: true,
            ..stranger(&"b2".repeat(16))
        },
        UserStanding {
            blocked: true,
            ..stranger(&"c3".repeat(16))
        },
    ];
    let offered_users = |offered: fn(&UserStanding) -> bool| -> Vec<String> {
        user_choices(&Namer::default(), &users, offered)
            .into_iter()
            .map(|(_, hash)| hash[..2].to_string())
            .collect()
    };
    assert_eq!(offered_users(TRUST_PICK.users), ["a1", "c3"]);
    assert_eq!(offered_users(REVOKE_PICK.users), ["b2"]);
    assert_eq!(offered_users(BLOCK_PICK.users), ["a1", "b2"]);
    assert_eq!(offered_users(UNBLOCK_PICK.users), ["c3"]);
    assert_eq!(offered_users(FORGET_PICK.users), ["a1", "b2", "c3"]);

    assert_eq!(FORGET_PICK.only, Some(Reach::User));
    for pick in [&TRUST_PICK, &REVOKE_PICK, &BLOCK_PICK, &UNBLOCK_PICK] {
        assert_eq!(pick.only, None, "{}", pick.verb);
    }
}

/// Send, request and fetch offer a session only when it is seen and trusted and neither
/// it nor its user is blocked, and never one of yours however it stands.
#[test]
fn contact_verbs_offer_seen_trusted_unblocked_sessions_but_never_yours() {
    let now = fixed_now();
    let seen = Some(now - Duration::from_secs(60));
    let trusted = |identity: &str, destination: &str, last_seen| SessionStanding {
        trusted: true,
        ..standing(Some(identity), destination, last_seen)
    };
    let other = "0f".repeat(16);
    let sessions = [
        trusted(&other, &"11".repeat(16), seen),
        trusted(&other, &"22".repeat(16), None),
        standing(Some(&other), &"33".repeat(16), seen),
        SessionStanding {
            blocked: true,
            ..trusted(&other, &"44".repeat(16), seen)
        },
        SessionStanding {
            user_blocked: true,
            ..trusted(&other, &"55".repeat(16), seen)
        },
        trusted(&"8b9c0d1e".repeat(4), &"66".repeat(16), seen),
        trusted(&other, &"6a7b8c9d".repeat(4), seen),
    ];
    let offered: Vec<String> = session_choices(&snapshot_namer(), &sessions, contactable, now)
        .into_iter()
        .map(|(_, hash)| hash)
        .collect();
    assert_eq!(offered, ["11".repeat(16)]);
}
