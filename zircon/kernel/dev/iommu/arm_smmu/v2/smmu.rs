// Copyright 2025 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! ARM SMMUv2 controller implementation.

#[cfg(is_kernel)]
use core::convert::Infallible;
use core::ffi::c_void;
use core::fmt::Write as _;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, Ordering};
use debug::dprintf;
use fbl::{
    DefaultObjectTag, DoublyLinkedList, DoublyLinkedListContainable, DoublyLinkedListNode,
    NameArray, Recyclable, RefPtr, TrackingSize, pin_make_ref_counted,
};
use kalloc::Box;
use kalloc::prelude::*;
#[cfg(is_kernel)]
use ksync::KMutexGuard;
use ksync::{KCell, KMutex, LockToken};
#[cfg(is_kernel)]
use pin_init::PinInit;
use pin_init::{pin_data, pinned_drop};
use zbi::{ArmSmmuV2Flags, DcfgArmSmmuIrq, DcfgArmSmmuV2Driver, DcfgArmSmmuV2Params};
use zx_status::Status;

#[cfg(ktest)]
use crate::arm_smmu::common::DRIVER_TEST_OOPS_BANNER;
use crate::arm_smmu::common::env::{SmmuWaitEvent, SmmuWorker};
use crate::arm_smmu::common::irq::{IrqDef, configure_failure_hint};
use crate::arm_smmu::common::utils::poll_until;
use crate::arm_smmu::common::{
    ArmSmmuMode, DRIVER_OOPS_BANNER, EscapedName, PAGE_SIZE_USIZE, SmmuEnv, SmmuRawMutex,
    SmmuRawSpinLock, ZX_RSRC_KIND_MMIO,
};
use crate::arm_smmu::v2::context_bank::ContextBank;
use crate::arm_smmu::v2::reg_shadow::{
    BankReg, GlobalReg, MAX_SHADOWED, RegShadow, SPACE_CB0, SPACE_GR0, SPACE_GR1,
};
use crate::arm_smmu::v2::registers::gr0::{
    Acr, ClientPd, Cr0, Cr2, ExidEnable, Gfar, Gfsr, Gfsynr0, Gfsynr1, Idr0, Idr1, Idr2, Idr7,
    S2cr, S2crTranslation, S2crType, Smr, Stalld, Tlbgstatus, Tlbgsync, Tlbiallnsnh,
};
use crate::arm_smmu::v2::registers::gr1::{Cbar, Cbfrsynra};
use crate::arm_smmu::v2::registers::s1cbr::{Actlr, Far, Fsr, Fsynr0, Sctlr, Tcr64Bit};
use crate::arm_smmu::v2::registers::{SmmuMmio, TcrIps, oas_bits, ubs_bits};
use crate::arm_smmu::v2::smmu_bti::{SmmuV2Bti, SmmuV2BtiLockGuard};
use crate::arm_smmu::v2::stream_match_reg::StreamMatchRegGroup;
use crate::arm_smmu::v2::utils::{
    Bitmask128, BtiMode, SmmuParams, SmrValue, arm_cbar_type_to_string, arm_s2cr_type_to_string,
};

// Keep the layout of the configuration struct shared with C++ in sync.
zr::static_assert!(core::mem::size_of::<DcfgArmSmmuV2Params>() == 8);
zr::static_assert!(core::mem::align_of::<DcfgArmSmmuV2Params>() == 4);
zr::static_assert!(core::mem::size_of::<DcfgArmSmmuV2Driver>() == 1144);
zr::static_assert!(core::mem::align_of::<DcfgArmSmmuV2Driver>() == 8);
zr::static_assert!(core::mem::offset_of!(DcfgArmSmmuV2Driver, params) == 1116);
zr::static_assert!(core::mem::offset_of!(DcfgArmSmmuV2Driver, reserved) == 1124);
zr::static_assert!(MAX_SHADOWED as u32 == Bitmask128::NUM_BITS);

/// Computes the effective SMRG and OS context-bank counts after applying optional configuration
/// overrides and rejects architecturally reserved counts above `Bitmask128::NUM_BITS` (128).
pub(crate) fn effective_smrg_and_cb_counts(
    raw_smrgs: u32,
    raw_cbs: u32,
    smr_override: u32,
    cb_override: u32,
) -> Result<(u32, u32), Status> {
    let mut num_smrgs = raw_smrgs;
    if smr_override != 0 && smr_override < num_smrgs {
        num_smrgs = smr_override;
    }

    let mut total_os_cbs = raw_cbs;
    if cb_override != 0 && cb_override < total_os_cbs {
        total_os_cbs = cb_override;
    }

    // The SMMUv2 architecture defines values above 128 in IDR0.NUMSMRG and IDR1.NUMCB as
    // Reserved, and our allocation bitmasks (`Bitmask128`) and register shadow (`MAX_SHADOWED`)
    // have capacity for at most 128 entries.
    if num_smrgs > Bitmask128::NUM_BITS || total_os_cbs > Bitmask128::NUM_BITS {
        return Err(Status::NOT_SUPPORTED);
    }

    Ok((num_smrgs, total_os_cbs))
}
// Kernel mutexes cannot be constructed in a `const` context, so in the kernel the singleton's
// mutex is constructed by an lk init hook.
#[cfg(is_kernel)]
#[ksync::guarded]
pub(crate) struct SmmuV2InstanceMutex {
    #[mutex]
    pub(crate) lock: ksync::KMutex<SmmuRawMutex>,
}

#[cfg(is_kernel)]
pub(crate) type SmmuV2InstanceLock = SmmuV2InstanceMutexLockClass;

#[cfg(is_kernel)]
static SMMU_V2_INSTANCE_LOCK: lazy_init::LazyInit<SmmuV2InstanceMutex, lazy_init::NoCheck> =
    lazy_init::LazyInit::uninit();

#[cfg(is_kernel)]
impl SmmuV2InstanceLock {
    #[inline]
    pub(crate) fn get() -> &'static ksync::KMutex<Self, SmmuRawMutex> {
        // SAFETY: `SMMU_V2_INSTANCE_LOCK` is initialized at `LK_INIT_LEVEL_EARLIEST` before
        // `SmmuV2InstanceLock` can be accessed.
        &unsafe { SMMU_V2_INSTANCE_LOCK.get_unchecked() }.lock
    }

    #[inline]
    pub(crate) fn lock() -> impl PinInit<KMutexGuard<'static, Self, SmmuRawMutex>, Infallible> {
        Self::get().lock()
    }
}

#[cfg(is_kernel)]
fn smmu_v2_locks_init(_level: init::LkInitLevel) {
    // SAFETY: lk init hooks run once during single-threaded early boot before `SmmuV2InstanceLock`
    // or `FaultBufferLock` can be accessed.
    unsafe {
        let Ok(()) = Pin::static_ref(&SMMU_V2_INSTANCE_LOCK)
            .init_pin(pin_init::pin_init!(SmmuV2InstanceMutex { lock <- ksync::KMutex::init() }));
        let Ok(()) = Pin::static_ref(&FAULT_BUFFER_LOCK)
            .init_pin(pin_init::pin_init!(FaultBufferMutex { lock <- ksync::KMutex::init() }));
    }
}
#[cfg(is_kernel)]
init::lk_init_hook!(smmu_v2_locks, smmu_v2_locks_init, init::LK_INIT_LEVEL_EARLIEST);

#[cfg(not(is_kernel))]
ksync::declare_singleton_lock!(pub(crate) SmmuV2InstanceLock, SmmuRawMutex);

pub(crate) struct GlobalInstanceList {
    initialized: core::cell::UnsafeCell<bool>,
    inner: core::cell::UnsafeCell<
        core::mem::MaybeUninit<DoublyLinkedList<RefPtr<SmmuV2>, DefaultObjectTag, TrackingSize>>,
    >,
}

// SAFETY: Access to `GlobalInstanceList` is synchronized via `SmmuV2InstanceLock`.
unsafe impl Sync for GlobalInstanceList {}

impl GlobalInstanceList {
    const fn new() -> Self {
        Self {
            initialized: core::cell::UnsafeCell::new(false),
            inner: core::cell::UnsafeCell::new(core::mem::MaybeUninit::uninit()),
        }
    }

    pub(crate) fn get_mut<'a>(
        &'a self,
        _token: &'a mut LockToken<'_, SmmuV2InstanceLock>,
    ) -> Pin<&'a mut DoublyLinkedList<RefPtr<SmmuV2>, DefaultObjectTag, TrackingSize>> {
        // SAFETY: Synchronized by the mutable `LockToken` for `SmmuV2InstanceLock`, which stays
        // borrowed for as long as the returned reference is live, so that two calls cannot hand
        // out two live `&mut` references to the list.
        unsafe {
            let init = &mut *self.initialized.get();
            let slot = &mut *self.inner.get();
            if !*init {
                let Ok(()) =
                    pin_init::PinInit::__pinned_init(DoublyLinkedList::new(), slot.as_mut_ptr());
                *init = true;
            }
            Pin::new_unchecked(slot.assume_init_mut())
        }
    }
}

pub(crate) static INSTANCES: GlobalInstanceList = GlobalInstanceList::new();

/// Maximum number of context bank fault deliveries processed in a single `fault_worker` DPC turn
/// before yielding the general DPC queue via `fault_worker.schedule()`.
const MAX_FAULTS_PER_DPC_TURN: usize = 8;

/// Reason a caller of [`SmmuV2::reenable_context_bank_irq_locked`] is re-arming a context bank's
/// interrupt line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReenableReason {
    /// `deliver_context_fault` observed `FSR == 0` (excluding `FORMAT`) after masking the line at
    /// hard IRQ time.
    NoFaultRecorded,
    /// `deliver_context_fault` observed `FSR == 0` during `drain_context_faults` in
    /// `prepare_power_off`: restore `SCTLR.CFIE` and `vec.enabled` for `reinit_after_power_on`
    /// without unmasking a line that `prepare_power_off` is about to mask.
    NoFaultRecordedDuringDrain,
    /// `SmmuV2Bti::release_quarantine` transitioned the BTI out of `Fault` mode and wants prior
    /// latched `FSR` bits discarded before re-arming `SCTLR.CFIE` and the interrupt line.
    QuarantineReleased,
    /// `SmmuV2Bti::cmd_lock` (`k smmuv2 lock`) placed the BTI into `Fault` mode by hand and wants
    /// prior latched `FSR` bits discarded and the interrupt line re-armed so the next access
    /// reports a fault.
    ConsoleLockdown,
}

// Lock protecting `FAULT_BUFFER`. A mutex: context fault reports are written by the fault worker
// and by the power-off path, both of them threads holding nothing but mutexes, and the lock is
// held across the console write of a whole report. (It was a spinlock while reports were
// written at hard IRQ time. The global fault handler, which still runs there, does not use the
// buffer.)
#[cfg(is_kernel)]
#[ksync::guarded]
struct FaultBufferMutex {
    #[mutex]
    lock: ksync::KMutex<SmmuRawMutex>,
}

#[cfg(is_kernel)]
type FaultBufferLock = FaultBufferMutexLockClass;

#[cfg(is_kernel)]
static FAULT_BUFFER_LOCK: lazy_init::LazyInit<FaultBufferMutex, lazy_init::NoCheck> =
    lazy_init::LazyInit::uninit();

#[cfg(is_kernel)]
impl FaultBufferLock {
    #[inline]
    fn get() -> &'static ksync::KMutex<Self, SmmuRawMutex> {
        // SAFETY: `FAULT_BUFFER_LOCK` is initialized at `LK_INIT_LEVEL_EARLIEST` before
        // `FaultBufferLock` can be accessed.
        &unsafe { FAULT_BUFFER_LOCK.get_unchecked() }.lock
    }

    #[inline]
    fn lock() -> impl PinInit<KMutexGuard<'static, Self, SmmuRawMutex>, Infallible> {
        Self::get().lock()
    }
}

#[cfg(not(is_kernel))]
ksync::declare_singleton_lock!(FaultBufferLock, SmmuRawMutex);

/// Size in bytes of the global buffer used to render context fault reports.
const FAULT_BUFFER_LEN: usize = 1024;

/// Global buffer used to render a context fault report before printing it in one piece.
struct FaultBuffer {
    buf: core::cell::UnsafeCell<[u8; FAULT_BUFFER_LEN]>,
}

// SAFETY: Access to `FaultBuffer` is synchronized via `FaultBufferLock`.
unsafe impl Sync for FaultBuffer {}

impl FaultBuffer {
    const fn new() -> Self {
        Self { buf: core::cell::UnsafeCell::new([0u8; FAULT_BUFFER_LEN]) }
    }

    fn get_mut<'a>(
        &'a self,
        _token: &'a mut LockToken<'_, FaultBufferLock>,
    ) -> &'a mut [u8; FAULT_BUFFER_LEN] {
        // SAFETY: Synchronized by the mutable `LockToken` for `FaultBufferLock`, which is borrowed
        // for as long as the returned reference is live.
        unsafe { &mut *self.buf.get() }
    }
}

static FAULT_BUFFER: FaultBuffer = FaultBuffer::new();

/// `core::fmt::Write` adapter which renders into a fixed byte buffer, silently truncating (on a
/// character boundary) once the buffer is full.
struct FaultReportWriter<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl<'a> FaultReportWriter<'a> {
    fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, len: 0 }
    }

    fn as_str(&self) -> &str {
        // SAFETY: `write_str` only ever appends whole UTF-8 characters to `self.buf[..self.len]`.
        unsafe { core::str::from_utf8_unchecked(&self.buf[..self.len]) }
    }
}

impl core::fmt::Write for FaultReportWriter<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let avail = self.buf.len() - self.len;
        let mut to_copy = s.len().min(avail);
        // Never split a multi-byte character when truncating.
        while !s.is_char_boundary(to_copy) {
            to_copy -= 1;
        }
        self.buf[self.len..self.len + to_copy].copy_from_slice(&s.as_bytes()[..to_copy]);
        self.len += to_copy;
        Ok(())
    }
}

/// The cookie registered with the interrupt controller for one global or context interrupt
/// vector: which SMMU the vector belongs to, and its index in that SMMU's vector table.
///
/// The interrupt thunks read these two members without holding `irq_lock`, which is sound
/// because they never change after initialization. They are kept here and not in the vector
/// structures (`GlobalIrqVector` / `ContextIrqVector`) because the vector tables are guarded by
/// `irq_lock` and are accessed through `&mut` references to the whole table, which an unlocked
/// read of one of their elements would alias.
#[derive(Default)]
pub(crate) struct IrqCookie {
    smmu: *const SmmuV2,
    ndx: u32,
}

/// `SMMU_sCR0.GFIE` and `SMMU_sCR0.GCFGFIE`: the global fault interrupt enables.
const CR0_FAULT_INTERRUPT_ENABLES: u32 = (1 << 2) | (1 << 5);

/// For an instance the boot data says is off at boot, returns the `IDR0`, `IDR1`, `IDR2` and
/// `IDR7` values to work from until it has power: what the boot data promises of it, and what
/// this driver requires of any SMMUv2. Returns `None` for an instance which is powered.
///
/// Fails with `INVALID_ARGS` if `params` has its signature and a bit set which means
/// nothing: it was written for a kernel which knows more than this one, or by mistake, and
/// either way what it says cannot be relied on.
///
/// Fails with `INVALID_ARGS` if `need_counts` and the boot data does not give the numbers of
/// stream match register groups and context banks, without which no BTI could be created.
/// (An instance the driver will not program needs neither.)
pub(crate) fn promised_id_registers(
    config: &DcfgArmSmmuV2Driver,
    need_counts: bool,
) -> Result<Option<[u32; 4]>, Status> {
    let params = config.params;
    let unknown_flags = (params.flags.bits() & !ArmSmmuV2Flags::all().bits()) != 0;
    let do_not_use = params.flags.contains(ArmSmmuV2Flags::DO_NOT_USE);
    if unknown_flags || do_not_use || params.reserved != 0 || config.reserved != [0; 20] {
        dprintf!(
            INFO,
            "ERROR - SMMU@{:#x}: invalid ZBI params (flags={:#010x}, params.reserved={:#x})\n",
            config.mmio_phys,
            params.flags.bits(),
            params.reserved
        );
        return Err(Status::INVALID_ARGS);
    }
    if !params.flags.contains(ArmSmmuV2Flags::OFF_AT_BOOT) {
        if params.flags.intersects(ArmSmmuV2Flags::S1_TS | ArmSmmuV2Flags::PAGESIZE)
            || params.numpagendxb != 0
            || params.numsidb != 0
            || params.oas != 0
        {
            dprintf!(
                INFO,
                "ERROR - SMMU@{:#x}: ZBI off-at-boot params set without OFF_AT_BOOT \
                 (flags={:#010x}, numpagendxb={}, numsidb={}, oas={})\n",
                config.mmio_phys,
                params.flags.bits(),
                params.numpagendxb,
                params.numsidb,
                params.oas
            );
            return Err(Status::INVALID_ARGS);
        }
        return Ok(None);
    }
    if params.numpagendxb > 7 || params.numsidb > 15 || params.oas > 7 {
        dprintf!(
            INFO,
            "ERROR - SMMU@{:#x}: out-of-range ZBI off-at-boot params \
             (numpagendxb={}, numsidb={}, oas={})\n",
            config.mmio_phys,
            params.numpagendxb,
            params.numsidb,
            params.oas
        );
        return Err(Status::INVALID_ARGS);
    }
    let numpagendxb = u32::from(params.numpagendxb);
    let reg_page_cnt = 1u32 << (numpagendxb + 1);
    if need_counts
        && (config.num_smr_override == 0
            || config.num_smr_override > MAX_SHADOWED as u32
            || config.num_context_banks_override == 0
            || config.num_context_banks_override > MAX_SHADOWED as u32
            || config.num_context_banks_override > reg_page_cnt)
    {
        dprintf!(
            INFO,
            "ERROR - SMMU@{:#x} is off at boot, and the boot data does not say how many stream \
             match registers ({}) and context banks ({}, max {} for NUMPAGENDXB={}) it has\n",
            config.mmio_phys,
            config.num_smr_override,
            config.num_context_banks_override,
            reg_page_cnt,
            numpagendxb
        );
        return Err(Status::INVALID_ARGS);
    }
    let mut idr0 = Idr0::from_value(0);
    idr0.set_s1ts(u32::from(params.flags.contains(ArmSmmuV2Flags::S1_TS)))
        // What `init` requires of any instance: stream matching, and an interrupt per bank.
        .set_sms(1)
        .set_numirpt(1)
        .set_numsidb(u32::from(params.numsidb))
        .set_numsmrg(if need_counts { config.num_smr_override } else { 0 });
    let mut idr1 = Idr1::from_value(0);
    idr1.set_pagesize(u32::from(params.flags.contains(ArmSmmuV2Flags::PAGESIZE)))
        .set_numpagendxb(numpagendxb)
        .set_numcb(if need_counts { config.num_context_banks_override } else { 0 });
    let mut idr2 = Idr2::from_value(0);
    // Also required of any instance: AArch64 translation with 4KB pages.
    idr2.set_ptfsv8_4kb(1);
    idr2.set_oas(u32::from(params.oas));
    // `SMMU_IDR7` is the implementation's revision, which nobody promised and which SMMUv1 vs
    // SMMUv2 admission never depends on. It is read when the instance is first powered, logged,
    // and checked only on `MMU_500` instances (`IDR7.MAJOR >= 2`, `r2p0+`) to know whether
    // `SMMU_sACR.CACHE_LOCK` (bit 26) exists.
    Ok(Some([idr0.reg_value(), idr1.reg_value(), idr2.reg_value(), 0]))
}

/// Checks the ID registers of an instance which was off at boot, read now that it has power
/// (`now`: `IDR0`, `IDR1`, `IDR2`, `IDR7`), against what the boot data promised
/// (`promised`: `IDR0`, `IDR1`, `IDR2` from [`promised_id_registers`]). Returns what is wrong, if
/// anything is.
///
/// The layout of the register pages must be exactly as promised: every register address the
/// driver has computed depends on it. Of everything else the hardware may have more than was
/// promised; what was promised then stays the driver's limit.
pub(crate) fn check_promised_id_registers(
    promised: [u32; 3],
    now: [u32; 4],
) -> Result<(), &'static str> {
    let (p0, p1, p2) = (
        Idr0::from_value(promised[0]),
        Idr1::from_value(promised[1]),
        Idr2::from_value(promised[2]),
    );
    let (n0, n1, n2) =
        (Idr0::from_value(now[0]), Idr1::from_value(now[1]), Idr2::from_value(now[2]));
    // (`now[3]`, `SMMU_IDR7`, is not checked for capability admission: it is the product revision,
    // not the architecture version; `reinit_after_power_on` inspects `IDR7.MAJOR >= 2` only when
    // `is_mmu500()` is set, to decide whether `SMMU_sACR.CACHE_LOCK` exists. See `SmmuV2::init`.)
    if n0.sms() == 0 {
        Err("it does not support stream matching")
    } else if n0.numirpt() != 1 {
        Err("it does not have an interrupt per context bank")
    } else if n2.ptfsv8_4kb() == 0 {
        Err("it does not support the AArch64 translation format with 4KB pages")
    } else if n0.s2ts() != 0 && n1.nums2cb() != 0 {
        Err("it has stage-2-only context banks")
    } else if ubs_bits(n2.ubs()).is_none() {
        Err("its upstream bus size encoding is reserved")
    } else if oas_bits(n2.oas()).is_none() {
        Err("its output address size encoding is reserved")
    } else if n1.pagesize() != p1.pagesize() {
        Err("its register page size is not as promised")
    } else if n1.numpagendxb() != p1.numpagendxb() {
        Err("its number of register pages is not as promised")
    } else if n0.numsmrg() < p0.numsmrg() {
        Err("it has fewer stream match register groups than promised")
    } else if n1.numcb() < p1.numcb() {
        Err("it has fewer context banks than promised")
    } else if n0.numsidb() < p0.numsidb() {
        Err("it has fewer stream ID bits than promised")
    } else if n0.s1ts() < p0.s1ts() {
        Err("it lacks the stage 1 translation which was promised")
    } else if n2.oas() < p2.oas() {
        Err("its output address size is smaller than promised")
    } else {
        Ok(())
    }
}

/// Global fault interrupt vector state.
#[derive(Default)]
pub(crate) struct GlobalIrqVector {
    pub(crate) irq_def: IrqDef,
    pub(crate) registered: bool,
    // The handler has masked the line while the hardware was in use (it does so every time it
    // runs, and nothing unmasks the line: see `handle_global_irq` for why that is intended, for
    // now). Kept so that a power cycle does not undo that.
    pub(crate) masked_by_fault: bool,
}

// What a context bank recorded of a fault.
pub(super) struct ContextFault {
    fsr: Fsr,
    far: Far,
    fsynr0: Fsynr0,
    cbfrsynra: Cbfrsynra,
}

/// Whether the hardware has power, as far as the driver has been told.
///
/// While the state is not `On`, nothing in the driver touches a register. That is not left to
/// each path to remember: every register access goes through the register shadow
/// (`reg_shadow`), which answers it from memory instead. BTIs keep working; what they do is put
/// into the hardware by `reinit_after_power_on`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PowerState {
    /// Off, or about to be.
    Off,
    /// Powered and programmed.
    On,
}

/// Context bank fault interrupt vector state.
#[derive(Default)]
pub(crate) struct ContextIrqVector {
    pub(crate) irq_def: IrqDef,
    // The line is wanted unmasked. It is unmasked whenever this is set and `irq_live` is.
    pub(crate) enabled: bool,
    pub(crate) registered: bool,
    pub(crate) in_flight: bool,
    /// Set by `shutdown_context_bank_irq` under `SmmuV2::lock` and `irq_lock` when waiting on
    /// `SmmuV2::in_flight_event` for `in_flight` to clear.
    pub(crate) in_flight_waiter: bool,
    /// The interrupt handler has seen this context bank's fault interrupt and left it, masked,
    /// for the fault worker.
    pub(crate) pending: bool,
    /// Count of consecutive worker deliveries on this vector that observed `FSR == 0` without an
    /// intervening real fault or quarantine release; caps re-arming if a line is stuck active.
    pub(crate) consecutive_no_fault: u8,
    pub(crate) bti: Option<RefPtr<SmmuV2Bti>>,
}

/// First mismatched context bank recorded by [`ActlrDiffSummary`].
#[derive(Clone, Copy)]
struct ActlrDiff {
    cb_ndx: u32,
    want: u32,
    has: u32,
}

/// Summarizes `ACTLR` read-back differences observed across context banks during a single
/// initialization or power-on re-initialization pass so a locked Secure `SMMU_SACR.CACHE_LOCK`
/// emits one diagnostic line instead of up to 128.
///
/// `ACTLR` is IMPLEMENTATION DEFINED and need not read as written, so a difference is logged
/// without failing initialization.
#[derive(Default)]
pub(crate) struct ActlrDiffSummary {
    count: u32,
    first: Option<ActlrDiff>,
}

impl ActlrDiffSummary {
    /// Checks `cb_ndx`'s live `ACTLR` against `shadow` and records a mismatch if they differ.
    pub(crate) fn check(&mut self, smmu: &SmmuV2, shadow: &RegShadow, cb_ndx: u32) {
        if let Some((want, has)) = shadow.hw_actlr_difference(&smmu.any_cb_base(cb_ndx), cb_ndx) {
            if self.first.is_none() {
                self.first = Some(ActlrDiff { cb_ndx, want, has });
            }
            self.count += 1;
        }
    }

    /// Emits a single summary log line if any context bank's `ACTLR` differed on read-back.
    pub(crate) fn log(&self, smmu_name: &str) {
        if let Some(ActlrDiff { cb_ndx, want, has }) = self.first {
            dprintf!(
                INFO,
                "{} : {} context bank(s) ACTLR differed on read-back (first: bank {} reads \
                 {:#010x} after {:#010x} was written). If the writes were refused, firmware must \
                 permit them (on an MMU-500, by clearing Secure SMMU_SACR.CACHE_LOCK).\n",
                smmu_name,
                self.count,
                cb_ndx,
                has,
                want
            );
        }
    }
}

/// Init-time immutable hardware configuration cached during `SmmuV2::init`.
#[derive(Debug, Default)]
pub(crate) struct SmmuInitState {
    /// Stashed debug name formatted during initialization.
    pub(super) name: NameArray<32>,
    /// Operating mode determined during init from boot options and hardware capabilities.
    pub(crate) op_mode: ArmSmmuMode,
    /// Whether the boot data identified this instance as an Arm CoreLink MMU-500-family SMMUv2
    /// (`MMU_500`, e.g. `"arm,mmu-500"`, `"qcom,sdm845-smmu-500"`, `"qcom,qsmmu-v500"`).
    pub(crate) is_mmu500: bool,
    /// Optional Secure/hypervisor ceiling on OS-visible context banks (`0` = no override).
    pub(crate) num_context_banks_override: u32,
    /// Cached copies of read-only ID registers fetched during initialization.
    pub(crate) idr0: Idr0,
    pub(crate) idr1: Idr1,
    pub(crate) idr2: Idr2,
    pub(crate) idr7: Idr7,
    /// Mask of valid Stream ID bits (`((1 << NUMSIDB) - 1) | (((1 << NUMSIDB) - 1) << 16)`).
    pub(crate) valid_stream_id_mask: u32,
    /// Number of context banks and stream match register groups actually used by this driver.
    pub(crate) num_cbs: u32,
    pub(crate) num_smrgs: u32,
    /// Virtual address bases of the Global 0, Global 1, and Context Bank 0 register spaces.
    pub(in crate::arm_smmu) gr0_base: SmmuMmio,
    pub(in crate::arm_smmu) gr1_base: SmmuMmio,
    pub(in crate::arm_smmu) cb0_base: SmmuMmio,
    /// Owned fake MMIO register buffer backing `gr0_base`, `gr1_base`, and `cb0_base` for
    /// unregistered unit-test `Smmu` instances.
    #[cfg(ktest)]
    pub(super) unit_test_regs: Option<core::ptr::NonNull<[u64]>>,
}

/// An implementation of an `Iommu` based on the ARM SMMUv2 specification:
/// "ARM System Memory Management Unit Architecture Specification - SMMU architecture version 2.0"
/// Document ID: ARM IHI 0062D.c (ID070417).
#[ksync::guarded]
#[fbl::ref_counted]
#[pin_data(PinnedDrop)]
#[derive(Recyclable)]
#[repr(C)]
pub struct SmmuV2 {
    #[pin]
    pub(crate) list_node: DoublyLinkedListNode<SmmuV2>,
    phys_reg_base: u64,
    init_state: core::cell::UnsafeCell<SmmuInitState>,
    /// The cookies registered with the interrupt controller, one per entry of `global_irqs` and
    /// `context_irqs`. Like `init_state`, these are written once in `init()`, before any handler
    /// is registered, and are immutable from then on. See `IrqCookie`.
    global_irq_cookies: core::cell::UnsafeCell<Box<[IrqCookie]>>,
    context_irq_cookies: core::cell::UnsafeCell<Box<[IrqCookie]>>,

    // Serializes `prepare_power_off` and `reinit_after_power_on`. Taken before every other lock
    // of this SMMU, and by nothing a BTI's holder can call.
    #[mutex]
    pub(crate) power_lock: KMutex<SmmuRawMutex>,
    #[guarded_by(power_lock)]
    pub(crate) power_state: PowerState,
    // `IDR0`, `IDR1`, `IDR2` and `IDR7` as the hardware had them when it was first looked at:
    // at boot, or, for an instance which was off then, when it was first powered (`None` until
    // then; `init_state` holds what the boot data promised of it).
    #[guarded_by(power_lock)]
    pub(crate) known_ids: Option<[u32; 4]>,
    // Whether a request to re-initialize an instance which is on has been remarked on.
    #[guarded_by(power_lock)]
    pub(crate) reinit_while_on_logged: bool,

    #[mutex]
    pub(crate) lock: KMutex<SmmuRawMutex>,
    /// Set while user mode holds this SMMU, given to it by `zx_iommu_create` (`fetch`); a second
    /// request meanwhile fails with `ALREADY_BOUND`.
    ///
    /// Cleared when the IOMMU dispatcher user mode held it through is destroyed, which is when
    /// its last handle is closed (or when `zx_iommu_create` fails after `fetch`):
    /// `unbind_user_mode`. So a component which held the handle and restarted can bind the SMMU
    /// again. BTIs made meanwhile are not undone by that; they hold this object themselves.
    #[guarded_by(lock)]
    pub(crate) user_mode_bound: bool,
    #[pin]
    #[guarded_by(lock)]
    pub(crate) bti_list: DoublyLinkedList<RefPtr<SmmuV2Bti>, DefaultObjectTag, TrackingSize>,
    /// Each SMMU may have up to 128 either stream match register groups, or
    /// context banks, for us to allocate and associate with BTIs. Keep a 128-bit
    /// bitmask for each resource type which tracks which registers/context banks
    /// are still available for allocation (1 means available, 0 means currently in
    /// use).
    #[guarded_by(lock)]
    pub(crate) available_smrgs: Bitmask128,
    #[guarded_by(lock)]
    pub(crate) available_cbs: Bitmask128,
    /// Maximum stage-1 input address width in bits (`32..=48`, bounded by `IDR2.UBS` and 48-bit
    /// VMSAv8-64 tables; provisionally `32` while `off_at_boot` before first power-on).
    #[guarded_by(lock)]
    pub(crate) max_iova_bits: u32,
    /// `true` for an `off_at_boot` SMMUv2 until its first `reinit_after_power_on` probes hardware
    /// `IDR2.UBS` and finalizes every pre-created BTI's `DeviceAspace` and `ContextBank`.
    #[guarded_by(lock)]
    pub(crate) iova_bits_provisional: bool,

    /// Serializes context-bank fault processing (`process_context_faults_bounded`), ordered
    /// `SmmuV2InstanceLock -> power_lock -> SmmuV2::lock -> fault_lock -> SmmuV2Bti::pmt_lock ->
    /// SmmuV2Bti::lock -> irq_lock`.
    #[mutex]
    pub(crate) fault_lock: KMutex<SmmuRawMutex>,
    /// Next context bank index to inspect first on a bounded `fault_worker` DPC turn so high-index
    /// banks cannot be starved by repeated bursts on low-index banks.
    #[guarded_by(fault_lock)]
    fault_scan_cursor: usize,

    #[mutex]
    pub(crate) irq_lock: KMutex<SmmuRawSpinLock>,
    #[guarded_by(irq_lock)]
    pub(crate) global_irqs: Box<[GlobalIrqVector]>,
    #[guarded_by(irq_lock)]
    pub(crate) context_irqs: Box<[ContextIrqVector]>,
    // The hardware has power and is programmed, as far as its interrupts go: a fault interrupt
    // means that there is fault status to read. Clear from the end of `prepare_power_off` to
    // the end of `reinit_after_power_on`, with every line masked. The register shadow's flag
    // for the global registers changes with it, under this lock, so that an interrupt handler
    // which has found this set may use those registers for as long as it holds the lock.
    #[guarded_by(irq_lock)]
    pub(crate) irq_live: bool,

    /// Signaled by `process_context_faults_bounded` after clearing `in_flight` on a bank whose
    /// `in_flight_waiter` flag was set by `shutdown_context_bank_irq`. At most one waiter exists at
    /// a time because `shutdown_context_bank_irq` runs under `SmmuV2::lock`.
    #[pin]
    in_flight_event: SmmuWaitEvent,

    /// Whether a context fault interrupt with no fault recorded in `FSR` has already been logged
    /// on this SMMU instance.
    context_irq_without_fault_logged: AtomicBool,
    /// Whether a global fault interrupt with no fault recorded in `GFSR` has already been logged
    /// on this SMMU instance.
    global_irq_without_fault_logged: AtomicBool,

    /// Runs `fault_worker_thunk` in thread context (via a general DPC in the kernel) when a
    /// context fault interrupt handler asks. Handling a fault can mean rewriting a context bank's
    /// registers and waiting for a TLB invalidation to complete, which is not work for an
    /// interrupt handler.
    #[pin]
    pub(crate) fault_worker: SmmuWorker,

    /// The copy in memory of every register which holds state, through which every register
    /// access of this instance goes (`reg_shadow`). Like `init_state`, written once in `init()`
    /// and immutable from then on; `None` for an instance in disabled mode, whose hardware the
    /// driver only ever looks at. Placed last so it is dropped after all fields that may hold
    /// hooked `SmmuMmio` handles referencing it.
    shadow: core::cell::UnsafeCell<Option<kalloc::Box<RegShadow>>>,
}

// Manual implementation because `#[pin_data]` copies field attributes onto its internal
// projection struct literal, where derive helper attributes like `#[dll_node]` are rejected.
impl DoublyLinkedListContainable<Self> for SmmuV2 {
    #[inline]
    fn get_node(&self) -> &DoublyLinkedListNode<Self> {
        &self.list_node
    }
}

// SAFETY: Mutable fields of `SmmuV2` are either initialized once in `init()` before publication or
// synchronized by `lock`, `fault_lock`, `irq_lock`, or `SmmuV2InstanceLock`.
unsafe impl Send for SmmuV2 {}
// SAFETY: Shared access to `SmmuV2` synchronizes mutable state via `lock`, `fault_lock`,
// `irq_lock`, or `SmmuV2InstanceLock`.
unsafe impl Sync for SmmuV2 {}

#[pinned_drop]
impl PinnedDrop for SmmuV2 {
    fn drop(mut self: Pin<&mut Self>) {
        // By the time that we destruct, all of our interrupts should be unregistered.
        // Assert this.
        {
            let this = self.as_ref().get_ref();
            ksync::lock!(let irq_guard = this.lock_irq_lock());
            for vec in irq_guard.global_irqs().iter() {
                debug_assert!(!vec.registered);
            }
            for vec in irq_guard.context_irqs().iter() {
                debug_assert!(!vec.registered);
            }
        }
        {
            let this = self.as_ref().get_ref();
            ksync::lock!(let guard = this.lock_lock());
            debug_assert!(guard.bti_list().is_empty());
        }
        // SAFETY: `bti_list` was verified empty above, and we are in `PinnedDrop::drop`.
        unsafe {
            let mut_ref = self.as_mut().get_unchecked_mut();
            Pin::new_unchecked(mut_ref.bti_list.get_inner_mut()).clear();
            #[cfg(ktest)]
            if let Some(raw_regs) = mut_ref.init_state.get_mut().unit_test_regs.take() {
                // SAFETY: `raw_regs` was allocated via `Box::into_non_null` in
                // `create_for_unit_test`, and `self` is in `PinnedDrop::drop` with `bti_list`
                // empty, so no `SmmuMmio` handle into `raw_regs` remains live.
                drop(Box::from_non_null(raw_regs));
            }
        }
    }
}

extern "C" fn global_irq_thunk(cookie: *mut c_void) {
    // SAFETY: `cookie` was registered in `register_global_irqs` pointing to an `IrqCookie` in
    // `SmmuV2::global_irq_cookies`, which is never written after `init()` and which lives, along
    // with the `SmmuV2` it points to, until after `unregister_interrupts` completes.
    unsafe {
        let cookie = &*(cookie as *const IrqCookie);
        (*cookie.smmu).handle_global_irq(cookie.ndx);
    }
}

/// Worker thread / DPC callback thunk for deferred context-fault processing.
///
/// # Safety
///
/// `arg` must point to a live `SmmuV2` instance that started this worker in `init` and stops it
/// in `unregister_interrupts` before the `SmmuV2` can be dropped.
unsafe extern "C" fn fault_worker_thunk(arg: *const c_void) {
    // SAFETY: Guaranteed by the caller (`SmmuWorker`).
    let smmu = unsafe { &*arg.cast::<SmmuV2>() };
    if smmu.process_context_faults_bounded(Some(MAX_FAULTS_PER_DPC_TURN)) {
        smmu.fault_worker.schedule();
    }
}

extern "C" fn context_irq_thunk(cookie: *mut c_void) {
    // SAFETY: `cookie` was registered in `register_context_irqs` pointing to an `IrqCookie` in
    // `SmmuV2::context_irq_cookies`, which is never written after `init()` and which lives, along
    // with the `SmmuV2` it points to, until after `unregister_interrupts` completes.
    unsafe {
        let cookie = &*(cookie as *const IrqCookie);
        (*cookie.smmu).handle_context_irq(cookie.ndx);
    }
}

trait IrqVectorEntry: Sized {
    const KIND: &'static str;
    const THUNK: extern "C" fn(*mut c_void);

    fn irq_def(&self) -> IrqDef;
    fn registered(&self) -> bool;
    fn set_registered(&mut self, registered: bool);
    fn cookies(smmu: &SmmuV2) -> &core::cell::UnsafeCell<Box<[IrqCookie]>>;
    fn slice<'b>(guard: &'b SmmuV2IrqLockGuard<'_>) -> &'b [Self];
    fn slice_mut<'b>(guard: Pin<&'b mut SmmuV2IrqLockGuard<'_>>) -> &'b mut [Self];
}

impl IrqVectorEntry for GlobalIrqVector {
    const KIND: &'static str = "Global";
    const THUNK: extern "C" fn(*mut c_void) = global_irq_thunk;

    #[inline]
    fn irq_def(&self) -> IrqDef {
        self.irq_def
    }

    #[inline]
    fn registered(&self) -> bool {
        self.registered
    }

    #[inline]
    fn set_registered(&mut self, registered: bool) {
        self.registered = registered;
    }

    #[inline]
    fn cookies(smmu: &SmmuV2) -> &core::cell::UnsafeCell<Box<[IrqCookie]>> {
        &smmu.global_irq_cookies
    }

    #[inline]
    fn slice<'b>(guard: &'b SmmuV2IrqLockGuard<'_>) -> &'b [Self] {
        guard.global_irqs()
    }

    #[inline]
    fn slice_mut<'b>(guard: Pin<&'b mut SmmuV2IrqLockGuard<'_>>) -> &'b mut [Self] {
        guard.global_irqs_mut()
    }
}

impl IrqVectorEntry for ContextIrqVector {
    const KIND: &'static str = "Context";
    const THUNK: extern "C" fn(*mut c_void) = context_irq_thunk;

    #[inline]
    fn irq_def(&self) -> IrqDef {
        self.irq_def
    }

    #[inline]
    fn registered(&self) -> bool {
        self.registered
    }

    #[inline]
    fn set_registered(&mut self, registered: bool) {
        self.registered = registered;
    }

    #[inline]
    fn cookies(smmu: &SmmuV2) -> &core::cell::UnsafeCell<Box<[IrqCookie]>> {
        &smmu.context_irq_cookies
    }

    #[inline]
    fn slice<'b>(guard: &'b SmmuV2IrqLockGuard<'_>) -> &'b [Self] {
        guard.context_irqs()
    }

    #[inline]
    fn slice_mut<'b>(guard: Pin<&'b mut SmmuV2IrqLockGuard<'_>>) -> &'b mut [Self] {
        guard.context_irqs_mut()
    }
}

impl SmmuV2 {
    /// Formats the debug name of the instance at `phys_reg_base`.
    fn format_smmu_name(phys_reg_base: u64) -> NameArray<32> {
        // The name has at least 8 lowercase hex digits, or more if `phys_reg_base > 0xffff_ffff`.
        NameArray::from_fmt(format_args!("SMMU@0x{phys_reg_base:08x}"))
    }

    #[inline]
    pub(crate) fn init_state(&self) -> &SmmuInitState {
        // SAFETY: `init_state` is initialized before `self` is allocated and only mutated inside
        // `init()` while holding `self.lock` before any interrupt handlers are registered or
        // `self` is published to `INSTANCES`.
        unsafe { &*self.init_state.get() }
    }

    // Reads `IDR0`, `IDR1`, `IDR2` and `IDR7` from the hardware.
    fn read_id_registers(gr0_base: &SmmuMmio) -> [u32; 4] {
        [
            Idr0::read_from(gr0_base).reg_value(),
            Idr1::read_from(gr0_base).reg_value(),
            Idr2::read_from(gr0_base).reg_value(),
            Idr7::read_from(gr0_base).reg_value(),
        ]
    }

    /// Returns the register shadow, if this instance has one (it does unless it is in disabled
    /// mode).
    #[inline]
    pub(crate) fn shadow(&self) -> Option<&RegShadow> {
        // SAFETY: `shadow` is only written inside `init()`, before `self` is published.
        unsafe { (*self.shadow.get()).as_deref() }
    }

    /// Compares every register the shadow has a value for with the hardware, logging each
    /// difference. Returns whether there was none. For tests: with the hardware in use, the two
    /// are equal whenever no operation is in progress.
    #[cfg(any(ktest, not(is_kernel)))]
    pub fn shadow_matches_hardware_for_test(&self) -> bool {
        let Some(shadow) = self.shadow() else {
            return true;
        };
        shadow.compare_with_hardware(
            &self.gr0_base(),
            &self.gr1_base(),
            |ndx| self.any_cb_base(ndx),
            |what, ndx, shadow, hw| {
                dprintf!(
                    INFO,
                    "{} : shadow of {}[{}] is {:#x}, hardware has {:#x}\n",
                    self.name(),
                    what,
                    ndx,
                    shadow,
                    hw
                );
            },
        )
    }

    /// Returns the human-readable instance name (e.g. `"SMMU@0x09000000"`).
    #[inline]
    pub fn name(&self) -> &str {
        self.init_state().name.as_str().unwrap_or("")
    }

    /// Returns the physical MMIO base address of this SMMU instance.
    #[inline]
    pub(crate) const fn phys_reg_base(&self) -> u64 {
        self.phys_reg_base
    }

    /// Returns the global operating mode of this SMMU instance.
    #[inline]
    pub fn op_mode(&self) -> ArmSmmuMode {
        self.init_state().op_mode
    }

    /// Returns whether this instance is an Arm CoreLink MMU-500-family SMMUv2 (`MMU_500` in
    /// `params`).
    #[inline]
    pub(crate) fn is_mmu500(&self) -> bool {
        self.init_state().is_mmu500
    }

    /// Returns the valid Stream ID mask (`(mask << 16) | id`) for this SMMU instance.
    #[inline]
    pub(crate) fn valid_stream_id_mask(&self) -> u32 {
        self.init_state().valid_stream_id_mask
    }

    /// Returns the size in bytes of each register page (`4096` or `65536`).
    #[inline]
    pub(crate) fn reg_page_size(&self) -> usize {
        if self.init_state().idr1.pagesize() != 0 { 1usize << 16 } else { 1usize << 12 }
    }

    /// Returns the number of register pages (`1 << (IDR1.NUMPAGENDXB + 1)`).
    ///
    /// See Section 9.6.1 : SMMU_IDR0 and SMMU_IDR1 for more details, in addition to Section 8.1.1.
    ///
    /// Please note that the `IDR1.NUMPAGENDXB` comment defining `reg_page_cnt` appears to be
    /// mis-formatted. It says that the number of pages is `2(NUMPAGENDXB + 1)`, but fails to place
    /// the parenthetical in a superscript, or use some other common notation used to indicate
    /// exponentiation as opposed to multiplication. In the absence of a superscript font, either
    /// `2^(NUMPAGENDXB + 1)` or `2**(NUMPAGENDXB + 1)` could be used as an acceptable substitute.
    /// Section 8.1.1 uses a proper superscript notation, and is more correct/clear.
    #[inline]
    pub(crate) fn reg_page_cnt(&self) -> usize {
        1usize << (self.init_state().idr1.numpagendxb() + 1)
    }

    /// Returns the effective number of Stream Match Register Groups managed by this SMMU.
    #[inline]
    pub(crate) fn num_smrgs(&self) -> u32 {
        self.init_state().num_smrgs
    }

    /// Returns the effective number of Context Banks managed by this SMMU.
    #[inline]
    pub(crate) fn num_cbs(&self) -> u32 {
        self.init_state().num_cbs
    }

    /// Returns the `GR0` MMIO bank handle.
    #[inline]
    pub(in crate::arm_smmu) fn gr0_base(&self) -> SmmuMmio {
        self.init_state().gr0_base
    }

    /// Returns the `GR1` MMIO bank handle.
    #[inline]
    pub(in crate::arm_smmu) fn gr1_base(&self) -> SmmuMmio {
        self.init_state().gr1_base
    }

    /// Returns the `CB0` MMIO bank handle.
    #[inline]
    pub(in crate::arm_smmu) fn cb0_base(&self) -> SmmuMmio {
        self.init_state().cb0_base
    }

    /// Returns the MMIO bank handle for Context Bank `ndx`.
    #[inline]
    pub(in crate::arm_smmu) fn get_cb_base(&self, ndx: u32) -> SmmuMmio {
        debug_assert!(ndx < self.num_cbs());
        self.any_cb_base(ndx)
    }

    /// As `get_cb_base`, for any context bank the register shadow covers. That includes banks the
    /// boot data gave us and which we locked down but do not hand out, for want of an interrupt.
    #[inline]
    pub(in crate::arm_smmu) fn any_cb_base(&self, ndx: u32) -> SmmuMmio {
        let page_sz = self.reg_page_size();
        self.cb0_base().sub_bank(page_sz * (ndx as usize), page_sz, ndx)
    }

    /// Computes the stage 1 output address size to program into `TCR2.PASize` from `IDR2.OAS`,
    /// clamped to the 48 bits our translation tables hold.
    #[inline]
    pub(crate) fn stage1_output_size_from_idr2(idr2: Idr2) -> TcrIps {
        TcrIps::from_raw(idr2.oas().min(TcrIps::Bits48 as u32))
    }

    /// Returns the stage 1 output address size to program into a context bank's `TCR2.PASize`:
    /// what the hardware supports (`IDR2.OAS`, which uses the same encoding), and at most the
    /// 48 bits our translation tables hold.
    #[inline]
    pub(crate) fn stage1_output_size(&self) -> TcrIps {
        Self::stage1_output_size_from_idr2(self.init_state().idr2)
    }

    /// Returns the `TCR.T0SZ` value (`64 - max_iova_bits`, in `16..=32`) to program on stage-1
    /// context banks.
    #[inline]
    pub(crate) fn stage1_t0sz(&self, guard: &SmmuV2LockGuard<'_>) -> u32 {
        64 - *guard.max_iova_bits()
    }

    /// Builds an [`SmmuParams`] view implementing `SmmuController` while holding `guard`.
    #[inline]
    pub(in crate::arm_smmu) fn controller_params<'a>(
        &'a self,
        guard: &'a SmmuV2LockGuard<'_>,
    ) -> SmmuParams<'a> {
        SmmuParams {
            name: self.name(),
            op_mode: self.op_mode(),
            num_smrgs: self.num_smrgs(),
            num_cbs: self.num_cbs(),
            available_smrgs: guard.available_smrgs(),
            available_cbs: guard.available_cbs(),
            gr0_base: self.gr0_base(),
            gr1_base: self.gr1_base(),
            pa_size: self.stage1_output_size(),
            t0sz: self.stage1_t0sz(guard),
            cb0_base: self.cb0_base(),
            reg_page_size: self.reg_page_size(),
        }
    }

    /// Returns the [`IrqDef`] for context bank `ndx`, if within bounds.
    pub(crate) fn get_context_irq(&self, ndx: u32) -> Option<IrqDef> {
        ksync::lock!(let guard = self.lock_irq_lock());
        let idx = ndx as usize;
        if idx < guard.context_irqs().len() {
            Some(guard.context_irqs()[idx].irq_def)
        } else {
            None
        }
    }

    fn find_instance(
        token: &mut LockToken<'_, SmmuV2InstanceLock>,
        phys_reg_base: u64,
    ) -> Option<RefPtr<Self>> {
        for smmu in INSTANCES.get_mut(token).iter() {
            if smmu.phys_reg_base == phys_reg_base {
                return Some(RefPtr::from_ref(smmu));
            }
        }
        None
    }

    /// Looks up a registered `SmmuV2` instance by its physical MMIO base address.
    pub fn find_by_phys_base(phys_reg_base: u64) -> Option<RefPtr<Self>> {
        ksync::lock!(let mut instance_guard = SmmuV2InstanceLock::lock());
        Self::find_instance(instance_guard.as_mut().token_mut(), phys_reg_base)
    }

    /// Creates, initializes, and registers a new `SmmuV2` instance from a ZBI driver config.
    pub fn create(config: &DcfgArmSmmuV2Driver) -> Result<RefPtr<Self>, Status> {
        // It is an error to attempt to create an SMMU instance with registers which
        // have already been used.
        ksync::lock!(let mut instance_guard = SmmuV2InstanceLock::lock());
        if Self::find_instance(instance_guard.as_mut().token_mut(), config.mmio_phys).is_some() {
            return Err(Status::ALREADY_BOUND);
        }

        // Looks like this is a new instance. Allocate an instance, then attempt to
        // initialize it. If we succeed, add the instance to the global list.
        let instance = Self::allocate_empty(config.mmio_phys, SmmuInitState::default())?;

        instance.init(config)?;
        INSTANCES.get_mut(instance_guard.as_mut().token_mut()).push_back(instance.clone());
        Ok(instance)
    }

    fn allocate_empty(
        phys_reg_base: u64,
        init_state: SmmuInitState,
    ) -> Result<RefPtr<Self>, Status> {
        pin_make_ref_counted!(SmmuV2 {
            list_node: DoublyLinkedListNode::new(),
            phys_reg_base,
            init_state: core::cell::UnsafeCell::new(init_state),
            shadow: core::cell::UnsafeCell::new(None),
            power_lock <- KMutex::init(),
            power_state: KCell::new(PowerState::On),
            known_ids: KCell::new(None),
            reinit_while_on_logged: KCell::new(false),
            global_irq_cookies: core::cell::UnsafeCell::new(Box::empty_slice()),
            context_irq_cookies: core::cell::UnsafeCell::new(Box::empty_slice()),
            lock <- KMutex::init(),
            user_mode_bound: KCell::new(false),
            bti_list <- KCell::pin_init(DoublyLinkedList::new()),
            available_smrgs: KCell::new(Bitmask128::new()),
            available_cbs: KCell::new(Bitmask128::new()),
            max_iova_bits: KCell::new(48),
            iova_bits_provisional: KCell::new(false),
            fault_lock <- KMutex::init(),
            fault_scan_cursor: KCell::new(0),
            irq_lock <- KMutex::init(),
            global_irqs: KCell::new(Box::empty_slice()),
            context_irqs: KCell::new(Box::empty_slice()),
            irq_live: KCell::new(false),
            in_flight_event <- SmmuWaitEvent::init(),
            context_irq_without_fault_logged: AtomicBool::new(false),
            global_irq_without_fault_logged: AtomicBool::new(false),
            fault_worker <- SmmuWorker::init(),
        })
        .map_err(|_| Status::NO_MEMORY)
    }

    /// Number of fake SMRGs in unit-test `SmmuV2` instances.
    #[cfg(ktest)]
    pub(super) const TEST_NUM_SMRGS: u32 = 6;

    /// Number of fake Context Banks in unit-test `SmmuV2` instances.
    #[cfg(ktest)]
    pub(super) const TEST_NUM_CBS: u32 = 6;

    /// Creates an unregistered `SmmuV2` backed by an owned fake MMIO register buffer (`GR0`,
    /// `GR1`, and 6 `CB` pages) for in-kernel unit tests without touching peripheral maps or
    /// hardware interrupt controllers.
    #[cfg(ktest)]
    pub(in crate::arm_smmu) fn create_for_unit_test(
        op_mode: ArmSmmuMode,
    ) -> Result<RefPtr<Self>, Status> {
        Self::create_for_unit_test_with_params(op_mode, 0x0900_0000, Self::TEST_NUM_CBS, false)
    }

    /// Creates a unit-test `SmmuV2` with custom `phys_reg_base`, `num_cbs` (`<= TEST_NUM_CBS`),
    /// and optional registration in `INSTANCES`.
    #[cfg(ktest)]
    pub(in crate::arm_smmu) fn create_for_unit_test_with_params(
        op_mode: ArmSmmuMode,
        phys_reg_base: u64,
        num_cbs: u32,
        register_instance: bool,
    ) -> Result<RefPtr<Self>, Status> {
        assert!(num_cbs <= Self::TEST_NUM_CBS);
        // `GR0` + `GR1` + `CB0..CB5` packed back-to-back as independent `SmmuMmio` banks.
        const TEST_REG_PAGES: usize = 2 + (SmmuV2::TEST_NUM_CBS as usize);
        const UNIT_TEST_FAKE_REG_WORDS: usize =
            TEST_REG_PAGES * (PAGE_SIZE_USIZE / core::mem::size_of::<u64>());

        let fake_regs = Box::<[u64]>::try_new_zeroed_init_slice(UNIT_TEST_FAKE_REG_WORDS)
            .map_err(|_| Status::NO_MEMORY)?;
        let raw_regs = Box::into_non_null(fake_regs);
        let mut free_raw_regs = zr::defer(|| {
            // SAFETY: `raw_regs` came from `Box::into_non_null(fake_regs)` above and
            // `allocate_empty` failed before `SmmuV2` took ownership.
            unsafe { drop(Box::from_non_null(raw_regs)) };
        });
        let base_ptr = raw_regs.as_ptr().cast::<u64>();
        // SAFETY: `raw_regs` is an 8-byte-aligned `TEST_REG_PAGES * PAGE_SIZE_USIZE` heap
        // allocation owned by `SmmuInitState::unit_test_regs` until `SmmuV2`'s `PinnedDrop::drop`
        // runs after all child BTIs/PMTs have been torn down, split into disjoint sub-slices, and
        // writes to this RAM-backed test buffer cannot cause DMA or hardware UB.
        let (gr0_base, gr1_base, cb0_base) = unsafe {
            (
                SmmuMmio::from_mut_ptr(base_ptr, PAGE_SIZE_USIZE),
                SmmuMmio::from_mut_ptr(base_ptr.byte_add(PAGE_SIZE_USIZE), PAGE_SIZE_USIZE),
                SmmuMmio::from_mut_ptr(
                    base_ptr.byte_add(2 * PAGE_SIZE_USIZE),
                    (Self::TEST_NUM_CBS as usize) * PAGE_SIZE_USIZE,
                ),
            )
        };

        let name = Self::format_smmu_name(phys_reg_base);
        let mut idr0 = Idr0::from_value(0);
        // Stage-1 translation + stream matching, 15-bit StreamIDs, 1 global fault IRQ.
        idr0.set_s1ts(1)
            .set_sms(1)
            .set_numsmrg(Self::TEST_NUM_SMRGS)
            .set_numsidb(15)
            .set_numirpt(1);
        let mut idr1 = Idr1::from_value(0);
        // 4 KiB register pages (`pagesize = 0`), `2^(1 + 1) = 4` global pages (`numpagendxb = 1`).
        idr1.set_pagesize(0).set_numpagendxb(1).set_numcb(Self::TEST_NUM_CBS);
        let mut idr2 = Idr2::from_value(0);
        // 49-bit UBS (`5`) and 48-bit input/output address sizes (`5` per SMMUv2 Table 9-5) with
        // VMSAv8-64 4 KiB granule.
        idr2.set_ubs(5).set_ias(5).set_oas(5).set_ptfsv8_4kb(1);
        let mut idr7 = Idr7::from_value(0);
        idr7.set_major(2).set_minor(0);

        let init_state = SmmuInitState {
            name,
            op_mode,
            is_mmu500: false,
            num_context_banks_override: 0,
            idr0,
            idr1,
            idr2,
            idr7,
            valid_stream_id_mask: SmrValue::FULL_VALID_MASK,
            num_cbs,
            num_smrgs: Self::TEST_NUM_SMRGS,
            gr0_base,
            gr1_base,
            cb0_base,
            unit_test_regs: Some(raw_regs),
        };
        let instance = Self::allocate_empty(phys_reg_base, init_state)?;
        free_raw_regs.cancel();

        // Seed ID registers into `fake_regs` so `reinit_after_power_on` sees consistent hardware
        // IDs, and install/hook `RegShadow` for non-`Disabled` modes before initial lockdown.
        gr0_base.write32(
            regio::Offset::<u32, regio::RwUnsafe>::new(Idr0::OFFSET as usize),
            idr0.reg_value(),
        );
        gr0_base.write32(
            regio::Offset::<u32, regio::RwUnsafe>::new(Idr1::OFFSET as usize),
            idr1.reg_value(),
        );
        gr0_base.write32(
            regio::Offset::<u32, regio::RwUnsafe>::new(Idr2::OFFSET as usize),
            idr2.reg_value(),
        );
        gr0_base.write32(
            regio::Offset::<u32, regio::RwUnsafe>::new(Idr7::OFFSET as usize),
            idr7.reg_value(),
        );

        let (gr0_base, gr1_base) = if op_mode != ArmSmmuMode::Disabled {
            let shadow = RegShadow::new_boxed()?;
            shadow.set_limits(Self::TEST_NUM_SMRGS, Self::TEST_NUM_CBS);
            // SAFETY: `instance` has not been published yet; storing `shadow` in
            // `instance.shadow` first keeps the `Box<RegShadow>` at a stable address for the
            // lifetime of `instance` with no `&mut RegShadow`, and `shadow` drops last.
            let (hooked_gr0, hooked_gr1, hooked_cb0) = unsafe {
                *instance.shadow.get() = Some(shadow);
                let shadow = (*instance.shadow.get()).as_deref().unwrap();
                let h_gr0 = shadow.hooked(gr0_base, SPACE_GR0);
                let h_gr1 = shadow.hooked(gr1_base, SPACE_GR1);
                let h_cb0 = shadow.hooked(cb0_base, SPACE_CB0);
                let st = &mut *instance.init_state.get();
                st.gr0_base = h_gr0;
                st.gr1_base = h_gr1;
                st.cb0_base = h_cb0;
                (h_gr0, h_gr1, h_cb0)
            };
            let _ = hooked_cb0;
            // Seed `sCR0` through the hooked handle so both `fake_regs` and `RegShadow` record
            // the active boot configuration (`USFCFG = 1`, `CLIENTPD = Enabled`).
            Cr0::from_value(0).set_usfcfg(1).set_clientpd(ClientPd::Enabled).write_to(&hooked_gr0);
            (hooked_gr0, hooked_gr1)
        } else {
            (gr0_base, gr1_base)
        };
        let _ = gr0_base;

        {
            ksync::lock!(let mut guard = instance.lock_lock());
            guard.as_mut().available_smrgs_mut().set_lowest_n_bits(Self::TEST_NUM_SMRGS);
            guard.as_mut().available_cbs_mut().set_lowest_n_bits(num_cbs);
            let params = instance.controller_params(&guard);
            for i in 0..Self::TEST_NUM_SMRGS {
                StreamMatchRegGroup::disable_at(&params, i);
            }
            for i in 0..Self::TEST_NUM_CBS {
                ContextBank::disable_for_lockdown_at(
                    gr1_base,
                    instance.any_cb_base(i),
                    i,
                    instance.stage1_output_size(),
                    instance.stage1_t0sz(&guard),
                );
            }
        }

        if register_instance {
            ksync::lock!(let mut instance_guard = SmmuV2InstanceLock::lock());
            if Self::find_instance(instance_guard.as_mut().token_mut(), phys_reg_base).is_some() {
                return Err(Status::ALREADY_BOUND);
            }
            INSTANCES.get_mut(instance_guard.as_mut().token_mut()).push_back(instance.clone());
        }

        Ok(instance)
    }

    /// Looks up and binds an `SmmuV2` instance matching `desc` (a
    /// [`crate::arm_smmu::common::zx_iommu_desc_arm_smmu_t`]).
    ///
    /// Returns `Ok(Some(smmu))` when the SMMU is in `Passthru` or `Enforced` mode, or `Ok(None)`
    /// when the global or per-instance SMMU mode is `Disabled` (indicating the caller should
    /// substitute a `StubIommu`).
    pub fn fetch(desc: &[u8]) -> Result<Option<RefPtr<Self>>, Status> {
        // Check our parameters, then go looking for an instance which was created
        // during kernel startup which has not already been bound by user-mode.
        let Ok(bytes) =
            <[u8; core::mem::size_of::<zx_types::zx_iommu_desc_arm_smmu_t>()]>::try_from(desc)
        else {
            dprintf!(INFO, "Bad desc when fetching SMMUv2 ({:p}, {})\n", desc.as_ptr(), desc.len());
            return Err(Status::INVALID_ARGS);
        };

        // Keep masking the low 3 bits (`& !7u64`) until all board DML/devicetree configurations
        // have migrated off the legacy `base_address | 1` workaround that sets the LSB to
        // distinguish an SMMU IOMMU descriptor from a stub IOMMU at the same base address.
        let register_base = u64::from_ne_bytes(bytes) & !7u64;

        ksync::lock!(let mut instance_guard = SmmuV2InstanceLock::lock());
        let Some(instance) =
            Self::find_instance(instance_guard.as_mut().token_mut(), register_base)
        else {
            // When SMMUs are disabled by default, a request we cannot match to an instance gets a
            // stub IOMMU rather than an error: the caller is on a system which, as far as it
            // should be able to tell, has no SMMU.
            //
            // The default does not decide the answer for an instance we do find, though. The mode
            // of a specific SMMU can be overridden by its base address, in either direction, and
            // it is the instance's own mode which says whether it is in use (below).
            let disabled_by_default = SmmuEnv::boot_option_smmu_mode(None) == ArmSmmuMode::Disabled;
            return if disabled_by_default { Ok(None) } else { Err(Status::NOT_FOUND) };
        };

        // If the instance requested by the user is disabled, whether by default or because its
        // mode has been overridden, do not return a reference to it. Give them a new stub IOMMU
        // instance instead. Any disabled SMMUs we have in our global list are only there so we
        // can dump registers using `k` commands.
        if instance.op_mode() == ArmSmmuMode::Disabled {
            return Ok(None);
        }

        ksync::lock!(let mut guard = instance.lock_lock());
        if !*guard.user_mode_bound() {
            *guard.as_mut().user_mode_bound_mut() = true;
            Ok(Some(instance.clone()))
        } else {
            Err(Status::ALREADY_BOUND)
        }
    }

    /// Ends the binding made by `fetch`: the IOMMU dispatcher user mode held this SMMU through
    /// has been destroyed, or could not be made at all.
    ///
    /// The caller ends each binding exactly once. Nothing else is undone: a BTI made through
    /// the binding stays in `bti_list` until its own last handle is closed, and whoever binds
    /// next gets `ALREADY_EXISTS` from `create_bti` for a stream ID such a BTI still has.
    pub(crate) fn unbind_user_mode(&self) {
        ksync::lock!(let mut guard = self.lock_lock());
        assert!(*guard.user_mode_bound());
        *guard.as_mut().user_mode_bound_mut() = false;
    }

    /// Cleanly tears down an `SmmuV2` instance between tests and removes it from the static
    /// `INSTANCES` list while verifying destructor invariants.
    ///
    /// In production kernel boots, `SmmuV2` instances registered in `INSTANCES` live for the
    /// lifetime of the kernel, whereas unit and model tests create and destroy multiple `SmmuV2`
    /// instances within a single process.
    #[cfg(any(ktest, not(is_kernel)))]
    pub fn destroy_for_test(smmu: RefPtr<Self>) {
        let mut target: Option<RefPtr<Self>> = None;
        {
            ksync::lock!(let mut instance_guard = SmmuV2InstanceLock::lock());
            let list = INSTANCES.get_mut(instance_guard.as_mut().token_mut());
            let found = list.iter().any(|s| core::ptr::eq(s, &*smmu));
            if found {
                // SAFETY: `smmu` was verified to be in `INSTANCES`.
                target = unsafe { list.erase(&*smmu) };
            }
        }
        drop(smmu);
        let Some(target) = target else {
            return;
        };

        target.teardown_btis_for_test();

        {
            ksync::lock!(let _guard = target.lock_lock());
            target.unregister_interrupts();
        }
        drop(target);
    }

    /// Tears down an unregistered `SmmuV2` created by [`Self::create_for_unit_test`], dismantling
    /// any remaining orphaned or adopted BTIs before dropping the instance.
    #[cfg(ktest)]
    pub(in crate::arm_smmu) fn shutdown_for_unit_test(smmu: RefPtr<Self>) {
        smmu.teardown_btis_for_test();
        drop(smmu);
    }

    #[cfg(any(ktest, not(is_kernel)))]
    fn teardown_btis_for_test(&self) {
        // Shut down any remaining adopted or quarantined BTIs before unregistering
        // interrupts so all `ContextBank`, `StreamMatchRegGroup`, and `DeviceAspace`
        // resources are cleanly released.
        loop {
            let bti = {
                ksync::lock!(let guard = self.lock_lock());
                guard.bti_list().front().map(RefPtr::from_ref)
            };
            let Some(bti) = bti else {
                break;
            };

            // Unpin any PMTs left active by an early test failure before shutting down the BTI.
            loop {
                let pmt = {
                    ksync::lock!(let pmt_guard = bti.lock_pmt_lock());
                    pmt_guard.active_pmt_list().front().map(RefPtr::from_ref)
                };
                let Some(pmt) = pmt else {
                    break;
                };
                pmt.release_pinned_memory();
            }

            let is_adopted = {
                ksync::lock!(let mut pmt_guard = bti.lock_pmt_lock());
                ksync::lock!(let bti_guard = bti.lock_lock());
                *pmt_guard.as_mut().quarantined_pmt_count_mut() = 0;
                *pmt_guard.as_mut().quarantined_page_count_mut() = 0;
                *pmt_guard.as_mut().orphaned_mut() = false;
                *bti_guard.mode() == BtiMode::Adopted
            };

            if is_adopted {
                let (removed, local_cb) = {
                    ksync::lock!(let mut guard = self.lock_lock());
                    let maybe_cb_ndx = {
                        ksync::lock!(let bti_guard = bti.lock_lock());
                        bti_guard.context_bank().as_ref().map(|cb| cb.cb_ndx())
                    };
                    if let Some(cb_ndx) = maybe_cb_ndx {
                        self.shutdown_context_bank_irq(&guard, cb_ndx);
                    }
                    let local_cb = {
                        ksync::lock!(let mut bti_guard = bti.lock_lock());
                        while let Some(mut smrg) = bti_guard.as_mut().smrg_list_mut().pop_front() {
                            let ndx = smrg.smrg_ndx();
                            smrg.disable();
                            guard.as_mut().available_smrgs_mut().set_bit(ndx);
                        }
                        let mut cb = bti_guard.as_mut().context_bank_mut().take();
                        if let Some(ref mut cb) = cb {
                            cb.release_adopted_for_test();
                            guard.as_mut().available_cbs_mut().set_bit(cb.cb_ndx());
                        }
                        *bti_guard.as_mut().mode_mut() = BtiMode::Shutdown;
                        cb
                    };
                    assert!(bti.in_container());
                    // SAFETY: `bti` was obtained from `self.bti_list` (the only list it can be
                    // linked in) and verified `in_container()` under `self.lock`.
                    let removed = unsafe { guard.as_mut().bti_list_mut().erase(&*bti) };
                    (removed, local_cb)
                };
                {
                    ksync::lock!(let mut bti_guard = bti.lock_lock());
                    *bti_guard.as_mut().smmu_mut() = None;
                }
                drop(local_cb);
                drop(removed);
            } else {
                bti.on_end_of_life();
            }
        }
    }

    /// Creates a new [`SmmuV2Bti`] for `bus_txn_id`.
    pub fn create_bti(&self, bus_txn_id: u64) -> Result<RefPtr<SmmuV2Bti>, Status> {
        // If our SMMU driver is set to disabled, no one should be attempting to
        // allocate any BTIs here. They should be using StubIommus instead. Check
        // upfront before acquiring `self.lock` or touching hardware registers.
        let bti_mode = match self.op_mode() {
            ArmSmmuMode::Passthru => BtiMode::Bypass,
            ArmSmmuMode::Enforced => BtiMode::Translation,
            ArmSmmuMode::Disabled => return Err(Status::BAD_STATE),
        };

        // Start by making sure the mask/id being passed to us is supported.
        let stream_ids = SmrValue::from_bti_id(bus_txn_id, self.valid_stream_id_mask())?;

        // Next, make sure that this mask/id does not collide with any Stream IDs
        // owned by existing BTIs.
        ksync::lock!(let mut guard = self.lock_lock());

        for bti in guard.bti_list().iter() {
            if bti.smr_intersects(stream_ids) {
                return Err(Status::ALREADY_EXISTS);
            }
        }

        // Great! It looks like this is a new set of stream IDs. We'll need to
        // allocate an SMRG and a ContextBank in order to proceed. See if we have any
        // to allocate.
        let smrg_ndx = guard.available_smrgs().find_first_set_bit().ok_or(Status::NO_RESOURCES)?;
        let cb_ndx = guard.available_cbs().find_first_set_bit().ok_or(Status::NO_RESOURCES)?;

        // Looks like we have the resources available, construct objects to manage them.
        let params = self.controller_params(&guard);
        let smrg = StreamMatchRegGroup::create_and_lockdown(&params, smrg_ndx, stream_ids)?;
        let cb = match ContextBank::create_and_lockdown(&params, cb_ndx) {
            Ok(cb) => cb,
            Err(err) => {
                // An SMRG has to be disabled before it is dropped (its `Drop` asserts this).
                // The register writes repeat the values `create_and_lockdown` wrote a moment
                // ago with `lock` held throughout, so no register changes value and the SMRG
                // stays disabled.
                let mut smrg = smrg;
                smrg.disable();
                return Err(err);
            }
        };

        // Almost there. Now we just need to construct a BTI, and activate it
        // according to our current SMMU mode of operation (either passthru, or
        // enforced).
        let bti = SmmuV2Bti::create(self, &mut guard, smrg, Some(cb), bti_mode)?;

        // Victory! Add ourselves to the list of active BTIs, and return a reference
        // for the BTI dispatcher to hold on to.
        guard.as_mut().bti_list_mut().push_back(bti.clone());
        Ok(bti)
    }

    fn init(&self, config: &DcfgArmSmmuV2Driver) -> Result<(), Status> {
        ksync::lock!(let mut power_guard = self.lock_power_lock());
        ksync::lock!(let mut guard = self.lock_lock());

        // An instance which has no power yet cannot be asked what it is. The boot data says
        // instead, and from here to the end of this function nothing touches a register: the
        // few reads made directly are skipped, and everything else goes through the register
        // shadow, which is told that the hardware is not in use. What this function "writes"
        // is thereby collected in the shadow, and is put into the hardware by the first
        // `reinit_after_power_on`, which also checks what the boot data said.
        //
        // **Not run on hardware, nor under an emulator**: tested against the host tests' model
        // only.
        //
        // The mode comes first: an instance we are not going to program needs nothing
        // promised of it but that it is off.
        let op_mode = SmmuEnv::boot_option_smmu_mode(Some(self.phys_reg_base));
        let promised = promised_id_registers(config, op_mode != ArmSmmuMode::Disabled)?;
        let off_at_boot = promised.is_some();
        let is_mmu500 = config.params.flags.contains(ArmSmmuV2Flags::MMU_500);

        if !self.phys_reg_base.is_multiple_of(8) {
            dprintf!(
                INFO,
                "ERROR - SMMU@{:#010x} : register base is not 8-byte aligned\n",
                self.phys_reg_base
            );
            return Err(Status::INVALID_ARGS);
        }

        // First, find the initial 4 KiB page of our register bank in the peripheral map so we can
        // read `IDR0..2` (when powered and active, or later on demand from the debug console in
        // `Disabled` mode). Once `IDR1` gives the full register page size and count, verify below
        // that the peripheral map covers the entire `2 * reg_size` aperture.
        let reg_vaddr = SmmuEnv::periph_paddr_range_to_vaddr(self.phys_reg_base, PAGE_SIZE_USIZE);
        if reg_vaddr == 0 {
            dprintf!(
                INFO,
                "ERROR - SMMU@{:#010x} : peripheral map does not cover initial GR0 page\n",
                self.phys_reg_base
            );
            return Err(Status::NO_RESOURCES);
        }
        // SAFETY: `self.phys_reg_base` is 8-byte aligned and peripheral mappings preserve
        // page-offset alignment, so `reg_vaddr` is non-zero and 8-byte aligned. `[reg_vaddr,
        // reg_vaddr + PAGE_SIZE_USIZE)` lies within a single static/host-region peripheral-map
        // entry for `self.phys_reg_base` valid for the lifetime of `self`. This handle is only
        // used for read-only GR0 probes (ID registers at init, and—if retained in `Disabled` mode
        // when the full frame is unmapped—read-only `Cr0`/`Cr2`, `Smr`/`S2cr`, and ID register
        // accesses, all within the first `0x1000` bytes).
        let gr0_base = unsafe { SmmuMmio::with_size(reg_vaddr, PAGE_SIZE_USIZE) };
        let name = Self::format_smmu_name(self.phys_reg_base);

        // In `Disabled` mode, do not read or write any hardware register at boot (matching SMMUv3
        // and honoring the `kernel.arm64.smmu-mode=disabled` promise that SMMU hardware is ignored,
        // even on boards whose boot shim does not set `OFF_AT_BOOT` for an unpowered or
        // unclocked SMMUv2 domain). Register page layout is discovered lazily only when explicitly
        // asked while powered (such as `reinit_after_power_on` or `smmuv2 dumpregs`).
        if op_mode == ArmSmmuMode::Disabled {
            let [idr0, idr1, idr2, idr7] = promised.unwrap_or([0; 4]);
            let (idr0, idr1, idr2, idr7) = (
                Idr0::from_value(idr0),
                Idr1::from_value(idr1),
                Idr2::from_value(idr2),
                Idr7::from_value(idr7),
            );
            // SAFETY: `self` has not been published yet and we hold `self.lock`.
            unsafe {
                let st = &mut *self.init_state.get();
                st.name = name;
                st.op_mode = ArmSmmuMode::Disabled;
                st.is_mmu500 = is_mmu500;
                st.num_context_banks_override = config.num_context_banks_override;
                st.gr0_base = gr0_base;
                st.idr0 = idr0;
                st.idr1 = idr1;
                st.idr2 = idr2;
                st.idr7 = idr7;
            }
            if off_at_boot {
                let frame_size = 2 * self.reg_page_size() * self.reg_page_cnt();
                if SmmuEnv::periph_paddr_range_to_vaddr(self.phys_reg_base, frame_size) == 0 {
                    dprintf!(
                        INFO,
                        "WARNING - {} : peripheral map does not cover its promised {:#x}-byte \
                         register frame (disabled mode)\n",
                        self.name(),
                        frame_size
                    );
                }
            }
            *power_guard.as_mut().power_state_mut() =
                if off_at_boot { PowerState::Off } else { PowerState::On };
            *power_guard.as_mut().known_ids_mut() = None;
            {
                ksync::lock!(let mut irq_guard = self.lock_irq_lock());
                *irq_guard.as_mut().irq_live_mut() = false;
            }
            dprintf!(
                INFO,
                "Found {} (disabled mode{})\n",
                self.name(),
                if off_at_boot { "; off at boot" } else { "" }
            );
            return Ok(());
        }

        // Read and cache our ID registers (or use the values promised in the ZBI when off at
        // boot).
        let [idr0, idr1, idr2, idr7] =
            promised.unwrap_or_else(|| Self::read_id_registers(&gr0_base));
        let (idr0, idr1, idr2, idr7) = (
            Idr0::from_value(idr0),
            Idr1::from_value(idr1),
            Idr2::from_value(idr2),
            Idr7::from_value(idr7),
        );

        // SAFETY: `self` has not been published yet and we hold `self.lock`.
        unsafe {
            let st = &mut *self.init_state.get();
            st.name = name;
            st.is_mmu500 = is_mmu500;
            st.num_context_banks_override = config.num_context_banks_override;
            st.gr0_base = gr0_base;
            st.idr0 = idr0;
            st.idr1 = idr1;
            st.idr2 = idr2;
            st.idr7 = idr7;
        }

        // **`SMMU_IDR7` is not tested for SMMUv1 vs SMMUv2 admission**, even though
        // `SMMU_IDR7.MAJOR` might look like an architecture version check. That field is "the
        // major part of the implementation version number" (section 9.6.1): the revision of the
        // product, not of the architecture. An Arm MMU-500 at product revision r0p0, an SMMUv2,
        // reads 0.0 there, and one at r2p1 reads 2.1; an MMU-401, an SMMUv1, reads 0.1. Checking
        // it for admission would turn away real SMMUv2s and keep SMMUv1s out only by coincidence.
        // So the value is logged for what it is, and only checked (`IDR7.MAJOR >= 2`, `r2p0+`)
        // when `is_mmu500` has already been established from the boot data's `compatible` flag to
        // know whether `SMMU_sACR.CACHE_LOCK` (bit 26) exists.
        //
        // What decides is what the instance can do, which the checks below read from the other
        // ID registers. They do **not** tell an SMMUv1 from an SMMUv2, and no register does: an
        // MMU-401's ID registers are ones an SMMUv2 could have (stream matching; `NUMIRPT == 1`,
        // which there means one interrupt for all its context banks to share; bit 12 of
        // `SMMU_IDR2`, which there means something else). Which version of the architecture an
        // instance implements is for whoever describes it to us to know, and to keep an SMMUv1
        // from us: the devicetree boot shim does, going by `compatible`, and says so in the log
        // (`ArmDevicetreeSmmuItem::kCompatibleDevices`). Whatever we are given, we take to be
        // an SMMUv2.
        if promised.is_none() {
            dprintf!(
                INFO,
                "Found {} (implementation revision {}.{})\n",
                self.name(),
                idr7.major(),
                idr7.minor()
            );
        } else {
            dprintf!(INFO, "Found {} (off at boot; not probed yet)\n", self.name());
        }

        // Figure out how many context banks and SMRs we are allowed to use. This is
        // based on how many are still available to us after the secure side of things
        // has taken theirs, as well as the artificial limit which might be passed to
        // us by configuration.
        let (num_smrgs, total_os_cbs) = match effective_smrg_and_cb_counts(
            idr0.numsmrg(),
            idr1.numcb(),
            config.num_smr_override,
            config.num_context_banks_override,
        ) {
            Ok(counts) => counts,
            Err(status) => {
                dprintf!(
                    INFO,
                    "ERROR - {} reserved SMRG or context bank count (NUMSMRG={}, NUMCB={}, overrides=({}, {}))\n",
                    self.name(),
                    idr0.numsmrg(),
                    idr1.numcb(),
                    config.num_smr_override,
                    config.num_context_banks_override,
                );
                return Err(status);
            }
        };

        // Each context bank occupies one page within `cb0_base` (`reg_page_cnt()` pages).
        if total_os_cbs > self.reg_page_cnt() as u32 {
            dprintf!(
                INFO,
                "ERROR - {} invalid SMRG or context bank count \
                 (NUMSMRG={}, NUMCB={}, reg_page_cnt={})\n",
                self.name(),
                num_smrgs,
                total_os_cbs,
                self.reg_page_cnt()
            );
            return Err(Status::NOT_SUPPORTED);
        }

        // Every context bank this driver sets up — even in `Passthru` mode, via
        // `ContextBank::set_mode` / `BtiMode::Bypass` — is a stage-1 context bank, so an SMMUv2
        // without stage-1 translation (`IDR0.S1TS == 0`) is refused outside `Disabled` mode.
        if idr0.s1ts() == 0 {
            dprintf!(
                INFO,
                "ERROR - {} does not support Stage 1 Translation (IDR0 {:#010x}), which this \
                 driver requires\n",
                self.name(),
                idr0.reg_value()
            );
            return Err(Status::NOT_SUPPORTED);
        }

        // Compute the base addresses of the register banks we plan to use (see Section 8.1 of the
        // SMMUv2 architecture specification) and verify full peripheral-map coverage.
        let page_size = self.reg_page_size();
        let reg_size = page_size * self.reg_page_cnt();
        let frame_size = 2 * reg_size;
        let full_vaddr = SmmuEnv::periph_paddr_range_to_vaddr(self.phys_reg_base, frame_size);
        if full_vaddr == 0 {
            dprintf!(
                INFO,
                "ERROR - {} : peripheral map does not cover its {:#x}-byte register frame\n",
                self.name(),
                frame_size
            );
            return Err(Status::NO_RESOURCES);
        }
        // SAFETY: `self.phys_reg_base` is 8-byte aligned (validated above) and `page_size` and
        // `reg_size` are multiples of 4 KiB, so all three base addresses are non-zero and 8-byte
        // aligned. `[full_vaddr, full_vaddr + 2 * reg_size)` lies within a single
        // static/host-region peripheral-map entry for `self.phys_reg_base` valid for the lifetime
        // of `self` (so `full_vaddr + page_size` and `full_vaddr + reg_size` cannot wrap),
        // `reg_page_cnt() >= 2` ensures `2 * page_size <= reg_size` so `gr1_base` does not
        // overlap `cb0_base`, and all register writes issued through these handles uphold SMMU
        // hardware/DMA invariants.
        let (mut gr0_base, mut gr1_base, mut cb0_base) = unsafe {
            (
                SmmuMmio::with_size(full_vaddr, page_size),
                SmmuMmio::with_size(full_vaddr + page_size, page_size),
                SmmuMmio::with_size(full_vaddr + reg_size, reg_size),
            )
        };

        // Every context bank we set up is an AArch64 one with 4KB pages (`CBA2R.VA64`, and the
        // tables `vmsav8_64` builds). An SMMUv2 need not implement that format: one which has
        // only the AArch32 formats would ignore `VA64`, and nothing after that would be what
        // we think it is. Refuse it here, before anything has been written to it.
        if idr2.ptfsv8_4kb() == 0 {
            dprintf!(
                INFO,
                "ERROR - {} does not support the AArch64 translation format with 4KB pages \
                 (IDR2 {:#010x})\n",
                self.name(),
                idr2.reg_value()
            );
            return Err(Status::NOT_SUPPORTED);
        }

        // `SMMU_IDR2.OAS` bounds downstream output physical addresses, while this driver builds
        // 48-bit VMSAv8-64 descriptors (`VALID_ADDR_MASK`). Reject reserved `OAS` encodings (`> 5`)
        // and any instance whose `OAS` cannot address all system PMM RAM before writing to
        // hardware.
        assert!(op_mode != ArmSmmuMode::Disabled);
        let Some(oas) = oas_bits(idr2.oas()) else {
            dprintf!(
                INFO,
                "ERROR - {} has reserved output address size encoding (IDR2 {:#010x})\n",
                self.name(),
                idr2.reg_value()
            );
            return Err(Status::NOT_SUPPORTED);
        };
        let eff_oas = oas.min(48);
        let max_ram = SmmuEnv::max_ram_paddr_exclusive();
        if max_ram > (1u64 << eff_oas) {
            dprintf!(
                INFO,
                "ERROR - {} output address size ({} bits, IDR2 {:#010x}) cannot address all \
                 system PMM RAM (up to {:#x})\n",
                self.name(),
                eff_oas,
                idr2.reg_value(),
                max_ram
            );
            return Err(Status::NOT_SUPPORTED);
        }

        // Stage-2-only context banks (`IDR1.NUMS2CB`, valid when `IDR0.S2TS != 0`, IHI 0062D.c
        // sections 2.6.1 and 9.6.1) are grouped together starting at context bank 0. Because this
        // driver programs every bank from index 0 as a stage-1 AArch64 bank, refuse any SMMUv2
        // with stage-2-only banks before writing to hardware.
        if idr0.s2ts() != 0 && idr1.nums2cb() != 0 {
            dprintf!(
                INFO,
                "ERROR - {} has {} stage-2-only context bank(s) (IDR1 {:#010x}), which this \
                 driver does not support\n",
                self.name(),
                idr1.nums2cb(),
                idr1.reg_value()
            );
            return Err(Status::NOT_SUPPORTED);
        }

        // Size stage-1 device address spaces and `TCR.T0SZ` to the upstream bus width
        // (`IDR2.UBS`, capped at 48 bits for 4-level VMSAv8-64 4KB tables). An off-at-boot
        // instance has no `UBS` in `params`, so it starts provisionally capped at the
        // architectural 32-bit minimum (`4 GiB`, with an `L0` root) and expands/finalizes
        // infallibly on its first `reinit_after_power_on`.
        if off_at_boot {
            *guard.as_mut().max_iova_bits_mut() = 32;
            *guard.as_mut().iova_bits_provisional_mut() = true;
        } else {
            let Some(raw_ubs_bits) = ubs_bits(idr2.ubs()) else {
                dprintf!(
                    INFO,
                    "ERROR - {} has reserved upstream bus size encoding (IDR2 {:#010x})\n",
                    self.name(),
                    idr2.reg_value()
                );
                return Err(Status::NOT_SUPPORTED);
            };
            *guard.as_mut().max_iova_bits_mut() = raw_ubs_bits.min(48);
            *guard.as_mut().iova_bits_provisional_mut() = false;
        }

        // This code currently depends on stream-matching support and does not support
        // the older stream indexing mode.
        if idr0.sms() == 0 {
            dprintf!(
                INFO,
                "ERROR - {} does not support stream-matching (IDR0 {:#010x})\n",
                self.name(),
                idr0.reg_value()
            );
            return Err(Status::NOT_SUPPORTED);
        }

        // This code does not currently support extended stream IDs. When extended
        // stream IDs are supported and enabled, the match registers' ID and MASK
        // fields move from being 15 bits, to 16 bits, and the location of the "valid"
        // bit moves from the SMR (stream match register) to the S2CB (stream to
        // context bank) register. Currently, if the feature is enabled and supported
        // when we come out of the bootloader, we _assume_ that it is required to
        // support the stream ID space used by the SOC, so we refuse to load.
        //
        // Support for this feature is not a huge lift, it just requires abstracting
        // the SMR/S2CB interface just a little bit.
        //
        // See section 2.3.1 Transaction streams : StreamID size.
        let mut cr0 = if !off_at_boot { Cr0::read_from(&gr0_base) } else { Cr0::from_value(0) };
        if idr0.exids() != 0 && cr0.exidenable() == ExidEnable::Enabled {
            dprintf!(
                INFO,
                "ERROR - {} does not support extended StreamIDs (IDR0 {:#010x}, CR0 {:#010x})\n",
                self.name(),
                idr0.reg_value(),
                cr0.reg_value()
            );
            return Err(Status::NOT_SUPPORTED);
        }

        // In SMMUv2, IDR0.NUMIRPT == 1 means that we have a dedicated interrupt pin
        // for every context bank. If the value is > 1, then there are a pool of
        // interrupts which need to be shared across the various context banks, and
        // the CBAR.IRPTNDX field will need to be programmed to map specific context
        // banks to specific interrupts. Currently, we only support the dedicated
        // interrupt model, so make sure that is how this SMMU is configured.
        //
        // See section 3.6.2 Context Bank Interrupts.
        if idr0.numirpt() != 1 {
            dprintf!(
                INFO,
                "ERROR - {} SMMU does not have a dedicated interrupt per context bank. \
                 (IDR0 {:#010x})\n",
                self.name(),
                idr0.reg_value()
            );
            return Err(Status::NOT_SUPPORTED);
        }

        // Use the number of stream ID bits as reported in IDR0 to compute a mask
        // which can tell us if an encoded stream ID ((mask << 16 | id) is valid or
        // not.
        let mut valid_stream_id_mask = (1u32 << idr0.numsidb()) - 1;
        valid_stream_id_mask |= valid_stream_id_mask << 16;

        // Similar to extended StreamIDs, we do not currently support the "Extended
        // Stream Matching" extension, which increases the total number of stream
        // match registers from 128 up to as many as 1024. Adding support would
        // involve changes to the logic of finding and allocating stream match
        // contexts, as well as some additional save/restore code to support SMMU low
        // power states. See Chapter 14 : Extended Stream Matching Extension.
        let mut cr2 = if !off_at_boot { Cr2::read_from(&gr0_base) } else { Cr2::from_value(0) };
        if idr0.exsmrgs() != 0 && cr2.exsmrgenable() != 0 {
            dprintf!(
                INFO,
                "{} does not support extended stream matching (IDR0 {:#010x}, CR2 {:#010x})\n",
                self.name(),
                idr0.reg_value(),
                cr2.reg_value()
            );
            return Err(Status::NOT_SUPPORTED);
        }

        // Validate IRQ counts before mutating state or allocating IRQ/shadow storage. So far the
        // SMMU has at most been read (its ID registers, CR0 and CR2, and not even those if it has
        // no power yet): nothing has been written, no interrupt is configured, and there is no
        // lockdown or TLB invalidation, so the SMMU stays exactly as the bootloader left it, as
        // it does for every other configuration rejected above (no AArch64 4KB translation format,
        // no stream matching, and so on). In particular, stream mappings set up by the bootloader
        // are left in place, not locked down.
        if (config.irq_cnt as usize) > config.irqs.len() || config.global_irq_cnt > config.irq_cnt {
            dprintf!(
                INFO,
                "ERROR - {} invalid IRQ counts (irq_cnt={}, global_irq_cnt={})\n",
                self.name(),
                config.irq_cnt,
                config.global_irq_cnt
            );
            return Err(Status::INVALID_ARGS);
        }
        if config.irq_cnt == config.global_irq_cnt {
            dprintf!(
                INFO,
                "ERROR - {} : the boot data lists no context fault interrupt \
                 (irq_cnt={}, global_irq_cnt={}; no `interrupts` property, or no interrupt \
                 parent found); no BTI could be created\n",
                self.name(),
                config.irq_cnt,
                config.global_irq_cnt
            );
            return Err(Status::INVALID_ARGS);
        }

        // Every register access from here on goes through the register shadow: what we read is
        // what we, or the bootloader before us, last wrote, and it is kept. See `reg_shadow`.
        let shadow = RegShadow::new_boxed()?;
        // What is ours. Stream match register groups and context banks beyond the counts the boot
        // data gives us (`num_smr_override`, `num_context_banks_override`) belong to whoever
        // limited them: a hypervisor, or Secure firmware. We never read or write their registers,
        // at boot or after a power cycle (the console's register dump apart, which prints every
        // stream match register the hardware has, as it always did), and do not know what they
        // hold. See `reinit_after_power_on` for what that asks of their owner.
        shadow.set_limits(num_smrgs, total_os_cbs);
        if off_at_boot {
            shadow.set_all_live(false);
        }
        // SAFETY: `self` has not been published yet and we hold `self.lock`. Storing `shadow`
        // in `self.shadow` first ensures the `Box<RegShadow>` is never moved after deriving
        // hooked handles, no `&mut RegShadow` is ever created while handles are live, and
        // `shadow` is the last field of `SmmuV2` so it outlives all other fields.
        unsafe {
            *self.shadow.get() = Some(shadow);
            let shadow = (*self.shadow.get()).as_deref().unwrap();
            gr0_base = shadow.hooked(gr0_base, SPACE_GR0);
            gr1_base = shadow.hooked(gr1_base, SPACE_GR1);
            cb0_base = shadow.hooked(cb0_base, SPACE_CB0);
        }
        if config.global_irq_cnt == 0 {
            dprintf!(
                INFO,
                "WARNING - {} : the boot data lists no global fault interrupt; global faults \
                 will not be reported\n",
                self.name()
            );
        }
        let all_irqs = &config.irqs[..config.irq_cnt as usize];
        let global_irqs = &all_irqs[..config.global_irq_cnt as usize];
        let context_irqs = &all_irqs[config.global_irq_cnt as usize..];

        // If the number of OS-owned context banks exceeds the number of context bank interrupts we
        // were given, clamp `num_cbs` upfront before registering interrupts or adopting handoff
        // SMRGs so no adopted or allocated BTI can ever hold a context bank index `>= num_cbs()`
        // without an interrupt vector behind it. (Withheld banks in `[num_cbs, total_os_cbs)` are
        // still locked down below.)
        let num_cbs = total_os_cbs.min(context_irqs.len() as u32);

        // SAFETY: `self` has not been published yet, no interrupt handlers are registered yet, and
        // we hold `self.lock`.
        unsafe {
            let st = &mut *self.init_state.get();
            st.op_mode = op_mode;
            st.valid_stream_id_mask = valid_stream_id_mask;
            st.num_cbs = num_cbs;
            st.num_smrgs = num_smrgs;
            st.gr0_base = gr0_base;
            st.gr1_base = gr1_base;
            st.cb0_base = cb0_base;
        }

        // Set up our "available" bit masks. At this point, all usable SMRGs and CBs in the
        // system are considered to be "available", however right after this we might end up
        // reserving some of them because they were flagged as "Early init" contexts.
        guard.as_mut().available_smrgs_mut().set_lowest_n_bits(self.num_smrgs());
        guard.as_mut().available_cbs_mut().set_lowest_n_bits(self.num_cbs());

        *power_guard.as_mut().power_state_mut() =
            if off_at_boot { PowerState::Off } else { PowerState::On };
        *power_guard.as_mut().known_ids_mut() = (!off_at_boot)
            .then(|| [idr0.reg_value(), idr1.reg_value(), idr2.reg_value(), idr7.reg_value()]);
        {
            // Keep `irq_live` false while registering interrupt handlers so any line left unmasked
            // by firmware that fires before `mask_interrupt` runs is immediately masked without
            // touching SMMU MMIO or scheduling `fault_worker`. Enabled below once IRQ registration
            // finishes.
            ksync::lock!(let irq_guard = self.lock_irq_lock());
            debug_assert!(!*irq_guard.irq_live());
        }

        if off_at_boot {
            dprintf!(INFO, "{} : off at boot; it will be set up when it is powered\n", self.name());
            if config.handoff_smr_cnt != 0 {
                // No device can have been left running through an SMMU which had no power.
                dprintf!(
                    INFO,
                    "WARNING: {} is off at boot; ignoring its {} early init stream ID(s)\n",
                    self.name(),
                    config.handoff_smr_cnt
                );
            }
        }

        // Allocate storage for our global and context interrupts based on the values
        // passed to us, and make copies of the configuration.
        self.allocate_global_irqs(global_irqs)?;
        // One for each context bank we hand out, and no more. The boot data may list a line for
        // every bank the hardware has; lines for banks beyond `total_os_cbs`
        // (`num_context_banks_override`) belong with their banks, to whoever limited the count,
        // and we neither configure nor mask them, nor put a handler on them. (Because
        // `num_cbs == total_os_cbs.min(context_irqs.len())`, any line in `context_irqs` at index
        // `>= num_cbs` can only be for a bank beyond `total_os_cbs`.)
        self.allocate_context_irqs(context_irqs, num_cbs)?;

        // Register all of our interrupts, with their lines masked. If anything goes wrong after
        // this, be sure to give them all back.
        //
        // This comes before the first write to the hardware, and before its registers are
        // reserved, on purpose. Registering can fail: the boot data may describe an interrupt in
        // a way the interrupt controller does not take (`configure_failure_hint`). An SMMU we then do
        // not create must be left exactly as it was found, for whoever has to make do without
        // us; it used to be left with `SMMU_sCR0` rewritten to fault every unmatched stream and
        // nobody behind it.
        let mut cleanup_irqs = zr::defer(|| self.unregister_interrupts());
        self.register_global_irqs()?;
        // The context fault interrupt handlers defer their work to `fault_worker`.
        // SAFETY: `self` is pinned on the heap, and `unregister_interrupts` stops the worker
        // before `self` can be dropped. Only `init` and teardown start and stop it, and never
        // concurrently.
        unsafe {
            self.fault_worker.start(fault_worker_thunk, core::ptr::from_ref(self).cast());
        }
        self.register_context_irqs()?;
        {
            // All IRQ lines are now registered and masked; allow handlers to service faults once
            // lines are unmasked below (by `adopt_smrg` for adopted banks, or at the end of `init`
            // for global IRQs). Instances off at boot keep `irq_live == false` until powered on.
            ksync::lock!(let mut irq_guard = self.lock_irq_lock());
            *irq_guard.as_mut().irq_live_mut() = !off_at_boot;
        }

        // Reserve our registers so that they cannot be accessed by user mode.
        SmmuEnv::root_resource_filter_add_deny_region(
            self.phys_reg_base,
            reg_size << 1,
            ZX_RSRC_KIND_MMIO,
        );

        // Remember whether the SMMU arrived from reset with `CLIENTPD == 1` (`Disabled`). When the
        // bootloader already enabled the SMMU (`CLIENTPD == 0`), clear any stale global fault
        // syndrome/status first and write `sCR0` with `CLIENTPD = 0` (`Enabled`) so `USFCFG = 1`
        // prevents a transient bypass window as `lockdown` clears each valid `SMR`. When
        // `CLIENTPD == 1`, write `sCR0` while keeping `CLIENTPD = 1` (`Disabled`, with
        // `GFIE = GCFGFIE = 0`) until `lockdown` has initialized every `SMR`/bank and
        // `invalidate_all_tlb_entries` has cleaned the UNPREDICTABLE post-reset TLBs
        // (IHI 0062D.c section 2.5.2).
        let was_disabled_at_entry = cr0.clientpd() == ClientPd::Disabled;
        if !was_disabled_at_entry {
            Self::clear_global_fault_regs(&gr0_base);
        }
        cr0.set_vmid16en(0) // 8-bit VMIDs
            .set_smcfcfg(1) // Raise a fault when there are stream-match conflicts.
            .set_fb(0) // Disable force broadcast of TLB/cache maintenance ops.
            .set_ptm(1) // Private TLB maintenance. Don't listen to system-wide broadcasts.
            .set_vmidpne(1) // Private VMID namespaces
            .set_usfcfg(1) // Raise a fault on unidentified stream access.
            .set_gse(0) // Disable global stalling across contexts.
            .set_stalld(Stalld::Disabled) // Disable per-context stalling.
            .set_gcfgfie(0) // Disable global config fault interrupts (enabled below)
            .set_gcfgfre(1) // Abort transactions during global config faults (not RAZ/WI).
            .set_exidenable(ExidEnable::Disabled) // Do not use extended IDs (we checked this above)
            .set_gfie(0) // Disable global fault interrupts (enabled below)
            .set_gfre(1); // Abort transactions during global faults (not RAZ/WI).
        if !was_disabled_at_entry {
            // Accesses are subject to translation, access ctrl, and attr-gen.
            cr0.set_clientpd(ClientPd::Enabled);
        }
        cr0.write_to(&gr0_base);

        cr2.set_exsmrgenable(0) // Extended SMRGs are disabled.
            .set_compindexenable(0) // Disabled compressed StreamID matching (eg; use the SMRs)
            .write_to(&gr0_base);
        // On MMU-500 r2p0+ (`IDR7.MAJOR >= 2`), clear `SMMU_sACR.CACHE_LOCK` (bit 26) via RMW so
        // `ACTLR.CPRE` can be cleared on driver-managed banks while preserving firmware bypass-TLB
        // bits (bits `[10:8]`, `0x700`); see README "The register shadow" for the full rationale
        // (errata `#841119`, `#826419`, `#562869`, `#1047329`). When `off_at_boot`, `sACR` and
        // `ACTLR` are seeded from live hardware on the first `reinit_after_power_on`.
        if !off_at_boot && is_mmu500 && idr7.major() >= 2 {
            // `Acr::read_from(&gr0_base)` records the live value in `RegShadow`; only write back
            // if `CACHE_LOCK` is actually set.
            let acr = Acr::read_from(&gr0_base);
            if (acr.reg_value() & Acr::MMU500_CACHE_LOCK) != 0 {
                Acr::from_value(acr.reg_value() & !Acr::MMU500_CACHE_LOCK).write_to(&gr0_base);
            }
        }
        SmmuEnv::device_memory_barrier();

        // Go over the list of "handoff stream IDs" passed to us and adopt all of the
        // associated stream match register groups and context banks so that they are
        // not automatically locked down, or claimed by user-mode.
        //
        // The intent, stated once: **a handoff stream keeps the routing the bootloader gave
        // it for as long as the system runs.** Whatever that routing is (bypass, or fault; a
        // stream left translating through stage-1 tables of the bootloader's is not supported,
        // and `ContextBank::adopt_register_state` asserts that there is none in a stage 1
        // context bank, warning if stage 2 translation is enabled), in whatever mode this
        // SMMU operates (an "enforced" SMMU enforces nothing on a handoff stream), and with no
        // way for user mode to change it: no BTI can be created for a stream ID an adopted
        // group matches. Whoever lists a stream as handed off is vouching for its device for
        // good. (Around a power cycle it faults like every other stream, and is then put back:
        // `prepare_power_off`, `reinit_after_power_on`.)
        //
        // When `off_at_boot` or `CLIENTPD == 1` on entry (`was_disabled_at_entry`), no active
        // bootloader SMRG handoff can exist (`SMMU_SMRn.VALID` resets to an architecturally
        // UNKNOWN value; IHI 0062D.c section 9.6.22).
        if !off_at_boot && !was_disabled_at_entry {
            // The count comes from the bootloader, so it is clamped to the size of the array: only
            // stream IDs which are really in the configuration can exempt an SMRG from lockdown.
            let handoff_cnt = (config.handoff_smr_cnt as usize).min(config.handoff_smrs.len());
            let handoff_stream_ids = &config.handoff_smrs[..handoff_cnt];
            for &sid in handoff_stream_ids {
                if (sid & !valid_stream_id_mask) != 0 {
                    dprintf!(
                        INFO,
                        "WARNING: {} is ignoring invalid early init stream ID {:#010x}\n",
                        self.name(),
                        sid
                    );
                    continue;
                }

                let early_stream_ids = SmrValue::from_raw(sid, valid_stream_id_mask);
                let mut intersects_any = false;
                for i in 0..self.num_smrgs() {
                    let smr = Smr::read_at(&gr0_base, i);
                    let reg_stream_ids = SmrValue::from_smr_reg(smr, valid_stream_id_mask);
                    let matches = smr.valid() != 0 && early_stream_ids.intersects(reg_stream_ids);
                    if matches {
                        intersects_any = true;
                    }

                    // A group adopted for an earlier entry of the list stays valid in hardware, and
                    // a later entry may name the same stream IDs, or others it also matches. It is
                    // already ours; adopting it twice would claim it twice.
                    if !guard.available_smrgs().test_bit(i) {
                        continue;
                    }

                    // When attempting to decide whether or not to adopt an SMRG, we compute
                    // the intersection of the SMR mask/value with each member of the
                    // early-init vector passed to us by config. Theoretically, this lets a
                    // configuration specify multiple SIDs to adopt using only a single entry.
                    //
                    // That said, there are many possible misconfigurations for which proper
                    // behavior is not well defined. For example, if pre-existing hardware
                    // has a set of SID `[0x1, 0x3]`, and the global set of SIDs to adopt
                    // includes `[0x1, 0x4, 0x5]`, then we have encountered an SMRG where one
                    // of its SIDs is supposed to be adopted, and another is not.
                    //
                    // For now, we do our best with our intersection test. There is no
                    // particularly clear guidance on how this is formally supposed to work.
                    // Furthermore, we assume that if there is something incorrect about this
                    // approach, that it will become apparent early in platform bringup, and
                    // someone can come back here to tweak the code to handle the newly
                    // discovered quirk.
                    if matches {
                        match self.adopt_smrg(&mut guard, i, reg_stream_ids) {
                            Ok(()) => {
                                dprintf!(
                                    INFO,
                                    "{} : Locked SMRG {} (MASK {:#06x}, ID {:#06x}) which \
                                     intersects early-init stream ID (MASK {:#06x}, ID {:#06x})\n",
                                    self.name(),
                                    i,
                                    smr.mask(),
                                    smr.id(),
                                    early_stream_ids.mask(),
                                    early_stream_ids.id()
                                );
                            }
                            Err(status) => {
                                dprintf!(
                                    INFO,
                                    "{} : ERROR - Failed to lock SMRG {} (MASK {:#06x}, \
                                     ID {:#06x}) (err = {})\n",
                                    self.name(),
                                    i,
                                    smr.mask(),
                                    smr.id(),
                                    status.into_raw()
                                );
                            }
                        }
                    }
                }
                if !intersects_any {
                    dprintf!(
                        INFO,
                        "WARNING: {} early init stream ID {:#010x} matches no valid stream match \
                         register group; its device will fault\n",
                        self.name(),
                        sid
                    );
                }
            }
        } else if !off_at_boot && was_disabled_at_entry && config.handoff_smr_cnt != 0 {
            dprintf!(
                INFO,
                "WARNING: {} arrived disabled (CLIENTPD == 1); ignoring its {} early init stream \
                 ID(s)\n",
                self.name(),
                config.handoff_smr_cnt
            );
        }

        // Now, lock-down any contexts which were not adopted (including any banks in
        // `[self.num_cbs(), total_os_cbs)` that were withheld above for lacking an interrupt).
        self.lockdown(&guard, total_os_cbs, !off_at_boot && !was_disabled_at_entry);

        // Now that everything has been either locked down or adopted, globally
        // invalidate all of the non-secure, non-hypervisor TLB entries, providing us
        // a well defined starting state for the TLB cache.
        self.invalidate_all_tlb_entries();

        if was_disabled_at_entry {
            // Clear any UNKNOWN post-reset global fault syndrome/status before enabling client
            // translation now that all SMRGs, context banks, and TLBs are clean.
            Self::clear_global_fault_regs(&gr0_base);
            cr0.set_clientpd(ClientPd::Enabled).write_to(&gr0_base);
            SmmuEnv::device_memory_barrier();
        }

        // Finally, enable global interrupts. Log and continue if unmasking an individual global
        // interrupt line fails so `init` cannot fail after adopting handoff BTIs.
        {
            ksync::lock!(let irq_guard = self.lock_irq_lock());
            for vec in irq_guard.global_irqs().iter() {
                // The lines of an instance without power stay masked until it has some.
                if vec.registered
                    && !off_at_boot
                    && let Err(status) = SmmuEnv::unmask_interrupt(vec.irq_def.num)
                {
                    dprintf!(
                        INFO,
                        "{} : WARNING - Failed to unmask global IRQ {:#04x} (err {})\n",
                        self.name(),
                        vec.irq_def.num,
                        status.into_raw()
                    );
                }
            }

            // Enable global fault interrupts while holding `irq_lock`, if any global fault IRQ
            // handler was registered.
            if !irq_guard.global_irqs().is_empty() {
                cr0.set_gcfgfie(1).set_gfie(1).write_to(&gr0_base);
                SmmuEnv::device_memory_barrier();
            }
        }

        // Success. Cancel any cleanup operations and we are done.
        cleanup_irqs.cancel();
        Ok(())
    }

    fn allocate_global_irqs(&self, src: &[DcfgArmSmmuIrq]) -> Result<(), Status> {
        if src.is_empty() {
            return Ok(());
        }
        let num_vectors = src.len();
        let mut arr =
            Box::<[GlobalIrqVector]>::try_new_default_slice(num_vectors).map_err(|_| {
                dprintf!(
                    INFO,
                    "{} : Failed to allocate storage for {} Global IRQs\n",
                    self.name(),
                    num_vectors
                );
                Status::NO_MEMORY
            })?;

        let mut cookies = Box::<[IrqCookie]>::try_new_default_slice(num_vectors).map_err(|_| {
            dprintf!(
                INFO,
                "{} : Failed to allocate storage for {} Global IRQs\n",
                self.name(),
                num_vectors
            );
            Status::NO_MEMORY
        })?;

        for (i, item) in src.iter().enumerate() {
            arr[i] = GlobalIrqVector {
                irq_def: IrqDef::from_zbi(*item),
                registered: false,
                masked_by_fault: false,
            };
            cookies[i] = IrqCookie { smmu: self as *const SmmuV2, ndx: i as u32 };
        }

        // SAFETY: `self` has not been published yet, we hold `self.lock`, and no interrupt
        // handler has been registered, so nothing else can be reading the cookies.
        unsafe {
            *self.global_irq_cookies.get() = cookies;
        }

        ksync::lock!(let mut irq_guard = self.lock_irq_lock());
        *irq_guard.as_mut().global_irqs_mut() = arr;
        Ok(())
    }

    fn allocate_context_irqs(&self, src: &[DcfgArmSmmuIrq], num_cbs: u32) -> Result<(), Status> {
        if src.is_empty() {
            debug_assert_eq!(num_cbs, 0);
            return Ok(());
        }
        debug_assert!(num_cbs as usize <= src.len());
        let num_vectors = num_cbs as usize;
        let mut arr =
            Box::<[ContextIrqVector]>::try_new_default_slice(num_vectors).map_err(|_| {
                dprintf!(
                    INFO,
                    "{} : Failed to allocate storage for {} Context IRQs\n",
                    self.name(),
                    num_vectors
                );
                Status::NO_MEMORY
            })?;

        let mut cookies = Box::<[IrqCookie]>::try_new_default_slice(num_vectors).map_err(|_| {
            dprintf!(
                INFO,
                "{} : Failed to allocate storage for {} Context IRQs\n",
                self.name(),
                num_vectors
            );
            Status::NO_MEMORY
        })?;

        for (i, item) in src.iter().take(num_vectors).enumerate() {
            arr[i] = ContextIrqVector {
                irq_def: IrqDef::from_zbi(*item),
                enabled: false,
                registered: false,
                in_flight: false,
                in_flight_waiter: false,
                pending: false,
                consecutive_no_fault: 0,
                bti: None,
            };
            cookies[i] = IrqCookie { smmu: self as *const SmmuV2, ndx: i as u32 };
        }

        // SAFETY: `self` has not been published yet, we hold `self.lock`, and no interrupt
        // handler has been registered, so nothing else can be reading the cookies.
        unsafe {
            *self.context_irq_cookies.get() = cookies;
        }

        ksync::lock!(let mut irq_guard = self.lock_irq_lock());
        *irq_guard.as_mut().context_irqs_mut() = arr;
        debug_assert_eq!(irq_guard.context_irqs().len(), self.num_cbs() as usize);
        Ok(())
    }

    fn register_irqs<V: IrqVectorEntry>(&self) -> Result<(), Status> {
        let cookies = V::cookies(self);
        ksync::lock!(let mut irq_guard = self.lock_irq_lock());
        let len = V::slice(&irq_guard).len();
        // SAFETY: `cookies` was sized to `len` in `allocate_*_irqs`, `self` has not been published
        // yet, and no interrupt handler for `V` has been registered yet, so we have exclusive
        // access to `*cookies.get()` before entering the registration loop. Extracting `base_ptr`
        // via `as_mut_ptr()` once upfront preserves mutable provenance without creating any
        // reference once handlers begin registering.
        let base_ptr = unsafe { (&mut *cookies.get()).as_mut_ptr() };

        for i in 0..len {
            // Validate the IRQ definition, establish ownership with `register_int_handler`
            // (`irq_lock` dropped) before mutating interrupt state, then mask and configure the
            // interrupt with `irq_lock` held (interrupts off). Registering first ensures an
            // `ALREADY_BOUND` collision leaves an existing owner's mask and trigger/polarity
            // configuration untouched.
            let def = V::slice(&irq_guard)[i].irq_def();
            // SAFETY: `i < len` matches the `cookies` allocation length from `allocate_*_irqs`.
            let v_ptr = unsafe { base_ptr.add(i).cast::<c_void>() };

            if !def.valid() {
                dprintf!(
                    INFO,
                    "{} : Invalid IRQ flags ({:#04x}) for {} IRQ num {:#04x}\n",
                    self.name(),
                    def.flags.bits(),
                    V::KIND,
                    def.num
                );
                return Err(Status::INVALID_ARGS);
            }

            // `irq_lock` is dropped before registering our interrupt handler.
            //
            // The interrupt drivers have a central lock (call it `A`) which is held during calls
            // to register/unregister, and also during dispatch before calling the registered
            // callback, which acquires `irq_lock` (after `A`). Registering with `irq_lock` held
            // would acquire them in the opposite order and risk an AB-BA deadlock if the line was
            // left unmasked before we mask it below.
            //
            // SAFETY: `v_ptr` points to `cookies[i]`, which remains valid until
            // `unregister_interrupts` completes.
            if let Err(status) = irq_guard.as_mut().call_unlocked(|| unsafe {
                SmmuEnv::register_int_handler(def.num, v_ptr, V::THUNK)
            }) {
                let hint = if status == Status::ALREADY_BOUND {
                    " The boot data names the same interrupt line more than once (or another \
                     driver holds it); this driver needs a line of its own for each interrupt."
                } else {
                    ""
                };
                dprintf!(
                    INFO,
                    "{} : Failed to register {} IRQ num {:#04x} (flags {:#04x}, err {}).{}\n",
                    self.name(),
                    V::KIND,
                    def.num,
                    def.flags.bits(),
                    status.into_raw(),
                    hint
                );
                return Err(status);
            }

            // Mark registered immediately so `unregister_interrupts` cleans up this handler if
            // `mask_interrupt` or `configure_interrupt` fails below.
            V::slice_mut(irq_guard.as_mut())[i].set_registered(true);

            if let Err(status) = SmmuEnv::mask_interrupt(def.num) {
                dprintf!(
                    INFO,
                    "{} : Failed to mask {} IRQ num {:#04x} (flags {:#04x}, err {}).\n",
                    self.name(),
                    V::KIND,
                    def.num,
                    def.flags.bits(),
                    status.into_raw()
                );
                return Err(status);
            }

            if let Err(status) =
                SmmuEnv::configure_interrupt(def.num, def.trigger_mode(), def.polarity())
            {
                dprintf!(
                    INFO,
                    "{} : Failed to configure {} IRQ num {:#04x} (flags {:#04x}, err {}). {}\n",
                    self.name(),
                    V::KIND,
                    def.num,
                    def.flags.bits(),
                    status.into_raw(),
                    configure_failure_hint(status)
                );
                return Err(status);
            }
        }

        Ok(())
    }

    fn register_global_irqs(&self) -> Result<(), Status> {
        self.register_irqs::<GlobalIrqVector>()
    }

    fn register_context_irqs(&self) -> Result<(), Status> {
        self.register_irqs::<ContextIrqVector>()
    }

    fn deactivate_irqs<V: IrqVectorEntry>(&self, irq_guard: &mut Pin<&mut SmmuV2IrqLockGuard<'_>>) {
        let len = V::slice(irq_guard).len();
        for i in 0..len {
            let maybe_def = {
                let v = &V::slice(irq_guard)[i];
                v.registered().then(|| v.irq_def())
            };
            if let Some(def) = maybe_def {
                if let Err(err) =
                    irq_guard.as_mut().call_unlocked(|| SmmuEnv::unregister_int_handler(def.num))
                {
                    panic!(
                        "{} : Failed to unregister {} IRQ num {:#04x} (flags {:#04x}, err {}) \
                         during shutdown.",
                        self.name(),
                        V::KIND,
                        def.num,
                        def.flags.bits(),
                        err.into_raw()
                    );
                }
                V::slice_mut(irq_guard.as_mut())[i].set_registered(false);
            }
        }
    }

    fn unregister_interrupts(&self) {
        // The fault worker goes first: it works on what the interrupts below report. It takes
        // `irq_lock` and a BTI's lock, never `lock`, which our caller may hold.
        self.fault_worker.stop();

        // Unregister our interrupts with `irq_lock` dropped around each `unregister_int_handler`
        // call. Why do we do this and why is this safe?
        //
        // When interrupts are dispatched, there is currently a global lock (the `pdev_lock`)
        // which is held for the duration of the dispatch of any non-permanent interrupt handler.
        // This lock is also held during registration/unregistration of an interrupt.
        //
        // Holding the lock in these two places provides a guarantee that after calling
        // `unregister_int_handler(num)`, we can be certain that we are not racing with any
        // interrupts in flight, and it is now safe to destroy any resources that an IRQ handler
        // might be targeting.
        //
        // But, it also implies that we have lock ordering rules to follow. We hold `irq_lock`
        // both while we dispatch interrupts, as well as when we modify our internal interrupt
        // state (registering/un-registering interrupts). The IRQ handler is going to obtain the
        // `pdev_lock`, and then attempt to hold our `irq_lock`. If we hold `irq_lock` while
        // walking our table, and then call `unregister_int_handler` with the lock held, it will
        // attempt to hold `pdev_lock` and we will have set up the potential for deadlock.
        //
        // So, we drop `irq_lock` while we unregister. Why is this ok? We hold `irq_lock` only:
        // 1) During interrupt dispatch and in `fault_worker` (stopped above), where we do not
        //    mutate our interrupt tables.
        // 2) When associating or disassociating a context interrupt and an `SmmuV2Bti`, where we
        //    also hold the top-level `lock` mutex.
        // 3) When re-enabling a context bank interrupt (`reenable_context_bank_irq_locked`),
        //    where we hold `bti.lock` -> `irq_lock` (with or without `lock`), and return early
        //    whenever `vec.bti` is `None`.
        //
        // Dropping `irq_lock` around `unregister_int_handler` synchronizes with any in-flight
        // interrupt dispatch before we re-lock and mutate the table. And `unregister_interrupts`
        // runs either before the `SmmuV2` is published (`init` error cleanup, when no BTI has been
        // handed out) or during teardown under `lock` after every BTI has already been shut down
        // (so every `vec.bti` is `None` and re-enable returns early).
        //
        // TODO(johngro): consider modeling this more formally using a token and a two-lock
        // AssertHeld pattern. Gaining exclusive access to the token requires holding both `lock`
        // and `irq_lock`, while gaining shared access requires holding only one of the two.
        ksync::lock!(let mut irq_guard = self.lock_irq_lock());
        self.deactivate_irqs::<GlobalIrqVector>(&mut irq_guard);
        self.deactivate_irqs::<ContextIrqVector>(&mut irq_guard);
    }

    fn handle_global_irq(&self, ndx: u32) {
        // The register accesses are made with `irq_lock` held, having found `irq_live` set
        // under it: a power transition takes this lock to stop us, so the hardware cannot be
        // on its way out from under them. The logging comes after the lock is released.
        let gr0_base = self.gr0_base();
        let Some((gfsr, gfar, gfsynr0, gfsynr1)) = ({
            ksync::lock!(let mut irq_guard = self.lock_irq_lock());
            debug_assert!((ndx as usize) < irq_guard.global_irqs().len());
            let live = *irq_guard.irq_live();
            let vec = &mut irq_guard.as_mut().global_irqs_mut()[ndx as usize];
            // Mask the top level interrupt to prevent an unknown device from spamming
            // the global IRQ handler with interrupts.
            //
            // **Nothing unmasks it again, and that is intentional for now.** So after the first
            // global interrupt on this line (even one with nothing in GFSR), nothing more from it
            // is seen. A global fault is not something a working system produces in the course of
            // business (an unidentified stream, a stream match conflict, an access to a context
            // bank which is not there), and the device which caused one will usually cause it
            // again at once: a line which was unmasked after each would have the handler run, and
            // log, for as long as that device kept going. With no way yet to tell user mode about
            // a global fault, or to stop the device, the first report is the useful one.
            //
            // One consequence, also by design for now: **any driver can use the one report
            // up.** A driver which closes its BTI while its device is still running leaves that
            // device's stream matching nothing, its next transaction is an unidentified stream
            // fault, and that is the report. So a global fault which is not in the log after
            // the first one says nothing: not that the SMMU saw no other, and not that every
            // other stream is behaving.
            //
            // TODO(johngro): Figure out a better approach to this if a first fault ever hides
            // later ones that need to be seen:
            //
            // 1) For unowned/faulting devices, consider force-stalling the device, counting
            //    instead of logging, or disabling global _fault_ interrupts (but not global
            //    config error interrupts) and re-enabling them later via a timer or DPC.
            // 2) If we receive a global config interrupt, consider panicking. There is
            //    no good reason we should ever have a bad configuration, and we should
            //    consider this to be a bug.
            let _ = SmmuEnv::mask_interrupt(vec.irq_def.num);
            if !live {
                // The hardware is not in use, so this is no fault of ours and there is no
                // status to read. Our lines are masked for as long, and this one is again now,
                // whoever unmasked it: `reinit_after_power_on` unmasks it when there is
                // something behind it.
                return;
            }
            vec.masked_by_fault = true;

            // Start by reading the global fault status register to see what caused the
            // interrupt. A value of zero means that nothing is recorded; leave `masked_by_fault`
            // set so a stuck global line cannot storm, and log once outside `irq_lock`.
            let gfsr = Gfsr::read_from(&gr0_base);
            if gfsr.reg_value() == 0 {
                None
            } else {
                let gfar = Gfar::read_from(&gr0_base);
                let gfsynr0 = Gfsynr0::read_from(&gr0_base);
                let gfsynr1 = Gfsynr1::read_from(&gr0_base);

                // Zero all of the fault-detail registers, then ack the fault(s) in the status
                // register (GFSR) by writing back the defined W1C bits we read at the start of
                // processing (`Gfsr::CLEAR_ALL` leaves reserved UNK/SBZP bits zero; section
                // 9.6.15).
                Gfar::from_value(0).write_to(&gr0_base);
                Gfsynr0::from_value(0).write_to(&gr0_base);
                Gfsynr1::from_value(0).write_to(&gr0_base);
                Gfsr::from_value(gfsr.reg_value() & Gfsr::CLEAR_ALL).write_to(&gr0_base);
                Some((gfsr, gfar, gfsynr0, gfsynr1))
            }
        }) else {
            if !self.global_irq_without_fault_logged.swap(true, Ordering::Relaxed) {
                dprintf!(
                    INFO,
                    "{} : global IRQ (index {}) with no fault recorded in GFSR; leaving line \
                     masked. (Logged once.)\n",
                    self.name(),
                    ndx
                );
            }
            return;
        };

        // If the MULTI bit is set, it means that there was at least one more fault
        // which occurred before we were able to service the first fault. When this
        // happens, the MULTI bit is set, but no other details of the fault are
        // recorded in order to preserve the values in the fault registers which
        // describe the first fault.
        if gfsr.multi() != 0 {
            dprintf!(
                INFO,
                "{} : FAULT - At least one global fault occurred while an existing fault was \
                 pending.  Details of subsequent faults have been lost.\n",
                self.name()
            );
        }

        const FAULT_NAMES: [&str; 9] = [
            "Invalid context",                  // bit 0, ICF
            "Unidentified stream",              // bit 1, USF
            "Stream match conflict",            // bit 2, SMCF
            "Unimplemented context bank",       // bit 3, UCBF
            "Unimplemented context interrupt",  // bit 4, UCIF
            "Configuration access",             // bit 5, CAF
            "External",                         // bit 6, EF
            "Permission",                       // bit 7, PF
            "Unsupported upstream transaction", // bit 8, UUT
        ];

        let fault_ndx = gfsr.reg_value().trailing_zeros() as usize;
        let fault_name = FAULT_NAMES.get(fault_ndx).copied().unwrap_or("Unknown");
        dprintf!(
            INFO,
            "{}: A global \"{}\" fault has occurred. (GFSR = {:#010x})\n",
            self.name(),
            fault_name,
            gfsr.reg_value()
        );
        dprintf!(INFO, "{}: Fault Address : {:#018x}\n", self.name(), gfar.faddr());
        dprintf!(INFO, "{}: Stream ID     : {:#06x}\n", self.name(), gfsynr1.stream_id());
        dprintf!(
            INFO,
            "{}: {}{} {} {} {}fault (GFSYNR0 = {:#010x})\n",
            self.name(),
            if gfsynr0.nested() != 0 { "Nested, " } else { "" },
            if gfsynr0.pnu() != 0 { "Privileged" } else { "Non-Privileged" },
            if gfsynr0.ind() != 0 { "instruction" } else { "data" },
            if gfsynr0.wnr() != 0 { "write" } else { "read" },
            if gfsynr0.ats() != 0 { "address translation " } else { "" },
            gfsynr0.reg_value()
        );
    }

    /// Handles a hard context fault interrupt for context bank `cb_ndx`.
    ///
    /// Masks the interrupt line (which stays asserted until the fault is acknowledged in the
    /// context bank), marks the bank pending under `irq_lock`, and schedules `fault_worker` so
    /// register reconfiguration, TLB invalidation waits, and fault reporting run in thread context.
    fn handle_context_irq(&self, cb_ndx: u32) {
        debug_assert!(cb_ndx < self.num_cbs());
        {
            ksync::lock!(let mut irq_guard = self.lock_irq_lock());
            debug_assert!((cb_ndx as usize) < irq_guard.context_irqs().len());
            let live = *irq_guard.irq_live();
            let vec = &mut irq_guard.as_mut().context_irqs_mut()[cb_ndx as usize];
            let _ = SmmuEnv::mask_interrupt(vec.irq_def.num);
            if !live {
                // As for the global fault interrupt: not a fault, and masked again. The line
                // is unmasked by `reinit_after_power_on` if it is wanted (`vec.enabled`, which
                // this leaves alone).
                return;
            }
            vec.pending = true;
            if vec.bti.is_some() {
                // From here until the worker is done with it, a BTI being shut down waits
                // (`shutdown_context_bank_irq`).
                vec.in_flight = true;
                vec.enabled = false;
            }
        }
        self.fault_worker.schedule();
    }

    /// Processes pending context-bank fault interrupts in thread context under `fault_lock`.
    ///
    /// When `max_deliveries` is `Some(cap)` (a DPC turn), processes at most `cap` banks starting
    /// from `fault_scan_cursor` so a single DPC turn stays bounded and high-index banks cannot be
    /// starved by repeated bursts on low-index banks, returning `true` if any bank remains pending
    /// afterwards so `fault_worker_thunk` reschedules `fault_worker`. When `max_deliveries` is
    /// `None` (`drain_context_faults` during `prepare_power_off`), `prepare_power_off` has already
    /// masked all IRQ lines and cleared `irq_live` under `irq_lock`, so no new vector can become
    /// pending and every pending vector is drained in a single deterministic pass without
    /// unmasking any line.
    fn process_context_faults_bounded(&self, max_deliveries: Option<usize>) -> bool {
        ksync::lock!(let mut fault_guard = self.lock_fault_lock());
        let for_power_off = max_deliveries.is_none();
        let start_cursor = if for_power_off { 0 } else { *fault_guard.fault_scan_cursor() };
        let mut scanned = 0usize;
        let mut deliveries = 0usize;
        let mut prev_idx: Option<usize> = None;

        loop {
            // Merge finalizing `prev_idx` (`in_flight` / `in_flight_waiter`) and popping the next
            // pending bank into one `irq_lock` critical section (`K + 1` acquisitions for `K`
            // delivered faults rather than `2K + 1`).
            let (found, more_pending, new_cursor, wake_waiter) = {
                ksync::lock!(let mut irq_guard = self.lock_irq_lock());
                let mut wake = false;
                if let Some(pidx) = prev_idx.take() {
                    let pvec = &mut irq_guard.as_mut().context_irqs_mut()[pidx];
                    // `in_flight` covers every interrupt taken for this bank and not yet dealt
                    // with; clear it only when another has not become pending meanwhile.
                    if !pvec.pending {
                        pvec.in_flight = false;
                        if pvec.in_flight_waiter {
                            pvec.in_flight_waiter = false;
                            wake = true;
                        }
                    }
                }

                let len = irq_guard.context_irqs().len();
                let base = if start_cursor < len { start_cursor } else { 0 };
                let cap_reached = max_deliveries.is_some_and(|cap| deliveries >= cap);
                let mut next_found = None;
                let scan_from = scanned;
                if len > 0 && !cap_reached && scan_from < len {
                    for off in scan_from..len {
                        let idx = (base + off) % len;
                        if irq_guard.context_irqs()[idx].pending {
                            scanned = off + 1;
                            let vec = &mut irq_guard.as_mut().context_irqs_mut()[idx];
                            vec.pending = false;
                            next_found = Some((idx, vec.irq_def.num, vec.bti.clone()));
                            break;
                        }
                    }
                    if next_found.is_none() {
                        scanned = len;
                    }
                }

                let (any_pending, cursor) = if next_found.is_none() {
                    let pending = irq_guard.context_irqs().iter().any(|vec| vec.pending);
                    let next_cursor =
                        if cap_reached && len > 0 { (base + scanned) % len } else { 0 };
                    (pending, next_cursor)
                } else {
                    (false, 0)
                };
                (next_found, any_pending, cursor, wake)
            };

            if wake_waiter {
                self.in_flight_event.signal();
            }
            SmmuEnv::test_point("v2.fault_worker.next");

            let Some((idx, irq_num, target)) = found else {
                *fault_guard.as_mut().fault_scan_cursor_mut() = new_cursor;
                return more_pending;
            };

            deliveries += 1;
            let cb_ndx = idx as u32;

            if let Some(bti) = target {
                self.deliver_context_fault(cb_ndx, &bti, for_power_off);
                // Give up our reference while `in_flight` is still set (until the next loop turn's
                // `irq_lock` acquisition). A BTI being shut down waits for `in_flight` to clear,
                // holding references of its own until it has, so this cannot be the last one.
                drop(bti);
            } else {
                // A context fault interrupt for a bank which no BTI holds. The bank is not
                // touched. A bank without a BTI is locked down, or is being locked down or set
                // up at this moment by whoever is giving it up or taking it, under locks this
                // thread does not hold; either way its fault interrupt enable is off and its
                // fault status is cleared by them (`ContextBank::disable_regs`). The interrupt
                // itself is one which was taken just as its BTI was detached, or is spurious.
                // Its line stays masked until a BTI is given the bank.
                dprintf!(
                    INFO,
                    "{} : received context IRQ ({:#04x}) for context bank {}, which no BTI holds; \
                     ignored.\n",
                    self.name(),
                    irq_num,
                    cb_ndx
                );
            }

            // The delivery is done. `in_flight` says "an interrupt of this bank has been taken
            // and not yet dealt with", which a BTI being shut down waits out. It is one flag
            // for however many interrupts that is, so it is only cleared on the next iteration's
            // `irq_lock` critical section when none is waiting: another may have been taken while
            // this one was being dealt with (the line can be re-enabled meanwhile, by a quarantine
            // being released), and that one is still to come round this loop (or the next
            // scheduled pass).
            SmmuEnv::test_point("v2.fault_worker.delivered");
            prev_idx = Some(idx);
        }
    }

    /// Clears global fault syndrome (`SMMU_sGFAR`, `SMMU_sGFSYNR0`, `SMMU_sGFSYNR1`) and W1C
    /// status (`SMMU_sGFSR`) registers in `gr0_base` (IHI 0062D.c Table 9-2 and section 9.6.15).
    fn clear_global_fault_regs(gr0_base: &SmmuMmio) {
        Gfar::from_value(0).write_to(gr0_base);
        Gfsynr0::from_value(0).write_to(gr0_base);
        Gfsynr1::from_value(0).write_to(gr0_base);
        Gfsr::from_value(Gfsr::CLEAR_ALL).write_to(gr0_base);
    }

    fn driver_oops_banner(&self) -> &'static str {
        #[cfg(ktest)]
        if self.init_state().unit_test_regs.is_some() {
            return DRIVER_TEST_OOPS_BANNER;
        }
        DRIVER_OOPS_BANNER
    }

    /// Drains pending context-bank fault interrupts in a single pass under `fault_lock` before
    /// power-off, without unmasking lines that `prepare_power_off` is about to mask.
    fn drain_context_faults(&self) {
        let _ = self.process_context_faults_bounded(None);
    }

    /// Delivers a context fault interrupt of bank `cb_ndx` to `bti`, releasing `bti.lock` before
    /// formatting and printing the fault report under `FaultBufferLock` and emitting the BTI
    /// fault-mode log lines.
    fn deliver_context_fault(&self, cb_ndx: u32, bti: &RefPtr<SmmuV2Bti>, for_power_off: bool) {
        let (bti_name, fault, mode_log) = {
            ksync::lock!(let mut bti_guard = bti.lock_lock());
            // The bank's registers belong to `bti` only while it still owns `cb_ndx`. If `bti` has
            // been shut down since the interrupt fired, the bank is back in the pool (or reassigned)
            // and must not be touched here.
            if SmmuV2Bti::cb_ndx_locked(&bti_guard) != cb_ndx {
                return;
            }

            // Is there a fault? An interrupt with nothing recorded in `FSR` (excluding `FORMAT`) is
            // spurious, or one whose fault has already been dealt with since it was taken (by
            // quarantine release, or by `prepare_power_off` via `SmmuV2Bti::power_stop_bank`, after
            // which this read is answered with zero): leave `bti` in its current mode and re-arm
            // the interrupt line if appropriate.
            let mut fsr_check = Fsr::read_from(&self.get_cb_base(cb_ndx));
            fsr_check.set_format(0);
            if fsr_check.reg_value() == 0 {
                // Log once per SMMU only while the bank is live in hardware (`prepare_power_off`
                // reading zero from a stopped bank is expected).
                if self.shadow().is_none_or(|shadow| shadow.bank_live(cb_ndx))
                    && !self.context_irq_without_fault_logged.swap(true, Ordering::Relaxed)
                {
                    dprintf!(
                        INFO,
                        "{} : context IRQ for context bank {} with no fault recorded; ignored. \
                         (Logged once.)\n",
                        self.name(),
                        cb_ndx
                    );
                }
                // Whatever the bank records from here on is kept: if the device faulted after our
                // `FSR` read above, unmasking the line (when `irq_live` is set and not draining for
                // power-off) delivers that fault immediately.
                self.reenable_context_bank_irq_locked(
                    bti,
                    &bti_guard,
                    if for_power_off {
                        ReenableReason::NoFaultRecordedDuringDrain
                    } else {
                        ReenableReason::NoFaultRecorded
                    },
                );
                return;
            }

            // Take the fault syndrome and immediately place `bti` into `Fault` mode under
            // `bti.lock` so rogue DMA is stopped before spending time formatting/printing the
            // diagnostic report, then drop `bti.lock` before acquiring `FaultBufferLock` or
            // emitting console output.
            {
                ksync::lock!(let mut irq_guard = self.lock_irq_lock());
                irq_guard.as_mut().context_irqs_mut()[cb_ndx as usize].consecutive_no_fault = 0;
            }
            let bti_name = *bti_guard.name();
            let fault = self.take_context_fault(cb_ndx);
            let mode_log = bti.enter_fault_mode_locked(&mut bti_guard);
            (bti_name, fault, mode_log)
        };

        self.report_context_fault(cb_ndx, &fault, Some(SmmuV2Bti::name_display(&bti_name)));
        if let Some(ref log) = mode_log {
            SmmuV2Bti::log_fault_mode(self.name(), log);
        }
    }

    /// Reads context bank `cb_ndx`'s fault status and syndrome, disables its fault interrupt at
    /// the bank, and acknowledges the fault under the owning BTI's `lock`.
    pub(super) fn take_context_fault(&self, cb_ndx: u32) -> ContextFault {
        // Unconditionally disable the context bank interrupt at the context bank level.
        let cb_base = self.get_cb_base(cb_ndx);
        let gr1_base = self.gr1_base();
        Sctlr::read_from(&cb_base).set_cfie(0).write_to(&cb_base);

        let fault = ContextFault {
            fsr: Fsr::read_from(&cb_base),
            far: Far::read_from(&cb_base),
            fsynr0: Fsynr0::read_from(&cb_base),
            cbfrsynra: Cbfrsynra::read_at(&gr1_base, cb_ndx),
        };

        // Clear any of the fault bookkeeping so we are ready to receive a new context
        // fault when we are able to.
        //
        // Then ack the fault(s) in the status register (FSR) by writing back the defined
        // W1C fault bits we read at the start of processing (`Fsr::CLEAR_ALL` leaves
        // read-only `SS`/`Format` and reserved UNK/SBZP bits zero; section 16.5.9).
        Cbfrsynra::from_value(0).write_at(&gr1_base, cb_ndx);
        Far::from_value(0).write_to(&cb_base);
        Fsynr0::from_value(0).write_to(&cb_base);
        Fsr::from_value(fault.fsr.reg_value() & Fsr::CLEAR_ALL).write_to(&cb_base);
        fault
    }

    /// Formats and logs the relevant details of a context fault. Touches no hardware register.
    pub(super) fn report_context_fault(
        &self,
        cb_ndx: u32,
        fault: &ContextFault,
        bti_name: Option<EscapedName<'_>>,
    ) {
        let ContextFault { fsr, far, fsynr0, cbfrsynra } = fault;

        const FAULT_NAMES: [&str; 9] = [
            "Unknown (reserved)",               // bit 0, Reserved
            "Translation",                      // bit 1, TF
            "Access flag",                      // bit 2, AFF
            "Permission",                       // bit 3, PF
            "External",                         // bit 4, EF
            "TLB match conflict",               // bit 5, TLBMCF
            "TLB lock",                         // bit 6, TLBLKF
            "Address size",                     // bit 7, ASF
            "Unsupported upstream transaction", // bit 8, UUT
        ];
        let mut fsr_fault_bits = *fsr;
        fsr_fault_bits.set_format(0);
        let fault_ndx = fsr_fault_bits.reg_value().trailing_zeros() as usize;
        let fault_name = FAULT_NAMES.get(fault_ndx).copied().unwrap_or("Unknown");

        {
            // Render our report into the global fault buffer while holding the global fault buffer
            // lock, then emit it with a single console write so that the lines of one report
            // cannot be interleaved with other output. Sharing a global fault buffer allows us to
            // render the string without needing a large stack allocation.
            //
            // It is assumed that systems will not be taking large numbers of concurrent SMMU
            // faults, meaning that this lock should never be anything resembling a significant
            // choke point.
            ksync::lock!(let mut fault_guard = FaultBufferLock::lock());
            let mut f =
                FaultReportWriter::new(FAULT_BUFFER.get_mut(fault_guard.as_mut().token_mut()));

            let yes_no = |flag: u32| if flag != 0 { "yes" } else { "no" };
            let _ = writeln!(
                f,
                "{}{} \"{}\" fault has occurred in context bank {}{}. (FSR = {:#010x})",
                self.driver_oops_banner(),
                if fsr.multi() != 0 { "More than one" } else { "A" },
                fault_name,
                cb_ndx,
                if fsr.ss() != 0 { ", and the context is now stalled" } else { "" },
                fsr.reg_value()
            );
            let _ = writeln!(f, "SMMU              : {}", self.name());
            let _ = writeln!(
                f,
                "BTI Name          : {}",
                bti_name.unwrap_or_else(|| EscapedName::new(b"<unknown>"))
            );
            let _ = writeln!(f, "Stream ID         : {:#x}", cbfrsynra.stream_id());
            let _ = writeln!(f, "Fault Address     : {:#018x}", far.faddr());
            let _ = writeln!(f, "Stalled           : {}", yes_no(fsr.ss()));
            let _ = writeln!(f, "Permission Fault  : {}", yes_no(fsr.pf()));
            let _ = writeln!(f, "Access Fault      : {}", yes_no(fsr.aff()));
            let _ = writeln!(f, "Translation Fault : {}", yes_no(fsr.tf()));
            const OTHER_FAULT_MASK: u32 = 0x1f0;
            if (fsr.reg_value() & OTHER_FAULT_MASK) != 0 {
                let _ = writeln!(f, "Other faults present (FSR = {:#010x})", fsr.reg_value());
            }

            if fsr.pf() != 0 || fsr.aff() != 0 || fsr.tf() != 0 {
                let _ = writeln!(
                    f,
                    "{}{} {} {} fault{} at page table level {} (FSYNR0 = {:#010x})",
                    if fsynr0.afr() != 0 { "Asynchronous, " } else { "" },
                    if fsynr0.pnu() != 0 { "Privileged" } else { "Non-Privileged" },
                    if fsynr0.ind() != 0 { "instruction" } else { "data" },
                    if fsynr0.wnr() != 0 { "write" } else { "read" },
                    if fsynr0.ptwf() != 0 { ", during a page-table walk," } else { "" },
                    fsynr0.plvl(),
                    fsynr0.reg_value()
                );
            }

            SmmuEnv::print_driver_oops_report(f.as_str());
        }
    }

    /// Power transition, for `SmmuV2Bti::power_stop_bank`, which holds the BTI's lock: if
    /// context bank `cb_ndx` has recorded a fault, captures and acknowledges it without logging
    /// (so the caller can defer `report_context_fault` until after `bti.lock` drops) and returns
    /// `Some(fault)`.
    pub(super) fn power_take_context_fault(&self, cb_ndx: u32) -> Option<ContextFault> {
        let mut fsr_check = Fsr::read_from(&self.get_cb_base(cb_ndx));
        fsr_check.set_format(0);
        if fsr_check.reg_value() == 0 {
            return None;
        }
        {
            ksync::lock!(let mut irq_guard = self.lock_irq_lock());
            if let Some(vec) = irq_guard.as_mut().context_irqs_mut().get_mut(cb_ndx as usize) {
                vec.enabled = false;
                vec.consecutive_no_fault = 0;
            }
        }
        Some(self.take_context_fault(cb_ndx))
    }

    pub(super) fn lockdown(
        &self,
        guard: &SmmuV2LockGuard<'_>,
        total_os_cbs: u32,
        read_previous: bool,
    ) {
        let gr0_base = self.gr0_base();
        let gr1_base = self.gr1_base();
        let params = self.controller_params(guard);

        // Go over all of the stream match register groups and make sure that they are
        // all disabled. When `read_previous` is true (`CLIENTPD == 0` at entry), print
        // details about any previously enabled SMRs before disabling them; when the
        // SMMU arrived disabled from reset (`CLIENTPD == 1`), `SMMU_SMRn.VALID` is
        // architecturally UNKNOWN, so skip reading/logging prior SMR state.
        for i in 0..self.num_smrgs() {
            // Skip any SMRGs which were adopted during early-init.
            if !guard.available_smrgs().test_bit(i) {
                dprintf!(INFO, "{} : Lockdown skipping adopted SMRG {}\n", self.name(), i);
                continue;
            }

            if read_previous {
                let smr = Smr::read_at(&gr0_base, i);
                let s2cr = S2cr::read_at(&gr0_base, i);

                if smr.valid() != 0 {
                    // Figure out what mode this group is operating in so we can report it.
                    let mut tag1 = arm_s2cr_type_to_string(s2cr.s2cr_type());
                    let mut tag2 = "";

                    // If we are in translation mode, examine the configured context bank to
                    // figure out how it was configured instead of simply saying "Translation".
                    if s2cr.s2cr_type() == S2crType::Translation {
                        let cb_ndx = S2crTranslation::from_value(s2cr.reg_value()).cbndx();
                        if cb_ndx < total_os_cbs {
                            tag1 = arm_cbar_type_to_string(
                                Cbar::read_at(&gr1_base, cb_ndx).cbar_type(),
                            );
                            let cb_base = self.any_cb_base(cb_ndx);

                            // We know that this is the stage 1 version of SCTLR because we know
                            // that this context bank was not adopted, and because we never
                            // currently configure a context bank for stage 2 translation.
                            tag2 = if Sctlr::read_from(&cb_base).m() != 0 {
                                " - S1 Translate Enabled"
                            } else {
                                " - S1 Translate Disabled"
                            };
                        } else {
                            tag1 = "Translate (invalid context bank)";
                        }
                    }

                    dprintf!(INFO, "{} : Lockdown\n", self.name());
                    dprintf!(INFO, "SMRG : {}\n", i);
                    dprintf!(INFO, "SMR  : ID {:#06x} MASK {:#06x}\n", smr.id(), smr.mask());
                    dprintf!(INFO, "Mode : {}{}\n", tag1, tag2);
                }
            }

            StreamMatchRegGroup::disable_at(&params, i);
        }

        // Go over all of our context banks which have not been claimed (adopted) and
        // disable them so that any transaction which might happen to reach them will be
        // denied. Include banks in `[self.num_cbs(), total_os_cbs)` that were withheld
        // for lacking a context interrupt: they are still ours and must be locked down.
        // Skip per-bank `TLBIASID` + `TLBSYNC` waits here because `init` immediately
        // follows `lockdown` with a single global `invalidate_all_tlb_entries()`.
        let mut actlr_diffs = ActlrDiffSummary::default();
        for i in 0..total_os_cbs {
            if i < self.num_cbs() && !guard.available_cbs().test_bit(i) {
                dprintf!(INFO, "{} : Lockdown skipping locked CB {}\n", self.name(), i);
                continue;
            }
            let cb_base = self.any_cb_base(i);
            ContextBank::disable_for_lockdown_at(
                gr1_base,
                cb_base,
                i,
                self.stage1_output_size(),
                self.stage1_t0sz(guard),
            );
            // Clear `ACTLR.CPRE` on live driver-managed MMU-500 banks (adopted banks were skipped
            // above; off-at-boot banks are `!live` and seeded on first `reinit_after_power_on`).
            // See README "The register shadow".
            if self.is_mmu500() && self.shadow().is_none_or(|s| s.bank_live(i)) {
                // `Actlr::read_from(&cb_base)` records the live value in `RegShadow`; only write
                // and read back when `CPRE` is actually set.
                let actlr = Actlr::read_from(&cb_base);
                if (actlr.reg_value() & Actlr::MMU500_CPRE) != 0 {
                    Self::write_actlr_clearing_cpre(&cb_base, actlr);
                    if let Some(shadow) = self.shadow() {
                        actlr_diffs.check(self, shadow, i);
                    }
                }
            }
        }
        actlr_diffs.log(self.name());
        SmmuEnv::device_memory_barrier();
    }

    /// Prepares this instance for losing power: makes the hardware fault every transaction,
    /// finishes what it has in progress, and stops the driver from using its registers. On
    /// return the instance may be powered off.
    ///
    /// For power control to work as intended, **every cooperating driver must really have
    /// stopped its device's DMA before this is called**, and must not start it again until
    /// `reinit_after_power_on` has returned; devices on handoff streams included. From here
    /// until then every transaction of every stream this driver controls faults, and a device
    /// which is still doing DMA has its transactions fail. That is a failure of whoever was to
    /// stop it. It relaxes nothing about what is defended against: a hostile or buggy driver
    /// may make its device issue transactions at any moment, and none of it gets through. Such
    /// a driver is just not owed working DMA meanwhile.
    ///
    /// Everything a BTI's holder can do keeps working afterwards, on the register shadow
    /// alone. The hardware is given the result by `reinit_after_power_on`. Calling this again
    /// before then does nothing, and touches no register: the power may be gone.
    ///
    /// See `reinit_after_power_on` for what the platform must guarantee around the two calls.
    /// Must be called from thread context with no lock held.
    ///
    /// **Not run on hardware, nor under an emulator** (there is none of an SMMUv2 to run it
    /// under): covered by in-kernel unit tests over fake registers (and host model tests).
    pub fn prepare_power_off(&self) -> Result<(), Status> {
        SmmuEnv::assert_may_block("SMMUv2 prepared for power-off");
        ksync::lock!(let mut power_guard = self.lock_power_lock());
        if *power_guard.power_state() != PowerState::On {
            return Ok(());
        }
        let Some(shadow) = self.shadow() else {
            // Disabled mode: we never programmed it. All there is to do is to stop looking.
            *power_guard.as_mut().power_state_mut() = PowerState::Off;
            return Ok(());
        };
        // No BTI is created or shut down while this runs.
        ksync::lock!(let guard = self.lock_lock());
        let gr0_base = self.gr0_base();
        let gr1_base = self.gr1_base();

        // Fill any unshadowed global registers under `SmmuV2::lock`; each BTI's SMRGs and context
        // bank are filled under `bti.lock` below so `RegShadow`'s single-owner lock invariant is
        // preserved.
        shadow.fill_global(&gr0_base);

        // First, make every transaction of a stream we control fault. An SMMUv2 has no one
        // register for that. What does it is there being no valid stream match register:
        // `SMMU_sCR0.USFCFG` has been set since `init`, so a transaction which matches nothing
        // faults. From here on a BTI's stream match register code changes the shadow only, so
        // nothing it does (a quarantine released, say) can make a stream match again. The
        // shadow keeps the registers as they were, for `reinit_after_power_on` to put back.
        // This goes for handoff streams too.
        for bti in guard.bti_list().iter() {
            bti.power_stop_streams(shadow, &gr0_base);
        }
        for ndx in 0..self.num_smrgs() {
            if guard.available_smrgs().test_bit(ndx) {
                // Nobody's, and invalid since `init`. Whoever takes it takes `lock` first,
                // which we hold.
                shadow.fill_smrg(&gr0_base, ndx);
                shadow.set_smrg_live(ndx, false);
            }
        }
        SmmuEnv::device_memory_barrier();

        // Mask all registered interrupts, clear the global fault interrupt enables, and clear
        // `irq_live` under `irq_lock` before draining pending context faults so no new interrupt
        // can mark a bank pending while `drain_context_faults` and `power_stop_bank` run.
        // `global_live` and unowned `bank_live` stay set until after `invalidate_all_tlb_entries`
        // and `power_disable_adopted_bank` complete below.
        {
            ksync::lock!(let mut irq_guard = self.lock_irq_lock());
            for vec in irq_guard.global_irqs().iter().filter(|v| v.registered) {
                let _ = SmmuEnv::mask_interrupt(vec.irq_def.num);
            }
            for vec in irq_guard.context_irqs().iter().filter(|v| v.registered) {
                let _ = SmmuEnv::mask_interrupt(vec.irq_def.num);
            }
            shadow.hw_replay_global(&gr0_base, GlobalReg::Cr0, CR0_FAULT_INTERRUPT_ENABLES);
            SmmuEnv::device_memory_barrier();
            *irq_guard.as_mut().irq_live_mut() = false;
        }

        // A context fault raised before the streams were stopped leads to state which must
        // not be lost with the power (a BTI in fault mode), so drain whatever the interrupt
        // handler has already passed on under `fault_lock`, as the fault worker would. Because
        // IRQs are already masked and `irq_live` is clear, this completes in a single
        // deterministic pass. The context banks are still live for this: `drain_context_faults`
        // reads their fault status.
        self.drain_context_faults();

        // Now the context banks, each under its BTI's lock: the lock the BTI's own register
        // code holds, so this waits out whatever the BTI has in progress, a TLB invalidation
        // and its sync included. Any unshadowed bank registers are filled and any latched fault
        // not yet seen by the interrupt handler is captured here. Then walks and fault interrupts
        // are stopped (`hw_stop_bank_walks`), the TLB is emptied of the bank's entries
        // (`tlb_invalidate_by_asid`), the bank is disabled (`hw_disable_bank`, deferred to
        // `power_disable_adopted_bank` for `Adopted` BTIs until after global `TLBIALLNSNH`), and
        // `set_bank_live(ndx, false)` stops the BTI's register code from reaching the hardware.
        //
        // The rule is that **a context bank is enabled in the hardware only while its BTI's
        // register code is live.** From here on the BTI changes its translation tables, and
        // frees their pages, with its TLB invalidations dropped. No stream can reach the bank,
        // but an enabled bank is one whose table the hardware may walk whenever it likes; a
        // disabled one it does not read through at all.
        for bti in guard.bti_list().iter() {
            bti.power_stop_bank(self, shadow);
        }
        for ndx in 0..shadow.num_cbs() {
            if ndx >= self.num_cbs() || guard.available_cbs().test_bit(ndx) {
                shadow.fill_bank(&gr1_base, &self.any_cb_base(ndx), ndx);
            }
        }

        // Every TLB invalidation has completed, as must be before power-down (section 9.3):
        // each BTI's own completed under its lock above, and nothing can start one now.
        self.invalidate_all_tlb_entries();
        for bti in guard.bti_list().iter() {
            bti.power_disable_adopted_bank(self);
        }
        SmmuEnv::device_memory_barrier();

        // From here on, nothing of ours touches a register. The global registers and the context
        // banks no BTI holds are used under `lock`, which we hold, or under `irq_lock`.
        {
            ksync::lock!(let _irq_guard = self.lock_irq_lock());
            shadow.set_global_live(false);
            for ndx in 0..shadow.num_cbs() {
                if ndx >= self.num_cbs() || guard.available_cbs().test_bit(ndx) {
                    shadow.set_bank_live(ndx, false);
                }
            }
        }

        *power_guard.as_mut().power_state_mut() = PowerState::Off;
        dprintf!(INFO, "{} : prepared for power-off\n", self.name());
        Ok(())
    }

    /// Brings this instance, which has just been given power, from whatever state its hardware
    /// is in to the state the driver holds for it: every register which holds state is written
    /// from the register shadow.
    ///
    /// The hardware is not assumed to have lost its state, nor to have kept it, and no register
    /// is read to find out which. So this is also what undoes a `prepare_power_off` after which
    /// the power was not removed.
    ///
    /// # What the platform and the hardware design must guarantee
    ///
    /// **An SMMUv2 comes out of reset letting every transaction through, untranslated.**
    /// `SMMU_sCR0.CLIENTPD` resets to 1 (IHI 0062D.c table 9-2), and that is not an option of
    /// the implementation, as the equivalent is for SMMUv3. Nothing in the kernel can change
    /// it before this function runs, and this function cannot close it in its first write
    /// either: the stream match registers and the context banks reset to UNKNOWN values, the
    /// TLB to an UNPREDICTABLE state, and all of them have to be made harmless before
    /// `CLIENTPD` is cleared (section 2.5.2, and the description of `SMMU_sCR0`). That takes a
    /// write for every stream match register and a TLB invalidation.
    ///
    /// So, for every device behind an SMMUv2 which can lose power:
    ///
    /// - From before the SMMU loses power until this function has returned, the device must
    ///   be unable to issue transactions: without power itself (in the SMMU's power domain, or
    ///   one which is only on while the SMMU's is), or held in reset.
    /// - Its driver must be kept from making it do so for as long: a driver is not to be given
    ///   control of the device before this has returned.
    /// - What a transaction does when it arrives at an SMMU without power is UNPREDICTABLE,
    ///   and must be made impossible by the same means.
    ///
    /// With those in place, the length and order of what follows do not weigh on protection
    /// against a hostile or buggy driver: there is nothing for it to drive.
    ///
    /// Drivers which cooperate must, for their part, not have started their devices' DMA
    /// again before this returns (see `prepare_power_off`): until the last BTI has been
    /// written back, a transaction of a stream which has not been faults.
    ///
    /// Where the SMMU has a Secure side, Secure firmware must have restored it before this is
    /// called: how many stream match registers and context banks Non-secure software is given
    /// is Secure configuration, and is lost with the power like everything else. The check
    /// below that the ID registers read as they did at boot is the only sign of it this driver
    /// can see.
    ///
    /// The same goes for whatever decides which IMPLEMENTATION DEFINED registers Non-secure
    /// software may write. On an Arm MMU-500 (`is_mmu500()`), a context bank's `ACTLR` can be
    /// written only while `SMMU_sACR.CACHE_LOCK` (bit 26, `r2p0+`) is clear (see README "The
    /// register shadow"). This function writes `SMMU_sACR` from the shadow before it writes any
    /// bank, which is all that Non-secure software can do about it; Linux's driver for the
    /// MMU-500 notes of the same write that it "may not be enough" and that Secure
    /// `SMMU_SACR.CACHE_LOCK` may have to be cleared by firmware. If any `ACTLR` writes do not
    /// take, a summary line is logged, and those banks run with what their `ACTLR` reset to.
    ///
    /// # Errors
    ///
    /// Returns `BAD_STATE` if the instance is not off as far as the driver knows. Must be
    /// called from thread context with no lock held.
    ///
    /// **Not run on hardware, nor under an emulator** (there is none of an SMMUv2 to run it
    /// under): covered by in-kernel unit tests over fake registers (and host model tests). In
    /// particular, whether hardware needs more than the architecture's TLB invalidation after a
    /// reset (section 2.5.2 allows an implementation to require a routine of its own), and whether
    /// IMPLEMENTATION DEFINED registers other than `SMMU_sACR` and `ACTLR` need restoring, is
    /// not known for any hardware.
    pub fn reinit_after_power_on(&self) -> Result<(), Status> {
        SmmuEnv::assert_may_block("SMMUv2 re-initialized");
        ksync::lock!(let mut power_guard = self.lock_power_lock());
        if *power_guard.power_state() == PowerState::On {
            // If the power really was cut without `prepare_power_off`, whatever was in
            // progress was not completed first, and the caller has a bug worth hearing of.
            // Once: a caller which has it wrong has it wrong every time.
            if !*power_guard.reinit_while_on_logged() {
                *power_guard.as_mut().reinit_while_on_logged_mut() = true;
                dprintf!(
                    INFO,
                    "{} : WARNING - asked to re-initialize, but it was never prepared for \
                     power-off.\n",
                    self.name()
                );
            }
            return Err(Status::BAD_STATE);
        }
        ksync::lock!(let mut guard = self.lock_lock());
        let st = self.init_state();
        let gr0_base = self.gr0_base();
        let gr0_raw = gr0_base.raw();

        let now = Self::read_id_registers(&gr0_raw);
        let Some(shadow) = self.shadow() else {
            // Disabled mode: we do not program it, and hold nothing which was built from what
            // it is. So there is nothing here to check it against, and no state it could be
            // in which is ours to object to. What it says it is, is kept for the console.
            *power_guard.as_mut().known_ids_mut() = Some(now);
            *power_guard.as_mut().power_state_mut() = PowerState::On;
            return Ok(());
        };

        // Is this the hardware we knew, and is it ready? Reads only: nothing is written to
        // hardware which is not what we think it is.
        let mut fixup_iova_bits: Option<u32> = None;
        match *power_guard.known_ids() {
            Some(cached) if now != cached => {
                // The ID registers describe fixed silicon, and what Secure firmware has given
                // Non-secure software of it. On working hardware they read the same after every
                // power cycle. A difference means that the registers were read before the
                // instance's power, clock or reset had settled; or that Secure firmware has not
                // restored its side; or that a different power domain was brought up, and these
                // are the registers of an instance which is still off; or that the hardware
                // returns bad data. Each is a bug in power sequencing or firmware, or a hardware
                // fault, and none is a state to continue from: every index the driver holds was
                // chosen for the hardware it cached. Nothing has been written to the hardware.
                //
                // Once a system's power sequencing is right, the chance of this panic in
                // production is essentially nil.
                panic!(
                    "{} : ID registers changed across a power cycle (IDR0 {:#010x} -> {:#010x}, \
                     IDR1 {:#010x} -> {:#010x}, IDR2 {:#010x} -> {:#010x}, IDR7 {:#010x} \
                     -> {:#010x}). It was re-initialized before it was ready, or is not the \
                     instance which was powered.",
                    self.name(),
                    cached[0],
                    now[0],
                    cached[1],
                    now[1],
                    cached[2],
                    now[2],
                    cached[3],
                    now[3]
                );
            }
            Some(_) => {}
            None => {
                // Off at boot, and powered for the first time: is it what the boot data said?
                let promised = [st.idr0.reg_value(), st.idr1.reg_value(), st.idr2.reg_value()];
                if let Err(why) = check_promised_id_registers(promised, now) {
                    // BTIs have been created, and stream match registers and context banks
                    // chosen for them, from what the boot data promised. The boot data is
                    // wrong and has to be fixed, rather than left for whoever happens to read
                    // a log. It describes fixed silicon (and what Secure firmware hands over
                    // of it), so data which has been right once is right on every boot: this
                    // fires the first time the instance is powered while a board is being
                    // brought up, if it fires at all, and the chance of it in production is
                    // essentially nil. Nothing has been written to the hardware.
                    panic!(
                        "{} : is not what the boot data said: {} (promised IDR0 {:#010x}, \
                         IDR1 {:#010x}, IDR2 {:#010x}; has IDR0 {:#010x}, IDR1 {:#010x}, \
                         IDR2 {:#010x}, IDR7 {:#010x})",
                        self.name(),
                        why,
                        promised[0],
                        promised[1],
                        promised[2],
                        now[0],
                        now[1],
                        now[2],
                        now[3]
                    );
                }
                if *guard.iova_bits_provisional() {
                    let actual_bits = ubs_bits(Idr2::from_value(now[2]).ubs())
                        .expect("validated by check_promised_id_registers")
                        .min(48);
                    *guard.as_mut().max_iova_bits_mut() = actual_bits;
                    *guard.as_mut().iova_bits_provisional_mut() = false;
                    // Always finalize every pre-created BTI and idle bank on first probe:
                    // `actual_bits` == 32 still promotes `L0 -> L1` and drops `provisional_cap`,
                    // while `actual_bits` > 32 expands `aspace_len` and updates `TCR.T0SZ`.
                    fixup_iova_bits = Some(actual_bits);
                }
                dprintf!(
                    INFO,
                    "Found {} (implementation revision {}.{})\n",
                    self.name(),
                    Idr7::from_value(now[3]).major(),
                    Idr7::from_value(now[3]).minor()
                );
                // Seed `GlobalReg::Acr` in `shadow` on first power-on of an off-at-boot MMU-500
                // `r2p0+` instance (`global_live` is still false, so `write_to(&gr0_base)` records
                // into `shadow` and step 3 below writes it to hardware before any context bank).
                if self.is_mmu500() && Idr7::from_value(now[3]).major() >= 2 {
                    let acr = Acr::read_from(&gr0_raw);
                    Acr::from_value(acr.reg_value() & !Acr::MMU500_CACHE_LOCK).write_to(&gr0_base);
                }
                *power_guard.as_mut().known_ids_mut() = Some(now);
            }
        }

        // Make our stream match registers harmless. They reset to UNKNOWN values, and some of
        // those are valid.
        //
        // Ours only: stream match register groups and context banks beyond the counts the boot
        // data gave us are someone else's (see `init`), and we do not touch them here either.
        // They have been through the same reset, hold UNKNOWN values, and may match streams.
        // **Their owner must have put them in the state it wants before this function is
        // called**; we clear `sCR0.CLIENTPD` below assuming that it has.
        for ndx in 0..shadow.num_smrgs() {
            RegShadow::hw_invalidate_smrg(&gr0_base, ndx);
        }
        // `SMMU_sACR` before any context bank: where it governs whether a bank's `ACTLR` may
        // be written (see above), it has to say so first.
        shadow.hw_replay_global(&gr0_base, GlobalReg::Acr, 0);
        // Our context banks. One which no BTI holds is written as the shadow has it: locked
        // down, as `init` left it. One which a BTI holds is disabled and nothing more: its BTI
        // may be changing its translation tables at this moment, with the TLB invalidations
        // dropped, and the bank is not enabled until that BTI's register code is live again
        // (below, under the BTI's lock).
        let mut actlr_diffs = ActlrDiffSummary::default();
        for ndx in 0..shadow.num_cbs() {
            let cb_base = self.any_cb_base(ndx);
            // Disable `SCTLR` (`M = 0`) on every OS bank first so `CBA2R`/`CBAR`/`TCR2`/`ACTLR`
            // are never rewritten while a post-reset bank has `SCTLR.M == 1`.
            RegShadow::hw_disable_bank(&cb_base);
            if ndx >= self.num_cbs() || guard.available_cbs().test_bit(ndx) {
                if let Some(actual_bits) = fixup_iova_bits {
                    Tcr64Bit::read_from(&cb_base).set_t0sz(64 - actual_bits).write_to(&cb_base);
                }
                self.seed_mmu500_actlr_if_unfilled(shadow, &cb_base, ndx);
                shadow.hw_replay_bank(&self.gr1_base(), &cb_base, ndx);
                actlr_diffs.check(self, shadow, ndx);
            }
        }
        // The rest of the global configuration other than `SMMU_sCR0`, and a defined (empty)
        // TLB.
        shadow.hw_replay_global(&gr0_base, GlobalReg::Cr2, 0);
        // Whatever the global fault status and syndrome came up holding is not a fault.
        Self::clear_global_fault_regs(&gr0_raw);
        Self::invalidate_all_tlb_entries_at(self.name(), &gr0_raw);

        // Now the bypass closes: `CLIENTPD == 0` hands every transaction to the stream match
        // registers, none of which is valid, and `USFCFG == 1` makes that a fault. The fault
        // interrupt enables stay off until the end.
        shadow.hw_replay_global(&gr0_base, GlobalReg::Cr0, CR0_FAULT_INTERRUPT_ENABLES);
        SmmuEnv::device_memory_barrier();

        // Each BTI: its bank, then its streams, from the shadow, and its register code back on
        // the hardware. Whatever it did while the hardware was not in use is what the hardware
        // now does. A BTI working on another thread either finished before its turn here, having
        // changed only the shadow, or waits on its lock and then writes live hardware.
        //
        // The bank has been disabled since before the TLB was invalidated, so the TLB holds
        // nothing of it, and it is written while disabled, enables last.
        for bti in guard.bti_list().iter() {
            bti.power_replay(self, shadow, fixup_iova_bits, &mut actlr_diffs);
        }
        actlr_diffs.log(self.name());
        // The stream match register groups no BTI holds: locked down, as `init` left them.
        for ndx in 0..shadow.num_smrgs() {
            if guard.available_smrgs().test_bit(ndx) {
                shadow.hw_replay_smrg(&gr0_base, ndx);
                shadow.set_smrg_live(ndx, true);
            }
        }
        SmmuEnv::device_memory_barrier();

        // Interrupts, last. Our lines have been masked since `prepare_power_off` (or since
        // boot), so a fault which a stream replayed above has already raised is a pending
        // interrupt, taken when its line is unmasked here: each line as it is wanted, then the
        // global fault interrupt enables.
        {
            ksync::lock!(let mut irq_guard = self.lock_irq_lock());
            for ndx in 0..shadow.num_cbs() {
                // (Banks beyond `num_cbs()` are ours but have no interrupt and are never
                // handed out: they stay locked down.)
                if ndx >= self.num_cbs() || guard.available_cbs().test_bit(ndx) {
                    shadow.set_bank_live(ndx, true);
                }
            }
            shadow.set_global_live(true);
            *irq_guard.as_mut().irq_live_mut() = true;
            for vec in irq_guard.global_irqs().iter().filter(|v| v.registered && !v.masked_by_fault)
            {
                let _ = SmmuEnv::unmask_interrupt(vec.irq_def.num);
            }
            for vec in irq_guard.context_irqs().iter().filter(|v| v.registered && v.enabled) {
                let _ = SmmuEnv::unmask_interrupt(vec.irq_def.num);
            }
            shadow.hw_replay_global(&gr0_base, GlobalReg::Cr0, 0);
            SmmuEnv::device_memory_barrier();
        }

        *power_guard.as_mut().power_state_mut() = PowerState::On;
        dprintf!(INFO, "{} : re-initialized after power-on\n", self.name());
        Ok(())
    }

    #[inline]
    fn write_actlr_clearing_cpre(cb_base: &SmmuMmio, actlr: Actlr) {
        Actlr::from_value(actlr.reg_value() & !Actlr::MMU500_CPRE).write_to(cb_base);
    }

    /// On an off-at-boot MMU-500 instance powered for the first time, seeds `BankReg::Actlr` in
    /// `shadow` for context bank `ndx` by reading live hardware `ACTLR` and clearing
    /// `MMU500_CPRE` right before `hw_replay_bank`.
    ///
    /// # Caller requirements
    /// - The bank owner's lock must be held (the SMMU `lock` for available/withheld banks, or
    ///   `bti.lock` for BTI-owned banks).
    /// - Hardware must be powered (the initial `ACTLR` read goes directly to `cb_base.raw()`).
    /// - The bank must not yet be live in `shadow` (`!shadow.bank_live(ndx)`).
    pub(super) fn seed_mmu500_actlr_if_unfilled(
        &self,
        shadow: &RegShadow,
        cb_base: &SmmuMmio,
        ndx: u32,
    ) {
        if self.is_mmu500() && shadow.bank(ndx, BankReg::Actlr).is_none() {
            debug_assert!(!shadow.bank_live(ndx));
            let actlr = Actlr::read_from(&cb_base.raw());
            // Write unconditionally even if `CPRE` is already clear: the read above bypassed
            // `RegShadow`, so the hooked write is what populates `BankReg::Actlr` in `shadow`.
            Self::write_actlr_clearing_cpre(cb_base, actlr);
        }
    }

    fn invalidate_all_tlb_entries(&self) {
        Self::invalidate_all_tlb_entries_at(self.name(), &self.gr0_base());
    }

    // Invalidates every Non-secure, non-hypervisor TLB entry through `gr0_base`, and waits for
    // that to complete.
    fn invalidate_all_tlb_entries_at(name: &str, gr0_base: &SmmuMmio) {
        // Invalidate all TLB entries tagged as Non-secure, Non-hyp.
        SmmuEnv::assert_may_block("SMMUv2 global TLB sync");
        Tlbiallnsnh::from_value(0).write_to(gr0_base);
        Tlbgsync::from_value(0).write_to(gr0_base);
        // Bounded, as in `ContextBank::tlb_sync_invalidate_operation`.
        if !poll_until(|| Tlbgstatus::read_from(gr0_base).gsactive() == 0) {
            panic!(
                "{} : global TLB sync did not complete (TLBGSTATUS {:#x})",
                name,
                Tlbgstatus::read_from(gr0_base).reg_value()
            );
        }

        // See Section 5.4.2 "TLB maintenance operation processing"'s SYNC assembly
        // example. We need a `dsb sy` instruction following this operation.
        SmmuEnv::device_memory_barrier();
    }

    /// Shuts down `bti` and removes it from this SMMU's BTI list.
    pub(crate) fn shutdown_bti(&self, bti: &SmmuV2Bti) {
        // Shutting a BTI down is a process which takes a bit of care. The sequence
        // is generally as follows:
        //
        // First, lock the SMMU for the duration of the process.
        //
        // Next, we need to deal with any context bank IRQ we may have registered, and
        // be certain that there cannot be any context bank IRQ in flight before we go
        // any further.
        //
        // So, lock the target BTI and peek at its current context bank, if any. If
        // it has a context bank, then make a note of the CB's index. Once a BTI has
        // a context bank assigned, the only way for the context bank (and its
        // associated IRQ) to be returned to the SMMU pool is to be shut down via the
        // SMMU itself. We know that a concurrent shutdown operation cannot take
        // place right now, because we are holding the main SMMU lock, so we can be
        // sure that the CB effectively belongs to us and cannot be reused until we
        // are done here.
        //
        // So, if we have a context bank index assigned to us, we can unregister the
        // IRQ associated with that index (obtaining the IRQ lock in the process) and
        // synchronize with any in-flight IRQ operations without needing to worry
        // about holding the BTI lock as we do.
        //
        // Once we are certain that there are no interrupts in flight targeting our
        // hardware, and that there will not be until we are finished, we are free to
        // call into the BTI instance itself in order to shut down the rest of the
        // hardware.
        let removed = {
            ksync::lock!(let mut guard = self.lock_lock());
            let maybe_cb_ndx = {
                ksync::lock!(let bti_guard = bti.lock_lock());
                assert!(bti_guard.smmu().as_deref().is_some_and(|s| core::ptr::eq(s, self)));
                bti_guard.context_bank().as_ref().map(|cb| cb.cb_ndx())
            };

            if let Some(cb_ndx) = maybe_cb_ndx {
                // Note: we know that there are at least two additional references to this
                // BTI which currently exist, independent of the reference which might be
                // held by the IRQ handler. They are the reference held by our main BTI
                // list, as well as the reference which this method's caller must be
                // holding.
                self.shutdown_context_bank_irq(&guard, cb_ndx);
            }

            // Go ahead and shut down the BTI hardware now, locking down all transactions
            // and returning all resources to the SMMU's pool in the process. Once we are
            // done with that, we can remove ourselves from the global BTI list and we
            // should be finished.
            assert!(bti.in_container());
            bti.shutdown(&mut guard);
            // SAFETY: `bti` was verified to belong to `self` and to be linked in `self.bti_list`
            // while holding `self.lock`.
            unsafe { guard.as_mut().bti_list_mut().erase(bti) }
        };
        drop(removed);
    }

    /// Associates `bti` with the context bank interrupt at `cb_ndx` and unmasks it.
    pub(crate) fn associate_bti_irq(&self, bti: &RefPtr<SmmuV2Bti>, cb_ndx: u32) {
        ksync::lock!(let mut irq_guard = self.lock_irq_lock());
        let idx = cb_ndx as usize;
        if idx >= irq_guard.context_irqs().len() {
            dprintf!(
                INFO,
                "{} : WARNING - Failed to associate context IRQ with BTI, invalid index ({} \
                 >= {})\n",
                self.name(),
                cb_ndx,
                irq_guard.context_irqs().len()
            );
            return;
        }

        let live = *irq_guard.irq_live();
        let vec = &mut irq_guard.as_mut().context_irqs_mut()[idx];
        debug_assert!(vec.bti.is_none());
        debug_assert!(vec.registered);
        debug_assert!(!vec.in_flight && !vec.in_flight_waiter);

        // Clear any stale `pending` bit left by an interrupt on this bank while no BTI held it so
        // an already-queued `fault_worker` turn cannot inspect the new BTI's bank for the old IRQ.
        vec.pending = false;
        vec.consecutive_no_fault = 0;
        vec.bti = Some(bti.clone());
        vec.enabled = true;
        // While the hardware is not in use its lines stay masked. `reinit_after_power_on`
        // unmasks the ones which are wanted.
        if live {
            let _ = SmmuEnv::unmask_interrupt(vec.irq_def.num);
        }
    }

    /// Masks and disassociates the context bank interrupt at `cb_ndx`, waiting on
    /// `in_flight_event` if the fault worker is currently processing an interrupt for this bank.
    fn shutdown_context_bank_irq(&self, _guard: &SmmuV2LockGuard<'_>, cb_ndx: u32) {
        let idx = cb_ndx as usize;
        // Reset `in_flight_event` before taking `irq_lock` (which is a spinlock). Holding
        // `SmmuV2::lock` (`_guard`) guarantees at most one waiter exists across all banks of `self`
        // and that no bank currently has `in_flight_waiter` set, so `process_context_faults_bounded`
        // cannot signal `in_flight_event` until after we set `in_flight_waiter = true` below.
        self.in_flight_event.unsignal();

        let (bti_ref, wait_for_worker) = {
            ksync::lock!(let mut irq_guard = self.lock_irq_lock());
            if idx >= irq_guard.context_irqs().len() {
                dprintf!(
                    INFO,
                    "{} : WARNING - Failed to disable context IRQ with BTI, invalid index ({} \
                     >= {})\n",
                    self.name(),
                    cb_ndx,
                    irq_guard.context_irqs().len()
                );
                return;
            }

            let vec = &mut irq_guard.as_mut().context_irqs_mut()[idx];
            debug_assert!(vec.registered);
            debug_assert!(!vec.in_flight_waiter);

            let bti_ref = vec.bti.take();
            vec.enabled = false;
            let _ = SmmuEnv::mask_interrupt(vec.irq_def.num);
            if vec.in_flight {
                vec.in_flight_waiter = true;
                (bti_ref, true)
            } else {
                (bti_ref, false)
            }
        };
        drop(bti_ref);

        if wait_for_worker {
            self.in_flight_event.wait();
            if cfg!(debug_assertions) {
                ksync::lock!(let irq_guard = self.lock_irq_lock());
                let vec = &irq_guard.context_irqs()[idx];
                debug_assert!(!vec.in_flight && !vec.in_flight_waiter);
            }
        }
    }

    /// Returns whether a fault interrupt of context bank `cb_ndx` has been taken and not yet
    /// dealt with, which is what a BTI being shut down waits out. For the host tests.
    #[cfg(not(is_kernel))]
    pub(crate) fn host_context_irq_in_flight(&self, cb_ndx: u32) -> bool {
        ksync::lock!(let irq_guard = self.lock_irq_lock());
        irq_guard.context_irqs().get(cb_ndx as usize).is_some_and(|irq| irq.in_flight)
    }

    /// Re-enables the context bank fault interrupt of `bti` under `bti`'s lock according to
    /// `reason`.
    pub(super) fn reenable_context_bank_irq_locked(
        &self,
        bti: &SmmuV2Bti,
        bti_guard: &Pin<&mut SmmuV2BtiLockGuard<'_>>,
        reason: ReenableReason,
    ) {
        const MAX_NO_FAULT_REARMS: u8 = 4;

        let cb_ndx = SmmuV2Bti::cb_ndx_locked(bti_guard);
        if cb_ndx == u32::MAX {
            // The BTI has no context bank: it is being shut down, or was adopted without one.
            // Nothing to re-enable, and nothing wrong.
            return;
        }
        let exhausted_irq_num = 'locked: {
            ksync::lock!(let mut irq_guard = self.lock_irq_lock());

            let idx = cb_ndx as usize;
            if idx >= irq_guard.context_irqs().len() {
                dprintf!(
                    INFO,
                    "{} : WARNING - Failed to re-enable context IRQ with BTI, invalid index ({} \
                     >= {})\n",
                    self.name(),
                    cb_ndx,
                    irq_guard.context_irqs().len()
                );
                return;
            }

            // `vec.enabled` is not consulted: a leaked PMT rewrites a passthru context bank with
            // `SCTLR.CFIE` clear without going through the interrupt handler, leaving `vec.enabled`
            // set while the bank's enable bit is off.
            //
            // Nor is `vec.in_flight`: `deliver_context_fault` calls us while `in_flight` is still
            // set, and a quarantine release can also run while `fault_worker` is either in its tail
            // after dropping `bti.lock` or waiting to run (`deliver_context_fault` ignores an
            // already-cleared `FSR` and re-arms the line).
            //
            // `vec.bti` is consulted: `shutdown_context_bank_irq` clears `vec.bti` under
            // `SmmuV2::lock` and `irq_lock` before `SmmuV2Bti::shutdown` takes `bti.lock` to return
            // `cb_ndx` to the pool, so `vec.bti` is either `None` (shutdown is underway and the
            // interrupt must stay disabled) or points to `bti`.
            let live = *irq_guard.irq_live();
            let vec = &mut irq_guard.as_mut().context_irqs_mut()[idx];
            debug_assert!(vec.bti.as_deref().is_none_or(|v| core::ptr::eq(v, bti)));
            if !vec.registered || vec.bti.is_none() {
                return;
            }

            let cb_base = self.get_cb_base(cb_ndx);
            let unmask_now = live && reason != ReenableReason::NoFaultRecordedDuringDrain;
            match (*bti_guard.mode(), reason) {
                (
                    BtiMode::Bypass | BtiMode::Translation,
                    ReenableReason::NoFaultRecorded | ReenableReason::NoFaultRecordedDuringDrain,
                ) => {
                    if unmask_now {
                        vec.consecutive_no_fault = vec.consecutive_no_fault.saturating_add(1);
                        if vec.consecutive_no_fault > MAX_NO_FAULT_REARMS {
                            break 'locked Some(vec.irq_def.num);
                        }
                    }
                    // Re-arm the masked interrupt line for an operational BTI without touching
                    // `FSR` so any fault latched after `deliver_context_fault` read `FSR == 0`
                    // fires at once.
                    Sctlr::read_from(&cb_base).set_cfie(1).write_to(&cb_base);
                }
                (BtiMode::Bypass | BtiMode::Translation, ReenableReason::QuarantineReleased)
                | (BtiMode::Fault, ReenableReason::ConsoleLockdown) => {
                    vec.consecutive_no_fault = 0;
                    // Discard whatever faults were recorded while the BTI was in its fault state:
                    // the device may have carried on issuing transactions, each of which sets `FSR`
                    // again, and the interrupt is asserted for as long as `FSR` is non-zero. (`FSR`
                    // fault bits are write-one-to-clear.) For `ConsoleLockdown`, clearing `FSR` can
                    // also discard a racing unreported fault latched just before `k smmuv2 lock`
                    // (before `fault_worker` takes `bti.lock`), which is accepted for a debug
                    // console command.
                    Fsr::from_value(Fsr::CLEAR_ALL).write_to(&cb_base);
                    Sctlr::read_from(&cb_base).set_cfie(1).write_to(&cb_base);
                }
                (
                    BtiMode::Adopted | BtiMode::Fault,
                    ReenableReason::NoFaultRecorded | ReenableReason::NoFaultRecordedDuringDrain,
                ) => {
                    // Adopted BTIs enable `SCTLR.CFIE = 1` on creation (clearing `SCTLR.CFIE` and
                    // the bank's fault status/syndrome if a fault occurs, while leaving stream and
                    // translation registers untouched); a BTI in `Fault` mode normally has
                    // `SCTLR.CFIE == 0` and stays masked, unless `k smmuv2 lock` intentionally set
                    // `SCTLR.CFIE == 1` to observe the next fault. Re-arm the line if and only if
                    // the context bank itself still has `CFIE` enabled, without rewriting `SCTLR`
                    // here.
                    if Sctlr::read_from(&cb_base).cfie() == 0 {
                        return;
                    }
                    if unmask_now {
                        vec.consecutive_no_fault = vec.consecutive_no_fault.saturating_add(1);
                        if vec.consecutive_no_fault > MAX_NO_FAULT_REARMS {
                            break 'locked Some(vec.irq_def.num);
                        }
                    }
                }
                _ => return,
            }
            vec.enabled = true;
            // As in `associate_bti_irq`.
            if live && unmask_now {
                // Order any SMMU MMIO writes above (`FSR` clear / `SCTLR.CFIE = 1`) before
                // unmasking the GIC interrupt line.
                SmmuEnv::device_memory_barrier();
                let _ = SmmuEnv::unmask_interrupt(vec.irq_def.num);
            }
            None
        };
        if let Some(irq_num) = exhausted_irq_num {
            dprintf!(
                INFO,
                "{} : WARNING - leaving context IRQ {:#04x} for context bank {} masked after {} \
                 consecutive deliveries with FSR == 0\n",
                self.name(),
                irq_num,
                cb_ndx,
                MAX_NO_FAULT_REARMS + 1
            );
        }
    }

    /// Adopts an already-enabled Stream Match Register Group and its associated Context Bank
    /// (if in translation mode) during early-init handoff.
    ///
    /// Adopting means leaving alone: the group and its bank keep what the bootloader wrote, for
    /// as long as the system runs (see the handoff loop in `init` for the intent).
    ///
    /// When adopting SMRG state, if the SMRG configuration references a context bank, one of two
    /// things may end up happening:
    ///
    /// 1) If the SMRG state references a context bank which has not yet been adopted, a new
    ///    `ContextBank` object will be created and adopted, and a new `SmmuV2Bti` object will be
    ///    created to hold the newly adopted SMRG and `ContextBank` objects. The existing SMRG and
    ///    `ContextBank` register state will be left as is. Internal bookkeeping will be updated to
    ///    match the pre-existing state.
    /// 2) If the SMRG state references a `ContextBank` which has already been adopted by a
    ///    different adopted SMRG, the newly adopted SMRG will be added to the existing `SmmuV2Bti`
    ///    which was created to contain the pre-existing SMRG(s)/`ContextBank` state.
    pub(super) fn adopt_smrg(
        &self,
        guard: &mut Pin<&mut SmmuV2LockGuard<'_>>,
        smrg_ndx: u32,
        reg_stream_ids: SmrValue,
    ) -> Result<(), Status> {
        // The index we are being given must be valid, the group must be already
        // enabled, and not currently in use according to our bookkeeping. At this
        // point in initialization, we should also be able to ASSERT all of these
        // things.
        debug_assert!(smrg_ndx < self.num_smrgs());
        debug_assert!(guard.available_smrgs().test_bit(smrg_ndx));
        debug_assert_ne!(Smr::read_at(&self.gr0_base(), smrg_ndx).valid(), 0);

        // Go over our existing BTIs. None of the stream IDs we are attempting to
        // claim should currently be in use by any of our active BTIs. If they are,
        // we have a problem as it implies that there are at least two SMRGs
        // configured to match one or more of the same stream ID, which is undefined
        // behavior for SMMUv2 hardware.
        //
        // Return an error; we will disable and lock down this specific SMRG (at
        // `smrg_ndx`) after we have finished adoption of the rest of the early-init
        // SMRGs.
        for bti in guard.bti_list().iter() {
            if bti.smr_intersects(reg_stream_ids) {
                return Err(Status::ALREADY_BOUND);
            }
        }

        // Create a new SMRG, and adopt its initial state from existing register state.
        let mut smrg = StreamMatchRegGroup::create_and_adopt(
            &self.controller_params(guard),
            smrg_ndx,
            reg_stream_ids,
        )?;

        // If this SMRG is in translation mode, go looking for an existing BTI
        // which is already using the same context bank as this SMRG. If we find one,
        // just add this SMRG to it. Otherwise, we'll need to create a new BTI.
        if smrg.mode() == S2crType::Translation {
            let mut found_bti: Option<RefPtr<SmmuV2Bti>> = None;
            for bti in guard.bti_list().iter() {
                if bti.cb_ndx() == smrg.cb_ndx() {
                    found_bti = Some(RefPtr::from_ref(bti));
                    break;
                }
            }
            if let Some(existing_bti) = found_bti {
                existing_bti.add_smrg(guard, smrg);
                return Ok(());
            }
        }

        // We didn't find an existing BTI using this context bank (or the SMRG is not in
        // translation mode). If the SMRG is in translation mode, adopt its context bank
        // as well, then create a new BTI in the Adopted state to hold these resources.
        let context_bank = if smrg.mode() == S2crType::Translation {
            match ContextBank::create_and_adopt(&self.controller_params(guard), smrg.cb_ndx()) {
                Ok(cb) => Some(cb),
                Err(err) => {
                    // An SMRG has to be disabled before it is dropped (its `Drop` asserts
                    // this), so a stream match which cannot be adopted is turned off here, not
                    // left for `lockdown`. In practice this path is an allocation failure
                    // during early init. What follows from disabling it now:
                    //
                    // 1) The SMR is cleared (VALID, MASK and ID zero) and the S2CR set to
                    //    Fault, so the stream stops translating through a context bank we
                    //    failed to adopt. The order is the one `lockdown` uses (stream matches
                    //    first, context banks after), and CR0 has already been written, so the
                    //    now-unmatched stream is handled as it will be after lockdown.
                    // 2) `lockdown` still finds this SMRG available and disables it again,
                    //    repeating the values written here. As the SMR no longer reads as
                    //    valid, `lockdown` skips its diagnostic reads (CBAR and SCTLR of the
                    //    context bank) and its log lines for this SMRG; our caller logs the
                    //    failure.
                    // 3) A later handoff stream ID which intersects this same SMR no longer
                    //    sees it as valid, so adoption is not attempted a second time. A failed
                    //    adoption always ends locked down, whatever the order of the handoff
                    //    list.
                    smrg.disable();
                    return Err(err);
                }
            }
        } else {
            None
        };

        let bti = SmmuV2Bti::create(self, guard, smrg, context_bank, BtiMode::Adopted)?;
        guard.as_mut().bti_list_mut().push_back(bti);
        Ok(())
    }
}

/// Stack-allocated buffer for formatting register dump tags and fault lines in `no_std`.
pub(crate) struct TagBuf {
    buf: [u8; 160],
    len: usize,
}

impl TagBuf {
    pub(crate) const fn new() -> Self {
        Self { buf: [0u8; 160], len: 0 }
    }

    pub(crate) fn clear(&mut self) {
        self.len = 0;
    }

    pub(crate) fn as_str(&self) -> &str {
        // SAFETY: `write_str` only appends valid UTF-8 bytes into `self.buf[..self.len]`.
        unsafe { core::str::from_utf8_unchecked(&self.buf[..self.len]) }
    }
}

impl core::fmt::Write for TagBuf {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let bytes = s.as_bytes();
        let avail = self.buf.len().saturating_sub(self.len);
        let mut to_copy = bytes.len().min(avail);
        while !s.is_char_boundary(to_copy) {
            to_copy -= 1;
        }
        self.buf[self.len..self.len + to_copy].copy_from_slice(&bytes[..to_copy]);
        self.len += to_copy;
        Ok(())
    }
}
