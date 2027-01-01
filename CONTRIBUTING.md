# Contributing
Contributors are very welcome! **No contribution is too small and all contributions are valued.**

## Rust
You'll need to have the stable Rust toolchain installed in order to develop Coyote.

The Rust toolchain (stable) can be installed via rustup using the following command:

```shell
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

This will install `rustup`, `rustc` and `cargo`. For more information, refer to the [official Rust installation documentation](https://www.rust-lang.org/tools/install).

### Cross-checking the Windows target from Linux

The `cfg(windows)` code can be type-checked and linted from a Linux host through the gnu target.
Add the target (`rustup target add x86_64-pc-windows-gnu`), install `mingw-w64` and `nasm`
(`ring` assembles with `nasm`), and pass the big-object flag that `duckdb`'s bundled C++ needs to
get past `file too big`:

```shell
CXXFLAGS_x86_64_pc_windows_gnu='-Wa,-mbig-obj' CFLAGS_x86_64_pc_windows_gnu='-Wa,-mbig-obj' \
  cargo clippy --all-targets --target x86_64-pc-windows-gnu -- -D warnings
```

This compiles the Windows-only code and tests under clippy but does not run them, and it is the
gnu ABI rather than the msvc one the release builds use, so it is a type check and nothing more.
The msvc target cannot be built from Linux: its dependency build scripts need a C compiler that
targets Windows. The `windows-latest` CI leg is where the msvc build and the Windows tests run.

## Commitizen
[Commitizen](https://github.com/commitizen-tools/commitizen?tab=readme-ov-file) is a nifty tool that helps us write better commit messages. It ensures that our
commits have a consistent style and makes it easier to generate CHANGELOGS. Additionally,
Commitizen is used to run pre-commit checks to enforce style constraints.

Commit subjects are ASCII (no em dashes, arrows or ellipses); the CHANGELOG is generated from them.

To install `commitizen` and the `pre-commit` prerequisite, run the following command:

```shell
python3 -m pip install commitizen pre-commit
```

### Commitizen Quick Guide
To see an example commit to get an idea for the Commitizen style, run:

```shell
cz example
```

To see the allowed types of commits and their descriptions, run:

```shell
cz info
```

If you'd like to create a commit using Commitizen with an interactive prompt to help you get
comfortable with the style, use:

```shell
cz commit
```

## Setup workspace

1. Clone this repo
2. Run `cargo test` to set up hooks
3. Make changes
4. Run the application using `just run` or `just run`
   - Install `just` (`cargo install just`) if you haven't already to use the [justfile](./justfile) in this project.
5. Commit changes. This will trigger pre-commit hooks that will run format, test and lint. If there are errors or 
   warnings from Clippy, please fix them.
6. Push your code to a new branch named after the feature/bug/etc. you're adding. This will trigger pre-push hooks that 
   will run lint and test.
7. Create a PR

`src/doc_drift.rs` lints the project wiki against the source when pointed at a checkout of it:
`COYOTE_WIKI_DIR=../coyote.wiki cargo test doc_drift`. Without the variable its wiki halves
print `skipping:` and the repo-only checks still run.

### Running tests
CI runs the suite with [cargo-nextest](https://nexte.st) in two steps:
`cargo nextest run --all --profile ci -E 'not group(pty)'`, then
`cargo nextest run --all --profile ci-pty -E 'group(pty)'` for the suites that drive the binary on a pseudo-terminal.
Those suites form the `pty` test group (see `.config/nextest.toml`), and a failing test from it gets one retry. The
`ci-pty` profile runs two of them at a time; locally the group runs eight at a time, which suits a many-core host, so on
a smaller one pass `--test-threads N` or use `just test-pty <area>`. `just test` runs the whole suite under nextest
(`cargo nextest run --all`). `cargo test` still works locally, without the retry.

For a quicker loop, `just test-fast` runs the unit tests and every suite outside the `pty` group, and
`just test-pty <area>` runs only the pty suites whose binary name contains `<area>`, for example `just test-pty modals`
or `just test-pty tui_tools`. All three recipes, `just test` included, need `cargo-nextest`: install it with
`cargo install cargo-nextest --locked` (or `cargo binstall cargo-nextest`).

A debug build of Coyote reads three variables that exist only for those suites: `COYOTE_TUI_HOTKEY_IDLE_MS` replaces the
one-second hotkey gate on modals (the pty harness sets it short, and a test that pins the gate passes `1000`), and
`COYOTE_TUI_ELAPSED_OFFSET_SECS` adds whole seconds to the elapsed times redrawn on every frame (running rows, the
Working status, the roster), not to a settled row's duration. `COYOTE_JOB_KILL_GRACE_MS` shortens how long a cancelled
job may take to exit after each signal (five seconds by default, never longer). A build without debug assertions ignores
all three; CI's Linux leg proves it with `cargo test --profile nodebug --bin coyote debug_timing`.

### Windows cross-check
The `cfg(windows)` code can be type-checked and linted from a Linux host through the gnu target.
Add the target (`rustup target add x86_64-pc-windows-gnu`), install `mingw-w64` and `nasm`
(`ring` assembles with `nasm`), and pass the big-object flag that `duckdb`'s bundled C++ needs to
get past `file too big`:

```shell
CXXFLAGS_x86_64_pc_windows_gnu='-Wa,-mbig-obj' CFLAGS_x86_64_pc_windows_gnu='-Wa,-mbig-obj' \
  cargo clippy --all-targets --target x86_64-pc-windows-gnu -- -D warnings
```

This compiles the Windows-only code and tests under clippy but does not run them, and it is the
gnu ABI rather than the msvc one the release builds use, so it is a type check and nothing more.
The msvc target cannot be built from Linux: its dependency build scripts need a C compiler that
targets Windows. The `windows-latest` CI leg is where the msvc build and the Windows tests run.

On macOS, with `mingw-w64` from Homebrew, bindgen also needs the mingw sysroot; export it before running the
command above:

```shell
export BINDGEN_EXTRA_CLANG_ARGS_x86_64_pc_windows_gnu="--sysroot=$(brew --prefix mingw-w64)/toolchain-x86_64/x86_64-w64-mingw32 -I$(brew --prefix mingw-w64)/toolchain-x86_64/x86_64-w64-mingw32/include"
```

The gnu build takes several gigabytes; a separate `CARGO_TARGET_DIR` (for example `target/gnu-check`) keeps it from
invalidating the host build.

### Snapshot tests
The TUI's frame tests are [insta](https://insta.rs) snapshots under `src/tui/snapshots/` and `src/tui/tests/snapshots/`. A changed frame fails the
test and writes a `*.snap.new` (or, with `cargo insta` installed, a `*.pending-snap`) beside the old file; git ignores
both. Compare the two, and when the change is intended re-run that test with `INSTA_UPDATE=always` (or install the
reviewer once with `cargo install cargo-insta` and use `cargo insta review`) and commit the updated `.snap`. Never
commit a `.snap.new` or a `.pending-snap`.

### Sandbox dev kit for worker runs
A sandboxed run (`coyote --sandbox`, and the worker's sandboxed profiles) does not use the host binary. The box runs
the released image named on the `FROM darkalex17/coyote:v<version>` line of `assets/sbx-kit/coyote/coyote.dockerfile`,
whose tag follows the crate version in `Cargo.toml`. The release workflow (`.github/workflows/release.yaml`) rewrites
that tag and the `version` in `assets/sbx-kit/coyote/coyote.yaml` to the new version, and the release CI publishes the
image. In-box behaviour that is not released yet, such as the hidden `--worker-run` run protocol, is missing from the
box until a release image carries it.

To run your own build in the box, build a dev kit and point `COYOTE_SANDBOX_KIT` at it. From the repo root, with Docker
running (use `--platform linux/amd64` on an x86_64 host):

```shell
mkdir -p target/sbx-dev-kit/kit/coyote
docker run --rm --platform linux/arm64 -v "$PWD":/src -w /src -e CARGO_TARGET_DIR=/src/target/sbx-dev-kit \
  rust:1-trixie sh -c 'apt-get update && apt-get install -y cmake clang libclang-dev pkg-config libssl-dev \
  && cargo build --locked --bin coyote --features rust-embed/debug-embed \
  && objcopy --strip-debug target/sbx-dev-kit/debug/coyote target/sbx-dev-kit/kit/coyote/coyote'
cp assets/sbx-kit/coyote/coyote.yaml assets/sbx-kit/coyote/coyote.dockerfile target/sbx-dev-kit/kit/coyote/
echo 'COPY --chmod=0755 coyote /home/agent/.cargo/bin/coyote' >> target/sbx-dev-kit/kit/coyote/coyote.dockerfile
export COYOTE_SANDBOX_KIT="$PWD/target/sbx-dev-kit/kit/coyote"
cargo run -- --sandbox --sandbox-name coyote-dev --info </dev/null
```

The Linux build takes about ten minutes, and its own `CARGO_TARGET_DIR` keeps it from invalidating the host build.
A debug build without `--features rust-embed/debug-embed` reads its assets from the build host's source path, which
does not exist in the box.
Stripping the debug info takes the binary from well over a gigabyte to a few hundred megabytes. The kit dir must be
named `coyote`, because the loader expects exactly one `<dirname>.yaml` beside a `<dirname>.dockerfile`. The dev
dockerfile is the shipped one plus a `COPY` of your binary over the released one, so it cannot drift from the shipped
kit. Give `COYOTE_SANDBOX_KIT` an absolute path; Coyote refuses one that does not exist or is not a valid workload
kit. The first `--sandbox` run builds the box from the kit, which takes a couple of minutes, without a prompt. Run the
host side from the same checkout (`cargo run --`, as above) so both ends speak the same protocol.

`coyote --version` cannot tell a dev build from a release: both print the crate version. To check which build the
box runs, compare the binary hashes; the two must match:

```shell
shasum -a 256 target/sbx-dev-kit/kit/coyote/coyote
sbx exec coyote-dev sha256sum /home/agent/.cargo/bin/coyote
```

To check that the box speaks the host's run protocol, ask its coyote for the protocol version. A build that has the
`--worker-run` entry point prints its run protocol version, which must equal the host's; a build that predates it
does not answer the probe, which means the box lacks the run protocol:

```shell
sbx exec coyote-dev coyote --worker-run=probe
```

The tests that start a worker run its profiles in real boxes, and the worker-run launch tests run in boxes they create,
so they need `sbx` signed in and a dev kit. With both in place, run them like this:

```shell
COYOTE_SANDBOX_KIT="$PWD/target/sbx-dev-kit/kit/coyote" COYOTE_TEST_REQUIRE_SBX=1 cargo test --test worker_task_e2e --test worker_binary --test worker_run_binary
```

Without `sbx`, a signed-in daemon or `COYOTE_SANDBOX_KIT`, those tests print why and skip; `COYOTE_TEST_REQUIRE_SBX`
turns the skip into a failure. The first boxed test builds the box image from the kit, which takes a few minutes, and
each test removes the boxes it created when it ends.

### Recording the docs media
The TUI and REPL screenshots and gifs in the wiki and the README hero image are recorded by one script:

```shell
scripts/record-demos/record.sh --wiki ../coyote.wiki          # every tape
scripts/record-demos/record.sh --wiki ../coyote.wiki palette  # just one
```

It needs [vhs](https://github.com/charmbracelet/vhs), `ttyd`, `ffmpeg`, `gifsicle` and `python3` (3.9 or newer) on your
`PATH`, and the release binary from `cargo build --release`. The `agents--sql` and `agents--conversation-starters`
tapes also need `sqlite3`, the `rag--git-loader` and `macros--macros` tapes need `git`, and the `tools--prompt-modal`
tape needs `jq`.
Each tape in `scripts/record-demos/tapes/` replays a scripted model from `scripts/record-demos/scenarios/` in a
throwaway config dir. Coyote starts under `env -i` and gets only `PATH`, `HOME`, `TERM`, `LANG`, `LC_ALL`, `TZ`,
`SHELL`, `EDITOR`, `VISUAL`, `COYOTE_CONFIG_DIR` and `COYOTE_CACHE_DIR`, all set by the script. Its `PATH` is the demo
bin dir, then the dirs that hold `git`, `sqlite3`, `python3` and `jq` on your `PATH`, then
`/usr/bin:/bin:/usr/sbin:/sbin`. `vhs` and the shell it films also start under `env -i`, with only `TERM`, `LANG`, a
`PATH` of the same shape that holds `vhs`, `ttyd` and `ffmpeg`, and a `HOME` whose shell rc files are empty.

A tape fails if it makes no gif or png, if the model got a request no scripted reply fits, if a scripted reply went
unused, or if the mock model had to be killed or its log lacks the closing `done` line. Each tape must also write a text
dump with an `Output <name>.txt` line. Before anything is copied into the wiki, the script scans those dumps and a log
of everything Coyote drew during each tape, with escape sequences taken out, plus anything the launcher printed to
stderr. That log does not hold the shell around Coyote, so anything a tape does in the shell must stay inside a `Hide`
block; the one tape that films the shell (`rag--coyote-rag`) pins `PS1='> '` inside `Hide` first, because nothing the
shell draws is leak-scanned. It
checks each one as is and again with all whitespace removed, so a path that wrapped or was redrawn in pieces is still
caught. The run stops if one of them shows a home path, your own `$HOME`, your user or host
name, the run dir, the name of any tape (apart from tapes named after plain words such as `help`, `todo` or
`sessions`), `api_key`, the mock model's fallback reply, the value of a key, token or password variable from your
environment (values shorter than 8 characters are skipped), `sk-`, or something shaped like a key. User and host
names are matched without regard to case, as whole words in the as-is text and anywhere in the whitespace-free text.
The `sk-` and key-shape checks run on the as-is text only, because removing whitespace joins words into long runs. A
gif over 3 MB after optimising also fails the run. The wiki dir defaults to `$COYOTE_WIKI_DIR`, else `../coyote.wiki`
next to the repo.

Re-recording changes most images byte for byte, because clocks and ids differ between runs, so commit only the images
of the tapes you meant to re-record.

Recording uses `/tmp/demo` as the demo user's home, so only one recording can run at a time. A run that was killed can
leave `/tmp/demo` or the lock (`coyote-record-demos.<uid>.lock` under `$TMPDIR`, else `/tmp`) behind; the script names
whichever is in the way, and once no recording is running you can delete it. The tapes with `copy` in their name run
`.copy`, which overwrites your clipboard; only on macOS is a text clipboard put back afterwards.

A mesh tape films the mesh with a second, scripted Coyote session as the other side. Its scenario has a `peer` object
with the peer's display `name` and `session` (both default to `ben`), optional `replies` for a mock model of the peer's
own, in the same shape as the tape's, and its `steps`: `{"send": "<line>"}` waits for the prompt, then types the line
and Enter; `{"expect": "<regex>", "timeout_s": N}` waits for the regex in what the peer printed, and its named groups
fill `{name}` in later lines; `{"until": "<line>", "expect": "<regex>", "timeout_s": N}` types the line again every 2
seconds until its output matches. The filmed session's display name is `ada`. The script writes the mesh block of both
sessions' configs, so a mesh tape's scenario may not set `mesh:` in its own `config`. `scripts/record-demos/mesh_peer.py`
enters the peer's session and runs `.mesh on --yes` before the first step, runs the steps while vhs films, and keeps
the peer on the mesh until the tape ends. The peer joins
before the filmed session, so the filmed session hears it only once the peer announces again: when a tape needs the
filmed session to see the peer, the peer's steps wait until `.mesh people list` shows the filmed session, then run
`.mesh off --yes` and `.mesh on --yes`. Mesh tapes need `rnsd` on your `PATH`; `bash scripts/mesh-relay.sh
--no-service` installs it. The script runs a private rnsd for each
mesh tape, on free loopback ports and with no interfaces, so nothing from the real mesh or your network can show. Use
demo names only, such as `ada`, `ben` or `chloe`. The tape fails if the peer did not finish its steps, and the peer's
log is leak-scanned like the log of the filmed session.

A tape whose scenario's `peer` object has `"mode": "worker"`, such as `mesh--work-task`, starts a hidden
`coyote --worker` instead, and that worker runs each task in an sbx box. It needs `sbx` on your `PATH` and signed in
(`sbx ls` must work), and `COYOTE_SANDBOX_KIT` set to the absolute path of a dev kit built from your tree, as described
above, so the box runs the same code as the release binary. The worker reaches sbx through a wrapper in
`/tmp/demo/bin` that puts back your `HOME` and `TMPDIR`. The demo model listens on `0.0.0.0` for such a tape, because a
box reaches the host only as `host.docker.internal`; the worker gets its own copy of the config that names the model
there, while the filmed session still uses `127.0.0.1`. Afterwards the script removes the `coyote-work-*` boxes the tape
created and leaves every other box alone; the tape fails if `sbx ls` still lists one of them.

A tape's name picks where its images go. A tape named `<area>--<name>`, such as `agents--sql`, shows a feature of another
wiki page, so its files land next to that page's REPL images as `images/<area>/tui-<file>`. `<area>` is the image
folder, not the page name: `agents--todo-system` is shown on the TODO System page, and `sessions--sessions` on both the
Sessions and REPL pages. A tape named `<area>--<name>--repl`, such as `runs--new-run--repl`, films the REPL twin of
`<area>--<name>` with `coyote-demo --repl` and writes `images/<area>/<file>`, with no `tui-` prefix. Every other tape
writes to `images/tui/`. The wiki lint suites run with
`env COYOTE_WIKI_DIR=<wiki dir> cargo test --test tui_wiki_docs`, and the check that the TUI page's Keys table matches
the key help runs with `env COYOTE_WIKI_DIR=<wiki dir> cargo test --bin coyote keys::`. The recording setup itself (every
tape has a scenario, the README hero, the leak checks in `scripts/record-demos/leak_scan.sh`, and every recorded image is
on a wiki page next to its REPL twin) is checked with `env COYOTE_WIKI_DIR=<wiki dir> cargo test --test tui_docs_media`.
Wiki prose is plain ASCII. `env COYOTE_WIKI_DIR=<wiki dir> cargo test --test wiki_ascii` checks every page and skips
code blocks and inline code, so text there that quotes Coyote's output verbatim may keep its Unicode. The page-specific
wiki suites above may be stricter on the sections they pin.

### CI/CD Testing with Act
If you also are planning on testing out your changes before pushing them with [Act](https://github.com/nektos/act), you will need to set up `act`,
`docker`, and configure your local system to run different architectures:

1. Install `docker` by following the instructions on the [official Docker installation page](https://docs.docker.com/get-docker/).
2. Install `act` by following the instructions on the [official Act installation page](https://nektosact.com/installation/index.html).
3. Install `binfmt` on your system once so that `act` can run the correct architecture for the CI/CD workflows.
   You can do this by running:
   ```shell
   sudo docker run --rm --privileged tonistiigi/binfmt --install all
   ```

Then, you can run workflows locally without having to commit and see if the GitHub action passes or fails.

**For example**: To test the [release.yml](.github/workflows/release.yaml) workflow locally, you can run:

```shell
act -W .github/workflows/release.yml --input_type bump=minor
```

## Dependency policy

### No git dependencies at merge

A branch may carry a git dependency while it is in development, and only when it is pinned to an
exact `rev` (never a branch or a tag). **No branch may be merged to `main` while the resolved
dependency graph contains a git source.** Before merging, this must succeed (POSIX shell):

```shell
meta=$(cargo metadata --format-version 1 --locked) && ! printf '%s' "$meta" | grep -q '"source":"git+'
```

The gate is judged by exit status, never by output. Written as a bare pipe into `grep` it would
print nothing both when the graph is clean and when `cargo metadata` fails, and an unresolvable
git dependency is exactly what makes it fail. `--locked` keeps the gate from rewriting the
lockfile it is auditing.

You do not have to remember to run it. The `Merge Gates` job in
[ci.yaml](.github/workflows/ci.yaml) runs the same check on every pull request and fails the run
while a git source is in the graph, so the gate holds whether or not anyone ticks the box in the
pull request template. A development branch that still carries its `rev` pin will show that job
red on purpose; the red clears when the pin is replaced, not by editing the job. The checklist
item and this section are the explanation, CI is the enforcement.

A literal `grep` over `Cargo.toml` is not good enough. It is sensitive to whitespace and quoting,
and it sees only the root manifest: a git source reached through a dependency's own manifest, or
a `[patch]` declared in `.cargo/config.toml`, never appears there. The gate is on the resolved
graph rather than on `cargo publish` succeeding because the two are not the same test: `cargo
publish` rejects a dependency with a `git` key and no `version` key, but one carrying both
publishes happily and then resolves against the registry, which is the silent-downgrade case.

### The Reticulum transport fork

The Reticulum transport crate Coyote depends on is our fork,
[`coyote-rns-transport`](https://github.com/Dark-Alex-17/coyote-rns-transport). Patches to it
live in that repository and are published to crates.io, never as `vendor/` copies or a
`[patch.crates-io]` table: `cargo install coyote-ai` installs from the published package, which
carries neither. `lxmf-wire` and `reticulum-rs-core` stay upstream. A new upstream release is a
rebase and republish in the fork, then a version bump here. The fork moves on its own semver
line, so its version need not match `lxmf-wire`'s; what ties the two mesh crates is that both
depend on the one `reticulum-rs-core` the lock resolves.

### License texts

A dependency under a license whose text this repository does not already ship brings that text
with it; the shipped ones are `LICENSE`, `LICENSE-MIT`, `LICENSE-GPL-2.0` and
`LICENSE-BSD-3-Clause`. [NOTICE](./NOTICE) records which dependency each covers and what remains
open.

## Authorship Policy

All code in this repository is written and reviewed by humans, or AI-generated where explicitly disclosed.
AI-generated code (e.g., Copilot, ChatGPT, Claude, etc.) is permitted only when explicitly disclosed and
approved. For example: disclosing the use of AI-generated code in a PR description.

Submissions must certify that the contributor understands and can maintain the code they submit.

## Questions? Reach out to me!
If you encounter any questions while developing Coyote, please don't hesitate to reach out to me at 
alex.j.tusa@gmail.com. I'm happy to help contributors in any way I can, regardless of if they're new or experienced!
