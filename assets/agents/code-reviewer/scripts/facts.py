#!/usr/bin/env python3
"""Deterministic review facts for the code-reviewer graph.

Resolves the diff, the changed-file list, the quality bar (caller-passed →
plan frontmatter → detected default), the conventions pointer, review-miss
ledger matches, the repo-history sweep (fix/revert clusters, bounded gh
PR-comment pull), and the deterministic verdict-trigger signals. Pure
git/gh/filesystem — no LLM. Failures degrade into `facts_note`; they never
sink the review. The exception is a diff that resolves to no changed files,
or does not cover the file list the caller resolved: that is a `facts_fault`
and the graph jumps straight to the verdict.
"""

import glob
import json
import os
import re
import subprocess
import sys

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
spec = (state.get("diff_spec") or "auto").strip()
notes = []
# project_dir_json is the path as a JSON string literal, for templates that
# embed it in a JSON object the model copies verbatim.
out = {"project_dir": proj, "project_dir_json": json.dumps(proj, ensure_ascii=False)}
# Plain text from git's own differ whatever the user's diff config (no
# colour, external driver or textconv), with paths root-relative when
# project_dir is a subdirectory and a fixed a/ b/ prefix pair.
DIFF_FLAGS = (
    "--no-color",
    "--no-ext-diff",
    "--no-textconv",
    "--no-relative",
    "--src-prefix=a/",
    "--dst-prefix=b/",
)


# Paths print verbatim (core.quotePath=false), and a rename is a deletion plus
# an addition (diff.renames=false), so every changed path is a real path of
# one side and anchor_gate.py reads the same diff.
GIT_CONFIG = ("-c", "core.quotePath=false", "-c", "diff.renames=false")


def unquote_path(path):
    """git C-quotes a path holding a quote, backslash or control character."""
    if not (len(path) >= 2 and path.startswith('"') and path.endswith('"')):
        return path
    out, body, i = bytearray(), path[1:-1], 0
    simple = {"n": 10, "t": 9, "r": 13, "a": 7, "b": 8, "f": 12, "v": 11, '"': 34, "\\": 92}
    while i < len(body):
        ch = body[i]
        if ch == "\\" and i + 1 < len(body):
            nxt = body[i + 1]
            if nxt in simple:
                out.append(simple[nxt])
                i += 2
                continue
            if body[i + 1 : i + 4].isdigit():
                out.append(int(body[i + 1 : i + 4], 8))
                i += 4
                continue
        out.extend(ch.encode("utf-8"))
        i += 1
    return out.decode("utf-8", errors="replace")


def git(*args, timeout=60):
    r = subprocess.run(
        ["git", *GIT_CONFIG, "-C", proj, *args],
        capture_output=True,
        encoding="utf-8",
        errors="replace",
        timeout=timeout,
    )
    if r.returncode != 0:
        raise RuntimeError((r.stderr or r.stdout).strip()[:300])
    return r.stdout


def git_diff(*args, timeout=60):
    return git("diff", *DIFF_FLAGS, *args, "--", timeout=timeout)


def normalize_base(spec):
    """Bare refs diff from their merge-base with HEAD (three-dot semantics), so
    commits that landed on the base after branching never surface as changes.
    Explicit `..` ranges are the caller's choice and pass through untouched, and
    so does a checkpoint commit on top of HEAD, whose merge-base would be HEAD."""
    if ".." in spec:
        return spec, ""
    try:
        base = git("merge-base", spec, "HEAD").strip()
    except Exception as e:  # noqa: BLE001
        return spec, f"no merge-base for {spec!r}: {e}; diffing against it directly"
    try:
        head, commit = git("rev-parse", "HEAD", f"{spec}^{{commit}}").split()
        # a commit some ref holds is a real base ahead of HEAD, never a checkpoint
        held = base == head != commit and bool(git("for-each-ref", "--count=1", "--contains", commit).strip())
    except Exception:  # noqa: BLE001 -- the merge-base stands
        head = commit = ""
        held = True
    if base == head != commit and not held:
        return spec, f"diff spec {spec!r} is a checkpoint on top of HEAD; diffing against it directly"
    return base, f"diff spec {spec!r} normalized to merge-base {base[:12]} (three-dot semantics)"


def scrubbed_env():
    env = dict(os.environ)
    env.pop("CLICOLOR_FORCE", None)
    env.pop("FORCE_COLOR", None)
    env["GH_NO_UPDATE_NOTIFIER"] = "1"
    env["NO_COLOR"] = "1"
    return env


# --- diff resolution (get_diff semantics) -----------------------------------
# A caller that already resolved the diff (the review gauntlet) passes it on
# fixed prompt lines. Its spec wins over the one the parse step extracted, and
# its file list is checked against this resolution below, but only when both
# lines are present: a list alone says nothing about which diff it came from.
prompt = state.get("initial_prompt") if isinstance(state.get("initial_prompt"), str) else ""
caller_spec = ""
caller_files = None
if m := re.search(r"^[ \t]*Resolved diff:[ \t]*(\S+)[ \t]*$", prompt, re.M):
    caller_spec = spec = m.group(1)
if m := re.search(r"^[ \t]*Changed files \(first 200\):(.*)$", prompt, re.M):
    try:
        listed = json.loads(m.group(1))
        if not isinstance(listed, list):
            raise ValueError("not a list")
        # the gauntlet's git quotes paths; this resolution reads them verbatim
        caller_files = [unquote_path(p.strip()) for p in listed if isinstance(p, str) and p.strip()]
    except ValueError:
        notes.append(
            "caller file list not cross-checked: its Changed files line is not a one-line JSON list"
        )
if caller_files is not None and not caller_spec:
    notes.append("caller file list not cross-checked: no Resolved diff line")
    caller_files = None
resolved = spec
files = []
binary = []
resolution_failure = ""
try:
    if spec.startswith("-"):
        raise ValueError(
            f"diff spec {spec!r} is option-shaped; pass a revision, a range, or one "
            "of worktree/staged/auto"
        )
    if spec in ("auto", ""):
        names = git_diff("--cached", "--numstat")
        resolved = "staged"
        if not names.strip():
            names = git_diff("--numstat")
            resolved = "worktree"
        if not names.strip():
            names = git_diff("HEAD~1", "--numstat")
            resolved = "HEAD~1"
    elif spec == "staged":
        names = git_diff("--cached", "--numstat")
    elif spec == "worktree":
        names = git_diff("HEAD", "--numstat")
    else:
        resolved, note = normalize_base(spec)
        if note:
            notes.append(note)
        names = git_diff(resolved, "--numstat")
    for line in names.splitlines():
        parts = line.split("\t")
        if len(parts) == 3:
            added, deleted, path = parts
            if added == "-" and deleted == "-":
                notes.append(f"binary file skipped: {path}")
                binary.append(unquote_path(path.strip()))
                continue
            files.append(unquote_path(path.strip()))
except Exception as e:  # noqa: BLE001
    resolution_failure = f"diff resolution failed for spec {spec!r}: {e}"
    notes.append(resolution_failure)

# --- generated files ------------------------------------------------------------
# Generated code is never grouped, reviewed or anchored: the report lists it as
# "generated, not reviewed". A file is generated when .gitattributes marks it
# linguist-generated or the comment lines in its head form a generated-code
# header: one says "generated" and one (the same or another) ends on "do not
# edit", "do not modify" or "don't edit", or says "changes ... will be
# lost/overwritten"; or a comment opens with `@generated` or `<auto-generated`.
# The warning has to close its line and the marker has to open the comment, so
# a comment that merely quotes a header mid-sentence is not one. Strings and
# docstrings are not comments, so they never form a header.
# A path that merely looks generated is still reviewed, with a note: a name
# alone is too weak to hide a file from review.
# The marks cannot launder a change: a diff that edits .gitattributes is
# reviewed without the linguist marks, and a file that existed on the base
# without the header but carries it now is reviewed; both raise an attention
# line.
GENERATED_PATH_RE = re.compile(
    r"(^|/)(generated|gen)/|[._-](generated|gen)\.[^/]*$|_pb2?(_grpc)?\.[^/]*$|\.pb\.[^/]*$"
)
GENERATED_COMMENT_LEADERS = ("//", "#", "--", ";", r"/\*+", r"\*", "<!--", "%", r"REM\b", r"\(\*")
GENERATED_COMMENT_RE = re.compile(r"^\s*(" + "|".join(GENERATED_COMMENT_LEADERS) + ")")
GENERATED_WORD_RE = re.compile(r"\bgenerated\b", re.I)
GENERATED_WARNING_RE = re.compile(
    r"\b(do\s+not|don'?t)\s+(edit|modify)(\s+(manually|by\s+hand|this\s+file))?"
    r"[\s.!:;]*(\*+/|-->|\*\))?\s*$"
    r"|\bchanges\b.*\bwill\s+be\s+(lost|overwritten)\b",
    re.I,
)
GENERATED_MARKER_RE = re.compile(
    r"^\s*(" + "|".join(GENERATED_COMMENT_LEADERS) + r")\s*(@generated\b|<auto-generated\b)"
)
HEADER_LINES = 10


def linguist_generated(root, paths):
    if not paths:
        return set()
    r = subprocess.run(
        ["git", *GIT_CONFIG, "-C", root, "check-attr", "-z", "--stdin", "linguist-generated"],
        input="\0".join(paths),
        capture_output=True,
        encoding="utf-8",
        errors="replace",
        timeout=60,
    )
    if r.returncode != 0:
        raise RuntimeError((r.stderr or r.stdout).strip()[:300])
    fields = r.stdout.split("\0")
    return {
        fields[i]
        for i in range(0, len(fields) - 2, 3)
        if fields[i + 2] in ("set", "true")
    }


def has_generated_header(lines):
    word = warning = False
    for line in lines[:HEADER_LINES]:
        text = line.rstrip("\r\n")
        if not GENERATED_COMMENT_RE.match(text):
            continue
        if GENERATED_MARKER_RE.match(text):
            return True
        word = word or bool(GENERATED_WORD_RE.search(text))
        warning = warning or bool(GENERATED_WARNING_RE.search(text))
    return word and warning


def generated_header(root, path):
    try:
        with open(os.path.join(root, path), encoding="utf-8", errors="replace") as f:
            head = [f.readline() for _ in range(HEADER_LINES)]
    except OSError:
        return False
    return has_generated_header(head)


def base_ref():
    """The commit the diff compares against, for reading a file's old head."""
    if resolved in ("staged", "worktree"):
        return "HEAD"
    if ".." in resolved:
        return resolved.split("..", 1)[0] or "HEAD"
    return resolved


def base_header(path):
    """True/False for the base version's header; None when it had no such file."""
    try:
        text = git("show", f"{base_ref()}:{path}", timeout=30)
    except Exception:  # noqa: BLE001
        return None
    return has_generated_header(text.splitlines()[:HEADER_LINES])


generated, generated_notes = [], []
try:
    top = git("rev-parse", "--show-toplevel").strip() if files else proj
    attrs_changed = any(f == ".gitattributes" or f.endswith("/.gitattributes") for f in files)
    by_attr = set() if attrs_changed else linguist_generated(top, files)
    if attrs_changed:
        generated_notes.append(
            "The diff changes .gitattributes, so its linguist-generated marks were not trusted: "
            "every file they would hide is reviewed."
        )
    for f in files:
        if f in by_attr:
            generated.append(f)
        elif generated_header(top, f):
            if base_header(f) is False:
                generated_notes.append(
                    f"{f} gained a generated-code header in this diff, so it is reviewed, "
                    "not skipped as generated."
                )
            else:
                generated.append(f)
        elif GENERATED_PATH_RE.search(f):
            generated_notes.append(
                f"{f} looks generated by name but has no generated header; reviewed."
            )
except Exception as e:  # noqa: BLE001
    generated = []
    notes.append(f"generated-file detection failed, every changed file is reviewed: {e}")
if generated:
    files = [f for f in files if f not in set(generated)]
    notes.append(f"{len(generated)} generated file(s) excluded from review")


def listing(paths, limit=10):
    shown = ", ".join(paths[:limit])
    if len(paths) > limit:
        shown += f", and {len(paths) - limit} more"
    return shown or "none"


# A review of a different file set than the caller resolved, or of no files at
# all, never runs: the fault jumps straight to the verdict, which counts it.
# Binary files are skipped here but still part of the diff, so they count as
# covered. facts_note never reaches the report on this path, so a git failure
# behind the empty resolution goes into the fault itself.
named = spec if resolved == spec else f"{spec} ({resolved})"
covered = files + generated + binary
uncovered = [f for f in caller_files or [] if f not in set(covered)]
cause = ""
if resolution_failure:
    clipped = resolution_failure.replace("\n", " ")
    if len(clipped) > 200:
        clipped = clipped[:197] + "..."
    cause = f" ({clipped})"
fault = ""
if uncovered:
    fault = (
        f"PIPELINE-FAULT: caller resolved {caller_spec} to {len(caller_files)} changed file(s) "
        f"({listing(caller_files)}); this review resolved {named} to {len(covered)} "
        f"({listing(covered)}){cause}; not covered here: {listing(uncovered)}; the review did not run"
    )
elif not covered:
    fault = (
        f"PIPELINE-FAULT: the diff {named} resolved to no changed files{cause}; "
        "the review did not run"
    )
if fault:
    out["facts_fault"] = fault
# A diff of only generated or binary files has nothing to group or review; the
# verdict reports it as NEEDS-HUMAN without a fault.
if fault or not files:
    out.update(
        {
            "_next": "verdict",
            "resolved_diff_spec": resolved,
            "generated_files": generated,
            "generated_notes": generated_notes,
            "binary_files": binary,
            "changed_files": [],
            "file_count": 0,
        }
    )
    if notes:
        out["facts_note"] = "; ".join(notes)[:800]
    print(json.dumps(out))
    sys.exit(0)

out["generated_notes"] = generated_notes
out["resolved_diff_spec"] = resolved
out["generated_files"] = generated
out["binary_files"] = binary
out["changed_files"] = files[:300]
out["file_count"] = len(files)
if len(files) > 300:
    notes.append(
        f"file list truncated: {len(files)} changed files, only the first 300 are "
        "grouped and reviewed"
    )


def diff_text():
    if resolved.startswith("-"):
        return ""
    try:
        if resolved == "staged":
            return git_diff("--cached", timeout=90)
        if resolved == "worktree":
            return git_diff("HEAD", timeout=90) if spec == "worktree" else git_diff(timeout=90)
        if resolved == "HEAD~1":
            return git_diff("HEAD~1", timeout=90)
        return git_diff(resolved, timeout=90)
    except Exception:  # noqa: BLE001
        return ""


dtext = diff_text()

# --- quality bar resolution --------------------------------------------------
rigor_in = (state.get("rigor_in") or state.get("rigor") or "").strip()
surfaces_in = (state.get("surfaces_in") or state.get("surfaces") or "").strip()
resolved_rigor, resolved_surfaces, provenance = "production", "", "detected-default"
if rigor_in or surfaces_in:
    resolved_rigor = rigor_in or "production"
    resolved_surfaces = surfaces_in
    provenance = "passed"
else:
    for plan in sorted(glob.glob(os.path.join(proj, "plans", "PLAN-*.md"))):
        try:
            with open(plan, encoding="utf-8") as f:
                head = f.read(4000)
            m = re.match(r"\A---\n(.*?)\n---", head, re.S)
            if m and re.search(r"^status:\s*active\s*$", m.group(1), re.M):
                rig = re.search(r"^rigor:\s*(\S+)", m.group(1), re.M)
                sur = re.search(r"^surfaces:\s*(.+)$", m.group(1), re.M)
                if rig:
                    resolved_rigor = rig.group(1).strip()
                if sur:
                    resolved_surfaces = sur.group(1).strip("[] \n")
                provenance = "plan"
                break
        except OSError:
            continue

SURFACE_PATTERNS = [
    ("db-migration", r"migrations?/|\.sql$|schema\.(rb|prisma|sql)"),
    ("iac", r"\.tf$|helm|charts?/|Dockerfile|docker-compose|k8s/|manifests?/"),
    ("ci-cd", r"\.github/workflows/|\.gitlab-ci|Jenkinsfile|\.circleci/"),
    ("worker", r"workers?/|jobs?/|consumers?/|cron|celery|sidekiq|river"),
    ("rest-api", r"routes?|handlers?|controllers?|endpoints?|\bapi\b|\.proto$|openapi|swagger|graphql|resolvers?"),
    ("cli", r"\bcmd/|\bcli\b"),
    ("library", r"go\.mod$|package\.json$|Cargo\.toml$|pyproject\.toml$|setup\.py$|__init__\.py$"),
]
if provenance == "detected-default" and files:
    detected = []
    for surface, pat in SURFACE_PATTERNS:
        if any(re.search(pat, f, re.I) for f in files):
            detected.append(surface)
    resolved_surfaces = ", ".join(detected)

out["resolved_rigor"] = resolved_rigor
out["resolved_surfaces"] = resolved_surfaces
out["bar_provenance"] = provenance

# --- conventions pointer ------------------------------------------------------
conv = []
for pat in ("CLAUDE.md", "COYOTE.md", "CONTRIBUTING.md", ".golangci*", ".eslintrc*",
            "rustfmt.toml", ".rubocop.yml", "ruff.toml", ".editorconfig", "Makefile"):
    conv.extend(sorted(glob.glob(os.path.join(proj, pat)))[:2])
out["conventions"] = ", ".join(os.path.relpath(p, proj) for p in conv) or "none found"

# --- review-miss ledger -------------------------------------------------------
ledger_text = ""
for cand in (
    os.path.join(os.path.expanduser("~"), ".config", "coyote", "share", "review-misses.md"),
    os.path.join(os.path.expanduser("~"), ".config", "coyote", "review-misses.md"),
):
    if os.path.isfile(cand):
        try:
            with open(cand, encoding="utf-8") as f:
                ledger_text = f.read()
        except OSError:
            pass
        break

matches = []
if ledger_text:
    try:
        repo_name = os.path.basename(git("rev-parse", "--show-toplevel").strip())
    except Exception:  # noqa: BLE001
        repo_name = os.path.basename(os.path.abspath(proj))
    keywords = {repo_name.lower()}
    keywords.update(s.strip().lower() for s in resolved_surfaces.split(",") if s.strip())
    for f in files:
        keywords.update(p.lower() for p in re.split(r"[/_.-]", f) if len(p) >= 4)
    entries = re.split(r"(?=^## MISS-)", ledger_text, flags=re.M)
    for entry in entries:
        if not entry.startswith("## MISS-"):
            continue
        body = entry.lower()
        if any(k in body for k in keywords):
            lines = entry.strip().splitlines()
            matches.append("\n".join(lines[:8]))
        if len(matches) >= 8:
            break
out["ledger_matches"] = "\n\n".join(matches) if matches else "(no matching ledger entries)"

# --- repo-history sweep -------------------------------------------------------
history = []
fragile = []
try:
    if files:
        log = git("log", "--oneline", "-15", "--", *files[:100])
        history.append(log.strip()[:2000])
        per_file = {}
        for f in files[:50]:
            try:
                fl = git("log", "--oneline", "-10", "--", f)
            except Exception:  # noqa: BLE001
                continue
            hits = [l for l in fl.splitlines() if re.search(r"\b(fix|revert|hotfix)\b", l, re.I)]
            if len(hits) >= 2:
                fragile.append(f)
                per_file[f] = hits[:2]
        for f, hits in per_file.items():
            history.append(f"FRAGILE: {f} — {len(hits)}+ fix/revert commits recently — raise scrutiny")
except Exception as e:  # noqa: BLE001
    notes.append(f"history sweep failed: {e}")

# gh one-level-deeper: PR review comments for fragile files (bounded, silent skip)
try:
    if fragile:
        remote = git("remote", "get-url", "origin").strip()
        m = re.search(r"github\.com[:/]([^/]+/[^/.]+)", remote)
        if m:
            repo_slug = m.group(1)
            env = scrubbed_env()
            shas = []
            for f in fragile[:2]:
                lg = git("log", "--format=%H", "-2", "--", f)
                shas.extend(lg.split())
            pr_nums = []
            for sha in shas[:3]:
                r = subprocess.run(
                    ["gh", "api", f"repos/{repo_slug}/commits/{sha}/pulls", "--jq", ".[].number"],
                    capture_output=True, encoding="utf-8", errors="replace", timeout=30, env=env,
                )
                if r.returncode == 0:
                    pr_nums.extend(n for n in r.stdout.split() if n.isdigit())
            seen = []
            for n in pr_nums:
                if n not in seen:
                    seen.append(n)
            comments = []
            for n in seen[:3]:
                r = subprocess.run(
                    ["gh", "api", f"repos/{repo_slug}/pulls/{n}/comments",
                      "--jq", r'.[] | "\(.path): \(.body)"'],
                    capture_output=True, encoding="utf-8", errors="replace", timeout=30, env=env,
                )
                if r.returncode == 0:
                    for line in r.stdout.splitlines():
                        path = line.split(":", 1)[0]
                        if any(path in f or f in path for f in files):
                            comments.append(line[:200])
                if len(comments) >= 6:
                    break
            if comments:
                history.append("Prior PR review comments on fragile paths:\n" + "\n".join(comments[:6]))
except Exception:  # noqa: BLE001
    pass  # offline / not GitHub / no gh — silent by design

out["history_notes"] = "\n".join(h for h in history if h) or "(no notable history)"

# --- deterministic verdict-trigger signals -----------------------------------
def any_path(pattern):
    return any(re.search(pattern, f, re.I) for f in files)


def added_code_lines():
    """(path, added line) pairs from the diff body, comment-shaped lines dropped."""
    pairs, path = [], ""
    for l in dtext.splitlines():
        if l.startswith("+++ "):
            path = l[4:]
            path = path[2:] if path.startswith("b/") else path
        elif l.startswith("+") and path:
            body = l[1:].lstrip()
            if not body.startswith(("//", "#", "/*", "*")):
                pairs.append((path, body))
    return pairs


# Same path shapes as agents/.shared/diff_signals.py TESTS_RE and DOCS_RE.
TEST_PATH_RE = (
    r"(^|/)tests?/|(^|/)testdata/|(^|/)__tests__/|^spec/"
    r"|_test\.|\.test\.|(^|/)test_|_spec\.|\.spec\."
)
DOCS_PATH_RE = (
    r"\.(md|rst|adoc)$|(^|/)docs?/.*\.txt$"
    r"|(^|/)(readme|changelog|changes|history|license|licence|copying|notice|authors|contributing)[^/]*\.txt$"
)


def auth_bearing_path(f):
    # Tests and docs mention auth vocabulary without changing an auth surface.
    return not re.search(TEST_PATH_RE, f, re.I) and not re.search(DOCS_PATH_RE, f, re.I)


migration_files = [f for f in files if re.search(r"migrations?/|\.sql$", f, re.I)]
mig_added = "\n".join(
    l for l in dtext.splitlines()
    if l.startswith("+") and not l.startswith("+++")
) if migration_files else ""
out["destructive_migration"] = bool(
    migration_files
    and re.search(r"(?i)drop\s+(table|column)|rename\s+(table|column|to)|alter\s+\S+\s+drop", mig_added)
)
# review-gauntlet/scripts/signals.py keeps a wider definition on purpose: over-firing
# there only adds a lane, while a hit here forces a human signature. Cookie,
# session and token stay out of the content regex: they name plumbing far more
# often than an auth decision.
out["touches_auth"] = bool(
    any(
        auth_bearing_path(f)
        and re.search(r"auth(?!or(?!i[sz]))|login|logout|permission|rbac|\bacl\b|credential", f, re.I)
        for f in files
    )
    or any(
        auth_bearing_path(f)
        and re.search(
            r"authenticat|authori[sz]|oauth|password|jwt|credential|secret|permission"
            r"|rbac|\bacl\b|csrf|saml|oidc|\bsso\b|\bmfa\b|\botp\b|bearer",
            l,
            re.I,
        )
        for f, l in added_code_lines()
    )
)
out["consumer_surface"] = any_path(
    r"routes?|handlers?|\bapi\b|endpoints?|\bcmd/|\bcli\b|\.proto$|openapi|swagger|controllers?|graphql"
)

if notes:
    out["facts_note"] = "; ".join(notes)[:800]
print(json.dumps(out))
