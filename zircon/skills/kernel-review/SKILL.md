---
name: kernel-review
description: >
  Evaluates a Fuchsia or Zircon Git commit before human review across commit
  message, multi-arch build and test, C++-to-Rust porting parity, upstream
  Fuchsia code review, Zircon kernel checklists, disassembly, concurrency,
  Rust provenance, unsafe Rust soundness, and formatting, applying staged
  short-circuit gates for iterative review-fix-review cycles and chain-aware
  filtering against later commits or CLs. Use when running /kernel-review,
  validating a Fuchsia kernel commit for review readiness, or handling a
  single-run review-and-fix request (e.g., "run kernel-review and fix the
  issues"; /kernel-review itself is read-only, so run it once and fix only
  that run's findings without looping or re-running /kernel-review). Do NOT
  use for lightweight quick code reviews (use /review instead), external
  repositories, or standalone commit authoring and amending.
---

# Kernel review

## Goal

Evaluate the current Fuchsia Git commit (`HEAD`) using the staged checks below
and report whether it is ready for human review (or whether an iterative `review
-> fix -> review` loop should fix blockers before deeper passes).

* DO NOT leave edits in the Git commit or working tree during the review pass
  (temporary working-tree changes in Step 5 require a clean tree from Step 0 and
  must restore the exact saved branch or commit hash; apply requested single-run
  fixes only after reporting, without re-running `/kernel-review`).
* DO NOT upload to or manipulate Gerrit unless explicitly instructed.

## Steps and knobs

Artifact paths are relative to `<Artifact Directory Path>/`. Files under
`scratch/` are internal persisted handoff files written without
`ArtifactMetadata` (not `UserFacing: true`). Only `step5_performance.md` (when
Step 5 runs) is written as a `UserFacing: true` artifact; all other reporting
and audit output rolls into `## Report`.

Tier | Step | Check | Model | Artifact | Default / Knob
---- | ---- | ----- | ----- | -------- | --------------
0 | 0 | Pre-flight commit triage | `flash` | `scratch/step0_context.md`, `scratch/cl.diff` | Always
1 | 1 | Commit message | `flash` | `scratch/step1_commit_msg.md` | Always
1 | 2 | Build and test | `flash` (`pro` diagnosis) | `scratch/step2_build_test.md` | On; `"skip build"` / extra arches
1 | 3a | C++ to Rust structural diff (`babeldiff`) | `flash` | `scratch/step3a_babeldiff.txt` | Auto: C++-to-Rust port
1 | 8 | Code formatting (read-only) | `flash` | `scratch/step8_formatting.md` | Always
2 | 3b | C++ to Rust manual parity checklist | `inherit` | `scratch/step3b_cpp_to_rust.md` | Auto: C++-to-Rust port
2 | 4b | Zircon kernel review checklist | `inherit` | `scratch/step4b_zircon_checklist.md` (fast path: `scratch/step4b_zircon_specialist.md`) | Always
2 | 6 | Concurrency | `inherit` | `scratch/step6_concurrency.md` | Auto: locks/atomics changed
2 | 7 | Unsafe Rust and provenance | `inherit` | `scratch/step7_unsafe_and_provenance.md` | Auto: unsafe/ptrs/pin changed
3 | 4a | Upstream Fuchsia code review (`review`) | `inherit` | `scratch/step4a_fuchsia_review.md`, `scratch/step4a_review.json` | Always (`standard` / `deep`)
4 | 5 | Performance and code generation | `flash` (A), `inherit` (B) | `scratch/` disasm, `step5_performance.md` (`UserFacing: true`) | `none`, `brief`, `thorough`
5 | 9 | Chain-aware comment filter | `flash` (root `inherit` escalation) | `scratch/chain_filter.json` (audit inline in `## Report`) | Auto: later CLs exist; `"no chain"`

Plain-language knobs when invoking `/kernel-review`:

* **Review mode**: `gated` (default) enforces Gates 1-3 below. Say
  `"exhaustive"`, `"full review"`, or `"no short-circuit"` to bypass them.
  Single-run requests (including review-and-fix) stay `gated` by default; if a
  gate stops early, report any skipped tiers instead of re-running
  `/kernel-review`, and when fixes are requested, fix only that run's findings.
* **Cycle / re-review context** (optional): Forward any prior findings, commit
  hash, or `"previous pass stopped at Tier N"` to relevant steps so they verify
  fixes first.
* **Build and test** (Step 2): On by default; skip on `"skip build"` / `"no
  build/test"`. Tests `x86`, any arch with modified arch-specific files (shared
  code does not trigger extra arches), and any named extra arches (e.g. `"also
  arm64"`).
* **Small-diff fast path** (Tier 2): Auto-enabled when `insertions + deletions <
  100` (or pure deletion / dead-code removal with `insertions <= 10`) and Step 3
  does not apply. Collapses applicable Tier 2 checks (`4b`, `6`, `7`) into one
  combined Zircon Specialist subagent. Opt out with `"no fast path"` or
  `"separate specialists"`.
* **Upstream review effort** (Step 4a): `standard` by default (Tier 2
  specialists already trace concurrency, provenance, and unsafe invariants); say
  `"deep upstream review"`, `"deep review"`, or `"deep"` to enable cross-file
  tracing and `code-simplification`.
* **Performance analysis** (Step 5): `none` (default), `brief` (also the default
  for `"performance analysis"` without `"thorough"`), or `thorough`; see
  [performance_codegen.md](references/performance_codegen.md).
* **Chain awareness** (Step 9): `auto` (default: discover local and Gerrit later
  commits/CLs, fail-open on errors). Disable with `"no chain"` / `"ignore
  chain"`, restrict to local stacks with `"local chain only"`, pin a forked
  local branch with `"chain tip <rev>"`, or pass a Gerrit change/patchset/host
  or pre-fetched `--related-json` / `chain_index.json` path (callers that amend
  `HEAD` across rounds should reuse Round 1's `chain_index.json` or pass `"no
  chain"`).

## Process

Run Step 0 first, execute applicable steps tier by tier (parallelizing all
applicable steps *within* each tier), evaluate each gate before advancing, and
synthesize results in `## Report`.

### Subagent orchestration and default contract

* **Dispatch & model override**: Use `invoke_subagent` with `TypeName="self"`
  and the `Model` from the table above (explicitly overriding default
  `"inherit"` where `flash` is listed; `pro` may replace `inherit`). If
  `invoke_subagent` is unavailable, run applicable steps directly in sequence.
* **Default handoff contract** (applies to every step below unless noted):
    * Pass `<Artifact Directory Path>/scratch/step0_context.md`,
      `scratch/cl.diff`, and a compact metadata line (repo root, VCS, immutable
      commit hash, applicable flags) instead of pasting diffs inline. Subagents
      read those files first and do not re-run `git status`, `git log`, `git
      show`, or symbol greps already answered there.
    * Tier 1 and Tier 2 subagents tag every actionable finding `[INVASIVE]` or
      `[LOCAL]`.
    * Reporting subagents write directly to the table's `Artifact` path (never
      inside the Fuchsia checkout; omit `ArtifactMetadata` for all `scratch/`
      files so they stay non-user-facing, and set `UserFacing: true` only for
      `step5_performance.md`) in a **compact findings-only format**: a short
      verdict plus a 1-line status bullet per clean checklist area, with full
      analysis and `file:line` citations *only* for actionable findings (no
      proofs of clean code or unaffected lock tables). Return a concise
      `send_message` with verdict, `[INVASIVE]`/`[LOCAL]` counts,
      handoff/artifact path, and a 1-line bullet per actionable finding.
    * Before calling `send_message`, if any command was backgrounded, check
      `manage_task(Action="list")` and kill leftover non-daemon tasks so the
      subagent does not stay stuck in `waiting_for_dependents`.
* **Read/grep efficiency**: Instruct review subagents (including Step 4a's
  nested reviewers) to read in 400-800 line windows, batch 3-6 independent
  `read_file`/`git grep` calls per turn, combine related symbol lookups into
  subdir-scoped regex greps (`git grep -n -E 'sym1|sym2' -- <subdir>`), target
  `<= 15-20` tool turns, and stop at `<= 2` transitive caller hops unless
  verifying a concrete defect (or performing `deep` cross-file tracing in Step
  4a).
* **Wave reads**: Launch all parallel subagents for a tier in one turn and wait
  until every sibling finishes before reading their handoff/artifact files in a
  single batched turn of parallel `read_file` calls.
* **Tree/build isolation**: Step 5's temporary `HEAD~1` checkouts or candidate
  edits must never run concurrently with Step 2 builds, the background
  `chain_context.py discover` task, or siblings reading the working tree. Step 8
  is strictly read-only.

### Severity tags and short-circuit gates

* **`[INVASIVE]`**: Build/test failure; widespread `babeldiff` missing items or
  structural divergence; API/signature or FFI boundary redesign; wrong FFI
  shim/facade ownership; struct layout or pinning redesign; concurrency,
  provenance, or borrow-lifetime soundness bug; safe-API loophole requiring
  `unsafe fn` or signature change; missing regression test for a bug fix;
  bundled out-of-scope edits; or widespread parity rewrites.
* **`[LOCAL]`**: Commit-message wording, formatting/line-width nits, comment
  phrasing, `TODO` format, minor naming/spelling/import cleanups, isolated
  `cold_path()` or `#[inline]` hints, or single-line lint fixes.
* **Gate 1 (after Tier 1: Steps 1, 2, 3a, 8)**: Short-circuit on Step 2
  build/test failure (after diagnosing non-trivial failures; never deferrable to
  Step 9) or widespread Step 3a `babeldiff` mismatches. Do **not** short-circuit
  solely for `[LOCAL]` issues.
* **Gate 2 (after Tier 2: Steps 3b, 4b, 6, 7)**: Short-circuit on **any
  `[INVASIVE]` finding**, skipping Tier 3 and Step 5 and proceeding to `##
  Report` with `NEEDS_FIXES_SHORT_CIRCUITED`.
* **Gate 3 (after Tier 3: Step 4a)**: Run requested Step 5 **only** when Tiers
  1-3 produced **zero** blocking or code-modifying findings; otherwise defer
  Step 5 until code stabilizes.
* **Chain-aware gate check (`gated` mode)**: When `chain_descendants > 0` and
  Gate 2 or Gate 3 would trigger, run Step 9 on findings collected so far
  (caching verdicts in `scratch/chain_filter.json`) and short-circuit/defer only
  if qualifying findings survive.

In `exhaustive` mode, ignore Gates 1-3, launch all applicable steps after Step 0
(still waiting for Step 2 and all tree-reading siblings before Step 5), and run
Step 9 once before `## Report`.

### 0. Pre-flight commit triage

Inspect the target commit (`git rev-parse HEAD`, `git symbolic-ref --short HEAD`
or detached, `git status --porcelain`, `git log -1`, `git show --stat`, and
diff; or `jj` equivalents if `.jj` exists) and write:

* `scratch/cl.diff`: full unified diff of the commit.
* `scratch/step0_context.md`: compact bundle containing:
    1.  Metadata: `<fuchsia_repo_root>`, owning repo root, VCS (`git` or `jj`),
        `--project` (`fuchsia`, `vendor/google`, or Gerrit project), resolved
        immutable commit hash (not `HEAD` or `@-`), branch name (or `detached`),
        and clean-tree status.
    2.  Full commit message, subject `[tag]`, `Bug:`/`Fixed:`, `Test:`, and
        `Change-Id:` footers (plus any caller-supplied Gerrit change, patchset,
        or host).
    3.  `git show --stat`, `+insertions/-deletions`, modified file paths
        (relative to owning repo root), and changed line ranges per file.
    4.  Required Step 2 architectures (per `## Steps and knobs`) and whether
        `//zircon/kernel` is modified.
    5.  Applicability flags (evaluated strictly against **modified/added diff
        hunks**, never ambient code in touched files):
        * **Step 3 (3a/3b)**: Commit ports C++ production code, tests, or
          tools/FIDL services to Rust (list paired C++ and Rust paths).
        * **Step 6 (Concurrency)**: Hunks introduce, remove, or alter locks,
          lock guards, atomics, memory orderings, `UnsafeCell`, `spin_loop` /
          yield hints, IRQ/preemption disabling, cross-CPU shared state, or call
          sites inside locked/concurrent critical sections. Skip pure dead-code
          removals or edits leaving concurrency invariants intact.
        * **Step 7 (Unsafe Rust and provenance)**: Hunks add or alter `unsafe`
          blocks/functions/traits/impls, `# Safety` / `// SAFETY:`, raw/tagged
          pointers, pointer casts, `NonNull`, `MaybeUninit`, `OpaqueFacade`,
          `#[pin_data]` / `Pin` / `!Unpin`, `Recyclable` / `UniquePtr` /
          `RefPtr` hooks, `&'static T` boot globals, references across
          blocking/rescheduling/VM-exit calls, inline `asm!`, panic/halt
          handlers, or safe APIs enforcing safety invariants for modified
          `unsafe` code. Skip pure deletions or safe call-site edits leaving
          those invariants intact.
        * **`small_diff_fast_path`**: Per the predicate in `## Steps and knobs`.
    6.  Compact batched `git grep` index (`git grep -n -E 'sym1|sym2|...' --
        <subdir>`) of definitions and direct callers for key modified symbols.

Return only the two paths, compact metadata, and applicability flags via
`send_message`.

Unless `"no chain"` or a pre-fetched index was supplied, in the same turn that
dispatches Tier 1 (or Tiers 1-3 in `exhaustive` mode), launch one read-only
`run_command` calling `<skill_dir>/scripts/chain_context.py discover` (relative
to this `SKILL.md`, via `fuchsia-vendored-python`,
`<fuchsia_repo_root>/scripts/fuchsia-vendored-python`, or `python3` 3.10+) with
`--repo-root=<owning_repo_root> --rev=<sha> --vcs=<git|jj>
--source=<auto|local|gerrit> --out=<Artifact Directory
Path>/scratch/chain_index.json` (plus optional `--change`, `--patchset`,
`--host`, `--project`, `--change-id`, `--chain-tip`, `--related-json`). Do
**not** pass `scratch/chain_index.json` to Steps 1-8. Chain discovery is
strictly fail-open: never stop the review or ask the user to run `gcert` on
auth, SSO, network, or lookup warnings; fail closed to `KEEP` and continue.

### 1. Commit message (Tier 1)

Run a **read-only** audit against
`<fuchsia_repo_root>/.agents/skills/fuchsia-commit-message-auditor/SKILL.md`
(audit against Step 2's Formatting & Content Rules, Step 3, and the read-only
note in Step 4; skip scratch-file drafting and mutating Steps 1 and 5), plus
these Zircon-specific checks:

1.  Appropriate Zircon `[tag]` prefix on the subject.
2.  Explicit change framing (1:1 port, non-functional cleanup, prerequisite
    refactor, bug fix, or behavioral change). For speculative optimizations,
    tuning changes, or invasive additions to sensitive core subsystems (`timer`,
    `scheduler`, `vm`, `arch`), require concrete/measured workload motivation
    (leave evaluating simpler local state to Step 4b).
3.  No bundled unrelated subsystem edits or secondary refactorings/optimizations
    mixed into a port or lock-free change beyond what the commit motivates.
4.  If `Bug:` is present, verify it exists and fits the commit (absent is ok).
5.  Briefly motivate non-obvious compiler/codegen workarounds or helper types.

Tag bundled out-of-scope edits `[INVASIVE]`; tag missing `[tag]`, placeholders,
missing "why"/framing, missing workload motivation, or wording nits `[LOCAL]`.

### 2. Build and test (Tier 1)

Skip if disabled via knob. Using `step0_context.md`'s architecture list:

1.  Build and test the required architectures, including related tests.
2.  Run full `core-tests` if **any** file under `//zircon/kernel` is modified
    (follow [Kernel boot tests](../../AGENTS.md#kernel-boot-tests) when running
    QEMU boot tests non-interactively).
3.  Run `fx bazel shutdown` when done (unless Step 5 immediately reuses Bazel).

Any build or test failure is `[INVASIVE]`. For passes or obvious typos, write
`scratch/step2_build_test.md` directly; for non-trivial failures, return exact
compiler/test errors so a `pro` subagent diagnoses root cause before Gate 1.

### 3. C++ to Rust conversion (Tier 1: 3a, Tier 2: 3b)

Run only if Step 0 flagged a C++-to-Rust port. Also pass paired C++/Rust paths.

#### 3a. Automated babeldiff structural diff (Tier 1)

Run `<fuchsia_repo_root>/zircon/skills/babeldiff/SKILL.md` and write its raw
summary to `scratch/step3a_babeldiff.txt` (if unavailable, note the omission and
continue to Step 3b). Tag widespread unported items or major structural
mismatches `[INVASIVE]`.

#### 3b. Manual C++ to Rust parity checklist (Tier 2)

Also pass `scratch/step3a_babeldiff.txt`. Evaluate
[cpp_to_rust_checklist.md](references/cpp_to_rust_checklist.md) and
[ffi_and_api_hygiene.md](references/ffi_and_api_hygiene.md). Do **not** run
`<fuchsia_repo_root>/zircon/skills/cpp-to-rust-rubric/SKILL.md` here; Step 4a
runs it on files matching the `fuchsia-zircon-cpp-to-rust` config in
`<fuchsia_repo_root>/.agents/code-review/agent_configs.textproto`.

### 4. Fuchsia review (Tier 2: 4b, Tier 3: 4a)

#### 4b. Zircon kernel review checklist (Tier 2)

* **Small-diff fast path** (`small_diff_fast_path: true`): Run **one** combined
  Zircon Specialist subagent instead of separate subagents for Steps 4b, 6, and
  7, evaluating [zircon_checklist.md](references/zircon_checklist.md),
  [ffi_and_api_hygiene.md](references/ffi_and_api_hygiene.md), plus
  [concurrency_and_provenance.md#concurrency-review](references/concurrency_and_provenance.md#concurrency-review)
  if Step 6 fired, and the Step 7 rubrics if Step 7 fired. Write
  `scratch/step4b_zircon_specialist.md` noting which of `4b`, `6`, `7` ran vs.
  were N/A.
* **Standard path**: Evaluate
  [zircon_checklist.md](references/zircon_checklist.md) and, especially when
  Step 3 was skipped,
  [ffi_and_api_hygiene.md](references/ffi_and_api_hygiene.md). Do **not** run
  `.agents/skills/review/SKILL.md` here.

#### 4a. Upstream Fuchsia review pipeline (Tier 3)

Run `<fuchsia_repo_root>/.agents/skills/review/SKILL.md` end-to-end with these
`kernel-review`-specific additions (keep its required flags, multi-agent
execution, and handoff flow intact; do **not** add "no nested subagents"
guardrails):

* Use the selected effort knob (`standard` or `deep`) and pin
  `--repo_root=<fuchsia_repo_root>` on `resolve_skills.py` and
  `--workspace=<fuchsia_repo_root>` on `render_report.py`.
* Forward `step0_context.md`, `cl.diff`, and the read/grep efficiency rules to
  every nested subagent.
* For any `cpp-to-rust-rubric` or `cpp-to-rust-dispatcher` Round-1 reviewer
  (whether or not Step 3 ran), pass the `scratch/` handoff paths from completed
  Tier 2 steps (`3b`, `4b`, `6`, `7`) and instruct it **not** to re-read
  `kernel-review/references/*.md` sections owned by Tier 2 or re-derive findings
  already reported there (in `exhaustive` mode where Tier 2 runs in parallel,
  instruct it to skip `kernel-review/references/*.md` checklists owned by Tier
  2).
* Write rendered Markdown verbatim to `scratch/step4a_fuchsia_review.md` (plain
  scratch file without `ArtifactMetadata`, not `UserFacing: true`), copy
  validated `review.json` to `scratch/step4a_review.json`, and include
  `challenger_kept` / `challenger_total` (when Round 2 ran) plus 1-line bullets
  per surviving finding in `send_message`.
* **Parent compliance check**: Verify `scratch/step4a_review.json` passed
  `render_report.py` and nested Round-1 reviewers ran (when `retained_files` was
  non-empty); otherwise note degraded coverage or re-dispatch Step 4a.

### 5. Performance and code generation (Tier 4 / Post-Gate 3)

Skip when `none`. Otherwise follow
[performance_codegen.md](references/performance_codegen.md) (Phase A extracts
`llvm-objdump` disassembly into `scratch/`; Phase B analyzes it and writes
`step5_performance.md` with `UserFacing: true`).

### 6. Concurrency (Tier 2)

Run only if Step 0 flagged concurrency changes (unless merged into Step 4b).
Evaluate
[concurrency_and_provenance.md#concurrency-review](references/concurrency_and_provenance.md#concurrency-review).

### 7. Unsafe Rust and provenance (Tier 2)

Run only if Step 0 flagged `unsafe`, pointer, pinning, or provenance changes
(unless merged into Step 4b). Cover all four rubrics in one pass:

1.  [unsafe_rust_checklist.md](references/unsafe_rust_checklist.md).
2.  [concurrency_and_provenance.md#provenance-review](references/concurrency_and_provenance.md#provenance-review).
3.  [ffi_and_api_hygiene.md#pinning-fidelity-and-soundness](references/ffi_and_api_hygiene.md#pinning-fidelity-and-soundness).
4.  Local `unsafe-rust-review` skill (read its `SKILL.md` from `<skills>` or
    `skill_search`; never fetch from the web; if unavailable locally, note the
    omission and continue), auditing `# Safety` contracts and `// SAFETY:`
    proofs on modified/added `unsafe` blocks. In `gated` mode, evaluate items
    1-3 first and skip exhaustive `// SAFETY:` proof-prose audits on code
    already slated for `[INVASIVE]` rewrite.

### 8. Code formatting (Tier 1)

Run a strictly read-only evaluation of
[formatting_and_lint.md](references/formatting_and_lint.md) and tag all findings
`[LOCAL]`.

### 9. Chain-aware comment filter (Tier 5)

Skip when disabled, `chain_descendants == 0`, or zero deduplicated candidate
findings remain (without reading the reference file). Otherwise follow
[chain_awareness.md](references/chain_awareness.md): Stage A deterministically
auto-keeps the first three `Always KEEP` categories in
[chain_awareness.md](references/chain_awareness.md#keep-vs-drop-decision-rules)
and runs `chain_context.py fetch-diffs` into a per-pass
`scratch/chain/pass-<tag>` dir for matched files/symbols (skipping Stage B if
`entries_fetched == 0`); Stage B runs a `flash` batch (`KEEP` / `DROP` /
`ESCALATE`), and the root agent (`inherit`) resolves any `ESCALATE` items
directly before finalizing `## Report`.

## Report

After batch-reading the final wave's `scratch/` handoff files (including
`scratch/step4a_review.json` alongside `scratch/step4a_fuchsia_review.md` when
Tier 3 ran, plus `step5_performance.md` when Tier 4 ran) and completing any Step
4a re-dispatch, deduplicate overlapping findings across steps (preserving
`[INVASIVE]`/`[LOCAL]` and `[Pre-existing]` tags plus concrete `file:line`
anchors), run Step 9 if applicable (including resolving any `ESCALATE` items),
await or stop the background `chain_context.py discover` task (via
`manage_task`, if started, and always before Step 5 checkouts or finishing `##
Report`), then call `manage_subagents(Action="kill", ConversationIds=[...])`
(when available) with only the IDs spawned by this review (including Step 9) so
idle subagents are terminated; logs and artifacts are preserved, and these
subagents use the inherited workspace. Emit:

1.  **Machine-readable gate summary**: Write `scratch/kernel_review_gate.json`:

    ```json
    {
      "verdict": "READY | NEEDS_FIXES_SHORT_CIRCUITED | NEEDS_FIXES_FULL",
      "mode": "gated | exhaustive",
      "stopped_after_tier": 1,
      "steps_run": ["0", "1", "2", "3a", "8"],
      "steps_skipped_short_circuit": ["3b", "4b", "6", "7", "4a", "5"],
      "steps_skipped_na": [],
      "invasive_count": 1,
      "local_count": 2,
      "chain_descendants": 0,
      "chain_dropped_count": 0,
      "chain_filter_status": "clean | partial | skipped"
    }
    ```

    Use post-filter `verdict` (`READY` when all findings were dropped and no
    gate short-circuited), `invasive_count`, and `local_count`, and always emit
    the `chain_*` fields (`chain_descendants: 0`, `chain_dropped_count: 0`, and
    `chain_filter_status: "skipped"` when disabled): `"partial"` whenever
    discovery or any `fetch-diffs` pass warned, truncated, skipped a stale
    entry, or errored; `"skipped"` when clean and Step 9 was skipped (disabled,
    `chain_descendants == 0`, or zero candidate findings); `"clean"` when Step 9
    ran with no warnings, truncations, skipped stale entries, or errors
    (including `entries_fetched == 0`). Use `"stopped_after_tier": "complete"`
    when no gate short-circuited. On the small-diff fast path, list Tier 2 step
    IDs evaluated by the combined Zircon Specialist in `steps_run` and
    non-applicable ones in `steps_skipped_na`.

2.  **Concise user-facing summary**: Structure the main response in three
    clearly separated parts:
    * **Status header**: `Verdict`, `Mode`, `Stopped after`, `Steps run`, any
      `Steps skipped (short-circuited)`, compact 1-line summaries for notable
      step metadata when those steps ran (Step 2 build/test arch and suite
      pass/fail, Step 4a effort and `challenger_kept`/`challenger_total`, Step 5
      link to `step5_performance.md`), and a 1-line `Chain filter` note when
      `chain_dropped_count > 0` or `chain_filter_status == "partial"`
      (summarizing a single warning inline when `chain_dropped_count == 0`, or
      pointing to the trailing audit section otherwise).
    * **Actionable findings & recommendation**: List **only** the surviving
      deduplicated `[INVASIVE]` and `[LOCAL]` actionable findings with
      `file:line` anchors, followed by the ready/not-ready recommendation.
      Callers posting Gerrit review comments, applying fixes, or returning
      workflow `finding_keys` / `findings_markdown` must use **only** this
      section.
    * **Trailing Step 9 chain-filter audit** (emit **only** after the
      recommendation when `chain_dropped_count > 0`, or when
      `chain_filter_status == "partial"` has warnings, skipped stale entries,
      truncated files, or fetch errors that do not fit in the 1-line header;
      omit otherwise): Render the trailing `### Chain-filter audit (do NOT post
      or fix)` section defined in
      [chain_awareness.md](references/chain_awareness.md#chain-filter-audit-summary)
      (if Step 9 was skipped so `chain_awareness.md` was not loaded, emit that
      heading with a `> Audit only -- do NOT post or fix.` notice and a bullet
      list of discovery warnings directly without loading `chain_awareness.md`).
      Automated callers (Gerrit review-comment wrappers, `kernel-review-loop`,
      `kernel-review-loop-workflow`) must ignore this section when posting
      comments, fixing code, or populating structured findings.
