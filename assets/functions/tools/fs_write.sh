#!/usr/bin/env bash
set -e

# @describe Write the FULL file contents to a file at the specified path. Use this for NEW files or COMPLETE rewrites
# only. For editing an existing file, prefer fs_patch. It's a surgical edit that preserves unchanged content, requires
# sending less data, and is less prone to accidental data loss.

# @option --path! The path of the file to write to
# @option --content! The full contents to write to the file

# @env LLM_OUTPUT=/dev/stdout The output path

# shellcheck disable=SC1090
source "$LLM_PROMPT_UTILS_FILE"

# shellcheck disable=SC2154
main() {
		# Command substitution strips *all* trailing newlines and `jq -r` appends one
		# of its own, so read with `-j` and pin the real end of the content with a
		# sentinel that is removed afterwards. Without this every written file loses
		# its final newline, which breaks formatters such as `cargo fmt --check`.
		argc_contents="$(jq -j '.content' <<< "$LLM_TOOL_RAW_JSON"; printf x)"
		argc_contents="${argc_contents%x}"
    argc_path="$(jq -r '.path' <<< "$LLM_TOOL_RAW_JSON")"

    if [[ -f "$argc_path" ]]; then
        # git names the side read from stdin `-`; name it after the file
        # it replaces, as the `--- a/` line does. Quoted paths (core.quotePath)
        # are left as git wrote them. Only the header, before the first hunk,
        # is rewritten, so a changed line that reads like one is shown as it is.
        # The flags pin plain output and the `a/` and `b/` prefixes whatever the
        # user's git config says, because the awk offsets count from them: 13 is
        # `diff --git a/`, 4 is ` b/-` and 6 is `--- a/`.
        printf "%s" "$argc_contents" | git -c core.quotePath=false diff --no-color --no-ext-diff --no-textconv --no-index --src-prefix=a/ --dst-prefix=b/ -- "$argc_path" - | awk '
            /^@@/ { hunks = 1 }
            !hunks && NR == 1 && /^diff --git a\// && / b\/-$/ { $0 = substr($0, 1, length($0) - 1) substr($0, 14, length($0) - 17) }
            !hunks && /^--- a\// && old == "" { old = substr($0, 7) }
            !hunks && /^\+\+\+ b\/-$/ && !named && old != "" { $0 = "+++ b/" old; named = 1 }
            { print }
        ' || true
        guard_operation "Apply changes?" "$(_to_real_path "$argc_path")"
    else
        guard_path "$argc_path" "Write '$argc_path'?"
        mkdir -p "$(dirname "$argc_path")"
    fi

    printf "%s" "$argc_contents" > "$argc_path"
    echo "The File contents were written to: $argc_path" >> "$LLM_OUTPUT"
}
