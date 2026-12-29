#![cfg(unix)]

use super::super::actions::Target;
use super::super::tabs::shares::actions;
use super::super::tree::RowKey;
use super::{ShareKind, load};
use crate::config::AppState;
use crate::mesh::shares::ShareLocations;
use crate::mesh::test_support::{StartedRuntime, TempDir, snapshot_fixture, started_runtime};
use crate::prompt::{PromptAnswer, ScriptedPrompter};
use crate::repl::mesh::{CoreCx, MatchBound, share_matches};
use crate::testing::TestConfigDirGuard;
use crate::utils::create_abort_signal;
use anyhow::Result;
use serial_test::serial;
use std::fs;
use std::sync::Arc;
use std::time::SystemTime;

const DOCS: &str = "version: 1\nallow:\n- pattern: docs/**\n";

/// A running node whose share root is a temp directory holding `files`, with
/// `docs/**` allowed in the global share file.
struct ShareRoot {
    _guard: TestConfigDirGuard,
    _root: TempDir,
    started: StartedRuntime,
    app: Arc<AppState>,
    locations: ShareLocations,
}

impl ShareRoot {
    async fn start(tag: &str, files: &[&str]) -> Self {
        let guard = TestConfigDirGuard::new(tag);
        let root = TempDir::new(&format!("{tag}-root"));
        for file in files {
            let path = root.path.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, file).unwrap();
        }
        let started = started_runtime(tag).await;
        let app = AppState::test_with(|_| {});
        app.mesh.install(started.runtime.clone()).unwrap();
        let mut snapshot = snapshot_fixture();
        snapshot.cwd = root.path.clone();
        app.mesh.publish(snapshot);
        let (_, locations) = app
            .mesh
            .share_locations(
                || app.config.mesh.fetch.inbox_dir(),
                |cache_dir| app.config.mesh.worker.work_root_in(cache_dir),
            )
            .unwrap();
        fs::create_dir_all(locations.global.parent().unwrap()).unwrap();
        fs::write(&locations.global, DOCS).unwrap();
        Self {
            _guard: guard,
            _root: root,
            started,
            app,
            locations,
        }
    }

    /// Both share files as they stand, the global one first.
    fn share_text(&self) -> String {
        [&self.locations.global, &self.locations.workspace]
            .into_iter()
            .filter_map(|file| fs::read_to_string(file).ok())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Runs the job of the My shares action keyed `key` on a fresh load, with
    /// `row` highlighted and `answers` scripted.
    async fn run(&self, key: &str, row: Option<RowKey>, answers: Vec<PromptAnswer>) -> Result<()> {
        let view = load(&self.app).await.unwrap();
        let target = Target {
            key: row.as_ref(),
            view: &view,
            now: SystemTime::now(),
        };
        let spec = actions()
            .iter()
            .find(|spec| spec.key == key)
            .expect("My shares offers the action");
        let job = (spec.job)(&target).expect("the action has a job");
        let prompter = ScriptedPrompter::new(answers);
        let abort = create_abort_signal();
        job(CoreCx {
            app: &self.app,
            abort: &abort,
            prompter: &prompter,
        })
        .await
        .map(drop)
    }

    async fn stop(self) {
        assert!(self.app.mesh.stop().await.unwrap());
        self.started.relay_handle.abort();
    }
}

/// The pattern is asked, then the core's preview; only a yes to the preview
/// writes the rule.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn allow_and_deny_write_the_rule_only_once_the_preview_is_agreed() {
    let root = ShareRoot::start("tui-shares-live-write", &["notes/a.md", "src/vault/k"]).await;
    for (key, pattern) in [("a", "notes/*.md"), ("D", "src/vault/*")] {
        let before = root.share_text();
        let answers = |yes| {
            vec![
                PromptAnswer::Text(pattern.to_string()),
                PromptAnswer::Confirmed(yes),
            ]
        };

        root.run(key, None, answers(false)).await.unwrap();
        assert_eq!(root.share_text(), before, "{key}");

        root.run(key, None, answers(true)).await.unwrap();
        assert!(root.share_text().contains(pattern), "{key}");
        let rules = load(&root.app).await.unwrap().shares.rules;
        assert!(
            rules.iter().any(|rule| matches!(
                &rule.kind,
                ShareKind::Allow { pattern: held, .. } | ShareKind::Deny { pattern: held }
                    if held == pattern
            )),
            "{key}"
        );
    }
    root.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn unshare_removes_the_rule_only_once_agreed() {
    let root = ShareRoot::start("tui-shares-live-unshare", &["docs/a.md"]).await;
    let docs = Some(RowKey::Share(Some(0)));

    root.run("u", docs.clone(), vec![PromptAnswer::Confirmed(false)])
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(&root.locations.global).unwrap(), DOCS);

    root.run("u", docs, vec![PromptAnswer::Confirmed(true)])
        .await
        .unwrap();
    assert!(!root.share_text().contains("docs/**"));
    assert!(load(&root.app).await.unwrap().shares.rules.is_empty());
    root.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn share_matches_counts_every_match_and_keeps_the_first_in_path_order() {
    let root = ShareRoot::start(
        "tui-shares-live-matches",
        &[
            "docs/c.md",
            "docs/a.md",
            "docs/deep/d.md",
            "docs/b.md",
            "src/x.rs",
        ],
    )
    .await;

    let matches = share_matches(&root.app, "docs/**", 2).unwrap();

    assert_eq!(matches.count, 4);
    assert_eq!(matches.bound, MatchBound::Exact);
    assert_eq!(matches.paths, ["docs/a.md", "docs/b.md"]);
    assert!(share_matches(&root.app, "/docs/**", 2).is_err());
    root.stop().await;
}
