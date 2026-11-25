// Copyright 2021 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

/// heap tests
#[cfg(ktest)]
#[unittest::suite(name = "heap")]
mod heap_tests {
    use core::mem::{DropGuard, size_of};
    use core::ptr::NonNull;
    use core::slice;

    use boot_options::BootOptions;
    use unittest::{assert_lt, expect_eq, unwrap_some};

    use crate::vm::heap::{self, HEAP_MAX_ALLOC_SIZE};

    /// test allocations are zeroed if heap_alloc_fill_threshold is set
    #[test]
    fn test_alloc_fill_threshold() {
        if BootOptions::get().heap_alloc_fill_threshold != 0 {
            zr::static_assert!(size_of::<usize>() == size_of::<u64>());
            zr::static_assert!(HEAP_MAX_ALLOC_SIZE <= isize::MAX as usize);
            let size = (BootOptions::get().heap_alloc_fill_threshold - 1) as usize;
            // Verify the allocator's active fill threshold covers `size` before allocating and
            // reading the buffer as initialized bytes (e.g., if `k setopt` mutated `BootOptions`
            // after `vm_init` without updating `FILL_ON_ALLOC_THRESHOLD`).
            assert_lt!(size, heap::cmpct_fill_on_alloc_threshold());
            // Allocate via the Rust-mangled internal `crate::vm::heap::malloc` rather than
            // `kalloc` / `extern "C" fn malloc`: LLVM annotates C `malloc` with
            // `allockind("alloc,uninitialized")` and could otherwise fold reads of the
            // zero-filled allocation directly to `undef` under LTO.
            let raw = DropGuard::new(
                // SAFETY: Kernel unit tests run after `heap_init` on a normal thread where
                // blocking and memory allocation are permitted, and `TheHeapLock` is not held.
                unsafe { heap::malloc(size) },
                |ptr| {
                    // SAFETY: `ptr` is either null or the unique live allocation returned by
                    // `heap::malloc(size)` above and has not yet been freed; blocking is
                    // permitted on this thread, `TheHeapLock` is not held, and any slice borrowed
                    // from `raw` ends before `raw` is dropped.
                    unsafe { heap::free(ptr) };
                },
            );
            if size > 0 {
                let ptr = unwrap_some!(NonNull::new(*raw));
                // SAFETY:
                // - `ptr` is non-null (verified by `NonNull::new`) and aligned for `u8`
                //   (`align_of::<u8>() == 1`).
                // - `heap::malloc(size)` delegates to `cmpct_alloc(size)`, which returns null if
                //   `size > HEAP_MAX_ALLOC_SIZE`. Because `ptr` is non-null,
                //   `size <= HEAP_MAX_ALLOC_SIZE <= isize::MAX as usize`, and `ptr` points to a
                //   single live, uniquely owned heap allocation of at least `size` bytes that
                //   remains live and unmutated until `raw` drops after this block.
                // - `assert_lt!(size, heap::cmpct_fill_on_alloc_threshold())` above established
                //   that `size` is strictly less than the active fill-on-alloc threshold prior to
                //   calling `heap::malloc(size)` on this thread. By the `# Safety-usable
                //   invariant` of `cmpct_fill_on_alloc_threshold`, `FILL_ON_ALLOC_THRESHOLD` is
                //   monotonically non-decreasing (written at most once), so `cmpct_alloc(size)`
                //   observed a threshold strictly greater than `size` and zero-filled all `size`
                //   payload bytes via `ptr::write_bytes`. Every byte in `0..size` is therefore
                //   initialized.
                let buffer = unsafe { slice::from_raw_parts(ptr.as_ptr().cast::<u8>(), size) };
                for &byte in buffer {
                    expect_eq!(0, byte);
                }
            }
        }
    }
}
