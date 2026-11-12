// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! RISC-V 64 spinlock implementation.
//!
//! Simple spinning lock, using LR/SC CAS instructions.  Stores the current cpu
//! number + 1 for debugging purposes, so that 0 means unheld.
//!
//! The `arch_spin_*` functions below are the `extern "C"` entry points declared
//! in `<arch/spinlock.h>`, which also carries their thread safety annotations
//! for C++ callers, and are also called directly from Rust via
//! `crate::arch_rs::spinlock`.
//!
//! The lock-acquisition entry points take the `value` of an `arch_spin_lock_t`
//! as `&AtomicU32`: callers always pass the address of a live lock's `value`,
//! which is non-null and 4-byte aligned (`<arch/spinlock.h>` asserts the size
//! and alignment), so a reference is sound and needs no cast or null check.
//! `arch_spin_unlock` takes `*const AtomicU32` because another CPU can acquire
//! the lock and free the containing object as soon as the release store
//! completes, before `arch_spin_unlock` returns.

// TODO(https://fxbug.dev/581987928): Remove `#![coverage(off)]` once compiler options can control
// atomic coverage counter updates.
#![coverage(off)]

use super::arch::arch_yield;
use super::mp::{arch_curr_cpu_num, percpu_dec_num_spinlocks, percpu_inc_num_spinlocks};
use crate::kernel::spin_tracing::{EncodedLockId, FinishType, Tracer};
use core::sync::atomic::{AtomicU32, Ordering};

/// Counts a spinlock the calling CPU has just acquired in its `num_spinlocks`.
#[inline(always)]
fn on_lock_acquired() {
    percpu_inc_num_spinlocks();
}

/// Spins until `lock` is acquired with `new_val`, after a failed first attempt.
///
/// Kept out of line so that the uncontended path inlined into every lock acquisition stays small.
/// As on x86, waits for the lock to appear free with plain loads before retrying the CAS, to limit
/// coherence traffic while contended.
#[cold]
#[inline(never)]
fn arch_spin_lock_contended(lock: &AtomicU32, new_val: u32) {
    loop {
        loop {
            arch_yield();
            if lock.load(Ordering::Relaxed) == 0 {
                break;
            }
        }
        if lock.compare_exchange_weak(0, new_val, Ordering::Acquire, Ordering::Relaxed).is_ok() {
            return;
        }
    }
}

/// Acquires `lock` without lock trace instrumentation.
///
/// # Safety
///
/// The caller must ensure that `s11` points to the current CPU's initialized `Riscv64Percpu` and
/// interrupts are disabled on the calling CPU.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn arch_spin_lock_non_instrumented(lock: &AtomicU32) {
    let new_val = arch_curr_cpu_num().wrapping_add(1);
    if lock.compare_exchange_weak(0, new_val, Ordering::Acquire, Ordering::Relaxed).is_err() {
        arch_spin_lock_contended(lock, new_val);
    }
    on_lock_acquired();
}

/// Acquires `lock`, tracing the spin with `encoded_lock_id` if the first attempt fails.
///
/// # Safety
///
/// The caller must ensure that `s11` points to the current CPU's initialized `Riscv64Percpu` and
/// interrupts are disabled on the calling CPU.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn arch_spin_lock_trace_instrumented(
    lock: &AtomicU32,
    encoded_lock_id: EncodedLockId,
) {
    let new_val = arch_curr_cpu_num().wrapping_add(1);

    if lock.compare_exchange(0, new_val, Ordering::Acquire, Ordering::Relaxed).is_ok() {
        on_lock_acquired();
        return;
    }

    arch_spin_lock_trace_instrumented_contended(lock, new_val, encoded_lock_id);
}

/// The spin and trace of `arch_spin_lock_trace_instrumented`, apart so the uncontended path
/// needs no stack frame for the tracer.
#[cold]
#[inline(never)]
fn arch_spin_lock_trace_instrumented_contended(
    lock: &AtomicU32,
    new_val: u32,
    encoded_lock_id: EncodedLockId,
) {
    let spin_tracer = Tracer::<true>::new();
    arch_spin_lock_contended(lock, new_val);
    on_lock_acquired();
    spin_tracer.finish(FinishType::LockAcquired, encoded_lock_id);
}

/// Tries to acquire `lock` without waiting for its holder. Returns false if the lock was
/// acquired and true otherwise, the `TA_TRY_ACQ(false, lock)` contract of `arch_spin_trylock()`
/// in `<arch/spinlock.h>`.
///
/// Note: trylock operations are not permitted to fail spuriously, even on
/// architectures with weak memory ordering.  If a trylock operation fails, it
/// must be because the lock was actually observed to be held by another thread
/// during the attempt.
///
/// # Safety
///
/// The caller must ensure that `s11` points to the current CPU's initialized `Riscv64Percpu` and
/// interrupts are disabled on the calling CPU.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn arch_spin_trylock(lock: &AtomicU32) -> bool {
    let new_val = arch_curr_cpu_num().wrapping_add(1);
    let failed = lock.compare_exchange(0, new_val, Ordering::Acquire, Ordering::Relaxed).is_err();
    if !failed {
        on_lock_acquired();
    }
    failed
}

/// Releases `lock`, which the calling CPU holds.
///
/// Takes a raw pointer `*const AtomicU32` rather than `&AtomicU32` because releasing the lock
/// allows another CPU to immediately acquire it and free the containing object before this
/// function returns.
///
/// # Safety
///
/// The caller must ensure that `lock` points to a live, 4-byte-aligned `AtomicU32` currently held
/// by the calling CPU, `s11` points to the current CPU's initialized `Riscv64Percpu`, and
/// interrupts are disabled on the calling CPU.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn arch_spin_unlock(lock: *const AtomicU32) {
    percpu_dec_num_spinlocks();
    // SAFETY: The caller guarantees `lock` is live and held by this CPU until this store.
    unsafe { (*lock).store(0, Ordering::Release) };
}

zr::static_assert!(core::mem::size_of::<AtomicU32>() == 4);
zr::static_assert!(core::mem::align_of::<AtomicU32>() == 4);
