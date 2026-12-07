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
# fallback edge, so design_notes is still the empty seed. The implementer's
# `Design: ASK -- <question>` lines live in design_trail; carry them, label
# stripped, so end_success still renders `Design: ASK -- <question>`, and its
# `deviated from advised design -- ` lines with any list bullet or `Design: `
# label stripped; an ASK line must stand unbulleted. Earlier review notes are
# indented under the Review: line so none reads as a field.
printf '%s' "$state" | jq -c '
  def trimmed: sub("^\\s+"; "") | sub("\\s+$"; "");
  {
    "design_notes": (
      ((.design_trail // "") | tostring)
      | split("\n")
      | map(trimmed
          | if startswith("Design: ASK -- ") then ltrimstr("Design: ")
            else sub("^[-*]\\s+"; "") | ltrimstr("Design: ")
              | select(startswith("deviated from advised design -- "))
            end)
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
