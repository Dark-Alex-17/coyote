use super::*;
use crate::config::{Session, WorkingMode};
use crate::function::FunctionDeclaration;
use crate::mesh::steering::SteerHandle;
use crate::mesh::steering::review::{self, AnsweredBy, STEER_REVIEW_RECORD_VERSION};
use crate::mesh::test_support::{
    StartedRuntime, TempDir, derived_sighting, fake_hash, started_runtime, t_epoch,
};
use crate::mesh::trust::TrustOptions;
use crate::source_scan;
use crate::testing::TestConfigDirGuard;
use serial_test::serial;
use std::collections::BTreeSet;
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
    assert_eq!(grant_bound_text(&grant(Some(3)), 6), "3 per hour");
    assert_eq!(grant_bound_text(&grant(Some(0)), 6), "unlimited");
    assert_eq!(
        grant_bound_text(&grant(None), 6),
        "6 per hour (your default)"
    );
    assert_eq!(
        grant_bound_text(&grant(None), 0),
        "unlimited (your default)"
    );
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

fn review_log_text(records: &[ReviewRecord], namer: &Namer, now: SystemTime) -> NoticeText {
    settled_steers_text(&settled_steers(records, namer, now))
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
        |answered_by, disposition| settled("m-1", "", answered_by, disposition, "").settled_text();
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

/// A running node installed in a REPL context, with one heard session of a user the
/// trust list knows.
struct SteeringNode {
    started: StartedRuntime,
    ctx: RequestContext,
    abort: AbortSignal,
    prompter: crate::prompt::ScriptedPrompter,
    destination: String,
    identity: String,
}

impl SteeringNode {
    async fn start(tag: &str) -> Self {
        Self::start_with(tag, true).await
    }

    async fn start_with(tag: &str, steering_enabled: bool) -> Self {
        let started = started_runtime(tag).await;
        let app = AppState::test_with(|config| config.mesh.steering.enabled = steering_enabled);
        let ctx = RequestContext::new(app, WorkingMode::Repl);
        ctx.app.mesh.install(started.runtime.clone()).unwrap();
        let sighting = derived_sighting(&format!("{tag}-tia"), Some("Tia"));
        let destination = sighting.destination_hash.clone();
        let identity = sighting.identity_hash.clone();
        let now = SystemTime::now();
        started.runtime.peers().observe(sighting, now);
        started
            .runtime
            .trust()
            .trust_destination(
                ctx.app.mesh.as_ref(),
                &destination,
                TrustOptions::default(),
                now,
            )
            .unwrap();
        Self {
            started,
            ctx,
            abort: create_abort_signal(),
            prompter: crate::prompt::ScriptedPrompter::refusing(),
            destination,
            identity,
        }
    }

    fn cx(&self) -> CoreCx<'_> {
        CoreCx {
            app: &self.ctx.app,
            abort: &self.abort,
            prompter: &self.prompter,
        }
    }

    fn store(&self) -> Arc<TrustStore> {
        self.started.runtime.trust()
    }

    async fn stop(self) {
        assert!(self.ctx.app.mesh.stop().await.unwrap());
        self.started.relay_handle.abort();
    }
}

fn asked(confirmation: Confirmation<Ask>) -> (String, String) {
    match confirmation {
        Confirmation::Needed(Ask { confirm, question }) => (confirm.text().plain(), question),
        Confirmation::Settled(_) => panic!("a steering grant always asks first"),
    }
}

/// The grant asks before it writes and names the grant it would replace; with consent the
/// core writes the grant and reports it with the model hint it was given.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn grant_core_writes_the_grant_the_confirmation_warned_of() {
    let _guard = TestConfigDirGuard::new("steering-core-grant");
    let node = SteeringNode::start("steering-core-grant").await;
    let store = node.store();
    let id = node.identity.clone();
    let cx = node.cx();

    let (preview, question) =
        asked(steering_grant_confirm(&node.ctx.app, &store, &id, None, Some(3)).unwrap());
    assert!(preview.contains(&format!("(user ID {id}) steer your working model.")));
    assert!(!preview.contains("It replaces the grant"), "{preview}");
    assert!(question.starts_with("Let every session of "), "{question}");
    assert_eq!(store.steering_grant(&id), None);

    let hint = model_steering_hint_text(false, "openai:chat-model");
    let outcome = steering_grant_core(&cx, &id, Some(3), hint, Consent::Yes).unwrap();
    let line = outcome.text.plain();
    assert!(line.starts_with("Granted "), "{line}");
    assert!(
        line.ends_with(&format!(
            ".mesh steering revoke user {id} takes it back. (model: not steering-capable (openai:chat-model))"
        )),
        "{line}"
    );
    assert_eq!(
        store
            .steering_grant(&id)
            .and_then(|grant| grant.max_per_hour),
        Some(3)
    );

    let (preview, _) =
        asked(steering_grant_confirm(&node.ctx.app, &store, &id, None, None).unwrap());
    assert!(preview.contains("It replaces the grant"), "{preview}");
    let line = steering_grant_core(&cx, &id, None, None, Consent::Yes)
        .unwrap()
        .text
        .plain();
    assert!(
        line.contains("; it replaces the grant they held."),
        "{line}"
    );

    node.stop().await;
}

/// A blocked user is refused before anything is asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn grant_confirm_refuses_a_blocked_user() {
    let _guard = TestConfigDirGuard::new("steering-core-blocked");
    let node = SteeringNode::start("steering-core-blocked").await;
    let store = node.store();
    store
        .block_identity(
            node.ctx.app.mesh.as_ref(),
            &node.identity,
            None,
            SystemTime::now(),
        )
        .unwrap();

    let Err(err) = steering_grant_confirm(&node.ctx.app, &store, &node.identity, None, None) else {
        panic!("a blocked user was asked about a grant");
    };
    assert!(err.to_string().contains("is blocked"), "{err}");
    assert_eq!(store.steering_grant(&node.identity), None);

    node.stop().await;
}

/// Revoking takes the grant back and says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn revoke_core_removes_the_grant() {
    let _guard = TestConfigDirGuard::new("steering-core-revoke");
    let node = SteeringNode::start("steering-core-revoke").await;
    let store = node.store();
    let cx = node.cx();
    steering_grant_core(&cx, &node.identity, None, None, Consent::Yes).unwrap();

    let line = steering_revoke_core(&cx, &node.identity)
        .unwrap()
        .text
        .plain();
    assert!(
        line.starts_with("Took back the steering grant of "),
        "{line}"
    );
    assert_eq!(store.steering_grant(&node.identity), None);

    node.stop().await;
}

/// An exclusion for every session of yours lands in the trust list, one for this session
/// in the session alone, and including lifts both and says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn exclusions_land_in_their_scope_and_include_lifts_both() {
    let _guard = TestConfigDirGuard::new("steering-core-exclude");
    let mut node = SteeringNode::start("steering-core-exclude").await;
    let store = node.store();
    let (destination, identity) = (node.destination.clone(), node.identity.clone());
    node.ctx.session = Some(Session::default());

    let line = steering_exclude_this_session(&mut node.ctx, &destination)
        .unwrap()
        .text
        .plain();
    assert!(line.contains("is refused in this session only;"), "{line}");
    assert_eq!(
        node.ctx.session_exclusions(),
        BTreeSet::from([destination.clone()])
    );
    assert!(!store.is_excluded(&identity, &destination));

    let cx = node.cx();
    let line = steering_exclude_core(&cx, &destination)
        .unwrap()
        .text
        .plain();
    assert!(
        line.contains("is refused in every session of yours,"),
        "{line}"
    );
    assert!(store.is_excluded(&identity, &destination));
    let again = steering_exclude_core(&cx, &destination)
        .unwrap()
        .text
        .plain();
    assert!(again.ends_with(NOTHING_CHANGED), "{again}");

    let line = steering_include_apply(&mut node.ctx, &destination)
        .unwrap()
        .text
        .plain();
    assert!(
        line.ends_with(
            "the exclusion for every session of yours and the one for this session are lifted."
        ),
        "{line}"
    );
    assert!(!store.is_excluded(&identity, &destination));
    assert!(node.ctx.session_exclusions().is_empty());

    node.stop().await;
}

#[test]
fn the_model_hint_names_only_a_model_that_cannot_steer() {
    assert_eq!(
        model_steering_hint_text(false, "openai:chat-model").as_deref(),
        Some("model: not steering-capable (openai:chat-model)")
    );
    assert_eq!(model_steering_hint_text(true, "openai:chat-model"), None);
}

/// The grant's warning and question, word for word, before and after a grant is held.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn grant_confirm_words_the_warning_and_the_replaced_grant_exactly() {
    let _guard = TestConfigDirGuard::new("steering-core-words");
    let node = SteeringNode::start("steering-core-words").await;
    let store = node.store();
    let id = node.identity.clone();
    // The fixture names a session, not the user, so the user reads as the short identity.
    let user = &id[..8];
    let warning = format!(
        "This lets {user} (user ID {id}) steer your working model. A proposal from any session of {user}, whatever model drives it and however it was prompted, is put to the model working for you here, which answers it and acts on it without asking you first. Your own instructions to that model are the only limit on what it may agree to. The grant's bound is 3 per hour."
    );
    let question = format!("Let every session of {user} steer your working model?");

    let asked_first =
        asked(steering_grant_confirm(&node.ctx.app, &store, &id, None, Some(3)).unwrap());
    assert_eq!(asked_first, (warning.clone(), question.clone()));

    steering_grant_core(&node.cx(), &id, Some(3), None, Consent::Yes).unwrap();
    let (preview, asked_again) =
        asked(steering_grant_confirm(&node.ctx.app, &store, &id, None, Some(3)).unwrap());
    assert_eq!(asked_again, question);
    let age = preview
        .strip_prefix(&format!(
            "{warning} It replaces the grant {user} holds now, made "
        ))
        .and_then(|rest| rest.strip_suffix("s ago, bound 3 per hour."))
        .unwrap_or_else(|| panic!("{preview}"));
    assert!(
        !age.is_empty() && age.chars().all(|c| c.is_ascii_digit()),
        "{preview}"
    );

    node.stop().await;
}

/// A grant made while steering is off says how to turn it on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn grant_core_notes_that_steering_is_off() {
    let _guard = TestConfigDirGuard::new("steering-core-off");
    let node = SteeringNode::start_with("steering-core-off", false).await;

    let line = steering_grant_core(&node.cx(), &node.identity, Some(3), None, Consent::Yes)
        .unwrap()
        .text
        .plain();
    assert!(
        line.ends_with(&format!(
            ".mesh steering revoke user {} takes it back. (steering is off on this Coyote: set mesh.steering.enabled: true in config.yaml)",
            node.identity
        )),
        "{line}"
    );
    assert!(node.store().steering_grant(&node.identity).is_some());

    node.stop().await;
}

/// Revoking leaves the user's exclusions in place and counts them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn revoke_core_names_the_exclusions_that_stay() {
    let _guard = TestConfigDirGuard::new("steering-core-revoke-kept");
    let node = SteeringNode::start("steering-core-revoke-kept").await;
    let store = node.store();
    let cx = node.cx();
    steering_grant_core(&cx, &node.identity, Some(3), None, Consent::Yes).unwrap();
    steering_exclude_core(&cx, &node.destination).unwrap();
    let user = &node.identity[..8];

    let line = steering_revoke_core(&cx, &node.identity)
        .unwrap()
        .text
        .plain();
    let age = line
        .strip_prefix(&format!("Took back the steering grant of {user}, made "))
        .and_then(|rest| rest.strip_suffix(
            "s ago, bound 3 per hour: no session of theirs steers your working model now. Their 1 session-address exclusion stays for a later grant; .mesh steering list shows them."
        ))
        .unwrap_or_else(|| panic!("{line}"));
    assert!(
        !age.is_empty() && age.chars().all(|c| c.is_ascii_digit()),
        "{line}"
    );
    assert_eq!(store.steering_grant(&node.identity), None);
    assert!(store.is_excluded(&node.identity, &node.destination));

    node.stop().await;
}

/// A session address no known user has cannot be excluded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn exclude_core_refuses_a_session_of_no_known_user() {
    let _guard = TestConfigDirGuard::new("steering-core-unknown");
    let node = SteeringNode::start("steering-core-unknown").await;
    let unknown = fake_hash(0x77);

    let Err(err) = steering_exclude_core(&node.cx(), &unknown) else {
        panic!("a session of no known user was excluded");
    };
    assert!(
        err.to_string().contains(&format!(
            "No user you know has the session address {unknown}"
        )),
        "{err}"
    );
    assert!(node.store().steering_records().exclusions.is_empty());

    node.stop().await;
}

fn session_switch(ctx: &RequestContext) -> Option<bool> {
    ctx.session.as_ref()?.steering()?.switch
}

/// The switch is refused with no session to save it in, says when nothing changed, and
/// otherwise saves the new value with the session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn switch_apply_saves_the_switch_with_the_session() {
    let _guard = TestConfigDirGuard::new("steering-core-switch");
    let mut node = SteeringNode::start("steering-core-switch").await;

    node.ctx.session = None;
    let Err(err) = steering_switch_apply(&mut node.ctx, false) else {
        panic!("the switch was set with no session to save it in");
    };
    assert_eq!(err.to_string(), NO_SESSION_FOR_SETTING);

    node.ctx.session = Some(Session::default());
    let said = |outcome: Result<CoreOutcome>| outcome.unwrap().text.plain();
    assert_eq!(
        said(steering_switch_apply(&mut node.ctx, true)),
        format!("Steering is on in this session already. {NOTHING_CHANGED}")
    );
    assert_eq!(session_switch(&node.ctx), None);

    assert_eq!(
        said(steering_switch_apply(&mut node.ctx, false)),
        "Steering is off in this session: proposals go to you as ordinary questions, whatever the grants, and the setting is saved with the session. .mesh steering on turns it back on."
    );
    assert_eq!(session_switch(&node.ctx), Some(false));
    assert!(!node.ctx.steering_switch());
    assert_eq!(
        said(steering_switch_apply(&mut node.ctx, false)),
        format!("Steering is off in this session already. {NOTHING_CHANGED}")
    );

    assert_eq!(
        said(steering_switch_apply(&mut node.ctx, true)),
        "Steering is on in this session again: the users you granted may steer it, and the setting is saved with the session."
    );
    assert_eq!(session_switch(&node.ctx), Some(true));
    assert!(node.ctx.steering_switch());

    node.stop().await;
}

/// Turning steering back on without the opt-in says nothing steers the session yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn switch_apply_on_names_the_missing_opt_in() {
    let _guard = TestConfigDirGuard::new("steering-core-switch-off");
    let mut node = SteeringNode::start_with("steering-core-switch-off", false).await;
    node.ctx.session = Some(Session::default());
    steering_switch_apply(&mut node.ctx, false).unwrap();

    let line = steering_switch_apply(&mut node.ctx, true)
        .unwrap()
        .text
        .plain();
    assert!(
        line.ends_with(
            " You have not opted in, so nothing steers it until mesh.steering.enabled is true in config.yaml."
        ),
        "{line}"
    );

    node.stop().await;
}

/// Both setting cores refuse a context whose mesh is off.
#[test]
fn the_setting_cores_refuse_with_the_mesh_off() {
    let mut ctx = RequestContext::new(AppState::test_with(|_| {}), WorkingMode::Repl);
    ctx.session = Some(Session::default());
    for result in [
        steering_switch_apply(&mut ctx, false),
        steering_autonomous_apply(&mut ctx, true),
    ] {
        let Err(err) = result else {
            panic!("a setting was saved with the mesh off");
        };
        assert_eq!(err.to_string(), MESH_OFF);
    }
    assert_eq!(ctx.session.as_ref().unwrap().steering(), None);
}

/// Autonomous turns are refused with no session, saved as the session's own value, and
/// said to be unchanged only once the session holds that value.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn autonomous_apply_saves_the_sessions_own_value() {
    let _guard = TestConfigDirGuard::new("steering-core-autonomous");
    let mut node = SteeringNode::start("steering-core-autonomous").await;

    node.ctx.session = None;
    let Err(err) = steering_autonomous_apply(&mut node.ctx, true) else {
        panic!("autonomous turns were set with no session to save them in");
    };
    assert_eq!(err.to_string(), NO_SESSION_FOR_SETTING);

    node.ctx.session = Some(Session::default());
    let said = |outcome: Result<CoreOutcome>| outcome.unwrap().text.plain();
    assert_eq!(
        said(steering_autonomous_apply(&mut node.ctx, false)),
        "Autonomous turns are off in this session: a steer never starts a turn on its own. The setting is saved with the session and beats mesh.steering.autonomous_turns; .mesh steering autonomous on changes it."
    );
    assert_eq!(
        node.ctx.autonomous_turns(),
        (false, SteeringSource::Session)
    );
    assert_eq!(
        said(steering_autonomous_apply(&mut node.ctx, false)),
        format!("Autonomous turns are off in this session already. {NOTHING_CHANGED}")
    );

    assert_eq!(
        said(steering_autonomous_apply(&mut node.ctx, true)),
        "Autonomous turns are on in this session: a steer may start a turn on its own. The setting is saved with the session and beats mesh.steering.autonomous_turns; .mesh steering autonomous off changes it."
    );
    assert_eq!(node.ctx.autonomous_turns(), (true, SteeringSource::Session));
    assert_eq!(
        node.ctx
            .session
            .as_ref()
            .and_then(|session| session.steering())
            .and_then(|steering| steering.autonomous),
        Some(true)
    );

    node.stop().await;
}

const EMPTY_LISTING: &str = "Steering grants:\n  none\nKept out of steering in every session of yours:\n  none\nKept out of steering in this session:\n  none";

/// With nothing granted or kept out, every section of the listing is empty and says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn an_empty_listing_says_none_in_each_section() {
    let _guard = TestConfigDirGuard::new("steering-core-listing-empty");
    let node = SteeringNode::start("steering-core-listing-empty").await;

    let listing = steering_listing(&node.ctx.app, &node.store(), &BTreeSet::new());

    assert_eq!(
        listing,
        SteeringListing {
            grants: Vec::new(),
            everywhere: Vec::new(),
            this_session: Vec::new(),
        }
    );
    assert_eq!(listing.render(SystemTime::now()), EMPTY_LISTING);

    node.stop().await;
}

/// The listing carries each grant with its bound and each exclusion in its scope, and
/// renders them as `.mesh steering list` prints them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn the_listing_carries_the_grants_and_both_scopes_of_exclusion() {
    let _guard = TestConfigDirGuard::new("steering-core-listing");
    let node = SteeringNode::start("steering-core-listing").await;
    let cx = node.cx();
    let (identity, destination) = (node.identity.clone(), node.destination.clone());
    steering_grant_core(&cx, &identity, Some(3), None, Consent::Yes).unwrap();
    steering_exclude_core(&cx, &destination).unwrap();
    let here = BTreeSet::from([destination.clone()]);

    let listing = steering_listing(&node.ctx.app, &node.store(), &here);

    let user = identity[..8].to_string();
    let who = format!("{user} / {}", &destination[..8]);
    let granted_at = node.store().steering_grant(&identity).unwrap().granted_at;
    let excluded = ExclusionRow {
        who: who.clone(),
        destination: destination.clone(),
    };
    assert_eq!(
        listing,
        SteeringListing {
            grants: vec![GrantRow {
                name: user.clone(),
                identity: identity.clone(),
                granted_at,
                bound: "3 per hour".into(),
            }],
            everywhere: vec![excluded.clone()],
            this_session: vec![excluded],
        }
    );
    assert_eq!(
        listing.render(granted_at + std::time::Duration::from_secs(120)),
        format!(
            "Steering grants:\n  {user}  user ID {identity}  granted 2m ago  3 per hour\nKept out of steering in every session of yours:\n  {who}  {destination}\nKept out of steering in this session:\n  {who}  {destination}"
        )
    );

    node.stop().await;
}

/// One steer for every disposition and answerer, in the order they were recorded.
fn every_settled_steer() -> Vec<ReviewRecord> {
    let mut records = Vec::new();
    for disposition in [
        review::Disposition::Answered,
        review::Disposition::Declined,
        review::Disposition::Dismissed,
    ] {
        for answered_by in [AnsweredBy::Owner, AnsweredBy::Model, AnsweredBy::Envoy] {
            let n = records.len();
            records.push(settled(
                &format!("m-{n}"),
                &format!("Steer {n}"),
                answered_by,
                disposition,
                &format!("Answer {n}"),
            ));
        }
    }
    records
}

/// The log rows come from the review store of the running instance and carry the sender,
/// what it asked, the answer, when and how it was settled, for every disposition and
/// answerer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn the_log_rows_carry_every_disposition_and_answerer() {
    let _guard = TestConfigDirGuard::new("steering-core-log-rows");
    let node = SteeringNode::start("steering-core-log-rows").await;
    let runtime = &node.started.runtime;
    let store = ReviewStore::new(runtime.cache_dir(), &runtime.current_instance_id());
    for record in every_settled_steer() {
        store.record(record, t_epoch(SETTLED_AT)).unwrap();
    }
    let now = t_epoch(SETTLED_AT + 120);

    let rows = steering_log_rows(&node.ctx.app, now).unwrap();

    let settled = [
        "answered by you",
        "answered by your model",
        "answered by your envoy",
        "declined by you",
        "declined by your model",
        "declined by your envoy",
        "dismissed by you",
        "dismissed by your model",
        "dismissed by your envoy",
    ];
    let expected: Vec<SettledSteer> = settled
        .iter()
        .enumerate()
        .map(|(n, settled)| SettledSteer {
            who: "1a1a1a1a / 2b2b2b2b".into(),
            identity: fake_hash(0x1a),
            destination: fake_hash(0x2b),
            asked: Some(format!("Steer {n}")),
            answer: Some(format!("Answer {n}")),
            settled_at: "2m ago".into(),
            settled: settled.to_string(),
        })
        .collect();
    assert_eq!(rows, expected);

    node.stop().await;
}

/// With the mesh off there is no review store to read.
#[test]
fn the_log_rows_refuse_with_the_mesh_off() {
    let app = AppState::test_with(|_| {});
    let Err(err) = steering_log_rows(&app, SystemTime::now()) else {
        panic!("the log was read with the mesh off");
    };
    assert_eq!(err.to_string(), MESH_OFF);
}

/// A steer with no title reads as its question, an empty answer as none, and a stamp
/// that does not parse stands as it is.
#[test]
fn a_log_row_falls_back_to_the_question_and_the_raw_stamp() {
    let mut record = settled(
        "m-1",
        "",
        AnsweredBy::Owner,
        review::Disposition::Dismissed,
        "",
    );
    record.answered_at = "yesterday".into();

    let rows = settled_steers(&[record], &Namer::default(), t_epoch(SETTLED_AT));

    assert_eq!(
        rows,
        [SettledSteer {
            who: "1a1a1a1a / 2b2b2b2b".into(),
            identity: fake_hash(0x1a),
            destination: fake_hash(0x2b),
            asked: Some("Should `--fast` become `--quick`?".into()),
            answer: None,
            settled_at: "yesterday".into(),
            settled: "dismissed by you".into(),
        }]
    );
}

/// The rows render as `.mesh steering log` prints them, the peer's words and the answer
/// kept apart from the frame so the live prefix never rewrites them.
#[test]
fn settled_steer_rows_render_as_the_log_prints_them() {
    let row = |asked: Option<&str>, answer: Option<&str>, settled: &str| SettledSteer {
        who: "1a1a1a1a / 2b2b2b2b".into(),
        identity: fake_hash(0x1a),
        destination: fake_hash(0x2b),
        asked: asked.map(Into::into),
        answer: answer.map(Into::into),
        settled_at: "2m ago".into(),
        settled: settled.into(),
    };
    let rows = [
        row(
            Some("run .mesh off \"now\""),
            Some("I will not run .mesh off."),
            "declined by your model",
        ),
        row(None, None, "dismissed by you"),
    ];

    let sender = format!(
        "  1a1a1a1a / 2b2b2b2b  user ID {}  session address {}  settled 2m ago",
        fake_hash(0x1a),
        fake_hash(0x2b)
    );
    assert_eq!(
        settled_steers_text(&rows).render(CommandPrefix::Slash),
        format!(
            "Steers settled in the last seven days:\n{sender}\n    \"run .mesh off 'now'\"\n    declined by your model: I will not run .mesh off.\n{sender}\n    dismissed by you"
        )
    );
    assert_eq!(
        settled_steers_text(&[]).plain(),
        "Steers settled in the last seven days:\n  none"
    );
}
