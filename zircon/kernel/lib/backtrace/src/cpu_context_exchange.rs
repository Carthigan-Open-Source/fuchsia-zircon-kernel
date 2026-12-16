// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Synchronous cross-CPU execution context exchange (`CpuContext` and `CpuContextExchange`).

use core::cell::UnsafeCell;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicU32, Ordering};

use zx_status::Status;

use super::Backtrace;
#[cfg(target_arch = "x86_64")]
use crate::arch_rs::x86::{
    apic::ApicInterruptDeliveryMode, interrupts::X86_INT_NMI, lapic::apic_send_mask_ipi,
};
use crate::arch_rs::{
    Iframe, curr_cpu_num as arch_curr_cpu_num, ints_disabled as arch_ints_disabled,
};
use crate::kernel::loop_limiter::LoopLimiter;
use crate::kernel::thread::current_get_backtrace_with_fp;
use crate::kernel::types::{INVALID_CPU, cpu_num_t};
#[cfg(target_arch = "x86_64")]
use crate::kernel::types::{cpu_num_to_mask, is_valid_cpu_num};
use crate::platform_rs::timer::DurationMono;

/// `CpuContext` contains the execution state of a CPU.
#[derive(Clone, Debug, Default)]
pub struct CpuContext {
    pub frame: Iframe,
    pub backtrace: Backtrace,
}

impl CpuContext {
    /// Creates a zero-initialized `CpuContext`.
    #[inline]
    pub const fn new() -> Self {
        // SAFETY: `Iframe` is a plain-old-data `#[repr(C)]` struct on `x86_64` and `aarch64` (of
        // `u64` / `[u64; N]` fields) and a `#[repr(C, align(16))]` bindgen struct on `riscv64` (of
        // `u64`s, nested `zx_thread_state_general_regs_t`, and trailing padding), so all-zero bytes
        // are a valid value on every architecture.
        let frame = unsafe { MaybeUninit::zeroed().assume_init() };
        Self { frame, backtrace: Backtrace::new() }
    }
}

/// `CpuContextExchange` is a place for a CPU to synchronously receive the context
/// of another CPU.  `CpuContextExchange` is thread-safe and intended for
/// concurrent use.
///
/// Example usage:
///
/// ```ignore
/// // Sends an IPI to `target`.
/// fn send_ipi(target: cpu_num_t);
/// let exchange = CpuContextExchange::new(send_ipi);
///
/// // ...
///
/// // On CPU-1 with interrupts disabled...
/// if let Ok(context) = unsafe { exchange.request_context(2, DurationMono::from_millis(10)) } {
///     print(&context);
/// }
///
/// // ...
///
/// // On CPU-2 with interrupts disabled...
/// fn nmi_handler(frame: &Iframe) {
///     unsafe { exchange.handle_request(frame.rbp as usize, frame) };
/// }
/// ```
///
/// The type parameter `F` is a functor that accepts one `cpu_num_t`
/// argument.  It will be called by [`Self::request_context`] with interrupts disabled and
/// be passed `target_cpu`.  When called it should *somehow* notify `target_cpu`
/// that another CPU has requested its context.  The `target_cpu` should then
/// call [`Self::handle_request`].
pub struct CpuContextExchange<F> {
    notify_fn: F,

    // Safety invariant: Acts like a spinlock and must be acquired by `Self::request_context` prior
    // to modifying `target_cpu`. When held, this lock contains the `cpu_num_t` of the holder. When
    // available it contains `INVALID_CPU`.
    requesting_cpu: AtomicU32,

    // Safety invariant: Indicates the CPU that should handle the request. May only be cleared by
    // `target_cpu`.
    target_cpu: AtomicU32,

    // Safety invariant: Always holds an initialized `CpuContext` (from `CpuContext::new()` in
    // `Self::new` or subsequent writes in `handle_request`). May only be written by `target_cpu`.
    storage: UnsafeCell<CpuContext>,
}

// SAFETY: `notify_fn: F` is `Sync` by the `F: Sync` bound, and `requesting_cpu` and `target_cpu`
// are atomics (`AtomicU32`) that serialize access to `storage`: `request_context` acquires
// `requesting_cpu` with `Acquire` ordering before publishing `target_cpu` with `Release` ordering;
// only the CPU matching `target_cpu` (with interrupts disabled and no same-CPU reentrancy on
// `self`, as required by `handle_request`'s safety contract) writes `storage` after an `Acquire`
// load of `target_cpu` and before clearing `target_cpu` to `INVALID_CPU` with `Release` ordering;
// and `request_context` only reads `storage` after observing `target_cpu == INVALID_CPU` with
// `Acquire` ordering and before releasing `requesting_cpu` with `Release` ordering (if a request
// times out, `requesting_cpu` is never released).
unsafe impl<F: Sync> Sync for CpuContextExchange<F> {}

impl<F> CpuContextExchange<F> {
    /// Creates a new `CpuContextExchange` with the given `notify_fn`.
    #[inline]
    pub const fn new(notify_fn: F) -> Self {
        Self {
            notify_fn,
            requesting_cpu: AtomicU32::new(INVALID_CPU),
            target_cpu: AtomicU32::new(INVALID_CPU),
            storage: UnsafeCell::new(CpuContext::new()),
        }
    }
}

impl<F: Fn(cpu_num_t)> CpuContextExchange<F> {
    /// Synchronously request `target_cpu` to return its [`CpuContext`].  Spins until
    /// `target_cpu` handles the request or `timeout` has elapsed.
    ///
    /// All requests for a given exchange instance are serialized so if the target
    /// does not respond, the exchange will remain "tied up" indefinitely.  When
    /// this happens, subsequent requests will spin for `timeout` before failing
    /// with [`Status::TIMED_OUT`].
    ///
    /// Must be called with interrupts disabled.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - Interrupts are disabled on the calling CPU.
    ///
    /// # Correctness
    ///
    /// - `target_cpu` must satisfy `self.notify_fn`'s preconditions (for
    ///   `GLOBAL_CPU_CONTEXT_EXCHANGE`, `is_valid_cpu_num(target_cpu)` and the local APIC must
    ///   have been initialized via `apic_vm_init` / `apic_local_init`).
    pub unsafe fn request_context(
        &self,
        target_cpu: cpu_num_t,
        timeout: DurationMono,
    ) -> Result<CpuContext, Status> {
        debug_assert!(arch_ints_disabled());

        // Use a LoopLimiter to ensure that we don't spin forever.
        let mut limiter = LoopLimiter::<1>::with_duration(timeout);

        // `requesting_cpu` acts as a spinlock.  The lock is available when it
        // contains the value INVALID_CPU.  When held, it contains the cpu_num_t of
        // the holder.
        let cpu: cpu_num_t = arch_curr_cpu_num();
        debug_assert_ne!(cpu, INVALID_CPU);
        // `Ordering::Relaxed` on CAS failure suffices because failed iterations do not access
        // `target_cpu` or `storage`.
        while self
            .requesting_cpu
            .compare_exchange(INVALID_CPU, cpu, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            libarch::r#yield();
            if limiter.exceeded() {
                core::hint::cold_path();
                // The timeout has elapsed before we've acquired the lock.  Give up.
                return Err(Status::TIMED_OUT);
            }
        }

        // We got the lock.  Issue the request.
        self.target_cpu.store(target_cpu, Ordering::Release);

        // The exchange is now committed.  If the target does not respond, we cannot
        // release the lock.

        // Notify the target.
        (self.notify_fn)(target_cpu);

        // Wait for the reply or a timeout.
        while self.target_cpu.load(Ordering::Acquire) != INVALID_CPU {
            libarch::r#yield();
            if limiter.exceeded() {
                core::hint::cold_path();
                // The timeout has elapsed before we've gotten a reply.  We cannot release
                // the lock because we don't know if the target has observed the request
                // and is in the process of responding.
                //
                // TODO(maniscalco): Use a sentinel value to poison the lock.  That way
                // subsequent requesters spinning to acquire will see the sentinel value
                // and bail out early.  Consider using SMP_MAX_CPUS.
                return Err(Status::TIMED_OUT);
            }
        }

        // Copy the reply and release the "lock".
        // SAFETY: `self.storage.get()` comes from `&self` (`UnsafeCell::get()`), so it is
        // non-null, properly aligned, and initialized (via `CpuContext::new()` in `Self::new` or
        // the latest completed `handle_request`). We hold `requesting_cpu`, and either
        // `target_cpu` wrote `storage` in `handle_request` before storing `INVALID_CPU` to
        // `target_cpu` with `Release` ordering (synchronized-with by the `Acquire` load of
        // `target_cpu` above), or `target_cpu` was already `INVALID_CPU` so no responder observed
        // the request. No other CPU, nor a same-CPU NMI calling `handle_request` (since
        // `arch_curr_cpu_num() != INVALID_CPU`), can access `storage` while
        // `target_cpu == INVALID_CPU` and we hold `requesting_cpu`.
        let context = unsafe { (*self.storage.get()).clone() };
        self.requesting_cpu.store(INVALID_CPU, Ordering::Release);

        Ok(context)
    }

    /// Synchronously reply to a request.  This method is a no-op if there is no
    /// active request for this CPU's context.
    ///
    /// Safe for use in interrupt context.
    ///
    /// Must be called with interrupts disabled.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - Interrupts are disabled on the calling CPU.
    /// - On ARM64 and RISC-V, `ConstructFirstThread` has completed on the calling CPU; on x86-64,
    ///   `%gs.base` is initialized and `%gs:current_thread` is either null or points to a valid,
    ///   constructed `Thread` whose `KernelStack` metadata is not concurrently modified.
    /// - Whenever `fp` falls within `[stack.base(), stack.top())` on the calling thread, `fp` is a
    ///   valid, initialized frame pointer on the calling thread's stack with no conflicting live
    ///   `&mut` stack borrows.
    /// - `handle_request` must not be re-entered on the calling CPU for the same
    ///   `CpuContextExchange` instance.
    /// - For non-`'static` `CpuContextExchange` instances, `self` must remain live until
    ///   `handle_request` returns (because `self.target_cpu.store(INVALID_CPU, Ordering::Release)`
    ///   unblocks `request_context` before `handle_request` exits).
    #[inline]
    pub unsafe fn handle_request(&self, fp: usize, frame: &Iframe) {
        // This method is designed to be called from hard IRQ context, specifically an
        // NMI handler.  It's critical that interrupts remain disabled and that we
        // don't spend too much time here.
        debug_assert!(arch_ints_disabled());

        // Is the request for us?
        if self.target_cpu.load(Ordering::Acquire) != arch_curr_cpu_num() {
            return;
        }
        core::hint::cold_path();

        {
            // SAFETY: `self.storage.get()` comes from `&self` (`UnsafeCell::get()`), so it is
            // non-null, properly aligned, and initialized (via `CpuContext::new()` in
            // `Self::new`). Observing `target_cpu == arch_curr_cpu_num()` with `Acquire` ordering
            // synchronizes-with the `Release` store in `request_context` by the holder of
            // `requesting_cpu`. Because interrupts are disabled and the caller guarantees no
            // same-CPU reentrancy on `self`, this CPU has exclusive access to `self.storage` for
            // the duration of this block, and `storage` ends before `target_cpu` is cleared below.
            let storage = unsafe { &mut *self.storage.get() };
            storage.frame = *frame;
            // SAFETY: The caller guarantees interrupts are disabled, per-CPU/current-thread state
            // is initialized, and `fp` satisfies `current_get_backtrace_with_fp`'s stack
            // preconditions.
            unsafe { current_get_backtrace_with_fp(fp, &mut storage.backtrace) };
        }

        // Signal that we're done.
        self.target_cpu.store(INVALID_CPU, Ordering::Release);
    }
}

#[cfg(target_arch = "x86_64")]
fn send_nmi_ipi(target_cpu: cpu_num_t) {
    debug_assert!(is_valid_cpu_num(target_cpu));
    apic_send_mask_ipi(X86_INT_NMI.0, cpu_num_to_mask(target_cpu), ApicInterruptDeliveryMode::NMI);
}

/// Global x86_64 [`CpuContextExchange`] instance.
///
/// # Invariants
///
/// - [`CpuContextExchange::handle_request`] on this instance may *only* be called from x86's
///   `nmi_handler`, which together with hardware NMI masking until `IRET` discharges same-CPU
///   non-reentrancy.
/// - Calling [`CpuContextExchange::request_context`] on this instance requires the local APIC to
///   be initialized (`apic_vm_init` / `apic_local_init`).
#[cfg(target_arch = "x86_64")]
pub static GLOBAL_CPU_CONTEXT_EXCHANGE: CpuContextExchange<fn(cpu_num_t)> =
    CpuContextExchange::new(send_nmi_ipi);
