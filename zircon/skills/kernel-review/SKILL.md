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
-> fix -> review` cycle should fix blocking issues before running deeper
passes).

* DO NOT leave edits in the Git commit or working tree (temporary working-tree
  changes during Steps 5 and 9 require a clean tree from Step 0 and must be
  restored to the exact saved branch or commit hash).
* DO NOT upload to or manipulate Gerrit unless explicitly instructed.

## Knobs

Knobs are given in plain language when invoking `/kernel-review`:

Tier | Step | Check                                        | Default / Knob
---- | ---- | -------------------------------------------- | -----------------------------------
0    | 0    | Pre-flight commit triage                     | Always
1    | 1    | Commit message                               | Always
1    | 2    | Build and test                               | On; say "skip build" / add arches
1    | 3a   | C++ to Rust structural diff (`babeldiff`)    | Auto: commit ports C++ to Rust
1    | 9    | Code formatting                              | Always
2    | 3b   | C++ to Rust manual parity checklist          | Auto: commit ports C++ to Rust
2    | 4b   | Zircon kernel review checklist               | Always
2    | 6    | Concurrency                                  | Auto: locks, atomics, shared state
2    | 7    | Provenance                                   | Auto: raw/tagged pointers, allocs
2    | 8a   | Zircon unsafe Rust structural soundness      | Auto: `unsafe`, `asm!`, pinning
3    | 4a   | Upstream Fuchsia code review (`review`)      | Always (`deep` default / `standard`)
3    | 8b   | Unsafe Rust proof audit (`unsafe-rust-review`)| Auto: `unsafe`, `asm!`, pinning
4    | 5    | Performance and code generation              | `none` (default), `brief`, `thorough`

* **Review mode** (`gated` default vs `exhaustive`):
  * **`gated`** (default): Runs Tier 1 -> Gate 1 -> Tier 2 -> Gate 2 -> Tier 3
    -> Gate 3 -> Step 5, short-circuiting early when build/test fails or Tier 2
    finds `[INVASIVE]` structural/soundness blockers that will rewrite the code
    anyway. When Tiers 1 and 2 have zero `[INVASIVE]` findings, `gated` flows
    through Tier 3 (and Step 5 if requested) to produce a full sign-off.
  * **`exhaustive`** (say `"exhaustive"`, `"full review"`, or `"no
    short-circuit"`): Bypasses short-circuit gates and runs every applicable
    step regardless of earlier findings.
* **Cycle / re-review context** (optional): Callers in a `review -> fix ->
  review` loop may provide prior findings, a prior commit hash, or `"previous
  pass stopped at Tier N"`. Pass that context to relevant steps so they verify
  prior findings are resolved before advancing through the remaining tiers.
* **Build and test** (Step 2): on by default; say "skip build" or "no
  build/test" to skip. Always builds and tests `x86` plus touched arch
  directories; name extra architectures (e.g. "also arm64", "include riscv64")
  to add them.
* **Upstream review effort** (Step 4a): `deep` by default; ask for `standard`
  mode (e.g. "standard review") for a lighter upstream pass.
* **Performance analysis** (Step 5): `none` (default), `brief` (disassembles
  modified functions using the existing build config, with at most one
  incremental `HEAD~1` baseline build; default when asked for "performance
  analysis" without "thorough"), or `thorough` (`x86` and `arm64` disassembly,
  parity checks, and optional candidate edits).
* **Gerrit**: read-only by default; only upload or comment if explicitly asked.

## Process

Run Step 0 first, then execute applicable steps tier by tier (parallelizing all
applicable steps *within* each tier) and evaluate each gate before advancing to
more expensive tiers. Synthesize all artifacts in the final Report step.

### Subagent model selection and orchestration

Use `TypeName="self"` for `invoke_subagent` calls (Step 4a defines its own
nested subagents per `.agents/skills/review/SKILL.md`). If `invoke_subagent` is
unavailable in your toolset, run each applicable step directly in sequence and
write its report artifact yourself.

To minimize `pro` model calls without reducing review quality, set `Model` in
`invoke_subagent` by task type (this explicitly authorizes overriding
`"inherit"`):

* **Use `Model: "flash"`** for mechanical, procedural, and tool-heavy steps:
  Step 0, Step 1, Step 2 (escalate to `pro` only for complex build/test failure
  diagnosis), Step 3a (`babeldiff` CLI), Step 5 Phase A, and Step 9.
* **Use `Model: "inherit"` (or `"pro"`)** for deep semantic, safety, and
  assembly reasoning: Step 3b, Step 4a (which spawns its own nested
  Round-1/Round-2 subagents), Step 4b, Step 5 Phase B, Step 6, Step 7, Step 8a,
  Step 8b, and the Final Report.

**Context and artifact efficiency rules:**

1.  **Pass Step 0 context to downstream subagents**: Include repository/revision
    metadata, clean-tree status, commit message, changed file paths, and changed
    line ranges from Step 0 in every subagent prompt so `pro` subagents do not
    spend turns running `git status` or `git log`.
2.  **Write artifacts directly from subagents**: Instruct each reporting
    subagent to write directly to `<Artifact Directory Path>/` (`UserFacing:
    true`) and return a concise summary plus the artifact path. Never write
    reports, logs, or scratch files inside the Fuchsia checkout.
3.  **Avoid working-tree and build-directory races**: Steps that mutate the
    build directory or working tree (Step 2 builds, Step 5 `HEAD~1` checkout,
    Step 9 `fx format-code`) must not run concurrently with any sibling step
    mutating or reading the working tree during a `HEAD~1` checkout or mutating
    format pass. In Tier 1, whenever any sibling step (Steps 1, 2, or 3a) runs
    concurrently with Step 9, run Step 9 in read-only mode (`fx lint
    --files=...` / per-file `fx format-code --emit`) so it never mutates files
    while concurrent checks read the working tree.
4.  **Do not forbid nested subagents in Step 4a**: Never add "no nested
    subagents" or "run checks directly without subagents" guardrails to the Step
    4a prompt. Fuchsia's `.agents/skills/review/SKILL.md` depends on spawning
    isolated Round-1 reviewer subagents and a separate Round-2 challenger
    subagent.

### Staged execution and short-circuit gates

In `gated` mode (default), enforce three gates so invasive fixes happen *before*
expensive multi-agent reviews, proof-comment audits, and disassembly:

* **Severity tags for gating**: Instruct Tier 1 and Tier 2 subagents to tag
  every actionable finding as **`[INVASIVE]`** or **`[LOCAL]`**:
  * **`[INVASIVE]`**: Build or test failure; widespread `babeldiff` missing
    functions or structural divergence; API/signature or FFI boundary redesign;
    wrong FFI shim/facade ownership; struct layout or pinning redesign;
    concurrency, provenance, or borrow-lifetime soundness bug; safe-API loophole
    requiring `unsafe fn` or signature change; missing regression test for a bug
    fix; bundled out-of-scope edits that should be split; or widespread parity
    errors requiring substantial rewrites.
  * **`[LOCAL]`**: Commit-message wording, formatting or line-width nits,
    comment/doc phrasing, `TODO` format, minor naming/spelling/import cleanups,
    isolated `cold_path()` or `#[inline]` hints, or single-line lint fixes.
* **Gate 1 (after Tier 1: Steps 1, 2, 3a, 9)**:
  * **Short-circuit** if Step 2 fails to build or fails tests (after diagnosing
    non-trivial failures), or if Step 3a (`babeldiff`) reports widespread
    unported items or major structural mismatches.
  * Do **not** short-circuit solely for `[LOCAL]` commit-message or formatting
    issues; collect them and continue to Tier 2.
* **Gate 2 (after Tier 2: Steps 3b, 4b, 6, 7, 8a)**:
  * **Short-circuit** if **any `[INVASIVE]` finding** is reported in Tier 2.
    Skip Tier 3 (Step 4a upstream `/review` and Step 8b `unsafe-rust-review`
    proof audit) and Step 5 (Performance and codegen), and proceed directly to
    `## Report` with `NEEDS_FIXES_SHORT_CIRCUITED`.
  * If Tier 2 reports only `[LOCAL]` findings (or zero findings), advance to
    Tier 3 so the coder can address all remaining items in one final pass.
* **Gate 3 (after Tier 3: Steps 4a, 8b; before Step 5)**:
  * If Step 5 (`brief` or `thorough`) was requested, run Step 5 **only** if
    Tiers 1 through 3 produced **zero** blocking or code-modifying findings,
    because any source edit invalidates disassembly and `HEAD~1` codegen
    comparisons. Otherwise skip Step 5 and note that it was deferred until code
    stabilizes.

In `exhaustive` mode, ignore Gates 1-3 and run all applicable steps (still
waiting for Step 0 first and waiting for Step 2 before Step 5).

### 0. Pre-flight commit triage

Model: `"flash"`.

Spawn a `flash` subagent (or run a single combined inspection if trivial) to
inspect the target commit (`git rev-parse HEAD`, `git symbolic-ref --short HEAD`
or detached state, `git status --porcelain`, `git log -1`, `git show --stat`,
and the diff; or the `jj` equivalents if `.jj` is present at the repository
root) and return a structured summary containing:

1.  Repository and revision metadata: the target `fuchsia.git` worktree root
    (`<fuchsia_repo_root>`), the owning repository root, its VCS (`git` or
    `jj`), the review `--project` (`fuchsia` or `vendor/google`), the resolved
    immutable commit hash (e.g., from `git rev-parse HEAD`, not a symbolic ref
    like `HEAD` or `@-`), the current branch name (or `detached`), and whether
    the working tree is clean.
2.  The full commit message, subject `[tag]`, `Bug:` footer(s), and `Test:`
    footer(s).
3.  The list of modified files (paths relative to the owning repository root)
    and changed line ranges.
4.  Required build/test architectures for Step 2 (`x86` always, plus any
    arch-specific directories modified, plus any user-requested architectures)
    and whether `//zircon/kernel` is modified.
5.  Applicability flags for conditional steps:
    * **Step 3 (3a `babeldiff` / 3b manual parity)**: Does the commit port
      existing C++ production code, unit/integration tests, or userspace
      tools/FIDL services to Rust? (If yes, list the paired C++ and Rust file
      paths.)
    * **Step 6 (Concurrency)**: Does the diff or affected code involve locks,
      atomics, `UnsafeCell`, `spin_loop` / CPU yield hints, parallelism, or data
      structures shared concurrently across CPUs?
    * **Step 7 (Provenance)**: Does the diff manipulate raw pointers, store
      tagged pointers inside integer/atomic words, notionally implement/run an
      allocator, project pinned structs (`project()`) alongside callback/raw
      pointers, implement or derive `Recyclable` / `UniquePtr` / `RefPtr`
      lifecycle hooks, wrap zero-sized `OpaqueFacade` types, expose `&'static T`
      references to boot-initialized globals, or hold references (`&Thread`,
      `&Self`) across blocking, rescheduling, or VM-exit calls?
    * **Step 8 (8a structural soundness / 8b proof audit)**: Does the diff add,
      modify, or rely on `unsafe` blocks, functions, traits, inline `asm!`,
      `#[pin_data]` / `!Unpin` pinning guarantees, panic/halt handlers, or safe
      APIs in modules that uphold safety invariants?

### 1. Commit message (Tier 1)

Model: `"flash"`.

Delegate to a `flash` subagent to run a **read-only** audit of the commit
message against the formatting, content, and footer rules in
`<fuchsia_repo_root>/.agents/skills/fuchsia-commit-message-auditor/SKILL.md` and
read-only `commit_msg` linting (`fx lint --only=commit_msg` or
`./scripts/fuchsia-vendored-python scripts/shac/commit_msg_checker.py --strict`;
do **not** run that skill's mutating authoring steps such as `fx format-code`,
`fx lint --fix`, `git add`, or `git commit --amend`), plus these Zircon-specific
semantic criteria:

1.  Has an appropriate `[tag]` and subject description.
2.  States a clear high-level motivation ("why" we are making this change now)
    and explicitly frames what kind of change it is (e.g., 1:1 C++-to-Rust
    conversion, non-functional tech-debt cleanup, prerequisite refactoring, bug
    fix, or intentional behavioral change) rather than merely summarizing "what"
    the diff does line by line.
3.  Does not bundle unrelated subsystem edits or mix secondary
    refactorings/optimizations into a port or delicate concurrency/lock-free
    change beyond what the commit message motivates.
4.  If a `Bug:` footer is present, verifies the bug exists and is meaningful for
    this commit (absent `Bug:` is fine).
5.  If a `Test:` footer is present, verifies the referenced tests are relevant
    and up to date for the current commit (absent `Test:` is fine).
6.  If the CL introduces non-obvious architectural workarounds or helper types
    to guide compiler optimizations or code generation (e.g., `GuardSlot`
    outlining a dead re-initialization path so lock guard acquire/release inline
    cleanly), verifies they are briefly mentioned and motivated.

Treat a missing `[tag]`, placeholder text, purely mechanical "what" prose
without "why"/framing (criterion 2), or bundled out-of-scope edits (criterion 3)
as serious issues (tag bundled out-of-scope edits `[INVASIVE]`, other commit
message issues `[LOCAL]`); treat other wording preferences as minor `[LOCAL]`
recommendations.

### 2. Build and test (Tier 1)

Model: `"flash"` for execution; `"pro"` for complex failure diagnosis.

Skip if the user requested to skip building and testing ("skip build", "no
build/test"); otherwise run by default via a `flash` subagent:

1.  Determine target architectures: always `x86`, plus any architecture whose
    arch-specific directories or files are modified (common code merely used by
    an arch does not trigger it), plus any user-requested architectures.
2.  Identify tests related to the commit, ensure they are included in the build
    configuration (adding any missing test targets), and build.
3.  Run all related tests. If **any** file under `//zircon/kernel` is modified,
    run the full `core-tests` suite.
4.  When Step 2 builds and tests finish (unless Step 5 immediately reuses the
    live Bazel server), run `fx bazel shutdown` to release open file
    descriptors.

**Failure handling:**

* Any build or test failure is `[INVASIVE]`, rejects readiness for review, and
  trips Gate 1 in `gated` mode.
* If the build and tests pass (or fail on an obvious syntax/import typo), the
  `flash` subagent writes the Step 2 report artifact directly.
* For non-trivial build or test failures, return the exact compiler errors or
  failing test logs so the `pro` agent can diagnose root cause and recommend
  fixes before stopping at Gate 1.

### 3. C++ to Rust conversion (Tier 1: `3a`, Tier 2: `3b`)

Run only if Step 0 flagged a C++-to-Rust port; otherwise skip.

#### 3a. Automated `babeldiff` structural diff (Tier 1)

Model: `"flash"`.

Spawn a `flash` subagent (passing the Step 0 context and paired C++ and Rust
file paths) to read and run
`<fuchsia_repo_root>/zircon/skills/babeldiff/SKILL.md` against the commit and
write its raw summary to `<Artifact Directory
Path>/scratch/step3a_babeldiff.txt` (if `babeldiff` cannot be built or is
unavailable in the environment, note the omission and continue to Step 3b). Flag
widespread unported functions or major structural mismatches as `[INVASIVE]` for
Gate 1; pass the summary to Step 3b.

#### 3b. Manual C++ to Rust parity checklist (Tier 2)

Model: `"inherit"`.

Spawn a `Model: "inherit"` subagent (passing the Step 0 context, paired C++ and
Rust file paths, and Step 3a's `babeldiff` output) to evaluate the port against
[cpp_to_rust_checklist.md](references/cpp_to_rust_checklist.md) and
[ffi_and_api_hygiene.md](references/ffi_and_api_hygiene.md) (cross-checking
`<fuchsia_repo_root>/zircon/skills/cpp-to-rust-rubric/SKILL.md` as needed
without duplicating Step 4a findings), tag each finding `[INVASIVE]` or
`[LOCAL]`, and write its report artifact directly.

### 4. Fuchsia review (Tier 2: `4b`, Tier 3: `4a`)

Step 4 is split across two tiers so the fast Zircon-specific checklist (`4b`)
runs in Tier 2 alongside other structural checks, while the heavier multi-agent
upstream Fuchsia `/review` pipeline (`4a`) runs in Tier 3 only after Gate 2
passes (or in parallel in `exhaustive` mode).

#### 4b. Zircon kernel review checklist (Tier 2)

Model: `"inherit"`.

Spawn a dedicated `Model: "inherit"` subagent (passing the Step 0 context and
changed file list) to read and apply
[zircon_checklist.md](references/zircon_checklist.md) and, especially when Step
3 was skipped, [ffi_and_api_hygiene.md](references/ffi_and_api_hygiene.md). Tag
each finding `[INVASIVE]` or `[LOCAL]` and write the report directly to
`<Artifact Directory Path>/step4b_zircon_checklist.md` (`UserFacing: true`).
Step 4b does **not** re-run `.agents/skills/review/SKILL.md`.

#### 4a. Upstream Fuchsia review pipeline (Tier 3)

Model: `"inherit"`.

Run after Gate 2 passes (or unconditionally in `exhaustive` mode). Spawn a
dedicated `Model: "inherit"` subagent (passing `<fuchsia_repo_root>`, the owning
repository root, its VCS (`git` or `jj`), `--project` (`fuchsia` or
`vendor/google`), the resolved immutable commit hash, the commit message, and
the changed file list from Step 0) whose **sole job** is to execute the in-tree
Fuchsia review skill end-to-end with these `kernel-review` overrides:

* **Explicit skill and effort mode**:
    * Read and follow `<fuchsia_repo_root>/.agents/skills/review/SKILL.md`
      end-to-end (do **not** load any other top-level `review` skill outside
      this checkout or bypass it by cherry-picking domain skills manually).
    * Run in **`deep`** mode by default unless the user explicitly requested
      `standard` mode.
* **Pin worktree, script paths, and commit hash**:
    * Invoke both helper scripts under
      `<fuchsia_repo_root>/.agents/skills/review/scripts/` so multi-worktree
      sessions never run a stale script or read configs from another checkout:
      run `resolve_skills.py` with explicit `--repo_root=<fuchsia_repo_root>`
      and `--project`, and run `render_report.py` with explicit
      `--workspace=<fuchsia_repo_root>`.
    * Pass the owning repository root, its VCS (`git` or `jj`), and the resolved
      immutable commit hash (not a symbolic ref) to every nested subagent so all
      VCS commands and finding `revision` fields target the exact worktree and
      commit.
* **Mandatory multi-agent execution**:
    * Whenever `define_subagent` and `invoke_subagent` are available in your
      toolset, follow the multi-agent execution path in the selected mode skill.
      Do **not** take its sequential single-agent fallback to save latency,
      reduce turns, or because the diff appears small; use that fallback only
      when subagent tools are absent.
* **Output handoff contract**:
    * Complete Step 5 of `.agents/skills/review/SKILL.md` using
      `<fuchsia_repo_root>/.agents/skills/review/scripts/render_report.py` with
      `--workspace=<fuchsia_repo_root>` (fixing any JSON validation errors until
      it exits 0).
    * Instead of printing the Markdown to a user and stopping:
        1.  Write the rendered Markdown verbatim to `<Artifact Directory
            Path>/step4a_fuchsia_review.md` (`UserFacing: true`).
        2.  Copy the validated `review.json` to `<Artifact Directory
            Path>/scratch/step4a_review.json`.
        3.  Return to the parent via `send_message`: the decision, blocking and
            suggestion counts, Round-1 `agent_skills` invoked, challenger stats
            (`challenger_kept` / `challenger_total`, when Round 2 ran), both
            output paths (`step4a_fuchsia_review.md` and
            `scratch/step4a_review.json`), and a concise summary of surviving
            findings with file/line anchors.
* **Parent compliance check**: When Step 4a finishes, verify that
  `scratch/step4a_review.json` was validated by `render_report.py` and that
  nested Round-1 reviewers actually ran (whenever `retained_files` was
  non-empty). If Step 4a fell back to a single-agent self-review despite
  subagent tools being available, note the degraded coverage explicitly (or
  re-dispatch Step 4a).

### 5. Performance and code generation (Tier 4 / Post-Gate 3)

Model: `"flash"` for Phase A disassembly collection; `"inherit"` for Phase B
analysis.

Skip when the requested level is `none` (default), or in `gated` mode when Gate
1, Gate 2, or Gate 3 tripped (any source edit invalidates disassembly). When
`brief` or `thorough` is requested and Gate 3 passes (or in `exhaustive` mode
after Step 2 completes), follow
[performance_codegen.md](references/performance_codegen.md):

1.  **Phase A (Disassembly collection, `Model: "flash"`)**: Build/locate the
    minimal affected binary (kernel-only target for `//zircon/kernel`), extract
    `llvm-objdump --disassemble-symbols=<sym>` into `<Artifact Directory
    Path>/scratch/`, and run `fx bazel shutdown` when all builds finish. Only
    perform a temporary `HEAD~1` baseline checkout when Step 0 confirmed a clean
    working tree and no sibling subagent is reading the tree; immediately
    restore the saved branch name (or Step 0 commit hash if detached).
2.  **Phase B (Assembly and stack analysis, `Model: "inherit"`)**: Analyze the
    scratch disassembly files and source diff against the Phase B checks in
    [performance_codegen.md](references/performance_codegen.md) and write the
    report artifact.

### 6. Concurrency (Tier 2)

Model: `"inherit"`.

Run only if Step 0 flagged concurrency, locking, atomics, `UnsafeCell`, or
cross-CPU shared state; otherwise skip. Spawn a `Model: "inherit"` subagent to
read and evaluate the commit against
[concurrency_and_provenance.md](references/concurrency_and_provenance.md#concurrency-review),
tag each finding `[INVASIVE]` or `[LOCAL]`, and write its report artifact
directly.

### 7. Provenance (Tier 2)

Model: `"inherit"`.

Run only if Step 0 flagged raw/tagged pointers, allocators, pinned projections
with callbacks, `Recyclable`/`UniquePtr`/`RefPtr` hooks, zero-sized
`OpaqueFacade`, `&'static T` boot globals, or references across
blocking/rescheduling/VM-exit calls; otherwise skip. Spawn a `Model: "inherit"`
subagent to read and evaluate the commit against
[concurrency_and_provenance.md](references/concurrency_and_provenance.md#provenance-review),
tag each finding `[INVASIVE]` or `[LOCAL]`, and write its report artifact
directly.

### 8. Unsafe Rust (Tier 2: `8a`, Tier 3: `8b`)

Run only if Step 0 flagged `unsafe` code or safety invariants; otherwise skip.

#### 8a. Zircon structural unsafe soundness (Tier 2)

Model: `"inherit"`.

Spawn a `Model: "inherit"` subagent to evaluate
[unsafe_rust_checklist.md](references/unsafe_rust_checklist.md) and
[ffi_and_api_hygiene.md](references/ffi_and_api_hygiene.md#pinning-fidelity-and-soundness),
focusing on safe-API loopholes, unchecked preconditions, IRQ re-entrancy, inline
`asm!` options, pinning soundness, and FFI callback contracts. Tag each finding
`[INVASIVE]` or `[LOCAL]` and write the report directly to `<Artifact Directory
Path>/step8a_unsafe_soundness.md` (`UserFacing: true`).

#### 8b. Proof-grade `unsafe-rust-review` audit (Tier 3)

Model: `"inherit"`.

Run after Gate 2 passes (or unconditionally in `exhaustive` mode). Spawn a
`Model: "inherit"` subagent (passing Step 8a's summary so findings are not
duplicated) to load and follow the local `unsafe-rust-review` skill (reading its
local `SKILL.md` path from `<skills>` or locating it via `skill_search`; never
fetch skill instructions from the web at runtime; external users can install it
locally from https://github.com/google/rust-skills), auditing every `# Safety`
contract and `// SAFETY:` proof obligation, and write the report directly to
`<Artifact Directory Path>/step8b_unsafe_proofs.md` (`UserFacing: true`).

### 9. Code formatting (Tier 1)

Model: `"flash"`.

Delegate to a `flash` subagent to read and evaluate the commit against
[formatting_and_lint.md](references/formatting_and_lint.md). Run read-only `fx
lint --files=<file1>,<file2>,...` (or per-file `fx format-code --emit <file>`
diffed against disk) whenever any sibling step (Steps 1, 2, or 3a) is running
concurrently or Step 0 reported a dirty working tree; only when Step 0 confirmed
a clean working tree and no sibling step is running concurrently (for example,
during sequential single-agent execution) may Step 9 run mutating `fx
format-code --files=<file1>,<file2>,...` from the owning repository root
(immediately reverting any temporary formatting changes afterward). Tag findings
`[LOCAL]` and write the Step 9 report artifact directly.

## Report

Examine all completed step report artifacts (including the structured findings
in `<Artifact Directory Path>/scratch/step4a_review.json` alongside
`step4a_fuchsia_review.md` and `step4b_zircon_checklist.md` when Tier 3 ran),
deduplicate overlapping findings across steps (for example between Step 3b, Step
4a, Step 4b, Step 8a, and Step 8b, preserving `[INVASIVE]`/`[LOCAL]` and
`[Pre-existing]` tags plus concrete file/line anchors), and emit:

1.  **Machine-readable gate summary**: Write `<Artifact Directory
    Path>/scratch/kernel_review_gate.json` with:

    ```json
    {
      "verdict": "READY | NEEDS_FIXES_SHORT_CIRCUITED | NEEDS_FIXES_FULL",
      "mode": "gated | exhaustive",
      "stopped_after_tier": 1,
      "steps_run": ["0", "1", "2", "3a", "9"],
      "steps_skipped_short_circuit": ["3b", "4b", "6", "7", "8a", "4a", "8b", "5"],
      "steps_skipped_na": [],
      "invasive_count": 1,
      "local_count": 2
    }
    ```

    (Use `"stopped_after_tier": "complete"` when no gate short-circuited.)

2.  **Concise user-facing summary**: Lead with a compact status header showing
    `Verdict`, `Mode`, `Stopped after`, `Steps run`, and any `Steps skipped
    (short-circuited)` so a human or orchestrator knows immediately whether a
    follow-up full review pass is still required after fixes, followed by the
    deduplicated `[INVASIVE]` and `[LOCAL]` actionable findings with file/line
    anchors and an overall ready/not-ready recommendation.
