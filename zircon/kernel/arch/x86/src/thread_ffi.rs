// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Declaration of `x86_64_context_switch`, defined in `arch/x86/asm.S`.

unsafe extern "C" {
    /// Performs the low-level x86-64 callee-saved register and stack pointer switch
    /// (`x86_64_context_switch` in `asm.S`).
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - CPL is 0, `%gs.base` is initialized to the calling CPU's `x86_percpu`, and interrupts are
    ///   disabled on the current CPU.
    /// - `oldsp` (and `old_unsafe_sp` when safe-stack is enabled) points to writable `usize`
    ///   storage in the outgoing thread's `ArchThread` (disjoint from `new_thread`).
    /// - `newsp` (and `new_unsafe_sp` when safe-stack is enabled) is a valid kernel stack pointer
    ///   pointing to an `X86ContextSwitchFrame` on `new_thread`'s inactive kernel stack.
    /// - `new_thread` is the exposed-provenance address of a properly aligned, live (not freed),
    ///   valid `Thread` that remains live and valid for as long as it remains installed in
    ///   `%gs:[PERCPU_CURRENT_THREAD_OFFSET]`.
    #[cfg(sanitize = "safestack")]
    pub(super) fn x86_64_context_switch(
        oldsp: *mut usize,
        newsp: usize,
        new_thread: usize,
        old_unsafe_sp: *mut usize,
        new_unsafe_sp: usize,
    );

    /// Performs the low-level x86-64 callee-saved register and stack pointer switch
    /// (`x86_64_context_switch` in `asm.S`).
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    /// - CPL is 0, `%gs.base` is initialized to the calling CPU's `x86_percpu`, and interrupts are
    ///   disabled on the current CPU.
    /// - `oldsp` points to writable `usize` storage in the outgoing thread's `ArchThread` (disjoint
    ///   from `new_thread`).
    /// - `newsp` is a valid kernel stack pointer pointing to an `X86ContextSwitchFrame` on
    ///   `new_thread`'s inactive kernel stack.
    /// - `new_thread` is the exposed-provenance address of a properly aligned, live (not freed),
    ///   valid `Thread` that remains live and valid for as long as it remains installed in
    ///   `%gs:[PERCPU_CURRENT_THREAD_OFFSET]`.
    #[cfg(not(sanitize = "safestack"))]
    pub(super) fn x86_64_context_switch(oldsp: *mut usize, newsp: usize, new_thread: usize);
}
