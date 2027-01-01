#!/usr/bin/env bash
set -uo pipefail

# The step's finalize gate, with verify_format_lint and verify_build before
# it: a finalize record for the worktree tree whose every test ran this
# step's test command and exited 0 is reused instead of running the suite
# again. A record green only through
# pre-existing failures is not reused: this gate fails any suite that exits
# non-zero. It writes no record: a finalize record counts only when
# .shared/finalize_gate.sh wrote it, and these step gates are not that gate.

shared="$(dirname "$0")/../../.shared"
# shellcheck disable=SC1091
source "$shared/utils.sh"
# shellcheck disable=SC1091
source "$shared/../coder/scripts/gate_lib.sh"

if [[ -n "${GRAPH_STATE_FILE:-}" ]]; then
  state=$(cat "$GRAPH_STATE_FILE")
elif [[ -n "${GRAPH_STATE:-}" ]]; then
  state="$GRAPH_STATE"
else
  state='{}'
fi

project_dir=$(echo "$state" | jq -r '.project_dir // "."')
project_dir=$(resolve_gate_dir "$project_dir")

if [[ -n "${TEST_CMD:-}" ]]; then
  cmd="$TEST_CMD"
elif [[ -n "${LLM_AGENT_VAR_TEST_COMMAND:-}" ]]; then
  # The `test_command` graph variable: a targeted command the spawner chose so
  # the gate fits its timeout on a project whose full suite does not.
  cmd="$LLM_AGENT_VAR_TEST_COMMAND"
else
  project_info=$(detect_project "$project_dir")
  cmd=$(echo "$project_info" | jq -r '.test // ""')
fi

if [[ -z "$cmd" || "$cmd" == "null" ]]; then
  jq -nc '{
    "tests_ok": true,
    "tests_output": "(GATE NOT RUN: no test command configured or detected. This is NOT evidence that tests passed: set TEST_CMD or the test_command variable, and never report the suite as green.)",
    "tests_status": "NOT RUN (no test command configured or detected)",
    "_next": "debt_scan"
  }'
  exit 0
fi

tree=$(python3 "$shared/verify_record.py" tree --root "$project_dir" 2>/dev/null) || tree=''
if [[ -n "$tree" ]]; then
  lookup=$(python3 "$shared/verify_record.py" lookup --root "$project_dir" --tier finalize 2>/dev/null) || lookup=''
  # The finalize gate records the command in the form it ran it.
  bare=$(gate_strip_prefix "$cmd")
  if REUSE_BARE=$bare REUSE_RUN=$(gate_test_command_for_run "$bare") jq -e '.status == "green"
    and ([.record.results[] | select(.role == "test")] | length > 0
      and all(.verdict == "green" and .exit == 0 and (.cmd == env.REUSE_BARE or .cmd == env.REUSE_RUN)))' \
    >/dev/null 2>&1 <<<"$lookup"; then
    jq -c '{
      "tests_ok": true,
      "tests_output": ("Reused the finalize record " + .path + " (tree " + .record.tree + ", recorded "
        + .record.recorded_at + " by " + .record.writer + "); the suite was not run again.\n\n"
        + ([.record.results[] | "- " + .role + " `" + .cmd + "`: " + .verdict] | join("\n"))),
      "tests_status": "passed (finalize record for this tree reused; the suite was not run again)",
      "_next": "debt_scan"
    }' <<<"$lookup"
    exit 0
  fi
fi

exit_code=0
output=$(cd "$project_dir" && run_gate "$cmd" 2>&1) || exit_code=$?
if gate_infra_failure "$exit_code" <<<"$output"; then
  exit_code=0
  output=$(cd "$project_dir" && run_gate "$cmd" 2>&1) || exit_code=$?
fi
infra_line=$(gate_infra_failure_line "$exit_code" <<<"$output") || infra_line=''
cmd=$(gate_ran "$cmd")

# Transcript goes to jq on stdin, not as an argument — a single argv string is
# capped at 128 KiB on Linux (MAX_ARG_STRLEN) and a green `cargo test --all`
# run exceeds it. See the coder's verify_tests.sh for the failure mode.
# A suite the build_lock wrapper could not run twice in a row is no red
# suite, so it ends the step instead of spending a fix attempt.
if [[ -n "$infra_line" ]]; then
  trim_output "$output" | GATE_INFRA_LINE=$infra_line jq -Rsc \
    --arg cmd "$cmd" \
    '{
      "tests_ok": false,
      "tests_output": ("Ran: " + $cmd + "\nINFRA FAILURE: " + env.GATE_INFRA_LINE + "\n\n" + .),
      "tests_status": "NOT RUN (infra failure)",
      "gate_error": ("verify_tests INFRA FAILURE: " + env.GATE_INFRA_LINE + ". This is not a red run; the gate wrapper could not run it."),
      "_next": "end_failure"
    }'
elif (( exit_code == 0 )); then
  trim_output "$output" | jq -Rsc \
    --arg cmd "$cmd" \
    '{
      "tests_ok": true,
      "tests_output": ("Ran: " + $cmd + "\n\n" + .),
      "tests_status": "passed (full suite at the step gate)",
      "_next": "debt_scan"
    }'
else
  trim_output "$output" | jq -Rsc \
    --arg cmd "$cmd" \
    --argjson rc "$exit_code" \
    '{
      "tests_ok": false,
      "tests_output": ("Ran: " + $cmd + "\nExit code: " + ($rc | tostring) + "\n\n" + .),
      "tests_status": ("failed (exit " + ($rc | tostring) + ")"),
      "_next": "fix_loop_gate"
    }'
fi
