// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Pool is a container of contiguous physical memory ranges that tracks physical memory and
//! allocates available regions of RAM among them.

use core::fmt::{self, Write};
use core::marker::PhantomData;
use core::mem::{MaybeUninit, offset_of};
use core::pin::Pin;
use core::ptr::NonNull;

use pin_init::{PinInit, pin_data, pin_init_from_closure, pinned_drop};
use zr::{Opaque, static_assert};

use crate::algorithm::NormalizedInputRanges;
use crate::list::{CursorMut, List, ListNode};
use crate::range::*;

// Symbols defined in the C++ memalloc static library which wrap the C++ pool interface.
unsafe extern "C" {
    #[cfg(test)]
    fn cpp_new_test_pool(pool: *mut bindings::memalloc_Pool);
    fn cpp_new_pool(pool: *mut bindings::memalloc_Pool);
    fn cpp_destroy_pool(pool: *mut bindings::memalloc_Pool);
    fn cpp_pool_access_callback(pool: *mut bindings::memalloc_Pool, addr: u64, size: u64);
    fn cpp_pool_bookkeeping_pointer(
        pool: *mut bindings::memalloc_Pool,
        addr: u64,
        size: u64,
    ) -> *mut u8;
    fn cpp_pool_empty(pool: *const bindings::memalloc_Pool) -> bool;
    fn cpp_pool_begin(
        pool: *const bindings::memalloc_Pool,
        out: *mut bindings::memalloc_PoolIteratorState,
    );
    fn cpp_pool_iter_next(state: *mut bindings::memalloc_PoolIteratorState) -> *const Range;
    fn cpp_pool_iter_next_back(state: *mut bindings::memalloc_PoolIteratorState) -> *const Range;
    fn cpp_set_access_callback(pool: *mut bindings::memalloc_Pool, cb: extern "C" fn(u64, u64));
    fn cpp_pool_coalesce_peripherals(
        pool: *mut bindings::memalloc_Pool,
        alignments: *const usize,
        count: usize,
    ) -> bool;
}

/// A pool node.
///
/// This type is meant to hold the range information of a range tracked by the node, as well as the
/// link (pointers to prev and next) linking the node to an intrusve linked list (either `ranges`
/// or `unused`).
#[repr(C)]
#[pin_data]
struct PoolNode {
    range: MaybeUninit<Range>,
    #[pin]
    link: ListNode<PoolNode>,
}

static_assert!(size_of::<PoolNode>() == size_of::<bindings::memalloc_Pool_Node>());
static_assert!(align_of::<PoolNode>() == align_of::<bindings::memalloc_Pool_Node>());
static_assert!(offset_of!(PoolNode, range) == offset_of!(bindings::memalloc_Pool_Node, _base));
static_assert!(offset_of!(PoolNode, link) == offset_of!(bindings::memalloc_Pool_Node, node_));

impl PoolNode {
    /// Set the `range` field of the node.
    fn set_range(self: Pin<&mut Self>, range: Range) {
        debug_assert!(range.ty() != Type::Reserved);
        self.project().range.write(range);
    }
}

/// List of unused bookkeeping nodes owned by a [`Pool`].
#[repr(transparent)]
#[pin_data]
struct UnusedList {
    #[pin]
    list: List<NonNull<PoolNode>>,
}

impl UnusedList {
    /// Returns true if there are at least two unused nodes available.
    fn has_two_nodes(self: Pin<&mut Self>) -> bool {
        let mut cursor = self.project().list.cursor_front_mut();
        if cursor.get().is_none() {
            return false;
        }
        cursor.move_next();
        cursor.get().is_some()
    }

    /// Pop an unused node and initialize its range.
    ///
    /// # Errors
    ///
    /// [`PoolError`] - There are no unused nodes left.
    fn pop(self: Pin<&mut Self>, range: Range) -> Result<NonNull<PoolNode>, PoolError> {
        let mut node = self.project().list.pop_back().ok_or(PoolError)?;
        // SAFETY: `node` was popped from `list` and is unlinked, pinned, and exclusively owned.
        unsafe { Pin::new_unchecked(node.as_mut()) }.set_range(range);
        Ok(node)
    }

    /// Return an unlinked node to the back of the unused list.
    ///
    /// # Safety
    ///
    /// `node` must point to a valid, unlinked, pinned `PoolNode` that outlives the pool and is
    /// not accessed elsewhere while in the list.
    unsafe fn push_raw(self: Pin<&mut Self>, node: NonNull<PoolNode>) {
        // SAFETY: Callers guarantee `node` satisfies `List::push_back_raw`'s preconditions.
        unsafe { self.project().list.push_back_raw(node) };
    }
}

/// The pool cursor.
///
/// This is the only object through which the contents of a [`Pool`] can be edited after init() has
/// been called.  It mutably borrows all the necessary fields of a Pool, and exposes methods to
/// walk the ranges tracked by a Pool, insert new ranges, edit ranges, etc.
///
/// The pool cursor goes out of scope when it is navigated past the last range tracked by the pool.
struct PoolCursor<'a> {
    cursor: CursorMut<'a, NonNull<PoolNode>>,
    index: usize,
    unused: Pin<&'a mut UnusedList>,
    num_ranges: &'a mut usize,
}

impl PoolCursor<'_> {
    /// Get the underlying range currently pointed at by the cursor.
    fn range(&self) -> Range {
        // SAFETY: Every node in `ranges` has its `range` field initialized before insertion.
        unsafe { self.cursor.get().unwrap().range.assume_init() }
    }

    /// Set the underlying range pointed at by the cursor.
    fn set_range(&mut self, range: Range) {
        self.cursor.get_mut().unwrap().set_range(range);
    }

    /// Set the type of the range pointed at by the cursor.
    fn set_type(&mut self, ty: Type) {
        let range = self.range();
        self.set_range(Range::new(range.addr(), range.size(), ty));
    }

    /// Advance to the next range.
    fn into_next(mut self) -> Option<Self> {
        self.cursor.move_next();
        self.index += 1;
        self.cursor.get().is_some().then_some(self)
    }

    /// Move back to the previous range.
    fn into_prev(mut self) -> Option<Self> {
        if self.index == 0 {
            return None;
        }
        self.cursor.move_prev();
        self.index -= 1;
        Some(self)
    }

    /// Get the previous range, or None if at the front.
    fn get_prev(&mut self) -> Option<Range> {
        if self.index == 0 {
            return None;
        }
        self.cursor.move_prev();
        let prev = self.range();
        self.cursor.move_next();
        Some(prev)
    }

    /// Get the next range, or None if at the back.
    fn get_next(&mut self) -> Option<Range> {
        self.cursor.move_next();
        let next = self.cursor.get().is_some().then(|| self.range());
        self.cursor.move_prev();
        next
    }

    /// Set the previous range, or do nothing if at the front.
    fn set_prev(&mut self, range: Range) {
        if self.index == 0 {
            return;
        }
        self.cursor.move_prev();
        self.set_range(range);
        self.cursor.move_next();
    }

    /// Set the next range, or do nothing if at the back.
    fn set_next(&mut self, range: Range) {
        self.cursor.move_next();
        if self.cursor.get().is_some() {
            self.set_range(range);
        }
        self.cursor.move_prev();
    }

    /// Remove the previous range, or do nothing if at the front.
    fn remove_prev(&mut self) {
        if self.index == 0 {
            return;
        }
        self.cursor.move_prev();
        self.index -= 1;
        let node = self.cursor.erase().unwrap();
        *self.num_ranges -= 1;
        // SAFETY: `node` was unlinked from `ranges` and is pinned for the lifetime of the pool.
        unsafe { self.unused.as_mut().push_raw(node) };
    }

    /// Remove the next range, or do nothing if at the back.
    fn remove_next(&mut self) {
        self.cursor.move_next();
        if let Some(node) = self.cursor.erase() {
            *self.num_ranges -= 1;
            // SAFETY: `node` was unlinked from `ranges` and is pinned for the lifetime of the pool.
            unsafe { self.unused.as_mut().push_raw(node) };
        }
        self.cursor.move_prev();
    }

    /// Insert a range before the range pointed at by the cursor.
    ///
    /// # Errors
    ///
    /// [`PoolError`] - There are no unused nodes left to use.
    fn insert_before(&mut self, range: Range) -> Result<(), PoolError> {
        let node = self.unused.as_mut().pop(range)?;
        *self.num_ranges += 1;
        // SAFETY: `node` is pinned in bookkeeping memory for the lifetime of the pool.
        unsafe { self.cursor.insert_before_raw(node) };
        self.index += 1;
        Ok(())
    }

    /// Insert a range after the range pointed at by the cursor.
    ///
    /// # Errors
    ///
    /// [`PoolError`] - There are no unused nodes left to use.
    fn insert_after(&mut self, range: Range) -> Result<(), PoolError> {
        let node = self.unused.as_mut().pop(range)?;
        *self.num_ranges += 1;
        // SAFETY: `node` is pinned in bookkeeping memory for the lifetime of the pool.
        unsafe { self.cursor.insert_after_raw(node) };
        Ok(())
    }

    /// Coalesce the range pointed at by the cursor with its previous and next neighbors if they
    /// are adjacent and of the same type.
    fn coalesce(&mut self) {
        let mut curr = self.range();
        if let Some(prev) = self.get_prev()
            && prev.ty() == curr.ty()
            && prev.end() == curr.addr()
        {
            curr = Range::new(prev.addr(), prev.size() + curr.size(), curr.ty());
            self.set_range(curr);
            self.remove_prev();
        }
        if let Some(next) = self.get_next()
            && next.ty() == curr.ty()
            && curr.end() == next.addr()
        {
            curr = Range::new(curr.addr(), curr.size() + next.size(), curr.ty());
            self.set_range(curr);
            self.remove_next();
        }
    }

    /// Fallibly insert a subrange contained in the range pointed at by the cursor.
    ///
    /// # Panics
    ///
    /// Panics if `range` is not contained by the cursor's range.
    ///
    /// # Errors
    ///
    /// [`PoolError`] - There are no bookkeeping nodes left to track the new ranges created by this
    /// insertion.
    fn insert_subrange(&mut self, range: Range) -> Result<(), PoolError> {
        let containing = self.range();
        debug_assert!(range.size() > 0);
        assert!(containing.addr() <= range.addr() && range.end() <= containing.end());

        // Case 1: identity.
        //
        // Input:      <------------->
        // Containing: [             ]
        // Output:     [             ]
        if containing.addr() == range.addr() && containing.size() == range.size() {
            self.set_range(range);
        }
        // Case 2: aligned left.
        //
        // Input:      <--->
        // Containing: [             ]
        // Output:     [   ][        ]
        else if containing.addr() == range.addr() {
            debug_assert!(range.size() < containing.size());
            let after = Range::new(
                containing.addr() + range.size(),
                containing.size() - range.size(),
                containing.ty(),
            );
            self.insert_after(after)?;
            self.set_range(range);
        }
        // Case 3: aligned right.
        //
        // Input:                <--->
        // Containing: [             ]
        // Output:     [        ][   ]
        else if range.end() == containing.end() {
            debug_assert!(containing.addr() < range.addr());
            let before =
                Range::new(containing.addr(), containing.size() - range.size(), containing.ty());
            self.insert_before(before)?;
            self.set_range(range);
        }
        // Case 4: strictly contained.
        //
        // Input:           <--->
        // Containing: [             ]
        // Output:     [   ][   ][   ]
        else {
            debug_assert!(containing.addr() < range.addr());
            debug_assert!(range.end() < containing.end());
            if !self.unused.as_mut().has_two_nodes() {
                return Err(PoolError);
            }

            let before =
                Range::new(containing.addr(), range.addr() - containing.addr(), containing.ty());
            let after = Range::new(range.end(), containing.end() - range.end(), containing.ty());
            self.insert_before(before)?;
            self.insert_after(after)?;
            self.set_range(range);
        }

        Ok(())
    }
}

/// The memory pool.
///
/// This struct mirrors the exact layout of C++ `memalloc::Pool` (verified by `static_assert!`
/// below) so that fields can be accessed directly from Rust while unported methods still delegate
/// to C++ via FFI.
///
/// Because `unused` and `ranges` are self-referential intrusive doubly-linked lists (wrapped in
/// [`Opaque`], which is `!Unpin`), `Pool` is `!Unpin` and must remain pinned once initialized.
#[repr(C)]
#[pin_data(PinnedDrop)]
pub struct Pool {
    #[pin]
    bookkeeping_pointer: Opaque<bindings::memalloc_Pool_BookkeepingAddressToPointer>,
    #[pin]
    access_callback: Opaque<bindings::memalloc_Pool_AccessCallback>,
    #[pin]
    unused: UnusedList,
    #[pin]
    ranges: List<NonNull<PoolNode>>,
    default_min_addr: u64,
    default_max_addr: u64,
    num_ranges: usize,
}

// Ensure `Pool` has the same layout as C++ `memalloc::Pool`.
static_assert!(size_of::<Pool>() == size_of::<bindings::memalloc_Pool>());
static_assert!(align_of::<Pool>() == align_of::<bindings::memalloc_Pool>());
static_assert!(
    offset_of!(Pool, bookkeeping_pointer)
        == offset_of!(bindings::memalloc_Pool, bookkeeping_pointer_)
);
static_assert!(
    offset_of!(Pool, access_callback) == offset_of!(bindings::memalloc_Pool, access_callback_)
);
static_assert!(offset_of!(Pool, unused) == offset_of!(bindings::memalloc_Pool, unused_));
static_assert!(offset_of!(Pool, ranges) == offset_of!(bindings::memalloc_Pool, ranges_));
static_assert!(
    offset_of!(Pool, default_min_addr) == offset_of!(bindings::memalloc_Pool, default_min_addr_)
);
static_assert!(
    offset_of!(Pool, default_max_addr) == offset_of!(bindings::memalloc_Pool, default_max_addr_)
);
static_assert!(offset_of!(Pool, num_ranges) == offset_of!(bindings::memalloc_Pool, num_ranges_));

impl Pool {
    pub const BOOKKEEPING_CHUNK_SIZE: u64 = bindings::memalloc_Pool_kBookkeepingChunkSize;
    pub const DEFAULT_MIN_ADDR: u64 = bindings::memalloc_Pool_kDefaultMinAddr;
    pub const DEFAULT_MAX_ADDR: u64 = bindings::memalloc_Pool_kDefaultMaxAddr;

    /// Construct an empty, uninitialized pool.
    pub fn uninit() -> impl PinInit<Self> {
        unsafe {
            pin_init_from_closure(|slot: *mut Self| {
                cpp_new_pool(slot.cast());
                Ok(())
            })
        }
    }

    fn as_cpp_ptr(self: Pin<&Self>) -> *const bindings::memalloc_Pool {
        core::ptr::from_ref(self.get_ref()).cast()
    }

    fn as_cpp_mut_ptr(self: Pin<&mut Self>) -> *mut bindings::memalloc_Pool {
        unsafe { core::ptr::from_mut(self.get_unchecked_mut()).cast() }
    }

    /// Construct a [`PoolCursor`] pointing to the first Pool range.
    fn front_cursor(self: Pin<&mut Self>) -> Option<PoolCursor<'_>> {
        let this = self.project();
        let cursor = this.ranges.cursor_front_mut();
        cursor.get().is_some().then_some(PoolCursor {
            cursor,
            index: 0,
            unused: this.unused,
            num_ranges: this.num_ranges,
        })
    }

    /// Construct a [`PoolCursor`] pointing to the last Pool range.
    fn back_cursor(self: Pin<&mut Self>) -> Option<PoolCursor<'_>> {
        let mut cursor = self.front_cursor()?;
        while cursor.get_next().is_some() {
            cursor = cursor.into_next().unwrap();
        }
        Some(cursor)
    }

    /// Construct a [`PoolCursor`] pointing to the first Pool range matching `pred`.
    fn find_cursor(
        self: Pin<&mut Self>,
        mut pred: impl FnMut(&Range) -> bool,
    ) -> Option<PoolCursor<'_>> {
        let mut cursor = self.front_cursor();
        while let Some(c) = cursor {
            if pred(&c.range()) {
                return Some(c);
            }
            cursor = c.into_next();
        }
        None
    }

    /// Construct a [`PoolCursor`] pointing to the range in the pool containing the range specified
    /// by `addr` and `size`.
    ///
    /// If no range within the pool contains the one specified by `addr` and `size`, then the
    /// function returns `None`.
    ///
    /// # Panics
    ///
    /// Panics if `addr + size > u64::MAX`.
    fn get_cursor_at_range(self: Pin<&mut Self>, addr: u64, size: u64) -> Option<PoolCursor<'_>> {
        let range_end = addr.checked_add(size).expect("range end overflow");
        self.find_cursor(|r| r.addr() <= addr && addr < r.end() && range_end <= r.end())
    }

    /// Push a range onto the pool's `ranges` list.
    ///
    /// This is how the [`Pool`] adds its first set of tracked ranges during the initialization
    /// routine.  After the pool has been initialized, all further modifications to the tracked
    /// ranges are done through the [`PoolCursor`].
    ///
    /// # Errors
    ///
    /// [`PoolError`] - No unused nodes left.
    fn push_back(self: Pin<&mut Self>, range: Range) -> Result<(), PoolError> {
        let this = self.project();
        let node = this.unused.pop(range)?;
        *this.num_ranges += 1;
        // SAFETY: `node` pinned in bookkeeping memory for the lifetime of the pool.
        unsafe { this.ranges.push_back_raw(node) };
        Ok(())
    }

    /// Carve out pool nodes from a raw extent of memory, zero them, and add them to `unused`.
    ///
    /// # Safety
    ///
    ///  * The memory range specified by addr and size must be a valid, unused free RAM range
    ///    disjoint from all previously populated bookkeeping regions and other live allocations.
    ///
    ///  * The backing memory must remain valid, unmoved, and exclusively owned by the pool for at
    ///    least the lifetime of the pool.
    ///
    /// # Panics
    ///
    /// Panics if `addr + size > u64::MAX`.
    unsafe fn populate_as_bookkeeping(mut self: Pin<&mut Self>, addr: u64, size: u64) {
        assert!(addr.checked_add(size).is_some());
        unsafe {
            cpp_pool_access_callback(self.as_mut().as_cpp_mut_ptr(), addr, size);
        }
        let ptr =
            unsafe { cpp_pool_bookkeeping_pointer(self.as_mut().as_cpp_mut_ptr(), addr, size) };
        assert!(!ptr.is_null());
        assert!(ptr.cast::<PoolNode>().is_aligned());
        let len = usize::try_from(size).expect("bookkeeping size exceeds usize");
        debug_assert!(ptr.addr().checked_add(len).is_some());

        // Zero the region so each node's intrusive list state starts unlinked.
        //
        // SAFETY: `ptr` points to a non-null, exclusively owned writable region of `len` bytes.
        unsafe { ptr.write_bytes(0, len) };

        let mut this = self.project();
        let node_size = size_of::<PoolNode>();
        let mut current = ptr;
        let mut remaining = len;
        while remaining >= node_size {
            // SAFETY: `current` will be pinned in bookkeeping memory for the lifetime of the pool.
            unsafe {
                this.unused.as_mut().push_raw(NonNull::new_unchecked(current.cast::<PoolNode>()));
            }
            // SAFETY: `remaining >= node_size`.
            current = unsafe { current.add(node_size) };
            remaining -= node_size;
        }
    }

    /// Fallibly insert a subrange to be tracked by the pool.
    ///
    /// This is used to effectively change the type of a subrange of a range tracked by the pool,
    /// thereby creating a new range from an existing one.
    ///
    /// # Panics
    ///
    /// Panics if the range is not contained by an existing range.
    ///
    /// # Errors
    ///
    /// [`PoolError`] - There are no bookkeeping nodes left to track the new ranges created by this
    /// insertion.
    fn insert_subrange(self: Pin<&mut Self>, range: Range) -> Result<(), PoolError> {
        let mut cursor = self
            .get_cursor_at_range(range.addr(), range.size())
            .expect("subrange is not contained in any tracked range");
        cursor.insert_subrange(range)?;
        cursor.coalesce();
        Ok(())
    }

    /// Find an address in a free RAM range we can use to allocate `size` bytes.
    ///
    /// This address will be a multiple of `alignment`, and must be within `max_addr` and
    /// `min_addr`.  If no address can be found which satisfies the constraint, `None` is returned.
    ///
    /// # Safety-usable invariant
    ///
    /// If `Some(addr)` is returned, the following is ensured:
    ///
    /// * `addr` is a multiple of `alignment`
    ///
    /// * `addr + size` does not overflow
    ///
    /// * the range from `addr` to `addr + size` lies wholly within a tracked free RAM range in
    ///   `self`, so it is valid, unused free RAM disjoint from all other live allocations.
    ///
    /// # Panics
    ///
    /// Panics if `size` is 0, `alignment` is not a power of two, and if `min_addr > max_addr`.
    fn find_allocatable(
        self: Pin<&Self>,
        size: u64,
        alignment: u64,
        min_addr: u64,
        max_addr: u64,
    ) -> Option<u64> {
        assert!(size > 0);
        assert!(alignment.is_power_of_two());
        assert!(min_addr <= max_addr);
        if size - 1 > max_addr - min_addr {
            return None;
        }

        // We use a simple first-fit approach, ultimately assuming that allocation patterns will
        // not create a lot of fragmentation.
        for range in self.iter() {
            if range.ty() != Type::FreeRam || range.end() <= min_addr {
                continue;
            }
            if range.addr() > max_addr {
                break;
            }

            // Take the earliest aligned address in the range which is larger than `min_addr`.
            let aligned = range.addr().max(min_addr).checked_next_multiple_of(alignment)?;
            // If we have already aligned past u64::MAX or `max_addr`, then the same will be true
            // about subsequent ranges, so we can short-circuit now.
            if aligned > max_addr || max_addr - aligned < size - 1 {
                break;
            }
            if aligned >= range.end() || range.end() - aligned < size {
                continue;
            }
            return Some(aligned);
        }

        None
    }

    /// Attempt to ensure that at least two unused bookkeeping nodes are available.
    ///
    /// If there isn't at least two unused nodes, and there is enough space to allocate a
    /// bookkeeping chunk, this function makes it so that space is tracked as bookkeeping.
    /// Otherwise, nothing happens.
    fn try_to_ensure_two_bookkeeping_nodes(mut self: Pin<&mut Self>) {
        if self.as_mut().project().unused.has_two_nodes() {
            return;
        }
        let Some(addr) = self.as_ref().find_allocatable(
            Self::BOOKKEEPING_CHUNK_SIZE,
            Self::BOOKKEEPING_CHUNK_SIZE,
            self.default_min_addr,
            self.default_max_addr,
        ) else {
            return;
        };

        // SAFETY: By find_allocatable()'s safety-usable invariant, `addr` through
        // `addr + Self::BOOKKEEPING_CHUNK_SIZE` is a valid free RAM range.  We immediately track
        // it as bookkeeping so the backing memory remains valid and unmoved for its lifetime.
        unsafe { self.as_mut().populate_as_bookkeeping(addr, Self::BOOKKEEPING_CHUNK_SIZE) };

        let bookkeeping = Range::new(addr, Self::BOOKKEEPING_CHUNK_SIZE, Type::PoolBookkeeping);
        self.as_mut()
            .insert_subrange(bookkeeping)
            .expect("`bookkeeping` is not tracked by the pool.");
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
    /// bookkeeping.  Free RAM outside these bounds is still tracked by the pool.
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
    ///
    ///  * Any range in `preallocated_ranges` does not have an allocated type.
    ///
    ///  * Any range in `preallocated_ranges` overlaps with another range in `preallocated_ranges`
    ///    of a different allocated type, or with a reserved or peripheral range in `zbi_ranges`.
    pub fn init(
        mut self: Pin<&mut Self>,
        zbi_ranges: &mut [zbi::MemRange],
        preallocated_ranges: &mut [Range],
        default_min_addr: Option<u64>,
        default_max_addr: Option<u64>,
    ) -> Result<(), PoolError> {
        let min_addr = default_min_addr.unwrap_or(Self::DEFAULT_MIN_ADDR);
        let max_addr = default_max_addr.unwrap_or(Self::DEFAULT_MAX_ADDR);
        assert!(min_addr <= max_addr);

        let input_ranges = NormalizedInputRanges::new(zbi_ranges, preallocated_ranges);

        // Count total number of tracked ranges.
        let num_ranges = input_ranges.clone().filter(|range| range.ty() != Type::Reserved).count();

        // The number of bookkeeping nodes needed to track the ranges is `num_ranges + 2`.
        //
        // We need the extra two nodes to account for the bookkeeping range.
        let bookkeeping_nodes = (num_ranges as u64).checked_add(2).ok_or(PoolError)?;

        // Get the page-aligned size-in-bytes the bookkeeping nodes require.
        let bookkeeping_bytes =
            bookkeeping_nodes.checked_mul(size_of::<PoolNode>() as u64).ok_or(PoolError)?;
        let bookkeeping_size = bookkeeping_bytes
            .checked_next_multiple_of(Self::BOOKKEEPING_CHUNK_SIZE)
            .ok_or(PoolError)?;

        // Find a place for the bookkeeping.
        let bookkeeping_addr = input_ranges
            .clone()
            .filter(|range| range.ty() == Type::FreeRam)
            .find_map(|range| {
                let start = range.addr().max(min_addr);
                let end = range.end().min(max_addr);
                let aligned_start = start.checked_next_multiple_of(Self::BOOKKEEPING_CHUNK_SIZE)?;
                (aligned_start < end && end - aligned_start >= bookkeeping_size)
                    .then_some(aligned_start)
            })
            .ok_or(PoolError)?;

        // Prepare the bookkeeping space.
        //
        // SAFETY: The range specified by `bookkeeping_addr` and `bookkeeping_size` is a valid free
        // RAM range.  We track the memory as bookkeeping later on, so it is guaranteed to not be
        // moved or otherwise interfered with.
        unsafe { self.as_mut().populate_as_bookkeeping(bookkeeping_addr, bookkeeping_size) };

        // Add a pool node in the `ranges` list for each tracked range.
        for range in input_ranges {
            if range.ty() == Type::Reserved {
                continue;
            }
            self.as_mut().push_back(range)?;
        }

        // Track the bookkeeping pages as bookkeeping.
        let bookkeeping = Range::new(bookkeeping_addr, bookkeeping_size, Type::PoolBookkeeping);
        self.as_mut().insert_subrange(bookkeeping)?;

        // Set default min and max addr.
        let this = self.project();
        *this.default_min_addr = min_addr;
        *this.default_max_addr = max_addr;
        Ok(())
    }

    /// Yields true if there are no ranges tracked by the pool.
    pub fn is_empty(self: Pin<&Self>) -> bool {
        unsafe { cpp_pool_empty(self.as_cpp_ptr()) }
    }

    /// The number of ranges tracked by the pool.
    pub fn len(self: Pin<&Self>) -> usize {
        self.num_ranges
    }

    /// Borrow the pool as an iterator to enable searching through the pool's ranges.
    pub fn iter(self: Pin<&Self>) -> PoolIterator<'_> {
        PoolIterator::new(self)
    }

    /// Sets an allocation callback to make address ranges used by the pool accessible, including
    /// both internal bookkeeping and allocated ranges.
    ///
    /// This may be called before [`Pool::init`].
    pub fn set_access_callback(self: Pin<&mut Self>, cb: extern "C" fn(u64, u64)) {
        unsafe { cpp_set_access_callback(self.as_cpp_mut_ptr(), cb) };
    }

    /// Attempt to allocate physical memory.
    ///
    /// The caller supplies the type, size, and alignment of the range of physical memory they wish
    /// to allocate.  Any returned address is garunteed to be nonzero.
    ///
    /// # Errors
    ///
    /// [`PoolError`] - There is insufficient free RAM to to track any new ranges, or there is no
    /// free RAM that meets the given constraints.
    ///
    /// # Panics
    ///
    /// Panics if `ty` is not an allocated type, `size == 0`, or `alignment` is not a power of two.
    pub fn allocate(
        self: Pin<&mut Self>,
        ty: Type,
        size: u64,
        alignment: u64,
    ) -> Result<u64, PoolError> {
        self.allocate_with_bounds(ty, size, alignment, None, None)
    }

    /// Attempt to allocate physical memory, and specify bounds on where the allocation can go.
    ///
    /// The caller supplies the type, size, and alignment of the range of physical memory they wish
    /// to allocate.  They may optionally supply maximum and minimum bounds beyond which no
    /// allocation should be made.  These supplied bounds override the default bounds of the pool,
    /// otherwise the default bounds are assumed.  Any returned address is garunteed to be nonzero.
    ///
    /// # Errors
    ///
    /// [`PoolError`] - There is insufficient free RAM to to track any new ranges, or there is no
    /// free RAM that meets the given constraints.
    ///
    /// # Panics
    ///
    /// Panics if `ty` is not an allocated type, `size == 0`, `alignment` is not a power of two, or
    /// if the lower bound, specified or implicit, is greater than the upper bound, specified or
    /// implicit.
    pub fn allocate_with_bounds(
        mut self: Pin<&mut Self>,
        ty: Type,
        size: u64,
        alignment: u64,
        min_addr: Option<u64>,
        max_addr: Option<u64>,
    ) -> Result<u64, PoolError> {
        assert!(ty.is_allocated());
        assert!(size > 0);
        assert!(alignment.is_power_of_two());
        let min_addr = min_addr.unwrap_or(self.default_min_addr);
        let max_addr = max_addr.unwrap_or(self.default_max_addr);
        assert!(min_addr <= max_addr);

        // In case this allocation splits a free RAM range into two, we'd like to ensure that there
        // are at least two bookkeeping nodes available.  If this silently fails, we still might
        // only need one bookkeeping node to perform the allocation, so we can proceed.
        self.as_mut().try_to_ensure_two_bookkeeping_nodes();

        let addr =
            self.as_ref().find_allocatable(size, alignment, min_addr, max_addr).ok_or(PoolError)?;

        self.as_mut().insert_subrange(Range::new(addr, size, ty))?;

        // SAFETY: `self` is an exclusively borrowed `Pool` and `addr..addr + size` is allocated.
        unsafe { cpp_pool_access_callback(self.as_mut().as_cpp_mut_ptr(), addr, size) };
        Ok(addr)
    }

    /// Attempt to free a subrange of a previously allocated range.
    ///
    /// The subrange, if found, is updated to have type free RAM.  Freeing a range already tracked
    /// as free RAM is a no-op.
    ///
    /// # Errors
    ///
    /// [`PoolError`] - There is insufficient memory to track the new (subdivided) ranges of memory
    /// that would result from freeing.
    ///
    /// # Panics
    ///
    /// Panics if `addr + size > u64::MAX`, or if `size > 0` and the range is not contained in a
    /// tracked free RAM or non-bookkeeping allocated range.
    pub fn free(mut self: Pin<&mut Self>, addr: u64, size: u64) -> Result<(), PoolError> {
        assert!(addr.checked_add(size).is_some());

        if size == 0 {
            return Ok(());
        }

        let containing = self
            .as_mut()
            .get_cursor_at_range(addr, size)
            .expect("Pool::free(): provided address range is untracked")
            .range();

        if containing.ty() == Type::FreeRam {
            return Ok(());
        }

        assert!(containing.ty() != Type::PoolBookkeeping);
        assert!(containing.ty().is_allocated());

        self.as_mut().try_to_ensure_two_bookkeeping_nodes();

        self.as_mut().insert_subrange(Range::new(addr, size, Type::FreeRam))?;

        Ok(())
    }

    /// Attempt to resize an existing allocated range of memory.
    ///
    /// The resizing occurs only at the level of bookkeeping; the start of the resized region is
    /// returned and, if it differs from the one originally supplied, it is the responsibility of
    /// the caller to move the old contents into the new region before another allocation is
    /// performed.  If the new size is smaller than the original, then this method effectively just
    /// frees the range's tail.
    ///
    /// The original range - as opposed to just its root address - is required to be passed as
    /// testimony; since after original allocation or initialization, the pool may have coalesced
    /// neighbouring regions into it or freed subregions of it.  This method asserts that the
    /// associated tracked range does at least still have `original` as a subrange with the
    /// appropriate type.
    ///
    /// No failure mode will leave the original range free'd.
    ///
    /// # Errors
    ///
    /// [`PoolError`] - There is not enough memory for the new size.
    ///
    /// [`PoolError`] - There is not enough bookkeeping memory to track the new ranges that would
    /// result from resizing.
    ///
    /// # Panics
    ///
    /// Panics if
    ///
    /// * `new_size == 0`
    ///
    /// * `original.ty()` is not an allocated type
    ///
    /// * `min_alignment` is not a power of two
    ///
    /// * `original.addr()` is not a multiple of `min_alignment`
    ///
    /// * `original` is not a subrange of a tracked range of the same type.
    pub fn resize(
        mut self: Pin<&mut Self>,
        original: &Range,
        new_size: u64,
        min_alignment: u64,
    ) -> Result<u64, PoolError> {
        assert!(new_size > 0);
        assert!(original.ty().is_allocated());
        assert!(min_alignment.is_power_of_two());
        assert!(original.addr().is_multiple_of(min_alignment));

        let mut cursor = self
            .as_mut()
            .get_cursor_at_range(original.addr(), original.size())
            .expect("`original` is not a subset of a tracked range");
        let containing = cursor.range();
        assert_eq!(containing.ty(), original.ty());

        // New size is the same as old size.
        if new_size == original.size() {
            return Ok(original.addr());
        }

        // New size is maller.
        if new_size < original.size() {
            self.free(original.addr() + new_size, original.size() - new_size)?;
            return Ok(original.addr());
        }

        // New size is larger.
        //
        // We prefer to make it so the resized range overlaps with the original range if possible.
        // This is because if we were to naively call allocate(), it wouldn't be able to reuse the
        // original's bytes.  If we called free() and then allocate(), it would work nicely, but we
        // promise not to free the original range in the error path, so free() must always be at
        // the end.
        //
        // There are three cases in which we can make an overlapping resized range:
        //
        // 1) aligned right.
        //
        // Original:           [   ]
        //             [           | FreeRam ]
        //
        // The original range is at the tail of its containing range, and it can extend into an
        // adjacent RAM to the right.
        //
        // 2) aligned left.
        //
        // Original:               [   ]
        //             [ FreeRam   |          ]
        //
        // The original range is at the start of its containing range, and it can extend into an
        // adjacent RAM to the left.
        //
        // 3) identity.
        //
        // Original:             [          ]
        //           [  FreeRam  |          |  FreeRam  ]
        //
        // The original range is its containing range, and it has suffucient combined free RAM to
        // spill into on its left and right.

        let prev_free = cursor
            .get_prev()
            .filter(|prev| prev.ty() == Type::FreeRam && prev.end() == original.addr());
        let next_free = cursor
            .get_next()
            .filter(|next| next.ty() == Type::FreeRam && next.addr() == original.end());

        let avail_start = prev_free.map_or_else(|| original.addr(), |r| r.addr());
        let avail_end = next_free.map_or_else(|| original.end(), |r| r.end());

        // This subroutine is responsible for finding the start address of the newly resized range
        // if we are able to overlap the original range (i.e., if we fall into one of the three
        // cases in the comment above).  If it is impossible to overlap with the original range, it
        // simply returns None.
        let find_overlapping_addr = || {
            if avail_end - avail_start < new_size {
                // There is not enough adjacent free RAM to make an overlapping resize.
                return None;
            }
            if avail_end - original.addr() >= new_size {
                // We are in case 1.
                return Some(original.addr());
            }
            // We need the address to be aligned.  The act of aligning and rounding down may do
            // the following:
            //
            // * push us out of the available RAM range
            //
            // * push us far enough that we no longer overlap the original.
            //
            // In either case we return None.
            let addr = (avail_end - new_size) & min_alignment.wrapping_neg();
            (addr >= avail_start && addr + new_size > original.addr()).then_some(addr)
        };

        // See if we can make an overlapping allocation.
        let Some(new_addr) = find_overlapping_addr() else {
            // We can't make an overlapping allocation, so just call allocate() and call it a day.
            let new_addr = self.as_mut().allocate(original.ty(), new_size, min_alignment)?;
            self.as_mut().free(original.addr(), original.size())?;
            return Ok(new_addr);
        };

        // From here on out, we can proceed with overlapping allocation.

        let new_end = new_addr + new_size;

        // Eat into the left-adjacent free RAM if necessary.
        if let Some(prev) = prev_free
            && new_addr < prev.end()
        {
            if new_addr == prev.addr() {
                cursor.remove_prev();
            } else {
                cursor.set_prev(Range::new(prev.addr(), new_addr - prev.addr(), Type::FreeRam));
            }
        }

        // Eat into the right-adjacent free RAM if necessary.
        if let Some(next) = next_free
            && new_end > next.addr()
        {
            if new_end == next.end() {
                cursor.remove_next();
            } else {
                cursor.set_next(Range::new(new_end, next.end() - new_end, Type::FreeRam));
            }
        }

        // We ate into adjacent RAM, so we need to update the containing range too.
        let start = containing.addr().min(new_addr);
        let end = containing.end().max(new_end);
        cursor.set_range(Range::new(start, end - start, containing.ty()));
        cursor.coalesce();

        // Free the part of the original range we didn't use.
        if new_end < original.end() {
            self.as_mut().free(new_end, original.end() - new_end)?;
        }
        Ok(new_addr)
    }

    /// Yield the range in the pool containing `addr`, or None if there is no such range.
    pub fn find_containing_range(self: Pin<&Self>, addr: u64) -> Option<Range> {
        self.iter().take_while(|r| r.addr() <= addr).find(|r| addr < r.end())
    }

    /// Destructively reallocate all RAM types within the given range to `ty`.
    ///
    /// The utility of this method lies in situations where there is a special range that we
    /// ultimately want to reserve for another booting context that we are handing pool bookkeeping
    /// off to.  For example when loading a fixed-address kernel image, we would want to prevent
    /// page tables-- which persist across the boot-- from being allocated out of that load range.
    ///
    /// # Errors
    ///
    /// [`PoolError`] - There is insufficient bookkeeping to track any new ranges of memory.
    ///
    /// # Panics
    ///
    /// Panics if `addr + size > u64::MAX` or if `ty` is not an allocated type.
    pub fn update_ram_subranges(
        mut self: Pin<&mut Self>,
        ty: Type,
        addr: u64,
        size: u64,
    ) -> Result<(), PoolError> {
        assert!(ty.is_allocated());
        let end = addr.checked_add(size).expect("range end overflow");

        if size == 0 {
            return Ok(());
        }

        self.as_mut().try_to_ensure_two_bookkeeping_nodes();

        let mut next = self.front_cursor();
        while let Some(mut cursor) = next {
            let range = cursor.range();
            if range.addr() >= end {
                break;
            }
            if range.end() > addr && range.ty().is_ram() && range.ty() != ty {
                if addr <= range.addr() && range.end() <= end {
                    // The range is entirely contained by input.
                    cursor.set_type(ty);
                } else {
                    // The range overlaps the start or end of the input.
                    let first = range.addr().max(addr);
                    let last = range.end().min(end);
                    cursor.insert_subrange(Range::new(first, last - first, ty))?;
                }
                cursor.coalesce();
            }
            next = cursor.into_next();
        }
        Ok(())
    }

    /// Truncate all of RAM (free or allocated).
    ///
    /// This operation will reallocate all RAM beyond the `new_capacity_bytes` as a range of the
    /// truncated type.  This is used to simulate physical memory constraints of smaller devices.
    /// Any allocations (including pool bookkeeping) past the cut-off aredestructively reallocated
    /// with [`update_ram_subranges`].
    ///
    /// Nvram is excluded from this truncation, as such ranges are special and are of diagnostic
    /// value even when simulating physical memory constraints.
    ///
    /// # Errors
    ///
    /// [`PoolError`] - There is insufficient bookkeeping to track any new range of memory that
    /// would result from truncating a range.
    pub fn truncate_total_ram(
        self: Pin<&mut Self>,
        mut new_capacity_bytes: u64,
    ) -> Result<(), PoolError> {
        let mut next = self.front_cursor();
        while let Some(mut cursor) = next {
            let range = cursor.range();
            if !range.ty().is_ram() || range.ty() == Type::Nvram {
                // Skip range.
                next = cursor.into_next();
                continue;
            }
            if range.size() <= new_capacity_bytes {
                // Decrement capacity.
                new_capacity_bytes -= range.size();
            } else if new_capacity_bytes == 0 {
                // Truncate the range.
                cursor.set_type(Type::TruncatedRam);
                cursor.coalesce();
            } else {
                // Truncate the part of this range which exceeds the capacity.
                let start = range.addr() + new_capacity_bytes;
                let tail = Range::new(start, range.end() - start, Type::TruncatedRam);
                cursor.insert_subrange(tail)?;
                cursor.coalesce();
                new_capacity_bytes = 0;
            }
            next = cursor.into_next();
        }
        Ok(())
    }

    /// Mark the provided range as peripheral, merging peripheral subranges.
    ///
    /// # Errors
    ///
    /// [`PoolError`] - There are non-peripheral ranges in the pool overlapping with `range`.
    ///
    /// [`PoolError`] - There is insufficient bookkeeping to track a new range.
    ///
    /// # Panics
    ///
    /// Panics if `range.ty()` is not [`Type::Peripheral`].
    pub fn mark_as_peripheral(mut self: Pin<&mut Self>, range: &Range) -> Result<(), PoolError> {
        assert_eq!(range.ty(), Type::Peripheral);
        if range.size() == 0 {
            return Ok(());
        }

        // Check for non-peripheral intersecting ranges before doing any writes.
        if self
            .as_ref()
            .iter()
            .take_while(|r| r.addr() < range.end())
            .any(|r| r.intersects(range) && r.ty() != Type::Peripheral)
        {
            return Err(PoolError);
        }

        if let Some(mut cursor) = self.as_mut().find_cursor(|r| r.intersects(range)) {
            // In this case there is at least one peripheral which intersects with range.
            let current = cursor.range();
            let merged_addr = current.addr().min(range.addr());
            let mut merged_end = current.end().max(range.end());

            // Loop through all subsequent intersecting peripheral ranges and remove them, also
            // update the tracked end address of the final merged range.
            while let Some(next) = cursor.get_next()
                && next.intersects(range)
            {
                merged_end = merged_end.max(next.end());
                cursor.remove_next();
            }
            cursor.set_range(Range::new(merged_addr, merged_end - merged_addr, Type::Peripheral));
            cursor.coalesce();
            return Ok(());
        }

        // In this case there are no intersecting peripheral ranges with the input range, so we
        // need only get a cursor to a range on the left or right of it, and then insert the new
        // range.
        if let Some(mut cursor) = self.as_mut().find_cursor(|r| r.addr() >= range.end()) {
            // Right of the range.
            cursor.insert_before(*range)?;
            cursor = cursor.into_prev().unwrap();
            cursor.coalesce();
        } else {
            // Left of the range.
            let mut cursor = self.as_mut().back_cursor().ok_or(PoolError)?;
            cursor.insert_after(*range)?;
            cursor = cursor.into_next().unwrap();
            cursor.coalesce();
        }
        self.as_mut().try_to_ensure_two_bookkeeping_nodes();
        Ok(())
    }

    /// Make one peripheral range for every run of peripheral ranges in the pool.
    ///
    /// A "run of ranges" in this context means that there are ranges which are consecutive, but
    /// separated by a hole in memory (otherwise it would violate the normalized property of the
    /// pool).
    ///
    /// The created peripheral range, if successful, will be aligned to one of the provided
    /// alignments.  Each of the provided alignments is tried, and the first one not to generate
    /// invalid ranges, such as overlapping with free RAM ranges, is selected.
    ///
    /// `alignments` is a collection of exponents of powers of two which are used to get the actual
    /// alignment.  I.e., the mask for the alignment corresponding to the element at index n of
    /// `alignments` is `( << alignments[n]) - 1).
    ///
    /// # Panics
    ///
    /// Panics if any element in `alignments` is greater than or equal to 64.
    pub fn coalesce_peripherals(self: Pin<&mut Self>, alignments: &[usize]) {
        assert!(alignments.iter().all(|&a| a < 64));
        let ok = unsafe {
            cpp_pool_coalesce_peripherals(
                self.as_cpp_mut_ptr(),
                alignments.as_ptr(),
                alignments.len(),
            )
        };
        assert!(ok);
    }

    /// Formats and writes the memory ranges to `writer`, prefixing each line with `prefix`.
    pub fn print_memory_ranges<W>(self: Pin<&Self>, prefix: &str, writer: W) -> fmt::Result
    where
        W: Write,
    {
        print_ranges(self.iter(), prefix, writer)
    }
}

#[pinned_drop]
impl PinnedDrop for Pool {
    fn drop(self: Pin<&mut Self>) {
        unsafe { cpp_destroy_pool(self.as_cpp_mut_ptr()) };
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
    state: bindings::memalloc_PoolIteratorState,
    // Ties the iterator to a shared borrow of the Pool so it cannot outlive the Pool or be
    // invalidated by mutations to the Pool while iterating.
    _pool: PhantomData<Pin<&'a Pool>>,
}

impl<'a> PoolIterator<'a> {
    fn new(pool: Pin<&'a Pool>) -> Self {
        let mut state = MaybeUninit::<bindings::memalloc_PoolIteratorState>::uninit();
        let state = unsafe {
            cpp_pool_begin(pool.as_cpp_ptr(), state.as_mut_ptr());
            state.assume_init()
        };
        Self { state, _pool: PhantomData }
    }
}

impl Iterator for PoolIterator<'_> {
    type Item = Range;

    fn next(&mut self) -> Option<Range> {
        let ptr = unsafe { cpp_pool_iter_next(&mut self.state) };
        if ptr.is_null() {
            None
        } else {
            // Safety: The Rust Range type is ABI compatible with the C++ Range type.
            Some(unsafe { *ptr })
        }
    }
}

impl DoubleEndedIterator for PoolIterator<'_> {
    fn next_back(&mut self) -> Option<Range> {
        let ptr = unsafe { cpp_pool_iter_next_back(&mut self.state) };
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
    //   FR  - FreeRam
    //   P   - Peripheral
    //   R   - Reserved
    //   PB  - PoolBookkeeping
    //   PTP - PoolTestPayload
    //   DZ  - DataZbi
    //   TR  - TruncatedRam
    //   N   - Nvram

    const DEFAULT_MIN_ADDR: u64 = 0;

    const PRINT_OUT_PREFIX: &str = "PREFIX";
    const EXPECTED_EMPTY_PRINT_OUT: &str =
        "PREFIX: | Physical memory range                    | Size    | Type\n";

    // A constructor for a zbi memory range.
    const fn new_zbi_range(paddr: u64, length: u64, ty: zbi::MemType) -> zbi::MemRange {
        zbi::MemRange { paddr, length, r#type: ty, reserved: 0 }
    }

    // A wrapper around the `cpp_new_test_pool` binding.
    fn uninit_test_pool() -> impl PinInit<Pool> {
        unsafe {
            pin_init_from_closure(|slot: *mut Pool| {
                cpp_new_test_pool(slot.cast());
                Ok(())
            })
        }
    }

    // Check the output of [`Pool::print_memory_ranges`].
    fn assert_pool_print_out(pool: Pin<&Pool>, prefix: &str, expected: &str) {
        let mut actual = std::string::String::new();
        pool.print_memory_ranges(prefix, &mut actual).unwrap();
        assert_eq!(actual, expected);
    }

    // A newly constructed pool is empty.
    #[test]
    fn uninit_pool_is_empty() {
        stack_pin_init!(let pool = Pool::uninit());
        assert!(pool.as_ref().is_empty());
        assert_eq!(pool.as_ref().len(), 0);
        assert_eq!(pool.as_ref().iter().next(), None);
        assert_eq!(pool.as_ref().iter().next_back(), None);
        assert_pool_print_out(pool.as_ref(), PRINT_OUT_PREFIX, EXPECTED_EMPTY_PRINT_OUT);
    }

    // Reverse and double-ended iteration over tracked ranges.
    #[test]
    fn double_ended_iteration() {
        //         |-------|-------|-------|
        // Input:  [      FR       |  FR   ]
        //             [   P   ]
        //
        // Output: [FR |   P   |FR |  PB   ]
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [
            new_zbi_range(0, 0x2000, zbi::MemType::RAM),
            new_zbi_range(0x800, 0x1000, zbi::MemType::PERIPHERAL),
            new_zbi_range(0x2000, 0x1000, zbi::MemType::RAM),
        ];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

        let r0 = Range::new(0, 0x800, Type::FreeRam);
        let r1 = Range::new(0x800, 0x1000, Type::Peripheral);
        let r2 = Range::new(0x1800, 0x800, Type::FreeRam);
        let r3 = Range::new(0x2000, 0x1000, Type::PoolBookkeeping);

        // Full reverse iteration.
        let mut rev = pool.as_ref().iter().rev();
        assert_eq!(rev.next(), Some(r3));
        assert_eq!(rev.next(), Some(r2));
        assert_eq!(rev.next(), Some(r1));
        assert_eq!(rev.next(), Some(r0));
        assert_eq!(rev.next(), None);

        // Interleaved next() and next_back() meet in the middle (even length).
        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(r0));
        assert_eq!(iter.next_back(), Some(r3));
        assert_eq!(iter.next(), Some(r1));
        assert_eq!(iter.next_back(), Some(r2));
        assert_eq!(iter.next(), None);
        assert_eq!(iter.next_back(), None);

        // Odd-length pool (3 ranges): front and back meet at the middle element.
        //
        //         |-----|-----|-----|
        // Input:  [  P  |    FR     ]
        // Output: [  P  | PB  | FR  ]
        stack_pin_init!(let odd_pool = uninit_test_pool());
        let zbi_ranges = &mut [
            new_zbi_range(0, 0x1000, zbi::MemType::PERIPHERAL),
            new_zbi_range(0x1000, 0x2000, zbi::MemType::RAM),
        ];
        assert!(odd_pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

        let mut iter = odd_pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::Peripheral)));
        assert_eq!(iter.next_back(), Some(Range::new(0x2000, 0x1000, Type::FreeRam)));
        assert_eq!(iter.next_back(), Some(Range::new(0x1000, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), None);
        assert_eq!(iter.next_back(), None);
    }

    // Initializing a pool with an empty memory map results in an error, and an empty pool.
    #[test]
    fn no_input_memory() {
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_err());

        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), None);
        assert_pool_print_out(pool.as_ref(), PRINT_OUT_PREFIX, EXPECTED_EMPTY_PRINT_OUT);
    }

    // Initializing a pool with no free RAM results in an error and an empty pool.
    //
    // Input:  [ R | P ]
    // Output: Err
    #[test]
    fn no_ram() {
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [
            new_zbi_range(0, 0x1000, zbi::MemType::RESERVED),
            new_zbi_range(0x1000, 0x1000, zbi::MemType::PERIPHERAL),
        ];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_err());

        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), None);
        assert_pool_print_out(pool.as_ref(), PRINT_OUT_PREFIX, EXPECTED_EMPTY_PRINT_OUT);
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
            let zbi_ranges = &mut [new_zbi_range(0, 0xfff, zbi::MemType::RAM)];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_err());

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), None);
            assert_pool_print_out(pool.as_ref(), PRINT_OUT_PREFIX, EXPECTED_EMPTY_PRINT_OUT);
        }

        //         |---------------|---------------|
        // Input:  [       R       |   FR  ]
        //                 [ R |FR]
        //
        // Output: Err
        {
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [
                new_zbi_range(0, 0x1000, zbi::MemType::RESERVED),
                new_zbi_range(0x1000, 0x800, zbi::MemType::RAM),
                new_zbi_range(0x800, 0x400, zbi::MemType::RESERVED),
                new_zbi_range(0xc00, 0x200, zbi::MemType::RAM),
            ];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_err());

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), None);
            assert_pool_print_out(pool.as_ref(), PRINT_OUT_PREFIX, EXPECTED_EMPTY_PRINT_OUT);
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
            let zbi_ranges = &mut [new_zbi_range(0, 0x1000, zbi::MemType::RAM)];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), None);

            let expected_print_out = concat!(
                "PREFIX: | Physical memory range                    | Size    | Type\n",
                "PREFIX: | [0x0000000000000000, 0x0000000000001000) |      4K | bookkeeping\n",
            );
            assert_pool_print_out(pool.as_ref(), PRINT_OUT_PREFIX, expected_print_out);
        }

        // Bookkeeping prefers the first pages available in the selected free RAM it is placed.
        //
        //         |-----|-----|
        // Input:  [    FR     ]
        // Output: [ PB  | FR  ]
        {
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [new_zbi_range(0, 0x2000, zbi::MemType::RAM)];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::FreeRam)));
            assert_eq!(iter.next(), None);

            let expected_print_out = concat!(
                "PREFIX: | Physical memory range                    | Size    | Type\n",
                "PREFIX: | [0x0000000000000000, 0x0000000000001000) |      4K | bookkeeping\n",
                "PREFIX: | [0x0000000000001000, 0x0000000000002000) |      4K | free RAM\n",
            );
            assert_pool_print_out(pool.as_ref(), PRINT_OUT_PREFIX, expected_print_out);
        }

        // Bookkeeping placement can only occur within free RAM pages.
        //
        //         |-----|-----|
        // Input:  [  P  | FR  ]
        // Output: [  P  | PB  ]
        {
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [
                new_zbi_range(0, 0x1000, zbi::MemType::PERIPHERAL),
                new_zbi_range(0x1000, 0x1000, zbi::MemType::RAM),
            ];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::Peripheral)));
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), None);

            let expected_print_out = concat!(
                "PREFIX: | Physical memory range                    | Size    | Type\n",
                "PREFIX: | [0x0000000000000000, 0x0000000000001000) |      4K | peripheral\n",
                "PREFIX: | [0x0000000000001000, 0x0000000000002000) |      4K | bookkeeping\n",
            );
            assert_pool_print_out(pool.as_ref(), PRINT_OUT_PREFIX, expected_print_out);
        }

        // Bookkeeping is page aligned.
        //
        //         |-------|-------|
        // Input:      [     FR    ]
        // Output:     [FR |  PB   ]
        {
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [new_zbi_range(0x800, 0x1800, zbi::MemType::RAM)];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0x800, 0x800, Type::FreeRam)));
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), None);

            let expected_print_out = concat!(
                "PREFIX: | Physical memory range                    | Size    | Type\n",
                "PREFIX: | [0x0000000000000800, 0x0000000000001000) |      2K | free RAM\n",
                "PREFIX: | [0x0000000000001000, 0x0000000000002000) |      4K | bookkeeping\n",
            );
            assert_pool_print_out(pool.as_ref(), PRINT_OUT_PREFIX, expected_print_out);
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
                new_zbi_range(0, 0x2000, zbi::MemType::RAM),
                new_zbi_range(0x800, 0x1000, zbi::MemType::PERIPHERAL),
                new_zbi_range(0x2000, 0x1000, zbi::MemType::RAM),
            ];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x800, Type::FreeRam)));
            assert_eq!(iter.next(), Some(Range::new(0x800, 0x1000, Type::Peripheral)));
            assert_eq!(iter.next(), Some(Range::new(0x1800, 0x800, Type::FreeRam)));
            assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), None);

            let expected_print_out = concat!(
                "PREFIX: | Physical memory range                    | Size    | Type\n",
                "PREFIX: | [0x0000000000000000, 0x0000000000000800) |      2K | free RAM\n",
                "PREFIX: | [0x0000000000000800, 0x0000000000001800) |      4K | peripheral\n",
                "PREFIX: | [0x0000000000001800, 0x0000000000002000) |      2K | free RAM\n",
                "PREFIX: | [0x0000000000002000, 0x0000000000003000) |      4K | bookkeeping\n",
            );
            assert_pool_print_out(pool.as_ref(), PRINT_OUT_PREFIX, expected_print_out);
        }

        // Bookkeeping space is anticipated properly on init.
        //
        // An input that fits in one bookkeeping page can spill into a second page once placing the
        // bookkeeping range splits a free RAM range into three.
        {
            const PAGE: u64 = Pool::BOOKKEEPING_CHUNK_SIZE;
            const GAP: u64 = PAGE;
            const NODES_PER_PAGE: usize = (PAGE as usize) / size_of::<PoolNode>();

            let mut zbi_ranges = Vec::new();
            let mut addr = PAGE / 2;

            // This is the range which will be occupied (and split) by bookkeeping.
            zbi_ranges.push(new_zbi_range(addr, 3 * PAGE, zbi::MemType::RAM));
            addr += 3 * PAGE + GAP;

            // Fill with just enough ranges such that the entire page of bookkeeping will be used.
            while zbi_ranges.len() < NODES_PER_PAGE - 1 {
                zbi_ranges.push(new_zbi_range(addr, PAGE, zbi::MemType::RAM));
                addr += PAGE + GAP;
            }

            stack_pin_init!(let pool = uninit_test_pool());
            assert!(
                pool.as_mut().init(&mut zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok()
            );
            assert_eq!(pool.as_ref().len(), NODES_PER_PAGE + 1);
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
                new_zbi_range(0, 0x1000, zbi::MemType::RESERVED),
                new_zbi_range(0, 0x3000, zbi::MemType::RAM),
            ];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::FreeRam)));
            assert_eq!(iter.next(), None);

            let expected_print_out = concat!(
                "PREFIX: | Physical memory range                    | Size    | Type\n",
                "PREFIX: | [0x0000000000001000, 0x0000000000002000) |      4K | bookkeeping\n",
                "PREFIX: | [0x0000000000002000, 0x0000000000003000) |      4K | free RAM\n",
            );
            assert_pool_print_out(pool.as_ref(), PRINT_OUT_PREFIX, expected_print_out);
        }

        //         |-----|-----|-----|
        // Input:  [       FR        ]
        //               [  R  ]
        //
        // Output: [ PB  ]     [ FR  ]
        {
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [
                new_zbi_range(0, 0x3000, zbi::MemType::RAM),
                new_zbi_range(0x1000, 0x1000, zbi::MemType::RESERVED),
            ];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::FreeRam)));
            assert_eq!(iter.next(), None);

            let expected_print_out = concat!(
                "PREFIX: | Physical memory range                    | Size    | Type\n",
                "PREFIX: | [0x0000000000000000, 0x0000000000001000) |      4K | bookkeeping\n",
                "PREFIX: | [0x0000000000002000, 0x0000000000003000) |      4K | free RAM\n",
            );
            assert_pool_print_out(pool.as_ref(), PRINT_OUT_PREFIX, expected_print_out);
        }

        //         |-----|-----|-----|
        // Input:  [       FR        ]
        //                     [  R  ]
        //
        // Output: [ PB  | FR  ]
        {
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [
                new_zbi_range(0, 0x3000, zbi::MemType::RAM),
                new_zbi_range(0x2000, 0x1000, zbi::MemType::RESERVED),
            ];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::FreeRam)));
            assert_eq!(iter.next(), None);

            let expected_print_out = concat!(
                "PREFIX: | Physical memory range                    | Size    | Type\n",
                "PREFIX: | [0x0000000000000000, 0x0000000000001000) |      4K | bookkeeping\n",
                "PREFIX: | [0x0000000000001000, 0x0000000000002000) |      4K | free RAM\n",
            );
            assert_pool_print_out(pool.as_ref(), PRINT_OUT_PREFIX, expected_print_out);
        }
    }

    // Default allocation bounds restrict bookkeeping placement and default `allocate` calls,
    // without discarding tracked RAM outside those bounds.
    #[test]
    fn default_allocation_bounds() {
        // A minimum address at the end of free RAM leaves no room inside the bounds for
        // bookkeeping.
        {
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [new_zbi_range(0, 0x64000, zbi::MemType::RAM)];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(0x64000), None).is_err());
        }

        // A maximum address that leaves less than a page of free RAM within the bounds leaves no
        // room for bookkeeping.
        {
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [new_zbi_range(0, 0x64000, zbi::MemType::RAM)];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(0), Some(0x800)).is_err());
        }

        // 100 pages total.
        //              |--|--|--|--|--|--|--|--|--|--|--|--|--| ... |--|--| ... |--|--|
        //                                            <-------------------->
        // Memory Map:  [                              FR                              ]
        {
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [new_zbi_range(0, 0x64000, zbi::MemType::RAM)];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(0xa000), Some(0x32000)).is_ok());

            // Bookkeeping is placed at the first free RAM page within the default bounds.
            //
            // Pool:    [             FR              |PB|              FR             ]
            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0xa000, Type::FreeRam)));
            assert_eq!(iter.next(), Some(Range::new(0xa000, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0xb000, 0x59000, Type::FreeRam)));
            assert_eq!(iter.next(), None);

            // 89 pages are free after bookkeeping, but only 39 pages lie below the default upper
            // bound so allocating 40 pages fails.
            assert!(pool.as_mut().allocate(Type::PoolTestPayload, 0x28000, 0x10).is_err());
            // Once the upper bound is overridden, then its okay.
            assert!(
                pool.as_mut()
                    .allocate_with_bounds(Type::PoolTestPayload, 0x59000, 0x10, None, Some(0x64000))
                    .is_ok()
            );

            // 10 pages are free before bookkeeping, but they lie below the default lower bound,
            // so allocating them fails.
            assert!(pool.as_mut().allocate(Type::PoolTestPayload, 0xa000, 0x10).is_err());
            // Once the lower bounds is overridden, then its okay.
            assert!(
                pool.as_mut()
                    .allocate_with_bounds(Type::PoolTestPayload, 0xa000, 0x10, Some(0), None)
                    .is_ok()
            );
        }
    }

    // Exercise all the failure modes of a request to allocate memory.
    #[test]
    fn no_resources_allocation() {
        //  |-----|-----|-----|
        //        [    FR     ]
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [new_zbi_range(0x1000, 0x2000, zbi::MemType::RAM)];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

        //        [ PB  | FR  ]
        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::FreeRam)));
        assert_eq!(iter.next(), None);

        // Fail to allocate two pages since there is just one page of free RAM.
        assert!(pool.as_mut().allocate(Type::PoolTestPayload, 0x2000, 0x10).is_err());
        // Fail to allocate one page at a four-page alignment since the only free page is at a
        // two-page alignment.
        assert!(pool.as_mut().allocate(Type::PoolTestPayload, 0x1000, 0x4000).is_err());
        //               <----------
        //        [ PB  | FR  ]
        assert!(
            pool.as_mut()
                .allocate_with_bounds(Type::PoolTestPayload, 0x1000, 0x10, Some(0x2001), None)
                .is_err()
        );
        //                    <-----
        //        [ PB  | FR  ]
        assert!(
            pool.as_mut()
                .allocate_with_bounds(Type::PoolTestPayload, 0x1000, 0x10, Some(0x3000), None)
                .is_err()
        );
        //  ---------------->
        //        [ PB  | FR  ]
        assert!(
            pool.as_mut()
                .allocate_with_bounds(Type::PoolTestPayload, 0x1000, 0x10, None, Some(0x2ffe))
                .is_err()
        );
        //  ------------>
        //        [ PB  | FR  ]
        assert!(
            pool.as_mut()
                .allocate_with_bounds(Type::PoolTestPayload, 0x1000, 0x10, None, Some(0x2000))
                .is_err()
        );

        // Sanity check that the state of the pool remains unchanged after all the failed
        // allocation attempts.
        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::FreeRam)));
        assert_eq!(iter.next(), None);
    }

    // Edge case when both bounds are equal, both in the initialization of the pool, and in making
    // allocations.
    #[test]
    fn allocation_with_equal_bounds() {
        {
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [new_zbi_range(0x1000, 0x2000, zbi::MemType::RAM)];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(0x1000), Some(0x1000)).is_err());
        }

        {
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [new_zbi_range(0x1000, 0x2000, zbi::MemType::RAM)];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::FreeRam)));
            assert_eq!(iter.next(), None);

            assert!(
                pool.as_mut()
                    .allocate_with_bounds(
                        Type::PoolTestPayload,
                        2,
                        0x10,
                        Some(0x2000),
                        Some(0x2000)
                    )
                    .is_err()
            );
            // You can allocate one byte when the bounds are equal (and contained in free RAM).
            assert!(
                pool.as_mut()
                    .allocate_with_bounds(
                        Type::PoolTestPayload,
                        1,
                        0x10,
                        Some(0x2000),
                        Some(0x2000)
                    )
                    .is_ok()
            );
        }
    }

    // Allocate the same amount of total space, but with varying amounts of calls to allocate.
    //
    // Each test has the following initial conditions before allocation:
    //
    //              |-----|-----|-----|
    // Memory map:        [    FR     ]
    // Pool:              [ PB  | FR  ]
    //
    // And then after allocating, in all four tests, we expect the pool to look like:
    //
    //                    [ PB  | PTP ]
    #[test]
    fn exhaustive_allocation() {
        // Allocate once, exactly one page.
        {
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [new_zbi_range(0x1000, 0x2000, zbi::MemType::RAM)];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::FreeRam)));
            assert_eq!(iter.next(), None);

            assert!(pool.as_mut().allocate(Type::PoolTestPayload, 0x1000, 0x10).is_ok());

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::PoolTestPayload)));
            assert_eq!(iter.next(), None);
        }

        // Allocate two halves of a page.
        {
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [new_zbi_range(0x1000, 0x2000, zbi::MemType::RAM)];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::FreeRam)));
            assert_eq!(iter.next(), None);

            for _ in 0..2 {
                assert!(pool.as_mut().allocate(Type::PoolTestPayload, 0x800, 0x10).is_ok());
            }

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::PoolTestPayload)));
            assert_eq!(iter.next(), None);
        }

        // Allocate four quarters of a page.
        {
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [new_zbi_range(0x1000, 0x2000, zbi::MemType::RAM)];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::FreeRam)));
            assert_eq!(iter.next(), None);

            for _ in 0..4 {
                assert!(pool.as_mut().allocate(Type::PoolTestPayload, 0x400, 0x10).is_ok());
            }

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::PoolTestPayload)));
            assert_eq!(iter.next(), None);
        }

        // Allocate one byte 4096 times.
        {
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [new_zbi_range(0x1000, 0x2000, zbi::MemType::RAM)];
            assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::FreeRam)));
            assert_eq!(iter.next(), None);

            for _ in 0..0x1000 {
                assert!(pool.as_mut().allocate(Type::PoolTestPayload, 1, 1).is_ok());
            }

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::PoolTestPayload)));
            assert_eq!(iter.next(), None);
        }
    }

    // Exercise basic free behavior.
    #[test]
    fn freeing() {
        //  |-------|-------|-------|
        //  [      FR       |  DZ   ]
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [new_zbi_range(0, 0x2000, zbi::MemType::RAM)];
        let preallocated_ranges = &mut [Range::new(0x2000, 0x1000, Type::DataZbi)];
        assert!(
            pool.as_mut()
                .init(zbi_ranges, preallocated_ranges, Some(DEFAULT_MIN_ADDR), None)
                .is_ok()
        );

        //  [  PB   |  FR   |  DZ   ]
        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::FreeRam)));
        assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::DataZbi)));
        assert_eq!(iter.next(), None);

        //                  <--->
        //  [  PB   |  FR   |  DZ   ]
        assert!(pool.as_mut().free(0x2000, 0x800).is_ok());
        //                      <--->
        //  [  PB   |    FR     |DZ ]
        assert!(pool.as_mut().free(0x2800, 0x800).is_ok());

        //  [  PB   |      FR       ]
        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0x1000, 0x2000, Type::FreeRam)));
        assert_eq!(iter.next(), None);

        //          <------->
        //  [  PB   |      FR       ]
        assert!(pool.as_mut().free(0x1000, 0x1000).is_ok());

        // No change.
        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0x1000, 0x2000, Type::FreeRam)));
        assert_eq!(iter.next(), None);

        //          <--->
        //  [  PB   |      FR       ]
        assert!(pool.as_mut().free(0x1000, 0x800).is_ok());

        // No change.
        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0x1000, 0x2000, Type::FreeRam)));
        assert_eq!(iter.next(), None);

        //              <--->
        //  [  PB   |      FR       ]
        assert!(pool.as_mut().free(0x1800, 0x800).is_ok());

        // No change.
        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0x1000, 0x2000, Type::FreeRam)));
        assert_eq!(iter.next(), None);

        //                  <------->
        //  [  PB   |      FR       ]
        assert!(pool.as_mut().free(0x2000, 0x1000).is_ok());

        // No change.
        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0x1000, 0x2000, Type::FreeRam)));
        assert_eq!(iter.next(), None);
    }

    // Make allocations of various sizes and immediately free them before making the next
    // allocation.
    #[test]
    fn freed_allocations() {
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [new_zbi_range(0, 0x2000, zbi::MemType::RAM)];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::FreeRam)));
        assert_eq!(iter.next(), None);

        for size in [1, 2, 4, 8, 16, 0x800, 0x1000] {
            let addr = pool.as_mut().allocate(Type::PoolTestPayload, size, 1).unwrap();
            assert!(pool.as_mut().free(addr, size).is_ok());

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::FreeRam)));
            assert_eq!(iter.next(), None);
        }
    }

    // Basic resizing behavior.
    #[test]
    fn resizing() {
        {
            //              |-----|-----|
            // Original:          <----->
            // Resized:           <----->
            // Pool:        [ PB  | PTP ]
            let original = Range::new(0x1000, 0x1000, Type::PoolTestPayload);
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [new_zbi_range(0, 0x1000, zbi::MemType::RAM)];
            let preallocated_ranges = &mut [original];
            assert!(
                pool.as_mut()
                    .init(zbi_ranges, preallocated_ranges, Some(DEFAULT_MIN_ADDR), None)
                    .is_ok()
            );

            // Resizing the payload to its current size is a no-op.
            assert_eq!(pool.as_mut().resize(&original, 0x1000, 0x1000).ok(), Some(0x1000));
            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::PoolTestPayload)));
            assert_eq!(iter.next(), None);

            // Resizing the payload to its current size with a `min_alignment` that is a divisor of
            // its current alignment is also a no-op.
            assert_eq!(pool.as_mut().resize(&original, 0x1000, 0x800).ok(), Some(0x1000));
            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::PoolTestPayload)));
            assert_eq!(iter.next(), None);
        }

        {
            //              |-------|-------|
            // Pool:        [  PB   |  PTP  ]
            let original = Range::new(0x1000, 0x1000, Type::PoolTestPayload);
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [new_zbi_range(0, 0x1000, zbi::MemType::RAM)];
            let preallocated_ranges = &mut [original];
            assert!(
                pool.as_mut()
                    .init(zbi_ranges, preallocated_ranges, Some(DEFAULT_MIN_ADDR), None)
                    .is_ok()
            );

            // Successful resize of payload to half of its former size.
            //
            // Original:            <------->
            // Resized:             <--->
            // Before:      [  PB   |  PTP  ]
            // After:       [  PB   |PTP|FR ]
            assert_eq!(pool.as_mut().resize(&original, 0x800, 0x1000).ok(), Some(0x1000));
            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x800, Type::PoolTestPayload)));
            assert_eq!(iter.next(), Some(Range::new(0x1800, 0x800, Type::FreeRam)));
            assert_eq!(iter.next(), None);
        }

        {
            //              |-----|-----|-----|
            // Pool:        [ PB  | PTP | FR  ]
            let original = Range::new(0x1000, 0x1000, Type::PoolTestPayload);
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [
                new_zbi_range(0, 0x1000, zbi::MemType::RAM),
                new_zbi_range(0x2000, 0x1000, zbi::MemType::RAM),
            ];
            let preallocated_ranges = &mut [original];
            assert!(
                pool.as_mut()
                    .init(zbi_ranges, preallocated_ranges, Some(DEFAULT_MIN_ADDR), None)
                    .is_ok()
            );

            // Successful resize of payload to twice its former size.
            //
            // Original:          <----->
            // Resized:           <----------->
            // Before:      [ PB  | PTP | FR  ]
            // After:       [ PB  |    PTP    ]
            assert_eq!(pool.as_mut().resize(&original, 0x2000, 0x1000).ok(), Some(0x1000));
            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x2000, Type::PoolTestPayload)));
            assert_eq!(iter.next(), None);
        }

        {
            //              |-----|-----|-----|-----|
            // Pool:        [ PB  |    PTP    | FR  ]
            let original = Range::new(0x2000, 0x1000, Type::PoolTestPayload);
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [
                new_zbi_range(0, 0x1000, zbi::MemType::RAM),
                new_zbi_range(0x3000, 0x1000, zbi::MemType::RAM),
            ];
            let preallocated_ranges = &mut [Range::new(0x1000, 0x2000, Type::PoolTestPayload)];
            assert!(
                pool.as_mut()
                    .init(zbi_ranges, preallocated_ranges, Some(DEFAULT_MIN_ADDR), None)
                    .is_ok()
            );

            // An attempt to resize a subrange of an existing range into existing free RAM will
            // succeed and grow the whole range, but only the address of the beginning of the
            // subrange is returned.
            //
            // Original:                <----->
            // Resized:                 <----------->
            // Before:      [ PB  |    PTP    | FR  ]
            // After:       [ PB  |       PTP       ]
            //                          ^
            //                           Returned address
            assert_eq!(pool.as_mut().resize(&original, 0x2000, 0x1000).ok(), Some(0x2000));
            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x3000, Type::PoolTestPayload)));
            assert_eq!(iter.next(), None);
        }

        {
            //              |----|----|----|----|----|----|----|----|----|----|----|----|
            // Pool:        [ PB |PTP ]                                       [   FR    ]
            let original = Range::new(0x1000, 0x1000, Type::PoolTestPayload);
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [
                new_zbi_range(0, 0x1000, zbi::MemType::RAM),
                new_zbi_range(0xa000, 0x2000, zbi::MemType::RAM),
            ];
            let preallocated_ranges = &mut [original];
            assert!(
                pool.as_mut()
                    .init(zbi_ranges, preallocated_ranges, Some(DEFAULT_MIN_ADDR), None)
                    .is_ok()
            );

            // If a range must move locations in order to be resized, then it is.
            //
            // Original:         <---->
            // Resized:          <--------->
            // Before:      [ PB |PTP ]                                       [   FR    ]
            // After:       [ PB | FR ]                                       [   PTP   ]
            //                                                                ^
            //                                                                 Returned address
            assert_eq!(pool.as_mut().resize(&original, 0x2000, 0x1000).ok(), Some(0xa000));
            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::FreeRam)));
            assert_eq!(iter.next(), Some(Range::new(0xa000, 0x2000, Type::PoolTestPayload)));
            assert_eq!(iter.next(), None);
        }

        {
            //              |----|----|----|----|----|----|----|----|----|----|----|----|
            // Pool:        [ PB |   PTP   ]                                  [   FR    ]
            let original = Range::new(0x2000, 0x1000, Type::PoolTestPayload);
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [
                new_zbi_range(0, 0x1000, zbi::MemType::RAM),
                new_zbi_range(0xa000, 0x2000, zbi::MemType::RAM),
            ];
            let preallocated_ranges = &mut [Range::new(0x1000, 0x2000, Type::PoolTestPayload)];
            assert!(
                pool.as_mut()
                    .init(zbi_ranges, preallocated_ranges, Some(DEFAULT_MIN_ADDR), None)
                    .is_ok()
            );

            // If a SUB-range must be moved in order to be resized, then it is moved, and free RAM
            // takes the place of the subrange.
            //
            // Original:              <---->
            // Resized:               <--------->
            // Before:      [ PB |   PTP   ]                                  [   FR    ]
            // After:       [ PB |PTP | FR ]                                  [   PTP   ]
            //                                                                ^
            //                                                                 Returned address
            assert_eq!(pool.as_mut().resize(&original, 0x2000, 0x1000).ok(), Some(0xa000));
            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::PoolTestPayload)));
            assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::FreeRam)));
            assert_eq!(iter.next(), Some(Range::new(0xa000, 0x2000, Type::PoolTestPayload)));
            assert_eq!(iter.next(), None);
        }

        {
            //              |----|----|----|----|----|----|----|----|----|----|----|----|
            // Pool:        [ PB |   PTP   ]                                  [   FR    ]
            let original = Range::new(0x1000, 0x1000, Type::PoolTestPayload);
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [
                new_zbi_range(0, 0x1000, zbi::MemType::RAM),
                new_zbi_range(0xa000, 0x2000, zbi::MemType::RAM),
            ];
            let preallocated_ranges = &mut [Range::new(0x1000, 0x2000, Type::PoolTestPayload)];
            assert!(
                pool.as_mut()
                    .init(zbi_ranges, preallocated_ranges, Some(DEFAULT_MIN_ADDR), None)
                    .is_ok()
            );

            // Even if the subrange provided as `original` starts at the same address as the super
            // range, it is treated as a different range if they have different sizes.
            //
            // Original:         <---->
            // Resized:          <--------->
            // Before:      [ PB |   PTP   ]                                  [   FR    ]
            // After:       [ PB | FR |PTP ]                                  [   PTP   ]
            //                                                                ^
            //                                                                 Returned address
            assert_eq!(pool.as_mut().resize(&original, 0x2000, 0x1000).ok(), Some(0xa000));
            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::FreeRam)));
            assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::PoolTestPayload)));
            assert_eq!(iter.next(), Some(Range::new(0xa000, 0x2000, Type::PoolTestPayload)));
            assert_eq!(iter.next(), None);
        }

        {
            //              |----|----|----|----|----|----|----|----|----|----|----|----|
            // Pool:        [ PB |     PTP      ]                             [   FR    ]
            let original = Range::new(0x2000, 0x1000, Type::PoolTestPayload);
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [
                new_zbi_range(0, 0x1000, zbi::MemType::RAM),
                new_zbi_range(0xa000, 0x2000, zbi::MemType::RAM),
            ];
            let preallocated_ranges = &mut [Range::new(0x1000, 0x3000, Type::PoolTestPayload)];
            assert!(
                pool.as_mut()
                    .init(zbi_ranges, preallocated_ranges, Some(DEFAULT_MIN_ADDR), None)
                    .is_ok()
            );

            // The subrange provided as `original` is removed from the original range when it is
            // moved to a new location and resized-- replaced by free RAM.
            //
            // Original:              <---->
            // Resized:               <--------->
            // Before:      [ PB |     PTP      ]                             [   FR    ]
            // After:       [ PB |PTP | FR |PTP ]                             [   PTP   ]
            //                                                                ^
            //                                                                 Returned address
            assert_eq!(pool.as_mut().resize(&original, 0x2000, 0x1000).ok(), Some(0xa000));
            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::PoolTestPayload)));
            assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::FreeRam)));
            assert_eq!(iter.next(), Some(Range::new(0x3000, 0x1000, Type::PoolTestPayload)));
            assert_eq!(iter.next(), Some(Range::new(0xa000, 0x2000, Type::PoolTestPayload)));
            assert_eq!(iter.next(), None);
        }

        {
            //              |-------|-------|-------|
            // Pool:        [  PB   |  FR   |  PTP  ]
            let original = Range::new(0x2000, 0x1000, Type::PoolTestPayload);
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [new_zbi_range(0, 0x2000, zbi::MemType::RAM)];
            let preallocated_ranges = &mut [original];
            assert!(
                pool.as_mut()
                    .init(zbi_ranges, preallocated_ranges, Some(DEFAULT_MIN_ADDR), None)
                    .is_ok()
            );

            // Ranges will move backwards if that's where there is spare space.
            //
            // Original:                    <------->
            // Resized:                     <----------->
            // Before:      [  PB   |  FR   |  PTP  ]
            // After:       [  PB   |    PTP    |FR ]
            //                      ^
            //                       Returned address
            assert_eq!(pool.as_mut().resize(&original, 0x1800, 0x1000).ok(), Some(0x1000));
            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1800, Type::PoolTestPayload)));
            assert_eq!(iter.next(), Some(Range::new(0x2800, 0x800, Type::FreeRam)));
            assert_eq!(iter.next(), None);
        }

        {
            //              |-------|-------|-------|-------|
            // Pool:        [  PB   |  FR   |      PTP      ]
            let original = Range::new(0x2000, 0x1000, Type::PoolTestPayload);
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [new_zbi_range(0, 0x2000, zbi::MemType::RAM)];
            let preallocated_ranges = &mut [Range::new(0x2000, 0x2000, Type::PoolTestPayload)];
            assert!(
                pool.as_mut()
                    .init(zbi_ranges, preallocated_ranges, Some(DEFAULT_MIN_ADDR), None)
                    .is_ok()
            );

            // A subrange at the start of a larger coalesced range can also move backwards into
            // preceding free RAM, freeing any unused tail while leaving the rest of the original
            // range intact.
            //
            // Original:                    <------->
            // Resized:                     <----------->
            // Before:      [  PB   |  FR   |      PTP      ]
            // After:       [  PB   |    PTP    |FR |  PTP  ]
            //                      ^
            //                       Returned address
            assert_eq!(pool.as_mut().resize(&original, 0x1800, 0x1000).ok(), Some(0x1000));
            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1800, Type::PoolTestPayload)));
            assert_eq!(iter.next(), Some(Range::new(0x2800, 0x800, Type::FreeRam)));
            assert_eq!(iter.next(), Some(Range::new(0x3000, 0x1000, Type::PoolTestPayload)));
            assert_eq!(iter.next(), None);
        }

        {
            //              |-------|-------|-------|
            // Pool:        [  PB   |  PTP  |FR ]
            let original = Range::new(0x1000, 0x1000, Type::PoolTestPayload);
            stack_pin_init!(let pool = uninit_test_pool());
            let zbi_ranges = &mut [
                new_zbi_range(0, 0x1000, zbi::MemType::RAM),
                new_zbi_range(0x2000, 0x800, zbi::MemType::RAM),
            ];
            let preallocated_ranges = &mut [original];
            assert!(
                pool.as_mut()
                    .init(zbi_ranges, preallocated_ranges, Some(DEFAULT_MIN_ADDR), None)
                    .is_ok()
            );

            // Fail to resize when there is not enough contiguous free RAM to meet the
            // constraints.
            //
            // Original:            <------->
            // Resized:             <--------------->
            // Before:      [  PB   |  PTP  |FR ]
            // After:       Err
            assert!(pool.as_mut().resize(&original, 0x2000, 0x1000).is_err());
        }
    }

    // Basic tests for find containing range.
    #[test]
    fn find_containing_range() {
        //         |-----|-----|-----|
        //         [       FR        ]
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [new_zbi_range(0, 0x3000, zbi::MemType::RAM)];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

        //         [ PB  |    FR     ]
        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0x1000, 0x2000, Type::FreeRam)));
        assert_eq!(iter.next(), None);

        //         v
        // Input:  [ PB  |    FR     ]
        // Output: [ PB  ]
        assert_eq!(
            pool.as_ref().find_containing_range(DEFAULT_MIN_ADDR),
            Some(Range::new(0, 0x1000, Type::PoolBookkeeping))
        );

        //              v
        // Input:  [ PB  |    FR     ]
        // Output: [ PB  ]
        assert_eq!(
            pool.as_ref().find_containing_range(0xfff),
            Some(Range::new(0, 0x1000, Type::PoolBookkeeping))
        );

        //               v
        // Input:  [ PB  |    FR     ]
        // Output:       [    FR     ]
        assert_eq!(
            pool.as_ref().find_containing_range(0x1000),
            Some(Range::new(0x1000, 0x2000, Type::FreeRam))
        );

        //                     v
        // Input:  [ PB  |    FR     ]
        // Output:       [    FR     ]
        assert_eq!(
            pool.as_ref().find_containing_range(0x2000),
            Some(Range::new(0x1000, 0x2000, Type::FreeRam))
        );

        //                          v
        // Input:  [ PB  |    FR     ]
        // Output:       [    FR     ]
        assert_eq!(
            pool.as_ref().find_containing_range(0x2fff),
            Some(Range::new(0x1000, 0x2000, Type::FreeRam))
        );

        //                           v
        // Input:  [ PB  |    FR     ]
        // Output: None
        assert_eq!(pool.as_ref().find_containing_range(0x3000), None);
    }

    // Basic behavior of `update_ram_subranges()`.
    #[test]
    fn ram_subrange_updates() {
        //              |-------|-------|-------|-------|-------|-------|-------|
        // Memory map:  [          FR           |  DZ   |  FR   ]       [  FR   ]
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [
            new_zbi_range(0, 0x3000, zbi::MemType::RAM),
            new_zbi_range(0x4000, 0x1000, zbi::MemType::RAM),
            new_zbi_range(0x6000, 0x1000, zbi::MemType::RAM),
        ];
        let preallocated_ranges = &mut [Range::new(0x3000, 0x1000, Type::DataZbi)];
        assert!(
            pool.as_mut()
                .init(zbi_ranges, preallocated_ranges, Some(DEFAULT_MIN_ADDR), None)
                .is_ok()
        );

        // Pool:        [  PB   |      FR       |  DZ   |  FR   ]       [  FR   ]
        {
            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x2000, Type::FreeRam)));
            assert_eq!(iter.next(), Some(Range::new(0x3000, 0x1000, Type::DataZbi)));
            assert_eq!(iter.next(), Some(Range::new(0x4000, 0x1000, Type::FreeRam)));
            assert_eq!(iter.next(), Some(Range::new(0x6000, 0x1000, Type::FreeRam)));
            assert_eq!(iter.next(), None);
        }

        //                          <--------------->
        // Before:      [  PB   |      FR       |  DZ   |  FR   ]       [  FR   ]
        // After:       [  PB   |FR |      PTP      |DZ |  FR   ]       [  FR   ]
        {
            assert!(
                pool.as_mut().update_ram_subranges(Type::PoolTestPayload, 0x1800, 0x2000).is_ok()
            );

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x800, Type::FreeRam)));
            assert_eq!(iter.next(), Some(Range::new(0x1800, 0x2000, Type::PoolTestPayload)));
            assert_eq!(iter.next(), Some(Range::new(0x3800, 0x800, Type::DataZbi)));
            assert_eq!(iter.next(), Some(Range::new(0x4000, 0x1000, Type::FreeRam)));
            assert_eq!(iter.next(), Some(Range::new(0x6000, 0x1000, Type::FreeRam)));
            assert_eq!(iter.next(), None);
        }

        //                      <----------------------->
        // Before:      [  PB   |FR |      PTP      |DZ |  FR   ]       [  FR   ]
        // After:       [  PB   |          PTP          |  FR   ]       [  FR   ]
        {
            assert!(
                pool.as_mut().update_ram_subranges(Type::PoolTestPayload, 0x1000, 0x3000).is_ok()
            );

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x3000, Type::PoolTestPayload)));
            assert_eq!(iter.next(), Some(Range::new(0x4000, 0x1000, Type::FreeRam)));
            assert_eq!(iter.next(), Some(Range::new(0x6000, 0x1000, Type::FreeRam)));
            assert_eq!(iter.next(), None);
        }

        //                                              <----------------------->
        // Before:      [  PB   |          PTP          |  FR   ]       [  FR   ]
        // After:       [  PB   |              PTP              ]       [  PTP  ]
        {
            assert!(
                pool.as_mut().update_ram_subranges(Type::PoolTestPayload, 0x4000, 0x3000).is_ok()
            );

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
            assert_eq!(iter.next(), Some(Range::new(0x1000, 0x4000, Type::PoolTestPayload)));
            assert_eq!(iter.next(), Some(Range::new(0x6000, 0x1000, Type::PoolTestPayload)));
            assert_eq!(iter.next(), None);
        }

        // Bookkeeping ranges are not safe from being updated.
        //
        //              <------------------------------------------------------->
        // Before:      [  PB   |              PTP              ]       [  PTP  ]
        // After:       [                  PTP                  ]       [  PTP  ]
        {
            assert!(
                pool.as_mut()
                    .update_ram_subranges(Type::PoolTestPayload, DEFAULT_MIN_ADDR, 0x7000)
                    .is_ok()
            );

            let mut iter = pool.as_ref().iter();
            assert_eq!(iter.next(), Some(Range::new(0, 0x5000, Type::PoolTestPayload)));
            assert_eq!(iter.next(), Some(Range::new(0x6000, 0x1000, Type::PoolTestPayload)));
            assert_eq!(iter.next(), None);
        }
    }

    // Basic behavior of `truncate_total_ram()`.
    #[test]
    fn total_ram_truncation() {
        //              |-------|-------|
        // Pool:        [  PB   |  FR   ]
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [new_zbi_range(0, 0x2000, zbi::MemType::RAM)];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

        // New max capacity: 2 pages
        // Before:      [  PB   |  FR   ]
        // After:       [  PB   |  FR   ]
        assert!(pool.as_mut().truncate_total_ram(0x2000).is_ok());
        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::FreeRam)));
        assert_eq!(iter.next(), None);

        // New max capacity: 1.5 pages
        // Before:      [  PB   |  FR   ]
        // After:       [  PB   |FR |TR ]
        assert!(pool.as_mut().truncate_total_ram(0x1800).is_ok());
        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0x1000, 0x800, Type::FreeRam)));
        assert_eq!(iter.next(), Some(Range::new(0x1800, 0x800, Type::TruncatedRam)));
        assert_eq!(iter.next(), None);

        assert!(pool.as_mut().allocate(Type::PoolTestPayload, 0x800, 0x800).is_ok());
        // New max capacity: 1 page
        // Before:      [  PB   |PTP|TR ]
        // After:       [  PB   |  TR   ]
        assert!(pool.as_mut().truncate_total_ram(0x1000).is_ok());
        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::TruncatedRam)));
        assert_eq!(iter.next(), None);

        // New max capacity: 0.5 pages
        // Before:      [  PB   |  TR   ]
        // After:       [PB |    TR     ]
        assert!(pool.as_mut().truncate_total_ram(0x800).is_ok());
        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0, 0x800, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0x800, 0x1800, Type::TruncatedRam)));
        assert_eq!(iter.next(), None);

        // New max capacity: 0 pages
        // Before:      [PB |    TR     ]
        // After:       [      TR       ]
        assert!(pool.as_mut().truncate_total_ram(0).is_ok());
        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0, 0x2000, Type::TruncatedRam)));
        assert_eq!(iter.next(), None);

        // There is no free ram left to be allocated (or bookkeeping to track it)
        assert!(pool.as_mut().allocate(Type::PhysScratch, 0x1000, 0x1000).is_err());
    }

    // Behavior of ram truncation when Nvram is involved.
    #[test]
    fn total_ram_truncation_with_peripheral_and_nvram_ranges() {
        //              |---|---|---| ... |---|---|---| ... |---| ... |---|
        // Pool:        [PB |FR | P ]     [  PTP  |FR ]     [ N ]     [FR ]
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [
            new_zbi_range(0, 0x2000, zbi::MemType::RAM),
            new_zbi_range(0x2000, 0x1000, zbi::MemType::PERIPHERAL),
            new_zbi_range(0xc000, 0x1000, zbi::MemType::RAM),
            new_zbi_range(0x1e000, 0x1000, zbi::MemType::RAM),
        ];
        let preallocated_ranges = &mut [
            Range::new(0xa000, 0x2000, Type::PoolTestPayload),
            Range::new(0x14000, 0x1000, Type::Nvram),
        ];
        assert!(
            pool.as_mut()
                .init(zbi_ranges, preallocated_ranges, Some(DEFAULT_MIN_ADDR), None)
                .is_ok()
        );

        // New max capacity: 3 pages
        // Before:      [PB |FR | P ]     [  PTP  |FR ]     [ N ]     [FR ]
        // After:       [PB |FR | P ]     [PTP|  TR   ]     [ N ]     [TR ]
        assert!(pool.as_mut().truncate_total_ram(0x3000).is_ok());
        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::FreeRam)));
        assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::Peripheral)));
        assert_eq!(iter.next(), Some(Range::new(0xa000, 0x1000, Type::PoolTestPayload)));
        assert_eq!(iter.next(), Some(Range::new(0xb000, 0x2000, Type::TruncatedRam)));
        assert_eq!(iter.next(), Some(Range::new(0x14000, 0x1000, Type::Nvram)));
        assert_eq!(iter.next(), Some(Range::new(0x1e000, 0x1000, Type::TruncatedRam)));
        assert_eq!(iter.next(), None);

        // New max capacity: 0 pages
        // Before:      [PB |FR | P ]     [PTP|  TR   ]     [ N ]     [TR ]
        // After:       [  TR   | P ]     [    TR     ]     [ N ]     [TR ]
        assert!(pool.as_mut().truncate_total_ram(0).is_ok());
        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0, 0x2000, Type::TruncatedRam)));
        assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::Peripheral)));
        assert_eq!(iter.next(), Some(Range::new(0xa000, 0x3000, Type::TruncatedRam)));
        assert_eq!(iter.next(), Some(Range::new(0x14000, 0x1000, Type::Nvram)));
        assert_eq!(iter.next(), Some(Range::new(0x1e000, 0x1000, Type::TruncatedRam)));
        assert_eq!(iter.next(), None);
    }

    // Test behavior of operations on pool when there is no bookkeeping space.
    #[test]
    fn out_of_memory() {
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [new_zbi_range(0, 0x2000, zbi::MemType::RAM)];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

        // Allocate two byte ranges of different types until we cannot allocate anymore due to lack
        // of bookkeeping capacity.
        let types = [Type::PoolTestPayload, Type::ZbiTestPayload];
        let mut idx = 0;
        while pool.as_mut().allocate(types[idx % 2], 2, 1).is_ok() {
            idx += 1;
        }
        assert!(idx > 0);
        assert!(pool.as_mut().allocate(Type::PoolTestPayload, 1, 1).is_err());

        let allocated = pool
            .as_ref()
            .iter()
            .find(|r| r.ty() != Type::PoolBookkeeping && r.ty() != Type::FreeRam && r.size() > 1)
            .unwrap();
        // There isn't enough bookkeeping to track the new free range introduced by this call to
        // free.
        assert!(pool.as_mut().free(allocated.addr(), 1).is_err());

        let free_ram =
            pool.as_ref().iter().find(|r| r.ty() == Type::FreeRam && r.size() > 1).unwrap();
        // There is not enough bookkeeping to track the new test payload range introduced by the
        // call to update_ram_subranges.
        assert!(
            pool.as_mut().update_ram_subranges(Type::PoolTestPayload, free_ram.addr(), 1).is_err()
        );
    }

    // Marking a range before the first range in the pool as peripheral adds it to the start.
    #[test]
    fn mark_as_peripheral_before_first_range() {
        //              |---|---|---|---|---|---|---|---|---|---|---|---|---|---|
        // Pool:                                                [PB |    FR     ]
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [
            new_zbi_range(0xa000, 0x2000, zbi::MemType::RAM),
            new_zbi_range(0xc000, 0x2000, zbi::MemType::RAM),
        ];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

        //                                              <------->
        // Before:                                              [PB |    FR     ]
        // After:                                       [   P   |PB |    FR     ]
        let peripheral = Range::new(0x8000, 0x2000, Type::Peripheral);
        assert!(pool.as_mut().mark_as_peripheral(&peripheral).is_ok());

        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(peripheral));
        assert_eq!(iter.next(), Some(Range::new(0xa000, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0xb000, 0x3000, Type::FreeRam)));
        assert_eq!(iter.next(), None);
    }

    // Marking a range after the last range in the pool as peripheral appends it to the end.
    #[test]
    fn mark_as_peripheral_after_last_range() {
        //              |---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
        // Pool:                                                [PB |    FR     ]
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [
            new_zbi_range(0xa000, 0x2000, zbi::MemType::RAM),
            new_zbi_range(0xc000, 0x2000, zbi::MemType::RAM),
        ];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

        //                                                                      <------->
        // Before:                                              [PB |    FR     ]
        // After:                                               [PB |    FR     |   P   ]
        let peripheral = Range::new(0xe000, 0x2000, Type::Peripheral);
        assert!(pool.as_mut().mark_as_peripheral(&peripheral).is_ok());

        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0xa000, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0xb000, 0x3000, Type::FreeRam)));
        assert_eq!(iter.next(), Some(peripheral));
        assert_eq!(iter.next(), None);
    }

    // Marking an unmapped gap between two RAM ranges as peripheral inserts it between them.
    #[test]
    fn mark_as_peripheral_between_ranges() {
        //              |---|---|---|---|---|---|---|---|---|---|
        // Pool:                        [PB |FR ]       [  FR   ]
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [
            new_zbi_range(0x4000, 0x2000, zbi::MemType::RAM),
            new_zbi_range(0x8000, 0x2000, zbi::MemType::RAM),
        ];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

        //                                      <------->
        // Before:                      [PB |FR ]       [  FR   ]
        // After:                       [PB |FR |   P   |  FR   ]
        let peripheral = Range::new(0x6000, 0x2000, Type::Peripheral);
        assert!(pool.as_mut().mark_as_peripheral(&peripheral).is_ok());

        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0x4000, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0x5000, 0x1000, Type::FreeRam)));
        assert_eq!(iter.next(), Some(peripheral));
        assert_eq!(iter.next(), Some(Range::new(0x8000, 0x2000, Type::FreeRam)));
        assert_eq!(iter.next(), None);
    }

    // Marking a peripheral range that overlaps and abuts existing peripheral ranges merges them.
    #[test]
    fn mark_as_peripheral_between_ranges_merging() {
        //              |---|---|---|---|---|---|---|---|---|---|---|---|
        // Pool:                [PB |FR |   P   ]   [     P     |  FR   ]
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [
            new_zbi_range(0x2000, 0x2000, zbi::MemType::RAM),
            new_zbi_range(0x4000, 0x2000, zbi::MemType::PERIPHERAL),
            new_zbi_range(0x7000, 0x3000, zbi::MemType::PERIPHERAL),
            new_zbi_range(0xa000, 0x2000, zbi::MemType::RAM),
        ];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

        //                                  <------->
        // Before:              [PB |FR |   P   ]   [     P     |  FR   ]
        // After:               [PB |FR |           P           |  FR   ]
        let peripheral = Range::new(0x5000, 0x2000, Type::Peripheral);
        assert!(pool.as_mut().mark_as_peripheral(&peripheral).is_ok());

        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0x3000, 0x1000, Type::FreeRam)));
        assert_eq!(iter.next(), Some(Range::new(0x4000, 0x6000, Type::Peripheral)));
        assert_eq!(iter.next(), Some(Range::new(0xa000, 0x2000, Type::FreeRam)));
        assert_eq!(iter.next(), None);
    }

    // Marking a peripheral range separated from existing peripheral ranges by unmapped gaps does
    // not merge them.
    #[test]
    fn mark_as_peripheral_between_ranges_no_merging() {
        //              |---|---|---|---|---|---|---|---|---|---|---|---|
        // Pool:                [PB |FR | P ]           [ P ]   [  FR   ]
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [
            new_zbi_range(0x2000, 0x2000, zbi::MemType::RAM),
            new_zbi_range(0x4000, 0x1000, zbi::MemType::PERIPHERAL),
            new_zbi_range(0x8000, 0x1000, zbi::MemType::PERIPHERAL),
            new_zbi_range(0xa000, 0x2000, zbi::MemType::RAM),
        ];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

        //                                      <--->
        // Before:              [PB |FR | P ]           [ P ]   [  FR   ]
        // After:               [PB |FR | P ]   [ P ]   [ P ]   [  FR   ]
        let peripheral = Range::new(0x6000, 0x1000, Type::Peripheral);
        assert!(pool.as_mut().mark_as_peripheral(&peripheral).is_ok());

        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0x3000, 0x1000, Type::FreeRam)));
        assert_eq!(iter.next(), Some(Range::new(0x4000, 0x1000, Type::Peripheral)));
        assert_eq!(iter.next(), Some(peripheral));
        assert_eq!(iter.next(), Some(Range::new(0x8000, 0x1000, Type::Peripheral)));
        assert_eq!(iter.next(), Some(Range::new(0xa000, 0x2000, Type::FreeRam)));
        assert_eq!(iter.next(), None);
    }

    // Marking a peripheral range starting before the first range and spanning existing peripheral
    // ranges merges them.
    #[test]
    fn mark_as_peripheral_before_ranges_with_merging() {
        //              |---|---|---|---|---|---|---|---|
        // Pool:                [ P ]   [ P |PB |  FR   ]
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [
            new_zbi_range(0x2000, 0x1000, zbi::MemType::PERIPHERAL),
            new_zbi_range(0x4000, 0x1000, zbi::MemType::PERIPHERAL),
            new_zbi_range(0x5000, 0x3000, zbi::MemType::RAM),
        ];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

        //                  <--------------->
        // Before:              [ P ]   [ P |PB |  FR   ]
        // After:           [       P       |PB |  FR   ]
        let peripheral = Range::new(0x1000, 0x4000, Type::Peripheral);
        assert!(pool.as_mut().mark_as_peripheral(&peripheral).is_ok());

        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0x1000, 0x4000, Type::Peripheral)));
        assert_eq!(iter.next(), Some(Range::new(0x5000, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0x6000, 0x2000, Type::FreeRam)));
        assert_eq!(iter.next(), None);
    }

    // Marking a peripheral range directly adjacent to two peripheral ranges coalesces all three.
    #[test]
    fn mark_as_peripheral_adjacent_bounds() {
        //              |---|---|---|---|---|---|---|---|---|---|---|---|
        // Pool:                [PB |FR | P ]           [ P |    FR     ]
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [
            new_zbi_range(0x2000, 0x2000, zbi::MemType::RAM),
            new_zbi_range(0x4000, 0x1000, zbi::MemType::PERIPHERAL),
            new_zbi_range(0x8000, 0x1000, zbi::MemType::PERIPHERAL),
            new_zbi_range(0x9000, 0x3000, zbi::MemType::RAM),
        ];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

        //                                  <----------->
        // Before:              [PB |FR | P ]           [ P |    FR     ]
        // After:               [PB |FR |         P         |    FR     ]
        let peripheral = Range::new(0x5000, 0x3000, Type::Peripheral);
        assert!(pool.as_mut().mark_as_peripheral(&peripheral).is_ok());

        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0x3000, 0x1000, Type::FreeRam)));
        assert_eq!(iter.next(), Some(Range::new(0x4000, 0x5000, Type::Peripheral)));
        assert_eq!(iter.next(), Some(Range::new(0x9000, 0x3000, Type::FreeRam)));
        assert_eq!(iter.next(), None);
    }

    // Marking a peripheral range that encompasses an interior peripheral range and abuts two outer
    // peripheral ranges coalesces all of them.
    #[test]
    fn mark_as_peripheral_adjacent_bounds_with_intersecting_range() {
        //              |---|---|---|---|---|---|---|---|---|---|---|---|
        // Pool:                [PB |FR | P ]   [ P ]   [ P |    FR     ]
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [
            new_zbi_range(0x2000, 0x2000, zbi::MemType::RAM),
            new_zbi_range(0x4000, 0x1000, zbi::MemType::PERIPHERAL),
            new_zbi_range(0x6000, 0x1000, zbi::MemType::PERIPHERAL),
            new_zbi_range(0x8000, 0x1000, zbi::MemType::PERIPHERAL),
            new_zbi_range(0x9000, 0x3000, zbi::MemType::RAM),
        ];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

        //                                  <----------->
        // Before:              [PB |FR | P ]   [ P ]   [ P |    FR     ]
        // After:               [PB |FR |         P         |    FR     ]
        let peripheral = Range::new(0x5000, 0x3000, Type::Peripheral);
        assert!(pool.as_mut().mark_as_peripheral(&peripheral).is_ok());

        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0x3000, 0x1000, Type::FreeRam)));
        assert_eq!(iter.next(), Some(Range::new(0x4000, 0x5000, Type::Peripheral)));
        assert_eq!(iter.next(), Some(Range::new(0x9000, 0x3000, Type::FreeRam)));
        assert_eq!(iter.next(), None);
    }

    // Marking a range as peripheral fails if it overlaps any non-peripheral range.
    #[test]
    fn mark_as_peripheral_overlaps_with_non_peripheral() {
        //              |---|---|---|---|---|---|---|---|---|
        // Pool:        [PB |    FR     ]   [      FR       ]
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [
            new_zbi_range(0, 0x4000, zbi::MemType::RAM),
            new_zbi_range(0x5000, 0x4000, zbi::MemType::RAM),
        ];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

        //              <--->
        //              [PB |    FR     ]   [      FR       ]
        assert!(
            pool.as_mut().mark_as_peripheral(&Range::new(0, 0x1000, Type::Peripheral)).is_err()
        );
        //                                  <--->
        //              [PB |    FR     ]   [      FR       ]
        assert!(
            pool.as_mut()
                .mark_as_peripheral(&Range::new(0x5000, 0x1000, Type::Peripheral))
                .is_err()
        );
    }

    // A peripheral run before the first RAM range is coalesced and expanded to 1 GiB alignment.
    #[test]
    fn coalesce_peripheral_single_run_at_start() {
        // Each tick is 0x40000 pages.
        //              |-------|-------|-------|-------|-------|-------|-------|-------|-------|
        // Pool:                                [PB|                     FR                     ]
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [
            new_zbi_range(0xc0000000, 0x80000000, zbi::MemType::RAM),
            new_zbi_range(0x140000000, 0x100000000, zbi::MemType::RAM),
        ];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

        assert!(
            pool.as_mut()
                .mark_as_peripheral(&Range::new(0x10000000, 0x40000, Type::Peripheral))
                .is_ok()
        );
        assert!(
            pool.as_mut()
                .mark_as_peripheral(&Range::new(0x2f400000, 0x400, Type::Peripheral))
                .is_ok()
        );

        // Before:       [P] [P]                [PB|                     FR                     ]
        // After:       [   P   ]               [PB|                     FR                     ]
        pool.as_mut().coalesce_peripherals(&[30, 21, 12]);

        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0, 0x40000000, Type::Peripheral)));
        assert_eq!(iter.next(), Some(Range::new(0xc0000000, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0xc0001000, 0x17ffff000, Type::FreeRam)));
        assert_eq!(iter.next(), None);
    }

    // When 1 GiB alignment would overlap adjacent RAM, `coalesce_peripherals()` falls back to the
    // next alignment (2 MiB).
    #[test]
    fn coalesce_peripheral_worse_alignment() {
        // Each tick is 0x40000 pages.
        //              |-----|-----|-----|-----|-----|-----|-----|-----|-----|-----|-----|
        // Pool:                          [PB|     FR    ]        [          FR           ]
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [
            new_zbi_range(0xc0000000, 0xa0000000, zbi::MemType::RAM),
            new_zbi_range(0x1a0000000, 0x100000000, zbi::MemType::RAM),
        ];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

        assert!(
            pool.as_mut()
                .mark_as_peripheral(&Range::new(0x160500000, 0x40000, Type::Peripheral))
                .is_ok()
        );
        assert!(
            pool.as_mut()
                .mark_as_peripheral(&Range::new(0x19ff00000, 0x100000, Type::Peripheral))
                .is_ok()
        );

        //                                            <----------->
        // Before:                        [PB|     FR    ] [P]  [P|          FR           ]
        // After:                         [PB|     FR    ] [   P  |          FR           ]
        pool.as_mut().coalesce_peripherals(&[30, 21, 12]);

        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0xc0000000, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0xc0001000, 0x9ffff000, Type::FreeRam)));
        assert_eq!(iter.next(), Some(Range::new(0x160400000, 0x3fc00000, Type::Peripheral)));
        assert_eq!(iter.next(), Some(Range::new(0x1a0000000, 0x100000000, Type::FreeRam)));
        assert_eq!(iter.next(), None);
    }

    // A peripheral run between two RAM ranges is coalesced and expanded to 1 GiB alignment.
    #[test]
    fn coalesce_peripheral_single_run_at_middle() {
        // Each tick is 0x40000 pages.
        //              |-----|-----|-----|-----|-----|-----|-----|-----|-----|
        // Pool:                          [PB|   FR   ]           [    FR     ]
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [
            new_zbi_range(0xc0000000, 0x80000000, zbi::MemType::RAM),
            new_zbi_range(0x1c0000000, 0x80000000, zbi::MemType::RAM),
        ];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

        assert!(
            pool.as_mut()
                .mark_as_peripheral(&Range::new(0x150000000, 0x40000, Type::Peripheral))
                .is_ok()
        );
        assert!(
            pool.as_mut()
                .mark_as_peripheral(&Range::new(0x1af400000, 0x400, Type::Peripheral))
                .is_ok()
        );

        // Before:                        [PB|   FR   ] [P]   [P] [    FR     ]
        // After:                         [PB|   FR   |     P     |    FR     ]
        pool.as_mut().coalesce_peripherals(&[30, 21, 12]);

        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0xc0000000, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0xc0001000, 0x7ffff000, Type::FreeRam)));
        assert_eq!(iter.next(), Some(Range::new(0x140000000, 0x80000000, Type::Peripheral)));
        assert_eq!(iter.next(), Some(Range::new(0x1c0000000, 0x80000000, Type::FreeRam)));
        assert_eq!(iter.next(), None);
    }

    // A peripheral run after the last RAM range is coalesced and expanded to 1 GiB alignment.
    #[test]
    fn coalesce_peripheral_single_run_at_end() {
        // Each tick is 0x40000 pages.
        //         |----|----|----|----|----|----|----|----|----|----|----|----|----|----|----|----|
        // Pool:                  [PB|  FR  ]         [   FR    ]
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [
            new_zbi_range(0xc0000000, 0x80000000, zbi::MemType::RAM),
            new_zbi_range(0x1c0000000, 0x80000000, zbi::MemType::RAM),
        ];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

        assert!(
            pool.as_mut()
                .mark_as_peripheral(&Range::new(0x250000000, 0x40000, Type::Peripheral))
                .is_ok()
        );
        assert!(
            pool.as_mut()
                .mark_as_peripheral(&Range::new(0x3ef400000, 0x400, Type::Peripheral))
                .is_ok()
        );

        // Before:                [PB|  FR  ]         [   FR    ] [P]                          [P]
        // After:                 [PB|  FR  ]         [   FR    |                P                 ]
        pool.as_mut().coalesce_peripherals(&[30, 21, 12]);

        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0xc0000000, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0xc0001000, 0x7ffff000, Type::FreeRam)));
        assert_eq!(iter.next(), Some(Range::new(0x1c0000000, 0x80000000, Type::FreeRam)));
        assert_eq!(iter.next(), Some(Range::new(0x240000000, 0x1c0000000, Type::Peripheral)));
        assert_eq!(iter.next(), None);
    }

    // Multiple peripheral runs separated by RAM ranges are each coalesced independently.
    #[test]
    fn coalesce_peripheral_multiple_runs() {
        // Each tick is 0x40000 pages.
        //          |-----|-----|-----|-----|-----|-----|-----|-----|-----|-----|-----|-----|-----|
        // Pool:                      [PB|   FR   ]           [    FR     ]
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [
            new_zbi_range(0xc0000000, 0x80000000, zbi::MemType::RAM),
            new_zbi_range(0x1c0000000, 0x80000000, zbi::MemType::RAM),
        ];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

        assert!(
            pool.as_mut()
                .mark_as_peripheral(&Range::new(0x10000000, 0x40000, Type::Peripheral))
                .is_ok()
        );
        assert!(
            pool.as_mut()
                .mark_as_peripheral(&Range::new(0x60000000, 0x40000, Type::Peripheral))
                .is_ok()
        );
        assert!(
            pool.as_mut()
                .mark_as_peripheral(&Range::new(0x90000000, 0x40000, Type::Peripheral))
                .is_ok()
        );

        assert!(
            pool.as_mut()
                .mark_as_peripheral(&Range::new(0x150000000, 0x40000, Type::Peripheral))
                .is_ok()
        );
        assert!(
            pool.as_mut()
                .mark_as_peripheral(&Range::new(0x180000000, 0x4800, Type::Peripheral))
                .is_ok()
        );
        assert!(
            pool.as_mut()
                .mark_as_peripheral(&Range::new(0x1af400000, 0x3c00, Type::Peripheral))
                .is_ok()
        );

        assert!(
            pool.as_mut()
                .mark_as_peripheral(&Range::new(0x2f8400000, 0x40000, Type::Peripheral))
                .is_ok()
        );
        assert!(
            pool.as_mut()
                .mark_as_peripheral(&Range::new(0x300200000, 0x400, Type::Peripheral))
                .is_ok()
        );

        // Before:   [P]    [P]   [P] [PB|   FR   ] [P][P][P] [    FR     ]              [P] [P]
        // After:   [        P        |PB|   FR   |     P     |    FR     ]           [     P     ]
        pool.as_mut().coalesce_peripherals(&[30, 21, 12]);

        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0, 0xc0000000, Type::Peripheral)));
        assert_eq!(iter.next(), Some(Range::new(0xc0000000, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0xc0001000, 0x7ffff000, Type::FreeRam)));
        assert_eq!(iter.next(), Some(Range::new(0x140000000, 0x80000000, Type::Peripheral)));
        assert_eq!(iter.next(), Some(Range::new(0x1c0000000, 0x80000000, Type::FreeRam)));
        assert_eq!(iter.next(), Some(Range::new(0x2c0000000, 0x80000000, Type::Peripheral)));
        assert_eq!(iter.next(), None);
    }

    // Replacing an entire tracked range updates it in place without adding a node.
    //
    //         |-----|-----|
    //               <----->
    // Before: [ PB  | FR  ]
    // After:  [ PB  | PTP ]
    #[test]
    fn insert_subrange_exact() {
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [new_zbi_range(0, 0x2000, zbi::MemType::RAM)];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

        let subrange = Range::new(0x1000, 0x1000, Type::PoolTestPayload);
        assert_eq!(pool.as_mut().insert_subrange(subrange), Ok(()));
        assert_eq!(pool.as_ref().len(), 2);

        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(subrange));
        assert_eq!(iter.next(), None);
    }

    // Inserting a prefix subrange splits the containing range into two.
    //
    //         |-----|-----|-----|
    //               <----->
    // Before: [ PB  |    FR     ]
    // After:  [ PB  | PTP | FR  ]
    #[test]
    fn insert_subrange_prefix() {
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [new_zbi_range(0, 0x3000, zbi::MemType::RAM)];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

        let subrange = Range::new(0x1000, 0x1000, Type::PoolTestPayload);
        assert_eq!(pool.as_mut().insert_subrange(subrange), Ok(()));
        assert_eq!(pool.as_ref().len(), 3);

        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(subrange));
        assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::FreeRam)));
        assert_eq!(iter.next(), None);
    }

    // Inserting a suffix subrange splits the containing range into two at the end of the list.
    //
    //         |-----|-----|-----|
    //                     <----->
    // Before: [ PB  |    FR     ]
    // After:  [ PB  | FR  | PTP ]
    #[test]
    fn insert_subrange_suffix() {
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [new_zbi_range(0, 0x3000, zbi::MemType::RAM)];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

        let subrange = Range::new(0x2000, 0x1000, Type::PoolTestPayload);
        assert_eq!(pool.as_mut().insert_subrange(subrange), Ok(()));
        assert_eq!(pool.as_ref().len(), 3);

        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::FreeRam)));
        assert_eq!(iter.next(), Some(subrange));
        assert_eq!(iter.next(), None);
    }

    // Inserting a strictly interior subrange splits the containing range into three.
    //
    //         |-----|-----|-----|-----|
    //                     <----->
    // Before: [ PB  |       FR        ]
    // After:  [ PB  | FR  | PTP | FR  ]
    #[test]
    fn insert_subrange_middle() {
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [new_zbi_range(0, 0x4000, zbi::MemType::RAM)];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

        let subrange = Range::new(0x2000, 0x1000, Type::PoolTestPayload);
        assert_eq!(pool.as_mut().insert_subrange(subrange), Ok(()));
        assert_eq!(pool.as_ref().len(), 4);

        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0x1000, 0x1000, Type::FreeRam)));
        assert_eq!(iter.next(), Some(subrange));
        assert_eq!(iter.next(), Some(Range::new(0x3000, 0x1000, Type::FreeRam)));
        assert_eq!(iter.next(), None);
    }

    // Subranges inserted among disjoint ranges split only their containing range.
    //
    //         |-----|-----|-----|-----|-----|-----|-----|-----|-----|
    //                           <----->           <----->
    //                                       <----->
    // Before: [ PB  |       FR        ]     [          FR           ]
    // After:  [ PB  |    FR     | DZ  ]     [ DZ  | PTP |    FR     ]
    #[test]
    fn insert_subrange_among_multiple_ranges() {
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [
            new_zbi_range(0, 0x4000, zbi::MemType::RAM),
            new_zbi_range(0x5000, 0x4000, zbi::MemType::RAM),
        ];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

        let r0 = Range::new(0x3000, 0x1000, Type::DataZbi);
        let r1 = Range::new(0x6000, 0x1000, Type::PoolTestPayload);
        let r2 = Range::new(0x5000, 0x1000, Type::DataZbi);
        assert_eq!(pool.as_mut().insert_subrange(r0), Ok(()));
        assert_eq!(pool.as_mut().insert_subrange(r1), Ok(()));
        assert_eq!(pool.as_mut().insert_subrange(r2), Ok(()));
        assert_eq!(pool.as_ref().len(), 6);

        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::PoolBookkeeping)));
        assert_eq!(iter.next(), Some(Range::new(0x1000, 0x2000, Type::FreeRam)));
        assert_eq!(iter.next(), Some(r0));
        assert_eq!(iter.next(), Some(r2));
        assert_eq!(iter.next(), Some(r1));
        assert_eq!(iter.next(), Some(Range::new(0x7000, 0x2000, Type::FreeRam)));
        assert_eq!(iter.next(), None);
    }

    // Inserting a subrange not contained in any tracked range panics.
    #[test]
    #[should_panic(expected = "subrange is not contained in any tracked range")]
    fn insert_subrange_not_contained() {
        stack_pin_init!(let pool = uninit_test_pool());
        let zbi_ranges = &mut [
            new_zbi_range(0, 0x2000, zbi::MemType::RAM),
            new_zbi_range(0x4000, 0x1000, zbi::MemType::RAM),
        ];
        assert!(pool.as_mut().init(zbi_ranges, &mut [], Some(DEFAULT_MIN_ADDR), None).is_ok());

        let _ = pool.as_mut().insert_subrange(Range::new(0x2000, 0x1000, Type::PoolTestPayload));
    }

    //         |-----|-----|-----|
    // Cursor:          V
    // Before: [ FR  | FR  | FR  ]
    // After:  [       FR        ]
    #[test]
    fn coalesce_merges_adjacent_neighbors() {
        stack_pin_init!(let pool = uninit_test_pool());
        unsafe { pool.as_mut().populate_as_bookkeeping(0, Pool::BOOKKEEPING_CHUNK_SIZE) };
        assert_eq!(pool.as_mut().push_back(Range::new(0, 0x1000, Type::FreeRam)), Ok(()));
        assert_eq!(pool.as_mut().push_back(Range::new(0x1000, 0x1000, Type::FreeRam)), Ok(()));
        assert_eq!(pool.as_mut().push_back(Range::new(0x2000, 0x1000, Type::FreeRam)), Ok(()));

        let mut cursor = pool.as_mut().front_cursor().unwrap().into_next().unwrap();
        cursor.coalesce();

        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0, 0x3000, Type::FreeRam)));
        assert_eq!(iter.next(), None);
    }

    //         |-----|-----|-----|-----|
    // Cursor:                V
    // Before: [ FR  ]     [ FR  | DZ  ]
    // After:  [ FR  ]     [ FR  | DZ  ]
    #[test]
    fn coalesce_skips_non_adjacent_and_different_types() {
        stack_pin_init!(let pool = uninit_test_pool());
        unsafe { pool.as_mut().populate_as_bookkeeping(0, Pool::BOOKKEEPING_CHUNK_SIZE) };
        assert_eq!(pool.as_mut().push_back(Range::new(0, 0x1000, Type::FreeRam)), Ok(()));
        assert_eq!(pool.as_mut().push_back(Range::new(0x2000, 0x1000, Type::FreeRam)), Ok(()));
        assert_eq!(pool.as_mut().push_back(Range::new(0x3000, 0x1000, Type::DataZbi)), Ok(()));

        let mut cursor = pool.as_mut().front_cursor().unwrap().into_next().unwrap();
        cursor.coalesce();

        let mut iter = pool.as_ref().iter();
        assert_eq!(iter.next(), Some(Range::new(0, 0x1000, Type::FreeRam)));
        assert_eq!(iter.next(), Some(Range::new(0x2000, 0x1000, Type::FreeRam)));
        assert_eq!(iter.next(), Some(Range::new(0x3000, 0x1000, Type::DataZbi)));
        assert_eq!(iter.next(), None);
    }
}
