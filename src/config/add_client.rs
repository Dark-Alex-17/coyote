//! The interactive flow that adds one client to an existing `config.yaml`,
//! shared by `coyote --add-client` and the REPL.

use super::{AppConfig, CLIENTS_FIELD, Config, config_edit, create_config_file};
use crate::client::{
    ALL_PROVIDER_MODELS, ChooseAnotherName, ClientConfig, NameCheck, OPENAI_COMPATIBLE_PROVIDERS,
    OpenAICompatibleClient, create_client_config, list_client_types, oauth, validate_client_name,
};
use crate::prompt::{self, Prompter, require_human};
use crate::sandbox::SANDBOX_ENV_FLAG;
use crate::vault::{SECRET_RE, Vault};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::env;
use std::fs;
use std::path::Path;

pub(crate) const SANDBOX_REFUSAL: &str = "Adding a client is not supported inside a sandbox; \
     add it on the host, then re-create the sandbox";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AddedClient {
    pub(crate) name: String,
    pub(crate) default_model_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AddClientDispatch {
    Refuse,
    FirstRun,
    AddClient,
}

/// What `--add-client` and `.client add` do, decided before any config is
/// loaded: loading a missing config runs the first-run wizard, and inside a
/// sandbox that is the sandbox wizard, which must never be reached from here.
pub(crate) fn add_client_dispatch(config_path: &Path) -> AddClientDispatch {
    if env::var_os(SANDBOX_ENV_FLAG).is_some() {
        AddClientDispatch::Refuse
    } else if !config_path.exists() {
        AddClientDispatch::FirstRun
    } else {
        AddClientDispatch::AddClient
    }
}

/// `coyote --add-client`. The terminal check comes before the config and
/// the vault are loaded, because loading the vault can create its password
/// file.
pub(crate) async fn add_client_cli(
    config_path: &Path,
    prompter: &dyn Prompter,
    notice: &mut (dyn FnMut(&str) + Send),
) -> Result<()> {
    match add_client_dispatch(config_path) {
        AddClientDispatch::Refuse => bail!(SANDBOX_REFUSAL),
        AddClientDispatch::FirstRun => create_config_file(config_path).await,
        AddClientDispatch::AddClient => {
            require_human(prompter, "add a client", ".")?;
            let app_config = load_app_config(config_path)?;
            let vault = Vault::init(&app_config)?;
            let added =
                add_client_interactive(config_path, &vault, prompter, &app_config.clients, notice)
                    .await?;
            notice(&added_client_message(&added, config_path));
            Ok(())
        }
    }
}

/// The config `--add-client` starts from. A file that cannot be edited in
/// place, such as one with an unquoted `{{X}}` in a client, can also fail to
/// load before interpolation; its clients are then dropped so the vault can
/// still be built and the flow reaches its paste-in fallback.
fn load_app_config(config_path: &Path) -> Result<AppConfig> {
    let cfg = match Config::load_from_file(config_path) {
        Ok((cfg, _)) => cfg,
        Err(err) => match fs::read_to_string(config_path) {
            Ok(content) if config_edit::parse_check(&content).is_err() => {
                config_without_clients(&content).map_err(|_| err)?
            }
            _ => return Err(err),
        },
    };
    AppConfig::from_config_lenient(cfg)
}

fn config_without_clients(content: &str) -> Result<Config> {
    let mut raw: serde_yaml::Value = serde_yaml::from_str(content)?;
    if let Some(map) = raw.as_mapping_mut() {
        map.remove(CLIENTS_FIELD);
    }
    Config::load_from_str(&serde_yaml::to_string(&raw)?)
}

pub(crate) fn added_client_message(added: &AddedClient, config_path: &Path) -> String {
    let mut lines = vec![format!(
        "Added client '{}' to {}.",
        added.name,
        config_path.display()
    )];
    if let Some(id) = &added.default_model_id {
        lines.push(format!("Default model set to {id}."));
    }
    lines.push("Restart coyote for the change to take effect.".to_string());
    lines.join("\n")
}

/// Asks for a provider, a client name and the provider's settings, then
/// appends the client to `config_path`. `loaded` are the clients already
/// loaded in memory; their names join the names read leniently from disk
/// only when the file cannot be edited, in which case nothing is written
/// and the entry goes to `notice` for the user to paste in.
pub(crate) async fn add_client_interactive(
    config_path: &Path,
    vault: &Vault,
    prompter: &dyn Prompter,
    loaded: &[ClientConfig],
    notice: &mut (dyn FnMut(&str) + Send),
) -> Result<AddedClient> {
    add_client_with_provider(config_path, vault, prompter, loaded, notice, None).await
}

/// [`add_client_interactive`] with the provider already chosen when
/// `provider` is given, so only the questions after it are asked.
pub(crate) async fn add_client_with_provider(
    config_path: &Path,
    vault: &Vault,
    prompter: &dyn Prompter,
    loaded: &[ClientConfig],
    notice: &mut (dyn FnMut(&str) + Send),
    provider: Option<String>,
) -> Result<AddedClient> {
    if env::var_os(SANDBOX_ENV_FLAG).is_some() {
        bail!(SANDBOX_REFUSAL);
    }

    let original = fs::read_to_string(config_path)
        .with_context(|| format!("Failed to read '{}'", config_path.display()))?;
    let preflight = config_edit::parse_check(&original)
        .and_then(|()| config_edit::client_names_from_str(&original));
    let (existing, preflight_error) = match preflight {
        Ok(names) => (names, None),
        Err(err) => {
            notice(&format!(
                "{} cannot be edited automatically: {err:#}\n\
                 The new client entry will be printed for you to paste in.",
                config_path.display()
            ));
            (fallback_names(&original, loaded), Some(err))
        }
    };

    let provider = match provider {
        Some(provider) => provider,
        None => {
            let providers = list_client_types()
                .into_iter()
                .map(str::to_string)
                .collect();
            let Some(provider) =
                prompt::select_closed_or_cancel(prompter, "API Provider (required):", providers)?
            else {
                bail!("No client added; {} was not changed", config_path.display());
            };
            provider
        }
    };

    // The generic provider asks for its own name; this vets it there.
    let name_check: NameCheck = &|name| conflicting_name(name, &existing).map(conflict);
    let (model_id, client) = loop {
        let name = if provider == OpenAICompatibleClient::NAME {
            None
        } else {
            Some(ask_client_name(prompter, &provider, &existing)?)
        };
        match create_client_config(
            &provider,
            name.as_deref(),
            Some(name_check),
            vault,
            prompter,
        )
        .await
        {
            Ok((model_id, clients)) => break (model_id, single_client(clients)?),
            Err(err) if err.downcast_ref::<ChooseAnotherName>().is_some() => continue,
            Err(err) => {
                return Err(err.context(
                    "No client added. If a secret was already saved to the vault, \
                     running the add again will offer to reuse it",
                ));
            }
        }
    };
    let name = client_name(&client)?;

    let question = format!("Set `{model_id}` as the default model in config.yaml?");
    // Closing the question keeps the client; only the default stays as it was.
    let default_model_id = prompt::confirm_or_cancel(prompter, question, false)?
        .unwrap_or(false)
        .then_some(model_id);

    let written = match preflight_error {
        Some(err) => Err(err),
        None => save(config_path, &original, &client, default_model_id.as_deref()),
    };
    if let Err(err) = written {
        notice(&snippet(config_path, &client, default_model_id.as_deref())?);
        return Err(err.context(format!("{} was not changed", config_path.display())));
    }

    Ok(AddedClient {
        name,
        default_model_id,
    })
}

fn fallback_names(original: &str, loaded: &[ClientConfig]) -> Vec<String> {
    let mut names = config_edit::client_names_lenient(original);
    names.extend(
        loaded
            .iter()
            .map(|client| oauth::client_config_info(client).0.to_string()),
    );
    names
}

/// An empty answer names the client after the provider. That name is still
/// passed on as asked, so a clash with a vault secret can offer another name.
fn ask_client_name(prompter: &dyn Prompter, provider: &str, existing: &[String]) -> Result<String> {
    let label = "Client Name (optional):";
    let help = format!("Leave empty to name it {provider}");
    let mut reason: Option<String> = None;
    loop {
        let question = match reason.take() {
            Some(reason) => prompt::reask(&reason, label),
            None => label.to_string(),
        };
        let answer = prompt::input(prompter, &question, None, Some(&help))?;
        match check_client_name(provider, answer.trim(), existing) {
            Ok(name) => return Ok(name),
            Err(err) => reason = Some(format!("{err}.")),
        }
    }
}

fn check_client_name(provider: &str, typed: &str, existing: &[String]) -> Result<String> {
    let name = if typed.is_empty() { provider } else { typed };
    validate_client_name(name)?;
    if needs_provider_prefix(provider) && !name.starts_with(provider) {
        bail!("The name must start with `{provider}`, e.g. `{provider}-work`");
    }
    if let Some(other) = conflicting_name(name, existing) {
        bail!("{}", conflict(other));
    }
    Ok(name.to_string())
}

/// A catalog-backed OpenAI-compatible client finds its models by matching
/// its name against the provider key as a prefix.
fn needs_provider_prefix(provider: &str) -> bool {
    OPENAI_COMPATIBLE_PROVIDERS
        .iter()
        .any(|(key, _)| *key == provider)
        && ALL_PROVIDER_MODELS
            .iter()
            .any(|models| models.provider == provider)
}

/// Names that differ only in case or in '-' versus '_' clash, because they
/// derive the same vault key names.
fn conflicting_name<'a>(name: &str, existing: &'a [String]) -> Option<&'a str> {
    let fold = |name: &str| name.to_ascii_lowercase().replace('_', "-");
    let folded = fold(name);
    existing
        .iter()
        .find(|other| fold(other) == folded)
        .map(String::as_str)
}

fn conflict(other: &str) -> String {
    format!("The name clashes with the existing client '{other}'")
}

fn single_client(clients: Value) -> Result<Value> {
    match clients {
        Value::Array(mut items) if items.len() == 1 => Ok(items.remove(0)),
        other => Err(anyhow!("expected exactly one client, got {other}")),
    }
}

fn client_name(client: &Value) -> Result<String> {
    let entry = serde_yaml::to_value(client)?;
    config_edit::entry_name(&entry)
        .map(str::to_string)
        .ok_or_else(|| anyhow!("the new client has neither a name nor a type"))
}

fn save(config_path: &Path, original: &str, client: &Value, model: Option<&str>) -> Result<()> {
    let edited = edit(original, client, model)?;
    config_edit::write_with_backup(config_path, original, &edited)
}

fn edit(original: &str, client: &Value, model: Option<&str>) -> Result<String> {
    let mut edited = config_edit::append_client(original, client)?;
    if let Some(id) = model {
        edited = config_edit::set_default_model(&edited, id)?;
    }
    config_edit::verify_edit(original, &edited, Some(client), model)?;
    Config::load_from_str(&edited)?;
    Ok(edited)
}

fn snippet(config_path: &Path, client: &Value, model: Option<&str>) -> Result<String> {
    let to_yaml =
        |value: &Value| serde_yaml::to_string(value).context("Failed to render the client entry");
    let mut text = format!(
        "Add this entry to the `clients:` list in {}:\n\n{}",
        config_path.display(),
        to_yaml(&json!([client]))?
    );
    if let Some(id) = model {
        text.push_str(&format!(
            "\nand set the default model with this top-level line:\n\n{}",
            to_yaml(&json!({ "model": id }))?
        ));
    }
    let secrets = placeholder_names(client);
    if !secrets.is_empty() {
        text.push_str(&format!(
            "\nThe vault already holds the secrets the entry references: {}.\n",
            secrets.join(", ")
        ));
    }
    Ok(text)
}

fn placeholder_names(client: &Value) -> Vec<String> {
    let text = client.to_string();
    let mut names: Vec<String> = SECRET_RE
        .captures_iter(&text)
        .flatten()
        .map(|caps| caps[1].trim().to_string())
        .collect();
    names.sort();
    names.dedup();
    names
}

#[cfg(test)]
mod tests {
    use super::super::{CommandPrefix, render_config_template};
    use super::*;
    use crate::config::conflict::prompt_script;
    use crate::prompt::{PromptAction, PromptAnswer, PromptRequest, ScriptedPrompter};
    use crate::testing::{EnvVarGuard, TempLocalVault, TestConfigDirGuard};
    use pretty_assertions::assert_eq;
    use serial_test::serial;
    use std::path::PathBuf;

    const OFFLINE_API_BASE: &str = "http://127.0.0.1:1/v1";

    fn questions(prompter: &ScriptedPrompter) -> Vec<String> {
        prompter
            .requests()
            .into_iter()
            .map(|req| req.question)
            .collect()
    }

    fn write_config(guard: &TestConfigDirGuard, src: &str) -> PathBuf {
        let path = guard.path.join("config.yaml");
        fs::write(&path, src).unwrap();
        path
    }

    fn rendered_template() -> String {
        render_config_template(
            "openai:gpt-4o",
            Some(&json!({ "vault_password_file": "/home/user/.coyote_password" })),
            &json!([{ "type": "openai", "api_key": "{{OPENAI_API_KEY}}" }]),
            CommandPrefix::Dot,
        )
        .unwrap()
    }

    fn text(answer: &str) -> PromptAnswer {
        PromptAnswer::Text(answer.to_string())
    }

    fn selected(answer: &str) -> PromptAnswer {
        PromptAnswer::Selected(answer.to_string())
    }

    fn first_chat_model(provider: &str) -> String {
        ALL_PROVIDER_MODELS
            .iter()
            .find(|v| v.provider == provider)
            .and_then(|v| v.models.iter().find(|m| m.model_type == "chat"))
            .map(|m| m.name.clone())
            .unwrap()
    }

    fn name_reask(reason: &str) -> String {
        prompt::reask(reason, "Client Name (optional):")
    }

    fn provider_name_reask(reason: &str) -> String {
        prompt::reask(reason, "Provider Name (required):")
    }

    fn no_notice(_: &str) {}

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn appends_one_client_to_the_rendered_template() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = TestConfigDirGuard::new("add-client-e2e");
        let store = TempLocalVault::new("add-client-e2e");
        let original = rendered_template();
        let path = write_config(&guard, &original);
        let prompter = ScriptedPrompter::new(vec![
            selected("openai-compatible"),
            text("lab box"),
            text(OFFLINE_API_BASE),
            text("sk-lab"),
            text("llama3.3"),
            PromptAnswer::Confirmed(true),
        ]);

        let added = add_client_interactive(&path, &store.vault, &prompter, &[], &mut no_notice)
            .await
            .unwrap();

        assert_eq!(
            added,
            AddedClient {
                name: "lab-box".to_string(),
                default_model_id: Some("lab-box:llama3.3".to_string()),
            }
        );
        assert_eq!(
            questions(&prompter).last().unwrap(),
            "Set `lab-box:llama3.3` as the default model in config.yaml?"
        );
        let edited = fs::read_to_string(&path).unwrap();
        let comments = |src: &str| -> Vec<String> {
            src.lines()
                .filter(|line| line.trim_start().starts_with('#'))
                .map(str::to_string)
                .collect()
        };
        assert!(!comments(&original).is_empty());
        assert_eq!(comments(&edited), comments(&original));
        assert_eq!(
            config_edit::client_names_from_str(&edited).unwrap(),
            ["openai", "lab-box"]
        );
        let config = Config::load_from_str(&edited).unwrap();
        assert_eq!(config.model_id, "lab-box:llama3.3");
        assert!(edited.contains("  api_key: '{{LAB_BOX_API_KEY}}'\n"));
        assert_eq!(
            store.vault.get_secret("LAB_BOX_API_KEY", false).unwrap(),
            "sk-lab"
        );
        let backup = guard.path.join("config.yaml.bak");
        assert_eq!(fs::read_to_string(&backup).unwrap(), original);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for file in [&path, &backup] {
                assert_eq!(
                    fs::metadata(file).unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn a_name_only_on_disk_is_asked_again() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = TestConfigDirGuard::new("add-client-disk-conflict");
        let store = TempLocalVault::new("add-client-disk-conflict");
        let path = write_config(
            &guard,
            "model: openai:gpt-4o\nclients:\n- type: openai-compatible\n  name: deepseek\n  \
             api_base: https://api.deepseek.com\n",
        );
        let model = first_chat_model("deepseek");
        let prompter = ScriptedPrompter::new(vec![
            selected("deepseek"),
            text(""),
            text("deepseek-work"),
            text(""),
            selected(&model),
            PromptAnswer::Confirmed(false),
        ]);

        let added = add_client_interactive(&path, &store.vault, &prompter, &[], &mut no_notice)
            .await
            .unwrap();

        assert_eq!(
            questions(&prompter)[1..3],
            [
                "Client Name (optional):".to_string(),
                name_reask("The name clashes with the existing client 'deepseek'."),
            ]
        );
        assert_eq!(added.name, "deepseek-work");
        assert_eq!(added.default_model_id, None);
        assert_eq!(
            config_edit::client_names_from_str(&fs::read_to_string(&path).unwrap()).unwrap(),
            ["deepseek", "deepseek-work"]
        );
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .starts_with("model: openai:gpt-4o\n")
        );
        let config = Config::load_from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(config.model_id, "openai:gpt-4o");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn a_given_provider_is_not_asked_for() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = TestConfigDirGuard::new("add-client-given-provider");
        let store = TempLocalVault::new("add-client-given-provider");
        let path = write_config(&guard, &rendered_template());
        let prompter = ScriptedPrompter::new(vec![
            text("lab box"),
            text(OFFLINE_API_BASE),
            text("sk-lab"),
            text("llama3.3"),
            PromptAnswer::Confirmed(false),
        ]);

        let added = add_client_with_provider(
            &path,
            &store.vault,
            &prompter,
            &[],
            &mut no_notice,
            Some("openai-compatible".to_string()),
        )
        .await
        .unwrap();

        assert_eq!(added.name, "lab-box");
        assert_eq!(added.default_model_id, None);
        assert!(
            prompter
                .requests()
                .iter()
                .all(|req| req.action != PromptAction::Select),
            "{:?}",
            questions(&prompter)
        );
        assert!(!questions(&prompter).contains(&"API Provider (required):".to_string()));
        assert_eq!(
            config_edit::client_names_from_str(&fs::read_to_string(&path).unwrap()).unwrap(),
            ["openai", "lab-box"]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn names_differing_only_in_case_or_separator_are_asked_again() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = TestConfigDirGuard::new("add-client-fold-conflict");
        let store = TempLocalVault::new("add-client-fold-conflict");
        let original = "clients:\n- type: cohere\n  name: cohere_work\n";
        let path = write_config(&guard, original);
        let prompter = ScriptedPrompter::new(vec![
            selected("cohere"),
            text("cohere-work"),
            text("COHERE_WORK"),
            PromptAnswer::Cancelled,
        ]);

        add_client_interactive(&path, &store.vault, &prompter, &[], &mut no_notice)
            .await
            .unwrap_err();

        let reask = name_reask("The name clashes with the existing client 'cohere_work'.");
        assert_eq!(questions(&prompter)[2..], [reask.clone(), reask]);
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn invalid_names_are_asked_again() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = TestConfigDirGuard::new("add-client-invalid-name");
        let store = TempLocalVault::new("add-client-invalid-name");
        let original = rendered_template();
        let path = write_config(&guard, &original);
        let prompter = ScriptedPrompter::new(vec![
            selected("cohere"),
            text("co:here"),
            text("my box"),
            PromptAnswer::Cancelled,
        ]);

        add_client_interactive(&path, &store.vault, &prompter, &[], &mut no_notice)
            .await
            .unwrap_err();

        assert_eq!(
            questions(&prompter)[2..],
            [
                name_reask(
                    "Invalid client name 'co:here': only letters, digits, '-', and '_' are \
                     allowed."
                ),
                name_reask(
                    "Invalid client name 'my box': only letters, digits, '-', and '_' are \
                     allowed."
                ),
            ]
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn catalog_openai_compatible_names_must_start_with_the_provider() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = TestConfigDirGuard::new("add-client-prefix");
        let store = TempLocalVault::new("add-client-prefix");
        let original = rendered_template();
        let path = write_config(&guard, &original);
        let prompter = ScriptedPrompter::new(vec![
            selected("deepseek"),
            text("work"),
            PromptAnswer::Cancelled,
        ]);

        add_client_interactive(&path, &store.vault, &prompter, &[], &mut no_notice)
            .await
            .unwrap_err();

        assert_eq!(
            questions(&prompter)[2],
            name_reask("The name must start with `deepseek`, e.g. `deepseek-work`.")
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn only_catalog_openai_compatible_providers_need_the_prefix() {
        assert!(check_client_name("deepseek", "work", &[]).is_err());
        assert_eq!(
            check_client_name("deepseek", "deepseek-work", &[]).unwrap(),
            "deepseek-work"
        );
        assert_eq!(check_client_name("deepseek", "", &[]).unwrap(), "deepseek");
        assert_eq!(check_client_name("cohere", "work", &[]).unwrap(), "work");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn sandbox_mode_refuses_before_any_question() {
        let _sandbox = EnvVarGuard::set(SANDBOX_ENV_FLAG, "1");
        let guard = TestConfigDirGuard::new("add-client-sandbox");
        let store = TempLocalVault::new("add-client-sandbox");
        let original = rendered_template();
        let path = write_config(&guard, &original);
        let prompter = ScriptedPrompter::refusing();

        let err = add_client_interactive(&path, &store.vault, &prompter, &[], &mut no_notice)
            .await
            .unwrap_err();

        assert_eq!(err.to_string(), SANDBOX_REFUSAL);
        assert!(prompter.requests().is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert_eq!(fs::read_dir(&guard.path).unwrap().count(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn an_unparsable_config_is_left_alone_and_checked_against_the_fallback_names() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = TestConfigDirGuard::new("add-client-preflight");
        let store = TempLocalVault::new("add-client-preflight");
        let original = "clients:\n- type: openai\n  api_key: {{OPENAI_API_KEY}}\n";
        let path = write_config(&guard, original);
        let prompter = ScriptedPrompter::new(vec![
            selected("openai-compatible"),
            text("lab-box"),
            text("lab-2"),
            text(OFFLINE_API_BASE),
            text("sk-lab"),
            text("llama3.3"),
            PromptAnswer::Confirmed(true),
        ]);
        let mut notices = Vec::new();
        let loaded: ClientConfig =
            serde_json::from_value(json!({ "type": "openai-compatible", "name": "lab_box" }))
                .unwrap();

        let err = add_client_interactive(&path, &store.vault, &prompter, &[loaded], &mut |line| {
            notices.push(line.to_string())
        })
        .await
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            format!("{} was not changed", path.display())
        );
        assert_eq!(
            questions(&prompter)[1..3],
            [
                "Provider Name (required):".to_string(),
                provider_name_reask("The name clashes with the existing client 'lab_box'."),
            ]
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert_eq!(fs::read_dir(&guard.path).unwrap().count(), 1);
        assert_eq!(
            store.vault.get_secret("LAB_2_API_KEY", false).unwrap(),
            "sk-lab"
        );
        assert_eq!(notices.len(), 2);
        assert!(notices[0].contains("cannot be edited automatically"));
        assert!(notices[1].starts_with("Add this entry to the `clients:` list"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn the_cli_checks_disk_names_and_reaches_the_snippet_for_an_unquoted_placeholder() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = TestConfigDirGuard::new("add-client-cli-unquoted");
        let store = TempLocalVault::new("add-client-cli-unquoted");
        let original = format!(
            "vault_password_file: {}\nclients:\n- type: openai\n  api_key: {{{{OPENAI_API_KEY}}}}\n",
            store.password_file().display()
        );
        let path = write_config(&guard, &original);
        let prompter = ScriptedPrompter::new(vec![
            selected("openai-compatible"),
            text("OPENAI"),
            text("lab-2"),
            text(OFFLINE_API_BASE),
            text("sk-lab"),
            text("llama3.3"),
            PromptAnswer::Confirmed(true),
        ]);
        let mut notices = Vec::new();

        let err = add_client_cli(&path, &prompter, &mut |line| notices.push(line.to_string()))
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            format!("{} was not changed", path.display())
        );
        assert_eq!(
            questions(&prompter)[1..3],
            [
                "Provider Name (required):".to_string(),
                provider_name_reask("The name clashes with the existing client 'openai'."),
            ]
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert_eq!(notices.len(), 2);
        assert!(notices[0].contains("cannot be edited automatically"));
        assert!(notices[1].starts_with("Add this entry to the `clients:` list"));
        assert!(load_app_config(&path).unwrap().clients.is_empty());
        assert_eq!(
            store.vault.get_secret("LAB_2_API_KEY", false).unwrap(),
            "sk-lab"
        );
    }

    #[test]
    fn the_snippet_carries_the_entry_the_model_line_and_the_saved_secrets() {
        let client = json!({
            "type": "openai-compatible",
            "name": "lab-2",
            "api_base": OFFLINE_API_BASE,
            "api_key": "{{LAB_2_API_KEY}}",
            "models": [{ "name": "llama3.3" }],
        });

        let text = snippet(Path::new("/c/config.yaml"), &client, Some("lab-2:llama3.3")).unwrap();

        assert_eq!(
            text,
            "Add this entry to the `clients:` list in /c/config.yaml:\n\n\
             - type: openai-compatible\n  name: lab-2\n  api_base: http://127.0.0.1:1/v1\n  \
             api_key: '{{LAB_2_API_KEY}}'\n  models:\n  - name: llama3.3\n\
             \nand set the default model with this top-level line:\n\n\
             model: lab-2:llama3.3\n\
             \nThe vault already holds the secrets the entry references: LAB_2_API_KEY.\n"
        );
    }

    #[test]
    #[serial]
    fn dispatch_refuses_in_a_sandbox_then_checks_for_the_file() {
        let guard = TestConfigDirGuard::new("add-client-dispatch");
        let path = guard.path.join("config.yaml");
        {
            let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
            assert_eq!(add_client_dispatch(&path), AddClientDispatch::FirstRun);
            fs::write(&path, "model: openai:gpt-4o\n").unwrap();
            assert_eq!(add_client_dispatch(&path), AddClientDispatch::AddClient);
        }
        let _sandbox = EnvVarGuard::set(SANDBOX_ENV_FLAG, "1");
        assert_eq!(add_client_dispatch(&path), AddClientDispatch::Refuse);
        fs::remove_file(&path).unwrap();
        assert_eq!(add_client_dispatch(&path), AddClientDispatch::Refuse);
    }

    #[test]
    fn the_success_message_names_the_client_and_the_restart() {
        let path = Path::new("/c/config.yaml");
        let mut added = AddedClient {
            name: "lab-box".to_string(),
            default_model_id: None,
        };
        assert_eq!(
            added_client_message(&added, path),
            "Added client 'lab-box' to /c/config.yaml.\n\
             Restart coyote for the change to take effect."
        );
        added.default_model_id = Some("lab-box:llama3.3".to_string());
        assert_eq!(
            added_client_message(&added, path),
            "Added client 'lab-box' to /c/config.yaml.\n\
             Default model set to lab-box:llama3.3.\n\
             Restart coyote for the change to take effect."
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn the_cli_refuses_without_a_terminal_before_loading_anything() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _no_terminal = prompt_script::install_non_interactive();
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = TestConfigDirGuard::new("add-client-no-terminal");
        let password_file = guard.path.join("vault_password");
        let original = format!(
            "vault_password_file: {}\nclients:\n- type: openai\n",
            password_file.display()
        );
        let path = write_config(&guard, &original);
        let prompter = ScriptedPrompter::refusing();
        let mut notices = Vec::new();

        let err = add_client_cli(&path, &prompter, &mut |line| notices.push(line.to_string()))
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            "Refusing to add a client non-interactively. Re-run in a terminal."
        );
        assert!(prompter.requests().is_empty());
        assert!(notices.is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert!(!password_file.exists());
        assert_eq!(fs::read_dir(&guard.path).unwrap().count(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn cancelling_the_provider_changes_nothing() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = TestConfigDirGuard::new("add-client-cancel");
        let store = TempLocalVault::new("add-client-cancel");
        let original = rendered_template();
        let path = write_config(&guard, &original);
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Cancelled]);

        let err = add_client_interactive(&path, &store.vault, &prompter, &[], &mut no_notice)
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            format!("No client added; {} was not changed", path.display())
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert_eq!(fs::read_dir(&guard.path).unwrap().count(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn an_empty_name_clashing_with_a_vault_secret_can_go_back_to_the_name() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = TestConfigDirGuard::new("add-client-choose-another");
        let store = TempLocalVault::new("add-client-choose-another");
        store
            .vault
            .set_secret_value("COHERE-API-KEY", "old-cohere")
            .unwrap();
        let original = rendered_template();
        let path = write_config(&guard, &original);
        let prompter = ScriptedPrompter::new(vec![
            selected("cohere"),
            text(""),
            selected("Choose a different client name"),
            PromptAnswer::Cancelled,
        ]);

        add_client_interactive(&path, &store.vault, &prompter, &[], &mut no_notice)
            .await
            .unwrap_err();

        assert_eq!(
            questions(&prompter)[1..],
            [
                "Client Name (optional):".to_string(),
                "The vault already holds a secret named COHERE-API-KEY:".to_string(),
                "Client Name (optional):".to_string(),
            ]
        );
        assert_eq!(
            store.vault.get_secret("COHERE-API-KEY", false).unwrap(),
            "old-cohere"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn a_generic_name_clash_is_asked_again_before_the_vault_is_touched() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = TestConfigDirGuard::new("add-client-generic-clash");
        let store = TempLocalVault::new("add-client-generic-clash");
        let path = write_config(
            &guard,
            "clients:\n- type: openai-compatible\n  name: lab_box\n  \
             api_base: http://127.0.0.1:1/v1\n",
        );
        let prompter = ScriptedPrompter::new(vec![
            selected("openai-compatible"),
            text("lab box"),
            text("lab-2"),
            text(OFFLINE_API_BASE),
            text("sk-lab"),
            text("llama3.3"),
            PromptAnswer::Confirmed(false),
        ]);

        let added = add_client_interactive(&path, &store.vault, &prompter, &[], &mut no_notice)
            .await
            .unwrap();

        assert_eq!(
            questions(&prompter)[1..3],
            [
                "Provider Name (required):".to_string(),
                provider_name_reask("The name clashes with the existing client 'lab_box'."),
            ]
        );
        assert_eq!(added.name, "lab-2");
        assert_eq!(store.vault.list_secrets(false).unwrap(), ["LAB_2_API_KEY"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn a_generic_name_clashing_with_a_vault_secret_can_go_back_to_the_name() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = TestConfigDirGuard::new("add-client-generic-secret");
        let store = TempLocalVault::new("add-client-generic-secret");
        store
            .vault
            .set_secret_value("LAB_BOX_API_KEY", "old-lab")
            .unwrap();
        let path = write_config(&guard, &rendered_template());
        let prompter = ScriptedPrompter::new(vec![
            selected("openai-compatible"),
            text("lab box"),
            text(OFFLINE_API_BASE),
            selected("Choose a different client name"),
            text("lab-2"),
            text(OFFLINE_API_BASE),
            text("sk-2"),
            text("llama3.3"),
            PromptAnswer::Confirmed(false),
        ]);

        let added = add_client_interactive(&path, &store.vault, &prompter, &[], &mut no_notice)
            .await
            .unwrap();

        assert_eq!(added.name, "lab-2");
        assert_eq!(
            questions(&prompter)[3..5],
            [
                "The vault already holds a secret named LAB_BOX_API_KEY:".to_string(),
                "Provider Name (required):".to_string(),
            ]
        );
        assert_eq!(
            store.vault.get_secret("LAB_BOX_API_KEY", false).unwrap(),
            "old-lab"
        );
        assert_eq!(
            store.vault.get_secret("LAB_2_API_KEY", false).unwrap(),
            "sk-2"
        );
        assert_eq!(
            config_edit::client_names_from_str(&fs::read_to_string(&path).unwrap()).unwrap(),
            ["openai", "lab-2"]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn cancelling_the_default_model_question_keeps_the_client() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = TestConfigDirGuard::new("add-client-model-cancel");
        let store = TempLocalVault::new("add-client-model-cancel");
        let path = write_config(&guard, &rendered_template());
        let prompter = ScriptedPrompter::new(vec![
            selected("openai-compatible"),
            text("lab-box"),
            text(OFFLINE_API_BASE),
            text(""),
            text("llama3.3"),
            PromptAnswer::Cancelled,
        ]);

        let added = add_client_interactive(&path, &store.vault, &prompter, &[], &mut no_notice)
            .await
            .unwrap();

        assert_eq!(added.default_model_id, None);
        let edited = fs::read_to_string(&path).unwrap();
        assert_eq!(
            config_edit::client_names_from_str(&edited).unwrap(),
            ["openai", "lab-box"]
        );
        assert_eq!(
            Config::load_from_str(&edited).unwrap().model_id,
            "openai:gpt-4o"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn a_wizard_failure_after_the_secret_says_a_rerun_can_reuse_it() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = TestConfigDirGuard::new("add-client-wizard-fails");
        let store = TempLocalVault::new("add-client-wizard-fails");
        let original = rendered_template();
        let path = write_config(&guard, &original);
        let prompter = ScriptedPrompter::new(vec![
            selected("openai-compatible"),
            text("lab-box"),
            text(OFFLINE_API_BASE),
            text("sk-lab"),
            PromptAnswer::Cancelled,
        ]);

        let err = add_client_interactive(&path, &store.vault, &prompter, &[], &mut no_notice)
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            "No client added. If a secret was already saved to the vault, \
             running the add again will offer to reuse it"
        );
        assert_eq!(
            store.vault.get_secret("LAB_BOX_API_KEY", false).unwrap(),
            "sk-lab"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    /// Rewrites the config file when the default-model question comes up,
    /// as another editor saving it mid-flow would.
    #[derive(Debug)]
    struct EditsFileOnConfirm {
        inner: ScriptedPrompter,
        path: PathBuf,
        content: String,
    }

    impl Prompter for EditsFileOnConfirm {
        fn prompt(&self, req: PromptRequest) -> Result<PromptAnswer> {
            if req.action == PromptAction::Confirm {
                fs::write(&self.path, &self.content).unwrap();
            }
            self.inner.prompt(req)
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn a_file_changed_during_the_questions_is_left_alone() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = TestConfigDirGuard::new("add-client-changed");
        let store = TempLocalVault::new("add-client-changed");
        let path = write_config(&guard, &rendered_template());
        let changed = format!("{}# saved elsewhere\n", rendered_template());
        let prompter = EditsFileOnConfirm {
            inner: ScriptedPrompter::new(vec![
                selected("openai-compatible"),
                text("lab-box"),
                text(OFFLINE_API_BASE),
                text(""),
                text("llama3.3"),
                PromptAnswer::Confirmed(false),
            ]),
            path: path.clone(),
            content: changed.clone(),
        };
        let mut notices = Vec::new();

        let err = add_client_interactive(&path, &store.vault, &prompter, &[], &mut |line| {
            notices.push(line.to_string())
        })
        .await
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            format!("{} was not changed", path.display())
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), changed);
        assert_eq!(fs::read_dir(&guard.path).unwrap().count(), 1);
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("  name: lab-box\n"), "{}", notices[0]);
    }

    #[test]
    #[serial]
    fn the_save_refuses_an_edit_that_does_not_load() {
        let guard = TestConfigDirGuard::new("add-client-duplicate");
        let original = "clients:\n- type: cohere\n  name: work\n";
        let path = write_config(&guard, original);
        let client = json!({ "type": "claude", "name": "work" });

        let err = save(&path, original, &client, None).unwrap_err();

        assert!(
            err.to_string().starts_with("Duplicate client name 'work'"),
            "{err:#}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert_eq!(fs::read_dir(&guard.path).unwrap().count(), 1);
    }
}
