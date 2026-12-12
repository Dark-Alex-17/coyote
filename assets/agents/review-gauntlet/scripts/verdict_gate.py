#!/usr/bin/env python3
"""Deterministic verdict gate for the review gauntlet.

Parses each configured lane's verdict SENTINEL with a regex — no LLM
re-reads, no judgment. The gate's hard rules:

  - a missing sentinel is a LANE FAILURE and blocks — never a pass;
  - a non-string lane result (the map collected an object instead of the
    lane's rendered text) blocks — it cannot carry a sentinel;
  - a PIPELINE-FAULT lane result (the lane's agent died after retries;
    detected only when the report IS the lane_fault.py marker or
    retry_gate.py's no-report marker, i.e. it STARTS with it — a real
    review merely quoting the marker flows to the normal rules) or a
    PIPELINE-FAULT in signals_error (builder/parse fault) blocks — a
    degraded pipeline is never a pass;
  - a code-review lane whose OWN verdict line records a pipeline fault
    (code-reviewer's verdict.py / render.py degraded-run wording) blocks —
    the nested graph completed, but with a dead domain lane, verifier, or
    synthesis behind it, so its critical count is not trustworthy; facts.py's
    empty-diff and caller-list faults land here the same way;
  - an adversary lane whose OWN header line (the line directly under its
    sentinel) records a degraded run — a pipeline fault, died criterion
    checks, or its verdict script's crash stub — blocks as a PIPELINE-FAULT,
    not as a DIVERGES finding: the nested graph completed with a dead stage
    behind it, so its verdict is not a judgment on the code;
  - an adversary DIVERGES verdict blocks with the adversary's own numbered
    complaints (the column-0 items under its `Complaints:` line, each read
    whole whatever line boundaries its model-written fields carry), one
    blocker each, so a fix round can act on them: at most
    ADVERSARY_COMPLAINTS_MAX, each clipped to ADVERSARY_COMPLAINT_CHARS, the
    rest folded into one line naming every remaining complaint's head; a
    report without that block keeps one generic DIVERGES blocker;
  - a non-zero critical count in the code-review report blocks regardless
    of the lane's own verdict line — derived from render.py's deterministic
    summary line (`*Reviewed N files, found X critical, …*`); the raw 🔴
    count is used only when that summary line is missing;
  - a code-review lane whose OWN verdict line opens its reason with
    `review incomplete:` (finding verification failed as a whole) is an
    incomplete review: the row blocks and the lane is named on the
    GAUNTLET_REVIEW_INCOMPLETE: machine line. Its unverified findings keep
    their stated severity, so an unverified 🔴 is in the critical count and
    blocks like any other; single unverified findings add an attention line;
  - a code-review lane whose OWN verdict line opens its reason with
    `nothing reviewed:` (only generated or binary files changed) blocks as
    a plain blocker, not a fault: a re-run reviews nothing either;
  - NEEDS-HUMAN without 🔴 passes but is surfaced as attention required;
  - a code-review report whose line directly under its first verdict line
    names faulted context sub-lanes (render.py's `Degraded lanes:` line)
    turns an otherwise green row into DEGRADED and emits the
    GAUNTLET_DEGRADED: machine line; it never blocks on its own, a BLOCKED
    row names the lanes in its detail, and a DEGRADED row is not green in
    the round record, so a later re-review never settles it;
  - probe INCONCLUSIVE blocks with an ENVIRONMENT note — it is never
    treated as PASS or FAIL (fix the environment per the plan's local-run
    recipe, then re-run);
  - a PIPELINE-FAULT lane row carries its attempt count (` ×N`) when retry_gate
    re-ran it, so the reader can tell a first-pass death from an exhausted
    retry budget;
  - the mechanical `debris` row (debris_lint.py's non-ASCII punctuation and
    planning-vocabulary findings over the added lines) blocks on any hit and
    on findings it cannot render: the gate itself reads only `null` and `[]`
    as no findings, so every other value goes to the shared module's
    classify_findings and anything it does not classify as hits -- a
    non-list (falsy ones such as `""`, `0` or `false` included, which
    classify_findings alone would call empty) or a list carrying non-dict
    items -- is malformed; a crashed lint, or a shared module that cannot
    be imported when there are findings to render, blocks as a
    PIPELINE-FAULT and names `debris` on the GAUNTLET_REVIEW_INCOMPLETE:
    machine line;
  - an incomplete review — lanes retry_gate gave up on (review_incomplete)
    or a pipeline-level fault (reported under the `pipeline` pseudo-lane) —
    emits the GAUNTLET_REVIEW_INCOMPLETE: machine line and a "Review
    incomplete" section: that is a fault to re-run, never a code finding.
    Every lane named in review_incomplete is forced to a BLOCKED row, so a
    restored earlier report can never turn an incomplete review into a
    pass: a non-empty machine line structurally implies GAUNTLET: BLOCKED.
    Malformed review_incomplete bookkeeping (not a list, or non-str
    entries) is itself recorded as a `pipeline` fault, never dropped;
  - the gate itself must never crash into a silent pass: any internal
    error emits GAUNTLET: BLOCKED naming the error, with the pipeline
    marked incomplete.

When signals.py recorded the worktree tree before the lanes and the probe
lane ran, the paths that differ from the tree after them end the header in a
`## Probe-written tests` section: a bare `- <path>` only for an added path the
probe report names, `- other:` and `- deleted:` for the rest, and
`- unavailable: <reason>` when either tree could not be computed or the list
is capped. Without a probe lane nothing is written, so the report is the same
as before the trees were recorded. The section never affects the verdict.

At `verification_tier` final the gate also needs a green finalize record for
the tree signals.py recorded before the lanes ran, as finalize_check.sh left
it in full_suite_record: a missing, other-tree, red or unavailable record
adds a `FULL-SUITE RECORD MISSING|RED|UNAVAILABLE: <detail>` blocker and a
BLOCKED `full-suite` row, whatever the lanes said. An empty or `round` tier
adds nothing, and any other value blocks as a PIPELINE-FAULT and names
`pipeline` on the GAUNTLET_REVIEW_INCOMPLETE: line. A record that is absent
or unreadable means finalize_check never finished, so `full-suite` is named
there too; a red, other-tree or unavailable record is a blocker only.

Every run whose state names a project_dir also writes its lane table to
`<cache>/<repo-id>/gauntlet-rounds/<HEAD sha>.json` (.shared/cache_root.py),
atomically: each row's lane, status as `verdict`, detail and `green` (a
GREEN or GREEN (attention) row), plus the run's verdict, tier and time.
build_items.py narrows a settled lane on a later re-review only when the
record at the delta's base shows it green. A record that cannot be written
changes no verdict; the report says so, and the next re-review runs its
settled lanes.
"""

import json
import os
import re
import subprocess
import sys
import tempfile
import time

# State, diffs and reports carry emoji and non-ASCII paths; never decode them
# with the platform default (cp1252 on Windows).
for _stream in (sys.stdin, sys.stdout, sys.stderr):
    if hasattr(_stream, "reconfigure"):
        _stream.reconfigure(encoding="utf-8", errors="replace")

sys.dont_write_bytecode = True
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", ".shared"))
# Under PYTHONSAFEPATH sys.path[0] is not this directory; report_text must
# still resolve here, ahead of anything of the same name in .shared.
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

# A missing helper module or name must still end in the BLOCKED stub below,
# so the import error is kept here and raised inside the crash guard by main().
try:
    from report_text import one_line, table_cell

    helper_import_error = None
except Exception as e:  # noqa: BLE001 - any helper failure must reach the stub
    helper_import_error = e

# Duplicated verbatim in the sibling gate script — the two copies must stay identical.
ADVERSARY_DEGRADED_HEADER = re.compile(
    r"Criteria: .*("
    r"degraded run: pipeline fault recorded"
    r"|degraded run: \d+ criterion check\(s\) died"
    r"|verdict computation error:"
    r")"
)


def load_state():
    if path := os.environ.get("GRAPH_STATE_FILE"):
        with open(path, encoding="utf-8") as f:
            return json.load(f)
    return json.loads(os.environ.get("GRAPH_STATE", "{}"))


def adversary_degraded(report):
    # The adversary's verdict.py emits its degraded-run header on the line
    # directly under the FIRST sentinel; anchoring there keeps a report that
    # merely quotes the wording later (observations, complaints) a real verdict.
    lines = report.splitlines()
    for i, ln in enumerate(lines):
        if re.search(r"ADVERSARIAL_REVIEW:\s*(CONFORMS|DIVERGES)", ln):
            nxt = lines[i + 1] if i + 1 < len(lines) else ""
            return bool(ADVERSARY_DEGRADED_HEADER.match(nxt))
    return False


# CONTRACT: code-reviewer/render.py emits this line.
DEGRADED_LANES_LINE = re.compile(
    r"Degraded lanes: (.+) -- faulted; their context is missing from this review"
)


def code_review_degraded(report):
    """The sub-lane names on code-reviewer's `Degraded lanes:` line, read only
    directly under the first verdict line (render.py emits it there, before
    any model-written text), or [] when that line is absent. A line that opens
    with `Degraded lanes:` but has drifted from the contract wording reads as
    the generic `aux` lane, never as clean. Split on `\\n` only, the boundary
    render.py joins on, so another line-boundary character inside the verdict
    reason cannot move the anchor."""
    lines = [ln[:-1] if ln.endswith("\r") else ln for ln in report.split("\n")]
    for i, ln in enumerate(lines):
        if ln.startswith("**Verdict: "):
            nxt = lines[i + 1] if i + 1 < len(lines) else ""
            m = DEGRADED_LANES_LINE.fullmatch(nxt)
            if m:
                return [n.strip() for n in m.group(1).split(",") if n.strip()] or ["aux"]
            return ["aux"] if nxt.startswith("Degraded lanes:") else []
    return []


def selection_lines(summary):
    # build_items writes one `- ` bullet per reason; a continuation line from
    # any other writer joins the item above it instead of starting a line,
    # and a leading non-bullet line gets the bullet so no line starts bare.
    items = []
    for line in summary.splitlines():
        if line.startswith("- "):
            items.append(line[2:])
        elif line.strip() and items:
            items[-1] += " " + line
        elif line.strip():
            items.append(line)
    folded = (one_line(text) for text in items)
    return ["- " + text for text in folded if text]


# A DIVERGES verdict hands the fixer the adversary's own numbered complaints, each a blocker line of its own,
# clipped so one runaway complaint cannot swamp the Blockers section; past the cap, the rest go on one line as heads.
ADVERSARY_COMPLAINTS_MAX = 8
ADVERSARY_COMPLAINT_CHARS = 600
ADVERSARY_OVERFLOW_HEAD_CHARS = 120
# The sections adversary/scripts/verdict.py renders after its complaints,
# each after a blank line. Exact names, so a model-written field holding a
# blank line and a line ending in `:` stays inside its complaint.
SECTIONS_AFTER_COMPLAINTS = (
    "Non-blocking observations:",
    "Met criteria (evidence):",
    "Verification runs:",
)


def adversary_complaints(report):
    """The column-0 numbered items under the adversary's `Complaints:` line,
    in order, each with its continuation lines joined.

    The report is split on `\\n` only: an item's fields are model text and may
    carry any other line-boundary character or a blank line. An item runs
    until a line that opens the NEXT number (so a field line opening with
    that exact number does start a new item), or until a blank line followed
    by one of SECTIONS_AFTER_COMPLAINTS."""
    lines = [ln[:-1] if ln.endswith("\r") else ln for ln in report.split("\n")]
    start = next((i + 1 for i, ln in enumerate(lines) if ln.strip() == "Complaints:"), None)
    body = lines[start:] if start is not None else []
    items, number = [], None
    for k, ln in enumerate(body):
        m = re.match(r"(\d+)\.\s+(.*)", ln)
        if m and (number is None or int(m.group(1)) == number + 1):
            number = int(m.group(1))
            items.append(m.group(2).strip())
        elif not items:
            break
        elif not ln.strip():
            nxt = next((b for b in body[k + 1 :] if b.strip()), None)
            if nxt is None or nxt.strip() in SECTIONS_AFTER_COMPLAINTS:
                break
        else:
            items[-1] += " " + ln.strip()
    return [one_line(c) for c in items if c.strip()]


def clip(text, limit):
    return text if len(text) <= limit else text[: limit - 3].rstrip() + "..."


def adversary_divergence_blockers(report):
    complaints = adversary_complaints(report)
    if not complaints:
        return ["adversary: DIVERGES -- the implementation does not conform to the plan"]
    out = [
        f"adversary: DIVERGES -- complaint {i}: {clip(c, ADVERSARY_COMPLAINT_CHARS)}"
        for i, c in enumerate(complaints[:ADVERSARY_COMPLAINTS_MAX], 1)
    ]
    if len(complaints) > ADVERSARY_COMPLAINTS_MAX:
        rest = complaints[ADVERSARY_COMPLAINTS_MAX:]
        heads = "; ".join(clip(c, ADVERSARY_OVERFLOW_HEAD_CHARS) for c in rest)
        out.append(f"adversary: DIVERGES -- {len(rest)} more complaint(s): {heads}")
    return out


PROBE_TREE_ITEMS_MAX = 50
TIERS = ("", "round", "final")
FULL_SUITE_STATUSES = ("green", "red", "unavailable", "missing")
ROUND_KIND = "gauntlet-rounds"
ROUND_VERSION = 1
GREEN_ROWS = ("GREEN", "GREEN (attention)")
# Each of the round record's two git calls; the node timeout budgets both.
GIT_SECS = 10


def write_round_record(state, rows, verdict, tier):
    """Writes this run's lane table for the HEAD of state's project_dir; returns
    why nothing was written, or "" when it was written or there is no project_dir."""
    proj = state.get("project_dir")
    if not isinstance(proj, str) or not proj.strip():
        return ""
    try:
        r = subprocess.run(
            ["git", "-C", proj, "rev-parse", "--verify", "-q", "HEAD^{commit}"],
            capture_output=True,
            encoding="utf-8",
            errors="replace",
            timeout=GIT_SECS,
            stdin=subprocess.DEVNULL,
        )
        head = r.stdout.strip()
        if r.returncode != 0 or not head:
            return f"git could not resolve HEAD in {proj}"
        import cache_root

        directory = cache_root.kind_dir(proj, ROUND_KIND, create=True, timeout=GIT_SECS)
        record = {
            "version": ROUND_VERSION,
            "head": head,
            "tier": tier,
            "verdict": verdict,
            "recorded_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "lanes": [
                {"lane": lane, "verdict": status, "detail": detail, "green": status in GREEN_ROWS}
                for lane, (status, detail) in rows.items()
            ],
        }
        fd, tmp = tempfile.mkstemp(prefix=".round-", dir=directory)
        try:
            with os.fdopen(fd, "w", encoding="utf-8") as f:
                json.dump(record, f, indent=2)
            os.replace(tmp, os.path.join(directory, f"{head}.json"))
        finally:
            if os.path.exists(tmp):
                os.unlink(tmp)
    except (ImportError, OSError, RuntimeError, subprocess.SubprocessError, ValueError) as e:
        return one_line(e)
    return ""


def full_suite_check(state):
    """(status, detail, unfinished) of the finalize record for the tree recorded
    before the lanes; unfinished when finalize_check left no readable record."""
    record = state.get("full_suite_record")
    if not isinstance(record, dict) or record.get("status") not in FULL_SUITE_STATUSES:
        return "missing", "the finalize check did not finish, so no record was looked up or written", True
    before = state.get("review_tree_before") or ""
    if not before:
        return (
            "missing",
            state.get("review_tree_error") or "the worktree tree before the lanes was not recorded",
            False,
        )
    status = record["status"]
    detail = record.get("detail") if isinstance(record.get("detail"), str) else ""
    if record.get("tree") != before:
        other = record.get("tree") or "no tree"
        mismatch = f"the record is for {other}, not the reviewed tree {before}"
        detail = f"{detail}; {mismatch}" if detail else mismatch
        return ("missing" if status == "green" else status), detail, False
    return status, detail, False


def tree_change_lines(state, probe_report):
    """The `## Probe-written tests` lines for a review the probe lane ran in.

    `- <path>` only for a path added during the review that the probe
    report names; `- deleted: <path>` per removed path; `- other: <path>`
    for every other change, so a file another lane wrote is never taken
    for a probe test. One `- unavailable:` line when either tree could not
    be computed, and one more past PROBE_TREE_ITEMS_MAX listed items. []
    when no probe lane ran, nothing changed, or signals recorded no
    before-tree key."""
    if probe_report is None or "review_tree_before" not in state:
        return []
    before = state.get("review_tree_before") or ""
    try:
        if not before:
            raise RuntimeError(
                state.get("review_tree_error") or "the worktree tree before the lanes was not recorded"
            )
        from review_tree import tree_changes, worktree_tree

        proj = state.get("project_dir") or "."
        try:
            import debris

            excludes = debris.parse_excludes(state.get("debris_exclude"))
        except Exception:  # noqa: BLE001 - the debris row reports a bad value or a missing module
            excludes = []
        changes = tree_changes(proj, before, worktree_tree(proj), excludes)
    except Exception as e:  # noqa: BLE001 - reported in the section, never a crash
        return [f"- unavailable: {one_line(e)}"]
    lines = []
    for status, path in changes:
        if status == "D":
            lines.append(f"- deleted: {one_line(path)}")
        elif status == "A" and path in probe_report:
            lines.append(f"- {one_line(path)}")
        else:
            lines.append(f"- other: {one_line(path)}")
    if len(lines) > PROBE_TREE_ITEMS_MAX:
        rest = len(lines) - PROBE_TREE_ITEMS_MAX
        lines = lines[:PROBE_TREE_ITEMS_MAX] + [f"- unavailable: {rest} more changed paths not listed"]
    return lines


def main():
    if helper_import_error:
        raise helper_import_error
    state = load_state()
    blockers, attention, reports = [], [], []
    rows = {}
    # lane -> the "Review incomplete" line for a lane that completed with a
    # verdict but reported its own review as incomplete, or for full-suite
    # when the finalize check never finished.
    incomplete_detail = {}
    malformed = set()
    degraded_line = ""
    degraded_suffix = {}
    lane_attempts = state.get("lane_attempts")
    if not isinstance(lane_attempts, dict):
        lane_attempts = {}

    def lane_report(key):
        arr = state.get(key) or []
        if not arr:
            return None
        item = arr[0]
        if isinstance(item, str):
            return item
        malformed.add(key)
        return json.dumps(item)

    def record(lane, status, detail=""):
        rows[lane] = (status, detail)

    def attempt_count(lane):
        try:
            return int(lane_attempts.get(lane) or 0)
        except (TypeError, ValueError):
            return 0

    def attempts_suffix(lane):
        n = attempt_count(lane)
        return f" ×{n}" if n > 1 else ""

    def fault_excerpt(report):
        line = next(
            (ln for ln in report.splitlines() if "PIPELINE-FAULT:" in ln), report
        )
        return line.strip()[:200]

    def is_lane_fault(report):
        # A genuine lane fault is the ENTIRE report — the lane_fault.py marker
        # or retry_gate.py's no-report marker — which always begins with
        # "PIPELINE-FAULT:". Matching the marker anywhere would let a real
        # review that merely QUOTES it bypass 🔴 counting and sentinel
        # parsing.
        return report.strip().startswith("PIPELINE-FAULT:")

    def lane_fault_blocker(lane, report):
        blockers.append(
            f"{lane}: PIPELINE-FAULT — the lane failed after retries and produced "
            f"no verdict; a degraded lane is never a pass ({fault_excerpt(report)})"
        )
        record(lane, "BLOCKED", f"PIPELINE-FAULT (lane failed{attempts_suffix(lane)})")

    def malformed_blocker(lane, report):
        blockers.append(f"{lane}: malformed lane result (non-string item) — never a pass")
        record(lane, "BLOCKED", "malformed lane result (non-string)")
        reports.append((lane, report))

    # --- code-review ------------------------------------------------------
    cr = lane_report("code_review_results")
    if cr is None:
        record("code-review", "SKIPPED", "not selected")
    elif "code_review_results" in malformed:
        malformed_blocker("code-review", cr)
    elif is_lane_fault(cr):
        lane_fault_blocker("code-review", cr)
        reports.append(("code-review", cr))
    else:
        reports.append(("code-review", cr))
        m = re.search(r"Verdict:\**\s*\**\s*(MERGE-READY|NEEDS-HUMAN)", cr)
        # code-reviewer's verdict.py forces NEEDS-HUMAN on its own internal
        # faults; render.py emits that as `**Verdict: NEEDS-HUMAN** — <reason>`
        # (CONTRACT comments at both emitters). Scoped to the FIRST rendered
        # verdict line — render.py emits it before any finding body — so a
        # finding that quotes the wording cannot trip it.
        verdict_line = re.search(r"^\*\*Verdict: .*$", cr, re.MULTILINE)
        m_fault = verdict_line and re.search(
            r"^\*\*Verdict: NEEDS-HUMAN\*\* — .*"
            r"(pipeline fault\(s\) recorded|PIPELINE-FAULT:|report rendering error)",
            verdict_line.group(0),
        )
        # Same quoted-marker class as the PIPELINE-FAULT prefix anchoring: a
        # 🔴 quoted inside finding text or a Changes-table row is not a
        # finding. render.py's summary line is the authoritative count; the
        # raw count is the fail-closed fallback when that line is absent. The
        # LAST match wins: render.py emits the line after every finding body,
        # so a quoted look-alike earlier in the report cannot shadow it. The
        # pattern is the FULL shape of render.py's line (CONTRACT comment
        # there) so a partial look-alike in LLM-authored text never matches.
        sums = re.findall(
            r"^\*Reviewed \d+ files, found (\d+) critical, \d+ warnings, \d+ suggestions, "
            r"\d+ nitpicks \(\d+ deferred by quality bar\)\*$",
            cr,
            re.MULTILINE,
        )
        reds = int(sums[-1]) if sums else cr.count("🔴")
        # CONTRACT: code-reviewer/verdict.py. Verification that failed as a
        # whole OPENS the reason with "review incomplete:" and is an
        # incomplete review. Unverified findings keep their stated severity,
        # so an unverified 🔴 is already in `reds`; single unverified findings
        # add an attention line. Same first-verdict-line scoping as the fault
        # anchor.
        line = verdict_line.group(0) if verdict_line else ""
        m_incomplete = re.search(
            r"^\*\*Verdict: NEEDS-HUMAN\*\* \u2014 review incomplete: finding verification "
            r"failed, (\d+) finding",
            line,
        )
        m_unverified = re.search(r"(\d+) finding\(s\) unverified, kept at their stated severity", line)
        # CONTRACT: code-reviewer/verdict.py opens the reason with this when
        # only generated or binary files changed. Not a fault wording, so
        # retry_gate.py never re-runs the lane for it.
        m_nothing = re.search(r"^\*\*Verdict: NEEDS-HUMAN\*\* \u2014 nothing reviewed: (.*)$", line)
        if m_incomplete:
            n_unverified = m_incomplete.group(1)
            incomplete_detail["code-review"] = (
                f"code-review: finding verification failed; {n_unverified} unverified "
                "finding(s) are kept at their stated severity in the lane report"
            )
            blockers.append(
                "code-review: review incomplete \u2014 finding verification failed; "
                f"{n_unverified} unverified finding(s) are kept at their stated severity in the "
                "lane report"
            )
        elif m_unverified:
            attention.append(
                f"code-review: {m_unverified.group(1)} unverified finding(s) kept at their "
                "stated severity; check each one against the code"
            )
        if m_fault:
            blockers.append(
                "code-review: the lane reported an internal PIPELINE-FAULT "
                "(degraded review) — a degraded lane is never a pass"
            )
        if reds:
            blockers.append(
                f"code-review: {reds} 🔴 CRITICAL finding(s) — fix before claiming done"
            )
        if m_nothing and not (m_fault or m_incomplete or reds):
            blockers.append(
                f"code-review: nothing reviewed ({m_nothing.group(1)}); a review of no "
                "files is never a pass"
            )
        suffix = attempts_suffix("code-review")
        if m_fault and reds:
            record("code-review", "BLOCKED", f"PIPELINE-FAULT (degraded lane{suffix}); {reds} 🔴")
        elif m_fault:
            record("code-review", "BLOCKED", f"PIPELINE-FAULT (degraded lane{suffix})")
        elif m_incomplete and reds:
            record("code-review", "BLOCKED", f"review incomplete (verification); {reds} 🔴")
        elif m_incomplete:
            record("code-review", "BLOCKED", "review incomplete (verification)")
        elif reds:
            record("code-review", "BLOCKED", f"{reds} 🔴 finding(s)")
        elif m_nothing:
            record("code-review", "BLOCKED", f"nothing reviewed: {m_nothing.group(1)}")
        elif m and m.group(1) == "MERGE-READY":
            record("code-review", "GREEN", "MERGE-READY")
        elif m:
            attention.append(
                "code-review: NEEDS-HUMAN — see the lane report's "
                "'Human attention required' section"
            )
            unverified_note = (
                f"; {m_unverified.group(1)} unverified finding(s)" if m_unverified else ""
            )
            record("code-review", "GREEN (attention)", f"NEEDS-HUMAN, no 🔴{unverified_note}")
        else:
            blockers.append(
                "code-review: no Review Verdict sentinel found — the lane failed; "
                "a missing verdict is never a pass"
            )
            record("code-review", "BLOCKED", "missing verdict sentinel")
        degraded = code_review_degraded(cr)
        if degraded:
            names = one_line(", ".join(degraded))
            degraded_suffix["code-review"] = f"; degraded: {names}"
            status, detail = rows["code-review"]
            record(
                "code-review",
                "DEGRADED" if status in GREEN_ROWS else status,
                f"{detail}{degraded_suffix['code-review']}",
            )
            attention.append(
                f"code-review: sub-lane(s) {names} faulted -- their context is missing "
                "from this review"
            )
            degraded_line = f"\nGAUNTLET_DEGRADED: code-review ({names})"

    # --- adversary --------------------------------------------------------
    adv = lane_report("adversary_results")
    if adv is None:
        record("adversary", "SKIPPED", "not selected")
    elif "adversary_results" in malformed:
        malformed_blocker("adversary", adv)
    elif is_lane_fault(adv):
        lane_fault_blocker("adversary", adv)
        reports.append(("adversary", adv))
    else:
        reports.append(("adversary", adv))
        m = re.search(r"ADVERSARIAL_REVIEW:\s*(CONFORMS|DIVERGES)", adv)
        if adversary_degraded(adv):
            blockers.append(
                "adversary: PIPELINE-FAULT — degraded run, pipeline fault recorded "
                "inside the adversary; a degraded lane is never a pass"
            )
            record(
                "adversary",
                "BLOCKED",
                f"PIPELINE-FAULT (degraded lane{attempts_suffix('adversary')})",
            )
        elif m and m.group(1) == "CONFORMS":
            record("adversary", "GREEN", "CONFORMS")
        elif m:
            blockers.extend(adversary_divergence_blockers(adv))
            record("adversary", "BLOCKED", "DIVERGES")
        else:
            blockers.append(
                "adversary: no ADVERSARIAL_REVIEW sentinel found — lane failed; never a pass"
            )
            record("adversary", "BLOCKED", "missing verdict sentinel")

    # --- security ---------------------------------------------------------
    sec = lane_report("security_results")
    if sec is None:
        record("security", "SKIPPED", "not selected")
    elif "security_results" in malformed:
        malformed_blocker("security", sec)
    elif is_lane_fault(sec):
        lane_fault_blocker("security", sec)
        reports.append(("security", sec))
    else:
        reports.append(("security", sec))
        # The security reviewer closes its report with the sentinel on its
        # own line; a body that quotes "SECURITY_REVIEW: FAIL" while explaining
        # the rule must not outrank that closing line, so the LAST whole-line
        # match wins. Same literal as retry_gate.SENTINELS (cross-pinned).
        verdicts = re.findall(r"^SECURITY_REVIEW:\s*(PASS|FAIL)\s*$", sec, re.M)
        if verdicts and verdicts[-1] == "PASS":
            record("security", "GREEN", "PASS")
        elif verdicts:
            blockers.append("security: SECURITY_REVIEW: FAIL — exploitable finding(s)")
            record("security", "BLOCKED", "FAIL")
        else:
            blockers.append(
                "security: no SECURITY_REVIEW sentinel found — lane failed; never a pass"
            )
            record("security", "BLOCKED", "missing verdict sentinel")

    # --- probe ------------------------------------------------------------
    pb = lane_report("probe_results")
    if pb is None:
        record("probe", "SKIPPED", "not selected")
    elif "probe_results" in malformed:
        malformed_blocker("probe", pb)
    elif is_lane_fault(pb):
        lane_fault_blocker("probe", pb)
        reports.append(("probe", pb))
    else:
        reports.append(("probe", pb))
        verdicts = re.findall(r"^USAGE_PROBE:\s*(PASS|FAIL|INCONCLUSIVE)\s*$", pb, re.M)
        if verdicts and verdicts[-1] == "PASS":
            record("probe", "GREEN", "PASS")
        elif verdicts and verdicts[-1] == "FAIL":
            blockers.append("probe: USAGE_PROBE: FAIL — observed behavior contradicts the contract")
            record("probe", "BLOCKED", "FAIL")
        elif verdicts:
            blockers.append(
                "probe: INCONCLUSIVE — the ENVIRONMENT could not be established; this is "
                "not a code verdict. Follow the plan's local-run recipe to fix the "
                "environment and re-run. INCONCLUSIVE is never treated as PASS or FAIL."
            )
            record("probe", "BLOCKED", "INCONCLUSIVE (environment)")
        else:
            blockers.append(
                "probe: no USAGE_PROBE sentinel found — lane failed; never a pass"
            )
            record("probe", "BLOCKED", "missing verdict sentinel")

    # --- debris -----------------------------------------------------------
    debris_error = state.get("debris_error")
    debris_faulted = isinstance(debris_error, str) and bool(debris_error.strip())
    findings = state.get("debris_findings")
    debris_summary = state.get("debris_summary")
    debris_incomplete = None
    if debris_faulted:
        debris_incomplete = debris_error.strip()
        blockers.append(f"debris: PIPELINE-FAULT -- {debris_incomplete} -- never a pass")
        record("debris", "BLOCKED", "PIPELINE-FAULT (debris lint crashed)")
    elif findings is None or findings == []:
        if isinstance(debris_summary, str) and debris_summary.strip():
            record("debris", "GREEN", debris_summary.strip())
        else:
            record("debris", "SKIPPED", "lint did not run")
    else:
        # Anything but the lint's own "nothing found" shapes, a falsy
        # non-list (`""`, `0`, `false`) included, lands here. Imported only
        # when there is something to render, so an unresolvable `.shared`
        # degrades this row instead of collapsing the whole gate.
        try:
            import debris
        except ImportError as e:
            debris_incomplete = f"lint module unavailable: {e}"
            blockers.append(f"debris: PIPELINE-FAULT -- {debris_incomplete} -- never a pass")
            record("debris", "BLOCKED", "lint module unavailable")
        else:
            kind, n = debris.classify_findings(findings)
            if kind == "hits":
                blockers.extend(f"debris: {line}" for line in debris.render(findings))
                detail = f"{n} hit(s)"
                if isinstance(debris_summary, str) and debris_summary.strip():
                    detail = f"{detail}; {debris_summary.strip()}"
                record("debris", "BLOCKED", detail)
            else:
                # A shape the lint never emits is a pipeline fault, not a
                # coder finding: the lane is incomplete, not merely red.
                shape = f"{n} non-dict item(s)" if isinstance(findings, list) else "non-list"
                debris_incomplete = f"malformed debris_findings ({shape})"
                blockers.append(f"debris: PIPELINE-FAULT -- {debris_incomplete} -- never a pass")
                record("debris", "BLOCKED", f"malformed findings ({shape})")

    tier = state.get("verification_tier") or ""
    tier_fault = None
    if tier not in TIERS:
        tier_fault = f"PIPELINE-FAULT -- verification_tier {tier!r} is not '', round or final"
        blockers.append(f"pipeline: {tier_fault} -- never a pass")
        record("full-suite", "BLOCKED", "unknown verification_tier")
    elif tier == "final":
        status, detail, unfinished = full_suite_check(state)
        if status == "green":
            record("full-suite", "GREEN", detail)
        else:
            blockers.append(f"FULL-SUITE RECORD {status.upper()}: {detail}")
            record("full-suite", "BLOCKED", f"finalize record {status}")
            if unfinished:
                incomplete_detail["full-suite"] = f"full-suite: {detail}"

    # retry_gate restores an exhausted lane's LAST report, which may be an
    # earlier clean verdict — an incomplete lane must block regardless of
    # what its row parsed to.
    declared = state.get("review_incomplete")
    incomplete = set()
    malformed_bookkeeping = None
    if isinstance(declared, list):
        incomplete = {name for name in declared if isinstance(name, str)}
        if any(not isinstance(name, str) for name in declared):
            malformed_bookkeeping = repr(declared)[:80]
    elif declared is not None:
        malformed_bookkeeping = repr(declared)[:80]
    if debris_incomplete is not None:
        incomplete.add("debris")
    if tier_fault is not None:
        incomplete.add("pipeline")
    incomplete.update(incomplete_detail)
    for lane in sorted(incomplete - {"pipeline"}):
        if rows.get(lane, ("", ""))[0] == "BLOCKED":
            continue
        after = f" after {n} attempt(s)" if (n := attempt_count(lane)) else ""
        blockers.append(
            f"{lane}: review incomplete{after} — the lane never produced a usable verdict"
        )
        record(lane, "BLOCKED", f"review incomplete{after}{degraded_suffix.get(lane, '')}")

    # A gauntlet-level fault (build_items crash, dead parse stage) means the
    # lanes above were never built — SKIPPED rows alone must not read as PASS.
    signals_error = state.get("signals_error")
    pipeline_fault = isinstance(signals_error, str) and "PIPELINE-FAULT:" in signals_error
    if pipeline_fault:
        blockers.append(f"pipeline: {signals_error}")
        incomplete.add("pipeline")
    if malformed_bookkeeping is not None:
        blockers.append(
            "pipeline: PIPELINE-FAULT — malformed review_incomplete bookkeeping "
            f"({malformed_bookkeeping}); never a pass"
        )
        incomplete.add("pipeline")
    if "pipeline" in incomplete and not any(b.startswith("pipeline:") for b in blockers):
        blockers.append(
            "pipeline: review incomplete — a pipeline stage never completed "
            "(no fault text recorded)"
        )

    verdict = "BLOCKED" if blockers or incomplete else "PASS"
    round_error = write_round_record(state, rows, verdict, tier)

    incomplete_lines = []
    for name in sorted(incomplete):
        if name == "pipeline" and pipeline_fault:
            incomplete_lines.append(f"pipeline: {signals_error}")
        elif name == "pipeline" and tier_fault is not None:
            incomplete_lines.append(f"pipeline: {tier_fault}")
        elif name == "pipeline":
            incomplete_lines.append("pipeline: review incomplete (no fault text recorded)")
        elif name == "debris" and debris_incomplete is not None:
            incomplete_lines.append(f"debris: {debris_incomplete}")
        elif name in incomplete_detail:
            incomplete_lines.append(incomplete_detail[name])
        elif n := attempt_count(name):
            incomplete_lines.append(f"{name}: no completed review after {n} attempt(s)")
        else:
            incomplete_lines.append(f"{name}: no completed review")
    incomplete_line = (
        "\nGAUNTLET_REVIEW_INCOMPLETE: " + ", ".join(one_line(n) for n in sorted(incomplete))
        if incomplete
        else ""
    )

    probe_lines = tree_change_lines(state, pb)

    # Above `## Full lane reports` every interpolated value goes through
    # report_text, so no state-sourced text can start a header line of its own.
    md = "\n".join(
        ["| lane | status | detail |", "|------|--------|--------|"]
        + [
            f"| {table_cell(lane)} | {status} | {table_cell(detail)} |"
            for lane, (status, detail) in rows.items()
        ]
    )
    md += "\n\n## Lane selection\n" + (
        "\n".join(selection_lines(state.get("lanes_summary") or "")) or "(none recorded)"
    )
    _notes = state.get("retry_notes")
    if isinstance(_notes, list):
        _shown = [n for n in _notes if isinstance(n, str)][:8]
        if _shown:
            md += "\n\n## Pipeline notes\n" + "\n".join(f"- {one_line(n)}" for n in _shown)
    if blockers:
        md += "\n\n## Blockers\n" + "\n".join(f"- {one_line(b)}" for b in blockers)
    if attention:
        md += "\n\n## Human attention required\n" + "\n".join(
            f"- {one_line(a)}" for a in attention
        )
    if state.get("signals_error"):
        md += f"\n\n> {one_line(state['signals_error'])}"
    if incomplete_lines:
        md += "\n\n## Review incomplete\n" + "\n".join(
            f"- {one_line(x)}" for x in incomplete_lines
        )
    if probe_lines:
        md += "\n\n## Probe-written tests\n" + "\n".join(one_line(line) for line in probe_lines)
    if round_error:
        md += f"\n\n> No round record was written ({one_line(round_error)}), so a later re-review runs its settled lanes."
    md += "\n\n## Full lane reports\n"
    for lane, rep in reports:
        md += f"\n<details><summary>{lane}</summary>\n\n{rep}\n\n</details>\n"

    print(
        json.dumps(
            {
                "gauntlet_verdict": verdict,
                "gauntlet_report": md,
                "gauntlet_incomplete_line": incomplete_line,
                "gauntlet_degraded_line": degraded_line,
            }
        )
    )


try:
    main()
except Exception as e:  # noqa: BLE001 — the gate must never crash into a silent pass
    # Without the helper the error is the helper's own, which may span lines;
    # splitlines() splits on exactly the boundaries one_line folds.
    error = " ".join(str(e).splitlines()) if helper_import_error else one_line(e)
    print(
        json.dumps(
            {
                "gauntlet_verdict": "BLOCKED",
                "gauntlet_report": f"verdict gate error: {error} \u2014 treat as a failed gate, not a pass.",
                "gauntlet_incomplete_line": "\nGAUNTLET_REVIEW_INCOMPLETE: pipeline",
                "gauntlet_degraded_line": "",
            }
        )
    )
