# Step-Runner

A graph-based agent that executes **one step** of a phased implementation
plan, with the step protocol from the `step-implementation` skill enforced
as graph edges rather than prose. Designed to be delegated to by
**[Sisyphus](../sisyphus/README.md)**; delegates implementation to
**[Coder](../coder/README.md)** and independent review to
**[code-reviewer](../code-reviewer/README.md)**.

It expects a plan repo authored per the `plan-authoring` skill:

```
plans/
  steps/NN-<slug>.md    # step plans with frontmatter (step/title/depends_on/status)
  handoffs/NN-<slug>.md # written by this agent, validated by a deterministic gate
  NOTES.md              # rolling durable facts
```

## Workflow

```mermaid
flowchart TD
    resolve_step{"resolve_step<br/>script"}
    resolve_step -->|"deps satisfied"| orient
    resolve_step -->|"deps unsatisfied"| gate_blocked
    gate_blocked{{"gate_blocked<br/>approval"}}
    gate_blocked -->|"yes"| orient
    gate_blocked -->|"no"| end_blocked
    orient["orient<br/>llm, read-only"] --> route_staleness
    orient -. "LLM fault" .-> note_llm_fault
    route_staleness{"route_staleness<br/>script"}
    route_staleness -->|"major deviation"| gate_deviation
    route_staleness -->|"else"| implement
    route_staleness -. "script crashed" .-> end_failure
    gate_deviation{{"gate_deviation<br/>approval"}}
    gate_deviation -->|"proceed"| implement
    gate_deviation -->|"abort"| end_rejected
    gate_deviation -->|"other (user guidance)"| implement
    implement[["implement<br/>agent → coder"]] --> route_coder_result
    implement -. "coder crashed<br/>(no retries)" .-> end_failure
    route_coder_result{"route_coder_result<br/>script"}
    route_coder_result -->|"CODER_COMPLETE"| verify_format_lint
    route_coder_result -->|"REJECTED / FAILED"| end_failure
    verify_format_lint{"verify_format_lint<br/>script"}
    verify_format_lint -->|"pass"| verify_build
    verify_format_lint -->|"fail"| fix_loop_gate
    verify_format_lint -. "script crashed" .-> fix_loop_gate
    verify_build{"verify_build<br/>script"}
    verify_build -->|"pass"| verify_tests
    verify_build -->|"fail"| fix_loop_gate
    verify_build -. "script crashed" .-> fix_loop_gate
    verify_tests{"verify_tests<br/>script"}
    verify_tests -->|"pass"| debt_scan
    verify_tests -->|"fail"| fix_loop_gate
    verify_tests -. "script crashed" .-> fix_loop_gate
    debt_scan{"debt_scan<br/>script"}
    debt_scan --> edge_case_sweep
    debt_scan -. "script crashed" .-> edge_case_sweep
    fix_loop_gate{"fix_loop_gate<br/>script"}
    fix_loop_gate -->|"budget left"| implement
    fix_loop_gate -->|"budget spent"| end_failure
    fix_loop_gate -->|"gate crashed, 1st time"| verify_format_lint
    edge_case_sweep["edge_case_sweep<br/>llm"] --> route_sweep
    edge_case_sweep -. "LLM fault" .-> write_handoff
    route_sweep{"route_sweep<br/>script"}
    route_sweep -->|"5+ files or boundary"| independent_review
    route_sweep -->|"else"| write_handoff
    route_sweep -. "script crashed" .-> end_failure
    independent_review[["independent_review<br/>agent → code-reviewer"]] --> route_review
    independent_review -. "2 attempts failed" .-> write_handoff
    route_review{"route_review<br/>script"}
    route_review -->|"🔴 critical findings"| implement
    route_review -->|"else"| write_handoff
    route_review -. "script crashed" .-> end_failure
    write_handoff["write_handoff<br/>llm"] --> check_handoff
    write_handoff -. "LLM fault" .-> note_llm_fault
    note_llm_fault{"note_llm_fault<br/>script"} --> end_failure
    check_handoff{"check_handoff<br/>script"}
    check_handoff -->|"schema valid"| gate_user_review
    check_handoff -->|"one retry"| write_handoff
    check_handoff -->|"failed twice"| end_failure
    gate_user_review{{"gate_user_review<br/>approval"}}
    gate_user_review -->|"approve"| end_success
    gate_user_review -->|"revise"| get_revision
    gate_user_review -->|"other (comments)"| revise_from_choice
    get_revision[/"get_revision<br/>input"/] --> implement
    revise_from_choice{"revise_from_choice<br/>script"} --> implement

    end_success(["end_success<br/>STEP_COMPLETE"])
    end_blocked(["end_blocked<br/>STEP_BLOCKED"])
    end_rejected(["end_rejected<br/>STEP_REJECTED"])
    end_failure(["end_failure<br/>STEP_FAILED"])
```

End nodes emit sentinel outcomes for the caller:

- `STEP_COMPLETE` — step implemented, verified, handoff written, user approved.
  The coder's `Design:` block (a pattern new to this repo it introduced inside
  the new code) is carried into the handoff and returned under a
  `Design decisions:` heading, empty when the coder followed precedent; a
  `Design: ASK` line is surfaced as a question at the approval gate instead.
- `STEP_BLOCKED` — `depends_on` unsatisfied and the user declined to proceed.
- `STEP_REJECTED` — user aborted at the deviation gate, or the coder's plan
  was rejected at its approval gate.
- `STEP_FAILED` — the coder failed or crashed, the step-level fix budget was
  exhausted, a verification gate crashed twice (rendered as `Verification
  gate error:`), the handoff failed validation twice, or an orient/handoff
  LLM fault was recorded (rendered as `Pipeline fault:` in the output), or a
  script node whose fallback is `end_failure` crashed: a routing gate
  (`route_staleness`/`route_sweep`/`route_review`), `resolve_step`,
  `route_coder_result`, `fix_loop_gate`, `check_handoff` or `note_llm_fault`
  (rendered as `Last script error:`). That section shows the most recent
  script crash of the run, so a `debt_scan` crash earlier in the run can
  still appear there when the step later fails for another reason.

The step's debt list is derived mechanically rather than trusted from the
coder's summary: a deterministic `debt_scan` script node (a thin shim over
the shared `agents/.shared/debt_scan.py`, the same scanner Sisyphus's
`debt_scan` tool runs) intent-to-adds the coder's untracked files (so every
file the coder created counts, listed or not, while `.gitignore` keeps build
artefacts out), diffs against the step base with `--no-color --no-ext-diff`,
and reports one `<file>:<line> -- <added line>` per `#[allow(`, `#![allow(`,
`#[expect(`, `#![expect(`, `cfg_attr(`, `todo!`, `unimplemented!` or
`#[ignore` on an ADDED line, with real positions already resolved (a
`cfg_attr(` hit carrying neither `allow` nor `expect` is dropped). The scan
fails open: on any error the sweep sees a `DEBT_SCAN_FAILED` report quoting
the manual pipeline to run by hand, and a crash of the shim itself falls
forward on the node's `fallback:` edge to that same sweep: on the FIRST pass
with the initial-state `DEBT_SCAN_FAILED` default still in `debt_hits`, and
on a later pass (the review loop re-enters `implement`, so the scan re-runs)
with the previous pass's report still there plus the engine's
`last_script_error` rendered as the prompt's `## Debt scan status` line,
which tells the sweep to treat that report as `DEBT_SCAN_FAILED`. Either
way the step never fails after build and tests went green. The edge-case
sweep adds any env-gated or opt-in test the coder introduced. A marker
with no same-line comment naming its owning task is a finding; since the
sweep has no edge back to the coder, it lists each one under
`Debt left behind:` in the handoff's Notes for next step and in the
approval-gate summary, where the user can send the step back for revision.

## Fault handling

Node crashes degrade the run visibly instead of masquerading as success:

- `implement` has **no retries** — rerunning a coder that died mid-edit
  against an already-mutated tree is unsafe. Its failure text lands in
  `coder_result` and the run falls straight to `end_failure`.
- `independent_review` retries once (`max_attempts: 2`); if both attempts
  fail it falls back to `write_handoff`, which flags "PIPELINE-FAULT:
  independent review did not run" in the handoff rather than presenting the
  failure text as findings. `route_review` carries the same guard before its
  🔴 grep, so a reviewer fault never spends a fix-loop attempt.
- `edge_case_sweep` faults likewise fall through to `write_handoff` and are
  flagged as "PIPELINE-FAULT: edge-case sweep did not run".
- `verify_format_lint`, `verify_build` and `verify_tests` crashes (not
  failures — the script itself died) take their fallback edge to
  `fix_loop_gate`, which re-runs verification once per cycle without spending
  a fix attempt; a second crash ends as `STEP_FAILED` with the engine's error
  under `Verification gate error:`.
- `route_staleness`, `route_sweep` and `route_review` crashes end as
  `STEP_FAILED` with the engine's error under `Last script error:`. A routing
  gate that died has decided nothing, so the run does not proceed as if it
  had chosen the optimistic branch. `resolve_step`, `route_coder_result`,
  `fix_loop_gate`, `check_handoff` and `note_llm_fault` crashes end the same
  way.
- `orient` and `write_handoff` faults route through `note_llm_fault`, which
  distills the engine's failure text into a `fault_note` rendered in the
  `STEP_FAILED` output — never an empty shell.

Degraded is never passing (a skipped review or sweep is recorded as NOT RUN,
never paraphrased as covered), and the sentinel is always emitted — every
path terminates at one of the four end nodes, so the caller always gets a
parseable outcome.

## Usage

```sh
# From the project root: run the next in-progress/pending step
coyote -a step-runner "Execute the next step"

# A specific step (also parsed from the prompt: "execute step 3")
coyote -a step-runner --agent-variable step 3 "Execute step 3"

# Plan repo somewhere else
coyote -a step-runner --agent-variable plans_dir docs/plans "Execute the next step"

# Serialise the gates with other agents sharing the target directory
coyote -a step-runner --agent-variable build_lock 'flock -w 240 /tmp/coyote-cargo.lock' "Execute the next step"
```

**Invoke from the project root, or pass `project_dir`.** A `project_dir`
given to step-runner (`--agent-variable project_dir <path>`, default `.`)
is made absolute by `resolve_step`, and `implement` and
`independent_review` pass that path to the coder and code-reviewer through
`inputs: project_dir`, so both read the same checkout.

## Verification tiers

`implement` seats the coder at its round tier (`inputs: verify_tier: 'round'`,
see the coder's [Verify tiers](../coder/README.md#verify-tiers)), with
`baseline_floor` set to the HEAD `resolve_step` found when the step started,
so the coder's base suite stays anchored there. While that floor is still
HEAD, the coder treats it as implicit and may take its base from the nearest
recorded commit on HEAD's first-parent chain (see the coder's
[Baseline tests](../coder/README.md#baseline-tests)). Each coder lap runs only the
targeted and impacted tests its change can break; the full suite and lint run
once per step, at this graph's own format/lint, build and test gates, which
act as the step's finalize gate. Before them, `verify_format_lint` cancels
the base suite jobs the coder left running for this worktree
(`.shared/base_suite.py cancel`: their process groups are killed and their
worktrees removed) and names them at the top of `format_output`: these gates
fail any red suite, so they never need that base, and a job holding
`build_lock` would make them wait. `verify_tests` reuses a finalize record
(`.shared/verify_record.py`) for the worktree tree whose every test result is
green with exit 0 and ran this step's test command instead of running the
suite again, saying so in `tests_output`. A record of another test command
is not reused. A record green only because its failures matched the base
suite is not reused, since this gate fails any suite that exits non-zero.
It writes no record: a finalize record counts only when
`.shared/finalize_gate.sh` wrote it, since only that gate runs fmt, check,
lint and the suite together on one tree. `STEP_COMPLETE` reports
`Build: <build_status> | Tests: <tests_status> | Lint: <lint_status>` as
these gates set them, and the review question shows the same line: for
example `passed (full suite at the step gate)`, `passed (finalize record for
this tree reused; ...)` or `NOT RUN (no build/check command configured or
detected)`. A fix lap resets all three to `NOT RUN`. Each coder lap ran only
targeted and impacted tests.

## Tuning

`graph.yaml` `initial_state` exposes:

- `max_fix_attempts` (default `2`) — step-level fix budget (the coder has
  its own internal budget of 5).
- `max_review_attempts` (default `1`) — bounded 🔴-finding fix loops after
  independent review.

`graph.yaml` `variables` also exposes:

- `build_lock` (default empty): command prefix applied to every gate
  (format, lint, build and tests), e.g. `flock /tmp/coyote-cargo.lock` so
  parallel agents sharing one target directory serialise their gate runs
  (the spawned coder's own gates inherit the prefix step-runner was started
  or spawned with; its ad-hoc cargo calls are not covered). The
  whole gate command runs under the prefix as one unit. Waiting on the lock counts
  toward the gate node's timeout (300 s format/lint, 600 s build, 1200 s
  tests), so prefer `flock -w <secs>` or raise those timeouts when runs are
  long. A gate killed by its timeout while still waiting leaves the lock
  request queued; `-w` below the node timeout makes it give up instead of
  running later unobserved. The prefix is a shell fragment and is re-parsed:
  quote paths containing spaces (`flock '/tmp/my lock'`); `$VAR` inside it
  expands when the gate runs.
  `flock` is util-linux (not shipped on macOS); any wrapper that
  serialises its argument command works.
- `base_env` (default empty): a shell fragment the spawned coder runs under
  the `build_lock` prefix just before every base suite command, never
  before a worktree gate, e.g. `export OUT_DIR="$PWD/out"`, so the base
  checkout does not share a build output dir with the worktree (see the
  coder's [Variables](../coder/README.md)).

Environment overrides honored by the script nodes:

- `FORMAT_CMD` / `LINT_CMD` — formatting and linting (otherwise a per-type
  heuristic formats, and linting defers to the build/check command).
- `BUILD_CMD` / `TEST_CMD` — skip project-type detection (same as coder).
- The `test_command` graph variable: the test gate runs this instead of the detected command (`TEST_CMD` still wins). Use it for a project whose full suite does not fit the gate's timeout: hand the gate a targeted command and leave the full suite to the review.
  Under a `build_lock` prefix the inner shell sees only exported variables;
  a gate command must not depend on the gate script's own locals.
- `COYOTE_GATE_OUTPUT_MAX_BYTES` — cap on each gate transcript kept in state
  (default 64 KiB; keeps the head ¼ and tail ¾, trimming the middle).
- `STEP_AUTOAPPROVE=1` — bypass the deviation gate (non-interactive runs).
- `STEP_SKIP_REVIEW=1` — never spawn the independent reviewer.

The final user approval gate is never bypassed by an environment variable -
it is the point of the workflow.
