// Copyright 2023 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! RISC-V 64 Vector (V) extension state and register management.

use super::arch::{
    RISCV64_CSR_SSTATUS, RISCV64_CSR_SSTATUS_VS_CLEAN, RISCV64_CSR_SSTATUS_VS_INITIAL,
    RISCV64_CSR_SSTATUS_VS_MASK, riscv64_csr_clear, riscv64_csr_set,
};
use super::feature;
use super::thread::{Riscv64VectorState, thread_arch, thread_arch_const};
use crate::kernel::thread::Thread;
use libarch::riscv64::{ExtensionStatus, SSTATUS, VectorType};

unsafe extern "C" {
    /// Low-level assembly routine to zero vector registers and reset status to Initial.
    pub fn riscv64_vector_zero();
    /// Low-level assembly routine to save 32 vector registers, vcsr, vstart, vl, and vtype.
    pub fn riscv64_vector_save(state: *mut Riscv64VectorState);
    /// Low-level assembly routine to restore 32 vector registers, vcsr, vstart, vl, and vtype.
    pub fn riscv64_vector_restore(state: *const Riscv64VectorState);
}

/// Read the current CPU Vector status from `sstatus.vs`.
#[inline(always)]
pub(super) fn riscv64_vector_status() -> ExtensionStatus {
    SSTATUS.read().vs()
}

/// Compute maximum vector length `VLMAX` in elements for a given `vtype` encoding.
pub(super) fn riscv64_vlmax(vtype: u64) -> Option<u64> {
    let mut value = 8 * feature::vlenb(); // VLEN
    if value == 0 {
        return None;
    }

    let vtype = VectorType::from(vtype);

    // This computes VLEN / SEW
    match vtype.vsew() {
        0b000 => value /= 8,  // SEW = 8
        0b001 => value /= 16, // SEW = 16
        0b010 => value /= 32, // SEW = 32
        0b011 => value /= 64, // SEW = 64
        _ => return None,     // SEW = reserved
    }

    match vtype.vlmul() {
        0b000 => {}           // LMUL = 1
        0b001 => value *= 2,  // LMUL = 2
        0b010 => value *= 4,  // LMUL = 4
        0b011 => value *= 8,  // LMUL = 8
        0b100 => return None, // LMUL = reserved
        0b101 => value /= 8,  // LMUL = 1/8
        0b110 => value /= 4,  // LMUL = 1/4
        0b111 => value /= 2,  // LMUL = 1/2
        _ => return None,
    }

    // If the value is now zero, we had a divisor that was too large and thus an
    // invalid (SEW, LMUL) pair.
    if value == 0 { None } else { Some(value) }
}

/// Save the current on-cpu vector state to the thread. Takes as an argument
/// the current HW status in the sstatus register.
///
/// # Safety
///
/// - Interrupts must be disabled on the calling hart (`arch_ints_disabled()`), and the vector
///   extension must be present (`feature::has_vector()`).
/// - `thread` must point to a live [`Thread`] with exclusive access to its vector state (holding
///   `thread.lock()`).
pub(super) unsafe fn riscv64_thread_vector_save(thread: *mut Thread, status: ExtensionStatus) {
    debug_assert!(!thread.is_null());
    debug_assert!(feature::has_vector());

    match status {
        ExtensionStatus::Dirty => {
            // The hardware state is dirty, save the old state.
            // SAFETY: Caller guarantees `thread` is valid and uniquely owns its vector arch state;
            // raw-pointer field projection avoids creating `&mut ArchThread` while a `&Thread`
            // reference may be live.
            unsafe {
                let arch = thread_arch(thread);
                riscv64_vector_save(&raw mut (*arch).vector_state);

                // Record that this thread has modified the state and will need to restore it
                // from now on out on every context switch.
                (*arch).vector_dirty = true;
            }
        }
        // These three states means the thread didn't modify the state, so do not
        // write anything back.
        ExtensionStatus::Initial => {
            // The old thread has the initial zeroed state.
        }
        ExtensionStatus::Clean => {
            // The old thread has some valid state loaded, but it didn't modify it.
        }
        ExtensionStatus::Off => {
            // We currently leave vector enabled on all the time, so we should never
            // get this state.
            panic!(
                "riscv context switch: Vector registers were disabled during context switch: sstatus.vs {:?}",
                status
            );
        }
    }
}

/// Restores the vector state to hardware from the thread passed in. status should hold what
/// is in the sstatus.vs bits as an optimization to avoid re-reading sstatus any more
/// than necessary.
///
/// # Safety
///
/// - Interrupts must be disabled on the calling hart (`arch_ints_disabled()`), and the vector
///   extension must be present (`feature::has_vector()`).
/// - `thread` must point to a live [`Thread`] with shared access to its vector state (holding
///   `thread.lock()`).
pub(super) unsafe fn riscv64_thread_vector_restore(thread: *const Thread, status: ExtensionStatus) {
    debug_assert!(!thread.is_null());
    debug_assert!(feature::has_vector());

    // SAFETY: Caller guarantees `thread` is valid; raw-pointer field projection avoids creating
    // `&ArchThread` over the full arch struct.
    let arch = unsafe { thread_arch_const(thread) };
    // SAFETY: Caller guarantees `thread` is valid and `arch` points to its `ArchThread`.
    let vector_dirty = unsafe { (*arch).vector_dirty };
    if vector_dirty {
        // Restore the state from the new thread
        // SAFETY: `riscv64_vector_restore` loads the vector register file from
        // `(*arch).vector_state`, and the CSR updates touch only the VS field of this hart's
        // `sstatus`.
        unsafe {
            riscv64_vector_restore(&raw const (*arch).vector_state);

            // Set the vector hardware state to clean.  These stay as csrc/csrs rather
            // than an SSTATUS read-modify-write so that the bits hardware owns -- vs
            // itself, and the derived sd -- cannot be clobbered in between.
            riscv64_csr_clear::<RISCV64_CSR_SSTATUS>(RISCV64_CSR_SSTATUS_VS_MASK);
            riscv64_csr_set::<RISCV64_CSR_SSTATUS>(RISCV64_CSR_SSTATUS_VS_CLEAN);
        }
    } else if status != ExtensionStatus::Initial {
        // Zero the state of the vector unit if it currently is known to have something other
        // than the initial state loaded.
        // SAFETY: `riscv64_vector_zero` writes only the vector register file, and the CSR
        // updates touch only the VS field of this hart's `sstatus`.
        unsafe {
            riscv64_vector_zero();

            // Set the vector hardware state to initial
            riscv64_csr_clear::<RISCV64_CSR_SSTATUS>(RISCV64_CSR_SSTATUS_VS_MASK);
            riscv64_csr_set::<RISCV64_CSR_SSTATUS>(RISCV64_CSR_SSTATUS_VS_INITIAL);
        }
    } else {
        // thread does not have dirty state and vector state == INITIAL
        // The old vector hardware should have the initial state here and we didn't reset it
        // so we should still be in the initial state.
        debug_assert_eq!(status, ExtensionStatus::Initial);
    }
}

#[cfg(ktest)]
/// Tests for RISC-V 64 vector state management and VLMAX computation.
#[unittest::suite(name = "riscv64_vector")]
mod tests {
    use super::super::arch::{
        RISCV64_CSR_SSTATUS, RISCV64_CSR_SSTATUS_VS_INITIAL, RISCV64_CSR_SSTATUS_VS_MASK,
        RISCV64_CSR_VTYPE_VILL, riscv64_csr_clear, riscv64_csr_read, riscv64_csr_set,
    };
    use super::super::thread::Riscv64VectorState;
    use super::{riscv64_vector_restore, riscv64_vector_save, riscv64_vlmax};
    use unittest::{assert_eq, assert_true};

    /// Test VLMAX calculation for valid SEW and LMUL combinations.
    #[test]
    fn test_vlmax_calculation() {
        // vlenb = 16 (VLEN = 128 bits = 16 bytes).
        // If vlenb is 0 in test environment, riscv64_vlmax returns None.
        let vlenb = super::feature::vlenb();
        if vlenb == 16 {
            // SEW = 8 (0b000), LMUL = 1 (0b000) => 128 / 8 * 1 = 16
            assert_true!(riscv64_vlmax(0b000_000) == Some(16));
            // SEW = 16 (0b001), LMUL = 1 (0b000) => 128 / 16 * 1 = 8
            assert_true!(riscv64_vlmax(0b001_000) == Some(8));
            // SEW = 32 (0b010), LMUL = 1 (0b000) => 128 / 32 * 1 = 4
            assert_true!(riscv64_vlmax(0b010_000) == Some(4));
            // SEW = 64 (0b011), LMUL = 1 (0b000) => 128 / 64 * 1 = 2
            assert_true!(riscv64_vlmax(0b011_000) == Some(2));
            // SEW = 32 (0b010), LMUL = 2 (0b001) => 4 * 2 = 8
            assert_true!(riscv64_vlmax(0b010_001) == Some(8));
            // SEW = 32 (0b010), LMUL = 4 (0b010) => 4 * 4 = 16
            assert_true!(riscv64_vlmax(0b010_010) == Some(16));
            // SEW = 32 (0b010), LMUL = 8 (0b011) => 4 * 8 = 32
            assert_true!(riscv64_vlmax(0b010_011) == Some(32));
        }
    }

    /// Test that riscv64_vector_restore preserves 64-bit CSRs including vtype.vill.
    #[test]
    fn test_vector_restore_preserves_vill() {
        if super::feature::has_vector() {
            // SEW = 16, LMUL = 1, vill = 0 (VLMAX = 8 for vlenb = 16, keeping
            // vl = 4 and vstart = 2 in range while exercising non-zero low vtype bits).
            const VALID_VTYPE: u64 = 0b001_000;

            // Keep stack usage small (two 544-byte buffers) by reusing a single
            // `scratch` buffer across both cases and clearing it between restore
            // and save so a no-op save cannot false-pass.
            // SAFETY: `Riscv64VectorState` is a plain C register-file struct
            // (`zx_riscv64_thread_state_vector_regs_t`) where all-zeros is valid.
            let mut saved: Riscv64VectorState = unsafe { core::mem::zeroed() };
            // SAFETY: Same as above.
            let mut scratch: Riscv64VectorState = unsafe { core::mem::zeroed() };
            scratch.v[0].contents[0] = 0x5a;
            scratch.vcsr = 0x3;
            scratch.vstart = 2;
            scratch.vl = 4;
            scratch.vtype = VALID_VTYPE;

            let (valid_v0, valid_vcsr, valid_vstart, valid_vl, valid_vtype);
            let (vill_vtype, vill_vl);

            {
                let _irq_guard = crate::arch_rs::InterruptDisableGuard::new();
                // SAFETY: Interrupts are disabled so no context switch can observe
                // or clobber this hart's vector state, `feature::has_vector()` is
                // true, `saved` and `scratch` are valid `Riscv64VectorState`
                // buffers, and all-zeros is a valid bit pattern for `write_bytes`.
                unsafe {
                    let orig_vs =
                        riscv64_csr_read::<RISCV64_CSR_SSTATUS>() & RISCV64_CSR_SSTATUS_VS_MASK;
                    riscv64_csr_set::<RISCV64_CSR_SSTATUS>(RISCV64_CSR_SSTATUS_VS_INITIAL);
                    riscv64_vector_save(&raw mut saved);

                    riscv64_vector_restore(&raw const scratch);
                    core::ptr::write_bytes(&raw mut scratch, 0, 1);
                    riscv64_vector_save(&raw mut scratch);
                    valid_v0 = scratch.v[0].contents[0];
                    valid_vcsr = scratch.vcsr;
                    valid_vstart = scratch.vstart;
                    valid_vl = scratch.vl;
                    valid_vtype = scratch.vtype;

                    core::ptr::write_bytes(&raw mut scratch, 0, 1);
                    scratch.vtype = RISCV64_CSR_VTYPE_VILL;
                    riscv64_vector_restore(&raw const scratch);
                    core::ptr::write_bytes(&raw mut scratch, 0, 1);
                    scratch.vl = u64::MAX;
                    riscv64_vector_save(&raw mut scratch);
                    vill_vtype = scratch.vtype;
                    vill_vl = scratch.vl;

                    riscv64_vector_restore(&raw const saved);
                    riscv64_csr_clear::<RISCV64_CSR_SSTATUS>(RISCV64_CSR_SSTATUS_VS_MASK);
                    riscv64_csr_set::<RISCV64_CSR_SSTATUS>(orig_vs);
                }
            }

            assert_eq!(valid_v0, 0x5a);
            assert_eq!(valid_vcsr, 0x3);
            assert_eq!(valid_vstart, 2);
            assert_eq!(valid_vl, 4);
            assert_eq!(valid_vtype, VALID_VTYPE);

            assert_eq!(vill_vtype, RISCV64_CSR_VTYPE_VILL);
            assert_eq!(vill_vl, 0);
        }
    }
}
