use crate::config::paths::{cache_dir, config_dir};
use crate::utils::get_env_name;
#[cfg(unix)]
use crate::utils::sha256;
#[cfg(unix)]
use anyhow::bail;
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The longest socket path used as is. macOS and the BSDs cap a unix
/// socket path at 104 bytes.
#[cfg(unix)]
const SOCKET_PATH_LIMIT: usize = 100;

/// The variables naming the cache dir and the config dir, which override
/// the HOME-derived defaults.
pub(crate) fn locator_names() -> [String; 2] {
    [cache_dir_locator_name(), get_env_name("config_dir")]
}

/// The variable naming the cache dir, under which the runs dir lives.
pub(crate) fn cache_dir_locator_name() -> String {
    get_env_name("cache_dir")
}

/// The on-disk layout of the runs queue under `<cache dir>/runs/`.
#[derive(Debug, Clone)]
pub(crate) struct RunsPaths {
    dir: PathBuf,
    config_dir: Option<PathBuf>,
}

impl RunsPaths {
    pub(crate) fn resolve() -> Self {
        Self::under(&cache_dir())
    }

    pub(crate) fn under(cache_dir: &Path) -> Self {
        Self {
            dir: cache_dir.join("runs"),
            config_dir: None,
        }
    }

    /// Pins the config dir `locator_envs` names, in place of reading it from the
    /// environment, for a caller that has since changed its cwd.
    pub(crate) fn with_config_dir(self, config_dir: &Path) -> Self {
        Self {
            config_dir: Some(config_dir.to_path_buf()),
            ..self
        }
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// `locator_names` set to this runs dir's cache dir and to the config
    /// dir, both absolute. A run that does not inherit the submitter's
    /// environment has no HOME, so its wrapper finds its record, and a
    /// `vault:` spec its vault, only through these.
    pub(crate) fn locator_envs(&self) -> Result<BTreeMap<String, String>> {
        let cache = self.dir.parent().context("The runs dir has no parent")?;
        let config = self.config_dir.clone().unwrap_or_else(config_dir);
        locator_names()
            .into_iter()
            .zip([cache.to_path_buf(), config])
            .map(|(name, dir)| {
                let dir = std::path::absolute(&dir)
                    .with_context(|| format!("Failed to make '{}' absolute", dir.display()))?;
                let value = dir
                    .to_str()
                    .with_context(|| format!("The dir '{}' is not UTF-8", dir.display()))?;
                Ok((name, value.to_string()))
            })
            .collect()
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

    /// Held by a client while it checks for a daemon and starts one, so
    /// concurrent clients start one daemon between them.
    pub(crate) fn autostart_lock(&self) -> PathBuf {
        self.dir.join("autostart.lock")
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
    /// unix socket, `<temp dir>/coyote-runs-<uid>/<hash>.sock` keyed by the
    /// runs dir so two cache dirs never share a socket.
    #[cfg(unix)]
    pub(crate) fn socket_path(&self) -> PathBuf {
        let natural = self.dir.join("daemon.sock");
        if natural.as_os_str().len() <= SOCKET_PATH_LIMIT {
            return natural;
        }
        let hash = sha256(&self.dir.to_string_lossy());
        std::env::temp_dir()
            .join(format!("coyote-runs-{}", current_uid()))
            .join(format!("{}.sock", &hash[..8]))
    }

    /// `socket_path`, refused when it is still too long to bind or when
    /// another user could reach it: the fallback dir must be this user's
    /// own 0700 dir, since its name in the shared temp dir is predictable
    /// and the client hands the daemon's secret to whatever listens there.
    #[cfg(unix)]
    pub(crate) fn check_socket_path(&self) -> Result<PathBuf> {
        let socket = self.socket_path();
        check_socket(&socket, self.fallback_dir(&socket), current_uid())?;
        Ok(socket)
    }

    /// `check_socket_path` for a client about to start a daemon: a fallback
    /// dir that does not exist yet passes, since the daemon creates it.
    #[cfg(unix)]
    pub(crate) fn check_socket_path_before_start(&self) -> Result<()> {
        let socket = self.socket_path();
        check_socket_before_start(&socket, self.fallback_dir(&socket), current_uid())
    }

    /// `check_socket_path` for a daemon about to listen, which first
    /// creates the fallback dir when it is missing.
    #[cfg(unix)]
    pub(crate) fn prepare_socket_path(&self) -> Result<PathBuf> {
        let socket = self.socket_path();
        if let Some(dir) = self.fallback_dir(&socket) {
            create_private_dir(dir)?;
        }
        self.check_socket_path()
    }

    #[cfg(unix)]
    fn fallback_dir<'a>(&self, socket: &'a Path) -> Option<&'a Path> {
        socket.parent().filter(|parent| *parent != self.dir)
    }
}

#[cfg(unix)]
fn current_uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

#[cfg(unix)]
fn check_socket(socket: &Path, fallback_dir: Option<&Path>, uid: u32) -> Result<()> {
    check_socket_length(socket)?;
    if let Some(dir) = fallback_dir {
        check_private_dir(dir, uid)?;
    }
    check_socket_owner(socket, uid)
}

#[cfg(unix)]
fn check_socket_before_start(socket: &Path, fallback_dir: Option<&Path>, uid: u32) -> Result<()> {
    let fallback_missing = fallback_dir.is_some_and(|dir| {
        matches!(std::fs::symlink_metadata(dir), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
    });
    if fallback_missing {
        return check_socket_length(socket);
    }
    check_socket(socket, fallback_dir, uid)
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

/// Creates `dir` owner-only. One that already exists is left for
/// `check_private_dir` to judge.
#[cfg(unix)]
fn create_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("Failed to make '{}' owner-only", dir.display())),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error).with_context(|| format!("Failed to create '{}'", dir.display())),
    }
}

/// Refuses `dir` unless it is a real directory, not a symlink, owned by
/// `uid` and with mode exactly 0700.
#[cfg(unix)]
fn check_private_dir(dir: &Path, uid: u32) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(dir)
        .with_context(|| format!("Failed to inspect '{}'", dir.display()))?;
    if !metadata.file_type().is_dir() {
        bail!(
            "Refusing the runs socket dir '{}': it is not a directory",
            dir.display()
        );
    }
    if metadata.uid() != uid {
        bail!(
            "Refusing the runs socket dir '{}': it is owned by uid {}, not {uid}",
            dir.display(),
            metadata.uid()
        );
    }
    let mode = metadata.mode() & 0o7777;
    if mode != 0o700 {
        bail!(
            "Refusing the runs socket dir '{}': its mode is {mode:o}, not 700",
            dir.display()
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

    /// A temp root under `/tmp` rather than `TMPDIR`, so a socket inside it stays
    /// under SOCKET_PATH_LIMIT however long the runner's TMPDIR is.
    struct ShortDir {
        path: PathBuf,
    }

    impl ShortDir {
        fn new() -> Self {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = PathBuf::from(format!("/tmp/cr-{}-{seq}", std::process::id()));
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for ShortDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn a_short_runs_dir_keeps_its_socket_inside() {
        let paths = RunsPaths::under(Path::new("/tmp/cache"));

        assert_eq!(
            paths.socket_path(),
            PathBuf::from("/tmp/cache/runs/daemon.sock")
        );
    }

    #[test]
    fn a_long_runs_dir_falls_back_to_a_per_user_temp_dir_keyed_by_the_dir() {
        let long = Path::new("/tmp").join("x".repeat(120));
        let paths = RunsPaths::under(&long);
        let other = RunsPaths::under(&long.join("y"));

        let socket = paths.socket_path();
        let name = socket.file_name().unwrap().to_string_lossy().into_owned();

        assert_eq!(
            socket.parent().unwrap(),
            std::env::temp_dir().join(format!("coyote-runs-{}", current_uid()))
        );
        let hash = name.strip_suffix(".sock").unwrap();
        assert_eq!(hash.len(), 8);
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()), "{hash}");
        assert!(socket.as_os_str().len() <= SOCKET_PATH_LIMIT, "{socket:?}");
        assert_eq!(socket, RunsPaths::under(&long).socket_path());
        assert_ne!(socket, other.socket_path());
        assert_eq!(paths.fallback_dir(&socket), socket.parent());
        assert_eq!(
            RunsPaths::under(Path::new("/tmp/cache"))
                .fallback_dir(Path::new("/tmp/cache/runs/daemon.sock")),
            None
        );
    }

    #[test]
    fn the_locator_envs_name_the_runs_cache_dir_and_the_config_dir() {
        let paths = RunsPaths::under(Path::new("/tmp/cache"));

        let envs = paths.locator_envs().unwrap();

        assert_eq!(
            envs,
            BTreeMap::from([
                ("COYOTE_CACHE_DIR".to_string(), "/tmp/cache".to_string()),
                (
                    "COYOTE_CONFIG_DIR".to_string(),
                    std::path::absolute(config_dir())
                        .unwrap()
                        .to_string_lossy()
                        .into_owned()
                ),
            ])
        );
    }

    #[test]
    fn a_pinned_config_dir_is_named_in_place_of_the_environment_one() {
        let paths =
            RunsPaths::under(Path::new("/tmp/cache")).with_config_dir(Path::new("/srv/config"));

        let envs = paths.locator_envs().unwrap();

        assert_eq!(envs["COYOTE_CONFIG_DIR"], "/srv/config");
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

    #[test]
    fn a_created_socket_dir_is_owner_only_and_passes_the_check() {
        use std::os::unix::fs::PermissionsExt;
        let root = TempDir::new("runs-socket-dir");
        let dir = root.path.join("sockets");

        create_private_dir(&dir).unwrap();
        create_private_dir(&dir).unwrap();

        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o700, "{mode:o}");
        check_private_dir(&dir, current_uid()).unwrap();
    }

    #[test]
    fn a_missing_socket_dir_is_refused() {
        let root = TempDir::new("runs-socket-dir-missing");

        check_private_dir(&root.path.join("sockets"), current_uid()).unwrap_err();
    }

    #[test]
    fn a_socket_dir_another_user_could_reach_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let root = TempDir::new("runs-socket-dir-refused");
        let open = root.path.join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        let private = root.path.join("private");
        create_private_dir(&private).unwrap();
        let link = root.path.join("link");
        std::os::unix::fs::symlink(&private, &link).unwrap();
        let file = root.path.join("file");
        std::fs::write(&file, "").unwrap();
        let uid = current_uid();

        let refusal = |dir: &Path, uid: u32| check_private_dir(dir, uid).unwrap_err().to_string();

        assert!(refusal(&open, uid).contains("mode is 755"));
        assert!(refusal(&link, uid).contains("not a directory"));
        assert!(refusal(&file, uid).contains("not a directory"));
        assert!(refusal(&private, uid.wrapping_add(1)).contains("owned by uid"));
    }

    #[test]
    fn a_missing_fallback_dir_passes_before_start_when_the_socket_is_short_enough() {
        let root = ShortDir::new();
        let fallback = root.path.join("sockets");
        let socket = fallback.join("daemon.sock");
        assert!(socket.as_os_str().len() <= SOCKET_PATH_LIMIT, "{socket:?}");

        check_socket_before_start(&socket, Some(&fallback), current_uid()).unwrap();
    }

    #[test]
    fn an_open_fallback_dir_is_refused_before_start() {
        use std::os::unix::fs::PermissionsExt;
        let root = ShortDir::new();
        let fallback = root.path.join("sockets");
        std::fs::create_dir(&fallback).unwrap();
        std::fs::set_permissions(&fallback, std::fs::Permissions::from_mode(0o755)).unwrap();

        let error = check_socket_before_start(
            &fallback.join("daemon.sock"),
            Some(&fallback),
            current_uid(),
        )
        .unwrap_err();

        assert!(error.to_string().contains("mode is 755"), "{error:#}");
    }
}
