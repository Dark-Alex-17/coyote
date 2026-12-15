//! Binary-level contract for the REPL's `.mcp add`, driven through a macro
//! (the non-interactive path that runs REPL lines through the real binary)
//! from a cold config dir: stdio and http adds land in the user mcp.json,
//! `--scope workspace` lands in the workspace one, `--force` overwrites, and
//! a run with nowhere to ask refuses a clash or a missing vault secret
//! naming the REPL spellings and writing nothing.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{env, process};

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fresh_config_dir(label: &str) -> (PathBuf, TempDirGuard) {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = env::temp_dir().join(format!(
        "coyote-mcp-add-repl-{label}-{}-{unique}",
        process::id()
    ));
    fs::create_dir_all(dir.join("home")).unwrap();
    fs::create_dir_all(dir.join("macros")).unwrap();
    let vault_pass = dir.join("vault-pass");
    fs::write(&vault_pass, "test-password\n").unwrap();
    fs::write(
        dir.join("config.yaml"),
        format!(
            "model: dryrun:dry-model\n\
             dry_run: true\n\
             vault_password_file: '{}'\n\
             clients:\n\
             \x20 - type: openai\n\
             \x20   name: dryrun\n\
             \x20   auth: none\n\
             \x20   api_key: 'unused'\n\
             \x20   models:\n\
             \x20     - name: dry-model\n\
             \x20       max_input_tokens: 100000\n\
             save: false\n\
             memory: false\n\
             stream: false\n",
            vault_pass.display(),
        ),
    )
    .unwrap();
    let guard = TempDirGuard(dir.clone());
    (dir, guard)
}

/// Writes a macro of `steps` and runs it with stdin closed.
fn run_macro(dir: &Path, name: &str, steps: &[&str]) -> Output {
    let body: String = steps
        .iter()
        .map(|s| format!("  - '{}'\n", s.replace('\'', "''")))
        .collect();
    fs::write(
        dir.join("macros").join(format!("{name}.yaml")),
        format!("isolated: false\nsteps:\n{body}"),
    )
    .unwrap();
    let home = dir.join("home");
    Command::new(env!("CARGO_BIN_EXE_coyote"))
        .args(["--macro", name])
        .current_dir(dir)
        .env("COYOTE_CONFIG_DIR", dir)
        .env("COYOTE_CACHE_DIR", dir.join("cache"))
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("NO_COLOR", "1")
        .env_remove("COYOTE_LOG_PATH")
        .env_remove("COYOTE_COMMAND_PREFIX")
        .env_remove("COYOTE_WORKSPACE_CONFIG_DIR")
        .env_remove("IS_SANDBOX")
        .env_remove("COYOTE_PROVIDER")
        .env_remove("COYOTE_PLATFORM")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Runs `coyote <args>` (the command-line `--mcp-add` path) with stdin closed.
fn run_cli(dir: &Path, args: &[&str]) -> Output {
    let home = dir.join("home");
    Command::new(env!("CARGO_BIN_EXE_coyote"))
        .args(args)
        .current_dir(dir)
        .env("COYOTE_CONFIG_DIR", dir)
        .env("COYOTE_CACHE_DIR", dir.join("cache"))
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("NO_COLOR", "1")
        .env_remove("COYOTE_LOG_PATH")
        .env_remove("COYOTE_COMMAND_PREFIX")
        .env_remove("COYOTE_WORKSPACE_CONFIG_DIR")
        .env_remove("IS_SANDBOX")
        .env_remove("COYOTE_PROVIDER")
        .env_remove("COYOTE_PLATFORM")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn servers(path: &Path) -> serde_json::Map<String, serde_json::Value> {
    let raw = fs::read_to_string(path).unwrap();
    let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
    json["mcpServers"].as_object().unwrap().clone()
}

#[test]
fn stdio_http_force_and_workspace_adds_write_their_mcp_json() {
    let (dir, _cleanup) = fresh_config_dir("happy");

    let output = run_macro(
        &dir,
        "add",
        &[
            ".mcp add notes -- python3 x.py",
            r#".mcp add docs --url https://docs.example.test/mcp --header "X-Team: docs""#,
            ".mcp add notes --force -- python3 'my script.py' --verbose",
            ".mcp add wsnotes --scope workspace -- python3 w.py",
        ],
    );

    let stdout = text(&output.stdout);
    assert!(
        output.status.success(),
        "stdout: {stdout}\nstderr: {}",
        text(&output.stderr)
    );
    let user = dir.join("mcp.json");
    for name in ["notes", "docs"] {
        assert!(
            stdout.contains(&format!(
                "✓ Added MCP server '{name}' to {}\nRestart coyote to load it.",
                user.display()
            )),
            "{stdout}"
        );
    }
    assert!(
        stdout.contains("✓ Added MCP server 'wsnotes' to ")
            && stdout.contains("mcp.json\nRestart coyote to load it."),
        "{stdout}"
    );

    let user_servers = servers(&user);
    assert_eq!(
        user_servers["notes"],
        serde_json::json!({
            "type": "stdio",
            "command": "python3",
            "args": ["my script.py", "--verbose"]
        })
    );
    assert_eq!(
        user_servers["docs"],
        serde_json::json!({
            "type": "http",
            "url": "https://docs.example.test/mcp",
            "headers": {"X-Team": "docs"}
        })
    );
    assert!(!user_servers.contains_key("wsnotes"));
    let ws_servers = servers(&dir.join(".coyote").join("mcp.json"));
    assert_eq!(
        ws_servers["wsnotes"],
        serde_json::json!({"type": "stdio", "command": "python3", "args": ["w.py"]})
    );
}

#[test]
fn a_bare_mcp_add_prints_its_usage() {
    let (dir, _cleanup) = fresh_config_dir("usage");

    let output = run_macro(&dir, "usage", &[".mcp add"]);

    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(
        text(&output.stdout).contains("Usage: .mcp add <name> "),
        "{}",
        text(&output.stdout)
    );
}

#[test]
fn a_clash_without_a_terminal_is_refused_naming_force_and_writes_nothing() {
    let (dir, _cleanup) = fresh_config_dir("clash");
    let first = run_macro(&dir, "first", &[".mcp add notes -- python3 x.py"]);
    assert!(first.status.success(), "{}", text(&first.stderr));
    let before = fs::read_to_string(dir.join("mcp.json")).unwrap();

    let output = run_macro(&dir, "clash", &[".mcp add notes -- python3 other.py"]);

    assert!(!output.status.success());
    assert!(
        text(&output.stderr).contains(
            "Refusing to overwrite MCP server 'notes' non-interactively. \
             Re-run in a terminal or pass --force."
        ),
        "{}",
        text(&output.stderr)
    );
    assert!(!text(&output.stderr).contains("--mcp-force"));
    assert_eq!(fs::read_to_string(dir.join("mcp.json")).unwrap(), before);
}

#[test]
fn a_missing_vault_secret_without_a_terminal_names_vault_add_and_writes_nothing() {
    let (dir, _cleanup) = fresh_config_dir("secret");

    let output = run_macro(
        &dir,
        "secret",
        &[
            r#".mcp add gh --url https://api.example.test/mcp --header "Authorization: Bearer {{GH_TOKEN}}""#,
        ],
    );

    assert!(!output.status.success());
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("`.vault add GH_TOKEN`") && !stderr.contains("--add-secret"),
        "{stderr}"
    );
    let user = dir.join("mcp.json");
    assert!(!user.exists() || !servers(&user).contains_key("gh"));
}

#[test]
fn stdio_add_without_a_command_and_an_unknown_flag_are_errors() {
    let (dir, _cleanup) = fresh_config_dir("errors");

    let output = run_macro(&dir, "nocmd", &[".mcp add s --transport stdio"]);
    assert!(!output.status.success());
    assert!(
        text(&output.stderr).contains("`.mcp add NAME -- npx some-server --flag`"),
        "{}",
        text(&output.stderr)
    );

    let output = run_macro(&dir, "badflag", &[".mcp add s --mcp-force -- python3 x.py"]);
    assert!(!output.status.success());
    assert!(
        text(&output.stderr).contains("unexpected argument '--mcp-force' found"),
        "{}",
        text(&output.stderr)
    );
    let user = dir.join("mcp.json");
    assert!(!user.exists() || !servers(&user).contains_key("s"));
}

/// Each case is the same add spelled twice: as `coyote --mcp-add` argv and
/// as a `.mcp add` line. Both must write the same mcp.json entry.
#[test]
fn repl_add_writes_the_same_entry_as_the_command_line_add() {
    let cases: &[(&str, &[&str], &str)] = &[
        (
            "envcwd",
            &[
                "--mcp-add",
                "envcwd",
                "--env",
                "A=1",
                "--env",
                "B=two words",
                "--cwd",
                "/srv",
                "--",
                "node",
                "server.js",
                "--port",
                "9",
            ],
            r#".mcp add envcwd --env A=1 --env "B=two words" --cwd /srv -- node server.js --port 9"#,
        ),
        (
            "ssesrv",
            &[
                "--mcp-add",
                "ssesrv",
                "--transport",
                "sse",
                "--url",
                "https://sse.example.test/x",
                "--header",
                "X-A: 1",
                "--header",
                "X-B: 2",
            ],
            r#".mcp add ssesrv --transport sse --url https://sse.example.test/x --header "X-A: 1" --header "X-B: 2""#,
        ),
        (
            "oauth",
            &[
                "--mcp-add",
                "oauth",
                "--url",
                "https://o.example.test/mcp",
                "--client-id",
                "cid",
                "--callback-port",
                "8123",
                "--redirect-host",
                "localhost",
            ],
            ".mcp add oauth --url https://o.example.test/mcp --client-id cid --callback-port 8123 --redirect-host localhost",
        ),
    ];

    for (name, argv, line) in cases {
        let (cli_dir, _c1) = fresh_config_dir(&format!("cli-{name}"));
        let cli = run_cli(&cli_dir, argv);
        assert!(cli.status.success(), "cli {name}: {}", text(&cli.stderr));
        assert!(
            text(&cli.stdout).contains(&format!("✓ Added MCP server '{name}' to ")),
            "cli {name}: {}",
            text(&cli.stdout)
        );

        let (repl_dir, _c2) = fresh_config_dir(&format!("repl-{name}"));
        let repl = run_macro(&repl_dir, "parity", &[line]);
        assert!(repl.status.success(), "repl {name}: {}", text(&repl.stderr));
        assert!(
            text(&repl.stdout).contains(&format!(
                "✓ Added MCP server '{name}' to {}\nRestart coyote to load it.",
                repl_dir.join("mcp.json").display()
            )),
            "repl {name}: {}",
            text(&repl.stdout)
        );

        let cli_entry = servers(&cli_dir.join("mcp.json"))[*name].clone();
        let repl_entry = servers(&repl_dir.join("mcp.json"))[*name].clone();
        assert_eq!(cli_entry, repl_entry, "{name}");
    }
}

/// The command-line add keeps its own spelling: a clash without a terminal
/// names `--mcp-force`, and `--mcp-force` overwrites.
#[test]
fn command_line_clash_names_mcp_force_and_mcp_force_overwrites() {
    let (dir, _cleanup) = fresh_config_dir("cli-clash");
    let first = run_cli(&dir, &["--mcp-add", "notes", "--", "python3", "x.py"]);
    assert!(first.status.success(), "{}", text(&first.stderr));
    let before = fs::read_to_string(dir.join("mcp.json")).unwrap();

    let clash = run_cli(&dir, &["--mcp-add", "notes", "--", "python3", "y.py"]);
    assert!(!clash.status.success());
    let stderr = text(&clash.stderr);
    assert!(stderr.contains("--mcp-force"), "{stderr}");
    assert_eq!(fs::read_to_string(dir.join("mcp.json")).unwrap(), before);

    let forced = run_cli(
        &dir,
        &["--mcp-add", "notes", "--mcp-force", "--", "python3", "y.py"],
    );
    assert!(forced.status.success(), "{}", text(&forced.stderr));
    assert_eq!(
        servers(&dir.join("mcp.json"))["notes"]["args"],
        serde_json::json!(["y.py"])
    );
}

/// Invalid adds fail with the same reason on both surfaces and write nothing.
#[test]
fn invalid_repl_adds_fail_like_the_command_line_and_write_nothing() {
    let cases: &[(&[&str], &str, &str)] = &[
        (
            &[
                "--mcp-add",
                "s",
                "--env",
                "NOEQUALS",
                "--",
                "python3",
                "x.py",
            ],
            ".mcp add s --env NOEQUALS -- python3 x.py",
            "invalid --env value 'NOEQUALS'",
        ),
        (
            &[
                "--mcp-add",
                "s",
                "--url",
                "https://x.example.test",
                "--cwd",
                "/tmp",
            ],
            ".mcp add s --url https://x.example.test --cwd /tmp",
            "does not accept --cwd",
        ),
        (
            &["--mcp-add", "bad.name", "--", "python3", "x.py"],
            ".mcp add bad.name -- python3 x.py",
            "Invalid MCP server name 'bad.name'",
        ),
        (
            &["--mcp-add", "s", "--transport", "http"],
            ".mcp add s --transport http",
            "requires --url",
        ),
    ];
    for (argv, line, reason) in cases {
        let (dir, _cleanup) = fresh_config_dir("invalid");
        let cli = run_cli(&dir, argv);
        assert!(!cli.status.success(), "{argv:?}");
        assert!(
            text(&cli.stderr).contains(reason),
            "cli {argv:?}: {}",
            text(&cli.stderr)
        );

        let repl = run_macro(&dir, "invalid", &[line]);
        assert!(!repl.status.success(), "{line}");
        assert!(
            text(&repl.stderr).contains(reason),
            "repl {line}: {}",
            text(&repl.stderr)
        );
        let user = dir.join("mcp.json");
        assert!(
            !user.exists() || !servers(&user).contains_key("s"),
            "{line}"
        );
        assert!(
            !user.exists() || !servers(&user).contains_key("bad.name"),
            "{line}"
        );
    }
}
