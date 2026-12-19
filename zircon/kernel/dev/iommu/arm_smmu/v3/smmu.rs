// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! ARM SMMUv3 controller implementation.

#[cfg(is_kernel)]
use core::convert::Infallible;
use core::ffi::c_void;
use core::pin::Pin;
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, Ordering};
use debug::dprintf;
use fbl::{
    DefaultObjectTag, DoublyLinkedList, DoublyLinkedListContainable, DoublyLinkedListNode,
    NameArray, Recyclable, RefPtr, TrackingSize, pin_make_ref_counted,
};
use kalloc::prelude::*;
#[cfg(is_kernel)]
use ksync::KMutexGuard;
use ksync::{KCell, KMutex, LockToken};
#[cfg(is_kernel)]
use pin_init::PinInit;
use pin_init::{pin_data, pinned_drop};
use zbi::{ArmSmmuV3Flags, DcfgArmSmmuV3Driver};
use zx_status::Status;

use crate::arm_smmu::common::env::SmmuWorker;
use crate::arm_smmu::common::irq::{IrqDef, configure_failure_hint};
use crate::arm_smmu::common::utils::{Bitmask128, BtiMode};
use crate::arm_smmu::common::{
    ArmSmmuMode, EscapedName, InterruptPolarity, InterruptTriggerMode, PAGE_SIZE_USIZE, SmmuEnv,
    SmmuRawMutex, SmmuRawSpinLock, ZX_RSRC_KIND_MMIO,
};
use crate::arm_smmu::v3::command_queue::CommandQueue;
use crate::arm_smmu::v3::context_descriptor::ContextDescriptor;
use crate::arm_smmu::v3::context_table::{ContextTable, MAX_CONTEXTS};
use crate::arm_smmu::v3::event_queue::{EVENTQ_MAX_LOG2SIZE, EventQueue};
use crate::arm_smmu::v3::registers::{
    Aidr, CR1_CACHE_WB, CR1_SH_INNER, CmdqCons, Cr0, Cr0Ack, Cr1, Cr2, EventqIrqCfg0,
    EventqIrqCfg1, EventqIrqCfg2, GBPA_ALLOCCFG_OVR, GBPA_SHCFG_NON_SHAREABLE,
    GBPA_SHCFG_USE_INCOMING, Gbpa, Gerror, GerrorIrqCfg0, GerrorIrqCfg1, GerrorIrqCfg2, GerrorN,
    IDR0_ST_LEVEL_LINEAR, IDR0_STALL_MODEL_BOTH, IDR0_STALL_MODEL_FORCED, IDR0_TTENDIAN_BIG_ONLY,
    IDR0_TTF_AARCH64, IRQ_CFG2_MEMATTR_DEVICE_NGNRNE, Idr0, Idr1, Idr3, Idr5, IrqCtrl, IrqCtrlAck,
    SMMU_V3_PAGE1_OFFSET, SMMU_V3_REG_FRAME_SIZE, SMMU_V3_REG_PAGE_SIZE, SmmuMmio, oas_bits,
};
use crate::arm_smmu::v3::smmu_bti::SmmuV3Bti;
use crate::arm_smmu::v3::stream_group::StreamGroup;
use crate::arm_smmu::v3::stream_table::StreamTable;
use crate::arm_smmu::v3::structures::{
    Cmd, EventRecord, STRTAB_SPLIT, SteDw1, event_code_to_string,
};
use crate::arm_smmu::v3::utils::{
    LogLimiter, MAX_STREAM_ID_BITS, MAX_STREAMS_PER_BTI, StreamIdSet, poll_until,
};

// Keep the layout of the configuration struct shared with C++ in sync; the C++ side asserts
// the same values in <dev/arm_smmu/init.h>.
zr::static_assert!(core::mem::size_of::<DcfgArmSmmuV3Driver>() == 168);
zr::static_assert!(core::mem::align_of::<DcfgArmSmmuV3Driver>() == 8);

pub use crate::arm_smmu::common::zx_iommu_desc_arm_smmu_t;

// Kernel mutexes cannot be constructed in a `const` context, so the singleton's mutex is
// constructed by an lk init hook.
#[cfg(is_kernel)]
#[ksync::guarded]
pub(crate) struct SmmuV3InstanceMutex {
    #[mutex]
    pub(crate) lock: ksync::KMutex<SmmuRawMutex>,
}

#[cfg(is_kernel)]
pub(crate) type SmmuV3InstanceLock = SmmuV3InstanceMutexLockClass;

#[cfg(is_kernel)]
static SMMU_V3_INSTANCE_LOCK: lazy_init::LazyInit<SmmuV3InstanceMutex, lazy_init::NoCheck> =
    lazy_init::LazyInit::uninit();

#[cfg(is_kernel)]
impl SmmuV3InstanceLock {
    #[inline]
    pub(crate) fn get() -> &'static ksync::KMutex<Self, SmmuRawMutex> {
        // SAFETY: `SMMU_V3_INSTANCE_LOCK` is initialized at `LK_INIT_LEVEL_EARLIEST` before
        // `SmmuV3InstanceLock` can be accessed.
        &unsafe { SMMU_V3_INSTANCE_LOCK.get_unchecked() }.lock
    }

    #[inline]
    pub(crate) fn lock() -> impl PinInit<KMutexGuard<'static, Self, SmmuRawMutex>, Infallible> {
        Self::get().lock()
    }
}

#[cfg(is_kernel)]
fn smmu_v3_instance_lock_init(_level: init::LkInitLevel) {
    // SAFETY: lk init hooks run once during single-threaded early boot before `SmmuV3InstanceLock`
    // can be accessed.
    unsafe {
        let Ok(()) = Pin::static_ref(&SMMU_V3_INSTANCE_LOCK)
            .init_pin(pin_init::pin_init!(SmmuV3InstanceMutex { lock <- ksync::KMutex::init() }));
    }
}
#[cfg(is_kernel)]
init::lk_init_hook!(
    smmu_v3_instance_lock,
    smmu_v3_instance_lock_init,
    init::LK_INIT_LEVEL_EARLIEST
);

#[cfg(not(is_kernel))]
ksync::declare_singleton_lock!(pub(crate) SmmuV3InstanceLock, SmmuRawMutex);

pub(crate) struct GlobalInstanceList {
    initialized: core::cell::UnsafeCell<bool>,
    inner: core::cell::UnsafeCell<
        core::mem::MaybeUninit<DoublyLinkedList<RefPtr<SmmuV3>, DefaultObjectTag, TrackingSize>>,
    >,
}

// SAFETY: Access to `GlobalInstanceList` is synchronized via `SmmuV3InstanceLock`.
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
        _token: &'a mut LockToken<'_, SmmuV3InstanceLock>,
    ) -> Pin<&'a mut DoublyLinkedList<RefPtr<SmmuV3>, DefaultObjectTag, TrackingSize>> {
        // SAFETY: Synchronized by the mutable `LockToken` for `SmmuV3InstanceLock`, which stays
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

/// Bounded spin budget for each register acknowledgment during [`SmmuV3::quiesce_for_reboot`].
/// Pure spin (no sleeping, no panics) so it is safe from `platform_specific_halt` / panic reboot.
pub(crate) const REBOOT_QUIESCE_TIMEOUT_NS: i64 = 10_000_000;

/// Safety iteration cap for [`spin_until_bounded`] in case the boot clock is stuck during a
/// panic.
pub(crate) const REBOOT_QUIESCE_MAX_ITERS: u32 = 1_000_000;

/// Packed [`RebootNode::state`] bit: node is currently owned by a live `SmmuV3` instance.
const REBOOT_SLOT_CLAIMED: u64 = 1 << 32;
/// Packed [`RebootNode::state`] bit: instance MMIO is currently known-powered and driven by this
/// driver (`quiesce_for_reboot` atomically clears this bit before touching MMIO).
const REBOOT_SLOT_LIVE: u64 = 1 << 33;

#[inline]
const fn pack_reboot_state(claimed: bool, mmio_live: bool, reboot_gbpa: u32) -> u64 {
    (reboot_gbpa as u64)
        | if claimed { REBOOT_SLOT_CLAIMED } else { 0 }
        | if mmio_live { REBOOT_SLOT_LIVE } else { 0 }
}

/// One entry in [`REBOOT_HEAD`], read lock-free during `platform_specific_halt`.
///
/// Nodes are allocated on demand via [`kalloc::Box::into_raw`] and never freed. `page0_vaddr` is
/// immutable once published; `teardown()` clears `state` to `0` so a later instance at the same
/// `page0_vaddr` can reuse the slot without freeing memory or tearing fields across instances
/// during lock-free traversal.
struct RebootNode {
    /// Mapped virtual base of Page 0; immutable once published in [`REBOOT_HEAD`].
    page0_vaddr: usize,
    /// Packed state: bits `31:0` hold target `SMMU_GBPA` (with `Update == 0`), bit 32 is
    /// [`REBOOT_SLOT_CLAIMED`], and bit 33 is [`REBOOT_SLOT_LIVE`]. `0` means unclaimed.
    state: AtomicU64,
    /// Next node in the prepend-only [`REBOOT_HEAD`] list; immutable once published.
    next: AtomicPtr<RebootNode>,
}

/// Head of the lock-free prepend-only registry of active SMMUv3 instances for
/// [`SmmuV3::quiesce_for_reboot`].
///
/// `INSTANCES` is guarded by `SmmuV3InstanceLock` (a mutex), which cannot be acquired from
/// `platform_specific_halt` or panic reboot, and does not contain an instance that panics
/// mid-`init`. This lock-free list lets the reboot path skip unpowered or disabled instances and
/// quiesce every live instance without taking any lock or imposing a fixed instance cap.
static REBOOT_HEAD: AtomicPtr<RebootNode> = AtomicPtr::new(core::ptr::null_mut());

/// [`REBOOT_STATE`] sentinel: warm-reboot quiesce has not started.
const REBOOT_IDLE: u32 = u32::MAX;
/// [`REBOOT_STATE`] sentinel: warm-reboot quiesce has finished.
const REBOOT_DONE: u32 = u32::MAX - 1;
/// Global warm-reboot quiesce gate. Any value other than [`REBOOT_IDLE`] or [`REBOOT_DONE`] is
/// the owning CPU number currently running [`SmmuV3::quiesce_for_reboot`].
///
/// Coordinates [`SmmuV3::quiesce_for_reboot`] against concurrent callers (preventing a peer CPU
/// from entering `power_reboot` early while letting same-CPU fault re-entry continue across
/// remaining SMMUs) and against `init`, `prepare_power_off`, and `reinit_after_power_on`.
static REBOOT_STATE: AtomicU32 = AtomicU32::new(REBOOT_IDLE);

/// Pure-spin bounded poll with injected clock and yield callbacks (testable counterpart of
/// [`spin_until_bounded`]). Never blocks, never sleeps, and never panics on timeout.
pub(crate) fn spin_until_bounded_with(
    mut done: impl FnMut() -> bool,
    mut now_ns: impl FnMut() -> i64,
    mut yield_cpu: impl FnMut(),
) -> bool {
    if done() {
        return true;
    }
    let start = now_ns();
    for _ in 0..REBOOT_QUIESCE_MAX_ITERS {
        let elapsed = now_ns().saturating_sub(start);
        if done() {
            return true;
        }
        if elapsed >= REBOOT_QUIESCE_TIMEOUT_NS {
            return false;
        }
        yield_cpu();
    }
    done()
}

/// Pure-spin bounded poll used by [`SmmuV3::quiesce_for_reboot`]. Uses boot time (never pauses
/// during suspend or spins on monotonic-modifier transitions), never blocks, never sleeps, and
/// never panics on timeout.
fn spin_until_bounded(done: impl FnMut() -> bool) -> bool {
    spin_until_bounded_with(done, SmmuEnv::boot_ns, SmmuEnv::yield_cpu)
}

/// Number of interrupt vectors an SMMUv3 instance uses: event queue and global error.
const NUM_IRQS: usize = 2;
/// [`IrqVector::sources`] bit: the vector signals the event queue.
const IRQ_SOURCE_EVENTQ: u32 = 1 << 0;
/// [`IrqVector::sources`] bit: the vector signals global errors.
const IRQ_SOURCE_GERROR: u32 = 1 << 1;

/// Number of event records the interrupt handler can hold for the event worker. When the handler
/// finds this many waiting it stops taking records out of the hardware's queue and masks the
/// interrupt until the worker has caught up, which bounds the time spent at interrupt level
/// whatever a device does.
pub(crate) const EVENT_RING_SIZE: usize = 32;

/// Maximum number of `EVENT_RING_SIZE` batches (`4 * 32 = 128` records, one full `EVENTQ` page)
/// drained in a single `event_worker` DPC turn before yielding back to `QueueType::General`.
pub(super) const MAX_BATCHES_PER_DPC_TURN: usize = 4;

const _: () = assert!(MAX_BATCHES_PER_DPC_TURN * EVENT_RING_SIZE == 1 << EVENTQ_MAX_LOG2SIZE);

/// Whether the hardware has power, as far as the driver has been told, and whether the driver
/// has ever looked at it.
///
/// While the state is not `On`, nothing in the driver touches a register: commands are dropped
/// (`issue_cmds`), the interrupt handlers and the event worker return at once, and the console
/// refuses to dump. BTIs keep working, in memory alone. That is sound because the hardware is
/// either without power or disabled with `SMMU_GBPA.ABORT` set, so it reads nothing of ours, and
/// because `reinit_after_power_on` empties every cache before it enables translation again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PowerState {
    /// Off since boot. The ID registers have never been read, so what the driver believes of
    /// the hardware's capabilities is provisional (`HwCaps::provisional`).
    NotProbed,
    /// Off, or about to be. The driver has seen the hardware before.
    Off,
    /// Powered, programmed and (unless the instance is in disabled mode) translating.
    On,
}

/// The ID registers of an instance, as read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct IdRegs {
    pub(crate) idr0: u32,
    pub(crate) idr1: u32,
    pub(crate) idr3: u32,
    pub(crate) idr5: u32,
    pub(crate) aidr: u32,
}

impl IdRegs {
    fn read(page0: &SmmuMmio) -> Self {
        Self {
            idr0: Idr0::read_from(page0).reg_value(),
            idr1: Idr1::read_from(page0).reg_value(),
            idr3: Idr3::read_from(page0).reg_value(),
            idr5: Idr5::read_from(page0).reg_value(),
            aidr: Aidr::read_from(page0).reg_value(),
        }
    }

    #[inline]
    fn idr0(&self) -> Idr0 {
        Idr0::from_value(self.idr0)
    }

    #[inline]
    fn idr1(&self) -> Idr1 {
        Idr1::from_value(self.idr1)
    }

    #[inline]
    fn idr3(&self) -> Idr3 {
        Idr3::from_value(self.idr3)
    }

    #[inline]
    fn idr5(&self) -> Idr5 {
        Idr5::from_value(self.idr5)
    }

    #[inline]
    fn aidr(&self) -> Aidr {
        Aidr::from_value(self.aidr)
    }
}

/// What the rest of the driver needs to know of the hardware's capabilities.
///
/// For an instance which is off at boot these start out provisional and are replaced, once, when
/// the instance is first powered (`SmmuV3::probe_first`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HwCaps {
    /// Number of StreamID bits a BTI may name, and the stream table covers.
    pub(crate) sid_bits: u32,
    /// The output address size configured in every context descriptor (`CD.IPS`).
    pub(crate) ips: u32,
    /// `SMMU_IDR0.ASID16`.
    pub(crate) asid16: bool,
    /// `SMMU_IDR3.RIL`.
    pub(crate) range_inval: bool,
    /// Whether callers are told that every stream is forced to unprivileged. See
    /// `SmmuV3::forces_unprivileged`.
    pub(crate) forces_unprivileged: bool,
}

/// `CD.IPS` for 48-bit output addresses, the most our translation tables hold.
const IPS_48_BITS: u32 = 5;

zr::static_assert!(MAX_STREAM_ID_BITS <= 0x3f);
zr::static_assert!(IPS_48_BITS <= 0x7);

impl HwCaps {
    // What the ID registers say, limited to what the driver uses.
    fn from_ids(ids: &IdRegs) -> Self {
        Self {
            // The stream table covers as many stream ID bits as the hardware has, up to our
            // own limit. Translation tables hold 48-bit output addresses, so that is the most
            // we configure, whatever the hardware could do.
            sid_bits: ids.idr1().sidsize().min(MAX_STREAM_ID_BITS),
            ips: ids.idr5().oas().min(IPS_48_BITS),
            asid16: ids.idr0().asid16() != 0,
            range_inval: ids.idr3().ril() != 0,
            forces_unprivileged: ids.idr1().attr_perms_ovr() != 0,
        }
    }

    /// What is assumed of hardware which cannot be looked at yet.
    ///
    /// Each value is chosen so that being wrong is safe. The two which callers can see are
    /// taken from `expected`, if the boot data gave them: without them, any StreamID the driver
    /// could ever support is accepted, and a pin which only hardware with
    /// `SMMU_IDR1.ATTR_PERMS_OVR` can enforce is refused. The others are put right before the
    /// hardware is enabled, and nothing outside the driver can tell: 8-bit ASIDs and per-page
    /// invalidation work on every SMMUv3.
    pub(crate) fn provisional(expected: ExpectedCaps) -> Self {
        Self {
            sid_bits: expected.sid_bits.unwrap_or(MAX_STREAM_ID_BITS).min(MAX_STREAM_ID_BITS),
            ips: IPS_48_BITS,
            asid16: false,
            range_inval: false,
            forces_unprivileged: expected.attr_perms_ovr.unwrap_or(false),
        }
    }

    pub(crate) const fn pack(self) -> u32 {
        debug_assert!(self.sid_bits <= 0x3f);
        debug_assert!(self.ips <= 0x7);
        self.sid_bits
            | (self.ips << 6)
            | ((self.asid16 as u32) << 9)
            | ((self.range_inval as u32) << 10)
            | ((self.forces_unprivileged as u32) << 11)
    }

    pub(crate) const fn unpack(v: u32) -> Self {
        Self {
            sid_bits: v & 0x3f,
            ips: (v >> 6) & 0x7,
            asid16: (v & (1 << 9)) != 0,
            range_inval: (v & (1 << 10)) != 0,
            forces_unprivileged: (v & (1 << 11)) != 0,
        }
    }
}

/// Capabilities the boot data says an instance will have (`ArmSmmuV3Flags::EXPECTED_*`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ExpectedCaps {
    /// `SMMU_IDR1.SIDSIZE`.
    pub(crate) sid_bits: Option<u32>,
    /// `SMMU_IDR1.ATTR_PERMS_OVR`.
    pub(crate) attr_perms_ovr: Option<bool>,
}

impl ExpectedCaps {
    pub(crate) fn from_zbi(config: &DcfgArmSmmuV3Driver) -> Self {
        let flag = |bit: ArmSmmuV3Flags| config.flags.contains(bit);
        Self {
            sid_bits: flag(ArmSmmuV3Flags::EXPECTED_STREAM_ID_BITS_VALID)
                .then_some(config.expected_stream_id_bits as u32),
            attr_perms_ovr: flag(ArmSmmuV3Flags::EXPECTED_ATTR_PERMS_OVR_VALID)
                .then_some(flag(ArmSmmuV3Flags::EXPECTED_ATTR_PERMS_OVR)),
        }
    }
}

/// How the hardware compares with what the boot data said it would be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExpectedMatch {
    /// As expected.
    Equal,
    /// The hardware can do more. The expected value stays the driver's limit, so that what
    /// callers see does not change when the hardware is first powered.
    HardwareBetter,
    /// The hardware can do less. Callers may already hold BTIs or pins which it cannot honor.
    HardwareWorse,
}

/// Compares the expected number of StreamID bits with `SMMU_IDR1.SIDSIZE`.
///
/// Both are first limited to what the driver supports: that is all callers were ever offered
/// of the promise, and all that is used of the hardware. A promise of 20 bits kept by hardware
/// with 18 is a promise kept.
pub(crate) fn compare_expected_sid_bits(expected: u32, hw_sidsize: u32) -> ExpectedMatch {
    let (expected, hw_sidsize) =
        (expected.min(MAX_STREAM_ID_BITS), hw_sidsize.min(MAX_STREAM_ID_BITS));
    match hw_sidsize.cmp(&expected) {
        core::cmp::Ordering::Equal => ExpectedMatch::Equal,
        core::cmp::Ordering::Greater => ExpectedMatch::HardwareBetter,
        core::cmp::Ordering::Less => ExpectedMatch::HardwareWorse,
    }
}

/// How the ID registers read after a power cycle differ from how they read before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IdsDifference {
    /// They do not.
    None,
    /// Only in `SMMU_IDR0.STALL_MODEL`, the one field which is not fixed silicon: it reads
    /// differently while `SMMU_S_CR0.NSSTALLD` is set (section 3.12), and `SMMU_S_CR0` is lost
    /// with the power like everything else.
    StallModelOnly,
    /// In something else.
    Other,
}

/// Compares the ID registers read after a power cycle with those cached before it.
pub(crate) fn compare_id_regs(cached: &IdRegs, now: &IdRegs) -> IdsDifference {
    if cached == now {
        return IdsDifference::None;
    }
    let mut same_stall = *now;
    let mut idr0 = now.idr0();
    idr0.set_stall_model(cached.idr0().stall_model());
    same_stall.idr0 = idr0.reg_value();
    if same_stall == *cached { IdsDifference::StallModelOnly } else { IdsDifference::Other }
}

/// Compares an expected capability flag with the hardware's.
pub(crate) fn compare_expected_flag(expected: bool, hw: bool) -> ExpectedMatch {
    match (expected, hw) {
        (true, false) => ExpectedMatch::HardwareWorse,
        (false, true) => ExpectedMatch::HardwareBetter,
        _ => ExpectedMatch::Equal,
    }
}

/// What `SMMU_GBPA` is made to say about transactions which arrive while the SMMU is disabled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GbpaPolicy {
    /// Abort them all.
    Abort,
    /// Let them bypass, with whatever attributes the bootloader configured. Only while the SMMU
    /// is being set up at boot, and only if a handoff device is running.
    BypassForHandoff,
}

/// The cookie registered with the interrupt controller for one interrupt vector: which SMMU the
/// vector belongs to, and which of the SMMU's interrupt sources it signals.
///
/// Like SMMUv2's `IrqCookie`, this is kept outside the vector table guarded by `irq_lock` so that
/// the interrupt thunk can read it without the lock.
#[derive(Clone, Copy, Default)]
pub(crate) struct IrqCookie {
    smmu: *const SmmuV3,
    sources: u32,
}

/// Interrupt vector state.
#[derive(Clone, Copy, Default)]
pub(crate) struct IrqVector {
    pub(crate) irq_def: IrqDef,
    /// Which interrupt sources this vector signals (`IRQ_SOURCE_*`), or zero if unused.
    pub(crate) sources: u32,
    pub(crate) registered: bool,
}

/// Boot-time immutable configuration, written during `SmmuV3::init`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SmmuInitState {
    /// Stashed debug name formatted during initialization.
    name: NameArray<32>,
    /// Operating mode determined during init from boot options.
    pub(crate) op_mode: ArmSmmuMode,
    /// Register Page 0 and Page 1.
    pub(in crate::arm_smmu) page0: SmmuMmio,
    pub(in crate::arm_smmu) page1: SmmuMmio,
    /// The instance had no power when the kernel was entered (`ArmSmmuV3Flags::OFF_AT_BOOT`).
    pub(crate) off_at_boot: bool,
    /// Deliver eventq and gerror interrupts via SMMUv3 MSIs (`ArmSmmuV3Flags::MSI_IRQ`) targeting
    /// `msi_doorbell_paddr` (`GICD_SETSPI_NSR`). Captured once in `init_software` when
    /// `msi_irq && op_mode != Disabled` and validated in `init_vectors` / `check_supported`.
    pub(crate) msi_irq: bool,
    pub(crate) msi_doorbell_paddr: Option<u64>,
    /// What the boot data said of the hardware's capabilities.
    pub(crate) expected: ExpectedCaps,
}

/// An implementation of an `Iommu` based on the ARM SMMUv3 specification:
/// "Arm System Memory Management Unit Architecture Specification - SMMU architecture version 3"
/// Document ID: ARM IHI 0070H.a.
#[ksync::guarded]
#[fbl::ref_counted]
#[pin_data(PinnedDrop)]
#[derive(Recyclable)]
#[repr(C)]
pub struct SmmuV3 {
    #[pin]
    pub(crate) list_node: DoublyLinkedListNode<SmmuV3>,
    phys_reg_base: u64,
    init_state: core::cell::UnsafeCell<SmmuInitState>,
    /// A packed `HwCaps`. Written under `lock`: once in `init()`, and once more for an instance
    /// which was off at boot, when it is first powered. Read without a lock.
    caps: AtomicU32,
    /// The cookies registered with the interrupt controller, one per entry of `irqs`. Like
    /// `init_state`, these are written once in `init()`, before any handler is registered, and
    /// are immutable from then on.
    irq_cookies: core::cell::UnsafeCell<[IrqCookie; NUM_IRQS]>,

    /// Serializes `prepare_power_off`, `reinit_after_power_on`, `init` and `teardown`. Taken
    /// before every other lock of this SMMU, and by nothing a BTI's holder can call.
    #[mutex]
    pub(crate) power_lock: KMutex<SmmuRawMutex>,
    #[guarded_by(power_lock)]
    pub(crate) power_state: PowerState,
    /// Node in [`REBOOT_HEAD`], or `None` if not registered (disabled mode, not yet registered, or
    /// torn down).
    #[guarded_by(power_lock)]
    reboot_node: Option<&'static RebootNode>,
    /// Whether the hardware resetting to bypass has been remarked on. See
    /// `reinit_after_power_on`.
    #[guarded_by(power_lock)]
    pub(crate) reset_bypass_logged: bool,
    /// Whether a request to re-initialize an instance which is on has been remarked on.
    #[guarded_by(power_lock)]
    pub(crate) reinit_while_on_logged: bool,

    /// Serializes `process_events` / `drain_events_bounded` across `event_worker`,
    /// `SmmuV3Bti::release_quarantine`, `shutdown_bti`, and `prepare_power_off` so event batches
    /// are drained and dispatched in order and never race with quarantine release or power
    /// transitions. Ordered after `power_lock` and before `lock`.
    #[mutex]
    pub(crate) event_lock: KMutex<SmmuRawMutex>,
    // Limits the logging of events for streams which no BTI owns. See `dispatch_event`.
    #[guarded_by(event_lock)]
    pub(crate) unowned_event_log: LogLimiter,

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
    pub(crate) bti_list: DoublyLinkedList<RefPtr<SmmuV3Bti>, DefaultObjectTag, TrackingSize>,
    /// The stream table and the pool of context descriptors. This SMMU owns every page of both
    /// for its whole life; BTIs hold `StreamGroup` and `ContextDescriptor` handles which point
    /// into them.
    #[guarded_by(lock)]
    pub(crate) stream_table: StreamTable,
    #[guarded_by(lock)]
    pub(crate) context_table: ContextTable,
    /// Which context descriptor slots are still available for allocation (1 means available, 0
    /// means currently in use). The slot index also determines the ASID.
    #[guarded_by(lock)]
    pub(crate) available_ctxs: Bitmask128,
    // The ID registers as they were when the hardware was first looked at.
    #[guarded_by(lock)]
    pub(crate) id_regs: Option<IdRegs>,

    #[mutex]
    pub(crate) irq_lock: KMutex<SmmuRawSpinLock>,
    #[guarded_by(irq_lock)]
    pub(crate) irqs: [IrqVector; NUM_IRQS],
    #[guarded_by(irq_lock)]
    pub(crate) event_queue: EventQueue,
    /// Event records the interrupt handler has taken out of the queue for the event worker, which
    /// does everything else with them: an interrupt handler cannot wait for the command queue.
    #[guarded_by(irq_lock)]
    pub(crate) event_ring: [EventRecord; EVENT_RING_SIZE],
    #[guarded_by(irq_lock)]
    pub(crate) event_ring_len: usize,
    /// The hardware reported records lost to a full queue, and the worker has yet to say so.
    #[guarded_by(irq_lock)]
    pub(crate) event_overflowed: bool,
    /// The handler masked the event queue interrupt because the ring was full; the worker
    /// unmasks it once the queue is empty.
    #[guarded_by(irq_lock)]
    pub(crate) eventq_masked: bool,
    // Whether the interrupt handlers and the event worker may touch the hardware. Written by
    // the power transitions, with `cmdq_lock` held as well. Like `hw_live` it is set while the
    // hardware is in use and clear while it is not, but the two do not change together:
    // `bring_up` sets this one first, and `prepare_power_off` clears `hw_live` first.
    #[guarded_by(irq_lock)]
    pub(crate) irq_live: bool,

    /// The command queue. `cmdq_lock` is a mutex held for a whole batch including the wait for
    /// its `CMD_SYNC`, which may sleep. It is taken with `SmmuV3Bti::lock` held, only ever from
    /// thread context. A power transition holds it for every register write it makes, and takes
    /// `irq_lock` inside it, never waiting on the hardware while it has it: to write `irq_live`,
    /// to mask or unmask the interrupt lines with that, and to program the event queue or count
    /// what is left in it. Nothing else takes the two together.
    #[mutex]
    pub(crate) cmdq_lock: KMutex<SmmuRawMutex>,
    #[guarded_by(cmdq_lock)]
    pub(crate) cmdq: CommandQueue,
    // Whether commands may be issued: the hardware has power and its command queue is up.
    // Written by the power transitions. See `PowerState`.
    #[guarded_by(cmdq_lock)]
    pub(crate) hw_live: bool,

    /// Schedules `event_worker_thunk` onto Zircon's `QueueType::General` DPC queue when the event
    /// queue interrupt handler asks.
    #[pin]
    pub(crate) event_worker: SmmuWorker,
}

// Manual implementation because `#[pin_data]` copies field attributes onto its internal
// projection struct literal, where derive helper attributes like `#[dll_node]` are rejected.
impl DoublyLinkedListContainable<Self> for SmmuV3 {
    #[inline]
    fn get_node(&self) -> &DoublyLinkedListNode<Self> {
        &self.list_node
    }
}

// SAFETY: Mutable fields of `SmmuV3` are either initialized once in `init()` before publication or
// synchronized by `power_lock`, `event_lock`, `lock`, `irq_lock`, `cmdq_lock`, or
// `SmmuV3InstanceLock`.
unsafe impl Send for SmmuV3 {}
// SAFETY: Shared access to `SmmuV3` synchronizes mutable state via `power_lock`, `event_lock`,
// `lock`, `irq_lock`, `cmdq_lock`, or `SmmuV3InstanceLock`.
unsafe impl Sync for SmmuV3 {}

#[pinned_drop]
impl PinnedDrop for SmmuV3 {
    fn drop(mut self: Pin<&mut Self>) {
        // By the time that we destruct, all of our interrupts should be unregistered, our reboot
        // slot cleared, and the hardware disabled: we are about to free the memory it reads.
        // Assert this.
        {
            let this = self.as_ref().get_ref();
            ksync::lock!(let power_guard = this.lock_power_lock());
            assert!(power_guard.reboot_node().is_none());
        }
        {
            let this = self.as_ref().get_ref();
            ksync::lock!(let irq_guard = this.lock_irq_lock());
            for vec in irq_guard.irqs().iter() {
                assert!(!vec.registered);
            }
            assert!(!*irq_guard.irq_live());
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
        }
    }
}

/// # Safety
///
/// `arg` must point to a valid, pinned `SmmuV3` instance that remains alive until its
/// `event_worker` has stopped.
unsafe extern "C" fn event_worker_thunk(arg: *const c_void) {
    // SAFETY: `arg` is the `SmmuV3` which started the worker in `init`, and which stops it in
    // `teardown` before it can be dropped.
    let smmu = unsafe { &*arg.cast::<SmmuV3>() };
    smmu.drain_events_bounded();
}

extern "C" fn irq_thunk(cookie: *mut c_void) {
    // SAFETY: `cookie` was registered in `register_irqs` pointing to an `IrqCookie` in
    // `SmmuV3::irq_cookies`, which is never written after `init()` and which lives, along with the
    // `SmmuV3` it points to, until after `unregister_interrupts` completes.
    unsafe {
        let cookie = &*cookie.cast_const().cast::<IrqCookie>();
        (*cookie.smmu).handle_irq(cookie.sources);
    }
}

impl SmmuV3 {
    /// Formats the debug name of the instance at `phys_reg_base`.
    fn format_smmu_name(phys_reg_base: u64) -> NameArray<32> {
        // The name has at least 8 lowercase hex digits, or more if `phys_reg_base > 0xffff_ffff`.
        NameArray::from_fmt(format_args!("SMMUv3@0x{phys_reg_base:08x}"))
    }

    #[inline]
    pub(crate) fn init_state(&self) -> &SmmuInitState {
        // SAFETY: `init_state` is only mutated inside `init()`, before `self` is published to
        // `INSTANCES` or any interrupt handler is registered, and is fixed once `init()` returns.
        unsafe { &*self.init_state.get() }
    }

    // Returns what the driver currently believes of the hardware's capabilities.
    #[inline]
    fn caps(&self) -> HwCaps {
        HwCaps::unpack(self.caps.load(Ordering::Acquire))
    }

    /// Returns the human-readable instance name (e.g. `"SMMUv3@0x09050000"`).
    #[inline]
    pub fn name(&self) -> &str {
        self.init_state().name.as_str().unwrap_or("")
    }

    /// Returns the physical base address of this SMMU's register frame.
    #[inline]
    pub fn phys_reg_base(&self) -> u64 {
        self.phys_reg_base
    }

    /// Returns the global operating mode of this SMMU instance.
    #[inline]
    pub fn op_mode(&self) -> ArmSmmuMode {
        self.init_state().op_mode
    }

    /// Returns the number of StreamID bits this SMMU's stream table covers. A BTI ID with a bit
    /// set at or above this is invalid.
    #[inline]
    pub fn sid_bits(&self) -> u32 {
        self.caps().sid_bits
    }

    /// Returns `true` if the hardware implements 16-bit ASIDs (`SMMU_IDR0.ASID16`).
    #[inline]
    pub fn asid16(&self) -> bool {
        self.caps().asid16
    }

    /// Returns `true` if the hardware implements range-based TLB invalidation commands
    /// (`SMMU_IDR3.RIL`).
    #[inline]
    pub fn range_inval(&self) -> bool {
        self.caps().range_inval
    }

    /// Returns `true` if every stream is forced to unprivileged (`SMMU_IDR1.ATTR_PERMS_OVR`).
    /// If not, a transaction keeps the privilege its device presents, and a mapping which
    /// denies unprivileged reads does not deny a privileged one.
    ///
    /// For an instance which has not been powered yet this is what the boot data expects of
    /// it, or `false` if the boot data does not say.
    #[inline]
    pub fn forces_unprivileged(&self) -> bool {
        self.caps().forces_unprivileged
    }

    /// Returns the MMIO handle for register Page 0.
    #[inline]
    pub(in crate::arm_smmu) fn page0(&self) -> SmmuMmio {
        self.init_state().page0
    }

    /// Returns the MMIO handle for register Page 1.
    #[inline]
    pub(in crate::arm_smmu) fn page1(&self) -> SmmuMmio {
        self.init_state().page1
    }

    fn find_instance(
        token: &mut LockToken<'_, SmmuV3InstanceLock>,
        phys_reg_base: u64,
    ) -> Option<RefPtr<Self>> {
        for smmu in INSTANCES.get_mut(token).iter() {
            if smmu.phys_reg_base == phys_reg_base {
                return Some(RefPtr::from_ref(smmu));
            }
        }
        None
    }

    /// Looks up a registered `SmmuV3` instance by its physical MMIO base address.
    pub fn find_by_phys_base(phys_reg_base: u64) -> Option<RefPtr<Self>> {
        ksync::lock!(let mut instance_guard = SmmuV3InstanceLock::lock());
        Self::find_instance(instance_guard.as_mut().token_mut(), phys_reg_base)
    }

    /// Creates, initializes, and registers a new `SmmuV3` instance from a ZBI driver config.
    ///
    /// # Safety
    ///
    /// - In kernel builds, `LK_INIT_LEVEL_EARLIEST` init hooks must have run before calling this
    ///   function so that the global `SmmuV3InstanceLock` is initialized.
    /// - `config.mmio_phys` must describe a genuine Arm SMMUv3 Non-secure register frame (two
    ///   contiguous 64 KiB pages: Page 0 and Page 1).
    pub unsafe fn create(config: &DcfgArmSmmuV3Driver) -> Result<RefPtr<Self>, Status> {
        // Reject entries with unknown flags or invalid/inactive expected capability fields before
        // touching any registers: an unrecognized flag or field may describe a power or access
        // constraint this kernel does not understand.
        let sid_bits_valid = config.flags.contains(ArmSmmuV3Flags::EXPECTED_STREAM_ID_BITS_VALID);
        let attr_perms_ovr_valid =
            config.flags.contains(ArmSmmuV3Flags::EXPECTED_ATTR_PERMS_OVR_VALID);
        let bad_sid_bits = if sid_bits_valid {
            config.expected_stream_id_bits > 32
        } else {
            config.expected_stream_id_bits != 0
        };
        let bad_attr_perms_ovr =
            !attr_perms_ovr_valid && config.flags.contains(ArmSmmuV3Flags::EXPECTED_ATTR_PERMS_OVR);
        if (config.flags.bits() & !ArmSmmuV3Flags::all().bits()) != 0
            || bad_sid_bits
            || bad_attr_perms_ovr
        {
            dprintf!(
                INFO,
                "SMMUv3 @ {:#010x} : invalid ZBI flags ({:#010x}) or expected_stream_id_bits ({})\n",
                config.mmio_phys,
                config.flags.bits(),
                config.expected_stream_id_bits,
            );
            return Err(Status::INVALID_ARGS);
        }
        // It is an error to attempt to create an SMMU instance with registers which
        // have already been used.
        let (instance, schedule_event_worker) = {
            ksync::lock!(let mut instance_guard = SmmuV3InstanceLock::lock());
            if Self::find_instance(instance_guard.as_mut().token_mut(), config.mmio_phys).is_some()
            {
                return Err(Status::ALREADY_BOUND);
            }

            // Looks like this is a new instance. Allocate an instance, then attempt to
            // initialize it. If we succeed, add the instance to the global list.
            let instance = pin_make_ref_counted!(SmmuV3 {
                list_node: DoublyLinkedListNode::new(),
                phys_reg_base: config.mmio_phys,
                init_state: core::cell::UnsafeCell::new(SmmuInitState::default()),
                caps: AtomicU32::new(0),
                power_lock <- KMutex::init(),
                power_state: KCell::new(PowerState::NotProbed),
                reboot_node: KCell::new(None),
                reset_bypass_logged: KCell::new(false),
                reinit_while_on_logged: KCell::new(false),
                irq_cookies: core::cell::UnsafeCell::new([IrqCookie::default(); NUM_IRQS]),
                event_lock <- KMutex::init(),
                unowned_event_log: KCell::new(LogLimiter::new()),
                lock <- KMutex::init(),
                user_mode_bound: KCell::new(false),
                bti_list <- KCell::pin_init(DoublyLinkedList::new()),
                stream_table: KCell::new(StreamTable::new()),
                context_table: KCell::new(ContextTable::new()),
                available_ctxs: KCell::new(Bitmask128::new()),
                id_regs: KCell::new(None),
                irq_lock <- KMutex::init(),
                irqs: KCell::new([IrqVector::default(); NUM_IRQS]),
                event_queue: KCell::new(EventQueue::new()),
                event_ring: KCell::new([EventRecord::default(); EVENT_RING_SIZE]),
                event_ring_len: KCell::new(0),
                event_overflowed: KCell::new(false),
                eventq_masked: KCell::new(false),
                irq_live: KCell::new(false),
                cmdq_lock <- KMutex::init(),
                cmdq: KCell::new(CommandQueue::new()),
                hw_live: KCell::new(false),
                event_worker <- SmmuWorker::init(),
            })
            .map_err(|_| Status::NO_MEMORY)?;

            let schedule_event_worker = match instance.init(config) {
                Ok(schedule) => schedule,
                Err(status) => {
                    // Give back whatever `init` set up before it failed.
                    instance.teardown();
                    return Err(status);
                }
            };
            INSTANCES.get_mut(instance_guard.as_mut().token_mut()).push_back(instance.clone());
            (instance, schedule_event_worker)
        };
        if schedule_event_worker {
            // The event queue's interrupt is raised when the queue stops being empty. A record
            // written between the queue being enabled and its interrupt being enabled raised none,
            // and with it sitting there no later record would either. Schedule once lock-free.
            instance.event_worker.schedule();
        }
        Ok(instance)
    }

    /// Looks up and binds an `SmmuV3` instance matching `desc` (a [`zx_iommu_desc_arm_smmu_t`]).
    ///
    /// Returns `Ok(Some(smmu))` when the SMMU is in `Passthru` or `Enforced` mode, or `Ok(None)`
    /// when the global or per-instance SMMU mode is `Disabled` (indicating the caller should
    /// substitute a `StubIommu`).
    pub fn fetch(desc: &[u8]) -> Result<Option<RefPtr<Self>>, Status> {
        // Check our parameters, then go looking for an instance which was created
        // during kernel startup which has not already been bound by user-mode.
        let Ok(bytes) = <[u8; core::mem::size_of::<zx_iommu_desc_arm_smmu_t>()]>::try_from(desc)
        else {
            dprintf!(INFO, "Bad desc when fetching SMMUv3 ({:p}, {})\n", desc.as_ptr(), desc.len());
            return Err(Status::INVALID_ARGS);
        };
        let register_base = u64::from_ne_bytes(bytes);

        ksync::lock!(let mut instance_guard = SmmuV3InstanceLock::lock());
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

    /// Cleanly tears down an `SmmuV3` instance between tests and removes it from the static
    /// `INSTANCES` list while verifying destructor invariants.
    ///
    /// In production kernel boots, `SmmuV3` instances registered in `INSTANCES` live for the
    /// lifetime of the kernel, whereas unit and model tests create and destroy multiple `SmmuV3`
    /// instances within a single process.
    #[cfg(any(ktest, not(is_kernel)))]
    pub fn destroy_for_test(smmu: RefPtr<Self>) {
        let mut target: Option<RefPtr<Self>> = None;
        {
            ksync::lock!(let mut instance_guard = SmmuV3InstanceLock::lock());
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
        target.teardown();
        drop(target);
    }

    #[cfg(ktest)]
    fn find_unbound_for_test_inner(claim: bool) -> Option<RefPtr<Self>> {
        ksync::lock!(let mut instance_guard = SmmuV3InstanceLock::lock());
        for smmu in INSTANCES.get_mut(instance_guard.as_mut().token_mut()).iter() {
            if smmu.op_mode() == ArmSmmuMode::Disabled {
                continue;
            }
            ksync::lock!(let power_guard = smmu.lock_power_lock());
            if *power_guard.power_state() != PowerState::On {
                continue;
            }
            ksync::lock!(let mut guard = smmu.lock_lock());
            if !*guard.user_mode_bound() && guard.bti_list().is_empty() {
                if claim {
                    *guard.as_mut().user_mode_bound_mut() = true;
                }
                return Some(RefPtr::from_ref(smmu));
            }
        }
        None
    }

    /// Returns an SMMUv3 instance which is powered (`PowerState::On`), in use (not `Disabled`),
    /// has no active BTIs, and has not been handed to user mode, claiming `user_mode_bound` on it.
    /// The caller must call [`Self::unbind_user_mode`] when finished. For the in-kernel hardware
    /// test.
    #[cfg(ktest)]
    pub(crate) fn find_unbound_for_test() -> Option<RefPtr<Self>> {
        Self::find_unbound_for_test_inner(true)
    }

    /// Returns an SMMUv3 instance matching [`Self::find_unbound_for_test`]'s filters without
    /// claiming `user_mode_bound`, so a test can bind it through `crate::iommu::Iommu::create`.
    ///
    /// Note that this drops all locks without setting `user_mode_bound = true`, so it does not
    /// provide exclusive ownership across the call boundary; it assumes early-boot `ktest`
    /// execution before userspace can concurrently bind the SMMU.
    #[cfg(ktest)]
    pub(crate) fn find_unbound_unclaimed_for_test() -> Option<RefPtr<Self>> {
        Self::find_unbound_for_test_inner(false)
    }

    /// Shuts down every remaining BTI, disables the hardware, and unregisters interrupts, so
    /// that the instance can be dropped. Used when `init` fails part way, and by tests.
    fn teardown(&self) {
        // The event worker takes `lock`, so it is stopped before we do. An event queue interrupt
        // from here on wakes nobody; its records are dropped with the queue.
        self.event_worker.stop();
        ksync::lock!(let mut power_guard = self.lock_power_lock());
        loop {
            let bti = {
                ksync::lock!(let guard = self.lock_lock());
                guard.bti_list().front().map(RefPtr::from_ref)
            };
            let Some(bti) = bti else {
                break;
            };

            let (adopted, adopted_streams) = {
                ksync::lock!(let mut pmt_guard = bti.lock_pmt_lock());
                ksync::lock!(let mut bti_guard = bti.lock_lock());
                *pmt_guard.as_mut().quarantined_pmt_count_mut() = 0;
                *pmt_guard.as_mut().quarantined_page_count_mut() = 0;
                let adopted = *bti_guard.mode() == BtiMode::Adopted;
                let mut streams = None;
                if adopted {
                    // An adopted BTI never changes mode by itself. Put its stream table
                    // entries back to rest directly.
                    streams = bti_guard.as_mut().streams_mut().take();
                    if let Some(ref mut streams) = streams {
                        streams.disable();
                        self.issue_cmds(streams.cfgi_cmds(), true);
                    }
                    *bti_guard.as_mut().mode_mut() = BtiMode::Shutdown;
                }
                (adopted, streams)
            };
            // Returned to the heap with the BTI's lock dropped.
            drop(adopted_streams);

            if adopted {
                let removed = {
                    ksync::lock!(let mut guard = self.lock_lock());
                    // SAFETY: Only `teardown` removes adopted BTIs from `self.bti_list`, and
                    // `teardown` is never called concurrently with itself, so `bti` is still
                    // linked in `self.bti_list`.
                    unsafe { guard.as_mut().bti_list_mut().erase(&*bti) }
                };
                {
                    ksync::lock!(let mut bti_guard = bti.lock_lock());
                    *bti_guard.as_mut().smmu_mut() = None;
                }
                drop(removed);
            } else {
                bti.on_end_of_life_in_teardown();
            }
        }

        ksync::lock!(let guard = self.lock_lock());
        self.disable_hardware(*guard.id_regs());
        self.unregister_reboot_slot(&mut power_guard);
        self.unregister_interrupts();
        if *power_guard.power_state() == PowerState::On {
            *power_guard.as_mut().power_state_mut() = PowerState::Off;
        }
    }

    /// Creates a new [`SmmuV3Bti`] for `bus_txn_id`.
    pub fn create_bti(&self, bus_txn_id: u64) -> Result<RefPtr<SmmuV3Bti>, Status> {
        // If our SMMU driver is set to disabled, no one should be attempting to
        // allocate any BTIs here. They should be using StubIommus instead.
        let bti_mode = match self.op_mode() {
            ArmSmmuMode::Passthru => BtiMode::Bypass,
            ArmSmmuMode::Enforced => BtiMode::Translation,
            ArmSmmuMode::Disabled => {
                debug_assert!(
                    false,
                    "SMMU must be passthru or enforced when creating a BTI ({})",
                    self.op_mode() as u32
                );
                return Err(Status::BAD_STATE);
            }
        };

        // What we know of the hardware cannot change while we hold our lock. For an SMMU which
        // has not been powered yet it is provisional (`HwCaps::provisional`), and whatever we
        // build from it here is put right when the hardware is first looked at (`probe_first`).
        ksync::lock!(let mut guard = self.lock_lock());
        let caps = self.caps();

        // Next, make sure the mask/id being passed to us is supported.
        let stream_ids = StreamIdSet::from_bti_id(bus_txn_id, caps.sid_bits)?;

        // Next, make sure that this mask/id does not collide with any Stream IDs
        // owned by existing BTIs.
        for bti in guard.bti_list().iter() {
            if bti.intersects(stream_ids) {
                return Err(Status::ALREADY_EXISTS);
            }
        }

        // Great! It looks like this is a new set of stream IDs. In enforced mode we will need
        // a context descriptor in order to proceed. See if we have one to allocate.
        let ctx_ndx = if bti_mode == BtiMode::Translation {
            Some(guard.available_ctxs().find_first_set_bit().ok_or(Status::NO_RESOURCES)?)
        } else {
            None
        };

        // Make sure the stream table has an entry for each of our stream IDs. A second-level
        // table which had to be added is not usable until the hardware has forgotten the
        // invalid level 1 descriptor which used to stand in its place.
        let mut cfgi_cmds = [Cmd::default(); MAX_STREAMS_PER_BTI];
        let mut cfgi_count = 0usize;
        for sid in stream_ids {
            if guard.as_mut().stream_table_mut().ensure_leaf(sid)? {
                cfgi_cmds[cfgi_count] = Cmd::cfgi_ste(sid, false);
                cfgi_count += 1;
            }
        }
        if cfgi_count > 0 {
            self.issue_cmds(cfgi_cmds[..cfgi_count].iter().copied(), true);
        }

        // Looks like we have the resources available, construct objects to manage them.
        // Nothing the hardware can see changes here; if anything below fails, these are simply
        // dropped again.
        // SAFETY: `self.stream_table` and `self.context_table` live for the lifetime of `self`
        // (until `teardown` has shut down every BTI), `stream_ids` was checked disjoint from all
        // existing BTIs under `self.lock`, and `ctx_ndx` was selected from `available_ctxs` under
        // `self.lock` so each slot has a single owner serialized by the BTI's `lock`.
        let (streams, context) = unsafe {
            let streams = StreamGroup::create_and_lockdown(guard.stream_table(), stream_ids)?;
            let context = match ctx_ndx {
                Some(ndx) => Some(ContextDescriptor::create_and_lockdown(
                    guard.context_table(),
                    ndx,
                    caps.asid16,
                    caps.ips,
                )?),
                None => None,
            };
            (streams, context)
        };

        // Almost there. Now we just need to construct a BTI, and activate it
        // according to our current SMMU mode of operation (either passthru, or
        // enforced).
        let bti = SmmuV3Bti::create(self, &mut guard, streams, context, bti_mode)?;

        // Victory! Add ourselves to the list of active BTIs, and return a reference
        // for the BTI dispatcher to hold on to.
        guard.as_mut().bti_list_mut().push_back(bti.clone());
        Ok(bti)
    }

    // Sets up an instance at boot. `init` is one order of four pieces which
    // `reinit_after_power_on` uses in another:
    //
    // - `init_software`: where the registers are and how the instance is to be used. Touches
    //   no register.
    // - probing: read the ID registers, and decide from them what to build.
    // - `quiesce`: make the hardware abort (or, with a handoff device running, bypass)
    //   everything, with every enable off.
    // - `bring_up`: program every register from what the driver holds, empty the caches, and
    //   enable.
    fn init(&self, config: &DcfgArmSmmuV3Driver) -> Result<bool, Status> {
        ksync::lock!(let mut power_guard = self.lock_power_lock());
        ksync::lock!(let mut guard = self.lock_lock());

        // SAFETY: `self` has not been published to `INSTANCES` yet, and `guard` holds `self.lock`.
        unsafe { self.init_software(config) }?;
        let st = *self.init_state();
        let disabled = st.op_mode == ArmSmmuMode::Disabled;

        if st.off_at_boot {
            // The registers are not there to be read. Build what a BTI needs from what is
            // assumed of the hardware, and leave everything else until it is powered.
            let caps = HwCaps::provisional(st.expected);
            self.caps.store(caps.pack(), Ordering::Release);
            if !disabled {
                // This driver builds 48-bit VMSAv8-64 descriptors (`VALID_ADDR_MASK`, without
                // `FEAT_LPA2` / `CD.DS`), so even before probing `SMMU_IDR5.OAS` on first
                // power-on we know any system PMM RAM beyond 48 bits cannot be addressed.
                let max_ram = SmmuEnv::max_ram_paddr_exclusive();
                if max_ram > (1u64 << 48) {
                    dprintf!(
                        INFO,
                        "{} is not supported: 48-bit VMSAv8-64 descriptors cannot address all \
                         system PMM RAM (up to {:#x})\n",
                        self.name(),
                        max_ram
                    );
                    return Err(Status::NOT_SUPPORTED);
                }
                // SAFETY: `self` has not been published yet, `guard` holds `self.lock`, and no
                // interrupt handler has been registered yet.
                unsafe { self.init_vectors(config) }?;
                // The stream table and the pool of context descriptors need nothing from the
                // ID registers which `probe_first` cannot put right, so they are allocated now:
                // the first power-on then has only the queues left to allocate. The second word
                // of each stream table entry is the one for hardware with none of the features it
                // depends on, until the hardware says otherwise.
                guard.as_mut().stream_table_mut().init_provisional(
                    caps.sid_bits,
                    SteDw1::driver_constant(false, false, false),
                )?;
                guard.as_mut().context_table_mut().init()?;
                guard.as_mut().available_ctxs_mut().set_lowest_n_bits(MAX_CONTEXTS);
                if config.handoff_stream_id_cnt != 0 {
                    // No device can have been left running through an SMMU which had no power.
                    dprintf!(
                        INFO,
                        "WARNING: {} is off at boot; ignoring its {} early init stream ID set(s)\n",
                        self.name(),
                        config.handoff_stream_id_cnt
                    );
                }
                // SAFETY: `self` is pinned in place on the heap, `event_worker` is `Stopped` with
                // no concurrent `start`/`stop`, `irq_cookies` was initialized by `init_vectors`,
                // and `teardown()` stops `event_worker` before `self` can be dropped.
                unsafe { self.start_event_handling() }?;
                self.register_reboot_slot(
                    &mut power_guard,
                    st.page0.base(),
                    Self::gbpa_bypass_incoming().reg_value(),
                    false,
                )?;
                SmmuEnv::root_resource_filter_add_deny_region(
                    self.phys_reg_base,
                    SMMU_V3_REG_FRAME_SIZE,
                    ZX_RSRC_KIND_MMIO,
                );
            }
            dprintf!(
                INFO,
                "{} : off at boot ({} mode); it will be set up when it is powered\n",
                self.name(),
                Self::mode_name(st.op_mode)
            );
            // `power_state` starts out as `NotProbed`.
            return Ok(false);
        }

        // If our mode is "disabled", don't go any further. We don't want to actually
        // claim any hardware, or change any of the existing HW configuration (nor
        // read its MMIO registers, which may be in an unpowered power domain).
        if disabled {
            *power_guard.as_mut().power_state_mut() = PowerState::On;
            return Ok(false);
        }

        // Validate interrupt descriptors (and the platform MSI doorbell captured in
        // `init_software`, when `MSI_IRQ` is set) before touching hardware registers so
        // `check_supported` can verify the doorbell fits within `SMMU_IDR5.OAS` and misconfigured
        // boot data never touches MMIO.
        // SAFETY: `self` has not been published yet, `guard` holds `self.lock`, and no interrupt
        // handler has been registered yet.
        unsafe { self.init_vectors(config) }?;

        // Read and cache our ID registers. Check them to be sure we recognize the hardware.
        let page0 = st.page0;
        let ids = IdRegs::read(&page0);
        self.check_supported(&ids)?;
        let caps = HwCaps::from_ids(&ids);
        self.log_expected_at_boot(&ids);
        self.caps.store(caps.pack(), Ordering::Release);
        *guard.as_mut().id_regs_mut() = Some(ids);

        // Allocate everything the hardware will read or write: the stream table, the pool of
        // context descriptors, and the two queues. None of it is visible to the hardware until
        // we program its address further down.
        //
        // Where the hardware supports attribute overrides (`SMMU_IDR1.ATTR_TYPES_OVR`) and the
        // bootloader left the SMMU disabled (`SMMUEN == 0`) with non-aborting `SMMU_GBPA`
        // overrides, carry those bypass attributes into `SteDw1` so bypassing streams (handoff and
        // passthru) keep the coherent attributes the bootloader gave them once `SMMU_CR0.SMMUEN`
        // is enabled:
        // - When `MTCFG != 0`, copy `MTCFG`, `MemAttr`, `ALLOCCFG`, and `SHCFG` as a set.
        // - When `MTCFG == 0`, copy `ALLOCCFG` if its override-enable bit (`0b1000`, IHI 0070H.a
        //   section 5.2) is set, and copy `SHCFG` if `SHCFG != 0b00` (e.g. Outer or Inner
        //   Shareable). Do not copy `SHCFG == 0b00` when `MTCFG == 0`: in SMMUv3 `SHCFG == 0b00`
        //   encodes Non-shareable (whereas "use incoming" is `0b01`, `STE_SHCFG_INCOMING`), and
        //   `SMMU_GBPA` commonly resets to `0x0000_0000`, so copying `0b00` would clobber
        //   `STE_SHCFG_INCOMING` to Non-shareable on untouched hardware.
        let mut ste_dw1 = Self::ste_dw1_for(&ids);
        let mut reboot_gbpa = Self::gbpa_bypass_incoming();
        if Cr0::read_from(&page0).smmuen() == 0 {
            // An in-progress bootloader `SMMU_GBPA` update must settle before we sample it.
            if !poll_until(|| Gbpa::read_from(&page0).update() == 0) {
                panic!(
                    "{} : SMMU_GBPA update did not complete (SMMU_GBPA {:#x})",
                    self.name(),
                    Gbpa::read_from(&page0).reg_value()
                );
            }
            let gbpa = Gbpa::read_from(&page0);
            reboot_gbpa = Self::capture_reboot_gbpa(gbpa, ids.idr1());
            if ids.idr1().attr_types_ovr() != 0 && gbpa.abort() == 0 {
                if gbpa.mtcfg() != 0 {
                    ste_dw1
                        .set_mtcfg(gbpa.mtcfg() as u64)
                        .set_memattr(gbpa.memattr() as u64)
                        .set_alloccfg(gbpa.alloccfg() as u64)
                        .set_shcfg(gbpa.shcfg() as u64);
                } else {
                    if (gbpa.alloccfg() & GBPA_ALLOCCFG_OVR) != 0 {
                        ste_dw1.set_alloccfg(gbpa.alloccfg() as u64);
                    }
                    if gbpa.shcfg() != GBPA_SHCFG_NON_SHAREABLE {
                        ste_dw1.set_shcfg(gbpa.shcfg() as u64);
                    }
                }
            }
        }
        guard.as_mut().stream_table_mut().init(
            caps.sid_bits,
            ids.idr0().st_level() != IDR0_ST_LEVEL_LINEAR,
            ste_dw1,
        )?;
        guard.as_mut().context_table_mut().init()?;
        guard.as_mut().available_ctxs_mut().set_lowest_n_bits(MAX_CONTEXTS);
        self.init_queues(&ids)?;

        // Go over the list of "handoff stream IDs" passed to us and adopt them: give them
        // stream table entries which bypass translation, so that devices the bootloader left
        // running (a display scanning out a splash screen, say) keep running when we enable
        // the SMMU. Unlike SMMUv2, we cannot keep the bootloader's own configuration: the
        // stream table base can only be changed with the SMMU disabled, and so adoption only
        // preserves a stream which was bypassing.
        if (config.handoff_stream_id_cnt as usize) > config.handoff_stream_ids.len() {
            dprintf!(
                INFO,
                "WARNING: {} handoff_stream_id_cnt ({}) exceeds max ({}); clamping\n",
                self.name(),
                config.handoff_stream_id_cnt,
                config.handoff_stream_ids.len()
            );
        }
        let handoff_cnt =
            (config.handoff_stream_id_cnt as usize).min(config.handoff_stream_ids.len());
        let mut adopted_any = false;
        for &id in &config.handoff_stream_ids[..handoff_cnt] {
            match self.adopt_stream_ids(&mut guard, id, caps.sid_bits) {
                Ok(()) => {
                    adopted_any = true;
                    dprintf!(
                        INFO,
                        "{} : Adopted early-init stream ID set {:#018x}\n",
                        self.name(),
                        id
                    );
                }
                Err(status) => {
                    dprintf!(
                        INFO,
                        "WARNING: {} is ignoring early init stream ID set {:#018x} (err = {})\n",
                        self.name(),
                        id,
                        status.into_raw()
                    );
                }
            }
        }

        // SAFETY: `self` is pinned in place on the heap, `event_worker` is `Stopped` with no
        // concurrent `start`/`stop`, `irq_cookies` was initialized by `init_vectors`, and
        // `teardown()` stops `event_worker` before `self` can be dropped.
        unsafe { self.start_event_handling() }?;

        // Now bring up the hardware (section 3.11 of the specification).
        //
        // Start by disabling everything. While the SMMU is disabled, transactions are governed
        // by GBPA: let them bypass if a handoff device is running, and abort them otherwise.
        // Everything which is not a handoff stream is locked down once the SMMU is enabled.
        if Cr0::read_from(&page0).smmuen() != 0 {
            dprintf!(
                INFO,
                "{} : was left enabled by the bootloader; its configuration is being replaced\n",
                self.name()
            );
        }
        // Claim/allocate the reboot node before taking `cmdq_lock` or touching hardware so OOM
        // fails cleanly, then mark it live right before `quiesce` so even a panic during
        // `bring_up` still restores `reboot_gbpa` and disables the SMMU before `power_reboot`.
        self.register_reboot_slot(&mut power_guard, page0.base(), reboot_gbpa.reg_value(), false)?;
        {
            ksync::lock!(let mut cmdq_guard = self.lock_cmdq_lock());
            self.set_reboot_mmio_live(&power_guard, true);
            if REBOOT_STATE.load(Ordering::SeqCst) != REBOOT_IDLE {
                self.set_reboot_mmio_live(&power_guard, false);
                return Err(Status::BAD_STATE);
            }
            self.quiesce(if adopted_any {
                GbpaPolicy::BypassForHandoff
            } else {
                GbpaPolicy::Abort
            });
            self.bring_up(&guard, &mut cmdq_guard)?;
            // Should the SMMU ever be disabled again, do not let that open a bypass.
            self.write_gbpa(GbpaPolicy::Abort);
        }
        // Reserve our registers only once every fallible initialization step has succeeded.
        SmmuEnv::root_resource_filter_add_deny_region(
            self.phys_reg_base,
            SMMU_V3_REG_FRAME_SIZE,
            ZX_RSRC_KIND_MMIO,
        );
        *power_guard.as_mut().power_state_mut() = PowerState::On;

        self.log_enabled(&guard, &ids, caps);
        Ok(true)
    }

    fn mode_name(mode: ArmSmmuMode) -> &'static str {
        match mode {
            ArmSmmuMode::Enforced => "enforced",
            ArmSmmuMode::Passthru => "passthru",
            ArmSmmuMode::Disabled => "disabled",
        }
    }

    fn log_enabled(&self, guard: &Pin<&mut SmmuV3LockGuard<'_>>, ids: &IdRegs, caps: HwCaps) {
        dprintf!(
            INFO,
            "{} : enabled in {} mode (v3.{}, {} stream ID bits, {}-level stream table, {}-bit \
             ASIDs{}{}{})\n",
            self.name(),
            Self::mode_name(self.op_mode()),
            ids.aidr().arch_minor_rev(),
            caps.sid_bits,
            if guard.stream_table().is_two_level() { 2 } else { 1 },
            if caps.asid16 { 16 } else { 8 },
            if caps.range_inval { ", range invalidation" } else { "" },
            if ids.idr0().cohacc() != 0 { ", coherent" } else { "" },
            if self.init_state().msi_irq { ", MSI" } else { "" }
        );
    }

    /// Finds our register frame and records how this instance is to be used. Touches no register:
    /// for an instance which is off at boot there is none to touch.
    ///
    /// # Safety
    ///
    /// `self` must not yet be published to `INSTANCES`, and the caller must hold `self.lock`.
    unsafe fn init_software(&self, config: &DcfgArmSmmuV3Driver) -> Result<(), Status> {
        let name = Self::format_smmu_name(self.phys_reg_base);
        let op_mode = SmmuEnv::boot_option_smmu_mode(Some(self.phys_reg_base));

        if !self.phys_reg_base.is_multiple_of(8) {
            dprintf!(
                INFO,
                "ERROR - SMMUv3@{:#010x} : register base is not 8-byte aligned\n",
                self.phys_reg_base
            );
            return Err(Status::INVALID_ARGS);
        }

        // Find our register frame in the peripheral map and verify that the entire 128 KiB
        // Page 0 + Page 1 aperture is mapped. In `disabled` mode we never drive the hardware, so
        // a mapping that covers Page 0's first 4 KiB but stops short of 128 KiB only logs a
        // warning without failing `init`.
        let full_vaddr =
            SmmuEnv::periph_paddr_range_to_vaddr(self.phys_reg_base, SMMU_V3_REG_FRAME_SIZE);
        let (page0, page1) = if full_vaddr != 0 {
            // SAFETY: `self.phys_reg_base` is 8-byte aligned (validated above) and
            // `SMMU_V3_PAGE1_OFFSET` is 64 KiB, so both bases are non-zero and 8-byte aligned.
            // `[full_vaddr, full_vaddr + SMMU_V3_REG_FRAME_SIZE)` lies within a single
            // static/host-region peripheral-map entry for `self.phys_reg_base` valid for the
            // lifetime of `self`. The resulting handles live only in `init_state`, every MMIO
            // access to this SMMU's register frame goes through this driver, and all register
            // writes through `page0`/`page1` uphold SMMU hardware/DMA invariants.
            unsafe {
                (
                    SmmuMmio::with_size(full_vaddr, SMMU_V3_REG_PAGE_SIZE),
                    SmmuMmio::with_size(full_vaddr + SMMU_V3_PAGE1_OFFSET, SMMU_V3_REG_PAGE_SIZE),
                )
            }
        } else if op_mode == ArmSmmuMode::Disabled {
            let page0_vaddr =
                SmmuEnv::periph_paddr_range_to_vaddr(self.phys_reg_base, PAGE_SIZE_USIZE);
            if page0_vaddr == 0 {
                return Err(Status::NO_RESOURCES);
            }
            dprintf!(
                INFO,
                "WARNING - SMMUv3@{:#010x} : peripheral map does not cover its full {:#x}-byte \
                 register frame (disabled mode)\n",
                self.phys_reg_base,
                SMMU_V3_REG_FRAME_SIZE
            );
            // SAFETY: `self.phys_reg_base` is 8-byte aligned (validated above), so `page0_vaddr`
            // is non-zero and 8-byte aligned. `[page0_vaddr, page0_vaddr + PAGE_SIZE_USIZE)` lies
            // within a single static/host-region peripheral-map entry for `self.phys_reg_base`
            // valid for the lifetime of `self`. The resulting handle lives only in `init_state`
            // and is used only for read-only debug dumps in disabled mode.
            unsafe { (SmmuMmio::with_size(page0_vaddr, PAGE_SIZE_USIZE), SmmuMmio::null()) }
        } else {
            dprintf!(
                INFO,
                "ERROR - SMMUv3@{:#010x} : peripheral map does not cover its {:#x}-byte register \
                 frame\n",
                self.phys_reg_base,
                SMMU_V3_REG_FRAME_SIZE
            );
            return Err(Status::NO_RESOURCES);
        };

        let msi_irq = config.flags.contains(ArmSmmuV3Flags::MSI_IRQ);
        let msi_doorbell_paddr = if msi_irq && op_mode != ArmSmmuMode::Disabled {
            SmmuEnv::msi_setspi_doorbell_paddr()
        } else {
            None
        };

        // SAFETY: `self` has not been published yet and the caller holds `self.lock`.
        unsafe {
            let st = &mut *self.init_state.get();
            st.name = name;
            st.op_mode = op_mode;
            st.page0 = page0;
            st.page1 = page1;
            st.off_at_boot = config.flags.contains(ArmSmmuV3Flags::OFF_AT_BOOT);
            st.msi_irq = msi_irq;
            st.msi_doorbell_paddr = msi_doorbell_paddr;
            st.expected = ExpectedCaps::from_zbi(config);
        }
        Ok(())
    }

    // Checks that the hardware is one this driver can use. Logs why if it is not.
    fn check_supported(&self, ids: &IdRegs) -> Result<(), Status> {
        let (aidr, idr0, idr1, idr5) = (ids.aidr(), ids.idr0(), ids.idr1(), ids.idr5());
        if aidr.arch_major_rev() != 0 {
            dprintf!(
                INFO,
                "{} (architecture revision {}.{}) is not supported\n",
                self.name(),
                aidr.arch_major_rev() + 3,
                aidr.arch_minor_rev()
            );
            return Err(Status::NOT_SUPPORTED);
        }

        // We need stage 1 translation using AArch64 translation tables with a 4KB granule,
        // little-endian, which is what `common::translation_table` builds.
        let unsupported: Option<&str> = if idr0.s1p() == 0 {
            Some("no stage 1 translation")
        } else if (idr0.ttf() & IDR0_TTF_AARCH64) == 0 {
            Some("no AArch64 translation table format")
        } else if idr5.gran4k() == 0 {
            Some("no 4KB translation granule")
        } else if idr0.ttendian() == IDR0_TTENDIAN_BIG_ONLY {
            Some("no little-endian translation tables")
        } else if idr0.stall_model() == IDR0_STALL_MODEL_FORCED {
            // We terminate faulting transactions; we have no way to resume a stalled one.
            Some("stalling of faults is forced")
        } else if idr1.tables_preset() != 0 || idr1.queues_preset() != 0 {
            Some("table or queue addresses are fixed")
        } else if idr1.sidsize() > STRTAB_SPLIT && idr0.st_level() == IDR0_ST_LEVEL_LINEAR {
            // The architecture requires two-level stream tables of any SMMU with more than 64
            // stream IDs, and we rely on that to never need a large linear table.
            Some("no two-level stream table")
        } else {
            None
        };
        if let Some(why) = unsupported {
            dprintf!(
                INFO,
                "{} is not supported: {} (IDR0 {:#010x}, IDR1 {:#010x}, IDR5 {:#010x})\n",
                self.name(),
                why,
                idr0.reg_value(),
                idr1.reg_value(),
                idr5.reg_value()
            );
            return Err(Status::NOT_SUPPORTED);
        }

        // `SMMU_IDR5.OAS` bounds queue bases, structure pointers, and stage-1 output addresses
        // (IHI 0070H.a sections 3.4.3, 5.4, and 6.3.6), while this driver builds 48-bit VMSAv8-64
        // descriptors (`VALID_ADDR_MASK`, without `FEAT_LPA2` / `CD.DS`). Reject up front if any
        // system PMM RAM arena extends beyond `2^min(hw_oas, 48)`.
        let Some(hw_oas) = oas_bits(idr5.oas()) else {
            dprintf!(
                INFO,
                "{} is not supported: reserved IDR5.OAS encoding {} (IDR5 {:#010x})\n",
                self.name(),
                idr5.oas(),
                idr5.reg_value()
            );
            return Err(Status::NOT_SUPPORTED);
        };
        let oas = hw_oas.min(48);
        let max_ram = SmmuEnv::max_ram_paddr_exclusive();
        if max_ram > (1u64 << oas) {
            dprintf!(
                INFO,
                "{} is not supported: effective output address size ({} bits, IDR5 {:#010x}) \
                 cannot address all system PMM RAM (up to {:#x})\n",
                self.name(),
                oas,
                idr5.reg_value(),
                max_ram
            );
            return Err(Status::NOT_SUPPORTED);
        }

        let st = self.init_state();
        if st.msi_irq {
            if idr0.msi() == 0 {
                dprintf!(
                    INFO,
                    "{} is not supported: MSI_IRQ requested but SMMU_IDR0.MSI == 0 \
                     (IDR0 {:#010x})\n",
                    self.name(),
                    idr0.reg_value()
                );
                return Err(Status::NOT_SUPPORTED);
            }
            // IHI 0070H.a section 6.3.21: `*_IRQ_CFG0.ADDR` is bits `[55:2]` and supports the
            // full hardware `SMMU_IDR5.OAS` (bits above `OAS` are `RES0` and would silently
            // truncate the MSI doorbell address if unchecked).
            let doorbell = st.msi_doorbell_paddr.expect("MSI doorbell validated in init_vectors");
            if doorbell >= (1u64 << hw_oas) {
                dprintf!(
                    INFO,
                    "{} is not supported: MSI doorbell {:#x} exceeds hardware output address \
                     size ({} bits, IDR5 {:#010x})\n",
                    self.name(),
                    doorbell,
                    hw_oas,
                    idr5.reg_value()
                );
                return Err(Status::NOT_SUPPORTED);
            }
        }
        Ok(())
    }

    // The constant second doubleword of every stream table entry, for this hardware.
    fn ste_dw1_for(ids: &IdRegs) -> SteDw1 {
        SteDw1::driver_constant(
            ids.idr0().stall_model() == IDR0_STALL_MODEL_BOTH,
            ids.idr1().attr_perms_ovr() != 0,
            ids.idr1().attr_types_ovr() != 0,
        )
    }

    // For an instance which is powered at boot: says so if the hardware is not what the boot
    // data expected, and no more. The hardware has been read before anything could act on the
    // expected values, so nothing can have behaved inconsistently, and being strict here would
    // only get in the way of bringing a new system up.
    fn log_expected_at_boot(&self, ids: &IdRegs) {
        let expected = self.init_state().expected;
        if let Some(sid_bits) = expected.sid_bits
            && compare_expected_sid_bits(sid_bits, ids.idr1().sidsize()) != ExpectedMatch::Equal
        {
            dprintf!(
                INFO,
                "WARNING: {} has {} stream ID bits; the boot data expected {}. Using the \
                 hardware's.\n",
                self.name(),
                ids.idr1().sidsize(),
                sid_bits
            );
        }
        if let Some(ovr) = expected.attr_perms_ovr
            && compare_expected_flag(ovr, ids.idr1().attr_perms_ovr() != 0) != ExpectedMatch::Equal
        {
            dprintf!(
                INFO,
                "WARNING: {} has SMMU_IDR1.ATTR_PERMS_OVR == {}; the boot data expected {}. Using \
                 the hardware's.\n",
                self.name(),
                ids.idr1().attr_perms_ovr(),
                ovr as u32
            );
        }
    }

    /// Works out which interrupt vectors we have been given and populates `self.irq_cookies`.
    ///
    /// # Safety
    ///
    /// `self` must not yet be published to `INSTANCES`, the caller must hold `self.lock`, and no
    /// interrupt handler for `self` may be registered yet.
    unsafe fn init_vectors(&self, config: &DcfgArmSmmuV3Driver) -> Result<(), Status> {
        let combined = config.flags.contains(ArmSmmuV3Flags::COMBINED_IRQ);
        let mut vectors = [IrqVector::default(); NUM_IRQS];
        vectors[0] = IrqVector {
            irq_def: IrqDef::from_zbi(config.eventq_irq),
            sources: if combined {
                IRQ_SOURCE_EVENTQ | IRQ_SOURCE_GERROR
            } else {
                IRQ_SOURCE_EVENTQ
            },
            registered: false,
        };
        if !combined {
            vectors[1] = IrqVector {
                irq_def: IrqDef::from_zbi(config.gerror_irq),
                sources: IRQ_SOURCE_GERROR,
                registered: false,
            };
        }
        let st = self.init_state();
        let msi_irq = st.msi_irq;
        for vec in vectors.iter().filter(|v| v.sources != 0) {
            if !vec.irq_def.valid() {
                dprintf!(
                    INFO,
                    "{} : Invalid IRQ flags ({:#04x}) for IRQ num {:#04x}\n",
                    self.name(),
                    vec.irq_def.flags.bits(),
                    vec.irq_def.num
                );
                return Err(Status::INVALID_ARGS);
            }
            if msi_irq
                && (vec.irq_def.trigger_mode() != InterruptTriggerMode::Edge
                    || vec.irq_def.polarity() != InterruptPolarity::High)
            {
                dprintf!(
                    INFO,
                    "{} : MSI_IRQ requires RISING_EDGE for IRQ num {:#04x} (flags {:#04x})\n",
                    self.name(),
                    vec.irq_def.num,
                    vec.irq_def.flags.bits()
                );
                return Err(Status::INVALID_ARGS);
            }
        }
        if msi_irq {
            let Some(doorbell) = st.msi_doorbell_paddr else {
                dprintf!(
                    INFO,
                    "{} is not supported: MSI_IRQ requested but interrupt controller has no \
                     SETSPI_NSR doorbell\n",
                    self.name()
                );
                return Err(Status::NOT_SUPPORTED);
            };
            // IHI 0070H.a section 6.3.21: `SMMU_*_IRQ_CFG0.ADDR` is bits `[55:2]` (4-byte
            // aligned, 56-bit architectural maximum; `check_supported` enforces hardware
            // `SMMU_IDR5.OAS`).
            if doorbell == 0 || (doorbell & 0x3) != 0 || doorbell >= (1u64 << 56) {
                dprintf!(
                    INFO,
                    "{} is not supported: invalid SETSPI_NSR doorbell physical address {:#x}\n",
                    self.name(),
                    doorbell
                );
                return Err(Status::NOT_SUPPORTED);
            }
        }
        // SAFETY: `self` has not been published yet, the caller holds `self.lock`, and no
        // interrupt handler has been registered, so nothing else can be reading the cookies.
        unsafe {
            let cookies = &mut *self.irq_cookies.get();
            for (cookie, vec) in cookies.iter_mut().zip(vectors.iter()) {
                *cookie = IrqCookie { smmu: core::ptr::from_ref(self), sources: vec.sources };
            }
        }
        ksync::lock!(let mut irq_guard = self.lock_irq_lock());
        *irq_guard.as_mut().irqs_mut() = vectors;
        Ok(())
    }

    // Allocates the two queues, whose sizes come from the ID registers.
    fn init_queues(&self, ids: &IdRegs) -> Result<(), Status> {
        let st = self.init_state();
        // The queues allocate their memory here, before `irq_lock` is taken: it is a spinlock,
        // and the PMM cannot be called with one held.
        let mut event_queue = EventQueue::new();
        event_queue.init(st.page0, st.page1, ids.idr1().eventqs(), ids.idr0().cohacc() != 0)?;
        let mut cmdq = CommandQueue::new();
        cmdq.init(st.page0, ids.idr1().cmdqs())?;
        {
            ksync::lock!(let mut irq_guard = self.lock_irq_lock());
            // This replaces an empty placeholder, so nothing is freed under the lock.
            *irq_guard.as_mut().event_queue_mut() = event_queue;
        }
        {
            ksync::lock!(let mut cmdq_guard = self.lock_cmdq_lock());
            *cmdq_guard.as_mut().cmdq_mut() = cmdq;
        }
        Ok(())
    }

    /// Starts the event worker and registers our interrupt handlers, with their lines masked.
    /// This happens once, at boot, whether or not the hardware has power: the handlers stay
    /// registered across power cycles, and only the masks change.
    ///
    /// # Safety
    ///
    /// - `self` must be pinned in place for the lifetime of the worker, and `teardown()` must stop
    ///   `event_worker` before `self` is dropped.
    /// - `event_worker` must be in the `Stopped` state with no concurrent `start`/`stop` calls.
    /// - `irq_cookies` must already be initialized (via `init_vectors`).
    unsafe fn start_event_handling(&self) -> Result<(), Status> {
        // The event queue interrupt handler hands its work to this DPC-backed worker.
        // SAFETY: Guaranteed by the caller's preconditions above.
        unsafe {
            self.event_worker.start(event_worker_thunk, core::ptr::from_ref(self).cast());
        }
        self.register_irqs()
    }

    // Makes the hardware dispose of every transaction by `policy`, with translation, both
    // queues and both interrupt sources off. The caller holds `cmdq_lock`.
    //
    // GBPA is written first: if the SMMU is enabled, clearing `SMMUEN` puts GBPA in charge,
    // and it must say what we want by then.
    fn quiesce(&self, policy: GbpaPolicy) {
        self.write_gbpa(policy);
        self.write_cr0(Cr0::from_value(0));
        self.write_irq_ctrl(IrqCtrl::from_value(0));
    }

    // `SMMU_CR0` with the command queue enabled and nothing else.
    fn cr0_cmdq_only(ids: &IdRegs) -> Cr0 {
        let mut cr0 = Cr0::from_value(0);
        cr0.set_cmdqen(1);
        if ids.idr0().ats() != 0 {
            // We never set `STE.EATS`, so no stream may use ATS. Without this check, a
            // Translated request from an endpoint would skip the stream table altogether
            // (section 6.3.9). It is set before the caches are emptied because the SMMU may
            // cache it with its configuration.
            cr0.set_atschk(1);
        }
        cr0
    }

    // Programs the hardware, which `quiesce` has just left disabled, from what the driver
    // holds, and enables it. Used at boot and after every power-on.
    //
    // Nothing here is read back from the hardware in order to be restored. Every register is
    // either a constant, or computed from the stream table and the queues as they are in
    // memory. The hardware may have lost all its state since the driver last used it, or none.
    //
    // The caller holds `lock` and `cmdq_lock`. On failure the hardware is left disabled, and
    // aborting every transaction.
    fn bring_up(
        &self,
        guard: &Pin<&mut SmmuV3LockGuard<'_>>,
        cmdq_guard: &mut Pin<&mut SmmuV3CmdqLockGuard<'_>>,
    ) -> Result<(), Status> {
        let page0 = self.page0();
        let ids = guard.id_regs().expect("the hardware has been probed");

        // Acknowledge whatever global errors were left active, so that an error from before we
        // took over (a command queue error stops the queue until it is acknowledged) is not
        // mistaken for one of ours.
        let stale = Gerror::read_from(&page0);
        if stale.reg_value() != GerrorN::read_from(&page0).reg_value() {
            dprintf!(
                INFO,
                "{} : acknowledging global error(s) left from before it was set up (GERROR \
                 = {:#010x})\n",
                self.name(),
                stale.reg_value()
            );
            GerrorN::from_value(stale.reg_value()).write_to(&page0);
        }

        // How the SMMU accesses its own tables and queues: as normal, write-back cacheable,
        // inner shareable memory. We still clean every store to the point of coherency, so
        // this is only an optimization for hardware whose accesses are coherent with ours.
        let mut cr1 = Cr1::from_value(0);
        cr1.set_table_sh(CR1_SH_INNER)
            .set_table_oc(CR1_CACHE_WB)
            .set_table_ic(CR1_CACHE_WB)
            .set_queue_sh(CR1_SH_INNER)
            .set_queue_oc(CR1_CACHE_WB)
            .set_queue_ic(CR1_CACHE_WB)
            .write_to(&page0);

        let mut cr2 = Cr2::from_value(0);
        if ids.idr0().btm() != 0 {
            // Private TLB maintenance: don't listen to system-wide broadcasts (`RES0` when
            // `SMMU_IDR0.BTM == 0`).
            cr2.set_ptm(1);
        }
        cr2.set_recinvsid(0) // Abort transactions with out-of-range stream IDs silently.
            .set_e2h(0)
            .write_to(&page0);

        guard.stream_table().base_reg().write_to(&page0);
        guard.stream_table().cfg_reg().write_to(&page0);
        // Each queue's indices go back to zero, in the hardware and in what we keep of them.
        cmdq_guard.as_mut().cmdq_mut().program();
        let st = self.init_state();
        let msi_irq_nums = {
            ksync::lock!(let mut irq_guard = self.lock_irq_lock());
            irq_guard.as_mut().event_queue_mut().program();
            *irq_guard.as_mut().event_ring_len_mut() = 0;
            *irq_guard.as_mut().event_overflowed_mut() = false;
            if ids.idr0().msi() != 0 && st.msi_irq {
                let irqs = irq_guard.irqs();
                let eventq = irqs[0].irq_def.num;
                let gerror = if (irqs[0].sources & IRQ_SOURCE_GERROR) != 0 {
                    eventq
                } else {
                    irqs[1].irq_def.num
                };
                Some((eventq, gerror))
            } else {
                None
            }
        };

        // Where the hardware supports MSIs (`SMMU_IDR0.MSI != 0`), the MSI configuration
        // registers reset to unknown values and a bootloader may have left its own (section
        // 6.3.21). Program them while both interrupt sources are disabled (`SMMU_IRQ_CTRL == 0`):
        // either point them at the interrupt controller's 32-bit SPI set-pending doorbell
        // (`MSI_IRQ`), or clear `ADDR` to 0 so wired lines are used without stray MSI writes.
        if ids.idr0().msi() != 0 {
            if let Some((eventq_num, gerror_num)) = msi_irq_nums {
                let doorbell =
                    st.msi_doorbell_paddr.expect("MSI doorbell validated in init_vectors");
                debug_assert!(doorbell != 0 && (doorbell & 0x3) == 0);
                GerrorIrqCfg0::from_value(0).set_addr(doorbell >> 2).write_to(&page0);
                GerrorIrqCfg1::from_value(0).set_data(gerror_num).write_to(&page0);
                GerrorIrqCfg2::from_value(0)
                    .set_memattr(IRQ_CFG2_MEMATTR_DEVICE_NGNRNE)
                    .write_to(&page0);
                EventqIrqCfg0::from_value(0).set_addr(doorbell >> 2).write_to(&page0);
                EventqIrqCfg1::from_value(0).set_data(eventq_num).write_to(&page0);
                EventqIrqCfg2::from_value(0)
                    .set_memattr(IRQ_CFG2_MEMATTR_DEVICE_NGNRNE)
                    .write_to(&page0);
            } else {
                GerrorIrqCfg0::from_value(0).write_to(&page0);
                EventqIrqCfg0::from_value(0).write_to(&page0);
            }
        }

        // Enable the command queue, and use it to give the configuration and TLB caches a
        // well defined (empty) starting state. What they hold at reset is IMPLEMENTATION
        // SPECIFIC (section 3.11); and if the hardware did not lose power since we last used
        // it, they hold entries for whatever has been unmapped in the meantime.
        let mut cr0 = Self::cr0_cmdq_only(&ids);
        self.write_cr0(cr0);
        self.issue_cmds_locked(cmdq_guard, [Cmd::cfgi_all(), Cmd::tlbi_nsnh_all()], true);

        // Enable the event queue, then the interrupts which report on it and on global errors:
        // the sources in the SMMU first, then our lines at the interrupt controller, which is
        // the order they were always enabled in.
        cr0.set_eventqen(1);
        self.write_cr0(cr0);
        let mut irq_ctrl = IrqCtrl::from_value(0);
        irq_ctrl.set_eventq_irqen(1).set_gerror_irqen(1);
        self.write_irq_ctrl(irq_ctrl);
        let unmasked = {
            ksync::lock!(let mut irq_guard = self.lock_irq_lock());
            // The handlers may use the registers from here on.
            *irq_guard.as_mut().irq_live_mut() = true;
            *irq_guard.as_mut().eventq_masked_mut() = false;
            let mut result = Ok(());
            for idx in 0..NUM_IRQS {
                let vec = irq_guard.irqs()[idx];
                if !vec.registered {
                    continue;
                }
                if let Err(status) = SmmuEnv::unmask_interrupt(vec.irq_def.num) {
                    *irq_guard.as_mut().irq_live_mut() = false;
                    for prev in irq_guard.irqs()[..idx].iter().filter(|v| v.registered) {
                        let _ = SmmuEnv::mask_interrupt(prev.irq_def.num);
                    }
                    result = Err((status, vec.irq_def.num));
                    break;
                }
            }
            result
        };
        if let Err((status, num)) = unmasked {
            dprintf!(INFO, "{} : Failed to unmask IRQ {:#04x}\n", self.name(), num);
            // `SMMUEN` has not been set yet.
            self.shut_down_registers(cmdq_guard, None);
            // "Disabled" must not mean "bypassing": at boot, with a handoff device running,
            // GBPA was left letting everything through for the SMMU to be enabled under. It is
            // not going to be. (The handoff device loses its DMA with that, as it would have
            // with any other failure to set up the SMMU it is behind.)
            self.write_gbpa(GbpaPolicy::Abort);
            return Err(status);
        }

        // Finally, enable the SMMU. From this point on, the stream table decides what happens
        // to every transaction: handoff streams bypass, and everything else is aborted until a
        // BTI is created for it.
        cr0.set_smmuen(1);
        self.write_cr0(cr0);
        *cmdq_guard.as_mut().hw_live_mut() = true;
        Ok(())
    }

    // Creates a BTI in the `Adopted` state for the handoff stream ID set `id`.
    fn adopt_stream_ids(
        &self,
        guard: &mut Pin<&mut SmmuV3LockGuard<'_>>,
        id: u64,
        sid_bits: u32,
    ) -> Result<(), Status> {
        let stream_ids = StreamIdSet::from_bti_id(id, sid_bits)?;
        for bti in guard.bti_list().iter() {
            if bti.intersects(stream_ids) {
                return Err(Status::ALREADY_BOUND);
            }
        }
        // The SMMU is disabled, so new second-level tables need no invalidation: all cached
        // configuration is discarded before it is enabled.
        for sid in stream_ids {
            guard.as_mut().stream_table_mut().ensure_leaf(sid)?;
        }
        // SAFETY: `self.stream_table` lives for the lifetime of `self` (until `teardown` shuts
        // down every adopted BTI), and `stream_ids` was checked disjoint from all existing BTIs
        // under `self.lock`.
        let streams =
            unsafe { StreamGroup::create_and_lockdown(guard.stream_table(), stream_ids) }?;
        let bti = SmmuV3Bti::create(self, guard, streams, None, BtiMode::Adopted)?;
        guard.as_mut().bti_list_mut().push_back(bti);
        Ok(())
    }

    // Writes `SMMU_CR0` and waits for the hardware to acknowledge the update.
    fn write_cr0(&self, mut cr0: Cr0) {
        let page0 = self.page0();
        // An enable in this register lets the hardware start reading (or, for the event queue,
        // writing) memory we have prepared. As for `SMMU_CMDQ_PROD`, an explicit barrier puts
        // those stores before the register write, whatever the cleans which followed them did.
        SmmuEnv::device_memory_barrier();
        cr0.write_to(&page0);
        if !poll_until(|| Cr0Ack::read_from(&page0).reg_value() == cr0.reg_value()) {
            panic!(
                "{} : SMMU_CR0 update to {:#x} was not acknowledged (SMMU_CR0ACK {:#x})",
                self.name(),
                cr0.reg_value(),
                Cr0Ack::read_from(&page0).reg_value()
            );
        }
    }

    // Writes `SMMU_IRQ_CTRL` and waits for the hardware to acknowledge the update.
    fn write_irq_ctrl(&self, mut irq_ctrl: IrqCtrl) {
        let page0 = self.page0();
        irq_ctrl.write_to(&page0);
        if !poll_until(|| IrqCtrlAck::read_from(&page0).reg_value() == irq_ctrl.reg_value()) {
            panic!(
                "{} : SMMU_IRQ_CTRL update to {:#x} was not acknowledged (SMMU_IRQ_CTRLACK {:#x})",
                self.name(),
                irq_ctrl.reg_value(),
                IrqCtrlAck::read_from(&page0).reg_value()
            );
        }
    }

    // Sets what happens to transactions while the SMMU is disabled, and waits for the update to
    // complete.
    fn write_gbpa(&self, policy: GbpaPolicy) {
        let page0 = self.page0();
        let idle = || poll_until(|| Gbpa::read_from(&page0).update() == 0);
        // An update may already be in progress (a bootloader's, in principle).
        let mut completed = idle();
        if completed {
            let mut gbpa = match policy {
                // The whole register, from nothing but constants. What the other fields read
                // back as is IMPLEMENTATION SPECIFIC where the hardware cannot override the
                // attribute they are about, and `MemAttr` can read as UNKNOWN (section 6.3.15),
                // so a value built from a read of this register is not one we chose. With
                // `ABORT` set those fields apply to nothing; they are written as "use incoming"
                // all the same, so that the register holds a value which means something.
                GbpaPolicy::Abort => {
                    let mut gbpa = Gbpa::from_value(0);
                    gbpa.set_abort(1).set_shcfg(GBPA_SHCFG_USE_INCOMING);
                    gbpa
                }
                // The one case in which the other fields are read and written back: they are
                // the bootloader's, they say with which attributes its devices' transactions
                // bypass, and they are recorded nowhere else. Where the hardware does not
                // read a field back as written, it also ignores what is written to it.
                GbpaPolicy::BypassForHandoff => {
                    let mut gbpa = Gbpa::read_from(&page0);
                    gbpa.set_abort(0);
                    gbpa
                }
            };
            gbpa.set_update(1).write_to(&page0);
            completed = idle();
        }
        if !completed {
            panic!(
                "{} : SMMU_GBPA update did not complete (SMMU_GBPA {:#x})",
                self.name(),
                Gbpa::read_from(&page0).reg_value()
            );
        }
    }

    // Stops translation on hardware which is enabled, and waits until nothing is still using
    // what it had cached. Both queues are left up. The caller holds `cmdq_lock`, and has seen
    // to it that GBPA says "abort".
    fn stop_translation(&self, cmdq_guard: &mut Pin<&mut SmmuV3CmdqLockGuard<'_>>, ids: &IdRegs) {
        // `SMMUEN` is cleared by itself. Once the hardware acknowledges it, every new
        // transaction is disposed of by GBPA, no stream table entry or translation table is
        // read for one, and nothing more is added to any cache (section 6.3.9.6).
        let mut cr0 = Self::cr0_cmdq_only(ids);
        cr0.set_eventqen(1);
        self.write_cr0(cr0);

        // That says nothing of transactions which were already under way: they may go on
        // using what the caches held for them. So empty the caches and wait: a `CMD_SYNC`
        // after an invalidation completes only once every transaction which used what was
        // invalidated has completed and the event records they caused are visible (section
        // 4.7.3). This also completes every command issued before it, batches issued without
        // a `CMD_SYNC` of their own included (section 3.19).
        self.issue_cmds_locked(cmdq_guard, [Cmd::cfgi_all(), Cmd::tlbi_nsnh_all()], true);
    }

    // Disables the SMMU, its queues, and its interrupt sources, if they are in use. After this
    // the hardware no longer reads or writes any memory of ours. `ids` is what the hardware
    // was found to be, if it ever was.
    fn disable_hardware(&self, ids: Option<IdRegs>) {
        ksync::lock!(let mut cmdq_guard = self.lock_cmdq_lock());
        if *cmdq_guard.hw_live() {
            // Live hardware is translating.
            self.shut_down_registers(&mut cmdq_guard, ids.as_ref());
        }
    }

    // Turns off both interrupt sources, both queues and translation, and stops every path of
    // the driver from touching a register. Returns the number of event records which were
    // still waiting, and are dropped. The caller holds `cmdq_lock`.
    //
    // `translating` is the hardware's ID registers if `SMMU_CR0.SMMUEN` may be set. Translation
    // is then stopped first, by itself (`stop_translation`): each field of `SMMU_CR0` takes
    // effect when it likes (section 6.3.9), and `ATSCHK` going before `SMMUEN` would let a
    // Translated request through with the stream table not consulted. (GBPA has said "abort"
    // since the hardware was enabled, so clearing `SMMUEN` opens nothing.)
    //
    // Nothing here waits for the hardware to stop producing event records, and nothing loops:
    // what the event queue holds is counted once, under `irq_lock`. A caller which must not
    // lose records has stopped the event queue and emptied it first (`prepare_power_off`).
    fn shut_down_registers(
        &self,
        cmdq_guard: &mut Pin<&mut SmmuV3CmdqLockGuard<'_>>,
        translating: Option<&IdRegs>,
    ) -> usize {
        if let Some(ids) = translating {
            self.stop_translation(cmdq_guard, ids);
        }
        self.write_irq_ctrl(IrqCtrl::from_value(0));
        let dropped = {
            ksync::lock!(let mut irq_guard = self.lock_irq_lock());
            // Our lines are masked from here on. An interrupt line of hardware which has lost
            // power is not something to listen to.
            for vec in irq_guard.irqs().iter().filter(|v| v.registered) {
                let _ = SmmuEnv::mask_interrupt(vec.irq_def.num);
            }
            let mut dropped = *irq_guard.event_ring_len();
            if *irq_guard.irq_live() {
                dropped += irq_guard.event_queue().waiting() as usize;
            }
            *irq_guard.as_mut().event_ring_len_mut() = 0;
            *irq_guard.as_mut().event_overflowed_mut() = false;
            *irq_guard.as_mut().eventq_masked_mut() = false;
            *irq_guard.as_mut().irq_live_mut() = false;
            dropped
        };
        self.write_cr0(Cr0::from_value(0));
        *cmdq_guard.as_mut().hw_live_mut() = false;
        dropped
    }

    /// Prepares this instance for losing power: makes the hardware abort every transaction,
    /// finishes what it has in progress, and stops the driver from using its registers. On
    /// return the instance may be powered off.
    ///
    /// For power control to work as intended, **every cooperating driver must really have
    /// stopped its device's DMA before this is called**, and must not start it again until
    /// `reinit_after_power_on` has returned; devices on handoff streams included. From here
    /// until then every transaction is aborted, and a device which is still doing DMA has its
    /// transactions fail. That is a failure of whoever was to stop it. It relaxes nothing
    /// about what is defended against: a hostile or buggy driver may make its device issue
    /// transactions at any moment, and none of it gets through. Such a driver is just not owed
    /// working DMA meanwhile. Nothing here waits for a device to stop.
    ///
    /// Everything a BTI's holder can do keeps working afterwards, on memory alone: BTIs can be
    /// created and closed, memory pinned and unpinned, quarantines released. The hardware is
    /// given the result by `reinit_after_power_on`.
    ///
    /// Calling this again before `reinit_after_power_on` does nothing, and in particular
    /// touches no register: the power may be gone by then. Must be called from thread context
    /// with no lock held.
    pub fn prepare_power_off(&self) -> Result<(), Status> {
        SmmuEnv::assert_may_block("SMMUv3 prepared for power-off");
        ksync::lock!(let mut power_guard = self.lock_power_lock());
        if REBOOT_STATE.load(Ordering::Acquire) != REBOOT_IDLE {
            return Err(Status::BAD_STATE);
        }
        if *power_guard.power_state() != PowerState::On {
            return Ok(());
        }
        if self.op_mode() == ArmSmmuMode::Disabled {
            // We never programmed it. All there is to do is to stop looking at it.
            *power_guard.as_mut().power_state_mut() = PowerState::Off;
            return Ok(());
        }
        let ids = {
            ksync::lock!(let guard = self.lock_lock());
            guard.id_regs().expect("an instance which is on has been probed")
        };

        {
            ksync::lock!(let mut cmdq_guard = self.lock_cmdq_lock());
            // First, abort everything. GBPA has said "abort" since `init`; it is written again
            // so that clearing `SMMUEN` does not depend on that having stayed so. Then
            // translation is stopped, and whatever was under way waited out.
            self.write_gbpa(GbpaPolicy::Abort);
            self.stop_translation(&mut cmdq_guard, &ids);
            // Only now, and under the same hold of the lock, do commands start to be dropped.
            // The hardware reads no table and holds nothing cached, so whatever a BTI changes
            // from here on has nothing to invalidate. Had this come any earlier, a BTI could
            // have unmapped and freed a page with its invalidation dropped while a transaction
            // already under way still used the TLB entry for it.
            *cmdq_guard.as_mut().hw_live_mut() = false;

            // Stop the event queue. Once this is acknowledged the hardware writes no more
            // records (section 6.3.9.4), so what the queue holds is fixed, and at most its
            // size, however hard a device behind it is trying.
            self.write_cr0(Self::cr0_cmdq_only(&ids));
        }

        // What the records lead to is state we keep in memory (a BTI aborted for what its
        // device did, a fault noted) and must not be lost with the power, so handle them now,
        // as the event worker would. This ends: nothing is being added. A BTI which acts on a
        // record changes memory only; its commands are dropped, which the above made right.
        SmmuEnv::test_point("v3.prepare_power_off.commands_dropped");
        self.process_events();

        // Then stop: interrupts, the command queue, and every path of ours which touches a
        // register.
        let dropped = {
            ksync::lock!(let mut cmdq_guard = self.lock_cmdq_lock());
            self.shut_down_registers(&mut cmdq_guard, None)
        };
        // Mark MMIO no longer live before returning so a reboot after power is removed will not
        // touch an unpowered register frame. Dekker-check `REBOOT_STATE` after the `SeqCst` clear:
        // if reboot quiesce already started (and may have consumed `LIVE` and be touching MMIO),
        // refuse to return `Ok` so the caller does not cut power mid-quiesce.
        self.set_reboot_mmio_live(&power_guard, false);
        if dropped != 0 {
            // The event queue was stopped and then emptied, so there should be none.
            dprintf!(
                INFO,
                "{} : WARNING - {} event(s) were dropped as it was prepared for power-off.\n",
                self.name(),
                dropped
            );
        }
        *power_guard.as_mut().power_state_mut() = PowerState::Off;
        if REBOOT_STATE.load(Ordering::SeqCst) != REBOOT_IDLE {
            return Err(Status::BAD_STATE);
        }
        dprintf!(INFO, "{} : prepared for power-off\n", self.name());
        Ok(())
    }

    /// Brings this instance, which has just been given power, from whatever state its hardware
    /// is in to the state the driver's tables describe.
    ///
    /// The hardware is not assumed to have lost its state, nor to have kept it, and no register
    /// is read to find out which: it is safed, programmed from scratch and its caches emptied
    /// every time. So this is also what undoes a `prepare_power_off` after which the power was
    /// not removed.
    ///
    /// The first thing done to the hardware is to make it abort every transaction. Until that
    /// write has taken effect, what a device behind it can do is not ours to decide: an SMMU
    /// whose `SMMU_GBPA.ABORT` resets to 0 lets every transaction bypass from the moment it is
    /// powered (section 3.11). Whoever sequences power must keep the devices behind such an
    /// SMMU from doing DMA until this has returned, by keeping them without power or in reset.
    ///
    /// Drivers which cooperate must not have started their devices' DMA again before this
    /// returns (see `prepare_power_off`): until the SMMU is enabled at the very end, every
    /// transaction is aborted.
    ///
    /// Returns `BAD_STATE` if the instance is not off as far as the driver knows. For an
    /// instance which was off at boot, the first call also finds out what the hardware is, and
    /// can fail with `NOT_SUPPORTED` or `NO_MEMORY`; the hardware is then left aborting every
    /// transaction, and the call can be made again. Must be called from thread context with no
    /// lock held.
    ///
    /// Under [`SmmuMmio`]'s capability-token trust boundary, the caller must ensure that the
    /// SMMU's power domain is powered, clocked, and out of reset before calling this function so
    /// that MMIO accesses do not trap.
    pub fn reinit_after_power_on(&self) -> Result<(), Status> {
        SmmuEnv::assert_may_block("SMMUv3 re-initialized");
        {
            ksync::lock!(let mut power_guard = self.lock_power_lock());
            if REBOOT_STATE.load(Ordering::Acquire) != REBOOT_IDLE {
                return Err(Status::BAD_STATE);
            }
            let first = match *power_guard.power_state() {
                PowerState::On => {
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
                PowerState::NotProbed => true,
                PowerState::Off => false,
            };
            if self.op_mode() == ArmSmmuMode::Disabled {
                // Match `init()`: a disabled instance is never driven by the kernel and its MMIO
                // registers are not touched here.
                *power_guard.as_mut().power_state_mut() = PowerState::On;
                return Ok(());
            }
            let page0 = self.page0();
            // No BTI is created or shut down, and no event is dispatched, while the hardware's
            // view is rebuilt.
            ksync::lock!(let mut guard = self.lock_lock());

            // Safe the hardware, before anything else is done to it or asked of it. These three
            // registers are where they are on every SMMUv3, so this needs nothing from the ID
            // registers. Mark MMIO live inside `cmdq_lock` right before `quiesce(Abort)` (after
            // the diagnostic `Gbpa` read) so a fault on an unpowered domain leaves `mmio_live`
            // false, while a panic during `assert_ids_unchanged` or `bring_up` still restores
            // `reboot_gbpa` before reboot.
            {
                ksync::lock!(let _cmdq_guard = self.lock_cmdq_lock());
                // For the log only; nothing depends on what this reads. An SMMU which is found
                // letting transactions bypass was doing so from the moment it was powered.
                if Gbpa::read_from(&page0).abort() == 0 && !*power_guard.reset_bypass_logged() {
                    *power_guard.as_mut().reset_bypass_logged_mut() = true;
                    dprintf!(
                        INFO,
                        "{} : WARNING - was found bypassing (SMMU_GBPA.ABORT == 0) when \
                         re-initialized. Devices behind it must be kept from DMA until it has \
                         been.\n",
                        self.name()
                    );
                }
                self.set_reboot_mmio_live(&power_guard, true);
                if REBOOT_STATE.load(Ordering::SeqCst) != REBOOT_IDLE {
                    self.set_reboot_mmio_live(&power_guard, false);
                    return Err(Status::BAD_STATE);
                }
                self.quiesce(GbpaPolicy::Abort);
            }

            // Look at what the hardware is. `cmdq_lock` is not held for this: making BTIs fit the
            // hardware takes their locks, which come before it. A command issued meanwhile is
            // dropped, as it has been since the instance was last on.
            let ids = IdRegs::read(&page0);
            match *guard.id_regs() {
                Some(cached) => self.assert_ids_unchanged(&cached, &ids),
                None => {
                    if let Err(status) = self.probe_first(&mut guard, &ids) {
                        // Returning `Err` leaves `power_state` off/not-probed, so the caller may
                        // cut power without calling `prepare_power_off`.
                        self.set_reboot_mmio_live(&power_guard, false);
                        return Err(status);
                    }
                    // It has been seen, and everything fits it, whatever becomes of the rest of
                    // this call: from here on it is an instance which is off, like any other.
                    *power_guard.as_mut().power_state_mut() = PowerState::Off;
                }
            }

            // Program it and enable it. `cmdq_lock` is held from here until the hardware is live,
            // so a command issued by another thread either was dropped before this point, in which
            // case the stores it follows precede the invalidation of every cache in `bring_up`, or
            // waits and is issued to live hardware.
            {
                ksync::lock!(let mut cmdq_guard = self.lock_cmdq_lock());
                if REBOOT_STATE.load(Ordering::Acquire) != REBOOT_IDLE {
                    self.set_reboot_mmio_live(&power_guard, false);
                    return Err(Status::BAD_STATE);
                }
                if let Err(status) = self.bring_up(&guard, &mut cmdq_guard) {
                    self.set_reboot_mmio_live(&power_guard, false);
                    return Err(status);
                }
            }
            *power_guard.as_mut().power_state_mut() = PowerState::On;
            if first {
                self.log_enabled(&guard, &ids, self.caps());
            } else {
                dprintf!(INFO, "{} : re-initialized after power-on\n", self.name());
            }
        }
        // The event queue's interrupt is raised when the queue stops being empty. A record
        // written between the queue being enabled and its interrupt being enabled raised none,
        // and with it sitting there no later record would either. Schedule once lock-free.
        self.event_worker.schedule();
        Ok(())
    }

    /// `SMMU_GBPA` configured for bypass with incoming transaction attributes (`ABORT = 0`,
    /// `SHCFG = 0b01`, all other fields zero, `Update = 0`).
    #[inline]
    fn gbpa_bypass_incoming() -> Gbpa {
        let mut gbpa = Gbpa::from_value(0);
        gbpa.set_shcfg(GBPA_SHCFG_USE_INCOMING);
        gbpa
    }

    /// Captures the boot-time `SMMU_GBPA` value (with `Update == 0` and reserved bits zeroed) to
    /// restore on warm reboot when `SMMU_CR0.SMMUEN == 0` at boot.
    ///
    /// Per ARM IHI 0070H.a section 6.3.15, type/shareability/allocation override fields
    /// (`SHCFG`, `ALLOCCFG`, `MTCFG`, `MemAttr`) are gated by `SMMU_IDR1.ATTR_TYPES_OVR`, while
    /// permission override fields (`INSTCFG`, `PRIVCFG`) are gated by `SMMU_IDR1.ATTR_PERMS_OVR`.
    /// When `ABORT != 0`, attribute fields are ignored and incoming attributes are paired with
    /// `ABORT = 1`.
    pub(crate) fn capture_reboot_gbpa(gbpa: Gbpa, idr1: Idr1) -> Gbpa {
        let mut saved = Self::gbpa_bypass_incoming();
        if gbpa.abort() != 0 {
            saved.set_abort(1);
            return saved;
        }
        if idr1.attr_types_ovr() != 0 {
            saved
                .set_shcfg(gbpa.shcfg())
                .set_alloccfg(gbpa.alloccfg())
                .set_mtcfg(gbpa.mtcfg())
                .set_memattr(gbpa.memattr());
        }
        if idr1.attr_perms_ovr() != 0 {
            saved.set_instcfg(gbpa.instcfg()).set_privcfg(gbpa.privcfg());
        }
        saved
    }

    /// Claims a reusable same-base tombstone node or allocates and pushes a new node in
    /// [`REBOOT_HEAD`] for this instance so [`Self::quiesce_for_reboot`] can disable it lock-free
    /// before `power_reboot`.
    fn register_reboot_slot(
        &self,
        power_guard: &mut Pin<&mut SmmuV3PowerLockGuard<'_>>,
        page0_vaddr: usize,
        reboot_gbpa: u32,
        mmio_live: bool,
    ) -> Result<(), Status> {
        if page0_vaddr == 0 {
            return Ok(());
        }
        let packed = pack_reboot_state(true, mmio_live, reboot_gbpa);
        if let Some(node) = *power_guard.reboot_node() {
            assert_eq!(node.page0_vaddr, page0_vaddr);
            node.state.store(packed, Ordering::SeqCst);
            if mmio_live {
                SmmuEnv::device_memory_barrier();
            }
            return Ok(());
        }
        let mut cur = REBOOT_HEAD.load(Ordering::Acquire);
        while !cur.is_null() {
            // SAFETY: Nodes in `REBOOT_HEAD` are immortal (`kalloc::Box::into_raw`, never freed),
            // and `page0_vaddr` and `next` are immutable once published.
            let node: &'static RebootNode = unsafe { &*cur };
            if node.page0_vaddr == page0_vaddr
                && node
                    .state
                    .compare_exchange(0, packed, Ordering::SeqCst, Ordering::Relaxed)
                    .is_ok()
            {
                if mmio_live {
                    SmmuEnv::device_memory_barrier();
                }
                *power_guard.as_mut().reboot_node_mut() = Some(node);
                return Ok(());
            }
            cur = node.next.load(Ordering::Relaxed);
        }
        let boxed = kalloc::Box::try_new(RebootNode {
            page0_vaddr,
            state: AtomicU64::new(packed),
            next: AtomicPtr::new(core::ptr::null_mut()),
        })
        .map_err(|_| Status::NO_MEMORY)?;
        let node_ptr = kalloc::Box::into_raw(boxed);
        let mut head = REBOOT_HEAD.load(Ordering::Acquire);
        loop {
            // SAFETY: `node_ptr` is uniquely owned until the `Release` CAS publishes it.
            unsafe { (*node_ptr).next.store(head, Ordering::Relaxed) };
            match REBOOT_HEAD.compare_exchange_weak(
                head,
                node_ptr,
                Ordering::Release,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => head = actual,
            }
        }
        if mmio_live {
            SmmuEnv::device_memory_barrier();
        }
        // SAFETY: `node_ptr` is immortal (`kalloc::Box::into_raw`, never freed) and now published
        // in `REBOOT_HEAD`.
        *power_guard.as_mut().reboot_node_mut() = Some(unsafe { &*node_ptr });
        Ok(())
    }

    /// Updates the `REBOOT_SLOT_LIVE` flag in this instance's [`REBOOT_HEAD`] node, if registered.
    #[inline]
    fn set_reboot_mmio_live(&self, power_guard: &SmmuV3PowerLockGuard<'_>, live: bool) {
        if let Some(node) = *power_guard.reboot_node() {
            if live {
                node.state.fetch_or(REBOOT_SLOT_LIVE, Ordering::SeqCst);
                SmmuEnv::device_memory_barrier();
            } else {
                node.state.fetch_and(!REBOOT_SLOT_LIVE, Ordering::SeqCst);
            }
        }
    }

    /// Marks this instance's [`REBOOT_HEAD`] node unclaimed during `teardown()` so it can be
    /// reused by a later instance at the same `page0_vaddr` without freeing memory that a
    /// lock-free traversal could read.
    fn unregister_reboot_slot(&self, power_guard: &mut Pin<&mut SmmuV3PowerLockGuard<'_>>) {
        if let Some(slot) = power_guard.as_mut().reboot_node_mut().take() {
            slot.state.store(0, Ordering::Release);
        }
    }

    /// Returns the total number of allocated nodes currently in [`REBOOT_HEAD`] (both active and
    /// reusable tombstones). For tests verifying unbounded registration and tombstone reuse.
    #[cfg(any(ktest, not(is_kernel)))]
    pub(crate) fn reboot_node_count_for_test() -> usize {
        let mut count = 0;
        let mut cur = REBOOT_HEAD.load(Ordering::Acquire);
        while !cur.is_null() {
            count += 1;
            // SAFETY: Nodes in `REBOOT_HEAD` are immortal, and `next` is immutable once published.
            cur = unsafe { (*cur).next.load(Ordering::Relaxed) };
        }
        count
    }

    /// Resets [`REBOOT_STATE`] back to [`REBOOT_IDLE`] between host/kernel test cases so a single
    /// test process can exercise multiple warm-reboot quiesce scenarios.
    #[cfg(any(ktest, not(is_kernel)))]
    pub(crate) fn reset_reboot_state_for_test() {
        REBOOT_STATE.store(REBOOT_IDLE, Ordering::Release);
    }

    /// Lock-free, non-blocking, non-panicking quiesce of every currently powered and enabled
    /// SMMUv3 instance for warm reboot (`platform_specific_halt` before `power_reboot`).
    ///
    /// On firmware whose PSCI `SYSTEM_RESET` does not reset the SMMU (e.g. AP-only domain reset),
    /// an SMMUv3 left enabled by this driver would stay enabled pointing at stale kernel tables
    /// with `SMMU_GBPA.ABORT = 1`, aborting the next boot stage's DMA.
    ///
    /// Unlike [`Self::prepare_power_off`], this takes no locks, never sleeps, and never panics:
    ///
    /// - Instances that are `Disabled`, `OFF_AT_BOOT` and not yet powered, or already prepared for
    ///   power-off (`REBOOT_SLOT_LIVE` clear) are skipped without touching their MMIO registers.
    /// - For each live instance, atomically consumes `REBOOT_SLOT_LIVE` (so a synchronous abort
    ///   re-entering `platform_specific_halt` cannot fault-loop on the same SMMU), sets
    ///   `SMMU_GBPA` to the boot-captured value (when `SMMUEN == 0` at boot) or bypass with
    ///   incoming attributes (`ABORT = 0`, `SHCFG = 0b01`), disables translation and queues
    ///   (`SMMU_CR0 = 0`, clearing `SMMUEN` before `ATSCHK` when restoring `ABORT == 1` with
    ///   `ATSCHK` set), and disables interrupts (`SMMU_IRQ_CTRL = 0`), using boot-clock bounded
    ///   pure-spin waits on `GBPA.Update`, `CR0ACK`, and `IRQ_CTRLACK`, followed by a trailing
    ///   `device_memory_barrier`.
    pub fn quiesce_for_reboot() {
        let me = SmmuEnv::curr_cpu_num();
        match REBOOT_STATE.compare_exchange(REBOOT_IDLE, me, Ordering::SeqCst, Ordering::Acquire) {
            Ok(_) => {}
            Err(REBOOT_DONE) => return,
            Err(owner) if owner == me => {
                // Same-CPU re-entry (e.g. synchronous abort on one SMMU re-entered
                // `platform_specific_halt`): continue walking `REBOOT_HEAD` so remaining SMMUs
                // are still quiesced; the faulting slot's `LIVE` bit was already consumed.
            }
            Err(_) => {
                // Another CPU is already quiescing; wait (bounded) so we do not enter
                // `power_reboot` early.
                let _ = spin_until_bounded(|| REBOOT_STATE.load(Ordering::Acquire) == REBOOT_DONE);
                return;
            }
        }

        let mut cur = REBOOT_HEAD.load(Ordering::Acquire);
        while !cur.is_null() {
            // SAFETY: Nodes in `REBOOT_HEAD` are immortal (`kalloc::Box::into_raw`, never freed),
            // and `page0_vaddr` and `next` are immutable once published.
            let slot = unsafe { &*cur };
            cur = slot.next.load(Ordering::Relaxed);
            let prev = slot.state.fetch_and(!REBOOT_SLOT_LIVE, Ordering::SeqCst);
            if (prev & REBOOT_SLOT_LIVE) == 0 {
                continue;
            }
            let target_gbpa = prev as u32;
            // SAFETY: `slot.page0_vaddr` came from `SmmuV3::init_software`'s validated static
            // peripheral-map / host-test region of size `SMMU_V3_REG_PAGE_SIZE`, is immutable, and
            // `REBOOT_SLOT_LIVE` was set only while the instance was powered and driven by this
            // driver. Writing `GBPA`, `CR0 = 0`, and `IRQ_CTRL = 0` during terminal reboot upholds
            // SMMU invariants.
            let page0 = unsafe { SmmuMmio::with_size(slot.page0_vaddr, SMMU_V3_REG_PAGE_SIZE) };

            if spin_until_bounded(|| Gbpa::read_from(&page0).update() == 0) {
                let mut gbpa = Gbpa::from_value(target_gbpa);
                gbpa.set_update(1).write_to(&page0);
                let _ = spin_until_bounded(|| Gbpa::read_from(&page0).update() == 0);
            }

            SmmuEnv::device_memory_barrier();
            if spin_until_bounded(|| {
                Cr0::read_from(&page0).reg_value() == Cr0Ack::read_from(&page0).reg_value()
            }) {
                let mut cr0 = Cr0::read_from(&page0);
                let mut cr0_ready = true;
                if Gbpa::from_value(target_gbpa).abort() != 0
                    && cr0.smmuen() != 0
                    && cr0.atschk() != 0
                {
                    cr0.set_smmuen(0).write_to(&page0);
                    cr0_ready = spin_until_bounded(|| Cr0Ack::read_from(&page0).smmuen() == 0);
                }
                if cr0_ready {
                    Cr0::from_value(0).write_to(&page0);
                    let _ = spin_until_bounded(|| Cr0Ack::read_from(&page0).reg_value() == 0);
                }
            }

            if spin_until_bounded(|| {
                IrqCtrl::read_from(&page0).reg_value() == IrqCtrlAck::read_from(&page0).reg_value()
            }) {
                IrqCtrl::from_value(0).write_to(&page0);
                let _ = spin_until_bounded(|| IrqCtrlAck::read_from(&page0).reg_value() == 0);
            }
        }

        // Ensure all Device MMIO writes complete before `power_reboot` executes `smc`/`hvc`.
        SmmuEnv::device_memory_barrier();
        REBOOT_STATE.store(REBOOT_DONE, Ordering::Release);
    }

    // Checks that the ID registers read as they did when the hardware was first looked at.
    fn assert_ids_unchanged(&self, cached: &IdRegs, now: &IdRegs) {
        let difference = compare_id_regs(cached, now);
        if difference == IdsDifference::None {
            return;
        }
        // The ID registers describe fixed silicon, with one exception: `IDR0.STALL_MODEL`
        // reads differently while Secure state has `SMMU_S_CR0.NSSTALLD` set (section 3.12),
        // and Secure state's registers are lost with the power too. So on working hardware
        // whose Secure firmware has restored its side they read the same after every power
        // cycle. A difference means that Secure firmware had not done so when we were called
        // (`NSSTALLD`, and nothing else, if `STALL_MODEL` is all that differs); or that the
        // registers were read before the instance's power, clock or reset had settled; or that
        // a different power domain was brought up, and these are the registers of an instance
        // which is still off; or that the hardware or the bus returns bad data without
        // reporting an error. Each is a bug in power sequencing or firmware, or a hardware
        // fault, and none is a state to continue from: the stream table, the queues and every
        // stream table entry (`S1STALLD` among its fields) were made for the capabilities we
        // cached. The hardware is aborting every transaction at this point.
        //
        // Once a system's power sequencing is right, the chance of this panic in production is
        // essentially nil.
        panic!(
            "{} : ID registers changed across a power cycle (IDR0 {:#010x} -> {:#010x}, \
             IDR1 {:#010x} -> {:#010x}, IDR3 {:#010x} -> {:#010x}, IDR5 {:#010x} -> {:#010x}, \
             AIDR {:#010x} -> {:#010x}). {}",
            self.name(),
            cached.idr0,
            now.idr0,
            cached.idr1,
            now.idr1,
            cached.idr3,
            now.idr3,
            cached.idr5,
            now.idr5,
            cached.aidr,
            now.aidr,
            if difference == IdsDifference::StallModelOnly {
                "Only IDR0.STALL_MODEL differs: Secure firmware must restore SMMU_S_CR0.NSSTALLD \
                 before the instance is re-initialized."
            } else {
                "It was re-initialized before it was ready, or is not the instance which was \
                 powered."
            }
        );
    }

    // Finds out what the hardware is, for an instance which was off at boot and is being
    // powered for the first time, and makes everything built so far fit it: the stream table,
    // and the context descriptor of every BTI. The hardware is disabled and has read nothing.
    //
    // May be called again after a failure.
    fn probe_first(
        &self,
        guard: &mut Pin<&mut SmmuV3LockGuard<'_>>,
        ids: &IdRegs,
    ) -> Result<(), Status> {
        self.check_supported(ids)?;
        let mut caps = HwCaps::from_ids(ids);
        let expected = self.init_state().expected;

        // Where the boot data said what the hardware would be, callers have been answered
        // accordingly since boot, and what they see must not change now.
        if let Some(sid_bits) = expected.sid_bits {
            match compare_expected_sid_bits(sid_bits, ids.idr1().sidsize()) {
                ExpectedMatch::Equal => {}
                ExpectedMatch::HardwareBetter => {
                    dprintf!(
                        INFO,
                        "{} : has {} stream ID bits; the boot data expected {}, and that stays the \
                         limit.\n",
                        self.name(),
                        ids.idr1().sidsize(),
                        sid_bits
                    );
                    caps.sid_bits = sid_bits.min(MAX_STREAM_ID_BITS);
                }
                ExpectedMatch::HardwareWorse => {
                    // BTIs may have been created for stream IDs this hardware does not have.
                    // The boot data is wrong and has to be fixed, rather than left for whoever
                    // happens to read a log. It describes fixed silicon, so data which has been
                    // right once is right on every boot: this fires the first time the instance
                    // is powered during bring-up of a board, if it fires at all, and the chance
                    // of it in production is essentially nil.
                    panic!(
                        "{} : has {} stream ID bits, fewer than the {} the boot data promised",
                        self.name(),
                        ids.idr1().sidsize(),
                        sid_bits
                    );
                }
            }
        }
        if let Some(ovr) = expected.attr_perms_ovr {
            match compare_expected_flag(ovr, caps.forces_unprivileged) {
                ExpectedMatch::Equal => {}
                ExpectedMatch::HardwareBetter => {
                    dprintf!(
                        INFO,
                        "{} : has SMMU_IDR1.ATTR_PERMS_OVR; the boot data expected it not to, and \
                         pins which need it stay refused.\n",
                        self.name()
                    );
                    // Only what callers are told. The stream table entries do force every
                    // stream to unprivileged, since the hardware can (`ste_dw1_for`).
                    caps.forces_unprivileged = false;
                }
                ExpectedMatch::HardwareWorse => {
                    // Pins may have been accepted which this hardware cannot enforce: mappings
                    // a device could read although they deny reading. As above: the boot data
                    // is wrong and has to be fixed, it describes fixed silicon, and the chance
                    // of this in production is essentially nil.
                    panic!(
                        "{} : lacks SMMU_IDR1.ATTR_PERMS_OVR, which the boot data promised",
                        self.name()
                    );
                }
            }
        }

        // The queues first: they are the only allocation left which the stream table does not
        // depend on, and what follows them must not be left half done. Should this fail, or the
        // next step, nothing has changed, and the call can be made again.
        let queues_ready = {
            ksync::lock!(let cmdq_guard = self.lock_cmdq_lock());
            cmdq_guard.cmdq().is_initialized()
        };
        if !queues_ready {
            self.init_queues(ids)?;
        }
        guard.as_mut().stream_table_mut().finalize(
            caps.sid_bits,
            ids.idr0().st_level() != IDR0_ST_LEVEL_LINEAR,
            Self::ste_dw1_for(ids),
        )?;

        // Nothing can fail from here on: the stream table and the capabilities callers are
        // told of change together.
        self.caps.store(caps.pack(), Ordering::Release);
        *guard.as_mut().id_regs_mut() = Some(*ids);
        for bti in guard.bti_list().iter() {
            bti.finalize_for_hw(caps.asid16, caps.ips, caps.sid_bits);
            if caps.sid_bits < 32 && bti.stream_ids().iter().any(|sid| (sid >> caps.sid_bits) != 0)
            {
                // Only without an expected number of stream ID bits. No transaction can carry
                // such an ID, so the BTI is harmless; it is also useless. The hardware is never
                // told of its entries, nor sent a command which names them
                // (`StreamGroup::cfgi_cmds`).
                dprintf!(
                    INFO,
                    "{} : WARNING - BTI {:#x} names stream IDs beyond the {} bits this SMMU turned \
                     out to have.\n",
                    self.name(),
                    bti.bti_id(),
                    caps.sid_bits
                );
            }
        }
        Ok(())
    }

    fn register_irqs(&self) -> Result<(), Status> {
        for i in 0..NUM_IRQS {
            // As for SMMUv2, establish ownership with `register_int_handler` (`irq_lock` dropped)
            // before mutating interrupt state, then mask and configure the interrupt with
            // `irq_lock` held (interrupts off). Registering first ensures an `ALREADY_BOUND`
            // collision leaves an existing owner's mask and trigger/polarity configuration
            // untouched.
            let (def, v_ptr, duplicates_eventq) = {
                ksync::lock!(let irq_guard = self.lock_irq_lock());
                let vec = irq_guard.irqs()[i];
                if vec.sources == 0 {
                    continue;
                }
                let def = vec.irq_def;
                let duplicates_eventq = i == 1 && def.num == irq_guard.irqs()[0].irq_def.num;
                // SAFETY: `irq_cookies` is a fixed-size array initialized once in `init` before
                // any handler is registered; raw pointer projection creates no `&` or `&mut`.
                let v_ptr = unsafe { (&raw mut (*self.irq_cookies.get())[i]).cast::<c_void>() };
                (def, v_ptr, duplicates_eventq)
            };

            // `irq_lock` is dropped before registering our interrupt handler; see the comment
            // in the SMMUv2 driver's `register_irqs`.
            // SAFETY: `v_ptr` points to `irq_cookies[i]`, which remains valid until
            // `unregister_interrupts` completes.
            if let Err(status) = unsafe { SmmuEnv::register_int_handler(def.num, v_ptr, irq_thunk) }
            {
                let hint = if status != Status::ALREADY_BOUND {
                    ""
                } else if duplicates_eventq {
                    " The boot data names the same interrupt line for eventq and gerror; a shared \
                     event/error line must be described with COMBINED_IRQ."
                } else {
                    " Another driver or SMMU instance already holds this interrupt line; each \
                     interrupt must be unique."
                };
                dprintf!(
                    INFO,
                    "{} : Failed to register IRQ num {:#04x} (flags {:#04x}, err {}).{}\n",
                    self.name(),
                    def.num,
                    def.flags.bits(),
                    status.into_raw(),
                    hint
                );
                return Err(status);
            }

            ksync::lock!(let mut irq_guard = self.lock_irq_lock());
            // Mark registered immediately so `teardown()` -> `unregister_interrupts()` cleans up
            // this handler if `mask_interrupt` or `configure_interrupt` fails below.
            irq_guard.as_mut().irqs_mut()[i].registered = true;

            if let Err(status) = SmmuEnv::mask_interrupt(def.num) {
                dprintf!(
                    INFO,
                    "{} : Failed to mask IRQ num {:#04x} (flags {:#04x}, err {}).\n",
                    self.name(),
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
                    "{} : Failed to configure IRQ num {:#04x} (flags {:#04x}, err {}). {}\n",
                    self.name(),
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

    fn unregister_interrupts(&self) {
        for i in 0..NUM_IRQS {
            let maybe_def = {
                ksync::lock!(let irq_guard = self.lock_irq_lock());
                let v = &irq_guard.irqs()[i];
                if v.registered { Some(v.irq_def) } else { None }
            };
            if let Some(def) = maybe_def {
                let _ = SmmuEnv::mask_interrupt(def.num);
                if let Err(err) = SmmuEnv::unregister_int_handler(def.num) {
                    panic!(
                        "{} : Failed to unregister IRQ num {:#04x} (flags {:#04x}, err {}) during \
                         shutdown.",
                        self.name(),
                        def.num,
                        def.flags.bits(),
                        err.into_raw()
                    );
                }
                ksync::lock!(let mut irq_guard = self.lock_irq_lock());
                irq_guard.as_mut().irqs_mut()[i].registered = false;
            }
        }
    }

    /// Issues `cmds` to the hardware in order and, if `sync` is set, waits until all of them
    /// have taken effect.
    ///
    /// May be called with `SmmuV3Bti::lock` held. Must be called from thread context with no
    /// spinlock held (so not with `irq_lock`): the wait for the hardware sleeps with bounded
    /// backoff once it has lasted longer than the hardware normally takes (`utils::poll_until`).
    ///
    /// While the hardware is not in use (`PowerState`), this does nothing.
    ///
    /// A command queue error is fatal. It means either that this driver built a command the
    /// hardware rejects, or that the hardware cannot read the queue; in both cases the hardware
    /// has stopped consuming commands and no invalidation will ever complete again. So is the
    /// hardware not consuming the commands within `utils::POLL_TIMEOUT_NS`: memory whose
    /// invalidation has not completed cannot be released, so there is nothing to carry on with.
    pub(crate) fn issue_cmds<I: IntoIterator<Item = Cmd>>(&self, cmds: I, sync: bool) {
        SmmuEnv::assert_may_block("SMMUv3 commands issued");
        ksync::lock!(let mut cmdq_guard = self.lock_cmdq_lock());
        if !*cmdq_guard.hw_live() {
            core::hint::cold_path();
            // The hardware is without power, or disabled and about to be. It holds nothing to
            // invalidate that it could use: every cache is emptied before it is enabled again
            // (`bring_up`), after whatever store this command was to follow. See `PowerState`.
            return;
        }
        self.issue_cmds_locked(&mut cmdq_guard, cmds, sync);
    }

    // As `issue_cmds`, for a caller which holds `cmdq_lock` and knows the command queue to be
    // enabled.
    fn issue_cmds_locked<I: IntoIterator<Item = Cmd>>(
        &self,
        cmdq_guard: &mut Pin<&mut SmmuV3CmdqLockGuard<'_>>,
        cmds: I,
        sync: bool,
    ) {
        if let Err(err) = cmdq_guard.as_mut().cmdq_mut().issue(cmds, sync) {
            if err.timed_out {
                // No test reaches this panic, or the ones in `write_cr0`, `write_irq_ctrl` and
                // `write_gbpa`: a panic in the driver would leave state behind which the host
                // tests share. What is tested is `utils::poll_until`, which decides it: that it
                // reports failure after the time limit and not before, having polled once more
                // after the limit. Each caller does nothing with that failure but panic.
                panic!(
                    "{} : the command queue stopped at index {:#x} without reporting an error \
                     (next command {:#018x} {:#018x})",
                    self.name(),
                    err.cons,
                    err.cmd.dw0.reg_value(),
                    err.cmd.dw1.reg_value()
                );
            }
            panic!(
                "{} : command queue error {} at index {:#x} (command {:#018x} {:#018x})",
                self.name(),
                err.code,
                err.cons,
                err.cmd.dw0.reg_value(),
                err.cmd.dw1.reg_value()
            );
        }
    }

    fn handle_irq(&self, sources: u32) {
        if (sources & IRQ_SOURCE_GERROR) != 0 {
            self.handle_gerror_irq();
        }
        if (sources & IRQ_SOURCE_EVENTQ) != 0 {
            self.handle_eventq_irq();
        }
    }

    fn handle_gerror_irq(&self) {
        let page0 = self.page0();
        let (gerror, active) = {
            // The registers are only touched under `irq_lock`, and only while `irq_live`: a
            // power transition clears that under the same lock before the hardware may lose
            // power, so this cannot be reading a register as it goes.
            ksync::lock!(let irq_guard = self.lock_irq_lock());
            if !*irq_guard.irq_live() {
                core::hint::cold_path();
                // Mask the line in case it was left unmasked (e.g. by firmware before
                // `register_irqs` reaches `mask_interrupt`) so a level-triggered line cannot
                // livelock on EOI.
                for vec in irq_guard.irqs().iter() {
                    if (vec.sources & IRQ_SOURCE_GERROR) != 0 {
                        let _ = SmmuEnv::mask_interrupt(vec.irq_def.num);
                    }
                }
                return;
            }
            // An error is active while its bit differs between GERROR and GERRORN, and is
            // acknowledged by making them equal again.
            let gerror = Gerror::read_from(&page0);
            let active =
                Gerror::from_value(gerror.reg_value() ^ GerrorN::read_from(&page0).reg_value());
            if active.reg_value() == 0 {
                return;
            }
            if active.cmdq_err() == 0 {
                GerrorN::from_value(gerror.reg_value()).write_to(&page0);
            }
            (gerror, active)
        };

        dprintf!(
            INFO,
            "{}: Global error(s) reported (GERROR = {:#010x}, active = {:#010x})\n",
            self.name(),
            gerror.reg_value(),
            active.reg_value()
        );
        if active.cmdq_err() != 0 {
            // The hardware has stopped consuming commands. Whoever is waiting for a command to
            // complete notices this too, and treats it as fatal; so do we.
            let cons = CmdqCons::read_from(&page0);
            panic!(
                "{} : command queue error {} at index {:#x} reported by global error interrupt",
                self.name(),
                cons.err(),
                cons.rd()
            );
        }
        if active.eventq_abt_err() != 0 {
            dprintf!(
                INFO,
                "{}: The SMMU could not write to its event queue; events may have been lost.\n",
                self.name()
            );
        }
        if active.msi_eventq_abt_err() != 0 || active.msi_gerror_abt_err() != 0 {
            dprintf!(
                INFO,
                "{}: An SMMU MSI write aborted; interrupts may have been lost.\n",
                self.name()
            );
        }
        if active.sfm_err() != 0 {
            dprintf!(INFO, "{}: The SMMU has entered Service Failure Mode.\n", self.name());
        }
        let mut handled = Gerror::from_value(0);
        handled
            .set_cmdq_err(1)
            .set_eventq_abt_err(1)
            .set_msi_eventq_abt_err(1)
            .set_msi_gerror_abt_err(1)
            .set_sfm_err(1);
        if (active.reg_value() & !handled.reg_value()) != 0 {
            dprintf!(INFO, "{}: Unexpected global error(s).\n", self.name());
        }
    }

    /// Takes records out of the hardware's event queue into the ring, as many as fit, and tells
    /// the hardware it has them.
    fn fill_event_ring(&self, irq_guard: &mut Pin<&mut SmmuV3IrqLockGuard<'_>>) {
        let len = *irq_guard.event_ring_len();
        if len < EVENT_RING_SIZE {
            // SAFETY: `irq_guard` holds `self.irq_lock` continuously across this block, and
            // `self.event_queue` and `self.event_ring` are disjoint fields of `SmmuV3`, so
            // projecting mutable references to both simultaneously does not alias.
            let added = unsafe {
                let token = irq_guard.as_mut().token_mut();
                let queue = &mut *self.event_queue.as_mut_ptr(token);
                let ring = &mut *self.event_ring.as_mut_ptr(token);
                queue.pop_batch(&mut ring[len..])
            };
            *irq_guard.as_mut().event_ring_len_mut() = len + added;
        }
        irq_guard.as_mut().event_queue_mut().commit();
        if irq_guard.as_mut().event_queue_mut().take_overflow() {
            *irq_guard.as_mut().event_overflowed_mut() = true;
        }
    }

    /// The event queue interrupt handler. It does as little as an interrupt handler can: it
    /// moves records to where the event worker will find them, and wakes the worker. Everything
    /// which acts on a record (logging it, changing its BTI's mode) needs the command queue or a
    /// mutex, and so runs in `drain_events_bounded` / `process_events`, on a thread.
    fn handle_eventq_irq(&self) {
        {
            ksync::lock!(let mut irq_guard = self.lock_irq_lock());
            if !*irq_guard.irq_live() {
                core::hint::cold_path();
                // Mask the line in case it was left unmasked (e.g. by firmware before
                // `register_irqs` reaches `mask_interrupt`) so a level-triggered line cannot
                // livelock on EOI.
                for vec in irq_guard.irqs().iter() {
                    if (vec.sources & IRQ_SOURCE_EVENTQ) != 0 {
                        let _ = SmmuEnv::mask_interrupt(vec.irq_def.num);
                    }
                }
                return;
            }
            self.fill_event_ring(&mut irq_guard);
            if *irq_guard.event_ring_len() == EVENT_RING_SIZE && !*irq_guard.eventq_masked() {
                // More records may be waiting, and a device can produce them as fast as we can
                // take them. Stop here, and keep the interrupt quiet until the worker has
                // emptied the queue: it unmasks the interrupt when it has.
                let vector = irq_guard.irqs()[0].irq_def.num;
                if SmmuEnv::mask_interrupt(vector).is_ok() {
                    *irq_guard.as_mut().eventq_masked_mut() = true;
                }
            }
        }
        self.event_worker.schedule();
    }

    /// Drains every record the interrupt handler has set aside and any still in the hardware's
    /// queue, dispatching each to its owning BTI in order. Runs in thread context under
    /// `event_lock` so `event_worker`, `SmmuV3Bti::release_quarantine`, `shutdown_bti`, and
    /// `prepare_power_off` never race mid-batch.
    pub(crate) fn process_events(&self) {
        let _ = self.process_events_bounded(None);
    }

    /// Drains every pending event record under `event_lock`, then runs `f` while still holding
    /// `event_lock` so no concurrent event-worker dispatch can interleave between the drain and
    /// `f`.
    pub(crate) fn process_events_and_then<R>(&self, f: impl FnOnce() -> R) -> R {
        ksync::lock!(let mut event_guard = self.lock_event_lock());
        let _ = self.process_events_bounded_locked(&mut event_guard, None);
        f()
    }

    /// Drains up to [`MAX_BATCHES_PER_DPC_TURN`] batches of pending event records under
    /// `event_lock`, re-scheduling `event_worker` if more records remain.
    pub(crate) fn drain_events_bounded(&self) {
        if self.process_events_bounded(Some(MAX_BATCHES_PER_DPC_TURN)) {
            self.event_worker.schedule();
        }
    }

    /// Drains event records under `event_lock`. When `max_batches` is `Some(limit)`, stops after
    /// dispatching `limit` batches if more records (or an unreported overflow) remain, leaving
    /// `eventq_masked` untouched and returning `true` so the caller can re-schedule another DPC
    /// turn.
    fn process_events_bounded(&self, max_batches: Option<usize>) -> bool {
        ksync::lock!(let mut event_guard = self.lock_event_lock());
        self.process_events_bounded_locked(&mut event_guard, max_batches)
    }

    fn process_events_bounded_locked(
        &self,
        event_guard: &mut core::pin::Pin<&mut SmmuV3EventLockGuard<'_>>,
        max_batches: Option<usize>,
    ) -> bool {
        let mut batches_dispatched = 0usize;
        loop {
            let mut records = [EventRecord::default(); EVENT_RING_SIZE];
            let count;
            let overflowed;
            let mut poll_combined_gerror = false;
            let mut unmasked = false;
            let mut unmask_err: Option<(u32, Status)> = None;
            {
                ksync::lock!(let mut irq_guard = self.lock_irq_lock());
                if !irq_guard.event_queue().is_initialized() || !*irq_guard.irq_live() {
                    return false;
                }
                if *irq_guard.event_ring_len() == 0 {
                    self.fill_event_ring(&mut irq_guard);
                }
                if max_batches.is_some_and(|limit| batches_dispatched >= limit)
                    && (*irq_guard.event_ring_len() != 0 || *irq_guard.event_overflowed())
                {
                    return true;
                }
                count = *irq_guard.event_ring_len();
                records[..count].copy_from_slice(&irq_guard.event_ring()[..count]);
                *irq_guard.as_mut().event_ring_len_mut() = 0;
                overflowed = core::mem::take(&mut *irq_guard.as_mut().event_overflowed_mut());
                if count == 0 && *irq_guard.eventq_masked() {
                    // The queue is empty. The interrupt is raised when it next stops being so.
                    let vector = irq_guard.irqs()[0].irq_def.num;
                    let combined = (irq_guard.irqs()[0].sources & IRQ_SOURCE_GERROR) != 0;
                    match SmmuEnv::unmask_interrupt(vector) {
                        Ok(()) => {
                            *irq_guard.as_mut().eventq_masked_mut() = false;
                            poll_combined_gerror = combined;
                            unmasked = true;
                        }
                        Err(status) => {
                            unmask_err = Some((vector, status));
                        }
                    }
                }
            }
            SmmuEnv::test_point("v3.process_events.batch_popped");

            if let Some((vector, status)) = unmask_err {
                dprintf!(
                    INFO,
                    "WARNING: {} failed to unmask event IRQ {:#04x} (err {})\n",
                    self.name(),
                    vector,
                    status.into_raw()
                );
            }

            if poll_combined_gerror {
                // An edge-triggered global error raised while the combined vector was masked may
                // not re-pend on unmask; poll `SMMU_GERROR` once now.
                self.handle_gerror_irq();
            }

            if overflowed {
                dprintf!(
                    INFO,
                    "{}: The event queue overflowed; some events have been lost.\n",
                    self.name()
                );
            }
            if count == 0 {
                if unmasked {
                    // An edge-triggered event queued between `fill_event_ring` and
                    // `unmask_interrupt` may not re-pend on unmask; take one more pass to drain
                    // anything that arrived before unmask completed.
                    continue;
                }
                return false;
            }
            for record in &records[..count] {
                self.dispatch_event(event_guard, record);
            }
            batches_dispatched += 1;
        }
    }

    /// Tells the BTI which owns the stream of an event record about it.
    fn dispatch_event(
        &self,
        event_guard: &mut core::pin::Pin<&mut SmmuV3EventLockGuard<'_>>,
        record: &EventRecord,
    ) {
        let target = {
            ksync::lock!(let guard = self.lock_lock());
            guard
                .bti_list()
                .iter()
                .find(|bti| bti.stream_ids().contains(record.stream_id()))
                .map(RefPtr::from_ref)
        };

        if let Some(bti) = target {
            // What the BTI does about it depends on the event and on the BTI. It may have been
            // shut down since we found it; it then ignores the event. Perform the hardware state
            // transition under `bti.lock`, then emit console I/O after dropping `bti.lock` (while
            // still holding `event_lock`).
            let deferred_log = {
                ksync::lock!(let mut bti_guard = bti.lock_lock());
                bti.handle_event_locked(&mut bti_guard, record)
            };
            bti.log_deferred_event(self, record, deferred_log);
        } else {
            // No BTI owns the stream, which should not happen, for these reasons:
            //
            // - Every stream table entry which no BTI owns rests in the abort state
            //   (`V == 1, Config == 0b000`), in which "incoming traffic is terminated without
            //   recording an event" (section 7.3.7). That covers ordinary transactions, ATS
            //   Translated transactions and translation requests (sections 3.9.1.2, 3.9.1.3),
            //   and transactions with a SubstreamID.
            // - A StreamID with no stream table entry at all (beyond the table, or under an
            //   invalid level 1 descriptor) would record `C_BAD_STREAMID`, and we have that
            //   switched off (`SMMU_CR2.RECINVSID == 0`).
            //
            // So a device cannot cause this by anything it sends, with one exception the
            // architecture leaves open: `F_UUT`, an unsupported transaction type, is recorded
            // for IMPLEMENTATION DEFINED reasons and may not depend on the stream's entry.
            //
            // What is left is an event recorded just before its BTI was shut down (harmless),
            // or a sign that the stream table is not what we believe it to be (`C_BAD_STE`,
            // `F_STE_FETCH`). Because none of this can be driven by a device, short of `F_UUT`
            // on hardware which reports it this way, a flood of these is not expected. The
            // logging is limited all the same, for that hardware and for whatever else was not
            // foreseen: the first hundred are logged as they come, and one a second after that.
            // There is no stream to abort and nobody to quarantine, so limiting what is said is
            // all there is to do.
            let Some(not_logged) =
                event_guard.as_mut().unowned_event_log_mut().allow(SmmuEnv::monotonic_ns())
            else {
                return;
            };
            if not_logged != 0 {
                dprintf!(
                    INFO,
                    "{} : WARNING - {} event(s) for stream IDs no BTI owns were not logged.\n",
                    self.name(),
                    not_logged
                );
            }
            dprintf!(
                INFO,
                "{} : WARNING - received an event for stream ID {:#x}, but no BTI owns it.\n",
                self.name(),
                record.stream_id()
            );
            self.print_event(record, None);
        }
    }

    pub(crate) fn print_event(&self, record: &EventRecord, bti_name: Option<EscapedName<'_>>) {
        match bti_name {
            Some(name) => dprintf!(
                INFO,
                "{}: FAULT - {} ({:#04x}) from stream ID {:#x} (BTI \"{}\")\n",
                self.name(),
                event_code_to_string(record.code()),
                record.code(),
                record.stream_id(),
                name
            ),
            None => dprintf!(
                INFO,
                "{}: FAULT - {} ({:#04x}) from stream ID {:#x}\n",
                self.name(),
                event_code_to_string(record.code()),
                record.code(),
                record.stream_id()
            ),
        }
        if record.is_translation_fault() {
            let syndrome = record.syndrome();
            dprintf!(
                INFO,
                "{}: {} {} {} at address {:#018x}\n",
                self.name(),
                if syndrome.pnu() { "Privileged" } else { "Non-Privileged" },
                if syndrome.ind() { "instruction" } else { "data" },
                if syndrome.rnw() { "read" } else { "write" },
                record.input_addr()
            );
        } else {
            dprintf!(
                INFO,
                "{}: Event record: {:#018x} {:#018x} {:#018x} {:#018x}\n",
                self.name(),
                record.dw[0],
                record.dw[1],
                record.dw[2],
                record.dw[3]
            );
        }
    }

    /// Shuts down `bti`, drains bounded pending event queue records while keeping `bti` in
    /// `bti_list` in `BtiMode::Shutdown` so a concurrent `create_bti` cannot reuse its StreamIDs
    /// before stale events are drained, and then removes `bti` from this SMMU's BTI list.
    pub(crate) fn shutdown_bti(&self, bti: &SmmuV3Bti) {
        {
            ksync::lock!(let mut guard = self.lock_lock());
            assert!(guard.bti_list().iter().any(|b| core::ptr::eq(b, bti)));
            bti.shutdown(&mut guard);
        }
        self.drain_events_bounded();
        let removed = {
            ksync::lock!(let mut guard = self.lock_lock());
            assert!(guard.bti_list().iter().any(|b| core::ptr::eq(b, bti)));
            // SAFETY: `bti` was just verified to be in `self.bti_list` under `self.lock`.
            unsafe { guard.as_mut().bti_list_mut().erase(bti) }
        };
        assert!(removed.is_some());
        drop(removed);
    }

    /// Shuts down `bti` and removes it from this SMMU's BTI list without draining the event queue.
    pub(crate) fn shutdown_bti_without_drain(&self, bti: &SmmuV3Bti) {
        // When a BTI reaches end-of-life, we need to:
        // 1) Shut it down, which returns its context descriptor slot to the available pool.
        // 2) Remove the BTI from our list of active BTIs.
        //
        // If the event worker found this BTI before we took `lock`, the BTI either takes the
        // fault before `shutdown` below or ignores it afterwards: both run under the BTI's own
        // lock.
        let removed = {
            ksync::lock!(let mut guard = self.lock_lock());
            assert!(guard.bti_list().iter().any(|b| core::ptr::eq(b, bti)));
            bti.shutdown(&mut guard);
            // SAFETY: `bti` was just verified to be in `self.bti_list` under `self.lock`.
            unsafe { guard.as_mut().bti_list_mut().erase(bti) }
        };
        assert!(removed.is_some());
        drop(removed);
    }
}
