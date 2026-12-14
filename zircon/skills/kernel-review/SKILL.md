---
name: kernel-review
description: >
  Evaluates a Fuchsia or Zircon Git commit before human review across commit
  message, multi-arch build and test, C++-to-Rust porting parity, upstream
  Fuchsia code review, Zircon kernel checklists, disassembly, concurrency,
  Rust provenance, unsafe Rust soundness, and formatting, using staged short-
  circuit gates for iterative review-fix-review cycles. Use when running
  /kernel-review or validating a Fuchsia kernel commit for review readiness.
  Do NOT use for quick single-pass code reviews (use /review instead),
  external repositories, or authoring and amending commits.
---

# Kernel review

## Goal

Evaluate the current Fuchsia Git commit (`HEAD`) using the staged checks below
and report whether it is ready for human review (or whether an iterative `review
-> fix -> review` loop should fix blockers before deeper passes).

* DO NOT leave edits in the Git commit or working tree (temporary working-tree
  changes in Steps 5 and 8 require a clean tree from Step 0 and must restore the
  exact saved branch or commit hash).
* DO NOT upload to or manipulate Gerrit unless explicitly instructed.

## Knobs

Knobs are given in plain language when invoking `/kernel-review`:

Tier | Step | Check                                     | Default / Knob
---- | ---- | ----------------------------------------- | -----------------------------------
0    | 0    | Pre-flight commit triage                  | Always
1    | 1    | Commit message                            | Always
1    | 2    | Build and test                            | On; `"skip build"` / add arches
1    | 3a   | C++ to Rust structural diff (`babeldiff`) | Auto: commit ports C++ to Rust
1    | 8    | Code formatting                           | Always
2    | 3b   | C++ to Rust manual parity checklist       | Auto: commit ports C++ to Rust
2    | 4b   | Zircon kernel review checklist            | Always
2    | 6    | Concurrency                               | Auto: diff alters locks/atomics
2    | 7    | Unsafe Rust and provenance                | Auto: diff alters unsafe/ptrs/pin
3    | 4a   | Upstream Fuchsia code review (`review`)   | Always (`standard` default / `deep`)
4    | 5    | Performance and code generation           | `none` (default), `brief`, `thorough`

* **Review mode** (`gated` default vs `exhaustive`): `gated` runs Tier 1 -> Gate
  1 -> Tier 2 -> Gate 2 -> Tier 3 -> Gate 3 -> Step 5, short-circuiting on
  build/test failures or Tier 2 `[INVASIVE]` blockers and continuing through
  Tier 3/Step 5 when zero `[INVASIVE]` findings occur. `exhaustive` (say
  `"exhaustive"`, `"full review"`, or `"no short-circuit"`) bypasses Gates 1-3.
* **Cycle / re-review context** (optional): Pass any prior findings, commit
  hash, or `"previous pass stopped at Tier N"` to relevant steps so they verify
  fixes first.
* **Build and test** (Step 2): On by default (`"skip build"` / `"no build/test"`
  to skip). Always tests `x86` plus touched arch directories and any named extra
  architectures (e.g. `"also arm64"`).
* **Upstream review effort** (Step 4a): `standard` by default (Tier 2 Zircon
  specialists already trace cross-file concurrency, provenance, and unsafe
  invariants); say `"deep upstream review"`, `"deep review"`, or `"deep"` to
  enable cross-file tracing and `code-simplification` in Step 4a.
* **Small-diff fast path** (Tier 2): Auto-enabled when total changed lines
  (`insertions + deletions`) are `< 100` or the commit is a pure deletion CL and
  Step 3 does not apply; collapses applicable Tier 2 Zircon checks (`4b`, `6`,
  `7`) into one combined Zircon Specialist subagent. Say `"no fast path"` or
  `"separate specialists"` to force separate subagents.
* **Performance analysis** (Step 5): `none` (default), `brief` (existing build
  config, at most one incremental `HEAD~1` baseline; default for `"performance
  analysis"` without `"thorough"`), or `thorough` (`x86` and `arm64`
  disassembly, parity checks, and optional candidate edits).
* **Gerrit**: Read-only by default; only upload or comment if explicitly asked.

## Process

Run Step 0 first, then execute applicable steps tier by tier (parallelizing all
applicable steps *within* each tier) and evaluate each gate before advancing.
Synthesize all artifacts in the final Report step.

### Subagent model selection and orchestration

Use `TypeName="self"` for `invoke_subagent` calls (Step 4a defines its own
nested subagents per `.agents/skills/review/SKILL.md`). If `invoke_subagent` is
unavailable, run each applicable step directly in sequence and write its report.

Set `Model` in `invoke_subagent` by task type (this explicitly authorizes
overriding `"inherit"`):

* **Use `Model: "flash"`** for mechanical and tool-heavy steps: Step 0, Step 1,
  Step 2 (escalate to `pro` only for complex build/test failure diagnosis), Step
  3a (`babeldiff`), Step 5 Phase A, and Step 8.
* **Use `Model: "inherit"` (or `"pro"`)** for deep semantic, safety, and
  assembly reasoning: Step 3b, Step 4a (which spawns its own nested
  Round-1/Round-2 subagents), Step 4b, Step 5 Phase B, Step 6, Step 7 (or the
  combined Tier 2 Zircon Specialist on the small-diff fast path), and Report.

**Context, tooling, and artifact efficiency rules:**

1.  **Pass Step 0 bundle paths, never inline diffs**: Step 0 writes `<Artifact
    Directory Path>/scratch/step0_context.md` and `<Artifact Directory
    Path>/scratch/cl.diff`. Pass those two paths plus a compact metadata line
    (repo root, VCS, immutable commit hash, applicable flags) in every
    `invoke_subagent` prompt instead of pasting diffs inline. Subagents read
    those scratch files first and must not re-run `git status`, `git log`, `git
    show`, or symbol-discovery greps already answered there.
2.  **Large contiguous reads, batched greps, and soft turn budgets**: Instruct
    every review subagent (including Step 4a's nested reviewers) to:
    * Read source files in large contiguous windows (**400-800 lines** per
      `read_file`) rather than sequential `<= 150`-line slices, and batch **3-6
      independent `read_file` or `git grep` calls per turn**.
    * Batch related symbol lookups into combined regex greps (`git grep -n -E
      'sym1|sym2|sym3' -- <subdir>`) scoped to relevant subdirectories instead
      of separate single-symbol greps.
    * Target **<= 15-20 tool turns** per subagent and avoid expanding transitive
      callers beyond **2 hops** from a modified hunk unless verifying a concrete
      suspected defect.
3.  **Compact findings-only artifacts and concise messages**: Instruct each
    reporting subagent to write directly to `<Artifact Directory Path>/`
    (`UserFacing: true`) and never write outputs inside the Fuchsia checkout.
    Step reports (especially Steps 3b, 4b, 6, 7) must use a **compact
    findings-only format**: a short verdict plus a 1-line status bullet per
    verified-clean checklist area, with full analysis and `file:line` citations
    *only* for actual actionable findings (no multi-page proofs of clean code,
    unaffected lock tables, or passing-item rosters). Return a concise
    `send_message` summary with verdict, `[INVASIVE]`/`[LOCAL]` counts, artifact
    path, and a 1-line bullet per actionable finding.
4.  **Wait for the full wave, then batch Root artifact reads**: Launch all
    parallel subagents for a tier (or the full independent wave in `exhaustive`
    mode) in one turn, then **wait until every subagent in that wave finishes**
    before reading their artifacts in a single batched turn of parallel
    `read_file` calls. Never incrementally read partial artifacts while slower
    siblings are still running.
5.  **Avoid working-tree and build-directory races**: Steps mutating the build
    dir or tree (Step 2 builds, Step 5 `HEAD~1`, Step 8 `fx format-code`) must
    not run concurrently with siblings reading/mutating the tree during `HEAD~1`
    or mutating formatting. Whenever any sibling runs concurrently with Step 8,
    run Step 8 read-only (`fx lint --files=...` or per-file `fx format-code
    --emit`).
6.  **Do not forbid nested subagents in Step 4a**: Never add "no nested
    subagents" or "run checks directly without subagents" guardrails to Step 4a;
    `.agents/skills/review/SKILL.md` requires isolated Round-1 and Round-2
    subagents.

### Staged execution and short-circuit gates

In `gated` mode (default), enforce three gates so invasive fixes happen *before*
expensive multi-agent reviews and disassembly:

* **Severity tags**: Tier 1 and Tier 2 subagents tag every actionable finding as
  **`[INVASIVE]`** or **`[LOCAL]`**:
  * **`[INVASIVE]`**: Build/test failure; widespread `babeldiff` missing items
    or structural divergence; API/signature or FFI boundary redesign; wrong FFI
    shim/facade ownership; struct layout or pinning redesign; concurrency,
    provenance, or borrow-lifetime soundness bug; safe-API loophole requiring
    `unsafe fn` or signature change; missing regression test for a bug fix;
    bundled out-of-scope edits; or widespread parity rewrites.
  * **`[LOCAL]`**: Commit-message wording, formatting/line-width nits, comment
    phrasing, `TODO` format, minor naming/spelling/import cleanups, isolated
    `cold_path()` or `#[inline]` hints, or single-line lint fixes.
* **Gate 1 (after Tier 1: Steps 1, 2, 3a, 8)**: Short-circuit on Step 2
  build/test failure (after diagnosing non-trivial failures) or widespread Step
  3a `babeldiff` mismatches. Do **not** short-circuit solely for `[LOCAL]`
  commit-message or formatting issues.
* **Gate 2 (after Tier 2: Steps 3b, 4b, 6, 7 -- or combined Zircon Specialist on
  the small-diff fast path)**: Short-circuit on **any `[INVASIVE]` finding** in
  Tier 2, skipping Tier 3 (Step 4a) and Step 5 and proceeding directly to `##
  Report` with `NEEDS_FIXES_SHORT_CIRCUITED`. Otherwise advance to Tier 3.
* **Gate 3 (after Tier 3: Step 4a; before Step 5)**: Run requested Step 5
  **only** when Tiers 1-3 produced **zero** blocking or code-modifying findings;
  otherwise defer Step 5 until code stabilizes.

In `exhaustive` mode, ignore Gates 1-3 and launch all applicable steps (waiting
for Step 0 first, waiting for Step 2 before Step 5, keeping Step 8 read-only
while siblings run, and waiting for the full wave before batch-reading
artifacts).

### 0. Pre-flight commit triage

Model: `"flash"`.

Always spawn a `Model: "flash"` subagent (run directly in Root only if
`invoke_subagent` is unavailable). Inspect the target commit (`git rev-parse
HEAD`, `git symbolic-ref --short HEAD` or detached, `git status --porcelain`,
`git log -1`, `git show --stat`, and diff; or `jj` equivalents if `.jj` exists)
and write two shared scratch files:

* `<Artifact Directory Path>/scratch/cl.diff`: full unified diff of the commit.
* `<Artifact Directory Path>/scratch/step0_context.md`: compact bundle with:
  1.  Repository/revision metadata: `<fuchsia_repo_root>`, owning repo root, VCS
      (`git` or `jj`), `--project` (`fuchsia` or `vendor/google`), resolved
      immutable commit hash (not `HEAD` or `@-`), branch name (or `detached`),
      and clean-tree status.
  2.  Full commit message, subject `[tag]`, `Bug:`, and `Test:` footers.
  3.  `git show --stat`, diff size (`+insertions/-deletions`), modified file
      paths (relative to owning repo root), and changed line ranges per file.
  4.  Required Step 2 architectures (`x86` plus modified arch dirs and
      user-requested arches) and whether `//zircon/kernel` is modified.
  5.  Applicability flags (evaluated strictly against **modified/added diff
      hunks**, never ambient code elsewhere in touched files):
      * **Step 3 (3a/3b)**: Commit ports C++ production code, tests, or tools/
        FIDL services to Rust (list paired C++ and Rust paths).
      * **Step 6 (Concurrency)**: Modified/added hunks introduce, remove, or
        alter locks, lock guards, atomics, memory orderings, `UnsafeCell`,
        `spin_loop` / yield hints, IRQ/preemption disabling, cross-CPU shared
        state, or call sites inside locked/concurrent critical sections. Skip
        pure dead-code removals or edits that do not alter concurrency
        invariants.
      * **Step 7 (Unsafe Rust and provenance)**: Modified/added hunks add or
        alter `unsafe` blocks/functions/traits/impls, `# Safety` / `// SAFETY:`,
        raw/tagged pointers, pointer casts, `NonNull`, `MaybeUninit`,
        `OpaqueFacade`, `#[pin_data]` / `Pin` / `!Unpin`, `Recyclable` /
        `UniquePtr` / `RefPtr` hooks, `&'static T` boot globals, references
        across blocking/rescheduling/VM-exit calls, inline `asm!`, panic/halt
        handlers, or safe APIs enforcing safety invariants for modified `unsafe`
        code. Skip pure deletions of `unsafe` code or safe call-site edits that
        do not alter `unsafe`, raw-pointer, or pinning invariants.
      * **Small-diff fast path**: `true` when `insertions + deletions < 100` (or
        pure deletion / dead-code removal with `insertions <= 10`), Step 3 does
        not apply, and the user did not opt out (`"no fast path"`).
  6.  Compact batched `git grep` index (`git grep -n -E 'sym1|sym2|...' --
      <subdir>`) of definitions and direct callers for key modified symbols.

Return only the two paths (`step0_context.md`, `cl.diff`), compact metadata, and
applicability flags to Root via `send_message`.

### 1. Commit message (Tier 1)

Model: `"flash"`.

Delegate to a `flash` subagent (passing `step0_context.md` and `cl.diff`) for a
**read-only** audit against
`<fuchsia_repo_root>/.agents/skills/fuchsia-commit-message-auditor/SKILL.md` and
`fx lint --only=commit_msg` (or `./scripts/fuchsia-vendored-python
scripts/shac/commit_msg_checker.py --strict`; never run mutating steps like `fx
format-code`, `fx lint --fix`, `git add`, or `git commit --amend`), plus these
Zircon criteria:

1.  Appropriate `[tag]` and subject description.
2.  Clear high-level motivation ("why" now) and explicit change framing (1:1
    port, non-functional cleanup, prerequisite refactor, bug fix, or behavioral
    change) rather than a mechanical line-by-line "what" summary. For
    speculative optimizations, tuning changes, or invasive additions to
    sensitive core subsystems (`timer`, `scheduler`, `vm`, `arch`), require
    concrete/measured workload motivation (leave evaluating whether simpler
    local state avoids core-subsystem churn to Step 4b).
3.  No bundled unrelated subsystem edits or secondary refactorings/optimizations
    mixed into a port or lock-free change beyond what the commit motivates.
4.  If `Bug:` is present, verifies it exists and fits the commit (absent is ok).
5.  If `Test:` is present, verifies referenced tests are relevant (absent ok).
6.  Briefly motivates non-obvious compiler/codegen workarounds or helper types
    (e.g. `GuardSlot` outlining a dead re-initialization path).

Tag bundled out-of-scope edits `[INVASIVE]`; tag missing `[tag]`, placeholders,
missing "why"/framing, missing workload motivation, or wording nits `[LOCAL]`.
Write a compact findings-only report to `<Artifact Directory
Path>/step1_commit_msg.md` (`UserFacing: true`).

### 2. Build and test (Tier 1)

Model: `"flash"` for execution; `"pro"` for complex failure diagnosis.

Skip if `"skip build"` / `"no build/test"` was requested; otherwise run via a
`flash` subagent (passing `step0_context.md`):

1.  Build and test `x86`, any arch whose arch-specific dirs/files are modified
    (common code used by an arch does not trigger it), plus requested arches.
2.  Include and build related tests, run them, and run full `core-tests` if
    **any** file under `//zircon/kernel` is modified.
3.  Run `fx bazel shutdown` when done (unless Step 5 immediately reuses Bazel).

Any build or test failure is `[INVASIVE]` and trips Gate 1 in `gated` mode. For
passes or obvious typos, the `flash` subagent writes the Step 2 report directly;
for non-trivial failures, return exact compiler/test errors so a `pro` agent
diagnoses root cause before stopping at Gate 1.

### 3. C++ to Rust conversion (Tier 1: 3a, Tier 2: 3b)

Run only if Step 0 flagged a C++-to-Rust port; otherwise skip.

#### 3a. Automated babeldiff structural diff (Tier 1)

Model: `"flash"`.

Spawn a `flash` subagent (passing `step0_context.md`, `cl.diff`, and paired C++
and Rust paths) to run `<fuchsia_repo_root>/zircon/skills/babeldiff/SKILL.md`
and write its raw summary to `<Artifact Directory
Path>/scratch/step3a_babeldiff.txt` (if unavailable, note the omission and
continue to Step 3b). Tag widespread unported items or major structural
mismatches `[INVASIVE]` for Gate 1; pass the summary path to Step 3b.

#### 3b. Manual C++ to Rust parity checklist (Tier 2)

Model: `"inherit"`.

Spawn a `Model: "inherit"` subagent (passing `step0_context.md`, `cl.diff`,
paired C++/Rust paths, and Step 3a's `babeldiff` path) to evaluate
[cpp_to_rust_checklist.md](references/cpp_to_rust_checklist.md) and
[ffi_and_api_hygiene.md](references/ffi_and_api_hygiene.md). Do **not**
separately run `<fuchsia_repo_root>/zircon/skills/cpp-to-rust-rubric/SKILL.md`
here; Step 4a already runs it on `zircon/*.rs` files. Tag findings `[INVASIVE]`
or `[LOCAL]` and write a compact findings-only report directly to `<Artifact
Directory Path>/step3b_cpp_to_rust.md` (`UserFacing: true`).

### 4. Fuchsia review (Tier 2: 4b, Tier 3: 4a)

Step 4 splits the fast Zircon checklist (`4b`, Tier 2) from the upstream Fuchsia
`/review` pipeline (`4a`, Tier 3 after Gate 2, or parallel in `exhaustive`
mode).

#### 4b. Zircon kernel review checklist (Tier 2)

Model: `"inherit"`.

* **Small-diff fast path**: When Step 0 set `small_diff_fast_path: true`, run
  **one** combined **Zircon Specialist** `Model: "inherit"` subagent instead of
  separate subagents for Steps 4b, 6, and 7. Pass `step0_context.md`, `cl.diff`,
  and the applicable rubrics (`zircon_checklist.md`, `ffi_and_api_hygiene.md`,
  plus `concurrency_and_provenance.md` if Step 6 fired, and
  `unsafe_rust_checklist.md` + `provenance-review` + `unsafe-rust-review` if
  Step 7 fired). Write a single compact findings-only report to `<Artifact
  Directory Path>/step4b_zircon_specialist.md` (`UserFacing: true`) noting which
  checklists (`4b`, `6`, `7`) ran vs. were N/A.
* **Standard path**: Spawn a dedicated `Model: "inherit"` subagent (passing
  `step0_context.md` and `cl.diff`) to apply
  [zircon_checklist.md](references/zircon_checklist.md) and, especially when
  Step 3 was skipped,
  [ffi_and_api_hygiene.md](references/ffi_and_api_hygiene.md). Tag findings
  `[INVASIVE]` or `[LOCAL]` and write a compact findings-only report directly to
  `<Artifact Directory Path>/step4b_zircon_checklist.md` (`UserFacing: true`).
  Step 4b does **not** re-run `.agents/skills/review/SKILL.md`.

#### 4a. Upstream Fuchsia review pipeline (Tier 3)

Model: `"inherit"`.

Run after Gate 2 passes (or unconditionally in `exhaustive` mode). Spawn a
dedicated `Model: "inherit"` subagent (passing `step0_context.md`, `cl.diff`,
`<fuchsia_repo_root>`, owning repo root, VCS, `--project`, resolved immutable
commit hash, and Step 3b's report path if Step 3 ran) to execute the in-tree
Fuchsia review skill end-to-end with these `kernel-review` overrides:

* **Explicit skill and effort mode**:
  * Read and follow `<fuchsia_repo_root>/.agents/skills/review/SKILL.md`
    end-to-end (never load an external `review` skill or cherry-pick skills).
  * Run in **`standard`** mode by default unless the user explicitly requested
    `deep` mode (e.g. `"deep upstream review"` or `"deep"`).
* **Pin worktree, script paths, commit hash, and efficiency rules**:
  * Run `<fuchsia_repo_root>/.agents/skills/review/scripts/resolve_skills.py`
    with `--repo_root=<fuchsia_repo_root>` and `--project`, and
    `render_report.py` with `--workspace=<fuchsia_repo_root>`.
  * Pass owning repo root, VCS, immutable commit hash (never a symbolic ref),
    `step0_context.md`, `cl.diff`, and the large-read-window / batched-grep /
    soft-turn-budget rules to every nested subagent.
  * When Step 3 ran, pass Step 3b's report path to any `cpp-to-rust-rubric`
    Round-1 reviewer so it skips re-deriving parity issues already flagged in
    Step 3b.
* **Mandatory multi-agent execution**: Whenever `define_subagent` and
  `invoke_subagent` are available, follow the multi-agent path in the selected
  mode skill (never fall back to single-agent review to save latency/turns or
  because the diff looks small).
* **Output handoff contract**:
  * Complete Step 5 of `.agents/skills/review/SKILL.md` with `render_report.py
    --workspace=<fuchsia_repo_root>` (fixing JSON validation errors until exit
    0).
  * Write rendered Markdown verbatim to `<Artifact Directory
    Path>/step4a_fuchsia_review.md` (`UserFacing: true`), copy validated
    `review.json` to `<Artifact Directory Path>/scratch/step4a_review.json`, and
    return via `send_message`: decision, blocking/suggestion counts, Round-1
    `agent_skills`, challenger stats (`challenger_kept` / `challenger_total`
    when Round 2 ran), both paths, and 1-line bullets per surviving finding.
* **Parent compliance check**: Verify `scratch/step4a_review.json` passed
  `render_report.py` and nested Round-1 reviewers ran (when `retained_files` was
  non-empty); otherwise note degraded coverage or re-dispatch Step 4a.

### 5. Performance and code generation (Tier 4 / Post-Gate 3)

Model: `"flash"` for Phase A; `"inherit"` for Phase B.

Skip when `none` (default), or in `gated` mode if any gate tripped. When `brief`
or `thorough` is requested and Gate 3 passes (or in `exhaustive` mode after Step
2), follow [performance_codegen.md](references/performance_codegen.md):

1.  **Phase A (`Model: "flash"`)**: Build/locate the minimal affected binary
    (kernel-only target for `//zircon/kernel`), extract `llvm-objdump
    --disassemble-symbols=<sym>` into `<Artifact Directory Path>/scratch/`, and
    run `fx bazel shutdown`. Only perform a temporary `HEAD~1` checkout when
    Step 0 confirmed a clean tree and no sibling is reading it; immediately
    restore the saved branch or Step 0 commit hash.
2.  **Phase B (`Model: "inherit"`)**: Analyze the scratch disassembly and
    `cl.diff` against Phase B checks in `performance_codegen.md` and write a
    compact findings-only report artifact.

### 6. Concurrency (Tier 2)

Model: `"inherit"`.

Run only if Step 0 flagged concurrency changes in modified/added diff hunks;
otherwise skip (on the small-diff fast path, run inside Step 4b's combined
Zircon Specialist). Spawn a `Model: "inherit"` subagent (passing
`step0_context.md` and `cl.diff`) to evaluate
[concurrency_and_provenance.md](references/concurrency_and_provenance.md#concurrency-review),
tag findings `[INVASIVE]` or `[LOCAL]`, and write a compact findings-only report
to `<Artifact Directory Path>/step6_concurrency.md` (`UserFacing: true`).

### 7. Unsafe Rust and provenance (Tier 2)

Model: `"inherit"`.

Run only if Step 0 flagged `unsafe`, raw/tagged pointer, pinning, or provenance
changes in modified/added diff hunks; otherwise skip (on the small-diff fast
path, run inside Step 4b's combined Zircon Specialist). Spawn a **single**
`Model: "inherit"` subagent (passing `step0_context.md` and `cl.diff`) covering
all four rubrics in one pass:

1.  [unsafe_rust_checklist.md](references/unsafe_rust_checklist.md) (safe-API
    loopholes, unchecked preconditions, IRQ re-entrancy, `asm!`, FFI callbacks).
2.  [concurrency_and_provenance.md](references/concurrency_and_provenance.md#provenance-review)
    (strict provenance, tagged pointers, `OpaqueFacade`, `&'static T`,
    `Pin::project()`, `Recyclable`, borrows across blocking/VM-exit).
3.  [ffi_and_api_hygiene.md](references/ffi_and_api_hygiene.md#pinning-fidelity-and-soundness)
    (`#[pin_data]`, `!Unpin`, `Pin<Box<T>>`, `PinnedDrop`).
4.  Local `unsafe-rust-review` skill (read its local `SKILL.md` from `<skills>`
    or `skill_search`; never fetch from the web; external install at
    https://github.com/google/rust-skills), auditing `# Safety` contracts and
    `// SAFETY:` proofs on modified/added `unsafe` blocks. In `gated` mode,
    evaluate items 1-3 first; if `[INVASIVE]` blockers require rewriting an
    `unsafe` block/API, skip exhaustive `// SAFETY:` proof-prose audits on the
    code to be rewritten and focus on reporting all `[INVASIVE]` findings.

Tag findings `[INVASIVE]` or `[LOCAL]` and write a compact findings-only report
to `<Artifact Directory Path>/step7_unsafe_and_provenance.md` (`UserFacing:
true`).

### 8. Code formatting (Tier 1)

Model: `"flash"`.

Delegate to a `flash` subagent (passing `step0_context.md` and `cl.diff`) to
evaluate [formatting_and_lint.md](references/formatting_and_lint.md). Run
read-only `fx lint --files=...` (or per-file `fx format-code --emit`) whenever
any sibling runs concurrently or the tree was dirty in Step 0; only run mutating
`fx format-code` on a clean tree with no concurrent siblings (reverting
temporary edits immediately). Tag findings `[LOCAL]` and write a compact
findings-only report to `<Artifact Directory Path>/step8_formatting.md`
(`UserFacing: true`).

## Report

Wait until all active subagents in the final wave finish, then batch-read needed
step report artifacts (including `<Artifact Directory
Path>/scratch/step4a_review.json` alongside `step4a_fuchsia_review.md` when Tier
3 ran) in a single turn of parallel `read_file` calls. Deduplicate overlapping
findings across steps (preserving `[INVASIVE]`/`[LOCAL]` and `[Pre-existing]`
tags plus concrete `file:line` anchors), and emit:

1.  **Machine-readable gate summary**: Write `<Artifact Directory
    Path>/scratch/kernel_review_gate.json`:

    ```json
    {
      "verdict": "READY | NEEDS_FIXES_SHORT_CIRCUITED | NEEDS_FIXES_FULL",
      "mode": "gated | exhaustive",
      "stopped_after_tier": 1,
      "steps_run": ["0", "1", "2", "3a", "8"],
      "steps_skipped_short_circuit": ["3b", "4b", "6", "7", "4a", "5"],
      "steps_skipped_na": [],
      "invasive_count": 1,
      "local_count": 2
    }
    ```

    Use `"stopped_after_tier": "complete"` when no gate short-circuited. On the
    small-diff fast path, list Tier 2 step IDs evaluated by the combined Zircon
    Specialist in `steps_run` and non-applicable ones in `steps_skipped_na`.

2.  **Concise user-facing summary**: Lead with a status header (`Verdict`,
    `Mode`, `Stopped after`, `Steps run`, and any `Steps skipped
    (short-circuited)`), followed by deduplicated `[INVASIVE]` and `[LOCAL]`
    actionable findings with `file:line` anchors and a ready/not-ready
    recommendation.
