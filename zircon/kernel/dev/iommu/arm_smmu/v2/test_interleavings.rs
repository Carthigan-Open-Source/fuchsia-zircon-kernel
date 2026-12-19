// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Sequences which test what the SMMUv2 driver does when two things happen at once.
//!
//! Most sequences here run on one thread, injecting what a second thread or another CPU's
//! interrupt handler would do at a chosen point inside an operation (`RustSmmuV2Harness::inject`,
//! and `host_env`'s "Test hooks"). Sequences that need genuine multi-thread lock contention or
//! blocking waits (such as `run_interleaved_concurrent_fault_lock_and_in_flight`) drive multiple
//! cooperatively scheduled threads via `host_env::run_concurrently`. Each sequence targets a
//! specific interleaving the driver's locking or ordering was designed for.
//!
//! The interrupt handler and the fault worker are also run separately here
//! (`take_context_fault`, `run_fault_worker`), with other operations between the two, which is
//! the simplest interleaving of all and needs no injection.

use core::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use debug::dprintf;

use super::test_model::{Injected, RustSmmuV2Harness, SmmuV2UnderTest, TestPoint};
use crate::arm_smmu::common::constants::{IOMMU_FLAG_PERM_READ, IOMMU_FLAG_PERM_WRITE, PAGE_SIZE};
use crate::arm_smmu::common::env::SmmuEnv;
use crate::arm_smmu::common::host_env;
use crate::arm_smmu::common::test_model::SmmuUnderTest;
use crate::arm_smmu::common::test_model::concurrent::{MtHarness, MtPowerStep};
use crate::arm_smmu::common::test_model::sequences::{seq_check, seq_check_eq, seq_try};

const RW: u32 = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;

fn wait_until(flag: &AtomicBool, label: &str) {
    let mut spins = 0u32;
    while !flag.load(Ordering::Acquire) {
        spins += 1;
        assert!(spins < 10_000, "timed out waiting for {label}");
        SmmuEnv::host_yield_thread();
    }
}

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
        seq_check!(sut.hw().context_line_masked(cb));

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
        seq_check!(sut.hw().context_line_masked(cb));
        sut.run_fault_worker();
        seq_check!(sut.bti_in_fault_state(bti));
        seq_check!(sut.is_context_fault_status_cleared(cb));
        seq_check!(!sut.is_context_fault_irq_enabled(cb));
        seq_check!(sut.verify_invariants());

        // Now there is something to release, and the line is listened to again.
        sut.bti_release_quarantine(bti);
        seq_check!(!sut.bti_in_fault_state(bti));
        seq_check!(!sut.hw().context_line_masked(cb));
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
        seq_check!(sut.hw().context_line_masked(cb));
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
                0 => TestPoint::Mmio {
                    paddr: sut.hw().cb_reg_paddr(cb_first, CB_SCTLR),
                    write: true,
                },
                1 => TestPoint::Mmio {
                    paddr: sut.hw().cb_reg_paddr(cb_second, CB_SCTLR),
                    write: true,
                },
                _ => {
                    TestPoint::Mmio { paddr: sut.hw().gr0_reg_paddr(GR0_TLBIALLNSNH), write: true }
                }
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
            0 => {
                (TestPoint::Mmio { paddr: sut.hw().gr0_reg_paddr(GR0_TLBIALLNSNH), write: true }, 0)
            }
            1 => (
                TestPoint::Mmio { paddr: sut.hw().cb_reg_paddr(cb_first, CB_TTBR0), write: true },
                2,
            ),
            _ => (
                TestPoint::Mmio { paddr: sut.hw().cb_reg_paddr(cb_second, CB_TTBR0), write: true },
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

/// A second fault is taken while the fault worker is finishing with the first.
///
/// The worker has put the BTI into its fault state and let go of the BTI. At that moment the
/// BTI's holder releases the quarantine, which listens to the bank's interrupt again, and the
/// device faults again: a second interrupt of the same bank, taken before the worker has said
/// that it is done with the first. The worker must not then say that nothing is in flight: a
/// BTI being shut down would stop waiting, with a delivery still to come. It goes round again
/// instead and delivers the second fault.
pub fn run_interleaved_second_fault_during_delivery(sut: &mut RustSmmuV2Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] InterleavedSecondFaultDuringDelivery\n", sut.backend_name());
    const SID: u16 = 0x54;
    let delivered = TestPoint::Named("v2.fault_worker.delivered");
    let next = TestPoint::Named("v2.fault_worker.next");
    for mode in ["enforced", "passthru"] {
        sut.reset_default(mode);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let Ok(bti) = sut.create_bti(SID as u64) else {
            return false;
        };
        let Some(cb) = sut.context_for_stream(u32::from(SID)) else {
            return false;
        };

        seq_check!(sut.take_context_fault(SID));
        sut.inject(delivered, 0, Injected::ReleaseQuarantine(bti));
        sut.inject(delivered, 0, Injected::ContextFault(SID));
        // The worker's second time round (its first is the one which is under way by then).
        sut.inject(next, 1, Injected::ExpectInterruptInFlight(cb));
        sut.run_fault_worker();
        seq_check!(sut.injected_all_done());
        seq_check!(!sut.has_hazard());
        // The second fault was delivered: the BTI is in its fault state again, and nothing is
        // left over.
        seq_check!(sut.bti_in_fault_state(bti));
        seq_check!(sut.is_context_fault_status_cleared(cb));
        seq_check!(sut.verify_invariants());

        // Nothing is in flight now, so this does not wait.
        sut.drop_bti(bti);
        seq_check!(sut.verify_invariants());
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }
    true
}

/// A quarantine is released as the fault worker finishes delivering the fault.
///
/// The worker has put the BTI into its fault state and has not yet said that it is done. The
/// release must listen to the bank's interrupt again all the same: the worker is finished with
/// the bank and the BTI, and nothing else will. (It once returned early, seeing an interrupt
/// in flight, and the BTI could then not report a fault until its next release.)
pub fn run_interleaved_release_as_delivery_ends(sut: &mut RustSmmuV2Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] InterleavedReleaseAsDeliveryEnds\n", sut.backend_name());
    const SID: u16 = 0x55;
    for mode in ["enforced", "passthru"] {
        sut.reset_default(mode);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let Ok(bti) = sut.create_bti(SID as u64) else {
            return false;
        };
        let Some(cb) = sut.context_for_stream(u32::from(SID)) else {
            return false;
        };

        seq_check!(sut.take_context_fault(SID));
        sut.inject(
            TestPoint::Named("v2.fault_worker.delivered"),
            0,
            Injected::ReleaseQuarantine(bti),
        );
        sut.run_fault_worker();
        seq_check!(sut.injected_all_done());
        seq_check!(!sut.bti_in_fault_state(bti));
        seq_check!(!sut.hw().context_line_masked(cb));
        seq_check!(sut.is_context_fault_irq_enabled(cb));
        seq_check!(sut.verify_invariants());
        // And the next fault is heard.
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

/// A quarantine is released while a faulted BTI is being closed.
///
/// The close has set `zero_handles`, taken the bank's interrupt away from the BTI, and is waiting
/// for an interrupt which is in flight. A direct `release_quarantine` call arriving in that window
/// must return early without leaving `BtiMode::Fault`, reprogramming a closing passthru BTI back
/// to live bypass DMA, or listening to the bank's interrupt again.
pub fn run_interleaved_release_during_close(sut: &mut RustSmmuV2Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] InterleavedReleaseDuringClose\n", sut.backend_name());
    const SID: u16 = 0x56;
    for mode in ["enforced", "passthru"] {
        sut.reset_default(mode);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let bti = seq_try!(sut.create_bti(SID as u64));
        let Some(cb) = sut.context_for_stream(u32::from(SID)) else {
            return false;
        };

        // Put the BTI into `BtiMode::Fault` first, then force-trigger the context IRQ handler so
        // an interrupt is in flight on an already-faulted BTI (modelling a GIC delivery that raced
        // with masking).
        seq_check!(sut.inject_stream_fault(u32::from(SID)));
        seq_check!(sut.bti_in_fault_state(bti));
        seq_check!(sut.hw().force_context_irq_handler_only(cb));

        // While the close waits: the release (which must be a no-op because `zero_handles` is
        // already set), a check that the closing BTI stayed in `BtiMode::Fault`, and then the
        // worker which ends the wait.
        sut.inject(TestPoint::Sleep, 0, Injected::ReleaseQuarantine(bti));
        let bti_check = sut.bti_ref(bti).expect("bti is open").clone();
        crate::arm_smmu::common::SmmuEnv::host_add_test_hook(
            TestPoint::Sleep,
            0,
            "closing faulted BTI stays faulted after release_quarantine",
            std::boxed::Box::new(move || {
                assert!(
                    bti_check.in_fault_state(),
                    "release_quarantine moved closing faulted BTI out of Fault mode"
                );
            }),
        );
        sut.inject(TestPoint::Sleep, 0, Injected::RunFaultWorker);
        sut.drop_bti(bti);
        seq_check!(sut.injected_all_done());
        seq_check!(sut.hw().context_line_masked(cb));
        seq_check!(!sut.is_context_fault_irq_enabled(cb));
        seq_check!(sut.is_context_fault_status_cleared(cb));
        seq_check!(sut.verify_invariants());

        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }
    true
}

/// A device faults while memory is being pinned for it.
///
/// `map` looks at the BTI's mode, makes the mapping and the PMT without the BTI's lock, and
/// looks again before the PMT becomes one of the BTI's. A fault which arrives in between, at
/// either of two moments, must make the pin fail and leave nothing mapped: a BTI in its fault
/// state has no new pins, and its device gets at nothing.
pub fn run_interleaved_fault_during_pin(sut: &mut RustSmmuV2Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] InterleavedFaultDuringPin\n", sut.backend_name());
    const SID: u16 = 0x57;
    for mode in ["enforced", "passthru"] {
        for point in ["v2.map.mode_observed", "v2.map.pmt_created"] {
            sut.reset_default(mode);
            seq_check_eq!(sut.create_smmu(), Ok(()));
            let Ok(bti) = sut.create_bti(SID as u64) else {
                return false;
            };
            sut.inject(TestPoint::Named(point), 0, Injected::ContextFault(SID));
            sut.inject(TestPoint::Named(point), 0, Injected::RunFaultWorker);
            seq_check_eq!(
                sut.bti_map_contiguous(bti, 0x8000_0000, 2, 0, 2 * PAGE_SIZE, RW, true).err(),
                Some(zx_status::Status::BAD_STATE)
            );
            seq_check!(sut.injected_all_done());
            seq_check!(sut.bti_in_fault_state(bti));
            seq_check!(sut.verify_invariants());

            // Released, the same pin succeeds, and is the only thing mapped.
            sut.bti_release_quarantine(bti);
            let Ok(pmt) = sut.bti_map_contiguous(bti, 0x8000_0000, 2, 0, 2 * PAGE_SIZE, RW, true)
            else {
                return false;
            };
            seq_check!(sut.verify_invariants());
            sut.pmt_unpin_and_drop(pmt);
            sut.drop_bti(bti);
            sut.destroy_smmu();
            seq_check!(!sut.has_hazard());
            seq_check_eq!(sut.pmm_allocated_page_count(), 0);
        }
    }
    true
}

/// A device faults, and its BTI's quarantine is released, just before memory is pinned.
///
/// Both happen after `map` has looked at the BTI's mode and before it has made anything. The
/// mode is back where `map` saw it, and the pin goes ahead: it is a pin made after the release,
/// which is allowed. (A release cannot happen any later in a pin than this: it needs the lock
/// `map` holds from here on.)
pub fn run_interleaved_fault_and_release_before_pin(sut: &mut RustSmmuV2Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] InterleavedFaultAndReleaseBeforePin\n", sut.backend_name());
    const SID: u16 = 0x58;
    let point = TestPoint::Named("v2.map.mode_observed");
    for mode in ["enforced", "passthru"] {
        sut.reset_default(mode);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let Ok(bti) = sut.create_bti(SID as u64) else {
            return false;
        };
        sut.inject(point, 0, Injected::ContextFault(SID));
        sut.inject(point, 0, Injected::RunFaultWorker);
        sut.inject(point, 0, Injected::ReleaseQuarantine(bti));
        let Ok(pmt) = sut.bti_map_contiguous(bti, 0x8000_0000, 2, 0, 2 * PAGE_SIZE, RW, true)
        else {
            return false;
        };
        seq_check!(sut.injected_all_done());
        seq_check!(!sut.bti_in_fault_state(bti));
        seq_check!(sut.verify_invariants());
        let Ok(addr) = sut.pmt_query_address(pmt, 0, PAGE_SIZE as usize) else {
            return false;
        };
        seq_check_eq!(sut.translate_dma(u32::from(SID), addr.device_vaddr, RW).is_ok(), true);
        // And its faults are still heard.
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

/// A context fault latched on a lower-numbered context bank (`cb_first`, bank `0`) before
/// `prepare_power_off` whose IRQ was not delivered before `prepare_power_off` masked all IRQ
/// lines and cleared `irq_live`.
///
/// While `prepare_power_off`'s `drain_context_faults()` is mid-scan delivering `cb_second`
/// (bank `1`), an attempted IRQ trigger on `cb_first` observes that the line is already masked;
/// `power_stop_bank` then harvests `cb_first`'s latched fault so both BTIs preserve their `Fault`
/// state across power-off and re-initialization.
pub fn run_interleaved_fault_during_power_off_drain(sut: &mut RustSmmuV2Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] InterleavedFaultDuringPowerOffDrain\n", sut.backend_name());
    const SIDS: [u16; 2] = [0x59, 0x5a];
    for mode in ["enforced", "passthru"] {
        sut.reset_default(mode);
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let (Ok(first), Ok(second)) =
            (sut.create_bti(SIDS[0] as u64), sut.create_bti(SIDS[1] as u64))
        else {
            return false;
        };
        let (Some(cb_first), Some(cb_second)) = (
            sut.context_for_stream(u32::from(SIDS[0])),
            sut.context_for_stream(u32::from(SIDS[1])),
        ) else {
            return false;
        };
        seq_check!(cb_first < cb_second);

        // Bank `cb_second` has already had its interrupt handler run (`pending == true`). Bank
        // `cb_first` latched a fault before the streams were stopped; because `prepare_power_off`
        // masks all context IRQ lines and clears `irq_live` before `drain_context_faults()`,
        // triggering `irq_first` mid-drain is suppressed (returns `false`) and `power_stop_bank`
        // harvests `cb_first`'s latched fault instead.
        seq_check!(sut.take_context_fault(SIDS[1]));
        sut.hw().latch_context_fault(cb_first as usize, 0x2, 0xbad0_0000, 0x1, SIDS[0]);
        let irq_first = sut.base_context_irq_num() + cb_first;
        crate::arm_smmu::common::SmmuEnv::host_add_test_hook(
            TestPoint::Named("v2.fault_worker.delivered"),
            0,
            "context IRQ on bank 0 already masked during power-off drain",
            std::boxed::Box::new(move || {
                assert!(!crate::arm_smmu::common::SmmuEnv::host_interrupt_mock_trigger_handler(
                    irq_first
                ));
            }),
        );

        seq_check_eq!(sut.prepare_power_off(), Ok(()));
        {
            let Some(smmu) = sut.smmu_ref() else {
                return false;
            };
            seq_check!(!smmu.host_context_irq_in_flight(cb_first));
            seq_check!(!smmu.host_context_irq_in_flight(cb_second));
        }
        seq_check!(sut.injected_all_done());
        sut.spec_mut().set_bti_fault_by_stream_id(u32::from(SIDS[0]), true);
        sut.spec_mut().set_bti_fault_by_stream_id(u32::from(SIDS[1]), true);
        seq_check!(sut.bti_in_fault_state(first));
        seq_check!(sut.bti_in_fault_state(second));
        seq_check!(sut.verify_invariants());

        sut.hw_power_off();
        sut.hw_power_on();
        seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
        seq_check!(sut.bti_in_fault_state(first));
        seq_check!(sut.bti_in_fault_state(second));
        seq_check!(sut.verify_invariants());

        sut.bti_release_quarantine(first);
        sut.bti_release_quarantine(second);
        seq_check!(!sut.bti_in_fault_state(first));
        seq_check!(!sut.bti_in_fault_state(second));
        seq_check!(sut.verify_invariants());

        sut.drop_bti(first);
        sut.drop_bti(second);
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }
    true
}

/// Exercises multi-threaded `fault_lock` contention and `vec.in_flight` / `in_flight_event`
/// synchronization across `fault_worker`, `prepare_power_off`, `shutdown_bti`, and
/// `release_quarantine`.
///
/// Covers two multi-threaded scenarios across seeds and operating modes:
/// 1. `fault_worker` pops a pending context bank and pauses at `"v2.fault_worker.next"` while
///    holding `fault_lock`, and a second thread calls `prepare_power_off()`. `drain_context_faults`
///    blocks on `fault_lock` until `fault_worker` finishes placing the BTI into `Fault` mode, so
///    the fault state survives power-off and re-initialization.
/// 2. `fault_worker` pauses mid-delivery (`"v2.fault_worker.next"` or
///    `"v2.fault_worker.delivered"`) with `vec.in_flight == true` while concurrent threads close
///    the BTI (`shutdown_bti` waiting on `in_flight_event` under `SmmuV2::lock`), call
///    `release_quarantine`, and (for half the seeds) call `prepare_power_off()`, verifying
///    deadlock-free lock ordering, clean context bank recycling, and zero page leaks.
pub fn run_interleaved_concurrent_fault_lock_and_in_flight(sut: &mut RustSmmuV2Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] InterleavedConcurrentFaultLockAndInFlight\n", sut.backend_name());
    const SID_A: u16 = 0x5b;
    const SID_B: u16 = 0x5c;

    // Scenario 1: `fault_lock` contention between `fault_worker` and `prepare_power_off` +
    // immediate `power_off`. Without `fault_lock`, `prepare_power_off` would finish and power off
    // the SMMU while `fault_worker` is paused at `"v2.fault_worker.next"` before reading `FSR`.
    for mode in ["enforced", "passthru"] {
        for seed in 1..=4u64 {
            sut.reset_default(mode);
            seq_check_eq!(sut.create_smmu(), Ok(()));
            let Ok(bti) = sut.create_bti(SID_A as u64) else {
                return false;
            };

            host_env::set_work_has_own_thread(true);
            seq_check!(sut.take_context_fault(SID_A));
            seq_check!(!sut.bti_in_fault_state(bti));

            let worker_in_fault_lock = Arc::new(AtomicBool::new(false));
            let worker_in_fault_lock_hook = worker_in_fault_lock.clone();
            host_env::add_send_test_hook(
                TestPoint::Named("v2.fault_worker.next"),
                0,
                "pause fault_worker under fault_lock before prepare_power_off",
                std::boxed::Box::new(move || {
                    worker_in_fault_lock_hook.store(true, Ordering::Release);
                    SmmuEnv::host_yield_thread();
                }),
            );

            let prepare_ok = Arc::new(AtomicBool::new(false));
            let prepare_ok_out = prepare_ok.clone();
            let waiter = worker_in_fault_lock.clone();
            let mut power = sut.mt_power();
            sut.hw().activate();
            let _ = host_env::run_concurrently(
                seed,
                std::vec![
                    std::boxed::Box::new(|| {
                        host_env::run_deferred_work_as_worker();
                    }),
                    std::boxed::Box::new(move || {
                        wait_until(&waiter, "v2.fault_worker.next");
                        let ok = power(MtPowerStep::Prepare) && power(MtPowerStep::Off);
                        prepare_ok_out.store(ok, Ordering::Release);
                    }),
                ],
            );
            sut.hw().deactivate();
            host_env::set_work_has_own_thread(false);
            host_env::clear_test_hooks();

            sut.spec_mut().set_bti_fault_by_stream_id(u32::from(SID_A), true);
            seq_check!(worker_in_fault_lock.load(Ordering::Acquire));
            seq_check!(prepare_ok.load(Ordering::Acquire));
            seq_check!(sut.bti_in_fault_state(bti));
            seq_check!(sut.hw().first_unmasked_line().is_none());
            seq_check!(!sut.has_hazard());

            sut.hw_power_on();
            seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
            seq_check!(sut.bti_in_fault_state(bti));
            seq_check!(sut.verify_invariants());

            sut.bti_release_quarantine(bti);
            seq_check!(!sut.bti_in_fault_state(bti));
            seq_check!(sut.verify_invariants());

            sut.drop_bti(bti);
            sut.destroy_smmu();
            seq_check!(!sut.has_hazard());
            seq_check_eq!(sut.pmm_allocated_page_count(), 0);
        }
    }

    // Scenario 2: `vec.in_flight` + `in_flight_event` across `fault_worker`, `shutdown_bti`,
    // `release_quarantine`, and (for seeds 5..=8) `prepare_power_off`.
    for mode in ["enforced", "passthru"] {
        for seed in 1..=8u64 {
            let point = if seed % 2 == 0 {
                TestPoint::Named("v2.fault_worker.next")
            } else {
                TestPoint::Named("v2.fault_worker.delivered")
            };
            let with_power_off = seed > 4;

            sut.reset_default(mode);
            seq_check_eq!(sut.create_smmu(), Ok(()));
            let Ok(bti) = sut.create_bti(SID_B as u64) else {
                return false;
            };
            let Some(cb) = sut.context_for_stream(u32::from(SID_B)) else {
                return false;
            };
            if mode == "enforced" {
                let Ok(pmt) = sut.bti_map_contiguous(bti, 0x8000_0000, 1, 0, PAGE_SIZE, RW, true)
                else {
                    return false;
                };
                sut.pmt_close(pmt);
            }

            let Some(bti_close) = sut.mt_take_bti(bti) else {
                return false;
            };
            let bti_release = bti_close.clone();

            host_env::set_work_has_own_thread(true);
            seq_check!(sut.take_context_fault(SID_B));

            let worker_mid_delivery = Arc::new(AtomicBool::new(false));
            let worker_mid_hook = worker_mid_delivery.clone();
            host_env::add_send_test_hook(
                point,
                0,
                "pause fault_worker with vec.in_flight set",
                std::boxed::Box::new(move || {
                    worker_mid_hook.store(true, Ordering::Release);
                    SmmuEnv::host_yield_thread();
                }),
            );

            let w_close = worker_mid_delivery.clone();
            let w_release = worker_mid_delivery.clone();
            let power_ok = Arc::new(AtomicBool::new(!with_power_off));
            let mut tasks: std::vec::Vec<std::boxed::Box<dyn FnOnce() + Send>> = std::vec![
                std::boxed::Box::new(|| {
                    host_env::run_deferred_work_as_worker();
                }),
                std::boxed::Box::new(move || {
                    wait_until(&w_close, "fault_worker mid-delivery (close)");
                    bti_close.on_dispatcher_zero_handles();
                    drop(bti_close);
                }),
                std::boxed::Box::new(move || {
                    wait_until(&w_release, "fault_worker mid-delivery (release)");
                    bti_release.release_quarantine();
                    drop(bti_release);
                }),
            ];
            if with_power_off {
                let w_power = worker_mid_delivery.clone();
                let power_ok_out = power_ok.clone();
                let mut power = sut.mt_power();
                tasks.push(std::boxed::Box::new(move || {
                    wait_until(&w_power, "fault_worker mid-delivery (power)");
                    let ok = power(MtPowerStep::Prepare) && power(MtPowerStep::Off);
                    power_ok_out.store(ok, Ordering::Release);
                }));
            }

            sut.hw().activate();
            let _ = host_env::run_concurrently(seed, tasks);
            sut.hw().deactivate();
            host_env::set_work_has_own_thread(false);
            host_env::clear_test_hooks();

            sut.spec_mut().on_bti_release_quarantine(bti.0);
            sut.spec_mut().on_bti_zero_handles(bti.0);
            sut.spec_mut().on_bti_dropped(bti.0);
            seq_check!(worker_mid_delivery.load(Ordering::Acquire));
            seq_check!(power_ok.load(Ordering::Acquire));

            if with_power_off {
                sut.hw_power_on();
                seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
            }
            seq_check!(sut.is_context_fault_status_cleared(cb));
            seq_check!(sut.verify_invariants());

            // Reuse the recycled context bank with a fresh BTI to prove no stale `pending` or
            // `in_flight` state survived teardown.
            let Ok(reused) = sut.create_bti((SID_B + 1) as u64) else {
                return false;
            };
            seq_check_eq!(sut.context_for_stream(u32::from(SID_B + 1)), Some(cb));
            seq_check!(!sut.bti_in_fault_state(reused));
            let Ok(pmt2) = sut.bti_map_contiguous(reused, 0x8010_0000, 1, 0, PAGE_SIZE, RW, true)
            else {
                return false;
            };
            let Ok(addr2) = sut.pmt_query_address(pmt2, 0, PAGE_SIZE as usize) else {
                return false;
            };
            seq_check!(sut.translate_dma(u32::from(SID_B + 1), addr2.device_vaddr, RW).is_ok());
            sut.pmt_unpin_and_drop(pmt2);
            sut.drop_bti(reused);
            sut.destroy_smmu();
            seq_check!(!sut.has_hazard());
            seq_check_eq!(sut.pmm_allocated_page_count(), 0);
        }
    }
    true
}
