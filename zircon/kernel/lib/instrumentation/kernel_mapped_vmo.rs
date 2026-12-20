// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crate::kernel::types::VAddr;
use crate::object::{HandleOwner, InitialMutability, VmObjectDispatcher};
use crate::vm::arch_vm_aspace::{ARCH_MMU_FLAG_PERM_READ, ARCH_MMU_FLAG_PERM_WRITE};
use crate::vm::pinned_vm_object::PinnedVmObject;
use crate::vm::vm_address_region::flag as vmar_flag;
use crate::vm::vm_aspace::VmAspace;
use crate::vm::vm_mapping::VmMapping;
use crate::vm::vm_object::VmObject;
use fbl::RefPtr;
use zx_status::Status;
use zx_types::ZX_RIGHT_WRITE;

/// This maintains a kernel mapping from a VMO; mapped pages must stay pinned to
/// prevent kernel-mode page faults.  Destroying this object unmaps and unpins.
pub struct KernelMappedVmo {
    mapping: RefPtr<VmMapping>,
    pinned_vmo: PinnedVmObject,
}

// SAFETY: `KernelMappedVmo` owns a `RefPtr<VmMapping>` and a `PinnedVmObject`, both of which
// refer to internally synchronized C++ objects, and is not tied to the thread that created it.
unsafe impl Send for KernelMappedVmo {}
// SAFETY: `KernelMappedVmo` has no interior mutability of its own; its fields are immutable after
// construction, and `&self` methods only call methods on the internally synchronized C++
// `VmObject` and `VmMapping`.
unsafe impl Sync for KernelMappedVmo {}

impl KernelMappedVmo {
    /// Creates a pinned kernel mapping for `[offset, offset + page::round_up(size))` of `vmo`.
    pub fn create(vmo: RefPtr<VmObject>, offset: usize, size: usize) -> Result<Self, Status> {
        assert!(offset.is_multiple_of(page::SIZE));
        let size = page::round_up(size);
        let pinned_vmo =
            PinnedVmObject::create(vmo, offset as u64, size as u64, /*write=*/ true)?;
        let root_vmar = VmAspace::kernel_aspace().root_vmar().expect("kernel root vmar");
        let vmo = pinned_vmo.vmo().expect("pinned vmo").clone();
        let map_result = root_vmar.create_vm_mapping_no_overwrite(
            0,
            size,
            0,
            vmar_flag::CAN_MAP_READ | vmar_flag::CAN_MAP_WRITE,
            vmo,
            offset as u64,
            ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE,
        )?;
        let mapped = Self { mapping: map_result.mapping, pinned_vmo };
        mapped.mapping.map_range(0, size, true, false)?;
        Ok(mapped)
    }

    /// Publish this VMO to userland as a read-only handle using the given name
    /// and stream size.
    pub fn publish(&self, vmo_name: &[u8], stream_size: usize) -> Option<HandleOwner> {
        let vmo = self.pinned_vmo.vmo().expect("pinned vmo");
        let (handle, rights) =
            VmObjectDispatcher::create(vmo, stream_size as u64, InitialMutability::Mutable)
                .expect("VmObjectDispatcher::create");
        let status = handle.dispatcher().set_name_from_bytes(vmo_name);
        debug_assert!(status.is_ok());
        HandleOwner::make(handle, rights & !ZX_RIGHT_WRITE)
    }

    /// Return the bounds of the mapping in the kernel address space.
    pub fn base_locking(&self) -> VAddr {
        self.mapping.base()
    }

    /// Return the size of the mapping in the kernel address space.
    pub fn size_locking(&self) -> usize {
        self.mapping.size()
    }
}

impl Drop for KernelMappedVmo {
    fn drop(&mut self) {
        let _ = self.mapping.destroy();
        // `pinned_vmo`'s destructor will un-pin the pages just unmapped.
    }
}

/// Kernel unit tests for `KernelMappedVmo`.
#[cfg(ktest)]
#[unittest::suite(name = "kernel_mapped_vmo_tests")]
mod tests {
    use crate::vm::pmm::ALLOC_FLAG_ANY;
    use crate::vm::scanner::AutoVmScannerDisable;
    use crate::vm::vm_object::VmObjectInterface;
    use crate::vm::vm_object_paged::VmObjectPaged;
    use core::mem::MaybeUninit;
    use unittest::{
        expect_eq, expect_err, expect_ne, expect_ok, expect_true, unwrap_ok, unwrap_some,
    };
    use zx_types::{ZX_RIGHT_READ, ZX_RIGHT_WRITE};

    /// Tests creating, writing, publishing, and dropping a `KernelMappedVmo`.
    #[test]
    fn test_kernel_mapped_vmo_create_publish_and_drop() {
        let _scanner_disable = AutoVmScannerDisable::new();

        let paged = unwrap_ok!(VmObjectPaged::create(ALLOC_FLAG_ANY, 0, (2 * page::SIZE) as u64));
        let vmo = VmObjectPaged::into_vm_object(paged);

        let stream_size = 128;
        let mapped = unwrap_ok!(KernelMappedVmo::create(vmo.clone(), page::SIZE, stream_size));

        let base = mapped.base_locking().0;
        expect_ne!(base, 0usize);
        // The mapping size is rounded up to a whole page.
        expect_eq!(mapped.size_locking(), page::SIZE);

        let pattern = [0x5au8; 16];
        // SAFETY: `base` points to `page::SIZE` bytes of pinned, writable kernel memory mapped by
        // `KernelMappedVmo::create`.
        unsafe {
            let dst = core::ptr::with_exposed_provenance_mut::<u8>(base);
            core::ptr::copy_nonoverlapping(pattern.as_ptr(), dst, pattern.len());
        }

        let mut read_buf = [MaybeUninit::<u8>::uninit(); 16];
        let read_slice = unwrap_ok!(vmo.read(page::SIZE as u64, &mut read_buf));
        expect_true!(read_slice == pattern);

        // The mapped page is pinned, so it cannot be decommitted...
        expect_err!(vmo.decommit_range(page::SIZE as u64, page::SIZE as u64), Status::BAD_STATE);

        let handle = unwrap_some!(mapped.publish(b"test-published-vmo", stream_size));
        expect_ne!(handle.rights() & ZX_RIGHT_READ, 0);
        expect_eq!(handle.rights() & ZX_RIGHT_WRITE, 0);

        expect_true!(vmo.get_name().as_bytes() == b"test-published-vmo");

        // ...until the `KernelMappedVmo` is dropped, which unmaps and unpins it.
        drop(mapped);
        expect_ok!(vmo.decommit_range(page::SIZE as u64, page::SIZE as u64));
        drop(handle);
    }

    /// Tests that `KernelMappedVmo::create` returns `Status::OUT_OF_RANGE` for out-of-range offsets.
    #[test]
    fn test_kernel_mapped_vmo_create_out_of_range() {
        let _scanner_disable = AutoVmScannerDisable::new();

        let paged = unwrap_ok!(VmObjectPaged::create(ALLOC_FLAG_ANY, 0, page::SIZE as u64));
        let vmo = VmObjectPaged::into_vm_object(paged);

        expect_err!(
            KernelMappedVmo::create(vmo.clone(), page::SIZE, page::SIZE),
            Status::OUT_OF_RANGE
        );
    }
}
