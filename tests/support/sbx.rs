//! The real `sbx` for the tests that start a worker on a boxed profile.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::iter;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Set in a CI lane that installs sbx, signs in and builds a dev kit, so a missing sbx
/// or kit fails its tests instead of skipping them.
const REQUIRE_SBX_ENV: &str = "COYOTE_TEST_REQUIRE_SBX";
const KIT_ENV: &str = "COYOTE_SANDBOX_KIT";
const BOX_PREFIX: &str = "coyote-work-";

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

/// The worker boxes `sbx ls` lists, whose first column is the name.
#[cfg(unix)]
fn worker_boxes(dir: &Path) -> Result<Vec<String>, String> {
    let listed = wrapped_sbx(dir)
        .arg("ls")
        .output()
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

/// `text` as one single-quoted shell word.
#[cfg(unix)]
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}
