#!/usr/bin/env bash

set -e

# @env LLM_OUTPUT=/dev/stdout The output path

# These tools run without a confirmation prompt and their arguments can come
# from untrusted web pages, so no argument ever reaches git as an option, a
# URL scheme or a path outside CLONE_ROOT.
CLONE_ROOT=/tmp/coyote-librarian
GREP_MAX_LINES=200

export GIT_ALLOW_PROTOCOL=https
export GIT_CONFIG_NOSYSTEM=1
# A user's url.<base>.insteadOf rewrite (https to ssh is common) would turn
# every clone into an ssh fetch that GIT_ALLOW_PROTOCOL then rejects.
export GIT_CONFIG_GLOBAL=/dev/null
export GIT_TERMINAL_PROMPT=0
export GIT_PAGER=cat

_fail() {
    printf 'error: %s\n' "$1" >&2
    exit 1
}

_git() {
    git -c core.hooksPath=/dev/null -c core.fsmonitor=false "$@"
}

_validate_repo() {
    local repo="$1"
    [[ "$repo" =~ ^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$ ]] \
        || _fail "repo must be <owner>/<name> using only letters, digits, '.', '_' and '-': $repo"
    [[ "$repo" != *..* ]] || _fail "repo must not contain '..': $repo"
    local part
    for part in "${repo%%/*}" "${repo#*/}"; do
        [[ "$part" != [-.]* ]] || _fail "repo owner and name must not start with '-' or '.': $repo"
    done
}

_repo_url() {
    printf 'https://github.com/%s\n' "$1"
}

_clone_dir() {
    printf '%s/%s-%s\n' "$CLONE_ROOT" "${1%%/*}" "${1#*/}"
}

# Another user on a shared host could pre-create the fixed path in /tmp, so it
# must be a real directory this user owns that nobody else can write into.
_prepare_clone_root() {
    mkdir -m 700 "$CLONE_ROOT" 2>/dev/null || true
    [[ ! -L "$CLONE_ROOT" ]] || _fail "$CLONE_ROOT is a symlink; refusing to use it"
    [[ -d "$CLONE_ROOT" ]] || _fail "$CLONE_ROOT is not a directory"
    [[ -O "$CLONE_ROOT" ]] || _fail "$CLONE_ROOT is owned by another user; refusing to use it"
    chmod 700 "$CLONE_ROOT"
}

# A clone is trusted only when this user owns it and its origin is the repo
# asked for: <owner>-<name> paths can collide, and git reads the clone's own
# .git/config on every call.
_is_trusted_clone() {
    local repo="$1" dir="$2"
    [[ ! -L "$dir" && -d "$dir/.git" && -O "$dir" && -O "$dir/.git" && -O "$dir/.git/config" ]] \
        || return 1
    [[ "$(_git -C "$dir" config --get remote.origin.url)" == "$(_repo_url "$repo")" ]]
}

_require_clone() {
    local repo="$1" dir
    dir="$(_clone_dir "$repo")"
    [[ ! -L "$CLONE_ROOT" && -O "$CLONE_ROOT" ]] \
        || _fail "$CLONE_ROOT is missing or not owned by this user; call oss_clone first"
    _is_trusted_clone "$repo" "$dir" \
        || _fail "$repo is not cloned at $dir by this user; call oss_clone first"
    printf '%s\n' "$dir"
}

# @cmd Check that a GitHub repository exists. Runs `git ls-remote https://github.com/<owner>/<name> HEAD`.
# @option --repo!  GitHub repository as owner/name, e.g. rust-lang/log
oss_repo_exists() {
    # shellcheck disable=SC2154
    local repo="$argc_repo"
    _validate_repo "$repo"
    local head
    head="$(_git ls-remote -- "$(_repo_url "$repo")" HEAD)" \
        || _fail "$repo was not found on github.com or is not reachable"
    printf '%s exists; HEAD %s\n' "$repo" "${head%%[[:space:]]*}" >> "$LLM_OUTPUT"
}

# @cmd Shallow-clone a GitHub repository to /tmp/coyote-librarian/<owner>-<name>. Runs `git clone --depth 1 --single-branch`. Reuses an existing clone made by this user.
# @option --repo!  GitHub repository as owner/name, e.g. rust-lang/log
oss_clone() {
    local repo="$argc_repo"
    _validate_repo "$repo"
    _prepare_clone_root
    local dir
    dir="$(_clone_dir "$repo")"
    if [[ -e "$dir" || -L "$dir" ]]; then
        _is_trusted_clone "$repo" "$dir" \
            || _fail "$dir exists but is not a clone of $repo owned by this user; refusing to use it"
        printf 'Reusing clone of %s at %s\n' "$repo" "$dir" >> "$LLM_OUTPUT"
        return
    fi
    _git clone --quiet --depth 1 --single-branch -- "$(_repo_url "$repo")" "$dir" \
        || _fail "cloning $repo failed"
    printf 'Cloned %s to %s\n' "$repo" "$dir" >> "$LLM_OUTPUT"
}

# @cmd Search the files of a cloned repository. Runs `git -C <clone> grep -n -I -e <pattern>`; output is capped at 200 lines.
# @option --repo!     GitHub repository as owner/name, already cloned with oss_clone
# @option --pattern!  Basic regular expression to search for
oss_grep() {
    local repo="$argc_repo"
    # shellcheck disable=SC2154
    local pattern="$argc_pattern"
    _validate_repo "$repo"
    local dir
    dir="$(_require_clone "$repo")"
    _git -C "$dir" grep -n -I -e "$pattern" | head -n "$GREP_MAX_LINES" >> "$LLM_OUTPUT"
    local status="${PIPESTATUS[0]}"
    # 141 is git grep killed by SIGPIPE once head has its lines, so the
    # output is already written; status 1 means git grep printed nothing.
    case "$status" in
        0 | 141) ;;
        1) printf 'No matches for %s in %s\n' "$pattern" "$repo" >> "$LLM_OUTPUT" ;;
        *) _fail "git grep failed in $repo with status $status" ;;
    esac
}

# @cmd List the latest commit hashes of a cloned repository, for citing a file at a fixed ref. Runs `git -C <clone> log -n 5 --format=%H`.
# @option --repo!  GitHub repository as owner/name, already cloned with oss_clone
oss_log() {
    local repo="$argc_repo"
    _validate_repo "$repo"
    local dir
    dir="$(_require_clone "$repo")"
    _git -C "$dir" log -n 5 --format=%H >> "$LLM_OUTPUT"
}
