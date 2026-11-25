// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use core::fmt;
#[cfg(ktest)]
use core::hint::black_box;
use core::mem::{align_of, offset_of, size_of};

use crate::arch_rs::{CpuAlignMarker, MAX_CACHE_LINE};
#[cfg(ktest)]
use crate::vm::vm::__data_start;

/// Aligns `T` to [`MAX_CACHE_LINE`], mirroring C++ `__CPU_ALIGN`.
///
/// `CpuAlignMarker` ensures `CpuAligned<T>` starts on a cache-line boundary so no two `CpuAligned`
/// values can start on the same cache line (for non-ZST `T`, `#[repr(C)]` also rounds
/// `size_of::<CpuAligned<T>>()` up to a multiple of [`MAX_CACHE_LINE`], whereas for ZST `T` the
/// size remains `0`). For global statics that require exclusive ownership of their cache line
/// (mirroring C++ `__CPU_ALIGN_EXCLUSIVE`), use [`cpu_align_exclusive!`], which wraps the static in
/// `CpuAligned<T>` inside `.data.cpu_align_exclusive` so unaligned variables cannot share the
/// section.
#[repr(C)]
pub struct CpuAligned<T> {
    _align: CpuAlignMarker,
    value: T,
}

impl<T> CpuAligned<T> {
    /// Wraps `value` in a cache-line-aligned container.
    #[inline(always)]
    pub const fn new(value: T) -> Self {
        Self { _align: CpuAlignMarker, value }
    }

    /// Returns a shared reference to the wrapped value.
    #[inline(always)]
    pub const fn get(&self) -> &T {
        &self.value
    }
}

impl<T: Default> Default for CpuAligned<T> {
    #[inline(always)]
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T: fmt::Debug> fmt::Debug for CpuAligned<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("CpuAligned").field(&self.value).finish()
    }
}

zr::static_assert!(align_of::<CpuAligned<u64>>() == MAX_CACHE_LINE);
zr::static_assert!(size_of::<CpuAligned<u64>>() == MAX_CACHE_LINE);
zr::static_assert!(offset_of!(CpuAligned<u64>, value) == 0);

/// Declares one or more cache-line-aligned statics in `.data.cpu_align_exclusive`, mirroring C++
/// `__CPU_ALIGN_EXCLUSIVE`.
#[macro_export]
macro_rules! cpu_align_exclusive {
    ($(
        $(#[$meta:meta])*
        $vis:vis static $name:ident: $ty:ty = $init:expr;
    )+) => {
        $(
            $(#[$meta])*
            // SAFETY: `kernel.ld` places `.data.cpu_align_exclusive` inside the writable
            // initialized `.data` segment (preserving static initializers and permitting interior
            // mutation via `UnsafeCell` for the kernel's lifetime) and never iterates the section
            // as a typed array. `CpuAligned<$ty>` aligns `$name` to at least `MAX_CACHE_LINE`, and
            // the `const` assertion below rejects zero-sized types so `$name` occupies at least one
            // full cache line, upholding `.data.cpu_align_exclusive`'s exclusivity invariant.
            #[unsafe(link_section = ".data.cpu_align_exclusive")]
            $vis static $name: $crate::kernel::align::CpuAligned<$ty> = {
                const { ::core::assert!(::core::mem::size_of::<$ty>() > 0) };
                $crate::kernel::align::CpuAligned::new($init)
            };
        )+
    };
}
pub use cpu_align_exclusive;

#[inline(always)]
pub const fn roundup(a: usize, b: usize) -> usize {
    (a + (b - 1)) & !(b - 1)
}

#[inline(always)]
pub const fn rounddown(a: usize, b: usize) -> usize {
    a & !(b - 1)
}

#[inline(always)]
pub const fn is_rounded(a: usize, b: usize) -> bool {
    (a & (b - 1)) == 0
}

/// Returns whether `ptr` is cache-line aligned and lies within `.data.cpu_align_exclusive`.
#[cfg(ktest)]
pub fn is_in_cpu_align_exclusive<T: ?Sized>(ptr: *const T) -> bool {
    // SAFETY: `__start_rust_lock_classes` is a linker-script boundary symbol defined by
    // `PROVIDE_HIDDEN(__start_rust_lock_classes = .)` in `zircon/kernel/kernel.ld` immediately
    // after `*(.data.cpu_align_exclusive)` and its alignment padding. Typing it as a
    // 1-byte-aligned zero-sized `[u8; 0]` static and observing only its address via `&raw const`
    // cannot violate alignment or dereferenceability requirements.
    unsafe extern "C" {
        static __start_rust_lock_classes: [u8; 0];
    }

    // Pass the address through `black_box` so LLVM cannot constant-fold `is_rounded` using the
    // symbol's IR-level alignment attribute instead of checking the linked runtime address.
    let addr = black_box(ptr.addr());
    is_rounded(addr, MAX_CACHE_LINE)
        && addr >= (&raw const __data_start).addr()
        && addr < (&raw const __start_rust_lock_classes).addr()
}

#[cfg(ktest)]
/// Alignment and cache-line isolation unit tests.
#[unittest::suite(name = "align")]
mod tests {
    use core::ptr;
    use core::sync::atomic::AtomicU64;
    use unittest::{expect_false, expect_ne, expect_true};

    cpu_align_exclusive! {
        static TEST_EXCLUSIVE_A: AtomicU64 = AtomicU64::new(1);
        static TEST_EXCLUSIVE_B: AtomicU64 = AtomicU64::new(2);
    }

    static TEST_NON_EXCLUSIVE_C: AtomicU64 = AtomicU64::new(3);

    // SAFETY: `concurrent_chainlock_transaction_token_generator` is a static-storage-duration
    // C++ variable defined with C linkage (`extern "C"`) in `chainlock_transaction_common.cc`.
    // Typing it as a 1-byte-aligned zero-sized `[u8; 0]` static and observing only its address
    // via `&raw const` cannot violate alignment, size, or aliasing requirements.
    unsafe extern "C" {
        static concurrent_chainlock_transaction_token_generator: [u8; 0];
    }

    /// Verifies that `.data.cpu_align_exclusive` statics are cache-line aligned and isolated.
    #[test]
    fn cpu_align_exclusive_isolation() {
        let ptr_a = ptr::from_ref(TEST_EXCLUSIVE_A.get());
        let ptr_b = ptr::from_ref(TEST_EXCLUSIVE_B.get());
        let ptr_c = ptr::from_ref(&TEST_NON_EXCLUSIVE_C);
        let ptr_clt = &raw const concurrent_chainlock_transaction_token_generator;

        expect_true!(is_in_cpu_align_exclusive(ptr_a));
        expect_true!(is_in_cpu_align_exclusive(ptr_b));
        expect_true!(is_in_cpu_align_exclusive(ptr_clt));
        expect_false!(is_in_cpu_align_exclusive(ptr_c));

        // Pass each address through `black_box` so LLVM cannot fold pairwise cache-line checks
        // using IR-level `align` metadata and distinct-global non-equality assumptions.
        let addr_a = black_box(ptr_a.addr());
        let addr_b = black_box(ptr_b.addr());
        let addr_c = black_box(ptr_c.addr());
        let addr_clt = black_box(ptr_clt.addr());

        expect_ne!(addr_a / MAX_CACHE_LINE, addr_b / MAX_CACHE_LINE);
        expect_ne!(addr_a / MAX_CACHE_LINE, addr_c / MAX_CACHE_LINE);
        expect_ne!(addr_a / MAX_CACHE_LINE, addr_clt / MAX_CACHE_LINE);
        expect_ne!(addr_b / MAX_CACHE_LINE, addr_c / MAX_CACHE_LINE);
        expect_ne!(addr_b / MAX_CACHE_LINE, addr_clt / MAX_CACHE_LINE);
        expect_ne!(addr_clt / MAX_CACHE_LINE, addr_c / MAX_CACHE_LINE);
    }
}
