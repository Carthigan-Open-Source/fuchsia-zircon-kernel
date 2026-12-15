// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::anonymous_page_request::AnonymousPageRequest;
use super::arch_vm_aspace::{
    ARCH_MMU_FLAG_CACHED, ARCH_UNMAP_OPTION_NONE, ArchMmuFlags, ArchVmICacheConsistencyManager,
};
use super::attribution::AttributionCounts;
use super::page::{VmPageDoublyLinkedList, VmPagePtr};
use super::page_source::{MultiPageRequest, PageSource};
use super::page_state::VmPageState;
use super::physical_page_borrowing_config::PhysicalPageBorrowingConfig;
use super::physical_page_provider::PhysicalPageProvider;
use super::physmap::{is_physmap_addr, paddr_to_physmap_mut};
use super::stream_size_manager::StreamSizeManager;
use super::vm::vaddr_to_paddr;
use super::vm_address_region::{allocate_exposed, free_exposed};
use super::vm_aspace::VmAspace;
use super::vm_cow_pages::{
    CanOverwriteSlot, DeferredOps, LookupCursor, PriorityChanger, VmCowPages, VmCowPagesLockClass,
    VmCowPagesOptions, VmCowRange,
};
use super::vm_object::{
    CacheOpType, ChildType, EvictionHint, RangeChangeOp, Resizability, SnapshotType, SupplyOptions,
    UnmanagedVmoPtr, VmObject, VmObjectChildListLockClass, VmObjectInterface, VmObjectInterfaceExt,
    VmObjectLockClass, VmObjectMutex, VmObjectReadWriteOptions, field_align, field_size, sealed,
    zx_pager_vmo_stats_t, zx_vmo_lock_state_t,
};
use super::vm_page_list::{VmPageList, VmPageSpliceList};
use super::{fault, pmm};
use crate::arch_rs::vm::is_kernel_address;
use crate::arch_rs::{
    CopyContext, UserCopyCaptureFaultsError, arch_copy_from_user_capture_faults,
    arch_copy_to_user_capture_faults,
};
use crate::counters::define_kcounter;
use crate::kernel::thread;
use crate::kernel::types::{PAddr, VAddr};
use crate::ksync_kernel::{CriticalMutexOrderedPolicy, TrackedCriticalMutex};
use crate::user_copy::{UserInIovec, UserInPtr, UserOutIovec, UserOutPtr};
use core::convert::Infallible;
use core::mem::{DropGuard, MaybeUninit, align_of, offset_of, size_of};
use core::pin::Pin;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use debug::ltracef;
use fbl::{
    DoublyLinkedList, DoublyLinkedListContainable, DoublyLinkedListNode, HasRefCount,
    HasRefCountUpgradeable, PtrTraits, Recyclable, RefPtr,
};
use ksync::{KCell, KMutexGuard, LockToken};
use pin_init::{
    PinInit, pin_data, pin_init, pin_init_from_closure, stack_pin_init, stack_try_pin_init,
};
use vm_object_paged_bindings as bindings;
use zx_status::Status;
use zx_types::{ZX_CACHE_POLICY_MASK, zx_koid_t};

const LOCAL_TRACE: u32 = 0;

define_kcounter!(VMO_ATTRIBUTION_QUERIES, "vm.attributed_memory.object.queries", Sum);

zr::static_assert!(size_of::<AtomicU8>() == size_of::<u8>());
zr::static_assert!(align_of::<AtomicU8>() == 1);
zr::static_assert!(size_of::<AtomicU64>() == size_of::<u64>());
zr::static_assert!(align_of::<AtomicU64>() == size_of::<u64>());

/// Copies `len` bytes from a VMO physmap page at `page_src` into a disjoint kernel buffer at
/// `dst`, using relaxed atomic loads on the physmap page side and plain stores on `dst`.
///
/// VMO pages may be concurrently read and written through user, kernel, or device mappings (and
/// by out-of-line user-copy assembly), so loads through the physmap use relaxed atomics to avoid
/// formal data races with those accesses, while `dst` is accessed through a mutable slice without
/// forming atomic references over uninitialized kernel memory.
///
/// # Safety
///
/// - `len <= isize::MAX as usize`.
/// - If `len > 0`:
///   - `page_src` must be non-null and carry read-write provenance valid for `len` initialized
///     bytes within a single allocation for the duration of the call, with no concurrent
///     non-atomic or mixed-size Rust accesses (or live non-atomic Rust references) covering
///     `[page_src, page_src + len)`.
///   - `dst` must be non-null and valid for writes of `len` bytes within a single allocation for
///     the duration of the call, disjoint from `[page_src, page_src + len)`, with no concurrent
///     accesses to `[dst, dst + len)`.
///
/// # Safety-usable invariant
///
/// On return, all `len` bytes starting at `dst` are initialized.
#[inline]
unsafe fn racy_copy_from_page(dst: *mut MaybeUninit<u8>, page_src: *mut u8, len: usize) {
    if len == 0 {
        return;
    }
    const WORD: usize = size_of::<AtomicU64>();
    let prefix_len = (page_src.addr().wrapping_neg() & (WORD - 1)).min(len);
    let remaining = len - prefix_len;
    let word_count = remaining / WORD;
    let body_len = word_count * WORD;
    let suffix_len = remaining - body_len;

    // Form slices once per phase so pointer validity checks are hoisted out of the inner loops
    // (avoiding per-iteration `ub_checks` branches in debug-assertion builds).
    // SAFETY: Per `# Safety`, `len > 0`, `len <= isize::MAX`, and `dst` is non-null and
    // exclusively valid for writes of `len` bytes within a single allocation.
    let dst_slice = unsafe { core::slice::from_raw_parts_mut(dst, len) };
    let (dst_prefix, dst_rest) = dst_slice.split_at_mut(prefix_len);
    let (dst_body, dst_suffix) = dst_rest.split_at_mut(body_len);

    if prefix_len > 0 {
        // SAFETY: Per `# Safety`, `page_src` is non-null with read-write provenance valid for
        // `len >= prefix_len` initialized bytes within a single allocation and no conflicting
        // non-atomic Rust accesses. `AtomicU8` has size and alignment 1.
        let src_prefix =
            unsafe { core::slice::from_raw_parts(page_src.cast::<AtomicU8>(), prefix_len) };
        let dst_prefix = &mut dst_prefix[..prefix_len];
        for i in 0..prefix_len {
            dst_prefix[i].write(src_prefix[i].load(Ordering::Relaxed));
        }
    }

    if word_count > 0 {
        // Because `word_count > 0`, `prefix_len < len`, so `prefix_len` was not clamped by `len`
        // and `page_src.add(prefix_len)` is `WORD`-aligned.
        // SAFETY: `prefix_len + body_len <= len <= isize::MAX` stays within `page_src`'s single
        // allocation; `page_src.add(prefix_len)` is non-null, `WORD`-aligned
        // (`align_of::<AtomicU64>()`), and carries read-write provenance valid for `body_len`
        // initialized bytes with no conflicting non-atomic Rust accesses per `# Safety`.
        let src_body = unsafe {
            core::slice::from_raw_parts(page_src.add(prefix_len).cast::<AtomicU64>(), word_count)
        };
        let (dst_chunks, dst_rem) = dst_body.as_chunks_mut::<WORD>();
        debug_assert!(dst_rem.is_empty());
        let dst_chunks = &mut dst_chunks[..word_count];
        for i in 0..word_count {
            dst_chunks[i] = src_body[i].load(Ordering::Relaxed).to_ne_bytes().map(MaybeUninit::new);
        }
    }

    if suffix_len > 0 {
        // SAFETY: `prefix_len + body_len + suffix_len == len <= isize::MAX`, so
        // `page_src.add(prefix_len + body_len)` is non-null with read-write provenance valid for
        // `suffix_len` initialized bytes within `page_src`'s single allocation and no conflicting
        // non-atomic Rust accesses per `# Safety`.
        let src_suffix = unsafe {
            core::slice::from_raw_parts(
                page_src.add(prefix_len + body_len).cast::<AtomicU8>(),
                suffix_len,
            )
        };
        let dst_suffix = &mut dst_suffix[..suffix_len];
        for i in 0..suffix_len {
            dst_suffix[i].write(src_suffix[i].load(Ordering::Relaxed));
        }
    }
}

/// Copies `len` bytes from a kernel buffer at `src` into a disjoint VMO physmap page at
/// `page_dst`, using plain loads on `src` and relaxed atomic stores on the physmap page side.
///
/// See [`racy_copy_from_page`] for why the physmap page side uses relaxed atomics. Reading `src`
/// through a shared byte slice avoids forming `&Atomic*` (`&UnsafeCell`) over read-only kernel
/// buffers (such as `&[u8]` in `.rodata`).
///
/// # Safety
///
/// - `len <= isize::MAX as usize`.
/// - If `len > 0`:
///   - `page_dst` must be non-null and carry read-write provenance valid for `len` initialized
///     bytes within a single allocation for the duration of the call, with no concurrent
///     non-atomic or mixed-size Rust accesses (or live non-atomic Rust references) covering
///     `[page_dst, page_dst + len)`.
///   - `src` must be non-null and valid for reads of `len` initialized bytes within a single
///     allocation for the duration of the call, disjoint from `[page_dst, page_dst + len)`, with
///     no concurrent writes to `[src, src + len)`.
#[inline]
unsafe fn racy_copy_to_page(page_dst: *mut u8, src: *const u8, len: usize) {
    if len == 0 {
        return;
    }
    const WORD: usize = size_of::<AtomicU64>();
    let prefix_len = (page_dst.addr().wrapping_neg() & (WORD - 1)).min(len);
    let remaining = len - prefix_len;
    let word_count = remaining / WORD;
    let body_len = word_count * WORD;
    let suffix_len = remaining - body_len;

    // Form slices once per phase so pointer validity checks are hoisted out of the inner loops
    // (avoiding per-iteration `ub_checks` branches in debug-assertion builds).
    // SAFETY: Per `# Safety`, `len > 0`, `len <= isize::MAX`, and `src` is non-null and valid for
    // reads of `len` initialized bytes within a single allocation with no concurrent writes.
    let src_slice = unsafe { core::slice::from_raw_parts(src, len) };
    let (src_prefix, src_rest) = src_slice.split_at(prefix_len);
    let (src_body, src_suffix) = src_rest.split_at(body_len);

    if prefix_len > 0 {
        // SAFETY: Per `# Safety`, `page_dst` is non-null with read-write provenance valid for
        // `len >= prefix_len` initialized bytes within a single allocation and no conflicting
        // non-atomic Rust accesses. `AtomicU8` has size and alignment 1.
        let dst_prefix =
            unsafe { core::slice::from_raw_parts(page_dst.cast::<AtomicU8>(), prefix_len) };
        let src_prefix = &src_prefix[..prefix_len];
        for i in 0..prefix_len {
            dst_prefix[i].store(src_prefix[i], Ordering::Relaxed);
        }
    }

    if word_count > 0 {
        // Because `word_count > 0`, `prefix_len < len`, so `prefix_len` was not clamped by `len`
        // and `page_dst.add(prefix_len)` is `WORD`-aligned.
        // SAFETY: `prefix_len + body_len <= len <= isize::MAX` stays within `page_dst`'s single
        // allocation; `page_dst.add(prefix_len)` is non-null, `WORD`-aligned
        // (`align_of::<AtomicU64>()`), and carries read-write provenance valid for `body_len`
        // initialized bytes with no conflicting non-atomic Rust accesses per `# Safety`.
        let dst_body = unsafe {
            core::slice::from_raw_parts(page_dst.add(prefix_len).cast::<AtomicU64>(), word_count)
        };
        let (src_chunks, src_rem) = src_body.as_chunks::<WORD>();
        debug_assert!(src_rem.is_empty());
        let src_chunks = &src_chunks[..word_count];
        for i in 0..word_count {
            dst_body[i].store(u64::from_ne_bytes(src_chunks[i]), Ordering::Relaxed);
        }
    }

    if suffix_len > 0 {
        // SAFETY: `prefix_len + body_len + suffix_len == len <= isize::MAX`, so
        // `page_dst.add(prefix_len + body_len)` is non-null with read-write provenance valid for
        // `suffix_len` initialized bytes within `page_dst`'s single allocation and no conflicting
        // non-atomic Rust accesses per `# Safety`.
        let dst_suffix = unsafe {
            core::slice::from_raw_parts(
                page_dst.add(prefix_len + body_len).cast::<AtomicU8>(),
                suffix_len,
            )
        };
        let src_suffix = &src_suffix[..suffix_len];
        for i in 0..suffix_len {
            dst_suffix[i].store(src_suffix[i], Ordering::Relaxed);
        }
    }
}

/// Zeroes `len` bytes at `page_dst` using only relaxed atomic stores (see [`racy_copy_to_page`]).
///
/// # Safety
///
/// - `len <= isize::MAX as usize`.
/// - If `len > 0`, `page_dst` must be non-null and carry read-write provenance valid for `len`
///   initialized bytes within a single allocation for the duration of the call, with no concurrent
///   non-atomic or mixed-size Rust accesses (or live non-atomic Rust references) covering
///   `[page_dst, page_dst + len)`.
#[inline]
#[expect(
    clippy::needless_range_loop,
    reason = "indexed slice loops avoid slice::Iter::next per-iteration ub_checks in debug builds"
)]
unsafe fn racy_zero(page_dst: *mut u8, len: usize) {
    if len == 0 {
        return;
    }
    const WORD: usize = size_of::<AtomicU64>();
    let prefix_len = (page_dst.addr().wrapping_neg() & (WORD - 1)).min(len);
    let remaining = len - prefix_len;
    let word_count = remaining / WORD;
    let body_len = word_count * WORD;
    let suffix_len = remaining - body_len;

    if prefix_len > 0 {
        // SAFETY: Per `# Safety`, `page_dst` is non-null with read-write provenance valid for
        // `len >= prefix_len` initialized bytes within a single allocation and no conflicting
        // non-atomic Rust accesses. `AtomicU8` has size and alignment 1.
        let dst_prefix =
            unsafe { core::slice::from_raw_parts(page_dst.cast::<AtomicU8>(), prefix_len) };
        for i in 0..prefix_len {
            dst_prefix[i].store(0, Ordering::Relaxed);
        }
    }

    if word_count > 0 {
        // Because `word_count > 0`, `prefix_len < len`, so `prefix_len` was not clamped by `len`
        // and `page_dst.add(prefix_len)` is `WORD`-aligned.
        // SAFETY: `prefix_len + body_len <= len <= isize::MAX` stays within `page_dst`'s single
        // allocation; `page_dst.add(prefix_len)` is non-null, `WORD`-aligned
        // (`align_of::<AtomicU64>()`), and carries read-write provenance valid for `body_len`
        // initialized bytes with no conflicting non-atomic Rust accesses per `# Safety`.
        let dst_body = unsafe {
            core::slice::from_raw_parts(page_dst.add(prefix_len).cast::<AtomicU64>(), word_count)
        };
        for i in 0..word_count {
            dst_body[i].store(0, Ordering::Relaxed);
        }
    }

    if suffix_len > 0 {
        // SAFETY: `prefix_len + body_len + suffix_len == len <= isize::MAX`, so
        // `page_dst.add(prefix_len + body_len)` is non-null with read-write provenance valid for
        // `suffix_len` initialized bytes within `page_dst`'s single allocation and no conflicting
        // non-atomic Rust accesses per `# Safety`.
        let dst_suffix = unsafe {
            core::slice::from_raw_parts(
                page_dst.add(prefix_len + body_len).cast::<AtomicU8>(),
                suffix_len,
            )
        };
        for i in 0..suffix_len {
            dst_suffix[i].store(0, Ordering::Relaxed);
        }
    }
}

/// What `VmObjectPaged::commit_range_internal` does with the range.
#[derive(Clone, Copy)]
enum CommitMode {
    /// Commit the range.
    Commit,
    /// Commit and pin the range, and if `write`, also mark it dirty.
    Pin { write: bool },
}

/// Tag for a paged VMO's intrusive reference list (`VmObjectPaged::reference_list`),
/// binary-compatible with C++ `VmObjectPaged::ReferenceList`
/// (`fbl::DoublyLinkedListCustomTraits<VmObjectPaged*, ReferenceListTraits>`).
// Safety invariant: Private to this module; each `VmObjectPaged::reference_list_node_state` is
// linked in at most one `VmObjectPaged`'s `reference_list` under the shared `VmCowPages` lock.
struct ReferenceListTag;

/// The main VM object type, based on a copy-on-write set of pages.
///
/// Same layout as the C++ `VmObjectPaged` (asserted against `bindings::VmObjectPaged` and
/// `VmObjectPagedLayout` below). Embeds `vmo` (`VmObject`) at offset 0 so `&VmObjectPaged` /
/// `RefPtr<VmObjectPaged>` can upcast to `&VmObject` / `RefPtr<VmObject>`, and
/// `VmObject::as_paged` / `VmObject::downcast_paged` / `VmObject::destroy_deferred` can downcast
/// back when `is_paged()`.
///
/// Instances are initialized in place by `UninitVmObjectPaged::init`, in kernel-heap storage from
/// `allocate_exposed`, and destroyed and freed by [`VmObjectPaged::destroy_deferred`]. Every field
/// mutated while the object is live resides inside `UnsafeCell` (`KCell`, `DoublyLinkedListNode`,
/// `DeferredDeleteNode`, or atomics), while `vmo.canary`, `vmo.options`, `cow_pages`, `cow_range`,
/// and struct padding are immutable while live. `allocate_exposed` exposes full enclosing
/// allocation provenance before publication, and [`VmObjectPaged::as_raw`] and
/// [`VmObject::destroy_deferred`] recover that exposed provenance so C++ methods and teardown
/// never write or deallocate through read-only `&VmObjectPaged` provenance.
// LINT.IfChange(VmObjectPagedLayout)
#[derive(DoublyLinkedListContainable)]
#[pin_data]
#[repr(C)]
pub struct VmObjectPaged {
    /// Embedded private base VM object at offset 0.
    #[pin]
    vmo: VmObject,
    /// Node for the owning VMO's `reference_list`, guarded by the shared `VmCowPages` lock.
    // Safety invariant: All reads and writes to `reference_list_node_state` (including
    // `in_container()`) must occur while holding the shared `VmCowPages` lock
    // (`self.cow_pages.lock_ref()`), except at construction and destruction when exclusively
    // owned and unlinked.
    #[pin]
    #[dll_node(tag = ReferenceListTag)]
    reference_list_node_state: DoublyLinkedListNode<VmObjectPaged>,
    /// List of every reference child.
    // Safety invariant: Every entry points to a live, pinned, fully initialized heap-allocated
    // `VmObjectPaged` carrying full enclosing allocation provenance (exposed via
    // `allocate_exposed`), sharing this VMO's `cow_pages` lock, and is removed from this list
    // before either the reference child or `self` is destroyed. `UnmanagedVmoPtr` does not
    // implement `fbl::MutPtr`, so no mutable element references are ever handed out. Note that an
    // entry's refcount may already be zero if that reference child is entering
    // `VmObjectPaged::destroy` while blocked on the shared `VmCowPages` lock, so callers iterating
    // `reference_list` must not call `RefPtr::from_ref` / `AddRef` on entries.
    #[pin]
    reference_list: KCell<
        DoublyLinkedList<UnmanagedVmoPtr<VmObjectPaged>, ReferenceListTag>,
        VmObjectLockClass,
    >,
    /// Parent pointer (may be `None`). This is a raw pointer as we have no need to hold our parent
    /// alive once they want to go away.
    // Safety invariant: Prior to `self`'s `rehome_children_on_destroy` unlinking `self` from its
    // parent, whenever `Some(p)` (observed while holding `VmObject::ChildListLock`), `p` points to
    // a live, pinned, fully initialized heap-allocated `VmObjectPaged` carrying full enclosing
    // allocation provenance whose fields and `vmo` base subobject remain valid for at least the
    // duration of the `VmObject::ChildListLock` hold (parent teardown acquires
    // `VmObject::ChildListLock` in `rehome_children_on_destroy` to update every child's `parent`
    // pointer before dropping its fields or freeing `p`), with no conflicting mutable borrows.
    // Note that `p`'s refcount may already be zero if `p` is entering `VmObjectPaged::destroy`,
    // so callers must not call `AddRef` on `p` (use `RefPtr::make_ref_ptr_upgrade_from_raw` if
    // upgrading). Until `self`'s `rehome_children_on_destroy` unlinks it, `self.vmo` is linked in
    // `p`'s child list.
    parent: KCell<Option<NonNull<VmObjectPaged>>, VmObjectChildListLockClass>,
    /// Backing copy-on-write page hierarchy. Immutable after construction (always non-null).
    // Safety invariant: Immutable after construction; from the point creation transitions it to
    // `LifeCycle::Alive` (before the `VmObjectPaged` is published or dropped) until
    // `VmObjectPaged::destroy` calls `cow_pages.maybe_dead_transition()`, `cow_pages` is a
    // non-hidden `VmCowPages` in `LifeCycle::Alive`.
    cow_pages: RefPtr<VmCowPages>,
    /// The range in `cow_pages` that this `VmObject` references.
    ///
    /// This range can be less than the whole `VmCowPages` for a slice reference. Immutable after
    /// construction.
    // Safety invariant: Immutable after construction; either `VmCowRange::new(0, u64::MAX)` (for
    // non-slice VMOs) or a page-aligned range (`is_page_rounded(offset)` and
    // `is_page_rounded(len)`) that does not overflow (`offset.checked_add(len).is_some()`), so
    // `cow_range.offset` is always page-aligned and any non-empty intersection of `cow_range` with
    // a page-aligned range is page-aligned without overflow.
    cow_range: VmCowRange,
    /// A user supplied stream size that can be queried. By itself this has no semantic meaning and
    /// is only read and used specifically when requested by the user. See `set_user_stream_size`.
    user_stream_size: KCell<Option<RefPtr<StreamSizeManager>>, VmObjectLockClass>,
}
// LINT.ThenChange(
//   //zircon/kernel/vm/include/vm/vm_object_paged.h:VmObjectPagedLayout,
//   //zircon/kernel/vm/include/vm/vm_object_paged_layout.h:VmObjectPagedLayout,
// )

// Compile-time layout assertions against the C++ `VmObjectPaged` type via bindgen of
// `<vm/vm_object_paged_layout.h>`.
zr::static_assert!(VmObject::MAX_SIZE <= VmPageList::MAX_SIZE);
zr::static_assert!(
    (ARCH_MMU_FLAG_CACHED | ZX_CACHE_POLICY_MASK as ArchMmuFlags)
        == ZX_CACHE_POLICY_MASK as ArchMmuFlags
);
zr::static_assert!(size_of::<VmObjectPaged>() == size_of::<bindings::VmObjectPaged>());
zr::static_assert!(align_of::<VmObjectPaged>() == align_of::<bindings::VmObjectPaged>());
zr::static_assert!(size_of::<VmObjectPaged>() == bindings::VmObjectPagedLayout_kSize);
zr::static_assert!(align_of::<VmObjectPaged>() == bindings::VmObjectPagedLayout_kAlign);
zr::static_assert!(offset_of!(VmObjectPaged, vmo) == 0);
zr::static_assert!(
    field_size(|v: &VmObjectPaged| &v.vmo) == bindings::VmObjectPagedLayout_kVmoSize
);
zr::static_assert!(
    field_align(|v: &VmObjectPaged| &v.vmo) == bindings::VmObjectPagedLayout_kVmoAlign
);
zr::static_assert!(
    offset_of!(VmObjectPaged, reference_list_node_state)
        == bindings::VmObjectPagedLayout_kReferenceListNodeStateOffset
);
zr::static_assert!(
    field_size(|v: &VmObjectPaged| &v.reference_list_node_state)
        == bindings::VmObjectPagedLayout_kReferenceListNodeStateSize
);
zr::static_assert!(
    field_align(|v: &VmObjectPaged| &v.reference_list_node_state)
        == bindings::VmObjectPagedLayout_kReferenceListNodeStateAlign
);
zr::static_assert!(
    offset_of!(VmObjectPaged, reference_list) == bindings::VmObjectPagedLayout_kReferenceListOffset
);
zr::static_assert!(
    field_size(|v: &VmObjectPaged| &v.reference_list)
        == bindings::VmObjectPagedLayout_kReferenceListSize
);
zr::static_assert!(
    field_align(|v: &VmObjectPaged| &v.reference_list)
        == bindings::VmObjectPagedLayout_kReferenceListAlign
);
zr::static_assert!(
    offset_of!(VmObjectPaged, parent) == bindings::VmObjectPagedLayout_kParentOffset
);
zr::static_assert!(
    field_size(|v: &VmObjectPaged| &v.parent) == bindings::VmObjectPagedLayout_kParentSize
);
zr::static_assert!(
    field_align(|v: &VmObjectPaged| &v.parent) == bindings::VmObjectPagedLayout_kParentAlign
);
zr::static_assert!(
    offset_of!(VmObjectPaged, cow_pages) == bindings::VmObjectPagedLayout_kCowPagesOffset
);
zr::static_assert!(
    field_size(|v: &VmObjectPaged| &v.cow_pages) == bindings::VmObjectPagedLayout_kCowPagesSize
);
zr::static_assert!(
    field_align(|v: &VmObjectPaged| &v.cow_pages) == bindings::VmObjectPagedLayout_kCowPagesAlign
);
zr::static_assert!(
    offset_of!(VmObjectPaged, cow_range) == bindings::VmObjectPagedLayout_kCowRangeOffset
);
zr::static_assert!(
    field_size(|v: &VmObjectPaged| &v.cow_range) == bindings::VmObjectPagedLayout_kCowRangeSize
);
zr::static_assert!(
    field_align(|v: &VmObjectPaged| &v.cow_range) == bindings::VmObjectPagedLayout_kCowRangeAlign
);
zr::static_assert!(
    offset_of!(VmObjectPaged, user_stream_size)
        == bindings::VmObjectPagedLayout_kUserStreamSizeOffset
);
zr::static_assert!(
    field_size(|v: &VmObjectPaged| &v.user_stream_size)
        == bindings::VmObjectPagedLayout_kUserStreamSizeSize
);
zr::static_assert!(
    field_align(|v: &VmObjectPaged| &v.user_stream_size)
        == bindings::VmObjectPagedLayout_kUserStreamSizeAlign
);

// Manual `Send` and `Sync` impls are required because `reference_list_node_state`,
// `reference_list`, `parent`, `cow_pages`, and `user_stream_size` contain raw pointers or
// opaque/FFI-bridged refcounted types that do not auto-implement `Send + Sync`.
//
// SAFETY: Transferring ownership of, or destroying, a `VmObjectPaged` (including via
// `RefPtr<VmObjectPaged>`) across kernel threads is sound because neither the object nor its
// kernel heap allocation (`kalloc::DefaultAllocator`) has thread-local affinity (and
// `VmObjectPaged` has no `Default` or other safe by-value constructor; `Recyclable::allocate`
// always fails, so instances only exist in kernel-heap storage from `allocate_uninit`):
// - `vmo`: Embedded at offset 0 of a heap-allocated `VmObjectPaged`. Its `ref_count`
//   (`fbl::RefCounted`) and `user_id` (`RelaxedAtomicU64`) are atomic, `canary` and `options` are
//   plain data immutable while live, and its intrusive list nodes, `MappingTree`, raw pointers,
//   metadata, and `delete_node` reference only kernel-global lists and heap allocations with
//   no per-thread state (until `delete_node` is exclusively owned during deferred deletion).
// - `reference_list_node_state`, `reference_list`: Intrusive doubly-linked list node and list
//   storing non-owning pointers to other kernel-heap `VmObjectPaged` instances sharing the same
//   `VmCowPages` lock, with no thread-local affinity.
// - `parent`: `KCell<Option<NonNull<VmObjectPaged>>, VmObjectChildListLockClass>` holds an
//   optional non-owning pointer to an ancestor `VmObjectPaged` on the kernel heap with no
//   thread-local affinity.
// - `cow_pages`: Owning `RefPtr<VmCowPages>` to an internally synchronized kernel-heap
//   `VmCowPages` (atomic `RefCountedUpgradeable` + `Lock<CriticalMutex>`), safe to transfer and
//   drop from any kernel thread in thread context.
// - `cow_range`: Plain `Copy + Send` metadata (`VmCowRange { offset: u64, len: u64 }`).
// - `user_stream_size`: `KCell<Option<RefPtr<StreamSizeManager>>, VmObjectLockClass>` holds an
//   optional owning `RefPtr` to a kernel-heap `StreamSizeManager` (`#[ref_counted]`,
//   `kalloc::DefaultAllocator`, `KMutex<TrackedMutex>`, `AtomicU64`) with no thread-local
//   affinity, safe to transfer and drop from any kernel thread in thread context.
// - Atomic refcounting and cross-thread `recycle`: `HasRefCount::ref_count` delegates to
//   `vmo.ref_count()`, whose `RefCounted::release` performs a `Release` atomic decrement paired
//   with an `Acquire` fence on the last reference so all prior accesses on other threads
//   happen-before `VmObjectPaged::recycle` -> `DeferredDeleter` ->
//   `VmObjectPaged::destroy_deferred` -> `free_exposed`, which is valid on any kernel thread in
//   thread context.
unsafe impl Send for VmObjectPaged {}

// SAFETY: Sharing `&VmObjectPaged` concurrently across multiple kernel threads cannot cause data
// races or unsynchronized interior mutation:
// - `vmo`: `canary`, `options`, and struct padding are immutable while live; `ref_count`
//   (`fbl::RefCounted`) and `user_id` (`RelaxedAtomicU64`) use atomic operations;
//   `child_list_node` and `global_list_node` are private intrusive list nodes backed by internal
//   `UnsafeCell`s and accessed only under `VmObject::ChildListLock` and `ALL_VMOS.lock`,
//   respectively; `delete_node` (`DeferredDeleteNode`) is `Sync` and only mutated under exclusive
//   ownership after `ref_count` reaches zero; and every remaining live-mutated field lives inside
//   `KCell` (`UnsafeCell`) and is accessed only while holding its respective mutex.
// - `reference_list_node_state`, `reference_list`: Backed by internal `UnsafeCell`s
//   (`DoublyLinkedListNode` and `KCell`) and accessed only while holding the shared `VmCowPages`
//   lock (`self.cow_pages.lock_ref()`), except during exclusive construction/destruction.
// - `parent`: Wrapped in `KCell<Option<NonNull<VmObjectPaged>>, VmObjectChildListLockClass>`
//   (`UnsafeCell`), with every read and write serialized by the singleton
//   `VmObject::ChildListLock`.
// - `cow_pages`: Immutable `const` `RefPtr<VmCowPages>` initialized before publication;
//   `VmCowPages` internally synchronizes all concurrent accesses via its `Lock<CriticalMutex>` and
//   atomic refcount.
// - `cow_range`: Plain `Copy + Sync` metadata initialized before publication and never mutated
//   while live.
// - `user_stream_size`: Wrapped in `KCell<Option<RefPtr<StreamSizeManager>>, VmObjectLockClass>`
//   (`UnsafeCell`), with every read and write serialized by this VMO's lock
//   (`self.cow_pages.lock_ref()`), and `StreamSizeManager` internally synchronizes concurrent
//   operations via its `KMutex<TrackedMutex>` and `AtomicU64` (`get_stream_size`).
// - Atomic refcounting and cross-thread `recycle`: Concurrent `RefPtr::from_ref`, `Clone`, and
//   `Drop` operations across threads synchronize via `vmo.ref_count()`'s atomic counter, ensuring
//   `VmObjectPaged::recycle` runs only after the final strong reference is released. Non-owning
//   list walkers (`ALL_VMOS`, `ChildListLock`, and `VmCowPages` `paged_ref_`/`reference_list_`)
//   may still form shared borrows concurrently after `ref_count == 0` until
//   `VmObjectPaged::destroy_deferred` unlinks under those locks; they only read immutable fields
//   or access synchronized interior-mutable fields (`UnsafeCell`/atomics), never mutating
//   immutable fields or calling `AddRef`.
unsafe impl Sync for VmObjectPaged {}

// Compile-time check that `VmObjectPaged` and `RefPtr<VmObjectPaged>` implement `Send + Sync`, and
// exhaustive field destructure forcing any newly added field to be audited against the manual
// `Send`/`Sync` impls above.
const _: () = {
    const fn assert_send_sync<T: Send + Sync>(_: &T) {}
    const _: fn(&VmObjectPaged, &RefPtr<VmObjectPaged>) = |vmo_paged, ref_ptr| {
        assert_send_sync(vmo_paged);
        assert_send_sync(ref_ptr);
        let VmObjectPaged {
            vmo,
            reference_list_node_state: _,
            reference_list: _,
            parent: _,
            cow_pages: _,
            cow_range,
            user_stream_size: _,
        } = vmo_paged;
        assert_send_sync(vmo);
        assert_send_sync(cow_range);
    };
};

/// Uninitialized kernel-heap storage for a `VmObjectPaged`, freed if dropped before
/// [`UninitVmObjectPaged::init`].
// Safety invariant: `self.0` was returned by `allocate_exposed::<VmObjectPaged>()`, is the only
// pointer to that storage, and the storage holds no initialized value.
struct UninitVmObjectPaged(NonNull<MaybeUninit<VmObjectPaged>>);

impl UninitVmObjectPaged {
    /// Allocates uninitialized storage for a `VmObjectPaged`.
    fn alloc() -> Result<Self, Status> {
        let Ok(mem) = allocate_exposed::<VmObjectPaged>() else {
            core::hint::cold_path();
            return Err(Status::NO_MEMORY);
        };
        Ok(Self(mem))
    }

    /// Initializes the storage as a `VmObjectPaged` with `options` and `cache_policy` over
    /// `cow_range` of `cow_pages`, and returns the only reference to it.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - `cow_pages` is not hidden and, before the returned `VmObjectPaged` is published to
    ///   another thread or dropped, is in `LifeCycle::Alive`.
    /// - Either:
    ///   - `options` lacks [`VmObjectPaged::REFERENCE`], `cow_pages` has no paged backlink and no
    ///     other `VmObjectPaged` refers to it, and before the returned object is published or
    ///     dropped the caller makes it `cow_pages`'s paged backlink; or
    ///   - `options` has [`VmObjectPaged::REFERENCE`], and before the returned object is published
    ///     or dropped it is in the reference list of `cow_pages`'s paged backlink.
    /// - `cow_range` upholds [`VmObjectPaged::cow_range`]'s safety invariant.
    /// - `cache_policy` contains only bits within `ZX_CACHE_POLICY_MASK` and upholds
    ///   `VmObject::cache_policy`'s safety invariant for `cow_pages`'s backing memory.
    // Kept out of line so that the creation paths share one copy.
    #[inline(never)]
    unsafe fn init(
        self,
        options: u32,
        cow_pages: RefPtr<VmCowPages>,
        cow_range: VmCowRange,
        cache_policy: ArchMmuFlags,
    ) -> RefPtr<VmObjectPaged> {
        let slot = self.0.cast::<VmObjectPaged>();
        let init = pin_init!(VmObjectPaged {
            // SAFETY: `vmo` is at offset 0 of `VmObjectPaged` (asserted above), in kernel-heap
            // storage from `allocate_exposed` (exposing full allocation provenance) that
            // `VmObjectPaged::destroy_deferred` frees. `options | VmObject::PAGED` has `PAGED`
            // set, as the enclosing object is a `VmObjectPaged`. `RefPtr::adopt_raw` below adopts
            // `ref_count` before any `RefPtr` exists. Per `# Safety`, `cache_policy` is within
            // `ZX_CACHE_POLICY_MASK` and upholds `VmObject::cache_policy`'s safety invariant. The
            // object is only dropped by `VmObjectPaged::destroy_deferred`, after its `delete_node`
            // was unqueued and after it was removed from the global VMO list and from its parent's
            // child list and its children were re-homed, and it has no mappings then, as each
            // holds a reference to it.
            vmo <- unsafe { VmObject::init(options | VmObject::PAGED, cache_policy) },
            reference_list_node_state: DoublyLinkedListNode::new(),
            reference_list <- KCell::pin_init(DoublyLinkedList::new()),
            parent: KCell::new(None),
            cow_pages,
            cow_range,
            user_stream_size: KCell::new(None),
        });
        // We call `PinInit::__pinned_init` directly rather than `RefPtr::pin_init` or
        // `InPlaceWrite::write_pin_init` because the storage was pre-allocated earlier, and
        // `write_pin_init` requires `&'static mut MaybeUninit<T>`, which would create a unique
        // borrow conflicting with later exposed-provenance accesses.
        //
        // SAFETY: By `UninitVmObjectPaged`'s safety invariant, `slot` is the unique, valid,
        // aligned, uninitialized storage returned by `allocate_exposed` for a `VmObjectPaged`, and
        // it stays at this address until `VmObjectPaged::destroy_deferred` drops and frees it.
        let Ok(()) = unsafe { init.__pinned_init(slot.as_ptr()) };
        core::mem::forget(self);
        ltracef!("{:p}\n", slot.as_ptr());
        // SAFETY: `slot` is non-null, aligned, and points to the `VmObjectPaged` initialized
        // above, whose `ref_count` is as `RefCounted::new` left it and which nothing else can
        // reach yet. No `&mut VmObjectPaged` is formed until `free_exposed` drops the object,
        // after its last reference was released. `VmObjectPaged` is `Send + Sync`. By
        // `UninitVmObjectPaged`'s safety invariant, `slot` carries the provenance of the whole
        // allocation from `allocate_exposed`, which `VmObjectPaged::recycle` frees.
        unsafe { RefPtr::adopt_raw(slot.as_ptr()) }
    }
}

impl Drop for UninitVmObjectPaged {
    fn drop(&mut self) {
        // SAFETY: By `UninitVmObjectPaged`'s safety invariant, `self.0` was returned by
        // `allocate_exposed::<VmObjectPaged>()` (a leaked `kalloc::Box<MaybeUninit<VmObjectPaged>>`
        // with no initialized value), is the unique pointer to that storage, and is not used again.
        drop(unsafe { kalloc::Box::from_non_null(self.0) });
    }
}

impl VmObjectPaged {
    /// `VmObject::options` bit indicating this paged VMO can be resized.
    pub const RESIZABLE: u32 = bindings::VmObjectPaged_kResizable;
    /// `VmObject::options` bit indicating this paged VMO is backed by contiguous physical memory.
    pub const CONTIGUOUS: u32 = bindings::VmObjectPaged_kContiguous;
    /// `VmObject::options` bit indicating this paged VMO is a child slice.
    pub const SLICE: u32 = bindings::VmObjectPaged_kSlice;
    /// `VmObject::options` bit indicating this paged VMO's pages are discardable by the kernel.
    pub const DISCARDABLE: u32 = bindings::VmObjectPaged_kDiscardable;
    /// `VmObject::options` bit indicating this paged VMO's pages are permanently pinned.
    pub const ALWAYS_PINNED: u32 = bindings::VmObjectPaged_kAlwaysPinned;
    /// `VmObject::options` bit indicating this paged VMO is a reference child.
    pub const REFERENCE: u32 = bindings::VmObjectPaged_kReference;
    /// `VmObject::options` bit indicating operations on this VMO may block on page requests.
    pub const CAN_BLOCK_ON_PAGE_REQUESTS: u32 = bindings::VmObjectPaged_kCanBlockOnPageRequests;

    /// Domain-specific conversion: returns a raw FFI pointer for `VmObjectPaged` carrying the
    /// full enclosing allocation provenance exposed at construction.
    #[inline]
    pub(super) fn as_raw(&self) -> *mut bindings::VmObjectPaged {
        // Recover the full allocation provenance exposed by `allocate_exposed`, rather than casting
        // `&self` directly (which carries read-only provenance over immutable fields). Every field
        // of `VmObjectPaged` and its embedded `VmObject` mutated while live resides inside
        // `UnsafeCell`, while immutable fields (`vmo.canary`, `vmo.options`, `cow_pages`,
        // `cow_range`, and struct padding) are never mutated while live.
        core::ptr::with_exposed_provenance_mut(core::ptr::from_ref(self).addr())
    }

    /// Returns a `NonNull<Self>` carrying the full allocation provenance exposed at construction.
    #[inline]
    pub(super) fn non_null_exposed(&self) -> NonNull<Self> {
        NonNull::with_exposed_provenance(NonNull::from(self).addr())
    }

    /// Domain-specific conversion: constructs a `RefPtr<VmObjectPaged>` from a raw FFI pointer.
    ///
    /// # Safety
    ///
    /// If `ptr` is non-null, the caller must ensure that:
    ///
    /// - `ptr` is properly aligned for `VmObjectPaged` and points to a live, fully initialized
    ///   heap-allocated `VmObjectPaged` whose offset-0 allocation provenance was exposed at
    ///   construction via `allocate_exposed` and that is recyclable via `VmObjectPaged::recycle`.
    /// - Ownership of one already-adopted reference count is transferred to the returned `RefPtr`
    ///   (the caller must not release or reuse that reference after calling `from_raw`).
    pub unsafe fn from_raw(ptr: *mut Self) -> Option<RefPtr<Self>> {
        if ptr.is_null() {
            return None;
        }
        // Recover full allocation provenance exposed at `VmObjectPaged` construction.
        let ptr = core::ptr::with_exposed_provenance_mut::<Self>(ptr.addr());
        // SAFETY: `VmObjectPaged` is `#[repr(C)]` with field-by-field layout, offset, size,
        // alignment, and representation equivalence asserted at compile time against the C++
        // `VmObjectPaged` via `VmObjectPagedLayout`. Forwarded from caller: `ptr` is non-null,
        // aligned for `VmObjectPaged`, and points to a live, fully initialized heap-allocated
        // object recyclable via `VmObjectPaged::recycle` with exposed allocation provenance and one
        // transferred, already-adopted reference count.
        Some(unsafe { RefPtr::from_raw(ptr) })
    }

    /// Consumes a `RefPtr<VmObjectPaged>` and returns a raw pointer carrying the full enclosing
    /// allocation provenance exposed at construction, transferring ownership of one reference
    /// count to the caller.
    #[inline]
    pub fn into_raw(this: RefPtr<Self>) -> *mut Self {
        // Recover full allocation provenance exposed at `VmObjectPaged` construction in case
        // `this` was created via `RefPtr::from_ref(&*paged)` with read-only provenance over
        // immutable fields.
        core::ptr::with_exposed_provenance_mut(RefPtr::into_raw(this).addr())
    }

    /// Domain-specific conversion: constructs a `&VmObjectPaged` from a raw pointer.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `ptr` is non-null, properly aligned for `VmObjectPaged`, and
    /// points to a live, fully initialized heap-allocated `VmObjectPaged` (whose full enclosing
    /// allocation provenance was exposed at construction via `allocate_exposed` and that is
    /// recyclable via `VmObjectPaged::recycle`) that remains live for the lifetime `'a` with no
    /// conflicting mutable borrows or writes to immutable fields (`vmo.canary`, `vmo.options`,
    /// `cow_pages`, `cow_range`, and struct padding). Either the pointee must have a non-zero
    /// reference count for `'a`, or the caller must ensure nothing calls `RefPtr::from_ref` or
    /// `RefPtr::add_ref` on the returned `&VmObjectPaged` and that, for `'a`, its `cow_pages`
    /// remains in `LifeCycle::Alive` (i.e. `'a` ends before `destroy` calls
    /// `cow_pages.maybe_dead_transition()`, as holding the `cow_pages` lock before the paged
    /// backlink is cleared guarantees).
    #[inline]
    pub(super) unsafe fn from_raw_ref<'a>(ptr: *const bindings::VmObjectPaged) -> &'a Self {
        // Recover full allocation provenance exposed at `VmObjectPaged` construction.
        let ptr = core::ptr::with_exposed_provenance::<Self>(ptr.addr());
        // SAFETY: `VmObjectPaged` is `#[repr(C)]` with field-by-field layout, offset, size,
        // alignment, and representation equivalence asserted at compile time against the C++
        // `VmObjectPaged` via `VmObjectPagedLayout`, and the caller guarantees `ptr` is non-null,
        // aligned, has exposed full allocation provenance, and points to a live, initialized
        // `VmObjectPaged` valid for `'a` with no conflicting mutable borrows, writes to immutable
        // fields, or invalid `AddRef` on a zero-refcount dying object.
        unsafe { ptr.as_ref_unchecked() }
    }

    /// Returns a reference to the `VmObject` private base subobject.
    #[inline]
    pub fn vmo(&self) -> &VmObject {
        &self.vmo
    }

    /// Reads `len` bytes from this VMO at `offset` into kernel pointer `ptr` without forming an
    /// intermediate Rust slice before range and cache-policy validation runs.
    ///
    /// # Safety
    ///
    /// If `is_kernel_address(ptr.addr())` and `[offset, offset + len)` passes `read_raw` range and
    /// cache-policy validation with `len > 0`, then `len <= isize::MAX as usize` and `ptr` must be
    /// non-null and valid for writing `len` bytes in kernel memory within a single allocation for
    /// the duration of the call, disjoint from `self`'s backing pages, with no concurrent accesses
    /// to `[ptr, ptr + len)`.
    ///
    /// # Safety-usable invariant
    ///
    /// When this returns `Ok(())`, all `len` bytes starting at `ptr` have been initialized
    /// (relying on [`Self::read_write_internal`]'s `# Safety-usable invariant` with
    /// `VmObjectReadWriteOptions::NONE`).
    unsafe fn read_raw(
        &self,
        ptr: *mut MaybeUninit<u8>,
        offset: u64,
        len: usize,
    ) -> Result<(), Status> {
        self.vmo.assert_canary();
        // test to make sure this is a kernel pointer
        if !is_kernel_address(ptr.addr()) {
            core::hint::cold_path();
            debug_assert!(false, "non kernel pointer passed");
            return Err(Status::INVALID_ARGS);
        }

        // read routine that loads from the physmap page with relaxed atomics
        let read_routine = |src: *mut u8,
                            dest_offset: usize,
                            copy_len: usize|
         -> Result<(), UserCopyCaptureFaultsError> {
            // SAFETY: By `read_write_internal`'s `# Safety-usable invariant`, `0 < copy_len <=
            // page::SIZE <= isize::MAX`, `src` is non-null with read-write physmap provenance
            // pointing to `copy_len` initialized bytes within a single VMO page's physmap mapping
            // accessed concurrently only atomically or from outside Rust, and `dest_offset +
            // copy_len <= len`. So `ptr.add(dest_offset)` stays within the `len`-byte kernel
            // allocation that, per `# Safety`, is disjoint from `self`'s backing pages and
            // exclusively valid for writes with no concurrent accesses, discharging all
            // preconditions of `racy_copy_from_page`.
            unsafe { racy_copy_from_page(ptr.add(dest_offset), src, copy_len) };
            Ok(())
        };

        if self.can_block_on_page_requests() {
            lockdep::assert_no_locks_held();
        }

        // SAFETY: `read_routine` never returns `fault_info: Some(_)` and only reads `[src, src +
        // copy_len)`.
        unsafe {
            self.read_write_internal(
                offset,
                len,
                false,
                VmObjectReadWriteOptions::NONE,
                read_routine,
            )
        }
        .0
    }

    /// Writes `len` bytes from kernel pointer `ptr` into this VMO at `offset` without forming an
    /// intermediate Rust slice before range and cache-policy validation runs.
    ///
    /// # Safety
    ///
    /// If `is_kernel_address(ptr.addr())` and `[offset, offset + len)` passes `write_raw` range
    /// and cache-policy validation with `len > 0`, then `len <= isize::MAX as usize` and `ptr`
    /// must be non-null and valid for reading `len` initialized bytes in kernel memory within a
    /// single allocation for the duration of the call, disjoint from `self`'s backing pages, with
    /// no concurrent writes to `[ptr, ptr + len)`.
    unsafe fn write_raw(&self, ptr: *const u8, offset: u64, len: usize) -> Result<(), Status> {
        self.vmo.assert_canary();
        // test to make sure this is a kernel pointer
        if !is_kernel_address(ptr.addr()) {
            core::hint::cold_path();
            debug_assert!(false, "non kernel pointer passed");
            return Err(Status::INVALID_ARGS);
        }

        // write routine that stores to the physmap page with relaxed atomics
        let write_routine = |dst: *mut u8,
                             dest_offset: usize,
                             copy_len: usize|
         -> Result<(), UserCopyCaptureFaultsError> {
            // SAFETY: By `read_write_internal`'s `# Safety-usable invariant`, `0 < copy_len <=
            // page::SIZE <= isize::MAX`, `dst` is non-null with read-write physmap provenance
            // pointing to `copy_len` initialized writable bytes within a single owned VMO page's
            // physmap mapping accessed concurrently only atomically or from outside Rust, and
            // `dest_offset + copy_len <= len`. So `ptr.add(dest_offset)` stays within the
            // `len`-byte kernel allocation that, per `# Safety`, is disjoint from `self`'s
            // backing pages and valid for reads of initialized bytes with no concurrent writes,
            // discharging all preconditions of `racy_copy_to_page`.
            unsafe { racy_copy_to_page(dst, ptr.add(dest_offset), copy_len) };
            Ok(())
        };

        if self.can_block_on_page_requests() {
            lockdep::assert_no_locks_held();
        }

        // SAFETY: `write_routine` never returns `fault_info: Some(_)` and only writes `[dst, dst +
        // copy_len)`.
        unsafe {
            self.read_write_internal(
                offset,
                len,
                true,
                VmObjectReadWriteOptions::NONE,
                write_routine,
            )
        }
        .0
    }

    /// Returns whether this paged VMO is a child slice.
    #[inline]
    pub fn is_slice(&self) -> bool {
        (self.vmo.options() & Self::SLICE) != 0
    }

    /// Returns whether this paged VMO is a reference child.
    #[inline]
    pub fn is_reference(&self) -> bool {
        (self.vmo.options() & Self::REFERENCE) != 0
    }

    /// Does this VMO have any children that can see pages owned by this VMO (i.e. pages held by
    /// its `VmCowPages` page list).
    ///
    /// # Panics
    ///
    /// Debug-asserts that `self` is not a reference child (`!self.is_reference()`).
    pub fn children_cannot_access_pages(&self) -> bool {
        // If this is a reference whose parent has gone away, then `reference_list` can contain
        // sibling references. Only consider actual children for this check.
        debug_assert!(!self.is_reference());
        ksync::lock!(let guard = self.lock());
        // There are two cases to consider here:
        // - If there is a hidden node above this node in the parent chain, this node can only be a
        // leaf in the `VmCowPages` hierarchy tree. So its page list can only be seen by any
        // references/slices, hence the check for `reference_list.is_empty()`.
        // `cow_pages.has_no_children_locked()` will always be true for this case.
        // - If there is no hidden node, then a CoW clone can exist below this node and can see its
        // pages, so we need to check for all types of children, both children represented in the
        // CoW tree, and also the reference list.
        //
        // SAFETY: `guard` holds `self`'s own VMO lock, which guards `self.reference_list`.
        unsafe { self.reference_list.get(guard.token()) }.is_empty()
            && self.cow_pages.has_no_children_locked(guard.token())
    }

    /// Initializes a `VmObjectPaged` backed by `cow_pages` in the pre-allocated storage `vmo_mem`
    /// and finalizes its creation: sets the backlink, transitions `cow_pages` to `Alive`, and
    /// registers `vmo` in the global VMO list.
    ///
    /// # Safety
    ///
    /// - `cow_pages` must not be hidden, must be in `LifeCycle::Init`, must have no paged
    ///   backlink, and no other `VmObjectPaged` may refer to it.
    /// - `(options & Self::REFERENCE) == 0`.
    unsafe fn finish_create(
        vmo_mem: UninitVmObjectPaged,
        options: u32,
        cow_pages: RefPtr<VmCowPages>,
    ) -> RefPtr<VmObjectPaged> {
        // SAFETY: Per `# Safety`, `cow_pages` is not hidden, has no paged backlink, and no other
        // `VmObjectPaged` refers to it, and `(options & Self::REFERENCE) == 0`. Below, before
        // `vmo` is published or dropped, `vmo` is installed as `cow_pages`'s paged backlink and
        // `cow_pages` is transitioned to `Alive`. `VmCowRange::new(0, u64::MAX)` is the range of a
        // non-slice VMO, and `ARCH_MMU_FLAG_CACHED` is statically asserted within
        // `ZX_CACHE_POLICY_MASK` and is the default cache policy of a paged VMO.
        let vmo = unsafe {
            vmo_mem.init(options, cow_pages, VmCowRange::new(0, u64::MAX), ARCH_MMU_FLAG_CACHED)
        };

        // This creation has succeeded. Must wire up the cow pages and *then* place in the globals
        // list.
        {
            ksync::lock!(let mut guard = vmo.lock());
            let token = guard.as_mut().token_mut();
            // SAFETY: `token` witnesses `vmo`'s lock (`vmo.cow_pages`'s lock), and `vmo` is a
            // freshly initialized `VmObjectPaged` with full enclosing allocation provenance whose
            // `destroy` clears the backlink under `vmo.cow_pages`'s lock.
            unsafe { vmo.cow_pages().set_paged_backlink_locked(token, NonNull::new(vmo.as_raw())) };
            vmo.cow_pages().transition_to_alive_locked(token);
        }
        // SAFETY: `vmo` is in no global list, and only this function adds it to one. The local
        // `RefPtr` keeps it alive, so its `destroy` cannot run before it is added. It is a fully
        // initialized, pinned heap object that `destroy` removes from the list before it is freed.
        unsafe { vmo.vmo.add_to_global_list() };
        vmo
    }

    // Kept out of line so that `create` and `create_from_wired_pages_raw` share one copy.
    #[inline(never)]
    fn create_common(
        pmm_alloc_flags: u32,
        mut options: u32,
        size: u64,
    ) -> Result<RefPtr<VmObjectPaged>, Status> {
        debug_assert!(
            (options
                & (Self::CONTIGUOUS
                    | Self::CAN_BLOCK_ON_PAGE_REQUESTS
                    | Self::REFERENCE
                    | Self::SLICE))
                == 0
        );

        // Cannot be resizable and pinned, otherwise we will lose track of the pinned range.
        if (options & Self::RESIZABLE) != 0 && (options & Self::ALWAYS_PINNED) != 0 {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        if (pmm_alloc_flags & pmm::ALLOC_FLAG_CAN_WAIT) != 0 {
            options |= Self::CAN_BLOCK_ON_PAGE_REQUESTS;
        }

        // make sure size is page aligned
        if !::page::is_page_rounded(size as usize) {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }
        if size > VmObject::MAX_SIZE {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }

        // This function isn't used to create slices or pager-backed VMOs, so VmCowPageOptions can
        // be NONE.
        let cow_pages = VmCowPages::create(
            VmCowPagesOptions::NONE,
            pmm_alloc_flags,
            size,
            (options & Self::DISCARDABLE) != 0,
        )?;

        let vmo_mem = UninitVmObjectPaged::alloc()?;
        // SAFETY: `cow_pages` is the freshly created node that `VmCowPages::create` just returned,
        // in `LifeCycle::Init`, created without `VmCowPagesOptions::HIDDEN`, with no backlink or
        // other `VmObjectPaged` referring to it. `(options & Self::REFERENCE) == 0` because
        // `create` rejects `Self::REFERENCE` and `create_from_wired_pages_raw` passes `0`.
        let vmo = unsafe { Self::finish_create(vmo_mem, options, cow_pages) };

        // The object is now 'fully created' and can now fulfill any ALWAYS_PINNED request.
        // Although this allows anyone who is walking the AllVmosList to see this VMO prior to its
        // pages being committed, this is fine as they are not the user depending on the pinning. If
        // this fails we can still tear down the whole object and `VmObjectPaged::destroy` handles
        // destruction without successfully committing and pinning our pages.
        if (options & Self::ALWAYS_PINNED) != 0 {
            vmo.commit_range_pinned(0, size, /*write=*/ true)?;
        }

        Ok(vmo)
    }

    fn create_with_source_common(
        src: RefPtr<PageSource>,
        mut options: u32,
        size: u64,
    ) -> Result<RefPtr<VmObjectPaged>, Status> {
        // Caller must check that size is page aligned.
        debug_assert!(::page::is_page_rounded(size as usize));
        debug_assert!((options & (Self::ALWAYS_PINNED | Self::REFERENCE | Self::SLICE)) == 0);

        // The cow pages will have a page source, so blocking is always possible.
        options |= Self::CAN_BLOCK_ON_PAGE_REQUESTS;

        let mut cow_options = VmCowPagesOptions::PAGE_SOURCE_ROOT;

        if (options & Self::CONTIGUOUS) != 0 {
            cow_options |= VmCowPagesOptions::CANNOT_DECOMMIT_ZERO_PAGES;
        }

        if src.properties().is_user_pager {
            cow_options |= VmCowPagesOptions::USER_PAGER_BACKED_ROOT;
        }

        let cow_pages = VmCowPages::create_external(src, cow_options, size)?;
        let vmo_mem = UninitVmObjectPaged::alloc()?;
        // SAFETY: `cow_pages` is the freshly created node that `VmCowPages::create_external` just
        // returned, in `LifeCycle::Init`, created without `VmCowPagesOptions::HIDDEN`, with no
        // backlink or other `VmObjectPaged` referring to it. `(options & Self::REFERENCE) == 0`
        // because `create_external` rejects `Self::REFERENCE` and `create_contiguous` passes
        // `Self::CONTIGUOUS`.
        Ok(unsafe { Self::finish_create(vmo_mem, options, cow_pages) })
    }

    /// Create a new paged VMO.
    pub fn create(
        pmm_alloc_flags: u32,
        options: u32,
        size: u64,
    ) -> Result<RefPtr<VmObjectPaged>, Status> {
        if (options
            & (Self::CONTIGUOUS | Self::CAN_BLOCK_ON_PAGE_REQUESTS | Self::REFERENCE | Self::SLICE))
            != 0
        {
            // Force callers to use `create_contiguous` / `create_external` / `create_child_*`
            // instead.
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        Self::create_common(pmm_alloc_flags, options, size)
    }

    /// Create a VMO backed by a contiguous range of physical memory.  The
    /// returned vmo has all of its pages committed, and does not allow
    /// decommitting them.
    pub fn create_contiguous(
        pmm_alloc_flags: u32,
        size: u64,
        alignment_log2: u8,
    ) -> Result<RefPtr<VmObjectPaged>, Status> {
        debug_assert!(u32::from(alignment_log2) < u64::BITS);
        // make sure size is page aligned
        if !::page::is_page_rounded(size as usize) {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }
        if size > VmObject::MAX_SIZE {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }

        // For contiguous VMOs, we need a PhysicalPageProvider to reclaim specific loaned physical
        // pages on commit.
        let (page_source, provider) =
            PhysicalPageProvider::create_page_source(size).map_err(|_| Status::NO_MEMORY)?;

        let vmo = match Self::create_with_source_common(page_source.clone(), Self::CONTIGUOUS, size)
        {
            Ok(vmo) => vmo,
            Err(status) => {
                core::hint::cold_path();
                // Ensure to close the page source we created, as it will not get closed by the
                // VmCowPages since that creation failed.
                page_source.close();
                return Err(status);
            }
        };

        if size == 0 {
            return Ok(vmo);
        }

        stack_pin_init!(let page_list = VmPageDoublyLinkedList::new());

        let num_pages = (size / (::page::SIZE as u64)) as usize;
        let Ok(pa) =
            pmm::alloc_contiguous(num_pages, pmm_alloc_flags, alignment_log2, page_list.as_mut())
        else {
            core::hint::cold_path();
            ltracef!("failed to allocate enough pages (asked for {})\n", num_pages);
            return Err(Status::NO_MEMORY);
        };
        // No `return` or `?` inside the lock scope: every way out goes through the end of the
        // block, so that the lock is released in one place.
        let result = {
            ksync::lock!(let mut guard = vmo.lock());
            let token = guard.as_mut().token_mut();
            // Add them to the appropriate range of the object, this takes ownership of all the
            // pages regardless of outcome.
            // This is a newly created VMO with a page source, so we don't expect to be overwriting
            // anything in its page list.
            // SAFETY: `token` witnesses `vmo`'s lock (`vmo.cow_pages`'s lock), `page_list` holds
            // exclusively owned `ALLOC` pages allocated by `pmm::alloc_contiguous` for this VMO
            // with no live aliases or references, `deferred` is `None` (no raw traversal callback
            // of `cow_pages`'s `page_list` is running), and with `zero = true` each page's
            // physical frame is writable through the physmap with no concurrent accesses.
            let result = unsafe {
                vmo.cow_pages().add_new_pages_locked(
                    token,
                    0,
                    page_list.as_mut(),
                    CanOverwriteSlot::Empty,
                    true,
                    None,
                )
            };
            if result.is_ok() {
                // SAFETY: `provider` points to the live, aligned, initialized
                // `PhysicalPageProvider` owned by `page_source` (kept alive above) with no `&mut`
                // aliases.
                let provider_ref = unsafe { provider.as_ref() };
                // SAFETY: First and only call to `init_ptrs`; `vmo.cow_pages()` owns `page_source`
                // and stays live until `page_source` is detached/closed under `vmo.cow_pages()`'s
                // lock, and `vmo.cow_pages()` now owns the `size`-byte contiguous allocation rooted
                // at `pa`.
                unsafe { provider_ref.init_ptrs(vmo.cow_pages(), &page_source, pa) };
            }
            result
        };
        result?;

        Ok(vmo)
    }

    /// Create a new paged VMO backed by an external `PageSource`.
    pub fn create_external(
        src: RefPtr<PageSource>,
        options: u32,
        size: u64,
    ) -> Result<RefPtr<VmObjectPaged>, Status> {
        // Only user pagers create external VMOs. `supply_pages` relies on this: a VMO that is not
        // contiguous never has a physical page provider as its page source.
        assert!(src.properties().is_user_pager);
        if (options
            & (Self::DISCARDABLE
                | Self::CAN_BLOCK_ON_PAGE_REQUESTS
                | Self::ALWAYS_PINNED
                | Self::REFERENCE
                | Self::SLICE))
            != 0
        {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        // make sure size is page aligned
        if !::page::is_page_rounded(size as usize) {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }
        if size > VmObject::MAX_SIZE {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }

        // External VMOs always support delayed PMM allocations, since they already have to tolerate
        // arbitrary waits for pages due to the PageSource.
        Self::create_with_source_common(src, options | Self::CAN_BLOCK_ON_PAGE_REQUESTS, size)
    }

    /// Resets any pager VMO modification statistics.
    pub fn reset_pager_vmo_stats(&self) {
        ksync::lock!(let mut guard = self.lock());
        self.cow_pages.reset_pager_vmo_stats_locked(guard.as_mut().token_mut());
    }

    /// Creates a VMO from `size` bytes of wired pages starting at `data`.
    ///
    /// Creating a VMO using this method is destructive. Once the VMO is released, its
    /// pages will be released into the general purpose page pool, so it is not possible
    /// to create multiple VMOs for the same region using this method.
    ///
    /// `exclusive` indicates whether or not the created vmo should have exclusive access to
    /// the pages. If `exclusive` is true, then `data` will be unmapped from the
    /// kernel address space (unless they lie in the physmap).
    ///
    /// # Safety
    ///
    /// If `size > 0`:
    /// - `data` and `size` must be page-aligned, `data.addr().get() + size` and the translated
    ///   physical range `[start_paddr, start_paddr + size)` must not overflow `usize`, and
    ///   `[data, data + size)` must be backed by physically contiguous, wired PMM-managed kernel
    ///   pages that have not already been wrapped in a VMO.
    /// - If `exclusive` is true (or once the returned VMO is released), no code or live Rust
    ///   reference may access `[data, data + size)` (or any other alias to those pages) after it is
    ///   unmapped or freed. When `exclusive` is true and `data` is outside the physmap, early
    ///   VM/MMU/TLB init must be complete, `[data, data + size)` must lie within `kernel_aspace`'s
    ///   non-aliased canonical bounds, and unmapping any partially covered large page must be safe.
    pub unsafe fn create_from_wired_pages_raw(
        data: NonNull<u8>,
        size: usize,
        exclusive: bool,
    ) -> Result<RefPtr<VmObjectPaged>, Status> {
        ltracef!("data {:p}, size {}\n", data.as_ptr(), size);

        let vmo = Self::create_common(pmm::ALLOC_FLAG_ANY, 0, size as u64)?;

        if size > 0 {
            assert!(::page::is_page_rounded(size));
            assert!(::page::is_page_rounded(data.addr().get()));

            // Do a direct lookup of the physical pages backing the range of
            // the kernel that these addresses belong to and jam them directly
            // into the VMO.
            //
            // NOTE: This relies on the kernel not otherwise owning the pages.
            // If the setup of the kernel's address space changes so that the
            // pages are attached to a kernel VMO, this will need to change.

            let start_paddr = vaddr_to_paddr(data.as_ptr().cast());
            assert!(start_paddr.0 != 0);
            let end_paddr = start_paddr.0.wrapping_add(size);

            ksync::lock!(let mut guard = vmo.lock());
            let token = guard.as_mut().token_mut();
            let page_size = ::page::SIZE;
            let num_pages = size / page_size;

            for count in 0..num_pages {
                let pa = PAddr(start_paddr.0 + count * page_size);
                let Some(page) = pmm::paddr_to_vm_page(pa) else {
                    panic!("paddr_to_vm_page failed for {:#x}", pa.0);
                };

                let page_state = page.state();
                if page_state == VmPageState::WIRED {
                    pmm::node().unwire_page(page);
                } else {
                    // This function is only valid for memory in the boot image,
                    // which should all be wired.
                    panic!(
                        "page used to back static vmo in unusable state: paddr {:#x} state {}",
                        pa.0,
                        page_state.index()
                    );
                }
                // This is a newly created anonymous VMO, so we expect to be overwriting zeros. A
                // newly created anonymous VMO with no committed pages has implicitly zero content.
                // SAFETY: `token` witnesses `vmo`'s lock (`vmo.cow_pages`'s lock), `page` was just
                // transitioned to `ALLOC` by `unwire_page` and is exclusively owned here,
                // `zero = false` is valid for an anonymous non-user-pager VMO, `deferred` is
                // `None`, and no live `page_list` reference or raw traversal callback is active.
                let old = match unsafe {
                    vmo.cow_pages().add_new_page_locked(
                        token,
                        (count * page_size) as u64,
                        page,
                        CanOverwriteSlot::Empty,
                        false,
                        None,
                    )
                } {
                    Ok(old) => old,
                    Err(status) => panic!(
                        "add_new_page_locked failed ({:?}) on page {} of {} at {:#x} from \
                         [{:#x}, {:#x})",
                        status, count, num_pages, pa.0, start_paddr.0, end_paddr,
                    ),
                };
                debug_assert!(!old.is_page_or_ref());
                debug_assert!(!{
                    // SAFETY: `token` witnesses `vmo`'s lock, keeping `page` valid and owned by
                    // `vmo` with no concurrent mutation.
                    unsafe { page.as_ref() }.is_loaned()
                });
            }

            if exclusive && !is_physmap_addr(VAddr(data.addr().get())) {
                // unmap it from the kernel
                // NOTE: this means the image can no longer be referenced from original pointer
                // SAFETY: Early MMU init is complete, `data` and `size` are page-aligned kernel
                // virtual addresses, and per `# Safety` nothing relies on `data` staying mapped
                // afterwards.
                let status = unsafe {
                    VmAspace::kernel_aspace().arch_aspace().unmap(
                        data.addr().get(),
                        num_pages,
                        ARCH_UNMAP_OPTION_NONE,
                    )
                };
                assert!(status.is_ok(), "arch_aspace().unmap failed: {:?}", status);
            }
            if !exclusive {
                // Pin all the pages as we must never decommit any of them since they are shared
                // elsewhere.
                assert!(vmo.cow_range.offset == 0);
                // SAFETY: `token` witnesses `vmo`'s lock (`vmo.cow_pages`'s lock).
                let status = unsafe {
                    vmo.cow_pages().pin_range_locked(token, VmCowRange::new(0, size as u64))
                };
                assert!(status.is_ok(), "pin_range_locked failed: {:?}", status);
            }
        }

        Ok(vmo)
    }

    /// Exposed for testing.
    pub fn debug_get_cow_pages(&self) -> Option<RefPtr<VmCowPages>> {
        Some(self.cow_pages.clone())
    }

    /// Returns a reference to this paged VMO's backing `VmCowPages`.
    #[inline]
    pub(super) fn cow_pages(&self) -> &VmCowPages {
        &self.cow_pages
    }

    /// Returns the lockdep lock order of this paged VMO's backing `VmCowPages` lock.
    #[inline]
    pub(crate) fn lock_order(&self) -> u64 {
        self.cow_pages().lock_order()
    }

    /// Acquires this VMO's lock with `CriticalMutexOrderedPolicy` at `self.lock_order()`, matching
    /// C++ `AssertOrderedLock` for operations that may walk ancestor `VmCowPages` locks.
    #[inline]
    fn lock_ordered(
        &self,
    ) -> impl PinInit<
        KMutexGuard<'_, VmObjectLockClass, TrackedCriticalMutex, CriticalMutexOrderedPolicy>,
        Infallible,
    > {
        self.lock_ref().lock_policy_with::<CriticalMutexOrderedPolicy>(self.lock_order() as usize)
    }

    /// See the comments on `PriorityChanger` for how to use this object.
    pub fn make_priority_changer(&self, delta: i64) -> impl PinInit<PriorityChanger<'_>> {
        PriorityChanger::new(self.cow_pages(), delta)
    }

    /// Constructs and returns a `DeferredOps` that can be passed into other methods on this VMO
    /// that require one. Must be constructed, and dropped, without the VMO lock held.
    #[inline]
    pub fn make_deferred_ops(&self) -> impl PinInit<DeferredOps<'_>> {
        DeferredOps::new(self.cow_pages())
    }

    /// Marks the VMO as modified if the VMO tracks modified state (only supported for pager-backed
    /// VMOs).
    ///
    /// # Safety
    ///
    /// The caller must ensure `token` witnesses ownership of `self`'s own VMO lock (not another
    /// VMO's).
    #[inline]
    pub unsafe fn mark_modified_locked(&self, token: &mut LockToken<'_, VmObjectLockClass>) {
        self.cow_pages().mark_modified_locked(token)
    }

    /// Returns whether every page in `[offset, offset + len)` is committed in `self`'s cow pages
    /// and marked `Dirty`.
    ///
    /// Intended for debug assertions on dirty-tracked VMOs.
    ///
    /// # Safety
    ///
    /// The caller must ensure `token` witnesses ownership of `self`'s own VMO lock (not another
    /// VMO's).
    #[inline]
    pub(crate) unsafe fn debug_is_range_dirty_locked(
        &self,
        token: &LockToken<'_, VmObjectLockClass>,
        offset: u64,
        len: u64,
    ) -> bool {
        if let Some(cow_range) = self.get_cow_range(offset, len) {
            // SAFETY: `self.cow_pages()` shares `self`'s VMO lock, and per `# Safety` `token`
            // witnesses ownership of `self`'s own VMO lock.
            return unsafe { self.cow_pages().debug_is_range_dirty_locked(token, cow_range) };
        }
        false
    }

    /// Gets a reference to a [`LookupCursor`] for the specified range in the VMO. The returned
    /// cursor and all the items returned by the cursor are only valid as long as the lock is
    /// contiguously held.
    ///
    /// The requested range must be fully inside the VMO, and if a cursor is returned the caller
    /// can assume that all offsets up to `max_len` can be queried. Pages returned by the cursor
    /// itself might be from this VMO or a parent, depending on actual cursor methods used.
    ///
    /// `offset` and `max_len` must be page-aligned, and `max_len` must be non-zero.
    ///
    /// A method of the cursor may acquire the lock of each ancestor of `self.cow_pages` in turn,
    /// so callers must uphold the locking rules of `VmCowPages::get_lookup_cursor_locked`
    /// (blockable context, no spinlocks or active `ChainLockTransaction`, no ancestor locks held,
    /// and under lockdep `self`'s lock acquired with
    /// `CriticalMutexOrderedPolicy(self.lock_order())`).
    ///
    /// See [`LookupCursor`].
    ///
    /// # Safety
    ///
    /// * The caller must ensure `token` is for the lock of this VMO.
    /// * The cow pages of this VMO must be `LifeCycle::Alive` and must not be a hidden node.
    #[inline]
    pub unsafe fn get_lookup_cursor_locked<'a>(
        &'a self,
        token: &'a mut LockToken<'_, VmObjectLockClass>,
        offset: u64,
        max_len: u64,
    ) -> impl PinInit<LookupCursor<'a>, Status> {
        let init = move |slot: *mut LookupCursor<'a>| {
            // Move the token out of the closure, so that the cursor borrows it for `'a` rather
            // than reborrowing it for the duration of this call.
            let token = token;
            // SAFETY: Per the contract of `pin_init_from_closure`, `slot` is valid, pinned,
            // uninitialized storage for a `LookupCursor`. Per `# Safety` `token` is for the lock of
            // this VMO, and `self.cow_pages` is `LifeCycle::Alive` and not a hidden node.
            unsafe { self.init_lookup_cursor_locked(slot, token, offset, max_len) }
        };
        // SAFETY: `init` initializes `slot` when it returns `Ok`, and leaves it uninitialized when
        // it returns `Err`.
        unsafe { pin_init_from_closure(init) }
    }

    /// Initializes `slot` with the cursor that `get_lookup_cursor_locked` describes. On `Err`,
    /// `slot` is left uninitialized.
    ///
    /// # Safety
    ///
    /// `slot` must be valid, pinned, uninitialized storage for a `LookupCursor`, `token` must be
    /// for the lock of this VMO, and `self.cow_pages` must be `LifeCycle::Alive` and not a hidden
    /// node.
    // Out of line so that the initializer returned by `get_lookup_cursor_locked` is a single call
    // that takes its arguments in registers. Otherwise every caller keeps the captured arguments
    // on its stack for an out-of-line copy of the initializer.
    #[inline(never)]
    unsafe fn init_lookup_cursor_locked<'a>(
        &'a self,
        slot: *mut LookupCursor<'a>,
        token: &'a mut LockToken<'_, VmObjectLockClass>,
        offset: u64,
        max_len: u64,
    ) -> Result<(), Status> {
        // The cow range is `offset` and `max_len` translated by the page-aligned offset of this
        // VMO in its cow pages, so it is page aligned as `offset` and `max_len` are.
        let Some(cow_range) = self.get_cow_range(offset, max_len) else {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        };
        // SAFETY: Per `# Safety`, `slot` is valid, pinned, uninitialized storage for a
        // `LookupCursor`, `token` is for the lock of this VMO (which is the lock of its cow
        // pages), and `self.cow_pages` is `LifeCycle::Alive` and not a hidden node.
        unsafe { self.cow_pages().get_lookup_cursor_locked(token, cow_range).__pinned_init(slot) }
    }

    /// Translate a range in this `VmObject` to a `VmCowRange` in `cow_pages`.
    ///
    /// The translated range might extend beyond the end of the `cow_pages` object. This function
    /// will return `None` if the translated range might have included pages in `cow_pages` that
    /// should not be referenced by this `VmObject` (e.g., if this `VmObject` is a slice
    /// reference).
    #[inline]
    fn get_cow_range(&self, offset: u64, len: u64) -> Option<VmCowRange> {
        if ::range_check::in_range_max(offset, len, self.cow_range.len) {
            Some(VmCowRange::new(offset + self.cow_range.offset, len))
        } else {
            core::hint::cold_path();
            None
        }
    }

    /// Similar to `get_cow_range`, but also checks for being within the range of the cow pages
    /// size.
    ///
    /// # Safety
    ///
    /// The caller must ensure `token` witnesses ownership of `self`'s own VMO lock (not another
    /// VMO's).
    #[inline]
    unsafe fn get_cow_range_size_check_locked(
        &self,
        token: &LockToken<'_, VmObjectLockClass>,
        offset: u64,
        len: u64,
    ) -> Option<VmCowRange> {
        // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own VMO lock.
        if ::range_check::in_range_max(offset, len, unsafe { self.size_locked(token) }) {
            Some(VmCowRange::new(offset + self.cow_range.offset, len))
        } else {
            core::hint::cold_path();
            None
        }
    }

    /// Creates a reference child of `self`, returning it and whether it is the first child of
    /// `self`. If `is_slice` is true, the child is a slice over `(offset, size)`; otherwise it
    /// spans all of `self.cow_pages`.
    fn create_child_reference_common(
        &self,
        mut options: u32,
        is_slice: bool,
        offset: u64,
        size: u64,
        copy_name: bool,
    ) -> Result<(RefPtr<VmObject>, bool), Status> {
        // If this VMO is contiguous then we allow creating an uncached slice. When zeroing pages
        // that are reclaimed from having been loaned from a contiguous VMO, we will zero the pages
        // and flush the zeroes to RAM.
        let allow_uncached = (options & Self::CONTIGUOUS) != 0;
        options |= Self::REFERENCE;

        if self.can_block_on_page_requests() {
            options |= Self::CAN_BLOCK_ON_PAGE_REQUESTS;
        }

        // Reference shares the same VmCowPages as the parent.
        let result = {
            // Bound outside `'locked` so that every exit releases the lock through one epilogue.
            ksync::lock!(let mut guard = self.lock());
            let token = guard.as_mut().token_mut();

            'locked: {
                let range = if is_slice {
                    // Slice must be wholly contained. `get_cow_range_size_check_locked` reads the
                    // size under the lock, which is held until the slice is created.
                    // SAFETY: `token` witnesses `self`'s own VMO lock.
                    let range =
                        unsafe { self.get_cow_range_size_check_locked(token, offset, size) };
                    let Some(range) = range else {
                        break 'locked Err(Status::INVALID_ARGS);
                    };
                    // Forbid creating children of resizable VMOs. This restriction may be lifted
                    // in the future.
                    if self.is_resizable() {
                        break 'locked Err(Status::NOT_SUPPORTED);
                    }
                    range
                } else {
                    VmCowRange::new(0, u64::MAX)
                };

                // SAFETY: `token` witnesses `self`'s own VMO lock.
                let cache_policy = unsafe { self.vmo.get_mapping_cache_policy_locked(token) };
                // We know that we are not contiguous so we should not be uncached either.
                if cache_policy != ARCH_MMU_FLAG_CACHED && !allow_uncached {
                    break 'locked Err(Status::BAD_STATE);
                }

                // Once all fallible checks are performed, construct the VmObjectPaged.
                // `range` must uphold `cow_range`'s safety invariant.
                assert!(
                    range == VmCowRange::new(0, u64::MAX)
                        || (range.is_page_aligned()
                            && range.offset.checked_add(range.len).is_some())
                );
                let vmo_mem = match UninitVmObjectPaged::alloc() {
                    Ok(mem) => mem,
                    Err(status) => break 'locked Err(status),
                };
                // SAFETY: By `self.cow_pages`'s safety invariant, it is not hidden and is alive.
                // `options` has `Self::REFERENCE` set above, and below, before `vmo` is published
                // or dropped, its parent and child-list links are set and it is pushed onto the
                // reference list of `self.cow_pages`'s paged backlink. `range` upholds
                // `cow_range`'s safety invariant, as asserted above. `cache_policy` came from
                // `get_mapping_cache_policy_locked`, so it is within `ZX_CACHE_POLICY_MASK` and is
                // `self`'s policy, which the shared `VmCowPages` memory allows.
                let vmo =
                    unsafe { vmo_mem.init(options, self.cow_pages.clone(), range, cache_policy) };

                let first_child = {
                    ksync::lock!(let mut child_guard = self.vmo.child_list_lock().lock());
                    let token = child_guard.as_mut().token_mut();
                    // SAFETY: `token` witnesses the singleton `VmObject::ChildListLock`, which
                    // guards `vmo.parent`. `self` is a live `VmObjectPaged` that re-homes or drops
                    // its children under that lock before it is freed.
                    *unsafe { vmo.parent.get_mut(token) } = Some(self.non_null_exposed());
                    // SAFETY: `token` witnesses the singleton `VmObject::ChildListLock`. `self` and
                    // `vmo` are both `VmObjectPaged`, and `vmo` is distinct from `self` and in no
                    // child list. `vmo`'s own `destroy` removes it from its parent, and `self`'s
                    // `destroy` re-homes it under this lock, so it is unlinked from `self` before
                    // either is freed.
                    unsafe { self.vmo.add_child_locked(token, &vmo.vmo) }
                };

                // Also insert into the reference list. The reference should only be inserted in the
                // list of the object that `self.cow_pages` has the backlink to, i.e. the notional
                // "owner" of the VmCowPages. As a consequence of this, in the case of nested
                // references, the reference relationship can look different from the parent->child
                // relationship, which instead mirrors the child creation calls as specified by the
                // user (this is true for all child types).
                // SAFETY: `token` witnesses `self.cow_pages`'s lock, and nothing calls
                // `RefPtr::from_ref` or `RefPtr::add_ref` on the result.
                let paged_owner = unsafe { self.cow_pages.get_paged_backlink_locked(token) };
                // The VmCowPages we point to should have a valid backlink, either to us or to our
                // parent (if we are a reference).
                let paged_owner = paged_owner
                    .expect("live VmObjectPaged must have a paged backlink on its VmCowPages");
                // If this object is not a reference, the `paged_owner` we computed should be the
                // same as `self`.
                debug_assert!(self.is_reference() || ptr::eq(paged_owner, self));
                // SAFETY: `paged_owner` is the `Some(paged)` backlink of `self.cow_pages`, which by
                // `VmCowPages::set_paged_backlink_locked`'s `# Safety` has
                // `paged.cow_pages == self.cow_pages`. So `paged_owner` shares `self.cow_pages`,
                // and `token` witnesses the lock guarding `paged_owner.reference_list`.
                let list_ptr = unsafe { paged_owner.reference_list.as_ptr(token) }.cast_mut();
                // SAFETY: `list_ptr` comes from `KCell::as_ptr`, so it is non-null, aligned, and
                // carries write provenance to the live, initialized list in `paged_owner`. Nothing
                // else borrows that list while `token`'s lock is held. `paged_owner` is a pinned
                // heap object, so the list is pinned.
                let list = unsafe { Pin::new_unchecked(&mut *list_ptr) };
                // SAFETY: `vmo` is a new `VmObjectPaged` sharing `paged_owner`'s `VmCowPages` lock
                // and in no reference list, and its own `destroy` removes it from the list it is in
                // before it is freed. For `from_exposed_paged`, `vmo` is a new pinned heap object
                // whose allocation provenance was exposed at construction, and its `destroy`
                // removes it from the list under the shared `VmCowPages` lock before it is freed,
                // so it stays live for as long as the list can dereference the returned pointer.
                unsafe { list.push_back_raw(UnmanagedVmoPtr::from_exposed_paged(&vmo)) };

                if copy_name {
                    // SAFETY: `vmo` shares `self.cow_pages`, so `token` witnesses both `self`'s and
                    // `vmo`'s own VMO locks.
                    unsafe { vmo.vmo.copy_name_locked(&self.vmo, token) };
                }
                Ok((vmo, first_child))
            }
        };
        let (vmo, first_child) = match result {
            Ok(created) => created,
            Err(status) => {
                core::hint::cold_path();
                return Err(status);
            }
        };

        // Add to the global list now that fully initialized.
        // SAFETY: `vmo` is in no global list, and only this function adds it to one. The local
        // `RefPtr` keeps it alive, so its `destroy` cannot run before it is added. It is a fully
        // initialized, pinned heap object that `destroy` removes from the list before it is freed.
        unsafe { vmo.vmo.add_to_global_list() };

        Ok((VmObjectPaged::into_vm_object(vmo), first_child))
    }

    /// This is a debug only state that is used to simplify assertions and validations around
    /// blocking on page requests. If false no operations on this VMO will ever fill out the
    /// `PageRequest` that is passed in, and will never block in ops like `commit_range` that say
    /// they might block. This creates a carve-out that is necessary as kernel internals need to
    /// call VMO operations that might block on VMOs that they know won't block, and not have
    /// assertions spuriously trip. This acts as the union of user pager backed VMOs, as well as
    /// VMOs that might wait on internal kernel page sources.
    #[inline]
    fn can_block_on_page_requests(&self) -> bool {
        (self.vmo.options() & Self::CAN_BLOCK_ON_PAGE_REQUESTS) != 0
    }

    /// Returns the memory attributed to the byte range `[offset, offset + len)` in the reference
    /// owner's (`VmCowPages`) offset space.
    ///
    /// `self` must be a reference (or slice, which is a reference internally). Unlike
    /// [`VmObjectInterface::get_attributed_memory_in_reference_owner`], `offset` and `len` are not
    /// translated or clamped by a slice's window, nor are they trimmed to the owner's size. Both
    /// `offset` and `len` must be page-aligned (`page::SIZE`) without overflowing `u64`.
    ///
    /// # Panics
    ///
    /// Panics in debug builds if `!self.is_reference()`, if `offset` or `len` is not page-aligned,
    /// or if `offset + len` overflows `u64`.
    pub fn get_attributed_memory_range_in_reference_owner(
        &self,
        offset: u64,
        len: u64,
    ) -> AttributionCounts {
        debug_assert!(self.is_reference());
        ksync::lock!(let guard = self.lock_ordered());
        self.cow_pages
            .get_attributed_memory_in_range_locked(guard.token(), VmCowRange::new(offset, len))
    }

    /// See `VmObjectInterface::get_attributed_memory_in_range`.
    ///
    /// # Safety
    ///
    /// The caller must ensure `token` witnesses ownership of `self`'s own VMO lock (not another
    /// VMO's).
    unsafe fn get_attributed_memory_in_range_locked(
        &self,
        token: &LockToken<'_, VmObjectLockClass>,
        offset_bytes: u64,
        len_bytes: u64,
    ) -> AttributionCounts {
        VMO_ATTRIBUTION_QUERIES.add(1);

        // A reference never has memory attributed to it. It points to the parent's `VmCowPages`,
        // and we need to hold the invariant that we don't double-count attributed memory.
        //
        // TODO(https://fxbug.dev/42069078): Consider attributing memory to the current `VmCowPages`
        // backlink for the case where the parent has gone away.
        if self.is_reference() {
            return AttributionCounts::zero();
        }
        assert!(self.cow_range.offset == 0);
        // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own VMO lock.
        let size = unsafe { self.size_locked(token) };
        let Some(new_len_bytes) =
            ::range_check::trim_range_offset_len(offset_bytes, len_bytes, size)
        else {
            return AttributionCounts::zero();
        };

        let cow_range = self
            .get_cow_range(offset_bytes, new_len_bytes)
            .expect("trimmed range must fit in cow_range");
        self.cow_pages.get_attributed_memory_in_range_locked(token, cow_range)
    }

    /// Tears down `self` after its last reference was released and before its fields are
    /// dropped. Must be called without locks held.
    ///
    /// # Safety
    ///
    /// Must be called once, by `destroy_deferred`. `self`'s reference count is zero, and nothing
    /// may call `RefPtr::from_ref` or `RefPtr::add_ref` on `self`. After `destroy` returns, nothing
    /// but the drop of `self`'s fields reads `self`: in particular, nothing reads `self.parent` or
    /// `self.vmo`'s `children_list_len`, and the drop of `self.vmo` only checks that the child
    /// list is empty.
    // `destroy_deferred` is the only caller, so this is inlined into it to avoid an extra call and
    // stack frame.
    #[inline(always)]
    unsafe fn destroy(&self) {
        self.vmo.assert_canary();

        ltracef!("{:p}\n", self);

        // VmObjectPaged initialize must always complete and is not allowed to fail, as such it
        // should always end up in the global list (asserted by `remove_from_global_list()` below).
        self.vmo.remove_from_global_list();

        if (self.vmo.options() & Self::ALWAYS_PINNED) != 0 {
            core::hint::cold_path();
            self.unpin_always_pinned_on_destroy();
        }

        {
            ksync::lock!(let mut guard = self.lock());
            let token = guard.as_mut().token_mut();
            // SAFETY: `token` witnesses `self`'s own VMO lock, which guards `self.reference_list`.
            if !self.is_reference() && unsafe { self.reference_list.get(token) }.is_empty() {
                // SAFETY: `token` witnesses `self.cow_pages`'s lock, and the backlink is cleared.
                unsafe { self.cow_pages.set_paged_backlink_locked(token, None) };
            } else {
                core::hint::cold_path();
                // SAFETY: `token` witnesses `self`'s own VMO lock, and `self` is being destroyed
                // per `# Safety`.
                unsafe { self.clear_or_move_references_on_destroy_locked(token) };
            }
            // SAFETY: `token` witnesses `self`'s own VMO lock, which guards `self.reference_list`.
            debug_assert!(unsafe { self.reference_list.get(token) }.is_empty());
        }
        // The backlink no longer points to `self`, and every other `VmObjectPaged` sharing
        // `self.cow_pages` is reachable from the backlink: either it was before, or
        // `clear_or_move_references_on_destroy_locked` moved `self`'s reference list to the new
        // backlink.
        self.cow_pages.maybe_dead_transition();

        // SAFETY: Per `# Safety`, `destroy` runs once at reference count zero, and nothing reads
        // `self.parent` or `self.vmo`'s `children_list_len` afterwards.
        unsafe { self.rehome_children_on_destroy() };
    }

    /// Clears or moves the paged backlink and the reference list of `self` while it is destroyed.
    ///
    /// # Safety
    ///
    /// - `token` must witness `self`'s own VMO lock.
    /// - `self` must be in [`Self::destroy`].
    #[inline(never)]
    unsafe fn clear_or_move_references_on_destroy_locked(
        &self,
        token: &mut LockToken<'_, VmObjectLockClass>,
    ) {
        // Only clear the backlink if we are not a reference. A reference does not "own" the
        // VmCowPages, so in the typical case, the VmCowPages will not have its backlink set to a
        // reference. There does exist an edge case where the backlink can be a reference, which is
        // handled by the else block below.
        if !self.is_reference() {
            // SAFETY: Per `# Safety`, `token` witnesses `self.cow_pages`'s lock, and the backlink
            // is cleared.
            unsafe { self.cow_pages.set_paged_backlink_locked(token, None) };
        } else {
            // If this is a reference, we need to remove it from the original (parent) VMO's
            // reference list.
            // SAFETY: Per `# Safety`, `token` witnesses `self.cow_pages`'s lock, and nothing calls
            // `RefPtr::from_ref` or `RefPtr::add_ref` on `root_ref`.
            let root_ref = unsafe { self.cow_pages.get_paged_backlink_locked(token) };
            // The VmCowPages will have a valid backlink, either to the original VmObjectPaged or a
            // reference VmObjectPaged, as long as there is a reference that is alive. We know that
            // this is a reference.
            debug_assert!(root_ref.is_some());
            match root_ref {
                Some(root_ref) if !ptr::eq(root_ref, self) => {
                    // SAFETY: `root_ref` is `self.cow_pages`'s backlink, so `token` witnesses the
                    // lock guarding `root_ref.reference_list`, and nothing else borrows that list
                    // while it is held: `root_ref` is distinct from `self`, and only shared
                    // references to it exist. `as_ptr` points into the `UnsafeCell` of the live,
                    // initialized list, so writing through it is allowed. `root_ref` is a pinned
                    // heap object, so the list is pinned.
                    let list = unsafe {
                        Pin::new_unchecked(&mut *root_ref.reference_list.as_ptr(token).cast_mut())
                    };
                    // SAFETY: A reference is linked in the backlink's reference list from its
                    // creation, and the list moves with the backlink, so `self` is in `list`.
                    let removed = unsafe { list.erase(self) };
                    debug_assert!(removed.is_some_and(|r| ptr::eq(r.get_ref(), self)));
                }
                _ => {
                    core::hint::cold_path();
                    // It is possible for the backlink to point to `self` if the original parent
                    // went away at some point and the rest of the reference list had to be
                    // re-homed to `self`, and the backlink set to `self`. The VmCowPages was
                    // pointing to us, so clear the backlink. The backlink will get reset below if
                    // other references remain.
                    // SAFETY: Per `# Safety`, `token` witnesses `self.cow_pages`'s lock, and the
                    // backlink is cleared.
                    unsafe { self.cow_pages.set_paged_backlink_locked(token, None) };
                }
            }
        }

        // If this VMO had references, pick one of the references as the paged backlink from the
        // shared VmCowPages. Also, move the remainder of the reference list to the chosen
        // reference. Note that we're only moving the reference list over without adding the
        // references to the children list; we do not want these references to be counted as
        // children of the chosen VMO. We simply want a safe way to propagate mapping updates and
        // VmCowPages changes on hidden node addition.
        // SAFETY: Per `# Safety`, `token` witnesses `self`'s own VMO lock, which guards
        // `self.reference_list`, and `self` is a pinned heap object.
        let popped = unsafe { self.reference_list.get_pinned_mut_locked(token) }.pop_front();
        if let Some(popped) = popped {
            // We should only be attempting to reset the backlink if the owner is going away and
            // has reset the backlink above.
            // SAFETY: Per `# Safety`, `token` witnesses `self.cow_pages`'s lock, and nothing
            // calls `RefPtr::from_ref` or `RefPtr::add_ref` on the returned reference.
            debug_assert!(unsafe { self.cow_pages.get_paged_backlink_locked(token) }.is_none());
            let paged_backlink = popped.get_ref();
            // SAFETY: Per `# Safety`, `token` witnesses `self.cow_pages`'s lock. `paged_backlink`
            // is a reference sharing `self.cow_pages`, `as_raw` recovers its exposed allocation
            // provenance, and it clears or replaces the backlink in its own `destroy` before it is
            // freed.
            unsafe {
                self.cow_pages
                    .set_paged_backlink_locked(token, NonNull::new(paged_backlink.as_raw()))
            };
            // SAFETY: `paged_backlink` shares `self.cow_pages`, so `token` witnesses the lock
            // guarding its live, initialized reference list, and nothing else borrows that list
            // while it is held. It is a pinned heap object distinct from `self` (it was linked in
            // `self`'s list), so the two lists do not alias.
            let dst = unsafe {
                Pin::new_unchecked(&mut *paged_backlink.reference_list.as_mut_ptr(token))
            };
            // SAFETY: Per `# Safety`, `token` witnesses `self`'s own VMO lock, which guards
            // `self.reference_list`, and `self` is a pinned heap object.
            dst.splice(unsafe { self.reference_list.get_pinned_mut_locked(token) });
        }
    }

    /// Re-homes all children of `self` with its parent and removes `self` from its parent, while
    /// `self` is destroyed.
    ///
    /// # Safety
    ///
    /// Must be called only from [`Self::destroy`]: `destroy` runs once at reference count zero,
    /// and nothing reads `self.parent` or `self.vmo`'s `children_list_len` afterwards. That is why
    /// this may unlink `self` from its parent without clearing `self.parent`, and drain the child
    /// list without updating `children_list_len`.
    #[inline(never)]
    unsafe fn rehome_children_on_destroy(&self) {
        // Re-home all our children with any parent that we have.
        // SAFETY: Per `# Safety`, this is called only from `Self::destroy`, whose teardown contract
        // `rehome_children_locked` requires.
        if let Some((maybe_parent, zero_children)) = unsafe { self.rehome_children_locked() } {
            if zero_children {
                // The observer may call back into the parent, so `VmObject::ChildListLock` is
                // released first, as in `remove_child`.
                maybe_parent.vmo.notify_zero_children();
            }
            // Drop `maybe_parent` outside `VmObject::ChildListLock`. `destroy` is only reached from
            // `destroy_deferred` via `DeferredDeleter`'s drain loop, which keeps an active
            // `DeferredDeleteScope` installed on the current thread, so a 1->0 downref always
            // appends to that scope rather than recursing into `destroy_deferred`.
            drop(maybe_parent);
        }
    }

    /// Re-homes `self`'s children with its parent and unlinks `self` from its parent, under
    /// `VmObject::ChildListLock`. Returns a reference to the parent, if there is one and it could
    /// be upgraded, and whether the parent was left with zero children.
    ///
    /// Out of line so that `VmObject::ChildListLock` is released through one epilogue, and so that
    /// [`Self::rehome_children_on_destroy`] drops the parent reference after that lock is released.
    ///
    /// # Safety
    ///
    /// Must be called only from [`Self::rehome_children_on_destroy`], within [`Self::destroy`]:
    /// `destroy` runs once at reference count zero, and nothing reads `self.parent` or
    /// `self.vmo`'s `children_list_len` afterwards. That is why this may unlink `self` from its
    /// parent without clearing `self.parent`, and drain the child list without updating
    /// `children_list_len`.
    #[inline(never)]
    unsafe fn rehome_children_locked(&self) -> Option<(RefPtr<VmObjectPaged>, bool)> {
        ksync::lock!(let mut child_guard = self.vmo.child_list_lock().lock());
        let token = child_guard.as_mut().token_mut();
        // SAFETY: `token` witnesses the singleton `VmObject::ChildListLock`, which guards
        // `self.parent`.
        let parent = *unsafe { self.parent.get(token) };
        // SAFETY: `token` witnesses the singleton `VmObject::ChildListLock`. Per `# Safety`, `self`
        // is being destroyed, and nothing reads `self.vmo`'s `children_list_len` afterwards.
        while let Some(child_vmo_ptr) = unsafe { self.vmo.pop_front_child_locked(token) } {
            // SAFETY: Per `pop_front_child_locked`, `child_vmo_ptr` points to the live
            // offset-0 `VmObject` of a VMO while `VmObject::ChildListLock` is held, and only
            // shared references to it are formed.
            debug_assert!(unsafe { child_vmo_ptr.as_ref() }.is_paged());
            // SAFETY: Per `pop_front_child_locked`, `child_vmo_ptr` is the offset-0 `VmObject`
            // of a live VMO of the same concrete subtype as `self`, a `VmObjectPaged`, and
            // carries the full provenance of its allocation. So it is aligned for and points
            // to a `VmObjectPaged` that stays live while `VmObject::ChildListLock` is held,
            // and only shared references to it are formed.
            let child = unsafe { child_vmo_ptr.cast::<VmObjectPaged>().as_ref() };
            // SAFETY: `token` witnesses the singleton `VmObject::ChildListLock`, which guards
            // `child.parent`. `parent` stays valid for `child`: `parent` re-homes or drops its
            // children under the same lock before it is freed.
            *unsafe { child.parent.get_mut(token) } = parent;
            if let Some(parent) = parent {
                // Ignore the return since `self` is a child so we know we are not
                // transitioning from 0->1 children.
                // SAFETY: `token` witnesses the singleton `VmObject::ChildListLock`. By
                // `self.parent`'s safety invariant, `parent` is a live `VmObjectPaged` while
                // it is held. `child` is a `VmObjectPaged` distinct from `parent`, in no child
                // list, and stays live until its own `destroy` removes it from `parent`.
                // `parent`'s own `rehome_children_on_destroy` removes all its children before
                // `parent` is freed.
                let notify = unsafe { parent.as_ref().vmo.add_child_locked(token, &child.vmo) };
                debug_assert!(!notify);
            }
        }

        let parent = parent?;
        // As `parent` is a raw pointer we must ensure that if we call a method on it that
        // it lives long enough. To do so we attempt to upgrade it to a refptr, which could
        // fail if it's already slated for deletion.
        // SAFETY: By `self.parent`'s safety invariant, `parent` is a live `VmObjectPaged`
        // while `VmObject::ChildListLock` is held, and is freed by
        // `VmObjectPaged::recycle`.
        let maybe_parent = unsafe { RefPtr::make_ref_ptr_upgrade_from_raw(parent.as_ptr()) };
        // SAFETY: `token` witnesses the singleton `VmObject::ChildListLock`. By
        // `self.parent`'s safety invariant, `parent` is a live `VmObjectPaged` while it is
        // held, and `self.vmo` is linked in its child list.
        let empty =
            unsafe { parent.as_ref().vmo.drop_child_and_check_empty_locked(token, &self.vmo) };
        // Holding refptr, so the parent's child observer is notified as `remove_child`
        // would, once `child_guard` is released. Otherwise, parent is up for deletion and
        // so there's no need to notify since there is no user dispatcher to notify anyway
        // and so just drop ourselves to keep the hierarchy correct.
        maybe_parent.map(|parent| (parent, empty))
    }

    /// Unpins pages of an `ALWAYS_PINNED` VMO during destruction if any pages were pinned.
    #[cold]
    #[inline(never)]
    fn unpin_always_pinned_on_destroy(&self) {
        // It's possible that the final stage of construction of an always pinned vmo can fail, in
        // which case it might not have any pinned pages. To avoid unpinning a range that has no
        // pinned pages (which would panic), we first check if there are any pinned pages.
        if ksync::with_lock(self.lock(), |guard| {
            self.cow_pages.pinned_page_count_locked(guard.token()) != 0
        }) {
            self.unpin(0, self.size());
        } else {
            core::hint::cold_path();
            // There's no pinned pages at all. This can happen if the VMO is empty or if the
            // final stage of construction failed, leaving committed-but-unpinned pages which
            // will be cleaned up naturally when `cow_pages` is destroyed. We don't need to
            // unpin anything.
        }
    }

    /// Returns `Ok(())` if this VMO uses the default cached mapping policy, or
    /// `Err(Status::BAD_STATE)` otherwise.
    ///
    /// Kernel physmap reads, writes, and zeroes cannot operate on uncached VMOs because accessing
    /// uncached memory through the cached physmap risks cache-attribute aliasing.
    ///
    /// # Safety
    ///
    /// The caller must ensure `token` witnesses ownership of `self`'s own VMO lock (not another
    /// VMO's).
    #[inline]
    unsafe fn require_cached_locked(
        &self,
        token: &LockToken<'_, VmObjectLockClass>,
    ) -> Result<(), Status> {
        // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own VMO lock.
        if unsafe { self.vmo.get_mapping_cache_policy_locked(token) } != ARCH_MMU_FLAG_CACHED {
            core::hint::cold_path();
            return Err(Status::BAD_STATE);
        }
        Ok(())
    }

    /// Zeroes a partial range in a page. The page to zero is looked up using `page_base_offset`,
    /// and will be committed if needed. The range of `[zero_start_offset, zero_end_offset)` is
    /// relative to the page and so `[0, page::SIZE)` would zero the entire page.
    fn zero_partial_page(
        &self,
        page_base_offset: u64,
        zero_start_offset: u64,
        zero_end_offset: u64,
    ) -> Result<(), Status> {
        debug_assert!(zero_start_offset <= zero_end_offset);
        debug_assert!(zero_end_offset <= (::page::SIZE as u64));
        debug_assert!(::page::is_page_rounded(page_base_offset as usize));

        {
            ksync::lock!(let guard = self.lock_ordered());
            let token = guard.token();

            // Zeroing a range behaves as if it were an efficient `zx_vmo_write`. As we cannot
            // write to an uncached VMO, we also cannot zero an uncached VMO.
            // SAFETY: `token` witnesses `self`'s own VMO lock.
            unsafe { self.require_cached_locked(token) }?;

            // Translate the page into the offset space of `cow_pages`, which differs from the
            // offset space of this VMO if this is a slice.
            // SAFETY: `token` witnesses `self`'s own VMO lock.
            let Some(cow_range) = (unsafe {
                self.get_cow_range_size_check_locked(token, page_base_offset, ::page::SIZE as u64)
            }) else {
                return Err(Status::OUT_OF_RANGE);
            };

            if self.cow_pages.page_would_read_zero_locked(token, cow_range.offset) {
                // Consider replacing this with a more appropriate generic API when one is
                // available. This is already considered zero so no need to redundantly zero again.
                return Ok(());
            }
        }

        // Need to actually zero out bytes in the page.
        self.zero_partial_page_slow(
            page_base_offset + zero_start_offset,
            (zero_end_offset - zero_start_offset) as usize,
        )
    }

    /// Slow path of `zero_partial_page` that commits and zeroes `[offset, offset + len)`.
    ///
    /// Outlined so that the `page_would_read_zero_locked` fast path in `zero_partial_page` does
    /// not allocate `read_write_internal`'s `MultiPageRequest` / `DeferredOps` stack frame.
    #[inline(never)]
    fn zero_partial_page_slow(&self, offset: u64, len: usize) -> Result<(), Status> {
        let zero_routine = |dst: *mut u8,
                            _offset: usize,
                            copy_len: usize|
         -> Result<(), UserCopyCaptureFaultsError> {
            // We're zeroing the *kernel* address of an allocated page, so we know that this cannot
            // fault. Relaxed atomic stores may not be the most efficient, but we don't expect to
            // be doing this very often.
            // SAFETY: By `read_write_internal`'s `# Safety-usable invariant`, `0 < copy_len <=
            // page::SIZE <= isize::MAX`, and `dst` is non-null with read-write physmap provenance
            // pointing to `copy_len` initialized writable bytes within a single owned VMO page's
            // physmap mapping, accessed concurrently only atomically or from outside Rust.
            unsafe { racy_zero(dst, copy_len) };
            Ok(())
        };
        // SAFETY: `zero_routine` never returns `fault_info: Some(_)` and only writes
        // `[dst, dst + copy_len)` within the physmap page passed by `read_write_internal`.
        unsafe {
            self.read_write_internal(
                offset,
                len,
                true,
                VmObjectReadWriteOptions::NONE,
                zero_routine,
            )
        }
        .0
    }

    /// Unified function that implements both `commit_range` and `commit_range_pinned`.
    #[inline(never)]
    fn commit_range_internal(
        &self,
        mut offset: u64,
        mut len: u64,
        mode: CommitMode,
    ) -> Result<(), Status> {
        /// How an iteration of `VmObjectPaged::commit_range_internal` that committed under the lock
        /// continues once the lock is dropped.
        enum CommitStep {
            /// Handle `status` and advance over `committed_len`. If pinning, `committed_len` is the
            /// length pinned from `offset`.
            Advance { status: Result<(), Status>, committed_len: u64 },
            /// Dirty this many pinned bytes from `offset` before advancing.
            Dirty(u64),
            /// Nothing is left to commit.
            Done,
            /// Return this error.
            Fail(Status),
        }

        /// Commits `[offset, offset + *len)` of `this` under its lock and, if `mode` is
        /// `CommitMode::Pin`, pins what it committed, for one iteration of
        /// `commit_range_internal`. If `mode` is `CommitMode::Commit`, trims `*len` to the size of
        /// the VMO.
        ///
        /// Out of line so that the lock and `deferred` are released through one epilogue, and are
        /// not on `commit_range_internal`'s stack while it waits on `page_request`.
        ///
        /// # Safety
        ///
        /// - `offset` and `*len` must be page-aligned.
        /// - `page_request` must not hold an active request.
        #[inline(never)]
        unsafe fn commit_and_pin_step(
            this: &VmObjectPaged,
            offset: u64,
            len: &mut u64,
            mode: CommitMode,
            page_request: Pin<&MultiPageRequest>,
        ) -> CommitStep {
            let (pin, write) = match mode {
                CommitMode::Commit => (false, false),
                CommitMode::Pin { write } => (true, write),
            };
            stack_pin_init!(let deferred = this.make_deferred_ops());
            ksync::lock!(let mut guard = this.lock_ordered());
            'locked: {
                let token = guard.as_mut().token_mut();
                // SAFETY: `token` witnesses `this`'s own VMO lock.
                let size = unsafe { this.size_locked(token) };
                let Some(new_len) = ::range_check::trim_range_offset_len(offset, *len, size) else {
                    core::hint::cold_path();
                    break 'locked if pin {
                        CommitStep::Fail(Status::OUT_OF_RANGE)
                    } else {
                        CommitStep::Done
                    };
                };
                if new_len != *len {
                    core::hint::cold_path();
                    if pin {
                        break 'locked CommitStep::Fail(Status::OUT_OF_RANGE);
                    }
                    *len = new_len;
                    if *len == 0 {
                        break 'locked CommitStep::Done;
                    }
                }

                let cow_range =
                    this.get_cow_range(offset, *len).expect("commit range must be in range");
                // SAFETY: `token` witnesses `this`'s own VMO lock (`this.cow_pages`'s lock) via
                // `lock_ordered()`, `cow_range` is page-aligned (`offset` and `*len` are per
                // `# Safety`, and so is `this.cow_range.offset`), `deferred` was constructed for
                // `this.cow_pages`, `page_request` has no active request per `# Safety`,
                // `this.cow_pages` is `LifeCycle::Alive` and not a hidden node by
                // `this.cow_pages`'s safety invariant, and no reference into `this.cow_pages`'s
                // page list is live across the call nor is this called from a callback of a raw
                // traversal of that page list (this function acquired `this`'s lock itself).
                let (mut status, mut committed_len) = unsafe {
                    this.cow_pages.commit_range_locked(
                        token,
                        cow_range,
                        deferred.as_mut(),
                        page_request,
                    )
                };
                debug_assert!(committed_len <= *len);

                // If we're required to pin, try to pin the committed range before waiting
                // on the `page_request`, which has been populated to request pages beyond
                // the committed range. Even though the `page_request` has already been
                // initialized, we choose to first completely process the committed range,
                // which could end up canceling the already initialized page request. This
                // allows us to keep making forward progress as we will potentially pin a
                // few pages before trying to fault in further pages, thereby preventing
                // the already committed (and pinned) pages from being evicted while we
                // wait with the lock dropped.
                if pin && committed_len > 0 {
                    let non_loaned_len;
                    if this.cow_pages.can_borrow()
                        && PhysicalPageBorrowingConfig::get().is_loaning_enabled()
                    {
                        // We need to replace any loaned pages in the committed range with
                        // non-loaned pages first, since pinning expects all pages to be
                        // non-loaned. Replacing loaned pages requires a page request too.
                        // At any time we'll only be able to wait on a single page request,
                        // and after the wait the conditions that resulted in the previous
                        // request might have changed, so we can just cancel and reuse the
                        // existing `page_request`.
                        // TODO: consider not canceling this and the other request below.
                        // The issue with not canceling is that without early wake support,
                        // i.e. being able to reinitialize an existing initialized request,
                        // I think this code will not work without canceling.
                        page_request.cancel_requests();
                        // `committed_len <= len`, so this is the start of `cow_range`.
                        let replace_range = VmCowRange::new(cow_range.offset, committed_len);
                        // SAFETY: `anonymous` is only passed to
                        // `replace_pages_with_non_loaned_locked` below and not used after it
                        // returns, and `page_request` is not passed to that call, so it is not
                        // accessed while `anonymous` is live.
                        let anonymous = unsafe { page_request.get_anonymous() };
                        // SAFETY: `token` witnesses `this`'s own VMO lock, which is
                        // `this.cow_pages`'s lock. No reference or cursor into
                        // `this.cow_pages`'s page list is live, and `deferred` was
                        // constructed for `this.cow_pages`.
                        (status, non_loaned_len) = unsafe {
                            this.cow_pages.replace_pages_with_non_loaned_locked(
                                token,
                                replace_range,
                                deferred.as_mut(),
                                anonymous,
                            )
                        };
                        debug_assert!(non_loaned_len <= committed_len);
                    } else {
                        // Either the VMO does not support borrowing, or loaning is not
                        // enabled so we know there are no loaned pages.
                        non_loaned_len = committed_len;
                    }

                    // We can safely pin the non-loaned range before waiting on the page
                    // request.
                    if non_loaned_len > 0 {
                        // `non_loaned_len <= committed_len <= len`, so this is the start
                        // of `cow_range`.
                        let pin_range = VmCowRange::new(cow_range.offset, non_loaned_len);
                        // SAFETY: `token` witnesses `this`'s own VMO lock, which is
                        // `this.cow_pages`'s lock.
                        if let Err(err) =
                            unsafe { this.cow_pages.pin_range_locked(token, pin_range) }
                        {
                            core::hint::cold_path();
                            break 'locked CommitStep::Fail(err);
                        }
                    }
                    // At this point we have successfully committed and pinned
                    // `non_loaned_len`.
                    let pinned_len = non_loaned_len;

                    // If this is a write and the VMO supports dirty tracking, we also need
                    // to mark the pinned pages Dirty.
                    // We pin the pages first before marking them dirty in order to
                    // guarantee forward progress. Pinning the pages will prevent them from
                    // getting decommitted while we are waiting on the dirty page request
                    // without the lock held.
                    if write && pinned_len > 0 && this.is_dirty_tracked() {
                        // Prepare the committed range for writing. We need a page request
                        // for this too, so cancel any existing one and reuse it.
                        page_request.cancel_requests();

                        // We want to dirty the entire pinned range.
                        break 'locked CommitStep::Dirty(pinned_len);
                    }
                    committed_len = pinned_len;
                }
                CommitStep::Advance { status, committed_len }
            }
        }

        /// Unpins `[pinned_start_offset, pinned_end_offset)` after `commit_range_internal` failed
        /// to commit and pin its whole range.
        #[cold]
        #[inline(never)]
        fn unpin_on_commit_failure(
            this: &VmObjectPaged,
            pinned_start_offset: u64,
            pinned_end_offset: u64,
        ) {
            let cow_range = this
                .get_cow_range(pinned_start_offset, pinned_end_offset - pinned_start_offset)
                .expect("pinned range must fit in cow_range");
            ksync::lock!(let mut guard = this.lock_ordered());
            // SAFETY: `guard` holds `this`'s own VMO lock, which is `this.cow_pages`'s lock.
            unsafe { this.cow_pages.unpin_locked(guard.as_mut().token_mut(), cow_range, None) };
        }

        /// Marks `this` modified after `commit_range_internal` pinned its whole range for writing.
        #[inline(never)]
        fn mark_modified_after_pin(this: &VmObjectPaged) {
            ksync::lock!(let mut guard = this.lock_ordered());
            // SAFETY: `guard` holds `this`'s own VMO lock.
            unsafe { this.mark_modified_locked(guard.as_mut().token_mut()) };
        }

        /// Marks `[offset, offset + to_dirty_len)` dirty under `this`'s lock for one iteration
        /// of `commit_range_internal`, and returns the status and the length dirtied from
        /// `offset`. Out of line so the lock guard is not kept on `commit_range_internal`'s stack
        /// while it waits on `page_request`.
        #[inline(never)]
        fn prepare_for_write_step(
            this: &VmObjectPaged,
            offset: u64,
            to_dirty_len: u64,
            page_request: Pin<&MultiPageRequest>,
        ) -> (Result<(), Status>, u64) {
            ksync::lock!(let guard = this.lock_ordered());
            let token = guard.token();
            // The `to_dirty_len` *must* be within range, even though we just grabbed the lock and
            // a resize could have happened, since the dirtied range is pinned. As such, any resize
            // could not have removed the in progress dirty range.
            // SAFETY: `token` witnesses `this`'s own VMO lock.
            debug_assert!(::range_check::in_range_max(offset, to_dirty_len, unsafe {
                this.size_locked(token)
            }));
            let cow_range =
                this.get_cow_range(offset, to_dirty_len).expect("dirty range must be in range");
            // SAFETY: `token` witnesses `this`'s own VMO lock, which is `this.cow_pages`'s lock.
            match unsafe {
                this.cow_pages.prepare_for_write_locked(
                    token,
                    cow_range,
                    page_request.get_lazy_dirty_request(),
                )
            } {
                Ok(dirty_len) => {
                    debug_assert!(dirty_len <= to_dirty_len);
                    (Ok(()), dirty_len)
                }
                Err(err) => {
                    core::hint::cold_path();
                    if err == Status::SHOULD_WAIT {
                        page_request.made_dirty_request();
                    }
                    (Err(err), 0)
                }
            }
        }

        self.vmo.assert_canary();
        ltracef!("offset {:#x}, len {:#x}\n", offset, len);

        if self.can_block_on_page_requests() {
            lockdep::assert_no_locks_held();
        }

        let (pin, write) = match mode {
            CommitMode::Commit => (false, false),
            CommitMode::Pin { write } => (true, write),
        };

        // Child slices of VMOs are currently not resizable, nor can they be made
        // from resizable parents.  If this ever changes, the logic surrounding what
        // to do if a VMO gets resized during a Commit or Pin operation will need to
        // be revisited.  Right now, we can just rely on the fact that the initial
        // vetting/trimming of the offset and length of the operation will never
        // change if the operation is being executed against a child slice.
        debug_assert!(!self.is_resizable() || !self.is_slice());

        // Round offset and len to be page aligned. Use a sub-scope to validate that temporary end
        // calculations cannot be accidentally used later on.
        {
            let Some(end) = offset.checked_add(len) else {
                core::hint::cold_path();
                return Err(Status::OUT_OF_RANGE);
            };
            let end_page = ::page::round_up(end as usize) as u64;
            if end_page < end {
                core::hint::cold_path();
                return Err(Status::OUT_OF_RANGE);
            }
            debug_assert!(end_page >= offset);
            offset = ::page::round_down(offset as usize) as u64;
            len = end_page - offset;
        }

        // Although the length, for the non-pin ranges, is allowed to end up outside the VMO range
        // during the operation, at least initially it must be within range.
        let size = {
            ksync::lock!(let guard = self.lock());
            // SAFETY: `guard` holds `self`'s own VMO lock.
            unsafe { self.size_locked(guard.token()) }
        };
        if !::range_check::in_range_max(offset, len, size) {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }

        if len == 0 {
            // If pinning we explicitly forbid zero length pins as we cannot guarantee consistent
            // semantics. For example pinning a zero length range outside the range of the VMO is an
            // error, and so pinning a zero length range inside the vmo and then resizing the VMO
            // smaller than the pin region should also be an error. To enforce this without having
            // to have new metadata to track zero length pin regions is to just forbid them. Note
            // that the user entry points for pinning already forbid zero length ranges.
            if pin {
                core::hint::cold_path();
                return Err(Status::INVALID_ARGS);
            }
            return Ok(());
        }

        // Tracks the end of the pinned range to unpin in case of failure. The `offset` might lag
        // behind the pinned range, as it tracks the range that has been completely processed, which
        // would also include dirtying the page after pinning in case of a write.
        // Should any errors occur we need to unpin everything. If we were asked to write, we need
        // to mark the VMO modified if any pages were committed.
        let pinned_start_offset = offset;
        let mut pinned_end_offset = offset;

        // A single exit, so that the cleanup below runs once. `page_request` is declared inside, so
        // that, as in C++, it is dropped (and any request it holds canceled) before the cleanup
        // below takes the lock.
        let result = 'run: {
            stack_pin_init!(let page_request = MultiPageRequest::new());

            // As we may need to wait on arbitrary page requests we just keep running this as long
            // as there is a non-zero range to process.
            let mut to_dirty_len = 0u64;
            while len > 0 {
                let (status, committed_len) = if to_dirty_len > 0 {
                    let (status, dirty_len) =
                        prepare_for_write_step(self, offset, to_dirty_len, page_request.as_ref());
                    // Account for the pages that were dirtied during this attempt.
                    to_dirty_len -= dirty_len;
                    (status, dirty_len)
                } else {
                    // SAFETY: `offset` and `len` are page-aligned: they were rounded above, `len`
                    // is only trimmed by `commit_and_pin_step` to the page-aligned size of the
                    // VMO, and both are only advanced by `committed_len`, which is a multiple of
                    // `page::SIZE` by the `# Safety-usable invariant`s of `commit_range_locked`,
                    // `replace_pages_with_non_loaned_locked` (which bounds the pinned length) and
                    // `prepare_for_write_locked`. `page_request` has no active request: it was
                    // initialized by `MultiPageRequest::new` (by its `# Safety-usable invariant`),
                    // and every request made by an iteration is gone before the next one. An
                    // iteration either ended in `Ok(())` (the invariants of the three callees above
                    // leave `page_request` without an active request), or in `SHOULD_WAIT` followed
                    // by `wait(true)` returning `Ok(())` (by `MultiPageRequest::wait`'s
                    // `# Safety-usable invariant`, as `page_request` does not early wake), or
                    // `CommitStep::Dirty`, which is only returned after `cancel_requests`. Any
                    // other outcome leaves the loop.
                    match unsafe {
                        commit_and_pin_step(self, offset, &mut len, mode, page_request.as_ref())
                    } {
                        CommitStep::Advance { status, committed_len } => {
                            if pin && committed_len > 0 {
                                // Verify that we are starting the pin after the previously pinned
                                // range, as we do not want to repeatedly pin the same pages.
                                assert!(pinned_end_offset == offset);
                                pinned_end_offset = offset + committed_len;
                            }
                            (status, committed_len)
                        }
                        CommitStep::Dirty(dirty_len) => {
                            assert!(pinned_end_offset == offset);
                            pinned_end_offset = offset + dirty_len;
                            to_dirty_len = dirty_len;
                            continue;
                        }
                        CommitStep::Done => break,
                        CommitStep::Fail(err) => {
                            core::hint::cold_path();
                            break 'run Err(err);
                        }
                    }
                };
                match status {
                    Ok(()) => {}
                    Err(Status::SHOULD_WAIT) => {
                        if let Err(err) = page_request.as_ref().wait(true) {
                            core::hint::cold_path();
                            if err == Status::TIMED_OUT {
                                self.dump(0, false);
                            }
                            break 'run Err(err);
                        }
                    }
                    Err(err) => {
                        core::hint::cold_path();
                        break 'run Err(err);
                    }
                }
                offset += committed_len;
                len -= committed_len;
            }
            Ok(())
        };
        // If we were not able to pin the entire range, i.e. len is not 0, we need to unpin
        // everything. Regardless of any resizes or other things that may have happened any pinned
        // pages *must* still be within a valid range, and so we know unpin should succeed. The edge
        // case is if we had failed to pin *any* pages and so our original offset may be outside the
        // current range of the vmo. Additionally, as pinning a zero length range is invalid, so is
        // unpinning, and so we must avoid.
        if pinned_end_offset > pinned_start_offset {
            if len > 0 {
                unpin_on_commit_failure(self, pinned_start_offset, pinned_end_offset);
            } else if write {
                mark_modified_after_pin(self);
            }
        }
        result
    }

    /// Internal helper for `zero_range` and `zero_range_untracked`.
    fn zero_range_internal(
        &self,
        mut offset: u64,
        mut len: u64,
        dirty_track: bool,
    ) -> Result<(), Status> {
        self.vmo.assert_canary();
        if self.can_block_on_page_requests() {
            lockdep::assert_no_locks_held();
        }
        if len == 0 {
            core::hint::cold_path();
            ksync::lock!(let guard = self.lock());
            let token = guard.token();
            // Zeroing a range behaves as if it were an efficient `zx_vmo_write`. As we cannot
            // write to an uncached VMO, we also cannot zero an uncached VMO.
            // SAFETY: `token` witnesses `self`'s own VMO lock.
            unsafe { self.require_cached_locked(token) }?;
            // SAFETY: `token` witnesses `self`'s own VMO lock.
            if unsafe { self.get_cow_range_size_check_locked(token, offset, 0) }.is_none() {
                return Err(Status::OUT_OF_RANGE);
            }
            return Ok(());
        }
        // May need to zero in chunks across multiple different lock acquisitions so loop until
        // nothing left to do.
        while len > 0 {
            // Check for any non-page aligned start and handle separately.
            if !::page::is_page_rounded(offset as usize) {
                // We're doing partial page writes, so we should be dirty tracking.
                debug_assert!(dirty_track);
                let page_base = ::page::round_down(offset as usize) as u64;
                let zero_start_offset = offset - page_base;
                let zero_len = core::cmp::min((::page::SIZE as u64) - zero_start_offset, len);
                self.zero_partial_page(page_base, zero_start_offset, zero_start_offset + zero_len)?;
                // Advance over the length we zeroed and then, since the lock might have been
                // dropped, go around the loop to redo the checks.
                offset += zero_len;
                len -= zero_len;
                continue;
            }
            // The start is page aligned, so if the remaining length is not a page size then
            // perform the final sub-page zero.
            if len < (::page::SIZE as u64) {
                debug_assert!(dirty_track);
                return self.zero_partial_page(offset, 0, len);
            }

            // First try and do the more efficient decommit. We prefer decommit as it performs work
            // in the order of the number of committed pages, instead of work in the order of size
            // of the range. An error from `decommit_range` indicates that the VMO is not of a form
            // that decommit can safely be performed without exposing data that we shouldn't
            // between children and parents, but no actual state will have been changed. Should
            // decommit succeed we are done, otherwise we will have to handle each offset
            // individually.
            //
            // Zeroing doesn't decommit pages of contiguous VMOs.
            if !self.is_contiguous()
                && let Some(decommitted_len) = self.try_decommit_for_zero(offset, len)?
            {
                offset += decommitted_len;
                len -= decommitted_len;
                continue;
            }

            // Fall back to zeroing pages individually, then advance over any pages that had
            // already been zeroed.
            let zeroed_len = self.zero_pages_slow(offset, len, dirty_track)?;
            offset += zeroed_len;
            len -= zeroed_len;
        }
        Ok(())
    }

    /// Attempts to satisfy the page-aligned prefix of `zero_range_internal` on a non-contiguous
    /// VMO by decommitting pages.
    ///
    /// Returns:
    ///   - `Err(Status::BAD_STATE)` if the VMO is not cached.
    ///   - `Err(Status::OUT_OF_RANGE)` if the range is out of bounds.
    ///   - `Ok(Some(len))` if decommit succeeded for `len` bytes.
    ///   - `Ok(None)` if decommit cannot be used and the caller should fall back to
    ///     `zero_pages_slow`.
    ///
    /// Outlined so `zero_range_internal` does not allocate a `DeferredOps` stack frame on paths
    /// that do not attempt decommit.
    #[inline(never)]
    fn try_decommit_for_zero(&self, offset: u64, len: u64) -> Result<Option<u64>, Status> {
        let aligned_len = ::page::round_down(len as usize) as u64;
        stack_pin_init!(let deferred = self.make_deferred_ops());
        ksync::lock!(let mut guard = self.lock_ordered());
        let token = guard.as_mut().token_mut();

        // Zeroing a range behaves as if it were an efficient `zx_vmo_write`. As we cannot
        // write to an uncached VMO, we also cannot zero an uncached VMO.
        // SAFETY: `token` witnesses `self`'s own VMO lock.
        unsafe { self.require_cached_locked(token) }?;

        // Checked after `require_cached_locked` so `Status::BAD_STATE` takes precedence over
        // `Status::OUT_OF_RANGE`, matching the other `zero_range` paths (and out-of-bounds
        // checks in `read_write_internal`).
        let Some(cow_range) = self.get_cow_range(offset, aligned_len) else {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        };

        // SAFETY: `token` witnesses `self`'s own VMO lock (`self.cow_pages`'s lock), and
        // `deferred` was constructed for `self.cow_pages`.
        match unsafe { self.cow_pages.decommit_range_locked(token, cow_range, deferred.as_mut()) } {
            Ok(()) => Ok(Some(cow_range.len)),
            Err(err @ Status::OUT_OF_RANGE) => {
                core::hint::cold_path();
                Err(err)
            }
            Err(_) => Ok(None),
        }
    }

    /// Slow path of `zero_range_internal` that zeroes the page-aligned prefix of
    /// `[offset, offset + len)` with `VmCowPages::zero_pages_locked`, waiting on any page request,
    /// and returns the number of bytes zeroed. `offset` must be page-aligned and
    /// `len >= page::SIZE`.
    ///
    /// Outlined so that the `decommit_range` and `zero_partial_page` fast paths of
    /// `zero_range_internal` do not allocate the `MultiPageRequest` and `DeferredOps` stack frames.
    #[inline(never)]
    fn zero_pages_slow(&self, offset: u64, len: u64, dirty_track: bool) -> Result<u64, Status> {
        // We might need a page request if the VMO is backed by a page source.
        stack_pin_init!(let page_request = MultiPageRequest::new());
        let (mut status, zeroed_len) = 'locked: {
            stack_pin_init!(let deferred = self.make_deferred_ops());
            ksync::lock!(let mut guard = self.lock_ordered());
            let token = guard.as_mut().token_mut();

            // Zeroing a range behaves as if it were an efficient `zx_vmo_write`. As we cannot
            // write to an uncached vmo, we also cannot zero an uncached vmo.
            // SAFETY: `token` witnesses `self`'s own VMO lock.
            if let Err(err) = unsafe { self.require_cached_locked(token) } {
                break 'locked (Err(err), 0);
            }

            // Offset is page aligned, and we have at least one full page to process, so find
            // the page aligned length to hand over to the cow pages zero method.
            // SAFETY: `token` witnesses `self`'s own VMO lock.
            let Some(cow_range) = (unsafe {
                self.get_cow_range_size_check_locked(
                    token,
                    offset,
                    ::page::round_down(len as usize) as u64,
                )
            }) else {
                core::hint::cold_path();
                break 'locked (Err(Status::OUT_OF_RANGE), 0);
            };

            #[cfg(debug_assertions)]
            // Currently we want `zero_pages_locked()` to not decommit any pages from a
            // contiguous VMO. In debug we can assert that (not a super fast assert, but seems
            // worthwhile; it's debug only).
            let page_count_before = if self.is_contiguous() {
                self.cow_pages.debug_get_page_count_locked(token)
            } else {
                0
            };

            // Now that we have a page aligned range we can try hand over to the cow pages zero
            // method.
            // SAFETY: `token` witnesses `self`'s own VMO lock (`self.cow_pages`'s lock) via
            // `lock_ordered()`, `cow_range` is page-aligned (`offset` and `round_down(len)` are
            // page-aligned, and `self.cow_range.offset` is page-aligned without overflow by
            // `self.cow_range`'s safety invariant), `deferred` was constructed for
            // `self.cow_pages`, `page_request` was freshly initialized with no active request,
            // `self.cow_pages` is `LifeCycle::Alive` and not a hidden node by
            // `self.cow_pages`'s safety invariant, and no reference into `self.cow_pages`'s page
            // list is live across the call nor is this called from a callback of a raw traversal
            // of that page list (this function acquired `self`'s lock itself).
            let (status, zeroed_len) = unsafe {
                self.cow_pages.zero_pages_locked(
                    token,
                    cow_range,
                    dirty_track,
                    deferred.as_mut(),
                    page_request.as_ref(),
                )
            };
            if zeroed_len != 0 {
                // Mark modified since we wrote zeros.
                // SAFETY: `token` witnesses `self`'s own VMO lock.
                unsafe {
                    self.mark_modified_locked(token);
                }
            }

            #[cfg(debug_assertions)]
            if self.is_contiguous() {
                let page_count_after = self.cow_pages.debug_get_page_count_locked(token);
                debug_assert!(page_count_after == page_count_before);
            }

            (status, zeroed_len)
        };

        // Wait on any page request, which is the only non-fatal error case.
        if status == Err(Status::SHOULD_WAIT) {
            status = page_request.as_ref().wait(true);
            if status == Err(Status::TIMED_OUT) {
                core::hint::cold_path();
                self.dump(0, false);
            }
        }
        status?;
        Ok(zeroed_len)
    }

    /// Perform some sort of copy in/out on a range of the object using a passed-in closure for the
    /// copy routine.
    ///
    /// # Safety
    ///
    /// - `copyfunc` must only access `[page_ptr, page_ptr + copy_len)` (and only read it when
    ///   `!write`), and only with atomic accesses or out-of-line assembly, since the page may be
    ///   concurrently accessed through user, kernel, or device mappings.
    /// - If `copyfunc` can return `Err(UserCopyCaptureFaultsError { fault_info: Some(_), .. })`,
    ///   the caller must uphold the `# Safety` contract of
    ///   [`thread::soft_fault_in_range`](crate::kernel::thread::soft_fault_in_range) (for
    ///   non-`ACCESS` faults): called from thread context (`THREAD_RUNNING`,
    ///   `thread::current_get()` non-null and initialized) with interrupts enabled (once the
    ///   scheduler is active on the calling CPU), blocking permitted (`!blocking_disallowed()`),
    ///   no spinlocks, active `ChainLockTransaction`, or locks held other than an untracked outer
    ///   mutex disjoint from VMO, VM-fault, page-request, and queued deferred-deletion object
    ///   destructor locks, no aliasing Rust references to any installed `DeferredDeleteScope` on
    ///   the calling thread, and (for non-kernel fault addresses) either a user thread or a kernel
    ///   thread with an attached initialized, non-unified `Type::User` `VmAspace`.
    ///
    /// # Safety-usable invariant
    ///
    /// - Each `copyfunc(page_ptr, dest_offset, copy_len)` call is made while the VMO lock (and
    ///   the lock of the page's owner) is held, with `0 < copy_len <= page::SIZE`,
    ///   `dest_offset + copy_len <= len`, and `page_ptr` non-null with read-write physmap
    ///   provenance pointing to `copy_len` initialized bytes within a single live RAM page mapped
    ///   read-write in the kernel physmap (owned by `self` and writable when `write` is true; when
    ///   `!write`, callers must not write through `page_ptr` since it may point to the shared zero
    ///   page or an ancestor page). The page may be concurrently accessed only atomically or from
    ///   outside Rust (user mode, devices, or out-of-line assembly).
    /// - When `!options.contains(VmObjectReadWriteOptions::TRIM_LENGTH)` and this returns
    ///   `(Ok(()), _)`, the `copyfunc` invocations that returned `Ok(())` covered consecutive
    ///   non-overlapping `(dest_offset, copy_len)` ranges spanning every byte offset in `[0, len)`
    ///   (a faulting invocation may be retried on the same range).
    unsafe fn read_write_internal<F>(
        &self,
        offset: u64,
        len: usize,
        write: bool,
        options: VmObjectReadWriteOptions,
        mut copyfunc: F,
    ) -> (Result<(), Status>, usize)
    where
        F: FnMut(*mut u8, usize, usize) -> Result<(), UserCopyCaptureFaultsError>,
    {
        self.vmo.assert_canary();

        let Some(mut end_offset) = offset.checked_add(len as u64) else {
            core::hint::cold_path();
            return (Err(Status::OUT_OF_RANGE), 0);
        };

        // Track our two offsets.
        let mut src_offset = offset;
        let mut dest_offset = 0usize;

        // The `MultiPageRequest` is a non-trivial object so we declare it outside the loop to
        // avoid having to construct and deconstruct it each iteration. It is tolerant of being
        // reused and will reinitialize itself if needed.
        // Ideally we can wake up early from the page request to begin processing any partially
        // supplied ranges. However, if performing a write to a dirty tracked VMO this is not
        // presently possible as we need to first read in the range and then dirty it, and we
        // cannot have both a read and dirty request outstanding at one time.
        stack_pin_init!(let page_request = MultiPageRequest::with_early_wake(!write));
        loop {
            let (mut status, copy_result) = 'locked: {
                stack_pin_init!(let deferred = self.make_deferred_ops());
                ksync::lock!(let mut guard = self.lock_ordered());
                let token = guard.as_mut().token_mut();
                // SAFETY: `token` witnesses `self`'s own VMO lock.
                if let Err(err) = unsafe { self.require_cached_locked(token) } {
                    break 'locked (Err(err), Ok(()));
                }
                // SAFETY: `token` witnesses `self`'s own VMO lock.
                let size = unsafe { self.size_locked(token) };
                if end_offset > size {
                    if !options.contains(VmObjectReadWriteOptions::TRIM_LENGTH) {
                        core::hint::cold_path();
                        break 'locked (Err(Status::OUT_OF_RANGE), Ok(()));
                    }
                    end_offset = size;
                }
                if src_offset >= end_offset {
                    break 'locked (Ok(()), Ok(()));
                }

                let first_page_offset = ::page::round_down(src_offset as usize) as u64;
                let last_page_offset = ::page::round_down((end_offset - 1) as usize) as u64;
                let mut remaining_pages =
                    ((last_page_offset - first_page_offset) / (::page::SIZE as u64) + 1) as usize;
                let mut pages_since_last_unlock = 0usize;
                let mut modified = false;
                let mut status: Result<(), Status> = Ok(());
                let mut copy_result: Result<(), UserCopyCaptureFaultsError> = Ok(());

                {
                    // SAFETY: `token` witnesses `self`'s own VMO lock via `lock_ordered()`, and
                    // `self.cow_pages` is `LifeCycle::Alive` and not a hidden node by
                    // `self.cow_pages`'s safety invariant. `first_page_offset` and
                    // `remaining_pages * page::SIZE` are page-aligned with `remaining_pages > 0`.
                    stack_try_pin_init!(let cursor = unsafe {
                        self.get_lookup_cursor_locked(
                            token,
                            first_page_offset,
                            (remaining_pages as u64) * (::page::SIZE as u64),
                        )
                    });
                    let mut cursor = match cursor {
                        Ok(cursor) => cursor,
                        Err(err) => {
                            core::hint::cold_path();
                            break 'locked (Err(err), Ok(()));
                        }
                    };
                    // Performing explicit accesses by request of the user, so disable zero
                    // forking.
                    cursor.as_mut().disable_zero_fork();

                    while remaining_pages > 0 {
                        let page_offset = (src_offset as usize) % ::page::SIZE;
                        let tocopy = core::cmp::min(
                            ::page::SIZE - page_offset,
                            (end_offset - src_offset) as usize,
                        );

                        // If we need to wait on pages then we would like to wait on as many as
                        // possible, up to the actual limit of the read/write operation. For a read
                        // we can wake up once some pages are received, minimizing the latency
                        // before we start making progress, but as this is not true for writes we
                        // cap the maximum number requested.
                        const MAX_WRITE_WAIT_PAGES: u64 = 256; // 1MB batch size (256 * 4KB pages)
                        let max_wait_pages = if write { MAX_WRITE_WAIT_PAGES } else { u64::MAX };
                        let max_waitable_pages =
                            core::cmp::min(remaining_pages as u64, max_wait_pages);

                        // Attempt to lookup a page
                        // SAFETY: `deferred` was constructed for `self.cow_pages` (the target of
                        // `cursor`), `max_waitable_pages` is non-zero and `<= remaining_pages`,
                        // `page_request` holds no conflicting active request, and no reference into
                        // `self.cow_pages`'s page list is live nor is this called from a callback
                        // of a raw traversal of it (this function acquired `self`'s lock itself).
                        let result = unsafe {
                            cursor.as_mut().require_page(
                                write,
                                max_waitable_pages,
                                deferred.as_mut(),
                                page_request.as_ref(),
                            )
                        };

                        let result = match result {
                            Ok(result) => {
                                status = Ok(());
                                result
                            }
                            Err(err) => {
                                core::hint::cold_path();
                                status = Err(err);
                                break;
                            }
                        };

                        // Compute the kernel mapping of this page.
                        // SAFETY: `result.page` is a valid `VmPage` returned by
                        // `cursor.require_page`, which (by its `# Safety-usable invariant`) stays
                        // live and physmap-mapped while `cursor` holds the owner's lock until the
                        // next cursor operation or drop.
                        let pa = unsafe { result.page.paddr() };
                        let page_ptr = paddr_to_physmap_mut::<u8>(pa);

                        // Call the copy routine. If the copy was successful then `Ok(())` is
                        // returned, otherwise `Err` with `fault_info` may be returned to indicate
                        // the copy faulted and can be retried after handling the fault.
                        // SAFETY: `page_ptr` points to the start of a `page::SIZE`-byte physmap
                        // page and `page_offset < page::SIZE`, so `page_ptr.add(page_offset)`
                        // stays within the single page.
                        copy_result =
                            copyfunc(unsafe { page_ptr.add(page_offset) }, dest_offset, tocopy);

                        // If a fault has actually occurred, then we will have captured fault info
                        // that we can use to handle the fault.
                        if let Err(err) = copy_result {
                            core::hint::cold_path();
                            if err.fault_info.is_some() {
                                break;
                            }
                            // If we encounter _any_ unrecoverable error from the copy operation
                            // which produced no fault address, squash the error down to just
                            // `NOT_FOUND`. This is what the `soft_fault` error would have told us
                            // if we did try to handle the fault and could not.
                            status = Err(Status::NOT_FOUND);
                            break;
                        }
                        // Advance the copy location.
                        src_offset += tocopy as u64;
                        dest_offset += tocopy;
                        remaining_pages -= 1;
                        modified = write;

                        // Periodically yield the lock in order to allow other read or write
                        // operations to advance sooner than they otherwise would.
                        const PAGES_BETWEEN_UNLOCKS: usize = 16;
                        pages_since_last_unlock += 1;
                        if pages_since_last_unlock == PAGES_BETWEEN_UNLOCKS {
                            core::hint::cold_path();
                            pages_since_last_unlock = 0;
                            if self.lock_ref().raw_mutex().is_contested() {
                                break;
                            }
                        }
                    }
                }
                // Before dropping the lock, check if any pages were modified and update the VMO
                // state accordingly.
                if modified {
                    // SAFETY: `token` witnesses `self`'s own VMO lock.
                    unsafe {
                        self.mark_modified_locked(token);
                    }
                }
                (status, copy_result)
            };

            // If there was a fault while copying, then handle it now that the lock is dropped.
            if let Err(UserCopyCaptureFaultsError { fault_info: Some(info), .. }) = copy_result {
                core::hint::cold_path();
                let to_fault = len - dest_offset;
                // SAFETY: The VMO lock guard was just dropped, and per `read_write_internal`'s
                // `# Safety` contract, callers whose `copyfunc` returns `fault_info: Some(_)`
                // uphold all preconditions of `thread::soft_fault_in_range` (including
                // non-`ACCESS` deferred-deletion locking and unaliased `DeferredDeleteScope`).
                status =
                    unsafe { thread::soft_fault_in_range(info.pf_va, info.pf_flags, to_fault) };
            } else if status == Err(Status::SHOULD_WAIT) {
                core::hint::cold_path();
                // `require_page` 'failed', but told us that it had filled out the page request, so
                // we should wait on it.
                debug_assert!(self.can_block_on_page_requests());
                status = page_request.as_ref().wait(true);
                if status == Err(Status::TIMED_OUT) {
                    core::hint::cold_path();
                    self.dump(0, false);
                }
            }
            if status.is_err() {
                core::hint::cold_path();
                return (status, (src_offset - offset) as usize);
            }
            if src_offset >= end_offset {
                break;
            }
        }

        (Ok(()), (src_offset - offset) as usize)
    }

    /// Debug helper to fetch backing page pointer.
    pub fn debug_get_page(&self, offset: u64) -> Option<VmPagePtr> {
        ksync::lock!(let guard = self.lock());
        if let Some(cow_range) = self.get_cow_range(offset, ::page::SIZE as u64) {
            return self.cow_pages.debug_get_page_locked(guard.token(), cow_range.offset);
        }
        None
    }

    /// Converts a `RefPtr<VmObjectPaged>` into a base `RefPtr<VmObject>`.
    #[inline]
    pub fn into_vm_object(this: RefPtr<Self>) -> RefPtr<VmObject> {
        // SAFETY: `VmObject` is the offset-0 private base subobject of `VmObjectPaged` and shares
        // the exact same `RefCountedUpgradeable` counter (`VmObjectPaged::ref_count` forwards to
        // `VmObject::ref_count`). `VmObject::recycle` enqueues onto `DeferredDeleter`, which later
        // dispatches via `VmObject::destroy_deferred` to `VmObjectPaged::destroy_deferred` when
        // `is_paged()` is true, deleting the derived `VmObjectPaged`. `RefPtr::cast` consumes
        // `this` without dereferencing, preserving the full `VmObjectPaged` allocation provenance.
        unsafe { this.cast::<VmObject>() }
    }

    /// Reads data from the VMO into user vectors.
    ///
    /// # Safety
    ///
    /// The caller must uphold [`VmObjectInterface::read_user_bytes`]'s `# Safety` contract.
    pub unsafe fn read_user_vector(
        &self,
        user_data: UserOutIovec,
        mut offset: u64,
        mut length: usize,
    ) -> (Result<(), Status>, usize) {
        if length == 0 {
            return (Ok(()), 0);
        }
        if (length as u64) > u64::MAX - offset {
            return (Err(Status::OUT_OF_RANGE), 0);
        }

        let mut total = 0usize;
        let mut status = user_data.for_each(|ptr, mut capacity| {
            if capacity > length {
                capacity = length;
            }

            // SAFETY: Forwarded from `# Safety`.
            let (read_status, chunk_actual) =
                unsafe { self.read_user(ptr, offset, capacity, VmObjectReadWriteOptions::NONE) };

            // Always add `chunk_actual` since some bytes may have been transferred, even on error
            total += chunk_actual;
            if let Err(status) = read_status {
                return status;
            }

            debug_assert!(chunk_actual == capacity);

            offset += chunk_actual as u64;
            length -= chunk_actual;
            if length > 0 { Status::NEXT } else { Status::STOP }
        });

        // Return `Status::BUFFER_TOO_SMALL` if all of `length` was not transferred.
        if status.is_ok() && length > 0 {
            status = Err(Status::BUFFER_TOO_SMALL);
        }

        (status, total)
    }

    /// Writes data from user vectors into the VMO.
    ///
    /// # Safety
    ///
    /// The caller must uphold [`VmObjectInterface::write_user_bytes`]'s `# Safety` contract.
    pub unsafe fn write_user_vector(
        &self,
        user_data: UserInIovec,
        offset: u64,
        length: usize,
    ) -> (Result<(), Status>, usize) {
        // SAFETY: Forwarded from `# Safety`.
        unsafe { self.write_user_vector_impl(user_data, offset, length, None) }
    }

    /// Writes data from user vectors into the VMO with progress callback.
    ///
    /// # Safety
    ///
    /// The caller must uphold [`VmObjectInterface::write_user_bytes`]'s `# Safety` contract.
    pub unsafe fn write_user_vector_with_progress<F: FnMut(u64, usize)>(
        &self,
        user_data: UserInIovec,
        offset: u64,
        length: usize,
        mut on_bytes_transferred: F,
    ) -> (Result<(), Status>, usize) {
        // SAFETY: Forwarded from `# Safety`.
        unsafe {
            self.write_user_vector_impl(user_data, offset, length, Some(&mut on_bytes_transferred))
        }
    }

    /// Shared implementation for `write_user_vector` and `write_user_vector_with_progress`.
    ///
    /// # Safety
    ///
    /// The caller must uphold [`VmObjectInterface::write_user_bytes`]'s `# Safety` contract.
    unsafe fn write_user_vector_impl(
        &self,
        user_data: UserInIovec,
        mut offset: u64,
        mut length: usize,
        mut on_bytes_transferred: Option<&mut dyn FnMut(u64, usize)>,
    ) -> (Result<(), Status>, usize) {
        if length == 0 {
            return (Ok(()), 0);
        }
        if (length as u64) > u64::MAX - offset {
            return (Err(Status::OUT_OF_RANGE), 0);
        }

        let mut total = 0usize;
        let mut status = user_data.for_each(|ptr, mut capacity| {
            if capacity > length {
                capacity = length;
            }

            // SAFETY: Forwarded from `# Safety`.
            let (write_status, chunk_actual) = unsafe {
                self.write_user_bytes(
                    ptr.reinterpret::<u8>(),
                    offset,
                    capacity,
                    VmObjectReadWriteOptions::NONE,
                    on_bytes_transferred.as_mut().map(|cb| &mut **cb as &mut dyn FnMut(u64, usize)),
                )
            };

            // Always add `chunk_actual` since some bytes may have been transferred, even on error
            total += chunk_actual;
            if let Err(status) = write_status {
                return status;
            }

            debug_assert!(chunk_actual == capacity);

            offset += chunk_actual as u64;
            length -= chunk_actual;
            if length > 0 { Status::NEXT } else { Status::STOP }
        });

        // Return `Status::BUFFER_TOO_SMALL` if all of `length` was not transferred.
        if status.is_ok() && length > 0 {
            status = Err(Status::BUFFER_TOO_SMALL);
        }

        (status, total)
    }

    /// Acquires this VMO's lock and queries the user defined stream size.
    pub fn user_stream_size(&self) -> Option<u64> {
        ksync::lock!(let guard = self.lock());
        // SAFETY: `guard` holds `self`'s own VMO lock.
        unsafe { self.user_stream_size_locked(guard.token()) }
    }

    /// Queries the user defined stream size, which is distinct from the VMO size.
    ///
    /// Stream size is byte-aligned and is not guaranteed to be in the range of the VMO. The lock
    /// does not guard the user changing the value via a syscall, so multiple calls under the same
    /// lock acquisition can have different results.
    ///
    /// # Safety
    ///
    /// The caller must ensure `token` witnesses ownership of `self`'s own VMO lock (not another
    /// VMO's).
    #[inline]
    pub unsafe fn user_stream_size_locked(
        &self,
        token: &LockToken<'_, VmObjectLockClass>,
    ) -> Option<u64> {
        // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own VMO lock, which
        // guards `self.user_stream_size`.
        let user_stream_size = unsafe { self.user_stream_size.get(token) }.as_ref()?;
        Some(user_stream_size.get_stream_size())
    }

    /// Returns true if this VMO's lock is currently held by the calling thread.
    #[inline]
    pub(super) fn lock_is_held(&self) -> bool {
        self.cow_pages.lock_is_held()
    }

    /// Acquires this VMO's lock and calculates the minimum of the VMO size and the page-aligned
    /// user stream size.
    pub fn saturating_stream_size(&self) -> Option<u64> {
        ksync::lock!(let guard = self.lock());
        // SAFETY: `guard` holds `self`'s own VMO lock.
        unsafe { self.saturating_stream_size_locked(guard.token()) }
    }

    /// Calculates the minimum of the VMO size and the page-aligned user stream size.
    ///
    /// # Safety
    ///
    /// The caller must ensure `token` witnesses ownership of `self`'s own VMO lock (not another
    /// VMO's).
    #[inline]
    pub unsafe fn saturating_stream_size_locked(
        &self,
        token: &LockToken<'_, VmObjectLockClass>,
    ) -> Option<u64> {
        // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own VMO lock.
        let user_stream_size = unsafe { self.user_stream_size_locked(token) }?;

        // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own VMO lock.
        let vmo_size = unsafe { self.size_locked(token) };

        // If user stream size is larger, trim to the VMO.
        // TODO(https://fxbug.dev/380960681): remove check when stream size <= VMO size invariant is
        // enforced.
        if user_stream_size > vmo_size {
            core::hint::cold_path();
            return Some(vmo_size);
        }

        Some(::page::round_up(user_stream_size as usize) as u64)
    }

    /// Apply the specified operation to all mappings in the given range.
    ///
    /// # Safety
    ///
    /// - The caller must ensure `token` witnesses ownership of `self`'s own VMO lock (shared with
    ///   `self.cow_pages`, not another VMO's).
    /// - `range` must be page-aligned and satisfy `VmObject::range_change_update_mappings_locked`'s
    ///   safety preconditions for `self` and for every reference child in `self.reference_list`
    ///   (applied recursively with the same `range`; in particular, it may not include pages
    ///   mapped in the kernel address space without `VMAR_FLAG_DEBUG_DYNAMIC_KERNEL_MAPPING`).
    ///
    /// # Safety-usable invariant
    ///
    /// Does not call `RefPtr::from_ref` or `RefPtr::add_ref` on `self` (or any reference child),
    /// and does not modify `VmCowPages` page lists, remove pages from `pmm_page_queues()`, or
    /// release `self`'s lock.
    pub unsafe fn range_change_update_locked(
        &self,
        range: VmCowRange,
        op: RangeChangeOp,
        token: &LockToken<'_, VmCowPagesLockClass>,
    ) {
        self.vmo.assert_canary();
        debug_assert!(range.is_page_aligned());

        if let Some((aligned_offset, aligned_len)) = ::range_check::get_intersect_offset_len(
            self.cow_range.offset,
            self.cow_range.len,
            range.offset,
            range.len,
        ) {
            // Found the intersection in cow space, convert back to object space.
            let aligned_offset = aligned_offset - self.cow_range.offset;
            // SAFETY: Per `# Safety`, `token` witnesses `self`'s own object lock and `range` is
            // page-aligned. By `self.cow_range`'s safety invariant (`(0, u64::MAX)` or a
            // non-overflowing page-aligned slice range), any non-empty intersection
            // `[aligned_offset, aligned_offset + aligned_len)` is page-aligned with
            // `aligned_len > 0` and no overflow. Range-change mapping preconditions are forwarded
            // from `# Safety`.
            unsafe {
                self.vmo.range_change_update_mappings_locked(
                    token,
                    aligned_offset,
                    aligned_len,
                    op,
                );
            }
        }

        // Propagate the change to reference children as well. This is done regardless of
        // intersection as we may have become the holder of the reference list even if they were
        // not originally references made against us, and so their cow views might be different.
        //
        // SAFETY: Per `# Safety`, `token` witnesses ownership of `self`'s own VMO lock, which
        // guards `self.reference_list`.
        for ref_vmo in unsafe { self.reference_list.get(token) }.iter() {
            // Use the same offset and len. References span the entirety of the parent VMO and
            // hence share all offsets.
            // SAFETY: By `VmObjectPaged::reference_list`'s safety invariant, every entry `ref_vmo`
            // shares `self.cow_pages`'s lock (witnessed by `token`) and remains live while the
            // lock is held; we never call `RefPtr::from_ref` or `RefPtr::add_ref` on `ref_vmo`,
            // and `range` satisfies `range_change_update_locked`'s preconditions per `# Safety`.
            unsafe {
                ref_vmo.range_change_update_locked(range, op, token);
            }
        }
    }

    /// Apply the specified operation to all mappings in the given range, forwarded to the original
    /// owner of the `VmCowPages`. In the case of references and slices, this ensures that all VMOs
    /// in the reference list of the original, cloned VMO are included.
    ///
    /// `offset` and `len` must be page-rounded.
    ///
    /// # Safety
    ///
    /// - The caller must ensure `token` witnesses ownership of `self`'s own VMO lock (shared with
    ///   `self.cow_pages`, not another VMO's).
    /// - `offset` and `len` must be page-rounded, and the unpinned subranges of the translated
    ///   `VmCowRange` (if valid) must satisfy `VmCowPages::range_change_update_mappings_locked`'s
    ///   safety preconditions (pinned pages are skipped per its `# Safety-usable invariant`).
    pub unsafe fn forward_range_change_update_locked(
        &self,
        token: &LockToken<'_, VmObjectLockClass>,
        offset: u64,
        len: u64,
        op: RangeChangeOp,
    ) {
        self.vmo.assert_canary();
        debug_assert!(
            ::page::is_page_rounded(offset as usize) && ::page::is_page_rounded(len as usize)
        );

        // Call `range_change_update_locked` on the owner of the `VmCowPages`.
        if let Some(cow_range) = self.get_cow_range(offset, len) {
            // SAFETY: Per `# Safety`, `token` witnesses ownership of `self.cow_pages`'s own lock,
            // and `range_change_update_mappings_locked` (per its `# Safety-usable invariant`)
            // never calls `RefPtr::from_ref` or `RefPtr::add_ref` on `paged_owner`.
            let paged_owner = unsafe { self.cow_pages.get_paged_backlink_locked(token) }
                .expect("live VmObjectPaged must have a paged backlink on its VmCowPages");
            // SAFETY: `paged_owner` is `self.cow_pages`'s paged backlink so it shares
            // `self.cow_pages`'s lock (witnessed by `token` per `# Safety`), and `cow_range` is
            // page-aligned and satisfies `range_change_update_mappings_locked`'s preconditions
            // per `# Safety`.
            unsafe {
                self.cow_pages.range_change_update_mappings_locked(
                    token,
                    paged_owner,
                    cow_range,
                    op,
                );
            }
        }
    }

    /// Slow path of `VmObjectInterface::child_type` for non-slice, non-reference VMOs.
    ///
    /// Outlined so the lock-free `is_slice()` / `is_reference()` fast paths do not allocate a
    /// `GuardSlot` on the stack (or SafeStack) in `child_type`'s prologue.
    #[inline(never)]
    fn cow_clone_or_not_child(&self) -> ChildType {
        ksync::lock!(let guard = self.vmo.child_list_lock().lock());
        // SAFETY: `guard` holds the singleton `VmObject::ChildListLock`, which guards
        // `self.parent`.
        if unsafe { self.parent.get(guard.token()) }.is_some() {
            ChildType::kCowClone
        } else {
            ChildType::kNotChild
        }
    }

    /// Faulting path of `VmObjectInterface::get_page` (`pf_flags & fault::flag::FAULT_MASK != 0`).
    ///
    /// Outlined so that the non-faulting path in `get_page` does not reserve `DeferredOps`'s stack
    /// slot or duplicate the lock/cursor/unlock sequence.
    ///
    /// # Safety
    ///
    /// `page_request` must be `Some` and satisfy `VmObjectInterface::get_page`'s `# Safety`
    /// contract (either holding no active request or holding a request being batched by successive
    /// `get_page` calls).
    #[inline(never)]
    unsafe fn get_page_fault(
        &self,
        offset: u64,
        pf_flags: u32,
        page_request: Option<Pin<&MultiPageRequest>>,
    ) -> Result<(VmPagePtr, PAddr), Status> {
        let write = (pf_flags & fault::flag::WRITE) != 0;
        let page_request = page_request.expect("page_request must be Some when FAULT_MASK is set");
        'locked: {
            stack_pin_init!(let deferred = self.make_deferred_ops());
            ksync::lock!(let mut guard = self.lock_ordered());
            // SAFETY: `guard` holds `self`'s own VMO lock via `lock_ordered()`, `self.cow_pages`
            // is `LifeCycle::Alive` and not a hidden node by `self.cow_pages`'s safety invariant,
            // and `page::SIZE` is page-aligned and non-zero.
            stack_try_pin_init!(let cursor = unsafe {
                self.get_lookup_cursor_locked(
                    guard.as_mut().token_mut(),
                    offset,
                    ::page::SIZE as u64,
                )
            });
            let mut cursor = match cursor {
                Ok(cursor) => cursor,
                Err(err) => {
                    core::hint::cold_path();
                    break 'locked Err(err);
                }
            };
            // Hardware faults are considered to update access times separately, all other lookup
            // reasons should do the default update of access time.
            if (pf_flags & fault::flag::HW_FAULT) != 0 {
                cursor.as_mut().disable_mark_accessed();
            }
            // SAFETY: `deferred` was constructed for `self.cow_pages` (the target of `cursor`),
            // `max_request_pages == 1` is non-zero and equals the cursor range of 1 page,
            // `page_request` upholds the `# Safety` contract of `VmObjectInterface::get_page`, and
            // no reference into `self.cow_pages`'s page list is live nor is this called from a
            // callback of a raw traversal of it (this function acquired `self`'s lock itself).
            match unsafe {
                cursor.as_mut().require_page(
                    write,
                    /*max_request_pages=*/ 1,
                    deferred.as_mut(),
                    page_request,
                )
            } {
                Ok(result) => {
                    // SAFETY: By `LookupCursor::require_page`'s `# Safety-usable invariant`,
                    // `result.page` is a valid `VmPage` while `cursor` holds the owner's lock.
                    Ok((result.page, unsafe { result.page.paddr() }))
                }
                Err(err) => {
                    core::hint::cold_path();
                    Err(err)
                }
            }
        }
    }
}

// SAFETY: `VmObjectPaged` upholds every `VmObjectInterface` contract relied upon by unsafe code.
unsafe impl sealed::Sealed for VmObjectPaged {}

impl VmObjectInterface for VmObjectPaged {
    #[inline]
    fn vmo(&self) -> &VmObject {
        VmObjectPaged::vmo(self)
    }

    #[inline]
    fn lock_ref(&self) -> &VmObjectMutex {
        self.cow_pages().lock_ref()
    }

    #[inline]
    unsafe fn size_locked(&self, token: &LockToken<'_, VmObjectLockClass>) -> u64 {
        // If this `VmObject` has a limit to the pages it references from `cow_pages`, then that
        // limit determines the size of this object rather than the size of the whole `cow_pages`
        // object.
        core::cmp::min(self.cow_pages.size_locked(token), self.cow_range.len)
    }

    #[inline]
    fn is_resizable(&self) -> bool {
        (self.vmo.options() & Self::RESIZABLE) != 0
    }

    #[inline]
    fn is_discardable(&self) -> bool {
        (self.vmo.options() & Self::DISCARDABLE) != 0
    }

    #[inline]
    fn is_contiguous(&self) -> bool {
        (self.vmo.options() & Self::CONTIGUOUS) != 0
    }

    #[inline]
    fn is_stream_compatible(&self) -> bool {
        !self.is_contiguous()
    }

    #[inline]
    fn is_user_pager_backed(&self) -> bool {
        self.cow_pages().is_root_source_user_pager_backed()
    }

    #[inline]
    fn is_dirty_tracked(&self) -> bool {
        self.cow_pages().is_dirty_tracked()
    }

    fn resize(&self, s: u64) -> Result<(), Status> {
        self.vmo.assert_canary();

        ltracef!("vmo {:p}, size {}\n", self, s);

        debug_assert!(!self.is_contiguous() || !self.is_resizable());
        // Also rejects contiguous VMOs.
        if !self.is_resizable() {
            return Err(Status::UNAVAILABLE);
        }

        // ensure the size is valid and that we will not wrap.
        if !::page::is_page_rounded(s as usize) {
            return Err(Status::INVALID_ARGS);
        }
        if s > VmObject::MAX_SIZE {
            return Err(Status::OUT_OF_RANGE);
        }

        // SAFETY: By `self.cow_pages`'s safety invariant, `self.cow_pages` is not a hidden node,
        // and `s` was just verified to be page-aligned and `<= VmObject::MAX_SIZE` (which is
        // statically asserted `<= VmPageList::MAX_SIZE`).
        unsafe { self.cow_pages.resize(s) }
    }

    fn commit_range(&self, offset: u64, len: u64) -> Result<(), Status> {
        self.commit_range_internal(offset, len, CommitMode::Commit)
    }

    fn commit_range_pinned(&self, offset: u64, len: u64, write: bool) -> Result<(), Status> {
        self.commit_range_internal(offset, len, CommitMode::Pin { write })
    }

    #[inline(never)]
    fn prefetch_range(&self, mut offset: u64, mut len: u64) -> Result<(), Status> {
        self.vmo.assert_canary();
        if self.can_block_on_page_requests() {
            lockdep::assert_no_locks_held();
        }

        // Round offset and len to be page aligned. Use a sub-scope to validate that temporary end
        // calculations cannot be accidentally used later on.
        {
            let Some(end) = offset.checked_add(len) else {
                core::hint::cold_path();
                return Err(Status::OUT_OF_RANGE);
            };
            let end_page = ::page::round_up(end as usize) as u64;
            if end_page < end {
                core::hint::cold_path();
                return Err(Status::OUT_OF_RANGE);
            }
            debug_assert!(end_page >= offset);
            offset = ::page::round_down(offset as usize) as u64;
            len = end_page - offset;
        }

        let Some(cow_range) = self.get_cow_range(offset, len) else {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        };
        // Cannot overflow otherwise `get_cow_range` would have failed.
        debug_assert!(cow_range.is_page_aligned());
        if self.cow_pages.is_root_source_user_pager_backed() {
            // SAFETY: By `self.cow_pages`'s safety invariant, `self.cow_pages` is a non-hidden
            // `VmCowPages` in `LifeCycle::Alive`, and the caller holds no locks and can block, as
            // `prefetch_range`'s doc requires.
            return unsafe {
                self.cow_pages.protect_range_from_reclamation(
                    cow_range, /*set_always_need=*/ false, /*ignore_errors=*/ false,
                )
            };
        }
        // SAFETY: By `self.cow_pages`'s safety invariant, `self.cow_pages` is a non-hidden
        // `VmCowPages` in `LifeCycle::Alive`, and the caller holds no locks and can block, as
        // `prefetch_range`'s doc requires.
        unsafe { self.cow_pages.decompress_in_range(cow_range) }
    }

    fn decommit_range(&self, offset: u64, len: u64) -> Result<(), Status> {
        self.vmo.assert_canary();
        ltracef!("offset {:#x}, len {:#x}\n", offset, len);

        if self.is_contiguous() && !PhysicalPageBorrowingConfig::get().is_loaning_enabled() {
            return Err(Status::NOT_SUPPORTED);
        }

        let Some(cow_range) = self.get_cow_range(offset, len) else {
            return Err(Status::OUT_OF_RANGE);
        };

        // Decommit of pages from a contiguous VMO relies on contiguous VMOs not being resizable.
        debug_assert!(!self.is_resizable() || !self.is_contiguous());

        self.cow_pages.decommit_range(cow_range)
    }

    fn zero_range(&self, offset: u64, len: u64) -> Result<(), Status> {
        self.zero_range_internal(offset, len, /*dirty_track=*/ true)
    }

    fn zero_range_untracked(&self, offset: u64, len: u64) -> Result<(), Status> {
        // We don't expect any committed pages to remain at the end of this call, so we should be
        // operating on whole pages.
        if !::page::is_page_rounded(offset as usize) || !::page::is_page_rounded(len as usize) {
            return Err(Status::INVALID_ARGS);
        }
        self.zero_range_internal(offset, len, /*dirty_track=*/ false)
    }

    fn unpin(&self, offset: u64, len: u64) {
        stack_pin_init!(let deferred = self.make_deferred_ops());
        ksync::lock!(let mut guard = self.lock());
        let cow_range = self.get_cow_range(offset, len).expect("unpin range out of bounds");
        // SAFETY: `guard` holds `self`'s own VMO lock, which is `self.cow_pages`'s lock, and
        // `deferred` was constructed for `self.cow_pages` by `make_deferred_ops`.
        unsafe {
            self.cow_pages.unpin_locked(
                guard.as_mut().token_mut(),
                cow_range,
                Some(deferred.as_mut()),
            );
        }
    }

    #[inline]
    fn debug_is_range_pinned(&self, offset: u64, len: u64) -> bool {
        ksync::lock!(let guard = self.lock());
        if let Some(cow_range) = self.get_cow_range(offset, len) {
            return self.cow_pages.debug_is_range_pinned_locked(guard.token(), cow_range);
        }
        false
    }

    fn try_lock_range(&self, offset: u64, len: u64) -> Result<(), Status> {
        if !self.is_discardable() {
            return Err(Status::NOT_SUPPORTED);
        }
        let Some(cow_range) = self.get_cow_range(offset, len) else {
            return Err(Status::OUT_OF_RANGE);
        };

        ksync::lock!(let mut guard = self.lock());
        // SAFETY: `guard` holds `self`'s own VMO lock, which is `self.cow_pages`'s lock.
        unsafe { self.cow_pages.try_lock_range_locked(guard.as_mut().token_mut(), cow_range) }
    }

    fn lock_range(&self, offset: u64, len: u64) -> Result<zx_vmo_lock_state_t, Status> {
        if !self.is_discardable() {
            return Err(Status::NOT_SUPPORTED);
        }
        let Some(cow_range) = self.get_cow_range(offset, len) else {
            return Err(Status::OUT_OF_RANGE);
        };

        ksync::lock!(let mut guard = self.lock());
        // SAFETY: `guard` holds `self`'s own VMO lock, which is `self.cow_pages`'s lock.
        unsafe { self.cow_pages.lock_range_locked(guard.as_mut().token_mut(), cow_range) }
    }

    fn unlock_range(&self, offset: u64, len: u64) -> Result<(), Status> {
        if !self.is_discardable() {
            return Err(Status::NOT_SUPPORTED);
        }
        let Some(cow_range) = self.get_cow_range(offset, len) else {
            return Err(Status::OUT_OF_RANGE);
        };

        ksync::lock!(let mut guard = self.lock());
        // SAFETY: `guard` holds `self`'s own VMO lock, which is `self.cow_pages`'s lock.
        unsafe { self.cow_pages.unlock_range_locked(guard.as_mut().token_mut(), cow_range) }
    }

    fn read<'a>(
        &self,
        offset: u64,
        data: &'a mut [MaybeUninit<u8>],
    ) -> Result<&'a mut [u8], Status> {
        // `read_raw` unconditionally checks `is_kernel_address(ptr)` even when `len == 0`, so pass
        // a valid kernel stack pointer for empty slices (whose `as_mut_ptr()` is a dangling
        // non-null sentinel like `0x1`).
        let mut dummy = MaybeUninit::<u8>::uninit();
        let ptr = if data.is_empty() { core::ptr::from_mut(&mut dummy) } else { data.as_mut_ptr() };
        // SAFETY: `ptr` is a valid kernel pointer valid for writing `data.len()` bytes within the
        // single allocation of `data` (or points to `dummy` when `data.is_empty()`, in which case
        // `read_raw` writes 0 bytes). `data` is exclusively borrowed, so no other Rust access to
        // it can occur during the call. (Rust references into memory backed by VMO pages can
        // only be formed by unsafe code, e.g. through a pinned kernel mapping, which must ensure
        // that the VMO is not accessed through other paths while such references are live.)
        unsafe { self.read_raw(ptr, offset, data.len()) }?;
        // SAFETY: By `VmObjectPaged::read_raw`'s `# Safety-usable invariant`, all `data.len()`
        // bytes in `data` have been initialized when `read_raw` returns `Ok(())`.
        Ok(unsafe { data.assume_init_mut() })
    }

    fn write(&self, offset: u64, data: &[u8]) -> Result<(), Status> {
        // `write_raw` unconditionally checks `is_kernel_address(ptr)` even when `len == 0`, so
        // pass a valid kernel stack pointer for empty slices (whose `as_ptr()` is a dangling
        // non-null sentinel like `0x1`).
        let dummy = 0u8;
        let ptr = if data.is_empty() { core::ptr::from_ref(&dummy) } else { data.as_ptr() };
        // SAFETY: `ptr` is a valid kernel pointer to `data.len()` bytes of initialized memory
        // within the single allocation of `data` (or points to `dummy` when `data.is_empty()`, in
        // which case `write_raw` reads 0 bytes). `data` is a shared borrow, so it cannot be
        // mutated by Rust during the call. (Rust references into memory backed by VMO pages can
        // only be formed by unsafe code, e.g. through a pinned kernel mapping, which must ensure
        // that the VMO is not written through other paths while such references are live.)
        unsafe { self.write_raw(ptr, offset, data.len()) }
    }

    unsafe fn read_user_bytes(
        &self,
        buffer: UserOutPtr<u8>,
        offset: u64,
        size: usize,
        options: VmObjectReadWriteOptions,
    ) -> (Result<(), Status>, usize) {
        self.vmo.assert_canary();
        // read routine that uses copy_to_user
        let read_routine = |src: *mut u8,
                            dest_offset: usize,
                            copy_len: usize|
         -> Result<(), UserCopyCaptureFaultsError> {
            let dst = buffer.element_offset(dest_offset);
            // SAFETY: By `read_write_internal`'s `# Safety-usable invariant`, `src` points to
            // `copy_len` readable bytes within a single VMO page's physmap mapping, which the
            // out-of-line copy assembly tolerates being concurrently accessed through other
            // mappings (and aliasing `dst`'s physical page), and `dst` is a user pointer. Per
            // `VmObjectInterface::read_user_bytes`'s `# Safety` contract (plus
            // `lockdep::assert_no_locks_held()` below), the caller is in blockable thread context
            // with interrupts enabled and no spinlocks held (only the VMO `CriticalMutex` and any
            // untracked disjoint outer mutex are held), satisfying `CopyContext::BlockingAllowed`.
            unsafe {
                arch_copy_to_user_capture_faults(
                    dst.as_ptr().cast(),
                    src.cast(),
                    copy_len,
                    CopyContext::BlockingAllowed,
                )
            }
        };

        // As we may need to perform fault resolution later, ensure our caller is not holding any
        // locks.
        lockdep::assert_no_locks_held();

        // SAFETY: `read_routine` only reads `[src, src + copy_len)`, and all
        // `read_write_internal` / `thread::soft_fault_in_range` preconditions are forwarded from
        // `VmObjectInterface::read_user_bytes`'s `# Safety` contract.
        unsafe { self.read_write_internal(offset, size, false, options, read_routine) }
    }

    unsafe fn write_user_bytes(
        &self,
        buffer: UserInPtr<u8>,
        offset: u64,
        size: usize,
        options: VmObjectReadWriteOptions,
        mut on_bytes_transferred: Option<&mut dyn FnMut(u64, usize)>,
    ) -> (Result<(), Status>, usize) {
        self.vmo.assert_canary();
        // write routine that uses copy_from_user
        let base_vmo_offset = offset;
        let write_routine = |dst: *mut u8,
                             dest_offset: usize,
                             copy_len: usize|
         -> Result<(), UserCopyCaptureFaultsError> {
            let src = buffer.element_offset(dest_offset);
            // SAFETY: By `read_write_internal`'s `# Safety-usable invariant`, `dst` points to
            // `copy_len` writable bytes within a single owned VMO page's physmap mapping, which
            // the out-of-line copy assembly tolerates being concurrently accessed through other
            // mappings (and aliasing `src`'s physical page), and `src` is a user pointer. Per
            // `VmObjectInterface::write_user_bytes`'s `# Safety` contract (plus
            // `lockdep::assert_no_locks_held()` below), the caller is in blockable thread context
            // with interrupts enabled and no spinlocks held (only the VMO `CriticalMutex` and any
            // untracked disjoint outer mutex are held), satisfying `CopyContext::BlockingAllowed`.
            let copy_result = unsafe {
                arch_copy_from_user_capture_faults(
                    dst.cast(),
                    src.as_ptr().cast(),
                    copy_len,
                    CopyContext::BlockingAllowed,
                )
            };

            if copy_result.is_ok()
                && let Some(cb) = on_bytes_transferred.as_mut()
            {
                cb(base_vmo_offset + (dest_offset as u64), copy_len);
            }
            copy_result
        };

        // As we may need to perform fault resolution later, ensure our caller is not holding any
        // locks.
        lockdep::assert_no_locks_held();

        // SAFETY: `write_routine` only writes `[dst, dst + copy_len)`, and all
        // `read_write_internal` / `thread::soft_fault_in_range` preconditions are forwarded from
        // `VmObjectInterface::write_user_bytes`'s `# Safety` contract.
        unsafe { self.read_write_internal(offset, size, true, options, write_routine) }
    }

    fn lookup_pages(
        &self,
        offset: u64,
        len: u64,
        lookup_fn: &mut dyn FnMut(u64, PAddr) -> Status,
    ) -> Result<(), Status> {
        self.vmo.assert_canary();
        let Some(cow_range) = self.get_cow_range(offset, len) else {
            return Err(Status::OUT_OF_RANGE);
        };

        ksync::lock!(let guard = self.lock());
        let undo_offset = self.cow_range.offset;
        self.cow_pages.lookup_locked(guard.token(), cow_range, |offset, pa| {
            // Need to undo the parent offset before forwarding to `lookup_fn`, which is ignorant
            // of slices.
            lookup_fn(offset - undo_offset, pa)
        })
    }

    fn lookup_contiguous(&self, offset: u64, len: u64) -> Result<PAddr, Status> {
        self.vmo.assert_canary();

        // We should consider having the callers round up to page boundaries and then check whether
        // the length is page-aligned.
        if len == 0 || !::page::is_page_rounded(offset as usize) {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        ksync::lock!(let guard = self.lock());

        // SAFETY: `guard` holds `self`'s own VMO lock.
        let Some(cow_range) =
            (unsafe { self.get_cow_range_size_check_locked(guard.token(), offset, len) })
        else {
            return Err(Status::OUT_OF_RANGE);
        };

        if !self.is_contiguous() && cow_range.len != (::page::SIZE as u64) {
            core::hint::cold_path();
            // Multi-page lookup only supported for contiguous VMOs.
            return Err(Status::BAD_STATE);
        }

        // Verify that all pages are present, and assert that the present pages are contiguous
        // since we only support `len > page::SIZE` for contiguous VMOs. The state is kept in a
        // single struct so the closure captures one pointer rather than one per variable.
        struct State {
            first_offset: u64,
            first_paddr: PAddr,
            count: u64,
        }
        let mut state = State { first_offset: 0, first_paddr: PAddr(0), count: 0 };
        // A `move` closure captures `st` itself rather than each field it accesses.
        let st = &mut state;
        // This has to work for child slices with non-zero `cow_range.offset` also, which means
        // even if all pages are present, the first `cur_offset` can be `offset +
        // cow_range.offset`.
        let status =
            self.cow_pages.lookup_locked(guard.token(), cow_range, move |cur_offset, pa| {
                if st.count == 0 {
                    st.first_offset = cur_offset;
                    st.first_paddr = pa;
                }
                st.count += 1;
                assert!(st.first_paddr.0 + ((cur_offset - st.first_offset) as usize) == pa.0);
                Status::NEXT
            });
        assert!(status.is_ok());
        if state.count != cow_range.len / (::page::SIZE as u64) {
            return Err(Status::NOT_FOUND);
        }
        Ok(state.first_paddr)
    }

    #[inline(never)]
    fn take_pages(
        &self,
        offset: u64,
        len: u64,
        mut pages: Pin<&mut VmPageSpliceList>,
    ) -> Result<(), Status> {
        self.vmo.assert_canary();

        // TODO: Check that the region is locked once locking is implemented
        if self.is_contiguous() {
            core::hint::cold_path();
            return Err(Status::NOT_SUPPORTED);
        }

        let Some(mut range) = self.get_cow_range(offset, len) else {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        };
        if !range.is_empty() && !range.is_page_aligned() {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        // Initialize the splice list to the right size.
        pages.as_mut().initialize(range.len);
        if range.is_empty() {
            return Ok(());
        }
        let mut splice_offset = 0u64;

        stack_pin_init!(let page_request = MultiPageRequest::new());
        // A single exit, so that the drop of `page_request` is emitted once.
        'take: {
            while !range.is_empty() {
                // SAFETY: `range` is page-aligned (checked above), and stays so, as each call
                // returns a page-aligned length of at most `range.len` (the Safety-usable invariant
                // of `VmCowPages::take_pages`). `self.cow_pages` is a non-hidden `VmCowPages` in
                // `LifeCycle::Alive`, as `self` is not being destroyed. `initialize` above asserted
                // that `pages` was constructed and empty, and left it initialized, not finalized
                // and of length `range.len`, and every iteration keeps that length equal to
                // `splice_offset + range.len`. A call that returns `Err(Status::SHOULD_WAIT)`
                // leaves `pages` not finalized (same invariant), and any other result ends the
                // loop.
                let (status, taken_len) = unsafe {
                    self.cow_pages.take_pages(
                        range,
                        splice_offset,
                        pages.as_mut(),
                        page_request.as_ref(),
                    )
                };
                if status != Err(Status::SHOULD_WAIT) && status.is_err() {
                    break 'take status;
                }
                // We would only have failed to take anything if status was not `Ok(())`, which in
                // this case would be `Err(Status::SHOULD_WAIT)` as that is the only error we can
                // reach here with.
                debug_assert!(taken_len > 0 || status == Err(Status::SHOULD_WAIT));
                // We should have taken the entire range requested if the status was `Ok(())`.
                debug_assert!(status.is_err() || taken_len == range.len);
                // We should not have taken any more than the requested range.
                debug_assert!(taken_len <= range.len);

                splice_offset += taken_len;

                // Record the completed portion.
                range = range.trimmed_from_start(taken_len);

                if status == Err(Status::SHOULD_WAIT) {
                    core::hint::cold_path();
                    if let Err(status) = page_request.as_ref().wait(true) {
                        break 'take Err(status);
                    }
                }
            }
            Ok(())
        }
    }

    /// See [`VmObjectInterface::supply_pages`], whose `# Preconditions` the caller must meet.
    fn supply_pages(
        &self,
        offset: u64,
        len: u64,
        mut pages: Pin<&mut VmPageSpliceList>,
        options: SupplyOptions,
    ) -> Result<(), Status> {
        self.vmo.assert_canary();

        // We need this check here instead of in `supply_pages_locked`, as we do use that
        // function to provide pages to contiguous VMOs as well.
        if self.is_contiguous() {
            core::hint::cold_path();
            return Err(Status::NOT_SUPPORTED);
        }
        let Some(range) = self.get_cow_range(offset, len) else {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        };

        if range.is_empty() {
            return Ok(());
        }
        // `supply_pages_locked` requires these, and nothing else checks them here. Both callers,
        // zx_pager_supply_pages and zx_vmo_transfer_data, check alignment and fill `pages` with
        // `take_pages`, so the asserts cannot fail.
        assert!(options != SupplyOptions::PhysicalPageProvider);
        assert!(range.is_page_aligned());
        assert!(pages.is_finalized() && pages.position() == 0 && pages.length() == len);

        // Pre-process pages, which includes converting any references to real pages if necessary.
        // Forward progress is guaranteed as pages in the `VmPageSpliceList` aren't tracked in page
        // queues, and can't be compressed back into references.
        // SAFETY: Per the `# Preconditions` of `VmObjectInterface::supply_pages`, each reference
        // in `pages` is a live, non-temporary compressed reference of `pmm::node()`'s
        // `VmCompression`, owned by its one slot, and the caller is in blockable thread context
        // with no active `ChainLockTransaction` and no locks held.
        unsafe { self.cow_pages.process_pages_for_supply(pages.as_mut()) }?;

        stack_pin_init!(let deferred = self.make_deferred_ops());
        ksync::lock!(let mut guard = self.lock_ordered());
        // SAFETY: `guard` holds `self`'s own VMO lock, which is `self.cow_pages`'s lock.
        // `self.cow_pages` is not hidden, and it is not contiguous, as `self` is not (checked
        // above). `deferred` was constructed for it. `range` is page-aligned, `options` is
        // `PagerSupply` or `TransferData`, and `pages` is finalized at position 0 with length
        // `len` (asserted above), and `range.len` is `len`. Per the `# Preconditions` of
        // `VmObjectInterface::supply_pages`, each page in `pages` is an `OBJECT`-state page owned
        // by its one slot and in no queue or list, which meets the contract of `free_page`, and
        // each reference is a live, non-temporary compressed reference of `pmm::node()`'s
        // `VmCompression`, owned by its one slot. Each page `process_pages_for_supply` put in place
        // of a reference is such a page too (its Safety-usable invariant). If `self.cow_pages` has
        // a page source, `process_pages_for_supply` returned `Ok(())` and so left no references
        // (its Safety-usable invariant). This function took `self`'s lock itself and holds no
        // reference into `self.cow_pages`'s page list.
        unsafe {
            self.cow_pages.supply_pages_locked(
                guard.as_mut().token_mut(),
                range,
                pages,
                options,
                deferred.as_mut(),
            )
        }
    }

    fn fail_page_requests(
        &self,
        offset: u64,
        len: u64,
        error_status: Status,
    ) -> Result<(), Status> {
        ksync::lock!(let guard = self.lock());
        if let Some(cow_range) = self.get_cow_range(offset, len) {
            return self.cow_pages.fail_page_requests_locked(
                guard.token(),
                cow_range,
                error_status,
            );
        }
        Err(Status::OUT_OF_RANGE)
    }

    #[inline(never)]
    fn dirty_pages(&self, offset: u64, len: u64) -> Result<(), Status> {
        let Some(cow_range) = self.get_cow_range(offset, len) else {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        };
        if !cow_range.is_page_aligned() {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        // It is possible to encounter delayed PMM allocations, which requires waiting on
        // `page_request`.
        let mut page_request = AnonymousPageRequest::new();

        // Initialize a list of allocated pages that `dirty_pages` will allocate any new pages into
        // before inserting them in the VMO. Allocated pages can therefore be shared across multiple
        // calls to `dirty_pages`. Instead of having to allocate and free pages in case
        // `dirty_pages` cannot successfully dirty the entire range atomically, we can just hold on
        // to the allocated pages and use them for the next call. This ensures that we are making
        // forward progress with each successive call to `dirty_pages`.
        stack_pin_init!(let alloc_list = VmPageDoublyLinkedList::new());
        let mut alloc_list = DropGuard::new(alloc_list, |alloc_list| {
            if !alloc_list.is_empty() {
                core::hint::cold_path();
                // SAFETY: Only `self.cow_pages.dirty_pages` adds pages to `alloc_list`, and per
                // its Safety-usable invariant it leaves there only valid, exclusively owned,
                // non-loaned `ALLOC`-state pages in no page queue and no other list, and adds
                // nothing when `self.cow_pages` is `Contiguous`.
                unsafe { self.cow_pages.free_pages(alloc_list) };
            }
        });
        loop {
            // SAFETY: `self.cow_pages` is a non-hidden `VmCowPages` in `LifeCycle::Alive`, as
            // `self` is not being destroyed. `cow_range` is page aligned (checked above).
            // `alloc_list` is empty on the first call, and after each call holds only valid,
            // exclusively owned, non-loaned `ALLOC`-state pages in no page queue and no other list
            // (the Safety-usable invariant of `VmCowPages::dirty_pages`). They are not otherwise
            // accessed, so their physmap frames are writable with no other access during the
            // call.
            match unsafe {
                self.cow_pages.dirty_pages(cow_range, alloc_list.as_mut(), &mut page_request)
            } {
                Ok(()) => return Ok(()),
                // If the wait was successful, loop around and try the call again, which will
                // re-validate any state that might have changed when the lock was dropped.
                Err(Status::SHOULD_WAIT) => page_request.allocate(true)?,
                Err(status) => return Err(status),
            }
        }
    }

    fn enumerate_dirty_ranges_raw(
        &self,
        offset: u64,
        len: u64,
        dirty_range_fn: &mut dyn FnMut(u64, u64, bool) -> Result<(), Status>,
    ) -> Result<(), Status> {
        ksync::lock!(let guard = self.lock());
        if let Some(cow_range) = self.get_cow_range(offset, len) {
            let undo_offset = self.cow_range.offset;
            // Need to wrap the callback to translate the cow pages offsets back into offsets as
            // seen by this object.
            return self.cow_pages.enumerate_dirty_ranges_locked(
                guard.token(),
                cow_range,
                |range_offset, range_len, range_is_zero| {
                    // `Ok(())` corresponds to `ZX_OK`, which terminates the walk cleanly, matching
                    // `Status::STOP`.
                    dirty_range_fn(range_offset - undo_offset, range_len, range_is_zero)
                        .err()
                        .unwrap_or(Status::STOP)
                },
            );
        }
        Err(Status::OUT_OF_RANGE)
    }

    fn query_pager_vmo_stats(&self, reset: bool) -> Result<zx_pager_vmo_stats_t, Status> {
        ksync::lock!(let mut guard = self.cow_pages().lock());
        self.cow_pages().query_pager_vmo_stats_locked(guard.as_mut().token_mut(), reset)
    }

    fn writeback_begin(&self, offset: u64, len: u64, is_zero_range: bool) -> Result<(), Status> {
        ksync::lock!(let mut guard = self.lock());
        if let Some(cow_range) = self.get_cow_range(offset, len) {
            // SAFETY: `guard` holds `self`'s own VMO lock, which is `self.cow_pages`'s lock.
            return unsafe {
                self.cow_pages.writeback_begin_locked(
                    guard.as_mut().token_mut(),
                    cow_range,
                    is_zero_range,
                )
            };
        }
        Err(Status::OUT_OF_RANGE)
    }

    fn writeback_end(&self, offset: u64, len: u64) -> Result<(), Status> {
        ksync::lock!(let mut guard = self.lock());
        if let Some(cow_range) = self.get_cow_range(offset, len) {
            // SAFETY: `guard` holds `self`'s own VMO lock, which is `self.cow_pages`'s lock.
            return unsafe {
                self.cow_pages.writeback_end_locked(guard.as_mut().token_mut(), cow_range)
            };
        }
        Err(Status::OUT_OF_RANGE)
    }

    fn hint_range(&self, offset: u64, len: u64, hint: EvictionHint) -> Result<(), Status> {
        self.vmo.assert_canary();

        if self.can_block_on_page_requests() && hint == EvictionHint::AlwaysNeed {
            lockdep::assert_no_locks_held();
        }

        // Ignore hints for non user-pager-backed VMOs. We choose to silently ignore hints for
        // incompatible combinations instead of failing. This is because the kernel does not make
        // any explicit guarantees on hints; since they are just hints, the kernel is always free to
        // ignore them.
        if !self.cow_pages.can_root_source_evict() {
            return Ok(());
        }

        let Some(cow_range) = self.get_cow_range(offset, len) else {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        };

        match hint {
            EvictionHint::DontNeed => {
                // SAFETY: By `self.cow_pages`'s safety invariant, `self.cow_pages` is a non-hidden
                // `VmCowPages` in `LifeCycle::Alive`, and the caller holds no locks and can block,
                // as `hint_range`'s doc requires.
                unsafe { self.cow_pages.promote_range_for_reclamation(cow_range) }
            }
            EvictionHint::AlwaysNeed => {
                // Hints are best effort, so ignore any errors in the paging in process.
                // SAFETY: By `self.cow_pages`'s safety invariant, `self.cow_pages` is a non-hidden
                // `VmCowPages` in `LifeCycle::Alive`, and the caller holds no locks and can block,
                // as `hint_range`'s doc requires.
                unsafe {
                    self.cow_pages.protect_range_from_reclamation(
                        cow_range, /*set_always_need=*/ true, /*ignore_errors=*/ true,
                    )
                }
            }
        }
    }

    fn commit_high_priority_pages(&self, offset: u64, len: u64) {
        if !ksync::with_lock(self.lock(), |guard| {
            self.cow_pages.is_high_memory_priority_locked(guard.token())
        }) {
            return;
        }
        // Ignore the result of the prefetch, high priority commit is best effort.
        let _ = self.prefetch_range(offset, len);
    }

    fn set_user_stream_size(&self, ssm: Option<RefPtr<StreamSizeManager>>) {
        // Drop any replaced `StreamSizeManager` after releasing `self.lock()`.
        let _old = ksync::with_lock(self.lock(), |mut guard| {
            // SAFETY: `guard` holds `self`'s own VMO lock, which guards `self.user_stream_size`.
            core::mem::replace(
                unsafe { self.user_stream_size.get_mut(guard.as_mut().token_mut()) },
                ssm,
            )
        });
    }

    fn parent_user_id(&self) -> u64 {
        ksync::lock!(let guard = self.vmo.child_list_lock().lock());
        // SAFETY: `guard` holds the singleton `VmObject::ChildListLock`, which guards
        // `self.parent`.
        if let Some(parent) = *unsafe { self.parent.get(guard.token()) } {
            // SAFETY: By `VmObjectPaged::parent`'s safety invariant, while
            // `VmObject::ChildListLock` is held, `parent` points to a live, pinned, fully
            // initialized `VmObjectPaged` whose `vmo` base subobject and `user_id` atomic remain
            // valid (parent teardown acquires `ChildListLock` in `rehome_children_on_destroy`
            // before dropping its fields or freeing `parent`), with no conflicting mutable borrows.
            return unsafe { parent.as_ref() }.vmo.user_id();
        }
        0
    }

    fn debug_lookup_depth(&self) -> u32 {
        ksync::lock!(let guard = self.lock_ordered());
        self.cow_pages().debug_lookup_depth_locked(guard.token())
    }

    #[cold]
    #[inline(never)]
    fn dump(&self, depth: u32, verbose: bool) {
        self.vmo.assert_canary();
        ksync::lock!(let guard = self.lock());
        let token = guard.token();

        let mut parent_id = 0;
        // Cache the parent value as a raw pointer as it's not safe to dereference once the
        // ChildListLock is dropped, but we can still print out its value.
        let parent_ptr: *const VmObjectPaged = {
            ksync::lock!(let child_guard = self.vmo.child_list_lock().lock());
            let child_token = child_guard.token();
            // SAFETY: `child_token` witnesses `VmObject::ChildListLock` guarding `self.parent`.
            if let Some(parent) = *unsafe { self.parent.get(child_token) } {
                // SAFETY: By `VmObjectPaged::parent`'s safety invariant, while
                // `VmObject::ChildListLock` is held, `parent` points to a live, pinned, fully
                // initialized `VmObjectPaged` whose `vmo` base subobject and `user_id` atomic
                // remain valid, with no conflicting mutable borrows.
                parent_id = unsafe { parent.as_ref() }.vmo.user_id();
                parent.as_ptr().cast_const()
            } else {
                core::ptr::null()
            }
        };

        {
            let mut printer = dump::DepthPrinter::console(depth as usize);
            dump::emit!(
                printer,
                "vmo {:p}/k{} ref {} parent {:p}/k{}",
                self,
                self.vmo.user_id(),
                self.ref_count().ref_count_debug(),
                parent_ptr,
                parent_id,
            );
        }

        // SAFETY: `token` witnesses `self`'s own VMO lock.
        let name = unsafe { self.vmo.get_name_locked(token) };
        if !name.as_bytes().is_empty() {
            let mut printer = dump::DepthPrinter::console(depth as usize + 1);
            dump::emit!(printer, "name {}", name);
        }

        // SAFETY: `token` witnesses `self`'s own VMO lock, which is `self.cow_pages`'s lock.
        unsafe { self.cow_pages().dump_locked(token, depth, verbose) };
    }

    unsafe fn cache_op(&self, offset: u64, len: u64, op: CacheOpType) -> Result<(), Status> {
        self.vmo.assert_canary();
        if len == 0 {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        ksync::lock!(let guard = self.lock_ordered());

        // verify that the range is within the object
        // SAFETY: `guard` holds `self`'s own VMO lock.
        let Some(cow_range) =
            (unsafe { self.get_cow_range_size_check_locked(guard.token(), offset, len) })
        else {
            return Err(Status::OUT_OF_RANGE);
        };

        // This cannot overflow as we already checked the range.
        let cow_end = cow_range.end();
        let cow_offset = cow_range.offset;

        // For syncing instruction caches there may be work that is more efficient to batch
        // together, and so we use an abstract consistency manager to optimize it for the given
        // architecture.
        let mut sync_cm = ArchVmICacheConsistencyManager::new();

        let lookup_fn = |page_offset: u64, pa: PAddr| {
            // This cannot overflow due to the maximum possible size of a VMO.
            let page_end = page_offset + (::page::SIZE as u64);

            // Determine our start and end in terms of vmo offset
            let start = core::cmp::max(page_offset, cow_offset);
            let end = core::cmp::min(cow_end, page_end);

            // Translate to inter-page offset
            debug_assert!(start >= page_offset);
            let op_start_offset = start - page_offset;
            debug_assert!(op_start_offset < (::page::SIZE as u64));

            debug_assert!(end > start);
            let op_len = end - start;

            // SAFETY: Early CPU and cache feature init has completed for any live `VmObjectPaged`.
            // By `lookup_readable_locked`'s `# Safety-usable invariant`, `pa` is a
            // `page::SIZE`-aligned PMM-managed RAM page mapped in the kernel physmap that stays
            // live while its owner's lock is held for this callback, and `page_offset` is
            // `page::SIZE`-aligned and intersects `cow_range`, so `op_start_offset < page::SIZE`
            // and `0 < op_len <= page::SIZE - op_start_offset`. Thus
            // `[pa + op_start_offset, pa + op_start_offset + op_len)` is a non-empty subrange of a
            // single physmap page. Because architectural cache line sizes and the cache writeback
            // granule (`CWG`, at most 2 KiB on arm64) are powers of two `<= page::SIZE` (4 KiB),
            // outward alignment stays strictly within that page without wrapping `usize`.
            // Soundness of `CacheOpType::Invalidate` (discarding dirty data across that granule)
            // is forwarded from `VmObjectInterface::cache_op`'s `# Safety`; other `CacheOpType`
            // variants never discard dirty data.
            unsafe {
                VmObject::cache_op_phys(
                    PAddr(pa.0 + (op_start_offset as usize)),
                    op_len,
                    op,
                    &mut sync_cm,
                );
            }
            Status::NEXT
        };
        self.cow_pages.lookup_readable_locked(guard.token(), cow_range, lookup_fn)
    }

    unsafe fn set_mapping_cache_policy(&self, cache_policy: ArchMmuFlags) -> Result<(), Status> {
        // Is it a valid cache flag?
        if (cache_policy as u32) & !ZX_CACHE_POLICY_MASK != 0 {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        'locked: {
            ksync::lock!(let mut guard = self.lock());
            let token = guard.as_mut().token_mut();

            // conditions for allowing the cache policy to be set:
            // 1) vmo has no pinned pages
            // 2) vmo has no mappings
            // 3) vmo has no children
            // 4) vmo is not a child
            if self.cow_pages.pinned_page_count_locked(token) > 0 {
                core::hint::cold_path();
                break 'locked Err(Status::BAD_STATE);
            }

            // SAFETY: `token` witnesses `self`'s own VMO lock.
            if unsafe { self.vmo.num_mappings_locked(token) } != 0 {
                core::hint::cold_path();
                break 'locked Err(Status::BAD_STATE);
            }

            // The `ChildListLock` needs to be held to inspect the children/parent pointers, however
            // we do not need to hold it over the remainder of this method as the main VMO lock is
            // held, and creating a new child happens under that lock as well since the creation
            // path must, in a single lock acquisition, be checking `cache_policy` and creating the
            // child.
            let has_children_or_parent = {
                ksync::lock!(let child_guard = self.vmo.child_list_lock().lock());
                let child_token = child_guard.token();

                // SAFETY: `child_token` witnesses the singleton `VmObject::ChildListLock`, which
                // guards the children list and `self.parent`.
                unsafe {
                    self.vmo.has_children_locked(child_token)
                        || self.parent.get(child_token).is_some()
                }
            };
            if has_children_or_parent {
                core::hint::cold_path();
                break 'locked Err(Status::BAD_STATE);
            }

            // Forbid if there are references, or if this object is a reference itself. We do not
            // want cache policies to diverge across references. Note that this check is required in
            // addition to the `children_list` and `parent` check, because it is possible for a
            // non-reference parent to go away, which will trigger the election of a reference as
            // the new owner for the remaining `reference_list`, and also reset `parent`.
            //
            // SAFETY: `token` witnesses `self`'s own VMO lock, which guards `self.reference_list`.
            if !unsafe { self.reference_list.get(token) }.is_empty() {
                core::hint::cold_path();
                break 'locked Err(Status::BAD_STATE);
            }
            if self.is_reference() {
                core::hint::cold_path();
                break 'locked Err(Status::BAD_STATE);
            }

            // Forbid if the underlying `VmCowPages` still has a parent or children. Even if
            // `children_list` is empty and `parent` is `None`, `cow_pages` can still have a hidden
            // parent (e.g., when a hidden parent merge was skipped due to a pending child range
            // update or OOM, or when siblings still share a hidden parent after their original
            // parent closed).
            if self.cow_pages.has_parent_locked(token)
                || !self.cow_pages.has_no_children_locked(token)
            {
                core::hint::cold_path();
                break 'locked Err(Status::BAD_STATE);
            }

            // It does not make sense for a pager-backed or discardable VMO to be uncached.
            if self.is_user_pager_backed() || self.is_discardable() {
                // SAFETY: `token` witnesses `self`'s own VMO lock.
                debug_assert!(
                    unsafe { self.vmo.get_mapping_cache_policy_locked(token) }
                        == ARCH_MMU_FLAG_CACHED
                );
                if cache_policy == ARCH_MMU_FLAG_CACHED {
                    break 'locked Ok(());
                }
                core::hint::cold_path();
                break 'locked Err(Status::BAD_STATE);
            }

            // Set the cache policy before informing the `VmCowPages`, as it may make decisions
            // based on the final cache policy.
            // SAFETY: `token` witnesses exclusive ownership of `self`'s own VMO lock,
            // `cache_policy` was verified above to contain only bits within `ZX_CACHE_POLICY_MASK`,
            // `self` was verified above to have no active mappings, children, or parent, and
            // cache-policy soundness for future mappings is forwarded from
            // `VmObjectInterface::set_mapping_cache_policy`'s `# Safety` contract.
            unsafe {
                self.vmo.set_cache_policy_locked(token, cache_policy);
            }

            // Asks the cow pages to perform any internal transitions and, most importantly, clean
            // and invalidate any committed pages. In the case of going from cached->uncached the
            // clean+invalidate ensures that any modifications are cleaned back to RAM so that an
            // uncached mapping sees any modifications made prior to changing the cache policy. When
            // going from uncached->cached due to the cached physmap there could be cache lines that
            // hold stale data of the pages that were modified via an uncached mapping. As these
            // cache lines are, by definition, clean, a clean+invalidate will simply invalidate them
            // and not write them back, ensuring that a future access via a cached mapping sees the
            // up to date value.
            // Note that uncached here refers to any of the uncached policies: device, write
            // combining, etc. Transitioning between different uncached policies does not require a
            // cache operation for correctness, but it is also harmless and not a case we attempt to
            // optimize for.
            // SAFETY: `token` witnesses `self`'s own VMO lock, which is `self.cow_pages`'s lock.
            unsafe {
                self.cow_pages.finish_cache_policy_transition_locked(token);
            }

            Ok(())
        }
    }

    fn create_clone(
        &self,
        resizable: Resizability,
        snapshot_type: SnapshotType,
        offset: u64,
        size: u64,
        copy_name: bool,
    ) -> Result<RefPtr<VmObject>, Status> {
        ltracef!("vmo {:p} offset {:#x} size {:#x}\n", self, offset, size);

        self.vmo.assert_canary();

        // Copy-on-write clones of contiguous VMOs do not have meaningful semantics, so forbid
        // them.
        if self.is_contiguous() {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        // offset must be page aligned
        if !::page::is_page_rounded(offset as usize) {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        // size must be page aligned and not too large.
        if !::page::is_page_rounded(size as usize) {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }
        if size > VmObject::MAX_SIZE {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }
        let Some(cow_range) = self.get_cow_range(offset, size) else {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        };

        // Pre-allocate storage for VmObjectPaged before create_clone_locked links the new
        // VmCowPages into the hierarchy so that wrapping the child VmCowPages cannot fail on OOM.
        // This scope keeps ownership of the storage, rather than moving it into `on_created`, so
        // that when clone creation fails it is freed after the locks have been released.
        let mut vmo_mem = Some(UninitVmObjectPaged::alloc()?);

        // No `return` or `?` inside the lock scope: every way out goes through the end of the
        // block, so that the lock and `deferred` are released in one place.
        let result = {
            stack_pin_init!(let deferred = self.make_deferred_ops());
            ksync::lock!(let mut guard = self.lock_ordered());
            let token = guard.as_mut().token_mut();
            // check that we're not uncached in some way
            // SAFETY: `token` witnesses `self`'s own VMO lock.
            if unsafe { self.vmo.get_mapping_cache_policy_locked(token) } != ARCH_MMU_FLAG_CACHED {
                core::hint::cold_path();
                Err(Status::BAD_STATE)
            } else {
                // If we are a slice we require a unidirection clone, as performing a bi-directional
                // clone through a slice does not yet have defined semantics.
                let require_unidirection = self.is_slice();
                // On success the callback runs with the lock of the new child held, which is
                // released once it returns.
                let on_created =
                    |parent_token: &LockToken<'_, VmCowPagesLockClass>,
                     child: RefPtr<VmCowPages>,
                     child_token: &mut LockToken<'_, VmCowPagesLockClass>| {
                        let mut options = 0;
                        if resizable == Resizability::Resizable {
                            options |= Self::RESIZABLE;
                        }
                        if self.can_block_on_page_requests() {
                            options |= Self::CAN_BLOCK_ON_PAGE_REQUESTS;
                        }
                        let vmo_mem = vmo_mem.take().expect("on_created runs at most once");
                        // SAFETY: `child` is the newly created visible clone, with no paged
                        // backlink or other `VmObjectPaged` referring to it, and `options` lacks
                        // `REFERENCE`. Below, before `vmo` is published or dropped, `vmo` is
                        // installed as `child`'s backlink and `child` is transitioned to `Alive`.
                        // `VmCowRange::new(0, u64::MAX)` is the range of a non-slice VMO, and
                        // `ARCH_MMU_FLAG_CACHED` is statically asserted within
                        // `ZX_CACHE_POLICY_MASK` and is the default cache policy of a paged VMO.
                        let vmo = unsafe {
                            vmo_mem.init(
                                options,
                                child,
                                VmCowRange::new(0, u64::MAX),
                                ARCH_MMU_FLAG_CACHED,
                            )
                        };

                        // Now that everything has succeeded we can wire up cow pages references.
                        // The VMO will be placed in the global list later once lock has been
                        // dropped.
                        // SAFETY: `child_token` witnesses `vmo`'s lock (`vmo.cow_pages`'s lock),
                        // and `vmo` is a newly initialized `VmObjectPaged` with full allocation
                        // provenance whose `destroy` clears the backlink under its lock.
                        unsafe {
                            vmo.cow_pages()
                                .set_paged_backlink_locked(child_token, NonNull::new(vmo.as_raw()));
                        }
                        vmo.cow_pages().transition_to_alive_locked(child_token);

                        // Install the parent.
                        {
                            ksync::lock!(let mut list_guard = self.vmo.child_list_lock().lock());
                            let list_token = list_guard.as_mut().token_mut();
                            // SAFETY: `list_token` witnesses the singleton
                            // `VmObject::ChildListLock` guarding `vmo.parent`, and `self` carries
                            // full allocation provenance via `self.as_raw()`.
                            *unsafe { vmo.parent.get_mut(list_token) } =
                                NonNull::new(self.as_raw().cast());

                            // add the new vmo as a child before we do anything, since its
                            // `destroy` expects to find it in its parent's child list
                            // SAFETY: `list_token` witnesses `VmObject::ChildListLock`, `vmo` is a
                            // newly initialized `VmObjectPaged` (`is_paged()`, distinct from `self`
                            // and not yet in any child list) whose `vmo` base subobject had full
                            // provenance exposed at construction, and `destroy` calls
                            // `rehome_children_on_destroy` to unlink it before either VMO is
                            // destroyed.
                            let _ = unsafe { self.vmo.add_child_locked(list_token, &vmo.vmo) };
                        }

                        if copy_name {
                            // SAFETY: `parent_token` witnesses `self`'s own VMO lock, and `vmo`'s
                            // own VMO lock (`child.lock()`) is exclusively held via `child_token`.
                            unsafe { vmo.vmo.copy_name_locked(&self.vmo, parent_token) };
                        }

                        vmo
                    };
                // SAFETY: `token` is for `self.cow_pages`'s lock, with no conflicting borrow of
                // its page list live. `self.cow_pages` is a visible node in `LifeCycle::Alive`,
                // `cow_range` is page-aligned, and `deferred` was constructed for
                // `self.cow_pages`. `on_created` transitions `child` to `Alive` before it returns
                // and moves `child` into `vmo`, whose `destroy` calls `maybe_dead_transition()`
                // before it releases `child`.
                unsafe {
                    self.cow_pages().create_clone_locked(
                        token,
                        snapshot_type,
                        require_unidirection,
                        cow_range,
                        &deferred,
                        on_created,
                    )
                }
            }
        };
        let vmo = result?;

        // Add to the global list now that fully initialized.
        // SAFETY: `vmo` is in no global list, and only this function adds it to one. The local
        // `RefPtr` keeps it alive, so its `destroy` cannot run before it is added. It is a fully
        // initialized, pinned heap object that `destroy` removes from the list before it is freed.
        unsafe { vmo.vmo.add_to_global_list() };

        Ok(Self::into_vm_object(vmo))
    }

    fn create_child_slice(
        &self,
        offset: u64,
        size: u64,
        copy_name: bool,
    ) -> Result<RefPtr<VmObject>, Status> {
        ltracef!("vmo {:p} offset {:#x} size {:#x}\n", self, offset, size);

        self.vmo.assert_canary();

        // Offset must be page aligned.
        if !::page::is_page_rounded(offset as usize) {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        // Make sure size is page aligned.
        if !::page::is_page_rounded(size as usize) {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }
        if size > VmObject::MAX_SIZE {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }

        let mut options = Self::SLICE;
        if self.is_contiguous() {
            options |= Self::CONTIGUOUS;
        }

        self.create_child_reference_common(options, true, offset, size, copy_name)
            .map(|(child, _)| child)
    }

    fn create_child_reference(
        &self,
        resizable: Resizability,
        offset: u64,
        size: u64,
        copy_name: bool,
    ) -> Result<(RefPtr<VmObject>, bool), Status> {
        ltracef!("vmo {:p} offset {:#x} size {:#x}\n", self, offset, size);

        self.vmo.assert_canary();

        // A reference spans the entirety of the parent. The specified range has no meaning,
        // require it to be zero.
        if offset != 0 || size != 0 {
            core::hint::cold_path();
            return Err(Status::INVALID_ARGS);
        }

        if self.is_slice() {
            core::hint::cold_path();
            return Err(Status::NOT_SUPPORTED);
        }
        assert!(self.cow_range.offset == 0);

        // Not supported for contiguous VMOs. Can use slices instead as contiguous VMOs are
        // non-resizable and support slices.
        if self.is_contiguous() {
            core::hint::cold_path();
            return Err(Status::NOT_SUPPORTED);
        }

        if resizable == Resizability::Resizable {
            // Cannot create a resizable reference from a non-resizable VMO.
            if !self.is_resizable() {
                core::hint::cold_path();
                return Err(Status::NOT_SUPPORTED);
            }
        }

        let mut options = 0;

        // Reference inherits resizability from parent.
        if self.is_resizable() {
            options |= Self::RESIZABLE;
        }

        self.create_child_reference_common(options, false, 0, 0, copy_name)
    }

    fn child_type(&self) -> ChildType {
        // Slices are implemented as references internally so for the purposes of reporting the
        // expected type back to the user the slice check must be done before the plain reference
        // check.
        if self.is_slice() {
            return ChildType::kSlice;
        }
        if self.is_reference() {
            return ChildType::kReference;
        }
        self.cow_clone_or_not_child()
    }

    fn heap_allocation_bytes(&self) -> usize {
        ksync::lock!(let guard = self.cow_pages().lock());
        self.cow_pages().heap_allocation_bytes_locked(guard.token()) as usize
    }

    fn reclamation_event_count(&self) -> u64 {
        ksync::lock!(let guard = self.cow_pages().lock());
        self.cow_pages().reclamation_event_count_locked(guard.token())
    }

    unsafe fn get_page(
        &self,
        offset: u64,
        pf_flags: u32,
        page_request: Option<Pin<&MultiPageRequest>>,
    ) -> Result<(VmPagePtr, PAddr), Status> {
        if (pf_flags & fault::flag::FAULT_MASK) != 0 {
            // SAFETY: `pf_flags` has `FAULT_MASK` set, so the caller guarantees `page_request`
            // satisfies `VmObjectInterface::get_page`'s `# Safety` contract.
            return unsafe { self.get_page_fault(offset, pf_flags, page_request) };
        }

        let write = (pf_flags & fault::flag::WRITE) != 0;
        // Non-faulting lookups never use `DeferredOps`, so skip constructing it (which may walk to
        // the root and acquire the page source's paged VMO lock).
        'locked: {
            ksync::lock!(let mut guard = self.lock_ordered());
            // SAFETY: `guard` holds `self`'s own VMO lock via `lock_ordered()`, `self.cow_pages`
            // is `LifeCycle::Alive` and not a hidden node by `self.cow_pages`'s safety invariant,
            // and `page::SIZE` is page-aligned and non-zero.
            stack_try_pin_init!(let cursor = unsafe {
                self.get_lookup_cursor_locked(
                    guard.as_mut().token_mut(),
                    offset,
                    ::page::SIZE as u64,
                )
            });
            let mut cursor = match cursor {
                Ok(cursor) => cursor,
                Err(err) => {
                    core::hint::cold_path();
                    break 'locked Err(err);
                }
            };
            // Hardware faults are considered to update access times separately, all other lookup
            // reasons should do the default update of access time.
            if (pf_flags & fault::flag::HW_FAULT) != 0 {
                cursor.as_mut().disable_mark_accessed();
            }
            match cursor.as_mut().maybe_page(write) {
                Some(p) => {
                    // SAFETY: `p` was returned by `cursor.maybe_page`, so by its `# Safety-usable
                    // invariant` it is a valid committed `VmPage` while `cursor` holds the owner's
                    // lock.
                    Ok((p, unsafe { p.paddr() }))
                }
                None => Err(Status::NOT_FOUND),
            }
        }
    }

    fn get_page_blocking(&self, offset: u64, pf_flags: u32) -> Result<(VmPagePtr, PAddr), Status> {
        // TODO(https://fxbug.dev/42175933): Enforce no locks held as this might wait whilst
        // holding a lock.
        stack_pin_init!(let page_request = MultiPageRequest::new());
        loop {
            // SAFETY: `page_request` is unconditionally `Some` and points to a stack-pinned
            // `MultiPageRequest` constructed with `early_wake = false` and no active request. The
            // loop only repeats after `Err(Status::SHOULD_WAIT)` and a successful `wait(true)`,
            // which completes and clears the active request when `early_wake` is false. Any other
            // result (including a hypothetical `Status::NEXT`, which `VmObjectPaged::get_page` /
            // `LookupCursor::require_page` cannot produce because single-page requests are not
            // batched) exits the loop immediately and drops `page_request` (cancelling any active
            // request), so an unfinalized batched request cannot persist across iterations.
            match unsafe { self.get_page(offset, pf_flags, Some(page_request.as_ref())) } {
                Err(Status::SHOULD_WAIT) => {
                    page_request.as_ref().wait(true)?;
                }
                res => return res,
            }
        }
    }

    fn detach_source(&self) {
        self.cow_pages().detach_source();
    }

    fn get_page_source_koid(&self) -> Option<zx_koid_t> {
        if self.is_reference() { None } else { self.cow_pages().get_page_source_koid() }
    }

    fn get_attributed_memory_in_range(
        &self,
        offset_bytes: u64,
        len_bytes: u64,
    ) -> AttributionCounts {
        ksync::lock!(let guard = self.lock_ordered());
        // SAFETY: `guard` holds `self`'s own VMO lock.
        unsafe {
            self.get_attributed_memory_in_range_locked(guard.token(), offset_bytes, len_bytes)
        }
    }

    fn get_attributed_memory_in_reference_owner(&self) -> AttributionCounts {
        debug_assert!(self.is_reference());
        ksync::lock!(let guard = self.lock_ordered());
        // SAFETY: `guard` holds `self`'s own VMO lock.
        let size = unsafe { self.size_locked(guard.token()) };
        let cow_range = self.get_cow_range(0, size);
        self.cow_pages.get_attributed_memory_in_range_locked(
            guard.token(),
            cow_range.expect("0..size_locked must fit in cow_range"),
        )
    }

    fn get_attributed_memory(&self) -> AttributionCounts {
        self.get_attributed_memory_in_range(0, u64::MAX)
    }
}

impl HasRefCount for VmObjectPaged {
    #[inline]
    fn ref_count(&self) -> &fbl::RefCounted {
        self.vmo().ref_count()
    }
}

impl HasRefCountUpgradeable for VmObjectPaged {}

impl VmObjectPaged {
    /// Destroys and frees a `VmObjectPaged` once popped from
    /// [`DeferredDeleteScope`](crate::kernel::deferred_deleter::DeferredDeleteScope).
    ///
    /// Removes it from the global VMO list, from the paged backlink and reference list of its
    /// `VmCowPages`, and from its parent's child list, and re-homes its children, before it drops
    /// it and frees its storage.
    ///
    /// # Safety
    ///
    /// The caller must ensure:
    ///
    /// - `ptr` points to a live, initialized `VmObjectPaged` in storage that
    ///   `allocate_exposed::<VmObjectPaged>()` returned, whose final strong reference count has
    ///   reached zero and whose embedded `delete_node` is unqueued.
    /// - Any concurrent accesses prior to unlinking (such as `ALL_VMOS` enumeration, `VmCowPages`
    ///   backlink queries, or sibling `ChildListLock` updates) use only shared references and
    ///   synchronized interior-mutable fields without mutating immutable fields (`vmo.options`,
    ///   `vmo.canary`, `cow_pages`, `cow_range`, or padding) or calling `AddRef`.
    /// - The calling CPU's current `Thread` pointer is initialized (after `construct_first_thread`
    ///   / `create_idle_thread`) in blockable thread context (`!blocking_disallowed()`), with
    ///   interrupts enabled (once the scheduler is active on the calling CPU), no spinlocks,
    ///   `ChainLockTransaction`, or locks conflicting with `VmObjectPaged` teardown held, and no
    ///   aliasing Rust references to any installed `DeferredDeleteScope` on the calling thread
    ///   (because teardown drops parent `RefPtr`s and transitively enqueues deferred deletions).
    /// - Ownership is consumed: `ptr` must not be used after this call.
    // Kept out of line so that the teardown does not grow the stack frame of the drain loop of
    // `DeferredDeleter`, which stays live across every destructor that the loop runs.
    #[inline(never)]
    pub(super) unsafe fn destroy_deferred(ptr: NonNull<Self>) {
        // Re-derive full enclosing allocation provenance from the address exposed by
        // `allocate_exposed`, so `ptr.as_ref()` is valid across the whole `VmObjectPaged` even
        // when `ptr` was carried through a narrowed `&VmObject` provenance.
        let ptr = NonNull::<Self>::with_exposed_provenance(ptr.addr());
        {
            // SAFETY: Per `# Safety`, `ptr` points to a live, initialized `VmObjectPaged` whose
            // final strong reference was released, and carries full enclosing allocation
            // provenance from `allocate_exposed`. Other CPUs walking `ALL_VMOS`, following a
            // paged backlink or reference list, or updating a child list may hold shared
            // references to it or access its synchronized interior-mutable fields until
            // `destroy` unlinks it, which this shared reference does not conflict with.
            let this = unsafe { ptr.as_ref() };
            // SAFETY: This is the only call of `destroy` on the object. Per `# Safety`, its
            // reference count is zero, nothing calls `AddRef` on it, and no locks conflicting
            // with its teardown are held. Only `free_exposed` below, which drops its fields,
            // reads it afterwards.
            unsafe { this.destroy() };
        }

        // SAFETY: `ptr` points to an initialized `VmObjectPaged` in storage returned by
        // `allocate_exposed`, has no references left, has been removed by `destroy` from every
        // list that another CPU could reach it through, and is not used afterwards.
        unsafe { free_exposed(ptr) }
    }
}

// SAFETY: `VmObjectPaged` is allocated via `allocate_exposed` and freed via `free_exposed` so
// `VmObject::destroy_deferred` / `VmObjectPaged::destroy_deferred` can soundly destroy and free
// the object through any pointer regardless of provenance. Every `VmObjectPaged` is constructed
// in place by `UninitVmObjectPaged::init` in storage that `allocate_uninit` returned.
// `HasRefCount::ref_count` is the single `RefCountedUpgradeable` counter of the private `VmObject`
// base at offset 0, shared with every `RefPtr<VmObject>` to it, so all `RefPtr`s to the object
// agree on which release is the last and `recycle` runs exactly once per object. Forwarding to
// `VmObject::recycle` enqueues the object on `DeferredDeleter`, which later invokes
// `VmObjectPaged::destroy_deferred`.
unsafe impl Recyclable for VmObjectPaged {
    /// Enqueues a `VmObjectPaged` whose final reference has been released onto the current
    /// thread's `DeferredDeleteScope`.
    ///
    /// # Safety
    ///
    /// See [`Recyclable::recycle`].
    ///
    /// # Panics
    ///
    /// Same execution-context and panic conditions as [`<VmObject as Recyclable>::recycle`]:
    /// panics in all builds if `blocking_disallowed()`, and when no `DeferredDeleteScope` is
    /// installed on the calling thread requires interrupts enabled (once the scheduler is active)
    /// and no spinlocks, `ChainLockTransaction`, or conflicting locks held.
    #[inline]
    unsafe fn recycle(ptr: NonNull<Self>) {
        // SAFETY: `vmo` is at offset 0 of `VmObjectPaged` (asserted above) and shares its single
        // reference count with `RefPtr<VmObject>`, so `Recyclable::recycle`'s contract on `ptr`
        // discharges `<VmObject as Recyclable>::recycle`.
        unsafe { VmObject::recycle(ptr.cast::<VmObject>()) };
    }
}

/// Writes `vmo`'s attributed memory counts for `[offset_bytes, offset_bytes + len_bytes)` into
/// `*out` (`VmObjectPaged::get_attributed_memory_in_range`).
///
/// `vmo` may have a zero refcount (C++ callers iterate the global VMO list under its lock), so this
/// never calls `RefPtr::from_ref` or `RefPtr::add_ref`. `*out` is only written, never read.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/object/diagnostics.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_vm_object_paged_get_attributed_memory_in_range(
    vmo: &VmObjectPaged,
    offset_bytes: u64,
    len_bytes: u64,
    out: &mut MaybeUninit<AttributionCounts>,
) {
    out.write(vmo.get_attributed_memory_in_range(offset_bytes, len_bytes));
}

/// Writes the attributed memory counts in `vmo`'s reference owner for `[offset, offset + len)` into
/// `*out` (`VmObjectPaged::get_attributed_memory_range_in_reference_owner`).
///
/// `vmo` may have a zero refcount (C++ callers iterate the global VMO list under its lock), so this
/// never calls `RefPtr::from_ref` or `RefPtr::add_ref`. `*out` is only written, never read.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/object/diagnostics.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_vm_object_paged_get_attributed_memory_range_in_reference_owner(
    vmo: &VmObjectPaged,
    offset: u64,
    len: u64,
    out: &mut MaybeUninit<AttributionCounts>,
) {
    out.write(vmo.get_attributed_memory_range_in_reference_owner(offset, len));
}

// `rust_vm_object_paged_child_type` returns `ChildType` (bindgen `VmObject_ChildType`, backed by
// C++ `enum ChildType : uint8_t`) directly across FFI.
zr::static_assert!(core::mem::size_of::<ChildType>() == core::mem::size_of::<u8>());

// TODO(https://github.com/rust-lang/rust/issues/163911): The three predicate exports below return
// `u8` rather than `bool`: rustc currently omits `zeroext` on `extern "C"` bool returns on x86-64,
// so a bit-0 flag test can reach C++ with bits 1..7 of %al set and read as true. Return `bool` once
// that is fixed.

/// Returns `1` if `vmo` is a reference child, `0` otherwise (`VmObjectPaged::is_reference`).
///
/// Returns `u8` rather than `bool`; see the TODO above.
/// `vmo` may have a zero refcount, so this never calls `RefPtr::from_ref` or `RefPtr::add_ref`.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/object/diagnostics.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_vm_object_paged_is_reference(vmo: &VmObjectPaged) -> u8 {
    u8::from(vmo.is_reference())
}

/// Returns `vmo`'s parent user ID, or `0` if it has no parent (`VmObjectPaged::parent_user_id`).
/// Takes `VmObject::ChildListLock`.
///
/// `vmo` may have a zero refcount, so this never calls `RefPtr::from_ref` or `RefPtr::add_ref`.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/object/diagnostics.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_vm_object_paged_parent_user_id(vmo: &VmObjectPaged) -> u64 {
    vmo.parent_user_id()
}

/// Returns `1` if no children can access `vmo`'s pages, `0` otherwise
/// (`VmObjectPaged::children_cannot_access_pages`). Takes `vmo`'s lock.
///
/// Returns `u8` rather than `bool`; see the TODO above `rust_vm_object_paged_is_reference`.
/// `vmo` may have a zero refcount, so this never calls `RefPtr::from_ref` or `RefPtr::add_ref`.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/object/diagnostics.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_vm_object_paged_children_cannot_access_pages(vmo: &VmObjectPaged) -> u8 {
    u8::from(vmo.children_cannot_access_pages())
}

/// Returns `vmo`'s `ChildType` (`VmObjectPaged::child_type`). Takes `VmObject::ChildListLock`
/// unless `vmo` is a slice or a reference.
///
/// `vmo` may have a zero refcount, so this never calls `RefPtr::from_ref` or `RefPtr::add_ref`.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/object/diagnostics.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_vm_object_paged_child_type(vmo: &VmObjectPaged) -> ChildType {
    vmo.child_type()
}

/// Returns `1` if `vmo` is backed by a user pager, `0` otherwise
/// (`VmObjectPaged::is_user_pager_backed`).
///
/// Returns `u8` rather than `bool`; see the TODO above `rust_vm_object_paged_is_reference`.
/// `vmo` may have a zero refcount, so this never calls `RefPtr::from_ref` or `RefPtr::add_ref`.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/object/diagnostics.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_vm_object_paged_is_user_pager_backed(vmo: &VmObjectPaged) -> u8 {
    u8::from(vmo.is_user_pager_backed())
}

/// Returns `vmo`'s size in bytes (`VmObjectPaged::size`). Takes `vmo`'s lock.
///
/// `vmo` may have a zero refcount, so this never calls `RefPtr::from_ref` or `RefPtr::add_ref`.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/object/diagnostics.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_vm_object_paged_size(vmo: &VmObjectPaged) -> u64 {
    vmo.size()
}

/// Returns an owned raw pointer to `vmo`'s backing `VmCowPages`, transferring one `RefPtr`
/// reference to the caller. The pointer is never null today: `debug_get_cow_pages` always returns
/// `Some`, and null stands for `None`.
///
/// Ownership contract: the caller must eventually pass a non-null returned pointer to
/// `rust_vm_cow_pages_debug_dump_tree_from` (which consumes and releases the reference). Does not
/// acquire `vmo`'s lock or `cow_pages`'s lock, and does not touch `vmo`'s refcount, so it may be
/// called while iterating the global VMO list under its lock: `VmObjectPaged::destroy` removes
/// the VMO from that list before its fields are dropped, so a VMO found in the list still owns
/// its `cow_pages`, even with a zero refcount.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/object/diagnostics.cc`.
#[unsafe(no_mangle)]
#[expect(unused_attributes, reason = "emit LLVM inlinehint for cross-language ThinLTO")]
#[inline]
extern "C" fn rust_vm_object_paged_debug_get_cow_pages(vmo: &VmObjectPaged) -> *const VmCowPages {
    vmo.debug_get_cow_pages().map_or(core::ptr::null(), RefPtr::into_raw)
}

/// Creates an anonymous VMO of `size` bytes for `vm_object_deferred_delete_tests.cc`.
///
/// Returns a pointer that owns one reference, for the caller to adopt with
/// `fbl::ImportFromRawPtr`, or null on failure.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object_deferred_delete_tests.cc`.
#[cfg(ktest)]
#[unsafe(no_mangle)]
extern "C" fn rust_vm_object_paged_test_create(size: u64) -> *mut VmObjectPaged {
    VmObjectPaged::create(0, 0, size).map_or(core::ptr::null_mut(), VmObjectPaged::into_raw)
}

/// Creates a full snapshot clone of the first `size` bytes of `parent` for
/// `vm_object_deferred_delete_tests.cc`.
///
/// Returns a pointer that owns one reference, for the caller to adopt with
/// `fbl::ImportFromRawPtr`, or null on failure.
// SAFETY: Symbol name is globally unique and matches the `extern "C"` declaration in
// `zircon/kernel/vm/vm_object_deferred_delete_tests.cc`.
#[cfg(ktest)]
#[unsafe(no_mangle)]
extern "C" fn rust_vm_object_paged_test_create_clone(
    parent: &VmObjectPaged,
    size: u64,
) -> *mut vm_object_bindings::VmObject {
    parent
        .create_clone(Resizability::NonResizable, SnapshotType::Full, 0, size, false)
        .map_or(core::ptr::null_mut(), VmObject::into_raw)
}

/// Kernel unit tests for native `VmObjectPaged` fields and accessors.
#[cfg(ktest)]
#[unittest::suite(name = "vm_object_paged_tests")]
mod tests {
    use super::{
        AttributionCounts, ChildType, PageSource, Resizability, SnapshotType, StreamSizeManager,
        VmCowRange, VmObject, VmObjectInterface, VmObjectInterfaceExt, VmObjectPaged,
        rust_vm_object_paged_get_attributed_memory_in_range,
        rust_vm_object_paged_get_attributed_memory_range_in_reference_owner,
    };
    use crate::vm::arch_vm_aspace::ARCH_MMU_FLAG_UNCACHED_DEVICE;
    use crate::vm::pmm::ALLOC_FLAG_ANY;
    use crate::vm::scanner::AutoVmScannerDisable;
    use core::mem::{DropGuard, MaybeUninit};
    use fbl::{HasRefCount, NameArray, RefPtr};
    use page::SIZE as PAGE_SIZE_USIZE;
    use unittest::{
        expect_eq, expect_err, expect_false, expect_ok, expect_true, unwrap_ok, unwrap_some,
    };

    const PAGE_SIZE: u64 = PAGE_SIZE_USIZE as u64;

    /// Tests native `VmObjectPaged` fields and accessors.
    #[test]
    fn vm_object_paged_native_fields_test() {
        let _scanner_disable = AutoVmScannerDisable::new();

        // Plain paged VMO: verify `cow_pages`, `cow_range`, `size_locked`, `get_cow_range`,
        // `reference_list`, `parent`, `child_type`, `parent_user_id`, and `lock_is_held`.
        let parent = unwrap_ok!(VmObjectPaged::create(ALLOC_FLAG_ANY, 0, 4 * PAGE_SIZE));
        parent.vmo().set_user_id(0x1111_2222);
        expect_false!(parent.is_slice());
        expect_false!(parent.is_reference());
        expect_eq!(parent.child_type(), ChildType::kNotChild);
        expect_eq!(parent.parent_user_id(), 0);
        expect_true!(parent.children_cannot_access_pages());
        expect_true!(parent.cow_range == VmCowRange::new(0, u64::MAX));
        expect_true!(
            parent.get_cow_range(PAGE_SIZE, 2 * PAGE_SIZE)
                == Some(VmCowRange::new(PAGE_SIZE, 2 * PAGE_SIZE))
        );
        expect_true!(parent.get_cow_range(u64::MAX, 1).is_none());
        expect_false!(parent.lock_is_held());
        {
            ksync::lock!(let guard = parent.lock());
            expect_true!(parent.lock_is_held());
            // SAFETY: `guard` holds `parent`'s own VMO lock.
            expect_eq!(unsafe { parent.size_locked(guard.token()) }, 4 * PAGE_SIZE);
            // SAFETY: `guard` holds `parent`'s own VMO lock.
            expect_true!(unsafe { parent.user_stream_size_locked(guard.token()) }.is_none());
            // SAFETY: `guard` holds `parent`'s own VMO lock.
            expect_true!(unsafe { parent.saturating_stream_size_locked(guard.token()) }.is_none());
            // SAFETY: `guard` holds `parent`'s own VMO lock.
            expect_true!(unsafe { parent.reference_list.get(guard.token()) }.is_empty());
            expect_false!(parent.reference_list_node_state.in_container());
        }
        expect_false!(parent.lock_is_held());
        let parent_cow = unwrap_some!(parent.debug_get_cow_pages());
        expect_true!(core::ptr::eq(&*parent_cow, parent.cow_pages()));

        // CoW clone: verify `parent` pointer, `child_type`, `parent_user_id`,
        // `children_cannot_access_pages`, and re-homing when the parent is dropped.
        let clone_base = unwrap_ok!(parent.create_clone(
            Resizability::NonResizable,
            SnapshotType::Full,
            0,
            2 * PAGE_SIZE,
            false,
        ));
        let clone = unwrap_some!(VmObject::downcast_paged(clone_base));
        clone.vmo().set_user_id(0x3333_4444);
        expect_false!(clone.is_slice());
        expect_false!(clone.is_reference());
        expect_eq!(clone.child_type(), ChildType::kCowClone);
        expect_eq!(clone.parent_user_id(), 0x1111_2222);
        // `SnapshotType::Full` inserts a hidden parent above `parent` and `clone`, so `parent`
        // remains a leaf in the `VmCowPages` tree and `clone` cannot access `parent`'s own pages.
        expect_true!(parent.children_cannot_access_pages());
        {
            ksync::lock!(let guard = clone.vmo.child_list_lock().lock());
            // SAFETY: `guard` holds the singleton `VmObject::ChildListLock`.
            let p = unwrap_some!(*unsafe { clone.parent.get(guard.token()) });
            expect_true!(core::ptr::eq(p.as_ptr(), &*parent));
        }

        // Child slice: verify `is_slice`, `is_reference`, `child_type`, `cow_range`,
        // `get_cow_range`, `size_locked`, `reference_list`, `reference_list_node_state`, and
        // `children_cannot_access_pages`.
        let slice_base = unwrap_ok!(parent.create_child_slice(PAGE_SIZE, 2 * PAGE_SIZE, false));
        let slice = unwrap_some!(VmObject::downcast_paged(slice_base));
        slice.vmo().set_user_id(0x5555_6666);
        expect_true!(slice.is_slice());
        expect_true!(slice.is_reference());
        expect_eq!(slice.child_type(), ChildType::kSlice);
        expect_eq!(slice.parent_user_id(), 0x1111_2222);
        expect_false!(parent.children_cannot_access_pages());
        expect_true!(slice.cow_range == VmCowRange::new(PAGE_SIZE, 2 * PAGE_SIZE));
        expect_true!(
            slice.get_cow_range(PAGE_SIZE, PAGE_SIZE)
                == Some(VmCowRange::new(2 * PAGE_SIZE, PAGE_SIZE))
        );
        expect_true!(slice.get_cow_range(PAGE_SIZE, 2 * PAGE_SIZE).is_none());
        let slice_cow = unwrap_some!(slice.debug_get_cow_pages());
        expect_true!(core::ptr::eq(&*slice_cow, &*parent_cow));
        {
            ksync::lock!(let guard = slice.lock());
            // SAFETY: `guard` holds `slice`'s own VMO lock.
            expect_eq!(unsafe { slice.size_locked(guard.token()) }, 2 * PAGE_SIZE);
            expect_true!(slice.reference_list_node_state.in_container());
            // SAFETY: `guard` holds the shared `VmCowPages` lock guarding `parent.reference_list`.
            let ref_list = unsafe { parent.reference_list.get(guard.token()) };
            expect_false!(ref_list.is_empty());
            let mut count = 0usize;
            for entry in ref_list.iter() {
                expect_true!(core::ptr::eq(entry, &*slice));
                expect_eq!(entry.vmo().user_id(), 0x5555_6666);
                count += 1;
            }
            expect_eq!(count, 1);
        }

        // Plain reference child: verify `child_type` reports `kReference` (not `kSlice`) and that
        // both slice and reference appear in `parent.reference_list`.
        let (ref_base, first_child) =
            unwrap_ok!(parent.create_child_reference(Resizability::NonResizable, 0, 0, false));
        expect_false!(first_child);
        let reference = unwrap_some!(VmObject::downcast_paged(ref_base));
        reference.vmo().set_user_id(0x7777_8888);
        expect_false!(reference.is_slice());
        expect_true!(reference.is_reference());
        expect_eq!(reference.child_type(), ChildType::kReference);
        expect_eq!(reference.parent_user_id(), 0x1111_2222);
        {
            ksync::lock!(let guard = parent.lock());
            expect_true!(reference.reference_list_node_state.in_container());
            // SAFETY: `guard` holds `parent`'s own VMO lock guarding `parent.reference_list`.
            let ref_list = unsafe { parent.reference_list.get(guard.token()) };
            expect_eq!(ref_list.iter().count(), 2);
        }

        // Dropping `slice` and `reference` empties `parent.reference_list` and restores
        // `parent.children_cannot_access_pages()`.
        drop(reference);
        drop(slice);
        {
            ksync::lock!(let guard = parent.lock());
            // SAFETY: `guard` holds `parent`'s own VMO lock guarding `parent.reference_list`.
            expect_true!(unsafe { parent.reference_list.get(guard.token()) }.is_empty());
        }
        expect_true!(parent.children_cannot_access_pages());

        // Pager-backed VMO with a unidirectional `SnapshotType::OnWrite` clone: keeps
        // `reference_list` empty while making `cow_pages.has_no_children_locked()` return false.
        {
            let pager_vmo = unwrap_ok!(
                crate::vm_unittests::test_helper::make_uncommitted_pager_vmo(2, false, false)
            );
            expect_true!(pager_vmo.children_cannot_access_pages());
            let unidirectional = unwrap_ok!(pager_vmo.create_clone(
                Resizability::NonResizable,
                SnapshotType::OnWrite,
                0,
                2 * PAGE_SIZE,
                false,
            ));
            {
                ksync::lock!(let guard = pager_vmo.lock());
                // SAFETY: `guard` holds `pager_vmo`'s own VMO lock.
                expect_true!(unsafe { pager_vmo.reference_list.get(guard.token()) }.is_empty());
            }
            expect_false!(pager_vmo.children_cannot_access_pages());
            drop(unidirectional);
            expect_true!(pager_vmo.children_cannot_access_pages());
        }

        // Verify parent teardown updates `clone.parent` to `None` (`kNotChild`, `parent_user_id ==
        // 0`), and verify `StreamSizeManager` refcount round-trip across `set_user_stream_size` and
        // the drop of the `VmObjectPaged`.
        expect_true!(parent.user_stream_size().is_none());
        expect_true!(parent.saturating_stream_size().is_none());
        let ssm = unwrap_ok!(StreamSizeManager::create(PAGE_SIZE + 123));
        expect_eq!(ssm.ref_count().ref_count_debug(), 1);
        parent.set_user_stream_size(Some(ssm.clone()));
        expect_eq!(ssm.ref_count().ref_count_debug(), 2);
        expect_eq!(unwrap_some!(parent.user_stream_size()), PAGE_SIZE + 123);
        expect_eq!(unwrap_some!(parent.saturating_stream_size()), 2 * PAGE_SIZE);
        {
            ksync::lock!(let guard = parent.lock());
            // SAFETY: `guard` holds `parent`'s own VMO lock.
            expect_eq!(
                unwrap_some!(unsafe { parent.user_stream_size_locked(guard.token()) }),
                PAGE_SIZE + 123
            );
            // SAFETY: `guard` holds `parent`'s own VMO lock.
            expect_eq!(
                unwrap_some!(unsafe { parent.saturating_stream_size_locked(guard.token()) }),
                2 * PAGE_SIZE
            );
        }
        // Verify `saturating_stream_size_locked` clamps `user_stream_size > vmo_size` to
        // `vmo_size` (`4 * PAGE_SIZE`).
        let large_ssm = unwrap_ok!(StreamSizeManager::create(5 * PAGE_SIZE + 1));
        parent.set_user_stream_size(Some(large_ssm));
        expect_eq!(ssm.ref_count().ref_count_debug(), 1);
        {
            ksync::lock!(let guard = parent.lock());
            // SAFETY: `guard` holds `parent`'s own VMO lock.
            expect_eq!(
                unwrap_some!(unsafe { parent.user_stream_size_locked(guard.token()) }),
                5 * PAGE_SIZE + 1
            );
            // SAFETY: `guard` holds `parent`'s own VMO lock.
            expect_eq!(
                unwrap_some!(unsafe { parent.saturating_stream_size_locked(guard.token()) }),
                4 * PAGE_SIZE
            );
        }
        // Replacing with `None` drops the reference, then setting `ssm` again lets the drop of
        // `parent` release it.
        parent.set_user_stream_size(None);
        parent.set_user_stream_size(Some(ssm.clone()));
        expect_eq!(ssm.ref_count().ref_count_debug(), 2);

        // Exercise recycling `VmObjectPaged` via a `RefPtr::from_ref`-derived pointer.
        let parent_from_ref = RefPtr::from_ref(&*parent);
        expect_eq!(parent.ref_count().ref_count_debug(), 2);
        drop(parent);
        expect_eq!(parent_from_ref.ref_count().ref_count_debug(), 1);
        drop(parent_from_ref);

        // Dropping `parent` released `ssm` and cleared `clone.parent`.
        expect_eq!(ssm.ref_count().ref_count_debug(), 1);
        expect_eq!(clone.child_type(), ChildType::kNotChild);
        expect_eq!(clone.parent_user_id(), 0);
        expect_true!(clone.children_cannot_access_pages());
        drop(clone);
        drop(slice_cow);
        drop(parent_cow);
    }

    /// Tests ported `VmObjectPaged` helpers and FFI trampolines.
    #[test]
    fn vm_object_paged_ported_methods_test() {
        let _scanner_disable = AutoVmScannerDisable::new();

        // Verify empty-slice `read` / `write` succeed on cached VMOs (passing a valid kernel stack
        // pointer to `read_raw` / `write_raw`), plus normal round-trip write/read/zero.
        let rw_vmo = unwrap_ok!(VmObjectPaged::create(ALLOC_FLAG_ANY, 0, 3 * PAGE_SIZE));
        expect_ok!(rw_vmo.write(0, &[]));
        let mut empty_buf: [MaybeUninit<u8>; 0] = [];
        expect_eq!(unwrap_ok!(rw_vmo.read(0, &mut empty_buf)).len(), 0);
        let payload = [0xabu8; 16];
        expect_ok!(rw_vmo.write(PAGE_SIZE + 8, &payload));
        let mut out_buf = [MaybeUninit::<u8>::uninit(); 16];
        expect_true!(unwrap_ok!(rw_vmo.read(PAGE_SIZE + 8, &mut out_buf)) == payload.as_slice());

        // Verify attribution queries and their FFI trampolines on owner vs reference child.
        let mut counts = MaybeUninit::<AttributionCounts>::uninit();
        rust_vm_object_paged_get_attributed_memory_in_range(&rw_vmo, 0, 3 * PAGE_SIZE, &mut counts);
        // SAFETY: The trampoline unconditionally initializes `counts`.
        expect_eq!(unsafe { counts.assume_init() }.uncompressed_bytes, PAGE_SIZE as usize);
        expect_eq!(rw_vmo.get_attributed_memory_in_range(u64::MAX, 1).uncompressed_bytes, 0);

        let (ref_base, _) =
            unwrap_ok!(rw_vmo.create_child_reference(Resizability::NonResizable, 0, 0, false));
        let reference = unwrap_some!(VmObject::downcast_paged(ref_base));
        let mut counts = MaybeUninit::<AttributionCounts>::uninit();
        rust_vm_object_paged_get_attributed_memory_in_range(
            &reference,
            0,
            3 * PAGE_SIZE,
            &mut counts,
        );
        // SAFETY: The trampoline unconditionally initializes `counts`.
        expect_eq!(unsafe { counts.assume_init() }.uncompressed_bytes, 0);

        expect_eq!(
            reference.get_attributed_memory_in_reference_owner().uncompressed_bytes,
            PAGE_SIZE as usize
        );

        let mut counts = MaybeUninit::<AttributionCounts>::uninit();
        rust_vm_object_paged_get_attributed_memory_range_in_reference_owner(
            &reference,
            PAGE_SIZE,
            PAGE_SIZE,
            &mut counts,
        );
        // SAFETY: The trampoline unconditionally initializes `counts`.
        expect_eq!(unsafe { counts.assume_init() }.uncompressed_bytes, PAGE_SIZE as usize);
        let mut counts = MaybeUninit::<AttributionCounts>::uninit();
        rust_vm_object_paged_get_attributed_memory_range_in_reference_owner(
            &reference,
            0,
            PAGE_SIZE,
            &mut counts,
        );
        // SAFETY: The trampoline unconditionally initializes `counts`.
        expect_eq!(unsafe { counts.assume_init() }.uncompressed_bytes, 0);

        // Verify sub-page `zero_range` zeroes the previously written bytes.
        expect_ok!(rw_vmo.zero_range(PAGE_SIZE + 8, 16));
        expect_true!(unwrap_ok!(rw_vmo.read(PAGE_SIZE + 8, &mut out_buf)) == [0u8; 16].as_slice());

        // Exercise unaligned prefix/body/suffix combinations in `racy_copy_to_page`,
        // `racy_copy_from_page`, and `racy_zero`, including writing directly from a `.rodata`
        // static slice and verifying surrounding sentinel bytes remain untouched.
        static RODATA_PATTERN: [u8; 32] = [
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
            0x0f, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c,
            0x1d, 0x1e, 0x1f, 0x20,
        ];
        let sentinel = [0x5au8; 64];
        for &(vmo_off, src_off, copy_len) in
            &[(1u64, 0usize, 1usize), (3, 1, 5), (7, 2, 17), (8, 3, 23), (5, 0, 29), (9, 1, 8)]
        {
            expect_ok!(rw_vmo.write(0, &sentinel));
            let expected_slice = &RODATA_PATTERN[src_off..src_off + copy_len];
            expect_ok!(rw_vmo.write(vmo_off, expected_slice));

            let mut full_buf = [MaybeUninit::<u8>::uninit(); 64];
            let full = unwrap_ok!(rw_vmo.read(0, &mut full_buf));
            for (i, &b) in full.iter().enumerate() {
                let off = i as u64;
                let exp = if off >= vmo_off && off < vmo_off + (copy_len as u64) {
                    expected_slice[(off - vmo_off) as usize]
                } else {
                    0x5au8
                };
                expect_eq!(b, exp);
            }

            // Read back directly into an unaligned subslice of `MaybeUninit<u8>`.
            let mut sub_buf = [MaybeUninit::<u8>::uninit(); 40];
            let read_back = unwrap_ok!(rw_vmo.read(vmo_off, &mut sub_buf[3..3 + copy_len]));
            expect_true!(read_back == expected_slice);

            // Zero only `[vmo_off, vmo_off + copy_len)` and verify sentinels are preserved.
            expect_ok!(rw_vmo.zero_range(vmo_off, copy_len as u64));
            let full_after_zero = unwrap_ok!(rw_vmo.read(0, &mut full_buf));
            for (i, &b) in full_after_zero.iter().enumerate() {
                let off = i as u64;
                let exp =
                    if off >= vmo_off && off < vmo_off + (copy_len as u64) { 0u8 } else { 0x5au8 };
                expect_eq!(b, exp);
            }
        }

        // Exercise `unpin_always_pinned_on_destroy` on both paths: a non-empty
        // `ALWAYS_PINNED` VMO (which unpins its pages on drop) and a zero-sized `ALWAYS_PINNED`
        // creation whose `commit_range_pinned(0, 0, true)` fails and tears down the newly created
        // VMO via the zero-pinned-pages path.
        let always_pinned = unwrap_ok!(VmObjectPaged::create(
            ALLOC_FLAG_ANY,
            VmObjectPaged::ALWAYS_PINNED,
            2 * PAGE_SIZE
        ));
        expect_true!(always_pinned.debug_is_range_pinned(0, 2 * PAGE_SIZE));
        drop(always_pinned);

        expect_true!(matches!(
            VmObjectPaged::create(ALLOC_FLAG_ANY, VmObjectPaged::ALWAYS_PINNED, 0),
            Err(Status::INVALID_ARGS)
        ));
    }

    /// Tests validation error paths in `create`, `create_contiguous`, and `create_external`.
    #[test]
    fn create_validation_errors_test() {
        // `create` rejects invalid option combinations and out-of-range/unaligned sizes.
        expect_err!(
            VmObjectPaged::create(
                ALLOC_FLAG_ANY,
                VmObjectPaged::RESIZABLE | VmObjectPaged::ALWAYS_PINNED,
                PAGE_SIZE,
            ),
            Status::INVALID_ARGS
        );
        expect_err!(
            VmObjectPaged::create(ALLOC_FLAG_ANY, VmObjectPaged::CONTIGUOUS, PAGE_SIZE),
            Status::INVALID_ARGS
        );
        expect_err!(
            VmObjectPaged::create(
                ALLOC_FLAG_ANY,
                VmObjectPaged::CAN_BLOCK_ON_PAGE_REQUESTS,
                PAGE_SIZE,
            ),
            Status::INVALID_ARGS
        );
        expect_err!(VmObjectPaged::create(ALLOC_FLAG_ANY, 0, PAGE_SIZE + 1), Status::INVALID_ARGS);
        expect_err!(
            VmObjectPaged::create(ALLOC_FLAG_ANY, 0, VmObject::MAX_SIZE + PAGE_SIZE),
            Status::OUT_OF_RANGE
        );

        // `create` with `ALWAYS_PINNED | ALLOC_FLAG_CAN_WAIT` commits pinned pages and records
        // `CAN_BLOCK_ON_PAGE_REQUESTS`.
        let pinned = unwrap_ok!(VmObjectPaged::create(
            ALLOC_FLAG_ANY | pmm::ALLOC_FLAG_CAN_WAIT,
            VmObjectPaged::ALWAYS_PINNED,
            PAGE_SIZE,
        ));
        expect_true!(pinned.can_block_on_page_requests());
        expect_eq!(pinned.get_attributed_memory().uncompressed_bytes, PAGE_SIZE as usize);

        // `create_contiguous` validates alignment/size and handles empty creation.
        expect_err!(
            VmObjectPaged::create_contiguous(ALLOC_FLAG_ANY, PAGE_SIZE + 1, 0),
            Status::INVALID_ARGS
        );
        expect_err!(
            VmObjectPaged::create_contiguous(ALLOC_FLAG_ANY, VmObject::MAX_SIZE + PAGE_SIZE, 0),
            Status::OUT_OF_RANGE
        );
        let empty_contig = unwrap_ok!(VmObjectPaged::create_contiguous(ALLOC_FLAG_ANY, 0, 0));
        expect_true!(empty_contig.is_contiguous());
        expect_eq!(empty_contig.size(), 0);

        // `create_from_wired_pages_raw` with `size == 0` succeeds without touching `data`.
        let empty_wired = unwrap_ok!({
            // SAFETY: For `size == 0`, `data` is ignored and never dereferenced or unmapped.
            unsafe { VmObjectPaged::create_from_wired_pages_raw(NonNull::dangling(), 0, false) }
        });
        expect_eq!(empty_wired.size(), 0);

        // `create_external` rejects disallowed flags and invalid sizes.
        let provider =
            unwrap_ok!(crate::vm_unittests::test_helper::StubPageProvider::new(false, false));
        // A `PageSource` must be closed before it is dropped.
        let ps = DropGuard::new(unwrap_ok!(PageSource::create(provider)), |ps| ps.close());
        for bad_opt in [
            VmObjectPaged::DISCARDABLE,
            VmObjectPaged::CAN_BLOCK_ON_PAGE_REQUESTS,
            VmObjectPaged::ALWAYS_PINNED,
        ] {
            expect_err!(
                VmObjectPaged::create_external(ps.clone(), bad_opt, PAGE_SIZE),
                Status::INVALID_ARGS
            );
        }
        expect_err!(
            VmObjectPaged::create_external(ps.clone(), 0, PAGE_SIZE + 1),
            Status::INVALID_ARGS
        );
        expect_err!(
            VmObjectPaged::create_external(ps.clone(), 0, VmObject::MAX_SIZE + PAGE_SIZE),
            Status::OUT_OF_RANGE
        );
    }

    /// Tests `create_clone` validation, parent/name/child linkage, and `dump` output paths.
    #[test]
    fn create_clone_and_dump_test() {
        let _disable_scanner = AutoVmScannerDisable::new();

        // Contiguous VMOs commit contiguous memory and cannot be CoW-cloned.
        let contig = unwrap_ok!(VmObjectPaged::create_contiguous(ALLOC_FLAG_ANY, PAGE_SIZE, 0));
        expect_true!(contig.is_contiguous());
        expect_eq!(contig.get_attributed_memory().uncompressed_bytes, PAGE_SIZE as usize);
        expect_err!(
            contig.create_clone(
                Resizability::NonResizable,
                SnapshotType::Full,
                0,
                PAGE_SIZE,
                false,
            ),
            Status::INVALID_ARGS
        );

        // Discardable VMOs reject CoW clones with `NOT_SUPPORTED` without panicking.
        let discardable = unwrap_ok!(VmObjectPaged::create(
            ALLOC_FLAG_ANY,
            VmObjectPaged::DISCARDABLE,
            PAGE_SIZE
        ));
        expect_err!(
            discardable.create_clone(
                Resizability::NonResizable,
                SnapshotType::OnWrite,
                0,
                PAGE_SIZE,
                false,
            ),
            Status::NOT_SUPPORTED
        );
        drop(discardable);

        let parent = unwrap_ok!(VmObjectPaged::create(ALLOC_FLAG_ANY, 0, 2 * PAGE_SIZE));
        expect_ok!(parent.vmo().set_name(&NameArray::from_bytes(b"clone-parent")));

        // Invalid offset/size checks.
        expect_err!(
            parent.create_clone(
                Resizability::NonResizable,
                SnapshotType::Full,
                1,
                PAGE_SIZE,
                false,
            ),
            Status::INVALID_ARGS
        );
        expect_err!(
            parent.create_clone(
                Resizability::NonResizable,
                SnapshotType::Full,
                0,
                PAGE_SIZE + 1,
                false,
            ),
            Status::INVALID_ARGS
        );
        expect_err!(
            parent.create_clone(
                Resizability::NonResizable,
                SnapshotType::Full,
                0,
                VmObject::MAX_SIZE + PAGE_SIZE,
                false,
            ),
            Status::OUT_OF_RANGE
        );

        // Slice range overflow / out-of-range check.
        let slice = unwrap_ok!(parent.create_child_slice(0, PAGE_SIZE, false));
        expect_err!(
            slice.create_clone(
                Resizability::NonResizable,
                SnapshotType::Full,
                PAGE_SIZE,
                PAGE_SIZE,
                false,
            ),
            Status::OUT_OF_RANGE
        );
        drop(slice);

        // Valid clone copies name when requested and links parent/child.
        let clone_named = unwrap_ok!(parent.create_clone(
            Resizability::Resizable,
            SnapshotType::Full,
            0,
            PAGE_SIZE,
            true,
        ));
        expect_true!(clone_named.get_name().as_bytes() == b"clone-parent");
        expect_eq!(parent.vmo.num_children(), 1);
        expect_eq!(clone_named.parent_user_id(), parent.vmo().user_id());
        // Exercise `dump` on both named child and parent.
        clone_named.dump(0, false);
        clone_named.dump(1, true);
        parent.dump(0, false);

        // Clone without copying name leaves name empty, and uncached VMO rejects clone.
        let clone_unnamed = unwrap_ok!(parent.create_clone(
            Resizability::NonResizable,
            SnapshotType::Modified,
            0,
            PAGE_SIZE,
            false,
        ));
        expect_true!(clone_unnamed.get_name().as_bytes().is_empty());
        drop(clone_unnamed);
        drop(clone_named);

        let uncached = unwrap_ok!(VmObjectPaged::create(ALLOC_FLAG_ANY, 0, PAGE_SIZE));
        expect_ok!({
            // SAFETY: `uncached` has no mappings, pins, or children (and drops before mapping).
            unsafe { uncached.set_mapping_cache_policy(ARCH_MMU_FLAG_UNCACHED_DEVICE) }
        });
        expect_err!(
            uncached.create_clone(
                Resizability::NonResizable,
                SnapshotType::Full,
                0,
                PAGE_SIZE,
                false,
            ),
            Status::BAD_STATE
        );
    }
}
