#!/usr/bin/env python3
"""Report-contract gate for each domain-reviewer's output.

"Silence reads as not done": the mandatory sections must be PRESENT even when
clean. A report missing required sections is rejected back to the leader
exactly once with the missing list; a second failure keeps the report,
under a PIPELINE-FAULT banner that verdict.py counts, so the synthesis (and
the human) can see the gap; a malformed report never sinks the whole review
and never silently passes as complete.

A report that starts with FAULT_MARKER is the lane's own fault (its diff could
not be fetched) and is final: a retry asking for the full sections could make
the model drop the marker, after which verdict.py would read the slice as clean.
"""

import json
import os
import re
import sys

sys.dont_write_bytecode = True
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from domain_fault import FAULT_MARKER  # noqa: E402

# State, diffs and reports carry emoji and non-ASCII paths; never decode them
# with the platform default (cp1252 on Windows).
for _stream in (sys.stdin, sys.stdout, sys.stderr):
    if hasattr(_stream, "reconfigure"):
        _stream.reconfigure(encoding="utf-8", errors="replace")

REQUIRED = [
    ("## Domain:", "the `## Domain:` header"),
    ("### Findings", "the `### Findings` section"),
    ("### Mandatory checks", "the `### Mandatory checks` section (report blast radius / test adequacy / guard symmetry even when clean)"),
    ("DOMAIN_REVIEW_COMPLETE", "the `DOMAIN_REVIEW_COMPLETE` sentinel"),
]
MAX_RETRIES = 1


def load_state():
    if path := os.environ.get("GRAPH_STATE_FILE"):
        with open(path, encoding="utf-8") as f:
            return json.load(f)
    return json.loads(os.environ.get("GRAPH_STATE", "{}"))


def main():
    state = load_state()
    report = state.get("domain_report")
    report = report if isinstance(report, str) else ""
    attempts = state.get("gate_attempts")
    if not isinstance(attempts, int):
        attempts = 0

    if report.lstrip().startswith(FAULT_MARKER):
        print(json.dumps({}))
        return

    missing = [desc for marker, desc in REQUIRED if marker not in report]
    if not missing:
        print(json.dumps({}))
        return

    if attempts < MAX_RETRIES:
        print(
            json.dumps(
                {
                    "_next": "review_domain",
                    "gate_attempts": attempts + 1,
                    # The rejection is a FORMAT violation; the rejected report is
                    # the leader's own same-tree analysis. Hand it back so the
                    # retry reuses it instead of re-reviewing the slice from
                    # scratch (a full leader-lane re-run to recover a header).
                    "gate_prior_report": (
                        "## YOUR PREVIOUS REPORT (rejected by the completeness gate "
                        "for the missing sections named in MUST DO - it is your own "
                        "analysis of this same diff. REUSE it: re-emit the full, "
                        "corrected report; re-run ONLY checks that are genuinely "
                        "absent below, and never invent content for a check you did "
                        "not run.)\n\n" + report
                    ),
                    "gate_feedback": (
                        "- COMPLETENESS GATE REJECTED your previous report — missing: "
                        + "; ".join(missing)
                        + ". Re-emit the FULL report with every required section "
                        "(mandatory checks are reported even when clean) and end with "
                        "DOMAIN_REVIEW_COMPLETE."
                    ),
                }
            )
        )
        return

    group = state.get("domain_group")
    domain = group.get("domain", "?") if isinstance(group, dict) else "?"
    banner = (
        f"{FAULT_MARKER}COMPLETENESS GATE: this domain report ({domain}) is missing required "
        f"sections after one retry: {'; '.join(missing)}. Treat the missing checks as "
        "NOT DONE, not as clean.\n\n"
    )
    print(json.dumps({"domain_report": banner + report}))


def incoming_report():
    """The domain_report in state, or "" when the state cannot be read."""
    try:
        state = load_state()
    except (OSError, ValueError):
        return ""
    report = state.get("domain_report") if isinstance(state, dict) else None
    return report if isinstance(report, str) else ""


try:
    main()
except Exception as e:  # noqa: BLE001 - a gate crash must never sink the map
    report = incoming_report()
    print(
        json.dumps(
            {
                "domain_report": f"{FAULT_MARKER}completeness gate crashed: {e}\n\n"
                + (report or "(report unavailable)")
            }
        )
    )
