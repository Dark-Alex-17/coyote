#!/usr/bin/env bash
set -uo pipefail

# shellcheck disable=SC1091
source "$(dirname "$0")/../../.shared/utils.sh"

if [[ -n "${GRAPH_STATE_FILE:-}" ]]; then
  state=$(cat "$GRAPH_STATE_FILE")
elif [[ -n "${GRAPH_STATE:-}" ]]; then
  state="$GRAPH_STATE"
else
  state='{}'
fi

project_dir=$(echo "$state" | jq -r '.project_dir // "."')
project_dir=$(resolve_gate_dir "$project_dir")

if [[ -n "${BUILD_CMD:-}" ]]; then
  cmd="$BUILD_CMD"
else
  project_info=$(detect_project "$project_dir")
  cmd=$(echo "$project_info" | jq -r '.check // .build // ""')
fi

if [[ -z "$cmd" || "$cmd" == "null" ]]; then
  jq -nc '{
    "build_ok": true,
    "build_status": "NOT RUN (no build/check command configured or detected)",
    "build_output": "(GATE NOT RUN: no build/check command configured or detected. This is NOT evidence that the build passed — set BUILD_CMD, and never report the build as verified.)",
    "_next": "verify_tests"
  }'
  exit 0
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
# capped at 128 KiB on Linux (MAX_ARG_STRLEN) and a verbose build exceeds it.
# A build the build_lock wrapper could not run twice in a row is no red
# build, so it ends the step instead of spending a fix attempt.
if [[ -n "$infra_line" ]]; then
  trim_output "$output" | GATE_INFRA_LINE=$infra_line jq -Rsc \
    --arg cmd "$cmd" \
    '{
      "build_ok": false,
      "build_status": "NOT RUN (infra failure)",
      "build_output": ("Ran: " + $cmd + "\nINFRA FAILURE: " + env.GATE_INFRA_LINE + "\n\n" + .),
      "gate_error": ("verify_build INFRA FAILURE: " + env.GATE_INFRA_LINE + ". This is not a red run; the gate wrapper could not run it."),
      "_next": "end_failure"
    }'
elif (( exit_code == 0 )); then
  trim_output "$output" | jq -Rsc \
    --arg cmd "$cmd" \
    '{
      "build_ok": true,
      "build_status": "passed",
      "build_output": ("Ran: " + $cmd + "\n\n" + .),
      "_next": "verify_tests"
    }'
else
  trim_output "$output" | jq -Rsc \
    --arg cmd "$cmd" \
    --argjson rc "$exit_code" \
    '{
      "build_ok": false,
      "build_status": ("failed (exit " + ($rc | tostring) + ")"),
      "build_output": ("Ran: " + $cmd + "\nExit code: " + ($rc | tostring) + "\n\n" + .),
      "_next": "fix_loop_gate"
    }'
fi
