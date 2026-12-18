//! The shared harness of the CLI command-group suites: a throwaway config,
//! home and XDG dir, and the one env-scrubbed `coyote` command every test
//! spawns.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{env, process};

static NEXT: AtomicUsize = AtomicUsize::new(0);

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

/// A temp root holding a config dir with a vault password file, a home dir
/// and an XDG config dir, removed on drop.
pub struct CliSandbox {
    root: PathBuf,
}

impl CliSandbox {
    pub fn new(prefix: &str) -> Self {
        let root = env::temp_dir().join(format!(
            "{prefix}-{}-{}",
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
        sandbox
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn config_dir(&self) -> PathBuf {
        self.root.join("config")
    }

    pub fn xdg_dir(&self) -> PathBuf {
        self.root.join("xdg")
    }

    /// Writes `contents` to `relative_path` under the root, creating its
    /// parent dirs.
    pub fn seed(&self, relative_path: &str, contents: &str) {
        let path = self.root.join(relative_path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    pub fn command(&self) -> Command {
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

    pub fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    /// The values `COMPLETE=bash` offers for the last of `words` typed after
    /// `coyote`, flags left out.
    pub fn complete(&self, words: &[&str]) -> Vec<String> {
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

impl Drop for CliSandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub fn describe(output: &Output) -> String {
    format!(
        "status {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}
