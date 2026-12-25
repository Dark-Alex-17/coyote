# shellcheck shell=bash
# Leak checks for the text a recording leaves behind. record.sh sources this
# file and calls dump_leaks on each text dump before anything reaches the wiki;
# tests/tui_docs_media.rs sources it to feed the checks planted dumps.
#
# The caller sets $here (scripts/record-demos, for the tape names), $demo (the
# demo HOME) and $run (the run dir) before calling dump_leaks.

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
# is anchored on.
dump_leaks() {
  local dump="$1" squashed="$2" user host secret tape hits=()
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
  if message_ids_dropped "$dump" | grep -oE '[A-Za-z0-9_-]{32,}' | grep -vE '^[-_]+$' > /dev/null; then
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

# True when dump $1 shows $3 as is or squashed dump $2 shows it with all
# whitespace removed.
shows() {
  grep -qF -e "$3" "$1" || grep -qF -e "${3//[[:space:]]/}" "$2"
}

# Like shows, but ignores case, and in dump $1 matches $3 only as a whole word.
shows_name() {
  grep -qiwF -e "$3" "$1" || grep -qiF -e "$3" "$2"
}
