#!/usr/bin/env bash
set -uo pipefail

# Runs a libtest command, then re-runs only the tests it reported as failed, at most
# twice more, each time narrowed to the tests still failing. The informational
# `Mesh Interop` CI job runs the interop suite through it.
#
# Usage:
#   scripts/mesh-interop/retry-failed.sh [NAME=value ...] cargo test [args] -- [libtest args]
#
# The command must end in its libtest arguments, after `--`. A retry runs the same
# command with `--exact` and the failed names appended, so the original filter matches
# no test exactly and only the named tests run. A test counts as passed only when the
# retry prints its `... ok` line. A run that fails without naming a failed test (a build
# error, a crash outside a test, a timeout) is not retried. The tests that needed a
# retry are listed under "Flaky interop tests retried", on stdout and, when
# GITHUB_STEP_SUMMARY is set, in the step summary.

max_retries=2

has_separator=false
for word in "$@"; do
  if [ "$word" = "--" ]; then
    has_separator=true
  fi
done
if [ "$has_separator" = false ]; then
  echo "usage: $0 [NAME=value ...] cargo test [args] -- [libtest args]" >&2
  exit 2
fi

log=$(mktemp "${TMPDIR:-/tmp}/retry-failed.XXXXXX")
trap 'rm -f "$log"' EXIT

run_once() {
  env "$@" 2>&1 | tee "$log"
  return "${PIPESTATUS[0]}"
}

failed_names() {
  sed -n 's/^test \(.*\) \.\.\. FAILED$/\1/p' "$log" | sort -u
}

status=0
run_once "$@" || status=$?
if [ "$status" -eq 0 ]; then
  exit 0
fi
failing=$(failed_names)
if [ -z "$failing" ]; then
  echo "The run failed (exit $status) without naming a failed test, so nothing is retried." >&2
  exit "$status"
fi

report=""
attempt=1
while [ "$attempt" -le "$max_retries" ] && [ -n "$failing" ]; do
  attempt=$((attempt + 1))
  names=()
  while IFS= read -r name; do
    names+=("$name")
  done <<< "$failing"
  echo "Retrying ${#names[@]} failed test(s), attempt $attempt of $((max_retries + 1))."

  status=0
  run_once "$@" --exact "${names[@]}" || status=$?
  if [ "$status" -ne 0 ] && [ -z "$(failed_names)" ]; then
    report="$report- attempt $attempt failed (exit $status) without naming a failed test"$'\n'
    failing=""
    break
  fi

  failing=""
  for name in "${names[@]}"; do
    if grep -qxF -- "test $name ... ok" "$log"; then
      report="$report- \`$name\` passed on attempt $attempt"$'\n'
    else
      failing="$failing$name"$'\n'
    fi
  done
  failing=${failing%$'\n'}
done

if [ -n "$failing" ]; then
  status=1
  while IFS= read -r name; do
    report="$report- \`$name\` still failing after attempt $attempt"$'\n'
  done <<< "$failing"
fi

summary="### Flaky interop tests retried"$'\n\n'"$report"
printf '\n%s' "$summary"
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
  printf '%s\n' "$summary" >> "$GITHUB_STEP_SUMMARY"
fi
exit "$status"
