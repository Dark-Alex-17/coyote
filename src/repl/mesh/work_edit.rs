//! Plans, previews and writes `mesh.worker` edits in config.yaml: the worker settings and
//! its profiles. Nothing here prints; the caller shows the preview and the outcome.

use super::setup::{SETTINGS_CHANGED, config_token, refuse_unless_settable};
use super::*;
use crate::config::Config;
use crate::config::mesh_block;
use crate::config::mesh_config::{ProfileConfig, WorkerConfig};
use crate::mesh::work::grant::granted_profile_names;
use crate::mesh::work::profile_edit::{self, DiffLine, EditPlan, WorkerKey};

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TASK-2007: Me > Work opens the editors")
)]
pub(crate) const WORKER_CONFIRM_QUESTION: &str = "Write this mesh.worker change to config.yaml?";
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TASK-2007: Me > Work opens the editors")
)]
pub(crate) const WORKER_WROTE: &str =
    "Wrote the mesh.worker change to config.yaml; the old file is config.yaml.bak.";
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TASK-2007: Me > Work opens the editors")
)]
pub(crate) const WORKER_RESTART: &str = "A running worker reads these when it starts again.";

/// config.yaml as read for an edit, its `mesh.worker`, and the profiles the work grants
/// name, which a rename or remove must leave alone.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TASK-2007: Me > Work opens the editors")
)]
pub(crate) struct WorkerEdit {
    pub(crate) path: PathBuf,
    pub(crate) original: String,
    pub(crate) current: WorkerConfig,
    pub(crate) grants: Vec<(String, Vec<String>)>,
}

/// Reads config.yaml for an edit, refused where `.mesh setup` refuses. The grants come
/// from the running mesh's trust list, or from the one on disk when the mesh is off.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TASK-2007: Me > Work opens the editors")
)]
pub(crate) fn worker_edit_read(app: &AppState) -> Result<WorkerEdit> {
    let path = paths::config_file();
    refuse_unless_settable(&path)?;
    let original =
        fs::read_to_string(&path).with_context(|| format!("Failed to read {}", path.display()))?;
    let current = Config::load_from_str(&original)?.mesh.worker;
    let grants = match app.mesh.get() {
        Some(runtime) => granted_profile_names(&runtime.trust()),
        None => granted_profile_names(&TrustStore::open(&MeshPaths::from_env().config_dir)?),
    };
    Ok(WorkerEdit {
        path,
        original,
        current,
        grants,
    })
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TASK-2007: Me > Work opens the editors")
)]
pub(crate) fn profile_add(edit: &WorkerEdit, profile: ProfileConfig) -> Result<EditPlan, String> {
    profile_edit::add(&edit.current, profile).map_err(|e| e.to_string())
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TASK-2007: Me > Work opens the editors")
)]
pub(crate) fn profile_replace(
    edit: &WorkerEdit,
    profile: ProfileConfig,
) -> Result<EditPlan, String> {
    profile_edit::replace(&edit.current, profile).map_err(|e| e.to_string())
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TASK-2007: Me > Work opens the editors")
)]
pub(crate) fn profile_rename(edit: &WorkerEdit, from: &str, to: &str) -> Result<EditPlan, String> {
    profile_edit::rename(&edit.current, from, to, &edit.grants).map_err(|e| e.to_string())
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TASK-2007: Me > Work opens the editors")
)]
pub(crate) fn profile_remove(edit: &WorkerEdit, name: &str) -> Result<EditPlan, String> {
    profile_edit::remove(&edit.current, name, &edit.grants).map_err(|e| e.to_string())
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TASK-2007: Me > Work opens the editors")
)]
pub(crate) fn profile_duplicate(
    edit: &WorkerEdit,
    from: &str,
    to: &str,
) -> Result<EditPlan, String> {
    profile_edit::duplicate(&edit.current, from, to).map_err(|e| e.to_string())
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TASK-2007: Me > Work opens the editors")
)]
pub(crate) fn default_profile_set(
    edit: &WorkerEdit,
    name: Option<&str>,
) -> Result<EditPlan, String> {
    profile_edit::set_default_profile(&edit.current, name).map_err(|e| e.to_string())
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TASK-2007: Me > Work opens the editors")
)]
pub(crate) fn worker_key_set(
    edit: &WorkerEdit,
    key: WorkerKey,
    value: Option<&str>,
) -> Result<EditPlan, String> {
    profile_edit::set_worker_key(&edit.current, key, value).map_err(|e| e.to_string())
}

/// One line per diff line, each ending in a newline, marked `  `, `- ` or `+ `.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TASK-2007: Me > Work opens the editors")
)]
pub(crate) fn diff_text(diff: &[DiffLine]) -> String {
    diff.iter()
        .map(|line| match line {
            DiffLine::Kept(text) => format!("  {text}\n"),
            DiffLine::Removed(text) => format!("- {text}\n"),
            DiffLine::Added(text) => format!("+ {text}\n"),
        })
        .collect()
}

/// The plan's diff and the question, with a token naming config.yaml as the edit read it.
/// The diff quotes config text, which can hold names a peer chose.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TASK-2007: Me > Work opens the editors")
)]
pub(crate) fn worker_edit_confirm(edit: &WorkerEdit, plan: &EditPlan) -> Confirm {
    Confirm::Preview {
        token: config_token(&edit.original),
        text: NoticeText::default()
            .peer(diff_text(&plan.diff))
            .frame(format!("\n{WORKER_CONFIRM_QUESTION}")),
    }
}

/// Writes `plan` when config.yaml is still the text `edit` read and `consent` carries its
/// token, then hands the new `mesh.worker` to the session; otherwise writes nothing.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TASK-2007: Me > Work opens the editors")
)]
pub(crate) fn worker_edit_core(
    ctx: &mut RequestContext,
    edit: &WorkerEdit,
    plan: &EditPlan,
    consent: Consent,
) -> Result<CoreOutcome> {
    refuse_unless_settable(&edit.path)?;
    let now = fs::read_to_string(&edit.path)
        .with_context(|| format!("Failed to read {}", edit.path.display()))?;
    let token_matches = matches!(&consent, Consent::Token(given) if *given == config_token(&now));
    if !token_matches || now != edit.original {
        bail!(SETTINGS_CHANGED);
    }
    mesh_block::apply_worker(ctx, &edit.path, &edit.original, plan)?;
    Ok(CoreOutcome {
        text: WORKER_WROTE.into(),
        warnings: vec![NoticeText::from(WORKER_RESTART)],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::WorkingMode;
    use crate::mesh::test_support::fake_hash;
    use crate::mesh::trust::TRUST_FILE_VERSION;
    use crate::mesh::work::grant::{BudgetOverrides, ProfileScope, WorkGrant};
    use crate::sandbox::SANDBOX_ENV_FLAG;
    use crate::testing::{EnvVarGuard, TestConfigDirGuard};
    use serde_json::json;
    use serial_test::serial;
    use std::time::UNIX_EPOCH;

    const BEFORE_WORKER: &str = "\
# coyote settings
model: openai:gpt-4o # the default
mesh:
  display_name: Ada
  worker:
";

    const WORKER_BODY: &str = "    enabled: true
    profiles:
    - name: a
      macro: [\"Review {{r}}\"]
      params:
        r: {type: str}
    - name: b
      macro: [\"Fix {{r}}\"]
      params:
        r: {type: str}
";

    const AFTER_MESH: &str = "save: true # kept\n";

    fn original() -> String {
        format!("{BEFORE_WORKER}{WORKER_BODY}{AFTER_MESH}")
    }

    fn edit_of(grants: &[(&str, &[&str])]) -> WorkerEdit {
        let original = original();
        WorkerEdit {
            path: PathBuf::from("config.yaml"),
            current: Config::load_from_str(&original).unwrap().mesh.worker,
            original,
            grants: grants
                .iter()
                .map(|(holder, names)| {
                    let names = names.iter().map(|name| name.to_string()).collect();
                    (holder.to_string(), names)
                })
                .collect(),
        }
    }

    fn profile(value: serde_json::Value) -> ProfileConfig {
        serde_json::from_value(value).unwrap()
    }

    fn fix_profile(name: &str) -> ProfileConfig {
        profile(json!({
            "name": name,
            "macro": ["Fix {{r}} again"],
            "params": { "r": { "type": "str" } },
        }))
    }

    fn run_tests_profile() -> ProfileConfig {
        profile(json!({
            "name": "run-tests",
            "macro": [
                ".agent tester",
                "Check out {{branch}} and run the {{suite}} tests.",
                ".file notes.md",
                "{{prompt}}",
            ],
            "params": { "suite": { "type": "str" } },
        }))
    }

    /// config.yaml holding `original()`, with the sandbox flag unset.
    struct ConfigFile {
        _config: TestConfigDirGuard,
        _sandbox: EnvVarGuard,
        original: String,
    }

    impl ConfigFile {
        fn new() -> Self {
            let config = TestConfigDirGuard::new("work-edit");
            let original = original();
            fs::write(paths::config_file(), &original).unwrap();
            Self {
                _config: config,
                _sandbox: EnvVarGuard::unset(SANDBOX_ENV_FLAG),
                original,
            }
        }

        fn written(&self) -> String {
            fs::read_to_string(paths::config_file()).unwrap()
        }

        fn backup(&self) -> PathBuf {
            paths::config_file().with_file_name("config.yaml.bak")
        }
    }

    fn ctx() -> RequestContext {
        RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd)
    }

    fn token_of(confirm: &Confirm) -> String {
        let Confirm::Preview { token, .. } = confirm else {
            panic!("not a preview");
        };
        token.clone()
    }

    #[test]
    fn a_profile_that_does_not_compile_is_refused_with_every_error() {
        let edit = edit_of(&[]);
        let expected = "the edit would leave mesh.worker invalid:\n  mesh.worker.profiles[run-tests].macro[1] uses {{branch}}, which is not a param of this profile; declare it under params, or use prompt or work_dir\n  mesh.worker.profiles[run-tests].macro[2] runs .file, which a profile may not run; use one of .agent, .model, .role, .skill, or start a prompt line with something other than . or /";

        assert_eq!(
            profile_add(&edit, run_tests_profile()).unwrap_err(),
            expected
        );

        let mut edit = edit;
        edit.current.profiles[0].name = "run-tests".to_string();
        assert_eq!(
            profile_replace(&edit, run_tests_profile()).unwrap_err(),
            expected
        );
    }

    #[test]
    fn a_name_already_in_use_is_refused() {
        let edit = edit_of(&[]);
        let taken = "mesh.worker.profiles already has a profile named 'b'; pick another name or replace that profile";

        assert_eq!(profile_add(&edit, fix_profile("b")).unwrap_err(), taken);
        assert_eq!(profile_rename(&edit, "a", "b").unwrap_err(), taken);
        assert_eq!(profile_duplicate(&edit, "a", "b").unwrap_err(), taken);
    }

    #[test]
    fn a_profile_a_grant_names_is_not_renamed_or_removed() {
        let edit = edit_of(&[("alice", &["b"]), ("bob", &[])]);
        let in_use =
            "profile 'b' is named by the work grants of alice; take it out of those grants first";

        assert_eq!(profile_rename(&edit, "b", "c").unwrap_err(), in_use);
        assert_eq!(profile_remove(&edit, "b").unwrap_err(), in_use);
        assert!(profile_remove(&edit, "a").is_ok());
    }

    #[test]
    fn a_bad_worker_value_or_unknown_default_is_refused() {
        let edit = edit_of(&[]);

        assert_eq!(
            worker_key_set(&edit, WorkerKey::QueueMax, Some("abc")).unwrap_err(),
            "'abc' is not a valid mesh.worker.queue_max; it takes a whole number up to 4294967295"
        );
        assert_eq!(
            default_profile_set(&edit, Some("c")).unwrap_err(),
            "mesh.worker.profiles has no profile named 'c'; list the profiles for the names in use"
        );
        assert_eq!(
            default_profile_set(&edit, Some("a")).unwrap().after.default_profile,
            Some("a".to_string())
        );
    }

    #[test]
    fn a_peer_chosen_name_comes_back_in_the_refusal_as_typed() {
        let edit = edit_of(&[]);
        let name = "a\u{202E}b\u{200B}c";

        let err = profile_rename(&edit, name, "d").unwrap_err();

        assert_eq!(
            err,
            format!(
                "mesh.worker.profiles has no profile named '{name}'; list the profiles for the names in use"
            )
        );
    }

    #[test]
    fn the_diff_text_marks_each_line() {
        let diff = [
            DiffLine::Kept("enabled: true".to_string()),
            DiffLine::Removed("queue_max: 5".to_string()),
            DiffLine::Added("queue_max: 6".to_string()),
        ];

        assert_eq!(
            diff_text(&diff),
            "  enabled: true\n- queue_max: 5\n+ queue_max: 6\n"
        );
    }

    #[test]
    fn the_confirm_quotes_the_diff_as_peer_text_then_asks() {
        let edit = edit_of(&[]);
        let root = "/srv/\u{202E}work\u{200B}";
        let plan = worker_key_set(&edit, WorkerKey::WorkRoot, Some(root)).unwrap();

        let confirm = worker_edit_confirm(&edit, &plan);

        assert_eq!(token_of(&confirm), config_token(&edit.original));
        let diff = diff_text(&plan.diff);
        assert!(diff.contains("  enabled: true\n"), "{diff}");
        assert!(diff.contains("+ work_root: "), "{diff}");
        assert_eq!(
            confirm.text(),
            &NoticeText::default()
                .peer(diff)
                .frame(format!("\n{WORKER_CONFIRM_QUESTION}"))
        );
        assert!(
            confirm
                .text()
                .plain()
                .ends_with(&format!("\n\n{WORKER_CONFIRM_QUESTION}"))
        );
    }

    #[test]
    #[serial]
    fn reading_refuses_without_a_config_file() {
        let _config = TestConfigDirGuard::new("work-edit-missing");
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let expected = refuse_unless_settable(&paths::config_file())
            .unwrap_err()
            .to_string();

        let err = worker_edit_read(&AppState::test_default())
            .err()
            .unwrap()
            .to_string();

        assert_eq!(err, expected);
        assert!(err.starts_with("There is no config file at "), "{err}");
    }

    #[test]
    #[serial]
    fn reading_takes_the_worker_and_the_grants_from_the_trust_list_on_disk() {
        let file = ConfigFile::new();
        let config_dir = paths::config_dir();
        let alice = fake_hash(0x11);
        let ts = "2023-11-14T22:13:20Z";
        fs::create_dir_all(config_dir.join("mesh")).unwrap();
        fs::write(
            config_dir.join("mesh").join("trust.yaml"),
            format!(
                "version: {TRUST_FILE_VERSION}\nidentities:\n  {alice}:\n    added_at: {ts}\n    last_seen_at: {ts}\n    note: null\n    all_destinations: false\n"
            ),
        )
        .unwrap();
        let store = TrustStore::open(&config_dir).unwrap();
        store.set_person_alias(&alice, Some("alice"), &[]).unwrap();
        let grant = WorkGrant::new(
            ProfileScope::Named(vec!["b".to_string()]),
            BudgetOverrides::default(),
            None,
            None,
            UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000),
        );
        store.set_work_grant(&alice, grant).unwrap();

        let edit = worker_edit_read(&AppState::test_default()).unwrap();

        assert_eq!(edit.path, paths::config_file());
        assert_eq!(edit.original, file.original);
        assert_eq!(
            edit.current,
            Config::load_from_str(&file.original).unwrap().mesh.worker
        );
        assert_eq!(
            edit.grants,
            [("alice".to_string(), vec!["b".to_string()])]
        );
        assert_eq!(
            profile_remove(&edit, "b").unwrap_err(),
            "profile 'b' is named by the work grants of alice; take it out of those grants first"
        );
    }

    #[test]
    #[serial]
    fn a_stale_token_or_a_plain_yes_writes_nothing() {
        let file = ConfigFile::new();
        let mut ctx = ctx();
        let edit = worker_edit_read(&ctx.app).unwrap();
        let plan = profile_add(&edit, fix_profile("c")).unwrap();

        for consent in [Consent::Token("stale".to_string()), Consent::Yes] {
            let err = worker_edit_core(&mut ctx, &edit, &plan, consent)
                .err()
                .unwrap();
            assert_eq!(err.to_string(), SETTINGS_CHANGED);
        }

        assert_eq!(file.written(), file.original);
        assert!(!file.backup().exists());
        assert_eq!(ctx.app.config.mesh.worker, WorkerConfig::default());
    }

    #[test]
    #[serial]
    fn a_config_changed_after_the_read_is_refused_and_left_alone() {
        let file = ConfigFile::new();
        let mut ctx = ctx();
        let edit = worker_edit_read(&ctx.app).unwrap();
        let plan = profile_add(&edit, fix_profile("c")).unwrap();
        let token = token_of(&worker_edit_confirm(&edit, &plan));
        let edited = format!("{}# edited\n", file.original);
        fs::write(paths::config_file(), &edited).unwrap();

        let err = worker_edit_core(&mut ctx, &edit, &plan, Consent::Token(token))
            .err()
            .unwrap();

        assert_eq!(err.to_string(), SETTINGS_CHANGED);
        assert_eq!(file.written(), edited);
        assert!(!file.backup().exists());
    }

    #[test]
    #[serial]
    fn the_confirmed_edit_is_written_with_a_backup_and_handed_to_the_session() {
        let file = ConfigFile::new();
        let mut ctx = ctx();
        let edit = worker_edit_read(&ctx.app).unwrap();
        let root = "/srv/\u{202E}work\u{200B}";
        let plan = worker_key_set(&edit, WorkerKey::WorkRoot, Some(root)).unwrap();
        let token = token_of(&worker_edit_confirm(&edit, &plan));

        let outcome = worker_edit_core(&mut ctx, &edit, &plan, Consent::Token(token)).unwrap();

        assert_eq!(outcome.text.plain(), WORKER_WROTE);
        assert_eq!(outcome.warnings, [NoticeText::from(WORKER_RESTART)]);
        assert_eq!(ctx.app.config.mesh.worker, plan.after);
        assert_eq!(
            ctx.app.config.mesh.worker.work_root,
            Some(PathBuf::from(root))
        );
        let written = file.written();
        assert!(written.starts_with(BEFORE_WORKER), "{written}");
        assert!(written.ends_with(AFTER_MESH), "{written}");
        assert_eq!(
            Config::load_from_str(&written).unwrap().mesh.worker,
            plan.after
        );
        assert_eq!(fs::read_to_string(file.backup()).unwrap(), file.original);
    }
}
