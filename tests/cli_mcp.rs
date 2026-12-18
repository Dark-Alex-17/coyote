//! `coyote mcp ...` through the built binary: each verb behaves as the flags
//! it stands for, a bare or unknown verb is a usage error, and the verbs and
//! configured server names complete through `COMPLETE=bash`.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{env, process};

static NEXT: AtomicUsize = AtomicUsize::new(0);

const STDIO_SERVER: &str = "seeded-fs";
const HTTP_SERVER: &str = "seeded-docs";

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

/// A config dir with a vault password file and a user-scope `mcp.json`
/// holding one stdio and one http server. With `COYOTE_CONFIG_DIR` set and no
/// legacy file, `paths::mcp_config_file()` resolves to `<config>/mcp.json`.
struct McpSandbox {
    root: PathBuf,
}

impl McpSandbox {
    fn new() -> Self {
        let root = env::temp_dir().join(format!(
            "coyote-cli-mcp-{}-{}",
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
            sandbox.mcp_json(),
            format!(
                r#"{{"mcpServers": {{
  "{STDIO_SERVER}": {{"type": "stdio", "command": "npx", "args": ["srv"]}},
  "{HTTP_SERVER}": {{"type": "http", "url": "https://docs.example/mcp"}}
}}}}"#
            ),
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

    fn mcp_json(&self) -> PathBuf {
        self.config_dir().join("mcp.json")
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
    /// `coyote`, flags left out, sorted.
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
        let mut values: Vec<String> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with('-'))
            .map(ToString::to_string)
            .collect();
        values.sort();
        values
    }
}

impl Drop for McpSandbox {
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

/// Stdout, stderr (with the sandbox path masked), exit code, and the
/// `mcp.json` afterwards: everything a consumer can observe from one
/// invocation.
fn observe(sandbox: &McpSandbox, args: &[&str]) -> (Option<i32>, String, String, String) {
    let output = sandbox.run(args);
    let root = sandbox.root.display().to_string();
    let mask = |bytes: &[u8]| String::from_utf8_lossy(bytes).replace(&root, "<ROOT>");
    let mcp_json = fs::read_to_string(sandbox.mcp_json()).unwrap_or_default();
    (
        output.status.code(),
        mask(&output.stdout),
        mask(&output.stderr),
        mcp_json,
    )
}

#[test]
fn mcp_list_prints_what_mcp_list_flag_prints() {
    let sandbox = McpSandbox::new();

    for (verb, flag) in [
        (&["mcp", "list"][..], &["--mcp-list"][..]),
        (
            &["mcp", "list", "--scope", "user"][..],
            &["--mcp-list", "--scope", "user"][..],
        ),
    ] {
        let by_verb = observe(&sandbox, verb);
        let by_flag = observe(&sandbox, flag);
        assert_eq!(by_verb, by_flag, "{verb:?} vs {flag:?}");
        assert_eq!(by_verb.0, Some(0), "{by_verb:?}");
        assert!(by_verb.1.contains(STDIO_SERVER), "{by_verb:?}");
        assert!(by_verb.1.contains(HTTP_SERVER), "{by_verb:?}");
    }
}

#[test]
fn mcp_get_prints_what_mcp_get_flag_prints() {
    let sandbox = McpSandbox::new();

    for name in [STDIO_SERVER, HTTP_SERVER, "missing"] {
        let by_verb = observe(&sandbox, &["mcp", "get", name]);
        let by_flag = observe(&sandbox, &["--mcp-get", name]);
        assert_eq!(by_verb, by_flag, "{name}");
    }
    let found = observe(&sandbox, &["mcp", "get", HTTP_SERVER]);
    assert_eq!(found.0, Some(0), "{found:?}");
    assert!(found.1.contains("https://docs.example/mcp"), "{found:?}");
}

#[test]
fn mcp_auth_of_a_stdio_server_fails_as_auth_mcp_does() {
    let sandbox = McpSandbox::new();

    let by_verb = observe(&sandbox, &["mcp", "auth", STDIO_SERVER]);
    let by_flag = observe(&sandbox, &["--auth-mcp", STDIO_SERVER]);

    assert_eq!(by_verb, by_flag);
    assert_ne!(by_verb.0, Some(0), "{by_verb:?}");
    assert!(
        by_verb
            .2
            .contains("is a stdio server; OAuth is only supported for http/sse servers"),
        "{by_verb:?}"
    );
}

#[test]
fn mcp_add_of_a_stdio_server_with_a_url_fails_as_the_flags_do() {
    let by_verb = observe(
        &McpSandbox::new(),
        &["mcp", "add", "x", "--url", "https://h", "--", "npx", "srv"],
    );
    let by_flag = observe(
        &McpSandbox::new(),
        &["--mcp-add", "x", "--url", "https://h", "--", "npx", "srv"],
    );

    assert_eq!(by_verb, by_flag);
    assert_ne!(by_verb.0, Some(0), "{by_verb:?}");
    assert!(by_verb.2.contains("does not accept --url"), "{by_verb:?}");
}

#[test]
fn a_bare_mcp_prints_its_help_as_a_usage_error() {
    let sandbox = McpSandbox::new();

    let output = sandbox.run(&["mcp"]);

    // clap reports a missing subcommand under arg_required_else_help as a
    // usage error: help on stderr, exit 2.
    assert_eq!(output.status.code(), Some(2), "{}", describe(&output));
    let stderr = String::from_utf8_lossy(&output.stderr);
    for verb in ["add", "remove", "list", "get", "auth"] {
        assert!(
            stderr
                .lines()
                .any(|line| line.trim_start().starts_with(&format!("{verb} "))),
            "{verb} missing from the mcp help:\n{stderr}"
        );
    }
    assert!(stderr.contains("Examples:\n  coyote mcp list"), "{stderr}");
}

#[test]
fn an_unknown_mcp_verb_exits_two_with_the_quoting_tip_and_no_model_output() {
    let sandbox = McpSandbox::new();

    let output = sandbox.run(&["mcp", "tell", "me", "a", "joke"]);

    assert_eq!(output.status.code(), Some(2), "{}", describe(&output));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "tip: to send a prompt that starts with \"mcp\", quote it: coyote \"mcp ...\""
        ),
        "{stderr}"
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("tell me a joke"),
        "{}",
        describe(&output)
    );
}

#[test]
fn a_quoted_mcp_prompt_reaches_the_model_and_an_unquoted_one_is_a_usage_error() {
    let sandbox = McpSandbox::new();

    let quoted = sandbox.run(&["mcp is a protocol"]);
    assert_eq!(quoted.status.code(), Some(0), "{}", describe(&quoted));
    assert!(
        String::from_utf8_lossy(&quoted.stdout).contains("mcp is a protocol"),
        "{}",
        describe(&quoted)
    );

    let unquoted = sandbox.run(&["mcp", "is", "a", "protocol"]);
    assert_eq!(unquoted.status.code(), Some(2), "{}", describe(&unquoted));
    assert!(
        String::from_utf8_lossy(&unquoted.stderr)
            .contains("tip: to send a prompt that starts with \"mcp\", quote it"),
        "{}",
        describe(&unquoted)
    );
}

/// Clap leaves its generated `help` verb out of the completions.
#[test]
fn mcp_completes_exactly_its_verbs() {
    let sandbox = McpSandbox::new();

    assert_eq!(
        sandbox.complete(&["mcp", ""]),
        ["add", "auth", "get", "list", "remove"]
    );
}

/// The server-name completer offers only http/sse servers, since it serves
/// `--auth-mcp`; the stdio server is left out for every verb.
#[test]
fn mcp_server_name_verbs_complete_configured_servers() {
    let sandbox = McpSandbox::new();

    for verb in ["get", "remove", "auth"] {
        assert_eq!(
            sandbox.complete(&["mcp", verb, ""]),
            [HTTP_SERVER],
            "{verb}"
        );
    }
}

#[test]
fn mcp_add_help_shows_force_and_an_example() {
    let sandbox = McpSandbox::new();

    let output = sandbox.run(&["mcp", "add", "--help"]);

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("--force"), "{stdout}");
    assert!(!stdout.contains("--mcp-force"), "{stdout}");
    assert!(stdout.contains("Examples:"), "{stdout}");
    assert!(stdout.contains("coyote mcp add fs -- npx"), "{stdout}");
}
