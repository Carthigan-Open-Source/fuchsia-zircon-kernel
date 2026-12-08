// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#[cfg(target_arch = "x86_64")]
use core::mem::MaybeUninit;
use core::pin::Pin;

use arch_vm_aspace_bindings as bindings;
use pin_init::{PinInit, pin_data, pin_init};
use zx_status::Status;

#[cfg(target_arch = "aarch64")]
use crate::arch_rs::arm64::ArmArchVmAspace;
#[cfg(target_arch = "riscv64")]
use crate::arch_rs::riscv64::mmu::Riscv64ArchVmAspace;
#[cfg(target_arch = "x86_64")]
use crate::arch_rs::x86::mmu::X86ArchVmAspace;
use crate::kernel::types::PAddr;
#[cfg(target_arch = "x86_64")]
use crate::kernel::types::VAddr;
use crate::vm::page::{VmPage, VmPageDoublyLinkedList};

/// Function pointer to allocate a single page that the MMU routine uses to allocate
/// page tables.
pub type PageAllocFn = unsafe extern "C" fn(
    alloc_flags: u32,
    p: *mut *mut VmPage,
    pa: *mut PAddr,
) -> Result<(), Status>;

// TODO(https://fxbug.dev/529507187): Use bitflags! or equivalent once available.
pub type ArchMmuFlags = u8;

#[expect(clippy::identity_op)]
pub const ARCH_MMU_FLAG_CACHED: ArchMmuFlags = 0 << 0;
pub const ARCH_MMU_FLAG_UNCACHED: ArchMmuFlags = 1 << 0;
#[expect(clippy::identity_op)]
pub const ARCH_MMU_FLAG_UNCACHED_DEVICE: ArchMmuFlags = 2 << 0;
#[expect(clippy::identity_op)]
pub const ARCH_MMU_FLAG_WRITE_COMBINING: ArchMmuFlags = 3 << 0;
#[expect(clippy::identity_op)]
pub const ARCH_MMU_FLAG_CACHE_MASK: ArchMmuFlags = 3 << 0;
pub const ARCH_MMU_FLAG_PERM_USER: ArchMmuFlags = 1 << 2;
pub const ARCH_MMU_FLAG_PERM_READ: ArchMmuFlags = 1 << 3;
pub const ARCH_MMU_FLAG_PERM_WRITE: ArchMmuFlags = 1 << 4;
pub const ARCH_MMU_FLAG_PERM_EXECUTE: ArchMmuFlags = 1 << 5;
pub const ARCH_MMU_FLAG_PERM_RWX_MASK: ArchMmuFlags =
    ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE | ARCH_MMU_FLAG_PERM_EXECUTE;
pub const ARCH_MMU_FLAG_NS: ArchMmuFlags = 1 << 6;
pub const ARCH_MMU_FLAG_INVALID: ArchMmuFlags = 1 << 7;

zr::static_assert!(ARCH_MMU_FLAG_CACHED == bindings::ARCH_MMU_FLAG_CACHED as ArchMmuFlags);
zr::static_assert!(ARCH_MMU_FLAG_UNCACHED == bindings::ARCH_MMU_FLAG_UNCACHED as ArchMmuFlags);
zr::static_assert!(
    ARCH_MMU_FLAG_UNCACHED_DEVICE == bindings::ARCH_MMU_FLAG_UNCACHED_DEVICE as ArchMmuFlags
);
zr::static_assert!(
    ARCH_MMU_FLAG_WRITE_COMBINING == bindings::ARCH_MMU_FLAG_WRITE_COMBINING as ArchMmuFlags
);
zr::static_assert!(ARCH_MMU_FLAG_CACHE_MASK == bindings::ARCH_MMU_FLAG_CACHE_MASK as ArchMmuFlags);
zr::static_assert!(ARCH_MMU_FLAG_PERM_USER == bindings::ARCH_MMU_FLAG_PERM_USER as ArchMmuFlags);
zr::static_assert!(ARCH_MMU_FLAG_PERM_READ == bindings::ARCH_MMU_FLAG_PERM_READ as ArchMmuFlags);
zr::static_assert!(ARCH_MMU_FLAG_PERM_WRITE == bindings::ARCH_MMU_FLAG_PERM_WRITE as ArchMmuFlags);
zr::static_assert!(
    ARCH_MMU_FLAG_PERM_EXECUTE == bindings::ARCH_MMU_FLAG_PERM_EXECUTE as ArchMmuFlags
);
zr::static_assert!(
    ARCH_MMU_FLAG_PERM_RWX_MASK == bindings::ARCH_MMU_FLAG_PERM_RWX_MASK as ArchMmuFlags
);
zr::static_assert!(ARCH_MMU_FLAG_NS == bindings::ARCH_MMU_FLAG_NS as ArchMmuFlags);
zr::static_assert!(ARCH_MMU_FLAG_INVALID == bindings::ARCH_MMU_FLAG_INVALID as ArchMmuFlags);

// TODO(https://fxbug.dev/529507187): Use bitflags! or equivalent once available.
pub type ArchAspaceFlags = u8;

pub const ARCH_ASPACE_FLAG_KERNEL: ArchAspaceFlags = 1 << 0;
pub const ARCH_ASPACE_FLAG_GUEST: ArchAspaceFlags = 1 << 1;

zr::static_assert!(ARCH_ASPACE_FLAG_KERNEL == bindings::ARCH_ASPACE_FLAG_KERNEL as ArchAspaceFlags);
zr::static_assert!(ARCH_ASPACE_FLAG_GUEST == bindings::ARCH_ASPACE_FLAG_GUEST as ArchAspaceFlags);

// TODO(https://fxbug.dev/529507187): Use bitflags! or equivalent once available.
/// Options for unmapping the given virtual address range.
pub type ArchUnmapOptions = u8;

pub const ARCH_UNMAP_OPTION_NONE: ArchUnmapOptions = 0;
/// Controls whether the unmap region can be extended to be larger, or if only the exact region may
/// be unmapped. The unmap region might be extended, even if only temporarily, if large pages need
/// to be split.
pub const ARCH_UNMAP_OPTION_ENLARGE: ArchUnmapOptions = 1 << 0;
/// Requests that the accessed bit be harvested, and the page queues updated.
pub const ARCH_UNMAP_OPTION_HARVEST: ArchUnmapOptions = 1 << 1;

zr::static_assert!(ARCH_UNMAP_OPTION_NONE == bindings::ArchVmAspace_ArchUnmapOptions_None);
zr::static_assert!(ARCH_UNMAP_OPTION_ENLARGE == bindings::ArchVmAspace_ArchUnmapOptions_Enlarge);
zr::static_assert!(ARCH_UNMAP_OPTION_HARVEST == bindings::ArchVmAspace_ArchUnmapOptions_Harvest);

/// Returns true if the MMU flags specify an uncached memory type.
#[inline]
pub const fn arch_mmu_flags_uncached(mmu_flags: ArchMmuFlags) -> bool {
    (mmu_flags & (ARCH_MMU_FLAG_UNCACHED | ARCH_MMU_FLAG_UNCACHED_DEVICE)) != 0
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExistingEntryAction {
    Skip = 0,
    Error = 1,
    Upgrade = 2,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NonTerminalAction {
    /// If a non-terminal entry has no accessed information, unmap and free it. If it has accessed
    /// information, just remove the flag.
    FreeUnaccessed = 0,
    /// Retain both the non-terminal mappings and any accessed information.
    Retain = 1,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalAction {
    /// If the page is accessed update its age in the page queues, and remove the accessed flag.
    UpdateAgeAndHarvest = 0,
    /// If the page is accessed update its age in the page queues, but do not clear the flag.
    UpdateAge = 1,
}

#[cfg(target_arch = "x86_64")]
type InnerArchVmAspace = X86ArchVmAspace;
#[cfg(target_arch = "aarch64")]
type InnerArchVmAspace = ArmArchVmAspace;
#[cfg(target_arch = "riscv64")]
type InnerArchVmAspace = Riscv64ArchVmAspace;

/// Per-arch interface to encapsulate the MMU routines on an aspace.
///
/// Beyond construction/destruction lifetimes users of this object must ensure that none of the
/// main methods are called before calling `init` or after calling `destroy`. Doing so is allowed
/// to cause a panic.
/// Aside from `init` and `destroy`, the main methods are all thread-safe.
#[pin_data]
#[repr(transparent)]
pub struct ArchVmAspace {
    #[pin]
    inner: InnerArchVmAspace,
}

// SAFETY: `ArchVmAspace` (`#[repr(transparent)]` over `ArmArchVmAspace`, `Riscv64ArchVmAspace`, or
// `X86ArchVmAspace`, with no `Default` impl) holds no state tied to its creating thread: every
// backing type stores only immutable configuration/canary/allocator-callback fields, atomics,
// `SimpleGenerational` (arm64), and mutex/spinlock-guarded state (`IoBitmap`'s `Box<RleBitmap>` is
// freed via thread-safe `kalloc`, and `PinnedDrop` on all three arches only performs atomic debug
// checks or a no-op).
unsafe impl Send for ArchVmAspace {}
// SAFETY: Every safe `&self` method on `ArchVmAspace` (`disable_updates`,
// `unmap_only_enlarge_on_oom`, `query`, `pick_spot`, `accessed_since_last_check`,
// `arch_table_phys`, `arch_asid`, `arm_aspace`, `x86_aspace`, `x86_aspace_pinned`) and on the
// exposed backing types (`ArmArchVmAspace::clean_invalidate_guest_cache`,
// `X86ArchVmAspace::{io_bitmap, is_valid_vaddr, is_npt}`, `IoBitmap::set_io_bitmap`) only reads
// immutable fields, uses atomic operations, or synchronizes mutable state through the backing
// type's internal mutex/spinlock (`query` rejects unified aspaces under the lock on `aarch64` and
// `riscv64`, and via an unlocked `Ordering::Relaxed` atomic `role` load before locking on
// `x86_64`, where `role` is written once during single-threaded `init*` before publication).
// Lifecycle-mutating and hardware-switching methods are `unsafe fn` and require caller-side
// synchronization.
unsafe impl Sync for ArchVmAspace {}

// Compile-time check that `ArchVmAspace` remains `!Unpin`, `Send`, and `Sync` on every
// architecture.
const _: () = {
    trait AssertNotUnpin<const N: usize> {}
    impl<T: ?Sized> AssertNotUnpin<0> for T {}
    impl<T: ?Sized + Unpin> AssertNotUnpin<1> for T {}

    const fn check_not_unpin<T: ?Sized + AssertNotUnpin<N>, const N: usize>() {}
    const fn check_send_sync<T: ?Sized + Send + Sync>() {}
    check_not_unpin::<ArchVmAspace, _>();
    check_send_sync::<ArchVmAspace>();
};

impl ArchVmAspace {
    /// Constructs an `ArchVmAspace` in place using the default PMM page allocator.
    ///
    /// # Safety
    ///
    /// - At most one of `ARCH_ASPACE_FLAG_KERNEL` and `ARCH_ASPACE_FLAG_GUEST` may be set in
    ///   `flags`.
    /// - `(base, size, flags)` must define a valid address space configuration for the target
    ///   architecture: either a non-empty (`size > 0`), non-overflowing, non-aliased canonical
    ///   (or guest-physical for `ARCH_ASPACE_FLAG_GUEST`) range, or the `(0, 0)` sentinel with
    ///   `flags == 0` when the aspace will only be initialized via [`Self::init_unified`].
    /// - The caller must uphold the `ArchVmAspace` lifecycle invariants:
    ///   - Operational methods must not be called before an `init*` method succeeds or after
    ///     `destroy` is called.
    ///   - Whenever any `init*` method has been called (even if it failed), all mappings must be
    ///     cleaned up as required and `destroy` must be called before the `ArchVmAspace` is
    ///     dropped.
    pub unsafe fn new(base: usize, size: usize, flags: ArchAspaceFlags) -> impl PinInit<Self> {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: Caller guarantees `(base, size, flags)` defines a valid address space
        // configuration for x86_64 and upholds lifecycle invariants.
        let inner = unsafe { X86ArchVmAspace::new_init(VAddr(base), size, flags, None) };
        #[cfg(target_arch = "aarch64")]
        // SAFETY: Caller guarantees `(base, size, flags)` defines a valid address space
        // configuration for aarch64 and upholds lifecycle invariants.
        let inner = unsafe { ArmArchVmAspace::new_from_flags(base, size, flags, None) };
        #[cfg(target_arch = "riscv64")]
        // SAFETY: Caller guarantees `(base, size, flags)` defines a valid address space
        // configuration for riscv64 and upholds lifecycle invariants.
        let inner = unsafe { Riscv64ArchVmAspace::new_from_flags(base, size, flags, None) };
        pin_init!(Self { inner <- inner })
    }

    /// Constructs an `ArchVmAspace` in place with a custom page table allocator callback.
    ///
    /// # Safety
    ///
    /// In addition to the safety requirements of [`ArchVmAspace::new`]:
    ///
    /// - `page_alloc_fn` must be safe for the `ArchVmAspace` implementation to invoke whenever it
    ///   allocates page tables (including while `ArchVmAspace`'s internal lock is held, so it must
    ///   not re-enter `ArchVmAspace`, violate lock ordering, or unwind), requiring at most that
    ///   `p` and `pa` are non-null, valid, aligned, and non-overlapping for writes.
    /// - Whenever `page_alloc_fn` returns `Ok(())`, it must write a non-null, freshly allocated,
    ///   exclusively owned, non-loaned, unlinked, physmap-mapped PMM `VmPage` pointer in `ALLOC`
    ///   state to `*p` and its matching physical address (`*pa == page.paddr()`) to `*pa`,
    ///   transferring ownership of that page to the `ArchVmAspace`.
    pub unsafe fn new_with_page_alloc_fn(
        base: usize,
        size: usize,
        flags: ArchAspaceFlags,
        page_alloc_fn: PageAllocFn,
    ) -> impl PinInit<Self> {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: Caller guarantees `(base, size, flags)` defines a valid address space
        // configuration, upholds lifecycle invariants, and `page_alloc_fn` satisfies the PMM
        // page-allocation contract.
        let inner =
            unsafe { X86ArchVmAspace::new_init(VAddr(base), size, flags, Some(page_alloc_fn)) };
        #[cfg(target_arch = "aarch64")]
        // SAFETY: Caller guarantees `(base, size, flags)` defines a valid address space
        // configuration, upholds lifecycle invariants, and `page_alloc_fn` satisfies the PMM
        // page-allocation contract.
        let inner =
            unsafe { ArmArchVmAspace::new_from_flags(base, size, flags, Some(page_alloc_fn)) };
        #[cfg(target_arch = "riscv64")]
        // SAFETY: Caller guarantees `(base, size, flags)` defines a valid address space
        // configuration, upholds lifecycle invariants, and `page_alloc_fn` satisfies the PMM
        // page-allocation contract.
        let inner =
            unsafe { Riscv64ArchVmAspace::new_from_flags(base, size, flags, Some(page_alloc_fn)) };
        pin_init!(Self { inner <- inner })
    }

    /// This is used to create a regular address space with no special features. In
    /// architectures that do not support unified address spaces, it is also used to create
    /// shared and restricted address spaces. However, when unified address spaces are
    /// supported, the shared and restricted address spaces should be created with `init_shared`
    /// and `init_restricted`.
    ///
    /// # Safety
    ///
    /// - `self` must be a newly constructed, uninitialized `ArchVmAspace` with a non-empty
    ///   (`size > 0`) non-aliased range (not the unified `(0, 0)` sentinel) and no concurrent
    ///   accesses, and must remain pinned and live until after `self.destroy()` completes.
    /// - Early architecture MMU initialization must have completed (at most one
    ///   `ARCH_ASPACE_FLAG_KERNEL` instance may be initialized; on `x86_64`,
    ///   [`Self::handoff_page_tables_from_physboot`] must also have completed before initializing
    ///   an `ARCH_ASPACE_FLAG_KERNEL` address space).
    pub unsafe fn init(&self) -> Result<(), Status> {
        // SAFETY: Caller upholds the lifecycle, range, and early-MMU preconditions of `init`.
        unsafe { self.inner.init() }
    }

    /// This is used to create a shared address space, whose contents can be
    /// accessed from multiple unified address spaces. These address spaces have a statically
    /// initialized top level page.
    ///
    /// # Safety
    ///
    /// - Early architecture MMU initialization must have completed.
    /// - `self` must be a newly constructed, uninitialized user `ArchVmAspace` (`flags == 0`) with
    ///   non-empty (`size > 0`), valid shared-aspace `base`/`size` bounds and no concurrent
    ///   accesses, and must remain pinned and live until after `self.destroy()` completes.
    pub unsafe fn init_shared(&self) -> Result<(), Status> {
        // SAFETY: Caller upholds the lifecycle and synchronization preconditions of `init_shared`.
        unsafe { self.inner.init_shared() }
    }

    /// This is used to create a restricted address space, whose contents can be
    /// accessed from a single unified address space.
    ///
    /// # Safety
    ///
    /// - Early architecture MMU initialization must have completed.
    /// - `self` must be a newly constructed, uninitialized user `ArchVmAspace` (`flags == 0`) with
    ///   non-empty (`size > 0`), valid restricted-aspace `base`/`size` bounds and no concurrent
    ///   accesses, and must remain pinned and live until after `self.destroy()` completes.
    pub unsafe fn init_restricted(&self) -> Result<(), Status> {
        // SAFETY: Caller upholds the lifecycle and synchronization preconditions of
        // `init_restricted`.
        unsafe { self.inner.init_restricted() }
    }

    /// `init_unified`: This is used to create a unified address space. This type of address space
    /// owns no mappings of its own; rather, it is composed of a shared address space and a
    /// restricted address space. As a result, it expects `init_shared` to have been called
    /// on the shared address space, and expects `init_restricted` to have been called on the
    /// restricted address space.
    ///
    /// # Safety
    ///
    /// - Early architecture MMU initialization must have completed.
    /// - `self` must be a newly constructed, uninitialized user `ArchVmAspace` (`flags == 0`)
    ///   distinct from `shared` and `restricted` with no concurrent accesses, and `self` itself
    ///   must remain pinned and live until after `self.destroy()` completes.
    /// - `shared` must be initialized via `init_shared`, `restricted` must be initialized via
    ///   `init_restricted` with non-overlapping top-level entries ordered such that
    ///   `restricted_end < shared_start`, `restricted` must have no mappings and must not already
    ///   be attached to another unified address space, and both `shared` and `restricted` must
    ///   remain live and undestroyed until after `self.destroy()` completes.
    pub unsafe fn init_unified(
        &self,
        shared: &ArchVmAspace,
        restricted: &ArchVmAspace,
    ) -> Result<(), Status> {
        // SAFETY: Caller upholds the lifecycle, distinctness, and lifetime preconditions of
        // `init_unified`.
        unsafe { self.inner.init_unified(&shared.inner, &restricted.inner) }
    }

    /// This method puts the instance into read-only mode and asserts that it contains no mappings.
    ///
    /// Note, this method may be a no-op on some architectures. See https://fxbug.dev/42159319.
    ///
    /// It is an error to call this method on an instance that contains mappings. Once called,
    /// subsequent operations that modify the page table will trigger a panic.
    ///
    /// The purpose of this method is to help enforce lifecycle and state transitions of VmAspace
    /// and ArchVmAspace.
    pub fn disable_updates(&self) {
        #[cfg(target_arch = "aarch64")]
        self.inner.disable_updates();
        #[cfg(target_arch = "x86_64")]
        {
            // This method is no-op on x86 as the feature is only needed on arm64.
            // See https://fxbug.dev/42159319.
        }
        #[cfg(target_arch = "riscv64")]
        {
            // No-op on riscv64; update-disabling machinery is currently arm64-only.
        }
    }

    /// Destroy expects the aspace to be fully unmapped, as any mapped regions indicate incomplete
    /// cleanup at the higher layers. Note that this does not apply to unified aspaces, which may
    /// still contain some mappings when destroy() is called.
    ///
    /// It is safe to call destroy even if init, init_shared, init_restricted, or init_unified
    /// failed. Once destroy has been called it is a user error to call any of the other methods on
    /// the aspace, unless specifically stated otherwise, and doing so may cause a panic.
    ///
    /// # Safety
    ///
    /// - `self` must not be a kernel address space (`ARCH_ASPACE_FLAG_KERNEL`) and must not be
    ///   active on any CPU.
    /// - `self` must have no remaining mappings (unless unified) and no live unified dependents,
    ///   and if `self` was initialized via `init_unified`, its constituent `shared` and
    ///   `restricted` aspaces must still be live and undestroyed.
    /// - No other methods (such as `mark_accessed`) may execute concurrently with or after
    ///   `destroy`.
    pub unsafe fn destroy(&self) -> Result<(), Status> {
        // SAFETY: Caller upholds the lifecycle, unmapped, and non-concurrency preconditions of
        // `destroy`.
        unsafe { self.inner.destroy() }
    }

    /// Map a physically contiguous region into the virtual address space. This is allowed to use
    /// any page size the architecture allows given the input parameters.
    ///
    /// # Safety
    ///
    /// - `self` must be an initialized, undestroyed, non-unified `ArchVmAspace`, and early
    ///   architecture MMU/cache initialization and hardware TLB-invalidation preconditions must be
    ///   satisfied.
    /// - `count * page::SIZE` must not overflow `usize`, `[vaddr, vaddr + count * page::SIZE)`
    ///   must lie within `self`'s own non-aliased canonical bounds, and
    ///   `[paddr, paddr + count * page::SIZE)` must be valid physical pages suitable for mapping
    ///   with `mmu_flags` in this address space without invalidating or aliasing active kernel
    ///   mappings.
    pub unsafe fn map_contiguous(
        &self,
        vaddr: usize,
        paddr: PAddr,
        count: usize,
        mmu_flags: ArchMmuFlags,
    ) -> Result<(), Status> {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: Caller upholds the lifecycle, virtual range, and physical range preconditions.
        unsafe {
            self.inner.map_contiguous(VAddr(vaddr), paddr, count, mmu_flags)
        }
        #[cfg(target_arch = "aarch64")]
        // SAFETY: Caller upholds the lifecycle, virtual range, and physical range preconditions.
        unsafe {
            self.inner.map_contiguous(vaddr, paddr.0 as u64, count, mmu_flags)
        }
        #[cfg(target_arch = "riscv64")]
        // SAFETY: Caller upholds the lifecycle, virtual range, and physical range preconditions.
        unsafe {
            self.inner.map_contiguous(vaddr, paddr, count, mmu_flags)
        }
    }

    /// Map the given array of pages into the virtual address space starting at
    /// `vaddr`, in the order they appear in `phys`.
    ///
    /// If any address in the range `[vaddr, vaddr + phys.len() * page::SIZE)` is already
    /// mapped when this is called, `existing_action` controls the behavior used:
    ///  - `Skip` - Skip updating any existing mappings.
    ///  - `Error` - Existing mappings result in a `Status::ALREADY_EXISTS` error.
    ///  - `Upgrade` - Upgrade any existing mappings, meaning a read-only mapping
    ///    can be converted to read-write, or the mapping can have its
    ///    paddr changed. Must not be used on kernel address spaces, as
    ///    changing an existing mapping's paddr may perform
    ///    break-before-make and transiently unmap the page.
    ///
    /// On error none of the provided pages will be mapped. In the case of `Upgrade` the state of
    /// any previous mappings is undefined, and could either still be present or be unmapped.
    ///
    /// # Safety
    ///
    /// - `self` must be an initialized, undestroyed, non-unified `ArchVmAspace`, and early
    ///   architecture MMU/cache initialization and hardware TLB-invalidation preconditions must be
    ///   satisfied.
    /// - `existing_action` must not be `ExistingEntryAction::Upgrade` when `self` is a kernel
    ///   address space (`ARCH_ASPACE_FLAG_KERNEL`).
    /// - `phys.len() * page::SIZE` must not overflow `usize`,
    ///   `[vaddr, vaddr + phys.len() * page::SIZE)` must lie within `self`'s own non-aliased
    ///   canonical bounds, and every physical address in `phys` must be a valid physical page
    ///   suitable for mapping with `mmu_flags` in this address space without invalidating or
    ///   aliasing active kernel mappings.
    pub unsafe fn map(
        &self,
        vaddr: usize,
        phys: &[PAddr],
        mmu_flags: ArchMmuFlags,
        existing_action: ExistingEntryAction,
    ) -> Result<(), Status> {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: Caller upholds the lifecycle, early MMU/cache and TLB-invalidation, non-kernel
        // `Upgrade`, non-aliased canonical range, and physical page preconditions.
        unsafe {
            self.inner.map(VAddr(vaddr), phys, mmu_flags, existing_action)
        }
        #[cfg(target_arch = "aarch64")]
        // SAFETY: Caller upholds the lifecycle, early MMU/cache and TLB-invalidation, non-kernel
        // `Upgrade`, non-aliased canonical range, and physical page preconditions.
        unsafe {
            self.inner.map(vaddr, phys, mmu_flags, existing_action)
        }
        #[cfg(target_arch = "riscv64")]
        // SAFETY: Caller upholds the lifecycle, early MMU/cache and TLB-invalidation, non-kernel
        // `Upgrade`, non-aliased canonical range, and physical page preconditions.
        unsafe {
            self.inner.map(vaddr, phys, mmu_flags, existing_action)
        }
    }

    /// Unmaps the given virtual address range.
    ///
    /// # Safety
    ///
    /// - `self` must be an initialized, undestroyed, non-unified `ArchVmAspace`, and early
    ///   architecture MMU initialization and hardware TLB-invalidation preconditions must be
    ///   satisfied.
    /// - `count * page::SIZE` must not overflow `usize`, and `[vaddr, vaddr + count * page::SIZE)`
    ///   must lie within `self`'s own non-aliased canonical bounds.
    /// - Nothing may access `[vaddr, vaddr + count * page::SIZE)` in a way that relies on it
    ///   staying mapped, and no Rust reference into it may be live.
    /// - Unless `enlarge` is `ARCH_UNMAP_OPTION_NONE` and `self.unmap_only_enlarge_on_oom()` is
    ///   true, both of these also apply to the rest of any large page the range partly covers.
    /// - If `(enlarge & ARCH_UNMAP_OPTION_HARVEST) != 0`, every mapped RAM `VmPage` in
    ///   `[vaddr, vaddr + count * page::SIZE)` must be owned by a VMO in `VmPageState::OBJECT`
    ///   state and eligible for `PageQueues::mark_accessed`.
    pub unsafe fn unmap(
        &self,
        vaddr: usize,
        count: usize,
        enlarge: ArchUnmapOptions,
    ) -> Result<(), Status> {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: Caller upholds this function's `# Safety` requirements for lifecycle, early MMU
        // and TLB-invalidation preconditions, non-aliased canonical range bounds, and `enlarge`
        // (including `VmPageState::OBJECT` ownership when harvesting).
        unsafe {
            self.inner.unmap(VAddr(vaddr), count, enlarge)
        }
        #[cfg(target_arch = "aarch64")]
        // SAFETY: Caller upholds this function's `# Safety` requirements for lifecycle, early MMU
        // and TLB-invalidation preconditions, non-aliased canonical range bounds, and `enlarge`
        // (including `VmPageState::OBJECT` ownership when harvesting).
        unsafe {
            self.inner.unmap(vaddr, count, enlarge)
        }
        #[cfg(target_arch = "riscv64")]
        // SAFETY: Caller upholds this function's `# Safety` requirements for lifecycle, early MMU
        // and TLB-invalidation preconditions, non-aliased canonical range bounds, and `enlarge`
        // (including `VmPageState::OBJECT` ownership when harvesting).
        unsafe {
            self.inner.unmap(vaddr, count, enlarge)
        }
    }

    /// Returns whether an unmap needs to enlarge the operation only when it runs out of memory. If
    /// this returns true, unmapping part of a large page with `ARCH_UNMAP_OPTION_NONE` either
    /// splits it without unmapping anything outside the range, or fails.
    pub fn unmap_only_enlarge_on_oom(&self) -> bool {
        #[cfg(target_arch = "aarch64")]
        {
            // ARM states that we must perform a break-before-make when changing the block size
            // used by the translation system (unless ARMv8.4-TTRem is supported) and so an unmap
            // that needs to split a large page must break-before-make, counting as an enlargement.
            false
        }
        #[cfg(target_arch = "x86_64")]
        {
            // x86 may generate duplicate TLB entries if changing the translation size of mapping,
            // but this does not lead to any incorrectness as long as we invalidate the TLB (which
            // we do), therefore unmap is safe to split large pages without enlarging.
            true
        }
        #[cfg(target_arch = "riscv64")]
        {
            // riscv does not document any restrictions on manipulating page tables such that
            // duplicate TLB entries could exist, as long as sfence.vma gets called, so unmap is
            // safe to split large pages without enlarging.
            true
        }
    }

    /// Change the page protections on the given virtual address range.
    ///
    /// May return `Status::NO_MEMORY` if the operation requires splitting
    /// a large page and the next level page table allocation fails. In
    /// this case, mappings in the input range may be a mix of the old and
    /// new flags.
    /// ArchUnmapOptions controls whether a larger range than requested is permitted to experience
    /// a temporary permissions change. A temporary change may be required if a break-before-make
    /// style unmap -> remap of the large page is required.
    ///
    /// # Safety
    ///
    /// - `self` must be an initialized, undestroyed, non-unified `ArchVmAspace`, and early
    ///   architecture MMU/cache initialization and hardware TLB-invalidation preconditions must be
    ///   satisfied.
    /// - `count * page::SIZE` must not overflow `usize`, `[vaddr, vaddr + count * page::SIZE)`
    ///   must lie within `self`'s own non-aliased canonical bounds, and `mmu_flags` must be valid
    ///   for all present mappings in that range.
    /// - If `(enlarge & ARCH_UNMAP_OPTION_HARVEST) != 0`, every mapped RAM `VmPage` in
    ///   `[vaddr, vaddr + count * page::SIZE)` must be owned by a VMO in `VmPageState::OBJECT`
    ///   state and eligible for `PageQueues::mark_accessed`.
    pub unsafe fn protect(
        &self,
        vaddr: usize,
        count: usize,
        mmu_flags: ArchMmuFlags,
        enlarge: ArchUnmapOptions,
    ) -> Result<(), Status> {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: Caller upholds the lifecycle, range, and permission preconditions.
        unsafe {
            self.inner.protect(VAddr(vaddr), count, mmu_flags, enlarge)
        }
        #[cfg(target_arch = "aarch64")]
        // SAFETY: Caller upholds the lifecycle, range, and permission preconditions.
        unsafe {
            self.inner.protect(vaddr, count, mmu_flags, enlarge)
        }
        #[cfg(target_arch = "riscv64")]
        // SAFETY: Caller upholds the lifecycle, range, and permission preconditions.
        unsafe {
            self.inner.protect(vaddr, count, mmu_flags, enlarge)
        }
    }

    /// Queries the translation for `vaddr`.
    pub fn query(&self, vaddr: usize) -> Result<(PAddr, ArchMmuFlags), Status> {
        #[cfg(target_arch = "x86_64")]
        {
            let mut paddr = MaybeUninit::<PAddr>::uninit();
            let mut mmu_flags = MaybeUninit::<ArchMmuFlags>::uninit();
            self.inner.query(VAddr(vaddr), Some(&mut paddr), Some(&mut mmu_flags))?;
            // SAFETY: `X86ArchVmAspace::query`'s `# Safety-usable invariant` guarantees both
            // `Some(&mut MaybeUninit<_>)` out-parameters are initialized whenever it returns
            // `Ok(())`.
            Ok(unsafe { (paddr.assume_init(), mmu_flags.assume_init()) })
        }
        #[cfg(target_arch = "aarch64")]
        {
            self.inner.query(vaddr).map(|(paddr, flags)| (PAddr(paddr as usize), flags))
        }
        #[cfg(target_arch = "riscv64")]
        {
            self.inner.query(vaddr)
        }
    }

    /// Picks a spot in the virtual address space.
    pub fn pick_spot(
        &self,
        base: usize,
        end: usize,
        align: usize,
        size: usize,
        mmu_flags: ArchMmuFlags,
    ) -> usize {
        #[cfg(target_arch = "x86_64")]
        {
            self.inner.pick_spot(VAddr(base), VAddr(end), align, size, mmu_flags).0
        }
        #[cfg(target_arch = "aarch64")]
        {
            self.inner.pick_spot(base, end, align, size, mmu_flags)
        }
        #[cfg(target_arch = "riscv64")]
        {
            self.inner.pick_spot(base, end, align, size, mmu_flags)
        }
    }

    /// Walks the given range of pages and for any pages that are mapped and have their access bit
    /// set:
    ///
    /// - Tells the page queues it has been accessed via `PageQueues::mark_accessed`.
    /// - Potentially removes the accessed flag.
    /// - Potentially frees unaccessed page tables.
    ///
    /// # Safety
    ///
    /// - `self` must be an initialized, undestroyed, non-unified `ArchVmAspace`, and early
    ///   architecture MMU initialization and hardware TLB-invalidation preconditions must be
    ///   satisfied.
    /// - `count * page::SIZE` must not overflow `usize`, and `[vaddr, vaddr + count * page::SIZE)`
    ///   must lie within `self`'s own non-aliased canonical bounds.
    /// - Every mapped RAM `VmPage` in `[vaddr, vaddr + count * page::SIZE)` must be owned by a VMO
    ///   in `VmPageState::OBJECT` state and eligible for `PageQueues::mark_accessed`, and freeing
    ///   unaccessed page tables (when `NonTerminalAction::FreeUnaccessed` is used) must be valid.
    pub unsafe fn harvest_accessed(
        &self,
        vaddr: usize,
        count: usize,
        non_terminal_action: NonTerminalAction,
        terminal_action: TerminalAction,
    ) -> Result<(), Status> {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: Caller upholds the lifecycle and PMM page-queue preconditions of
        // `harvest_accessed`.
        unsafe {
            self.inner.harvest_accessed(VAddr(vaddr), count, non_terminal_action, terminal_action)
        }
        #[cfg(target_arch = "aarch64")]
        // SAFETY: Caller upholds the lifecycle and PMM page-queue preconditions of
        // `harvest_accessed`.
        unsafe {
            self.inner.harvest_accessed(vaddr, count, non_terminal_action, terminal_action)
        }
        #[cfg(target_arch = "riscv64")]
        // SAFETY: Caller upholds the lifecycle and PMM page-queue preconditions of
        // `harvest_accessed`.
        unsafe {
            self.inner.harvest_accessed(vaddr, count, non_terminal_action, terminal_action)
        }
    }

    /// Marks any pages in the given virtual address range as being accessed.
    ///
    /// # Safety
    ///
    /// `self` must be an initialized, non-unified `ArchVmAspace`, and `destroy` must not be called
    /// concurrently with `mark_accessed`.
    pub unsafe fn mark_accessed(&self, vaddr: usize, count: usize) -> Result<(), Status> {
        #[cfg(target_arch = "x86_64")]
        {
            let _ = (vaddr, count);
            // On x86 the hardware can always set the accessed bit so we do not need to support the
            // software fault method.
            Err(Status::NOT_SUPPORTED)
        }
        #[cfg(target_arch = "aarch64")]
        // SAFETY: Caller upholds the lifecycle and non-concurrent `destroy` preconditions of
        // `mark_accessed`.
        unsafe {
            self.inner.mark_accessed(vaddr, count)
        }
        #[cfg(target_arch = "riscv64")]
        // SAFETY: Caller upholds the lifecycle and non-concurrent `destroy` preconditions of
        // `mark_accessed`.
        unsafe {
            self.inner.mark_accessed(vaddr, count)
        }
    }

    /// Returns whether or not this aspace might have additional accessed information since the last
    /// time this method was called with clear=true. If this returns `false` then, modulo races,
    /// `harvest_accessed` is defined to not find any set bits and not call
    /// `PageQueues::mark_accessed`.
    ///
    /// This is intended for use by the harvester to avoid scanning for any accessed or dirty bits
    /// if the aspace has not been accessed at all.
    ///
    /// Note that restricted and shared ArchVmAspace's will report that they have been accessed if
    /// an associated unified ArchVmAspace has been accessed. However, the reverse is not true; the
    /// unified ArchVmAspace will not return true if the associated shared/restricted aspaces have
    /// been accessed.
    ///
    /// The `clear` flag controls whether the aspace having been accessed should be cleared or not.
    /// Not clearing makes this function const and not modify any state. If `clear` is true then
    /// this method is only thread-compatible and must be externally synchronized.
    pub fn accessed_since_last_check(&self, clear: bool) -> bool {
        self.inner.accessed_since_last_check(clear)
    }

    /// Physical address of the backing data structure used for translation.
    ///
    /// This should be treated as an opaque value outside of
    /// architecture-specific components.
    pub fn arch_table_phys(&self) -> PAddr {
        #[cfg(target_arch = "x86_64")]
        {
            self.inner.arch_table_phys()
        }
        #[cfg(target_arch = "aarch64")]
        {
            PAddr(self.inner.arch_table_phys() as usize)
        }
        #[cfg(target_arch = "riscv64")]
        {
            self.inner.arch_table_phys()
        }
    }

    /// Sets the ASID or VMID assigned to this address space.
    ///
    /// # Safety
    ///
    /// The caller must ensure:
    ///
    /// - `self` is an initialized, undestroyed guest (`ARCH_ASPACE_FLAG_GUEST`) `ArchVmAspace` with
    ///   no mappings installed yet, and no concurrent operations on `self` race with this call
    ///   (establishing happens-before any subsequent operations on `self`).
    /// - The kernel is executing at EL2 with `FEAT_VHE` enabled.
    /// - `asid` is non-zero (`0` is reserved for the host and `MMU_ARM64_UNUSED_ASID` is invalid)
    ///   and fits within the active hardware VMID width (`1..=u8::MAX as u16`, or `1..u16::MAX`
    ///   when 16-bit VMIDs are enabled in `VTCR_EL2.VS`).
    /// - While `self` can be entered by a VCPU (`HCR_EL2.VM == 1`), `asid` does not collide with
    ///   any VMID concurrently assigned to another live guest `ArchVmAspace` (if
    ///   `VmAspace::destroy()` has already unmapped all Stage-2 entries and no VCPU can enter
    ///   `self`, reusing `asid` before deferred `ArmArchVmAspace::destroy()` is benign because
    ///   `destroy()` only issues a redundant `arm64_el2_tlbi_vmid` for `asid` and frees the empty
    ///   root page table without touching VMID allocation).
    #[cfg(target_arch = "aarch64")]
    pub unsafe fn arch_set_asid(&self, asid: u16) {
        // SAFETY: Caller upholds the guest-aspace, EL2/VHE, VMID range/uniqueness, and
        // synchronization preconditions of `ArmArchVmAspace::arch_set_asid`.
        unsafe { self.inner.arch_set_asid(asid) };
    }

    /// Returns the ASID or VMID associated with this address space.
    #[cfg(target_arch = "aarch64")]
    pub fn arch_asid(&self) -> u16 {
        self.inner.arch_asid()
    }

    /// Returns the user virtual address at which the page table following the one covering `va`
    /// starts.
    #[inline(always)]
    pub const fn next_user_page_table_offset(va: usize) -> usize {
        // Work out the virtual address the next page table would start at by first masking the va
        // down to determine its index, then adding 1 and turning it back into a virtual address.
        // This assumes user mappings use the kernel's base page size, which every architecture
        // asserts (e.g. `MMU_USER_PAGE_SIZE_SHIFT == page::SHIFT` on arm64).
        const PAGE_PT_SHIFT: usize = ::page::SHIFT + ::page::TABLE_LEVEL_SHIFT;
        ((va >> PAGE_PT_SHIFT) + 1) << PAGE_PT_SHIFT
    }

    /// Switches the user MMU hardware context of the current CPU from `from` to `to`, where `None`
    /// means no user address space.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - Early architecture MMU and per-CPU initialization has completed (on `x86_64`:
    ///   `early_init` completed, executing at CPL 0 with `%gs.base` initialized and `CR4.PCIDE`
    ///   enabled whenever PCID is enabled; on `riscv64`: `riscv64_mmu_early_init()` completed).
    /// - Interrupts are disabled on the calling CPU.
    /// - `from` and `to` do not refer to the same address space (neither both `None` nor `Some`
    ///   pointing to the same `ArchVmAspace`).
    /// - `from` is the user address space currently loaded on the calling CPU (or `None` if no
    ///   user address space is loaded).
    /// - `to`, if `Some`, is an initialized user `ArchVmAspace` (`flags == 0`, not kernel or
    ///   guest-physical) that is not destroyed while it is loaded on the calling CPU.
    /// - If `from` or `to` is a unified address space, its constituent `shared` and `restricted`
    ///   address spaces remain live for the duration of this call.
    #[inline]
    pub unsafe fn context_switch(from: Option<&Self>, to: Option<&Self>) {
        debug_assert!({
            let from_ptr: *const Self = from.map_or(core::ptr::null(), core::ptr::from_ref);
            let to_ptr: *const Self = to.map_or(core::ptr::null(), core::ptr::from_ref);
            from_ptr != to_ptr
        });
        let from = from.map(|a| &a.inner);
        let to = to.map(|a| &a.inner);
        // SAFETY: Discharged by the caller: early architecture MMU/per-CPU init completed
        // (including CPL 0, `%gs.base`, and `CR4.PCIDE` when PCID is enabled on `x86_64`, and
        // `riscv64_mmu_early_init()` on `riscv64`), interrupts are disabled, `from != to`, `from`
        // is the user address space loaded on this CPU, `to` (if `Some`) is an initialized user
        // `ArchVmAspace` that is not destroyed while loaded on this CPU, and any unified
        // constituents of `from`/`to` remain live.
        unsafe { InnerArchVmAspace::context_switch(from, to) }
    }

    /// Transfer ownership of pre-PMM kernel page table pages from physboot to the arch VM
    /// backend.
    ///
    /// # Safety
    ///
    /// Every page in `mmu_pages` must be a valid, physmap-mapped, allocated kernel page table page
    /// exclusively owned and handed off from physboot during single-threaded early boot before SMP
    /// bringup and before kernel aspace initialization.
    pub unsafe fn handoff_page_tables_from_physboot(mmu_pages: Pin<&mut VmPageDoublyLinkedList>) {
        // SAFETY: Caller guarantees every page in `mmu_pages` is a valid, physmap-mapped boot page
        // table page exclusively owned and handed off from physboot during single-threaded early
        // boot before SMP bringup and before kernel aspace initialization.
        unsafe {
            crate::arch_rs::handoff_page_tables_from_physboot(mmu_pages);
        }
    }

    /// Returns a shared reference to the underlying [`ArmArchVmAspace`].
    #[cfg(target_arch = "aarch64")]
    #[inline]
    pub fn arm_aspace(&self) -> &ArmArchVmAspace {
        &self.inner
    }

    /// Returns a shared reference to the underlying [`X86ArchVmAspace`].
    #[cfg(target_arch = "x86_64")]
    #[inline]
    pub fn x86_aspace(&self) -> &X86ArchVmAspace {
        &self.inner
    }

    /// Returns a pinned reference to the underlying [`X86ArchVmAspace`].
    #[cfg(target_arch = "x86_64")]
    #[inline]
    pub fn x86_aspace_pinned(self: Pin<&Self>) -> Pin<&X86ArchVmAspace> {
        // SAFETY: `ArchVmAspace` is `!Unpin` (asserted above), `inner` is structurally pinned
        // (`#[pin]`) and is never moved in any method or `Drop`, and the projection closure
        // `|s| &s.inner` performs no move.
        unsafe { self.map_unchecked(|s| &s.inner) }
    }
}

#[cfg(target_arch = "x86_64")]
type InnerICacheConsistencyManager = crate::arch_rs::x86::mmu::X86VmICacheConsistencyManager;
#[cfg(target_arch = "aarch64")]
type InnerICacheConsistencyManager = crate::arch_rs::arm64::ArmVmICacheConsistencyManager;
#[cfg(target_arch = "riscv64")]
type InnerICacheConsistencyManager =
    crate::arch_rs::riscv64::mmu::Riscv64VmICacheConsistencyManager;

/// Architecture-specific instruction cache consistency manager that batches synchronization across
/// multiple ranges until [`Self::finish`] or drop (`ArchVmICacheConsistencyManager`).
#[repr(transparent)]
#[derive(Default)]
pub struct ArchVmICacheConsistencyManager {
    inner: InnerICacheConsistencyManager,
}

impl ArchVmICacheConsistencyManager {
    /// Constructs a new `ArchVmICacheConsistencyManager`.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Indicates that the given kernel address range `[start, start + len)` may have modified data.
    ///
    /// The given range is not actually guaranteed to be synced until [`Self::finish`] is called.
    /// All aliases of the given range are guaranteed to be consistent after [`Self::finish`]
    /// returns. `len == 0` is a no-op.
    ///
    /// # Safety
    ///
    /// - Architectural CPU and cache feature initialization must have completed before calling this
    ///   function.
    /// - If `len != 0`, the outward range aligned to the architectural data and instruction cache
    ///   line sizes covering `[start, start + len)` must not wrap around `usize` and must remain a
    ///   valid mapped kernel address range for the duration of the call.
    #[inline]
    pub unsafe fn sync_addr(&mut self, start: *const u8, len: usize) {
        if len == 0 {
            return;
        }
        let addr = start.expose_provenance();
        #[cfg(target_arch = "x86_64")]
        self.inner.sync_addr(addr, len);
        #[cfg(target_arch = "aarch64")]
        // SAFETY: Caller guarantees early feature init completed and the cache-line-aligned range
        // covering `[start, start + len)` does not wrap and remains mapped in kernel memory.
        unsafe {
            self.inner.sync_addr(addr, len);
        }
        #[cfg(target_arch = "riscv64")]
        // SAFETY: Caller guarantees early feature init completed and the cache-line-aligned range
        // covering `[start, start + len)` does not wrap and remains mapped in kernel memory.
        unsafe {
            self.inner.sync_addr(addr, len);
        }
    }

    /// Performs any final synchronization operations.
    ///
    /// This may be used by an implementation to efficiently batch operations, and no addresses
    /// should be considered actually synchronized until this returns. This is automatically called
    /// on drop.
    #[inline]
    pub fn finish(&mut self) {
        self.inner.finish();
    }
}

// Verify out-parameter pointee layouts match `<vm/arch_vm_aspace.h>` (`paddr_t`,
// `arch_mmu_flags_t`).
zr::static_assert!(core::mem::size_of::<PAddr>() == core::mem::size_of::<zx_types::zx_paddr_t>());
zr::static_assert!(core::mem::align_of::<PAddr>() == core::mem::align_of::<zx_types::zx_paddr_t>());
zr::static_assert!(
    core::mem::size_of::<ArchMmuFlags>() == core::mem::size_of::<bindings::arch_mmu_flags_t>()
);
zr::static_assert!(
    core::mem::align_of::<ArchMmuFlags>() == core::mem::align_of::<bindings::arch_mmu_flags_t>()
);

/// C++ FFI entry point for `ArchVmAspace::Unmap`.
///
/// Only called by `zircon/kernel/vm/vm_object_paged.cc`.
///
/// # Safety
///
/// - `aspace` must be a valid, non-null, properly aligned reference to a live `ArchVmAspace` that
///   is not concurrently destroyed for the duration of this call.
/// - Caller must uphold [`ArchVmAspace::unmap`]'s preconditions on `aspace`, `vaddr`, `count`, and
///   `enlarge`.
// SAFETY: `rust_arch_vm_aspace_unmap` is a unique linker symbol matching `<vm/arch_vm_aspace.h>`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_arch_vm_aspace_unmap(
    aspace: &ArchVmAspace,
    vaddr: usize,
    count: usize,
    enlarge: ArchUnmapOptions,
) -> zx_types::zx_status_t {
    // SAFETY: Caller upholds `ArchVmAspace::unmap` preconditions.
    Status::result_into_raw(unsafe { aspace.unmap(vaddr, count, enlarge) })
}

/// C++ FFI entry point for `ArchVmAspace::Query`.
///
/// Only called by `zircon/kernel/arch/riscv64/mp.cc`.
///
/// # Safety
///
/// - `aspace` must be a valid, non-null, properly aligned reference to a live `ArchVmAspace` that
///   is not concurrently destroyed for the duration of this call.
/// - If non-null, `paddr` and `mmu_flags` must be properly aligned (`align_of::<PAddr>()` and
///   `align_of::<ArchMmuFlags>()`), valid for writes without concurrent access for the duration of
///   this call, and must not alias `*aspace` or each other.
// SAFETY: `rust_arch_vm_aspace_query` is a unique linker symbol matching `<vm/arch_vm_aspace.h>`.
#[cfg(target_arch = "riscv64")]
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_arch_vm_aspace_query(
    aspace: &ArchVmAspace,
    vaddr: usize,
    paddr: *mut PAddr,
    mmu_flags: *mut ArchMmuFlags,
) -> zx_types::zx_status_t {
    Status::result_into_raw(aspace.query(vaddr).map(|(pa, flags)| {
        if !paddr.is_null() {
            // SAFETY: Caller guarantees non-null `paddr` is aligned, valid for writes without
            // concurrent access for this call, and non-aliasing; `ptr::write` avoids forming
            // `&mut PAddr` to uninitialized storage.
            unsafe { paddr.write(pa) };
        }
        if !mmu_flags.is_null() {
            // SAFETY: Caller guarantees non-null `mmu_flags` is aligned, valid for writes without
            // concurrent access for this call, and non-aliasing; `ptr::write` avoids forming
            // `&mut ArchMmuFlags` to uninitialized storage.
            unsafe { mmu_flags.write(flags) };
        }
    }))
}
