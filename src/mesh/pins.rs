//! Pins the README's mesh section, the constants the code uses and the source-comment
//! hygiene rules to the code, plus the envoy session-key and fetch response-bound vectors
//! and the rule that mesh text is printed only through its sinks. The scanners are
//! line-oriented and std-only.

use std::path::{Path, PathBuf};

const README: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/README.md"));

const SCOPE_NAME: &str = "SCOPE: Session Coordination & Presence Exchange";
const SCOPE_TAGLINE: &str = "SCOPE is a peer protocol by which running LLM sessions announce presence, share status, and exchange messages on their owners' behalf, over Reticulum, without a broker.";

/// Splits `line` into (prose, code span) pairs; the last pair's span is empty.
fn split_spans(line: &str) -> Vec<(&str, &str)> {
    let mut parts = Vec::new();
    let mut rest = line;
    while let Some(open) = rest.find('`') {
        let Some(close) = rest[open + 1..].find('`') else {
            break;
        };
        parts.push((&rest[..open], &rest[open + 1..open + 1 + close]));
        rest = &rest[open + close + 2..];
    }
    parts.push((rest, ""));
    parts
}

fn strip_spans(line: &str) -> String {
    let parts = split_spans(line);
    let mut out = String::with_capacity(line.len());
    for (index, (prose, _)) in parts.iter().enumerate() {
        out.push_str(prose);
        if index + 1 < parts.len() {
            out.push(' ');
        }
    }
    out
}

fn is_word_boundary(byte: Option<&u8>) -> bool {
    byte.is_none_or(|b| !(b.is_ascii_alphanumeric() || *b == b'_'))
}

/// Every `.rs` file under `dir`, this file excepted: its fixtures name identifiers that exist
/// nowhere else, and the scanners below must not read this file's own fixtures.
fn rust_files(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let guard = Path::new(file!()).file_name();
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") && path.file_name() != guard {
                files.push(path);
            }
        }
    }
    Ok(files)
}

/// Each `.rs` file under `root/src` as its `/`-joined path relative to `root` and its
/// contents, as `rust_files` walks it.
fn rust_source_files(root: &Path) -> std::io::Result<Vec<(String, String)>> {
    rust_files_under(root, "src")
}

/// Each `.rs` file under `root/<dir>` as its `/`-joined path relative to `root` and its
/// contents, as `rust_files` walks it.
fn rust_files_under(root: &Path, dir: &str) -> std::io::Result<Vec<(String, String)>> {
    rust_files(&root.join(dir))?
        .into_iter()
        .map(|path| {
            Ok((
                crate::source_scan::relative_to(root, &path),
                std::fs::read_to_string(&path)?,
            ))
        })
        .collect()
}

// Redundant under a test-only module, but `request/tests.rs` splits production code from tests
// at exactly this marker when it counts the sites that name a refusal code.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::mesh_config::{
        DEFAULT_ENVOY_MEMORY_MAX_BYTES, DEFAULT_ENVOY_MEMORY_MAX_PER_IDENTITY,
        DEFAULT_ENVOY_MEMORY_MAX_SESSIONS, DEFAULT_ENVOY_MEMORY_MAX_TURNS,
        DEFAULT_ENVOY_MEMORY_TTL_HOURS, DEFAULT_FETCH_MAX_BYTES, DEFAULT_INLINE_MAX_BYTES,
        DEFAULT_PEER_MAX_CONCURRENT, DEFAULT_PEER_MAX_MESSAGES_PER_HOUR,
        DEFAULT_PEER_MAX_TOKENS_PER_HOUR, MAX_FETCH_FILE_BYTES, MAX_INLINE_FILE_TOTAL,
    };
    use crate::config::mesh_envoy::ENVOY_RUN_TIMEOUT_SECS;
    use crate::function::mesh::FETCH_INLINE_TEXT_MAX_BYTES;
    use crate::mesh::message::{MAX_PARTS, MAX_PARTS_BYTES};
    use crate::mesh::request::{MAX_FETCH_RESPONSE_BYTES, RefusalCode, RequestId, ResponseFrame};
    use crate::mesh::{
        access, announce, artifact_grants, card, envoy_sessions, file_share, grants, identity,
        knock, knocks, limits, message, node, peers, pending, propagation, propagation_fetch,
        propagation_nodes, protocol, request, shares, trust, wire_path,
    };
    use crate::source_scan::{self, needles};
    use lxmf_core::constants::{FIELD_CUSTOM_DATA, FIELD_CUSTOM_TYPE};
    use rmpv::Value;
    use rns_transport::hash::ADDRESS_HASH_SIZE;
    use rns_transport::resource::MAX_EFFICIENT_SIZE;
    use std::time::Duration;

    const EXPECTED_LITERALS: &str = r#"1,1,10,16,262144,"/knock","/status","/message",30,10,20,16,0xf0,0xf1,0xf3,0xf4,0xf5,0xf6,0xfd,0xfe,"SCOPE",64,300,4,3600,60,3660,3,5,10980,7320,1024,"scope.knock/1",200,15,10,256,3,600,16,256,16,1,0,1,2,64,280,64,64,280,"scope.peer/1",1,120,4000,64,4096,8,15,10,604800,256,3600,120,256,1,60,100000,120,26,60,2,60,1024,64,240,131072,112,4096,15552000,4096,86400,3,3660,256,0,32,86400,0xfb,0xfc,8,64,256,64,8,2,2,2,2,1,2,1,1,8,106496,98304,65536,"/list","/fetch",1024,64,1000,200,100000,64,2048,120,4194304,4194304,4198400,200,16,32,64,"/access","scope.access/1",16,500,5,900,1,1,1,1,16,32768,1048575,4096,1,1,256,16,40,65536,168,3600,86400,2,5"#;

    fn expected_constants() -> Vec<(&'static str, String)> {
        let secs = |d: Duration| d.as_secs().to_string();
        let quoted = |s: &str| format!("{s:?}");
        let byte = |v: u8| format!("0x{v:02x}");
        let code = |c: RefusalCode| byte(c as u8);
        vec![
            (
                "MESH_PROTOCOL_VERSION",
                protocol::MESH_PROTOCOL_VERSION.to_string(),
            ),
            (
                "MESH_PROTOCOL_MIN_SUPPORTED",
                protocol::MESH_PROTOCOL_MIN_SUPPORTED.to_string(),
            ),
            ("NAME_HASH_LEN", request::NAME_HASH_LEN.to_string()),
            ("ADDRESS_HASH_SIZE", ADDRESS_HASH_SIZE.to_string()),
            (
                "MAX_REQUEST_PAYLOAD_BYTES",
                request::MAX_REQUEST_PAYLOAD_BYTES.to_string(),
            ),
            ("KNOCK_PATH", quoted(request::KNOCK_PATH)),
            ("STATUS_PATH", quoted(request::STATUS_PATH)),
            ("MESSAGE_PATH", quoted(request::MESSAGE_PATH)),
            (
                "DEFAULT_REQUEST_TIMEOUT",
                secs(request::DEFAULT_REQUEST_TIMEOUT),
            ),
            ("DEFAULT_LINK_TIMEOUT", secs(request::DEFAULT_LINK_TIMEOUT)),
            ("HANDLER_TIMEOUT", secs(request::HANDLER_TIMEOUT)),
            (
                "MAX_CONCURRENT_INBOUND_REQUESTS",
                request::MAX_CONCURRENT_INBOUND_REQUESTS.to_string(),
            ),
            ("RefusalCode::NoIdentity", code(RefusalCode::NoIdentity)),
            ("RefusalCode::NoAccess", code(RefusalCode::NoAccess)),
            ("RefusalCode::InvalidKey", code(RefusalCode::InvalidKey)),
            ("RefusalCode::InvalidData", code(RefusalCode::InvalidData)),
            ("RefusalCode::InvalidStamp", code(RefusalCode::InvalidStamp)),
            ("RefusalCode::Throttled", code(RefusalCode::Throttled)),
            ("RefusalCode::NotFound", code(RefusalCode::NotFound)),
            ("RefusalCode::Timeout", code(RefusalCode::Timeout)),
            (
                "ANNOUNCE_MAGIC",
                quoted(std::str::from_utf8(&announce::ANNOUNCE_MAGIC).unwrap()),
            ),
            (
                "MAX_DISPLAY_NAME_BYTES",
                announce::MAX_DISPLAY_NAME_BYTES.to_string(),
            ),
            (
                "REANNOUNCE_FLOOR_SECS",
                announce::REANNOUNCE_FLOOR_SECS.to_string(),
            ),
            (
                "RECONNECT_GREETINGS_PER_HOUR",
                announce::RECONNECT_GREETINGS_PER_HOUR.to_string(),
            ),
            ("HEARTBEAT_SECS", announce::HEARTBEAT_SECS.to_string()),
            (
                "HEARTBEAT_SLACK_SECS",
                announce::HEARTBEAT_SLACK_SECS.to_string(),
            ),
            (
                "HEARTBEAT_PERIOD_SECS",
                announce::HEARTBEAT_PERIOD_SECS.to_string(),
            ),
            (
                "PEER_MISSED_HEARTBEATS_BEFORE_AGE_OUT",
                announce::PEER_MISSED_HEARTBEATS_BEFORE_AGE_OUT.to_string(),
            ),
            ("PATH_REQUEST_TIMEOUT", secs(announce::PATH_REQUEST_TIMEOUT)),
            ("PEER_TTL", secs(peers::PEER_TTL)),
            ("PEER_STALE_AFTER", secs(peers::PEER_STALE_AFTER)),
            (
                "PEER_TABLE_MAX_ENTRIES",
                peers::PEER_TABLE_MAX_ENTRIES.to_string(),
            ),
            ("KNOCK_TYPE", quoted(knock::KNOCK_TYPE)),
            (
                "KNOCK_INTRO_MAX_CHARS",
                knocks::KNOCK_INTRO_MAX_CHARS.to_string(),
            ),
            ("KNOCK_REQUEST_TIMEOUT", secs(knock::KNOCK_REQUEST_TIMEOUT)),
            ("KNOCK_LINK_TIMEOUT", secs(knock::KNOCK_LINK_TIMEOUT)),
            (
                "KNOCK_GATE_MAX_IDENTITIES",
                knock::KNOCK_GATE_MAX_IDENTITIES.to_string(),
            ),
            ("KNOCK_BUCKET_BURST", knock::KNOCK_BUCKET_BURST.to_string()),
            (
                "KNOCK_BUCKET_REFILL_INTERVAL",
                secs(knock::KNOCK_BUCKET_REFILL_INTERVAL),
            ),
            (
                "KNOCK_DROPS_REMEMBERED",
                knock::KNOCK_DROPS_REMEMBERED.to_string(),
            ),
            (
                "KNOCK_CACHE_MAX_ENTRIES",
                knocks::KNOCK_CACHE_MAX_ENTRIES.to_string(),
            ),
            (
                "KNOCK_CACHE_MAX_PER_IDENTITY",
                knocks::KNOCK_CACHE_MAX_PER_IDENTITY.to_string(),
            ),
            ("STATUS_CARD_VERSION", card::STATUS_CARD_VERSION.to_string()),
            ("STATE_UNKNOWN", card::STATE_UNKNOWN.to_string()),
            ("STATE_IDLE", card::STATE_IDLE.to_string()),
            ("STATE_WORKING", card::STATE_WORKING.to_string()),
            (
                "DISPLAY_NAME_MAX_CHARS",
                card::DISPLAY_NAME_MAX_CHARS.to_string(),
            ),
            ("OBJECTIVE_MAX_CHARS", card::OBJECTIVE_MAX_CHARS.to_string()),
            ("REPO_NAME_MAX_CHARS", card::REPO_NAME_MAX_CHARS.to_string()),
            ("BRANCH_MAX_CHARS", card::BRANCH_MAX_CHARS.to_string()),
            ("TODO_GOAL_MAX_CHARS", card::TODO_GOAL_MAX_CHARS.to_string()),
            ("PEER_MESSAGE_TYPE", quoted(message::PEER_MESSAGE_TYPE)),
            ("PEER_WIRE_VERSION", message::PEER_WIRE_VERSION.to_string()),
            (
                "PEER_TITLE_MAX_CHARS",
                message::PEER_TITLE_MAX_CHARS.to_string(),
            ),
            (
                "PEER_CONTENT_MAX_CHARS",
                message::PEER_CONTENT_MAX_CHARS.to_string(),
            ),
            ("PEER_ID_MAX_CHARS", message::PEER_ID_MAX_CHARS.to_string()),
            (
                "PEER_FIELDS_MAX_BYTES",
                message::PEER_FIELDS_MAX_BYTES.to_string(),
            ),
            (
                "PEER_FIELDS_MAX_DEPTH",
                message::PEER_FIELDS_MAX_DEPTH.to_string(),
            ),
            ("PEER_REQUEST_TIMEOUT", secs(message::PEER_REQUEST_TIMEOUT)),
            ("PEER_LINK_TIMEOUT", secs(message::PEER_LINK_TIMEOUT)),
            ("PENDING_TTL", secs(pending::PENDING_TTL)),
            (
                "PENDING_MAX_ENTRIES",
                pending::PENDING_MAX_ENTRIES.to_string(),
            ),
            ("PEER_WINDOW", secs(limits::PEER_WINDOW)),
            (
                "PEER_RETRY_AFTER_CAPACITY",
                secs(limits::PEER_RETRY_AFTER_CAPACITY),
            ),
            (
                "PEER_LIMITS_MAX_IDENTITIES",
                limits::PEER_LIMITS_MAX_IDENTITIES.to_string(),
            ),
            (
                "DEFAULT_PEER_MAX_CONCURRENT",
                DEFAULT_PEER_MAX_CONCURRENT.to_string(),
            ),
            (
                "DEFAULT_PEER_MAX_MESSAGES_PER_HOUR",
                DEFAULT_PEER_MAX_MESSAGES_PER_HOUR.to_string(),
            ),
            (
                "DEFAULT_PEER_MAX_TOKENS_PER_HOUR",
                DEFAULT_PEER_MAX_TOKENS_PER_HOUR.to_string(),
            ),
            ("ENVOY_RUN_TIMEOUT_SECS", ENVOY_RUN_TIMEOUT_SECS.to_string()),
            (
                "MAX_ACCEPTED_STAMP_COST",
                propagation::MAX_ACCEPTED_STAMP_COST.to_string(),
            ),
            (
                "PROPAGATION_TRANSFER_TIMEOUT",
                secs(propagation::PROPAGATION_TRANSFER_TIMEOUT),
            ),
            (
                "PROPAGATION_REJECT_WINDOW",
                secs(propagation::PROPAGATION_REJECT_WINDOW),
            ),
            (
                "FETCH_REQUEST_TIMEOUT",
                secs(propagation_fetch::FETCH_REQUEST_TIMEOUT),
            ),
            (
                "MAX_LISTED_IDS",
                propagation_fetch::MAX_LISTED_IDS.to_string(),
            ),
            (
                "MAX_WANTS_PER_FETCH",
                propagation_fetch::MAX_WANTS_PER_FETCH.to_string(),
            ),
            (
                "FETCH_TRANSFER_LIMIT_KB",
                propagation_fetch::FETCH_TRANSFER_LIMIT_KB.to_string(),
            ),
            (
                "MAX_FETCHED_MESSAGE_BYTES",
                propagation_fetch::MAX_FETCHED_MESSAGE_BYTES.to_string(),
            ),
            (
                "MIN_FETCHED_MESSAGE_BYTES",
                propagation_fetch::MIN_FETCHED_MESSAGE_BYTES.to_string(),
            ),
            (
                "DEDUP_CAPACITY",
                propagation_fetch::DEDUP_CAPACITY.to_string(),
            ),
            ("DEDUP_HORIZON", secs(propagation_fetch::DEDUP_HORIZON)),
            ("BODY_DEDUP_CAPACITY", node::BODY_DEDUP_CAPACITY.to_string()),
            ("BODY_DEDUP_HORIZON", secs(node::BODY_DEDUP_HORIZON)),
            (
                "MAX_UNKNOWN_SOURCE_DEFERRALS",
                propagation_fetch::MAX_UNKNOWN_SOURCE_DEFERRALS.to_string(),
            ),
            (
                "UNKNOWN_SOURCE_DEFERRAL_HORIZON",
                secs(propagation_fetch::UNKNOWN_SOURCE_DEFERRAL_HORIZON),
            ),
            (
                "MAX_DEFERRED_IDS",
                propagation_fetch::MAX_DEFERRED_IDS.to_string(),
            ),
            (
                "REQUIRED_DELIVERY_STAMP_COST",
                propagation_fetch::REQUIRED_DELIVERY_STAMP_COST.to_string(),
            ),
            (
                "PROPAGATION_NODE_TABLE_MAX_ENTRIES",
                propagation_nodes::PROPAGATION_NODE_TABLE_MAX_ENTRIES.to_string(),
            ),
            (
                "PROPAGATION_NODE_TTL",
                secs(propagation_nodes::PROPAGATION_NODE_TTL),
            ),
            ("FIELD_CUSTOM_TYPE", byte(FIELD_CUSTOM_TYPE)),
            ("FIELD_CUSTOM_DATA", byte(FIELD_CUSTOM_DATA)),
            ("LOGGED_HASH_CHARS", request::LOGGED_HASH_CHARS.to_string()),
            (
                "PEER_INBOX_CAPACITY",
                message::PEER_INBOX_CAPACITY.to_string(),
            ),
            (
                "INBOUND_MAX_ENTRIES",
                pending::INBOUND_MAX_ENTRIES.to_string(),
            ),
            (
                "KNOCK_QUEUE_CAPACITY",
                knock::KNOCK_QUEUE_CAPACITY.to_string(),
            ),
            (
                "ENVOY_QUEUE_MAX",
                crate::config::mesh_envoy::ENVOY_QUEUE_MAX.to_string(),
            ),
            ("TRUST_FILE_VERSION", trust::TRUST_FILE_VERSION.to_string()),
            (
                "KNOCK_RECORD_VERSION",
                knocks::KNOCK_RECORD_VERSION.to_string(),
            ),
            (
                "PENDING_RECORD_VERSION",
                pending::PENDING_RECORD_VERSION.to_string(),
            ),
            (
                "INBOUND_RECORD_VERSION",
                pending::INBOUND_RECORD_VERSION.to_string(),
            ),
            (
                "PREDECESSOR_RECORD_VERSION",
                identity::PREDECESSOR_RECORD_VERSION.to_string(),
            ),
            ("PEER_TABLE_VERSION", peers::PEER_TABLE_VERSION.to_string()),
            (
                "PROPAGATION_STORE_VERSION",
                propagation_fetch::PROPAGATION_STORE_VERSION.to_string(),
            ),
            (
                "PROPAGATION_NODE_TABLE_VERSION",
                propagation_nodes::PROPAGATION_NODE_TABLE_VERSION.to_string(),
            ),
            ("MAX_PARTS", MAX_PARTS.to_string()),
            ("MAX_PARTS_BYTES", MAX_PARTS_BYTES.to_string()),
            ("MAX_INLINE_FILE_TOTAL", MAX_INLINE_FILE_TOTAL.to_string()),
            (
                "DEFAULT_INLINE_MAX_BYTES",
                DEFAULT_INLINE_MAX_BYTES.to_string(),
            ),
            ("LIST_PATH", quoted(request::LIST_PATH)),
            ("FETCH_PATH", quoted(request::FETCH_PATH)),
            (
                "WIRE_PATH_MAX_BYTES",
                wire_path::WIRE_PATH_MAX_BYTES.to_string(),
            ),
            (
                "WIRE_PATH_MAX_SEGMENTS",
                wire_path::WIRE_PATH_MAX_SEGMENTS.to_string(),
            ),
            ("LIST_PAGE_SIZE", shares::LIST_PAGE_SIZE.to_string()),
            ("ALL_LIST_ROWS", shares::ALL_LIST_ROWS.to_string()),
            (
                "DEFAULT_LIST_WALK_BOUND",
                shares::DEFAULT_LIST_WALK_BOUND.to_string(),
            ),
            ("CURSOR_MAX_BYTES", file_share::CURSOR_MAX_BYTES.to_string()),
            (
                "LIST_PAGE_HEADROOM",
                file_share::LIST_PAGE_HEADROOM.to_string(),
            ),
            (
                "FILE_FETCH_REQUEST_TIMEOUT",
                secs(file_share::FILE_FETCH_REQUEST_TIMEOUT),
            ),
            (
                "DEFAULT_FETCH_MAX_BYTES",
                DEFAULT_FETCH_MAX_BYTES.to_string(),
            ),
            ("MAX_FETCH_FILE_BYTES", MAX_FETCH_FILE_BYTES.to_string()),
            (
                "MAX_FETCH_RESPONSE_BYTES",
                MAX_FETCH_RESPONSE_BYTES.to_string(),
            ),
            ("ABOUT_MAX_CHARS", card::ABOUT_MAX_CHARS.to_string()),
            ("CAPS_MAX_ENTRIES", card::CAPS_MAX_ENTRIES.to_string()),
            ("CAP_MAX_CHARS", card::CAP_MAX_CHARS.to_string()),
            ("NAME_MAX_CHARS", card::NAME_MAX_CHARS.to_string()),
            ("ACCESS_PATH", quoted(request::ACCESS_PATH)),
            ("ACCESS_TYPE", quoted(access::ACCESS_TYPE)),
            ("ACCESS_MAX_PATHS", access::ACCESS_MAX_PATHS.to_string()),
            (
                "ACCESS_REASON_MAX_CHARS",
                access::ACCESS_REASON_MAX_CHARS.to_string(),
            ),
            (
                "ACCESS_MAX_PENDING_PER_IDENTITY",
                access::ACCESS_MAX_PENDING_PER_IDENTITY.to_string(),
            ),
            ("DEFAULT_GRANT_TTL", secs(grants::DEFAULT_GRANT_TTL)),
            (
                "SHARES_FILE_VERSION",
                shares::SHARES_FILE_VERSION.to_string(),
            ),
            (
                "GRANT_RECORD_VERSION",
                grants::GRANT_RECORD_VERSION.to_string(),
            ),
            (
                "ARTIFACT_GRANT_RECORD_VERSION",
                artifact_grants::ARTIFACT_GRANT_RECORD_VERSION.to_string(),
            ),
            ("DEFAULT_GRANT_USES", grants::DEFAULT_GRANT_USES.to_string()),
            ("GRANT_MAX_PATHS", grants::GRANT_MAX_PATHS.to_string()),
            (
                "FETCH_INLINE_TEXT_MAX_BYTES",
                FETCH_INLINE_TEXT_MAX_BYTES.to_string(),
            ),
            ("MAX_EFFICIENT_SIZE", MAX_EFFICIENT_SIZE.to_string()),
            (
                "PRESENCE_SURFACED_CAP",
                trust::PRESENCE_SURFACED_CAP.to_string(),
            ),
            (
                "ENVOY_SESSION_VERSION",
                envoy_sessions::ENVOY_SESSION_VERSION.to_string(),
            ),
            (
                "ENVOY_SESSION_INDEX_VERSION",
                envoy_sessions::ENVOY_SESSION_INDEX_VERSION.to_string(),
            ),
            (
                "DEFAULT_ENVOY_MEMORY_MAX_SESSIONS",
                DEFAULT_ENVOY_MEMORY_MAX_SESSIONS.to_string(),
            ),
            (
                "DEFAULT_ENVOY_MEMORY_MAX_PER_IDENTITY",
                DEFAULT_ENVOY_MEMORY_MAX_PER_IDENTITY.to_string(),
            ),
            (
                "DEFAULT_ENVOY_MEMORY_MAX_TURNS",
                DEFAULT_ENVOY_MEMORY_MAX_TURNS.to_string(),
            ),
            (
                "DEFAULT_ENVOY_MEMORY_MAX_BYTES",
                DEFAULT_ENVOY_MEMORY_MAX_BYTES.to_string(),
            ),
            (
                "DEFAULT_ENVOY_MEMORY_TTL_HOURS",
                DEFAULT_ENVOY_MEMORY_TTL_HOURS.to_string(),
            ),
            (
                "STORE_STAMP_REFRESH_SECS",
                secs(envoy_sessions::STORE_STAMP_REFRESH),
            ),
            (
                "ENVOY_STORE_SWEEP_SECS",
                node::ENVOY_STORE_SWEEP_SECS.to_string(),
            ),
            ("FAREWELL_BUDGET_SECS", secs(message::FAREWELL_BUDGET)),
            (
                "SNAPSHOT_MIN_INTERVAL_SECS",
                secs(node::MESH_PROGRESS_MIN_INTERVAL),
            ),
        ]
    }

    #[test]
    fn rust_source_walker_reads_nested_files() {
        let files = rust_files_under(Path::new(env!("CARGO_MANIFEST_DIR")), "src/mesh").unwrap();
        let nested = files
            .iter()
            .find(|(path, _)| path == "src/mesh/request/tests.rs")
            .expect("src/mesh/request/tests.rs is listed");
        assert!(
            nested
                .1
                .contains("fn refusal_codes_round_trip_the_wire_and_reject_other_values")
        );
        assert!(
            !files.iter().any(|(path, _)| path == "src/mesh/pins.rs"),
            "the walk must skip this file so the scanners never read its fixtures"
        );
    }

    #[test]
    fn rust_source_file_lister_keys_each_file_by_its_crate_relative_path() {
        let files = rust_source_files(Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap();
        let mesh = files
            .iter()
            .find(|(path, _)| path == "src/mesh/mod.rs")
            .expect("src/mesh/mod.rs is listed");
        assert!(mesh.1.contains("fn destination_address"));
        assert!(files.iter().all(|(path, _)| path.starts_with("src/")));
        assert!(!files.iter().any(|(path, _)| path == "src/mesh/pins.rs"));
    }

    #[test]
    fn expected_constants_render_to_the_pinned_literal_sequence() {
        let rendered = expected_constants()
            .iter()
            .map(|(_, literal)| literal.as_str())
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(rendered, EXPECTED_LITERALS);
    }

    /// The README's mesh section opens with the protocol's name and tagline, then says what
    /// the reference implementation is and what "mesh" names.
    #[test]
    fn readme_mesh_section_leads_with_the_scope_name_tagline_and_reference_sentence() {
        let lines: Vec<&str> = README.lines().collect();
        let headings: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| **line == "### Mesh")
            .map(|(index, _)| index)
            .collect();
        assert_eq!(headings.len(), 1, "### Mesh headings at lines {headings:?}");
        let paragraph = lines[headings[0] + 1..]
            .iter()
            .skip_while(|line| line.trim().is_empty())
            .take_while(|line| !line.trim().is_empty())
            .copied()
            .collect::<Vec<&str>>()
            .join(" ");
        assert!(
            paragraph.starts_with(SCOPE_NAME),
            "the mesh section does not open with {SCOPE_NAME:?}: {paragraph:?}"
        );
        assert!(
            paragraph.contains(SCOPE_TAGLINE),
            "the mesh section lacks the tagline: {paragraph:?}"
        );
        let reference = "Coyote is the reference implementation of SCOPE, and \"mesh\" is Coyote's name for its SCOPE feature.";
        assert!(
            paragraph.contains(reference),
            "the mesh section lacks {reference:?}: {paragraph:?}"
        );
    }

    /// The README speaks the SCOPE wire vocabulary only: the pre-SCOPE announce magic and
    /// backtick-wrapped destination prefixes must not appear.
    /// The needles carry their backtick so file names like the log and config do not trip.
    #[test]
    fn readme_never_spells_the_pre_scope_wire_vocabulary() {
        let needles: Vec<String> = std::iter::once(needles::PRE_SCOPE_MAGIC.to_string())
            .chain(
                needles::PRE_SCOPE_NAMES
                    .iter()
                    .map(|name| format!("`{name}")),
            )
            .collect();
        let scan = |text: &str| -> Vec<String> {
            text.lines()
                .enumerate()
                .flat_map(|(index, line)| {
                    needles
                        .iter()
                        .filter(move |needle| line.contains(needle.as_str()))
                        .map(move |needle| format!("README.md:{}: spells {needle}", index + 1))
                })
                .collect()
        };
        let fixture = format!("fine line\nthe {} destination\n", needles[1]);
        let control = scan(&fixture);
        assert_eq!(
            control.len(),
            1,
            "the scan does not go red on a fixture: {control:?}"
        );
        let hits = scan(README);
        assert!(hits.is_empty(), "{}", hits.join("\n"));
    }

    /// The `mesh.fetch.max_bytes` row states the setting's range as numbers a user can
    /// compare against their own, and names no second limit under it: the setting alone
    /// bounds a served file.
    #[test]
    fn readme_fetch_row_names_max_bytes_alone() {
        let row = README
            .lines()
            .find(|line| line.starts_with("| `mesh.fetch.max_bytes`"))
            .expect("the README has a mesh.fetch.max_bytes row");
        let clause = format!("`1` to `{MAX_FETCH_FILE_BYTES}` (4 MiB)");
        assert!(
            row.contains(&clause),
            "the fetch row lacks {clause:?}: {row:?}"
        );
        for stale in ["min(max_bytes", "1 MiB", "ceiling", "SINGLE_SEGMENT"] {
            assert!(
                !row.contains(stale),
                "the fetch row still names a limit under the setting ({stale:?}): {row:?}"
            );
        }
    }

    mod envoy_model_row_tests {
        use super::*;

        const CONFIG_EXAMPLE: &str =
            include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/config.example.yaml"));
        const CONFIG_TEMPLATE: &str = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/config-template.yaml"
        ));
        const AGENT_EXAMPLE: &str = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/config.agent.example.yaml"
        ));

        /// The `envoy_model:` line and the comment lines that continue it.
        fn envoy_model_block(text: &str) -> Option<String> {
            let lines: Vec<&str> = text.lines().collect();
            let at = lines
                .iter()
                .position(|line| line.trim_start().starts_with("envoy_model:"))?;
            let continued = lines[at + 1..]
                .iter()
                .take_while(|line| line.trim_start().starts_with('#'));
            Some(
                std::iter::once(&lines[at])
                    .chain(continued)
                    .map(|line| line.trim())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        }

        /// The envoy model is one node-wide setting: the README row, the example config
        /// and the template say the same thing, and the agent example offers no
        /// per-agent override, since the envoy always runs as the built-in agent.
        #[test]
        fn the_envoy_model_is_one_mesh_setting_described_alike_everywhere() {
            let row = README
                .lines()
                .find(|line| line.starts_with("| `mesh.envoy_model`"))
                .expect("the README has a mesh.envoy_model row");
            let cells: Vec<&str> = row.split('|').map(str::trim).collect();
            assert_eq!(
                cells[1..4],
                [
                    "`mesh.envoy_model`",
                    "`null`",
                    "Model the envoy answers peers with; `null` uses the configured `model_id` (the envoy never follows a `.model` switch). Behaviour varies by model: if the default refuses or over-escalates, point this at a cheaper model or one from another provider",
                ],
                "{row}"
            );

            let example = envoy_model_block(CONFIG_EXAMPLE).expect("config.example.yaml");
            let template = envoy_model_block(CONFIG_TEMPLATE).expect("config-template.yaml");
            assert_eq!(example, template);
            for clause in [
                "envoy_model: null",
                "Model the envoy answers other sessions with",
                "null = the configured model_id",
                "the envoy never follows a `.model` switch",
                "if the default refuses or over-escalates",
            ] {
                assert!(example.contains(clause), "{clause:?} not in {example}");
            }
            assert_eq!(envoy_model_block(AGENT_EXAMPLE), None);
        }
    }

    /// The envoy memory file name for one (identity, sending destination, thread) is
    /// fixed by this vector: a change to the digest input would silently orphan every
    /// record on disk.
    #[test]
    fn envoy_session_key_is_the_truncated_sha256_of_identity_nul_destination_nul_thread() {
        let identity = "0123456789abcdef0123456789abcdef";
        let destination = "00112233445566778899aabbccddeeff";
        let key = envoy_sessions::session_key(identity, destination, "thread-one").unwrap();

        assert_eq!(key, "c30ed34cc8dcab685b1f6ed55ae34094");
        assert_eq!(key.len(), 32);
        assert!(
            key.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "{key}"
        );
        assert_ne!(
            key,
            envoy_sessions::session_key(identity, destination, "thread-two").unwrap()
        );
        assert_ne!(
            key,
            envoy_sessions::session_key(
                "fedcba9876543210fedcba9876543210",
                destination,
                "thread-one"
            )
            .unwrap()
        );
        assert_ne!(
            key,
            envoy_sessions::session_key(identity, "ffeeddccbbaa99887766554433221100", "thread-one")
                .unwrap()
        );
        assert_eq!(
            key,
            envoy_sessions::session_key(identity, &destination.to_ascii_uppercase(), "thread-one")
                .unwrap(),
            "the key digests the destination's bytes, not its spelling"
        );
        assert_eq!(
            envoy_sessions::session_key(identity, "not-a-hash", "thread-one"),
            None
        );
    }

    fn follows(line: &str, needle: &str, accept: impl Fn(&[u8]) -> bool) -> bool {
        line.match_indices(needle)
            .any(|(at, _)| accept(&line.as_bytes()[at + needle.len()..]))
    }

    /// `follows`, with the needle starting a word, so a `render_spec(s)` call is no citation.
    fn follows_word(line: &str, needle: &str, accept: impl Fn(&[u8]) -> bool) -> bool {
        let bytes = line.as_bytes();
        line.match_indices(needle).any(|(at, _)| {
            is_word_boundary(at.checked_sub(1).and_then(|before| bytes.get(before)))
                && accept(&bytes[at + needle.len()..])
        })
    }

    /// A line that cites a planning artefact (a task id, a lettered review criterion, a
    /// review round, a ruling, a commit, a letter-dash-number plan label in a comment)
    /// instead of the behaviour it tests, in any letter case. A label quoted inside a code
    /// span or a string literal is fixture input, not a citation (the lint tests feed such
    /// strings to their scanners on purpose), and a line that names the `ILLUSTRATIVE_IDS`
    /// list is the fixture that keeps one such id on purpose.
    fn cites_a_plan_label(line: &str) -> bool {
        if line.contains("ILLUSTRATIVE_IDS") {
            return false;
        }
        let line = line.to_ascii_lowercase();
        let task = "task-";
        let lettered = [
            "criterion",
            "acceptance",
            "spec",
            "usage probe",
            "amendment",
        ];
        let lettered_numbered = ["b-", "g-", "t-"];
        let rounds = ["probe, round ", "review round ", "criteria "];
        let ruling = "ruling ";
        let shorthand = "(r";
        let round_dash = "round-";
        let plain = ["plan criterion", "plan ruling", "user ruling"];
        let commit = [" fix", " commit"];
        let letter_in_parens = |rest: &[u8]| {
            rest.first() == Some(&b'(')
                && rest.get(1).is_some_and(u8::is_ascii_lowercase)
                && rest.get(2) == Some(&b')')
        };
        let after_optional_round = |rest: &[u8]| {
            let rest = match rest {
                [b' ', b'r', digits @ ..] if digits.first().is_some_and(u8::is_ascii_digit) => {
                    &digits[digits.iter().take_while(|b| b.is_ascii_digit()).count()..]
                }
                rest => rest,
            };
            letter_in_parens(rest.strip_prefix(b" ").unwrap_or(rest))
        };
        let after_a_short_hash = |before: &[u8]| {
            let hex = before
                .iter()
                .rev()
                .take_while(|b| b.is_ascii_hexdigit())
                .count();
            let token = &before[before.len() - hex..];
            (7..=40).contains(&hex)
                && token.iter().any(u8::is_ascii_digit)
                && before[..before.len() - hex]
                    .last()
                    .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_')
        };
        let round_shorthand = |rest: &[u8]| {
            let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
            let rest = &rest[digits..];
            digits > 0
                && (rest.first() == Some(&b')')
                    || rest.strip_prefix(b" ").is_some_and(letter_in_parens))
        };
        let ruling_shorthand_at_start = |text: &str| {
            let bytes = text.as_bytes();
            bytes.first() == Some(&b'r') && bytes.get(1).is_some_and(u8::is_ascii_digit) && {
                let digits = bytes[1..].iter().take_while(|b| b.is_ascii_digit()).count();
                bytes.get(1 + digits) == Some(&b':')
            }
        };
        let comment_text = line
            .trim_start()
            .strip_prefix("//")
            .map(|text| text.trim_start_matches('/').trim_start());
        let starts_with_digit = |rest: &[u8]| rest.first().is_some_and(u8::is_ascii_digit);
        let unquoted = without_quoted(&line);
        follows(&unquoted, task, starts_with_digit)
            || lettered
                .iter()
                .any(|needle| follows_word(&unquoted, needle, after_optional_round))
            || comment_text.is_some_and(|text| {
                lettered_numbered
                    .iter()
                    .any(|needle| follows_word(&without_quoted(text), needle, starts_with_digit))
            })
            || comment_text.is_some_and(|text| letter_in_parens(text.as_bytes()))
            || rounds
                .iter()
                .chain(std::iter::once(&ruling))
                .any(|needle| follows(&unquoted, needle, starts_with_digit))
            || plain.iter().any(|needle| unquoted.contains(needle))
            || comment_text.is_some_and(|text| follows(text, shorthand, round_shorthand))
            || comment_text.is_some_and(ruling_shorthand_at_start)
            || follows(&unquoted, round_dash, starts_with_digit)
            || commit.iter().any(|needle| {
                unquoted
                    .match_indices(needle)
                    .any(|(at, _)| after_a_short_hash(&unquoted.as_bytes()[..at]))
            })
    }

    /// `line` without its code spans and double-quoted segments. A quote escaped with a
    /// backslash does not close the segment, so a string that quotes another string is one
    /// segment.
    fn without_quoted(line: &str) -> String {
        let mut out = String::with_capacity(line.len());
        let mut rest = strip_spans(line);
        while let Some(open) = rest.find('"') {
            let bytes = rest.as_bytes();
            let mut at = open + 1;
            while at < bytes.len() && bytes[at] != b'"' {
                at += if bytes[at] == b'\\' { 2 } else { 1 };
            }
            if at >= bytes.len() {
                break;
            }
            out.push_str(&rest[..open]);
            out.push(' ');
            rest = rest[at + 1..].to_string();
        }
        out.push_str(&rest);
        out
    }

    #[test]
    fn plan_label_scanner_trips_each_shape_and_spares_prose() {
        // A fixture spelling a label that a line-oriented vocabulary lint flags is
        // assembled, so no line of this file spells one, as `hygiene_pins` spells its own
        // needles. Neither scan in this crate would read it: the walk skips this file and
        // the hygiene comment scan skips string literals. The plain ones are shapes only
        // this scanner flags: a bare enumerator and a commit hash.
        for hit in [
            ["// see TASK", "-118 for why"].concat(),
            ["// see task", "-118 for why"].concat(),
            ["#[allow(dead_code)] // TASK", "-12 adds the caller"].concat(),
            ["#[ignore] // TASK", "-14 fixes the flake"].concat(),
            ["todo!(); // TASK", "-15 fills it in"].concat(),
            ["/// Usage probe, criterion", " (b): the root"].concat(),
            ["/// Criterion", " (b): the root"].concat(),
            ["/// acceptance", " (c): the peer"].concat(),
            ["// the spec", "(a) says"].concat(),
            ["/// usage", " probe r2 (d): bare"].concat(),
            ["/// amendment", " (b) covers"].concat(),
            "/// (x) the second reply".to_string(),
            "// (a) the second reply".to_string(),
            ["// ruling", " 3 settled it"].concat(),
            ["// per the user", " ruling"].concat(),
            ["// ---- review", " round 2 ----"].concat(),
            ["// ---- usage probe,", " round 2 ----"].concat(),
            ["/// Plan", " criterion (f): at every cap"].concat(),
            ["// the plan", " ruling was"].concat(),
            ["/// usage", " probe r10 (b): the tenth"].concat(),
            ["// settled (R", "3): the reply"].concat(),
            ["// ---- usage probe (r", "4) ----"].concat(),
            ["// settled (r", "2 (b)): the reply"].concat(),
            ["// criteria", " 3+4 hold"].concat(),
            "// the 3a3d1d1 fix narrowed it".to_string(),
            "// after 0123456789abcdef0123456789abcdef01234567 commit".to_string(),
            ["// the preview prints first (B", "-40)"].concat(),
            ["/// g", "-12 covers the relay"].concat(),
            ["// per t", "-3 the cap holds"].concat(),
            ["// see B", "-7"].concat(),
            ["// R", "8: judged before anything is printed"].concat(),
            ["// r", "3: the peer refuses the reference"].concat(),
            ["// The round", "-3 README claimed"].concat(),
        ] {
            assert!(cites_a_plan_label(&hit), "{hit:?}");
        }
        for miss in [
            "// the TASK list is drained".to_string(),
            "// a criterion (the first) applies".to_string(),
            "// the rule (a) above".to_string(),
            "// a spec (RFC) is cited".to_string(),
            "// reviewed in round 2 of the audit".to_string(),
            "// the ruling stands".to_string(),
            "// a planned criterion is unmet".to_string(),
            "// B6 and G8 are hex here".to_string(),
            "// the R7 relay frames it".to_string(),
            "// the R7 relay (r7 for short) frames it".to_string(),
            "// r7 frames it".to_string(),
            "// round trip".to_string(),
            "// the relay (r7, lowercase on the wire) frames it".to_string(),
            "// Err(RequestError::Shutdown) ends it".to_string(),
            "assert_eq!(r1.len(), 2);".to_string(),
            "// 9f1c3b0e6d8a4f2b9c7e1a5d3b8f6c04 is a wire id".to_string(),
            "// a fix for the relay".to_string(),
            "// the cache fix narrowed it".to_string(),
            "// a defaced fix is reverted".to_string(),
            "// the criteria differ".to_string(),
            "// render_spec(s) builds the table".to_string(),
            ["// the rule quotes `// TASK", "-002` as its example"].concat(),
            ["let id = \"TASK", "-002\";"].concat(),
            ["const ILLUSTRATIVE_IDS: [&str; 1] = [\"TASK", "-002\"];"].concat(),
            "// the a1b2c3 hash names it".to_string(),
            "// sub-1 is the first child".to_string(),
            "// the b-tree is balanced".to_string(),
            "// t-shirt sizing".to_string(),
            ["let label = \"B", "-40\";"].concat(),
            ["  models: [{name: g", "-1}]"].concat(),
            ["/// Node A asks in thread `t", "-1`; node B answers"].concat(),
            ["\"// per ruling", " 3 this stays\","].concat(),
            ["\"Review Round", " 2 found it.\".to_string(),"].concat(),
            ["\"let title = \\\"TASK", "-99 in a string\\\";\","].concat(),
            ["code.push(\"// the plan", " ruling kept it\".to_string());"].concat(),
            ["\"/// criterion", " (b) quoted\","].concat(),
            "\"the 3a3d1d1 fix commit\",".to_string(),
        ] {
            assert!(!cites_a_plan_label(&miss), "{miss:?}");
        }
    }

    #[test]
    fn source_comments_cite_behaviour_not_plan_labels() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files: Vec<(String, String)> = rust_source_files(root).unwrap();
        files.extend(rust_files_under(root, "tests").unwrap());
        for reached in [
            "src/main.rs",
            "src/mesh/node.rs",
            "tests/mesh_autostart_repl.rs",
        ] {
            assert!(
                files.iter().any(|(path, _)| path == reached),
                "the scan does not reach {reached}: {} files read",
                files.len()
            );
        }
        let hits: Vec<String> = files
            .iter()
            .flat_map(|(path, source)| {
                source
                    .lines()
                    .enumerate()
                    .filter(|(_, line)| cites_a_plan_label(line))
                    .map(move |(index, line)| format!("{path}:{}: {}", index + 1, line.trim()))
            })
            .collect();
        assert!(
            hits.is_empty(),
            "code comments describe behaviour; say the behaviour instead of a plan label:\n{}",
            hits.join("\n")
        );
    }

    /// A module of the crate, as the directory declaring it and its name, so a pin keyed
    /// by it reads `<dir>/<name>.rs` and every file under `<dir>/<name>/`, and a function
    /// moved into a child file of its module is still the one the pin reads.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
    enum Module {
        ReplMesh,
        ReplPrinter,
        Render,
        MeshAccess,
        MeshFileShare,
        MeshKnock,
        MeshNode,
        MeshNotify,
        MeshPending,
        MeshShares,
    }

    impl Module {
        /// The components of the declaring directory under the crate root, and the name.
        fn key(self) -> (&'static [&'static str], &'static str) {
            const REPL: &[&str] = &["src", "repl"];
            const MESH: &[&str] = &["src", "mesh"];
            match self {
                Self::ReplMesh => (REPL, "mesh"),
                Self::ReplPrinter => (REPL, "printer"),
                Self::Render => (&["src"], "render"),
                Self::MeshAccess => (MESH, "access"),
                Self::MeshFileShare => (MESH, "file_share"),
                Self::MeshKnock => (MESH, "knock"),
                Self::MeshNode => (MESH, "node"),
                Self::MeshNotify => (MESH, "notify"),
                Self::MeshPending => (MESH, "pending"),
                Self::MeshShares => (MESH, "shares"),
            }
        }

        /// The module's files in the crate at `root`.
        fn files(self, root: &Path) -> Vec<PathBuf> {
            let (dir, name) = self.key();
            let dir = dir
                .iter()
                .fold(root.to_path_buf(), |dir, part| dir.join(part));
            source_scan::module_files(&dir, name)
        }

        fn label(self) -> String {
            let (dir, name) = self.key();
            format!("{}/{name}", dir.join("/"))
        }
    }

    /// The one production `fn name` in `module` of the crate at `root`. A module that
    /// defines the name in no file or in several is an error naming every candidate, so
    /// the pin fails rather than reading the wrong definition.
    fn resolve(root: &Path, module: Module, name: &str) -> Result<source_scan::Function, String> {
        let files = module.files(root);
        let roots: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
        let mut found = source_scan::function_definitions_named(name, &roots);
        match found.len() {
            1 => Ok(found.remove(0)),
            0 => Err(format!("{}: no `fn {name}`", module.label())),
            count => Err(format!(
                "{}: `fn {name}` is defined {count} times: {}",
                module.label(),
                found
                    .iter()
                    .map(|function| format!(
                        "{}:{}",
                        source_scan::relative_to(root, &function.path),
                        function.line
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }

    /// A function keeps resolving when it moves from a module's file into a child file
    /// under the module's directory, and a second definition anywhere in the module is
    /// an error rather than a pick.
    #[test]
    fn a_module_keyed_function_resolves_wherever_it_lives_in_its_module() {
        let tmp = crate::mesh::test_support::TempDir::new("pins-resolve");
        let mover = "pub(crate) fn mover() {\n    tick();\n}\n";
        let write = |files: &[(&[&str], &str)]| {
            let src = tmp.path.join("src");
            if src.exists() {
                std::fs::remove_dir_all(&src).unwrap();
            }
            for (parts, contents) in files {
                let path = parts
                    .iter()
                    .fold(tmp.path.clone(), |dir, part| dir.join(part));
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, contents).unwrap();
            }
        };
        let resolved = |module: Module| {
            resolve(&tmp.path, module, "mover").map(|function| {
                (
                    source_scan::relative_to(&tmp.path, &function.path),
                    function.line,
                    function.text,
                )
            })
        };
        let stays = format!("fn stays() {{}}\n{mover}");
        for (module, parent, child) in [
            (
                Module::ReplMesh,
                ["src", "repl", "mesh.rs"],
                ["src", "repl", "mesh", "child.rs"],
            ),
            (
                Module::MeshNode,
                ["src", "mesh", "node.rs"],
                ["src", "mesh", "node", "child.rs"],
            ),
        ] {
            let (parent, child) = (&parent[..], &child[..]);
            let expected_text = mover.trim_end().to_string();
            write(&[(parent, stays.as_str())]);
            assert_eq!(
                resolved(module),
                Ok((parent.join("/"), 2, expected_text.clone()))
            );
            write(&[(parent, "mod child;\nfn stays() {}\n"), (child, mover)]);
            assert_eq!(
                resolved(module),
                Ok((child.join("/"), 1, expected_text.clone()))
            );
            write(&[(parent, stays.as_str()), (child, mover)]);
            let ambiguous = resolved(module).unwrap_err();
            assert_eq!(
                ambiguous,
                format!(
                    "{}: `fn mover` is defined 2 times: {}:2, {}:1",
                    module.label(),
                    parent.join("/"),
                    child.join("/")
                )
            );
            write(&[(parent, "fn stays() {}\n")]);
            assert_eq!(
                resolved(module).unwrap_err(),
                format!("{}: no `fn mover`", module.label())
            );
        }
    }

    mod mesh_text_sinks {
        use super::*;
        use std::collections::BTreeMap;

        /// The functions that put mesh text on the terminal or render it for one, by
        /// module: `MeshOutput::say` and `MeshOutput::warn` and the two path sinks of the
        /// REPL's mesh module, the prompt printer, the stderr notifier, the span renderer
        /// every line those two print goes through, and the REPL's two error printers. Each
        /// must call a renderer unless it is an unrendered sink.
        const SINKS: [(Module, &str); 9] = [
            (Module::ReplMesh, "say"),
            (Module::ReplMesh, "warn"),
            (Module::ReplMesh, "out_path_text"),
            (Module::ReplMesh, "err_path_text"),
            (Module::ReplPrinter, "notify"),
            (Module::MeshNotify, "notify"),
            (Module::MeshNotify, "render_span"),
            (Module::Render, "render_error"),
            (Module::Render, "render_command_error"),
        ];

        /// Sinks that print byte for byte, each with the reason it must not render hints.
        const UNRENDERED_SINKS: [(Module, &str, &str); 3] = [
            (
                Module::ReplMesh,
                "out_path_text",
                "prints paths and share patterns, and `.vault` would become `/vault`",
            ),
            (
                Module::ReplMesh,
                "err_path_text",
                "the stderr twin of out_path_text, for refusals that quote patterns",
            ),
            (
                Module::Render,
                "render_error",
                "prints errors raised outside the mesh verb, which carry no mesh hint",
            ),
        ];

        const RENDERERS: [&str; 4] = [
            "render_hints",
            "render_notification_lines",
            "command_error_text",
            ".render(live_prefix())",
        ];

        const PRINT_MACROS: [&str; 5] = [
            "println!",
            "eprintln!",
            "print!",
            "eprint!",
            "render_error(",
        ];

        pub(super) fn at_word_boundary<'a>(
            code: &'a str,
            needle: &'a str,
        ) -> impl Iterator<Item = usize> + 'a {
            code.match_indices(needle)
                .filter(|(at, _)| is_word_boundary(code.as_bytes()[..*at].last()))
                .map(|(at, _)| at)
        }

        /// A print macro, `render_error`, or a `write!`/`writeln!` whose target is a
        /// stdout or stderr handle; or a stdout or stderr handle acquired or imported,
        /// since an alias of one prints past every check above. Asking a handle whether
        /// it is a terminal prints nothing.
        fn prints_directly(code: &str) -> bool {
            PRINT_MACROS
                .iter()
                .any(|needle| at_word_boundary(code, needle).next().is_some())
                || ["write!(", "writeln!("].iter().any(|needle| {
                    at_word_boundary(code, needle).any(|at| {
                        let target = code[at + needle.len()..].split(',').next().unwrap_or("");
                        target.contains("stdout") || target.contains("stderr")
                    })
                })
                || ["stdout", "stderr"].iter().any(|handle| {
                    at_word_boundary(code, handle).any(|at| {
                        let rest = &code[at + handle.len()..];
                        let named =
                            !rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
                        let acquired =
                            rest.starts_with("()") && !rest.starts_with("().is_terminal()");
                        acquired || (named && code.starts_with("use "))
                    })
                })
        }

        /// The name of the function `code` opens, when it opens one with a body.
        fn fn_name(code: &str) -> Option<&str> {
            if code.ends_with(';') {
                return None;
            }
            let rest = code
                .trim_start_matches("pub(crate) ")
                .trim_start_matches("pub(super) ")
                .trim_start_matches("pub ")
                .trim_start_matches("async ")
                .strip_prefix("fn ")?;
            rest.split(['(', '<']).next()
        }

        /// Every direct print in the production `lines` of the file at `path` outside a
        /// sink, and every sink without a renderer call that is not an unrendered sink;
        /// plus the sinks among `sinks` the file defines. A sink is a free function or a
        /// method one level into an `impl`.
        fn scan(
            path: &str,
            lines: &[String],
            sinks: &[(Module, &'static str)],
        ) -> (Vec<String>, Vec<(Module, &'static str)>) {
            let mut hits = Vec::new();
            let mut rendered: BTreeMap<(Module, &str), bool> = BTreeMap::new();
            let mut item: Option<((Module, &str), usize)> = None;
            let mut opened_write = String::new();
            for (index, line) in lines.iter().enumerate() {
                let code = line.trim_start();
                let indent = line.len() - code.len();
                if let Some((_, open)) = item
                    && indent == open
                    && code.starts_with('}')
                {
                    item = None;
                    continue;
                }
                if item.is_none() && (indent == 0 || indent == 4) {
                    let sink = fn_name(code)
                        .and_then(|name| sinks.iter().find(|(_, sink)| *sink == name))
                        .map(|sink| (*sink, indent));
                    if let Some((found, _)) = sink {
                        rendered.entry(found).or_insert(false);
                        item = sink;
                        continue;
                    }
                }
                // rustfmt puts a long `writeln!(` target on the next line, so an opened
                // call is read together with the line after it.
                let joined = format!("{opened_write}{code}");
                opened_write.clear();
                let code = code.trim_end();
                if code.ends_with("write!(") || code.ends_with("writeln!(") {
                    opened_write = code.to_string();
                    continue;
                }
                match item {
                    Some((sink, _)) if RENDERERS.iter().any(|r| code.contains(r)) => {
                        rendered.insert(sink, true);
                    }
                    Some(_) => {}
                    None if prints_directly(&joined) => {
                        hits.push(format!("{path}:{}: {code}", index + 1));
                    }
                    None => {}
                }
            }
            for ((module, name), rendered) in &rendered {
                let unrendered = UNRENDERED_SINKS
                    .iter()
                    .any(|(listed, sink, _)| listed == module && sink == name);
                if !rendered && !unrendered {
                    hits.push(format!("{path}: `{name}` prints without a renderer"));
                }
            }
            (hits, rendered.into_keys().collect())
        }

        #[test]
        fn sink_scanner_trips_each_shape_and_spares_the_sinks() {
            const REPL: Option<Module> = Some(Module::ReplMesh);
            const NOTIFY: Option<Module> = Some(Module::MeshNotify);
            const RENDER: Option<Module> = Some(Module::Render);
            let scan = |module: Option<Module>, source: &str| {
                let sinks: Vec<(Module, &str)> = SINKS
                    .iter()
                    .filter(|(listed, _)| Some(*listed) == module)
                    .copied()
                    .collect();
                scan("fixture.rs", &source_scan::production_lines(source), &sinks)
            };
            for (module, red, expected) in [
                (REPL, "fn show() {\n    println!(\"x\");\n}\n", 1),
                (REPL, "fn show() {\n    eprint!(\"x\");\n}\n", 1),
                (REPL, "fn show() {\n    let _ = 1; print!(\"x\");\n}\n", 1),
                (
                    REPL,
                    "fn show() {\n    let _ = writeln!(stderr, \"x\");\n}\n",
                    1,
                ),
                (
                    REPL,
                    "fn show() {\n    write!(std::io::stdout().lock(), \"x\").ok();\n}\n",
                    1,
                ),
                (
                    REPL,
                    "fn show() {\n    let _ = writeln!(\n        stderr,\n        \"x\"\n    );\n}\n",
                    1,
                ),
                (
                    REPL,
                    "fn show() {\n    let e = std::io::stderr();\n    let _ = e;\n}\n",
                    1,
                ),
                (
                    REPL,
                    "use std::io::stderr as quiet;\nfn show() {\n    let _ = quiet;\n}\n",
                    1,
                ),
                (REPL, "use std::io::{Write, stdout};\nfn show() {}\n", 1),
                (
                    REPL,
                    "fn show(err: Error) {\n    render_error(err);\n}\n",
                    1,
                ),
                (
                    REPL,
                    "fn show(err: Error) {\n    crate::render::render_error(err);\n}\n",
                    1,
                ),
                (
                    REPL,
                    "impl MeshOutput {\n    pub(crate) fn warn(self, text: &str) {\n        eprintln!(\"{text}\");\n    }\n}\n",
                    1,
                ),
                (
                    REPL,
                    "impl MeshOutput {\n    pub(super) fn say(self, text: &str) {\n        println!(\"{text}\");\n    }\n}\n",
                    1,
                ),
                (
                    REPL,
                    "impl MeshOutput {\n    fn say(self, text: &str) {\n        // .render(live_prefix()) is not called here\n        println!(\"{text}\");\n    }\n}\n",
                    1,
                ),
                (
                    REPL,
                    "impl MeshOutput {\n    fn say(self, text: &str) {\n        println!(\"{text}\"); // .render(live_prefix())\n    }\n}\n",
                    1,
                ),
                (
                    REPL,
                    "impl MeshOutput {\n    fn say(self, text: &str) {\n        println!(\"{text}\");\n    }\n}\nfn after() {\n    println!(\"y\");\n}\n",
                    2,
                ),
                (
                    NOTIFY,
                    "impl NotificationSink for StderrNotifier {\n    fn notify(&self, rendered: RenderedNotification) {\n        write_lines(&rendered.lines(), &mut std::io::stderr().lock());\n    }\n}\n",
                    1,
                ),
                (
                    None,
                    "impl Node {\n    fn say(&self) {\n        println!(\"x\");\n    }\n}\n",
                    1,
                ),
            ] {
                let (hits, _) = scan(module, red);
                assert_eq!(hits.len(), expected, "{red:?}: {hits:?}");
            }
            for (module, green) in [
                (
                    REPL,
                    "impl MeshOutput {\n    pub(crate) fn say(self, text: impl Into<NoticeText>) {\n        println!(\"{}\", text.into().render(live_prefix()));\n    }\n}\n",
                ),
                (
                    REPL,
                    "impl MeshOutput {\n    pub(super) fn warn(self, text: impl Into<NoticeText>) {\n        eprintln!(\"{}\", text.into().render(live_prefix()));\n    }\n}\n",
                ),
                (
                    REPL,
                    "pub(crate) fn out_path_text(text: &str) {\n    println!(\"{text}\");\n}\n",
                ),
                (
                    REPL,
                    "pub(crate) fn err_path_text(text: &str) {\n    eprintln!(\"{text}\");\n}\n",
                ),
                (
                    NOTIFY,
                    "impl NotificationSink for StderrNotifier {\n    fn notify(&self, rendered: RenderedNotification) {\n        let lines = rendered.render_notification_lines(self.prefix.load());\n        write_lines(&lines, &mut std::io::stderr().lock());\n    }\n}\n",
                ),
                (
                    NOTIFY,
                    "pub(crate) trait NotificationSink: Send + Sync {\n    fn notify(&self, rendered: RenderedNotification);\n}\n",
                ),
                (REPL, "/// `println!` is not called here\nfn quiet() {}\n"),
                (
                    REPL,
                    "fn coloured() -> bool {\n    std::io::stderr().is_terminal()\n}\n",
                ),
                (
                    REPL,
                    "use crate::utils::stderr_error_text;\nfn quiet() {}\n",
                ),
                (
                    RENDER,
                    "pub fn render_error(err: anyhow::Error) {\n    eprintln!(\"{}\", pretty_error(&err));\n}\n",
                ),
                (
                    REPL,
                    "fn quiet() {\n    // println! would skip the sink\n}\n",
                ),
                (
                    REPL,
                    "#[cfg(test)]\nmod tests {\n    fn noisy() {\n        println!(\"x\");\n    }\n}\n",
                ),
                (
                    REPL,
                    "fn quiet(out: &mut String) {\n    let _ = writeln!(out, \"x\");\n}\n",
                ),
                (
                    REPL,
                    "fn shown(err: Error, prefix: CommandPrefix) {\n    render_command_error(err, prefix);\n}\n",
                ),
            ] {
                let (hits, _) = scan(module, green);
                assert!(hits.is_empty(), "{green:?}: {hits:?}");
            }
        }

        /// Mesh text reaches the terminal only through the sinks, so every line follows
        /// the configured command prefix and paths are printed as they are. The scan reads
        /// `src/mesh`, the REPL's mesh, printer and idle modules, the envoy config module
        /// and the file of each sink, production code only: the conformance and fuzz
        /// harnesses print reports, not mesh text, and the test-only fixture directory
        /// prints nothing a user sees.
        #[test]
        fn mesh_text_is_printed_only_through_the_sinks() {
            let root = Path::new(env!("CARGO_MANIFEST_DIR"));
            let mut unresolved = Vec::new();
            let mut resolved: Vec<(PathBuf, (Module, &str))> = Vec::new();
            for sink in SINKS {
                match resolve(root, sink.0, sink.1) {
                    Ok(function) => resolved.push((function.path, sink)),
                    Err(error) => unresolved.push(error),
                }
            }
            assert!(
                unresolved.is_empty(),
                "every listed sink is defined once in its module:\n{}",
                unresolved.join("\n")
            );
            let src = root.join("src");
            let mut files = source_scan::rust_files(&[&src.join("mesh")]);
            for (dir, name) in [
                (src.join("repl"), "mesh"),
                (src.join("repl"), "printer"),
                (src.join("repl"), "idle"),
                (src.join("config"), "mesh_envoy"),
            ] {
                files.extend(source_scan::module_files(&dir, name));
            }
            files.extend(resolved.iter().map(|(path, _)| path.clone()));
            files.sort();
            files.dedup();
            let mut hits = Vec::new();
            let mut found = Vec::new();
            for path in &files {
                let sinks: Vec<(Module, &str)> = resolved
                    .iter()
                    .filter(|(file, _)| file == path)
                    .map(|(_, sink)| *sink)
                    .collect();
                let lines = source_scan::production_code(path);
                let (file_hits, defined) = scan(&source_scan::crate_relative(path), &lines, &sinks);
                hits.extend(file_hits);
                found.extend(defined);
            }
            found.sort();
            let mut expected = SINKS.to_vec();
            expected.sort();
            assert_eq!(
                found, expected,
                "every listed sink is a free function or a method one level into an impl in its module"
            );
            assert!(
                hits.is_empty(),
                "print mesh text through MeshOutput::say or MeshOutput::warn, or out_path_text/err_path_text for a path:\n{}",
                hits.join("\n")
            );
        }
    }

    mod peer_text_sites {
        use super::mesh_text_sinks::at_word_boundary;
        use super::*;

        /// What a listed function does with text a peer chose or a human typed.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Kind {
            /// Builds a line or a listing as runs, which the caller renders and prints.
            Text,
            /// Builds an error whose quoted parts keep their bytes when the REPL shows it.
            Error,
        }

        /// Each function that puts a peer's name, id, words or path, or the human's own
        /// words, in front of the human. Under the slash prefix only this node's hints may
        /// be respelled, so none of them may hand its text to `out_text`, `err_text` or
        /// `render_hints`, which respell every dotted word; an error builder has to quote
        /// through `QuotingError::wrap` or `NoticeText` runs.
        const SITES: &[(Module, &str, Kind)] = &[
            (Module::ReplMesh, "pending", Kind::Text),
            (Module::ReplMesh, "knocks", Kind::Text),
            (Module::ReplMesh, "render_pending", Kind::Text),
            (Module::ReplMesh, "pending_entry", Kind::Text),
            (Module::ReplMesh, "render_question_block", Kind::Text),
            (Module::ReplMesh, "question_header", Kind::Text),
            (Module::ReplMesh, "quoted_rows", Kind::Text),
            (Module::ReplMesh, "answer_footer", Kind::Text),
            (Module::ReplMesh, "nothing_sent", Kind::Text),
            (Module::ReplMesh, "pending_clear_clause", Kind::Text),
            (Module::ReplMesh, "render_knocks", Kind::Text),
            (Module::ReplMesh, "render_peer_detail", Kind::Text),
            (Module::ReplMesh, "not_shared_refusal", Kind::Text),
            (Module::ReplMesh, "send_confirmation", Kind::Text),
            (Module::ReplMesh, "knock_confirmation", Kind::Text),
            (Module::ReplMesh, "dismiss_one", Kind::Text),
            (Module::ReplMesh, "dismiss_all", Kind::Text),
            (Module::ReplMesh, "dismissed_line", Kind::Text),
            (Module::ReplMesh, "dismiss_all_row", Kind::Text),
            (Module::ReplMesh, "dismiss_all_summary", Kind::Text),
            (Module::ReplMesh, "answered_line", Kind::Text),
            (Module::ReplMesh, "reply_sent_line", Kind::Text),
            (Module::ReplMesh, "fetch", Kind::Text),
            (Module::ReplMesh, "info", Kind::Text),
            (Module::ReplMesh, "knock", Kind::Text),
            (Module::ReplMesh, "message", Kind::Text),
            (Module::ReplMesh, "request", Kind::Text),
            (Module::ReplMesh, "send_request", Kind::Text),
            (Module::MeshKnock, "notice", Kind::Text),
            (Module::MeshFileShare, "not_shared_sentence", Kind::Text),
            (Module::ReplMesh, "resolve_pending_id", Kind::Error),
            (Module::ReplMesh, "whole_id_refusal", Kind::Error),
            (Module::ReplMesh, "quoted_peer_side", Kind::Error),
            (Module::ReplMesh, "quoted_failure", Kind::Error),
            (Module::ReplMesh, "quoted_status_failure", Kind::Error),
            (Module::ReplMesh, "quoted_send_failure", Kind::Error),
            (Module::ReplMesh, "quoted_access_failure", Kind::Error),
            (Module::ReplMesh, "quoted_fetch_failure", Kind::Error),
            (Module::ReplMesh, "no_open_access_request", Kind::Error),
            (Module::ReplMesh, "no_open_question", Kind::Error),
            (Module::ReplMesh, "asked_by_this_node", Kind::Error),
            (Module::ReplMesh, "resolve_hash", Kind::Error),
            (Module::ReplMesh, "invalid_path_refusal", Kind::Error),
            (Module::ReplMesh, "too_large_refusal", Kind::Error),
            (Module::ReplMesh, "undelivered_refusal", Kind::Error),
            (Module::MeshPending, "access_not_a_question", Kind::Error),
            (
                Module::MeshPending,
                "question_not_an_access_request",
                Kind::Error,
            ),
            (Module::MeshNode, "open_question", Kind::Error),
            (Module::MeshNode, "runtime_to_answer", Kind::Error),
            (Module::MeshNode, "already_closed", Kind::Error),
            (Module::MeshNode, "dismiss_held_by_envoy", Kind::Error),
            (Module::MeshNode, "answer_held_by_envoy", Kind::Error),
            (Module::MeshNode, "refuse_held_by_envoy", Kind::Error),
            (Module::MeshNode, "decline_not_told", Kind::Error),
            (Module::MeshNode, "dismiss_inbound", Kind::Error),
            (Module::MeshAccess, "pending", Kind::Error),
            (Module::MeshAccess, "standing_shares", Kind::Error),
            (Module::MeshAccess, "standing_write_failed", Kind::Error),
            (Module::MeshAccess, "grant_once", Kind::Error),
            (Module::MeshAccess, "put_back", Kind::Error),
            (Module::MeshAccess, "revoke_failed", Kind::Error),
            (Module::MeshAccess, "no_share_root", Kind::Error),
            (Module::MeshShares, "refused_at_load", Kind::Error),
            (Module::MeshShares, "quoted_share_write", Kind::Error),
        ];

        /// Calls that respell every dotted word in the text they are given.
        const RESPELLERS: [&str; 3] = ["out_text(", "err_text(", "render_hints("];

        /// Template slots that hold a peer's or the human's own words. A listed site that
        /// builds its text with `NoticeText::from_template` fills them from the quoted
        /// values; a frame value is respelled under the slash prefix.
        const PEER_SLOTS: [&str; 7] = ["id", "name", "shown", "path", "pattern", "intro", "label"];

        /// The arguments of the call whose text starts just past its `(`, split at the
        /// commas outside brackets and string literals, empty ones left out.
        fn call_arguments(text: &str) -> Vec<&str> {
            let mut args = Vec::new();
            let (mut depth, mut start, mut in_string, mut escaped) = (0usize, 0, false, false);
            for (at, c) in text.char_indices() {
                if in_string {
                    if escaped {
                        escaped = false;
                    } else if c == '\\' {
                        escaped = true;
                    } else if c == '"' {
                        in_string = false;
                    }
                    continue;
                }
                match c {
                    '"' => in_string = true,
                    '(' | '[' | '{' => depth += 1,
                    ')' | ']' | '}' if depth == 0 => {
                        args.push(text[start..at].trim());
                        break;
                    }
                    ')' | ']' | '}' => depth -= 1,
                    ',' if depth == 0 => {
                        args.push(text[start..at].trim());
                        start = at + 1;
                    }
                    _ => {}
                }
            }
            args.retain(|arg| !arg.is_empty());
            args
        }

        /// The peer slots each `from_template` call in `body` fills from its frames.
        fn framed_peer_slots(body: &str) -> Vec<String> {
            const CALL: &str = "from_template(";
            let mut found = Vec::new();
            for (at, _) in body.match_indices(CALL) {
                let args = call_arguments(&body[at + CALL.len()..]);
                let Some(frames) = args.get(1) else {
                    continue;
                };
                for (open, _) in frames.match_indices("(\"") {
                    let key = &frames[open + 2..];
                    let key = &key[..key.find('"').unwrap_or(key.len())];
                    if PEER_SLOTS.contains(&key) {
                        found.push(key.to_string());
                    }
                }
            }
            found
        }

        /// Whether the body of `name` routes its error through another error builder
        /// listed here, as a dispatcher that picks which refusal to quote does.
        fn hands_to_an_error_site(body: &str, name: &str) -> bool {
            SITES.iter().any(|(_, site, kind)| {
                *kind == Kind::Error
                    && *site != name
                    && at_word_boundary(body, &format!("{site}(")).next().is_some()
            })
        }

        /// What is wrong with `name` in `module` of the crate at `root` for its kind, one
        /// line per fault: the faults of its production body, or the error when the module
        /// does not define it exactly once.
        fn site_faults(root: &Path, module: Module, name: &str, kind: Kind) -> Vec<String> {
            let function = match resolve(root, module, name) {
                Ok(function) => function,
                Err(error) => {
                    return vec![format!(
                        "{error}; list the one function that now builds its text"
                    )];
                }
            };
            let at = format!(
                "{}:{}",
                source_scan::relative_to(root, &function.path),
                function.line
            );
            let body = function.text.as_str();
            let mut faults = Vec::new();
            for call in RESPELLERS {
                if at_word_boundary(body, call).next().is_some() {
                    faults.push(format!(
                        "{at}: `{name}` calls `{call}`, which respells the peer's words"
                    ));
                }
            }
            let quotes = body.contains("QuotingError::wrap")
                || body.contains("NoticeText")
                || hands_to_an_error_site(body, name);
            if kind == Kind::Error && !quotes {
                faults.push(format!(
                    "{at}: `{name}` builds its error without QuotingError::wrap or NoticeText runs"
                ));
            }
            for slot in framed_peer_slots(body) {
                faults.push(format!(
                    "{at}: `{name}` fills the template slot `{slot}` from its frames, which respell it; pass it among the quoted values"
                ));
            }
            faults
        }

        #[test]
        fn the_site_checker_flags_a_reverted_body_and_a_lost_name() {
            let tmp = crate::mesh::test_support::TempDir::new("pins-site-checker");
            let repl = tmp.path.join("src").join("repl");
            std::fs::create_dir_all(&repl).unwrap();
            let faults = |source: &str, name: &str, kind: Kind| {
                std::fs::write(repl.join("mesh.rs"), source).unwrap();
                site_faults(&tmp.path, Module::ReplMesh, name, kind)
            };
            let reverted_error = "fn no_open_question(id: &str) -> anyhow::Error {\n    anyhow!(format!(\"No open question has id {id}.\"))\n}\n";
            assert_eq!(
                faults(reverted_error, "no_open_question", Kind::Error).len(),
                1
            );
            let reverted_bail = "fn asked_by_this_node(id: &str) -> Result<()> {\n    bail!(format!(\"{id} was asked by this node.\"))\n}\n";
            assert_eq!(
                faults(reverted_bail, "asked_by_this_node", Kind::Error).len(),
                1
            );
            let printed = "fn knocks(ctx: &Ctx) -> Result<()> {\n    out_text(&format!(\"{}\", render_knocks()));\n    Ok(())\n}\n";
            assert_eq!(faults(printed, "knocks", Kind::Text).len(), 1);
            let respelled = "impl Slot {\n    fn pending(&self) -> Result<()> {\n        bail!(\"{}\", live_prefix().render_hints(&text));\n    }\n}\n";
            assert_eq!(faults(respelled, "pending", Kind::Error).len(), 2);
            assert_eq!(faults(printed, "render_knocks", Kind::Text).len(), 1);
            let twice = "fn knocks() {}\nimpl Slot {\n    fn knocks(&self) {}\n}\n";
            assert_eq!(
                faults(twice, "knocks", Kind::Text),
                [
                    "src/repl/mesh: `fn knocks` is defined 2 times: src/repl/mesh.rs:1, src/repl/mesh.rs:3; list the one function that now builds its text"
                ]
            );

            let quoted = "fn no_open_question(id: &str) -> anyhow::Error {\n    // out_text( is not called here\n    QuotingError::wrap(NoticeText::default().peer(id))\n}\n";
            assert!(faults(quoted, "no_open_question", Kind::Error).is_empty());
            let printed_path = "fn knocks(ctx: &Ctx) -> Result<()> {\n    out_path_text(&render_knocks().render(live_prefix()));\n    Ok(())\n}\n";
            assert!(faults(printed_path, "knocks", Kind::Text).is_empty());
            let in_tests = "#[cfg(test)]\nmod tests {\n    fn knocks() {\n        out_text(\"x\");\n    }\n}\n";
            assert_eq!(faults(in_tests, "knocks", Kind::Text).len(), 1);

            let framed_id = "fn answered_line(id: &str) -> NoticeText {\n    NoticeText::from_template(\"Answered {id}, (\\\"{peer}\\\").\", &[(\"peer\", p), (\"id\", short(id))], &[])\n}\n";
            assert_eq!(
                faults(framed_id, "answered_line", Kind::Text),
                [
                    "src/repl/mesh.rs:1: `answered_line` fills the template slot `id` from its frames, which respell it; pass it among the quoted values"
                ]
            );
            let framed_by_variable = "fn dismissed_line(id: &str, name: &str) -> NoticeText {\n    NoticeText::from_template(\n        template,\n        &[(\"name\", name)],\n        &[(\"id\", id)],\n    )\n}\n";
            assert_eq!(
                faults(framed_by_variable, "dismissed_line", Kind::Text).len(),
                1
            );
            let quoted_slots = "fn dismissed_line(id: &str, name: &str) -> NoticeText {\n    NoticeText::from_template(\n        template,\n        &[(\"declined\", HUMAN_DECLINED)],\n        &[(\"id\", id), (\"name\", name)],\n    )\n}\n";
            assert!(faults(quoted_slots, "dismissed_line", Kind::Text).is_empty());
        }

        /// A peer's `.vault` or `.mesh access trust x` reads as the peer wrote it under
        /// every prefix, so each listed function keeps building its text as runs. Each is
        /// found by name anywhere in its module, and a name its module defines twice fails.
        #[test]
        fn peer_text_never_reaches_a_respelling_call() {
            let root = Path::new(env!("CARGO_MANIFEST_DIR"));
            let mut faults_found = Vec::new();
            for (module, name, kind) in SITES {
                faults_found.extend(site_faults(root, *module, name, *kind));
            }
            assert!(
                faults_found.is_empty(),
                "build peer text as NoticeText runs and print it with out_path_text(&text.render(live_prefix())):\n{}",
                faults_found.join("\n")
            );
        }
    }

    /// The workspace config directory's name reaches the code through
    /// `paths::workspace_config_dir_name` and `paths::workspace_config_dirs`, so an
    /// override renames it everywhere at once, help and display strings included. Only
    /// `paths.rs` and the constant's own definition may spell it; test code may, since a
    /// fixture lays out a directory by its default name. A file whose module is declared
    /// under `#[cfg(test)]` is test code wholesale. A plain `//` comment may say what it
    /// likes; a doc comment is held to the helper because it renders, as rustdoc or as
    /// `clap` help. The name counts when it stands as a word: opened by a quote, a
    /// backtick, a space, a slash, a brace or a parenthesis and not run on into a longer
    /// identifier, so `.coyote_password` and `.coyote-case-probe` are other names.
    #[test]
    fn only_the_paths_helper_spells_the_workspace_config_dir_name() {
        let constant = "WORKSPACE_COYOTE_DIR_NAME";
        let name = ".coyote";
        let spells_the_name = |line: &str| {
            line.match_indices(name).any(|(at, _)| {
                // The name is a whole word: whatever precedes it is not part of an
                // identifier, and neither is whatever follows, so `.coyote_password` and
                // `.coyote-case-probe` are other names while `\.coyote\` and `=.coyote` are
                // hits. A string escape such as `\n` or `\t` ends in a letter but is not a
                // word either.
                let part_of_a_word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
                let before = &line[..at];
                let after_an_escape = before.ends_with("\\n") || before.ends_with("\\t");
                (after_an_escape || !before.chars().next_back().is_some_and(part_of_a_word))
                    && !line[at + name.len()..]
                        .chars()
                        .next()
                        .is_some_and(part_of_a_word)
            })
        };
        let defines_the_constant = |path: &str, line: &str| {
            path == "src/config/mod.rs"
                && line
                    .trim_start()
                    .starts_with(&format!("pub(crate) const {constant}"))
        };
        let scan = |path: &str, lines: &[String]| -> Vec<String> {
            if path == "src/config/paths.rs" {
                return Vec::new();
            }
            lines
                .iter()
                .enumerate()
                .filter(|(_, line)| {
                    !defines_the_constant(path, line)
                        && (line.contains(constant) || spells_the_name(line))
                })
                .map(|(index, line)| format!("{path}:{}: {}", index + 1, line.trim()))
                .collect()
        };
        let fixture = |source: &str| {
            scan(
                "src/fixture.rs",
                &source_scan::production_lines_with_docs(source),
            )
        };
        for red in [
            format!(
                "fn help() -> &'static str {{\n    \"Save under {name}/ in the workspace\"\n}}\n"
            ),
            format!("/// Disable loading workspace macros from {name}/macros\n"),
            format!("let dir = \"{name}\";\n"),
            format!("let file = root.join(\"/{name}/mcp.json\");\n"),
            format!("/// The `{name}` directory holds it.\n"),
            format!("/// Saved under {name}, beside the sources.\n"),
            format!("let name = {constant};\n"),
            format!("let key = \"C:\\\\Users\\\\me\\\\{name}\\\\mesh\\\\identity.key\";\n"),
            format!("let entry = \"target/\\n{name}/memory/\\n\";\n"),
            format!("/// e.g. COYOTE_WORKSPACE_CONFIG_DIR={name}\n"),
        ] {
            let control = fixture(&red);
            assert_eq!(
                control.len(),
                1,
                "the scan does not go red on {red:?}: {control:?}"
            );
        }
        for green in [
            format!("let probe = \"{name}-case-probe\";\n"),
            format!("let file = home.join(\"{name}_password\");\n"),
            format!("// a {name} comment is not help\n"),
        ] {
            let control = fixture(&green);
            assert!(
                control.is_empty(),
                "the scan goes red on {green:?}: {control:?}"
            );
        }
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let (mut hits, mut definitions, mut doc_lines) = (Vec::new(), 0, 0);
        for path in source_scan::rust_files(&[&root.join("src")]) {
            if source_scan::is_test_file(&path) {
                continue;
            }
            let shown = source_scan::crate_relative(&path);
            let source = std::fs::read_to_string(&path).unwrap();
            let lines = source_scan::production_lines_with_docs(&source);
            definitions += lines
                .iter()
                .filter(|line| defines_the_constant(&shown, line))
                .count();
            doc_lines += lines
                .iter()
                .filter(|line| line.trim_start().starts_with("///"))
                .count();
            hits.extend(scan(&shown, &lines));
        }
        assert_eq!(
            definitions, 1,
            "the scan reaches the constant's one definition, in src/config/mod.rs"
        );
        assert!(
            doc_lines > 1000,
            "the scan reaches doc comments, which render as rustdoc and clap help: {doc_lines} read"
        );
        assert!(
            hits.is_empty(),
            "spell the workspace config directory through paths::workspace_config_dir_name \
             or paths::workspace_config_dirs:\n{}",
            hits.join("\n")
        );
    }

    /// Only the worker entry installs a work inbox, so a REPL, TUI, headless or ACP
    /// session never takes work and answers a task as a v1 node does.
    #[test]
    fn only_the_worker_entry_installs_a_work_inbox() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut callers = Vec::new();
        for path in source_scan::rust_files(&[&root.join("src")]) {
            let shown = source_scan::crate_relative(&path);
            for (index, line) in source_scan::production_code(&path).iter().enumerate() {
                if line.contains(".set_work_inbox(") {
                    callers.push(format!("{shown}:{}", index + 1));
                }
            }
        }
        assert_eq!(callers.len(), 1, "{callers:?}");
        assert!(callers[0].starts_with("src/worker/mod.rs:"), "{callers:?}");
    }

    /// The fetch response bound is the largest file plus framing, and a reply carrying
    /// exactly the largest file fits under it.
    #[test]
    fn fetch_response_bound_is_the_file_bound_plus_framing() {
        assert_eq!(
            MAX_FETCH_RESPONSE_BYTES,
            MAX_FETCH_FILE_BYTES as usize + 4096
        );
        let largest = ResponseFrame::new(
            RequestId::from([0; 16]),
            Value::Map(vec![
                (Value::from("v"), Value::from(1)),
                (Value::from("status"), Value::from("ok")),
                (Value::from("size"), Value::from(MAX_FETCH_FILE_BYTES)),
                (Value::from("sha256"), Value::Binary(vec![0; 32])),
                (
                    Value::from("bytes"),
                    Value::Binary(vec![0; MAX_FETCH_FILE_BYTES as usize]),
                ),
            ]),
        )
        .encode();
        assert!(
            largest.len() <= MAX_FETCH_RESPONSE_BYTES,
            "{} bytes, max {MAX_FETCH_RESPONSE_BYTES}",
            largest.len()
        );
    }

    /// A response that leaves as a resource is compressed at every place it is sent from:
    /// the paths the node registers carry `auto_compress` for the replies the library
    /// sends, and the test listener that stands in for the node registers its paths the
    /// same way. The adapter sends nothing itself: a settled reply is handed back for the
    /// library to send under that same flag, so there is no second send site to keep in
    /// step. Each module is read whole, test code included and comments left out.
    #[test]
    fn every_response_resource_is_sent_with_compression_on() {
        let mesh = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("mesh");
        // Whitespace and the commas before a closing parenthesis go, so the needles hold
        // whichever way rustfmt lays an argument list out.
        let flattened = |dir: &Path, name: &str| -> String {
            source_scan::module_files(dir, name)
                .iter()
                .flat_map(|path| source_scan::code(path))
                .collect::<Vec<_>>()
                .join("\n")
                .split_whitespace()
                .collect::<String>()
                .replace(",)", ")")
        };
        for (name, adapter) in [("node", "request_handler"), ("test_support", "adapter")] {
            let source = flattened(&mesh, name);
            let registration =
                format!(".register_request_handler(path,{adapter}.clone(),RequestAllow::All,true)");
            assert_eq!(
                source.matches(".register_request_handler(").count(),
                1,
                "src/mesh/{name} registers request paths at one site"
            );
            assert!(
                source.contains(&registration),
                "{registration} is not in src/mesh/{name}"
            );
        }
        let handler = flattened(&mesh.join("request"), "handler");
        assert!(
            handler.contains("implLibraryHandler{"),
            "the scan does not reach the library handler"
        );
        assert!(
            !handler.contains("Transport") && !handler.contains(".send_"),
            "src/mesh/request/handler reaches the transport or sends something itself; the adapter can only hand a value back for the library to send"
        );
    }
}
