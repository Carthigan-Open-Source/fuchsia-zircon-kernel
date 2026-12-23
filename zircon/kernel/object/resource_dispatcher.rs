// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crate::counters::define_kcounter;
use crate::ksync_kernel::{TrackedCriticalMutex, TrackedMutex};
use core::convert::Infallible;
#[cfg(console_enabled)]
use core::ffi::CStr;
use core::mem::MaybeUninit;
use core::pin::Pin;
use core::ptr::{self, NonNull};
use fbl::{
    Canary, DoublyLinkedList, DoublyLinkedListContainable, DoublyLinkedListNode, RefPtr, UniquePtr,
};
use init::LkInitLevel;
#[cfg(console_enabled)]
use kprint::kprintln;
use ksync::{KCell, KMutex, KMutexGuard, LockToken, PhantomMutex, guarded, kcell_init, lock};
use lazy_init::{LazyInit, NoCheck};
use page;
use pin_init::{
    InPlaceWrite as _, PinInit, pin_data, pin_init, pin_init_array_from_fn, pinned_drop,
};
use range_check::{RangeExt, from_offset_len};
use region_alloc::{AllowOverlap, RegionSpan};
use zx_status::Status;
use zx_types::{
    ZX_DEFAULT_RESOURCE_RIGHTS, ZX_MAX_NAME_LEN, ZX_RSRC_FLAG_EXCLUSIVE, ZX_RSRC_FLAGS_MASK,
    ZX_RSRC_KIND_COUNT, ZX_RSRC_KIND_IOPORT, ZX_RSRC_KIND_IRQ, ZX_RSRC_KIND_MMIO, ZX_RSRC_KIND_SMC,
    ZX_RSRC_KIND_SYSTEM, zx_info_resource_t, zx_rights_t, zx_rsrc_kind_t,
};

use super::KernelHandle;
use super::dispatcher::{
    Dispatcher, DispatcherKind, DispatcherState, TypedDispatcher, free_exposed,
};

type Region = region_alloc::Region<TrackedMutex>;
type RegionAllocator = region_alloc::RegionAllocator<TrackedMutex>;
type RegionPool = region_alloc::RegionPool<TrackedMutex>;

/// Maximum size for the global region pool (64 KiB).
const MAX_REGION_POOL_SIZE: usize = 64 << 10;

define_kcounter!(MMIO_RESOURCE_CREATED, "resource.mmio.created", Sum);
define_kcounter!(IRQ_RESOURCE_CREATED, "resource.irq.created", Sum);
define_kcounter!(IOPORT_RESOURCE_CREATED, "resource.ioport.created", Sum);
define_kcounter!(SMC_RESOURCE_CREATED, "resource.smc.created", Sum);
define_kcounter!(SYSTEM_RESOURCE_CREATED, "resource.system.created", Sum);
define_kcounter!(DISPATCHER_RESOURCE_CREATE_COUNT, "dispatcher.resource.create", Sum);
define_kcounter!(DISPATCHER_RESOURCE_DESTROY_COUNT, "dispatcher.resource.destroy", Sum);

/// Returns true if `kind` is a valid resource kind.
///
/// Note: ZX_RSRC_KIND_ROOT (3) was previously used to represent the root resource, but was
/// deprecated and removed from the kernel. The numeric value 3 remains reserved to avoid shifting
/// the values of ZX_RSRC_KIND_SMC (4) and ZX_RSRC_KIND_SYSTEM (5).
pub const fn is_valid_kind(kind: zx_rsrc_kind_t) -> bool {
    kind < ZX_RSRC_KIND_COUNT && kind != /*ZX_RSRC_KIND_ROOT*/ 3
}

#[cfg(console_enabled)]
const KIND_LABELS: [&str; ZX_RSRC_KIND_COUNT as usize] =
    ["mmio", "irq", "ioport", "deprecated", "smc", "system"];

/// Returns the string label for a resource kind.
#[cfg(console_enabled)]
fn kind_to_string(kind: zx_rsrc_kind_t) -> &'static str {
    assert!(kind < ZX_RSRC_KIND_COUNT);
    KIND_LABELS[kind as usize]
}

/// Bookkeeping and allocator storage for resources.
#[guarded]
pub struct ResourceStorage {
    #[mutex(ResourcesLock)]
    mu: KMutex<PhantomMutex>,

    #[pin]
    #[guarded_by(mu)]
    resource_list: DoublyLinkedList<*mut ResourceDispatcher>,

    #[pin]
    #[guarded_by(mu)]
    rallocs: [RegionAllocator; ZX_RSRC_KIND_COUNT as usize],
}

// SAFETY: ResourceStorage contains DoublyLinkedList which holds raw pointers
// (*mut ResourceDispatcher) and is therefore !Send and !Sync by default. All internal access is
// synchronized by ResourcesLock via KMutex<PhantomMutex> and KCell.
unsafe impl Send for ResourceStorage {}
unsafe impl Sync for ResourceStorage {}

impl ResourceStorage {
    /// In-place initializer for `ResourceStorage`.
    pub(super) fn init() -> impl PinInit<Self, core::convert::Infallible> {
        pin_init!(Self {
            mu: KMutex::new(PhantomMutex),
            resource_list <- kcell_init(DoublyLinkedList::new()),
            rallocs <- kcell_init(pin_init_array_from_fn(|_| RegionAllocator::init())),
        })
    }

    /// Returns a reference to the global static storage.
    fn get() -> &'static Self {
        // SAFETY: `STATIC_STORAGE` is initialized during early boot via `lk_init_hook` at
        // `LK_INIT_LEVEL_EARLIEST`, before any concurrent access or dispatcher creation.
        unsafe { &*ptr::addr_of!(STATIC_STORAGE).cast::<ResourceStorage>() }
    }

    /// Returns the count of tracked active resources in this storage.
    #[cfg(ktest)]
    fn resource_count(&self) -> usize {
        lock!(let mut guard = ResourcesLock::lock());
        // SAFETY: `ResourcesLock` is the singleton lock synchronizing `ResourceStorage`.
        let storage_guard = unsafe { self.guard_mu(guard.as_mut().token_mut()) };
        storage_guard.resource_list().iter().count()
    }
}

// Static tracking data structures for physical address space allocations. Exclusive allocations
// are pulled out of the RegionAllocators, and all allocations are added to the static resource
// list. Shared allocations will check that no exclusive reservation exists, but then release the
// region back to the allocator. Likewise, exclusive allocations will check to ensure that the
// region has not already been allocated as a shared region by checking the static resource list.
#[guarded]
struct ResourcesMutex {
    #[mutex]
    lock: KMutex<TrackedCriticalMutex>,
}

type ResourcesLock = ResourcesMutexLockClass;

static RESOURCES_LOCK: LazyInit<ResourcesMutex, NoCheck> = LazyInit::uninit();

impl ResourcesLock {
    #[inline]
    fn get() -> &'static KMutex<Self, TrackedCriticalMutex> {
        // SAFETY: `RESOURCES_LOCK` is initialized at `LK_INIT_LEVEL_EARLIEST` before any
        // `ResourceDispatcher` or `ResourceStorage` access.
        &unsafe { RESOURCES_LOCK.get_unchecked() }.lock
    }

    #[inline]
    fn lock() -> impl PinInit<KMutexGuard<'static, Self, TrackedCriticalMutex>, Infallible> {
        Self::get().lock()
    }
}

// A single global list is used for all resources so that root and hypervisor resources can still
// be tracked, and filtering can be done via client tools/commands when displaying the list is
// concerned.
static mut STATIC_STORAGE: MaybeUninit<ResourceStorage> = MaybeUninit::uninit();

// Global region pool shared across all region allocators, allocated on first use.
static REGION_POOL: KCell<Option<RefPtr<RegionPool>>, ResourcesLock> = KCell::new(None);

/// Initializes `RESOURCES_LOCK` and `STATIC_STORAGE` during early boot before secondary CPUs or
/// threads are started.
fn init_resource_storage(_level: LkInitLevel) {
    // SAFETY: Called once during single-threaded early boot before any other CPUs or threads exist.
    unsafe {
        let Ok(()) = Pin::static_ref(&RESOURCES_LOCK)
            .init_pin(pin_init!(ResourcesMutex { lock <- KMutex::init() }));
        let storage = &mut *ptr::addr_of_mut!(STATIC_STORAGE);
        let Ok(_) = storage.write_pin_init(ResourceStorage::init());
    }
}

init::lk_init_hook!(init_resource_storage, init_resource_storage, init::LK_INIT_LEVEL_EARLIEST);

/// Returns the global region pool, creating it on first use.
fn get_region_pool(token: &mut LockToken<'_, ResourcesLock>) -> Result<RefPtr<RegionPool>, Status> {
    // SAFETY: The caller proves that `ResourcesLock` is held via `token`.
    let pool_slot = unsafe { REGION_POOL.get_mut(token) };
    if let Some(pool) = pool_slot {
        return Ok(RefPtr::clone(pool));
    }
    let pool = RegionPool::create(MAX_REGION_POOL_SIZE).map_err(|_| Status::NO_MEMORY)?;
    *pool_slot = Some(RefPtr::clone(&pool));
    Ok(pool)
}

/// Internal state storage for `ResourceDispatcher`.
#[guarded]
#[pin_data(PinnedDrop)]
pub struct ResourceDispatcherState {
    canary: Canary<{ fbl::magic(b"RSRC") }>,

    #[pin]
    node: DoublyLinkedListNode<ResourceDispatcher>,

    #[mutex]
    lock: KMutex<TrackedCriticalMutex>,

    kind: zx_rsrc_kind_t,
    flags: u32,
    base: u64,
    size: usize,
    storage: *const ResourceStorage,
    exclusive_region: Option<UniquePtr<Region>>,

    name: [u8; ZX_MAX_NAME_LEN],
}

// SAFETY:
// - `canary`, `kind`, `flags`, `base`, `size`, and `name` are immutable after initialization and
//   `Send + Sync`, and `lock` is `Send + Sync`.
// - `node` is exclusively synchronized by `ResourcesLock`, and `storage` points to a
//   `ResourceStorage` that outlives this dispatcher and is synchronized by `ResourcesLock`.
// - `exclusive_region` is owned exclusively and contains no thread-local state.
// - `PinnedDrop::drop` runs only at refcount 0 on a deferred-deletion thread after
//   `ResourceDispatcher::unlink` has removed `node` from `ResourceStorage::resource_list`,
//   checking `!node.in_container()`, updating atomic kcounters, and dropping `exclusive_region`
//   with no thread-local affinity.
unsafe impl Send for ResourceDispatcherState {}
// SAFETY: See `Send` above; immutable fields and `lock` are `Sync`, and all shared accesses to
// mutable state are synchronized by `ResourcesLock` or `lock`.
unsafe impl Sync for ResourceDispatcherState {}

impl ResourceDispatcherState {
    /// Initializes a `ResourceDispatcherState`.
    #[inline]
    fn init(
        params: ResourceParams<'_>,
        storage: *const ResourceStorage,
        exclusive_region: Option<UniquePtr<Region>>,
    ) -> impl PinInit<Self, core::convert::Infallible> {
        DISPATCHER_RESOURCE_CREATE_COUNT.add(1);
        match params.kind {
            ZX_RSRC_KIND_MMIO => MMIO_RESOURCE_CREATED.add(1),
            ZX_RSRC_KIND_IRQ => IRQ_RESOURCE_CREATED.add(1),
            ZX_RSRC_KIND_IOPORT => IOPORT_RESOURCE_CREATED.add(1),
            ZX_RSRC_KIND_SMC => SMC_RESOURCE_CREATED.add(1),
            ZX_RSRC_KIND_SYSTEM => SYSTEM_RESOURCE_CREATED.add(1),
            _ => {}
        }

        let mut name_buf = [0u8; ZX_MAX_NAME_LEN];
        let len = params.name.len().min(ZX_MAX_NAME_LEN - 1);
        name_buf[..len].copy_from_slice(&params.name[..len]);

        pin_init!(Self {
            canary: Canary::new(),
            node: DoublyLinkedListNode::new(),
            lock <- KMutex::init(),
            kind: params.kind,
            flags: params.flags,
            base: params.base,
            size: params.size,
            storage,
            exclusive_region,
            name: name_buf,
        })
    }

    /// Copies the resource name into `out_name`.
    pub fn get_name(&self, out_name: &mut [u8; ZX_MAX_NAME_LEN]) {
        *out_name = self.name;
    }
}

#[pinned_drop]
impl PinnedDrop for ResourceDispatcherState {
    fn drop(self: Pin<&mut Self>) {
        // By the time the state is dropped, `ResourceDispatcher::unlink` has already removed this
        // resource from `ResourceStorage::resource_list`, so nothing else can reach this state.
        debug_assert!(!self.node.in_container());
        DISPATCHER_RESOURCE_DESTROY_COUNT.add(1);
    }
}

pub type ResourceDispatcher = TypedDispatcher<ResourceDispatcherState>;

// SAFETY: `ResourceDispatcher` is the unique concrete dispatcher type registered for
// `ZX_OBJ_TYPE_RESOURCE` (variant 0) in `define_dispatcher_kinds!`, and `lock(&self)` consistently
// returns `&self.lock`, the single mutex exclusively guarding signal/observer state, without
// acquiring locks or blocking.
unsafe impl DispatcherState for ResourceDispatcherState {
    const KIND: DispatcherKind = DispatcherKind::Resource;
    // Resources are not waitable, so the default `user_signal_self` fails with
    // `Status::NOT_SUPPORTED` whatever the masks are.
    const IS_WAITABLE: bool = (ZX_DEFAULT_RESOURCE_RIGHTS & zx_types::ZX_RIGHT_WAIT) != 0;
    type LockClass = ResourceDispatcherStateLockClass;

    #[inline]
    fn lock(&self) -> &KMutex<Self::LockClass, TrackedCriticalMutex> {
        &self.lock
    }

    #[inline]
    fn get_name(
        disp: &ResourceDispatcher,
        out_name: &mut [u8; ZX_MAX_NAME_LEN],
    ) -> Result<(), Status> {
        ResourceDispatcher::get_name(disp, out_name);
        Ok(())
    }
}

impl DoublyLinkedListContainable<ResourceDispatcher> for ResourceDispatcher {
    fn get_node(&self) -> &DoublyLinkedListNode<ResourceDispatcher> {
        &self.state().node
    }
}

struct ResourceParams<'a> {
    kind: zx_rsrc_kind_t,
    base: u64,
    size: usize,
    flags: u32,
    name: &'a [u8],
}

impl ResourceDispatcher {
    /// Destroys and frees a [`ResourceDispatcher`] from [`Dispatcher::destroy_deferred`].
    ///
    /// Unlinks `this` from [`ResourceStorage::resource_list`] before dropping and freeing storage
    /// so concurrent `resource_list` walkers under `ResourcesLock` cannot observe an active
    /// `&mut Self`.
    ///
    /// # Safety
    ///
    /// - `ptr` must be the offset-0 `Dispatcher` pointer of a uniquely owned (`refcount == 0`),
    ///   unqueued `ResourceDispatcher` allocated via `allocate_exposed`, and is consumed by this
    ///   call.
    /// - The calling CPU's current `Thread` pointer must be initialized (after
    ///   `construct_first_thread` / `create_idle_thread`) in blockable thread context
    ///   (`!blocking_disallowed()`), with interrupts enabled once the scheduler is active on the
    ///   calling CPU, and holding no spinlocks, `ChainLockTransaction`, or locks conflicting with
    ///   `ResourceDispatcher` teardown (including `ResourcesLock`).
    /// - Any `DeferredDeleteScope` installed on the calling thread must have no aliasing Rust
    ///   references (`&` or `&mut`).
    #[inline(never)]
    pub(super) unsafe fn destroy_deferred(ptr: NonNull<Dispatcher>) {
        let raw = NonNull::<Self>::with_exposed_provenance(ptr.addr());
        // SAFETY: `raw` is a live, uniquely owned `ResourceDispatcher` at `ref_count == 0` with
        // full-allocation provenance, `ResourcesLock` is not held, and `unlink` is called once
        // before `free_exposed`.
        unsafe { Self::unlink(raw.as_ptr()) };
        // SAFETY: `raw` has been unlinked from `ResourceStorage::resource_list` so no concurrent
        // walkers remain, `raw` was allocated via `allocate_exposed::<Self>()`, and per `# Safety`
        // the caller satisfies the execution-context, lock, and unaliased-`DeferredDeleteScope`
        // preconditions required by `free_exposed`.
        unsafe { free_exposed(raw) };
    }

    /// Unlinks `this` from its [`ResourceStorage::resource_list`].
    ///
    /// Called from [`Self::destroy_deferred`] before [`ResourceDispatcherState`] is dropped, while
    /// the resource is still a complete shared object that concurrent walks of `resource_list`
    /// under `ResourcesLock` may reach.
    ///
    /// # Safety
    ///
    /// - `this` must be non-null, properly aligned, and point to a valid, live
    ///   `ResourceDispatcher` with provenance over the entire `ResourceDispatcher` allocation.
    /// - Must only be called once, from [`Self::destroy_deferred`] (`ref_count == 0`) prior to
    ///   `free_exposed`, with `ResourcesLock` not held by the calling thread. No un-upgraded
    ///   `RefPtr` (`RefPtr::from_ref`) may be formed from `this`.
    unsafe fn unlink(this: *mut Self) {
        // SAFETY: Caller guarantees `this` points to a valid, live `ResourceDispatcher` whose
        // state has not yet begun destruction.
        let storage_ptr = unsafe { (*this).state().storage };
        lock!(let mut guard = ResourcesLock::lock());
        let token = guard.as_mut().token_mut();
        // SAFETY: `storage_ptr` was set at creation and points to `STATIC_STORAGE` or a test
        // `ResourceStorage` that outlives this dispatcher. `ResourcesLock` synchronizes
        // `resource_list`, `this` is valid, not mutably aliased (no `&mut ResourceDispatcher`
        // exists), either unlinked or linked in `storage.resource_list` (never another list), and
        // carries full allocation provenance.
        unsafe {
            if let Some(storage) = storage_ptr.as_ref() {
                let _ = storage.guard_mu_mut(token).resource_list_mut().erase_raw(this);
            }
        }
    }

    /// Creates a ResourceDispatcher object representing access rights to a given region of address
    /// space from a particular address space allocator.
    pub fn create(
        kind: zx_rsrc_kind_t,
        base: u64,
        size: usize,
        flags: u32,
        name: &[u8],
    ) -> Result<(KernelHandle<Self>, zx_rights_t), Status> {
        lock!(let mut guard = ResourcesLock::lock());
        let storage = ResourceStorage::get();
        Self::create_locked(kind, base, size, flags, name, storage, guard.as_mut().token_mut())
    }

    /// Creates a ResourceDispatcher object in a specific `ResourceStorage` instance.
    #[cfg(ktest)]
    pub(super) fn create_with_storage(
        kind: zx_rsrc_kind_t,
        base: u64,
        size: usize,
        flags: u32,
        name: &[u8],
        storage: &ResourceStorage,
    ) -> Result<(KernelHandle<Self>, zx_rights_t), Status> {
        lock!(let mut guard = ResourcesLock::lock());
        Self::create_locked(kind, base, size, flags, name, storage, guard.as_mut().token_mut())
    }

    fn create_locked(
        kind: zx_rsrc_kind_t,
        base: u64,
        size: usize,
        flags: u32,
        name: &[u8],
        storage: &ResourceStorage,
        token: &mut LockToken<'_, ResourcesLock>,
    ) -> Result<(KernelHandle<Self>, zx_rights_t), Status> {
        if !is_valid_kind(kind) || (flags & !ZX_RSRC_FLAGS_MASK) != 0 {
            return Err(Status::INVALID_ARGS);
        }

        debug_assert!(
            kind != ZX_RSRC_KIND_MMIO
                || (page::is_aligned(base as usize) && page::is_aligned(size)),
            "MMIO resource should be page aligned: base={base:#x}, size={size:#x}",
        );

        let req_range = from_offset_len(base, size as u64).ok_or(Status::INVALID_ARGS)?;

        let exclusive_region = {
            // SAFETY: `ResourcesLock` is the singleton lock synchronizing `ResourceStorage`.
            let storage_guard = unsafe { storage.guard_mu(token) };
            let allocator = &storage_guard.rallocs()[kind as usize];
            if !allocator.has_region_pool() {
                return Err(Status::BAD_STATE);
            }

            let region = allocator.get_region_specific(RegionSpan { base, size: size as u64 })?;
            if (flags & ZX_RSRC_FLAG_EXCLUSIVE) != 0 {
                if storage_guard.resource_list().iter().any(|rsrc| {
                    rsrc.get_kind() == kind
                        && from_offset_len(rsrc.get_base(), rsrc.get_size() as u64)
                            .is_some_and(|r| req_range.intersects(&r))
                }) {
                    return Err(Status::NOT_FOUND);
                }
                Some(region)
            } else {
                None
            }
        };

        let params = ResourceParams { kind, base, size, flags, name };
        Self::create_handle(params, storage, token, exclusive_region)
    }

    /// Creates a ResourceDispatcher object representing access rights to all regions of address
    /// space for a ranged resource.
    pub fn create_ranged_root(
        kind: zx_rsrc_kind_t,
        name: &[u8],
    ) -> Result<(KernelHandle<Self>, zx_rights_t), Status> {
        lock!(let mut guard = ResourcesLock::lock());
        let storage = ResourceStorage::get();
        Self::create_ranged_root_locked(kind, name, storage, guard.as_mut().token_mut())
    }

    /// Creates a ranged root ResourceDispatcher object in a specific `ResourceStorage` instance.
    #[cfg(ktest)]
    pub(super) fn create_ranged_root_with_storage(
        kind: zx_rsrc_kind_t,
        name: &[u8],
        storage: &ResourceStorage,
    ) -> Result<(KernelHandle<Self>, zx_rights_t), Status> {
        lock!(let mut guard = ResourcesLock::lock());
        Self::create_ranged_root_locked(kind, name, storage, guard.as_mut().token_mut())
    }

    fn create_ranged_root_locked(
        kind: zx_rsrc_kind_t,
        name: &[u8],
        storage: &ResourceStorage,
        token: &mut LockToken<'_, ResourcesLock>,
    ) -> Result<(KernelHandle<Self>, zx_rights_t), Status> {
        if !is_valid_kind(kind) {
            return Err(Status::INVALID_ARGS);
        }

        // SAFETY: `ResourcesLock` is the singleton lock synchronizing `ResourceStorage`.
        if !unsafe { storage.guard_mu(token) }.rallocs()[kind as usize].has_region_pool() {
            return Err(Status::BAD_STATE);
        }

        let params = ResourceParams { kind, base: 0, size: 0, flags: 0, name };
        Self::create_handle(params, storage, token, None)
    }

    fn create_handle(
        params: ResourceParams<'_>,
        storage: &ResourceStorage,
        token: &mut LockToken<'_, ResourcesLock>,
        exclusive_region: Option<UniquePtr<Region>>,
    ) -> Result<(KernelHandle<Self>, zx_rights_t), Status> {
        let disp = Self::alloc_with_state(0, |_, _| {
            ResourceDispatcherState::init(params, ptr::from_ref(storage), exclusive_region)
        })?;
        let handle = KernelHandle::new(disp);

        // SAFETY: `ResourcesLock` is held via `token`, `handle` was freshly allocated via
        // `allocate_exposed`, is not linked in any list yet, and `destroy_deferred` unlinks it
        // under `ResourcesLock` before freeing.
        unsafe {
            storage
                .guard_mu_mut(token)
                .resource_list_mut()
                .push_back_raw(RefPtr::as_ptr(handle.dispatcher()).cast_mut());
        }

        Ok((handle, ZX_DEFAULT_RESOURCE_RIGHTS))
    }

    /// Initializes the bookkeeping allocator for a specified resource kind.
    pub fn initialize_allocator(
        kind: zx_rsrc_kind_t,
        base: u64,
        size: usize,
    ) -> Result<(), Status> {
        lock!(let mut guard = ResourcesLock::lock());
        let token = guard.as_mut().token_mut();
        let pool = get_region_pool(token)?;
        let storage = ResourceStorage::get();
        Self::initialize_allocator_locked(kind, base, size, storage, pool, token)
    }

    /// Initializes the allocator for a specified resource kind in a specific `ResourceStorage`.
    #[cfg(ktest)]
    pub(super) fn initialize_allocator_with_storage(
        kind: zx_rsrc_kind_t,
        base: u64,
        size: usize,
        storage: &ResourceStorage,
    ) -> Result<(), Status> {
        lock!(let mut guard = ResourcesLock::lock());
        let token = guard.as_mut().token_mut();
        let pool = get_region_pool(token)?;
        Self::initialize_allocator_locked(kind, base, size, storage, pool, token)
    }

    fn initialize_allocator_locked(
        kind: zx_rsrc_kind_t,
        base: u64,
        size: usize,
        storage: &ResourceStorage,
        pool: RefPtr<RegionPool>,
        token: &mut LockToken<'_, ResourcesLock>,
    ) -> Result<(), Status> {
        if !is_valid_kind(kind) || size == 0 {
            return Err(Status::INVALID_ARGS);
        }

        // SAFETY: `ResourcesLock` is the singleton lock synchronizing `ResourceStorage`.
        let storage_guard = unsafe { storage.guard_mu(token) };
        let allocator = &storage_guard.rallocs()[kind as usize];

        allocator.set_region_pool(pool)?;
        allocator.add_region(RegionSpan { base, size: size as u64 }, AllowOverlap::No)?;

        Ok(())
    }

    /// Returns whether this dispatcher represents a ranged root resource for `kind`.
    pub fn is_ranged_root(&self, kind: zx_rsrc_kind_t) -> bool {
        self.get_kind() == kind && self.get_base() == 0 && self.get_size() == 0
    }

    /// Returns the base address of this resource.
    pub fn get_base(&self) -> u64 {
        self.state().base
    }

    /// Returns the size of this resource.
    pub fn get_size(&self) -> usize {
        self.state().size
    }

    /// Returns the resource kind.
    pub fn get_kind(&self) -> zx_rsrc_kind_t {
        self.state().kind
    }

    /// Returns the resource flags.
    pub fn get_flags(&self) -> u32 {
        self.state().flags
    }

    /// Copies the resource name into `out_name`.
    pub fn get_name(&self, out_name: &mut [u8; ZX_MAX_NAME_LEN]) {
        self.state().get_name(out_name);
    }

    /// Returns the `zx_info_resource_t` diagnostics record.
    pub fn get_info(&self) -> zx_info_resource_t {
        let mut info = zx_info_resource_t {
            kind: self.get_kind(),
            flags: self.get_flags(),
            base: self.get_base(),
            size: self.get_size(),
            name: [0; ZX_MAX_NAME_LEN],
        };
        let mut name_buf = [0u8; ZX_MAX_NAME_LEN];
        self.get_name(&mut name_buf);
        info.name = name_buf;
        info
    }
}

/// Invokes `callback` for each active resource in storage.
#[cfg(console_enabled)]
fn for_each_resource_locked<F>(
    storage: &ResourceStorage,
    token: &LockToken<'_, ResourcesLock>,
    mut callback: F,
) -> Result<(), Status>
where
    F: FnMut(&ResourceDispatcher) -> Result<(), Status>,
{
    // SAFETY: `ResourcesLock` is the singleton lock synchronizing `ResourceStorage`.
    let storage_guard = unsafe { storage.guard_mu(token) };
    for disp in storage_guard.resource_list().iter() {
        callback(disp)?;
    }
    Ok(())
}

/// Prints the active resources list to the kernel console.
#[cfg(console_enabled)]
fn dump_resources() {
    lock!(let mut guard = ResourcesLock::lock());
    let token = guard.as_mut().token_mut();
    let storage = ResourceStorage::get();

    kprintln!("Resources in use:");
    kprintln!(
        "{:>32s}  \t{:>10s}  {:>8s}  \t{:<10s}  \t{:>8s}  {:<32s}",
        "name",
        "type",
        "flags",
        "koid",
        "size",
        "region"
    );
    kprintln!(concat!(
        "        ------------------------------------------------",
        "-------------------------------------------"
    ));

    for kind in 0..ZX_RSRC_KIND_COUNT {
        let _ = for_each_resource_locked(storage, token, |r| {
            if r.get_kind() != kind {
                return Ok(());
            }

            let mut name_buf = [0u8; ZX_MAX_NAME_LEN];
            r.get_name(&mut name_buf);
            let name_str = CStr::from_bytes_until_nul(&name_buf)
                .map(|c| c.to_str().unwrap_or(""))
                .unwrap_or("");

            let flag_str = if (r.get_flags() & ZX_RSRC_FLAG_EXCLUSIVE) != 0 { "x" } else { "" };

            if r.get_size() != 0 && r.get_kind() != ZX_RSRC_KIND_SYSTEM {
                if r.get_kind() == ZX_RSRC_KIND_MMIO {
                    let mut size_buf = [0u8; pretty::MAX_FORMAT_SIZE_LEN];
                    let size_str = pretty::format_size_rs(&mut size_buf, r.get_size());
                    kprintln!(
                        "{:>32s}  \t{:>10s}  {:>8s}  \t{:<#10x}  \t{:>8s}  [{:#x}, {:#x})",
                        name_str,
                        kind_to_string(r.get_kind()),
                        flag_str,
                        r.get_koid(),
                        size_str,
                        r.get_base(),
                        r.get_base() + r.get_size() as u64
                    );
                } else {
                    kprintln!(
                        "{:>32s}  \t{:>10s}  {:>8s}  \t{:<#10x}  \t{:>#8x}  [{:#x}, {:#x})",
                        name_str,
                        kind_to_string(r.get_kind()),
                        flag_str,
                        r.get_koid(),
                        r.get_size(),
                        r.get_base(),
                        r.get_base() + r.get_size() as u64
                    );
                }
            } else {
                kprintln!(
                    "{:>32s}  \t{:>10s}  {:>8s}  \t{:<#10x}  \t{:>8s}  {:<32s}",
                    name_str,
                    kind_to_string(r.get_kind()),
                    flag_str,
                    r.get_koid(),
                    "",
                    ""
                );
            }
            Ok(())
        });
    }
}

/// Prints available allocator regions to the kernel console.
#[cfg(console_enabled)]
fn dump_allocators() {
    lock!(let mut guard = ResourcesLock::lock());
    let token = guard.as_mut().token_mut();
    let storage = ResourceStorage::get();

    kprintln!("Available regions:");
    kprintln!("{:>32s}  \t{:>8s}  region", "type", "size");
    kprintln!(concat!(
        "        ------------------------------------------------",
        "-------------------------------------------"
    ));

    // SAFETY: `ResourcesLock` is the singleton lock synchronizing `ResourceStorage`.
    let storage_guard = unsafe { storage.guard_mu(token) };
    for &kind in &[ZX_RSRC_KIND_MMIO, ZX_RSRC_KIND_IRQ, ZX_RSRC_KIND_IOPORT] {
        storage_guard.rallocs()[kind as usize].walk_available_regions(|region| {
            if kind == ZX_RSRC_KIND_MMIO {
                let mut size_buf = [0u8; pretty::MAX_FORMAT_SIZE_LEN];
                let size_str = pretty::format_size_rs(&mut size_buf, region.size() as usize);
                kprintln!(
                    "{:>32s}  \t{:>8s}  [{:#x}, {:#x})",
                    kind_to_string(kind),
                    size_str,
                    region.base(),
                    region.base() + region.size()
                );
            } else {
                kprintln!(
                    "{:>32s}  \t{:>#8x}  [{:#x}, {:#x})",
                    kind_to_string(kind),
                    region.size(),
                    region.base(),
                    region.base() + region.size()
                );
            }
            true
        });
    }
}

/// # Safety
///
/// Nothing: `argv` is never dereferenced. The function is `unsafe` only to match the console
/// command signature.
#[cfg(console_enabled)]
unsafe extern "C" fn cmd_resource(
    _argc: core::ffi::c_int,
    _argv: *const crate::console::CmdArgs,
    _flags: u32,
) -> core::ffi::c_int {
    dump_resources();
    dump_allocators();
    1
}

#[cfg(console_enabled)]
crate::console::static_command!(
    CMD_RESOURCE,
    c"resource".as_ptr(),
    c"Inspect physical address space resource allocations".as_ptr(),
    cmd_resource,
    crate::console::CMD_AVAIL_NORMAL
);

/// Kernel unit tests for ResourceDispatcher.
#[cfg(ktest)]
#[unittest::suite(name = "resource_dispatcher_tests")]
mod tests {
    use super::{ResourceDispatcher, ResourceStorage};
    use pin_init::stack_pin_init;
    use zx_status::Status;
    use zx_types::{ZX_RSRC_FLAG_EXCLUSIVE, ZX_RSRC_KIND_IRQ, ZX_RSRC_KIND_MMIO};

    /// Tests creating resources on unconfigured allocators returns BAD_STATE.
    #[test]
    fn test_unconfigured_allocators() {
        stack_pin_init!(let storage = ResourceStorage::init());

        let res_mmio = ResourceDispatcher::create_with_storage(
            ZX_RSRC_KIND_MMIO,
            0,
            page::SIZE,
            0,
            b"",
            &storage,
        );
        unittest::expect_eq!(
            Status::result_into_raw(res_mmio.map(|_| ())),
            Status::BAD_STATE.into_raw()
        );

        let res_irq = ResourceDispatcher::create_with_storage(
            ZX_RSRC_KIND_IRQ,
            0,
            page::SIZE,
            0,
            b"",
            &storage,
        );
        unittest::expect_eq!(
            Status::result_into_raw(res_irq.map(|_| ())),
            Status::BAD_STATE.into_raw()
        );

        unittest::expect_eq!(storage.resource_count(), 0);
    }

    /// Tests allocator initialization and double-initialization.
    #[test]
    fn test_allocators_configured() {
        stack_pin_init!(let storage = ResourceStorage::init());

        unittest::expect_ok!(ResourceDispatcher::initialize_allocator_with_storage(
            ZX_RSRC_KIND_MMIO,
            0,
            usize::MAX - 1,
            &storage,
        ));

        // Ensure double initialization returns BAD_STATE
        let double_init = ResourceDispatcher::initialize_allocator_with_storage(
            ZX_RSRC_KIND_MMIO,
            0,
            u32::MAX as usize - 1,
            &storage,
        );
        unittest::expect_eq!(Status::result_into_raw(double_init), Status::BAD_STATE.into_raw());

        // IRQ allocator initializes successfully
        unittest::expect_ok!(ResourceDispatcher::initialize_allocator_with_storage(
            ZX_RSRC_KIND_IRQ,
            0,
            256,
            &storage,
        ));
    }

    /// Tests exclusive allocation preventing shared allocation on the same range.
    #[test]
    fn test_exclusive_then_shared() {
        stack_pin_init!(let storage = ResourceStorage::init());

        unittest::expect_ok!(ResourceDispatcher::initialize_allocator_with_storage(
            ZX_RSRC_KIND_MMIO,
            0,
            u32::MAX as usize - 1,
            &storage,
        ));

        let base = 0;
        let size = page::SIZE;

        // Creating exclusive resource succeeds
        let (_handle1, _) = ResourceDispatcher::create_with_storage(
            ZX_RSRC_KIND_MMIO,
            base,
            size,
            ZX_RSRC_FLAG_EXCLUSIVE,
            b"ets-disp1",
            &storage,
        )
        .expect("creating exclusive resource failed");
        unittest::expect_eq!(storage.resource_count(), 1);

        // Creating shared resource on the same range fails
        let res2 = ResourceDispatcher::create_with_storage(
            ZX_RSRC_KIND_MMIO,
            base,
            size,
            0,
            b"ets-disp2",
            &storage,
        );
        unittest::expect_eq!(
            Status::result_into_raw(res2.map(|_| ())),
            Status::NOT_FOUND.into_raw()
        );
        unittest::expect_eq!(storage.resource_count(), 1);
    }

    /// Tests shared allocation preventing exclusive allocation on the same range.
    #[test]
    fn test_shared_then_exclusive() {
        stack_pin_init!(let storage = ResourceStorage::init());

        unittest::expect_ok!(ResourceDispatcher::initialize_allocator_with_storage(
            ZX_RSRC_KIND_MMIO,
            0,
            u32::MAX as usize - 1,
            &storage,
        ));

        let base = 0;
        let size = page::SIZE;

        // Creating shared resource succeeds
        let (_handle1, _) = ResourceDispatcher::create_with_storage(
            ZX_RSRC_KIND_MMIO,
            base,
            size,
            0,
            b"ste-disp1",
            &storage,
        )
        .expect("creating shared resource failed");
        unittest::expect_eq!(storage.resource_count(), 1);

        // Creating exclusive resource on the same range fails
        let res2 = ResourceDispatcher::create_with_storage(
            ZX_RSRC_KIND_MMIO,
            base,
            size,
            ZX_RSRC_FLAG_EXCLUSIVE,
            b"ste-disp2",
            &storage,
        );
        unittest::expect_eq!(
            Status::result_into_raw(res2.map(|_| ())),
            Status::NOT_FOUND.into_raw()
        );
        unittest::expect_eq!(storage.resource_count(), 1);
    }

    /// Tests allocating outside or overlapping the end of allocator bounds.
    #[test]
    fn test_out_of_allocator_range() {
        stack_pin_init!(let storage = ResourceStorage::init());

        let size = page::SIZE * 16;
        unittest::expect_ok!(ResourceDispatcher::initialize_allocator_with_storage(
            ZX_RSRC_KIND_MMIO,
            0,
            size,
            &storage,
        ));

        // Overlap near the end
        let res1 = ResourceDispatcher::create_with_storage(
            ZX_RSRC_KIND_MMIO,
            (size - page::SIZE) as u64,
            page::SIZE * 2,
            0,
            b"ooar-disp1",
            &storage,
        );
        unittest::expect_eq!(
            Status::result_into_raw(res1.map(|_| ())),
            Status::NOT_FOUND.into_raw()
        );

        // Outside range entirely
        let res2 = ResourceDispatcher::create_with_storage(
            ZX_RSRC_KIND_MMIO,
            (size + size) as u64,
            size,
            0,
            b"ooar-disp2",
            &storage,
        );
        unittest::expect_eq!(
            Status::result_into_raw(res2.map(|_| ())),
            Status::NOT_FOUND.into_raw()
        );
    }

    /// Tests ranged root creation rules.
    #[test]
    fn test_create_root_ranged() {
        stack_pin_init!(let storage = ResourceStorage::init());

        unittest::expect_ok!(ResourceDispatcher::initialize_allocator_with_storage(
            ZX_RSRC_KIND_MMIO,
            0,
            u32::MAX as usize - 1,
            &storage,
        ));

        // Creating an invalid kind (out of bounds) should fail.
        let res_invalid = ResourceDispatcher::create_ranged_root_with_storage(
            super::ZX_RSRC_KIND_COUNT,
            b"crr-disp1",
            &storage,
        );
        unittest::expect_eq!(
            Status::result_into_raw(res_invalid.map(|_| ())),
            Status::INVALID_ARGS.into_raw()
        );

        // Creating a deprecated kind (3) should fail.
        let res_deprecated = ResourceDispatcher::create_ranged_root_with_storage(
            /*ZX_RSRC_KIND_ROOT*/ 3,
            b"crr-disp-dep",
            &storage,
        );
        unittest::expect_eq!(
            Status::result_into_raw(res_deprecated.map(|_| ())),
            Status::INVALID_ARGS.into_raw()
        );

        // Creating an MMIO ranged root succeeds
        let (_handle_mmio, _) = ResourceDispatcher::create_ranged_root_with_storage(
            ZX_RSRC_KIND_MMIO,
            b"crr-disp2",
            &storage,
        )
        .expect("creating ranged root failed");
        unittest::expect_eq!(storage.resource_count(), 1);
    }
}
