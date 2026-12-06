#!/usr/bin/env python3
"""Fault marker for a dead context brief in the code-reviewer graph.

Reached ONLY via context_brief's `fallback:` route. context_brief's
state_updates wrote an "LLM node ...failed: <chain>" string into
`context_failure` before routing here; this node appends that failure as a
PIPELINE-FAULT to `context_note`, keeping context_facts' own note, and sets
`context_faulted`, which render.py prints on its Degraded lanes line as
`context-brief`. The review_lens context_facts preset already says the brief
failed, so the review proceeds; the fault never blocks this graph's verdict.
The note is kept ASCII like the rest of the broader-effort text, which
broader_context_text_is_ascii pins; the emitted note itself is pinned by
code_reviewer_context_fault_keeps_the_facts_note_and_marks_the_brief.
"""

import json
import os
import sys

# State, diffs and reports carry emoji and non-ASCII paths; never decode them
# with the platform default (cp1252 on Windows).
for _stream in (sys.stdin, sys.stdout, sys.stderr):
    if hasattr(_stream, "reconfigure"):
        _stream.reconfigure(encoding="utf-8", errors="replace")

MAX_DETAIL_CHARS = 500
FAULT_PREFIX = "PIPELINE-FAULT: context brief failed - "


def load_state():
    if path := os.environ.get("GRAPH_STATE_FILE"):
        with open(path, encoding="utf-8") as f:
            return json.load(f)
    return json.loads(os.environ.get("GRAPH_STATE", "{}"))


def with_prior_note(state, fault):
    prior = state.get("context_note")
    if isinstance(prior, str) and prior.strip():
        return f"{prior.strip()}; {fault}"
    return fault


def main():
    state = load_state()
    raw = state.get("context_failure")
    detail = raw.strip().replace("\n", " ") if isinstance(raw, str) else ""
    detail = detail.encode("ascii", "replace").decode("ascii")
    if len(detail) > MAX_DETAIL_CHARS:
        detail = detail[: MAX_DETAIL_CHARS - 3] + "..."
    print(
        json.dumps(
            {
                "context_note": with_prior_note(state, FAULT_PREFIX + detail),
                "context_faulted": True,
            }
        )
    )


try:
    main()
except Exception as e:  # noqa: BLE001 - the fault marker itself must never crash
    print(
        json.dumps(
            {
                "context_note": f"{FAULT_PREFIX}fault-marker script error: {e}",
                "context_faulted": True,
            }
        )
    )
