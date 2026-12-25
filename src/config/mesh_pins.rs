//! Which sessions' cards the user pinned on the mesh screen.

use super::bundles::{load_versioned_yaml, save_versioned_yaml};
use super::paths;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

const PINS_VERSION: u32 = 1;

#[derive(Debug, Default, Deserialize)]
struct PinsContents {
    #[serde(default)]
    sessions: Vec<String>,
}

#[derive(Serialize)]
struct PinsContentsRef<'a> {
    sessions: &'a [String],
}

/// The pinned sessions by destination hash, in the order they were pinned.
#[derive(Debug)]
pub(crate) struct MeshPinStore {
    path: PathBuf,
    sessions: Vec<String>,
}

impl MeshPinStore {
    pub(crate) fn load() -> Result<Self> {
        Self::load_from(paths::mesh_pins_file())
    }

    pub(crate) fn load_from(path: PathBuf) -> Result<Self> {
        let contents: PinsContents =
            load_versioned_yaml(&path, PINS_VERSION, "removing it unpins every session")?;
        Ok(Self {
            path,
            sessions: contents.sessions,
        })
    }

    pub(crate) fn save(&self) -> Result<()> {
        save_versioned_yaml(
            &self.path,
            PINS_VERSION,
            &PinsContentsRef {
                sessions: &self.sessions,
            },
            "mesh pins store",
        )
    }

    pub(crate) fn sessions(&self) -> &[String] {
        &self.sessions
    }

    pub(crate) fn is_pinned(&self, destination: &str) -> bool {
        self.sessions.iter().any(|pinned| pinned == destination)
    }

    /// Pins `destination`, or unpins it when it was pinned.
    pub(crate) fn toggle(&mut self, destination: &str) {
        if self.is_pinned(destination) {
            self.sessions.retain(|pinned| pinned != destination);
        } else {
            self.sessions.push(destination.to_string());
        }
    }

    /// Keeps only the pins `known` holds a session for.
    pub(crate) fn retain(&mut self, known: impl Fn(&str) -> bool) {
        self.sessions.retain(|pinned| known(pinned));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::temp_file;
    use serial_test::serial;
    use std::fs;

    struct TempPinsDir(PathBuf);

    impl TempPinsDir {
        fn new(label: &str) -> Self {
            let dir = temp_file(label, "");
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn store_path(&self) -> PathBuf {
            self.0.join("mesh-pins.yaml")
        }
    }

    impl Drop for TempPinsDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn missing_file_loads_as_empty_store() {
        let dir = TempPinsDir::new("pins-empty");

        let store = MeshPinStore::load_from(dir.store_path()).unwrap();

        assert!(store.sessions().is_empty());
    }

    #[test]
    fn a_pin_survives_a_reload_and_an_unpin_removes_it() {
        let dir = TempPinsDir::new("pins-roundtrip");
        let mut store = MeshPinStore::load_from(dir.store_path()).unwrap();
        store.toggle("a71c04d2");
        store.toggle("5be0e913");
        store.save().unwrap();

        let mut reloaded = MeshPinStore::load_from(dir.store_path()).unwrap();
        assert_eq!(reloaded.sessions(), ["a71c04d2", "5be0e913"]);
        assert_eq!(
            fs::read_to_string(dir.store_path()).unwrap(),
            "version: 1\nsessions:\n- a71c04d2\n- 5be0e913\n"
        );

        reloaded.toggle("a71c04d2");
        reloaded.save().unwrap();
        let unpinned = MeshPinStore::load_from(dir.store_path()).unwrap();
        assert!(!unpinned.is_pinned("a71c04d2"));
        assert!(unpinned.is_pinned("5be0e913"));
    }

    #[test]
    fn retain_drops_the_pins_known_holds_no_session_for() {
        let dir = TempPinsDir::new("pins-retain");
        let mut store = MeshPinStore::load_from(dir.store_path()).unwrap();
        store.toggle("gone");
        store.toggle("kept");

        store.retain(|pinned| pinned == "kept");

        assert_eq!(store.sessions(), ["kept"]);
    }

    #[test]
    fn corrupt_file_is_an_error_not_an_empty_store() {
        let dir = TempPinsDir::new("pins-corrupt");
        fs::write(dir.store_path(), "sessions:\n  this: is not a list\n").unwrap();

        let result = MeshPinStore::load_from(dir.store_path());

        let message = format!("{:#}", result.unwrap_err());
        assert!(
            message.contains(&dir.store_path().display().to_string()),
            "{message}"
        );
        assert!(
            message.contains("removing it unpins every session"),
            "{message}"
        );
    }

    #[test]
    fn newer_version_is_refused() {
        let dir = TempPinsDir::new("pins-newer");
        fs::write(dir.store_path(), "version: 2\nsessions: []\n").unwrap();

        let result = MeshPinStore::load_from(dir.store_path());

        let message = format!("{:#}", result.unwrap_err());
        assert!(
            message.contains("has store version 2, but this coyote build supports up to 1"),
            "{message}"
        );
    }

    #[test]
    #[serial]
    fn default_store_path_follows_the_config_dir() {
        let guard = crate::testing::TestConfigDirGuard::new("pins-env");
        let mut store = MeshPinStore::load().unwrap();
        store.toggle("a71c04d2");

        store.save().unwrap();

        assert!(guard.path.join("mesh-pins.yaml").is_file());
        assert!(MeshPinStore::load().unwrap().is_pinned("a71c04d2"));
    }
}
