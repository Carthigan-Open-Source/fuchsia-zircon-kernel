---
name: kernel-review-loop
description: >
  Runs an iterative gated /kernel-review, fix, and review loop on HEAD until a
  full (non-short-circuited) review finishes with READY or only [LOCAL]
  issues, or max_rounds is reached. Includes oscillation and rubric conflict
  detection (Git tree and commit-message cycle checks, cumulative round
  ledger, and a flash loop monitor). Supports an interactive in-session fix
  loop (keeping the active conversation context while spawning fresh reviewer
  subagents) or dispatching the standalone kernel-review-loop-workflow Python
  workflow. Only use when the user invokes /kernel-review-loop or explicitly
  requests an iterative or unattended multi-round review-fix-review loop to
  converge a Fuchsia or Zircon commit before human review. Do NOT use for
  plain one-shot reviews or single-run review-and-fix requests (e.g., "run
  kernel-review and fix the issues"); instead, run /kernel-review once and,
  when fixes are requested, fix only those findings without re-running
  /kernel-review.
---

# Kernel review-fix-review loop

## Goal

Converge the current Fuchsia Git commit (`HEAD`) to human-review readiness by
repeating gated [`/kernel-review`](../kernel-review/SKILL.md) rounds and
applying fixes between rounds until the reviewer completes all tiers without
short-circuiting and reports `READY` or only `[LOCAL]` findings, detects
oscillation/conflicting rubrics, or reaches `max_rounds`.

* NEVER upload to or manipulate Gerrit unless explicitly instructed.
* Operate exclusively inside the active Fuchsia checkout/worktree.

## Knobs

Parse plain-language knobs from the caller's prompt:

Knob                 | Default      | Options / Examples
-------------------- | ------------ | ------------------
Execution mode       | `in-session` | `in-session` (current agent fixes; fresh reviewer subagent each round) or `workflow` (say `"workflow"`, `"unattended"`, or `"subagent fixer"` to run `.agents/workflows/kernel-review-loop-workflow/workflow.py`, or invoke `/kernel-review-loop-workflow` directly)
`max_rounds`         | `3`          | Integer `1`-`8` (e.g., `"up to 4 rounds"`)
`stop_on_local_only` | `true`       | `true` (stop once full review passes with 0 `[INVASIVE]` findings) or `false` (say `"fix all locals"` / `"until READY"` to iterate on `[LOCAL]` findings too)
`skip_build`         | `false`      | Say `"skip build"` / `"no build/test"` to skip Step 2
`extra_arches`       | `[]`         | Extra Step 2 architectures (e.g., `"also arm64"`)
`perf`               | `none`       | `none`, `brief`, or `thorough` (Step 5)
`upstream_effort`    | `standard`   | `standard` or `deep` (Step 4a)
`chain`              | `auto`       | `auto`, `local` (`"local chain only"`), or `none` (`"no chain"` / `"ignore chain"`) (Step 9)
`coder_type`         | `self`       | Workflow mode only: `"self"` or `"cpp-to-rust-coder"`

## Mode A: Standalone deterministic workflow (`workflow` mode)

When the caller requests `"workflow"`, `"unattended"`, or `"subagent fixer"`
(and `run_workflow` is available in your toolset):

1.  Ensure the owning repository (`git status --porcelain`) has a clean working
    tree on the target `HEAD` commit (commit or ask the user first if dirty).
2.  Invoke `run_workflow` with:
    * `ScriptPath`:
      `"<fuchsia_repo_root>/.agents/workflows/kernel-review-loop-workflow/workflow.py"`
    * `Description`: `"Run gated /kernel-review -> fix -> review loop on HEAD"`
    * `Args`: map the parsed knobs (`workspace_root`, `repo`, `max_rounds`,
      `skip_build`, `extra_arches`, `perf`, `upstream_effort`, `chain`,
      `coder_type`, `stop_on_local_only`).
3.  Wait for the workflow to finish and present its round-by-round summary table
    and any remaining findings or rubric-conflict escalations.

## Mode B: In-session fix loop (`in-session` mode, default)

Use this mode inside an active coding conversation so you retain full design and
implementation context while keeping every review pass fresh and independent:

### 1. Pre-flight check

Verify the owning repository root, `HEAD`, and initial tree hash:

```posix-terminal
git status --porcelain
git rev-parse HEAD
git rev-parse HEAD^{tree}
```

`/kernel-review` evaluates `HEAD` and expects a clean working tree. If there are
uncommitted changes that belong in the commit under review, stage and commit
them (or amend `HEAD` if updating an existing commit) before Round 1, following
`.agents/skills/fuchsia-commit-message-auditor/SKILL.md`. Record the initial
tree hash in `seen_trees` (`tree_sha -> round_number`), the initial `(tree_sha,
commit_message)` pair in `seen_states`, and maintain a cumulative round ledger
(`round`, `head`, `tree`, `verdict`, findings by step, and fix summary).

### 2. Run gated `/kernel-review` in a fresh subagent (Round `r = 1..max_rounds`)

For each round `r`:

1.  Record `prev_head = git rev-parse HEAD`, `prev_parents = git show -s
    --format=%P HEAD`, `prev_tree = git rev-parse HEAD^{tree}`, and `prev_msg =
    git log -1 --format=%B HEAD`.
2.  Spawn a **new** `invoke_subagent` call (`TypeName="self"`,
    `Model="inherit"`, `Role="Kernel Reviewer (Round <r>)"`) instructing it to:
    * Read and follow `<fuchsia_repo_root>/zircon/skills/kernel-review/SKILL.md`
      in **`gated`** mode (short-circuiting at Gates 1-3).
    * Apply the caller's knobs (`skip_build`, `extra_arches`, `perf`,
      `upstream_effort`, `chain`).
    * On Round `r > 1`, when `chain != "none"` and the outer loop saved a valid
      `chain_index_path` from Round 1, pass it as a pre-fetched chain index so
      amending `HEAD` mid-stack does not detach local descendants from Step 9.
    * On Round `r > 1`, pass the **cumulative prior round ledger** (all previous
      rounds' findings by step and fixes applied) with the explicit rule: do
      **not** ask to revert an earlier round's fix unless it introduced a
      correctness or soundness bug; flag genuine rubric tensions (e.g., Step 5
      codegen vs. Step 3b `babeldiff` parity or Step 4a simplification)
      explicitly instead.
    * Write `scratch/kernel_review_gate.json` in its own artifact directory and
      return the concrete absolute `gate_json_path` and (if created) concrete
      absolute `chain_index_path` alongside the verdict, `stopped_after_tier`,
      `invasive_count`, `local_count`, and surviving deduplicated actionable
      findings (with originating step IDs and file/symbol anchors; exclude any
      items from the trailing Step 9 chain-filter audit section).
3.  Wait for the reviewer subagent to finish (do not poll in a loop), confirm
    `git status --porcelain` is still clean and `git rev-parse HEAD` still
    matches `prev_head` (stop and report `reviewer_mutated_repo` if not), read
    the returned `gate_json_path` alongside its findings, and, when `chain !=
    "none"` and no index is saved yet, record the returned `chain_index_path`
    (after verifying it is an existing absolute file path) for reuse on
    subsequent rounds.

### 3. Evaluate convergence and oscillation

Check the gate result and round ledger from Round `r`:

* **Converged (`READY`)**: `verdict == "READY"`, `stopped_after_tier ==
  "complete"`, and `invasive_count == 0` -> stop and report success.
* **Converged (local-only)**: `stop_on_local_only` is `true`, `verdict ==
  "NEEDS_FIXES_FULL"`, `stopped_after_tier == "complete"` (did **not**
  short-circuit), and `invasive_count == 0` -> stop and present the remaining
  `[LOCAL]` items.
* **Oscillation / rubric conflict check (`r >= 2`)**: If the same `(step, file,
  symbol)` finding repeats after an attempted fix, OR a different step flags the
  same `(file, symbol)` with a demand that contradicts an earlier round's fix
  (e.g., Step 3b vs. Step 5 or Step 4a), stop and escalate both positions to the
  user instead of flip-flopping (if unclear whether the loop is still making
  forward progress, run a quick `Model="flash"` subagent check over the
  cumulative round ledger and inter-round `git diff`s).
* **Iteration limit reached**: `r == max_rounds` -> stop and report all
  remaining findings and the round history to the user.

### 4. Apply fixes in-session and amend `HEAD`

If the loop did not stop in Step 3:

1.  Before editing, review [`zircon/AGENTS.md`](../../AGENTS.md) (and
    [`zircon/skills/cpp-to-rust-rubric/SKILL.md`](../cpp-to-rust-rubric/SKILL.md)
    for C++-to-Rust ports) so fixes do not introduce secondary review issues.
2.  Fix all `[INVASIVE]` findings and any straightforward `[LOCAL]` findings
    reported in Round `r` (or all code-modifying `[LOCAL]` findings when `perf`
    is enabled and Gate 3 short-circuited at Tier 3). Do **not** revert an
    earlier round's fix to satisfy a contradictory rubric; stop and escalate the
    tradeoff instead.
3.  Wrap all added `.rs`, `.cc`, and `.h` lines to `<= 100` characters
    (including comments, strings, and macro bodies), then run `fx format-code`
    and `fx lint` from the owning repository root.
4.  Run targeted build/test verification (and `fx bazel shutdown` when builds
    finish).
5.  Amend `HEAD` cleanly (`git add <explicit_files>` and `git commit --amend`,
    preserving any existing `Change-Id:` footer; update the commit message if
    Step 1 flagged commit-message issues).
6.  Verify `git status --porcelain` is empty, `git rev-parse HEAD` differs from
    `prev_head`, and `git show -s --format=%P HEAD` matches `prev_parents`
    (amended rather than stacked). Compute `new_tree = git rev-parse
    HEAD^{tree}` and `new_msg = git log -1 --format=%B HEAD`. Stop immediately
    if `(new_tree, new_msg)` is already in `seen_states` or if `new_tree !=
    prev_tree` and `new_tree` is already in `seen_trees` (allowing
    commit-message-only amends where `new_tree == prev_tree` and `new_msg` is
    new). Otherwise record `seen_trees.setdefault(new_tree, r + 1)` and
    `seen_states[(new_tree, new_msg)] = r + 1`, append to the cumulative ledger,
    and proceed to Round `r + 1` (Step 2).

## Final Report

Emit a concise summary table showing each round's commit hash, tree hash,
`verdict`, `stopped_after_tier`, `invasive_count`, and `local_count`, followed
by the final outcome (`READY`, converged with `[LOCAL]`-only findings,
oscillation/rubric-conflict escalation, or `max_rounds` reached) and any
remaining open items.
