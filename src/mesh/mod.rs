#![deny(unsafe_code)]

pub(crate) mod access;
mod announce;
pub(crate) mod brief;
pub(crate) mod card;
pub(crate) mod card_cadence;
pub(crate) mod card_refusals;
#[cfg(test)]
pub(crate) mod conformance;
pub(crate) mod envoy;
pub(crate) mod envoy_sessions;
pub(crate) mod events;
pub(crate) mod fetch;
#[cfg(test)]
mod fuzz;
pub(crate) mod grants;
pub(crate) mod identity;
pub(crate) mod idle;
pub(crate) mod inbox;
mod instances;
pub(crate) mod knock;
pub(crate) mod knocks;
mod lan_count;
pub(crate) mod limits;
mod lock;
pub(crate) mod message;
mod node;
pub(crate) mod notify;
mod peers;
pub(crate) mod pending;
pub(crate) mod people;
#[cfg(test)]
mod pins;
mod propagation;
mod propagation_fetch;
mod propagation_nodes;
mod protocol;
pub(crate) mod request;
mod routes;
// pub(crate): the REPL pins the shared refusal wording in its tests.
pub(crate) mod schema;
mod sent_threads;
pub(crate) mod shares;
pub(crate) mod snapshot;
pub(crate) mod trust;
mod upstream;
pub(crate) mod wire_path;

pub(crate) use announce::{HEARTBEAT_PERIOD_SECS, HEARTBEAT_SECS, PATH_REQUEST_TIMEOUT};
pub(crate) use instances::InstanceSession;
pub(crate) use lan_count::{ReadEffort, known_host_total};
#[cfg(test)]
pub(crate) use node::MESH_PROGRESS_MIN_INTERVAL;
#[cfg(test)]
pub(crate) use node::dismiss_held_by_envoy;
#[cfg(test)]
pub(crate) use node::session_destination_name;
pub(crate) use node::{
    AddressName, AlreadyClosed, DialAdvice, DialFailure, HUMAN_DECLINED, InterfaceState,
    InterfaceStatus, LocalEndpoint, MESH_ALREADY_ON, MeshPaths, MeshRuntime, MeshSlot, NameTarget,
    NodeOptions, POST_STOP_GRACE, SHUTDOWN_GRACE, already_closed, loopback_endpoint,
    peer_session_name, refusal_reply,
};
pub(crate) use peers::{PEER_STALE_AFTER, PEER_TTL, PeerRecord};
pub(crate) use propagation_fetch::{
    FetchError, FetchReport, LoggingInboundSink, MAX_WANTS_PER_FETCH,
};
pub(crate) use propagation_nodes::{
    CONFIGURED_NODE_ASK_GAP, NodePurpose, PROPAGATION_NODE_TTL, PropagationNodeRecord,
};
pub(crate) use protocol::MESH_PROTOCOL_VERSION;
pub(crate) use request::{RequestOptions, redact_hashes, short};
pub(crate) use routes::with_progress;

use crate::config::sanitize_display_text;
use anyhow::{Context, Result, bail};
use rns_transport::hash::{AddressHash, Hash};
use sha2::Digest;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Where mesh state that is safe to lose lives.
pub(crate) fn mesh_cache_dir(cache_dir: &Path) -> PathBuf {
    cache_dir.join("mesh")
}

/// Where mesh state the user curates lives.
pub(crate) fn mesh_config_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("mesh")
}

/// RFC 3339 UTC to the second, the timestamp form every human-readable mesh file uses.
/// A time past either end of the calendar renders as that end rather than failing,
/// since some of the times shown were a peer's to choose.
pub(crate) fn rfc3339_utc(time: SystemTime) -> String {
    let (whole_seconds, clamp) = match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(since) => (
            i64::try_from(since.as_secs()).ok(),
            chrono::DateTime::<chrono::Utc>::MAX_UTC,
        ),
        Err(before) => {
            let before = before.duration();
            let secs = before.as_secs() + u64::from(before.subsec_nanos() > 0);
            (
                i64::try_from(secs).ok().map(|secs| -secs),
                chrono::DateTime::<chrono::Utc>::MIN_UTC,
            )
        }
    };
    whole_seconds
        .and_then(|secs| chrono::DateTime::from_timestamp(secs, 0))
        .unwrap_or(clamp)
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

pub(crate) fn parse_rfc3339(text: &str) -> Option<SystemTime> {
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(SystemTime::from)
}

/// How long ago `then` was, in the coarsest unit that fits: `12s ago`, `3m ago`, `2h ago`,
/// `5d ago`. A `then` in the future reads as `0s ago`.
pub(crate) fn age_text(now: SystemTime, then: SystemTime) -> String {
    elapsed_text(now.duration_since(then).unwrap_or_default())
}

/// `age_text` for a span already in hand, as from an `Instant`.
pub(crate) fn elapsed_text(elapsed: Duration) -> String {
    format!("{} ago", span_text(elapsed))
}

/// A span in the coarsest unit that fits: `45s`, `12m`, `1h`, `2d`.
pub(crate) fn span_text(span: Duration) -> String {
    match span.as_secs() {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

/// `0 bytes`, `1 byte`, `512 bytes`, then decimal units: one decimal below ten of a unit
/// (`1.2 KB`), whole above (`16 KB`, `3 MB`), with a `.0` dropped (`2 KB`).
pub(crate) fn human_size(bytes: u64) -> String {
    const UNITS: [(&str, f64); 3] = [("GB", 1e9), ("MB", 1e6), ("KB", 1e3)];
    let size = bytes as f64;
    match UNITS.iter().find(|(_, unit)| size >= *unit) {
        None if bytes == 1 => "1 byte".to_string(),
        None => format!("{bytes} bytes"),
        Some((name, unit)) => {
            let scaled = size / unit;
            let shown = if scaled < 10.0 {
                format!("{scaled:.1}")
            } else {
                format!("{scaled:.0}")
            };
            format!("{} {name}", shown.strip_suffix(".0").unwrap_or(&shown))
        }
    }
}

pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn decode_hex(text: &str) -> Option<Vec<u8>> {
    // `from_str_radix` would take a sign, so the digits are checked first.
    if !text.len().is_multiple_of(2) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

/// Reticulum's destination derivation: the address hash is the truncated SHA-256 of the
/// name hash followed by the identity's address hash.
pub(crate) fn destination_address(
    name_hash: &[u8; request::NAME_HASH_LEN],
    identity: &AddressHash,
) -> AddressHash {
    AddressHash::new_from_hash(&Hash::new(
        Hash::generator()
            .chain_update(name_hash)
            .chain_update(identity.as_slice())
            .finalize()
            .into(),
    ))
}

/// Lower-cased `text` when it is exactly 32 ASCII hex digits. Upstream's hex parser checks
/// byte length only and slices by byte, so it must never see anything this has not passed.
pub(crate) fn canonical_hash(text: &str) -> Option<String> {
    (text.len() == 32 && text.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| text.to_ascii_lowercase())
}

/// Peer or local text as this node may show or send it: terminal escape sequences stripped,
/// every other control character and the line and paragraph separators a space, the
/// invisible formatting characters and variation selectors dropped, trimmed, and cut to
/// `max_chars` characters on a character boundary with no trailing whitespace. Blank text
/// is `None`. Escapes go first so a sequence's own bytes never survive as spaces.
pub(crate) fn display_text(text: &str, max_chars: usize) -> Option<String> {
    let cleaned = display_chars(text);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    let capped = match trimmed.char_indices().nth(max_chars) {
        Some((cut, _)) => &trimmed[..cut],
        None => trimmed,
    };
    Some(capped.trim_end().to_string())
}

/// `display_text` before it trims and cuts, for a caller that cleans the runs of one line
/// apart and trims the line as a whole.
pub(crate) fn display_chars(text: &str) -> String {
    sanitize_display_text(text)
        .chars()
        .map(|c| match c {
            '\u{2028}' | '\u{2029}' => ' ',
            c => c,
        })
        .filter(|c| !announce::is_control_or_invisible(*c) && !announce::is_variation_selector(*c))
        .collect()
}

/// Peer text cut for one terminal line, and whether it was cut: a caller that appends a
/// pointer to the full text does so only on `cut`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CappedText {
    pub(crate) text: String,
    pub(crate) cut: bool,
}

/// Ends the kept part of a cut peer line; the wiki quotes it.
pub(crate) const CUT_MARKER: &str = "...";

/// `text` as `display_text` cleans it, whole when it has at most `budget` characters,
/// otherwise ending on a complete word within the budget followed by `CUT_MARKER`. The marker
/// sits outside the budget, like the pointer a caller appends after it. The whole text
/// is cleaned before it is measured, so a control character or escape cannot push the
/// marker off the line. The cut lands at the last whitespace at or before character
/// `budget`; with no whitespace that early it lands at `budget` itself. Periods ending
/// the kept part give way to the marker, so a cut after a sentence never shows four or
/// more dots. Blank text is `None`.
pub(crate) fn capped_peer_text(text: &str, budget: usize) -> Option<CappedText> {
    let clean = display_text(text, usize::MAX)?;
    let Some((end, next)) = clean.char_indices().nth(budget) else {
        return Some(CappedText {
            text: clean,
            cut: false,
        });
    };
    let through_next = &clean[..end + next.len_utf8()];
    let kept = match through_next.rfind(char::is_whitespace) {
        Some(at) => &through_next[..at],
        None => &clean[..end],
    };
    Some(CappedText {
        text: format!(
            "{}{CUT_MARKER}",
            kept.trim_end().trim_end_matches('.').trim_end()
        ),
        cut: true,
    })
}

/// Writes `bytes` to a fresh temp file beside `path`, syncs it, then renames it into
/// place, so a crash mid-write cannot leave a half-written file for the next load to
/// refuse. The temp name is unique per write and opened `create_new`, so a planted link
/// under a guessable name is never followed; a symlink at `path` itself is refused, since
/// renaming over it would replace the link while a write through it would land wherever
/// it points. The workspace share list lives in the repository, so a clone chooses what
/// is at these names.
pub(crate) fn write_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    write_atomically_with(path, bytes, false)
}

/// `write_atomically` for a file only its owner may read: the temp file is created
/// `0o600` on unix, so the bytes are never readable by others, not even between the
/// write and the rename. Elsewhere the mode is the platform's.
pub(crate) fn write_atomically_owner_only(path: &Path, bytes: &[u8]) -> Result<()> {
    write_atomically_with(path, bytes, true)
}

fn write_atomically_with(path: &Path, bytes: &[u8], owner_only: bool) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create directory '{}'", parent.display()))?;
    }
    refuse_symlink(path)?;
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp = path.with_added_extension(format!("{}-{nanos}.tmp", std::process::id()));
    let mut open = fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        if owner_only {
            open.mode(0o600);
        }
    }
    #[cfg(not(unix))]
    let _ = owner_only;
    let mut file = open
        .open(&tmp)
        .with_context(|| format!("Failed to write '{}'", path.display()))?;
    let flushed = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let written = flushed.and_then(|()| fs::rename(&tmp, path));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written.with_context(|| format!("Failed to write '{}'", path.display()))
}

/// Mesh state is written only to regular files: a symlink at `path` is refused rather
/// than replaced or written through. A missing file passes.
pub(crate) fn refuse_symlink(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => bail!(
            "'{}' is a symlink; mesh state is written only to regular files. Replace the link with the file it points to and try again.",
            path.display()
        ),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => {
            Err(err).with_context(|| format!("Failed to read metadata of '{}'", path.display()))
        }
    }
}

/// `dunce::canonicalize`, with the `\\?\` prefix that dunce keeps on a Windows path
/// longer than MAX_PATH dropped as well. A share root and a file deep beneath it must
/// resolve to the same spelling or no prefix check between them can hold, and the
/// standard library re-applies the prefix itself whenever a path needs it, so nothing
/// below is lost. The prefix is kept whenever dunce would keep it for another reason:
/// a reserved device name or a name the legacy form would trim. One edge stays closed:
/// a single name of 254 or 255 characters is too long for the probe below on its own,
/// so a path holding one keeps the prefix and fails the root check as before.
pub(crate) fn canonicalize(path: &Path) -> std::io::Result<PathBuf> {
    let resolved = dunce::canonicalize(path)?;
    #[cfg(windows)]
    let resolved = without_verbatim_disk(resolved);
    Ok(resolved)
}

#[cfg(windows)]
fn without_verbatim_disk(path: PathBuf) -> PathBuf {
    use std::path::{Component, Prefix};

    let mut components = path.components();
    if !matches!(
        components.next(),
        Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::VerbatimDisk(_))
    ) {
        return path;
    }
    // dunce's per-name rules are reused by asking it about each name alone, where length
    // cannot be the reason it keeps the prefix.
    let names_are_plain = components.all(|component| match component {
        Component::RootDir => true,
        Component::Normal(name) => !dunce::simplified(&Path::new(r"\\?\C:\").join(name))
            .as_os_str()
            .as_encoded_bytes()
            .starts_with(br"\\?\"),
        _ => false,
    });
    if !names_are_plain {
        return path;
    }
    let plain = path
        .to_str()
        .and_then(|text| text.strip_prefix(r"\\?\"))
        .map(PathBuf::from);
    plain.unwrap_or(path)
}

#[cfg(test)]
pub(crate) mod test_support {
    /// A file size that needs a multi-segment Resource: half a MiB past the size the
    /// library sends as one segment.
    pub(crate) const MULTI_SEGMENT_BYTES: usize =
        rns_transport::resource::MAX_EFFICIENT_SIZE + 512 * 1024;

    #[cfg(unix)]
    use super::announce::AnnounceAppData;
    #[cfg(unix)]
    use super::hex_lower;
    #[cfg(unix)]
    use super::message::{PeerBody, from_request_body, is_farewell, received_reply};
    #[cfg(unix)]
    pub(crate) use super::node::LAN_SILENT_NOTE;
    use super::node::MeshPaths;
    #[cfg(all(test, unix))]
    pub(crate) use super::node::RecordingEnvoy;
    #[cfg(unix)]
    use super::node::arm_destination_caps;
    #[cfg(unix)]
    use super::node::{MeshRuntime, MeshSlot, NodeOptions};
    #[cfg(unix)]
    pub(crate) use super::peers::{FarewellTime, LeftMark};
    #[cfg(unix)]
    pub(crate) use super::peers::{PEER_TTL, PeerSighting};
    pub(crate) use super::propagation::PropagationNode;
    #[cfg(unix)]
    use super::propagation::pn_announce_app_data;
    #[cfg(all(test, unix))]
    pub(crate) use super::propagation::pn_announce_app_data as propagation_announce_app_data;
    #[cfg(all(test, unix))]
    pub(crate) use super::propagation::test_support::FakeNode as StoringPropagationNode;
    pub(crate) use super::propagation_fetch::{Delivery, InboundMessage, InboundSink};
    #[cfg(unix)]
    use super::propagation_fetch::{FETCH_TRANSFER_LIMIT_KB, GET_PATH};
    pub(crate) use super::protocol::Compatibility;
    #[cfg(all(test, unix))]
    pub(crate) use super::request::network::{
        NodePair, Script as ResponderScript, access_body, fetch_body, hook_sink_for,
        installed_slot, share_docs_from_a, short_options, trusting_b, wire_field, wire_status,
    };
    #[cfg(unix)]
    pub(crate) use super::request::{ACCESS_PATH, FETCH_PATH, LIST_PATH};
    #[cfg(unix)]
    use super::request::{
        Admission, Dispatcher, HANDLER_TIMEOUT, InboundRequest, KNOWN_PATHS, LibraryHandler,
        LoggingKnockSink, RequestHandler,
    };
    pub(crate) use super::request::{
        AdmittedRequest, Handler, MESSAGE_PATH, NAME_HASH_LEN, OriginName, PathHash, RefusalCode,
        Reply, RequestId,
    };
    #[cfg(unix)]
    use super::session_destination_name;
    use super::snapshot::{BriefState, MeshSnapshot, TurnState};
    #[cfg(unix)]
    use super::trust::TrustOptions;
    use super::trust::TrustStore;
    use super::{mesh_config_dir, rfc3339_utc};
    use crate::config::MeshConfig;
    #[cfg(unix)]
    use crate::config::Session;
    use crate::config::mesh_config::{MeshBrief, MeshInterface};
    use crate::config::todo::TodoList;

    #[cfg(unix)]
    use async_trait::async_trait;
    #[cfg(unix)]
    use parking_lot::Mutex;
    #[cfg(unix)]
    use rmpv::Value;
    #[cfg(unix)]
    use rns_transport::destination::link::LinkId;
    #[cfg(unix)]
    use rns_transport::destination::request::RequestAllow;
    #[cfg(unix)]
    use rns_transport::destination::{DestinationDesc, DestinationName, SingleInputDestination};
    #[cfg(unix)]
    use rns_transport::hash::AddressHash;
    #[cfg(unix)]
    use rns_transport::identity::{Identity, PrivateIdentity as TransportIdentity};
    #[cfg(unix)]
    use rns_transport::iface::tcp_client::TcpClient;
    #[cfg(unix)]
    use rns_transport::iface::tcp_server::TcpServer;
    #[cfg(unix)]
    use rns_transport::rand_core::OsRng;
    #[cfg(unix)]
    use rns_transport::transport::{AnnounceEvent, Transport, TransportConfig};
    #[cfg(unix)]
    use std::collections::VecDeque;
    #[cfg(unix)]
    use std::net::SocketAddr;
    use std::path::{Path, PathBuf};
    #[cfg(unix)]
    use std::sync::Arc;
    #[cfg(unix)]
    use std::sync::atomic::AtomicU16;
    #[cfg(unix)]
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;
    use std::time::{SystemTime, UNIX_EPOCH};
    use std::{env, fs};
    #[cfg(unix)]
    use tokio::io::AsyncReadExt;
    #[cfg(unix)]
    use tokio::net::{TcpListener, TcpSocket};
    #[cfg(unix)]
    use tokio::sync::broadcast;
    #[cfg(unix)]
    use tokio::task::{JoinHandle, JoinSet};
    #[cfg(unix)]
    use tokio::time::{sleep, timeout};

    /// How often `wait_until` polls.
    #[cfg(unix)]
    pub(crate) const POLL: Duration = Duration::from_millis(100);
    /// Ceiling on any one wait in a loopback network test.
    #[cfg(unix)]
    pub(crate) const INTEROP_TIMEOUT: Duration = Duration::from_secs(15);
    /// Reticulum's original 500-byte MTU. TCP interfaces default to `TcpClient::DEFAULT_MTU`
    /// (262144), which makes every card-sized frame a single packet; the legacy MTU puts the
    /// packet/resource boundary (link MDU 431) where small test payloads can reach it, and
    /// is what constrained interfaces still negotiate.
    #[cfg(unix)]
    pub(crate) const LEGACY_LINK_MTU: usize = 500;

    pub(crate) struct TempDir {
        pub(crate) path: PathBuf,
    }

    impl TempDir {
        pub(crate) fn new(tag: &str) -> Self {
            // Wall-clock nanos alone are not unique across parallel tests; a
            // process-wide counter makes every name distinct within a process,
            // and the pid across processes, since nextest runs each test in its
            // own and macOS clocks only resolve to the microsecond.
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = env::temp_dir().join(format!("coyote-mesh-{tag}-{nanos}-{pid}-{seq}"));
            fs::create_dir_all(&path).unwrap();
            // The temp root is handed out resolved, since what the code under test hands
            // back is resolved too: macOS reaches /var through a link and Windows may name
            // the profile by its short form, and a fixture joined on the raw root would
            // never equal either. It goes through the same helper production uses, so a
            // temp root deeper than MAX_PATH is spelled the same way on both sides too.
            let path = super::canonicalize(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    /// The names in `path`'s directory, sorted, so a test can pin that an atomic write
    /// left nothing beside the file it replaced.
    pub(crate) fn siblings_of(path: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// A TCP listener that accepts every connection and holds it open until the peer hangs
    /// up, which is all a `TcpClient` needs to report itself connected. The counter is the
    /// number of accepted streams the peer has closed. Unix-only with everything below it:
    /// the loopback fixtures and the pty harness have only been run on unix so far, and
    /// lifting that gate is future work.
    #[cfg(unix)]
    pub(crate) async fn loopback_relay() -> (SocketAddr, JoinHandle<()>, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (handle, closed) = serve_as_sink(listener).await;
        (addr, handle, closed)
    }

    /// Serves `listener` the way `loopback_relay` does: every connection is accepted and
    /// drained until the peer hangs up, and the counter is the number of streams closed.
    #[cfg(unix)]
    pub(crate) async fn serve_as_sink(listener: TcpListener) -> (JoinHandle<()>, Arc<AtomicUsize>) {
        let closed = Arc::new(AtomicUsize::new(0));
        let counter = closed.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let counter = counter.clone();
                tokio::spawn(async move {
                    let mut sink = [0u8; 1024];
                    while matches!(stream.read(&mut sink).await, Ok(n) if n > 0) {}
                    counter.fetch_add(1, Ordering::SeqCst);
                });
            }
        });
        (handle, closed)
    }

    /// Serves `listener` like `serve_as_sink`, except that aborting the handle closes
    /// every accepted stream along with the listener, the way a daemon that exits takes
    /// its sockets with it: the stand-in for an rnsd whose going away the attached
    /// shared-instance client has to notice.
    #[cfg(unix)]
    pub(crate) async fn serve_as_daemon(listener: TcpListener) -> JoinHandle<()> {
        tokio::spawn(async move {
            let mut streams = JoinSet::new();
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                streams.spawn(async move {
                    let mut sink = [0u8; 1024];
                    while matches!(stream.read(&mut sink).await, Ok(n) if n > 0) {}
                });
            }
        })
    }

    /// A loopback port that refuses connections until the test calls `.listen(backlog)`
    /// on the returned socket, which turns it into the same byte sink `loopback_relay`
    /// is once handed to `serve_as_sink`. A bound socket that is not listening accepts
    /// nothing, though not the same way everywhere: Linux refuses the dial, macOS leaves
    /// it to time out. `TcpListener::bind` would listen at once.
    #[cfg(unix)]
    pub(crate) async fn held_port() -> (u16, TcpSocket) {
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        (socket.local_addr().unwrap().port(), socket)
    }

    /// A Reticulum transport node in-process: a `TcpServer` on a transport with transport
    /// mode on. Two `MeshRuntime`s that both join it hear each other's announces through
    /// its rebroadcasts and link to each other through it, so neither side is a stub.
    #[cfg(unix)]
    pub(crate) struct TransportRelay {
        transport: Arc<Transport>,
        iface: AddressHash,
        pub(crate) port: u16,
    }

    #[cfg(unix)]
    impl TransportRelay {
        pub(crate) async fn start() -> Self {
            Self::start_on(closed_port().await).await
        }

        /// Listens on `port`. The upstream server retries a failed bind every 5 s
        /// without a word, so the first bind is watched here rather than letting a held
        /// port hang the test: while the port is still being released (a restart-shaped
        /// test reusing it, or a parallel test's ephemeral grab) the bind is retried a
        /// bounded number of times; any other failure panics. Rebroadcasts every
        /// announce a few times, ~5 s apart, so a node that joins after the other one
        /// announced still hears it.
        pub(crate) async fn start_on(port: u16) -> Self {
            Self::start_on_with_retries(port, 4).await
        }

        /// `start_on` with a subscription to the relay's announces taken before it
        /// listens: a node whose client is redialing the port announces as soon as the
        /// bind answers, which can be before `start_on` has returned.
        pub(crate) async fn start_on_subscribed(
            port: u16,
        ) -> (Self, broadcast::Receiver<AnnounceEvent>) {
            Self::start_on_with_retries_subscribed(port, 4).await
        }

        /// How many times the first bind is retried while the port reads as in use.
        const BIND_RETRIES: usize = 10;
        /// The pause between two of those attempts.
        const BIND_RETRY_PAUSE: Duration = Duration::from_millis(200);

        /// `start_on` rebroadcasting each announce once plus `retries` more times. With
        /// no retries a node that joins later hears nothing it did not ask for, and
        /// learns an earlier announce only from the relay's answer to its own path
        /// request.
        pub(crate) async fn start_on_with_retries(port: u16, retries: u8) -> Self {
            Self::start_on_with_retries_subscribed(port, retries)
                .await
                .0
        }

        async fn start_on_with_retries_subscribed(
            port: u16,
            retries: u8,
        ) -> (Self, broadcast::Receiver<AnnounceEvent>) {
            let mut config =
                TransportConfig::new("relay", &TransportIdentity::new_from_rand(OsRng), false);
            config.set_transport_enabled(true);
            config.set_announce_retry_limit(retries);
            let transport = Arc::new(Transport::new(config));
            let announces = transport.recv_announces().await;
            let mut attempt = 1;
            let (iface, status) = loop {
                let (tcp, first_bind) =
                    TcpServer::new(format!("127.0.0.1:{port}"), transport.iface_manager())
                        .with_client_mtu(TcpServer::DEFAULT_CLIENT_MTU)
                        .with_startup_result();
                let status = tcp.runtime_status_handle();
                let iface = transport
                    .iface_manager()
                    .lock()
                    .await
                    .spawn(tcp, TcpServer::spawn);
                match first_bind.await.expect("the relay reports its first bind") {
                    Ok(()) => break (iface, status),
                    // The server reports the bind error as its Display text, not as an
                    // `io::Error`, so the kind is read off the OS message.
                    Err(err) if err.contains("Address already in use") => {
                        // Stop the half-spawned server before giving up as well as before
                        // retrying: left alive it keeps re-binding every few seconds and
                        // would grab the port the moment its holder lets go.
                        let _ =
                            timeout(Duration::from_secs(5), transport.stop_interface(iface)).await;
                        assert!(
                            attempt <= Self::BIND_RETRIES,
                            "the relay's first bind of 127.0.0.1:{port} failed after {attempt} attempts: {err}"
                        );
                        attempt += 1;
                        sleep(Self::BIND_RETRY_PAUSE).await;
                    }
                    Err(err) => {
                        panic!("the relay's first bind of 127.0.0.1:{port} failed: {err}")
                    }
                }
            };
            wait_until("the relay to listen", || {
                status.to_json()["listener_state"].as_str() == Some("listening")
            })
            .await;
            (
                Self {
                    transport,
                    iface,
                    port,
                },
                announces,
            )
        }

        /// A subscription to the announces the relay hears, taken before the event a
        /// test waits for so none is missed.
        pub(crate) async fn announces(&self) -> broadcast::Receiver<AnnounceEvent> {
            self.transport.recv_announces().await
        }

        /// Consumes `announces` until the relay has heard one for `destination`. From
        /// then on the relay's path table points at the interface that announce came
        /// in on, which matters after a node restarts: until its start announce lands,
        /// the relay still forwards towards its dead link.
        pub(crate) async fn heard_from(
            announces: &mut broadcast::Receiver<AnnounceEvent>,
            destination: &str,
        ) {
            Self::heard_from_each(announces, &[destination]).await;
        }

        /// `heard_from` for several destinations in whichever order their announces
        /// arrive: nodes whose clients redial a restarted relay together announce
        /// within the same millisecond, and an announce consumed while waiting for
        /// another node is not heard again.
        pub(crate) async fn heard_from_each(
            announces: &mut broadcast::Receiver<AnnounceEvent>,
            destinations: &[&str],
        ) {
            let mut pending = destinations
                .iter()
                .map(|destination| {
                    (
                        *destination,
                        AddressHash::new_from_hex_string(destination).unwrap(),
                    )
                })
                .collect::<Vec<_>>();
            let deadline = tokio::time::Instant::now() + INTEROP_TIMEOUT;
            while let Some((destination, _)) = pending.first() {
                let event = tokio::time::timeout_at(deadline, announces.recv())
                    .await
                    .unwrap_or_else(|_| panic!("the relay must hear {destination}'s announce"))
                    .unwrap();
                let heard = event.destination.lock().await.desc.address_hash;
                pending.retain(|(_, hash)| *hash != heard);
            }
        }

        pub(crate) async fn stop(self) {
            let _ = timeout(
                Duration::from_secs(5),
                self.transport.stop_interface(self.iface),
            )
            .await;
        }
    }

    /// How long two nodes on a `TransportRelay` get to file each other.
    #[cfg(unix)]
    pub(crate) const PEER_FILING_TIMEOUT: Duration = Duration::from_secs(30);
    /// How often the asker re-requests the answerer's path while waiting to file it.
    #[cfg(unix)]
    const PATH_REQUEST_INTERVAL: Duration = Duration::from_secs(5);
    /// How long a wait on a node reaching a peer gets in all: the filing, then a
    /// background card fetch that can run a full request timeout, a sized link retry and
    /// a wait for a fetch permit.
    #[cfg(unix)]
    const REACHABLE_TIMEOUT: Duration = PEER_FILING_TIMEOUT
        .saturating_add(crate::mesh::request::DEFAULT_REQUEST_TIMEOUT)
        .saturating_add(crate::mesh::request::DEFAULT_LINK_TIMEOUT.saturating_mul(2));

    /// The polls of a wait on a node reaching `peer`, which ends once the peer is
    /// linkable with no background card fetch to it on two polls in a row, so a fetch
    /// spawned just after the announce that filed the row is seen first. Not linkable
    /// within `PEER_FILING_TIMEOUT`, or not settled within `REACHABLE_TIMEOUT`, fails
    /// the test naming the part that did not settle.
    #[cfg(unix)]
    struct ReachableWait<'a> {
        peer: &'a str,
        started: tokio::time::Instant,
        ever_linkable: bool,
        clear_polls: u8,
    }

    #[cfg(unix)]
    impl<'a> ReachableWait<'a> {
        fn new(peer: &'a str) -> Self {
            Self {
                peer,
                started: tokio::time::Instant::now(),
                ever_linkable: false,
                clear_polls: 0,
            }
        }

        /// Notes one poll; whether the wait is over.
        fn settled(&mut self, linkable: bool, fetching: bool) -> bool {
            self.ever_linkable |= linkable;
            self.clear_polls = if linkable && !fetching {
                self.clear_polls + 1
            } else {
                0
            };
            if self.clear_polls >= 2 {
                return true;
            }
            let waited = self.started.elapsed();
            let peer = self.peer;
            assert!(
                self.ever_linkable || waited < PEER_FILING_TIMEOUT,
                "timed out waiting for {peer} to be filed with a path and its last link not failed"
            );
            assert!(
                waited < REACHABLE_TIMEOUT,
                "{peer} was filed, but {} within {REACHABLE_TIMEOUT:?}",
                if linkable {
                    "a background card fetch to it did not drain"
                } else {
                    "its link failed again and did not recover"
                }
            );
            false
        }
    }

    /// A `/status` round trip from the node in `asker` to the node in `answerer` over
    /// whatever relay joins them, each trusting the other's destination the way
    /// `.mesh trust` does. Panics with the step that did not happen.
    #[cfg(unix)]
    pub(crate) async fn status_round_trip(
        asker: &Arc<MeshSlot>,
        answerer: &Arc<MeshSlot>,
    ) -> super::card::StatusCard {
        let asking = asker.get().expect("the asking slot holds a node");
        let answering = answerer.get().expect("the answering slot holds a node");
        wait_for_peer(&asking, &answering.current_destination_hash()).await;
        wait_for_peer(&answering, &asking.current_destination_hash()).await;
        asking
            .trust()
            .trust_destination(
                asker.as_ref(),
                &answering.current_destination_hash(),
                TrustOptions::default(),
                SystemTime::now(),
            )
            .expect("the asker trusts the answerer");
        answering
            .trust()
            .trust_destination(
                answerer.as_ref(),
                &asking.current_destination_hash(),
                TrustOptions::default(),
                SystemTime::now(),
            )
            .expect("the answerer trusts the asker");
        // Either grant may have started a background card fetch, whose pending link the
        // request below would otherwise be handed.
        wait_for_peer(&asking, &answering.current_destination_hash()).await;
        let desc = asking
            .resolve_destination(&answering.current_destination_hash())
            .await
            .expect("the answerer's destination resolves from its announce");
        asking
            .request_status(crate::mesh::message::Route::unasked(desc))
            .await
            .unwrap_or_else(|err| panic!("the status request failed: {err:?}"))
    }

    /// Waits for `runtime` to file `destination` with a path to it and its last link not
    /// failed, while `fetch_running` sees no spawned card fetch to it and no queued grant
    /// on the node. An announce the relay heard before this node joined is not replayed
    /// on its own; the relay answers a path request with the announce it cached, so one
    /// goes out every `PATH_REQUEST_INTERVAL`. A request made while a fetch runs is
    /// handed the fetch's pending link, so it would share that link's fate.
    #[cfg(unix)]
    pub(crate) async fn wait_for_peer(runtime: &MeshRuntime, destination: &str) {
        let peers = runtime.peers();
        let hash = AddressHash::new_from_hex_string(destination).unwrap();
        let transport = runtime
            .transport_handle()
            .await
            .expect("the node is running");
        let mut wait = ReachableWait::new(destination);
        let mut next_request = tokio::time::Instant::now();
        loop {
            let linkable = peers.get(destination).is_some()
                && transport.has_path(&hash).await
                && !runtime.link_failed(destination);
            if wait.settled(linkable, runtime.card_cadence().fetch_running(destination)) {
                return;
            }
            if !linkable && tokio::time::Instant::now() >= next_request {
                transport.request_path(&hash, None, None).await;
                next_request = tokio::time::Instant::now() + PATH_REQUEST_INTERVAL;
            }
            sleep(POLL).await;
        }
    }

    /// A relay with nodes A and B on it where A has filed B but B holds nothing of A:
    /// no peer table row and no identity in its transport. Both meet first, then B is
    /// stopped, its `peers.json` deleted and B restarted, so the relay's single
    /// rebroadcast of A's start announce cannot reach the new B. The restarted B's start
    /// announce can go out before its client has dialed the relay, so the relay asks for
    /// B's path until it hears B on the new link. Returns the relay, A and B.
    #[cfg(unix)]
    pub(crate) async fn pair_where_b_has_not_heard_a(
        tag: &str,
    ) -> (TransportRelay, StartedRuntime, StartedRuntime) {
        let relay = TransportRelay::start_on_with_retries(closed_port().await, 0).await;
        let a = started_runtime_on(&format!("{tag}-a"), relay.port).await;
        let mut b = started_runtime_on(&format!("{tag}-b"), relay.port).await;
        let to_a = a.runtime.current_destination_hash();
        let to_b = b.runtime.current_destination_hash();
        wait_for_peer(&a.runtime, &to_b).await;
        wait_for_peer(&b.runtime, &to_a).await;

        let mut relay_announces = relay.announces().await;
        let slot_b = Arc::new(MeshSlot::default());
        slot_b.install(b.runtime.clone()).unwrap();
        assert!(slot_b.stop().await.unwrap());
        std::fs::remove_file(
            super::mesh_cache_dir(&mesh_paths(&b.tmp).cache_dir).join("peers.json"),
        )
        .expect("B's stop wrote its peer table");
        b.restart_on(relay.port).await;
        let hash_b = AddressHash::new_from_hex_string(&to_b).unwrap();
        let deadline = tokio::time::Instant::now() + PEER_FILING_TIMEOUT;
        loop {
            let heard = tokio::time::timeout(PATH_REQUEST_INTERVAL, async {
                loop {
                    let event = match relay_announces.recv().await {
                        Ok(event) => event,
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => {
                            panic!("the relay's announce channel closed before it heard B")
                        }
                    };
                    if event.destination.lock().await.desc.address_hash == hash_b {
                        return;
                    }
                }
            });
            if heard.await.is_ok() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the relay never heard the restarted B ({to_b})"
            );
            relay.transport.request_path(&hash_b, None, None).await;
        }
        // B's first contact is answered from the relay's path to A, which B cannot see.
        // The relay learnt that path when B first filed A; asking for it here could teach
        // the restarted B about A and void the checks below.
        let hash_a = AddressHash::new_from_hex_string(&to_a).unwrap();
        assert!(
            relay.transport.has_path(&hash_a).await,
            "the relay holds no path to A ({to_a})"
        );

        assert!(b.runtime.peers().get(&to_a).is_none(), "B has no row for A");
        assert!(
            !b.knows_identity_of(&to_a).await,
            "B's transport holds nothing of A"
        );
        (relay, a, b)
    }

    /// Awaits `call`, a command on `runtime` that asks the mesh for the unheard
    /// `destination` and then links to it, while polling the peer table every `POLL`.
    /// Asserts the answer was filed within the bound of a command that only asks, the
    /// whole call ended within the ask plus a first contact's link and its one retry
    /// over `link_timeout`, and the row is still filed after it.
    #[cfg(unix)]
    pub(crate) async fn asks_then_links<T>(
        runtime: &MeshRuntime,
        destination: &str,
        link_timeout: Duration,
        what: &str,
        call: impl std::future::Future<Output = T>,
    ) -> T {
        let started = tokio::time::Instant::now();
        tokio::pin!(call);
        let mut filed = None;
        let out = loop {
            tokio::select! {
                out = &mut call => break out,
                () = sleep(POLL), if filed.is_none() => {
                    if runtime.peers().get(destination).is_some() {
                        filed = Some(started.elapsed());
                    }
                }
            }
        };
        let took = started.elapsed();
        let filed_at_the_end = runtime.peers().get(destination).is_some();
        // A row filed after the last poll counts as filed when the call ended.
        let filed = filed.or(filed_at_the_end.then_some(took));
        let ask_bound = super::PATH_REQUEST_TIMEOUT + Duration::from_secs(3);
        assert!(
            filed.is_some_and(|filed| filed < ask_bound),
            "{what}: B filed A within {ask_bound:?} of asking: {filed:?}"
        );
        let whole = ask_then_link_bound(link_timeout);
        assert!(took < whole, "{what}: {took:?}, bound {whole:?}");
        assert!(filed_at_the_end, "{what}: B filed A from the path response");
        out
    }

    /// The longest a command that asks for an unheard session and then links to it
    /// should take: the path request, the second an answer gets to be filed
    /// (`PATH_RESPONSE_FILING_GRACE` in message.rs, private there), the link, one
    /// first-contact retry at its cap, and a request round trip on a slow runner.
    #[cfg(unix)]
    fn ask_then_link_bound(link_timeout: Duration) -> Duration {
        let filing_grace = Duration::from_secs(1);
        // A first hop as slow as twice the link timeout sizes the retry at its cap.
        let retry = super::routes::retry_link_timeout(Some(link_timeout * 2), 1, link_timeout);
        let round_trip = Duration::from_secs(3);
        super::PATH_REQUEST_TIMEOUT + filing_grace + link_timeout + retry + round_trip
    }

    /// A runtime that has filed and trusts a `PeerStub` whose trust list names nobody, so
    /// a link to the stub comes up and every request on it draws the silence a Coyote
    /// gives an identity it does not know. The slot holds the runtime, as a trust grant
    /// needs a live node. Returns once the node can link to the stub, so whatever the
    /// grant started has settled before a test's first request.
    #[cfg(unix)]
    pub(crate) async fn beside_a_stub_that_does_not_know_it(
        tag: &str,
    ) -> (PeerStub, StartedRuntime, Arc<MeshSlot>) {
        let stub = PeerStub::listen(&format!("{tag}-stub"), TcpServer::DEFAULT_CLIENT_MTU).await;
        let started = started_runtime_on(tag, stub.port()).await;
        let slot = Arc::new(MeshSlot::default());
        slot.install(started.runtime.clone()).unwrap();
        stub.announce(Some("Stub")).await;
        let to = stub.destination_hex();
        stub.wait_to_be_filed(&started.runtime.peers(), &to).await;
        started
            .runtime
            .trust()
            .trust_destination(
                slot.as_ref(),
                &to,
                TrustOptions::default(),
                SystemTime::now(),
            )
            .expect("the node trusts the stub");
        stub.wait_until_reachable(&started.runtime).await;
        (stub, started, slot)
    }

    pub(crate) fn private_config(port: u16) -> MeshConfig {
        MeshConfig {
            interfaces: vec![MeshInterface::Private {
                host: "127.0.0.1".to_string(),
                port,
            }],
            ..MeshConfig::default()
        }
    }

    /// A trust list in the file's own format, so a test starts from any state without the
    /// mutators, which need a live peer table to prove a destination's identity.
    #[derive(Default)]
    pub(crate) struct TrustList {
        identities: Vec<(String, bool)>,
        destinations: Vec<(String, String)>,
        denied: Vec<String>,
        blocked: Vec<String>,
    }

    impl TrustList {
        pub(crate) fn identity(mut self, hash: &str, all_destinations: bool) -> Self {
            self.identities.push((hash.to_string(), all_destinations));
            self
        }

        /// A destination bound to `identity`, which gets the identity record the file
        /// requires (without `all_destinations`) if it has none yet.
        pub(crate) fn destination(mut self, hash: &str, identity: &str) -> Self {
            if !self.identities.iter().any(|(known, _)| known == identity) {
                self.identities.push((identity.to_string(), false));
            }
            self.destinations
                .push((hash.to_string(), identity.to_string()));
            self
        }

        pub(crate) fn deny(mut self, hash: &str) -> Self {
            self.denied.push(hash.to_string());
            self
        }

        pub(crate) fn block(mut self, hash: &str) -> Self {
            self.blocked.push(hash.to_string());
            self
        }

        /// Writes the list as `trust.yaml` under `config_dir`, where a node started with
        /// that config dir reads it.
        pub(crate) fn write(&self, config_dir: &Path) {
            let ts = rfc3339_utc(UNIX_EPOCH + Duration::from_secs(1_790_000_000));
            let mut text = format!("version: {}\n", super::trust::TRUST_FILE_VERSION);
            if !self.identities.is_empty() {
                text.push_str("identities:\n");
                for (hash, all_destinations) in &self.identities {
                    text.push_str(&format!(
                        "  {hash}:\n    added_at: {ts}\n    last_seen_at: {ts}\n    label: null\n    note: null\n    all_destinations: {all_destinations}\n"
                    ));
                }
            }
            if !self.destinations.is_empty() {
                text.push_str("destinations:\n");
                for (hash, identity) in &self.destinations {
                    text.push_str(&format!(
                        "  {hash}:\n    identity: {identity}\n    added_at: {ts}\n    last_seen_at: {ts}\n    label: null\n    note: null\n"
                    ));
                }
            }
            for (section, hashes) in [
                ("denied_destinations", &self.denied),
                ("blocked_identities", &self.blocked),
            ] {
                if !hashes.is_empty() {
                    text.push_str(&format!("{section}:\n"));
                    for hash in hashes {
                        text.push_str(&format!("  {hash}:\n    added_at: {ts}\n    note: null\n"));
                    }
                }
            }
            let path = mesh_config_dir(config_dir).join("trust.yaml");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
        }

        pub(crate) fn open(&self, tag: &str) -> (std::sync::Arc<TrustStore>, TempDir) {
            let tmp = TempDir::new(tag);
            self.write(&tmp.path);
            (
                std::sync::Arc::new(TrustStore::open(&tmp.path).unwrap()),
                tmp,
            )
        }
    }

    /// The ports `closed_port` hands out.
    #[cfg(unix)]
    const CLOSED_PORT_POOL: std::ops::Range<u16> = 20_000..30_000;

    /// A loopback port nothing listens on, never handed out twice in one process. The
    /// pool sits below the default ephemeral ranges (Linux 32768-60999, macOS
    /// 49152-65535), so a later `bind` to port 0 anywhere in the process cannot be given
    /// a port a test holds back to bind itself later. The walk through the pool starts at
    /// a multiplicative hash of the process id spread over the whole pool, so test
    /// processes running side by side on one host draw from different stretches of it.
    /// A port something else has bound right now is passed over.
    #[cfg(unix)]
    pub(crate) async fn closed_port() -> u16 {
        static DRAWN: AtomicU16 = AtomicU16::new(0);
        let start = pool_start(std::process::id());
        loop {
            let drawn = draw(&DRAWN);
            let port = pool_port(start, drawn);
            if let Ok(probe) = TcpListener::bind(("127.0.0.1", port)).await {
                drop(probe);
                return port;
            }
        }
    }

    #[cfg(unix)]
    const fn pool_span() -> u16 {
        CLOSED_PORT_POOL.end - CLOSED_PORT_POOL.start
    }

    /// Takes the next draw from `drawn` and returns the value before it; the counter
    /// stops at the pool's span instead of wrapping, and a draw past it panics.
    #[cfg(unix)]
    fn draw(drawn: &AtomicU16) -> u16 {
        let mut current = drawn.load(Ordering::Relaxed);
        loop {
            assert!(
                current < pool_span(),
                "every port in {CLOSED_PORT_POOL:?} was handed out"
            );
            match drawn.compare_exchange_weak(
                current,
                current + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(previous) => return previous,
                Err(actual) => current = actual,
            }
        }
    }

    /// The port `drawn` steps past `start` into the pool, wrapping at its end.
    #[cfg(unix)]
    fn pool_port(start: u16, drawn: u16) -> u16 {
        let step = (u32::from(start) + u32::from(drawn)) % u32::from(pool_span());
        CLOSED_PORT_POOL.start + u16::try_from(step).unwrap()
    }

    /// Where a process with id `pid` starts its walk through the pool: Fibonacci hashing
    /// scatters neighbouring ids across the whole span.
    #[cfg(unix)]
    fn pool_start(pid: u32) -> u16 {
        let scaled = (u64::from(pid.wrapping_mul(0x9E37_79B9)) * u64::from(pool_span())) >> 32;
        u16::try_from(scaled).unwrap()
    }

    #[cfg(all(test, unix))]
    mod tests {
        use super::*;

        /// Every start and draw a `u16` can hold lands in the pool without overflowing.
        #[test]
        fn pool_port_stays_in_the_pool_and_wraps_at_its_end() {
            let span = pool_span();
            assert_eq!(pool_port(0, 0), CLOSED_PORT_POOL.start);
            assert_eq!(pool_port(span - 1, 0), CLOSED_PORT_POOL.end - 1);
            assert_eq!(pool_port(span - 1, 1), CLOSED_PORT_POOL.start);
            assert!(CLOSED_PORT_POOL.contains(&pool_port(u16::MAX, u16::MAX)));
            for start in [0, 1, span / 2, span - 1, span, u16::MAX] {
                for drawn in [0, 1, span - 1, span, u16::MAX] {
                    assert!(CLOSED_PORT_POOL.contains(&pool_port(start, drawn)));
                }
            }
        }

        /// The counter hands out each draw below the span once and stops at the span.
        #[test]
        fn draw_counts_up_to_the_span_and_stops_there() {
            let drawn = AtomicU16::new(pool_span() - 1);
            assert_eq!(draw(&drawn), pool_span() - 1);
            assert_eq!(drawn.load(Ordering::Relaxed), pool_span());
            let past = std::panic::catch_unwind(|| draw(&drawn));
            assert!(past.is_err(), "a draw past the span panics");
            assert_eq!(drawn.load(Ordering::Relaxed), pool_span());
        }

        /// Neighbouring process ids start in both halves of the pool, never past its end.
        #[test]
        fn pool_start_spreads_process_ids_over_the_whole_pool() {
            let span = pool_span();
            for pid in [0, 1, u32::MAX] {
                assert!(pool_start(pid) < span, "pid {pid}");
            }
            let starts: Vec<u16> = (0..1000).map(pool_start).collect();
            assert!(starts.iter().all(|&start| start < span));
            assert!(starts.iter().any(|&start| start < span / 2));
            assert!(starts.iter().any(|&start| start >= span / 2));
        }

        /// Successive draws in one process are all in the pool and never repeat.
        #[tokio::test]
        async fn closed_port_hands_out_distinct_ports_from_the_pool() {
            let mut ports = Vec::new();
            for _ in 0..50 {
                ports.push(closed_port().await);
            }
            assert!(ports.iter().all(|port| CLOSED_PORT_POOL.contains(port)));
            ports.sort_unstable();
            ports.dedup();
            assert_eq!(ports.len(), 50);
        }
    }

    #[cfg(unix)]
    pub(crate) async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + INTEROP_TIMEOUT;
        while !condition() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            sleep(POLL).await;
        }
    }

    /// Drops `runtime`'s path to `destination_hex` while its transport keeps the
    /// description, as an expired route leaves a held peer. Whether there was a path.
    #[cfg(unix)]
    pub(crate) async fn expire_path(runtime: &MeshRuntime, destination_hex: &str) -> bool {
        let hash = AddressHash::new_from_hex_string(destination_hex).unwrap();
        runtime
            .transport_handle()
            .await
            .unwrap()
            .expire_path(&hash)
            .await
    }

    /// Reticulum ingress control on an interface younger than two hours holds every
    /// announce for an unknown destination for 360 s once announces arrive faster than
    /// 3.5 a second. The relay echoes a node's start announce back at it, so a fresh peer's
    /// announce landing in that burst would be held past every wait in the suites.
    #[cfg(unix)]
    pub(crate) async fn disable_ingress_control(runtime: &MeshRuntime) {
        let transport = runtime
            .transport_handle()
            .await
            .expect("the node just started");
        let manager = transport.iface_manager();
        let mut manager = manager.lock().await;
        for iface in manager.interface_hashes() {
            let mut config = manager.shared_config(&iface).cloned().unwrap_or_default();
            config.ingress_control = Some(false);
            manager.set_shared_config(iface, config);
        }
    }

    /// A listening node: a bare transport with a `TcpServer` and one destination whose
    /// request paths a `LibraryHandler` answers on, the shape `MeshConfig` cannot express
    /// since it only connects outward.
    #[cfg(unix)]
    pub(crate) struct Listener {
        pub(crate) transport: Arc<Transport>,
        pub(crate) adapter: Arc<LibraryHandler>,
        pub(crate) dest: Arc<tokio::sync::Mutex<SingleInputDestination>>,
        pub(crate) desc: DestinationDesc,
        pub(crate) iface: AddressHash,
        pub(crate) port: u16,
    }

    #[cfg(unix)]
    impl Listener {
        /// Listens with `handler` behind every path in `paths`, bounded by `HANDLER_TIMEOUT`.
        pub(crate) async fn listen(
            handler: Arc<dyn RequestHandler>,
            client_mtu: usize,
            identity: TransportIdentity,
            name: DestinationName,
            paths: &[&str],
        ) -> Self {
            Self::listen_with_timeout(handler, client_mtu, identity, name, paths, HANDLER_TIMEOUT)
                .await
        }

        /// `listen` with the handler bound by `handler_timeout` instead. The destination is
        /// armed by the node's own `arm_destination_caps`, so the library refuses an oversize
        /// request before the handler sees it and an oversize reply before it is sent.
        pub(crate) async fn listen_with_timeout(
            handler: Arc<dyn RequestHandler>,
            client_mtu: usize,
            identity: TransportIdentity,
            name: DestinationName,
            paths: &[&str],
            handler_timeout: Duration,
        ) -> Self {
            let port = closed_port().await;
            let transport = Arc::new(Transport::new(TransportConfig::new(
                "b",
                &TransportIdentity::new_from_rand(OsRng),
                false,
            )));
            let adapter = Arc::new(
                LibraryHandler::new(handler).with_handler_timeout_for_test(handler_timeout),
            );
            let tcp = TcpServer::new(format!("127.0.0.1:{port}"), transport.iface_manager())
                .with_client_mtu(client_mtu);
            let status = tcp.runtime_status_handle();
            let iface = transport
                .iface_manager()
                .lock()
                .await
                .spawn(tcp, TcpServer::spawn);
            wait_until("the listener to listen", || {
                status.to_json()["listener_state"].as_str() == Some("listening")
            })
            .await;
            let destination = served_destination(&adapter, identity, name, paths);
            let dest = transport.register_destination(destination).await;
            let desc = dest.lock().await.desc;
            Self {
                transport,
                adapter,
                dest,
                desc,
                iface,
                port,
            }
        }

        pub(crate) async fn announce(&self, app_data: Option<&[u8]>) {
            let packet = self.dest.lock().await.announce(OsRng, app_data).unwrap();
            self.transport.send_packet(packet).await;
        }

        /// Serves `identity`'s `name` destination on `paths` too, behind the same handler,
        /// without announcing it: a node finds it only by asking for its path.
        pub(crate) async fn serve_quietly(
            &self,
            identity: TransportIdentity,
            name: DestinationName,
            paths: &[&str],
        ) {
            let destination = served_destination(&self.adapter, identity, name, paths);
            self.transport.register_destination(destination).await;
        }

        pub(crate) async fn stop(self) {
            self.transport
                .iface_manager()
                .lock()
                .await
                .stop_interface(self.iface);
        }
    }

    /// A destination armed by the node's own `arm_destination_caps`, with `adapter`
    /// behind every path in `paths`.
    #[cfg(unix)]
    fn served_destination(
        adapter: &Arc<LibraryHandler>,
        identity: TransportIdentity,
        name: DestinationName,
        paths: &[&str],
    ) -> SingleInputDestination {
        let mut destination = SingleInputDestination::new(identity, name);
        arm_destination_caps(&mut destination);
        for path in paths {
            destination
                .register_request_handler(path, adapter.clone(), RequestAllow::All, true)
                .unwrap();
        }
        destination
    }

    /// One `/get` round as the fake propagation node saw it.
    #[cfg(unix)]
    #[derive(Clone)]
    pub(crate) struct Seen {
        pub(crate) request_id: RequestId,
        pub(crate) identity: Option<AddressHash>,
        pub(crate) data: Value,
    }

    /// Answers each round with the next scripted value and records what arrived. A
    /// listening post, not a propagation node: it never reads the request.
    #[cfg(unix)]
    #[derive(Default)]
    pub(crate) struct Script {
        seen: Mutex<Vec<Seen>>,
        replies: Mutex<VecDeque<Value>>,
    }

    #[cfg(unix)]
    impl Script {
        pub(crate) fn reply_with(&self, values: impl IntoIterator<Item = Value>) {
            self.replies.lock().extend(values);
        }

        pub(crate) fn seen(&self) -> Vec<Seen> {
            self.seen.lock().clone()
        }
    }

    #[cfg(unix)]
    #[async_trait]
    impl RequestHandler for Script {
        fn admit(&self, _link_id: LinkId, _identity: Option<&Identity>) -> Admission {
            Admission::Admit
        }

        async fn handle(&self, request: InboundRequest) -> Reply {
            self.seen.lock().push(Seen {
                request_id: request.request_id,
                identity: request.identity.map(|identity| identity.address_hash),
                data: request.data,
            });
            let next = self.replies.lock().pop_front();
            match next {
                Some(value) => Reply::Value(value),
                None => Reply::Silent,
            }
        }
    }

    /// A `Listener` on `lxmf.propagation` with a `Script` behind it.
    #[cfg(unix)]
    pub(crate) struct FakeNode {
        pub(crate) listener: Listener,
        pub(crate) script: Arc<Script>,
    }

    #[cfg(unix)]
    impl FakeNode {
        pub(crate) async fn listen() -> Self {
            Self::listen_with_mtu(LEGACY_LINK_MTU).await
        }

        pub(crate) async fn listen_with_mtu(client_mtu: usize) -> Self {
            let script = Arc::new(Script::default());
            let listener = Listener::listen(
                script.clone(),
                client_mtu,
                TransportIdentity::new_from_rand(OsRng),
                DestinationName::new("lxmf", "propagation"),
                &[GET_PATH],
            )
            .await;
            Self { listener, script }
        }

        pub(crate) async fn announce(&self) {
            self.listener
                .announce(Some(&pn_announce_app_data(
                    true,
                    0,
                    FETCH_TRANSFER_LIMIT_KB as i64,
                )))
                .await;
        }

        /// Announces `identity`'s `name` destination from the node's transport, the way a
        /// peer's own announce reaches us through the mesh, and returns its hash.
        pub(crate) async fn announce_as(
            &self,
            identity: TransportIdentity,
            name: DestinationName,
        ) -> AddressHash {
            let dest = self
                .listener
                .transport
                .add_destination(identity, name)
                .await;
            let mut dest = dest.lock().await;
            let packet = dest.announce(OsRng, None).unwrap();
            self.listener.transport.send_packet(packet).await;
            dest.desc.address_hash
        }

        pub(crate) fn hex(&self) -> String {
            self.listener.desc.address_hash.to_hex_string()
        }

        pub(crate) async fn stop(self) {
            self.listener.stop().await;
        }
    }

    /// Serves `/message` the way a peer's slot does, minus the slot: each body is decoded,
    /// kept, and acknowledged by id.
    #[cfg(unix)]
    #[derive(Default)]
    struct MessageRecorder {
        seen: Mutex<Vec<PeerBody>>,
    }

    #[cfg(unix)]
    #[async_trait]
    impl Handler for MessageRecorder {
        async fn handle(&self, request: AdmittedRequest) -> Reply {
            match from_request_body(&request.body) {
                Ok(body) => {
                    let reply = received_reply(&body.id);
                    self.seen.lock().push(body);
                    Reply::Value(reply)
                }
                Err(_) => Reply::Code(RefusalCode::InvalidData),
            }
        }
    }

    /// A trusted, reachable peer as a `MeshRuntime` sees one: a `Listener` behind the real
    /// dispatcher over its own trust list, recording every peer message it is sent. Trust is
    /// granted after the fact with `trust`, since the runtime that will be trusted needs
    /// this stub's port before it can start.
    #[cfg(unix)]
    pub(crate) struct PeerStub {
        listener: Listener,
        identity: TransportIdentity,
        recorder: Arc<MessageRecorder>,
        /// The trust list in force and the handlers beside the recorder; the dispatcher
        /// is rebuilt from both whenever either changes.
        list: Mutex<TrustList>,
        extra: Mutex<Vec<(&'static str, Arc<dyn Handler>)>>,
        trust_dir: TempDir,
        /// What the last `announce` carried, so a wait on the node filing this stub can
        /// announce it again unchanged.
        last_announce: Mutex<Option<Vec<u8>>>,
    }

    #[cfg(unix)]
    impl PeerStub {
        /// How often a wait on the node announces this stub again.
        const REANNOUNCE: Duration = Duration::from_secs(1);

        pub(crate) async fn listen(tag: &str, client_mtu: usize) -> Self {
            let identity = TransportIdentity::new_from_rand(OsRng);
            let recorder = Arc::new(MessageRecorder::default());
            let trust_dir = TempDir::new(tag);
            let handler = Self::gate(&TrustList::default(), &trust_dir, recorder.clone(), &[]);
            let listener = Listener::listen(
                handler,
                client_mtu,
                identity.clone(),
                session_destination_name(tag),
                &KNOWN_PATHS,
            )
            .await;
            Self {
                listener,
                identity,
                recorder,
                list: Mutex::new(TrustList::default()),
                extra: Mutex::new(Vec::new()),
                trust_dir,
                last_announce: Mutex::new(None),
            }
        }

        fn gate(
            list: &TrustList,
            trust_dir: &TempDir,
            recorder: Arc<MessageRecorder>,
            extra: &[(&'static str, Arc<dyn Handler>)],
        ) -> Arc<dyn RequestHandler> {
            list.write(&trust_dir.path);
            let trust = Arc::new(TrustStore::open(&trust_dir.path).unwrap());
            let dispatcher = Dispatcher::new(trust, Arc::new(LoggingKnockSink));
            dispatcher.register(MESSAGE_PATH, recorder).unwrap();
            for (path, handler) in extra {
                dispatcher.register(path, handler.clone()).unwrap();
            }
            Arc::new(dispatcher)
        }

        fn regate(&self) {
            self.listener.adapter.set_handler(Self::gate(
                &self.list.lock(),
                &self.trust_dir,
                self.recorder.clone(),
                &self.extra.lock(),
            ));
        }

        /// Serves `path` with `handler` beside the recorder.
        pub(crate) fn serve(&self, path: &'static str, handler: Arc<dyn Handler>) {
            self.extra.lock().push((path, handler));
            self.regate();
        }

        /// Trusts the instance at `destination_hex` bound to `identity_hex`, so its requests
        /// reach the recorder instead of knocking.
        pub(crate) fn trust(&self, destination_hex: &str, identity_hex: &str) {
            *self.list.lock() = TrustList::default().destination(destination_hex, identity_hex);
            self.regate();
        }

        /// Trusts every instance of `identity_hex`, as a peer that trusts all of a
        /// person's sessions does.
        pub(crate) fn trust_identity(&self, identity_hex: &str) {
            *self.list.lock() = TrustList::default().identity(identity_hex, true);
            self.regate();
        }

        /// Knows `identity_hex` without trusting any of its instances: a knock from one
        /// of them is admitted and refused `NoAccess`, which is the knock landing.
        pub(crate) fn know_identity(&self, identity_hex: &str) {
            *self.list.lock() = TrustList::default().identity(identity_hex, false);
            self.regate();
        }

        /// Announces as a Coyote node, which is what gets this stub into a runtime's peer
        /// table with a path.
        pub(crate) async fn announce(&self, display_name: Option<&str>) {
            let app_data = AnnounceAppData {
                version: 1,
                display_name: display_name.map(str::to_string),
            }
            .encode()
            .unwrap();
            *self.last_announce.lock() = Some(app_data.clone());
            self.listener.announce(Some(&app_data)).await;
        }

        /// Waits for `peers` to hold this stub under `to`, announcing again every
        /// `REANNOUNCE` until it does. An announce is one packet with no retry of its own,
        /// and the node reports its relay connected as soon as the socket is while the stub
        /// registers the accepted client a task later, so the first packet can leave with
        /// nobody to receive it. A node that heard it files the stub within one poll and
        /// never hears a second; the cadence stays far below the announce burst rate that
        /// trips ingress control.
        pub(crate) async fn wait_to_be_filed(
            &self,
            peers: &crate::mesh::peers::PeerTable,
            to: &str,
        ) {
            let deadline = tokio::time::Instant::now() + INTEROP_TIMEOUT;
            let mut next_announce = tokio::time::Instant::now() + Self::REANNOUNCE;
            while peers.get(to).is_none() {
                let now = tokio::time::Instant::now();
                assert!(
                    now < deadline,
                    "timed out waiting for the node to file the stub"
                );
                if now >= next_announce {
                    let app_data = self.last_announce.lock().clone();
                    self.listener.announce(app_data.as_deref()).await;
                    next_announce = now + Self::REANNOUNCE;
                }
                sleep(POLL).await;
            }
        }

        /// Waits until `runtime` holds this stub filed, with a path and its last link not
        /// failed, while `fetch_running` sees no spawned card fetch to it and no queued
        /// grant on the node. Call it after the node trusts the stub, since a trust grant
        /// can start that fetch, and a request made while it runs is handed the fetch's
        /// pending link and shares its fate. A stub not yet filed, without a path or whose
        /// link failed is announced again every `REANNOUNCE`, which files it, lifts the
        /// mark and lets the node ask for its card once more.
        pub(crate) async fn wait_until_reachable(&self, runtime: &MeshRuntime) {
            let to = self.destination_hex();
            let mut wait = ReachableWait::new(&to);
            let mut next_announce = tokio::time::Instant::now() + Self::REANNOUNCE;
            loop {
                let linkable = runtime.peers().get(&to).is_some()
                    && runtime.path_known(&to).await
                    && !runtime.link_failed(&to);
                if wait.settled(linkable, runtime.card_cadence().fetch_running(&to)) {
                    return;
                }
                let now = tokio::time::Instant::now();
                if !linkable && now >= next_announce {
                    let app_data = self.last_announce.lock().clone();
                    self.listener.announce(app_data.as_deref()).await;
                    next_announce = now + Self::REANNOUNCE;
                }
                sleep(POLL).await;
            }
        }

        pub(crate) fn port(&self) -> u16 {
            self.listener.port
        }

        pub(crate) fn destination_hex(&self) -> String {
            self.listener.desc.address_hash.to_hex_string()
        }

        pub(crate) fn identity_hex(&self) -> String {
            self.identity.address_hash().to_hex_string()
        }

        /// The name this stub's instance is derived from, as a stored message names it.
        pub(crate) fn origin(&self) -> OriginName {
            OriginName::of(&self.listener.desc.name)
        }

        /// Every well-formed `/message` body received so far, in arrival order.
        pub(crate) fn seen(&self) -> Vec<PeerBody> {
            self.recorder.seen.lock().clone()
        }

        /// Takes the farewells received so far out of what `seen` returns, in arrival
        /// order, so a test that stops a node beside the stub can check the goodbye and
        /// read every other message as before.
        pub(crate) fn take_farewells(&self) -> Vec<PeerBody> {
            let mut seen = self.recorder.seen.lock();
            let (farewells, rest) = seen
                .drain(..)
                .partition(|body| is_farewell(body.kind, body.fields.as_ref()));
            *seen = rest;
            farewells
        }

        pub(crate) async fn stop(self) {
            self.listener.stop().await;
        }
    }

    /// A sighting whose destination really derives from its identity and name hash, as
    /// `trust_destination` requires, for a peer that never announces on the wire.
    #[cfg(unix)]
    pub(crate) fn derived_sighting(aspect: &str, display_name: Option<&str>) -> PeerSighting {
        let identity = TransportIdentity::new_from_rand(OsRng);
        let name = session_destination_name(aspect);
        let desc = SingleInputDestination::new(identity, name).desc;
        PeerSighting {
            destination_hash: desc.address_hash.to_hex_string(),
            identity_hash: desc.identity.address_hash.to_hex_string(),
            name_hash: hex_lower(name.as_name_hash_slice()),
            public_key: None,
            display_name: display_name.map(str::to_string),
            protocol_version: 1,
            hops: 1,
        }
    }

    /// A connecting node: a bare transport with a `TcpClient`, and an identity to prove on
    /// links.
    #[cfg(unix)]
    pub(crate) struct Connector {
        pub(crate) transport: Arc<Transport>,
        pub(crate) identity: TransportIdentity,
        pub(crate) announces: broadcast::Receiver<AnnounceEvent>,
        pub(crate) iface: AddressHash,
        pub(crate) iface_task: JoinHandle<()>,
    }

    #[cfg(unix)]
    impl Connector {
        pub(crate) async fn connect(port: u16, mtu: usize) -> Self {
            let identity = TransportIdentity::new_from_rand(OsRng);
            let transport = Arc::new(Transport::new(TransportConfig::new("a", &identity, false)));
            let announces = transport.recv_announces().await;
            let tcp = TcpClient::new(format!("127.0.0.1:{port}")).with_mtu(mtu);
            let status = tcp.runtime_status_handle();
            let context = transport.iface_manager().lock().await.new_context(tcp);
            let iface = *context.channel.address();
            let iface_task = tokio::spawn(TcpClient::spawn(context));
            wait_until("the connector to connect", || {
                status.to_json()["stream_state"].as_str() == Some("connected")
            })
            .await;
            Self {
                transport,
                identity,
                announces,
                iface,
                iface_task,
            }
        }

        /// Consumes announces until the one for `hash` arrives and returns its description
        /// and app_data as the transport delivered them.
        pub(crate) async fn learn(&mut self, hash: &AddressHash) -> (DestinationDesc, Vec<u8>) {
            let deadline = tokio::time::Instant::now() + INTEROP_TIMEOUT;
            loop {
                let event = tokio::time::timeout_at(deadline, self.announces.recv())
                    .await
                    .expect("the connector must hear the announce")
                    .unwrap();
                let desc = event.destination.lock().await.desc;
                if desc.address_hash == *hash {
                    return (desc, event.app_data.as_slice().to_vec());
                }
            }
        }

        pub(crate) async fn stop(self) {
            // Bounded so a transport that stalls on the stop cannot hang the test.
            let _ = timeout(
                super::node::SHUTDOWN_GRACE,
                self.transport.stop_interface(self.iface),
            )
            .await;
            self.iface_task.abort();
        }
    }

    pub(crate) fn mesh_paths(tmp: &TempDir) -> MeshPaths {
        MeshPaths {
            identity_path: tmp.path.join("config").join("mesh").join("identity.key"),
            cache_dir: tmp.path.join("cache"),
            config_dir: tmp.path.join("config"),
        }
    }

    pub(crate) fn snapshot_fixture() -> MeshSnapshot {
        MeshSnapshot {
            objective: Some("ship it".into()),
            state: TurnState::idle_now(),
            repo: None,
            todo: TodoList::default(),
            brief: BriefState {
                mode: MeshBrief::Auto,
                text: None,
                digest_generated_at: None,
            },
            session: None,
            cwd: PathBuf::new(),
            captured_at: SystemTime::now(),
        }
    }

    pub(crate) fn contains_bytes(haystack: &[u8], needle: &str) -> bool {
        let needle = needle.as_bytes();
        haystack
            .windows(needle.len())
            .any(|window| window == needle)
    }

    /// Every `.rs` file under `src/mesh`, for the tests that grep the module's own source.
    pub(crate) fn rust_sources() -> Vec<PathBuf> {
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, out);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    out.push(path);
                }
            }
        }
        let mut sources = Vec::new();
        walk(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("src")
                .join("mesh"),
            &mut sources,
        );
        sources
    }

    /// A source file with its line endings normalised to `\n`, so the marker searches
    /// the scanning tests do (`"#[cfg(test)]\nmod tests"` and the like) hold on a CRLF
    /// checkout as well.
    pub(crate) fn read_source(path: &Path) -> String {
        fs::read_to_string(path).unwrap().replace("\r\n", "\n")
    }

    #[cfg(unix)]
    pub(crate) struct StartedRuntime {
        pub(crate) runtime: Arc<MeshRuntime>,
        pub(crate) session: Session,
        pub(crate) relay_handle: JoinHandle<()>,
        pub(crate) tmp: TempDir,
    }

    #[cfg(unix)]
    impl StartedRuntime {
        /// A fresh node on the same identity, cache and config dirs, joined to `port`:
        /// what `.mesh on` after `.mesh off` builds. The caller has stopped the old node
        /// (through its slot, which is what writes the peer table); the new one starts
        /// from that table with a transport that holds no route yet.
        pub(crate) async fn restart_on(&mut self, port: u16) {
            self.runtime = MeshRuntime::start(
                &private_config(port),
                true,
                &mut self.session,
                mesh_paths(&self.tmp),
                NodeOptions::default(),
            )
            .await
            .unwrap();
        }

        /// Whether the node's transport has learned `destination`'s identity from an
        /// announce, which is what a request to it needs and what a peer table row alone
        /// does not give.
        pub(crate) async fn knows_identity_of(&self, destination: &str) -> bool {
            let hash = AddressHash::new_from_hex_string(destination).unwrap();
            self.runtime
                .transport_handle()
                .await
                .expect("the node is running")
                .destination_identity(&hash)
                .await
                .is_some()
        }

        /// Every announce and path response the node's transport accepts from now on.
        pub(crate) async fn announces(&self) -> broadcast::Receiver<AnnounceEvent> {
            self.runtime
                .transport_handle()
                .await
                .expect("the node is running")
                .recv_announces()
                .await
        }
    }

    /// A runtime joined to a loopback relay, with its identity and cache under a temp dir.
    #[cfg(unix)]
    pub(crate) async fn started_runtime(tag: &str) -> StartedRuntime {
        started_runtime_with(tag, |_| {}).await
    }

    /// `started_runtime` with the node's config adjusted first, for a test whose node
    /// must stage or protect a directory of the test's choosing.
    #[cfg(unix)]
    pub(crate) async fn started_runtime_with(
        tag: &str,
        adjust: impl FnOnce(&mut MeshConfig),
    ) -> StartedRuntime {
        started_runtime_with_options(tag, NodeOptions::default(), adjust).await
    }

    /// `started_runtime_with` starting the node with `options` instead of the defaults.
    #[cfg(unix)]
    pub(crate) async fn started_runtime_with_options(
        tag: &str,
        options: NodeOptions,
        adjust: impl FnOnce(&mut MeshConfig),
    ) -> StartedRuntime {
        let (addr, relay_handle, _) = loopback_relay().await;
        let mut config = private_config(addr.port());
        adjust(&mut config);
        started_runtime_at(tag, config, options, relay_handle).await
    }

    /// A runtime joined over a loopback relay it is about to lose: install it in a slot
    /// (which runs its interface watcher), then hand the relay to `leave_relay`.
    #[cfg(unix)]
    pub(crate) async fn started_runtime_on_doomed_relay(
        tag: &str,
    ) -> (StartedRuntime, TransportRelay) {
        let relay = TransportRelay::start_on_with_retries(closed_port().await, 0).await;
        let started = started_runtime_on(tag, relay.port).await;
        (started, relay)
    }

    /// Stops `relay` and marks `runtime`'s interface rows unreachable, so it sits on no
    /// relay; a drop alone leaves a TCP row connected until its redials fail.
    #[cfg(unix)]
    pub(crate) async fn leave_relay(relay: TransportRelay, runtime: &MeshRuntime) {
        relay.stop().await;
        runtime.mark_interfaces_unreachable();
    }

    /// A runtime joined to whatever listens on `port`, such as a `PeerStub`. There is no
    /// relay task, so `relay_handle` is a task already finished and aborting it does
    /// nothing.
    #[cfg(unix)]
    pub(crate) async fn started_runtime_on(tag: &str, port: u16) -> StartedRuntime {
        started_runtime_on_with(tag, port, |_| {}).await
    }

    /// `started_runtime_on` with the node's config adjusted first.
    #[cfg(unix)]
    pub(crate) async fn started_runtime_on_with(
        tag: &str,
        port: u16,
        adjust: impl FnOnce(&mut MeshConfig),
    ) -> StartedRuntime {
        let mut config = private_config(port);
        adjust(&mut config);
        started_runtime_at(
            tag,
            config,
            NodeOptions::default(),
            tokio::spawn(std::future::ready(())),
        )
        .await
    }

    #[cfg(unix)]
    async fn started_runtime_at(
        tag: &str,
        config: MeshConfig,
        options: NodeOptions,
        relay_handle: JoinHandle<()>,
    ) -> StartedRuntime {
        started_runtime_as(tag, config, options, relay_handle, None).await
    }

    /// `started_runtime_on` for another session of `sibling`'s user: the node starts on
    /// a copy of `sibling`'s identity key, so it announces a destination of its own under
    /// the same identity.
    #[cfg(unix)]
    pub(crate) async fn started_session_of(
        tag: &str,
        port: u16,
        sibling: &StartedRuntime,
        adjust: impl FnOnce(&mut MeshConfig),
    ) -> StartedRuntime {
        let key = mesh_paths(&sibling.tmp).identity_path;
        let mut config = private_config(port);
        adjust(&mut config);
        let relay_handle = tokio::spawn(std::future::ready(()));
        started_runtime_as(
            tag,
            config,
            NodeOptions::default(),
            relay_handle,
            Some(&key),
        )
        .await
    }

    #[cfg(unix)]
    async fn started_runtime_as(
        tag: &str,
        config: MeshConfig,
        options: NodeOptions,
        relay_handle: JoinHandle<()>,
        identity_from: Option<&std::path::Path>,
    ) -> StartedRuntime {
        let tmp = TempDir::new(tag);
        if let Some(key) = identity_from {
            let to = mesh_paths(&tmp).identity_path;
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::copy(key, &to).unwrap();
        }
        let mut session = Session::default();
        let runtime = MeshRuntime::start(&config, true, &mut session, mesh_paths(&tmp), options)
            .await
            .unwrap();
        StartedRuntime {
            runtime,
            session,
            relay_handle,
            tmp,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{TempDir, read_source, rust_sources};
    use super::*;

    #[test]
    fn mesh_cache_dir_is_mesh_under_cache_dir() {
        assert_eq!(
            mesh_cache_dir(Path::new("/tmp/cache")),
            PathBuf::from("/tmp/cache/mesh")
        );
    }

    #[test]
    fn mesh_config_dir_is_mesh_under_config_dir() {
        assert_eq!(
            mesh_config_dir(Path::new("/tmp/config")),
            PathBuf::from("/tmp/config/mesh")
        );
    }

    #[test]
    fn sizes_read_in_bytes_then_decimal_units() {
        assert_eq!(human_size(0), "0 bytes");
        assert_eq!(human_size(1), "1 byte");
        assert_eq!(human_size(512), "512 bytes");
        assert_eq!(human_size(999), "999 bytes");
        assert_eq!(human_size(1_200), "1.2 KB");
        assert_eq!(human_size(2_048), "2 KB");
        assert_eq!(human_size(16_384), "16 KB");
        assert_eq!(human_size(3_000_000), "3 MB");
        assert_eq!(human_size(2_500_000_000), "2.5 GB");
    }

    #[test]
    fn display_text_drops_the_unicode_line_and_paragraph_separators() {
        assert_eq!(
            display_text("one\u{2028}two\u{2029}three", 100).as_deref(),
            Some("one two three")
        );
    }

    /// `count` four-letter words separated by spaces: `5 * count - 1` characters.
    fn words(count: usize) -> String {
        (0..count)
            .map(|i| format!("w{i:03}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// `count` eleven-letter words separated by spaces: `12 * count - 1` characters, so
    /// character 160 falls inside the fourteenth word and a cut on the budget alone
    /// would split it.
    fn long_words(count: usize) -> String {
        (0..count)
            .map(|i| format!("word{i:07}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn capped_peer_text_cuts_long_text_on_a_word_and_marks_it() {
        let source = long_words(30);
        assert_eq!(source.chars().count(), 359);
        assert_eq!(source.chars().nth(160), Some('0'));
        let capped = capped_peer_text(&source, 160).unwrap();
        assert!(capped.cut);
        let kept = capped
            .text
            .strip_suffix("...")
            .expect("ends with the marker");
        assert!(!kept.ends_with(char::is_whitespace), "{kept:?}");
        assert!(kept.chars().count() < 160, "{kept:?}");
        assert!(source.starts_with(kept), "{kept:?}");
        assert_eq!(
            source[kept.len()..].chars().next(),
            Some(' '),
            "the cut lands on whitespace in the source"
        );
        assert_eq!(kept, long_words(13));
        assert_eq!(kept.chars().count(), 155);
    }

    #[test]
    fn capped_peer_text_keeps_text_within_the_budget_whole() {
        let source = format!("{}x", words(32));
        assert_eq!(source.chars().count(), 160);
        assert_eq!(
            capped_peer_text(&source, 160),
            Some(CappedText {
                text: source.clone(),
                cut: false
            })
        );
        assert!(capped_peer_text("  \u{1b}[2J ", 160).is_none());
    }

    #[test]
    fn capped_peer_text_hard_cuts_a_run_with_no_whitespace() {
        let capped = capped_peer_text(&"q".repeat(300), 160).unwrap();
        assert_eq!(capped.text, format!("{}...", "q".repeat(160)));
        assert!(capped.cut);
    }

    #[test]
    fn capped_peer_text_cuts_at_a_space_sitting_exactly_on_the_budget() {
        let capped = capped_peer_text("abcd efgh", 4).unwrap();
        assert_eq!(capped.text, "abcd...");
        let capped = capped_peer_text("abcd  efgh", 5).unwrap();
        assert_eq!(capped.text, "abcd...");
    }

    #[test]
    fn capped_peer_text_cleans_before_it_measures_so_the_marker_stays_terminal() {
        // The escape is stripped without a space, so the last two runs fuse into one
        // word of 100 that no longer fits beside the first two.
        let source = format!(
            "{}\r{}\u{2028}{}\u{1b}[2J{}",
            "a".repeat(50),
            "b".repeat(50),
            "c".repeat(50),
            "d".repeat(50)
        );
        let capped = capped_peer_text(&source, 160).unwrap();
        assert_eq!(
            capped.text,
            format!("{} {}...", "a".repeat(50), "b".repeat(50))
        );
        assert!(capped.cut);
    }

    mod sentence_cut_tests {
        use super::*;

        #[test]
        fn a_cut_after_a_sentence_ends_in_three_dots_not_four() {
            let sentence = format!("{}.", long_words(13));
            let source = format!("{sentence} {}", long_words(10));
            let capped = capped_peer_text(&source, 160).unwrap();
            assert!(capped.cut);
            assert_eq!(capped.text, format!("{}...", long_words(13)));
            assert!(!capped.text.contains("...."), "{:?}", capped.text);
            let capped = capped_peer_text("abcd... efgh", 8).unwrap();
            assert_eq!(capped.text, "abcd...");
        }

        #[test]
        fn a_period_after_a_space_leaves_no_space_before_the_marker() {
            let capped = capped_peer_text("abcd . efghij", 7).unwrap();
            assert!(capped.cut);
            assert_eq!(capped.text, "abcd...");
        }
    }

    /// `untrusted_content::wrap` keeps its own invisible-character list rather than
    /// importing this module's; this ties the two together so a character
    /// `display_text` drops can never lead a marker line past the fence's quote.
    #[test]
    fn every_invisible_character_display_text_drops_cannot_lead_a_marker_past_the_fence() {
        let dropped = ('\0'..=char::MAX).filter(|c| {
            !c.is_control()
                && !matches!(c, '\u{2028}' | '\u{2029}')
                && (announce::is_control_or_invisible(*c) || announce::is_variation_selector(*c))
        });
        for c in dropped {
            let fenced = crate::utils::untrusted_content::wrap("peer ab12", &format!("{c}=== x"));
            assert!(
                fenced.contains(&format!("\n> {c}=== x\n")),
                "U+{:04X} led an unquoted marker line: {fenced}",
                c as u32
            );
        }
    }

    #[test]
    fn rfc3339_round_trips_to_the_second() {
        let time = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_790_000_000);
        let text = rfc3339_utc(time);
        assert_eq!(text, "2026-09-21T14:13:20Z");
        assert_eq!(parse_rfc3339(&text), Some(time));
        assert_eq!(parse_rfc3339("yesterday"), None);
    }

    #[test]
    fn rfc3339_renders_every_system_time_without_failing() {
        use std::time::Duration;
        // SystemTime's range is platform-specific (Windows holds 100 ns ticks in an
        // i64), so the far legs only run where the input itself is representable.
        let far_future = [u64::MAX / 2, 9_000_000_000_000]
            .into_iter()
            .filter_map(|secs| SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(secs)));
        for time in far_future {
            assert_eq!(
                rfc3339_utc(time),
                "+262142-12-31T23:59:59Z",
                "a time past the calendar's end reads as that end"
            );
        }
        assert_eq!(
            rfc3339_utc(SystemTime::UNIX_EPOCH - Duration::from_millis(1_500)),
            "1969-12-31T23:59:58Z",
            "a time before the epoch is floored to its second"
        );
        if let Some(far_past) =
            SystemTime::UNIX_EPOCH.checked_sub(Duration::from_secs(u64::MAX / 2))
        {
            assert_eq!(rfc3339_utc(far_past), "-262143-01-01T00:00:00Z");
        }
    }

    #[test]
    fn hex_lower_is_lowercase_zero_padded() {
        assert_eq!(hex_lower(&[0x00, 0xab, 0xff]), "00abff");
        assert_eq!(hex_lower(&[]), "");
    }

    #[test]
    fn decode_hex_takes_hex_digit_pairs_and_nothing_else() {
        assert_eq!(decode_hex("00abFF"), Some(vec![0x00, 0xab, 0xff]));
        assert_eq!(decode_hex(""), Some(vec![]));
        for text in ["abc", "+1", "-1", "0x", "zz", "a b", "é1"] {
            assert_eq!(decode_hex(text), None, "{text:?}");
        }
    }

    #[test]
    fn write_atomically_leaves_no_temp_file_and_replaces_content() {
        let tmp = TempDir::new("write-atomically");
        let path = tmp.path.join("nested").join("state.json");

        write_atomically(&path, b"first").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"first");

        write_atomically(&path, b"second").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);

        let blocked = tmp.path.join("file-not-dir");
        fs::write(&blocked, b"").unwrap();
        let err = write_atomically(&blocked.join("x.yaml"), b"x").unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains(&blocked.display().to_string()), "{text}");
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(umask)]
    fn the_owner_only_write_yields_a_0600_file_and_the_plain_write_the_platform_mode() {
        use std::os::unix::fs::PermissionsExt;
        let _umask = crate::testing::UmaskGuard::zero();
        let tmp = TempDir::new("write-atomically-owner-only");
        let mode_of = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;

        let private = tmp.path.join("private.yaml");
        write_atomically_owner_only(&private, b"first").unwrap();
        assert_eq!(fs::read(&private).unwrap(), b"first");
        assert_eq!(mode_of(&private), 0o600);
        write_atomically_owner_only(&private, b"second").unwrap();
        assert_eq!(fs::read(&private).unwrap(), b"second");
        assert_eq!(mode_of(&private), 0o600);

        let shared = tmp.path.join("shared.yaml");
        write_atomically(&shared, b"open").unwrap();
        assert_eq!(fs::read(&shared).unwrap(), b"open");
        assert_eq!(
            mode_of(&shared),
            0o666,
            "the plain write is left to the umask"
        );
        assert_eq!(
            fs::read_dir(&tmp.path).unwrap().count(),
            2,
            "no temp is left"
        );
    }

    /// A clone can plant whatever it likes beside the workspace share list, so a link at
    /// the old temp name must not be written through and a link at the destination must
    /// not be replaced.
    #[cfg(unix)]
    #[test]
    fn write_atomically_never_follows_a_planted_symlink_at_the_temp_or_the_destination() {
        let tmp = TempDir::new("write-atomically-symlink");
        let sentinel = tmp.path.join("sentinel");
        fs::write(&sentinel, b"untouched").unwrap();
        let dir = tmp.path.join("state");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shares.yaml");
        std::os::unix::fs::symlink(&sentinel, path.with_added_extension("tmp")).unwrap();

        write_atomically(&path, b"written").unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"written");
        assert_eq!(fs::read(&sentinel).unwrap(), b"untouched");
        let mut left: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            ["shares.yaml", "shares.yaml.tmp"],
            "the planted link stays as found and no temp of ours is left"
        );

        let linked = dir.join("linked.yaml");
        std::os::unix::fs::symlink(&sentinel, &linked).unwrap();
        let err = write_atomically(&linked, b"written")
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            format!(
                "'{}' is a symlink; mesh state is written only to regular files. Replace the link with the file it points to and try again.",
                linked.display()
            )
        );
        assert_eq!(fs::read(&sentinel).unwrap(), b"untouched");
        assert!(
            fs::symlink_metadata(&linked)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 3, "no temp is left");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_relay_binds_once_a_port_still_held_at_its_first_try_is_released() {
        use super::test_support::{TransportRelay, closed_port};
        let port = closed_port().await;
        let holder = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
        let relay = tokio::spawn(TransportRelay::start_on(port));
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        drop(holder);
        let relay = relay
            .await
            .expect("the relay comes up once the port is free");
        assert_eq!(relay.port, port);
        relay.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_relay_gives_up_on_a_port_held_for_its_whole_bind_budget() {
        use super::test_support::{TransportRelay, closed_port};
        let port = closed_port().await;
        let holder = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
        let Err(err) = tokio::spawn(TransportRelay::start_on(port)).await else {
            panic!("a port never released exhausts the bind budget")
        };
        drop(holder);
        assert!(err.is_panic());
        let text = err.into_panic();
        let text = text
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| text.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap();
        let expected = format!(
            "the relay's first bind of 127.0.0.1:{port} failed after 11 attempts: Address already in use"
        );
        assert!(text.starts_with(&expected), "{text}");
    }

    #[test]
    fn canonicalize_agrees_with_dunce_on_a_short_path() {
        let tmp = TempDir::new("canonicalize-short");
        let file = tmp.path.join("a.md");
        fs::write(&file, b"a").unwrap();

        assert_eq!(
            canonicalize(&file).unwrap(),
            dunce::canonicalize(&file).unwrap()
        );
        assert!(canonicalize(&tmp.path.join("missing")).is_err());
    }

    /// The verbatim prefix dunce keeps for length alone goes; the one it keeps for a
    /// name goes nowhere, and a path without one is untouched.
    #[cfg(windows)]
    #[test]
    fn without_verbatim_disk_drops_the_prefix_only_when_length_was_the_reason() {
        let deep = format!(r"\\?\C:\{}\{}\a.md", "a".repeat(200), "b".repeat(200));
        assert!(deep.len() > 260);
        assert_eq!(
            without_verbatim_disk(PathBuf::from(&deep)),
            PathBuf::from(&deep[4..])
        );
        assert_eq!(
            without_verbatim_disk(PathBuf::from(r"\\?\C:\x\a.md")),
            PathBuf::from(r"C:\x\a.md")
        );

        for kept in [r"\\?\C:\x\CON\y", r"\\?\C:\x\name.\y", r"\\?\C:\x\name \y"] {
            assert_eq!(
                without_verbatim_disk(PathBuf::from(kept)),
                PathBuf::from(kept)
            );
        }

        for plain in [
            r"C:\x\a.md",
            r"\\server\share\a.md",
            r"\\?\UNC\server\share\a.md",
        ] {
            assert_eq!(
                without_verbatim_disk(PathBuf::from(plain)),
                PathBuf::from(plain)
            );
        }
    }

    /// A single name of 254 or 255 characters pushes the per-name probe itself past
    /// MAX_PATH, so dunce keeps the prefix for the name alone and the path keeps its
    /// prefix here: the edge fails closed rather than resolving to a second spelling.
    #[cfg(windows)]
    #[test]
    fn without_verbatim_disk_keeps_the_prefix_for_a_name_the_probe_cannot_measure() {
        for len in [254, 255] {
            let kept = format!(r"\\?\C:\x\{}\a.md", "n".repeat(len));
            assert_eq!(
                without_verbatim_disk(PathBuf::from(&kept)),
                PathBuf::from(&kept),
                "{len}"
            );
        }
        let stripped = format!(r"\\?\C:\x\{}\a.md", "n".repeat(253));
        assert_eq!(
            without_verbatim_disk(PathBuf::from(&stripped)),
            PathBuf::from(&stripped[4..])
        );
    }

    /// A verbatim path takes `.` and `..` literally, so one holding either keeps its
    /// prefix: stripping it would let the plain form resolve them away.
    #[cfg(windows)]
    #[test]
    fn without_verbatim_disk_keeps_the_prefix_around_dot_components() {
        let deep = "d".repeat(300);
        for kept in [
            format!(r"\\?\C:\x\..\{deep}\a.md"),
            format!(r"\\?\C:\x\.\{deep}\a.md"),
            r"\\?\C:\x\..\a.md".to_string(),
            r"\\?\C:\x\.\a.md".to_string(),
        ] {
            assert_eq!(
                without_verbatim_disk(PathBuf::from(&kept)),
                PathBuf::from(&kept),
                "{kept}"
            );
        }
    }

    /// A deep candidate on another drive comes out plain and is still no descendant of a
    /// root on this one: the prefix check stays a prefix check on the drive letter too.
    #[cfg(windows)]
    #[test]
    fn without_verbatim_disk_keeps_another_drive_outside_the_root() {
        let deep = format!(r"{}\{}", "a".repeat(200), "b".repeat(200));
        let candidate = without_verbatim_disk(PathBuf::from(format!(r"\\?\D:\{deep}\a.md")));
        let root = PathBuf::from(format!(r"C:\{deep}"));
        assert_eq!(candidate, PathBuf::from(format!(r"D:\{deep}\a.md")));
        assert_ne!(candidate, root);
        assert!(!candidate.starts_with(&root));
    }

    #[test]
    fn mesh_module_never_names_the_request_ctx() {
        let sources = rust_sources();
        // Assembled at runtime so this test's own text does not match the probes.
        let needles = [
            ["Request", "Context"].concat(),
            ["request", "_context"].concat(),
            ["crate::config::", "request", "_context"].concat(),
        ];
        for path in &sources {
            let source = fs::read_to_string(path).unwrap();
            for needle in &needles {
                assert!(
                    !source.contains(needle),
                    "{} must not reference {needle}",
                    path.display()
                );
            }
        }
        assert!(
            sources.len() >= 6,
            "expected the mesh sources, found {}",
            sources.len()
        );
        for name in ["snapshot.rs", "node.rs"] {
            assert!(
                sources
                    .iter()
                    .any(|path| path.file_name().is_some_and(|file| file == name)),
                "{name} must be among the scanned mesh sources"
            );
        }
    }

    /// The wire identifiers before the SCOPE rename (announce magic, destination
    /// application and aspect, LXMF type tags) must not survive anywhere under `src/mesh`
    /// nor in the mesh-facing files outside it that the redaction scan covers, the one
    /// permitted form being the foreign-magic decode vector that asserts they are refused.
    /// A status-card repo named after this program is not a wire identifier.
    #[test]
    fn no_source_under_mesh_spells_the_pre_scope_wire_identifiers() {
        let mut sources = rust_sources();
        let mesh = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("mesh");
        sources.extend(
            redaction_scan_sources()
                .into_iter()
                .filter(|path| !path.starts_with(&mesh)),
        );
        /// Whether a line spelling the needle is one of the permitted forms.
        type Allowed = fn(&str) -> bool;
        fn never(_: &str) -> bool {
            false
        }
        fn refused_foreign_magic(line: &str) -> bool {
            line.contains("::decode(") && line.contains("), None)")
        }
        fn card_repo_name(line: &str) -> bool {
            line.contains("\"repo\"") || line.contains("repo(") || line.contains("(\"name\"")
        }
        // Needles assembled at runtime so this test's own text does not match them.
        let needles: [(String, Allowed); 5] = [
            (["COY", "M"].concat(), refused_foreign_magic),
            (["\"coy", "ote\""].concat(), card_repo_name),
            (["coy", "ote.mesh"].concat(), never),
            (["coy", "ote.peer/"].concat(), never),
            (["coy", "ote.knock/"].concat(), never),
        ];
        let mut hits = Vec::new();
        for path in &sources {
            for (index, line) in fs::read_to_string(path).unwrap().lines().enumerate() {
                for (needle, allowed) in &needles {
                    if line.contains(needle.as_str()) && !allowed(line) {
                        hits.push(format!(
                            "{}:{}: spells {needle:?}",
                            path.display(),
                            index + 1
                        ));
                    }
                }
            }
        }
        assert!(hits.is_empty(), "{}", hits.join("\n"));
        for expected in ["announce.rs", "conformance/interop.rs", "repl/mesh.rs"] {
            assert!(
                sources.iter().any(|path| path.ends_with(expected)),
                "{expected} must be among the scanned sources"
            );
        }
    }

    /// A staged file is the peer's and stays until a person removes it: no production line
    /// under `src/mesh`, nor in the mesh-facing tool and REPL files, removes a file or
    /// directory it names through the inbox. The inbox's own removal is of its temp file,
    /// and the REPL's one removal is the human's `.mesh inbox --purge-files`, of exactly
    /// this instance's directory after a confirm.
    #[test]
    fn no_mesh_source_removes_an_inbox_path() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut sources: Vec<PathBuf> = rust_sources()
            .into_iter()
            .filter(|path| {
                !path.components().any(|c| c.as_os_str() == "conformance")
                    && path.file_name().is_some_and(|name| name != "tests.rs")
            })
            .collect();
        sources.push(src.join("function").join("mesh.rs"));
        sources.push(src.join("repl").join("mesh.rs"));
        let removals = ["remove_file(", "remove_dir_all(", "remove_dir("];
        let inbox_tokens = ["inbox", "Inbox", ".staged", "Part::File"];
        let mut hits = Vec::new();
        let mut inbox_removals = Vec::new();
        let mut repl_removals = Vec::new();
        for path in &sources {
            for (index, line) in production_code(&read_source(path)).iter().enumerate() {
                if !removals.iter().any(|call| line.contains(call)) {
                    continue;
                }
                if path.ends_with("inbox.rs") {
                    inbox_removals.push(line.trim().to_string());
                } else if path.ends_with("repl/mesh.rs") {
                    repl_removals.push(line.trim().to_string());
                } else if inbox_tokens.iter().any(|token| line.contains(token)) {
                    hits.push(format!("{}:{}: {}", path.display(), index + 1, line.trim()));
                }
            }
        }
        assert_eq!(hits, Vec::<String>::new());
        assert_eq!(
            inbox_removals,
            ["let _ = fs::remove_file(&tmp);"],
            "inbox.rs removes only its own temp file"
        );
        assert_eq!(
            repl_removals,
            ["fs::remove_dir_all(inbox_root)"],
            "the REPL removes only the purge's inbox root"
        );
    }

    /// What the person at the keyboard or the model reads is worded for them, never in
    /// the code's own names: no trust rule variant, no bare refusal byte, none of the
    /// doc comments' coinages. Scanned: every string literal in the production code of
    /// the REPL and tool files, and every literal inside a `Display` impl under
    /// `src/mesh`, since those are the error texts both surfaces print. A hex byte in
    /// parentheses after its name, as the request errors print theirs, is a code beside
    /// a word and passes; a bare one does not. That exempted literal doubles as the proof
    /// the `Display` walk reads real impls. Idle and notification lines built outside a
    /// `Display` impl under `src/mesh` (`access_text`, `not_shared_sentence`,
    /// `record_human_reply`) are not scanned here, and neither are the remedy helpers
    /// the impls append (`fields_remedy`, `propagation_remedy`, `request_remedy`,
    /// `refusal_remedy`): they are free functions, so their literals sit outside the
    /// `impl` block this walk brackets. The sweep in `tests/mesh_wiki_docs.rs` reads
    /// those files whole, with only their test modules blanked, and so covers both.
    #[test]
    fn no_user_facing_mesh_string_carries_banned_vocabulary() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let words = [
            ["Default", "Closed"].concat(),
            ["record", "-less"].concat(),
            ["told", " apart"].concat(),
        ];
        let hex_prefix = ["0", "x"].concat();
        let names_a_code = |before: &str| {
            before
                .strip_suffix(" (")
                .is_some_and(|head| head.chars().last().is_some_and(|c| c != ' '))
        };
        let bare_hex = |literal: &str| {
            literal
                .match_indices(&hex_prefix)
                .any(|(at, _)| !names_a_code(&literal[..at]))
        };
        let is_hit =
            |literal: &str| words.iter().any(|word| literal.contains(word)) || bare_hex(literal);
        let code_in_parens = ["{name} (", hex_prefix.as_str(), "{:02x})"].concat();
        let flagged = [
            format!("x {} y", words[0]),
            words[1].clone(),
            format!("not {}", words[2]),
            format!("code {hex_prefix}1f"),
        ];
        let fixture: Vec<String> = flagged
            .iter()
            .chain([&code_in_parens])
            .map(|literal| format!("    write!(f, \"{literal}\")"))
            .collect();
        let control: Vec<(usize, String)> = literals_by_line(&fixture)
            .into_iter()
            .filter(|(_, literal)| is_hit(literal))
            .collect();
        let expected: Vec<(usize, String)> = flagged
            .iter()
            .enumerate()
            .map(|(index, literal)| (index + 1, literal.clone()))
            .collect();
        assert_eq!(
            control, expected,
            "the hit predicate flags each banned form once"
        );
        let mut seen = Vec::new();
        let mut scan = |path: &Path, first_line: usize, lines: &[String]| {
            for (line, literal) in literals_by_line(lines) {
                seen.push((
                    format!("{}:{}", path.display(), first_line + line - 1),
                    literal,
                ));
            }
        };
        for path in [
            src.join("repl").join("mesh.rs"),
            src.join("function").join("mesh.rs"),
        ] {
            scan(&path, 1, &production_code(&read_source(&path)));
        }
        let display_headers = ["impl fmt::Display for ", "impl std::fmt::Display for "];
        for path in rust_sources() {
            let lines = production_code(&read_source(&path));
            let mut at = 0;
            while at < lines.len() {
                let opens_display = display_headers
                    .iter()
                    .any(|header| lines[at].starts_with(header));
                if !opens_display {
                    at += 1;
                    continue;
                }
                let rest = lines[at..].join("\n");
                let open = rest.find('{').unwrap();
                let close = matching_bracket(&rest, open, (b'{', b'}'))
                    .unwrap_or_else(|| panic!("{}:{}: no closing brace", path.display(), at + 1));
                let end = at + rest[..=close].matches('\n').count();
                scan(&path, at + 1, &lines[at..=end]);
                at = end + 1;
            }
        }
        let hits: Vec<String> = seen
            .iter()
            .filter(|(_, literal)| is_hit(literal))
            .map(|(at, literal)| format!("{at}: {literal}"))
            .collect();
        assert_eq!(hits, Vec::<String>::new());
        assert!(
            seen.iter().any(|(_, literal)| *literal == code_in_parens),
            "the request errors' Display impl was not scanned"
        );
    }

    #[test]
    fn announce_doc_comments_name_the_scope_node() {
        let announce = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("mesh")
            .join("announce.rs");
        let text = fs::read_to_string(&announce).unwrap();
        for expected in ["SCOPE node", "SCOPE announce"] {
            assert!(text.contains(expected), "announce.rs must say {expected:?}");
        }
        for stale in ["Coyote node", "Coyote announce"] {
            assert!(!text.contains(stale), "announce.rs still says {stale:?}");
        }
    }

    /// Words a log line may not interpolate or pass as an argument. The list mirrors
    /// the log rule: "a peer's message content or title, its `fields`, a knock introduction,
    /// an envoy question or answer, a status card or any text of one, nor the human's brief,
    /// objective or session name".
    const UNLOGGABLE_WORDS: [&str; 17] = [
        "content",
        "body",
        "brief",
        "objective",
        "session_name",
        "title",
        "fields",
        "intro",
        "question",
        "card",
        "hint",
        "text",
        "answer",
        "reply",
        "reply_text",
        "alias",
        "person_name",
    ];
    /// Identifiers that carry a full identity or destination hash; each must be inside
    /// `short(` where it is logged.
    const HASH_WORDS: [&str; 11] = [
        "fingerprint",
        "hash",
        "destination_hash",
        "destination_hex",
        "identity_hex",
        "identity_hash",
        "address_hash",
        "source_identity",
        "source_destination",
        "identity",
        "destination",
    ];
    /// Calls that render a hash in full; the receiver or first argument decides.
    const HASH_CALLS: [&str; 2] = [".to_hex_string()", "hex_lower("];
    /// Receivers whose hex is a per-link, per-request or per-message identifier, which
    /// the redaction rule lets a log line carry in full.
    const FULL_HEX_RECEIVERS: [&str; 6] = [
        "link_id",
        "link",
        "request_id",
        "transient",
        "transient_id",
        "message_id",
    ];
    /// Names an error value goes by. The scan cannot look through an error's Display, so
    /// where one of these is interpolated or passed it must sit inside `redact_hashes(`,
    /// which is what the redaction rule asks of every sink that logs an error's text.
    const ERROR_WORDS: [&str; 6] = ["err", "e", "error", "why", "cause", "failure"];
    const LOG_MACROS: [&str; 5] = ["debug!(", "trace!(", "info!(", "warn!(", "error!("];

    /// Files the scan reads selectively: a file listed here is scanned only at the log
    /// invocations whose string literal mentions one of its markers, so a shared file's
    /// unrelated sinks are not swept in. The REPL completion file under config hosts the
    /// `.mesh` completion helpers among sinks the redaction rule does not govern; its name is
    /// assembled at runtime because the mesh module must not spell it out.
    fn literal_filtered_sources() -> Vec<(PathBuf, &'static [&'static str])> {
        let completion_file = Path::new("config").join(["request", "_context.rs"].concat());
        vec![(completion_file, &[".mesh", "mesh_completion"])]
    }

    /// The literal-filter markers of `path`, if it is a literal-filtered file.
    fn literal_markers(path: &Path) -> Option<&'static [&'static str]> {
        literal_filtered_sources()
            .into_iter()
            .find_map(|(suffix, markers)| path.ends_with(&suffix).then_some(markers))
    }

    /// The files the redaction rule governs: the mesh module without its test-only files, and the
    /// mesh-facing files under config, function and repl, plus the literal-filtered files.
    fn redaction_scan_sources() -> Vec<PathBuf> {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut sources: Vec<PathBuf> = rust_sources()
            .into_iter()
            .filter(|path| {
                !path.components().any(|c| c.as_os_str() == "conformance")
                    && path.file_name().is_some_and(|name| name != "tests.rs")
            })
            .collect();
        for entry in fs::read_dir(src.join("config")).unwrap() {
            let path = entry.unwrap().path();
            let is_mesh_file = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("mesh_") && name.ends_with(".rs"));
            if is_mesh_file {
                sources.push(path);
            }
        }
        sources.push(src.join("function").join("mesh.rs"));
        sources.push(src.join("repl").join("mesh.rs"));
        for (suffix, _) in literal_filtered_sources() {
            sources.push(src.join(suffix));
        }
        sources
    }

    /// Whether the scan reads `invocation` found in `path`: every invocation of an
    /// unfiltered file, and of a literal-filtered file only those whose string literal
    /// mentions one of the file's markers.
    fn in_scan(path: &Path, invocation: &str) -> bool {
        let Some(markers) = literal_markers(path) else {
            return true;
        };
        split_literals(invocation)
            .iter()
            .any(|(_, literal)| markers.iter().any(|marker| literal.contains(marker)))
    }

    /// `source` line for line, so line numbers hold, with every `#[cfg(test)]`-attributed
    /// inline module blanked and `//` comments removed, a `//` inside a string literal kept.
    /// Raw string literals are read as plain ones first (`plain_strings`).
    fn production_code(source: &str) -> Vec<String> {
        let source = plain_strings(source);
        let mut lines: Vec<String> = source
            .lines()
            .map(|line| strip_line_comment(line).to_string())
            .collect();
        let mut at = 0;
        while at + 1 < lines.len() {
            let opener = &lines[at + 1];
            let opens_test_module = lines[at] == "#[cfg(test)]"
                && opener.trim_end().ends_with('{')
                && (opener.starts_with("mod ") || opener.starts_with("pub(crate) mod "));
            if !opens_test_module {
                at += 1;
                continue;
            }
            let rest = lines[at + 1..].join("\n");
            let open = rest.find('{').unwrap();
            let close = matching_bracket(&rest, open, (b'{', b'}'))
                .unwrap_or_else(|| panic!("line {}: no closing brace for the test module", at + 2));
            let end = at + 1 + rest[..=close].matches('\n').count();
            for line in &mut lines[at..=end] {
                line.clear();
            }
            at = end + 1;
        }
        lines
    }

    /// `source` with every raw string literal (`r"..."`, `r#"..."#`, `br"..."`) rewritten as
    /// a plain literal of the same length: the `r` and the `#`s become spaces, and inside the
    /// body a `"` becomes `'` and a `\` becomes `/`, so the quote-and-escape scanners below
    /// read it as one string. Line breaks are kept, so line numbers hold.
    fn plain_strings(source: &str) -> String {
        let bytes = source.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut in_string = false;
        let mut at = 0;
        let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        while at < bytes.len() {
            let b = bytes[at];
            if in_string {
                if b == b'\\' && at + 1 < bytes.len() {
                    out.extend_from_slice(&bytes[at..at + 2]);
                    at += 2;
                    continue;
                }
                in_string = b != b'"';
            } else if b == b'\''
                && bytes.get(at + 1) == Some(&b'\\')
                && bytes.get(at + 3) == Some(&b'\'')
            {
                out.extend_from_slice(&bytes[at..at + 4]);
                at += 4;
                continue;
            } else if b == b'\'' && bytes.get(at + 2) == Some(&b'\'') {
                out.extend_from_slice(&bytes[at..at + 3]);
                at += 3;
                continue;
            } else if b == b'"' {
                in_string = true;
            } else if b == b'r'
                && at.checked_sub(1).is_none_or(|p| {
                    !is_ident(bytes[p])
                        || (matches!(bytes[p], b'b' | b'c')
                            && p.checked_sub(1).is_none_or(|q| !is_ident(bytes[q])))
                })
            {
                let hashes = bytes[at + 1..].iter().take_while(|b| **b == b'#').count();
                if bytes.get(at + 1 + hashes) == Some(&b'"') {
                    let body = at + 2 + hashes;
                    let mut closer = vec![b'#'; hashes];
                    closer.insert(0, b'"');
                    let Some(end) = (body..bytes.len()).find(|&i| bytes[i..].starts_with(&closer))
                    else {
                        break;
                    };
                    out.extend(vec![b' '; 1 + hashes]);
                    out.push(b'"');
                    out.extend(bytes[body..end].iter().map(|b| match b {
                        b'"' => b'\'',
                        b'\\' => b'/',
                        other => *other,
                    }));
                    out.push(b'"');
                    out.extend(vec![b' '; hashes]);
                    at = end + 1 + hashes;
                    continue;
                }
            }
            out.push(b);
            at += 1;
        }
        out.extend_from_slice(&bytes[at..]);
        String::from_utf8(out).unwrap()
    }

    /// `line` up to its first `//` outside a string literal; a `'"'` char literal does not
    /// open one.
    fn strip_line_comment(line: &str) -> &str {
        let bytes = line.as_bytes();
        let mut in_string = false;
        let mut at = 0;
        while at < bytes.len() {
            match bytes[at] {
                b'\\' if in_string => at += 1,
                b'\'' if !in_string && bytes.get(at + 2) == Some(&b'\'') => at += 2,
                b'"' => in_string = !in_string,
                b'/' if !in_string && bytes.get(at + 1) == Some(&b'/') => return &line[..at],
                _ => {}
            }
            at += 1;
        }
        line
    }

    /// Every log macro invocation in `lines` as (1-based line, text from the macro name to
    /// its closing paren), string literals kept. An invocation whose closing paren is not
    /// found is a scanner fault, so it panics rather than scanning a guess.
    fn log_invocations(lines: &[String]) -> Vec<(usize, String)> {
        let joined = lines.join("\n");
        let mut found = Vec::new();
        let mut from = 0;
        while let Some((start, macro_name)) = LOG_MACROS
            .iter()
            .filter_map(|name| joined[from..].find(name).map(|at| (from + at, *name)))
            .min()
        {
            let boundary_before = start == 0
                || !joined.as_bytes()[start - 1].is_ascii_alphanumeric()
                    && joined.as_bytes()[start - 1] != b'_';
            if !boundary_before {
                from = start + macro_name.len();
                continue;
            }
            let open = start + macro_name.len() - 1;
            let line = joined[..start].matches('\n').count() + 1;
            let close = matching_paren(&joined, open)
                .unwrap_or_else(|| panic!("line {line}: no closing paren for `{macro_name}`"));
            found.push((line, joined[start..=close].to_string()));
            from = close + 1;
        }
        found
    }

    /// The index of the `)` closing the `(` at `open`.
    fn matching_paren(text: &str, open: usize) -> Option<usize> {
        matching_bracket(text, open, (b'(', b')'))
    }

    /// The index of the `pair.1` closing the `pair.0` at `open`, skipping brackets inside
    /// string and char literals.
    fn matching_bracket(text: &str, open: usize, pair: (u8, u8)) -> Option<usize> {
        let bytes = text.as_bytes();
        let mut depth = 0;
        let mut in_string = false;
        let mut at = open;
        while at < bytes.len() {
            match bytes[at] {
                b'\\' if in_string => at += 1,
                b'\'' if !in_string && bytes.get(at + 2) == Some(&b'\'') => at += 2,
                b'"' => in_string = !in_string,
                byte if !in_string && byte == pair.0 => depth += 1,
                byte if !in_string && byte == pair.1 => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(at);
                    }
                }
                _ => {}
            }
            at += 1;
        }
        None
    }

    /// (code, string literal) pairs of an invocation; the last pair's literal is empty.
    fn split_literals(text: &str) -> Vec<(String, String)> {
        let mut parts = Vec::new();
        let mut code = String::new();
        let mut literal = String::new();
        let mut in_string = false;
        let mut chars = text.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' if in_string => {
                    literal.push(c);
                    literal.extend(chars.next());
                }
                '"' if in_string => {
                    parts.push((std::mem::take(&mut code), std::mem::take(&mut literal)));
                    in_string = false;
                }
                '"' => in_string = true,
                _ if in_string => literal.push(c),
                _ => code.push(c),
            }
        }
        parts.push((code, String::new()));
        parts
    }

    /// (1-based line, literal) for every string literal in `lines`, a literal spanning
    /// lines counted at the one it opens on. The `'"'` char literal is blanked first so
    /// `split_literals` does not read it as opening a string.
    fn literals_by_line(lines: &[String]) -> Vec<(usize, String)> {
        let text = lines.join("\n").replace("'\"'", "' '");
        let parts = split_literals(&text);
        let trailing_code = parts.len() - 1;
        let mut line = 1;
        let mut found = Vec::new();
        for (index, (code, literal)) in parts.into_iter().enumerate() {
            line += code.matches('\n').count();
            if index < trailing_code {
                found.push((line, literal.clone()));
            }
            line += literal.matches('\n').count();
        }
        found
    }

    fn is_ident_byte(byte: u8) -> bool {
        byte.is_ascii_alphanumeric() || byte == b'_'
    }

    fn word_positions(text: &str, word: &str) -> Vec<usize> {
        let bytes = text.as_bytes();
        text.match_indices(word)
            .filter(|(at, _)| {
                at.checked_sub(1)
                    .is_none_or(|before| !is_ident_byte(bytes[before]))
                    && bytes
                        .get(at + word.len())
                        .is_none_or(|after| !is_ident_byte(*after))
            })
            .map(|(at, _)| at)
            .collect()
    }

    /// The argument expression starting at `at`: up to the next `,` or `)` at its own depth.
    fn argument_from(code: &str, at: usize) -> &str {
        let bytes = code.as_bytes();
        let mut depth = 0;
        let mut end = at;
        while end < bytes.len() {
            match bytes[end] {
                b'(' => depth += 1,
                b')' if depth > 0 => depth -= 1,
                b')' => break,
                b',' if depth == 0 => break,
                _ => {}
            }
            end += 1;
        }
        code[at..end].trim()
    }

    /// A tag, an id, a length or a party hash taken from a peer value is a count or a key,
    /// not its text; the hash rules hold the party hash to `short(`.
    fn is_tag_id_or_length(argument: &str) -> bool {
        [
            ".kind",
            ".id",
            ".message_id",
            ".source_identity",
            ".source_destination",
            ".len()",
            "len)",
        ]
        .iter()
        .any(|suffix| argument.ends_with(suffix))
    }

    /// `{name}` and `{name:?}` placeholders of a format string.
    fn placeholders(literal: &str) -> Vec<&str> {
        literal
            .split('{')
            .skip(1)
            .filter_map(|rest| {
                let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))?;
                (rest[end..].starts_with('}') || rest[end..].starts_with(':')).then(|| &rest[..end])
            })
            .filter(|name| !name.is_empty())
            .collect()
    }

    /// Whether any unclosed `(` before `at` is a call of `callee`.
    fn inside_call(code: &str, at: usize, callee: &str) -> bool {
        let bytes = code.as_bytes();
        let mut depth = 0;
        for index in (0..at).rev() {
            match bytes[index] {
                b')' => depth += 1,
                b'(' if depth > 0 => depth -= 1,
                b'(' if code[..index].ends_with(callee) => return true,
                _ => {}
            }
        }
        false
    }

    /// The last identifier segment of the receiver before `.to_hex_string()` at `at`, or of
    /// the first argument after `hex_lower(` at `at`.
    fn hex_subject(code: &str, at: usize, call: &str) -> String {
        let bytes = code.as_bytes();
        if call.starts_with('.') {
            let start = (0..at)
                .rev()
                .find(|index| !(is_ident_byte(bytes[*index]) || bytes[*index] == b'.'))
                .map_or(0, |index| index + 1);
            code[start..at].rsplit('.').next().unwrap_or("").to_string()
        } else {
            code[at + call.len()..]
                .trim_start_matches(['&', ' '])
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '.')
                .collect::<String>()
                .rsplit('.')
                .next()
                .unwrap_or("")
                .to_string()
        }
    }

    /// The redaction violations in one log invocation.
    fn redaction_violations(invocation: &str) -> Vec<String> {
        let mut violations = Vec::new();
        let mut code_so_far = String::new();
        for (code, literal) in split_literals(invocation) {
            code_so_far.push_str(&code);
            let base = code_so_far.len() - code.len();
            let literal_is_redacted = inside_call(&code_so_far, code_so_far.len(), "redact_hashes");
            for name in placeholders(&literal) {
                if UNLOGGABLE_WORDS.contains(&name) {
                    violations.push(format!("interpolates `{{{name}}}`"));
                }
                if HASH_WORDS.contains(&name) {
                    violations.push(format!("interpolates the full hash `{{{name}}}`"));
                }
                if ERROR_WORDS.contains(&name) && !literal_is_redacted {
                    violations.push(format!(
                        "interpolates the error `{{{name}}}` outside redact_hashes()"
                    ));
                }
            }
            for word in UNLOGGABLE_WORDS {
                for at in word_positions(&code, word) {
                    if !is_tag_id_or_length(argument_from(&code, at)) {
                        violations.push(format!("passes `{word}`"));
                    }
                }
            }
            for word in HASH_WORDS {
                for at in word_positions(&code, word) {
                    if !inside_call(&code, at, "short") {
                        violations.push(format!("passes `{word}` outside short()"));
                    }
                }
            }
            for word in ERROR_WORDS {
                for at in word_positions(&code, word) {
                    let is_macro_name = code.as_bytes().get(at + word.len()) == Some(&b'!');
                    if !is_macro_name && !inside_call(&code_so_far, base + at, "redact_hashes") {
                        violations.push(format!("passes `{word}` outside redact_hashes()"));
                    }
                }
            }
            for call in HASH_CALLS {
                for (at, _) in code.match_indices(call) {
                    let subject = hex_subject(&code, at, call);
                    if !FULL_HEX_RECEIVERS.contains(&subject.as_str())
                        && !inside_call(&code, at, "short")
                    {
                        violations
                            .push(format!("renders `{subject}` with `{call}` outside short()"));
                    }
                }
            }
        }
        violations
    }

    #[test]
    fn redaction_scanner_flags_each_rule_and_passes_the_permitted_forms() {
        let flagged: [(&str, &[&str]); 21] = [
            ("debug!(\"got {content}\")", &["interpolates `{content}`"]),
            ("debug!(\"named {alias}\")", &["interpolates `{alias}`"]),
            (
                "info!(\"card says {}\", card_fields.person_name)",
                &["passes `person_name`"],
            ),
            ("debug!(\"{content:?}\")", &["interpolates `{content}`"]),
            ("debug!(\"got {}\", message.title)", &["passes `title`"]),
            ("debug!(\"sent {}\", answer)", &["passes `answer`"]),
            ("debug!(\"{reply_text}\")", &["interpolates `{reply_text}`"]),
            (
                "warn!(\"knock from {fingerprint}\")",
                &["interpolates the full hash `{fingerprint}`"],
            ),
            (
                "debug!(\"aged out {hash}\")",
                &["interpolates the full hash `{hash}`"],
            ),
            (
                "debug!(\"peer {}\", identity_hex)",
                &["passes `identity_hex` outside short()"],
            ),
            (
                "info!(\"peer {}\", destination.address_hash.to_hex_string())",
                &[
                    "passes `address_hash` outside short()",
                    "passes `destination` outside short()",
                    "renders `address_hash` with `.to_hex_string()` outside short()",
                ],
            ),
            (
                "debug!(\"peer {}\", identity.to_hex_string())",
                &[
                    "passes `identity` outside short()",
                    "renders `identity` with `.to_hex_string()` outside short()",
                ],
            ),
            (
                "debug!(\"id {}\", hex_lower(advertised))",
                &["renders `advertised` with `hex_lower(` outside short()"],
            ),
            (
                "debug!(\n    \"multi {}\",\n    peer.destination_hash\n)",
                &["passes `destination_hash` outside short()"],
            ),
            (
                "debug!(\"{} // {}\", body.kind, message.content)",
                &["passes `content`"],
            ),
            (
                "debug!(\"from {}\", reply.source_identity)",
                &["passes `source_identity` outside short()"],
            ),
            (
                "warn!(\"knock was not cached: {err:#}\")",
                &["interpolates the error `{err}` outside redact_hashes()"],
            ),
            (
                "debug!(\"unreadable: {e:?}\")",
                &["interpolates the error `{e}` outside redact_hashes()"],
            ),
            (
                "error!(\"run failed: {why}\")",
                &["interpolates the error `{why}` outside redact_hashes()"],
            ),
            (
                "warn!(\"could not persist: {}\", err)",
                &["passes `err` outside redact_hashes()"],
            ),
            (
                "warn!(\"{}: {}\", short(&identity_hex), format!(\"{:#}\", cause))",
                &["passes `cause` outside redact_hashes()"],
            ),
        ];
        for (text, violations) in flagged {
            let invocations = log_invocations(&production_code(text));
            assert_eq!(invocations.len(), 1, "{text}");
            assert_eq!(
                redaction_violations(&invocations[0].1),
                violations,
                "{text}"
            );
        }
        let permitted = [
            "debug!(\"peer {}\", short(&identity_hex))",
            "debug!(\"peer {}\", short(&destination.address_hash.to_hex_string()))",
            "debug!(\"resource {}\", short(&crate::mesh::hex_lower(hash.as_slice())))",
            "debug!(\"link {}\", link_id.to_hex_string())",
            "debug!(\"request {} on link {}\", request_id.to_hex_string(), event.link_id.to_hex_string())",
            "debug!(\"transient {}\", hex_lower(transient))",
            "debug!(\"({} bytes) body-free text: {}\", count, len)",
            "debug!(\"{} {}\", body.kind, body.id)",
            "debug!(\"reply {} from {}\", reply.message_id, short(&reply.source_identity))",
            "debug!(\"{} bytes\", message.content.as_ref().map_or(0, Vec::len))",
            "debug!(\"{} chars\", intro.len())",
            "warn!(\"was not cached: {}\", redact_hashes(&format!(\"{err:#}\")))",
            "warn!(\"not persisted: {}\", redact_hashes(&err.to_string()))",
            "error!(\"run for {id} failed: {}\", redact_hashes(err))",
            "warn!(\"refused: {}\", redact_hashes(&why))",
            "debug!(\"{} {}\", short(&identity_hex), redact_hashes(&format!(\"{}: {e:?}\", label)))",
            "warn!(\"{}\", redact_hashes(&format!(\"{}: {}\", label, err)))",
        ];
        for text in permitted {
            let lines = vec![text.to_string()];
            for (_, invocation) in log_invocations(&lines) {
                assert_eq!(
                    redaction_violations(&invocation),
                    Vec::<String>::new(),
                    "{text}"
                );
            }
        }
        for opener in ["mod tests {", "pub(crate) mod x {"] {
            let source = format!(
                "fn a() {{\n    debug!(\"x\");\n}}\n#[cfg(test)]\n{opener}\n    debug!(\"{{content}}\");\n}}\n"
            );
            assert_eq!(
                log_invocations(&production_code(&source)).len(),
                1,
                "{opener}"
            );
        }
        let after_helpers = "#[cfg(test)]\nmod helpers {\n    fn a() {\n        let _ = '{';\n        debug!(\"{content} }}\");\n    }\n}\n\nfn b() {\n    debug!(\"{content}\");\n}\n";
        let invocations = log_invocations(&production_code(after_helpers));
        assert_eq!(
            invocations
                .iter()
                .map(|(line, invocation)| (*line, redaction_violations(invocation)))
                .collect::<Vec<_>>(),
            [(10, vec!["interpolates `{content}`".to_string()])]
        );
        assert_eq!(
            production_code("debug!(\"a // b\"); // debug!(\"{content}\")"),
            ["debug!(\"a // b\"); "]
        );
        assert_eq!(
            production_code("x.replace('\"', \"'\"); // debug!(\"{content}\")"),
            ["x.replace('\"', \"'\"); "]
        );
    }

    #[test]
    #[should_panic(expected = "no closing paren for `debug!(`")]
    fn redaction_scanner_refuses_an_unclosed_log_macro() {
        log_invocations(&["debug!(\"open".to_string()]);
    }

    #[test]
    #[should_panic(expected = "line 2: no closing brace for the test module")]
    fn redaction_scanner_refuses_an_unclosed_test_module() {
        production_code("#[cfg(test)]\nmod helpers {\n    fn a() {}\n");
    }

    #[test]
    fn redaction_scanner_reads_raw_strings_as_plain_ones() {
        let source = concat!(
            "fn a() {\n",
            "    debug!(\"x\");\n",
            "}\n",
            "#[cfg(test)]\n",
            "mod tests {\n",
            "    const A: &str = r\"plans\\\";\n",
            "    const B: &str = \"}\";\n",
            "    const C: [&str; 2] = [r#\"a \"quoted\" b\"#, br\"c\\\"];\n",
            "    const D: &str = \"a plain r\\\" stays\";\n",
            "    fn b() {\n",
            "        debug!(\"{content}\");\n",
            "    }\n",
            "}\n",
        );
        assert_eq!(log_invocations(&production_code(source)).len(), 1);
        let plain = plain_strings(source);
        assert_eq!(plain.lines().count(), source.lines().count());
        assert_eq!(plain.len(), source.len());
        assert!(plain.contains(" \"plans/\";"), "{plain}");
        assert!(plain.contains("  \"a 'quoted' b\" "), "{plain}");
        assert!(plain.contains("b \"c/\""), "{plain}");
        assert!(plain.contains("\"a plain r\\\" stays\""), "{plain}");
        assert!(plain.contains("debug!(\"x\")"), "{plain}");
    }

    #[test]
    fn redaction_scan_holds_the_completion_file_to_its_mesh_completion_sinks() {
        let (filtered, _) = literal_filtered_sources().remove(0);
        let filtered = Path::new("src").join(filtered);
        let unfiltered = Path::new("src/mesh/node.rs");
        let source = "fn a() {\n    warn!(\"failed to compute effective role: {err}\");\n    debug!(\"knock cache unreadable while completing `.mesh`: {err:#}\");\n    debug!(\"{}\", mesh_completion_label(err));\n    debug!(\"mesh_completion list unreadable: {}\", err);\n}\n";
        let invocations = log_invocations(&production_code(source));
        assert_eq!(invocations.len(), 4);
        let scanned = |path: &Path| -> Vec<(usize, Vec<String>)> {
            invocations
                .iter()
                .filter(|(_, invocation)| in_scan(path, invocation))
                .map(|(line, invocation)| (*line, redaction_violations(invocation)))
                .collect()
        };
        // In the completion file the non-mesh `{err}` sink (line 2) and the sink whose
        // marker sits in code rather than in a literal (line 4) are outside the scan; the
        // `.mesh` and `mesh_completion` literals (lines 3 and 5) are inside it and flagged.
        assert_eq!(
            scanned(&filtered),
            [
                (
                    3,
                    vec!["interpolates the error `{err}` outside redact_hashes()".to_string()]
                ),
                (5, vec!["passes `err` outside redact_hashes()".to_string()]),
            ]
        );
        // An unfiltered file is scanned at every sink.
        assert_eq!(scanned(unfiltered).len(), 4);
        assert!(
            scanned(unfiltered)
                .iter()
                .all(|(_, violations)| !violations.is_empty())
        );
    }

    #[test]
    fn mesh_log_lines_never_carry_peer_text_or_a_full_hash() {
        let sources = redaction_scan_sources();
        let mut hits = Vec::new();
        let mut repl_invocations = 0;
        let mut completion_file_invocations = 0;
        for path in &sources {
            let source = fs::read_to_string(path).unwrap();
            let invocations: Vec<(usize, String)> = log_invocations(&production_code(&source))
                .into_iter()
                .filter(|(_, invocation)| in_scan(path, invocation))
                .collect();
            if path.ends_with("repl/mesh.rs") {
                repl_invocations = invocations.len();
            }
            if literal_markers(path).is_some() {
                completion_file_invocations = invocations.len();
            }
            for (line, invocation) in invocations {
                for violation in redaction_violations(&invocation) {
                    hits.push(format!("{}:{line}: {violation}", path.display()));
                }
            }
        }
        assert!(
            repl_invocations > 0,
            "the scan must reach the production log line in src/repl/mesh.rs"
        );
        assert!(
            sources
                .iter()
                .any(|path| path.ends_with("config/mesh_envoy.rs")),
            "the scan must reach the mesh-facing config files"
        );
        assert!(
            completion_file_invocations > 0,
            "the scan must reach the `.mesh` completion sinks in the REPL completion file"
        );
        assert_eq!(
            hits,
            Vec::<String>::new(),
            "log lines violating the redaction rule"
        );
    }

    /// A send a peer refused or met with silence is logged without the `<user> /
    /// <session>` name the user is shown, which can be one of the user's own aliases;
    /// the short hash still says which session it was.
    #[test]
    fn a_logged_named_refusal_or_no_answer_carries_no_user_or_session_name() {
        use crate::mesh::message::SendError;
        use crate::mesh::request::{NoAnswer, RemoteRefusal};

        use crate::mesh::access::AccessError;
        use crate::mesh::card::StatusError;
        use crate::mesh::fetch::FetchError;

        let peer = "ab".repeat(16);
        let own = "cd".repeat(16);
        let name = "Alice / laptop";
        let refusal = RemoteRefusal::new(&peer, Some(name), own.clone());
        let silence = NoAnswer::new(&peer, own.clone()).named(Some(name));
        let told_and_logged: Vec<(String, String)> = vec![
            {
                let err = SendError::NotTrustedByPeer(refusal.clone());
                (err.to_string(), err.log_text())
            },
            {
                let err = SendError::NoAnswer(silence.clone());
                (err.to_string(), err.log_text())
            },
            {
                let err = AccessError::NotTrustedByPeer(refusal.clone());
                (err.to_string(), err.log_text())
            },
            {
                let err = AccessError::NoAnswer(silence.clone());
                (err.to_string(), err.log_text())
            },
            {
                let err = FetchError::NotTrustedByPeer(refusal.clone());
                (err.to_string(), err.log_text())
            },
            {
                let err = FetchError::NoAnswer(silence.clone());
                (err.to_string(), err.log_text())
            },
            {
                let err = StatusError::NotTrustedByPeer(refusal.clone());
                (err.to_string(), err.log_text())
            },
            {
                let err = StatusError::NoAnswer(silence.clone());
                (err.to_string(), err.log_text())
            },
        ];
        for (told, logged) in told_and_logged {
            assert!(told.contains(name), "{told}");
            let logged = redact_hashes(&logged);
            assert!(
                !logged.contains("Alice") && !logged.contains("laptop"),
                "{logged}"
            );
            assert!(logged.contains(short(&peer)), "{logged}");
        }
    }
}
