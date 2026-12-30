//! The real `sbx` for the unit tests that start a worker on a boxed profile. The
//! integration tests have their own copy in `tests/support/sbx.rs`, which a unit test
//! cannot reach.

use super::TempDir;

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::iter;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::Duration;

/// Set in a CI lane that installs sbx, signs in and builds a dev kit, so a missing sbx
/// or kit fails its tests instead of skipping them.
const REQUIRE_SBX_ENV: &str = "COYOTE_TEST_REQUIRE_SBX";
const KIT_ENV: &str = "COYOTE_SANDBOX_KIT";
const BOX_PREFIX: &str = "coyote-work-";
/// The mixin kits coyote installs into a config dir with its built-in agents and
/// functions, which a worker attaches to every box it creates.
const STOCK_KIT_DIRS: [&str; 3] = [
    "functions/kits/built-in-tools",
    "agents/probe/kits/agent-probe",
    "agents/sisyphus/kits/sisyphus-ddg",
];

/// Puts an empty mixin kit where each stock kit goes in `config`. The installer keeps a
/// file that already exists, so a box made from this config dir installs and downloads
/// nothing for those kits, whose download steps fail when GitHub rate-limits the host.
pub(crate) fn stub_stock_kits(config: &Path) {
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
/// child's HOME and XDG dirs at throwaway dirs, but sbx keeps its login and daemon
/// socket under the real HOME, so a child reaches sbx through a wrapper that restores
/// them. The wrapper notes every box it creates; on drop, each such box that was not
/// listed before is removed, and no other box is touched.
pub(crate) struct SbxEnv {
    kit: OsString,
    tmp: TempDir,
    before: Vec<String>,
}

impl SbxEnv {
    /// `None` when sbx is not on the PATH, does not answer `sbx ls`, or
    /// `COYOTE_SANDBOX_KIT` is unset, unless `COYOTE_TEST_REQUIRE_SBX` is set, which
    /// makes that a panic.
    pub(crate) fn detect(label: &str) -> Option<Self> {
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

    fn find(label: &str) -> Result<Self, String> {
        let kit = env::var_os(KIT_ENV).ok_or_else(|| format!("{KIT_ENV} is unset"))?;
        let real = which::which("sbx").map_err(|_| "no sbx on the PATH".to_string())?;
        let home = env::var_os("HOME").ok_or_else(|| "HOME is unset".to_string())?;
        let tmp = TempDir::new(&format!("sbx-{label}"));
        let wrapper = tmp.path.join("sbx");
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = create ] && [ \"$2\" = --name ]; then printf '%s\\n' \"$3\" >> {created}; fi\n\
                 export HOME={home} TMPDIR=/tmp\n\
                 unset XDG_CONFIG_HOME XDG_CACHE_HOME XDG_STATE_HOME XDG_DATA_HOME\n\
                 exec {real} \"$@\"\n",
                created = quoted(&tmp.path.join("created").to_string_lossy()),
                home = quoted(&home.to_string_lossy()),
                real = quoted(&real.to_string_lossy()),
            ),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        let before = worker_boxes(&tmp.path)?;
        Ok(Self { kit, tmp, before })
    }

    /// Puts the wrapper first on `command`'s PATH and passes the kit on.
    pub(crate) fn apply<'a>(&self, command: &'a mut Command) -> &'a mut Command {
        let inherited = env::var_os("PATH").unwrap_or_default();
        let path =
            env::join_paths(iter::once(self.tmp.path.clone()).chain(env::split_paths(&inherited)))
                .unwrap();
        command.env("PATH", path).env(KIT_ENV, &self.kit)
    }
}

impl Drop for SbxEnv {
    fn drop(&mut self) {
        let created = fs::read_to_string(self.tmp.path.join("created")).unwrap_or_default();
        let mut names: Vec<&str> = created
            .lines()
            .filter(|name| name.starts_with(BOX_PREFIX))
            .filter(|name| !self.before.iter().any(|before| before == name))
            .collect();
        names.sort_unstable();
        names.dedup();
        for name in names {
            let removed = wrapped_sbx(&self.tmp.path)
                .args(["rm", "-f", name])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            if !removed.as_ref().is_ok_and(|status| status.success()) {
                eprintln!("could not remove the test's box {name}: {removed:?}");
            }
        }
    }
}

/// The wrapper in `dir`, with no stdin.
fn wrapped_sbx(dir: &Path) -> Command {
    let mut command = Command::new(dir.join("sbx"));
    command.stdin(Stdio::null());
    command
}

/// The worker boxes `sbx ls` lists, whose first column is the name.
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
fn output_once_not_busy(command: &mut Command) -> io::Result<Output> {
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
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}
