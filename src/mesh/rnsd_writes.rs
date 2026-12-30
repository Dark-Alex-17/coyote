//! The `[reticulum]` keys `.mesh network find` inserted into a mesh service config, in
//! `<config_dir>/mesh/rnsd-writes.jsonl`, one row per config file with each key and the
//! value Coyote wrote. `.mesh network remove` deletes a recorded key that still holds that
//! value when it turns discovery off, and leaves every other key to the user.

use crate::mesh::jsonl::{JsonlStore, KeyedRecord, LockWait, StoreOptions, StoreRecord};
use crate::mesh::schema::{Remedy, Store};
use crate::mesh::{Rfc3339, mesh_config_dir};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub(crate) const RNSD_WRITE_RECORD_VERSION: u64 = 1;

/// One line of `rnsd-writes.jsonl`. It rejects fields it does not know, so any change to
/// the layout bumps `RNSD_WRITE_RECORD_VERSION`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RnsdWriteRecord {
    pub version: u64,
    /// The config file the keys were written into, links resolved.
    pub config: String,
    /// Each key Coyote inserted, with the value it wrote.
    pub keys: BTreeMap<String, String>,
    pub created: Rfc3339,
}

const RNSD_WRITES_STORE: Store = Store {
    store: "record of mesh service config changes",
    record: "mesh service config change",
    version: RNSD_WRITE_RECORD_VERSION,
    remedy: Remedy::UserFile(
        "is the list of settings Coyote added to your mesh service config, and without it removing an entry leaves those settings in place",
    ),
};

const STORE_OPTIONS: StoreOptions = StoreOptions {
    lock_wait: LockWait::Blocking,
};

impl StoreRecord for RnsdWriteRecord {
    // Spelled with its path because the schema scan takes every `: Store =` for a
    // literal; this one names the literal above, which the scan does read.
    const NAMES: crate::mesh::schema::Store = RNSD_WRITES_STORE;

    fn stamp(&self) -> (&'static str, &str) {
        ("created", self.created.raw())
    }

    fn stamp_time(&self) -> Option<SystemTime> {
        self.created.time()
    }

    fn validate(&self) -> Result<()> {
        if self.version != RNSD_WRITE_RECORD_VERSION {
            bail!(
                "A mesh service config change is version {} but this Coyote writes version {RNSD_WRITE_RECORD_VERSION}; refusing to save it.",
                self.version
            );
        }
        if self.created.time().is_none() {
            bail!(
                "The `created` of a mesh service config change is not an RFC 3339 timestamp; refusing to save it."
            );
        }
        Ok(())
    }
}

impl KeyedRecord for RnsdWriteRecord {
    fn id(&self) -> &str {
        &self.config
    }
}

fn config_id(config: &Path) -> String {
    config.display().to_string()
}

pub(crate) struct RnsdWrites {
    file: JsonlStore<RnsdWriteRecord>,
}

impl RnsdWrites {
    pub(crate) fn new(config_dir: &Path) -> Self {
        Self {
            file: JsonlStore::new(rnsd_writes_path(config_dir), STORE_OPTIONS),
        }
    }

    /// The keys Coyote wrote into `config` and still holds a record of, with their values.
    pub(crate) fn written(&self, config: &Path) -> Result<BTreeMap<String, String>> {
        Ok(self
            .file
            .get(&config_id(config))?
            .map(|record| record.keys)
            .unwrap_or_default())
    }

    /// Adds `keys` to the row for `config`, over any value it held for the same key.
    pub(crate) fn record(&self, config: &Path, keys: BTreeMap<String, String>) -> Result<()> {
        let id = config_id(config);
        let mut record = RnsdWriteRecord {
            version: RNSD_WRITE_RECORD_VERSION,
            config: id.clone(),
            keys,
            created: Rfc3339::at(SystemTime::now()),
        };
        record.validate()?;
        self.file.with_locked(|mut records| {
            match records.iter_mut().find(|existing| existing.config == id) {
                Some(existing) => existing.keys.append(&mut record.keys),
                None => records.insert(0, record),
            }
            self.file.write_all(&records)
        })
    }

    /// Drops `keys` from the row for `config`, and the row once it holds none. A missing
    /// file is left uncreated.
    pub(crate) fn forget(&self, config: &Path, keys: &[String]) -> Result<()> {
        let id = config_id(config);
        self.file.with_locked_if_exists(|mut records| {
            let Some(at) = records.iter().position(|record| record.config == id) else {
                return Ok(());
            };
            let row = &mut records[at];
            let before = row.keys.len();
            row.keys.retain(|key, _| !keys.contains(key));
            if row.keys.len() == before {
                return Ok(());
            }
            if row.keys.is_empty() {
                records.remove(at);
            }
            self.file.write_all(&records)
        })?;
        Ok(())
    }
}

fn rnsd_writes_path(config_dir: &Path) -> PathBuf {
    mesh_config_dir(config_dir).join("rnsd-writes.jsonl")
}

#[cfg(test)]
mod tests {
    use super::super::test_support::TempDir;
    use super::*;
    use std::fs;

    fn keys(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn a_missing_record_holds_nothing_and_forgetting_creates_no_file() {
        let tmp = TempDir::new("rnsd-writes-missing");
        let writes = RnsdWrites::new(&tmp.path);
        let config = Path::new("/home/ada/.reticulum/config");

        assert!(writes.written(config).unwrap().is_empty());
        writes
            .forget(config, &["discover_interfaces".to_string()])
            .unwrap();

        assert!(!rnsd_writes_path(&tmp.path).exists());
        assert!(!mesh_config_dir(&tmp.path).exists());
    }

    #[test]
    fn keys_are_recorded_per_config_and_a_later_find_adds_to_them() {
        let tmp = TempDir::new("rnsd-writes-record");
        let writes = RnsdWrites::new(&tmp.path);
        let config = Path::new("/home/ada/.reticulum/config");
        let other = Path::new("/etc/reticulum/config");

        writes
            .record(config, keys(&[("autoconnect_discovered_interfaces", "3")]))
            .unwrap();
        writes
            .record(other, keys(&[("discover_interfaces", "Yes")]))
            .unwrap();
        writes
            .record(config, keys(&[("discover_interfaces", "Yes")]))
            .unwrap();

        let read = RnsdWrites::new(&tmp.path);
        assert_eq!(
            read.written(config).unwrap(),
            keys(&[
                ("autoconnect_discovered_interfaces", "3"),
                ("discover_interfaces", "Yes"),
            ])
        );
        assert_eq!(
            read.written(other).unwrap(),
            keys(&[("discover_interfaces", "Yes")])
        );
    }

    #[test]
    fn forgetting_every_key_drops_the_row_and_leaves_the_others() {
        let tmp = TempDir::new("rnsd-writes-forget");
        let writes = RnsdWrites::new(&tmp.path);
        let config = Path::new("/home/ada/.reticulum/config");
        let other = Path::new("/etc/reticulum/config");
        let both = keys(&[
            ("autoconnect_discovered_interfaces", "3"),
            ("discover_interfaces", "Yes"),
        ]);
        writes.record(config, both.clone()).unwrap();
        writes.record(other, both.clone()).unwrap();

        writes
            .forget(config, &["discover_interfaces".to_string()])
            .unwrap();
        assert_eq!(
            writes.written(config).unwrap(),
            keys(&[("autoconnect_discovered_interfaces", "3")])
        );

        writes
            .forget(config, &["autoconnect_discovered_interfaces".to_string()])
            .unwrap();
        assert!(writes.written(config).unwrap().is_empty());
        assert_eq!(writes.written(other).unwrap(), both);
        let text = fs::read_to_string(rnsd_writes_path(&tmp.path)).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
    }
}
