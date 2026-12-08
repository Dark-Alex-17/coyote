#!/usr/bin/env bash
set -e

# @describe Apply a unified-diff patch to a file at the specified path. Use this for editing an existing file. It's the
# PREFERRED way to modify a file. Prefer this over fs_write whenever the file already exists: it sends less data,
# preserves unchanged content automatically, and is less prone to accidental data loss from full rewrites.
# Use fs_write only when you are creating a new file or doing a complete rewrite where most of the content changes.
#
# CRITICAL — the patch is matched byte-for-byte. There is no fuzzy matching, no whitespace tolerance, and no context shift:
# - Context lines (prefixed with a single space) and removed lines (prefixed with '-') must equal the file content exactly.
#   If unsure, fs_cat the file first and copy the bytes verbatim into your patch.
# - JSON-escape the contents string ONCE. Each literal backslash in the file becomes \\ in the JSON contents string. So a
#   shell line containing s|\\"|"|g must appear in JSON as s|\\\\\"|\"|g — NOT s|\\\\\\\"|\\\"|g. Over-escaping backslashes
#   is the most common cause of "unable to apply patch" failures, especially in files with sed/jq/regex pipelines or
#   embedded Python with quoted strings.
# - Hunks are applied in order; the first hunk that fails aborts the whole patch — later hunks are NOT attempted.
# - Hunks anchor at the FIRST exact match of their context in the file, so include enough context to make each hunk
#   unique. Hunks must appear in file order.
# - Every hunk needs at least one context or removed line to anchor it; a hunk containing only additions is an error.
# - Unrecognized lines inside a hunk are hard errors: every hunk line must start with ' ' (context), '-' (removal),
#   or '+' (addition).
# - If you've edited this file in earlier tool calls, fs_cat it again before composing the patch. A stale view of the file
#   produces context lines that no longer match.
# - On failure the error message names the failing hunk and shows the expected-vs-actual line. Fix that specific line and
#   retry — do not blindly resend a near-identical patch.
#
# For files with heavy escaping (sed/jq/regex pipelines, shell with embedded heredocs, deeply quoted strings), prefer
# fs_write over chained fs_patch hunks to replace the entire file with the full new contents (i.e. original content +
# your changes).

# @option --path! The path of the file to apply the patch to
# @option --content! The patch to apply to the file

# @env LLM_OUTPUT=/dev/stdout The output path

# shellcheck disable=SC1090
source "$LLM_PROMPT_UTILS_FILE"

# shellcheck disable=SC2154
main() {
		# Command substitution strips *all* trailing newlines and `jq -r` appends one
		# of its own, so read with `-j` and pin the real end of the content with a
		# sentinel that is removed afterwards.
		argc_contents="$(jq -j '.content' <<< "$LLM_TOOL_RAW_JSON"; printf x)"
		argc_contents="${argc_contents%x}"
    argc_path="$(jq -r '.path' <<< "$LLM_TOOL_RAW_JSON")"

    if [[ ! -f "$argc_path" ]]; then
        error "Unable to find the specified file: $argc_path"
        exit 1
    fi

		# Same sentinel guard on the patched result, otherwise the trailing newline
		# is stripped again on the way back out. `rc` preserves patch_file's exit
		# status so a failure still aborts under `set -e`.
		new_contents="$(patch_file "$argc_path" <(printf "%s" "$argc_contents"); rc=$?; printf x; exit "$rc")"
		new_contents="${new_contents%x}"

		# awk newline-terminates every printed line, so patching a file that lacks
		# a final newline would silently add one. Preserve the original file's
		# final-newline state instead.
		if [[ -n "$(tail -c 1 "$argc_path")" ]]; then
			new_contents="${new_contents%$'\n'}"
		fi

    # git names the side read from stdin `-`; name it after the file it
    # replaces, as the `--- a/` line does. Quoted paths (core.quotePath) are
    # left as git wrote them. Only the header, before the first hunk, is
    # rewritten, so a changed line that reads like one is shown as it is.
    # The flags pin plain output and the `a/` and `b/` prefixes whatever the
    # user's git config says, because the awk offsets count from them: 13 is
    # `diff --git a/`, 4 is ` b/-` and 6 is `--- a/`.
    printf "%s" "$new_contents" | git -c core.quotePath=false diff --no-color --no-ext-diff --no-textconv --no-index --src-prefix=a/ --dst-prefix=b/ -- "$argc_path" - | awk '
        /^@@/ { hunks = 1 }
        !hunks && NR == 1 && /^diff --git a\// && / b\/-$/ { $0 = substr($0, 1, length($0) - 1) substr($0, 14, length($0) - 17) }
        !hunks && /^--- a\// && old == "" { old = substr($0, 7) }
        !hunks && /^\+\+\+ b\/-$/ && !named && old != "" { $0 = "+++ b/" old; named = 1 }
        { print }
    ' || true

    guard_operation "Apply changes?" "$(_to_real_path "$argc_path")"

    printf "%s" "$new_contents" > "$argc_path"

    info "Applied the patch to: $argc_path" >> "$LLM_OUTPUT"
}
