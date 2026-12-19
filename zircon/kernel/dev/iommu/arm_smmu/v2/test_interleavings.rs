// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Sequences which test what the SMMUv2 driver does when two things happen at once.
//!
//! The host tests have one thread. Here, what a second thread or another CPU's interrupt
//! handler would do in the middle of an operation is done at a chosen point inside it, on the
//! same thread (`RustSmmuV2Harness::inject`, and `host_env`'s "Test hooks"). Each sequence is
//! one interleaving which the driver's locking or ordering was designed for, made to happen.
//! They find nothing nobody thought of: that takes real concurrency.
//!
//! The interrupt handler and the fault worker are also run separately here
//! (`take_context_fault`, `run_fault_worker`), with other operations between the two, which is
//! the simplest interleaving of all and needs no injection.

use debug::dprintf;

use super::test_model::{Injected, RustSmmuV2Harness, SmmuV2UnderTest, TestPoint};
use crate::arm_smmu::common::constants::{IOMMU_FLAG_PERM_READ, IOMMU_FLAG_PERM_WRITE, PAGE_SIZE};
use crate::arm_smmu::common::test_model::SmmuUnderTest;
use crate::arm_smmu::common::test_model::sequences::{seq_check, seq_check_eq, seq_try};

const RW: u32 = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;

/// A BTI is closed between its fault interrupt being taken and the fault worker running.
///
/// Closing waits for the interrupt to be dealt with (`in_flight`), which is the worker's job,
/// so the worker runs while the close sleeps. By then the bank is no longer the BTI's: the
/// worker leaves it alone, and says that it is done. The close then finishes, and the bank
/// goes back to the pool with nothing recorded in it.
pub fn run_interleaved_close_before_fault_worker(sut: &mut RustSmmuV2Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] InterleavedCloseBeforeFaultWorker\n", sut.backend_name());
    const SID: u16 = 0x51;
    for mode in ["enforced", "passthru"] {
        sut.reset_default(mode);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let bti = seq_try!(sut.create_bti(SID as u64));
        let Some(cb) = sut.context_for_stream(u32::from(SID)) else {
            return false;
        };

        seq_check!(sut.take_context_fault(SID));
        // Taken, and not dealt with: the BTI knows nothing of it yet.
        seq_check!(!sut.bti_in_fault_state(bti));
        seq_check!(sut.hw.context_line_masked(cb));

        // The close waits, and the worker runs while it does.
        sut.inject(TestPoint::Sleep, 0, Injected::RunFaultWorker);
        sut.drop_bti(bti);
        seq_check!(sut.injected_all_done());
        seq_check!(sut.is_context_fault_status_cleared(cb));
        seq_check!(sut.verify_invariants());

        // The next BTI to be given the bank is as new, and its own faults are reported.
        let next = seq_try!(sut.create_bti(SID as u64));
        seq_check_eq!(sut.context_for_stream(u32::from(SID)), Some(cb));
        seq_check!(!sut.bti_in_fault_state(next));
        seq_check!(sut.inject_stream_fault(u32::from(SID)));
        seq_check!(sut.bti_in_fault_state(next));
        sut.bti_release_quarantine(next);
        seq_check!(sut.verify_invariants());
        sut.drop_bti(next);
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }
    true
}

/// A quarantine is released between a fault interrupt being taken and the fault worker
/// running.
///
/// The BTI is not in its fault state yet, so the release has nothing to release, and it is no
/// answer to a fault nobody has been told of: it leaves the bank's fault status and its
/// interrupt alone. The worker then finds the fault and puts the BTI into its fault state, as
/// if the fault had come just after the release. (As the SMMUv3 driver does: its release
/// leaves a waiting event record alone.) A release after that is a release.
pub fn run_interleaved_release_before_fault_worker(sut: &mut RustSmmuV2Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] InterleavedReleaseBeforeFaultWorker\n", sut.backend_name());
    const SID: u16 = 0x52;
    for mode in ["enforced", "passthru"] {
        sut.reset_default(mode);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let bti = seq_try!(sut.create_bti(SID as u64));
        let Some(cb) = sut.context_for_stream(u32::from(SID)) else {
            return false;
        };
        let pmt = seq_try!(sut.bti_map_contiguous(bti, 0x8000_0000, 2, 0, 2 * PAGE_SIZE, RW, true));

        seq_check!(sut.take_context_fault(SID));
        sut.bti_release_quarantine(bti);
        seq_check!(!sut.bti_in_fault_state(bti));
        // The fault is still there for the worker, and its line is as the handler left it.
        seq_check!(!sut.is_context_fault_status_cleared(cb));
        seq_check!(sut.hw.context_line_masked(cb));
        sut.run_fault_worker();
        seq_check!(sut.bti_in_fault_state(bti));
        seq_check!(sut.is_context_fault_status_cleared(cb));
        seq_check!(!sut.is_context_fault_irq_enabled(cb));
        seq_check!(sut.verify_invariants());

        // Now there is something to release, and the line is listened to again.
        sut.bti_release_quarantine(bti);
        seq_check!(!sut.bti_in_fault_state(bti));
        seq_check!(!sut.hw.context_line_masked(cb));
        seq_check!(sut.is_context_fault_irq_enabled(cb));
        seq_check!(sut.verify_invariants());

        // A fault after that is a fault.
        seq_check!(sut.inject_stream_fault(u32::from(SID)));
        seq_check!(sut.bti_in_fault_state(bti));
        seq_check!(sut.verify_invariants());

        sut.pmt_unpin_and_drop(pmt);
        sut.bti_release_quarantine(bti);
        sut.drop_bti(bti);
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }
    true
}

/// A pin is leaked between a fault interrupt being taken and the fault worker running.
///
/// The leak puts the BTI into its fault state by itself. In `"passthru"` mode that rewrites the
/// bank registers and clears the latched fault so the worker finds nothing recorded; in
/// `"enforced"` mode `set_mode_locked` returns early on `BtiMode::Fault` and the worker still
/// consumes `FSR`. Either way, the worker must not take that as a reason to listen to the bank's
/// interrupt again: the BTI is in its fault state, where the device may go on faulting for as
/// long as it likes and nobody wants to hear of it.
pub fn run_interleaved_leak_before_fault_worker(sut: &mut RustSmmuV2Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] InterleavedLeakBeforeFaultWorker\n", sut.backend_name());
    const SID: u16 = 0x53;
    for mode in ["enforced", "passthru"] {
        sut.reset_default(mode);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let bti = seq_try!(sut.create_bti(SID as u64));
        let Some(cb) = sut.context_for_stream(u32::from(SID)) else {
            return false;
        };
        let pmt = seq_try!(sut.bti_map_contiguous(bti, 0x8000_0000, 2, 0, 2 * PAGE_SIZE, RW, true));

        seq_check!(sut.take_context_fault(SID));
        sut.pmt_leak_and_drop(pmt);
        seq_check!(sut.bti_in_fault_state(bti));
        sut.run_fault_worker();
        seq_check!(sut.bti_in_fault_state(bti));
        seq_check!(!sut.is_context_fault_irq_enabled(cb));
        seq_check!(sut.hw.context_line_masked(cb));
        seq_check!(sut.verify_invariants());

        // Released, it reports faults again.
        sut.bti_release_quarantine(bti);
        seq_check!(!sut.bti_in_fault_state(bti));
        seq_check!(sut.inject_stream_fault(u32::from(SID)));
        seq_check!(sut.bti_in_fault_state(bti));
        sut.bti_release_quarantine(bti);
        seq_check!(sut.verify_invariants());
        sut.drop_bti(bti);
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }
    true
}

/// `SMMU_CBn_SCTLR`, in a context bank's page.
const CB_SCTLR: u64 = 0x0;
/// `SMMU_CBn_TTBR0`, in a context bank's page.
const CB_TTBR0: u64 = 0x20;
/// `SMMU_TLBIALLNSNH`, in global register space 0.
const GR0_TLBIALLNSNH: u64 = 0x68;

/// A quarantine is released while the SMMU is being prepared for power-off.
///
/// `prepare_power_off` stops the streams, then the context banks one BTI at a time, then empties
/// the TLB. A BTI's holder can release its quarantine at any moment of that: the release goes
/// to the hardware for as long as the BTI's bank is still in use, and to the register shadow
/// alone after that, and either way the hardware ends up faulting everything, the shadow agrees
/// with it, and after the power has gone and come back the BTI is out of its fault state and
/// working. Tried at three moments: as each BTI's bank is stopped (so once before and once
/// after the released BTI's own), and at the TLB flush which follows.
pub fn run_interleaved_release_during_prepare_power_off(sut: &mut RustSmmuV2Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] InterleavedReleaseDuringPreparePowerOff\n", sut.backend_name());
    const SIDS: [u16; 2] = [0x61, 0x62];
    for mode in ["enforced", "passthru"] {
        for moment in 0..3 {
            sut.reset_default(mode);
            seq_check_eq!(sut.create_smmu(), Ok(()));
            let first = seq_try!(sut.create_bti(SIDS[0] as u64));
            let second = seq_try!(sut.create_bti(SIDS[1] as u64));
            let (Some(cb_first), Some(cb_second)) = (
                sut.context_for_stream(u32::from(SIDS[0])),
                sut.context_for_stream(u32::from(SIDS[1])),
            ) else {
                return false;
            };
            let pmt = seq_try!(sut.bti_map_contiguous(
                second,
                0x8000_0000,
                2,
                0,
                2 * PAGE_SIZE,
                RW,
                true,
            ));
            let addr = seq_try!(sut.pmt_query_address(pmt, 0, PAGE_SIZE as usize));
            // The second BTI's device faults, and its holder is about to say it has it in hand.
            seq_check!(sut.inject_stream_fault(u32::from(SIDS[1])));
            seq_check!(sut.bti_in_fault_state(second));
            seq_check!(sut.verify_invariants());

            let point = match moment {
                0 => {
                    TestPoint::Mmio { paddr: sut.hw.cb_reg_paddr(cb_first, CB_SCTLR), write: true }
                }
                1 => {
                    TestPoint::Mmio { paddr: sut.hw.cb_reg_paddr(cb_second, CB_SCTLR), write: true }
                }
                _ => TestPoint::Mmio { paddr: sut.hw.gr0_reg_paddr(GR0_TLBIALLNSNH), write: true },
            };
            // (At its own bank's stop the release would need the lock the stop holds: the
            // other BTI's is released there instead, which is what a second thread could do.)
            let released = if moment == 1 { first } else { second };
            if moment == 1 {
                sut.bti_release_quarantine(second);
                seq_check!(sut.inject_stream_fault(u32::from(SIDS[0])));
                seq_check!(sut.bti_in_fault_state(first));
            }
            sut.inject(point, 0, Injected::ReleaseQuarantine(released));
            seq_check_eq!(sut.prepare_power_off(), Ok(()));
            seq_check!(sut.injected_all_done());
            seq_check!(!sut.bti_in_fault_state(released));
            // Nothing gets through, and the shadow is what the hardware holds.
            seq_check!(sut.verify_invariants());

            sut.hw_power_off();
            sut.hw_power_on();
            seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
            seq_check!(sut.verify_invariants());
            seq_check!(!sut.bti_in_fault_state(first));
            seq_check!(!sut.bti_in_fault_state(second));
            seq_check!(sut.translate_dma(u32::from(SIDS[1]), addr.device_vaddr, RW).is_ok());
            if mode == "passthru" {
                seq_check!(sut.translate_dma(u32::from(SIDS[0]), addr.device_vaddr, RW).is_ok());
            }
            // And both report faults as before.
            for (sid, bti) in [(SIDS[0], first), (SIDS[1], second)] {
                seq_check!(sut.inject_stream_fault(u32::from(sid)));
                seq_check!(sut.bti_in_fault_state(bti));
                sut.bti_release_quarantine(bti);
            }
            seq_check!(sut.verify_invariants());

            sut.pmt_unpin_and_drop(pmt);
            sut.drop_bti(first);
            sut.drop_bti(second);
            sut.destroy_smmu();
            seq_check!(!sut.has_hazard());
            seq_check_eq!(sut.pmm_allocated_page_count(), 0);
        }
    }
    true
}

/// Memory is unpinned while the SMMU is being reinitialized after power-on.
///
/// `reinit_after_power_on` writes the global registers, empties the TLB, and then gives each
/// BTI its context bank and its streams back, one BTI at a time. A BTI's holder can unpin at
/// any moment of that. Before the BTI's turn, the unpin changes its tables and the shadow, its
/// invalidation is dropped, and that is safe only because the bank is not enabled in the
/// hardware until its turn comes; after its turn the unpin is an ordinary one. Either way no
/// stream may reach the unpinned pages afterwards. Tried at the TLB flush (before every BTI's
/// turn) and as each BTI's bank is given back (before or after the other's).
pub fn run_interleaved_unpin_during_reinit(sut: &mut RustSmmuV2Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] InterleavedUnpinDuringReinit\n", sut.backend_name());
    const SIDS: [u16; 2] = [0x63, 0x64];
    for moment in 0..3 {
        sut.reset_default("enforced");
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let first = seq_try!(sut.create_bti(SIDS[0] as u64));
        let second = seq_try!(sut.create_bti(SIDS[1] as u64));
        let (Some(cb_first), Some(cb_second)) = (
            sut.context_for_stream(u32::from(SIDS[0])),
            sut.context_for_stream(u32::from(SIDS[1])),
        ) else {
            return false;
        };
        // Two pins each: one goes during the reinitialization, one stays.
        let mut pmts = [None; 4];
        let mut iovas = [0u64; 4];
        for (i, slot) in pmts.iter_mut().enumerate() {
            let bti = if i < 2 { first } else { second };
            let base_pa = 0x8000_0000 + (i as u64) * 0x10_0000;
            let pmt = seq_try!(sut.bti_map_contiguous(bti, base_pa, 2, 0, 2 * PAGE_SIZE, RW, true));
            let addr = seq_try!(sut.pmt_query_address(pmt, 0, PAGE_SIZE as usize));
            iovas[i] = addr.device_vaddr;
            *slot = Some(pmt);
        }
        seq_check!(sut.verify_invariants());
        seq_check_eq!(sut.prepare_power_off(), Ok(()));
        sut.hw_power_off();
        sut.hw_power_on();

        // Whose pin goes, and when. (A BTI's own turn holds its lock, which its unpin needs:
        // at one BTI's turn it is the other's pin which goes.)
        let (point, gone) = match moment {
            0 => (TestPoint::Mmio { paddr: sut.hw.gr0_reg_paddr(GR0_TLBIALLNSNH), write: true }, 0),
            1 => {
                (TestPoint::Mmio { paddr: sut.hw.cb_reg_paddr(cb_first, CB_TTBR0), write: true }, 2)
            }
            _ => (
                TestPoint::Mmio { paddr: sut.hw.cb_reg_paddr(cb_second, CB_TTBR0), write: true },
                0,
            ),
        };
        sut.inject(point, 0, Injected::UnpinAndClose(pmts[gone].take().expect("still held")));
        seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
        seq_check!(sut.injected_all_done());
        seq_check!(sut.verify_invariants());

        for (i, iova) in iovas.iter().enumerate() {
            let sid = if i < 2 { SIDS[0] } else { SIDS[1] };
            seq_check_eq!(sut.translate_dma(u32::from(sid), *iova, RW).is_ok(), i != gone);
        }
        seq_check!(sut.verify_invariants());

        for pmt in pmts.into_iter().flatten() {
            sut.pmt_unpin_and_drop(pmt);
        }
        sut.drop_bti(first);
        sut.drop_bti(second);
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }
    true
}
