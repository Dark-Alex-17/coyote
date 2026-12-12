#!/usr/bin/env bash
set -euo pipefail

if [[ -n "${GRAPH_STATE_FILE:-}" ]]; then
  state=$(cat "$GRAPH_STATE_FILE")
elif [[ -n "${GRAPH_STATE:-}" ]]; then
  state="$GRAPH_STATE"
else
  state='{}'
fi

# self_review died (iteration cap, API failure) and the engine took its
# fallback edge, so design_notes is still the empty seed. Carry the
# implementer's `Design: ASK -- <question>` and `deviated from advised design
# -- ` lines out of design_trail so end_success still renders them. Each line
# is normalized the same way first (one list bullet and a `Design:` label
# stripped), so the line's form does not decide whether it survives. Earlier
# review notes are indented under the Review: line so none reads as a field.
printf '%s' "$state" | jq -c '
  def trimmed: sub("^\\s+"; "") | sub("\\s+$"; "");
  {
    "design_notes": (
      ((.design_trail // "") | tostring)
      | split("\n")
      | map(trimmed | sub("^[-*]\\s+"; "") | ltrimstr("Design:") | trimmed
          | select(startswith("ASK -- ") or startswith("deviated from advised design -- ")))
      | reduce .[] as $line ([]; if any(.[]; . == $line) then . else . + [$line] end)
      | join("\n")
    ),
    "review_notes": ("self-review did not run; " + ((.review_notes // "") | tostring)),
    "review_verdict": (
      "NOT RUN: self-review ended without a verdict (iteration cap, timeout or provider failure); the diff was not self-reviewed"
      + ((.review_notes // "") | tostring
         | if . == "" then "" else "\n  Earlier review notes:\n" + (split("\n") | map("  " + .) | join("\n")) end)),
    "_next": "end_success"
  }'
