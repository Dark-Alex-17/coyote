#!/usr/bin/env bash
set -uo pipefail

# shellcheck disable=SC1091
source "$(dirname "$0")/../../.shared/utils.sh"
# shellcheck disable=SC1091
source "$(dirname "$0")/gate_lib.sh"

if [[ -n "${GRAPH_STATE_FILE:-}" ]]; then
  state=$(cat "$GRAPH_STATE_FILE")
elif [[ -n "${GRAPH_STATE:-}" ]]; then
  state="$GRAPH_STATE"
else
  state='{}'
fi

if ! project_dir=$(gate_workdir "$state"); then
  GATE_WORKDIR_NOTE=$project_dir jq -nc '{
    "build_ok": false,
    "build_output": "(GATE NOT RUN: the directory to verify in could not be told from the plan.)",
    "gate_error": ("verify_build did not run: " + env.GATE_WORKDIR_NOTE),
    "_next": "end_failure"
  }'
  exit 0
fi

# The round tier picks this lap's tests before verify_tests runs them.
GATE_TESTS_NEXT=verify_tests
if [[ $(gate_verify_tier) == "round" ]]; then
  GATE_TESTS_NEXT=impact_facts
fi
export GATE_TESTS_NEXT

if [[ -n "${BUILD_CMD:-}" ]]; then
  cmd="$BUILD_CMD"
else
  project_info=$(detect_project "$project_dir")
  cmd=$(echo "$project_info" | jq -r '.check // .build // ""')
fi

if [[ -z "$cmd" || "$cmd" == "null" ]]; then
  jq -nc '{
    "build_ok": true,
    "build_output": "(GATE NOT RUN: no build/check command configured or detected. This is NOT evidence that the build passed — set BUILD_CMD, and never report the build as verified.)",
    "build_verdict": "NOT RUN: no build/check command configured or detected",
    "_next": env.GATE_TESTS_NEXT
  }'
  exit 0
fi

if ! deadline=$(gate_deadline BUILD_TIMEOUT 900); then
  jq -nc '{
    "build_ok": false,
    "build_output": "(GATE NOT RUN: the build_timeout variable is not a whole number of seconds.)",
    "gate_error": ("verify_build did not run: build_timeout must be a whole number of seconds, got \"" + env.LLM_AGENT_VAR_BUILD_TIMEOUT + "\""),
    "_next": "end_failure"
  }'
  exit 0
fi

out_file=$(mktemp)
trap 'rm -f "$out_file"' EXIT
exit_code=0
run_gate_until_retrying "$project_dir" "$cmd" "$deadline" "$out_file" || exit_code=$?
output=$(cat "$out_file")
cmd=$(gate_ran "$cmd")
export GATE_DIR="$project_dir" GATE_DEADLINE="$deadline" GATE_INFRA_LINE

# Transcript goes to jq on stdin, not as an argument — a single argv string is
# capped at 128 KiB on Linux (MAX_ARG_STRLEN) and a verbose build exceeds it.
# See verify_tests.sh for the failure mode this prevents, and for why a
# timed-out or infra-failed gate ends the run instead of entering the fix loop.
if (( GATE_TIMED_OUT == 1 )); then
  timeout_route=$(gate_timeout_route "$state")
  trim_output "$output" | jq -Rsc \
    --arg cmd "$cmd" \
    --argjson route "$timeout_route" \
    '{
      "build_ok": false,
      "build_output": ("Ran: " + $cmd + "\nRan in: " + env.GATE_DIR + "\nTIMED OUT after " + env.GATE_DEADLINE + " s (build_timeout); the build was killed before it finished.\n\n" + .),
      "build_verdict": ("TIMED OUT after " + env.GATE_DEADLINE + " s"),
      "gate_error": ("verify_build TIMED OUT after " + env.GATE_DEADLINE + " s (build_timeout) before the build finished. This is not a red run: raise build_timeout.")
    } + $route'
elif [[ -n "$GATE_INFRA_LINE" ]]; then
  trim_output "$output" | jq -Rsc \
    --arg cmd "$cmd" \
    '{
      "build_ok": false,
      "build_output": ("Ran: " + $cmd + "\nRan in: " + env.GATE_DIR + "\nINFRA FAILURE: " + env.GATE_INFRA_LINE + "\nThe gate wrapper could not run the build, so it produced no verdict.\n\n" + .),
      "build_verdict": ("INFRA FAILURE: " + env.GATE_INFRA_LINE),
      "gate_error": ("verify_build INFRA FAILURE: " + env.GATE_INFRA_LINE + ". This is not a red run; the gate wrapper could not run it."),
      "_next": "end_failure"
    }'
elif (( exit_code == 0 )); then
  trim_output "$output" | jq -Rsc \
    --arg cmd "$cmd" \
    '{
      "build_ok": true,
      "build_output": ("Ran: " + $cmd + "\nRan in: " + env.GATE_DIR + "\n\n" + .),
      "build_verdict": "passed",
      "_next": env.GATE_TESTS_NEXT
    }'
else
  trim_output "$output" | jq -Rsc \
    --arg cmd "$cmd" \
    --argjson rc "$exit_code" \
    '{
      "build_ok": false,
      "build_output": ("Ran: " + $cmd + "\nRan in: " + env.GATE_DIR + "\nExit code: " + ($rc | tostring) + "\n\n" + .),
      "build_verdict": ("failed (exit " + ($rc | tostring) + ")"),
      "_next": "fix_loop_gate"
    }'
fi
