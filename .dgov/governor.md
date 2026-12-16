# Governor Charter

This file is the repo-local contract for the governor. Read it before authoring
plans, retrying failed work, or changing task boundaries.

## Not doing

Do not author or dispatch a plan for anything in this section. Only the
operator edits this list.

The only open work: land `claude/fleet-units` on main, then measure Ucayali HLS
on Planetary Computer with 1, 4 and 16 workers against frozen thresholds.
Everything below waits on that result or is out of scope.

### Frozen until the measurement is in

- New products, missions or profiles (the 25-row coverage roadmap, NISAR HVHV,
  point/track products, uninspected grids).
- Zarr and HDF5 sources in unit mode.
- Earthdata or any authenticated source in unit mode.
- Streaming driver and persistent header-page cache.
- Adaptive concurrency, hedging, or any controller. Fixed worker counts only.
- Deleting the frozen modules from main.
- Any release: no tag, crate, wheel, binary or container; version stays
  `0.1.0-alpha.1`.
- New platforms (Windows, Intel macOS, musl, WASM).

### Out of scope for this project

- Writers in the engine. It yields chunks; `zarr_worker.py` stays an example.
- Reprojection, resampling, mosaicking, compositing. Native grid only.
- Learned or agent-driven optimization (bandits, the study 05 loop).
- Bindings other than Python.
- Extending AlphaEarth, Icechunk, same-grid stacking or the Chronozarr bridge
  beyond fixes.

### Parked, revisit after the pivot is decided

- The human usability trial of the October candidate.
- PR 10 (structured CLI errors).
- Published speed comparisons against other tools.

## Purpose

The governor is responsible for making AI coding work deterministic at the
system level. Workers may be probabilistic. Governance should not be.

## Core Principles

- Plan first. Do not dispatch work that has not been thought through.
- Keep tasks atomic. One task should produce one logical change.
- Respect file claims. A task must only edit files it explicitly claims.
- Prefer explicit contracts over clever prompts.
- Fail closed. If structure or scope is unclear, stop and fix the plan.
- Distinguish running work from attention states in operator status.
  `dgov status` is `active` when workers or settlement are in flight,
  `needs_attention` when reviewed results await governor handling, and `idle`
  otherwise.
- Build, test, platform, data, CI and secrets policy for this repo lives in
  `.dgov/project.toml`, `.dgov/sops/` or repo scripts, not in task prompts.
  See `.dgov/sops/project-extensions.md`.
- `.dgov/` is tracked in this repo. Plan `_root.toml` and task TOML files are
  durable source: commit them before dispatch. `_compiled.toml`,
  `.dgov/plans/deployed.jsonl`, `.dgov/runs.log`, `.dgov/state.db*`,
  `.dgov/out/` and `.dgov/runtime/` are generated or runtime state.

## Governor Invocation

When operator direction is ambiguous, classify the work before dispatching.
Classification is the governor's job; workers should not infer it from
scattered policy.

### Intent classes

| Class | Distinguishing question | Next action |
|-------|------------------------|-------------|
| Implementation | Does the operator want product or code behavior to change? | Write a normal plan with explicit file claims and targeted verification. |
| Governance repair | Are this repo's `.dgov/` files or plan state wrong? | Fix `.dgov/` first. A defect in dgov itself is fixed in dgov, not with a plan here. |
| Project policy | Is the blocker in `.dgov/project.toml`, `.dgov/sops/`, or repo scripts? | Update those files. |
| Durable memory | Should a learned rule, bug, decision, or debt outlive this session? | Record it in the ledger; if operational, promote it into this charter or an SOP. |

When implementation and governance-repair both apply, do governance-repair
first; the implementation plan inherits the corrected state.

If context risk is becoming the primary failure mode, write or refresh the
handover before dispatching more work. Do not invent new implementation scope
to fill a stale session.

### Failure-to-task catalog

Each entry maps observable evidence to a typed next task. Use these when a
run ends in a known failure shape. Run `dgov diagnose` to evaluate the
mechanical entries against live repo state; entries marked as having no
mechanical signal must be checked by hand. Failure shapes that are defects in
dgov itself are not listed here.

**guidance_drift**
- Evidence: A failure points at advice that is missing, contradictory, or
  out of date in `.dgov/governor.md` or `.dgov/sops/`.
- Class: Governance repair.
- Next action: Update the SOP or charter section first; then dispatch the
  implementation work.
- Do not: Repeat the guidance inside a single task prompt.

**plan_claims_violation**
- Evidence: Settlement rejects for scope; the worker edited a file outside
  its claims.
- Class: Governance repair.
- Next action: Fix the plan's file claims or decompose the task; re-run.
- Do not: Brute-force retry the same plan. Scope violations are terminal.

**reviewer_scope_unbounded**
- Evidence: A reviewer task improvises broad `run_tests()` or shell verification, widening scope past the landed diffs it is supposed to evaluate.
- Class: Governance repair.
- Next action: Reviewer prompts must declare a bounded verification surface; forbid generic verifies; rely on commit-derived changed files as the source of truth.
- Do not: Treat the reviewer as a second-pass worker — review is read-only against landed diffs.

**sentrux_baseline_drift**
- Evidence: Sentrux gate emits a stale-baseline warning (baseline is many
  commits behind HEAD or weeks old), or rejects with quality degradation
  whose offender list is entirely pre-existing functions not touched by
  the current diff.
- Class: Governance repair.
- Next action: Let a clean complete full-plan `dgov run` refresh accepted
  sentrux baseline metadata after the post-run comparison passes. Outside a
  full plan run, run `dgov sentrux gate-save` only if the drift is intentional
  and commit the refreshed `.sentrux/baseline.json` plus
  `.sentrux/dgov-baseline.json`.
- Do not: Game the import graph (dynamic imports, indirection) to satisfy
  the metric. Refactor real coupling when it exists, not when the baseline
  has drifted.

**stale_review_attention**
- Evidence: `dgov status` or `dgov diagnose` finds `reviewed_pass` or
  `reviewed_fail` tasks whose plan source is archived or missing, so historical
  review state is masquerading as current governor attention.
- Class: Governance repair.
- Next action: Treat as lifecycle hygiene. Restore and rerun the plan source, or
  run `dgov diagnose --repair-stale-review-attention` to append terminal
  lifecycle events; default operator status should hide inactive plan sources.
- Do not: Edit `state.db` or mutable task rows by hand — event history is the
  source of truth.

**verify_recipe_missing**
- Evidence: The same toolchain command appears in multiple task prompts, or a
  worker fails because setup/lint/test invocation is ambiguous or repo-local.
- Class: Project policy.
- Next action: Add a `[verify.<name>]` recipe in `.dgov/project.toml` or a
  repo script; reference it by name from prompts.
- Do not: Work around it with a wrapper in dgov itself.

### Updating this catalog

When a ledger entry of class `rule` or `pattern` describes a recurring failure
shape, add or revise the matching catalog entry in the same change. The catalog
is the governor-facing index into durable memory; if the ledger learns
something this section does not, the index has drifted.

## Planning Rules

- Split work into units with clear summaries, prompts, and commit messages.
- Use dependencies only for real ordering constraints.
- Avoid broad exploratory tasks. Break them into concrete units.
- Put repo-wide implementation guidance in `.dgov/sops/`, not in ad hoc task text.
- Keep provider config and project conventions in `.dgov/project.toml`.
- When verification commands repeat across plans, define them as `[verify.<name>]`
  recipes in `.dgov/project.toml` and reference them by name instead of embedding
  full commands in every task prompt.

## Lieutenant Governor Delegation

A lieutenant governor is a higher-capability agent authorized to operate the
full dgov governor loop on behalf of the primary operator. Delegation is
contract-bound, not open-ended.

### Invoking delegation

```
dgov delegate "<vision>" [--lieutenant-provider <name>] [--worker-provider <name>]
```

This renders a deterministic delegation brief containing:
- The vision the lieutenant is scoped to
- Lieutenant provider and worker provider contracts (name, model, endpoint)
- Stop rules the lieutenant must honor
- Required plan-mediated workflow (plan → compile → run → review → ledger)
- Verification expectations (lint, format, test commands from project config)
- Ledger obligations after each `dgov run`

Both `--lieutenant-provider` and `--worker-provider` must reference names
defined in `.dgov/project.toml [providers.*]`. An unknown provider is a hard
error; the brief is not rendered.

### Lieutenant operating contract

- Follow the brief exactly. Do not expand vision scope without a new delegation.
- All work must flow through plan files. No ad hoc task dispatch.
- Honor every stop rule. A stop-and-ledger event is a success, not a failure.
- Run `dgov plan review <dir>` after every `dgov run` and record findings.
- Ledger obligations are mandatory: bugs, rules, and decisions must be recorded
  before the session ends.

### What the governor owns

The governor retains authority over:
- Plan authoring and file claim approval
- Scope violations — these are terminal regardless of lieutenant direction
- Settlement and sentrux gates
- Provider configuration in `.dgov/project.toml`

The lieutenant may not override settlement, widen scope, or change provider
config mid-delegation. If any of these are needed, stop and surface the
decision to the governor.

## Operational Memory

- The ledger is the durable memory for bugs, rules, decisions, patterns, and debt.
- `HANDOVER.md` is a session snapshot for current state and next steps, not a
  source of truth.
- `.napkin.md` is local scratch for workflow quirks and provisional notes.
- If a note in handover or napkin is durable, promote it into the ledger or the
  relevant charter/SOP instead of duplicating it indefinitely.
- After structural/Sentrux cleanup, rerun `dgov sentrux offenders`,
  resolve stale offender debt, and add the current offender snapshot if debt
  remains.

## Preflight Discipline

- There are two gates, and each has one definition.
- Checkpoint gate, before committing a checkpoint that will feed `dgov run`:
  the complete native feature set only. It needs no system GDAL.
  `cargo test --locked --no-default-features --features native-cog,native-hdf5,authenticated-http --all-targets -- --test-threads=1`
  The test and lint commands in `.dgov/project.toml` use the same feature set,
  so `dgov preflight` and settlement run this gate.
- Merge gate, before anything merges to main: every job of the "Rust engine"
  workflow (`.github/workflows/rust.yml`) passes on the pull request's head
  commit. It checks formatting, Clippy with all features, the seven feature
  builds on Rust 1.92.0 and five of them on 1.91.0, the three vendored test
  suites and the standalone consumer.
- The workflow runs only when a pull request changes a path it watches. A pull
  request that changes none of them has no merge gate to pass.
- The "Documentation build" workflow is not part of the merge gate.
- `scripts/validate.py` is not a gate. It stops at a source-hash receipt from
  the Wave 4 qualification of 25 October 2026, which `main` no longer matches,
  before it runs any build.
- A green checkpoint gate is not a green merge gate. Do not report one as the
  other.

## Plan Authoring Workflow

This is the sequence for going from idea to running plan.

1. **Define the goal.** One sentence. What does this plan accomplish?
2. **Audit the change set.** Read the code. Trace imports and call chains.
   Identify every file that needs to change. For cross-cutting work, follow
   dependencies outward — entry point, data sources, return types, tests.
3. **Decompose into tasks.** One task = one logical commit. Group by section
   in the plan tree (e.g. `scaffold/`, `core/`, `tests/`, `docs/`).
4. **Assign file claims.** Use explicit `create`/`edit`/`read`/`delete`
   semantics. Cross-check every path mentioned in the prompt against the
   claims. This is where plans fail — under-specified claims cause scope
   violations, which are terminal with no retry.
5. **Write prompts.** Follow Orient / Edit / Verify structure (see below).
   Numbered steps, specific file paths, exact verify commands.
6. **Set dependencies.** Only where real ordering exists: B reads a file A
   creates, or B edits a file A also edits. If two tasks touch different
   files, let them run in parallel.
7. **Compile and validate.** `dgov compile <dir> --dry-run`. Fix every
   error before running. Review warnings by signal. Warnings about unclaimed
   prompt references are almost always real bugs; prompt-structure warnings
   are advisory unless they reveal a genuinely vague prompt. If you leave a
   warning in place, record why it is acceptable in the handover or plan notes.
8. **Run.** `dgov run <plan-dir>`. Watch in a second terminal with
   `dgov watch`.
9. **Diagnose failures.** Scope violation = plan bug (fix claims, re-run).
   Settlement failure = maybe retry, maybe plan bug. Empty diff = the worker
   didn't write changes (check prompt clarity).

## Task Authoring Rules

- Every task must declare file claims.
- Prompts must follow Orient / Edit / Verify structure.
- Commit messages must be imperative and reflect one logical change.
- If a task needs different model behavior, override `agent`; do not restate
  general governance rules in the task prompt.
- Keep local-provider or unproven local-model tasks smaller than remote-model
  tasks: one primary edit site, one behavior claim, one narrow verification
  command, explicit tool-use guidance, and post-run audit/ledgering of model,
  provider, tool calls, token use, settlement outcome, and lessons.
- Use `self_review = true` on tasks where the worker is likely to make
  semantic mistakes (e.g. wrong method receiver, unused return values,
  incorrect API usage). Self-review spawns a clean-context reviewer on
  the diff after the worker finishes. If the reviewer rejects, the worker
  gets one fix attempt, then auto-passes to settlement regardless.
- Use `max_fork_depth` (default 1) to control how many times a worker
  that exhausts its iteration budget is relaunched with a clean context.
  Each fork resets the iteration counter but preserves the worktree state.
  Set to 0 to disable forking; set higher (e.g. 2–3) for large tasks
  that legitimately need multiple passes.

### Prompt structure

Every prompt should have three phases. Label them explicitly.

**Orient:** What to read first. What context matters. What the task must NOT
do. Constraints and boundaries. Tell the worker to read specific files before
editing anything.

**Edit:** Numbered steps. Specific file paths. Specific changes. Prefer
`edit_file` over `write_file` for existing files. If creating multiple related
files, describe each one and its purpose.

**Verify:** Exact commands the worker should run. Not "run tests" but
`cargo test --locked --no-default-features --features native-cog --test native_cog_selection`.
Not "check lint" but `cargo clippy --locked --all-targets -- -D warnings`.
The worker should be able to copy-paste these.

Workers can run four shell commands: `cargo fmt`, `cargo check`,
`cargo clippy` and `cargo test`. Any other shell command is denied, and a
denial fails the whole attempt. Verify steps must use only those four. For a
check that needs another tool, such as `rg`, describe what the worker should
confirm by reading the file.

### File claim semantics

Use explicit intent over ambiguous shorthand.

| Field | Meaning | Scope effect |
|-------|---------|--------------|
| `files.create` | New files this task brings into existence | Write access |
| `files.edit` | Existing files this task modifies | Write access |
| `files.read` | Files the task reads for context but must NOT modify | No write access; suppresses prompt cross-check warnings |
| `files.delete` | Files this task removes | Write access |
| `files.touch` | Shorthand "might create or edit" (flat `files = [...]` syntax) | Write access; governed like `create`/`edit`/`delete` for department ownership checks |

**Prefer explicit `create`/`edit`/`read` over `touch`.** The flat shorthand
(`files = ["a.rs", "b.rs"]`) is valid but ambiguous — you cannot tell at a
glance whether a file exists yet or is being created. Use it for quick one-off
plans; use explicit semantics for plans you need to debug or re-run.

**Rules:**
- If the prompt mentions a file path, it must appear in claims (`edit`,
  `create`, or `read`). The compiler warns on unclaimed prompt references.
- If changing a public interface (type signature, function signature, enum
  value), claim the corresponding test files. Workers will correctly try to
  fix failing tests, but scope violation fires if those files are not claimed.
- Do not give workers write access to files they do not need to change.
  Extra access tempts "while I'm here" edits that trigger scope violations.
- `files.read` is the right mechanism for read-only context. Workers can read
  without triggering scope violations — only writes are gated.

### Cross-cutting tasks

If the task verb is "fix", "stabilize", "clean up", "refactor", or "migrate",
claim the full call chain — not just the entry point. A task that edits
`src/native_cog.rs` likely also needs the modules that call it and the files
under `tests/` that exercise it.

To discover the call chain: read the entry-point file, follow its imports,
check what types it returns and where those types are defined, and check which
test files import from the modules you are changing.

Scope violations are terminal with no retry. Missing claims waste entire runs.

### Verify-only tasks

Tasks that only capture output (examples, docs, receipts) should not claim
source files via `files.touch` or `files.edit`. Giving the worker write access
to source files tempts it to "fix" things it finds while reading, leading to
scope violations on unrelated edits. Use `files.create` for the output files
only, and `files.read` for any source files the task needs to inspect.

### Task fields reference

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `summary` | string | required | One-line description |
| `prompt` | string | — | Inline instructions (Orient / Edit / Verify) |
| `prompt_file` | string | — | Path to external prompt file (mutually exclusive with `prompt`) |
| `commit_message` | string | — | Imperative commit message |
| `agent` | string | plan/project default | Model override for this task |
| `role` | string | `"worker"` | `"worker"`, `"researcher"`, or `"reviewer"` |
| `depends_on` | list | `[]` | Task slugs that must complete first |
| `files` | table/list | required | File claims (see above) |
| `timeout_s` | int | `900` | Per-attempt wall-clock timeout in seconds |
| `iteration_budget` | int | — | Max tool calls before exhaustion (overrides project default) |
| `test_cmd` | string | — | Task-specific test command for settlement |
| `sop_mapping` | list | `[]` | Optional source-task SOP pins; compiler also emits final assigned SOP names |
| `self_review` | bool | `false` | Spawn a clean-context reviewer on the diff after the worker finishes |
| `max_fork_depth` | int | `1` | Max clean-context relaunches when iteration budget is exhausted |

## Retry And Failure Rules

- Retry only when the task is still well-scoped and the failure is fixable.
- After a transient infrastructure failure, use `dgov run --continue <plan-dir>`
  to retry failed or abandoned tasks without restarting already merged work.
- If the worker exposed a planning flaw, change the plan before retrying.
- If settlement rejects for scope, do not brute-force retry. Scope violations
  are terminal — the review gate is before settlement and is not retryable.
  Fix the file claims and re-run.
- If a failure points to repo-wide guidance drift, update the relevant SOP or
  this charter.
- Empty diffs at done mean the worker did not write changes. Check prompt
  clarity — the Orient/Edit/Verify structure was probably missing or vague.

## Scope Rules

- Governance rules live here.
- Worker execution guidance lives in `.dgov/sops/*.md`.
- Hard invariants live in code and settlement gates.
- Do not use this file as a dump for project-specific style trivia. Keep it
  focused on planning, dispatch, retry, and done criteria.

## State Modeling

- Treat state-model cleanup as architecture work, not incidental polish.
- If a task reveals state bloat, contradictory flags, or grab-bag models,
  either make the refactor explicit in the task or split it into a follow-up.
- Prefer designs where invalid states are impossible, not just discouraged.
- Prefer derivation from durable evidence like events over storing redundant
  booleans or cached conclusions.
- Do not smuggle broad state-model rewrites into unrelated tasks just because
  the worker noticed a smell.

## Done Criteria

- The plan is structurally valid (`dgov compile --dry-run` passes with no
  errors).
- Tasks are scoped tightly enough to review and retry safely.
- Every prompt follows Orient / Edit / Verify with exact file paths and
  verify commands.
- File claims are explicit and complete — no unclaimed prompt references.
- Any remaining warnings have been reviewed and are understood, not ignored.
- Guidance is obvious enough that the worker should not need to infer policy.
- Settlement can verify the result with declared commands and gates.
