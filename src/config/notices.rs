//! Notices filed for the person at the keyboard: mesh events, finished jobs and the like.
//! The full-screen UI files them as they happen; a session keeps them, read or not, so
//! they outlive the run that saw them.

use std::collections::HashSet;

use serde::{Deserialize, Deserializer, Serialize};

use crate::mesh::display_chars;
use crate::mesh::message::PEER_CONTENT_MAX_CHARS;

/// The same bound as the mesh's inbound store.
pub const NOTICES_MAX: usize = 256;
/// Job errors are filed verbatim, so the text a notice keeps is bounded.
pub const SUMMARY_MAX_CHARS: usize = 512;
/// The longest body the mesh files is an envoy exchange quoting two peer texts
/// at the content maximum, each char up to four bytes, plus the line framing them.
pub const BODY_MAX_BYTES: usize = 2 * 4 * PEER_CONTENT_MAX_CHARS + 1024;
pub const ELLIPSIS: char = '\u{2026}'; // debris-exempt: the cut marker is the ellipsis glyph

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NoticeSource {
    Message,
    Reply,
    Knock,
    Access,
    Propagation,
    Relay,
    Mesh,
    Escalation,
    /// A task this node sent to a worker: accepted, running, answered, failed or refused.
    Work,
    Job,
    #[serde(rename = "job_failed")]
    JobFailed,
    Run,
    /// A background run that failed or was killed.
    #[serde(rename = "run_failed")]
    RunFailed,
    /// A kind written by a newer version; drawn as a mesh notice. The kind
    /// it had is not kept, so saving the session writes it back as `unknown`.
    #[serde(other)]
    Unknown,
}

impl NoticeSource {
    pub fn label(self) -> &'static str {
        match self {
            NoticeSource::Message => "Message",
            NoticeSource::Reply => "Reply",
            NoticeSource::Knock => "Contact request",
            NoticeSource::Access => "File request",
            NoticeSource::Propagation => "Mail sync",
            NoticeSource::Relay => "Connection",
            NoticeSource::Mesh | NoticeSource::Unknown => "Mesh",
            NoticeSource::Escalation => "Envoy needs you",
            NoticeSource::Work => "Work",
            NoticeSource::Job => "Job finished",
            NoticeSource::JobFailed => "Job failed",
            NoticeSource::Run => "Run",
            NoticeSource::RunFailed => "Run failed",
        }
    }

    pub fn glyph(self) -> &'static str {
        match self {
            NoticeSource::Message => "✉",
            NoticeSource::Reply => "↩",
            NoticeSource::Knock => "⚑",
            NoticeSource::Access => "▣",
            NoticeSource::Propagation => "⟳",
            NoticeSource::Relay => "⇄",
            NoticeSource::Mesh | NoticeSource::Unknown => "◆",
            NoticeSource::Escalation => "?",
            NoticeSource::Work => "⚙",
            NoticeSource::Job | NoticeSource::Run => "✓",
            NoticeSource::JobFailed | NoticeSource::RunFailed => "✗",
        }
    }

    /// Whether a notice of this kind waits on an answer from the user.
    pub fn needs_you(self) -> bool {
        match self {
            NoticeSource::Escalation | NoticeSource::Knock | NoticeSource::Access => true,
            NoticeSource::Message
            | NoticeSource::Reply
            | NoticeSource::Propagation
            | NoticeSource::Relay
            | NoticeSource::Mesh
            | NoticeSource::Work
            | NoticeSource::Job
            | NoticeSource::JobFailed
            | NoticeSource::Run
            | NoticeSource::RunFailed
            | NoticeSource::Unknown => false,
        }
    }

    pub fn is_mesh(self) -> bool {
        match self {
            NoticeSource::Escalation
            | NoticeSource::Mesh
            | NoticeSource::Knock
            | NoticeSource::Message
            | NoticeSource::Reply
            | NoticeSource::Propagation
            | NoticeSource::Access
            | NoticeSource::Relay
            | NoticeSource::Work => true,
            NoticeSource::Job
            | NoticeSource::JobFailed
            | NoticeSource::Run
            | NoticeSource::RunFailed
            | NoticeSource::Unknown => false,
        }
    }
}

/// Read back through `RawNotice`, so a loaded notice is cleaned and cut as
/// a new one is, and one of a kind that needs the user still does, even
/// when it was saved without the flag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "RawNotice")]
pub struct Notice {
    id: String,
    source: NoticeSource,
    who: String,
    /// One line; the full text is `body`, which may be Markdown.
    summary: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    body: String,
    /// A command the user can run to act on the notice.
    #[serde(skip_serializing_if = "Option::is_none")]
    next_step: Option<String>,
    needs_you: bool,
    read: bool,
    /// Unix seconds.
    received: i64,
}

#[derive(Deserialize)]
#[serde(rename = "Notice")]
struct RawNotice {
    id: String,
    source: NoticeSource,
    who: String,
    summary: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    next_step: Option<String>,
    #[serde(default)]
    needs_you: bool,
    #[serde(default)]
    read: bool,
    received: i64,
}

impl From<RawNotice> for Notice {
    fn from(raw: RawNotice) -> Self {
        Self {
            id: raw.id,
            source: raw.source,
            who: raw.who,
            summary: raw.summary,
            body: raw.body,
            next_step: raw.next_step,
            needs_you: raw.needs_you || raw.source.needs_you(),
            read: raw.read,
            received: raw.received,
        }
        .cleaned()
    }
}

impl Notice {
    /// The text is cleaned as the mesh cleans peer text, so no escape
    /// sequence, control or bidi character is kept; the body keeps its
    /// newlines. The summary keeps its first line, it and `who` trimmed and
    /// cut to `SUMMARY_MAX_CHARS`, and the body loses its trailing whitespace
    /// and is cut to `BODY_MAX_BYTES`; a cut ends in an ellipsis.
    pub fn new(
        source: NoticeSource,
        who: impl Into<String>,
        summary: impl Into<String>,
        body: impl Into<String>,
        received: i64,
    ) -> Self {
        Self {
            id: uuid::Uuid::new_v4().simple().to_string(),
            source,
            who: who.into(),
            summary: summary.into(),
            body: body.into(),
            next_step: None,
            needs_you: source.needs_you(),
            read: false,
            received,
        }
        .cleaned()
    }

    /// The notice with `next_step`, cleaned and cut as the summary is. The
    /// command is rendered again with the active command prefix when it is
    /// used, so it must be built from characters that are safe to put on a
    /// command line: an id that came from a peer is checked before it goes in.
    pub fn with_next_step(mut self, next_step: Option<String>) -> Self {
        self.next_step = next_step;
        self.cleaned()
    }

    pub fn with_read(mut self, read: bool) -> Self {
        self.read = read;
        self
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn source(&self) -> NoticeSource {
        self.source
    }

    pub fn who(&self) -> &str {
        &self.who
    }

    pub fn summary(&self) -> &str {
        &self.summary
    }

    pub fn body(&self) -> &str {
        &self.body
    }

    pub fn next_step(&self) -> Option<&str> {
        self.next_step.as_deref()
    }

    pub fn needs_you(&self) -> bool {
        self.needs_you
    }

    pub fn read(&self) -> bool {
        self.read
    }

    pub fn received(&self) -> i64 {
        self.received
    }

    fn cleaned(mut self) -> Self {
        self.who = cut_line(&self.who);
        self.summary = first_line(&self.summary);
        self.body = cut_body(clean_body(&self.body));
        self.next_step = self
            .next_step
            .as_deref()
            .map(first_line)
            .filter(|step| !step.is_empty());
        self
    }
}

fn first_line(text: &str) -> String {
    cut_line(text.lines().next().unwrap_or_default())
}

fn cut_line(text: &str) -> String {
    let line = display_chars(text).trim().to_string();
    if line.chars().count() <= SUMMARY_MAX_CHARS {
        return line;
    }
    let mut out: String = line.chars().take(SUMMARY_MAX_CHARS - 1).collect();
    out.push(ELLIPSIS);
    out
}

fn clean_body(body: &str) -> String {
    let cleaned = body
        .split('\n')
        .map(display_chars)
        .collect::<Vec<_>>()
        .join("\n");
    cleaned.trim_end().to_string()
}

fn cut_body(mut body: String) -> String {
    if body.len() <= BODY_MAX_BYTES {
        return body;
    }
    let mut end = BODY_MAX_BYTES - ELLIPSIS.len_utf8();
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    body.truncate(end);
    body.push(ELLIPSIS);
    body
}

/// The most recent `NOTICES_MAX` notices, oldest first as filed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct NoticeStore {
    notices: Vec<Notice>,
}

/// The store is held to `NOTICES_MAX`, since the session file may have
/// been edited by hand.
impl<'de> Deserialize<'de> for NoticeStore {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut store = Self {
            notices: Vec::<Notice>::deserialize(deserializer)?,
        };
        store.shrink_to_cap();
        Ok(store)
    }
}

/// A change to a store. The full-screen UI makes each one to its own copy at
/// once and hands it on to the context's store, which may be away with a
/// turn, so both copies end the same. A read or dismissal of every notice
/// names the notices the UI held when the key was pressed, so a store that
/// has since become another session's keeps its own notices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoticeChange {
    Filed(Notice),
    Read(Vec<String>),
    Dismissed(Vec<String>),
}

impl NoticeChange {
    pub fn read(id: impl Into<String>) -> Self {
        Self::Read(vec![id.into()])
    }

    pub fn dismissed(id: impl Into<String>) -> Self {
        Self::Dismissed(vec![id.into()])
    }

    /// The ids of the notices the change is about.
    pub fn names(&self) -> &[String] {
        match self {
            NoticeChange::Filed(notice) => std::slice::from_ref(&notice.id),
            NoticeChange::Read(ids) | NoticeChange::Dismissed(ids) => ids,
        }
    }

    pub fn is_dismissal(&self) -> bool {
        matches!(self, NoticeChange::Dismissed(_))
    }
}

impl NoticeStore {
    /// Whether the store changed: a change naming a notice the store no
    /// longer holds, or a read of one already read, does nothing.
    pub fn apply(&mut self, change: NoticeChange) -> bool {
        match change {
            NoticeChange::Filed(notice) => {
                self.add(notice);
                true
            }
            NoticeChange::Read(ids) => {
                let mut changed = false;
                for id in &ids {
                    changed |= self.mark_read(id);
                }
                changed
            }
            NoticeChange::Dismissed(ids) => {
                let before = self.notices.len();
                self.notices.retain(|notice| !ids.contains(&notice.id));
                self.notices.len() != before
            }
        }
    }

    /// The ids of every notice held, for a read or dismissal of them all.
    pub fn ids(&self) -> Vec<String> {
        self.notices
            .iter()
            .map(|notice| notice.id.clone())
            .collect()
    }

    fn add(&mut self, notice: Notice) {
        self.notices.push(notice);
        self.shrink_to_cap();
    }

    /// Past `NOTICES_MAX` the oldest read notice goes, or the oldest of all
    /// when every one is unread.
    fn shrink_to_cap(&mut self) {
        let excess = self.notices.len().saturating_sub(NOTICES_MAX);
        if excess == 0 {
            return;
        }
        let read = self.notices.iter().filter(|notice| notice.read).count();
        let mut read_to_drop = excess.min(read);
        let mut unread_to_drop = excess - read_to_drop;
        self.notices.retain(|notice| {
            let to_drop = if notice.read {
                &mut read_to_drop
            } else {
                &mut unread_to_drop
            };
            if *to_drop == 0 {
                return true;
            }
            *to_drop -= 1;
            false
        });
    }

    pub fn is_empty(&self) -> bool {
        self.notices.is_empty()
    }

    pub fn unread(&self) -> usize {
        self.notices.iter().filter(|notice| !notice.read).count()
    }

    pub fn unread_needing_you(&self) -> usize {
        self.notices
            .iter()
            .filter(|notice| !notice.read && notice.needs_you)
            .count()
    }

    /// `false` when no notice has that id or it was already read.
    fn mark_read(&mut self, id: &str) -> bool {
        match self.notices.iter_mut().find(|notice| notice.id == id) {
            Some(notice) if !notice.read => {
                notice.read = true;
                true
            }
            _ => false,
        }
    }

    pub fn get(&self, id: &str) -> Option<&Notice> {
        self.notices.iter().find(|notice| notice.id == id)
    }

    /// Newest received first; of two received in the same second, the one filed later.
    pub fn newest_first(&self) -> Vec<&Notice> {
        let mut notices: Vec<&Notice> = self.notices.iter().rev().collect();
        notices.sort_by_key(|notice| std::cmp::Reverse(notice.received));
        notices
    }
}

/// The changes made to one store and not yet made to another, oldest
/// first, for replaying onto the other store.
///
/// A read or dismissal leaves out the notices an earlier kept change
/// already reads or dismisses, and a dismissal drops the kept reads of the
/// notices it names. Neither changes what replay does: a kept filing
/// stays, so a notice filed into a full store evicts the same notice on
/// both sides. While no more than `NOTICES_MAX` notices are filed between
/// drains, replaying the changes onto a store that was the same leaves the
/// two the same. Past that the oldest filing is dropped, with the reads and
/// dismissals of it, and the two still end the same while every notice is
/// unread and none is dismissed; a read or dismissed notice can leave them
/// different, since `NoticeStore` evicts the oldest read notice first.
///
/// `rebase` records the notices the other store holds when the two are
/// made the same, and a read or dismissal leaves out every notice that is
/// neither one of those nor filed by a kept change. The other store can
/// hold no other notice, so a dismissal is never dropped while the notice
/// it names can still be in the other store, and a dismissed notice cannot
/// come back. The queue so keeps at most `NOTICES_MAX` filings, and each
/// notice is named by at most one kept read and one kept dismissal: the
/// kept reads name at most `2 * NOTICES_MAX` notices, and so do the kept
/// dismissals.
#[derive(Debug, Default)]
pub struct PendingNoticeChanges {
    changes: Vec<NoticeChange>,
    /// Empty until the first `rebase`.
    base: HashSet<String>,
}

impl PendingNoticeChanges {
    /// Sets the notices the other store holds, once the two are the same.
    pub fn rebase(&mut self, ids: impl IntoIterator<Item = String>) {
        self.base = ids.into_iter().collect();
    }

    pub fn push(&mut self, mut change: NoticeChange) {
        let dismissal = change.is_dismissal();
        match &mut change {
            NoticeChange::Filed(_) => {}
            NoticeChange::Read(ids) | NoticeChange::Dismissed(ids) => {
                ids.retain(|id| self.may_be_held(id) && !self.already_named(id, dismissal));
                if dismissal {
                    self.drop_reads_of(ids);
                }
            }
        }
        if change.names().is_empty() {
            return;
        }
        self.changes.push(change);
        self.drop_oldest_filings();
    }

    /// Whether the other store can hold `id` once the kept changes are
    /// replayed onto it.
    fn may_be_held(&self, id: &str) -> bool {
        self.base.contains(id)
            || self
                .changes
                .iter()
                .any(|kept| matches!(kept, NoticeChange::Filed(notice) if notice.id == id))
    }

    /// Whether a kept dismissal, or unless `dismissals_only` a kept read,
    /// names `id`. A read or dismissal replayed after it changes nothing
    /// for that notice, while dropping the earlier one would replay it
    /// late, after filings that may evict by it.
    fn already_named(&self, id: &str, dismissals_only: bool) -> bool {
        self.changes.iter().any(|kept| match kept {
            NoticeChange::Filed(_) => false,
            NoticeChange::Read(_) if dismissals_only => false,
            NoticeChange::Read(ids) | NoticeChange::Dismissed(ids) => {
                ids.iter().any(|named| named == id)
            }
        })
    }

    /// The store evicts the oldest read notice first, so while a read
    /// notice is held every notice evicted was a read one filed before it.
    /// Replaying it unread up to its dismissal evicts the same notices.
    fn drop_reads_of(&mut self, ids: &[String]) {
        self.changes.retain_mut(|kept| match kept {
            NoticeChange::Read(kept_ids) => {
                kept_ids.retain(|id| !ids.contains(id));
                !kept_ids.is_empty()
            }
            NoticeChange::Filed(_) | NoticeChange::Dismissed(_) => true,
        });
    }

    /// Past `NOTICES_MAX` kept filings the oldest go, and with them the
    /// kept reads and dismissals of those notices, which the other store
    /// will never hold.
    fn drop_oldest_filings(&mut self) {
        let filings = self
            .changes
            .iter()
            .filter(|kept| matches!(kept, NoticeChange::Filed(_)))
            .count();
        let mut to_drop = filings.saturating_sub(NOTICES_MAX);
        if to_drop == 0 {
            return;
        }
        let mut dropped = Vec::with_capacity(to_drop);
        self.changes.retain_mut(|kept| match kept {
            NoticeChange::Filed(notice) => {
                if to_drop == 0 {
                    return true;
                }
                to_drop -= 1;
                dropped.push(notice.id.clone());
                false
            }
            NoticeChange::Read(ids) | NoticeChange::Dismissed(ids) => {
                ids.retain(|id| !dropped.contains(id));
                !ids.is_empty()
            }
        });
    }

    /// Hands over the kept changes, oldest first, and keeps none.
    pub fn drain(&mut self) -> Vec<NoticeChange> {
        std::mem::take(&mut self.changes)
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notice(source: NoticeSource, received: i64) -> Notice {
        Notice::new(
            source,
            "Sam",
            "Can you look?",
            "Can you look at **CI**?",
            received,
        )
    }

    #[test]
    fn a_new_notice_is_unread_with_an_id_of_its_own() {
        let first = notice(NoticeSource::Message, 10);
        let second = notice(NoticeSource::Message, 10);
        assert!(!first.read);
        assert!(!first.id.is_empty());
        assert_ne!(first.id, second.id);
        assert_eq!(first.next_step, None);
    }

    #[test]
    fn only_escalations_knocks_and_access_requests_need_you() {
        use NoticeSource::*;
        for source in [
            Message,
            Reply,
            Knock,
            Access,
            Propagation,
            Relay,
            Mesh,
            Escalation,
            Work,
            Job,
            JobFailed,
            Run,
            RunFailed,
        ] {
            let wanted = matches!(source, Escalation | Knock | Access);
            assert_eq!(notice(source, 0).needs_you, wanted, "{source:?}");
        }
    }

    #[test]
    fn only_job_and_run_kinds_and_unknown_are_not_from_the_mesh() {
        use NoticeSource::*;
        for source in [
            Message,
            Reply,
            Knock,
            Access,
            Propagation,
            Relay,
            Mesh,
            Escalation,
        ] {
            assert!(source.is_mesh(), "{source:?}");
        }
        for source in [Job, JobFailed, Run, RunFailed, Unknown] {
            assert!(!source.is_mesh(), "{source:?}");
        }
    }

    #[test]
    fn every_kind_has_its_label() {
        use NoticeSource::*;
        let labels = [
            (Message, "Message"),
            (Reply, "Reply"),
            (Knock, "Contact request"),
            (Access, "File request"),
            (Propagation, "Mail sync"),
            (Relay, "Connection"),
            (Mesh, "Mesh"),
            (Escalation, "Envoy needs you"),
            (Work, "Work"),
            (Job, "Job finished"),
            (JobFailed, "Job failed"),
            (Run, "Run"),
            (RunFailed, "Run failed"),
        ];
        for (source, label) in labels {
            assert_eq!(source.label(), label);
            assert!(!source.glyph().is_empty());
        }
    }

    #[test]
    fn adding_counts_unread_and_unread_needing_you() {
        let mut store = NoticeStore::default();
        assert!(store.is_empty());
        store.add(notice(NoticeSource::Message, 1));
        store.add(notice(NoticeSource::Knock, 2));
        store.add(notice(NoticeSource::Escalation, 3));
        assert!(!store.is_empty());
        assert_eq!(store.unread(), 3);
        assert_eq!(store.unread_needing_you(), 2);
    }

    #[test]
    fn marking_read_takes_a_notice_out_of_both_counts() {
        let mut store = NoticeStore::default();
        let knock = notice(NoticeSource::Knock, 1);
        let id = knock.id.clone();
        store.add(knock);
        store.add(notice(NoticeSource::Job, 2));

        assert!(store.mark_read(&id));
        assert_eq!(store.unread(), 1);
        assert_eq!(store.unread_needing_you(), 0);
        assert!(!store.mark_read("no-such-id"));
    }

    #[test]
    fn changes_read_and_dismiss_one_notice_or_all_and_skip_a_missing_one() {
        let mut store = NoticeStore::default();
        let knock = notice(NoticeSource::Knock, 1);
        let job = notice(NoticeSource::Job, 2);
        let (knock_id, job_id) = (knock.id.clone(), job.id.clone());
        store.apply(NoticeChange::Filed(knock));
        store.apply(NoticeChange::Filed(job));
        store.apply(NoticeChange::Filed(notice(NoticeSource::Mesh, 3)));

        store.apply(NoticeChange::read(knock_id.clone()));
        assert_eq!(store.unread(), 2);
        assert!(store.get(&knock_id).unwrap().read);

        store.apply(NoticeChange::dismissed(job_id.clone()));
        assert!(store.get(&job_id).is_none());
        store.apply(NoticeChange::dismissed(job_id.clone()));
        store.apply(NoticeChange::read("no-such-id"));
        assert_eq!(store.newest_first().len(), 2);

        store.apply(NoticeChange::Read(store.ids()));
        assert_eq!(store.unread(), 0);
        store.apply(NoticeChange::Dismissed(store.ids()));
        assert!(store.is_empty());
    }

    #[test]
    fn read_all_and_dismiss_all_touch_only_the_notices_they_name() {
        let mut store = NoticeStore::default();
        store.apply(NoticeChange::Filed(notice(NoticeSource::Knock, 1)));
        let named = store.ids();
        let later = notice(NoticeSource::Job, 2);
        let later_id = later.id.clone();
        store.apply(NoticeChange::Filed(later));

        store.apply(NoticeChange::Read(named.clone()));
        assert!(!store.get(&later_id).unwrap().read);
        assert_eq!(store.unread(), 1);

        store.apply(NoticeChange::Dismissed(named));
        assert_eq!(store.ids(), [later_id]);
    }

    #[test]
    fn a_failed_job_saves_under_a_kind_of_its_own() {
        let mut store = NoticeStore::default();
        store.add(notice(NoticeSource::JobFailed, 4));
        let yaml = serde_yaml::to_string(&store).unwrap();
        assert!(yaml.contains("source: job_failed"), "{yaml}");
        let reloaded: NoticeStore = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(reloaded.newest_first()[0].source, NoticeSource::JobFailed);
        assert_eq!(NoticeSource::JobFailed.glyph(), "✗");
    }

    #[test]
    fn run_notices_save_under_kinds_of_their_own() {
        let saved = r#"- id: n1
  source: run
  who: run 3
  summary: Run 3 queued
  needs_you: false
  read: true
  received: 1700000000
- id: n2
  source: run_failed
  who: run 4
  summary: Run 4 failed
  needs_you: false
  read: false
  received: 1700000100
"#;
        let store: NoticeStore = serde_yaml::from_str(saved).unwrap();
        let notices = store.newest_first();
        assert_eq!(notices[0].source, NoticeSource::RunFailed);
        assert_eq!(notices[1].source, NoticeSource::Run);
        assert_eq!(store.unread(), 1);
        assert_eq!(serde_yaml::to_string(&store).unwrap(), saved);
    }

    #[test]
    fn a_notice_can_be_filed_already_read() {
        assert!(notice(NoticeSource::Run, 0).with_read(true).read);
        assert!(!notice(NoticeSource::Run, 0).with_read(false).read);
    }

    #[test]
    fn a_next_step_is_cleaned_to_one_line_like_the_summary() {
        let step =
            |text: &str| notice(NoticeSource::Escalation, 0).with_next_step(Some(text.to_string()));
        assert_eq!(
            step(" \u{1b}[2J.mesh envoy answer q-1 \"\"\u{202e} \nrm -rf ~")
                .next_step
                .as_deref(),
            Some(".mesh envoy answer q-1 \"\"")
        );
        assert_eq!(step(" \u{0} ").next_step, None);
        assert_eq!(
            notice(NoticeSource::Escalation, 0)
                .with_next_step(None)
                .next_step,
            None
        );
    }

    #[test]
    fn newest_first_orders_by_received_then_by_filing() {
        let mut store = NoticeStore::default();
        let old = notice(NoticeSource::Mesh, 5);
        let tied_first = notice(NoticeSource::Reply, 9);
        let tied_second = notice(NoticeSource::Job, 9);
        let late_filed_older = notice(NoticeSource::Relay, 1);
        for n in [&old, &tied_first, &tied_second, &late_filed_older] {
            store.add(n.clone());
        }
        let ids: Vec<&str> = store
            .newest_first()
            .into_iter()
            .map(|n| n.id.as_str())
            .collect();
        assert_eq!(
            ids,
            [
                tied_second.id.as_str(),
                tied_first.id.as_str(),
                old.id.as_str(),
                late_filed_older.id.as_str()
            ]
        );
    }

    #[test]
    fn a_store_is_a_plain_yaml_list() {
        let mut store = NoticeStore::default();
        store.add(notice(NoticeSource::Escalation, 42));
        let yaml = serde_yaml::to_string(&store).unwrap();
        assert!(yaml.starts_with("- id: "), "{yaml}");
        assert!(yaml.contains("source: escalation"), "{yaml}");
        let reloaded: NoticeStore = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(reloaded, store);
    }

    #[test]
    fn a_notice_reads_with_its_optional_fields_left_out() {
        let yaml = "- id: n1\n  source: job\n  who: job_1\n  summary: done\n  received: 7\n- id: n2\n  source: knock\n  who: Jo\n  summary: knocks\n  received: 8\n";
        let store: NoticeStore = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(store.unread(), 2);
        assert_eq!(store.unread_needing_you(), 1);
        assert!(store.newest_first()[0].needs_you);
    }

    #[test]
    fn a_saved_store_writes_back_byte_for_byte() {
        let saved = r#"- id: n1
  source: escalation
  who: Priya
  summary: share it?
  body: Can I share **the plan**?
  next_step: .mesh envoy answer q-1 ""
  needs_you: true
  read: false
  received: 1700000000
- id: n2
  source: job_failed
  who: job_7
  summary: 'grep failed: exit 2'
  needs_you: false
  read: true
  received: 1700000100
"#;
        let store: NoticeStore = serde_yaml::from_str(saved).unwrap();
        assert_eq!(serde_yaml::to_string(&store).unwrap(), saved);
    }

    #[test]
    fn a_kind_from_a_newer_version_reads_as_unknown_and_draws_as_mesh() {
        let yaml = "- id: n1\n  source: carrier-pigeon\n  who: Sam\n  summary: coo\n  received: 7\n- id: n2\n  source: job\n  who: job_1\n  summary: done\n  received: 8\n";
        let store: NoticeStore = serde_yaml::from_str(yaml).unwrap();
        let notices = store.newest_first();
        assert_eq!(notices[1].source, NoticeSource::Unknown);
        assert_eq!(notices[1].source.label(), NoticeSource::Mesh.label());
        assert_eq!(notices[1].source.glyph(), NoticeSource::Mesh.glyph());
        assert!(!NoticeSource::Unknown.needs_you());
        assert_eq!(notices[0].source, NoticeSource::Job);

        let written = serde_yaml::to_string(&store).unwrap();
        assert!(written.contains("source: unknown"), "{written}");
        assert!(!written.contains("carrier-pigeon"), "{written}");
        let reread: NoticeStore = serde_yaml::from_str(&written).unwrap();
        assert_eq!(reread, store);
    }

    #[test]
    fn a_long_summary_keeps_its_first_line_cut_and_a_long_body_is_cut() {
        let long_line = "x".repeat(SUMMARY_MAX_CHARS + 10);
        let notice = Notice::new(
            NoticeSource::Job,
            "job_1",
            format!("{long_line}\nsecond line"),
            "é".repeat(BODY_MAX_BYTES),
            0,
        );
        assert_eq!(notice.summary.chars().count(), SUMMARY_MAX_CHARS);
        assert!(notice.summary.ends_with(ELLIPSIS));
        assert!(notice.body.len() <= BODY_MAX_BYTES);
        assert!(notice.body.ends_with(ELLIPSIS));

        let short = Notice::new(NoticeSource::Job, "job_1", "first\nsecond", "body", 0);
        assert_eq!(short.summary, "first");
        assert_eq!(short.body, "body");
    }

    #[test]
    fn a_notice_keeps_no_escape_control_or_bidi_character() {
        let notice = Notice::new(
            NoticeSource::Job,
            "\u{1b}[31mjob\u{1b}[0m\r_1\u{0}",
            "\u{1b}[2Jexit 1\r\u{202e}gnp.exe",
            "\u{1b}[31mred\u{1b}[0m\nexit\u{0}1\r\nsafe\u{202e}txt",
            0,
        );
        assert_eq!(notice.who, "job _1");
        assert_eq!(notice.summary, "exit 1 gnp.exe");
        assert_eq!(notice.body, "red\nexit 1 \nsafetxt");

        let again = Notice::new(
            NoticeSource::Job,
            notice.who.clone(),
            notice.summary.clone(),
            notice.body.clone(),
            0,
        );
        assert_eq!(again.who, notice.who);
        assert_eq!(again.summary, notice.summary);
        assert_eq!(again.body, notice.body);
    }

    #[test]
    fn a_notice_trims_its_sender_and_summary_and_the_end_of_its_body() {
        let notice = Notice::new(
            NoticeSource::Message,
            "  Lee \t",
            " \u{1b}[1m hi \u{0}",
            "\n  first\nsecond  \n\n",
            0,
        );
        assert_eq!(notice.who, "Lee");
        assert_eq!(notice.summary, "hi");
        assert_eq!(notice.body, "\n  first\nsecond");
    }

    #[test]
    fn a_long_sender_is_cut_like_the_summary() {
        let notice = Notice::new(
            NoticeSource::Message,
            "s".repeat(SUMMARY_MAX_CHARS + 1),
            "hi",
            "",
            0,
        );
        assert_eq!(notice.who.chars().count(), SUMMARY_MAX_CHARS);
        assert!(notice.who.ends_with(ELLIPSIS));
    }

    #[test]
    fn an_oversized_store_shrinks_to_the_cap_as_it_loads() {
        let yaml: String = (0..NOTICES_MAX + 5)
            .map(|i| {
                let read = i == 3;
                format!(
                    "- id: n{i}\n  source: job\n  who: job_1\n  summary: done\n  read: {read}\n  received: {i}\n"
                )
            })
            .collect();
        let store: NoticeStore = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(store.notices.len(), NOTICES_MAX);
        let ids = store.ids();
        for gone in ["n0", "n1", "n2", "n3", "n4"] {
            assert!(!ids.iter().any(|id| id == gone), "{gone}");
        }
        assert!(ids.iter().any(|id| id == "n5"));
    }

    #[test]
    fn a_store_ten_times_the_cap_drops_read_notices_first_then_the_oldest_unread() {
        let total = NOTICES_MAX * 10;
        let read = |i: usize| i.is_multiple_of(10);
        let yaml: String = (0..total)
            .map(|i| {
                let read = read(i);
                format!(
                    "- id: n{i}\n  source: job\n  who: job_1\n  summary: done\n  read: {read}\n  received: {i}\n"
                )
            })
            .collect();
        let store: NoticeStore = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(store.notices.len(), NOTICES_MAX);
        assert_eq!(store.unread(), NOTICES_MAX);
        let unread: Vec<String> = (0..total)
            .filter(|&i| !read(i))
            .map(|i| format!("n{i}"))
            .collect();
        let expected = unread[unread.len() - NOTICES_MAX..].to_vec();
        assert_eq!(store.ids(), expected);
    }

    #[test]
    fn a_loaded_notice_is_cleaned_and_cut_like_a_new_one() {
        let long = "x".repeat(SUMMARY_MAX_CHARS + 10);
        let body = "y".repeat(BODY_MAX_BYTES + 10);
        let yaml = format!(
            "- id: n1\n  source: message\n  who: \"\\e[31mSam\\e[0m {long}\"\n  summary: \"\\e[2Jhi\\u202e\\nsecond\"\n  body: \"\\e[31mred\\nnext {body}\"\n  next_step: \"\\e[2J.mesh envoy answer q-1\\nrm -rf ~\"\n  received: 1\n"
        );
        let store: NoticeStore = serde_yaml::from_str(&yaml).unwrap();
        let loaded = store.get("n1").unwrap();
        assert!(loaded.who.starts_with("Sam "), "{}", loaded.who);
        assert_eq!(loaded.who.chars().count(), SUMMARY_MAX_CHARS);
        assert!(loaded.who.ends_with(ELLIPSIS));
        assert_eq!(loaded.summary, "hi");
        assert!(
            loaded.body.starts_with("red\nnext "),
            "{}",
            &loaded.body[..20]
        );
        assert!(loaded.body.len() <= BODY_MAX_BYTES);
        assert!(loaded.body.ends_with(ELLIPSIS));
        assert_eq!(loaded.next_step.as_deref(), Some(".mesh envoy answer q-1"));
    }

    #[test]
    fn a_notice_read_on_its_own_is_cleaned_like_a_new_one() {
        let yaml = "id: n1\nsource: job\nwho: \"\\e[31mjob_1 \"\nsummary: \"\\e[2Jdone\\nsecond\"\nbody: \"ok\\u202e  \\n\"\nreceived: 1\n";
        let loaded: Notice = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(loaded.who, "job_1");
        assert_eq!(loaded.summary, "done");
        assert_eq!(loaded.body, "ok");

        let knock = "id: n2\nsource: knock\nwho: Jo\nsummary: knocks\nnext_step: \"\\e[2J.mesh envoy answer q-1\\nrm -rf ~\"\nreceived: 2\n";
        let loaded: Notice = serde_yaml::from_str(knock).unwrap();
        assert!(loaded.needs_you);
        assert_eq!(loaded.next_step.as_deref(), Some(".mesh envoy answer q-1"));
    }

    #[test]
    fn past_the_cap_read_notices_go_first_then_the_oldest_unread() {
        let mut store = NoticeStore::default();
        for received in 0..NOTICES_MAX as i64 {
            store.add(notice(NoticeSource::Message, received));
        }
        let read_id = store.notices[10].id.clone();
        let later_read_id = store.notices[20].id.clone();
        store.mark_read(&later_read_id);
        store.mark_read(&read_id);
        let first_id = store.notices[0].id.clone();

        store.add(notice(NoticeSource::Job, 1_000));
        assert_eq!(store.notices.len(), NOTICES_MAX);
        assert!(store.notices.iter().all(|n| n.id != read_id));
        assert!(store.notices.iter().any(|n| n.id == later_read_id));

        store.add(notice(NoticeSource::Job, 1_001));
        assert!(store.notices.iter().all(|n| n.id != later_read_id));
        assert!(store.notices.iter().any(|n| n.id == first_id));

        store.add(notice(NoticeSource::Job, 1_002));
        assert_eq!(store.notices.len(), NOTICES_MAX);
        assert!(store.notices.iter().all(|n| n.id != first_id));
        assert_eq!(store.unread(), NOTICES_MAX);
    }

    /// Makes `change` to `shown` and, when it changed it, keeps it for the
    /// store `shown` mirrors, as `Notices::change` in the full-screen UI does.
    fn change(shown: &mut NoticeStore, pending: &mut PendingNoticeChanges, change: NoticeChange) {
        if shown.apply(change.clone()) {
            pending.push(change);
        }
    }

    fn file(shown: &mut NoticeStore, pending: &mut PendingNoticeChanges, who: &str) -> String {
        let filed = Notice::new(NoticeSource::Message, who, "hi", "", 1);
        let id = filed.id.clone();
        change(shown, pending, NoticeChange::Filed(filed));
        id
    }

    fn file_jobs(shown: &mut NoticeStore, pending: &mut PendingNoticeChanges, count: usize) {
        for n in 0..count {
            let job = Notice::new(NoticeSource::Job, "job_1", format!("job {n} done"), "", 2);
            change(shown, pending, NoticeChange::Filed(job));
        }
    }

    fn naming<'a>(pending: &'a PendingNoticeChanges, id: &str) -> Vec<&'a NoticeChange> {
        pending
            .changes
            .iter()
            .filter(|change| change.names().iter().any(|named| named == id))
            .collect()
    }

    /// A copy of `shown` for the other store, with the queue emptied and
    /// rebased on it, as `Notices::sync_with` leaves them.
    fn synced(shown: &NoticeStore, pending: &mut PendingNoticeChanges) -> NoticeStore {
        pending.drain();
        pending.rebase(shown.ids());
        shown.clone()
    }

    #[test]
    fn below_the_cap_replaying_the_pending_changes_makes_the_other_store_the_same() {
        let mut shown = NoticeStore::default();
        let mut pending = PendingNoticeChanges::default();
        let kept = file(&mut shown, &mut pending, "Jo");
        let mut other = synced(&shown, &mut pending);

        let lee = file(&mut shown, &mut pending, "Lee");
        let sam = file(&mut shown, &mut pending, "Sam");
        change(&mut shown, &mut pending, NoticeChange::read(kept.clone()));
        file_jobs(&mut shown, &mut pending, NOTICES_MAX / 4);
        change(&mut shown, &mut pending, NoticeChange::dismissed(lee));
        let ids = shown.ids();
        change(&mut shown, &mut pending, NoticeChange::Read(ids));
        change(&mut shown, &mut pending, NoticeChange::dismissed(sam));
        file_jobs(&mut shown, &mut pending, 3);

        for change in pending.drain() {
            other.apply(change);
        }
        assert_eq!(other, shown);
        assert!(pending.is_empty());
    }

    #[test]
    fn at_the_cap_a_notice_filed_and_dismissed_evicts_the_same_notice_on_replay() {
        let mut shown = NoticeStore::default();
        let mut pending = PendingNoticeChanges::default();
        file_jobs(&mut shown, &mut pending, NOTICES_MAX);
        let mut other = synced(&shown, &mut pending);

        let late = file(&mut shown, &mut pending, "Lee");
        change(&mut shown, &mut pending, NoticeChange::dismissed(late));

        for change in pending.drain() {
            other.apply(change);
        }
        assert_eq!(other, shown);
    }

    #[test]
    fn at_the_cap_a_read_named_again_still_evicts_the_notice_it_read_first_on_replay() {
        let mut shown = NoticeStore::default();
        let mut pending = PendingNoticeChanges::default();
        file_jobs(&mut shown, &mut pending, NOTICES_MAX);
        let mut other = synced(&shown, &mut pending);
        let ids = shown.ids();

        change(&mut shown, &mut pending, NoticeChange::read(ids[5].clone()));
        file(&mut shown, &mut pending, "Lee");
        change(
            &mut shown,
            &mut pending,
            NoticeChange::Read(vec![ids[5].clone(), ids[6].clone()]),
        );

        for change in pending.drain() {
            other.apply(change);
        }
        assert_eq!(other, shown);
    }

    #[test]
    fn past_the_cap_only_the_newest_filings_are_kept() {
        let mut shown = NoticeStore::default();
        let mut pending = PendingNoticeChanges::default();
        file_jobs(&mut shown, &mut pending, NOTICES_MAX * 10);
        assert_eq!(pending.changes.len(), NOTICES_MAX);

        let mut other = NoticeStore::default();
        for change in pending.drain() {
            other.apply(change);
        }
        assert_eq!(other, shown);
    }

    /// A dismissal of every notice drops the kept reads of them, and a
    /// flood past the cap after it drops only filings.
    #[test]
    fn a_dismissal_of_all_replaces_what_it_overrides_and_outlasts_a_flood() {
        let mut shown = NoticeStore::default();
        let mut pending = PendingNoticeChanges::default();
        let jo = file(&mut shown, &mut pending, "Jo");
        let lee = file(&mut shown, &mut pending, "Lee");
        let mut other = synced(&shown, &mut pending);
        let ids = shown.ids();
        change(&mut shown, &mut pending, NoticeChange::Read(ids.clone()));
        change(&mut shown, &mut pending, NoticeChange::Dismissed(ids));
        file_jobs(&mut shown, &mut pending, NOTICES_MAX + 1);

        assert!(
            matches!(&pending.changes[0], NoticeChange::Dismissed(ids) if ids == &[jo.clone(), lee.clone()])
        );
        assert!(
            !pending.changes[1..]
                .iter()
                .any(|change| change.names().contains(&jo) || change.names().contains(&lee))
        );
        for change in pending.drain() {
            other.apply(change);
        }
        assert_eq!(other, shown);
    }

    /// A dismissal of one notice drops the kept reads of it and keeps its
    /// filing, and a read of one already read adds nothing, with filings
    /// coming in between.
    #[test]
    fn single_dismissals_and_reads_replace_what_they_override() {
        let mut shown = NoticeStore::default();
        let mut pending = PendingNoticeChanges::default();
        let jo = file(&mut shown, &mut pending, "Jo");
        synced(&shown, &mut pending);
        let lee = file(&mut shown, &mut pending, "Lee");
        let sam = file(&mut shown, &mut pending, "Sam");

        change(&mut shown, &mut pending, NoticeChange::read(jo.clone()));
        change(&mut shown, &mut pending, NoticeChange::read(lee.clone()));
        file_jobs(&mut shown, &mut pending, NOTICES_MAX / 4);
        change(
            &mut shown,
            &mut pending,
            NoticeChange::dismissed(lee.clone()),
        );
        change(&mut shown, &mut pending, NoticeChange::read(sam.clone()));
        file_jobs(&mut shown, &mut pending, NOTICES_MAX / 4);
        // The UI never queues a read that changes nothing, so this repeated
        // read goes straight in to check it adds nothing to the earlier one.
        pending.push(NoticeChange::read(sam.clone()));
        change(
            &mut shown,
            &mut pending,
            NoticeChange::dismissed(jo.clone()),
        );

        assert_eq!(
            naming(&pending, &jo),
            [&NoticeChange::dismissed(jo.clone())]
        );
        let lee_changes = naming(&pending, &lee);
        assert_eq!(lee_changes.len(), 2);
        assert!(matches!(lee_changes[0], NoticeChange::Filed(_)));
        assert_eq!(lee_changes[1], &NoticeChange::dismissed(lee.clone()));
        let sam_changes = naming(&pending, &sam);
        assert_eq!(sam_changes.len(), 2);
        assert!(matches!(sam_changes[0], NoticeChange::Filed(_)));
        assert_eq!(sam_changes[1], &NoticeChange::read(sam.clone()));
    }

    #[test]
    fn a_read_after_a_dismissal_of_the_same_notice_leaves_the_dismissal_in_force() {
        let mut pending = PendingNoticeChanges::default();
        pending.rebase(["n1".to_string()]);
        pending.push(NoticeChange::dismissed("n1"));
        pending.push(NoticeChange::read("n1"));
        assert_eq!(pending.drain(), [NoticeChange::dismissed("n1")]);
    }

    #[test]
    fn a_read_and_a_dismissal_of_a_notice_the_other_store_holds_are_kept() {
        let mut pending = PendingNoticeChanges::default();
        pending.rebase(["n1".to_string(), "n2".to_string()]);
        pending.push(NoticeChange::read("n1"));
        pending.push(NoticeChange::dismissed("n2"));
        assert_eq!(
            pending.drain(),
            [NoticeChange::read("n1"), NoticeChange::dismissed("n2")]
        );
    }

    #[test]
    fn a_read_of_a_notice_neither_held_nor_filed_is_dropped() {
        let mut pending = PendingNoticeChanges::default();
        pending.rebase(["n1".to_string()]);
        pending.push(NoticeChange::read("n9"));
        assert!(pending.is_empty());
        pending.push(NoticeChange::Read(vec!["n9".to_string(), "n1".to_string()]));
        assert_eq!(pending.drain(), [NoticeChange::read("n1")]);
    }

    #[test]
    fn past_the_cap_a_full_store_flooded_with_unread_notices_ends_the_same() {
        let mut shown = NoticeStore::default();
        let mut pending = PendingNoticeChanges::default();
        file_jobs(&mut shown, &mut pending, NOTICES_MAX);
        let mut other = synced(&shown, &mut pending);

        file_jobs(&mut shown, &mut pending, NOTICES_MAX + 10);
        assert_eq!(pending.changes.len(), NOTICES_MAX);
        for change in pending.drain() {
            other.apply(change);
        }
        assert_eq!(other, shown);
    }

    /// The store keeps an unread notice the queue has dropped and evicts a
    /// newer one that was read, so past the cap a read can leave the two
    /// different.
    #[test]
    fn past_the_cap_a_read_notice_can_leave_the_stores_different() {
        let mut shown = NoticeStore::default();
        let mut pending = PendingNoticeChanges::default();
        let oldest = file(&mut shown, &mut pending, "Jo");
        let read = file(&mut shown, &mut pending, "Lee");
        change(&mut shown, &mut pending, NoticeChange::read(read.clone()));
        file_jobs(&mut shown, &mut pending, NOTICES_MAX - 1);

        let mut other = NoticeStore::default();
        for change in pending.drain() {
            other.apply(change);
        }
        assert!(shown.get(&oldest).is_some() && shown.get(&read).is_none());
        assert!(other.get(&oldest).is_none() && other.get(&read).is_some());
    }

    #[test]
    fn a_long_run_of_single_reads_and_dismissals_keeps_the_queue_bounded() {
        let mut shown = NoticeStore::default();
        let mut pending = PendingNoticeChanges::default();
        file_jobs(&mut shown, &mut pending, NOTICES_MAX);
        synced(&shown, &mut pending);
        let held = shown.ids();

        for _ in 0..NOTICES_MAX * 4 {
            let id = file(&mut shown, &mut pending, "Lee");
            change(&mut shown, &mut pending, NoticeChange::read(id.clone()));
            change(&mut shown, &mut pending, NoticeChange::dismissed(id));
        }
        for id in held {
            change(&mut shown, &mut pending, NoticeChange::read(id.clone()));
            change(&mut shown, &mut pending, NoticeChange::dismissed(id));
        }
        assert!(
            pending.changes.len() <= 5 * NOTICES_MAX,
            "{}",
            pending.changes.len()
        );
    }

    /// How many names the kept reads, or the kept dismissals, carry, and
    /// the distinct notices among them.
    fn named_by_kind(pending: &PendingNoticeChanges, dismissals: bool) -> (usize, HashSet<&str>) {
        let names: Vec<&str> = pending
            .changes
            .iter()
            .filter(|change| match change {
                NoticeChange::Filed(_) => false,
                _ => change.is_dismissal() == dismissals,
            })
            .flat_map(|change| change.names().iter().map(String::as_str))
            .collect();
        (names.len(), names.into_iter().collect())
    }

    /// Below the cap replay still makes the stores the same; past it, where
    /// read and dismissed notices leave that unclaimed, the queue stays
    /// within its bound.
    #[test]
    fn a_flood_far_past_the_cap_with_everything_read_and_dismissed_keeps_the_queue_bounded() {
        let batch = NOTICES_MAX / 4;
        let mut shown = NoticeStore::default();
        let mut pending = PendingNoticeChanges::default();
        file_jobs(&mut shown, &mut pending, NOTICES_MAX);
        let base = synced(&shown, &mut pending);

        for filed in (batch..=3 * NOTICES_MAX).step_by(batch) {
            file_jobs(&mut shown, &mut pending, batch);
            for (n, id) in shown.ids().into_iter().enumerate() {
                change(&mut shown, &mut pending, NoticeChange::read(id.clone()));
                if n % 2 == 0 {
                    change(&mut shown, &mut pending, NoticeChange::dismissed(id));
                }
            }

            let filings = pending
                .changes
                .iter()
                .filter(|change| matches!(change, NoticeChange::Filed(_)))
                .count();
            assert!(filings <= NOTICES_MAX, "{filings} filings");
            for dismissals in [false, true] {
                let (count, distinct) = named_by_kind(&pending, dismissals);
                assert_eq!(count, distinct.len(), "dismissals: {dismissals}");
                assert!(
                    count <= 2 * NOTICES_MAX,
                    "{count}, dismissals: {dismissals}"
                );
            }
            if filed <= NOTICES_MAX {
                let mut other = base.clone();
                for change in pending.changes.clone() {
                    other.apply(change);
                }
                assert_eq!(other, shown, "after {filed} filed");
            }
        }
    }

    #[test]
    fn a_change_names_the_notices_it_is_about() {
        let filed = notice(NoticeSource::Job, 1);
        let id = filed.id.clone();
        assert_eq!(
            NoticeChange::Filed(filed).names(),
            std::slice::from_ref(&id)
        );
        assert_eq!(
            NoticeChange::read(id.clone()).names(),
            std::slice::from_ref(&id)
        );
        let dismissal = NoticeChange::Dismissed(vec![id.clone(), "n2".to_string()]);
        assert_eq!(dismissal.names(), [id.clone(), "n2".to_string()]);
        assert!(dismissal.is_dismissal());
        assert!(!NoticeChange::read(id).is_dismissal());
    }
}
