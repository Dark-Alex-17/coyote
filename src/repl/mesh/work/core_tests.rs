use super::*;
use crate::config::WorkingMode;
use crate::mesh::request::short;
use crate::mesh::test_support::{StartedRuntime, derived_sighting, started_runtime};
use crate::runs::engine::test_daemon::TestDaemon;
use crate::testing::{EnvVarGuard, TestConfigDirGuard};
use crate::utils::get_env_name;
use serial_test::serial;

const TURNED_OFF: &str = " Work is turned off here, so the grant takes no tasks until mesh.worker.enabled is true in config.yaml.";

/// A running node installed in an app state, which is all a core reads.
struct Node {
    started: StartedRuntime,
    app: Arc<AppState>,
}

impl Node {
    async fn start(tag: &str, worker_enabled: bool) -> Self {
        let started = started_runtime(tag).await;
        let app = AppState::test_with(|config| config.mesh.worker.enabled = worker_enabled);
        app.mesh.install(started.runtime.clone()).unwrap();
        Self { started, app }
    }

    fn store(&self) -> Arc<TrustStore> {
        self.started.runtime.trust()
    }

    /// Hears and trusts a session of a fresh user and names that user `name`; returns
    /// the user's identity.
    fn named_user(&self, name: &str) -> String {
        let sighting = derived_sighting(name, Some(name));
        let identity = sighting.identity_hash.clone();
        let destination = sighting.destination_hash.clone();
        let now = SystemTime::now();
        self.started.runtime.peers().observe(sighting, now);
        let store = self.store();
        store
            .trust_destination(
                self.app.mesh.as_ref(),
                &destination,
                TrustOptions::default(),
                now,
            )
            .unwrap();
        store.set_person_alias(&identity, Some(name), &[]).unwrap();
        identity
    }

    async fn stop(self) {
        assert!(self.app.mesh.stop().await.unwrap());
        self.started.relay_handle.abort();
    }
}

fn grant(profiles: &[&str], concurrency: Option<u32>) -> WorkGrant {
    WorkGrant::new(
        ProfileScope::Named(profiles.iter().map(|name| name.to_string()).collect()),
        BudgetOverrides {
            concurrency,
            ..BudgetOverrides::default()
        },
        None,
        None,
        SystemTime::now(),
    )
}

/// A test runs daemon that `RunsPaths::resolve` finds while the guard is held.
async fn resolved_runs_daemon() -> (TestDaemon, EnvVarGuard) {
    let daemon = TestDaemon::start().await;
    // With no `daemon.json` a connecting client would replace the daemon as outdated.
    let info =
        serde_json::json!({ "pid": std::process::id(), "version": env!("CARGO_PKG_VERSION") });
    std::fs::write(daemon.paths().daemon_info(), info.to_string()).unwrap();
    let cache = EnvVarGuard::set(
        get_env_name("cache_dir"),
        daemon.paths().dir().parent().unwrap(),
    );
    (daemon, cache)
}

/// Gives `identity` the run group the worker makes for its tasks.
async fn make_run_group(daemon: &TestDaemon, identity: &str) {
    let group = format!("work-{}", short(identity));
    crate::runs::actions::groups::ensure_group(daemon.paths(), &group, 1)
        .await
        .unwrap();
}

/// A regular file where the runs dir belongs, so the first runs read fails.
fn break_runs_dir() -> std::path::PathBuf {
    let runs = RunsPaths::resolve().dir().to_path_buf();
    std::fs::write(&runs, "not a dir").unwrap();
    runs
}

fn done(outcome: GrantOutcome) -> String {
    match outcome {
        GrantOutcome::Done(outcome) => outcome.text.plain(),
        GrantOutcome::SavedLimitFailed { cause, .. } => {
            panic!("the limit step failed: {cause}")
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn grant_core_stores_a_new_grant_then_updates_it() {
    let _guard = TestConfigDirGuard::new("work-core-grant");
    let node = Node::start("work-core-grant", true).await;
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &node.app,
        abort: &abort,
        prompter: &crate::prompt::ScriptedPrompter::refusing(),
    };
    let bea = node.named_user("Bea");
    let first = grant(&["review-pr"], None);

    let text = done(
        work_grant_core(&cx, &bea, first.clone(), Consent::Yes)
            .await
            .unwrap(),
    );
    assert_eq!(
        text,
        "Granted Bea work: their sessions may send this machine tasks under review-pr."
    );
    assert_eq!(node.store().work_grant(&bea), Some(first));

    let second = grant(&["review-pr", "run-tests"], None);
    let text = done(
        work_grant_core(&cx, &bea, second.clone(), Consent::Yes)
            .await
            .unwrap(),
    );
    assert_eq!(
        text,
        "Updated the work grant of Bea: their sessions may send this machine tasks under review-pr, run-tests."
    );
    assert_eq!(node.store().work_grant(&bea), Some(second));

    node.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn grant_core_says_work_is_turned_off_when_the_worker_is_off() {
    let _guard = TestConfigDirGuard::new("work-core-grant-off");
    let node = Node::start("work-core-grant-off", false).await;
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &node.app,
        abort: &abort,
        prompter: &crate::prompt::ScriptedPrompter::refusing(),
    };
    let bea = node.named_user("Bea");

    let text = done(
        work_grant_core(&cx, &bea, grant(&["review-pr"], None), Consent::Yes)
            .await
            .unwrap(),
    );

    assert_eq!(
        text,
        format!(
            "Granted Bea work: their sessions may send this machine tasks under review-pr.{TURNED_OFF}"
        )
    );

    node.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn grant_core_says_how_many_run_at_once_only_when_a_group_limit_changed() {
    let _guard = TestConfigDirGuard::new("work-core-grant-limit");
    let node = Node::start("work-core-grant-limit", true).await;
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &node.app,
        abort: &abort,
        prompter: &crate::prompt::ScriptedPrompter::refusing(),
    };
    let maki = node.named_user("Maki");
    let (daemon, _cache) = resolved_runs_daemon().await;

    let text = done(
        work_grant_core(
            &cx,
            &maki,
            grant(&["review-pr", "run-tests"], Some(2)),
            Consent::Yes,
        )
        .await
        .unwrap(),
    );
    assert_eq!(
        text,
        "Granted Maki work: their sessions may send this machine tasks under review-pr, run-tests."
    );

    make_run_group(&daemon, &maki).await;
    let text = done(
        work_grant_core(
            &cx,
            &maki,
            grant(&["review-pr", "run-tests"], Some(2)),
            Consent::Yes,
        )
        .await
        .unwrap(),
    );
    assert_eq!(
        text,
        "Updated the work grant of Maki: their sessions may send this machine tasks under review-pr, run-tests. Their tasks now run 2 at a time."
    );

    node.stop().await;
}

/// A runs dir that cannot be read leaves the grant stored and comes back as data, not an
/// error; the same grant given again once the runs queue answers sets the limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_failed_limit_step_is_a_saved_grant_and_a_rerun_sets_the_limit() {
    let _guard = TestConfigDirGuard::new("work-core-grant-failed");
    let node = Node::start("work-core-grant-failed", true).await;
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &node.app,
        abort: &abort,
        prompter: &crate::prompt::ScriptedPrompter::refusing(),
    };
    let maki = node.named_user("Maki");
    let held = grant(&["review-pr"], Some(2));
    let runs = break_runs_dir();

    let outcome = work_grant_core(&cx, &maki, held.clone(), Consent::Yes)
        .await
        .unwrap();

    let GrantOutcome::SavedLimitFailed { saved, cause } = outcome else {
        panic!("the limit step went through on a runs dir that is a file");
    };
    assert_eq!(
        saved.text.plain(),
        "The work grant was saved; the run group limit was not changed"
    );
    assert!(!cause.is_empty());
    assert_eq!(node.store().work_grant(&maki), Some(held.clone()));

    std::fs::remove_file(runs).unwrap();
    let (daemon, _cache) = resolved_runs_daemon().await;
    make_run_group(&daemon, &maki).await;
    let text = done(
        work_grant_core(&cx, &maki, held, Consent::Yes)
            .await
            .unwrap(),
    );
    assert_eq!(
        text,
        "Updated the work grant of Maki: their sessions may send this machine tasks under review-pr. Their tasks now run 2 at a time."
    );

    node.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn grant_confirm_discloses_the_grant_and_refuses_label_before_note() {
    let _guard = TestConfigDirGuard::new("work-core-grant-confirm");
    let node = Node::start("work-core-grant-confirm", true).await;
    let store = node.store();
    let bea = node.named_user("Bea");
    let fresh = grant(&["review-pr"], None);
    let covers = "The grant covers review-pr with the worker's default limits.";

    let Ask { confirm, question } = work_grant_confirm(&node.app, &store, &bea, &fresh).unwrap();
    let Confirm::YesNo(text) = confirm else {
        panic!("a grant confirms with a yes or no");
    };
    assert_eq!(question, "Grant Bea work on this machine?");
    assert_eq!(text.plain(), format!("{WORK_GRANT_WARNING}\n{covers}"));

    store.set_work_grant(&bea, fresh.clone()).unwrap();
    let Ask { confirm, .. } = work_grant_confirm(&node.app, &store, &bea, &fresh).unwrap();
    assert_eq!(
        confirm.text().plain(),
        format!(
            "{WORK_GRANT_WARNING}\n{covers}\nIt replaces the work grant Bea holds now and every limit stored in it; their run group keeps its current limit unless `--concurrency` is given."
        )
    );

    let mut bad = fresh.clone();
    bad.label = Some("cod\u{7}ing".to_string());
    bad.note = Some("n".repeat(TRUST_TEXT_MAX_CHARS + 1));
    let Err(err) = work_grant_confirm(&node.app, &store, &bea, &bad) else {
        panic!("a label with a control character was disclosed");
    };
    assert!(
        err.to_string()
            .starts_with("`--label` holds a control or invisible character"),
        "{err}"
    );
    bad.label = None;
    let Err(err) = work_grant_confirm(&node.app, &store, &bea, &bad) else {
        panic!("an overlong note was disclosed");
    };
    assert!(
        err.to_string().starts_with(&format!(
            "`--note` takes at most {TRUST_TEXT_MAX_CHARS} characters"
        )),
        "{err}"
    );

    node.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn revoke_confirm_refuses_without_a_grant_and_the_core_takes_it_back() {
    let _guard = TestConfigDirGuard::new("work-core-revoke");
    let node = Node::start("work-core-revoke", true).await;
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &node.app,
        abort: &abort,
        prompter: &crate::prompt::ScriptedPrompter::refusing(),
    };
    let store = node.store();
    let bea = node.named_user("Bea");

    let Err(err) = work_revoke_confirm(&node.app, &store, &bea) else {
        panic!("a user with no grant was asked about taking it back");
    };
    assert_eq!(
        err.to_string(),
        "Bea holds no work grant, so there is nothing to take back; `.mesh work grants` lists the grants."
    );

    store
        .set_work_grant(&bea, grant(&["review-pr"], None))
        .unwrap();
    let Ask { confirm, question } = work_revoke_confirm(&node.app, &store, &bea).unwrap();
    assert_eq!(
        confirm.text().plain(),
        "This takes back the work grant of Bea: their sessions can no longer send this machine tasks."
    );
    assert_eq!(question, "Take back the work grant of Bea?");

    let outcome = work_revoke_core(&cx, &bea, Consent::Yes).unwrap();
    assert_eq!(
        outcome.text.plain(),
        "Took back the work grant of Bea; `.mesh work grant` gives one again."
    );
    assert_eq!(store.work_grant(&bea), None);

    node.stop().await;
}

/// The verb prints the done line as it always has, and a failed limit step ends it with
/// the error `apply_grant` raises, rendered the same way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn the_grant_verb_prints_the_done_line_and_fails_the_limit_step_as_before() {
    let _guard = TestConfigDirGuard::new("work-core-grant-verb");
    let _capture = capture::install();
    let _script = prompt_script::install(&[]);
    let node = Node::start("work-core-grant-verb", true).await;
    let ctx = RequestContext::new(node.app.clone(), WorkingMode::Repl);
    let bea = node.named_user("Bea");

    work_grant(&ctx, Some(&format!("{bea} --profiles review-pr --yes")))
        .await
        .unwrap();
    assert_eq!(
        capture::stdout_lines().last().map(String::as_str),
        Some("Granted Bea work: their sessions may send this machine tasks under review-pr.")
    );

    break_runs_dir();
    let before = capture::stdout_lines().len();
    let err = work_grant(
        &ctx,
        Some(&format!("{bea} --profiles review-pr --concurrency 2 --yes")),
    )
    .await
    .unwrap_err();
    let old = owner::apply_grant(
        &node.store(),
        &RunsPaths::resolve(),
        &bea,
        grant(&["review-pr"], Some(2)),
    )
    .await
    .unwrap_err();

    assert_eq!(format!("{err:#}"), format!("{old:#}"));
    assert_eq!(err.to_string(), old.to_string());
    assert!(
        capture::stdout_lines()[before..]
            .iter()
            .all(|line| !line.contains("Updated the work grant")),
        "{:?}",
        capture::stdout_lines()
    );

    node.stop().await;
}
