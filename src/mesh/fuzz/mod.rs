//! An `arbitrary`-based fuzz harness for the mesh protocol parsers and state machines,
//! run as part of the ordinary test suite. The crate is bin-only (no `[lib]` target), so
//! `cargo-fuzz` cannot link against it. Instead every target
//! here derives structured inputs with `arbitrary::Arbitrary` from a seeded byte stream and
//! checks them against a semantic oracle in `oracles.rs`: a spec-derived predicate, a
//! reference model, or a round-trip law, never merely "did not panic".
//!
//! Budget. Each target replays its committed corpus first (`corpus/<target>/*.bin`, sorted
//! by file name; the dispatch target, which has no wire bytes of its own, replays
//! `corpus/envelope/`), then runs its random budget and prints one
//! `mesh-fuzz target=... seed=... corpus=... iterations=... elapsed_ms=...` line. By
//! default the budget is `DEFAULT_ITERS` iterations or `TARGET_WALL_CAP`, whichever comes
//! first, and a cap that stops the loop early prints a `WALL CAP HIT` line as well. The
//! cap guards that CI default only: setting `COYOTE_MESH_FUZZ_ITERS` to a count is a
//! deliberate soak, so exactly that many iterations run and the cap is lifted.
//! `COYOTE_MESH_FUZZ_SEED` (decimal or `0x` hex) replaces `DEFAULT_SEED`; the same seed
//! yields the same inputs, so a run is reproducible on every platform.
//! `COYOTE_MESH_FUZZ_WRITE_CORPUS=1` rewrites the codec corpus files that carry a wire
//! identifier from the live constants instead of checking them.
//!
//! Reproducing a failure. A violation prints the target, the seed, the iteration (or corpus
//! file), the oracle's text and the input as hex, and writes the input to
//! `target/mesh-fuzz-failures/<target>-<seed>-<iteration>.bin` (under `CARGO_TARGET_DIR`
//! when set). Iteration `i` under seed `s` is generated from
//! `SplitMix::new(s ^ i * 0x9E3779B97F4A7C15)`, so every input is reproducible from the
//! seed; the receipt target's ephemeral sealing keys also depend on the iteration order,
//! which the same seed reproduces, and its sealed bytes on how many kind-`0x01` corpus
//! files were replayed first, since each advances the shared seal stream. Adding one such
//! file changes the ciphertext of later iterations but not the sequences they shape.
//!
//! Promoting a failure. Copy the written `.bin` into `corpus/<target>/` under a name of the
//! form `<area>-<short-description>.bin` (see `corpus/README.md`); every later run
//! replays it before any random iteration. The envelope and codec targets write the wire
//! bytes the oracle judged. The dispatch target writes the raw `Unstructured` buffer its
//! path and envelope were shaped from. The receipt target judges a whole event sequence
//! whose sealed bodies depend on the bench they were built against, so it writes `0x01`
//! and the raw `Unstructured` buffer the sequence was shaped from; replay shapes the same
//! sequence again. A `receipt/` file starting `0x00` is instead one body, replayed as a
//! single `Garbage` event.

mod oracles;

use arbitrary::{Arbitrary, Unstructured};
use rns_transport::rand_core::{CryptoRng, RngCore};
use std::cell::RefCell;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(super) const DEFAULT_ITERS: u64 = 2000;
pub(super) const TARGET_WALL_CAP: Duration = Duration::from_secs(10);
const ITERS_ENV: &str = "COYOTE_MESH_FUZZ_ITERS";
const SEED_ENV: &str = "COYOTE_MESH_FUZZ_SEED";
const WRITE_CORPUS_ENV: &str = "COYOTE_MESH_FUZZ_WRITE_CORPUS";
const DEFAULT_SEED: u64 = 0xC07E_5EED_2026_0001;
/// The splitmix64 increment, also the per-iteration seed spreader.
const GOLDEN: u64 = 0x9E37_79B9_7F4A_7C15;
const MIN_INPUT_BYTES: u64 = 64;
const MAX_INPUT_BYTES: u64 = 4096;
/// Bytes of a failing input printed as hex before the dump is cut short.
const HEX_PRINT_CAP: usize = 4096;

/// splitmix64. `Copy` on purpose: a copy replays the same stream, which is what the LXMF
/// sealing call wants from its `CryptoRngCore + Copy` bound; callers that need independent
/// streams take a `fork`.
#[derive(Clone, Copy)]
struct SplitMix {
    state: u64,
}

impl SplitMix {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next(&mut self) -> u64 {
        self.state = self.state.wrapping_add(GOLDEN);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A generator seeded from this one's next output, so its stream is independent.
    fn fork(&mut self) -> Self {
        Self::new(self.next())
    }
}

impl RngCore for SplitMix {
    fn next_u32(&mut self) -> u32 {
        (self.next() >> 32) as u32
    }

    fn next_u64(&mut self) -> u64 {
        self.next()
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        rns_transport::rand_core::impls::fill_bytes_via_next(self, dest)
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rns_transport::rand_core::Error> {
        self.fill_bytes(dest);
        Ok(())
    }
}

// Test-only: the identities it mints are fixtures, not keys anyone relies on.
impl CryptoRng for SplitMix {}

/// `Ok(None)` when unset or blank, `Ok(Some(n))` for a decimal count, `Err(text)` for
/// anything else.
fn parse_iters(value: Option<&OsStr>) -> Result<Option<u64>, String> {
    let Some(value) = value else { return Ok(None) };
    let text = value.to_string_lossy();
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    text.parse().map(Some).map_err(|_| text.to_string())
}

/// As `parse_iters`, also accepting `0x`-prefixed hex.
fn parse_seed(value: Option<&OsStr>) -> Result<Option<u64>, String> {
    let Some(value) = value else { return Ok(None) };
    let text = value.to_string_lossy();
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let parsed = match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => text.parse(),
    };
    parsed.map(Some).map_err(|_| text.to_string())
}

/// The parsed setting, or `default` with a note when the text was not a number.
fn or_default(name: &str, parsed: Result<Option<u64>, String>, default: u64) -> u64 {
    match parsed {
        Ok(Some(value)) => value,
        Ok(None) => default,
        Err(text) => {
            eprintln!("mesh-fuzz: {name}={text:?} is not a number; using the default {default}");
            default
        }
    }
}

/// The random budget of one target. An explicit iteration count is a deliberate soak and
/// runs uncapped; the default (and an unparseable setting) runs under `TARGET_WALL_CAP`.
#[derive(Debug, PartialEq)]
struct Budget {
    requested: u64,
    wall_cap: Option<Duration>,
}

fn budget(iters: Result<Option<u64>, String>) -> Budget {
    match iters {
        Ok(Some(requested)) => Budget {
            requested,
            wall_cap: None,
        },
        parsed => Budget {
            requested: or_default(ITERS_ENV, parsed, DEFAULT_ITERS),
            wall_cap: Some(TARGET_WALL_CAP),
        },
    }
}

fn corpus_dir(target: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join("mesh")
        .join("fuzz")
        .join("corpus")
        .join(target)
}

/// Every `.bin` under the target's corpus directory, sorted by path. The corpus is
/// committed, so a missing directory is a bug, not an empty corpus.
fn corpus_files(target: &str) -> Vec<PathBuf> {
    let dir = corpus_dir(target);
    let entries = fs::read_dir(&dir)
        .unwrap_or_else(|err| panic!("no fuzz corpus at {}: {err}", dir.display()));
    let mut files: Vec<PathBuf> = entries
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "bin"))
        .collect();
    files.sort();
    files
}

fn hex_dump(bytes: &[u8]) -> String {
    let shown = &bytes[..bytes.len().min(HEX_PRINT_CAP)];
    let mut text: String = shown.iter().map(|byte| format!("{byte:02x}")).collect();
    if bytes.len() > HEX_PRINT_CAP {
        text.push_str(&format!(
            " ... ({} more bytes not shown)",
            bytes.len() - HEX_PRINT_CAP
        ));
    }
    text
}

/// Prints everything needed to reproduce the violation, writes the input under the target
/// directory, then fails the test.
fn fail(target: &str, seed: u64, case: &str, violation: &str, input: &[u8]) -> ! {
    eprintln!("mesh-fuzz FAILURE target={target} seed={seed:#018x} case={case}");
    eprintln!("mesh-fuzz violation: {violation}");
    eprintln!(
        "mesh-fuzz input ({} bytes): {}",
        input.len(),
        hex_dump(input)
    );
    let dir = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("target"))
        .join("mesh-fuzz-failures");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{target}-{seed:016x}-{case}.bin"));
    fs::write(&path, input).unwrap();
    eprintln!("mesh-fuzz input written to {}", path.display());
    panic!("mesh-fuzz target {target} violated its oracle at {case}: {violation}");
}

/// An oracle violation on a random iteration, with the bytes that reproduce it: wire bytes,
/// or for the dispatch and receipt targets the `Unstructured` buffer the input was shaped from.
struct Violation {
    what: String,
    input: Vec<u8>,
}

impl Violation {
    fn new(what: String, input: Vec<u8>) -> Self {
        Self { what, input }
    }
}

/// Replays the target's own corpus, then runs the random budget. `replay` checks one
/// corpus file; `random` checks one generated value, given also the buffer it was shaped
/// from, and on a violation hands back the bytes that reproduce it.
fn run_target<T: for<'a> Arbitrary<'a>>(
    target: &str,
    seed: u64,
    replay: impl Fn(&[u8]) -> Result<(), String>,
    random: impl Fn(&[u8], T) -> Result<(), Violation>,
) {
    run_target_seeded_from(target, target, seed, replay, random);
}

/// `run_target` with the replay files taken from another target's corpus.
fn run_target_seeded_from<T: for<'a> Arbitrary<'a>>(
    target: &str,
    corpus: &str,
    seed: u64,
    replay: impl Fn(&[u8]) -> Result<(), String>,
    random: impl Fn(&[u8], T) -> Result<(), Violation>,
) {
    let Budget {
        requested,
        wall_cap,
    } = budget(parse_iters(std::env::var_os(ITERS_ENV).as_deref()));
    let files = corpus_files(corpus);
    for path in &files {
        let bytes = fs::read(path).unwrap();
        let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
        if let Err(violation) = replay(&bytes) {
            fail(target, seed, &format!("corpus-{stem}"), &violation, &bytes);
        }
    }
    let start = Instant::now();
    let mut completed = 0;
    let mut skipped = 0;
    while completed < requested && wall_cap.is_none_or(|cap| start.elapsed() < cap) {
        let iteration = completed;
        let mut rng = SplitMix::new(seed ^ iteration.wrapping_mul(GOLDEN));
        let len = MIN_INPUT_BYTES + rng.next() % (MAX_INPUT_BYTES - MIN_INPUT_BYTES + 1);
        let mut buf = vec![0u8; usize::try_from(len).unwrap()];
        rng.fill_bytes(&mut buf);
        match T::arbitrary_take_rest(Unstructured::new(&buf)) {
            Ok(value) => {
                if let Err(violation) = random(&buf, value) {
                    fail(
                        target,
                        seed,
                        &iteration.to_string(),
                        &violation.what,
                        &violation.input,
                    );
                }
            }
            Err(_) => skipped += 1,
        }
        completed += 1;
    }
    let elapsed = start.elapsed();
    match wall_cap {
        Some(cap) => {
            assert!(
                completed == requested || elapsed >= cap,
                "{target}: stopped after {completed} of {requested} iterations at {elapsed:?} without reaching the wall cap"
            );
            assert!(
                elapsed < cap + Duration::from_secs(5),
                "{target}: one iteration overran the wall cap by more than 5 s ({elapsed:?})"
            );
        }
        None => assert_eq!(
            completed, requested,
            "{target}: a soak runs every requested iteration"
        ),
    }
    eprintln!(
        "mesh-fuzz target={target} seed={seed:#018x} corpus={} iterations={completed} elapsed_ms={}",
        files.len(),
        elapsed.as_millis()
    );
    if completed < requested {
        eprintln!(
            "mesh-fuzz target={target} WALL CAP HIT after {completed} of {requested} iterations"
        );
    }
    if skipped > 0 {
        eprintln!(
            "mesh-fuzz target={target} skipped={skipped} (inputs `arbitrary` could not shape)"
        );
    }
}

fn seed() -> u64 {
    or_default(
        SEED_ENV,
        parse_seed(std::env::var_os(SEED_ENV).as_deref()),
        DEFAULT_SEED,
    )
}

/// The dispatch tier has no frame bytes of its own to replay: the library decodes the
/// frame, so the envelope corpus stands in as the request data on every known path and on
/// one unregistered path.
#[test]
fn fuzz_dispatch_authorizes_every_request_exactly_as_the_trust_model_predicts() {
    let seed = seed();
    let fixture = oracles::DispatchFixture::new(&mut SplitMix::new(seed));
    run_target_seeded_from(
        "dispatch",
        "envelope",
        seed,
        |bytes| oracles::check_dispatch_bytes(&fixture, bytes),
        |buf, request: oracles::DispatchGen| {
            let (path_hash, data) = request.into_input();
            oracles::check_dispatch_value(&fixture, path_hash, &data)
                .map_err(|what| Violation::new(what, buf.to_vec()))
        },
    );
}

#[test]
fn fuzz_envelope_parser_matches_the_oracle_predicate_and_round_trips() {
    let seed = seed();
    run_target(
        "envelope",
        seed,
        oracles::check_envelope_bytes,
        |_, envelope: oracles::EnvelopeGen| {
            let value = envelope.into_value();
            let bytes = oracles::packed(&value);
            oracles::check_envelope_wire_and_value(&bytes, &value)
                .map_err(|what| Violation::new(what, bytes))
        },
    );
}

#[test]
fn fuzz_receipt_pipeline_follows_the_stage_order_and_the_dedup_model() {
    let seed = seed();
    let fixture = oracles::ReceiptFixture::new(&mut SplitMix::new(seed));
    run_target(
        "receipt",
        seed,
        |bytes| oracles::check_receipt_file(&fixture, bytes),
        |buf, sequence: oracles::Sequence| {
            oracles::check_receipt_sequence(&fixture, sequence).map_err(|what| {
                let mut input = Vec::with_capacity(buf.len() + 1);
                input.push(oracles::RECEIPT_SEQUENCE);
                input.extend_from_slice(buf);
                Violation::new(what, input)
            })
        },
    );
}

#[test]
fn fuzz_receipt_oracle_spends_the_deferral_budget_a_heartbeat_after_three_sightings() {
    let fixture = oracles::ReceiptFixture::new(&mut SplitMix::new(seed()));
    oracles::check_receipt_deferral_budget(&fixture).unwrap_or_else(|what| panic!("{what}"));
}

#[test]
fn fuzz_codecs_refuse_only_what_the_oracles_name_and_re_encode_stably() {
    let seed = seed();
    let fixture = oracles::CodecFixture::new();
    run_target(
        "codecs",
        seed,
        |bytes| oracles::check_codec_bytes(&fixture, bytes),
        |_, bundle: oracles::CodecBundle| {
            for bytes in bundle.into_tagged_inputs() {
                oracles::check_codec_bytes(&fixture, &bytes)
                    .map_err(|what| Violation::new(what, bytes))?;
            }
            Ok(())
        },
    );
}

#[test]
fn fuzz_budget_lifts_the_wall_cap_only_for_an_explicit_iteration_count() {
    let capped_default = Budget {
        requested: DEFAULT_ITERS,
        wall_cap: Some(TARGET_WALL_CAP),
    };
    assert_eq!(
        budget(Ok(Some(50))),
        Budget {
            requested: 50,
            wall_cap: None,
        }
    );
    assert_eq!(budget(Ok(None)), capped_default);
    assert_eq!(budget(Err("lots".to_string())), capped_default);
}

#[test]
fn fuzz_run_target_replays_every_corpus_file_before_the_first_random_iteration() {
    let requested = budget(parse_iters(std::env::var_os(ITERS_ENV).as_deref())).requested;
    let files = corpus_files("envelope");
    let order: RefCell<Vec<&'static str>> = RefCell::new(Vec::new());
    let replayed: RefCell<Vec<Vec<u8>>> = RefCell::new(Vec::new());
    run_target::<u8>(
        "envelope",
        DEFAULT_SEED,
        |bytes| {
            order.borrow_mut().push("replay");
            replayed.borrow_mut().push(bytes.to_vec());
            Ok(())
        },
        |_, _| {
            order.borrow_mut().push("random");
            Ok(())
        },
    );
    let expected: Vec<Vec<u8>> = files.iter().map(|path| fs::read(path).unwrap()).collect();
    assert_eq!(*replayed.borrow(), expected);
    let order = order.borrow();
    assert!(order[..files.len()].iter().all(|step| *step == "replay"));
    assert!(order[files.len()..].iter().all(|step| *step == "random"));
    if requested > 0 {
        assert!(
            order.len() > files.len(),
            "the random budget must run at least once"
        );
    }
}

#[test]
fn fuzz_receipt_boundary_corpus_lengths_are_pinned() {
    use super::propagation_fetch::{MAX_FETCHED_MESSAGE_BYTES, MIN_FETCHED_MESSAGE_BYTES};
    let body_len = |name: &str| {
        let on_disk = fs::metadata(corpus_dir("receipt").join(name))
            .unwrap()
            .len();
        usize::try_from(on_disk).unwrap() - 1
    };
    assert_eq!(
        body_len("prop-undersize-111.bin"),
        MIN_FETCHED_MESSAGE_BYTES - 1
    );
    assert_eq!(
        body_len("prop-exact-min-112-zeros.bin"),
        MIN_FETCHED_MESSAGE_BYTES
    );
    assert_eq!(
        body_len("prop-oversize-131073.bin"),
        MAX_FETCHED_MESSAGE_BYTES + 1
    );
}

/// The codec corpus files that spell a wire identifier or a store version are derived
/// from the live constants, so a rename of the magic or a type tag, or a store bump,
/// regenerates them instead of leaving the corpus replaying the old bytes.
/// `WRITE_CORPUS_ENV=1` writes the derived bytes in place of checking them. Either way
/// each file must still reach the decoder outcome its name describes, so a regenerated
/// file cannot silently stop exercising it.
#[test]
fn fuzz_codec_corpus_files_carrying_wire_identifiers_are_built_from_the_live_constants() {
    use super::announce::{ANNOUNCE_MAGIC, AnnounceAppData};
    use super::knock::{KNOCK_TYPE, KnockMessage, decode_knock_message};
    use super::message::{PEER_MESSAGE_TYPE, PeerLxmf, decode_peer_lxmf};
    use super::pending::{
        CorrelationKind, PENDING_RECORD_VERSION, PendingRecord, PendingState, SentBy,
    };
    use lxmf_core::constants::{FIELD_CUSTOM_DATA, FIELD_CUSTOM_TYPE};
    use oracles::{
        TAG_ANNOUNCE, TAG_KNOCK_FIELDS, TAG_PEER_FIELDS, TAG_PENDING, inbound_with, unpack_whole,
    };
    use rmpv::Value;

    fn announce(version: [u8; 2], name: &[u8]) -> Vec<u8> {
        [&[TAG_ANNOUNCE][..], &ANNOUNCE_MAGIC, &version, name].concat()
    }
    fn lxmf_fields(tag: u8, custom_type: &str, data: Vec<(Value, Value)>) -> Vec<u8> {
        let fields = Value::Map(vec![
            (Value::from(FIELD_CUSTOM_TYPE), Value::from(custom_type)),
            (Value::from(FIELD_CUSTOM_DATA), Value::Map(data)),
        ]);
        let mut bytes = vec![tag];
        rmpv::encode::write_value(&mut bytes, &fields).unwrap();
        bytes
    }
    fn pending_line_with_unknown_field() -> Vec<u8> {
        let record = PendingRecord {
            version: PENDING_RECORD_VERSION,
            id: "q1".to_string(),
            peer_destination: "0b".repeat(16),
            peer_identity: "0a".repeat(16),
            thread: "q1".to_string(),
            question: "what time is it".to_string(),
            sent_at: "2027-01-15T05:13:20Z".into(),
            timeout_at: "2027-01-15T05:23:20Z".into(),
            state: PendingState::Open,
            reply: None,
            kind: CorrelationKind::Ask,
            profile: None,
            sent_by: SentBy::Human,
        };
        let mut object = serde_json::to_value(&record).unwrap();
        object["later_field"] = serde_json::Value::from("refused");
        let mut bytes = vec![TAG_PENDING];
        bytes.extend(serde_json::to_string(&object).unwrap().into_bytes());
        bytes.push(b'\n');
        bytes
    }

    enum Outcome {
        AnnounceVersion(u16),
        NotAnAnnounce,
        PeerNameHashLength,
        KnockNameHashLength,
        PendingUnknownField,
    }
    const NAME_HASH_LENGTH_REASON: &str = "name_hash is not 10 bytes";

    let expected = [
        (
            "ann-announce-version-ffff.bin",
            announce([0xff, 0xff], b"Alex"),
            Outcome::AnnounceVersion(0xffff),
        ),
        (
            "ann-announce-name-65-bytes.bin",
            announce([0x00, 0x01], &[b'a'; 65]),
            Outcome::NotAnAnnounce,
        ),
        (
            "msg-peer-name-hash-nine-bytes.bin",
            lxmf_fields(
                TAG_PEER_FIELDS,
                PEER_MESSAGE_TYPE,
                vec![
                    (Value::from("name_hash"), Value::Binary(vec![0x09; 9])),
                    (Value::from("kind"), Value::from("message")),
                    (Value::from("id"), Value::from("m1")),
                ],
            ),
            Outcome::PeerNameHashLength,
        ),
        (
            "knock-name-hash-nine-bytes.bin",
            lxmf_fields(
                TAG_KNOCK_FIELDS,
                KNOCK_TYPE,
                vec![(Value::from("name_hash"), Value::Binary(vec![0x07; 9]))],
            ),
            Outcome::KnockNameHashLength,
        ),
        (
            "code-pending-unknown-field.bin",
            pending_line_with_unknown_field(),
            Outcome::PendingUnknownField,
        ),
    ];
    let write = std::env::var_os(WRITE_CORPUS_ENV).is_some_and(|v| v == "1");
    for (name, bytes, outcome) in expected {
        let path = corpus_dir("codecs").join(name);
        if write {
            fs::write(&path, &bytes).unwrap();
        }
        assert_eq!(
            fs::read(&path).unwrap(),
            bytes,
            "codecs/{name} must be the bytes built from the live wire constants; regenerate with {WRITE_CORPUS_ENV}=1"
        );
        let payload = &bytes[1..];
        match outcome {
            Outcome::AnnounceVersion(version) => {
                let decoded = AnnounceAppData::decode(payload)
                    .unwrap_or_else(|| panic!("codecs/{name} must decode as an announce"));
                assert_eq!(decoded.version, version, "codecs/{name}");
            }
            Outcome::NotAnAnnounce => {
                assert!(
                    AnnounceAppData::decode(payload).is_none(),
                    "codecs/{name} must be refused by the announce decoder"
                );
            }
            Outcome::PeerNameHashLength => {
                let fields = unpack_whole(payload).unwrap();
                let observed = decode_peer_lxmf(&inbound_with(fields));
                assert!(
                    matches!(observed, PeerLxmf::Malformed(NAME_HASH_LENGTH_REASON)),
                    "codecs/{name}: decoded as {observed:?}"
                );
            }
            Outcome::KnockNameHashLength => {
                let fields = unpack_whole(payload).unwrap();
                let observed = decode_knock_message(&inbound_with(fields));
                assert!(
                    matches!(observed, KnockMessage::Malformed(NAME_HASH_LENGTH_REASON)),
                    "codecs/{name}: decoded as {observed:?}"
                );
            }
            Outcome::PendingUnknownField => {
                let line = std::str::from_utf8(payload).unwrap().trim_end();
                let refusal = serde_json::from_str::<PendingRecord>(line)
                    .err()
                    .map(|error| error.to_string())
                    .unwrap_or_else(|| panic!("codecs/{name} must be refused by PendingRecord"));
                assert!(
                    refusal.contains("later_field"),
                    "codecs/{name}: refusal must name the unknown key, got {refusal}"
                );
            }
        }
    }
}

/// One codec seed per wire-path rule, each a path that breaks exactly the rule its name
/// carries and none of the rules checked before it, so the replay exercises every
/// `invalid_path` id the grammar can answer with. The texts are built from the live
/// limits and `WRITE_CORPUS_ENV=1` rewrites the files, as for the wire-identifier seeds.
#[test]
fn fuzz_codec_corpus_wire_path_seeds_break_exactly_the_rule_their_name_claims() {
    use super::wire_path::{RULES, WIRE_PATH_MAX_BYTES, WIRE_PATH_MAX_SEGMENTS, WirePath};
    use oracles::TAG_WIRE_PATH;

    fn text_for(rule: &str) -> String {
        match rule {
            "empty" => String::new(),
            "length" => "a".repeat(WIRE_PATH_MAX_BYTES + 1),
            "control" => "a\tb".to_string(),
            "invisible" => "a\u{200b}b".to_string(),
            "backslash" => "docs\\a.md".to_string(),
            "leading_slash" => "/a".to_string(),
            "drive_letter" => "C:x".to_string(),
            "colon" => "ab:c".to_string(),
            "nfc" => "e\u{301}".to_string(),
            "segments" => "a/".repeat(WIRE_PATH_MAX_SEGMENTS) + "a",
            "segment" => "docs//a.md".to_string(),
            "trailing_dot" => "a.".to_string(),
            "trailing_space" => "a ".to_string(),
            "reserved_name" => "CON".to_string(),
            other => panic!("no seed text for wire-path rule `{other}`"),
        }
    }

    let fixture = oracles::CodecFixture::new();
    let write = std::env::var_os(WRITE_CORPUS_ENV).is_some_and(|v| v == "1");
    for (rule, _) in RULES {
        let name = format!("fetch-{rule}.bin");
        let text = text_for(rule);
        let bytes = [&[TAG_WIRE_PATH][..], text.as_bytes()].concat();
        let path = corpus_dir("codecs").join(&name);
        if write {
            fs::write(&path, &bytes).unwrap();
        }
        assert_eq!(
            fs::read(&path).unwrap(),
            bytes,
            "codecs/{name} must be the bytes built from the live wire-path limits; regenerate with {WRITE_CORPUS_ENV}=1"
        );
        let Err(invalid) = WirePath::parse(&text) else {
            panic!("codecs/{name}: {text:?} must be refused");
        };
        assert_eq!(
            invalid.rule, rule,
            "codecs/{name}: {text:?} must break `{rule}` first"
        );
        oracles::check_codec_bytes(&fixture, &bytes).unwrap_or_else(|what| {
            panic!("codecs/{name} must satisfy the wire-path oracle: {what}")
        });
    }
}

/// Codec seeds for the `/list` page, `/fetch` reply and `/access` decoders, each built
/// from the live page, cursor, path and reply constants and each reaching the outcome its
/// name claims; `WRITE_CORPUS_ENV=1` rewrites the files, as for the wire-identifier seeds.
#[test]
fn fuzz_codec_corpus_share_and_access_seeds_reach_the_outcome_their_name_claims() {
    use super::access::{
        ACCESS_MAX_PATHS, ACCESS_TYPE, AccessError, AccessMessage, decode_access,
        decode_access_message, read_access_reply,
    };
    use super::file_share::{
        CURSOR_MAX_BYTES, FetchReply, FileShareError, SharesPage, read_fetch_reply,
    };
    use super::message::PEER_WIRE_VERSION;
    use super::request::NAME_HASH_LEN;
    use lxmf_core::constants::{FIELD_CUSTOM_DATA, FIELD_CUSTOM_TYPE};
    use oracles::{
        SENT_ID, TAG_ACCESS_FIELDS, TAG_ACCESS_REPLY, TAG_ACCESS_REQUEST, TAG_FETCH_REPLY,
        TAG_LIST_PAGE, inbound_with, unpack_whole,
    };
    use rmpv::Value;

    fn tagged(tag: u8, value: &Value) -> Vec<u8> {
        let mut bytes = vec![tag];
        rmpv::encode::write_value(&mut bytes, value).unwrap();
        bytes
    }
    fn versioned(tag: u8, rest: Vec<(&str, Value)>) -> Vec<u8> {
        let mut entries = vec![("v", Value::from(PEER_WIRE_VERSION))];
        entries.extend(rest);
        let map = Value::Map(
            entries
                .into_iter()
                .map(|(key, value)| (Value::from(key), value))
                .collect(),
        );
        tagged(tag, &map)
    }
    fn paths(count: usize) -> Value {
        Value::Array((0..count).map(|i| Value::from(format!("p{i}"))).collect())
    }
    let entry = Value::Map(vec![
        (Value::from("path"), Value::from("docs/a.md")),
        (Value::from("size"), Value::from(3u64)),
        (Value::from("sha256"), Value::Binary(vec![0; 32])),
        (Value::from("mtime"), Value::F64(0.0)),
    ]);

    enum Outcome {
        ListMalformedNext,
        ListOneEntryKept,
        FetchUnknownStatus,
        FetchCorrupt,
        FetchUnknownRule,
        AccessUnknownStatus,
        AccessPathsOverCap,
        AccessNameHashLength,
    }

    let expected = [
        (
            "list-next-65-bytes.bin",
            versioned(
                TAG_LIST_PAGE,
                vec![
                    ("entries", Value::Array(Vec::new())),
                    ("next", Value::from("c".repeat(CURSOR_MAX_BYTES + 1))),
                ],
            ),
            Outcome::ListMalformedNext,
        ),
        (
            "list-entry-not-a-map-dropped.bin",
            versioned(
                TAG_LIST_PAGE,
                vec![
                    ("entries", Value::Array(vec![entry, Value::from(7u64)])),
                    ("next", Value::Nil),
                ],
            ),
            Outcome::ListOneEntryKept,
        ),
        (
            "fetch-unknown-status.bin",
            versioned(TAG_FETCH_REPLY, vec![("status", Value::from("paused"))]),
            Outcome::FetchUnknownStatus,
        ),
        (
            "fetch-corrupt-digest.bin",
            versioned(
                TAG_FETCH_REPLY,
                vec![
                    ("status", Value::from("ok")),
                    ("bytes", Value::Binary(b"abc".to_vec())),
                    ("size", Value::from(3u64)),
                    ("sha256", Value::Binary(vec![0; 32])),
                ],
            ),
            Outcome::FetchCorrupt,
        ),
        (
            "fetch-unknown-rule.bin",
            versioned(
                TAG_FETCH_REPLY,
                vec![
                    ("status", Value::from("invalid_path")),
                    ("rule", Value::from("made_up")),
                ],
            ),
            Outcome::FetchUnknownRule,
        ),
        (
            "access-unknown-status.bin",
            versioned(
                TAG_ACCESS_REPLY,
                vec![
                    ("id", Value::from(SENT_ID)),
                    ("status", Value::from("paused")),
                ],
            ),
            Outcome::AccessUnknownStatus,
        ),
        (
            "access-paths-over-cap.bin",
            versioned(
                TAG_ACCESS_REQUEST,
                vec![
                    ("id", Value::from("a-1")),
                    ("paths", paths(ACCESS_MAX_PATHS + 1)),
                ],
            ),
            Outcome::AccessPathsOverCap,
        ),
        (
            "access-name-hash-nine-bytes.bin",
            tagged(
                TAG_ACCESS_FIELDS,
                &Value::Map(vec![
                    (Value::from(FIELD_CUSTOM_TYPE), Value::from(ACCESS_TYPE)),
                    (
                        Value::from(FIELD_CUSTOM_DATA),
                        Value::Map(vec![
                            (
                                Value::from("name_hash"),
                                Value::Binary(vec![0x07; NAME_HASH_LEN - 1]),
                            ),
                            (Value::from("id"), Value::from("a-1")),
                            (Value::from("paths"), paths(1)),
                        ]),
                    ),
                ]),
            ),
            Outcome::AccessNameHashLength,
        ),
    ];
    let fixture = oracles::CodecFixture::new();
    let write = std::env::var_os(WRITE_CORPUS_ENV).is_some_and(|v| v == "1");
    for (name, bytes, outcome) in expected {
        let path = corpus_dir("codecs").join(name);
        if write {
            fs::write(&path, &bytes).unwrap();
        }
        assert_eq!(
            fs::read(&path).unwrap(),
            bytes,
            "codecs/{name} must be the bytes built from the live constants; regenerate with {WRITE_CORPUS_ENV}=1"
        );
        let value = unpack_whole(&bytes[1..]).unwrap();
        match outcome {
            Outcome::ListMalformedNext => {
                let observed = SharesPage::from_value(&value, "seed");
                assert!(
                    matches!(observed, Err(FileShareError::Malformed("next"))),
                    "codecs/{name}: read as {observed:?}"
                );
            }
            Outcome::ListOneEntryKept => {
                let page = SharesPage::from_value(&value, "seed")
                    .unwrap_or_else(|err| panic!("codecs/{name} must read as a page: {err}"));
                assert_eq!(page.entries.len(), 1, "codecs/{name}: {page:?}");
            }
            Outcome::FetchUnknownStatus => {
                let observed = read_fetch_reply(&value);
                assert!(
                    matches!(observed, Err(FileShareError::UnknownStatus)),
                    "codecs/{name}: read as {observed:?}"
                );
            }
            Outcome::FetchCorrupt => {
                let observed = read_fetch_reply(&value);
                assert!(
                    matches!(observed, Err(FileShareError::Corrupt)),
                    "codecs/{name}: read as {observed:?}"
                );
            }
            Outcome::FetchUnknownRule => {
                let observed = read_fetch_reply(&value);
                assert!(
                    matches!(&observed, Ok(FetchReply::InvalidPath { rule }) if rule == "unknown"),
                    "codecs/{name}: read as {observed:?}"
                );
            }
            Outcome::AccessUnknownStatus => {
                assert_eq!(
                    read_access_reply(&value, SENT_ID),
                    Err(AccessError::UnknownStatus),
                    "codecs/{name}"
                );
            }
            Outcome::AccessPathsOverCap => {
                assert_eq!(
                    decode_access(&value),
                    Err("paths names more than the cap allows"),
                    "codecs/{name}"
                );
            }
            Outcome::AccessNameHashLength => {
                assert_eq!(
                    decode_access_message(&inbound_with(value)),
                    AccessMessage::Malformed("name_hash is not 10 bytes"),
                    "codecs/{name}"
                );
            }
        }
        oracles::check_codec_bytes(&fixture, &bytes).unwrap_or_else(|what| {
            panic!("codecs/{name} must satisfy its decoder's oracle: {what}")
        });
    }
}

/// Codec seeds for the `/artifact` decoders, plus a `/message` body carrying an artifact
/// part, each built with the wire encoders and each decoding back to what it was built
/// from; `WRITE_CORPUS_ENV=1` rewrites the files, as for the wire-identifier seeds.
#[test]
fn fuzz_codec_corpus_artifact_seeds_reach_the_outcome_their_name_claims() {
    use super::artifact_wire::{
        ArtifactPage, ArtifactRequest, ArtifactSummary, FileReply, ListedArtifact, Via,
        manifest_reply, read_manifest_reply,
    };
    use super::hex_lower;
    use super::message::{
        OutboundPeer, PartLimits, PeerKind, RawPart, from_request_body, to_request_body,
    };
    use crate::artifacts::manifest::{CheckedManifest, Origin, RawFile, RawManifest};
    use crate::artifacts::{ArtifactId, Kind};
    use oracles::{
        TAG_ARTIFACT_FILE_REPLY, TAG_ARTIFACT_LIST_PAGE, TAG_ARTIFACT_MANIFEST,
        TAG_ARTIFACT_REQUEST, TAG_BODY, unpack_whole,
    };
    use rmpv::Value;
    use sha2::{Digest, Sha256};

    fn tagged(tag: u8, value: &Value) -> Vec<u8> {
        let mut bytes = vec![tag];
        rmpv::encode::write_value(&mut bytes, value).unwrap();
        bytes
    }

    enum Outcome {
        Request(ArtifactRequest),
        Page(ArtifactPage),
        Manifest(Box<CheckedManifest>),
        File(FileReply),
        Part(RawPart),
    }

    let id = ArtifactId::parse("0123456789abcdef").unwrap();
    let time = "2026-09-21T14:13:20Z";
    let notes = b"# Notes\n".to_vec();
    let sha256: [u8; 32] = Sha256::digest(&notes).into();
    let request = ArtifactRequest::File {
        id: id.clone(),
        version: 3,
        name: "notes.md".to_string(),
        if_sha256: Some(sha256),
    };
    let page = ArtifactPage {
        artifacts: vec![ListedArtifact {
            artifact: ArtifactSummary {
                id: id.clone(),
                title: "Release notes".to_string(),
                kind: Kind::Markdown,
                version: 3,
            },
            updated: time.to_string(),
            via: Via::Lent,
        }],
        next: Some("c-2".to_string()),
    };
    let manifest = CheckedManifest::check(
        RawManifest {
            format: 1,
            id: id.to_string(),
            version: 3,
            title: "Release notes".to_string(),
            kind: "markdown".to_string(),
            language: None,
            entry: "notes.md".to_string(),
            files: vec![RawFile {
                name: "notes.md".to_string(),
                size: notes.len() as u64,
                sha256: hex_lower(&sha256),
            }],
            created: time.to_string(),
            updated: time.to_string(),
        },
        &Origin::Local,
    )
    .unwrap();
    let reply = FileReply::Bytes {
        name: "notes.md".to_string(),
        bytes: notes,
        sha256,
    };
    let part = RawPart::Artifact {
        id,
        title: "Release notes".to_string(),
        kind: Kind::Markdown,
        version: 3,
    };
    let mut message = OutboundPeer::with_parts(
        PeerKind::Message,
        "have a look",
        None,
        None,
        None,
        vec![part.clone()],
        &PartLimits::default(),
    )
    .unwrap();
    message.id = "m-1".to_string();

    let expected = [
        (
            "artifact-request.bin",
            tagged(TAG_ARTIFACT_REQUEST, &request.to_value()),
            Outcome::Request(request),
        ),
        (
            "artifact-list-page.bin",
            tagged(TAG_ARTIFACT_LIST_PAGE, &page.to_value()),
            Outcome::Page(page),
        ),
        (
            "artifact-manifest.bin",
            tagged(TAG_ARTIFACT_MANIFEST, &manifest_reply(&manifest)),
            Outcome::Manifest(Box::new(manifest)),
        ),
        (
            "artifact-file-reply.bin",
            tagged(TAG_ARTIFACT_FILE_REPLY, &reply.to_value()),
            Outcome::File(reply),
        ),
        (
            "artifact-part-body.bin",
            tagged(TAG_BODY, &to_request_body(&message, 0.0)),
            Outcome::Part(part),
        ),
    ];
    let fixture = oracles::CodecFixture::new();
    let write = std::env::var_os(WRITE_CORPUS_ENV).is_some_and(|v| v == "1");
    for (name, bytes, outcome) in expected {
        let path = corpus_dir("codecs").join(name);
        if write {
            fs::write(&path, &bytes).unwrap();
        }
        assert_eq!(
            fs::read(&path).unwrap(),
            bytes,
            "codecs/{name} must be the bytes the artifact wire encoders build; regenerate with {WRITE_CORPUS_ENV}=1"
        );
        let value = unpack_whole(&bytes[1..]).unwrap();
        match outcome {
            Outcome::Request(request) => {
                assert_eq!(
                    ArtifactRequest::from_value(&value),
                    Ok(request),
                    "codecs/{name}"
                );
            }
            Outcome::Page(page) => {
                assert_eq!(
                    ArtifactPage::from_value(&value, "seed"),
                    Ok(page),
                    "codecs/{name}"
                );
            }
            Outcome::Manifest(manifest) => {
                assert_eq!(
                    read_manifest_reply(&value, &Origin::Local),
                    Ok(*manifest),
                    "codecs/{name}"
                );
            }
            Outcome::File(reply) => {
                assert_eq!(FileReply::from_value(&value), Ok(reply), "codecs/{name}");
            }
            Outcome::Part(part) => {
                let body = from_request_body(&value)
                    .unwrap_or_else(|reason| panic!("codecs/{name} must read as a body: {reason}"));
                assert_eq!(body.parts, vec![part], "codecs/{name}");
                assert_eq!(body.dropped_parts, 0, "codecs/{name}");
            }
        }
        oracles::check_codec_bytes(&fixture, &bytes).unwrap_or_else(|what| {
            panic!("codecs/{name} must satisfy its decoder's oracle: {what}")
        });
    }
}

#[test]
fn fuzz_wire_path_oracle_names_the_grammar_rules_in_the_order_they_are_checked() {
    assert_eq!(
        oracles::WIRE_PATH_RULES,
        super::wire_path::RULES.map(|(id, _)| id)
    );
}

/// The decoder and the fuzz oracle both read the version at a
/// magic-length-relative offset. Every prefix of a valid announce, the exact one-short
/// header (magic + 1 byte) and the exact header (magic + 2 bytes) must agree between the
/// two, and the header-only announce must decode as its big-endian version with no name.
#[test]
fn announce_decoder_and_oracle_agree_at_the_magic_relative_header_boundary() {
    use super::announce::{ANNOUNCE_MAGIC, AnnounceAppData};
    use oracles::TAG_ANNOUNCE;

    let fixture = oracles::CodecFixture::new();
    let agree = |bytes: &[u8]| {
        let tagged = [&[TAG_ANNOUNCE][..], bytes].concat();
        oracles::check_codec_bytes(&fixture, &tagged)
            .unwrap_or_else(|what| panic!("decoder and oracle disagree on {bytes:?}: {what}"));
    };

    let full = [&ANNOUNCE_MAGIC[..], &[0x01, 0x02], b"Alex"].concat();
    for len in 0..=full.len() {
        agree(&full[..len]);
    }

    let one_short = &full[..ANNOUNCE_MAGIC.len() + 1];
    assert_eq!(
        AnnounceAppData::decode(one_short),
        None,
        "magic plus one byte is shorter than the header"
    );
    let header_only = &full[..ANNOUNCE_MAGIC.len() + 2];
    let decoded = AnnounceAppData::decode(header_only).expect("magic plus two bytes is a header");
    assert_eq!(
        decoded.version, 0x0102,
        "the version is the two bytes right after the magic, not bytes 4..6"
    );
    assert_eq!(decoded.display_name, None);
    let decoded = AnnounceAppData::decode(&full).unwrap();
    assert_eq!(decoded.version, 0x0102);
    assert_eq!(
        decoded.display_name.as_deref(),
        Some("Alex"),
        "the name starts right after the version, not at offset 6"
    );

    // A same-width magic one bit off is a foreign announce: neither the decoder nor the
    // oracle reads it, and they agree on that at every prefix.
    let mut foreign = ANNOUNCE_MAGIC;
    foreign[ANNOUNCE_MAGIC.len() - 1] ^= 0x01;
    let foreign_layout = [&foreign[..], &[0x00, 0x01], b"Alex"].concat();
    assert_eq!(AnnounceAppData::decode(&foreign_layout), None);
    agree(&foreign_layout);
    for len in 0..=foreign_layout.len() {
        agree(&foreign_layout[..len]);
    }
    // A six-byte SCOPE-prefixed announce still needs the full seven header bytes.
    let mut padded = ANNOUNCE_MAGIC.to_vec();
    padded.push(0x00);
    assert_eq!(padded.len(), 6);
    assert_eq!(AnnounceAppData::decode(&padded), None);
    agree(&padded);
}

/// The card oracle cross-checks every decoded number against the generated input, so the
/// decoder and the oracle must agree on each numeric edge the wire can carry: a code or a
/// count sent twice (first wins), a count at and past `u32::MAX` (saturate on read), a
/// code or an age at `u64::MAX` kept as sent, a positive value in a signed msgpack int
/// format (still a uint), and the shapes the oracle leaves to the decoder (nil, negative,
/// float, a scalar in place of a map). None of these may make the oracle report a false
/// violation, and each decodes as the card table says.
#[test]
fn card_decoder_and_oracle_agree_on_every_numeric_edge() {
    use super::card::{STATE_IDLE, StatusCard, StatusError};
    use oracles::{TAG_CARD, packed};
    use rmpv::Value;

    let fixture = oracles::CodecFixture::new();
    let agree_bytes = |payload: &[u8]| {
        let tagged = [&[TAG_CARD][..], payload].concat();
        oracles::check_codec_bytes(&fixture, &tagged).unwrap_or_else(|what| {
            panic!("decoder and oracle disagree on card bytes {payload:02x?}: {what}")
        });
    };
    let agree = |value: &Value| agree_bytes(&packed(value));
    let key = |name: &str| Value::from(name);
    let card = |state: Vec<(Value, Value)>, todo: Option<Value>, served_at: u64| {
        let mut entries = vec![
            (key("v"), Value::from(1u64)),
            (key("state"), Value::Map(state)),
        ];
        if let Some(todo) = todo {
            entries.push((key("todo"), todo));
        }
        entries.push((key("served_at_secs"), Value::from(served_at)));
        Value::Map(entries)
    };
    let todo = |entries: Vec<(Value, Value)>| Some(Value::Map(entries));

    // Duplicate keys: the first `code` and the first `done` win in both the decoder and
    // the oracle; a different policy on either side would be reported.
    let twice = card(
        vec![
            (key("code"), Value::from(STATE_IDLE)),
            (key("code"), Value::from(256u64)),
        ],
        todo(vec![
            (key("done"), Value::from(u64::MAX)),
            (key("done"), Value::from(1u64)),
            (key("total"), Value::from(2u64)),
        ]),
        5,
    );
    agree(&twice);
    let decoded = StatusCard::from_value(&twice).expect("a card with repeated keys decodes");
    assert_eq!(decoded.state.code, STATE_IDLE, "the first `code` wins");
    assert_eq!(
        decoded.todo.as_ref().map(|todo| (todo.done, todo.total)),
        Some((u32::MAX, 2)),
        "the first `done` wins and saturates"
    );

    // The saturation boundary: exact `u32::MAX` is kept, one past it and `u64::MAX` read as
    // `u32::MAX`; the code and every age at `u64::MAX` are kept as sent.
    for (done, total) in [
        (u64::from(u32::MAX), 1u64),
        (u64::from(u32::MAX) + 1, u64::from(u32::MAX)),
        (u64::MAX, u64::MAX),
        (1u64 << 33, 5),
    ] {
        let value = card(
            vec![
                (key("code"), Value::from(u64::MAX)),
                (key("since_secs"), Value::from(u64::MAX)),
            ],
            todo(vec![
                (key("done"), Value::from(done)),
                (key("total"), Value::from(total)),
            ]),
            u64::MAX,
        );
        agree(&value);
        let decoded = StatusCard::from_value(&value).unwrap();
        assert_eq!(decoded.state.code, u64::MAX);
        assert_eq!(decoded.state.since_secs, Some(u64::MAX));
        assert_eq!(decoded.served_at_secs, u64::MAX);
        let read = decoded.todo.map(|todo| (todo.done, todo.total)).unwrap();
        let saturate = |sent: u64| u32::try_from(sent).unwrap_or(u32::MAX);
        assert_eq!(
            read,
            (saturate(done), saturate(total)),
            "done={done} total={total}"
        );
        // What the reader re-emits is itself a card the oracle agrees on.
        agree(&StatusCard::from_value(&value).unwrap().to_value());
    }

    // A positive value in a signed msgpack format is a uint to both sides: `code` as int16
    // 256, `done` as int64 2^33, `total` as int8 1; a `since_secs` as uint64 2^40.
    let mut bytes = vec![0x84, 0xa1, b'v', 0x01, 0xa5];
    bytes.extend_from_slice(b"state");
    bytes.extend_from_slice(&[0x82, 0xa4]);
    bytes.extend_from_slice(b"code");
    bytes.extend_from_slice(&[0xd1, 0x01, 0x00, 0xaa]);
    bytes.extend_from_slice(b"since_secs");
    bytes.push(0xcf);
    bytes.extend_from_slice(&(1u64 << 40).to_be_bytes());
    bytes.push(0xa4);
    bytes.extend_from_slice(b"todo");
    bytes.extend_from_slice(&[0x82, 0xa4]);
    bytes.extend_from_slice(b"done");
    bytes.push(0xd3);
    bytes.extend_from_slice(&(1i64 << 33).to_be_bytes());
    bytes.push(0xa5);
    bytes.extend_from_slice(b"total");
    bytes.extend_from_slice(&[0xd0, 0x01, 0xae]);
    bytes.extend_from_slice(b"served_at_secs");
    bytes.push(0x05);
    agree_bytes(&bytes);
    let value = rmpv::decode::read_value(&mut &bytes[..]).unwrap();
    let decoded = StatusCard::from_value(&value).expect("signed-format positives are uints");
    assert_eq!(decoded.state.code, 256);
    assert_eq!(decoded.state.since_secs, Some(1 << 40));
    assert_eq!(
        decoded.todo.map(|todo| (todo.done, todo.total)),
        Some((u32::MAX, 1))
    );

    // Shapes the oracle leaves to the decoder: each is `Malformed` and no false violation.
    let not_uints = [
        Value::Nil,
        Value::from(-1),
        Value::F64(1.0),
        Value::from("1"),
    ];
    for wrong in &not_uints {
        for value in [
            card(vec![(key("code"), wrong.clone())], None, 5),
            card(
                vec![(key("code"), Value::from(1u64))],
                todo(vec![
                    (key("done"), wrong.clone()),
                    (key("total"), Value::from(2u64)),
                ]),
                5,
            ),
            card(
                vec![(key("code"), Value::from(1u64))],
                Some(Value::from(7u64)),
                5,
            ),
            card(
                vec![(key("code"), Value::from(1u64))],
                todo(vec![]),
                wrong.as_u64().unwrap_or(5),
            ),
        ] {
            agree(&value);
        }
        assert!(matches!(
            StatusCard::from_value(&card(vec![(key("code"), wrong.clone())], None, 5)),
            Err(StatusError::Malformed(_))
        ));
    }
}

#[test]
fn fuzz_corpus_files_belong_to_the_classes_their_names_claim() {
    use super::card::StatusCard;
    use super::pending::{PENDING_RECORD_VERSION, PendingRecord};
    use super::propagation_fetch::MAX_FETCHED_MESSAGE_BYTES;
    use super::request::RefusalCode;
    use oracles::{
        Expect, TAG_BODY, TAG_CARD, TAG_PENDING, TAG_REFUSAL_CODE, expect_envelope, unpack_whole,
    };
    use rmpv::Value;

    fn str_keys(value: &Value) -> Vec<&str> {
        value.as_map().map_or_else(Vec::new, |entries| {
            entries.iter().filter_map(|(key, _)| key.as_str()).collect()
        })
    }

    let read = |target: &str, name: &str| fs::read(corpus_dir(target).join(name)).unwrap();
    let envelope = |name: &str| {
        unpack_whole(&read("envelope", name)).unwrap_or_else(|| {
            panic!("envelope/{name} must be one msgpack value within the nesting budget")
        })
    };
    let codec = |name: &str| {
        let bytes = read("codecs", name);
        let (tag, payload) = bytes
            .split_first()
            .unwrap_or_else(|| panic!("codecs/{name} must start with a tag byte"));
        (*tag, payload.to_vec())
    };
    let codec_value = |name: &str, expected_tag: u8| {
        let (tag, payload) = codec(name);
        assert_eq!(
            tag, expected_tag,
            "codecs/{name} must carry tag {expected_tag:#04x}"
        );
        unpack_whole(&payload).unwrap_or_else(|| {
            panic!("codecs/{name} payload must be one msgpack value within the nesting budget")
        })
    };

    // Version refusals: `v` outside u16 or outside the supported window.
    for name in ["env-negative-v.bin", "env-oversize-v-65536.bin"] {
        assert!(
            matches!(expect_envelope(&envelope(name)), Expect::Version(None)),
            "envelope/{name}: a version refusal with no representable `v`"
        );
    }

    // A representable `v` outside the supported window names the version it refuses.
    assert!(
        matches!(
            expect_envelope(&envelope("env-v-two.bin")),
            Expect::Version(Some(2))
        ),
        "envelope/env-v-two.bin: a version refusal naming v = 2"
    );

    // A body nested well inside the budget is still a valid envelope.
    assert!(
        matches!(
            expect_envelope(&envelope("env-deeply-nested-body-fields.bin")),
            Expect::Ok { .. }
        ),
        "envelope/env-deeply-nested-body-fields.bin: a valid envelope with a deeply nested body"
    );

    // Bytes `unpack_whole` refuses outright.
    for name in ["env-truncated-msgpack.bin", "env-nested-past-depth.bin"] {
        assert!(
            unpack_whole(&read("envelope", name)).is_none(),
            "envelope/{name}: not one msgpack value within the nesting budget"
        );
    }
    let nested = read("envelope", "env-nested-past-depth.bin");
    assert!(
        rmpv::decode::read_value(&mut nested.as_slice()).is_ok(),
        "envelope/env-nested-past-depth.bin: well-formed msgpack that only the depth budget refuses"
    );

    // Key handling inside an otherwise valid map: duplicates, unknown and non-str keys.
    let duplicate = envelope("env-duplicate-keys-last-wins.bin");
    assert!(
        str_keys(&duplicate)
            .iter()
            .filter(|key| **key == "v")
            .count()
            >= 2,
        "envelope/env-duplicate-keys-last-wins.bin: the str key `v` at least twice"
    );
    let extension = envelope("env-unknown-extension-keys.bin");
    assert!(
        str_keys(&extension)
            .iter()
            .any(|key| !["v", "name_hash", "body"].contains(key)),
        "envelope/env-unknown-extension-keys.bin: a str key the spec does not name"
    );
    assert!(
        matches!(expect_envelope(&extension), Expect::Ok { .. }),
        "envelope/env-unknown-extension-keys.bin: still a valid envelope"
    );
    let non_str = envelope("env-non-str-keys-ignored.bin");
    assert!(
        non_str
            .as_map()
            .is_some_and(|entries| entries.iter().any(|(key, _)| key.as_str().is_none())),
        "envelope/env-non-str-keys-ignored.bin: a key that is not a str"
    );
    assert!(
        matches!(expect_envelope(&non_str), Expect::Ok { .. }),
        "envelope/env-non-str-keys-ignored.bin: still a valid envelope"
    );

    // Codec sub-targets.
    for name in [
        "ext-unknown-refusal-code-0xf2.bin",
        "ext-unknown-refusal-code-0xff.bin",
    ] {
        let value = codec_value(name, TAG_REFUSAL_CODE);
        assert!(
            value.as_u64().is_some() && RefusalCode::from_wire(&value).is_none(),
            "codecs/{name}: a uint no refusal code is assigned to, got {value}"
        );
    }
    let card = StatusCard::from_value(&codec_value("status-unknown-state-code.bin", TAG_CARD))
        .expect("codecs/status-unknown-state-code.bin: a card that decodes");
    assert!(
        !(0..=2).contains(&card.state.code),
        "codecs/status-unknown-state-code.bin: a state code outside the three named, got {}",
        card.state.code
    );
    let card = codec_value("canon-card-duplicate-v-first-wins.bin", TAG_CARD);
    let versions: Vec<&Value> = card.as_map().map_or_else(Vec::new, |entries| {
        entries
            .iter()
            .filter(|(key, _)| key.as_str() == Some("v"))
            .map(|(_, value)| value)
            .collect()
    });
    assert!(
        versions.len() >= 2 && versions[0].as_u64() == Some(1),
        "codecs/canon-card-duplicate-v-first-wins.bin: `v` twice with 1 first, got {versions:?}"
    );
    let body = codec_value("msg-body-not-a-map.bin", TAG_BODY);
    assert!(
        body.as_map().is_none(),
        "codecs/msg-body-not-a-map.bin: a body that is not a map, got {body}"
    );
    let (tag, payload) = codec("code-pending-unknown-field.bin");
    assert_eq!(
        tag, TAG_PENDING,
        "codecs/code-pending-unknown-field.bin must carry the pending tag"
    );
    let text =
        String::from_utf8(payload).expect("codecs/code-pending-unknown-field.bin: UTF-8 jsonl");
    let line = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .expect("codecs/code-pending-unknown-field.bin: a record line");
    let object: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(line).expect("codecs/code-pending-unknown-field.bin: a JSON object");
    assert_eq!(
        object.get("version").and_then(serde_json::Value::as_u64),
        Some(PENDING_RECORD_VERSION),
        "codecs/code-pending-unknown-field.bin: a current-version record"
    );
    assert!(
        object.contains_key("later_field"),
        "codecs/code-pending-unknown-field.bin: a key the PendingRecord layout does not know, got {:?}",
        object.keys().collect::<Vec<_>>()
    );
    let refusal = serde_json::from_str::<PendingRecord>(line)
        .err()
        .map(|error| error.to_string())
        .expect("codecs/code-pending-unknown-field.bin: a current-version record the `PendingRecord` layout refuses");
    assert!(
        refusal.contains("later_field"),
        "codecs/code-pending-unknown-field.bin: a refusal naming the unknown key, got {refusal}"
    );

    // Receipt bodies (kind 0x00).
    let oversize = read("receipt", "prop-oversize-131073.bin");
    assert!(
        oversize.first() == Some(&oracles::RECEIPT_BODY)
            && oversize.len() - 1 == MAX_FETCHED_MESSAGE_BYTES + 1,
        "receipt/prop-oversize-131073.bin: one body a byte past the limit, got kind {:?} and {} bytes",
        oversize.first(),
        oversize.len().saturating_sub(1)
    );
    let wrong_prefix = read("receipt", "prop-wrong-destination-prefix.bin");
    assert!(
        wrong_prefix.first() == Some(&oracles::RECEIPT_BODY)
            && wrong_prefix.len() > 17
            && wrong_prefix[1..17].iter().any(|byte| *byte != 0),
        "receipt/prop-wrong-destination-prefix.bin: one body whose 16-byte destination prefix is not all zero"
    );
}

#[test]
fn fuzz_source_never_gates_on_platform_or_ignores() {
    let fuzz = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join("mesh")
        .join("fuzz");
    let sources = crate::source_scan::rust_files(&[&fuzz]);
    assert!(
        sources.len() >= 2,
        "expected mod.rs and oracles.rs under {}",
        fuzz.display()
    );
    for path in sources {
        let text = fs::read_to_string(&path).unwrap();
        for needle in crate::source_scan::needles::PLATFORM_GATES {
            assert!(
                !text.contains(needle),
                "{} must run identically on every platform; found {needle:?}",
                path.display()
            );
        }
    }
}

#[test]
fn fuzz_codec_tag_table_in_the_readme_matches_the_code() {
    use super::announce::ANNOUNCE_MAGIC;

    let readme = include_str!("corpus/README.md");
    let table = &readme[readme.find("### Codec tag bytes").unwrap()..];
    let table = &table[..table.find("\n## ").unwrap_or(table.len())];
    for tag in oracles::CODEC_TAGS {
        let row = format!("| `{tag:#04x}` |");
        assert!(table.contains(&row), "the README codec table lacks {row}");
    }
    assert_eq!(table.matches("\n| `0x").count(), oracles::CODEC_TAGS.len());
    let announce_prefix = format!("| `{:#04x}` |", oracles::TAG_ANNOUNCE);
    let announce_row = table
        .lines()
        .find(|line| line.starts_with(&announce_prefix))
        .unwrap();
    let magic = format!("`{}`", std::str::from_utf8(&ANNOUNCE_MAGIC).unwrap());
    assert!(
        announce_row.contains(&magic),
        "the README announce row does not spell {magic}: {announce_row}"
    );
    for pin in [
        ITERS_ENV,
        SEED_ENV,
        WRITE_CORPUS_ENV,
        "fuzz_codec_corpus_files_carrying_wire_identifiers_are_built_from_the_live_constants",
        "fuzz_codec_corpus_wire_path_seeds_break_exactly_the_rule_their_name_claims",
    ] {
        assert!(readme.contains(pin), "the README does not name {pin}");
    }
}

#[test]
fn fuzz_iteration_setting_reads_a_count_and_falls_back_on_anything_else() {
    assert_eq!(parse_iters(None), Ok(None));
    assert_eq!(parse_iters(Some(OsStr::new(""))), Ok(None));
    assert_eq!(parse_iters(Some(OsStr::new("  \t"))), Ok(None));
    assert_eq!(parse_iters(Some(OsStr::new(" 250 "))), Ok(Some(250)));
    assert_eq!(parse_iters(Some(OsStr::new("0"))), Ok(Some(0)));
    assert_eq!(
        parse_iters(Some(OsStr::new("lots"))),
        Err("lots".to_string())
    );
    assert_eq!(parse_iters(Some(OsStr::new("-1"))), Err("-1".to_string()));
}

#[test]
fn fuzz_seed_setting_reads_decimal_or_hex_and_falls_back_on_anything_else() {
    assert_eq!(parse_seed(None), Ok(None));
    assert_eq!(parse_seed(Some(OsStr::new(""))), Ok(None));
    assert_eq!(parse_seed(Some(OsStr::new("42"))), Ok(Some(42)));
    assert_eq!(parse_seed(Some(OsStr::new("0x2A"))), Ok(Some(42)));
    assert_eq!(parse_seed(Some(OsStr::new(" 0Xff "))), Ok(Some(255)));
    assert_eq!(
        parse_seed(Some(OsStr::new("0xzz"))),
        Err("0xzz".to_string())
    );
    assert_eq!(
        parse_seed(Some(OsStr::new("seed"))),
        Err("seed".to_string())
    );
}

#[test]
fn fuzz_splitmix_is_deterministic_and_matches_the_reference_stream() {
    // The published splitmix64 output for seed 0 is 0xE220A8397B1DCDAF, then 0x6E789E6AA1B965F4.
    let mut rng = SplitMix::new(0);
    assert_eq!(rng.next(), 0xE220_A839_7B1D_CDAF);
    assert_eq!(rng.next(), 0x6E78_9E6A_A1B9_65F4);
    let mut a = SplitMix::new(DEFAULT_SEED);
    let mut b = SplitMix::new(DEFAULT_SEED);
    let mut bytes_a = [0u8; 40];
    let mut bytes_b = [0u8; 40];
    a.fill_bytes(&mut bytes_a);
    b.fill_bytes(&mut bytes_b);
    assert_eq!(bytes_a, bytes_b);
    assert_ne!(a.fork().next(), a.fork().next());
}
