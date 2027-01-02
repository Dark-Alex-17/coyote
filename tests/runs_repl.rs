//! The REPL's `.runs` commands through the real binary on a pty, against a
//! runs daemon the REPL starts on its own: `.runs submit` queues a run, and
//! `.runs follow` streams its log until Ctrl+C, which detaches and leaves
//! both the run and the REPL going. The run child stand-in is an sh script,
//! so the file is unix-only.
#![cfg(unix)]

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use common::runs::{AutostartSandbox, RunsSandbox};
use expectrl::session::{OsProcess, OsStream};
use expectrl::{Any, Eof, Expect, Regex, Session};
use serde_json::Value;

const CHILD_EXE_ENV: &str = "COYOTE_RUNS_CHILD_EXE";
const EXPECT_TIMEOUT: Duration = Duration::from_secs(90);
const CURSOR_POSITION_QUERY: &str = r"\x1b\[6n";
const CURSOR_POSITION_REPLY: &str = "\x1b[2;1R";
/// reedline colours the prompt's pieces separately, so SGR sequences may
/// sit between the model name and the `>`.
const PROMPT: &str = r"dry-model\)(\x1b\[[0-9;]*m)*>";
const DRYRUN_CONFIG_TAIL: &str = r#"clients:
  - type: openai
    name: dryrun
    auth: none
    api_key: unused
    models:
      - name: dry-model
        max_input_tokens: 100000
save: false
"#;

type Target = Session<OsProcess, OsStream>;

fn write_config(sandbox: &RunsSandbox) {
    let config_dir = sandbox.config_dir();
    let vault_pass = config_dir.join("vault-pass");
    fs::write(&vault_pass, "test-password\n").unwrap();
    fs::write(
        config_dir.join("config.yaml"),
        format!(
            "model: dryrun:dry-model\ndry_run: true\nvault_password_file: '{}'\n{DRYRUN_CONFIG_TAIL}",
            vault_pass.display()
        ),
    )
    .unwrap();
}

/// A run child that prints `first`, waits for `gate` to exist and prints
/// `second`.
fn gated_child(sandbox: &RunsSandbox, gate: &Path) -> PathBuf {
    let script = sandbox.config_dir().join("gated.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\necho first\nwhile [ ! -e '{}' ]; do sleep 0.05; done\necho second\n",
            gate.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}

fn spawn_repl(sandbox: &RunsSandbox, child: &Path) -> Target {
    let mut command = sandbox.command();
    command
        .arg("--repl")
        .env("TERM", "xterm-256color")
        .env(CHILD_EXE_ENV, child);
    let mut session = Session::spawn(command).expect("spawn coyote in a pty");
    session
        .get_process_mut()
        .set_window_size(160, 50)
        .expect("set the pty window size");
    session.set_expect_timeout(Some(EXPECT_TIMEOUT));
    session
}

/// Reads until `pattern` matches, answering every cursor position query on
/// the way, and returns what was read without escape sequences.
fn wait_for(session: &mut Target, pattern: &str) -> String {
    let mut read = Vec::new();
    loop {
        let captures = session
            .expect(Any([Regex(pattern), Regex(CURSOR_POSITION_QUERY)]))
            .unwrap_or_else(|err| panic!("waiting for {pattern:?}: {err}"));
        let involved = captures.as_bytes().to_vec();
        read.extend_from_slice(&involved);
        if captures.get(0).unwrap_or_default() != b"\x1b[6n" {
            return String::from_utf8_lossy(&strip_escapes(&read)).into_owned();
        }
        session
            .send(cursor_position_reply(&involved))
            .expect("reply to the cursor position query");
    }
}

/// The reply to a cursor position query, at the column of the last
/// column move before it when there is one.
fn cursor_position_reply(before: &[u8]) -> String {
    let mut found = None;
    let mut i = 0;
    while i + 2 < before.len() {
        if before[i] == 0x1b && before[i + 1] == b'[' {
            let start = i + 2;
            let mut end = start;
            while end < before.len() && before[end].is_ascii_digit() {
                end += 1;
            }
            if end > start && before.get(end) == Some(&b'G') {
                found = std::str::from_utf8(&before[start..end]).ok();
            }
        }
        i += 1;
    }
    match found {
        Some(column) => format!("\x1b[2;{column}R"),
        None => CURSOR_POSITION_REPLY.to_string(),
    }
}

fn strip_escapes(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            match bytes.get(i + 1) {
                Some(b'[') => {
                    i += 2;
                    while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                    i += 1;
                    continue;
                }
                Some(_) => {
                    i += 2;
                    continue;
                }
                None => break,
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

#[test]
fn ctrl_c_detaches_a_follow_and_leaves_the_run_and_the_repl_going() {
    let autostart = AutostartSandbox::new("cache");
    let sandbox = autostart.sandbox();
    write_config(sandbox);
    let gate = sandbox.config_dir().join("gate");
    let child = gated_child(sandbox, &gate);
    let mut repl = spawn_repl(sandbox, &child);
    wait_for(&mut repl, PROMPT);

    repl.send(".runs submit go\r").unwrap();
    wait_for(&mut repl, r"Queued run 1 in group default");
    wait_for(&mut repl, PROMPT);

    repl.send(".runs follow 1\r").unwrap();
    wait_for(&mut repl, r"\bfirst\b");
    repl.send("\x03").unwrap();
    let detached = wait_for(&mut repl, PROMPT);
    assert!(!detached.contains("second"), "{detached}");

    repl.send(".runs show 1\r").unwrap();
    wait_for(&mut repl, r"Run 1 +running");
    wait_for(&mut repl, PROMPT);

    fs::write(&gate, "").unwrap();
    repl.send(".runs follow 1\r").unwrap();
    let followed = wait_for(&mut repl, r"run 1 ended: success");
    assert!(followed.contains("second"), "{followed}");
    wait_for(&mut repl, PROMPT);

    repl.send(".exit\r").unwrap();
    repl.expect(Eof).expect("the REPL exits after .exit");
}

/// Reads `coyote <args> --json` from outside the REPL, against the daemon
/// the REPL started.
fn json_of(sandbox: &RunsSandbox, args: &[&str]) -> Value {
    let output = sandbox.command().args(args).arg("--json").output().unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn group_parallel(sandbox: &RunsSandbox, name: &str) -> Option<Value> {
    json_of(sandbox, &["--list-run-groups"])["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|group| group["name"] == name)
        .map(|group| group["parallel"].clone())
}

#[test]
fn runs_lines_read_the_coyote_runs_grammar_and_the_documented_spellings() {
    let autostart = AutostartSandbox::new("cache");
    let sandbox = autostart.sandbox();
    write_config(sandbox);
    let gate = sandbox.config_dir().join("gate");
    let child = gated_child(sandbox, &gate);
    let mut repl = spawn_repl(sandbox, &child);
    wait_for(&mut repl, PROMPT);

    // The short name `coyote runs group add` takes, and the documented
    // `--run-parallel` spelling.
    repl.send(".runs group add reviews --parallel 3\r").unwrap();
    wait_for(&mut repl, r"Added group reviews \(parallel 3\)");
    wait_for(&mut repl, PROMPT);
    repl.send(".runs group add nightly --run-parallel 2\r")
        .unwrap();
    wait_for(&mut repl, r"Added group nightly \(parallel 2\)");
    wait_for(&mut repl, PROMPT);
    assert_eq!(group_parallel(sandbox, "reviews"), Some(Value::from(3)));
    assert_eq!(group_parallel(sandbox, "nightly"), Some(Value::from(2)));

    // Coyote options before the prompt, without `--`.
    repl.send(".runs submit --stashed -a reviewer \"p one\"\r")
        .unwrap();
    wait_for(&mut repl, r"Queued run 1 in group default");
    wait_for(&mut repl, PROMPT);
    // The documented `--run-label` spelling, and the short `--label`.
    repl.send(".runs submit --stashed --run-label x \"p two\"\r")
        .unwrap();
    wait_for(&mut repl, r"Queued run 2 in group default");
    wait_for(&mut repl, PROMPT);
    repl.send(".runs submit --label y --group reviews --stashed -- -a reviewer \"p three\"\r")
        .unwrap();
    wait_for(&mut repl, r"Queued run 3 in group reviews");
    wait_for(&mut repl, PROMPT);

    let one = json_of(sandbox, &["--run-show", "1"]);
    assert_eq!(one["argv"], serde_json::json!(["-a", "reviewer", "p one"]));
    let two = json_of(sandbox, &["--run-show", "2"]);
    assert_eq!(two["label"], "x", "{two}");
    assert_eq!(two["argv"], serde_json::json!(["p two"]));
    let three = json_of(sandbox, &["--run-show", "3"]);
    assert_eq!(three["label"], "y", "{three}");
    assert_eq!(
        three["argv"],
        serde_json::json!(["-a", "reviewer", "p three"])
    );

    // No prompt keeps the `--run` error; nothing is queued.
    repl.send(".runs submit --label z\r").unwrap();
    wait_for(&mut repl, r"--run requires a prompt");
    wait_for(&mut repl, PROMPT);
    // A sandbox inside the invocation shows the real refusal.
    repl.send(".runs submit --sandbox \"p four\"\r").unwrap();
    wait_for(&mut repl, r"a queued run cannot launch a sandbox");
    wait_for(&mut repl, PROMPT);

    repl.send(".runs list --group reviews\r").unwrap();
    wait_for(&mut repl, r"reviews +running . parallel 3");
    wait_for(&mut repl, r"\n +3 +stashed +y +reviewer");
    wait_for(&mut repl, PROMPT);

    // The help names each verb with what it does; a verb's help is clap's.
    repl.send(".runs help\r").unwrap();
    wait_for(&mut repl, r"\.runs list +List the runs by group");
    wait_for(&mut repl, PROMPT);
    repl.send(".runs group add --help\r").unwrap();
    wait_for(
        &mut repl,
        r"Usage: \.runs group add \[OPTIONS\] <NAME>\r?\n",
    );
    wait_for(&mut repl, PROMPT);

    // An unknown verb is a usage error and the REPL keeps going.
    repl.send(".runs frobnicate\r").unwrap();
    wait_for(&mut repl, r"Usage: \.runs <help\|list\|show\|");
    wait_for(&mut repl, PROMPT);

    // Only the three good submits queued a run.
    let fourth = sandbox
        .command()
        .args(["--run-show", "4", "--json"])
        .output()
        .unwrap();
    assert!(!fourth.status.success(), "a refused submit queued run 4");

    repl.send(".exit\r").unwrap();
    repl.expect(Eof).expect("the REPL exits after .exit");
}

/// Bad `.runs` lines print a usage or error line, queue and create nothing,
/// and leave the REPL going; a group verb with the short `--group` acts on
/// the group as `coyote runs` does.
#[test]
fn bad_runs_lines_change_nothing_and_short_group_options_act_on_the_group() {
    let autostart = AutostartSandbox::new("cache");
    let sandbox = autostart.sandbox();
    write_config(sandbox);
    let gate = sandbox.config_dir().join("gate");
    let child = gated_child(sandbox, &gate);
    let mut repl = spawn_repl(sandbox, &child);
    wait_for(&mut repl, PROMPT);

    // Cold start: listing with nothing queued prints no error.
    repl.send(".runs list\r").unwrap();
    wait_for(&mut repl, r"Started the runs daemon");
    let listed = wait_for(&mut repl, PROMPT);
    assert!(!listed.to_lowercase().contains("error"), "{listed}");

    // A value clap rejects gives clap's reason, then the verb's usage line,
    // and adds no group.
    repl.send(".runs group add reviews --parallel abc\r")
        .unwrap();
    wait_for(&mut repl, r"invalid value 'abc' for '--parallel <N>'");
    wait_for(
        &mut repl,
        r"Usage: \.runs group add \[OPTIONS\] <NAME>\r?\n",
    );
    wait_for(&mut repl, PROMPT);
    assert_eq!(group_parallel(sandbox, "reviews"), None);

    // A missing operand gives clap's reason, then the usage line.
    repl.send(".runs show\r").unwrap();
    wait_for(
        &mut repl,
        r"the following required arguments were not provided: <ID>",
    );
    wait_for(&mut repl, r"Usage: \.runs show");
    wait_for(&mut repl, PROMPT);

    repl.send(".runs list --bogus\r").unwrap();
    wait_for(&mut repl, r"unexpected argument '--bogus'");
    wait_for(&mut repl, r"Usage: \.runs list");
    wait_for(&mut repl, PROMPT);

    // `--help` on submit gives its help, usage line included.
    repl.send(".runs submit --help\r").unwrap();
    wait_for(&mut repl, r"Usage: \.runs submit");
    wait_for(&mut repl, PROMPT);

    // An unbalanced quote is refused without queueing anything.
    repl.send(".runs submit \"unterminated\r").unwrap();
    wait_for(&mut repl, r"error: missing closing quote");
    wait_for(&mut repl, PROMPT);

    // The short `--group` pauses and resumes the group.
    repl.send(".runs group add reviews --parallel 1\r").unwrap();
    wait_for(&mut repl, r"Added group reviews \(parallel 1\)");
    wait_for(&mut repl, PROMPT);
    repl.send(".runs pause --group reviews\r").unwrap();
    wait_for(&mut repl, r"Paused group reviews");
    wait_for(&mut repl, PROMPT);
    repl.send(".runs groups\r").unwrap();
    wait_for(&mut repl, r"\nreviews +paused +1 ");
    wait_for(&mut repl, PROMPT);
    repl.send(".runs start --group reviews\r").unwrap();
    wait_for(&mut repl, r"Resumed group reviews");
    wait_for(&mut repl, PROMPT);
    repl.send(".runs groups\r").unwrap();
    wait_for(&mut repl, r"\nreviews +running +1 ");
    wait_for(&mut repl, PROMPT);

    // None of the bad lines queued a run.
    let none = sandbox
        .command()
        .args(["--run-show", "1", "--json"])
        .output()
        .unwrap();
    assert!(!none.status.success(), "a bad .runs line queued run 1");

    fs::write(&gate, "").unwrap();
    repl.send(".exit\r").unwrap();
    repl.expect(Eof).expect("the REPL exits after .exit");
}

/// `.runs install-daemon` and `.runs uninstall-daemon` act as their
/// `coyote runs` twins: the unit lands in the sandbox's home through the
/// debug build's recorder, the second uninstall notes there is nothing, and
/// an unsupported platform is refused without ending the REPL.
#[test]
#[cfg(debug_assertions)] // the login seams exist only in debug builds
fn runs_install_and_uninstall_daemon_in_the_repl_act_like_the_cli() {
    let autostart = AutostartSandbox::new("cache");
    let sandbox = autostart.sandbox();
    write_config(sandbox);
    let root = sandbox.config_dir().parent().unwrap().to_path_buf();
    let tools = root.join("tools");
    fs::create_dir_all(&tools).unwrap();
    let unit = root.join("home/.config/systemd/user/coyote-runs.service");
    let spawn = |platform: &str| {
        let mut command = sandbox.command();
        command
            .arg("--repl")
            .env("TERM", "xterm-256color")
            .env("COYOTE_RUNS_LOGIN_TOOLS_DIR", &tools)
            .env("COYOTE_RUNS_LOGIN_PLATFORM", platform);
        let mut session = Session::spawn(command).expect("spawn coyote in a pty");
        session
            .get_process_mut()
            .set_window_size(160, 50)
            .expect("set the pty window size");
        session.set_expect_timeout(Some(EXPECT_TIMEOUT));
        session
    };

    let mut repl = spawn("linux");
    wait_for(&mut repl, PROMPT);
    repl.send(".runs install-daemon\r").unwrap();
    wait_for(&mut repl, r"Installed the systemd user unit");
    wait_for(&mut repl, r"loginctl enable-linger");
    wait_for(&mut repl, PROMPT);
    let content = fs::read_to_string(&unit).unwrap();
    assert!(content.contains("--runs-daemon"), "{content}");
    repl.send(".runs uninstall-daemon\r").unwrap();
    wait_for(&mut repl, r"Removed the systemd user unit");
    wait_for(&mut repl, PROMPT);
    assert!(!unit.exists());
    repl.send(".runs uninstall-daemon\r").unwrap();
    wait_for(&mut repl, r"No runs daemon login item");
    wait_for(&mut repl, PROMPT);
    repl.send(".exit\r").unwrap();
    repl.expect(Eof).expect("the REPL exits after .exit");

    let mut repl = spawn("freebsd");
    wait_for(&mut repl, PROMPT);
    repl.send(".runs install-daemon\r").unwrap();
    wait_for(
        &mut repl,
        r"cannot start the runs daemon at login on freebsd",
    );
    wait_for(&mut repl, PROMPT);
    assert!(!unit.exists());
    repl.send(".exit\r").unwrap();
    repl.expect(Eof).expect("the REPL exits after .exit");
}

/// Tab in the real REPL: a verb's short option and a group name complete
/// inline from the daemon the REPL started, the completed line acts, a
/// submit's attached `--model=` completes from the config's models, and Tab
/// on a malformed `.runs` line leaves the REPL going.
#[test]
fn tab_completes_a_runs_option_and_a_group_name_in_the_repl() {
    let autostart = AutostartSandbox::new("cache");
    let sandbox = autostart.sandbox();
    write_config(sandbox);
    let gate = sandbox.config_dir().join("gate");
    let child = gated_child(sandbox, &gate);
    let mut repl = spawn_repl(sandbox, &child);
    wait_for(&mut repl, PROMPT);

    repl.send(".runs group add reviews --parallel 2\r").unwrap();
    wait_for(&mut repl, r"Added group reviews \(parallel 2\)");
    wait_for(&mut repl, PROMPT);

    repl.send(".runs pause --gro\t").unwrap();
    wait_for(&mut repl, r"\.runs pause --group");
    // Option candidates carry no trailing space; the separator is typed.
    repl.send(" revi\t").unwrap();
    wait_for(&mut repl, r"\.runs pause --group reviews");
    repl.send("\r").unwrap();
    wait_for(&mut repl, r"Paused group reviews");
    wait_for(&mut repl, PROMPT);

    // A run flag's value completes from the config's models when spaced, and
    // the same model completes in the attached spelling, before the prompt
    // and after it. reedline drops the keys it has read past a Ctrl+C, so
    // each step here and below waits for the REPL to show it took the line,
    // then for the Ctrl+C hint and the fresh prompt printed after it, before
    // typing on.
    for (line, completed) in [
        (
            ".runs submit p --model dry",
            r"\.runs submit p --model dryrun:dry-model",
        ),
        (
            ".runs submit --model=dry",
            r"\.runs submit --model=dryrun:dry-model",
        ),
        (
            ".runs submit p --model=dry",
            r"\.runs submit p --model=dryrun:dry-model",
        ),
    ] {
        repl.send(format!("{line}\t")).unwrap();
        wait_for(&mut repl, completed);
        repl.send("\x03").unwrap();
        wait_for(&mut repl, r"To exit, press Ctrl\+D");
        wait_for(&mut repl, PROMPT);
    }

    // Malformed lines: Tab offers what it can and the REPL stays up.
    for (line, echoed) in [
        (".runs kill --bogus -", r"\.runs kill --bogus -"),
        (".runs submit -- --", r"\.runs submit -- --"),
        (".runs group nope -", r"\.runs group nope -"),
    ] {
        repl.send(format!("{line}\t")).unwrap();
        wait_for(&mut repl, echoed);
        repl.send("\x03").unwrap();
        wait_for(&mut repl, r"To exit, press Ctrl\+D");
        wait_for(&mut repl, PROMPT);
    }
    repl.send(".runs groups\r").unwrap();
    wait_for(&mut repl, r"\nreviews +paused +2 ");
    wait_for(&mut repl, PROMPT);

    fs::write(&gate, "").unwrap();
    repl.send(".exit\r").unwrap();
    repl.expect(Eof).expect("the REPL exits after .exit");
}
