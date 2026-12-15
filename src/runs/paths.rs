use crate::config::paths::cache_dir;
#[cfg(unix)]
use crate::utils::sha256;
#[cfg(unix)]
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

/// The longest socket path used as is. macOS and the BSDs cap a unix
/// socket path at 104 bytes.
#[cfg(unix)]
const SOCKET_PATH_LIMIT: usize = 100;

/// The on-disk layout of the runs queue under `<cache dir>/runs/`.
#[derive(Debug, Clone)]
pub(crate) struct RunsPaths {
    dir: PathBuf,
}

impl RunsPaths {
    pub(crate) fn resolve() -> Self {
        Self::under(&cache_dir())
    }

    pub(crate) fn under(cache_dir: &Path) -> Self {
        Self {
            dir: cache_dir.join("runs"),
        }
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    pub(crate) fn settings_file(&self) -> PathBuf {
        self.dir.join("pueue.yml")
    }

    /// The engine's own state: its state file, task logs and certificates.
    pub(crate) fn engine_dir(&self) -> PathBuf {
        self.dir.join("pueue")
    }

    pub(crate) fn alias_file(&self) -> PathBuf {
        self.dir.join("pueue_aliases.yml")
    }

    pub(crate) fn pid_file(&self) -> PathBuf {
        self.dir.join("daemon.pid")
    }

    /// Held by the serving daemon for its whole life, so only one daemon
    /// serves a runs dir.
    pub(crate) fn daemon_lock(&self) -> PathBuf {
        self.dir.join("daemon.lock")
    }

    pub(crate) fn shared_secret(&self) -> PathBuf {
        self.dir.join("shared_secret")
    }

    pub(crate) fn daemon_cert(&self) -> PathBuf {
        self.engine_dir().join("certs").join("daemon.cert")
    }

    pub(crate) fn daemon_key(&self) -> PathBuf {
        self.engine_dir().join("certs").join("daemon.key")
    }

    pub(crate) fn daemon_log(&self) -> PathBuf {
        self.dir.join("daemon.log")
    }

    /// `{pid, version}` of the daemon that last started on this dir.
    pub(crate) fn daemon_info(&self) -> PathBuf {
        self.dir.join("daemon.json")
    }

    /// `daemon.sock` in the runs dir, or, when that path is too long for a
    /// unix socket, `<temp dir>/coyote-runs-<uid>-<hash>.sock` keyed by the
    /// runs dir so two cache dirs never share a socket.
    #[cfg(unix)]
    pub(crate) fn socket_path(&self) -> PathBuf {
        let natural = self.dir.join("daemon.sock");
        if natural.as_os_str().len() <= SOCKET_PATH_LIMIT {
            return natural;
        }
        let hash = sha256(&self.dir.to_string_lossy());
        std::env::temp_dir().join(format!("coyote-runs-{}-{}.sock", current_uid(), &hash[..8]))
    }

    /// `socket_path`, refused when it is still too long to bind or when
    /// something another user owns already sits there: the fallback name in
    /// a shared temp dir is predictable, so another user could plant it.
    #[cfg(unix)]
    pub(crate) fn check_socket_path(&self) -> Result<PathBuf> {
        let socket = self.socket_path();
        check_socket_length(&socket)?;
        check_socket_owner(&socket, current_uid())?;
        Ok(socket)
    }
}

#[cfg(unix)]
fn current_uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

#[cfg(unix)]
fn check_socket_length(socket: &Path) -> Result<()> {
    if socket.as_os_str().len() > SOCKET_PATH_LIMIT {
        bail!(
            "The runs daemon socket '{}' is longer than {SOCKET_PATH_LIMIT} bytes; point TMPDIR or COYOTE_CACHE_DIR at a shorter path",
            socket.display()
        );
    }
    Ok(())
}

#[cfg(unix)]
fn check_socket_owner(socket: &Path, uid: u32) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::symlink_metadata(socket) {
        Ok(metadata) if metadata.uid() != uid => bail!(
            "Refusing the runs daemon socket '{}': it is owned by uid {}, not {uid}",
            socket.display(),
            metadata.uid()
        ),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("Failed to inspect '{}'", socket.display()))
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::mesh::test_support::TempDir;

    #[test]
    fn a_short_runs_dir_keeps_its_socket_inside() {
        let paths = RunsPaths::under(Path::new("/tmp/cache"));

        assert_eq!(
            paths.socket_path(),
            PathBuf::from("/tmp/cache/runs/daemon.sock")
        );
    }

    #[test]
    fn a_long_runs_dir_falls_back_to_a_temp_socket_keyed_by_the_dir() {
        let long = Path::new("/tmp").join("x".repeat(120));
        let paths = RunsPaths::under(&long);
        let other = RunsPaths::under(&long.join("y"));

        let socket = paths.socket_path();
        let name = socket.file_name().unwrap().to_string_lossy().into_owned();

        assert_eq!(socket.parent().unwrap(), std::env::temp_dir().as_path());
        let prefix = format!("coyote-runs-{}-", current_uid());
        assert!(name.starts_with(&prefix), "{name}");
        let hash = name
            .strip_prefix(&prefix)
            .and_then(|rest| rest.strip_suffix(".sock"))
            .unwrap();
        assert_eq!(hash.len(), 8);
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()), "{hash}");
        assert_eq!(socket, RunsPaths::under(&long).socket_path());
        assert_ne!(socket, other.socket_path());
    }

    #[test]
    fn a_socket_path_too_long_to_bind_is_refused() {
        let socket = Path::new("/tmp").join("x".repeat(SOCKET_PATH_LIMIT));

        let error = check_socket_length(&socket).unwrap_err();

        assert!(error.to_string().contains("longer than"), "{error:#}");
    }

    #[test]
    fn a_socket_path_at_the_limit_passes() {
        let socket = Path::new("/").join("x".repeat(SOCKET_PATH_LIMIT - 1));

        check_socket_length(&socket).unwrap();
    }

    #[test]
    fn a_missing_socket_path_passes() {
        let dir = TempDir::new("runs-socket-missing");

        check_socket_owner(&dir.path.join("daemon.sock"), current_uid()).unwrap();
    }

    #[test]
    fn a_socket_path_owned_by_another_user_is_refused() {
        let dir = TempDir::new("runs-socket-owner");
        let socket = dir.path.join("daemon.sock");
        std::fs::write(&socket, "").unwrap();
        let other = current_uid().wrapping_add(1);

        check_socket_owner(&socket, current_uid()).unwrap();
        let error = check_socket_owner(&socket, other).unwrap_err();

        assert!(error.to_string().contains("owned by uid"), "{error:#}");
    }
}
