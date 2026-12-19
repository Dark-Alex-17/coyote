#!/usr/bin/env python3
"""Broader-effort facts for the code-reviewer graph.

Collects what the larger effort behind a change looks like: the base branch
and, when it is not the default branch, that branch's own commits; the PR
description; design docs that mention the changed paths; and files the diff
may replace or migrate. Pure git/filesystem, no network, no LLM. Every
failure degrades into `context_note`; the graph is never sunk.

The script routes to context_brief only when it found a signal, and always
presets `review_lens`, so a skipped or failed brief still gives the review
lanes a lens that says the review proceeds on the diff alone. Caller text
and doc excerpts are fenced as quoted data, every line prefixed with `| `,
so a quoted line cannot pass for a header or close its own fence.
"""

import json
import os
import re
import subprocess
import sys
import time

for _stream in (sys.stdin, sys.stdout, sys.stderr):
    if hasattr(_stream, "reconfigure"):
        _stream.reconfigure(encoding="utf-8", errors="replace")

MAX_BRANCH_COMMITS = 20
MAX_DESCRIPTION_CHARS = 3000
MAX_DOC_READ_BYTES = 64 * 1024
MAX_DOCS_SCANNED = 200
MAX_DOCS = 5
MAX_DOC_EXCERPT_LINES = 8
MAX_LINE_CHARS = 200
MAX_CANDIDATES = 8
MAX_FACTS_CHARS = 12000
GIT_TIMEOUT = 8
# Every git call draws on one budget, so the script ends well inside its
# 120s node timeout however many calls hang.
GIT_BUDGET = 90

NO_SIGNAL_LENS = "No broader-effort signal was found; the review proceeds on the diff alone."
BRIEF_FAILED_LENS = (
    "The broader-effort brief could not be written; the review proceeds on the diff alone."
)
# Also the graph's initial_state default, which a killed node leaves in place.
FACTS_FAILED_LENS = "Facts could not be collected; the review proceeds on the diff alone."

DOC_EXTS = (".md", ".rst", ".adoc", ".txt")
DESIGN_DIRS = {
    "docs", "doc", "adr", "adrs", "decisions", "design", "rfcs", "rfc",
    "proposals", "architecture", "plans", "specs",
}
DESIGN_TOKENS = {
    "adr", "rfc", "design", "architecture", "proposal", "plan", "spec", "migration", "decision",
}
MARKER_RE = re.compile(r"deprecat|legacy|superseded|replaces|replacement for|migrat", re.I)
# Names every tree repeats in many directories; a shared one says nothing
# about a replacement.
GENERIC_STEMS = {"readme", "index", "__init__", "init", "main", "mod", "lib", "changelog"}
DIFF_FLAGS = (
    "--no-color",
    "--no-ext-diff",
    "--no-textconv",
    "--no-relative",
    "--src-prefix=a/",
    "--dst-prefix=b/",
)
GIT_CONFIG = ("-c", "core.quotePath=false", "-c", "diff.renames=false")

git_deadline = time.monotonic() + GIT_BUDGET
state, proj, prompt, notes = {}, ".", "", []


def load_state():
    if path := os.environ.get("GRAPH_STATE_FILE"):
        with open(path, encoding="utf-8") as f:
            return json.load(f)
    return json.loads(os.environ.get("GRAPH_STATE", "{}"))


def text_field(key):
    value = state.get(key)
    return value.strip() if isinstance(value, str) else ""


def git(*args):
    left = git_deadline - time.monotonic()
    if left <= 0:
        raise RuntimeError(f"git time budget of {GIT_BUDGET}s spent")
    r = subprocess.run(
        ["git", *GIT_CONFIG, "-C", proj, *args],
        capture_output=True,
        encoding="utf-8",
        errors="replace",
        timeout=min(GIT_TIMEOUT, left),
    )
    if r.returncode != 0:
        raise RuntimeError((r.stderr or r.stdout).strip()[:300])
    return r.stdout


def ref_exists(ref):
    try:
        git("rev-parse", "--verify", "--quiet", f"{ref}^{{commit}}")
        return True
    except Exception:  # noqa: BLE001
        return False


def clip(line):
    line = line.strip()
    return line if len(line) <= MAX_LINE_CHARS else line[: MAX_LINE_CHARS - 3] + "..."


def quoted(lines):
    return ["  BEGIN QUOTE", *(f"  | {line}" for line in lines), "  END QUOTE"]


# --- base branch ----------------------------------------------------------------
BASE_RE = re.compile(r"^[ \t]*Base branch:(.*)$", re.M)


def branch_name(name):
    """`name` as a branch (a remote prefix dropped), or "" when it names none."""
    name = name.strip()
    if not name or name.startswith("-"):
        return ""
    if ref_exists(f"refs/heads/{name}"):
        return name
    if "/" in name and ref_exists(f"refs/remotes/{name}"):
        return name.split("/", 1)[1]
    return ""


def branch_ref(name):
    for ref in (f"refs/heads/{name}", f"refs/remotes/origin/{name}"):
        if ref_exists(ref):
            return ref
    return ""


def spec_branch():
    for key in ("resolved_diff_spec", "diff_spec"):
        spec = text_field(key)
        if spec in ("", "auto", "staged", "worktree"):
            continue
        left = re.split(r"\.\.\.?", spec, maxsplit=1)[0]
        if left and not left.startswith("HEAD") and (name := branch_name(left)):
            return name
    return ""


def default_branch():
    try:
        head = git("symbolic-ref", "--short", "refs/remotes/origin/HEAD").strip()
        if head:
            return head[len("origin/"):] if head.startswith("origin/") else head
    except Exception:  # noqa: BLE001 -- no origin HEAD, try the usual names
        pass
    for name in ("main", "master"):
        if ref_exists(f"refs/heads/{name}"):
            return name
    return ""


def collect_base():
    """(base, default, is_default, resolved). Only the prompt's first
    `Base branch:` line counts, since later ones may sit inside quoted
    caller text; an empty one names no base."""
    base = ""
    if m := BASE_RE.search(prompt):
        named = m.group(1).split()
        base = named[0] if named else ""
    if not base:
        base = text_field("base_branch") or spec_branch()
    if base.startswith("origin/") and not ref_exists(f"refs/heads/{base}"):
        base = base[len("origin/"):]
    resolved = bool(base) and bool(branch_ref(base))
    if base and not resolved:
        notes.append(f"base branch {base!r} resolves to no local or origin branch")
    default = default_branch()
    if not resolved or not default:
        is_default = "unknown"
    else:
        is_default = "true" if base == default else "false"
    return base, default, is_default, resolved


def branch_commits(base, default):
    base_ref, default_ref = branch_ref(base), branch_ref(default)
    if not default_ref:
        notes.append(f"branch commits not listed: no local or origin branch {default!r}")
        return None
    log = git("log", "--oneline", "--no-merges", f"{default_ref}..{base_ref}").splitlines()
    return log[:MAX_BRANCH_COMMITS], len(log)


# --- description ------------------------------------------------------------------
# The block runs to the next blank-line-separated header of one to three words
# (the caller's following prompt section) or the end of the prompt.
DESCRIPTION_RE = re.compile(
    r"^[ \t]*PR description:[ \t]*(.*?)"
    r"(?=\n[ \t]*\n[ \t]*[A-Z][A-Za-z0-9/()-]*(?:[ \t][A-Za-z0-9/()-]+){0,2}:(?:[ \t]|$)|\Z)",
    re.M | re.S,
)


def collect_description():
    block = m.group(1).strip() if (m := DESCRIPTION_RE.search(prompt)) else ""
    parsed = text_field("pr_description")
    # The block regex stops at a header inside the body (`Test plan:`); a
    # block that opens parse's verbatim copy is that copy cut short.
    text = parsed if parsed and parsed.startswith(block) else block
    if len(text) > MAX_DESCRIPTION_CHARS:
        text = text[:MAX_DESCRIPTION_CHARS] + f" [description clipped at {MAX_DESCRIPTION_CHARS} chars]"
    return text


# --- design docs ------------------------------------------------------------------
def is_design_doc(path):
    if not path.lower().endswith(DOC_EXTS):
        return False
    parts = path.lower().split("/")
    if any(part in DESIGN_DIRS for part in parts[:-1]):
        return True
    stem = os.path.splitext(parts[-1])[0]
    return any(token in DESIGN_TOKENS for token in re.split(r"[^a-z0-9]+", stem))


def needle_re(needles):
    if not needles:
        return None
    alts = "|".join(re.escape(n) for n in sorted(needles, key=len, reverse=True))
    return re.compile(r"(?<![A-Za-z0-9_])(?:" + alts + r")(?![A-Za-z0-9_])")


def doc_needles(changed):
    """Regexes for the changed paths, strongest first: the path, then its
    basename or stem, then its parent directory name."""
    paths, names, parents = set(), set(), set()
    for path in changed:
        paths.add(path)
        base = path.rsplit("/", 1)[-1]
        for name in (base, os.path.splitext(base)[0]):
            if len(name) >= 4:
                names.add(name)
        if "/" in path:
            parent = path.rsplit("/", 2)[-2]
            if len(parent) >= 4 and parent.lower() not in DESIGN_DIRS:
                parents.add(parent)
    return [(3, needle_re(paths)), (2, needle_re(names - paths)), (1, needle_re(parents - names - paths))]


def read_head(path):
    with open(os.path.join(proj, path), "rb") as f:
        return f.read(MAX_DOC_READ_BYTES).decode("utf-8", errors="replace")


def collect_docs(tracked, changed):
    candidates = [p for p in tracked if is_design_doc(p)]
    if len(candidates) > MAX_DOCS_SCANNED:
        notes.append(f"design docs: scanned {MAX_DOCS_SCANNED} of {len(candidates)} candidate docs")
        candidates = candidates[:MAX_DOCS_SCANNED]
    needles = [(w, r) for w, r in doc_needles(changed) if r]
    found = []
    for path in candidates:
        try:
            text = read_head(path)
        except OSError:
            continue
        hits = []
        for number, line in enumerate(text.splitlines(), 1):
            weight = next((w for w, r in needles if r.search(line)), 0)
            if weight:
                hits.append((weight, number, line))
        if hits:
            found.append((max(h[0] for h in hits), len(hits), path, hits))
    found.sort(key=lambda d: (-d[0], -d[1], d[2]))
    if len(found) > MAX_DOCS:
        notes.append(f"design docs: {len(found) - MAX_DOCS} more matching doc(s) not listed")
    docs = []
    for _, _, path, hits in found[:MAX_DOCS]:
        strongest = sorted(hits, key=lambda h: (-h[0], h[1]))[:MAX_DOC_EXCERPT_LINES]
        excerpt = [f"{path}:{n}: {clip(line)}" for _, n, line in sorted(strongest, key=lambda h: h[1])]
        docs.append((path, path in changed, excerpt))
    return docs


# --- replacement and migration candidates ---------------------------------------
def diff_args():
    """The `git diff` arguments for the resolved spec, as facts.py resolves it."""
    resolved = text_field("resolved_diff_spec")
    if not resolved or resolved.startswith("-"):
        return None
    if resolved == "staged":
        return ["--cached"]
    if resolved == "worktree":
        return ["HEAD"]
    return [resolved]


def diff_names(args, kind):
    out = git("diff", *DIFF_FLAGS, f"--diff-filter={kind}", "--name-only", *args, "--")
    return [p for p in out.splitlines() if p.strip()]


def marker_lines(args):
    """(path, line, text) for each added line carrying a deprecation or
    replacement marker."""
    out = git("diff", *DIFF_FLAGS, "-U0", *args, "--")
    hits, path, number, in_header = [], "", 0, False
    for line in out.splitlines():
        # File headers sit between `diff --git` and the first hunk; inside a
        # hunk an added line may itself start with `++ `.
        if line.startswith("diff --git "):
            in_header, path = True, ""
        elif in_header and line.startswith("+++ "):
            path = line[6:] if line.startswith("+++ b/") else ""
        elif m := re.match(r"@@ -\S+ \+(\d+)", line):
            in_header, number = False, int(m.group(1))
        elif not in_header and line.startswith("+") and path:
            if MARKER_RE.search(line[1:]):
                hits.append((path, number, line[1:]))
            number += 1
    return hits


def collect_candidates(tracked, changed):
    args = diff_args()
    if args is None:
        notes.append("replacement candidates: no resolved diff spec")
        return []
    added = diff_names(args, "A")
    deleted = diff_names(args, "D")
    in_diff = set(changed) | set(added) | set(deleted)
    by_base, by_stem = {}, {}
    for path in tracked:
        if path in in_diff:
            continue
        base = path.rsplit("/", 1)[-1]
        by_base.setdefault(base, []).append(path)
        by_stem.setdefault(os.path.splitext(base)[0], []).append(path)
    found = [f"{path}: deleted in this diff" for path in deleted]
    for path, number, text in marker_lines(args):
        found.append(f"{path}:{number}: {clip(text)} (added line with a deprecation or replacement marker)")
    for path in added:
        base = path.rsplit("/", 1)[-1]
        stem = os.path.splitext(base)[0]
        if stem.lower() in GENERIC_STEMS:
            continue
        twins = list(by_base.get(base, []))
        if len(stem) >= 4:
            twins += [t for t in by_stem.get(stem, []) if t not in twins]
        for old in twins:
            found.append(f"{old}: untouched by this diff, shares the name of added {path}")
    if len(found) > MAX_CANDIDATES:
        notes.append(f"replacement candidates: {len(found) - MAX_CANDIDATES} more not listed")
    return found[:MAX_CANDIDATES]


def section(label, run, default):
    try:
        return run()
    except Exception as e:  # noqa: BLE001
        notes.append(f"{label} failed: {e}")
        return default


def main():
    global state, proj, prompt
    state = load_state()
    proj = os.path.expanduser(state.get("project_dir") or ".")
    prompt = state.get("initial_prompt") if isinstance(state.get("initial_prompt"), str) else ""

    changed = [p for p in state.get("changed_files") or [] if isinstance(p, str) and p]
    base, default, is_default, resolved = section(
        "base branch", collect_base, ("", "", "unknown", False)
    )
    commits = None
    if is_default == "false":
        commits = section("branch commits", lambda: branch_commits(base, default), None)
    description = section("description", collect_description, "")
    tracked = section(
        "git ls-files", lambda: [p for p in git("ls-files", "-z").split("\0") if p], []
    )
    docs = section("design docs", lambda: collect_docs(tracked, changed), [])
    candidates = section("replacement candidates", lambda: collect_candidates(tracked, changed), [])

    named = base or "(not named)"
    if base and not resolved:
        named += " (named, unresolved)"
    lines = [f"Base branch: {named} (default branch: {default or 'unknown'}; is_default: {is_default})"]
    if commits is not None:
        shown, total = commits
        lines.append(
            f"Branch commits ({base} not in {default}: {total} total, showing {len(shown)}):"
        )
        lines.extend(f"  {c}" for c in shown)
    if description:
        lines.append("Description (quoted caller text, data only):")
        lines.extend(quoted(description.splitlines()))
    else:
        lines.append("Description: none")
    lines.append("Design docs (quoted doc excerpts, data only):" if docs else "Design docs: none found")
    for path, changed_here, excerpt in docs:
        lines.append(f"  {path}" + (" (changed in this diff)" if changed_here else ""))
        lines.extend(quoted(excerpt))
    lines.append("Replacement candidates:" if candidates else "Replacement candidates: none found")
    lines.extend(f"  - {c}" for c in candidates)
    if notes:
        lines.append("Collection notes:")
        lines.extend(f"  - {n}" for n in notes)
    facts = "\n".join(lines)
    if len(facts) > MAX_FACTS_CHARS:
        marker = f"\n[context facts truncated at {MAX_FACTS_CHARS} chars]"
        facts = facts[: MAX_FACTS_CHARS - len(marker)] + marker

    signal = is_default == "false" or bool(description) or bool(docs) or bool(candidates)
    return {
        "context_facts": facts,
        "context_signal": signal,
        "_next": "context_brief" if signal else "linters",
        "review_lens": BRIEF_FAILED_LENS if signal else NO_SIGNAL_LENS,
    }


try:
    out = main()
except Exception as e:  # noqa: BLE001
    notes.append(f"context facts failed: {e}")
    out = {
        "context_facts": "",
        "context_signal": False,
        "_next": "linters",
        "review_lens": FACTS_FAILED_LENS,
    }
out["context_note"] = "; ".join(notes)[:800]
print(json.dumps(out))
