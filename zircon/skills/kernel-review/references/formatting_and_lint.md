# Code formatting and static hygiene

Step 8 (Tier 1) strictly read-only checklist.

## Formatting and line-width checks

*   From the owning Git repository root (per `//AGENTS.md`), check formatting
    without modifying files on disk: run `fx lint --files=<file1>,<file2>,...`
    (which invokes `shac check`, including all registered `formatter = True`
    checks), or invoke `fx format-code --emit <file>` one file at a time and
    diff stdout against disk (`shac fmt --emit` accepts only one file and prints
    full formatted contents rather than a diff). Never run mutating
    `fx format-code` in Step 8.
*   For any `.rs`, `.cc`, and `.h` files in the commit, verify all added lines
    are `<= 100` characters, including comments (`//`, `///`, `//!`),
    code/strings inside macro invocations (`dprintf!`, `kprintln!`, `assert!`,
    etc.), and Rust function signature lines at 101+ columns where `rustfmt`
    wraps only the opening `{` (suggest a `where` clause).
*   Watch for `rustfmt` macro issues:
    *   If `rustfmt` struggles with multi-line attributes in Rust macros (such
        as `#[doc = concat!(...)]`), suggest restructuring them onto single
        lines for idempotent formatting.
    *   If `rustfmt` reformats macro invocations (such as `cfg_select!`) in a
        way that strips inner `// SAFETY:` comments, require `#[rustfmt::skip]`
        on the enclosing function or moving the comments outside the macro.

## Rust doc comments

*   Where doc comments can go in Rust (above functions, structs, members,
    private types/constants with explanatory comments, etc.), check whether a
    `//` comment should be a doc comment (`///`).
*   In both `///` and `//!` doc comments, verify a blank `///` or `//!` line
    separates any numbered or bulleted list (`- `, `* `, `1. `) from **both** a
    preceding introductory line and a subsequent paragraph so `rustdoc` does not
    collapse list items into a single paragraph.

## Confusing characters and spelling

*   **Non-ASCII Unicode punctuation**: `fx lint` (`confusing_characters`)
    already flags `U+2013`, `U+2014`, `U+201C`, and `U+201D` on affected files.
    Manually scan added lines for curly single quotes/apostrophes (`U+2018`,
    `U+2019`) and non-breaking spaces (`U+00A0`), and scan the commit message
    for all of them.
*   **Typos and spelling**: Scan added identifiers, comments, docstrings,
    strings, and the commit message for repeated consecutive words
    (`"the the"`), British `-ise`/`-isation` spellings, transposed-letter typos,
    and common spelling nits flagged by Gerrit Spellchecker.

## C++, Rust, and BUILD.gn static hygiene

*   **`TODO` format**: Require a `TODO(https://fxbug.dev/...):` prefix (with a
    bug URL or owner to satisfy `clang-tidy`'s `google-readability-todo` check)
    on all `TODO` markers, including mid-line markers such as `// FOO TODO:` and
    comments noting temporary FFI exports, shims, manual struct mirrors, or
    trait impls removable once remaining C++ callers are ported.
*   **`clang-tidy` checks** (run via `fx lint` when `compile_commands.json`
    exists in `fuchsia_build_dir` and `<= 100` C/C++ files are affected; scan
    manually if it did not run or skipped files):
    *   Single-macro `#if defined(FOO)` / `#if !defined(FOO)` guards instead of
        `#ifdef FOO` / `#ifndef FOO` with matching `#endif // FOO` comments
        (`readability-use-concise-preprocessor-directives`).
    *   Mismatched parameter names between `.h`/forward declarations and `.cc`
        definitions (`readability-inconsistent-declaration-parameter-name`).
    *   Signed integer operands in bitwise expressions (`bugprone-signed-bitwise`,
        e.g., use unsigned `14u` literals).
    *   Outside `zircon/kernel/` only (`zircon/kernel/.clang-tidy` disables this
        check): C++ methods modified to call `const` FFI functions that can now
        be marked `const` (`readability-make-member-function-const`).
*   Missing direct `#include`s in `.h` / `*_layout.h` headers
    (Include-What-You-Use).
*   Cisms in `.cc` translation units (`#include <stdbool.h>`, `(void)` parameter
    lists).
*   Unused `import("*.gni")` lines in modified `BUILD.gn` files, and missing
    `visibility = [ ":*" ]` on internal `*-bindings` GN targets.
*   Stale `LINT.IfChange` / `LINT.ThenChange` pairs: when a guarded block
    changes, update every `LINT.ThenChange` target in the same CL, including
    mirrored comments that restate the guarded values. Only omit an update and
    use a column-0 `NO_IFTTT=<reason>` line in the commit message with a
    human-confirmed reason (agents must not add `NO_IFTTT` unilaterally to
    silence lint).
