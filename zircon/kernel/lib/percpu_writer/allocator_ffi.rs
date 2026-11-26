// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! FFI bindings for `percpu_writer::KernelAspaceAllocator`.

use core::alloc::Layout;
use core::ptr::{self, NonNull};

use kalloc::Allocator;

use super::KernelAspaceAllocator;

/// Allocates and maps a pinned region of `size` bytes in the kernel address space.
// SAFETY: `rust_percpu_writer_kernel_aspace_allocator_allocate` is a unique C-ABI symbol matching
// its `extern "C"` declaration in `lib/percpu_writer/kernel_aspace_allocator.h`.
#[unsafe(no_mangle)]
pub extern "C" fn rust_percpu_writer_kernel_aspace_allocator_allocate(size: u32) -> *mut u8 {
    if size == 0 {
        return ptr::null_mut();
    }
    let Ok(layout) = Layout::from_size_align(size as usize, 1) else {
        return ptr::null_mut();
    };
    KernelAspaceAllocator
        .allocate(layout)
        .map_or(ptr::null_mut(), |slice| slice.as_ptr().cast::<u8>())
}

/// Frees a kernel address space region previously allocated by
/// [`rust_percpu_writer_kernel_aspace_allocator_allocate`].
///
/// # Safety
///
/// The caller must ensure that if `ptr` is non-null, it was returned by
/// [`rust_percpu_writer_kernel_aspace_allocator_allocate`], has not yet been freed, and no
/// references or accesses to that region remain or occur concurrently or afterwards.
// SAFETY: `rust_percpu_writer_kernel_aspace_allocator_free` is a unique C-ABI symbol matching its
// `extern "C"` declaration in `lib/percpu_writer/kernel_aspace_allocator.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_percpu_writer_kernel_aspace_allocator_free(ptr: *mut u8) {
    if let Some(ptr) = NonNull::new(ptr) {
        // SAFETY: `rust_percpu_writer_kernel_aspace_allocator_allocate` returns null for
        // `size == 0` and delegates `size > 0` to `KernelAspaceAllocator::allocate`, so by
        // `# Safety` `ptr` is the live base address of a non-zero mapping from
        // `KernelAspaceAllocator` with no remaining accesses.
        unsafe { KernelAspaceAllocator::free_region(ptr) };
    }
}
