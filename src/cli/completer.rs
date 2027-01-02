use crate::client::oauth::list_oauth_capable_clients;
use crate::client::{ModelType, list_models};
use crate::config::paths;
use crate::config::{
    AppConfig, Config, labeled_session_names, list_agents_for_humans, sanitize_display_text,
    session_scope_dirs,
};
use crate::runs::completion;
use crate::runs::model::RunRecord;
use crate::vault::Vault;
use clap_complete::{CompletionCandidate, Shell, generate};
use clap_complete_nushell::Nushell;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::{env, fs};

const COYOTE_CLI_NAME: &str = "coyote";

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum ShellCompletion {
    Bash,
    Elvish,
    Fish,
    PowerShell,
    Zsh,
    Nushell,
}

impl ShellCompletion {
    pub fn generate_completions(self, cmd: &mut clap::Command) {
        match self {
            Self::Bash => generate(Shell::Bash, cmd, COYOTE_CLI_NAME, &mut io::stdout()),
            Self::Elvish => generate(Shell::Elvish, cmd, COYOTE_CLI_NAME, &mut io::stdout()),
            Self::Fish => generate(Shell::Fish, cmd, COYOTE_CLI_NAME, &mut io::stdout()),
            Self::PowerShell => {
                generate(Shell::PowerShell, cmd, COYOTE_CLI_NAME, &mut io::stdout())
            }
            Self::Zsh => generate(Shell::Zsh, cmd, COYOTE_CLI_NAME, &mut io::stdout()),
            Self::Nushell => generate(Nushell, cmd, COYOTE_CLI_NAME, &mut io::stdout()),
        }
    }
}

pub(super) fn model_completer(current: &OsStr) -> Vec<CompletionCandidate> {
    let cur = current.to_string_lossy();
    match load_app_config_for_completion() {
        Ok(app_config) => list_models(&app_config, ModelType::Chat)
            .into_iter()
            .filter(|&m| m.id().starts_with(&*cur))
            .map(|m| CompletionCandidate::new(m.id()))
            .collect(),
        Err(_) => vec![],
    }
}

fn load_app_config_for_completion() -> anyhow::Result<AppConfig> {
    let h = tokio::runtime::Handle::try_current().ok();
    let cfg = match h {
        Some(handle) => tokio::task::block_in_place(|| {
            handle.block_on(Config::load_with_interpolation(true, true))
        })?,
        None => {
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(Config::load_with_interpolation(true, true))?
        }
    };
    AppConfig::from_config(cfg)
}

pub(super) fn role_completer(current: &OsStr) -> Vec<CompletionCandidate> {
    let cur = current.to_string_lossy();
    paths::list_roles(true)
        .into_iter()
        .filter(|r| r.starts_with(&*cur))
        .map(CompletionCandidate::new)
        .collect()
}

pub(super) fn agent_completer(current: &OsStr) -> Vec<CompletionCandidate> {
    let cur = current.to_string_lossy();
    list_agents_for_humans()
        .into_iter()
        .filter(|listing| listing.name.starts_with(&*cur))
        .map(|listing| {
            let help = listing.help_option().map(Into::into);
            CompletionCandidate::new(listing.name).help(help)
        })
        .collect()
}

pub(super) fn rag_completer(current: &OsStr) -> Vec<CompletionCandidate> {
    let cur = current.to_string_lossy();
    paths::list_rags()
        .into_iter()
        .filter(|r| r.starts_with(&*cur))
        .map(CompletionCandidate::new)
        .collect()
}

pub(super) fn macro_completer(current: &OsStr) -> Vec<CompletionCandidate> {
    let cur = current.to_string_lossy();
    paths::list_macros()
        .into_iter()
        .filter(|m| m.starts_with(&*cur))
        .map(CompletionCandidate::new)
        .collect()
}

pub(super) fn bundle_completer(current: &OsStr) -> Vec<CompletionCandidate> {
    let cur = current.to_string_lossy();
    crate::config::installed_bundle_names()
        .into_iter()
        .filter(|b| b.starts_with(&*cur))
        .map(CompletionCandidate::new)
        .collect()
}

fn extract_agent_from_args() -> Option<String> {
    extract_agent_from_args_in(env::args())
}

fn extract_agent_from_args_in<I: IntoIterator<Item = String>>(args: I) -> Option<String> {
    let args: Vec<String> = args.into_iter().collect();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];

        if let Some(value) = arg.strip_prefix("--agent=") {
            return Some(value.to_string());
        }

        if (arg == "--agent" || arg == "-a") && i + 1 < args.len() {
            return Some(args[i + 1].clone());
        }

        i += 1;
    }
    None
}

pub(super) fn session_completer(current: &OsStr) -> Vec<CompletionCandidate> {
    session_candidates(
        &current.to_string_lossy(),
        extract_agent_from_args().as_deref(),
    )
}

fn session_candidates(cur: &str, agent: Option<&str>) -> Vec<CompletionCandidate> {
    if let Some(name) = agent
        && crate::graph::agent_has_graph(name)
        && !crate::graph::graph_supports_sessions(name)
    {
        return vec![];
    }
    let (workspace_dir, global_dir) = session_scope_dirs(agent);
    labeled_session_names(&workspace_dir, &global_dir)
        .into_iter()
        .filter(|(name, _)| name.starts_with(cur))
        .map(|(name, scope)| {
            CompletionCandidate::new(sanitize_display_text(&name))
                .help(Some(scope.to_string().into()))
        })
        .collect()
}

pub(super) fn run_group_completer(current: &OsStr) -> Vec<CompletionCandidate> {
    let cur = current.to_string_lossy();
    completion::group_names()
        .into_iter()
        .filter(|name| name.starts_with(&*cur))
        .map(CompletionCandidate::new)
        .collect()
}

pub(super) fn run_id_completer(current: &OsStr) -> Vec<CompletionCandidate> {
    run_id_candidates(current, |_| true)
}

pub(super) fn unfinished_run_id_completer(current: &OsStr) -> Vec<CompletionCandidate> {
    run_id_candidates(current, |run| !run.status.is_finished())
}

fn run_id_candidates(
    current: &OsStr,
    filter: impl Fn(&RunRecord) -> bool,
) -> Vec<CompletionCandidate> {
    let cur = current.to_string_lossy();
    completion::run_ids(filter)
        .into_iter()
        .map(|(id, task)| (id.to_string(), task))
        .filter(|(id, _)| id.starts_with(&*cur))
        .map(|(id, task)| CompletionCandidate::new(id).help(Some(task.into())))
        .collect()
}

pub(super) fn mcp_server_completer(current: &OsStr) -> Vec<CompletionCandidate> {
    let cur = current.to_string_lossy();
    mcp_servers_in(&paths::mcp_config_file())
        .into_iter()
        .filter(|(_, v)| {
            v.get("type")
                .and_then(|t| t.as_str())
                .map(|t| t == "http" || t == "sse")
                .unwrap_or(false)
        })
        .filter(|(k, _)| k.starts_with(&*cur))
        .map(|(k, _)| CompletionCandidate::new(k))
        .collect()
}

pub(super) fn mcp_any_server_completer(current: &OsStr) -> Vec<CompletionCandidate> {
    let cur = current.to_string_lossy();
    let files = std::iter::once(paths::mcp_config_file()).chain(paths::workspace_mcp_config_file());
    files
        .flat_map(|file| mcp_servers_in(&file).into_iter().map(|(name, _)| name))
        .filter(|name| name.starts_with(&*cur))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(CompletionCandidate::new)
        .collect()
}

fn mcp_servers_in(file: &Path) -> serde_json::Map<String, serde_json::Value> {
    fs::read_to_string(file)
        .ok()
        .and_then(|content| serde_json::from_str::<serde_json::Value>(&content).ok())
        .and_then(|mut json| match json.get_mut("mcpServers")?.take() {
            serde_json::Value::Object(servers) => Some(servers),
            _ => None,
        })
        .unwrap_or_default()
}

pub(super) fn oauth_client_completer(current: &OsStr) -> Vec<CompletionCandidate> {
    let cur = current.to_string_lossy();
    match load_app_config_for_completion() {
        Ok(app_config) => list_oauth_capable_clients(&app_config.clients)
            .into_iter()
            .filter(|name| name.starts_with(&*cur))
            .map(CompletionCandidate::new)
            .collect(),
        Err(_) => vec![],
    }
}

pub(super) fn secrets_completer(current: &OsStr) -> Vec<CompletionCandidate> {
    let cur = current.to_string_lossy();
    match load_app_config_for_completion() {
        Ok(app_config) => match Vault::init(&app_config) {
            Ok(vault) => vault
                .list_secrets(false)
                .unwrap_or_default()
                .into_iter()
                .filter(|s| s.starts_with(&*cur))
                .map(CompletionCandidate::new)
                .collect(),
            Err(_) => vec![],
        },
        Err(_) => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::default_sessions_dir;
    use crate::config::reserved_agents::{BuiltinSourceGuard, FixedDirSource};
    use crate::testing::{EnvVarGuard, TestConfigDirGuard};
    use serial_test::serial;
    use std::path::Path;
    use std::sync::Arc;

    fn candidate_names(candidates: &[CompletionCandidate]) -> Vec<String> {
        candidates
            .iter()
            .map(|c| c.get_value().to_string_lossy().into_owned())
            .collect()
    }

    fn write_session(dir: &Path, name: &str) {
        let sessions = dir.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        fs::write(sessions.join(format!("{name}.yaml")), "").unwrap();
    }

    fn seed(dir: &Path, name: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(format!("{name}.yaml")), "model: x\n").unwrap();
    }

    fn labeled(candidates: Vec<CompletionCandidate>) -> Vec<(String, Option<String>)> {
        candidates
            .into_iter()
            .map(|c| {
                (
                    c.get_value().to_string_lossy().into_owned(),
                    c.get_help().map(|h| h.to_string()),
                )
            })
            .collect()
    }

    #[test]
    #[serial]
    fn agent_completer_lists_builtin_envoy_with_marker() {
        let _guard = TestConfigDirGuard::new("completer-envoy");

        let candidates = agent_completer(OsStr::new(""));

        let envoy = candidates
            .iter()
            .find(|c| c.get_value() == "envoy")
            .expect("envoy candidate");
        let help = envoy.get_help().expect("envoy help").to_string();
        assert!(help.contains("(built-in)"), "{help}");
    }

    #[test]
    #[serial]
    fn agent_completer_filters_by_prefix() {
        let _guard = TestConfigDirGuard::new("completer-prefix");

        assert_eq!(
            candidate_names(&agent_completer(OsStr::new("env"))),
            vec!["envoy".to_string()]
        );
        assert!(agent_completer(OsStr::new("zzz")).is_empty());
    }

    #[test]
    #[serial]
    fn oauth_client_completer_offers_only_the_oauth_clients() {
        let _guard = TestConfigDirGuard::new("completer-oauth");
        fs::write(
            paths::config_file(),
            "model: keyed:test-chat\nclients:\n  - type: claude\n    name: work\n    auth: oauth\n  - type: claude\n    name: keyed\n    api_key: sk-test\n    models:\n      - name: test-chat\n  - type: claude\n    name: home\n    auth: oauth\n",
        )
        .unwrap();

        assert_eq!(
            candidate_names(&oauth_client_completer(OsStr::new(""))),
            ["work", "home"]
        );
        assert_eq!(
            candidate_names(&oauth_client_completer(OsStr::new("h"))),
            ["home"]
        );
    }

    #[test]
    #[serial]
    fn session_completer_labels_scope_and_prefers_workspace() {
        let _guard = TestConfigDirGuard::new("cli-session-completer");
        seed(&paths::workspace_sessions_dir(), "both");
        seed(&default_sessions_dir(), "both");
        seed(&default_sessions_dir(), "only-global");
        seed(&paths::workspace_sessions_dir(), "only-ws");

        assert_eq!(
            labeled(session_completer(OsStr::new(""))),
            vec![
                ("both".to_string(), Some("workspace".to_string())),
                ("only-ws".to_string(), Some("workspace".to_string())),
                ("only-global".to_string(), Some("global".to_string())),
            ]
        );
        assert_eq!(
            labeled(session_completer(OsStr::new("on"))),
            vec![
                ("only-ws".to_string(), Some("workspace".to_string())),
                ("only-global".to_string(), Some("global".to_string())),
            ]
        );
    }

    #[test]
    #[serial]
    fn session_candidates_never_list_shadow_reserved_dir() {
        let _guard = TestConfigDirGuard::new("completer-shadow-sessions");
        write_session(&paths::agents_data_dir().join("envoy"), "leak");

        let names = candidate_names(&session_candidates("", Some("envoy")));

        assert!(!names.contains(&"leak".to_string()), "got: {names:?}");
    }

    #[test]
    #[serial]
    fn session_candidates_list_registered_builtin_sessions() {
        let guard = TestConfigDirGuard::new("completer-builtin-sessions");
        write_session(&paths::agents_data_dir().join("envoy"), "leak");
        let dir = guard.path.join("builtin-envoy");
        write_session(&dir, "real");
        let _source = BuiltinSourceGuard::new(Arc::new(FixedDirSource(dir)));

        let names = candidate_names(&session_candidates("", Some("Envoy")));

        assert_eq!(names, vec!["real".to_string()]);
    }

    #[test]
    #[serial]
    fn session_candidates_list_user_agent_sessions() {
        let _guard = TestConfigDirGuard::new("completer-user-sessions");
        write_session(&paths::agents_data_dir().join("other"), "mine");
        write_session(&paths::agents_data_dir().join("other"), "yours");

        let mut names = candidate_names(&session_candidates("", Some("other")));
        names.sort();
        assert_eq!(names, vec!["mine".to_string(), "yours".to_string()]);

        assert_eq!(
            candidate_names(&session_candidates("m", Some("other"))),
            vec!["mine".to_string()]
        );
    }

    #[test]
    #[serial]
    fn session_candidates_use_the_agent_scope_dirs() {
        let _guard = TestConfigDirGuard::new("cli-agent-session-completer");
        let _agent_data_dir = EnvVarGuard::unset("A_DATA_DIR");
        seed(&paths::workspace_agent_sessions_dir("a"), "both");
        seed(&paths::agent_sessions_dir("a"), "both");
        seed(&paths::agent_sessions_dir("a"), "agent-global");
        seed(&default_sessions_dir(), "plain-global");

        assert_eq!(
            labeled(session_candidates("", Some("a"))),
            vec![
                ("both".to_string(), Some("workspace".to_string())),
                ("agent-global".to_string(), Some("global".to_string())),
            ]
        );
        assert_eq!(
            labeled(session_candidates("", None)),
            vec![("plain-global".to_string(), Some("global".to_string()))]
        );
    }

    #[test]
    #[serial]
    fn session_candidates_include_nested_sessions() {
        let _guard = TestConfigDirGuard::new("cli-nested-session-completer");
        let _agent_data_dir = EnvVarGuard::unset("ONCALL_DATA_DIR");
        let sessions = paths::agent_sessions_dir("oncall");
        seed(&sessions.join("oncall"), "incident-1");
        seed(&sessions, "triage");

        assert_eq!(
            labeled(session_candidates("onc", Some("oncall"))),
            vec![("oncall/incident-1".to_string(), Some("global".to_string()))]
        );
        assert_eq!(
            labeled(session_candidates("", Some("oncall"))),
            vec![
                ("oncall/incident-1".to_string(), Some("global".to_string())),
                ("triage".to_string(), Some("global".to_string())),
            ]
        );
    }

    fn seed_graph_agent(name: &str, session_block: &str) {
        let agent_dir = paths::agent_data_dir(name);
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("graph.yaml"),
            format!("name: {name}\n{session_block}start: e\nnodes:\n  e:\n    type: end\n"),
        )
        .unwrap();
    }

    #[test]
    #[serial]
    fn session_candidates_follow_the_graph_agent_session_block() {
        let _guard = TestConfigDirGuard::new("cli-graph-session-completer");
        let _blockless_data_dir = EnvVarGuard::unset("BLOCKLESS_DATA_DIR");
        let _block_data_dir = EnvVarGuard::unset("BLOCK_DATA_DIR");
        seed_graph_agent("blockless", "");
        seed_graph_agent("block", "session:\n  chat:\n    instructions: hi\n");
        for agent in ["blockless", "block"] {
            seed(&paths::workspace_agent_sessions_dir(agent), "ws");
            seed(&paths::agent_sessions_dir(agent), "global");
        }

        assert_eq!(labeled(session_candidates("", Some("blockless"))), vec![]);
        assert_eq!(
            labeled(session_candidates("", Some("block"))),
            vec![
                ("ws".to_string(), Some("workspace".to_string())),
                ("global".to_string(), Some("global".to_string())),
            ]
        );
    }

    #[test]
    fn extract_agent_from_args_in_reads_both_flag_forms() {
        fn args(s: &str) -> Vec<String> {
            s.split_whitespace().map(str::to_string).collect()
        }
        assert_eq!(
            extract_agent_from_args_in(args("coyote --agent a --session x")),
            Some("a".to_string())
        );
        assert_eq!(
            extract_agent_from_args_in(args("coyote -a b")),
            Some("b".to_string())
        );
        assert_eq!(
            extract_agent_from_args_in(args("coyote --agent=c")),
            Some("c".to_string())
        );
        assert_eq!(extract_agent_from_args_in(args("coyote --agent")), None);
        assert_eq!(extract_agent_from_args_in(args("coyote --session x")), None);
    }

    #[test]
    #[serial]
    fn config_dir_guard_clears_and_restores_the_sessions_dir_override() {
        let key = crate::utils::get_env_name("sessions_dir");
        let junk = std::path::PathBuf::from("/nonexistent/junk-sessions");
        let _outer = EnvVarGuard::set(&key, &junk);
        {
            let guard = TestConfigDirGuard::new("cli-sessions-dir-guard");
            assert!(default_sessions_dir().starts_with(&guard.path));
        }
        assert_eq!(default_sessions_dir(), junk);
    }

    #[test]
    #[serial]
    fn runs_submit_offers_what_the_shell_completers_offer() {
        let _guard = TestConfigDirGuard::new("completer-runs-submit");
        fs::create_dir_all(paths::roles_dir()).unwrap();
        fs::write(paths::role_file("reviewer"), "Review.\n").unwrap();
        seed(&paths::macros_dir(), "nightly");
        seed(&paths::rags_dir(), "docs");
        seed(&default_sessions_dir(), "standup");

        type Completer = fn(&OsStr) -> Vec<CompletionCandidate>;
        let completers: [(&str, Completer); 9] = [
            ("-m", model_completer),
            ("--model", model_completer),
            ("-a", agent_completer),
            ("-r", role_completer),
            ("--role", role_completer),
            ("--rag", rag_completer),
            ("--macro", macro_completer),
            ("-s", session_completer),
            ("--session", session_completer),
        ];
        for (flag, completer) in completers {
            let shell = labeled(completer(OsStr::new("")));
            // The model list is cached for the whole process, so what it
            // holds depends on which test loaded it first.
            if !matches!(flag, "-m" | "--model") {
                assert!(!shell.is_empty(), "{flag}");
            }
            assert_eq!(
                crate::repl::runs::completions(&["submit", flag, ""]),
                shell,
                "{flag}"
            );
        }
    }

    #[test]
    #[serial]
    fn run_completers_offer_nothing_and_start_nothing_without_a_daemon() {
        let _guard = TestConfigDirGuard::new("completer-runs-none");
        let runs_dir = crate::runs::paths::RunsPaths::resolve().dir().to_path_buf();

        assert!(run_group_completer(OsStr::new("")).is_empty());
        assert!(run_id_completer(OsStr::new("")).is_empty());
        assert!(unfinished_run_id_completer(OsStr::new("")).is_empty());

        assert!(!runs_dir.exists());
    }

    #[test]
    #[serial]
    fn run_completers_read_the_tui_snapshot_and_filter_by_prefix() {
        use crate::runs::model::test_support::record;
        use crate::runs::model::{GroupStatus, RunGroup, RunStatus, RunsSnapshot};
        let _guard = TestConfigDirGuard::new("completer-runs-tui");
        let _tui = crate::tui::OwnerGuard::tui_for_test();
        completion::cache_snapshot(RunsSnapshot {
            groups: vec![RunGroup {
                name: "reviews".to_string(),
                status: GroupStatus::Running,
                parallel: 1,
            }],
            runs: vec![
                RunRecord {
                    prompt: Some("Review the pull request\nin detail".to_string()),
                    ..record(7, "reviews", RunStatus::Running)
                },
                record(12, "reviews", RunStatus::Failed),
            ],
        });

        assert_eq!(
            candidate_names(&run_group_completer(OsStr::new("rev"))),
            ["reviews"]
        );
        assert!(run_group_completer(OsStr::new("x")).is_empty());
        assert_eq!(
            labeled(unfinished_run_id_completer(OsStr::new(""))),
            [("7".to_string(), Some("Review the pull request".to_string()))]
        );
        assert_eq!(
            candidate_names(&run_id_completer(OsStr::new(""))),
            ["7", "12"]
        );
        assert_eq!(candidate_names(&run_id_completer(OsStr::new("1"))), ["12"]);
    }
}
