// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Sequences which test what the SMMUv3 driver does when two things happen at once.
//!
//! As `v2/test_interleavings.rs`: the host tests have one thread, and what a second thread
//! would do in the middle of an operation is done at a chosen point inside it, on the same
//! thread (`RustSmmuV3Harness::inject`, and `host_env`'s "Test hooks").

use debug::dprintf;
use zx_status::Status;

use super::test_model::{InjectedV3, RustSmmuV3Harness, TestPoint};
use crate::arm_smmu::common::constants::{IOMMU_FLAG_PERM_READ, IOMMU_FLAG_PERM_WRITE, PAGE_SIZE};
use crate::arm_smmu::common::test_model::SmmuUnderTest;
use crate::arm_smmu::common::test_model::sequences::{seq_check, seq_check_eq, seq_try};

const RW: u32 = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;

/// `SMMU_IDR0`.
const REG_IDR0: u64 = 0x0;

/// A device faults while memory is being pinned for it.
///
/// `map` looks at the BTI's mode, makes the mapping and the PMT without the BTI's lock, and
/// looks again before the PMT becomes one of the BTI's. A fault whose event is handled in
/// between, at either of two moments, must make the pin fail and leave nothing mapped.
pub fn run_v3_interleaved_fault_during_pin(sut: &mut RustSmmuV3Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] V3InterleavedFaultDuringPin\n", sut.backend_name());
    const SID: u16 = 0x57;
    for point in ["v3.map.mode_observed", "v3.map.pmt_created"] {
        sut.reset_default("enforced");
        seq_check_eq!(sut.create_smmu(), Ok(()));
        let bti = seq_try!(sut.create_bti(SID as u64));
        sut.inject(TestPoint::Named(point), 0, InjectedV3::StreamFault(SID));
        seq_check_eq!(
            sut.bti_map_contiguous(bti, 0x8000_0000, 2, 0, 2 * PAGE_SIZE, RW, true).err(),
            Some(Status::BAD_STATE)
        );
        seq_check!(sut.injected_all_done());
        seq_check!(sut.bti_in_fault_state(bti));
        seq_check!(sut.verify_invariants());

        // Released, the same pin succeeds, and is the only thing mapped.
        sut.bti_release_quarantine(bti);
        let pmt = seq_try!(sut.bti_map_contiguous(bti, 0x8000_0000, 2, 0, 2 * PAGE_SIZE, RW, true));
        seq_check!(sut.verify_invariants());
        sut.pmt_unpin_and_drop(pmt);
        sut.drop_bti(bti);
        sut.destroy_smmu();
        seq_check!(!sut.has_hazard());
        seq_check_eq!(sut.pmm_allocated_page_count(), 0);
    }
    true
}

/// A device faults, and its BTI's quarantine is released, just before memory is pinned.
///
/// Both happen after `map` has looked at the BTI's mode and before it has made anything. The
/// mode is back where `map` saw it, and the pin goes ahead: it is a pin made after the release.
/// (A release cannot happen any later in a pin than this: it needs `pmt_lock`, which `map` holds
/// from here on.)
pub fn run_v3_interleaved_fault_and_release_before_pin(sut: &mut RustSmmuV3Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] V3InterleavedFaultAndReleaseBeforePin\n", sut.backend_name());
    const SID: u16 = 0x58;
    let point = TestPoint::Named("v3.map.mode_observed");
    sut.reset_default("enforced");
    seq_check_eq!(sut.create_smmu(), Ok(()));
    let bti = seq_try!(sut.create_bti(SID as u64));
    sut.inject(point, 0, InjectedV3::StreamFault(SID));
    sut.inject(point, 0, InjectedV3::ReleaseQuarantine(bti));
    let pmt = seq_try!(sut.bti_map_contiguous(bti, 0x8000_0000, 2, 0, 2 * PAGE_SIZE, RW, true));
    seq_check!(sut.injected_all_done());
    seq_check!(!sut.bti_in_fault_state(bti));
    seq_check!(sut.verify_invariants());
    let addr = seq_try!(sut.pmt_query_address(pmt, 0, PAGE_SIZE as usize));
    seq_check!(sut.translate_dma(u32::from(SID), addr.device_vaddr, RW).is_ok());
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
    true
}

// Two BTIs, the second with two pins and in its fault state; then, at `point` inside the
// transition (`preparing` selects `prepare_power_off` vs `reinit_after_power_on`), the second
// BTI's quarantine is released and one of its pins is unpinned. Afterwards (and after a power
// cycle, if `preparing` is true) the BTI must be out of its fault state, the pin which stayed
// must translate, and (in enforced mode) the one which went must not.
fn release_and_unpin_during(
    sut: &mut RustSmmuV3Harness,
    mode: &str,
    point: TestPoint,
    preparing: bool,
) -> bool {
    const SIDS: [u16; 2] = [0x61, 0x62];
    sut.reset_default(mode);
    seq_check_eq!(sut.create_smmu(), Ok(()));
    let first = seq_try!(sut.create_bti(SIDS[0] as u64));
    let second = seq_try!(sut.create_bti(SIDS[1] as u64));
    let mut pmts = [None; 2];
    let mut iovas = [0u64; 2];
    for (i, slot) in pmts.iter_mut().enumerate() {
        let base_pa = 0x8000_0000 + (i as u64) * 0x10_0000;
        let pmt = seq_try!(sut.bti_map_contiguous(second, base_pa, 2, 0, 2 * PAGE_SIZE, RW, true));
        let addr = seq_try!(sut.pmt_query_address(pmt, 0, PAGE_SIZE as usize));
        iovas[i] = addr.device_vaddr;
        *slot = Some(pmt);
    }
    if mode == "enforced" {
        seq_check!(sut.inject_stream_fault(u32::from(SIDS[1])));
        seq_check!(sut.bti_in_fault_state(second));
    } else {
        // In passthru mode a stream cannot DMA-fault while bypassing, so leak an extra PMT to put
        // `second` into `BtiMode::Fault` so `ReleaseQuarantine(second)` genuinely rewrites its STE
        // back to bypass (`0b100`) while commands are dropped.
        let leak_pmt =
            seq_try!(sut.bti_map_contiguous(second, 0x8020_0000, 2, 0, 2 * PAGE_SIZE, RW, true));
        sut.pmt_leak_and_drop(leak_pmt);
        seq_check!(sut.bti_in_fault_state(second));
    }
    seq_check!(sut.verify_invariants());

    if !preparing {
        seq_check_eq!(sut.prepare_power_off(), Ok(()));
        sut.hw_power_off();
        sut.hw_power_on();
    }
    sut.inject(point, 0, InjectedV3::ReleaseQuarantine(second));
    sut.inject(point, 0, InjectedV3::UnpinAndClose(pmts[0].take().expect("still held")));
    if preparing {
        seq_check_eq!(sut.prepare_power_off(), Ok(()));
        seq_check!(sut.injected_all_done());
        seq_check!(sut.verify_invariants());
        sut.hw_power_off();
        sut.hw_power_on();
        seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
    } else {
        seq_check_eq!(sut.reinit_after_power_on(), Ok(()));
        seq_check!(sut.injected_all_done());
    }
    seq_check!(sut.verify_invariants());
    seq_check!(!sut.bti_in_fault_state(first));
    seq_check!(!sut.bti_in_fault_state(second));
    seq_check!(sut.translate_dma(u32::from(SIDS[1]), iovas[1], RW).is_ok());
    if mode == "enforced" {
        seq_check!(!sut.translate_dma(u32::from(SIDS[1]), iovas[0], RW).is_ok());
        // And its faults are heard as before.
        seq_check!(sut.inject_stream_fault(u32::from(SIDS[1])));
        seq_check!(sut.bti_in_fault_state(second));
        sut.bti_release_quarantine(second);
    } else {
        seq_check!(sut.translate_dma(u32::from(SIDS[0]), iovas[1], RW).is_ok());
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
    true
}

/// A quarantine is released and memory unpinned while the SMMU is being prepared for
/// power-off, after translation has stopped and commands have started to be dropped.
///
/// What the BTI's holder does then changes memory only: the tables, and the BTI's stream table
/// entries. Nothing is invalidated, and nothing needs to be, since the hardware holds nothing
/// cached. When the power is back, the hardware does what memory says.
pub fn run_v3_interleaved_bti_operations_during_prepare_power_off(
    sut: &mut RustSmmuV3Harness,
) -> bool {
    dprintf!(INFO, "[Backend: {}] V3InterleavedBtiOperationsDuringPrepare\n", sut.backend_name());
    let point = TestPoint::Named("v3.prepare_power_off.commands_dropped");
    for mode in ["enforced", "passthru"] {
        seq_check!(release_and_unpin_during(sut, mode, point, true));
    }
    true
}

/// A quarantine is released and memory unpinned while the SMMU is being re-initialized after
/// power-on: after the hardware has been made to abort everything, as its ID registers are
/// read, and before it is programmed.
///
/// As during the preparation: memory only, and the hardware is then programmed from memory.
pub fn run_v3_interleaved_bti_operations_during_reinit(sut: &mut RustSmmuV3Harness) -> bool {
    dprintf!(INFO, "[Backend: {}] V3InterleavedBtiOperationsDuringReinit\n", sut.backend_name());
    for mode in ["enforced", "passthru"] {
        let point = TestPoint::Mmio { paddr: sut.reg_paddr(REG_IDR0), write: false };
        seq_check!(release_and_unpin_during(sut, mode, point, false));
    }
    true
}
