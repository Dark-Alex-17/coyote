mod references;
mod utils;

use std::env;
use std::fs::read_to_string;
use std::path::PathBuf;

use crate::config::paths;
use crate::sandbox::SANDBOX_ENV_FLAG;
pub(crate) use references::{Owner, Place, Reference, references};
pub(crate) use utils::MissingSecretSentinels;
pub use utils::create_vault_password_file;
pub use utils::interpolate_secrets;
pub use utils::interpolate_secrets_leaving;
pub use utils::interpolate_secrets_marking_missing;
pub use utils::prompt_provider_choice;

use crate::cli::Cli;
use crate::config::AppConfig;
use crate::events::Origin;
use crate::prompt::{PromptAction, PromptAnswer, PromptRequest, Prompter, ask, require_human};
use crate::vault::utils::ensure_password_file_initialized;
use anyhow::{Context, Result, anyhow, bail};
use fancy_regex::Regex;
use gman::providers::SecretProvider;
use gman::providers::SupportedProvider;
use gman::providers::local::LocalProvider;
use log::warn;
use serde_yaml::Value;
use std::cell::RefCell;
use std::sync::{Arc, LazyLock};
use tokio::runtime::Handle;
use uuid::Uuid;

pub static SECRET_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\{\{([^{}]+)}}").unwrap());

tokio::task_local! {
    static NOTICES: RefCell<Vec<String>>;
}

/// Runs `fut` with the lines the vault would print collected instead,
/// for a caller with no terminal of its own, such as a detached job.
/// Tokio task locals do not cross `tokio::spawn`, so only vault calls
/// made on `fut`'s own task are collected.
pub(crate) async fn collecting_notices<F: Future>(fut: F) -> (F::Output, Vec<String>) {
    NOTICES
        .scope(RefCell::new(Vec::new()), async {
            let output = fut.await;
            (output, NOTICES.with(RefCell::take))
        })
        .await
}

fn announce(line: &str) {
    if NOTICES
        .try_with(|notices| notices.borrow_mut().push(line.to_string()))
        .is_err()
    {
        println!("{line}");
    }
}

#[derive(Debug, Default, Clone)]
pub struct Vault {
    pub(crate) provider: SupportedProvider,
    sandbox_mode: bool,
}

pub type GlobalVault = Arc<Vault>;

impl Vault {
    pub fn init_bare() -> Result<Self> {
        let config_path = paths::config_file();
        if !config_path.exists() {
            bail!(
                "Coyote config not found at {}. Run first-run setup before using the vault.",
                config_path.display()
            );
        }
        let content = read_to_string(&config_path)
            .with_context(|| format!("failed to read config at {}", config_path.display()))?;
        let value: Value = serde_yaml::from_str(&content)
            .with_context(|| format!("failed to parse config at {}", config_path.display()))?;

        let provider = match value.get("secrets_provider") {
            Some(v) if !v.is_null() => serde_yaml::from_value::<SupportedProvider>(v.clone())
                .with_context(|| "failed to parse 'secrets_provider' from config")?,
            _ => {
                let password_file = value
                    .get("vault_password_file")
                    .and_then(|v| v.as_str())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| AppConfig::default().vault_password_file());
                SupportedProvider::Local {
                    provider_def: LocalProvider {
                        password_file: Some(password_file),
                        git_branch: None,
                        ..LocalProvider::default()
                    },
                }
            }
        };

        Ok(Self {
            provider,
            sandbox_mode: false,
        })
    }

    pub fn default_local() -> Self {
        Self {
            provider: SupportedProvider::Local {
                provider_def: LocalProvider {
                    password_file: Some(AppConfig::default().vault_password_file()),
                    git_branch: None,
                    ..LocalProvider::default()
                },
            },
            sandbox_mode: false,
        }
    }

    pub fn from_provider(provider: SupportedProvider) -> Self {
        Self {
            provider,
            sandbox_mode: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn sandboxed() -> Self {
        Self {
            sandbox_mode: true,
            ..Self::default()
        }
    }

    pub fn init(config: &AppConfig) -> Result<Self> {
        let mut vault = Self::init_lenient(config);
        if !vault.sandbox_mode
            && let SupportedProvider::Local { provider_def } = &mut vault.provider
        {
            ensure_password_file_initialized(provider_def)?;
        }

        Ok(vault)
    }

    pub fn init_lenient(config: &AppConfig) -> Self {
        if env::var_os(SANDBOX_ENV_FLAG).is_some() {
            return Self {
                sandbox_mode: true,
                ..Self::default()
            };
        }

        let provider = match &config.secrets_provider {
            Some(p) => p.clone(),
            None => SupportedProvider::Local {
                provider_def: LocalProvider {
                    password_file: Some(config.vault_password_file()),
                    ..LocalProvider::default()
                },
            },
        };

        Self {
            provider,
            sandbox_mode: false,
        }
    }

    pub fn local_password_file(&self) -> Result<PathBuf> {
        match &self.provider {
            SupportedProvider::Local { provider_def } => provider_def
                .password_file
                .clone()
                .with_context(|| "A password file is required for the local provider"),
            _ => Err(anyhow!(
                "password_file is only available for the local provider"
            )),
        }
    }

    fn provider_ref(&self) -> &dyn SecretProvider {
        match &self.provider {
            SupportedProvider::Local { provider_def } => provider_def,
            SupportedProvider::AwsSecretsManager { provider_def } => provider_def,
            SupportedProvider::GcpSecretManager { provider_def } => provider_def,
            SupportedProvider::AzureKeyVault { provider_def } => provider_def,
            SupportedProvider::Gopass { provider_def } => provider_def,
            SupportedProvider::OnePassword { provider_def } => provider_def,
        }
    }

    /// What the secrets are kept in, as a user would name it.
    pub(crate) fn provider_label(&self) -> &'static str {
        match &self.provider {
            SupportedProvider::Local { .. } => "local vault",
            SupportedProvider::AwsSecretsManager { .. } => "AWS Secrets Manager",
            SupportedProvider::GcpSecretManager { .. } => "GCP Secret Manager",
            SupportedProvider::AzureKeyVault { .. } => "Azure Key Vault",
            SupportedProvider::Gopass { .. } => "gopass",
            SupportedProvider::OnePassword { .. } => "1Password",
        }
    }

    /// The secret's value, masked, re-asked until it is non-empty.
    fn ask_secret_value(prompter: &dyn Prompter) -> Result<String> {
        let label = "Enter the secret value:";
        let mut question = label.to_string();
        loop {
            let req = PromptRequest::new(PromptAction::Password, &question, Origin::detached());
            let value = ask(prompter, req)
                .and_then(PromptAnswer::into_text)
                .with_context(|| "unable to read secret from input")?;
            if value.is_empty() {
                question = crate::prompt::reask("A response is required.", label);
                continue;
            }
            return Ok(value);
        }
    }

    pub fn add_secret(&self, secret_name: &str, prompter: &dyn Prompter) -> Result<()> {
        if self.sandbox_mode {
            bail!(
                "Vault management is disabled in sandbox mode. Use `coyote --add-secret` on your host."
            );
        }
        require_human(prompter, format_args!("add secret '{secret_name}'"), ".")?;
        let secret_value = Self::ask_secret_value(prompter)?;
        self.set_secret_value(secret_name, &secret_value)?;
        announce(&format!("✓ Secret '{secret_name}' added to the vault.")); // debris-exempt: the vault's existing output

        Ok(())
    }

    /// [`Self::add_secret`] with a value the caller already holds, for a
    /// wizard that asked for it itself.
    pub(crate) fn set_secret_value(&self, secret_name: &str, secret_value: &str) -> Result<()> {
        if self.sandbox_mode {
            bail!(
                "Vault management is disabled in sandbox mode. Use `coyote --add-secret` on your host."
            );
        }
        let h = Handle::current();
        tokio::task::block_in_place(|| {
            h.block_on(self.provider_ref().set_secret(secret_name, secret_value))
        })?;

        Ok(())
    }

    pub fn get_secret(&self, secret_name: &str, display_output: bool) -> Result<String> {
        if self.sandbox_mode {
            bail!(
                "Vault management is disabled in sandbox mode. Use `coyote --add-secret` on your host."
            );
        }
        let h = Handle::current();
        let secret = tokio::task::block_in_place(|| {
            h.block_on(self.provider_ref().get_secret(secret_name))
        })?;

        if display_output {
            println!("{}", secret);
        }

        Ok(secret)
    }

    pub fn update_secret(&self, secret_name: &str, prompter: &dyn Prompter) -> Result<()> {
        if self.sandbox_mode {
            bail!(
                "Vault management is disabled in sandbox mode. Use `coyote --add-secret` on your host."
            );
        }
        require_human(prompter, format_args!("update secret '{secret_name}'"), ".")?;
        let secret_value = Self::ask_secret_value(prompter)?;
        self.update_secret_value(secret_name, &secret_value)?;
        announce(&format!("✓ Secret '{secret_name}' updated in the vault.")); // debris-exempt: the vault's existing output

        Ok(())
    }

    /// [`Self::update_secret`] with a value the caller already holds.
    /// Unlike [`Self::set_secret_value`] it replaces a value the vault
    /// already has.
    pub(crate) fn update_secret_value(&self, secret_name: &str, secret_value: &str) -> Result<()> {
        if self.sandbox_mode {
            bail!(
                "Vault management is disabled in sandbox mode. Use `coyote --add-secret` on your host."
            );
        }
        let h = Handle::current();
        tokio::task::block_in_place(|| {
            h.block_on(self.provider_ref().update_secret(secret_name, secret_value))
        })?;

        Ok(())
    }

    pub fn delete_secret(&self, secret_name: &str) -> Result<()> {
        self.delete_secret_value(secret_name)?;
        println!("✓ Secret '{secret_name}' deleted from the vault.");

        Ok(())
    }

    /// [`Self::delete_secret`] without its printed line.
    pub(crate) fn delete_secret_value(&self, secret_name: &str) -> Result<()> {
        if self.sandbox_mode {
            bail!(
                "Vault management is disabled in sandbox mode. Use `coyote --add-secret` on your host."
            );
        }
        let h = Handle::current();
        tokio::task::block_in_place(|| h.block_on(self.provider_ref().delete_secret(secret_name)))?;

        Ok(())
    }

    pub fn list_secrets(&self, display_output: bool) -> Result<Vec<String>> {
        if self.sandbox_mode {
            bail!(
                "Vault management is disabled in sandbox mode. Use `coyote --add-secret` on your host."
            );
        }
        let h = Handle::current();
        let secrets =
            tokio::task::block_in_place(|| h.block_on(self.provider_ref().list_secrets()))?;

        if display_output {
            if secrets.is_empty() {
                println!("The vault is empty.");
            } else {
                for key in &secrets {
                    println!("{}", key);
                }
            }
        }

        Ok(secrets)
    }

    pub fn auth_hint(&self) -> Option<&'static str> {
        match &self.provider {
            SupportedProvider::AwsSecretsManager { .. } => Some(
                "Try `aws sso login` (for SSO setups) or `aws configure` (for static keys), then retry.",
            ),
            SupportedProvider::GcpSecretManager { .. } => {
                Some("Try `gcloud auth application-default login`, then retry.")
            }
            SupportedProvider::AzureKeyVault { .. } => Some("Try `az login`, then retry."),
            SupportedProvider::Gopass { .. } => {
                Some("Make sure `gopass init` has been run and `gopass` is on your PATH.")
            }
            SupportedProvider::OnePassword { .. } => Some("Try `op signin`, then retry."),
            SupportedProvider::Local { .. } => None,
        }
    }

    pub fn validate_round_trip(&self) -> Result<()> {
        const PROBE_VALUE: &str = "ok";
        let probe_key = format!("coyote-setup-probe-{}", Uuid::new_v4().simple());

        let h = Handle::current();
        let result: Result<()> = tokio::task::block_in_place(|| {
            h.block_on(async {
                self.provider_ref()
                    .set_secret(&probe_key, PROBE_VALUE)
                    .await
                    .with_context(|| "vault write probe failed")?;
                let got = self
                    .provider_ref()
                    .get_secret(&probe_key)
                    .await
                    .with_context(|| "vault read probe failed")?;
                if got != PROBE_VALUE {
                    if let Err(cleanup_err) = self.provider_ref().delete_secret(&probe_key).await {
                        warn!("vault probe cleanup failed for key '{probe_key}': {cleanup_err}");
                    }
                    bail!("vault read probe returned an unexpected value");
                }

                self.provider_ref()
                    .delete_secret(&probe_key)
                    .await
                    .with_context(|| "vault delete probe failed")?;

                Ok(())
            })
        });

        result.with_context(|| {
            let base = "Vault validation failed. Check that your credentials have permission to create, read, and delete secrets in the configured backend.";
            match self.auth_hint() {
                Some(hint) => format!("{base}\n\nHint: {hint}"),
                None => base.to_string(),
            }
        })?;

        println!("✓ Vault validation succeeded.");
        Ok(())
    }

    pub fn handle_vault_flags(cli: &Cli, vault: &Vault, prompter: &dyn Prompter) -> Result<()> {
        if let Some(secret_name) = &cli.add_secret {
            vault.add_secret(secret_name, prompter)?;
        }

        if let Some(secret_name) = &cli.get_secret {
            vault.get_secret(secret_name, true)?;
        }

        if let Some(secret_name) = &cli.update_secret {
            vault.update_secret(secret_name, prompter)?;
        }

        if let Some(secret_name) = &cli.delete_secret {
            vault.delete_secret(secret_name)?;
        }

        if cli.list_secrets {
            if vault.sandbox_mode {
                println!(
                    "The vault is unavailable in sandbox mode. Use `coyote --list-secrets` on your host."
                );
            } else {
                vault.list_secrets(true)?;
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt::{HeadlessPrompter, NeedsHuman, ScriptedPrompter};
    use crate::testing::TempLocalVault;
    use serial_test::serial;

    /// Secret entry asks for the value through the prompter, so under the
    /// full-screen UI it is a masked modal rather than a refusal, and the
    /// answer is what the provider stores.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn secret_entry_under_the_tui_asks_through_the_prompter() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let store = TempLocalVault::new("tui-entry");
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Text("s3cret".to_string()),
            PromptAnswer::Text("s3cret-two".to_string()),
        ]);

        store.vault.add_secret("tui-entered", &prompter).unwrap();
        assert!(store.has_secrets_file());
        assert_eq!(
            store.vault.get_secret("tui-entered", false).unwrap(),
            "s3cret"
        );
        store.vault.update_secret("tui-entered", &prompter).unwrap();
        assert_eq!(
            store.vault.get_secret("tui-entered", false).unwrap(),
            "s3cret-two"
        );

        let requests = prompter.requests();
        assert_eq!(requests.len(), 2);
        for req in &requests {
            assert_eq!(req.action, PromptAction::Password);
            assert_eq!(req.question, "Enter the secret value:");
        }
    }

    /// Off the UI, the value is only asked for when stdout is a terminal;
    /// without one the entry is refused before the prompter is consulted
    /// and nothing reaches the provider.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn without_a_terminal_secret_entry_is_refused_before_asking_and_writes_nothing() {
        let _script = crate::config::conflict::prompt_script::install_non_interactive();
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let store = TempLocalVault::new("no-terminal");
        let prompter = ScriptedPrompter::refusing();

        let err = store.vault.add_secret("x", &prompter).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Refusing to add secret 'x' non-interactively. Re-run in a terminal."
        );

        let err = store.vault.update_secret("x", &prompter).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Refusing to update secret 'x' non-interactively. Re-run in a terminal."
        );

        assert!(prompter.requests().is_empty());
        assert!(!store.has_secrets_file());
    }

    /// An empty value is asked again with inquire's own wording in front
    /// of the label; the first non-empty one lands.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn an_empty_secret_value_is_asked_again() {
        let _script = crate::config::conflict::prompt_script::install(&[]);
        let store = TempLocalVault::new("re-ask");
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Text(String::new()),
            PromptAnswer::Text("s3cret".to_string()),
        ]);

        store.vault.add_secret("re-asked", &prompter).unwrap();

        assert_eq!(store.vault.get_secret("re-asked", false).unwrap(), "s3cret");
        let questions: Vec<String> = prompter
            .requests()
            .into_iter()
            .map(|req| req.question)
            .collect();
        assert_eq!(
            questions,
            vec![
                "Enter the secret value:",
                "A response is required. Enter the secret value:"
            ]
        );
    }

    /// A cancelled entry keeps the wording the inquire widget's failure
    /// had, and a run with no human is refused before anything is
    /// written.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn secret_entry_without_an_answer_writes_nothing() {
        let _script = crate::config::conflict::prompt_script::install(&[]);
        let store = TempLocalVault::new("no-answer");

        let cancelled = ScriptedPrompter::new(vec![PromptAnswer::Cancelled]);
        let err = store.vault.add_secret("never", &cancelled).unwrap_err();
        assert_eq!(err.to_string(), "unable to read secret from input");

        for err in [
            store
                .vault
                .add_secret("never", &HeadlessPrompter)
                .unwrap_err(),
            store
                .vault
                .update_secret("never", &HeadlessPrompter)
                .unwrap_err(),
        ] {
            assert!(NeedsHuman::caused(&err), "{err:#}");
        }
        assert!(!store.has_secrets_file());
    }

    /// A run with no human refuses the secret value with the typed
    /// password refusal, draws nothing on the terminal and writes no
    /// vault file.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn headless_add_secret_is_a_typed_password_refusal_with_nothing_on_stdout() {
        let _script = crate::config::conflict::prompt_script::install(&[]);
        let store = TempLocalVault::new("headless");
        let (saved, mut reader) = crate::testing::capture_stdout();

        let err = store
            .vault
            .add_secret("never", &HeadlessPrompter)
            .unwrap_err();

        drop(saved);
        let out = crate::testing::read_all(&mut reader);
        assert!(out.is_empty(), "{out:?}");
        assert!(
            matches!(
                err.root_cause().downcast_ref::<NeedsHuman>(),
                Some(NeedsHuman::Prompt(PromptAction::Password))
            ),
            "{err:#}"
        );
        assert!(!store.has_secrets_file());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn collected_notices_are_not_printed_and_uncollected_ones_still_are() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let store = TempLocalVault::new("notices");
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Text("first".to_string()),
            PromptAnswer::Text("second".to_string()),
        ]);
        let (saved, mut reader) = crate::testing::capture_stdout();

        let (added, notices) =
            collecting_notices(async { store.vault.add_secret("collected", &prompter) }).await;
        added.unwrap();
        store.vault.add_secret("printed", &prompter).unwrap();

        drop(saved);
        let out = crate::testing::read_all(&mut reader);
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(
            notices[0].ends_with("Secret 'collected' added to the vault."),
            "{notices:?}"
        );
        assert!(!out.contains("'collected'"), "{out:?}");
        assert!(
            out.contains("Secret 'printed' added to the vault."),
            "{out:?}"
        );
    }

    #[test]
    fn secret_re_matches_double_braces() {
        let captures = SECRET_RE.captures("{{MY_SECRET}}").unwrap().unwrap();
        assert_eq!(&captures[1], "MY_SECRET");
    }

    #[test]
    fn secret_re_matches_with_surrounding_text() {
        let text = "key={{API_KEY}} here";
        let captures = SECRET_RE.captures(text).unwrap().unwrap();
        assert_eq!(&captures[1], "API_KEY");
    }

    #[test]
    fn secret_re_no_match_single_braces() {
        let result = SECRET_RE.captures("{NOT_SECRET}").unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn secret_re_no_match_plain_text() {
        let result = SECRET_RE.captures("just plain text").unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn secret_re_matches_with_spaces() {
        let captures = SECRET_RE.captures("{{ SPACED }}").unwrap().unwrap();
        assert_eq!(&captures[1], " SPACED ");
    }

    #[test]
    fn vault_default_creates_instance() {
        let vault = Vault::default();
        assert!(vault.local_password_file().is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn a_value_set_directly_reads_back() {
        let store = TempLocalVault::new("set-value");

        store.vault.set_secret_value("direct", "s3cret").unwrap();

        assert_eq!(store.vault.get_secret("direct", false).unwrap(), "s3cret");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn setting_a_value_is_refused_in_sandbox() {
        let vault = Vault::sandboxed();

        let err = vault.set_secret_value("direct", "s3cret").unwrap_err();

        assert!(
            err.to_string()
                .contains("Vault management is disabled in sandbox mode"),
            "{err}"
        );
        let err = vault.update_secret_value("direct", "s3cret").unwrap_err();
        assert!(
            err.to_string()
                .contains("Vault management is disabled in sandbox mode"),
            "{err}"
        );
    }

    /// Setting a name the vault already has is refused; updating it
    /// replaces the value.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn a_value_updated_directly_replaces_the_old_one() {
        let store = TempLocalVault::new("update-value");
        store.vault.set_secret_value("direct", "first").unwrap();

        assert!(store.vault.set_secret_value("direct", "second").is_err());
        store.vault.update_secret_value("direct", "second").unwrap();

        assert_eq!(store.vault.get_secret("direct", false).unwrap(), "second");
    }

    #[test]
    fn vault_disabled_in_sandbox() {
        let prev = std::env::var_os("IS_SANDBOX");
        unsafe {
            std::env::set_var("IS_SANDBOX", "1");
        }

        let vault = Vault::init(&AppConfig::default()).unwrap();
        let prompter = ScriptedPrompter::refusing();

        let check = |err: anyhow::Error| {
            let msg = err.to_string();
            assert!(
                msg.contains("Vault management is disabled in sandbox mode"),
                "expected vault-disabled error, got: {msg}"
            );
        };

        check(vault.add_secret("test", &prompter).unwrap_err());
        check(vault.get_secret("test", false).unwrap_err());
        check(vault.update_secret("test", &prompter).unwrap_err());
        check(vault.delete_secret("test").unwrap_err());
        check(vault.list_secrets(false).unwrap_err());

        unsafe {
            match prev {
                Some(v) => std::env::set_var("IS_SANDBOX", v),
                None => std::env::remove_var("IS_SANDBOX"),
            }
        }
    }

    #[test]
    fn list_secrets_flag_ok_in_sandbox() {
        use clap::Parser;

        // Built directly rather than via IS_SANDBOX so this test cannot race
        // the env juggling in vault_disabled_in_sandbox.
        let vault = Vault {
            sandbox_mode: true,
            ..Vault::default()
        };
        let cli = Cli::try_parse_from(["coyote", "--list-secrets"]).unwrap();

        // Pins the --list-secrets sandbox contract: rc=0 with an informational
        // readout instead of the hard failure the mutating flags keep. The
        // message goes straight to stdout, so only Ok is asserted here.
        Vault::handle_vault_flags(&cli, &vault, &ScriptedPrompter::refusing())
            .expect("--list-secrets must succeed in sandbox mode");
    }
}
