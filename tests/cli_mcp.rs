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

/// Runs `verb` and `flag` each in a fresh sandbox, asserts every observable
/// part matches, and returns the verb's observation.
fn observe_same_by_verb_and_flag(
    verb: &[&str],
    flag: &[&str],
) -> (Option<i32>, String, String, String) {
    let by_verb = observe(&McpSandbox::new(), verb);
    let by_flag = observe(&McpSandbox::new(), flag);
    assert_eq!(by_verb, by_flag, "{verb:?} vs {flag:?}");
    by_verb
}

fn server_in(mcp_json: &str, name: &str) -> serde_json::Value {
    serde_json::from_str::<serde_json::Value>(mcp_json).unwrap()["mcpServers"][name].clone()
}

fn seeded_mcp_json() -> String {
    let sandbox = McpSandbox::new();
    fs::read_to_string(sandbox.mcp_json()).unwrap()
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
fn mcp_list_and_get_carry_scope_as_the_flags_do() {
    let sandbox = McpSandbox::new();

    for (verb, flag) in [
        (
            &["mcp", "list", "--scope", "workspace"][..],
            &["--mcp-list", "--scope", "workspace"][..],
        ),
        (
            &["mcp", "get", HTTP_SERVER, "--scope", "user"][..],
            &["--mcp-get", HTTP_SERVER, "--scope", "user"][..],
        ),
        (
            &["mcp", "get", HTTP_SERVER, "--scope", "workspace"][..],
            &["--mcp-get", HTTP_SERVER, "--scope", "workspace"][..],
        ),
    ] {
        let by_verb = observe(&sandbox, verb);
        let by_flag = observe(&sandbox, flag);
        assert_eq!(by_verb, by_flag, "{verb:?} vs {flag:?}");
    }
    let user = observe(&sandbox, &["mcp", "get", HTTP_SERVER, "--scope", "user"]);
    assert_eq!(user.0, Some(0), "{user:?}");
    assert!(user.1.contains("https://docs.example/mcp"), "{user:?}");
}

#[test]
fn mcp_list_and_get_on_a_cold_config_match_the_flags() {
    let cold = || {
        let sandbox = McpSandbox::new();
        fs::remove_file(sandbox.mcp_json()).unwrap();
        sandbox
    };

    for (verb, flag) in [
        (&["mcp", "list"][..], &["--mcp-list"][..]),
        (&["mcp", "get", "nope"][..], &["--mcp-get", "nope"][..]),
    ] {
        let by_verb = observe(&cold(), verb);
        let by_flag = observe(&cold(), flag);
        assert_eq!(by_verb, by_flag, "{verb:?} vs {flag:?}");
    }
    let listed = observe(&cold(), &["mcp", "list"]);
    assert_eq!(listed.0, Some(0), "{listed:?}");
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
fn mcp_remove_and_auth_of_an_unknown_server_fail_as_the_flags_do() {
    let removed = observe_same_by_verb_and_flag(
        &["mcp", "remove", "nope", "--force"],
        &["--mcp-remove", "nope", "--mcp-force"],
    );
    assert_eq!(removed.3, seeded_mcp_json(), "{removed:?}");

    let sandbox = McpSandbox::new();
    let by_verb = observe(&sandbox, &["mcp", "auth", "nope"]);
    let by_flag = observe(&sandbox, &["--auth-mcp", "nope"]);
    assert_eq!(by_verb, by_flag);
    assert_ne!(by_verb.0, Some(0), "{by_verb:?}");
}

#[test]
fn mcp_add_of_a_stdio_server_writes_what_the_flags_write() {
    let (code, _, _, mcp_json) = observe_same_by_verb_and_flag(
        &["mcp", "add", "n", "--", "npx", "a", "--b"],
        &["--mcp-add", "n", "--", "npx", "a", "--b"],
    );

    assert_eq!(code, Some(0), "{mcp_json}");
    let server = server_in(&mcp_json, "n");
    assert_eq!(server["command"], "npx", "{mcp_json}");
    assert_eq!(
        server["args"],
        serde_json::json!(["a", "--b"]),
        "{mcp_json}"
    );
}

#[test]
fn mcp_add_of_an_http_server_keeps_header_order_as_the_flags_do() {
    let (code, _, _, mcp_json) = observe_same_by_verb_and_flag(
        &[
            "mcp",
            "add",
            "n",
            "--transport",
            "http",
            "--url",
            "https://h/mcp",
            "--header",
            "A: b",
            "--header",
            "C: d",
        ],
        &[
            "--mcp-add",
            "n",
            "--transport",
            "http",
            "--url",
            "https://h/mcp",
            "--header",
            "A: b",
            "--header",
            "C: d",
        ],
    );

    assert_eq!(code, Some(0), "{mcp_json}");
    assert_eq!(server_in(&mcp_json, "n")["url"], "https://h/mcp");
    let first = mcp_json.find(r#""A": "b""#).expect(&mcp_json);
    let second = mcp_json.find(r#""C": "d""#).expect(&mcp_json);
    assert!(first < second, "{mcp_json}");
}

/// Everything after `--` is the stdio command verbatim, even tokens that
/// spell the verb's own options (`--force`, `--scope`, `--url`) or another
/// `--`.
#[test]
fn mcp_add_keeps_option_like_tokens_after_the_separator_verbatim() {
    let tail = [
        "npx", "srv", "--force", "--scope", "user", "--url", "x", "--", "-v",
    ];
    let verb: Vec<&str> = ["mcp", "add", "n", "--"]
        .iter()
        .chain(&tail)
        .copied()
        .collect();
    let flag: Vec<&str> = ["--mcp-add", "n", "--"]
        .iter()
        .chain(&tail)
        .copied()
        .collect();

    let (code, _, _, mcp_json) = observe_same_by_verb_and_flag(&verb, &flag);

    assert_eq!(code, Some(0), "{mcp_json}");
    let server = server_in(&mcp_json, "n");
    assert_eq!(server["command"], "npx", "{mcp_json}");
    assert_eq!(
        server["args"],
        serde_json::json!([
            "srv", "--force", "--scope", "user", "--url", "x", "--", "-v"
        ]),
        "{mcp_json}"
    );
}

#[test]
fn mcp_add_of_a_stdio_server_with_env_writes_what_the_flags_write() {
    let (code, _, _, mcp_json) = observe_same_by_verb_and_flag(
        &["mcp", "add", "n", "--env", "K=V", "--", "npx", "srv"],
        &["--mcp-add", "n", "--env", "K=V", "--", "npx", "srv"],
    );

    assert_eq!(code, Some(0), "{mcp_json}");
    let server = server_in(&mcp_json, "n");
    assert_eq!(server["env"]["K"], "V", "{mcp_json}");
    assert_eq!(server["command"], "npx", "{mcp_json}");
}

#[test]
fn mcp_add_of_an_sse_server_with_oauth_writes_what_the_flags_write() {
    let (code, _, _, mcp_json) = observe_same_by_verb_and_flag(
        &[
            "mcp",
            "add",
            "s",
            "--transport",
            "sse",
            "--url",
            "https://s/sse",
            "--client-id",
            "cid",
        ],
        &[
            "--mcp-add",
            "s",
            "--transport",
            "sse",
            "--url",
            "https://s/sse",
            "--client-id",
            "cid",
        ],
    );
    assert_eq!(code, Some(0), "{mcp_json}");
    assert_eq!(
        server_in(&mcp_json, "s")["url"],
        "https://s/sse",
        "{mcp_json}"
    );
}

#[test]
fn mcp_add_with_user_scope_writes_what_the_flags_write() {
    let (code, _, _, mcp_json) = observe_same_by_verb_and_flag(
        &["mcp", "add", "n", "--scope", "user", "--", "npx", "a"],
        &["--mcp-add", "n", "--scope", "user", "--", "npx", "a"],
    );

    assert_eq!(code, Some(0), "{mcp_json}");
    assert_eq!(server_in(&mcp_json, "n")["command"], "npx", "{mcp_json}");
}

#[test]
fn mcp_add_of_an_existing_server_is_refused_without_force_and_overwrites_with_it() {
    let refused = observe_same_by_verb_and_flag(
        &["mcp", "add", STDIO_SERVER, "--", "npx", "other"],
        &["--mcp-add", STDIO_SERVER, "--", "npx", "other"],
    );
    assert_ne!(refused.0, Some(0), "{refused:?}");
    assert!(
        refused.2.contains("--mcp-force (--force with"),
        "{refused:?}"
    );
    assert_eq!(refused.3, seeded_mcp_json());

    let forced = observe_same_by_verb_and_flag(
        &["mcp", "add", STDIO_SERVER, "--force", "--", "npx", "other"],
        &[
            "--mcp-add",
            STDIO_SERVER,
            "--mcp-force",
            "--",
            "npx",
            "other",
        ],
    );
    assert_eq!(forced.0, Some(0), "{forced:?}");
    assert_eq!(
        server_in(&forced.3, STDIO_SERVER)["args"],
        serde_json::json!(["other"]),
        "{forced:?}"
    );
}

#[test]
fn mcp_remove_is_refused_without_force_and_removes_with_it() {
    let refused = observe_same_by_verb_and_flag(
        &["mcp", "remove", STDIO_SERVER],
        &["--mcp-remove", STDIO_SERVER],
    );
    assert_ne!(refused.0, Some(0), "{refused:?}");
    assert!(
        refused.2.contains("--mcp-force (--force with"),
        "{refused:?}"
    );
    assert_eq!(refused.3, seeded_mcp_json());

    let forced = observe_same_by_verb_and_flag(
        &["mcp", "remove", STDIO_SERVER, "--force"],
        &["--mcp-remove", STDIO_SERVER, "--mcp-force"],
    );
    assert_eq!(forced.0, Some(0), "{forced:?}");
    assert!(server_in(&forced.3, STDIO_SERVER).is_null(), "{forced:?}");
    assert!(!server_in(&forced.3, HTTP_SERVER).is_null(), "{forced:?}");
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
fn mcp_add_remote_option_mismatches_fail_as_the_flags_do() {
    for (verb, flag) in [
        (
            &["mcp", "add", "x", "--header", "A: b", "--", "npx", "srv"][..],
            &["--mcp-add", "x", "--header", "A: b", "--", "npx", "srv"][..],
        ),
        (
            &[
                "mcp",
                "add",
                "x",
                "--transport",
                "http",
                "--url",
                "https://h",
                "--env",
                "K=V",
            ][..],
            &[
                "--mcp-add",
                "x",
                "--transport",
                "http",
                "--url",
                "https://h",
                "--env",
                "K=V",
            ][..],
        ),
    ] {
        let by_verb = observe(&McpSandbox::new(), verb);
        let by_flag = observe(&McpSandbox::new(), flag);
        assert_eq!(by_verb, by_flag, "{verb:?} vs {flag:?}");
        assert_ne!(by_verb.0, Some(0), "{by_verb:?}");
        assert_eq!(by_verb.3, seeded_mcp_json(), "{by_verb:?}");
    }
}

/// `--transport stdio` with no command after `--` fails as the flag form
/// does, and the error shows the verb form of the stdio example.
#[test]
fn mcp_add_of_a_stdio_server_without_a_command_shows_the_verb_form_hint() {
    let (code, _, stderr, _) = observe_same_by_verb_and_flag(
        &["mcp", "add", "n", "--transport", "stdio"],
        &["--mcp-add", "n", "--transport", "stdio"],
    );

    assert_ne!(code, Some(0), "{stderr}");
    assert!(
        stderr.contains("coyote mcp add NAME -- npx <your-mcp-server>"),
        "{stderr}"
    );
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

#[test]
fn mcp_verbs_with_the_wrong_arity_are_usage_errors() {
    let sandbox = McpSandbox::new();

    for args in [
        &["mcp", "get"][..],
        &["mcp", "remove"][..],
        &["mcp", "auth"][..],
        &["mcp", "list", "extra"][..],
    ] {
        let output = sandbox.run(args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}\n{}",
            describe(&output)
        );
    }
    assert_eq!(
        fs::read_to_string(sandbox.mcp_json()).unwrap(),
        seeded_mcp_json()
    );

    let help = sandbox.run(&["mcp", "--help"]);
    assert_eq!(help.status.code(), Some(0), "{}", describe(&help));
    let stdout = String::from_utf8_lossy(&help.stdout);
    for verb in ["add", "remove", "list", "get", "auth"] {
        assert!(stdout.contains(verb), "{verb}: {stdout}");
    }
}

#[test]
fn mcp_verbs_reject_json_as_a_usage_error() {
    let sandbox = McpSandbox::new();

    for args in [
        &["mcp", "list", "--json"][..],
        &["mcp", "get", HTTP_SERVER, "--json"][..],
        &["mcp", "auth", HTTP_SERVER, "--json"][..],
        &["mcp", "remove", HTTP_SERVER, "--json"][..],
        &["mcp", "add", "n", "--json", "--", "npx", "srv"][..],
    ] {
        let output = sandbox.run(args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}\n{}",
            describe(&output)
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("unexpected argument '--json'"),
            "{args:?}\n{}",
            describe(&output)
        );
    }
    assert_eq!(
        fs::read_to_string(sandbox.mcp_json()).unwrap(),
        seeded_mcp_json()
    );
}

#[test]
fn mcp_completes_exactly_its_verbs() {
    let sandbox = McpSandbox::new();

    assert_eq!(
        sandbox.complete(&["mcp", ""]),
        ["add", "auth", "get", "help", "list", "remove"]
    );
}

#[test]
fn mcp_server_name_verbs_complete_configured_servers() {
    let sandbox = McpSandbox::new();

    for verb in ["get", "remove"] {
        assert_eq!(
            sandbox.complete(&["mcp", verb, ""]),
            [HTTP_SERVER, STDIO_SERVER],
            "{verb}"
        );
    }
    assert_eq!(sandbox.complete(&["mcp", "auth", ""]), [HTTP_SERVER]);
}

/// Get and remove offer every server in either mcp.json, each once, while
/// auth keeps to the user file's http/sse servers.
#[test]
fn get_and_remove_complete_workspace_servers_too() {
    let sandbox = McpSandbox::new();
    fs::write(
        sandbox.root.join("home").join(".mcp.json"),
        format!(
            r#"{{"mcpServers": {{
  "workspace-only": {{"type": "stdio", "command": "npx"}},
  "{HTTP_SERVER}": {{"type": "http", "url": "https://docs.example/mcp"}}
}}}}"#
        ),
    )
    .unwrap();
    let get_and_remove: [&[&str]; 4] = [
        &["mcp", "get", ""],
        &["mcp", "remove", ""],
        &["--mcp-get", ""],
        &["--mcp-remove", ""],
    ];

    for words in get_and_remove {
        assert_eq!(
            sandbox.complete(words),
            [HTTP_SERVER, STDIO_SERVER, "workspace-only"],
            "{words:?}"
        );
        let mut prefixed = words.to_vec();
        *prefixed.last_mut().unwrap() = "w";
        assert_eq!(sandbox.complete(&prefixed), ["workspace-only"], "{words:?}");
    }
    for words in [&["mcp", "auth", ""][..], &["--auth-mcp", ""]] {
        assert_eq!(sandbox.complete(words), [HTTP_SERVER], "{words:?}");
    }

    fs::write(sandbox.mcp_json(), "not json").unwrap();
    for words in get_and_remove {
        assert_eq!(
            sandbox.complete(words),
            [HTTP_SERVER, "workspace-only"],
            "{words:?}"
        );
    }
    for words in [&["mcp", "auth", ""][..], &["--auth-mcp", ""]] {
        assert!(sandbox.complete(words).is_empty(), "{words:?}");
    }
}

#[test]
fn mcp_option_values_complete_their_choices() {
    let sandbox = McpSandbox::new();

    assert_eq!(
        sandbox.complete(&["mcp", "add", "n", "--transport", ""]),
        ["http", "sse", "stdio"]
    );
    for verb in ["list", "get", "remove", "add"] {
        let mut words = vec!["mcp", verb];
        if verb != "list" {
            words.push("n");
        }
        words.extend(["--scope", ""]);
        assert_eq!(sandbox.complete(&words), ["user", "workspace"], "{verb}");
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

#[test]
fn each_mcp_verb_help_shows_an_example() {
    let sandbox = McpSandbox::new();

    for verb in ["add", "remove", "list", "get", "auth", "help"] {
        let output = sandbox.run(&["mcp", verb, "--help"]);

        assert_eq!(
            output.status.code(),
            Some(0),
            "{verb}: {}",
            describe(&output)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout
                .lines()
                .any(|line| line == "Example:" || line == "Examples:"),
            "{verb}: {stdout}"
        );
        assert!(
            stdout.contains(&format!("coyote mcp {verb}")),
            "{verb}: {stdout}"
        );
    }
}

/// A refusal without a TTY names both spellings of the force flag in the
/// recorded wording.
#[test]
fn a_force_refusal_names_mcp_force_and_force_in_the_recorded_wording() {
    for (verb, flag) in [
        (
            &["mcp", "remove", STDIO_SERVER][..],
            &["--mcp-remove", STDIO_SERVER][..],
        ),
        (
            &["mcp", "add", STDIO_SERVER, "--", "npx", "other"][..],
            &["--mcp-add", STDIO_SERVER, "--", "npx", "other"][..],
        ),
    ] {
        let (code, _, stderr, _) = observe_same_by_verb_and_flag(verb, flag);
        assert_ne!(code, Some(0), "{verb:?}: {stderr}");
        assert!(
            stderr.contains(" or pass --mcp-force (--force with `coyote mcp`)."),
            "{verb:?}: {stderr}"
        );
    }
}

/// `mcp help [verb]` prints what `mcp [verb] --help` prints, and exits 0.
#[test]
fn the_help_verb_prints_the_help_of_the_group_or_the_named_verb() {
    let sandbox = McpSandbox::new();
    let cases: [(&[&str], &[&str]); 2] = [
        (&["mcp", "help", "add"], &["mcp", "add", "--help"]),
        (&["mcp", "help"], &["mcp", "--help"]),
    ];

    for (verb, flag) in cases {
        let by_verb = sandbox.run(verb);
        let by_flag = sandbox.run(flag);
        assert_eq!(by_verb.status.code(), Some(0), "{}", describe(&by_verb));
        assert_eq!(by_verb.stdout, by_flag.stdout, "{verb:?}");
    }
    let add = sandbox.run(&["mcp", "help", "add"]);
    assert!(
        String::from_utf8_lossy(&add.stdout).contains("Examples:\n  coyote mcp add github"),
        "{}",
        describe(&add)
    );
}
