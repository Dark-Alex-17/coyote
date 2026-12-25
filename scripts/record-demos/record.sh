#!/usr/bin/env bash
set -euo pipefail

# Records the TUI screenshots and gifs used by the wiki and the README.
#
# Usage:
#   scripts/record-demos/record.sh [--wiki <wiki dir>] [tape names...]
#
# With no tape names every tape in scripts/record-demos/tapes/ is recorded. The
# wiki dir defaults to $COYOTE_WIKI_DIR, else ../coyote.wiki next to the repo.
# A tape named <area>--<name> shows a feature of another wiki page, so its
# images land next to that page's REPL images as
# <wiki dir>/images/<area>/tui-<file>. A tape named <area>--<name>--repl
# films the REPL twin of such a tape and writes <wiki dir>/images/<area>/<file>.
# Every other tape writes to <wiki dir>/images/tui/<file>. <file> is whatever
# the tape names in its Output and Screenshot lines.
#
# Needs vhs, ttyd, ffmpeg, gifsicle and python3 on PATH, and the release binary
# from `cargo build --release`. The agents--sql and agents--conversation-starters
# tapes also need sqlite3, and the rag--git-loader and macros--macros tapes
# need git. The tools--prompt-modal tape needs jq, and the mesh--* tapes need
# rnsd from Reticulum and lsof.
#
# A mesh--* tape starts an rnsd of its own on free loopback ports, with
# transport off and no interfaces, so nothing reaches your LAN or your rnsd,
# and its config at /tmp/demo/.reticulum. It also starts a hidden peer
# session (mesh_peer.py) on the demo config dir, so the two are sessions of
# one user, with a mock model of its own that has no replies scripted. The
# tape's scenario holds a "peer" object: the peer's "session" name, the
# "trigger" text the filmed session must draw first, and the "send" line the
# peer then types. The tape fails when the peer never joins or never sends,
# when its mock got a request, or when that rnsd ignored SIGTERM or left a
# process behind.
# The peer starts once the filmed session draws "Joined the mesh as ". The
# TUI moves the cursor over the space between words, so the peer never sees
# that text there: a TUI tape names one word drawn after its join, such as
# "Joined", in the peer's optional "start_after", and its trigger is one word
# too.
# The mesh block of the config is written here, so a mesh tape cannot set
# mesh keys in the scenario's "config"; its optional "mesh" string holds
# them instead, as YAML lines that go under mesh: as they stand, such as
# "steering:\n  enabled: true\n".
#
# Each tape runs against a scripted model (mock_llm.py replaying
# scenarios/<tape>.json) with HOME set to a fresh /tmp/demo, the config dir at
# /tmp/demo/.config/coyote, the cache at /tmp/demo/.cache/coyote and the
# working dir at /tmp/demo/work, so no mktemp suffix or tape name shows up in
# the paths on screen; fixtures() adds the agents, roles and documents a tape
# needs. Coyote starts under env -i with only PATH, HOME, TERM, LANG, LC_ALL,
# TZ, SHELL, EDITOR, VISUAL, COYOTE_CONFIG_DIR and COYOTE_CACHE_DIR, all set
# here, so no key or setting of yours reaches it or its tools. That PATH is
# /tmp/demo/bin, then the dirs your PATH has git, sqlite3, python3 and jq
# in, then /usr/bin:/bin:/usr/sbin:/sbin.
# vhs and the shell it films start under env -i too, with only PATH (the
# same shape, with the dirs of vhs, ttyd and ffmpeg), TERM, LANG and a HOME
# at /tmp/demo/.demo/home whose shell rc files are empty.
#
# The path is fixed, so the tapes run one at a time and only one recording
# can run at once. The lock is a coyote-record-demos.<uid>.lock dir under
# $TMPDIR (else /tmp), and /tmp/demo itself is made with mode 700 before
# each tape; the script refuses to start while /tmp/demo exists. After each
# tape its /tmp/demo moves into a mktemp run dir, which is kept for
# inspection when the run fails.
#
# A tape fails when it makes no gif or png, when the model got a request no
# scripted reply fits, when a scripted reply went unused, or when the mock
# had to be killed or its log lacks the closing done line. A runs daemon the
# tape started under /tmp/demo is stopped after it, and the tape fails when
# that daemon ignores SIGTERM or a process still holds its runs dir open.
# Every tape must write a text dump with an Output <name>.txt line. Before
# anything is copied into the wiki, two things are scanned for leaks: those
# dumps and
# screen.log, every byte Coyote drew during the tape with the escape
# sequences taken out, plus whatever the launcher printed to stderr.
# screen.log does not cover the shell, so shell content must stay inside
# Hide; rag--coyote-rag films the shell, and its shell part shows only the
# pinned PS1='> ' and the typed command. tui_docs_media.rs checks that no
# other tape types at the shell while shown. Each is checked as is and
# again with all whitespace removed, so a
# path that wrapped or was redrawn in pieces is still found. The run stops if
# one shows a home path, your $HOME, your user or host name, the run dir, the
# name of any tape but the few named after plain words, api_key, the mock
# model's fallback reply, the value of a key, token or password variable from
# your environment (values under 8 chars are skipped), or (in the as-is text
# only) sk- or something shaped like a key. User and host
# names match as whole words in the as-is text and anywhere in the squashed
# text, ignoring case; a user or host named after a word the fixtures show,
# such as demo or a customer name, is not checked, with a warning. The tapes
# with copy in their name run `.copy`, which writes to the system clipboard;
# on macOS a text clipboard is restored afterwards.

# Only builtins run before the tool check below, so --help and argument
# errors work with nothing on PATH.
here="${BASH_SOURCE[0]%/*}"
[[ "$here" != "${BASH_SOURCE[0]}" ]] || here=.
here="$(cd "$here" && pwd)"
# shellcheck source-path=SCRIPTDIR source=leak_scan.sh
source "$here/leak_scan.sh"
repo="$(cd "$here/../.." && pwd)"
binary="$repo/target/release/coyote"
wiki="${COYOTE_WIKI_DIR:-$repo/../coyote.wiki}"
max_gif_bytes=$((3 * 1024 * 1024))

usage() {
  echo "Usage: $0 [--wiki <wiki dir>] [tape names...]"
  echo
  echo "Mesh tapes: a tape named mesh--<name> films the TUI and mesh--<name>--repl"
  echo "the REPL, both written to <wiki dir>/images/mesh/. Each runs an rnsd of its"
  echo "own (rnsd must be on PATH) on free loopback ports with no interfaces, and a"
  echo "hidden peer session of the same user. The scenario's \"peer\" object gives the"
  echo "peer's \"session\" name, the \"trigger\" text the filmed session must show, and"
  echo "the \"send\" line the peer types then, such as"
  echo "  .mesh messaging send <filmed session> --yes \"<text>\""
  echo "The peer starts once the filmed session shows \"Joined the mesh as \", or the"
  echo "peer's optional \"start_after\" text. The TUI draws each word apart, so a TUI"
  echo "tape sets \"start_after\" to one word, such as \"Joined\", and its trigger"
  echo "is one word too."
  echo "An optional \"mesh\" string in the scenario holds more YAML lines for the"
  echo "mesh: block, such as \"steering:\\n  enabled: true\\n\"."
  echo "Start the filmed session with --session, and have the tape wait for what"
  echo "the peer's message causes."
  echo
  echo "Tapes:"
  for tape in "$here"/tapes/*.tape; do
    tape="${tape##*/}"
    echo "  ${tape%.tape}"
  done
}

die() {
  echo "record.sh: $*" >&2
  exit 1
}

names=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    --wiki)
      [[ $# -ge 2 ]] || die "--wiki needs a directory"
      wiki="$2"
      shift 2
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    -*)
      usage >&2
      exit 2
      ;;
    *)
      for seen in ${names[@]+"${names[@]}"}; do
        [[ "$seen" != "$1" ]] || die "tape named twice: $1"
      done
      names+=("$1")
      shift
      ;;
  esac
done

for tool in vhs ttyd ffmpeg gifsicle python3; do
  command -v "$tool" > /dev/null || die "$tool is not on PATH"
done
[[ -x "$binary" ]] || die "$binary is missing; run cargo build --release"
[[ -d "$wiki" ]] || die "wiki dir $wiki does not exist; pass --wiki <dir>"
wiki="$(cd "$wiki" && pwd)"

if [[ ${#names[@]} -eq 0 ]]; then
  for tape in "$here"/tapes/*.tape; do
    names+=("$(basename "$tape" .tape)")
  done
fi
for name in "${names[@]}"; do
  [[ -f "$here/tapes/$name.tape" ]] || die "no tape named $name"
  [[ -f "$here/scenarios/$name.json" ]] || die "no scenario for $name"
  [[ $name != runs--* ]] || command -v lsof > /dev/null || die "lsof is not on PATH"
  if [[ $name == mesh--* ]]; then
    command -v rnsd > /dev/null || die "rnsd is not on PATH"
    command -v lsof > /dev/null || die "lsof is not on PATH"
  fi
done

demo=/tmp/demo
conf="$demo/.config/coyote"
lock="${TMPDIR:-/tmp}"
lock="${lock%/}/coyote-record-demos.$(id -u).lock"
mkdir -m 700 "$lock" 2> /dev/null \
  || die "another recording is running; if none is, remove $lock and run again"

run=""
current=""
mock_pids=()
mock_dirs=()
rnsd_pid=""
rnsd_port=""
rnsd_killed=""
peer_pid=""
peer_args=""
# The mocks and peer helper the current tape started, kept after they are
# stopped so tape_leftovers can check that none survived.
tape_pids=""
daemon_pids=()
daemon_killed=""
held_by=""
saved_clipboard=""

# A mock that needs SIGKILL never logs its unused replies, so a mock.killed
# file next to its log makes check_mock_log refuse the log instead of passing
# it. It is written from whether the mock outlived the grace period, because
# kill -9 also succeeds on a mock that exited and has not been reaped yet.
stop_mocks() {
  local i pid _
  for ((i = 0; i < ${#mock_pids[@]}; i++)); do
    pid="${mock_pids[i]}"
    kill "$pid" 2> /dev/null || true
    for _ in $(seq 30); do
      kill -0 "$pid" 2> /dev/null || break
      sleep 0.1
    done
    if kill -0 "$pid" 2> /dev/null; then
      touch "${mock_dirs[i]}/mock.killed"
      kill -9 "$pid" 2> /dev/null || true
    fi
    wait "$pid" 2> /dev/null || true
  done
  mock_pids=()
  mock_dirs=()
}

# Stops the rnsd a mesh tape started. The pid is signalled only while its
# command line still ends in rnsd --config with the tape's config dir, so an
# rnsd of yours is never touched. rnsd_killed is set like mock.killed.
stop_rnsd() {
  local args _
  [[ -n "$rnsd_pid" ]] || return 0
  args="$(ps -o args= -p "$rnsd_pid" 2> /dev/null)" || args=""
  if [[ "$args" == *"rnsd --config $demo/.reticulum" ]]; then
    kill "$rnsd_pid" 2> /dev/null || true
    for _ in $(seq 50); do
      kill -0 "$rnsd_pid" 2> /dev/null || break
      sleep 0.1
    done
    if kill -0 "$rnsd_pid" 2> /dev/null; then
      rnsd_killed=1
      kill -9 "$rnsd_pid" 2> /dev/null || true
    fi
  fi
  wait "$rnsd_pid" 2> /dev/null || true
  rnsd_pid=""
}

# Prints the pid and command line of every process still running with the
# tape's rnsd config dir, one per line.
rnsd_leftovers() {
  local pids
  pids="$(pgrep -f "rnsd --config $demo/.reticulum" | paste -sd , -)" || pids=""
  [[ -z "$pids" ]] || ps -o pid=,args= -p "$pids" 2> /dev/null | sed 's/^ *//'
}

# Prints the pid of every process whose command line is exactly the peer
# REPL's. The comparison is literal because that line is not a safe regex.
peer_pids() {
  local pid args
  [[ -n "$peer_args" ]] || return 0
  ps -axo pid=,args= | while read -r pid args; do
    [[ "$args" != "$peer_args" ]] || echo "$pid"
  done
}

# Prints the pid and command line of every process of the tape still
# running, one per line: its mocks, its peer helper and peer REPL, and
# anything on its rnsd config dir.
tape_leftovers() {
  local pid args
  for pid in $tape_pids; do
    args="$(ps -o args= -p "$pid" 2> /dev/null)" || continue
    [[ "$args" != *"$here/mock_llm.py "* && "$args" != *"$here/mesh_peer.py "* ]] \
      || echo "$pid $args"
  done
  for pid in $(peer_pids); do
    echo "$pid $peer_args"
  done
  rnsd_leftovers
}

# Stops the hidden peer of a mesh tape and returns mesh_peer.py's exit
# status. mesh_peer.py quits its REPL on SIGTERM; if mesh_peer.py itself
# needs SIGKILL, that REPL is killed by its exact command line, which no
# Coyote of yours has.
stop_peer() {
  local rc=0 pid _
  [[ -n "$peer_pid" ]] || return 0
  kill "$peer_pid" 2> /dev/null || true
  for _ in $(seq 100); do
    kill -0 "$peer_pid" 2> /dev/null || break
    sleep 0.1
  done
  kill -9 "$peer_pid" 2> /dev/null || true
  wait "$peer_pid" 2> /dev/null || rc=$?
  peer_pid=""
  for pid in $(peer_pids); do
    kill -9 "$pid" 2> /dev/null || true
    rc=1
  done
  return "$rc"
}

# Stops the runs daemon a tape started under $demo, so no run outlives the
# tape. The daemon has no stop command or idle timeout, and the pid in
# daemon.json is signalled only while its command line is exactly this
# binary's --runs-daemon, so a daemon of yours is never touched. Returns 1
# when something still holds the runs dir open, which catches a daemon left
# running and the orphaned children of a killed one, and names those
# processes in held_by. daemon_killed works like rnsd_killed.
stop_daemon() {
  local runs="$demo/.cache/coyote/runs" pid args file pgid pids _
  held_by=""
  [[ ! -L "$demo" && -f "$runs/daemon.json" ]] || return 0
  pid="$(python3 -c 'import json,sys;print(json.load(sys.stdin)["pid"])' < "$runs/daemon.json")" \
    || return 1
  args="$(ps -o args= -p "$pid" 2> /dev/null)" || args=""
  if [[ "$args" == "$binary --runs-daemon" ]]; then
    daemon_pids+=("$pid")
    kill "$pid" 2> /dev/null || true
    for _ in $(seq 150); do
      kill -0 "$pid" 2> /dev/null || break
      sleep 0.1
    done
    if kill -0 "$pid" 2> /dev/null; then
      daemon_killed=1
      kill -9 "$pid" 2> /dev/null || true
    fi
  fi
  # The daemon's shutdown SIGKILLs each run's wrapper, but the run itself
  # leads a process group of its own and would stream on until the mock
  # went away, writing into $demo after it moved.
  for file in "$runs"/records/*/child.pgid; do
    [[ -f "$file" ]] || continue
    pgid="$(cat "$file")"
    [[ "$pgid" =~ ^[0-9]+$ ]] || continue
    args="$(ps -o args= -p "$pgid" 2> /dev/null)" || continue
    [[ "$args" == "$binary --headless --runs-child-of "* ]] || continue
    kill -- "-$pgid" 2> /dev/null || true
    for _ in $(seq 50); do
      kill -0 -- "-$pgid" 2> /dev/null || break
      sleep 0.1
    done
    kill -9 -- "-$pgid" 2> /dev/null || true
  done
  pids="$(lsof -t +D "$runs" 2> /dev/null | sort -u | paste -sd , -)"
  [[ -n "$pids" ]] || return 0
  held_by="$(ps -o pid=,args= -p "$pids" 2> /dev/null | sed 's/^ *//' | paste -sd ';' -)"
  held_by="${held_by:-$pids}"
  return 1
}

# Runs on every exit, so no step may stop it before the lock is removed.
cleanup() {
  local rc=$? leftover
  set +e
  if [[ -n "$current" ]] && ! stop_daemon; then
    echo "record.sh: a process still holds $demo/.cache/coyote/runs open: ${held_by:-unknown}" >&2
  fi
  stop_peer
  stop_mocks
  stop_rnsd
  if [[ -n "$current" ]]; then
    leftover="$(tape_leftovers)"
    [[ -z "$leftover" ]] || echo "record.sh: still running from $current: ${leftover//$'\n'/; }" >&2
  fi
  # Removed before a failed run's dir is kept, so your clipboard never
  # stays behind in /tmp.
  if [[ -n "$saved_clipboard" ]]; then
    pbcopy < "$saved_clipboard"
    rm -f "$saved_clipboard"
    saved_clipboard=""
  fi
  if [[ -n "$current" && -d "$demo" && ! -L "$demo" ]]; then
    if [[ $rc -eq 0 ]]; then
      rm -rf "$demo"
    else
      mv "$demo" "$run/$current"
    fi
  fi
  if [[ -n "$run" ]]; then
    if [[ $rc -eq 0 ]]; then
      rm -rf "$run"
    else
      echo "record.sh: left $run for inspection" >&2
    fi
  fi
  rmdir "$lock"
}
trap cleanup EXIT

if [[ -e "$demo" || -L "$demo" ]]; then
  die "$demo already exists; if no recording is running, remove it (rm -rf $demo) and run again"
fi
run="$(mktemp -d /tmp/coyote-demo.XXXXXX)"
stage="$run/out"
mkdir -p "$stage"
if [[ " ${names[*]} " == *copy* ]] && command -v pbpaste > /dev/null; then
  saved_clipboard="$run/clipboard"
  # pbpaste prints nothing for an image clipboard, and restoring that empty
  # text would wipe the image.
  if ! pbpaste > "$saved_clipboard" 2> /dev/null || [[ ! -s "$saved_clipboard" ]]; then
    saved_clipboard=""
  fi
fi

start_mock() {
  local dir="$1" scenario="$2" label="$3" pid _
  env -i PATH="$PATH" HOME="$demo" python3 "$here/mock_llm.py" \
    --scenario "$scenario" \
    --port-file "$dir/port" \
    --log "$dir/mock.log" &
  pid=$!
  mock_pids+=("$pid")
  mock_dirs+=("$dir")
  tape_pids+=" $pid"
  for _ in $(seq 100); do
    [[ -s "$dir/port" ]] && return 0
    kill -0 "$pid" 2> /dev/null || die "the mock model for $label exited"
    sleep 0.1
  done
  die "the mock model for $label never reported its port"
}

# A loopback TCP port nothing listens on yet. rnsd binds it a moment later,
# so start_rnsd names the port should another program take it first.
free_port() {
  python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'
}

# Starts the mesh tape's own rnsd and waits until it listens: a shared
# instance on TCP, transport off and no interfaces, so the two sessions reach
# only each other. Its config dir is $demo/.reticulum, the one Coyote reads
# rnsd's settings from with HOME at $demo.
start_rnsd() {
  local name="$1" dir="$demo/.reticulum" control _
  rnsd_port="$(free_port)"
  control="$(free_port)"
  while [[ "$control" == "$rnsd_port" ]]; do
    control="$(free_port)"
  done
  mkdir -p "$dir"
  cat > "$dir/config" << EOF
[reticulum]
  enable_transport = No
  share_instance = Yes
  shared_instance_type = tcp
  shared_instance_port = $rnsd_port
  instance_control_port = $control
  panic_on_interface_error = No

[logging]
  loglevel = 4

[interfaces]
EOF
  env -i PATH="$(pinned_path python3)" HOME="$demo" "$(command -v rnsd)" --config "$dir" \
    > "$demo/.demo/rnsd.log" 2>&1 &
  rnsd_pid=$!
  for _ in $(seq 100); do
    kill -0 "$rnsd_pid" 2> /dev/null || die "rnsd for $name exited (see $run/$name/.demo/rnsd.log)"
    if lsof -nP -a -p "$rnsd_pid" -iTCP:"$rnsd_port" -sTCP:LISTEN > /dev/null 2>&1 \
      && lsof -nP -a -p "$rnsd_pid" -iTCP:"$control" -sTCP:LISTEN > /dev/null 2>&1; then
      return 0
    fi
    sleep 0.1
  done
  die "rnsd for $name never listened on ports $rnsd_port and $control"
}

# Gives the demo config the mesh block for the tape's rnsd, with the lines of
# scenario $3's "mesh" string under it, and a peer client for the hidden
# peer's mock model on port $2.
write_mesh_config() {
  local dir="$1" peer_port="$2" scenario="$3"
  env -i PATH="$PATH" HOME="$demo" python3 - "$dir/config.yaml" "$peer_port" "$rnsd_port" "$scenario" << 'EOF'
import json, sys
path, peer_port, rnsd_port, scenario = sys.argv[1:]
peer = f"""  - type: openai-compatible
    name: peer
    api_base: 'http://127.0.0.1:{peer_port}/v1'
    api_key: 'demo'
    models:
      - name: demo-model
        max_input_tokens: 128000
        supports_function_calling: true
"""
mesh = f"""mesh:
  enabled: true
  rnsd:
    port: {rnsd_port}
"""
with open(scenario, encoding="utf-8") as f:
    extra = json.load(f).get("mesh", "")
if not isinstance(extra, str):
    sys.exit(f"{scenario}: \"mesh\" must be a string of YAML lines")
mesh += "".join(f"  {line}\n" for line in extra.splitlines())
with open(path, encoding="utf-8") as f:
    text = f.read()
if "\nclients:\n" not in text or "\nmesh:" in text:
    sys.exit(f"{path} has no clients list to add the peer to, or a mesh block already")
with open(path, "w", encoding="utf-8") as f:
    f.write(text.replace("\nclients:\n", "\nclients:\n" + peer, 1) + mesh)
EOF
}

# Prints the "peer" object's $2 from scenario $1, or $3 when given and the
# object has no $2.
peer_setting() {
  python3 -c 'import json, sys
peer = json.load(open(sys.argv[1]))["peer"]
print(peer.get(sys.argv[2], sys.argv[3]) if sys.argv[3:] else peer[sys.argv[2]])' "$@" \
    || die "${1##*/} has no peer.$2"
}

# Starts the hidden peer of a mesh tape, which joins the mesh once the filmed
# session has. It runs under the launcher's pinned env with the peer client's
# model.
start_peer() {
  local meta="$demo/.demo" scenario="$here/scenarios/$1.json" session trigger send start_after
  session="$(peer_setting "$scenario" session)"
  trigger="$(peer_setting "$scenario" trigger)"
  send="$(peer_setting "$scenario" send)"
  start_after="$(peer_setting "$scenario" start_after "Joined the mesh as ")"
  peer_args="$binary --repl --session $session --model peer:demo-model"
  (cd "$demo/work" && exec env -i PATH="$PATH" HOME="$demo" python3 "$here/mesh_peer.py" \
    --log "$meta/peer.log" --status "$meta/peer.status" --watch "$meta/screen.log" \
    --start-after "$start_after" --joined "Joined the mesh as " --prompt "$session) " \
    --trigger "$trigger" --send "$send" --sent "Sent " -- \
    env -i PATH="$(pinned_path git sqlite3 python3 jq)" HOME="$demo" TERM=xterm-256color \
    LANG=en_US.UTF-8 LC_ALL=en_US.UTF-8 TZ=UTC SHELL=/bin/bash EDITOR=vi VISUAL=vi \
    COYOTE_CONFIG_DIR="$conf" COYOTE_CACHE_DIR="$demo/.cache/coyote" \
    "$binary" --repl --session "$session" --model peer:demo-model) 2> "$meta/peer.err" &
  peer_pid=$!
  tape_pids+=" $peer_pid"
}

write_script() {
  cat > "$1"
  chmod 755 "$1"
}

write_tool() {
  write_script "$1/functions/tools/$2.sh"
}

# The tools print to stdout, which the tool's transcript row shows, and to
# LLM_OUTPUT, which the model reads.
write_demo_tools() {
  local dir="$1"
  mkdir -p "$dir/functions/tools"
  write_tool "$dir" count_lines << 'EOF'
#!/usr/bin/env bash

# @describe Count the lines of every source file in the project.

# @env LLM_OUTPUT=/dev/stdout The output path

main() {
    find src -name '*.rs' -print0 | sort -z | xargs -0 wc -l | tee -a "$LLM_OUTPUT"
}
EOF
  write_tool "$dir" run_tests << 'EOF'
#!/usr/bin/env bash

# @describe Run the project's test suite.

# @env LLM_OUTPUT=/dev/stdout The output path

main() {
    local t
    {
        echo "running 6 tests"
        for t in parse_empty parse_list parse_nested render_table render_code wrap_long_line; do
            sleep 0.2
            echo "test tests::$t ... ok"
        done
        echo
        echo "test result: ok. 6 passed; 0 failed; 0 ignored"
    } | tee -a "$LLM_OUTPUT"
}
EOF
  write_tool "$dir" slow_build << 'EOF'
#!/usr/bin/env bash

# @describe Build the release artifacts. Takes a while.

# @env LLM_OUTPUT=/dev/stdout The output path

main() {
    local step
    for step in fetch compile link package; do
        echo "build: $step" | tee -a "$LLM_OUTPUT"
        sleep 6
    done
    echo "build: done" | tee -a "$LLM_OUTPUT"
}
EOF
  write_tool "$dir" publish_release << 'EOF'
#!/usr/bin/env bash

# @describe Tag and publish a release, asking the user for the details.

# @env LLM_OUTPUT=/dev/stdout The output path

source "$LLM_PROMPT_UTILS_FILE"

main() {
    local channels=(stable beta nightly) version channel
    version="$(input "Version to release:")"
    channel="${channels[$(list "Release channel:" "${channels[@]}")]}"
    if [[ "$(confirm "Publish $version to $channel?")" == "1" ]]; then
        echo "published $version to $channel" | tee -a "$LLM_OUTPUT"
    else
        echo "cancelled" | tee -a "$LLM_OUTPUT"
    fi
}
EOF
}

write_demo_agents() {
  local dir="$1"
  mkdir -p "$dir/agents/lead" "$dir/agents/scout"
  cat > "$dir/agents/lead/config.yaml" << 'EOF'
name: lead
description: Splits work across helpers.
model: demo:demo-model
instructions: You lead the work and hand parts of it to helpers.
can_spawn_agents: true
global_tools:
  - slow_build.sh
  - run_tests.sh
EOF
  cat > "$dir/agents/scout/config.yaml" << 'EOF'
name: scout
description: Reads the code and reports back.
model: demo:demo-model
instructions: You read code and report what you find.
global_tools:
  - count_lines.sh
EOF
}

write_demo_project() {
  local work="$1"
  mkdir -p "$work/src"
  cat > "$work/Cargo.toml" << 'EOF'
[package]
name = "notes"
version = "0.1.0"
edition = "2021"
EOF
  cat > "$work/src/main.rs" << 'EOF'
mod parse;
mod render;

fn main() {
    let text = std::fs::read_to_string("notes.md").unwrap_or_default();
    let doc = parse::parse(&text);
    print!("{}", render::render(&doc));
}
EOF
  cat > "$work/src/parse.rs" << 'EOF'
pub enum Block {
    Heading(String),
    Item(String),
    Text(String),
}

pub fn parse(text: &str) -> Vec<Block> {
    text.lines()
        .map(|line| {
            if let Some(rest) = line.strip_prefix("# ") {
                Block::Heading(rest.to_string())
            } else if let Some(rest) = line.strip_prefix("- ") {
                Block::Item(rest.to_string())
            } else {
                Block::Text(line.to_string())
            }
        })
        .collect()
}
EOF
  cat > "$work/src/render.rs" << 'EOF'
use crate::parse::Block;

pub fn render(doc: &[Block]) -> String {
    let mut out = String::new();
    for block in doc {
        match block {
            Block::Heading(text) => out.push_str(&format!("{}\n", text.to_uppercase())),
            Block::Item(text) => out.push_str(&format!("  * {text}\n")),
            Block::Text(text) => out.push_str(&format!("{text}\n")),
        }
    }
    out
}
EOF
}

write_config() {
  local dir="$1" port="$2" scenario="$3"
  printf 'demo\n' > "$dir/vault-pass"
  chmod 600 "$dir/vault-pass"
  cat > "$dir/config.yaml" << EOF
model: demo:demo-model
function_calling_support: true
stream: true
save_session: null
vault_password_file: '$dir/vault-pass'
clients:
  - type: openai-compatible
    name: demo
    api_base: 'http://127.0.0.1:$port/v1'
    api_key: 'demo'
    models:
      - name: demo-model
        max_input_tokens: 128000
        supports_function_calling: true
      - name: demo-mini
        max_input_tokens: 32000
        supports_function_calling: true
      - name: demo-large
        max_input_tokens: 200000
        supports_function_calling: true
      - name: demo-embed
        type: embedding
        max_tokens_per_chunk: 2048
        default_chunk_size: 1000
        max_batch_size: 50
enabled_tools:
  - count_lines
  - run_tests
  - slow_build
  - publish_release
workspace_instructions: false
memory: false
EOF
  # The scenario's config lines go last and replace any top-level key above
  # with the same name, dropping its whole block (the key line and the
  # indented or blank lines under it), so a scenario can override any setting.
  env -i PATH="$PATH" HOME="$demo" python3 - "$dir/config.yaml" "$scenario" << 'EOF'
import json, re, sys
path, scenario = sys.argv[1:]
with open(scenario, encoding="utf-8") as f:
    extra = json.load(f).get("config", "")
keys = set(re.findall(r"^(\w+):", extra, re.M))
kept, dropping = [], False
with open(path, encoding="utf-8") as f:
    for line in f:
        top = re.match(r"(\w+):", line)
        if top:
            dropping = top.group(1) in keys
        elif line.strip() and not line[0].isspace():
            dropping = False
        if not dropping:
            kept.append(line)
with open(path, "w", encoding="utf-8") as f:
    f.write("".join(kept) + extra)
EOF
}

# A small shop database and an agent whose tools query it with sqlite3.
write_sql_agent() {
  command -v sqlite3 > /dev/null || die "sqlite3 is not on PATH"
  env -i PATH="$PATH" HOME="$demo" sqlite3 "$demo/work/shop.db" << 'EOF'
CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT, city TEXT);
CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER, total REAL, shipped TEXT);
INSERT INTO customers VALUES
  (1, 'Ada Park', 'Lisbon'), (2, 'Ben Okafor', 'Leeds'), (3, 'Chloe Martin', 'Lyon'),
  (4, 'Dev Rao', 'Pune'), (5, 'Eva Lind', 'Malmo');
INSERT INTO orders VALUES
  (1, 1, 120.0, '2024-05-02'), (2, 1, 80.5, '2024-05-19'), (3, 2, 42.0, '2024-05-07'),
  (4, 3, 310.0, '2024-05-11'), (5, 4, 75.25, '2024-05-23'), (6, 3, 18.0, '2024-05-28'),
  (7, 5, 64.0, '2024-05-30'), (8, 2, 99.9, '2024-05-31');
EOF
  mkdir -p "$conf/agents/sql"
  cat > "$conf/agents/sql/config.yaml" << 'EOF'
name: sql
description: Answers questions about the shop database.
model: demo:demo-model
instructions: You answer questions about a SQLite database with the tools you have.
conversation_starters:
  - What tables are in the database?
  - Who are the top 3 customers by total spend?
  - How many orders shipped in May?
EOF
  write_script "$conf/agents/sql/tools.sh" << EOF
#!/usr/bin/env bash
set -e

# @env LLM_OUTPUT=/dev/stdout The output path
# @describe Query the shop database

# @cmd List all tables
list_tables() {
    sqlite3 '$demo/work/shop.db' '.tables' | tee -a "\$LLM_OUTPUT"
}

# @cmd Execute a SELECT query
# @option --query! SELECT SQL query to execute
read_query() {
    sqlite3 -box '$demo/work/shop.db' "\$argc_query" | tee -a "\$LLM_OUTPUT"
}
EOF
}

# The user guide of the demo project, as documents for a knowledge base.
write_rag_docs() {
  local work="$1"
  mkdir -p "$work/docs"
  cat > "$work/docs/install.md" << 'EOF'
# Installing notes

1. Download the archive for your system from the releases page.
2. Unpack it and put the `notes` binary somewhere on your PATH.
3. Run `notes init` once to create the notes folder in your home directory.
EOF
  cat > "$work/docs/export.md" << 'EOF'
# Exporting notes

`notes export --format html` writes every note as a web page into `export/`.
`notes export --format pdf` makes one PDF with a table of contents.
Exports skip notes tagged `private` unless you pass `--all`.
EOF
  cat > "$work/docs/sync.md" << 'EOF'
# Syncing notes

`notes sync` pushes your notes to the folder set in `sync_dir` and pulls
changes made on other machines. Conflicts are kept side by side as
`<note>.conflict.md` so nothing is lost.
EOF
}

# A few short pages about Coyote, standing in for a clone of its wiki.
write_wiki_docs() {
  local work="$1"
  mkdir -p "$work/coyote-wiki"
  cat > "$work/coyote-wiki/Home.md" << 'EOF'
# Coyote

Coyote is an all-in-one AI tool for the terminal: a chat TUI and REPL, a
shell assistant, RAG, tools, agents and MCP servers, for any model provider.
EOF
  cat > "$work/coyote-wiki/Sessions.md" << 'EOF'
# Sessions

Start a session with `.session <name>` to keep a conversation going across
runs. Leave it with `.exit session`, and Coyote asks whether to save it.
EOF
  cat > "$work/coyote-wiki/RAG.md" << 'EOF'
# RAG

`.rag <name>` builds a knowledge base from files, folders, URLs or a document
loader, and later questions are answered from the parts that match best.
EOF
}

# Makes the demo project in $1 a git repo, with a document loader that turns
# the tracked files into the JSON list of documents Coyote reads from a loader.
write_git_repo() {
  local repo="$1"
  local git=(env -i PATH="$PATH" HOME="$demo" XDG_CONFIG_HOME="$demo/.config"
    GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
    GIT_AUTHOR_NAME=Demo GIT_AUTHOR_EMAIL=demo@example.com
    GIT_COMMITTER_NAME=Demo GIT_COMMITTER_EMAIL=demo@example.com
    GIT_AUTHOR_DATE=2024-06-03T09:00:00Z GIT_COMMITTER_DATE=2024-06-03T09:00:00Z
    git -C "$repo")
  "${git[@]}" init -q
  "${git[@]}" add Cargo.toml src
  "${git[@]}" -c commit.gpgsign=false commit -q -m "Parse and render notes"
  write_script "$demo/bin/git-files-json" << 'EOF'
#!/usr/bin/env bash
GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null git -C "$1" ls-files | python3 -c '
import json, sys
root = sys.argv[1]
docs = []
for name in sys.stdin.read().split():
    with open(f"{root}/{name}", encoding="utf-8") as f:
        docs.append({"path": name, "contents": f.read()})
print(json.dumps(docs))
' "$1"
EOF
}

# Adds what a tape needs on top of the shared demo setup.
fixtures() {
  local name="$1"
  case "$name" in
    roles--code)
      mkdir -p "$conf/roles"
      cat > "$conf/roles/code.md" << 'EOF'
---
name: code
---
You are a senior software engineer. Answer with code only, in one fenced block.
EOF
      ;;
    agents--sql | agents--conversation-starters)
      write_sql_agent
      ;;
    rag--*)
      write_rag_docs "$demo/work"
      ;;
    # The tape runs this hidden in the filmed shell, so the runs store the
    # launcher's pinned env and not yours. --run-cwd keeps the stored cwd
    # under the demo HOME; getcwd would give the /private/tmp path on macOS.
    runs--*)
      write_script "$demo/bin/seed-runs" << EOF
#!/usr/bin/env bash
set -e
submit() {
    coyote-demo --run --run-cwd '$demo/work' "\$@"
}
coyote-demo --run-group-add reviews --run-parallel 2
coyote-demo --run-group-add nightly --run-parallel 1
submit --run-group reviews --run-label parser "Review the parser changes"
submit --run-group reviews --run-label renderer "Review the table renderer"
coyote-demo --run-wait --run-group reviews
submit --run-group nightly --run-label triage "Triage the open issues"
submit --run-group nightly --run-label changelog "Draft the release notes"
submit --run-group nightly --run-label deps "Check the dependency updates"
EOF
      ;;
  esac
  case "$name" in
    rag--git-loader)
      command -v git > /dev/null || die "git is not on PATH"
      mkdir "$demo/work/notes-app"
      mv "$demo/work/Cargo.toml" "$demo/work/src" "$demo/work/notes-app/"
      write_git_repo "$demo/work/notes-app"
      ;;
    rag--coyote-rag)
      write_wiki_docs "$demo/work"
      ln -s coyote-demo "$demo/bin/coyote"
      ;;
    macros--macros)
      command -v git > /dev/null || die "git is not on PATH"
      write_git_repo "$demo/work"
      sed -i.orig 's/"  \* {text}\\n"/"  - {text}\\n"/' "$demo/work/src/render.rs"
      if cmp -s "$demo/work/src/render.rs" "$demo/work/src/render.rs.orig"; then
        die "the macros fixture edit no longer matches src/render.rs"
      fi
      rm "$demo/work/src/render.rs.orig"
      mkdir -p "$conf/macros"
      cat > "$conf/macros/generate-commit-message.yaml" << 'EOF'
description: Generate a git commit message from the current diff
steps:
  - .file `git diff` -- generate git commit message
EOF
      ;;
    mcp--set-mcp-servers)
      cat > "$conf/mcp.json" << EOF
{
  "mcpServers": {
    "notes": {"type": "stdio", "command": "python3", "args": ["$here/notes_mcp.py"]}
  }
}
EOF
      ;;
    tools--prompt-modal)
      command -v jq > /dev/null || die "jq is not on PATH"
      ;;
    *) ;;
  esac
}

# Prints a PATH of the demo bin dir, then the dirs the named tools are in on
# this PATH, then the system dirs.
pinned_path() {
  local system="/usr/bin:/bin:/usr/sbin:/sbin" path="$demo/bin" tool dir
  for tool in "$@"; do
    dir="$(command -v "$tool")" || continue
    dir="$(dirname "$dir")"
    [[ ":$path:$system:" == *":$dir:"* ]] || path="$path:$dir"
  done
  printf '%s\n' "$path:$system"
}

# The tapes start Coyote through this wrapper, so the environment it sets
# never shows on screen. env -i drops everything else, keys and EDITOR and
# SHELL included, and PATH holds only the demo bin dir, the dirs of git,
# sqlite3, python3 and jq, and the system dirs. alt_keys.py stands between the
# recorder and Coyote because vhs cannot send Alt chords on macOS (a tape
# sends Ctrl+] and then the key for Alt+<key>), and it copies all of
# Coyote's output into screen.log. The wrapper's own stderr, where
# alt_keys.py reports its errors, is copied there too, so the leak scan
# also sees whatever it prints.
write_launcher() {
  local path
  path="$(pinned_path git sqlite3 python3 jq)"
  mkdir -p "$demo/bin"
  write_script "$demo/bin/coyote-demo" << EOF
#!/usr/bin/env bash
cd '$demo/work' || exit 1
exec 2> >(tee -a '$demo/.demo/screen.log' >&2)
exec env -i \\
  PATH='$path' \\
  HOME='$demo' \\
  TERM=xterm-256color \\
  LANG=en_US.UTF-8 \\
  LC_ALL=en_US.UTF-8 \\
  TZ=UTC \\
  SHELL=/bin/bash \\
  EDITOR=vi \\
  VISUAL=vi \\
  COYOTE_CONFIG_DIR='$conf' \\
  COYOTE_CACHE_DIR='$demo/.cache/coyote' \\
  python3 '$here/alt_keys.py' --log '$demo/.demo/screen.log' '$binary' "\$@"
EOF
}

record() {
  local name="$1" meta="$demo/.demo" held="" peer_failed="" leftover=""
  mkdir -m 700 "$demo" || die "could not create $demo for $name"
  [[ -O "$demo" && ! -L "$demo" ]] || die "$demo is not a directory of yours"
  current="$name"
  daemon_killed=""
  rnsd_killed=""
  tape_pids=""
  peer_args=""
  mkdir -p "$conf" "$demo/.cache/coyote" "$demo/work" "$meta" "$stage/$name"
  write_demo_tools "$conf"
  write_demo_agents "$conf"
  write_demo_project "$demo/work"
  write_launcher
  start_mock "$meta" "$here/scenarios/$name.json" "$name"
  write_config "$conf" "$(cat "$meta/port")" "$here/scenarios/$name.json"
  if [[ $name == mesh--* ]]; then
    start_rnsd "$name"
    mkdir -p "$meta/peer"
    printf '{"replies": []}\n' > "$meta/peer/scenario.json"
    start_mock "$meta/peer" "$meta/peer/scenario.json" "the peer of $name"
    write_mesh_config "$conf" "$(cat "$meta/peer/port")" "$here/scenarios/$name.json"
  fi
  fixtures "$name"
  cat "$here/settings.tape" "$here/tapes/$name.tape" > "$meta/run.tape"
  # The filmed shell gets only what vhs, ttyd and ffmpeg need and a HOME
  # whose rc files are empty, so nothing from your shell setup or
  # environment can show in a gif.
  mkdir -p "$meta/home"
  touch "$meta/home/.bashrc" "$meta/home/.bash_profile" "$meta/home/.profile"
  [[ $name != mesh--* ]] || start_peer "$name"
  echo "record.sh: recording $name"
  (cd "$stage/$name" && env -i PATH="$(pinned_path vhs ttyd ffmpeg)" TERM=xterm-256color \
    LANG=en_US.UTF-8 HOME="$meta/home" vhs -q "$meta/run.tape") \
    || die "vhs failed on $name (mock log: $run/$name/.demo/mock.log${peer_pid:+, peer errors: $run/$name/.demo/peer.err})"
  stop_daemon || held=1
  stop_peer || peer_failed=1
  stop_mocks
  stop_rnsd
  leftover="$(tape_leftovers)"
  mv "$demo" "$run/$name"
  current=""
  if [[ -n "$daemon_killed" ]]; then
    die "the runs daemon of $name ignored SIGTERM and was killed"
  fi
  [[ -z "$held" ]] \
    || die "a process of $name still held its runs dir open after the daemon stopped: ${held_by:-unknown}"
  [[ -z "$rnsd_killed" ]] || die "the rnsd of $name ignored SIGTERM and was killed"
  [[ -z "$leftover" ]] || die "processes of $name outlived it: ${leftover//$'\n'/; }"
  if [[ $name == mesh--* ]]; then
    [[ -z "$peer_failed" ]] \
      || die "the mesh peer of $name failed: $(cat "$run/$name/.demo/peer.err")"
    grep -qx sent "$run/$name/.demo/peer.status" \
      || die "the mesh peer of $name never sent its message (see $run/$name/.demo/peer.log)"
    check_mock_log "the peer of $name" "$run/$name/.demo/peer"
  fi
  check_mock_log "$name" "$run/$name/.demo"
  compgen -G "$stage/$name/*.gif" > /dev/null || compgen -G "$stage/$name/*.png" > /dev/null \
    || die "tape $name made no gif or png"
}

check_mock_log() {
  local name="$1" dir="$2" log="$2/mock.log"
  [[ -f "$log" ]] || die "$name left no mock log to check"
  if [[ -e "$dir/mock.killed" ]]; then
    die "the mock model for $name ignored SIGTERM and was killed, so $log is incomplete"
  fi
  if ! grep -q '^done$' "$log"; then
    die "the mock log for $name has no closing done line (see $log)"
  fi
  if grep -q '^reply <FALLBACK>' "$log"; then
    die "no scripted reply fit a request in $name (see $log)"
  fi
  if grep -q '^unused ' "$log"; then
    die "$name left scripted replies unused (see $log)"
  fi
}

optimise() {
  local gif
  for gif in "$stage"/*/*.gif; do
    [[ -e "$gif" ]] || continue
    gifsicle -O3 --lossy=30 --colors 128 -b "$gif"
    if [[ $(wc -c < "$gif") -gt $max_gif_bytes ]]; then
      die "$(basename "$gif") is over 3 MB after optimising"
    fi
  done
}

check_leaks() {
  local name dump found=0 leaks log squashed
  for name in "${names[@]}"; do
    compgen -G "$stage/$name/*.txt" > /dev/null || die "tape $name wrote no text dump to check"
    log="$run/$name/.demo/screen.log"
    [[ -s "$log" ]] || die "tape $name left no screen log to check"
    screen_text "$log" > "$run/$name/.demo/screen.txt"
    for dump in "$stage/$name"/*.txt "$run/$name/.demo/screen.txt"; do
      squashed="$run/$name/.demo/$(basename "$dump").squashed"
      LC_ALL=C tr -d '[:space:]' < "$dump" > "$squashed"
      leaks="$(dump_leaks "$dump" "$squashed")"
      if [[ -n "$leaks" ]]; then
        echo "record.sh: $name/$(basename "$dump") shows: ${leaks//$'\n'/, }" >&2
        found=1
      fi
    done
  done
  [[ $found -eq 0 ]] || die "refusing to copy into the wiki"
}

for name in "${names[@]}"; do
  record "$name"
done
for pid in ${daemon_pids[@]+"${daemon_pids[@]}"}; do
  if kill -0 "$pid" 2> /dev/null; then
    die "the demo runs daemon (pid $pid) is still running"
  fi
done

check_leaks
optimise

for name in "${names[@]}"; do
  if [[ $name == *--repl ]]; then
    target="images/${name%%--*}"
    prefix=""
  elif [[ $name == *--* ]]; then
    target="images/${name%%--*}"
    prefix="tui-"
  else
    target="images/tui"
    prefix=""
  fi
  mkdir -p "$wiki/$target"
  for media in "$stage/$name"/*.gif "$stage/$name"/*.png; do
    [[ -e "$media" ]] || continue
    file="$target/$prefix$(basename "$media")"
    cp "$media" "$wiki/$file"
    printf 'record.sh: wrote %s (%s KB)\n' "$file" "$(($(wc -c < "$media") / 1024))"
  done
done
