use super::serve::CURSOR_MAX_BYTES;
use crate::config::mesh_config::MAX_FETCH_FILE_BYTES;
use crate::mesh::decline::{DeclineKind, DeclineLog, PeerDecline};
use crate::mesh::inbox::StageError;
use crate::mesh::message::{PEER_LINK_TIMEOUT, PEER_REQUEST_TIMEOUT, PEER_WIRE_VERSION, Route};
use crate::mesh::node::MeshRuntime;
use crate::mesh::request::{
    DispatchError, FETCH_PATH, LIST_PATH, RequestError, RequestOptions, request_remedy,
};
use crate::mesh::shares::LIST_PAGE_SIZE;
use crate::mesh::short;
use crate::mesh::wire::{Dupes, MapReader};
use crate::mesh::wire_path::{WIRE_PATH_MAX_BYTES, WirePath, is_rule_id};

use async_trait::async_trait;
use rmpv::Value;
use rns_transport::destination::DestinationDesc;
use sha2::{Digest, Sha256};
use std::fmt;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

/// How long a fetch waits for its answer: a `MAX_FETCH_FILE_BYTES` Resource on a slow
/// interface takes minutes, where a status card takes a round trip.
pub(crate) const FILE_FETCH_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

const UNKNOWN_RULE: &str = "unknown";

/// The value under `key`, a nil counting as absent and the first occurrence of a repeated
/// key winning.
#[cfg(test)]
pub(crate) fn field<'a>(entries: &'a [(Value, Value)], key: &str) -> Option<&'a Value> {
    MapReader::new(entries, Dupes::FirstWins).get(key)
}

pub(super) fn text_of(value: &Value) -> Option<&str> {
    value.as_str()
}

/// The rule a peer's `invalid_path` reply names, kept only when it is one of
/// `wire_path::RULES`' ids; the model reads it, so a peer may not put words there.
pub(crate) fn rule_of(value: &Value) -> Option<String> {
    let rule = text_of(value)?;
    Some(if is_rule_id(rule) {
        rule.to_string()
    } else {
        UNKNOWN_RULE.to_string()
    })
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SharedEntry {
    pub path: String,
    pub size: u64,
    pub sha256: [u8; 32],
    pub mtime: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SharesPage {
    pub entries: Vec<SharedEntry>,
    pub next: Option<String>,
}

impl SharesPage {
    /// The page as the peer sent it, capped and with malformed entries skipped.
    pub(crate) fn from_value(value: &Value, dest8: &str) -> Result<Self, FileShareError> {
        let page =
            MapReader::of(value, Dupes::FirstWins).ok_or(FileShareError::Malformed("map"))?;
        if page.u64("v").and_then(Result::ok) != Some(PEER_WIRE_VERSION) {
            return Err(FileShareError::Malformed("v"));
        }
        let listed = page
            .array("entries")
            .and_then(Result::ok)
            .ok_or(FileShareError::Malformed("entries"))?;
        let next = match page.str("next") {
            None => None,
            Some(cursor) => Some(
                cursor
                    .ok()
                    .filter(|cursor| cursor.len() <= CURSOR_MAX_BYTES)
                    .map(str::to_string)
                    .ok_or(FileShareError::Malformed("next"))?,
            ),
        };
        let mut page = Vec::new();
        let mut skipped = 0;
        for entry in listed.iter().take(LIST_PAGE_SIZE) {
            match Self::entry(entry) {
                Some(entry) => page.push(entry),
                None => skipped += 1,
            }
        }
        if skipped > 0 {
            debug!("Mesh /list from {dest8} carried {skipped} entries this Coyote could not read");
        }
        Ok(Self {
            entries: page,
            next,
        })
    }

    pub(crate) fn entry(value: &Value) -> Option<SharedEntry> {
        let entry = MapReader::of(value, Dupes::FirstWins)?;
        let path = entry
            .str("path")
            .and_then(Result::ok)
            .filter(|path| path.len() <= WIRE_PATH_MAX_BYTES && WirePath::parse(path).is_ok())?;
        let size = entry.u64("size").and_then(Result::ok)?;
        let sha256 = entry.bin_exact::<32>("sha256").and_then(Result::ok)?;
        let mtime = entry
            .f64("mtime")
            .and_then(Result::ok)
            .filter(|mtime| mtime.is_finite())?;
        Some(SharedEntry {
            path: path.to_string(),
            size,
            sha256,
            mtime,
        })
    }
}

/// The cursor is the peer's own text and goes into a `next_action` the model will
/// repeat, so only the unreserved URI alphabet passes.
pub(crate) fn is_cursor_shaped(cursor: &str) -> bool {
    (1..=64).contains(&cursor.len())
        && cursor
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'-'))
}

/// What a fetch came back with. Everything but `Staged` is the peer's typed answer;
/// a path this node's own grammar refuses is `InvalidPath` without a round trip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Fetched {
    Staged {
        path: PathBuf,
        size: u64,
        sha256: [u8; 32],
    },
    NotModified {
        sha256: [u8; 32],
    },
    NotShared,
    InvalidPath {
        rule: String,
    },
    TooLarge {
        limit: u64,
    },
}

/// The peer's typed answer before this node has staged anything. An `ok` reply is judged
/// in the order bytes, their count against `MAX_FETCH_FILE_BYTES`, `size`, `sha256`, then
/// the digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FetchReply {
    Ok {
        bytes: Vec<u8>,
        size: u64,
        sha256: [u8; 32],
    },
    NotModified {
        sha256: [u8; 32],
    },
    NotShared,
    InvalidPath {
        rule: String,
    },
    TooLarge {
        limit: u64,
    },
}

/// Fetches a file a peer shares, by node code, for the work inputs a task names by
/// reference. `MeshSlot` is the production fetcher.
#[async_trait]
pub(crate) trait InputFetcher: Send + Sync {
    /// The live answer of the instance `destination`, lowercase hex, to a fetch of `path`,
    /// asked without `if_sha256` so an `ok` carries the bytes. Nothing is staged. The
    /// mesh being off, or no route to `destination`, is an error.
    async fn fetch(&self, destination: &str, path: &str) -> anyhow::Result<FetchReply>;
}

/// Reads a `/list` reply body; a dispatch error there means the peer serves no files.
fn read_list_reply(value: &Value, dest8: &str) -> Result<SharesPage, FileShareError> {
    if DispatchError::from_value(value).is_some() {
        return Err(FileShareError::NotServed);
    }
    SharesPage::from_value(value, dest8)
}

/// Reads a `/fetch` reply body; a dispatch error there means the peer serves no files.
pub(crate) fn read_fetch_reply(value: &Value) -> Result<FetchReply, FileShareError> {
    if DispatchError::from_value(value).is_some() {
        return Err(FileShareError::NotServed);
    }
    let reply = MapReader::of(value, Dupes::FirstWins).ok_or(FileShareError::Malformed("map"))?;
    if reply.u64("v").and_then(Result::ok) != Some(PEER_WIRE_VERSION) {
        return Err(FileShareError::Malformed("v"));
    }
    let status = reply
        .str("status")
        .and_then(Result::ok)
        .ok_or(FileShareError::Malformed("status"))?;
    match status {
        "ok" => {
            let bytes = reply
                .bin("bytes")
                .and_then(Result::ok)
                .ok_or(FileShareError::Malformed("bytes"))?;
            if bytes.len() as u64 > MAX_FETCH_FILE_BYTES {
                return Err(FileShareError::Oversize { len: bytes.len() });
            }
            let size = reply
                .u64("size")
                .and_then(Result::ok)
                .ok_or(FileShareError::Malformed("size"))?;
            if size != bytes.len() as u64 {
                return Err(FileShareError::Malformed("size"));
            }
            let sha256 = reply
                .bin_exact::<32>("sha256")
                .and_then(Result::ok)
                .ok_or(FileShareError::Malformed("sha256"))?;
            let digest: [u8; 32] = Sha256::digest(bytes).into();
            if digest != sha256 {
                return Err(FileShareError::Corrupt);
            }
            Ok(FetchReply::Ok {
                bytes: bytes.to_vec(),
                size,
                sha256: digest,
            })
        }
        "not_modified" => {
            let sha256 = reply
                .bin_exact::<32>("sha256")
                .and_then(Result::ok)
                .ok_or(FileShareError::Malformed("sha256"))?;
            Ok(FetchReply::NotModified { sha256 })
        }
        "not_shared" => Ok(FetchReply::NotShared),
        "invalid_path" => {
            let rule = reply
                .get("rule")
                .and_then(rule_of)
                .ok_or(FileShareError::Malformed("rule"))?;
            Ok(FetchReply::InvalidPath { rule })
        }
        "too_large" => {
            let limit = reply
                .u64("limit")
                .and_then(Result::ok)
                .ok_or(FileShareError::Malformed("limit"))?;
            Ok(FetchReply::TooLarge { limit })
        }
        _ => Err(FileShareError::UnknownStatus),
    }
}

/// Why a listing or a fetch did not yield its answer. The file's bytes never appear in
/// one, and neither does a status word the peer made up.
#[derive(Debug)]
pub(crate) enum FileShareError {
    /// The request failed for any reason but the peer's `NoAccess` or its silence.
    Transport(RequestError),
    /// The peer refused (it answered `NoAccess`: this node trusts it, but it has not
    /// trusted this instance) or the link came up and it did not answer in time. Either
    /// way the remedy is on the peer's side.
    Declined(PeerDecline),
    /// The peer let the request through but serves no files.
    NotServed,
    /// The reply is not the shape this Coyote reads; names the key that broke it.
    Malformed(&'static str),
    /// The peer sent more than `MAX_FETCH_FILE_BYTES`; the bytes were discarded.
    Oversize {
        len: usize,
    },
    Corrupt,
    UnknownStatus,
    Stage(StageError),
}

impl fmt::Display for FileShareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(err)
                if err.is_retryable_wait() || matches!(err, RequestError::Timeout { .. }) =>
            {
                write!(f, "{err}. {}.", request_remedy(err))
            }
            Self::Transport(err) => write!(f, "{err}"),
            Self::Declined(d) => write!(f, "{d}"),
            Self::NotServed => write!(f, "that session does not share files"),
            Self::Malformed(key) => write!(f, "that session's reply could not be read: `{key}`"),
            Self::Oversize { len } => write!(
                f,
                "that session sent {len} bytes, above the {MAX_FETCH_FILE_BYTES}-byte limit; discarded"
            ),
            Self::Corrupt => write!(f, "that session's bytes do not match the hash it sent"),
            Self::UnknownStatus => write!(f, "that session sent an unknown status"),
            Self::Stage(err) => write!(f, "{err}"),
        }
    }
}

impl FileShareError {
    /// The sentence as a log line carries it, as `SendError::log_text` writes it.
    pub(crate) fn log_text(&self) -> String {
        self.decline_log_text()
    }
}

impl DeclineLog for FileShareError {
    fn declined(&self) -> Option<&PeerDecline> {
        match self {
            Self::Declined(d) => Some(d),
            _ => None,
        }
    }

    fn with_decline(&self, decline: PeerDecline) -> Self {
        Self::Declined(decline)
    }
}

impl std::error::Error for FileShareError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(err) => Some(err),
            Self::Stage(err) => Some(err),
            _ => None,
        }
    }
}

/// One `/list` page as a peer answered it, with when it was heard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Listing {
    pub entries: Vec<ListedFile>,
    pub heard_at: SystemTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListedFile {
    pub path: String,
    pub size: u64,
}

impl MeshRuntime {
    /// A request failure as a listing or fetch reports it: the peer's `NoAccess` or its
    /// silence once the link came up names which side has not trusted whom; anything else
    /// is the transport's to describe. Silence from a peer this node has heard a listing
    /// or a claim from since it started is the transport's too: that peer answered this
    /// instance, so it trusts it, and a retry is the step.
    fn fetch_failure(&self, destination: &DestinationDesc, err: RequestError) -> FileShareError {
        let dest_hex = destination.address_hash.to_hex_string();
        match err {
            err if err.is_access_refusal() => {
                FileShareError::Declined(self.decline(DeclineKind::Refused, &dest_hex))
            }
            RequestError::Timeout { .. } if !self.memory().has_answered(&dest_hex) => {
                FileShareError::Declined(self.decline(DeclineKind::Silent, &dest_hex))
            }
            err => FileShareError::Transport(err),
        }
    }

    /// One page of the files the peer `route` leads to shares with this node, answered live
    /// or not at all. A page that was read is remembered for `last_listing`.
    pub(crate) async fn list_shares(
        &self,
        route: Route,
        prefix: Option<&str>,
        cursor: Option<&str>,
    ) -> Result<SharesPage, FileShareError> {
        let destination = &route.desc;
        let body = Value::Map(vec![
            (Value::from("v"), Value::from(PEER_WIRE_VERSION)),
            (
                Value::from("prefix"),
                prefix.map_or(Value::Nil, Value::from),
            ),
            (
                Value::from("cursor"),
                cursor.map_or(Value::Nil, Value::from),
            ),
        ]);
        let options = route.options(self.request_timeouts().raise(RequestOptions {
            request_timeout: PEER_REQUEST_TIMEOUT,
            link_timeout: PEER_LINK_TIMEOUT,
            path_requested: false,
            foreground: false,
            first_contact: false,
        }));
        let reply = self
            .request(destination, LIST_PATH, body, options)
            .await
            .map_err(|err| self.fetch_failure(destination, err))?;
        let destination_hex = destination.address_hash.to_hex_string();
        let page = read_list_reply(&reply, short(&destination_hex))?;
        self.memory().remember_list(
            &destination_hex,
            Listing {
                entries: page
                    .entries
                    .iter()
                    .map(|entry| ListedFile {
                        path: entry.path.clone(),
                        size: entry.size,
                    })
                    .collect(),
                heard_at: SystemTime::now(),
            },
            prefix.is_none() && cursor.is_none(),
        );
        Ok(page)
    }

    /// Asks the peer `route` leads to for `path` and returns its typed answer, bytes
    /// included, staging nothing. `if_sha256` is the hash this node already holds, so an
    /// unchanged file comes back as `NotModified` without its bytes. The peer counts both
    /// `ok` and a hash match as the fetch, so either spends this node's grant use on
    /// `path` whatever the caller does with the bytes.
    pub(crate) async fn fetch_reply(
        &self,
        route: Route,
        path: &WirePath,
        if_sha256: Option<[u8; 32]>,
    ) -> Result<FetchReply, FileShareError> {
        let destination = &route.desc;
        let body = Value::Map(vec![
            (Value::from("v"), Value::from(PEER_WIRE_VERSION)),
            (Value::from("path"), Value::from(path.as_str())),
            (
                Value::from("if_sha256"),
                if_sha256.map_or(Value::Nil, |hash| Value::Binary(hash.to_vec())),
            ),
        ]);
        let options = route.options(RequestOptions {
            request_timeout: FILE_FETCH_REQUEST_TIMEOUT,
            link_timeout: PEER_LINK_TIMEOUT,
            path_requested: false,
            foreground: false,
            first_contact: false,
        });
        let reply = self
            .request(destination, FETCH_PATH, body, options)
            .await
            .map_err(|err| self.fetch_failure(destination, err))?;
        let reply = read_fetch_reply(&reply)?;
        if matches!(
            reply,
            FetchReply::Ok { .. } | FetchReply::NotModified { .. }
        ) {
            self.memory()
                .spend_grant(&destination.address_hash.to_hex_string(), path.as_str());
        }
        Ok(reply)
    }

    /// Fetches `path` from `destination` and stages the bytes under this instance's inbox,
    /// or returns the peer's typed answer, as `fetch_reply` asks for it.
    pub(crate) async fn fetch_file(
        &self,
        route: Route,
        path: &str,
        if_sha256: Option<[u8; 32]>,
    ) -> Result<Fetched, FileShareError> {
        let peer_destination = route.desc.address_hash.to_hex_string();
        let wire_path = match WirePath::parse(path) {
            Ok(wire_path) => wire_path,
            Err(invalid) => {
                return Ok(Fetched::InvalidPath {
                    rule: invalid.rule.to_string(),
                });
            }
        };
        match self.fetch_reply(route, &wire_path, if_sha256).await? {
            FetchReply::Ok {
                bytes,
                size,
                sha256: digest,
            } => {
                // The grant use is already spent whether or not staging succeeds; the
                // reference stays unfetched until something lands.
                let staging = self.inbox_staging();
                let staged_under = peer_destination.clone();
                let staged = tokio::task::spawn_blocking(move || {
                    staging.stage(&staged_under, &wire_path, &digest, &bytes)
                })
                .await
                .map_err(|err| FileShareError::Stage(StageError::Io(err.into())))?
                .map_err(FileShareError::Stage)?;
                self.memory().mark_fetched(&peer_destination, path, &staged);
                Ok(Fetched::Staged {
                    path: staged,
                    size,
                    sha256: digest,
                })
            }
            // Nothing was staged, so the reference stays as it was.
            FetchReply::NotModified { sha256 } => Ok(Fetched::NotModified { sha256 }),
            FetchReply::NotShared => Ok(Fetched::NotShared),
            FetchReply::InvalidPath { rule } => Ok(Fetched::InvalidPath { rule }),
            FetchReply::TooLarge { limit } => Ok(Fetched::TooLarge { limit }),
        }
    }

    /// The last listing page `destination` answered with, sizes and when it was heard
    /// included, if it is among the last `LAST_LIST_CACHE_PEERS` peers listed.
    pub(crate) fn last_listing(&self, destination_hex: &str) -> Option<Listing> {
        self.memory().lists.get(destination_hex)
    }
}

#[cfg(test)]
mod no_answer_tests {
    #[cfg(unix)]
    use super::*;
    #[cfg(unix)]
    use crate::mesh::request::RefusalCode;
    #[cfg(unix)]
    use crate::mesh::test_support::beside_a_stub_that_does_not_know_it;

    /// How a listing or a fetch reports each way a request can end without a reply: the
    /// peer's silence on a link that came up names the remedy on the peer's side, its
    /// `NoAccess` keeps the refusal sentence, and a link that never came up stays the
    /// transport's to describe.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn silence_after_the_link_came_up_is_reported_as_no_answer() {
        let (stub, started, slot) = beside_a_stub_that_does_not_know_it("fetch-no-answer").await;
        let runtime = &started.runtime;
        let to = stub.destination_hex();
        let desc = runtime.resolve_destination(&to).await.unwrap();
        let own = runtime.current_destination_hash();
        let after = Duration::from_secs(2);

        let silent = runtime.fetch_failure(
            &desc,
            RequestError::Timeout {
                path: FETCH_PATH.to_string(),
                after,
            },
        );
        let FileShareError::Declined(no_answer) = &silent else {
            panic!("{silent:?}");
        };
        let who = runtime
            .owner_namer()
            .who(runtime.identity_at(&to).as_deref(), &to)
            .to_string();
        assert_eq!(
            *no_answer,
            PeerDecline::silent(&to, own.clone()).named(Some(&who))
        );
        assert_eq!(
            silent.to_string(),
            format!(
                "no answer from \"{who}\": most likely it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session).",
            )
        );

        let refused = runtime.fetch_failure(&desc, RequestError::Refused(RefusalCode::NoAccess));
        assert_eq!(
            refused.to_string(),
            runtime.decline(DeclineKind::Refused, &to).to_string()
        );

        let never_linked = runtime.fetch_failure(
            &desc,
            RequestError::LinkActivationTimeout {
                path: LIST_PATH.to_string(),
                after,
                recently_seen: false,
                retried_to: None,
            },
        );
        assert!(
            matches!(
                never_linked,
                FileShareError::Transport(RequestError::LinkActivationTimeout { .. })
            ),
            "{never_linked:?}"
        );
        assert_eq!(
            never_linked.to_string(),
            "No mesh connection to that session came up within 2.0s. Try again in a minute; `.mesh people list` shows when that session was last seen."
        );
        assert!(slot.stop().await.unwrap());
        stub.stop().await;
    }
}

#[cfg(test)]
mod listed_then_timeout_tests {
    #[cfg(unix)]
    use super::*;
    #[cfg(unix)]
    use crate::mesh::test_support::beside_a_stub_that_does_not_know_it;

    /// A peer that answered a listing, or lent this node a file, has trusted this
    /// instance, so its silence on a later request is a transport hiccup to retry, never
    /// the distrust a silent stranger is reported as.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn listed_then_the_fetch_timed_out() {
        let (stub, started, slot) = beside_a_stub_that_does_not_know_it("fetch-listed").await;
        let runtime = &started.runtime;
        let to = stub.destination_hex();
        let desc = runtime.resolve_destination(&to).await.unwrap();
        let timed_out = RequestError::Timeout {
            path: FETCH_PATH.to_string(),
            after: Duration::from_secs(2),
        };
        runtime.memory().remember_listing_for_tests(
            &to,
            vec![ListedFile {
                path: "docs/a.md".to_string(),
                size: 3,
            }],
            SystemTime::now(),
        );

        let after_listing = runtime.fetch_failure(&desc, timed_out.clone());

        assert!(
            matches!(&after_listing, FileShareError::Transport(err) if *err == timed_out),
            "{after_listing:?}"
        );
        assert_eq!(
            after_listing.to_string(),
            format!("{timed_out}. {}.", request_remedy(&timed_out))
        );
        assert!(
            !after_listing.to_string().contains("trusted"),
            "{after_listing}"
        );
        assert!(slot.stop().await.unwrap());
        stub.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lent_a_file_then_the_fetch_timed_out() {
        let (stub, started, slot) = beside_a_stub_that_does_not_know_it("fetch-lent").await;
        let runtime = &started.runtime;
        let to = stub.destination_hex();
        let desc = runtime.resolve_destination(&to).await.unwrap();
        let timed_out = RequestError::Timeout {
            path: FETCH_PATH.to_string(),
            after: Duration::from_secs(2),
        };
        runtime
            .memory()
            .remember_reference(&to, &"cc".repeat(16), "message-1", "docs/a.md");

        let after_claim = runtime.fetch_failure(&desc, timed_out.clone());

        assert!(
            matches!(&after_claim, FileShareError::Transport(err) if *err == timed_out),
            "{after_claim:?}"
        );
        assert!(slot.stop().await.unwrap());
        stub.stop().await;
    }
}

#[cfg(test)]
mod tests {
    use super::super::serve::status_reply;
    use super::super::sha256_of;
    use super::*;
    use crate::mesh::request::PathHash;
    use crate::mesh::test_support::map;

    /// What a fetch shows and logs for a peer that refused it and for one that stayed
    /// silent, word for word; the log line names the peer by its short hash alone.
    #[test]
    fn a_refused_and_a_silent_fetch_show_and_log_their_sentences_word_for_word() {
        let destination = "ab".repeat(16);
        let own = "cd".repeat(16);
        let refused = FileShareError::Declined(PeerDecline::refused(
            &destination,
            Some("Ann / laptop"),
            own.clone(),
        ));
        let silent = FileShareError::Declined(
            PeerDecline::silent(&destination, own.clone()).named(Some("Ann / laptop")),
        );

        assert_eq!(
            refused.to_string(),
            format!(
                "\"Ann / laptop\" (abababab) refused the request: it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). (You do trust them.)"
            )
        );
        assert_eq!(
            refused.log_text(),
            format!(
                "abababab refused the request: it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). (You do trust them.)"
            )
        );
        assert_eq!(
            silent.to_string(),
            format!(
                "no answer from \"Ann / laptop\" (abababab): most likely it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session)."
            )
        );
        assert_eq!(
            silent.log_text(),
            format!(
                "no answer from abababab: most likely it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session)."
            )
        );
    }

    /// `fetch_file` waits `FILE_FETCH_REQUEST_TIMEOUT` for its reply where `list_shares`
    /// waits a status round trip: a file is a Resource that takes minutes on a slow
    /// interface. Also checked by `expected_constants_render_to_the_pinned_literal_sequence`.
    #[cfg(unix)]
    #[test]
    fn a_file_fetch_waits_two_minutes_where_a_listing_waits_a_round_trip() {
        assert_eq!(FILE_FETCH_REQUEST_TIMEOUT, Duration::from_secs(120));
        assert_eq!(PEER_REQUEST_TIMEOUT, Duration::from_secs(15));
        assert!(FILE_FETCH_REQUEST_TIMEOUT > PEER_REQUEST_TIMEOUT);
    }

    #[test]
    fn a_peers_invalid_path_rule_is_kept_only_when_it_is_a_known_rule_id() {
        let reply = |rule: Value| status_reply("invalid_path", vec![("rule", rule)]);
        let rule_in = |reply: &Value| {
            MapReader::of(reply, Dupes::FirstWins)
                .unwrap()
                .get("rule")
                .and_then(rule_of)
                .ok_or(FileShareError::Malformed("rule"))
        };

        assert_eq!(rule_in(&reply(Value::from("segment"))).unwrap(), "segment");
        assert_eq!(
            rule_in(&reply(Value::from("trailing_dot"))).unwrap(),
            "trailing_dot"
        );
        for rule in [
            "x\n=== y",
            "Segment",
            "segment_",
            "unknown",
            "run rm -rf",
            "",
            "é",
            &"a".repeat(33),
        ] {
            assert_eq!(
                rule_in(&reply(Value::from(rule))).unwrap(),
                "unknown",
                "{rule:?}"
            );
        }
        assert!(matches!(
            rule_in(&reply(Value::from(7u8))),
            Err(FileShareError::Malformed("rule"))
        ));
    }

    #[test]
    fn every_wire_path_rule_id_passes_rule_of_unchanged() {
        for (id, _) in crate::mesh::wire_path::RULES {
            assert_eq!(rule_of(&Value::from(id)).as_deref(), Some(id));
        }
    }

    /// A listed entry and a fetch reply read `sha256` as a 32-byte `bin`, `bytes` as a
    /// `bin`, and `mtime` as any finite number.
    #[test]
    fn listed_entries_and_fetch_replies_read_bins_and_numbers_strictly() {
        let entry = |sha256: Value, mtime: Value| {
            SharesPage::entry(&map(vec![
                ("path", Value::from("docs/a.md")),
                ("path", Value::from("docs/b.md")),
                ("size", Value::from(1u64)),
                ("sha256", sha256),
                ("mtime", mtime),
            ]))
        };
        assert_eq!(
            entry(Value::Binary(vec![7; 32]), Value::from(4u64)),
            Some(SharedEntry {
                path: "docs/a.md".into(),
                size: 1,
                sha256: [7; 32],
                mtime: 4.0,
            })
        );
        for (sha256, mtime) in [
            (Value::Binary(vec![7; 31]), Value::F64(1.0)),
            (Value::from("7".repeat(32)), Value::F64(1.0)),
            (Value::Binary(vec![7; 32]), Value::F64(f64::INFINITY)),
            (Value::Binary(vec![7; 32]), Value::F64(f64::NAN)),
        ] {
            assert_eq!(
                entry(sha256.clone(), mtime.clone()),
                None,
                "{sha256:?} {mtime:?}"
            );
        }

        let bytes = b"hello".to_vec();
        let ok = |bytes_value: Value, sha256: Value| {
            read_fetch_reply(&status_reply(
                "ok",
                vec![
                    ("bytes", bytes_value),
                    ("size", Value::from(5u64)),
                    ("sha256", sha256),
                ],
            ))
        };
        assert!(matches!(
            ok(
                Value::Binary(bytes.clone()),
                Value::Binary(sha256_of(&bytes).to_vec())
            ),
            Ok(FetchReply::Ok { .. })
        ));
        assert!(matches!(
            ok(
                Value::from("hello"),
                Value::Binary(sha256_of(&bytes).to_vec())
            ),
            Err(FileShareError::Malformed("bytes"))
        ));
        assert!(matches!(
            ok(
                Value::Binary(bytes.clone()),
                Value::Binary(sha256_of(&bytes)[..31].to_vec())
            ),
            Err(FileShareError::Malformed("sha256"))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_peers_listing_page_is_capped_and_its_unreadable_entries_are_skipped() {
        let entry = |path: &str| {
            map(vec![
                ("path", Value::from(path)),
                ("size", Value::from(1u64)),
                ("sha256", Value::Binary(vec![7; 32])),
                ("mtime", Value::F64(1.0)),
            ])
        };
        let page = |version: u64, entries: Vec<Value>, next: Value| {
            map(vec![
                ("v", Value::from(version)),
                ("entries", Value::Array(entries)),
                ("next", next),
            ])
        };

        let good = SharesPage::from_value(
            &page(1, vec![entry("docs/a.md")], Value::from("c".repeat(32))),
            "dest8",
        )
        .unwrap();
        assert_eq!(
            good,
            SharesPage {
                entries: vec![SharedEntry {
                    path: "docs/a.md".into(),
                    size: 1,
                    sha256: [7; 32],
                    mtime: 1.0,
                }],
                next: Some("c".repeat(32)),
            }
        );

        let wrong_version = SharesPage::from_value(&page(2, Vec::new(), Value::Nil), "dest8");
        assert!(matches!(wrong_version, Err(FileShareError::Malformed("v"))));
        let long_cursor =
            SharesPage::from_value(&page(1, Vec::new(), Value::from("c".repeat(65))), "dest8");
        assert!(matches!(
            long_cursor,
            Err(FileShareError::Malformed("next"))
        ));
        let no_entries = SharesPage::from_value(&map(vec![("v", Value::from(1u64))]), "dest8");
        assert!(matches!(
            no_entries,
            Err(FileShareError::Malformed("entries"))
        ));

        let many: Vec<Value> = (0..=LIST_PAGE_SIZE)
            .map(|n| entry(&format!("docs/{n}.md")))
            .collect();
        let capped = SharesPage::from_value(&page(1, many, Value::Nil), "dest8").unwrap();
        assert_eq!(capped.entries.len(), LIST_PAGE_SIZE);

        let mixed = page(
            1,
            vec![
                entry("../x"),
                map(vec![("path", Value::from("docs/no-size.md"))]),
                entry("docs/b.md"),
            ],
            Value::Nil,
        );
        let read = SharesPage::from_value(&mixed, "dest8").unwrap();
        let paths: Vec<&str> = read
            .entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert_eq!(paths, ["docs/b.md"]);
    }

    #[test]
    fn a_list_reply_that_is_a_dispatch_error_is_not_served_and_a_page_reads_as_a_page() {
        for refusal in [
            DispatchError::UnknownPath {
                path_hash: PathHash::of(LIST_PATH).to_string(),
            },
            DispatchError::NoProvider {
                path: LIST_PATH.to_string(),
            },
        ] {
            let read = read_list_reply(&refusal.to_value(), "dest8");
            assert!(matches!(read, Err(FileShareError::NotServed)), "{read:?}");
        }

        let page = map(vec![
            ("v", Value::from(PEER_WIRE_VERSION)),
            (
                "entries",
                Value::Array(vec![map(vec![
                    ("path", Value::from("docs/a.md")),
                    ("size", Value::from(1u64)),
                    ("sha256", Value::Binary(vec![7; 32])),
                    ("mtime", Value::F64(1.0)),
                ])]),
            ),
            ("next", Value::from("c".repeat(32))),
        ]);
        let read = read_list_reply(&page, "dest8").unwrap();
        assert_eq!(read, SharesPage::from_value(&page, "dest8").unwrap());
        assert_eq!(read.entries.len(), 1);

        let wrong_version = map(vec![("v", Value::from(2u64))]);
        assert!(matches!(
            read_list_reply(&wrong_version, "dest8"),
            Err(FileShareError::Malformed("v"))
        ));
    }
}
