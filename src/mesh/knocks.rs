use crate::mesh::announce::{MAX_DISPLAY_NAME_BYTES, is_control_or_invisible};
use crate::mesh::jsonl::{JsonlStore, LockWait, StoreOptions, StoreRecord};
use crate::mesh::request::NAME_HASH_LEN;
use crate::mesh::schema::{Remedy, Store};
use crate::mesh::{Rfc3339, canonical_hash, mesh_cache_dir};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, SystemTime};

pub(crate) const KNOCK_RECORD_VERSION: u64 = 2;

/// The knock path caps the knocker's text here; `append` refuses anything longer as a
/// backstop rather than truncating it.
pub(crate) const KNOCK_INTRO_MAX_CHARS: usize = 200;

/// An unauthenticated peer can mint identities freely, so without a cap the file would grow
/// without bound. Expired knocks go first, then each identity's surplus past
/// `KNOCK_CACHE_MAX_PER_IDENTITY`; past this many live ones, the oldest fall off the end and
/// every write that had to do so says so once in a warning.
pub(crate) const KNOCK_CACHE_MAX_ENTRIES: usize = 256;

/// One identity can mint a fresh instance, and so a fresh destination hash, for every knock
/// it sends. Without a cap per identity, a single peer knocking every few minutes would push
/// every other identity's unread knock out of the `KNOCK_CACHE_MAX_ENTRIES` cache within a
/// day; with it, that peer only ever displaces its own older knocks.
pub(crate) const KNOCK_CACHE_MAX_PER_IDENTITY: usize = 16;

const NAME_HASH_HEX_LEN: usize = NAME_HASH_LEN * 2;

fn is_lower_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// One line of `knocks.jsonl`. It rejects fields it does not know, so any change to the
/// layout, a field added included, bumps `KNOCK_RECORD_VERSION` and a reader refuses the
/// whole file on a version it does not write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct KnockRecord {
    pub version: u64,
    /// RFC 3339 UTC seconds.
    pub received_at: Rfc3339,
    /// Lower-hex, the identity the knocker proved over the link.
    pub identity_hash: String,
    /// Lower-hex, the knocking instance.
    pub destination_hash: String,
    /// Lower-hex origin name hash, the other half of what derives `destination_hash`. The
    /// default is a tolerance for a hand-edited row inside one version, not a migration: a
    /// row from an older version is refused by the version gate.
    #[serde(default)]
    pub name_hash: String,
    pub display_name: Option<String>,
    /// The knocker's text, at most `KNOCK_INTRO_MAX_CHARS`.
    pub intro: Option<String>,
    /// Written as 0, distance unknown; the field stays so the file keeps the shape other
    /// sessions read.
    pub hops: u8,
}

const KNOCK_STORE: Store = Store {
    store: "cache of requests to be trusted",
    record: "record of a request to be trusted",
    version: KNOCK_RECORD_VERSION,
    remedy: Remedy::Cache,
};

/// Like every mesh store, the data file and its lock are owner-only. A write waits for a
/// holder rather than refusing: a knock is never dropped for landing at the same time as
/// another.
const STORE_OPTIONS: StoreOptions = StoreOptions {
    lock_wait: LockWait::Blocking,
};

impl StoreRecord for KnockRecord {
    // Spelled with its path because the schema scan takes every `: Store =` for a
    // literal; this one names the literal above, which the scan does read.
    const NAMES: crate::mesh::schema::Store = KNOCK_STORE;
    const SERIALIZE_NOUN: &'static str = "request to be trusted";

    fn stamp(&self) -> (&'static str, &str) {
        ("received_at", self.received_at.raw())
    }

    fn stamp_time(&self) -> Option<SystemTime> {
        self.received_at.time()
    }

    /// Refuses anything the reader would refuse on the way back, so no caller can write
    /// a line that poisons the whole cache.
    fn validate(&self) -> Result<()> {
        if self.version != KNOCK_RECORD_VERSION {
            bail!(
                "A request to be trusted is version {} but this Coyote writes version {KNOCK_RECORD_VERSION}; refusing to cache it.",
                self.version
            );
        }
        if self.received_at.time().is_none() {
            bail!(
                "The `received_at` of a request to be trusted is not an RFC 3339 timestamp; refusing to cache it."
            );
        }
        for (field, hash) in [
            ("identity_hash", &self.identity_hash),
            ("destination_hash", &self.destination_hash),
        ] {
            if canonical_hash(hash).as_deref() != Some(hash.as_str()) {
                bail!(
                    "The {field} of a request to be trusted is not 32 lowercase hex characters; refusing to cache it."
                );
            }
        }
        if !self.name_hash.is_empty() && !is_lower_hex(&self.name_hash, NAME_HASH_HEX_LEN) {
            bail!(
                "The name_hash of a request to be trusted is neither empty nor {NAME_HASH_HEX_LEN} lowercase hex characters; refusing to cache it."
            );
        }
        if self
            .display_name
            .as_deref()
            .is_some_and(|name| name.len() > MAX_DISPLAY_NAME_BYTES)
        {
            bail!(
                "The display_name of a request to be trusted is longer than {MAX_DISPLAY_NAME_BYTES} bytes; refusing to cache it."
            );
        }
        if let Some(intro) = &self.intro
            && intro.chars().count() > KNOCK_INTRO_MAX_CHARS
        {
            bail!(
                "The intro of a request to be trusted is longer than {KNOCK_INTRO_MAX_CHARS} characters; refusing to cache it."
            );
        }
        for (field, text) in [("intro", &self.intro), ("display_name", &self.display_name)] {
            if text
                .as_deref()
                .is_some_and(|text| text.chars().any(is_control_or_invisible))
            {
                bail!(
                    "The {field} of a request to be trusted contains control or invisible characters; refusing to cache it."
                );
            }
        }
        Ok(())
    }
}

struct Evicted {
    expired: usize,
    crowded: usize,
    overflowed: usize,
}

/// Knocks not yet acted on, newest first in `<cache_dir>/mesh/knocks.jsonl`. Every read
/// parses the whole file and refuses it on the first bad line: a partial list would hide a
/// knock the user has not seen, and the file is cache, so the remedy is to move it aside.
pub(crate) struct KnockCache {
    file: JsonlStore<KnockRecord>,
    /// `None` when the configured hours overflow a `Duration`: the config has no upper
    /// bound, and an absurd value means "keep everything", never a panic.
    retention: Option<Duration>,
}

impl KnockCache {
    pub(crate) fn new(cache_dir: &Path, retention_hours: u64) -> Self {
        Self {
            file: JsonlStore::new(
                mesh_cache_dir(cache_dir).join("knocks.jsonl"),
                STORE_OPTIONS,
            ),
            retention: retention_hours.checked_mul(3_600).map(Duration::from_secs),
        }
    }

    #[cfg(test)]
    pub(crate) fn path(&self) -> &Path {
        self.file.path()
    }

    #[cfg(test)]
    fn write_all(&self, records: &[KnockRecord]) -> Result<()> {
        self.file.write_all(records)
    }

    /// Refuses, with the file untouched and before taking any lock, anything the reader
    /// would refuse on the way back.
    pub(crate) fn append(&self, record: KnockRecord, now: SystemTime) -> Result<()> {
        record.validate()?;
        self.file.with_locked(|mut records| {
            records.insert(0, record);
            self.evict(&mut records, now);
            self.file.write_all(&records)
        })
    }

    /// Newest first, with expired knocks left out; the file is not touched.
    pub(crate) fn list(&self, now: SystemTime) -> Result<Vec<KnockRecord>> {
        let mut records = self.file.list()?;
        records.retain(|record| !self.is_expired(record, now));
        Ok(records)
    }

    /// `append` evicts on every write and `.mesh knocks` reads without evicting, so this
    /// runs when the user prunes the trust list and the cache sheds its dead weight
    /// alongside.
    pub(crate) fn prune(&self, now: SystemTime) -> Result<usize> {
        let removed = self.file.with_locked_if_exists(|mut records| {
            let evicted = self.evict(&mut records, now);
            let removed = evicted.expired + evicted.crowded + evicted.overflowed;
            if removed > 0 {
                self.file.write_all(&records)?;
            }
            Ok(removed)
        })?;
        Ok(removed.unwrap_or(0))
    }

    /// Drops every knock `identity` left, expired or not, and returns how many went.
    /// `identity` is compared as canonical lower hex, as the cache stores it.
    pub(crate) fn forget_identity(&self, identity: &str) -> Result<usize> {
        let identity = identity.trim().to_ascii_lowercase();
        let removed = self.file.with_locked_if_exists(|mut records| {
            let before = records.len();
            records.retain(|record| record.identity_hash != identity);
            let removed = before - records.len();
            if removed > 0 {
                self.file.write_all(&records)?;
            }
            Ok(removed)
        })?;
        Ok(removed.unwrap_or(0))
    }

    /// Drops every request session `destination` of `identity` left, expired or not, and
    /// returns how many went. Both are compared as canonical lower hex.
    pub(crate) fn remove(&self, identity: &str, destination: &str) -> Result<usize> {
        let identity = identity.trim().to_ascii_lowercase();
        let destination = destination.trim().to_ascii_lowercase();
        let removed = self.file.with_locked_if_exists(|mut records| {
            let before = records.len();
            records.retain(|record| {
                record.identity_hash != identity || record.destination_hash != destination
            });
            let removed = before - records.len();
            if removed > 0 {
                self.file.write_all(&records)?;
            }
            Ok(removed)
        })?;
        Ok(removed.unwrap_or(0))
    }

    /// Expired first, then each identity's oldest past `KNOCK_CACHE_MAX_PER_IDENTITY`, then
    /// the oldest past `KNOCK_CACHE_MAX_ENTRIES`; `records` is newest first, so a running
    /// count per identity and a truncate both keep the right end. Only the global overflow
    /// warns: a crowded identity's surplus is its own doing and costs no one else a knock.
    fn evict(&self, records: &mut Vec<KnockRecord>, now: SystemTime) -> Evicted {
        let before = records.len();
        records.retain(|record| !self.is_expired(record, now));
        let expired = before - records.len();
        let before = records.len();
        let mut per_identity: HashMap<String, usize> = HashMap::new();
        records.retain(|record| {
            let seen = per_identity
                .entry(record.identity_hash.clone())
                .or_default();
            *seen += 1;
            *seen <= KNOCK_CACHE_MAX_PER_IDENTITY
        });
        let crowded = before - records.len();
        let overflowed = records.len().saturating_sub(KNOCK_CACHE_MAX_ENTRIES);
        records.truncate(KNOCK_CACHE_MAX_ENTRIES);
        match overflowed {
            0 => {}
            1 => warn!(
                "Mesh knock cache is over {KNOCK_CACHE_MAX_ENTRIES} entries; dropped 1 knock still inside the retention window (the oldest)"
            ),
            n => warn!(
                "Mesh knock cache is over {KNOCK_CACHE_MAX_ENTRIES} entries; dropped {n} knocks still inside the retention window (oldest first)"
            ),
        }
        Evicted {
            expired,
            crowded,
            overflowed,
        }
    }

    fn is_expired(&self, record: &KnockRecord, now: SystemTime) -> bool {
        let Some(retention) = self.retention else {
            return false;
        };
        // The reader already refused a `received_at` that does not parse; a timestamp in
        // the future (clock stepped back) reads as just received.
        record.received_at.time().is_some_and(|received_at| {
            now.duration_since(received_at).unwrap_or_default() >= retention
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{TempDir, fake_hash, siblings_of, t_epoch};
    use super::*;
    use crate::mesh::grants::GrantRecord;
    use crate::mesh::jsonl::lock_waits;
    use crate::mesh::{hex_lower, rfc3339_utc};
    use crate::testing::{install_log_collector, warn_snapshot};
    use std::fs;

    /// The hashes are the tag's bytes as canonical 32-hex, since `append` refuses any other shape.
    fn knock(tag: &str, received_at: SystemTime) -> KnockRecord {
        let mut seed = [0u8; 16];
        for (slot, byte) in seed.iter_mut().zip(tag.bytes()) {
            *slot = byte;
        }
        KnockRecord {
            version: KNOCK_RECORD_VERSION,
            received_at: Rfc3339::at(received_at),
            identity_hash: hex_lower(&seed),
            destination_hash: hex_lower(&seed.map(|byte| !byte)),
            name_hash: hex_lower(&seed[..NAME_HASH_LEN]),
            display_name: Some(tag.to_string()),
            intro: Some(format!("hello from {tag}")),
            hops: 3,
        }
    }

    fn tags(records: &[KnockRecord]) -> Vec<&str> {
        records
            .iter()
            .map(|record| record.display_name.as_deref().unwrap())
            .collect()
    }

    fn overflow_warnings() -> Vec<String> {
        warn_snapshot()
            .into_iter()
            .filter(|line| line.starts_with("Mesh knock cache is over"))
            .collect()
    }

    /// `live` knocks received at `t_epoch(base)`, then `expired` more received an hour before
    /// them, written as one file under a one-hour retention. `append` never leaves the
    /// file over the cap, so the file is written directly.
    fn full_cache(tag: &str, live: usize, expired: usize, base: u64) -> (KnockCache, TempDir) {
        let tmp = TempDir::new(tag);
        let cache = KnockCache::new(&tmp.path, 1);
        let mut records: Vec<KnockRecord> = (0..live)
            .rev()
            .map(|n| knock(&format!("k{n}"), t_epoch(base)))
            .collect();
        records.extend((0..expired).map(|n| knock(&format!("stale{n}"), t_epoch(base - 3_600))));
        cache.write_all(&records).unwrap();
        (cache, tmp)
    }

    /// The `n`th knock from identity `tag`: same identity hash as `knock(tag, ..)`, a
    /// destination hash of its own, and `display_name` `"<tag>-<n>"`.
    fn knock_from(tag: &str, n: u8, received_at: SystemTime) -> KnockRecord {
        KnockRecord {
            destination_hash: hex_lower(&[n; 16]),
            display_name: Some(format!("{tag}-{n}")),
            ..knock(tag, received_at)
        }
    }

    #[test]
    fn missing_file_lists_empty_and_creates_nothing() {
        let tmp = TempDir::new("knocks-missing");
        let cache = KnockCache::new(&tmp.path, 24);

        assert!(cache.list(t_epoch(1_000)).unwrap().is_empty());
        assert_eq!(cache.prune(t_epoch(1_000)).unwrap(), 0);
        assert_eq!(cache.forget_identity(&"ab".repeat(16)).unwrap(), 0);
        assert_eq!(cache.remove(&"ab".repeat(16), &"cd".repeat(16)).unwrap(), 0);
        assert!(!tmp.path.join("mesh").exists());
        assert_eq!(cache.path(), tmp.path.join("mesh").join("knocks.jsonl"));
    }

    #[test]
    fn remove_drops_every_row_of_one_session_and_nothing_else() {
        let tmp = TempDir::new("knocks-remove");
        let cache = KnockCache::new(&tmp.path, 1);
        let session = knock_from("alice", 1, t_epoch(1_000));
        cache
            .write_all(&[
                knock_from("alice", 1, t_epoch(3_000)),
                knock_from("alice", 2, t_epoch(2_500)),
                knock("bob", t_epoch(2_000)),
                session.clone(),
            ])
            .unwrap();

        let removed = cache
            .remove(
                &format!(" {} ", session.identity_hash.to_ascii_uppercase()),
                &session.destination_hash.to_ascii_uppercase(),
            )
            .unwrap();

        assert_eq!(removed, 2, "the expired row of the session goes too");
        assert_eq!(
            tags(&cache.list(t_epoch(5_000)).unwrap()),
            vec!["alice-2", "bob"]
        );
    }

    #[test]
    fn remove_leaves_the_file_unwritten_when_nothing_matched() {
        let tmp = TempDir::new("knocks-remove-none");
        let cache = KnockCache::new(&tmp.path, 24);
        let alice = knock_from("alice", 1, t_epoch(1_000));
        cache.write_all(std::slice::from_ref(&alice)).unwrap();
        let padded = format!("{}\n\n", fs::read_to_string(cache.path()).unwrap());
        fs::write(cache.path(), &padded).unwrap();

        let other_session = hex_lower(&[9; 16]);
        assert_eq!(
            cache.remove(&alice.identity_hash, &other_session).unwrap(),
            0
        );
        assert_eq!(
            cache
                .remove(
                    &knock("bob", t_epoch(0)).identity_hash,
                    &alice.destination_hash
                )
                .unwrap(),
            0
        );

        assert_eq!(fs::read_to_string(cache.path()).unwrap(), padded);
    }

    #[test]
    fn append_keeps_newest_first_and_round_trips_received_at() {
        let tmp = TempDir::new("knocks-order");
        let cache = KnockCache::new(&tmp.path, 24);

        cache
            .append(knock("first", t_epoch(1_000)), t_epoch(1_000))
            .unwrap();
        cache
            .append(knock("second", t_epoch(2_000)), t_epoch(2_000))
            .unwrap();
        cache
            .append(knock("third", t_epoch(3_000)), t_epoch(3_000))
            .unwrap();

        let listed = cache.list(t_epoch(3_000)).unwrap();
        assert_eq!(tags(&listed), vec!["third", "second", "first"]);
        assert_eq!(listed[2], knock("first", t_epoch(1_000)));
        assert_eq!(listed[0].received_at, rfc3339_utc(t_epoch(3_000)));
        let text = fs::read_to_string(cache.path()).unwrap();
        assert_eq!(text.lines().count(), 3);
        assert!(text.lines().next().unwrap().contains("\"third\""), "{text}");
        assert_eq!(
            siblings_of(cache.path()),
            ["knocks.jsonl", "knocks.jsonl.lock"],
            "the atomic write leaves no temp file behind"
        );
    }

    #[test]
    fn prune_expires_exactly_at_the_retention_boundary() {
        let tmp = TempDir::new("knocks-prune");
        let cache = KnockCache::new(&tmp.path, 1);
        cache
            .append(knock("old", t_epoch(1_000)), t_epoch(1_000))
            .unwrap();
        cache
            .append(knock("new", t_epoch(1_001)), t_epoch(1_001))
            .unwrap();
        let bytes_before = fs::read(cache.path()).unwrap();

        assert_eq!(cache.prune(t_epoch(1_000 + 3_599)).unwrap(), 0);
        assert_eq!(
            fs::read(cache.path()).unwrap(),
            bytes_before,
            "a prune that removed nothing must not write"
        );
        assert_eq!(
            tags(&cache.list(t_epoch(1_000 + 3_600)).unwrap()),
            vec!["new"],
            "list must hide an expired knock without writing"
        );
        assert_eq!(fs::read(cache.path()).unwrap(), bytes_before);

        assert_eq!(cache.prune(t_epoch(1_000 + 3_600)).unwrap(), 1);

        assert_eq!(
            tags(&cache.list(t_epoch(1_000 + 3_600)).unwrap()),
            vec!["new"]
        );
        assert_eq!(fs::read_to_string(cache.path()).unwrap().lines().count(), 1);
        assert!(
            cache.list(t_epoch(0)).unwrap().len() == 1,
            "a knock received in the future reads as fresh"
        );
    }

    #[test]
    fn append_drops_knocks_that_expired_meanwhile() {
        let tmp = TempDir::new("knocks-append-prunes");
        let cache = KnockCache::new(&tmp.path, 1);
        cache
            .append(knock("old", t_epoch(1_000)), t_epoch(1_000))
            .unwrap();

        cache
            .append(knock("new", t_epoch(5_000)), t_epoch(5_000))
            .unwrap();

        assert_eq!(tags(&cache.list(t_epoch(5_000)).unwrap()), vec!["new"]);
        assert_eq!(fs::read_to_string(cache.path()).unwrap().lines().count(), 1);
    }

    #[test]
    fn append_refuses_oversize_or_control_character_text() {
        let tmp = TempDir::new("knocks-refuse-text");
        let cache = KnockCache::new(&tmp.path, 24);
        let oversize = KnockRecord {
            intro: Some("x".repeat(KNOCK_INTRO_MAX_CHARS + 1)),
            ..knock("long", t_epoch(1_000))
        };
        let control_intro = KnockRecord {
            intro: Some("hello\u{7}".to_string()),
            ..knock("bell", t_epoch(1_000))
        };
        let invisible_name = KnockRecord {
            display_name: Some("Bob\u{202E}".to_string()),
            ..knock("bidi", t_epoch(1_000))
        };

        for (what, record) in [
            ("oversize intro", oversize),
            ("control intro", control_intro),
            ("invisible display_name", invisible_name),
        ] {
            let err = cache
                .append(record, t_epoch(1_000))
                .unwrap_err()
                .to_string();
            assert!(err.contains("refusing"), "{what}: {err}");
        }
        assert!(
            !cache.path().exists(),
            "a refused knock must not create the file"
        );

        let at_cap = KnockRecord {
            intro: Some("\u{20ac}".repeat(KNOCK_INTRO_MAX_CHARS)),
            ..knock("max", t_epoch(1_000))
        };
        cache.append(at_cap, t_epoch(1_000)).unwrap();
        assert_eq!(tags(&cache.list(t_epoch(1_000)).unwrap()), vec!["max"]);
    }

    #[test]
    fn append_keeps_a_variation_selector_and_refuses_every_format_character() {
        let tmp = TempDir::new("knocks-vs-vs-cf");
        let cache = KnockCache::new(&tmp.path, 24);
        let heart = "Alex \u{2764}\u{FE0F}";
        let styled = KnockRecord {
            display_name: Some(heart.to_string()),
            intro: Some("hi \u{2764}\u{FE0F} from \u{9053}\u{E0100}".to_string()),
            ..knock("styled", t_epoch(1_000))
        };

        cache.append(styled, t_epoch(1_000)).unwrap();

        let listed = cache.list(t_epoch(1_000)).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].display_name.as_deref(), Some(heart));
        assert_eq!(
            listed[0].intro.as_deref(),
            Some("hi \u{2764}\u{FE0F} from \u{9053}\u{E0100}"),
            "a variation selector is filter grade only: the cache keeps it verbatim"
        );

        for (what, name) in [
            ("soft hyphen", "so\u{00AD}ft"),
            ("Arabic letter mark", "\u{061C}mark"),
            ("Mongolian vowel separator", "mongol\u{180E}ian"),
            ("tag character", "tag\u{E0041}"),
            ("interlinear annotation", "note\u{FFF9}"),
        ] {
            let record = KnockRecord {
                display_name: Some(name.to_string()),
                ..knock(what, t_epoch(1_000))
            };
            let err = cache
                .append(record, t_epoch(1_000))
                .unwrap_err()
                .to_string();
            assert!(err.contains("control or invisible"), "{what}: {err}");
        }
        let listed = cache.list(t_epoch(1_000)).unwrap();
        assert_eq!(listed.len(), 1, "a refused knock leaves the file as it was");
        assert_eq!(listed[0].display_name.as_deref(), Some(heart));
    }

    #[test]
    fn append_refuses_records_the_reader_would_refuse() {
        let tmp = TempDir::new("knocks-refuse-shape");
        let cache = KnockCache::new(&tmp.path, 24);
        let wrong_version = KnockRecord {
            version: KNOCK_RECORD_VERSION + 1,
            ..knock("version", t_epoch(1_000))
        };
        let bad_stamp = KnockRecord {
            received_at: "yesterday".into(),
            ..knock("stamp", t_epoch(1_000))
        };
        let upper_identity = KnockRecord {
            identity_hash: "AB".repeat(16),
            ..knock("id", t_epoch(1_000))
        };
        let short_destination = KnockRecord {
            destination_hash: "abc".to_string(),
            ..knock("dest", t_epoch(1_000))
        };
        let odd_name_hash = KnockRecord {
            name_hash: "AB".repeat(NAME_HASH_LEN),
            ..knock("name-hash", t_epoch(1_000))
        };
        let short_name_hash = KnockRecord {
            name_hash: "a".repeat(NAME_HASH_HEX_LEN - 1),
            ..knock("short-name-hash", t_epoch(1_000))
        };
        let long_name = KnockRecord {
            display_name: Some("n".repeat(MAX_DISPLAY_NAME_BYTES + 1)),
            ..knock("name", t_epoch(1_000))
        };

        for (what, record, needle) in [
            ("wrong version", wrong_version, "version"),
            ("bad received_at", bad_stamp, "RFC 3339"),
            ("upper-case identity_hash", upper_identity, "identity_hash"),
            (
                "short destination_hash",
                short_destination,
                "destination_hash",
            ),
            ("upper-case name_hash", odd_name_hash, "name_hash"),
            ("short name_hash", short_name_hash, "name_hash"),
            ("oversize display_name", long_name, "display_name"),
        ] {
            let err = cache
                .append(record, t_epoch(1_000))
                .unwrap_err()
                .to_string();
            assert!(err.contains("refusing"), "{what}: {err}");
            assert!(err.contains(needle), "{what}: {err}");
        }
        assert!(
            !cache.path().exists(),
            "a refused knock must not create the file"
        );

        cache
            .append(knock("fine", t_epoch(1_000)), t_epoch(1_000))
            .unwrap();
        let bytes_before = fs::read(cache.path()).unwrap();
        let err = cache
            .append(
                KnockRecord {
                    received_at: "yesterday".into(),
                    ..knock("late", t_epoch(1_000))
                },
                t_epoch(1_000),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("refusing"), "{err}");
        assert_eq!(fs::read(cache.path()).unwrap(), bytes_before);
        assert_eq!(
            siblings_of(cache.path()),
            ["knocks.jsonl", "knocks.jsonl.lock"],
            "the atomic write leaves no temp file behind"
        );
    }

    #[test]
    fn a_row_without_a_name_hash_loads_as_unknown() {
        let tmp = TempDir::new("knocks-legacy-row");
        let cache = KnockCache::new(&tmp.path, 24);
        let mut legacy = serde_json::to_value(knock("old", t_epoch(1_000))).unwrap();
        legacy.as_object_mut().unwrap().remove("name_hash");
        cache.write_all(&[]).unwrap();
        fs::write(cache.path(), format!("{legacy}\n")).unwrap();

        let listed = cache.list(t_epoch(1_000)).unwrap();

        assert_eq!(tags(&listed), vec!["old"]);
        assert_eq!(listed[0].name_hash, "");
        cache
            .append(
                KnockRecord {
                    name_hash: String::new(),
                    ..knock("bare", t_epoch(1_000))
                },
                t_epoch(1_000),
            )
            .unwrap();
        assert_eq!(
            tags(&cache.list(t_epoch(1_000)).unwrap()),
            vec!["bare", "old"]
        );
    }

    #[test]
    #[serial_test::serial(knock_cache_overflow)]
    fn append_caps_the_cache_at_max_entries_newest_wins() {
        let tmp = TempDir::new("knocks-cap");
        let cache = KnockCache::new(&tmp.path, 24);
        for n in 0..KNOCK_CACHE_MAX_ENTRIES {
            cache
                .append(knock(&format!("k{n}"), t_epoch(1_000)), t_epoch(1_000))
                .unwrap();
        }
        assert_eq!(
            cache.list(t_epoch(1_000)).unwrap().len(),
            KNOCK_CACHE_MAX_ENTRIES
        );

        cache
            .append(knock("newest", t_epoch(1_001)), t_epoch(1_001))
            .unwrap();

        let listed = cache.list(t_epoch(1_001)).unwrap();
        assert_eq!(listed.len(), KNOCK_CACHE_MAX_ENTRIES);
        assert_eq!(listed[0].display_name.as_deref(), Some("newest"));
        assert_eq!(
            listed[KNOCK_CACHE_MAX_ENTRIES - 1].display_name.as_deref(),
            Some("k1"),
            "the oldest knock is the one that falls off"
        );
        assert_eq!(
            fs::read_to_string(cache.path()).unwrap().lines().count(),
            KNOCK_CACHE_MAX_ENTRIES
        );
    }

    #[test]
    #[serial_test::serial(knock_cache_overflow)]
    fn append_evicts_expired_knocks_before_live_ones_without_warning() {
        install_log_collector();
        let before = overflow_warnings().len();
        let (cache, _tmp) = full_cache(
            "knocks-evict-expired-first",
            KNOCK_CACHE_MAX_ENTRIES - 1,
            3,
            10_000,
        );
        assert_eq!(
            fs::read_to_string(cache.path()).unwrap().lines().count(),
            KNOCK_CACHE_MAX_ENTRIES + 2
        );

        cache
            .append(knock("newest", t_epoch(10_000)), t_epoch(10_000))
            .unwrap();

        let listed = cache.list(t_epoch(10_000)).unwrap();
        assert_eq!(listed.len(), KNOCK_CACHE_MAX_ENTRIES);
        assert_eq!(listed[0].display_name.as_deref(), Some("newest"));
        assert_eq!(
            listed[KNOCK_CACHE_MAX_ENTRIES - 1].display_name.as_deref(),
            Some("k0"),
            "no live knock may go while expired ones remain"
        );
        assert!(!tags(&listed).iter().any(|tag| tag.starts_with("stale")));
        assert_eq!(
            fs::read_to_string(cache.path()).unwrap().lines().count(),
            KNOCK_CACHE_MAX_ENTRIES
        );
        assert_eq!(overflow_warnings().len(), before);
    }

    #[test]
    #[serial_test::serial(knock_cache_overflow)]
    fn append_over_the_cap_drops_the_oldest_live_knock_and_warns_once() {
        install_log_collector();
        let before = overflow_warnings().len();
        let (cache, _tmp) = full_cache("knocks-evict-overflow", KNOCK_CACHE_MAX_ENTRIES, 0, 20_000);

        cache
            .append(knock("newest", t_epoch(20_000)), t_epoch(20_000))
            .unwrap();

        let listed = cache.list(t_epoch(20_000)).unwrap();
        assert_eq!(listed.len(), KNOCK_CACHE_MAX_ENTRIES);
        assert_eq!(listed[0].display_name.as_deref(), Some("newest"));
        assert!(!tags(&listed).contains(&"k0"), "only the oldest goes");
        assert!(tags(&listed).contains(&"k1"));
        let warnings = overflow_warnings();
        assert_eq!(warnings.len(), before + 1, "{warnings:?}");
        assert!(
            warnings
                .last()
                .unwrap()
                .contains("dropped 1 knock still inside the retention window (the oldest)"),
            "{warnings:?}"
        );
    }

    #[test]
    #[serial_test::serial(knock_cache_overflow)]
    fn prune_applies_the_cap_after_expiry() {
        install_log_collector();
        let before = overflow_warnings().len();
        let (cache, _tmp) = full_cache("knocks-prune-cap", KNOCK_CACHE_MAX_ENTRIES, 2, 30_000);
        let path = cache.path().to_path_buf();
        let mut text = fs::read_to_string(&path).unwrap();
        for n in 0..4 {
            text.push_str(
                &serde_json::to_string(&knock(&format!("extra{n}"), t_epoch(29_999))).unwrap(),
            );
            text.push('\n');
        }
        fs::write(&path, text).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap().lines().count(),
            KNOCK_CACHE_MAX_ENTRIES + 6
        );

        assert_eq!(cache.prune(t_epoch(30_000)).unwrap(), 6);

        let listed = cache.list(t_epoch(30_000)).unwrap();
        assert_eq!(listed.len(), KNOCK_CACHE_MAX_ENTRIES);
        assert!(!tags(&listed).iter().any(|tag| tag.starts_with("stale")));
        assert!(!tags(&listed).iter().any(|tag| tag.starts_with("extra")));
        assert_eq!(overflow_warnings().len(), before + 1);
        assert_eq!(cache.prune(t_epoch(30_000)).unwrap(), 0);
        assert_eq!(overflow_warnings().len(), before + 1);
    }

    #[test]
    #[serial_test::serial(knock_cache_overflow)]
    fn append_keeps_only_the_newest_per_identity_and_never_warns_for_it() {
        install_log_collector();
        let before = overflow_warnings().len();
        let tmp = TempDir::new("knocks-per-identity-cap");
        let cache = KnockCache::new(&tmp.path, 24);
        for n in 0..20 {
            cache
                .append(
                    knock_from("a", n, t_epoch(1_000 + u64::from(n))),
                    t_epoch(1_020),
                )
                .unwrap();
        }
        cache
            .append(knock("b", t_epoch(1_020)), t_epoch(1_020))
            .unwrap();

        let listed = cache.list(t_epoch(1_020)).unwrap();
        assert_eq!(listed.len(), KNOCK_CACHE_MAX_PER_IDENTITY + 1);
        assert_eq!(listed[0].display_name.as_deref(), Some("b"));
        let expected: Vec<String> = (4..20).rev().map(|n| format!("a-{n}")).collect();
        assert_eq!(
            tags(&listed[1..]),
            expected,
            "the newest 16 from identity a survive"
        );
        assert!(
            listed[1..]
                .iter()
                .all(|record| record.identity_hash == knock("a", t_epoch(0)).identity_hash)
        );
        assert_eq!(
            fs::read_to_string(cache.path()).unwrap().lines().count(),
            KNOCK_CACHE_MAX_PER_IDENTITY + 1
        );
        assert_eq!(overflow_warnings().len(), before);
    }

    #[test]
    fn a_flood_from_one_identity_does_not_evict_another_identitys_older_knock() {
        let tmp = TempDir::new("knocks-per-identity-flood");
        let cache = KnockCache::new(&tmp.path, 24);
        cache
            .append(knock("b", t_epoch(1_000)), t_epoch(1_000))
            .unwrap();
        for n in 0..40 {
            cache
                .append(
                    knock_from("a", n, t_epoch(2_000 + u64::from(n))),
                    t_epoch(2_040),
                )
                .unwrap();
        }

        let listed = cache.list(t_epoch(2_040)).unwrap();
        assert_eq!(listed.len(), KNOCK_CACHE_MAX_PER_IDENTITY + 1);
        assert_eq!(
            listed.last().unwrap().display_name.as_deref(),
            Some("b"),
            "the older knock from the quiet identity outlives the flood"
        );
        assert_eq!(
            tags(&listed)
                .iter()
                .filter(|tag| tag.starts_with("a-"))
                .count(),
            KNOCK_CACHE_MAX_PER_IDENTITY
        );
        assert_eq!(listed[0].display_name.as_deref(), Some("a-39"));
    }

    #[test]
    fn prune_applies_the_per_identity_cap_and_counts_it() {
        let tmp = TempDir::new("knocks-prune-per-identity");
        let cache = KnockCache::new(&tmp.path, 1);
        let mut records: Vec<KnockRecord> = (0..20)
            .rev()
            .map(|n| knock_from("a", n, t_epoch(10_000)))
            .collect();
        records.push(knock("b", t_epoch(10_000)));
        records.push(knock("stale", t_epoch(10_000 - 3_600)));
        cache.write_all(&records).unwrap();

        assert_eq!(cache.prune(t_epoch(10_000)).unwrap(), 5);

        let listed = cache.list(t_epoch(10_000)).unwrap();
        assert_eq!(listed.len(), KNOCK_CACHE_MAX_PER_IDENTITY + 1);
        assert_eq!(listed[0].display_name.as_deref(), Some("a-19"));
        assert_eq!(
            listed[KNOCK_CACHE_MAX_PER_IDENTITY - 1]
                .display_name
                .as_deref(),
            Some("a-4")
        );
        assert_eq!(listed.last().unwrap().display_name.as_deref(), Some("b"));
        assert_eq!(cache.prune(t_epoch(10_000)).unwrap(), 0);
    }

    #[test]
    fn overflowing_retention_keeps_everything() {
        let tmp = TempDir::new("knocks-forever");
        let cache = KnockCache::new(&tmp.path, u64::MAX);
        cache
            .append(knock("ancient", t_epoch(0)), t_epoch(0))
            .unwrap();

        // The last second RFC 3339 can spell (9999-12-31T23:59:59Z). Anything much later
        // is not a `SystemTime` on Windows, whose clock is i64 100-ns ticks and ends in
        // the year 30828, so `UNIX_EPOCH + Duration` would panic before the cache is asked.
        let far_future = t_epoch(253_402_300_799);
        assert_eq!(cache.prune(far_future).unwrap(), 0);
        assert_eq!(tags(&cache.list(far_future).unwrap()), vec!["ancient"]);
    }

    #[test]
    fn newer_record_version_refuses_naming_the_file() {
        let tmp = TempDir::new("knocks-newer");
        let cache = KnockCache::new(&tmp.path, 24);
        cache
            .append(knock("fine", t_epoch(1_000)), t_epoch(1_000))
            .unwrap();
        let mut newer = serde_json::to_value(knock("future", t_epoch(2_000))).unwrap();
        newer["version"] = serde_json::json!(KNOCK_RECORD_VERSION + 1);
        newer["future_field"] = serde_json::json!(1);
        let existing = fs::read_to_string(cache.path()).unwrap();
        fs::write(cache.path(), format!("{newer}\n\n{existing}")).unwrap();

        let err = cache.list(t_epoch(2_000)).unwrap_err().to_string();

        assert!(err.contains(&cache.path().display().to_string()), "{err}");
        assert!(err.contains("line 1"), "{err}");
        assert!(
            err.contains(&format!("version {}", KNOCK_RECORD_VERSION + 1)),
            "{err}"
        );
        assert!(
            err.contains(&format!("version {KNOCK_RECORD_VERSION}")),
            "{err}"
        );
        assert!(err.contains("upgrade Coyote"), "{err}");
        assert!(err.contains("move the file aside"), "{err}");
        assert!(
            cache
                .append(knock("more", t_epoch(3_000)), t_epoch(3_000))
                .is_err()
        );
        assert!(cache.prune(t_epoch(3_000)).is_err());
    }

    #[test]
    fn pre_baseline_record_version_refuses_as_having_no_migration() {
        let tmp = TempDir::new("knocks-older");
        let cache = KnockCache::new(&tmp.path, 24);
        cache
            .append(knock("fine", t_epoch(1_000)), t_epoch(1_000))
            .unwrap();
        let mut older = serde_json::to_value(knock("ancient", t_epoch(2_000))).unwrap();
        older["version"] = serde_json::json!(0);
        let existing = fs::read_to_string(cache.path()).unwrap();
        fs::write(cache.path(), format!("{existing}{older}\n")).unwrap();

        let err = cache.list(t_epoch(2_000)).unwrap_err().to_string();

        assert!(err.contains(&cache.path().display().to_string()), "{err}");
        assert!(err.contains("line 2"), "{err}");
        assert!(err.contains("version 0"), "{err}");
        assert!(err.contains("no migration"), "{err}");
        assert!(err.contains("move the file aside"), "{err}");
        assert!(!err.contains("upgrade Coyote"), "{err}");
    }

    /// A well-formed version-1 `knocks.jsonl` record (its hashes derived from the
    /// pre-SCOPE application name) refuses the cache with a clear message, on listing and
    /// on the next append, rather than reading as an empty cache or being silently
    /// skipped.
    #[test]
    fn a_well_formed_version_1_record_written_before_scope_refuses_the_cache() {
        assert_eq!(
            KNOCK_RECORD_VERSION, 2,
            "the SCOPE wire rename bumps the knock record 1 -> 2"
        );
        let tmp = TempDir::new("knocks-pre-scope-v1");
        let cache = KnockCache::new(&tmp.path, 24);
        let mut old = serde_json::to_value(knock("pre-scope", t_epoch(1_000))).unwrap();
        old["version"] = serde_json::json!(1);
        fs::create_dir_all(cache.path().parent().unwrap()).unwrap();
        fs::write(cache.path(), format!("{old}\n")).unwrap();

        let err = match cache.list(t_epoch(2_000)) {
            Ok(listed) => panic!(
                "a version-1 knock line must refuse the cache, not list {} records",
                listed.len()
            ),
            Err(err) => err.to_string(),
        };

        assert!(err.contains(&cache.path().display().to_string()), "{err}");
        assert!(err.contains("line 1"), "{err}");
        assert!(err.contains("version 1"), "{err}");
        assert!(err.contains("version 2"), "{err}");
        assert!(err.contains("no migration"), "{err}");
        assert!(err.contains("move the file aside"), "{err}");
        assert!(
            cache
                .append(knock("more", t_epoch(3_000)), t_epoch(3_000))
                .is_err()
        );
    }

    #[test]
    fn a_line_without_a_version_refuses_the_whole_cache() {
        let tmp = TempDir::new("knocks-unversioned");
        let cache = KnockCache::new(&tmp.path, 24);
        cache
            .append(knock("fine", t_epoch(1_000)), t_epoch(1_000))
            .unwrap();
        let mut unversioned = serde_json::to_value(knock("bare", t_epoch(2_000))).unwrap();
        unversioned.as_object_mut().unwrap().remove("version");
        let existing = fs::read_to_string(cache.path()).unwrap();
        fs::write(cache.path(), format!("{existing}{unversioned}\n")).unwrap();

        let err = format!("{:#}", cache.list(t_epoch(2_000)).unwrap_err());

        assert!(err.contains(&cache.path().display().to_string()), "{err}");
        assert!(err.contains("line 2"), "{err}");
        assert!(err.contains("no readable `version` field"), "{err}");
        assert!(err.contains("move the file aside"), "{err}");
        assert!(cache.prune(t_epoch(2_000)).is_err());
    }

    #[test]
    fn concurrent_appends_lose_nothing() {
        let tmp = TempDir::new("knocks-concurrent");
        let cache = std::sync::Arc::new(KnockCache::new(&tmp.path, 24));

        let workers: Vec<_> = (0..4)
            .map(|worker| {
                let cache = cache.clone();
                std::thread::spawn(move || {
                    for i in 0..8 {
                        let at = t_epoch(1_000 + worker * 8 + i);
                        cache
                            .append(knock(&format!("w{worker}-k{i}"), at), at)
                            .unwrap();
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }

        let listed = cache.list(t_epoch(2_000)).unwrap();
        assert_eq!(listed.len(), 32);
        let mut seen = tags(&listed);
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), 32, "every knock must survive, none twice");
        assert_eq!(
            fs::read_to_string(cache.path()).unwrap().lines().count(),
            32
        );
    }

    /// Two `KnockCache`s over one directory share no in-process mutex, as two Coyote
    /// processes of one identity would not; the file lock alone keeps every row.
    #[test]
    fn appends_from_two_caches_over_one_file_lose_nothing() {
        let tmp = TempDir::new("knocks-two-caches");
        let caches = [
            std::sync::Arc::new(KnockCache::new(&tmp.path, 24)),
            std::sync::Arc::new(KnockCache::new(&tmp.path, 24)),
        ];

        let workers: Vec<_> = caches
            .iter()
            .enumerate()
            .map(|(worker, cache)| {
                let cache = cache.clone();
                std::thread::spawn(move || {
                    for i in 0..20 {
                        let at = t_epoch(1_000 + (worker * 20 + i) as u64);
                        cache
                            .append(knock(&format!("c{worker}-k{i}"), at), at)
                            .unwrap();
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }

        let listed = caches[0].list(t_epoch(2_000)).unwrap();
        assert_eq!(listed.len(), 40);
        let mut seen = tags(&listed);
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), 40, "every knock must survive, none twice");
        assert!(caches[1].path().with_added_extension("lock").exists());
    }

    #[test]
    fn unparsable_line_refuses_and_blank_lines_are_skipped() {
        let tmp = TempDir::new("knocks-garbage");
        let cache = KnockCache::new(&tmp.path, 24);
        cache
            .append(knock("fine", t_epoch(1_000)), t_epoch(1_000))
            .unwrap();
        let existing = fs::read_to_string(cache.path()).unwrap();

        fs::write(cache.path(), format!("\n{existing}\n")).unwrap();
        assert_eq!(tags(&cache.list(t_epoch(1_000)).unwrap()), vec!["fine"]);

        fs::write(cache.path(), format!("{existing}{{not json\n")).unwrap();
        let err = format!("{:#}", cache.list(t_epoch(1_000)).unwrap_err());
        assert!(err.contains("line 2"), "{err}");
        assert!(err.contains(&cache.path().display().to_string()), "{err}");

        let bad_stamp = existing.replace(&rfc3339_utc(t_epoch(1_000)), "yesterday");
        fs::write(cache.path(), bad_stamp).unwrap();
        let err = cache.list(t_epoch(1_000)).unwrap_err().to_string();
        assert!(err.contains("RFC 3339"), "{err}");
    }

    const GOLDEN_KNOCKS: &str = concat!(
        r#"{"version":2,"received_at":"1970-01-01T01:18:20Z","identity_hash":"66666666666666666666666666666666","destination_hash":"77777777777777777777777777777777","name_hash":"88888888888888888888","display_name":"new","intro":"hello","hops":3}"#,
        "\n",
        r#"{"version":2,"received_at":"1970-01-01T01:06:40Z","identity_hash":"44444444444444444444444444444444","destination_hash":"55555555555555555555555555555555","name_hash":"","display_name":null,"intro":"hi","hops":2}"#,
        "\n",
    );

    /// The bytes on disk, field order and trailing newline included. Each append goes
    /// to the head, and the eviction after it drops a knock past the retention.
    #[test]
    fn the_knock_cache_writes_these_exact_bytes_newest_first() {
        let tmp = TempDir::new("knocks-golden");
        let cache = KnockCache::new(&tmp.path, 1);
        let old = KnockRecord {
            version: KNOCK_RECORD_VERSION,
            received_at: Rfc3339::at(t_epoch(1_000)),
            identity_hash: fake_hash(0x11),
            destination_hash: fake_hash(0x22),
            name_hash: "33".repeat(NAME_HASH_LEN),
            display_name: Some("old".to_string()),
            intro: None,
            hops: 1,
        };
        let mid = KnockRecord {
            version: KNOCK_RECORD_VERSION,
            received_at: Rfc3339::at(t_epoch(4_000)),
            identity_hash: fake_hash(0x44),
            destination_hash: fake_hash(0x55),
            name_hash: String::new(),
            display_name: None,
            intro: Some("hi".to_string()),
            hops: 2,
        };
        let new = KnockRecord {
            version: KNOCK_RECORD_VERSION,
            received_at: Rfc3339::at(t_epoch(4_700)),
            identity_hash: fake_hash(0x66),
            destination_hash: fake_hash(0x77),
            name_hash: "88".repeat(NAME_HASH_LEN),
            display_name: Some("new".to_string()),
            intro: Some("hello".to_string()),
            hops: 3,
        };
        cache.append(old.clone(), t_epoch(1_000)).unwrap();
        cache.append(mid.clone(), t_epoch(4_000)).unwrap();
        assert_eq!(cache.list(t_epoch(4_000)).unwrap(), [mid, old]);

        cache.append(new, t_epoch(4_700)).unwrap();

        assert_eq!(fs::read_to_string(cache.path()).unwrap(), GOLDEN_KNOCKS);
    }

    /// A file read and written straight back is byte-identical, a stamp with an offset
    /// and a fraction included.
    #[test]
    fn the_knock_cache_writes_back_what_it_read_byte_for_byte() {
        let tmp = TempDir::new("knocks-golden-rewrite");
        let cache = KnockCache::new(&tmp.path, 24);
        fs::create_dir_all(cache.path().parent().unwrap()).unwrap();
        let offset = GOLDEN_KNOCKS.replace("1970-01-01T01:06:40Z", "1970-01-01T06:06:40.5+05:00");
        assert_ne!(offset, GOLDEN_KNOCKS, "the offset stamp is in the file");

        for text in [GOLDEN_KNOCKS, &offset] {
            fs::write(cache.path(), text).unwrap();
            let records = cache.file.list().unwrap();
            cache.file.write_all(&records).unwrap();
            assert_eq!(fs::read_to_string(cache.path()).unwrap(), text);
        }
    }

    /// Each line the reader refuses, by the whole text of its refusal.
    #[test]
    fn every_load_refusal_is_pinned_word_for_word() {
        let tmp = TempDir::new("knocks-refusal-text");
        let cache = KnockCache::new(&tmp.path, 24);
        cache
            .append(knock("fine", t_epoch(1_000)), t_epoch(1_000))
            .unwrap();
        let path = cache.path().display().to_string();
        let remedy = "It is cache: move the file aside to start fresh.";
        type Edit = fn(&mut serde_json::Value);
        let edits: [(Edit, String); 5] = [
            (
                |line| {
                    line.as_object_mut().unwrap().remove("version");
                },
                format!(
                    "Mesh cache of requests to be trusted '{path}' line 1 has no readable `version` field, so its shape is unknown; this Coyote writes version 2. {remedy}"
                ),
            ),
            (
                |line| line["version"] = serde_json::json!(3),
                format!(
                    "Mesh cache of requests to be trusted '{path}' line 1 is version 3 but this Coyote writes version 2. A newer Coyote wrote it: upgrade Coyote to read it. {remedy}"
                ),
            ),
            (
                |line| line["version"] = serde_json::json!(1),
                format!(
                    "Mesh cache of requests to be trusted '{path}' line 1 is version 1 but this Coyote writes version 2. It predates this layout and no migration exists for versions before 2. {remedy}"
                ),
            ),
            (
                |line| line["note"] = serde_json::json!("hand edited"),
                format!(
                    "Mesh cache of requests to be trusted '{path}' line 1 is not a record of a request to be trusted. {remedy}"
                ),
            ),
            (
                |line| line["received_at"] = serde_json::json!("yesterday"),
                format!(
                    "Mesh cache of requests to be trusted '{path}' line 1 has a `received_at` that is not an RFC 3339 timestamp. {remedy}"
                ),
            ),
        ];
        for (edit, expected) in edits {
            let mut line = serde_json::to_value(knock("fine", t_epoch(1_000))).unwrap();
            edit(&mut line);
            fs::write(cache.path(), format!("{line}\n")).unwrap();
            assert_eq!(
                cache.list(t_epoch(1_000)).unwrap_err().to_string(),
                expected
            );
        }

        fs::remove_file(cache.path()).unwrap();
        fs::create_dir(cache.path()).unwrap();
        assert_eq!(
            cache.list(t_epoch(1_000)).unwrap_err().to_string(),
            format!("Failed to read mesh cache of requests to be trusted '{path}'")
        );
    }

    /// A record that fails to serialize cannot be built from these types, so the noun in
    /// "Failed to serialize a mesh {}" is pinned here instead of through a write.
    #[test]
    fn the_serialize_failure_nouns_are_pinned_word_for_word() {
        assert_eq!(
            <KnockRecord as StoreRecord>::SERIALIZE_NOUN,
            "request to be trusted"
        );
        assert_eq!(<GrantRecord as StoreRecord>::SERIALIZE_NOUN, "grant");
    }

    #[test]
    fn a_lock_that_cannot_be_opened_is_named() {
        let tmp = TempDir::new("knocks-lock-open");
        let cache = KnockCache::new(&tmp.path, 24);
        let lock_path = cache.path().with_added_extension("lock");
        fs::create_dir_all(&lock_path).unwrap();

        let err = cache
            .append(knock("fine", t_epoch(1_000)), t_epoch(1_000))
            .unwrap_err()
            .to_string();

        assert_eq!(
            err,
            format!(
                "Failed to open the lock of the mesh cache of requests to be trusted '{}'",
                lock_path.display()
            )
        );
    }

    /// Every record `append` refuses, by the whole text, each one refused while every
    /// field checked after it is bad too, so the order of the checks is pinned.
    fn append_refusals(cache: &KnockCache) -> Vec<String> {
        let mut record = KnockRecord {
            version: KNOCK_RECORD_VERSION + 1,
            received_at: "yesterday".into(),
            identity_hash: "AB".repeat(16),
            destination_hash: "abc".to_string(),
            name_hash: "a".repeat(NAME_HASH_HEX_LEN - 1),
            display_name: Some(format!("{}\u{7}", "n".repeat(MAX_DISPLAY_NAME_BYTES))),
            intro: Some(format!("{}\u{7}", "x".repeat(KNOCK_INTRO_MAX_CHARS))),
            hops: 1,
        };
        let fixes: [fn(&mut KnockRecord); 9] = [
            |_| {},
            |record| record.version = KNOCK_RECORD_VERSION,
            |record| record.received_at = Rfc3339::at(t_epoch(1_000)),
            |record| record.identity_hash = fake_hash(0x11),
            |record| record.destination_hash = fake_hash(0x22),
            |record| record.name_hash = String::new(),
            |record| record.display_name = Some("Bob\u{7}".to_string()),
            |record| record.intro = Some("hi\u{7}".to_string()),
            |record| record.intro = None,
        ];
        fixes
            .into_iter()
            .map(|fix| {
                fix(&mut record);
                cache
                    .append(record.clone(), t_epoch(1_000))
                    .unwrap_err()
                    .to_string()
            })
            .collect()
    }

    const APPEND_REFUSALS: [&str; 9] = [
        "A request to be trusted is version 3 but this Coyote writes version 2; refusing to cache it.",
        "The `received_at` of a request to be trusted is not an RFC 3339 timestamp; refusing to cache it.",
        "The identity_hash of a request to be trusted is not 32 lowercase hex characters; refusing to cache it.",
        "The destination_hash of a request to be trusted is not 32 lowercase hex characters; refusing to cache it.",
        "The name_hash of a request to be trusted is neither empty nor 20 lowercase hex characters; refusing to cache it.",
        "The display_name of a request to be trusted is longer than 64 bytes; refusing to cache it.",
        "The intro of a request to be trusted is longer than 200 characters; refusing to cache it.",
        "The intro of a request to be trusted contains control or invisible characters; refusing to cache it.",
        "The display_name of a request to be trusted contains control or invisible characters; refusing to cache it.",
    ];

    /// A refused knock is refused before the lock: it creates no directory, and it does
    /// not wait on a lock another process holds.
    #[test]
    fn append_refuses_word_for_word_before_taking_the_lock() {
        let tmp = TempDir::new("knocks-refused-before-lock");
        let cache = KnockCache::new(&tmp.path, 24);

        assert_eq!(append_refusals(&cache), APPEND_REFUSALS);
        assert!(!tmp.path.join("mesh").exists());

        let cache = std::sync::Arc::new(cache);
        let held = lock_waits::hold_file_lock(cache.path());
        let (sent, refusals) = std::sync::mpsc::channel();
        let refuser = std::thread::spawn({
            let cache = std::sync::Arc::clone(&cache);
            move || sent.send(append_refusals(&cache)).unwrap()
        });
        let refused = refusals.recv_timeout(Duration::from_secs(10));
        drop(held);
        refuser.join().unwrap();

        assert_eq!(
            refused.expect("a refused knock waited on the lock"),
            APPEND_REFUSALS
        );
        assert!(!cache.path().exists());
    }

    /// A bad line is found by a reader that already holds the lock, so a prune of a
    /// corrupt cache waits for the holder before it refuses.
    #[test]
    fn a_prune_of_a_corrupt_cache_waits_for_the_lock_before_refusing() {
        let tmp = TempDir::new("knocks-corrupt-under-lock");
        let cache = std::sync::Arc::new(KnockCache::new(&tmp.path, 24));
        fs::create_dir_all(cache.path().parent().unwrap()).unwrap();
        fs::write(cache.path(), "not json\n").unwrap();
        let lock_path = cache.path().with_added_extension("lock");
        let held = lock_waits::hold_file_lock(cache.path());
        let since = lock_waits::arrivals_on(&lock_path);
        let (sent, pruned) = std::sync::mpsc::channel();
        let pruner = std::thread::spawn({
            let cache = std::sync::Arc::clone(&cache);
            move || sent.send(cache.prune(t_epoch(1_000))).unwrap()
        });

        lock_waits::wait_for_a_writer_on(&lock_path, since, Duration::from_secs(10));
        let early = pruned.recv_timeout(Duration::from_millis(300));
        let waiting = early.is_err();
        drop(held);
        let err = early
            .or_else(|_| pruned.recv_timeout(Duration::from_secs(10)))
            .expect("the prune returns once the holder lets go")
            .unwrap_err()
            .to_string();
        pruner.join().unwrap();

        assert!(waiting, "{err}");
        assert!(err.contains("no readable `version` field"), "{err}");
    }

    /// A knock waits on the file lock for as long as another process holds it, well
    /// past the bounded wait other stores give up after, and lands once it is let go.
    #[test]
    fn an_append_waits_on_the_file_lock_without_a_bound() {
        let tmp = TempDir::new("knocks-unbounded-lock-wait");
        let cache = std::sync::Arc::new(KnockCache::new(&tmp.path, 24));
        let held = lock_waits::hold_file_lock(cache.path());
        let writer = std::thread::spawn({
            let cache = std::sync::Arc::clone(&cache);
            move || cache.append(knock("late", t_epoch(1_000)), t_epoch(1_000))
        });

        std::thread::sleep(lock_waits::WELL_PAST_ANY_BOUNDED_WAIT);
        let waiting = !writer.is_finished();
        drop(held);
        writer.join().unwrap().unwrap();

        assert!(waiting);
        assert_eq!(tags(&cache.list(t_epoch(1_000)).unwrap()), ["late"]);
    }

    /// A writer that took a free lock and let it go before anyone looked still counts as
    /// having reached it.
    #[test]
    fn a_writer_past_a_free_lock_still_counts_as_having_reached_it() {
        let tmp = TempDir::new("knocks-lock-arrival");
        let cache = KnockCache::new(&tmp.path, 24);

        cache
            .append(knock("fine", t_epoch(1_000)), t_epoch(1_000))
            .unwrap();

        lock_waits::wait_for_a_writer_on(
            &cache.path().with_added_extension("lock"),
            0,
            Duration::from_millis(100),
        );
    }

    /// The data file is the temp file renamed into place, so its `0o600` under umask 0
    /// is the temp's create mode; a file left `0o644` by hand is replaced the same way.
    /// The directory and the lock file are created owner-only too.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn the_data_file_directory_and_lock_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        fn mode(path: &Path) -> u32 {
            fs::metadata(path).unwrap().permissions().mode() & 0o777
        }
        let _umask = crate::testing::UmaskGuard::zero();
        let tmp = TempDir::new("knocks-modes");
        let cache = KnockCache::new(&tmp.path, 24);
        let dir = cache.path().parent().unwrap().to_path_buf();
        let lock_path = cache.path().with_added_extension("lock");
        assert!(!dir.exists());

        cache
            .append(knock("first", t_epoch(1_000)), t_epoch(1_000))
            .unwrap();

        assert_eq!(mode(cache.path()), 0o600);
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&lock_path), 0o600);
        fs::set_permissions(cache.path(), fs::Permissions::from_mode(0o644)).unwrap();
        cache
            .append(knock("second", t_epoch(1_000)), t_epoch(1_000))
            .unwrap();
        assert_eq!(mode(cache.path()), 0o600, "after a rewrite");
        assert_eq!(
            siblings_of(cache.path()),
            ["knocks.jsonl", "knocks.jsonl.lock"],
            "the atomic write leaves no temp file behind"
        );
    }
}
