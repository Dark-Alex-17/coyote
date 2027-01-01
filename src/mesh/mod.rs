#![deny(unsafe_code)]

pub(crate) mod access;
mod announce;
mod artifact_client;
mod artifact_grants;
mod artifact_serve;
mod artifact_wire;
mod bounded_fifo;
pub(crate) mod brief;
pub(crate) mod card;
pub(crate) mod card_cadence;
mod card_memory;
pub(crate) mod card_refusals;
#[cfg(test)]
pub(crate) mod conformance;
pub(crate) mod connects;
pub(crate) mod decline;
pub(crate) mod doctor;
pub(crate) mod envoy;
pub(crate) mod envoy_sessions;
pub(crate) mod events;
pub(crate) mod file_share;
mod format;
pub(crate) mod fsio;
#[cfg(test)]
mod fuzz;
pub(crate) mod grants;
pub(crate) mod identity;
pub(crate) mod idle;
pub(crate) mod inbox;
mod instances;
pub(crate) mod invite;
pub(crate) mod invites;
mod jsonl;
pub(crate) mod knock;
pub(crate) mod knocks;
mod lan_count;
pub(crate) mod limits;
mod lock;
mod lxmf_typed;
pub(crate) mod message;
mod node;
pub(crate) mod notify;
mod ordered_snapshot;
pub(crate) mod overview;
mod peer_facts;
mod peers;
pub(crate) mod pending;
pub(crate) mod people;
pub(crate) mod periodic;
#[cfg(test)]
mod pins;
pub(crate) mod platform;
mod propagation;
mod propagation_fetch;
mod propagation_nodes;
mod protocol;
pub(crate) mod public_nodes;
pub(crate) mod request;
mod rfc3339;
pub(crate) mod rnsd_writes;
mod route;
mod routes;
// pub(crate): the REPL pins the shared refusal wording in its tests.
pub(crate) mod schema;
mod sent_threads;
pub(crate) mod service_install;
pub(crate) mod service_restart;
mod session_directory;
pub(crate) mod setup;
pub(crate) mod shares;
pub(crate) mod snapshot;
pub(crate) mod steering;
#[cfg(all(test, unix))]
mod tcp_client_state;
pub(crate) mod text;
mod token_bucket;
pub(crate) mod trust;
mod upstream;
#[cfg(test)]
pub(crate) mod vocabulary;
mod wire;
mod wire_extent;
#[cfg(test)]
mod wire_golden;
pub(crate) mod wire_path;
pub(crate) mod work;

pub(crate) use announce::{
    HEARTBEAT_PERIOD_SECS, HEARTBEAT_SECS, PATH_REQUEST_TIMEOUT, is_control_or_invisible,
};
pub(crate) use format::{
    age_text, decode_hex, hex_lower, human_size, parse_rfc3339, quoted_names, rfc3339_utc,
    span_text, span_text_nearest,
};
pub(crate) use fsio::{
    CappedReadError, canonicalize, mesh_cache_dir, mesh_config_dir, read_capped_nofollow,
    refuse_symlink, write_atomically,
};
pub(crate) use instances::InstanceSession;
pub(crate) use lan_count::ReadEffort;
pub(crate) use lan_count::RnsdLocator;
pub(crate) use lock::InstanceLockHeld;
#[cfg(test)]
pub(crate) use node::MESH_PROGRESS_MIN_INTERVAL;
#[cfg(test)]
pub(crate) use node::dismiss_held_by_envoy;
#[cfg(test)]
pub(crate) use node::session_destination_name;
pub(crate) use node::{
    AddressName, AlreadyClosed, AskPolicy, AskRefusal, Background, ContactRefusal, CorrelationOpen,
    DialAdvice, DialFailure, ForegroundLending, HUMAN_DECLINED, InterfaceState, InterfaceStatus,
    LocalEndpoint, MESH_ALREADY_ON, MeshPaths, MeshRuntime, MeshSlot, NameTarget, NodeOptions,
    POST_STOP_GRACE, RowRefusal, SHUTDOWN_GRACE, TrackedOpen, TrackedSend, TrustedContact,
    already_closed, peer_session_name, refusal_reply,
};
#[cfg(test)]
pub(crate) use node::{
    DECLINE_NOT_TOLD_LEAD, DECLINE_NOT_TOLD_TAIL, EXPIRED_ACCESS_LEAD, EXPIRED_ACCESS_TAIL,
    EXPIRED_FROM, EXPIRED_QUESTION_LEAD, EXPIRED_QUESTION_TAIL, LOCAL_JOIN_FAILURE_LEAD,
    LOCAL_JOIN_FAILURE_REASON, LOCAL_JOIN_FAILURE_TAIL, RETURN_LINE_FROM, RETURN_LINE_LEAD,
    RETURN_LINE_MANY, RETURN_LINE_MANY_OLDEST, RETURN_LINE_MANY_TAIL, RETURN_LINE_ONE,
    RETURN_LINE_ONE_TAIL, UPSTREAM_ANNOUNCED_TAIL, UPSTREAM_FAILED_TAIL, UPSTREAM_NETWORK_CHANGED,
    UPSTREAM_PAST_CAP_LEAD, UPSTREAM_PAST_CAP_TAIL, UPSTREAM_RECONNECTED_TAIL,
};
pub(crate) use peer_facts::{PeerFacts, listed_destination};
pub(crate) use peers::{PEER_STALE_AFTER, PEER_TTL, PeerRecord};
pub(crate) use propagation_fetch::{
    FetchReport, LoggingInboundSink, MAX_WANTS_PER_FETCH, SyncError,
};
pub(crate) use propagation_nodes::{
    CONFIGURED_NODE_ASK_GAP, NodePurpose, PROPAGATION_NODE_TTL, PropagationNodeRecord,
};
pub(crate) use protocol::MESH_PROTOCOL_VERSION;
pub(crate) use request::{RequestOptions, redact_hashes, short};
pub(crate) use rfc3339::Rfc3339;
#[cfg(test)]
pub(crate) use routes::say_progress;
#[cfg(all(test, unix))]
pub(crate) use routes::stale_route_sentence;
pub(crate) use routes::with_progress;
#[cfg(test)]
pub(crate) use text::CUT_MARKER;
pub(crate) use text::{
    CappedText, canonical_hash, capped_peer_text, display_chars, display_text, display_text_cut,
    session_tail,
};

use rns_transport::hash::{AddressHash, Hash};
use sha2::Digest;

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

// Kept below the production code: `schema.rs` checks that the lines above it are scanned.
#[cfg(test)]
pub(crate) mod test_support;

#[cfg(test)]
mod scenarios;

#[cfg(test)]
mod tests {
    use super::test_support::rust_sources;
    use super::*;
    use crate::source_scan::{self, needles, production_code, production_lines};
    use std::fs;
    use std::path::{Path, PathBuf};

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
    fn mesh_module_never_names_the_request_ctx() {
        let sources = rust_sources();
        for path in &sources {
            let source = fs::read_to_string(path).unwrap();
            for needle in needles::REQUEST_CTX {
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

    /// Every transport goes through `node::transport_config`, so none is built with the
    /// transport's default stamp policy.
    #[test]
    fn only_the_node_helper_builds_a_transport_config() {
        let mut builders = Vec::new();
        for path in rust_sources() {
            for line in source_scan::code(&path) {
                if line.contains(needles::TRANSPORT_CONFIG_NEW) {
                    builders.push(source_scan::crate_relative(&path));
                }
            }
        }
        assert_eq!(builders, ["src/mesh/node/runtime.rs"]);
    }

    #[test]
    fn production_stamps_as_python_rns_1_6_2() {
        assert_eq!(
            node::production_stamp_policy(),
            rns_transport::stamp::StampPolicy::python_1_6_2()
        );
    }

    #[test]
    fn test_transports_and_nodes_stamp_nothing_unless_told_to() {
        let identity = rns_transport::identity::PrivateIdentity::new_from_rand(
            rns_transport::rand_core::OsRng,
        );
        let config = node::transport_config("t", &identity, false);
        assert_eq!(config.stamp_policy(), &node::test_stamp_policy());
        assert_eq!(
            node::test_stamp_policy(),
            rns_transport::stamp::StampPolicy::disabled()
        );
        assert_eq!(
            node::NodeOptions::default().stamp_policy,
            node::test_stamp_policy()
        );

        let config =
            node::transport_config_with("t", &identity, false, node::production_stamp_policy());
        assert_eq!(config.stamp_policy(), &node::production_stamp_policy());
    }

    /// Python RNS 1.6.2 drops the unstamped announces and link requests of the test
    /// policy, so every node the interop and netns suites start stamps as production does,
    /// grind threads aside.
    #[test]
    fn interop_and_netns_nodes_start_with_the_production_stamp_policy() {
        assert_eq!(
            conformance::interop_node_options().stamp_policy,
            node::production_stamp_policy().with_max_workers(conformance::INTEROP_GRIND_WORKERS)
        );
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/mesh/conformance");
        for file in ["interop.rs", "netns.rs"] {
            let code = source_scan::code(&dir.join(file));
            let defaulted: Vec<&String> = code
                .iter()
                .filter(|line| {
                    line.contains("NodeOptions::default()")
                        && !line.contains("NodeOptions::default().connect_timeout")
                })
                .collect();
            assert!(
                defaulted.is_empty(),
                "{file} builds node options without interop_node_options: {defaulted:?}"
            );
            let count = |needle: &str| code.iter().filter(|line| line.contains(needle)).count();
            let starts = count("MeshRuntime::start(");
            assert!(
                starts > 0 && count("interop_node_options()") >= starts,
                "{file} has {starts} node starts and fewer interop_node_options()"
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
        let [aspect, peer_tag, knock_tag] = needles::PRE_SCOPE_NAMES;
        let identifiers: [(&str, Allowed); 5] = [
            (needles::PRE_SCOPE_MAGIC, refused_foreign_magic),
            (needles::PRE_SCOPE_APP_NAME, card_repo_name),
            (aspect, never),
            (peer_tag, never),
            (knock_tag, never),
        ];
        let mut hits = Vec::new();
        let (_, shared_steering_files) = steering_scan_files();
        for path in &sources {
            // A steering file shared with the rest of the program is held to this at its
            // production code only: its tests may name the program's own config directory.
            let lines: Vec<String> = if shared_steering_files.contains(path) {
                production_code(path)
            } else {
                fs::read_to_string(path)
                    .unwrap()
                    .lines()
                    .map(str::to_string)
                    .collect()
            };
            for (index, line) in lines.iter().enumerate() {
                for (needle, allowed) in &identifiers {
                    if line.contains(needle) && !allowed(line) {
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
            .filter(|path| !source_scan::is_test_file(path))
            .collect();
        sources.extend(
            source_scan::rust_files(&[&src.join("function").join("mesh")])
                .into_iter()
                .filter(|path| !source_scan::is_test_file(path)),
        );
        let repl_mesh = repl_mesh_sources();
        sources.extend(repl_mesh.iter().cloned());
        let removals = ["remove_file(", "remove_dir_all(", "remove_dir("];
        let inbox_tokens = ["inbox", "Inbox", ".staged", "Part::File"];
        let mut hits = Vec::new();
        let mut inbox_removals = Vec::new();
        let mut repl_removals = Vec::new();
        for path in &sources {
            for (index, line) in production_code(path).iter().enumerate() {
                if !removals.iter().any(|call| line.contains(call)) {
                    continue;
                }
                if path.ends_with("inbox.rs") {
                    inbox_removals.push(line.trim().to_string());
                } else if repl_mesh.contains(path) {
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
    /// `impl` block this walk brackets. The doc_drift sweep
    /// `no_user_facing_mesh_string_spells_the_banned_vocabulary_of_the_message_standard`
    /// reads those files whole through `source_scan::production_lines_with_docs`, which
    /// blanks test modules, drops plain comments and keeps doc comments, and so covers
    /// both.
    #[test]
    fn no_user_facing_mesh_string_carries_banned_vocabulary() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let words = needles::BANNED_WORDS;
        let hex_prefix = needles::HEX_PREFIX;
        let names_a_code = |before: &str| {
            before
                .strip_suffix(" (")
                .is_some_and(|head| head.chars().last().is_some_and(|c| c != ' '))
        };
        let bare_hex = |literal: &str| {
            literal
                .match_indices(hex_prefix)
                .any(|(at, _)| !names_a_code(&literal[..at]))
        };
        let is_hit =
            |literal: &str| words.iter().any(|word| literal.contains(word)) || bare_hex(literal);
        let code_in_parens = needles::CODE_IN_PARENS.to_string();
        let flagged = [
            format!("x {} y", words[0]),
            words[1].to_string(),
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
        let function_mesh = source_scan::rust_files(&[&src.join("function").join("mesh")])
            .into_iter()
            .filter(|path| !source_scan::is_test_file(path));
        for path in repl_mesh_sources().into_iter().chain(function_mesh) {
            scan(&path, 1, &production_code(&path));
        }
        let display_headers = ["impl fmt::Display for ", "impl std::fmt::Display for "];
        for path in rust_sources()
            .into_iter()
            .filter(|path| !source_scan::is_test_file(path))
        {
            let lines = production_code(&path);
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
    /// objective or session name". A steer's `proposal` is a peer's message content.
    const UNLOGGABLE_WORDS: [&str; 18] = [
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
        "proposal",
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
    /// unrelated sinks are not swept in. The `.mesh` REPL completion file under repl/mesh
    /// hosts the completion helpers among sinks the redaction rule does not govern, and
    /// the steering code outside src/mesh lives in files shared with the rest of a turn.
    /// In those four steering files only log invocations whose literal says `steer` or
    /// `Steer` are read, so a proposal logged under a literal without that word is not
    /// caught there.
    fn literal_filtered_sources() -> Vec<(PathBuf, &'static [&'static str])> {
        let completion_file = Path::new("repl").join("mesh").join("completion.rs");
        let steering: &'static [&'static str] = &["steer", "Steer"];
        vec![
            (completion_file, &[".mesh", "mesh_completion"]),
            (
                Path::new("config").join(format!("{}.rs", needles::REQUEST_CTX[1])),
                steering,
            ),
            (Path::new("config").join("input.rs"), steering),
            (Path::new("function").join("mod.rs"), steering),
            (Path::new("turn").join("driver.rs"), steering),
        ]
    }

    /// The literal-filter markers of `path`, if it is a literal-filtered file.
    fn literal_markers(path: &Path) -> Option<&'static [&'static str]> {
        literal_filtered_sources()
            .into_iter()
            .find_map(|(suffix, markers)| path.ends_with(&suffix).then_some(markers))
    }

    /// The production files of the `.mesh` REPL module: `src/repl/mesh.rs` and its child
    /// files, without their test files and without the literal-filtered completion file.
    fn repl_mesh_sources() -> Vec<PathBuf> {
        let repl = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("repl");
        source_scan::module_files(&repl, "mesh")
            .into_iter()
            .filter(|path| !source_scan::is_test_file(path) && literal_markers(path).is_none())
            .collect()
    }

    /// The files the redaction rule governs: the mesh module without the files that are
    /// test modules as a whole (`source_scan::is_test_file`), and the mesh-facing files
    /// under config, function and repl, plus the literal-filtered files.
    fn redaction_scan_sources() -> Vec<PathBuf> {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut sources: Vec<PathBuf> = rust_sources()
            .into_iter()
            .filter(|path| !source_scan::is_test_file(path))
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
        sources.extend(
            source_scan::rust_files(&[&src.join("function").join("mesh")])
                .into_iter()
                .filter(|path| !source_scan::is_test_file(path)),
        );
        sources.extend(repl_mesh_sources());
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

    /// How many log invocations of `lines`, read as `path`'s production code, the scan
    /// reads, and each redaction violation among them as `path:line: violation`.
    fn redaction_hits(path: &Path, lines: &[String]) -> (usize, Vec<String>) {
        let invocations: Vec<(usize, String)> = log_invocations(lines)
            .into_iter()
            .filter(|(_, invocation)| in_scan(path, invocation))
            .collect();
        let hits = invocations
            .iter()
            .flat_map(|(line, invocation)| {
                redaction_violations(invocation)
                    .into_iter()
                    .map(move |violation| format!("{}:{line}: {violation}", path.display()))
            })
            .collect();
        (invocations.len(), hits)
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
            let invocations = log_invocations(&production_lines(text));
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
                log_invocations(&production_lines(&source)).len(),
                1,
                "{opener}"
            );
        }
        let after_helpers = "#[cfg(test)]\nmod helpers {\n    fn a() {\n        let _ = '{';\n        debug!(\"{content} }}\");\n    }\n}\n\nfn b() {\n    debug!(\"{content}\");\n}\n";
        let invocations = log_invocations(&production_lines(after_helpers));
        assert_eq!(
            invocations
                .iter()
                .map(|(line, invocation)| (*line, redaction_violations(invocation)))
                .collect::<Vec<_>>(),
            [(10, vec!["interpolates `{content}`".to_string()])]
        );
        assert_eq!(
            production_lines("debug!(\"a // b\"); // debug!(\"{content}\")"),
            ["debug!(\"a // b\"); "]
        );
        assert_eq!(
            production_lines("x.replace('\"', \"'\"); // debug!(\"{content}\")"),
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
        production_lines("#[cfg(test)]\nmod helpers {\n    fn a() {}\n");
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
        assert_eq!(log_invocations(&production_lines(source)).len(), 1);
        let plain = source_scan::plain_strings(source);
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
        let invocations = log_invocations(&production_lines(source));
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
        let repl_mesh = repl_mesh_sources();
        let (completion_file, _) = literal_filtered_sources().remove(0);
        let mut hits = Vec::new();
        let mut repl_invocations = 0;
        let mut completion_file_invocations = 0;
        for path in &sources {
            let (invocations, path_hits) = redaction_hits(path, &production_code(path));
            if repl_mesh.contains(path) {
                repl_invocations += invocations;
            }
            if path.ends_with(&completion_file) {
                completion_file_invocations = invocations;
            }
            hits.extend(path_hits);
        }
        assert!(
            repl_invocations > 0,
            "the scan must reach the production log line in src/repl/mesh.rs"
        );
        assert!(
            sources.iter().any(|path| path.ends_with("mesh/node.rs")),
            "the scan must reach the mesh sources under src/mesh"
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

    /// The steering files the redaction scan reads: one under src/mesh/steering, and the
    /// four steering files outside src/mesh it reads at their steering log lines.
    fn steering_scan_files() -> (PathBuf, Vec<PathBuf>) {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let inside = src.join("mesh").join("steering").join("eligibility.rs");
        let outside = literal_filtered_sources()
            .into_iter()
            .skip(1)
            .map(|(suffix, _)| src.join(suffix))
            .collect();
        (inside, outside)
    }

    #[test]
    fn the_redaction_scan_reads_the_steering_code_inside_and_outside_src_mesh() {
        let sources = redaction_scan_sources();
        let (inside, outside) = steering_scan_files();
        assert_eq!(outside.len(), 4);
        for path in outside.iter().chain([&inside]) {
            assert!(sources.contains(path), "{} is not scanned", path.display());
        }
        for path in &outside {
            assert_eq!(literal_markers(path), Some(&["steer", "Steer"][..]));
        }
    }

    const PLANTED_STEER_LINE: &str =
        "\nfn planted(proposal: &str) {\n    debug!(\"steer filed: {proposal}\");\n}\n";

    #[test]
    fn a_steering_log_line_carrying_proposal_text_fails_the_scan_in_each_steering_file() {
        let (inside, outside) = steering_scan_files();
        for path in outside.iter().chain([&inside]) {
            let real = fs::read_to_string(path).unwrap();
            let (_, clean) = redaction_hits(path, &production_lines(&real));
            assert_eq!(clean, Vec::<String>::new(), "{}", path.display());

            let planted = format!("{real}{PLANTED_STEER_LINE}");
            let (_, hits) = redaction_hits(path, &production_lines(&planted));
            let line = planted.lines().count() - 1;
            assert_eq!(
                hits,
                [format!(
                    "{}:{line}: interpolates `{{proposal}}`",
                    path.display()
                )],
                "{}",
                path.display()
            );
        }
    }

    /// The steering grant and exclusions in the trust file, and the session's switch,
    /// exclusions and autonomous-turn setting, are written only by the owner's `.mesh
    /// steering` commands and the one session writer they call, so neither a model tool
    /// nor a peer request path reaches them.
    #[test]
    fn the_steering_controls_have_no_writer_outside_the_owner_s_steering_commands() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let commands = "repl/mesh/steering.rs";
        let session_writer = format!("config/{}.rs", needles::REQUEST_CTX[1]);
        let writers: [(&str, &str); 6] = [
            (".grant_steering(", commands),
            (".revoke_steering(", commands),
            (".exclude_destination(", commands),
            (".include_destination(", commands),
            (".update_session_steering(", commands),
            (".set_steering(", &session_writer),
        ];
        let mut found = Vec::new();
        for path in source_scan::rust_files(&[&src]) {
            if source_scan::is_test_file(&path) {
                continue;
            }
            let code = production_code(&path).join("\n");
            let relative = path
                .strip_prefix(&src)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            for (call, _) in writers {
                if code.contains(call) {
                    found.push((call, relative.clone()));
                }
            }
        }
        found.sort();
        let mut expected: Vec<(&str, String)> = writers
            .iter()
            .map(|(call, file)| (*call, file.to_string()))
            .collect();
        expected.sort();
        assert_eq!(found, expected);
    }

    /// A send a peer refused or met with silence is logged without the `<user> /
    /// <session>` name the user is shown, which can be one of the user's own aliases;
    /// the short hash still says which session it was.
    #[test]
    fn a_logged_named_refusal_or_no_answer_carries_no_user_or_session_name() {
        use crate::mesh::access::AccessError;
        use crate::mesh::card::StatusError;
        use crate::mesh::decline::PeerDecline;
        use crate::mesh::file_share::FileShareError;
        use crate::mesh::message::SendError;

        let peer = "ab".repeat(16);
        let own = "cd".repeat(16);
        let name = "Alice / laptop";
        let refusal = PeerDecline::refused(&peer, Some(name), own.clone());
        let silence = PeerDecline::silent(&peer, own.clone()).named(Some(name));
        let told_and_logged: Vec<(String, String)> = vec![
            {
                let err = SendError::Declined(refusal.clone());
                (err.to_string(), err.log_text())
            },
            {
                let err = SendError::Declined(silence.clone());
                (err.to_string(), err.log_text())
            },
            {
                let err = AccessError::Declined(refusal.clone());
                (err.to_string(), err.log_text())
            },
            {
                let err = AccessError::Declined(silence.clone());
                (err.to_string(), err.log_text())
            },
            {
                let err = FileShareError::Declined(refusal.clone());
                (err.to_string(), err.log_text())
            },
            {
                let err = FileShareError::Declined(silence.clone());
                (err.to_string(), err.log_text())
            },
            {
                let err = StatusError::Declined(refusal.clone());
                (err.to_string(), err.log_text())
            },
            {
                let err = StatusError::Declined(silence.clone());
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
