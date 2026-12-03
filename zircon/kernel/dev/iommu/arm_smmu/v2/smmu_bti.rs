// Copyright 2025 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! ARM SMMUv2 Bus Transaction Initiator (`SmmuV2Bti`) implementation.

use core::pin::Pin;
use debug::dprintf;
use fbl::{
    DefaultObjectTag, DoublyLinkedList, DoublyLinkedListContainable, DoublyLinkedListNode,
    Recyclable, RefPtr, TrackingSize, UniquePtr, pin_make_ref_counted,
};
use ksync::{KCell, KMutex};
use pin_init::{pin_data, pinned_drop};
use zx_status::Status;

use crate::arm_smmu::common::{
    ALL_PERM_FLAGS, ArmSmmuMode, BtiPageLeakReason, DEFAULT_MAX_PAGE_CACHE_ENTRIES, DeviceAspace,
    EscapedName, MappedPin, MappingAllocation, NoOpTlbInvalidator, PAGE_SIZE, PinnedVmoSource,
    RequireContiguousMapping, SmmuEnv, SmmuPinnedVmo, SmmuRawMutex, TlbInvalidator,
    ZX_MAX_NAME_LEN, is_page_rounded,
};
use crate::arm_smmu::v2::context_bank::ContextBank;
use crate::arm_smmu::v2::reg_shadow::RegShadow;
use crate::arm_smmu::v2::registers::SmmuMmio;
use crate::arm_smmu::v2::registers::gr0::S2crType;
use crate::arm_smmu::v2::smmu::{ActlrDiffSummary, ReenableReason, SmmuV2, SmmuV2LockGuard};
use crate::arm_smmu::v2::smmu_pmt::{SmmuPmtState, SmmuV2Pmt};
use crate::arm_smmu::v2::stream_match_reg::StreamMatchRegGroup;
use crate::arm_smmu::v2::utils::{BtiMode, SmrValue};

/// Bus Transaction Initiator (BTI) backed by an ARM SMMUv2 instance.
///
/// ## Notes on life-cycle and locking
///
/// ### BTI and PMT Reference Cycles and Lifecycles
///
/// An `SmmuV2Bti` is initially held by:
/// 1) Its parent `SmmuV2`'s `bti_list` (`RefPtr<SmmuV2Bti>`),
/// 2) The user-facing `BusTransactionInitiatorDispatcher` (`RefPtr<SmmuV2Bti>`), and
/// 3) Each child `SmmuV2Pmt` (`SmmuV2Pmt::owner: RefPtr<SmmuV2Bti>`), plus any context-bank IRQ
///    vector associated with the BTI while active (`ContextIrqVector::bti`).
///
/// Each active `SmmuV2Pmt` is held by:
/// 1) `SmmuV2Bti::active_pmt_list` (`RefPtr<SmmuV2Pmt>`), and
/// 2) The user-facing `PinnedMemoryTokenDispatcher` (`RefPtr<SmmuV2Pmt>`).
///
/// Unlike `StubBti`, an `SmmuV2Bti` does not retain `RefPtr<SmmuV2Pmt>` references to quarantined
/// PMTs: when a PMT's final dispatcher handle is closed without first calling `zx_pmt_unpin`
/// (`on_pmt_zero_handles`), the BTI revokes hardware access (either unmapping the PMT's PTEs in
/// `Enforced` mode or placing the context bank into `Fault` mode in `Passthru` mode), removes the
/// PMT from `active_pmt_list`, increments `quarantined_pmt_count` / `quarantined_page_count`, and
/// immediately releases the `SmmuPinnedVmo` pages back to the PMM.
///
/// A BTI transitions through the following lifecycle states:
/// - **Operational (`Bypass` / `Translation` / `Fault`)**: User handles to the BTI dispatcher
///   exist (`orphaned == false`).
/// - **Orphaned (`orphaned == true`)**: The final user handle to the BTI dispatcher was closed
///   (`on_dispatcher_zero_handles`) while `active_pmt_list` was non-empty, or while
///   `quarantined_page_count != 0` in `Passthru` mode. (In `Passthru` mode, an orphaned BTI with
///   quarantined PMTs remains in `Fault` mode permanently so the device cannot access physical
///   memory.)
/// - **End of Life (`Shutdown`)**: Reached either in `on_dispatcher_zero_handles` when not
///   orphaned, or in `on_pmt_zero_handles` when an orphaned BTI's last active PMT is released (and
///   either `quarantined_pmt_count == 0` or the SMMU is in `Enforced` mode). `on_end_of_life`
///   calls `SmmuV2::shutdown_bti` (which synchronizes and disables the context-bank IRQ, shuts
///   down the BTI's SMRGs, context bank, and `DeviceAspace`, and unlinks the BTI from
///   `SmmuV2::bti_list`) and clears `self.smmu` so the `SmmuV2Bti` destructs once the last
///   `RefPtr` drops.
///
/// ### Lock Hierarchy
///
/// Locks must be acquired from outermost to innermost in the following order:
/// 1. `SmmuV2::power_lock` (`KMutex`)
/// 2. `SmmuV2::lock` (`KMutex`)
/// 3. `SmmuV2::fault_lock` (`KMutex`)
/// 4. `SmmuV2Bti::pmt_lock` (`KMutex`, shared with child `SmmuV2Pmt` instances via
///    `SmmuV2BtiPmtLockClass`)
/// 5. `SmmuV2Bti::lock` (`KMutex`)
/// 6. `SmmuV2::irq_lock` (`KMutex<SmmuRawSpinLock>`, IRQ-saving spinlock)
#[ksync::guarded]
#[fbl::ref_counted]
#[pin_data(PinnedDrop)]
#[derive(Recyclable)]
#[repr(C)]
pub struct SmmuV2Bti {
    #[pin]
    pub(crate) list_node: DoublyLinkedListNode<SmmuV2Bti>,
    bti_id: u64,

    /// Separate PMT lock class to prevent lock ordering inversions between PMT and BTI locks.
    /// Specifically, BTI needs to iterate over PMTs while holding its lock, and PMT needs to call
    /// back into BTI when unpinned/destroyed. By having a dedicated PMT lock that nests outside
    /// `lock`, we can synchronize PMT list manipulation and quarantine counting without deadlocks.
    #[mutex]
    pub(crate) pmt_lock: KMutex<SmmuRawMutex>,
    #[pin]
    #[guarded_by(pmt_lock)]
    pub(crate) active_pmt_list: DoublyLinkedList<RefPtr<SmmuV2Pmt>, DefaultObjectTag, TrackingSize>,
    /// Note: We don't need to actually hold references to "quarantined" PMTs. If a user leaks a PMT
    /// without unpinning it, we simply enter the fault state and lock down this BTI so that the
    /// actual initiator hardware cannot access any memory anymore, after which we can return all
    /// pinned physical memory to the global pool. We do need to maintain a count of the number of
    /// virtually quarantined PMTs, however, in order to comply with the `get_info` reporting rules.
    #[guarded_by(pmt_lock)]
    pub(crate) quarantined_pmt_count: u64,
    #[guarded_by(pmt_lock)]
    pub(crate) quarantined_page_count: u64,
    /// Set when the final user-mode handle to this BTI is closed while it still has active PMTs
    /// (or quarantined PMTs in `Passthru` mode), and cleared once `on_pmt_zero_handles` claims
    /// end of life.
    #[guarded_by(pmt_lock)]
    pub(crate) orphaned: bool,
    /// Set once [`Self::on_dispatcher_zero_handles`] has run so repeated calls cannot shut down
    /// this BTI twice.
    #[guarded_by(pmt_lock)]
    pub(crate) zero_handles: bool,
    /// Protected by `pmt_lock` and its own internal page-table/page-cache state.
    #[guarded_by(pmt_lock)]
    pub(crate) aspace: Option<kalloc::Box<DeviceAspace>>,

    /// Synchronizes BTI mode transitions, SMRG list updates, and Context Bank register ownership.
    /// Every change of mode is made under this mutex, and changing mode can mean waiting for a TLB
    /// invalidation to complete. Nothing takes it at interrupt level: the context fault interrupt
    /// handler defers faults to `fault_worker`, which runs in thread context.
    #[mutex]
    pub(crate) lock: KMutex<SmmuRawMutex>,
    /// Reference to the parent `SmmuV2`. Guarded by `lock` as an `Option<RefPtr<SmmuV2>>` so
    /// `on_end_of_life` can soundly clear the parent reference without `const_cast` or interior
    /// mutability outside the lock.
    #[guarded_by(lock)]
    pub(crate) smmu: Option<RefPtr<SmmuV2>>,
    #[guarded_by(lock)]
    pub(crate) mode: BtiMode,
    #[pin]
    #[guarded_by(lock)]
    pub(crate) smrg_list:
        DoublyLinkedList<UniquePtr<StreamMatchRegGroup>, DefaultObjectTag, TrackingSize>,
    #[guarded_by(lock)]
    pub(crate) context_bank: Option<UniquePtr<ContextBank>>,
    #[guarded_by(lock)]
    pub(crate) name: [u8; ZX_MAX_NAME_LEN],
}

// Manual implementation because `#[pin_data]` copies field attributes onto its internal
// projection struct literal, where derive helper attributes like `#[dll_node]` are rejected.
impl DoublyLinkedListContainable<Self> for SmmuV2Bti {
    #[inline]
    fn get_node(&self) -> &DoublyLinkedListNode<Self> {
        &self.list_node
    }
}

// SAFETY: All mutable fields of `SmmuV2Bti` are synchronized by `pmt_lock`, `lock`, or the
// enclosing `SmmuV2::lock` (for `list_node`).
unsafe impl Send for SmmuV2Bti {}
// SAFETY: Shared references to `SmmuV2Bti` only mutate state under `pmt_lock` or `lock`.
unsafe impl Sync for SmmuV2Bti {}

struct BtiTlbInvalidator<'a> {
    bti: &'a SmmuV2Bti,
}

impl TlbInvalidator for BtiTlbInvalidator<'_> {
    #[inline]
    fn invalidate(&mut self, base: u64, size: u64) {
        self.bti.tlb_inval_thunk(base, size);
    }
}

/// Deferred log payload returned by [`SmmuV2Bti::enter_fault_mode_locked`] so callers can release
/// `bti.lock` before formatting/printing console output.
pub(crate) struct FaultModeLog {
    missing_cb: bool,
    was_adopted: bool,
    sid_buf: [u8; 128],
    sid_len: usize,
}

#[pinned_drop]
impl PinnedDrop for SmmuV2Bti {
    fn drop(self: Pin<&mut Self>) {
        // By the time we destruct, we should have been shut down already and all of
        // our resources explicitly released.
        //
        // No locks are taken here. `drop` may run wherever the last reference happens to be
        // released, and it has exclusive access to `self`, so the guarded fields are read
        // directly.
        //
        // SAFETY: We are in `PinnedDrop::drop`, so nothing else can reference `self`. None of the
        // fields are moved; the lists are only inspected and cleared in place.
        let this = unsafe { self.get_unchecked_mut() };
        debug_assert!(this.smmu.get_inner_mut().is_none());
        debug_assert!(this.context_bank.get_inner_mut().is_none());
        debug_assert!(this.smrg_list.get_inner_mut().is_empty());
        debug_assert!(this.active_pmt_list.get_inner_mut().is_empty());
        debug_assert!(this.aspace.get_inner_mut().is_none());
        // SAFETY: `this` came from the pinned `self`, so neither list has moved or will.
        unsafe {
            Pin::new_unchecked(this.active_pmt_list.get_inner_mut()).clear();
            Pin::new_unchecked(this.smrg_list.get_inner_mut()).clear();
        }
    }
}

impl SmmuV2Bti {
    /// Returns the bus transaction ID for this BTI.
    #[inline]
    pub fn bti_id(&self) -> u64 {
        self.bti_id
    }

    /// Returns `true` if this BTI is currently linked in `smmu.bti_list`.
    #[inline]
    pub(crate) fn in_container(&self) -> bool {
        self.list_node.in_container()
    }

    /// Returns a displayable form of a BTI `name` buffer (up to its first NUL byte).
    ///
    /// BTI names are arbitrary user-controlled bytes, so they are formatted via [`EscapedName`].
    pub(crate) fn name_display(name: &[u8; ZX_MAX_NAME_LEN]) -> EscapedName<'_> {
        EscapedName::new(name)
    }

    /// First allocatable IOVA for translation-mode BTIs (`2 MiB`, the second L3 page table).
    const LOWER_ASPACE_BOUND: u64 = {
        assert!(PAGE_SIZE == 4096, "SMMU Device Address Space manager assumes 4k pages");
        let bound = PAGE_SIZE * 512;
        assert!(bound < (1u64 << 32));
        bound
    };

    /// Creates a `DeviceAspace` covering `[2 MiB, 1 << bits)` for a translation-mode BTI.
    pub(crate) fn create_aspace(bits: u32) -> Result<kalloc::Box<DeviceAspace>, Status> {
        assert!((32..=48).contains(&bits));
        // Allocations start at the second L3 page (index == 1 at L2) in the page
        // tables. This is 2MB when page size is 4KB.
        //
        // All of our mappings are done using the page tables specified by TTBR0; TTBR1 is not
        // used. Given `TCR.T0SZ = 64 - bits`, TTBR0 controls `[0, 1 << bits)`, and the range
        // managed by `DeviceAspace` is `[LOWER_ASPACE_BOUND, 1 << bits)`.
        let dev_aspace_size = (1u64 << bits) - Self::LOWER_ASPACE_BOUND;

        DeviceAspace::create(
            Self::LOWER_ASPACE_BOUND,
            dev_aspace_size,
            DEFAULT_MAX_PAGE_CACHE_ENTRIES,
        )
    }

    /// Creates a provisional `DeviceAspace` for a translation-mode BTI on an off-at-boot SMMUv2:
    /// capped at `[2 MiB, 4 GiB)` with an `L0` root until first power-on probes `IDR2.UBS`.
    pub(crate) fn create_provisional_aspace() -> Result<kalloc::Box<DeviceAspace>, Status> {
        DeviceAspace::create_provisional(
            Self::LOWER_ASPACE_BOUND,
            32,
            48,
            DEFAULT_MAX_PAGE_CACHE_ENTRIES,
        )
    }

    /// Creates and initializes a new `SmmuV2Bti` instance, taking control of `smrg` and (optional)
    /// `context_bank`.
    ///
    /// On success, the supplied resources (`smrg` and `context_bank`) are marked as unavailable in
    /// the owning `SmmuV2`'s bookkeeping.
    ///
    /// Note: Fallible allocations (`Self::create_aspace()` and `pin_make_ref_counted!`) are
    /// performed upfront before clearing `available_cbs` / `available_smrgs` or linking hardware
    /// resources into `bti`. This avoids dropping `bti.lock` mid-initialization while interacting
    /// with the heap/PMM and guarantees that if allocation fails, `available_cbs` and
    /// `available_smrgs` remain untouched while `smrg` and `context_bank` are cleanly disabled and
    /// dropped.
    ///
    /// On those two failure paths (no memory for the address space or for the BTI), what is
    /// written to the hardware before the resources are dropped is:
    ///
    /// 1) The SMRG is disabled: SMR read and write with VALID, MASK and ID zero, S2CR read and
    ///    write with TYPE = Fault, then a barrier. From `SmmuV2::create_bti` this repeats what
    ///    `create_and_lockdown` just wrote, so no register changes value. From
    ///    `SmmuV2::adopt_smrg` (`initial_mode` is `Adopted`, and only the BTI allocation can
    ///    fail) it turns off a stream match which the bootloader had enabled; what follows from
    ///    that is listed in the comment on the context bank failure in `adopt_smrg`.
    /// 2) A context bank which is not adopted goes through `set_mode(Shutdown)`, as it does
    ///    whenever a BTI is shut down: since `create_and_lockdown` already ran `disable_regs`
    ///    (leaving the bank faulting with table walks disabled and TLBs invalidated), `set_mode`
    ///    from `Invalid` simply releases the bank handle without rewriting registers. An adopted
    ///    context bank is given up without a register being touched (`abandon_adoption`); it
    ///    is still marked available, so `SmmuV2::lockdown` disables it afterwards.
    ///
    /// Both resources stay available for a later BTI.
    pub(crate) fn create(
        smmu: &SmmuV2,
        smmu_guard: &mut Pin<&mut SmmuV2LockGuard<'_>>,
        mut smrg: UniquePtr<StreamMatchRegGroup>,
        mut context_bank: Option<UniquePtr<ContextBank>>,
        initial_mode: BtiMode,
    ) -> Result<RefPtr<Self>, Status> {
        // We always use the raw value of our first SMRG's match register as our
        // opaque "bti id".
        let bti_id = smrg.stream_ids().value() as u64;

        // If we are supposed to be operating in translation mode, we need to allocate
        // and initialize a device address space in order to implement the bookkeeping
        // we need for mapping memory.
        //
        // Note that we do not hold our lock during aspace initialization as we will need to
        // interact with the heap and the PMM in the process of doing so. Because we are in the
        // process of constructing this BTI instance, no other threads (nor any interrupt handlers)
        // can know about it yet; the first time another concurrent execution context could become
        // aware of us is when we enable context bank interrupts at the end of initialization below.
        let maybe_aspace = if initial_mode == BtiMode::Translation {
            let aspace_res = if *smmu_guard.iova_bits_provisional() {
                Self::create_provisional_aspace()
            } else {
                Self::create_aspace(*smmu_guard.max_iova_bits())
            };
            match aspace_res {
                Ok(a) => Some(a),
                Err(status) => {
                    dprintf!(
                        INFO,
                        "ERROR - failed to construct aspace for BTI ({})\n",
                        status.into_raw()
                    );
                    smrg.disable();
                    if let Some(ref mut cb) = context_bank {
                        debug_assert_ne!(cb.mode(), BtiMode::Adopted);
                        cb.set_mode(smmu.name(), BtiMode::Shutdown);
                    }
                    return Err(status);
                }
            }
        } else {
            None
        };

        let bti = match pin_make_ref_counted!(SmmuV2Bti {
            list_node: DoublyLinkedListNode::new(),
            bti_id,
            pmt_lock <- KMutex::init(),
            active_pmt_list <- KCell::pin_init(DoublyLinkedList::new()),
            quarantined_pmt_count: KCell::new(0),
            quarantined_page_count: KCell::new(0),
            orphaned: KCell::new(false),
            zero_handles: KCell::new(false),
            aspace: KCell::new(None),
            lock <- KMutex::init(),
            smmu: KCell::new(Some(RefPtr::from_ref(smmu))),
            mode: KCell::new(BtiMode::Shutdown),
            smrg_list <- KCell::pin_init(DoublyLinkedList::new()),
            context_bank: KCell::new(None),
            name: KCell::new([0u8; ZX_MAX_NAME_LEN]),
        }) {
            Ok(bti) => bti,
            Err(_) => {
                if let Some(mut aspace) = maybe_aspace {
                    aspace.free_translation_tables(&mut NoOpTlbInvalidator);
                }
                smrg.disable();
                // An adopted bank is left exactly as the bootloader had it: there is no state
                // of ours to undo, only the object to put into the state its destructor expects.
                if let Some(ref mut cb) = context_bank {
                    if cb.mode() == BtiMode::Adopted {
                        cb.abandon_adoption();
                    } else {
                        cb.set_mode(smmu.name(), BtiMode::Shutdown);
                    }
                }
                return Err(Status::NO_MEMORY);
            }
        };

        {
            ksync::lock!(let mut pmt_guard = bti.lock_pmt_lock());
            ksync::lock!(let mut guard = bti.lock_lock());

            // If this hardware is being adopted, set our initial mode to adopted before
            // proceeding. This will prevent `set_mode_locked` from attempting to
            // reconfigure the hardware. Adopted hardware is supposed to stay in the
            // state it was in when handed to us by the bootloader, and should not even
            // actually change state.
            if initial_mode == BtiMode::Adopted {
                debug_assert!(context_bank.as_ref().is_none_or(|cb| cb.mode() == BtiMode::Adopted));
                *guard.as_mut().mode_mut() = BtiMode::Adopted;
            } else {
                // Temporarily set mode to Invalid so `set_mode_locked` can transition to
                // `initial_mode` (since `Shutdown` is not allowed to transition out).
                *guard.as_mut().mode_mut() = BtiMode::Invalid;
            }

            if let Some(mut cb) = context_bank {
                let cb_ndx = cb.cb_ndx();
                debug_assert!(smmu_guard.available_cbs().test_bit(cb_ndx));
                smmu_guard.as_mut().available_cbs_mut().clear_bit(cb_ndx);
                if let Some(aspace) = maybe_aspace {
                    cb.attach_aspace(&aspace);
                    *pmt_guard.as_mut().aspace_mut() = Some(aspace);
                }
                *guard.as_mut().context_bank_mut() = Some(cb);
            }

            bti.add_smrg_locked(smmu_guard, &mut guard, smrg);

            // In theory, setting the initial mode can never fail. All of the resources
            // which might be needed (the SMRG and Context Bank) have already been
            // allocated, we just need to set up their registers. No PTE pages ever
            // have to be allocated at this point in time as we will (initially) have no
            // pinned memory.
            let res = bti.set_mode_locked(&mut guard, initial_mode);
            debug_assert!(res.is_ok());

            // If we have a context bank, clear any stale fault status on an adopted bank,
            // associate ourselves with our context bank's interrupt, and enable the interrupt at
            // the context bank level (`disable_regs` already cleared non-adopted banks).
            if let Some(ref mut cb) = *guard.as_mut().context_bank_mut() {
                if initial_mode == BtiMode::Adopted {
                    cb.clear_fault_regs_for_adopt();
                }
                let cb_ndx = cb.cb_ndx();
                smmu.associate_bti_irq(&bti, cb_ndx);
                cb.enable_fault_interrupt();
            }
        }

        Ok(bti)
    }

    /// Power transition, `SmmuV2::prepare_power_off`: fills any unshadowed SMRG registers under
    /// this BTI's lock, makes the hardware match none of this BTI's streams, and stops this BTI's
    /// stream match register code from writing to the hardware. The shadow keeps what the
    /// registers held.
    pub(in crate::arm_smmu) fn power_stop_streams(&self, shadow: &RegShadow, gr0: &SmmuMmio) {
        ksync::lock!(let guard = self.lock_lock());
        for smrg in guard.smrg_list().iter() {
            let ndx = smrg.smrg_ndx();
            shadow.fill_smrg(gr0, ndx);
            RegShadow::hw_invalidate_smrg(gr0, ndx);
            shadow.set_smrg_live(ndx, false);
        }
    }

    /// Power transition, `SmmuV2::prepare_power_off`: fills any unshadowed bank registers under
    /// this BTI's lock, deals with a fault this BTI's context bank has recorded and nobody has
    /// seen, disables the bank in the hardware, and stops this BTI's context bank code from
    /// touching the hardware. The shadow keeps what the bank's registers held.
    ///
    /// Taking the lock waits out whatever this BTI has in progress. In that order because a
    /// bank is enabled in the hardware only while its BTI's register code is live: once it is
    /// not, the BTI's TLB invalidations go nowhere, and the hardware must not be reading
    /// through a translation table the BTI is free to change, nor holding a translation to
    /// memory the BTI is free to release.
    pub(crate) fn power_stop_bank(&self, smmu: &SmmuV2, shadow: &RegShadow) {
        let fault_report = {
            ksync::lock!(let mut guard = self.lock_lock());
            let Some(ndx) = guard.context_bank().as_ref().map(|cb| cb.cb_ndx()) else {
                return;
            };
            let cb_base = smmu.get_cb_base(ndx);
            shadow.fill_bank(&smmu.gr1_base(), &cb_base, ndx);
            // The fault interrupt's handler may not have run yet, and its line is already masked.
            // A fault is not lost for that: capture and acknowledge it under `bti.lock`, put the
            // BTI into fault mode, and defer logging until after `bti.lock` drops.
            let name_buf = *guard.name();
            let fault = smmu.power_take_context_fault(ndx);
            let mode_log =
                if fault.is_some() { self.enter_fault_mode_locked(&mut guard) } else { None };
            // Stop table walks (`TCR.EPD0 = 1, EPD1 = 1`) and fault interrupts (`SCTLR.CFIE = 0`)
            // while keeping `SCTLR.M = 1` on a translating stage-1 bank, so any in-flight
            // transaction that matched a stream match register just before `power_stop_streams`
            // faults rather than bypassing stage 1 (`IHI 0062D.c` section 16.2).
            //
            // Once `tlb_invalidate_by_asid()` (`TLBIASID` + `TLBSYNC`) completes, all
            // pre-invalidation transactions on this bank have finished and its cached TLB/walk
            // entries are gone; it is then safe to clear `SCTLR = 0` before releasing `bti.lock`
            // (after which another thread may unpin and release memory with TLB invalidations
            // suppressed). Adopted banks never unpin memory and may use firmware-chosen ASID
            // widths or stage 2, so their `SCTLR = 0` waits until `prepare_power_off`'s global
            // `TLBIALLNSNH` + `TLBGSYNC` (`power_disable_adopted_bank`).
            shadow.hw_stop_bank_walks(&cb_base, ndx);
            if let Some(cb) = guard.context_bank().as_ref()
                && cb.mode() != BtiMode::Adopted
            {
                cb.tlb_invalidate_by_asid();
                RegShadow::hw_disable_bank(&cb_base);
            }
            shadow.set_bank_live(ndx, false);
            fault.map(|f| (ndx, name_buf, f, mode_log))
        };

        if let Some((ndx, name_buf, fault, mode_log)) = fault_report {
            smmu.report_context_fault(ndx, &fault, Some(Self::name_display(&name_buf)));
            if let Some(ref log) = mode_log {
                Self::log_fault_mode(smmu.name(), log);
            }
        }
    }

    /// Power transition, `SmmuV2::prepare_power_off`: finishes disabling an `Adopted` BTI's
    /// context bank (`SCTLR = 0`) after global `TLBIALLNSNH` + `TLBGSYNC` has completed.
    pub(crate) fn power_disable_adopted_bank(&self, smmu: &SmmuV2) {
        ksync::lock!(let guard = self.lock_lock());
        if let Some(cb) = guard.context_bank().as_ref()
            && cb.mode() == BtiMode::Adopted
        {
            RegShadow::hw_disable_bank(&smmu.get_cb_base(cb.cb_ndx()));
        }
    }

    /// Power transition, `SmmuV2::reinit_after_power_on`: writes this BTI's context bank, and
    /// then its stream match register groups, back to the hardware from the shadow, and lets
    /// this BTI's register code use the hardware again. The caller has made sure that no
    /// stream match register is valid, that this bank is disabled (and not live in `shadow`),
    /// and that the TLB has been emptied since.
    ///
    /// When `fixup_iova_bits` is `Some(actual_bits)` (first power-on of an off-at-boot SMMUv2),
    /// this also acquires `pmt_lock` before this BTI's lock, finalizes the provisional
    /// `DeviceAspace`, and updates `TCR.T0SZ`/`TTBR0` in `RegShadow` before replaying to
    /// hardware. Otherwise it runs under one hold of this BTI's lock: whatever this BTI did while
    /// the hardware was not in use changed the shadow only, and is in the hardware when the lock
    /// is released.
    pub(crate) fn power_replay(
        &self,
        smmu: &SmmuV2,
        shadow: &RegShadow,
        fixup_iova_bits: Option<u32>,
        actlr_diffs: &mut ActlrDiffSummary,
    ) {
        if let Some(actual_bits) = fixup_iova_bits {
            ksync::lock!(let mut pmt_guard = self.lock_pmt_lock());
            ksync::lock!(let mut guard = self.lock_lock());
            if let Some(cb) = guard.context_bank().as_ref() {
                debug_assert!(!shadow.bank_live(cb.cb_ndx()));
            }
            if let Some(aspace) = pmt_guard.as_mut().aspace_mut().as_mut() {
                // SAFETY: The caller (`reinit_after_power_on`) disabled all SMRs and banks,
                // performed a global `TLBIALL`, and kept this bank non-live in `shadow`
                // (debug-asserted above), so no live hardware context bank can walk the old `L0`
                // root before `update_iova_bits` and `hw_replay_bank` rewrite `TTBR0`/`TCR.T0SZ`.
                let res = if let Some(cb) = guard.context_bank().as_ref() {
                    let mut inv = cb.make_inval_op();
                    unsafe { aspace.finalize_provisional_bits(actual_bits, &mut inv) }
                } else {
                    unsafe {
                        aspace.finalize_provisional_bits(actual_bits, &mut NoOpTlbInvalidator)
                    }
                };
                res.expect("provisional DeviceAspace finalization is infallible");
            }
            let aspace_ref = pmt_guard.aspace().as_deref();
            if let Some(cb) = guard.as_mut().context_bank_mut().as_mut() {
                debug_assert!(!shadow.bank_live(cb.cb_ndx()));
                cb.update_iova_bits(actual_bits, aspace_ref);
            }
            self.power_replay_locked(smmu, shadow, &guard, actlr_diffs);
        } else {
            ksync::lock!(let guard = self.lock_lock());
            self.power_replay_locked(smmu, shadow, &guard, actlr_diffs);
        }
    }

    fn power_replay_locked(
        &self,
        smmu: &SmmuV2,
        shadow: &RegShadow,
        guard: &SmmuV2BtiLockGuard<'_>,
        actlr_diffs: &mut ActlrDiffSummary,
    ) {
        if let Some(cb) = guard.context_bank().as_ref() {
            let ndx = cb.cb_ndx();
            let cb_base = smmu.get_cb_base(ndx);
            // On an off-at-boot MMU-500 instance powered for the first time, `BankReg::Actlr` has
            // not been filled yet; seed it under this BTI's lock (never touching adopted banks)
            // right before `hw_replay_bank` writes the bank.
            if cb.mode() != BtiMode::Adopted {
                smmu.seed_mmu500_actlr_if_unfilled(shadow, &cb_base, ndx);
            }
            // Enables last, and the BTI's register code live before the lock is released: no
            // change to its translation tables goes without its invalidation from here on.
            shadow.hw_replay_bank(&smmu.gr1_base(), &cb_base, ndx);
            shadow.set_bank_live(ndx, true);
            actlr_diffs.check(smmu, shadow, ndx);
            if cb.mode() == BtiMode::Translation {
                cb.check_address_space_honored(smmu.name());
            } else if cb.mode() == BtiMode::Fault {
                cb.check_faulting_honored(smmu.name());
            }
        }
        for smrg in guard.smrg_list().iter() {
            shadow.hw_replay_smrg(&smmu.gr0_base(), smrg.smrg_ndx());
            shadow.set_smrg_live(smrg.smrg_ndx(), true);
            if *guard.mode() != BtiMode::Adopted {
                smrg.check_smr_honored(smmu.name());
            }
        }
    }

    /// Maps a pinned VMO into this BTI and returns the resulting `SmmuV2Pmt`.
    pub fn map(
        &self,
        pinned_vmo: SmmuPinnedVmo,
        perms: u32,
        req_contig: RequireContiguousMapping,
    ) -> Result<RefPtr<SmmuV2Pmt>, Status> {
        let vmo_offset = pinned_vmo.offset();
        let vmo_size = pinned_vmo.size();

        // Start by checking the basics of our request. IOW - the stuff we can
        // validate without needing to lock anything.
        if !is_page_rounded(vmo_offset) || vmo_size == 0 {
            return Err(Status::INVALID_ARGS);
        }

        if (perms & !ALL_PERM_FLAGS) != 0 || perms == 0 {
            return Err(Status::INVALID_ARGS);
        }

        // TODO(https://fxbug.dev/520619827): Resolve this. Right now, DWC3 tries to
        // make write-only mappings. If we tell them no, things spiral out of control
        // rapidly:
        //
        // 1) The driver does not come up. This is obvious and expected.
        // 2) Someone ends up closing their BTI. This is not right. DF is supposed
        //    to be escrowing these things, no matter what happens with the driver who
        //    uses the BTI.
        // 3) Then, something goes wrong in the driver system such that an attempt to
        //    `dm reboot` just hangs the shell.
        //
        // We need to figure out the proper policy here. If someone wants a
        // particular level of enforcement, and we cannot provide it, what should we
        // be doing? Deny the request and allow them to retry? Silently accept the
        // request and give them a less strict level of access? Allow them to pass a
        // flag which determines if they want strict or lax enforcement?
        //
        // Note: It is not possible for an SMMU using VMSAv8-64 translation tables to
        // create permissions which allow write, but do not allow read. When resolved,
        // write-without-read requests (`(perms & PERM_READ) == 0 && (perms & PERM_WRITE) != 0`)
        // would return `Err(Status::INVALID_ARGS)`.

        // Hold our lock while we check to make sure we are in a state where
        // mapping is possible. IOW - we should be in either Bypass or Translation
        // mode. If we are in something like fault mode, adopted mode, or shutdown mode,
        // we are likely to stay there for a long time (if not forever), and it is
        // worth it to make a quick check to be sure that there is a chance that this
        // request can succeed before going further.
        //
        // After that, we drop `self.lock` while performing VMO contiguity checks (when
        // needed in `Bypass` mode), page-table updates, and `SmmuV2Pmt` heap allocation,
        // and then re-enter `self.lock` to re-validate our mode in case a context fault
        // raced with us.
        let observed_mode = {
            ksync::lock!(let guard = self.lock_lock());
            let mode = *guard.mode();
            if mode != BtiMode::Bypass && mode != BtiMode::Translation {
                return Err(Status::BAD_STATE);
            }
            mode
        };

        // In `Bypass` mode, a `RequireContiguousMapping::Yes` request can only succeed if
        // the underlying pinned VMO range is physically contiguous. Skip this walk in
        // `Translation` mode, where the SMMU maps arbitrary physical pages contiguously in
        // IOVA space.
        if observed_mode != BtiMode::Translation && req_contig == RequireContiguousMapping::Yes {
            pinned_vmo.lookup_contiguous(vmo_offset, vmo_size)?;
        }

        // Perform our mapping if we are in translation mode. Then, create our
        // PMT, giving it ownership of any new mapping we just created.
        let (pmt, mode_changed) = {
            ksync::lock!(let mut pmt_guard = self.lock_pmt_lock());
            let mapped_location = if observed_mode == BtiMode::Translation {
                let mut inv = BtiTlbInvalidator { bti: self };
                let aspace = pmt_guard
                    .as_mut()
                    .aspace_mut()
                    .as_mut()
                    .expect("translation BTI must have aspace");
                // Our `DeviceAspace` updates our page tables and flushes the updates out of the
                // CPU data cache. Take ownership of our new mapping and pass it along to the PMT
                // we are about to create.
                Some(aspace.map(&pinned_vmo, perms, &mut inv, None)?)
            } else {
                None
            };

            // Create our PMT and give it our mapped location (if any). If something goes wrong,
            // the factory method will take care of removing the mapping via our
            // `release_mapping_locked` method.
            // SAFETY: `pmt_guard` holds `self.pmt_lock`.
            let pmt = unsafe {
                SmmuV2Pmt::create(self, &mut pmt_guard, pinned_vmo, observed_mode, mapped_location)
            }
            .ok_or(Status::NO_MEMORY)?;

            // Now enter our lock and attempt to finish the mapping operation. We need to
            // hold the state of the BTI constant during the rest of the process.
            let mode_changed = {
                ksync::lock!(let guard = self.lock_lock());
                // We made it this far because we observed our BTI as being in either the
                // Bypass or Translation state. There is no legal way for a BTI to change from
                // Bypass to Translation (or vice-versa) after being created, so if the
                // current state does not match our observed state, then we must have either
                // faulted or been shut down and will need to bail out. The VMO which had
                // been pinned has been transferred to our PMT and will be unpinned
                // automatically as the PMT drops.
                //
                // Why comparing against the mode we observed is enough, which is to say why the
                // mode cannot have left and come back in a way that matters:
                //
                // 1) Shut down: not during a pin. The dispatcher holds its own lock across the
                //    whole of a pin and across `on_dispatcher_zero_handles`, and a BTI is only
                //    shut down after that.
                // 2) A fault can arrive at any moment (it needs only `lock`), and that is what
                //    this check is for.
                // 3) Leaving the fault state takes `release_quarantine`, which (even without
                //    the dispatcher's lock) takes `pmt_lock` first. We have held
                //    `pmt_lock` since before the mapping was made. So a fault followed by a
                //    release can only have run to completion before we took it, with nothing
                //    of this request in the address space or the PMT list yet, and from there
                //    on this is a pin made after the release, which is allowed. A fault since
                //    then is still a fault now.
                if *guard.mode() != observed_mode {
                    true
                } else {
                    // Add the PMT to the list of active PMTs, and mark it as being in the `Active`
                    // state.
                    // SAFETY: `pmt` was created above with `self` as its owner, and `pmt_guard`
                    // holds `self.pmt_lock`.
                    *unsafe { pmt.guard_pmt_lock_mut(pmt_guard.as_mut().token_mut()) }
                        .state_mut() = SmmuPmtState::Active;
                    pmt_guard.as_mut().active_pmt_list_mut().push_back(pmt.clone());
                    false
                }
            };
            if mode_changed {
                // The PMT never became active, so it still owns the mapping we just made. Give
                // the mapping back now, while we hold `pmt_lock` (and after the lock above
                // has been dropped, as TLB invalidation takes it). `SmmuV2Pmt::drop` takes no
                // locks, so it cannot do this for us.
                // SAFETY: `pmt` was created above with `self` as its owner, and `pmt_guard` holds
                // `self.pmt_lock`.
                let pin = unsafe { pmt.guard_pmt_lock_mut(pmt_guard.as_mut().token_mut()) }
                    .pin_mut()
                    .take();
                let unmapped =
                    pin.unmap(|mapping| self.release_mapping_locked(&mut pmt_guard, Some(mapping)));
                // The PMT keeps the pin, now without a mapping, and unpins it when it is dropped.
                // SAFETY: `pmt` was created above with `self` as its owner, and `pmt_guard` holds
                // `self.pmt_lock`.
                *unsafe { pmt.guard_pmt_lock_mut(pmt_guard.as_mut().token_mut()) }.pin_mut() =
                    MappedPin::new(unmapped.into_vmo(), None);
            }
            (pmt, mode_changed)
        };
        if mode_changed {
            // Dropping the PMT unpins the VMO, which we do outside of `pmt_lock`.
            drop(pmt);
            return Err(Status::BAD_STATE);
        }

        Ok(pmt)
    }

    /// Unmaps a previously mapped [`MappingAllocation`] under `pmt_lock`.
    pub(crate) fn release_mapping_locked(
        &self,
        pmt_guard: &mut Pin<&mut SmmuV2BtiPmtLockGuard<'_>>,
        mapping: Option<MappingAllocation>,
    ) {
        if let Some(alloc) = mapping {
            // Give the mapping back to our `DeviceAspace`, which will manage the process
            // of updating the translation table PTEs and flushing the CPU caches as
            // well as invalidating the TLBs (using the callback we provide).
            let mut inv = BtiTlbInvalidator { bti: self };
            let aspace =
                pmt_guard.as_mut().aspace_mut().as_mut().expect("translation BTI must have aspace");
            aspace.unmap(alloc, &mut inv);
        }
    }

    fn tlb_inval_thunk(&self, base: u64, size: u64) {
        // This callback is invoked from `DeviceAspace` code after it has made some number of
        // modifications to the page tables as they currently exist in RAM. Before it calls into
        // our thunk to invalidate TLBs, it must flush the entries it modified from the CPU cache
        // out to physical memory via `SmmuEnv::clean_dcache_range`.
        //
        // On ARM, `clean_dcache_range` ends with a `dsb sy` instruction, which ensures that the
        // cache flushes have all finished before proceeding, instead of potentially lingering in
        // the execution pipeline waiting to finish. With all of the changes propagated to physical
        // memory, we are safe to begin invalidating the TLB entries for the updated region of the
        // device's address space.
        //
        // We should always have a context bank whenever we are being asked to
        // invalidate our TLBs by our `DeviceAspace`.
        ksync::lock!(let guard = self.lock_lock());
        let cb = guard
            .context_bank()
            .as_ref()
            .expect("context_bank must be present during TLB invalidation");

        // No size means flush everything. Otherwise, just flush the requested range.
        if size == 0 {
            cb.tlb_invalidate_by_asid();
        } else {
            cb.tlb_invalidate_region(base, size);
        }
    }

    /// Releases all quarantined PMTs on this BTI and restores operational mode if faulted.
    pub fn release_quarantine(&self) {
        ksync::lock!(let mut pmt_guard = self.lock_pmt_lock());
        ksync::lock!(let mut guard = self.lock_lock());

        // A BTI which has reached the end of its life has nothing left to release. While
        // `BusTransactionInitiatorDispatcher` gates `zx_bti_release_quarantine` on
        // `zero_handles`, keep this public driver method self-contained for direct callers.
        let Some(smmu) = guard.smmu().clone() else {
            return;
        };
        // Nor does one whose last handle has gone but which still has PMTs. For any direct
        // call arriving after `on_dispatcher_zero_handles`, treat it as if it had never been
        // made: an orphaned BTI's end of life is decided as its PMTs go, from the quarantine
        // counts as they were when it was orphaned. Clearing them here could leave a BTI with
        // no handles, no PMTs and nothing left to end its life.
        if *pmt_guard.orphaned() {
            return;
        }
        let op_mode = smmu.op_mode();
        // The mode we will want to return to depends on the mode our SMMU is operating in.
        let target_mode = match op_mode {
            ArmSmmuMode::Passthru => BtiMode::Bypass,
            ArmSmmuMode::Enforced => BtiMode::Translation,
            ArmSmmuMode::Disabled => {
                panic!("release_quarantine called when SMMU is Disabled");
            }
        };

        // `on_end_of_life` shuts the BTI down before clearing `self.smmu`, so a direct call in
        // that window can still see `Some(smmu)` with `BtiMode::Shutdown`.
        let mode = *guard.mode();
        if mode == BtiMode::Shutdown {
            return;
        }

        // No one should be calling `release_quarantine` on us unless we are in one of
        // the 3 operational states: Fault, Bypass, or Translation.
        debug_assert!(
            mode == BtiMode::Fault || mode == BtiMode::Bypass || mode == BtiMode::Translation
        );

        // `release_quarantine` should be idempotent. If we are already operating in
        // Bypass or Translation, there is nothing to do: in particular nothing to do to
        // our context bank's fault interrupt, or to whatever fault the bank has recorded.
        // Our device may have faulted a moment ago, with the fault worker yet to hear of
        // it. This call cannot be an answer to that fault (nobody has been told of it),
        // and must not throw it away: the worker finds it, and we enter our fault state
        // then, as if the fault had come just after the call.
        if mode == BtiMode::Fault {
            // Reset our "quarantine" bookkeeping.
            *pmt_guard.as_mut().quarantined_pmt_count_mut() = 0;
            *pmt_guard.as_mut().quarantined_page_count_mut() = 0;

            let res = self.set_mode_locked(&mut guard, target_mode);
            debug_assert!(res.is_ok());

            // Listen to our context bank's interrupt again, first discarding what the bank
            // recorded while we were in our fault state. Under the same hold of our lock
            // as the change of mode: with the lock released in between, whatever looks at
            // the bank's fault status then finds a fault recorded, by a BTI which is no
            // longer in its fault state, and puts us straight back into it.
            smmu.reenable_context_bank_irq_locked(self, &guard, ReenableReason::QuarantineReleased);
        }

        // The debug console can invalidate our stream match registers (`smmuv2 isids`), which
        // takes our streams away without changing our mode. Releasing the quarantine is how
        // user mode says it is in control of its hardware again, so give them back.
        for smrg in guard.smrg_list().iter() {
            smrg.revalidate();
        }
    }

    /// Handles the owning `BusTransactionInitiatorDispatcher` reaching zero handles.
    pub fn on_dispatcher_zero_handles(&self) {
        // Start by checking to see if we still have any PMTs keeping us alive (active PMTs, or
        // quarantined PMTs in passthru mode). If we do, we cannot actually fully shut down yet.
        // Instead, we have become "orphaned".
        //
        // If we still have active PMTs (nothing quarantined) we have to stick around,
        // allowing our HW to access the memory it has pinned until it formally unpins
        // the last PMT it had pinned. Only then can we fully shut down.
        //
        // If we have quarantined memory, the situation is slightly worse, at least if
        // we are in passthru mode. If a PMT has been leaked, and its BTI is
        // orphaned, there is no way for user-mode to tell the kernel that it has
        // taken control of its hardware and that it is now safe to un-quarantine its
        // quarantined PMTs. Typically that would happen with a call to
        // `zx_bti_release_quarantine`, but the last handle to the BTI has been closed
        // preventing user-mode from properly following the protocol.
        //
        // In passthru mode, we can only grant or deny a device access to *all* of
        // physical memory, not only portions of it. This is good in-so-much as the
        // hardware can be prevented from accessing any memory (allowing us to return
        // quarantined memory to the physical pool) however we need to stay in
        // deny/fault mode pretty much forever as there is no way for user-mode to
        // give us an all-clear sign given that we are orphaned.
        //
        // We should be able to do better in enforced mode. Once all of the active
        // PMTs have either been formally unpinned, or even leaked and quarantined, we
        // should be able to destroy the BTI instance even if it has been orphaned.
        // The PTE entries will already have been removed and the HW will not be able
        // to access any memory. If a new instance happens to be re-created, newly
        // pinned memory will only be addressable on a per-physical-page basis, and
        // the newly created BTI will not have any valid PTEs, so the hardware will
        // not be able to access any memory, at least not until it successfully pins
        // new pages. It is very important for a driver to make certain that it has
        // stopped all DMA before pinning any new memory. Failure to do so risks the
        // driver either leaking or corrupting its newly pinned memory because of its
        // out of control DMA.
        //
        // So in passthru mode a BTI which is orphaned with a quarantine is never ended: it
        // keeps its streams faulting, and a BTI cannot be created for them again, until the
        // system is restarted. That is by design, and it costs less than it sounds, because of
        // who holds BTIs above the kernel. A BTI is created and kept by the bus driver (the
        // platform bus caches one per device and hands out duplicates), not by the driver of
        // the device. A device driver which crashes closes its duplicate and leaks its pins:
        // the BTI faults, but is not orphaned; if the driver sets `host_restart_on_crash`, the
        // restarted driver is handed the same BTI, stops its device and releases the quarantine.
        // Driver manager reboots the system on a crash of any non-colocated driver host whose
        // root driver does not set `host_restart_on_crash` (the default platform-bus inherits).
        // Anything else which hands out BTIs for devices behind an SMMU has to keep a handle in
        // the same way.
        let (was_orphaned, quarantined_page_count, quarantined_pmt_count) = {
            ksync::lock!(let mut pmt_guard = self.lock_pmt_lock());
            ksync::lock!(let guard = self.lock_lock());
            assert!(!*pmt_guard.zero_handles());
            debug_assert!(!*pmt_guard.orphaned());
            *pmt_guard.as_mut().zero_handles_mut() = true;

            let q_pmt = *pmt_guard.quarantined_pmt_count();
            let q_page = *pmt_guard.quarantined_page_count();

            // These must either both be zero, or both be non-zero.
            debug_assert_eq!(q_pmt == 0, q_page == 0);

            let smmu = guard.smmu().as_ref().expect("active BTI must have SMMU");
            let orphaned = if q_page != 0 && smmu.op_mode() != ArmSmmuMode::Enforced {
                // If we have quarantined PMTs, we should already be in the Fault state.
                debug_assert_eq!(*guard.mode(), BtiMode::Fault);
                true
            } else {
                // If we have no (logically) quarantined PMTs, or we are operating in
                // Enforced mode, then we are orphaned iff we have active PMTs which are
                // still alive.
                !pmt_guard.active_pmt_list().is_empty()
            };

            *pmt_guard.as_mut().orphaned_mut() = orphaned;
            (orphaned, q_page, q_pmt)
        };

        // If the last handle is gone while PMTs are still quarantined, user mode can no longer
        // release the quarantine: log it. This is independent of whether we are orphaned. A BTI
        // closed while it merely has pinned PMTs has leaked nothing (yet), and in Enforced mode a
        // BTI with only quarantined PMTs is not orphaned but has still leaked them.
        if quarantined_pmt_count != 0 {
            self.print_quarantine_warning(
                BtiPageLeakReason::BtiOrphanedWithQuarantinedPmts,
                quarantined_page_count,
                quarantined_pmt_count as usize,
            );
        }

        if !was_orphaned {
            // If we were not orphaned, then nothing keeps us alive: we have no active PMTs, any
            // quarantined ones do not need us (Enforced mode), and user-mode no longer has any
            // handles to us. We can now safely shut down and remove ourselves from our parent
            // SMMU instance.
            self.on_end_of_life();
        }
    }

    /// Conducts final cleanup when this BTI reaches the end of its life.
    ///
    /// There are two possible ways to get here:
    /// 1) The final user-mode handle to the BTI is closed (or its dispatcher could not be
    ///    created), the BTI has no active PMTs, and either it has no quarantined PMTs or the SMMU
    ///    is in `Enforced` mode (`on_dispatcher_zero_handles`).
    /// 2) An orphaned BTI loses its last active PMT (whether already unpinned or leaked when its
    ///    final handle closes), and either it has no quarantined PMTs or the SMMU is in `Enforced`
    ///    mode (`on_pmt_zero_handles`).
    pub(crate) fn on_end_of_life(&self) {
        // We should never be calling `on_end_of_life` twice.
        let smmu = {
            ksync::lock!(let guard = self.lock_lock());
            guard.smmu().as_ref().expect("on_end_of_life called twice").clone()
        };
        smmu.shutdown_bti(self);
        {
            ksync::lock!(let mut guard = self.lock_lock());
            *guard.as_mut().smmu_mut() = None;
        }
    }

    fn print_quarantine_warning(
        &self,
        reason: BtiPageLeakReason,
        total_leaked_pages: u64,
        total_leaked_vmos: usize,
    ) {
        let name_buf = {
            ksync::lock!(let guard = self.lock_lock());
            *guard.name()
        };
        SmmuEnv::print_quarantine_warning(
            self.bti_id,
            &name_buf,
            reason,
            total_leaked_pages,
            total_leaked_vmos,
        );
    }

    /// Returns the minimum contiguity guaranteed by this BTI.
    ///
    /// This and the other queries below can be called for a BTI which has reached the end of its
    /// life: the dispatcher does not hold off `zx_object_get_info` while another thread closes
    /// the last handle. Such a BTI guarantees nothing and maps nothing.
    pub fn minimum_contiguity(&self) -> u64 {
        let op_mode = {
            ksync::lock!(let guard = self.lock_lock());
            let Some(ref smmu) = *guard.smmu() else {
                return PAGE_SIZE;
            };
            smmu.op_mode()
        };
        match op_mode {
            // If we are operating in passthru mode, then we are not actually doing any
            // translation. We cannot guarantee any contiguity beyond the CPUs' page
            // size.
            ArmSmmuMode::Passthru => PAGE_SIZE,

            // If we are operating in fully-enforced mode, then we currently guarantee
            // that all of our mappings will be made contiguous from the perspective of
            // the initiator HW.
            ArmSmmuMode::Enforced => u64::MAX,

            // It should be impossible for our SMMU to be in Disabled mode. If the
            // bootloaders configured the SMMUs to operate in Disabled mode, then we
            // should never have created an `SmmuV2` instance, and therefore should not
            // have been able to create any `SmmuV2Bti` instances either (we should have
            // created a `StubIommu` instance instead).
            ArmSmmuMode::Disabled => {
                debug_assert!(false);
                0
            }
        }
    }

    /// Returns the virtual address space size managed by this BTI.
    pub fn aspace_size(&self) -> u64 {
        ksync::lock!(let guard = self.lock_lock());
        let Some(ref smmu) = *guard.smmu() else {
            return 0;
        };
        match smmu.op_mode() {
            // If we are operating in passthru mode, then the address space that
            // initiator HW sees is going to be the physical address space of the
            // system, which is functionally unlimited in size.
            ArmSmmuMode::Passthru => u64::MAX,

            // If we are operating in fully-enforced mode, then the address space that
            // initiator HW sees depends on this BTI's context bank's configuration.
            // The context bank goes before the SMMU reference does as a BTI is shut down.
            ArmSmmuMode::Enforced => guard.context_bank().as_ref().map_or(0, |cb| cb.aspace_size()),

            // See above, it should be impossible to get here.
            ArmSmmuMode::Disabled => {
                debug_assert!(false);
                0
            }
        }
    }

    /// Returns the total number of active and quarantined PMTs on this BTI.
    pub fn pmo_count(&self) -> u64 {
        ksync::lock!(let pmt_guard = self.lock_pmt_lock());
        (pmt_guard.active_pmt_list().len() as u64) + *pmt_guard.quarantined_pmt_count()
    }

    /// Returns the number of quarantined PMTs on this BTI.
    pub fn quarantine_count(&self) -> usize {
        ksync::lock!(let pmt_guard = self.lock_pmt_lock());
        *pmt_guard.quarantined_pmt_count() as usize
    }

    /// Returns whether this BTI is currently in `BtiMode::Fault`.
    pub fn in_fault_state(&self) -> bool {
        ksync::lock!(let guard = self.lock_lock());
        // It should not be possible to get here unless we are in an operational state, or have
        // reached the end of our life.
        let mode = *guard.mode();
        debug_assert!(
            mode == BtiMode::Fault
                || mode == BtiMode::Bypass
                || mode == BtiMode::Translation
                || mode == BtiMode::Shutdown
        );
        mode == BtiMode::Fault
    }

    /// Copies the BTI's debug name into `out_name`.
    pub fn get_name(&self, out_name: &mut [u8; ZX_MAX_NAME_LEN]) {
        ksync::lock!(let guard = self.lock_lock());
        *out_name = *guard.name();
    }

    /// Sets the BTI's debug name from `name`.
    pub fn set_name(&self, name: &[u8]) {
        ksync::lock!(let mut guard = self.lock_lock());
        let mut buf = [0u8; ZX_MAX_NAME_LEN];
        let nul_len = name.iter().position(|&b| b == 0).unwrap_or(name.len());
        let copy_len = nul_len.min(ZX_MAX_NAME_LEN - 1);
        buf[..copy_len].copy_from_slice(&name[..copy_len]);
        *guard.as_mut().name_mut() = buf;
    }

    /// Shuts down this BTI's hardware resources and returns its SMRGs and ContextBank to the SMMU.
    pub(crate) fn shutdown(&self, smmu_guard: &mut Pin<&mut SmmuV2LockGuard<'_>>) {
        pin_init::stack_pin_init!(
            let local_smrgs = DoublyLinkedList::<
                UniquePtr<StreamMatchRegGroup>,
                DefaultObjectTag,
                TrackingSize,
            >::new()
        );
        let local_cb: Option<UniquePtr<ContextBank>>;

        {
            ksync::lock!(let mut pmt_guard = self.lock_pmt_lock());
            {
                ksync::lock!(let mut guard = self.lock_lock());
                debug_assert_ne!(*guard.mode(), BtiMode::Shutdown);

                // Lock down all of the hardware, and place ourselves in the shutdown
                // state first. This should never fail as we should never be shutting down
                // any adopted configuration.
                let mode_res = self.set_mode_locked(&mut guard, BtiMode::Shutdown);
                assert!(mode_res.is_ok());

                // Mark our resources in the SMMU bookkeeping as being available for
                // allocation once again. We are finished messing with the registers; they
                // belong to our SMMU instance once again.
                for smrg in guard.smrg_list().iter() {
                    debug_assert!(!smmu_guard.available_smrgs().test_bit(smrg.smrg_ndx()));
                    smmu_guard.as_mut().available_smrgs_mut().set_bit(smrg.smrg_ndx());
                }

                if let Some(ref cb) = *guard.context_bank() {
                    // At this point in time, we should be certain that we no longer have any
                    // registered context bank IRQs, and that there are not any context bank
                    // interrupts in flight targeting this BTI. This was taken care of for us by
                    // our SMMU instance during `SmmuV2::shutdown_bti`.
                    debug_assert!(!smmu_guard.available_cbs().test_bit(cb.cb_ndx()));
                    smmu_guard.as_mut().available_cbs_mut().set_bit(cb.cb_ndx());
                }

                // If we are shutting down, we should not have any active PMTs left. Nor any
                // quarantined ones, except in Enforced mode: there a quarantined PMT's mapping
                // is already gone, it does not keep us alive, and the last handle can be closed
                // with the quarantine never released.
                debug_assert!(pmt_guard.active_pmt_list().is_empty());
                debug_assert!(
                    *pmt_guard.quarantined_pmt_count() == 0
                        || guard
                            .smmu()
                            .as_ref()
                            .is_some_and(|smmu| smmu.op_mode() == ArmSmmuMode::Enforced)
                );
                debug_assert_eq!(
                    *pmt_guard.quarantined_pmt_count() == 0,
                    *pmt_guard.quarantined_page_count() == 0
                );

                // Move our resources outside of our lock's scope so that they can
                // return to the heap after the lock has been dropped.
                while let Some(smrg) = guard.as_mut().smrg_list_mut().pop_front() {
                    local_smrgs.as_mut().push_back(smrg);
                }
                local_cb = guard.as_mut().context_bank_mut().take();
            }

            // If we have a device address space, clear mappings it may still have.
            //
            // Note: We do not need to actually perform any TLB invalidating during this
            // process. When we shut down all of our hardware (above) we cleared and
            // disabled the TTBRs in our context bank, and then invalidated all of our
            // TLB entries using our CB's ASID. The TLB cache cannot have any valid
            // entries in it referring to any part of our PTEs, and there is no way for
            // hardware to establish any new TLB entries since both of our TTBRs are
            // disabled.
            //
            // TODO(johngro): Consider (as an optimization pass) changing the way that
            // `free_translation_tables` works. Right now it is doing stuff like flushing
            // dirty PTEs to physical memory, and requiring a TLB invalidate callback.
            // Provided we make the invariant for calling `free_translation_tables` "You
            // must have disabled your HW and invalidated your TLBs before calling
            // this", we don't need to do this stuff anymore. We can optimize the
            // method, remove the need to pass a callback, and even auto-invoke it from
            // `Drop` instead of needing to manually call it. Then, all we need to do
            // here is drop our `Box<DeviceAspace>`.
            if let Some(mut aspace) = pmt_guard.as_mut().aspace_mut().take() {
                debug_assert!(local_cb.is_some());
                aspace.free_translation_tables(&mut NoOpTlbInvalidator);
            }
        }

        // Now go ahead and destroy the resource bookkeeping.
        local_smrgs.as_mut().clear();
        drop(local_cb);
    }

    /// Returns `true` if any SMRG owned by this BTI intersects `stream_ids`.
    pub(crate) fn smr_intersects(&self, stream_ids: SmrValue) -> bool {
        ksync::lock!(let guard = self.lock_lock());
        for smrg in guard.smrg_list().iter() {
            if smrg.stream_ids().intersects(stream_ids) {
                return true;
            }
        }
        false
    }

    /// Adds a `StreamMatchRegGroup` to this BTI under `smmu_guard`.
    pub(crate) fn add_smrg(
        &self,
        smmu_guard: &mut Pin<&mut SmmuV2LockGuard<'_>>,
        smrg: UniquePtr<StreamMatchRegGroup>,
    ) {
        ksync::lock!(let mut guard = self.lock_lock());
        self.add_smrg_locked(smmu_guard, &mut guard, smrg);
    }

    /// Adds a `StreamMatchRegGroup` to this BTI under both `smmu_guard` and `guard`.
    pub(crate) fn add_smrg_locked(
        &self,
        smmu_guard: &mut Pin<&mut SmmuV2LockGuard<'_>>,
        guard: &mut Pin<&mut SmmuV2BtiLockGuard<'_>>,
        smrg: UniquePtr<StreamMatchRegGroup>,
    ) {
        // Currently, there are only three places that we ever add an SMRG to a BTI:
        //
        // 1) As we create the BTI for a user's new `BtiDispatcher`.
        // 2) As we adopt the SMRG from initial hardware state and create a new BTI to
        //    contain it.
        // 3) During adoption when we find another SMRG to adopt which is in
        //    translation mode and whose `cb_ndx` matches this BTI's currently configured
        //    context bank.
        //
        // In case #1, the SMRG we just created should have come from the pool of free
        // SMRGs, and should be in the `Invalid` state with an invalid context bank
        // index.
        //
        // For case #2, the SMRG may or may not have an associated context bank, but
        // if it does, the SMRG should be in translation mode, and the BTI we created
        // for the adopted SMRG should already have adopted the `ContextBank` as
        // specified by the SMRG's register state.
        //
        // Finally, for case #3, the only reason the adoption code should be adding
        // another SMRG to this BTI would be because it discovered one in `Translation`
        // mode whose `cb_ndx` matches the index of this BTI's context bank.
        //
        // So, if this SMRG is in translation mode, assert that we have a context
        // bank, and the index of the context bank matches that of the adopted SMRG.
        //
        // TODO(johngro): When we get around to allowing user-mode to add a new SMRG to
        // an existing BTI, we need to make sure that the SMRG (which will be in a
        // locked-down state) is reconfigured to match the BTI's current state. IOW -
        // If the BTI is operating, the SMRG will need to be configured for
        // translation, pointed at this BTI's CB, and enabled.
        if smrg.mode() == S2crType::Translation {
            debug_assert!(guard.context_bank().is_some());
            debug_assert_eq!(guard.context_bank().as_ref().unwrap().cb_ndx(), smrg.cb_ndx());
        }

        // The SMRG we are adding should not be marked as in-use at the SMMU level (yet).
        debug_assert!(smmu_guard.available_smrgs().test_bit(smrg.smrg_ndx()));

        // Everything checks out. Add the SMRG to our list, and mark it as in use in
        // our parent SMMU.
        smmu_guard.as_mut().available_smrgs_mut().clear_bit(smrg.smrg_ndx());
        guard.as_mut().smrg_list_mut().push_back(smrg);
    }

    /// Sets the operating mode of this BTI and its owned hardware blocks.
    pub(crate) fn set_mode_locked(
        &self,
        guard: &mut Pin<&mut SmmuV2BtiLockGuard<'_>>,
        target_mode: BtiMode,
    ) -> Result<(), Status> {
        // Are we already there?
        if target_mode == *guard.mode() {
            return Ok(());
        }

        // Adopted and Shutdown BTIs can never change mode.
        if *guard.mode() == BtiMode::Adopted || *guard.mode() == BtiMode::Shutdown {
            return Err(Status::BAD_STATE);
        }

        let op_mode = guard.smmu().as_ref().expect("active BTI must have SMMU").op_mode();

        // Record our new mode.
        *guard.as_mut().mode_mut() = target_mode;

        // If we are changing to Fault mode while our SMMU is operating in Enforced
        // mode, we are basically finished. Access control is handled at the
        // per-address level in our address space, we don't need to do anything
        // special to protect ourselves against rogue hardware.
        if target_mode == BtiMode::Fault && op_mode == ArmSmmuMode::Enforced {
            return Ok(());
        }

        let mut smmu_name_buf = [0u8; 32];
        let smmu_name = {
            let s = guard.smmu().as_ref().expect("active BTI must have SMMU").name().as_bytes();
            let len = s.len().min(smmu_name_buf.len());
            smmu_name_buf[..len].copy_from_slice(&s[..len]);
            core::str::from_utf8(&smmu_name_buf[..len]).unwrap_or("")
        };

        // When we are shutting down, disable our stream match registers before taking the context
        // bank apart. With no stream match register of ours valid, nothing new is routed to the
        // bank while its registers are rewritten, and a device which is still issuing DMA cannot
        // latch a new fault in the bank after `clear_fault_regs` clears it.
        //
        // (Every other change of mode leaves the streams routed to the bank, because the bank is
        // either not yet reachable or is not walking a table when its registers are rewritten.)
        if target_mode == BtiMode::Shutdown {
            for smrg in guard.as_mut().smrg_list_mut().iter_mut() {
                smrg.disable_pinned();
            }
        }

        // We were not adopted, so we should be able to assert that we have a
        // context bank. Do so, then configure our context bank for its new mode.
        let cb_ndx = {
            let cb = guard
                .as_mut()
                .context_bank_mut()
                .as_mut()
                .expect("non-adopted BTI must have a context bank");
            cb.set_mode(smmu_name, target_mode);
            cb.cb_ndx()
        };

        // For every mode other than `Shutdown`, enforcement policy is controlled through the
        // context bank, so enable all stream match registers and point them at our context bank.
        if target_mode != BtiMode::Shutdown {
            for smrg in guard.as_mut().smrg_list_mut().iter_mut() {
                smrg.enable_for_context_bank_pinned(smmu_name, cb_ndx);
            }
        }

        Ok(())
    }

    /// Places this BTI into `Fault` mode under `guard` (or leaves an `Adopted` BTI's stream and
    /// translation state untouched) and returns a [`FaultModeLog`] to print via
    /// [`Self::log_fault_mode`].
    pub(crate) fn enter_fault_mode_locked(
        &self,
        guard: &mut Pin<&mut SmmuV2BtiLockGuard<'_>>,
    ) -> Option<FaultModeLog> {
        // TODO(johngro): Currently, the only thing for us to do here is to enter
        // "Fault" mode. Some day, we'd like to define a signal that we can raise on
        // our BTI object so that user-mode is aware that this has happened. See the
        // section "BTI Dispatchers should have a 'faulted' signal" in the top-level
        // README.md for more details.
        //
        // There should be nothing for us to do if we are already shut down.
        if *guard.mode() == BtiMode::Shutdown || guard.smmu().is_none() {
            return None;
        }

        // The only way this should ever be the case is if we have adopted hardware
        // whose SMRG registers didn't specify a valid context bank, but secretly
        // actually had one which was configured using virtualized register
        // techniques by the system at either EL2/sEL3. In theory, we can promote
        // this to an ASSERT, but for now it is just a warning.
        let missing_cb = guard.context_bank().is_none();
        let was_adopted = *guard.mode() == BtiMode::Adopted;
        if !was_adopted {
            let res = self.set_mode_locked(guard, BtiMode::Fault);
            debug_assert!(res.is_ok());
        }

        let mut sid_buf = [0u8; 128];
        let sid_len = Self::render_sid_list_locked(guard, &mut sid_buf).len();
        Some(FaultModeLog { missing_cb, was_adopted, sid_buf, sid_len })
    }

    /// Emits the console diagnostic lines captured by [`Self::enter_fault_mode_locked`].
    pub(crate) fn log_fault_mode(smmu_name: &str, log: &FaultModeLog) {
        if log.missing_cb {
            dprintf!(
                INFO,
                "{}: WARNING - Context fault received, but BTI has no associated context bank.\n",
                smmu_name
            );
        }

        let sid_str = core::str::from_utf8(&log.sid_buf[..log.sid_len]).unwrap_or("");
        if log.was_adopted {
            // Adopted BTIs never rewrite their stream or translation state (`set_mode_locked`
            // refuses `Adopted`). The fault report has been logged and `SCTLR.CFIE` cleared on
            // the bank so further faults on this adopted bank do not storm the CPU.
            dprintf!(
                INFO,
                "{}: Adopted BTI controlling StreamID(s) [{}] took a context fault; further \
                 fault interrupts on this bank are disabled.\n",
                smmu_name,
                sid_str
            );
        } else {
            dprintf!(
                INFO,
                "{}: BTI controlling StreamID(s) [{}] has entered fault mode.\n",
                smmu_name,
                sid_str
            );
        }
    }

    /// Places this BTI into `Fault` mode under `guard` and logs the transition.
    pub(crate) fn handle_fault_locked(&self, guard: &mut Pin<&mut SmmuV2BtiLockGuard<'_>>) {
        if let Some(log) = self.enter_fault_mode_locked(guard) {
            let smmu_name =
                guard.smmu().as_ref().expect("checked in enter_fault_mode_locked").name();
            Self::log_fault_mode(smmu_name, &log);
        }
    }

    /// Returns the context bank index under `guard` (or `u32::MAX` if none).
    #[inline]
    pub(crate) fn cb_ndx_locked(guard: &SmmuV2BtiLockGuard<'_>) -> u32 {
        guard.context_bank().as_ref().map_or(u32::MAX, |cb| cb.cb_ndx())
    }

    /// Returns the context bank index (or `u32::MAX` if none).
    #[inline]
    pub(crate) fn cb_ndx(&self) -> u32 {
        ksync::lock!(let guard = self.lock_lock());
        Self::cb_ndx_locked(&guard)
    }

    /// Invalidates all SMRGs on this BTI (used by debug console `smmuv2 isids`).
    pub(crate) fn invalidate_sids(&self) -> Result<(), Status> {
        ksync::lock!(let guard = self.lock_lock());
        // Adopted and Shutdown BTIs can never invalidate their Stream IDs.
        if *guard.mode() == BtiMode::Adopted || *guard.mode() == BtiMode::Shutdown {
            return Err(Status::BAD_STATE);
        }
        for smrg in guard.smrg_list().iter() {
            smrg.invalidate();
        }
        Ok(())
    }

    /// Renders the space-separated list of 16-bit Stream IDs matched by this BTI into `buffer`.
    pub(crate) fn render_sid_list_locked<'a>(
        guard: &SmmuV2BtiLockGuard<'_>,
        buffer: &'a mut [u8],
    ) -> &'a str {
        // Stop accumulating characters and automatically truncate the string if we run out of room
        // in `buffer`.
        //
        // The list ends with the last whole entry which fits, and the loops stop there. A fully
        // wildcarded mask matches up to 32768 Stream IDs, and our callers (the fault report
        // among them) hold the BTI's `lock`, so we do not iterate over entries which cannot be
        // shown.
        let mut pos = 0usize;
        let mut first = true;
        const HEX: &[u8; 16] = b"0123456789abcdef";

        'outer: for smrg in guard.smrg_list().iter() {
            for id in smrg.stream_ids() {
                let needed = if first { 6 } else { 7 };
                if pos + needed > buffer.len() {
                    break 'outer;
                }
                if !first {
                    buffer[pos] = b' ';
                    pos += 1;
                }
                first = false;
                buffer[pos] = b'0';
                buffer[pos + 1] = b'x';
                buffer[pos + 2] = HEX[((id >> 12) & 0xf) as usize];
                buffer[pos + 3] = HEX[((id >> 8) & 0xf) as usize];
                buffer[pos + 4] = HEX[((id >> 4) & 0xf) as usize];
                buffer[pos + 5] = HEX[(id & 0xf) as usize];
                pos += 6;
            }
        }
        core::str::from_utf8(&buffer[..pos]).unwrap_or("")
    }

    /// Handles explicit `SmmuV2Pmt::unpin` of a child PMT.
    ///
    /// # Safety
    ///
    /// `pmt` must be owned by `self`.
    pub(crate) unsafe fn on_pmt_unpin(&self, pmt: &SmmuV2Pmt) {
        let mut removed_pmt: Option<RefPtr<SmmuV2Pmt>> = None;

        // If there is still a PMO to unpin, move it outside of the scope of the lock
        // before doing so.
        let mut released_vmo = {
            // Release the mapping for this PMT, if any. If the PMT has no mapping in
            // the device's address space (as would be the case if this BTI is operating
            // in passthru mode), then this will be a no-op.
            ksync::lock!(let mut pmt_guard = self.lock_pmt_lock());
            // The mapping goes first. Only what comes back from `unmap` can be released.
            // SAFETY: The caller promises that `self` owns `pmt`, and `pmt_guard` holds
            // `self.pmt_lock`.
            let pin =
                unsafe { pmt.guard_pmt_lock_mut(pmt_guard.as_mut().token_mut()) }.pin_mut().take();
            let unmapped =
                pin.unmap(|mapping| self.release_mapping_locked(&mut pmt_guard, Some(mapping)));

            // SAFETY: The caller promises that `self` owns `pmt`, and `pmt_guard` holds
            // `self.pmt_lock`.
            let state = *unsafe { pmt.guard_pmt_lock(pmt_guard.token()) }.state();
            if state == SmmuPmtState::Active {
                debug_assert!(pmt.in_container());
                // SAFETY: The caller promises that `self` owns `pmt`, `state == SmmuPmtState::Active`
                // was verified above, and every `Active` PMT owned by `self` is linked in
                // `self.active_pmt_list`.
                removed_pmt = unsafe { pmt_guard.as_mut().active_pmt_list_mut().erase(pmt) };
                debug_assert!(removed_pmt.is_some());
                // SAFETY: The caller promises that `self` owns `pmt`, and `pmt_guard` holds
                // `self.pmt_lock`.
                *unsafe { pmt.guard_pmt_lock_mut(pmt_guard.as_mut().token_mut()) }.state_mut() =
                    SmmuPmtState::Released;
            } else {
                debug_assert!(!pmt.in_container());
                debug_assert!(!unmapped.has_vmo());
            }

            unmapped.into_vmo()
        };

        // Drop the list's `RefPtr<SmmuV2Pmt>` outside `pmt_lock` so that if it was the
        // last reference to `pmt`, we do not interact with the heap while a lock is held.
        drop(removed_pmt);

        // Now that the lock is dropped, if we took ownership of the PMO, we can let
        // it go out of scope now, releasing the pages back to the PMM as we do.
        released_vmo.reset();
    }

    /// Handles `SmmuV2Pmt::on_zero_handles` when a PMT's dispatcher reaches zero user handles.
    ///
    /// # Safety
    ///
    /// `pmt` must be owned by `self`.
    pub(crate) unsafe fn on_pmt_zero_handles(&self, pmt: &SmmuV2Pmt) {
        let quarantined_page_count: u64;
        let quarantined_pmt_count: u64;
        let was_orphaned: bool;
        let reached_end_of_life: bool;
        let mut removed_pmt: Option<RefPtr<SmmuV2Pmt>> = None;

        // If there is still a PMO to unpin, move it outside of the scope of the lock
        // before doing so.
        let mut quarantined_vmo = {
            // Release the mapping for this PMT, if any.
            ksync::lock!(let mut pmt_guard = self.lock_pmt_lock());
            // The mapping goes first. Only what comes back from `unmap` can be released.
            // SAFETY: The caller promises that `self` owns `pmt`, and `pmt_guard` holds
            // `self.pmt_lock`.
            let pin =
                unsafe { pmt.guard_pmt_lock_mut(pmt_guard.as_mut().token_mut()) }.pin_mut().take();
            let unmapped =
                pin.unmap(|mapping| self.release_mapping_locked(&mut pmt_guard, Some(mapping)));

            ksync::lock!(let mut guard = self.lock_lock());
            // Our SMMU reference is cleared by `on_end_of_life`. A PMT which was explicitly
            // unpinned (`Released`) may legitimately have its final handle closed after that
            // point: `zx_pmt_unpin` unpins first and only then drops the handle, and the last BTI
            // handle can be closed in between. So do not demand an SMMU here; the operating mode
            // is only consulted below when deciding whether an orphaned BTI can shut down.
            // `None` once this BTI has reached end of life.
            let op_mode = guard.smmu().as_ref().map(|smmu| smmu.op_mode());

            // SAFETY: The caller promises that `self` owns `pmt`, and `pmt_guard` holds
            // `self.pmt_lock`.
            let state = *unsafe { pmt.guard_pmt_lock(pmt_guard.token()) }.state();
            debug_assert_ne!(state, SmmuPmtState::Initial);
            if state == SmmuPmtState::Active {
                // If a PMT has its last handle closed before being formally unpinned,
                // then we have leaked the PMT and will need to quarantine it.
                //
                // Start by entering fault mode.
                let set_fault_res = self.set_mode_locked(&mut guard, BtiMode::Fault);
                assert!(set_fault_res.is_ok());

                // Remove the PMT from the active set of PMTs and flag it as quarantined.
                debug_assert!(pmt.in_container());
                // SAFETY: The caller promises that `self` owns `pmt`, `state == SmmuPmtState::Active`
                // was verified above, and every `Active` PMT owned by `self` is linked in
                // `self.active_pmt_list`.
                removed_pmt = unsafe { pmt_guard.as_mut().active_pmt_list_mut().erase(pmt) };
                debug_assert!(removed_pmt.is_some());
                // SAFETY: The caller promises that `self` owns `pmt`, and `pmt_guard` holds
                // `self.pmt_lock`.
                *unsafe { pmt.guard_pmt_lock_mut(pmt_guard.as_mut().token_mut()) }.state_mut() =
                    SmmuPmtState::Quarantined;

                // Update our stats and take note of what they are so we can log an
                // appropriate warning.
                let pmt_pages = pmt.pages(pmt_guard.token());
                *pmt_guard.as_mut().quarantined_page_count_mut() += pmt_pages;
                *pmt_guard.as_mut().quarantined_pmt_count_mut() += 1;
            } else {
                // If this PMT was not active, then it should be in the Released state and
                // not on the active list.
                debug_assert_eq!(state, SmmuPmtState::Released);
                debug_assert!(!pmt.in_container());
                debug_assert!(!unmapped.has_vmo());
            }

            // The BTI's totals, whichever state this PMT was in: PMTs quarantined earlier
            // count towards the decision below even when this one was properly unpinned.
            quarantined_page_count = *pmt_guard.quarantined_page_count();
            quarantined_pmt_count = *pmt_guard.quarantined_pmt_count();
            debug_assert_eq!(quarantined_page_count == 0, quarantined_pmt_count == 0);

            // If we were orphaned, and this was the last active PMT, and we either have no
            // quarantined PMTs or are operating in Enforced mode, then we have reached end of
            // life. Decide it here, under the lock, and stop being orphaned as we do: other PMTs
            // of ours (already unpinned) may have their last handles closed concurrently or
            // later, and must not decide it a second time.
            was_orphaned = *pmt_guard.orphaned();
            reached_end_of_life = was_orphaned
                && pmt_guard.active_pmt_list().is_empty()
                && (quarantined_pmt_count == 0 || op_mode == Some(ArmSmmuMode::Enforced));
            if reached_end_of_life {
                *pmt_guard.as_mut().orphaned_mut() = false;
            }
            unmapped.into_vmo()
        };

        drop(removed_pmt);

        // Now that we are outside of the locks, we can handle any final cleanup
        // tasks:
        //
        // 1) If this PMT was leaked, we need to log a warning.
        // 2) If we reached end of life (decided above), we can clean up now.
        // 3) If we quarantined a pinned memory object, we can now return its pages to
        //    the PMM. We don't need to actually keep it around, since we have either
        //    revoked access to that specific region of memory (if we are in enforced
        //    mode), or revoked the device's access to all memory (because we are in
        //    passthru mode).

        // #1 : Log a warning if needed.
        if quarantined_vmo.has_vmo() {
            let reason = if was_orphaned {
                BtiPageLeakReason::PmtQuarantinedWhenBtiOrphaned
            } else {
                BtiPageLeakReason::PmtQuarantined
            };
            self.print_quarantine_warning(
                reason,
                quarantined_page_count,
                quarantined_pmt_count as usize,
            );
        }

        // #2 : Shutdown if it is time.
        if reached_end_of_life {
            self.on_end_of_life();
        }

        // #3 : Release our VMO (if any).
        quarantined_vmo.reset();
    }
}
