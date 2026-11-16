// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Pool is a container of contiguous physical memory ranges that tracks physical memory and
//! allocates available regions of RAM among them.

use core::marker;
use core::mem::MaybeUninit;
use core::pin::Pin;
use pin_init::{PinInit, pin_data, pin_init_from_closure, pinned_drop};

use crate::range::*;

// Symbols defined in the C++ memalloc static library which wrap the C++ pool interface.
unsafe extern "C" {
    #[cfg(test)]
    fn cpp_new_test_pool(pool: *mut bindings::memalloc_Pool);
    fn cpp_new_pool(pool: *mut bindings::memalloc_Pool);
    fn cpp_destroy_pool(pool: *mut bindings::memalloc_Pool);
    fn cpp_new_range_iteration_context(
        ranges: *mut Range,
        size: usize,
        out: *mut bindings::memalloc_internal_RangeIterationContext,
    );
    fn cpp_pool_init(
        pool: *mut bindings::memalloc_Pool,
        state: *mut bindings::memalloc_internal_RangeIterationContext,
        state_count: usize,
        default_min_addr: u64,
        default_max_addr: u64,
    ) -> bool;
    fn cpp_pool_empty(pool: *const bindings::memalloc_Pool) -> bool;
    fn cpp_pool_size(pool: *const bindings::memalloc_Pool) -> usize;
    fn cpp_pool_begin(
        pool: *const bindings::memalloc_Pool,
        out: *mut bindings::memalloc_PoolIteratorState,
    );
    fn cpp_pool_iter_next(
        pool: *const bindings::memalloc_Pool,
        state: *mut bindings::memalloc_PoolIteratorState,
    ) -> *const Range;
}

/// The memory pool.
///
/// For now, the pool is directly managed by C++ logic, and so we wrap a bindgen binding `inner`
/// to the C++ object.  All methods on `Pool` from Rust will be passed `inner` so that it may be
/// forwarded back to C++.
///
/// `inner` is a self-referential struct on account of its use of doubly-linked lists.  Since
/// bindgen cant capture that invariant, we manually make Pool !Unpin by giving it the `_pin`
/// field.
#[pin_data(PinnedDrop)]
pub struct Pool {
    inner: bindings::memalloc_Pool,
    #[pin]
    _pin: marker::PhantomPinned,
}

impl Pool {
    pub const BOOKKEEPING_CHUNK_SIZE: u64 = bindings::memalloc_Pool_kBookkeepingChunkSize;
    pub const DEFAULT_MIN_ADDR: u64 = bindings::memalloc_Pool_kDefaultMinAddr;
    pub const DEFAULT_MAX_ADDR: u64 = bindings::memalloc_Pool_kDefaultMaxAddr;

    /// Construct an empty, uninitialized pool.
    pub fn uninit() -> impl PinInit<Self> {
        unsafe {
            pin_init_from_closure(|slot: *mut Self| {
                cpp_new_pool(&raw mut (*slot).inner);
                Ok(())
            })
        }
    }

    /// Initialize the pool given a memory map.
    ///
    /// The memory map is supplied in two pieces: first `zbi_ranges`, and second
    /// `preallocated_ranges`.  `zbi_ranges` is supplied by a ZBI or synthesized from a legacy
    /// booting protocol, while `preallocated_ranges` could consist of other auxiliary reserved
    /// areas known to be in use at the time of initialization (e.g., a phys program's own load
    /// image and the data ZBI itself).
    ///
    /// Reserved ranges merely exist for the convenience of bootloaders: they represent holes to be
    /// punched out of free RAM ranges in the initialization.  So, pool does not explicitly track
    /// reserved ranges.
    ///
    /// `default_min_addr` and `default_max_addr` set the default lower and upper address bounds on
    /// memory the pool may allocate, including where `init` places the pool's initial internal
    /// bookkeeping.  When `None`, they default to [`Self::DEFAULT_MIN_ADDR`] and
    /// [`Self::DEFAULT_MAX_ADDR`], respectively.  Tracked free RAM outside these bounds is still
    /// retained by the pool.
    ///
    /// # Errors
    ///
    /// [`PoolError`] - There is insufficient free RAM within the default bounds to use for the
    /// pool's initial bookkeeping.
    ///
    /// # Panics
    ///
    /// Panics if:
    ///
    ///  * The lower bound, specified or implicit, is greater than the upper bound, specified or
    ///    implicit.
    ///  * Any range in `preallocated_ranges` does not have an allocated type.
    ///  * Any range in `preallocated_ranges` overlaps with another range in `preallocated_ranges`
    ///    of a different allocated type, or with a reserved or peripheral range in `zbi_ranges`.
    ///
    pub fn init(
        self: Pin<&mut Self>,
        zbi_ranges: &mut [zbi::MemRange],
        preallocated_ranges: &mut [Range],
        default_min_addr: Option<u64>,
        default_max_addr: Option<u64>,
    ) -> Result<(), PoolError> {
        let min_addr = default_min_addr.unwrap_or(Self::DEFAULT_MIN_ADDR);
        let max_addr = default_max_addr.unwrap_or(Self::DEFAULT_MAX_ADDR);
        assert!(min_addr <= max_addr);
        assert!(preallocated_ranges.iter().all(|r| r.ty().is_allocated()));

        let ranges = [Range::slice_from_zbi_mem_ranges(zbi_ranges), preallocated_ranges];
        let mut state = ranges.map(|slice| {
            let mut ctx =
                MaybeUninit::<bindings::memalloc_internal_RangeIterationContext>::uninit();
            unsafe {
                cpp_new_range_iteration_context(slice.as_mut_ptr(), slice.len(), ctx.as_mut_ptr());
                ctx.assume_init()
            }
        });
        let ok = unsafe {
            cpp_pool_init(
                &mut self.get_unchecked_mut().inner,
                state.as_mut_ptr(),
                state.len(),
                min_addr,
                max_addr,
            )
        };
        if ok { Ok(()) } else { Err(PoolError) }
    }

    /// Yields true if there are no ranges tracked by the pool.
    pub fn is_empty(self: Pin<&Self>) -> bool {
        unsafe { cpp_pool_empty(&self.inner) }
    }

    /// The number of ranges tracked by the pool.
    pub fn len(self: Pin<&Self>) -> usize {
        unsafe { cpp_pool_size(&self.inner) }
    }

    /// Borrow the pool as an iterator to enable searching through the pool's ranges.
    pub fn iter(self: Pin<&Self>) -> PoolIterator<'_> {
        PoolIterator::new(self)
    }
}

#[pinned_drop]
impl PinnedDrop for Pool {
    fn drop(self: Pin<&mut Self>) {
        unsafe { cpp_destroy_pool(&mut self.get_unchecked_mut().inner) };
    }
}

// TODO(https://fxbug.dev/570652165): After the port of Pool into Rust, revisit the need to
// introduce new PoolError variants to capture all the failure modes of every pool operation--
// rather than having just one generic failure signal.
/// Error returned when an operation on a [`Pool`] fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolError;

/// The pool iterator.
///
/// All ranges tracked by the pool are normalized with respect to each other-- which means there
/// are no overlapping ranges, they are lexicographically sorted, and they are maximally
/// contiguous.
pub struct PoolIterator<'a> {
    pool: Pin<&'a Pool>,
    state: bindings::memalloc_PoolIteratorState,
}

impl<'a> PoolIterator<'a> {
    fn new(pool: Pin<&'a Pool>) -> Self {
        let mut state = MaybeUninit::<bindings::memalloc_PoolIteratorState>::uninit();
        let state = unsafe {
            cpp_pool_begin(&pool.inner, state.as_mut_ptr());
            state.assume_init()
        };
        Self { pool, state }
    }
}

impl Iterator for PoolIterator<'_> {
    type Item = Range;

    fn next(&mut self) -> Option<Range> {
        let ptr = unsafe { cpp_pool_iter_next(&self.pool.inner, &mut self.state) };
        if ptr.is_null() {
            None
        } else {
            // Safety: The Rust Range type is ABI compatible with the C++ Range type.
            Some(unsafe { *ptr })
        }
    }
}

// Safety: `Pool` maintains its ranges in normalized order at all times.
unsafe impl NormalizedRangeIterator for PoolIterator<'_> {}

#[cfg(test)]
mod tests {
    use super::*;
    use pin_init::stack_pin_init;

    // Range type abbreviations used in test diagrams:
    //
    //   FR - FreeRam
    //   P  - Peripheral
    //   R  - Reserved
    //   PB - PoolBookkeeping

    const DEFAULT_MIN_ADDR: u64 = 0;

    // A constructor for a zbi memory range.
    const fn new_zbi_range(paddr: u64, length: u64, ty: zbi::MemType) -> zbi::MemRange {
        zbi::MemRange { paddr, length, r#type: ty, reserved: 0 }
    }

    // A wrapper around the `cpp_new_test_pool` binding.
    fn uninit_test_pool() -> impl PinInit<Pool> {
        unsafe {
            pin_init_from_closure(|slot: *mut Pool| {
                cpp_new_test_pool(&raw mut (*slot).inner);
                Ok(())
            })
        }
    }

    // A newly constructed pool is empty.
    #[test]
    fn uninit_pool_is_empty() {
        stack_pin_init!(let pool = Pool::uninit());
        assert!(pool.as_ref().is_empty());
        assert_eq!(pool.as_ref().len(), 0);
        assert_eq!(pool.as_ref().iter().next(), None);
    }

    // Initializing a pool with an empty memory map results in an error, and an empty pool.
    #[test]
    fn no_input_memory() {
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_err());

        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), None);
    }

    // Initializing a pool with no free RAM results in an error and an empty pool.
    //
    // Input:  [ R | P ]
    // Output: Err
    #[test]
    fn no_ram() {
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [
            new_zbi_range(0, 0x1000, zbi::MemType::Reserved),
            new_zbi_range(0x1000, 0x1000, zbi::MemType::Peripheral),
        ];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_err());

        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), None);
    }

    // Initializing a pool where the input memory map doesn't have enough free RAM for its own
    // bookkeeping results in an error and an empty pool.
    #[test]
    fn too_little_ram() {
        //         |------|------|
        // Input:  [ FR  ]
        // Output: Err
        {
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [new_zbi_range(0, 0xfff, zbi::MemType::Ram)];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_err());

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), None);
        }

        //         |---------------|---------------|
        // Input:  [       R       |   FR  ]
        //                 [ R |FR]
        //
        // Output: Err
        {
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [
                new_zbi_range(0, 0x1000, zbi::MemType::Reserved),
                new_zbi_range(0x1000, 0x800, zbi::MemType::Ram),
                new_zbi_range(0x800, 0x400, zbi::MemType::Reserved),
                new_zbi_range(0xc00, 0x200, zbi::MemType::Ram),
            ];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_err());

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), None);
        }
    }

    // Bookkeeping placement tests.
    #[test]
    fn bookkeeping() {
        // Bookkeeping placement for one page of free RAM.
        //
        //         |-----|
        // Input:  [ FR  ]
        // Output: [ PB  ]
        {
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [new_zbi_range(0, 0x1000, zbi::MemType::Ram)];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), None);
        }

        // Bookkeeping prefers the first pages available in the selected free RAM it is placed.
        //
        //         |-----|-----|
        // Input:  [    FR     ]
        // Output: [ PB  | FR  ]
        {
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [new_zbi_range(0, 0x2000, zbi::MemType::Ram)];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::FreeRam)));
            assert_eq!(iter.next(), None);
        }

        // Bookkeeping placement can only occur within free RAM pages.
        //
        //         |-----|-----|
        // Input:  [  P  | FR  ]
        // Output: [  P  | PB  ]
        {
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [
                new_zbi_range(0, 0x1000, zbi::MemType::Peripheral),
                new_zbi_range(0x1000, 0x1000, zbi::MemType::Ram),
            ];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::Peripheral)));
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), None);
        }

        // Bookkeeping is page aligned.
        //
        //         |-------|-------|
        // Input:      [     FR    ]
        // Output:     [FR |  PB   ]
        {
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [new_zbi_range(0x800, 0x1800, zbi::MemType::Ram)];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0x800, 0x800, Type::FreeRam)));
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), None);
        }

        // Bookkeeping placement is resolved after the input memory ranges have been normalized.
        //
        //         |-------|-------|-------|
        // Input:  [      FR       |  FR   ]
        //             [   P   ]
        //
        // Output: [FR |   P   |FR |  PB   ]
        {
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [
                new_zbi_range(0, 0x2000, zbi::MemType::Ram),
                new_zbi_range(0x800, 0x1000, zbi::MemType::Peripheral),
                new_zbi_range(0x2000, 0x1000, zbi::MemType::Ram),
            ];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x800, Type::FreeRam)));
            assert_eq!(iter.next(), Some(Range::new(0x800, 0x1000, Type::Peripheral)));
            assert_eq!(iter.next(), Some(Range::new(0x1800, 0x800, Type::FreeRam)));
            assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), None);
        }
    }

    // Reserved ranges in the input beget implicit holes in the ranges stored by the pool.
    #[test]
    fn reserved_ranges_are_not_explicitly_tracked() {
        //         |-----|-----|-----|
        // Input:  [  R  ]
        //         [       FR        ]
        //
        // Output:       [ PB  | FR  ]
        {
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [
                new_zbi_range(0, 0x1000, zbi::MemType::Reserved),
                new_zbi_range(0, 0x3000, zbi::MemType::Ram),
            ];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::FreeRam)));
            assert_eq!(iter.next(), None);
        }

        //         |-----|-----|-----|
        // Input:  [       FR        ]
        //               [  R  ]
        //
        // Output: [ PB  ]     [ FR  ]
        {
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [
                new_zbi_range(0, 0x3000, zbi::MemType::Ram),
                new_zbi_range(0x1000, 0x1000, zbi::MemType::Reserved),
            ];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::FreeRam)));
            assert_eq!(iter.next(), None);
        }

        //         |-----|-----|-----|
        // Input:  [       FR        ]
        //                     [  R  ]
        //
        // Output: [ PB  | FR  ]
        {
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [
                new_zbi_range(0, 0x3000, zbi::MemType::Ram),
                new_zbi_range(0x2000, 0x1000, zbi::MemType::Reserved),
            ];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::FreeRam)));
            assert_eq!(iter.next(), None);
        }
    }
}
