// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Native Rust unit tests for the ARM SMMUv3 driver components.
//!
//! Like `arm_smmu/unit_tests.rs`, this module is shared between the standalone host test binary
//! and the in-kernel `#[cfg(ktest)]` suite, so tests return `bool` rather than panicking.
//!
//! The expected values of the structure layout tests are written out as raw numbers worked out
//! by hand from the tables in Arm IHI 0070H.a, not built from the driver's own field accessors.

use debug::dprintf;
use zx_status::Status;

use super::registers::page1::{EventqCons, EventqProd};
use super::registers::{
    Aidr, CmdqBase, CmdqCons, CmdqProd, Cr0, Cr0Ack, Cr1, Cr2, EventqBase, EventqIrqCfg0,
    EventqIrqCfg1, EventqIrqCfg2, Gbpa, Gerror, GerrorIrqCfg0, GerrorIrqCfg1, GerrorIrqCfg2,
    GerrorN, Idr0, Idr1, Idr3, Idr5, IrqCtrl, IrqCtrlAck, StrtabBase, StrtabBaseCfg, oas_bits,
};
use super::structures::{
    CdDw0, CdDw1, Cmd, EVT_F_PERMISSION, EVT_F_TRANSLATION, EventRecord, L1Std, SteConfig, SteDw0,
    SteDw1, event_code_to_string,
};
use super::utils::{LogLimiter, MAX_STREAMS_PER_BTI, StreamIdSet};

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

/// Tests register offsets and a sample of field positions against IHI 0070H.a section 6.3.
pub fn test_v3_registers() -> bool {
    check_eq!(Idr0::OFFSET, 0x00);
    check_eq!(Idr1::OFFSET, 0x04);
    check_eq!(Idr3::OFFSET, 0x0c);
    check_eq!(Idr5::OFFSET, 0x14);
    check_eq!(Aidr::OFFSET, 0x1c);
    check_eq!(Cr0::OFFSET, 0x20);
    check_eq!(Cr0Ack::OFFSET, 0x24);
    check_eq!(Cr1::OFFSET, 0x28);
    check_eq!(Cr2::OFFSET, 0x2c);
    check_eq!(Gbpa::OFFSET, 0x44);
    check_eq!(IrqCtrl::OFFSET, 0x50);
    check_eq!(IrqCtrlAck::OFFSET, 0x54);
    check_eq!(Gerror::OFFSET, 0x60);
    check_eq!(GerrorN::OFFSET, 0x64);
    check_eq!(GerrorIrqCfg0::OFFSET, 0x68);
    check_eq!(GerrorIrqCfg1::OFFSET, 0x70);
    check_eq!(GerrorIrqCfg2::OFFSET, 0x74);
    check_eq!(StrtabBase::OFFSET, 0x80);
    check_eq!(StrtabBaseCfg::OFFSET, 0x88);
    check_eq!(CmdqBase::OFFSET, 0x90);
    check_eq!(CmdqProd::OFFSET, 0x98);
    check_eq!(CmdqCons::OFFSET, 0x9c);
    check_eq!(EventqBase::OFFSET, 0xa0);
    check_eq!(EventqProd::OFFSET, 0xa8);
    check_eq!(EventqCons::OFFSET, 0xac);
    check_eq!(EventqIrqCfg0::OFFSET, 0xb0);
    check_eq!(EventqIrqCfg1::OFFSET, 0xb8);
    check_eq!(EventqIrqCfg2::OFFSET, 0xbc);

    // IDR0: ST_LEVEL[28:27] = 1, STALL_MODEL[25:24] = 2, ASID16[12], COHACC[4], TTF[3:2] = 2,
    // S1P[1].
    let idr0 = Idr0::from_value((1 << 27) | (2 << 24) | (1 << 12) | (1 << 4) | (2 << 2) | (1 << 1));
    check_eq!(idr0.st_level(), 1);
    check_eq!(idr0.stall_model(), 2);
    check_eq!(idr0.asid16(), 1);
    check_eq!(idr0.cohacc(), 1);
    check_eq!(idr0.ttf(), 2);
    check_eq!(idr0.s1p(), 1);
    check_eq!(idr0.s2p(), 0);

    // IDR1: CMDQS[25:21] = 8, EVENTQS[20:16] = 7, SIDSIZE[5:0] = 16.
    let idr1 = Idr1::from_value((8 << 21) | (7 << 16) | 16);
    check_eq!(idr1.cmdqs(), 8);
    check_eq!(idr1.eventqs(), 7);
    check_eq!(idr1.sidsize(), 16);
    check_eq!(idr1.tables_preset(), 0);

    check_eq!(Idr3::from_value(1 << 10).ril(), 1);
    check_eq!(Idr5::from_value((1 << 4) | 5).gran4k(), 1);
    check_eq!(Idr5::from_value((1 << 4) | 5).oas(), 5);
    check_eq!(oas_bits(5), Some(48));
    check_eq!(oas_bits(0), Some(32));

    let mut cr0 = Cr0::from_value(0);
    cr0.set_smmuen(1).set_eventqen(1).set_cmdqen(1);
    check_eq!(cr0.reg_value(), 0b1101);

    let mut cr1 = Cr1::from_value(0);
    cr1.set_table_sh(3).set_table_oc(1).set_table_ic(1).set_queue_sh(3).set_queue_oc(1);
    cr1.set_queue_ic(1);
    check_eq!(cr1.reg_value(), 0xd75);

    let mut cr2 = Cr2::from_value(0);
    cr2.set_ptm(1);
    check_eq!(cr2.reg_value(), 0x4);

    let mut gbpa = Gbpa::from_value(0);
    gbpa.set_update(1).set_abort(1);
    check_eq!(gbpa.reg_value(), 0x8010_0000);

    let mut cfg = StrtabBaseCfg::from_value(0);
    cfg.set_fmt(1).set_split(6).set_log2size(16);
    check_eq!(cfg.reg_value(), (1 << 16) | (6 << 6) | 16);

    let mut base = StrtabBase::from_value(0);
    base.set_ra(1).set_addr(0x1234_5000 >> 6);
    check_eq!(base.reg_value(), (1u64 << 62) | 0x1234_5000);

    let mut cmdq = CmdqBase::from_value(0);
    cmdq.set_ra(1).set_addr(0x8000_3000 >> 5).set_log2size(8);
    check_eq!(cmdq.reg_value(), (1u64 << 62) | 0x8000_3000 | 8);

    let cons = CmdqCons::from_value((2 << 24) | 0x1ff);
    check_eq!(cons.err(), 2);
    check_eq!(cons.rd(), 0x1ff);

    let prod = EventqProd::from_value((1 << 31) | 0x85);
    check_eq!(prod.ovflg(), 1);
    check_eq!(prod.wr(), 0x85);
    true
}

/// Tests the stream table entry, context descriptor, and level 1 descriptor encodings.
pub fn test_v3_config_structures() -> bool {
    // L1STD: L2Ptr[55:6], Span[4:0] = SPLIT + 1 = 7.
    let l1 = L1Std::for_leaf(0x8765_4000);
    check_eq!(l1.reg_value(), 0x8765_4007);
    check!(l1.is_valid());
    check_eq!(l1.leaf_paddr(), 0x8765_4000);
    check!(!L1Std::from_value(0).is_valid());

    // STE doubleword 0: V[0], Config[3:1], S1Fmt[5:4], S1ContextPtr[55:6], S1CDMax[63:59].
    check_eq!(SteDw0::quiet_abort().reg_value(), 0x1);
    check_eq!(SteDw0::bypass().reg_value(), 0x9);
    let s1 = SteDw0::stage1(0x1_2345_6040);
    check_eq!(s1.reg_value(), 0x1_2345_604b);
    check_eq!(s1.cd_paddr(), 0x1_2345_6040);
    check_eq!(s1.config(), SteConfig::Stage1);
    check_eq!(s1.s1fmt(), 0);
    check_eq!(s1.s1cdmax(), 0);
    check!(s1.v());
    // Every reserved `0b0xx` Config value behaves as abort.
    check_eq!(SteDw0::from_value(0x7).config(), SteConfig::Abort);

    // STE doubleword 1 (structure bit n is at bit n - 64): S1CIR[67:66] = 1, S1COR[69:68] = 1,
    // S1CSH[71:70] = 3, S1STALLD[91], STRW[95:94] = 0, SHCFG[109:108] = 1, PRIVCFG[113:112] = 2.
    check_eq!(SteDw1::driver_constant(true, true, true).reg_value(), 0x0002_1000_0800_00d4);
    check_eq!(SteDw1::driver_constant(false, true, true).reg_value(), 0x0002_1000_0000_00d4);
    // Without the privilege override, `PRIVCFG` is reserved and left zero.
    check_eq!(SteDw1::driver_constant(false, false, true).reg_value(), 0x0000_1000_0000_00d4);
    // Without the attribute-types override, `SHCFG` is also `RES0` and left zero.
    check_eq!(SteDw1::driver_constant(false, false, false).reg_value(), 0x0000_0000_0000_00d4);

    // CD doubleword 0: T0SZ[5:0] = 16, TG0[7:6] = 0, IR0[9:8] = 1, OR0[11:10] = 1,
    // SH0[13:12] = 3, EPD0[14] = 0, T1SZ[21:16] = 16, TG1[23:22] = 2, EPD1[30], V[31],
    // IPS[34:32] = 5, AA64[41], S[44] = 0, R[45], A[46], ASET[47], ASID[63:48].
    let cd = CdDw0::stage1(0x5a03, 5, 16, true);
    check_eq!(cd.reg_value(), 0x5a03_e205_c090_3510);
    let quiet = CdDw0::stage1(0x5a03, 5, 16, false);
    // Only R (bit 45) differs between the recording and the quiet form.
    check_eq!(cd.reg_value() ^ quiet.reg_value(), 1 << 45);
    check!(!quiet.r());
    check!(quiet.v());
    check!(!quiet.epd0());
    check!(quiet.epd1());
    check!(!quiet.ha());
    check!(!quiet.hd());

    // CD doubleword 1: TTB0[119:68] holds address bits [55:4].
    let ttb = CdDw1::for_root(0x4_5678_9000);
    check_eq!(ttb.reg_value(), 0x4_5678_9000);
    check_eq!(ttb.root_paddr(), 0x4_5678_9000);
    true
}

/// Tests command encodings against IHI 0070H.a chapter 4.
pub fn test_v3_commands() -> bool {
    let cmd = Cmd::cfgi_ste(0x1234, true);
    check_eq!(cmd.dw0.reg_value(), 0x0000_1234_0000_0003);
    check_eq!(cmd.dw1.reg_value(), 1);
    check_eq!(cmd.dw0.stream_id(), 0x1234);
    let cmd = Cmd::cfgi_ste(0xffff, false);
    check_eq!(cmd.dw0.reg_value(), 0x0000_ffff_0000_0003);
    check_eq!(cmd.dw1.reg_value(), 0);

    let cmd = Cmd::cfgi_all();
    check_eq!(cmd.dw0.reg_value(), 0x04);
    check_eq!(cmd.dw1.reg_value(), 31);

    let cmd = Cmd::tlbi_nh_asid(0x5a01);
    check_eq!(cmd.dw0.reg_value(), 0x5a01_0000_0000_0011);
    check_eq!(cmd.dw1.reg_value(), 0);

    // Address[63:12] is at command bits [127:76], Leaf at bit 64.
    let cmd = Cmd::tlbi_nh_va(0x5a01, 0x20_3000, false);
    check_eq!(cmd.dw0.reg_value(), 0x5a01_0000_0000_0012);
    check_eq!(cmd.dw1.reg_value(), 0x20_3000);
    let cmd = Cmd::tlbi_nh_va(0x5a01, 0x20_3000, true);
    check_eq!(cmd.dw1.reg_value(), 0x20_3001);

    // Range form: SCALE[24:20], NUM[16:12], TG[75:74] = 1.
    let cmd = Cmd::tlbi_nh_va_range(0x5a01, 0x20_3000, 3, 4, true);
    check_eq!(cmd.dw0.reg_value(), 0x5a01_0000_0030_4012);
    check_eq!(cmd.dw1.reg_value(), 0x20_3401);

    check_eq!(Cmd::tlbi_nsnh_all().dw0.reg_value(), 0x30);
    check_eq!(Cmd::tlbi_nsnh_all().dw1.reg_value(), 0);
    check_eq!(Cmd::sync().dw0.reg_value(), 0x46);
    check_eq!(Cmd::sync().dw1.reg_value(), 0);
    true
}

/// Tests event record decoding against IHI 0070H.a section 7.3.
pub fn test_v3_event_records() -> bool {
    // F_PERMISSION (0x13) for StreamID 0x77: a read (RnW, bit 99), data (InD clear, bit 98),
    // unprivileged (PnU clear, bit 97), stage 1 (S2 clear, bit 103), at input address 0x1234000.
    let rec = EventRecord { dw: [(0x77u64 << 32) | 0x13, 1 << 35, 0x123_4000, 0] };
    check_eq!(rec.code(), EVT_F_PERMISSION);
    check_eq!(rec.stream_id(), 0x77);
    check_eq!(rec.input_addr(), 0x123_4000);
    check!(rec.syndrome().rnw());
    check!(!rec.syndrome().ind());
    check!(!rec.syndrome().pnu());
    check!(!rec.syndrome().s2());
    check!(rec.is_translation_fault());

    let rec = EventRecord { dw: [(0xabcdu64 << 32) | 0x10, (1 << 34) | (1 << 33), 0, 0] };
    check_eq!(rec.code(), EVT_F_TRANSLATION);
    check_eq!(rec.stream_id(), 0xabcd);
    check!(!rec.syndrome().rnw());
    check!(rec.syndrome().ind());
    check!(rec.syndrome().pnu());

    let rec = EventRecord { dw: [0x0a, 0, 0, 0] };
    check!(!rec.is_translation_fault());
    check_eq!(event_code_to_string(rec.code()), "C_BAD_CD");
    check_eq!(event_code_to_string(0x10), "F_TRANSLATION");
    check_eq!(event_code_to_string(0xee), "UNKNOWN");
    true
}

/// Tests [`StreamIdSet`] decoding, membership, intersection, and iteration.
pub fn test_v3_stream_id_set() -> bool {
    let single = StreamIdSet::from_bti_id(0x42, 16);
    check!(single.is_ok());
    let single = single.unwrap();
    check_eq!(single.num_streams(), 1);
    check!(single.contains(0x42));
    check!(!single.contains(0x43));
    check_eq!(single.value(), 0x42);
    let mut it = single.iter();
    check_eq!(it.next(), Some(0x42));
    check_eq!(it.next(), None);

    // Mask 0b101 over ID 0x15: masked `id` bits are canonicalized to zero (0x15 & !0x5 == 0x10),
    // yielding {0x10, 0x11, 0x14, 0x15} in increasing order and canonical `value()` encoding.
    let set = StreamIdSet::from_bti_id((0x5u64 << 32) | 0x15, 16);
    check!(set.is_ok());
    let set = set.unwrap();
    check_eq!(set.id(), 0x10);
    check_eq!(set.mask(), 0x5);
    check_eq!(set.value(), (0x5u64 << 32) | 0x10);
    check_eq!(set.num_streams(), 4);
    let mut seen = [0u32; 4];
    let mut count = 0;
    for sid in set {
        check!(count < seen.len());
        seen[count] = sid;
        count += 1;
    }
    check_eq!(count, 4);
    check_eq!(seen, [0x10, 0x11, 0x14, 0x15]);
    for sid in seen {
        check!(set.contains(sid));
    }
    check!(!set.contains(0x12));
    check!(!set.contains(0x18));

    check!(set.intersects(StreamIdSet::single(0x14)));
    check!(!set.intersects(StreamIdSet::single(0x16)));
    check!(set.intersects(StreamIdSet::new(0x10, 0xf)));
    check!(!set.intersects(StreamIdSet::new(0x20, 0xf)));
    check!(StreamIdSet::new(0x12, 0x1).intersects(StreamIdSet::new(0x13, 0x0)));

    // Bits at or above the SMMU's StreamID width are rejected, in the ID or the mask.
    check_eq!(StreamIdSet::from_bti_id(0x1_0000, 16).err(), Some(Status::INVALID_ARGS));
    check_eq!(StreamIdSet::from_bti_id(0x1_0000u64 << 32, 16).err(), Some(Status::INVALID_ARGS));
    check!(StreamIdSet::from_bti_id(0xffff, 16).is_ok());
    check_eq!(StreamIdSet::from_bti_id(0x100, 8).err(), Some(Status::INVALID_ARGS));

    // At most 64 StreamIDs per BTI.
    let max = StreamIdSet::from_bti_id(0x3fu64 << 32, 16);
    check!(max.is_ok());
    check_eq!(max.unwrap().num_streams(), MAX_STREAMS_PER_BTI);
    check_eq!(max.unwrap().iter().count(), MAX_STREAMS_PER_BTI);
    check_eq!(StreamIdSet::from_bti_id(0x7fu64 << 32, 16).err(), Some(Status::NOT_SUPPORTED));
    true
}

/// Tests [`LogLimiter`] burst, suppression, fractional refill, idle cap, and extreme timestamps.
pub fn test_v3_log_limiter() -> bool {
    let interval = LogLimiter::INTERVAL_NS;
    let burst = LogLimiter::BURST;

    // 1. Initial burst of `BURST` calls all succeed with 0 suppressed.
    let mut lim = LogLimiter::new();
    let t0 = 10_000_000_000i64;
    for _ in 0..burst {
        check_eq!(lim.allow(t0), Some(0));
    }

    // 2. Suppression before `INTERVAL_NS`, then recovery with suppressed count reported and reset.
    check_eq!(lim.allow(t0), None);
    check_eq!(lim.allow(t0 + interval - 1), None);
    check_eq!(lim.allow(t0 + interval), Some(2));
    check_eq!(lim.allow(t0 + interval), None);
    check_eq!(lim.allow(t0 + 2 * interval), Some(1));

    // 3. Partial refill preserves fractional remainder (1.5 intervals earns 1 token; another 0.5
    //    intervals earns the next token).
    let t1 = t0 + 2 * interval;
    check_eq!(lim.allow(t1 + interval + interval / 2), Some(0));
    check_eq!(lim.allow(t1 + interval + interval / 2), None);
    check_eq!(lim.allow(t1 + 2 * interval), Some(1));

    // 4. Idle refill caps at `BURST` without carrying excess credit.
    let t2 = t1 + 1_000 * interval;
    for _ in 0..burst {
        check_eq!(lim.allow(t2), Some(0));
    }
    check_eq!(lim.allow(t2), None);

    // 5. Non-monotonic (`now_ns < prev`) and extreme (`i64::MIN`, `i64::MAX`) timestamps.
    check_eq!(lim.allow(t2 - interval), None);
    let mut min_lim = LogLimiter::new();
    for _ in 0..burst {
        check_eq!(min_lim.allow(i64::MIN), Some(0));
    }
    check_eq!(min_lim.allow(i64::MIN), None);
    check_eq!(min_lim.allow(i64::MIN + interval), Some(1));

    let mut max_lim = LogLimiter::new();
    for _ in 0..burst {
        check_eq!(max_lim.allow(i64::MAX), Some(0));
    }
    check_eq!(max_lim.allow(i64::MAX), None);
    check_eq!(max_lim.allow(i64::MAX - interval), None);
    true
}

/// Tests [`SmmuV3::create`] early rejection of invalid ZBI flags and invalid or inactive expected
/// capability fields.
pub fn test_v3_zbi_config_validation() -> bool {
    use zbi::{ArmSmmuIrqFlags, ArmSmmuV3Flags, DcfgArmSmmuIrq, DcfgArmSmmuV3Driver};

    use super::smmu::SmmuV3;

    let zeroed = DcfgArmSmmuV3Driver {
        mmio_phys: 0,
        eventq_irq: DcfgArmSmmuIrq { num: 0, flags: ArmSmmuIrqFlags::empty() },
        gerror_irq: DcfgArmSmmuIrq { num: 0, flags: ArmSmmuIrqFlags::empty() },
        flags: ArmSmmuV3Flags::empty(),
        handoff_stream_id_cnt: 0,
        handoff_stream_ids: [0; 16],
        expected_stream_id_bits: 0,
        reserved: [0; 7],
    };

    // Unknown flag bit and inactive `EXPECTED_ATTR_PERMS_OVR` (without `*_VALID`).
    for bad_flag in
        [ArmSmmuV3Flags::from_bits_retain(1 << 31), ArmSmmuV3Flags::EXPECTED_ATTR_PERMS_OVR]
    {
        let cfg = DcfgArmSmmuV3Driver { flags: bad_flag, ..zeroed };
        // SAFETY: Validation rejects invalid flags before touching global locks or MMIO.
        check_eq!(unsafe { SmmuV3::create(&cfg) }.err(), Some(Status::INVALID_ARGS));
    }

    let bad_inactive_sid = DcfgArmSmmuV3Driver { expected_stream_id_bits: 12, ..zeroed };
    // SAFETY: Validation rejects non-zero inactive `expected_stream_id_bits` before touching
    // global locks or MMIO.
    check_eq!(unsafe { SmmuV3::create(&bad_inactive_sid) }.err(), Some(Status::INVALID_ARGS));

    let bad_range_sid = DcfgArmSmmuV3Driver {
        flags: ArmSmmuV3Flags::EXPECTED_STREAM_ID_BITS_VALID,
        expected_stream_id_bits: 33,
        ..zeroed
    };
    // SAFETY: Validation rejects out-of-range `expected_stream_id_bits` before touching global
    // locks or MMIO.
    check_eq!(unsafe { SmmuV3::create(&bad_range_sid) }.err(), Some(Status::INVALID_ARGS));

    true
}

/// Tests pure-Rust and PMM-only power-management helpers introduced for off-at-boot and
/// power-cycle re-initialization.
pub fn test_v3_power_helpers() -> bool {
    use core::sync::atomic::Ordering;

    use zbi::{ArmSmmuIrqFlags, ArmSmmuV3Flags, DcfgArmSmmuIrq, DcfgArmSmmuV3Driver};

    use super::context_descriptor::ContextDescriptor;
    use super::context_table::ContextTable;
    use super::smmu::{
        ExpectedCaps, ExpectedMatch, HwCaps, IdRegs, IdsDifference, REBOOT_QUIESCE_MAX_ITERS,
        REBOOT_QUIESCE_TIMEOUT_NS, SmmuV3, compare_expected_flag, compare_expected_sid_bits,
        compare_id_regs, spin_until_bounded_with,
    };
    use super::stream_group::StreamGroup;
    use super::stream_table::StreamTable;
    use super::utils::MAX_STREAM_ID_BITS;

    // 1. `HwCaps::provisional`, `pack`, and `unpack`.
    let prov_default = HwCaps::provisional(ExpectedCaps::default());
    check_eq!(prov_default.sid_bits, MAX_STREAM_ID_BITS);
    check_eq!(prov_default.ips, 5);
    check!(!prov_default.asid16);
    check!(!prov_default.range_inval);
    check!(!prov_default.forces_unprivileged);
    check_eq!(HwCaps::unpack(prov_default.pack()), prov_default);

    let custom =
        HwCaps { sid_bits: 12, ips: 4, asid16: true, range_inval: true, forces_unprivileged: true };
    check_eq!(HwCaps::unpack(custom.pack()), custom);

    let prov_expected = HwCaps::provisional(ExpectedCaps {
        sid_bits: Some(24), // Clamped to MAX_STREAM_ID_BITS (16).
        attr_perms_ovr: Some(true),
    });
    check_eq!(prov_expected.sid_bits, MAX_STREAM_ID_BITS);
    check!(prov_expected.forces_unprivileged);

    // 2. `ExpectedCaps::from_zbi`.
    let empty_cfg = DcfgArmSmmuV3Driver {
        mmio_phys: 0,
        eventq_irq: DcfgArmSmmuIrq { num: 0, flags: ArmSmmuIrqFlags::empty() },
        gerror_irq: DcfgArmSmmuIrq { num: 0, flags: ArmSmmuIrqFlags::empty() },
        flags: ArmSmmuV3Flags::empty(),
        handoff_stream_id_cnt: 0,
        handoff_stream_ids: [0; 16],
        expected_stream_id_bits: 0,
        reserved: [0; 7],
    };
    check_eq!(ExpectedCaps::from_zbi(&empty_cfg), ExpectedCaps::default());

    let expected_cfg = DcfgArmSmmuV3Driver {
        flags: ArmSmmuV3Flags::EXPECTED_STREAM_ID_BITS_VALID
            | ArmSmmuV3Flags::EXPECTED_ATTR_PERMS_OVR_VALID
            | ArmSmmuV3Flags::EXPECTED_ATTR_PERMS_OVR,
        expected_stream_id_bits: 10,
        ..empty_cfg
    };
    check_eq!(
        ExpectedCaps::from_zbi(&expected_cfg),
        ExpectedCaps { sid_bits: Some(10), attr_perms_ovr: Some(true) }
    );

    let expected_false_ovr =
        DcfgArmSmmuV3Driver { flags: ArmSmmuV3Flags::EXPECTED_ATTR_PERMS_OVR_VALID, ..empty_cfg };
    check_eq!(
        ExpectedCaps::from_zbi(&expected_false_ovr),
        ExpectedCaps { sid_bits: None, attr_perms_ovr: Some(false) }
    );

    // 3. `compare_expected_sid_bits` and `compare_expected_flag`.
    check_eq!(compare_expected_sid_bits(12, 12), ExpectedMatch::Equal);
    check_eq!(compare_expected_sid_bits(12, 16), ExpectedMatch::HardwareBetter);
    check_eq!(compare_expected_sid_bits(12, 8), ExpectedMatch::HardwareWorse);
    // Both sides are clamped to MAX_STREAM_ID_BITS (16).
    check_eq!(compare_expected_sid_bits(20, 18), ExpectedMatch::Equal);

    check_eq!(compare_expected_flag(false, false), ExpectedMatch::Equal);
    check_eq!(compare_expected_flag(true, true), ExpectedMatch::Equal);
    check_eq!(compare_expected_flag(false, true), ExpectedMatch::HardwareBetter);
    check_eq!(compare_expected_flag(true, false), ExpectedMatch::HardwareWorse);

    // 4. `compare_id_regs` (including `StallModelOnly`).
    let mut idr0_a = Idr0::from_value(0);
    idr0_a.set_stall_model(0).set_asid16(1);
    let mut idr0_b = idr0_a;
    idr0_b.set_stall_model(2);
    let mut idr0_c = idr0_a;
    idr0_c.set_asid16(0);

    let base_ids = IdRegs { idr0: idr0_a.reg_value(), idr1: 0x10, idr3: 0x4, idr5: 0x5, aidr: 0x1 };
    check_eq!(compare_id_regs(&base_ids, &base_ids), IdsDifference::None);
    let stall_only = IdRegs { idr0: idr0_b.reg_value(), ..base_ids };
    check_eq!(compare_id_regs(&base_ids, &stall_only), IdsDifference::StallModelOnly);
    let other_idr0 = IdRegs { idr0: idr0_c.reg_value(), ..base_ids };
    check_eq!(compare_id_regs(&base_ids, &other_idr0), IdsDifference::Other);
    let other_idr1 = IdRegs { idr1: 0x11, ..base_ids };
    check_eq!(compare_id_regs(&base_ids, &other_idr1), IdsDifference::Other);

    // 5. `StreamTable::init_provisional` / `finalize` and `StreamGroup::cfgi_cmds`.
    let dw1_initial = SteDw1::driver_constant(false, false, false);
    let dw1_final = SteDw1::driver_constant(true, true, true);
    let mut table = StreamTable::new();
    check_eq!(table.init_provisional(10, dw1_initial), Ok(()));
    check!(table.is_two_level());
    check_eq!(table.ensure_leaf(3), Ok(true));
    check_eq!(table.ensure_leaf(70), Ok(true));

    let sids = StreamIdSet::from_bti_id(3 | (4u64 << 32), 10).unwrap();
    // SAFETY: `table` outlives `group`, and no other `StreamGroup` claims these StreamIDs.
    let mut group = unsafe { StreamGroup::create_and_lockdown(&table, sids) }.unwrap();
    check_eq!(group.cfgi_cmds().count(), 2);

    // Finalize to a 6-bit linear table with updated `ste_dw1`.
    check_eq!(table.finalize(6, false, dw1_final), Ok(()));
    check!(!table.is_two_level());
    check_eq!(table.sid_bits(), 6);
    let ste3 = table.ste(3).unwrap();
    // SAFETY: `ste3` points into a live leaf of `table`.
    check_eq!(unsafe { ste3.as_ref() }[1].load(Ordering::Relaxed), dw1_final.reg_value());

    // Narrowing `sid_bits` filters out-of-range StreamIDs from `cfgi_cmds`.
    group.set_sid_bits(2); // Covers SIDs 0..=3, so SID 3 is in range and SID 7 is out of range.
    check_eq!(group.cfgi_cmds().count(), 1);
    // `sid_bits >= 32` must not shift-overflow.
    group.set_sid_bits(32);
    check_eq!(group.cfgi_cmds().count(), 2);
    drop(group);

    // 6. `ContextDescriptor::set_hw_caps`.
    struct NoOpInvalidator;
    impl crate::arm_smmu::common::TlbInvalidator for NoOpInvalidator {
        fn invalidate(&mut self, _base: u64, _size: u64) {}
    }
    struct AspaceGuard(kalloc::Box<crate::arm_smmu::common::DeviceAspace>);
    impl Drop for AspaceGuard {
        fn drop(&mut self) {
            self.0.free_translation_tables(&mut NoOpInvalidator);
        }
    }
    let aspace = AspaceGuard(
        crate::arm_smmu::common::DeviceAspace::create(0x20_0000, 0x100_0000, 4).unwrap(),
    );
    let mut ctx_table = ContextTable::new();
    check_eq!(ctx_table.init(), Ok(()));
    // SAFETY: `ctx_table` outlives `cd`, and slot 5 is exclusively claimed here.
    let mut cd =
        unsafe { ContextDescriptor::create_and_lockdown(&ctx_table, 5, false, 5) }.unwrap();
    check_eq!(cd.asid(), 5);
    cd.attach_aspace(&aspace.0);
    cd.set_mode(crate::arm_smmu::v2::BtiMode::Fault);
    cd.set_hw_caps(true, 4);
    check_eq!(cd.asid(), ContextDescriptor::asid_for_ctx_ndx(5, true));
    let expected_dw0 = CdDw0::stage1(cd.asid(), 4, ContextDescriptor::DEFAULT_T0SZ, false);
    check_eq!(cd.current_dw0(), expected_dw0);
    let (cd_ptr, _) = ctx_table.slot(5).unwrap();
    // SAFETY: `cd_ptr` points into the live `ctx_table`.
    check_eq!(unsafe { cd_ptr.as_ref() }[0].load(Ordering::Relaxed), expected_dw0.reg_value());
    cd.set_mode(crate::arm_smmu::v2::BtiMode::Shutdown);
    drop(cd);

    // 6. `spin_until_bounded_with`: immediate completion, clock-based timeout, and stuck-clock
    //    iteration cap.
    {
        let mut clock_calls = 0u32;
        check!(spin_until_bounded_with(
            || true,
            || {
                clock_calls += 1;
                0
            },
            || {},
        ));
        check_eq!(clock_calls, 0);

        let mut now = 100i64;
        let mut yields = 0u32;
        let timed_out = !spin_until_bounded_with(
            || false,
            || {
                let cur = now;
                now += REBOOT_QUIESCE_TIMEOUT_NS / 4;
                cur
            },
            || yields += 1,
        );
        check!(timed_out);
        check_eq!(yields, 3);

        let mut stuck_yields = 0u32;
        let capped = !spin_until_bounded_with(|| false, || 42, || stuck_yields += 1);
        check!(capped);
        check_eq!(stuck_yields, REBOOT_QUIESCE_MAX_ITERS);
    }

    // 7. `SmmuV3::capture_reboot_gbpa`: honors `ATTR_TYPES_OVR` and `ATTR_PERMS_OVR`, clears
    //    `Update` and reserved bits, and pairs `ABORT == 1` with incoming attributes.
    {
        let mut raw_bypass = Gbpa::from_value(0xffff_ffff);
        raw_bypass.set_abort(0);
        let mut both_ovr = Idr1::from_value(0);
        both_ovr.set_attr_types_ovr(1).set_attr_perms_ovr(1);
        let captured_both = SmmuV3::capture_reboot_gbpa(raw_bypass, both_ovr);
        check_eq!(captured_both.update(), 0);
        check_eq!(captured_both.abort(), 0);
        check_eq!(captured_both.instcfg(), 0b11);
        check_eq!(captured_both.privcfg(), 0b11);
        check_eq!(captured_both.shcfg(), 0b11);
        check_eq!(captured_both.alloccfg(), 0xf);
        check_eq!(captured_both.mtcfg(), 1);
        check_eq!(captured_both.memattr(), 0xf);
        // All reserved bits (30:21, 15:14, 7:5) and Update (31) must be zero.
        check_eq!(captured_both.reg_value() & !0x001f_3f1f, 0);

        let mut types_only = Idr1::from_value(0);
        types_only.set_attr_types_ovr(1);
        let captured_types = SmmuV3::capture_reboot_gbpa(raw_bypass, types_only);
        check_eq!(captured_types.shcfg(), 0b11);
        check_eq!(captured_types.alloccfg(), 0xf);
        check_eq!(captured_types.mtcfg(), 1);
        check_eq!(captured_types.memattr(), 0xf);
        check_eq!(captured_types.instcfg(), 0);
        check_eq!(captured_types.privcfg(), 0);

        let mut perms_only = Idr1::from_value(0);
        perms_only.set_attr_perms_ovr(1);
        let captured_perms = SmmuV3::capture_reboot_gbpa(raw_bypass, perms_only);
        check_eq!(captured_perms.shcfg(), 0b01);
        check_eq!(captured_perms.alloccfg(), 0);
        check_eq!(captured_perms.mtcfg(), 0);
        check_eq!(captured_perms.memattr(), 0);
        check_eq!(captured_perms.instcfg(), 0b11);
        check_eq!(captured_perms.privcfg(), 0b11);

        let captured_none = SmmuV3::capture_reboot_gbpa(raw_bypass, Idr1::from_value(0));
        check_eq!(captured_none.reg_value(), 0b01 << 12);

        let raw_abort = Gbpa::from_value(0xffff_ffff);
        let captured_abort = SmmuV3::capture_reboot_gbpa(raw_abort, both_ovr);
        check_eq!(captured_abort.reg_value(), (1 << 20) | (0b01 << 12));
    }

    true
}

/// In-kernel `k ut arm_smmu_v3` suite of the SMMUv3 tests which need no simulated hardware.
#[cfg(ktest)]
#[unittest::suite(name = "arm_smmu_v3")]
mod ktest_suite {
    /// Tests register offsets and field positions.
    #[test]
    fn registers() {
        unittest::assert_true!(super::test_v3_registers());
    }

    /// Tests stream table entry and context descriptor encodings.
    #[test]
    fn config_structures() {
        unittest::assert_true!(super::test_v3_config_structures());
    }

    /// Tests command encodings.
    #[test]
    fn commands() {
        unittest::assert_true!(super::test_v3_commands());
    }

    /// Tests event record decoding.
    #[test]
    fn event_records() {
        unittest::assert_true!(super::test_v3_event_records());
    }

    /// Tests StreamID set decoding and iteration.
    #[test]
    fn stream_id_set() {
        unittest::assert_true!(super::test_v3_stream_id_set());
    }

    /// Tests token-bucket event log rate limiting.
    #[test]
    fn log_limiter() {
        unittest::assert_true!(super::test_v3_log_limiter());
    }

    /// Tests early ZBI config validation in `SmmuV3::create`.
    #[test]
    fn zbi_config_validation() {
        unittest::assert_true!(super::test_v3_zbi_config_validation());
    }

    /// Tests pure-Rust and PMM-only power-management helpers.
    #[test]
    fn power_helpers() {
        unittest::assert_true!(super::test_v3_power_helpers());
    }

    /// Exercises BTI and pin lifecycles against the machine's own SMMUv3, if it has one.
    #[test]
    fn hardware() {
        unittest::assert_true!(super::test_v3_hardware());
    }

    /// Exercises `Iommu` bind, BTI creation, suspend, and resume on SMMUv3.
    #[test]
    fn iommu_dispatch() {
        use debug::dprintf;
        use zx_status::Status;

        use super::super::smmu::SmmuV3;
        use crate::iommu::{Bti, Iommu};

        struct IommuBindGuard(Iommu);
        impl Drop for IommuBindGuard {
            fn drop(&mut self) {
                self.0.on_dispatcher_destroyed();
            }
        }

        struct GenericBtiGuard(Bti);
        impl Drop for GenericBtiGuard {
            fn drop(&mut self) {
                self.0.release_quarantine();
                self.0.on_dispatcher_zero_handles();
            }
        }

        struct SuspendGuard<'a> {
            iommu: &'a Iommu,
            suspended: bool,
        }
        impl Drop for SuspendGuard<'_> {
            fn drop(&mut self) {
                if self.suspended {
                    let _ = self.iommu.resume();
                }
            }
        }

        unittest::assert_err!(
            Iommu::create(zx_types::ZX_IOMMU_TYPE_ARM_SMMU, &[0u8; 7]),
            Status::INVALID_ARGS
        );

        let Some(smmu) = SmmuV3::find_unbound_unclaimed_for_test() else {
            dprintf!(INFO, "No usable SMMUv3 instance; skipping Iommu dispatch test.\n");
            return true;
        };
        // `find_unbound_unclaimed_for_test()` requires `bti_list().is_empty()`, which already
        // excludes instances with adopted handoff streams.

        let base = smmu.phys_reg_base();
        let desc = base.to_ne_bytes();
        let iommu = unittest::unwrap_ok!(Iommu::create(zx_types::ZX_IOMMU_TYPE_ARM_SMMU, &desc));
        let iommu_guard = IommuBindGuard(iommu);

        unittest::assert_err!(
            Iommu::create(zx_types::ZX_IOMMU_TYPE_ARM_SMMU, &desc),
            Status::ALREADY_BOUND
        );

        let top: u64 = 1u64 << smmu.sid_bits();
        unittest::assert_ge!(top, 1);
        let single_id = top - 1;
        let bti = unittest::unwrap_ok!(iommu_guard.0.create_bti(single_id));
        let bti_guard = GenericBtiGuard(bti);

        {
            let iommu_ref = &iommu_guard.0;
            let mut suspend_guard = SuspendGuard { iommu: iommu_ref, suspended: false };
            unittest::assert_ok!(iommu_ref.suspend());
            suspend_guard.suspended = true;
            unittest::assert_ok!(iommu_ref.suspend());
            let resume_res = iommu_ref.resume();
            suspend_guard.suspended = resume_res.is_err();
            unittest::assert_ok!(resume_res);
            unittest::assert_err!(iommu_ref.resume(), Status::BAD_STATE);
        }

        drop(bti_guard);
        drop(iommu_guard);

        let iommu_again =
            unittest::unwrap_ok!(Iommu::create(zx_types::ZX_IOMMU_TYPE_ARM_SMMU, &desc));
        let _iommu_guard_again = IommuBindGuard(iommu_again);
    }
}

/// Exercises the driver against whatever SMMUv3 the machine actually has: creates BTIs, pins
/// and unpins memory through them, leaks a pin, and tears everything down again.
///
/// No device performs DMA here, so this cannot show that translation works. What it does show
/// is that the hardware accepts every command the driver issues along these paths (an illegal
/// command is fatal), that every wait for the hardware to acknowledge something terminates, and
/// that nothing the driver does on them trips a kernel assertion.
///
/// It is done three times: as the hardware was left by boot; with the hardware prepared for
/// power-off, when nothing may touch a register; and after the hardware has been re-initialized.
/// The power is not actually removed (nothing here could remove it), so the last of these shows
/// that the hardware accepts being re-programmed from the state the driver left it in, and that
/// what was done to BTIs meanwhile did not upset it. Re-initialization of hardware which really
/// lost its state is covered by the host tests' model only.
///
/// Passes trivially on a machine with no usable SMMUv3.
#[cfg(ktest)]
pub fn test_v3_hardware() -> bool {
    use super::smmu::SmmuV3;

    struct SmmuBindGuard(fbl::RefPtr<SmmuV3>);
    impl Drop for SmmuBindGuard {
        fn drop(&mut self) {
            self.0.unbind_user_mode();
        }
    }

    let Some(smmu) = SmmuV3::find_unbound_for_test() else {
        dprintf!(INFO, "No usable SMMUv3 instance; nothing to test.\n");
        return true;
    };
    let smmu_guard = SmmuBindGuard(smmu);
    let smmu = &smmu_guard.0;
    dprintf!(
        INFO,
        "Exercising {} ({})\n",
        smmu.name(),
        if smmu.op_mode() == crate::arm_smmu::common::ArmSmmuMode::Enforced {
            "enforced"
        } else {
            "passthru"
        }
    );
    check!(exercise_v3_hardware(smmu));

    // `find_unbound_for_test()` requires `bti_list().is_empty()`, which already excludes instances
    // with adopted handoff streams. Nothing behind the SMMU is doing DMA through a BTI: no BTI
    // exists but the ones made here.
    check_eq!(smmu.reinit_after_power_on(), Err(Status::BAD_STATE));
    check_eq!(smmu.prepare_power_off(), Ok(()));
    check_eq!(smmu.prepare_power_off(), Ok(()));
    let ok = exercise_v3_hardware(smmu);
    check_eq!(smmu.reinit_after_power_on(), Ok(()));
    check!(ok);
    check!(exercise_v3_hardware(smmu));
    true
}

#[cfg(ktest)]
fn exercise_v3_hardware(smmu: &fbl::RefPtr<super::smmu::SmmuV3>) -> bool {
    use fbl::RefPtr;

    use super::smmu_bti::SmmuV3Bti;
    use crate::arm_smmu::common::{
        ArmSmmuMode, IOMMU_FLAG_PERM_READ, IOMMU_FLAG_PERM_WRITE, PAGE_SIZE,
        RequireContiguousMapping, SmmuPinnedVmo,
    };
    use crate::vm::pinned_vm_object::PinnedVmObject;
    use crate::vm::pmm;
    use crate::vm::vm_object_paged::VmObjectPaged;

    struct BtiGuard(Option<RefPtr<SmmuV3Bti>>);
    impl BtiGuard {
        fn bti(&self) -> &RefPtr<SmmuV3Bti> {
            self.0.as_ref().expect("BTI guard holds BTI")
        }
    }
    impl Drop for BtiGuard {
        fn drop(&mut self) {
            if let Some(bti) = self.0.take() {
                bti.release_quarantine();
                bti.on_dispatcher_zero_handles();
            }
        }
    }

    let enforced = smmu.op_mode() == ArmSmmuMode::Enforced;

    // Use stream IDs at the very top of the range, which nothing on the machine is likely to
    // have: on a PCI system they are functions of bus 255.
    let top: u64 = 1u64 << smmu.sid_bits();
    check!(top >= 0x20);
    let single_id = top - 1;
    let group_id = (0x3u64 << 32) | (top - 8);
    // Far enough away to need a second-level stream table of its own where there are two levels.
    let far_id = top / 2 + 1;

    let pin = |pages: u64| -> Result<SmmuPinnedVmo, Status> {
        let vmo = VmObjectPaged::into_vm_object(VmObjectPaged::create(
            pmm::ALLOC_FLAG_ANY,
            0,
            pages * PAGE_SIZE,
        )?);
        PinnedVmObject::create(vmo, 0, pages * PAGE_SIZE, true)
            .map(SmmuPinnedVmo::from_kernel_pinned_vmo)
    };
    let rw = IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE;

    let created: Result<[BtiGuard; 3], Status> = (|| {
        Ok([
            BtiGuard(Some(smmu.create_bti(single_id)?)),
            BtiGuard(Some(smmu.create_bti(group_id)?)),
            BtiGuard(Some(smmu.create_bti(far_id)?)),
        ])
    })();
    let Ok(btis) = created else {
        dprintf!(INFO, "Failed to create BTIs: {:?}\n", created.err());
        return false;
    };
    check_eq!(btis[1].bti().bti_id(), group_id);
    check_eq!(smmu.create_bti(single_id).err(), Some(Status::ALREADY_EXISTS));
    check_eq!(smmu.create_bti(top - 6).err(), Some(Status::ALREADY_EXISTS));
    check_eq!(smmu.create_bti(top).err(), Some(Status::INVALID_ARGS));

    let mut ok = true;
    for bti_guard in btis.iter() {
        let bti = bti_guard.bti();
        // A few pages (invalidated page by page, or as one range), a region with an awkward
        // page count (several range commands), and one large enough to be invalidated by ASID
        // when `RIL` is absent (or as range commands when `RIL` is present).
        for pages in [1u64, 3, 37, 300] {
            let pmt = pin(pages).and_then(|vmo| bti.map(vmo, rw, RequireContiguousMapping::No));
            let Ok(pmt) = pmt else {
                dprintf!(INFO, "Failed to pin {} pages: {:?}\n", pages, pmt.err());
                ok = false;
                continue;
            };
            let addr = pmt.query_address(0, PAGE_SIZE as usize);
            ok &= addr.is_ok();
            if enforced {
                // Device address spaces start at 2 MiB.
                ok &= addr.is_ok_and(|a| a.device_vaddr >= 0x20_0000);
            }
            pmt.release_pinned_memory();
            pmt.on_dispatcher_zero_handles();
        }

        // Leak a pin: the BTI is quarantined, and comes back when released.
        if let Ok(pmt) = pin(2).and_then(|vmo| bti.map(vmo, rw, RequireContiguousMapping::No)) {
            pmt.on_dispatcher_zero_handles();
            drop(pmt);
            ok &= bti.in_fault_state();
            bti.release_quarantine();
            ok &= !bti.in_fault_state();
            ok &= bti.quarantine_count() == 0;
        } else {
            ok = false;
        }
    }

    drop(btis);
    // The stream IDs are free again.
    match smmu.create_bti(single_id).map(|bti| BtiGuard(Some(bti))) {
        Ok(_bti_guard) => {}
        Err(_) => ok = false,
    }
    check!(ok);
    true
}
