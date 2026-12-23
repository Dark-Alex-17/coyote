//! The whole-file JSON stores the work layer keeps: one object per file, the version in
//! its `v` field beside the document's own fields, read fail-closed and written
//! atomically.

use crate::mesh::fsio::{self, CappedReadError};
use crate::mesh::schema::{Remedy, Store};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use std::marker::PhantomData;
use std::path::Path;

pub(crate) const WORK_STORE_VERSION: u64 = 1;

const VERSION_FIELD: &str = "v";

/// One store whose file is `{"v": 1, ...}` with `T`'s fields beside `v`. `T` carries
/// `#[serde(deny_unknown_fields)]`, is listed in `schema::ON_DISK_STRUCTS` by the module
/// that declares it, and has no `v` field of its own. A file over `cap` bytes is refused
/// on load and never written.
pub(crate) struct VersionedDoc<T> {
    store: Store,
    cap: u64,
    doc: PhantomData<fn() -> T>,
}

/// A store file that exists but cannot be trusted. It is never an empty store: a
/// consumer refuses to start on it rather than overwrite what the person may still want.
#[derive(Debug)]
pub(crate) struct Unreadable {
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "no caller branches on the kind of refusal yet")
    )]
    pub kind: UnreadableKind,
    refusal: String,
}

#[derive(Debug)]
pub(crate) enum UnreadableKind {
    Read(CappedReadError),
    /// Not a JSON object with an integer `v`; the parser's error or what was found.
    Unversioned(String),
    /// A readable version other than the one this build writes.
    Version(u64),
    /// This build's version, but not `T`; the parser's error.
    Malformed(String),
}

impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.refusal)
    }
}

impl std::error::Error for Unreadable {}

impl<T: Serialize + DeserializeOwned> VersionedDoc<T> {
    /// `store` and `record` are the nouns a refusal names the file and its document by,
    /// as in `schema::Store`; the version is always `WORK_STORE_VERSION`.
    pub(crate) const fn new(
        store: &'static str,
        record: &'static str,
        remedy: Remedy,
        cap: u64,
    ) -> Self {
        Self {
            store: Store {
                store,
                record,
                version: WORK_STORE_VERSION,
                remedy,
            },
            cap,
            doc: PhantomData,
        }
    }

    /// The document at `path`, or `None` when no file is there.
    pub(crate) fn load_fail_closed(&self, path: &Path) -> Result<Option<T>, Unreadable> {
        let bytes = match fsio::read_capped_nofollow(path, self.cap) {
            Ok(bytes) => bytes,
            Err(CappedReadError::NotFound) => return Ok(None),
            Err(err) => return Err(self.unreadable(path, UnreadableKind::Read(err))),
        };
        let mut fields = match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(fields)) => fields,
            Ok(_) => {
                return Err(self.unreadable(
                    path,
                    UnreadableKind::Unversioned("the document is not a JSON object".to_string()),
                ));
            }
            Err(err) => {
                return Err(self.unreadable(path, UnreadableKind::Unversioned(err.to_string())));
            }
        };
        let version = match fields.remove(VERSION_FIELD) {
            Some(found) => found
                .as_u64()
                .ok_or_else(|| format!("`v` is {found}, not a version number")),
            None => Err("missing field `v`".to_string()),
        }
        .map_err(|err| self.unreadable(path, UnreadableKind::Unversioned(err)))?;
        if version != self.store.version {
            return Err(self.unreadable(path, UnreadableKind::Version(version)));
        }
        serde_json::from_value(Value::Object(fields))
            .map(Some)
            .map_err(|err| self.unreadable(path, UnreadableKind::Malformed(err.to_string())))
    }

    /// Writes `doc` to `path` through `fsio::write_atomically`, so a failed save leaves
    /// the previous file whole and a symlink at `path` is refused.
    pub(crate) fn save(&self, path: &Path, doc: &T) -> Result<()> {
        let not_written = || {
            format!(
                "Mesh {} '{}' was not written",
                self.store.store,
                path.display()
            )
        };
        let fields = match serde_json::to_value(doc).with_context(not_written)? {
            Value::Object(fields) => fields,
            _ => bail!(
                "{}: a {} must be a JSON object",
                not_written(),
                self.store.record
            ),
        };
        if fields.contains_key(VERSION_FIELD) {
            bail!(
                "{}: a {} must not have a field of its own named `v`",
                not_written(),
                self.store.record
            );
        }
        let mut envelope = Map::with_capacity(fields.len() + 1);
        envelope.insert(VERSION_FIELD.to_string(), self.store.version.into());
        envelope.extend(fields);
        let bytes =
            serde_json::to_vec_pretty(&Value::Object(envelope)).with_context(not_written)?;
        if bytes.len() as u64 > self.cap {
            bail!(
                "{}: it would be {} bytes, over the {}-byte limit it is read back under",
                not_written(),
                bytes.len(),
                self.cap
            );
        }
        fsio::write_atomically(path, &bytes)
    }

    fn unreadable(&self, path: &Path, kind: UnreadableKind) -> Unreadable {
        let store = &self.store;
        let refusal = match &kind {
            UnreadableKind::Read(err) => format!(
                "Mesh {} '{}' could not be read: {err}. {}",
                store.store,
                path.display(),
                store.remedy.sentence()
            ),
            // `schema::unversioned_refusal` names a `version` field; these files call it `v`.
            UnreadableKind::Unversioned(err) => format!(
                "Mesh {} '{}' has no readable `v` field ({err}), so its shape is unknown; this Coyote writes version {}. {}",
                store.store,
                path.display(),
                store.version,
                store.remedy.sentence()
            ),
            UnreadableKind::Version(found) => store.version_refusal(path, None, *found),
            UnreadableKind::Malformed(err) => store.malformed_refusal(path, None, err),
        };
        Unreadable { kind, refusal }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::test_support::TempDir;
    use serde::Deserialize;
    use std::fs;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct TestDoc {
        tasks: Vec<String>,
    }

    const TEST_DOC: VersionedDoc<TestDoc> = VersionedDoc::new(
        "test queue",
        "test queue",
        Remedy::UserFile("holds the queued tasks"),
        64,
    );

    fn doc() -> TestDoc {
        TestDoc {
            tasks: vec!["first".to_string(), "second".to_string()],
        }
    }

    fn refused(path: &Path) -> Unreadable {
        match TEST_DOC.load_fail_closed(path) {
            Ok(loaded) => panic!("'{}' must be refused, loaded {loaded:?}", path.display()),
            Err(unreadable) => unreadable,
        }
    }

    fn refused_content(tag: &str, content: &[u8]) -> Unreadable {
        let tmp = TempDir::new(tag);
        let path = tmp.path.join("queue.json");
        fs::write(&path, content).unwrap();
        let unreadable = refused(&path);
        let text = unreadable.to_string();
        assert!(text.contains(&path.display().to_string()), "{text}");
        assert!(text.ends_with("it holds the queued tasks."), "{text}");
        unreadable
    }

    #[test]
    fn a_saved_document_reloads_equal_under_its_version() {
        let tmp = TempDir::new("versioned-doc-round-trip");
        let path = tmp.path.join("work").join("queue.json");

        TEST_DOC.save(&path, &doc()).unwrap();

        assert_eq!(TEST_DOC.load_fail_closed(&path).unwrap(), Some(doc()));
        let written: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            written,
            serde_json::json!({"v": 1, "tasks": ["first", "second"]})
        );
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn a_missing_file_loads_as_no_document() {
        let tmp = TempDir::new("versioned-doc-missing");
        assert_eq!(
            TEST_DOC
                .load_fail_closed(&tmp.path.join("queue.json"))
                .unwrap(),
            None
        );
    }

    #[test]
    fn corrupt_json_is_unversioned() {
        for content in [&b"{\"v\": 1, \"tasks\": ["[..], b"not json", b"[1]"] {
            let unreadable = refused_content("versioned-doc-corrupt", content);
            assert!(
                matches!(unreadable.kind, UnreadableKind::Unversioned(_)),
                "{unreadable:?}"
            );
            assert!(
                unreadable.to_string().contains("no readable `v` field"),
                "{unreadable}"
            );
        }
    }

    #[test]
    fn a_missing_or_non_integer_v_is_unversioned() {
        for content in [
            &br#"{"tasks": []}"#[..],
            br#"{"v": "1", "tasks": []}"#,
            br#"{"v": 1.5, "tasks": []}"#,
            br#"{"v": -1, "tasks": []}"#,
        ] {
            let unreadable = refused_content("versioned-doc-unversioned", content);
            assert!(
                matches!(unreadable.kind, UnreadableKind::Unversioned(_)),
                "{unreadable:?}"
            );
        }
    }

    #[test]
    fn a_version_other_than_this_builds_is_refused_by_its_version() {
        for found in [0, 2] {
            let content = format!(r#"{{"v": {found}, "tasks": []}}"#);
            let unreadable = refused_content("versioned-doc-version", content.as_bytes());
            assert!(
                matches!(unreadable.kind, UnreadableKind::Version(v) if v == found),
                "{unreadable:?}"
            );
            assert!(
                unreadable.to_string().contains(&format!(
                    "is version {found} but this Coyote writes version 1"
                )),
                "{unreadable}"
            );
        }
    }

    #[test]
    fn a_this_version_document_that_is_not_the_type_is_malformed() {
        for content in [
            &br#"{"v": 1, "tasks": [], "extra": true}"#[..],
            br#"{"v": 1, "tasks": "first"}"#,
            br#"{"v": 1}"#,
        ] {
            let unreadable = refused_content("versioned-doc-malformed", content);
            assert!(
                matches!(unreadable.kind, UnreadableKind::Malformed(_)),
                "{unreadable:?}"
            );
            assert!(
                unreadable
                    .to_string()
                    .contains("is not a version-1 test queue"),
                "{unreadable}"
            );
        }
    }

    #[test]
    fn a_file_over_the_cap_is_refused_and_one_at_the_cap_reads() {
        let at_cap = format!(r#"{{"v": 1, "tasks": ["{}"]}}"#, "x".repeat(41));
        assert_eq!(at_cap.len(), 64);
        let tmp = TempDir::new("versioned-doc-cap");
        let path = tmp.path.join("queue.json");
        fs::write(&path, &at_cap).unwrap();
        assert_eq!(
            TEST_DOC.load_fail_closed(&path).unwrap(),
            Some(TestDoc {
                tasks: vec!["x".repeat(41)]
            })
        );

        let over = format!(r#"{{"v": 1, "tasks": ["{}"]}}"#, "x".repeat(42));
        let unreadable = refused_content("versioned-doc-over-cap", over.as_bytes());
        assert!(
            matches!(
                unreadable.kind,
                UnreadableKind::Read(CappedReadError::TooLarge { cap: 64 })
            ),
            "{unreadable:?}"
        );
    }

    #[test]
    fn a_document_over_the_cap_is_not_written() {
        let tmp = TempDir::new("versioned-doc-save-over-cap");
        let path = tmp.path.join("queue.json");
        let big = TestDoc {
            tasks: vec!["x".repeat(64)],
        };

        let err = TEST_DOC.save(&path, &big).unwrap_err().to_string();

        assert!(err.contains("over the 64-byte limit"), "{err}");
        assert!(!path.exists());
    }

    #[test]
    fn a_directory_at_the_path_is_refused() {
        let tmp = TempDir::new("versioned-doc-directory");
        let unreadable = refused(&tmp.path);
        assert!(
            matches!(
                unreadable.kind,
                UnreadableKind::Read(CappedReadError::NotAFile | CappedReadError::Io(_))
            ),
            "{unreadable:?}"
        );
    }

    #[test]
    fn a_save_that_cannot_reach_its_path_leaves_nothing_behind() {
        let tmp = TempDir::new("versioned-doc-blocked");
        let blocked = tmp.path.join("file-not-dir");
        fs::write(&blocked, b"kept").unwrap();

        assert!(TEST_DOC.save(&blocked.join("queue.json"), &doc()).is_err());

        assert_eq!(fs::read(&blocked).unwrap(), b"kept");
        assert_eq!(fs::read_dir(&tmp.path).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_at_the_path_is_refused_on_load_and_save_and_its_target_kept() {
        let tmp = TempDir::new("versioned-doc-symlink");
        let target = tmp.path.join("target.json");
        fs::write(&target, br#"{"v": 1, "tasks": []}"#).unwrap();
        let linked = tmp.path.join("queue.json");
        std::os::unix::fs::symlink(&target, &linked).unwrap();

        let unreadable = refused(&linked);
        assert!(
            matches!(
                unreadable.kind,
                UnreadableKind::Read(CappedReadError::Symlink)
            ),
            "{unreadable:?}"
        );
        assert!(TEST_DOC.save(&linked, &doc()).is_err());

        assert_eq!(fs::read(&target).unwrap(), br#"{"v": 1, "tasks": []}"#);
        assert!(
            fs::symlink_metadata(&linked)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_dir(&tmp.path).unwrap().count(),
            2,
            "no temp is left"
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn a_saved_file_is_0600_under_any_umask() {
        use std::os::unix::fs::PermissionsExt;
        let _umask = crate::testing::UmaskGuard::zero();
        let tmp = TempDir::new("versioned-doc-owner-only");
        let path = tmp.path.join("queue.json");

        TEST_DOC.save(&path, &doc()).unwrap();

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn a_document_that_is_no_object_or_has_its_own_v_is_not_written() {
        #[derive(Serialize, Deserialize)]
        struct Bare(u8);
        #[derive(Serialize, Deserialize)]
        struct Clashing {
            v: u8,
        }
        let tmp = TempDir::new("versioned-doc-not-object");
        let path = tmp.path.join("doc.json");

        let bare: VersionedDoc<Bare> = VersionedDoc::new("test", "test", Remedy::Cache, 64);
        let err = bare.save(&path, &Bare(1)).unwrap_err().to_string();
        assert!(err.contains("must be a JSON object"), "{err}");

        let clashing: VersionedDoc<Clashing> = VersionedDoc::new("test", "test", Remedy::Cache, 64);
        let err = clashing
            .save(&path, &Clashing { v: 1 })
            .unwrap_err()
            .to_string();
        assert!(err.contains("named `v`"), "{err}");
        assert!(!path.exists());
    }
}
