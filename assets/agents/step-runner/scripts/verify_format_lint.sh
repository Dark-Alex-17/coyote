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

# The coder's background base suite jobs for this worktree are cancelled
# first: the step gates fail any red suite, so they never need that base,
# and a job holding build_lock would make them wait for it.
cancel_note=''
if command -v python3 >/dev/null 2>&1; then
  cancelled=$(python3 "$(dirname "$0")/../../.shared/base_suite.py" cancel --root "$project_dir" 2>/dev/null |
    jq -r '.cancelled // [] | join(", ")' 2>/dev/null) || cancelled=''
  if [[ -n "$cancelled" ]]; then
    cancel_note="Cancelled the coder's base suite jobs for this worktree before the step gates: $cancelled"$'\n\n'
  fi
fi

project_info=$(detect_project "$project_dir")
project_type=$(echo "$project_info" | jq -r '.type // "unknown"')

format_cmd="${FORMAT_CMD:-}"
if [[ -z "$format_cmd" ]]; then
  format_cmd=$(echo "$project_info" | jq -r '.fmt // ""')
fi
if [[ "$format_cmd" == "null" ]]; then format_cmd=""; fi

fmt_infra=''
if [[ -z "$format_cmd" ]]; then
  format_output="${cancel_note}(GATE NOT RUN: no format command configured or detected for project type '$project_type'. This is NOT evidence that formatting is clean. Set FORMAT_CMD to enable.)"
else
  fmt_rc=0
  fmt_out=$(cd "$project_dir" && run_gate "$format_cmd" 2>&1) || fmt_rc=$?
  if gate_infra_failure "$fmt_rc" <<<"$fmt_out"; then
    fmt_rc=0
    fmt_out=$(cd "$project_dir" && run_gate "$format_cmd" 2>&1) || fmt_rc=$?
  fi
  fmt_infra=$(gate_infra_failure_line "$fmt_rc" <<<"$fmt_out") || fmt_infra=''
  fmt_out=$(trim_output "$fmt_out")
  format_cmd=$(gate_ran "$format_cmd")
  format_output="${cancel_note}Ran: $format_cmd
Exit code: $fmt_rc

$fmt_out"
fi

lint_cmd="${LINT_CMD:-}"
if [[ -z "$lint_cmd" ]]; then
  lint_cmd=$(echo "$project_info" | jq -r '.lint // ""')
fi
# The skip message must read as a WARNING, never a reassurance: the previous
# wording ("linting is covered by the build/check command") was quoted
# verbatim by workers as false evidence that linting passed
#
# Neither transcript rides argv. The binding limit is Windows, where the
# entire jq command line is capped at 32 KiB and the native jq.exe cannot
# open a <(...) process substitution (an MSYS /dev/fd pipe); Linux's 128 KiB
# per-argument cap (MAX_ARG_STRLEN) is the looser secondary bound, and
# COYOTE_GATE_OUTPUT_MAX_BYTES may be raised past it. So format_output goes
# in via --rawfile on a real temp file and the lint transcript on stdin.
# Repo rule: no process substitution as a jq operand.
spill=$(mktemp -d) || { echo "verify_format_lint.sh: mktemp -d failed (TMPDIR=${TMPDIR:-unset})" >&2; exit 1; }
trap 'rm -rf "$spill"' EXIT
# A short write would hand jq a truncated transcript as a valid result, so
# the gate crashes instead (the inherited set -e would too; this names why).
printf '%s' "$format_output" > "$spill/fo" || { echo "verify_format_lint.sh: write to $spill/fo failed" >&2; exit 1; }
# A format or lint run the build_lock wrapper could not run twice in a row
# is no red run, so it ends the step instead of spending a fix attempt.
if [[ -n "$fmt_infra" ]]; then
  GATE_INFRA_LINE=$fmt_infra jq -nc \
    --rawfile fo "$spill/fo" \
    '{
      "format_output": $fo,
      "lint_ok": false,
      "lint_output": "(GATE NOT RUN: the format step hit an infra failure first.)",
      "lint_status": "NOT RUN (the format step hit an infra failure first)",
      "gate_error": ("verify_format_lint INFRA FAILURE (format): " + env.GATE_INFRA_LINE + ". This is not a red run; the gate wrapper could not run it."),
      "_next": "end_failure"
    }'
  exit 0
fi
if [[ -z "$lint_cmd" || "$lint_cmd" == "null" ]]; then
  jq -nc \
    --rawfile fo "$spill/fo" \
    '{
      "format_output": $fo,
      "lint_ok": true,
      "lint_output": "(GATE NOT RUN: no lint command configured or detected. This is NOT evidence that linting passed — set LINT_CMD or add a Taskfile lint target, and never report linting as covered.)",
      "lint_status": "NOT RUN (no lint command configured or detected)",
      "_next": "verify_build"
    }'
  exit 0
fi

lint_rc=0
lint_out=$(cd "$project_dir" && run_gate "$lint_cmd" 2>&1) || lint_rc=$?
if gate_infra_failure "$lint_rc" <<<"$lint_out"; then
  lint_rc=0
  lint_out=$(cd "$project_dir" && run_gate "$lint_cmd" 2>&1) || lint_rc=$?
fi
lint_infra=$(gate_infra_failure_line "$lint_rc" <<<"$lint_out") || lint_infra=''
lint_cmd=$(gate_ran "$lint_cmd")

if [[ -n "$lint_infra" ]]; then
  trim_output "$lint_out" | GATE_INFRA_LINE=$lint_infra jq -Rsc \
    --rawfile fo "$spill/fo" \
    --arg cmd "$lint_cmd" \
    '{
      "format_output": $fo,
      "lint_ok": false,
      "lint_output": ("Ran: " + $cmd + "\nINFRA FAILURE: " + env.GATE_INFRA_LINE + "\n\n" + .),
      "lint_status": "NOT RUN (infra failure)",
      "gate_error": ("verify_format_lint INFRA FAILURE (lint): " + env.GATE_INFRA_LINE + ". This is not a red run; the gate wrapper could not run it."),
      "_next": "end_failure"
    }'
elif (( lint_rc == 0 )); then
  trim_output "$lint_out" | jq -Rsc \
    --rawfile fo "$spill/fo" \
    --arg cmd "$lint_cmd" \
    '{
      "format_output": $fo,
      "lint_ok": true,
      "lint_output": ("Ran: " + $cmd + "\n\n" + .),
      "lint_status": "passed",
      "_next": "verify_build"
    }'
else
  trim_output "$lint_out" | jq -Rsc \
    --rawfile fo "$spill/fo" \
    --arg cmd "$lint_cmd" \
    --argjson rc "$lint_rc" \
    '{
      "format_output": $fo,
      "lint_ok": false,
      "lint_output": ("Ran: " + $cmd + "\nExit code: " + ($rc | tostring) + "\n\n" + .),
      "lint_status": ("failed (exit " + ($rc | tostring) + ")"),
      "_next": "fix_loop_gate"
    }'
fi
