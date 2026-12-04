use super::events::TrustMutation;
use super::file::{KeyChanged, Stamp};
use super::{
    BindingConflict, KeyChangeOutcome, MarkedKeyChange, State, TrustStore, decode_name_hash,
    parse_hash, same_hash,
};
use crate::mesh::idle::{IdleNotify, Origin};
use crate::mesh::notify::{NoticeText, Source};
use crate::mesh::people::{self, Namer};
use crate::mesh::request::NAME_HASH_LEN;
use crate::mesh::{destination_address, hex_lower, redact_hashes, short};

use std::collections::BTreeSet;
use std::sync::Weak;
use std::time::SystemTime;

/// Bound on the presence rung's memos and, separately, on the (name hash, holder) pairs
/// whose shared line has been told; the oldest goes when either outgrows this. Every memo
/// stands for a refusal, so there is nothing cheaper to evict first: a memo forgotten lifts
/// the refusal it remembers until the rung refuses again.
pub(crate) const PRESENCE_SURFACED_CAP: usize = 4096;

/// A presence collision whose owner line is due: the holder's destination and identity,
/// and which dedupe entries this detection recorded, so a dropped line rolls back exactly
/// the dedupe it spent and nothing of the refusal.
struct PresenceLine {
    old_destination: String,
    old_identity: String,
    remembered: bool,
    told: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Offered {
    Shown,
    Dropped,
    NoSurface,
}

/// What the presence rung remembers of one instance for the node's lifetime, from the
/// first time it refused a presenter: the first-heard holder, the one identity trusted
/// for all destinations the rung never refuses the instance to; every other such identity
/// it has refused, which `.mesh block` of any of them clears along with the holder; and,
/// of those, the ones told their own line, so a dropped line can be offered again without
/// touching the refusal. Never written to disk, and process-local: a memo another process
/// answered by trusting the instance's new destination goes stale here, harmlessly, since
/// once that destination's record is loaded its holder is judged by the record and the
/// rung is not consulted for it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct PresenceMemo {
    pub(super) holder: String,
    pub(super) refused: BTreeSet<String>,
    pub(super) told: BTreeSet<String>,
}

impl TrustStore {
    /// Marks every destination record of the instance `name_hash` that is bound to an
    /// identity other than `identity_hash`, denied records and those whose seen identity is
    /// trusted for all destinations included, and surfaces one line per record newly
    /// marked, a warning or an error by `outcome`. A record already marked keeps its first
    /// sighting and is neither written nor reported again, so a repeated or forged announce
    /// costs nothing; session records are marked in memory only. The grant is untouched:
    /// the bound identity still proves its own key. An unreadable hash marks nothing, and
    /// neither does a blocked `identity_hash` (the human has already answered it) or one
    /// that already holds the instance.
    ///
    /// When no record collides the peer table is asked instead: an identity trusted for all
    /// destinations has no record to mark, so a row holding the instance under such an
    /// identity is surfaced once per (instance, identity the row holds it under) while the
    /// node runs, whatever identity presents it, and once more to each identity trusted for
    /// all destinations that presents it and is refused; nothing is written. A line no
    /// surface shows is offered again at the next presentation; the refusal stands either
    /// way, armed by the verdict and the detection here, not by the line.
    ///
    /// Called for every announce, so the detection runs without the file lock, like a
    /// query; only when a record is to be marked is the lock taken and the detection run
    /// again on the list as it is under it. A mark another process wrote is loaded as
    /// data and not surfaced again here: that process surfaced it.
    pub(crate) fn note_key_change(
        &self,
        identity_hash: &str,
        name_hash: &str,
        outcome: KeyChangeOutcome,
        now: SystemTime,
    ) -> Vec<MarkedKeyChange> {
        let (Some(seen), Some(name_hash_bytes)) =
            (parse_hash(identity_hash), decode_name_hash(name_hash))
        else {
            return Vec::new();
        };
        let name_hash = hex_lower(&name_hash_bytes);
        let seen_identity = seen.to_hex_string();
        let new_destination = destination_address(&name_hash_bytes, &seen).to_hex_string();
        let detect = |state: &State| -> Option<Vec<BindingConflict>> {
            if state.file.blocked_identities.contains_key(&seen_identity) {
                return None;
            }
            Some(state.binding_conflicts(&seen_identity, &name_hash_bytes))
        };
        let marked = {
            let mut state = self.loaded();
            let Some(conflicts) = detect(&state) else {
                return Vec::new();
            };
            if conflicts.is_empty() {
                let heard = self.presence_collision(
                    &mut state,
                    &name_hash,
                    &name_hash_bytes,
                    &seen_identity,
                    now,
                );
                drop(state);
                if let Some(line) = heard {
                    let namer = self.owner_namer();
                    let offered = self.offer_line(
                        &seen_identity,
                        &line.old_destination,
                        presence_collision_text(
                            &namer,
                            &line.old_destination,
                            &line.old_identity,
                            &seen_identity,
                            &new_destination,
                            outcome,
                        ),
                    );
                    if offered != Offered::Shown {
                        self.inner
                            .lock()
                            .forget_presence(&name_hash, &seen_identity, &line);
                    }
                    if offered == Offered::Dropped {
                        warn!(
                            "Mesh key-change notice for {} was dropped; nothing is marked, the refusal stands and the notice is offered again when the instance is next presented",
                            short(&line.old_destination)
                        );
                    }
                }
                return Vec::new();
            }
            if conflicts.iter().all(|conflict| conflict.already_marked) {
                return Vec::new();
            }
            drop(state);
            let mut state = match self.writing() {
                Ok(writing) => writing,
                Err(err) => {
                    warn!(
                        "Mesh trust list could not record a key change: {}",
                        redact_hashes(&format!("{err:#}"))
                    );
                    return Vec::new();
                }
            };
            let fresh: Vec<BindingConflict> = detect(&state)
                .unwrap_or_default()
                .into_iter()
                .filter(|conflict| !conflict.already_marked)
                .collect();
            if fresh.is_empty() {
                return Vec::new();
            }
            let mark = KeyChanged {
                seen_identity: seen_identity.clone(),
                at: Stamp::new(now),
            };
            let mut file = state.file.clone();
            let on_disk: Vec<String> = fresh
                .iter()
                .filter_map(|conflict| {
                    let entry = file.destinations.get_mut(&conflict.destination_hash)?;
                    entry.key_changed = Some(mark.clone());
                    Some(conflict.destination_hash.clone())
                })
                .collect();
            if !on_disk.is_empty() {
                let mutation = TrustMutation::KeyChanged {
                    destinations: on_disk,
                    seen_identity: seen_identity.clone(),
                };
                let summary = mutation.to_string();
                if let Err(err) = self.commit(&mut state, file, mutation) {
                    warn!(
                        "Mesh trust list could not record a key change: {}",
                        redact_hashes(&format!("{err:#}"))
                    );
                    return Vec::new();
                }
                info!("Mesh {summary}");
            }
            for conflict in &fresh {
                if let Some(entry) = state
                    .session_destinations
                    .get_mut(&conflict.destination_hash)
                {
                    entry.key_changed = Some(mark.clone());
                }
            }
            fresh
                .into_iter()
                .map(|conflict| MarkedKeyChange {
                    destination_hash: conflict.destination_hash,
                    bound_identity: conflict.bound_identity,
                    seen_identity: seen_identity.clone(),
                    label: conflict.label,
                    denied: conflict.denied,
                })
                .collect::<Vec<_>>()
        };
        self.surface_key_changes(&marked, &new_destination, outcome);
        marked
    }

    /// The `(destination, identity)` holding the instance `name_hash` that the presence
    /// rung refuses `seen_identity` for. The holder is the memo's when the instance has
    /// one; otherwise it is the identity under the earliest-heard live peer table row for
    /// the instance, `seen_identity`'s own row counted, among rows under identities trusted
    /// for all destinations: the rung guards the rotation of an identity-tier grant and no
    /// other. None when that holder is `seen_identity` itself or is no longer trusted for
    /// all destinations, or when `seen_identity` holds the instance by a record of its own.
    /// The memo's holder has its destination derived again, since its row may be gone. The
    /// table is not read while no identity is trusted for all destinations or a memo
    /// stands; a memo is only ever armed over a live foreign row, so there is no first
    /// refusal with no row to name a holder from.
    pub(super) fn heard_under_trusted_for_all(
        &self,
        state: &State,
        name_hash: &str,
        name_hash_bytes: &[u8; NAME_HASH_LEN],
        seen_identity: &str,
        now: SystemTime,
    ) -> Option<(String, String)> {
        if !state.any_trusted_for_all() {
            return None;
        }
        if state.holds_instance(seen_identity, name_hash_bytes) {
            return None;
        }
        let (destination, holder) = match state.presence_memos.get(name_hash) {
            Some(memo) => {
                let destination = destination_address(name_hash_bytes, &parse_hash(&memo.holder)?);
                (destination.to_hex_string(), memo.holder.clone())
            }
            None => {
                let presence = self
                    .attachments
                    .presence
                    .lock()
                    .as_ref()
                    .and_then(Weak::upgrade)?;
                presence
                    .heard_rows(name_hash, now)
                    .into_iter()
                    .find(|row| state.trusted_for_all(&row.identity_hash))
                    .map(|row| (row.destination_hash, row.identity_hash))?
            }
        };
        (!same_hash(&holder, seen_identity) && state.trusted_for_all(&holder))
            .then_some((destination, holder))
    }

    /// `heard_under_trusted_for_all` as the line it earns, deduped while the node runs. A
    /// presenter trusted for all destinations under collision protection is the one the
    /// rung refuses: the memo is armed for it here, as the verdict armed it, and it earns
    /// its own line once per instance, since the line names its remedies. Every other
    /// presenter shares one line per (instance, identity the row holds it under), since
    /// only the holder's own signed announces make such rows and any number of strangers
    /// may present the instance; a served presentation is no refusal and arms no memo. A
    /// refused presenter's line spends the shared line too. Nothing on disk changes.
    fn presence_collision(
        &self,
        state: &mut State,
        name_hash: &str,
        name_hash_bytes: &[u8; NAME_HASH_LEN],
        seen_identity: &str,
        now: SystemTime,
    ) -> Option<PresenceLine> {
        let (old_destination, old_identity) = self.heard_under_trusted_for_all(
            state,
            name_hash,
            name_hash_bytes,
            seen_identity,
            now,
        )?;
        let refused = self.collision_protection() && state.trusted_for_all(seen_identity);
        if refused {
            state.remember_refusal(name_hash, &old_identity, seen_identity);
        }
        let remembered = state.remember_shared_line((name_hash.to_string(), old_identity.clone()));
        let told = refused && state.tell_presence_line(name_hash, seen_identity);
        let due = if refused { told } else { remembered };
        if !due {
            return None;
        }
        debug!(
            "Mesh instance {} heard under identity {} is presented by identity {}; no record carries it",
            short(&old_destination),
            short(&old_identity),
            short(seen_identity)
        );
        Some(PresenceLine {
            old_destination,
            old_identity,
            remembered,
            told,
        })
    }

    /// One line per newly marked record, offered after the store lock is released. Nothing
    /// in the line comes from the peer: the label is the human's own, admitted by
    /// `check_text`, and the rest is hashes. A dropped line is not offered again; the mark
    /// stands and `.mesh peers` shows it.
    fn surface_key_changes(
        &self,
        marked: &[MarkedKeyChange],
        new_destination: &str,
        outcome: KeyChangeOutcome,
    ) {
        let namer = self.owner_namer();
        for change in marked {
            let offered = self.offer_line(
                &change.seen_identity,
                &change.destination_hash,
                key_change_text(&namer, change, new_destination, outcome),
            );
            if offered == Offered::Dropped {
                warn!(
                    "Mesh key-change notice for {} was dropped; the mark stands and .mesh people list shows it",
                    short(&change.destination_hash)
                );
            }
        }
    }

    fn offer_line(&self, seen_identity: &str, destination_hash: &str, text: NoticeText) -> Offered {
        let Some(surface) = self
            .attachments
            .surface
            .lock()
            .as_ref()
            .and_then(Weak::upgrade)
        else {
            debug!(
                "Mesh key change on destination {} was not surfaced: nothing is attached",
                short(destination_hash)
            );
            return Offered::NoSurface;
        };
        let shown = surface.surface(IdleNotify {
            source: Source::Mesh,
            origin: Origin::Peer(short(seen_identity).to_string()),
            text,
            model_note: None,
        });
        if shown {
            Offered::Shown
        } else {
            Offered::Dropped
        }
    }
}

impl State {
    /// Records that the presence rung refused `presenter` the instance `name_hash` held by
    /// `holder`: arms the instance's memo if none stands, evicting the oldest memo past
    /// `PRESENCE_SURFACED_CAP`, and adds the presenter to the refused. A standing memo keeps
    /// its holder.
    pub(super) fn remember_refusal(&mut self, name_hash: &str, holder: &str, presenter: &str) {
        self.presence_memos
            .get_or_insert_with(name_hash.to_string(), || PresenceMemo {
                holder: holder.to_string(),
                ..PresenceMemo::default()
            })
            .refused
            .insert(presenter.to_string());
    }

    /// Records `(name hash, holder)` as having had its shared line told, evicting the oldest
    /// pair past `PRESENCE_SURFACED_CAP`; false when the pair was told already.
    fn remember_shared_line(&mut self, key: (String, String)) -> bool {
        self.presence_surfaced.insert(key, ())
    }

    /// Records that `presenter` was told the instance's memo refuses it; false when it had
    /// been told already, or when no memo stands to refuse it.
    fn tell_presence_line(&mut self, name_hash: &str, presenter: &str) -> bool {
        self.presence_memos
            .get_mut(name_hash)
            .is_some_and(|memo| memo.told.insert(presenter.to_string()))
    }

    /// Rolls back the dedupe one detection spent when its line was dropped: the shared
    /// line, if this detection told it, and the presenter's own, if this detection told
    /// it, so the next presentation offers the line again. The memo the detection armed
    /// stands: the refusal was never the line's.
    fn forget_presence(&mut self, name_hash: &str, presenter: &str, line: &PresenceLine) {
        if line.remembered {
            self.presence_surfaced
                .remove(&(name_hash.to_string(), line.old_identity.clone()));
        }
        if line.told
            && let Some(memo) = self.presence_memos.get_mut(name_hash)
        {
            memo.told.remove(presenter);
        }
    }

    /// Clears the instance's memo: the human trusted a destination of it, which answers
    /// what the memo was waiting on.
    pub(super) fn forget_presence_memo(&mut self, name_hash: &str) {
        self.presence_memos.remove(name_hash);
    }

    /// Clears every memo `identity` is the holder of or was refused by: the human blocked
    /// it, which answers every one of them.
    pub(super) fn forget_presence_memos_naming(&mut self, identity: &str) {
        self.presence_memos.retain(|_, memo| {
            !same_hash(&memo.holder, identity) && !memo.refused.contains(identity)
        });
    }
}

/// The one line a key change earns, opening with a literal `warning: ` or `error: ` so
/// the severity reads without colour. It says "presented under", not "changed": anyone
/// who has heard the session can present it under their own key, so the human confirms
/// with them out of band before trusting the new session, which clears the mark, or
/// blocks the new key's user, which silences it. The same line serves a mark raised by an
/// announce and one raised by a link, a request to be trusted or a stored request, so it
/// names no path and speaks of what the new key gets when it asks, not of what it got.
/// The session is named `<user> / <session>` by `namer`, the human's own label in place
/// of the session when one was set, quoted as they wrote it; the users' keys and the
/// commands carry full hashes, because the human checks and pastes them.
fn key_change_text(
    namer: &Namer,
    change: &MarkedKeyChange,
    new_destination: &str,
    outcome: KeyChangeOutcome,
) -> NoticeText {
    let mut who = namer.who(Some(&change.bound_identity), &change.destination_hash);
    if let Some(label) = &change.label {
        who.session = label.clone();
    }
    let bound = &change.bound_identity;
    let seen = &change.seen_identity;
    let standing = if change.denied {
        "the old key stays refused"
    } else {
        "its grant stays with the old key"
    };
    let rest = match outcome {
        KeyChangeOutcome::Served => format!(
            "{} is bound to the key of user {bound} but was presented under the key of user \
             {seen}, whom you trust for every session, and is served while it asks; the record \
             is marked and {standing}. If they changed their key, confirm with its holder out \
             of band and run .mesh access trust session {new_destination} to clear the mark; \
             otherwise .mesh access block user {seen}",
            dest8_after(&who, &change.destination_hash)
        ),
        KeyChangeOutcome::Refused => format!(
            "{} is bound to the key of user {bound} but was presented under the key of user \
             {seen} and is refused when it asks; {standing} and the new key is a stranger. \
             Confirm with the key's holder out of band before granting anything: if they \
             changed their key, run .mesh access trust session {new_destination} to trust the \
             new key and clear the mark; otherwise .mesh access block user {seen} blocks it",
            dest8_after(&who, &change.destination_hash)
        ),
    };
    let lead = match outcome {
        KeyChangeOutcome::Served => "warning: session ",
        KeyChangeOutcome::Refused => "error: session ",
    };
    NoticeText::default()
        .frame(lead)
        .peer(who.to_string())
        .frame(rest)
}

/// What follows a session's `<user> / <session>` name in a key-change line: its short
/// hash in parentheses, unless the name already ends on it.
fn dest8_after(who: &people::Who, destination: &str) -> String {
    let dest8 = short(destination);
    if who.session.eq_ignore_ascii_case(dest8) {
        String::new()
    } else {
        format!(" ({dest8})")
    }
}

#[cfg(test)]
mod key_change_prefix_tests {
    use super::*;
    use crate::config::CommandPrefix;
    use crate::mesh::people::PersonEntry;

    use std::collections::{BTreeMap, HashMap};

    #[test]
    fn the_humans_label_keeps_its_dot_while_the_hints_slash() {
        let change = MarkedKeyChange {
            destination_hash: "ab".repeat(16),
            bound_identity: "cd".repeat(16),
            seen_identity: "ef".repeat(16),
            label: Some(".info".to_string()),
            denied: false,
        };
        for outcome in [KeyChangeOutcome::Served, KeyChangeOutcome::Refused] {
            let text = key_change_text(&Namer::default(), &change, &"12".repeat(16), outcome)
                .render(CommandPrefix::Slash);
            assert!(
                text.contains(&format!(
                    "session cdcdcdcd / .info (abababab) is bound to the key of user {} but was presented",
                    "cd".repeat(16)
                )),
                "{text}"
            );
            assert!(text.contains("run /mesh access trust "), "{text}");
            assert!(!text.contains("/info"), "{text}");
        }
    }

    #[test]
    fn key_change_line_shows_the_hash_unless_the_session_is_it() {
        let namer = Namer::default();
        for (label, who) in [
            (None, "cdcdcdcd / abababab"),
            (Some("laptop"), "cdcdcdcd / laptop (abababab)"),
            (Some("ABABABAB"), "cdcdcdcd / ABABABAB"),
        ] {
            assert_key_change_lines(&namer, label, who);
        }
    }

    #[test]
    fn a_slash_in_the_user_or_session_name_leaves_the_hash_rule_alone() {
        let mut entries = BTreeMap::new();
        entries.insert(
            "cd".repeat(16),
            PersonEntry {
                advertised: Some("ops / team".to_string()),
                ..PersonEntry::default()
            },
        );
        let named = Namer::new(people::People::new(&entries, &[]), None, HashMap::new());
        assert_key_change_lines(&named, None, "ops / team / abababab");
        assert_key_change_lines(
            &Namer::default(),
            Some("work / home"),
            "cdcdcdcd / work / home (abababab)",
        );
    }

    /// Only a session that is its short hash drops it; `people::hash_after`, which looks
    /// at the whole name's ending, would drop it here.
    #[test]
    fn a_session_name_ending_on_its_hash_still_shows_the_hash() {
        let who = "cdcdcdcd / work / abababab";
        assert_key_change_lines(
            &Namer::default(),
            Some("work / abababab"),
            &format!("{who} (abababab)"),
        );
        assert_eq!(people::hash_after(who, &"ab".repeat(16)), "");
    }

    #[test]
    fn presence_collision_line_omits_the_hash_the_session_already_is() {
        let line = |outcome| {
            presence_collision_text(
                &Namer::default(),
                &"ab".repeat(16),
                &"cd".repeat(16),
                &"ef".repeat(16),
                &"12".repeat(16),
                outcome,
            )
            .render(CommandPrefix::Slash)
        };
        assert_eq!(
            line(KeyChangeOutcome::Served),
            "warning: session cdcdcdcd / abababab was heard under the key of user \
             cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd, whom you trust for every session, and is now \
             presented under the key of user efefefefefefefefefefefefefefefef, also trusted for \
             every session, and is served while it asks because collision_protection is off; no \
             record carries the session, so nothing is marked. If they changed their key, \
             confirm with its holder out of band; otherwise /mesh access block user \
             efefefefefefefefefefefefefefefef"
        );
        assert_eq!(
            line(KeyChangeOutcome::Refused),
            "error: session cdcdcdcd / abababab was heard under the key of user \
             cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd, whom you trust for every session, and is now \
             presented under the key of user efefefefefefefefefefefefefefefef, which is refused \
             when it asks; no record carries the session, so nothing is marked. Confirm with the \
             key's holder out of band before granting anything: if they changed their key, run \
             /mesh access trust session 12121212121212121212121212121212; otherwise /mesh access \
             block user efefefefefefefefefefefefefefefef"
        );
    }

    /// Asserts both whole key-change lines for the session `ab..ab` bound to `cd..cd`
    /// and presented under `ef..ef`, labelled `label`, read as `who`.
    fn assert_key_change_lines(namer: &Namer, label: Option<&str>, who: &str) {
        let change = MarkedKeyChange {
            destination_hash: "ab".repeat(16),
            bound_identity: "cd".repeat(16),
            seen_identity: "ef".repeat(16),
            label: label.map(str::to_string),
            denied: false,
        };
        let line = |outcome| {
            key_change_text(namer, &change, &"12".repeat(16), outcome).render(CommandPrefix::Slash)
        };
        assert_eq!(
            line(KeyChangeOutcome::Served),
            format!(
                "warning: session {who} is bound to the key of user \
                 cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd but was presented under the key of user \
                 efefefefefefefefefefefefefefefef, whom you trust for every session, and is \
                 served while it asks; the record is marked and its grant stays with the old \
                 key. If they changed their key, confirm with its holder out of band and run \
                 /mesh access trust session 12121212121212121212121212121212 to clear the mark; \
                 otherwise /mesh access block user efefefefefefefefefefefefefefefef"
            )
        );
        assert_eq!(
            line(KeyChangeOutcome::Refused),
            format!(
                "error: session {who} is bound to the key of user \
                 cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd but was presented under the key of user \
                 efefefefefefefefefefefefefefefef and is refused when it asks; its grant stays \
                 with the old key and the new key is a stranger. Confirm with the key's holder \
                 out of band before granting anything: if they changed their key, run /mesh \
                 access trust session 12121212121212121212121212121212 to trust the new key and \
                 clear the mark; otherwise /mesh access block user \
                 efefefefefefefefefefefefefefefef blocks it"
            )
        );
    }
}

/// Both presence-collision lines: the session's old key.
pub(crate) const PRESENCE_HEARD_UNDER: &str = "was heard under the key of user";
/// Both presence-collision lines: the key the session now presents.
pub(crate) const PRESENCE_NOW_PRESENTED: &str = "is now presented under the key of user";
/// Both presence-collision lines: why no record changes.
pub(crate) const PRESENCE_NOTHING_MARKED: &str =
    "no record carries the session, so nothing is marked";
/// Both presence-collision lines: the hint to block the new key, with the unrendered `.`
/// command prefix that rendering respells.
pub(crate) const PRESENCE_BLOCK_HINT: &str = "otherwise .mesh access block";
/// The served presence-collision warning: why the session is still served.
pub(crate) const PRESENCE_SERVED: &str =
    "is served while it asks because collision_protection is off";
/// The refused presence-collision error: the session's outcome.
pub(crate) const PRESENCE_REFUSED: &str = "is refused when it asks";
/// The refused presence-collision error: the hint to trust the new session, with the
/// unrendered `.` command prefix that rendering respells.
pub(crate) const PRESENCE_TRUST_HINT: &str = "run .mesh access trust";

/// The line a collision found only in the peer table earns. No record carries the
/// session, so nothing is marked and the line says so; the warning names
/// `mesh.collision_protection`, since the presenter is served only while it is off. The
/// session and both users are named by `namer`, quoted as they stand.
fn presence_collision_text(
    namer: &Namer,
    old_destination: &str,
    old_identity: &str,
    seen_identity: &str,
    new_destination: &str,
    outcome: KeyChangeOutcome,
) -> NoticeText {
    let who = namer.who(Some(old_identity), old_destination);
    let dest8 = dest8_after(&who, old_destination);
    let (lead, rest) = match outcome {
        KeyChangeOutcome::Served => (
            "warning: session ",
            format!(
                "{dest8} {PRESENCE_HEARD_UNDER} {old_identity}, whom you trust for every \
                 session, and {PRESENCE_NOW_PRESENTED} {seen_identity}, also trusted for every \
                 session, and {PRESENCE_SERVED}; {PRESENCE_NOTHING_MARKED}. If they changed \
                 their key, confirm with its holder out of band; {PRESENCE_BLOCK_HINT} user \
                 {seen_identity}"
            ),
        ),
        KeyChangeOutcome::Refused => (
            "error: session ",
            format!(
                "{dest8} {PRESENCE_HEARD_UNDER} {old_identity}, whom you trust for every \
                 session, and {PRESENCE_NOW_PRESENTED} {seen_identity}, which \
                 {PRESENCE_REFUSED}; {PRESENCE_NOTHING_MARKED}. Confirm with the key's holder \
                 out of band before granting anything: if they changed their key, \
                 {PRESENCE_TRUST_HINT} session {new_destination}; {PRESENCE_BLOCK_HINT} user \
                 {seen_identity}"
            ),
        ),
    };
    NoticeText::default()
        .frame(lead)
        .peer(who.to_string())
        .frame(rest)
}

#[cfg(test)]
mod tests {
    use super::super::identity_entry;
    use super::super::tests::{memo_order, shared_line_order};
    use super::*;
    use crate::mesh::test_support::{fake_hash, t_epoch};

    /// The memos and their insertion order stay in step across the `PRESENCE_SURFACED_CAP`
    /// eviction: a memo evicted from the oldest end is gone with who it had told, a
    /// remembered one still names its holder, the order names no instance without a memo,
    /// and the shared-line pairs are bounded the same way on their own.
    #[test]
    fn remembered_presence_pairs_and_their_index_evict_together_at_the_cap() {
        let holder = fake_hash(0x11);
        let presenter = fake_hash(0x22);
        let mut state = State::default();
        state.file.identities.insert(
            holder.clone(),
            identity_entry(t_epoch(1_000), t_epoch(1_000), true),
        );
        let instance = |n: usize| format!("instance-{n}");

        state.remember_refusal(&instance(0), &holder, &presenter);
        state.remember_refusal(&instance(0), &presenter, &holder);
        assert_eq!(
            state.presence_memos.get(&instance(0)),
            Some(&PresenceMemo {
                holder: holder.clone(),
                refused: BTreeSet::from([presenter.clone(), holder.clone()]),
                told: BTreeSet::new(),
            }),
            "a standing memo keeps its holder, whoever is refused later"
        );
        assert_eq!(memo_order(&state).len(), 1);
        assert!(state.tell_presence_line(&instance(0), &presenter));
        assert!(
            !state.tell_presence_line(&instance(0), &presenter),
            "a presenter is told once per instance"
        );
        assert!(
            !state.tell_presence_line(&instance(1), &presenter),
            "no memo, nothing to be told of"
        );

        for n in 1..=PRESENCE_SURFACED_CAP {
            state.remember_refusal(&instance(n), &holder, &presenter);
        }
        assert_eq!(state.presence_memos.len(), PRESENCE_SURFACED_CAP);
        assert_eq!(memo_order(&state).len(), PRESENCE_SURFACED_CAP);
        assert!(
            !state.presence_memos.contains(&instance(0)),
            "the oldest memo was evicted"
        );
        assert!(
            !state.tell_presence_line(&instance(0), &presenter),
            "the evicted memo took who it told with it"
        );
        assert_eq!(
            state
                .presence_memos
                .get(&instance(1))
                .map(|memo| &memo.holder),
            Some(&holder),
            "the next-oldest memo still names its holder"
        );
        assert_eq!(
            state
                .presence_memos
                .get(&instance(PRESENCE_SURFACED_CAP))
                .map(|memo| &memo.holder),
            Some(&holder),
            "and so does the newest"
        );
        assert!(
            memo_order(&state)
                .iter()
                .all(|instance| state.presence_memos.contains(instance))
        );
        state.remember_refusal(&instance(0), &holder, &presenter);
        assert!(
            state.tell_presence_line(&instance(0), &presenter),
            "an evicted instance armed again tells its line again"
        );
        assert!(!state.presence_memos.contains(&instance(1)));
        assert_eq!(memo_order(&state).len(), PRESENCE_SURFACED_CAP);

        assert!(state.remember_shared_line((instance(0), holder.clone())));
        assert!(
            !state.remember_shared_line((instance(0), holder.clone())),
            "a shared line is told once per pair"
        );
        for n in 1..=PRESENCE_SURFACED_CAP {
            assert!(state.remember_shared_line((instance(n), holder.clone())));
        }
        assert_eq!(state.presence_surfaced.len(), PRESENCE_SURFACED_CAP);
        assert_eq!(shared_line_order(&state).len(), PRESENCE_SURFACED_CAP);
        assert!(
            state.remember_shared_line((instance(0), holder)),
            "the oldest pair was evicted and can be told again"
        );
    }

    /// A standing memo refused again keeps its holder and its place, so it is still the
    /// first to go; at exactly the cap nothing goes, and one more evicts the oldest alone.
    #[test]
    fn a_standing_presence_memo_keeps_its_place_and_one_past_the_cap_evicts_the_oldest() {
        let holder = fake_hash(0x11);
        let presenter = fake_hash(0x22);
        let other = fake_hash(0x33);
        let mut state = State::default();
        let instance = |n: usize| format!("instance-{n}");

        for n in 0..PRESENCE_SURFACED_CAP {
            state.remember_refusal(&instance(n), &holder, &presenter);
        }
        state.remember_refusal(&instance(0), &other, &other);
        assert_eq!(
            state.presence_memos.get(&instance(0)),
            Some(&PresenceMemo {
                holder: holder.clone(),
                refused: BTreeSet::from([presenter.clone(), other.clone()]),
                told: BTreeSet::new(),
            }),
            "the memo refused again keeps its holder and adds the refused"
        );
        let order = memo_order(&state);
        assert_eq!(
            order.len(),
            PRESENCE_SURFACED_CAP,
            "nothing goes at the cap"
        );
        assert_eq!(
            order[..2],
            [instance(0), instance(1)],
            "refusing again leaves the memo's place"
        );

        state.remember_refusal(&instance(PRESENCE_SURFACED_CAP), &holder, &presenter);
        let order = memo_order(&state);
        assert_eq!(order.len(), PRESENCE_SURFACED_CAP);
        assert_eq!(
            order[0],
            instance(1),
            "one past the cap evicts the oldest and only it"
        );
        assert!(!state.presence_memos.contains(&instance(0)));
        assert!(state.presence_memos.contains(&instance(1)));
    }

    /// A pair told again is refused without moving, so it is still the first to go; at
    /// exactly the cap nothing goes, and one more evicts the oldest alone.
    #[test]
    fn a_shared_line_told_again_keeps_its_place_and_one_past_the_cap_evicts_the_oldest() {
        let holder = fake_hash(0x11);
        let mut state = State::default();
        let pair = |n: usize| (format!("instance-{n}"), holder.clone());

        for n in 0..PRESENCE_SURFACED_CAP {
            assert!(state.remember_shared_line(pair(n)));
        }
        assert!(
            !state.remember_shared_line(pair(0)),
            "the oldest pair is still held at the cap"
        );
        let order = shared_line_order(&state);
        assert_eq!(order.len(), PRESENCE_SURFACED_CAP);
        assert_eq!(
            order[..2],
            [pair(0), pair(1)],
            "telling a pair again leaves its place"
        );

        assert!(state.remember_shared_line(pair(PRESENCE_SURFACED_CAP)));
        let order = shared_line_order(&state);
        assert_eq!(order.len(), PRESENCE_SURFACED_CAP);
        assert_eq!(
            order[0],
            pair(1),
            "one past the cap evicts the oldest and only it"
        );
        assert!(!state.remember_shared_line(pair(1)));
        assert!(state.remember_shared_line(pair(0)));
    }

    /// Blocking an identity leaves the other memos in their order, so the next to go past
    /// the cap is the oldest survivor.
    #[test]
    fn forgetting_the_memos_naming_an_identity_keeps_the_survivors_in_order() {
        let kept = fake_hash(0x11);
        let presenter = fake_hash(0x22);
        let blocked = fake_hash(0x44);
        let mut state = State::default();
        let instance = |n: usize| format!("instance-{n}");

        state.remember_refusal(&instance(0), &blocked, &presenter);
        state.remember_refusal(&instance(1), &kept, &presenter);
        state.remember_refusal(&instance(2), &kept, &blocked);
        state.remember_refusal(&instance(3), &kept, &presenter);
        state.remember_refusal(&instance(4), &blocked, &presenter);
        state.forget_presence_memos_naming(&blocked);
        assert_eq!(memo_order(&state), [instance(1), instance(3)]);

        let filled = PRESENCE_SURFACED_CAP + 3;
        for n in 5..filled {
            state.remember_refusal(&instance(n), &kept, &presenter);
        }
        assert_eq!(memo_order(&state).len(), PRESENCE_SURFACED_CAP);
        assert!(state.presence_memos.contains(&instance(1)));

        state.remember_refusal(&instance(filled), &kept, &presenter);
        let order = memo_order(&state);
        assert_eq!(order.len(), PRESENCE_SURFACED_CAP);
        assert_eq!(order[0], instance(3), "the oldest survivor went first");
        assert!(!state.presence_memos.contains(&instance(1)));
        assert!(state.presence_memos.contains(&instance(3)));
    }

    /// A forgotten memo leaves no place behind: refilled to the cap nothing goes, and one
    /// more evicts the oldest memo still held.
    #[test]
    fn a_forgotten_presence_memo_leaves_no_place_in_the_order() {
        let holder = fake_hash(0x11);
        let presenter = fake_hash(0x22);
        let mut state = State::default();
        let instance = |n: usize| format!("instance-{n}");

        for n in 0..PRESENCE_SURFACED_CAP {
            state.remember_refusal(&instance(n), &holder, &presenter);
        }
        state.forget_presence_memo(&instance(1));
        assert!(!state.presence_memos.contains(&instance(1)));
        assert_eq!(memo_order(&state).len(), PRESENCE_SURFACED_CAP - 1);

        state.remember_refusal(&instance(PRESENCE_SURFACED_CAP), &holder, &presenter);
        assert_eq!(memo_order(&state).len(), PRESENCE_SURFACED_CAP);
        assert!(state.presence_memos.contains(&instance(0)));

        state.remember_refusal(&instance(PRESENCE_SURFACED_CAP + 1), &holder, &presenter);
        let order = memo_order(&state);
        assert_eq!(order.len(), PRESENCE_SURFACED_CAP);
        assert_eq!(order[0], instance(2));
        assert!(!state.presence_memos.contains(&instance(0)));
    }

    /// A shared line rolled back leaves no place behind: refilled to the cap nothing goes,
    /// and one more evicts the oldest pair still held.
    #[test]
    fn a_rolled_back_shared_line_leaves_no_place_in_the_order() {
        let holder = fake_hash(0x11);
        let presenter = fake_hash(0x22);
        let mut state = State::default();
        let pair = |n: usize| (format!("instance-{n}"), holder.clone());

        for n in 0..PRESENCE_SURFACED_CAP {
            assert!(state.remember_shared_line(pair(n)));
        }
        let line = PresenceLine {
            old_destination: fake_hash(0x33),
            old_identity: holder.clone(),
            remembered: true,
            told: false,
        };
        state.forget_presence(&pair(1).0, &presenter, &line);
        assert_eq!(shared_line_order(&state).len(), PRESENCE_SURFACED_CAP - 1);

        assert!(state.remember_shared_line(pair(PRESENCE_SURFACED_CAP)));
        assert_eq!(shared_line_order(&state).len(), PRESENCE_SURFACED_CAP);
        assert_eq!(shared_line_order(&state)[0], pair(0));

        assert!(state.remember_shared_line(pair(PRESENCE_SURFACED_CAP + 1)));
        let order = shared_line_order(&state);
        assert_eq!(order.len(), PRESENCE_SURFACED_CAP);
        assert_eq!(order[0], pair(2));
        assert!(state.remember_shared_line(pair(1)));
    }
}
