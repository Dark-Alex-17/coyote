//! Binary-level contract for the hidden `--mcp-oauth-token <SERVER_NAME>`
//! host command: stdout is exactly the stored access token and nothing
//! else; every failure exits 1 with an empty stdout and names the
//! `coyote --auth-mcp <server>` remedy on stderr; it refuses inside a
//! sandbox; it never reads stdin, never prompts for a vault password and
//! never sets up the log file; a stored token that is too short-lived to
//! satisfy the minimum validity and cannot be refreshed is still printed
//! (with a one-line warning) while it has more than the sandbox refresh
//! margin left.
//!
//! Every spawn runs against fresh config/cache dirs and a fresh fake HOME,
//! with IS_SANDBOX scrubbed unless sandbox mode is the subject.

use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{env, process, thread};

static NEXT: AtomicUsize = AtomicUsize::new(0);

const FLAG: &str = "--mcp-oauth-token";

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

struct Env {
    root: PathBuf,
}

impl Env {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = env::temp_dir().join(format!(
            "coyote-mcp-oauth-token-{label}-{}-{nanos}-{seq}",
            process::id()
        ));
        for sub in ["config", "cache/oauth", "home"] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }
        Self { root }
    }

    fn cache(&self) -> PathBuf {
        self.root.join("cache")
    }

    fn store_token(&self, server: &str, access: &str, refresh: Option<&str>, ttl_secs: u64) {
        let expires_at = now_secs() + ttl_secs;
        let body = match refresh {
            Some(r) => format!(
                r#"{{"access_token":"{access}","refresh_token":"{r}","expires_at":{expires_at}}}"#
            ),
            None => format!(r#"{{"access_token":"{access}","expires_at":{expires_at}}}"#),
        };
        fs::write(
            self.cache()
                .join("oauth")
                .join(format!("mcp_{server}_oauth_tokens.json")),
            body,
        )
        .unwrap();
    }

    fn command(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Command {
        let home = self.root.join("home");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_coyote"));
        scrub_coyote_env(&mut cmd)
            .args(args)
            .env("COYOTE_CONFIG_DIR", self.root.join("config"))
            .env("COYOTE_CACHE_DIR", self.cache())
            .env_remove("COYOTE_LOG_PATH")
            .env("COYOTE_LOG_LEVEL", "debug")
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env_remove("IS_SANDBOX")
            .env_remove("COYOTE_PROVIDER")
            .env_remove("COYOTE_PLATFORM")
            .current_dir(&home)
            .envs(extra_env.iter().copied());
        cmd
    }

    fn run(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        self.command(args, extra_env)
            .stdin(Stdio::null())
            .output()
            .expect("spawn coyote")
    }

    /// Every file under the cache dir except the seeded token files.
    fn cache_writes(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![self.cache()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else if !path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .ends_with("_oauth_tokens.json")
                {
                    out.push(path);
                }
            }
        }
        out
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Drops every inherited `COYOTE_*` variable from `cmd`, so a value set in the
/// shell running the tests never reaches the child; the harness then sets the
/// ones it needs.
fn scrub_coyote_env(cmd: &mut Command) -> &mut Command {
    for (key, _) in env::vars_os() {
        if key.to_str().is_some_and(|k| k.starts_with("COYOTE_")) {
            cmd.env_remove(key);
        }
    }
    cmd
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn valid_token_prints_only_the_token_and_exits_zero() {
    let env = Env::new("happy");
    env.store_token("demo", "tok-abc", Some("r"), 3600);
    let out = env.run(&[FLAG, "demo"], &[]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        "tok-abc",
        "stdout must be the bare token"
    );
    assert!(
        out.stderr.is_empty(),
        "unexpected stderr: {}",
        text(&out.stderr)
    );
}

#[test]
fn valid_token_run_writes_no_log_and_touches_no_config() {
    let env = Env::new("nolog");
    env.store_token("demo", "tok-abc", Some("r"), 3600);
    let out = env.run(&[FLAG, "demo"], &[]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", text(&out.stderr));
    assert!(
        env.cache_writes().is_empty(),
        "logger or other state set up: {:?}",
        env.cache_writes()
    );
    let config_entries: Vec<_> = fs::read_dir(env.root.join("config")).unwrap().collect();
    assert!(
        config_entries.is_empty(),
        "config dir written: {config_entries:?}"
    );
}

#[test]
fn unknown_server_names_auth_mcp_remedy_with_empty_stdout() {
    let env = Env::new("nosuch");
    let out = env.run(&[FLAG, "nosuch"], &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty(), "stdout: {}", text(&out.stdout));
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("coyote --auth-mcp nosuch"),
        "stderr lacks remedy: {stderr}"
    );
    assert!(
        !stderr.to_lowercase().contains("password"),
        "must not prompt for a vault password: {stderr}"
    );
}

#[test]
fn refuses_inside_a_sandbox_without_leaking_the_token() {
    let env = Env::new("sandbox");
    env.store_token("demo", "tok-sandboxed", Some("r"), 3600);
    let out = env.run(&[FLAG, "demo"], &[("IS_SANDBOX", "1")]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty(), "stdout: {}", text(&out.stdout));
    let stderr = text(&out.stderr);
    assert!(!stderr.trim().is_empty(), "refusal must be explained");
    assert!(!stderr.contains("tok-sandboxed"), "token leaked: {stderr}");
}

#[test]
fn open_stdin_pipe_does_not_block_the_command() {
    let env = Env::new("stdin");
    env.store_token("demo", "tok-abc", Some("r"), 3600);
    // A closed-stdin run of the same command sets the baseline, so host load
    // does not count against the bound.
    let reference_start = Instant::now();
    let reference = env.run(&[FLAG, "demo"], &[]);
    let bound = reference_start.elapsed() + Duration::from_secs(2);
    assert!(reference.status.success());

    let start = Instant::now();
    let mut child = env
        .command(&[FLAG, "demo"], &[])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn coyote");
    // Dropping the write end would send EOF and let a stdin-reading build pass.
    let _stdin = child.stdin.take();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > bound {
            let _ = child.kill();
            let _ = child.wait();
            panic!("command blocked on an open stdin pipe");
        }
        thread::sleep(Duration::from_millis(20));
    };
    let mut stdout = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    assert!(status.success());
    assert_eq!(stdout, "tok-abc");
}

#[test]
fn short_lived_unrefreshable_token_above_sandbox_margin_is_printed_with_a_warning() {
    let env = Env::new("fallback-ok");
    env.store_token("demo", "tok-400", None, 400);
    let out = env.run(&[FLAG, "demo"], &[]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    assert_eq!(text(&out.stdout), "tok-400");
    assert!(!stderr.trim().is_empty(), "fallback warning missing");
    assert_eq!(
        stderr.trim_end().lines().count(),
        1,
        "expected a one-line warning, got: {stderr:?}"
    );
    assert!(!stderr.contains("tok-400"), "token leaked: {stderr}");
}

#[test]
fn short_lived_unrefreshable_token_below_sandbox_margin_fails_with_remedy() {
    let env = Env::new("fallback-fail");
    env.store_token("demo", "tok-200", None, 200);
    let out = env.run(&[FLAG, "demo"], &[]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr: {stderr}");
    assert!(out.stdout.is_empty(), "stdout: {}", text(&out.stdout));
    assert!(
        stderr.contains("coyote --auth-mcp demo"),
        "stderr lacks remedy: {stderr}"
    );
    assert!(!stderr.contains("tok-200"), "token leaked: {stderr}");
}

#[test]
fn expired_token_fails_with_remedy_and_no_token_material() {
    let env = Env::new("expired");
    let expired = now_secs() - 10;
    fs::write(
        env.cache().join("oauth").join("mcp_demo_oauth_tokens.json"),
        format!(r#"{{"access_token":"tok-old","expires_at":{expired}}}"#),
    )
    .unwrap();
    let out = env.run(&[FLAG, "demo"], &[]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr: {stderr}");
    assert!(out.stdout.is_empty());
    assert!(
        stderr.contains("coyote --auth-mcp demo"),
        "stderr: {stderr}"
    );
    assert!(!stderr.contains("tok-old"), "token leaked: {stderr}");
}

#[test]
fn help_does_not_list_the_flag() {
    let env = Env::new("help");
    let out = env.run(&["--help"], &[]);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        !text(&out.stdout).contains(FLAG),
        "--help lists the hidden flag"
    );
}

#[test]
fn unparseable_config_is_never_loaded() {
    let env = Env::new("badcfg");
    fs::write(
        env.root.join("config").join("config.yaml"),
        "this: is: not: [valid yaml\nvault_password_file: /nonexistent\n",
    )
    .unwrap();
    env.store_token("demo", "tok-abc", Some("r"), 3600);
    let out = env.run(&[FLAG, "demo"], &[]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "tok-abc");
}

#[test]
fn failing_refresh_with_a_refresh_token_falls_back_by_remaining_validity() {
    let env = Env::new("refresh-fails-ok");
    env.store_token("demo", "tok-400r", Some("r"), 400);
    let out = env.run(&[FLAG, "demo"], &[]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    assert_eq!(text(&out.stdout), "tok-400r");
    assert_eq!(stderr.trim_end().lines().count(), 1, "{stderr:?}");
    assert!(!stderr.contains("tok-400r"), "token leaked: {stderr}");

    let env = Env::new("refresh-fails-short");
    env.store_token("demo", "tok-200r", Some("r"), 200);
    let out = env.run(&[FLAG, "demo"], &[]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr: {stderr}");
    assert!(out.stdout.is_empty());
    assert!(stderr.contains("coyote --auth-mcp demo"), "{stderr}");
    assert!(!stderr.contains("tok-200r"), "token leaked: {stderr}");
}

#[test]
fn sandbox_refusal_precedes_the_token_lookup() {
    let env = Env::new("sandbox-nosuch");
    let out = env.run(&[FLAG, "nosuch"], &[("IS_SANDBOX", "1")]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert!(
        !stderr.contains("--auth-mcp"),
        "sandbox must refuse before looking up the server: {stderr}"
    );
}

#[test]
fn malformed_token_file_fails_with_remedy_and_empty_stdout() {
    let env = Env::new("malformed");
    fs::write(
        env.cache().join("oauth").join("mcp_demo_oauth_tokens.json"),
        "{not json",
    )
    .unwrap();
    let out = env.run(&[FLAG, "demo"], &[]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr: {stderr}");
    assert!(out.stdout.is_empty(), "stdout: {}", text(&out.stdout));
    assert!(
        stderr.contains("coyote --auth-mcp demo"),
        "stderr lacks remedy: {stderr}"
    );
}

#[test]
fn flag_is_exclusive_and_requires_a_value() {
    let env = Env::new("clap");
    env.store_token("demo", "tok-abc", Some("r"), 3600);
    for args in [
        vec![FLAG, "demo", "--model", "m"],
        vec![FLAG, "demo", "--list-secrets"],
        vec!["--list-secrets", FLAG, "demo"],
        vec![FLAG, "demo", "hello"],
        vec![FLAG],
    ] {
        let out = env.run(&args, &[]);
        assert_eq!(out.status.code(), Some(2), "{args:?}: clap error expected");
        assert!(
            out.stdout.is_empty(),
            "{args:?}: stdout {}",
            text(&out.stdout)
        );
        assert!(!text(&out.stderr).contains("tok-abc"));
    }
}
