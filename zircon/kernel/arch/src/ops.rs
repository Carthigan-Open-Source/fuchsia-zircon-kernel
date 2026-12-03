// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crate::kernel::mp::MpUnplugEvent;
use crate::kernel::types::VAddr;

/// VM feature bit indicating that execute-only memory (XOM) mappings are supported.
pub use zx_types::ZX_VM_FEATURE_CAN_MAP_XOM;

// SAFETY: `arch_zero_page` matches the x86 assembly definition in `arch/x86/asm.S` with C ABI
// signature `void(void*)`.
#[cfg(target_arch = "x86_64")]
unsafe extern "C" {
    fn arch_zero_page(va: *mut core::ffi::c_void);
}

#[cfg(target_arch = "aarch64")]
use super::arm64::arch_zero_page;
#[cfg(target_arch = "riscv64")]
use super::riscv64::mmu::arch_zero_page;

/// Arch optimized version of a page zero routine against a page aligned buffer.
///
/// # Safety
///
/// - `va` must be `page::SIZE`-aligned and must not wrap around `usize` when adding `page::SIZE`.
/// - `[va, va + page::SIZE)` must refer to a live, writable, Normal Cacheable page of `page::SIZE`
///   bytes with no aliasing or concurrent accesses for the duration of the call, and `va.0` must
///   have valid exposed write provenance for that range.
/// - Early architectural cache feature initialization must have completed (on `aarch64`,
///   `arm64_feature_init` must have initialized `ARM64_CACHE_FEATURES.zva_size` to a non-zero
///   power-of-two cache block size `<= page::SIZE`; on `riscv64`, `riscv64_feature_early_init`
///   must have initialized Zicboz feature state).
pub unsafe fn zero_page(va: VAddr) {
    // SAFETY: Caller guarantees `va` is `page::SIZE`-aligned, does not wrap over `page::SIZE`,
    // has valid exposed write provenance for a live, writable, Normal Cacheable `page::SIZE` page
    // with no aliasing or concurrent accesses, and that early architectural cache feature init
    // (including `ARM64_CACHE_FEATURES.zva_size` on `aarch64` and Zicboz state on `riscv64`) has
    // completed.
    unsafe {
        arch_zero_page(core::ptr::with_exposed_provenance_mut(va.0));
    }
}

/// Returns the architectural CPU feature flags (`ZX_ARM64_FEATURE_*` / `ZX_X86_64_FEATURE_*` /
/// `ZX_RISCV64_FEATURE_*`).
#[inline(always)]
pub fn cpu_features() -> u32 {
    super::arch_cpu_features()
}

/// Returns the architectural SVE CPU feature flags (`ZX_ARM64_FEATURE_ISA_SVE*`, or 0 on
/// non-ARM64).
#[inline(always)]
pub fn cpu_sve_features() -> u32 {
    super::arch_cpu_sve_features()
}

/// Returns the number of hardware breakpoint registers available on the system.
#[inline(always)]
pub fn get_hw_breakpoint_count() -> u8 {
    #[cfg(target_arch = "x86_64")]
    {
        super::x86::debugger::get_hw_breakpoint_count()
    }
    #[cfg(target_arch = "aarch64")]
    {
        super::arm64::arm64_hw_breakpoint_count()
    }
    #[cfg(target_arch = "riscv64")]
    {
        super::riscv64::debugger::arch_get_hw_breakpoint_count()
    }
}

/// Returns the number of hardware watchpoint registers available on the system.
#[inline(always)]
pub fn get_hw_watchpoint_count() -> u8 {
    #[cfg(target_arch = "x86_64")]
    {
        super::x86::debugger::get_hw_watchpoint_count()
    }
    #[cfg(target_arch = "aarch64")]
    {
        super::arm64::arm64_hw_watchpoint_count()
    }
    #[cfg(target_arch = "riscv64")]
    {
        super::riscv64::debugger::arch_get_hw_watchpoint_count()
    }
}

/// Returns the architectural address tagging feature flags (`ZX_ARM64_FEATURE_ADDRESS_TAGGING_*`).
#[inline(always)]
pub fn address_tagging_features() -> u32 {
    #[cfg(target_arch = "x86_64")]
    {
        super::x86::mmu::arch_address_tagging_features()
    }
    #[cfg(target_arch = "aarch64")]
    {
        super::arm64::arch_address_tagging_features()
    }
    #[cfg(target_arch = "riscv64")]
    {
        super::riscv64::mmu::arch_address_tagging_features()
    }
}

/// Returns the architectural data cache line size in bytes.
#[inline(always)]
pub fn dcache_line_size() -> u32 {
    super::arch_dcache_line_size()
}

/// Returns the architectural instruction cache line size in bytes.
#[inline(always)]
pub fn icache_line_size() -> u32 {
    super::arch_icache_line_size()
}

/// Cleans the data cache for `[start, start + len)`.
///
/// `len == 0` is a no-op.
///
/// # Safety
///
/// - Architectural CPU and cache feature initialization must have completed before calling this
///   function.
/// - If `len != 0`, the outward range aligned to the architectural data cache line size covering
///   `[start, start + len)` must not wrap around `usize` and must remain a valid mapped kernel
///   address range for the duration of the call.
#[inline(always)]
pub unsafe fn clean_cache_range(start: *const u8, len: usize) {
    if len == 0 {
        return;
    }
    let addr = start.expose_provenance();
    #[cfg(target_arch = "x86_64")]
    // SAFETY: Caller guarantees early feature init completed and the cache-line-aligned range
    // covering `[start, start + len)` does not wrap and remains mapped in kernel memory.
    unsafe {
        super::x86::cache::arch_clean_cache_range(addr, len);
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: Caller guarantees early feature init completed and the cache-line-aligned range
    // covering `[start, start + len)` does not wrap and remains mapped in kernel memory.
    unsafe {
        super::arm64::cache::clean_dcache_range(addr, len);
    }
    #[cfg(target_arch = "riscv64")]
    // SAFETY: Caller guarantees early feature init completed and the cache-line-aligned range
    // covering `[start, start + len)` does not wrap and remains mapped in kernel memory.
    unsafe {
        super::riscv64::cache::arch_clean_cache_range(addr, len);
    }
}

/// Cleans and invalidates the data cache for `[start, start + len)`.
///
/// `len == 0` is a no-op.
///
/// # Safety
///
/// - Architectural CPU and cache feature initialization must have completed before calling this
///   function.
/// - If `len != 0`, the outward range aligned to the architectural data cache line size covering
///   `[start, start + len)` must not wrap around `usize` and must remain a valid mapped kernel
///   address range for the duration of the call.
#[inline(always)]
pub unsafe fn clean_invalidate_cache_range(start: *const u8, len: usize) {
    if len == 0 {
        return;
    }
    let addr = start.expose_provenance();
    #[cfg(target_arch = "x86_64")]
    // SAFETY: Caller guarantees early feature init completed and the cache-line-aligned range
    // covering `[start, start + len)` does not wrap and remains mapped in kernel memory.
    unsafe {
        super::x86::cache::arch_clean_invalidate_cache_range(addr, len);
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: Caller guarantees early feature init completed, `len != 0`, and the
    // cache-line-aligned range covering `[start, start + len)` does not wrap and remains mapped
    // in kernel memory.
    unsafe {
        super::arm64::cache::arch_clean_invalidate_cache_range(addr, len);
    }
    #[cfg(target_arch = "riscv64")]
    // SAFETY: Caller guarantees early feature init completed and the cache-line-aligned range
    // covering `[start, start + len)` does not wrap and remains mapped in kernel memory.
    unsafe {
        super::riscv64::cache::arch_clean_invalidate_cache_range(addr, len);
    }
}

/// Invalidates the data cache for `[start, start + len)`.
///
/// `len == 0` is a no-op.
///
/// # Safety
///
/// - Architectural CPU and cache feature initialization must have completed before calling this
///   function.
/// - If `len != 0`, the outward range aligned to the architectural cache writeback granule (on
///   arm64, `CTR_EL0.CWG`, up to 2 KiB and at least the data cache line size) covering
///   `[start, start + len)` must not wrap around `usize` and must remain a valid mapped kernel
///   address range for the duration of the call.
/// - Invalidating cache lines may discard dirty data across that outward writeback granule; no
///   concurrent or uncleaned CPU writes may share any cache line in that range.
#[inline(always)]
pub unsafe fn invalidate_cache_range(start: *const u8, len: usize) {
    if len == 0 {
        return;
    }
    let addr = start.expose_provenance();
    #[cfg(target_arch = "x86_64")]
    super::x86::cache::arch_invalidate_cache_range(addr, len);
    #[cfg(target_arch = "aarch64")]
    // SAFETY: Caller guarantees early feature init completed and the outward writeback granule
    // covering `[start, start + len)` does not wrap, remains mapped in kernel memory, and has no
    // concurrent or uncleaned writes to preserve.
    unsafe {
        super::arm64::cache::invalidate_dcache_range(addr, len);
    }
    #[cfg(target_arch = "riscv64")]
    // SAFETY: Caller guarantees early feature init completed and the outward writeback granule
    // (which is at least the data cache line / CBOM block size) covering `[start, start + len)`
    // does not wrap, remains mapped in kernel memory, and has no concurrent or uncleaned writes
    // to preserve.
    unsafe {
        super::riscv64::cache::arch_invalidate_cache_range(addr, len);
    }
}

/// Synchronizes the instruction and data caches for `[start, start + len)`.
///
/// # Safety
///
/// - Architectural CPU and cache feature initialization must have completed before calling this
///   function.
/// - If `len != 0`, the outward range aligned to the architectural cache line size covering
///   `[start, start + len)` must not wrap around `usize` and must remain a valid mapped virtual
///   address range in the current address space for the duration of the call.
#[inline(always)]
pub unsafe fn sync_cache_range(start: usize, len: usize) {
    #[cfg(target_arch = "x86_64")]
    {
        super::x86::cache::arch_sync_cache_range(start, len);
    }
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: The caller guarantees `[start, start + len)` is a valid mapped range.
        unsafe { super::arm64::cache::arch_sync_cache_range(start, len) };
    }
    #[cfg(target_arch = "riscv64")]
    {
        // SAFETY: Caller guarantees early feature init completed and the cache-line-aligned range
        // covering `[start, start + len)` does not wrap and remains mapped in the current address
        // space.
        unsafe { super::riscv64::cache::arch_sync_cache_range(start, len) };
    }
}

/// Returns the architecture-specific VM feature flags (`ZX_VM_FEATURE_*`).
#[inline(always)]
pub const fn arch_vm_features() -> u32 {
    super::arch_vm_features()
}

/// Returns the number of spinlocks currently held on the calling CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn num_spinlocks_held() -> u32 {
    #[cfg(target_arch = "x86_64")]
    {
        super::x86::mp::num_spinlocks_held()
    }
    #[cfg(target_arch = "aarch64")]
    {
        super::arm64::mp::num_spinlocks_held()
    }
    #[cfg(target_arch = "riscv64")]
    {
        super::riscv64::mp::num_spinlocks_held()
    }
}

/// Enters the architecture-specific processor idle state.
///
/// When called from `IdlePowerThread::run`, the rules are:
/// 1. Preemption *must* be disabled.
/// 2. Interrupts *must* be disabled.
/// 3. Preemption will *not* be re-enabled at any point during [`enter_idle_state`].
/// 4. Interrupts *may* be re-enabled as needed by the architecture-specific implementation, but
///    this is not guaranteed to happen. If they are re-enabled, they will be disabled again before
///    the function returns.
/// 5. If an implementation needs to re-enable interrupts during its sequence, it will *always* do
///    so just before falling into the instruction which waits for the interrupt intended to kick
///    the system out of idle. IOW - if the final entry into the idle-but-waiting-for-irq state
///    requires that interrupts be re-enabled, the operation can be considered to be "atomic" from
///    the caller's perspective. The wakeup interrupt will not be missed because of a race.
///
/// For callers, the primary takeaway from these rules is that users *must* disable IRQs, but *must
/// not* rely on interrupts being disabled for the entire time to preserve any of their invariants.
///
/// # Safety
///
/// Must be called on the calling CPU's idle/power thread with both interrupts and preemption
/// disabled on the calling CPU.
#[inline(always)]
pub unsafe fn enter_idle_state() {
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: Caller upholds the idle-thread, interrupt-disabled, and preempt-disabled
        // invariants.
        unsafe { super::x86::arch_enter_idle_state() }
    }
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: Caller upholds the idle-thread, interrupt-disabled, and preempt-disabled
        // invariants.
        unsafe { super::arm64::arch_enter_idle_state() }
    }
    #[cfg(target_arch = "riscv64")]
    {
        // SAFETY: Caller upholds the idle-thread, interrupt-disabled, and preempt-disabled
        // invariants.
        unsafe { super::riscv64::arch_enter_idle_state() }
    }
}

/// Flushes architectural state on the calling CPU and halts it, signaling `flush_done`.
///
/// # Safety
///
/// Must be called in kernel mode (CPL 0 on x86_64) on the unplugging CPU's idle/power thread with
/// interrupts disabled, an initialized current `Thread`, no spinlocks or active
/// `ChainLockTransaction` held, and `flush_done` satisfying [`MpUnplugEvent::signal_raw`]'s safety
/// contract (non-null, properly aligned, pointing to a live, initialized, pinned [`MpUnplugEvent`]
/// with no `&mut` aliases that remains live until the spinlock unlock store inside
/// [`MpUnplugEvent::signal_raw`] is published).
#[inline(always)]
pub unsafe fn flush_state_and_halt(flush_done: *const MpUnplugEvent) -> ! {
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: Caller upholds the kernel-mode/CPL-0, unplugging idle/power thread,
        // interrupt-disabled, initialized current `Thread`, lock/transaction-free, and
        // `MpUnplugEvent::signal_raw` safety contracts.
        unsafe { super::x86::mp::flush_state_and_halt(flush_done) }
    }
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: Caller upholds the kernel-mode, unplugging idle/power thread,
        // interrupt-disabled, initialized current `Thread`, lock/transaction-free, and
        // `MpUnplugEvent::signal_raw` safety contracts.
        unsafe { super::arm64::arch_flush_state_and_halt(flush_done) }
    }
    #[cfg(target_arch = "riscv64")]
    {
        // SAFETY: Caller upholds the kernel-mode, unplugging idle/power thread,
        // interrupt-disabled, initialized current `Thread`, lock/transaction-free, and
        // `MpUnplugEvent::signal_raw` safety contracts.
        unsafe { super::riscv64::arch_flush_state_and_halt(flush_done) }
    }
}

/// Initializes the architectural state of `thread` so that its first context switch enters
/// `entry_point` at the top of its stack (`arch_thread_initialize`).
///
/// # Safety
///
/// The caller must ensure that:
/// - Early CPU 0 architectural initialization (including `x86::registers::extended_register_init`
///   on x86-64) has completed.
/// - `thread` points to a live (not freed), valid [`Thread`](crate::kernel::thread::Thread) that is
///   not currently running, and to which the caller has exclusive access (holding the thread's
///   lock, or owning the unpublished thread while constructing it).
/// - `thread` has an initialized `KernelStack` whose top (`get_stack_top(thread)`) is 16-byte
///   aligned with sufficient writable space below `stack_top` for the initial context-switch frame
///   (at least 64 bytes on x86-64, plus a 16-byte-aligned `unsafe_sp` when safe-stack is enabled
///   and an initialized shadow-call stack where applicable), and `entry_point` is a valid thread
///   trampoline that never returns.
#[inline(always)]
pub unsafe fn thread_initialize(thread: *mut crate::kernel::thread::Thread, entry_point: usize) {
    // SAFETY: Caller guarantees early CPU 0 architectural initialization has completed, `thread` is
    // a live, non-running `Thread` with exclusive access and an initialized, aligned kernel stack,
    // and `entry_point` is a valid non-returning trampoline.
    unsafe { super::arch_thread_initialize(thread.cast(), entry_point) }
}

/// Moves the calling CPU from its early-boot fake thread state to `thread`, the first real
/// [`Thread`](crate::kernel::thread::Thread) on the calling CPU (`arch_thread_construct_first`).
///
/// # Safety
///
/// The caller must ensure that:
///
/// - Interrupts are disabled on the calling CPU (`ints_disabled()`).
/// - On x86-64, `%gs.base` is initialized to the calling CPU's `x86_percpu`; on ARM64 and RISC-V,
///   the thread pointer still points to the early-boot fake `arch_thread` (or `thread` itself on
///   RISC-V secondary CPUs).
/// - `thread` is non-null, properly aligned to `align_of::<Thread>()`, and points to a live, newly
///   constructed [`Thread`](crate::kernel::thread::Thread) dedicated to the calling CPU (not
///   concurrently running on another CPU) that remains live for as long as it stays installed as
///   the current thread.
/// - On ARM64 and RISC-V (whenever `tpidr_el1`/`tp` is updated, i.e., not already pointing to
///   `thread` on RISC-V secondary CPUs), no call to [`super::get_current_thread`] or
///   [`crate::kernel::thread::current_get`] executes in the same post-inlining function as this
///   call (before or after), because those reads use `options(pure, nomem)` and require
///   `tpidr_el1`/`tp` to be invariant across their enclosing function (callers must isolate any
///   post-install continuation behind an `#[inline(never)]` boundary).
#[inline(always)]
pub unsafe fn thread_construct_first(thread: *mut crate::kernel::thread::Thread) {
    // SAFETY: Caller guarantees interrupts are disabled, early per-CPU/thread-pointer state is
    // valid for this CPU, `thread` is a non-null, properly aligned, live, newly constructed
    // `Thread` dedicated to this CPU, and on ARM64/RISC-V no `get_current_thread` / `current_get`
    // call executes in the same post-inlining function when `tpidr_el1`/`tp` is updated.
    unsafe { super::arch_thread_construct_first(thread.cast()) }
}

/// Dumps architecture-specific state for `thread` (`arch_dump_thread`).
///
/// # Safety
///
/// `thread` must point to a valid, live, initialized [`Thread`](crate::kernel::thread::Thread).
/// The caller must either hold `thread`'s lock or be in a kernel panic, where the reads are best
/// effort and may observe concurrent updates.
#[inline(always)]
pub unsafe fn dump_thread(thread: *const crate::kernel::thread::Thread) {
    // SAFETY: Caller guarantees `thread` points to a valid, live, initialized `Thread` and either
    // holds `thread`'s lock or is in a kernel panic.
    unsafe { super::arch_dump_thread(thread) }
}

/// Returns the saved frame pointer of a blocked `thread` (`arch_thread_get_blocked_fp`).
///
/// # Safety
///
/// `thread` must point to an initialized [`Thread`](crate::kernel::thread::Thread) in a blocked,
/// sleeping, or suspended state with its saved architecture register state valid under `thread`'s
/// lock (`thread.lock()`).
#[inline(always)]
pub unsafe fn thread_get_blocked_fp(thread: *const crate::kernel::thread::Thread) -> usize {
    // SAFETY: Caller guarantees `thread` is an initialized blocked/sleeping/suspended `Thread` with
    // saved register state valid under `thread`'s lock for `arch_thread_get_blocked_fp`.
    unsafe { super::arch_thread_get_blocked_fp(thread) }
}

/// Saves the current user thread's non-general-purpose architectural user register state (FPU,
/// vector, debug registers, etc.) into `thread`'s `arch_thread` (`arch_save_user_state`).
///
/// # Safety
///
/// - Interrupts must be disabled (`ints_disabled()`).
/// - `thread` must point to the valid, currently executing user
///   [`Thread`](crate::kernel::thread::Thread) (`thread == current_get()`,
///   `is_user_thread(thread)`) with initialized architectural user-state storage, and the caller
///   must hold `thread`'s lock (`thread.lock()`).
#[inline(always)]
pub unsafe fn save_user_state(thread: *mut crate::kernel::thread::Thread) {
    // SAFETY: Caller guarantees interrupts are disabled and `thread` is the valid, currently
    // executing user `Thread` with initialized architectural user-state storage and its lock held.
    unsafe { super::arch_save_user_state(thread.cast()) }
}

/// Restores the current user thread's non-general-purpose architectural user register state (FPU,
/// vector, debug registers, etc.) from `thread`'s `arch_thread` (`arch_restore_user_state`).
///
/// # Safety
///
/// - Interrupts must be disabled (`ints_disabled()`).
/// - `thread` must point to the valid, currently executing user
///   [`Thread`](crate::kernel::thread::Thread) (`thread == current_get()`,
///   `is_user_thread(thread)`) with initialized architectural user-state storage whose user
///   register state was previously saved by [`save_user_state`], and the caller must hold
///   `thread`'s lock (`thread.lock()`).
#[inline(always)]
pub unsafe fn restore_user_state(thread: *mut crate::kernel::thread::Thread) {
    // SAFETY: Caller guarantees interrupts are disabled and `thread` is the valid, currently
    // executing user `Thread` with previously saved user register state and its lock held.
    unsafe { super::arch_restore_user_state(thread.cast()) }
}

/// Records `gregs` (with representation `source`) as `thread`'s suspended general-purpose registers
/// (`arch_set_suspended_general_regs`).
///
/// # Safety
///
/// - `thread` must point to a valid [`Thread`](crate::kernel::thread::Thread) with exclusive access
///   to its `arch.suspended_general_regs` field (with `thread.lock()` held).
/// - `source` must be a valid non-`None` [`super::GeneralRegsSource`] supported by the target
///   architecture (`Iframe` or `Syscall`), and `gregs` must point to a valid general-register frame
///   matching `source` that remains valid until [`reset_suspended_general_regs`] is called or the
///   thread exits.
#[inline(always)]
pub unsafe fn set_suspended_general_regs(
    thread: *mut crate::kernel::thread::Thread,
    source: super::GeneralRegsSource,
    gregs: *mut core::ffi::c_void,
) {
    // SAFETY: Caller guarantees `thread` is valid with its lock held, and `gregs` is a valid frame
    // matching `source` that outlives the suspended-general-regs registration.
    unsafe { super::arch_set_suspended_general_regs(thread.cast(), source, gregs) }
}

/// Clears `thread`'s suspended general-purpose register pointer previously installed by
/// [`set_suspended_general_regs`] (`arch_reset_suspended_general_regs`).
///
/// # Safety
///
/// `thread` must point to a valid [`Thread`](crate::kernel::thread::Thread) with exclusive access
/// to its `arch.suspended_general_regs` field (with `thread.lock()` held).
#[inline(always)]
pub unsafe fn reset_suspended_general_regs(thread: *mut crate::kernel::thread::Thread) {
    // SAFETY: Caller guarantees `thread` is valid with its lock held.
    unsafe { super::arch_reset_suspended_general_regs(thread.cast()) }
}
