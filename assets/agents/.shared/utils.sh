#!/usr/bin/env bash
# Shared Agent Utilities - Minimal, focused helper functions
set -euo pipefail

#######################
## PROJECT DETECTION ##
#######################

# Detection results are cached in the user cache dir, never in the project:
# .shared/cache_root.py names the file (project-cache). A .coyote-project.json
# that older runs left in a project is neither read nor removed. Without
# python3 nothing is cached and detection simply runs every time.
_COYOTE_CACHE_ROOT_PY="$(cd "$(dirname "${BASH_SOURCE[0]}")" 2>/dev/null && pwd)/cache_root.py" || true

# Prints the detection cache file for a directory, its directory created.
# Usage: _project_cache_file "/path/to/project"
_project_cache_file() {
  local file
  file=$(python3 -B "${_COYOTE_CACHE_ROOT_PY}" project-cache "$1" 2>/dev/null) && [[ -n "${file}" ]] || return 1
  printf '%s' "${file%$'\r'}"
}

# Read cached project detection if valid
# Usage: _read_project_cache "/path/to/project"
# Returns: cached JSON on stdout (exit 0) or nothing (exit 1)
_read_project_cache() {
  local cache_file
  cache_file=$(_project_cache_file "$1") || return 1

  if [[ -f "${cache_file}" ]]; then
    local cached
    cached=$(cat "${cache_file}" 2>/dev/null) || return 1
    if echo "${cached}" | jq -e '.type and .build != null and .test != null and .check != null' &>/dev/null; then
      echo "${cached}"
      return 0
    fi
  fi
  return 1
}

# Write project detection result to cache
# Usage: _write_project_cache "/path/to/project" '{"type":"rust",...}'
_write_project_cache() {
  local json="$2"
  local cache_file
  cache_file=$(_project_cache_file "$1") || return 0

  echo "${json}" > "${cache_file}" 2>/dev/null || true
}

# _plain_listing runs a command that lists runner targets and prints its
# output as plain text. A shell forcing color (FORCE_COLOR, CLICOLOR_FORCE)
# makes runners wrap every target name in escape codes the target parsers
# never match, so the command runs without those and with NO_COLOR=1, and
# any escape sequence it prints regardless is stripped.
_plain_listing() {
  local esc
  esc=$(printf '\033')
  (unset FORCE_COLOR CLICOLOR_FORCE; NO_COLOR=1 "$@") 2>/dev/null |
    LC_ALL=C sed -E "s/${esc}\[[0-9;?]*[A-Za-z]//g; s/${esc}[()][A-Za-z0-9]//g"
}

_detect_heuristic() {
  local dir="$1"

  local runner="" runner_type="" runner_targets=""
  if [[ -f "${dir}/Taskfile.yml" || -f "${dir}/Taskfile.yaml" || -f "${dir}/taskfile.yml" || -f "${dir}/taskfile.yaml" ]]; then
    runner="task" runner_type="taskfile"
    runner_targets=$( (cd "${dir}" && _plain_listing task --list-all | sed -n 's/^\* \([^:[:space:]]*\):.*/\1/p') || true)
  elif [[ -f "${dir}/justfile" || -f "${dir}/Justfile" ]]; then
    runner="just" runner_type="just"
    runner_targets=$( (cd "${dir}" && _plain_listing just --summary | tr ' ' '\n') || true)
  elif [[ -f "${dir}/Makefile" || -f "${dir}/makefile" || -f "${dir}/GNUmakefile" ]]; then
    runner="make" runner_type="make"
    local mk mkfiles=()
    for mk in Makefile makefile GNUmakefile; do
      [[ -f "${dir}/${mk}" ]] && mkfiles+=("${dir}/${mk}")
    done
    runner_targets=$(_plain_listing sed -n -E 's/^([A-Za-z0-9_][A-Za-z0-9_.-]*):([^=].*)?$/\1/p' "${mkfiles[@]}" | sort -u || true)
  fi
  if [[ -n "${runner}" && -n "${runner_targets}" ]]; then
    _pick_target() {
      local c
      for c in "$@"; do
        if grep -qx "${c}" <<<"${runner_targets}"; then
          echo "${runner} ${c}"
          return 0
        fi
      done
      echo ""
    }
    local r_build r_test r_check r_lint r_fmt
    r_build=$(_pick_target build compile)
    r_test=$(_pick_target test tests unit)
    r_check=$(_pick_target check vet typecheck build)
    r_lint=$(_pick_target lint fmt-check)
    r_fmt=$(_pick_target fmt format)
    if [[ -n "${r_build}${r_test}${r_check}${r_lint}${r_fmt}" ]]; then
      echo "{\"type\":\"${runner_type}\",\"build\":\"${r_build}\",\"test\":\"${r_test}\",\"check\":\"${r_check}\",\"lint\":\"${r_lint}\",\"fmt\":\"${r_fmt}\"}"
      return 0
    fi
  fi

  # Rust
  if [[ -f "${dir}/Cargo.toml" ]]; then
    echo '{"type":"rust","build":"cargo build","test":"cargo test","check":"cargo check","lint":"cargo clippy --no-deps -- -D warnings","fmt":"cargo fmt"}'
    return 0
  fi

  # Default formatters get the tree's tracked and unignored files, never `.`:
  # a walk of `.` descends into nested work trees such as .worktrees/* and
  # rewrites other sessions' files, while git lists none of their files.
  # A tracked file deleted from the work tree is still listed, so the loop
  # drops every path that is gone before the formatter would fail on it; it
  # is plain bash because the gate runs the command in a fresh `bash -c`.
  # xargs -r keeps GNU xargs from running the formatter with no file (on
  # stdin) when the list is empty; BSD xargs accepts -r and never does.
  local scoped_files="git ls-files -z -c -o --exclude-standard --"
  local existing_only="while IFS= read -r -d '' f; do if test -e \"\$f\"; then printf '%s\\0' \"\$f\"; fi; done"

  # Go
  if [[ -f "${dir}/go.mod" ]]; then
    local go_lint=""
    if compgen -G "${dir}/.golangci.*" &>/dev/null && command -v golangci-lint &>/dev/null; then
      go_lint="golangci-lint run"
    fi
    DETECT_LINT=${go_lint} DETECT_FMT="${scoped_files} '*.go' | ${existing_only} | xargs -0 -r gofmt -w --" \
      jq -nc '{type: "go", build: "go build ./...", test: "go test ./...", check: "go vet ./...", lint: env.DETECT_LINT, fmt: env.DETECT_FMT}'
    return 0
  fi

  # Node.JS/Deno/Bun
  if [[ -f "${dir}/deno.json" ]] || [[ -f "${dir}/deno.jsonc" ]]; then
    echo '{"type":"deno","build":"deno task build","test":"deno test","check":"deno lint"}'
    return 0
  fi

  if [[ -f "${dir}/package.json" ]]; then
    local pm="npm"

    [[ -f "${dir}/bun.lockb" ]] || [[ -f "${dir}/bun.lock" ]] && pm="bun"
    [[ -f "${dir}/pnpm-lock.yaml" ]] && pm="pnpm"
    [[ -f "${dir}/yarn.lock" ]] && pm="yarn"

    # Emit only scripts the manifest actually declares (same introspection
    # contract as the runner tier: never guess a target into existence).
    _pkg_script() {
      local s
      for s in "$@"; do
        if jq -e --arg s "$s" '.scripts[$s] // empty' "${dir}/package.json" &>/dev/null; then
          echo "${pm} run ${s}"
          return 0
        fi
      done
      echo ""
    }
    local p_build p_test p_check p_lint p_fmt
    p_build=$(_pkg_script build compile)
    p_test=$(_pkg_script test)
    p_check=$(_pkg_script check typecheck tsc)
    p_lint=$(_pkg_script lint)
    p_fmt=$(_pkg_script fmt format prettier)
    echo "{\"type\":\"nodejs\",\"build\":\"${p_build}\",\"test\":\"${p_test}\",\"check\":\"${p_check}\",\"lint\":\"${p_lint}\",\"fmt\":\"${p_fmt}\"}"
    return 0
  fi

  # Python
  if [[ -f "${dir}/pyproject.toml" ]] || [[ -f "${dir}/setup.py" ]] || [[ -f "${dir}/setup.cfg" ]]; then
    local test_cmd="pytest"
    local check_cmd="ruff check ."

    if [[ -f "${dir}/poetry.lock" ]]; then
      test_cmd="poetry run pytest"
      check_cmd="poetry run ruff check ."
    elif [[ -f "${dir}/uv.lock" ]]; then
      test_cmd="uv run pytest"
      check_cmd="uv run ruff check ."
    fi

    DETECT_TEST=${test_cmd} DETECT_CHECK=${check_cmd} DETECT_FMT="${scoped_files} '*.py' '*.pyi' | ${existing_only} | xargs -0 -r ruff format --force-exclude --" \
      jq -nc '{type: "python", build: "", test: env.DETECT_TEST, check: env.DETECT_CHECK, lint: env.DETECT_CHECK, fmt: env.DETECT_FMT}'
    return 0
  fi

  # JVM (Maven)
  if [[ -f "${dir}/pom.xml" ]]; then
    echo '{"type":"java","build":"mvn compile","test":"mvn test","check":"mvn verify"}'
    return 0
  fi

  # JVM (Gradle)
  if [[ -f "${dir}/build.gradle" ]] || [[ -f "${dir}/build.gradle.kts" ]]; then
    local gw="gradle"
    [[ -f "${dir}/gradlew" ]] && gw="./gradlew"
    echo "{\"type\":\"java\",\"build\":\"${gw} build\",\"test\":\"${gw} test\",\"check\":\"${gw} check\"}"
    return 0
  fi

  # .NET / C#
  if compgen -G "${dir}/*.sln" &>/dev/null || compgen -G "${dir}/*.csproj" &>/dev/null; then
    echo '{"type":"dotnet","build":"dotnet build","test":"dotnet test","check":"dotnet build --warnaserrors"}'
    return 0
  fi

  # C/C++ (CMake)
  if [[ -f "${dir}/CMakeLists.txt" ]]; then
    echo '{"type":"cmake","build":"cmake --build build","test":"ctest --test-dir build","check":"cmake --build build"}'
    return 0
  fi

  # Ruby
  if [[ -f "${dir}/Gemfile" ]]; then
    local test_cmd="bundle exec rake test"
    [[ -f "${dir}/Rakefile" ]] && grep -q "rspec" "${dir}/Gemfile" 2>/dev/null && test_cmd="bundle exec rspec"
    echo "{\"type\":\"ruby\",\"build\":\"\",\"test\":\"${test_cmd}\",\"check\":\"bundle exec rubocop\"}"
    return 0
  fi

  # Elixir
  if [[ -f "${dir}/mix.exs" ]]; then
    echo '{"type":"elixir","build":"mix compile","test":"mix test","check":"mix credo"}'
    return 0
  fi

  # PHP
  if [[ -f "${dir}/composer.json" ]]; then
    echo '{"type":"php","build":"","test":"./vendor/bin/phpunit","check":"./vendor/bin/phpstan analyse"}'
    return 0
  fi

  # Swift
  if [[ -f "${dir}/Package.swift" ]]; then
    echo '{"type":"swift","build":"swift build","test":"swift test","check":"swift build"}'
    return 0
  fi

  # Zig
  if [[ -f "${dir}/build.zig" ]]; then
    echo '{"type":"zig","build":"zig build","test":"zig build test","check":"zig build"}'
    return 0
  fi

  return 1
}

# Gather lightweight evidence about a project for LLM analysis
# Usage: _gather_project_evidence "/path/to/project"
# Returns: evidence string on stdout
_gather_project_evidence() {
  local dir="$1"
  local evidence=""

  evidence+="Root files and directories:"$'\n'
  evidence+=$(ls -1 "${dir}" 2>/dev/null | head -50)
  evidence+=$'\n\n'

  evidence+="File extension counts:"$'\n'
  evidence+=$(find "${dir}" -type f \
    -not -path '*/.git/*' \
    -not -path '*/node_modules/*' \
    -not -path '*/target/*' \
    -not -path '*/dist/*' \
    -not -path '*/__pycache__/*' \
    -not -path '*/vendor/*' \
    -not -path '*/.build/*' \
    2>/dev/null \
    | sed 's/.*\.//' | sort | uniq -c | sort -rn | head -10)
  evidence+=$'\n\n'

  local config_patterns=("*.toml" "*.yaml" "*.yml" "*.json" "*.xml" "*.gradle" "*.gradle.kts" "*.cabal" "*.pro" "Makefile" "justfile" "Justfile" "Dockerfile" "Taskfile*" "BUILD" "WORKSPACE" "flake.nix" "shell.nix" "default.nix")
  local found_configs=0

  for pattern in "${config_patterns[@]}"; do
    if [[ ${found_configs} -ge 5 ]]; then
      break
    fi

    local files
    files=$(find "${dir}" -maxdepth 1 -name "${pattern}" -type f 2>/dev/null)

    while IFS= read -r f; do
      if [[ -n "${f}" && ${found_configs} -lt 5 ]]; then
        local basename
        basename=$(basename "${f}")
        evidence+="--- ${basename} (first 30 lines) ---"$'\n'
        evidence+=$(head -30 "${f}" 2>/dev/null)
        evidence+=$'\n\n'
        found_configs=$((found_configs + 1))
      fi
    done <<< "${files}"
  done

  echo "${evidence}"
}

# LLM-based project detection fallback
# Usage: _detect_with_llm "/path/to/project"
# Returns: JSON on stdout or empty (exit 1)
_detect_with_llm() {
  local dir="$1"
  local evidence
  evidence=$(_gather_project_evidence "${dir}")
  # Heredocs are read directly rather than through `$(cat <<EOF ...)`: bash 3.2
  # (macOS /bin/bash) scans `$(...)` for quotes without understanding heredocs,
  # so an apostrophe in the prose below makes the whole file unparseable there.
  # `read -d ''` returns 1 at EOF, hence the `|| true` under `set -e`.
  local prompt
  IFS= read -r -d '' prompt <<-EOF || true
		Analyze this project directory and determine the project type, primary language, and the correct shell commands to build, test, check (typecheck/vet), lint, and format it.

		PRIORITY RULE: if the project declares its own task-runner interface (a Taskfile, justfile, Makefile, package.json scripts, or similar), those declared targets ARE the correct commands — prefer them over generic ecosystem defaults, and never invent a target the interface does not declare.
		EOF
  prompt+=$'\n'"${evidence}"$'\n\n'
  local rules
  IFS= read -r -d '' rules <<-EOF || true
		Respond with ONLY a valid JSON object. No markdown fences, no explanation, no extra text.
		The JSON must have exactly these 6 keys:
		{"type":"<language>","build":"<build command>","test":"<test command>","check":"<typecheck/vet command>","lint":"<lint command>","fmt":"<format command>"}

		Rules:
		- "type" must be a single lowercase word (e.g. rust, go, python, nodejs, java, ruby, elixir, cpp, c, zig, haskell, scala, kotlin, dart, swift, php, dotnet, etc.)
		- If a command doesn't apply to this project, use an empty string, "" — NEVER guess a command that might not exist; a wrongly-guessed command is worse than an empty one
		- Use the most standard/common commands for the detected ecosystem
		- If you detect a package manager lockfile, use that package manager (e.g. pnpm over npm)
		EOF
  prompt+="${rules}"

  local llm_response
  llm_response=$(coyote --no-stream "${prompt}" 2>/dev/null) || return 1

  llm_response=$(echo "${llm_response}" | sed 's/^```json//;s/^```//;s/```$//' | tr -d '\n' | sed 's/^[[:space:]]*//')
  llm_response=$(echo "${llm_response}" | grep -o '{[^}]*}' | head -1)

  if echo "${llm_response}" | jq -e '.type and .build != null and .test != null and .check != null' &>/dev/null; then
    echo "${llm_response}" | jq -c '{type: (.type // "unknown"), build: (.build // ""), test: (.test // ""), check: (.check // ""), lint: (.lint // ""), fmt: (.fmt // "")}'
    return 0
  fi

  return 1
}

# Detect project type and return build/test commands
# Uses: cached result -> fast heuristics -> LLM fallback
detect_project() {
  local dir="${1:-.}"

  local cached
  if cached=$(_read_project_cache "${dir}"); then
    echo "${cached}" | jq -c '{type, build, test, check, lint: (.lint // ""), fmt: (.fmt // "")}'
    return 0
  fi

  local result
  if result=$(_detect_heuristic "${dir}"); then
    local enriched
    enriched=$(echo "${result}" | jq -c '. + {"_detected_by":"heuristic","_cached_at":"'"$(date -Iseconds)"'"}')

    _write_project_cache "${dir}" "${enriched}"

    echo "${result}"
    return 0
  fi

  if result=$(_detect_with_llm "${dir}"); then
    local enriched
    enriched=$(echo "${result}" | jq -c '. + {"_detected_by":"llm","_cached_at":"'"$(date -Iseconds)"'"}')

    _write_project_cache "${dir}" "${enriched}"

    echo "${result}"
    return 0
  fi

  echo '{"type":"unknown","build":"","test":"","check":""}'
}

# resolve_gate_dir maps a workspace root to the directory verification gates
# must run in. A delivery-repo worker's workspace root holds only dotfiles
# plus the clone, so gates aimed at the root detect nothing and silently
# no-op. When the root has no project markers and exactly ONE first-level
# git repo exists, gates run inside it; anything ambiguous stays at the root.
resolve_gate_dir() {
  local dir="${1:-.}"
  local m
  for m in Taskfile.yml Taskfile.yaml taskfile.yml Cargo.toml go.mod package.json pyproject.toml setup.py pom.xml build.gradle mix.exs Gemfile composer.json Makefile justfile Justfile CMakeLists.txt; do
    if [[ -e "${dir}/${m}" ]]; then
      echo "${dir}"
      return 0
    fi
  done
  local repos=() d
  for d in "${dir}"/*/; do
    [[ -d "${d}/.git" ]] && repos+=("${d}")
  done
  if [[ ${#repos[@]} -eq 1 ]]; then
    echo "${repos[0]%/}"
    return 0
  fi
  echo "${dir}"
}

# gate_prefix prints the command prefix a verification gate must run under,
# taken from the `build_lock` graph variable (exported to script nodes as
# LLM_AGENT_VAR_BUILD_LOCK). Prints nothing when unset or empty.
# Gate scripts go through run_gate and gate_ran rather than reading this.
gate_prefix() {
  printf '%s' "${LLM_AGENT_VAR_BUILD_LOCK:-}"
}

# gate_strip_prefix prints `cmd` without its leading copies of gate_prefix,
# each followed by whitespace. A command copied from an earlier `Ran:` line
# already holds the prefix, and a lock wrapper nested in itself waits on its
# own lock forever.
gate_strip_prefix() {
  local cmd=$1 prefix
  prefix=$(gate_prefix)
  if [[ -n "$prefix" ]]; then
    while [[ "$cmd" == "$prefix"[[:space:]]* ]]; do
      cmd=${cmd#"$prefix"}
      cmd=${cmd#"${cmd%%[![:space:]]*}"}
    done
  fi
  printf '%s' "$cmd"
}

# gate_ran prints the command run_gate effectively ran for `cmd`: the prefix
# and the command, or just the command when no prefix is set. Gate scripts
# use it for their `Ran:` lines.
gate_ran() {
  local ran
  ran="$(gate_prefix) $(gate_strip_prefix "$1")"
  printf '%s' "${ran# }"
}

# gate_unexport_agent_vars drops the export of every LLM_AGENT_VAR_* variable
# of the current shell, keeping its value.
gate_unexport_agent_vars() {
  local name
  for name in $(compgen -e LLM_AGENT_VAR_); do
    export -n "$name"
  done
}

# run_gate evals a gate command string, under gate_prefix when one is set.
# The whole command runs as ONE unit beneath the prefix (one lock for a
# compound `a && b`, and `FOO=bar cmd` keeps its leading assignment), so the
# prefix must accept a command to wrap, like `flock <path>` does. The command
# travels in GATE_CMD rather than being spliced into the eval'd string, so
# its quoting is never re-parsed. The inner shell re-applies the `-u` and
# `pipefail` options the gate scripts run under, so a piped or unbound-variable
# gate command fails the same way with or without a prefix. The inner shell
# sees only exported variables; a gate command must not depend on the gate
# script's own locals. The command runs in a subshell where the agent's
# LLM_AGENT_VAR_* variables keep their values (the prefix still resolves) but
# are not exported, so nothing the command starts sees them.
# Usage: output=$(cd "$dir" && run_gate "$cmd" 2>&1) || rc=$?
run_gate() {
  local cmd prefix
  cmd=$(gate_strip_prefix "$1")
  prefix=$(gate_prefix)
  (
    gate_unexport_agent_vars
    if [[ -n "$prefix" ]]; then
      GATE_CMD=$cmd eval "$prefix bash -c 'set -uo pipefail; eval \"\$GATE_CMD\"'"
    else
      eval "$cmd"
    fi
  )
}

# gate_infra_failure_line prints the line a build_lock wrapper writes when it
# could not run the gate at all, such as `<wrapper>: infra-failure <why>`: a
# line matching `^[a-z0-9_-]+: infra-failure ` (the space is required) in gate
# output `file` (stdin when omitted), taken only when exit code `rc` is 75 (no
# capacity within the wrapper's wait) or 255 (a remote run lost after it
# started). It fails when the run is not such an infra failure, which then
# never produced a verdict and must not be judged red.
# Usage: line=$(gate_infra_failure_line "$rc" "$out_file") || line=''
gate_infra_failure_line() {
  local rc=$1 line pattern='^[a-z0-9_-]+: infra-failure '
  [[ "$rc" == 75 || "$rc" == 255 ]] || return 1
  if (( $# > 1 )); then
    line=$(grep -E -m 1 "$pattern" "$2" 2>/dev/null) || return 1
  else
    line=$(grep -E -m 1 "$pattern" 2>/dev/null) || return 1
  fi
  printf '%s' "${line%$'\r'}"
}

# gate_infra_failure succeeds when gate_infra_failure_line finds a line.
# Usage: if gate_infra_failure "$rc" "$out_file"; then ...
gate_infra_failure() {
  gate_infra_failure_line "$@" >/dev/null
}

# trim_output bounds a command transcript before it is embedded in graph
# state (and from there into LLM prompts). Keeps the head and the tail —
# test runners put failures and `test result:` summaries at the end — and
# replaces the middle with a marker. Emits the text unchanged when it fits.
# Usage: trim_output "$output" [max_bytes]   (default 64 KiB, override via
#        COYOTE_GATE_OUTPUT_MAX_BYTES)
# Pure parameter expansion on purpose: a `printf | head -c` pipeline takes a
# SIGPIPE, and callers run under `set -e -o pipefail` (inherited from this file).
trim_output() {
  local text="${1-}"
  local max="${2:-${COYOTE_GATE_OUTPUT_MAX_BYTES:-65536}}"
  [[ "$max" =~ ^[0-9]+$ ]] || max=65536
  max=$(( 10#$max ))
  # Byte semantics for ${#text} and ${text:off:len}.
  local LC_ALL=C
  local bytes=${#text}
  if (( bytes <= max )); then
    printf '%s' "${text}"
    return 0
  fi
  local head_bytes=$(( max / 4 ))
  local tail_bytes=$(( max - head_bytes ))
  printf '%s' "${text:0:head_bytes}"
  printf '\n\n[... %d bytes trimmed: output exceeded %d bytes; showing the first %d and last %d ...]\n\n' \
    "$(( bytes - head_bytes - tail_bytes ))" "${max}" "${head_bytes}" "${tail_bytes}"
  printf '%s' "${text:bytes-tail_bytes}"
}

##########################
## GIT DIFF UTILITIES   ##
##########################

# Bare refs are diffed from their merge-base with HEAD (three-dot semantics) so
# commits that landed on the base after branching never surface as changes.
# Explicit `..` ranges pass through, and so does a checkpoint commit on top of
# HEAD that no ref holds, whose merge-base would be HEAD. Prints the base to
# diff from: an endpoint for `git diff <base>`, not always the start of a
# `<base>..HEAD` range, since a checkpoint is ahead of HEAD and a base with no
# merge-base shares no history with it. Returns 1 when there is no merge-base
# (printing the base as given) and 2, printing nothing, for an option-shaped
# base that git would read as a flag.
# Usage: resolve_diff_base <project_dir> <base>
resolve_diff_base() {
  local project_dir="$1" base="$2" mb head commit held
  case "${base}" in
    -*) echo "error: --base '${base}' starts with '-'; pass a ref, a commit SHA or an a..b range" >&2; return 2 ;;
    *..*) printf '%s' "${base}"; return ;;
  esac
  if mb=$(cd "${project_dir}" && git merge-base "${base}" HEAD 2>/dev/null) && [[ -n "${mb}" ]]; then
    head=$(cd "${project_dir}" && git rev-parse HEAD 2>/dev/null) || head=""
    commit=$(cd "${project_dir}" && git rev-parse --verify --quiet "${base}^{commit}" 2>/dev/null) || commit=""
    if [[ -n "${head}" && -n "${commit}" && "${mb}" == "${head}" && "${commit}" != "${head}" ]]; then
      # a commit some ref holds is a real base ahead of HEAD, never a checkpoint
      if held=$(cd "${project_dir}" && git for-each-ref --count=1 --contains "${commit}" 2>/dev/null) && [[ -z "${held}" ]]; then
        printf '%s' "${base}"
        return
      fi
    fi
    printf '%s' "${mb}"
  else
    printf '%s' "${base}"
    return 1
  fi
}

# Prints the output of git run in <project_dir>. When git fails it prints
# `error: git <subcommand> failed: <output>` instead and returns 1, so the
# caller can tell a refused revision from an empty change. Git's stderr only
# ever appears in that message, so a warning never reads as output.
# For commands whose nonzero status means failure, not --exit-code or --quiet.
# Usage: _git <project_dir> <subcommand> [args...]
_git() {
  local project_dir="$1" output err_file err rc=0
  shift
  if ! err_file=$(mktemp); then
    printf 'error: git %s failed: could not create a temporary file' "${1:-}"
    return 1
  fi
  output=$(cd "${project_dir}" && git "$@" 2>"${err_file}") || rc=$?
  err=$(cat "${err_file}")
  rm -f "${err_file}"
  if ((rc)); then
    printf 'error: git %s failed: %s' "${1:-}" "${err:-${output}}"
    return 1
  fi
  printf '%s' "${output}"
}

###########################
## FILE SEARCH UTILITIES ##
###########################

_search_files() {
  local pattern="$1"
  local dir="${2:-.}"
  
  find "${dir}" -type f -name "${pattern}" \
    -not -path '*/target/*' \
    -not -path '*/node_modules/*' \
    -not -path '*/.git/*' \
    -not -path '*/dist/*' \
    -not -path '*/__pycache__/*' \
    2>/dev/null | head -25
}

get_tree() {
  local dir="${1:-.}"
  local depth="${2:-3}"
  
  if command -v tree &>/dev/null; then
    tree -L "${depth}" --noreport -I 'node_modules|target|dist|.git|__pycache__|*.pyc' "${dir}" 2>/dev/null || find "${dir}" -maxdepth "${depth}" -type f | head -50
  else
    find "${dir}" -maxdepth "${depth}" -type f \
      -not -path '*/target/*' \
      -not -path '*/node_modules/*' \
      -not -path '*/.git/*' \
      2>/dev/null | head -50
  fi
}

##############################
## DYNAMIC INSTRUCTIONS     ##
##############################

# Render an instructions template, resolving conditional blocks against the
# agent's LLM_AGENT_VAR_* environment (exported by the agent bin shim).
#
# Marker lines (each alone on its own line):
#   <!-- when:var -->           include block when var is truthy
#   <!-- when:!var -->          include block when var is falsy
#   <!-- when:var=value -->     include block when var equals value
#   <!-- when:var!=value -->    include block when var differs from value
#   <!-- end -->                close the innermost open block
#
# Blocks nest; a line renders only when every enclosing condition holds.
# Truthiness matches coyote's `truly()`: empty, "0", and "false" are falsy.
# Variable `foo-bar`/`foo_bar` resolves from $LLM_AGENT_VAR_FOO_BAR.
# Unbalanced markers are a hard error (exit 1) so a malformed template
# fails the agent's instruction render loudly instead of silently
# dropping or leaking sections.
#
# Usage (from an agent's `_instructions` tool):
#   render_instructions "$LLM_AGENT_ROOT_DIR/instructions.md" >> "$LLM_OUTPUT"
render_instructions() {
  local file="$1"
  awk '
    function truthy(v) { return !(v == "" || v == "0" || v == "false") }
    function lookup(name) {
      gsub(/-/, "_", name)
      return ENVIRON["LLM_AGENT_VAR_" toupper(name)]
    }
    function holds(expr,    a) {
      if (index(expr, "!=") > 0) {
        split(expr, a, "!="); return lookup(a[1]) != a[2]
      }
      if (index(expr, "=") > 0) {
        split(expr, a, "="); return lookup(a[1]) == a[2]
      }
      if (substr(expr, 1, 1) == "!") return !truthy(lookup(substr(expr, 2)))
      return truthy(lookup(expr))
    }
    /^[[:space:]]*<!-- when:[^ ]+ -->[[:space:]]*$/ {
      expr = $0
      sub(/^[[:space:]]*<!-- when:/, "", expr)
      sub(/ -->[[:space:]]*$/, "", expr)
      depth++
      ok[depth] = holds(expr)
      next
    }
    /^[[:space:]]*<!-- end -->[[:space:]]*$/ {
      if (depth == 0) {
        printf "render_instructions: stray <!-- end --> at line %d\n", NR > "/dev/stderr"
        exit 1
      }
      depth--
      next
    }
    {
      for (i = 1; i <= depth; i++) if (!ok[i]) next
      print
    }
    END {
      if (depth != 0) {
        printf "render_instructions: %d unclosed <!-- when:... --> block(s)\n", depth > "/dev/stderr"
        exit 1
      }
    }
  ' "$file"
}
