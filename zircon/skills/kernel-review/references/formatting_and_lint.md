# Code formatting and static hygiene

Step 8 (Tier 1) checklist.

## Formatting and line-width checks

*   Check formatting from the **owning Git repository root** (e.g.,
    `<fuchsia_repo_root>` or `<fuchsia_repo_root>/vendor/google`) against the
    commit's modified files:
    *   If any sibling step is running concurrently (the normal Tier 1 case with
        Steps 1, 2, or 3a) or the working tree was dirty in Step 0, do **not**
        run mutating `fx format-code` or multi-file `--emit` (`shac fmt --emit`
        only accepts a single file and prints full formatted contents to stdout
        rather than a diff). Instead, run read-only `fx lint
        --files=<file1>,<file2>,...` (which runs all registered `formatter =
        True` SHAC checks without modifying files on disk), or invoke `fx
        format-code --emit <file>` one file at a time and diff stdout against
        disk.
    *   Only if Step 0 confirmed a clean working tree **and** no sibling step is
        running concurrently (for example, during sequential single-agent
        execution) may you run `fx format-code --files=<file1>,<file2>,...` (or
        `fx format-code` when on a tracked branch), capture any diff produced,
        and immediately revert working-tree modifications so the checkout
        remains clean.
*   For any `.rs`, `.cc`, and `.h` files in the commit, explicitly check all
    added lines to make sure they are `<= 100` characters in width, including
    comments (`//`, `///`, `//!`), code/strings inside macro invocations
    (`dprintf!`, `kprintln!`, `assert!`, etc.), and Rust function signature
    lines at 101+ columns where `rustfmt` wraps the opening `{` onto its own
    line without wrapping the signature itself (suggest a `where` clause).
*   Watch for `rustfmt` macro issues:
    *   If `rustfmt` struggles with multi-line attributes in Rust macros (such
        as `#[doc = concat!(...)]`), suggest restructuring them onto single
        lines for idempotent formatting.
    *   If `rustfmt` reformats macro invocations (such as `cfg_select!`) in a
        way that strips inner `// SAFETY:` comments, require adding
        `#[rustfmt::skip]` to the enclosing function or moving the comments
        outside the macro to preserve safety documentation.

## Rust doc comments

*   Where doc comments can go in Rust (above functions, structs, members,
    private types/constants with explanatory comments, etc.), check whether a
    `//` comment is a mistake that should be a doc comment (`///`).
*   In both `///` and module-level `//!` doc comments, verify that a blank `///`
    or `//!` line separates any numbered or bulleted list (`- `, `* `, `1. `)
    from **both** a preceding introductory line and a subsequent paragraph so
    `rustdoc` does not collapse list items into a single paragraph.

## Confusing characters and spelling

Scan added identifiers (register/constant/type names), comments, docstrings,
strings, and the commit message for:

*   **Non-ASCII Unicode punctuation**: em-dashes (`U+2014`), en-dashes
    (`U+2013`), curly smart quotes/apostrophes (`U+2018`, `U+2019`, `U+201C`,
    `U+201D`), and non-breaking spaces (`U+00A0`), all flagged by Gerrit's
    `confusing_characters` check.
*   **Typos and spelling**: repeated consecutive words (`"the the"`), British
    `-ise`/`-isation` spellings (`"initialised"` -> `"initialized"`),
    transposed-letter typos (e.g., `"TRASNIENTCFG"` instead of `"TRANSIENTCFG"`,
    `"readablity"` instead of `"readability"`), and common Gerrit Spellchecker
    warnings (e.g., `"re-use"` instead of `"reuse"`, `"defered"` instead of
    `"deferred"`).

## C++, Rust, and BUILD.gn static hygiene

Check added or modified C++, Rust, and `BUILD.gn` files for common `clang-tidy`,
header, and build hygiene warnings:

*   `TODO:` markers missing a bug link or owner (see the canonical
    `TODO(https://fxbug.dev/...):` rule in
    [ffi_and_api_hygiene.md](ffi_and_api_hygiene.md#api-complexity-and-comment-hygiene)).
*   Single-macro `#if defined(FOO)` / `#if !defined(FOO)` guards instead of
    concise `#ifdef FOO` / `#ifndef FOO` with matching `#endif // FOO` comments
    (`readability-use-concise-preprocessor-directives`).
*   Mismatched parameter names between `.h`/forward declarations and `.cc`
    definitions (`readability-inconsistent-declaration-parameter-name`).
*   Missing direct `#include`s in `.h` / `*_layout.h` headers
    (Include-What-You-Use).
*   Signed integer operands in bitwise expressions (`bugprone-signed-bitwise`,
    e.g., use unsigned `14u` literals).
*   Cisms in `.cc` translation units (`#include <stdbool.h>`, `(void)` parameter
    lists).
*   C++ methods modified to call `const` FFI functions that can now be marked
    `const` (`readability-make-member-function-const`).
*   Unused `import("*.gni")` lines in modified `BUILD.gn` files, and missing
    `visibility = [ ":*" ]` on internal `*-bindings` GN targets.
*   Stale `LINT.IfChange` / `LINT.ThenChange` pairs: when a guarded block
    changes, update every `LINT.ThenChange` target in the same CL, including
    mirrored comments that restate the guarded values. Only omit an update and
    use a column-0 `NO_IFTTT=<reason>` line in the commit message with a
    human-confirmed reason; otherwise update the target (agents must not add
    `NO_IFTTT` unilaterally to silence lint).
