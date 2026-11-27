// Copyright 2025 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Kernel address space allocator and per-CPU ring buffer for trace writing.

mod allocator_ffi;
mod buffer;
mod buffer_types;

pub use buffer::{Buffer, Reservation};
#[cfg(ktest)]
pub(crate) use buffer_types::DroppedRecordDurationEvent;

use core::alloc::Layout;
use core::num::NonZero;
use core::ptr::NonNull;

use kalloc::{AllocError, Allocator};

use crate::vm::arch_vm_aspace::{ARCH_MMU_FLAG_PERM_READ, ARCH_MMU_FLAG_PERM_WRITE};
use crate::vm::pmm::{ALLOC_FLAG_ANY, ALLOC_FLAG_CAN_WAIT};
use crate::vm::vm_aspace::VmAspace;
use crate::vm::vm_object::VmObjectInterface;
use crate::vm::vm_object_paged::VmObjectPaged;

/// Kernel virtual address space allocator backed by pinned [`VmObjectPaged`] mappings in the
/// kernel root VMAR.
#[derive(Clone, Copy, Default)]
struct KernelAspaceAllocator;

impl KernelAspaceAllocator {
    /// Unmaps and unpins a non-zero region previously allocated in the kernel root VMAR by
    /// [`Self`].
    ///
    /// # Safety
    ///
    /// The caller must ensure that `ptr` is the base address of a live, non-zero-sized mapping in
    /// the kernel root VMAR created by [`Self::allocate`] or [`Self::allocate_zeroed`] that has not
    /// yet been freed, and that no references or accesses to that mapping remain or occur
    /// concurrently or afterwards.
    unsafe fn free_region(ptr: NonNull<u8>) {
        let kaspace = VmAspace::kernel_aspace();
        // SAFETY: By `# Safety`, `ptr` lies in a live mapping of the kernel root VMAR whose entire
        // VMO range was pinned by `allocate_zeroed` (a pin owned by this allocation) and nothing
        // accesses that mapping any more, satisfying `VmAspace::free_region`.
        let _ = unsafe { kaspace.free_region(ptr.addr().get()) };
    }
}

// SAFETY: Zero-sized allocations return an aligned dangling zero-length slice
// (`without_provenance_mut(layout.align())`) and `deallocate` is a no-op for them; non-zero
// allocations reject `layout.align() > page::SIZE` and map fresh, disjoint, zero-initialized,
// page-aligned pinned VMOs in the kernel root VMAR (`page::round_up(layout.size())` cannot wrap
// because `Layout` guarantees `size <= isize::MAX` and `page::SIZE == 4096`); `grow` and `shrink`
// return `Err(AllocError)` without modifying existing mappings; `KernelAspaceAllocator` is a
// stateless ZST; and `VmAspace::kernel_aspace()` is globally shared and internally synchronized
// across all CPUs and threads, satisfying the `Send` and `Sync` clauses.
unsafe impl Allocator for KernelAspaceAllocator {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        // `VmObjectPaged::create` + `commit_range_pinned` always zero-initializes newly committed
        // pages, so `allocate` and `allocate_zeroed` share the same implementation.
        self.allocate_zeroed(layout)
    }

    fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        if layout.size() == 0 {
            // SAFETY: `Layout::align()` is guaranteed to be a non-zero power of two.
            let ptr = unsafe {
                NonNull::new_unchecked(core::ptr::without_provenance_mut(layout.align()))
            };
            return Ok(NonNull::slice_from_raw_parts(ptr, 0));
        }
        if layout.align() > page::SIZE {
            return Err(AllocError);
        }

        let rounded_size = page::round_up(layout.size());
        let vmo =
            VmObjectPaged::create(ALLOC_FLAG_ANY | ALLOC_FLAG_CAN_WAIT, 0, rounded_size as u64)
                .map_err(|_| AllocError)?;
        if vmo.commit_range_pinned(0, rounded_size as u64, true).is_err() {
            return Err(AllocError);
        }
        let kaspace = VmAspace::kernel_aspace();

        let Ok(r) = kaspace
            .root_vmar()
            .expect("kernel aspace root VMAR must be initialized")
            .create_vm_mapping_no_overwrite(
                0,
                rounded_size,
                0,
                0,
                VmObjectPaged::into_vm_object(vmo.clone()),
                0,
                ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE,
            )
        else {
            vmo.unpin(0, rounded_size as u64);
            return Err(AllocError);
        };
        if r.mapping.map_range(0, rounded_size, true, true).is_err() {
            let _ = r.mapping.destroy();
            vmo.unpin(0, rounded_size as u64);
            return Err(AllocError);
        }
        let ptr = NonZero::new(r.base)
            .map(NonNull::with_exposed_provenance)
            .expect("kernel aspace mapping base must be non-null");
        Ok(NonNull::slice_from_raw_parts(ptr, layout.size()))
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        if layout.size() == 0 {
            return;
        }
        // SAFETY: `layout.size() > 0`, and by `Allocator::deallocate`'s `# Safety` contract `ptr`
        // denotes a currently allocated block returned by `Self::allocate` or
        // `Self::allocate_zeroed` with matching `layout` and no remaining accesses, discharging
        // `Self::free_region`.
        unsafe { Self::free_region(ptr) };
    }

    unsafe fn grow(
        &self,
        _ptr: NonNull<u8>,
        _old_layout: Layout,
        _new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        Err(AllocError)
    }

    unsafe fn shrink(
        &self,
        _ptr: NonNull<u8>,
        _old_layout: Layout,
        _new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        Err(AllocError)
    }
}
