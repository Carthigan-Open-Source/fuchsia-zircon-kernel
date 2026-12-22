// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#[cfg(target_arch = "aarch64")]
#[path = "../arm64/src/mod.rs"]
pub mod arch_arm64;

#[cfg(target_arch = "aarch64")]
#[allow(unused_imports)]
pub use arch_arm64::{self as arm64, *};

#[cfg(target_arch = "riscv64")]
#[path = "../riscv64/src/mod.rs"]
pub mod arch_riscv64;

#[cfg(target_arch = "riscv64")]
#[allow(unused_imports)]
pub use arch_riscv64::{self as riscv64, *};

#[cfg(target_arch = "x86_64")]
#[path = "../x86/src/mod.rs"]
pub mod arch_x86;

#[cfg(target_arch = "x86_64")]
#[allow(unused_imports)]
pub use arch_x86::{self as x86, *};

/// Entry state for a user thread: the machine-independent view that each architecture's
/// `arch_prepare_uspace` translates into its `Iframe`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct UserEntryState {
    pub pc: u64,
    pub sp: u64,
    pub arg1: u64,
    pub arg2: u64,
    pub tp: u64,
    pub abi_reg: u64,
}

/// Where a user thread's general registers were saved when it entered the kernel.
///
/// On x86, they are stored in an `Iframe` if the thread entered the kernel via an interrupt or
/// exception, or in a `SyscallRegs` if it entered via a syscall. On arm64 and riscv64, they are
/// always stored in an `Iframe`.
// `#[repr(u32)]` with `None = 0` guarantees all-zero bytes represent `GeneralRegsSource::None`,
// upholding the `pin_init::Zeroable` implementation below (relied on by x86 `ArchThread`).
#[repr(u32)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum GeneralRegsSource {
    #[default]
    None = 0,
    Iframe = 1,
    #[cfg(target_arch = "x86_64")]
    Syscall = 2,
}

// SAFETY: `#[repr(u32)]` fixes the representation to `u32` (no padding bytes), and
// `GeneralRegsSource::None` has discriminant `0`, so all-zero bytes are a valid initialized
// `GeneralRegsSource::None`.
unsafe impl pin_init::Zeroable for GeneralRegsSource {}

#[macro_use]
pub mod api;

pub mod debugger;
pub use debugger::{get_instruction_pointer, set_return_instruction_pointer};

pub mod exception;
pub use exception::{
    ArchExceptionContext, arch_dump_exception_context, arch_fill_in_exception_context,
    arch_install_exception_context, arch_remove_exception_context, dispatch_user_policy_exception,
};

pub mod ops;
pub use ops::{enter_idle_state, flush_state_and_halt, restore_user_state, save_user_state};

mod interrupt_state;
pub use interrupt_state::{InterruptSavedState, arch_interrupt_restore, arch_interrupt_save};

#[cfg(target_arch = "aarch64")]
assert_arch_signatures!(arm64);

#[cfg(target_arch = "riscv64")]
assert_arch_signatures!(riscv64);
#[cfg(target_arch = "x86_64")]
assert_arch_signatures!(x86);

use crate::kernel::percpu::PerCpu;
use crate::kernel::thread::Thread;
use crate::kernel::types::cpu_num_t;
use zx_status::Status;

/// Sets the architecture-specific restricted mode flag on the current CPU.
///
/// # Safety
///
/// The caller must ensure that:
/// - The calling CPU's per-CPU pointer register (`x20` on arm64, `s11` on riscv64, `%gs.base` on
///   x86_64) is already initialized to a valid per-CPU structure (after early per-CPU
///   initialization).
/// - Either `restricted` matches the current (or incoming, during context switch) thread's
///   restricted-mode state (in particular, `true` only when the thread has a valid bound
///   `RestrictedState` with an initialized state buffer and is entering or running in restricted
///   mode), or the caller runs pinned on the current CPU with interrupts disabled and restores the
///   original flag before unmasking interrupts/exceptions or returning to user mode.
#[inline(always)]
pub unsafe fn set_restricted_flag(restricted: bool) {
    // SAFETY: Caller guarantees the calling CPU's per-CPU register is initialized and that
    // `restricted` matches the thread's restricted-mode state (or is restored while pinned with
    // interrupts disabled before returning to user mode or unmasking exceptions).
    unsafe { arch_set_restricted_flag(restricted) }
}

/// Returns the architecture-specific restricted mode flag on the current CPU
/// (`arch_get_restricted_flag`).
///
/// Call with interrupts or preemption disabled so the calling thread cannot migrate across CPUs
/// and observe a stale flag.
///
/// # Safety
///
/// The calling CPU's per-CPU pointer register (`x20` on arm64, `s11` on riscv64, `%gs.base` on
/// x86_64) must already be initialized to a valid per-CPU structure (i.e., after early per-CPU
/// initialization).
#[inline(always)]
pub unsafe fn get_restricted_flag() -> bool {
    // SAFETY: Caller guarantees per-CPU state is initialized on the calling CPU.
    unsafe { arch_get_restricted_flag() }
}

/// Returns `true` if the kernel was compiled with frame pointers enabled (`WITH_FRAME_POINTERS`).
///
/// `//build/config:frame_pointers` sets `--cfg=with_frame_pointers` next to `WITH_FRAME_POINTERS=1`
/// for Zircon toolchains.
#[inline(always)]
pub const fn with_frame_pointers() -> bool {
    cfg!(with_frame_pointers)
}

/// The arch_blocking_disallowed() flag is used to check that in-kernel interrupt
/// handlers do not do any blocking operations.  This is a per-CPU flag.
/// Various blocking operations, such as mutex.Acquire(), contain assertions
/// that arch_blocking_disallowed() is false.
///
/// arch_blocking_disallowed() should only be true when interrupts are
/// disabled.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn blocking_disallowed() -> bool {
    arch_blocking_disallowed()
}

/// Returns true if interrupts are disabled on the current CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn ints_disabled() -> bool {
    arch_ints_disabled()
}

/// Disable interrupts on the current CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn disable_ints() {
    arch_disable_ints()
}

/// Enable interrupts on the current CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn enable_ints() {
    arch_enable_ints()
}

/// A guard that disables interrupts on the current CPU when created,
/// and restores the previous interrupt state when dropped.
#[must_use = "dropping InterruptDisableGuard immediately re-enables interrupts"]
pub struct InterruptDisableGuard {
    state: InterruptSavedState,
    _not_send_sync: core::marker::PhantomData<*mut ()>,
}

impl InterruptDisableGuard {
    /// Saves the current interrupt state and disables interrupts on the current CPU.
    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline(always)]
    pub fn new() -> Self {
        Self { state: arch_interrupt_save(), _not_send_sync: core::marker::PhantomData }
    }
}

impl Drop for InterruptDisableGuard {
    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline(always)]
    fn drop(&mut self) {
        arch_interrupt_restore(self.state);
    }
}

/// Returns the CPU number of the calling CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn curr_cpu_num() -> u32 {
    arch_curr_cpu_num()
}

/// Returns the maximum number of CPUs in the system.
///
/// # Safety-usable invariant
///
/// On x86, every CPU number that [`curr_cpu_num`] returns on a started CPU is below it:
/// `allocate_ap_structures` numbers the APs `1..arch_max_num_cpus()` before starting them, and
/// CPU 0 is below the initial count of 1.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn max_num_cpus() -> u32 {
    arch_max_num_cpus()
}

/// Return a reference to the high-level percpu struct for the calling CPU.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn get_curr_percpu() -> &'static PerCpu {
    let percpu = arch_get_curr_percpu();
    // SAFETY: `arch_get_curr_percpu` returns the pointer that `setup_percpu` installed for the
    // calling CPU during boot, before Rust callers run. `setup_percpu` asserts
    // `!percpu.is_null() && percpu.is_aligned()`, its contract guarantees `percpu` points to a
    // valid, initialized `'static` `PerCpu` with valid provenance, and all mutable fields of
    // `PerCpu` use interior mutability (`UnsafeCell` / atomics), so a shared reference does not
    // alias any `&mut`. `PerCpu` is `Sized`, so `*mut PerCpu` and `&'static PerCpu` have identical
    // representation; using `transmute` instead of `&*percpu` avoids emitting `ub_checks` (null
    // and 64-byte alignment checks plus panic stubs) at every inlined call site in
    // `lk_debug_level_2` builds.
    #[expect(clippy::transmute_ptr_to_ref)]
    unsafe {
        core::mem::transmute::<*mut PerCpu, &'static PerCpu>(percpu)
    }
}

/// Setup the high-level percpu struct pointer for `cpu_num`.
///
/// # Safety
///
/// - `cpu_num` must identify the calling CPU and be less than `SMP_MAX_CPUS`, and on x86 also
///   less than [`max_num_cpus`], with interrupts disabled.
/// - `percpu` must point to a valid, initialized `'static` [`PerCpu`] instance dedicated to
///   `cpu_num`.
#[inline]
pub unsafe fn setup_percpu(cpu_num: cpu_num_t, percpu: *mut PerCpu) {
    assert!(!percpu.is_null() && percpu.is_aligned());
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: Caller guarantees `cpu_num` identifies the calling CPU (< `SMP_MAX_CPUS`) with
        // interrupts disabled and `percpu` points to its initialized `'static` `PerCpu` instance.
        unsafe { arch_arm64::mp::arch_setup_percpu(cpu_num, percpu) };
    }
    #[cfg(target_arch = "riscv64")]
    {
        // SAFETY: Caller guarantees `cpu_num` identifies the calling CPU (< `SMP_MAX_CPUS`) with
        // interrupts disabled and `percpu` points to its initialized `'static` `PerCpu` instance.
        unsafe { arch_riscv64::mp::arch_setup_percpu(cpu_num, percpu) };
    }
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: The `assert!` above guarantees `percpu` is non-null and aligned for `PerCpu`.
        // Caller guarantees `cpu_num` identifies the calling CPU with interrupts disabled (no
        // concurrent accesses to `high_level_percpu`), `cpu_num < max_num_cpus()`, and `percpu`
        // points to its initialized `'static` `PerCpu` instance for the lifetime of the kernel.
        unsafe { x86::mp::setup_percpu(cpu_num, percpu) };
    }
}

/// Copies `len` bytes from user memory at `src` into kernel memory at `dst`.
///
/// # Panics
///
/// Panics if any `lockdep`-tracked locks are held.
///
/// # Safety
///
/// Caller must ensure that the current CPU per-CPU and thread context are initialized, `dst` is
/// valid for writes of `len` bytes in kernel memory without concurrent conflicting accesses, and
/// the non-`ACCESS` preconditions of [`crate::vm::page_fault_handler`] hold for a user address
/// (running user thread or kernel thread with an attached initialized, non-unified `Type::User`
/// `VmAspace`, interrupts enabled, blocking permitted, no spinlocks, active
/// `ChainLockTransaction`, lockdep-tracked locks, or untracked locks conflicting with fault
/// resolution or queued deferred-deletion object destructors held, and no aliasing Rust references
/// to any already-installed `DeferredDeleteScope`).
#[inline(always)]
pub unsafe fn arch_copy_from_user(
    dst: *mut core::ffi::c_void,
    src: *const core::ffi::c_void,
    len: usize,
) -> Result<(), Status> {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: Discharged by this function's `# Safety` contract.
        unsafe { arm64::arch_copy_from_user(dst, src, len) }
    }
    #[cfg(target_arch = "riscv64")]
    {
        // SAFETY: Discharged by this function's `# Safety` contract.
        unsafe { riscv64::arch_copy_from_user(dst, src, len) }
    }
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: Discharged by this function's `# Safety` contract.
        unsafe { x86::arch_copy_from_user(dst, src, len) }
    }
}

/// Copies `len` bytes from kernel memory at `src` into user memory at `dst`.
///
/// # Panics
///
/// Panics if any `lockdep`-tracked locks are held.
///
/// # Safety
///
/// Caller must ensure that the current CPU per-CPU and thread context are initialized, `src` is
/// valid for reads of `len` initialized bytes in kernel memory without concurrent conflicting
/// mutations, and the non-`ACCESS` preconditions of [`crate::vm::page_fault_handler`] hold for a
/// user address (running user thread or kernel thread with an attached initialized, non-unified
/// `Type::User` `VmAspace`, interrupts enabled, blocking permitted, no spinlocks, active
/// `ChainLockTransaction`, lockdep-tracked locks, or untracked locks conflicting with fault
/// resolution or queued deferred-deletion object destructors held, and no aliasing Rust references
/// to any already-installed `DeferredDeleteScope`).
#[inline(always)]
pub unsafe fn arch_copy_to_user(
    dst: *mut core::ffi::c_void,
    src: *const core::ffi::c_void,
    len: usize,
) -> Result<(), Status> {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: Discharged by this function's `# Safety` contract.
        unsafe { arm64::arch_copy_to_user(dst, src, len) }
    }
    #[cfg(target_arch = "riscv64")]
    {
        // SAFETY: Discharged by this function's `# Safety` contract.
        unsafe { riscv64::arch_copy_to_user(dst, src, len) }
    }
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: Discharged by this function's `# Safety` contract.
        unsafe { x86::arch_copy_to_user(dst, src, len) }
    }
}

/// Page fault information captured during a user copy operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FaultInfo {
    pub pf_va: usize,
    pub pf_flags: u32,
}

/// Error type returned by user copy routines that capture page faults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserCopyCaptureFaultsError {
    pub status: Status,
    pub fault_info: Option<FaultInfo>,
}

impl From<Status> for UserCopyCaptureFaultsError {
    #[inline(always)]
    fn from(status: Status) -> Self {
        Self { status, fault_info: None }
    }
}

/// Stores the context in which the user copy is being invoked.
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum CopyContext {
    /// The caller's context allows blocking. When this option is used, the fault handler that
    /// runs during the copy may resolve access faults (on architectures that have explicit
    /// access faults), which may acquire mutexes and therefore may block the calling thread.
    ///
    /// It is an error to use this option while holding a spinlock.
    #[default]
    BlockingAllowed = 0,

    /// The caller's context does not allow blocking. When this option is used, the fault
    /// handler that runs during the copy will not acquire any mutexes. As a side effect, this
    /// means that any and all faults will be captured and returned to the calling thread.
    ///
    /// It is safe to use this option when holding a spinlock.
    BlockingNotAllowed = 1,
}

/// Copies `len` bytes from user memory at `src` into kernel memory at `dst`, capturing any page
/// faults.
///
/// # Safety
///
/// Caller must ensure that the current CPU per-CPU and thread context are initialized, `dst`
/// is valid for writes of `len` bytes in kernel memory with no concurrent non-atomic Rust
/// accesses to (or live Rust references into) it, and `context` is not
/// [`CopyContext::BlockingAllowed`] while holding a spinlock. The copy is performed by
/// out-of-line assembly, so `dst` may be concurrently accessed from outside Rust (for example
/// through user or device mappings of the same physical memory, including `src` itself).
#[inline(always)]
pub unsafe fn arch_copy_from_user_capture_faults(
    dst: *mut core::ffi::c_void,
    src: *const core::ffi::c_void,
    len: usize,
    context: CopyContext,
) -> Result<(), UserCopyCaptureFaultsError> {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: Caller guarantees valid pointers and safety invariants.
        unsafe { arm64::arch_copy_from_user_capture_faults(dst, src, len, context) }
    }
    #[cfg(target_arch = "riscv64")]
    {
        // SAFETY: Caller upholds the `arch_copy_from_user_capture_faults` safety preconditions.
        unsafe { riscv64::arch_copy_from_user_capture_faults(dst, src, len, context) }
    }
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: Caller upholds the `arch_copy_from_user_capture_faults` safety preconditions.
        unsafe { x86::arch_copy_from_user_capture_faults(dst, src, len, context) }
    }
}

/// Copies `len` bytes from kernel memory at `src` into user memory at `dst`, capturing any page
/// faults.
///
/// # Safety
///
/// Caller must ensure that the current CPU per-CPU and thread context are initialized, `src`
/// is valid for reads of `len` initialized bytes in kernel memory with no concurrent non-atomic
/// Rust writes to (or live `&mut` references into) it, and `context` is not
/// [`CopyContext::BlockingAllowed`] while holding a spinlock. The copy is performed by
/// out-of-line assembly, so `src` may be concurrently accessed from outside Rust (for example
/// through user or device mappings of the same physical memory, including `dst` itself).
#[inline(always)]
pub unsafe fn arch_copy_to_user_capture_faults(
    dst: *mut core::ffi::c_void,
    src: *const core::ffi::c_void,
    len: usize,
    context: CopyContext,
) -> Result<(), UserCopyCaptureFaultsError> {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: Caller guarantees valid pointers and safety invariants.
        unsafe { arm64::arch_copy_to_user_capture_faults(dst, src, len, context) }
    }
    #[cfg(target_arch = "riscv64")]
    {
        // SAFETY: Caller upholds the `arch_copy_to_user_capture_faults` safety preconditions.
        unsafe { riscv64::arch_copy_to_user_capture_faults(dst, src, len, context) }
    }
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: Caller upholds the `arch_copy_to_user_capture_faults` safety preconditions.
        unsafe { x86::arch_copy_to_user_capture_faults(dst, src, len, context) }
    }
}

/// Sets whether the current thread is allowed to block.
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub fn set_blocking_disallowed(value: bool) {
    arch_set_blocking_disallowed(value)
}

pub use zx_types::ZX_TLS_STACK_GUARD_OFFSET;

/// Returns the current compiler thread pointer (`tpidr_el1` on arm64, `tp` on riscv64, per-CPU
/// `X86Percpu` pointer via `%gs:0` on x86-64).
///
/// On arm64 and riscv64, reads the register via inline assembly omitting `pure`, `readonly`, and
/// `nomem` so each call reads the register afresh and is never CSE'd or reordered across
/// early-boot [`ops::thread_construct_first`] (for example when `lk_main` updates the early-boot
/// stack guard before installing the initial `Thread`). Hot-path callers should use
/// [`get_current_thread`] instead. On x86-64, reads `%gs:0` directly via inline assembly.
///
/// Because x86-64 returns the calling CPU's per-CPU pointer rather than a per-thread pointer,
/// dereferencing the returned pointer on x86-64 requires interrupts or preemption/CPU migration to
/// be disabled.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - On x86-64, `IA32_GS_BASE` (`%gs.base`) is initialized to the calling CPU's `X86Percpu`
///   (`post_handoff_bootstrap` on CPU 0, `secondary_entry` on APs).
/// - On arm64 and riscv64, `tpidr_el1`/`tp` is initialized for the calling CPU (true from early
///   boot onward).
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub unsafe fn get_current_compiler_thread_pointer() -> *mut u8 {
    // SAFETY: Caller guarantees per-CPU/thread-pointer register initialization on the calling CPU.
    unsafe { arch_get_current_compiler_thread_pointer() }
}

/// Returns the current thread pointer for the calling CPU (`arch_get_current_thread`).
///
/// During early boot (before [`ops::thread_construct_first`]), x86-64 returns null, and
/// arm64/riscv64 return a base-shifted fake `Thread` pointer relative to the early-boot thread-ABI
/// region.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - On x86-64, `IA32_GS_BASE` (`%gs.base`) is initialized to the calling CPU's `X86Percpu`
///   (`post_handoff_bootstrap` on CPU 0, `secondary_entry` on APs), whose `current_thread` slot
///   holds either null or an `align_of::<Thread>()`-aligned `Thread` pointer with exposed
///   provenance.
/// - On arm64 and riscv64, `tpidr_el1`/`tp` holds an at-least-8-byte-aligned thread pointer
///   location (`ArchThread::sp` or the early-boot thread-ABI handoff
///   region), and `tpidr_el1`/`tp` is invariant across the enclosing post-inlining function: this
///   function must not execute in the same post-inlining function as a mutating
///   [`ops::thread_construct_first`] (before or after), because those reads use
///   `options(pure, nomem)` and LLVM may CSE repeated reads or hoist a single post-install read
///   above an inlined register write. Early-boot code spanning a thread-pointer transition must
///   either isolate both the transition and any post-install continuation behind
///   `#[inline(never)]` boundaries or use [`get_current_compiler_thread_pointer`].
// TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#[coverage(off)]
#[inline(always)]
pub unsafe fn get_current_thread() -> *mut Thread {
    // SAFETY: Caller guarantees `%gs.base` / `tpidr_el1` / `tp` initialization and alignment
    // invariants for the calling CPU, and on arm64/riscv64 guarantees `tpidr_el1`/`tp` is
    // invariant across the enclosing post-inlining function (discharging the
    // `options(pure, nomem)` non-mutating-scope precondition of `arch_get_current_thread`).
    unsafe { arch_get_current_thread() }
}

/// Performs minimal architecture-specific boot CPU setup right after taking over from physboot.
///
/// # Safety
///
/// Must be called once on the boot CPU during `post_handoff_bootstrap` with interrupts disabled,
/// before per-CPU state or the trampoline mapping is torn down/used, and with a valid
/// `arch_handoff` pointer from physboot.
#[inline(always)]
pub unsafe fn post_handoff_bootstrap(arch_handoff: *const ::phys_handoff::ArchHandoff) {
    #[cfg(target_arch = "aarch64")]
    {
        let _ = arch_handoff;
        // SAFETY: Forwarded from `post_handoff_bootstrap` on the boot CPU.
        unsafe { arm64::arch::post_handoff_bootstrap() };
    }
    #[cfg(target_arch = "riscv64")]
    {
        // SAFETY: Forwarded from `post_handoff_bootstrap` on the boot CPU with a valid
        // `arch_handoff`.
        unsafe { riscv64::arch::post_handoff_bootstrap(arch_handoff) };
    }
    #[cfg(target_arch = "x86_64")]
    {
        let _ = arch_handoff;
        // SAFETY: Forwarded from `post_handoff_bootstrap` on CPU 0 at CPL 0 before `%gs.base` is
        // switched from physboot's temporary per-CPU ABI region.
        unsafe { x86::handoff::post_handoff_bootstrap() };
    }
}

/// Sends an inter-processor interrupt (IPI) to the specified target CPUs.
///
/// Note: Calling with [`crate::kernel::mp::MpIpiTarget::AllButLocal`] requires interrupts to be
/// disabled on the calling CPU.
#[inline(always)]
pub fn mp_send_ipi(
    target: crate::kernel::mp::MpIpiTarget,
    mask: crate::kernel::types::cpu_mask_t,
    ipi: crate::kernel::mp::MpIpi,
) {
    #[cfg(target_arch = "aarch64")]
    {
        arm64::mp::arch_mp_send_ipi(target, mask, ipi);
    }
    #[cfg(target_arch = "riscv64")]
    {
        riscv64::mp::arch_mp_send_ipi(target, mask, ipi);
    }
    #[cfg(target_arch = "x86_64")]
    {
        x86::mp::mp_send_ipi(target, mask, ipi);
    }
}

pub use mp_send_ipi as arch_mp_send_ipi;

/// Reschedules tasks on the CPUs specified by `mask`.
#[inline(always)]
pub fn mp_reschedule(mask: crate::kernel::types::cpu_mask_t) {
    #[cfg(target_arch = "aarch64")]
    {
        arm64::mp::arch_mp_reschedule(mask);
    }
    #[cfg(target_arch = "riscv64")]
    {
        riscv64::mp::arch_mp_reschedule(mask);
    }
    #[cfg(target_arch = "x86_64")]
    {
        x86::mp::mp_reschedule(mask);
    }
}

/// Asks the architecture layer to bring a CPU up and enter it into the scheduler.
///
/// # Safety
///
/// The caller must serialize this with every other hotplug and unplug of `cpu_id`, `cpu_id` must be
/// fully stopped (not still booting and not partway through halting), and platform initialization
/// (`platform_early_init` and `platform_init`) must have completed.
#[inline(always)]
pub unsafe fn mp_cpu_hotplug(cpu_id: crate::kernel::types::cpu_num_t) -> Result<(), Status> {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: Caller upholds the serialization and stopped-CPU preconditions.
        unsafe { arm64::mp::arch_mp_cpu_hotplug(cpu_id) }
    }
    #[cfg(target_arch = "riscv64")]
    {
        // SAFETY: Caller upholds the serialization and stopped-CPU preconditions.
        unsafe { riscv64::mp::arch_mp_cpu_hotplug(cpu_id) }
    }
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: Caller upholds the serialization and stopped-CPU preconditions, and guarantees
        // that `platform_init` has run, as `x86::mp::mp_cpu_hotplug` requires.
        unsafe { x86::mp::mp_cpu_hotplug(cpu_id) }
    }
}

/// Prepares the platform for CPU unplug.
#[inline(always)]
pub fn platform_mp_prep_cpu_unplug(cpu_id: crate::kernel::types::cpu_num_t) -> Result<(), Status> {
    #[cfg(target_arch = "aarch64")]
    {
        crate::generic_arm::platform::platform_mp_prep_cpu_unplug(cpu_id)
    }
    #[cfg(target_arch = "riscv64")]
    {
        crate::generic_riscv64::platform::platform_mp_prep_cpu_unplug(cpu_id)
    }
    #[cfg(target_arch = "x86_64")]
    {
        crate::platform_pc::platform::platform_mp_prep_cpu_unplug(cpu_id)
    }
}

/// Shuts down the specified CPU at the platform level after it is no longer scheduled on.
///
/// # Safety
///
/// `cpu_id` must not be the calling CPU and must already be offline/halted and no longer scheduled
/// on.
#[inline(always)]
pub unsafe fn platform_mp_cpu_unplug(
    cpu_id: crate::kernel::types::cpu_num_t,
) -> Result<(), Status> {
    #[cfg(target_arch = "aarch64")]
    {
        crate::generic_arm::platform::platform_mp_cpu_unplug(cpu_id)
    }
    #[cfg(target_arch = "riscv64")]
    {
        crate::generic_riscv64::platform::platform_mp_cpu_unplug(cpu_id)
    }
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: Caller guarantees `cpu_id` is not the calling CPU and is already offline/halted
        // and no longer scheduled on.
        unsafe { crate::platform_pc::platform::platform_mp_cpu_unplug(cpu_id) }
    }
}
