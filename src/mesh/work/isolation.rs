//! How a work session is isolated and the names derived from it: one key per (sender
//! identity, sending destination, thread, isolation kind) names the session, its worker
//! box and its state directory, so none of them can drift from the others.

use crate::mesh::envoy_sessions::key_of;
use crate::mesh::mesh_cache_dir;

use anyhow::{Result, bail};
use rns_transport::hash::AddressHash;
use std::path::{Path, PathBuf};

pub(crate) const WORKER_BOX_PREFIX: &str = "coyote-work-";

/// Hex characters of a work session key: the leading part of the 32-hex `key_of` digest.
pub(crate) const WORK_KEY_HEX_LEN: usize = 24;

/// A worker box name: `coyote-work-` and 24 lowercase hex characters, nothing else, so it
/// is safe to hand to the box runtime and to join onto a path.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct WorkerBoxName(String);

impl WorkerBoxName {
    pub(crate) fn parse(name: &str) -> Result<Self> {
        let valid = name.strip_prefix(WORKER_BOX_PREFIX).is_some_and(|hex| {
            hex.len() == WORK_KEY_HEX_LEN
                && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        });
        if !valid {
            bail!(
                "A worker box name is `{WORKER_BOX_PREFIX}` followed by {WORK_KEY_HEX_LEN} lowercase hex characters; refusing {name:?}."
            );
        }
        Ok(Self(name.to_string()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<&str> for WorkerBoxName {
    type Error = anyhow::Error;

    fn try_from(name: &str) -> Result<Self> {
        Self::parse(name)
    }
}

/// What a session key is derived for: the box name comes from the key, so the kind is
/// an input to the key rather than read back from the box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IsolationKind {
    Box,
    Local,
}

/// The 24 lowercase hex characters that name one work session.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct WorkSessionKey(String);

impl WorkSessionKey {
    /// A `Box` session keys exactly as the envoy session for the same thread does; a
    /// `Local` one appends a zero byte and `local` to the thread, so the two kinds of
    /// session for one thread never share a name.
    pub(crate) fn new(
        identity: &AddressHash,
        destination: &AddressHash,
        thread: &str,
        kind: IsolationKind,
    ) -> Self {
        let mut key = match kind {
            IsolationKind::Box => key_of(identity, destination, thread),
            IsolationKind::Local => key_of(identity, destination, &format!("{thread}\0local")),
        };
        key.truncate(WORK_KEY_HEX_LEN);
        Self(key)
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn session_name(&self) -> String {
        format!("w-{}", self.0)
    }

    pub(crate) fn box_name(&self) -> WorkerBoxName {
        // `key_of` yields lowercase hex longer than the key, so the name is always valid.
        WorkerBoxName(format!("{WORKER_BOX_PREFIX}{}", self.0))
    }

    pub(crate) fn state_dir(&self, cache_dir: &Path) -> PathBuf {
        mesh_cache_dir(cache_dir).join("work-state").join(&self.0)
    }

    /// How a run of this session is isolated: in its box, or on the host with its state
    /// dir as the run's cache dir and `staged_config_dir` under it as its config dir.
    pub(crate) fn isolation(&self, kind: IsolationKind, cache_dir: &Path) -> Isolation {
        match kind {
            IsolationKind::Box => Isolation::Box(self.box_name()),
            IsolationKind::Local => Isolation::Local(self.state_dir(cache_dir)),
        }
    }
}

/// The config dir of a run on the host whose state dir is `state_dir`. It is named after
/// the crate, which matches the executable stem gman uses for its app dir only while the
/// binary is not renamed; then a run with `XDG_CONFIG_HOME` set to `state_dir` finds its
/// vault data file there.
pub(crate) fn staged_config_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(env!("CARGO_CRATE_NAME"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Isolation {
    Box(WorkerBoxName),
    Local(PathBuf),
}

impl Isolation {
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "no caller until the worker keys sessions by isolation")
    )]
    pub(crate) fn kind(&self) -> IsolationKind {
        match self {
            Self::Box(_) => IsolationKind::Box,
            Self::Local(_) => IsolationKind::Local,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::envoy_sessions::session_key;
    use crate::mesh::trust::parse_hash;

    const IDENTITY: &str = "0123456789abcdef0123456789abcdef";
    const DESTINATION: &str = "00112233445566778899aabbccddeeff";

    fn key(thread: &str, kind: IsolationKind) -> WorkSessionKey {
        WorkSessionKey::new(
            &parse_hash(IDENTITY).unwrap(),
            &parse_hash(DESTINATION).unwrap(),
            thread,
            kind,
        )
    }

    #[test]
    fn the_same_inputs_give_the_same_pinned_key() {
        let box_key = key("thread-one", IsolationKind::Box);
        assert_eq!(box_key, key("thread-one", IsolationKind::Box));
        assert_eq!(box_key.as_str(), "c30ed34cc8dcab685b1f6ed5");
        assert_eq!(
            box_key.as_str(),
            &session_key(IDENTITY, DESTINATION, "thread-one").unwrap()[..WORK_KEY_HEX_LEN],
            "a box session keys as the envoy session for the same thread"
        );
        assert_eq!(
            key("thread-one", IsolationKind::Local).as_str(),
            "4ebc6837f78a5cd0cf003a23"
        );
    }

    #[test]
    fn box_and_local_sessions_for_one_thread_differ() {
        let boxed = key("thread-one", IsolationKind::Box);
        let local = key("thread-one", IsolationKind::Local);
        assert_ne!(boxed, local);
        assert_ne!(boxed.box_name(), local.box_name());
        assert_ne!(boxed.session_name(), local.session_name());
    }

    #[test]
    fn different_threads_give_different_keys() {
        for kind in [IsolationKind::Box, IsolationKind::Local] {
            assert_ne!(key("thread-one", kind), key("thread-two", kind));
        }
    }

    #[test]
    fn session_and_box_names_share_the_key() {
        let key = key("thread-one", IsolationKind::Box);
        assert_eq!(key.as_str().len(), WORK_KEY_HEX_LEN);
        assert_eq!(key.session_name(), format!("w-{}", key.as_str()));
        let name = key.box_name();
        assert_eq!(name.as_str(), format!("coyote-work-{}", key.as_str()));
        assert_eq!(WorkerBoxName::parse(name.as_str()).unwrap(), name);
    }

    #[test]
    fn worker_box_names_accept_only_the_prefix_and_24_lowercase_hex() {
        let hex = "0123456789abcdef01234567";
        let valid = format!("{WORKER_BOX_PREFIX}{hex}");
        assert_eq!(WorkerBoxName::parse(&valid).unwrap().as_str(), valid);
        assert_eq!(
            WorkerBoxName::try_from(valid.as_str()).unwrap().as_str(),
            valid
        );

        for invalid in [
            format!("coyote-box-{hex}"),
            format!("{WORKER_BOX_PREFIX}{}", &hex[..23]),
            format!("{WORKER_BOX_PREFIX}{hex}0"),
            format!("{WORKER_BOX_PREFIX}{}", hex.to_ascii_uppercase()),
            format!("{WORKER_BOX_PREFIX}{}g", &hex[..23]),
            format!("{WORKER_BOX_PREFIX}0123456789ab/def01234567"),
            format!("{WORKER_BOX_PREFIX}0123456789ab\\def01234567"),
            format!("{WORKER_BOX_PREFIX}0123456789a..def01234567"),
            String::new(),
            WORKER_BOX_PREFIX.to_string(),
        ] {
            let err = WorkerBoxName::parse(&invalid).unwrap_err().to_string();
            assert!(err.contains("24 lowercase hex"), "{invalid:?}: {err}");
            assert!(WorkerBoxName::try_from(invalid.as_str()).is_err());
        }
    }

    #[test]
    fn the_state_dir_sits_beside_the_work_root() {
        let cache = Path::new("/cache");
        let key = key("thread-one", IsolationKind::Box);
        let dir = key.state_dir(cache);
        assert_eq!(dir, cache.join("mesh/work-state").join(key.as_str()));
        assert!(dir.starts_with(cache.join("mesh/work-state")));
        assert!(!dir.starts_with(cache.join("mesh/work")));
    }

    #[test]
    fn isolation_kind_maps_both_variants() {
        let name = key("thread-one", IsolationKind::Box).box_name();
        assert_eq!(Isolation::Box(name).kind(), IsolationKind::Box);
        assert_eq!(
            Isolation::Local(PathBuf::from("/work/w-1")).kind(),
            IsolationKind::Local
        );
    }

    #[test]
    fn a_session_is_isolated_in_its_box_or_its_state_dir() {
        let cache = Path::new("/cache");
        let boxed = key("thread-one", IsolationKind::Box);
        assert_eq!(
            boxed.isolation(IsolationKind::Box, cache),
            Isolation::Box(boxed.box_name())
        );
        let local = key("thread-one", IsolationKind::Local);
        assert_eq!(
            local.isolation(IsolationKind::Local, cache),
            Isolation::Local(local.state_dir(cache))
        );
    }
}
