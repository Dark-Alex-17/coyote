# shellcheck shell=bash
# Leak checks for the text a recording leaves behind. record.sh sources this
# file and calls dump_leaks on each text dump before anything reaches the wiki;
# tests/tui_docs_media.rs sources it to feed the checks planted dumps.
#
# The caller sets $here (scripts/record-demos, for the tape names), $demo (the
# demo HOME) and $run (the run dir) before calling dump_leaks, and may pass it
# a file of allowed ids printed by harvest_ids for the tape's own HOME.

# The text mock_llm.py answers with when no scripted reply fits.
fallback_text="mock llm: no reply scripted"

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

# Prints, one per line, the ids and digests a demo run made for itself under
# the demo HOME $1: every whole 32 or 64 char lowercase hex token in the names
# and contents of the mesh state files, and the sha256 of every file the
# scenario wrote under work. The mesh screens show these values in full, and
# they are fresh each run. Key and lock files are never read: identity.key is
# a raw private key.
harvest_ids() {
  python3 - "$1" << 'EOF'
import hashlib, os, re, sys
state = sys.argv[1]
hex_token = re.compile(rb"(?<![0-9A-Za-z])(?:[0-9a-f]{64}|[0-9a-f]{32})(?![0-9A-Za-z])")
found = set()

def files(top):
    for root, _, names in os.walk(top):
        for name in names:
            path = os.path.join(root, name)
            if os.path.isfile(path) and not os.path.islink(path):
                yield path

for mesh in (".cache/coyote/mesh", ".config/coyote/mesh",
             ".demo/peer/cache/mesh", ".demo/peer/config/mesh"):
    top = os.path.join(state, mesh)
    for path in files(top):
        if path.endswith((".key", ".lock")):
            continue
        found.update(hex_token.findall(os.path.relpath(path, top).encode()))
        with open(path, "rb") as f:
            found.update(hex_token.findall(f.read()))
for work in ("work", ".demo/peer/work"):
    for path in files(os.path.join(state, work)):
        with open(path, "rb") as f:
            found.add(hashlib.sha256(f.read()).hexdigest().encode())
for token in sorted(found):
    sys.stdout.write(token.decode() + "\n")
EOF
}

# Prints the key-shaped runs in dump $1 that are not part of a value in the
# allowed file $2. A digest that wrapped shows as pieces, so a piece passes
# when it is part of an allowed value; every run here is at least 32 chars,
# and a shorter piece is never key-shaped in the first place.
unlisted_key_runs() {
  local token
  while IFS= read -r token; do
    grep -qF -e "$token" "$2" || printf '%s\n' "$token"
  done < <(grep -oE '[A-Za-z0-9_-]{32,}' "$1" | grep -vE '^[-_]+$')
}

# Tapes whose names are ordinary words the screen shows anyway.
plain_word_tapes=" help hero todo palette sessions diagrams multiline "

# Words the fixtures put on screen on purpose that could also be a login or
# host name: the model name, the shop customers and their cities, the git
# author, the pager's root thread and the test tools. A user or host with one
# of these names would fail every tape that shows it, so that check is skipped
# with a warning instead.
fixture_words=" demo coyote root test ada park ben okafor chloe martin dev rao eva lind lisbon leeds lyon pune malmo "

# True, with a warning on stderr that the $1 check is skipped, when $2 is one
# of the fixture words, ignoring case. The warning keeps a weaker scan from
# passing unnoticed.
skip_fixture_word() {
  local lower
  lower="$(printf '%s' "$2" | tr '[:upper:]' '[:lower:]')"
  [[ -n $lower && $fixture_words == *" $lower "* ]] || return 1
  echo "leak_scan: not checking for $1 $2: the fixtures show it" >&2
}

# Prints what the text in $1 leaks, one finding per line. $2 is the same text
# with all whitespace removed, so a path that wrapped or was redrawn in pieces
# is still found. The sk- and key-shape tests read only $1: squashing joins
# words into long runs that would look like keys and drops the boundary sk-
# is anchored on. The optional $3 is a file of allowed ids from harvest_ids,
# which the key-shape test lets through.
dump_leaks() {
  local dump="$1" squashed="$2" allowed="${3:-}" user host secret tape hits=()
  user="${USER:-$(id -un 2> /dev/null || true)}"
  host="$(hostname -s 2> /dev/null || true)"
  shows "$dump" "$squashed" '/Users/' && hits+=("/Users/")
  shows "$dump" "$squashed" '/home/' && hits+=("/home/")
  shows "$dump" "$squashed" 'coyote-demo.' && hits+=("the run dir name")
  shows "$dump" "$squashed" "${run:?}" && hits+=("the run dir")
  shows "$dump" "$squashed" '/private/tmp' && hits+=("/private/tmp")
  shows "$dump" "$squashed" '/tmp/coyote' && hits+=("/tmp/coyote")
  if [[ ${#HOME} -ge 5 && $HOME != "${demo:?}" ]]; then
    shows "$dump" "$squashed" "$HOME" && hits+=("your \$HOME")
  fi
  for tape in "${here:?}"/tapes/*.tape; do
    tape="$(basename "$tape" .tape)"
    [[ $plain_word_tapes == *" $tape "* ]] && continue
    shows "$dump" "$squashed" "$tape" && hits+=("the tape name $tape")
  done
  grep -qE '(^|[^A-Za-z0-9])sk-' "$dump" && hits+=("sk-")
  shows "$dump" "$squashed" 'api_key' && hits+=("api_key")
  shows "$dump" "$squashed" "$fallback_text" && hits+=("the mock model's fallback reply")
  if [[ ${#user} -ge 3 ]] && ! skip_fixture_word "user name" "$user"; then
    shows_name "$dump" "$squashed" "$user" && hits+=("user name")
  fi
  if [[ ${#host} -ge 3 ]] && ! skip_fixture_word "host name" "$host"; then
    shows_name "$dump" "$squashed" "$host" && hits+=("host name")
  fi
  while IFS= read -r secret; do
    shows "$dump" "$squashed" "$secret" && hits+=("a secret from the environment")
  done < <(secret_values)
  # No -q on the second grep: it would exit at the first hit and the first
  # grep would die of SIGPIPE, which pipefail turns into a miss.
  if [[ -s $allowed ]]; then
    if [[ -n $(unlisted_key_runs "$dump" "$allowed") ]]; then
      hits+=("a long key-like string")
    fi
  elif grep -oE '[A-Za-z0-9_-]{32,}' "$dump" | grep -vE '^[-_]+$' > /dev/null; then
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
