//! `coyote mcp ...` through the built binary: each verb behaves as the flags
//! it stands for, a bare or unknown verb is a usage error, and the verbs and
//! configured server names complete through `COMPLETE=bash`.

mod common;

use common::cli::{CliSandbox, describe};
use std::fs;
use std::path::PathBuf;

const STDIO_SERVER: &str = "seeded-fs";
const HTTP_SERVER: &str = "seeded-docs";

/// A sandbox with a user-scope `mcp.json` holding one stdio and one http
/// server. With `COYOTE_CONFIG_DIR` set and no legacy file,
/// `paths::mcp_config_file()` resolves to `<config>/mcp.json`.
fn mcp_sandbox() -> CliSandbox {
    let sandbox = CliSandbox::new("coyote-cli-mcp");
    sandbox.seed(
        "config/mcp.json",
        &format!(
            r#"{{"mcpServers": {{
  "{STDIO_SERVER}": {{"type": "stdio", "command": "npx", "args": ["srv"]}},
  "{HTTP_SERVER}": {{"type": "http", "url": "https://docs.example/mcp"}}
}}}}"#
        ),
    );
    sandbox
}

fn mcp_json(sandbox: &CliSandbox) -> PathBuf {
    sandbox.config_dir().join("mcp.json")
}

/// The values `COMPLETE=bash` offers for the last of `words` typed after
/// `coyote`, flags left out, sorted.
fn sorted_completions(sandbox: &CliSandbox, words: &[&str]) -> Vec<String> {
    let mut values = sandbox.complete(words);
    values.sort();
    values
}

/// Stdout, stderr (with the sandbox path masked), exit code, and the
/// `mcp.json` afterwards: everything a consumer can observe from one
/// invocation.
fn observe(sandbox: &CliSandbox, args: &[&str]) -> (Option<i32>, String, String, String) {
    let output = sandbox.run(args);
    let root = sandbox.root().display().to_string();
    let mask = |bytes: &[u8]| String::from_utf8_lossy(bytes).replace(&root, "<ROOT>");
    let mcp_json = fs::read_to_string(mcp_json(sandbox)).unwrap_or_default();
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
    let by_verb = observe(&mcp_sandbox(), verb);
    let by_flag = observe(&mcp_sandbox(), flag);
    assert_eq!(by_verb, by_flag, "{verb:?} vs {flag:?}");
    by_verb
}

fn server_in(mcp_json: &str, name: &str) -> serde_json::Value {
    serde_json::from_str::<serde_json::Value>(mcp_json).unwrap()["mcpServers"][name].clone()
}

fn seeded_mcp_json() -> String {
    let sandbox = mcp_sandbox();
    fs::read_to_string(mcp_json(&sandbox)).unwrap()
}

#[test]
fn mcp_list_prints_what_mcp_list_flag_prints() {
    let sandbox = mcp_sandbox();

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
    let sandbox = mcp_sandbox();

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
    let sandbox = mcp_sandbox();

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
        let sandbox = mcp_sandbox();
        fs::remove_file(mcp_json(&sandbox)).unwrap();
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
    let sandbox = mcp_sandbox();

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

    let sandbox = mcp_sandbox();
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
        &mcp_sandbox(),
        &["mcp", "add", "x", "--url", "https://h", "--", "npx", "srv"],
    );
    let by_flag = observe(
        &mcp_sandbox(),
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
        let by_verb = observe(&mcp_sandbox(), verb);
        let by_flag = observe(&mcp_sandbox(), flag);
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
    let sandbox = mcp_sandbox();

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
    let sandbox = mcp_sandbox();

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
    let sandbox = mcp_sandbox();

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
    let sandbox = mcp_sandbox();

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
        fs::read_to_string(mcp_json(&sandbox)).unwrap(),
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
    let sandbox = mcp_sandbox();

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
        fs::read_to_string(mcp_json(&sandbox)).unwrap(),
        seeded_mcp_json()
    );
}

#[test]
fn mcp_completes_exactly_its_verbs() {
    let sandbox = mcp_sandbox();

    assert_eq!(
        sorted_completions(&sandbox, &["mcp", ""]),
        ["add", "auth", "get", "help", "list", "remove"]
    );
}

/// The verbs share the flags' server-name completer, which offers only
/// http/sse servers, so the stdio server is left out for every verb.
#[test]
fn mcp_server_name_verbs_complete_configured_servers() {
    let sandbox = mcp_sandbox();

    for verb in ["get", "remove", "auth"] {
        assert_eq!(
            sorted_completions(&sandbox, &["mcp", verb, ""]),
            [HTTP_SERVER],
            "{verb}"
        );
    }
}

#[test]
fn mcp_option_values_complete_their_choices() {
    let sandbox = mcp_sandbox();

    assert_eq!(
        sorted_completions(&sandbox, &["mcp", "add", "n", "--transport", ""]),
        ["http", "sse", "stdio"]
    );
    for verb in ["list", "get", "remove", "add"] {
        let mut words = vec!["mcp", verb];
        if verb != "list" {
            words.push("n");
        }
        words.extend(["--scope", ""]);
        assert_eq!(
            sorted_completions(&sandbox, &words),
            ["user", "workspace"],
            "{verb}"
        );
    }
}

#[test]
fn mcp_add_help_shows_force_and_an_example() {
    let sandbox = mcp_sandbox();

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
    let sandbox = mcp_sandbox();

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
    let sandbox = mcp_sandbox();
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
