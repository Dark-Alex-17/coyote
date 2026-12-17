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
