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
# <wiki dir>/images/<area>/tui-<file>; every other tape writes to
# <wiki dir>/images/tui/<file>. <file> is whatever the tape names in its
# Output and Screenshot lines.
#
# Needs vhs, ttyd, ffmpeg, gifsicle and python3 on PATH, and the release binary
# from `cargo build --release`. The agents--sql and agents--conversation-starters
# tapes also need sqlite3, and the rag--git-loader and macros--macros tapes
# need git.
#
# Each tape runs against a scripted model (mock_llm.py replaying
# scenarios/<tape>.json) with HOME set to a fresh /tmp/demo, the config dir at
# /tmp/demo/.config/coyote, the cache at /tmp/demo/.cache/coyote and the
# working dir at /tmp/demo/work, so no mktemp suffix or tape name shows up in
# the paths on screen; fixtures() adds the agents, roles and documents a tape
# needs. Coyote starts under env -i with only PATH, HOME, TERM, LANG, LC_ALL,
# TZ, SHELL, EDITOR, VISUAL, COYOTE_CONFIG_DIR and COYOTE_CACHE_DIR, all set
# here, so no key or setting of yours reaches it or its tools. That PATH is
# /tmp/demo/bin, then the dirs your PATH has git, sqlite3 and python3 in,
# then /usr/bin:/bin:/usr/sbin:/sbin.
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
# had to be killed or its log lacks the closing done line. Every tape must
# write a text dump with an Output <name>.txt line. Before anything is copied
# into the wiki, two things are scanned for leaks: those dumps and
# screen.log, every byte Coyote drew during the tape with the escape
# sequences taken out. screen.log covers only what Coyote draws, not the
# shell, so shell content must stay inside Hide; rag--coyote-rag films the
# shell, and its shell part shows only the pinned PS1='> ' and the typed
# command. Each is checked as is and again with all whitespace removed, so a
# path that wrapped or was redrawn in pieces is still found. The run stops if
# one shows a home path, your $HOME, your user or host name, the run dir, the
# name of any tape but the few named after plain words, api_key, the mock
# model's fallback reply, the value of a key, token or password variable from
# your environment (values under 8 chars are skipped), or (in the as-is text
# only) sk- or something shaped like a key. User and host
# names match as whole words in the as-is text and anywhere in the squashed
# text, ignoring case. The tapes
# with copy in their name run `.copy`, which writes to the system clipboard;
# on macOS a text clipboard is restored afterwards.

# Only builtins run before the tool check below, so --help and argument
# errors work with nothing on PATH.
here="${BASH_SOURCE[0]%/*}"
[[ "$here" != "${BASH_SOURCE[0]}" ]] || here=.
here="$(cd "$here" && pwd)"
repo="$(cd "$here/../.." && pwd)"
binary="$repo/target/release/coyote"
wiki="${COYOTE_WIKI_DIR:-$repo/../coyote.wiki}"
max_gif_bytes=$((3 * 1024 * 1024))
fallback_text="mock llm: no reply scripted"

usage() {
  echo "Usage: $0 [--wiki <wiki dir>] [tape names...]"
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
done

demo=/tmp/demo
conf="$demo/.config/coyote"
lock="${TMPDIR:-/tmp}"
lock="${lock%/}/coyote-record-demos.$(id -u).lock"
mkdir -m 700 "$lock" 2> /dev/null \
  || die "another recording is running; if none is, remove $lock and run again"

run=""
current=""
mock_pid=""
mock_killed=""
saved_clipboard=""

# A mock that needs SIGKILL never logs its unused replies, so mock_killed
# makes check_mock_log refuse the log instead of passing it.
stop_mock() {
  local _
  if [[ -n "$mock_pid" ]]; then
    kill "$mock_pid" 2> /dev/null || true
    for _ in $(seq 30); do
      kill -0 "$mock_pid" 2> /dev/null || break
      sleep 0.1
    done
    if kill -9 "$mock_pid" 2> /dev/null; then
      mock_killed=1
    fi
    wait "$mock_pid" 2> /dev/null || true
    mock_pid=""
  fi
}

# Runs on every exit, so no step may stop it before the lock is removed.
cleanup() {
  local rc=$?
  set +e
  stop_mock
  if [[ -n "$saved_clipboard" ]]; then
    pbcopy < "$saved_clipboard"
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
  local dir="$1" name="$2"
  mock_killed=""
  python3 "$here/mock_llm.py" \
    --scenario "$here/scenarios/$name.json" \
    --port-file "$dir/port" \
    --log "$dir/mock.log" &
  mock_pid=$!
  for _ in $(seq 100); do
    [[ -s "$dir/port" ]] && return 0
    kill -0 "$mock_pid" 2> /dev/null || die "the mock model for $name exited"
    sleep 0.1
  done
  die "the mock model for $name never reported its port"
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
    *) ;;
  esac
}

# The tapes start Coyote through this wrapper, so the environment it sets
# never shows on screen. env -i drops everything else, keys and EDITOR and
# SHELL included, and PATH holds only the demo bin dir, the dirs of git,
# sqlite3 and python3, and the system dirs. alt_keys.py stands between the
# recorder and Coyote because vhs cannot send Alt chords on macOS (a tape
# sends Ctrl+] and then the key for Alt+<key>), and it copies all of
# Coyote's output into screen.log.
write_launcher() {
  local system="/usr/bin:/bin:/usr/sbin:/sbin" path="$demo/bin" tool dir
  for tool in git sqlite3 python3; do
    dir="$(command -v "$tool")" || continue
    dir="$(dirname "$dir")"
    [[ ":$path:$system:" == *":$dir:"* ]] || path="$path:$dir"
  done
  mkdir -p "$demo/bin"
  write_script "$demo/bin/coyote-demo" << EOF
#!/usr/bin/env bash
cd '$demo/work' || exit 1
exec env -i \\
  PATH='$path:$system' \\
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
  local name="$1" meta="$demo/.demo"
  mkdir -m 700 "$demo" || die "could not create $demo for $name"
  [[ -O "$demo" && ! -L "$demo" ]] || die "$demo is not a directory of yours"
  current="$name"
  mkdir -p "$conf" "$demo/.cache/coyote" "$demo/work" "$meta" "$stage/$name"
  write_demo_tools "$conf"
  write_demo_agents "$conf"
  write_demo_project "$demo/work"
  write_launcher
  start_mock "$meta" "$name"
  write_config "$conf" "$(cat "$meta/port")" "$here/scenarios/$name.json"
  fixtures "$name"
  cat "$here/settings.tape" "$here/tapes/$name.tape" > "$meta/run.tape"
  echo "record.sh: recording $name"
  (cd "$stage/$name" && PATH="$demo/bin:$PATH" vhs -q "$meta/run.tape") \
    || die "vhs failed on $name (mock log: $run/$name/.demo/mock.log)"
  stop_mock
  mv "$demo" "$run/$name"
  current=""
  check_mock_log "$name"
  compgen -G "$stage/$name/*.gif" > /dev/null || compgen -G "$stage/$name/*.png" > /dev/null \
    || die "tape $name made no gif or png"
}

check_mock_log() {
  local name="$1" log="$run/$1/.demo/mock.log"
  [[ -f "$log" ]] || die "$name left no mock log to check"
  if [[ -n "$mock_killed" ]]; then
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

# Values of the keys, tokens and passwords in this shell's environment, so a
# dump that shows one of them fails the run. Short values are skipped because
# they would match ordinary text.
secret_values() {
  local var
  while IFS= read -r var; do
    [[ ${#var} -ge 8 ]] && printf '%s\n' "$var"
  done < <(env | grep -E '^[A-Za-z0-9_]*(API_KEY|TOKEN|SECRET|_KEY|PASSWORD|PASSWD|CREDENTIAL)[A-Za-z0-9_]*=' \
    | cut -d= -f2-)
}

# Prints the text of the raw terminal output in $1. Cursor moves become line
# breaks so text from different places on screen is not run together, and
# colour changes are dropped so a word drawn in two colours stays whole.
screen_text() {
  python3 - "$1" << 'EOF'
import re, sys
data = open(sys.argv[1], "rb").read().decode("utf-8", "replace")
data = re.sub(r"\x1b\[[0-9;?]*m", "", data)
data = re.sub(r"\x1b\[[0-9;?]*[ -/]*[@-~]", "\n", data)
data = re.sub(r"\x1b\][^\x07\x1b]*(\x07|\x1b\\)?", "", data)
data = re.sub(r"\x1b[()][0-9A-Za-z]|\x1b.", "", data)
sys.stdout.write(data)
EOF
}

# Tapes whose names are ordinary words the screen shows anyway.
plain_word_tapes=" help hero todo palette sessions diagrams multiline "

# Prints what the text in $1 leaks, one finding per line. $2 is the same text
# with all whitespace removed, so a path that wrapped or was redrawn in pieces
# is still found. The sk- and key-shape tests read only $1: squashing joins
# words into long runs that would look like keys and drops the boundary sk-
# is anchored on.
dump_leaks() {
  local dump="$1" squashed="$2" user host secret tape hits=()
  user="${USER:-$(id -un)}"
  host="$(hostname -s)"
  shows "$dump" "$squashed" '/Users/' && hits+=("/Users/")
  shows "$dump" "$squashed" '/home/' && hits+=("/home/")
  shows "$dump" "$squashed" 'coyote-demo.' && hits+=("the run dir name")
  shows "$dump" "$squashed" "$run" && hits+=("the run dir")
  shows "$dump" "$squashed" '/private/tmp' && hits+=("/private/tmp")
  shows "$dump" "$squashed" '/tmp/coyote' && hits+=("/tmp/coyote")
  if [[ ${#HOME} -ge 5 && $HOME != "$demo" ]]; then
    shows "$dump" "$squashed" "$HOME" && hits+=("your \$HOME")
  fi
  for tape in "$here"/tapes/*.tape; do
    tape="$(basename "$tape" .tape)"
    [[ $plain_word_tapes == *" $tape "* ]] && continue
    shows "$dump" "$squashed" "$tape" && hits+=("the tape name $tape")
  done
  grep -qE '(^|[^A-Za-z0-9])sk-' "$dump" && hits+=("sk-")
  shows "$dump" "$squashed" 'api_key' && hits+=("api_key")
  shows "$dump" "$squashed" "$fallback_text" && hits+=("the mock model's fallback reply")
  [[ ${#user} -ge 3 ]] && shows_name "$dump" "$squashed" "$user" && hits+=("user name")
  [[ ${#host} -ge 3 ]] && shows_name "$dump" "$squashed" "$host" && hits+=("host name")
  while IFS= read -r secret; do
    shows "$dump" "$squashed" "$secret" && hits+=("a secret from the environment")
  done < <(secret_values)
  # No -q on the second grep: it would exit at the first hit and the first
  # grep would die of SIGPIPE, which pipefail turns into a miss.
  if grep -oE '[A-Za-z0-9_-]{32,}' "$dump" | grep -vE '^[-_]+$' > /dev/null; then
    hits+=("a long key-like string")
  fi
  [[ ${#hits[@]} -eq 0 ]] || printf '%s\n' "${hits[@]}"
}

# True when dump $1 shows $3 as is or squashed dump $2 shows it with all
# whitespace removed.
shows() {
  grep -qF -e "$3" "$1" || grep -qF -e "${3//[[:space:]]/}" "$2"
}

# Like shows, but ignores case, and in dump $1 matches $3 only as a whole word.
shows_name() {
  grep -qiwF -e "$3" "$1" || grep -qiF -e "$3" "$2"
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

check_leaks
optimise

for name in "${names[@]}"; do
  if [[ $name == *--* ]]; then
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
