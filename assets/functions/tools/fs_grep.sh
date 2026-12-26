#!/usr/bin/env bash
set -e

# @describe Search file contents using regular expressions. Returns matching file paths and lines.
# Use this to find relevant code before reading files. Much faster than reading files to search.
# --path accepts either a directory (recursive search with exclude rules applied) or a single file.

# @option --pattern! The regex pattern to search for in file contents
# @option --path The directory OR file to search in (defaults to current working directory)
# @option --include File pattern to filter by (e.g. "*.rs", "*.{ts,tsx}", "*.py"). Ignored when --path is a single file.

# @env LLM_OUTPUT=/dev/stdout The output path

# Review lanes ground relative paths in the checkout under review and refuse
# reads in another clone of the same repository (utils/review-paths.sh).
if [[ -n "${LLM_PROMPT_UTILS_FILE:-}" ]]; then
    _review_lib="$(dirname "$LLM_PROMPT_UTILS_FILE")/review-paths.sh"
else
    _review_lib="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../utils/review-paths.sh"
fi
if [[ -f "$_review_lib" ]]; then
    # shellcheck source=/dev/null
    source "$_review_lib"
else
    review_ground_path() {
        if [[ "${LLM_AGENT_VAR_REVIEW_GROUNDING:-}" == "1" ]]; then
            echo "Refused: the review path guard ($_review_lib) is not installed; reinstall the built-in functions." >> "$LLM_OUTPUT"
            return 1
        fi
        REVIEW_GROUNDED_PATH="$1"
    }
fi

MAX_RESULTS=50
MAX_LINE_LENGTH=2000

main() {
    # shellcheck disable=SC2154
    local search_pattern="$argc_pattern"
    local search_path="${argc_path:-.}"
    local include_filter="${argc_include:-}"
    review_ground_path "$search_path" || return 0
    search_path="$REVIEW_GROUNDED_PATH"

    if [[ ! -e "$search_path" ]]; then
        echo "Error: path not found: $search_path" >&2
        exit 1
    fi

    # --binary-files=text: GNU grep's binary heuristic false-positives on valid
    # UTF-8 source files >=128KiB when a multibyte character straddles an
    # internal read-buffer boundary, silently returning zero matches. This tool
    # only searches text, so always force text mode.
    # --devices=skip: opening a FIFO or a device blocks grep forever.
    local grep_args=(-nH --color=never --binary-files=text --devices=skip)

    if [[ -d "$search_path" ]]; then
        # pwd -P resolves `/.` and symlinks, which a string compare against
        # `/` would miss. It keeps a leading `//`, which POSIX leaves
        # implementation-defined and every supported system treats as `/`.
        local resolved
        resolved=$(CDPATH='' cd -- "$search_path" && pwd -P) || resolved=""
        if [[ "$resolved" == "/" || "$resolved" == "//" ]]; then
            echo "Error: refusing to search the whole filesystem ($search_path is /). Pass --path a project directory instead." >> "$LLM_OUTPUT"
            return 0
        fi

        # Use -r (not -R) so symlinks to directories are NOT followed - this avoids
        # infinite loops on pathological symlink cycles (e.g. `ln -s . loop`).
        grep_args+=(-r)
        grep_args+=(
            --exclude-dir='.git'
            --exclude-dir='node_modules'
            --exclude-dir='target'
            --exclude-dir='dist'
            --exclude-dir='build'
            --exclude-dir='__pycache__'
            --exclude-dir='vendor'
            --exclude-dir='.build'
            --exclude-dir='.next'
            --exclude='*.min.js'
            --exclude='*.min.css'
            --exclude='*.map'
            --exclude='*.lock'
            --exclude='package-lock.json'
        )
        if [[ -n "$include_filter" ]]; then
            grep_args+=("--include=$include_filter")
        fi
    fi
    # If --path is a single file, --include and the exclude rules are ignored
    # (they only matter when recursing into a directory tree).

    local results
    # tr strips NUL bytes from matches in real binary files (text mode searches
    # them), which would otherwise trigger bash's "ignored null byte in input"
    # warning in the command substitution. -I can't be used instead: it overrides
    # --binary-files=text and re-skips the misdetected UTF-8 files noted above.
    results=$(grep "${grep_args[@]}" -E "$search_pattern" "$search_path" 2>/dev/null | tr -d '\0' | head -n "$MAX_RESULTS") || true

    if [[ -z "$results" ]]; then
        echo "No matches found for: $search_pattern" >> "$LLM_OUTPUT"
        return 0
    fi

    echo "$results" | while IFS= read -r line; do
        if [[ ${#line} -gt $MAX_LINE_LENGTH ]]; then
            line="${line:0:$MAX_LINE_LENGTH}... (truncated)"
        fi

        echo "$line"
    done >> "$LLM_OUTPUT"

    local count
    count=$(echo "$results" | wc -l)
    if [[ "$count" -ge "$MAX_RESULTS" ]]; then
        printf "\n(Results limited to %s matches. Narrow your search with --include or a more specific pattern.)\n" "$MAX_RESULTS" >> "$LLM_OUTPUT"
    fi
}
