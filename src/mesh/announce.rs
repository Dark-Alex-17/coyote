use crate::config::MeshConfig;
use crate::config::mesh_config::MeshInterface;
use crate::mesh::protocol::MESH_PROTOCOL_VERSION;

use anyhow::{Result, bail};
use std::time::Duration;

/// Leading bytes that mark an announce as a SCOPE node; anything else is another application.
pub(crate) const ANNOUNCE_MAGIC: [u8; 5] = *b"SCOPE";
pub(crate) const MAX_DISPLAY_NAME_BYTES: usize = 64;

/// This node's own floor between repeated announces of one destination: heartbeats are
/// `HEARTBEAT_PERIOD_SECS` apart, and a manual announce is never sent sooner than this after the
/// previous one. A newly registered destination, at start or after a re-key, announces at
/// once. Three greetings are not held to the floor and never move its reference or the
/// heartbeat clock: a pending interface's first connect announces once, a TCP client
/// that reconnects announces once per reconnect, up to `RECONNECT_GREETINGS_PER_HOUR`, and
/// a move of this host's network announces once per settled transition, up to
/// `MOVE_GREETINGS_PER_HOUR`. A
/// relay drops every path it held for the socket that closed and answers path requests only
/// from its own table, so a node that reconnected without announcing would be unreachable,
/// path requests included, until its next heartbeat. The transport sends on every interface,
/// so a relay that already heard the start announce hears a fresh announce for a path it
/// already holds and forwards it like any other; nothing dedups it.
pub(crate) const REANNOUNCE_FLOOR_SECS: u64 = 300;
/// How many reconnects of one TCP client within an hour are greeted with an announce. A
/// client that flaps more often than this stops greeting until an hour after its oldest
/// counted greeting, and the heartbeat carries the announce; a relay's own rate limit would
/// block those announces anyway. The bound is per client, while each greeting goes out on
/// every interface: with one TCP client, four greetings and a heartbeat in one hour sit
/// next to a downstream relay's grace of 5 (see `HEARTBEAT_SECS`), which the spec accepts,
/// as the violations they cost decay with the on-time heartbeats that follow. N clients
/// that reconnect together, as after a network blip on this host, send N greetings, so
/// every relay hears up to N announces for each such blip.
pub(crate) const RECONNECT_GREETINGS_PER_HOUR: usize = 4;
/// How many moves of this host's network within an hour are greeted with an announce, on
/// a budget of their own: a roam drops and remakes the relay links too, and a hub that
/// drops a cellular client every few minutes would otherwise spend the reconnect budget
/// the move needs. A move is one settled transition, so one roam takes one greeting; a
/// host whose addresses keep flapping stops greeting after this many, since a relay
/// stops forwarding a destination for an hour once it passes its announce grace.
pub(crate) const MOVE_GREETINGS_PER_HOUR: usize = 8;
/// How often a running node re-announces so peers can tell it is still there.
/// An hour matches the Reticulum announce-rate default: a transport node rate-limits
/// announces per destination (RNS 1.6.2 Interfaces/Interface.py:89-91, DEFAULT_AR_TARGET
/// = 3600 s, DEFAULT_AR_GRACE = 5) and, once a destination has exceeded the grace count,
/// Transport.py blocks its rebroadcast until an hour after the last accepted announce. A
/// heartbeat shorter than that is still recorded by rnsd after a few violations, but no
/// longer forwarded, which it logs at its pathing level only. The start, re-key and
/// reconnect announces count toward that same grace of 5, which is why the heartbeat
/// ticker runs `HEARTBEAT_SLACK_SECS` late rather than exactly on this.
pub(crate) const HEARTBEAT_SECS: u64 = 3600;
/// How much longer than `HEARTBEAT_SECS` the heartbeat ticker waits between announces.
/// Storage.py:95 counts a violation when `now - last < announce_rate_target`, a strict
/// compare, so a heartbeat ticked at exactly 3600 s lands at the relay at 3600 s give or
/// take jitter and about half of them would count. With the slack every steady-state
/// heartbeat measures at or above the target, and since each accepted on-time announce
/// takes one violation back, the ones a join or reconnect announce costs decay. Every
/// window counted in heartbeats (the stale and age-out windows in `peers.rs`, the deferral
/// horizon in `propagation_fetch.rs`, the discovered throttle's purge window) derives from
/// `HEARTBEAT_PERIOD_SECS`, which carries this, so a peer that misses exactly one heartbeat
/// is never read stale before its next one is due. The bare `HEARTBEAT_SECS` is kept only
/// by the two sweep ticks (`sweep_peers`, `sweep_envoy_memory`), which are polling rates
/// rather than windows, and by the discovered hook's refresh floor, which is a
/// not-sooner-than bound and not a count of heartbeats.
pub(crate) const HEARTBEAT_SLACK_SECS: u64 = 60;
/// The period the heartbeat ticker actually uses, and the unit every heartbeat-counted
/// window derives from: a peer's next announce is due this long after its last one.
pub(crate) const HEARTBEAT_PERIOD_SECS: u64 = HEARTBEAT_SECS + HEARTBEAT_SLACK_SECS;
/// A peer silent for this many heartbeats is dropped from the peer table.
pub(crate) const PEER_MISSED_HEARTBEATS_BEFORE_AGE_OUT: u32 = 3;
/// How long a request to a peer the table knows but the transport has no route to waits
/// for the network to answer a path request. A transport node that heard the peer's
/// announce answers from its path table well within this; a peer that is really offline
/// has nothing on the network to answer for it, so the wait is bounded rather than retried.
pub(crate) const PATH_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

const HEADER_LEN: usize = ANNOUNCE_MAGIC.len() + 2;

/// Everything a SCOPE announce says about its sender: `magic(5) | version u16 BE | display name UTF-8`.
/// The layout is protocol; it never carries session, path, or objective data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AnnounceAppData {
    pub version: u16,
    pub display_name: Option<String>,
}

impl AnnounceAppData {
    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        let name = self.display_name.as_deref().unwrap_or_default();
        if name.len() > MAX_DISPLAY_NAME_BYTES {
            bail!(
                "mesh.display_name is {} bytes, which is over the {MAX_DISPLAY_NAME_BYTES}-byte limit announces carry; shorten it in config.yaml",
                name.len()
            );
        }
        if let Some(c) = name.chars().find(|c| is_control_or_invisible(*c)) {
            bail!(
                "mesh.display_name contains a control or invisible formatting character (U+{:04X}); remove it in config.yaml so other users can read the name",
                u32::from(c)
            );
        }
        let mut bytes = Vec::with_capacity(HEADER_LEN + name.len());
        bytes.extend_from_slice(&ANNOUNCE_MAGIC);
        bytes.extend_from_slice(&self.version.to_be_bytes());
        bytes.extend_from_slice(name.as_bytes());
        Ok(bytes)
    }

    /// `None` for anything that is not a well-formed SCOPE announce; malformed input is
    /// rejected rather than repaired. A name carrying control characters or the invisible
    /// format characters used for visual spoofing is refused too, since a peer's name ends
    /// up on this node's terminal.
    pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < HEADER_LEN || bytes[..ANNOUNCE_MAGIC.len()] != ANNOUNCE_MAGIC {
            return None;
        }
        let version =
            u16::from_be_bytes([bytes[ANNOUNCE_MAGIC.len()], bytes[ANNOUNCE_MAGIC.len() + 1]]);
        let name = &bytes[HEADER_LEN..];
        if name.len() > MAX_DISPLAY_NAME_BYTES {
            return None;
        }
        let display_name = match std::str::from_utf8(name) {
            Ok("") => None,
            Ok(name) if name.chars().any(is_control_or_invisible) => return None,
            Ok(name) => Some(name.to_string()),
            Err(_) => return None,
        };
        Some(Self {
            version,
            display_name,
        })
    }
}

/// Control characters, every Unicode format (Cf) character (soft hyphen, zero-width,
/// bidirectional override, joiner and tag characters, all of which let text render as
/// something it is not) and the line and paragraph separators (Zl, Zp), which break a
/// line where `str::lines` sees none. Announces, trust labels and knock records refuse
/// text containing one. Variation selectors are not in here: they are nonspacing marks
/// (Mn), not Cf, and a name like `Alex ❤️` carries one legitimately.
pub(crate) fn is_control_or_invisible(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00AD}'
                | '\u{0600}'..='\u{0605}'
                | '\u{061C}'
                | '\u{06DD}'
                | '\u{070F}'
                | '\u{0890}'..='\u{0891}'
                | '\u{08E2}'
                | '\u{180E}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{2029}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{FEFF}'
                | '\u{FFF9}'..='\u{FFFB}'
                | '\u{110BD}'
                | '\u{110CD}'
                | '\u{13430}'..='\u{1343F}'
                | '\u{1BCA0}'..='\u{1BCA3}'
                | '\u{1D173}'..='\u{1D17A}'
                | '\u{E0000}'..='\u{E007F}'
        )
}

/// Variation selectors (General_Category Mn). `display_text` drops them so rendered peer
/// text cannot lean on glyph selection, at the price of U+FE0F emoji presentation falling
/// back to the text glyph; announces and trust labels keep them verbatim and nothing
/// rejects on them.
pub(crate) fn is_variation_selector(c: char) -> bool {
    matches!(c, '\u{FE00}'..='\u{FE0F}' | '\u{E0100}'..='\u{E01EF}')
}

/// The display name is withheld when any configured interface is public unless the user
/// opted in with `display_name_on_public`. A session running `agent` announces the name as
/// `<display_name> . <agent>`; the label only decorates a name, so with no name announced
/// there is no label either.
pub(crate) fn announce_app_data(config: &MeshConfig, agent: Option<&str>) -> Result<Vec<u8>> {
    let public = config
        .interfaces()
        .iter()
        .any(|interface| matches!(interface, MeshInterface::Public { .. }));
    let display_name = if public && !config.display_name_on_public {
        None
    } else {
        config
            .display_name
            .as_deref()
            .map(|name| with_agent_label(name, agent))
    };
    AnnounceAppData {
        version: MESH_PROTOCOL_VERSION,
        display_name,
    }
    .encode()
}

const AGENT_LABEL_SEPARATOR: &str = " . ";

/// The name itself is never cut: when the label does not fit in `MAX_DISPLAY_NAME_BYTES`
/// the agent part is shortened, and when not even one of its characters fits, or it holds
/// a character `encode` would refuse, the name goes out alone so the label can never make
/// a start fail.
fn with_agent_label(name: &str, agent: Option<&str>) -> String {
    let Some(agent) = agent
        .filter(|agent| !agent.chars().any(is_control_or_invisible))
        .map(str::trim_start)
    else {
        return name.to_string();
    };
    let room = MAX_DISPLAY_NAME_BYTES.saturating_sub(name.len() + AGENT_LABEL_SEPARATOR.len());
    let mut cut = room.min(agent.len());
    while !agent.is_char_boundary(cut) {
        cut -= 1;
    }
    let agent = agent[..cut].trim_end();
    if agent.is_empty() {
        return name.to_string();
    }
    format!("{name}{AGENT_LABEL_SEPARATOR}{agent}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Session;
    use crate::source_scan;
    use std::ops::RangeInclusive;
    use std::path::Path;

    fn decoded_name(config: &MeshConfig) -> Option<String> {
        let bytes = announce_app_data(config, None).unwrap();
        AnnounceAppData::decode(&bytes).unwrap().display_name
    }

    fn announce(after_magic: &[u8]) -> Vec<u8> {
        let mut bytes = ANNOUNCE_MAGIC.to_vec();
        bytes.extend_from_slice(after_magic);
        bytes
    }

    fn private() -> MeshInterface {
        MeshInterface::Private {
            host: "relay.internal".to_string(),
            port: 4242,
        }
    }

    fn public() -> MeshInterface {
        MeshInterface::Public {
            host: "relay.example.com".to_string(),
            port: 4242,
        }
    }

    #[test]
    fn a_set_display_name_is_announced_whatever_else_the_config_holds() {
        let config: MeshConfig = serde_yaml::from_str(
            "{display_name: Al, interfaces: [{type: public, host: h, port: 1}]}",
        )
        .unwrap();
        assert_eq!(decoded_name(&config), Some("Al".to_string()));
    }

    #[test]
    fn announce_constants_are_pinned() {
        assert_eq!(MESH_PROTOCOL_VERSION, 1);
        assert_eq!(ANNOUNCE_MAGIC, *b"SCOPE");
        assert_eq!(ANNOUNCE_MAGIC.len(), 5);
        assert_eq!(MAX_DISPLAY_NAME_BYTES, 64);
        assert_eq!(REANNOUNCE_FLOOR_SECS, 300);
        assert_eq!(RECONNECT_GREETINGS_PER_HOUR, 4);
        assert_eq!(HEARTBEAT_SECS, 3600);
        assert_eq!(HEARTBEAT_SLACK_SECS, 60);
        assert_eq!(HEARTBEAT_PERIOD_SECS, HEARTBEAT_SECS + HEARTBEAT_SLACK_SECS);
        assert_eq!(HEARTBEAT_PERIOD_SECS, 3660);
        assert_eq!(PEER_MISSED_HEARTBEATS_BEFORE_AGE_OUT, 3);
        assert_eq!(
            HEARTBEAT_PERIOD_SECS * u64::from(PEER_MISSED_HEARTBEATS_BEFORE_AGE_OUT),
            10980
        );
    }

    /// The heartbeat ticker runs on the period; the sweeps poll on the bare heartbeat,
    /// so a window derived from the period is swept within an hour of elapsing.
    /// The tickers belong to the node runtime, so the scan reads the `node` module's
    /// production code wherever in that module they live.
    #[test]
    fn only_the_heartbeat_ticker_carries_the_slack() {
        let mesh = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("mesh");
        let code = source_scan::module_code(&mesh, "node");
        let roots: Vec<&Path> = code.iter().map(|(path, _)| path.as_path()).collect();
        let body = |name: &str| {
            source_scan::functions_named(name, &roots)
                .unwrap_or_else(|err| panic!("{err}"))
                .text
        };
        assert!(
            body("announce_periodically").contains("Duration::from_secs(HEARTBEAT_PERIOD_SECS)"),
            "announce_periodically ticks on the period, slack included"
        );
        for sweep in ["sweep_peers", "sweep_envoy_memory", "sweep_pending"] {
            let text = body(sweep);
            assert!(
                text.contains("Duration::from_secs(HEARTBEAT_SECS)")
                    && !text.contains("HEARTBEAT_PERIOD_SECS"),
                "{sweep} polls on the bare heartbeat, so a window derived from the period is \
                 swept within an hour of elapsing"
            );
        }
        let production = source_scan::module_text(&mesh, "node");
        assert_eq!(
            production
                .matches("Duration::from_secs(HEARTBEAT_PERIOD_SECS)")
                .count(),
            1,
            "announce_periodically is the one ticker on the period"
        );
        assert_eq!(
            production
                .matches("Duration::from_secs(HEARTBEAT_SECS)")
                .count(),
            3,
            "sweep_peers, sweep_envoy_memory and sweep_pending are the only tickers on the bare heartbeat"
        );
        // Whole tokens outside `use` items, since an import names the constant without reading it.
        let mut in_use = false;
        let uses: usize = production
            .lines()
            .filter(|line| {
                in_use |= line.trim_start().starts_with("use ");
                let counted = !in_use;
                in_use &= !line.contains(';');
                counted
            })
            .map(|line| {
                line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .filter(|word| *word == "HEARTBEAT_SECS")
                    .count()
            })
            .sum();
        assert_eq!(
            uses, 4,
            "node reads HEARTBEAT_SECS only in the three bare-heartbeat tickers and the hooks' refire check"
        );
    }

    #[test]
    fn encode_layout_is_magic_version_name() {
        let bytes = AnnounceAppData {
            version: 1,
            display_name: Some("Alex".to_string()),
        }
        .encode()
        .unwrap();

        assert_eq!(bytes, b"SCOPE\x00\x01Alex");
    }

    #[test]
    fn codec_round_trips_with_and_without_name() {
        for name in [None, Some("Alex".to_string()), Some("Zoë".to_string())] {
            let data = AnnounceAppData {
                version: MESH_PROTOCOL_VERSION,
                display_name: name,
            };
            assert_eq!(AnnounceAppData::decode(&data.encode().unwrap()), Some(data));
        }
    }

    #[test]
    fn encode_accepts_64_byte_name_and_rejects_65() {
        let ok = AnnounceAppData {
            version: 1,
            display_name: Some("a".repeat(64)),
        };
        assert_eq!(AnnounceAppData::decode(&ok.encode().unwrap()), Some(ok));

        let err = AnnounceAppData {
            version: 1,
            display_name: Some("a".repeat(65)),
        }
        .encode()
        .unwrap_err()
        .to_string();
        assert!(err.contains("mesh.display_name"), "{err}");
        assert!(err.contains("65 bytes"), "{err}");
    }

    #[test]
    fn encode_rejects_control_and_invisible_characters_naming_the_key() {
        for (name, code_point) in [
            ("\u{1b}[2Jname", "U+001B"),
            ("Al\u{202E}ex", "U+202E"),
            ("zero\u{200B}width", "U+200B"),
        ] {
            let err = AnnounceAppData {
                version: 1,
                display_name: Some(name.to_string()),
            }
            .encode()
            .unwrap_err()
            .to_string();
            assert!(err.contains("mesh.display_name"), "{name:?}: {err}");
            assert!(err.contains(code_point), "{name:?}: {err}");
        }

        let ok = AnnounceAppData {
            version: 1,
            display_name: Some("Zoë".to_string()),
        };
        assert_eq!(AnnounceAppData::decode(&ok.encode().unwrap()), Some(ok));
    }

    #[test]
    fn decode_rejects_short_wrong_magic_oversized_and_invalid_utf8() {
        assert_eq!(AnnounceAppData::decode(&announce(b"\x00")), None);
        assert_eq!(AnnounceAppData::decode(b""), None);
        assert_eq!(AnnounceAppData::decode(b"LXMF\x00\x01Alex"), None);
        assert_eq!(AnnounceAppData::decode(b"COYM\x00\x01Alex"), None);
        assert_eq!(
            AnnounceAppData::decode(&announce(b"\x00\x01\xff\xfe")),
            None
        );
        let mut oversized = announce(b"\x00\x01");
        oversized.extend(std::iter::repeat_n(b'a', 65));
        assert_eq!(AnnounceAppData::decode(&oversized), None);
    }

    #[test]
    fn decode_reads_version_big_endian() {
        let decoded = AnnounceAppData::decode(&announce(b"\x01\x02")).unwrap();
        assert_eq!(decoded.version, 0x0102);
        assert_eq!(decoded.display_name, None);
    }

    #[test]
    fn decode_rejects_control_characters_in_display_name() {
        for name in ["\u{1b}[2Jname", "na\rme", "name\n", "\u{7f}name", "na\tme"] {
            let mut bytes = announce(b"\x00\x01");
            bytes.extend_from_slice(name.as_bytes());
            assert_eq!(AnnounceAppData::decode(&bytes), None, "{name:?}");
        }
    }

    #[test]
    fn decode_rejects_spoofing_format_characters_but_keeps_plain_non_ascii() {
        for name in [
            "\u{202E}evil",
            "zero\u{200B}width",
            "join\u{2060}er",
            "\u{FEFF}bom",
        ] {
            let mut bytes = announce(b"\x00\x01");
            bytes.extend_from_slice(name.as_bytes());
            assert_eq!(AnnounceAppData::decode(&bytes), None, "{name:?}");
        }

        let mut bytes = announce(b"\x00\x01");
        bytes.extend_from_slice("Zoë".as_bytes());
        let decoded = AnnounceAppData::decode(&bytes).unwrap();
        assert_eq!(decoded.display_name.as_deref(), Some("Zoë"));
    }

    /// Every range `is_control_or_invisible` rejects beyond `char::is_control`.
    const FORMAT_CHARACTER_RANGES: &[(RangeInclusive<char>, &str)] = &[
        ('\u{00AD}'..='\u{00AD}', "soft hyphen"),
        ('\u{0600}'..='\u{0605}', "Arabic number signs"),
        ('\u{061C}'..='\u{061C}', "Arabic letter mark"),
        ('\u{06DD}'..='\u{06DD}', "Arabic end of ayah"),
        ('\u{070F}'..='\u{070F}', "Syriac abbreviation mark"),
        ('\u{0890}'..='\u{0891}', "Arabic pound and piastre marks"),
        ('\u{08E2}'..='\u{08E2}', "Arabic disputed end of ayah"),
        ('\u{180E}'..='\u{180E}', "Mongolian vowel separator"),
        ('\u{200B}'..='\u{200F}', "zero width and bidi marks"),
        ('\u{2028}'..='\u{2029}', "line and paragraph separators"),
        ('\u{202A}'..='\u{202E}', "bidi embeddings and overrides"),
        (
            '\u{2060}'..='\u{206F}',
            "word joiner through nominal digit shapes",
        ),
        ('\u{FEFF}'..='\u{FEFF}', "byte order mark"),
        ('\u{FFF9}'..='\u{FFFB}', "interlinear annotation"),
        ('\u{110BD}'..='\u{110BD}', "Kaithi number sign"),
        ('\u{110CD}'..='\u{110CD}', "Kaithi number sign above"),
        (
            '\u{13430}'..='\u{1343F}',
            "Egyptian hieroglyph format controls",
        ),
        ('\u{1BCA0}'..='\u{1BCA3}', "shorthand format controls"),
        ('\u{1D173}'..='\u{1D17A}', "musical symbol beams and slurs"),
        ('\u{E0000}'..='\u{E007F}', "tag characters"),
    ];

    #[test]
    fn decode_rejects_every_format_character_class() {
        let decode_name = |name: &str| {
            let mut bytes = announce(b"\x00\x01");
            bytes.extend_from_slice(name.as_bytes());
            AnnounceAppData::decode(&bytes)
        };

        for (range, what) in FORMAT_CHARACTER_RANGES {
            for c in [*range.start(), *range.end()] {
                assert!(is_control_or_invisible(c), "{what} U+{:04X}", u32::from(c));
                assert_eq!(decode_name(&format!("Al{c}ex")), None, "{what}");
            }
        }
        for c in ['\u{00AC}', '\u{0606}', '\u{FE10}', '\u{E01F0}'] {
            assert!(!is_control_or_invisible(c), "U+{:04X}", u32::from(c));
            assert!(!is_variation_selector(c), "U+{:04X}", u32::from(c));
        }
        for name in [
            "so\u{00AD}ft",
            "\u{061C}arabic",
            "mongol\u{180E}ian",
            "tag\u{E0041}",
        ] {
            assert_eq!(decode_name(name), None, "{name:?}");
        }
        assert!(!"Zoë 🌊 ok".chars().any(is_control_or_invisible));
    }

    #[test]
    fn variation_selectors_decode_verbatim_and_are_dropped_only_from_display_text() {
        let heart = "Alex \u{2764}\u{FE0F}";
        let mut bytes = announce(b"\x00\x01");
        bytes.extend_from_slice(heart.as_bytes());
        let decoded = AnnounceAppData::decode(&bytes).unwrap();
        assert_eq!(decoded.display_name.as_deref(), Some(heart));
        assert_eq!(
            crate::mesh::display_text(heart, 64).as_deref(),
            Some("Alex \u{2764}")
        );

        for c in ['\u{FE00}', '\u{FE0F}', '\u{E0100}', '\u{E01EF}'] {
            assert!(is_variation_selector(c), "U+{:04X}", u32::from(c));
            assert!(!is_control_or_invisible(c), "U+{:04X}", u32::from(c));
        }
        let encoded = AnnounceAppData {
            version: 1,
            display_name: Some(heart.to_string()),
        }
        .encode()
        .unwrap();
        assert_eq!(
            AnnounceAppData::decode(&encoded)
                .unwrap()
                .display_name
                .as_deref(),
            Some(heart)
        );
    }

    #[test]
    fn app_data_carries_only_version_and_display_name() {
        let mut session: Session = serde_yaml::from_str(
            "model: provider:test\nmessages:\n  - role: user\n    content: secret objective text about the roadmap\n  - role: assistant\n    content: edit /Users/aclarke/code/coyote\n",
        )
        .unwrap();
        session.set_name("secret-session-name".to_string());
        let config = MeshConfig {
            display_name: Some("Alex".to_string()),
            person_name: Some("secret-person-name".to_string()),
            share_session_name: true,
            ..MeshConfig::default()
        };

        let bytes = announce_app_data(&config, None).unwrap();

        let contains = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
        assert!(contains(b"Alex"), "the probe must be able to match");
        for secret in [
            b"secret-session-name".as_slice(),
            b"secret-person-name",
            b"secret objective text",
            b"roadmap",
            b"/Users/aclarke/code/coyote",
        ] {
            assert!(
                !contains(secret),
                "{} leaked into app_data",
                String::from_utf8_lossy(secret)
            );
        }
        assert_eq!(bytes.len(), HEADER_LEN + "Alex".len());
        assert_eq!(session.name(), "secret-session-name");
        assert_eq!(session.messages().len(), 2);
    }

    #[test]
    fn public_interface_withholds_display_name_unless_opted_in() {
        let base = MeshConfig {
            display_name: Some("Alex".to_string()),
            interfaces: vec![MeshInterface::Lan, public()],
            display_name_on_public: false,
            ..MeshConfig::default()
        };
        assert_eq!(decoded_name(&base), None);

        let opted_in = MeshConfig {
            display_name_on_public: true,
            ..base.clone()
        };
        assert_eq!(decoded_name(&opted_in), Some("Alex".to_string()));

        let private_only = MeshConfig {
            interfaces: vec![MeshInterface::Lan, private()],
            ..base
        };
        assert_eq!(decoded_name(&private_only), Some("Alex".to_string()));
    }

    mod agent_label {
        use super::*;

        fn labelled(config: &MeshConfig, agent: &str) -> Option<String> {
            let bytes = announce_app_data(config, Some(agent)).unwrap();
            AnnounceAppData::decode(&bytes).unwrap().display_name
        }

        fn named(name: &str) -> MeshConfig {
            MeshConfig {
                display_name: Some(name.to_string()),
                ..MeshConfig::default()
            }
        }

        #[test]
        fn spaces_around_the_agent_name_are_dropped_from_the_label() {
            assert_eq!(
                labelled(&named("alice"), "  pr-reviewer  ").as_deref(),
                Some("alice . pr-reviewer")
            );
        }

        #[test]
        fn an_agent_session_announces_the_name_with_the_agent_and_a_plain_one_the_name() {
            let config = named("alice");
            assert_eq!(
                labelled(&config, "pr-reviewer").as_deref(),
                Some("alice . pr-reviewer")
            );
            assert_eq!(decoded_name(&config).as_deref(), Some("alice"));
        }

        #[test]
        fn the_label_follows_the_name_on_public_and_never_stands_in_for_it() {
            let withheld = MeshConfig {
                interfaces: vec![MeshInterface::Lan, public()],
                display_name_on_public: false,
                ..named("alice")
            };
            assert_eq!(labelled(&withheld, "pr-reviewer"), None);

            let opted_in = MeshConfig {
                display_name_on_public: true,
                ..withheld
            };
            assert_eq!(
                labelled(&opted_in, "pr-reviewer").as_deref(),
                Some("alice . pr-reviewer")
            );

            assert_eq!(labelled(&MeshConfig::default(), "pr-reviewer"), None);
        }

        #[test]
        fn a_long_label_cuts_the_agent_at_a_char_boundary_and_keeps_the_name() {
            let name = "a".repeat(50);
            let label = labelled(&named(&name), &"\u{e9}".repeat(10)).unwrap();
            assert_eq!(label, format!("{name} . {}", "\u{e9}".repeat(5)));
            assert!(label.len() <= MAX_DISPLAY_NAME_BYTES, "{}", label.len());

            let name = "a".repeat(58);
            assert_eq!(
                labelled(&named(&name), "pr reviewer"),
                Some(format!("{name} . pr")),
                "the cut lands after the space, which is trimmed"
            );

            let name = "a".repeat(60);
            assert_eq!(
                labelled(&named(&name), "pr-reviewer"),
                Some(format!("{name} . p"))
            );

            for name in ["a".repeat(61), "a".repeat(64)] {
                assert_eq!(
                    labelled(&named(&name), "pr-reviewer").as_deref(),
                    Some(name.as_str()),
                    "no room for one agent char"
                );
            }
        }

        #[test]
        fn an_agent_with_a_control_or_invisible_char_leaves_the_name_alone() {
            for agent in ["pr\u{1b}[2J", "pr\u{200B}reviewer", "pr\nreviewer"] {
                assert_eq!(
                    labelled(&named("alice"), agent).as_deref(),
                    Some("alice"),
                    "{agent:?}"
                );
            }
        }

        #[test]
        fn a_label_that_fits_exactly_is_kept_whole() {
            let name = "a".repeat(64 - " . pr-reviewer".len());
            let label = labelled(&named(&name), "pr-reviewer").unwrap();
            assert_eq!(label, format!("{name} . pr-reviewer"));
            assert_eq!(label.len(), MAX_DISPLAY_NAME_BYTES);
        }

        #[test]
        fn an_empty_or_blank_agent_name_leaves_the_name_alone() {
            for agent in ["", " ", "   "] {
                assert_eq!(
                    labelled(&named("alice"), agent).as_deref(),
                    Some("alice"),
                    "{agent:?}"
                );
            }
        }

        #[test]
        fn a_four_byte_agent_char_is_kept_whole_or_dropped_never_split() {
            let name = "a".repeat(57);
            assert_eq!(
                labelled(&named(&name), "\u{1F980}\u{1F980}"),
                Some(format!("{name} . \u{1F980}"))
            );
            let name = "a".repeat(58);
            assert_eq!(
                labelled(&named(&name), "\u{1F980}").as_deref(),
                Some(name.as_str()),
                "three bytes of room cannot hold a four-byte char"
            );
        }

        /// The label never makes the announce refuse to encode: for every name length up
        /// to the cap and a spread of agent names, the bytes encode, decode, stay within
        /// the cap and start with the untouched name.
        #[test]
        fn no_agent_name_makes_a_valid_name_fail_to_announce() {
            let agents = [
                "pr-reviewer",
                "a",
                "\u{e9}\u{e9}\u{e9}",
                "\u{1F980}x",
                "x y z",
                "Alex \u{2764}\u{FE0F}",
                &"z".repeat(200),
            ];
            for len in 1..=MAX_DISPLAY_NAME_BYTES {
                let name = "n".repeat(len);
                for agent in agents {
                    let bytes = announce_app_data(&named(&name), Some(agent))
                        .unwrap_or_else(|err| panic!("{len} {agent:?}: {err}"));
                    let decoded = AnnounceAppData::decode(&bytes)
                        .and_then(|data| data.display_name)
                        .unwrap_or_else(|| panic!("{len} {agent:?}: does not decode"));
                    assert!(decoded.len() <= MAX_DISPLAY_NAME_BYTES);
                    assert!(decoded.starts_with(&name), "{decoded:?}");
                    let rest = &decoded[name.len()..];
                    assert!(rest.is_empty() || rest.starts_with(" . "), "{decoded:?}");
                }
            }
        }
    }
}
