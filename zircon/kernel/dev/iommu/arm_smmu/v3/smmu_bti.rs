// Copyright 2025 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! ARM SMMUv3 Bus Transaction Initiator (`SmmuV3Bti`) implementation.
//!
//! This is the SMMUv2 `SmmuV2Bti` (`v2/smmu_bti.rs`) with the hardware underneath it replaced:
//! where the SMMUv2 BTI owns stream matching register groups and a context bank, this one owns a
//! [`StreamGroup`] and, on an enforced SMMU, a [`ContextDescriptor`]. Pinning, quarantine and
//! orphaning are unchanged, and methods keep their SMMUv2 names and order so that the two files
//! can be compared.

use crate::arm_smmu::common::env::SmmuRawMutex;
use core::pin::Pin;
use debug::dprintf;
use fbl::{
    DefaultObjectTag, DoublyLinkedList, DoublyLinkedListContainable, DoublyLinkedListNode,
    Recyclable, RefPtr, TrackingSize, UniquePtr, pin_make_ref_counted,
};
use ksync::{KCell, KMutex};
use pin_init::{pin_data, pinned_drop};
use zx_status::Status;

use crate::arm_smmu::common::utils::BtiMode;
use crate::arm_smmu::common::{
    ALL_PERM_FLAGS, ArmSmmuMode, BtiPageLeakReason, DEFAULT_MAX_PAGE_CACHE_ENTRIES,
    DEFAULT_TTBR0_ADDR_SPACE_SZ, DRIVER_OOPS_BANNER, DeviceAspace, EscapedName,
    IOMMU_FLAG_PERM_READ, IOMMU_FLAG_PERM_WRITE, MappedPin, MappingAllocation, PAGE_SIZE,
    PinnedVmoSource, RequireContiguousMapping, SmmuEnv, SmmuPinnedVmo, TlbInvalidator,
    ZX_MAX_NAME_LEN, is_page_rounded,
};
use crate::arm_smmu::v3::context_descriptor::ContextDescriptor;
use crate::arm_smmu::v3::smmu::{SmmuV3, SmmuV3LockGuard};
use crate::arm_smmu::v3::smmu_pmt::{SmmuPmtState, SmmuV3Pmt};
use crate::arm_smmu::v3::stream_group::StreamGroup;
use crate::arm_smmu::v3::structures::{Cmd, EventRecord, SteConfig, event_code_to_string};
use crate::arm_smmu::v3::utils::StreamIdSet;

/// The largest region, in pages, which is invalidated one page at a time. Anything larger (or
/// the whole address space) is invalidated by ASID. The same threshold as SMMUv2 uses.
pub const INVALIDATE_ALL_PAGE_COUNT_THRESHOLD: u64 = 256;

/// Bus Transaction Initiator (BTI) backed by an ARM SMMUv3 instance.
#[ksync::guarded]
#[fbl::ref_counted]
#[pin_data(PinnedDrop)]
#[derive(Recyclable)]
#[repr(C)]
pub struct SmmuV3Bti {
    #[pin]
    pub(crate) list_node: DoublyLinkedListNode<SmmuV3Bti>,
    /// The StreamIDs this BTI owns. Immutable, so the event queue handler can match a faulting
    /// StreamID against it without taking `lock`.
    stream_ids: StreamIdSet,

    /// Separate PMT lock class to prevent lock ordering inversions between PMT and BTI locks.
    /// Specifically, BTI needs to iterate over PMTs while holding its lock, and PMT needs to call
    /// back into BTI when unpinned/destroyed. By having a dedicated PMT lock that nests outside
    /// `lock`, we can synchronize PMT list manipulation and quarantine counting without deadlocks.
    #[mutex]
    pub(crate) pmt_lock: KMutex<SmmuRawMutex>,
    #[pin]
    #[guarded_by(pmt_lock)]
    pub(crate) active_pmt_list: DoublyLinkedList<RefPtr<SmmuV3Pmt>, DefaultObjectTag, TrackingSize>,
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

    /// A mutex. Every change of mode is made under it, and changing mode means issuing commands
    /// and waiting for the hardware, which may sleep. Nothing takes it at interrupt level: the
    /// event queue interrupt handler hands faults to `SmmuV3::drain_events_bounded`, which takes
    /// `SmmuV3::event_lock` and then this lock in thread context.
    #[mutex]
    pub(crate) lock: KMutex<SmmuRawMutex>,
    #[guarded_by(lock)]
    pub(crate) mode: BtiMode,
    /// Our stream table entries. `Some` from creation until shutdown.
    #[guarded_by(lock)]
    pub(crate) streams: Option<UniquePtr<StreamGroup>>,
    /// Our context descriptor. `Some` only for a BTI of an enforced SMMU: a passthru BTI, and an
    /// adopted one, are expressed in their stream table entries alone.
    #[guarded_by(lock)]
    pub(crate) context: Option<UniquePtr<ContextDescriptor>>,
    /// Reference to the parent `SmmuV3`. Guarded by `lock` as an `Option<RefPtr<SmmuV3>>` so
    /// `on_end_of_life` can soundly clear the parent reference under the lock. Declared after
    /// `streams` and `context` so field drop order also keeps the SMMU's stream and context
    /// descriptor tables alive until after those handles drop.
    #[guarded_by(lock)]
    pub(crate) smmu: Option<RefPtr<SmmuV3>>,
    #[guarded_by(lock)]
    pub(crate) name: [u8; ZX_MAX_NAME_LEN],
    // Set once we have said that we will not log this BTI's events any more. Only an adopted
    // BTI gets there; see `handle_event_locked`.
    #[guarded_by(lock)]
    pub(crate) events_muted: bool,
    /// Set once a hardware translation fault has been logged in the current quarantine epoch so
    /// additional translation faults already queued before `CD.R` was cleared are dropped silently;
    /// reset in `release_quarantine`.
    #[guarded_by(lock)]
    translation_fault_logged: bool,
}

// Manual implementation because `#[pin_data]` copies field attributes onto its internal
// projection struct literal, where derive helper attributes like `#[dll_node]` are rejected.
impl DoublyLinkedListContainable<Self> for SmmuV3Bti {
    #[inline]
    fn get_node(&self) -> &DoublyLinkedListNode<Self> {
        &self.list_node
    }
}

// SAFETY: All mutable fields of `SmmuV3Bti` are synchronized by `pmt_lock`, `lock`, or the
// enclosing `SmmuV3::lock` (for `list_node`).
unsafe impl Send for SmmuV3Bti {}
// SAFETY: Shared references to `SmmuV3Bti` only mutate state under `pmt_lock` or `lock`.
unsafe impl Sync for SmmuV3Bti {}

/// Deferred console logging returned by [`SmmuV3Bti::handle_event_locked`] so the caller can
/// emit console I/O after dropping `SmmuV3Bti::lock` (while still holding `SmmuV3::event_lock`).
pub(crate) enum DeferredEventLog {
    /// Nothing to log (shut down, already muted/aborted, or duplicate translation fault in the
    /// current quarantine epoch).
    None,
    /// First event on an adopted bootloader handoff stream.
    AdoptedHandoff { name: [u8; ZX_MAX_NAME_LEN] },
    /// First hardware translation fault logged in the current quarantine epoch.
    TranslationFault { name: [u8; ZX_MAX_NAME_LEN], entered_fault_mode: bool },
    /// Non-translation-fault event that aborted all streams of this BTI.
    AbortedStreams { name: [u8; ZX_MAX_NAME_LEN] },
}

struct BtiTlbInvalidator<'a> {
    bti: &'a SmmuV3Bti,
}

impl TlbInvalidator for BtiTlbInvalidator<'_> {
    #[inline]
    fn invalidate(&mut self, base: u64, size: u64) {
        self.bti.tlb_inval_thunk(base, size);
    }
}

/// Iterator over the range-form `CMD_TLBI_NH_VA` commands which invalidate `page_count` pages
/// starting at `base` (requires `SMMU_IDR3.RIL`).
///
/// One command covers `(NUM + 1) << SCALE` pages with `NUM + 1` at most 32, so the remaining
/// page count is consumed from its least significant set bits upward, five bits at a time.
struct RangeInvalCmds {
    asid: u16,
    va: u64,
    pages_left: u64,
}

impl RangeInvalCmds {
    fn new(asid: u16, base: u64, page_count: u64) -> Self {
        Self { asid, va: base, pages_left: page_count }
    }
}

impl Iterator for RangeInvalCmds {
    type Item = Cmd;

    fn next(&mut self) -> Option<Cmd> {
        if self.pages_left == 0 {
            return None;
        }
        // `SCALE` is a 5-bit field (`0..=31`) when `SMMU_IDR5.DS == 0` (IHI 0070H.a §4.4.1.1).
        let scale = self.pages_left.trailing_zeros().min(31);
        let rem = (self.pages_left >> scale) & 0x1f;
        let chunks = if rem == 0 { 32 } else { rem };
        let pages = chunks << scale;
        // `NUM == 0, SCALE == 0` with no level hint is a reserved encoding of the range form
        // (section 4.4.1.1), so a lone page is named by the ordinary form.
        let cmd = if pages == 1 {
            Cmd::tlbi_nh_va(self.asid, self.va, false)
        } else {
            Cmd::tlbi_nh_va_range(self.asid, self.va, scale, (chunks - 1) as u32, false)
        };
        self.va += pages * PAGE_SIZE;
        self.pages_left -= pages;
        Some(cmd)
    }
}

struct NoOpTlbInvalidator;

impl TlbInvalidator for NoOpTlbInvalidator {
    #[inline]
    fn invalidate(&mut self, _base: u64, _size: u64) {}
}

#[pinned_drop]
impl PinnedDrop for SmmuV3Bti {
    fn drop(self: Pin<&mut Self>) {
        // By the time we destruct, we should have been shut down already and all of
        // our resources explicitly released.
        //
        // No locks are taken here. This may run wherever the last
        // reference happens to be dropped, and a destructor has exclusive access to its object,
        // so the guarded fields are read directly.
        //
        // SAFETY: We are in `PinnedDrop::drop`, so nothing else can reference `self`. None of the
        // fields are moved; the lists are only inspected and cleared in place.
        let this = unsafe { self.get_unchecked_mut() };
        debug_assert!(this.smmu.get_inner_mut().is_none());
        debug_assert!(this.context.get_inner_mut().is_none());
        debug_assert!(this.streams.get_inner_mut().is_none());
        debug_assert!(this.active_pmt_list.get_inner_mut().is_empty());
        debug_assert!(this.aspace.get_inner_mut().is_none());
        // SAFETY: `this` came from the pinned `self`, so the list has not moved and will not.
        unsafe { Pin::new_unchecked(this.active_pmt_list.get_inner_mut()) }.clear();
    }
}

impl SmmuV3Bti {
    /// Returns the bus transaction ID for this BTI: its StreamIDs, as `(mask << 32) | id`.
    #[inline]
    pub fn bti_id(&self) -> u64 {
        self.stream_ids.value()
    }

    /// Returns the StreamIDs this BTI owns.
    #[inline]
    pub fn stream_ids(&self) -> StreamIdSet {
        self.stream_ids
    }

    /// Returns `true` if this BTI is currently linked in `smmu.bti_list`.
    #[inline]
    pub fn in_container(&self) -> bool {
        self.list_node.in_container()
    }

    /// Returns a displayable form of a BTI `name` buffer (up to its first NUL byte).
    ///
    /// BTI names are arbitrary user-controlled bytes, so they are formatted via [`EscapedName`].
    pub(crate) fn name_display(name: &[u8; ZX_MAX_NAME_LEN]) -> EscapedName<'_> {
        EscapedName::new(name)
    }

    /// Creates a `DeviceAspace` for a translation-mode BTI.
    pub(crate) fn create_aspace() -> Result<kalloc::Box<DeviceAspace>, Status> {
        // Allocations start at the second L3 page (index == 1 at L2) in the page
        // tables. This is 2MB when page size is 4KB.
        //
        // All of our mappings are going to be done using the page tables specified by
        // TTB0, we are not going to be using TTB1. By default, given the way that
        // we configure the hardware, this means that TTB0 will control the mappings
        // in the device address space on the range from `[0, DEFAULT_TTBR0_ADDR_SPACE_SZ)`.
        //
        // The actual range controlled by the `DeviceAspace` instance, however, will be
        // `[2MB, DEFAULT_TTBR0_ADDR_SPACE_SZ)` ==
        // `[LOWER_ASPACE_BOUND, DEFAULT_TTBR0_ADDR_SPACE_SZ)`.
        //
        // To construct the `DeviceAspace` object, we need to pass the base address and
        // the size of the region to manage. The base address is `LOWER_ASPACE_BOUND`,
        // but the size of the managed space ends up being
        // `DEFAULT_TTBR0_ADDR_SPACE_SZ - LOWER_ASPACE_BOUND`. Statically assert that
        // this is computable before passing the value on to `DeviceAspace::create`.
        const _: () =
            assert!(PAGE_SIZE == 4096, "SMMU Device Address Space manager assumes 4k pages");
        const LOWER_ASPACE_BOUND: u64 = PAGE_SIZE * 512;
        const _: () = assert!(LOWER_ASPACE_BOUND < DEFAULT_TTBR0_ADDR_SPACE_SZ);
        const DEV_ASPACE_SIZE: u64 = DEFAULT_TTBR0_ADDR_SPACE_SZ - LOWER_ASPACE_BOUND;

        DeviceAspace::create(LOWER_ASPACE_BOUND, DEV_ASPACE_SIZE, DEFAULT_MAX_PAGE_CACHE_ENTRIES)
    }

    /// Creates and initializes a new `SmmuV3Bti` instance, taking control of `streams` and
    /// (optional) `context`.
    ///
    /// On success, the context descriptor slot is marked as unavailable in the owning `SmmuV3`'s
    /// bookkeeping.
    ///
    /// Note: Fallible allocations (`Self::create_aspace()` and `pin_make_ref_counted!`) are
    /// performed upfront, before clearing the `available_ctxs` bit or writing any stream table
    /// entry. If one fails, `streams` and `context` are dropped still in their resting state and
    /// the bookkeeping is untouched.
    pub(crate) fn create(
        smmu: &SmmuV3,
        smmu_guard: &mut Pin<&mut SmmuV3LockGuard<'_>>,
        mut streams: UniquePtr<StreamGroup>,
        mut context: Option<UniquePtr<ContextDescriptor>>,
        initial_mode: BtiMode,
    ) -> Result<RefPtr<Self>, Status> {
        let stream_ids = streams.stream_ids();

        // A BTI translates exactly when it has a context descriptor.
        debug_assert_eq!(initial_mode == BtiMode::Translation, context.is_some());

        // If we are supposed to be operating in translation mode, we need to allocate
        // and initialize a device address space in order to implement the bookkeeping
        // we need for mapping memory.
        //
        // The address space is made before `lock` is taken so fallible allocations run before
        // any BTI lock is acquired. Because we are in the
        // process of constructing this BTI instance, no other thread can know about it yet; the
        // first time one could is when our SMMU adds us to its list of BTIs, which is where the
        // event worker looks for the owner of a faulting stream.
        let maybe_aspace = if initial_mode == BtiMode::Translation {
            match Self::create_aspace() {
                Ok(a) => Some(a),
                Err(status) => {
                    dprintf!(
                        INFO,
                        "ERROR - failed to construct aspace for BTI ({})\n",
                        status.into_raw()
                    );
                    return Err(status);
                }
            }
        } else {
            None
        };

        let bti = match pin_make_ref_counted!(SmmuV3Bti {
            list_node: DoublyLinkedListNode::new(),
            stream_ids,
            pmt_lock <- KMutex::init(),
            active_pmt_list <- KCell::pin_init(DoublyLinkedList::new()),
            quarantined_pmt_count: KCell::new(0),
            quarantined_page_count: KCell::new(0),
            orphaned: KCell::new(false),
            zero_handles: KCell::new(false),
            aspace: KCell::new(None),
            lock <- KMutex::init(),
            mode: KCell::new(BtiMode::Shutdown),
            streams: KCell::new(None),
            context: KCell::new(None),
            smmu: KCell::new(Some(RefPtr::from_ref(smmu))),
            name: KCell::new([0u8; ZX_MAX_NAME_LEN]),
            events_muted: KCell::new(false),
            translation_fault_logged: KCell::new(false),
        }) {
            Ok(bti) => bti,
            Err(_) => {
                if let Some(mut aspace) = maybe_aspace {
                    aspace.free_translation_tables(&mut NoOpTlbInvalidator);
                }
                return Err(Status::NO_MEMORY);
            }
        };

        {
            ksync::lock!(let mut pmt_guard = bti.lock_pmt_lock());
            ksync::lock!(let mut guard = bti.lock_lock());

            if let Some(mut ctx) = context.take() {
                let ndx = ctx.ctx_ndx();
                debug_assert!(smmu_guard.available_ctxs().test_bit(ndx));
                smmu_guard.as_mut().available_ctxs_mut().clear_bit(ndx);
                if let Some(aspace) = maybe_aspace {
                    ctx.attach_aspace(&aspace);
                    *pmt_guard.as_mut().aspace_mut() = Some(aspace);
                }
                *guard.as_mut().context_mut() = Some(ctx);
            }

            if initial_mode == BtiMode::Adopted {
                // Handoff streams bypass from the moment the SMMU is enabled, and stay that way
                // for good: an adopted BTI never changes mode. The SMMU is still disabled here,
                // so the stream table is not yet reachable and no invalidation is needed.
                streams.enable_bypass();
                *guard.as_mut().streams_mut() = Some(streams);
                *guard.as_mut().mode_mut() = BtiMode::Adopted;
            } else {
                *guard.as_mut().streams_mut() = Some(streams);
                // Temporarily set mode to Invalid so `set_mode_locked` can transition to
                // `initial_mode` (since `Shutdown` is not allowed to transition out).
                *guard.as_mut().mode_mut() = BtiMode::Invalid;

                // In theory, setting the initial mode can never fail. All of the resources
                // which might be needed have already been allocated, we just need to write
                // them. No PTE pages ever have to be allocated at this point in time as we
                // will (initially) have no pinned memory.
                let res = bti.set_mode_locked(&mut guard, initial_mode);
                debug_assert!(res.is_ok());
            }
        }

        Ok(bti)
    }

    /// Brings this BTI's context descriptor into line with what its SMMU's hardware turned out
    /// to be, for a BTI created before the hardware could be looked at. The caller holds
    /// `SmmuV3::lock`, and the hardware is disabled. See `SmmuV3::probe_first`.
    ///
    /// Its stream group is told how many StreamID bits there turned out to be, so that it
    /// names no StreamID beyond them in a command.
    pub(crate) fn finalize_for_hw(&self, asid16: bool, ips: u32, sid_bits: u32) {
        ksync::lock!(let mut guard = self.lock_lock());
        if let Some(ctx) = guard.as_mut().context_mut().as_mut() {
            ctx.set_hw_caps(asid16, ips);
        }
        if let Some(streams) = guard.as_mut().streams_mut().as_mut() {
            streams.set_sid_bits(sid_bits);
        }
    }

    /// Maps a pinned VMO into this BTI and returns the resulting `SmmuV3Pmt`.
    pub fn map(
        &self,
        pinned_vmo: SmmuPinnedVmo,
        perms: u32,
        req_contig: RequireContiguousMapping,
    ) -> Result<RefPtr<SmmuV3Pmt>, Status> {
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
        // After that, map and allocate an `SmmuV3Pmt` object under `pmt_lock` with `lock`
        // dropped.
        //
        // After this, however, we need to re-enter our lock and re-validate our mode.
        // It is possible that while `lock` was dropped, we
        // took a fault and entered the fault state. In a situation like
        // this, we need to deny the map request as we are required to do when a BTI
        // is faulted.
        let observed_mode = {
            ksync::lock!(let guard = self.lock_lock());
            let mode = *guard.mode();
            if mode != BtiMode::Bypass && mode != BtiMode::Translation {
                return Err(Status::BAD_STATE);
            }

            // A mapping with neither read nor write permission is built to deny every
            // unprivileged data access, and permits privileged reads: the translation table
            // format has no encoding which denies those. That is only sound while the SMMU
            // forces our streams to unprivileged. Where it cannot, a device which presents its
            // transactions as privileged could read such a mapping, so refuse to make one.
            if mode == BtiMode::Translation
                && (perms & (IOMMU_FLAG_PERM_READ | IOMMU_FLAG_PERM_WRITE)) == 0
                && !guard.smmu().as_ref().is_some_and(|smmu| smmu.forces_unprivileged())
            {
                return Err(Status::NOT_SUPPORTED);
            }

            mode
        };

        // In Bypass mode there are no stage-1 page tables to coalesce discontiguous pages, so a
        // contiguous mapping request requires the underlying pinned VMO range to be physically
        // contiguous. In Translation mode the IOVA allocation itself is always contiguous.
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
                SmmuV3Pmt::create(self, &mut pmt_guard, pinned_vmo, observed_mode, mapped_location)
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
                // has been dropped, as TLB invalidation takes it). `SmmuV3Pmt::drop` takes no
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

    /// Unmaps a previously mapped `MappingAllocation` under `pmt_lock`.
    pub(crate) fn release_mapping_locked(
        &self,
        pmt_guard: &mut Pin<&mut SmmuV3BtiPmtLockGuard<'_>>,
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
        // device's address space. (`CommandQueue::publish` also has a `dsb sy` of its own before
        // the hardware is told of the commands, so this path does not depend on that one alone.)
        //
        // We should always have a context descriptor whenever we are being asked to
        // invalidate our TLBs by our `DeviceAspace`.
        ksync::lock!(let guard = self.lock_lock());
        let asid = guard
            .context()
            .as_ref()
            .expect("context must be present during TLB invalidation")
            .asid();
        let smmu = guard.smmu().as_ref().expect("active BTI must have SMMU");

        // No size means flush everything. When range invalidation (`SMMU_IDR3.RIL`) is supported,
        // any non-zero region decomposes into a handful of range commands without evicting other
        // mappings' TLB entries; without `RIL`, fall back to ASID-wide invalidation above
        // `INVALIDATE_ALL_PAGE_COUNT_THRESHOLD` pages. Non-leaf entries are invalidated too
        // (`Leaf == 0`): an unmap may have removed whole tables.
        let page_count = size.div_ceil(PAGE_SIZE);
        if size == 0 {
            smmu.issue_cmds([Cmd::tlbi_nh_asid(asid)], true);
        } else if smmu.range_inval() {
            smmu.issue_cmds(RangeInvalCmds::new(asid, base, page_count), true);
        } else if page_count > INVALIDATE_ALL_PAGE_COUNT_THRESHOLD {
            smmu.issue_cmds([Cmd::tlbi_nh_asid(asid)], true);
        } else {
            smmu.issue_cmds(
                (0..page_count).map(|i| Cmd::tlbi_nh_va(asid, base + i * PAGE_SIZE, false)),
                true,
            );
        }
    }

    /// Releases all quarantined PMTs on this BTI and restores operational mode if faulted.
    pub fn release_quarantine(&self) {
        // Snapshot whether this BTI is already in `BtiMode::Fault` before draining the event
        // queue. If the BTI is not already faulted on entry, return early so `release_quarantine`
        // cannot drain an unreported fault into `BtiMode::Fault` and immediately forgive it
        // (matching SMMUv2's idempotency rule). When already faulted, drain to empty in thread
        // context under `SmmuV3::event_lock` before restoring operational mode so no stale event
        // record from before the release can re-fault the BTI afterwards.
        let smmu_if_faulted = {
            ksync::lock!(let guard = self.lock_lock());
            if *guard.mode() == BtiMode::Fault { guard.smmu().clone() } else { None }
        };
        let Some(smmu) = smmu_if_faulted else {
            return;
        };
        // Hold `SmmuV3::event_lock` continuously across both the event drain and the
        // `pmt_lock -> bti.lock` reset + `set_mode_locked` transition so no concurrent
        // `event_worker` dispatch can race in between and re-enter fault mode or log a stale
        // event after `translation_fault_logged` is cleared.
        smmu.process_events_and_then(|| {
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
            // Bypass or Translation, there is nothing to do.
            if mode == BtiMode::Fault {
                // Reset our "quarantine" bookkeeping.
                *pmt_guard.as_mut().quarantined_pmt_count_mut() = 0;
                *pmt_guard.as_mut().quarantined_page_count_mut() = 0;
                *guard.as_mut().translation_fault_logged_mut() = false;

                let res = self.set_mode_locked(&mut guard, target_mode);
                debug_assert!(res.is_ok());
            }
        });

        // Unlike SMMUv2, there is no fault interrupt to re-enable: leaving fault mode restored
        // event recording for our context descriptor.
        drop(smmu);
    }

    /// Handles the owning `BusTransactionInitiatorDispatcher` reaching zero handles.
    pub fn on_dispatcher_zero_handles(&self) {
        // Start by checking to see if we still have any PMTs, either active or
        // quarantined. If we do, we cannot actually fully shut down yet. Instead,
        // we have become "orphaned".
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
        self.finish_end_of_life(true);
    }

    /// Conducts final cleanup during controller teardown without draining or scheduling
    /// `event_worker` (which `teardown` has already stopped).
    pub(crate) fn on_end_of_life_in_teardown(&self) {
        self.finish_end_of_life(false);
    }

    fn finish_end_of_life(&self, drain_events: bool) {
        // We should never be calling `finish_end_of_life` twice.
        let smmu = {
            ksync::lock!(let guard = self.lock_lock());
            guard.smmu().as_ref().expect("on_end_of_life called twice").clone()
        };
        if drain_events {
            smmu.shutdown_bti(self);
        } else {
            smmu.shutdown_bti_without_drain(self);
        }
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
            self.bti_id(),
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
            // should never have created an `SmmuV3` instance, and therefore should not
            // have been able to create any `SmmuV3Bti` instances either (we should have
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
            // initiator HW sees depends on this BTI's context descriptor's configuration.
            // The context descriptor goes before the SMMU reference does as a BTI is shut down.
            ArmSmmuMode::Enforced => guard.context().as_ref().map_or(0, |ctx| ctx.aspace_size()),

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

    /// Shuts down this BTI's hardware resources and returns its context descriptor slot to the
    /// SMMU.
    pub(crate) fn shutdown(&self, smmu_guard: &mut Pin<&mut SmmuV3LockGuard<'_>>) {
        let local_streams: Option<UniquePtr<StreamGroup>>;
        let local_ctx: Option<UniquePtr<ContextDescriptor>>;

        {
            ksync::lock!(let mut pmt_guard = self.lock_pmt_lock());
            {
                ksync::lock!(let mut guard = self.lock_lock());
                debug_assert_ne!(*guard.mode(), BtiMode::Shutdown);
                let enforced = guard
                    .smmu()
                    .as_ref()
                    .is_some_and(|smmu| smmu.op_mode() == ArmSmmuMode::Enforced);

                // Lock down all of the hardware, and place ourselves in the shutdown
                // state first. This should never fail as we should never be shutting down
                // any adopted configuration.
                let mode_res = self.set_mode_locked(&mut guard, BtiMode::Shutdown);
                assert!(mode_res.is_ok());

                // Mark our context descriptor slot in the SMMU bookkeeping as being available
                // for allocation once again. `set_mode_locked` did not return until the
                // hardware had dropped every reference to it, and every TLB entry tagged with
                // its ASID, so the slot and the ASID can be reused at once.
                if let Some(ref ctx) = *guard.context() {
                    // Concurrent event dispatch is serialized by this BTI's own `lock`, and
                    // `handle_fault_locked` ignores faults once the mode is `BtiMode::Shutdown`.
                    debug_assert!(!smmu_guard.available_ctxs().test_bit(ctx.ctx_ndx()));
                    smmu_guard.as_mut().available_ctxs_mut().set_bit(ctx.ctx_ndx());
                }

                // If we are shutting down, we should not have any active PMTs left. Nor any
                // quarantined ones, except in Enforced mode: there a quarantined PMT's mapping
                // is already gone, it does not keep us alive, and the last handle can be closed
                // with the quarantine never released.
                debug_assert!(pmt_guard.active_pmt_list().is_empty());
                debug_assert!(*pmt_guard.quarantined_pmt_count() == 0 || enforced);
                debug_assert_eq!(
                    *pmt_guard.quarantined_pmt_count() == 0,
                    *pmt_guard.quarantined_page_count() == 0
                );

                // Move our resources outside of our lock's scope so that they
                // return to the heap after the lock has been dropped, as in SMMUv2.
                local_streams = guard.as_mut().streams_mut().take();
                local_ctx = guard.as_mut().context_mut().take();
            }

            // If we have a device address space, clear mappings it may still have.
            //
            // Note: We do not need to actually perform any TLB invalidating during this
            // process. When we shut down all of our hardware (above) we made our context
            // descriptor unreachable, and then invalidated all of our TLB entries using its
            // ASID. The TLB cache cannot have any valid entries in it referring to any part of
            // our PTEs, and there is no way for hardware to establish any new TLB entries.
            if let Some(mut aspace) = pmt_guard.as_mut().aspace_mut().take() {
                debug_assert!(local_ctx.is_some());
                aspace.free_translation_tables(&mut NoOpTlbInvalidator);
            }
        }

        // Now go ahead and destroy the resource bookkeeping.
        drop(local_streams);
        drop(local_ctx);
    }

    /// Returns `true` if this BTI owns a StreamID which is also in `stream_ids`.
    #[inline]
    pub(crate) fn intersects(&self, stream_ids: StreamIdSet) -> bool {
        self.stream_ids.intersects(stream_ids)
    }

    /// Sets the operating mode of this BTI and its owned hardware blocks.
    ///
    /// Every hardware-visible change made here is a single 64-bit store to a stream table entry
    /// or to the context descriptor, followed by the invalidation of the hardware's cached copy
    /// and a `CMD_SYNC`. This does not return until the hardware has adopted the new mode.
    pub(crate) fn set_mode_locked(
        &self,
        guard: &mut Pin<&mut SmmuV3BtiLockGuard<'_>>,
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

        let smmu = guard.smmu().as_ref().expect("active BTI must have SMMU").clone();

        // What the hardware should hold depends on whether we have a context descriptor, which
        // is to say on whether our SMMU is operating in Enforced or in Passthru mode.
        let asid = guard.context().as_ref().map(|ctx| ctx.asid());
        match (asid, target_mode) {
            // Enforced: translate through our context descriptor. It is made valid (or, if we
            // are leaving fault mode, made to record faults again) before any stream table
            // entry is pointed at it.
            (Some(_), BtiMode::Translation) => {
                let cd_paddr = {
                    let ctx = guard.as_mut().context_mut().as_mut().expect("checked above");
                    ctx.set_mode(BtiMode::Translation);
                    ctx.cd_paddr()
                };
                let streams = guard.as_mut().streams_mut().as_mut().expect("BTI has streams");
                streams.enable_for_context(cd_paddr);
                smmu.issue_cmds(streams.cfgi_cmds(), true);
            }

            // Enforced: access control is per address, in our address space, so there is
            // nothing to do to protect ourselves against rogue hardware; translation is left as
            // it is, as in SMMUv2. We do stop recording its faults, which is the SMMUv3 form of
            // SMMUv2 masking its context fault interrupt.
            (Some(_), BtiMode::Fault) => {
                guard
                    .as_mut()
                    .context_mut()
                    .as_mut()
                    .expect("checked above")
                    .set_mode(BtiMode::Fault);
                let streams = guard.streams().as_ref().expect("BTI has streams");
                smmu.issue_cmds(streams.cfgi_cmds(), true);
            }

            // Enforced: disable access at all levels, in three steps which must not be merged.
            //
            // 1) The stream table entries go back to rest, and the hardware forgets them. Until
            //    that invalidation has completed, a transaction may still be translated through
            //    our context descriptor, and may still add entries to the TLB under our ASID.
            // 2) Only then are the TLB entries tagged with our ASID invalidated: nothing can
            //    add to them any more. Doing this in the same batch as step 1 would leave a
            //    window between the TLB invalidation and the completion of the configuration
            //    invalidation.
            // 3) Only then is the context descriptor itself, which nothing can reach any more,
            //    made invalid.
            (Some(asid), BtiMode::Shutdown) => {
                let streams = guard.as_mut().streams_mut().as_mut().expect("BTI has streams");
                streams.disable();
                smmu.issue_cmds(streams.cfgi_cmds(), true);
                smmu.issue_cmds([Cmd::tlbi_nh_asid(asid)], true);
                guard
                    .as_mut()
                    .context_mut()
                    .as_mut()
                    .expect("checked above")
                    .set_mode(BtiMode::Shutdown);
            }

            // Passthru: everything is expressed in our stream table entries.
            (None, BtiMode::Bypass) => {
                let streams = guard.as_mut().streams_mut().as_mut().expect("BTI has streams");
                streams.enable_bypass();
                smmu.issue_cmds(streams.cfgi_cmds(), true);
            }
            (None, BtiMode::Fault | BtiMode::Shutdown) => {
                let streams = guard.as_mut().streams_mut().as_mut().expect("BTI has streams");
                streams.disable();
                smmu.issue_cmds(streams.cfgi_cmds(), true);
            }

            (_, mode) => {
                debug_assert!(false, "BTI cannot enter mode {:?}", mode);
                return Err(Status::BAD_STATE);
            }
        }

        // Record our new mode once validation and hardware transitions have succeeded.
        *guard.as_mut().mode_mut() = target_mode;
        Ok(())
    }

    /// Handles an event recorded in the event queue for one of this BTI's streams, under `guard`.
    /// Called in thread context by the event worker or by synchronous drains (`release_quarantine`,
    /// `shutdown_bti`): it issues commands.
    ///
    /// # Translation faults
    ///
    /// The device accessed an address it has no mapping for, or not that kind of access to. The
    /// BTI enters fault mode (`handle_fault_locked`), which on an enforced SMMU stops further
    /// faults being recorded (`CD.R = 0`) and leaves the BTI's mappings working, as in SMMUv2.
    /// Per-epoch deduplication (`translation_fault_logged`) ensures only the first hardware
    /// translation fault in each quarantine epoch is logged — including when the BTI was already
    /// in `BtiMode::Fault` (for example from a leaked-PMT quarantine) before the queued fault was
    /// dispatched — while additional translation faults already queued before `CD.R = 0` took
    /// effect are dropped silently until `zx_bti_release_quarantine`.
    ///
    /// # Everything else: the streams are aborted
    ///
    /// Any other event is one which fault mode does not silence, so a device could repeat it
    /// without limit, and each repeat costs an interrupt and a pass of the event worker. The
    /// first one aborts every stream of the BTI: all of its DMA is terminated, silently, until
    /// `zx_bti_release_quarantine`.
    ///
    /// One is enough, with no counting and no time window, because none of these can come from a
    /// device which is behaving:
    ///
    /// - `F_TRANSL_FORBIDDEN` and `F_BAD_ATS_TREQ` are ATS transactions. This driver never
    ///   enables ATS for a stream (`STE.EATS == 0`), so a correct endpoint never sends one.
    /// - `C_BAD_SUBSTREAMID` is a transaction with a SubstreamID (a PCIe PASID). This driver
    ///   never configures substreams (`STE.S1CDMax == 0`), so a correct endpoint never sends one.
    /// - The rest (`C_BAD_STE`, `C_BAD_CD`, a fetch or walk abort, a TLB or configuration
    ///   conflict) mean that the configuration this driver wrote is wrong or that the hardware
    ///   cannot read it. Abort is the safe state for those too.
    ///
    /// On an enforced SMMU this takes away mappings which were working, which plain fault mode
    /// does not. That penalizes a driver which is otherwise partly working, and is meant to: the
    /// driver, or the device it is responsible for, did something it must never do, and the
    /// consequence has to be large enough to be noticed and fixed.
    ///
    /// A driver may call `zx_bti_release_quarantine` and carry on without being restarted. It is
    /// better for it to give up and be restarted: whatever led its device to do this has
    /// probably not gone away.
    ///
    /// # Handoff streams are not aborted
    ///
    /// An adopted BTI holds streams a bootloader left doing DMA. They are never aborted, whatever
    /// they do: the first event is logged with a complaint that it is the last we will say about
    /// it, and after that the BTI's events are dropped without a word. The policy differs
    /// because:
    ///
    /// - The system may already be using such a device to report or dump its state on the way to
    ///   a reboot (a display, a debug channel). That must not be cut off.
    /// - Aborting them would make bringing up new hardware harder, for want of a reason good
    ///   enough to justify it: the bootloader's configuration is the one thing a new board can
    ///   be counted on to have working.
    ///
    /// The event queue interrupt handler bounds its own work whatever a device does, so what a
    /// flooding handoff stream costs is thread time in the event worker.
    pub(crate) fn handle_event_locked(
        &self,
        guard: &mut Pin<&mut SmmuV3BtiLockGuard<'_>>,
        record: &EventRecord,
    ) -> DeferredEventLog {
        // There is nothing to do for a BTI which has been shut down since the event.
        let mode = *guard.mode();
        if mode == BtiMode::Shutdown || guard.smmu().is_none() {
            return DeferredEventLog::None;
        }

        if mode == BtiMode::Adopted {
            if !*guard.events_muted() {
                *guard.as_mut().events_muted_mut() = true;
                return DeferredEventLog::AdoptedHandoff { name: *guard.name() };
            }
            return DeferredEventLog::None;
        }

        // Our streams may be aborted already, by an earlier event or because this is a passthru
        // BTI in fault mode. Then this record was in the queue before that took effect, and
        // there is nothing more to do or to say.
        if guard.streams().as_ref().is_none_or(|streams| streams.config() == SteConfig::Abort) {
            return DeferredEventLog::None;
        }

        if record.is_translation_fault() {
            if *guard.translation_fault_logged() {
                return DeferredEventLog::None;
            }
            // Quiesce (`CD.R = 0`) before console I/O so a flooding device stops writing new
            // event-queue records before we print (matching SMMUv2's quiesce-before-log ordering).
            let entered_fault_mode = if mode != BtiMode::Fault {
                self.handle_fault_locked(guard);
                true
            } else {
                false
            };
            *guard.as_mut().translation_fault_logged_mut() = true;
            return DeferredEventLog::TranslationFault { name: *guard.name(), entered_fault_mode };
        }

        let name = *guard.name();
        // TODO(https://fxbug.dev/563107403): Consider attributing the event to the driver process
        // and terminating it. Cutting off the device's access to memory through its BTI is enough
        // for now.
        self.abort_streams_locked(guard);
        DeferredEventLog::AbortedStreams { name }
    }

    /// Emits console output for a hardware transition performed by [`Self::handle_event_locked`].
    /// Called by [`SmmuV3::dispatch_event`] after dropping `SmmuV3Bti::lock` (while still holding
    /// `SmmuV3::event_lock`).
    pub(crate) fn log_deferred_event(
        &self,
        smmu: &SmmuV3,
        record: &EventRecord,
        deferred: DeferredEventLog,
    ) {
        match deferred {
            DeferredEventLog::None => {}
            DeferredEventLog::AdoptedHandoff { name } => {
                let mut sid_buf = [0u8; 128];
                let sid_str = self.render_sid_list(&mut sid_buf);
                smmu.print_event(record, Some(Self::name_display(&name)));
                dprintf!(
                    INFO,
                    "{}: WARNING - handoff StreamID(s) [{}] caused {} ({:#04x}). Handoff streams \
                     are never aborted. This is the last event which will be logged for them.\n",
                    smmu.name(),
                    sid_str,
                    event_code_to_string(record.code()),
                    record.code()
                );
            }
            DeferredEventLog::TranslationFault { name, entered_fault_mode } => {
                #[cfg(not(is_kernel))]
                crate::arm_smmu::common::host_env::record_v3_translation_fault_log();
                smmu.print_event(record, Some(Self::name_display(&name)));
                if entered_fault_mode {
                    let mut sid_buf = [0u8; 128];
                    let sid_str = self.render_sid_list(&mut sid_buf);
                    dprintf!(
                        INFO,
                        "{}: BTI controlling StreamID(s) [{}] has entered fault mode.\n",
                        smmu.name(),
                        sid_str
                    );
                }
            }
            DeferredEventLog::AbortedStreams { name } => {
                let mut sid_buf = [0u8; 128];
                let sid_str = self.render_sid_list(&mut sid_buf);
                smmu.print_event(record, Some(Self::name_display(&name)));

                struct OopsReportWriter<'a> {
                    buf: &'a mut [u8],
                    len: usize,
                }
                impl core::fmt::Write for OopsReportWriter<'_> {
                    fn write_str(&mut self, s: &str) -> core::fmt::Result {
                        let avail = self.buf.len() - self.len;
                        let mut to_copy = s.len().min(avail);
                        while !s.is_char_boundary(to_copy) {
                            to_copy -= 1;
                        }
                        self.buf[self.len..self.len + to_copy]
                            .copy_from_slice(&s.as_bytes()[..to_copy]);
                        self.len += to_copy;
                        Ok(())
                    }
                }

                let mut report_buf = [0u8; 512];
                let mut writer = OopsReportWriter { buf: &mut report_buf, len: 0 };
                let _ = core::fmt::Write::write_fmt(
                    &mut writer,
                    format_args!(
                        "{}{}: BTI \"{}\" controlling StreamID(s) [{}] caused {} ({:#04x}), which \
                         no correctly operating device or driver can. ALL DMA THROUGH THIS BTI IS \
                         NOW ABORTED, including through its existing pins, until \
                         zx_bti_release_quarantine. The driver should stop its device and be \
                         restarted.\n",
                        DRIVER_OOPS_BANNER,
                        smmu.name(),
                        Self::name_display(&name),
                        sid_str,
                        event_code_to_string(record.code()),
                        record.code()
                    ),
                );
                let report_len = writer.len;
                // SAFETY: `OopsReportWriter::write_str` only ever appends whole UTF-8 characters
                // to `report_buf[..report_len]`.
                let report = unsafe { core::str::from_utf8_unchecked(&report_buf[..report_len]) };
                SmmuEnv::print_driver_oops_report(report);
            }
        }
    }

    // Enters fault mode and aborts every stream of this BTI. See `handle_event_locked`.
    fn abort_streams_locked(&self, guard: &mut Pin<&mut SmmuV3BtiLockGuard<'_>>) {
        // On a passthru SMMU, fault mode is exactly this.
        let res = self.set_mode_locked(guard, BtiMode::Fault);
        debug_assert!(res.is_ok());

        // On an enforced SMMU, fault mode leaves the stream table entries translating. Put them
        // to rest in the same steps, and for the same reasons, as shutting down does: the
        // entries first, and the TLB entries under our ASID only once the hardware has forgotten
        // the entries which could add to them. The context descriptor and the translation tables
        // stay as they are, so that leaving fault mode has only to point the entries back.
        let Some(asid) = guard.context().as_ref().map(|ctx| ctx.asid()) else {
            return;
        };
        let smmu = guard.smmu().as_ref().expect("active BTI must have SMMU").clone();
        let streams = guard.as_mut().streams_mut().as_mut().expect("BTI has streams");
        streams.disable();
        smmu.issue_cmds(streams.cfgi_cmds(), true);
        smmu.issue_cmds([Cmd::tlbi_nh_asid(asid)], true);
    }

    /// Handles a translation fault of one of this BTI's streams, under `guard`. See
    /// `handle_event_locked`.
    pub(crate) fn handle_fault_locked(&self, guard: &mut Pin<&mut SmmuV3BtiLockGuard<'_>>) {
        // TODO(https://fxbug.dev/563107403): Currently, the only thing for us to do here is to
        // enter "Fault" mode. Some day, we'd like to define a signal that we can raise on our BTI
        // object so that user-mode is aware that this has happened. See the section "BTI
        // Dispatchers should have a 'faulted' signal" in the top-level README.md for more details.
        //
        // There should be nothing for us to do if we are already shut down.
        if *guard.mode() == BtiMode::Shutdown || guard.smmu().is_none() {
            return;
        }

        let res = self.set_mode_locked(guard, BtiMode::Fault);
        debug_assert!(res.is_ok());
    }

    /// Returns the context descriptor slot index under `guard` (or `u32::MAX` if none).
    #[inline]
    pub(crate) fn ctx_ndx_locked(guard: &SmmuV3BtiLockGuard<'_>) -> u32 {
        guard.context().as_ref().map_or(u32::MAX, |ctx| ctx.ctx_ndx())
    }

    /// Returns the context descriptor slot index (or `u32::MAX` if none).
    #[inline]
    pub(crate) fn ctx_ndx(&self) -> u32 {
        ksync::lock!(let guard = self.lock_lock());
        Self::ctx_ndx_locked(&guard)
    }

    /// Renders the space-separated list of StreamIDs owned by this BTI into `buffer`,
    /// truncating the list if it does not fit.
    pub(crate) fn render_sid_list<'a>(&self, buffer: &'a mut [u8]) -> &'a str {
        let mut pos = 0usize;
        const HEX: &[u8; 16] = b"0123456789abcdef";

        for id in self.stream_ids {
            // "0x" and eight hex digits, preceded by a space for all but the first.
            let needed = if pos == 0 { 10 } else { 11 };
            if pos + needed > buffer.len() {
                break;
            }
            if pos != 0 {
                buffer[pos] = b' ';
                pos += 1;
            }
            buffer[pos] = b'0';
            buffer[pos + 1] = b'x';
            for nibble in 0..8 {
                buffer[pos + 2 + nibble] = HEX[((id >> (28 - 4 * nibble)) & 0xf) as usize];
            }
            pos += 10;
        }
        core::str::from_utf8(&buffer[..pos]).unwrap_or("")
    }

    /// Handles explicit `SmmuV3Pmt::release_pinned_memory` of a child PMT.
    ///
    /// # Safety
    ///
    /// `pmt` must be owned by `self`.
    pub(crate) unsafe fn on_pmt_unpin(&self, pmt: &SmmuV3Pmt) {
        let mut removed_pmt: Option<RefPtr<SmmuV3Pmt>> = None;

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
                assert!(pmt.in_container());
                // SAFETY: `pmt` belongs to `self`, its `state` is `SmmuPmtState::Active` under
                // `self.pmt_lock` (which holds iff it is linked in `self.active_pmt_list`), and
                // we just asserted `pmt.in_container()`.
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

        // Drop the list's `RefPtr<SmmuV3Pmt>` outside `pmt_lock` so that if it was the
        // last reference to `pmt`, we do not interact with the heap while a lock is held.
        drop(removed_pmt);

        // Now that the lock is dropped, if we took ownership of the PMO, we can let
        // it go out of scope now, releasing the pages back to the PMM as we do.
        released_vmo.reset();
    }

    /// Handles `SmmuV3Pmt::on_dispatcher_zero_handles` when a PMT's dispatcher reaches zero user
    /// handles.
    ///
    /// # Safety
    ///
    /// `pmt` must be owned by `self`.
    pub(crate) unsafe fn on_pmt_zero_handles(&self, pmt: &SmmuV3Pmt) {
        let quarantined_page_count: u64;
        let quarantined_pmt_count: u64;
        let was_orphaned: bool;
        let reached_end_of_life: bool;
        let mut removed_pmt: Option<RefPtr<SmmuV3Pmt>> = None;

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
                assert!(pmt.in_container());
                // SAFETY: `pmt` belongs to `self`, its `state` is `SmmuPmtState::Active` under
                // `self.pmt_lock` (which holds iff it is linked in `self.active_pmt_list`), and
                // we just asserted `pmt.in_container()`.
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
