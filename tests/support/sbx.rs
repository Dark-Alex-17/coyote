//! The real `sbx` for the tests that start a worker on a boxed profile or run a worker
//! run in a box.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::iter;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Set in a CI lane that installs sbx, signs in and builds a dev kit, so a missing sbx
/// or kit fails its tests instead of skipping them.
const REQUIRE_SBX_ENV: &str = "COYOTE_TEST_REQUIRE_SBX";
const KIT_ENV: &str = "COYOTE_SANDBOX_KIT";
const BOX_PREFIX: &str = "coyote-work-";
/// Where a worker box's coyote reads its config: the kit sets `COYOTE_CONFIG_DIR` to it.
pub const BOX_CONFIG_DIR: &str = "/home/agent/.config/coyote";
/// The mixin kits coyote installs into a config dir with its built-in agents and
/// functions, which a worker attaches to every box it creates.
const STOCK_KIT_DIRS: [&str; 3] = [
    "functions/kits/built-in-tools",
    "agents/probe/kits/agent-probe",
    "agents/sisyphus/kits/sisyphus-ddg",
];

static NEXT_BOX: AtomicU16 = AtomicU16::new(0);

/// Puts an empty mixin kit where each stock kit goes in `config`. The installer keeps a
/// file that already exists, so a box made from this config dir installs and downloads
/// nothing for those kits, whose download steps fail when GitHub rate-limits the host.
pub fn stub_stock_kits(config: &Path) {
    for dir in STOCK_KIT_DIRS {
        let dir = config.join(dir);
        let handle = dir.file_name().unwrap().to_string_lossy().into_owned();
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(format!("{handle}.yaml")),
            "# syntax=docker/sandbox-kit:3\nschemaVersion: \"3\"\nkind: mixin\n",
        )
        .unwrap();
    }
}

/// A signed-in sbx and the dev kit `COYOTE_SANDBOX_KIT` names. The tests point a
/// child's HOME, TMPDIR and XDG dirs at throwaway dirs, but sbx keeps its login and
/// daemon socket under the real HOME, so a child reaches sbx through a wrapper that
/// restores them. The wrapper notes every box it creates; on drop, each such box that
/// was not listed before is removed, and no other box is touched.
pub struct SbxEnv {
    kit: OsString,
    dir: PathBuf,
    before: Vec<String>,
}

impl SbxEnv {
    /// `None` when sbx is not on the PATH, does not answer `sbx ls`, or
    /// `COYOTE_SANDBOX_KIT` is unset, unless `COYOTE_TEST_REQUIRE_SBX` is set, which
    /// makes that a panic.
    pub fn detect(label: &str) -> Option<Self> {
        match Self::find(label) {
            Ok(found) => Some(found),
            Err(why) => {
                assert!(
                    env::var_os(REQUIRE_SBX_ENV).is_none(),
                    "{REQUIRE_SBX_ENV} is set but {why}"
                );
                eprintln!("skipped: {why}");
                None
            }
        }
    }

    #[cfg(not(unix))]
    fn find(_label: &str) -> Result<Self, String> {
        Err("a boxed worker needs a unix host".to_string())
    }

    #[cfg(unix)]
    fn find(label: &str) -> Result<Self, String> {
        use std::os::unix::fs::PermissionsExt;

        let kit = env::var_os(KIT_ENV).ok_or_else(|| format!("{KIT_ENV} is unset"))?;
        let real = which::which("sbx").map_err(|_| "no sbx on the PATH".to_string())?;
        let home = env::var_os("HOME").ok_or_else(|| "HOME is unset".to_string())?;
        let dir = super::pty::fresh_dir("coyote-sbx", label);
        let wrapper = dir.join("sbx");
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = create ] && [ \"$2\" = --name ]; then printf '%s\\n' \"$3\" >> {created}; fi\n\
                 export HOME={home} TMPDIR=/tmp\n\
                 unset XDG_CONFIG_HOME XDG_CACHE_HOME XDG_STATE_HOME XDG_DATA_HOME\n\
                 exec {real} \"$@\"\n",
                created = quoted(&dir.join("created").to_string_lossy()),
                home = quoted(&home.to_string_lossy()),
                real = quoted(&real.to_string_lossy()),
            ),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        match worker_boxes(&dir) {
            Ok(before) => Ok(Self { kit, dir, before }),
            Err(why) => {
                let _ = fs::remove_dir_all(&dir);
                Err(why)
            }
        }
    }

    /// Puts the wrapper first on `command`'s PATH and passes the kit on.
    pub fn apply<'a>(&self, command: &'a mut Command) -> &'a mut Command {
        let inherited = env::var_os("PATH").unwrap_or_default();
        let path =
            env::join_paths(iter::once(self.dir.clone()).chain(env::split_paths(&inherited)))
                .unwrap();
        command.env("PATH", path).env(KIT_ENV, &self.kit)
    }

    fn command(&self) -> Command {
        wrapped_sbx(&self.dir)
    }

    /// Creates a worker box from the kit on `workspace`, as the worker does, and returns
    /// its name. With `config`, that text becomes the box's config.yaml, owned by the
    /// in-box user; without it the box has no config at all.
    pub fn create_box(&self, workspace: &Path, config: Option<&str>) -> String {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;
        let name = format!(
            "{BOX_PREFIX}{:04x}{:04x}{nanos:016x}",
            std::process::id() as u16,
            NEXT_BOX.fetch_add(1, Ordering::Relaxed)
        );
        // `sbx exec -w` only accepts the workspace spelled as `sbx create` was given it,
        // and the launch stage passes its canonical cwd.
        let workspace = fs::canonicalize(workspace).unwrap();
        let mut create = self.command();
        create
            .args(["create", "--name", &name])
            .arg(&self.kit)
            .arg(&workspace);
        run_ok(&mut create);
        if let Some(config) = config {
            let staged = self.dir.join(&name);
            fs::create_dir(&staged).unwrap();
            let file = staged.join("config.yaml");
            fs::write(&file, config).unwrap();
            run_ok(&mut self.sh_command(
                &name,
                &format!(
                    "sudo mkdir -p {BOX_CONFIG_DIR} && sudo chown agent:agent {BOX_CONFIG_DIR}"
                ),
            ));
            self.copy_to_config(&name, &file);
        }
        name
    }

    /// Copies the file or dir at `source` into the config dir of the box `name`, which
    /// must have been created with a config, owned by the in-box user.
    pub fn copy_to_config(&self, name: &str, source: &Path) {
        let mut copy = self.command();
        copy.arg("cp")
            .arg(source)
            .arg(format!("{name}:{BOX_CONFIG_DIR}/"));
        run_ok(&mut copy);
        run_ok(&mut self.sh_command(name, &format!("sudo chown -R agent:agent {BOX_CONFIG_DIR}")));
    }

    /// Runs `script` with `sh -c` in the box `name`, as the in-box user.
    pub fn sh(&self, name: &str, script: &str) -> Output {
        self.sh_command(name, script).output().unwrap()
    }

    fn sh_command(&self, name: &str, script: &str) -> Command {
        self.exec_command(name, ["sh", "-c", script])
    }

    /// `argv` to run in the box `name` as the in-box user. `sbx exec` has no detach, so
    /// a process meant to outlive the call is spawned from this and held.
    pub fn exec_command<I, S>(&self, name: &str, argv: I) -> Command
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut command = self.command();
        command.args(["exec", name]).args(argv);
        command
    }
}

impl Drop for SbxEnv {
    fn drop(&mut self) {
        let created = fs::read_to_string(self.dir.join("created")).unwrap_or_default();
        let mut names: Vec<&str> = created
            .lines()
            .filter(|name| name.starts_with(BOX_PREFIX))
            .filter(|name| !self.before.iter().any(|before| before == name))
            .collect();
        names.sort_unstable();
        names.dedup();
        for name in names {
            let removed = wrapped_sbx(&self.dir)
                .args(["rm", "-f", name])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            if !removed.as_ref().is_ok_and(|status| status.success()) {
                eprintln!("could not remove the test's box {name}: {removed:?}");
            }
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// The wrapper in `dir`, with no stdin.
fn wrapped_sbx(dir: &Path) -> Command {
    let mut command = Command::new(dir.join("sbx"));
    command.stdin(Stdio::null());
    command
}

fn run_ok(command: &mut Command) {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{command:?} exited with {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The worker boxes `sbx ls` lists, whose first column is the name.
#[cfg(unix)]
fn worker_boxes(dir: &Path) -> Result<Vec<String>, String> {
    let listed = output_once_not_busy(wrapped_sbx(dir).arg("ls"))
        .map_err(|err| format!("sbx did not run: {err}"))?;
    if !listed.status.success() {
        return Err(format!(
            "`sbx ls` failed, so sbx is not ready: {}",
            String::from_utf8_lossy(&listed.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&listed.stdout)
        .lines()
        .skip(1)
        .filter_map(|line| line.split_whitespace().next())
        .filter(|name| name.starts_with(BOX_PREFIX))
        .map(str::to_string)
        .collect())
}

/// Runs `command`, retrying while exec fails with ETXTBSY. A thread that forks while the
/// wrapper is being written leaves the child holding its write fd until that child
/// execs; once one exec of the wrapper succeeds, no such fd is left, so only the first
/// call needs this.
#[cfg(unix)]
fn output_once_not_busy(command: &mut Command) -> std::io::Result<Output> {
    use std::{io, thread, time::Duration};

    let mut attempts = 0;
    loop {
        match command.output() {
            Err(err) if err.kind() == io::ErrorKind::ExecutableFileBusy && attempts < 20 => {
                attempts += 1;
                thread::sleep(Duration::from_millis(50));
            }
            done => return done,
        }
    }
}

/// `text` as one single-quoted shell word.
#[cfg(unix)]
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}
