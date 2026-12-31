//! The invite codes this session has handed out and not yet seen used up, in
//! `<cache_dir>/mesh/invites.jsonl`. Only the SHA-256 of each token is kept: the code
//! itself exists only in what `create` returns, so whoever reads the file cannot redeem
//! an invite from it.
//!
//! The cache dir is the user's, not the session's, so every session of the user that
//! runs with the same cache dir shares this one file: an invite made in one session can
//! be accepted from another.

use crate::mesh::announce::is_control_or_invisible;
use crate::mesh::invite::{InviteCode, TOKEN_LEN};
use crate::mesh::jsonl::{JsonlStore, LockWait, StoreOptions, StoreRecord};
use crate::mesh::schema::{Remedy, Store};
use crate::mesh::{Rfc3339, decode_hex, hex_lower, mesh_cache_dir};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::{Duration, SystemTime};
use subtle::{Choice, ConditionallySelectable, ConstantTimeEq};

pub(crate) const INVITE_RECORD_VERSION: u64 = 1;

pub(crate) const INVITE_LABEL_MAX_CHARS: usize = 80;

const TOKEN_SHA256_HEX_LEN: usize = 64;

/// How many leading hex characters of `token_sha256` make the id the invite list shows.
const INVITE_ID_LEN: usize = 6;

/// The shortest id prefix `cancel_by_label_or_id` takes, so a short stray word cancels
/// nothing.
const INVITE_ID_PREFIX_MIN: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum InviteScope {
    Session,
    User,
}

/// One line of `invites.jsonl`. It rejects fields it does not know, so any change to the
/// layout bumps `INVITE_RECORD_VERSION` and a reader refuses the whole file on a version
/// it does not write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InviteRecord {
    pub version: u64,
    /// Lower-hex SHA-256 of the token the invite code carries.
    pub token_sha256: String,
    pub created: Rfc3339,
    pub expires: Rfc3339,
    /// Never 0 on disk: the use that takes it to 0 removes the record.
    pub uses_left: u32,
    pub scope: InviteScope,
    pub label: Option<String>,
}

const INVITE_STORE: Store = Store {
    store: "invites",
    record: "invite",
    version: INVITE_RECORD_VERSION,
    remedy: Remedy::UserFile("is your list of open invite codes, and a fresh one has none"),
};

const STORE_OPTIONS: StoreOptions = StoreOptions {
    lock_wait: LockWait::Blocking,
};

fn is_lower_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl StoreRecord for InviteRecord {
    // Spelled with its path because the schema scan takes every `: Store =` for a
    // literal; this one names the literal above, which the scan does read.
    const NAMES: crate::mesh::schema::Store = INVITE_STORE;

    fn stamp(&self) -> (&'static str, &str) {
        ("created", self.created.raw())
    }

    fn stamp_time(&self) -> Option<SystemTime> {
        self.created.time()
    }

    fn validate(&self) -> Result<()> {
        if self.version != INVITE_RECORD_VERSION {
            bail!(
                "An invite is version {} but this Coyote writes version {INVITE_RECORD_VERSION}; refusing to save it.",
                self.version
            );
        }
        let Some(created) = self.created.time() else {
            bail!("The `created` of an invite is not an RFC 3339 timestamp; refusing to save it.");
        };
        let Some(expires) = self.expires.time() else {
            bail!("The `expires` of an invite is not an RFC 3339 timestamp; refusing to save it.");
        };
        if expires <= created {
            bail!("An invite must expire after it is created; refusing to save it.");
        }
        if !is_lower_hex(&self.token_sha256, TOKEN_SHA256_HEX_LEN) {
            bail!(
                "The token_sha256 of an invite is not {TOKEN_SHA256_HEX_LEN} lowercase hex characters; refusing to save it."
            );
        }
        if self.uses_left == 0 {
            bail!("An invite needs at least 1 use; refusing to save it.");
        }
        if let Some(label) = &self.label {
            if label.chars().count() > INVITE_LABEL_MAX_CHARS {
                bail!(
                    "The label of an invite is longer than {INVITE_LABEL_MAX_CHARS} characters; refusing to save it."
                );
            }
            if label.chars().any(is_control_or_invisible) {
                bail!(
                    "The label of an invite contains control or invisible characters; refusing to save it."
                );
            }
        }
        Ok(())
    }

    fn refuse_loaded(&self) -> Option<&'static str> {
        if self.expires.time().is_none() {
            Some("has an `expires` that is not an RFC 3339 timestamp")
        } else if !is_lower_hex(&self.token_sha256, TOKEN_SHA256_HEX_LEN) {
            Some("has a `token_sha256` that is not 64 lowercase hex characters")
        } else if self.uses_left == 0 {
            Some("has no uses left")
        } else if self
            .label
            .as_ref()
            .is_some_and(|label| label.chars().count() > INVITE_LABEL_MAX_CHARS)
        {
            Some("has a `label` longer than 80 characters")
        } else if self
            .label
            .as_ref()
            .is_some_and(|label| label.chars().any(is_control_or_invisible))
        {
            Some("has a `label` with control or invisible characters")
        } else {
            None
        }
    }
}

impl InviteRecord {
    fn is_open(&self, now: SystemTime) -> bool {
        self.uses_left >= 1 && self.expires.time().is_some_and(|expires| now < expires)
    }

    /// The short id the invite list shows. It names the hash, never the token, so showing
    /// it gives nothing away.
    pub(crate) fn id(&self) -> &str {
        &self.token_sha256[..INVITE_ID_LEN]
    }
}

/// The index of the open record whose hash is SHA-256 of `token`. Every record is
/// compared and none ends the walk early, so the time taken does not tell which record
/// matched, or whether any did.
fn find_open(records: &[InviteRecord], token: &[u8; TOKEN_LEN], now: SystemTime) -> Option<usize> {
    let wanted: [u8; 32] = Sha256::digest(token).into();
    let mut found = Choice::from(0);
    let mut at = 0u64;
    for (record, index) in records.iter().zip(0u64..) {
        let stored = decode_hex(&record.token_sha256)
            .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
            .map_or(Choice::from(0), |stored| stored.ct_eq(&wanted));
        let hit = stored & Choice::from(u8::from(record.is_open(now)));
        at.conditional_assign(&index, hit);
        found |= hit;
    }
    bool::from(found)
        .then(|| usize::try_from(at).ok())
        .flatten()
}

fn prune(records: &mut Vec<InviteRecord>, now: SystemTime) -> bool {
    let before = records.len();
    records.retain(|record| record.is_open(now));
    records.len() < before
}

/// The indexes of the open records labelled exactly `word` or, when none is, of those
/// whose hash starts with `word` taken as an id prefix of at least
/// `INVITE_ID_PREFIX_MIN` hex characters.
fn matching_open(records: &[InviteRecord], word: &str, now: SystemTime) -> Vec<usize> {
    let open_where = |hit: &dyn Fn(&InviteRecord) -> bool| -> Vec<usize> {
        records
            .iter()
            .enumerate()
            .filter(|(_, record)| record.is_open(now) && hit(record))
            .map(|(index, _)| index)
            .collect()
    };
    let labelled = open_where(&|record| record.label.as_deref() == Some(word));
    if !labelled.is_empty() {
        return labelled;
    }
    let prefix = word.to_ascii_lowercase();
    if prefix.len() < INVITE_ID_PREFIX_MIN || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Vec::new();
    }
    open_where(&|record| record.token_sha256.starts_with(&prefix))
}

pub(crate) struct NewInvite {
    pub scope: InviteScope,
    pub lifetime: Duration,
    pub uses: u32,
    pub label: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Redeemed<T> {
    NoOpenInvite,
    Spent(T),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LabelOrIdCancel {
    Cancelled,
    NoMatch,
    /// More than one open invite matched, so none was cancelled; their ids.
    Ambiguous(Vec<String>),
}

pub(crate) struct InviteStore {
    file: JsonlStore<InviteRecord>,
}

impl InviteStore {
    pub(crate) fn new(cache_dir: &Path) -> Self {
        Self {
            file: JsonlStore::new(
                mesh_cache_dir(cache_dir).join("invites.jsonl"),
                STORE_OPTIONS,
            ),
        }
    }

    #[cfg(test)]
    pub(crate) fn path(&self) -> &Path {
        self.file.path()
    }

    pub(crate) fn create(
        &self,
        session_address: [u8; 16],
        invite: NewInvite,
        now: SystemTime,
    ) -> Result<InviteCode> {
        let Some(expires) = now.checked_add(invite.lifetime) else {
            bail!("An invite's expiry lies beyond what a timestamp can hold; refusing to save it.");
        };
        let token = fresh_token(&mut rand::rng());
        let record = InviteRecord {
            version: INVITE_RECORD_VERSION,
            token_sha256: hex_lower(&Sha256::digest(token)),
            created: Rfc3339::at(now),
            expires: Rfc3339::at(expires),
            uses_left: invite.uses,
            scope: invite.scope,
            label: invite.label,
        };
        record.validate()?;
        self.file.with_locked(|mut records| {
            prune(&mut records, now);
            records.push(record);
            self.file.write_all(&records)
        })?;
        Ok(InviteCode::new(session_address, token))
    }

    /// The open invites in file order; the file is not touched.
    pub(crate) fn list(&self, now: SystemTime) -> Result<Vec<InviteRecord>> {
        let mut records = self.file.list()?;
        records.retain(|record| record.is_open(now));
        Ok(records)
    }

    /// Takes the token from the code the user was given, since the file holds only its
    /// hash. `Ok(false)` when no open invite carries it.
    pub(crate) fn cancel(&self, token: &[u8; TOKEN_LEN], now: SystemTime) -> Result<bool> {
        let cancelled = self.file.with_locked_if_exists(|mut records| {
            let found = find_open(&records, token, now);
            if let Some(index) = found {
                records.remove(index);
            }
            if prune(&mut records, now) || found.is_some() {
                self.file.write_all(&records)?;
            }
            Ok(found.is_some())
        })?;
        Ok(cancelled.unwrap_or(false))
    }

    /// Cancels the one open invite `word` names, by exact label first and then by id
    /// prefix, for an invite whose code is gone. Neither is secret, unlike the token
    /// `cancel` takes, so plain comparison is fine.
    pub(crate) fn cancel_by_label_or_id(
        &self,
        word: &str,
        now: SystemTime,
    ) -> Result<LabelOrIdCancel> {
        let outcome = self.file.with_locked_if_exists(|mut records| {
            let outcome = match matching_open(&records, word, now).as_slice() {
                [] => LabelOrIdCancel::NoMatch,
                &[index] => {
                    records.remove(index);
                    LabelOrIdCancel::Cancelled
                }
                many => LabelOrIdCancel::Ambiguous(
                    many.iter()
                        .map(|&index| records[index].id().to_string())
                        .collect(),
                ),
            };
            if prune(&mut records, now) || outcome == LabelOrIdCancel::Cancelled {
                self.file.write_all(&records)?;
            }
            Ok(outcome)
        })?;
        Ok(outcome.unwrap_or(LabelOrIdCancel::NoMatch))
    }

    /// Runs `act` on the open invite `token` matches and spends one of its uses, with the
    /// store locked from the lookup through the write, so a use is checked, acted on and
    /// spent once even when two redeems race. `act` is not called when no open invite
    /// matches; when it fails, nothing is written, no use is spent and its error comes
    /// back. When `act` succeeds but the write then fails, what `act` did stands, no use
    /// is spent and the write's error comes back.
    pub(crate) fn redeem<T>(
        &self,
        token: &[u8; TOKEN_LEN],
        now: SystemTime,
        act: impl FnOnce(&InviteRecord) -> Result<T>,
    ) -> Result<Redeemed<T>> {
        let redeemed = self.file.with_locked_if_exists(|mut records| {
            let outcome = match find_open(&records, token, now) {
                None => Redeemed::NoOpenInvite,
                Some(index) => {
                    let value = act(&records[index])?;
                    records[index].uses_left -= 1;
                    if records[index].uses_left == 0 {
                        records.remove(index);
                    }
                    Redeemed::Spent(value)
                }
            };
            if prune(&mut records, now) || matches!(outcome, Redeemed::Spent(_)) {
                self.file.write_all(&records)?;
            }
            Ok(outcome)
        })?;
        Ok(redeemed.unwrap_or(Redeemed::NoOpenInvite))
    }
}

/// Generic over `CryptoRng` so a generator that is not cryptographically secure cannot
/// be passed in.
fn fresh_token(rng: &mut impl rand::CryptoRng) -> [u8; TOKEN_LEN] {
    let mut token = [0; TOKEN_LEN];
    rng.fill_bytes(&mut token);
    token
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{TempDir, t_epoch};
    use super::*;
    use crate::source_scan;
    use anyhow::anyhow;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};

    const ADDRESS: [u8; 16] = [7; 16];
    const REMEDY: &str = "Fix the file or move the file aside to start fresh; it is your list of open invite codes, and a fresh one has none.";

    fn store(tag: &str) -> (InviteStore, TempDir) {
        let tmp = TempDir::new(tag);
        (InviteStore::new(&tmp.path), tmp)
    }

    fn invite(uses: u32, lifetime_secs: u64) -> NewInvite {
        NewInvite {
            scope: InviteScope::Session,
            lifetime: Duration::from_secs(lifetime_secs),
            uses,
            label: Some("for Bob".to_string()),
        }
    }

    fn token_of(store: &InviteStore, new: NewInvite, now: SystemTime) -> [u8; TOKEN_LEN] {
        *store.create(ADDRESS, new, now).unwrap().token()
    }

    fn consume(store: &InviteStore, token: &[u8; TOKEN_LEN], now: SystemTime) -> Redeemed<()> {
        store.redeem(token, now, |_| Ok(())).unwrap()
    }

    fn on_disk(store: &InviteStore) -> Vec<InviteRecord> {
        store.file.list().unwrap()
    }

    fn record() -> InviteRecord {
        InviteRecord {
            version: INVITE_RECORD_VERSION,
            token_sha256: "ab".repeat(32),
            created: Rfc3339::at(t_epoch(1_000)),
            expires: Rfc3339::at(t_epoch(2_000)),
            uses_left: 1,
            scope: InviteScope::User,
            label: None,
        }
    }

    #[test]
    fn the_file_holds_the_hash_of_the_token_and_never_the_token() {
        let (store, _tmp) = store("invites-hash-only");

        let code = store
            .create(ADDRESS, invite(1, 600), t_epoch(1_000))
            .unwrap();

        let text = fs::read_to_string(store.path()).unwrap();
        let token = code.token();
        let printed = code.to_string();
        let ungrouped: String = printed["mesh-".len()..]
            .chars()
            .filter(|&c| c != '-')
            .collect();
        assert!(!text.contains(&hex_lower(token)), "{text}");
        assert!(!text.contains(&printed), "{text}");
        assert!(!text.contains(&ungrouped), "{text}");
        assert!(!text.contains(&ungrouped.to_ascii_lowercase()), "{text}");
        assert!(text.contains(&hex_lower(&Sha256::digest(token))), "{text}");
        assert_eq!(code.session_address(), &ADDRESS);
    }

    #[test]
    fn create_writes_the_record_it_was_asked_for() {
        let (store, _tmp) = store("invites-create");

        let code = store
            .create(
                ADDRESS,
                NewInvite {
                    scope: InviteScope::User,
                    lifetime: Duration::from_secs(600),
                    uses: 3,
                    label: Some("team".to_string()),
                },
                t_epoch(1_000),
            )
            .unwrap();

        assert_eq!(
            on_disk(&store),
            [InviteRecord {
                version: INVITE_RECORD_VERSION,
                token_sha256: hex_lower(&Sha256::digest(code.token())),
                created: "1970-01-01T00:16:40Z".into(),
                expires: "1970-01-01T00:26:40Z".into(),
                uses_left: 3,
                scope: InviteScope::User,
                label: Some("team".to_string()),
            }]
        );
        let line = fs::read_to_string(store.path()).unwrap();
        assert!(line.contains(r#""scope":"user""#), "{line}");
    }

    #[test]
    fn redeeming_consumes_one_use_and_the_last_use_removes_the_record() {
        let (store, _tmp) = store("invites-consume");
        let token = token_of(&store, invite(2, 600), t_epoch(1_000));

        assert_eq!(consume(&store, &token, t_epoch(1_100)), Redeemed::Spent(()));
        assert_eq!(on_disk(&store)[0].uses_left, 1);

        assert_eq!(consume(&store, &token, t_epoch(1_200)), Redeemed::Spent(()));
        assert!(on_disk(&store).is_empty());
        assert_eq!(
            consume(&store, &token, t_epoch(1_300)),
            Redeemed::NoOpenInvite
        );
    }

    #[test]
    fn the_act_sees_the_matching_record_and_its_value_comes_back() {
        let (store, _tmp) = store("invites-act-sees");
        let token = token_of(&store, invite(2, 600), t_epoch(1_000));
        token_of(&store, invite(1, 600), t_epoch(1_000));

        let seen = store
            .redeem(&token, t_epoch(1_100), |record| Ok(record.uses_left))
            .unwrap();

        assert_eq!(seen, Redeemed::Spent(2));
    }

    #[test]
    fn redeeming_also_prunes_expired_invites() {
        let (store, _tmp) = store("invites-redeem-prunes");
        token_of(&store, invite(1, 100), t_epoch(1_000));
        let token = token_of(&store, invite(2, 600), t_epoch(1_000));

        assert_eq!(consume(&store, &token, t_epoch(1_200)), Redeemed::Spent(()));
        assert_eq!(on_disk(&store).len(), 1);
        assert_eq!(on_disk(&store)[0].uses_left, 1);
    }

    #[test]
    fn an_act_that_errors_consumes_nothing_and_its_error_comes_back() {
        let (store, _tmp) = store("invites-act-error");
        token_of(&store, invite(1, 100), t_epoch(1_000));
        let token = token_of(&store, invite(1, 600), t_epoch(1_000));
        let before = fs::read_to_string(store.path()).unwrap();

        let err = store
            .redeem::<()>(&token, t_epoch(1_200), |_| Err(anyhow!("trust failed")))
            .unwrap_err();

        assert_eq!(err.to_string(), "trust failed");
        assert_eq!(fs::read_to_string(store.path()).unwrap(), before);
        assert_eq!(consume(&store, &token, t_epoch(1_300)), Redeemed::Spent(()));
    }

    #[test]
    fn an_act_that_errors_leaves_every_use_and_a_later_redeem_spends_one() {
        let (store, _tmp) = store("invites-act-error-multi-use");
        let token = token_of(&store, invite(3, 600), t_epoch(1_000));
        let before = fs::read_to_string(store.path()).unwrap();

        let err = store
            .redeem::<()>(&token, t_epoch(1_100), |_| Err(anyhow!("trust failed")))
            .unwrap_err();

        assert_eq!(err.to_string(), "trust failed");
        assert_eq!(fs::read_to_string(store.path()).unwrap(), before);
        assert_eq!(on_disk(&store)[0].uses_left, 3);
        assert_eq!(consume(&store, &token, t_epoch(1_200)), Redeemed::Spent(()));
        assert_eq!(on_disk(&store)[0].uses_left, 2);
    }

    #[test]
    fn an_act_that_succeeds_before_the_write_fails_stands_and_spends_nothing() {
        let (store, tmp) = store("invites-act-then-write-fails");
        let token = token_of(&store, invite(1, 600), t_epoch(1_000));
        let before = fs::read_to_string(store.path()).unwrap();
        let aside = tmp.path.join("invites.jsonl.aside");
        let acted = AtomicUsize::new(0);

        let err = store
            .redeem(&token, t_epoch(1_100), |_| {
                acted.fetch_add(1, Ordering::SeqCst);
                fs::rename(store.path(), &aside)?;
                fs::create_dir_all(store.path().join("blocks-the-rename"))?;
                Ok(())
            })
            .unwrap_err();

        assert!(format!("{err:#}").contains("Failed to write"), "{err:#}");
        assert_eq!(acted.load(Ordering::SeqCst), 1);
        fs::remove_dir_all(store.path()).unwrap();
        fs::rename(&aside, store.path()).unwrap();
        assert_eq!(fs::read_to_string(store.path()).unwrap(), before);
        assert_eq!(consume(&store, &token, t_epoch(1_200)), Redeemed::Spent(()));
    }

    #[test]
    fn every_invite_that_is_not_open_gives_the_same_outcome_without_running_the_act() {
        let (store, _tmp) = store("invites-not-open");
        let expired = token_of(&store, invite(1, 100), t_epoch(1_000));
        let cancelled = token_of(&store, invite(1, 600), t_epoch(1_000));
        let used_up = token_of(&store, invite(1, 600), t_epoch(1_000));
        assert!(store.cancel(&cancelled, t_epoch(1_000)).unwrap());
        assert_eq!(
            consume(&store, &used_up, t_epoch(1_000)),
            Redeemed::Spent(())
        );
        let unknown = [0x5a; TOKEN_LEN];

        for (name, token, now) in [
            ("expired", expired, t_epoch(1_100)),
            ("long expired", expired, t_epoch(9_000)),
            ("cancelled", cancelled, t_epoch(1_000)),
            ("used up", used_up, t_epoch(1_000)),
            ("unknown", unknown, t_epoch(1_000)),
        ] {
            let outcome = store
                .redeem(&token, now, |_| -> Result<()> {
                    panic!("the act ran for the {name} invite")
                })
                .unwrap();
            assert_eq!(outcome, Redeemed::NoOpenInvite, "{name}");
        }
    }

    #[test]
    fn redeeming_on_a_missing_file_finds_no_open_invite_and_touches_nothing() {
        let (store, tmp) = store("invites-missing");

        assert_eq!(
            consume(&store, &[1; TOKEN_LEN], t_epoch(1_000)),
            Redeemed::NoOpenInvite
        );
        assert!(!tmp.path.join("mesh").exists());
    }

    #[test]
    fn list_returns_only_open_invites_in_file_order_without_writing() {
        let (store, _tmp) = store("invites-list");
        let first = token_of(&store, invite(1, 600), t_epoch(1_000));
        token_of(&store, invite(1, 100), t_epoch(1_000));
        let third = token_of(&store, invite(2, 900), t_epoch(1_000));
        let before = fs::read_to_string(store.path()).unwrap();

        let listed = store.list(t_epoch(1_100)).unwrap();

        let hashes: Vec<String> = listed.iter().map(|r| r.token_sha256.clone()).collect();
        assert_eq!(
            hashes,
            [
                hex_lower(&Sha256::digest(first)),
                hex_lower(&Sha256::digest(third))
            ]
        );
        assert_eq!(fs::read_to_string(store.path()).unwrap(), before);
        assert!(store.list(t_epoch(1_900)).unwrap().is_empty());
    }

    #[test]
    fn list_of_a_missing_file_is_empty() {
        let (store, _tmp) = store("invites-list-missing");
        assert!(store.list(t_epoch(1_000)).unwrap().is_empty());
    }

    #[test]
    fn cancel_removes_by_token_and_says_whether_an_open_invite_went() {
        let (store, _tmp) = store("invites-cancel");
        let kept = token_of(&store, invite(1, 600), t_epoch(1_000));
        let cancelled = token_of(&store, invite(1, 600), t_epoch(1_000));
        let expired = token_of(&store, invite(1, 100), t_epoch(1_000));

        assert!(store.cancel(&cancelled, t_epoch(1_200)).unwrap());
        assert!(!store.cancel(&cancelled, t_epoch(1_200)).unwrap());
        assert!(!store.cancel(&expired, t_epoch(1_200)).unwrap());
        assert!(!store.cancel(&[3; TOKEN_LEN], t_epoch(1_200)).unwrap());

        assert_eq!(
            on_disk(&store)
                .iter()
                .map(|r| r.token_sha256.clone())
                .collect::<Vec<_>>(),
            [hex_lower(&Sha256::digest(kept))]
        );
    }

    #[test]
    fn cancel_on_a_missing_file_touches_nothing() {
        let (store, tmp) = store("invites-cancel-missing");
        assert!(!store.cancel(&[3; TOKEN_LEN], t_epoch(1_000)).unwrap());
        assert!(!tmp.path.join("mesh").exists());
    }

    fn planted(hash_head: &str, label: Option<&str>) -> InviteRecord {
        InviteRecord {
            token_sha256: format!("{hash_head}{}", "0".repeat(64 - hash_head.len())),
            label: label.map(str::to_string),
            ..record()
        }
    }

    fn plant(tag: &str, records: &[InviteRecord]) -> (InviteStore, TempDir) {
        let (store, tmp) = store(tag);
        token_of(&store, invite(1, 600), t_epoch(1_000));
        store.file.write_all(records).unwrap();
        (store, tmp)
    }

    fn ids_on_disk(store: &InviteStore) -> Vec<String> {
        on_disk(store)
            .iter()
            .map(|record| record.id().to_string())
            .collect()
    }

    #[test]
    fn the_id_is_the_first_six_hex_of_the_hash() {
        assert_eq!(planted("3fa9c1d2", None).id(), "3fa9c1");
    }

    #[test]
    fn cancel_by_label_removes_the_one_open_invite_with_that_exact_label() {
        let (store, _tmp) = plant(
            "invites-cancel-label",
            &[
                planted("111111", Some("Sam's laptop")),
                planted("222222", Some("Sam")),
            ],
        );

        assert_eq!(
            store.cancel_by_label_or_id("Sam", t_epoch(1_100)).unwrap(),
            LabelOrIdCancel::Cancelled
        );
        assert_eq!(ids_on_disk(&store), ["111111"]);
        assert_eq!(
            store
                .cancel_by_label_or_id("sam's laptop", t_epoch(1_100))
                .unwrap(),
            LabelOrIdCancel::NoMatch
        );
        assert_eq!(
            store
                .cancel_by_label_or_id("Sam's laptop", t_epoch(1_100))
                .unwrap(),
            LabelOrIdCancel::Cancelled
        );
        assert!(on_disk(&store).is_empty());
    }

    #[test]
    fn an_exact_label_wins_over_an_id_prefix() {
        let (store, _tmp) = plant(
            "invites-cancel-label-first",
            &[planted("cafe01", None), planted("123456", Some("cafe"))],
        );

        assert_eq!(
            store.cancel_by_label_or_id("cafe", t_epoch(1_100)).unwrap(),
            LabelOrIdCancel::Cancelled
        );
        assert_eq!(ids_on_disk(&store), ["cafe01"]);
    }

    #[test]
    fn cancel_by_id_takes_a_prefix_of_four_or_more_hex_in_either_case() {
        let (store, _tmp) = plant(
            "invites-cancel-prefix",
            &[planted("3fa9c1", None), planted("abcdef", None)],
        );

        for short in ["3fa", "3f", "zzzz", "3fa9c1x"] {
            assert_eq!(
                store.cancel_by_label_or_id(short, t_epoch(1_100)).unwrap(),
                LabelOrIdCancel::NoMatch,
                "{short}"
            );
        }
        assert_eq!(
            store.cancel_by_label_or_id("3FA9", t_epoch(1_100)).unwrap(),
            LabelOrIdCancel::Cancelled
        );
        assert_eq!(
            store
                .cancel_by_label_or_id("abcdef", t_epoch(1_100))
                .unwrap(),
            LabelOrIdCancel::Cancelled
        );
        assert!(on_disk(&store).is_empty());
    }

    #[test]
    fn a_label_or_prefix_matching_more_than_one_open_invite_cancels_none() {
        let records = [
            planted("abcd11", Some("Bob")),
            planted("abcd22", Some("Bob")),
            planted("ffff00", None),
        ];
        let (store, _tmp) = plant("invites-cancel-ambiguous", &records);
        let before = fs::read_to_string(store.path()).unwrap();

        for word in ["Bob", "abcd"] {
            assert_eq!(
                store.cancel_by_label_or_id(word, t_epoch(1_100)).unwrap(),
                LabelOrIdCancel::Ambiguous(vec!["abcd11".to_string(), "abcd22".to_string()]),
                "{word}"
            );
        }
        assert_eq!(fs::read_to_string(store.path()).unwrap(), before);
    }

    #[test]
    fn cancel_by_label_or_id_skips_expired_invites_and_prunes_them() {
        let expired = InviteRecord {
            expires: Rfc3339::at(t_epoch(1_050)),
            ..planted("abcd11", Some("Bob"))
        };
        let (store, _tmp) = plant(
            "invites-cancel-expired",
            &[expired, planted("abcd22", Some("Bob"))],
        );

        assert_eq!(
            store.cancel_by_label_or_id("Bob", t_epoch(1_100)).unwrap(),
            LabelOrIdCancel::Cancelled
        );
        assert!(on_disk(&store).is_empty());
    }

    #[test]
    fn cancel_by_id_finds_no_match_in_an_expired_invite_and_prunes_it() {
        let expired = InviteRecord {
            expires: Rfc3339::at(t_epoch(1_050)),
            ..planted("3fa9c1", None)
        };
        let (store, _tmp) = plant(
            "invites-cancel-expired-prefix",
            &[expired, planted("abcdef", None)],
        );

        assert_eq!(
            store.cancel_by_label_or_id("3fa9", t_epoch(1_100)).unwrap(),
            LabelOrIdCancel::NoMatch
        );
        assert_eq!(ids_on_disk(&store), ["abcdef"]);
    }

    #[test]
    fn cancel_by_label_or_id_on_a_missing_file_touches_nothing() {
        let (store, tmp) = store("invites-cancel-label-missing");
        assert_eq!(
            store.cancel_by_label_or_id("Bob", t_epoch(1_000)).unwrap(),
            LabelOrIdCancel::NoMatch
        );
        assert!(!tmp.path.join("mesh").exists());
    }

    #[test]
    fn writes_prune_expired_invites() {
        let (store, _tmp) = store("invites-prune");
        token_of(&store, invite(1, 100), t_epoch(1_000));
        let lasting = token_of(&store, invite(1, 600), t_epoch(1_000));
        assert_eq!(on_disk(&store).len(), 2);

        let fresh = token_of(&store, invite(1, 600), t_epoch(1_100));

        let hashes: Vec<String> = on_disk(&store)
            .iter()
            .map(|r| r.token_sha256.clone())
            .collect();
        assert_eq!(
            hashes,
            [
                hex_lower(&Sha256::digest(lasting)),
                hex_lower(&Sha256::digest(fresh))
            ]
        );
    }

    #[test]
    fn create_refuses_a_bad_invite_before_touching_the_file() {
        let (store, tmp) = store("invites-refused");
        let label = |label: String| NewInvite {
            label: Some(label),
            ..invite(1, 600)
        };
        let cases = [
            (
                invite(0, 600),
                "An invite needs at least 1 use; refusing to save it.",
            ),
            (
                invite(1, 0),
                "An invite must expire after it is created; refusing to save it.",
            ),
            (
                NewInvite {
                    lifetime: Duration::from_millis(500),
                    ..invite(1, 0)
                },
                "An invite must expire after it is created; refusing to save it.",
            ),
            (
                NewInvite {
                    lifetime: Duration::MAX,
                    ..invite(1, 0)
                },
                "An invite's expiry lies beyond what a timestamp can hold; refusing to save it.",
            ),
            (
                label("x".repeat(INVITE_LABEL_MAX_CHARS + 1)),
                "The label of an invite is longer than 80 characters; refusing to save it.",
            ),
            (
                label("Bob\u{7}".to_string()),
                "The label of an invite contains control or invisible characters; refusing to save it.",
            ),
            (
                label("Bob\u{200B}".to_string()),
                "The label of an invite contains control or invisible characters; refusing to save it.",
            ),
        ];

        for (new, expected) in cases {
            let err = store.create(ADDRESS, new, t_epoch(1_000)).unwrap_err();
            assert_eq!(err.to_string(), expected);
        }
        assert!(!tmp.path.join("mesh").exists());

        store
            .create(
                ADDRESS,
                label("\u{e9}".repeat(INVITE_LABEL_MAX_CHARS)),
                t_epoch(1_000),
            )
            .unwrap();
    }

    #[test]
    fn validate_refuses_every_field_the_reader_would_refuse() {
        record().validate().unwrap();
        type Edit = fn(&mut InviteRecord);
        let cases: [(Edit, &str); 7] = [
            (
                |r| r.version = 2,
                "An invite is version 2 but this Coyote writes version 1; refusing to save it.",
            ),
            (
                |r| r.created = "yesterday".into(),
                "The `created` of an invite is not an RFC 3339 timestamp; refusing to save it.",
            ),
            (
                |r| r.expires = "soon".into(),
                "The `expires` of an invite is not an RFC 3339 timestamp; refusing to save it.",
            ),
            (
                |r| r.expires = r.created.clone(),
                "An invite must expire after it is created; refusing to save it.",
            ),
            (
                |r| r.token_sha256 = "AB".repeat(32),
                "The token_sha256 of an invite is not 64 lowercase hex characters; refusing to save it.",
            ),
            (
                |r| r.token_sha256 = "ab".repeat(31),
                "The token_sha256 of an invite is not 64 lowercase hex characters; refusing to save it.",
            ),
            (
                |r| r.uses_left = 0,
                "An invite needs at least 1 use; refusing to save it.",
            ),
        ];
        for (edit, expected) in cases {
            let mut bad = record();
            edit(&mut bad);
            assert_eq!(bad.validate().unwrap_err().to_string(), expected);
        }
    }

    #[test]
    fn a_bad_line_is_refused_whole_with_the_remedy() {
        let (store, _tmp) = store("invites-bad-line");
        token_of(&store, invite(1, 600), t_epoch(1_000));
        let path = store.path().display().to_string();
        type Edit = fn(&mut serde_json::Value);
        let cases: [(Edit, &str); 6] = [
            (
                |line| line["created"] = serde_json::json!("yesterday"),
                "has a `created` that is not an RFC 3339 timestamp",
            ),
            (
                |line| line["expires"] = serde_json::json!("soon"),
                "has an `expires` that is not an RFC 3339 timestamp",
            ),
            (
                |line| line["token_sha256"] = serde_json::json!("AB".repeat(32)),
                "has a `token_sha256` that is not 64 lowercase hex characters",
            ),
            (
                |line| line["uses_left"] = serde_json::json!(0),
                "has no uses left",
            ),
            (
                |line| line["label"] = serde_json::json!("x".repeat(INVITE_LABEL_MAX_CHARS + 1)),
                "has a `label` longer than 80 characters",
            ),
            (
                |line| line["label"] = serde_json::json!("Bob\u{200B}"),
                "has a `label` with control or invisible characters",
            ),
        ];
        for (edit, reason) in cases {
            let mut line = serde_json::to_value(record()).unwrap();
            edit(&mut line);
            fs::write(store.path(), format!("{line}\n")).unwrap();
            for err in [
                store.list(t_epoch(1_000)).unwrap_err(),
                store.cancel(&[1; TOKEN_LEN], t_epoch(1_000)).unwrap_err(),
                store
                    .create(ADDRESS, invite(1, 600), t_epoch(1_000))
                    .unwrap_err(),
            ] {
                assert_eq!(
                    err.to_string(),
                    format!("Mesh invites '{path}' line 1 {reason}. {REMEDY}")
                );
            }
        }
    }

    #[test]
    fn two_threads_redeeming_a_single_use_invite_spend_it_once() {
        let (store, _tmp) = store("invites-race");
        let store = Arc::new(store);
        let token = token_of(&store, invite(1, 600), t_epoch(1_000));
        let acts = Arc::new(AtomicUsize::new(0));
        let start = Arc::new(Barrier::new(2));

        let racers: Vec<_> = (0..2)
            .map(|_| {
                let (store, acts, start) =
                    (Arc::clone(&store), Arc::clone(&acts), Arc::clone(&start));
                std::thread::spawn(move || {
                    start.wait();
                    store
                        .redeem(&token, t_epoch(1_100), |_| {
                            acts.fetch_add(1, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(50));
                            Ok(())
                        })
                        .unwrap()
                })
            })
            .collect();
        let mut outcomes: Vec<Redeemed<()>> =
            racers.into_iter().map(|r| r.join().unwrap()).collect();
        outcomes.sort_by_key(|outcome| matches!(outcome, Redeemed::Spent(())));

        assert_eq!(outcomes, [Redeemed::NoOpenInvite, Redeemed::Spent(())]);
        assert_eq!(acts.load(Ordering::SeqCst), 1);
        assert!(on_disk(&store).is_empty());
    }

    #[test]
    fn tokens_are_drawn_from_a_cryptographic_generator() {
        fn requires_crypto<R: rand::CryptoRng>(_: &mut R) {}
        requires_crypto(&mut rand::rng());

        let code =
            source_scan::production_code(&Path::new(env!("CARGO_MANIFEST_DIR")).join(file!()))
                .join("\n");
        assert!(code.contains("fresh_token(&mut rand::rng())"));
        for weak in ["SmallRng", "Xoshiro"] {
            assert!(!code.contains(weak), "invites.rs names {weak}");
        }
        assert_ne!(fresh_token(&mut rand::rng()), fresh_token(&mut rand::rng()));
    }

    /// The data file is the temp file renamed into place, so its `0o600` under umask 0
    /// is the temp's create mode; a file left `0o644` by hand is replaced the same way.
    /// The directory and the lock file are created owner-only too.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn the_data_file_directory_and_lock_are_owner_only() {
        use super::super::test_support::siblings_of;
        use std::os::unix::fs::PermissionsExt;
        fn mode(path: &Path) -> u32 {
            fs::metadata(path).unwrap().permissions().mode() & 0o777
        }
        let _umask = crate::testing::UmaskGuard::zero();
        let (store, _tmp) = store("invites-modes");
        let dir = store.path().parent().unwrap().to_path_buf();
        let lock_path = store.path().with_added_extension("lock");
        assert!(!dir.exists());

        token_of(&store, invite(1, 600), t_epoch(1_000));

        assert_eq!(mode(store.path()), 0o600);
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&lock_path), 0o600);
        fs::set_permissions(store.path(), fs::Permissions::from_mode(0o644)).unwrap();
        token_of(&store, invite(1, 600), t_epoch(1_000));
        assert_eq!(mode(store.path()), 0o600, "after a rewrite");
        assert_eq!(
            siblings_of(store.path()),
            ["invites.jsonl", "invites.jsonl.lock"],
            "the atomic write leaves no temp file behind"
        );
    }
}
