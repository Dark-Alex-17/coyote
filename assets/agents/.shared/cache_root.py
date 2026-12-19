#!/usr/bin/env python3
"""Where the gates keep their records: a per-user cache directory outside
every repository, one subdirectory per repository.

The cache root is COYOTE_CACHE_DIR when it is set (the engine's own cache
override), else `%LOCALAPPDATA%\\coyote` on Windows, matching the engine's
dirs::cache_dir(), and `${XDG_CACHE_HOME:-~/.cache}/coyote` everywhere else,
macOS included. Under it,
`<repo-id>` is the first 16 hex digits of the sha256 of the real path of
`git rev-parse --git-common-dir`, then `-` and the repository's directory
name, so every linked worktree of one repository shares it and two
repositories never do. Each kind of record (coyote-baselines,
coyote-verification, gauntlet-rounds) is a directory below that, created
with mode 0700.

Project detection (.shared/utils.sh detect_project) caches what it found
for a directory in `<repo-id>/coyote-project/<dir-id>.json`, where
`<dir-id>` is the first 16 hex digits of the sha256 of the directory's real
path: linked worktrees share a repo-id but may hold different runner files.
A directory outside git uses `nogit-<dir-id>` as its repo-id.

Older runs kept coyote-baselines and coyote-verification inside git, at
`<git-common-dir>/<kind>` and, before that, `git rev-parse --git-path
<kind>`. legacy_dirs names those so readers still find what was stored
there; nothing is written there any more.

CLI:
  cache_root.py cache-root DIR KIND   prints the directory KIND is written to
                                      for the repository holding DIR
                                      (created), then each older directory
                                      still read, one per line
  cache_root.py project-cache DIR     prints the detection cache file for
                                      DIR (its directory created)
"""

import argparse
import hashlib
import os
import re
import subprocess
import sys

GIT_SECS = 60
APP = "coyote"
KINDS = ("coyote-baselines", "coyote-verification", "gauntlet-rounds")
PROJECT_KIND = "coyote-project"
# A caller resolves the same directories many times in one run (base_suite
# walks up to 50 commits), and git's answer for a path does not change.
_resolved = {}


def _git(path, *args, timeout=GIT_SECS):
    r = subprocess.run(
        ["git", "-C", path, *args],
        capture_output=True,
        encoding="utf-8",
        errors="replace",
        timeout=timeout,
        stdin=subprocess.DEVNULL,
    )
    if r.returncode != 0:
        raise RuntimeError(f"git {args[0]} failed: {(r.stderr or r.stdout).strip()[:300]}")
    return r.stdout.strip()


def _rev_parse_path(path, *args, timeout=GIT_SECS):
    key = (os.path.realpath(path), args)
    if key not in _resolved:
        found = _git(path, "rev-parse", *args, timeout=timeout)
        _resolved[key] = os.path.realpath(found if os.path.isabs(found) else os.path.join(path, found))
    return _resolved[key]


def root():
    """The cache root every repository's directory lives under, as a real path,
    since base_suite compares worktree paths with real paths."""
    override = os.environ.get("COYOTE_CACHE_DIR")
    if override:
        return os.path.realpath(override)
    if os.name == "nt" and os.environ.get("LOCALAPPDATA"):
        return os.path.join(os.path.realpath(os.environ["LOCALAPPDATA"]), APP)
    xdg = os.environ.get("XDG_CACHE_HOME")
    if xdg and os.name != "nt":
        return os.path.join(os.path.realpath(xdg), APP)
    return os.path.join(os.path.realpath(os.path.expanduser("~")), ".cache", APP)


def common_dir(path, timeout=GIT_SECS):
    return _rev_parse_path(path, "--git-common-dir", timeout=timeout)


def repo_id(path, timeout=GIT_SECS):
    common = common_dir(path, timeout)
    digest = hashlib.sha256(common.encode("utf-8")).hexdigest()[:16]
    name = os.path.basename(common)
    if name == ".git":
        name = os.path.basename(os.path.dirname(common))
    elif name.endswith(".git"):
        name = name[: -len(".git")]
    name = re.sub(r"[^A-Za-z0-9._-]", "_", name).strip(".") or "repo"
    return f"{digest}-{name}"


def _make_private(repo, directory):
    """Creates the repository's directory and `directory` below it with mode
    0700; os.makedirs would give that mode to the last directory only."""
    os.makedirs(os.path.dirname(repo), exist_ok=True)
    for d in (repo, directory):
        try:
            os.mkdir(d, 0o700)
        except FileExistsError:
            pass


def kind_dir(path, kind, create=False, timeout=GIT_SECS):
    """The directory `kind` is written to for the repository holding `path`,
    with `create` made as _make_private does."""
    repo = os.path.join(root(), repo_id(path, timeout))
    directory = os.path.join(repo, kind)
    if create:
        _make_private(repo, directory)
    return directory


def project_cache_file(path, create=False, timeout=GIT_SECS):
    """The detection cache file for directory `path`, with `create` making
    its directory as _make_private does."""
    real = os.path.realpath(path)
    dir_id = hashlib.sha256(real.encode("utf-8")).hexdigest()[:16]
    try:
        repo = repo_id(real, timeout)
    except (OSError, RuntimeError, subprocess.SubprocessError):
        repo = f"nogit-{dir_id}"
    directory = os.path.join(root(), repo, PROJECT_KIND)
    if create:
        _make_private(os.path.dirname(directory), directory)
    return os.path.join(directory, f"{dir_id}.json")


def legacy_dirs(path, kind, timeout=GIT_SECS):
    """The in-git directories older runs wrote `kind` to, which are only read."""
    found = [os.path.join(common_dir(path, timeout), kind)]
    try:
        old = _rev_parse_path(path, "--git-path", kind, timeout=timeout)
    except RuntimeError:
        return found
    if old not in found:
        found.append(old)
    return found


def read_dirs(path, kind, create=False, timeout=GIT_SECS):
    """kind_dir first, then legacy_dirs: the order a reader looks in."""
    return [kind_dir(path, kind, create, timeout), *legacy_dirs(path, kind, timeout)]


def main(argv=None):
    parser = argparse.ArgumentParser(prog="cache_root.py")
    sub = parser.add_subparsers(dest="action", required=True)
    p = sub.add_parser("cache-root")
    p.add_argument("dir")
    p.add_argument("kind", choices=KINDS)
    p = sub.add_parser("project-cache")
    p.add_argument("dir")
    args = parser.parse_args(argv)
    try:
        if args.action == "project-cache":
            dirs = [project_cache_file(args.dir, create=True)]
        else:
            dirs = read_dirs(args.dir, args.kind, create=True)
    except (OSError, RuntimeError, subprocess.SubprocessError) as e:
        print(f"cache_root.py: {str(e)[:300]}", file=sys.stderr)
        return 1
    print("\n".join(dirs))
    return 0


if __name__ == "__main__":
    sys.exit(main())
