#![cfg(unix)]

use super::super::Tab;
use super::super::actions::Target;
use super::super::fixtures;
use super::super::tabs::{Enter, spec};
use super::super::tree::{MeRow, RowKey};
use crate::config::AppState;
use crate::config::mesh_config::EnvoyMemoryConfig;
use crate::mesh::envoy_sessions::{EnvoyRole, EnvoySessions, EnvoyTurn, TEST_DESTINATION};
use crate::mesh::identity;
use crate::mesh::test_support::{StartedRuntime, started_runtime};
use crate::prompt::{PromptAnswer, ScriptedPrompter};
use crate::repl::mesh::{Confirm, CoreCx, CoreOutcome, rotate_identity_confirm};
use crate::testing::TestConfigDirGuard;
use crate::tui::popups::run::CoreJob;
use crate::utils::create_abort_signal;
use anyhow::Result;
use serial_test::serial;
use std::fs;
use std::sync::Arc;
use std::time::SystemTime;

const IDENTITY: &str = "0123456789abcdef0123456789abcdef";

/// A running node installed in an app, which is all a Me job reads.
struct Node {
    started: StartedRuntime,
    app: Arc<AppState>,
}

impl Node {
    async fn start(tag: &str) -> Self {
        let started = started_runtime(tag).await;
        let app = AppState::test_with(|_| {});
        app.mesh.install(started.runtime.clone()).unwrap();
        Self { started, app }
    }

    async fn run(&self, job: CoreJob, prompter: &ScriptedPrompter) -> Result<CoreOutcome> {
        run(&self.app, job, prompter).await
    }

    async fn stop(self) {
        assert!(self.app.mesh.stop().await.unwrap());
        self.started.relay_handle.abort();
    }
}

async fn run(app: &AppState, job: CoreJob, prompter: &ScriptedPrompter) -> Result<CoreOutcome> {
    let abort = create_abort_signal();
    job(CoreCx {
        app,
        abort: &abort,
        prompter,
    })
    .await
}

/// The job the Me tab's table gives `key` with `row` highlighted.
fn job(key: &str, row: MeRow) -> CoreJob {
    let view = fixtures::view();
    let row = RowKey::Me(row);
    let target = Target {
        key: Some(&row),
        view: &view,
        now: fixtures::now(),
    };
    let action = (spec(Tab::Me).actions)()
        .iter()
        .find(|action| action.key == key)
        .unwrap_or_else(|| panic!("no Me action takes {key}"));
    (action.job)(&target).unwrap_or_else(|| panic!("{key} runs no job on {row:?}"))
}

/// The core Enter runs on `row`.
fn enter(row: MeRow) -> CoreJob {
    let view = fixtures::view();
    let row = RowKey::Me(row);
    let target = Target {
        key: Some(&row),
        view: &view,
        now: fixtures::now(),
    };
    match (spec(Tab::Me).on_enter)(&target) {
        Some(Enter::Run(job)) => job,
        _ => panic!("Enter runs no core on {row:?}"),
    }
}

fn typed(text: &str) -> ScriptedPrompter {
    ScriptedPrompter::new(vec![PromptAnswer::Text(text.to_string())])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn o_sets_the_typed_objective_and_shift_o_clears_it() {
    let _guard = TestConfigDirGuard::new("me-live-objective");
    let node = Node::start("me-live-objective").await;

    node.run(job("o", MeRow::Card), &typed("ship the parser"))
        .await
        .unwrap();
    assert_eq!(
        node.app
            .mesh
            .objective_override()
            .as_deref()
            .map(String::as_str),
        Some("ship the parser")
    );

    node.run(job("O", MeRow::Card), &ScriptedPrompter::refusing())
        .await
        .unwrap();
    assert_eq!(node.app.mesh.objective_override(), None);
    node.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn n_sets_the_typed_note_and_x_clears_it() {
    let _guard = TestConfigDirGuard::new("me-live-note");
    let node = Node::start("me-live-note").await;

    node.run(job("N", MeRow::Envoy), &typed("back at 3"))
        .await
        .unwrap();
    assert_eq!(
        node.app.mesh.user_brief().as_deref().map(String::as_str),
        Some("back at 3")
    );

    node.run(job("X", MeRow::Envoy), &ScriptedPrompter::refusing())
        .await
        .unwrap();
    assert_eq!(node.app.mesh.user_brief(), None);
    node.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn f_forgets_what_the_envoy_remembers_only_once_agreed() {
    let _guard = TestConfigDirGuard::new("me-live-forget");
    let node = Node::start("me-live-forget").await;
    let cache_dir = node.started.runtime.cache_dir().to_path_buf();
    let enabled = EnvoyMemoryConfig {
        enabled: true,
        ..Default::default()
    };
    EnvoySessions::open(&cache_dir, "inst-a", &enabled)
        .unwrap()
        .save(
            IDENTITY,
            TEST_DESTINATION,
            "a-first",
            vec![EnvoyTurn {
                role: EnvoyRole::User,
                text: "where were we?".into(),
                answered_by: None,
                correlation: None,
                interim: false,
            }],
            SystemTime::now(),
        )
        .unwrap();
    let remembered = || {
        !EnvoySessions::remembered_everywhere(&cache_dir, &node.app.config.mesh.envoy_memory)
            .unwrap()
            .is_empty()
    };
    let prompter = ScriptedPrompter::new(vec![
        PromptAnswer::Confirmed(false),
        PromptAnswer::Confirmed(true),
    ]);

    node.run(job("F", MeRow::Envoy), &prompter).await.unwrap();
    assert_eq!(prompter.requests().len(), 1);
    assert!(remembered());

    node.run(job("F", MeRow::Envoy), &prompter).await.unwrap();
    assert_eq!(prompter.requests().len(), 2);
    assert!(!remembered());
    node.stop().await;
}

/// The core refuses to rotate while the mesh is on, so the app has no node.
#[tokio::test]
#[serial]
async fn r_rotates_the_key_only_on_the_token_for_it() {
    let _guard = TestConfigDirGuard::new("me-live-rotate");
    let app = AppState::test_default();
    let path = identity::identity_path();
    identity::load_or_mint_identity(&path).unwrap();
    let before = fs::read(&path).unwrap();
    let abort = create_abort_signal();
    let refusing = ScriptedPrompter::refusing();
    let Confirm::Typed { token, .. } = rotate_identity_confirm(&CoreCx {
        app: &app,
        abort: &abort,
        prompter: &refusing,
    })
    .unwrap() else {
        panic!("rotating asks for a typed token");
    };

    let wrong = run(&app, job("R", MeRow::Key), &typed("rotate-nope")).await;
    assert!(wrong.is_err());
    assert_eq!(fs::read(&path).unwrap(), before);

    run(&app, job("R", MeRow::Key), &typed(&token))
        .await
        .unwrap();
    assert_ne!(fs::read(&path).unwrap(), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn enter_on_the_envoy_and_the_settings_runs_the_core_that_shows_them() {
    let _guard = TestConfigDirGuard::new("me-live-enter");
    let node = Node::start("me-live-enter").await;
    for row in [MeRow::Envoy, MeRow::Settings] {
        let outcome = node
            .run(enter(row), &ScriptedPrompter::refusing())
            .await
            .unwrap();
        assert!(!outcome.text.plain().is_empty(), "{row:?}");
        assert!(outcome.warnings.is_empty(), "{row:?}");
    }
    node.stop().await;
}
