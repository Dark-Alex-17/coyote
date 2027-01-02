//! Conflict answers the user asked coyote to remember, keyed by the file's
//! config-relative path. Each answer carries the hash of the file as the
//! answer left it, so a later edit invalidates the remembered choice.

use super::bundles::{load_versioned_yaml, save_versioned_yaml};
use super::conflict::ConflictAction;
use super::paths;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

const CHOICES_VERSION: u32 = 1;

/// `Backup` is deliberately absent: it is never remembered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ObsoleteChoice {
    Keep,
    Delete,
}

impl ObsoleteChoice {
    pub(crate) fn past_tense(self) -> &'static str {
        match self {
            Self::Keep => "kept",
            Self::Delete => "deleted",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Remembered<A> {
    pub(crate) choice: A,
    pub(crate) sha256: String,
}

#[derive(Debug, Default, Deserialize)]
struct ChoicesContents {
    #[serde(default)]
    conflicts: BTreeMap<String, Remembered<ConflictAction>>,
    #[serde(default)]
    obsolete: BTreeMap<String, Remembered<ObsoleteChoice>>,
}

#[derive(Serialize)]
struct ChoicesContentsRef<'a> {
    conflicts: &'a BTreeMap<String, Remembered<ConflictAction>>,
    obsolete: &'a BTreeMap<String, Remembered<ObsoleteChoice>>,
}

#[derive(Debug)]
pub(crate) struct ConflictChoiceStore {
    path: PathBuf,
    conflicts: BTreeMap<String, Remembered<ConflictAction>>,
    obsolete: BTreeMap<String, Remembered<ObsoleteChoice>>,
}

impl ConflictChoiceStore {
    pub(crate) fn load() -> Result<Self> {
        Self::load_from(paths::conflict_choices_file())
    }

    pub(crate) fn load_from(path: PathBuf) -> Result<Self> {
        let contents: ChoicesContents = load_versioned_yaml(
            &path,
            CHOICES_VERSION,
            "removing it forgets your remembered conflict choices",
        )?;
        Ok(Self {
            path,
            conflicts: contents.conflicts,
            obsolete: contents.obsolete,
        })
    }

    pub(crate) fn save(&self) -> Result<()> {
        save_versioned_yaml(
            &self.path,
            CHOICES_VERSION,
            &ChoicesContentsRef {
                conflicts: &self.conflicts,
                obsolete: &self.obsolete,
            },
            "conflict-choices store",
        )
    }

    pub(crate) fn conflict(&self, key: &str) -> Option<&Remembered<ConflictAction>> {
        self.conflicts.get(key)
    }

    pub(crate) fn set_conflict(&mut self, key: &str, remembered: Remembered<ConflictAction>) {
        self.conflicts.insert(key.to_string(), remembered);
    }

    pub(crate) fn obsolete(&self, key: &str) -> Option<&Remembered<ObsoleteChoice>> {
        self.obsolete.get(key)
    }

    pub(crate) fn set_obsolete(&mut self, key: &str, remembered: Remembered<ObsoleteChoice>) {
        self.obsolete.insert(key.to_string(), remembered);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::temp_file;
    use serial_test::serial;
    use std::fs;

    struct TempChoicesDir(PathBuf);

    impl TempChoicesDir {
        fn new(label: &str) -> Self {
            let dir = temp_file(label, "");
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn store_path(&self) -> PathBuf {
            self.0.join("conflict-choices.yaml")
        }
    }

    impl Drop for TempChoicesDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn remembered<A>(choice: A, sha256: &str) -> Remembered<A> {
        Remembered {
            choice,
            sha256: sha256.to_string(),
        }
    }

    #[test]
    fn missing_file_loads_as_empty_store() {
        let dir = TempChoicesDir::new("choices-empty");

        let store = ConflictChoiceStore::load_from(dir.store_path()).unwrap();

        assert!(store.conflicts.is_empty());
        assert!(store.obsolete.is_empty());
    }

    #[test]
    fn save_and_reload_roundtrips_both_sections() {
        let dir = TempChoicesDir::new("choices-roundtrip");
        let mut store = ConflictChoiceStore::load_from(dir.store_path()).unwrap();
        store.set_conflict("hooks/notify.sh", remembered(ConflictAction::Keep, "aa11"));
        store.set_conflict(
            "roles/hooks/x.sh",
            remembered(ConflictAction::Replace, "bb22"),
        );
        store.set_obsolete(
            "agents/foo/old.md",
            remembered(ObsoleteChoice::Delete, "cc33"),
        );
        store.set_obsolete(
            "agents/foo/kept.md",
            remembered(ObsoleteChoice::Keep, "dd44"),
        );

        store.save().unwrap();
        let raw = fs::read_to_string(dir.store_path()).unwrap();
        let reloaded = ConflictChoiceStore::load_from(dir.store_path()).unwrap();

        assert_eq!(
            raw,
            "\
version: 1
conflicts:
  hooks/notify.sh:
    choice: keep
    sha256: aa11
  roles/hooks/x.sh:
    choice: replace
    sha256: bb22
obsolete:
  agents/foo/kept.md:
    choice: keep
    sha256: dd44
  agents/foo/old.md:
    choice: delete
    sha256: cc33
"
        );
        assert_eq!(
            reloaded.conflict("hooks/notify.sh"),
            Some(&remembered(ConflictAction::Keep, "aa11"))
        );
        assert_eq!(
            reloaded.conflict("roles/hooks/x.sh"),
            Some(&remembered(ConflictAction::Replace, "bb22"))
        );
        assert_eq!(
            reloaded.obsolete("agents/foo/old.md"),
            Some(&remembered(ObsoleteChoice::Delete, "cc33"))
        );
        assert_eq!(
            reloaded.obsolete("agents/foo/kept.md"),
            Some(&remembered(ObsoleteChoice::Keep, "dd44"))
        );
        assert_eq!(reloaded.conflict("agents/foo/old.md"), None);
    }

    #[test]
    fn empty_store_saves_both_sections() {
        let dir = TempChoicesDir::new("choices-empty-save");
        let store = ConflictChoiceStore::load_from(dir.store_path()).unwrap();

        store.save().unwrap();

        assert_eq!(
            fs::read_to_string(dir.store_path()).unwrap(),
            "version: 1\nconflicts: {}\nobsolete: {}\n"
        );
    }

    #[test]
    fn corrupt_file_is_an_error_not_an_empty_store() {
        let dir = TempChoicesDir::new("choices-corrupt");
        fs::write(dir.store_path(), "conflicts:\n  - this is not a map\n").unwrap();

        let result = ConflictChoiceStore::load_from(dir.store_path());

        let message = format!("{:#}", result.unwrap_err());
        assert!(
            message.contains(&dir.store_path().display().to_string()),
            "{message}"
        );
        assert!(
            message.contains("removing it forgets your remembered conflict choices"),
            "{message}"
        );
    }

    #[test]
    fn unknown_choice_is_an_error() {
        let dir = TempChoicesDir::new("choices-backup");
        fs::write(
            dir.store_path(),
            "version: 1\nobsolete:\n  a.md:\n    choice: backup\n    sha256: aa\n",
        )
        .unwrap();

        let result = ConflictChoiceStore::load_from(dir.store_path());

        let message = format!("{:#}", result.unwrap_err());
        assert!(
            message.contains("refusing to treat it as empty"),
            "{message}"
        );
    }

    #[test]
    fn newer_version_is_refused() {
        let dir = TempChoicesDir::new("choices-newer");
        fs::write(dir.store_path(), "version: 2\nconflicts: {}\n").unwrap();

        let result = ConflictChoiceStore::load_from(dir.store_path());

        let message = format!("{:#}", result.unwrap_err());
        assert!(
            message.contains("has store version 2, but this coyote build supports up to 1"),
            "{message}"
        );
    }

    #[test]
    fn backup_conflict_choice_is_an_error() {
        let dir = TempChoicesDir::new("choices-conflict-backup");
        fs::write(
            dir.store_path(),
            "version: 1\nconflicts:\n  hooks/x.sh:\n    choice: backup\n    sha256: aa\n",
        )
        .unwrap();

        let result = ConflictChoiceStore::load_from(dir.store_path());

        let message = format!("{:#}", result.unwrap_err());
        assert!(
            message.contains("refusing to treat it as empty"),
            "{message}"
        );
    }

    #[test]
    fn version_only_file_loads_as_empty_store() {
        let dir = TempChoicesDir::new("choices-version-only");
        fs::write(dir.store_path(), "version: 1\n").unwrap();

        let store = ConflictChoiceStore::load_from(dir.store_path()).unwrap();

        assert!(store.conflicts.is_empty());
        assert!(store.obsolete.is_empty());
    }

    #[test]
    fn newer_version_is_refused_before_the_body_is_parsed() {
        let dir = TempChoicesDir::new("choices-newer-shape");
        fs::write(dir.store_path(), "version: 2\nconflicts: 7\n").unwrap();

        let result = ConflictChoiceStore::load_from(dir.store_path());

        let message = format!("{:#}", result.unwrap_err());
        assert!(
            message.contains("has store version 2, but this coyote build supports up to 1"),
            "{message}"
        );
    }

    #[test]
    #[serial]
    fn default_store_path_follows_the_config_dir() {
        let guard = crate::testing::TestConfigDirGuard::new("choices-env");
        let mut store = ConflictChoiceStore::load().unwrap();
        store.set_conflict("hooks/x.sh", remembered(ConflictAction::Keep, "ee55"));

        store.save().unwrap();

        assert!(guard.path.join("conflict-choices.yaml").is_file());
        assert!(
            ConflictChoiceStore::load()
                .unwrap()
                .conflict("hooks/x.sh")
                .is_some()
        );
    }
}
