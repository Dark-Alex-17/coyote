//! The one versioning discipline every mesh on-disk store follows. Each store carries a
//! `version` per file or per line; a reader probes it before any other field and refuses
//! the whole store, never one record, when it is not the version this build writes. The
//! one exception is the instance registry, which sets a file an older build wrote aside
//! and starts afresh instead of refusing it. The message builders here are pure so every
//! store's refusal reads the same and the tests that pin the wording have one place to
//! look.

use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::path::Path;

/// The `version` field alone. Read first so a store from another layout is refused by its
/// version rather than by whatever field that layout added or dropped.
#[derive(Deserialize)]
pub(crate) struct VersionProbe {
    pub version: u64,
}

/// What the person can do about a store this build refuses. The remedy differs by what
/// the file is worth, not by why it was refused.
#[derive(Clone, Copy)]
pub(crate) enum Remedy {
    /// The file is cache: moving it aside loses nothing.
    Cache,
    /// The file is the user's own. The text says what it holds, so they can judge what
    /// moving it aside costs.
    UserFile(&'static str),
}

impl Remedy {
    pub(crate) fn sentence(self) -> String {
        match self {
            Self::Cache => "It is cache: move the file aside to start fresh.".to_string(),
            Self::UserFile(holds) => {
                format!("Fix the file or move the file aside to start fresh; it {holds}.")
            }
        }
    }
}

fn subject(store: &str, path: &Path, line: Option<usize>) -> String {
    match line {
        Some(line) => format!("Mesh {store} '{}' line {line}", path.display()),
        None => format!("Mesh {store} '{}'", path.display()),
    }
}

pub(crate) fn version_refusal(
    store: &str,
    path: &Path,
    line: Option<usize>,
    found: u64,
    expected: u64,
    remedy: Remedy,
) -> String {
    debug_assert_ne!(found, expected);
    let cause = if found < expected {
        format!("It predates this layout and no migration exists for versions before {expected}.")
    } else {
        "A newer Coyote wrote it: upgrade Coyote to read it.".to_string()
    };
    format!(
        "{} is version {found} but this Coyote writes version {expected}. {cause} {}",
        subject(store, path, line),
        remedy.sentence()
    )
}

/// The predicate every unversioned refusal shares, whether the store refuses outright or
/// sets the file aside with this as its cause.
pub(crate) fn unversioned_cause(expected: u64) -> String {
    format!(
        "has no readable `version` field, so its shape is unknown; this Coyote writes version {expected}"
    )
}

/// The refusal for a store whose version cannot be read at all, which leaves its shape
/// unknown: nothing about it can be trusted, not even that it is a store.
pub(crate) fn unversioned_refusal(
    store: &str,
    path: &Path,
    line: Option<usize>,
    expected: u64,
    remedy: Remedy,
) -> String {
    format!(
        "{} {}. {}",
        subject(store, path, line),
        unversioned_cause(expected),
        remedy.sentence()
    )
}

/// The syntax a store's document is written in.
#[derive(Clone, Copy)]
pub(crate) enum Format {
    Json,
    Yaml,
}

/// `bytes` as a `T` in `format`; the error is the parser's own text. JSON is read from the
/// bytes, not a `str`, so a file that is not UTF-8 fails where the parser finds it.
pub(crate) fn parse_document<T: DeserializeOwned>(
    bytes: &[u8],
    format: Format,
) -> Result<T, String> {
    match format {
        Format::Json => serde_json::from_slice(bytes).map_err(|err| err.to_string()),
        Format::Yaml => serde_yaml::from_slice(bytes).map_err(|err| err.to_string()),
    }
}

/// One store, whole-file or one record per line: the nouns its text names it by, the
/// version this build writes and what the person can do about a file it refuses.
#[derive(Clone, Copy)]
pub(crate) struct Store {
    /// The subject of a refusal, "Mesh {store} '<path>'".
    pub store: &'static str,
    /// What a document or line of this store is, "is not a version-N {record}".
    pub record: &'static str,
    pub version: u64,
    pub remedy: Remedy,
}

/// Why `Store::decode_versioned` gave no document. Each store decides what a case costs:
/// a refusal, or setting the file aside.
pub(crate) enum Undecoded {
    /// The `version` field could not be read; the parser's error.
    Unversioned(String),
    /// A readable version other than the one this build writes.
    Version(u64),
    /// This build's version, but not this build's shape; the parser's error.
    Malformed(String),
}

impl Store {
    /// Probes the version, as `VersionProbe` explains, before reading the whole document.
    pub(crate) fn decode_versioned<T: DeserializeOwned>(
        &self,
        bytes: &[u8],
        format: Format,
    ) -> Result<T, Undecoded> {
        let probe: VersionProbe = parse_document(bytes, format).map_err(Undecoded::Unversioned)?;
        if probe.version != self.version {
            return Err(Undecoded::Version(probe.version));
        }
        parse_document(bytes, format).map_err(Undecoded::Malformed)
    }

    pub(crate) fn version_refusal(&self, path: &Path, line: Option<usize>, found: u64) -> String {
        version_refusal(self.store, path, line, found, self.version, self.remedy)
    }

    pub(crate) fn unversioned_cause(&self) -> String {
        unversioned_cause(self.version)
    }

    /// The unversioned cause followed by the parser's error, for a store that sets the
    /// file aside rather than refusing it.
    pub(crate) fn unversioned_cause_with(&self, err: &str) -> String {
        format!("{}: {err}", self.unversioned_cause())
    }

    pub(crate) fn unversioned_refusal(&self, path: &Path, line: Option<usize>) -> String {
        unversioned_refusal(self.store, path, line, self.version, self.remedy)
    }

    /// The predicate for a document of this build's version that does not parse, for a
    /// store that keeps the parser's error apart from it.
    pub(crate) fn malformed_cause(&self) -> String {
        format!("is not a version-{} {}", self.version, self.record)
    }

    /// The predicate for a document of this build's version that does not parse, whether
    /// the store refuses it or sets the file aside with this as its cause.
    pub(crate) fn not_this_version(&self, err: &str) -> String {
        format!("{}: {err}", self.malformed_cause())
    }

    pub(crate) fn malformed_refusal(&self, path: &Path, line: Option<usize>, err: &str) -> String {
        format!(
            "{} {}. {}",
            subject(self.store, path, line),
            self.not_this_version(err),
            self.remedy.sentence()
        )
    }

    /// `malformed_refusal` without the parser's error, for a store that carries that
    /// error as the cause beneath the refusal.
    pub(crate) fn malformed_context(&self, path: &Path, line: Option<usize>) -> String {
        format!(
            "{} {}. {}",
            subject(self.store, path, line),
            self.malformed_cause(),
            self.remedy.sentence()
        )
    }
}

/// Every type serde reads from a mesh store, by file. A type missing here is one the
/// version discipline does not cover, so the list is the contract, not a mirror.
#[cfg(test)]
pub(crate) const ON_DISK_STRUCTS: &[(&str, &[&str])] = &[
    (
        "trust/file.rs",
        &[
            "TrustFile",
            "IdentityEntry",
            "DestinationEntry",
            "KeyChanged",
            "OverlayEntry",
            "DelegationGrant",
            "DelegationKind",
        ],
    ),
    ("people.rs", &["PersonEntry", "SessionNames"]),
    ("knocks.rs", &["KnockRecord"]),
    (
        "pending.rs",
        &[
            "PendingRecord",
            "InboundRecord",
            "EscalationClass",
            "SteerMark",
            "SteerProposal",
            "SteerPart",
        ],
    ),
    ("message/wire.rs", &["PeerMessage", "Part"]),
    ("identity.rs", &["Predecessor"]),
    ("peers.rs", &["PeerTableFile", "PeerRecord"]),
    ("protocol.rs", &["Compatibility"]),
    (
        "sent_threads.rs",
        &["SentThreadsFile", "SentRecipientsFile", "SentRecipient"],
    ),
    ("card_refusals.rs", &["CardRefusalsFile"]),
    ("instances.rs", &["InstancesFile", "InstanceRow"]),
    (
        "propagation_fetch.rs",
        &[
            "StoreFile",
            "SeenRecord",
            "DeliveredRecord",
            "DeferredRecord",
            "CursorRecord",
        ],
    ),
    (
        "propagation_nodes.rs",
        &["PropagationNodeFile", "StoredNode"],
    ),
    (
        "shares.rs",
        &["SharesFile", "AllowEntry", "DenyEntry", "OverrideEntry"],
    ),
    ("grants.rs", &["GrantRecord", "GrantedPath"]),
    ("artifact_grants.rs", &["ArtifactGrantRecord"]),
    ("invites.rs", &["InviteRecord"]),
    ("connects.rs", &["ConnectRecord"]),
    ("rnsd_writes.rs", &["RnsdWriteRecord"]),
    ("steering/review.rs", &["ReviewRecord"]),
    (
        "envoy_sessions.rs",
        &[
            "EnvoySessionFile",
            "EnvoyTurn",
            "EnvoySessionIndex",
            "EnvoySessionEntry",
        ],
    ),
    ("work/grant.rs", &["WorkGrant", "BudgetOverrides"]),
    (
        "work/sessions.rs",
        &["WorkSessionsFile", "WorkSessionRecord"],
    ),
    (
        "work/task.rs",
        &["TaskRecord", "TaskState", "TerminalOutcome", "TaskUsage"],
    ),
    ("work/queue.rs", &["QueueDoc"]),
    ("work/input.rs", &["TaskInput"]),
    ("work/artifacts.rs", &["ArtifactIndexFile", "ArtifactRow"]),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source_scan;
    use std::path::PathBuf;

    /// Types that derive `Deserialize` but need no `deny_unknown_fields`: a fieldless enum
    /// has no field map for an unknown key to hide in, and the probe is lenient by design.
    const EXEMPT: &[(&str, &str)] = &[
        // Reads `version` alone from a document whose other fields are unknown on purpose.
        ("schema.rs", "VersionProbe"),
        // Fieldless enums, serialized as bare strings.
        ("pending.rs", "PendingState"),
        ("pending.rs", "InboundKind"),
        ("pending.rs", "CorrelationKind"),
        ("pending.rs", "SentBy"),
        ("message/wire.rs", "PeerKind"),
        ("message/wire.rs", "PeerVia"),
        ("message/wire.rs", "Disposition"),
        ("envoy_sessions.rs", "EnvoyRole"),
        // Card profile descriptors: the spec has unknown keys ignored.
        ("work/fields.rs", "ProfileDescriptor"),
        ("work/fields.rs", "ParamDescriptor"),
        // A fieldless enum, serialized as a bare string.
        ("work/fields.rs", "ParamType"),
        ("invites.rs", "InviteScope"),
        // The public node directory and its bundled copy take fields from other writers.
        ("public_nodes.rs", "Directory"),
        ("public_nodes.rs", "DirectoryRow"),
        ("public_nodes.rs", "Snapshot"),
        ("public_nodes.rs", "SnapshotNode"),
        ("steering/review.rs", "AnsweredBy"),
        ("steering/review.rs", "Disposition"),
    ];

    /// The name a `struct`/`enum` line declares, with any generics, tuple body or brace
    /// trimmed off.
    fn declared_type(line: &str) -> Option<&str> {
        let mut words = line
            .split_whitespace()
            .skip_while(|word| word.starts_with("pub"));
        if !matches!(words.next(), Some("struct" | "enum")) {
            return None;
        }
        let word = words.next()?;
        let end = word
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(word.len());
        Some(&word[..end]).filter(|name| !name.is_empty())
    }

    /// Each type the production code at `path` declares, beside the attributes above its
    /// declaring line (`source_scan::attributes_start`), doc comments not among them.
    fn declarations(path: &Path) -> Vec<(String, String)> {
        let code = source_scan::production_code(path).join("\n");
        let mut found = Vec::new();
        let mut at = 0;
        for line in code.split('\n') {
            if let Some(name) = declared_type(line) {
                let start = source_scan::attributes_start(&code, at);
                found.push((name.to_string(), code[start..at].to_string()));
            }
            at += line.len() + 1;
        }
        found
    }

    #[test]
    fn declarations_pair_each_type_with_its_attributes_and_skip_test_modules() {
        let tmp = crate::mesh::test_support::TempDir::new("schema-declarations");
        let path = tmp.path.join("store.rs");
        std::fs::write(
            &path,
            "#[cfg(test)]\nuse x::Y;\n\n/// Read from disk.\n#[derive(Deserialize)]\n#[serde(\n    deny_unknown_fields,\n)]\npub(crate) struct Stored {\n    x: u8,\n}\n#[cfg(test)]\nmod tests {\n    #[derive(Deserialize)]\n    struct OnlyInTests;\n}\nenum Late { A }\n",
        )
        .unwrap();
        assert_eq!(
            declarations(&path),
            [
                (
                    "Stored".to_string(),
                    "#[derive(Deserialize)]\n#[serde(\n    deny_unknown_fields,\n)]\n".to_string()
                ),
                ("Late".to_string(), String::new()),
            ]
        );
    }

    #[test]
    fn every_on_disk_struct_rejects_unknown_fields() {
        let mesh = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("mesh");
        for (file, names) in ON_DISK_STRUCTS {
            let declared = declarations(&mesh.join(file));
            for name in *names {
                let (_, attributes) = declared
                    .iter()
                    .find(|(declared, _)| declared == name)
                    .unwrap_or_else(|| panic!("src/mesh/{file} declares no struct or enum {name}"));
                assert!(
                    attributes.contains("deny_unknown_fields"),
                    "src/mesh/{file}: {name} is read from disk but does not carry #[serde(deny_unknown_fields)]"
                );
            }
        }
    }

    /// Test code is not read, so a fixture type a test module derives `Deserialize` on
    /// needs no entry; a file declared under `#[cfg(test)]` is test code as a whole.
    #[test]
    fn every_deserializable_mesh_type_is_classified() {
        let mesh = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("mesh");
        let mut unclassified = Vec::new();
        let mut classified = Vec::new();
        for path in source_scan::rust_files(&[&mesh]) {
            let file = source_scan::relative_to(&mesh, &path);
            for (name, attributes) in declarations(&path) {
                if !attributes.contains("Deserialize") {
                    continue;
                }
                let on_disk = ON_DISK_STRUCTS
                    .iter()
                    .any(|(f, names)| *f == file && names.contains(&name.as_str()));
                let exempt = EXEMPT.iter().any(|(f, n)| *f == file && *n == name);
                if on_disk || exempt {
                    classified.push((file.clone(), name));
                } else {
                    unclassified.push(format!("src/mesh/{file} {name}"));
                }
            }
        }
        assert!(
            unclassified.is_empty(),
            "types deriving Deserialize that are neither in ON_DISK_STRUCTS nor EXEMPT: {unclassified:#?}"
        );
        let listed: Vec<(&str, &str)> = ON_DISK_STRUCTS
            .iter()
            .flat_map(|(file, names)| names.iter().map(move |name| (*file, *name)))
            .chain(EXEMPT.iter().copied())
            .collect();
        let unseen: Vec<&(&str, &str)> = listed
            .iter()
            .filter(|(file, name)| !classified.iter().any(|(f, n)| f == file && n == name))
            .collect();
        assert!(
            unseen.is_empty(),
            "the scan reaches every listed type deriving Deserialize; not seen: {unseen:?}"
        );
    }

    /// Every `_VERSION` constant the mesh production code declares, of any type and
    /// visibility, is a store version pinned here or a listed non-store constant: a wire
    /// schema version, which `mesh::pins` holds with the wire constants, the protocol
    /// version, or a name that only ends in the word. A new store's version cannot ship
    /// unpinned.
    #[test]
    fn every_on_disk_store_version_is_pinned() {
        let versions = [
            (
                "TRUST_FILE_VERSION",
                crate::mesh::trust::TRUST_FILE_VERSION,
                2,
            ),
            (
                "KNOCK_RECORD_VERSION",
                crate::mesh::knocks::KNOCK_RECORD_VERSION,
                2,
            ),
            (
                "PENDING_RECORD_VERSION",
                crate::mesh::pending::PENDING_RECORD_VERSION,
                2,
            ),
            (
                "INBOUND_RECORD_VERSION",
                crate::mesh::pending::INBOUND_RECORD_VERSION,
                2,
            ),
            (
                "PREDECESSOR_RECORD_VERSION",
                crate::mesh::identity::PREDECESSOR_RECORD_VERSION,
                1,
            ),
            (
                "PEER_TABLE_VERSION",
                crate::mesh::peers::PEER_TABLE_VERSION,
                2,
            ),
            (
                "SENT_THREADS_VERSION",
                crate::mesh::sent_threads::SENT_THREADS_VERSION,
                1,
            ),
            (
                "SENT_RECIPIENTS_VERSION",
                crate::mesh::sent_threads::SENT_RECIPIENTS_VERSION,
                1,
            ),
            (
                "CARD_REFUSALS_VERSION",
                crate::mesh::card_refusals::CARD_REFUSALS_VERSION,
                1,
            ),
            (
                "INSTANCES_VERSION",
                crate::mesh::instances::INSTANCES_VERSION,
                2,
            ),
            (
                "PROPAGATION_STORE_VERSION",
                crate::mesh::propagation_fetch::PROPAGATION_STORE_VERSION,
                1,
            ),
            (
                "PROPAGATION_NODE_TABLE_VERSION",
                crate::mesh::propagation_nodes::PROPAGATION_NODE_TABLE_VERSION,
                1,
            ),
            (
                "SHARES_FILE_VERSION",
                crate::mesh::shares::SHARES_FILE_VERSION,
                1,
            ),
            (
                "GRANT_RECORD_VERSION",
                crate::mesh::grants::GRANT_RECORD_VERSION,
                1,
            ),
            (
                "ARTIFACT_GRANT_RECORD_VERSION",
                crate::mesh::artifact_grants::ARTIFACT_GRANT_RECORD_VERSION,
                1,
            ),
            (
                "ENVOY_SESSION_VERSION",
                crate::mesh::envoy_sessions::ENVOY_SESSION_VERSION,
                1,
            ),
            (
                "ENVOY_SESSION_INDEX_VERSION",
                crate::mesh::envoy_sessions::ENVOY_SESSION_INDEX_VERSION,
                1,
            ),
            (
                "WORK_STORE_VERSION",
                crate::mesh::work::store::WORK_STORE_VERSION,
                1,
            ),
            (
                "INVITE_RECORD_VERSION",
                crate::mesh::invites::INVITE_RECORD_VERSION,
                1,
            ),
            (
                "CONNECT_RECORD_VERSION",
                crate::mesh::connects::CONNECT_RECORD_VERSION,
                1,
            ),
            (
                "STEER_REVIEW_RECORD_VERSION",
                crate::mesh::steering::review::STEER_REVIEW_RECORD_VERSION,
                1,
            ),
            (
                "RNSD_WRITE_RECORD_VERSION",
                crate::mesh::rnsd_writes::RNSD_WRITE_RECORD_VERSION,
                1,
            ),
        ];
        for (name, version, pinned) in versions {
            assert_eq!(
                version, pinned,
                "{name} moved: a bump ships a migration or a refusal"
            );
        }

        const NON_STORE_VERSIONS: [&str; 6] = [
            "PEER_WIRE_VERSION",
            "STATUS_CARD_VERSION",
            "MESH_PROTOCOL_VERSION",
            "PEER_PROTOCOL_VERSION",
            "UNSUPPORTED_VERSION",
            "CODE_VERSION",
        ];
        let declared_version = |line: &str| {
            let mut words = line
                .split_whitespace()
                .skip_while(|word| word.starts_with("pub"));
            if words.next() != Some("const") {
                return None;
            }
            let name = words.next()?.split(':').next()?;
            name.ends_with("_VERSION").then(|| name.to_string())
        };
        let mesh = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("mesh");
        let (mut declared, mut unpinned) = (Vec::new(), Vec::new());
        for path in source_scan::rust_files(&[&mesh]) {
            for (index, line) in source_scan::production_code(&path).iter().enumerate() {
                let Some(name) = declared_version(line) else {
                    continue;
                };
                let known = versions.iter().any(|(pinned, _, _)| *pinned == name)
                    || NON_STORE_VERSIONS.contains(&name.as_str());
                if !known {
                    let file = source_scan::crate_relative(&path);
                    unpinned.push(format!("{file}:{} {name}", index + 1));
                }
                declared.push(name);
            }
        }
        assert!(
            unpinned.is_empty(),
            "pin each store version here, or list a non-store constant in NON_STORE_VERSIONS: {unpinned:?}"
        );
        let unseen: Vec<&str> = versions
            .iter()
            .map(|(name, _, _)| *name)
            .chain(NON_STORE_VERSIONS)
            .filter(|name| !declared.iter().any(|declared| declared == name))
            .collect();
        assert!(
            unseen.is_empty(),
            "the scan reaches every pinned version's declaration; not seen: {unseen:?}"
        );
    }

    /// Every `Store` constant in the mesh, by file, name and the version constant it
    /// reads at.
    const STORES: &[(&str, &str, &str)] = &[
        (
            "artifact_grants.rs",
            "ARTIFACT_GRANT_STORE",
            "ARTIFACT_GRANT_RECORD_VERSION",
        ),
        (
            "card_refusals.rs",
            "CARD_REFUSALS_STORE",
            "CARD_REFUSALS_VERSION",
        ),
        ("connects.rs", "CONNECT_STORE", "CONNECT_RECORD_VERSION"),
        (
            "envoy_sessions.rs",
            "ENVOY_SESSION_STORE",
            "ENVOY_SESSION_VERSION",
        ),
        (
            "envoy_sessions.rs",
            "ENVOY_SESSION_INDEX_STORE",
            "ENVOY_SESSION_INDEX_VERSION",
        ),
        ("grants.rs", "GRANT_STORE", "GRANT_RECORD_VERSION"),
        (
            "identity.rs",
            "PREDECESSORS_STORE",
            "PREDECESSOR_RECORD_VERSION",
        ),
        ("instances.rs", "INSTANCES_STORE", "INSTANCES_VERSION"),
        ("invites.rs", "INVITE_STORE", "INVITE_RECORD_VERSION"),
        ("knocks.rs", "KNOCK_STORE", "KNOCK_RECORD_VERSION"),
        ("peers.rs", "PEER_TABLE_STORE", "PEER_TABLE_VERSION"),
        ("pending.rs", "INBOUND_STORE", "INBOUND_RECORD_VERSION"),
        ("pending.rs", "PENDING_STORE", "PENDING_RECORD_VERSION"),
        (
            "propagation_fetch.rs",
            "PROPAGATION_STORE",
            "PROPAGATION_STORE_VERSION",
        ),
        (
            "propagation_nodes.rs",
            "PROPAGATION_NODE_TABLE_STORE",
            "PROPAGATION_NODE_TABLE_VERSION",
        ),
        (
            "rnsd_writes.rs",
            "RNSD_WRITES_STORE",
            "RNSD_WRITE_RECORD_VERSION",
        ),
        ("shares.rs", "SHARES_STORE", "SHARES_FILE_VERSION"),
        (
            "steering/review.rs",
            "STEER_REVIEW_STORE",
            "STEER_REVIEW_RECORD_VERSION",
        ),
        ("trust/file.rs", "TRUST_STORE", "TRUST_FILE_VERSION"),
    ];

    /// Each `: Store =` constant the production code under `src/mesh` declares, as its
    /// file, its name and the constant its `version` field names.
    fn declared_stores() -> Vec<(String, String, String)> {
        let mesh = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("mesh");
        let mut found = Vec::new();
        for path in source_scan::rust_files(&[&mesh]) {
            let file = source_scan::relative_to(&mesh, &path);
            let code = source_scan::production_code(&path).join("\n");
            for (at, _) in code.match_indices(": Store =") {
                let name = code[..at].split_whitespace().last().unwrap_or_default();
                let literal = at + ": Store = Store ".len();
                let body = code
                    .get(at..literal)
                    .filter(|head| *head == ": Store = Store ")
                    .and_then(|_| source_scan::braced_body(&code, literal))
                    .unwrap_or_else(|| {
                        panic!("src/mesh/{file} {name}: write the `Store` out as a literal")
                    });
                let version = body
                    .lines()
                    .find_map(|line| line.trim().strip_prefix("version:"))
                    .map(|version| version.trim().trim_end_matches(','))
                    .unwrap_or_else(|| panic!("src/mesh/{file} {name} names no `version`"));
                found.push((file.clone(), name.to_string(), version.to_string()));
            }
        }
        found.sort();
        found
    }

    /// A `Store` constant is a whole-file store: its file holds types read from disk, so
    /// it is in `ON_DISK_STRUCTS`, and the version it reads at is pinned.
    #[test]
    fn every_store_constant_is_on_disk_and_pinned() {
        let mut listed: Vec<(String, String, String)> = STORES
            .iter()
            .map(|(file, name, version)| (file.to_string(), name.to_string(), version.to_string()))
            .collect();
        listed.sort();
        assert_eq!(
            declared_stores(),
            listed,
            "list every `Store` constant in STORES"
        );
        let schema =
            source_scan::code(&Path::new(env!("CARGO_MANIFEST_DIR")).join(file!())).join("\n");
        // The conformance vectors count the pin test's `fn` header in this module, so
        // the header is not spelled out here.
        let pin_test = "every_on_disk_store_version_is_pinned";
        let pin = schema
            .find(&format!("fn {pin_test}"))
            .expect("the pin test is gone");
        let open = pin + schema[pin..].find('{').expect("the pin test has no body");
        let pinned = source_scan::braced_body(&schema, open).expect("the pin test never closes");
        for (file, name, version) in STORES {
            assert!(
                ON_DISK_STRUCTS.iter().any(|(listed, _)| listed == file),
                "src/mesh/{file} declares {name}, but ON_DISK_STRUCTS does not list the file"
            );
            assert!(
                pinned.contains(&format!("\"{version}\"")),
                "{name} reads at {version}, which {pin_test} does not pin"
            );
        }
    }

    #[test]
    fn a_newer_version_asks_for_an_upgrade_and_names_both_versions() {
        let path = PathBuf::from("/tmp/mesh/knocks.jsonl");
        let text = version_refusal("knock cache", &path, Some(3), 2, 1, Remedy::Cache);

        assert!(text.contains(&path.display().to_string()), "{text}");
        assert!(text.contains("line 3"), "{text}");
        assert!(text.contains("version 2"), "{text}");
        assert!(text.contains("version 1"), "{text}");
        assert!(text.contains("upgrade Coyote"), "{text}");
        assert!(text.contains("move the file aside"), "{text}");
        assert!(!text.contains("no migration"), "{text}");
    }

    #[test]
    fn an_older_version_says_no_migration_exists_and_names_the_baseline() {
        let path = PathBuf::from("/tmp/mesh/trust.yaml");
        let text = version_refusal(
            "trust list",
            &path,
            None,
            0,
            1,
            Remedy::UserFile("is the trust list, and a fresh one trusts nobody"),
        );

        assert!(text.contains(&path.display().to_string()), "{text}");
        assert!(!text.contains("line"), "{text}");
        assert!(text.contains("version 0"), "{text}");
        assert!(text.contains("version 1"), "{text}");
        assert!(
            text.contains("no migration exists for versions before 1"),
            "{text}"
        );
        assert!(text.contains("move the file aside"), "{text}");
        assert!(text.contains("trusts nobody"), "{text}");
        assert!(!text.contains("upgrade Coyote"), "{text}");
    }

    #[test]
    fn an_unreadable_version_is_an_unknown_shape() {
        let path = PathBuf::from("/tmp/mesh/peers.json");
        let text = unversioned_refusal("peer table", &path, None, 1, Remedy::Cache);

        assert!(text.contains(&path.display().to_string()), "{text}");
        assert!(text.contains("no readable `version` field"), "{text}");
        assert!(text.contains(&unversioned_cause(1)), "{text}");
        assert!(text.contains("this Coyote writes version 1"), "{text}");
        assert!(
            text.ends_with(". It is cache: move the file aside to start fresh."),
            "{text}"
        );
    }

    const TEST_STORE: Store = Store {
        store: "test store",
        record: "test document",
        version: 1,
        remedy: Remedy::Cache,
    };

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct TestDocument {
        version: u64,
        name: String,
    }

    fn undecoded(bytes: &[u8]) -> Undecoded {
        match TEST_STORE.decode_versioned::<TestDocument>(bytes, Format::Json) {
            Ok(_) => panic!("{} must not decode", String::from_utf8_lossy(bytes)),
            Err(undecoded) => undecoded,
        }
    }

    #[test]
    fn decode_versioned_reads_a_document_of_this_version() {
        let document: TestDocument = TEST_STORE
            .decode_versioned(br#"{"version": 1, "name": "kept"}"#, Format::Json)
            .unwrap_or_else(|_| panic!("a version 1 document decodes"));
        assert_eq!((document.version, document.name.as_str()), (1, "kept"));
    }

    #[test]
    fn decode_versioned_calls_an_unreadable_version_unversioned() {
        match undecoded(br#"{"name": "kept"}"#) {
            Undecoded::Unversioned(err) => {
                assert_eq!(err, "missing field `version` at line 1 column 16")
            }
            _ => panic!("a document with no version is unversioned"),
        }
    }

    #[test]
    fn decode_versioned_reports_a_foreign_version() {
        assert!(matches!(
            undecoded(br#"{"version": 0, "name": "kept"}"#),
            Undecoded::Version(0)
        ));
    }

    #[test]
    fn decode_versioned_calls_an_unknown_field_at_this_version_malformed() {
        match undecoded(br#"{"version": 1, "name": "kept", "extra": 1}"#) {
            Undecoded::Malformed(err) => assert!(
                err.starts_with("unknown field `extra`, expected `version` or `name`"),
                "{err}"
            ),
            _ => panic!("an unknown field at this version is malformed"),
        }
    }

    #[test]
    fn decode_versioned_judges_the_version_before_the_shape() {
        assert!(matches!(
            undecoded(br#"{"version": 2, "later": true}"#),
            Undecoded::Version(2)
        ));
    }

    #[test]
    fn a_malformed_refusal_reads_in_full() {
        let path = PathBuf::from("/tmp/mesh/test.json");
        assert_eq!(
            TEST_STORE.malformed_refusal(&path, Some(4), "missing field `name`"),
            "Mesh test store '/tmp/mesh/test.json' line 4 is not a version-1 test document: missing field `name`. It is cache: move the file aside to start fresh."
        );
    }

    #[test]
    fn parse_document_reads_yaml() {
        let document: TestDocument =
            parse_document(b"version: 1\nname: kept\n", Format::Yaml).unwrap();
        assert_eq!((document.version, document.name.as_str()), (1, "kept"));
    }
}
