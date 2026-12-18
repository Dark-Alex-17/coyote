//! `coyote vault ...` through the built binary: each verb behaves as the flag
//! it stands for, a bare or unknown verb is a usage error, and the verbs and
//! stored secret names complete through `COMPLETE=bash`.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{env, process};

static NEXT: AtomicUsize = AtomicUsize::new(0);

const SEEDED_SECRET: &str = "SEEDED_TOKEN_V7Q";

const DRYRUN_CONFIG_TAIL: &str = r#"clients:
  - type: openai
    name: dryrun
    auth: none
    api_key: unused
    models:
      - name: dry-model
        max_input_tokens: 100000
        supports_function_calling: true
save: false
"#;

/// A config dir with a vault password file, and a local vault holding one
/// secret. The local provider keeps its secrets file at
/// `<XDG_CONFIG_HOME>/<binary name>/vault.yml` and lists names without
/// decrypting, so a hand-written entry is enough to be listed.
struct VaultSandbox {
    root: PathBuf,
}

impl VaultSandbox {
    fn new() -> Self {
        let root = env::temp_dir().join(format!(
            "coyote-cli-vault-{}-{}",
            process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        let sandbox = Self { root };
        fs::create_dir_all(sandbox.config_dir()).unwrap();
        fs::create_dir_all(sandbox.root.join("home")).unwrap();
        fs::create_dir_all(sandbox.xdg_dir().join("coyote")).unwrap();

        let vault_pass = sandbox.config_dir().join("vault-pass");
        fs::write(&vault_pass, "test-password\n").unwrap();
        fs::write(
            sandbox.config_dir().join("config.yaml"),
            format!(
                "model: dryrun:dry-model\ndry_run: true\nvault_password_file: '{}'\n{DRYRUN_CONFIG_TAIL}",
                vault_pass.display()
            ),
        )
        .unwrap();
        fs::write(
            sandbox.xdg_dir().join("coyote").join("vault.yml"),
            format!("{SEEDED_SECRET}: not-a-real-envelope\n"),
        )
        .unwrap();
        sandbox
    }

    fn config_dir(&self) -> PathBuf {
        self.root.join("config")
    }

    fn xdg_dir(&self) -> PathBuf {
        self.root.join("xdg")
    }

    fn command(&self) -> Command {
        let home = self.root.join("home");
        let mut command = Command::new(env!("CARGO_BIN_EXE_coyote"));
        for (key, _) in env::vars_os() {
            if key.to_string_lossy().starts_with("COYOTE_") {
                command.env_remove(key);
            }
        }
        command
            .current_dir(&home)
            .env("COYOTE_CONFIG_DIR", self.config_dir())
            .env("COYOTE_CACHE_DIR", home.join("cache"))
            .env("XDG_CONFIG_HOME", self.xdg_dir())
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("NO_COLOR", "1")
            .env_remove("IS_SANDBOX")
            .stdin(Stdio::null());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    /// The values `COMPLETE=bash` offers for the last of `words` typed after
    /// `coyote`, flags left out.
    fn complete(&self, words: &[&str]) -> Vec<String> {
        let output = self
            .command()
            .env("COMPLETE", "bash")
            .env("_CLAP_COMPLETE_INDEX", words.len().to_string())
            .env_remove("_CLAP_IFS")
            .args(["--", "coyote"])
            .args(words)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", describe(&output));
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with('-'))
            .map(ToString::to_string)
            .collect()
    }
}

impl Drop for VaultSandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn describe(output: &Output) -> String {
    format!(
        "status {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn help_and_version_exit_zero_and_help_lists_no_help_command() {
    let sandbox = VaultSandbox::new();

    let help = sandbox.run(&["--help"]);
    assert_eq!(help.status.code(), Some(0), "{}", describe(&help));
    let stdout = String::from_utf8_lossy(&help.stdout);
    assert!(
        stdout
            .lines()
            .any(|line| line.trim_start().starts_with("vault ")),
        "{stdout}"
    );
    assert!(
        !stdout
            .lines()
            .any(|line| line.trim_start().starts_with("help ")),
        "{stdout}"
    );

    let version = sandbox.run(&["--version"]);
    assert_eq!(version.status.code(), Some(0), "{}", describe(&version));
}

#[test]
fn vault_list_prints_what_list_secrets_prints() {
    let sandbox = VaultSandbox::new();

    let verb = sandbox.run(&["vault", "list"]);
    let flag = sandbox.run(&["--list-secrets"]);

    assert_eq!(verb.status.code(), Some(0), "{}", describe(&verb));
    assert_eq!(verb.status.code(), flag.status.code());
    assert_eq!(verb.stdout, flag.stdout, "{}", describe(&verb));
    assert!(
        String::from_utf8_lossy(&verb.stdout).contains(SEEDED_SECRET),
        "{}",
        describe(&verb)
    );
}

#[test]
fn a_bare_vault_prints_its_help_as_a_usage_error() {
    let sandbox = VaultSandbox::new();

    let output = sandbox.run(&["vault"]);

    // clap reports a missing subcommand under arg_required_else_help as a
    // usage error: help on stderr, exit 2.
    assert_eq!(output.status.code(), Some(2), "{}", describe(&output));
    let stderr = String::from_utf8_lossy(&output.stderr);
    for verb in ["add", "get", "update", "delete", "list"] {
        assert!(
            stderr
                .lines()
                .any(|line| line.trim_start().starts_with(&format!("{verb} "))),
            "{verb} missing from the vault help:\n{stderr}"
        );
    }
}

#[test]
fn an_unknown_vault_verb_exits_two_with_the_quoting_tip() {
    let sandbox = VaultSandbox::new();

    let output = sandbox.run(&["vault", "frobnicate"]);

    assert_eq!(output.status.code(), Some(2), "{}", describe(&output));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("tip: to send a prompt that starts with \"vault\", quote it"),
        "{stderr}"
    );
    assert!(stderr.contains("Usage:"), "{stderr}");
}

#[test]
fn vault_completes_its_verbs_and_stored_secret_names() {
    let sandbox = VaultSandbox::new();

    let verbs = sandbox.complete(&["vault", ""]);
    for verb in ["add", "get", "update", "delete", "list"] {
        assert!(verbs.iter().any(|offered| offered == verb), "{verbs:?}");
    }

    let names = sandbox.complete(&["vault", "get", ""]);
    assert_eq!(names, [SEEDED_SECRET]);
}

/// Stdout, stderr (with the sandbox path masked), exit code, and the vault
/// file afterwards: everything a consumer can observe from one invocation.
fn observe(sandbox: &VaultSandbox, args: &[&str]) -> (Option<i32>, String, String, String) {
    let output = sandbox.run(args);
    let root = sandbox.root.display().to_string();
    let mask = |bytes: &[u8]| String::from_utf8_lossy(bytes).replace(&root, "<ROOT>");
    let vault_file =
        fs::read_to_string(sandbox.xdg_dir().join("coyote").join("vault.yml")).unwrap_or_default();
    (
        output.status.code(),
        mask(&output.stdout),
        mask(&output.stderr),
        vault_file,
    )
}

#[test]
fn each_vault_verb_behaves_exactly_as_its_flag() {
    let cases: [(&[&str], &[&str]); 8] = [
        (
            &["vault", "get", SEEDED_SECRET],
            &["--get-secret", SEEDED_SECRET],
        ),
        (&["vault", "get", "MISSING"], &["--get-secret", "MISSING"]),
        (&["vault", "add", "NEW_ONE"], &["--add-secret", "NEW_ONE"]),
        (
            &["vault", "add", SEEDED_SECRET],
            &["--add-secret", SEEDED_SECRET],
        ),
        (
            &["vault", "update", SEEDED_SECRET],
            &["--update-secret", SEEDED_SECRET],
        ),
        (
            &["vault", "update", "MISSING"],
            &["--update-secret", "MISSING"],
        ),
        (
            &["vault", "delete", SEEDED_SECRET],
            &["--delete-secret", SEEDED_SECRET],
        ),
        (
            &["vault", "delete", "MISSING"],
            &["--delete-secret", "MISSING"],
        ),
    ];

    for (verb, flag) in cases {
        let by_verb = observe(&VaultSandbox::new(), verb);
        let by_flag = observe(&VaultSandbox::new(), flag);
        assert_eq!(by_verb, by_flag, "{verb:?} vs {flag:?}");
    }
}

#[test]
fn a_verb_without_its_secret_name_is_a_usage_error_without_the_tip() {
    let sandbox = VaultSandbox::new();

    for verb in ["add", "get", "update", "delete"] {
        let output = sandbox.run(&["vault", verb]);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{verb}: {}",
            describe(&output)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("SECRET_NAME"), "{verb}: {stderr}");
        assert!(!stderr.contains("tip: to send"), "{verb}: {stderr}");
    }
}

#[test]
fn each_verb_help_has_an_about_line_and_an_example() {
    let sandbox = VaultSandbox::new();

    for verb in ["add", "get", "update", "delete", "list"] {
        let output = sandbox.run(&["vault", verb, "--help"]);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{verb}: {}",
            describe(&output)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("Example:"), "{verb}: {stdout}");
        assert!(
            stdout.contains(&format!("coyote vault {verb}")),
            "{verb}: {stdout}"
        );
        let about = stdout.lines().next().unwrap_or_default();
        assert!(!about.trim().is_empty(), "{verb}: {stdout}");
    }
}

#[test]
fn help_as_the_first_word_is_sent_as_a_prompt() {
    let sandbox = VaultSandbox::new();

    let words = sandbox.run(&["help", "me", "out"]);
    let quoted = sandbox.run(&["help me out"]);

    assert_eq!(words.status.code(), Some(0), "{}", describe(&words));
    assert_eq!(words.status.code(), quoted.status.code());
    assert_eq!(words.stdout, quoted.stdout, "{}", describe(&words));
    assert!(
        !String::from_utf8_lossy(&words.stdout).contains("Usage:"),
        "{}",
        describe(&words)
    );
}

#[test]
fn a_quoted_vault_prompt_reaches_the_model() {
    let sandbox = VaultSandbox::new();

    let quoted = sandbox.run(&["vault is cool"]);
    let after_flag = sandbox.run(&["-m", "dryrun:dry-model", "vault", "is", "cool"]);

    assert_eq!(quoted.status.code(), Some(0), "{}", describe(&quoted));
    assert_eq!(
        after_flag.status.code(),
        Some(0),
        "{}",
        describe(&after_flag)
    );
    assert_eq!(quoted.stdout, after_flag.stdout);
    assert!(
        String::from_utf8_lossy(&quoted.stdout).contains("vault is cool"),
        "{}",
        describe(&quoted)
    );
}
