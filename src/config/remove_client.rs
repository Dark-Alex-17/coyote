//! Removes one client from an existing `config.yaml`, for `.client remove`.

use super::agent::{AgentConfig, list_agents};
use super::{Config, Role, config_edit, paths};
use crate::prompt::{self, Prompter};
use crate::sandbox::SANDBOX_ENV_FLAG;

use anyhow::{Context, Result, anyhow, bail};
use std::env;
use std::fs;
use std::path::Path;

const SANDBOX_REFUSAL: &str = "Removing a client is not supported inside a sandbox; \
     remove it on the host, then re-create the sandbox";

/// What would be left pointing at client `name` once it is removed: the
/// default model, and the roles and agents whose `model:` names it.
/// Sessions are not listed because they store no model.
pub(crate) fn client_references(config: &Config, name: &str) -> Vec<String> {
    let uses_client = |id: &str| id.split_once(':').map_or(id, |(client, _)| client) == name;
    let mut references = Vec::new();
    if uses_client(&config.model_id) {
        references.push(format!("the default model '{}'", config.model_id));
    }
    references.extend(
        paths::list_roles(true)
            .into_iter()
            .filter(|role| role_model(role).is_some_and(|id| uses_client(&id)))
            .map(|role| format!("role '{role}'")),
    );
    references.extend(
        list_agents()
            .into_iter()
            .filter(|agent| agent_model(agent).is_some_and(|id| uses_client(&id)))
            .map(|agent| format!("agent '{agent}'")),
    );
    references
}

/// Removes client `name` from `config_path`, keeping a `.bak` of the file.
/// With a prompter the user is asked first, and told what still uses the
/// client; `None` means the removal was already confirmed.
///
/// Errors never carry serde or parser detail, which can quote config values
/// such as an `api_key`.
pub(crate) fn remove_client(
    config_path: &Path,
    name: &str,
    prompter: Option<&dyn Prompter>,
) -> Result<String> {
    if env::var_os(SANDBOX_ENV_FLAG).is_some() {
        bail!(SANDBOX_REFUSAL);
    }

    let original = fs::read_to_string(config_path)
        .with_context(|| format!("Failed to read '{}'", config_path.display()))?;
    if let Err(err) = config_edit::parse_check(&original) {
        bail!(
            "Can't remove client '{name}': '{}' can't be edited automatically ({err}). \
             Remove the entry by hand, then restart coyote.",
            config_path.display()
        );
    }
    let names = config_edit::client_names_from_str(&original)?;
    if !names.iter().any(|existing| existing == name) {
        bail!("{}", unknown_client(name, &names, config_path));
    }
    if names.iter().filter(|existing| *existing == name).count() > 1 {
        bail!(
            "Can't remove client '{name}': '{}' has more than one client named '{name}'. \
             Remove the one you mean by hand, then restart coyote.",
            config_path.display()
        );
    }

    let loaded = Config::load_from_str(&original).ok();
    if let Some(prompter) = prompter {
        let references = loaded
            .as_ref()
            .map(|config| client_references(config, name));
        let question = removal_question(name, references.as_deref(), config_path);
        if !prompt::confirm_or_cancel(prompter, question, false)?.unwrap_or(false) {
            return Ok(format!("Client '{name}' was not removed."));
        }
    }

    let edited = config_edit::remove_client(&original, name)
        .and_then(|edited| {
            config_edit::verify_remove(&original, &edited, name)?;
            Ok(edited)
        })
        .map_err(|err| anyhow!("Can't remove client '{name}': {err}"))?;
    if loaded.is_some() && Config::load_from_str(&edited).is_err() {
        bail!(
            "Can't remove client '{name}': '{}' would not load without it. \
             Remove the entry by hand, then restart coyote.",
            config_path.display()
        );
    }
    config_edit::write_with_backup(config_path, &original, &edited)?;
    Ok(removed_client_message(name, config_path))
}

fn removed_client_message(name: &str, config_path: &Path) -> String {
    format!(
        "Removed client '{name}' from '{}'.\nRestart coyote for the change to take effect.",
        config_path.display()
    )
}

fn unknown_client(name: &str, names: &[String], config_path: &Path) -> String {
    let path = config_path.display();
    if names.is_empty() {
        return format!("There is no client '{name}' in '{path}'; it has no clients");
    }
    let quoted: Vec<String> = names.iter().map(|name| format!("'{name}'")).collect();
    format!(
        "There is no client '{name}' in '{path}'; its clients are {}",
        quoted.join(", ")
    )
}

fn removal_question(name: &str, references: Option<&[String]>, config_path: &Path) -> String {
    let path = config_path.display();
    match references {
        None => format!(
            "'{path}' does not load, so what uses client '{name}' can't be checked. \
             Remove it anyway?"
        ),
        Some([]) => format!("Remove client '{name}' from '{path}'?"),
        Some(references) => format!(
            "Client '{name}' is used by {}. Remove it from '{path}' anyway?",
            references.join(", ")
        ),
    }
}

fn role_model(name: &str) -> Option<String> {
    let role = match fs::read_to_string(paths::role_file(name)) {
        Ok(content) => Role::new(name, &content),
        Err(_) => Role::builtin(name).ok()?,
    };
    role.model_id().map(str::to_string)
}

fn agent_model(name: &str) -> Option<String> {
    AgentConfig::load(&paths::agent_config_file(name))
        .ok()?
        .model_id
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt::{PromptAnswer, ScriptedPrompter};
    use crate::testing::{EnvVarGuard, TestConfigDirGuard};
    use pretty_assertions::assert_eq;
    use serial_test::serial;
    use std::path::PathBuf;

    const THREE_CLIENTS: &str = "\
# header
model: groq:llama-3.3-70b
clients:
# the main one
- type: openai
  api_key: '{{OPENAI_API_KEY}}'
# groq for speed
- type: openai-compatible
  name: groq
  api_base: https://api.groq.com/openai/v1
  api_key: '{{GROQ_API_KEY}}'
  models:
  - name: llama-3.3-70b
# the last one
- type: claude
  api_key: '{{CLAUDE_API_KEY}}' # from the vault
# trailing
save: true
";

    const WITHOUT_GROQ: &str = "\
# header
model: groq:llama-3.3-70b
clients:
# the main one
- type: openai
  api_key: '{{OPENAI_API_KEY}}'
# the last one
- type: claude
  api_key: '{{CLAUDE_API_KEY}}' # from the vault
# trailing
save: true
";

    fn write_config(guard: &TestConfigDirGuard, src: &str) -> PathBuf {
        let path = guard.path.join("config.yaml");
        fs::write(&path, src).unwrap();
        path
    }

    fn write_file(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn questions(prompter: &ScriptedPrompter) -> Vec<String> {
        prompter
            .requests()
            .into_iter()
            .map(|req| req.question)
            .collect()
    }

    fn removed(path: &Path) -> String {
        format!(
            "Removed client 'groq' from '{}'.\nRestart coyote for the change to take effect.",
            path.display()
        )
    }

    #[test]
    #[serial]
    fn a_yes_removes_the_client_after_naming_what_uses_it() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = TestConfigDirGuard::new("remove-client-yes");
        let path = write_config(&guard, THREE_CLIENTS);
        write_file(
            &paths::role_file("fast"),
            "---\nmodel: groq:llama-3.3-70b\n---\nAnswer quickly.\n",
        );
        write_file(
            &paths::role_file("slow"),
            "---\nmodel: claude:claude-sonnet-4\n---\nTake your time.\n",
        );
        write_file(
            &paths::agent_config_file("sql"),
            "name: sql\nmodel: groq:llama-3.3-70b\n",
        );
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Confirmed(true)]);

        let message = remove_client(&path, "groq", Some(&prompter)).unwrap();

        assert_eq!(
            questions(&prompter),
            [format!(
                "Client 'groq' is used by the default model 'groq:llama-3.3-70b', \
                 role 'fast', agent 'sql'. Remove it from '{}' anyway?",
                path.display()
            )]
        );
        assert_eq!(message, removed(&path));
        assert_eq!(fs::read_to_string(&path).unwrap(), WITHOUT_GROQ);
        assert_eq!(
            fs::read_to_string(guard.path.join("config.yaml.bak")).unwrap(),
            THREE_CLIENTS
        );
    }

    #[test]
    #[serial]
    fn an_unused_client_is_asked_about_plainly() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = TestConfigDirGuard::new("remove-client-unused");
        let path = write_config(&guard, THREE_CLIENTS);
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Confirmed(true)]);

        remove_client(&path, "openai", Some(&prompter)).unwrap();

        assert_eq!(
            questions(&prompter),
            [format!("Remove client 'openai' from '{}'?", path.display())]
        );
        assert_eq!(
            config_edit::client_names_from_str(&fs::read_to_string(&path).unwrap()).unwrap(),
            ["groq", "claude"]
        );
    }

    #[test]
    #[serial]
    fn declining_or_closing_the_question_changes_nothing() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        for answer in [PromptAnswer::Confirmed(false), PromptAnswer::Cancelled] {
            let guard = TestConfigDirGuard::new("remove-client-no");
            let path = write_config(&guard, THREE_CLIENTS);
            let prompter = ScriptedPrompter::new(vec![answer]);

            let message = remove_client(&path, "groq", Some(&prompter)).unwrap();

            assert_eq!(message, "Client 'groq' was not removed.");
            assert_eq!(fs::read_to_string(&path).unwrap(), THREE_CLIENTS);
            assert_eq!(fs::read_dir(&guard.path).unwrap().count(), 1);
        }
    }

    #[test]
    #[serial]
    fn without_a_prompter_nothing_is_asked() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = TestConfigDirGuard::new("remove-client-confirmed");
        let path = write_config(&guard, THREE_CLIENTS);

        let message = remove_client(&path, "groq", None).unwrap();

        assert_eq!(message, removed(&path));
        assert_eq!(fs::read_to_string(&path).unwrap(), WITHOUT_GROQ);
        assert!(guard.path.join("config.yaml.bak").exists());
    }

    #[test]
    #[serial]
    fn an_unknown_name_lists_the_configured_clients() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = TestConfigDirGuard::new("remove-client-unknown");
        let path = write_config(&guard, THREE_CLIENTS);
        let prompter = ScriptedPrompter::refusing();

        let err = remove_client(&path, "gemini", Some(&prompter)).unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "There is no client 'gemini' in '{}'; its clients are 'openai', 'groq', 'claude'",
                path.display()
            )
        );
        assert!(prompter.requests().is_empty());

        fs::write(&path, "model: a\n").unwrap();
        let err = remove_client(&path, "gemini", Some(&prompter)).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "There is no client 'gemini' in '{}'; it has no clients",
                path.display()
            )
        );
    }

    #[test]
    #[serial]
    fn an_unparsable_config_is_refused_and_left_alone() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = TestConfigDirGuard::new("remove-client-unparsable");
        let original = "clients:\n- type: openai\n  api_key: {{OPENAI_API_KEY}}\n";
        let path = write_config(&guard, original);
        let prompter = ScriptedPrompter::refusing();

        let err = remove_client(&path, "openai", Some(&prompter)).unwrap_err();

        let cause = config_edit::parse_check(original).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "Can't remove client 'openai': '{}' can't be edited automatically ({cause}). \
                 Remove the entry by hand, then restart coyote.",
                path.display()
            )
        );
        assert!(prompter.requests().is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert_eq!(fs::read_dir(&guard.path).unwrap().count(), 1);
    }

    #[test]
    #[serial]
    fn duplicate_client_names_are_refused_before_asking() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = TestConfigDirGuard::new("remove-client-duplicate");
        let original = "clients:\n- type: openai\n- type: claude\n- type: openai\n";
        let path = write_config(&guard, original);
        let prompter = ScriptedPrompter::refusing();

        let err = remove_client(&path, "openai", Some(&prompter)).unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "Can't remove client 'openai': '{}' has more than one client named 'openai'. \
                 Remove the one you mean by hand, then restart coyote.",
                path.display()
            )
        );
        assert!(prompter.requests().is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert_eq!(fs::read_dir(&guard.path).unwrap().count(), 1);
    }

    const SECRET: &str = "sk-REMOVE-TEST-SECRET";

    const SECRET_CLIENTS: &str = "\
model: groq:llama-3.3-70b
clients:
- type: openai
  api_key: sk-REMOVE-TEST-SECRET
- type: openai-compatible
  name: groq
  api_base: https://api.groq.com/openai/v1
  api_key: sk-REMOVE-TEST-SECRET
  models:
  - name: llama-3.3-70b
";

    fn assert_no_secret(outputs: &[String]) {
        for output in outputs {
            assert!(!output.contains(SECRET), "secret leaked: {output}");
        }
    }

    fn error_texts(err: &anyhow::Error) -> Vec<String> {
        vec![err.to_string(), format!("{err:#}"), format!("{err:?}")]
    }

    #[test]
    #[serial]
    fn client_secrets_never_reach_the_output() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let mut outputs = Vec::new();

        for answer in [
            PromptAnswer::Confirmed(true),
            PromptAnswer::Confirmed(false),
        ] {
            let guard = TestConfigDirGuard::new("remove-client-secret");
            let path = write_config(&guard, SECRET_CLIENTS);
            let prompter = ScriptedPrompter::new(vec![answer]);
            outputs.push(remove_client(&path, "groq", Some(&prompter)).unwrap());
            outputs.extend(questions(&prompter));

            let err = remove_client(&path, "gemini", Some(&prompter)).unwrap_err();
            outputs.extend(error_texts(&err));
        }

        for unparsable in [
            "clients:\n- type: openai\n  api_key: [sk-REMOVE-TEST-SECRET\n",
            "clients:\n- type: openai\n  api_key: {{sk-REMOVE-TEST-SECRET}}\n",
        ] {
            let guard = TestConfigDirGuard::new("remove-client-secret-unparsable");
            let path = write_config(&guard, unparsable);
            let err = remove_client(&path, "openai", None).unwrap_err();
            outputs.extend(error_texts(&err));
            assert_eq!(fs::read_to_string(&path).unwrap(), unparsable);
        }

        assert_eq!(outputs.len(), 2 * (2 + 3) + 2 * 3);
        assert_no_secret(&outputs);
    }

    #[test]
    #[serial]
    fn a_config_that_does_not_load_is_still_asked_about_without_its_values() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = TestConfigDirGuard::new("remove-client-unloadable");
        let original = format!("{SECRET_CLIENTS}save: {SECRET}\n");
        let path = write_config(&guard, &original);
        let load_err = Config::load_from_str(&original).unwrap_err();
        assert!(format!("{load_err:#}").contains(SECRET));
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Confirmed(true)]);

        let message = remove_client(&path, "groq", Some(&prompter)).unwrap();

        assert_eq!(
            questions(&prompter),
            [format!(
                "'{}' does not load, so what uses client 'groq' can't be checked. \
                 Remove it anyway?",
                path.display()
            )]
        );
        assert_eq!(message, removed(&path));
        assert_eq!(
            config_edit::client_names_from_str(&fs::read_to_string(&path).unwrap()).unwrap(),
            ["openai"]
        );
    }

    #[test]
    #[serial]
    fn sandbox_mode_refuses_before_reading_the_config() {
        let _sandbox = EnvVarGuard::set(SANDBOX_ENV_FLAG, "1");
        let guard = TestConfigDirGuard::new("remove-client-sandbox");
        let path = write_config(&guard, THREE_CLIENTS);

        let err = remove_client(&path, "groq", None).unwrap_err();

        assert_eq!(err.to_string(), SANDBOX_REFUSAL);
        assert_eq!(fs::read_to_string(&path).unwrap(), THREE_CLIENTS);
        assert_eq!(fs::read_dir(&guard.path).unwrap().count(), 1);
    }
}
