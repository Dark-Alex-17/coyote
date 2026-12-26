#!/usr/bin/env python3
"""Deterministic lane builder for the review gauntlet.

Selection = hard rules (the floor) ∪ LLM additions ∪ caller-forced lanes.
Forcing is ADDITIVE: it can only widen the computed selection — honoring a
forced list as the exact set once dropped the always-on code-review lane in
a live run. Emits one 0-or-1-item list per lane: an empty list makes that
lane's map node run zero branches (map-over-nothing), which IS the skip
mechanism — no dynamic routing anywhere.

The LLM's add_* flags can only ADD lanes. A flag that is false never
removes a lane the hard rules selected.

Unavailable diff signals (malformed spec, git failure) mean the surface is
UNKNOWN — selection degrades WIDER (security on; probe when a recipe
exists), never narrower.

Re-review narrowing is the ONE deterministic, caller-authorized exception:
on a re-review round the caller may assert `settled_lanes` (lanes whose
verdict in the immediately-prior round was green) alongside a
`Re-review delta` range. A settled lane is skipped iff the delta alone
would NOT have selected it under the same hard rules (security: no
attack-surface signals in the delta; probe: no consumer-facing surface;
adversary: delta is docs-only — a fix that touches tests ALWAYS re-runs
adversary, since its whole job is checking the tests prove the criteria)
AND the gauntlet's own round record at the delta's base commit (written by
verdict_gate.py as `<cache>/<repo-id>/gauntlet-rounds/<sha>.json`, see
.shared/cache_root.py) shows that lane green, so the caller's claim is
checked against what the prior round actually recorded.
Everything about it fails open:
unavailable primary or delta signals disable narrowing entirely; a lane
the select_lanes judgment explicitly re-added (add_* flag) is never
narrowed; caller-forced lanes are unioned AFTER narrowing and resurrect
anything; code-review is never narrowed; a lane that was NOT settled
(it found problems last round) always re-runs; a delta base git cannot
resolve, or a round record that is missing or unreadable, means no record,
and the lane runs. Every settled lane that still runs gets a
`settled but NOT narrowed -- <why>` line in lanes_summary.

A re-run pass (retry_gate emitted `retry_lanes`) skips selection: only the
named lanes get an item, stamped with their attempt number, and every other
lane maps over nothing — retry_gate restores their earlier reports.

Fail-closed: a builder crash emits all four lists empty plus a
PIPELINE-FAULT in signals_error — verdict_gate blocks on it and the crash
never kills the graph.
"""

import json
import os
import subprocess
import sys
import time

# State, diffs and reports carry emoji and non-ASCII paths; never decode them
# with the platform default (cp1252 on Windows).
for _stream in (sys.stdin, sys.stdout, sys.stderr):
    if hasattr(_stream, "reconfigure"):
        _stream.reconfigure(encoding="utf-8", errors="replace")

sys.dont_write_bytecode = True
# Under PYTHONSAFEPATH sys.path[0] is not this directory.
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
SHARED_DIR = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", ".shared")
ROUND_KIND = "gauntlet-rounds"
# Each of the round lookup's two git calls, inside the node's 30 s timeout.
GIT_SECS = 10

# A missing helper module or name must still end in the crash stub below, so
# the import error is kept here and raised inside the crash guard by main().
try:
    from report_text import one_line

    helper_import_error = None
except Exception as e:  # noqa: BLE001 - any helper failure must reach the stub
    helper_import_error = e

# Keep in sync with default_lanes.ALIASES — a caller-forced lane must
# canonicalize the same way on the degraded path as it does here.
ALIASES = {
    "code-review": "code-review",
    "code_review": "code-review",
    "code-reviewer": "code-review",
    "adversary": "adversary",
    "adversarial": "adversary",
    "adversarial-review": "adversary",
    "security": "security",
    "security-review": "security",
    "security-reviewer": "security",
    "probe": "probe",
    "usage": "probe",
    "usage-pattern": "probe",
    "usage-pattern-testing": "probe",
}

# Keep in sync with retry_gate.LANES
LANE_KEYS = {
    "code-review": "code_review_items",
    "adversary": "adversary_items",
    "security": "security_items",
    "probe": "probe_items",
}

# Filled by main() so the crash guard can append to an upstream fault
# instead of overwriting it, and keep the first pass's lanes_summary.
crash_context = {"signals_error": "", "lanes_summary": ""}


def load_state():
    if path := os.environ.get("GRAPH_STATE_FILE"):
        with open(path, encoding="utf-8") as f:
            return json.load(f)
    return json.loads(os.environ.get("GRAPH_STATE", "{}"))


def delta_base(spec):
    """The revision a re-review delta starts from: `a` of `a..b` or `a...b`, else the spec itself."""
    for sep in ("...", ".."):
        if sep in spec:
            return spec.split(sep, 1)[0]
    return spec


def round_at(proj, spec):
    """(commit, {lane: green}) of the gauntlet round record at the base of delta `spec`.

    The commit is the full SHA git resolves the base to, or the base as
    written when git cannot resolve it. The lane map is None when there is
    no readable record there."""
    base = delta_base(spec)
    if not base:
        return "(no re-review delta base)", None
    try:
        r = subprocess.run(
            ["git", "-C", proj, "rev-parse", "--verify", "-q", f"{base}^{{commit}}"],
            capture_output=True,
            encoding="utf-8",
            errors="replace",
            timeout=GIT_SECS,
            stdin=subprocess.DEVNULL,
        )
    except (OSError, subprocess.SubprocessError):
        return base, None
    sha = r.stdout.strip()
    if r.returncode != 0 or not sha:
        return base, None
    try:
        if SHARED_DIR not in sys.path:
            sys.path.append(SHARED_DIR)
        import cache_root

        directory = cache_root.kind_dir(proj, ROUND_KIND, timeout=GIT_SECS)
        with open(os.path.join(directory, f"{sha}.json"), encoding="utf-8") as f:
            record = json.load(f)
    except (ImportError, OSError, RuntimeError, subprocess.SubprocessError, ValueError):
        return sha, None
    if not isinstance(record, dict) or record.get("head") != sha or not isinstance(record.get("lanes"), list):
        return sha, None
    return sha, {
        entry["lane"]: entry.get("green") is True
        for entry in record["lanes"]
        if isinstance(entry, dict) and isinstance(entry.get("lane"), str)
    }


def main():
    state = load_state()
    prior = state.get("signals_error")
    crash_context["signals_error"] = prior if isinstance(prior, str) else ""
    # retry_gate's wall-clock budget is measured from this stamp; signals.py
    # is the normal stamper, this is the defensive fallback.
    stamp = {} if state.get("gauntlet_started_at") else {"gauntlet_started_at": time.time()}

    def text(key):
        v = state.get(key)
        return v.strip() if isinstance(v, str) else ""

    crash_context["lanes_summary"] = text("lanes_summary")
    if helper_import_error:
        raise helper_import_error
    retry_lanes = [lane for lane in (state.get("retry_lanes") or []) if lane in LANE_KEYS]
    if retry_lanes:
        attempts = state.get("lane_attempts") or {}
        retried = [(lane, int(attempts.get(lane) or 0) + 1) for lane in retry_lanes]
        note = "- retried: [" + ", ".join(f"{lane} (attempt {n})" for lane, n in retried) + "]"
        summary = text("lanes_summary")
        print(
            json.dumps(
                {
                    **{key: [] for key in LANE_KEYS.values()},
                    **{
                        LANE_KEYS[lane]: [{"lane": lane, "attempt": n}] for lane, n in retried
                    },
                    "lanes_summary": f"{summary}\n{note}" if summary else note,
                    "retry_lanes": [],
                    **stamp,
                }
            )
        )
        return

    forced_raw = state.get("forced_lanes") or []
    forced, unknown = [], []
    for lane in forced_raw:
        canon = ALIASES.get(str(lane).strip().lower())
        (forced.append(canon) if canon else unknown.append(str(lane)))

    reasons = []
    lanes = {"code-review"}
    reasons.append(
        "code-review: always on — the gauntlet is only spawned for non-trivial work"
    )
    if text("plan_context"):
        lanes.add("adversary")
        reasons.append("adversary: a spec/plan/acceptance-criteria context is present")
    if (
        state.get("touches_auth")
        or state.get("touches_deps")
        or state.get("touches_exec")
        or state.get("security_posture") == "hardened"
    ):
        lanes.add("security")
        reasons.append(
            "security: attack-surface signals (auth/deps/exec) or hardened posture"
        )
    if state.get("consumer_surface") and text("probe_context"):
        lanes.add("probe")
        reasons.append(
            "probe: consumer-facing surface changed and a local-run recipe/suite pointer exists"
        )

    # Unavailable signals (malformed diff spec, git failure) = surface UNKNOWN.
    # Degrade WIDER, never narrower — a run without signals once silently
    # dropped the security and probe lanes.
    if text("signals_summary") == "signals unavailable":
        if "security" not in lanes:
            lanes.add("security")
            reasons.append(
                "security: diff signals unavailable — surface unknown, degrading wider"
            )
        if "probe" not in lanes and text("probe_context"):
            lanes.add("probe")
            reasons.append(
                "probe: diff signals unavailable and a local-run recipe/suite pointer "
                "exists — degrading wider"
            )

    # LLM judgment is additive-only.
    llm_why = text("lane_reasons")[:300]
    for flag, lane in (
        ("add_code_review", "code-review"),
        ("add_adversary", "adversary"),
        ("add_security", "security"),
        ("add_probe", "probe"),
    ):
        if state.get(flag) and lane not in lanes:
            if lane == "probe" and not text("probe_context"):
                reasons.append(
                    "probe: requested by lane judgment but skipped — no local-run "
                    "recipe/suite pointer (a probe without one is guaranteed INCONCLUSIVE)"
                )
                continue
            if lane == "adversary" and not text("plan_context"):
                reasons.append(
                    "adversary: requested by lane judgment but skipped — no spec/plan "
                    "to check conformance against"
                )
                continue
            lanes.add(lane)
            reasons.append(f"{lane}: added by lane-selection judgment — {llm_why}")

    # Re-review narrowing: deterministic, caller-authorized, fail-open.
    # Runs AFTER the LLM additions (an explicitly re-added lane is never
    # narrowed) and BEFORE forced lanes (forcing resurrects anything).
    # The settled list is bare lane names only: one token that is not a lane
    # name refuses the whole line, because a half-parsed line (names plus a
    # prose remark) would narrow on the names while the remark goes unread.
    settled = set()
    for lane in state.get("settled_lanes") or []:
        canon = ALIASES.get(str(lane).strip().lower())
        if canon is None:
            reasons.append(
                f"settled lanes ignored: unrecognised token '{lane}' (bare lane names only)"
            )
            settled = set()
            break
        settled.add(canon)
    delta_summary = text("delta_summary")
    delta_ok = bool(delta_summary) and not delta_summary.startswith(
        "delta signals unavailable"
    )
    if settled and delta_ok and text("signals_summary") != "signals unavailable":
        round_sha, round_green = round_at(text("project_dir") or ".", text("rereview_spec"))

        def narrow(lane, touches, why):
            """Skips settled `lane` unless `touches` names what in the delta
            can affect it, the judgment re-added it, or the round record at
            the delta base does not show it green."""
            flag = f"add_{lane.replace('-', '_')}"
            if lane not in lanes or lane not in settled:
                return
            if touches:
                reasons.append(f"{lane}: settled but NOT narrowed -- {touches}")
                return
            if state.get(flag):
                reasons.append(
                    f"{lane}: settled and delta-unaffected, but the lane "
                    "judgment explicitly re-added it -- running"
                )
                return
            if round_green is None:
                reasons.append(f"{lane}: settled but NOT narrowed -- no round record at {round_sha}")
                return
            if not round_green.get(lane):
                reasons.append(
                    f"{lane}: settled but NOT narrowed -- the round at {round_sha} did not record {lane} green"
                )
                return
            lanes.discard(lane)
            reasons.append(
                f"{lane}: SKIPPED (narrowed) -- caller settled it green last "
                f"round, the round at {round_sha} recorded it green, and {why}"
            )

        # Security narrows only on a tests/docs-only delta: a source change
        # with no auth/deps/exec signal can still alter input handling.
        security_touches = [
            name
            for key, name in (
                ("delta_touches_auth", "auth"),
                ("delta_touches_deps", "dependencies"),
                ("delta_touches_exec", "exec"),
            )
            if state.get(key)
        ]
        if not state.get("delta_tests_docs_only"):
            security_touches.insert(0, "files beyond tests and docs")
        if security_touches:
            security_why = "the delta touches " + ", ".join(security_touches)
        elif state.get("security_posture") == "hardened":
            security_why = "the security posture is hardened"
        else:
            security_why = ""
        narrow(
            "security",
            security_why,
            f"the re-review delta ({delta_summary}) is tests/docs-only with no "
            "attack-surface signals",
        )
        narrow(
            "probe",
            "the delta touches a consumer-facing surface" if state.get("delta_consumer_surface") else "",
            f"the re-review delta ({delta_summary}) touches no consumer-facing surface",
        )
        narrow(
            "adversary",
            "" if state.get("delta_docs_only") else "the delta touches files beyond docs",
            f"the re-review delta ({delta_summary}) is docs-only — the "
            "always-on code-review lane still reviews doc changes",
        )
        if "code-review" in settled:
            reasons.append("code-review: never narrowed — always-on floor")
    elif settled and not delta_ok:
        reasons.append(
            "narrowing requested (settled lanes) but no usable re-review delta — "
            f"fail-open, full selection runs ({delta_summary or 'no delta range given'})"
        )
    elif settled:
        reasons.append(
            "narrowing requested (settled lanes) but primary diff signals are "
            "unavailable — fail-open, selection stays widened"
        )

    # Caller-forced lanes are ADDITIVE: they widen the computed selection,
    # never replace it. (Honoring them as the exact set dropped code-review —
    # documented as always-on — and adversary in a live run.) Forcing also
    # bypasses the context guards above: the caller demanded the lane, so it
    # runs, with the expectation named in the summary.
    if forced:
        newly = sorted(set(forced) - lanes)
        lanes |= set(forced)
        reasons.append(
            f"forced lanes (additive): {sorted(set(forced))}"
            + (f" — newly added: {newly}" if newly else " — all already selected")
        )
        if "probe" in forced and not text("probe_context"):
            reasons.append(
                "probe: forced without a local-run recipe/suite pointer — expect INCONCLUSIVE"
            )
        if "adversary" in forced and not text("plan_context"):
            reasons.append(
                "adversary: forced without spec/plan context — it fails closed "
                "(DIVERGES) without extractable criteria"
            )

    if unknown:
        reasons.append(f"ignored unknown forced lane name(s): {unknown}")

    # A degraded lane selection (default_lanes fallback) must survive into the
    # final report; lanes_summary is the only channel this script doesn't
    # overwrite silently.
    degraded = text("lanes_degraded")
    if degraded:
        reasons.insert(0, degraded)

    print(
        json.dumps(
            {
                "code_review_items": [{"lane": "code-review"}] if "code-review" in lanes else [],
                "adversary_items": [{"lane": "adversary"}] if "adversary" in lanes else [],
                "security_items": [{"lane": "security"}] if "security" in lanes else [],
                "probe_items": [{"lane": "probe"}] if "probe" in lanes else [],
                # Each reason is folded before the join: the gate reads one
                # bullet per line, and a reason may carry model-written text.
                "lanes_summary": "\n".join(f"- {one_line(r)}" for r in reasons),
                **stamp,
            }
        )
    )


try:
    main()
except Exception as e:  # noqa: BLE001 — a builder crash must never kill the graph
    error = " ".join(str(e).splitlines()) if helper_import_error else one_line(e)
    fault = f"PIPELINE-FAULT: lane builder crashed \u2014 {error}; no lanes were run"
    if crash_context["signals_error"]:
        fault = f"{crash_context['signals_error']}; {fault}"
    print(
        json.dumps(
            {
                "code_review_items": [],
                "adversary_items": [],
                "security_items": [],
                "probe_items": [],
                "lanes_summary": crash_context["lanes_summary"],
                "signals_error": fault,
            }
        )
    )
