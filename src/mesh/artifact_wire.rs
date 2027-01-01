//! The `/artifact` request and its replies. Every reply field is peer-controlled, so each
//! decoder checks what it reads with the same rules a manifest is held to: ids through
//! `ArtifactId::parse`, kinds through `Kind::parse`, titles through `clean_title`, and
//! file bytes against the size and digest sent beside them.
#![cfg_attr(
    not(test),
    allow(dead_code, reason = "the server and client using these land later")
)]

use crate::artifacts::limits::FILE_MAX;
use crate::artifacts::manifest::{
    CheckedManifest, ManifestRule, Origin, RawFile, RawManifest, is_name,
};
use crate::artifacts::{ArtifactId, Kind, clean_title};
use crate::mesh::file_share::is_cursor_shaped;
use crate::mesh::message::{PEER_WIRE_VERSION, packed_len};
use crate::mesh::parse_rfc3339;
use crate::mesh::request::{DispatchError, MAX_REQUEST_PAYLOAD_BYTES};
use crate::mesh::wire::{Dupes, MapBuilder, MapReader};

use rmpv::Value;
use sha2::{Digest, Sha256};
use std::fmt;

pub(crate) const ARTIFACT_PATH: &str = "/artifact";
/// Most artifacts one list page carries; a reader ignores any past it.
pub(crate) const LIST_PAGE_MAX: usize = 200;

/// Why an `/artifact` body did not read. The bytes of a file never appear in one, and
/// neither does a status word the peer made up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ArtifactWireError {
    /// The peer let the request through but serves no artifacts.
    NotServed,
    /// The body is not the shape this Coyote reads; names the key that broke it.
    Malformed(&'static str),
    /// A list or manifest reply over `MAX_REQUEST_PAYLOAD_BYTES`, as re-encoded.
    TooLarge {
        len: usize,
    },
    /// File bytes over `FILE_MAX`; they were discarded.
    Oversize {
        len: usize,
    },
    Corrupt,
    UnknownStatus,
    /// The manifest the peer sent reads but breaks this rule.
    Manifest(ManifestRule),
}

impl fmt::Display for ArtifactWireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotServed => write!(f, "that session does not serve artifacts"),
            Self::Malformed(key) => {
                write!(
                    f,
                    "that session's artifact reply could not be read: `{key}`"
                )
            }
            Self::TooLarge { len } => write!(
                f,
                "that session sent a {len}-byte artifact listing or manifest, above the {MAX_REQUEST_PAYLOAD_BYTES}-byte limit; discarded"
            ),
            Self::Oversize { len } => write!(
                f,
                "that session sent {len} bytes, above the {FILE_MAX}-byte artifact file limit; discarded"
            ),
            Self::Corrupt => write!(f, "that session's bytes do not match the hash it sent"),
            Self::UnknownStatus => write!(f, "that session sent an unknown status"),
            Self::Manifest(rule) => {
                write!(f, "that session's artifact manifest is invalid: {rule}")
            }
        }
    }
}

impl std::error::Error for ArtifactWireError {}

/// The fields a list entry and an artifact message part both carry, each held to its
/// manifest rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ArtifactSummary {
    pub id: ArtifactId,
    /// Passed `clean_title`, so it is shown as it is.
    pub title: String,
    pub kind: Kind,
    pub version: u32,
}

impl ArtifactSummary {
    /// `None` when any field is missing, mistyped or breaks its rule. A title is refused
    /// rather than cleaned, so what a reader shows is what the owner named it.
    pub(crate) fn read(map: MapReader<'_>) -> Option<Self> {
        Some(Self {
            id: ArtifactId::parse(map.str("id")?.ok()?).ok()?,
            title: clean_title(map.str("title")?.ok()?).ok()?,
            kind: Kind::parse(map.str("kind")?.ok()?)?,
            version: version_of(map, "version")?,
        })
    }

    fn push_into(&self, map: &mut MapBuilder) {
        map.push("id", self.id.as_str());
        map.push("title", self.title.as_str());
        map.push("kind", self.kind.as_str());
        map.push("version", self.version);
    }
}

/// A version is 1 or more and fits a `u32`, as the manifest's does.
fn version_of(map: MapReader<'_>, key: &str) -> Option<u32> {
    map.u64(key)?
        .ok()
        .and_then(|version| u32::try_from(version).ok())
        .filter(|version| *version >= 1)
}

fn versioned(value: &Value) -> Result<MapReader<'_>, ArtifactWireError> {
    let map = MapReader::of(value, Dupes::FirstWins).ok_or(ArtifactWireError::Malformed("map"))?;
    if map.u64("v").and_then(Result::ok) != Some(PEER_WIRE_VERSION) {
        return Err(ArtifactWireError::Malformed("v"));
    }
    Ok(map)
}

/// A reply body as a requester reads it: a dispatch error means the peer serves no
/// artifacts.
fn reply(value: &Value) -> Result<MapReader<'_>, ArtifactWireError> {
    if DispatchError::from_value(value).is_some() {
        return Err(ArtifactWireError::NotServed);
    }
    versioned(value)
}

/// The per-op bound on the replies that carry no file. The transport admits any
/// `/artifact` reply up to the fetch bound, so this is what holds a listing or a
/// manifest to the ordinary request bound.
fn within_request_bound(value: &Value) -> Result<(), ArtifactWireError> {
    let len = packed_len(value);
    if len > MAX_REQUEST_PAYLOAD_BYTES {
        return Err(ArtifactWireError::TooLarge { len });
    }
    Ok(())
}

fn id_of(map: MapReader<'_>) -> Result<ArtifactId, ArtifactWireError> {
    map.str("id")
        .and_then(Result::ok)
        .and_then(|id| ArtifactId::parse(id).ok())
        .ok_or(ArtifactWireError::Malformed("id"))
}

/// One `/artifact` request body: `{v, op, ...}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ArtifactRequest {
    List {
        cursor: Option<String>,
    },
    Manifest {
        id: ArtifactId,
    },
    /// `if_sha256` is the hash this node already holds, so an unchanged file comes back
    /// `not_modified` without its bytes.
    File {
        id: ArtifactId,
        version: u32,
        name: String,
        if_sha256: Option<[u8; 32]>,
    },
}

impl ArtifactRequest {
    pub(crate) fn to_value(&self) -> Value {
        let mut body = MapBuilder::default();
        body.push("v", PEER_WIRE_VERSION);
        match self {
            Self::List { cursor } => {
                body.push("op", "list");
                body.push_opt("cursor", cursor.as_deref());
            }
            Self::Manifest { id } => {
                body.push("op", "manifest");
                body.push("id", id.as_str());
            }
            Self::File {
                id,
                version,
                name,
                if_sha256,
            } => {
                body.push("op", "file");
                body.push("id", id.as_str());
                body.push("version", *version);
                body.push("name", name.as_str());
                body.push_opt(
                    "if_sha256",
                    if_sha256.map(|hash| Value::Binary(hash.to_vec())),
                );
            }
        }
        body.finish()
    }

    pub(crate) fn from_value(value: &Value) -> Result<Self, ArtifactWireError> {
        let body = versioned(value)?;
        let op = body
            .str("op")
            .and_then(Result::ok)
            .ok_or(ArtifactWireError::Malformed("op"))?;
        match op {
            "list" => {
                let cursor = match body.str("cursor") {
                    None => None,
                    Some(cursor) => Some(
                        cursor
                            .ok()
                            .filter(|cursor| is_cursor_shaped(cursor))
                            .map(str::to_string)
                            .ok_or(ArtifactWireError::Malformed("cursor"))?,
                    ),
                };
                Ok(Self::List { cursor })
            }
            "manifest" => Ok(Self::Manifest { id: id_of(body)? }),
            "file" => {
                let id = id_of(body)?;
                let version =
                    version_of(body, "version").ok_or(ArtifactWireError::Malformed("version"))?;
                let name = body
                    .str("name")
                    .and_then(Result::ok)
                    .filter(|name| is_name(name))
                    .map(str::to_string)
                    .ok_or(ArtifactWireError::Malformed("name"))?;
                let if_sha256 = match body.bin_exact::<32>("if_sha256") {
                    None => None,
                    Some(hash) => Some(hash.ok().ok_or(ArtifactWireError::Malformed("if_sha256"))?),
                };
                Ok(Self::File {
                    id,
                    version,
                    name,
                    if_sha256,
                })
            }
            _ => Err(ArtifactWireError::Malformed("op")),
        }
    }
}

/// How the requester may read a listed artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Via {
    /// Published to every trusted session.
    Published,
    /// Lent to this session alone.
    Lent,
}

impl Via {
    const ALL: [Via; 2] = [Via::Published, Via::Lent];

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Published => "published",
            Self::Lent => "lent",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|via| via.as_str() == text)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListedArtifact {
    pub artifact: ArtifactSummary,
    /// RFC 3339.
    pub updated: String,
    pub via: Via,
}

impl ListedArtifact {
    fn read(value: &Value) -> Option<Self> {
        let entry = MapReader::of(value, Dupes::FirstWins)?;
        let updated = entry
            .str("updated")?
            .ok()
            .filter(|updated| parse_rfc3339(updated).is_some())?;
        Some(Self {
            artifact: ArtifactSummary::read(entry)?,
            updated: updated.to_string(),
            via: Via::parse(entry.str("via")?.ok()?)?,
        })
    }

    fn to_value(&self) -> Value {
        let mut entry = MapBuilder::default();
        self.artifact.push_into(&mut entry);
        entry.push("updated", self.updated.as_str());
        entry.push("via", self.via.as_str());
        entry.finish()
    }
}

/// One `list` reply: `{v, artifacts, next?}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ArtifactPage {
    pub artifacts: Vec<ListedArtifact>,
    pub next: Option<String>,
}

impl ArtifactPage {
    pub(crate) fn to_value(&self) -> Value {
        let mut page = MapBuilder::default();
        page.push("v", PEER_WIRE_VERSION);
        page.push(
            "artifacts",
            Value::Array(
                self.artifacts
                    .iter()
                    .map(ListedArtifact::to_value)
                    .collect(),
            ),
        );
        page.push_opt("next", self.next.as_deref());
        page.finish()
    }

    /// The page as the peer sent it, capped at `LIST_PAGE_MAX`. An entry this Coyote
    /// cannot read, a kind added by a newer one among them, is skipped rather than
    /// costing the whole page.
    pub(crate) fn from_value(value: &Value, dest8: &str) -> Result<Self, ArtifactWireError> {
        within_request_bound(value)?;
        let page = reply(value)?;
        let listed = page
            .array("artifacts")
            .and_then(Result::ok)
            .ok_or(ArtifactWireError::Malformed("artifacts"))?;
        let next = match page.str("next") {
            None => None,
            Some(cursor) => Some(
                cursor
                    .ok()
                    .filter(|cursor| is_cursor_shaped(cursor))
                    .map(str::to_string)
                    .ok_or(ArtifactWireError::Malformed("next"))?,
            ),
        };
        let artifacts: Vec<ListedArtifact> = listed
            .iter()
            .take(LIST_PAGE_MAX)
            .filter_map(ListedArtifact::read)
            .collect();
        let skipped = listed.len().min(LIST_PAGE_MAX) - artifacts.len();
        if skipped > 0 {
            debug!(
                "Mesh /artifact list from {dest8} carried {skipped} artifacts this Coyote could not read"
            );
        }
        Ok(Self { artifacts, next })
    }
}

/// The `manifest` reply: `{v, manifest}`, the manifest map keyed as its JSON is.
pub(crate) fn manifest_reply(manifest: &CheckedManifest) -> Value {
    let raw = manifest.to_raw();
    let mut map = MapBuilder::default();
    map.push("format", raw.format);
    map.push("id", raw.id);
    map.push("version", raw.version);
    map.push("title", raw.title);
    map.push("kind", raw.kind);
    map.push_opt("language", raw.language);
    map.push("entry", raw.entry);
    map.push(
        "files",
        Value::Array(
            raw.files
                .into_iter()
                .map(|file| {
                    let mut entry = MapBuilder::default();
                    entry.push("name", file.name);
                    entry.push("size", file.size);
                    entry.push("sha256", file.sha256);
                    entry.finish()
                })
                .collect(),
        ),
    );
    map.push("created", raw.created);
    map.push("updated", raw.updated);
    let mut body = MapBuilder::default();
    body.push("v", PEER_WIRE_VERSION);
    body.push("manifest", map.finish());
    body.finish()
}

/// Reads a `manifest` reply and passes it through `CheckedManifest::check`, the one gate
/// every manifest takes; `origin` words the logged refusal.
pub(crate) fn read_manifest_reply(
    value: &Value,
    origin: &Origin,
) -> Result<CheckedManifest, ArtifactWireError> {
    within_request_bound(value)?;
    let body = reply(value)?;
    let raw = body
        .map("manifest")
        .and_then(Result::ok)
        .and_then(raw_manifest)
        .ok_or(ArtifactWireError::Malformed("manifest"))?;
    CheckedManifest::check(raw, origin).map_err(ArtifactWireError::Manifest)
}

fn raw_manifest(map: MapReader<'_>) -> Option<RawManifest> {
    let text = |key: &str| map.str(key)?.ok().map(str::to_string);
    let number = |key: &str| u32::try_from(map.u64(key)?.ok()?).ok();
    let language = match map.str("language") {
        None => None,
        Some(language) => Some(language.ok()?.to_string()),
    };
    let files = map
        .array("files")?
        .ok()?
        .iter()
        .map(raw_file)
        .collect::<Option<Vec<_>>>()?;
    Some(RawManifest {
        format: number("format")?,
        id: text("id")?,
        version: number("version")?,
        title: text("title")?,
        kind: text("kind")?,
        language,
        entry: text("entry")?,
        files,
        created: text("created")?,
        updated: text("updated")?,
    })
}

fn raw_file(value: &Value) -> Option<RawFile> {
    let file = MapReader::of(value, Dupes::FirstWins)?;
    Some(RawFile {
        name: file.str("name")?.ok()?.to_string(),
        size: file.u64("size")?.ok()?,
        sha256: file.str("sha256")?.ok()?.to_string(),
    })
}

/// The `file` reply. `NotShared` is byte for byte the `/fetch` answer of the same name,
/// so a missing id and one this peer may not read cannot be told apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FileReply {
    Bytes {
        name: String,
        bytes: Vec<u8>,
        sha256: [u8; 32],
    },
    NotModified,
    /// The version asked for no longer exists; `latest` does.
    Gone {
        latest: u32,
    },
    NotShared,
}

fn status_reply(status: &str) -> MapBuilder {
    let mut body = MapBuilder::default();
    body.push("v", PEER_WIRE_VERSION);
    body.push("status", status);
    body
}

impl FileReply {
    pub(crate) fn to_value(&self) -> Value {
        match self {
            Self::Bytes {
                name,
                bytes,
                sha256,
            } => {
                let mut body = MapBuilder::default();
                body.push("v", PEER_WIRE_VERSION);
                body.push("name", name.as_str());
                body.push("size", bytes.len() as u64);
                body.push("sha256", Value::Binary(sha256.to_vec()));
                body.push("bytes", Value::Binary(bytes.clone()));
                body.finish()
            }
            Self::NotModified => status_reply("not_modified").finish(),
            Self::Gone { latest } => {
                let mut body = status_reply("gone");
                body.push("latest", *latest);
                body.finish()
            }
            Self::NotShared => status_reply("not_shared").finish(),
        }
    }

    /// A reply with no `status` carries the file. Its fields are judged in the order
    /// `name`, `bytes`, their count against `FILE_MAX`, `size`, `sha256`, then the digest.
    pub(crate) fn from_value(value: &Value) -> Result<Self, ArtifactWireError> {
        let body = reply(value)?;
        let Some(status) = body.str("status") else {
            return Self::bytes(body);
        };
        match status.map_err(|_| ArtifactWireError::Malformed("status"))? {
            "not_modified" => Ok(Self::NotModified),
            "gone" => Ok(Self::Gone {
                latest: version_of(body, "latest").ok_or(ArtifactWireError::Malformed("latest"))?,
            }),
            "not_shared" => Ok(Self::NotShared),
            _ => Err(ArtifactWireError::UnknownStatus),
        }
    }

    fn bytes(body: MapReader<'_>) -> Result<Self, ArtifactWireError> {
        let name = body
            .str("name")
            .and_then(Result::ok)
            .filter(|name| is_name(name))
            .ok_or(ArtifactWireError::Malformed("name"))?;
        let bytes = body
            .bin("bytes")
            .and_then(Result::ok)
            .ok_or(ArtifactWireError::Malformed("bytes"))?;
        if bytes.len() as u64 > FILE_MAX {
            return Err(ArtifactWireError::Oversize { len: bytes.len() });
        }
        let size = body
            .u64("size")
            .and_then(Result::ok)
            .ok_or(ArtifactWireError::Malformed("size"))?;
        if size != bytes.len() as u64 {
            return Err(ArtifactWireError::Malformed("size"));
        }
        let sha256 = body
            .bin_exact::<32>("sha256")
            .and_then(Result::ok)
            .ok_or(ArtifactWireError::Malformed("sha256"))?;
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        if digest != sha256 {
            return Err(ArtifactWireError::Corrupt);
        }
        Ok(Self::Bytes {
            name: name.to_string(),
            bytes: bytes.to_vec(),
            sha256: digest,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifacts::limits::{NAME_MAX, TITLE_MAX};
    use crate::mesh::{decode_hex, hex_lower};

    const ID: &str = "0123456789abcdef";
    const TIME: &str = "2026-09-21T14:13:20Z";

    fn id() -> ArtifactId {
        ArtifactId::parse(ID).unwrap()
    }

    fn listed(title: &str) -> ListedArtifact {
        ListedArtifact {
            artifact: ArtifactSummary {
                id: id(),
                title: title.to_string(),
                kind: Kind::Markdown,
                version: 2,
            },
            updated: TIME.to_string(),
            via: Via::Lent,
        }
    }

    fn checked_manifest() -> CheckedManifest {
        let raw = RawManifest {
            format: 1,
            id: ID.to_string(),
            version: 3,
            title: "Release notes".to_string(),
            kind: "code".to_string(),
            language: Some("rust".to_string()),
            entry: "main.rs".to_string(),
            files: vec![RawFile {
                name: "main.rs".to_string(),
                size: 4,
                sha256: "ab".repeat(32),
            }],
            created: TIME.to_string(),
            updated: TIME.to_string(),
        };
        CheckedManifest::check(raw, &Origin::Local).unwrap()
    }

    fn map(entries: Vec<(&str, Value)>) -> Value {
        Value::Map(
            entries
                .into_iter()
                .map(|(key, value)| (Value::from(key), value))
                .collect(),
        )
    }

    fn with(value: Value, key: &str, replacement: Value) -> Value {
        let Value::Map(mut entries) = value else {
            panic!("not a map: {value:?}");
        };
        match entries
            .iter_mut()
            .find(|(name, _)| name.as_str() == Some(key))
        {
            Some(entry) => entry.1 = replacement,
            None => entries.push((Value::from(key), replacement)),
        }
        Value::Map(entries)
    }

    fn padded_past_the_request_bound(value: Value) -> Value {
        with(
            value,
            "padding",
            Value::Binary(vec![0; MAX_REQUEST_PAYLOAD_BYTES]),
        )
    }

    #[test]
    fn the_artifact_path_hashes_apart_from_every_known_path() {
        use crate::mesh::request::{KNOWN_PATHS, PathHash};
        assert!(ARTIFACT_PATH.starts_with('/'));
        for known in KNOWN_PATHS {
            assert_ne!(PathHash::of(ARTIFACT_PATH), PathHash::of(known), "{known}");
        }
    }

    #[test]
    fn every_request_round_trips() {
        for request in [
            ArtifactRequest::List { cursor: None },
            ArtifactRequest::List {
                cursor: Some("c-1".to_string()),
            },
            ArtifactRequest::Manifest { id: id() },
            ArtifactRequest::File {
                id: id(),
                version: 3,
                name: "index.html".to_string(),
                if_sha256: None,
            },
            ArtifactRequest::File {
                id: id(),
                version: 3,
                name: "index.html".to_string(),
                if_sha256: Some([7; 32]),
            },
        ] {
            assert_eq!(
                ArtifactRequest::from_value(&request.to_value()),
                Ok(request.clone()),
                "{request:?}"
            );
        }
    }

    #[test]
    fn a_request_naming_a_bad_field_is_refused_by_that_field() {
        let file = ArtifactRequest::File {
            id: id(),
            version: 3,
            name: "index.html".to_string(),
            if_sha256: None,
        }
        .to_value();
        for (key, odd, named) in [
            ("v", Value::from(2u64), "v"),
            ("op", Value::from("delete"), "op"),
            ("id", Value::from("../x"), "id"),
            ("version", Value::from(0u64), "version"),
            ("version", Value::from(u64::from(u32::MAX) + 1), "version"),
            ("name", Value::from(""), "name"),
            ("name", Value::from("a".repeat(NAME_MAX + 1)), "name"),
            ("name", Value::from("../x"), "name"),
            ("name", Value::from("a/b"), "name"),
            ("name", Value::from(".env"), "name"),
            ("name", Value::from("notes."), "name"),
            ("name", Value::from("a\u{1b}b.md"), "name"),
            ("if_sha256", Value::Binary(vec![0; 31]), "if_sha256"),
        ] {
            assert_eq!(
                ArtifactRequest::from_value(&with(file.clone(), key, odd)),
                Err(ArtifactWireError::Malformed(named)),
                "{key}"
            );
        }
        let list = ArtifactRequest::List { cursor: None }.to_value();
        assert_eq!(
            ArtifactRequest::from_value(&with(list, "cursor", Value::from("a/b"))),
            Err(ArtifactWireError::Malformed("cursor"))
        );
    }

    #[test]
    fn a_list_page_round_trips() {
        for page in [
            ArtifactPage {
                artifacts: Vec::new(),
                next: None,
            },
            ArtifactPage {
                artifacts: vec![
                    listed("Release notes"),
                    ListedArtifact {
                        via: Via::Published,
                        ..listed("Chart")
                    },
                ],
                next: Some("c-2".to_string()),
            },
        ] {
            assert_eq!(
                ArtifactPage::from_value(&page.to_value(), "test"),
                Ok(page.clone())
            );
        }
    }

    #[test]
    fn a_list_entry_with_a_bad_field_is_skipped_and_the_rest_kept() {
        let good = listed("Release notes").to_value();
        for (key, odd) in [
            ("id", Value::from("../x")),
            ("kind", Value::from("exe")),
            ("title", Value::from("a\u{1b}[2Jb")),
            ("title", Value::from("a".repeat(TITLE_MAX + 1))),
            ("version", Value::from(0u64)),
            ("updated", Value::from("yesterday")),
            ("via", Value::from("stolen")),
        ] {
            let page = map(vec![
                ("v", Value::from(PEER_WIRE_VERSION)),
                (
                    "artifacts",
                    Value::Array(vec![with(good.clone(), key, odd.clone()), good.clone()]),
                ),
            ]);
            assert_eq!(
                ArtifactPage::from_value(&page, "test"),
                Ok(ArtifactPage {
                    artifacts: vec![listed("Release notes")],
                    next: None,
                }),
                "{key} = {odd:?}"
            );
        }
    }

    #[test]
    fn a_list_page_keeps_at_most_the_page_cap() {
        let page = map(vec![
            ("v", Value::from(PEER_WIRE_VERSION)),
            (
                "artifacts",
                Value::Array(vec![listed("Notes").to_value(); LIST_PAGE_MAX + 1]),
            ),
        ]);
        let read = ArtifactPage::from_value(&page, "test").unwrap();
        assert_eq!(read.artifacts.len(), LIST_PAGE_MAX);
    }

    #[test]
    fn a_list_page_refuses_a_bad_shape_by_its_key() {
        let page = ArtifactPage {
            artifacts: Vec::new(),
            next: None,
        }
        .to_value();
        for (key, odd, named) in [
            ("v", Value::Nil, "v"),
            ("artifacts", Value::from(1u64), "artifacts"),
            ("next", Value::from("c".repeat(65)), "next"),
        ] {
            assert_eq!(
                ArtifactPage::from_value(&with(page.clone(), key, odd), "test"),
                Err(ArtifactWireError::Malformed(named)),
                "{key}"
            );
        }
        assert_eq!(
            ArtifactPage::from_value(&Value::from(1u64), "test"),
            Err(ArtifactWireError::Malformed("map"))
        );
    }

    #[test]
    fn a_list_or_manifest_reply_over_the_request_bound_is_refused() {
        let page = padded_past_the_request_bound(
            ArtifactPage {
                artifacts: Vec::new(),
                next: None,
            }
            .to_value(),
        );
        assert!(matches!(
            ArtifactPage::from_value(&page, "test"),
            Err(ArtifactWireError::TooLarge { len }) if len > MAX_REQUEST_PAYLOAD_BYTES
        ));
        let manifest = padded_past_the_request_bound(manifest_reply(&checked_manifest()));
        assert!(matches!(
            read_manifest_reply(&manifest, &Origin::Local),
            Err(ArtifactWireError::TooLarge { len }) if len > MAX_REQUEST_PAYLOAD_BYTES
        ));
    }

    #[test]
    fn a_manifest_reply_round_trips() {
        let manifest = checked_manifest();
        assert_eq!(
            read_manifest_reply(&manifest_reply(&manifest), &Origin::Local),
            Ok(manifest)
        );
    }

    #[test]
    fn a_manifest_reply_is_held_to_the_manifest_rules() {
        let reply = manifest_reply(&checked_manifest());
        let manifest = |key: &str, odd: Value| {
            let Value::Map(entries) = &reply else {
                unreachable!()
            };
            let inner = entries[1].1.clone();
            with(reply.clone(), "manifest", with(inner, key, odd))
        };
        assert_eq!(
            read_manifest_reply(&manifest("id", Value::from("../x")), &Origin::Local),
            Err(ArtifactWireError::Manifest(ManifestRule::Id))
        );
        assert_eq!(
            read_manifest_reply(&manifest("kind", Value::from("exe")), &Origin::Local),
            Err(ArtifactWireError::Manifest(ManifestRule::UnknownKind))
        );
        assert_eq!(
            read_manifest_reply(&manifest("title", Value::from("a\u{1b}b")), &Origin::Local),
            Err(ArtifactWireError::Manifest(ManifestRule::Title))
        );
        assert_eq!(
            read_manifest_reply(&manifest("files", Value::from(1u64)), &Origin::Local),
            Err(ArtifactWireError::Malformed("manifest"))
        );
        assert_eq!(
            read_manifest_reply(&with(reply, "manifest", Value::from(1u64)), &Origin::Local),
            Err(ArtifactWireError::Malformed("manifest"))
        );
    }

    #[test]
    fn every_file_reply_round_trips() {
        let bytes = b"# Notes\n".to_vec();
        for reply in [
            FileReply::Bytes {
                name: "notes.md".to_string(),
                sha256: Sha256::digest(&bytes).into(),
                bytes,
            },
            FileReply::NotModified,
            FileReply::Gone { latest: 4 },
            FileReply::NotShared,
        ] {
            assert_eq!(
                FileReply::from_value(&reply.to_value()),
                Ok(reply.clone()),
                "{reply:?}"
            );
        }
    }

    #[test]
    fn not_shared_is_the_fetch_paths_not_shared_byte_for_byte() {
        let fetch_not_shared = decode_hex("82a17601a6737461747573aa6e6f745f736861726564").unwrap();
        let mut bytes = Vec::new();
        rmpv::encode::write_value(&mut bytes, &FileReply::NotShared.to_value()).unwrap();
        assert_eq!(hex_lower(&bytes), hex_lower(&fetch_not_shared));
    }

    fn bytes_reply(bytes: &[u8]) -> Value {
        FileReply::Bytes {
            name: "notes.md".to_string(),
            bytes: bytes.to_vec(),
            sha256: Sha256::digest(bytes).into(),
        }
        .to_value()
    }

    #[test]
    fn a_file_reply_whose_size_is_not_its_byte_count_is_refused() {
        for size in [3u64, 5] {
            assert_eq!(
                FileReply::from_value(&with(bytes_reply(b"abcd"), "size", Value::from(size))),
                Err(ArtifactWireError::Malformed("size"))
            );
        }
    }

    #[test]
    fn a_file_reply_whose_digest_does_not_match_is_corrupt() {
        assert_eq!(
            FileReply::from_value(&with(
                bytes_reply(b"abcd"),
                "sha256",
                Value::Binary(vec![0; 32])
            )),
            Err(ArtifactWireError::Corrupt)
        );
    }

    #[test]
    fn file_bytes_over_the_file_cap_are_refused_before_anything_else_is_read() {
        let len = FILE_MAX as usize + 1;
        let reply = map(vec![
            ("v", Value::from(PEER_WIRE_VERSION)),
            ("name", Value::from("big.md")),
            ("bytes", Value::Binary(vec![0; len])),
        ]);
        assert_eq!(
            FileReply::from_value(&reply),
            Err(ArtifactWireError::Oversize { len })
        );
    }

    #[test]
    fn a_file_reply_with_an_odd_status_or_field_is_refused() {
        let gone = FileReply::Gone { latest: 4 }.to_value();
        assert_eq!(
            FileReply::from_value(&with(gone.clone(), "latest", Value::from(0u64))),
            Err(ArtifactWireError::Malformed("latest"))
        );
        assert_eq!(
            FileReply::from_value(&with(gone.clone(), "status", Value::from("paused"))),
            Err(ArtifactWireError::UnknownStatus)
        );
        assert_eq!(
            FileReply::from_value(&with(gone, "status", Value::from(1u64))),
            Err(ArtifactWireError::Malformed("status"))
        );
        for odd in ["", "../x", "a/b", ".env", "notes.", "a\u{1b}b.md"] {
            assert_eq!(
                FileReply::from_value(&with(bytes_reply(b"abcd"), "name", Value::from(odd))),
                Err(ArtifactWireError::Malformed("name")),
                "{odd:?}"
            );
        }
    }

    #[test]
    fn a_dispatch_error_reads_as_not_served_on_every_reply() {
        let refusal = DispatchError::NoProvider {
            path: crate::mesh::request::FETCH_PATH.to_string(),
        }
        .to_value();
        assert_eq!(
            ArtifactPage::from_value(&refusal, "test"),
            Err(ArtifactWireError::NotServed)
        );
        assert_eq!(
            read_manifest_reply(&refusal, &Origin::Local),
            Err(ArtifactWireError::NotServed)
        );
        assert_eq!(
            FileReply::from_value(&refusal),
            Err(ArtifactWireError::NotServed)
        );
    }

    #[test]
    fn each_error_names_what_went_wrong() {
        let text = ArtifactWireError::Malformed("next").to_string();
        assert!(text.contains("`next`"), "{text}");
        let text = ArtifactWireError::TooLarge { len: 300_000 }.to_string();
        assert!(
            text.contains("300000") && text.contains(&MAX_REQUEST_PAYLOAD_BYTES.to_string()),
            "{text}"
        );
        let text = ArtifactWireError::Manifest(ManifestRule::Title).to_string();
        assert!(text.contains(&ManifestRule::Title.to_string()), "{text}");
    }
}
