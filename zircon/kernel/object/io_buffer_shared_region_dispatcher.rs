// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::dispatcher::{
    DispatcherOps, impl_dispatcher_facade_with_state, impl_dispatcher_state_init,
};
use super::handle::KernelHandle;
use crate::arch_rs::{CopyContext, UserCopyCaptureFaultsError, arch_copy_from_user_capture_faults};
use crate::kernel::thread::soft_fault;
use crate::kernel::types::VAddr;
use crate::ksync_kernel::TrackedCriticalMutex;
use crate::user_copy::{UserInIovec, UserInPtr, UserInVector};
use crate::vm::arch_vm_aspace::{ARCH_MMU_FLAG_PERM_READ, ARCH_MMU_FLAG_PERM_WRITE};
use crate::vm::pmm::{ALLOC_FLAG_ANY, ALLOC_FLAG_CAN_WAIT};
use crate::vm::vm_aspace::VmAspace;
use crate::vm::vm_mapping::VmMapping;
use crate::vm::vm_object::{VmObject, VmObjectInterface};
use crate::vm::vm_object_paged::VmObjectPaged;
use core::convert::Infallible;
use core::mem::{MaybeUninit, size_of, size_of_val};
use core::pin::Pin;
use core::sync::atomic::{AtomicU64, Ordering};
use core::{cmp, ptr};
use fbl::{Canary, RefPtr};
use ksync::{KMutex, guarded};
use object_constants_rs::{
    kIoBufferSharedRegionDispatcherStateAlign, kIoBufferSharedRegionDispatcherStateOffset,
    kIoBufferSharedRegionDispatcherStateSize,
};
use pin_init::{PinInit, pin_data, pin_init, pinned_drop};
use zx_status::Status;
use zx_types::{
    ZX_DEFAULT_IOB_SHARED_REGION_RIGHTS, ZX_IOB_SHARED_REGION_UPDATED,
    ZX_OBJ_TYPE_IOB_SHARED_REGION, zx_iovec_t, zx_rights_t, zx_status_t,
};

zr::static_assert_size_and_align!(
    IoBufferSharedRegionDispatcherState,
    kIoBufferSharedRegionDispatcherStateSize,
    kIoBufferSharedRegionDispatcherStateAlign,
);

/// The header used with the mediated write ring buffer discipline.
#[repr(C)]
struct Header {
    head: AtomicU64,
    tail: AtomicU64,
}

// 8 bytes for the tag, plus 8 bytes for the length.
const HEADER_SIZE: usize = 16;
const _: () = assert!(HEADER_SIZE == size_of::<Header>());

#[guarded]
#[pin_data(PinnedDrop)]
#[repr(C)]
pub struct IoBufferSharedRegionDispatcherState {
    canary: Canary<{ fbl::magic(b"IOSR") }>,
    vmo: RefPtr<VmObjectPaged>,
    mapping: RefPtr<VmMapping>,
    base: VAddr,

    #[mutex]
    lock: KMutex<TrackedCriticalMutex>,
}

impl IoBufferSharedRegionDispatcherState {
    pub fn init(
        _dispatcher: *const IoBufferSharedRegionDispatcher,
        vmo: &RefPtr<VmObjectPaged>,
        mapping: &RefPtr<VmMapping>,
        base: VAddr,
    ) -> impl PinInit<Self, Infallible> {
        pin_init!(Self {
            canary: Canary::new(),
            vmo: vmo.clone(),
            mapping: mapping.clone(),
            base,
            lock <- KMutex::init(),
        })
    }
}

#[pinned_drop]
impl PinnedDrop for IoBufferSharedRegionDispatcherState {
    fn drop(self: Pin<&mut Self>) {
        let _ = self.mapping.destroy();
    }
}

impl_dispatcher_facade_with_state!(
    pub struct IoBufferSharedRegionDispatcher,
    IoBufferSharedRegionDispatcherState,
    ZX_OBJ_TYPE_IOB_SHARED_REGION,
    kIoBufferSharedRegionDispatcherStateOffset
);

impl IoBufferSharedRegionDispatcher {
    pub(crate) const IS_WAITABLE: bool =
        (zx_types::ZX_DEFAULT_IOB_SHARED_REGION_RIGHTS & zx_types::ZX_RIGHT_WAIT) != 0;
}

impl crate::object::DispatcherImpl for IoBufferSharedRegionDispatcher {
    #[inline]
    fn get_lock(&self) -> &crate::ksync_kernel::TrackedCriticalMutex {
        Self::get_lock(self)
    }

    #[inline]
    fn is_waitable(&self) -> bool {
        Self::IS_WAITABLE
    }
}

impl_dispatcher_state_init!(
    IoBufferSharedRegionDispatcher,
    IoBufferSharedRegionDispatcherState,
    vmo: &RefPtr<VmObjectPaged>,
    mapping: &RefPtr<VmMapping>,
    base: VAddr,
);

#[allow(improper_ctypes)]
unsafe extern "C" {
    fn cpp_io_buffer_shared_region_dispatcher_create(
        vmo: &RefPtr<VmObjectPaged>,
        mapping: &RefPtr<VmMapping>,
        base: VAddr,
        handle_out: *mut MaybeUninit<KernelHandle<IoBufferSharedRegionDispatcher>>,
    ) -> zx_status_t;
}

impl IoBufferSharedRegionDispatcher {
    /// Creates a new `IoBufferSharedRegionDispatcher`.
    pub fn create(size: u64) -> Result<(KernelHandle<Self>, zx_rights_t), Status> {
        let vmo = VmObjectPaged::create(
            ALLOC_FLAG_ANY | ALLOC_FLAG_CAN_WAIT,
            VmObjectPaged::ALWAYS_PINNED,
            size,
        )?;
        let map_size = vmo.size() as usize;
        Self::create_from_vmo_with(
            vmo,
            map_size,
            |mapping, len| mapping.map_range(0, len, true, false),
            |vmo, mapping, base| {
                // SAFETY: `cpp_io_buffer_shared_region_dispatcher_create` initializes `handle` on
                // success.
                unsafe {
                    KernelHandle::create(|out| {
                        cpp_io_buffer_shared_region_dispatcher_create(vmo, mapping, base, out)
                    })
                }
            },
        )
    }

    fn create_from_vmo_with(
        vmo: RefPtr<VmObjectPaged>,
        map_size: usize,
        map_range: impl FnOnce(&VmMapping, usize) -> Result<(), Status>,
        create_dispatcher: impl FnOnce(
            &RefPtr<VmObjectPaged>,
            &RefPtr<VmMapping>,
            VAddr,
        ) -> Result<KernelHandle<Self>, Status>,
    ) -> Result<(KernelHandle<Self>, zx_rights_t), Status> {
        let kernel_vmar = VmAspace::kernel_aspace()
            .root_vmar()
            .expect("kernel aspace root VMAR must be initialized");
        let mapping = kernel_vmar.create_vm_mapping_no_overwrite(
            0,
            map_size,
            0,
            0,
            VmObjectPaged::into_vm_object(vmo.clone()),
            0,
            ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE,
        )?;
        let mut unmap_guard = zr::defer(|| {
            let _ = mapping.mapping.destroy();
        });

        map_range(&mapping.mapping, map_size)?;

        let handle = create_dispatcher(&vmo, &mapping.mapping, VAddr(mapping.base))?;
        // Ownership of destroying `mapping.mapping` has transferred to
        // `IoBufferSharedRegionDispatcherState`'s `PinnedDrop`.
        unmap_guard.cancel();

        handle.dispatcher().state().vmo.vmo().set_user_id(handle.dispatcher().get_koid());

        Ok((handle, ZX_DEFAULT_IOB_SHARED_REGION_RIGHTS))
    }

    /// Returns the underlying `VmObject` of the shared region.
    pub fn vmo(&self) -> RefPtr<VmObject> {
        VmObjectPaged::into_vm_object(self.state().vmo.clone())
    }

    /// Performs a mediated write to the shared region.
    ///
    /// May block on page requests and must be called without locks held.
    pub fn write(
        &self,
        tag: u64,
        vector: UserInPtr<zx_iovec_t>,
        vector_count: usize,
    ) -> Result<(), Status> {
        self.state().canary.assert();
        // As we may need to perform fault resolution later, ensure our caller is not holding any
        // locks.
        lockdep::assert_no_locks_held();

        // The maximum is chosen so that an entire message including the message header fits within
        // 64 KiB, and the total length fits within a 16 bit integer. This is sufficient for current
        // use cases, but can be increased if necessary.
        const MAX_MESSAGE_SIZE: usize = (1 << 16) - 1 - HEADER_SIZE;
        const MAX_VECTORS: usize = 8;

        if vector_count > MAX_VECTORS {
            return Err(Status::INVALID_ARGS);
        }

        let mut vectors = [MaybeUninit::<UserInVector>::uninit(); MAX_VECTORS];
        let mut message_size = 0usize;

        // Copy the vectors to our stack copy so we can compute the message size and have access to
        // the vectors below once we have taken the lock.
        let vectors = UserInIovec::new(vector, vector_count).copy_to_slice(&mut vectors)?;
        for vec in &*vectors {
            if MAX_MESSAGE_SIZE - message_size < vec.len {
                return Err(Status::INVALID_ARGS);
            }
            message_size += vec.len;
        }

        let rounded_message_size = (message_size + HEADER_SIZE).next_multiple_of(8);
        let buffer_size = (self.state().vmo.size() as usize) - page::SIZE;

        if rounded_message_size > buffer_size {
            return Err(Status::NO_SPACE);
        }

        let header = self.state().base.0 as *const Header;
        let get_ptr =
            |offset: usize| -> *mut u8 { (self.state().base.0 + page::SIZE + offset) as *mut u8 };

        loop {
            let fault = {
                ksync::lock!(let guard = self.state().lock.lock());

                // Relaxed ordering because only the kernel modifies this value while holding the
                // dispatcher lock.
                // SAFETY: `header` is page-aligned and points to valid mapped kernel memory for the
                // lifetime of `self`.
                let head = unsafe { (&raw const (*header).head).load_volatile(Ordering::Relaxed) }
                    as usize;
                // Acquire ordering so that the following writes are not reordered before this load
                // since otherwise it is possible that we will overwrite a message that userspace
                // has not finished reading yet.
                // SAFETY: `header` is page-aligned and points to valid mapped kernel memory for the
                // lifetime of `self`.
                let tail = unsafe { (&raw const (*header).tail).load_volatile(Ordering::Acquire) }
                    as usize;

                if tail > head
                    || usize::MAX - head < rounded_message_size
                    || !head.is_multiple_of(8)
                {
                    return Err(Status::IO_DATA_INTEGRITY);
                }

                if head - tail > buffer_size - rounded_message_size {
                    return Err(Status::NO_SPACE);
                }

                let mut offset = head % buffer_size;
                let mut write_u64 = |val: u64| {
                    // SAFETY: `get_ptr(offset)` points to mapped kernel memory and is 8-byte
                    // aligned because `base` is page-aligned, and both `head` and `buffer_size` are
                    // multiples of 8.
                    unsafe { ptr::write_volatile(get_ptr(offset).cast(), val) };
                    offset = (offset + size_of_val(&val)) % buffer_size;
                };
                write_u64(tag);
                write_u64(message_size as u64);

                let mut copy_vectors = || {
                    for vec in &*vectors {
                        let mut data = vec.data;
                        let mut len = vec.len;

                        while len > 0 {
                            let amount = cmp::min(buffer_size - offset, len);

                            // SAFETY: `get_ptr(offset)` is valid kernel memory and `data` is user
                            // memory.
                            let copy_res = unsafe {
                                arch_copy_from_user_capture_faults(
                                    get_ptr(offset).cast(),
                                    data.as_ptr().cast(),
                                    amount,
                                    CopyContext::BlockingAllowed,
                                )
                            };

                            match copy_res {
                                Ok(()) => {
                                    offset = (offset + amount) % buffer_size;
                                    len -= amount;
                                    data = data.byte_offset(amount as isize);
                                }
                                Err(UserCopyCaptureFaultsError {
                                    fault_info: Some(fi), ..
                                }) => {
                                    return Ok(Some(fi));
                                }
                                Err(UserCopyCaptureFaultsError { status, .. }) => {
                                    return Err(status);
                                }
                            }
                        }
                    }
                    Ok(None)
                };

                match copy_vectors()? {
                    None => {
                        // Release ordering so that the previous writes are not reordered after this
                        // store since otherwise it is possible for userspace to read old data when
                        // it notices the change in head value.
                        //
                        // Only the kernel modifies `head` and all updates are serialized by the
                        // dispatcher lock.
                        //
                        // SAFETY: `header` is page-aligned and points to valid mapped kernel memory
                        // for the lifetime of `self`.
                        unsafe {
                            (&raw const (*header).head).store_volatile(
                                (head + rounded_message_size) as u64,
                                Ordering::Release,
                            );
                        }
                        // SAFETY: `guard` holds `self.state().lock`.
                        unsafe {
                            self.update_state_with_strobe_locked(
                                guard.token(),
                                0,
                                0,
                                ZX_IOB_SHARED_REGION_UPDATED,
                            );
                        }
                        return Ok(());
                    }
                    Some(fault) => fault,
                }
            };

            // Handle the fault and then retry.
            // SAFETY: Called in blockable user thread context (`!blocking_disallowed()`) with
            // interrupts enabled after dropping the shared region lock, with no locks or
            // `ChainLockTransaction` held and no aliasing Rust references to the active
            // `DeferredDeleteScope`.
            unsafe { soft_fault(fault.pf_va, fault.pf_flags) }?;
        }
    }
}

/// In-tree kernel unit tests for `IoBufferSharedRegionDispatcher`.
#[cfg(ktest)]
#[unittest::suite(name = "io_buffer_shared_region_dispatcher_rust_tests")]
mod tests {
    use super::{IoBufferSharedRegionDispatcher, ZX_DEFAULT_IOB_SHARED_REGION_RIGHTS};
    use crate::vm::pmm::{ALLOC_FLAG_ANY, ALLOC_FLAG_CAN_WAIT};
    use crate::vm::vm_address_region::{VmAddressRegion, VmAspaceGuard, VmEnumerator};
    use crate::vm::vm_aspace::VmAspace;
    use crate::vm::vm_mapping::VmMapping;
    use crate::vm::vm_object::VmObject;
    use crate::vm::vm_object_paged::VmObjectPaged;
    use core::pin::Pin;
    use core::ptr;
    use fbl::{HasRefCount, RefPtr};
    use unittest::{expect_eq, expect_err, expect_ok, expect_true, unwrap_ok};
    use zx_status::Status;

    /// Counts active mappings in `kernel_aspace` backed by `target_vmo`.
    fn count_kernel_mappings_for_vmo(target_vmo: &RefPtr<VmObject>) -> Result<usize, Status> {
        struct VmoMappingCounter {
            target: *const VmObject,
            count: usize,
        }

        impl VmEnumerator for VmoMappingCounter {
            fn on_vm_mapping(
                &mut self,
                map: &VmMapping,
                _vmar: &VmAddressRegion,
                _depth: u32,
                guard: Pin<&mut VmAspaceGuard<'_>>,
            ) -> Status {
                if ptr::eq(RefPtr::as_ptr(map.live_object_locked(guard.token())), self.target) {
                    self.count += 1;
                }
                Status::NEXT
            }
        }

        let kernel_vmar = VmAspace::kernel_aspace().root_vmar().ok_or(Status::BAD_STATE)?;
        let mut counter = VmoMappingCounter { target: &**target_vmo, count: 0 };
        kernel_vmar.enumerate_children(&mut counter)?;
        Ok(counter.count)
    }

    /// Tests creating and querying an `IoBufferSharedRegionDispatcher`.
    #[test]
    fn test_create() {
        let size = (page::SIZE * 2) as u64;
        let (handle, rights) =
            IoBufferSharedRegionDispatcher::create(size).expect("failed to create shared region");
        expect_eq!(rights, ZX_DEFAULT_IOB_SHARED_REGION_RIGHTS);

        let disp = handle.dispatcher();
        expect_true!(disp.get_koid() != 0);

        let vmo = disp.vmo();
        expect_eq!(vmo.size(), size);
        expect_eq!(vmo.user_id(), disp.get_koid());
    }

    /// Allocate/destroy many shared regions. Ad hoc resource leak check.
    #[test]
    fn test_create_destroy_many() {
        const MANY: usize = 10_000;
        let size = (page::SIZE * 2) as u64;

        for _ in 0..MANY {
            expect_ok!(IoBufferSharedRegionDispatcher::create(size).map(|_| ()));
        }
    }

    /// Verifies shared region error paths and drop destroy kernel mappings.
    #[test]
    fn test_create_unmaps_on_error_and_drop() {
        let size = (page::SIZE * 2) as u64;
        let vmo = unwrap_ok!(VmObjectPaged::create(
            ALLOC_FLAG_ANY | ALLOC_FLAG_CAN_WAIT,
            VmObjectPaged::ALWAYS_PINNED,
            size,
        ));
        let vmo_obj = VmObjectPaged::into_vm_object(vmo.clone());
        let initial_refs = vmo_obj.ref_count().ref_count_debug();
        expect_eq!(unwrap_ok!(count_kernel_mappings_for_vmo(&vmo_obj)), 0);

        // Failure in `map_range` after `create_vm_mapping_no_overwrite` must unmap.
        let mut mapping_seen_in_map_range = Err(Status::INTERNAL);
        let map_err = IoBufferSharedRegionDispatcher::create_from_vmo_with(
            vmo.clone(),
            size as usize,
            |_mapping, _len| {
                mapping_seen_in_map_range = count_kernel_mappings_for_vmo(&vmo_obj);
                Err(Status::NO_MEMORY)
            },
            |_vmo, _mapping, _base| Err(Status::INTERNAL),
        );
        expect_err!(map_err, Status::NO_MEMORY);
        expect_eq!(unwrap_ok!(mapping_seen_in_map_range), 1);
        expect_eq!(unwrap_ok!(count_kernel_mappings_for_vmo(&vmo_obj)), 0);
        expect_eq!(vmo_obj.ref_count().ref_count_debug(), initial_refs);

        // Failure in dispatcher allocation after `map_range` succeeds must unmap.
        let mut mapping_seen_in_create = Err(Status::INTERNAL);
        let disp_err = IoBufferSharedRegionDispatcher::create_from_vmo_with(
            vmo.clone(),
            size as usize,
            |mapping, len| mapping.map_range(0, len, true, false),
            |_vmo, _mapping, _base| {
                mapping_seen_in_create = count_kernel_mappings_for_vmo(&vmo_obj);
                Err(Status::NO_MEMORY)
            },
        );
        expect_err!(disp_err, Status::NO_MEMORY);
        expect_eq!(unwrap_ok!(mapping_seen_in_create), 1);
        expect_eq!(unwrap_ok!(count_kernel_mappings_for_vmo(&vmo_obj)), 0);
        expect_eq!(vmo_obj.ref_count().ref_count_debug(), initial_refs);

        // Normal lifecycle: mapped while the dispatcher handle is live, unmapped on drop.
        let (handle, _rights) = unwrap_ok!(IoBufferSharedRegionDispatcher::create(size));
        let live_vmo = handle.dispatcher().vmo();
        expect_eq!(unwrap_ok!(count_kernel_mappings_for_vmo(&live_vmo)), 1);
        drop(handle);
        expect_eq!(unwrap_ok!(count_kernel_mappings_for_vmo(&live_vmo)), 0);
    }
}
