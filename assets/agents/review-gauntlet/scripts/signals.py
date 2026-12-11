#!/usr/bin/env python3
"""Deterministic diff signals for the review gauntlet.

Pure git — no LLM judgment. Every signal is computed from the changed-file
list and the added lines of the diff. Failures never sink the gauntlet:
on any error the script reports `signals_error` and marks the signals
unavailable — downstream (build_items / default_lanes) treats that as
UNKNOWN surface and degrades WIDER (security on; probe when a recipe
exists), on top of caller context and forced lanes.

Re-review narrowing inputs: when the caller's prompt carries labeled
`Re-review delta:` / `Settled lanes:` lines (re-review rounds after fixes),
this script extracts them by REGEX (never trusting the parse LLM with a
structured field) and computes the SAME signal set over the delta range into
`delta_*` keys. build_items uses them to skip settled lanes the delta
provably cannot affect. Fail-open: a failed or missing delta computation
sets a `delta signals unavailable` sentinel and narrowing is disabled —
a broken delta never narrows the selection.
"""

import json
import os
import re
import subprocess
import sys
import time

# State, diffs and reports carry emoji and non-ASCII paths; never decode them
# with the platform default (cp1252 on Windows).
for _stream in (sys.stdin, sys.stdout, sys.stderr):
    if hasattr(_stream, "reconfigure"):
        _stream.reconfigure(encoding="utf-8", errors="replace")


def load_state():
    if path := os.environ.get("GRAPH_STATE_FILE"):
        with open(path, encoding="utf-8") as f:
            return json.load(f)
    return json.loads(os.environ.get("GRAPH_STATE", "{}"))


state = load_state()
# The parse step copies the caller's words for the checkout, and prose such as
# "the configured project_dir" is not a path: only an existing directory it named
# overrides the project_dir variable.
_named = os.path.expanduser((state.get("project_dir_in") or "").strip())
proj = _named if _named and os.path.isdir(_named) else os.path.expanduser(state.get("project_dir") or ".")
spec = (state.get("diff_spec") or "worktree").strip()
spec_raw = spec
# The parse stage should emit a bare revision token, but callers write prose
# and extraction drifts ("run get_diff --base origin/main" once reached
# `git diff` verbatim, killing the signals — and with them the security and
# probe lanes). Deterministically recover a usable spec before giving up.
_TOKEN = r"[\w./~^@{}-]+"
if spec not in ("", "worktree") and not re.fullmatch(
    rf"{_TOKEN}(\.\.\.?{_TOKEN})?", spec
):
    if m := re.search(rf"({_TOKEN}\.\.\.?{_TOKEN})", spec):
        spec = m.group(1)  # a revision range buried in prose
    elif m := re.search(rf"--base[= ]({_TOKEN})", spec):
        spec = f"{m.group(1)}...HEAD"  # the get_diff idiom

# Plain text from git's own differ whatever the user's diff config (no
# colour, external driver or textconv), with paths root-relative when
# project_dir is a subdirectory.
DIFF_FLAGS = ("--no-color", "--no-ext-diff", "--no-textconv", "--no-relative")


def git(*args):
    r = subprocess.run(
        ["git", "-C", proj, *args],
        capture_output=True,
        encoding="utf-8",
        errors="replace",
        timeout=90,
    )
    if r.returncode != 0:
        raise RuntimeError((r.stderr or r.stdout).strip()[:400])
    return r.stdout


def git_diff(*args):
    return git("diff", *DIFF_FLAGS, *args, "--")


def normalize_base(spec):
    """Bare refs diff from their merge-base with HEAD (three-dot semantics), so
    commits that landed on the base after branching never surface as changes.
    Explicit `..` ranges are the caller's choice and pass through untouched, and
    so does a checkpoint commit on top of HEAD, whose merge-base would be HEAD."""
    if ".." in spec:
        return spec
    try:
        base = git("merge-base", spec, "HEAD").strip()
    except Exception:  # noqa: BLE001 — the plain diff below reports the real error
        return spec
    try:
        head, commit = git("rev-parse", "HEAD", f"{spec}^{{commit}}").split()
    except Exception:  # noqa: BLE001 -- the merge-base stands
        return base
    if base != head or head == commit:
        return base
    try:
        # a commit some ref holds is a real base ahead of HEAD, never a checkpoint
        held = git("for-each-ref", "--count=1", "--contains", commit).strip()
    except Exception:  # noqa: BLE001 -- the merge-base stands
        return base
    return base if held else spec


# Shared surface patterns: the primary diff and the re-review delta are
# classified with the SAME rules, so
# "would the delta alone have selected this lane" (build_items' narrowing
# test) is answered on the same evidence basis the original selection used.
# The one copy of the rules is agents/.shared/diff_signals.py. Without it the
# signals are unavailable: diff_signals() raises and the signals_error path
# below degrades lane selection WIDER instead of guessing.
sys.path.insert(
    0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", ".shared")
)
try:
    from diff_signals import classify as _classify
    _classify_error = ""
except Exception as e:  # noqa: BLE001 - reported through signals_error
    _classify = None
    _classify_error = f"shared diff_signals module unavailable: {e}"


def diff_signals(spec_):
    """Changed files + lane-selection signals for one diff spec."""
    if _classify is None:
        raise RuntimeError(_classify_error)
    if spec_.startswith("-"):
        raise ValueError(
            f"diff spec {spec_!r} is option-shaped; pass a revision, a range, or worktree"
        )
    if spec_ in ("", "worktree"):
        names = git_diff("--name-only", "HEAD")
        difftext = git_diff("HEAD")
    else:
        base = normalize_base(spec_)
        names = git_diff("--name-only", base)
        difftext = git_diff(base)
    files = [f.strip() for f in names.splitlines() if f.strip()]
    added = "\n".join(
        l for l in difftext.splitlines() if l.startswith("+") and not l.startswith("+++")
    )
    return _classify(files, added)


out = {"project_dir": proj, "diff_spec_resolved": spec}

# Deterministic plan_context recovery: the parse LLM proved a lossy channel
# for verbatim spec text (observed replacing ~4 KB of pasted criteria with
# file paths + a summary sentence). When the raw prompt carries the callers'
# labeled plan block, cut it out verbatim and override the extraction — but
# only when the recovered block is LONGER, so a good extraction is never
# degraded. The adversary lane fails closed on whatever goes missing here.
_prompt = state.get("initial_prompt")
if isinstance(_prompt, str) and _prompt:
    _m = re.search(
        r"Plan / acceptance criteria:\s*(.+?)"
        r"(?=\n\s*(?:Local-run recipe|Forced lanes|Rigor:|Security posture:|Extra context"
        r"|Re-review delta|Settled lanes|Prior review decisions)\b|\Z)",
        _prompt,
        re.S | re.I,
    )
    if _m:
        _block = _m.group(1).strip()
        if len(_block) > len((state.get("plan_context") or "").strip()):
            out["plan_context"] = _block

# Re-review narrowing inputs — regex-extracted from the labeled prompt lines
# (structured fields; the LLM parse never touches them). A token that is not
# a usable revision spec is dropped rather than guessed.
_rr_spec = ""
_settled = []
_EMPTY_MARKERS = ("none", "-", "(none)")
if isinstance(_prompt, str) and _prompt:
    if m := re.search(
        r"^[ \t]*Re-review delta:[ \t]*(\S+)([^\n]*)$", _prompt, re.M | re.I
    ):
        tok = m.group(1).strip().rstrip(".,;:")
        rest = m.group(2).strip()
        if (
            tok.lower() not in (*_EMPTY_MARKERS, "worktree")
            and re.fullmatch(rf"{_TOKEN}(\.\.\.?{_TOKEN})?", tok)
            # The line must be the bare token, optionally followed by a
            # parenthetical/em-dash remark — a prose sentence whose first
            # word happens to be a resolvable ref must never become the
            # narrowing basis.
            and (not rest or rest.startswith(("(", "—", "–", "--")))
        ):
            _rr_spec = tok
    if m := re.search(r"^[ \t]*Settled lanes:[ \t]*(.+)$", _prompt, re.M | re.I):
        toks = [t for t in re.split(r"[,\s]+", m.group(1).strip()) if t]
        # A leading empty marker makes the rest of the line a comment
        # ("none (nothing was green)"), so no remark token can reach the
        # lane-name check in build_items.py.
        if toks and toks[0].lower() in _EMPTY_MARKERS:
            _settled = []
        else:
            _settled = [t for t in toks if t.lower() not in _EMPTY_MARKERS]
out["rereview_spec"] = _rr_spec
out["settled_lanes"] = _settled


def bookkeeping_note(value):
    """One sentence naming the configured `debris_exclude` dirs as the run's
    own planning files, or "" when none are configured or the value is
    unusable (the debris lane reports the latter as a fault)."""
    try:
        import debris

        excludes = debris.parse_excludes(value)
    except Exception:  # noqa: BLE001 - the debris lane reports a bad value
        return ""
    if not excludes:
        return ""
    dirs = ", ".join(f"{d}/" for d in excludes)
    return (
        f"Files under {dirs} are the run's own planning files (task records and "
        "plan amendments); a task's file list never names them."
    )


out["bookkeeping_note"] = bookkeeping_note(state.get("debris_exclude"))

# retry_gate measures its wall-clock budget from this stamp; it is set
# before the git work so a failed diff still starts the clock.
if not state.get("gauntlet_started_at"):
    out["gauntlet_started_at"] = time.time()

try:
    sig = diff_signals(spec)
    files = sig.pop("files")
    out.update(
        {
            "changed_files": files[:200],
            "file_count": len(files),
            **sig,
            "signals_summary": f"{len(files)} file(s) changed (diff: {spec})"
            + (f" — spec normalized from {spec_raw!r}" if spec != spec_raw else ""),
        }
    )
except Exception as e:  # noqa: BLE001 — degraded signals must not sink the gauntlet
    what = f"diff spec {spec!r}" + (
        f", normalized from {spec_raw!r}" if spec != spec_raw else ""
    )
    out["signals_error"] = (
        f"NOTE: diff signals could not be computed ({what}: {e}); surface UNKNOWN — "
        "lane selection degrades WIDER (security lane added; probe eligible when a "
        "local-run recipe exists), plus caller context and forced lanes."
    )
    out["signals_summary"] = "signals unavailable"

# The worktree as the lanes find it: verdict_gate compares it with the tree
# they leave, so it can name the files the probe lane wrote. Recorded only
# after the diff spec was accepted, so a refused spec never reaches git here.
if out.get("signals_error"):
    out["review_tree_before"] = ""
    out["review_tree_error"] = "the worktree tree before the lanes was not recorded: diff signals unavailable"
else:
    try:
        sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
        from review_tree import worktree_tree

        out["review_tree_before"] = worktree_tree(proj)
        out["review_tree_error"] = ""
    except Exception as e:  # noqa: BLE001 - recorded; verdict_gate reports it when the probe lane ran
        out["review_tree_before"] = ""
        out["review_tree_error"] = f"the worktree tree before the lanes could not be recorded: {str(e)[:300]}"

# Delta signals for narrowing. Computed only when the primary signals
# succeeded (unavailable primary signals already force the widest selection,
# which narrowing must never undercut). A delta failure is fail-open: the
# sentinel below disables narrowing and the full selection runs.
if _rr_spec and not out.get("signals_error"):
    try:
        d = diff_signals(_rr_spec)
        out.update(
            {
                "delta_file_count": len(d["files"]),
                "delta_touches_auth": d["touches_auth"],
                "delta_touches_deps": d["touches_deps"],
                "delta_touches_exec": d["touches_exec"],
                "delta_consumer_surface": d["consumer_surface"],
                "delta_docs_only": d["docs_only"],
                "delta_tests_docs_only": d["tests_docs_only"],
                "delta_summary": f"{len(d['files'])} file(s) in re-review delta "
                f"(diff: {_rr_spec})",
            }
        )
    except Exception as e:  # noqa: BLE001 — a broken delta must never narrow
        out["delta_summary"] = f"delta signals unavailable ({str(e)[:200]})"

# The final tier's full-suite check runs on the tree recorded above, before any lane.
if state.get("verification_tier") == "final":
    out["_next"] = "finalize_check"

print(json.dumps(out))
