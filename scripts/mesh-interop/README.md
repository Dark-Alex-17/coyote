# Mesh interop harness

The interop half of the mesh conformance suite (`src/mesh/conformance/interop.rs`). Each
test spawns the pinned Python Reticulum/LXMF reference as a subprocess, joins this crate's
node to it as a TCP client (the production `rnsd` relay topology) and proves the two agree
on the wire: announce filing, request replies, message delivery and store-and-forward
through a real LXMF propagation node. Six cases spawn the pinned `rnsd` itself instead.
Four attach this crate's nodes to it as `local` shared-instance clients: a knock lands
through it and both rows follow it down when it is killed and back when it is restarted;
two sessions of one user started together are both heard by a third user at once; a
link to the first of two sessions of one user still reaches it after the second attached;
and a listing (`mesh__peers`, with and without status cards, and `.mesh people list`)
reads a peer reachable while rnsd still holds its path after this node lost it, without
moving the peer's last sighting. The fifth runs it as a transport relay with a TCP server
interface that two sessions of one user and a third user dial with a `private` entry,
and a link to either session reaches that session. The sixth runs it with an
AutoInterface on a discovery group of its own: a node attached to it reads 0 LAN hosts
over rnsd's RPC listener, and a wrong `rpc_key` leaves the count unknown, told once at
debug, rather than warning. The vectors half, which needs nothing but Rust, lives next to
it in the `*_vectors.rs` modules of that directory (and, for the REPL's attachment rules,
in `src/repl/mesh_share_vectors.rs`).

The reference peer (`reference_peer.py`) is an interop test fixture that sends deliberately
dirty data; it is NOT a SCOPE-conformant peer and must not be used as a reference for the
spec.

## Pins

| Repository | Commit |
|---|---|
| https://github.com/markqvist/Reticulum | `88bbf939a8e2a3b61f2504d011cfd685c9de290c` |
| https://github.com/markqvist/LXMF | `15ca16fc37e7992cbc6c18cc936479befebad91c` |

### Verification record

Last verified 2026-12-13 (rows 1 and 2 refreshed 2026-12-30), with the Rust side at
[`coyote-rns-transport`](https://github.com/Dark-Alex-17/coyote-rns-transport) `0.19.3`
(Coyote's fork of `reticulum-rs-transport`), `lxmf-wire` `0.14.0` and `reticulum-rs-core`
`0.14.0`, and the Python side at RNS `1.6.2` / LXMF `1.3.2` (the two commits pinned above):

| Invocation | Result |
|---|---|
| `COYOTE_MESH_INTEROP=1 cargo test --all mesh::conformance -- --include-ignored` (vectors + interop) | 97 passed, 0 ignored |
| `cargo test --all mesh::fuzz` | 20 passed |
| `cargo test --all --no-fail-fast` | 12800 passed, 0 failed, 34 ignored in the unit binary; 1559 passed, 0 failed, 1 ignored across the integration binaries |

The conformance slice counted 89 on 2026-12-13 and 86 since: c0cb8737e (the mesh joins only
through rnsd) removed `a_listing_does_not_ask_rnsd_when_another_interface_bypasses_it` and
`two_sessions_of_one_user_dialing_a_transport_relay_directly_over_tcp`, e90fc80c6 (listings
read rnsd's path table) removed
`a_rejoined_node_gets_back_the_paths_rnsd_holds_without_a_listing` and
`a_second_listing_inside_the_refresh_gap_does_not_ask_rnsd_again`, and 06e4fd53e (the steer
interop vector) added
`a_reference_proposal_is_escalated_and_the_model_s_answer_reaches_it_as_answered`. Row 1's
97 is those 86 plus the 11 netns rows.

Rows 2 and 3 also run on all three legs of the CI matrix, and row 1 runs only in the Linux
`Mesh Interop` job; none of those runs is part of this record.
Row 1 was taken on 2026-12-30 in the project's offload gate sandbox (Linux), where the 11
netns rows are counted but the namespace tests skip without root. Row 2 was taken on
2026-12-30 in the project's offload gate sandbox (Linux) at the pins above, and row 3 on
2026-12-13 in the offload gate sandbox. Row 3 was not re-taken at 0.19.3 because `cargo test`
ends the unit binary early.
Re-run the three commands and refresh this table whenever either side's pin moves.

The reference is imported straight from the clones via `PYTHONPATH`, never from a `pip
install rns` or `lxmf`: a wheel would float with whatever PyPI serves that day, while the
protocol document cites these commits by line number. `setup.sh` refuses to continue when a
clone is not at its pin, and `Reference::spawn` re-checks the two `HEAD`s before every run.
Only `cryptography` and `pyserial` (the reference's own dependencies) are installed, into a
venv under the interop directory.

## Running locally

```sh
scripts/mesh-interop/setup.sh
source "${COYOTE_MESH_INTEROP_DIR:-$HOME/.cache/coyote/mesh-interop}/env.sh"
COYOTE_MESH_INTEROP=1 cargo test --all mesh::conformance -- --include-ignored
```

Independently of the interop setup, the wiki lint runs with
`COYOTE_WIKI_DIR=../coyote.wiki cargo test doc_drift`.

`setup.sh` is idempotent: a second run verifies the pins and the imports and does nothing
else. The interop tests are `#[ignore]`d, so a plain `cargo test` never spawns Python; without
`COYOTE_MESH_INTEROP=1` they print `skipping: ...` and pass. With it set, every missing
prerequisite is a failure that names `setup.sh`. The script also byte-compiles both clones:
the tests run their references in parallel with 15 s waits, and a reference compiling
Reticulum's interfaces and LXMF's router on first import starts late enough to miss them
(`timed out waiting for the node to file the reference` on a cold clone is this).

| Variable | Meaning |
|---|---|
| `COYOTE_MESH_INTEROP` | Read by value: unset, empty or whitespace-only, `0`, and `false`/`no`/`off` (any case) leave the suite off; any other value (for example `1`) switches it on. Shared between the interop and netns suites. |
| `COYOTE_MESH_INTEROP_DIR` | Where the clones and venv live (default `~/.cache/coyote/mesh-interop`). |
| `COYOTE_MESH_INTEROP_PYTHON` | The interpreter to spawn (default `<dir>/venv/bin/python`, else `python3`). |
| `COYOTE_MESH_INTEROP_DEBUG` | Set to have the reference log at `RNS.LOG_DEBUG` on stderr, and to print this crate's captured `mesh` debug log to stderr when each reference shuts down. |
| `COYOTE_WIKI_DIR` | A checkout of the project wiki (relative paths resolve against the crate root). Switches on the wiki half of `src/doc_drift.rs`, whose mesh checks pin the `Mesh*`, `Hooks` and `Home` wiki pages and the README to the REPL verb table, hook events, `mesh__*` tools and staging-inbox layout in the source; unset or blank, the wiki halves print `skipping: ...` and the repo-only halves still run, among them the check that the `mesh__peers` declaration says where a listing reads its paths. |

## `reference_peer.py`

One Python process, driven over stdin/stdout with one JSON object per line. Commands are
`{"id": N, "cmd": "...", ...}` and are answered with `{"id": N, "ok": true, ...}` or
`{"id": N, "ok": false, "error": "..."}`; what the reference observes on its own arrives as
`{"event": "...", ...}`. Bytes are lowercase hex. On start it writes a Reticulum config
(transport enabled, one `TCPServerInterface` on a free loopback port, no shared instance),
creates a Coyote-shaped destination `scope.session.<instance_id>` serving `/status` and
`/message` to anyone, and prints `READY {json}` with `relay_port`, `identity_hash`,
`destination_hash`, `name_hash` and `instance_id`. The reference peer does not implement
`/knock`, `/list`, `/fetch` or `/access`; the file-sharing paths are covered by Rust-only
in-process conformance vectors in `src/mesh/conformance/share_vectors.rs`,
`access_vectors.rs` and `live_vectors.rs` (the last runs its node-pair rows over the
loopback pair of `src/mesh/request/tests.rs` and its symlink rows on unix only), so the
interop matrix exercises `/status` and `/message` in both directions (the reference's
requests against Coyote's handlers, and Coyote's requests decoded by the reference), and
fetches one file above one Resource segment from the Coyote node over `/fetch` with the
reference as the requester.

| Command | Arguments | Reply / effect |
|---|---|---|
| `announce` | `display_name: str \| null` | Announces the peer destination with `SCOPE`, version `1` and the name. |
| `watch` | `instance_id` | Registers an announce handler for `scope.session.<instance_id>`; each hit is an `announce` event with `destination_hash`, `identity_hash`, `app_data`, `derived_destination_hash` (the reference's own derivation from the announced identity) and `decoded` (`magic_ok`, `version`, `display_name`). |
| `wait_path` | `destination_hash`, `timeout_secs` | Requests a path once and waits until the transport has one and the identity is known; replies with `hops`. |
| `request` | `destination_hash`, `instance_id`, `path`, `envelope` or `raw_envelope`, `timeout_secs` | Opens a link to `scope.session.<instance_id>`, identifies as the peer identity, sends the request and replies with `status` (`ready`/`failed`), `response` (an integer for a refusal code, a map otherwise) and `response_type`. In `envelope`, a string `name_hash` is hex; keys are emitted in the given order. |
| `silence` | `path` | Deregisters that request handler on the peer destination, so a request to it goes unanswered. Fails when nothing is registered at `path`. |
| `pn_start` | `cost` | Starts an `LXMRouter` propagation node at that stamp cost and announces it at once; replies with `destination_hash`, `stamp_cost`, `stamp_cost_flexibility`. |
| `pn_announce` | | Announces the running propagation node again, so a peer that restarted after `pn_start` files it; replies with `destination_hash`. |
| `pn_count` | | `count` of messages the node holds. |
| `pn_messages` | | Every held message as `transient_id`, `destination_hash`, `stamp_value`; those addressed to the peer's `lxmf.delivery` are also decrypted and unpacked (`title`, `content`, `fields`, `source_hash`, `timestamp`). |
| `quit` | | Shuts Reticulum down and exits. |

Every request served on the peer destination is reported as a `request` event with `path`,
`remote_identity` and the decoded `envelope`.

## Platform

The harness is unix-only, and so is the `interop` module (`#[cfg(unix)]`). That says nothing
about the mesh: product code under `src/mesh/` is never cfg-gated, and Windows mesh behaviour
is covered by the unit tests and the platform-independent vectors. CI runs this suite in the
informational `Mesh Interop` job on Linux only.
There it runs through `retry-failed.sh`, which re-runs only the tests that failed, at most
twice, and lists every test that needed a retry in the step summary under "Flaky interop tests
retried".
