#!/usr/bin/env bash
set -eo pipefail
# shellcheck disable=SC1090
source "$LLM_ROOT_DIR/agents/.shared/utils.sh"

# @env LLM_OUTPUT=/dev/stdout
# @env LLM_AGENT_VAR_PROJECT_DIR=.
# @describe Security reviewer tools

_project_dir() {
  local dir="${LLM_AGENT_VAR_PROJECT_DIR:-.}"
  (cd "${dir}" 2>/dev/null && pwd) || echo "${dir}"
}

# @cmd Internal dynamic-instructions hook - renders instructions.md against the agent variables. Not for model use.
_instructions() {
  render_instructions "$LLM_AGENT_ROOT_DIR/instructions.md" >> "$LLM_OUTPUT"
}

# @cmd Get the git diff to review for security flaws. Returns staged changes, or unstaged if nothing is staged, or the HEAD~1 diff if the working tree is clean.
# @option --base Optional base ref to diff against (e.g., "main", "HEAD~3", a commit SHA, or a PR base branch). Bare refs are diffed from their merge-base with HEAD; pass an explicit "a..b" range to override.
get_diff() {
  local project_dir
  project_dir=$(_project_dir)
  # shellcheck disable=SC2154
  local base="${argc_base:-}"

  local diff_output=""
  if [[ -n "${base}" ]]; then
    local resolved rc=0
    resolved=$(resolve_diff_base "${project_dir}" "${base}") || rc=$?
    if ((rc == 2)); then
      return 1
    elif ((rc)); then
      echo "No merge-base between '${base}' and HEAD; diffing against '${base}' directly." >> "$LLM_OUTPUT"
    fi
    diff_output=$(cd "${project_dir}" && git diff --no-ext-diff --no-textconv "${resolved}" -- 2>&1) || true
  else
    diff_output=$(cd "${project_dir}" && git diff --no-ext-diff --no-textconv --cached 2>&1) || true
    if [[ -z "${diff_output}" ]]; then
      diff_output=$(cd "${project_dir}" && git diff --no-ext-diff --no-textconv 2>&1) || true
    fi
    if [[ -z "${diff_output}" ]]; then
      diff_output=$(cd "${project_dir}" && git diff --no-ext-diff --no-textconv HEAD~1 2>&1) || true
    fi
  fi

  if [[ -z "${diff_output}" ]]; then
    echo "No changes found to review in ${project_dir}." >> "$LLM_OUTPUT"
    return 0
  fi

  local file_count
  file_count=$(echo "${diff_output}" | grep -c '^diff --git' || true)
  {
    echo "Diff contains changes to ${file_count} file(s):"
    echo ""
    echo "${diff_output}"
  } >> "$LLM_OUTPUT"
}

# @cmd Get the list of changed files with stats (a quick map of the attack surface under review).
# @option --base Optional base ref to diff against. Bare refs are diffed from their merge-base with HEAD; pass an explicit "a..b" range to override.
get_changed_files() {
  local project_dir
  project_dir=$(_project_dir)
  local base="${argc_base:-}"

  local stat_output=""
  if [[ -n "${base}" ]]; then
    local resolved rc=0
    resolved=$(resolve_diff_base "${project_dir}" "${base}") || rc=$?
    if ((rc == 2)); then
      return 1
    elif ((rc)); then
      echo "No merge-base between '${base}' and HEAD; diffing against '${base}' directly." >> "$LLM_OUTPUT"
    fi
    stat_output=$(cd "${project_dir}" && git diff --stat --no-ext-diff --no-textconv "${resolved}" -- 2>&1) || true
  else
    stat_output=$(cd "${project_dir}" && git diff --cached --stat --no-ext-diff --no-textconv 2>&1) || true
    if [[ -z "${stat_output}" ]]; then
      stat_output=$(cd "${project_dir}" && git diff --stat --no-ext-diff --no-textconv 2>&1) || true
    fi
    if [[ -z "${stat_output}" ]]; then
      stat_output=$(cd "${project_dir}" && git diff --stat --no-ext-diff --no-textconv HEAD~1 2>&1) || true
    fi
  fi

  if [[ -z "${stat_output}" ]]; then
    echo "No changes found in ${project_dir}." >> "$LLM_OUTPUT"
    return 0
  fi

  {
    echo "Changed files:"
    echo ""
    echo "${stat_output}"
  } >> "$LLM_OUTPUT"
}
