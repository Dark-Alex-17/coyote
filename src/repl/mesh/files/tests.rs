use super::*;
use crate::mesh::pending::{CorrelationKind, PENDING_RECORD_VERSION, PendingRecord};
use crate::repl::mesh::tests::{table_footer, table_rows};
use std::path::PathBuf;
use std::time::Duration;

/// The request's question names the session `<user> / <session>`, as the trust
/// confirmation does, with the paths in the order typed.
#[test]
fn the_request_question_names_the_user_and_session() {
    let valid = validate_access(
        "id",
        vec!["docs/a.md".to_string(), "docs/b.md".to_string()],
        "",
    )
    .unwrap();
    let who = Who {
        user: "Ann".to_string(),
        session: "laptop".to_string(),
    };
    assert_eq!(
        request_question(&who, &valid),
        "Ask Ann / laptop for 2 path(s): docs/a.md, docs/b.md?"
    );
}

mod request_outcome {
    use super::*;
    use crate::mesh::message::Departure;

    const ID: &str = "0123456789abcdef0123456789abcdef";
    const DEST: &str = "fedcba9876543210fedcba9876543210";
    const WHO: &str = "Carol / 6b80e7ab";

    fn line(status: AccessOutcome, via: PeerVia, paths: &[&str], prefix: CommandPrefix) -> String {
        let outcome = AccessRequestOutcome {
            id: ID.to_string(),
            status,
            via,
            departed: None,
        };
        let paths: Vec<String> = paths.iter().map(|path| path.to_string()).collect();
        request_outcome_line(&outcome, DEST, WHO, &paths, prefix)
    }

    #[test]
    fn a_pending_request_says_where_it_waits_and_where_the_decision_shows() {
        assert_eq!(
            line(
                AccessOutcome::Pending,
                PeerVia::Direct,
                &["docs/a.md"],
                CommandPrefix::Dot
            ),
            "request 01234567 to Carol / 6b80e7ab: pending (the decision arrives as an idle line; .mesh messaging inbox lists it)"
        );
        assert_eq!(
            line(
                AccessOutcome::Pending,
                PeerVia::StoreAndForward,
                &["docs/a.md"],
                CommandPrefix::Dot
            ),
            "request 01234567 to Carol / 6b80e7ab: pending; no answer over the connection, so a mailbox server holds it until fedcba98 fetches it (the decision arrives as an idle line; .mesh messaging inbox lists it)"
        );
    }

    /// A request held for a peer that had gone says how it went and who gets it, in
    /// place of the plain fallback wording.
    #[test]
    fn a_request_held_for_a_departed_peer_says_it_left_and_who_gets_it() {
        let now = SystemTime::now();
        let held = |departed| AccessRequestOutcome {
            id: ID.to_string(),
            status: AccessOutcome::Pending,
            via: PeerVia::StoreAndForward,
            departed: Some(departed),
        };
        assert_eq!(
            request_outcome_line(
                &held(Departure::Left(now - Duration::from_secs(2 * 3600))),
                DEST,
                WHO,
                &["docs/a.md".to_string()],
                CommandPrefix::Dot
            ),
            "request 01234567 to Carol / 6b80e7ab: pending; fedcba98 left 2h ago; held at the mailbox server, delivered to any of fedcba98's sessions when one syncs (the decision arrives as an idle line; .mesh messaging inbox lists it)"
        );
        assert_eq!(
            request_outcome_line(
                &held(Departure::NoRoute {
                    last_seen: now - Duration::from_secs(3 * 60)
                }),
                DEST,
                WHO,
                &["docs/a.md".to_string()],
                CommandPrefix::Slash
            ),
            "request 01234567 to Carol / 6b80e7ab: pending; fedcba98 has no route (its last connection failed and it has not been seen since, and a relay that restarted cannot reach it until it is seen again; last seen 3m ago); held at the mailbox server, delivered to any of fedcba98's sessions when one syncs (the decision arrives as an idle line; /mesh messaging inbox lists it)"
        );
    }

    /// `.mesh messaging send` names the peer as it goes by here, quoted, when the message is
    /// held for a peer that had gone, and keeps the plain line otherwise.
    #[test]
    fn a_message_held_for_a_departed_peer_names_it_twice_quoted() {
        let now = SystemTime::now();
        let sent = |via, departed| SendOutcome {
            id: ID.to_string(),
            via,
            departed,
        };
        let left = sent(
            PeerVia::StoreAndForward,
            Some(Departure::Left(now - Duration::from_secs(2 * 3600))),
        );
        let line = sent_line(&left, DEST, ".bob / review", ".bob", now);
        assert_eq!(
            line.plain(),
            "Sent 01234567 to .bob / review (fedcba98): .bob / review left 2h ago; held at the mailbox server, delivered to any of .bob's sessions when one syncs. .mesh people list shows when it is seen again."
        );
        assert_eq!(
            line.render(CommandPrefix::Slash),
            "Sent 01234567 to .bob / review (fedcba98): .bob / review left 2h ago; held at the mailbox server, delivered to any of .bob's sessions when one syncs. /mesh people list shows when it is seen again.",
            "the name is quoted as it stands under any prefix; the hint follows it"
        );
        assert_eq!(
            sent_line(
                &sent(PeerVia::StoreAndForward, None),
                DEST,
                "bob / review",
                "bob",
                now
            )
            .plain(),
            "Sent 01234567 to bob / review (fedcba98, through a mailbox server)."
        );
        assert_eq!(
            sent_line(
                &sent(PeerVia::Direct, None),
                DEST,
                "bob / review",
                "bob",
                now
            )
            .plain(),
            "Sent 01234567 to bob / review (fedcba98, via direct)."
        );
    }

    /// The plain `.mesh messaging send` line names the session before its short hash,
    /// the name quoted as it stands under any prefix.
    #[test]
    fn a_sent_message_names_the_session_before_the_hash() {
        let line = sent_line(
            &SendOutcome {
                id: ID.to_string(),
                via: PeerVia::Direct,
                departed: None,
            },
            DEST,
            ".bob / .review",
            ".bob",
            SystemTime::now(),
        );
        let expected = "Sent 01234567 to .bob / .review (fedcba98, via direct).";
        assert_eq!(line.plain(), expected);
        assert_eq!(line.render(CommandPrefix::Slash), expected);
    }

    /// An open question whose peer said it left reads `session left <age>` beside its
    /// state in `.mesh messaging sent`; a row without the mark has no such note.
    #[test]
    fn an_open_question_to_a_peer_that_left_says_so_in_pending() {
        let now = SystemTime::now();
        let record = PendingRecord {
            version: PENDING_RECORD_VERSION,
            id: ID.to_string(),
            peer_destination: DEST.to_string(),
            peer_identity: DEST.to_string(),
            thread: ID.to_string(),
            question: "still there?".to_string(),
            sent_at: Rfc3339::at(now - Duration::from_secs(2 * 86_400)),
            timeout_at: Rfc3339::at(now),
            state: PendingState::Open,
            reply: None,
            kind: CorrelationKind::Ask,
            profile: None,
            sent_by: SentBy::Human,
        };
        let left = Some(now - Duration::from_secs(3600));
        let row = QuestionRow::outbound(&record, "bob".to_string()).waiting_on(&record, left);
        let pending = render_pending_lists(std::slice::from_ref(&row), &[], &[], now, 120, false);
        assert!(
            pending.plain().contains(
                "  1. -> bob (fedcba98) 2d ago . open . session left 1h ago . id 01234567"
            ),
            "{pending}"
        );
        let answered = PendingRecord {
            state: PendingState::Answered,
            ..record.clone()
        };
        let row = QuestionRow::outbound(&answered, "bob".to_string()).waiting_on(&answered, left);
        let pending = render_pending_lists(std::slice::from_ref(&row), &[], &[], now, 120, false);
        assert!(
            !pending.plain().contains("session left"),
            "an answered question waits on no one: {pending}"
        );
    }

    /// A grant names the fetch for the first path and counts the rest, whether or
    /// not its expiry is a time this node can read.
    #[test]
    fn a_grant_names_the_fetch_for_the_first_path_and_counts_the_rest() {
        let expires = 1_790_000_900.0;
        let until = rfc3339_utc(SystemTime::UNIX_EPOCH + Duration::from_secs(1_790_000_900));
        let granted = AccessOutcome::Granted { expires };
        assert_eq!(
            line(
                granted.clone(),
                PeerVia::Direct,
                &["docs/a.md"],
                CommandPrefix::Dot
            ),
            format!(
                "request 01234567 to Carol / 6b80e7ab: granted until {until}: .mesh files fetch fedcba98 docs/a.md"
            )
        );
        assert_eq!(
            line(
                granted,
                PeerVia::Direct,
                &["docs/a.md", "docs/b.md", "src/c.rs"],
                CommandPrefix::Dot
            ),
            format!(
                "request 01234567 to Carol / 6b80e7ab: granted until {until}: .mesh files fetch fedcba98 docs/a.md, then the same for the other 2 path(s)."
            )
        );
        for unreadable in [f64::NAN, -1.0, f64::INFINITY] {
            assert_eq!(
                line(
                    AccessOutcome::Granted {
                        expires: unreadable
                    },
                    PeerVia::Direct,
                    &["docs/a.md", "docs/b.md"],
                    CommandPrefix::Dot
                ),
                "request 01234567 to Carol / 6b80e7ab: granted, until a time you cannot read: .mesh files fetch fedcba98 docs/a.md, then the same for the other 1 path(s).",
                "{unreadable}"
            );
        }
    }

    /// Under slash the hints read `/mesh` while a path spelled like a command stays
    /// as the peer granted it.
    #[test]
    fn the_hints_follow_the_prefix_and_the_path_stays_as_granted() {
        assert_eq!(
            line(
                AccessOutcome::Granted { expires: f64::NAN },
                PeerVia::Direct,
                &[".vault"],
                CommandPrefix::Slash
            ),
            "request 01234567 to Carol / 6b80e7ab: granted, until a time you cannot read: /mesh files fetch fedcba98 .vault"
        );
        assert_eq!(
            line(
                AccessOutcome::Pending,
                PeerVia::Direct,
                &[".vault"],
                CommandPrefix::Slash
            ),
            "request 01234567 to Carol / 6b80e7ab: pending (the decision arrives as an idle line; /mesh messaging inbox lists it)"
        );
    }

    #[test]
    fn a_refusal_says_what_to_wait_for() {
        assert_eq!(
            line(
                AccessOutcome::Refused(AccessRefusal::Duplicate),
                PeerVia::Direct,
                &["docs/a.md"],
                CommandPrefix::Dot
            ),
            "request 01234567 to Carol / 6b80e7ab: refused: this request is already waiting with fedcba98; wait for its decision (it arrives as an idle line)."
        );
        assert_eq!(
            line(
                AccessOutcome::Refused(AccessRefusal::TooManyPending),
                PeerVia::Direct,
                &["docs/a.md"],
                CommandPrefix::Dot
            ),
            "request 01234567 to Carol / 6b80e7ab: refused: fedcba98 holds as many of your requests as it allows; wait for a decision on one, then ask again."
        );
    }
}

/// Share rules and files under a temp config dir and share root; the rendered text
/// is compared with the two directories written as `<config_dir>` and `<root>`.
struct ShareSnapshot {
    _tmp: crate::mesh::test_support::TempDir,
    config_dir: PathBuf,
    root: PathBuf,
}

impl ShareSnapshot {
    fn new(tag: &str, global_yaml: &str, files: &[&str]) -> Self {
        let tmp = crate::mesh::test_support::TempDir::new(tag);
        let config_dir = tmp.path.join("config");
        let root = tmp.path.join("root");
        for relative in files {
            let path = root.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, relative).unwrap();
        }
        let global = crate::mesh::mesh_config_dir(&config_dir).join("shares.yaml");
        fs::create_dir_all(global.parent().unwrap()).unwrap();
        fs::write(&global, global_yaml).unwrap();
        Self {
            _tmp: tmp,
            config_dir,
            root,
        }
    }

    fn set(&self) -> ShareSet {
        ShareSet::load(ShareLocations::with_dir_names(
            &self.config_dir,
            &self.root,
            vec![crate::config::WORKSPACE_COYOTE_DIR_NAME.to_string()],
        ))
    }

    /// Swaps the fixture's paths for placeholders. The two share files are swapped
    /// whole, before their parent directories, so the heading reads the same on a
    /// platform whose separator is not `/`.
    fn placeholders(&self, text: &str) -> String {
        let global = crate::mesh::mesh_config_dir(&self.config_dir).join("shares.yaml");
        let workspace = self
            .root
            .join(crate::config::WORKSPACE_COYOTE_DIR_NAME)
            .join("mesh-shares.yaml");
        text.replace(
            &global.display().to_string(),
            "<config_dir>/mesh/shares.yaml",
        )
        .replace(
            &workspace.display().to_string(),
            "<root>/.coyote/mesh-shares.yaml",
        )
        .replace(&self.config_dir.display().to_string(), "<config_dir>")
        .replace(&self.root.display().to_string(), "<root>")
    }
}

/// The whole `.mesh files list` text for an allow of each scope, a deny and an override, all
/// in the global file, with no workspace file.
#[test]
fn shares_table_snapshot() {
    let fx = ShareSnapshot::new(
        "repl-mesh-shares-snapshot",
        &format!(
            "version: 1\nallow:\n- pattern: docs/**\n- pattern: src/lib.rs\n  peer: {}\ndeny:\n- pattern: src/vault/*\noverride:\n- path: config/.env.example\n",
            "1a2b3c4d".repeat(4)
        ),
        &[],
    );
    let identity = "9f8e7d6c".repeat(4);
    let destination = "1a2b3c4d".repeat(4);
    let peer = PeerRef {
        identity: &identity,
        destination: &destination,
    };
    let text = render_share_rules(
        &fx.set(),
        &peer,
        None,
        &Namer::default(),
        &|_: &str| None,
        CommandPrefix::Dot,
    );
    assert_eq!(fx.placeholders(&text), SHARES_SNAPSHOT);
}

/// An allow scoped to a user or one of their sessions names them as every other line
/// does, `only Bob` and `only Maki / m`; one scoped to a hash nobody is named by keeps
/// the short hash.
#[test]
fn a_scoped_allow_names_its_user_or_session_and_keeps_the_hash_of_an_unnamed_one() {
    use crate::mesh::people::{People, PersonEntry, SessionNames};
    let bob = "b0".repeat(16);
    let maki = "4a".repeat(16);
    let maki_m = "51".repeat(16);
    let unnamed = "e7".repeat(16);
    let fx = ShareSnapshot::new(
        "repl-mesh-shares-named-peers",
        &format!(
            "version: 1\nallow:\n- pattern: a.md\n  peer: {bob}\n- pattern: b.md\n  peer: {maki_m}\n- pattern: c.md\n  peer: {unnamed}\n"
        ),
        &[],
    );
    let mut entries = BTreeMap::new();
    entries.insert(
        bob.clone(),
        PersonEntry {
            alias: Some("Bob".to_string()),
            ..PersonEntry::default()
        },
    );
    entries.insert(
        maki.clone(),
        PersonEntry {
            alias: Some("Maki".to_string()),
            sessions: BTreeMap::from([(
                maki_m.clone(),
                SessionNames {
                    alias: Some("m".to_string()),
                    ..SessionNames::default()
                },
            )]),
            ..PersonEntry::default()
        },
    );
    let namer = Namer::new(People::new(&entries, &[]), None, Default::default());

    let text = render_share_rules(
        &fx.set(),
        &PeerRef::unscoped(),
        None,
        &namer,
        &|_: &str| None,
        CommandPrefix::Dot,
    );

    assert!(text.contains("only Bob "), "{text}");
    assert!(text.contains("only Maki / m "), "{text}");
    assert!(
        text.contains(&format!("only {} ", short(&unnamed))),
        "{text}"
    );
}

/// A rule scoped to a session nobody named, heard under a named user, reads as that
/// user's session; one heard under an unnamed user keeps the short hash.
#[test]
fn a_scoped_allow_for_an_unnamed_session_of_a_named_user_names_the_user() {
    use crate::mesh::people::{People, PersonEntry};
    let bob = "b0".repeat(16);
    let bob_session = "5b".repeat(16);
    let stranger = "e7".repeat(16);
    let stranger_session = "e8".repeat(16);
    let fx = ShareSnapshot::new(
        "repl-mesh-shares-heard-session",
        &format!(
            "version: 1\nallow:\n- pattern: a.md\n  peer: {bob_session}\n- pattern: b.md\n  peer: {stranger_session}\n"
        ),
        &[],
    );
    let entries = BTreeMap::from([(
        bob.clone(),
        PersonEntry {
            alias: Some("Bob".to_string()),
            ..PersonEntry::default()
        },
    )]);
    let namer = Namer::new(People::new(&entries, &[]), None, Default::default());
    let heard = |hash: &str| match hash {
        hash if hash == bob_session => Some(bob.clone()),
        hash if hash == stranger_session => Some(stranger.clone()),
        _ => None,
    };

    let text = render_share_rules(
        &fx.set(),
        &PeerRef::unscoped(),
        None,
        &namer,
        &heard,
        CommandPrefix::Dot,
    );

    assert!(
        text.contains(&format!("only Bob / {} ", short(&bob_session))),
        "{text}"
    );
    assert!(
        text.contains(&format!("only {} ", short(&stranger_session))),
        "{text}"
    );
}

const SHARES_SNAPSHOT: &str = r#"Share rules (global <config_dir>/mesh/shares.yaml; workspace <root>/.coyote/mesh-shares.yaml (absent)):
┌──────────┬─────────────────────┬────────┬───────────────────────────────────────┐
│ kind     ┆ pattern             ┆ layer  ┆ note                                  │
╞══════════╪═════════════════════╪════════╪═══════════════════════════════════════╡
│ allow    ┆ docs/**             ┆ global ┆ every trusted session                 │
├╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌┤
│ allow    ┆ src/lib.rs          ┆ global ┆ only 1a2b3c4d                         │
├╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌┤
│ deny     ┆ src/vault/*         ┆ global ┆                                       │
├╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌┤
│ override ┆ config/.env.example ┆ global ┆ lifts the built-in deny for this file │
└──────────┴─────────────────────┴────────┴───────────────────────────────────────┘"#;

/// The whole `.mesh files list --effective` text for a shared file, one under the built-in
/// deny and one the user denied.
#[test]
fn effective_shares_table_snapshot() {
    let fx = ShareSnapshot::new(
        "repl-mesh-effective-snapshot",
        "version: 1\nallow:\n- pattern: docs/**\n- pattern: src/vault/*\ndeny:\n- pattern: src/vault/keys.yaml\n",
        &["docs/guide.md", "docs/.env.local", "src/vault/keys.yaml"],
    );
    let identity = "9f8e7d6c".repeat(4);
    let destination = "1a2b3c4d".repeat(4);
    let peer = PeerRef {
        identity: &identity,
        destination: &destination,
    };
    let text = render_effective_shares(
        &fx.set(),
        &peer,
        "every trusted session",
        &fx.root,
        Some(false),
        false,
        DEFAULT_LIST_WALK_BOUND,
    );
    assert_eq!(fx.placeholders(&text), EFFECTIVE_SHARES_SNAPSHOT);
}

const EFFECTIVE_SHARES_SNAPSHOT: &str = r#"Files every trusted session can fetch from <root>:
┌─────────────────────┬───────────────┐
│ path                ┆ verdict       │
╞═════════════════════╪═══════════════╡
│ docs/.env.local     ┆ built-in deny │
├╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌┤
│ docs/guide.md       ┆ shared        │
├╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌┤
│ src/vault/keys.yaml ┆ denied        │
└─────────────────────┴───────────────┘"#;

#[test]
fn a_quoted_pattern_reads_back_whole_and_one_the_parser_cannot_read_is_not_spelled() {
    for pattern in ["docs/**", "my notes/*.md", " padded *.md "] {
        let quoted = quoted_pattern(pattern).expect("the parser reads it");
        let args = parse_mutation_args(&format!("{quoted} --global"), "files", "unshare").unwrap();
        assert_eq!(args.positional, [pattern]);
        assert!(args.global, "{quoted}");
    }
    for pattern in ["say \"hi\" there/*", "--global"] {
        assert_eq!(quoted_pattern(pattern), None, "{pattern}");
    }
}

mod effective_all_snapshot {
    use super::*;

    fn render_all(fx: &ShareSnapshot, walk_bound: usize) -> String {
        render_effective_shares(
            &fx.set(),
            &PeerRef::unscoped(),
            "every trusted session",
            &fx.root,
            Some(false),
            true,
            walk_bound,
        )
    }

    /// The whole `.mesh files list --effective --all` text with no allow rule: a secret
    /// name, a file under `.git` and a plain source file, each with its verdict.
    #[test]
    fn effective_shares_all_table_snapshot() {
        let fx = ShareSnapshot::new(
            "repl-mesh-effective-all-snapshot",
            "version: 1\n",
            &[".env", ".git/config", "src/main.rs"],
        );
        let text = render_all(&fx, DEFAULT_LIST_WALK_BOUND);
        assert_eq!(fx.placeholders(&text), EFFECTIVE_SHARES_ALL_SNAPSHOT);
    }

    const EFFECTIVE_SHARES_ALL_SNAPSHOT: &str = r#"Every file under <root> and what it is to every trusted session:
┌─────────────┬───────────────┐
│ path        ┆ verdict       │
╞═════════════╪═══════════════╡
│ .env        ┆ built-in deny │
├╌╌╌╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌┤
│ .git/config ┆ protected     │
├╌╌╌╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌┤
│ src/main.rs ┆ not allowed   │
└─────────────┴───────────────┘
`.mesh files help` says what the verdicts mean."#;

    /// A walk that stops at its bound past the row cap can only say how many more
    /// it saw, so the count reads `at least` and the bound line follows it. The bound
    /// counts the root and every file it visits.
    #[test]
    fn a_walk_cut_by_its_bound_past_the_row_cap_says_at_least() {
        let files: Vec<String> = (0..ALL_LIST_ROWS + 10)
            .map(|i| format!("f{i:04}.md"))
            .collect();
        let names: Vec<&str> = files.iter().map(String::as_str).collect();
        let fx = ShareSnapshot::new("repl-mesh-effective-all-bound", "version: 1\n", &names);
        let walk_bound = ALL_LIST_ROWS + 5;
        let seen = walk_bound - 1;

        let text = render_all(&fx, walk_bound);

        assert_eq!(table_rows(&text).len(), ALL_LIST_ROWS, "{text}");
        let footer = table_footer(&text);
        assert_eq!(
            footer[..],
            [
                format!(
                    "... and at least {} more rows not shown (--all stops at {ALL_LIST_ROWS} rows); drop --all to see only the files an allow rule names.",
                    seen - ALL_LIST_ROWS
                ),
                "The walk stopped at its bound, so files may be missing.".to_string(),
                "`.mesh files help` says what the verdicts mean.".to_string(),
            ],
            "{footer:?}"
        );
    }
}

#[cfg(test)]
mod fetch_path_refusal_tests {
    use super::verb_error_text::shown_as;
    use super::*;

    /// Each refusal for the path `.vault/key` from the session `Ann / laptop (1a2b3c4d)`,
    /// with its dot text.
    fn refusals() -> Vec<(anyhow::Error, String)> {
        let (named, peer, path) = ("Ann / laptop (1a2b3c4d)", "1a2b3c4d", ".vault/key");
        let mut cases = vec![
            (
                invalid_path_refusal(peer, path, "dot_segment"),
                "`.vault/key` is not a path the mesh carries (rule `dot_segment`); pass the path exactly as `.mesh files list 1a2b3c4d` or mesh__list shows it.".to_string(),
            ),
            (
                too_large_refusal(named, path, 1024),
                "Ann / laptop (1a2b3c4d) serves files of at most 1024 bytes and `.vault/key` is larger. Ask the user of Ann / laptop (1a2b3c4d) for a smaller copy, or for the file another way.".to_string(),
            ),
            (
                fetch_link_dropped_failure(named, "laptop", path, path),
                "The transfer of `.vault/key` from Ann / laptop (1a2b3c4d) stopped partway: the connection to that session dropped. Nothing was kept; run .mesh files fetch laptop .vault/key again once .mesh people list shows it reachable.".to_string(),
            ),
        ];
        for err in [
            FileShareError::Malformed("sha256"),
            FileShareError::Corrupt,
            FileShareError::UnknownStatus,
        ] {
            let fault = err.to_string();
            cases.push((
                undelivered_refusal(named, peer, path, path, &err),
                format!(
                    "Ann / laptop (1a2b3c4d) did not deliver `.vault/key`: {fault}. Try `.mesh files fetch 1a2b3c4d .vault/key` again; if it repeats, that session may run a different Coyote."
                ),
            ));
        }
        cases
    }

    #[test]
    fn under_dot_each_fetch_refusal_reads_as_it_did() {
        for (err, dot) in refusals() {
            assert_eq!(
                shown_as(err, None, CommandPrefix::Dot),
                format!("Error: {dot}")
            );
        }
    }

    #[test]
    fn under_slash_each_fetch_refusal_keeps_the_path_and_slashes_its_hints() {
        for (err, dot) in refusals() {
            let slash = shown_as(err, None, CommandPrefix::Slash);
            assert_eq!(slash, format!("Error: {}", dot.replace(".mesh ", "/mesh ")));
            assert!(slash.contains("`.vault/key`"), "{slash}");
        }
    }
}

#[cfg(test)]
mod not_shared_refusal_tests {
    use super::*;

    #[test]
    fn a_gone_copy_keeps_the_peer_paths_while_the_message_hint_slashes() {
        let reason = NotSharedReason::AlreadyFetched {
            message_id: "m-1".to_string(),
            staged: PathBuf::from("/nonexistent/.vault"),
        };
        let refusal = not_shared_refusal("abcd1234", "abcd1234", ".session", ".session", &reason);
        let today = "`.session` was a one-time attachment from abcd1234 and you already fetched it (staged at /nonexistent/.vault). Ask for it again with .mesh messaging send abcd1234 if you need a fresh copy. That copy is no longer at that path.";
        assert_eq!(refusal.render(CommandPrefix::Dot), today);
        assert_eq!(
            refusal.render(CommandPrefix::Slash),
            today.replace(".mesh messaging send", "/mesh messaging send")
        );
    }
}

#[cfg(test)]
mod peer_text_prefix_tests {
    use super::verb_error_text::shown_as;
    use super::*;

    fn shown_under_slash(err: anyhow::Error) -> String {
        shown_as(
            err,
            Some("`.mesh files grant` failed"),
            CommandPrefix::Slash,
        )
    }

    #[test]
    fn a_grant_refused_over_a_bare_vault_keeps_the_path_and_slashes_the_hint() {
        for err in [
            unservable(
                listed_paths(&[".vault".to_string()]),
                "a deny rule names it",
                "a-1",
            ),
            unservable(
                listed_paths(&[".vault".to_string()]),
                "it is not a regular file",
                "a-1",
            ),
        ] {
            let text = shown_under_slash(err);
            assert!(
                text.starts_with("Error: `/mesh files grant` failed"),
                "{text}"
            );
            assert!(text.contains("    `.vault` would not be served"), "{text}");
            assert!(text.contains("`/mesh files refuse a-1`"), "{text}");
        }
    }

    #[test]
    fn unshare_of_vault_keeps_the_pattern_and_slashes_the_hint() {
        let text = shown_under_slash(no_share_rule(".vault", ".coyote/shares.yaml", ".shares"));
        assert!(
            text.ends_with(
                "No share rule has the pattern `.vault` in .coyote/shares.yaml or .shares; `/mesh files list` lists them."
            ),
            "{text}"
        );
    }

    #[test]
    fn a_share_file_refused_at_load_is_quoted_byte_for_byte() {
        let refusal = "shares.yaml line 2: `.vault` is a protected path; run .mesh files list";
        let text = shown_under_slash(refused_at_load(refusal, " Nothing was sent."));
        assert!(
            text.starts_with("Error: `/mesh files grant` failed"),
            "{text}"
        );
        assert!(
            text.ends_with(&format!("    {refusal} Nothing was sent.")),
            "{text}"
        );
    }

    mod wire_id_tests {
        use super::*;

        #[test]
        fn a_peer_chosen_id_keeps_its_dot_in_the_refuse_and_pending_hints() {
            let refused = shown_under_slash(unservable(
                listed_paths(&["docs/a.md".to_string()]),
                "a deny rule names it",
                ".session",
            ));
            assert!(
                refused.contains("refuse the request with `/mesh files refuse .session`"),
                "{refused}"
            );
            let missing = shown_under_slash(no_open_access_request(".session"));
            assert!(
                missing.ends_with(
                    "No open access request has id .session. `/mesh files requests` lists the ones you know about."
                ),
                "{missing}"
            );
        }
    }

    mod attach_path_tests {
        use super::*;

        #[test]
        fn an_attached_bare_vault_keeps_its_dot_while_the_hint_slashes() {
            let directory = shown_under_slash(attach_path_error(
                ".vault",
                " is a directory; attach one file.",
            ));
            assert!(
                directory.ends_with("`.vault` is a directory; attach one file."),
                "{directory}"
            );
            let carried = shown_under_slash(attach_path_error(
                ".vault",
                " is not a path the mesh carries; see `.mesh help`.",
            ));
            assert!(
                carried.ends_with("`.vault` is not a path the mesh carries; see `/mesh help`."),
                "{carried}"
            );
        }
    }

    mod share_write_tests {
        use super::*;
        use crate::mesh::shares::ShareWriteError;

        #[test]
        fn a_refused_write_quotes_the_share_file_and_the_pattern_as_they_stand() {
            let refused = shown_under_slash(quoted_share_write(
                ShareWriteError::Refused("`.vault` is not a pattern; run .mesh files list".into())
                    .into(),
            ));
            assert!(
                refused.ends_with(
                    "    `.vault` is not a pattern; run .mesh files list Nothing was written."
                ),
                "{refused}"
            );
            let missing = shown_under_slash(quoted_share_write(
                ShareWriteError::NoSuchPattern {
                    file: PathBuf::from(".coyote/shares.yaml"),
                    pattern: ".vault".into(),
                }
                .into(),
            ));
            assert!(
                missing.ends_with(
                    "No share entry in '.coyote/shares.yaml' has the pattern `.vault`; nothing was changed."
                ),
                "{missing}"
            );
        }
    }

    mod held_elsewhere_tests {
        use super::*;

        #[test]
        fn a_flag_pointed_at_the_wrong_file_keeps_the_pattern_and_paths() {
            let text = shown_under_slash(held_elsewhere(
                ".vault",
                ".coyote/shares.yaml",
                "deny",
                NoticeText::default().frame(", not by ").peer(".shares"),
                "--global",
            ));
            assert!(
                text.ends_with(
                    "`.vault` is held by .coyote/shares.yaml (deny), not by .shares. Run `/mesh files unshare .vault --global` to remove it from .coyote/shares.yaml."
                ),
                "{text}"
            );
        }

        #[test]
        fn no_flag_keeps_the_pattern_and_paths_and_slashes_both_commands() {
            let text = shown_under_slash(held_elsewhere(
                ".vault",
                ".coyote/shares.yaml",
                "allow",
                NoticeText::default()
                    .frame("; without a flag `.mesh files unshare` edits ")
                    .peer(".shares")
                    .frame(", which does not hold it"),
                "--global",
            ));
            assert!(
                text.ends_with(
                    "`.vault` is held by .coyote/shares.yaml (allow); without a flag `/mesh files unshare` edits .shares, which does not hold it. Run `/mesh files unshare .vault --global` to remove it from .coyote/shares.yaml."
                ),
                "{text}"
            );
        }
    }
}

/// An allow, deny or unshare core writes only for the token of the preview it was shown,
/// read against the share files as they are when it runs.
#[cfg(unix)]
mod preview_token_tests {
    use super::*;
    use crate::mesh::test_support::{StartedRuntime, TempDir, snapshot_fixture, started_runtime};
    use crate::testing::TestConfigDirGuard;
    use serial_test::serial;

    const ALLOW_DOCS: &str = "version: 1\nallow:\n- pattern: docs/**\n";

    /// A running node whose published snapshot names a temp root holding `docs/a.md`.
    struct Node {
        app: Arc<AppState>,
        started: StartedRuntime,
        root: TempDir,
        global: PathBuf,
    }

    impl Node {
        async fn new(tag: &str) -> Self {
            let root = TempDir::new(&format!("{tag}-root"));
            fs::create_dir_all(root.path.join("docs")).unwrap();
            fs::write(root.path.join("docs/a.md"), "a").unwrap();
            let started = started_runtime(tag).await;
            let app = AppState::test_with(|_| {});
            app.mesh.install(started.runtime.clone()).unwrap();
            let mut snapshot = snapshot_fixture();
            snapshot.cwd = root.path.clone();
            app.mesh.publish(snapshot);
            let (_, locations) = share_locations_of(&app).unwrap();
            fs::create_dir_all(locations.global.parent().unwrap()).unwrap();
            Self {
                app,
                started,
                root,
                global: locations.global,
            }
        }

        fn write_global(&self, yaml: &str) {
            fs::write(&self.global, yaml).unwrap();
        }

        fn global_yaml(&self) -> String {
            fs::read_to_string(&self.global).unwrap()
        }

        async fn stop(self) {
            assert!(self.app.mesh.stop().await.unwrap());
            self.started.relay_handle.abort();
        }
    }

    fn preview_token_of(preview: SharePreview) -> String {
        match preview.confirm {
            Confirm::Preview { token, .. } => token,
            _ => panic!("a share-list preview carries a token"),
        }
    }

    fn allow_args() -> FilesAllowArgs {
        FilesAllowArgs {
            pattern: "docs/*.md".to_string(),
            scope: WriteScope::Auto,
            peer: None,
            force: false,
        }
    }

    fn deny_args() -> FilesDenyArgs {
        FilesDenyArgs {
            pattern: "docs/*.md".to_string(),
            scope: WriteScope::Auto,
        }
    }

    fn unshare_args() -> FilesUnshareArgs {
        FilesUnshareArgs {
            pattern: "docs/**".to_string(),
            scope: WriteScope::Auto,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn deny_core_writes_only_for_the_token_of_the_current_share_files() {
        let _guard = TestConfigDirGuard::new("repl-mesh-deny-token");
        let node = Node::new("repl-mesh-deny-token").await;
        let abort = create_abort_signal();
        let cx = CoreCx {
            app: &node.app,
            abort: &abort,
            prompter: &crate::prompt::ScriptedPrompter::refusing(),
        };
        node.write_global(ALLOW_DOCS);

        let wrong = Consent::Token("0".repeat(64));
        assert!(deny_core(&cx, deny_args(), wrong).await.is_err());
        assert_eq!(node.global_yaml(), ALLOW_DOCS);

        assert!(deny_core(&cx, deny_args(), Consent::Yes).await.is_err());
        assert_eq!(node.global_yaml(), ALLOW_DOCS);

        let stale = preview_token_of(deny_confirm(&node.app, &deny_args()).unwrap());
        let edited = format!("{ALLOW_DOCS}deny:\n- pattern: docs/*.md\n");
        node.write_global(&edited);
        assert!(
            deny_core(&cx, deny_args(), Consent::Token(stale))
                .await
                .is_err()
        );
        assert_eq!(node.global_yaml(), edited);

        node.write_global(ALLOW_DOCS);
        let fresh = preview_token_of(deny_confirm(&node.app, &deny_args()).unwrap());
        deny_core(&cx, deny_args(), Consent::Token(fresh))
            .await
            .unwrap();
        let (_, set) = share_set_of(&node.app).unwrap();
        assert!(layer_holds(
            &set,
            Layer::Global,
            &RawKind::Deny {
                pattern: "docs/*.md".to_string(),
            },
        ));
        node.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn unshare_core_removes_only_for_the_token_of_the_current_share_files() {
        let _guard = TestConfigDirGuard::new("repl-mesh-unshare-token");
        let node = Node::new("repl-mesh-unshare-token").await;
        let abort = create_abort_signal();
        let cx = CoreCx {
            app: &node.app,
            abort: &abort,
            prompter: &crate::prompt::ScriptedPrompter::refusing(),
        };
        node.write_global(ALLOW_DOCS);

        let wrong = Consent::Token("0".repeat(64));
        assert!(unshare_core(&cx, unshare_args(), wrong).await.is_err());
        assert_eq!(node.global_yaml(), ALLOW_DOCS);

        assert!(
            unshare_core(&cx, unshare_args(), Consent::Yes)
                .await
                .is_err()
        );
        assert_eq!(node.global_yaml(), ALLOW_DOCS);

        let stale = preview_token_of(unshare_confirm(&node.app, &unshare_args()).unwrap());
        let edited = format!("{ALLOW_DOCS}deny:\n- pattern: docs/**\n");
        node.write_global(&edited);
        assert!(
            unshare_core(&cx, unshare_args(), Consent::Token(stale))
                .await
                .is_err()
        );
        assert_eq!(node.global_yaml(), edited);

        node.write_global(ALLOW_DOCS);
        let fresh = preview_token_of(unshare_confirm(&node.app, &unshare_args()).unwrap());
        unshare_core(&cx, unshare_args(), Consent::Token(fresh))
            .await
            .unwrap();
        let (_, set) = share_set_of(&node.app).unwrap();
        assert!(share_holders(&set, "docs/**").is_empty());
        node.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn allow_core_writes_only_for_the_token_of_the_current_share_files() {
        let _guard = TestConfigDirGuard::new("repl-mesh-allow-token");
        let node = Node::new("repl-mesh-allow-token").await;
        let abort = create_abort_signal();
        let cx = CoreCx {
            app: &node.app,
            abort: &abort,
            prompter: &crate::prompt::ScriptedPrompter::refusing(),
        };
        node.write_global(ALLOW_DOCS);

        let wrong = Consent::Token("0".repeat(64));
        assert!(allow_core(&cx, allow_args(), wrong).await.is_err());
        assert_eq!(node.global_yaml(), ALLOW_DOCS);

        assert!(allow_core(&cx, allow_args(), Consent::Yes).await.is_err());
        assert_eq!(node.global_yaml(), ALLOW_DOCS);

        let stale = preview_token_of(allow_confirm(&node.app, &allow_args()).unwrap());
        let edited = format!("{ALLOW_DOCS}- pattern: docs/*.md\n");
        node.write_global(&edited);
        assert!(
            allow_core(&cx, allow_args(), Consent::Token(stale))
                .await
                .is_err()
        );
        assert_eq!(node.global_yaml(), edited);

        node.write_global(ALLOW_DOCS);
        let fresh = preview_token_of(allow_confirm(&node.app, &allow_args()).unwrap());
        allow_core(&cx, allow_args(), Consent::Token(fresh))
            .await
            .unwrap();
        let (_, set) = share_set_of(&node.app).unwrap();
        assert!(layer_holds(
            &set,
            Layer::Global,
            &RawKind::Allow {
                pattern: "docs/*.md".to_string(),
                peer: None,
            },
        ));
        node.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn a_file_made_under_the_root_while_a_deny_is_asked_does_not_stale_its_token() {
        let _guard = TestConfigDirGuard::new("repl-mesh-deny-token-files");
        let node = Node::new("repl-mesh-deny-token-files").await;
        let abort = create_abort_signal();
        let cx = CoreCx {
            app: &node.app,
            abort: &abort,
            prompter: &crate::prompt::ScriptedPrompter::refusing(),
        };
        node.write_global(ALLOW_DOCS);

        let token = preview_token_of(deny_confirm(&node.app, &deny_args()).unwrap());
        fs::write(node.root.path.join("docs/b.md"), "b").unwrap();
        deny_core(&cx, deny_args(), Consent::Token(token))
            .await
            .unwrap();
        let (_, set) = share_set_of(&node.app).unwrap();
        assert!(layer_holds(
            &set,
            Layer::Global,
            &RawKind::Deny {
                pattern: "docs/*.md".to_string(),
            },
        ));
        node.stop().await;
    }
}

/// The lines a staged fetch ends with leave through its core's outcome with the bytes
/// the verb printed itself: the path line verbatim, the closing line in the prefix.
mod staged_fetch_lines {
    use super::*;
    use crate::config::{LivePrefix, live_prefix_override};
    use crate::repl::mesh::capture;
    use serial_test::serial;

    #[test]
    #[serial]
    fn the_staged_lines_print_as_the_fetch_verb_printed_them_under_a_slash_prefix() {
        let _capture = capture::install();
        let live = LivePrefix::default();
        live.store(CommandPrefix::Slash);
        let _prefix = live_prefix_override::install(live);
        let (shown, named, sha256) = (".vault/key", "Ann / .mesh (0123abcd)", [7u8; 32]);
        let staged = Path::new("/inbox/.vault/key");

        out_path_text(&format!(
            "Staged `{shown}` from {named}: 3 bytes, sha256 {}, at {}.",
            hex_lower(&sha256),
            staged.display()
        ));
        MeshOutput.say(
            "The file is that session's; move it into the tree yourself if you want it there.",
        );
        let before = capture::stdout_lines();
        warn_then_say_outcome_lines(text_outcome(staged_text(shown, named, 3, &sha256, staged)));
        let lines = capture::stdout_lines();

        assert_eq!(before.len(), 2);
        assert_eq!(lines[before.len()..], before[..]);
    }
}
