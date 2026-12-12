#!/usr/bin/env python3
"""Lane join and fail-closed marker for dead aux context lanes of the code-reviewer graph.

Runs as the `lanes_join` node, which every branch of the lane fan-out reaches,
aux_lanes' `fallback:` route included. aux_lanes' state_updates write its output
into `aux_failure` either way, as text: the structured answer's JSON object on
success, an "LLM node ...failed: <chain>" message on failure. Text that parses as
a JSON object is a success and leaves the state untouched. Otherwise this node
records it as a PIPELINE-FAULT in `aux_note`, which flows
into synthesize's "lane skips" prompt line, and lists every configured lane in
`aux_faulted` (`aux` when none is configured). render.py prints those lanes on
its Degraded lanes line, which review-gauntlet reports as a DEGRADED row. Aux
lanes are ENRICHMENT, not review coverage: the fault never blocks this
graph's own verdict, and verdict.py does not scan aux_note for faults.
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
LANE_AGENTS = (("org-context", "org_context_agent"), ("prior-art", "prior_art_agent"))


def load_state():
    if path := os.environ.get("GRAPH_STATE_FILE"):
        with open(path, encoding="utf-8") as f:
            return json.load(f)
    return json.loads(os.environ.get("GRAPH_STATE", "{}"))


def configured_lanes(state):
    lanes = [
        lane
        for lane, key in LANE_AGENTS
        if isinstance(state.get(key), str) and state[key].strip()
    ]
    return lanes or ["aux"]


def failed(raw):
    """True when aux_failure holds a failure message rather than the lanes' answer."""
    if not isinstance(raw, str) or not raw.strip():
        return False
    try:
        return not isinstance(json.loads(raw), dict)
    except ValueError:
        return True


def main():
    state = load_state()
    raw = state.get("aux_failure")
    if not failed(raw):
        print("{}")
        return
    detail = raw.strip().replace("\n", " ")
    if len(detail) > MAX_DETAIL_CHARS:
        detail = detail[: MAX_DETAIL_CHARS - 1] + "…"
    print(
        json.dumps(
            {
                "aux_note": f"PIPELINE-FAULT: aux context lanes failed after retries \u2014 {detail}",
                "aux_faulted": configured_lanes(state),
            }
        )
    )


try:
    main()
except Exception as e:  # noqa: BLE001 — the fault marker itself must never crash
    print(
        json.dumps(
            {
                "aux_note": "PIPELINE-FAULT: aux context lanes failed after retries — "
                f"fault-marker script error: {e}",
                "aux_faulted": ["aux"],
            }
        )
    )
