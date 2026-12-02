// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Native Rust unit tests for the ARM SMMUv2 driver components.
//!
//! Like `arm_smmu/unit_tests.rs`, this module is shared between the standalone host test binary
//! and the in-kernel `#[cfg(ktest)]` suite, so tests return `bool` rather than panicking.
//!
//! Covers:
//! 1. `SmrValue` stream-matching construction, intersection, containment, and iteration.
//! 2. `StreamMatchRegGroup` lockdown, adoption, context-bank binding, invalidation, and teardown.
//! 3. `ContextBank` lockdown, mode transitions, adoption (32-bit, Ext32Bit, 64-bit), fault IRQ
//!    toggling, and ASID/VA TLB invalidation.
//! 4. `define_smmu_reg!` 32-bit/64-bit/indexed register bitfields, `RSVDZ_MASK`, and metadata.
//! 5. `SmmuV2Bti` orphan and quarantine end-of-life transitions and warning emission.

use debug::dprintf;
#[cfg(ktest)]
use fbl::RefPtr;
use zx_status::Status;

use super::context_bank::{INVALIDATE_ALL_PAGE_COUNT_THRESHOLD, UNUSED_ASID};
use super::registers::{
    Cba2rVa64, CbarType, ClientPd, ExidEnable, FieldDesc, S2crPrivCfg, S2crType, SmmuMmio, Stalld,
    TcrIps, TcrIrg0, TcrOrg0, TcrSh0, TcrTg0, TcrTg1, gr0, gr1, s1cbr, s2cbr,
};
use super::{
    AddrMode, Bitmask128, BtiMode, ContextBank, SmmuController, SmmuParams, SmrValue,
    StreamMatchRegGroup, addr_mode_to_string, arm_cbar_type_to_string, arm_s2cr_type_to_string,
    arm_smmu_mode_to_string, bti_mode_to_string, smr_intersects,
};
#[cfg(ktest)]
use super::{SmmuV2, SmmuV2Bti};
use crate::arm_smmu::common::{
    ArmSmmuMode, DEFAULT_TCR_T0SZ, DeviceAspace, PAGE_SIZE, TlbInvalidator,
};
#[cfg(ktest)]
use crate::arm_smmu::common::{
    BtiPageLeakReason, IOMMU_FLAG_PERM_READ, IOMMU_FLAG_PERM_WRITE, RequireContiguousMapping,
    SmmuPinnedVmo, ZX_MAX_NAME_LEN,
};
#[cfg(ktest)]
use crate::iommu::{
    CapturedQuarantineWarning, start_capturing_quarantine_warnings_for_test,
    take_captured_quarantine_warning_for_test,
};
#[cfg(ktest)]
use crate::vm::pinned_vm_object::PinnedVmObject;
#[cfg(ktest)]
use crate::vm::vm_object_paged::VmObjectPaged;

// Lightweight boolean assertion macros for the in-kernel `#[ktest]` harness, where panicking on failure is undesirable.
macro_rules! check {
    ($cond:expr) => {
        if !($cond) {
            dprintf!(INFO, "UNIT TEST FAILURE at {}:{}: {}\n", file!(), line!(), stringify!($cond));
            return false;
        }
    };
}

macro_rules! check_eq {
    ($left:expr, $right:expr) => {
        match (&($left), &($right)) {
            (left_val, right_val) => {
                if !(*left_val == *right_val) {
                    dprintf!(
                        INFO,
                        "UNIT TEST FAILURE at {}:{}: {} != {}\n",
                        file!(),
                        line!(),
                        stringify!($left),
                        stringify!($right)
                    );
                    return false;
                }
            }
        }
    };
}

// ============================================================================
// 1. `SmrValue` and `SmrValueIter` Unit Tests
// ============================================================================

/// Tests `SmrValue` construction, raw value preservation, boundary Stream IDs (`0x7fff` vs
/// `0x8000`), intersection, containment, stream counting, and `SmrValueIter` iteration.
pub fn test_smr_value_and_iter() -> bool {
    dprintf!(INFO, "[Backend: Rust->Rust] SmrValueAndIter\n");

    // Default invalid sentinel (`0x7fff_ffff`): extracting mask/id.
    let def = SmrValue::default_invalid();
    check_eq!(def, SmrValue::default());
    check_eq!(def.value(), 0x7fff_ffff);
    check_eq!(def.id(), 0x7fff);
    check_eq!(def.mask(), 0x7fff);

    // The raw value is preserved: bits in `id` that are masked by `mask` are kept as given (so
    // `value()` round-trips a `bti_id` or `SMR` register), and are only cleared when computing the
    // first matched Stream ID / iterating.
    let raw = SmrValue::new(0x00ff, 0x000f);
    check_eq!(raw.id(), 0x00ff);
    check_eq!(raw.mask(), 0x000f);
    check_eq!(raw.num_streams(), 16);
    check_eq!(raw.value(), (0x000fu32 << 16) | 0x00ffu32);
    check_eq!(raw.first_stream_id(), 0x00f0);
    check_eq!(
        SmrValue::from_bti_id(0x000f_00ff, SmrValue::FULL_VALID_MASK).map(|v| v.value()),
        Ok(0x000f_00ff)
    );
    // Values which differ only in masked `id` bits match the same streams.
    check!(raw.intersects(SmrValue::new(0x00f0, 0x000f)));
    check!(raw.contains(0x00f0) && raw.contains(0x00ff) && !raw.contains(0x0100));
    let mut raw_count = 0u16;
    for sid in raw {
        check_eq!(sid, 0x00f0 + raw_count);
        raw_count += 1;
    }
    check_eq!(raw_count, 16);
    // The default sentinel wildcards every bit, and so matches every 15-bit Stream ID.
    check_eq!(def.first_stream_id(), 0);
    check_eq!(def.iter().count(), 0x8000);
    check_eq!(def.iter().last(), Some(0x7fff));

    // `from_bti_id` boundary checks against `FULL_VALID_MASK` (`0x7fff_7fff`) and narrower masks.
    check!(SmrValue::from_bti_id(0x7fff, SmrValue::FULL_VALID_MASK).is_ok());
    check_eq!(SmrValue::from_bti_id(0x8000, SmrValue::FULL_VALID_MASK), Err(Status::INVALID_ARGS));
    check_eq!(
        SmrValue::from_bti_id(0x8000_0000, SmrValue::FULL_VALID_MASK),
        Err(Status::INVALID_ARGS)
    );
    check_eq!(
        SmrValue::from_bti_id(1u64 << 32, SmrValue::FULL_VALID_MASK),
        Err(Status::INVALID_ARGS)
    );
    // Narrower hardware mask (e.g. 10-bit stream IDs `0x03ff_03ff`):
    let mask_10bit: u32 = 0x03ff_03ff;
    check!(SmrValue::from_bti_id(0x03ff, mask_10bit).is_ok());
    check_eq!(SmrValue::from_bti_id(0x0400, mask_10bit), Err(Status::INVALID_ARGS));

    // `from_smr_reg` construction (the `VALID` bit is dropped, masked `id` bits are preserved).
    let mut smr_reg = gr0::Smr::from_value(0);
    smr_reg.set_valid(1).set_id(0x0123).set_mask(0x0003);
    let from_reg = SmrValue::from_smr_reg(smr_reg, SmrValue::FULL_VALID_MASK);
    check_eq!(from_reg.id(), 0x0123);
    check_eq!(from_reg.first_stream_id(), 0x0120);
    check_eq!(from_reg.mask(), 0x0003);
    check_eq!(from_reg.num_streams(), 4);

    // Intersection and containment.
    let exact_10 = SmrValue::new(0x0010, 0x0000);
    let exact_11 = SmrValue::new(0x0011, 0x0000);
    let masked_10_13 = SmrValue::new(0x0010, 0x0003); // {0x10, 0x11, 0x12, 0x13}
    let masked_10_12 = SmrValue::new(0x0010, 0x0002); // {0x10, 0x12}
    let masked_10_11 = SmrValue::new(0x0010, 0x0001); // {0x10, 0x11}
    let masked_20_23 = SmrValue::new(0x0020, 0x0003); // {0x20, 0x21, 0x22, 0x23}

    check!(!exact_10.intersects(exact_11));
    check!(!smr_intersects(exact_10.value(), exact_11.value()));
    check!(exact_10.contains(0x0010));
    check!(!exact_10.contains(0x0011));

    check!(masked_10_13.intersects(exact_11));
    check!(exact_11.intersects(masked_10_13));
    check!(smr_intersects(masked_10_13.value(), exact_11.value()));
    check!(masked_10_13.contains(0x0010));
    check!(masked_10_13.contains(0x0011));
    check!(masked_10_13.contains(0x0012));
    check!(masked_10_13.contains(0x0013));
    check!(!masked_10_13.contains(0x0014));

    // Overlapping masks with non-subset relationship (`{0x10, 0x11}` vs `{0x10, 0x12}` intersect
    // at `0x10`).
    check!(masked_10_11.intersects(masked_10_12));
    check!(!masked_10_13.intersects(masked_20_23));

    // `SmrValueIter` over an exact Stream ID (`mask == 0`).
    let mut iter_exact = exact_10.iter();
    check_eq!(iter_exact.next(), Some(0x0010));
    check_eq!(iter_exact.next(), None);

    // `SmrValueIter` over a non-contiguous mask (`id = 0x0200, mask = 0x0105`, wildcard bits 0, 2,
    // and 8 -> 8 stream IDs in strictly ascending order).
    let non_contig = SmrValue::new(0x0205, 0x0105);
    check_eq!(non_contig.id(), 0x0205);
    check_eq!(non_contig.first_stream_id(), 0x0200);
    check_eq!(non_contig.num_streams(), 8);
    let expected_sids: [u16; 8] = [0x0200, 0x0201, 0x0204, 0x0205, 0x0300, 0x0301, 0x0304, 0x0305];
    let mut count = 0usize;
    for sid in non_contig {
        check!(count < expected_sids.len());
        check_eq!(sid, expected_sids[count]);
        check!(non_contig.contains(sid));
        count += 1;
    }
    check_eq!(count, expected_sids.len());

    // `SmrValueIter` at the upper 15-bit boundary (`0x7ffe..=0x7fff`) must terminate cleanly
    // without wrapping around.
    let top_pair = SmrValue::new(0x7ffe, 0x0001);
    let mut top_iter = top_pair.iter();
    check_eq!(top_iter.next(), Some(0x7ffe));
    check_eq!(top_iter.next(), Some(0x7fff));
    check_eq!(top_iter.next(), None);

    let max_single = SmrValue::new(0x7fff, 0x0000);
    let mut max_iter = max_single.iter();
    check_eq!(max_iter.next(), Some(0x7fff));
    check_eq!(max_iter.next(), None);

    true
}

// ============================================================================
// 2. `StreamMatchRegGroup` Unit Tests
// ============================================================================

/// Test guard that ensures `StreamMatchRegGroup::disable` runs even if a `check!` returns early.
struct TestSmrg(fbl::UniquePtr<StreamMatchRegGroup>);

impl core::ops::Deref for TestSmrg {
    type Target = StreamMatchRegGroup;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl core::ops::DerefMut for TestSmrg {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for TestSmrg {
    fn drop(&mut self) {
        if !self.0.gr0_base().is_null() {
            self.0.disable();
        }
    }
}

/// Tests `StreamMatchRegGroup` creation, lockdown, adoption (valid `Translation`/`Bypass`/`Fault`
/// vs. invalid `S2crType::Invalid` and out-of-range `cbndx`), `enable_for_context_bank`,
/// `invalidate`, `revalidate`, `disable`, and `disable_at`.
pub fn test_stream_match_reg_group() -> bool {
    dprintf!(INFO, "[Backend: Rust->Rust] StreamMatchRegGroup\n");

    let Ok(mut fake_gr0) = fbl::Array::<u64>::try_new(512) else {
        return false;
    };
    // SAFETY: `fake_gr0` is an 8-byte-aligned 4096-byte heap buffer exclusively owned for the
    // lifetime of `gr0_base`.
    let gr0_base = unsafe { SmmuMmio::from_mut_ptr(fake_gr0.as_mut_ptr(), 4096) };
    let mut avail_smrgs = Bitmask128::new();
    avail_smrgs.set_lowest_n_bits(4);
    avail_smrgs.clear_bit(2); // Mark SMRG #2 unavailable (`ALREADY_BOUND`).
    let mut avail_cbs = Bitmask128::new();
    avail_cbs.set_lowest_n_bits(4);

    let smmu = SmmuParams {
        name: "SMMU@smrg_test",
        op_mode: ArmSmmuMode::Enforced,
        num_smrgs: 4,
        num_cbs: 4,
        available_smrgs: &avail_smrgs,
        available_cbs: &avail_cbs,
        gr0_base,
        gr1_base: SmmuMmio::null(),
        pa_size: TcrIps::Bits48,
        cb0_base: SmmuMmio::null(),
        reg_page_size: 4096,
    };

    let sid = SmrValue::new(0x0123, 0x0003);
    // Index validation: `>= num_smrgs` -> `INVALID_ARGS`, unavailable bit -> `ALREADY_BOUND`.
    check_eq!(
        StreamMatchRegGroup::create_and_lockdown(&smmu, 4, sid).err(),
        Some(Status::INVALID_ARGS)
    );
    check_eq!(
        StreamMatchRegGroup::create_and_lockdown(&smmu, 2, sid).err(),
        Some(Status::ALREADY_BOUND)
    );

    // `create_and_lockdown` disables SMR[0] (`valid = 0, id = 0, mask = 0`) and sets S2CR[0] to
    // `S2crType::Fault`.
    gr0::Smr::from_value(0xffff_ffff).write_at(&gr0_base, 0);
    let Ok(smrg) = StreamMatchRegGroup::create_and_lockdown(&smmu, 0, sid) else {
        return false;
    };
    let mut smrg = TestSmrg(smrg);
    check_eq!(smrg.smrg_ndx(), 0);
    check_eq!(smrg.stream_ids(), sid);
    check_eq!(smrg.mode(), S2crType::Invalid);
    check_eq!(smrg.cb_ndx(), StreamMatchRegGroup::INVALID_CB_NDX);
    check_eq!(gr0::Smr::read_at(&gr0_base, 0).valid(), 0);
    check_eq!(gr0::S2cr::read_at(&gr0_base, 0).s2cr_type(), S2crType::Fault);

    // `enable_for_context_bank(..., 1)` programs S2CR[0] (`Translation`, `cbndx = 1`,
    // `privcfg = 2`) and SMR[0] (`valid = 1`, `id = 0x0123`, written exactly as given,
    // `mask = 0x0003`), reading `SMR[0]` back from hardware to verify it took.
    smrg.enable_for_context_bank(smmu.name, 1);
    check_eq!(smrg.mode(), S2crType::Translation);
    check_eq!(smrg.cb_ndx(), 1);
    let s2cr0 = gr0::S2crType0::from_value(gr0::S2cr::read_at(&gr0_base, 0).reg_value());
    check_eq!(s2cr0.s2cr_type(), S2crType::Translation);
    check_eq!(s2cr0.cbndx(), 1);
    check_eq!(s2cr0.privcfg(), S2crPrivCfg::Unprivileged);
    let smr0 = gr0::Smr::read_at(&gr0_base, 0);
    check_eq!(smr0.valid(), 1);
    check_eq!(smr0.id(), 0x0123);
    check_eq!(smr0.mask(), 0x0003);

    // Direct tests of `smr_matches_written`: masked `ID` bits may differ (e.g. RAZ/WI under an
    // implemented `MASK` bit), whereas any difference in `VALID`, `MASK`, or an unmasked `ID` bit
    // is rejected.
    {
        use super::stream_match_reg::smr_matches_written;
        let mk_smr = |valid: u32, mask: u32, id: u32| {
            let mut s = gr0::Smr::from_value(0);
            s.set_valid(valid).set_mask(mask).set_id(id);
            s
        };
        let wanted = mk_smr(1, 0x0003, 0x0123);
        check!(smr_matches_written(wanted, wanted));
        check!(smr_matches_written(wanted, mk_smr(1, 0x0003, 0x0120)));
        check!(!smr_matches_written(wanted, mk_smr(1, 0x0003, 0x0023)));
        check!(!smr_matches_written(wanted, mk_smr(1, 0x0001, 0x0123)));
        check!(!smr_matches_written(wanted, mk_smr(0, 0x0003, 0x0123)));
    }

    // `invalidate` and `revalidate` toggle `SMR.VALID` while preserving `ID` and `MASK`.
    smrg.invalidate();
    check_eq!(gr0::Smr::read_at(&gr0_base, 0).valid(), 0);
    check_eq!(gr0::Smr::read_at(&gr0_base, 0).id(), 0x0123);
    smrg.revalidate();
    check_eq!(gr0::Smr::read_at(&gr0_base, 0).valid(), 1);

    // `disable` resets registers and internal fields so `Drop` succeeds cleanly.
    smrg.disable();
    check_eq!(smrg.mode(), S2crType::Invalid);
    check_eq!(smrg.cb_ndx(), StreamMatchRegGroup::INVALID_CB_NDX);
    check!(smrg.gr0_base().is_null());
    drop(smrg);

    // `create_and_adopt` tests:
    // 1. Adopting `S2crType::Invalid` -> `Err(Status::BAD_STATE)` with clean Drop.
    gr0::S2cr::from_value(0).set_s2cr_type(S2crType::Invalid).write_at(&gr0_base, 1);
    check_eq!(StreamMatchRegGroup::create_and_adopt(&smmu, 1, sid).err(), Some(Status::BAD_STATE));

    // 2. Adopting `S2crType::Translation` with out-of-range `cbndx = 7 >= num_cbs` ->
    //    `Err(Status::OUT_OF_RANGE)` with clean Drop.
    gr0::S2crType0::from_value(0)
        .set_s2cr_type(S2crType::Translation)
        .set_cbndx(7)
        .write_at(&gr0_base, 1);
    check_eq!(
        StreamMatchRegGroup::create_and_adopt(&smmu, 1, sid).err(),
        Some(Status::OUT_OF_RANGE)
    );

    // 3. Adopting valid `S2crType::Translation` (`cbndx = 2`) and `S2crType::Bypass`.
    gr0::S2crType0::from_value(0)
        .set_s2cr_type(S2crType::Translation)
        .set_cbndx(2)
        .write_at(&gr0_base, 1);
    let Ok(adopted_trans) = StreamMatchRegGroup::create_and_adopt(&smmu, 1, sid) else {
        return false;
    };
    let mut adopted_trans = TestSmrg(adopted_trans);
    check_eq!(adopted_trans.mode(), S2crType::Translation);
    check_eq!(adopted_trans.cb_ndx(), 2);
    adopted_trans.disable();
    drop(adopted_trans);

    gr0::S2cr::from_value(0).set_s2cr_type(S2crType::Bypass).write_at(&gr0_base, 3);
    let Ok(adopted_bypass) = StreamMatchRegGroup::create_and_adopt(&smmu, 3, sid) else {
        return false;
    };
    let mut adopted_bypass = TestSmrg(adopted_bypass);
    check_eq!(adopted_bypass.mode(), S2crType::Bypass);
    check_eq!(adopted_bypass.cb_ndx(), StreamMatchRegGroup::INVALID_CB_NDX);
    adopted_bypass.disable();
    drop(adopted_bypass);

    // `disable_at` static helper (preset `S2CR[3]` to `Bypass` first so the read-back proves
    // `disable_at` actually overwrote `S2CR[3]` with `S2crType::Fault`).
    gr0::Smr::from_value(0).set_valid(1).set_id(0x55).write_at(&gr0_base, 3);
    gr0::S2cr::from_value(0).set_s2cr_type(S2crType::Bypass).write_at(&gr0_base, 3);
    StreamMatchRegGroup::disable_at(&smmu, 3);
    check_eq!(gr0::Smr::read_at(&gr0_base, 3).valid(), 0);
    check_eq!(gr0::S2cr::read_at(&gr0_base, 3).s2cr_type(), S2crType::Fault);

    true
}

/// Host-test helper verifying that [`StreamMatchRegGroup::check_smr_honored`] clears hardware
/// `SMRn` to `0` before panicking when a hardware read-back differs from the shadowed `SMRn`.
#[cfg(not(is_kernel))]
pub fn smr_readback_mismatch_clears_hardware_smr_then_panics() -> bool {
    use super::reg_shadow::{RegShadow, SPACE_GR0};

    let mut fake_gr0 = [0u64; 512];
    // SAFETY: `fake_gr0` is an exclusively owned, 8-byte-aligned 4096-byte buffer in plain RAM
    // with no concurrent aliases; it is declared before `raw_gr0`, `gr0_base`, and `smrg` so it
    // outlives every handle derived from it.
    let raw_gr0 = unsafe { SmmuMmio::from_mut_ptr(fake_gr0.as_mut_ptr(), 4096) };
    let Ok(shadow) = RegShadow::new_boxed() else {
        return false;
    };
    shadow.set_limits(4, 4);
    // SAFETY: `shadow` is an immutable heap `Box` declared before `gr0_base` and `smrg`, so its
    // address remains stable and valid for the entire lifetime of `gr0_base` and `smrg`.
    let gr0_base = unsafe { shadow.hooked(raw_gr0, SPACE_GR0) };
    let mut avail_smrgs = Bitmask128::new();
    avail_smrgs.set_lowest_n_bits(4);
    let mut avail_cbs = Bitmask128::new();
    avail_cbs.set_lowest_n_bits(4);
    let params = SmmuParams {
        name: "SMMU@smr_panic_test",
        op_mode: ArmSmmuMode::Enforced,
        num_smrgs: 4,
        num_cbs: 4,
        available_smrgs: &avail_smrgs,
        available_cbs: &avail_cbs,
        gr0_base,
        gr1_base: SmmuMmio::null(),
        pa_size: TcrIps::Bits48,
        t0sz: DEFAULT_TCR_T0SZ,
        cb0_base: SmmuMmio::null(),
        reg_page_size: 4096,
    };
    let Ok(smrg) =
        StreamMatchRegGroup::create_and_lockdown(&params, 0, SmrValue::new(0x0123, 0x0003))
    else {
        return false;
    };
    let mut smrg = TestSmrg(smrg);
    smrg.enable_for_context_bank(params.name, 1);

    // Simulate hardware treating `ID` bit 8 as RAZ/WI while `RegShadow` retains `0x0123`.
    gr0::Smr::from_value(0).set_valid(1).set_mask(0x0003).set_id(0x0023).write_at(&raw_gr0, 0);
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        smrg.check_smr_honored(params.name);
    }));
    check!(caught.is_err());
    // Hardware `SMR0` must be cleared to `0` *before* panicking so no wrong stream stays live.
    check_eq!(gr0::Smr::read_at(&raw_gr0, 0).reg_value(), 0);

    smrg.disable();
    true
}

// ============================================================================
// 3. `ContextBank` Unit Tests
// ============================================================================

/// Test guard that ensures `ContextBank` transitions to `BtiMode::Shutdown` even if a `check!`
/// returns early.
struct TestCb<'a>(fbl::UniquePtr<ContextBank>, &'a str);

impl core::ops::Deref for TestCb<'_> {
    type Target = ContextBank;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl core::ops::DerefMut for TestCb<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for TestCb<'_> {
    fn drop(&mut self) {
        if self.0.mode() != BtiMode::Shutdown {
            if self.0.mode() == BtiMode::Adopted {
                self.0.release_adopted_for_test();
            } else {
                self.0.set_mode(self.1, BtiMode::Shutdown);
            }
        }
    }
}

/// No-op `TlbInvalidator` used when tearing down a `DeviceAspace` on early test failure.
struct NoopInvalidator;

impl TlbInvalidator for NoopInvalidator {
    fn invalidate(&mut self, _vaddr: u64, _size: u64) {}
}

/// Test guard that ensures `DeviceAspace::free_translation_tables` runs if a `check!` returns
/// early.
struct TestCbAspace(kalloc::Box<DeviceAspace>);

impl core::ops::Deref for TestCbAspace {
    type Target = DeviceAspace;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl core::ops::DerefMut for TestCbAspace {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for TestCbAspace {
    fn drop(&mut self) {
        if self.0.page_cache().in_flight_pages() != 0 || self.0.page_cache().cache_entries() != 0 {
            let mut inval = NoopInvalidator;
            self.0.free_translation_tables(&mut inval);
        }
    }
}

/// Tests `ContextBank` lockdown, mode transitions (`Fault`, `Bypass`, `Translation`, `Shutdown`),
/// fault interrupt toggling, ASID and region TLB invalidations
/// (`INVALIDATE_ALL_PAGE_COUNT_THRESHOLD`), and hardware state adoption across 64-bit, Ext32Bit,
/// and 32-bit addressing modes.
pub fn test_context_bank() -> bool {
    dprintf!(INFO, "[Backend: Rust->Rust] ContextBank\n");

    let Ok(mut fake_regs) = fbl::Array::<u64>::try_new(512 * 6) else {
        return false;
    };
    let base_ptr = fake_regs.as_mut_ptr();
    // SAFETY: `fake_regs` is an 8-byte-aligned 6 * 4096-byte heap buffer exclusively owned for
    // the lifetime of `gr0_base`, `gr1_base`, and `cb0_base`, split into disjoint sub-slices.
    let (gr0_base, gr1_base, cb0_base) = unsafe {
        (
            SmmuMmio::from_mut_ptr(base_ptr, 4096),
            SmmuMmio::from_mut_ptr(base_ptr.byte_add(4096), 4096),
            SmmuMmio::from_mut_ptr(base_ptr.byte_add(8192), 4 * 4096),
        )
    };

    let mut avail_smrgs = Bitmask128::new();
    avail_smrgs.set_lowest_n_bits(4);
    let mut avail_cbs = Bitmask128::new();
    avail_cbs.set_lowest_n_bits(4);
    avail_cbs.clear_bit(3); // Mark CB #3 unavailable.

    let smmu = SmmuParams {
        name: "SMMU@cb_test",
        op_mode: ArmSmmuMode::Disabled,
        num_smrgs: 4,
        num_cbs: 4,
        available_smrgs: &avail_smrgs,
        available_cbs: &avail_cbs,
        gr0_base,
        gr1_base,
        pa_size: TcrIps::Bits48,
        cb0_base,
        reg_page_size: 4096,
    };

    // Index validation: `>= num_cbs` -> `INVALID_ARGS`, unavailable bit -> `ALREADY_BOUND`.
    check_eq!(ContextBank::create_and_lockdown(&smmu, 4).err(), Some(Status::INVALID_ARGS));
    check_eq!(ContextBank::create_and_lockdown(&smmu, 3).err(), Some(Status::ALREADY_BOUND));

    // Pre-populate stale Stage-2 `CBAR`, `CBA2R.MONC`/`VMID16`, stale writable CB registers,
    // an `ACTLR` sentinel, and fault status/syndrome on CB #1 to verify `create_and_lockdown`
    // rewrites the architectural registers cleanly while leaving `ACTLR` untouched.
    use super::context_bank::{
        CBAR_BPSHCFG_NON_SHAREABLE, CBAR_MEMATTR_NO_EFFECT, MAIR_ATTR_NORMAL_WB, TCR2_SEP_UPSTREAM,
    };
    use super::smmu::SmmuV2;
    let cb1_base = smmu.get_cb_base(1);
    let actlr_sentinel: u32 = 0xa5a5_5a5a;
    gr1::Cbar::from_value(0).set_cbar_type(CbarType::S2Translation).write_at(&gr1_base, 1);
    gr1::Cba2r::from_value(0).set_monc(1).set_vmid16(0x1234).write_at(&gr1_base, 1);
    s1cbr::Sctlr::from_value(u32::MAX).write_to(&cb1_base);
    s1cbr::Actlr::from_value(actlr_sentinel).write_to(&cb1_base);
    s1cbr::Tcr64Bit::from_value(u32::MAX).write_to(&cb1_base);
    s1cbr::Tcr2::from_value(u32::MAX).write_to(&cb1_base);
    s1cbr::Mair0::from_value(u32::MAX).write_to(&cb1_base);
    s1cbr::Mair1::from_value(u32::MAX).write_to(&cb1_base);
    s1cbr::ContextidrEae1::from_value(u32::MAX).write_to(&cb1_base);
    s1cbr::Ttbr0_64Bit::from_value(u64::MAX).write_to(&cb1_base);
    s1cbr::Ttbr1_64Bit::from_value(u64::MAX).write_to(&cb1_base);
    gr1::Cbfrsynra::from_value(0xdead_beef).write_at(&gr1_base, 1);
    s1cbr::Far::from_value(0xcafe_babe_1234_5678).write_to(&cb1_base);
    s1cbr::Fsynr0::from_value(0x00ff_0573).write_to(&cb1_base);
    s1cbr::Fsr::from_value(u32::MAX).write_to(&cb1_base);

    let Ok(cb) = ContextBank::create_and_lockdown(&smmu, 1) else {
        return false;
    };
    let mut cb = TestCb(cb, smmu.name);
    check_eq!(cb.cb_ndx(), 1);
    check_eq!(cb.asid(), ContextBank::UPPER_ASID_BITS | 1);
    check_eq!(gr1::Cbar::read_at(&gr1_base, 1).cbar_type(), CbarType::S1TS2Bypass);
    check_eq!(gr1::CbarS1TS2Bypass::read_at(&gr1_base, 1).mem_attr(), CBAR_MEMATTR_NO_EFFECT);
    check_eq!(gr1::CbarS1TS2Bypass::read_at(&gr1_base, 1).bpshcfg(), CBAR_BPSHCFG_NON_SHAREABLE);
    check_eq!(gr1::Cba2r::read_at(&gr1_base, 1).va64(), Cba2rVa64::Va64);
    check_eq!(gr1::Cba2r::read_at(&gr1_base, 1).monc(), 0);
    check_eq!(gr1::Cba2r::read_at(&gr1_base, 1).vmid16(), 0);
    check_eq!(s1cbr::Actlr::read_from(&cb1_base).reg_value(), actlr_sentinel);
    check_eq!(s1cbr::Sctlr::read_from(&cb1_base).hupcf(), 1);
    let tcr = s1cbr::Tcr64Bit::read_from(&cb1_base);
    check_eq!(tcr.t0sz(), DEFAULT_TCR_T0SZ);
    check_eq!(tcr.tg0(), TcrTg0::Granule4KB);
    check_eq!(tcr.sh0(), TcrSh0::InnerShareable);
    check_eq!(tcr.orgn0(), TcrOrg0::WriteBackWriteAllocate);
    check_eq!(tcr.irgn0(), TcrIrg0::WriteBackWriteAllocate);
    check_eq!(tcr.t1sz(), 39);
    check_eq!(tcr.tg1(), TcrTg1::Granule4KB);
    check_eq!(tcr.sh1(), TcrSh0::NonShareable);
    check_eq!(tcr.orgn1(), TcrOrg0::NonCacheable);
    check_eq!(tcr.irgn1(), TcrIrg0::NonCacheable);
    check_eq!(tcr.a1(), 0);
    let tcr2 = s1cbr::Tcr2::read_from(&cb1_base);
    check_eq!(tcr2.pa_size(), TcrIps::Bits48);
    check_eq!(tcr2.as_bit(), 1);
    check_eq!(tcr2.sep(), TCR2_SEP_UPSTREAM);
    check_eq!(tcr2.ha(), 0);
    check_eq!(tcr2.hd(), 0);
    check_eq!(tcr2.tbi0(), 0);
    check_eq!(tcr2.tbi1(), 0);
    check_eq!(tcr2.had0(), 0);
    check_eq!(tcr2.had1(), 0);
    check_eq!(s1cbr::Mair0::read_from(&cb1_base).reg_value(), MAIR_ATTR_NORMAL_WB);
    check_eq!(s1cbr::Mair1::read_from(&cb1_base).reg_value(), 0);
    check_eq!(s1cbr::ContextidrEae1::read_from(&cb1_base).reg_value(), 0);
    check_eq!(s1cbr::Ttbr0_64Bit::read_from(&cb1_base).base_addr_value(), 0);
    check_eq!(s1cbr::Ttbr0_64Bit::read_from(&cb1_base).asid(), UNUSED_ASID as u64);
    check_eq!(s1cbr::Ttbr1_64Bit::read_from(&cb1_base).base_addr_value(), 0);
    check_eq!(s1cbr::Ttbr1_64Bit::read_from(&cb1_base).asid(), UNUSED_ASID as u64);
    check_eq!(gr1::Cbfrsynra::read_at(&gr1_base, 1).reg_value(), 0);
    check_eq!(s1cbr::Far::read_from(&cb1_base).faddr(), 0);
    check_eq!(s1cbr::Fsynr0::read_from(&cb1_base).reg_value(), 0);
    check_eq!(s1cbr::Fsr::read_from(&cb1_base).reg_value(), s1cbr::Fsr::CLEAR_ALL);

    // Verify `SmmuV2::stage1_output_size_from_idr2` clamping and narrower encodings.
    let mut idr2 = gr0::Idr2::from_value(0);
    idr2.set_oas(6);
    check_eq!(SmmuV2::stage1_output_size_from_idr2(idr2), TcrIps::Bits48);
    idr2.set_oas(5);
    check_eq!(SmmuV2::stage1_output_size_from_idr2(idr2), TcrIps::Bits48);
    idr2.set_oas(2);
    check_eq!(SmmuV2::stage1_output_size_from_idr2(idr2), TcrIps::Bits40);

    // Transition to `BtiMode::Fault`, then `BtiMode::Bypass`, then back to `BtiMode::Fault`.
    cb.set_mode(smmu.name, BtiMode::Fault);
    check_eq!(cb.mode(), BtiMode::Fault);
    check_eq!(cb.addr_mode(), AddrMode::Mode64Bit);
    check_eq!(cb.aspace_size(), 0);
    check_eq!(s1cbr::Sctlr::read_from(&cb1_base).m(), 1);
    check_eq!(s1cbr::Sctlr::read_from(&cb1_base).hupcf(), 1);
    check_eq!(s1cbr::Actlr::read_from(&cb1_base).reg_value(), actlr_sentinel);
    check_eq!(s1cbr::Tcr2::read_from(&cb1_base).pa_size(), TcrIps::Bits48);
    check_eq!(s1cbr::Tcr2::read_from(&cb1_base).as_bit(), 1);
    check_eq!(s1cbr::Tcr2::read_from(&cb1_base).sep(), TCR2_SEP_UPSTREAM);
    check_eq!(s1cbr::Mair0::read_from(&cb1_base).reg_value(), MAIR_ATTR_NORMAL_WB);
    check_eq!(s1cbr::Mair1::read_from(&cb1_base).reg_value(), 0);
    check_eq!(s1cbr::ContextidrEae1::read_from(&cb1_base).reg_value(), 0);
    check_eq!(s1cbr::Tcr64Bit::read_from(&cb1_base).epd0(), 1);
    check_eq!(s1cbr::Tcr64Bit::read_from(&cb1_base).epd1(), 1);

    cb.set_mode(smmu.name, BtiMode::Bypass);
    check_eq!(cb.mode(), BtiMode::Bypass);
    check_eq!(cb.aspace_size(), 1u64 << 48);
    check_eq!(gr1::Cbar::read_at(&gr1_base, 1).cbar_type(), CbarType::S1TS2Bypass);
    check_eq!(gr1::CbarS1TS2Bypass::read_at(&gr1_base, 1).mem_attr(), CBAR_MEMATTR_NO_EFFECT);
    check_eq!(gr1::CbarS1TS2Bypass::read_at(&gr1_base, 1).bpshcfg(), CBAR_BPSHCFG_NON_SHAREABLE);
    check_eq!(s1cbr::Sctlr::read_from(&cb1_base).m(), 0);
    check_eq!(s1cbr::Sctlr::read_from(&cb1_base).hupcf(), 1);

    gr1::Cbfrsynra::from_value(0x0055).write_at(&gr1_base, 1);
    s1cbr::Far::from_value(0xfeed_face_0000).write_to(&cb1_base);
    s1cbr::Fsynr0::from_value(0x13).write_to(&cb1_base);
    s1cbr::Fsr::from_value(u32::MAX).write_to(&cb1_base);
    cb.set_mode(smmu.name, BtiMode::Fault);
    check_eq!(cb.mode(), BtiMode::Fault);
    check_eq!(gr1::Cbfrsynra::read_at(&gr1_base, 1).reg_value(), 0);
    check_eq!(s1cbr::Far::read_from(&cb1_base).faddr(), 0);
    check_eq!(s1cbr::Fsynr0::read_from(&cb1_base).reg_value(), 0);
    check_eq!(s1cbr::Fsr::read_from(&cb1_base).reg_value(), s1cbr::Fsr::CLEAR_ALL);

    // Attach a `DeviceAspace` and transition to `BtiMode::Translation`.
    let Ok(aspace) = DeviceAspace::create(0x1000, (1u64 << 48) - 0x1000, 0) else {
        return false;
    };
    let mut aspace = TestCbAspace(aspace);
    cb.attach_aspace(&aspace);
    cb.set_mode(smmu.name, BtiMode::Translation);
    check_eq!(cb.mode(), BtiMode::Translation);
    check_eq!(gr1::Cbar::read_at(&gr1_base, 1).cbar_type(), CbarType::S1TS2Bypass);
    check_eq!(gr1::CbarS1TS2Bypass::read_at(&gr1_base, 1).mem_attr(), CBAR_MEMATTR_NO_EFFECT);
    check_eq!(gr1::CbarS1TS2Bypass::read_at(&gr1_base, 1).bpshcfg(), CBAR_BPSHCFG_NON_SHAREABLE);
    check_eq!(cb.aspace_size(), 1u64 << (64 - DEFAULT_TCR_T0SZ));
    check!(cb.ttbrs()[0].enabled);
    check_eq!(cb.ttbrs()[0].ttbr_paddr, aspace.root_tt_paddr());
    check_eq!(s1cbr::Ttbr0_64Bit::read_from(&cb1_base).base_addr_value(), aspace.root_tt_paddr());
    check_eq!(s1cbr::Ttbr0_64Bit::read_from(&cb1_base).asid(), cb.asid() as u64);
    check_eq!(s1cbr::Tcr64Bit::read_from(&cb1_base).epd0(), 0);
    check_eq!(s1cbr::Tcr64Bit::read_from(&cb1_base).epd1(), 1);
    check_eq!(s1cbr::Sctlr::read_from(&cb1_base).m(), 1);
    check_eq!(s1cbr::Sctlr::read_from(&cb1_base).hupcf(), 1);
    check_eq!(s1cbr::Actlr::read_from(&cb1_base).reg_value(), actlr_sentinel);
    check_eq!(s1cbr::Tcr2::read_from(&cb1_base).pa_size(), TcrIps::Bits48);
    check_eq!(s1cbr::Tcr2::read_from(&cb1_base).as_bit(), 1);
    check_eq!(s1cbr::Tcr2::read_from(&cb1_base).sep(), TCR2_SEP_UPSTREAM);
    check_eq!(s1cbr::Mair0::read_from(&cb1_base).reg_value(), MAIR_ATTR_NORMAL_WB);
    check_eq!(s1cbr::Mair1::read_from(&cb1_base).reg_value(), 0);
    check_eq!(s1cbr::ContextidrEae1::read_from(&cb1_base).reg_value(), 0);

    // Fault interrupt toggling (`SCTLR.CFIE`).
    cb.enable_fault_interrupt();
    check_eq!(s1cbr::Sctlr::read_from(&cb1_base).cfie(), 1);
    cb.disable_fault_interrupt();
    check_eq!(s1cbr::Sctlr::read_from(&cb1_base).cfie(), 0);

    // TLB invalidation by region (below threshold `<= 256` pages uses `TLBIVA`; above threshold
    // `> 256` pages falls back to `TLBIASID`).
    s1cbr::Tlbiasid::from_value(0).write_to(&cb1_base);
    s1cbr::TlbivaAArch64::from_value(0).write_to(&cb1_base);
    let mut inval_op = cb.make_inval_op();
    inval_op.invalidate(0x1234_5000, 2 * PAGE_SIZE);
    let tlbiva = s1cbr::TlbivaAArch64::read_from(&cb1_base);
    check_eq!(tlbiva.asid(), cb.asid() as u64);
    check_eq!(tlbiva.address(), 0x1234_6000);
    check_eq!(s1cbr::Tlbiasid::read_from(&cb1_base).asid(), 0);

    // Region larger than `INVALIDATE_ALL_PAGE_COUNT_THRESHOLD` (257 pages) must issue `TLBIASID`.
    inval_op.invalidate(0x1000_0000, (INVALIDATE_ALL_PAGE_COUNT_THRESHOLD + 1) * PAGE_SIZE);
    check_eq!(s1cbr::Tlbiasid::read_from(&cb1_base).asid(), cb.asid() as u32);

    // Zero-size invalidation via `ContextBankInvalidator` also issues `TLBIASID`.
    s1cbr::Tlbiasid::from_value(0).write_to(&cb1_base);
    aspace.free_translation_tables(&mut inval_op);
    check_eq!(s1cbr::Tlbiasid::read_from(&cb1_base).asid(), cb.asid() as u32);

    // Shut down `cb` cleanly and verify latched fault syndrome/status registers are cleared.
    gr1::Cbfrsynra::from_value(0x0077).write_at(&gr1_base, 1);
    s1cbr::Far::from_value(0x1122_3344_5566_7788).write_to(&cb1_base);
    s1cbr::Fsynr0::from_value(0x31).write_to(&cb1_base);
    s1cbr::Fsr::from_value(u32::MAX).write_to(&cb1_base);
    cb.set_mode(smmu.name, BtiMode::Shutdown);
    check_eq!(cb.mode(), BtiMode::Shutdown);
    check!(cb.gr1_base().is_null());
    check!(cb.cb_base().is_null());
    check_eq!(gr1::Cbfrsynra::read_at(&gr1_base, 1).reg_value(), 0);
    check_eq!(s1cbr::Far::read_from(&cb1_base).faddr(), 0);
    check_eq!(s1cbr::Fsynr0::read_from(&cb1_base).reg_value(), 0);
    check_eq!(s1cbr::Fsr::read_from(&cb1_base).reg_value(), s1cbr::Fsr::CLEAR_ALL);
    drop(cb);

    // Test `ContextBank::create_and_adopt` across:
    // (a) Stage-1 64-bit translation (`VA64 = 1`, `SCTLR.M = 1`, `TCR.T0SZ = 16`, `EPD0 = 0`,
    //     `EPD1 = 1`).
    let cb2_base = smmu.get_cb_base(2);
    gr1::Cbar::from_value(0).set_cbar_type(CbarType::S1TS2Bypass).write_at(&gr1_base, 2);
    gr1::Cba2r::from_value(0).set_va64(Cba2rVa64::Va64).write_at(&gr1_base, 2);
    s1cbr::Tcr64Bit::from_value(0)
        .set_t0sz(16)
        .set_t1sz(24)
        .set_tg0(TcrTg0::Granule4KB)
        .set_epd0(0)
        .set_epd1(1)
        .write_to(&cb2_base);
    s1cbr::Ttbr0_64Bit::from_value(0).set_base_addr_from_value(0xabcd_0000).write_to(&cb2_base);
    s1cbr::Sctlr::from_value(0).set_m(1).write_to(&cb2_base);

    let Ok(adopted_64) = ContextBank::create_and_adopt(&smmu, 2) else {
        return false;
    };
    let mut adopted_64 = TestCb(adopted_64, smmu.name);
    check_eq!(adopted_64.mode(), BtiMode::Adopted);
    check_eq!(adopted_64.addr_mode(), AddrMode::Mode64Bit);
    check!(adopted_64.ttbrs()[0].enabled);
    check!(!adopted_64.ttbrs()[1].enabled);
    check_eq!(adopted_64.ttbrs()[0].granule_size_bits, 12);
    check_eq!(adopted_64.ttbrs()[0].first_valid_addr, 0);
    check_eq!(adopted_64.ttbrs()[0].last_valid_addr, (1u64 << 48) - 1);
    check_eq!(adopted_64.ttbrs()[0].ttbr_paddr, 0xabcd_0000);
    adopted_64.release_adopted_for_test();
    drop(adopted_64);

    // (b) Stage-1 Ext32Bit translation (`VA64 = 0`, `TCR.EAE = 1`, `T0SZ = 2`, `T1SZ = 0`).
    gr1::Cba2r::from_value(0).set_va64(Cba2rVa64::Va32).write_at(&gr1_base, 2);
    s1cbr::TcrExt32Bit::from_value(0)
        .set_eae(1)
        .set_t0sz(2)
        .set_t1sz(0)
        .set_epd0(0)
        .set_epd1(1)
        .write_to(&cb2_base);
    s1cbr::Ttbr0Ext32Bit::from_value(0).set_base_addr_from_value(0x1234_0000).write_to(&cb2_base);
    s1cbr::Sctlr::from_value(0).set_m(1).write_to(&cb2_base);

    let Ok(adopted_ext32) = ContextBank::create_and_adopt(&smmu, 2) else {
        return false;
    };
    let mut adopted_ext32 = TestCb(adopted_ext32, smmu.name);
    check_eq!(adopted_ext32.mode(), BtiMode::Adopted);
    check_eq!(adopted_ext32.addr_mode(), AddrMode::Ext32Bit);
    check_eq!(adopted_ext32.ttbrs()[0].last_valid_addr, (1u64 << 30) - 1);
    check_eq!(adopted_ext32.ttbrs()[0].ttbr_paddr, 0x1234_0000);
    adopted_ext32.release_adopted_for_test();
    drop(adopted_ext32);

    // (c) Stage-1 32-bit short-descriptor translation (`VA64 = 0`, `TCR.EAE = 0`, `T0SZ = 1`).
    gr1::Cba2r::from_value(0).set_va64(Cba2rVa64::Va32).write_at(&gr1_base, 2);
    s1cbr::Tcr32Bit::from_value(0).set_eae(0).set_t0sz(1).set_pd0(0).set_pd1(1).write_to(&cb2_base);
    s1cbr::Ttbr0_32Bit::from_value(0).set_base_addr_from_value(0x5678_0000).write_to(&cb2_base);
    s1cbr::Sctlr::from_value(0).set_m(1).write_to(&cb2_base);

    let Ok(adopted_32) = ContextBank::create_and_adopt(&smmu, 2) else {
        return false;
    };
    let mut adopted_32 = TestCb(adopted_32, smmu.name);
    check_eq!(adopted_32.mode(), BtiMode::Adopted);
    check_eq!(adopted_32.addr_mode(), AddrMode::Mode32Bit);
    check_eq!(adopted_32.ttbrs()[0].last_valid_addr, (1u64 << 31) - 1);
    check_eq!(adopted_32.ttbrs()[1].first_valid_addr, 1u64 << 31);
    check_eq!(adopted_32.ttbrs()[1].last_valid_addr, 0xFFFF_FFFF);
    check_eq!(adopted_32.ttbrs()[0].ttbr_paddr, 0x5678_0000);
    adopted_32.release_adopted_for_test();
    drop(adopted_32);

    // (d) Stage-2 Ext32Bit translation (`CBAR.TYPE = S2Translation`, `VA64 = 0`, `TCR.EAE = 1`,
    //     4-bit signed `T0SZ = 0b1000` = `-8` -> 40-bit IPA space).
    gr1::Cbar::from_value(0).set_cbar_type(CbarType::S2Translation).write_at(&gr1_base, 2);
    gr1::Cba2r::from_value(0).set_va64(Cba2rVa64::Va32).write_at(&gr1_base, 2);
    s2cbr::TcrExt32Bit::from_value(0).set_eae(1).set_t0sz(0b1000).write_to(&cb2_base);
    s2cbr::Ttbr0::from_value(0).set_base_addr_from_value(0x9abc_0000).write_to(&cb2_base);
    s2cbr::Sctlr::from_value(0).set_m(1).write_to(&cb2_base);

    let Ok(adopted_s2_ext32) = ContextBank::create_and_adopt(&smmu, 2) else {
        return false;
    };
    let mut adopted_s2_ext32 = TestCb(adopted_s2_ext32, smmu.name);
    check_eq!(adopted_s2_ext32.mode(), BtiMode::Adopted);
    check_eq!(adopted_s2_ext32.addr_mode(), AddrMode::Ext32Bit);
    check!(adopted_s2_ext32.ttbrs()[0].enabled);
    check!(!adopted_s2_ext32.ttbrs()[1].enabled);
    check_eq!(adopted_s2_ext32.ttbrs()[0].first_valid_addr, 0);
    check_eq!(adopted_s2_ext32.ttbrs()[0].last_valid_addr, (1u64 << 40) - 1);
    check_eq!(adopted_s2_ext32.ttbrs()[0].ttbr_paddr, 0x9abc_0000);
    adopted_s2_ext32.release_adopted_for_test();
    drop(adopted_s2_ext32);

    // (e) Stage-2 Ext32Bit translation with positive 4-bit signed `T0SZ = 0b0111` (`+7` -> 25-bit
    //     IPA space).
    gr1::Cbar::from_value(0).set_cbar_type(CbarType::S2Translation).write_at(&gr1_base, 2);
    gr1::Cba2r::from_value(0).set_va64(Cba2rVa64::Va32).write_at(&gr1_base, 2);
    s2cbr::TcrExt32Bit::from_value(0).set_eae(1).set_t0sz(0b0111).write_to(&cb2_base);
    s2cbr::Ttbr0::from_value(0).set_base_addr_from_value(0xdef0_0000).write_to(&cb2_base);
    s2cbr::Sctlr::from_value(0).set_m(1).write_to(&cb2_base);

    let Ok(adopted_s2_pos) = ContextBank::create_and_adopt(&smmu, 2) else {
        return false;
    };
    let mut adopted_s2_pos = TestCb(adopted_s2_pos, smmu.name);
    check_eq!(adopted_s2_pos.ttbrs()[0].first_valid_addr, 0);
    check_eq!(adopted_s2_pos.ttbrs()[0].last_valid_addr, (1u64 << 25) - 1);
    check_eq!(adopted_s2_pos.ttbrs()[0].ttbr_paddr, 0xdef0_0000);
    adopted_s2_pos.release_adopted_for_test();
    drop(adopted_s2_pos);

    // `ContextBank::disable_for_lockdown_at` skips per-bank `TLBIASID` while clearing fault regs,
    // whereas `ContextBank::disable_at` also issues `TLBIASID`.
    let cb0_page = smmu.get_cb_base(0);
    s1cbr::Tlbiasid::from_value(0).write_to(&cb0_page);
    gr1::Cbfrsynra::from_value(0x0099).write_at(&gr1_base, 0);
    s1cbr::Far::from_value(0xabcd_0000).write_to(&cb0_page);
    s1cbr::Fsynr0::from_value(0x55).write_to(&cb0_page);
    s1cbr::Fsr::from_value(u32::MAX).write_to(&cb0_page);
    ContextBank::disable_for_lockdown_at(gr1_base, cb0_page, 0, smmu.stage1_output_size());
    check_eq!(s1cbr::Tlbiasid::read_from(&cb0_page).asid(), 0);
    check_eq!(s1cbr::Ttbr0_64Bit::read_from(&cb0_page).asid(), UNUSED_ASID as u64);
    check_eq!(gr1::Cbfrsynra::read_at(&gr1_base, 0).reg_value(), 0);
    check_eq!(s1cbr::Far::read_from(&cb0_page).faddr(), 0);
    check_eq!(s1cbr::Fsynr0::read_from(&cb0_page).reg_value(), 0);
    check_eq!(s1cbr::Fsr::read_from(&cb0_page).reg_value(), s1cbr::Fsr::CLEAR_ALL);

    s1cbr::Fsr::from_value(u32::MAX).write_to(&cb0_page);
    ContextBank::disable_at(&smmu, 0);
    check_eq!(s1cbr::Tlbiasid::read_from(&cb0_page).asid(), ContextBank::asid_for_cb_ndx(0) as u32);
    check_eq!(s1cbr::Ttbr0_64Bit::read_from(&cb0_page).asid(), UNUSED_ASID as u64);
    check_eq!(s1cbr::Fsr::read_from(&cb0_page).reg_value(), s1cbr::Fsr::CLEAR_ALL);

    // Exiting `Fault` skips redundant `disable_regs` / `TLBIASID` while still clearing fault
    // registers (and clearing `SCTLR.CFIE` on `Fault -> Shutdown`).
    let Ok(cb_fault) = ContextBank::create_and_lockdown(&smmu, 0) else {
        return false;
    };
    let mut cb_fault = TestCb(cb_fault, smmu.name);
    cb_fault.set_mode(smmu.name, BtiMode::Bypass);
    cb_fault.set_mode(smmu.name, BtiMode::Fault);
    // Simulate a latched fault and console-lockdown `CFIE = 1` while in `Fault`.
    s1cbr::Tlbiasid::from_value(0).write_to(&cb0_page);
    s1cbr::Far::from_value(0x1234_0000).write_to(&cb0_page);
    s1cbr::Fsr::from_value(u32::MAX).write_to(&cb0_page);
    cb_fault.enable_fault_interrupt();
    check_eq!(s1cbr::Sctlr::read_from(&cb0_page).cfie(), 1);
    cb_fault.set_mode(smmu.name, BtiMode::Shutdown);
    check_eq!(s1cbr::Tlbiasid::read_from(&cb0_page).asid(), 0);
    check_eq!(s1cbr::Far::read_from(&cb0_page).faddr(), 0);
    check_eq!(s1cbr::Fsr::read_from(&cb0_page).reg_value(), s1cbr::Fsr::CLEAR_ALL);
    check_eq!(s1cbr::Sctlr::read_from(&cb0_page).cfie(), 0);
    drop(cb_fault);

    true
}

// ============================================================================
// 4. `define_smmu_reg!` Formatting & Bitfields Unit Tests
// ============================================================================

/// Tests `define_smmu_reg!` 32-bit, 64-bit, and indexed register bitfields, `RSVDZ_MASK` write
/// masking, enum conversions, `FieldDesc::extract`, and string formatting helpers.
pub fn test_registers_and_bitfields() -> bool {
    dprintf!(INFO, "[Backend: Rust->Rust] RegistersAndBitfields\n");

    let Ok(mut fake_mmio) = fbl::Array::<u64>::try_new(512) else {
        return false;
    };
    // SAFETY: `fake_mmio` is an 8-byte-aligned 4096-byte heap buffer exclusively owned for the
    // lifetime of `mmio`.
    let mmio = unsafe { SmmuMmio::from_mut_ptr(fake_mmio.as_mut_ptr(), 4096) };

    // 1. 32-bit fixed-offset register (`gr0::Cr0`) round-trip and `RSVDZ_MASK` stripping on write.
    let mut cr0 = gr0::Cr0::from_value(u32::MAX);
    check_eq!(cr0.clientpd(), ClientPd::Disabled);
    check_eq!(cr0.stalld(), Stalld::Disabled);
    check_eq!(cr0.exidenable(), ExidEnable::Enabled);
    cr0.write_to(&mmio);
    let cr0_readback = gr0::Cr0::read_from(&mmio);
    check_eq!(cr0_readback.reg_value() & gr0::Cr0::RSVDZ_MASK, 0);
    check_eq!(cr0_readback.reg_value(), !gr0::Cr0::RSVDZ_MASK);

    cr0.set_clientpd(ClientPd::Enabled)
        .set_stalld(Stalld::Enabled)
        .set_exidenable(ExidEnable::Disabled)
        .set_usfcfg(1)
        .set_gfre(1)
        .set_gfie(1)
        .write_to(&mmio);
    let cr0_mod = gr0::Cr0::read_from(&mmio);
    check_eq!(cr0_mod.clientpd(), ClientPd::Enabled);
    check_eq!(cr0_mod.stalld(), Stalld::Enabled);
    check_eq!(cr0_mod.exidenable(), ExidEnable::Disabled);
    check_eq!(cr0_mod.usfcfg(), 1);
    check_eq!(cr0_mod.gfre(), 1);
    check_eq!(cr0_mod.gfie(), 1);

    // 2. Bitfields in `gr0::Idr0`.
    let mut idr0 = gr0::Idr0::from_value(0);
    idr0.set_s1ts(1)
        .set_s2ts(0)
        .set_nts(1)
        .set_sms(1)
        .set_cttw(1)
        .set_numirpt(16)
        .set_numsmrg(64)
        .write_to(&mmio);
    let idr0_rb = gr0::Idr0::read_from(&mmio);
    check_eq!(idr0_rb.s1ts(), 1);
    check_eq!(idr0_rb.s2ts(), 0);
    check_eq!(idr0_rb.nts(), 1);
    check_eq!(idr0_rb.sms(), 1);
    check_eq!(idr0_rb.cttw(), 1);
    check_eq!(idr0_rb.numirpt(), 16);
    check_eq!(idr0_rb.numsmrg(), 64);
    check_eq!(idr0_rb.reg_value() & gr0::Idr0::RSVDZ_MASK, 0);

    // 3. 64-bit register (`s1cbr::Ttbr0_64Bit`, `s2cbr::Ttbr0`, `s1cbr::Far`) round-trip and
    //    `RSVDZ_MASK` enforcement.
    let mut ttbr0 = s1cbr::Ttbr0_64Bit::from_value(u64::MAX);
    ttbr0.write_to(&mmio);
    let ttbr0_rb = s1cbr::Ttbr0_64Bit::read_from(&mmio);
    check_eq!(ttbr0_rb.reg_value() & s1cbr::Ttbr0_64Bit::RSVDZ_MASK, 0);

    let test_pa: u64 = 0x0000_DEAD_BEEF_F000;
    s1cbr::Ttbr0_64Bit::from_value(0)
        .set_asid(0x5A03)
        .set_base_addr_from_value(test_pa)
        .write_to(&mmio);
    let ttbr0_pa = s1cbr::Ttbr0_64Bit::read_from(&mmio);
    check_eq!(ttbr0_pa.asid(), 0x5A03);
    check_eq!(ttbr0_pa.base_addr_value(), test_pa);

    s2cbr::Ttbr0::from_value(u64::MAX).write_to(&mmio);
    check_eq!(s2cbr::Ttbr0::read_from(&mmio).reg_value() & s2cbr::Ttbr0::RSVDZ_MASK, 0);
    s2cbr::Ttbr0::from_value(0).set_base_addr_from_value(test_pa).write_to(&mmio);
    check_eq!(s2cbr::Ttbr0::read_from(&mmio).base_addr_value(), test_pa);

    s1cbr::Far::from_value(0).set_faddr(0xCAFE_BABE_1234_5678).write_to(&mmio);
    check_eq!(s1cbr::Far::read_from(&mmio).faddr(), 0xCAFE_BABE_1234_5678);

    // 4. Indexed register arrays (`gr0::Smr`, `gr0::S2cr`, `gr1::Cbar`, `gr1::Cba2r`,
    //    `gr1::Cbfrsynra`) across indices `0..4`.
    for ndx in 0..4u32 {
        check_eq!(gr0::Smr::offset(ndx), 0x800 + (ndx << 2));
        check_eq!(gr0::S2cr::offset(ndx), 0xc00 + (ndx << 2));
        check_eq!(gr1::Cbar::offset(ndx), ndx << 2);
        check_eq!(gr1::Cbfrsynra::offset(ndx), 0x400 + (ndx << 2));
        check_eq!(gr1::Cba2r::offset(ndx), 0x800 + (ndx << 2));

        gr0::Smr::from_value(u32::MAX).write_at(&mmio, ndx);
        check_eq!(gr0::Smr::read_at(&mmio, ndx).reg_value() & gr0::Smr::RSVDZ_MASK, 0);

        gr1::Cba2r::from_value(u32::MAX).write_at(&mmio, ndx);
        check_eq!(gr1::Cba2r::read_at(&mmio, ndx).reg_value() & gr1::Cba2r::RSVDZ_MASK, 0);
    }

    // 5. Enum `from_raw` and string helper coverage.
    check_eq!(S2crType::from_raw(0), S2crType::Translation);
    check_eq!(S2crType::from_raw(1), S2crType::Bypass);
    check_eq!(S2crType::from_raw(2), S2crType::Fault);
    check_eq!(S2crType::from_raw(3), S2crType::Invalid);

    check_eq!(S2crPrivCfg::from_raw(0), S2crPrivCfg::Default);
    check_eq!(S2crPrivCfg::from_raw(1), S2crPrivCfg::Reserved1);
    check_eq!(S2crPrivCfg::from_raw(2), S2crPrivCfg::Unprivileged);
    check_eq!(S2crPrivCfg::from_raw(3), S2crPrivCfg::Privileged);

    check_eq!(CbarType::from_raw(0), CbarType::S2Translation);
    check_eq!(CbarType::from_raw(1), CbarType::S1TS2Bypass);
    check_eq!(CbarType::from_raw(2), CbarType::S1TS2Fault);
    check_eq!(CbarType::from_raw(3), CbarType::S1TS2Translate);

    check_eq!(Cba2rVa64::from_raw(0), Cba2rVa64::Va32);
    check_eq!(Cba2rVa64::from_raw(1), Cba2rVa64::Va64);
    check_eq!(TcrTg0::from_raw(0), TcrTg0::Granule4KB);
    check_eq!(TcrTg0::from_raw(1), TcrTg0::Granule64KB);
    check_eq!(TcrTg0::from_raw(2), TcrTg0::Granule16KB);
    check_eq!(TcrTg0::from_raw(3), TcrTg0::Reserved);
    check_eq!(TcrTg1::from_raw(0), TcrTg1::Reserved0);
    check_eq!(TcrTg1::from_raw(1), TcrTg1::Granule16KB);
    check_eq!(TcrTg1::from_raw(2), TcrTg1::Granule4KB);
    check_eq!(TcrTg1::from_raw(3), TcrTg1::Granule64KB);
    check_eq!(TcrSh0::from_raw(3), TcrSh0::InnerShareable);
    check_eq!(TcrOrg0::from_raw(1), TcrOrg0::WriteBackWriteAllocate);
    check_eq!(TcrIrg0::from_raw(1), TcrIrg0::WriteBackWriteAllocate);

    check_eq!(arm_smmu_mode_to_string(ArmSmmuMode::Disabled), "Disabled");
    check_eq!(arm_smmu_mode_to_string(ArmSmmuMode::Passthru), "Passthru");
    check_eq!(arm_smmu_mode_to_string(ArmSmmuMode::Enforced), "Enforced");
    check_eq!(arm_s2cr_type_to_string(S2crType::Translation), "Translation");
    check_eq!(
        arm_cbar_type_to_string(CbarType::S1TS2Bypass),
        "Translate: Stage 1 Context with Stage 2 Bypass"
    );
    check_eq!(addr_mode_to_string(AddrMode::Mode64Bit), "64Bit");
    check_eq!(bti_mode_to_string(BtiMode::Translation), "Translation");

    // 6. `FieldDesc::extract` and generated `FIELDS` metadata tables.
    let fd_single = FieldDesc { name: "BIT5", msb: 5, lsb: 5 };
    check_eq!(fd_single.extract(1u64 << 5), 1);
    check_eq!(fd_single.extract(!(1u64 << 5)), 0);

    let fd_full = FieldDesc { name: "ALL64", msb: 63, lsb: 0 };
    check_eq!(fd_full.extract(0xDEAD_BEEF_CAFE_BABE), 0xDEAD_BEEF_CAFE_BABE);

    check!(!gr0::Cr0::FIELDS.is_empty());
    check!(!gr0::Cr2::FIELDS.is_empty());
    check!(!gr0::Smr::FIELDS.is_empty());
    check!(!s1cbr::Ttbr0_64Bit::FIELDS.is_empty());
    // Verify that `[rsvdz]` fields in `gr0::Cr2::FIELDS` have `name == ""` while named fields in
    // `gr0::Smr::FIELDS` have non-empty names.
    let has_rsvdz_field = gr0::Cr2::FIELDS.iter().any(|f| f.name.is_empty());
    let has_valid_field =
        gr0::Smr::FIELDS.iter().any(|f| f.name == "VALID" && f.msb == 31 && f.lsb == 31);
    check!(has_rsvdz_field);
    check!(has_valid_field);

    check_eq!(gr0::Gfsr::CLEAR_ALL, 0x8000_01ff);
    check_eq!(s1cbr::Fsr::CLEAR_ALL, 0x8000_01fe);
    check_eq!(s2cbr::TcrExt32Bit::from_value(0b1000).signed_t0sz(), -8);
    check_eq!(s2cbr::TcrExt32Bit::from_value(0b1111).signed_t0sz(), -1);
    check_eq!(s2cbr::TcrExt32Bit::from_value(0b0000).signed_t0sz(), 0);
    check_eq!(s2cbr::TcrExt32Bit::from_value(0b0111).signed_t0sz(), 7);

    // Exercise `dump_reg` formatting for both 32-bit (`Cr0`) and 64-bit (`Ttbr0_64Bit`) registers.
    super::console::dump_reg(
        "GR0.CR0",
        cr0_mod.reg_value() as u64,
        4,
        gr0::Cr0::OFFSET,
        gr0::Cr0::FIELDS,
        &mmio,
        1,
    );
    super::console::dump_reg(
        "CB0.TTBR0",
        ttbr0_pa.reg_value(),
        8,
        s1cbr::Ttbr0_64Bit::OFFSET,
        s1cbr::Ttbr0_64Bit::FIELDS,
        &mmio,
        1,
    );

    true
}

// ============================================================================
// 5. `SmmuV2Bti` Orphan and Quarantine End-of-Life Unit Tests
// ============================================================================

/// RAII wrapper around an unregistered unit-test [`SmmuV2`] that dismantles any remaining orphaned
/// BTIs on drop (including on early [`check!`] failure).
#[cfg(ktest)]
struct TestUnitSmmu(Option<RefPtr<SmmuV2>>);

#[cfg(ktest)]
impl core::ops::Deref for TestUnitSmmu {
    type Target = SmmuV2;
    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("TestUnitSmmu must hold an SmmuV2 while live")
    }
}

#[cfg(ktest)]
impl Drop for TestUnitSmmu {
    fn drop(&mut self) {
        if let Some(smmu) = self.0.take() {
            SmmuV2::shutdown_for_unit_test(smmu);
        }
    }
}

/// Allocates and pins a `pages`-page paged VMO for BTI mapping unit tests.
#[cfg(ktest)]
fn pin_test_vmo(pages: u64) -> Option<SmmuPinnedVmo> {
    let size = pages * PAGE_SIZE;
    let vmo_paged = VmObjectPaged::create(0, 0, size).ok()?;
    let vmo = VmObjectPaged::into_vm_object(vmo_paged);
    PinnedVmObject::create(vmo, 0, size, true).ok().map(SmmuPinnedVmo::from_kernel_pinned_vmo)
}

/// Builds an expected [`CapturedQuarantineWarning`] with `name` NUL-padded to `ZX_MAX_NAME_LEN`.
#[cfg(ktest)]
fn make_expected_warning(
    bti_id: u64,
    name: &[u8],
    reason: BtiPageLeakReason,
    pages: u64,
    vmos: usize,
) -> CapturedQuarantineWarning {
    let mut bti_name = [0u8; ZX_MAX_NAME_LEN];
    bti_name[..name.len()].copy_from_slice(name);
    CapturedQuarantineWarning { bti_id, bti_name, reason, pages, vmos }
}

/// Verifies that no quarantine warnings have been emitted since the previous check.
#[cfg(ktest)]
fn check_no_quarantine_warnings() -> bool {
    check_eq!(take_captured_quarantine_warning_for_test(), None);
    true
}

/// Verifies that exactly one quarantine warning matching `(bti_id, name, reason, pages, vmos)` was
/// emitted since the previous check.
#[cfg(ktest)]
fn check_single_quarantine_warning(
    bti_id: u64,
    name: &[u8],
    reason: BtiPageLeakReason,
    pages: u64,
    vmos: usize,
) -> bool {
    check_eq!(
        take_captured_quarantine_warning_for_test(),
        Some(make_expected_warning(bti_id, name, reason, pages, vmos))
    );
    check_eq!(take_captured_quarantine_warning_for_test(), None);
    true
}

/// Verifies post-end-of-life state for a BTI with unreleased quarantine: `Enforced` shuts down and
/// frees `sid` for reuse, whereas `Passthru` remains orphaned in `Fault` mode blocking `sid`.
#[cfg(ktest)]
fn check_quarantined_bti_eol(smmu: &SmmuV2, bti: &SmmuV2Bti, sid: u64, enforced: bool) -> bool {
    if enforced {
        check!(!bti.in_container());
        let Ok(bti_again) = smmu.create_bti(sid) else {
            return false;
        };
        bti_again.on_dispatcher_zero_handles();
        drop(bti_again);
    } else {
        check!(bti.in_container());
        check!(bti.in_fault_state());
        let cb_base = smmu.get_cb_base(bti.cb_ndx());
        check_eq!(s1cbr::Sctlr::read_from(&cb_base).m(), 1);
        check_eq!(s1cbr::Tcr64Bit::read_from(&cb_base).epd0(), 1);
        check_eq!(smmu.create_bti(sid).err(), Some(Status::ALREADY_EXISTS));
    }
    true
}

/// Tests `SmmuV2Bti` end-of-life, orphaning, and quarantine warning emission across both `Enforced`
/// and `Passthru` modes:
/// 1. Closing a BTI with only pinned PMTs emits no warning and frees the stream once unpinned.
/// 2. Leaking a PMT and then closing the BTI logs `BtiOrphanedWithQuarantinedPmts` in both modes,
///    shuts down cleanly in `Enforced` mode without tripping `SmmuV2Bti::shutdown` assertions, and
///    keeps the `Passthru` BTI alive in `Fault` mode blocking `create_bti` (`ALREADY_EXISTS`).
/// 3. An orphaned BTI with one leaked PMT and one cleanly unpinned PMT (in either order) counts
///    earlier quarantine totals when the final PMT closes: `Enforced` shuts down cleanly, whereas
///    `Passthru` remains orphaned in `Fault` mode.
/// 4. An orphaned BTI whose last two PMTs are both unpinned before either reaches zero handles
///    calls `on_end_of_life` once rather than panicking on the second PMT close.
/// 5. Closing a BTI with both a quarantined PMT and an active PMT logs
///    `BtiOrphanedWithQuarantinedPmts` immediately while remaining orphaned until the active PMT
///    closes.
/// 6. Unpinning a PMT before BTI close and closing the PMT handle after BTI end-of-life handles
///    `op_mode == None` cleanly with zero warnings.
#[cfg(ktest)]
pub fn test_smmu_bti_orphan_and_quarantine_end_of_life() -> bool {
    dprintf!(INFO, "[Backend: Rust->Rust] SmmuBtiOrphanAndQuarantineEndOfLife\n");

    const BASE_SID: u64 = 0x0061;
    let perms = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;

    let _capture_guard = start_capturing_quarantine_warnings_for_test();

    for op_mode in [ArmSmmuMode::Enforced, ArmSmmuMode::Passthru] {
        let enforced = op_mode == ArmSmmuMode::Enforced;
        let Ok(smmu) = SmmuV2::create_for_unit_test(op_mode) else {
            return false;
        };
        let smmu = TestUnitSmmu(Some(smmu));
        while take_captured_quarantine_warning_for_test().is_some() {}

        // Case 1: BTI closed while a PMT is still pinned, then PMT cleanly unpinned and closed.
        // Nothing was leaked, so zero warnings must be emitted, and the stream becomes free once
        // the PMT closes.
        {
            let Ok(bti) = smmu.create_bti(BASE_SID) else {
                return false;
            };
            bti.set_name(b"OrphanCase1");
            let Some(pin) = pin_test_vmo(2) else {
                return false;
            };
            let Ok(pmt) = bti.map(pin, perms, RequireContiguousMapping::No) else {
                return false;
            };

            bti.on_dispatcher_zero_handles();
            check!(check_no_quarantine_warnings());
            check_eq!(smmu.create_bti(BASE_SID).err(), Some(Status::ALREADY_EXISTS));

            pmt.release_pinned_memory();
            pmt.on_dispatcher_zero_handles();
            drop(pmt);
            drop(bti);

            check!(check_no_quarantine_warnings());
        }

        // Case 2: PMT leaked first, then BTI closed with quarantine unreleased. Both modes must
        // emit `PmtQuarantined` followed by `BtiOrphanedWithQuarantinedPmts`; `Enforced` shuts
        // down cleanly while `Passthru` remains orphaned in `Fault` mode holding its stream.
        {
            let Ok(bti) = smmu.create_bti(BASE_SID) else {
                return false;
            };
            bti.set_name(b"OrphanCase2");
            let Some(pin) = pin_test_vmo(2) else {
                return false;
            };
            let Ok(pmt) = bti.map(pin, perms, RequireContiguousMapping::No) else {
                return false;
            };

            pmt.on_dispatcher_zero_handles();
            drop(pmt);
            check!(check_single_quarantine_warning(
                BASE_SID,
                b"OrphanCase2",
                BtiPageLeakReason::PmtQuarantined,
                2,
                1,
            ));
            check!(bti.in_fault_state());

            bti.on_dispatcher_zero_handles();
            check!(check_single_quarantine_warning(
                BASE_SID,
                b"OrphanCase2",
                BtiPageLeakReason::BtiOrphanedWithQuarantinedPmts,
                2,
                1,
            ));
            check!(check_quarantined_bti_eol(&smmu, &bti, BASE_SID, enforced));
            drop(bti);
        }
        let sid = if enforced { BASE_SID } else { BASE_SID + 1 };

        // Case 3a: Orphaned BTI has `pmt_a` leaked first, then `pmt_b` cleanly unpinned and
        // closed. `on_pmt_zero_handles(&pmt_b)` must still account for `pmt_a`'s quarantine.
        {
            let Ok(bti) = smmu.create_bti(sid) else {
                return false;
            };
            bti.set_name(b"OrphanCase3a");
            let (Some(pin_a), Some(pin_b)) = (pin_test_vmo(1), pin_test_vmo(1)) else {
                return false;
            };
            let (Ok(pmt_a), Ok(pmt_b)) = (
                bti.map(pin_a, perms, RequireContiguousMapping::No),
                bti.map(pin_b, perms, RequireContiguousMapping::No),
            ) else {
                return false;
            };

            bti.on_dispatcher_zero_handles();
            check!(check_no_quarantine_warnings());

            pmt_a.on_dispatcher_zero_handles();
            drop(pmt_a);
            check!(check_single_quarantine_warning(
                sid,
                b"OrphanCase3a",
                BtiPageLeakReason::PmtQuarantinedWhenBtiOrphaned,
                1,
                1,
            ));
            check_eq!(smmu.create_bti(sid).err(), Some(Status::ALREADY_EXISTS));

            pmt_b.release_pinned_memory();
            pmt_b.on_dispatcher_zero_handles();
            drop(pmt_b);
            check!(check_no_quarantine_warnings());
            check!(check_quarantined_bti_eol(&smmu, &bti, sid, enforced));
            drop(bti);
        }
        let sid = if enforced { sid } else { sid + 1 };

        // Case 3b: Reverse order on an orphaned BTI (`pmt_b` cleanly unpinned and closed first,
        // then final active `pmt_a` leaked).
        {
            let Ok(bti) = smmu.create_bti(sid) else {
                return false;
            };
            bti.set_name(b"OrphanCase3b");
            let (Some(pin_a), Some(pin_b)) = (pin_test_vmo(2), pin_test_vmo(1)) else {
                return false;
            };
            let (Ok(pmt_a), Ok(pmt_b)) = (
                bti.map(pin_a, perms, RequireContiguousMapping::No),
                bti.map(pin_b, perms, RequireContiguousMapping::No),
            ) else {
                return false;
            };

            bti.on_dispatcher_zero_handles();
            check!(check_no_quarantine_warnings());

            pmt_b.release_pinned_memory();
            pmt_b.on_dispatcher_zero_handles();
            drop(pmt_b);
            check!(check_no_quarantine_warnings());
            check_eq!(smmu.create_bti(sid).err(), Some(Status::ALREADY_EXISTS));

            pmt_a.on_dispatcher_zero_handles();
            drop(pmt_a);
            check!(check_single_quarantine_warning(
                sid,
                b"OrphanCase3b",
                BtiPageLeakReason::PmtQuarantinedWhenBtiOrphaned,
                2,
                1,
            ));
            check!(check_quarantined_bti_eol(&smmu, &bti, sid, enforced));
            drop(bti);
        }
        let sid = if enforced { sid } else { sid + 1 };

        // Case 4: Orphaned BTI's last two PMTs are both unpinned before either handle closes (as
        // two threads in `zx_pmt_unpin` can do). The first handle close ends the BTI's life; the
        // second must not call `on_end_of_life` again.
        {
            let Ok(bti) = smmu.create_bti(sid) else {
                return false;
            };
            let (Some(pin_a), Some(pin_b)) = (pin_test_vmo(1), pin_test_vmo(1)) else {
                return false;
            };
            let (Ok(pmt_a), Ok(pmt_b)) = (
                bti.map(pin_a, perms, RequireContiguousMapping::No),
                bti.map(pin_b, perms, RequireContiguousMapping::No),
            ) else {
                return false;
            };

            bti.on_dispatcher_zero_handles();
            pmt_a.release_pinned_memory();
            pmt_b.release_pinned_memory();
            check_eq!(smmu.create_bti(sid).err(), Some(Status::ALREADY_EXISTS));

            pmt_a.on_dispatcher_zero_handles();
            drop(pmt_a);
            check!(!bti.in_container());

            pmt_b.on_dispatcher_zero_handles();
            drop(pmt_b);
            drop(bti);

            check!(check_no_quarantine_warnings());
            let Ok(bti_again) = smmu.create_bti(sid) else {
                return false;
            };
            bti_again.on_dispatcher_zero_handles();
            drop(bti_again);
        }

        // Case 5: BTI closed while both a quarantined PMT (`pmt_a`) and a still-pinned PMT
        // (`pmt_b`) exist. Both modes must emit `BtiOrphanedWithQuarantinedPmts` on BTI close
        // while staying orphaned until `pmt_b` closes.
        {
            let Ok(bti) = smmu.create_bti(sid) else {
                return false;
            };
            bti.set_name(b"OrphanCase5");
            let (Some(pin_a), Some(pin_b)) = (pin_test_vmo(2), pin_test_vmo(1)) else {
                return false;
            };
            let (Ok(pmt_a), Ok(pmt_b)) = (
                bti.map(pin_a, perms, RequireContiguousMapping::No),
                bti.map(pin_b, perms, RequireContiguousMapping::No),
            ) else {
                return false;
            };

            pmt_a.on_dispatcher_zero_handles();
            drop(pmt_a);
            check!(check_single_quarantine_warning(
                sid,
                b"OrphanCase5",
                BtiPageLeakReason::PmtQuarantined,
                2,
                1,
            ));

            bti.on_dispatcher_zero_handles();
            check!(check_single_quarantine_warning(
                sid,
                b"OrphanCase5",
                BtiPageLeakReason::BtiOrphanedWithQuarantinedPmts,
                2,
                1,
            ));
            check!(bti.in_container());
            check_eq!(smmu.create_bti(sid).err(), Some(Status::ALREADY_EXISTS));

            pmt_b.release_pinned_memory();
            pmt_b.on_dispatcher_zero_handles();
            drop(pmt_b);
            check!(check_no_quarantine_warnings());
            check!(check_quarantined_bti_eol(&smmu, &bti, sid, enforced));
            drop(bti);
        }
        let sid = if enforced { sid } else { sid + 1 };

        // Case 6: PMT is unpinned before BTI handle closes, then PMT handle closes after BTI
        // `on_end_of_life` has already cleared `bti.smmu` (`op_mode == None`).
        {
            let Ok(bti) = smmu.create_bti(sid) else {
                return false;
            };
            bti.set_name(b"OrphanCase6");
            let Some(pin) = pin_test_vmo(1) else {
                return false;
            };
            let Ok(pmt) = bti.map(pin, perms, RequireContiguousMapping::No) else {
                return false;
            };

            pmt.release_pinned_memory();
            bti.on_dispatcher_zero_handles();
            check!(!bti.in_container());
            check!(check_no_quarantine_warnings());

            pmt.on_dispatcher_zero_handles();
            drop(pmt);
            drop(bti);
            check!(check_no_quarantine_warnings());
        }
    }

    true
}

/// RAII wrapper around a registered unit-test [`SmmuV2`] that removes it from `INSTANCES` and
/// tears down any remaining BTIs on drop.
#[cfg(ktest)]
struct TestRegisteredSmmu(Option<RefPtr<SmmuV2>>);

#[cfg(ktest)]
impl core::ops::Deref for TestRegisteredSmmu {
    type Target = SmmuV2;
    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("TestRegisteredSmmu must hold an SmmuV2 while live")
    }
}

#[cfg(ktest)]
impl Drop for TestRegisteredSmmu {
    fn drop(&mut self) {
        if let Some(smmu) = self.0.take() {
            SmmuV2::destroy_for_test(smmu);
        }
    }
}

/// Tests SMMUv2 hardening behaviors:
/// 1. `SmmuV2::create_bti` rejects `ArmSmmuMode::Disabled` upfront with `Status::BAD_STATE`.
/// 2. `SmmuV2::adopt_smrg` clears stale fault registers (`clear_fault_regs_for_adopt`, including
///    Stage-2 `Ipafar`) before enabling `SCTLR.CFIE`, and runtime faults on `Adopted` BTIs keep
///    `BtiMode::Adopted` / `SMRn.VALID` while clearing `SCTLR.CFIE` and acknowledging `FSR` masked
///    by `Fsr::CLEAR_ALL`.
/// 3. Clamped `num_cbs` (`num_cbs < TEST_NUM_CBS`) rejects adopting withheld banks (`>= num_cbs`)
///    with `Status::OUT_OF_RANGE`, while `SmmuV2::lockdown` still locks down withheld OS banks
///    without per-bank `TLBIASID` writes.
/// 4. `SmmuV2::fetch` masks the low 3 bits (`& !7u64`) for legacy `base_address | 1` board
///    descriptors while still rejecting mismatched addresses (`base | 8`).
#[cfg(ktest)]
pub fn test_smmu_v2_hardening() -> bool {
    use crate::arm_smmu::common::SmmuEnv;

    dprintf!(INFO, "[Backend: Rust->Rust] SmmuV2Hardening\n");

    // 1. `Disabled` mode `create_bti` fails upfront with `Status::BAD_STATE` even for out-of-range
    //    `bus_txn_id`.
    {
        let Ok(smmu) = SmmuV2::create_for_unit_test(ArmSmmuMode::Disabled) else {
            return false;
        };
        let smmu = TestUnitSmmu(Some(smmu));
        check_eq!(smmu.create_bti(0x0010).err(), Some(Status::BAD_STATE));
        check_eq!(smmu.create_bti(1u64 << 40).err(), Some(Status::BAD_STATE));
    }

    // 2. Adopted BTI `clear_fault_regs_for_adopt` (Stage-1 and Stage-2 `Ipafar`) and runtime fault
    //    handling with masked `Fsr::CLEAR_ALL` acknowledgment.
    {
        let Ok(smmu) = SmmuV2::create_for_unit_test(ArmSmmuMode::Enforced) else {
            return false;
        };
        let smmu = TestUnitSmmu(Some(smmu));
        let gr0_base = smmu.gr0_base();
        let gr1_base = smmu.gr1_base();
        let cb1_base = smmu.get_cb_base(1);
        let cb2_base = smmu.get_cb_base(2);

        // Stage-1 adopted bank (`SMRG[0]` -> `CB[1]`, `M = 1, EPD0 = 1, EPD1 = 1`) with pre-latched
        // stale fault registers.
        gr0::Smr::from_value(0).set_valid(1).set_id(0x0042).write_at(&gr0_base, 0);
        gr0::S2crType0::from_value(0)
            .set_s2cr_type(S2crType::Translation)
            .set_cbndx(1)
            .write_at(&gr0_base, 0);
        gr1::Cbar::from_value(0).set_cbar_type(CbarType::S1TS2Bypass).write_at(&gr1_base, 1);
        gr1::Cba2r::from_value(0).set_va64(Cba2rVa64::Va64).write_at(&gr1_base, 1);
        s1cbr::Tcr64Bit::from_value(0).set_epd0(1).set_epd1(1).write_to(&cb1_base);
        s1cbr::Sctlr::from_value(0).set_m(1).set_cfie(0).write_to(&cb1_base);
        gr1::Cbfrsynra::from_value(0x0042).write_at(&gr1_base, 1);
        s1cbr::Far::from_value(0xdead_0000).write_to(&cb1_base);
        s1cbr::Fsynr0::from_value(0x11).write_to(&cb1_base);
        s1cbr::Fsr::from_value(u32::MAX).write_to(&cb1_base);

        // Stage-2 adopted bank (`SMRG[1]` -> `CB[2]`, `M = 0`) with pre-latched `Ipafar`.
        gr0::Smr::from_value(0).set_valid(1).set_id(0x0043).write_at(&gr0_base, 1);
        gr0::S2crType0::from_value(0)
            .set_s2cr_type(S2crType::Translation)
            .set_cbndx(2)
            .write_at(&gr0_base, 1);
        gr1::Cbar::from_value(0).set_cbar_type(CbarType::S2Translation).write_at(&gr1_base, 2);
        s2cbr::Sctlr::from_value(0).set_m(0).set_cfie(0).write_to(&cb2_base);
        s2cbr::Ipafar::from_value(0xfeed_face_0000).write_to(&cb2_base);

        let adopted_bti = {
            ksync::lock!(let mut guard = smmu.lock_lock());
            check!(smmu.adopt_smrg(&mut guard, 0, SmrValue::new(0x0042, 0)).is_ok());
            check!(smmu.adopt_smrg(&mut guard, 1, SmrValue::new(0x0043, 0)).is_ok());
            let Some(bti) = guard.bti_list().front().map(RefPtr::from_ref) else {
                return false;
            };
            bti
        };

        check_eq!(gr1::Cbfrsynra::read_at(&gr1_base, 1).reg_value(), 0);
        check_eq!(s1cbr::Far::read_from(&cb1_base).faddr(), 0);
        check_eq!(s1cbr::Fsynr0::read_from(&cb1_base).reg_value(), 0);
        check_eq!(s1cbr::Fsr::read_from(&cb1_base).reg_value(), s1cbr::Fsr::CLEAR_ALL);
        check_eq!(s1cbr::Sctlr::read_from(&cb1_base).cfie(), 1);
        check_eq!(s2cbr::Ipafar::read_from(&cb2_base).faddr(), 0);

        // Simulate a runtime fault on adopted `CB[1]` with `SS`, `Format`, and reserved bits set in
        // `FSR`: `take_context_fault` + `handle_fault_locked` must mask the W1C ack with
        // `Fsr::CLEAR_ALL`, clear `SCTLR.CFIE`, and preserve `BtiMode::Adopted` and `SMR[0]`.
        gr1::Cbfrsynra::from_value(0x0042).write_at(&gr1_base, 1);
        s1cbr::Far::from_value(0xbeef_1000).write_to(&cb1_base);
        s1cbr::Fsynr0::from_value(0x13).write_to(&cb1_base);
        s1cbr::Fsr::from_value(u32::MAX).write_to(&cb1_base);
        let fault = {
            ksync::lock!(let mut bti_guard = adopted_bti.lock_lock());
            let fault = smmu.take_context_fault(1);
            adopted_bti.handle_fault_locked(&mut bti_guard);
            check_eq!(*bti_guard.mode(), BtiMode::Adopted);
            fault
        };
        smmu.report_context_fault(1, &fault, None);
        check_eq!(gr0::Smr::read_at(&gr0_base, 0).valid(), 1);
        check_eq!(s1cbr::Sctlr::read_from(&cb1_base).m(), 1);
        check_eq!(s1cbr::Sctlr::read_from(&cb1_base).cfie(), 0);
        check_eq!(s1cbr::Fsr::read_from(&cb1_base).reg_value(), s1cbr::Fsr::CLEAR_ALL);
    }

    // 3. Clamped `num_cbs` (`2 < TEST_NUM_CBS = 6`) rejects adopting withheld bank `3`, while
    //    `lockdown(..., TEST_NUM_CBS, false)` locks down withheld bank `4` without per-bank TLBI.
    {
        let Ok(smmu) =
            SmmuV2::create_for_unit_test_with_params(ArmSmmuMode::Enforced, 0x0910_0000, 2, false)
        else {
            return false;
        };
        let smmu = TestUnitSmmu(Some(smmu));
        check_eq!(smmu.num_cbs(), 2);

        let gr0_base = smmu.gr0_base();
        let gr1_base = smmu.gr1_base();
        let cb4_base = smmu.any_cb_base(4);

        gr0::Smr::from_value(0).set_valid(1).set_id(0x0050).write_at(&gr0_base, 0);
        gr0::S2crType0::from_value(0)
            .set_s2cr_type(S2crType::Translation)
            .set_cbndx(3)
            .write_at(&gr0_base, 0);
        gr1::Cbar::from_value(0).set_cbar_type(CbarType::S2Translation).write_at(&gr1_base, 4);
        s1cbr::Sctlr::from_value(0).write_to(&cb4_base);
        s1cbr::Ttbr0_64Bit::from_value(0).set_base_addr_from_value(0x1234_0000).write_to(&cb4_base);
        s1cbr::Fsr::from_value(u32::MAX).write_to(&cb4_base);
        s1cbr::Tlbiasid::from_value(0).write_to(&cb4_base);

        {
            ksync::lock!(let mut guard = smmu.lock_lock());
            check_eq!(
                smmu.adopt_smrg(&mut guard, 0, SmrValue::new(0x0050, 0)).err(),
                Some(Status::OUT_OF_RANGE)
            );
            smmu.lockdown(&guard, SmmuV2::TEST_NUM_CBS, false);
        }

        check_eq!(gr1::Cbar::read_at(&gr1_base, 4).cbar_type(), CbarType::S1TS2Bypass);
        check_eq!(
            gr1::CbarS1TS2Bypass::read_at(&gr1_base, 4).mem_attr(),
            super::context_bank::CBAR_MEMATTR_NO_EFFECT
        );
        check_eq!(
            gr1::CbarS1TS2Bypass::read_at(&gr1_base, 4).bpshcfg(),
            super::context_bank::CBAR_BPSHCFG_NON_SHAREABLE
        );
        check_eq!(s1cbr::Sctlr::read_from(&cb4_base).m(), 1);
        check_eq!(s1cbr::Sctlr::read_from(&cb4_base).hupcf(), 1);
        check_eq!(s1cbr::Ttbr0_64Bit::read_from(&cb4_base).asid(), UNUSED_ASID as u64);
        check_eq!(s1cbr::Fsr::read_from(&cb4_base).reg_value(), s1cbr::Fsr::CLEAR_ALL);
        check_eq!(s1cbr::Tlbiasid::read_from(&cb4_base).asid(), 0);
    }

    // 4. `SmmuV2::fetch` masks `& !7u64` (so `base | 1` matches `base`), while non-masked offsets
    //    (`base | 8`) do not match.
    {
        const TEST_FETCH_BASE: u64 = 0x09fe_0000;
        let Ok(smmu) = SmmuV2::create_for_unit_test_with_params(
            ArmSmmuMode::Passthru,
            TEST_FETCH_BASE,
            2,
            true,
        ) else {
            return false;
        };
        let _smmu = TestRegisteredSmmu(Some(smmu));

        let mismatched_res = SmmuV2::fetch(&(TEST_FETCH_BASE | 8).to_ne_bytes());
        if SmmuEnv::boot_option_smmu_mode(None) == ArmSmmuMode::Disabled {
            check!(matches!(mismatched_res, Ok(None)));
        } else {
            check_eq!(mismatched_res.err(), Some(Status::NOT_FOUND));
        }

        let Ok(Some(bound_lsb)) = SmmuV2::fetch(&(TEST_FETCH_BASE | 1).to_ne_bytes()) else {
            return false;
        };
        let second_res = SmmuV2::fetch(&TEST_FETCH_BASE.to_ne_bytes());
        bound_lsb.unbind_user_mode();
        drop(bound_lsb);
        check_eq!(second_res.err(), Some(Status::ALREADY_BOUND));

        let Ok(Some(bound)) = SmmuV2::fetch(&TEST_FETCH_BASE.to_ne_bytes()) else {
            return false;
        };
        let third_res = SmmuV2::fetch(&(TEST_FETCH_BASE | 1).to_ne_bytes());
        bound.unbind_user_mode();
        drop(bound);
        check_eq!(third_res.err(), Some(Status::ALREADY_BOUND));
    }

    true
}

// ============================================================================
// 6. Register shadow
// ============================================================================

/// Tests `RegShadow` through hooked `SmmuMmio` handles over ordinary memory: that the first
/// read of a register is kept, that later reads are answered from the shadow, that a write goes
/// to both, and that nothing reaches the "hardware" while it is marked as not in use.
pub fn test_reg_shadow() -> bool {
    use super::reg_shadow::{
        BankReg, GlobalReg, RegShadow, SPACE_CB0, SPACE_GR0, SPACE_GR1, SmrgReg,
    };
    dprintf!(INFO, "[Backend: Rust->Rust] RegShadow\n");

    let (Ok(mut fake_gr0), Ok(mut fake_gr1), Ok(mut fake_cb)) = (
        fbl::Array::<u64>::try_new(512),
        fbl::Array::<u64>::try_new(512),
        fbl::Array::<u64>::try_new(512),
    ) else {
        return false;
    };
    let Ok(shadow) = RegShadow::new_boxed() else {
        return false;
    };
    // Eight stream match register groups and six context banks are ours.
    shadow.set_limits(8, 6);
    // SAFETY: `fake_gr0`, `fake_gr1`, and `fake_cb` are exclusively owned, 8-byte-aligned
    // 4096-byte heap buffers (writing them cannot cause UB), and `shadow` is a `Box<RegShadow>`
    // at a stable heap address with no `&mut RegShadow` created while `gr0`, `gr1`, and `cb` are
    // live, all outliving those handles.
    let (gr0, gr1, cb) = unsafe {
        (
            shadow.hooked(SmmuMmio::from_mut_ptr(fake_gr0.as_mut_ptr(), 4096), SPACE_GR0),
            shadow.hooked(SmmuMmio::from_mut_ptr(fake_gr1.as_mut_ptr(), 4096), SPACE_GR1),
            // Context bank 5.
            shadow.hooked(SmmuMmio::from_mut_ptr(fake_cb.as_mut_ptr(), 4096), SPACE_CB0 + 5),
        )
    };
    check!(RegShadow::in_use(&gr0) && RegShadow::in_use(&cb));
    check!(RegShadow::in_use(&gr0.raw()));

    // What a "bootloader" left is picked up by the first read, and kept.
    gr0::Cr2::from_value(0x21).write_to(&gr0.raw());
    check_eq!(shadow.global(GlobalReg::Cr2), None);
    check_eq!(gr0::Cr2::read_from(&gr0).reg_value(), 0x21);
    check_eq!(shadow.global(GlobalReg::Cr2), Some(0x21));
    // From then on the shadow answers, whatever the hardware would say.
    gr0::Cr2::from_value(0).write_to(&gr0.raw());
    check_eq!(gr0::Cr2::read_from(&gr0).reg_value(), 0x21);
    // A write goes to both.
    gr0::Cr2::from_value(0x1).write_to(&gr0);
    check_eq!(gr0::Cr2::read_from(&gr0.raw()).reg_value(), 0x1);
    check_eq!(shadow.global(GlobalReg::Cr2), Some(0x1));

    // Indexed registers land in the slot of their index; a bank's registers in Global Register
    // Space 1 are kept with the bank.
    gr0::Smr::from_value(0).set_valid(1).set_id(0x45).write_at(&gr0, 7);
    check_eq!(shadow.smrg(7, SmrgReg::Smr), Some(gr0::Smr::read_at(&gr0.raw(), 7).reg_value()));
    check_eq!(shadow.smrg(6, SmrgReg::Smr), None);
    check_eq!(shadow.smrg(7, SmrgReg::S2cr), None);
    gr1::Cbar::from_value(0).set_cbar_type(CbarType::S1TS2Bypass).write_at(&gr1, 5);
    check_eq!(
        shadow.bank(5, BankReg::Cbar),
        Some(u64::from(gr1::Cbar::read_at(&gr1, 5).reg_value()))
    );
    check_eq!(shadow.bank(4, BankReg::Cbar), None);
    // A 64-bit register, and its low half as the 32-bit formats access it.
    s1cbr::Ttbr0_64Bit::from_value(0x5a05_0000_8000_1000).write_to(&cb);
    check_eq!(shadow.bank(5, BankReg::Ttbr0), Some(0x5a05_0000_8000_1000));
    check_eq!(s1cbr::Ttbr0_32Bit::read_from(&cb).reg_value(), 0x8000_1000);
    // A 64-bit register first seen through its low half is not known until its high half is:
    // a value with a made-up high half must never be written back to the hardware.
    s1cbr::Ttbr1_64Bit::from_value(0x1234_5678_9abc_d000).write_to(&cb.raw());
    check_eq!(s1cbr::Ttbr1_32Bit::read_from(&cb).reg_value(), 0x9abc_d000);
    check_eq!(shadow.bank(5, BankReg::Ttbr1), None);
    check_eq!(s1cbr::Ttbr1_64Bit::read_from(&cb).reg_value(), 0x1234_5678_9abc_d000);
    check_eq!(shadow.bank(5, BankReg::Ttbr1), Some(0x1234_5678_9abc_d000));
    // A write of the low half alone keeps the high half.
    s1cbr::Ttbr1_32Bit::from_value(0x1111_0000).write_to(&cb);
    check_eq!(shadow.bank(5, BankReg::Ttbr1), Some(0x1234_5678_1111_0000));
    check_eq!(s1cbr::Ttbr1_64Bit::read_from(&cb.raw()).reg_value() >> 32, 0x1234_5678);

    // What is beyond the counts we were given is not ours: an access goes straight to the
    // hardware, and nothing is kept of it.
    gr0::Smr::from_value(0).set_valid(1).set_id(0x7).write_at(&gr0.raw(), 8);
    check_eq!(gr0::Smr::read_at(&gr0, 8).id(), 0x7);
    check_eq!(shadow.smrg(8, SmrgReg::Smr), None);
    gr0::Smr::from_value(0).write_at(&gr0.raw(), 8);
    check_eq!(gr0::Smr::read_at(&gr0, 8).reg_value(), 0);
    gr1::Cbar::from_value(0).set_cbar_type(CbarType::S1TS2Fault).write_at(&gr1, 6);
    check_eq!(shadow.bank(6, BankReg::Cbar), None);
    check_eq!(gr1::Cbar::read_at(&gr1.raw(), 6).cbar_type(), CbarType::S1TS2Fault);

    // A register which is not shadowed goes to the hardware each time.
    s1cbr::Fsr::from_value(0x2).write_to(&cb.raw());
    check_eq!(s1cbr::Fsr::read_from(&cb).reg_value(), 0x2);
    s1cbr::Fsr::from_value(0).write_to(&cb.raw());
    check_eq!(s1cbr::Fsr::read_from(&cb).reg_value(), 0);

    // Bank 5 not in use: writes change the shadow only, a register which is not shadowed reads
    // as zero and is not written, and the other pages are unaffected.
    shadow.set_bank_live(5, false);
    check!(!RegShadow::in_use(&cb) && RegShadow::in_use(&gr0));
    let hw_sctlr = s1cbr::Sctlr::read_from(&cb.raw()).reg_value();
    s1cbr::Sctlr::from_value(0).set_m(1).write_to(&cb);
    check_eq!(s1cbr::Sctlr::read_from(&cb.raw()).reg_value(), hw_sctlr);
    check_eq!(s1cbr::Sctlr::read_from(&cb).m(), 1);
    gr1::Cbar::from_value(0).set_cbar_type(CbarType::S1TS2Fault).write_at(&gr1, 5);
    check_eq!(gr1::Cbar::read_at(&gr1.raw(), 5).cbar_type(), CbarType::S1TS2Bypass);
    check_eq!(gr1::Cbar::read_at(&gr1, 5).cbar_type(), CbarType::S1TS2Fault);
    s1cbr::Fsr::from_value(0x2).write_to(&cb.raw());
    check_eq!(s1cbr::Fsr::read_from(&cb).reg_value(), 0);
    s1cbr::Fsr::from_value(0x2).write_to(&cb);
    s1cbr::Tlbsync::from_value(0).write_to(&cb);
    check_eq!(s1cbr::Tlbstatus::read_from(&cb).sactive(), 0);
    gr0::Cr2::from_value(0x3).write_to(&gr0);
    check_eq!(gr0::Cr2::read_from(&gr0.raw()).reg_value(), 0x3);

    // A register never read or written, of a page not in use, reads as zero and is not marked
    // as known.
    check_eq!(s1cbr::Mair0::read_from(&cb).reg_value(), 0);
    check_eq!(shadow.bank(5, BankReg::Mair0), None);

    // In use again: the shadow is what it was left as. Putting it back into the hardware is
    // the caller's business.
    shadow.set_bank_live(5, true);
    check_eq!(s1cbr::Sctlr::read_from(&cb).m(), 1);
    check_eq!(s1cbr::Sctlr::read_from(&cb.raw()).reg_value(), hw_sctlr);

    // The comparison with the hardware finds exactly what differs.
    let mut diffs = 0;
    let mut matched_expected = false;
    // (Of the stream match register groups only: bank 5 was left differing above, on purpose.)
    shadow.set_limits(8, 0);
    let same = shadow.compare_with_hardware(&gr0, &gr1, |_| cb, |_, _, _, _| diffs += 1);
    check!(same);
    check_eq!(diffs, 0);
    gr0::Smr::from_value(0).write_at(&gr0.raw(), 7);
    let same = shadow.compare_with_hardware(
        &gr0,
        &gr1,
        |_| cb,
        |what, ndx, _, _| {
            diffs += 1;
            if what == "SMR" && ndx == 7 {
                matched_expected = true;
            }
        },
    );
    check!(!same);
    check_eq!(diffs, 1);
    check!(matched_expected);

    // Out-of-range `smrg()` / `bank()` queries (including `>= MAX_SHADOWED`) return `None`.
    check_eq!(shadow.smrg(8, SmrgReg::Smr), None);
    check_eq!(shadow.smrg(200, SmrgReg::Smr), None);
    check_eq!(shadow.bank(0, BankReg::Cbar), None);
    check_eq!(shadow.bank(200, BankReg::Cbar), None);

    // `set_global_live` and `set_smrg_live` suppress hardware writes while updating the shadow.
    shadow.set_global_live(false);
    check!(!RegShadow::in_use(&gr0));
    let hw_cr2 = gr0::Cr2::read_from(&gr0.raw()).reg_value();
    gr0::Cr2::from_value(0x77).write_to(&gr0);
    check_eq!(gr0::Cr2::read_from(&gr0.raw()).reg_value(), hw_cr2);
    check_eq!(gr0::Cr2::read_from(&gr0).reg_value(), 0x77);
    shadow.set_global_live(true);
    check!(RegShadow::in_use(&gr0));

    shadow.set_smrg_live(7, false);
    let hw_smr7 = gr0::Smr::read_at(&gr0.raw(), 7).reg_value();
    gr0::Smr::from_value(0).set_valid(1).set_id(0x99).write_at(&gr0, 7);
    check_eq!(gr0::Smr::read_at(&gr0.raw(), 7).reg_value(), hw_smr7);
    check_eq!(gr0::Smr::read_at(&gr0, 7).id(), 0x99);
    shadow.set_smrg_live(7, true);

    // 32-bit upper-half `TTBRn` accesses (`0x24`/`0x2c`, `Part::High`), half-known 64-bit read
    // merging, `fill_all` preserving already-filled and half-filled `TTBRn`, and context-bank
    // `compare_with_hardware`.
    let Ok(mut fake_cb0) = fbl::Array::<u64>::try_new(512) else {
        return false;
    };
    let Ok(shadow2) = RegShadow::new_boxed() else {
        return false;
    };
    shadow2.set_limits(2, 1);
    // SAFETY: `fake_gr0`, `fake_gr1`, and `fake_cb0` are exclusively owned, 8-byte-aligned
    // 4096-byte heap buffers, and `shadow2` is a `Box<RegShadow>` with no `&mut RegShadow`.
    let (gr0_2, gr1_2, cb0) = unsafe {
        (
            shadow2.hooked(SmmuMmio::from_mut_ptr(fake_gr0.as_mut_ptr(), 4096), SPACE_GR0),
            shadow2.hooked(SmmuMmio::from_mut_ptr(fake_gr1.as_mut_ptr(), 4096), SPACE_GR1),
            shadow2.hooked(SmmuMmio::from_mut_ptr(fake_cb0.as_mut_ptr(), 4096), SPACE_CB0),
        )
    };
    // Configure bank 0 as Stage-1 (`S1TS2Bypass`) so Stage-1 registers (`TTBR1`, `MAIR0`) are
    // filled and compared. Seed hardware TTBR0 and TTBR1, then write only TTBR0's high half
    // (`0x24`) while bank 0 is not live so the hardware still has the old high half. A subsequent
    // 64-bit read with bank 0 live must merge the known shadow high half with the hardware low
    // half and return the merged value (not the raw hardware value).
    gr1::Cbar::from_value(0).set_cbar_type(CbarType::S1TS2Bypass).write_at(&gr1_2.raw(), 0);
    s1cbr::Ttbr0_64Bit::from_value(0xaaaa_bbbb_1111_2220).write_to(&cb0.raw());
    shadow2.set_bank_live(0, false);
    cb0.write32(regio::Offset::<u32, regio::RwUnsafe>::new(0x24), 0xdead_beef);
    check_eq!(cb0.read32(regio::Offset::<u32, regio::RwUnsafe>::new(0x24)), 0xdead_beef);
    check_eq!(shadow2.bank(0, BankReg::Ttbr0), None);
    shadow2.set_bank_live(0, true);
    let merged_ttbr0 = s1cbr::Ttbr0_64Bit::read_from(&cb0).reg_value();
    check_eq!(merged_ttbr0, 0xdead_beef_1111_2220);
    check_eq!(shadow2.bank(0, BankReg::Ttbr0), Some(0xdead_beef_1111_2220));

    // Seed TTBR1 in hardware, write only its low half while not live, then run `fill_all` while
    // live: `fill_all` must preserve the already-written low half and fill the unknown high half
    // (and preserve already-filled TTBR0 without clobbering it).
    s1cbr::Ttbr1_64Bit::from_value(0x5555_6666_7777_8880).write_to(&cb0.raw());
    shadow2.set_bank_live(0, false);
    s1cbr::Ttbr1_32Bit::from_value(0x3333_4440).write_to(&cb0);
    shadow2.set_bank_live(0, true);
    // Before `fill_all`, `compare_with_hardware` checks only filled registers (TTBR0 differs from
    // hardware; unfilled registers are not probed/reported).
    let mut cb_diffs = 0;
    let mut saw_ttbr0 = false;
    let same = shadow2.compare_with_hardware(
        &gr0_2,
        &gr1_2,
        |_| cb0,
        |what, ndx, _, _| {
            cb_diffs += 1;
            if what == "TTBR0" && ndx == 0 {
                saw_ttbr0 = true;
            }
        },
    );
    check!(!same);
    check_eq!(cb_diffs, 1);
    check!(saw_ttbr0);

    // Run `fill_all`: TTBR0 stays `0xdead_beef_1111_2220`, TTBR1 merges to `0x5555_6666_3333_4440`,
    // and previously untouched registers like `sACR` and `MAIR0` become filled.
    s1cbr::Mair0::from_value(0x1234_00ff).write_to(&cb0.raw());
    shadow2.fill_all(&gr0_2, &gr1_2, |_| cb0);
    check_eq!(shadow2.bank(0, BankReg::Ttbr0), Some(0xdead_beef_1111_2220));
    check_eq!(shadow2.bank(0, BankReg::Ttbr1), Some(0x5555_6666_3333_4440));
    check_eq!(shadow2.bank(0, BankReg::Mair0), Some(0x1234_00ff));
    check_eq!(cb0.read32(regio::Offset::<u32, regio::RwUnsafe>::new(0x2c)), 0x5555_6666);

    // Sync hardware TTBR0 and TTBR1 to match shadow, then mutate MAIR0 in hardware and verify
    // `compare_with_hardware` detects the context-bank diff.
    s1cbr::Ttbr0_64Bit::from_value(0xdead_beef_1111_2220).write_to(&cb0.raw());
    s1cbr::Ttbr1_64Bit::from_value(0x5555_6666_3333_4440).write_to(&cb0.raw());
    check!(shadow2.compare_with_hardware(&gr0_2, &gr1_2, |_| cb0, |_, _, _, _| {}));
    s1cbr::Mair0::from_value(0).write_to(&cb0.raw());
    let mut mair_diffs = 0;
    let mut saw_mair0 = false;
    let same = shadow2.compare_with_hardware(
        &gr0_2,
        &gr1_2,
        |_| cb0,
        |what, ndx, _, _| {
            mair_diffs += 1;
            if what == "MAIR0" && ndx == 0 {
                saw_mair0 = true;
            }
        },
    );
    check!(!same);
    check_eq!(mair_diffs, 1);
    check!(saw_mair0);

    // Stage-2 context bank (`CbarType::S2Translation`): `fill_bank`/`fill_all`, `hw_replay_bank`,
    // and `compare_with_hardware` skip Stage-1-only registers (`TCR2`, `TTBR1`, `CONTEXTIDR`,
    // `MAIR0`, `MAIR1`), and `hw_replay_bank` clears `s2cbr::Ipafar` (`0x70`) before `SCTLR`.
    let Ok(mut fake_s2_cb) = fbl::Array::<u64>::try_new(512) else {
        return false;
    };
    let Ok(shadow_s2) = RegShadow::new_boxed() else {
        return false;
    };
    shadow_s2.set_limits(1, 1);
    // SAFETY: `fake_gr0`, `fake_gr1`, and `fake_s2_cb` are exclusively owned, 8-byte-aligned
    // 4096-byte heap buffers, and `shadow_s2` is a `Box<RegShadow>` with no `&mut RegShadow`.
    let (_gr0_s2, gr1_s2, cb_s2) = unsafe {
        (
            shadow_s2.hooked(SmmuMmio::from_mut_ptr(fake_gr0.as_mut_ptr(), 4096), SPACE_GR0),
            shadow_s2.hooked(SmmuMmio::from_mut_ptr(fake_gr1.as_mut_ptr(), 4096), SPACE_GR1),
            shadow_s2.hooked(SmmuMmio::from_mut_ptr(fake_s2_cb.as_mut_ptr(), 4096), SPACE_CB0),
        )
    };
    gr1::Cbar::from_value(0).set_cbar_type(CbarType::S2Translation).write_at(&gr1_s2.raw(), 0);
    s1cbr::Sctlr::from_value(0).set_m(1).write_to(&cb_s2.raw());
    s1cbr::Tcr::from_value(0x1234).write_to(&cb_s2.raw());
    s1cbr::Ttbr0_64Bit::from_value(0x0000_0000_8000_0000).write_to(&cb_s2.raw());
    // Seed non-zero sentinels in Stage-1-only offsets and `IPAFAR` (`0x70`).
    s1cbr::Mair0::from_value(0xbeef_cafe).write_to(&cb_s2.raw());
    s1cbr::Ttbr1_64Bit::from_value(0x1122_3344_5566_7788).write_to(&cb_s2.raw());
    cb_s2.raw().write64(regio::Offset::<u64, regio::RwUnsafe>::new(0x70), 0xdead_0000_beef_0000);

    shadow_s2.fill_bank(&gr1_s2, &cb_s2, 0);
    check_eq!(shadow_s2.bank(0, BankReg::Mair0), None);
    check_eq!(shadow_s2.bank(0, BankReg::Ttbr1), None);
    check_eq!(shadow_s2.bank(0, BankReg::Tcr2), None);
    check_eq!(shadow_s2.bank(0, BankReg::Contextidr), None);
    check_eq!(shadow_s2.bank(0, BankReg::Mair1), None);
    check_eq!(shadow_s2.bank(0, BankReg::Tcr), Some(0x1234));
    check_eq!(shadow_s2.bank(0, BankReg::Ttbr0), Some(0x0000_0000_8000_0000));

    // Replay into hardware: `IPAFAR` (`0x70`) must be cleared, and Stage-1-only offsets untouched.
    shadow_s2.hw_replay_bank(&gr1_s2, &cb_s2, 0);
    check_eq!(cb_s2.raw().read64(regio::Offset::<u64, regio::RwUnsafe>::new(0x70)), 0);
    check_eq!(s1cbr::Mair0::read_from(&cb_s2.raw()).reg_value(), 0xbeef_cafe);
    check_eq!(s1cbr::Ttbr1_64Bit::read_from(&cb_s2.raw()).reg_value(), 0x1122_3344_5566_7788);
    check!(shadow_s2.compare_bank_with_hardware(&gr1_s2, &cb_s2, 0, |_, _, _, _| {}));

    true
}

/// Tests `SmmuV2::prepare_power_off` and `SmmuV2::reinit_after_power_on` over fake registers:
/// `BAD_STATE` while `On`, idempotent power-off, `Disabled` mode, simulated register loss across
/// power-off with off-state BTI lifecycle operations, `shadow_matches_hardware_for_test()`, and
/// latched context fault harvesting in `power_stop_bank`.
#[cfg(ktest)]
pub fn test_v2_power_off_and_reinit() -> bool {
    use super::registers::ClientPd;
    use super::smmu::SmmuV2;
    use crate::arm_smmu::common::ArmSmmuMode;
    use crate::arm_smmu::v2::BtiMode;

    dprintf!(INFO, "[Backend: Rust->Rust] SMMUv2 power-off and re-init\n");

    // 1. Disabled mode: `reinit_after_power_on` returns `BAD_STATE` while `On`; `prepare_power_off`
    //    is idempotent; `reinit_after_power_on` succeeds from `Off`.
    {
        let Ok(smmu) =
            SmmuV2::create_for_unit_test_with_params(ArmSmmuMode::Disabled, 0x0920_0000, 2, false)
        else {
            return false;
        };
        let smmu = TestUnitSmmu(Some(smmu));
        check_eq!(smmu.reinit_after_power_on(), Err(Status::BAD_STATE));
        check_eq!(smmu.prepare_power_off(), Ok(()));
        check_eq!(smmu.prepare_power_off(), Ok(()));
        check_eq!(smmu.reinit_after_power_on(), Ok(()));
        check_eq!(smmu.reinit_after_power_on(), Err(Status::BAD_STATE));
    }

    // 2. Enforced mode: power-off, simulated register loss (clobbering SMR/CB registers while
    //    preserving ID registers), off-state BTI create/quarantine/release/shutdown, re-init,
    //    `shadow_matches_hardware_for_test()`, and latched-fault harvesting in `power_stop_bank`.
    {
        let Ok(smmu) =
            SmmuV2::create_for_unit_test_with_params(ArmSmmuMode::Enforced, 0x0921_0000, 3, false)
        else {
            return false;
        };
        let smmu = TestUnitSmmu(Some(smmu));

        check_eq!(smmu.reinit_after_power_on(), Err(Status::BAD_STATE));

        // Create a BTI while `On`, then power off.
        let Ok(bti_on) = smmu.create_bti(0x0010) else {
            return false;
        };
        let cb_on = bti_on.cb_ndx();
        check!(cb_on < smmu.num_cbs());
        check!(smmu.shadow_matches_hardware_for_test());

        // Latch a synthetic fault in `bti_on`'s context bank before `prepare_power_off` to verify
        // `power_stop_bank` harvests it and puts `bti_on` into `Fault` mode.
        s1cbr::Fsr::from_value(1 << 1).write_to(&smmu.get_cb_base(cb_on).raw());
        check_eq!(smmu.prepare_power_off(), Ok(()));
        check_eq!(smmu.prepare_power_off(), Ok(()));
        {
            ksync::lock!(let bti_guard = bti_on.lock_lock());
            check_eq!(*bti_guard.mode(), BtiMode::Fault);
        }

        // Simulate power loss on programmable registers (keeping ID registers intact): corrupt
        // `sCR0` (reset `CLIENTPD = Disabled`), SMRs, and context bank `SCTLR`.
        let gr0_raw = smmu.gr0_base().raw();
        gr0::Cr0::from_value(0).set_clientpd(ClientPd::Disabled).write_to(&gr0_raw);
        gr0::Smr::from_value(0xdead_beef).write_at(&gr0_raw, 0);
        s1cbr::Sctlr::from_value(0).write_to(&smmu.get_cb_base(cb_on).raw());

        // While off, release quarantine on `bti_on`, create a second BTI `bti_off`, and create +
        // shut down a third transient BTI.
        bti_on.release_quarantine();
        {
            ksync::lock!(let bti_guard = bti_on.lock_lock());
            check_eq!(*bti_guard.mode(), BtiMode::Translation);
        }
        let Ok(bti_off) = smmu.create_bti(0x0020) else {
            return false;
        };
        let Ok(bti_transient) = smmu.create_bti(0x0030) else {
            return false;
        };
        bti_transient.on_dispatcher_zero_handles();
        drop(bti_transient);

        // Re-initialize after power-on: shadow must be replayed and match hardware.
        check_eq!(smmu.reinit_after_power_on(), Ok(()));
        check!(smmu.shadow_matches_hardware_for_test());
        check_eq!(gr0::Cr0::read_from(&gr0_raw).clientpd(), ClientPd::Enabled);

        bti_off.on_dispatcher_zero_handles();
        bti_on.on_dispatcher_zero_handles();
        drop(bti_off);
        drop(bti_on);
    }

    true
}

/// Tests `console::order_args` option reordering for `k smmuv2`.
pub fn test_console_order_args() -> bool {
    use super::console::{ConsoleArg, MAX_CONSOLE_ARGS, order_args};

    let check_case = |input: &[&str], expected: &[&str]| -> bool {
        let mut in_buf = [ConsoleArg { str_val: "", u: 0 }; MAX_CONSOLE_ARGS];
        for (i, &tok) in input.iter().enumerate() {
            in_buf[i] = ConsoleArg { str_val: tok, u: i as u64 };
        }
        let mut out_buf = [ConsoleArg { str_val: "", u: 0 }; MAX_CONSOLE_ARGS];
        let Ok(ordered) = order_args(&in_buf[..input.len()], &mut out_buf) else {
            return false;
        };
        check_eq!(ordered.len(), expected.len());
        for (got, &want) in ordered.iter().zip(expected.iter()) {
            check_eq!(got.str_val, want);
        }
        true
    };

    check!(check_case(
        &["smmuv2", "--id", "1", "show", "all"],
        &["smmuv2", "show", "all", "--id", "1"]
    ));
    check!(check_case(
        &["smmuv2", "show", "--id", "1", "all"],
        &["smmuv2", "show", "all", "--id", "1"]
    ));
    check!(check_case(&["smmuv2", "show", "-v", "all"], &["smmuv2", "show", "all", "-v"]));
    check!(check_case(
        &["smmuv2", "show", "bti", "-v", "3"],
        &["smmuv2", "show", "bti", "3", "-v"]
    ));
    check!(check_case(&["smmuv2", "show", "all", "--id"], &["smmuv2", "show", "all", "--id"]));
    check!(check_case(
        &["smmuv2", "--id", "--id", "3", "show"],
        &["smmuv2", "3", "show", "--id", "--id"]
    ));
    check!(check_case(
        &["smmuv2", "--id", "1", "show", "--id", "2", "all"],
        &["smmuv2", "show", "all", "--id", "1", "--id", "2"]
    ));

    // Buffer too small (`args.len() > out.len()`) must fail with `INVALID_ARGS`.
    let in_args = [
        ConsoleArg { str_val: "smmuv2", u: 0 },
        ConsoleArg { str_val: "show", u: 0 },
        ConsoleArg { str_val: "all", u: 0 },
    ];
    let mut small_out = [ConsoleArg { str_val: "", u: 0 }; 2];
    check_eq!(order_args(&in_args, &mut small_out).err(), Some(Status::INVALID_ARGS));

    true
}

/// Tests `effective_smrg_and_cb_counts` boundary checks and override clamping.
pub fn test_effective_smrg_and_cb_counts() -> bool {
    use super::smmu::effective_smrg_and_cb_counts;

    // 128 is the maximum architecturally valid count for both SMRGs and context banks.
    check_eq!(effective_smrg_and_cb_counts(128, 128, 0, 0), Ok((128, 128)));
    check_eq!(effective_smrg_and_cb_counts(16, 8, 0, 0), Ok((16, 8)));

    // Reserved counts (> 128) must be rejected with `Status::NOT_SUPPORTED`.
    check_eq!(effective_smrg_and_cb_counts(129, 128, 0, 0), Err(Status::NOT_SUPPORTED));
    check_eq!(effective_smrg_and_cb_counts(128, 129, 0, 0), Err(Status::NOT_SUPPORTED));
    check_eq!(effective_smrg_and_cb_counts(255, 16, 0, 0), Err(Status::NOT_SUPPORTED));
    check_eq!(effective_smrg_and_cb_counts(16, 255, 0, 0), Err(Status::NOT_SUPPORTED));

    // Overrides that clamp raw > 128 down to <= 128 are accepted; overrides > 128 are still rejected.
    check_eq!(effective_smrg_and_cb_counts(200, 200, 128, 64), Ok((128, 64)));
    check_eq!(effective_smrg_and_cb_counts(200, 16, 129, 0), Err(Status::NOT_SUPPORTED));
    check_eq!(effective_smrg_and_cb_counts(16, 200, 0, 129), Err(Status::NOT_SUPPORTED));

    true
}

/// Tests `promised_id_registers` and `check_promised_id_registers` for off-at-boot SMMUv2 configs.
pub fn test_promised_id_registers() -> bool {
    use super::reg_shadow::MAX_SHADOWED;
    use super::smmu::{check_promised_id_registers, promised_id_registers};
    use zbi::{ArmSmmuV2Flags, DcfgArmSmmuV2Driver, DcfgArmSmmuV2Params};

    let empty_params = DcfgArmSmmuV2Params {
        flags: ArmSmmuV2Flags::empty(),
        numpagendxb: 0,
        numsidb: 0,
        oas: 0,
        reserved: 0,
    };
    let base_params = DcfgArmSmmuV2Params {
        flags: ArmSmmuV2Flags::OFF_AT_BOOT | ArmSmmuV2Flags::S1_TS | ArmSmmuV2Flags::PAGESIZE,
        numpagendxb: 3,
        numsidb: 10,
        oas: 4,
        reserved: 0,
    };

    // Keep `DcfgArmSmmuV2Driver` (~1.5 KiB) off the 8 KiB kernel stack.
    let Ok(zeroed) = kalloc::Box::<DcfgArmSmmuV2Driver>::try_new_zeroed() else {
        return false;
    };
    // SAFETY: `DcfgArmSmmuV2Driver` is a `#[repr(C)]` ZBI POD struct for which all-zeroes is valid.
    let mut cfg = unsafe { zeroed.assume_init() };
    cfg.mmio_phys = 0x1000_0000;

    let mut eval_promised =
        |params: DcfgArmSmmuV2Params, smrs: u32, cbs: u32, need_counts: bool| {
            cfg.num_smr_override = smrs;
            cfg.num_context_banks_override = cbs;
            cfg.params = params;
            cfg.reserved = [0; 20];
            promised_id_registers(&cfg, need_counts)
        };

    // 1. Powered at boot (empty params or MMU_500 only) -> Ok(None).
    check_eq!(eval_promised(empty_params, 8, 8, true), Ok(None));
    check_eq!(
        eval_promised(
            DcfgArmSmmuV2Params { flags: ArmSmmuV2Flags::MMU_500, ..empty_params },
            0,
            0,
            true
        ),
        Ok(None)
    );

    // 2. Unknown flag bit, DO_NOT_USE, non-zero params.reserved, and non-zero driver.reserved ->
    //    Err(INVALID_ARGS) even when OFF_AT_BOOT == 0 or need_counts == false.
    let undef_flag = ArmSmmuV2Flags::from_bits_retain(1 << 15);
    for bad_flag in [undef_flag, ArmSmmuV2Flags::DO_NOT_USE] {
        let on_bad = DcfgArmSmmuV2Params { flags: bad_flag, ..empty_params };
        let off_bad = DcfgArmSmmuV2Params { flags: base_params.flags | bad_flag, ..base_params };
        check_eq!(eval_promised(on_bad, 8, 8, true), Err(Status::INVALID_ARGS));
        check_eq!(eval_promised(on_bad, 0, 0, false), Err(Status::INVALID_ARGS));
        check_eq!(eval_promised(off_bad, 8, 8, true), Err(Status::INVALID_ARGS));
        check_eq!(eval_promised(off_bad, 8, 8, false), Err(Status::INVALID_ARGS));
    }
    check_eq!(
        eval_promised(DcfgArmSmmuV2Params { reserved: 1, ..empty_params }, 8, 8, true),
        Err(Status::INVALID_ARGS)
    );
    check_eq!(
        eval_promised(DcfgArmSmmuV2Params { reserved: 1, ..base_params }, 8, 8, false),
        Err(Status::INVALID_ARGS)
    );

    // 2b. Off-at-boot-only flags/fields set when OFF_AT_BOOT is clear -> Err(INVALID_ARGS).
    for inactive in [
        DcfgArmSmmuV2Params { flags: ArmSmmuV2Flags::S1_TS, ..empty_params },
        DcfgArmSmmuV2Params { flags: ArmSmmuV2Flags::PAGESIZE, ..empty_params },
        DcfgArmSmmuV2Params { numpagendxb: 1, ..empty_params },
        DcfgArmSmmuV2Params { numsidb: 1, ..empty_params },
        DcfgArmSmmuV2Params { oas: 1, ..empty_params },
    ] {
        check_eq!(eval_promised(inactive, 8, 8, true), Err(Status::INVALID_ARGS));
    }

    // 2c. Out-of-range off-at-boot integer fields -> Err(INVALID_ARGS).
    for oob in [
        DcfgArmSmmuV2Params { numpagendxb: 8, ..base_params },
        DcfgArmSmmuV2Params { numsidb: 16, ..base_params },
        DcfgArmSmmuV2Params { oas: 8, ..base_params },
    ] {
        check_eq!(eval_promised(oob, 8, 8, true), Err(Status::INVALID_ARGS));
        check_eq!(eval_promised(oob, 8, 8, false), Err(Status::INVALID_ARGS));
    }

    // 3. need_counts == true: rejects 0, > MAX_SHADOWED, and num_context_banks_override > reg_page_cnt.
    //    NUMPAGENDXB == 3 -> reg_page_cnt = 1 << 4 = 16.
    check_eq!(eval_promised(base_params, 0, 8, true), Err(Status::INVALID_ARGS));
    check_eq!(eval_promised(base_params, 8, 0, true), Err(Status::INVALID_ARGS));
    check_eq!(
        eval_promised(base_params, (MAX_SHADOWED as u32) + 1, 8, true),
        Err(Status::INVALID_ARGS)
    );
    check_eq!(
        eval_promised(base_params, 8, (MAX_SHADOWED as u32) + 1, true),
        Err(Status::INVALID_ARGS)
    );
    check_eq!(eval_promised(base_params, 8, 17, true), Err(Status::INVALID_ARGS));

    // Valid counts synthesize the expected IDR0/IDR1/IDR2 fields and IDR7 == 0.
    let Ok(Some(ids)) = eval_promised(base_params, 24, 12, true) else {
        return false;
    };
    let p0 = gr0::Idr0::from_value(ids[0]);
    let p1 = gr0::Idr1::from_value(ids[1]);
    let p2 = gr0::Idr2::from_value(ids[2]);
    check_eq!(p0.s1ts(), 1);
    check_eq!(p0.sms(), 1);
    check_eq!(p0.numirpt(), 1);
    check_eq!(p0.numsidb(), 10);
    check_eq!(p0.numsmrg(), 24);
    check_eq!(p1.pagesize(), 1);
    check_eq!(p1.numpagendxb(), 3);
    check_eq!(p1.numcb(), 12);
    check_eq!(p2.oas(), 4);
    check_eq!(p2.ptfsv8_4kb(), 1);
    check_eq!(ids[3], 0);

    // 4. need_counts == false: accepts 0 and out-of-range (> 255) overrides without panicking and
    //    zeroes numsmrg and numcb in the synthesized IDR0/IDR1.
    for (smrs, cbs) in [(0u32, 0u32), (300u32, 512u32)] {
        let Ok(Some(no_count_ids)) = eval_promised(base_params, smrs, cbs, false) else {
            return false;
        };
        check_eq!(gr0::Idr0::from_value(no_count_ids[0]).numsmrg(), 0);
        check_eq!(gr0::Idr1::from_value(no_count_ids[1]).numcb(), 0);
    }

    // 5. check_promised_id_registers: exact match, arbitrary IDR7, and monotonic-higher pass;
    //    missing required features, mismatched layout, or smaller counts/capabilities fail.
    let promised = [ids[0], ids[1], ids[2]];
    let exact_now = [ids[0], ids[1], ids[2], 0x21];
    check_eq!(check_promised_id_registers(promised, exact_now), Ok(()));

    let mut more_n0 = gr0::Idr0::from_value(ids[0]);
    more_n0.set_numsmrg(32).set_numsidb(12);
    let mut more_n1 = gr0::Idr1::from_value(ids[1]);
    more_n1.set_numcb(16);
    let mut more_n2 = gr0::Idr2::from_value(ids[2]);
    more_n2.set_oas(5);
    check_eq!(
        check_promised_id_registers(
            promised,
            [more_n0.reg_value(), more_n1.reg_value(), more_n2.reg_value(), 0xff]
        ),
        Ok(())
    );
    // Also check s1ts promised=0, now=1 passes.
    let Ok(Some(no_s1ts_ids)) = eval_promised(
        DcfgArmSmmuV2Params {
            flags: base_params.flags.difference(ArmSmmuV2Flags::S1_TS),
            ..base_params
        },
        24,
        12,
        true,
    ) else {
        return false;
    };
    check_eq!(
        check_promised_id_registers(
            [no_s1ts_ids[0], no_s1ts_ids[1], no_s1ts_ids[2]],
            [ids[0], ids[1], ids[2], 0]
        ),
        Ok(())
    );

    // Non-zero driver.reserved tail -> Err(INVALID_ARGS).
    drop(eval_promised);
    cfg.num_smr_override = 8;
    cfg.num_context_banks_override = 8;
    cfg.params = empty_params;
    cfg.reserved = [0; 20];
    cfg.reserved[19] = 1;
    check_eq!(promised_id_registers(&cfg, true), Err(Status::INVALID_ARGS));

    // Negative cases:
    let mut bad = gr0::Idr0::from_value(ids[0]);
    bad.set_sms(0);
    check!(check_promised_id_registers(promised, [bad.reg_value(), ids[1], ids[2], 0]).is_err());

    let mut bad = gr0::Idr0::from_value(ids[0]);
    bad.set_numirpt(0);
    check!(check_promised_id_registers(promised, [bad.reg_value(), ids[1], ids[2], 0]).is_err());

    let mut bad = gr0::Idr1::from_value(ids[1]);
    bad.set_pagesize(0);
    check!(check_promised_id_registers(promised, [ids[0], bad.reg_value(), ids[2], 0]).is_err());

    let mut bad = gr0::Idr1::from_value(ids[1]);
    bad.set_numpagendxb(2);
    check!(check_promised_id_registers(promised, [ids[0], bad.reg_value(), ids[2], 0]).is_err());

    let mut bad = gr0::Idr0::from_value(ids[0]);
    bad.set_numsmrg(23);
    check!(check_promised_id_registers(promised, [bad.reg_value(), ids[1], ids[2], 0]).is_err());

    let mut bad = gr0::Idr1::from_value(ids[1]);
    bad.set_numcb(11);
    check!(check_promised_id_registers(promised, [ids[0], bad.reg_value(), ids[2], 0]).is_err());

    let mut bad = gr0::Idr0::from_value(ids[0]);
    bad.set_numsidb(9);
    check!(check_promised_id_registers(promised, [bad.reg_value(), ids[1], ids[2], 0]).is_err());

    let mut bad = gr0::Idr0::from_value(ids[0]);
    bad.set_s1ts(0);
    check!(check_promised_id_registers(promised, [bad.reg_value(), ids[1], ids[2], 0]).is_err());

    let mut bad = gr0::Idr2::from_value(ids[2]);
    bad.set_oas(3);
    check!(check_promised_id_registers(promised, [ids[0], ids[1], bad.reg_value(), 0]).is_err());

    // Missing PTFSv8_4kB must be rejected, and ahead of page-size/page-count/count mismatches.
    let mut bad_p0 = gr0::Idr0::from_value(ids[0]);
    bad_p0.set_numsmrg(1);
    let mut bad_p1 = gr0::Idr1::from_value(ids[1]);
    bad_p1.set_pagesize(0).set_numpagendxb(0).set_numcb(1);
    let mut bad_p2 = gr0::Idr2::from_value(ids[2]);
    bad_p2.set_ptfsv8_4kb(0);
    check_eq!(
        check_promised_id_registers(
            promised,
            [bad_p0.reg_value(), bad_p1.reg_value(), bad_p2.reg_value(), 0]
        ),
        Err("it does not support the AArch64 translation format with 4KB pages")
    );

    true
}

/// In-kernel `k ut arm_smmu_v2` suite of the SMMUv2 component unit tests.
#[cfg(ktest)]
#[unittest::suite(name = "arm_smmu_v2")]
mod ktest_suite {
    /// Tests `SmrValue` and `SmrValueIter`.
    #[test]
    fn smr_value_and_iter() {
        unittest::assert_true!(super::test_smr_value_and_iter());
    }

    /// Tests `StreamMatchRegGroup`.
    #[test]
    fn stream_match_reg_group() {
        unittest::assert_true!(super::test_stream_match_reg_group());
    }

    /// Tests `ContextBank`.
    #[test]
    fn context_bank() {
        unittest::assert_true!(super::test_context_bank());
    }

    /// Tests register definitions and bitfields.
    #[test]
    fn registers_and_bitfields() {
        unittest::assert_true!(super::test_registers_and_bitfields());
    }

    /// Tests `SmmuV2Bti` end-of-life, orphaning, and quarantine warning emission.
    #[test]
    fn smmu_bti_orphan_and_quarantine_end_of_life() {
        unittest::assert_true!(super::test_smmu_bti_orphan_and_quarantine_end_of_life());
    }

    /// Tests SMMUv2 hardening behaviors.
    #[test]
    fn smmu_v2_hardening() {
        unittest::assert_true!(super::test_smmu_v2_hardening());
    }

    /// Tests the register shadow.
    #[test]
    fn reg_shadow() {
        unittest::assert_true!(super::test_reg_shadow());
    }

    /// Tests `SmmuV2::prepare_power_off` and `SmmuV2::reinit_after_power_on`.
    #[test]
    fn power_off_and_reinit() {
        unittest::assert_true!(super::test_v2_power_off_and_reinit());
    }

    /// Tests `console::order_args`.
    #[test]
    fn console_order_args() {
        unittest::assert_true!(super::test_console_order_args());
    }

    /// Tests `effective_smrg_and_cb_counts`.
    #[test]
    fn effective_smrg_and_cb_counts() {
        unittest::assert_true!(super::test_effective_smrg_and_cb_counts());
    }

    /// Tests `promised_id_registers` and `check_promised_id_registers`.
    #[test]
    fn promised_id_registers() {
        unittest::assert_true!(super::test_promised_id_registers());
    }
}
