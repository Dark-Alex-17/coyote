//! The global config's vault-secret pass leaves worker profile macro steps as written and
//! resolves every other `{{NAME}}` from the vault.

use super::{Config, interpolate_config_secrets, paths};
use crate::client::ClientConfig;
use crate::mesh::work::profile::{ProfileSet, Slot, Step, Template};
use crate::prompt::{PromptAnswer, ScriptedPrompter};
use crate::sandbox::SANDBOX_ENV_FLAG;
use crate::testing::{EnvVarGuard, TempLocalVault, TestConfigDirGuard};
use crate::utils::get_env_name;
use crate::vault::{Vault, interpolate_secrets};
use anyhow::Result;
use serial_test::serial;
use std::fs;

/// An isolated config dir whose config.yaml unlocks a local vault of its own, with the
/// sandbox flag cleared so secrets come from that vault.
pub(crate) struct VaultedConfigDir {
    store: TempLocalVault,
    _sandbox: EnvVarGuard,
    _config_file: EnvVarGuard,
    _config: TestConfigDirGuard,
}

impl VaultedConfigDir {
    pub(crate) fn new(label: &str) -> Self {
        Self {
            _config: TestConfigDirGuard::new(label),
            _config_file: EnvVarGuard::unset(get_env_name("config_file")),
            _sandbox: EnvVarGuard::unset(SANDBOX_ENV_FLAG),
            store: TempLocalVault::new(label),
        }
    }

    pub(crate) fn add_secret(&self, name: &str, value: &str) {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Text(value.to_string())]);
        self.store.vault.add_secret(name, &prompter).unwrap();
    }

    fn vault(&self) -> &Vault {
        &self.store.vault
    }

    /// Writes `yaml` as the global config.yaml, after a `vault_password_file` line naming
    /// the vault's password file, and loads it the way startup does.
    pub(crate) async fn load(&self, yaml: &str) -> Result<Config> {
        let content = format!(
            "vault_password_file: '{}'\n{yaml}",
            self.store.password_file().display()
        );
        fs::write(paths::config_file(), content).unwrap();
        Config::load_with_interpolation(false, false).await
    }
}

const REVIEW_CONFIG: &str = r#"clients:
  - type: openai
    api_key: '{{OPENAI_KEY}}'
mesh:
  worker:
    enabled: true
    default_profile: review
    profiles:
      - name: review
        macro:
          - ".model {{model}}"
          - "{{prompt}}"
        params:
          model:
            type: str
            values: ["openai:gpt-4o", "openai:gpt-4o-mini"]
        outputs: ["{{REPORT_NAME}}"]
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[serial]
async fn macro_placeholders_survive_the_load_while_other_secrets_resolve() {
    let dir = VaultedConfigDir::new("macro-secret-load");
    dir.add_secret("OPENAI_KEY", "sk-from-vault");
    dir.add_secret("REPORT_NAME", "review.md");

    let config = dir.load(REVIEW_CONFIG).await.unwrap();

    assert_eq!(openai_api_key(&config), Some("sk-from-vault"));
    let profile = &config.mesh.worker.profiles[0];
    assert_eq!(profile.macro_lines, [".model {{model}}", "{{prompt}}"]);
    assert_eq!(profile.outputs, ["review.md"]);
    let profiles = ProfileSet::compile(&config.mesh.worker).unwrap();
    assert_eq!(
        profiles.get("review").unwrap().steps(),
        [
            Step::Command {
                verb: "model",
                args: vec![Slot::Param("model".to_string())],
            },
            Step::Prompt(Template(vec![Slot::Param("prompt".to_string())])),
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[serial]
async fn a_missing_secret_outside_the_macro_still_fails_the_load() {
    let dir = VaultedConfigDir::new("macro-secret-missing");
    dir.add_secret("UNUSED", "x");

    let err = dir.load(REVIEW_CONFIG).await.unwrap_err();

    let message = err.to_string();
    assert!(
        message.starts_with(
            "Global config file references secrets that are missing from the vault: [\"OPENAI_KEY\", \"REPORT_NAME\"]\nPlease add these secrets to the vault and try again."
        ),
        "{message}"
    );
}

const PROMPT_PROFILE: &str = r#"mesh:
  worker:
    enabled: true
    default_profile: ask
    profiles:
      - name: ask
        macro: ["{{prompt}}"]
"#;

fn openai_api_key(config: &Config) -> Option<&str> {
    let [ClientConfig::OpenAIConfig(openai)] = config.clients.as_slice() else {
        panic!("expected one openai client: {:?}", config.clients);
    };
    openai.api_key.as_deref()
}

/// Config::load parses the raw file before the secret pass, so it rejects an unquoted
/// placeholder on its own; these two drive the secret pass directly.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[serial]
async fn an_unquoted_secret_resolves_beside_a_placeholder_profile() {
    let dir = VaultedConfigDir::new("macro-secret-unquoted");
    dir.add_secret("KEY", "sk-unquoted");
    let content = format!("clients:\n  - type: openai\n    api_key: {{{{KEY}}}}\n{PROMPT_PROFILE}");

    let (parsed, missing) = interpolate_config_secrets(&content, dir.vault()).unwrap();

    assert!(missing.is_empty(), "{missing:?}");
    let config = Config::load_from_str(&parsed).unwrap();
    assert_eq!(openai_api_key(&config), Some("sk-unquoted"));
    assert_eq!(config.mesh.worker.profiles[0].macro_lines, ["{{prompt}}"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[serial]
async fn a_numeric_secret_resolves_to_a_number_beside_a_placeholder_profile() {
    let dir = VaultedConfigDir::new("macro-secret-numeric");
    dir.add_secret("MAX", "7");
    let content = format!("max_auto_continues: {{{{MAX}}}}\n{PROMPT_PROFILE}");

    let (parsed, missing) = interpolate_config_secrets(&content, dir.vault()).unwrap();

    assert!(missing.is_empty(), "{missing:?}");
    assert_eq!(
        Config::load_from_str(&parsed).unwrap().max_auto_continues,
        7
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[serial]
async fn a_secret_that_adds_a_profile_fails_instead_of_reaching_a_step() {
    let dir = VaultedConfigDir::new("macro-secret-reshape");
    dir.add_secret("EXTRA", "x\n      - name: injected");
    let content = format!("{PROMPT_PROFILE}        notes: {{{{EXTRA}}}}\n");

    let err = interpolate_config_secrets(&content, dir.vault()).unwrap_err();

    assert!(
        err.to_string()
            .starts_with("The global config's worker profiles changed shape"),
        "{err}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[serial]
async fn a_vault_secret_named_like_a_macro_param_stays_out_of_the_macro() {
    let dir = VaultedConfigDir::new("macro-secret-leak");
    dir.add_secret("prompt", "do not leak");

    let config = dir.load(PROMPT_PROFILE).await.unwrap();

    assert_eq!(config.mesh.worker.profiles[0].macro_lines, ["{{prompt}}"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[serial]
async fn a_macro_only_param_is_never_looked_up_in_the_vault() {
    let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
    // Every lookup on this vault fails with an error other than NotFound, which aborts the pass.
    let vault = Vault::sandboxed();

    let (parsed, missing) = interpolate_config_secrets(PROMPT_PROFILE, &vault).unwrap();

    assert!(missing.is_empty(), "{missing:?}");
    assert_eq!(
        Config::load_from_str(&parsed).unwrap().mesh.worker.profiles[0].macro_lines,
        ["{{prompt}}"]
    );
    let shared = format!("notes: '{{{{prompt}}}}'\n{PROMPT_PROFILE}");
    assert!(interpolate_config_secrets(&shared, &vault).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[serial]
async fn a_missing_secret_named_like_a_macro_param_still_fails_elsewhere() {
    let dir = VaultedConfigDir::new("macro-secret-shared-name");
    dir.add_secret("UNUSED", "x");
    let yaml =
        format!("clients:\n  - type: openai\n    api_key: '{{{{prompt}}}}'\n{PROMPT_PROFILE}");

    let err = dir.load(&yaml).await.unwrap_err();

    let message = err.to_string();
    assert!(
        message.starts_with(
            "Global config file references secrets that are missing from the vault: [\"prompt\"]\n"
        ),
        "{message}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[serial]
async fn without_macro_placeholders_the_text_pass_runs_unchanged() {
    let dir = VaultedConfigDir::new("macro-secret-text");
    dir.add_secret("KEY", "resolved");
    let content = "# {{IN_A_COMMENT}}\nkey: '{{KEY}}' # {{TRAILING}}\nmesh: {worker: {profiles: [{name: p, macro: [say hi]}]}}\n";

    let interpolated = interpolate_config_secrets(content, dir.vault()).unwrap();

    assert_eq!(interpolated.1, ["TRAILING"]);
    assert_eq!(
        interpolated,
        interpolate_secrets(content, dir.vault()).unwrap()
    );
}
