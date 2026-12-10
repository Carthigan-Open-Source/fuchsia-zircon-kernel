// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crate::arch_rs::ints_disabled;
use crate::counters::define_kcounter;
use crate::crypto::global_prng;
use crate::instrumentation::asan::ASAN_PMM_FREE_MAGIC;
use crate::kernel::deadline::Deadline;
use crate::kernel::event::{AutounsignalEvent, Event};
use crate::kernel::scheduler::peek_active_mask;
use crate::kernel::thread::{AutoPreemptDisabler, THREAD_SIGNAL_SUSPEND};
use crate::kernel::types::PAddr;
use crate::ksync_kernel::TrackedMutex;
use crate::vm::arch_vm_aspace::ArchVmAspace;
use crate::vm::compression::VmCompression;
use crate::vm::evictor::Evictor;
use crate::vm::page::{VmPage, VmPageDoublyLinkedList, VmPagePtr};
use crate::vm::page_queues::PageQueues;
use crate::vm::page_state::VmPageState;
#[cfg(sanitize = "address")]
use crate::vm::physmap::paddr_to_physmap;
use crate::vm::pmm_arena::{PmmArena, PmmArenaInfo, PmmStateCount, print_page_state_counts};
use crate::vm::pmm_checker::{CheckFailAction, PmmChecker};
use boot_options::BootOptions;
use core::cell::{Cell, UnsafeCell};
use core::mem::MaybeUninit;
use core::pin::Pin;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use debug::{dprintf, ltracef};
use fbl::{DoublyLinkedList, SinglyLinkedListNode};
use ksync::{KMutex, LockToken, guarded, kcell_init};
use pin_init::{PinInit, Wrapper, pin_data, pin_init};
use pmm_node_bindings as bindings;
use zx_status::Status;
use zx_types::{zx_paddr_t, zx_status_t};

const LOCAL_TRACE: u32 = 0;

// TODO(https://fxbug.dev/549318457): Replace the C library `rand_r` with an RNG from the standard
// `rand` crate and remove this definition.
const RAND_MAX: core::ffi::c_int = 0x7fff_ffff;

define_kcounter!(PMM_ALLOC_FAILED, "vm.pmm.alloc.failed", Sum);
define_kcounter!(PMM_ALLOC_DELAYED, "vm.pmm.alloc.delayed", Sum);

/// The source of a user-visible allocation failure reported to [`PmmNode::report_alloc_failure`].
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub enum AllocFailureType {
    None,
    Pmm,
    Heap,
    Handle,
    Other,
}

/// This enum is used to specify whether a page, when freed, should have its reuse
/// (i.e. reallocation) delayed.  This feature exists to both improve the PMM checker's ability
/// to detect "bad DMAs" and to reduce the impact when they do occur.  When allocating a page,
/// reusing the most recently freed page often has performance benefits.  However, it can
/// amplify the impact of use-after-free bugs.  This feature enables part of the kernel to
/// express a preference on whether a page should be eligible for immediate reuse or not.  It's
/// a hint.
///
/// |Default| means no preference.  When specified, the page may or may not be immediately reused.
/// In some build/runtime configurations (e.g. kasan) delayed reuse is the default behavior.
///
/// |Yes| indicates that the PMM should delay the reuse of the page by placing it on the "cold" end
/// up the free list, thereby maximizing the amount of time before which it is reallocated.
pub use bindings::PmmOptDelayReuse;

// Flags for PMM allocation routines.
/// no restrictions on which arena to allocate from.
pub const ALLOC_FLAG_ANY: u32 = bindings::PMM_ALLOC_FLAG_ANY;
/// The caller is able to wait and retry this allocation and so pmm allocation functions are allowed
/// to return ZX_ERR_SHOULD_WAIT, as opposed to ZX_ERR_NO_MEMORY, to indicate that the caller should
/// wait and try again. This is intended for the PMM to tell callers who are able to wait that
/// memory is low. The caller should not infer anything about memory state if it is told to wait, as
/// the PMM may tell it to wait for any reason.
pub const ALLOC_FLAG_CAN_WAIT: u32 = bindings::PMM_ALLOC_FLAG_CAN_WAIT;

/// Tell this PmmNode that we've failed a user-visible allocation.  Calling this method will
/// (optionally) trigger an asynchronous OOM response. To improve diagnostics some information
/// about the source of the failure can be provided.
#[derive(Debug, Copy, Clone)]
pub struct AllocFailure {
    pub r#type: AllocFailureType,
    pub size: usize,
    pub free_count: u64,
}

impl Default for AllocFailure {
    fn default() -> Self {
        Self { r#type: AllocFailureType::None, size: 0, free_count: 0 }
    }
}

impl AllocFailure {
    pub fn type_to_str(failure_type: AllocFailureType) -> &'static str {
        match failure_type {
            AllocFailureType::None => "None",
            AllocFailureType::Pmm => "PMM",
            AllocFailureType::Heap => "Heap",
            AllocFailureType::Handle => "Handle",
            AllocFailureType::Other => "Other",
        }
    }

    pub fn type_str(&self) -> &'static str {
        Self::type_to_str(self.r#type)
    }
}

/// Controls the behavior of requests that have the PMM_ALLOC_FLAG_CAN_WAIT.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ShouldWaitState {
    /// The PMM_ALLOC_FLAG_CAN_WAIT should never be followed and we will always attempt to perform
    /// the allocation, or fail with ZX_ERR_NO_MEMORY. This state is permanent and cannot be left.
    Never,
    /// Allocations do not need to be delayed, but the should_wait_free_pages_level should be
    /// monitored and once tripped should be delayed.
    OnceLevelTripped,
    /// State indicates that the level got tripped, and we should delay any allocations until the
    /// level is reset.
    UntilReset,
}

/// Waiter node for loaned page freeing synchronization.
#[derive(fbl::SinglyLinkedListContainable)]
#[pin_data]
#[repr(C)]
pub struct FreeLoanedPagesHolderWaiter {
    #[sll_node]
    pub node: fbl::SinglyLinkedListNode<FreeLoanedPagesHolderWaiter>,
    #[pin]
    pub event: Event,
}

// Compile-time layout assertions against C++ Waiter
zr::static_assert!(
    core::mem::size_of::<FreeLoanedPagesHolderWaiter>()
        == core::mem::size_of::<bindings::FreeLoanedPagesHolder_Waiter>()
);
zr::static_assert!(
    core::mem::align_of::<FreeLoanedPagesHolderWaiter>()
        == core::mem::align_of::<bindings::FreeLoanedPagesHolder_Waiter>()
);

/// Object for managing freeing of loaned pages via a temporary holding object. Can be instantiated
/// on the stack and then passed into different PmmNode methods, the object itself has no publicly
/// available methods.
/// This object is not thread safe, and multiple threads must not pass the same instance of this
/// object into PmmNode methods.
/// A given FreeLoanedPagesHolder, as described in |FinishFreeLoanedPages|, may only be used for a
/// single call to |FinishFreeLoanedPages|, after which it is 'dead', and may not be passed to any
/// other PmmNode methods.
///
/// # Invariants
///
/// * `used` and `pages` are accessed only by the owning thread (`FreeLoanedPagesHolder` is `!Sync`
///   and `begin_free_loaned_*` callbacks must not access `flph` reentrantly), and are guarded by
///   `PmmNode::loaned_list_lock` once any page in `pages` has `alloc.owner` pointing to this
///   holder (except `finish_free_loaned_pages` reads `pages` before locking; concurrently,
///   `with_loaned_page` accesses only `waiters` under `loaned_list_lock`).
/// * `waiters` is guarded by `PmmNode::loaned_list_lock`.
/// * Every page in `pages` is a valid loaned `VmPage` in the `ALLOC` state with `alloc.owner`
///   pointing to this holder, and every pointer in `waiters` points to a valid
///   `FreeLoanedPagesHolderWaiter` waiting on `event`.
/// * Callers that embed a `FreeLoanedPagesHolder` inside a `!Unpin` wrapper (such as `zr::Opaque`)
///   and reborrow `&mut` to the outer wrapper while `alloc.owner` is published rely on
///   `PhantomPinned` inhibiting `noalias` on enclosing `&mut` references (see
///   `src/lib/zr/src/opaque.rs`; TODO(https://fxbug.dev/531878739): switch to
///   `core::pin::UnsafePinned` once allowed).
#[pin_data(PinnedDrop)]
#[repr(C)]
pub struct FreeLoanedPagesHolder {
    /// A given FreeLoanedPagesHolder interval is only allowed to be used once to return pages to
    /// the PMM, this tracks whether this has happened or not.
    /// Only permitting a single instance of freeing simplifies any need to reason about a single
    /// FreeLoanedPagesHolder repeatedly having pages moved into it and free'd to the PMM
    /// concurrently with attempts to wait on it.
    /// Although the lock cannot be annotated, this member is guarded by the relevant
    /// `PmmNode::loaned_list_lock`.
    used: Cell<bool>,
    /// List of pages presently owned by this object. Every page in this list is defined to be in
    /// the ALLOC state with |owner| set to this object.
    /// Although the lock cannot be annotated, this member is guarded by the relevant
    /// `PmmNode::loaned_list_lock`.
    #[pin]
    pages: UnsafeCell<VmPageDoublyLinkedList>,
    /// Maintain a list of waiters to be notified once pages have been freed. The Waiter object
    /// itself is stack allocated in the WithLoanedPage method and registered into this list.
    /// Having this be a list of Events of single waiting thread, instead of a single Event
    /// with a list of waiting threads, allows the waiters to retain a reference to the FLPH
    /// object while waiting. This ensures that once FinishFreeLoanedPages performs the signal
    /// on the waiters, the FLPH object can be safely destroyed.
    waiters: UnsafeCell<fbl::SinglyLinkedList<*mut FreeLoanedPagesHolderWaiter>>,
}

// Compile-time layout assertions against C++ FreeLoanedPagesHolder
zr::static_assert!(
    core::mem::size_of::<FreeLoanedPagesHolder>()
        == core::mem::size_of::<bindings::FreeLoanedPagesHolder>()
);
zr::static_assert!(
    core::mem::align_of::<FreeLoanedPagesHolder>()
        == core::mem::align_of::<bindings::FreeLoanedPagesHolder>()
);
zr::static_assert!(
    core::mem::offset_of!(FreeLoanedPagesHolder, used)
        == core::mem::offset_of!(bindings::FreeLoanedPagesHolder, used_)
);
zr::static_assert!(
    core::mem::offset_of!(FreeLoanedPagesHolder, pages)
        == core::mem::offset_of!(bindings::FreeLoanedPagesHolder, pages_)
);
zr::static_assert!(
    core::mem::offset_of!(FreeLoanedPagesHolder, waiters)
        == core::mem::offset_of!(bindings::FreeLoanedPagesHolder, waiters_)
);

impl FreeLoanedPagesHolder {
    /// Creates a new pinned initializer for `FreeLoanedPagesHolder`.
    ///
    /// Callers using `stack_pin_init!` must convert the resulting `Pin<&mut Self>` to
    /// `Pin<&Self>` once (e.g. `let flph = flph.as_ref();`) before the first `begin_free_loaned_*`
    /// call, and must not form `&mut FreeLoanedPagesHolder` again until `finish_free_loaned_pages`
    /// completes (see the struct `# Invariants` for embedded `!Unpin` wrappers).
    pub fn init() -> impl pin_init::PinInit<Self, core::convert::Infallible> {
        pin_init::pin_init!(&_this in Self {
            used: Cell::new(false),
            pages <- UnsafeCell::pin_init(fbl::DoublyLinkedList::new()),
            waiters: UnsafeCell::new(fbl::SinglyLinkedList::new()),
        })
    }

    /// Returns the type-erased pointer to this holder that is published in `alloc.owner` of every
    /// page in `pages`.
    fn owner_ptr(self: Pin<&Self>) -> *mut core::ffi::c_void {
        ptr::from_ref(self.get_ref()).cast_mut().cast()
    }

    /// Returns a pinned mutable reference to `pages`.
    ///
    /// # Safety
    ///
    /// The caller must have exclusive access to `self.pages` (see the struct `# Invariants`), with
    /// no other reference to `self.pages` live while the returned reference is in use.
    #[allow(clippy::mut_from_ref)]
    unsafe fn pages_pinned_mut(self: Pin<&Self>) -> Pin<&mut VmPageDoublyLinkedList> {
        // SAFETY: Per `# Safety`, the caller has exclusive access to `pages` with no conflicting
        // live reference, and `pages` is structurally pinned inside the pinned `self`.
        unsafe { Pin::new_unchecked(&mut *self.pages.get()) }
    }
}

#[pin_init::pinned_drop]
impl PinnedDrop for FreeLoanedPagesHolder {
    fn drop(self: core::pin::Pin<&mut Self>) {
        // SAFETY: `self` is being dropped with exclusive access (`Pin<&mut Self>`), so no
        // concurrent access to `pages` or `waiters` can exist.
        unsafe {
            assert!((*self.pages.get()).is_empty());
            assert!((*self.waiters.get()).is_empty());
        }
    }
}

unsafe extern "C" {
    fn rand_r(seed: *mut usize) -> core::ffi::c_int;
}

/// Poisons the KASAN shadow memory covering `page` with `value`.
///
/// # Safety
///
/// `page` must be a valid PMM arena page mapped in the physmap and backed by writable KASAN shadow
/// memory, and `value` must be a valid KASAN poison value (`>= ASAN_SMALLEST_POISONED_VALUE`).
#[cfg(sanitize = "address")]
unsafe fn asan_poison_page(page: &VmPage, value: u8) {
    // SAFETY: Caller guarantees `page` is a valid PMM arena page mapped in the physmap and backed
    // by writable KASAN shadow memory, and `value >= ASAN_SMALLEST_POISONED_VALUE`.
    unsafe {
        crate::instrumentation::asan::asan_poison_shadow(
            paddr_to_physmap(page.paddr()).0,
            page::SIZE,
            value,
        );
    }
}

/// No-op when KASAN is disabled.
///
/// # Safety
///
/// `page` must be a valid PMM arena page mapped in the physmap and `value` must be a valid KASAN
/// poison value.
#[cfg(not(sanitize = "address"))]
unsafe fn asan_poison_page(_page: &VmPage, _value: u8) {}

/// Unpoisons the KASAN shadow memory covering `page`.
///
/// # Safety
///
/// `page` must be a valid PMM arena page mapped in the physmap and backed by writable KASAN shadow
/// memory.
#[cfg(sanitize = "address")]
unsafe fn asan_unpoison_page(page: &VmPage) {
    // SAFETY: Caller guarantees `page` is a valid PMM arena page mapped in the physmap and backed
    // by writable KASAN shadow memory.
    unsafe {
        crate::instrumentation::asan::asan_unpoison_shadow(
            paddr_to_physmap(page.paddr()).0,
            page::SIZE,
        );
    }
}

/// No-op when KASAN is disabled.
///
/// # Safety
///
/// `page` must be a valid PMM arena page mapped in the physmap.
#[cfg(not(sanitize = "address"))]
unsafe fn asan_unpoison_page(_page: &VmPage) {}

// LINT.IfChange(is_phys_vmo_type)
/// Whether the given type represents physical memory that should be turned into a VMO.
fn is_phys_vmo_type(ty: memalloc::Type) -> bool {
    matches!(
        ty,
        memalloc::Type::DataZbi
            | memalloc::Type::PhysDebugdata
            | memalloc::Type::PhysLog
            | memalloc::Type::Userboot
            | memalloc::Type::Vdso
    )
}
// LINT.ThenChange(//zircon/kernel/phys/handoff/include/phys/handoff/handoff.h:IsPhysVmoType)

fn return_pages_to_free_list(
    target_list: Pin<&mut VmPageDoublyLinkedList>,
    to_free: Pin<&mut VmPageDoublyLinkedList>,
    delay_reuse: PmmOptDelayReuse,
) {
    if delay_reuse == PmmOptDelayReuse::Yes || cfg!(sanitize = "address") {
        target_list.splice(to_free);
    } else {
        target_list.cursor_front_mut().splice(to_free);
    }
}

/// Per-NUMA node collection of physical memory arenas and bookkeeping.
// `repr(C)` preserves the declaration order of the fields, which groups related fields together,
// rather than allowing the compiler to reorder them.
#[repr(C)]
#[guarded]
pub struct PmmNode {
    canary: fbl::Canary<{ fbl::magic(b"PNOD") }>,

    #[mutex]
    lock: KMutex<TrackedMutex>,

    /// Total bytes across all initialized arenas. Only mutated during single-threaded early boot
    /// (`init_arena`) and read-only thereafter.
    arena_cumulative_size: UnsafeCell<u64>,
    // This is both an atomic and guarded by lock as we would like modifications to require the
    // lock, as logic in the system relies on the free_count not changing whilst the lock is
    // held, but also be an atomic so it can be correctly read without the lock.
    #[guarded_by(lock)]
    free_count: AtomicU64,
    #[guarded_by(loaned_list_lock)]
    free_loaned_count: AtomicU64,
    #[guarded_by(loaned_list_lock)]
    loaned_count: AtomicU64,
    #[guarded_by(loaned_list_lock)]
    loan_cancelled_count: AtomicU64,

    /// Free pages where !loaned.
    #[guarded_by(lock)]
    #[pin]
    free_list: VmPageDoublyLinkedList,
    #[mutex]
    loaned_list_lock: KMutex<TrackedMutex>,
    /// Free pages where loaned && !loan_cancelled.
    #[guarded_by(loaned_list_lock)]
    #[pin]
    free_loaned_list: VmPageDoublyLinkedList,

    /// The pages comprising the memory temporarily used during phys hand-off,
    /// populated on init_from_ranges(). It is the responsibility of end_handoff() to
    /// free this list.
    #[pin]
    phys_handoff_temporary_list: UnsafeCell<VmPageDoublyLinkedList>,

    /// The pages comprising the page-aligned regions of memory that we expect to
    /// turn into VMOs to hand-off to userspace - as determined by
    /// PhysHandoff::IsPhysVmoType() - populated and marked as wired on init_from_ranges().
    ///
    /// It is expected that this memory will be unwired and turned into VMOs by the
    /// end of the phys hand-off phase, and it is the responsibility of
    /// PmmNode::end_handoff() to ensure afterward that this list is empty.
    #[guarded_by(lock)]
    #[pin]
    phys_handoff_vmo_list: VmPageDoublyLinkedList,

    /// The pages intended to be permanently reserved.
    #[guarded_by(lock)]
    #[pin]
    permanently_reserved_list: VmPageDoublyLinkedList,

    #[guarded_by(lock)]
    should_wait: ShouldWaitState,

    /// Below this number of free pages the PMM will transition into delaying allocations.
    #[guarded_by(lock)]
    should_wait_free_pages_level: u64,

    /// The event acts a gate keeper for waking up threads waiting for allocations one at time.
    /// The event gets signalled when there MAY be pages available.
    #[pin]
    may_allocate_evt: AutounsignalEvent,

    /// Indicates whether a PMM alloc call has ever failed with ZX_ERR_NO_MEMORY. Used to trigger
    /// an OOM response.  See |MemoryWatchdog::WorkerThread|.
    alloc_failed_no_mem: AtomicBool,

    /// A record of the first time an allocation failure is reported to aid in diagnostics.
    #[guarded_by(lock)]
    first_alloc_failure: AllocFailure,

    /// If mem_signal is not null, then once the available free memory falls outside of the
    /// defined lower and upper bound the signal is raised. This is a one-shot signal and is
    /// cleared after firing.
    #[guarded_by(lock)]
    mem_signal: *mut Event,
    #[guarded_by(lock)]
    mem_signal_lower_bound: u64,
    #[guarded_by(lock)]
    mem_signal_upper_bound: u64,

    #[pin]
    page_queues: UnsafeCell<PageQueues>,

    #[pin]
    evictor: UnsafeCell<Evictor>,

    #[mutex]
    compression_lock: KMutex<TrackedMutex>,
    /// The page_compression is a lazily initialized RefPtr to keep the PmmNode constructor
    /// simple, at the cost needing to hold a lock to read the RefPtr. To avoid unnecessarily
    /// contending on the main pmm lock, use a separate one.
    #[guarded_by(compression_lock)]
    page_compression: Option<fbl::RefPtr<VmCompression>>,

    /// Indicates whether pages should have a pattern filled into them when they are freed. This
    /// value can only transition from false->true, and never back to false again. Once this
    /// value is set, the fill size in checker may no longer be changed, and it becomes safe
    /// to call FillPattern even without the lock held.
    /// This is an atomic to allow for reading this outside of the lock, but modifications only
    /// happen with the lock held.
    #[guarded_by(lock, loaned_list_lock)]
    free_fill_enabled: AtomicBool,
    /// Indicates whether it is known that all pages in the free list have had a pattern filled
    /// into them. This value can only transition from false->true, and never back to false
    /// again. Once this value is set the action and armed state in checker may no longer be
    /// changed, and it becomes safe to call AssertPattern even without the lock held.
    #[guarded_by(lock, loaned_list_lock)]
    all_free_pages_filled: bool,
    #[pin]
    checker: UnsafeCell<PmmChecker>,

    /// The rng state for random waiting on allocations. This allows us to use rand_r, which
    /// requires no further thread synchronization, unlike rand().
    #[guarded_by(lock)]
    random_should_wait_seed: usize,

    // Initialized once during single-threaded early boot (`init_arena`) and read-only thereafter,
    // allowing lockless shared references after boot (`PmmArena` interior state mutated at runtime
    // is atomic).
    // Safety invariant: `used_arena_count <= Self::ARENA_COUNT`.
    used_arena_count: UnsafeCell<usize>,
    arenas: UnsafeCell<[PmmArena; PmmNode::ARENA_COUNT]>,
}

zr::static_assert!(PmmNode::ARENA_COUNT == (1 << PmmNode::ARENA_BITS));
// C++ code that packs page indices (see <vm/vm_page_list.h>) relies on this value.
zr::static_assert!(PmmNode::INDEX_ZERO_BITS == bindings::PmmNode_kIndexZeroBits);
// `page_to_index` packs a 1-based page index (`get_index(page) + 1`), so `MAX_PAGES_PER_ARENA`
// must fit without overflowing the `u32` representation when shifted into place.
zr::static_assert!(
    (((PmmNode::MAX_PAGES_PER_ARENA as u64) << PmmNode::ARENA_BITS) << PmmNode::INDEX_ZERO_BITS)
        <= u32::MAX as u64
);

// SAFETY: All mutable state in `PmmNode` is either atomic, guarded by one of its locks (enforced
// via lock tokens), or is only mutated during single-threaded early boot. This is required for the
// global `PmmNode` to be stored in a `static` (see pmm.rs).
unsafe impl Sync for PmmNode {}
// SAFETY: `PmmNode` has no thread affinity; the raw pointers it holds (e.g. `mem_signal`) refer to
// kernel objects that may be accessed from any thread.
unsafe impl Send for PmmNode {}

impl PmmNode {
    /// Arenas are allocated from the node itself to avoid any boot allocations. Walking linearly
    /// through them at run time should also be fairly efficient.
    const ARENA_COUNT: usize = 16;
    /// Bit constants to fold a vm_page_t pointer into a uint32 and back. The format from LSB
    /// to MSB is : zero-bits | arena-index | page-index |. Where arena-index is 4 bits wide and
    /// zero-bits is 3 bits wide. As page-index is 1-based so that 0 can represent "no page", this
    /// limits the number of pages per arena to 2^25 - 1.
    const ARENA_BITS: i32 = 4;
    pub const INDEX_ZERO_BITS: i32 = 3;
    const MAX_PAGES_PER_ARENA: usize = (1 << (32 - (Self::ARENA_BITS + Self::INDEX_ZERO_BITS))) - 1;
    const ARENA_MASK: u32 = (1 << Self::ARENA_BITS) - 1;

    /// Creates an in-place pinned initializer for `PmmNode`.
    ///
    /// This is used early in the boot sequence (see `pmm_node_init`), so must not do any "real
    /// work" or depend on any globals.
    pub fn init() -> impl PinInit<Self, core::convert::Infallible> {
        pin_init!(Self {
            canary: fbl::Canary::new(),
            lock <- KMutex::init(),
            arena_cumulative_size: UnsafeCell::new(0),
            free_count: AtomicU64::new(0).into(),
            free_loaned_count: AtomicU64::new(0).into(),
            loaned_count: AtomicU64::new(0).into(),
            loan_cancelled_count: AtomicU64::new(0).into(),
            free_list <- kcell_init(fbl::DoublyLinkedList::new()),
            loaned_list_lock <- KMutex::init(),
            free_loaned_list <- kcell_init(fbl::DoublyLinkedList::new()),
            phys_handoff_temporary_list <- UnsafeCell::pin_init(fbl::DoublyLinkedList::new()),
            phys_handoff_vmo_list <- kcell_init(fbl::DoublyLinkedList::new()),
            permanently_reserved_list <- kcell_init(fbl::DoublyLinkedList::new()),
            should_wait: ShouldWaitState::OnceLevelTripped.into(),
            should_wait_free_pages_level: 0.into(),
            may_allocate_evt <- AutounsignalEvent::init_signaled(),
            alloc_failed_no_mem: AtomicBool::new(false),
            first_alloc_failure: AllocFailure::default().into(),
            mem_signal: core::ptr::null_mut::<Event>().into(),
            mem_signal_lower_bound: 0.into(),
            mem_signal_upper_bound: 0.into(),
            page_queues <- UnsafeCell::pin_init(PageQueues::init()),
            evictor <- UnsafeCell::pin_init(Evictor::init()),
            compression_lock <- KMutex::init(),
            page_compression: None.into(),
            free_fill_enabled: AtomicBool::new(false).into(),
            all_free_pages_filled: false.into(),
            checker <- UnsafeCell::pin_init(PmmChecker::init()),
            random_should_wait_seed: 0.into(),
            used_arena_count: UnsafeCell::new(0),
            arenas: UnsafeCell::new([const { PmmArena::new() }; PmmNode::ARENA_COUNT]),
        })
    }

    /// Initializes the PMM node's arenas from the memory ranges handed off by physboot. This in
    /// particular initializes its arenas and wires any previously allocated special subranges or
    /// holes.
    ///
    /// # Safety
    ///
    /// Must only be called once during single-threaded early boot before the PMM is used, and
    /// `ranges` must be normalized and accurately describe the system's physical memory map.
    pub unsafe fn init_from_memory_ranges(&self, ranges: &[memalloc::Range]) -> Result<(), Status> {
        // SAFETY: The caller guarantees that `ranges` is normalized.
        let ranges = unsafe { NormalizedRangesWitness::new_unchecked(ranges.iter().copied()) };
        // SAFETY: The caller guarantees single-threaded early boot and a valid memory map.
        unsafe { self.init_from_ranges(ranges) }
    }

    /// Initializes the PMM node's arenas from the normalized memory ranges handed off by physboot.
    ///
    /// # Safety
    ///
    /// Must only be called once during single-threaded early boot before the PMM is used, and
    /// `ranges` must accurately describe the system's physical memory map.
    unsafe fn init_from_ranges(
        &self,
        ranges: impl memalloc::NormalizedRangeIterator + Clone,
    ) -> Result<(), Status> {
        // Make sure we're in early boot (ints disabled and no active Schedulers)
        assert!(peek_active_mask() == 0);
        assert!(ints_disabled());

        let mut status = Ok(());
        let mut allocation_excluded = false;
        let selections = arena::SelectionIterator::<_, { page::SIZE as u64 }>::new(
            ranges.clone(),
            arena::MAX_WASTED_BYTES,
        );
        for result in selections {
            match result {
                // SAFETY: Caller guarantees single-threaded early boot.
                Ok(selected) => unsafe {
                    if status == Err(Status::NO_MEMORY) {
                        continue;
                    }
                    let init_status = self.init_arena(selected);
                    if status.is_ok() {
                        status = init_status;
                    }
                },
                Err(error) => {
                    let range = error.range();
                    let allocated = range.ty().is_allocated();
                    allocation_excluded |= allocated;
                    // If we have to throw out less than two pages of free RAM, don't regard that
                    // as a full blown error.
                    let level = match error {
                        arena::SelectionError::TooSmall(_) if !allocated => "warning",
                        _ => "error",
                    };
                    kprint::kprintln!(
                        "PMM: {level:s}: unable to include [{:#x}, {:#x}) ({:s}) in arena: {:s}",
                        range.addr(),
                        range.end(),
                        range.ty().as_str(),
                        error.as_str(),
                    );
                }
            }
        }

        // Exit early if we could not initialize one of the arenas.
        status?;

        // If we fail to include a pre-PMM allocation in an arena that could be disastrous in
        // unpredictable / hard-to-debug ways, so fail hard early.
        assert!(!allocation_excluded);

        // Now mark all pre-PMM allocations and holes within our arenas as reserved.
        let arenas = self.active_arenas();
        let mut arena_idx = 0;
        let aligned =
            arena::AlignedAllocationOrHoleIterator::<_, { page::SIZE as u64 }>::new(ranges);
        for range in aligned {
            // Find the first arena encompassing this range.
            //
            // Note that trying to include `range` in an arena may have resulted in an error during
            // the selection process. If we do encounter a range not in an arena, just skip it.
            while arena_idx < arenas.len() && (arenas[arena_idx].end().0 as u64) <= range.addr() {
                arena_idx += 1;
            }
            let Some(arena) = arenas.get(arena_idx) else {
                // In this case the tail of ranges did not end up in any arenas, so we can just
                // short-circuit.
                break;
            };
            if !arena.address_in_arena(PAddr(range.addr() as usize)) {
                continue;
            }

            debug_assert!(arena.address_in_arena(PAddr((range.end() - 1) as usize)));
            // SAFETY: Caller guarantees single-threaded early boot and valid memory ranges.
            unsafe {
                self.init_reserved_range(range);
            }
        }

        Ok(())
    }

    /// Append a new arena to the PmmNode, and initialize it.
    ///
    /// # Safety
    ///
    /// Caller must ensure no concurrent access to `self` (e.g., during single-threaded early boot
    /// before `self` is shared across threads), and if `selected` is within arena limits, its arena
    /// and bookkeeping ranges must refer to valid, unaliased physical memory mapped in the physmap.
    unsafe fn init_arena(&self, selected: arena::Selection) -> Result<(), Status> {
        // No need to acquire the global pmm lock, this function can only be called within a single
        // threaded context.
        // SAFETY: Caller guarantees exclusive access to `self` with no concurrent readers/writers.
        let used_count = unsafe { *self.used_arena_count.get() };
        if used_count >= Self::ARENA_COUNT {
            return Err(Status::NOT_SUPPORTED);
        }
        if selected.arena().size() > (Self::MAX_PAGES_PER_ARENA * page::SIZE) as u64 {
            // We have this limit since we need to compress a page_t pointer to a 24 bit integer.
            return Err(Status::NOT_SUPPORTED);
        }

        // SAFETY: Caller guarantees no concurrent access to `self` and valid physical memory
        // ranges, `used_count < Self::ARENA_COUNT`, and `PmmArena::init` only accesses
        // `self.free_list`, `self.free_count`, and `self.may_allocate_evt` (via `add_free_pages`),
        // which do not alias `self.arenas`, `self.used_arena_count`, or
        // `self.arena_cumulative_size`.
        unsafe {
            (&mut *self.arenas.get().cast::<PmmArena>().add(used_count)).init(
                selected.arena().base(),
                selected.arena().size(),
                selected.bookkeeping().base(),
                selected.bookkeeping().size(),
                self,
            );
            *self.used_arena_count.get() = used_count + 1;
            *self.arena_cumulative_size.get() += selected.arena().size();
        }
        Ok(())
    }

    /// Updates PMM bookkeeping to reflect that a given page-aligned range is reserved (e.g.,
    /// wired). Used for both pre-PMM allocations and holes in RAM contained within arenas.
    ///
    /// # Safety
    ///
    /// Must only be called during single-threaded early boot, and `range` must be a valid
    /// page-aligned reserved/allocated range within an initialized arena.  `range` is expected to
    /// be page-aligned and to not intersect with past ranges provided to this method.  Also calls
    /// to `alloc_page` must not fail.
    unsafe fn init_reserved_range(&self, range: memalloc::Range) {
        debug_assert!(page::is_page_rounded(range.addr() as usize));
        debug_assert!(page::is_page_rounded(range.size() as usize));

        let what = if range.ty() == memalloc::Type::Reserved {
            "hole in RAM"
        } else {
            range.ty().as_str()
        };

        pin_init::stack_pin_init!(let reserved = VmPageDoublyLinkedList::new());
        if let Err(status) = self.alloc_range(
            PAddr(range.addr() as usize),
            (range.size() as usize) / page::SIZE,
            reserved.as_mut(),
        ) {
            dprintf!(
                INFO,
                "PMM: unable to reserve [{:#x}, {:#x}): {what}: {}\n",
                range.addr(),
                range.end(),
                status.into_raw(),
            );
            return; // this is probably fatal but go ahead and continue
        }
        dprintf!(INFO, "PMM: reserved [{:#x}, {:#x}): {what}\n", range.addr(), range.end());

        // Kernel page tables belong to the arch-specific VM backend, just as they'd
        // be if they were created post-Physboot.
        if range.ty() == memalloc::Type::KernelPageTables {
            // SAFETY: `reserved` contains valid allocated kernel page table pages from physboot.
            unsafe {
                ArchVmAspace::handoff_page_tables_from_physboot(reserved);
            }
            return;
        }

        // Otherwise, mark it as wired and merge it into the appropriate reserved list.
        // SAFETY: We have ownership of the freshly allocated pages in `reserved`, which
        // `alloc_range` returns in the `ALLOC` state.
        unsafe {
            VmPage::set_states_from(reserved.iter(), VmPageState::ALLOC, VmPageState::WIRED);
        }

        // SAFETY: `PmmNode` is pinned in memory for its entire lifetime, and we are in
        // single-threaded early boot.
        let mut token = unsafe { LockToken::new() };
        let list = unsafe {
            if range.ty() == memalloc::Type::TemporaryPhysHandoff {
                Pin::new_unchecked(&mut *self.phys_handoff_temporary_list.get())
            } else if is_phys_vmo_type(range.ty()) {
                self.phys_handoff_vmo_list.get_pinned_mut_locked(&mut token)
            } else {
                self.permanently_reserved_list.get_pinned_mut_locked(&mut token)
            }
        };
        list.splice(reserved);
    }

    /// Return the slice of arenas from the built-in array that are known to be active. Used in
    /// loops that iterate across all arenas.
    fn active_arenas(&self) -> &[PmmArena] {
        // SAFETY: `used_arena_count` and `arenas` are only mutated in `init_arena` before `self` is
        // shared across threads, and `PmmArena` uses atomics for all post-boot interior mutation
        // (`search_hint`), so forming shared references here never aliases a `&mut`.
        // `used_arena_count` never exceeds `ARENA_COUNT` as `init_arena` refuses to add more arenas
        // than that, so the range is in bounds. Using an unchecked range avoids inlining a panic
        // path into every caller, including the C++ callers of `PmmNode::PaddrToPage()` and
        // `PmmNode::PageToIndex()`.
        unsafe {
            let used = *self.used_arena_count.get();
            debug_assert!(used <= Self::ARENA_COUNT);
            (*self.arenas.get()).get_unchecked(..used)
        }
    }

    /// Converts the number returned by page_to_index() back to a VmPagePtr pointer.
    /// It does not check for invalid indexes such as 0.
    ///
    /// Note: This method is faster than page_to_index, about the cost of some basic math
    ///       and bit manipulation.
    ///
    /// # Safety
    ///
    /// The `index` must be a non-zero value previously returned by `page_to_index` on `self`.
    pub unsafe fn index_to_page(&self, index: u32) -> VmPagePtr {
        let index = index >> Self::INDEX_ZERO_BITS;
        let arena_ix = (index & Self::ARENA_MASK) as usize;
        let page_ix = (index >> Self::ARENA_BITS) as usize;
        // SAFETY: `arenas` and `used_arena_count` are only mutated in `init_arena` before `self` is
        // shared across threads, and all post-boot interior mutation in `PmmArena` is atomic. The
        // caller guarantees `index` came from `page_to_index`, so `arena_ix` refers to an active
        // arena and `page_ix` is a valid, non-zero, one-based page index within it.
        unsafe {
            debug_assert!(arena_ix < *self.used_arena_count.get());
            // `arena_ix` is masked to `ARENA_BITS`, so indexing the full `ARENA_COUNT` sized array
            // needs no runtime bounds check (or load of `used_arena_count`) on this hot path.
            VmPagePtr::new((*self.arenas.get())[arena_ix].get_page(page_ix - 1))
        }
    }

    /// Returns compressed representation a page_t*, with the following characteristics:
    /// - zeros in the last INDEZ_ZERO_BITS bits, used by clients to store metadata.
    /// - The value 0 is never returned, it can be used as "no page" marker.
    ///
    /// Note: This method needs to traverse (up to) all the memory pools so it's cost is
    ///       low but not trivial.
    #[inline(always)]
    pub fn page_to_index(&self, page: VmPagePtr) -> u32 {
        let page_raw = page.as_raw();
        for (arena_ix, a) in self.active_arenas().iter().enumerate() {
            // SAFETY: `page` is a valid VmPagePtr so `page_raw` is a valid pointer.
            if unsafe { a.page_belongs_to_arena(page_raw) } {
                // SAFETY: `page_raw` belongs to this arena's `page_array`.
                let page_ix = (unsafe { a.get_index(page_raw) } + 1) as u32;
                return ((page_ix << Self::ARENA_BITS) | (arena_ix as u32))
                    << Self::INDEX_ZERO_BITS;
            }
        }
        0
    }

    /// Converts the number returned by page_to_index() back to a PAddr.
    /// It does not check for invalid indexes such as 0 or kIndexReserved0.
    ///
    /// Note: This method is faster than page_to_index().paddr() as the VmPagePtr itself does not
    /// have to be de-referenced, saving a memory load.
    ///
    /// # Safety
    ///
    /// The `index` must be a non-zero value previously returned by `page_to_index` on `self`.
    pub unsafe fn index_to_paddr(&self, index: u32) -> PAddr {
        let index = index >> Self::INDEX_ZERO_BITS;
        let arena_ix = (index & Self::ARENA_MASK) as usize;
        let page_ix = (index >> Self::ARENA_BITS) as usize;
        // SAFETY: `arenas` and `used_arena_count` are only mutated in `init_arena` before `self` is
        // shared across threads, and all post-boot interior mutation in `PmmArena` is atomic. The
        // caller guarantees `index` came from `page_to_index`, so `arena_ix` refers to an active
        // arena and `page_ix` is a valid, non-zero, one-based page index within it.
        unsafe {
            debug_assert!(arena_ix < *self.used_arena_count.get());
            // See `index_to_page` for why the full array is indexed.
            let base = (*self.arenas.get())[arena_ix].base().0;
            PAddr(base + (page_ix - 1) * page::SIZE)
        }
    }

    /// Ends phys handoff by freeing temporary allocations.
    ///
    /// # Safety
    ///
    /// Must be called at most once after hand-off from physboot completes, and not concurrently
    /// with [`Self::init_from_memory_ranges`].
    pub unsafe fn end_handoff(&self) {
        // SAFETY: The caller guarantees exclusive access to `phys_handoff_temporary_list` and
        // ownership of the temporary hand-off pages in it.
        unsafe {
            self.free_list(
                Pin::new_unchecked(&mut *self.phys_handoff_temporary_list.get()),
                PmmOptDelayReuse::Default,
            );
            assert!((*self.phys_handoff_temporary_list.get()).is_empty());
        }
    }

    /// Converts physical address to VmPagePtr if it belongs to any active arena.
    pub fn paddr_to_page(&self, addr: PAddr) -> Option<VmPagePtr> {
        for a in self.active_arenas() {
            if a.address_in_arena(addr) {
                let index = (addr.0 - a.base().0) / page::SIZE;
                // SAFETY: index is within arena bounds.
                let page_ptr = unsafe { a.get_page(index) };
                return Some(VmPagePtr::new(page_ptr));
            }
        }
        None
    }

    /// Allocates a single physical page from this node.
    pub fn alloc_page(&self, alloc_flags: u32) -> Result<VmPagePtr, Status> {
        debug_assert!(crate::kernel::thread::current_memory_allocation_state_is_enabled());
        let page_ptr: NonNull<VmPage>;
        let free_list_had_fill_pattern;

        {
            let _preempt_disable = AutoPreemptDisabler::new();
            ksync::lock!(let mut guard = self.lock.lock());
            free_list_had_fill_pattern =
                *self.guard_lock_from_guard(&guard).all_free_pages_filled();
            let token = guard.as_mut().token_mut();

            if (alloc_flags & ALLOC_FLAG_CAN_WAIT) != 0
                && self.should_delay_allocation_locked(token)
            {
                PMM_ALLOC_DELAYED.add(1);
                return Err(Status::SHOULD_WAIT);
            }

            // SAFETY: token proves the lock guarding this list is held, and the list is a
            // structurally pinned field of the pinned `PmmNode`.
            let free_list = unsafe { self.free_list.get_pinned_mut_locked(token) };
            let Some(p) = free_list.pop_front() else {
                // Allocation failures from the regular free list are likely to become user-visible.
                self.report_alloc_failure_locked(
                    token,
                    AllocFailure { r#type: AllocFailureType::Pmm, size: 1, free_count: 0 },
                );
                return Err(Status::NO_MEMORY);
            };
            page_ptr = p;

            // SAFETY: `page_ptr` is a valid `FREE` `VmPage` popped from `free_list` under
            // `self.lock`, so we own it and can transition it from `FREE` to `ALLOC`.
            unsafe {
                self.alloc_page_helper_locked(page_ptr, |p| {
                    p.set_state_from(VmPageState::FREE, VmPageState::ALLOC);
                });
            }
            self.decrement_free_count_locked(token, 1);
        }

        let vmp = VmPagePtr::new(page_ptr);
        if free_list_had_fill_pattern {
            // SAFETY: vmp is a valid VmPagePtr.
            unsafe {
                self.checker().assert_pattern(vmp);
            }
        }

        Ok(vmp)
    }

    /// Allocates `count` physical pages, adding them to the tail of `list`.
    pub fn alloc_pages(
        &self,
        count: usize,
        alloc_flags: u32,
        mut list: Pin<&mut VmPageDoublyLinkedList>,
    ) -> Result<(), Status> {
        ltracef!("count {}\n", count);
        debug_assert!(crate::kernel::thread::current_memory_allocation_state_is_enabled());
        if count == 0 {
            return Ok(());
        } else if count == 1 {
            let page = self.alloc_page(alloc_flags)?;
            // SAFETY: `page` was just allocated, so it is valid and in no list.
            unsafe {
                list.as_mut().push_back_raw(page.as_non_null());
            }
            return Ok(());
        }

        let free_list_had_fill_pattern;
        // Holds the pages that we pull out of the PMMs free list. These pages may still need to
        // have their pattern checked (based on the bool above) before being appended to |list| and
        // returned to the caller.
        pin_init::stack_pin_init!(let alloc_list = DoublyLinkedList::<NonNull<VmPage>>::new());
        {
            let _preempt_disable = AutoPreemptDisabler::new();
            ksync::lock!(let mut guard = self.lock.lock());
            free_list_had_fill_pattern =
                *self.guard_lock_from_guard(&guard).all_free_pages_filled();
            let token = guard.as_mut().token_mut();

            // SAFETY: token proves lock is held.
            let free_count = unsafe { self.free_count.get(token) }.load(Ordering::Relaxed);

            if count as u64 > free_count {
                // SAFETY: token proves lock is held.
                if (alloc_flags & ALLOC_FLAG_CAN_WAIT) != 0
                    && unsafe { *self.should_wait.get(token) } != ShouldWaitState::Never
                {
                    PMM_ALLOC_DELAYED.add(1);
                    return Err(Status::SHOULD_WAIT);
                }
                // Allocation failures from the regular free list are likely to become user-visible.
                self.report_alloc_failure_locked(
                    token,
                    AllocFailure { r#type: AllocFailureType::Pmm, size: count, free_count },
                );
                return Err(Status::NO_MEMORY);
            }

            self.decrement_free_count_locked(token, count as u64);

            if (alloc_flags & ALLOC_FLAG_CAN_WAIT) != 0
                && self.should_delay_allocation_locked(token)
            {
                self.increment_free_count_locked(token, count as u64);
                PMM_ALLOC_DELAYED.add(1);
                return Err(Status::SHOULD_WAIT);
            }

            // SAFETY: token proves the lock guarding this list is held, and the list is a
            // structurally pinned field of the pinned `PmmNode`.
            let free_list = unsafe { self.free_list.get_pinned_mut_locked(token) };
            let mut cursor = free_list.cursor_front_mut();
            let mut state_batch =
                VmPage::batch_set_state_from(VmPageState::FREE, VmPageState::ALLOC);
            for _ in 0..count {
                let page = cursor.get().expect("free_count was checked");
                let page_ptr = NonNull::from(page);
                // SAFETY: `page_ptr` is a valid `FREE` `VmPage` in `free_list` under `self.lock`,
                // so we own it and can transition it from `FREE` to `ALLOC`.
                unsafe {
                    self.alloc_page_helper_locked(page_ptr, |p| {
                        state_batch.set_state(p);
                    });
                }
                cursor.move_next();
            }
            state_batch.flush();
            let mut alloc_cursor = alloc_list.as_mut().cursor_back_mut();
            cursor.split_before(&mut alloc_cursor);
        }

        // Check the pages we are allocating before appending them into the user's allocation list.
        // Do this check before since we must not existing pages in the user's allocation list, as
        // they are completely arbitrary pages and there's no reason to expect a fill pattern in
        // them.
        if free_list_had_fill_pattern {
            for page in alloc_list.iter() {
                let vmp = VmPagePtr::new(NonNull::from(page));
                // SAFETY: page points to valid VmPage in list.
                unsafe {
                    self.checker().assert_pattern(vmp);
                }
            }
        }

        // Append the checked list onto the user provided list.
        list.as_mut().splice(alloc_list.as_mut());
        Ok(())
    }

    /// Allocates physical pages in the specific address range.
    fn alloc_range(
        &self,
        mut address: PAddr,
        count: usize,
        mut list: Pin<&mut VmPageDoublyLinkedList>,
    ) -> Result<(), Status> {
        ltracef!("address {:#x}, count {}\n", address.0, count);

        debug_assert!(crate::kernel::thread::current_memory_allocation_state_is_enabled());
        // On error scenarios we will free the list, so make sure the caller didn't leave anything
        // in there.
        debug_assert!(list.is_empty());
        if count == 0 {
            return Ok(());
        }

        address = PAddr(page::round_down(address.0));
        let mut allocated = 0usize;
        let free_list_had_fill_pattern;

        {
            let _preempt_disable = AutoPreemptDisabler::new();
            ksync::lock!(let mut guard = self.lock.lock());
            free_list_had_fill_pattern =
                *self.guard_lock_from_guard(&guard).all_free_pages_filled();
            let token = guard.as_mut().token_mut();

            let mut state_batch =
                VmPage::batch_set_state_from(VmPageState::FREE, VmPageState::ALLOC);
            // walk through the arenas, looking to see if the physical page belongs to it.
            for arena in self.active_arenas() {
                while allocated < count && arena.address_in_arena(address) {
                    let Some(page_ptr) = arena.find_specific(address) else {
                        break;
                    };

                    // As we hold lock_, we can assume that any page in the FREE state is owned by
                    // us, and protected by lock_, and so should is_free() be true we will be
                    // allowed to assume it is in the free list, remove it from said list, and
                    // allocate it.
                    // SAFETY: page_ptr is a valid VmPage in arena.
                    let page = unsafe { page_ptr.as_ref() };
                    if !page.is_free() {
                        break;
                    }

                    // We never allocate loaned pages for caller of alloc_range()
                    if page.is_loaned() {
                        break;
                    }

                    // SAFETY: Reading container linkage while holding PmmNode lock.
                    debug_assert!(unsafe { (*page.queue_node.get()).in_container() });

                    // SAFETY: `page` is a valid `FREE` `VmPage` in `free_list` under `self.lock`,
                    // so we own it and can transition it from `FREE` to `ALLOC`.
                    unsafe {
                        self.free_list.get_pinned_mut_locked(token).erase(page);
                        self.alloc_page_helper_locked(page_ptr, |p| {
                            state_batch.set_state(p);
                        });
                        list.as_mut().push_back_raw(page_ptr);
                    }
                    allocated += 1;
                    address = PAddr(address.0 + page::SIZE);
                    self.decrement_free_count_locked(token, 1);
                }
                if allocated == count {
                    break;
                }
            }
            state_batch.flush();
            if allocated < count {
                // We were not able to allocate the entire run, free these pages. As we allocated
                // these pages under this lock acquisition, the fill status is whatever it was
                // before, i.e. the status of whether free pages have all been filled. No need to
                // request delayed reuse as these pages were allocated just now, but never used.
                // SAFETY: Freeing partially allocated pages back to node.
                self.free_list_locked(
                    token,
                    list,
                    free_list_had_fill_pattern,
                    PmmOptDelayReuse::Default,
                );
                return Err(Status::NOT_FOUND);
            }
        }

        if free_list_had_fill_pattern {
            for page in list.iter() {
                let vmp = VmPagePtr::new(NonNull::from(page));
                // SAFETY: page points to valid VmPage in list.
                unsafe {
                    self.checker().assert_pattern(vmp);
                }
            }
        }

        Ok(())
    }

    /// Allocate a run of contiguous pages, aligned on log2 byte boundary (0-31).
    /// Return the base address of the run in the physical address pointer and
    /// append the allocate page structures to the tail of the passed in list.
    pub fn alloc_contiguous(
        &self,
        count: usize,
        alloc_flags: u32,
        mut alignment_log2: u8,
        mut list: Pin<&mut VmPageDoublyLinkedList>,
    ) -> Result<PAddr, Status> {
        debug_assert!(crate::kernel::thread::current_memory_allocation_state_is_enabled());
        ltracef!("count {}, align {}\n", count, alignment_log2);

        // Forbid zero size contiguous allocations because we are obligated to provide the physical
        // address on success, but have no sensible value to give.
        if count == 0 {
            return Err(Status::INVALID_ARGS);
        }
        if (alignment_log2 as usize) < page::SHIFT {
            alignment_log2 = page::SHIFT as u8;
        }
        debug_assert!((alloc_flags & ALLOC_FLAG_CAN_WAIT) == 0);

        let _preempt_disable = AutoPreemptDisabler::new();
        ksync::lock!(let mut guard = self.lock.lock());
        let token = guard.as_mut().token_mut();

        for arena in self.active_arenas() {
            // find_free_contiguous will search the arena for FREE pages. As we hold lock, any pages
            // in the FREE state are assumed to be owned by us, and would only be modified if lock
            // were held.
            let Some(p_nonnull) = arena.find_free_contiguous(count, alignment_log2) else {
                continue;
            };
            let p = p_nonnull.as_ptr();

            // SAFETY: p is a valid page pointer returned by find_free_contiguous.
            let pa = unsafe { (*p).paddr() };

            let mut curr_pa = pa;
            let mut state_batch =
                VmPage::batch_set_state_from(VmPageState::FREE, VmPageState::ALLOC);
            // remove the pages from the run out of the free list.
            for _ in 0..count {
                let Some(curr_p) = arena.find_specific(curr_pa) else {
                    panic!("arena find_specific failed on page allocated from it");
                };
                // SAFETY: curr_p is valid VmPage in arena and was verified free.
                unsafe {
                    let page = curr_p.as_ref();
                    debug_assert!(page.is_free());
                    // Loaned pages are never returned by FindFreeContiguous() above.
                    debug_assert!(!page.is_loaned());
                    debug_assert!((*page.queue_node.get()).in_container());

                    // Atomically (that is, in a single lock acquisition) remove this page from both
                    // the free list and FREE state, ensuring it is owned by us.
                    self.free_list.get_pinned_mut_locked(token).erase(page);
                    state_batch.set_state(page);
                    (*page.state_union.get()).alloc.owner = core::ptr::null_mut();

                    self.decrement_free_count_locked(token, 1);
                    asan_unpoison_page(page);
                    let vmp = VmPagePtr::new(curr_p);
                    self.checker().assert_pattern(vmp);

                    list.as_mut().push_back_raw(curr_p);
                }
                curr_pa = PAddr(curr_pa.0 + page::SIZE);
            }
            state_batch.flush();
            return Ok(pa);
        }

        // We could potentially move contents of non-pinned pages out of the way for critical
        // contiguous allocations, but for now...
        ltracef!("couldn't find run\n");
        Err(Status::NOT_FOUND)
    }

    /// Frees a single physical page back to this node.
    ///
    /// # Safety
    ///
    /// Caller guarantees that page is valid and they are the owner.
    pub unsafe fn free_page(&self, page: VmPagePtr, delay_reuse: PmmOptDelayReuse) {
        let _preempt_disable = AutoPreemptDisabler::new();
        debug_assert!(unsafe { !page.is_loaned() });
        let fill = self.is_free_fill_enabled_racy();
        let page_ptr = page.as_non_null();
        if fill {
            // SAFETY: page is valid.
            unsafe {
                self.checker().fill_pattern(page);
            }
        }

        ksync::lock!(let mut guard = self.lock.lock());
        let token = guard.as_mut().token_mut();

        // SAFETY: Per `# Safety`, `page` is valid and owned by the caller; `token` proves we hold
        // `self.lock`, and the closure transitions `p` (`&*page_ptr`) to `FREE`.
        unsafe {
            let page_ref = page_ptr.as_ref();
            // pages freed individually shouldn't be in a queue.
            debug_assert!(!(*page_ref.queue_node.get()).in_container());
            let needs_fill =
                !fill && self.guard_lock(token).free_fill_enabled().load(Ordering::Relaxed);
            self.free_page_helper_locked(page_ptr, needs_fill, |p| {
                p.set_state(VmPageState::FREE);
            });
            self.increment_free_count_locked(token, 1);

            if delay_reuse == PmmOptDelayReuse::Yes || cfg!(sanitize = "address") {
                self.free_list.get_pinned_mut_locked(token).push_back_raw(page_ptr);
            } else {
                self.free_list.get_pinned_mut_locked(token).push_front_raw(page_ptr);
            }
        }
    }

    /// Frees every page on `list` back to this node.
    ///
    /// # Safety
    ///
    /// Caller guarantees that all pages in list are valid and they are the owner.
    pub unsafe fn free_list(
        &self,
        mut list: Pin<&mut VmPageDoublyLinkedList>,
        delay_reuse: PmmOptDelayReuse,
    ) {
        let _preempt_disable = AutoPreemptDisabler::new();
        let fill = self.is_free_fill_enabled_racy();
        if fill {
            for page in list.iter() {
                let vmp = VmPagePtr::new(NonNull::from(page));
                // SAFETY: page in list is valid.
                unsafe {
                    self.checker().fill_pattern(vmp);
                }
            }
        }

        ksync::lock!(let mut guard = self.lock.lock());
        let token = guard.as_mut().token_mut();

        self.free_list_locked(token, list.as_mut(), fill, delay_reuse);
    }

    /// Return count of unallocated physical pages in this node.
    pub fn count_free_pages(&self) -> u64 {
        let token = unsafe { LockToken::new() };
        // SAFETY: Reading free_count.
        unsafe { self.free_count.get(&token) }.load(Ordering::Relaxed)
    }

    /// Return count of unallocated loaned physical pages in this node.
    pub fn count_loaned_free_pages(&self) -> u64 {
        let token = unsafe { LockToken::new() };
        unsafe { self.free_loaned_count.get(&token) }.load(Ordering::Relaxed)
    }

    /// Return count of pages which are presently loaned with the loan cancelled.
    pub fn count_loan_cancelled_pages(&self) -> u64 {
        let token = unsafe { LockToken::new() };
        unsafe { self.loan_cancelled_count.get(&token) }.load(Ordering::Relaxed)
    }

    /// Return count of loaned pages that are not free.
    pub fn count_loaned_not_free_pages(&self) -> u64 {
        let _preempt_disable = AutoPreemptDisabler::new();
        ksync::lock!(let loaned_guard = self.loaned_list_lock.lock());
        let loaned_token = loaned_guard.token();
        ksync::lock!(let _free_guard = self.lock.lock());
        unsafe { self.loaned_count.get(loaned_token) }.load(Ordering::Relaxed)
            - unsafe { self.free_loaned_count.get(loaned_token) }.load(Ordering::Relaxed)
    }

    /// Return count of loaned pages in this node.
    pub fn count_loaned_pages(&self) -> u64 {
        let token = unsafe { LockToken::new() };
        unsafe { self.loaned_count.get(&token) }.load(Ordering::Relaxed)
    }

    /// Return amount of physical memory in this node, in bytes.
    pub fn count_total_bytes(&self) -> u64 {
        // SAFETY: `arena_cumulative_size` is only mutated in `init_arena` before `self` is shared
        // across threads.
        unsafe { *self.arena_cumulative_size.get() }
    }

    /// Enable the free fill checker with the specified fill size and action, and begin filling
    /// freed pages (including freed loaned pages) going forward.  See |PmmChecker| for definition
    /// of fill size.
    ///
    /// Note, pages freed prior to calling this method will remain unfilled.  To fill them, call
    /// [`Self::fill_free_pages_and_arm`].
    ///
    /// Returns true if the checker was enabled with the requested fill_size, or |false| otherwise.
    ///
    /// # Safety
    ///
    /// - `fill_size` must satisfy [`PmmChecker::is_valid_fill_size`].
    /// - Must only be called during boot, before the kernel console can run, or from the kernel
    ///   console's `pmm checker` command, as that command reads the checker without holding the
    ///   PMM locks.
    pub unsafe fn enable_free_page_filling(
        &self,
        fill_size: usize,
        action: CheckFailAction,
    ) -> bool {
        // Require both locks so we can manipulate free_fill_enabled.
        ksync::lock!(let _loaned_guard = self.loaned_list_lock.lock());
        ksync::lock!(let free_guard = self.lock_lock());
        if free_guard.free_fill_enabled().load(Ordering::SeqCst) {
            // Checker is already enabled.
            return false;
        }
        // SAFETY: Both loaned_list_lock and lock are held, so no other CPU can be writing to
        // checker. free_fill_enabled is false, so checker has not been published to the lockless
        // readers in the free paths, and its other accesses are made under these locks. The
        // exception is the kernel console's `pmm checker` command, which reads the checker without
        // these locks; console commands are serialized by the console's command lock, and the
        // caller guarantees this is only called during boot (before the console runs) or by
        // `pmm checker enable`.
        let checker = unsafe { &mut *self.checker.get() };
        // SAFETY: The caller guarantees `fill_size` is valid.
        unsafe { checker.set_fill_size(fill_size) };
        checker.set_action(action);
        // As free_fill_enabled may be examined outside of the lock, ensure the manipulations to
        // checker complete first by performing a release. See is_free_fill_enabled_racy for where
        // the acquire is performed.
        free_guard.free_fill_enabled().store(true, Ordering::Release);
        true
    }

    /// Fill all free pages (both non-loaned and loaned) with a pattern and arm the checker.  See
    /// |PmmChecker|.
    ///
    /// This is a no-op if the checker is not enabled.  See [`Self::enable_free_page_filling`]
    pub fn fill_free_pages_and_arm(&self) {
        // Require both locks so we can process both of the free lists and modify
        // all_free_pages_filled.
        ksync::lock!(let mut loaned_guard = self.loaned_list_lock.lock());
        ksync::lock!(let mut free_guard = self.lock.lock());

        if !self.guard_lock_from_guard(&free_guard).free_fill_enabled().load(Ordering::SeqCst) {
            return;
        }

        // SAFETY: free_token proves lock is held.
        let free_token = free_guard.as_mut().token_mut();
        let free_list = unsafe { self.free_list.get_mut(free_token) };
        for page in free_list.iter() {
            let vmp = VmPagePtr::new(NonNull::from(page));
            // SAFETY: page in free_list is valid.
            unsafe {
                self.checker().fill_pattern(vmp);
            }
        }
        // SAFETY: loaned_token proves lock is held.
        let loaned_token = loaned_guard.as_mut().token_mut();
        let free_loaned_list = unsafe { self.free_loaned_list.get_mut(loaned_token) };
        for page in free_loaned_list.iter() {
            let vmp = VmPagePtr::new(NonNull::from(page));
            // SAFETY: page in free_loaned_list is valid.
            unsafe {
                self.checker().fill_pattern(vmp);
            }
        }

        // Now that every page has been filled, we can arm the checker. Other CPUs may be using the
        // checker concurrently (e.g. filling freed pages), so only shared references are formed
        // here.
        // SAFETY: `arm` is only called here, with both locks held, so this read cannot race with
        // it.
        if !unsafe { self.checker().is_armed() } {
            // SAFETY: Both locks are held. The accesses to `armed` that are not made with both
            // locks held are:
            // - `assert_pattern` calls, which only happen after observing all_free_pages_filled
            //   under a lock. As the checker is not yet armed, all_free_pages_filled is still false
            //   (both are set together below, under these locks, and never cleared), so no such
            //   call can be concurrent.
            // - The kernel console's `pmm checker` command reading the armed state. Console
            //   commands are serialized by the console's command lock, and the checker is only
            //   armed during boot (before the console runs) or by the console's
            //   `pmm checker enable` command.
            unsafe { self.checker().arm() };
        }
        let mut loaned_tg = self.guard_loaned_list_lock_mut_from_guard(loaned_guard.as_mut());
        *self
            .guard_lock_mut_from_guard(free_guard.as_mut())
            .all_free_pages_filled_mut(&mut loaned_tg) = true;
        // SAFETY: `arm` is only called with both locks held, which are held here.
        unsafe { self.checker().print_status_stdout() };
    }

    /// Configures the free memory bounds and allows for setting a one shot signal as well as a
    /// level where allocations should start being delayed.
    ///
    /// The event is signaled once the number of PMM free pages falls outside of the range given by
    /// |free_lower_bound| and |free_upper_bound|. As the event is one shot, one signaled this must
    /// be called again to configure a new range. If the number of free pages is already outside the
    /// requested bound then this method fails (returns false) and no event is setup. In this case
    /// the caller should recalculate a correct bounds and try again.
    ///
    /// In addition to exiting the provided memory bounds, the event will also get signaled on the
    /// first time an allocation fails (i.e. the first time at which has_alloc_failed_no_mem would
    /// return true).
    ///
    /// |delay_allocations_pages| is the number of PMM free pages below which the PMM will
    /// transition to delaying allocations that can wait, i.e. those with PMM_ALLOC_FLAG_CAN_WAIT.
    /// This transition is sticky, and even if pages are freed to go back above this line,
    /// allocations will remain delayed until this method is called again to re-set the level. For
    /// this reason, and since there is only a single common Event, the |delay_allocations_pages|
    /// must either be <= the |free_lower_bound|, ensuring that the caller will have been notified
    /// and can respond by freeing memory and/or setting a new level, or |delay_allocations_pages|
    /// can be UINT64_MAX, indicating allocations should start and remain delayed.
    ///
    /// # Safety
    ///
    /// Caller ensures that `event` lives either until this method is called again or the PmmNode is
    /// destroyed.
    pub unsafe fn set_free_memory_signal(
        &self,
        free_lower_bound: u64,
        free_upper_bound: u64,
        delay_allocations_pages: u64,
        event: *mut Event,
    ) -> bool {
        ksync::lock!(let mut guard = self.lock.lock());
        let token = guard.as_mut().token_mut();

        // Ensure delay allocations is valid.
        debug_assert!(
            delay_allocations_pages <= free_lower_bound || delay_allocations_pages == u64::MAX
        );
        let free_count = self.count_free_pages();
        if free_count < free_lower_bound || free_count > free_upper_bound {
            return false;
        }
        // SAFETY: token proves lock is held.
        unsafe {
            if delay_allocations_pages == u64::MAX {
                self.trip_free_pages_level_locked(token);
            } else if *self.should_wait.get(token) == ShouldWaitState::UntilReset {
                self.may_allocate_evt.signal();
                *self.should_wait.get_mut(token) = ShouldWaitState::OnceLevelTripped;
            }
            *self.should_wait_free_pages_level.get_mut(token) = delay_allocations_pages;
            *self.mem_signal_lower_bound.get_mut(token) = free_lower_bound;
            *self.mem_signal_upper_bound.get_mut(token) = free_upper_bound;
            *self.mem_signal.get_mut(token) = event;
        }
        true
    }

    /// Waits the system to exit low memory state and then attempts to allocate.
    ///
    /// To prevent herding problem, and because allocation compete for the `PmmNode::lock` anyway,
    /// only one thread is woken up a time, only if the previous thread successfully allocated.
    ///
    /// In normal conditions,  when the system is in low memory state, this method will return
    /// `ZX_ERR_TIMED_OUT` if the system didn't transition fast enough. If we run into a TOC to TOU,
    /// for the system race `ZX_ERR_SHOULD_WAIT` will be returned, that is the system transitioned
    /// out and back into low memory state before we managed to perform the allocation.
    ///
    /// If `BootOptions::Get()->pmm_alloc_random_wait` is true, then the system
    /// may return spurious `ZX_ERR_SHOULD_WAIT`, in such cases, if the system is
    /// not in a low memory state, a thread is woken up anyway, so forward
    /// progress can be made.
    ///
    /// If |suspendable| is true, the wait will terminate early with
    /// `ZX_ERR_INTERNAL_INTR_RETRY` if the thread is suspended. If false, suspension is ignored and
    /// the wait continues.
    pub fn wait_for_single_page_allocation(
        &self,
        deadline: Deadline,
        suspendable: bool,
    ) -> Result<VmPagePtr, Status> {
        // If we have been instructed to never wait, skip waiting on the event entirely to
        // prevent blocking. The Never state is final.
        if ksync::with_lock(self.lock_lock(), |guard| {
            *guard.should_wait() != ShouldWaitState::Never
        }) {
            // Ignore the suspend signal if not suspendable, and retry the wait if interrupted.
            let signal_mask = if suspendable { 0 } else { THREAD_SIGNAL_SUSPEND };
            let mut wait_result;
            loop {
                wait_result = self.may_allocate_evt.wait_mask(&deadline, signal_mask);
                if wait_result == Err(Status::INTERRUPTED_RETRY) && !suspendable {
                    continue;
                }
                break;
            }

            // Let the caller handle the error and retry if necessary.
            // This could be `ZX_ERR_TIMED_OUT`, `ZX_ERR_INTERNAL_INTR_KILLED` (thread killed)
            // or `ZX_ERR_INTERNAL_INTR_RETRY` (thread suspended, if suspendable is true).
            wait_result?;
        }

        // Try to allocate the page now, it may fail sporadically, since there is no guarantee that
        // by the time we attempt to allocate the pages are still available.
        let res = self.alloc_page(ALLOC_FLAG_CAN_WAIT);

        // Normally we would only signal in the `ZX_OK` case, i.e. when we are in an allocation-able
        // state. Otherwise we would wake up another thread just for it to receive
        // `ZX_ERR_SHOULD_WAIT` and immediately go back to waiting on the event. However, we also
        // signal in these cases:
        //
        // 1) `should_wait_ == Never`: We unconditionally signal to ensure all waiting threads are
        //    woken up (cascading signal) and no new threads block.
        //
        // 2) `pmm_alloc_random_should_wait`: In the random wait mode, we may block in a non low
        //    memory state, which will lead to threads getting blocked, and no one kicking them out.
        //    The unblocking chain is triggered by the system moving OUT of a low memory state,
        //    which would signal the event. To avoid checking the boot option explicitly, we always
        //    signal if the allocation returned `ZX_ERR_SHOULD_WAIT` and we are not in the
        //    `UntilReset` state, which leads to one extra spurious wake-up.
        let should_signal =
            ksync::with_lock(self.lock_lock(), |guard| match *guard.should_wait() {
                ShouldWaitState::Never => true,
                ShouldWaitState::UntilReset => false,
                ShouldWaitState::OnceLevelTripped => res.is_ok() || res == Err(Status::SHOULD_WAIT),
            });

        if should_signal {
            self.may_allocate_evt.signal();
        }

        res
    }

    /// Tells the node to stop returning SHOULD_WAIT.
    pub fn stop_returning_should_wait(&self) {
        ksync::lock!(let mut guard = self.lock.lock());
        let token = guard.as_mut().token_mut();
        // SAFETY: token proves lock is held.
        unsafe {
            *self.should_wait.get_mut(token) = ShouldWaitState::Never;
        }
        self.may_allocate_evt.signal();
    }

    /// Returns whether an allocation has failed with NO_MEMORY.
    pub fn has_alloc_failed_no_mem(&self) -> bool {
        self.alloc_failed_no_mem.load(Ordering::Relaxed)
    }

    /// Retrieves information from the first allocation failure.
    pub fn get_first_alloc_failure(&self) -> AllocFailure {
        ksync::lock!(let guard = self.lock.lock());
        let token = guard.token();
        // SAFETY: token proves lock is held.
        unsafe { *self.first_alloc_failure.get(token) }
    }

    /// This method should be called when the PMM fails to allocate in a user-visible way and will
    /// (optionally) trigger an asynchronous OOM response.
    pub fn report_alloc_failure(&self, failure: AllocFailure) {
        ksync::lock!(let mut guard = self.lock.lock());
        let token = guard.as_mut().token_mut();
        self.report_alloc_failure_locked(token, failure);
    }

    /// Frees all pages in the given list and places them in the loaned state available to be
    /// returned from `PmmNode::alloc_loaned_page`.
    ///
    /// |delay_reuse| controls whether the newly loaned pages are eligile for immediate or delayed
    /// reuse.
    ///
    /// # Safety
    ///
    /// Caller guarantees that all pages in list are valid and they are the owner.
    pub unsafe fn begin_loan(
        &self,
        list: Pin<&mut VmPageDoublyLinkedList>,
        delay_reuse: PmmOptDelayReuse,
    ) {
        let _preempt_disable = AutoPreemptDisabler::new();
        let fill = self.is_free_fill_enabled_racy();
        if fill {
            for page in list.iter() {
                let vmp = VmPagePtr::new(NonNull::from(page));
                // SAFETY: page in list is valid.
                unsafe {
                    self.checker().fill_pattern(vmp);
                }
            }
        }

        ksync::lock!(let mut guard = self.loaned_list_lock.lock());
        let token = guard.as_mut().token_mut();

        let mut loaned_count = 0u64;
        for page in list.iter() {
            debug_assert!(!page.is_loaned());
            debug_assert!(!page.is_free());
            page.set_is_loaned();
            loaned_count += 1;
            debug_assert!(!page.is_loan_cancelled());
        }

        self.increment_loaned_count_locked(token, loaned_count);
        // Callers of begin_loan() generally won't want the pages loaned to them; the intent is to
        // loan to the rest of the system, so go ahead and free also.  Some callers will basically
        // choose between pmm_begin_loan() and pmm_free().
        let mut state_batch = VmPage::batch_set_state(VmPageState::FREE_LOANED);
        // SAFETY: Per `# Safety`, all pages in `list` are valid and owned by the caller, were
        // marked loaned above, `token` proves `self.loaned_list_lock` is held, and `state_batch`
        // transitions each yielded page to `FREE_LOANED`.
        unsafe {
            self.free_loaned_list_locked(
                token,
                list,
                fill,
                delay_reuse,
                |_| {},
                |p| {
                    state_batch.set_state(p);
                },
            );
        }
        state_batch.flush();
    }

    /// Marks a page that had been previously provided to BeginLoan as cancelled. This page may be
    /// in the FREE_LOANED state, or presently in use.
    ///
    /// This call prevents the page from being reused for any new purpose until EndLoan(). For
    /// presently-FREE_LOANED pages, this removes the pages from free_loaned_list_. For
    /// presently-used pages, this specifies that the page will not be added to free_loaned_list_
    /// when later freed. Once this page is FREE_LOANED (to be ensured by the caller via
    /// PhysicalPageProvider reclaim of the pages), the loan can be ended with EndLoan().
    ///
    /// # Safety
    ///
    /// * `page` must be a valid [`VmPagePtr`].
    /// * `page` must currently be loaned (`is_loaned()`), not in the regular `FREE` state
    ///   (`!is_free()`), and not already loan-cancelled (`!is_loan_cancelled()`).
    /// * At most one unloan for `page` may be in flight at a time (serialized by
    ///   `PhysicalPageProvider`), and if `page` is `FREE_LOANED`, it must currently be linked in
    ///   `free_loaned_list`.
    pub unsafe fn cancel_loan(&self, page: VmPagePtr) {
        let _preempt_disable = AutoPreemptDisabler::new();
        // Require both locks in order to iterate the arenas and manipulate the loaned list.
        ksync::lock!(let mut loaned_guard = self.loaned_list_lock.lock());
        let loaned_token = loaned_guard.as_mut().token_mut();
        ksync::lock!(let _arena_guard = self.lock.lock());

        let page_raw = page.as_raw();
        // SAFETY: page is a valid VmPagePtr.
        unsafe {
            let page_ref = &*page_raw;
            debug_assert!(page_ref.is_loaned());
            debug_assert!(!page_ref.is_free());
            // PhysicalPageProvider serializes request processing so at most one unloan is in
            // flight for any given page.
            let was_cancelled = page_ref.is_loan_cancelled();
            debug_assert!(!was_cancelled);
            page_ref.set_is_loan_cancelled();
            self.increment_loan_cancelled_count_locked(loaned_token, 1);
            if page_ref.is_free_loaned() {
                // Currently in free_loaned_list.
                debug_assert!((*page_ref.queue_node.get()).in_container());
                // Remove from free_loaned_list to prevent any new use until after end_loan.
                self.free_loaned_list.get_pinned_mut_locked(loaned_token).erase(page_ref);
                self.decrement_free_loaned_count_locked(loaned_token, 1);
            }
        }
    }

    /// Allocates the page to the caller as a regular non-loaned page. Must currently be:
    ///  * Loaned (via BeginLoan).
    ///  * Have had its loan cancelled (via CancelLoan).
    ///  * Be in the FREE_LOANED state.
    ///
    /// # Safety
    ///
    /// * `page` must be a valid [`VmPagePtr`].
    /// * `page` must currently be loaned (`is_loaned()`), loan-cancelled (`is_loan_cancelled()`),
    ///   in the `FREE_LOANED` state (`is_free_loaned()`), and not linked in any list.
    /// * At most one unloan for `page` may be in flight at a time (serialized by
    ///   `PhysicalPageProvider`).
    pub unsafe fn end_loan(&self, page: VmPagePtr) {
        let free_list_had_fill_pattern;
        let page_ptr = page.as_non_null();

        {
            let _preempt_disable = AutoPreemptDisabler::new();
            // Require both locks in order to manipulate loaned pages and the regular free list.
            ksync::lock!(let mut loaned_guard = self.loaned_list_lock.lock());
            ksync::lock!(let _free_guard = self.lock.lock());

            free_list_had_fill_pattern =
                *self.guard_loaned_list_lock_from_guard(&loaned_guard).all_free_pages_filled();
            let loaned_token = loaned_guard.as_mut().token_mut();

            // SAFETY: Per `# Safety`, `page` is a valid, loaned, loan-cancelled, `FREE_LOANED`
            // page not in any list; both `loaned_list_lock` and `lock` are held, so we own `page`
            // and can transition it directly from `FREE_LOANED` to `ALLOC`.
            unsafe {
                let page_ref = page_ptr.as_ref();
                // PhysicalPageProvider serializes request processing so at most one unloan is in
                // flight for any given page.
                debug_assert!(page_ref.is_loaned());
                debug_assert!(page_ref.is_loan_cancelled());
                debug_assert!(page_ref.is_free_loaned());
                // Already not in free_loaned_list_ (because loan_cancelled
                // already).
                debug_assert!(!(*page_ref.queue_node.get()).in_container());

                page_ref.clear_is_loaned();
                page_ref.clear_is_loan_cancelled();
                // Transition directly from `FREE_LOANED` to `ALLOC` under both locks (when this
                // page was made `FREE_LOANED`, all pmm checker filling and ASAN poisoning were
                // already performed).
                ltracef!(
                    "unloaning page {:p}, pa {:#x}, prev state {:?}\n",
                    page_ptr,
                    page_ref.paddr().0,
                    page_ref.state()
                );
                asan_unpoison_page(page_ref);
                page_ref.set_state_from(VmPageState::FREE_LOANED, VmPageState::ALLOC);
                (*page_ref.state_union.get()).alloc.owner = core::ptr::null_mut();

                self.decrement_loan_cancelled_count_locked(loaned_token, 1);
                self.decrement_loaned_count_locked(loaned_token, 1);
            }
        }

        if free_list_had_fill_pattern {
            // SAFETY: page is a valid VmPagePtr.
            unsafe {
                self.checker().assert_pattern(page);
            }
        }
    }

    /// Allocates a single page from the loaned pages list. The allocated page will always have
    /// is_loaned() being true, and must be returned by either FreeLoanedPage or FreeLoanedList. If
    /// there are not loaned pages available ZX_ERR_UNAVAILABLE is returned, as an absence of loaned
    /// pages does not constitute an out of memory scenario.
    /// The provided callback must transition the page into a state such that it has a valid
    /// backlink, i.e. it is in the OBJECT state with an owner set, prior to returning.
    /// During the execution of the callback the page contents must *not* be modified.
    /// After the callback has returned and the loaned pages lock has been released, this may read
    /// the contents of the page to check the free fill pattern.
    ///
    /// # Safety-usable invariant
    ///
    /// `allocated` is called at most once, and exactly once if this returns `Ok`, on the page that
    /// is then returned. It is called with the loaned pages lock held, by the same acquisition of
    /// that lock that took the page off the free loaned list. The page it is given is a valid
    /// loaned `VmPage` in the `ALLOC` state that is in no list and is owned by this call, which
    /// passes that ownership to `allocated`.
    pub fn alloc_loaned_page<F: FnOnce(VmPagePtr)>(
        &self,
        allocated: F,
    ) -> Result<VmPagePtr, Status> {
        debug_assert!(crate::kernel::thread::current_memory_allocation_state_is_enabled());
        let _preempt_disable = AutoPreemptDisabler::new();
        let free_list_had_fill_pattern;
        let page_ptr: NonNull<VmPage>;

        {
            ksync::lock!(let mut guard = self.loaned_list_lock.lock());
            free_list_had_fill_pattern =
                *self.guard_loaned_list_lock_from_guard(&guard).all_free_pages_filled();
            let token = guard.as_mut().token_mut();

            // SAFETY: token proves the lock guarding this list is held, and the list is a
            // structurally pinned field of the pinned `PmmNode`.
            let free_loaned_list = unsafe { self.free_loaned_list.get_pinned_mut_locked(token) };
            let Some(p) = free_loaned_list.pop_front() else {
                // Does not count as out of memory, so do not report an allocation failure, just
                // tell the caller we are out of resources.
                return Err(Status::NO_RESOURCES);
            };
            page_ptr = p;

            // SAFETY: page_ptr is a valid VmPage in free_loaned_list.
            unsafe {
                self.alloc_loaned_page_helper_locked(page_ptr);
                self.decrement_free_loaned_count_locked(token, 1);
                let page_vm = VmPagePtr::new(page_ptr);
                // Run the callback while still holding the lock.
                allocated(page_vm);
                let page_ref = page_ptr.as_ref();
                // Before we drop the loaned list lock the page is expected to be in the object
                // state with a back pointer.
                debug_assert!(
                    page_ref.state() == VmPageState(page_bindings::vm_page_state::OBJECT)
                        && !page_ref.get_object().is_null()
                );
            }
        }

        let vmp = VmPagePtr::new(page_ptr);
        if free_list_had_fill_pattern {
            // SAFETY: vmp is a valid VmPagePtr.
            unsafe {
                self.checker().assert_pattern(vmp);
            }
        }

        Ok(vmp)
    }

    /// Begins freeing a loaned page that was previously allocated by
    /// `PmmNode::alloc_loaned_page` by moving into a holding object. It is an error to attempt to
    /// free a non loaned page. When this method is called the |page| must have a valid backlink
    /// (i.e. be in the OBJECT state with an owner set). This backlink should be removed by the
    /// |release_page| callback, which is invoked under the loaned pages lock, prior to transition
    /// the page into the holding state. The caller *must*, at some point in the future, complete
    /// the page freeing process by passing the provided |flph| into a |FinishFreeLoanedPages|
    /// call.
    ///
    /// # Safety
    ///
    /// * Caller guarantees that `page` is valid, loaned, in `VmPageState::OBJECT`, and owned by
    ///   them.
    /// * `release_page` must leave `page` in `VmPageState::OBJECT` and must not access `flph`
    ///   reentrantly.
    /// * `flph` must not have already been passed to `finish_free_loaned_pages`, and the caller
    ///   must complete freeing by calling `finish_free_loaned_pages` on `flph` before `flph` is
    ///   dropped.
    /// * No `&mut FreeLoanedPagesHolder` may be created between the first `begin_free_loaned_*`
    ///   call and the completion of `finish_free_loaned_pages` (see `FreeLoanedPagesHolder`'s
    ///   `# Invariants`).
    pub unsafe fn begin_free_loaned_page<F: FnOnce(VmPagePtr)>(
        &self,
        page: VmPagePtr,
        release_page: F,
        flph: Pin<&FreeLoanedPagesHolder>,
    ) {
        let _preempt_disable = AutoPreemptDisabler::new();
        debug_assert!(unsafe { page.is_loaned() });
        let page_ptr = page.as_non_null();
        // SAFETY: caller guarantees page is valid and owned by them.
        unsafe {
            let page_ref = page_ptr.as_ref();
            // On entry we require that the page has a valid backlink.
            debug_assert!(
                page_ref.state() == VmPageState(page_bindings::vm_page_state::OBJECT)
                    && !page_ref.get_object().is_null()
            );
        }

        ksync::lock!(let guard = self.loaned_list_lock.lock());
        let _token = guard.token();

        release_page(page);

        // SAFETY: Per `# Safety`, `page` is valid, owned by us, and still in `VmPageState::OBJECT`
        // after `release_page`. `flph` is `!Sync` and `release_page` does not reenter it, so this
        // thread has exclusive access to `flph.used` and `flph.pages` under `loaned_list_lock`
        // with no other reference to `flph.pages` live.
        unsafe {
            let p = page_ptr.as_ref();
            // pages freed individually shouldn't be in a queue.
            debug_assert!(!(*p.queue_node.get()).in_container());
            debug_assert!(!flph.used.get());
            p.set_state_from(VmPageState::OBJECT, VmPageState::ALLOC);
            (*p.state_union.get()).alloc.owner = flph.owner_ptr();
            flph.pages_pinned_mut().push_front_raw(page_ptr);
        }
    }

    /// Completes the freeing of any loaned pages in |flph|, after which |flph| is allowed to be
    /// destructed. Once this method is called on a given |flph| that object is effectively 'dead'
    /// and is not allowed to be passed to any PmmNode methods.
    pub fn finish_free_loaned_pages(&self, flph: Pin<&FreeLoanedPagesHolder>) {
        // SAFETY: `flph` is `!Sync`, this function runs no caller callbacks, and `with_loaned_page`
        // only accesses `flph.waiters`, so this thread has exclusive read access to `flph.pages`.
        let pages_ref = unsafe { &*flph.pages.get() };
        if pages_ref.is_empty() {
            return;
        }

        let fill = self.is_free_fill_enabled_racy();
        if fill {
            for page in pages_ref.iter() {
                let vmp = VmPagePtr::new(NonNull::from(page));
                // SAFETY: valid page in flph.
                unsafe {
                    self.checker().fill_pattern(vmp);
                }
            }
        }

        let _preempt_disable = AutoPreemptDisabler::new();
        ksync::lock!(let mut guard = self.loaned_list_lock.lock());
        let token = guard.as_mut().token_mut();
        let expected_owner = flph.owner_ptr();
        debug_assert!(!flph.used.get());
        flph.used.set(true);

        // Why default and not "yes"?  The primary reason to delay reuse is to mitigate "bad DMA"
        // involving previously pinned pages.  Because the pages we're about to free had been on
        // loan and because we do not pin loaned pages (see
        // `VmCowPages::replace_pages_with_non_loaned_locked`) we have no reason to delay their
        // reuse.
        let delay_reuse = PmmOptDelayReuse::Default;

        // SAFETY: `flph` is `!Sync` and `loaned_list_lock` is held, so this thread has exclusive
        // access to `flph.pages`, and `pages_ref` is no longer used.
        let pages = unsafe { flph.pages_pinned_mut() };
        let mut state_batch =
            VmPage::batch_set_state_from(VmPageState::ALLOC, VmPageState::FREE_LOANED);
        // SAFETY: `token` proves `self.loaned_list_lock` is held. By `FreeLoanedPagesHolder`'s
        // `# Invariants`, every page in `flph.pages` is a valid, loaned `VmPage` in `ALLOC` state
        // owned by `flph`, and `state_batch` transitions each yielded page from `ALLOC` to
        // `FREE_LOANED`.
        unsafe {
            self.free_loaned_list_locked(
                token,
                pages,
                fill,
                delay_reuse,
                |page| {
                    debug_assert!(page.state() == VmPageState::ALLOC);
                    debug_assert!((*page.state_union.get()).alloc.owner == expected_owner);
                    (*page.state_union.get()).alloc.owner = core::ptr::null_mut();
                },
                |p| {
                    state_batch.set_state(p);
                },
            );
        }
        state_batch.flush();

        // With the pager owners all cleared, no more waiters can come along so we can wake all the
        // existing ones up.
        // SAFETY: `loaned_list_lock` is held and every `alloc.owner` pointer to `flph` was cleared
        // above, so no other thread can access `flph.waiters`.
        let waiters = unsafe { &mut *flph.waiters.get() };
        while let Some(waiter_ptr) = waiters.pop_front() {
            // SAFETY: waiter_ptr is a valid FreeLoanedPagesHolderWaiter on waiter thread stack.
            unsafe {
                (*waiter_ptr).event.signal();
            }
        }
    }

    /// Add new pages to the free queue. Used when bootstrapping a PmmArena.
    ///
    /// # Safety
    ///
    /// Caller guarantees that all pages in |list| are valid and owned by them.
    pub unsafe fn add_free_pages(&self, mut list: Pin<&mut VmPageDoublyLinkedList>) {
        ltracef!("list {:p}\n", list.as_ref().get_ref() as *const _);

        // SAFETY: called at boot time as arenas are brought online, no locks are acquired
        let mut token = unsafe { LockToken::new() };

        let mut free_count = 0u64;
        while let Some(page) = list.as_mut().pop_front() {
            // SAFETY: `page` comes from valid VmPage array.
            unsafe {
                debug_assert!(!page.as_ref().is_loaned());
                debug_assert!(!page.as_ref().is_loan_cancelled());
                debug_assert!(page.as_ref().is_free());
                self.free_list.get_pinned_mut_locked(&mut token).push_back_raw(page);
            }
            free_count += 1;
        }
        // SAFETY: called at boot time as arenas are brought online.
        unsafe { self.free_count.get(&token) }.fetch_add(free_count, Ordering::Relaxed);
        assert!(unsafe { self.free_count.get(&token) }.load(Ordering::Relaxed) != 0);
        self.may_allocate_evt.signal();

        ltracef!(
            "free count now {}\n",
            unsafe { self.free_count.get(&token) }.load(Ordering::Relaxed)
        );
    }

    /// Retrieve access to the page queues.
    #[inline]
    pub fn page_queues(&self) -> &PageQueues {
        // SAFETY: page_queues is valid for the lifetime of PmmNode.
        unsafe { &*self.page_queues.get() }
    }

    fn free_list_locked(
        &self,
        token: &mut LockToken<'_, PmmNodeLockClass>,
        list: Pin<&mut VmPageDoublyLinkedList>,
        already_filled: bool,
        delay_reuse: PmmOptDelayReuse,
    ) {
        // Because `self.lock` is held for the entire loop (and `enable_free_page_filling` acquires
        // `self.lock` before setting `free_fill_enabled`), we can check `free_fill_enabled` once
        // outside the loop.
        // SAFETY: `token` proves `self.lock` is currently held.
        let needs_fill = !already_filled
            && unsafe { self.guard_lock(token) }.free_fill_enabled().load(Ordering::Relaxed);
        let count = {
            let mut state_batch = VmPage::batch_set_state(VmPageState::FREE);
            for page in list.iter() {
                let page_ptr = NonNull::from(page);
                debug_assert!(!page.is_loaned());
                // SAFETY: `page_ptr` is valid, `token` proves `self.lock` is held, we own `page`,
                // and `state_batch` transitions `p` (`&*page_ptr`) to `FREE`.
                unsafe {
                    self.free_page_helper_locked(page_ptr, needs_fill, |p| {
                        state_batch.set_state(p);
                    });
                }
            }
            state_batch.flush() as u64
        };

        // SAFETY: token proves the lock guarding this list is held, and the list is a
        // structurally pinned field of the pinned `PmmNode`.
        unsafe {
            return_pages_to_free_list(
                self.free_list.get_pinned_mut_locked(token),
                list,
                delay_reuse,
            );
        }

        self.increment_free_count_locked(token, count);
    }

    /// Calls the provided function, passing |page| back into it, serialized with any other calls to
    /// |alloc_loaned_page|, |begin_free_loaned_page| and |finish_free_loaned_pages|. This allows
    /// caller to know that while the |with_page| callback is running there are no in progress calls
    /// to these methods, and that the page is not presently in holding object, i.e. it is either
    /// fully owned by the PmmNode, or fully owned by an object.
    pub fn with_loaned_page<F: FnOnce(VmPagePtr)>(&self, page: VmPagePtr, with_page: F) {
        // Technically users could race with |with_loaned_page| and re-allocate the page after it
        // gets migrated to the PmmNode, and then place it back in a new FLPH before a stable state
        // can be observed. Such behavior almost certainly represents a kernel bug, so if we detect
        // multiple iterations to track the page down we generate a warning.
        let mut iterations: u32 = 0;
        loop {
            // Intentionally allocate a new waiter every iteration so that its destructor can detect
            // if it has been left in a list incorrectly between iterations.
            pin_init::stack_pin_init!(let waiter = pin_init::pin_init!(FreeLoanedPagesHolderWaiter {
                node: SinglyLinkedListNode::new(),
                event <- Event::init_unsignaled(),
            }));
            {
                let _preempt_disable = AutoPreemptDisabler::new();
                ksync::lock!(let guard = self.loaned_list_lock.lock());
                unsafe {
                    debug_assert!(page.is_loaned());
                    if page.state() != VmPageState(page_bindings::vm_page_state::ALLOC)
                        || (*page.as_ref().state_union.get()).alloc.owner.is_null()
                    {
                        with_page(page);
                        return;
                    }
                    let flph_ptr = (*page.as_ref().state_union.get())
                        .alloc
                        .owner
                        .cast::<FreeLoanedPagesHolder>();
                    // SAFETY: `flph_ptr` is non-null (checked above) and points to a live, pinned
                    // `FreeLoanedPagesHolder` derived from `Pin<&FreeLoanedPagesHolder>` (with
                    // `UnsafeCell` write provenance). `loaned_list_lock` is held, guarding
                    // `waiters`, and no `&mut FreeLoanedPagesHolder` exists while `alloc.owner` is
                    // non-null (see `FreeLoanedPagesHolder`'s `# Invariants`).
                    let waiters_ptr = UnsafeCell::raw_get(&raw const (*flph_ptr).waiters);
                    (*waiters_ptr).push_front_raw(waiter.as_ref().get_ref()
                        as *const FreeLoanedPagesHolderWaiter
                        as *mut FreeLoanedPagesHolderWaiter);
                }
                // After placing waiter in the list and dropping the loaned_list_lock_ we must not
                // manipulate the intrusive list node in the Waiter, as it is now owned by the FLPH.
            }
            if iterations > 0 {
                kprint::kprintln!(
                    "WARNING: Required multiple attempts {iterations} to track down loaned page \
                     {:p}",
                    page.as_raw()
                );
            }

            // Now that the lock is dropped, wait on the event.
            let _ = waiter.event.wait_infinite();

            // Grab the loaned_list_lock to ensure that the finished_loaned_free_pages path has
            // finished holding any reference to our event.
            ksync::lock!(let guard = self.loaned_list_lock.lock());

            iterations = iterations.wrapping_add(1);
        }
    }

    /// Begins freeing multiple pages that were allocated by |alloc_loaned_page| by moving into a
    /// holding object. It is an error to attempt to free any non loaned pages. When this method is
    /// called all pages in the array must have a valid backlink (i.e. be in the OBJECT state with
    /// an owner set), and the |release_list| method must remove the backlink from all pages, and
    /// place them in the provided list in the same order.
    /// The caller *must*, at some point in the future, complete the page freeing process by passing
    /// the provided |flph| into a |finish_free_loaned_pages| call.
    ///
    /// # Safety
    ///
    /// * Caller guarantees that all `pages` are distinct, valid, loaned, in `VmPageState::OBJECT`,
    ///   and owned by them.
    /// * `release_list` must leave every page in `VmPageState::OBJECT`, populate `free_list`
    ///   exclusively with those distinct pages from `pages`, and must not access `flph`
    ///   reentrantly.
    /// * `flph` must not have already been passed to `finish_free_loaned_pages`, and if `pages` is
    ///   non-empty, the caller must complete freeing by calling `finish_free_loaned_pages` on
    ///   `flph` before `flph` is dropped.
    /// * No `&mut FreeLoanedPagesHolder` may be created between the first `begin_free_loaned_*`
    ///   call and the completion of `finish_free_loaned_pages` (see `FreeLoanedPagesHolder`'s
    ///   `# Invariants`).
    pub unsafe fn begin_free_loaned_array<
        F: FnOnce(&[VmPagePtr], Pin<&mut VmPageDoublyLinkedList>),
    >(
        &self,
        pages: &[VmPagePtr],
        release_list: F,
        flph: Pin<&FreeLoanedPagesHolder>,
    ) {
        let _preempt_disable = AutoPreemptDisabler::new();
        // On entry we expect all pages to have a backlink.
        for p in pages {
            // SAFETY: valid pages slice.
            unsafe {
                let page_ref = &*p.as_raw();
                debug_assert!(
                    page_ref.state() == VmPageState(page_bindings::vm_page_state::OBJECT)
                        && !page_ref.get_object().is_null()
                );
            }
        }

        ksync::lock!(let guard = self.loaned_list_lock.lock());
        let _token = guard.token();
        debug_assert!(!flph.used.get());

        pin_init::stack_pin_init!(let free_list = DoublyLinkedList::<NonNull<VmPage>>::new());
        release_list(pages, free_list.as_mut());

        // Validate that the callback populated the free list correctly.
        let mut expected = 0usize;
        let owner_ptr = flph.owner_ptr();
        let mut state_batch = VmPage::batch_set_state_from(VmPageState::OBJECT, VmPageState::ALLOC);
        for p in free_list.iter() {
            // SAFETY: Per `# Safety`, `free_list` contains only the distinct, caller-owned pages
            // from `pages`, still in `VmPageState::OBJECT`, and we hold `loaned_list_lock`.
            unsafe {
                state_batch.set_state(p);
                (*p.state_union.get()).alloc.owner = owner_ptr;
            }
            debug_assert!(pages[expected].as_non_null() == NonNull::from(p));
            expected += 1;
        }
        state_batch.flush();
        debug_assert!(expected == pages.len());

        // SAFETY: `flph` is `!Sync`, `loaned_list_lock` is held, and `release_list` does not
        // reenter `flph`, so this thread has exclusive access to `flph.pages` with no other
        // reference to it live.
        unsafe { flph.pages_pinned_mut() }.cursor_front_mut().splice(free_list.as_mut());
    }

    /// Frees all loaned pages in `list` back to `self.free_loaned_list` (dropping any
    /// loan-cancelled pages from `list` after transitioning them to `FREE_LOANED`).
    ///
    /// # Safety
    ///
    /// * `token` must prove that `self.loaned_list_lock` is currently held.
    /// * Every page in `list` must be a valid, loaned, non-`FREE` [`VmPage`] owned by the caller.
    /// * `validator` must preserve ownership and validity of each page in `list`.
    /// * `set_state` is called exactly once per page in `list`, immediately after `validator`,
    ///   with that page's `&VmPage`, and must transition the page to `VmPageState::FREE_LOANED`.
    unsafe fn free_loaned_list_locked<F: FnMut(&VmPage), S: FnMut(&VmPage)>(
        &self,
        token: &mut LockToken<'_, PmmNodeLoanedListLockClass>,
        mut list: Pin<&mut VmPageDoublyLinkedList>,
        already_filled: bool,
        delay_reuse: PmmOptDelayReuse,
        mut validator: F,
        mut set_state: S,
    ) {
        // Because `self.loaned_list_lock` is held for the entire loop (and
        // `enable_free_page_filling` acquires both locks before setting `free_fill_enabled`), we
        // can check `free_fill_enabled` once outside the loop.
        // SAFETY: Per `# Safety`, `token` proves `self.loaned_list_lock` is currently held.
        let needs_fill = !already_filled
            && unsafe { self.guard_loaned_list_lock(token) }
                .free_fill_enabled()
                .load(Ordering::Relaxed);
        let mut count = 0u64;
        let mut cursor = list.as_mut().cursor_front_mut();
        while let Some(page) = cursor.get() {
            let page_ptr = NonNull::from(page);
            validator(page);
            // SAFETY: Per `# Safety`, `token` proves `self.loaned_list_lock` is held, `page_ptr`
            // is a valid loaned `VmPage` owned by us, and `set_state` transitions `&*page_ptr` to
            // `FREE_LOANED`.
            unsafe {
                debug_assert!(page.is_loaned());
                self.free_loaned_page_helper_locked(page_ptr, needs_fill, &mut set_state);
                if page.is_loan_cancelled() {
                    // Loaned cancelled pages do not go back on the free list.
                    cursor.erase();
                } else {
                    count += 1;
                    cursor.move_next();
                }
            }
        }

        // SAFETY: token proves the lock guarding this list is held, and the list is a
        // structurally pinned field of the pinned `PmmNode`.
        unsafe {
            return_pages_to_free_list(
                self.free_loaned_list.get_pinned_mut_locked(token),
                list,
                delay_reuse,
            );
        }

        self.increment_free_loaned_count_locked(token, count);
    }

    /// Unwires a page that was previously in WIRED state.
    pub fn unwire_page(&self, page: VmPagePtr) {
        ksync::lock!(let mut guard = self.lock.lock());
        let token = guard.as_mut().token_mut();
        // SAFETY: page is a valid VmPagePtr.
        unsafe {
            let page_ref = &*page.as_raw();
            assert_eq!(page_ref.state(), VmPageState(page_bindings::vm_page_state::WIRED));
            if (*page_ref.queue_node.get()).in_container() {
                self.phys_handoff_vmo_list.get_pinned_mut_locked(token).erase(page_ref);
            }
            page_ref.set_state_from(VmPageState::WIRED, VmPageState::ALLOC);
        }
    }

    /// Returns the number of active arenas.
    pub fn num_arenas(&self) -> usize {
        self.active_arenas().len()
    }

    /// Fills |buffer| with PmmArenaInfo objects starting at |offset| arena, ordered by base
    /// address. For example, passing an |offset| of 1 would skip the 1st arena.
    ///
    /// Returns OUT_OF_RANGE if |offset| would yield an invalid range or |buffer| is too large.
    pub fn get_arena_info<'a>(
        &self,
        offset: usize,
        buffer: &'a mut [MaybeUninit<PmmArenaInfo>],
    ) -> Result<&'a mut [PmmArenaInfo], Status> {
        let active = self.active_arenas();
        let active_len = active.len();

        if buffer.is_empty() || offset >= active_len || buffer.len() > active_len - offset {
            return Err(Status::OUT_OF_RANGE);
        }

        // Skip the first |offset| elements and copy the next elements.
        for off in 0..buffer.len() {
            unsafe {
                buffer[off].as_mut_ptr().write(active[off + offset].info().clone());
            }
        }
        // SAFETY: we have fully initialized the buffer.
        unsafe { Ok(buffer.assume_init_mut()) }
    }

    /// Prints free megabytes to stdout.
    pub fn dump_free(&self) {
        const MB: u64 = 1024 * 1024;
        let megabytes_free = self.count_free_pages() * (page::SIZE as u64) / MB;
        kprint::kprintln!(" {} free MBs", megabytes_free);
    }

    /// Dumps arena and page state diagnostics.
    pub fn dump(&self, is_panic: bool) {
        // No lock analysis here, as we want to just go for it in the panic case without the lock.
        let dump_inner = |token: &LockToken<'_, PmmNodeLockClass>| {
            // SAFETY: token proves lock is held or synthesized in panic.
            let free_count = unsafe { self.free_count.get(token) }.load(Ordering::Relaxed);
            let loaned_token = unsafe { LockToken::new() };
            let free_loaned_count =
                unsafe { self.free_loaned_count.get(&loaned_token) }.load(Ordering::Relaxed);
            let total_size = self.count_total_bytes();
            kprint::kprintln!(
                "pmm node {:p}: free_count {} ({} bytes), free_loaned_count: {} ({} bytes), total \
                 size {}\n",
                self as *const _,
                free_count,
                free_count * (page::SIZE as u64),
                free_loaned_count,
                free_loaned_count * (page::SIZE as u64),
                total_size
            );
            let mut count_sum = PmmStateCount::default();
            for a in self.active_arenas() {
                a.dump(false, false, Some(&mut count_sum));
            }
            kprint::kprintln!("Totals\n");
            print_page_state_counts(&count_sum);
        };

        if is_panic {
            // SAFETY: In panic context, synthesize lock token.
            let token = unsafe { LockToken::new() };
            dump_inner(&token);
        } else {
            ksync::lock!(let guard = self.lock.lock());
            let token = guard.token();
            dump_inner(token);
        }
    }

    /// Returns the raw pointer to any page compression instance.
    fn page_compression_ptr(&self) -> Option<NonNull<VmCompression>> {
        ksync::lock!(let guard = self.lock_compression_lock());
        guard.page_compression().as_ref().map(|ptr| {
            // Return the `RefPtr` pointer directly rather than round-tripping through
            // `&VmCompression` so callers (such as FFI) retain full provenance.
            // SAFETY: `RefPtr` wraps a `NonNull<VmCompression>`, so `as_ptr` is always non-null.
            unsafe { NonNull::new_unchecked(fbl::RefPtr::as_ptr(ptr).cast_mut()) }
        })
    }

    /// Retrieve any page compression instance. If this returns non-null then it's return value will
    /// not change and the result can be cached.
    pub fn get_page_compression(&self) -> Option<&VmCompression> {
        // SAFETY: Once `page_compression` is set to `Some` in `set_page_compression`, it is never
        // modified or cleared for the lifetime of `self`, and `RefPtr<VmCompression>` only permits
        // shared access.
        self.page_compression_ptr().map(|ptr| unsafe { ptr.as_ref() })
    }

    /// Set the page compression instance. Returns an error if one has already been set.
    pub fn set_page_compression(
        &self,
        compression: fbl::RefPtr<VmCompression>,
    ) -> Result<(), Status> {
        ksync::lock!(let mut guard = self.compression_lock.lock());
        let token = guard.as_mut().token_mut();
        // SAFETY: token proves lock is held.
        unsafe {
            if self.page_compression.get(token).is_some() {
                return Err(Status::ALREADY_EXISTS);
            }
            *self.page_compression.get_mut(token) = Some(compression);
        }
        Ok(())
    }

    /// Returns a reference to the evictor.
    #[inline]
    pub fn evictor(&self) -> &Evictor {
        // SAFETY: evictor is valid for the lifetime of PmmNode.
        unsafe { &*self.evictor.get() }
    }

    /// Returns a reference to the free fill checker.
    pub fn checker(&self) -> &PmmChecker {
        // SAFETY: checker is valid for the lifetime of PmmNode. The only `&mut` to checker is
        // formed in `enable_free_page_filling`, which holds both locks and runs before the
        // checker is published to lockless readers through free_fill_enabled.
        unsafe { &*self.checker.get() }
    }

    /// Returns the global failed allocation count across all CPUs.
    pub fn get_alloc_failed_count() -> i64 {
        PMM_ALLOC_FAILED.sum_across_all_cpus()
    }

    /// If randomly waiting on allocations is enabled, this re-seeds from the global prng, otherwise
    /// it does nothing.
    pub fn seed_random_should_wait(&self) {
        if cfg!(debug_assertions) {
            ksync::lock!(let mut guard = self.lock.lock());
            let token = guard.as_mut().token_mut();
            let mut seed = [0u8; core::mem::size_of::<usize>()];
            global_prng::draw(&mut seed);
            // SAFETY: `token` belongs to `self.lock`, which guards `random_should_wait_seed`.
            *unsafe { self.random_should_wait_seed.get_mut(token) } = usize::from_ne_bytes(seed);
        }
    }

    /// Synchronously walk the PMM's free list (and free loaned list) and validate each page.  This
    /// is an incredibly expensive operation and should only be used for debugging purposes.
    pub fn check_all_free_pages(&self) {
        // Require both locks so we can process both of the free lists. This is an infrequent manual
        // operation and does not need to be optimized to avoid holding both locks at once.
        ksync::lock!(let mut loaned_guard = self.loaned_list_lock.lock());
        let loaned_token = loaned_guard.as_mut().token_mut();
        ksync::lock!(let mut free_guard = self.lock.lock());
        let free_token = free_guard.as_mut().token_mut();

        // SAFETY: `arm` is only called with both locks held, which are held here.
        if !unsafe { self.checker().is_armed() } {
            return;
        }

        let mut free_page_count = 0u64;
        let mut free_loaned_page_count = 0u64;

        dprintf!(INFO, "PMM: checking free list...\n");
        // SAFETY: free_token proves lock is held.
        let free_list = unsafe { self.free_list.get_mut(free_token) };
        for page in free_list.iter() {
            let vmp = VmPagePtr::new(NonNull::from(page));
            // SAFETY: page in free_list is valid, and both locks are held so `arm` cannot be
            // called concurrently.
            unsafe {
                self.checker().assert_pattern(vmp);
            }
            free_page_count += 1;
        }
        dprintf!(INFO, "PMM: done checking free list\n");

        dprintf!(INFO, "PMM: checking free loaned list...\n");
        // SAFETY: loaned_token proves lock is held.
        let free_loaned_list = unsafe { self.free_loaned_list.get_mut(loaned_token) };
        for page in free_loaned_list.iter() {
            let vmp = VmPagePtr::new(NonNull::from(page));
            // SAFETY: page in free_loaned_list is valid, and both locks are held so `arm` cannot
            // be called concurrently.
            unsafe {
                self.checker().assert_pattern(vmp);
            }
            free_loaned_page_count += 1;
        }
        dprintf!(INFO, "PMM: done checking free loaned list\n");

        // SAFETY: free_token proves lock is held.
        assert_eq!(
            free_page_count,
            unsafe { self.free_count.get(free_token) }.load(Ordering::Relaxed)
        );
        assert_eq!(
            free_loaned_page_count,
            unsafe { self.free_loaned_count.get(loaned_token) }.load(Ordering::Relaxed)
        );
    }

    /// Synchronously walk the PMM's free list (and free loaned list) and poison each page.
    #[cfg(sanitize = "address")]
    pub fn poison_all_free_pages(&self) {
        // Require both locks so we can process both of the free lists. This is an infrequent manual
        // operation and does not need to be optimized to avoid holding both locks at once.
        ksync::lock!(let mut loaned_guard = self.loaned_list_lock.lock());
        let loaned_token = loaned_guard.as_mut().token_mut();
        ksync::lock!(let mut free_guard = self.lock.lock());
        let free_token = free_guard.as_mut().token_mut();

        // SAFETY: free_token proves lock is held.
        let free_list = unsafe { self.free_list.get_mut(free_token) };
        for page in free_list.iter() {
            // SAFETY: Every page on `free_list` is a valid PMM arena page mapped in the physmap
            // and backed by writable KASAN shadow memory, and `ASAN_PMM_FREE_MAGIC` is a valid
            // KASAN poison value.
            unsafe {
                asan_poison_page(page, ASAN_PMM_FREE_MAGIC);
            }
        }
        // SAFETY: loaned_token proves lock is held.
        let free_loaned_list = unsafe { self.free_loaned_list.get_mut(loaned_token) };
        for page in free_loaned_list.iter() {
            // SAFETY: Every page on `free_loaned_list` is a valid PMM arena page mapped in the
            // physmap and backed by writable KASAN shadow memory, and `ASAN_PMM_FREE_MAGIC` is a
            // valid KASAN poison value.
            unsafe {
                asan_poison_page(page, ASAN_PMM_FREE_MAGIC);
            }
        }
    }

    /// This method is racy as it allows us to read free_fill_enabled without holding the lock. If
    /// we receive a value of 'true', then as there is no mechanism to re-set it to false, we
    /// know it is still true. If we receive the value of 'false', then it could still become
    /// 'true' later. The intent of this method is to allow for filling the free pattern outside
    /// of the lock in most cases, and in the unlikely event of a race during the checker being
    /// armed, the pattern can resort to being filled inside the lock.
    fn is_free_fill_enabled_racy(&self) -> bool {
        // Read with acquire semantics to ensure that any modifications to checker are visible
        // before changes to free_fill_enabled. See `enable_free_page_filling` for where the
        // release is performed.
        // SAFETY: `free_fill_enabled` is an `AtomicBool` specifically intended to be read racily
        // outside the lock with Acquire ordering.
        let token = unsafe { LockToken::<PmmNodeLockClass>::new() };
        unsafe { self.free_fill_enabled.get(&token) }.load(Ordering::Acquire)
    }

    fn should_delay_allocation_locked(&self, token: &mut LockToken<'_, PmmNodeLockClass>) -> bool {
        // SAFETY: token proves lock is held.
        unsafe {
            if *self.should_wait.get(token) == ShouldWaitState::UntilReset {
                return true;
            }
            if *self.should_wait.get(token) == ShouldWaitState::Never {
                return false;
            }
        }
        // See pmm_check_alloc_random_should_wait in pmm.rs for an assertion that random should wait
        // is only enabled if debug_assertions.
        if cfg!(debug_assertions) && BootOptions::get().pmm_alloc_random_should_wait {
            // SAFETY: token proves lock is held.
            let seed = unsafe { self.random_should_wait_seed.get_mut(token) };
            // SAFETY: rand_r takes a valid pointer.
            let val = unsafe { rand_r((seed as *mut usize).cast()) };
            if val < (RAND_MAX / 10) {
                return true;
            }
        }
        false
    }

    /// This method should be called when the PMM fails to allocate in a user-visible way and will
    /// (optionally) trigger an asynchronous OOM response.
    fn report_alloc_failure_locked(
        &self,
        token: &mut LockToken<'_, PmmNodeLockClass>,
        failure: AllocFailure,
    ) {
        PMM_ALLOC_FAILED.add(1);

        // Update before signaling the MemoryWatchdog to ensure it observes the update.
        //
        // |alloc_failed_no_mem| latches so only need to invoke the callback once.  We could call it
        // on every failure, but that's wasteful and we don't want to spam any underlying Event (or
        // the thread lock or the MemoryWatchdog).
        let first_time = !self.alloc_failed_no_mem.swap(true, Ordering::Relaxed);
        if first_time {
            let mut first = failure;
            // Record the free_count_ only for non-Pmm types. For PMM alloc failures, we know
            // exactly what the free count was at the time, because we use that to determine whether
            // the allocation should fail.
            if failure.r#type != AllocFailureType::Pmm {
                // SAFETY: token proves lock is held.
                first.free_count = unsafe { self.free_count.get(token) }.load(Ordering::Relaxed);
            }
            // SAFETY: token proves lock is held.
            unsafe {
                *self.first_alloc_failure.get_mut(token) = first;
            }
        }
        // SAFETY: token proves lock is held.
        if first_time && unsafe { !self.mem_signal.get(token).is_null() } {
            self.signal_free_memory_change_locked(token);
        }
    }

    fn signal_free_memory_change_locked(&self, token: &mut LockToken<'_, PmmNodeLockClass>) {
        // SAFETY: token proves lock is held.
        let event_ptr = unsafe { *self.mem_signal.get(token) };
        debug_assert!(!event_ptr.is_null());
        // SAFETY: event_ptr was set by caller and is non-null.
        unsafe {
            (*event_ptr).signal();
            *self.mem_signal.get_mut(token) = core::ptr::null_mut();
        }
    }

    fn trip_free_pages_level_locked(&self, token: &mut LockToken<'_, PmmNodeLockClass>) {
        // SAFETY: token proves lock is held.
        unsafe {
            if *self.should_wait.get(token) == ShouldWaitState::OnceLevelTripped {
                *self.should_wait.get_mut(token) = ShouldWaitState::UntilReset;
                let _ = self.may_allocate_evt.unsignal();
            }
        }
    }

    fn increment_free_count_locked(&self, token: &mut LockToken<'_, PmmNodeLockClass>, count: u64) {
        // SAFETY: token proves lock is held.
        let new_free_count = unsafe {
            self.free_count.get(token).fetch_add(count, Ordering::Relaxed);
            self.free_count.get(token).load(Ordering::Relaxed)
        };
        // SAFETY: token proves lock is held.
        unsafe {
            if !self.mem_signal.get(token).is_null()
                && new_free_count > *self.mem_signal_upper_bound.get(token)
            {
                self.signal_free_memory_change_locked(token);
            }
        }
    }

    fn decrement_free_count_locked(&self, token: &mut LockToken<'_, PmmNodeLockClass>, count: u64) {
        // SAFETY: token proves lock is held.
        let new_free_count = unsafe {
            debug_assert!(self.free_count.get(token).load(Ordering::Relaxed) >= count);
            self.free_count.get(token).fetch_sub(count, Ordering::Relaxed);
            self.free_count.get(token).load(Ordering::Relaxed)
        };
        // SAFETY: token proves lock is held.
        unsafe {
            if *self.should_wait.get(token) == ShouldWaitState::OnceLevelTripped
                && new_free_count < *self.should_wait_free_pages_level.get(token)
            {
                self.trip_free_pages_level_locked(token);
            }
            if !self.mem_signal.get(token).is_null()
                && new_free_count < *self.mem_signal_lower_bound.get(token)
            {
                self.signal_free_memory_change_locked(token);
            }
        }
    }

    fn increment_free_loaned_count_locked(
        &self,
        token: &mut LockToken<'_, PmmNodeLoanedListLockClass>,
        count: u64,
    ) {
        unsafe { self.free_loaned_count.get(token) }.fetch_add(count, Ordering::Relaxed);
    }

    fn decrement_free_loaned_count_locked(
        &self,
        token: &mut LockToken<'_, PmmNodeLoanedListLockClass>,
        count: u64,
    ) {
        debug_assert!(
            unsafe { self.free_loaned_count.get(token) }.load(Ordering::Relaxed) >= count
        );
        unsafe { self.free_loaned_count.get(token) }.fetch_sub(count, Ordering::Relaxed);
    }

    fn increment_loaned_count_locked(
        &self,
        token: &mut LockToken<'_, PmmNodeLoanedListLockClass>,
        count: u64,
    ) {
        unsafe { self.loaned_count.get(token) }.fetch_add(count, Ordering::Relaxed);
    }

    fn decrement_loaned_count_locked(
        &self,
        token: &mut LockToken<'_, PmmNodeLoanedListLockClass>,
        count: u64,
    ) {
        debug_assert!(unsafe { self.loaned_count.get(token) }.load(Ordering::Relaxed) >= count);
        unsafe { self.loaned_count.get(token) }.fetch_sub(count, Ordering::Relaxed);
    }

    fn increment_loan_cancelled_count_locked(
        &self,
        token: &mut LockToken<'_, PmmNodeLoanedListLockClass>,
        count: u64,
    ) {
        unsafe { self.loan_cancelled_count.get(token) }.fetch_add(count, Ordering::Relaxed);
    }

    fn decrement_loan_cancelled_count_locked(
        &self,
        token: &mut LockToken<'_, PmmNodeLoanedListLockClass>,
        count: u64,
    ) {
        debug_assert!(
            unsafe { self.loan_cancelled_count.get(token) }.load(Ordering::Relaxed) >= count
        );
        unsafe { self.loan_cancelled_count.get(token) }.fetch_sub(count, Ordering::Relaxed);
    }

    /// Completes allocation of a single `FREE`, non-loaned `page` under `self.lock`.
    ///
    /// # Safety
    ///
    /// * `self.lock` must be held, and `page` must point to a valid, non-loaned `VmPage` in
    ///   `VmPageState::FREE` owned by `self`.
    /// * `set_state` is called exactly once with `&*page` and must transition it to
    ///   `VmPageState::ALLOC`.
    #[inline]
    unsafe fn alloc_page_helper_locked(
        &self,
        page: NonNull<VmPage>,
        set_state: impl FnOnce(&VmPage),
    ) {
        // SAFETY: Per `# Safety`, `page` points to a valid `FREE` `VmPage` owned under `self.lock`
        // and `set_state` transitions it to `ALLOC` before we initialize `alloc.owner`.
        unsafe {
            let p = page.as_ref();
            ltracef!(
                "allocating page {:p}, pa {:#x}, prev state {:?}\n",
                page,
                p.paddr().0,
                p.state()
            );
            asan_unpoison_page(p);
            debug_assert!(p.is_free() && !p.is_loaned());
            // Here we transition the page from FREE->ALLOC, completing the transfer of ownership
            // from the PmmNode to the stack. This must be done under lock, and more specifically
            // the same lock acquisition that removes the page from the free list, as both being the
            // free list, or being in the ALLOC state, indicate ownership by the PmmNode.
            set_state(p);
            debug_assert!(p.state() == VmPageState::ALLOC);
            // Used by the FLPH for loaned pages, but cleared here for consistency to ensure no
            // stale pointers that could be accidentally referenced.
            (*p.state_union.get()).alloc.owner = core::ptr::null_mut();
        }
    }

    /// Completes allocation of a single `FREE_LOANED`, loaned `page` under `self.loaned_list_lock`.
    ///
    /// # Safety
    ///
    /// * `self.loaned_list_lock` must be held.
    /// * `page` must point to a valid, loaned `VmPage` in `VmPageState::FREE_LOANED` owned by
    ///   `self`.
    #[inline]
    unsafe fn alloc_loaned_page_helper_locked(&self, page: NonNull<VmPage>) {
        // SAFETY: Per `# Safety`, `page` points to a valid loaned `FREE_LOANED` `VmPage` owned
        // under `self.loaned_list_lock`.
        unsafe {
            let p = page.as_ref();
            ltracef!(
                "allocating loaned page {:p}, pa {:#x}, prev state {:?}\n",
                page,
                p.paddr().0,
                p.state()
            );
            asan_unpoison_page(p);
            debug_assert!(p.is_free_loaned() && p.is_loaned());
            // Here we transition the page from FREE_LOANED->ALLOC, completing the transfer of
            // ownership from the PmmNode to the stack. This must be done under loaned_pages_lock,
            // and more specifically the same loaned_pages_lock acquisition that removes the page
            // from the free list, as both being the free list, or being in the ALLOC state,
            // indicate ownership by the PmmNode.
            p.set_state_from(VmPageState::FREE_LOANED, VmPageState::ALLOC);
            (*p.state_union.get()).alloc.owner = core::ptr::null_mut();
        }
    }

    /// Prepares a single non-loaned `page` to be returned to `self.free_list` under `self.lock`.
    ///
    /// # Safety
    ///
    /// * `self.lock` must be held.
    /// * `page` must point to a valid, non-loaned, non-`FREE`, non-`FREE_LOANED` `VmPage` owned by
    ///   the caller.
    /// * `set_state` is called exactly once with `&*page` and must transition it to
    ///   `VmPageState::FREE`.
    #[inline]
    unsafe fn free_page_helper_locked(
        &self,
        page: NonNull<VmPage>,
        needs_fill: bool,
        set_state: impl FnOnce(&VmPage),
    ) {
        // SAFETY: Per `# Safety`, `page` points to a valid non-loaned `VmPage` owned by the caller
        // under `self.lock`, and `set_state` transitions it to `FREE`.
        unsafe {
            let p = page.as_ref();
            ltracef!("page {:p} state {:?} paddr {:#x}\n", page, p.state(), p.paddr().0);
            #[cfg(debug_assertions)]
            {
                let state = p.state();
                debug_assert!(state != VmPageState::FREE);
                debug_assert!(state != VmPageState::FREE_LOANED);
                debug_assert!(
                    state != VmPageState::OBJECT
                        || (p.get_pin_count() == 0 && p.get_object().is_null())
                );
            }
            // mark it free. This makes the page owned the PmmNode, even though it may not be in any
            // page
            // list, since the page is findable via the arena, and so we must ensure to:
            // 1. Be performing set_state here under the lock
            // 2. Place the page in the free list and cease referring to the page before ever
            //    dropping
            // lock
            set_state(p);
            debug_assert!(p.is_free());
            // This page cannot be loaned.
            debug_assert!(!p.is_loaned());
            // Callers check `is_free_fill_enabled_racy` and fill outside the lock when enabled,
            // then re-check `free_fill_enabled` under `self.lock`. `needs_fill` is only true if
            // free filling was enabled concurrently (or fill state differed under lock), which is
            // rare; since free filling can never be turned back off there is no race in the other
            // direction.
            if needs_fill {
                core::hint::cold_path();
                let vmp = VmPagePtr::new(page);
                self.checker().fill_pattern(vmp);
            }
            asan_poison_page(p, ASAN_PMM_FREE_MAGIC);
        }
    }

    /// Prepares a single loaned `page` to be returned to `self.free_loaned_list` under
    /// `self.loaned_list_lock`.
    ///
    /// # Safety
    ///
    /// * `self.loaned_list_lock` must be held.
    /// * `page` must point to a valid, loaned, non-`FREE` `VmPage` owned by the caller.
    /// * `set_state` is called exactly once with `&*page` and must transition it to
    ///   `VmPageState::FREE_LOANED`.
    #[inline]
    unsafe fn free_loaned_page_helper_locked(
        &self,
        page: NonNull<VmPage>,
        needs_fill: bool,
        set_state: impl FnOnce(&VmPage),
    ) {
        // SAFETY: Per `# Safety`, `page` points to a valid loaned `VmPage` owned by the caller
        // under `self.loaned_list_lock`, and `set_state` transitions it to `FREE_LOANED`.
        unsafe {
            let p = page.as_ref();
            ltracef!("page {:p} state {:?} paddr {:#x}\n", page, p.state(), p.paddr().0);
            #[cfg(debug_assertions)]
            {
                let state = p.state();
                debug_assert!(state != VmPageState::FREE);
                debug_assert!(state != VmPageState::OBJECT || p.get_pin_count() == 0);
                debug_assert!(
                    state != VmPageState::ALLOC || (*p.state_union.get()).alloc.owner.is_null()
                );
            }
            // mark it free. This makes the page owned the PmmNode and even though it may not be in
            // any page list, since the page is findable via the arena we must ensure the following
            // happens:
            // 1. We hold loaned_list_lock preventing pages from transition to/from loaned
            // 2. This page is loaned and hence will not be considered by an arena traversal that
            //    holds lock
            // 3. Perform set_state here under the loaned_list_lock
            // 4. Place the page in the loaned_free_list and cease referring to the page before ever
            //    dropping the loaned_list_lock.
            set_state(p);
            debug_assert!(p.is_free_loaned());
            // Callers check `is_free_fill_enabled_racy` and fill outside the lock when enabled,
            // then re-check `free_fill_enabled` under `self.loaned_list_lock`. `needs_fill` is
            // only true if free filling was enabled concurrently, which is rare; since free
            // filling can never be turned back off there is no race in the other direction.
            if needs_fill {
                core::hint::cold_path();
                let vmp = VmPagePtr::new(page);
                self.checker().fill_pattern(vmp);
            }
            asan_poison_page(p, ASAN_PMM_FREE_MAGIC);
        }
    }
}

// TODO(https://fxbug.dev/549318457): Delete this temporary witness module when we have ported
// PhysHandoff to Rust.
mod witness {

    /// A temporary type witness for normalized range iterators.
    #[derive(Clone)]
    pub struct NormalizedRangesWitness<Ranges> {
        ranges: Ranges,
    }

    impl<Ranges> NormalizedRangesWitness<Ranges>
    where
        Ranges: Iterator<Item = memalloc::Range> + Clone,
    {
        /// # Safety
        ///
        /// `ranges` must yield normalized ranges (sorted, disjoint, and maximally contiguous).
        pub unsafe fn new_unchecked(ranges: Ranges) -> Self {
            Self { ranges }
        }
    }

    impl<Ranges> Iterator for NormalizedRangesWitness<Ranges>
    where
        Ranges: Iterator<Item = memalloc::Range> + Clone,
    {
        type Item = memalloc::Range;

        fn next(&mut self) -> Option<memalloc::Range> {
            self.ranges.next()
        }
    }

    // SAFETY: `NormalizedRangesWitness::new_unchecked` requires the underlying iterator to be
    // normalized.
    unsafe impl<Ranges> memalloc::NormalizedRangeIterator for NormalizedRangesWitness<Ranges> where
        Ranges: Iterator<Item = memalloc::Range> + Clone
    {
    }
}

use witness::*;

/// FFI wrapper for [`PmmNode::paddr_to_page`]; see `PmmNode::PaddrToPage()`.
#[unsafe(no_mangle)]
extern "C" fn rust_pmm_node_paddr_to_page(
    node: &PmmNode,
    addr: zx_paddr_t,
) -> *mut page_bindings::vm_page_t {
    node.paddr_to_page(PAddr(addr)).map_or(core::ptr::null_mut(), VmPagePtr::as_ffi)
}

/// FFI wrapper for [`PmmNode::page_to_index`]; see `PmmNode::PageToIndex()`.
///
/// # Safety
///
/// `page` must be a non-null, valid pointer to a `vm_page_t`.
// This is on the hot path of encoding pages into a `VmPageOrMarker`, so the inline C++
// `PmmNode::PageToIndex()` forces it to be inlined (via LTO) into its callers. `page_to_index` is
// `#[inline(always)]` so that this function contains the whole implementation.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_pmm_node_page_to_index(
    node: &PmmNode,
    page: *const page_bindings::vm_page_t,
) -> u32 {
    debug_assert!(!page.is_null());
    // SAFETY: The caller guarantees `page` is a non-null, valid page.
    node.page_to_index(unsafe { VmPagePtr::from_ffi_unchecked(page.cast_mut()) })
}

/// FFI wrapper for [`PmmNode::index_to_page`]; see `PmmNode::IndexToPage()`.
///
/// # Safety
///
/// `index` must be a non-zero value previously returned by [`rust_pmm_node_page_to_index`].
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_pmm_node_index_to_page(
    node: &PmmNode,
    index: u32,
) -> *mut page_bindings::vm_page_t {
    // SAFETY: The caller guarantees `index` is a non-zero value returned by `page_to_index`.
    unsafe { node.index_to_page(index) }.as_ffi()
}

/// FFI wrapper for [`PmmNode::page_queues`]; see `PmmNode::GetPageQueues()`.
#[unsafe(no_mangle)]
extern "C" fn rust_pmm_node_get_page_queues(node: &PmmNode) -> *mut PageQueues {
    // Return the `UnsafeCell` pointer directly, rather than round tripping through `&PageQueues`,
    // so that the pointer handed to C++ retains the provenance of the cell.
    node.page_queues.get()
}

/// FFI wrapper for [`PmmNode::get_page_compression`]; see `PmmNode::GetPageCompression()`.
#[unsafe(no_mangle)]
extern "C" fn rust_pmm_node_get_page_compression(node: &PmmNode) -> *mut VmCompression {
    node.page_compression_ptr().map_or(ptr::null_mut(), NonNull::as_ptr)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_pmm_node_alloc_page(
    node: *mut PmmNode,
    alloc_flags: u32,
    out_page: *mut *mut page_bindings::vm_page_t,
) -> zx_status_t {
    // SAFETY: node and out_page are valid pointers.
    let node = unsafe { &*node };
    match node.alloc_page(alloc_flags) {
        Ok(page) => {
            unsafe { *out_page = page.as_ffi() };
            zx_types::ZX_OK
        }
        Err(status) => status.into_raw(),
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_pmm_node_free_page(
    node: *mut PmmNode,
    page: *mut page_bindings::vm_page_t,
    delay_reuse: PmmOptDelayReuse,
) {
    // SAFETY: node and page are valid.
    let node = unsafe { &*node };
    let page = unsafe { VmPagePtr::from_ffi(page) }.expect("null page");
    unsafe { node.free_page(page, delay_reuse) };
}

#[unsafe(no_mangle)]
unsafe extern "C" fn rust_pmm_node_free_list(
    node: *mut PmmNode,
    list: *mut VmPageDoublyLinkedList,
    delay_reuse: PmmOptDelayReuse,
) {
    // SAFETY: node and list are valid and pinned.
    let node = unsafe { &*node };
    let list = unsafe { Pin::new_unchecked(&mut *list) };
    unsafe { node.free_list(list, delay_reuse) };
}

/// # Safety
///
/// * `node` must point to a valid, initialized `PmmNode`.
/// * `page` must be a valid loaned `vm_page_t` in `VmPageState::OBJECT` owned by the caller.
/// * `release_page` must be a valid callback that accepts `(page, cookie)`, releases `page` from
///   its owning page queue while leaving it in `VmPageState::OBJECT`, and does not access `flph`
///   reentrantly.
/// * `flph` must be non-null, aligned, and point to a valid, pinned `FreeLoanedPagesHolder` that
///   has not already been passed to `rust_pmm_node_finish_free_loaned_pages`, accessed only on this
///   thread (other than `waiters` under `loaned_list_lock`), with no `&mut FreeLoanedPagesHolder`
///   created while pages remain held in `flph` before `rust_pmm_node_finish_free_loaned_pages`
///   completes and before `flph` is dropped.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_pmm_node_begin_free_loaned_page(
    node: *mut PmmNode,
    page: *mut page_bindings::vm_page_t,
    release_page: unsafe extern "C" fn(*mut page_bindings::vm_page_t, *mut core::ffi::c_void),
    cookie: *mut core::ffi::c_void,
    flph: *mut FreeLoanedPagesHolder,
) {
    // SAFETY: Per `# Safety`, `node` points to a valid, initialized `PmmNode`.
    let node = unsafe { &*node };
    // SAFETY: Per `# Safety`, `page` points to a valid loaned `vm_page_t`.
    let page = unsafe { VmPagePtr::from_ffi(page) }.expect("null page");
    // SAFETY: Per `# Safety`, `flph` is non-null, aligned, and points to a valid, pinned
    // `FreeLoanedPagesHolder` with no conflicting `&mut` borrow.
    let flph = unsafe { Pin::new_unchecked(&*flph) };
    // SAFETY: Per `# Safety`, `page` is valid, loaned, in `VmPageState::OBJECT`, and owned by the
    // caller; `release_page` is valid with `cookie`, preserves `VmPageState::OBJECT`, and does not
    // reenter `flph`; and the caller finishes freeing `flph` before dropping it.
    unsafe {
        node.begin_free_loaned_page(
            page,
            |p| {
                // SAFETY: Per `# Safety`, `release_page` is a valid callback for `(p, cookie)`.
                release_page(p.as_ffi(), cookie);
            },
            flph,
        );
    }
}

/// # Safety
///
/// * `node` must point to a valid, initialized `PmmNode`.
/// * `flph` must be non-null, aligned, and point to a valid, pinned `FreeLoanedPagesHolder`
///   accessed only on this thread (other than `waiters` under `loaned_list_lock`), with no
///   `&mut FreeLoanedPagesHolder` created until this call returns.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_pmm_node_finish_free_loaned_pages(
    node: *mut PmmNode,
    flph: *mut FreeLoanedPagesHolder,
) {
    // SAFETY: Per `# Safety`, `node` points to a valid, initialized `PmmNode`.
    let node = unsafe { &*node };
    // SAFETY: Per `# Safety`, `flph` is non-null, aligned, and points to a valid, pinned
    // `FreeLoanedPagesHolder` with no conflicting `&mut` borrow.
    let flph = unsafe { Pin::new_unchecked(&*flph) };
    node.finish_free_loaned_pages(flph);
}

/// # Safety
///
/// * `node` must point to a valid, initialized `PmmNode`.
/// * When `count > 0`, `pages` must point to `count` distinct, valid, loaned `vm_page_t*` entries
///   in `VmPageState::OBJECT` owned by the caller.
/// * `release_list` must be a valid callback that accepts `(pages, count, free_list, cookie)`,
///   populates `free_list` exclusively with those distinct released pages while leaving each in
///   `VmPageState::OBJECT`, and does not access `flph` reentrantly.
/// * `flph` must be non-null, aligned, and point to a valid, pinned `FreeLoanedPagesHolder` that
///   has not already been passed to `rust_pmm_node_finish_free_loaned_pages`, accessed only on this
///   thread (other than `waiters` under `loaned_list_lock`), with no `&mut FreeLoanedPagesHolder`
///   created while pages remain held in `flph` before `rust_pmm_node_finish_free_loaned_pages`
///   completes and before `flph` is dropped.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_pmm_node_begin_free_loaned_array(
    node: *mut PmmNode,
    pages: *mut *mut page_bindings::vm_page_t,
    count: usize,
    release_list: unsafe extern "C" fn(
        *mut *mut page_bindings::vm_page_t,
        usize,
        *mut VmPageDoublyLinkedList,
        *mut core::ffi::c_void,
    ),
    cookie: *mut core::ffi::c_void,
    flph: *mut FreeLoanedPagesHolder,
) {
    // SAFETY: Per `# Safety`, `node` points to a valid, initialized `PmmNode`.
    let node = unsafe { &*node };
    // SAFETY: Per `# Safety`, when `count > 0`, `pages` points to `count` valid (non-null)
    // `vm_page_t*` entries, each of which is a valid `VmPagePtr` because `VmPagePtr` is
    // `#[repr(transparent)]` over `NonNull<VmPage>`; `zr::slice_from_raw_parts` handles
    // `count == 0` (including null `pages`).
    let ptr_slice: &[VmPagePtr] =
        unsafe { zr::slice_from_raw_parts(pages.cast::<VmPagePtr>(), count) };
    // SAFETY: Per `# Safety`, `flph` is non-null, aligned, and points to a valid, pinned
    // `FreeLoanedPagesHolder` with no conflicting `&mut` borrow.
    let flph = unsafe { Pin::new_unchecked(&*flph) };
    // SAFETY: Per `# Safety`, all pages in `ptr_slice` are distinct, valid, loaned, in
    // `VmPageState::OBJECT`, and owned by the caller; `release_list` is valid with `cookie`,
    // populates `free_list` exclusively with those pages while preserving `VmPageState::OBJECT`,
    // and does not reenter `flph`; and the caller finishes freeing `flph` before dropping it.
    unsafe {
        node.begin_free_loaned_array(
            ptr_slice,
            |pages_slice, free_list| {
                // SAFETY: Per `# Safety`, `release_list` is valid for `(pages, len, free_list,
                // cookie)`, and `free_list` is a pinned `VmPageDoublyLinkedList` that
                // `release_list` mutates in place without moving.
                release_list(
                    pages,
                    pages_slice.len(),
                    (free_list.get_unchecked_mut() as *mut VmPageDoublyLinkedList).cast(),
                    cookie,
                );
            },
            flph,
        );
    }
}

/// Unit tests for PmmNode.
#[cfg(ktest)]
#[unittest::suite(name = "pmm_node_rust")]
mod pmm_node_rust {
    use super::{
        ALLOC_FLAG_ANY, ALLOC_FLAG_CAN_WAIT, AllocFailure, AllocFailureType, FreeLoanedPagesHolder,
        PmmNode, PmmOptDelayReuse,
    };
    use crate::kernel::deadline::{Deadline, DurationMono, TimerSlack};
    use crate::kernel::thread;
    use crate::platform_rs::timer::InstantMono;
    use crate::vm::page::{VmPage, VmPageDoublyLinkedList, VmPagePtr};
    use crate::vm::page_state::VmPageState;
    use crate::vm::page_state::bindings::vm_page_state;
    use crate::vm::physical_page_borrowing_config::ScopedLoaningEnabled;
    use crate::vm::physmap::paddr_to_physmap;
    use core::sync::atomic::{AtomicBool, AtomicI32, Ordering};
    use pin_init::{stack_pin_init, stack_try_pin_init};
    use unittest::{
        assert_gt, assert_ok, assert_true, expect_eq, expect_false, expect_ne, expect_ok,
        expect_true, unwrap_ok, unwrap_some,
    };
    use zx_status::Status;

    /// Helper class for managing a PmmNode with real pages. alloc_range and alloc_contiguous are
    /// not supported by the managed PmmNode object. Only a single instance can exist at a time.
    #[pin_data(PinnedDrop)]
    pub struct ManagedPmmNode {
        #[pin]
        node: PmmNode,
        #[pin]
        event: Event,
        /// VMO that we will use to have a valid backlink for any loaned pages that get allocated.
        vmo: fbl::RefPtr<crate::vm::vm_object_paged::VmObjectPaged>,
        /// An optional scanner disable that is instantiated should any loaned pages get allocated.
        /// This is needed as our backlinks, while valid pointers, will confuse reclamation if it
        /// tries to reclaim using them.
        scanner_disable: core::cell::RefCell<Option<crate::vm::scanner::AutoVmScannerDisable>>,
    }

    impl ManagedPmmNode {
        pub const NUM_PAGES: usize = 64;
        pub const DEFAULT_MEM_EVENT_LOWER_BOUND: u64 = (Self::NUM_PAGES / 2) as u64;
        pub const DEFAULT_SHOULD_WAIT_LEVEL: u64 = (Self::NUM_PAGES / 4) as u64;

        pub const DEFAULT_LOW_MEM_ALLOC: usize =
            Self::NUM_PAGES - Self::DEFAULT_SHOULD_WAIT_LEVEL as usize + 1;
        pub const DEFAULT_MEM_EVENT_ALLOC: usize =
            Self::NUM_PAGES - Self::DEFAULT_MEM_EVENT_LOWER_BOUND as usize + 1;

        pub fn init() -> impl PinInit<Self, Status> {
            pin_init!(&_this in Self {
                node <- PmmNode::init(),
                event <- Event::init_unsignaled(),
                vmo: crate::vm::vm_object_paged::VmObjectPaged::create(0, 0, 0)?,
                scanner_disable: core::cell::RefCell::new(None),
            }? Status)
        }

        pub fn setup(self: Pin<&mut Self>) -> Result<(), Status> {
            pin_init::stack_pin_init!(let list = VmPageDoublyLinkedList::new());
            crate::vm::pmm::alloc_pages(Self::NUM_PAGES, 0, list.as_mut())?;
            // TODO: Prevent this page state from allowing AllocContiguous() to potentially find
            // run of FREE pages involving some of these pages.
            // SAFETY: Setting page state for freshly allocated test pages (all in `ALLOC`).
            unsafe {
                VmPage::set_states_from(list.iter(), VmPageState::ALLOC, VmPageState::FREE);
            }
            // SAFETY: Destructuring pinned ManagedPmmNode during setup.
            let this = unsafe { self.get_unchecked_mut() };
            // SAFETY: Pages were allocated and transitioned to FREE state above.
            unsafe { this.node.add_free_pages(list.as_mut()) };

            // SAFETY: `page::SIZE` is a valid fill size, and this test-local node is not reachable
            // from the kernel console's `pmm checker` command.
            assert!(unsafe {
                this.node.enable_free_page_filling(
                    page::SIZE,
                    crate::vm::pmm_checker::CheckFailAction::Panic,
                )
            });
            this.node.fill_free_pages_and_arm();

            let result = this.reset_default_mem_event();
            assert!(result);

            Ok(())
        }

        pub fn is_event_signaled(&self) -> bool {
            self.event.wait(&crate::kernel::deadline::Deadline::infinite_past()).is_ok()
        }

        pub fn unsignal_event(&self) {
            let _ = self.event.unsignal();
        }

        pub fn reset_default_mem_event(&self) -> bool {
            self.set_free_memory_signal(
                Self::DEFAULT_MEM_EVENT_LOWER_BOUND,
                u64::MAX,
                Self::DEFAULT_SHOULD_WAIT_LEVEL,
            )
        }

        pub fn set_free_memory_signal(
            &self,
            lower_bound: u64,
            higher_bound: u64,
            delay_pages: u64,
        ) -> bool {
            // SAFETY: self.event is pinned and valid.
            unsafe {
                self.node.set_free_memory_signal(
                    lower_bound,
                    higher_bound,
                    delay_pages,
                    &self.event as *const Event as *mut Event,
                )
            }
        }

        pub fn node(&self) -> &PmmNode {
            &self.node
        }

        pub fn alloc_loaned_pages(
            &self,
            count: usize,
            pages: &mut [Option<VmPagePtr>],
        ) -> Result<(), Status> {
            let mut scanner_disable = self.scanner_disable.borrow_mut();
            if scanner_disable.is_none() {
                *scanner_disable = Some(crate::vm::scanner::AutoVmScannerDisable::new());
            }
            let cow = self.vmo.debug_get_cow_pages().ok_or(Status::INTERNAL)?;
            for i in 0..count {
                let result = self.node.alloc_loaned_page(|page| {
                    // SAFETY: Initializing loaned page backlink and state for test.
                    unsafe {
                        page.set_state(VmPageState(vm_page_state::OBJECT));
                        page.as_ref().set_object(core::ptr::null_mut());
                        page.as_ref().set_page_offset(0);
                        crate::vm::pmm::node().page_queues().set_reclaim(page, &cow, 0);
                    }
                });
                match result {
                    Ok(page) => {
                        pages[i] = Some(page);
                    }
                    Err(status) => {
                        for p in pages.iter().take(i).flatten() {
                            self.free_loaned_page(*p);
                        }
                        return Err(status);
                    }
                }
            }
            Ok(())
        }

        pub fn free_loaned_page(&self, page: VmPagePtr) {
            pin_init::stack_pin_init!(let flph = FreeLoanedPagesHolder::init());
            let flph = flph.as_ref();
            // SAFETY: page was allocated as loaned and flph is a valid pinned holder.
            unsafe {
                self.node.begin_free_loaned_page(
                    page,
                    |p| crate::vm::pmm::node().page_queues().remove(p),
                    flph,
                );
            }
            self.node.finish_free_loaned_pages(flph);
        }
    }

    #[pin_init::pinned_drop]
    impl PinnedDrop for ManagedPmmNode {
        fn drop(self: core::pin::Pin<&mut Self>) {
            // SAFETY: Destructuring pinned ManagedPmmNode during drop.
            let this = unsafe { self.get_unchecked_mut() };
            pin_init::stack_pin_init!(let list = VmPageDoublyLinkedList::new());
            let status = this.node.alloc_pages(Self::NUM_PAGES, 0, list.as_mut());
            assert_eq!(status, Ok(()));
            // SAFETY: Resetting page state to ALLOC so they can be freed to pmm.
            unsafe {
                VmPage::set_states(list.iter(), VmPageState::ALLOC);
            }
            // SAFETY: list contains valid allocated pages to return to pmm.
            unsafe { crate::vm::pmm::free_list(list) };
        }
    }

    /// Tests simple creation and destruction.
    #[test]
    fn smoke() {
        stack_pin_init!(let _pmm = PmmNode::init());
    }

    /// Rejects arenas whose page count would overflow packed indices.
    #[test]
    fn init_arena_rejects_overflowing_page_count() {
        // An arena with 2^25 pages (`MAX_PAGES_PER_ARENA + 1`) would assign 1-based page index
        // 2^25 to its top page, overflowing the packed u32 index in `page_to_index` to 0.
        stack_pin_init!(let node = PmmNode::init());
        let too_many_pages_bytes = ((PmmNode::MAX_PAGES_PER_ARENA + 1) * page::SIZE) as u64;
        let selected = arena::Selection::new(
            arena::Range::new(0, too_many_pages_bytes),
            arena::Range::new(0, page::SIZE as u64),
            0,
        );
        // SAFETY: `node` is local to this stack frame with no concurrent readers or writers, and
        // `selected` exceeds `MAX_PAGES_PER_ARENA` so `init_arena` returns before dereferencing
        // physical addresses.
        let status = unsafe { node.init_arena(selected) };
        expect_true!(status == Err(Status::NOT_SUPPORTED));
        expect_eq!(node.num_arenas(), 0);
    }

    /// Allocates more than one page and frees them.
    #[test]
    fn node_multi_alloc() {
        stack_try_pin_init!(let node = ManagedPmmNode::init());
        let mut node = unwrap_ok!(node);
        assert_ok!(node.as_mut().setup());
        let alloc_count = ManagedPmmNode::NUM_PAGES / 2;
        stack_pin_init!(let list = VmPageDoublyLinkedList::new());

        let status = node.node().alloc_pages(alloc_count, 0, list.as_mut());
        expect_ok!(status, "pmm_alloc_pages a few pages");
        expect_eq!(alloc_count, list.iter().count(), "pmm_alloc_pages a few pages list count");

        let status = node.node().alloc_pages(alloc_count, 0, list.as_mut());
        expect_ok!(status, "pmm_alloc_pages a few pages");
        expect_eq!(2 * alloc_count, list.iter().count(), "pmm_alloc_pages a few pages list count");

        // SAFETY: list contains pages allocated from node.
        unsafe {
            node.node().free_list(list.as_mut(), PmmOptDelayReuse::Default);
        }
    }

    /// Allocates one page from the bulk allocation api.
    #[test]
    fn node_singleton_list() {
        stack_try_pin_init!(let node = ManagedPmmNode::init());
        let mut node = unwrap_ok!(node);
        assert_ok!(node.as_mut().setup());
        stack_pin_init!(let list = VmPageDoublyLinkedList::new());

        let status = node.node().alloc_pages(1, 0, list.as_mut());
        expect_ok!(status, "pmm_alloc_pages a few pages");
        expect_eq!(1, list.iter().count(), "pmm_alloc_pages a few pages list count");

        // SAFETY: list contains pages allocated from node.
        unsafe {
            node.node().free_list(list.as_mut(), PmmOptDelayReuse::Default);
        }
    }

    /// Loans pages, borrows, cancels, reclaims, and ends the loan.
    #[test]
    fn node_loan_borrow_cancel_reclaim_end() {
        stack_try_pin_init!(let node = ManagedPmmNode::init());
        let mut node = unwrap_ok!(node);
        assert_ok!(node.as_mut().setup());

        let _cleanup = ScopedLoaningEnabled::new(true);

        stack_pin_init!(let list = VmPageDoublyLinkedList::new());

        const LOAN_COUNT: usize = ManagedPmmNode::NUM_PAGES * 3 / 4;
        const NOT_LOAN_COUNT: usize = ManagedPmmNode::NUM_PAGES - LOAN_COUNT;
        let mut paddr = [crate::kernel::types::PAddr(0); LOAN_COUNT];

        let status = node.node().alloc_pages(LOAN_COUNT, 0, list.as_mut());
        expect_ok!(status, "pmm_alloc_pages a few pages");
        expect_eq!(LOAN_COUNT, list.iter().count(), "pmm_alloc_pages correct # pages");

        for (i, page) in list.iter().enumerate() {
            paddr[i] = page.paddr();
        }

        for page in list.iter() {
            expect_false!(page.is_loaned());
            expect_false!(page.is_loan_cancelled());
        }
        // SAFETY: list contains valid allocated pages to loan.
        unsafe {
            node.node().begin_loan(list.as_mut(), PmmOptDelayReuse::Default);
        }
        for page in list.iter() {
            expect_true!(page.is_loaned());
            expect_false!(page.is_loan_cancelled());
        }

        expect_eq!(LOAN_COUNT as u64, node.node().count_loaned_pages());
        expect_eq!(NOT_LOAN_COUNT as u64, node.node().count_free_pages());
        expect_eq!(LOAN_COUNT as u64, node.node().count_loaned_free_pages());
        expect_eq!(0, node.node().count_loan_cancelled_pages());
        expect_eq!(0, node.node().count_loaned_not_free_pages());

        expect_eq!(0, list.iter().count());
        let mut loaned_pages = [None; LOAN_COUNT];
        let status = node.alloc_loaned_pages(LOAN_COUNT, &mut loaned_pages);
        expect_ok!(status, "pmm_alloc_pages PMM_ALLOC_FLAG_LOANED");

        for p in loaned_pages.iter() {
            let p = p.unwrap();
            let mut i = 0;
            while i < LOAN_COUNT {
                // SAFETY: p is a valid loaned page pointer.
                if paddr[i] == unsafe { p.paddr() } {
                    break;
                }
                i += 1;
            }
            expect_ne!(LOAN_COUNT, i);
        }

        for p in loaned_pages.iter() {
            let p = p.unwrap();
            // SAFETY: p is a valid loaned page pointer.
            expect_true!(unsafe { p.is_loaned() });
            // SAFETY: p is a valid loaned page pointer.
            expect_false!(unsafe { p.is_loan_cancelled() });
            // SAFETY: p is a valid loaned page pointer.
            unsafe {
                node.node().cancel_loan(p);
            }
            // SAFETY: p is a valid loaned page pointer.
            expect_true!(unsafe { p.is_loaned() });
            // SAFETY: p is a valid loaned page pointer.
            expect_true!(unsafe { p.is_loan_cancelled() });
        }

        expect_eq!(LOAN_COUNT as u64, node.node().count_loaned_pages());
        expect_eq!(NOT_LOAN_COUNT as u64, node.node().count_free_pages());
        expect_eq!(0, node.node().count_loaned_free_pages());
        expect_eq!(LOAN_COUNT as u64, node.node().count_loan_cancelled_pages());
        expect_eq!(LOAN_COUNT as u64, node.node().count_loaned_not_free_pages());

        for p in loaned_pages.iter() {
            node.free_loaned_page(p.unwrap());
        }

        expect_eq!(LOAN_COUNT as u64, node.node().count_loaned_pages());
        expect_eq!(NOT_LOAN_COUNT as u64, node.node().count_free_pages());
        expect_eq!(0, node.node().count_loaned_free_pages());
        expect_eq!(LOAN_COUNT as u64, node.node().count_loan_cancelled_pages());
        expect_eq!(LOAN_COUNT as u64, node.node().count_loaned_not_free_pages());

        expect_eq!(0, list.iter().count());
        let mut extra_loaned = [None; NOT_LOAN_COUNT + 1];
        let status = node.alloc_loaned_pages(NOT_LOAN_COUNT + 1, &mut extra_loaned);
        expect_true!(status == Err(Status::NO_RESOURCES), "try to allocate a loan_cancelled page");

        expect_eq!(0, list.iter().count());
        let status = node.node().alloc_pages(NOT_LOAN_COUNT, ALLOC_FLAG_ANY, list.as_mut());
        expect_ok!(status, "allocate all the not-loaned pages");

        for page in list.iter() {
            let paddr_page = page.paddr();
            expect_false!(page.is_loaned());
            let mut i = 0;
            while i < LOAN_COUNT {
                if paddr[i] == paddr_page {
                    break;
                }
                i += 1;
            }
            expect_eq!(LOAN_COUNT, i);
        }

        // SAFETY: list contains allocated pages.
        unsafe {
            node.node().free_list(list.as_mut(), PmmOptDelayReuse::Default);
        }

        expect_eq!(0, list.iter().count());
        for j in 0..LOAN_COUNT {
            let page = loaned_pages[j].unwrap();
            // SAFETY: page is a valid loaned page pointer.
            expect_eq!(paddr[j].0, unsafe { page.paddr() }.0);
            // SAFETY: page is a valid loaned page pointer.
            unsafe {
                node.node().end_loan(page);
            }
            // SAFETY: page is a valid page pointer.
            expect_false!(unsafe { page.is_loaned() });
            // SAFETY: page is a valid page pointer.
            expect_false!(unsafe { page.is_loan_cancelled() });
            // SAFETY: `page` was just allocated, so it is valid and in no list.
            unsafe { list.as_mut().push_back_raw(page.as_non_null()) };
        }

        // SAFETY: list contains unloaned allocated pages.
        unsafe {
            node.node().free_list(list.as_mut(), PmmOptDelayReuse::Default);
        }

        expect_eq!(0, node.node().count_loaned_pages());
        expect_eq!(ManagedPmmNode::NUM_PAGES as u64, node.node().count_free_pages());
        expect_eq!(0, node.node().count_loaned_free_pages());
        expect_eq!(0, node.node().count_loan_cancelled_pages());
        expect_eq!(0, node.node().count_loaned_not_free_pages());

        expect_eq!(0, list.iter().count());
        let status = node.node().alloc_pages(ManagedPmmNode::NUM_PAGES, 0, list.as_mut());
        expect_ok!(status, "allocate all pages");
        expect_eq!(ManagedPmmNode::NUM_PAGES, list.iter().count());

        for page in list.iter() {
            expect_false!(page.is_loaned());
            expect_false!(page.is_loan_cancelled());
        }

        // SAFETY: list contains allocated pages.
        unsafe {
            node.node().free_list(list.as_mut(), PmmOptDelayReuse::Default);
        }

        expect_eq!(0, node.node().count_loaned_pages());
        expect_eq!(ManagedPmmNode::NUM_PAGES as u64, node.node().count_free_pages());
        expect_eq!(0, node.node().count_loaned_free_pages());
        expect_eq!(0, node.node().count_loan_cancelled_pages());
        expect_eq!(0, node.node().count_loaned_not_free_pages());
    }

    /// Allocates too many pages and makes sure it fails nicely.
    #[test]
    fn node_oversized_alloc() {
        stack_try_pin_init!(let node = ManagedPmmNode::init());
        let mut node = unwrap_ok!(node);
        assert_ok!(node.as_mut().setup());
        stack_pin_init!(let list = VmPageDoublyLinkedList::new());

        let status = node.node().alloc_pages(ManagedPmmNode::NUM_PAGES + 1, 0, list.as_mut());
        expect_true!(status == Err(Status::NO_MEMORY), "pmm_alloc_pages failed to alloc");
        expect_true!(list.is_empty(), "pmm_alloc_pages list is empty");
    }

    /// Check that free memory events work correctly.
    #[test]
    fn node_free_mem_event() {
        stack_try_pin_init!(let node = ManagedPmmNode::init());
        let mut node = unwrap_ok!(node);
        assert_ok!(node.as_mut().setup());

        let free_count = node.node().count_free_pages();
        assert_gt!(free_count, 0);

        // Setting an event range that does not include the current free count should be invalid.
        expect_false!(node.set_free_memory_signal(free_count + 1, u64::MAX, 0));
        expect_false!(node.set_free_memory_signal(0, free_count - 1, 0));

        // The range can be inclusive of the current free count.
        expect_true!(node.set_free_memory_signal(free_count, u64::MAX, 0));
        expect_true!(node.set_free_memory_signal(0, free_count, 0));

        // Reset back to the default event.
        expect_true!(node.reset_default_mem_event());

        // Should never have triggered the event up to this point.
        expect_false!(node.is_event_signaled());

        // Allocate all but 1 of the pages to trigger the event.
        stack_pin_init!(let list = VmPageDoublyLinkedList::new());

        for _i in 1..ManagedPmmNode::DEFAULT_MEM_EVENT_ALLOC {
            let page = unwrap_ok!(node.node().alloc_page(0));
            // SAFETY: `page` was just allocated, so it is valid and in no list.
            unsafe { list.as_mut().push_back_raw(page.as_non_null()) };
        }
        // Should not have triggered the event yet.
        expect_false!(node.is_event_signaled());

        // Allocate the last page, this should put us over the limit and set the event.
        {
            let page = unwrap_ok!(node.node().alloc_page(0));
            // SAFETY: `page` was just allocated, so it is valid and in no list.
            unsafe { list.as_mut().push_back_raw(page.as_non_null()) };
        }
        expect_true!(node.is_event_signaled());
        node.unsignal_event();

        // Events are one-shot, and so putting a page back and allocating it again should not
        // re-trigger the event.
        let pop_page = list.as_mut().pop_front().unwrap();
        // SAFETY: pop_page is a valid pointer.
        unsafe {
            node.node().free_page(VmPagePtr::new(pop_page), PmmOptDelayReuse::Default);
        }
        {
            let page = unwrap_ok!(node.node().alloc_page(0));
            // SAFETY: `page` was just allocated, so it is valid and in no list.
            unsafe { list.as_mut().push_back_raw(page.as_non_null()) };
        }
        expect_false!(node.is_event_signaled());

        // Set a new free range that should trip as we return the pages back.
        expect_true!(node.set_free_memory_signal(0, (ManagedPmmNode::NUM_PAGES - 1) as u64, 0));

        // Take one page off the list as our final page.
        let page_raw = list.as_mut().pop_front().unwrap();
        let page = VmPagePtr::new(page_raw);

        // Return the rest of the list.
        // SAFETY: list contains allocated pages.
        unsafe {
            node.node().free_list(list.as_mut(), PmmOptDelayReuse::Default);
        }
        // Event should not have tripped yet.
        expect_false!(node.is_event_signaled());

        // Return the last page, should trip.
        // SAFETY: page was allocated and is owned by this test.
        unsafe {
            node.node().free_page(page, PmmOptDelayReuse::Default);
        }
        expect_true!(node.is_event_signaled());
    }

    /// Checks sync allocation failure when the node crosses a threshold.
    #[test]
    fn node_low_mem_alloc_failure() {
        stack_try_pin_init!(let node = ManagedPmmNode::init());
        let mut node = unwrap_ok!(node);
        assert_ok!(node.as_mut().setup());
        stack_pin_init!(let list = VmPageDoublyLinkedList::new());

        // Put the node in an oom state and make sure allocation fails.
        let status =
            node.node().alloc_pages(ManagedPmmNode::DEFAULT_LOW_MEM_ALLOC, 0, list.as_mut());
        expect_ok!(status);
        // Should also have been signaled.
        expect_true!(node.is_event_signaled());

        let result = node.node().alloc_page(ALLOC_FLAG_CAN_WAIT);
        expect_true!(result == Err(Status::SHOULD_WAIT));

        // Waiting for an allocation should block.
        expect_true!(
            node.node().wait_for_single_page_allocation(
                Deadline::after_mono(DurationMono::from_millis(10), TimerSlack::none()),
                true
            ) == Err(Status::TIMED_OUT)
        );

        // Free the list.
        // SAFETY: list contains allocated pages.
        unsafe {
            node.node().free_list(list.as_mut(), PmmOptDelayReuse::Default);
        }

        // Allocations will still be delayed until we reset the trigger.
        let result = node.node().alloc_page(ALLOC_FLAG_CAN_WAIT);
        expect_true!(result == Err(Status::SHOULD_WAIT));

        expect_true!(node.reset_default_mem_event());

        // Allocations should work again.
        {
            let alloc_page =
                node.node().wait_for_single_page_allocation(Deadline::infinite_past(), true);
            assert_true!(alloc_page != Err(Status::TIMED_OUT));
            if let Ok(page) = alloc_page {
                // SAFETY: page was allocated and is owned by this test.
                unsafe {
                    node.node().free_page(page, PmmOptDelayReuse::Default);
                }
            }
        }

        // Reset the signal.
        node.unsignal_event();
        // Set a threshold such that a single allocation should trip into the low mem state.
        expect_true!(node.set_free_memory_signal(
            ManagedPmmNode::NUM_PAGES as u64,
            u64::MAX,
            ManagedPmmNode::NUM_PAGES as u64
        ));

        // Signal should not yet be set, and allocations should not be delayed.
        expect_false!(node.is_event_signaled());
        {
            let alloc_page =
                node.node().wait_for_single_page_allocation(Deadline::infinite_past(), true);
            assert_true!(alloc_page != Err(Status::TIMED_OUT));
            if let Ok(page) = alloc_page {
                // SAFETY: page was allocated and is owned by this test.
                unsafe {
                    node.node().free_page(page, PmmOptDelayReuse::Default);
                }
            }
        }

        // Allocate a single page and validate that allocations are now delayed.
        assert_ok!(node.node().alloc_pages(1, 0, list.as_mut()));
        let result = node.node().alloc_page(ALLOC_FLAG_CAN_WAIT);
        expect_true!(result == Err(Status::SHOULD_WAIT));
        expect_true!(
            node.node().wait_for_single_page_allocation(
                Deadline::after_mono(DurationMono::from_millis(10), TimerSlack::none()),
                true
            ) == Err(Status::TIMED_OUT)
        );

        // SAFETY: list contains allocated pages.
        unsafe {
            node.node().free_list(list.as_mut(), PmmOptDelayReuse::Default);
        }
    }

    /// Test reporting allocation failures and latching the first failure.
    #[test]
    fn node_alloc_failure_reporting() {
        stack_try_pin_init!(let node = ManagedPmmNode::init());
        let mut node = unwrap_ok!(node);
        assert_ok!(node.as_mut().setup());

        // Initially, no allocation failure should be recorded.
        expect_false!(node.node().has_alloc_failed_no_mem());
        let initial_failure = node.node().get_first_alloc_failure();
        expect_true!(initial_failure.r#type == AllocFailureType::None);
        expect_eq!(0, initial_failure.size);

        // Report a first allocation failure.
        let failure1 = AllocFailure { r#type: AllocFailureType::Heap, size: 1024, free_count: 10 };
        node.node().report_alloc_failure(failure1);

        expect_true!(node.node().has_alloc_failed_no_mem());
        let recorded_failure = node.node().get_first_alloc_failure();
        expect_true!(recorded_failure.r#type == AllocFailureType::Heap);
        expect_eq!(1024, recorded_failure.size);
        expect_eq!(ManagedPmmNode::NUM_PAGES as u64, recorded_failure.free_count);

        // Report a second allocation failure with different parameters.
        let failure2 = AllocFailure { r#type: AllocFailureType::Pmm, size: 4096, free_count: 5 };
        node.node().report_alloc_failure(failure2);

        // The node should still retain the first recorded failure.
        let latched_failure = node.node().get_first_alloc_failure();
        expect_true!(latched_failure.r#type == AllocFailureType::Heap);
        expect_eq!(1024, latched_failure.size);
        expect_eq!(ManagedPmmNode::NUM_PAGES as u64, latched_failure.free_count);
    }

    /// Test that deliberately putting into a no alloc state (and back out) works.
    #[test]
    fn node_explicit_should_wait() {
        stack_try_pin_init!(let node = ManagedPmmNode::init());
        let mut node = unwrap_ok!(node);
        assert_ok!(node.as_mut().setup());

        // Place the node directly into a state that forbids allocations.
        expect_true!(node.set_free_memory_signal(0, ManagedPmmNode::NUM_PAGES as u64, u64::MAX));

        // Allocations that can wait should be blocked.
        let result = node.node().alloc_page(ALLOC_FLAG_CAN_WAIT);
        expect_true!(result == Err(Status::SHOULD_WAIT));
        expect_true!(
            node.node().wait_for_single_page_allocation(
                Deadline::after_mono(DurationMono::from_millis(10), TimerSlack::none()),
                true
            ) == Err(Status::TIMED_OUT)
        );

        // A regular allocation should work.
        let result = unwrap_ok!(node.node().alloc_page(0));
        // SAFETY: result is a valid allocated page.
        unsafe {
            node.node().free_page(result, PmmOptDelayReuse::Default);
        }

        // Changing the delayed threshold should re-enable allocations.
        expect_true!(node.reset_default_mem_event());

        {
            let alloc_page =
                node.node().wait_for_single_page_allocation(Deadline::infinite_past(), true);
            assert_true!(alloc_page != Err(Status::TIMED_OUT));
            if let Ok(page) = alloc_page {
                // SAFETY: page was allocated and is owned by this test.
                unsafe {
                    node.node().free_page(page, PmmOptDelayReuse::Default);
                }
            }
        }
    }

    struct PmmWaiterArgs {
        node: *const PmmNode,
        timeout_count: *const AtomicI32,
        no_memory_count: *const AtomicI32,
    }

    // SAFETY: Raw pointers point to valid test data living for the test duration.
    unsafe impl Send for PmmWaiterArgs {}
    // SAFETY: Raw pointers point to valid test data living for the test duration.
    unsafe impl Sync for PmmWaiterArgs {}

    extern "C" fn pmm_waiter_thread(arg: *mut core::ffi::c_void) -> i32 {
        // SAFETY: arg is a valid pointer to PmmWaiterArgs passed during thread spawn.
        let args = unsafe { &*(arg as *const PmmWaiterArgs) };
        // SAFETY: PmmWaiterArgs fields point to valid objects living for the test duration.
        let node = unsafe { &*args.node };
        // SAFETY: PmmWaiterArgs fields point to valid objects living for the test duration.
        let timeout_count = unsafe { &*args.timeout_count };
        // SAFETY: PmmWaiterArgs fields point to valid objects living for the test duration.
        let no_memory_count = unsafe { &*args.no_memory_count };

        let result = node.wait_for_single_page_allocation(
            Deadline::after_mono(DurationMono::from_seconds(2), TimerSlack::none()),
            true,
        );
        match result {
            Err(Status::TIMED_OUT) => {
                timeout_count.fetch_add(1, Ordering::Relaxed);
            }
            Err(Status::NO_MEMORY) => {
                no_memory_count.fetch_add(1, Ordering::Relaxed);
            }
            // SAFETY: page was allocated by wait_for_single_page_allocation.
            Ok(page) => unsafe {
                node.free_page(page, PmmOptDelayReuse::Default);
            },
            _ => {}
        }
        0
    }

    /// Verifies that WaitForSinglePageAllocation does not block after StopReturningShouldWait.
    #[test]
    fn node_stop_returning_should_wait() {
        stack_try_pin_init!(let node = ManagedPmmNode::init());
        let mut node = unwrap_ok!(node);
        assert_ok!(node.as_mut().setup());

        // Allocate all pages to ensure AllocPage fails with NO_MEMORY later.
        stack_pin_init!(let list = VmPageDoublyLinkedList::new());
        let status = node.node().alloc_pages(ManagedPmmNode::NUM_PAGES, 0, list.as_mut());
        expect_ok!(status);

        // Place the node directly into a state that forbids allocations.
        expect_true!(node.set_free_memory_signal(0, ManagedPmmNode::NUM_PAGES as u64, u64::MAX));

        let timeout_count = AtomicI32::new(0);
        let no_memory_count = AtomicI32::new(0);
        let args = PmmWaiterArgs {
            node: node.node() as *const _,
            timeout_count: &timeout_count as *const _,
            no_memory_count: &no_memory_count as *const _,
        };

        // Start a thread that will wait.
        // SAFETY: args outlives the spawned thread which is joined before test exit.
        let thread = unwrap_ok!(unsafe {
            thread::spawn(
                c"pmm waiter".as_ptr(),
                pmm_waiter_thread,
                &args as *const _ as *mut core::ffi::c_void,
            )
        });

        // Give the thread time to block.
        let _ = thread::sleep_relative(DurationMono::from_millis(100));

        // Stop returning should wait. This should wake up the thread.
        node.node().stop_returning_should_wait();

        // Wait for the thread to complete.
        // SAFETY: thread is a valid Thread handle.
        let _ = unsafe { thread.join(InstantMono::INFINITE) };

        // Verify that the thread did not time out.
        expect_eq!(timeout_count.load(Ordering::Relaxed), 0);
        // Verify that the thread failed with NO_MEMORY.
        expect_eq!(no_memory_count.load(Ordering::Relaxed), 1);

        // Second call: may_allocate_evt_ might be unsignaled but since should_wait_ is Never, it
        // should not wait.
        let alloc_page2 = node.node().wait_for_single_page_allocation(
            Deadline::after_mono(DurationMono::from_millis(10), TimerSlack::none()),
            true,
        );
        expect_true!(alloc_page2 == Err(Status::NO_MEMORY));

        // Clean up.
        // SAFETY: list contains allocated pages.
        unsafe {
            node.node().free_list(list.as_mut(), PmmOptDelayReuse::Default);
        }
    }

    /// Verifies that all threads blocked on WaitForSinglePageAllocation are woken up.
    #[test]
    fn node_stop_returning_should_wait_concurrent() {
        stack_try_pin_init!(let node = ManagedPmmNode::init());
        let mut node = unwrap_ok!(node);
        assert_ok!(node.as_mut().setup());

        // Allocate all pages to ensure AllocPage fails with NO_MEMORY later.
        stack_pin_init!(let list = VmPageDoublyLinkedList::new());
        let status = node.node().alloc_pages(ManagedPmmNode::NUM_PAGES, 0, list.as_mut());
        expect_ok!(status);

        // Place the node directly into a state that forbids allocations.
        expect_true!(node.set_free_memory_signal(0, ManagedPmmNode::NUM_PAGES as u64, u64::MAX));

        let timeout_count = AtomicI32::new(0);
        let no_memory_count = AtomicI32::new(0);
        let args = PmmWaiterArgs {
            node: node.node() as *const _,
            timeout_count: &timeout_count as *const _,
            no_memory_count: &no_memory_count as *const _,
        };

        const NUM_WAITERS: usize = 3;
        let mut threads = [None; NUM_WAITERS];

        for t in threads.iter_mut() {
            // SAFETY: args outlives the spawned threads which are joined before test exit.
            let thread = unwrap_ok!(unsafe {
                thread::spawn(
                    c"pmm waiter".as_ptr(),
                    pmm_waiter_thread,
                    &args as *const _ as *mut core::ffi::c_void,
                )
            });
            *t = Some(thread);
        }

        // Give threads time to block.
        let _ = thread::sleep_relative(DurationMono::from_millis(100));

        // Stop returning should wait.
        node.node().stop_returning_should_wait();

        // Wait for all threads to complete.
        for t in threads.iter() {
            // SAFETY: t contains a valid Thread handle.
            let _ = unsafe { t.unwrap().join(InstantMono::INFINITE) };
        }

        // Verify that NO threads timed out.
        expect_eq!(timeout_count.load(Ordering::Relaxed), 0);
        // Verify that all threads failed with NO_MEMORY.
        expect_eq!(no_memory_count.load(Ordering::Relaxed), NUM_WAITERS as i32);

        // Clean up.
        // SAFETY: list contains allocated pages.
        unsafe {
            node.node().free_list(list.as_mut(), PmmOptDelayReuse::Default);
        }
    }

    struct PmmSuspendKillWaiterArgs {
        node: *const PmmNode,
        suspendable: bool,
        timeout: DurationMono,
        result: *const AtomicI32,
    }

    // SAFETY: Raw pointers point to valid test data living for the test duration.
    unsafe impl Send for PmmSuspendKillWaiterArgs {}
    // SAFETY: Raw pointers point to valid test data living for the test duration.
    unsafe impl Sync for PmmSuspendKillWaiterArgs {}

    extern "C" fn pmm_suspend_kill_waiter_thread(arg: *mut core::ffi::c_void) -> i32 {
        // SAFETY: arg is a valid pointer to PmmSuspendKillWaiterArgs passed during thread spawn.
        let args = unsafe { &*(arg as *const PmmSuspendKillWaiterArgs) };
        // SAFETY: PmmSuspendKillWaiterArgs fields point to valid objects living for the test
        // duration.
        let node = unsafe { &*args.node };
        // SAFETY: PmmSuspendKillWaiterArgs fields point to valid objects living for the test
        // duration.
        let result = unsafe { &*args.result };

        let res = node.wait_for_single_page_allocation(
            Deadline::after_mono(args.timeout, TimerSlack::none()),
            args.suspendable,
        );
        // SAFETY: page was allocated by wait_for_single_page_allocation.
        let res = res.map(|page| unsafe {
            node.free_page(page, PmmOptDelayReuse::Default);
        });
        let status = Status::result_into_raw(res);
        result.store(status, Ordering::Relaxed);
        0
    }

    /// Verifies that suspendable WaitForSinglePageAllocation is interrupted by suspension.
    #[test]
    fn node_suspendable_wait() {
        stack_try_pin_init!(let node = ManagedPmmNode::init());
        let mut node = unwrap_ok!(node);
        assert_ok!(node.as_mut().setup());

        // Allocate all pages to ensure AllocPage fails with NO_MEMORY later.
        stack_pin_init!(let list = VmPageDoublyLinkedList::new());
        let status = node.node().alloc_pages(ManagedPmmNode::NUM_PAGES, 0, list.as_mut());
        expect_ok!(status);

        // Place the node directly into a state that forbids allocations.
        expect_true!(node.set_free_memory_signal(0, ManagedPmmNode::NUM_PAGES as u64, u64::MAX));

        let result = AtomicI32::new(zx_types::ZX_OK);
        let args = PmmSuspendKillWaiterArgs {
            node: node.node() as *const _,
            suspendable: true,
            timeout: DurationMono::from_seconds(5),
            result: &result as *const _,
        };

        // Start a thread that will wait in a suspendable state.
        // SAFETY: args outlives the spawned thread which is joined before test exit.
        let thread = unwrap_ok!(unsafe {
            thread::spawn(
                c"pmm suspendable waiter".as_ptr(),
                pmm_suspend_kill_waiter_thread,
                &args as *const _ as *mut core::ffi::c_void,
            )
        });

        // Give the thread time to block.
        let _ = thread::sleep_relative(DurationMono::from_millis(100));

        // Suspend the thread.
        // SAFETY: thread is a valid Thread handle.
        let _ = unsafe { thread.suspend() };

        // Wait for the thread to complete (it should exit immediately due to suspension).
        // SAFETY: thread is a valid Thread handle.
        let _ = unsafe { thread.join(InstantMono::INFINITE) };

        // Verify that the thread returned ZX_ERR_INTERNAL_INTR_RETRY.
        expect_eq!(result.load(Ordering::Relaxed), Status::INTERRUPTED_RETRY.into_raw());

        // Clean up.
        // SAFETY: list contains allocated pages.
        unsafe {
            node.node().free_list(list.as_mut(), PmmOptDelayReuse::Default);
        }
    }

    /// Verifies that non-suspendable WaitForSinglePageAllocation ignores suspend signals.
    #[test]
    fn node_non_suspendable_wait() {
        stack_try_pin_init!(let node = ManagedPmmNode::init());
        let mut node = unwrap_ok!(node);
        assert_ok!(node.as_mut().setup());

        // Allocate all pages to ensure AllocPage fails with NO_MEMORY later.
        stack_pin_init!(let list = VmPageDoublyLinkedList::new());
        let status = node.node().alloc_pages(ManagedPmmNode::NUM_PAGES, 0, list.as_mut());
        expect_ok!(status);

        // Place the node directly into a state that forbids allocations.
        expect_true!(node.set_free_memory_signal(0, ManagedPmmNode::NUM_PAGES as u64, u64::MAX));

        // Use a short 200ms timeout so the test completes quickly.
        let result = AtomicI32::new(zx_types::ZX_OK);
        let args = PmmSuspendKillWaiterArgs {
            node: node.node() as *const _,
            suspendable: false,
            timeout: DurationMono::from_millis(200),
            result: &result as *const _,
        };

        // Start a thread that will wait in a non-suspendable state.
        // SAFETY: args outlives the spawned thread which is joined before test exit.
        let thread = unwrap_ok!(unsafe {
            thread::spawn(
                c"pmm non-suspendable waiter".as_ptr(),
                pmm_suspend_kill_waiter_thread,
                &args as *const _ as *mut core::ffi::c_void,
            )
        });

        // Give the thread time to block.
        let _ = thread::sleep_relative(DurationMono::from_millis(50));

        // Suspend the thread (which should be ignored by the Wait loop).
        // SAFETY: thread is a valid Thread handle.
        let _ = unsafe { thread.suspend() };

        // Wait for the thread to complete (it should wait out the full 200ms timeout).
        // SAFETY: thread is a valid Thread handle.
        let _ = unsafe { thread.join(InstantMono::INFINITE) };

        // Verify that the thread returned ZX_ERR_TIMED_OUT instead of ZX_ERR_INTERNAL_INTR_RETRY.
        expect_eq!(result.load(Ordering::Relaxed), Status::TIMED_OUT.into_raw());

        // Clean up.
        // SAFETY: list contains allocated pages.
        unsafe {
            node.node().free_list(list.as_mut(), PmmOptDelayReuse::Default);
        }
    }

    /// Verifies that WaitForSinglePageAllocation is interrupted when the thread is killed.
    #[test]
    fn node_killed_wait() {
        stack_try_pin_init!(let node = ManagedPmmNode::init());
        let mut node = unwrap_ok!(node);
        assert_ok!(node.as_mut().setup());

        // Allocate all pages to ensure AllocPage fails with NO_MEMORY later.
        stack_pin_init!(let list = VmPageDoublyLinkedList::new());
        let status = node.node().alloc_pages(ManagedPmmNode::NUM_PAGES, 0, list.as_mut());
        expect_ok!(status);

        // Place the node directly into a state that forbids allocations.
        expect_true!(node.set_free_memory_signal(0, ManagedPmmNode::NUM_PAGES as u64, u64::MAX));

        // Use a long timeout so the test doesn't time out.
        let result = AtomicI32::new(zx_types::ZX_OK);
        let args = PmmSuspendKillWaiterArgs {
            node: node.node() as *const _,
            suspendable: true,
            timeout: DurationMono::from_seconds(5),
            result: &result as *const _,
        };

        // Start a thread that will wait.
        // SAFETY: args outlives the spawned thread which is joined before test exit.
        let thread = unwrap_ok!(unsafe {
            thread::spawn(
                c"pmm killed waiter".as_ptr(),
                pmm_suspend_kill_waiter_thread,
                &args as *const _ as *mut core::ffi::c_void,
            )
        });

        // Give the thread time to block.
        let _ = thread::sleep_relative(DurationMono::from_millis(100));

        // Kill the thread.
        // SAFETY: thread is a valid Thread handle.
        unsafe { thread.kill() };

        // Wait for the thread to complete.
        // SAFETY: thread is a valid Thread handle.
        let _ = unsafe { thread.join(InstantMono::INFINITE) };

        // Verify that the thread returned ZX_ERR_INTERNAL_INTR_KILLED.
        expect_eq!(result.load(Ordering::Relaxed), zx_types::ZX_ERR_INTERNAL_INTR_KILLED);

        // Clean up.
        // SAFETY: list contains allocated pages.
        unsafe {
            node.node().free_list(list.as_mut(), PmmOptDelayReuse::Default);
        }
    }

    /// Verifies that non-suspendable WaitForSinglePageAllocation is interrupted when killed.
    #[test]
    fn node_suspend_then_killed_wait() {
        stack_try_pin_init!(let node = ManagedPmmNode::init());
        let mut node = unwrap_ok!(node);
        assert_ok!(node.as_mut().setup());

        // Allocate all pages to ensure AllocPage fails with NO_MEMORY later.
        stack_pin_init!(let list = VmPageDoublyLinkedList::new());
        let status = node.node().alloc_pages(ManagedPmmNode::NUM_PAGES, 0, list.as_mut());
        expect_ok!(status);

        // Place the node directly into a state that forbids allocations.
        expect_true!(node.set_free_memory_signal(0, ManagedPmmNode::NUM_PAGES as u64, u64::MAX));

        // Use a long timeout so the test doesn't time out naturally.
        let result = AtomicI32::new(zx_types::ZX_OK);
        let args = PmmSuspendKillWaiterArgs {
            node: node.node() as *const _,
            suspendable: false,
            timeout: DurationMono::from_seconds(5),
            result: &result as *const _,
        };

        // Start a thread that will wait in a non-suspendable state.
        // SAFETY: args outlives the spawned thread which is joined before test exit.
        let thread = unwrap_ok!(unsafe {
            thread::spawn(
                c"pmm suspend-then-killed waiter".as_ptr(),
                pmm_suspend_kill_waiter_thread,
                &args as *const _ as *mut core::ffi::c_void,
            )
        });

        // Give the thread time to block.
        let _ = thread::sleep_relative(DurationMono::from_millis(100));

        // Suspend the thread (which should be ignored).
        // SAFETY: thread is a valid Thread handle.
        let _ = unsafe { thread.suspend() };

        // Give it some time to ensure it's still blocked.
        let _ = thread::sleep_relative(DurationMono::from_millis(50));

        // Now kill the thread.
        // SAFETY: thread is a valid Thread handle.
        unsafe { thread.kill() };

        // Wait for the thread to complete.
        // SAFETY: thread is a valid Thread handle.
        let _ = unsafe { thread.join(InstantMono::INFINITE) };

        // Verify that the thread returned ZX_ERR_INTERNAL_INTR_KILLED.
        expect_eq!(result.load(Ordering::Relaxed), zx_types::ZX_ERR_INTERNAL_INTR_KILLED);

        // Clean up.
        // SAFETY: list contains allocated pages.
        unsafe {
            node.node().free_list(list.as_mut(), PmmOptDelayReuse::Default);
        }
    }

    /// Verifies that AllocPages appends to an existing list without re-running the checker.
    #[test]
    fn alloc_append() {
        stack_try_pin_init!(let node = ManagedPmmNode::init());
        let mut node = unwrap_ok!(node);
        assert_ok!(node.as_mut().setup());

        stack_pin_init!(let alloc_list = VmPageDoublyLinkedList::new());

        // Allocate a single page into the list first.
        assert_ok!(node.node().alloc_pages(1, 0, alloc_list.as_mut()));

        // Zero the page as a modification.
        let front_pa = alloc_list.front().unwrap().paddr();
        let p_vaddr = paddr_to_physmap(front_pa);
        // SAFETY: front_pa is a valid page allocated from PMM, so its physmap mapping is valid for
        // page::SIZE bytes.
        let p = unsafe { core::slice::from_raw_parts_mut(p_vaddr.0 as *mut u8, page::SIZE) };
        p.fill(0);

        // Now append more pages to the list. If this runs the checker on the page already in the
        // list that we modified then it will panic.
        expect_ok!(node.node().alloc_pages(ManagedPmmNode::NUM_PAGES / 2, 0, alloc_list.as_mut()));

        // SAFETY: alloc_list contains allocated pages.
        unsafe {
            node.node().free_list(alloc_list.as_mut(), PmmOptDelayReuse::Default);
        }
    }

    /// Verifies that kasan poisons freed PMM pages and unpoisons allocated pages.
    #[test]
    fn kasan_detects_use_after_free() {
        // TODO(https://fxbug.dev/42104852): Enable on arm64 when kasan poisoning works there.
        #[cfg(all(sanitize = "address", target_arch = "x86_64"))]
        {
            use crate::instrumentation::asan::{
                asan_entire_region_is_poisoned, asan_region_is_poisoned,
            };
            use unittest::assert_ne;

            stack_try_pin_init!(let node = ManagedPmmNode::init());
            let mut node = unwrap_ok!(node);
            assert_ok!(node.as_mut().setup());

            let page =
                unwrap_ok!(node.node().alloc_page(ALLOC_FLAG_ANY), "pmm_alloc_page one page");
            // SAFETY: `page` is a valid allocated page.
            let paddr = unsafe { page.paddr() };
            assert_ne!(paddr.0, 0);
            // SAFETY: `paddr` is a valid physical page address in the physmap.
            expect_eq!(0, unsafe {
                asan_region_is_poisoned(paddr_to_physmap(paddr).0, page::SIZE)
            });
            // SAFETY: `page` was allocated from `node` and is owned by this test.
            unsafe {
                node.node().free_page(page, PmmOptDelayReuse::Default);
            }
            // SAFETY: `paddr` is a valid physical page address in the physmap.
            expect_true!(unsafe {
                asan_entire_region_is_poisoned(paddr_to_physmap(paddr).0, page::SIZE)
            });
        }
    }

    struct WithLoanedPageWaiterArgs {
        node: *const PmmNode,
        page: VmPagePtr,
        completed: *const AtomicBool,
        seen_free_loaned: *const AtomicBool,
    }

    // SAFETY: Raw pointers point to valid test data living for the test duration.
    unsafe impl Send for WithLoanedPageWaiterArgs {}
    // SAFETY: Raw pointers point to valid test data living for the test duration.
    unsafe impl Sync for WithLoanedPageWaiterArgs {}

    extern "C" fn with_loaned_page_waiter_thread(arg: *mut core::ffi::c_void) -> i32 {
        // SAFETY: arg is a valid pointer to WithLoanedPageWaiterArgs passed during thread spawn.
        let args = unsafe { &*(arg as *const WithLoanedPageWaiterArgs) };
        // SAFETY: WithLoanedPageWaiterArgs fields point to valid objects living for the test
        // duration.
        let node = unsafe { &*args.node };
        // SAFETY: WithLoanedPageWaiterArgs fields point to valid objects living for the test
        // duration.
        let completed = unsafe { &*args.completed };
        // SAFETY: WithLoanedPageWaiterArgs fields point to valid objects living for the test
        // duration.
        let seen_free_loaned = unsafe { &*args.seen_free_loaned };

        node.with_loaned_page(args.page, |p| {
            // SAFETY: p is a valid loaned page pointer.
            seen_free_loaned.store(unsafe { p.is_free_loaned() }, Ordering::Relaxed);
            completed.store(true, Ordering::Relaxed);
        });
        0
    }

    /// Verifies `with_loaned_page` waiting and non-waiting behavior.
    #[test]
    fn node_with_loaned_page() {
        stack_try_pin_init!(let node = ManagedPmmNode::init());
        let mut node = unwrap_ok!(node);
        assert_ok!(node.as_mut().setup());

        let _cleanup = ScopedLoaningEnabled::new(true);

        stack_pin_init!(let list = VmPageDoublyLinkedList::new());
        assert_ok!(node.node().alloc_pages(1, 0, list.as_mut()));
        // SAFETY: list contains valid allocated page to loan.
        unsafe {
            node.node().begin_loan(list.as_mut(), PmmOptDelayReuse::Default);
        }

        let mut loaned_pages = [None; 1];
        assert_ok!(node.alloc_loaned_pages(1, &mut loaned_pages));
        let page = loaned_pages[0].unwrap();

        // 1. Page is in OBJECT state (not ALLOC); `with_loaned_page` should run immediately.
        let mut called_object = false;
        node.node().with_loaned_page(page, |p| {
            assert_eq!(p.state(), VmPageState(vm_page_state::OBJECT));
            called_object = true;
        });
        expect_true!(called_object);

        // 2. Begin freeing the loaned page into a `FreeLoanedPagesHolder`.
        // The page is now in ALLOC state with non-null `alloc.owner` pointing to `flph`.
        stack_pin_init!(let flph = FreeLoanedPagesHolder::init());
        let flph = flph.as_ref();
        // SAFETY: page was allocated as loaned and flph is a valid pinned holder.
        unsafe {
            node.node().begin_free_loaned_page(
                page,
                |p| crate::vm::pmm::node().page_queues().remove(p),
                flph,
            );
        }

        let completed = AtomicBool::new(false);
        let seen_free_loaned = AtomicBool::new(false);
        let args = WithLoanedPageWaiterArgs {
            node: node.node() as *const _,
            page,
            completed: &completed as *const _,
            seen_free_loaned: &seen_free_loaned as *const _,
        };

        // Start a thread that calls `with_loaned_page`. It must block until
        // `finish_free_loaned_pages`.
        // SAFETY: args outlives the spawned thread which is joined before test exit.
        let thread = unwrap_ok!(unsafe {
            thread::spawn(
                c"with_loaned_page waiter".as_ptr(),
                with_loaned_page_waiter_thread,
                &args as *const _ as *mut core::ffi::c_void,
            )
        });

        // Give the thread time to enter `with_loaned_page` and wait on `flph`.
        let _ = thread::sleep_relative(DurationMono::from_millis(50));

        // The callback must NOT have run yet because `flph` still holds the page.
        expect_false!(completed.load(Ordering::Relaxed));

        // Finish freeing loaned pages, which wakes up the waiter thread.
        node.node().finish_free_loaned_pages(flph);

        // Wait for the thread to complete.
        // SAFETY: thread is a valid Thread handle.
        let _ = unsafe { thread.join(InstantMono::INFINITE) };

        expect_true!(completed.load(Ordering::Relaxed));
        expect_true!(seen_free_loaned.load(Ordering::Relaxed));

        // 3. Cancel the loan so the page is removed from `free_loaned_list`.
        // SAFETY: page is a valid loaned page pointer.
        unsafe {
            node.node().cancel_loan(page);
        }

        // Test `with_loaned_page` when the page is in ALLOC state with a null `alloc.owner`
        // (i.e. not owned by a `FreeLoanedPagesHolder`). It should run immediately without
        // dereferencing a null pointer.
        // SAFETY: page is exclusively owned by this test while loan is cancelled.
        unsafe {
            page.set_state(VmPageState(vm_page_state::ALLOC));
            (*page.as_ref().state_union.get()).alloc.owner = core::ptr::null_mut();
        }
        let mut called_alloc_null_owner = false;
        node.node().with_loaned_page(page, |p| {
            assert_eq!(p.state(), VmPageState(vm_page_state::ALLOC));
            called_alloc_null_owner = true;
        });
        expect_true!(called_alloc_null_owner);

        // Restore FREE_LOANED state to end the loan and return the page to the node.
        // SAFETY: restoring page state before ending loan and freeing page.
        unsafe {
            page.set_state(VmPageState(vm_page_state::FREE_LOANED));
            node.node().end_loan(page);
            node.node().free_page(page, PmmOptDelayReuse::Default);
        }
    }

    /// Verifies calling `begin_free_loaned_page` multiple times with an active waiter on `flph`.
    #[test]
    fn node_with_loaned_page_multiple_begin() {
        stack_try_pin_init!(let node = ManagedPmmNode::init());
        let mut node = unwrap_ok!(node);
        assert_ok!(node.as_mut().setup());

        let _cleanup = ScopedLoaningEnabled::new(true);

        stack_pin_init!(let list = VmPageDoublyLinkedList::new());
        assert_ok!(node.node().alloc_pages(2, 0, list.as_mut()));
        // SAFETY: `list` contains valid allocated pages to loan.
        unsafe {
            node.node().begin_loan(list.as_mut(), PmmOptDelayReuse::Default);
        }

        let mut loaned_pages = [None; 2];
        assert_ok!(node.alloc_loaned_pages(2, &mut loaned_pages));
        let page0 = unwrap_some!(loaned_pages[0]);
        let page1 = unwrap_some!(loaned_pages[1]);

        stack_pin_init!(let flph = FreeLoanedPagesHolder::init());
        let flph = flph.as_ref();

        // Begin freeing `page0`, publishing `flph` as its `alloc.owner`.
        // SAFETY: `page0` was allocated as loaned and `flph` is a valid pinned holder.
        unsafe {
            node.node().begin_free_loaned_page(
                page0,
                |p| crate::vm::pmm::node().page_queues().remove(p),
                flph,
            );
        }

        let completed = AtomicBool::new(false);
        let seen_free_loaned = AtomicBool::new(false);
        let args = WithLoanedPageWaiterArgs {
            node: ptr::from_ref(node.node()),
            page: page0,
            completed: ptr::from_ref(&completed),
            seen_free_loaned: ptr::from_ref(&seen_free_loaned),
        };

        // Wait on `flph` while a second `begin_free_loaned_page` later mutates it.
        // SAFETY: `args` outlives the spawned thread, which is joined before returning.
        let thread = match unsafe {
            thread::spawn(
                c"with_loaned_page waiter 2".as_ptr(),
                with_loaned_page_waiter_thread,
                ptr::from_ref(&args).cast_mut().cast(),
            )
        } {
            Ok(thread) => thread,
            Err(err) => {
                // Drain `flph` and return both pages before failing the test so
                // `FreeLoanedPagesHolder::drop` and `ManagedPmmNode::drop` do not panic.
                // SAFETY: `page1` was allocated as loaned and `flph` is the same pinned holder.
                unsafe {
                    node.node().begin_free_loaned_page(
                        page1,
                        |p| crate::vm::pmm::node().page_queues().remove(p),
                        flph,
                    );
                }
                node.node().finish_free_loaned_pages(flph);
                // SAFETY: `page0` and `page1` are valid loaned page pointers in `free_loaned_list`.
                unsafe {
                    node.node().cancel_loan(page0);
                    node.node().cancel_loan(page1);
                    node.node().end_loan(page0);
                    node.node().end_loan(page1);
                    node.node().free_page(page0, PmmOptDelayReuse::Default);
                    node.node().free_page(page1, PmmOptDelayReuse::Default);
                }
                assert_ok!(Err::<(), _>(err));
                unreachable!();
            }
        };

        // Wait for the waiter thread to register itself in `flph.waiters`, which `with_loaned_page`
        // does under `loaned_list_lock` just before blocking. `completed` can only be set here if
        // `with_loaned_page` wrongly ran its callback while `flph` holds `page0`, so stop polling
        // in that case and let the expectation below fail instead of hanging.
        loop {
            let waiter_registered = {
                let _preempt_disable = AutoPreemptDisabler::new();
                ksync::lock!(let _guard = node.node().loaned_list_lock.lock());
                // SAFETY: `loaned_list_lock` is held, which guards `flph.waiters`.
                !unsafe { (*flph.waiters.get()).is_empty() }
            };
            if waiter_registered || completed.load(Ordering::Relaxed) {
                break;
            }
            expect_ok!(thread::sleep_relative(DurationMono::from_millis(1)));
        }
        expect_false!(completed.load(Ordering::Relaxed));

        // Begin freeing `page1` on the same `flph` while `with_loaned_page` is waiting on it.
        // SAFETY: `page1` was allocated as loaned and `flph` is the same pinned holder.
        unsafe {
            node.node().begin_free_loaned_page(
                page1,
                |p| crate::vm::pmm::node().page_queues().remove(p),
                flph,
            );
        }
        expect_false!(completed.load(Ordering::Relaxed));

        node.node().finish_free_loaned_pages(flph);
        // SAFETY: `thread` is a valid Thread handle.
        let join_result = unsafe { thread.join(InstantMono::INFINITE) };
        // A failed `join` reports a negative status, which is distinct from the waiter's 0 return.
        expect_eq!(0, join_result.unwrap_or_else(Status::into_raw));

        expect_true!(completed.load(Ordering::Relaxed));
        expect_true!(seen_free_loaned.load(Ordering::Relaxed));

        // SAFETY: `page0` and `page1` are valid loaned page pointers in `free_loaned_list`.
        unsafe {
            node.node().cancel_loan(page0);
            node.node().cancel_loan(page1);
            node.node().end_loan(page0);
            node.node().end_loan(page1);
            node.node().free_page(page0, PmmOptDelayReuse::Default);
            node.node().free_page(page1, PmmOptDelayReuse::Default);
        }
    }

    /// Verifies `begin_free_loaned_array` moves loaned pages into `flph` until it is finished.
    #[test]
    fn node_begin_free_loaned_array() {
        stack_try_pin_init!(let node = ManagedPmmNode::init());
        let mut node = unwrap_ok!(node);
        assert_ok!(node.as_mut().setup());

        let _cleanup = ScopedLoaningEnabled::new(true);

        stack_pin_init!(let list = VmPageDoublyLinkedList::new());
        assert_ok!(node.node().alloc_pages(2, 0, list.as_mut()));
        // SAFETY: `list` contains valid allocated pages to loan.
        unsafe {
            node.node().begin_loan(list.as_mut(), PmmOptDelayReuse::Default);
        }

        let mut loaned_pages = [None; 2];
        assert_ok!(node.alloc_loaned_pages(2, &mut loaned_pages));
        let pages = [unwrap_some!(loaned_pages[0]), unwrap_some!(loaned_pages[1])];
        expect_eq!(0, node.node().count_loaned_free_pages());

        stack_pin_init!(let flph = FreeLoanedPagesHolder::init());
        let flph = flph.as_ref();

        // SAFETY: `pages` were allocated as loaned and are in the page queues, `flph` is a valid
        // pinned holder that `remove_array_into_list` does not access, and
        // `finish_free_loaned_pages` is called on `flph` below before it is dropped.
        unsafe {
            node.node().begin_free_loaned_array(
                &pages,
                |pages, free_list| {
                    crate::vm::pmm::node().page_queues().remove_array_into_list(pages, free_list)
                },
                flph,
            );
        }

        // Both pages are now held by `flph` rather than returned to `free_loaned_list`.
        for page in pages {
            expect_true!(page.state() == VmPageState(vm_page_state::ALLOC));
            // SAFETY: `page` is a valid page held by `flph`, and only this thread writes its
            // `alloc.owner` until `finish_free_loaned_pages` is called.
            let owner = unsafe { (*page.as_ref().state_union.get()).alloc.owner };
            expect_eq!(flph.owner_ptr(), owner);
        }
        expect_eq!(0, node.node().count_loaned_free_pages());

        node.node().finish_free_loaned_pages(flph);

        // Both pages are back in `free_loaned_list`, so `with_loaned_page` no longer waits.
        expect_eq!(2, node.node().count_loaned_free_pages());
        for page in pages {
            let mut seen_free_loaned = false;
            node.node().with_loaned_page(page, |p| {
                // SAFETY: `p` is a valid loaned page pointer.
                seen_free_loaned = unsafe { p.is_free_loaned() };
            });
            expect_true!(seen_free_loaned);
        }

        // SAFETY: `pages` are valid loaned page pointers in `free_loaned_list`.
        unsafe {
            node.node().cancel_loan(pages[0]);
            node.node().cancel_loan(pages[1]);
            node.node().end_loan(pages[0]);
            node.node().end_loan(pages[1]);
            node.node().free_page(pages[0], PmmOptDelayReuse::Default);
            node.node().free_page(pages[1], PmmOptDelayReuse::Default);
        }
    }

    /// `release_list` callback for `rust_pmm_node_begin_free_loaned_array` that records `count`.
    ///
    /// # Safety
    ///
    /// `cookie` must point to a live `Cell<Option<usize>>` that only the calling thread accesses.
    unsafe extern "C" fn record_release_list_count(
        _pages: *mut *mut page_bindings::vm_page_t,
        count: usize,
        _free_list: *mut VmPageDoublyLinkedList,
        cookie: *mut core::ffi::c_void,
    ) {
        // SAFETY: Per `# Safety`, `cookie` points to a live `Cell<Option<usize>>`.
        let seen_count = unsafe { &*cookie.cast::<Cell<Option<usize>>>() };
        seen_count.set(Some(count));
    }

    /// Verifies `rust_pmm_node_begin_free_loaned_array` is a no-op for a null, zero-length array.
    #[test]
    fn node_begin_free_loaned_array_ffi_empty() {
        stack_try_pin_init!(let node = ManagedPmmNode::init());
        let mut node = unwrap_ok!(node);
        assert_ok!(node.as_mut().setup());

        stack_pin_init!(let flph = FreeLoanedPagesHolder::init());
        let flph = flph.as_ref();

        let seen_count = Cell::new(None::<usize>);
        // SAFETY: `node.node()` is a valid, initialized `PmmNode`. `count` is 0, so the null
        // `pages` is never read. `record_release_list_count` is valid with the `seen_count` cookie
        // and does not access `flph`, which is a valid pinned holder that has not been finished
        // and has no `&mut` borrow.
        unsafe {
            super::rust_pmm_node_begin_free_loaned_array(
                ptr::from_ref(node.node()).cast_mut(),
                ptr::null_mut(),
                0,
                record_release_list_count,
                ptr::from_ref(&seen_count).cast_mut().cast(),
                ptr::from_ref(flph.get_ref()).cast_mut(),
            );
        }

        // `release_list` saw an empty array and `flph` was left untouched, so `flph` is dropped
        // below without `finish_free_loaned_pages` (`FreeLoanedPagesHolder`'s drop asserts that it
        // holds no pages or waiters).
        expect_true!(seen_count.get() == Some(0));
        expect_false!(flph.used.get());
        // SAFETY: Only this thread accesses `flph.pages`.
        expect_true!(unsafe { (*flph.pages.get()).is_empty() });
    }

    struct PmmSlabWaiterArgs {
        node: *const PmmNode,
        num_pages: usize,
        started: *const AtomicBool,
        status: *const AtomicI32,
    }

    // SAFETY: Raw pointers point to valid test data living for the test duration.
    unsafe impl Send for PmmSlabWaiterArgs {}
    // SAFETY: Raw pointers point to valid test data living for the test duration.
    unsafe impl Sync for PmmSlabWaiterArgs {}

    extern "C" fn pmm_slab_waiter_thread(arg: *mut core::ffi::c_void) -> i32 {
        const WAIT_TIMEOUT_SECS: i64 = 5;

        // SAFETY: `arg` is a valid pointer to `PmmSlabWaiterArgs` passed during `thread::spawn`
        // that outlives this thread (which is joined before `PmmSlabWaiterArgs` is dropped).
        let args = unsafe { &*(arg as *const PmmSlabWaiterArgs) };
        // SAFETY: `args.node` points to a pinned `PmmNode` living for the test duration.
        let node = unsafe { &*args.node };
        // SAFETY: `args.started` points to a stack `AtomicBool` living for the test duration.
        let started = unsafe { &*args.started };
        // SAFETY: `args.status` points to a stack `AtomicI32` living for the test duration.
        let status = unsafe { &*args.status };

        stack_pin_init!(let slab_pages = VmPageDoublyLinkedList::new());
        started.store(true, Ordering::SeqCst);

        for _ in 0..args.num_pages {
            let mut res = node.alloc_page(ALLOC_FLAG_ANY | ALLOC_FLAG_CAN_WAIT);
            while matches!(res, Err(Status::SHOULD_WAIT)) {
                res = node.wait_for_single_page_allocation(
                    Deadline::after_mono(
                        DurationMono::from_seconds(WAIT_TIMEOUT_SECS),
                        TimerSlack::none(),
                    ),
                    /*suspendable=*/ true,
                );
            }
            match res {
                Ok(page) => {
                    // SAFETY: `page` was just allocated from `node`, so it is valid and not in any
                    // list.
                    unsafe { slab_pages.as_mut().push_back_raw(page.as_non_null()) };
                }
                Err(err) => {
                    if !slab_pages.is_empty() {
                        // SAFETY: `slab_pages` contains only pages allocated from `node` above.
                        unsafe {
                            node.free_list(slab_pages.as_mut(), PmmOptDelayReuse::Default);
                        }
                    }
                    status.store(err.into_raw(), Ordering::SeqCst);
                    return 0;
                }
            }
        }

        // SAFETY: `slab_pages` contains only pages allocated from `node` above.
        unsafe {
            node.free_list(slab_pages.as_mut(), PmmOptDelayReuse::Default);
        }
        status.store(zx_types::ZX_OK, Ordering::SeqCst);
        0
    }

    /// Verifies 64-page waitable allocation wakes and completes when SHOULD_WAIT clears.
    #[test]
    fn node_delayed_slab_alloc() {
        // Regression test for https://fxbug.dev/573602747:
        // Verifies that a 64-page waitable allocation on a `PmmNode` in the `SHOULD_WAIT`
        // low-memory state blocks in `wait_for_single_page_allocation` until
        // `set_free_memory_signal` clears the low-memory state, and then wakes and completes all 64
        // page allocations.
        const POLL_SLEEP_MS: i64 = 1;
        const BLOCK_CHECK_SLEEP_MS: i64 = 50;

        stack_try_pin_init!(let node = ManagedPmmNode::init());
        let mut node = unwrap_ok!(node);
        assert_ok!(node.as_mut().setup());

        expect_true!(node.set_free_memory_signal(0, ManagedPmmNode::NUM_PAGES as u64, u64::MAX));

        let started = AtomicBool::new(false);
        let status = AtomicI32::new(Status::INTERNAL.into_raw());
        let waiter_args = PmmSlabWaiterArgs {
            node: node.node() as *const _,
            num_pages: ManagedPmmNode::NUM_PAGES,
            started: &started as *const _,
            status: &status as *const _,
        };

        // SAFETY: `waiter_args` and its referenced atomics/node outlive the spawned thread, which
        // is joined before returning from this test.
        let thread = unwrap_ok!(unsafe {
            thread::spawn(
                c"pmm slab waiter".as_ptr(),
                pmm_slab_waiter_thread,
                &waiter_args as *const _ as *mut core::ffi::c_void,
            )
        });

        while !started.load(Ordering::SeqCst) {
            let _ = thread::sleep_relative(DurationMono::from_millis(POLL_SLEEP_MS));
        }
        let _ = thread::sleep_relative(DurationMono::from_millis(BLOCK_CHECK_SLEEP_MS));
        // Still blocked waiting for low-memory SHOULD_WAIT to clear.
        expect_eq!(status.load(Ordering::SeqCst), Status::INTERNAL.into_raw());

        // Re-enable allocations with delay_pages = 0 so all 64 pages in the node can be allocated
        // without re-tripping SHOULD_WAIT mid-slab.
        expect_true!(node.set_free_memory_signal(0, u64::MAX, 0));

        // SAFETY: `thread` is a valid `Thread` handle spawned above.
        let _ = unsafe { thread.join(InstantMono::INFINITE) };
        expect_eq!(status.load(Ordering::SeqCst), zx_types::ZX_OK);
    }
}
