#!/usr/bin/env bash
# finalize_gate.sh DIR [WRITER [FLOOR]]
#
# The checks a run owes before it reports done, in DIR: the detected fmt
# command, check (BUILD_CMD, else the detected check or build), lint, then the
# full test suite, each through the coder gates' run_gate (so under the
# build_lock prefix) and killed after TEST_TIMEOUT seconds (default 1800, 0
# for none). With FINALIZE_BUDGET_SECS set, the whole gate, the base suite
# wait and run included, fits in that many seconds: each step gets at most
# what is left, and one with nothing left is not started and counts as timed
# out. A red suite is compared with a base suite record so failures the
# base already had are accepted. With FLOOR (the commit the run started from)
# that is only the record at FLOOR, run there on demand when there is none.
# Without, it is the record for HEAD or the nearest commit on its
# first-parent chain (at most 50 back), used only when no merge commit and no
# commit older than the record lies between it and HEAD.
# A run at the base evaluates the base_env variable just before its command.
#
# fmt runs over the tree but never changes it: every file it rewrote gets
# its exact earlier bytes back. With FLOOR, a rewritten file that belongs to
# the change (the diff from FLOOR to the worktree, plus untracked files that
# are not ignored) is not formatted, and turns the fmt result red with its
# path; one outside the change is only noted. Without FLOOR the change cannot
# be measured, so any rewrite makes the fmt result unavailable.
# The exception is a tracked submodule that already held uncommitted or
# untracked work before fmt changed it: resetting it would destroy that work,
# so it is left as fmt left it and the fmt result is red whatever else holds.
#
# A step the build_lock wrapper could not run (gate_infra_failure) is run once
# more; still failing that way, its verdict is `infra_failure`, and with
# nothing else red the status is `infra_failure` too.
#
# A lint item that ran also says which program ran it: tool_path and
# tool_version (see lint_tool), both best effort and empty when unknown.
#
# Prints {status: green|red|unavailable|infra_failure, tree, items};
# `unavailable` means nothing new failed but the suite could not be shown
# green: there is no test command, or a red suite had no base to be compared
# with. Writes the finalize verification record for the worktree tree, with
# the floor it ran with, except when the status is `unavailable` or a step
# timed out or hit an infra failure: such a record would decide nothing.
set -uo pipefail

shared=$(cd "$(dirname "$0")" && pwd)
# shellcheck disable=SC1091
source "$shared/utils.sh"
# shellcheck disable=SC1091
source "$shared/../coder/scripts/gate_lib.sh"
set +e

if [[ $# -lt 1 || ! -d "$1" ]]; then
  echo "usage: finalize_gate.sh DIR [WRITER [FLOOR]]" >&2
  exit 2
fi
dir=$(cd "$1" && pwd -P)
writer=${2:-finalize_gate}
floor=${3:-}
deadline=${TEST_TIMEOUT:-1800}
if [[ ! "$deadline" =~ ^[0-9]+$ ]]; then
  echo "finalize_gate.sh: TEST_TIMEOUT must be a whole number of seconds, got \"$deadline\"" >&2
  exit 2
fi
deadline=$((10#$deadline))
budget=${FINALIZE_BUDGET_SECS:-0}
if [[ ! "$budget" =~ ^[0-9]+$ ]]; then
  echo "finalize_gate.sh: FINALIZE_BUDGET_SECS must be a whole number of seconds, got \"$budget\"" >&2
  exit 2
fi
budget_until=$(( $(date +%s) + 10#$budget ))
top=$(gate_tree_root "$dir") || {
  echo "finalize_gate.sh: $dir is not inside a git work tree" >&2
  exit 2
}

project_info=$(detect_project "$dir")
fmt_cmd=$(jq -r '.fmt // ""' <<<"$project_info")
if [[ -n "${BUILD_CMD:-}" ]]; then
  check_cmd=$BUILD_CMD
else
  check_cmd=$(jq -r '.check // .build // ""' <<<"$project_info")
fi
lint_cmd=$(jq -r '.lint // ""' <<<"$project_info")
test_cmd=$(gate_test_command_for_run "$(gate_test_command "$dir")")

# The verdicts that do not block and the note that marks an unclassified
# test, as verify_record.py judges stored records with them.
literals=$(python3 -B -c 'import json, sys; sys.path.insert(0, sys.argv[1]); import verify_record as r; print(json.dumps({"passing": r.PASSING, "unclassified": r.UNCLASSIFIED_NOTE}))' "$shared" 2>&1) || {
  echo "finalize_gate.sh: could not read the verdicts from verify_record.py: ${literals:0:300}" >&2
  exit 2
}
# One line, with any \r dropped: jq on Windows ends lines with CRLF, and a
# newline-joined list would carry a stray \r on every verdict but the last.
passing=$(jq -r '.passing | join(" ")' <<<"$literals" | tr -d '\r')
unclassified_note=$(jq -r '.unclassified' <<<"$literals" | tr -d '\r')

out_file=$(mktemp)
results_file=$(mktemp)
saved=$(mktemp -d)
trap 'rm -rf "$out_file" "$results_file" "$saved"' EXIT

# add_result appends one result: role $1, command $2, exit $3, duration $4,
# verdict $5, note $6, with the tail of the last command's output and the
# fields of JSON object $7 when one is given.
add_result() {
  local role=$1 cmd=$2 exit_code=$3 duration=$4 verdict=$5 tail_text='' extra=${7:-}
  [[ -n "$extra" ]] || extra='{}'
  if [[ "$verdict" != not_run && -s "$out_file" ]]; then
    tail_text=$(tail -c 2000 "$out_file")
  fi
  RESULT_NOTE=$6 RESULT_TAIL=$tail_text \
    jq -nc --arg role "$role" --arg cmd "$cmd" --argjson exit "$exit_code" --argjson duration "$duration" \
    --arg verdict "$verdict" --argjson extra "$extra" \
    '{role: $role, cmd: $cmd, exit: $exit, duration_s: $duration, verdict: $verdict, note: env.RESULT_NOTE, tail: env.RESULT_TAIL} + $extra' \
    >>"$results_file"
}

# lint_tool sets LINT_TOOL to {tool_path, tool_version} for lint command $1:
# the absolute path its first word after any VAR=value assignments resolves
# to in DIR, and the first line of `<that> --version`, capped at 200
# characters. The version is kept only when it exits 0 within 5 s; it runs in
# its own process group so a hung one is killed whole. A word that is no file
# on disk (a builtin, a shell keyword, nothing found) gets an empty path, and
# a program inside DIR or its work tree TOP gets an empty version, without
# running anything: a project script need not understand --version. Best
# effort: it never changes a verdict.
lint_tool() {
  local word='' bin bin_dir version='' ver_file pid ticks=0 rc=0
  local -a words=()
  read -r -a words <<<"$1"
  for word in ${words[@]+"${words[@]}"}; do
    [[ "$word" =~ ^[A-Za-z_][A-Za-z0-9_]*= ]] || break
  done
  bin=$(cd "$dir" && command -v "$word" 2>/dev/null) || bin=''
  if [[ "$bin" == */* ]] && bin_dir=$(cd "$dir" && cd "$(dirname "$bin")" 2>/dev/null && pwd -P); then
    bin=${bin_dir%/}/${bin##*/}
  else
    bin=''
  fi
  if [[ -n "$bin" && "$bin" != "$dir"/* && "$bin" != "$top"/* ]] && ver_file=$(mktemp); then
    set -m
    (cd "$dir" && exec "$bin" --version) >"$ver_file" 2>/dev/null </dev/null &
    pid=$!
    set +m
    while kill -0 "$pid" 2>/dev/null && (( ticks < 25 )); do
      sleep 0.2
      ticks=$((ticks + 1))
    done
    if kill -0 "$pid" 2>/dev/null; then
      kill -KILL -- "-$pid" 2>/dev/null || kill -KILL "$pid" 2>/dev/null
    fi
    wait "$pid" 2>/dev/null || rc=$?
    if (( rc == 0 )); then
      version=$(head -n 1 "$ver_file" | tr -d '\r')
      version=${version:0:200}
    fi
    rm -f "$ver_file"
  fi
  LINT_TOOL=$(jq -nc --arg path "$bin" --arg version "$version" '{tool_path: $path, tool_version: $version}')
}

# run_step runs command $1 and sets STEP_RC, STEP_SECS, STEP_TIMED_OUT and
# STEP_INFRA_LINE, and STEP_LIMIT_NOTE to why a timed-out step stopped.
run_step() {
  local t0=$SECONDS secs=$deadline left
  : >"$out_file"
  STEP_RC=0
  STEP_LIMIT_NOTE="killed after ${deadline} s (TEST_TIMEOUT)"
  if (( budget > 0 )); then
    left=$(budget_left)
    if (( left < 1 )); then
      STEP_RC=124
      STEP_SECS=0
      STEP_TIMED_OUT=1
      STEP_INFRA_LINE=''
      STEP_LIMIT_NOTE="not started: the gate's ${budget} s budget was spent"
      return
    fi
    if (( secs == 0 || left < secs )); then
      secs=$left
      STEP_LIMIT_NOTE="killed after ${secs} s, what was left of the gate's ${budget} s budget"
    fi
  fi
  run_gate_until_retrying "$dir" "$1" "$secs" "$out_file" || STEP_RC=$?
  STEP_SECS=$((SECONDS - t0))
  STEP_TIMED_OUT=$GATE_TIMED_OUT
  STEP_INFRA_LINE=$GATE_INFRA_LINE
  STEP_INFRA_NOTE="INFRA FAILURE: $GATE_INFRA_LINE; the gate wrapper could not run it"
}

# budget_left prints the seconds left of FINALIZE_BUDGET_SECS.
budget_left() {
  echo $(( budget_until - $(date +%s) ))
}

# dirty_paths prints the repository-relative paths git status lists, one per
# line.
dirty_paths() {
  git -C "$top" status --porcelain --no-renames --untracked-files=all -z 2>/dev/null |
    tr '\0' '\n' | cut -c4- | LC_ALL=C sort -u
}

# submodule_paths prints the paths of the tracked submodules (gitlinks), one
# per line.
submodule_paths() {
  git -C "$top" ls-files -s -z 2>/dev/null | tr '\0' '\n' | awk -F'\t' '$1 ~ /^160000 / { print $2 }'
}

# submodule_state prints what fmt could change in submodule $1: its HEAD, its
# status, and hashes of its diff from HEAD and of its untracked files.
submodule_state() {
  local sub="$top/$1"
  git -C "$sub" rev-parse HEAD 2>/dev/null
  git -C "$sub" status --porcelain --untracked-files=all 2>/dev/null
  git -C "$sub" diff --binary HEAD 2>/dev/null | git hash-object --stdin 2>/dev/null
  git -C "$sub" ls-files --others --exclude-standard 2>/dev/null | git -C "$sub" hash-object --stdin-paths 2>/dev/null
}

# change_paths prints the paths of the change measured from commit $1: what
# differs from it in the worktree, and untracked files that are not ignored.
change_paths() {
  {
    git -C "$top" diff --name-only --no-renames -z "$1" -- 2>/dev/null
    git -C "$top" ls-files --others --exclude-standard -z 2>/dev/null
  } | tr '\0' '\n' | LC_ALL=C sort -u
}

floor_sha=''
if [[ -n "$floor" ]]; then
  floor_sha=$(git -C "$top" rev-parse --verify -q "$floor^{commit}" 2>/dev/null) || floor_sha=''
fi

# restore_rewritten puts back the bytes every path fmt touched had before it
# ran: dirty paths from the copies under $saved, clean tracked ones from the
# index, and files fmt created are removed. Sets REWRITTEN to those paths.
# Untracked directories that were already dirty (an untracked nested
# repository) hold no bytes of their own and are skipped. A tracked submodule
# counts as rewritten only when its state differs from the one saved in
# SUB_STATES before fmt, and is then reset to its checked-out commit, which is
# all the reviewed tree holds of it. One that was dirty before fmt (SUB_CLEAN
# 0) is not reset, since the reset would also wipe the work fmt did not
# create; it goes to UNRESTORED instead of REWRITTEN.
restore_rewritten() {
  local path i sub_known
  REWRITTEN=()
  UNRESTORED=()
  while IFS= read -r path; do
    [[ -n "$path" ]] || continue
    sub_known=0
    for i in ${SUB_PATHS[@]+"${!SUB_PATHS[@]}"}; do
      [[ "${SUB_PATHS[$i]}" == "$path" ]] || continue
      sub_known=1
      if [[ "$(submodule_state "$path")" == "${SUB_STATES[$i]}" ]]; then
        continue
      fi
      if (( SUB_CLEAN[i] == 1 )); then
        git -C "$top/$path" checkout -q -- . 2>/dev/null && git -C "$top/$path" clean -fdq 2>/dev/null
        REWRITTEN+=("$path")
      else
        UNRESTORED+=("$path")
      fi
    done
    (( sub_known == 0 )) || continue
    if [[ -d "$top/$path" && ! -L "$top/$path" ]] &&
      printf '%s\n' "$before" | grep -Fqx -- "$path" &&
      ! git -C "$top" ls-files --error-unmatch -- "$path" >/dev/null 2>&1; then
      continue
    fi
    if printf '%s\n' "$before" | grep -Fqx -- "$path"; then
      if [[ -e "$saved/$path" || -L "$saved/$path" ]]; then
        if [[ -L "$top/$path" || -L "$saved/$path" ]] || ! cmp -s "$saved/$path" "$top/$path"; then
          rm -f "$top/$path"
          mkdir -p "$(dirname "$top/$path")"
          cp -P -p "$saved/$path" "$top/$path"
          REWRITTEN+=("$path")
        fi
      elif [[ -e "$top/$path" || -L "$top/$path" ]]; then
        rm -f "$top/$path"
        REWRITTEN+=("$path")
      fi
    elif git -C "$top" ls-files --error-unmatch -- "$path" >/dev/null 2>&1; then
      git -C "$top" checkout -q -- "$path" 2>/dev/null && REWRITTEN+=("$path")
    else
      rm -f "$top/$path"
      REWRITTEN+=("$path")
    fi
  done < <(LC_ALL=C sort -u <(printf '%s\n' "$before") <(dirty_paths))
}

if [[ -z "$fmt_cmd" ]]; then
  add_result fmt "" 0 0 not_run "no fmt command detected"
else
  before=$(dirty_paths)
  SUB_PATHS=()
  SUB_STATES=()
  SUB_CLEAN=()
  while IFS= read -r path; do
    [[ -n "$path" ]] || continue
    SUB_PATHS+=("$path")
    SUB_STATES+=("$(submodule_state "$path")")
    if [[ -z "$(git -C "$top/$path" status --porcelain --untracked-files=all 2>/dev/null)" ]]; then
      SUB_CLEAN+=(1)
    else
      SUB_CLEAN+=(0)
    fi
  done < <(submodule_paths)
  while IFS= read -r path; do
    if [[ -n "$path" && ( -f "$top/$path" || -L "$top/$path" ) ]]; then
      mkdir -p "$(dirname "$saved/$path")"
      cp -P -p "$top/$path" "$saved/$path"
    fi
  done <<<"$before"
  run_step "$fmt_cmd"
  restore_rewritten
  in_change=()
  outside=()
  note=''
  if [[ -z "$floor_sha" ]]; then
    if (( ${#REWRITTEN[@]} > 0 )); then
      note="fmt rewrote files and no floor was given, so whether they belong to the change cannot be told: ${REWRITTEN[*]}; each was restored to its submitted bytes"
    fi
  else
    change=$(change_paths "$floor_sha")
    for path in ${REWRITTEN[@]+"${REWRITTEN[@]}"}; do
      if printf '%s\n' "$change" | grep -Fqx -- "$path"; then
        in_change+=("$path")
      else
        outside+=("$path")
      fi
    done
  fi
  if (( ${#in_change[@]} > 0 )); then
    note="fmt rewrote files in the change, so they are not formatted: ${in_change[*]}; each was restored to its submitted bytes"
  fi
  if (( ${#outside[@]} > 0 )); then
    note+="${note:+; }restored files outside the change fmt rewrote: ${outside[*]}"
  fi
  if (( ${#UNRESTORED[@]} > 0 )); then
    note+="${note:+; }fmt rewrote submodules that were not restored because they already held uncommitted or untracked work a reset would destroy: ${UNRESTORED[*]}"
  fi
  note=${note:0:1500}
  if (( ${#UNRESTORED[@]} > 0 )); then
    lead=''
    if (( STEP_TIMED_OUT == 1 )); then
      lead="$STEP_LIMIT_NOTE; "
    elif [[ -n "$STEP_INFRA_LINE" ]]; then
      lead="$STEP_INFRA_NOTE; "
    fi
    add_result fmt "$fmt_cmd" "$STEP_RC" "$STEP_SECS" red "$lead$note"
  elif (( STEP_TIMED_OUT == 1 )); then
    add_result fmt "$fmt_cmd" "$STEP_RC" "$STEP_SECS" timed_out "$STEP_LIMIT_NOTE${note:+; $note}"
  elif [[ -n "$STEP_INFRA_LINE" ]]; then
    add_result fmt "$fmt_cmd" "$STEP_RC" "$STEP_SECS" infra_failure "$STEP_INFRA_NOTE${note:+; $note}"
  elif (( STEP_RC == 0 )) && [[ -z "$floor_sha" ]] && (( ${#REWRITTEN[@]} > 0 )); then
    add_result fmt "$fmt_cmd" 0 "$STEP_SECS" unavailable "$note"
  elif (( STEP_RC == 0 && ${#in_change[@]} == 0 )); then
    add_result fmt "$fmt_cmd" 0 "$STEP_SECS" green "$note"
  else
    add_result fmt "$fmt_cmd" "$STEP_RC" "$STEP_SECS" red "$note"
  fi
fi

tree=$(python3 "$shared/verify_record.py" tree --root "$dir" 2>/dev/null) || tree=''

for role in check lint; do
  if [[ "$role" == check ]]; then
    c=$check_cmd
  else
    c=$lint_cmd
  fi
  if [[ -z "$c" || "$c" == null ]]; then
    add_result "$role" "" 0 0 not_run "no $role command detected"
    continue
  fi
  tool='{}'
  if [[ "$role" == lint ]]; then
    lint_tool "$c"
    tool=$LINT_TOOL
  fi
  run_step "$c"
  if (( STEP_TIMED_OUT == 1 )); then
    add_result "$role" "$c" "$STEP_RC" "$STEP_SECS" timed_out "$STEP_LIMIT_NOTE" "$tool"
  elif [[ -n "$STEP_INFRA_LINE" ]]; then
    add_result "$role" "$c" "$STEP_RC" "$STEP_SECS" infra_failure "$STEP_INFRA_NOTE" "$tool"
  elif (( STEP_RC == 0 )); then
    add_result "$role" "$c" 0 "$STEP_SECS" green "" "$tool"
  elif [[ "$role" == lint && "$STEP_RC" == 127 ]]; then
    add_result lint "$c" 127 "$STEP_SECS" unavailable "the detected lint command was not found (exit 127), so lint could not be shown clean" "$tool"
  else
    add_result "$role" "$c" "$STEP_RC" "$STEP_SECS" red "" "$tool"
  fi
done

# base_record sets BASE_RECORD to the base record a red suite is judged
# against, BASE_SHA and BASE_MODE; it fails with BASE_WHY set when there is
# none.
base_record() {
  local found key code=0 json until secs=$deadline left
  BASE_MODE=none
  BASE_RECORD=''
  BASE_SHA=''
  found=$(python3 "$shared/base_suite.py" status --root "$dir" --cmd "$test_cmd" --chain 50 \
    --floor "$floor" 2>/dev/null) || found='{}'
  if [[ $(jq -r '.found // false' <<<"$found") != true ]]; then
    BASE_WHY=$(jq -r '.error // "the base suite status could not be read"' <<<"$found" 2>/dev/null)
    return 1
  fi
  BASE_SHA=$(jq -r '.base' <<<"$found")
  key=$(jq -r '.key' <<<"$found")
  if [[ $(jq -r '.record // ""' <<<"$found") != "" ]]; then
    BASE_MODE=reused
    BASE_RECORD=$(jq -r '.record' <<<"$found")
    return 0
  fi
  if [[ $(jq -r '.job == null' <<<"$found") == true ]]; then
    BASE_MODE="lazy (no base suite record or job at ${BASE_SHA:0:7})"
  else
    until=$(jq -r '.deadline // empty' <<<"$found")
    [[ -n "$until" ]] || until=$(($(date +%s) + (deadline > 0 ? deadline : 3600)))
    if (( budget > 0 && budget_until < until )); then
      until=$budget_until
    fi
    json=$(python3 "$shared/base_suite.py" await --root "$dir" --key "$key" --until "$until" 2>/dev/null) || code=$?
    if (( code == 0 )); then
      BASE_MODE=background
      BASE_RECORD=$(jq -r '.record' <<<"$json")
      return 0
    fi
    if (( code != 3 )); then
      BASE_MODE="background (pending)"
      BASE_WHY="the base suite at ${BASE_SHA:0:7} was still running at its deadline"
      return 1
    fi
    BASE_MODE="lazy (background job $(jq -r '(.state // "unknown") + ": " + (.error // "")' <<<"$json" 2>/dev/null))"
  fi
  if (( budget > 0 )); then
    left=$(budget_left)
    if (( left < 1 )); then
      BASE_WHY="no time was left of the gate's ${budget} s budget for the base run at ${BASE_SHA:0:7}"
      return 1
    fi
    if (( secs == 0 || left < secs )); then
      secs=$left
    fi
  fi
  code=0
  json=$(python3 "$shared/base_suite.py" run --root "$dir" --base "$BASE_SHA" --cmd "$test_cmd" \
    --timeout "$secs" 2>/dev/null) || code=$?
  if (( code != 0 )); then
    BASE_WHY="the full base run at ${BASE_SHA:0:7} failed: $(jq -r '.error // "no record"' <<<"$json" 2>/dev/null)"
    return 1
  fi
  BASE_RECORD=$(jq -r '.record' <<<"$json")
}

unavailable=''
BASE_MODE=none
BASE_SHA=''
if [[ -z "$test_cmd" ]]; then
  add_result test "" 0 0 not_run "no test command configured or detected"
  unavailable="no test command configured or detected"
else
  run_step "$test_cmd"
  if (( STEP_TIMED_OUT == 1 )); then
    add_result test "$test_cmd" "$STEP_RC" "$STEP_SECS" timed_out "$STEP_LIMIT_NOTE"
  elif [[ -n "$STEP_INFRA_LINE" ]]; then
    add_result test "$test_cmd" "$STEP_RC" "$STEP_SECS" infra_failure "$STEP_INFRA_NOTE"
  elif (( STEP_RC == 0 )); then
    add_result test "$test_cmd" 0 "$STEP_SECS" green ""
  else
    rc=$STEP_RC
    secs=$STEP_SECS
    BASE_WHY=''
    if base_record; then
      verdict_json=$(gate_red_against_record "$out_file" "$rc" "$BASE_RECORD" "$test_cmd")
      note=$(jq -r "$GATE_JQ_CAP"'
        if .pass then "pre-existing failures: " + (if (.cur | length) > 0 then .cur | gate_cap(", ") else "unidentified, output matches the base" end)
        elif .base_status != "red" then "the base suite was green, so these failures are new"
        elif (.cur | length) == 0 then "no failing test could be identified (\(.reason))"
        elif (.cur - .base | length) > 0 then "new failures: " + (.cur - .base | gate_cap(", "))
        else "does not match the baseline (exit code or output differs)"
        end' <<<"$verdict_json")
      note+=" (judged against the base suite at ${BASE_SHA:0:7}, $BASE_MODE)"
      verdict=red
      if [[ $(jq -r '.pass' <<<"$verdict_json") == true ]]; then
        verdict=pre-existing
      fi
    else
      verdict=red
      note="$unclassified_note $BASE_WHY"
      unavailable=$BASE_WHY
    fi
    add_result test "$test_cmd" "$rc" "$secs" "$verdict" "$note"
  fi
fi

summary=$(FINALIZE_UNAVAILABLE=$unavailable FINALIZE_PASSING=$passing jq -nc --arg tree "$tree" \
  --slurpfile items "$results_file" '
  (env.FINALIZE_UNAVAILABLE) as $unavailable
  | (env.FINALIZE_PASSING | split(" ")) as $passing
  | def passing: .verdict as $v | $passing | index($v) != null;
  ($items | map(select(.role != "test")) | all(passing)) as $others_ok
  | ($items | any(.verdict == "infra_failure")
      and all(passing or .verdict == "infra_failure")) as $infra
  | ($items | map(select(.role == "test")) | .[0]) as $test
  | {
      status: (
        if $others_ok and ($test.verdict == "green" or $test.verdict == "pre-existing") then "green"
        elif $infra then "infra_failure"
        elif $others_ok and $unavailable != "" then "unavailable"
        else "red"
        end),
      tree: $tree,
      items: $items
    }')

# A test that did not run or was not classified decides nothing, so
# verify_record.decides() would read its record as missing anyway.
if FINALIZE_UNCLASSIFIED=$unclassified_note jq -e '.status == "unavailable"
  or any(.items[]; .verdict == "timed_out" or .verdict == "infra_failure")
  or any(.items[]; .role == "test"
    and (.verdict == "not_run" or (.verdict == "red" and ((.note // "") | startswith(env.FINALIZE_UNCLASSIFIED)))))' >/dev/null <<<"$summary"; then
  echo "finalize_gate.sh: no record was written: a step timed out or hit an infra failure, or the suite could not be judged" >&2
elif [[ -n "$tree" ]]; then
  python3 "$shared/verify_record.py" write --root "$dir" --tier finalize --writer "$writer" \
    --tree "$tree" --floor "$floor_sha" --baseline-mode "$BASE_MODE${BASE_SHA:+ at $BASE_SHA}" --source finalize_gate \
    < <(jq -sc '.' "$results_file") >/dev/null 2>&1 ||
    echo "finalize_gate.sh: the finalize record could not be written" >&2
else
  echo "finalize_gate.sh: git could not write a tree of the worktree, so no record was written" >&2
fi

printf '%s\n' "$summary"
