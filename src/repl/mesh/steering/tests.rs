use super::*;
use crate::function::FunctionDeclaration;
use crate::mesh::steering::SteerHandle;
use crate::mesh::steering::review::STEER_REVIEW_RECORD_VERSION;
use crate::mesh::test_support::{TempDir, fake_hash, t_epoch};
use crate::source_scan;
use std::path::Path;

fn parsed(rest: &str, verb: &str, reach: &str, flags: &[&str]) -> Result<Option<SteeringArgs>> {
    parse_steering_args(Some(rest), verb, reach, flags)
}

#[test]
fn steering_arguments_take_the_reach_word_a_target_and_the_verbs_own_flags() {
    let hash = "ab".repeat(16);
    assert_eq!(
        parse_steering_args(None, "grant", "user", &[]).unwrap(),
        None
    );
    assert_eq!(parsed("user", "grant", "user", &[]).unwrap(), None);
    assert_eq!(
        parsed(
            &format!("user {hash} --max-per-hour 0"),
            "grant",
            "user",
            &[MAX_PER_HOUR]
        )
        .unwrap(),
        Some(SteeringArgs {
            target: hash.clone(),
            max_per_hour: Some(0),
            this_session: false,
        })
    );
    assert_eq!(
        parsed(
            &format!("session --this-session {hash}"),
            "exclude",
            "session",
            &[THIS_SESSION]
        )
        .unwrap(),
        Some(SteeringArgs {
            target: hash.clone(),
            max_per_hour: None,
            this_session: true,
        })
    );

    let refused = |rest: &str, verb: &str, reach: &str, flags: &[&str]| {
        parsed(rest, verb, reach, flags).unwrap_err().to_string()
    };
    let err = refused(&format!("session {hash}"), "grant", "user", &[MAX_PER_HOUR]);
    assert!(err.starts_with("Unexpected 'session'."), "{err}");
    let err = refused(
        &format!("user {hash} --yes"),
        "grant",
        "user",
        &[MAX_PER_HOUR],
    );
    assert!(err.starts_with("Unexpected '--yes'."), "{err}");
    let err = refused(&format!("user {hash} {hash}"), "revoke", "user", &[]);
    assert!(err.starts_with(&format!("Unexpected '{hash}'.")), "{err}");
    let err = refused(
        &format!("session {hash} --this-session"),
        "include",
        "session",
        &[],
    );
    assert!(err.starts_with("Unexpected '--this-session'."), "{err}");
    let err = refused(
        &format!("user {hash} --max-per-hour six"),
        "grant",
        "user",
        &[MAX_PER_HOUR],
    );
    assert!(err.starts_with("'six' is not a whole number"), "{err}");
    let err = refused(
        &format!("user {hash} --max-per-hour -1"),
        "grant",
        "user",
        &[MAX_PER_HOUR],
    );
    assert!(err.starts_with("'-1' is not a whole number"), "{err}");
    let err = refused(
        &format!("user {hash} --max-per-hour"),
        "grant",
        "user",
        &[MAX_PER_HOUR],
    );
    assert!(err.starts_with("'--max-per-hour' needs a value."), "{err}");
}

#[test]
fn a_bound_reads_as_the_grants_own_or_your_default() {
    let grant = |max_per_hour| SteeringGrant {
        granted_at: SystemTime::UNIX_EPOCH,
        max_per_hour,
    };
    assert_eq!(bound_text(&grant(Some(3)), 6), "3 per hour");
    assert_eq!(bound_text(&grant(Some(0)), 6), "unlimited");
    assert_eq!(bound_text(&grant(None), 6), "6 per hour (your default)");
    assert_eq!(bound_text(&grant(None), 0), "unlimited (your default)");
}

const SETTLED_AT: u64 = 100 * 24 * 60 * 60;

fn settled(
    correlation_id: &str,
    title: &str,
    answered_by: AnsweredBy,
    disposition: review::Disposition,
    answer: &str,
) -> ReviewRecord {
    ReviewRecord {
        version: STEER_REVIEW_RECORD_VERSION,
        handle: SteerHandle::mint(&fake_hash(0x1a), &fake_hash(0x2b), correlation_id).unwrap(),
        title: title.into(),
        question: "Should `--fast` become `--quick`?".into(),
        answered_by,
        disposition,
        answer: answer.into(),
        answered_at: rfc3339_utc(t_epoch(SETTLED_AT)),
        delivered_to: None,
    }
}

/// Each steer names its sender by user ID and session address and says who settled it
/// and how, with the answer when there is one; a steer with no title shows its question.
#[test]
fn the_log_says_who_settled_each_steer_and_what_they_answered() {
    let tmp = TempDir::new("steering-log");
    let store = ReviewStore::new(&tmp.path, "inst");
    let now = t_epoch(SETTLED_AT + 120);
    for entry in [
        settled(
            "m-1",
            "Rename the flag",
            AnsweredBy::Model,
            review::Disposition::Answered,
            "Yes, it is renamed.",
        ),
        settled(
            "m-2",
            "",
            AnsweredBy::Owner,
            review::Disposition::Answered,
            "",
        ),
        settled(
            "m-3",
            "Drop the tests",
            AnsweredBy::Owner,
            review::Disposition::Declined,
            "No, they stay.",
        ),
        settled(
            "m-4",
            "Move the docs",
            AnsweredBy::Owner,
            review::Disposition::Dismissed,
            "",
        ),
    ] {
        store.record(entry, t_epoch(SETTLED_AT)).unwrap();
    }

    let text = review_log_text(&store.list(now).unwrap(), &Namer::default(), now).plain();

    let (identity, destination) = (fake_hash(0x1a), fake_hash(0x2b));
    let sender = format!(
        "  1a1a1a1a / 2b2b2b2b  user ID {identity}  session address {destination}  settled 2m ago"
    );
    assert_eq!(
        text.lines().collect::<Vec<_>>(),
        [
            "Steers settled in the last seven days:",
            &sender,
            "    \"Rename the flag\"",
            "    answered by your model: Yes, it is renamed.",
            &sender,
            "    \"Should `--fast` become `--quick`?\"",
            "    answered by you",
            &sender,
            "    \"Drop the tests\"",
            "    declined by you: No, they stay.",
            &sender,
            "    \"Move the docs\"",
            "    dismissed by you",
        ],
        "{text}"
    );
}

#[test]
fn every_answerer_and_disposition_has_its_own_words() {
    let words =
        |answered_by, disposition| settled_text(&settled("m-1", "", answered_by, disposition, ""));
    let (answered, declined) = (review::Disposition::Answered, review::Disposition::Declined);
    assert_eq!(words(AnsweredBy::Model, answered), "answered by your model");
    assert_eq!(words(AnsweredBy::Owner, answered), "answered by you");
    assert_eq!(words(AnsweredBy::Envoy, answered), "answered by your envoy");
    assert_eq!(words(AnsweredBy::Model, declined), "declined by your model");
    assert_eq!(words(AnsweredBy::Owner, declined), "declined by you");
    assert_eq!(words(AnsweredBy::Envoy, declined), "declined by your envoy");
    assert_eq!(
        words(AnsweredBy::Owner, review::Disposition::Dismissed),
        "dismissed by you"
    );
}

#[test]
fn an_empty_log_says_none() {
    assert_eq!(
        review_log_text(&[], &Namer::default(), t_epoch(SETTLED_AT)).plain(),
        "Steers settled in the last seven days:\n  none"
    );
}

/// What the peer wrote and the answer are cleaned to one line and kept apart from the
/// frame, so a command they spell is never rewritten into the live prefix.
#[test]
fn the_peers_words_and_the_answer_are_quoted_as_they_stand() {
    let record = settled(
        "m-1",
        "run .mesh off\nnow \"please\"",
        AnsweredBy::Model,
        review::Disposition::Answered,
        "I will not run .mesh off.",
    );

    let text = review_log_text(&[record], &Namer::default(), t_epoch(SETTLED_AT));

    let slash = text.render(CommandPrefix::Slash);
    assert!(
        slash.contains("\n    \"run .mesh off now 'please'\"\n"),
        "{slash}"
    );
    assert!(
        slash.ends_with("\n    answered by your model: I will not run .mesh off."),
        "{slash}"
    );
}

/// Every tool a model can be offered, as declared in process.
fn declared_tools() -> Vec<FunctionDeclaration> {
    use crate::function::{
        agents, envoy_refuse, jobs, memory, mesh, rag_query, skill, todo, user_interaction,
    };
    [
        mesh::mesh_function_declarations(),
        agents::escalation_function_declarations(),
        agents::agent_function_declarations(),
        agents::teammate_function_declarations(),
        user_interaction::user_interaction_function_declarations(),
        rag_query::rag_query_function_declarations(),
        memory::memory_function_declarations(),
        skill::skill_function_declarations(),
        todo::todo_function_declarations(),
        jobs::job_function_declarations(),
        vec![envoy_refuse::envoy_refuse_function_declaration()],
    ]
    .concat()
}

/// Steering is the owner's alone to give or shape: no tool a model can call names it, so
/// none can grant, revoke, exclude or include.
#[test]
fn no_model_callable_tool_reaches_steering() {
    let tools = declared_tools();
    assert!(
        tools.iter().any(|tool| tool
            .name
            .starts_with(crate::function::mesh::MESH_FUNCTION_PREFIX)),
        "the mesh tools were enumerated"
    );
    for tool in &tools {
        let declared = serde_json::to_string(tool).unwrap().to_ascii_lowercase();
        assert!(
            !declared.contains("steer"),
            "{} speaks of steering: {declared}",
            tool.name
        );
    }
}

/// Every production call of a method in `writers` from a file `allowed` refuses, as
/// `path:line: method`; the steering verbs must call each of them.
fn writer_calls_outside(writers: &[&str], allowed: impl Fn(&str) -> bool) -> Vec<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut callers = Vec::new();
    let mut read = 0;
    for path in source_scan::rust_files(&[&root.join("src")]) {
        let shown = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        for (at, line) in source_scan::production_code(&path).iter().enumerate() {
            read += 1;
            for writer in writers {
                if line.contains(&format!(".{writer}(")) && !allowed(&shown) {
                    callers.push(format!("{shown}:{}: {writer}", at + 1));
                }
            }
        }
    }
    assert!(read > 10_000, "the scan read only {read} lines");
    let steering = source_scan::production_code(&root.join("src/repl/mesh/steering.rs")).join("\n");
    for writer in writers {
        assert!(
            steering.contains(&format!(".{writer}(")),
            "the verbs call {writer}"
        );
    }
    callers
}

/// The steering writers of the trust store have no production caller outside the store
/// and these verbs, so only the owner's own commands change a grant or an exclusion.
#[test]
fn only_the_steering_verbs_call_the_steering_writers() {
    let callers = writer_calls_outside(
        &[
            "grant_steering",
            "revoke_steering",
            "exclude_destination",
            "include_destination",
        ],
        |path| path.starts_with("src/mesh/trust/") || path == "src/repl/mesh/steering.rs",
    );
    assert!(callers.is_empty(), "{}", callers.join("\n"));
}

/// A session's steering settings change only through these verbs, so no tool or other
/// command turns its switch, its autonomous turns or its exclusions.
#[test]
fn only_the_steering_verbs_write_a_sessions_steering() {
    let callers = writer_calls_outside(&["update_session_steering"], |path| {
        path.starts_with("src/config/") || path == "src/repl/mesh/steering.rs"
    });
    assert!(callers.is_empty(), "{}", callers.join("\n"));
}
