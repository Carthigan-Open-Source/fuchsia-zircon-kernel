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
use debug::dprintf;
use fbl::{
    DefaultObjectTag, DoublyLinkedList, DoublyLinkedListContainable, DoublyLinkedListNode,
    Recyclable, RefPtr, TrackingSize, pin_make_ref_counted,
};
#[cfg(is_kernel)]
use ksync::KMutexGuard;
use ksync::{KCell, KMutex, LockToken};
#[cfg(is_kernel)]
use pin_init::PinInit;
use pin_init::{pin_data, pinned_drop};
use zx_status::Status;

use crate::arm_smmu::common::env::SmmuWorker;
use crate::arm_smmu::common::irq::{IrqDef, configure_failure_hint};
use crate::arm_smmu::common::utils::{Bitmask128, BtiMode};
use crate::arm_smmu::common::{
    ArmSmmuMode, EscapedName, PAGE_SIZE_USIZE, SmmuEnv, SmmuRawMutex, SmmuRawSpinLock,
    ZX_RSRC_KIND_MMIO,
};
use crate::arm_smmu::v3::command_queue::CommandQueue;
use crate::arm_smmu::v3::context_descriptor::ContextDescriptor;
use crate::arm_smmu::v3::context_table::{ContextTable, MAX_CONTEXTS};
use crate::arm_smmu::v3::event_queue::{EVENTQ_MAX_LOG2SIZE, EventQueue};
use crate::arm_smmu::v3::registers::{
    Aidr, CR1_CACHE_WB, CR1_SH_INNER, CmdqCons, Cr0, Cr0Ack, Cr1, Cr2, EventqIrqCfg0,
    GBPA_ALLOCCFG_OVR, GBPA_SHCFG_NON_SHAREABLE, GBPA_SHCFG_USE_INCOMING, Gbpa, Gerror,
    GerrorIrqCfg0, GerrorN, IDR0_ST_LEVEL_LINEAR, IDR0_STALL_MODEL_BOTH, IDR0_STALL_MODEL_FORCED,
    IDR0_TTENDIAN_BIG_ONLY, IDR0_TTF_AARCH64, Idr0, Idr1, Idr3, Idr5, IrqCtrl, IrqCtrlAck,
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

/// Maximum number of handoff StreamID sets in [`ZbiDcfgArmSmmuV3Driver::handoff_stream_ids`].
pub const ZBI_ARM_SMMU_V3_MAX_HANDOFF_STREAM_IDS: usize = 16;

/// [`ZbiDcfgArmSmmuV3Driver::flags`] bit: the event queue and global error interrupts share one
/// line, described by [`ZbiDcfgArmSmmuV3Driver::eventq_irq`].
pub const ZBI_ARM_SMMU_V3_FLAGS_COMBINED_IRQ: u32 = 1 << 0;
/// [`ZbiDcfgArmSmmuV3Driver::flags`] bit: the instance has no power when the kernel is entered.
pub const ZBI_ARM_SMMU_V3_FLAGS_OFF_AT_BOOT: u32 = 1 << 1;
/// [`ZbiDcfgArmSmmuV3Driver::flags`] bit: [`ZbiDcfgArmSmmuV3Driver::expected_stream_id_bits`] is
/// valid.
pub const ZBI_ARM_SMMU_V3_FLAGS_EXPECTED_STREAM_ID_BITS_VALID: u32 = 1 << 2;
/// [`ZbiDcfgArmSmmuV3Driver::flags`] bit: [`ZBI_ARM_SMMU_V3_FLAGS_EXPECTED_ATTR_PERMS_OVR`] is
/// valid.
pub const ZBI_ARM_SMMU_V3_FLAGS_EXPECTED_ATTR_PERMS_OVR_VALID: u32 = 1 << 3;
/// [`ZbiDcfgArmSmmuV3Driver::flags`] bit: the value of `SMMU_IDR1.ATTR_PERMS_OVR`.
pub const ZBI_ARM_SMMU_V3_FLAGS_EXPECTED_ATTR_PERMS_OVR: u32 = 1 << 4;

/// Mask of [`ZbiDcfgArmSmmuV3Driver::flags`] bits currently supported by this driver.
///
/// [`ZBI_ARM_SMMU_V3_FLAGS_OFF_AT_BOOT`] and the `EXPECTED_*` flags are intentionally excluded
/// until implemented so that unpowered hardware is not accessed via MMIO.
pub const ZBI_ARM_SMMU_V3_DEFINED_FLAGS: u32 = ZBI_ARM_SMMU_V3_FLAGS_COMBINED_IRQ;

/// ZBI driver configuration payload for an ARM SMMUv3 instance.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ZbiDcfgArmSmmuV3Driver {
    /// Base physical address of the SMMU's register frame (register Page 0).
    pub mmio_phys: u64,
    /// The event queue interrupt.
    pub eventq_irq: zbi::DcfgArmSmmuIrq,
    /// The global error interrupt. Ignored if `flags` has
    /// [`ZBI_ARM_SMMU_V3_FLAGS_COMBINED_IRQ`] set.
    pub gerror_irq: zbi::DcfgArmSmmuIrq,
    /// `ZBI_ARM_SMMU_V3_FLAGS_*`.
    pub flags: u32,
    /// Number of valid entries in `handoff_stream_ids`.
    pub handoff_stream_id_cnt: u32,
    /// Sets of StreamIDs (`(mask << 32) | id`, as for a BTI ID) which were in use when the
    /// bootloader handed off, and which must keep bypassing the SMMU.
    pub handoff_stream_ids: [u64; ZBI_ARM_SMMU_V3_MAX_HANDOFF_STREAM_IDS],
    /// The value of `SMMU_IDR1.SIDSIZE`, if `flags` has
    /// [`ZBI_ARM_SMMU_V3_FLAGS_EXPECTED_STREAM_ID_BITS_VALID`] set.
    pub expected_stream_id_bits: u8,
    /// Reserved padding; ignored by the kernel.
    pub reserved: [u8; 7],
}

impl Default for ZbiDcfgArmSmmuV3Driver {
    fn default() -> Self {
        let zero_irq = zbi::DcfgArmSmmuIrq { num: 0, flags: zbi::ArmSmmuIrqFlags::empty() };
        Self {
            mmio_phys: 0,
            eventq_irq: zero_irq,
            gerror_irq: zero_irq,
            flags: 0,
            handoff_stream_id_cnt: 0,
            handoff_stream_ids: [0; ZBI_ARM_SMMU_V3_MAX_HANDOFF_STREAM_IDS],
            expected_stream_id_bits: 0,
            reserved: [0; 7],
        }
    }
}

zr::static_assert!(core::mem::size_of::<ZbiDcfgArmSmmuV3Driver>() == 168);
zr::static_assert!(core::mem::align_of::<ZbiDcfgArmSmmuV3Driver>() == 8);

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

/// Init-time immutable hardware configuration cached during `SmmuV3::init`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SmmuInitState {
    /// Stashed debug name formatted during initialization.
    pub(crate) name_buf: [u8; 32],
    pub(crate) name_len: usize,
    /// Operating mode determined during init from boot options and hardware capabilities.
    pub(crate) op_mode: ArmSmmuMode,
    /// Cached copies of read-only ID registers fetched during initialization.
    pub(crate) idr0: Idr0,
    pub(crate) idr1: Idr1,
    pub(crate) idr3: Idr3,
    /// Number of StreamID bits the stream table covers.
    pub(crate) sid_bits: u32,
    /// The output address size configured in every context descriptor (`CD.IPS`).
    pub(crate) ips: u32,
    /// Register Page 0 and Page 1.
    pub(in crate::arm_smmu) page0: SmmuMmio,
    pub(in crate::arm_smmu) page1: SmmuMmio,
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
    /// The cookies registered with the interrupt controller, one per entry of `irqs`. Like
    /// `init_state`, these are written once in `init()`, before any handler is registered, and
    /// are immutable from then on.
    irq_cookies: core::cell::UnsafeCell<[IrqCookie; NUM_IRQS]>,

    /// Serializes `process_events` / `drain_events_bounded` across `event_worker`,
    /// `SmmuV3Bti::release_quarantine`, and `shutdown_bti` so event batches are drained and
    /// dispatched in order and never race with quarantine release. Ordered before `lock`.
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
    /// Whether `init` enabled the hardware, which `disable_hardware` must then undo.
    #[guarded_by(lock)]
    pub(crate) hw_enabled: bool,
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

    /// The command queue. `cmdq_lock` is a mutex held for a whole batch including the wait for
    /// its `CMD_SYNC`, which may sleep. It is taken with `SmmuV3Bti::lock` held, only ever from
    /// thread context, and never together with `irq_lock`.
    #[mutex]
    pub(crate) cmdq_lock: KMutex<SmmuRawMutex>,
    #[guarded_by(cmdq_lock)]
    pub(crate) cmdq: CommandQueue,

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
// synchronized by `event_lock`, `lock`, `irq_lock`, `cmdq_lock`, or `SmmuV3InstanceLock`.
unsafe impl Send for SmmuV3 {}
// SAFETY: Shared access to `SmmuV3` synchronizes mutable state via `event_lock`, `lock`,
// `irq_lock`, `cmdq_lock`, or `SmmuV3InstanceLock`.
unsafe impl Sync for SmmuV3 {}

#[pinned_drop]
impl PinnedDrop for SmmuV3 {
    fn drop(mut self: Pin<&mut Self>) {
        // By the time that we destruct, all of our interrupts should be unregistered, and the
        // hardware disabled: we are about to free the memory it reads. Assert this.
        {
            let this = self.as_ref().get_ref();
            ksync::lock!(let irq_guard = this.lock_irq_lock());
            for vec in irq_guard.irqs().iter() {
                assert!(!vec.registered);
            }
        }
        {
            let this = self.as_ref().get_ref();
            ksync::lock!(let guard = this.lock_lock());
            assert!(!*guard.hw_enabled());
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
    fn format_smmu_name(phys_reg_base: u64) -> ([u8; 32], usize) {
        let mut buf = [0u8; 32];
        let prefix = b"SMMUv3@0x";
        buf[..prefix.len()].copy_from_slice(prefix);
        let mut pos = prefix.len();
        const HEX: &[u8; 16] = b"0123456789abcdef";

        // Format "SMMUv3@0x<phys_reg_base>" with at least 8 lowercase hex digits, or
        // more if `phys_reg_base > 0xffff_ffff`.
        let top_nibble = if phys_reg_base > 0xffff_ffff {
            (64 - phys_reg_base.leading_zeros()).div_ceil(4) as usize
        } else {
            8usize
        };
        for i in (0..top_nibble).rev() {
            let nib = ((phys_reg_base >> (i * 4)) & 0xf) as usize;
            buf[pos] = HEX[nib];
            pos += 1;
        }
        (buf, pos)
    }

    #[inline]
    pub(crate) fn init_state(&self) -> &SmmuInitState {
        // SAFETY: `init_state` is only mutated inside `init()`, before `self` is published to
        // `INSTANCES` or any interrupt handler is registered, and is immutable from then on.
        unsafe { &*self.init_state.get() }
    }

    /// Returns the human-readable instance name (e.g. `"SMMUv3@0x09050000"`).
    #[inline]
    pub fn name(&self) -> &str {
        let st = self.init_state();
        // SAFETY: `name_buf[..name_len]` is initialized with ASCII characters in
        // `format_smmu_name`.
        unsafe { core::str::from_utf8_unchecked(&st.name_buf[..st.name_len]) }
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
        self.init_state().sid_bits
    }

    /// Returns `true` if the hardware implements 16-bit ASIDs (`SMMU_IDR0.ASID16`).
    #[inline]
    pub fn asid16(&self) -> bool {
        self.init_state().idr0.asid16() != 0
    }

    /// Returns `true` if the hardware implements range-based TLB invalidation commands
    /// (`SMMU_IDR3.RIL`).
    #[inline]
    pub fn range_inval(&self) -> bool {
        self.init_state().idr3.ril() != 0
    }

    /// Returns `true` if every stream is forced to unprivileged (`SMMU_IDR1.ATTR_PERMS_OVR`).
    /// If not, a transaction keeps the privilege its device presents, and a mapping which
    /// denies unprivileged reads does not deny a privileged one.
    #[inline]
    pub fn forces_unprivileged(&self) -> bool {
        self.init_state().idr1.attr_perms_ovr() != 0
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

    /// Creates, initializes, and registers a new `SmmuV3` instance from a ZBI driver config.
    ///
    /// # Safety
    ///
    /// - In kernel builds, `LK_INIT_LEVEL_EARLIEST` init hooks must have run before calling this
    ///   function so that the global `SmmuV3InstanceLock` is initialized.
    /// - `config.mmio_phys` must describe a genuine Arm SMMUv3 Non-secure register frame (two
    ///   contiguous 64 KiB pages: Page 0 and Page 1).
    pub unsafe fn create(config: &ZbiDcfgArmSmmuV3Driver) -> Result<RefPtr<Self>, Status> {
        // Reject entries with unknown/unsupported flags or non-zero inactive
        // `expected_stream_id_bits` before touching any registers: an unrecognized flag or field
        // may describe a power or access constraint this kernel does not understand.
        if (config.flags & !ZBI_ARM_SMMU_V3_DEFINED_FLAGS) != 0
            || config.expected_stream_id_bits != 0
        {
            dprintf!(
                INFO,
                "SMMUv3 @ {:#010x} : unsupported ZBI flags ({:#010x}) or expected_stream_id_bits ({})\n",
                config.mmio_phys,
                config.flags,
                config.expected_stream_id_bits,
            );
            return Err(Status::INVALID_ARGS);
        }

        // It is an error to attempt to create an SMMU instance with registers which
        // have already been used.
        ksync::lock!(let mut instance_guard = SmmuV3InstanceLock::lock());
        if Self::find_instance(instance_guard.as_mut().token_mut(), config.mmio_phys).is_some() {
            return Err(Status::ALREADY_BOUND);
        }

        // Looks like this is a new instance. Allocate an instance, then attempt to
        // initialize it. If we succeed, add the instance to the global list.
        let instance = pin_make_ref_counted!(SmmuV3 {
            list_node: DoublyLinkedListNode::new(),
            phys_reg_base: config.mmio_phys,
            init_state: core::cell::UnsafeCell::new(SmmuInitState::default()),
            irq_cookies: core::cell::UnsafeCell::new([IrqCookie::default(); NUM_IRQS]),
            event_lock <- KMutex::init(),
            unowned_event_log: KCell::new(LogLimiter::new()),
            lock <- KMutex::init(),
            user_mode_bound: KCell::new(false),
            hw_enabled: KCell::new(false),
            bti_list <- KCell::pin_init(DoublyLinkedList::new()),
            stream_table: KCell::new(StreamTable::new()),
            context_table: KCell::new(ContextTable::new()),
            available_ctxs: KCell::new(Bitmask128::new()),
            irq_lock <- KMutex::init(),
            irqs: KCell::new([IrqVector::default(); NUM_IRQS]),
            event_queue: KCell::new(EventQueue::new()),
            event_ring: KCell::new([EventRecord::default(); EVENT_RING_SIZE]),
            event_ring_len: KCell::new(0),
            event_overflowed: KCell::new(false),
            eventq_masked: KCell::new(false),
            cmdq_lock <- KMutex::init(),
            cmdq: KCell::new(CommandQueue::new()),
            event_worker <- SmmuWorker::init(),
        })
        .map_err(|_| Status::NO_MEMORY)?;

        if let Err(status) = instance.init(config) {
            // Give back whatever `init` set up before it failed.
            instance.teardown();
            return Err(status);
        }
        INSTANCES.get_mut(instance_guard.as_mut().token_mut()).push_back(instance.clone());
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
    #[cfg(ktest)]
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

    /// Returns an SMMUv3 instance which is in use (not `Disabled`), has no active BTIs, and has
    /// not been handed to user mode, claiming `user_mode_bound` on it. The caller must call
    /// [`Self::unbind_user_mode`] when finished. For the in-kernel hardware test.
    #[cfg(ktest)]
    pub(crate) fn find_unbound_for_test() -> Option<RefPtr<Self>> {
        ksync::lock!(let mut instance_guard = SmmuV3InstanceLock::lock());
        for smmu in INSTANCES.get_mut(instance_guard.as_mut().token_mut()).iter() {
            if smmu.op_mode() == ArmSmmuMode::Disabled {
                continue;
            }
            ksync::lock!(let mut guard = smmu.lock_lock());
            if !*guard.user_mode_bound() && guard.bti_list().is_empty() {
                *guard.as_mut().user_mode_bound_mut() = true;
                return Some(RefPtr::from_ref(smmu));
            }
        }
        None
    }

    /// Shuts down every remaining BTI, disables the hardware, and unregisters interrupts, so
    /// that the instance can be dropped. Used when `init` fails part way, and by tests.
    fn teardown(&self) {
        // The event worker takes `lock`, so it is stopped before we do. An event queue interrupt
        // from here on wakes nobody; its records are dropped with the queue.
        self.event_worker.stop();
        loop {
            let (bti, hw_enabled) = {
                ksync::lock!(let guard = self.lock_lock());
                (guard.bti_list().front().map(RefPtr::from_ref), *guard.hw_enabled())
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
                        if hw_enabled {
                            self.issue_cmds(streams.cfgi_cmds(), true);
                        }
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

        ksync::lock!(let mut guard = self.lock_lock());
        self.disable_hardware(&mut guard);
        self.unregister_interrupts();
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

        // Next, make sure the mask/id being passed to us is supported.
        let stream_ids = StreamIdSet::from_bti_id(bus_txn_id, self.sid_bits())?;

        // Next, make sure that this mask/id does not collide with any Stream IDs
        // owned by existing BTIs.
        ksync::lock!(let mut guard = self.lock_lock());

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
                    self.asid16(),
                    self.init_state().ips,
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

    fn init(&self, config: &ZbiDcfgArmSmmuV3Driver) -> Result<(), Status> {
        ksync::lock!(let mut guard = self.lock_lock());

        let (name_buf, name_len) = Self::format_smmu_name(self.phys_reg_base);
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

        // SAFETY: `self` has not been published yet and we hold `self.lock`.
        unsafe {
            let st = &mut *self.init_state.get();
            st.name_buf = name_buf;
            st.name_len = name_len;
            st.op_mode = op_mode;
            st.page0 = page0;
            st.page1 = page1;
        }

        // If our mode is "disabled", don't go any further. We don't want to actually
        // claim any hardware, or change any of the existing HW configuration (nor
        // read its MMIO registers, which may be in an unpowered power domain).
        if op_mode == ArmSmmuMode::Disabled {
            return Ok(());
        }

        // Read and cache our ID registers. Check the version number to be sure we
        // recognize the hardware.
        let aidr = Aidr::read_from(&page0);
        let idr0 = Idr0::read_from(&page0);
        let idr1 = Idr1::read_from(&page0);
        let idr3 = Idr3::read_from(&page0);
        let idr5 = Idr5::read_from(&page0);

        // SAFETY: `self` has not been published yet and we hold `self.lock`.
        unsafe {
            let st = &mut *self.init_state.get();
            st.idr0 = idr0;
            st.idr1 = idr1;
            st.idr3 = idr3;
        }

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
        // system PMM RAM arena extends beyond `2^min(oas_bits, 48)`.
        let Some(oas) = oas_bits(idr5.oas()) else {
            dprintf!(
                INFO,
                "{} is not supported: reserved IDR5.OAS encoding {} (IDR5 {:#010x})\n",
                self.name(),
                idr5.oas(),
                idr5.reg_value()
            );
            return Err(Status::NOT_SUPPORTED);
        };
        let oas = oas.min(48);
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

        // The stream table covers as many stream ID bits as the hardware has, up to our own
        // limit. Translation tables hold 48-bit output addresses, so that is the most we
        // configure, whatever the hardware could do.
        let sid_bits = idr1.sidsize().min(MAX_STREAM_ID_BITS);
        const IPS_48_BITS: u32 = 5;
        let ips = idr5.oas().min(IPS_48_BITS);
        // SAFETY: `self` has not been published yet and we hold `self.lock`.
        unsafe {
            let st = &mut *self.init_state.get();
            st.sid_bits = sid_bits;
            st.ips = ips;
        }

        // Work out which interrupt vectors we have been given.
        let combined = (config.flags & ZBI_ARM_SMMU_V3_FLAGS_COMBINED_IRQ) != 0;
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
        for vec in vectors.iter().filter(|v| v.sources != 0) {
            if !vec.irq_def.valid() {
                dprintf!(
                    INFO,
                    "{} : Invalid IRQ flags ({:#04x}) for IRQ num {:#04x}\n",
                    self.name(),
                    vec.irq_def.flags,
                    vec.irq_def.num
                );
                return Err(Status::INVALID_ARGS);
            }
        }
        // SAFETY: `self` has not been published yet, we hold `self.lock`, and no interrupt
        // handler has been registered, so nothing else can be reading the cookies.
        unsafe {
            let cookies = &mut *self.irq_cookies.get();
            for (cookie, vec) in cookies.iter_mut().zip(vectors.iter()) {
                *cookie = IrqCookie { smmu: core::ptr::from_ref(self), sources: vec.sources };
            }
        }

        // Allocate everything the hardware will read or write: the stream table, the pool of
        // context descriptors, and the two queues. None of it is visible to the hardware until
        // we program its address further down.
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
        let stall_disable = idr0.stall_model() == IDR0_STALL_MODEL_BOTH;
        let mut ste_dw1 = SteDw1::driver_constant(
            stall_disable,
            idr1.attr_perms_ovr() != 0,
            idr1.attr_types_ovr() != 0,
        );
        if idr1.attr_types_ovr() != 0 && Cr0::read_from(&page0).smmuen() == 0 {
            // An in-progress bootloader `SMMU_GBPA` update must settle before we sample it.
            if !poll_until(|| Gbpa::read_from(&page0).update() == 0) {
                panic!(
                    "{} : SMMU_GBPA update did not complete (SMMU_GBPA {:#x})",
                    self.name(),
                    Gbpa::read_from(&page0).reg_value()
                );
            }
            let gbpa = Gbpa::read_from(&page0);
            if gbpa.abort() == 0 {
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
            sid_bits,
            idr0.st_level() != IDR0_ST_LEVEL_LINEAR,
            ste_dw1,
        )?;
        guard.as_mut().context_table_mut().init()?;
        guard.as_mut().available_ctxs_mut().set_lowest_n_bits(MAX_CONTEXTS);
        // The queues allocate their memory here, before `irq_lock` is taken: it is a spinlock,
        // and the PMM cannot be called with one held.
        let mut event_queue = EventQueue::new();
        event_queue.init(page0, page1, idr1.eventqs(), idr0.cohacc() != 0)?;
        let mut cmdq = CommandQueue::new();
        cmdq.init(page0, idr1.cmdqs())?;
        {
            ksync::lock!(let mut irq_guard = self.lock_irq_lock());
            *irq_guard.as_mut().irqs_mut() = vectors;
            // This replaces an empty placeholder, so nothing is freed under the lock.
            *irq_guard.as_mut().event_queue_mut() = event_queue;
        }
        {
            ksync::lock!(let mut cmdq_guard = self.lock_cmdq_lock());
            *cmdq_guard.as_mut().cmdq_mut() = cmdq;
        }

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
            match self.adopt_stream_ids(&mut guard, id, sid_bits) {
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
        self.write_gbpa(if adopted_any { GbpaPolicy::BypassForHandoff } else { GbpaPolicy::Abort });
        self.write_cr0(Cr0::from_value(0));
        let mut irq_ctrl = IrqCtrl::from_value(0);
        self.write_irq_ctrl(irq_ctrl);

        // We take wired interrupts only. Where the hardware can also send MSIs, it sends one
        // for an interrupt source whose MSI address is not zero, by writing to that address.
        // The addresses reset to unknown values, and a bootloader may have left its own, so
        // clear them while the sources are disabled (section 6.3.21): otherwise every event
        // and global error would have the SMMU write to memory we did not choose.
        if idr0.msi() != 0 {
            GerrorIrqCfg0::from_value(0).write_to(&page0);
            EventqIrqCfg0::from_value(0).write_to(&page0);
        }

        // Acknowledge whatever global errors were left active, so that an error from before we
        // took over (a command queue error stops the queue until it is acknowledged) is not
        // mistaken for one of ours.
        let stale = Gerror::read_from(&page0);
        if stale.reg_value() != GerrorN::read_from(&page0).reg_value() {
            dprintf!(
                INFO,
                "{} : acknowledging global error(s) left by the bootloader (GERROR = {:#010x})\n",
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
        if idr0.btm() != 0 {
            // Private TLB maintenance: don't listen to system-wide broadcasts (`RES0` when
            // `SMMU_IDR0.BTM == 0`).
            cr2.set_ptm(1);
        }
        cr2.set_recinvsid(0) // Abort transactions with out-of-range stream IDs silently.
            .set_e2h(0)
            .write_to(&page0);

        guard.stream_table().base_reg().write_to(&page0);
        guard.stream_table().cfg_reg().write_to(&page0);
        {
            ksync::lock!(let mut cmdq_guard = self.lock_cmdq_lock());
            cmdq_guard.as_mut().cmdq_mut().program();
        }
        {
            ksync::lock!(let mut irq_guard = self.lock_irq_lock());
            irq_guard.as_mut().event_queue_mut().program();
        }

        // From here on, a failure must be undone with `disable_hardware`.
        *guard.as_mut().hw_enabled_mut() = true;

        // Enable the command queue, and use it to give the configuration and TLB caches a
        // well defined (empty) starting state.
        let mut cr0 = Cr0::from_value(0);
        cr0.set_cmdqen(1);
        if idr0.ats() != 0 {
            // We never set `STE.EATS`, so no stream may use ATS. Without this check, a
            // Translated request from an endpoint would skip the stream table altogether
            // (section 6.3.9). It is set before the caches are emptied below because the SMMU
            // may cache it with its configuration.
            cr0.set_atschk(1);
        }
        self.write_cr0(cr0);
        self.issue_cmds([Cmd::cfgi_all(), Cmd::tlbi_nsnh_all()], true);

        // Enable the event queue, then the interrupts which report on it and on global errors.
        cr0.set_eventqen(1);
        self.write_cr0(cr0);
        // The event queue interrupt handler hands its work to this DPC-backed worker.
        // SAFETY: `self` is pinned on the heap, and `teardown` stops the worker before `self`
        // can be dropped. Only `init` and `teardown` start and stop it, and never concurrently.
        unsafe {
            self.event_worker.start(event_worker_thunk, core::ptr::from_ref(self).cast());
        }
        self.register_irqs()?;
        irq_ctrl.set_eventq_irqen(1).set_gerror_irqen(1);
        self.write_irq_ctrl(irq_ctrl);
        {
            ksync::lock!(let irq_guard = self.lock_irq_lock());
            for vec in irq_guard.irqs().iter().filter(|v| v.registered) {
                if let Err(status) = SmmuEnv::unmask_interrupt(vec.irq_def.num) {
                    dprintf!(
                        INFO,
                        "{} : Failed to unmask IRQ {:#04x}\n",
                        self.name(),
                        vec.irq_def.num
                    );
                    return Err(status);
                }
            }
        }

        // Reserve our registers only once every fallible initialization step has succeeded.
        SmmuEnv::root_resource_filter_add_deny_region(
            self.phys_reg_base,
            SMMU_V3_REG_FRAME_SIZE,
            ZX_RSRC_KIND_MMIO,
        );

        // Finally, enable the SMMU. From this point on, the stream table decides what happens
        // to every transaction: handoff streams bypass, and everything else is aborted until a
        // BTI is created for it.
        cr0.set_smmuen(1);
        self.write_cr0(cr0);

        // Should the SMMU ever be disabled again, do not let that open a bypass.
        self.write_gbpa(GbpaPolicy::Abort);

        dprintf!(
            INFO,
            "{} : enabled in {} mode (v3.{}, {} stream ID bits, {}-level stream table, {}-bit \
             ASIDs{}{})\n",
            self.name(),
            if op_mode == ArmSmmuMode::Enforced { "enforced" } else { "passthru" },
            aidr.arch_minor_rev(),
            sid_bits,
            if guard.stream_table().is_two_level() { 2 } else { 1 },
            if idr0.asid16() != 0 { 16 } else { 8 },
            if idr3.ril() != 0 { ", range invalidation" } else { "" },
            if idr0.cohacc() != 0 { ", coherent" } else { "" }
        );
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

    /// Disables the SMMU, its queues, and its interrupt sources, if `init` enabled them. After
    /// this the hardware no longer reads or writes any memory of ours.
    fn disable_hardware(&self, guard: &mut Pin<&mut SmmuV3LockGuard<'_>>) {
        if !*guard.hw_enabled() {
            return;
        }
        // Restore GBPA to Abort before disabling `SMMUEN` so an init failure after setting
        // `BypassForHandoff` (or a teardown) cannot leave the disabled SMMU bypassing all streams.
        self.write_gbpa(GbpaPolicy::Abort);
        self.write_cr0(Cr0::from_value(0));
        self.write_irq_ctrl(IrqCtrl::from_value(0));
        *guard.as_mut().hw_enabled_mut() = false;
    }

    fn register_irqs(&self) -> Result<(), Status> {
        for i in 0..NUM_IRQS {
            // As for SMMUv2, validate, configure and mask the interrupt with `irq_lock` held
            // (interrupts off), and drop the lock only around the registration below.
            let (def, v_ptr) = {
                ksync::lock!(let irq_guard = self.lock_irq_lock());
                let vec = irq_guard.irqs()[i];
                if vec.sources == 0 {
                    continue;
                }
                let def = vec.irq_def;
                // SAFETY: `irq_cookies` is a fixed-size array initialized once in `init` before
                // any handler is registered; raw pointer projection creates no `&` or `&mut`.
                let v_ptr = unsafe { (&raw mut (*self.irq_cookies.get())[i]).cast::<c_void>() };

                if let Err(status) =
                    SmmuEnv::configure_interrupt(def.num, def.trigger_mode(), def.polarity())
                {
                    dprintf!(
                        INFO,
                        "{} : Failed to configure IRQ num {:#04x} (flags {:#04x}, err {}). {}\n",
                        self.name(),
                        def.num,
                        def.flags,
                        status.into_raw(),
                        configure_failure_hint(status)
                    );
                    return Err(status);
                }

                if let Err(status) = SmmuEnv::mask_interrupt(def.num) {
                    dprintf!(
                        INFO,
                        "{} : Failed to mask IRQ num {:#04x} (flags {:#04x}, err {}).\n",
                        self.name(),
                        def.num,
                        def.flags,
                        status.into_raw()
                    );
                    return Err(status);
                }

                (def, v_ptr)
            };

            // `irq_lock` is dropped before registering our interrupt handler; see the comment
            // in the SMMUv2 driver's `register_global_irqs`.
            // SAFETY: `v_ptr` points to `irq_cookies[i]`, which remains valid until
            // `unregister_interrupts` completes.
            if let Err(status) = unsafe { SmmuEnv::register_int_handler(def.num, v_ptr, irq_thunk) }
            {
                dprintf!(
                    INFO,
                    "{} : Failed to register IRQ num {:#04x} (flags {:#04x}, err {}).\n",
                    self.name(),
                    def.num,
                    def.flags,
                    status.into_raw()
                );
                return Err(status);
            }

            ksync::lock!(let mut irq_guard = self.lock_irq_lock());
            irq_guard.as_mut().irqs_mut()[i].registered = true;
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
                        def.flags,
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
    /// A command queue error is fatal. It means either that this driver built a command the
    /// hardware rejects, or that the hardware cannot read the queue; in both cases the hardware
    /// has stopped consuming commands and no invalidation will ever complete again. So is the
    /// hardware not consuming the commands within `utils::POLL_TIMEOUT_NS`: memory whose
    /// invalidation has not completed cannot be released, so there is nothing to carry on with.
    pub(crate) fn issue_cmds<I: IntoIterator<Item = Cmd>>(&self, cmds: I, sync: bool) {
        ksync::lock!(let mut cmdq_guard = self.lock_cmdq_lock());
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
            ksync::lock!(let _irq_guard = self.lock_irq_lock());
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
        if active.sfm_err() != 0 {
            dprintf!(INFO, "{}: The SMMU has entered Service Failure Mode.\n", self.name());
        }
        if (active.reg_value() & !0x105) != 0 {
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
    /// `event_lock` so `event_worker`, `SmmuV3Bti::release_quarantine`, and `shutdown_bti` never
    /// race mid-batch.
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
                if !irq_guard.event_queue().is_initialized() {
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
