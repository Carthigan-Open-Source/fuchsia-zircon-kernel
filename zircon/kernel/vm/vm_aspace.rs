// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::arch_vm_aspace::{
    ARCH_MMU_FLAG_CACHE_MASK, ARCH_UNMAP_OPTION_ENLARGE, ARCH_UNMAP_OPTION_NONE, ArchAspaceFlags,
    ArchMmuFlags, ArchUnmapOptions, ArchVmAspace, NonTerminalAction, TerminalAction,
};
use super::attribution::{AttributionCounts, FractionalBytes};
use super::fault::flag as pf_flag;
use super::name::name_to_c_buf;
use super::page_source::MultiPageRequest;
use super::vm::vm_ktrace_duration;
use super::vm_address_region::{
    VmAddressRegion, VmAddressRegionOrMapping, VmAspaceGuard, VmEnumerator, flag as vmar_flag,
};
use super::vm_mapping::VmMapping;
use super::vm_object::VmObject;
use super::vm_object_paged::VmObjectPaged;
use super::vm_object_physical::VmObjectPhysical;
use crate::counters::define_kcounter;
use crate::crypto::Prng;
use crate::kconcurrent::clt_tag;
use crate::kernel::scheduler_state::ThreadStateKind;
use crate::kernel::thread::{ThreadLockGuard, ThreadPtr};
use crate::kernel::types::{PAddr, VAddr};
use crate::ksync_kernel::{TrackedCriticalMutex, TrackedMutex};
use crate::ktrace_rs::ArgValue;
use crate::userabi::vdso::VDso;
use crate::vm::pmm;
use ::page as kernel_page;
use core::cell::Cell;
use core::ffi::{CStr, c_char, c_void};
use core::hint;
use core::mem::{ManuallyDrop, MaybeUninit, align_of, offset_of, size_of};
use core::pin::Pin;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicI64, Ordering};
use debug::ltracef;
use fbl::{
    Canary, DoublyLinkedList, DoublyLinkedListContainable, DoublyLinkedListNode, HasRefCount,
    RefPtr,
};
use kprint::kprintln;
use ksync::{KCell, KMutex, LockClass, LockToken};
use lazy_init::{LazyInit, NoCheck};
use pin_init::{PinInit, pin_init, stack_pin_init};
use vm_aspace_bindings as bindings;
use vm_constants_rs as constants;
use zr::Opaque;
use zx_status::Status;
use zx_types::ZX_MAX_NAME_LEN;

const LOCAL_TRACE: u32 = 0;

define_kcounter!(
    VM_ASPACE_ACCESSED_HARVESTS_PERFORMED,
    "vm.aspace.accessed_harvest.performed",
    Sum
);
define_kcounter!(VM_ASPACE_ACCESSED_HARVESTS_SKIPPED, "vm.aspace.accessed_harvest.skipped", Sum);
define_kcounter!(VM_ASPACE_HIGH_PRIORITY, "vm.aspace.high_priority", Sum);
define_kcounter!(VM_ASPACE_LAST_FAULT_HIT, "vm.aspace.last_fault.hit", Sum);
define_kcounter!(VM_ASPACE_LAST_FAULT_MISS, "vm.aspace.last_fault.miss", Sum);

/// For region creation routines
pub mod vmm_flag {
    /// allocate at specific address
    pub const VALLOC_SPECIFIC: u32 = 1 << 0;

    /// commit memory up front (no demand paging)
    pub const COMMIT: u32 = 1 << 1;
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Type {
    User = 0,
    Kernel = 1,
    /// You probably do not want to use `LowKernel`. It is primarily used for SMP bootstrap
    /// to allow mappings of very low memory using the standard VMM subsystem.
    LowKernel = 2,
    /// Used to construct an address space representing hypervisor guest memory.
    GuestPhysical = 3,
}

zr::static_assert!(Type::User as u32 == bindings::VmAspace_Type::User.0 as u32);
zr::static_assert!(Type::Kernel as u32 == bindings::VmAspace_Type::Kernel.0 as u32);
zr::static_assert!(Type::LowKernel as u32 == bindings::VmAspace_Type::LowKernel.0 as u32);
zr::static_assert!(Type::GuestPhysical as u32 == bindings::VmAspace_Type::GuestPhysical.0 as u32);

#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareOpt {
    /// A normal independent address space initialized using [`ArchVmAspace::init`].
    None = 0,
    /// A restricted address space whose underlying [`ArchVmAspace`] will be initialized using
    /// `init_restricted`.
    Restricted = 1,
    /// A shared address space whose underlying [`ArchVmAspace`] will be initialized using
    /// `init_shared`.
    Shared = 2,
}

zr::static_assert!(ShareOpt::None as u32 == bindings::VmAspace_ShareOpt::None.0 as u32);
zr::static_assert!(ShareOpt::Restricted as u32 == bindings::VmAspace_ShareOpt::Restricted.0 as u32);
zr::static_assert!(ShareOpt::Shared as u32 == bindings::VmAspace_ShareOpt::Shared.0 as u32);

#[derive(Debug, Copy, Clone)]
pub struct VmAspaceLockClass;

ksync::declare_interned_string!(VM_ASPACE_LOCK_STRING_REG, "VmAspace::lock");

// SAFETY: The linker script defines the `rust_lock_classes` section for
// `LockClassRegistration` entries.
#[unsafe(link_section = "rust_lock_classes")]
#[used]
static VM_ASPACE_LOCK_REGISTRATION: ksync::LockClassRegistration =
    ksync::LockClassRegistration::with_flags(
        VM_ASPACE_LOCK_STRING_REG,
        <VmAspaceLockClass as LockClass>::FLAGS,
    );

impl LockClass for VmAspaceLockClass {
    const ID: *mut c_void = VM_ASPACE_LOCK_REGISTRATION.get();
    const FLAGS: ksync::LockFlags = TrackedCriticalMutex::LOCK_FLAGS;
}

#[derive(Debug, Copy, Clone)]
pub struct VmAspaceRegionLockClass;

ksync::declare_interned_string!(VM_ASPACE_REGION_LOCK_STRING_REG, "VmAspace::region_lock");

// SAFETY: The linker script defines the `rust_lock_classes` section for
// `LockClassRegistration` entries.
#[unsafe(link_section = "rust_lock_classes")]
#[used]
static VM_ASPACE_REGION_LOCK_REGISTRATION: ksync::LockClassRegistration =
    ksync::LockClassRegistration::with_flags(
        VM_ASPACE_REGION_LOCK_STRING_REG,
        <VmAspaceRegionLockClass as LockClass>::FLAGS,
    );

impl LockClass for VmAspaceRegionLockClass {
    const ID: *mut c_void = VM_ASPACE_REGION_LOCK_REGISTRATION.get();
    const FLAGS: ksync::LockFlags = TrackedCriticalMutex::LOCK_FLAGS;
}

pub type VmAspaceMutex = KMutex<VmAspaceLockClass, TrackedCriticalMutex>;

pub type VmAspaceRegionMutex = KMutex<VmAspaceRegionLockClass, TrackedCriticalMutex>;

/// A collection of memory usage counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VmUsage {
    /// A count of bytes covered by VmMapping ranges.
    pub mapped_bytes: usize,

    // For the fields below, a byte is considered committed if a VmMapping covers a range of a
    // VmObject that contains that byte's page, and the page has physical memory allocated to it.
    /// A count of committed bytes that are only mapped into this address space and are not shared
    /// between VMOs via copy-on-write.
    pub private_bytes: usize,

    /// A count of committed bytes that are mapped into this and at least one other address space,
    /// or are shared between VMOs via copy-on-write (even if the VMOs are both mapped into this
    /// address space).
    pub shared_bytes: usize,

    /// A number that estimates the fraction of shared_bytes that this address space is responsible
    /// for keeping alive.
    ///
    /// An estimate of:
    ///   For each shared, committed page:
    ///   share_factor = (number of VMOs sharing this page) *
    ///                  (number of address spaces mapping this page)
    ///   scaled_shared_bytes += kPageSize / share_factor
    ///
    /// This number is strictly smaller than shared_bytes.
    pub scaled_shared_bytes: FractionalBytes,
}

/// The magic of a `VmAspace`.
type VmAspaceCanary = Canary<{ fbl::magic(b"VMAS") }>;

::zr::static_assert_size_and_align!(
    VmAspaceCanary,
    constants::kVmAspaceCanarySize,
    constants::kVmAspaceCanaryAlign,
);

#[ksync::guarded]
#[repr(C)]
struct VmAspaceState {
    /// Primary lock that is used by all objects (VMARs and mappings) in the aspace hierarchy, and
    /// serializes most modifications. Holding this lock is not sufficient to perform allocations or
    /// deallocations (i.e. access the `subregions` field in VMARs and transition objects to/from
    /// `Alive`). For this the `region_lock` must also be held.
    #[mutex(VmAspaceLockClass)]
    lock: KMutex<TrackedCriticalMutex>,

    /// Keep a cache of the `VmMapping` of the last page fault that occurred. On a page fault this
    /// can be checked to see if it matches more quickly than walking the full vmar tree. A raw
    /// pointer is stored here since the `VmMapping` must be alive and in tree anyway and if it
    /// were a `RefPtr` we would not be able to handle being the one to drop the last ref and
    /// perform destruction.
    ///
    /// Safety invariant: Mappings that are stored here must be in the `Alive` state, implying that
    /// they are in the VMAR tree. It is then the responsibility of the `VmMapping` to remove itself
    /// from here should it transition out of `Alive`, and remove itself from the VMAR tree.
    #[guarded_by(lock)]
    last_fault: Option<NonNull<VmMapping>>,

    name: [u8; ZX_MAX_NAME_LEN],

    type_: Type,

    #[guarded_by(lock)]
    aspace_destroyed: bool,

    /// The number of page table reclamations attempted since last active. This is used since we
    /// need to perform pt reclamation twice in a row (once to clear accessed bits, another time to
    /// reclaim page tables) before the aspace is at a fixed point and we can actually stop
    /// performing the harvests. Is only ever updated to a maximum value of 2.
    pt_harvest_since_active: KCell<Cell<u8>, AspaceListLockClass>,

    aslr_config: bindings::VmAspace_AslrConfig,

    base: usize,

    size: usize,

    /// The high priority count is used to determine whether this aspace should perform page table
    /// reclamation, with any non-zero count completely disabling reclamation. This is an atomic so
    /// that it can be safely read outside the lock, however writes should occur inside the lock.
    high_priority_count: AtomicI64,

    /// root of virtual address space
    /// Access to this reference is guarded by `lock`.
    ///
    /// Not dropped with the state: `~VmAspace` releases it with `reset()` before
    /// `rust_vm_aspace_destruct`.
    #[guarded_by(lock)]
    root_vmar: ManuallyDrop<Option<RefPtr<VmAddressRegion>>>,

    #[pin]
    list_node: DoublyLinkedListNode<VmAspace>,

    /// Conceptually the `region_lock` represents the authority to manipulate the portions of the
    /// address space that are allocated. This is implemented by requiring both `lock` and
    /// `region_lock` to be held in order to modify the `subregions` list, or transition a
    /// vmar/mapping to/from the `Alive` state. As a consequence, holding either `lock` OR
    /// `region_lock` is sufficient to know that any presently `Alive` objects cannot change state,
    /// and that the `subregions` can be safely iterated.
    /// Where both must be held, the `region_lock` is to be acquired before `lock`.
    #[mutex(VmAspaceRegionLockClass)]
    region_lock: KMutex<TrackedCriticalMutex>,

    /// PRNG used by VMARs for address choices. The PRNG is thread safe and does not need to be
    /// guarded by the lock.
    #[pin]
    aslr_prng: Prng,

    /// Architecturally specific part of the aspace. This is internally locked and does not need to
    /// be guarded by `lock`.
    #[pin]
    arch_aspace: ArchVmAspace,

    /// Not dropped with the state: `~VmAspace` releases it with `reset()` before
    /// `rust_vm_aspace_destruct`.
    #[guarded_by(lock)]
    vdso_code_mapping: ManuallyDrop<Option<RefPtr<VmMapping>>>,
}

::zr::static_assert_size_and_align!(
    VmAspaceState,
    bindings::kVmAspaceStateSize,
    bindings::kVmAspaceStateAlign,
);
zr::static_assert!(size_of::<VmAspaceMutex>() == bindings::kVmAspaceStateLockSize);
zr::static_assert!(align_of::<VmAspaceMutex>() == bindings::kVmAspaceStateLockAlign);
zr::static_assert!(size_of::<VmAspaceRegionMutex>() == bindings::kVmAspaceStateLockSize);
zr::static_assert!(align_of::<VmAspaceRegionMutex>() == bindings::kVmAspaceStateLockAlign);
zr::static_assert!(offset_of!(VmAspaceState, lock) == bindings::kVmAspaceStateLockOffset);
zr::static_assert!(
    offset_of!(VmAspaceState, region_lock) == bindings::kVmAspaceStateRegionLockOffset
);
zr::static_assert!(offset_of!(VmAspaceState, aslr_prng) == bindings::kVmAspaceStateAslrPrngOffset);
zr::static_assert!(
    offset_of!(VmAspaceState, arch_aspace) == bindings::kVmAspaceStateArchAspaceOffset
);
zr::static_assert!(
    offset_of!(VmAspaceState, vdso_code_mapping) == bindings::kVmAspaceStateRustTailOffset
);

zr::static_assert!(size_of::<Option<RefPtr<VmMapping>>>() == size_of::<*const VmMapping>());
zr::static_assert!(align_of::<Option<RefPtr<VmMapping>>>() == align_of::<*const VmMapping>());

zr::static_assert!(
    size_of::<Option<RefPtr<VmAddressRegion>>>() == size_of::<*const VmAddressRegion>()
);
zr::static_assert!(
    align_of::<Option<RefPtr<VmAddressRegion>>>() == align_of::<*const VmAddressRegion>()
);

impl VmAspaceState {
    /// # Safety
    ///
    /// `base`, `size` and `arch_flags` define a valid address space configuration, and the
    /// `ArchVmAspace` lifecycle is upheld (`init*` before use, `destroy` before drop).
    unsafe fn new(
        base: usize,
        size: usize,
        type_: Type,
        aslr_config: bindings::VmAspace_AslrConfig,
        name: Option<&[u8]>,
        arch_flags: ArchAspaceFlags,
    ) -> impl PinInit<Self> {
        pin_init!(Self {
            aslr_prng <- Prng::new(&[]),
            // SAFETY: `base`, `size` and `arch_flags` define a valid address space configuration,
            // and the `ArchVmAspace` lifecycle is upheld.
            arch_aspace <- unsafe { ArchVmAspace::new(base, size, arch_flags) },
            lock <- KMutex::init(),
            region_lock <- KMutex::init(),
            base,
            size,
            type_,
            name: {
                let name = name.unwrap_or(b"unnamed");
                let len = name.len().min(ZX_MAX_NAME_LEN - 1);
                let mut buf = [0; ZX_MAX_NAME_LEN];
                buf[..len].copy_from_slice(&name[..len]);
                buf
            },
            aspace_destroyed: KCell::new(false),
            pt_harvest_since_active: KCell::new(Cell::new(0)),
            aslr_config,
            high_priority_count: AtomicI64::new(0),
            last_fault: KCell::new(None),
            root_vmar: KCell::new(ManuallyDrop::new(None)),
            list_node: DoublyLinkedListNode::new(),
            vdso_code_mapping: KCell::new(ManuallyDrop::new(None)),
        })
    }
}

#[repr(transparent)]
pub struct VmAspace {
    raw: Opaque<bindings::VmAspace>,
}

impl fbl::HasRefCount for VmAspace {
    #[inline]
    fn ref_count(&self) -> &fbl::RefCounted {
        // SAFETY: `cpp_vm_aspace_get_ref_counted` returns a valid pointer to the C++
        // `fbl::RefCounted` subobject of `VmAspace`.
        unsafe {
            &*(bindings::cpp_vm_aspace_get_ref_counted(self.as_ffi_ptr()).cast::<fbl::RefCounted>())
        }
    }
}

// SAFETY: `VmAspace` represents a C++ `fbl::RefCounted` object.
unsafe impl fbl::Recyclable for VmAspace {
    #[cold]
    #[inline(never)]
    unsafe fn recycle(ptr: NonNull<Self>) {
        // SAFETY: Caller attests to preconditions.
        unsafe {
            bindings::cpp_vm_aspace_free(ptr.as_ptr().cast());
        }
    }
}

// SAFETY: `VmAspace` is not tied to the thread that created it.
unsafe impl Send for VmAspace {}
// SAFETY: Mutable state of `VmAspace` is only accessed with the aspace lock, the region lock or
// the aspace list lock held, atomically, or through internally synchronized members.
unsafe impl Sync for VmAspace {}

/// Tag for the list of all aspaces.
struct AspaceListTag;

impl DoublyLinkedListContainable<VmAspace, AspaceListTag> for VmAspace {
    #[inline]
    fn get_node(&self) -> &DoublyLinkedListNode<VmAspace> {
        &self.state().list_node
    }
}

#[ksync::guarded]
struct AspaceList {
    #[mutex]
    lock: KMutex<TrackedMutex>,
    /// # Safety
    ///
    /// Every element points to a pinned `VmAspace` with an initialized arch aspace, which is erased
    /// from the list before its arch aspace is destroyed or it is freed.
    #[pin]
    #[guarded_by(lock)]
    list: DoublyLinkedList<NonNull<VmAspace>, AspaceListTag>,
}

// SAFETY: The list holds raw pointers to aspaces, and every access to it is serialized by `lock`.
unsafe impl Sync for AspaceList {}

/// Singleton list of all aspaces in the system.
///
/// # Safety
///
/// Initialized at `LK_INIT_LEVEL_EARLIEST`, before any aspace exists or the list is otherwise
/// used.
static ASPACES_LIST: LazyInit<AspaceList, NoCheck> = LazyInit::uninit();

impl AspaceList {
    #[inline]
    fn get() -> &'static Self {
        // SAFETY: `ASPACES_LIST` is initialized before the list is used.
        unsafe { ASPACES_LIST.get_unchecked() }
    }
}

fn initialize_aspaces_list(_level: init::LkInitLevel) {
    let init = pin_init!(AspaceList {
        lock <- KMutex::init(),
        list <- KCell::pin_init(DoublyLinkedList::new()),
    });
    // SAFETY: Single-threaded initialization during early boot, before any aspace exists or the
    // list is otherwise used.
    let Ok(()) = unsafe { Pin::static_ref(&ASPACES_LIST).init_pin(init) };
}

init::lk_init_hook!(vm_aspace_list_init, initialize_aspaces_list, init::LK_INIT_LEVEL_EARLIEST);

impl VmAspace {
    /// Creates an address space of the type specified in `type_` with name `name`.
    ///
    /// Although reference counted, the returned [`VmAspace`] must be explicitly destroyed via
    /// [`destroy`](Self::destroy).
    ///
    /// Returns `None` on failure (e.g. due to resource starvation).
    pub fn create(type_: Type, name: &[u8]) -> Option<RefPtr<VmAspace>> {
        let name_buf = name_to_c_buf(name);
        // SAFETY: `name_buf` is a NUL-terminated C string.
        unsafe {
            Self::import_from_raw_ptr(bindings::cpp_vm_aspace_create(
                bindings::VmAspace_Type(type_ as _),
                name_buf.as_ptr().cast(),
            ))
        }
    }

    pub(super) fn as_ffi_ptr(&self) -> *mut bindings::VmAspace {
        self.raw.get()
    }

    #[inline]
    fn state(&self) -> &VmAspaceState {
        // SAFETY: `self` points to a live `VmAspace`, whose state is initialized and not mutably
        // borrowed.
        unsafe { &*bindings::cpp_vm_aspace_state(self.as_ffi_ptr()).cast() }
    }

    #[inline]
    fn canary(&self) -> &VmAspaceCanary {
        // SAFETY: `self` points to a live `VmAspace`, whose canary is initialized and not mutably
        // borrowed.
        unsafe { &*bindings::cpp_vm_aspace_canary(self.as_ffi_ptr()).cast() }
    }

    /// # Safety
    ///
    /// `raw` must be null or a valid pointer to a `VmAspace` exported from C++ via
    /// `fbl::ExportToRawPtr` with an acquired reference count.
    unsafe fn import_from_raw_ptr(raw: *mut bindings::VmAspace) -> Option<RefPtr<Self>> {
        // SAFETY: The caller guarantees `raw` is null or points to a live `VmAspace` with an
        // acquired reference count.
        unsafe { RefPtr::try_from_raw(raw.cast::<Self>()) }
    }

    pub fn lock(&self) -> &VmAspaceMutex {
        &self.state().lock
    }

    pub fn region_lock(&self) -> &VmAspaceRegionMutex {
        &self.state().region_lock
    }

    /// Creates an address space of the type specified in `type_` with name `name`.
    ///
    /// The returned aspace will start at `base` and span `size`.
    ///
    /// If `share_opt` is [`ShareOpt::Shared`], we're creating a shared address space, and the
    /// underlying [`ArchVmAspace`] will be initialized using the
    /// [`init_shared`](ArchVmAspace::init_shared) method instead of the normal
    /// [`init`](ArchVmAspace::init) method.
    ///
    /// If `share_opt` is [`ShareOpt::Restricted`], we're creating a restricted address space, and
    /// the underlying [`ArchVmAspace`] will be initialized using the
    /// [`init_restricted`](ArchVmAspace::init_restricted) method.
    ///
    /// Although reference counted, the returned [`VmAspace`] must be explicitly destroyed via
    /// [`destroy`](Self::destroy).
    ///
    /// Returns `None` on failure (e.g. due to resource starvation).
    pub fn create_with_opts(
        base: usize,
        size: usize,
        type_: Type,
        name: &[u8],
        share_opt: ShareOpt,
    ) -> Option<RefPtr<VmAspace>> {
        let name_buf = name_to_c_buf(name);
        // SAFETY: `name_buf` is a NUL-terminated C string.
        unsafe {
            Self::import_from_raw_ptr(bindings::cpp_vm_aspace_create_with_opts(
                base,
                size,
                bindings::VmAspace_Type(type_ as _),
                name_buf.as_ptr().cast(),
                bindings::VmAspace_ShareOpt(share_opt as _),
            ))
        }
    }

    /// Creates a unified address space that consists of the given constituent address spaces.
    ///
    /// The passed in address spaces must meet the following criteria:
    /// 1. They must manage non-overlapping regions.
    /// 2. The shared [`VmAspace`] must have been created with the shared argument set to true.
    ///
    /// Although reference counted, the returned [`VmAspace`] must be explicitly destroyed via
    /// [`destroy`](Self::destroy). Note that it must be destroyed before the shared and
    /// restricted [`VmAspace`]s; destroying the constituent [`VmAspace`]s before destroying
    /// this one will trigger asserts.
    ///
    /// Returns `None` on failure (e.g. due to resource starvation).
    ///
    /// # Safety
    ///
    /// The caller must ensure that `shared` and `restricted` are valid pointers to address
    /// spaces initialized as shared and restricted respectively.
    pub unsafe fn create_unified(
        shared: *mut VmAspace,
        restricted: *mut VmAspace,
        name: &[u8],
    ) -> Option<RefPtr<VmAspace>> {
        let name_buf = name_to_c_buf(name);
        // SAFETY: `shared` and `restricted` point to live `VmAspace`s and `name_buf` is a
        // NUL-terminated C string.
        unsafe {
            Self::import_from_raw_ptr(bindings::cpp_vm_aspace_create_unified(
                shared.cast(),
                restricted.cast(),
                name_buf.as_ptr().cast(),
            ))
        }
    }

    /// Called once at boot to initialize the singleton kernel address space.
    ///
    /// # Safety
    ///
    /// Must be called at most once during single-threaded early boot before any other use of the
    /// kernel address space.
    pub unsafe fn kernel_aspace_init_pre_heap() {
        // SAFETY: The caller guarantees this is called once during single-threaded early boot.
        unsafe { bindings::cpp_vm_aspace_kernel_aspace_init_pre_heap() };
    }

    /// Destroys this address space.
    ///
    /// `destroy()` does not free this object, but rather allows it to be freed when the last
    /// retaining `RefPtr` is destroyed.
    pub fn destroy(&self) -> Result<(), Status> {
        // SAFETY: `self.as_ffi_ptr()` points to a live `VmAspace`.
        Status::ok(unsafe { bindings::cpp_vm_aspace_destroy(self.as_ffi_ptr()) })
    }

    pub fn base(&self) -> usize {
        self.state().base
    }

    pub fn size(&self) -> usize {
        self.state().size
    }

    pub fn name_ptr(&self) -> &CStr {
        // SAFETY: `name` holds a NUL within its bounds.
        unsafe { CStr::from_ptr(self.name_raw()) }
    }

    fn name_raw(&self) -> *const c_char {
        self.state().name.as_ptr().cast()
    }

    /// Returns a reference to the architecturally specific part of the address space
    /// (`ArchVmAspace`). This is internally locked and does not need to be guarded by the lock.
    pub fn arch_aspace(&self) -> &ArchVmAspace {
        &self.state().arch_aspace
    }

    pub fn is_user(&self) -> bool {
        self.state().type_ == Type::User
    }

    /// Returns whether this aspace is a guest physical address space.
    ///
    /// TODO(https://fxbug.dev/42054461): Rationalize usage of `is_user` and `is_guest_physical`.
    #[inline]
    pub(crate) fn is_guest_physical(&self) -> bool {
        self.state().type_ == Type::GuestPhysical
    }

    #[inline]
    pub(super) fn can_enlarge_arch_unmap(&self) -> bool {
        self.is_user() || self.is_guest_physical()
    }

    /// Encodes the idea that we can always unmap from user aspaces.
    pub(super) fn enlarge_arch_unmap(&self) -> ArchUnmapOptions {
        if self.can_enlarge_arch_unmap() {
            ARCH_UNMAP_OPTION_ENLARGE
        } else {
            ARCH_UNMAP_OPTION_NONE
        }
    }

    pub(super) fn last_fault_locked<'a>(
        &'a self,
        token: &'a LockToken<'_, VmAspaceLockClass>,
    ) -> Option<&'a VmMapping> {
        // SAFETY: The aspace lock is held.
        let last_fault = *unsafe { self.state().last_fault.get(token) };
        // SAFETY: The aspace lock is held for `'a`, so by the `last_fault` invariant `last_fault`
        // points to an `Alive` `VmMapping` in the VMAR tree that stays allocated for `'a`.
        // `VmMapping` is only accessed through shared references.
        last_fault.map(|last_fault| unsafe { last_fault.as_ref() })
    }

    pub(super) fn clear_last_fault_locked(&self, token: &mut LockToken<'_, VmAspaceLockClass>) {
        // SAFETY: The aspace lock is held.
        *unsafe { self.state().last_fault.get_mut(token) } = None;
    }

    pub(super) fn vdso_code_mapping_locked(
        &self,
        token: &LockToken<'_, VmAspaceLockClass>,
    ) -> *const VmMapping {
        // SAFETY: The aspace lock is held.
        unsafe { self.state().vdso_code_mapping.get(token) }
            .as_ref()
            .map_or(ptr::null(), RefPtr::as_ptr)
    }

    pub(super) fn set_vdso_code_mapping_locked(
        &self,
        token: &mut LockToken<'_, VmAspaceLockClass>,
        mapping: RefPtr<VmMapping>,
    ) {
        // SAFETY: The aspace lock is held.
        let vdso_code_mapping = &mut **unsafe { self.state().vdso_code_mapping.get_mut(token) };
        debug_assert!(vdso_code_mapping.is_none());
        *vdso_code_mapping = Some(mapping);
    }

    /// Helper function to test for collision with `vdso_code_mapping`.
    pub(super) fn intersects_vdso_code_locked(
        &self,
        token: &LockToken<'_, VmAspaceLockClass>,
        base: VAddr,
        size: usize,
    ) -> bool {
        let vdso_code_mapping = self.vdso_code_mapping_locked(token);
        if !vdso_code_mapping.is_null() {
            // SAFETY: `vdso_code_mapping` is non-null and kept alive by `self` while the aspace
            // lock (`token`) is held.
            let vdso_code_mapping = unsafe { &*vdso_code_mapping };
            return range_check::intersects_offset_len(
                vdso_code_mapping.base().0 as u64,
                vdso_code_mapping.size() as u64,
                base.0 as u64,
                size as u64,
            );
        }

        false
    }

    pub fn is_aslr_enabled(&self) -> bool {
        self.state().aslr_config.enabled
    }

    /// Expose the PRNG for ASLR to `VmAddressRegion`.
    #[inline]
    pub(crate) fn aslr_prng(&self) -> &Prng {
        debug_assert!(self.is_aslr_enabled());
        &self.state().aslr_prng
    }

    /// Providing entropy bits for ASLR.
    #[inline]
    pub(crate) fn aslr_entropy_bits(&self, compact: bool) -> u8 {
        let aslr_config = &self.state().aslr_config;
        if compact { aslr_config.compact_entropy_bits } else { aslr_config.entropy_bits }
    }

    /// Returns true if this address space has been destroyed.
    pub fn is_destroyed(&self) -> bool {
        ksync::lock!(let guard = self.state().lock_lock());
        *guard.aspace_destroyed()
    }

    /// Returns the singleton kernel address space.
    pub fn kernel_aspace() -> &'static VmAspace {
        // SAFETY: The kernel aspace is a live, static `VmAspace`.
        unsafe { &*(bindings::cpp_vm_aspace_kernel_aspace() as *const VmAspace) }
    }

    /// Gets the root VMAR (briefly acquires the aspace lock).
    ///
    /// May return `None` if the aspace has been destroyed or is not yet initialized.
    pub fn root_vmar(&self) -> Option<RefPtr<VmAddressRegion>> {
        ksync::lock!(let guard = self.lock().lock());
        self.root_vmar_locked(guard.token()).map(RefPtr::from_ref)
    }

    /// Returns the root address region while holding the aspace lock.
    pub fn root_vmar_locked<'a>(
        &'a self,
        token: &'a LockToken<'_, VmAspaceLockClass>,
    ) -> Option<&'a VmAddressRegion> {
        // SAFETY: The aspace lock is held.
        unsafe { self.state().root_vmar.get(token) }.as_deref()
    }

    /// Sets the per-thread address space pointer to this address space.
    ///
    /// # Safety
    ///
    /// `thread` points to a live `Thread` that has not started running, no chain lock transaction
    /// is active on this CPU, and while this aspace is assigned to the thread, it is statically
    /// allocated or a reference to it is held elsewhere.
    pub unsafe fn attach_to_thread(&self, thread: ThreadPtr) {
        self.canary().assert();
        let t = thread.as_raw();

        // Attach to thread is the one place where a different thread is allowed to
        // set a thread's address space.  This is only permitted because the thread
        // cannot be running yet.  Once the thread starts, only it will be allowed to
        // change its address space.
        // SAFETY: `t` is non-null and points to a valid `Thread` for as long as the guard lives,
        // this CPU is not in a chain lock transaction and none starts while the guard lives, and
        // the guard is a `ksync::lock!` local dropped on this CPU at the end of this function, with
        // nothing in between that can block.
        ksync::lock!(let mut guard = unsafe {
            ThreadLockGuard::lock(t, clt_tag!("VmAspace::AttachToThread"))
        });
        let mut proof = guard.as_mut().proof();

        // not prepared to handle setting a new address space or one on a running thread
        debug_assert!(proof.get_aspace_ref_locked().is_none());
        debug_assert!(proof.state() != ThreadStateKind::Running);

        // SAFETY: The thread has not started running. Until this aspace is replaced, or the thread
        // is destroyed or has context-switched for the last time, it is statically allocated or a
        // reference to it is held elsewhere.
        unsafe { proof.switch_aspace(self) };
    }

    /// Dumps information about this address space to the kernel console.
    pub fn dump(&self, verbose: bool) {
        ksync::lock!(let region_guard = self.region_lock().lock());
        ksync::lock!(let guard = self.lock().lock());
        self.dump_locked(region_guard.token(), guard.token(), verbose);
    }

    /// Dumps information about this address space while holding the region and aspace locks.
    fn dump_locked(
        &self,
        region_token: &LockToken<'_, VmAspaceRegionLockClass>,
        token: &LockToken<'_, VmAspaceLockClass>,
        verbose: bool,
    ) {
        self.canary().assert();
        kprintln!(
            "as {:p} [{:#x} {:#x}] sz {:#x} typ {:u} ref {:d} '{:cs}' destroyed {:d}",
            self,
            self.base(),
            self.base().wrapping_add(self.size()).wrapping_sub(1),
            self.size(),
            self.state().type_ as u32,
            self.ref_count().ref_count_debug(),
            self.name_raw(),
            // SAFETY: The aspace lock is held.
            *unsafe { self.state().aspace_destroyed.get(token) } as i32
        );

        // SAFETY: The aspace lock is held.
        if verbose && let Some(root_vmar) = unsafe { self.state().root_vmar.get(token) }.as_ref() {
            root_vmar.dump_locked(region_token, token, 1, verbose);
        }
    }

    /// Drops hardware page tables across all user address spaces.
    pub fn drop_all_user_page_tables() {
        ksync::lock!(let guard = AspaceList::get().lock_lock());

        for a in guard.list().forward_iter() {
            // SAFETY: `a` is in the aspace list, so its arch aspace is initialized and not
            // destroyed.
            unsafe { a.drop_user_page_tables() };
        }
    }

    /// Drops hardware page tables for this address space if it is a non-unified user address
    /// space.
    ///
    /// # Safety
    ///
    /// If this is a user aspace, its arch aspace is initialized and not destroyed.
    unsafe fn drop_user_page_tables(&self) {
        // Unified aspaces have a size of 0 and manage no mappings themselves.
        if !self.is_user() || self.size() == 0 {
            return;
        }
        ksync::lock!(let _guard = self.lock().lock());
        // SAFETY: The arch aspace is initialized, not destroyed, not unified (a unified aspace has
        // a size of 0) and was created with this aspace's range, so no large page extends past the
        // range. The range holds only user mappings, which no Rust reference points into and which
        // are faulted back in when accessed.
        let _ = unsafe {
            self.arch_aspace().unmap(
                self.base(),
                self.size() / kernel_page::SIZE,
                ARCH_UNMAP_OPTION_ENLARGE,
            )
        };
    }

    /// Dumps information about all address spaces in the system to the kernel console.
    pub fn dump_all_aspaces(verbose: bool) {
        ksync::lock!(let guard = AspaceList::get().lock_lock());

        for a in guard.list().forward_iter() {
            a.dump(verbose);
        }
    }

    /// Harvests all accessed information across all user mappings and updates any page age
    /// information for terminal mappings, and potentially harvests page tables depending on the
    /// passed in action.
    ///
    /// This requires holding the aspace list lock over the entire duration and
    /// whilst not a commonly used lock this function should still only be called infrequently to
    /// avoid monopolizing the lock.
    pub fn harvest_all_user_accessed_bits(
        non_terminal_action: NonTerminalAction,
        terminal_action: TerminalAction,
    ) {
        vm_ktrace_duration!(2, "VmAspace::HarvestAllUserAccessedBits");
        ksync::lock!(let guard = AspaceList::get().lock_lock());
        let token = guard.token();

        for a in guard.list().forward_iter() {
            if a.is_user() && a.size() > 0 {
                // Forbid PT reclamation and accessed bit harvesting on high priority aspaces.
                if a.is_high_memory_priority() {
                    continue;
                }
                let count = a.pt_harvest_since_active(token);
                // The arch_aspace is only destroyed in the VmAspace destructor *after* the aspace
                // is removed from the aspaces list. As we hold the aspace list lock we know that
                // this destructor has not completed, and so the arch_aspace has not been destroyed.
                // Even if the actual VmAspace has been destroyed, it is still completely safe to
                // walk to the hardware page tables, there just will not be anything there.
                // First we always check `accessed_since_last_check` (even if we could separately
                // infer that we have to do a harvest) in order to clear the state from it.
                let mut harvest = true;
                if a.arch_aspace().accessed_since_last_check(
                    terminal_action == TerminalAction::UpdateAgeAndHarvest,
                ) {
                    // The aspace has been accessed since some kind of harvest last happened, so we
                    // must do a new one. Reset our counter of how many pt reclamations we've done
                    // based on what kind scan this is.
                    if non_terminal_action == NonTerminalAction::FreeUnaccessed {
                        // This is set to one since we haven't yet performed the harvest, and so if
                        // next time the call to `accessed_since_last_check` returns false, then it
                        // will be true that one harvest has been done since last active.
                        // Alternatively, if next time `accessed_since_last_check` returns true,
                        // then we'll just re-set this back to 1 again.
                        count.set(1);
                    } else {
                        count.set(0);
                    }
                } else if non_terminal_action == NonTerminalAction::FreeUnaccessed
                    && count.get() < 2
                {
                    // The aspace hasn't been active, but we haven't yet performed two successive
                    // pt reclamations. Since the first pt reclamation only removes accessed
                    // information, the second is needed to actually do the reclamation.
                    count.set(count.get() + 1);
                } else {
                    // Either this is not a request to harvest pt information, or enough pt
                    // harvesting has been done, and so we can skip as the aspace should now be at
                    // a fixed point with no new information.
                    harvest = false;
                }
                if harvest {
                    // SAFETY: `a` is a user aspace with a nonzero size, so its arch aspace is
                    // initialized, not unified and covers only user mappings of PMM pages, whose
                    // unaccessed page tables may be freed. It is not destroyed while `a` is in the
                    // aspace list.
                    let result = unsafe {
                        a.arch_aspace().harvest_accessed(
                            a.base(),
                            a.size() / kernel_page::SIZE,
                            non_terminal_action,
                            terminal_action,
                        )
                    };
                    debug_assert!(result.is_ok());
                    VM_ASPACE_ACCESSED_HARVESTS_PERFORMED.add(1);
                } else {
                    VM_ASPACE_ACCESSED_HARVESTS_SKIPPED.add(1);
                }
            }
        }
    }

    fn pt_harvest_since_active<'a>(
        &'a self,
        token: &'a LockToken<'_, AspaceListLockClass>,
    ) -> &'a Cell<u8> {
        // SAFETY: `ASPACES_LIST` is the only `AspaceList`, so `token` is for its `lock`, the lock
        // that guards the field. That lock is an exclusive mutex, so while `token` is borrowed
        // only this thread holds it, and the returned `Cell`, which lives no longer than that
        // borrow, is accessed by no other thread.
        unsafe { self.state().pt_harvest_since_active.get(token) }
    }

    /// # Safety
    ///
    /// `self` is pinned, not in the aspace list and has an initialized arch aspace, and is erased
    /// from the list before its arch aspace is destroyed or it is freed.
    unsafe fn aspaces_list_push_back(&self) {
        ksync::lock!(let mut guard = AspaceList::get().lock_lock());
        // SAFETY: `self` is not in any list, as its node is only used for the aspace list. It is
        // pinned, has an initialized arch aspace, and is erased from the list before its arch
        // aspace is destroyed or it is freed.
        unsafe { guard.as_mut().list_mut().push_back_raw(NonNull::from(self)) };
    }

    /// # Safety
    ///
    /// `self` is pinned, not in the aspace list and has an initialized arch aspace, and is erased
    /// from the list before its arch aspace is destroyed or it is freed.
    unsafe fn aspaces_list_push_front(&self) {
        ksync::lock!(let mut guard = AspaceList::get().lock_lock());
        // SAFETY: `self` is not in any list, as its node is only used for the aspace list. It is
        // pinned, has an initialized arch aspace, and is erased from the list before its arch
        // aspace is destroyed or it is freed.
        unsafe { guard.as_mut().list_mut().push_front_raw(NonNull::from(self)) };
    }

    fn aspaces_list_erase(&self) {
        ksync::lock!(let mut guard = AspaceList::get().lock_lock());
        if self.get_node().in_container() {
            // SAFETY: `self` is in the aspace list, the only list its node is used for.
            unsafe { guard.as_mut().list_mut().erase(self) };
        }
    }

    /// Generates a soft fault against this address space.
    ///
    /// This is similar to `page_fault` except:
    /// * This address space may not currently be active and this does not have to be called from
    ///   the hardware exception handler.
    /// * May be invoked spuriously in situations where the hardware mappings would have prevented a
    ///   real `page_fault` from occurring.
    ///
    /// May block on page requests and must be called without locks held.
    ///
    /// # Safety
    ///
    /// If `flags` contains [`fault::flag::ACCESS`](super::fault::flag::ACCESS), the arch aspace is
    /// initialized and this aspace is not unified. Otherwise the calling thread holds no
    /// `VmObject` lock, and this is a user or guest-physical aspace.
    pub unsafe fn soft_fault(&self, va: usize, flags: u32) -> Result<(), Status> {
        // With the current implementation we can just reuse the internal `page_fault` mechanism.
        // SAFETY: If `flags` contains `pf_flag::ACCESS`, the arch aspace is initialized and this
        // aspace is not unified. Otherwise the calling thread holds no `VmObject` lock, and this is
        // a user or guest-physical aspace.
        unsafe { self.page_fault(va, flags | pf_flag::SW_FAULT) }
    }

    /// Similar to `soft_fault`, but additionally takes a length indicating that the range of
    /// `[va, va+len)` is expected to be accessed with `flags` after resolving this fault. The
    /// address space can take this range as a hint to attempt to preemptively avoid future faults.
    ///
    /// There are no alignment restrictions on `va` or `len`, although it is assumed that `len` is
    /// greater than zero.
    ///
    /// # Safety
    ///
    /// If `flags` contains [`fault::flag::ACCESS`](super::fault::flag::ACCESS), the arch aspace is
    /// initialized and this aspace is not unified. Otherwise the calling thread holds no
    /// `VmObject` lock, and this is a user or guest-physical aspace.
    pub unsafe fn soft_fault_in_range(
        &self,
        va: usize,
        flags: u32,
        len: usize,
    ) -> Result<(), Status> {
        // If the fault was actually an access fault, handle that and return.
        if flags & pf_flag::ACCESS != 0 {
            // Assert that the translation bit is not set.
            debug_assert!((flags & pf_flag::NOT_PRESENT) == 0);
            // SAFETY: The arch aspace is initialized and this aspace is not unified.
            return unsafe { self.accessed_fault(va) };
        }

        vm_ktrace_duration!(
            2,
            "VmAspace::SoftFaultInRange",
            "va" => va as u64,
            "flags" => flags,
            "len" => len as u64
        );

        debug_assert!(len > 0);
        let (range_end, overflow) = len.wrapping_sub(1).overflowing_add(va);
        if overflow {
            hint::cold_path();
            return Err(Status::OUT_OF_RANGE);
        }
        debug_assert!(va <= range_end);

        let va_page_base = kernel_page::round_down(va);
        let last_page_base = kernel_page::round_down(range_end);
        let extra_pages = last_page_base.wrapping_sub(va_page_base) / kernel_page::SIZE;
        // SAFETY: The calling thread holds no `VmObject` lock, `va_page_base` is page-aligned and
        // `extra_pages` is less than `usize::MAX`. This is a user or guest-physical aspace.
        unsafe { self.page_fault_internal(va_page_base, flags, extra_pages) }
    }

    /// Generates an accessed flag fault against this address space.
    ///
    /// This is a specialized version of `soft_fault` that will only resolve a potential missing
    /// access flag and nothing else.
    ///
    /// # Safety
    ///
    /// The arch aspace is initialized and this aspace is not unified.
    pub unsafe fn accessed_fault(&self, va: usize) -> Result<(), Status> {
        vm_ktrace_duration!(2, "VmAspace::AccessedFault", "va" => ArgValue::Pointer(va));
        // There are no permissions etc associated with accessed bits so we can skip any vmar
        // walking and just let the hardware aspace walk for the virtual address.
        let va = kernel_page::round_down(va);
        // SAFETY: The arch aspace is initialized and not unified. `destroy` is not called
        // concurrently: only the `VmAspace` destructor calls it, and `self` is live.
        unsafe { self.arch_aspace().mark_accessed(va, 1) }
    }

    /// Page fault routine.
    ///
    /// Should only be called by the hypervisor or by `Thread::Current::Fault`.
    ///
    /// # Safety
    ///
    /// If `flags` contains [`fault::flag::ACCESS`](super::fault::flag::ACCESS), the arch aspace is
    /// initialized and this aspace is not unified. Otherwise the calling thread holds no
    /// `VmObject` lock, and this is a user or guest-physical aspace.
    pub unsafe fn page_fault(&self, mut va: usize, flags: u32) -> Result<(), Status> {
        // If the fault was actually an access fault, handle that and return.
        if flags & pf_flag::ACCESS != 0 {
            // Assert that the translation bit is not set.
            debug_assert!((flags & pf_flag::NOT_PRESENT) == 0);
            // SAFETY: The arch aspace is initialized and this aspace is not unified.
            return unsafe { self.accessed_fault(va) };
        }

        vm_ktrace_duration!(2, "VmAspace::PageFault", "va" => va as u64, "flags" => flags);

        // With the original va logged in the traces can now convert to a page aligned address
        // suitable for passing to `page_fault_internal`.
        va = kernel_page::round_down(va);

        // SAFETY: The calling thread holds no `VmObject` lock, `va` is page-aligned and
        // `additional_pages` is 0. This is a user or guest-physical aspace.
        unsafe { self.page_fault_internal(va, flags, 0) }
    }

    /// Internal helper for resolving page faults. Takes an aligned va.
    ///
    /// # Safety
    ///
    /// The calling thread holds no `VmObject` lock, `va` is page-aligned and `additional_pages` is
    /// less than `usize::MAX`. This is a user or guest-physical aspace.
    #[inline(never)]
    unsafe fn page_fault_internal(
        &self,
        mut va: usize,
        mut flags: u32,
        mut additional_pages: usize,
    ) -> Result<(), Status> {
        // As page fault resolution may take arbitrary locks and wait on page requests, ensure our
        // caller is not holding any locks.
        lockdep::assert_no_locks_held();

        self.canary().assert();
        debug_assert!((flags & pf_flag::ACCESS) == 0);
        if self.is_guest_physical() {
            flags &= !pf_flag::USER;
            flags |= pf_flag::GUEST;
        }

        stack_pin_init!(let page_request = MultiPageRequest::new());
        loop {
            let locked = {
                ksync::lock!(let mut guard = self.lock().lock());
                let token = guard.token();
                // SAFETY: The aspace lock is held.
                debug_assert!(!*unsafe { self.state().aspace_destroyed.get(token) });
                // First check if we're faulting on the same mapping as last time to short-circuit
                // the vmar walk.
                let last_fault = match self.last_fault_locked(token) {
                    Some(last_fault) if last_fault.is_in_range(VAddr(va), 1) => {
                        VM_ASPACE_LAST_FAULT_HIT.add(1);
                        Some((last_fault, token))
                    }
                    _ => {
                        hint::cold_path();
                        VM_ASPACE_LAST_FAULT_MISS.add(1);
                        let root_vmar =
                            self.root_vmar_locked(guard.token()).expect("root vmar is null");
                        // Stash the mapping we found as the most recent fault. As we just found
                        // this mapping in the VMAR tree we know it's in the `Alive` state (or is
                        // null), satisfying that requirement that allows us to record this as a raw
                        // pointer.
                        let found_mapping = root_vmar
                            .find_mapping_locked(guard.token(), VAddr(va))
                            .map(NonNull::from);
                        // SAFETY: The aspace lock is held.
                        *unsafe { self.state().last_fault.get_mut(guard.as_mut().token_mut()) } =
                            found_mapping;
                        let token = guard.token();
                        self.last_fault_locked(token).map(|mapping| (mapping, token))
                    }
                };
                last_fault.map(|(last_fault, token)| {
                    let object = last_fault.vmo_locked(token).expect("mapping has no object");
                    (object, RefPtr::from_ref(last_fault))
                })
            };
            let Some((object, mapping)) = locked else {
                hint::cold_path();
                return Err(Status::NOT_FOUND);
            };

            // SAFETY: `object` is the mapping's object, or was until the mapping's object was
            // reset, and the object lock is not held. `va` is page-aligned and within the mapping,
            // `additional_pages` is less than `usize::MAX`, and `page_request` does not hold an
            // active request. The mapping's aspace, `self`, is a user or guest-physical aspace.
            let (status, mapped) = unsafe {
                mapping.page_fault(
                    VAddr(va),
                    flags,
                    additional_pages,
                    &object,
                    page_request.as_ref(),
                )
            };
            if status == Err(Status::SHOULD_WAIT) {
                hint::cold_path();
                // If the page fault originated in kernel mode (usercopy), we cannot safely suspend
                // the thread without potential data loss. See https://fxbug.dev/42084841 for
                // details.
                let suspendable = flags & pf_flag::USER != 0;
                let st = page_request.as_ref().wait(suspendable);
                if let Err(st) = st {
                    hint::cold_path();
                    if st == Status::TIMED_OUT {
                        self.dump_root_vmar_after_timeout();
                    }
                    return Err(st);
                }
                // Before retrying the page fault, take into account how many pages got mapped on
                // the previous attempt (if any).
                if mapped > 0 {
                    va += kernel_page::SIZE * mapped as usize;
                    // For mapped to be non-zero and we were able to have an error then we must have
                    // requested a non-zero amount of additional pages, and not all of them were
                    // able to be mapped.
                    debug_assert!(mapped as usize <= additional_pages);
                    additional_pages -= mapped as usize;
                }
            }
            // Need to retry the fault if we had to wait on a page request, or if our previous
            // attempt at resolving the fault raced with the mapping being deleted.
            if !(status == Err(Status::SHOULD_WAIT) || status == Err(Status::UNAVAILABLE)) {
                return status;
            }
            hint::cold_path();
        }
    }

    /// Dumps the root VMAR after a page request timed out. Outlined and marked cold so its two lock
    /// guards stay out of `page_fault_internal`'s frame.
    #[cold]
    #[inline(never)]
    fn dump_root_vmar_after_timeout(&self) {
        ksync::lock!(let region_guard = self.region_lock().lock());
        ksync::lock!(let guard = self.lock().lock());
        let root_vmar = self.root_vmar_locked(guard.token()).expect("root vmar is null");
        root_vmar.dump_locked(region_guard.token(), guard.token(), 0, false);
    }

    /// Legacy function to assist in the transition to VMARs.
    ///
    /// Assumes a flat VMAR structure in which all VMOs are mapped as children of the root.
    /// Will assert if used on user address spaces.
    ///
    /// # Safety
    ///
    /// The cache policy in `arch_mmu_flags` is appropriate for all mappings of
    /// `[paddr, paddr + size)` with `size` rounded up to a whole number of pages. Creating a
    /// mapping with the specified range and flags is sound.
    #[expect(clippy::too_many_arguments)]
    pub unsafe fn alloc_physical(
        &self,
        name: &[u8],
        size: usize,
        specific: Option<usize>,
        align_pow2: u8,
        paddr: PAddr,
        mut vmm_flags: u32,
        mut arch_mmu_flags: ArchMmuFlags,
    ) -> Result<usize, Status> {
        self.canary().assert();
        ltracef!(
            "aspace {:p} name '{}' size {:#x} ptr {:p} paddr {:#x} vmm_flags 0x{:x} \
             arch_mmu_flags 0x{:x}\n",
            self,
            zr::from_utf8_lossy(name),
            size,
            ptr::without_provenance::<c_void>(specific.unwrap_or(0)),
            paddr.0,
            vmm_flags,
            arch_mmu_flags
        );

        debug_assert!(kernel_page::is_aligned(paddr.0));

        if size == 0 {
            return Ok(0);
        }
        if !kernel_page::is_aligned(paddr.0) {
            return Err(Status::INVALID_ARGS);
        }

        let size = kernel_page::round_up(size);

        // create a vm object to back it
        let vmo = VmObjectPhysical::create(paddr, size)?;
        let _ = vmo.set_name(name);

        // force it to be mapped up front
        // TODO: add new flag to precisely mean pre-map
        vmm_flags |= vmm_flag::COMMIT;

        // Apply the cache policy
        // SAFETY: The cache policy is appropriate for all future mappings of `vmo`.
        if unsafe { vmo.set_mapping_cache_policy(arch_mmu_flags & ARCH_MMU_FLAG_CACHE_MASK) }
            .is_err()
        {
            return Err(Status::INVALID_ARGS);
        }

        arch_mmu_flags &= !ARCH_MMU_FLAG_CACHE_MASK;
        // SAFETY: Creating a mapping with the specified range and flags is sound.
        unsafe {
            self.map_object_internal_impl(
                VmObjectPhysical::into_vm_object(vmo),
                name,
                0,
                size,
                specific,
                align_pow2,
                vmm_flags,
                arch_mmu_flags,
            )
        }
    }

    /// Legacy function to assist in the transition to VMARs.
    ///
    /// Assumes a flat VMAR structure in which all VMOs are mapped as children of the root.
    /// Will assert if used on user address spaces.
    ///
    /// # Safety
    ///
    /// Creating a mapping with the specified range and flags is sound.
    pub unsafe fn alloc_contiguous(
        &self,
        name: &[u8],
        size: usize,
        specific: Option<usize>,
        align_pow2: u8,
        vmm_flags: u32,
        arch_mmu_flags: ArchMmuFlags,
    ) -> Result<usize, Status> {
        self.canary().assert();
        ltracef!(
            "aspace {:p} name '{}' size 0x{:x} ptr {:p} align {} vmm_flags 0x{:x} \
             arch_mmu_flags 0x{:x}\n",
            self,
            zr::from_utf8_lossy(name),
            size,
            ptr::without_provenance::<c_void>(specific.unwrap_or(0)),
            align_pow2,
            vmm_flags,
            arch_mmu_flags
        );

        let size = kernel_page::round_up(size);
        if size == 0 {
            return Err(Status::INVALID_ARGS);
        }

        // test for invalid flags
        if vmm_flags & vmm_flag::COMMIT == 0 {
            return Err(Status::INVALID_ARGS);
        }

        // create a vm object to back it
        let vmo = VmObjectPaged::create_contiguous(pmm::ALLOC_FLAG_ANY, size as u64, align_pow2)?;
        let _ = vmo.set_name(name);

        // SAFETY: Creating a mapping with the specified range and flags is sound.
        unsafe {
            self.map_object_internal_impl(
                VmObjectPaged::into_vm_object(vmo),
                name,
                0,
                size,
                specific,
                align_pow2,
                vmm_flags,
                arch_mmu_flags,
            )
        }
    }

    /// Legacy function to assist in the transition to VMARs.
    ///
    /// Assumes a flat VMAR structure in which all VMOs are mapped as children of the root.
    /// Will assert if used on user address spaces.
    ///
    /// # Safety
    ///
    /// `va` is in a mapping of the root VMAR whose whole VMO range is pinned by a pin the caller
    /// owns, and nothing uses that mapping any more.
    pub unsafe fn free_region(&self, va: usize) -> Result<(), Status> {
        debug_assert!(!self.is_user());

        let Some(root_vmar) = self.root_vmar() else {
            return Err(Status::NOT_FOUND);
        };
        let Some(r) = root_vmar.find_region(VAddr(va)) else {
            return Err(Status::NOT_FOUND);
        };

        let Some(mapping) = r.as_vm_mapping_ptr() else {
            return Err(Status::BAD_STATE);
        };
        // Cache the VMO information for this mapping so that we can unpin. We must destroy the
        // mapping first though, otherwise we would be unpinning a live mapping.
        let vmo = mapping.vmo();
        let vmo_offset = mapping.object_offset();
        let unpin_size = mapping.size() as u64;
        let status = mapping.destroy();
        vmo.expect("mapping has no vmo").unpin(vmo_offset, unpin_size);
        status
    }

    /// Convenience method for traversing the tree of VMARs to find the deepest
    /// VMAR in the tree that includes `va`.
    ///
    /// Returns `None` if the aspace has been destroyed or is not yet initialized.
    pub fn find_region(&self, va: usize) -> Option<RefPtr<VmAddressRegionOrMapping>> {
        let mut vmar = self.root_vmar()?;
        loop {
            let Some(next) = vmar.find_region(VAddr(va)) else {
                return Some(VmAddressRegion::into_region_or_mapping(vmar));
            };

            if next.is_mapping() {
                return Some(next);
            }

            vmar = VmAddressRegionOrMapping::into_vm_address_region(next)
                .expect("region is not a vmar");
        }
    }

    /// Internal use function for mapping VMOs.  Do not use.  This is exposed in
    /// the public API purely for tests.
    ///
    /// # Safety
    ///
    /// The caller must ensure that creating a mapping with the specified range and flags is sound.
    #[expect(clippy::too_many_arguments)]
    pub unsafe fn map_object_internal(
        &self,
        vmo: RefPtr<VmObject>,
        name: &[u8],
        offset: u64,
        size: usize,
        align_pow2: u8,
        vmm_flags: u32,
        arch_mmu_flags: ArchMmuFlags,
    ) -> Result<*mut c_void, Status> {
        // SAFETY: Creating a mapping with the specified range and flags is sound.
        unsafe {
            self.map_object_internal_impl(
                vmo,
                name,
                offset,
                size,
                None,
                align_pow2,
                vmm_flags,
                arch_mmu_flags,
            )
        }
        .map(ptr::with_exposed_provenance_mut)
    }

    /// Internal implementation for mapping a VMO into this address space.
    ///
    /// # Safety
    ///
    /// Creating a mapping with the specified range and flags is sound.
    #[expect(clippy::too_many_arguments)]
    unsafe fn map_object_internal_impl(
        &self,
        vmo: RefPtr<VmObject>,
        name: &[u8],
        offset: u64,
        size: usize,
        specific: Option<usize>,
        align_pow2: u8,
        vmm_flags: u32,
        arch_mmu_flags: ArchMmuFlags,
    ) -> Result<usize, Status> {
        self.canary().assert();
        ltracef!(
            "aspace {:p} name '{}' vmo {:p}, offset {:#x} size {:#x} ptr {:p} align {} vmm_flags \
             {:#x} arch_mmu_flags {:#x}\n",
            self,
            zr::from_utf8_lossy(name),
            RefPtr::as_ptr(&vmo),
            offset,
            size,
            ptr::without_provenance::<c_void>(specific.unwrap_or(0)),
            align_pow2,
            vmm_flags,
            arch_mmu_flags
        );

        debug_assert!(!self.is_user());

        let size = kernel_page::round_up(size);
        if size == 0 {
            return Err(Status::INVALID_ARGS);
        }
        if !kernel_page::is_aligned(offset as usize) {
            return Err(Status::INVALID_ARGS);
        }

        let mut vmar_offset: usize = 0;
        // if they're asking for a specific spot or starting address, copy the address
        if vmm_flags & vmm_flag::VALLOC_SPECIFIC != 0 {
            // can't ask for a specific spot and then not provide one
            let Some(addr) = specific else {
                return Err(Status::INVALID_ARGS);
            };
            vmar_offset = addr;

            // check that it's page aligned
            if !kernel_page::is_aligned(vmar_offset) || vmar_offset < self.base() {
                return Err(Status::INVALID_ARGS);
            }

            vmar_offset -= self.base();
        }

        let mut vmar_flags = 0;
        if vmm_flags & vmm_flag::VALLOC_SPECIFIC != 0 {
            vmar_flags |= vmar_flag::SPECIFIC;
        }

        // Create the mappings with all of the CAN_* RWX flags, so that
        // `protect()` can transition them arbitrarily.  This is not desirable for the
        // long-term.
        vmar_flags |= vmar_flag::CAN_RWX_FLAGS;

        // TODO: Enforce all callers to be passing `vmm_flag::COMMIT`.
        vmo.commit_range_pinned(offset, size as u64, true)?;

        // allocate a region and put it in the aspace list
        let r = self.root_vmar().expect("root vmar is null").create_vm_mapping_no_overwrite(
            vmar_offset,
            size,
            align_pow2,
            vmar_flags,
            vmo,
            offset,
            arch_mmu_flags,
        )?;

        // if we're committing it, map the region now
        // TODO: Enforce all callers to be passing `vmm_flag::COMMIT`.
        if vmm_flags & vmm_flag::COMMIT != 0 {
            r.mapping.map_range(0, size, true, false)?;
        }

        // return the vaddr
        Ok(r.base)
    }

    /// Returns the vDSO base address for this address space.
    pub fn vdso_base_address(&self) -> usize {
        ksync::lock!(let guard = self.state().lock_lock());
        guard.vdso_code_mapping().as_ref().map_or(0, |m| VDso::base_address(m, guard.token()))
    }

    /// Returns the vDSO code address for this address space.
    pub fn vdso_code_address(&self) -> usize {
        ksync::lock!(let guard = self.state().lock_lock());
        guard.vdso_code_mapping().as_ref().map_or(0, |m| m.base().0)
    }

    /// Counts memory usage under the VmAspace.
    pub fn get_memory_usage(&self) -> Result<VmUsage, Status> {
        let mut vc = VmCounter::default();
        let root_vmar = self.root_vmar().ok_or(Status::INTERNAL)?;
        if root_vmar.enumerate_children(&mut vc).is_err() {
            return Err(Status::INTERNAL);
        }
        Ok(vc.usage)
    }

    /// Returns whether this address space is currently set to be a high memory priority.
    pub fn is_high_memory_priority(&self) -> bool {
        // Relaxed ordering is sufficient because this counter is only used as a standalone
        // heuristic and does not synchronize access to any other state.
        let val = self.state().high_priority_count.load(Ordering::Relaxed);
        debug_assert!(val >= 0);
        val != 0
    }

    /// Increments or decrements the priority count of this aspace. The high priority count is used
    /// to control active page table reclamation, and applies to the whole aspace. The count is
    /// never allowed to go negative and so callers must only subtract what they have already added.
    /// Further, callers are required to remove any additions before the aspace is destroyed.
    #[inline(always)]
    pub(super) fn change_high_priority_count_locked(
        &self,
        token: &mut LockToken<'_, VmAspaceLockClass>,
        delta: i64,
    ) {
        // SAFETY: The aspace lock is held.
        debug_assert!(!*unsafe { self.state().aspace_destroyed.get(token) });
        self.change_high_priority_count(delta);
    }

    #[inline(never)]
    fn change_high_priority_count(&self, delta: i64) {
        let old = self.state().high_priority_count.fetch_add(delta, Ordering::SeqCst);
        if old == 0 {
            VM_ASPACE_HIGH_PRIORITY.add(1);
        } else if delta + old == 0 {
            VM_ASPACE_HIGH_PRIORITY.add(-1);
        }
        debug_assert!(delta + old >= 0);
    }

    /// Finds the memory mapping for `vaddr` in this address space.
    pub fn find_mapping(&self, vaddr: usize) -> Option<RefPtr<VmMapping>> {
        VmAddressRegionOrMapping::into_vm_mapping(self.find_region(vaddr)?)
    }
}

/// Counts memory usage under a VmAspace.
#[derive(Default)]
struct VmCounter {
    usage: VmUsage,
}

impl VmEnumerator for VmCounter {
    fn on_vm_mapping(
        &mut self,
        map: &VmMapping,
        _vmar: &VmAddressRegion,
        _depth: u32,
        mut guard: Pin<&mut VmAspaceGuard<'_>>,
    ) -> Status {
        let map_size = map.size();
        let object_offset = map.object_offset();
        let vmo: RefPtr<VmObject> =
            map.vmo_locked(guard.token()).expect("mapping in aspace must have a VMO");

        let usage = &mut self.usage;
        guard.as_mut().call_unlocked(|| {
            usage.mapped_bytes += map_size;

            let counts: AttributionCounts =
                vmo.get_attributed_memory_in_range(object_offset, map_size as u64);
            let share_count = vmo.share_count();
            // Portions of the VMO itself may have sharing via copy-on-write and so, regardless of
            // how many aspaces it is mapped into (represented by share_count), it may have a mix of
            // reported private and non private bytes. At this point we can only perform
            // approximations as we only have an aggregate VMO aspace sharing factor, and aggregate
            // counts, with no ability to precisely know what portions of the private and shared
            // vmo bytes are actually part of what level of aspace sharing.
            // The approximation chosen here is to consider any shared bytes as shared, even if
            // this specific VMO does not have other mappings, and to assume that if the VMO has
            // multiple mappings that any private VMO bytes are actually shared.
            if share_count == 1 {
                usage.private_bytes += counts.private_uncompressed_bytes;
                usage.shared_bytes += counts.uncompressed_bytes - counts.private_uncompressed_bytes;
                usage.scaled_shared_bytes += (counts.scaled_uncompressed_bytes
                    - counts.private_uncompressed_bytes as u64)
                    / share_count as u64;
            } else {
                usage.shared_bytes += counts.uncompressed_bytes;
                usage.scaled_shared_bytes += counts.scaled_uncompressed_bytes / share_count as u64;
            }
        });
        Status::NEXT
    }
}

static KERNEL_ROOT_VMAR: LazyInit<VmAddressRegion, NoCheck> = LazyInit::uninit();

/// # Safety
///
/// `kernel_aspace` is the kernel aspace. Must be called at most once, before any other use of
/// the kernel root region. The last reference to the returned region must never be released.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_vm_address_region_kernel_root_init(
    kernel_aspace: &VmAspace,
) -> &'static VmAddressRegion {
    // SAFETY: `kernel_aspace` is the kernel aspace, and this is its only root region.
    let init = unsafe { VmAddressRegion::new_kernel_root(kernel_aspace) };
    // SAFETY: `KERNEL_ROOT_VMAR` is initialized at most once, before any other use.
    let Ok(()) = unsafe { Pin::static_ref(&KERNEL_ROOT_VMAR).init_pin(init) };
    // SAFETY: `KERNEL_ROOT_VMAR` is initialized.
    unsafe { KERNEL_ROOT_VMAR.get_unchecked() }
}

/// # Safety
///
/// `canary_storage` and `storage` are uninitialized. `storage` is not moved, reused or deallocated
/// until it is dropped by `rust_vm_aspace_destruct`. `base`, `size` and `arch_flags` define a valid
/// address space configuration, and the `ArchVmAspace` lifecycle is upheld. `name` is null or
/// points to a NUL-terminated string that is not modified during the call.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vm_aspace_state_init(
    canary_storage: &mut MaybeUninit<VmAspaceCanary>,
    storage: &mut MaybeUninit<VmAspaceState>,
    base: usize,
    size: usize,
    type_: Type,
    aslr_config: &bindings::VmAspace_AslrConfig,
    name: *const c_char,
    arch_flags: ArchAspaceFlags,
) {
    canary_storage.write(VmAspaceCanary::new());
    // SAFETY: `name` is non-null and points to a NUL-terminated string that is not modified during
    // the call.
    let name = (!name.is_null()).then(|| unsafe { CStr::from_ptr(name) }.to_bytes());
    // SAFETY: `base`, `size` and `arch_flags` define a valid address space configuration, and the
    // `ArchVmAspace` lifecycle is upheld.
    let init = unsafe { VmAspaceState::new(base, size, type_, *aslr_config, name, arch_flags) };
    // SAFETY: `storage` is valid for writes of a `VmAspaceState` and is not moved, reused or
    // deallocated until it is dropped.
    let Ok(()) = unsafe { init.__pinned_init(storage.as_mut_ptr()) };
}

/// # Safety
///
/// `canary_storage` and `storage` are initialized and are not used afterwards.
/// `ArchVmAspace::destroy` has been called if any `ArchVmAspace::init*` was.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vm_aspace_destruct(
    canary_storage: &mut MaybeUninit<VmAspaceCanary>,
    storage: &mut MaybeUninit<VmAspaceState>,
) {
    // SAFETY: `storage` is initialized and valid for drop.
    unsafe { storage.assume_init_drop() }
    // SAFETY: `canary_storage` is initialized and valid for drop.
    unsafe { canary_storage.assume_init_drop() }
}

/// # Safety
///
/// `state` points to an initialized `VmAspaceState`, and its `aspace_destroyed` is not written
/// during the call.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vm_aspace_state_aspace_destroyed(state: *mut VmAspaceState) -> bool {
    // SAFETY: `state` points to an initialized `VmAspaceState`.
    let aspace_destroyed = unsafe { &raw const (*state).aspace_destroyed };
    // SAFETY: `aspace_destroyed` is valid for reads and not written during the call.
    unsafe { *aspace_destroyed.cast::<bool>() }
}

/// # Safety
///
/// `state` points to an initialized `VmAspaceState`, and no other reference to its `root_vmar`
/// exists while the returned pointer is used.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vm_aspace_state_root_vmar(
    state: *mut VmAspaceState,
) -> *mut ManuallyDrop<Option<RefPtr<VmAddressRegion>>> {
    // SAFETY: `state` points to an initialized `VmAspaceState`.
    let root_vmar = unsafe { &raw mut (*state).root_vmar };
    root_vmar.cast()
}

/// # Safety
///
/// `state` points to an initialized `VmAspaceState`, and no other reference to its
/// `vdso_code_mapping` exists while the returned pointer is used.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vm_aspace_state_vdso_code_mapping(
    state: *mut VmAspaceState,
) -> *mut ManuallyDrop<Option<RefPtr<VmMapping>>> {
    // SAFETY: `state` points to an initialized `VmAspaceState`.
    let vdso_code_mapping = unsafe { &raw mut (*state).vdso_code_mapping };
    vdso_code_mapping.cast()
}

#[unsafe(no_mangle)]
extern "C" fn rust_vm_aspace_name(this: &VmAspace) -> *const c_char {
    this.name_raw()
}

#[unsafe(no_mangle)]
extern "C" fn rust_vm_aspace_is_user(this: &VmAspace) -> bool {
    this.is_user()
}

#[unsafe(no_mangle)]
extern "C" fn rust_vm_aspace_root_vmar(this: &VmAspace) -> Option<RefPtr<VmAddressRegion>> {
    this.root_vmar()
}

#[unsafe(no_mangle)]
extern "C" fn rust_vm_aspace_is_destroyed(this: &VmAspace) -> bool {
    this.is_destroyed()
}

#[unsafe(no_mangle)]
extern "C" fn rust_vm_aspace_find_region(
    this: &VmAspace,
    va: usize,
) -> Option<RefPtr<VmAddressRegionOrMapping>> {
    this.find_region(va)
}

/// # Safety
///
/// `name` points to a null-terminated string that is not modified during the call. `ptr` is null
/// or aligned and valid for reads and writes, and `*ptr` is initialized if `vmm_flags` contains
/// `vmm_flag::VALLOC_SPECIFIC`. The cache policy in `arch_mmu_flags` is appropriate for all
/// mappings of `[paddr, paddr + size)` with `size` rounded up to a whole number of pages. Creating
/// a mapping with the specified range and flags is sound.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vm_aspace_alloc_physical(
    this: &VmAspace,
    name: *const c_char,
    size: usize,
    ptr: *mut *mut c_void,
    align_pow2: u8,
    paddr: PAddr,
    vmm_flags: u32,
    arch_mmu_flags: ArchMmuFlags,
) -> Result<(), Status> {
    let specific = if vmm_flags & vmm_flag::VALLOC_SPECIFIC != 0 && !ptr.is_null() {
        // SAFETY: `ptr` is aligned and valid for reads, and `*ptr` is initialized.
        Some(unsafe { *ptr }.addr())
    } else {
        None
    };
    // SAFETY: `name` points to a null-terminated string that is not modified during the call.
    let name = unsafe { CStr::from_ptr(name) }.to_bytes();
    // SAFETY: The cache policy in `arch_mmu_flags` is appropriate for all mappings of
    // `[paddr, paddr + size)` with `size` rounded up to a whole number of pages. Creating a mapping
    // with the specified range and flags is sound.
    let base = unsafe {
        this.alloc_physical(name, size, specific, align_pow2, paddr, vmm_flags, arch_mmu_flags)
    }?;
    if size != 0 && !ptr.is_null() {
        // SAFETY: `ptr` is aligned and valid for writes.
        unsafe { *ptr = ptr::with_exposed_provenance_mut(base) };
    }
    Ok(())
}

#[unsafe(no_mangle)]
extern "C" fn rust_vm_aspace_is_high_memory_priority(this: &VmAspace) -> bool {
    this.is_high_memory_priority()
}

/// # Safety
///
/// The aspace lock is held by the calling thread during the call and while the returned pointer is
/// used.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vm_aspace_vdso_code_mapping_ptr_locked(
    this: &VmAspace,
) -> *mut ManuallyDrop<Option<RefPtr<VmMapping>>> {
    // SAFETY: The aspace lock is held by the calling thread.
    let mut token = unsafe { LockToken::new() };
    // SAFETY: The aspace lock is held.
    unsafe { this.state().vdso_code_mapping.as_mut_ptr(&mut token) }
}

#[unsafe(no_mangle)]
extern "C" fn rust_vm_aspace_assert_canary(this: &VmAspace) {
    this.canary().assert();
}

/// # Safety
///
/// The aspace lock is held by the calling thread.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vm_aspace_set_aspace_destroyed_locked(this: &VmAspace) {
    // SAFETY: The aspace lock is held by the calling thread.
    let mut token = unsafe { LockToken::new() };
    // SAFETY: The aspace lock is held.
    *unsafe { this.state().aspace_destroyed.get_mut(&mut token) } = true;
}

/// # Safety
///
/// `this` is pinned, not in the aspace list and has an initialized arch aspace, and is erased from
/// the list before its arch aspace is destroyed or it is freed.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vm_aspace_list_push_back(this: &VmAspace) {
    // SAFETY: `this` is pinned, not in the aspace list and has an initialized arch aspace, and is
    // erased from the list before its arch aspace is destroyed or it is freed.
    unsafe { this.aspaces_list_push_back() };
}

/// # Safety
///
/// `this` is pinned, not in the aspace list and has an initialized arch aspace, and is erased from
/// the list before its arch aspace is destroyed or it is freed.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vm_aspace_list_push_front(this: &VmAspace) {
    // SAFETY: `this` is pinned, not in the aspace list and has an initialized arch aspace, and is
    // erased from the list before its arch aspace is destroyed or it is freed.
    unsafe { this.aspaces_list_push_front() };
}

#[unsafe(no_mangle)]
extern "C" fn rust_vm_aspace_list_erase(this: &VmAspace) {
    this.aspaces_list_erase();
}

#[unsafe(no_mangle)]
extern "C" fn rust_vm_aspace_aslr_seed(this: &VmAspace) -> *const u8 {
    this.state().aslr_config.seed.as_ptr()
}

/// # Safety
///
/// The aspace lock is held by the calling thread during the call and while the returned pointer is
/// used.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_vm_aspace_root_vmar_ptr_locked(
    this: &VmAspace,
) -> *mut ManuallyDrop<Option<RefPtr<VmAddressRegion>>> {
    // SAFETY: The aspace lock is held by the calling thread.
    let mut token = unsafe { LockToken::new() };
    // SAFETY: The aspace lock is held.
    unsafe { this.state().root_vmar.as_mut_ptr(&mut token) }
}
