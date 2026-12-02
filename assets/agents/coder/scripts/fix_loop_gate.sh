#!/usr/bin/env bash
set -euo pipefail

# shellcheck disable=SC1091
source "$(dirname "$0")/gate_lib.sh"

if [[ -n "${GRAPH_STATE_FILE:-}" ]]; then
  state=$(cat "$GRAPH_STATE_FILE")
elif [[ -n "${GRAPH_STATE:-}" ]]; then
  state="$GRAPH_STATE"
else
  state='{}'
fi

fix_attempts=$(echo "$state" | jq -r '.fix_attempts // 0')
max_fix_attempts=$(echo "$state" | jq -r '.max_fix_attempts // 5')
build_ok=$(echo "$state" | jq -r '.build_ok | if . == null then "true" else (. | tostring) end')
tests_ok=$(echo "$state" | jq -r '.tests_ok | if . == null then "true" else (. | tostring) end')
build_output=$(echo "$state" | jq -r '.build_output // ""')
tests_output=$(echo "$state" | jq -r '.tests_output // ""')
gate_retries=$(echo "$state" | jq -r '.gate_retries // 0')
last_script_error=$(echo "$state" | jq -r '.last_script_error // ""')

# The engine killed a verify_* gate at its node timeout. The gate never
# finished, so nothing says the code is red and a fix attempt cannot help.
# A slow host can clear on a re-run, so verification runs once more, as after
# a crash; a second timeout ends the run with a timed-out verdict.
if [[ "$last_script_error" == "script 'verify_"* && "$last_script_error" == *" timed out after "* ]]; then
  gate_error="TIMED OUT before the gate finished; this is not a red run. Keep build_timeout / test_timeout below the node timeout, or pass a narrower test_command. ${last_script_error}"
  if (( gate_retries < 1 )); then
    jq -nc \
      --arg err "$gate_error" \
      '{
        "gate_retries": 1,
        "gate_error": $err,
        "last_script_error": "",
        "_next": "verify_build"
      }'
  else
    jq -nc \
      --arg err "$gate_error" \
      '{
        "gate_error": $err,
        "last_script_error": "",
        "_next": "end_failure"
      }'
  fi
  exit 0
fi

# A verify_* script crashed and the engine took its `fallback` edge, which
# carries no state_updates. The engine records every script fallback in
# last_script_error as "script '<node>' failed: ...", so match on the verify_
# prefix: a stale route_complexity crash must not turn a red run into a crash.
# Both gates still green is the fallback signal if nothing was recorded.
# Nothing in the code is known to be broken, so another implement pass cannot
# help — re-run verification once, then give up.
if [[ "$last_script_error" == "script 'verify_"* || ( "$build_ok" == "true" && "$tests_ok" == "true" ) ]]; then
  if [[ "$last_script_error" == "script 'verify_"* ]]; then
    gate_error="$last_script_error"
  else
    gate_error="no error recorded in state"
  fi
  if (( gate_retries < 1 )); then
    jq -nc \
      --arg err "$gate_error" \
      '{
        "gate_retries": 1,
        "gate_error": $err,
        "last_script_error": "",
        "_next": "verify_build"
      }'
  else
    jq -nc \
      --arg err "$gate_error" \
      '{
        "gate_error": ("verification gate crashed again after one retry: " + $err),
        "last_script_error": "",
        "_next": "end_failure"
      }'
  fi
  exit 0
fi

if (( fix_attempts >= max_fix_attempts )); then
  jq -nc \
    --argjson n "$fix_attempts" \
    '{
      "fix_attempts": $n,
      "gate_error": "",
      "_next": "end_failure"
    }'
  exit 0
fi

next_attempts=$((fix_attempts + 1))

if [[ "$build_ok" != "true" ]]; then
  fix_instructions=$(printf '## Fix loop status (attempt %d of %d)\n\nThe previous attempt failed the build.\n\nBuild output:\n```\n%s\n```\n\nIdentify the minimal fix and apply it. Do not refactor.' \
    "$next_attempts" "$max_fix_attempts" "$build_output")
else
  baseline_failures=$(echo "$state" | jq -r "$GATE_JQ_CAP"'.baseline_failures // [] | gate_cap(", ")')
  pre_existing=''
  if [[ -n "$baseline_failures" ]]; then
    pre_existing="Pre-existing failures, already failing before you started: ${baseline_failures}. They are not yours to fix unless the request asks you to, and do not write tests that encode their behaviour."$'\n\n'
  fi
  fix_instructions=$(printf '## Fix loop status (attempt %d of %d)\n\nBuild passed but tests failed.\n\nTest output:\n```\n%s\n```\n\n%sIdentify the minimal fix and apply it. Do not refactor.' \
    "$next_attempts" "$max_fix_attempts" "$tests_output" "$pre_existing")
fi

# fix_instructions embeds a gate transcript; feed it to jq on stdin so it can
# never hit the 128 KiB per-argument cap (see verify_tests.sh). The flags are
# reset so a crash on the next lap is not masked by this lap's `false`, and the
# crash bookkeeping so a recovered crash is neither reported later nor denied
# its own retry on a later lap (each lap still burns a fix attempt).
printf '%s' "$fix_instructions" | jq -Rsc \
  --argjson n "$next_attempts" \
  '{
    "fix_attempts": $n,
    "fix_instructions": .,
    "build_ok": true,
    "tests_ok": true,
    "last_script_error": "",
    "gate_error": "",
    "gate_retries": 0,
    "_next": "implement"
  }'
