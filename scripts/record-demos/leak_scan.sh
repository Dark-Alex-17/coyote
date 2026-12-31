# shellcheck shell=bash
# Leak checks for the text a recording leaves behind. record.sh sources this
# file and calls dump_leaks on each text dump, after demo_names_dropped,
# before anything reaches the wiki; tests/tui_docs_media.rs sources it to
# feed the checks planted dumps.
#
# The caller sets $here (scripts/record-demos, for the tape names), $demo (the
# demo HOME) and $run (the run dir) before calling dump_leaks, and may pass it
# a file of allowed ids printed by harvest_ids and demo_box_names for the
# tape's own HOME. It sets $demo_ids and $demo_real before calling
# demo_names_dropped.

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
# A move to the row the last move went to becomes a space instead: the TUI
# steps over the blank cells between words that way, and its lines would
# otherwise lose the text the mesh id allowances below are anchored on.
screen_text() {
  python3 - "$1" << 'EOF'
import re, sys
data = open(sys.argv[1], "rb").read().decode("utf-8", "replace")
data = re.sub(r"\x1b\[[0-9;?]*m", "", data)
row = None
def moved(match):
    global row
    last, place = row, re.fullmatch(r"\x1b\[(\d+);\d+H", match.group(0))
    row = place and place.group(1)
    return " " if row and row == last else "\n"
data = re.sub(r"\x1b\[[0-9;?]*[ -/]*[@-~]", moved, data)
data = re.sub(r"\x1b\][^\x07\x1b]*(\x07|\x1b\\)?", "", data)
data = re.sub(r"\x1b[()][0-9A-Za-z]|\x1b.", "", data)
sys.stdout.write(data)
EOF
}

# Prints, one per line, the ids and digests a demo run made for itself under
# the demo HOME $1, which the mesh screens show in full and which are fresh
# each run. From the peer and instance tables and the inbox, outbox and access
# stores it takes only the message, request, thread, instance, destination and
# identity ids, never a public key or name hash; from the work dirs, the sha256
# of every file the scenario wrote. Only the stores named here are opened, so
# trust.yaml, shares.yaml, lock files and identity.key, a raw private key, are
# never read.
harvest_ids() {
  python3 - "$1" << 'EOF'
import hashlib, json, os, re, sys
state = sys.argv[1]
hex_id = re.compile(r"(?:[0-9a-f]{32}|[0-9a-f]{64})\Z")
inst = r"([0-9a-f]{32})"
per_instance = re.compile(r"(?:(?:inbound|pending|grants)-%s\.jsonl|sent-threads-%s\.json)\Z" % (inst, inst))
yaml_id = re.compile(r"^(?:identity|destination|thread):[ \t]*['\"]?([0-9a-f]{32}|[0-9a-f]{64})['\"]?[ \t]*$", re.M)
id_keys = {
    "id", "message_id", "in_reply_to", "thread", "session_thread", "sent", "received",
    "peer", "peer_destination", "peer_identity", "source_destination", "source_identity",
    "destination", "identity", "destination_hash", "identity_hash",
}
found = set()

def take(value):
    for item in value if isinstance(value, list) else [value]:
        if isinstance(item, str) and hex_id.match(item):
            found.add(item)

# A message's fields are whatever the peer sent, so they are not searched.
def walk(node):
    if isinstance(node, dict):
        for key, value in node.items():
            if key in id_keys:
                take(value)
            if key != "fields":
                walk(value)
    elif isinstance(node, list):
        for item in node:
            walk(item)

def read(path):
    if ".key" in os.path.basename(path) or path.endswith(".lock"):
        return None
    if not os.path.isfile(path) or os.path.islink(path):
        return None
    with open(path, encoding="utf-8", errors="replace") as f:
        return f.read()

def take_json(path, lines=False):
    text = read(path)
    if text is None:
        return
    docs = text.splitlines() if lines else [text]
    for doc in docs:
        try:
            node = json.loads(doc)
        except ValueError:
            continue
        walk(node)
        if os.path.basename(path) == "instances.json" and isinstance(node, dict):
            take(list(node.get("instances") or {}))

def files(top):
    for root, _, names in os.walk(top):
        for name in names:
            path = os.path.join(root, name)
            if os.path.isfile(path) and not os.path.islink(path):
                yield path

for mesh in (".cache/coyote/mesh", ".config/coyote/mesh",
             ".demo/peer/cache/mesh", ".demo/peer/config/mesh"):
    top = os.path.join(state, mesh)
    take_json(os.path.join(top, "peers.json"))
    take_json(os.path.join(top, "instances.json"))
    take_json(os.path.join(top, "knocks.jsonl"), lines=True)
    names = sorted(os.listdir(top)) if os.path.isdir(top) else []
    for name in names:
        match = per_instance.match(name)
        if match:
            take([group for group in match.groups() if group])
            take_json(os.path.join(top, name), lines=name.endswith(".jsonl"))
    sessions = os.path.join(top, "envoy-sessions")
    names = sorted(os.listdir(sessions)) if os.path.isdir(sessions) else []
    for name in names:
        store = os.path.join(sessions, name)
        if not re.fullmatch(inst, name) or not os.path.isdir(store):
            continue
        take(name)
        take_json(os.path.join(store, "index.json"))
        for record in sorted(os.listdir(store)):
            if record.endswith(".yaml"):
                text = read(os.path.join(store, record))
                if text is not None:
                    found.update(yaml_id.findall(text))
for work in ("work", ".demo/peer/work"):
    for path in files(os.path.join(state, work)):
        with open(path, "rb") as f:
            found.add(hashlib.sha256(f.read()).hexdigest())
for token in sorted(found):
    sys.stdout.write(token + "\n")
EOF
}

# Prints the worker box names the sbx wrapper of the tape kept in $1 logged
# creating, one per line. A box name is a hash of the worker's session, fresh
# each run.
demo_box_names() {
  local log="$1/.demo/boxes"
  [[ -f "$log" ]] || return 0
  { LC_ALL=C grep -aE '^coyote-work-[0-9a-f]+$' "$log" || true; } | sort -u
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

# Labels of mesh screens and keys the demos must not show. The second list is
# matched only as whole words: "Network" would otherwise trip on "Networks",
# and the key hints on longer words that end in the key letter.
hidden_mesh_labels=("Health check" "health check" "setup wizard" "Invites" "Invite someone"
  "Connect with a code" "Accept a reply code")
hidden_mesh_words=("Network" "S setup" "p public nodes")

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
# which the key-shape test lets through. Hidden mesh labels are looked for in
# $1 only, since squashing would glue them out of unrelated words.
dump_leaks() {
  local dump="$1" squashed="$2" allowed="${3:-}" user host secret tape label hits=()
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
  for label in "${hidden_mesh_labels[@]}"; do
    grep -qF -e "$label" "$dump" && hits+=("a hidden mesh entry: $label")
  done
  for label in "${hidden_mesh_words[@]}"; do
    grep -qwF -e "$label" "$dump" && hits+=("a hidden mesh entry: $label")
  done
  # No -q on the second grep: it would exit at the first hit and the first
  # grep would die of SIGPIPE, which pipefail turns into a miss.
  if [[ -s $allowed ]]; then
    if [[ -n $(unlisted_key_runs <(message_ids_dropped "$dump") "$allowed") ]]; then
      hits+=("a long key-like string")
    fi
  elif message_ids_dropped "$dump" | grep -oE '[A-Za-z0-9_-]{32,}' | grep -vE '^[-_]+$' > /dev/null; then
    hits+=("a long key-like string")
  fi
  [[ ${#hits[@]} -eq 0 ]] || printf '%s\n' "${hits[@]}"
}

# Prints the text in $1 without the escalated question ids the mesh tapes
# show, which are random message ids and not keys: 32 lower-case hex digits
# right after `.mesh envoy answer `, `.mesh envoy dismiss ` or the ` . id `
# of a `.mesh envoy questions` entry, and not followed by more of a key.
# The user IDs and session addresses the steering tapes show after `user ID `,
# `session address ` or `.mesh steering revoke user ` go the same way: they
# are the public hashes of the demo HOME's throwaway identity, made fresh for
# each tape. So does that user ID as the TUI offers it for completion, right
# before ` this node . `, and the steer handles steer_handles_dropped takes out.
message_ids_dropped() {
  sed -E \
    -e 's/(\.mesh envoy (answer|dismiss) | \. id |user ID |session address |\.mesh steering revoke user )[0-9a-f]{32}([^A-Za-z0-9_-]|$)/\1\3/g' \
    -e 's/(^|[^A-Za-z0-9_-])[0-9a-f]{32}( this node \. )/\1\2/g' \
    "$1" | steer_handles_dropped
}

# Prints stdin without the steer handles the steering tapes show the model
# passing to mesh__answer_steer: `steer:`, the sender's two hashes and the
# message id in unpadded base64url, 43 characters, joined by colons and not
# followed by more of a key. A handle is longer than a REPL row, so the text
# dump of the screen cuts it in two: the whole text is read in so a row break
# right after the start of a handle can be joined up first, and only a handle
# that is exact once joined is taken out.
steer_handles_dropped() {
  sed -E -e ':a' -e '$!N' -e '$!ba' \
    -e 's/((^|[^A-Za-z0-9_-])steer:[A-Za-z0-9_:-]*) *\n([A-Za-z0-9_:-])/\1\3/g' \
    -e 's/(^|[^A-Za-z0-9_-])steer:[0-9a-f]{32}:[0-9a-f]{32}:[A-Za-z0-9_-]{43}([^A-Za-z0-9_-]|$)/\1steer:\2/g'
}

# Prints the text in $1 without what the tape's own mesh minted, which names
# nothing outside the demo: each 32 hex digit id in $demo_ids (whitespace
# separated) is taken out, and the demo HOME as a resolved path, $demo_real
# (/private/tmp/demo on macOS, where /tmp is a link), reads as $demo.
demo_names_dropped() {
  local id script=()
  if [[ -n ${demo_real:-} && $demo_real != "${demo:?}" ]]; then
    script+=(-e "s|${demo_real}/|${demo}/|g")
  fi
  for id in ${demo_ids:-}; do
    [[ $id =~ ^[0-9a-f]{32}$ ]] && script+=(-e "s/$id//g")
  done
  if [[ ${#script[@]} -eq 0 ]]; then
    cat "$1"
  else
    sed "${script[@]}" "$1"
  fi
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
