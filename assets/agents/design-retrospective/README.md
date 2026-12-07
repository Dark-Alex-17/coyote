# Design Retrospective

A **run-closing design retrospective**. Once a large body of work has passed its reviews, it
reads the whole change (every touched file in full, plus the modules it calls into and the
callers that call it) and asks: if this were built again, would the same choices be made to
prioritise maintainability, cleanliness and reuse? Where a design pattern that was not used would
clean the code up, make it reusable, or close off a class of bugs, it writes a refactor item.

Three things it is deliberately **not**:

1. **Not a gate.** The review stack ([`review-gauntlet`](../review-gauntlet/README.md) and its
   lanes) judges a change pass/fail, lane by lane, on diff signals. The retrospective reads the
   finished change once and returns refactor items, never a verdict; nothing waits on it.
2. **Not an implementer.** It never edits files: its tools are the read-only file tools plus
   three fixed git views (`get_changed_files`, `get_diff`, `get_log`), and it has no shell. Its
   items default to follow-ups; the caller adopts only small and safe ones, reviews them once
   and reverts them on a block (see below).
3. **Not interactive.** It never asks the user and never stops for a pick.

## When callers spawn it

- [`sisyphus`](../sisyphus/README.md) runs it once after the review passes are green on a change
  it judges to be a large body of work (a new module or subsystem, several modules changed
  together, a new abstraction other code will build on). Under `review_cadence: batch` the
  parent orchestrator runs it instead, over the whole batch, and Sisyphus also skips it when the
  spawning orchestrator's brief says the parent runs the retrospective.
- [`architect`](../architect/README.md) runs it once at run close (Phase F), over the run diff,
  before the hygiene pass. Adopted items become one refactor task, and the hygiene pass then
  sweeps that task's debris too.

Both run it after the change has passed review, so its items are follow-ups by default and the
run finishes with the change that passed. Only items the caller judges small and safe are
adopted in the run, with one bounded re-review: a single fresh review gauntlet and no fix
rounds. If that blocks, the refactor is reverted to the passing tree and its items are recorded
as follow-ups, so the retrospective never loops a passing run.

The caller passes the project, the diff range, what the work set out to do, and optionally the
plans dir (read as bookkeeping, never reviewed as code), the advised design the implementers
were given and the `deviated from advised design -- ...` lines the change recorded. With an
advised design, the change is reviewed against it for drift or a flaw in the design itself,
rather than redesigned from scratch. A departure counts as drift when the recorded deviations
were passed and do not list it (without them it is reported as unverified), or when a listed
deviation does not hold up against the code.

## Output contract

The first line is machine-parseable:

```
DESIGN_RETROSPECTIVE: REFACTORS <n>
DESIGN_RETROSPECTIVE: CLEAN
```

Then `## Refactor items`: numbered items, each with **Title**, **Where** (file:line), **Today**
(the current shape and its friction), **Better shape**, **Why** (maintainability, reuse, or the
bug class it prevents), **Size** (small / medium / large), **Confidence** (Strong / Worth
doing / Speculative) and **Against the advised design** (drift / design flaw / unverified /
outside the advised design / n/a (no advised design)). Then `## Choices I would make again`,
which a `CLEAN` report carries too.

## How it works

Driven by the [`codebase-design`](../../skills/codebase-design/SKILL.md) skill (module,
interface, depth, seam, adapter, leverage, locality; the deletion test; design-it-twice). Its
prompt lists example shapes to look for (duplicated logic, shallow modules, leaked seams, flag
soup, hand-synced lists, tests coupled to implementation) and states that they prompt judgement
rather than form a checklist. An item needs evidence that the better shape is concretely better
for this code; taste alone, recorded decisions and untouched code do not earn one. For a large
change it fans out up to three [`explore`](../explore/README.md) agents to walk the neighbours.

## Usage

```sh
coyote -a design-retrospective \
  "Project: /path/to/repo
Diff: main..HEAD
What the work set out to do: add the export pipeline"
```

## Related

- [`architecture-reviewer`](../architecture-reviewer/README.md) - the on-demand, codebase-wide
  counterpart: scouts deepening opportunities anywhere, not just in one change.
- [`codebase-design`](../../skills/codebase-design/SKILL.md) - the vocabulary and principles it
  runs on.
