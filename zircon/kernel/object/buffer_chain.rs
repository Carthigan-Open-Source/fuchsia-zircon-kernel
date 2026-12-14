// Copyright 2018 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! BufferChain is a list of buffers allocated from the PMM.
//!
//! It's designed for use with channel messages. Pages backing a BufferChain are marked as
//! vm_page_state::IPC.
//!
//! The BufferChain object itself lives *inside* its first buffer. Here's what it looks like:
//!
//!   +--------------------------------+     +--------------------------------+
//!   | page                           |     | page                           |
//!   |+------------------------------+|     |+------------------------------+|
//!   || Buffer                       |+---->|| Buffer                       ||
//!   || raw_data:   +---------------+||     || raw_data:    +--------------+||
//!   ||             |  BufferChain  |||     ||              | message data |||
//!   || reserved -> | ~~~~~~~~~~~~~ |||     || reserved = 0 |  continued   |||
//!   ||             |  message data |||     ||              |              |||
//!   ||             +---------------+||     ||              +--------------+||
//!   |+------------------------------+|     |+------------------------------+|
//!   +--------------------------------+     +--------------------------------+
//!
//! BufferChain does not dynamically allocate. An initial Alloc() call allocates a list of
//! pages that will be used to build the BufferChain. This allocation can exceed the size
//! actually used by the buffer chain and the excess buffers can be freed with a call to
//! FreeUnusedBuffers(). The motivation for sometimes allocating more than needed and later
//! freeing is that the number of needed buffers is sometimes initially unknown and it is
//! presumed to be more efficient to do a single allocation than multiple allocations.
//!
//! BufferChain uses a private PageCache to improve performance under load by
//! avoiding contention on the PMM. The page cache is tunable by the kernel
//! command line parameter kernel.bufferchain.reserve-pages.

use crate::page_cache::PageCache;
use crate::user_copy::{UserInPtr, UserOutPtr};
use crate::vm::page::{VmPage, VmPageDoublyLinkedList, VmPagePtr};
use crate::vm::page_state::VmPageState;
use crate::vm::physmap;
use boot_options::BootOptions;
use core::mem::{self, MaybeUninit, size_of};
use core::pin::Pin;
use core::ptr::{self, NonNull};
use core::{cmp, slice};
use fbl::{Canary, SinglyLinkedList, SinglyLinkedListContainable, SinglyLinkedListNode};
use lazy_init::LazyInit;
use pin_init::{PinInit, pin_data, pin_init, pinned_drop};
use return_abi::Status64;
use zr::static_assert;
use zx_status::Status;

static PAGE_CACHE: LazyInit<PageCache> = LazyInit::uninit();

#[inline]
fn page_cache() -> &'static PageCache {
    &PAGE_CACHE
}

fn initialize_page_cache(_level: init::LkInitLevel) {
    let reserve_pages = BootOptions::get().bufferchain_reserve_pages as usize;
    let cache =
        PageCache::new(reserve_pages).expect("failed to initialize buffer chain page cache");
    // SAFETY: Single-threaded initialization during early boot before concurrency.
    unsafe {
        PAGE_CACHE.init(cache);
    }
}

// Initialize the cache after the percpu data structures are initialized.
init::lk_init_hook!(
    buffer_chain_page_cache_init,
    initialize_page_cache,
    init::LK_INIT_LEVEL_KERNEL
);

/// Size of a buffer backing `BufferChain`.
const BUFFER_SIZE: usize = page::SIZE;

/// Size of the header fields in a `Buffer`.
const BUFFER_FIELDS_SIZE: usize = 16;

/// `RAW_DATA_SIZE` is the maximum number of bytes that can fit in a single `Buffer`.
///
/// However, not every `Buffer` in a `BufferChain` can store this many bytes. The first `Buffer`
/// in a `BufferChain` is special because it also stores the chain itself. See also
/// `CONTIGUOUS_SIZE`.
const RAW_DATA_SIZE: usize = BUFFER_SIZE - BUFFER_FIELDS_SIZE;

/// A single fixed-size buffer within a `BufferChain`, occupying an entire physical page.
#[repr(C)]
#[derive(SinglyLinkedListContainable)]
struct Buffer {
    #[sll_node]
    node: SinglyLinkedListNode<Buffer>,
    canary: Canary<{ fbl::magic(b"BUFC") }>,
    reserved: u32,
    raw_data: MaybeUninit<[u8; RAW_DATA_SIZE]>,
}

static_assert!(size_of::<Buffer>() == BUFFER_SIZE);

impl Buffer {
    /// Returns a raw pointer to the usable data payload in this buffer.
    #[inline]
    fn data(&self) -> *const u8 {
        self.canary.assert();
        // SAFETY: `self.raw_data` has length `RAW_DATA_SIZE` and `reserved <= RAW_DATA_SIZE`.
        unsafe { self.raw_data.as_ptr().cast::<u8>().add(self.reserved as usize) }
    }

    /// Returns a mutable raw pointer to the usable data payload in this buffer.
    #[inline]
    fn data_mut(&mut self) -> *mut u8 {
        self.canary.assert();
        // SAFETY: `self.raw_data` has length `RAW_DATA_SIZE` and `reserved <= RAW_DATA_SIZE`.
        unsafe { self.raw_data.as_mut_ptr().cast::<u8>().add(self.reserved as usize) }
    }

    /// Returns the capacity in bytes of the usable data payload in this buffer.
    #[inline]
    fn size(&self) -> usize {
        RAW_DATA_SIZE - (self.reserved as usize)
    }

    /// Returns a mutable slice of the usable data payload in this buffer as maybe-uninitialized
    /// bytes.
    #[inline]
    fn as_mut_slice(&mut self) -> &mut [MaybeUninit<u8>] {
        self.canary.assert();
        // SAFETY: `self.raw_data` has length `RAW_DATA_SIZE` and `reserved <= RAW_DATA_SIZE`.
        unsafe {
            slice::from_raw_parts_mut(
                self.raw_data.as_mut_ptr().cast::<MaybeUninit<u8>>().add(self.reserved as usize),
                self.size(),
            )
        }
    }

    /// Initializes an uninitialized `Buffer` in the physical map of the given `page`.
    ///
    /// # Safety
    ///
    /// - `page_raw` must be a valid pointer to an allocated `VmPage` in `VmPageState::ALLOC` with
    ///   caller-serialized writes to `state_priv` and exclusive access to the page's kernel
    ///   physmap range, and `reserved as usize <= RAW_DATA_SIZE`.
    /// - **Postcondition:** Returns a non-null pointer to an initialized, unlinked `Buffer` in
    ///   the kernel physmap with write provenance covering the full `BUFFER_SIZE` page.
    #[inline]
    unsafe fn init_in_page(page_raw: NonNull<VmPage>, reserved: u32) -> NonNull<Buffer> {
        // SAFETY: Caller guarantees `page_raw` is a valid allocated `VmPage` with no conflicting
        // mutable reference.
        let page = unsafe { page_raw.as_ref() };

        // SAFETY: Caller guarantees serialized writes to `state_priv` and that `page` is currently
        // in `VmPageState::ALLOC`.
        unsafe { page.set_state_from(VmPageState::ALLOC, VmPageState::IPC) };

        let va =
            ptr::with_exposed_provenance_mut::<Buffer>(physmap::paddr_to_physmap(page.paddr()).0);

        // SAFETY: `va` is mapped in the kernel physmap for this physical page.
        unsafe {
            va.write(Buffer {
                node: SinglyLinkedListNode::new(),
                canary: Canary::new(),
                reserved,
                raw_data: MaybeUninit::uninit(),
            });
            NonNull::new_unchecked(va)
        }
    }

    /// Returns a slice of the usable data payload in this buffer as maybe-uninitialized bytes.
    #[cfg(ktest)]
    fn as_slice(&self) -> &[MaybeUninit<u8>] {
        self.canary.assert();
        // SAFETY: `self.raw_data` has length `RAW_DATA_SIZE` and `reserved <= RAW_DATA_SIZE`.
        unsafe {
            slice::from_raw_parts(
                self.raw_data.as_ptr().cast::<MaybeUninit<u8>>().add(self.reserved as usize),
                self.size(),
            )
        }
    }
}

/// `BufferChain` is a list of buffers allocated from the PMM, designed for channel messages.
///
/// The `BufferChain` object itself lives *inside* its first buffer and contains intrusive lists
/// (`used_pages`, `unused_pages`) that track physical memory pages backing the buffer chain.
/// Because intrusive list heads contain self-referential pointers, `BufferChain` is pinned
/// (`#[pin_data(PinnedDrop)]`) and cannot be moved in memory. It has no independent heap or
/// stack allocation; its storage is located directly within the `raw_data` payload of the first
/// physical page `Buffer`.
// Take care when adding fields as BufferChain lives inside the first buffer of buffers_.
#[pin_data(PinnedDrop)]
#[repr(C)]
pub struct BufferChain {
    buffers: SinglyLinkedList<NonNull<Buffer>>,
    // Iterator pointing to the last valid element in the buffer.
    buffer_tail: Option<NonNull<Buffer>>,
    // Position of the next byte to write in the Buffer pointed to by |buffer_tail|.
    buffer_offset: usize,
    // used_pages is a list of VmPage descriptors for the pages that back buffers.
    #[pin]
    used_pages: VmPageDoublyLinkedList,
    // unused_pages is a list of VmPage descriptors for pages that have been allocated but have
    // not yet been used. These pages will be migrated to used_pages once they are needed for
    // buffers.
    #[pin]
    unused_pages: VmPageDoublyLinkedList,
}

// SAFETY: `BufferChain` owns its backing memory and can be transferred across threads.
unsafe impl Send for BufferChain {}
// SAFETY: Concurrent reads to const methods are safe.
unsafe impl Sync for BufferChain {}

/// Size of `BufferChain` which lives inside the first buffer.
const BUFFER_CHAIN_SIZE: usize = size_of::<BufferChain>();

static_assert!(mem::offset_of!(Buffer, raw_data).is_multiple_of(mem::align_of::<BufferChain>()));
static_assert!(mem::align_of::<BufferChain>() <= BUFFER_SIZE);
static_assert!(BUFFER_CHAIN_SIZE <= u32::MAX as usize);

/// `CONTIGUOUS_SIZE` is the number of bytes guaranteed to be stored contiguously in any buffer.
pub const CONTIGUOUS_SIZE: usize = RAW_DATA_SIZE - BUFFER_CHAIN_SIZE;

#[pinned_drop]
impl PinnedDrop for BufferChain {
    fn drop(self: Pin<&mut Self>) {
        debug_assert!(self.used_pages.is_empty());
        debug_assert!(self.unused_pages.is_empty());
    }
}

/// Trait abstracting reading from either user memory or kernel memory for append operations.
// |PTR_IN| is a user_in_ptr-like type.
trait SourceReader {
    fn copy_to(&mut self, dst: &mut [MaybeUninit<u8>]) -> Result<(), Status>;
}

/// Adapter for copying from userspace pointers.
struct UserSource(UserInPtr<u8>);

impl SourceReader for UserSource {
    fn copy_to(&mut self, dst: &mut [MaybeUninit<u8>]) -> Result<(), Status> {
        let len = dst.len();
        self.0.copy_slice_from_user(dst)?;
        self.0 = self.0.byte_offset(len as isize);
        Ok(())
    }
}

/// Adapter for copying from kernel slices.
// Makes a &[u8] look like a SourceReader.
// Sometimes we need to copy data from kernel space. KernelSource allows us to implement the copy
// logic once for both &[u8] and UserInPtr<u8>.
struct KernelSource<'a>(&'a [u8]);

impl SourceReader for KernelSource<'_> {
    fn copy_to(&mut self, dst: &mut [MaybeUninit<u8>]) -> Result<(), Status> {
        let len = dst.len();
        let src = &self.0[..len];
        // SAFETY: `dst` has length `len` and `src` has length `len`.
        unsafe {
            ptr::copy_nonoverlapping(src.as_ptr(), dst.as_mut_ptr().cast::<u8>(), len);
        }
        self.0 = &self.0[len..];
        Ok(())
    }
}

impl BufferChain {
    /// Maximum number of backing pages supported by [`BufferChain::alloc`], sized to cover the
    /// largest channel `MessagePacket` payload and handles on 4 KiB pages using a fixed stack
    /// buffer.
    const MAX_BUFFERS: usize = 17;

    /// Maximum byte `size` accepted by [`BufferChain::alloc`].
    pub const MAX_SIZE: usize = Self::MAX_BUFFERS * RAW_DATA_SIZE - BUFFER_CHAIN_SIZE;

    /// Creates a `BufferChain` with enough buffers to store `size` bytes (at most
    /// [`Self::MAX_SIZE`]).
    ///
    /// The chain is initialized in-place inside the first buffer. It must be freed with
    /// `BufferChain::free`.
    ///
    /// # Errors
    ///
    /// Returns `Status::OUT_OF_RANGE` if `size` exceeds [`Self::MAX_SIZE`], or propagates page
    /// allocation failures from `PageCache`.
    ///
    /// # Safety
    ///
    /// - Caller must satisfy [`PageCache::alloc`]'s thread-context preconditions after
    ///   `buffer_chain_page_cache_init`.
    /// - **Postcondition:** On `Ok(chain)`, `chain` points to a uniquely owned, pinned
    ///   `BufferChain` initialized inside its first buffer with `16..BUFFER_SIZE` physmap write
    ///   provenance preserved for trailing payload data (such as `MessagePacket` at
    ///   `chain.as_ptr().add(1)`).
    #[inline]
    pub unsafe fn alloc(size: usize) -> Result<NonNull<Self>, Status> {
        if size <= CONTIGUOUS_SIZE {
            // SAFETY: Context preconditions are forwarded from `BufferChain::alloc`;
            // `CpuCacheGuard` is private to `page_cache`.
            let first_page = unsafe { page_cache().alloc_page() }?;
            // SAFETY: By `PageCache::alloc_page`'s postcondition, `first_page` is a valid,
            // exclusively owned, unlinked, non-loaned `ALLOC`-state page.
            return Ok(unsafe { Self::init_in_pages(first_page, &[]) });
        }
        // SAFETY: Context preconditions are forwarded from `BufferChain::alloc`.
        unsafe { Self::alloc_multi(size) }.map_err(Status::from)
    }

    /// Outlined multi-page allocation helper (expected to be called only when
    /// `size > CONTIGUOUS_SIZE`).
    ///
    /// # Safety
    ///
    /// - Caller must satisfy [`PageCache::alloc`]'s thread-context preconditions after
    ///   `buffer_chain_page_cache_init` (including no spinlocks held).
    /// - **Postcondition:** Same as [`Self::alloc`].
    #[inline(never)]
    unsafe fn alloc_multi(size: usize) -> Result<NonNull<Self>, Status64> {
        if size > Self::MAX_SIZE {
            core::hint::cold_path();
            return Err(Status::OUT_OF_RANGE.into());
        }
        static_assert!(BUFFER_CHAIN_SIZE > 0 && RAW_DATA_SIZE > 1);
        // `size <= Self::MAX_SIZE` prevents overflow and bounds `num_buffers` to `1..=MAX_BUFFERS`
        // (`2..=MAX_BUFFERS` when `size > CONTIGUOUS_SIZE`).
        let num_buffers = ((size + BUFFER_CHAIN_SIZE - 1) / RAW_DATA_SIZE) + 1;
        debug_assert!((2..=Self::MAX_BUFFERS).contains(&num_buffers));

        let mut pages = [MaybeUninit::<VmPagePtr>::uninit(); Self::MAX_BUFFERS];
        let dst = &mut pages[..num_buffers];
        // SAFETY: Thread-context preconditions are forwarded from `alloc_multi`; `CpuCacheGuard`
        // is private to `page_cache`.
        unsafe { page_cache().alloc(dst) }?;

        // SAFETY: By `PageCache::alloc`'s postcondition, every entry of `dst` was initialized with
        // a distinct, valid, exclusively owned, unlinked, non-loaned `ALLOC`-state `VmPagePtr`.
        let initialized = unsafe { dst.assume_init_ref() };
        // SAFETY: `num_buffers >= 1`, and `initialized` satisfies `init_in_pages`'s contract.
        Ok(unsafe { Self::init_in_pages(initialized[0], &initialized[1..]) })
    }

    /// Frees `chain` and all its backing buffers and pages.
    ///
    /// # Safety
    ///
    /// - `chain` must be a valid, uniquely owned pointer returned from `BufferChain::alloc`.
    /// - Caller must satisfy [`PageCache::allocate`]'s thread-context preconditions after
    ///   `buffer_chain_page_cache_init` (including no spinlocks held).
    pub unsafe fn free(mut chain: NonNull<Self>) {
        let (mut buffers, first_page, is_single) = {
            // SAFETY: Caller guarantees `chain` is valid and uniquely owned. The chain lives in
            // place inside its first buffer and is never moved.
            let mut this = unsafe { Pin::new_unchecked(chain.as_mut()) }.project();
            // Detach `buffers` and the first page before branching so the single-page fast path
            // does not reserve `free_multi`'s stack array.
            let buffers = mem::take(this.buffers);
            let first_page = this.used_pages.as_mut().pop_front();
            let is_single = this.used_pages.is_empty() && this.unused_pages.is_empty();
            (buffers, first_page, is_single)
        };

        if is_single {
            // Both page lists are empty; drop `chain` and its single `Buffer` before tail-calling
            // the register-only single-page cache free path.
            // SAFETY: `chain` points to an initialized `BufferChain` that is not accessed again,
            // and both intrusive page lists are empty, fulfilling `PinnedDrop`'s contract.
            unsafe { ptr::drop_in_place(chain.as_ptr()) };

            while let Some(buf) = buffers.pop_front() {
                // SAFETY: `buf` points to an initialized `Buffer` allocated in `first_page`, and
                // is not accessed again.
                unsafe { ptr::drop_in_place(buf.as_ptr()) };
            }

            if let Some(page) = first_page {
                // SAFETY: `page` was just unlinked from `used_pages`, is a valid, non-loaned,
                // exclusively owned page allocated from `page_cache()` whose `Buffer` and
                // `BufferChain` have been dropped, and thread-context preconditions are forwarded
                // from `free` (`CpuCacheGuard` is private to `page_cache`).
                unsafe { page_cache().free_page(VmPagePtr::new(page)) };
            }
            return;
        }

        core::hint::cold_path();
        // SAFETY: `chain` is still live and uniquely owned with `buffers` detached and
        // `first_page` popped from `used_pages`; thread-context preconditions are forwarded from
        // `free`.
        unsafe { Self::free_multi(chain, buffers, first_page) };
    }

    /// Outlined multi-page free path so [`Self::free`] does not reserve the `MAX_BUFFERS` stack
    /// array on single-page IPC messages.
    ///
    /// # Safety
    ///
    /// - `chain` must be a valid, uniquely owned pointer returned from `BufferChain::alloc` whose
    ///   `buffers` list has already been moved into `buffers` and whose first `used_pages` entry
    ///   has been popped into `first_page`.
    /// - Caller must satisfy [`PageCache::allocate`]'s thread-context preconditions after
    ///   `buffer_chain_page_cache_init` (including no spinlocks held).
    #[inline(never)]
    unsafe fn free_multi(
        mut chain: NonNull<Self>,
        mut buffers: SinglyLinkedList<NonNull<Buffer>>,
        first_page: Option<NonNull<VmPage>>,
    ) {
        // Every page in `used_pages` and `unused_pages` came from the single `BufferChain::alloc`
        // that created `chain` (`append` only moves pages between the two lists), so there are at
        // most `MAX_BUFFERS` of them.
        let mut pages = [MaybeUninit::<VmPagePtr>::uninit(); Self::MAX_BUFFERS];
        let count = {
            // SAFETY: Caller guarantees `chain` is valid and uniquely owned. The chain lives in
            // place inside its first buffer and is never moved.
            let this = unsafe { Pin::new_unchecked(chain.as_mut()) }.project();
            let mut dst = pages.iter_mut();
            if let Some(page) = first_page
                && let Some(slot) = dst.next()
            {
                slot.write(VmPagePtr::new(page));
            }
            for mut list in [this.used_pages, this.unused_pages] {
                while let Some(page) = list.as_mut().pop_front() {
                    if let Some(slot) = dst.next() {
                        slot.write(VmPagePtr::new(page));
                    } else {
                        debug_assert!(false);
                    }
                }
            }
            Self::MAX_BUFFERS - dst.len()
        };

        // Now both `used_pages` and `unused_pages` are completely empty.
        // SAFETY: `chain` points to an initialized `BufferChain` that is not accessed again, and
        // both intrusive page lists are empty, fulfilling `PinnedDrop`'s contract.
        unsafe {
            ptr::drop_in_place(chain.as_ptr());
        }

        while let Some(buf) = buffers.pop_front() {
            // SAFETY: `buf` points to an initialized `Buffer` allocated in one of `pages`, and is
            // not accessed again.
            unsafe {
                ptr::drop_in_place(buf.as_ptr());
            }
        }

        // SAFETY: Each `dst.next()` initialized one slot in ascending order, so `count <=
        // Self::MAX_BUFFERS` leading entries of `pages` are initialized `VmPagePtr`s, and
        // `MaybeUninit<VmPagePtr>` has the same layout as `VmPagePtr`.
        let pages = unsafe { slice::from_raw_parts(pages.as_ptr().cast::<VmPagePtr>(), count) };
        // SAFETY: `pages` transfers exclusive ownership of distinct, valid, non-loaned pages
        // allocated from `page_cache()` that were just unlinked from the chain's lists and whose
        // `Buffer`s and `BufferChain` have been dropped. Thread-context preconditions are
        // forwarded from `free_multi`, and `CpuCacheGuard` is private to `page_cache`.
        unsafe { page_cache().free_pages(pages) };
    }

    /// Initializes `BufferChain` in place inside `first_page` and attaches `rest` as unused pages.
    ///
    /// # Safety
    ///
    /// - `first_page` and every entry in `rest` must be distinct, valid, exclusively owned,
    ///   unlinked, non-loaned allocated pages in `VmPageState::ALLOC`.
    /// - **Postcondition:** Returns a uniquely owned, pinned `BufferChain` initialized inside
    ///   `first_page`'s buffer with `16..BUFFER_SIZE` physmap write provenance preserved for
    ///   trailing payload data (such as `MessagePacket` at `chain.as_ptr().add(1)`).
    #[inline]
    unsafe fn init_in_pages(first_page: VmPagePtr, rest: &[VmPagePtr]) -> NonNull<Self> {
        let first_raw = first_page.as_non_null();
        // SAFETY: `first_raw` is a valid, exclusively owned `ALLOC`-state page (serialized
        // `state_priv` write and exclusive physmap access); `BUFFER_CHAIN_SIZE <= u32::MAX` (by
        // `static_assert!`) and `BUFFER_CHAIN_SIZE <= RAW_DATA_SIZE` (enforced by the `const
        // CONTIGUOUS_SIZE` subtraction).
        let first_buffer = unsafe { Buffer::init_in_page(first_raw, BUFFER_CHAIN_SIZE as u32) };

        // Project `raw_data` with `&raw mut` (no intermediate `&mut MaybeUninit`) to retain full
        // `16..BUFFER_SIZE` write provenance from `first_buffer` for `MessagePacket` at `add(1)`.
        // SAFETY: `first_buffer` is mapped and valid in the kernel physmap for `size_of::<Buffer>`.
        let chain_ptr = unsafe { (&raw mut (*first_buffer.as_ptr()).raw_data).cast::<Self>() };
        let init = pin_init!(Self {
            buffers: {
                let mut list = SinglyLinkedList::new();
                // SAFETY: `first_buffer` is an unlinked Buffer pointer.
                unsafe { list.push_front_raw(first_buffer) };
                list
            },
            buffer_tail: Some(first_buffer),
            buffer_offset: 0,
            used_pages <- VmPageDoublyLinkedList::new(),
            unused_pages <- VmPageDoublyLinkedList::new(),
        });

        // Uses `#[doc(hidden)] __pinned_init` directly because Zircon's forked `pin-init` only
        // implements `InPlaceWrite::write_pin_init` for `&'static mut MaybeUninit<T>`, not physmap
        // backing pages reclaimed later.
        // SAFETY: `chain_ptr` points to freshly uninitialized, exclusively owned (non-aliasing)
        // `raw_data` storage that is properly aligned, writable, and large enough for
        // `size_of::<Self>()` (`BUFFER_CHAIN_SIZE <= RAW_DATA_SIZE` via `CONTIGUOUS_SIZE`, and
        // alignment enforced by the layout `static_assert!`s above), and remains pinned in
        // `first_page` until `ptr::drop_in_place` runs in `BufferChain::free`.
        let Ok(()) = unsafe { init.__pinned_init(chain_ptr) };

        // SAFETY:
        // - `Pin::new_unchecked(&mut *chain_ptr)`: `chain_ptr` was just initialized in place and
        //   is exclusively owned and stationary until dropped in `free`.
        // - `push_back_raw`: `first_raw` and each entry in `rest` are distinct, valid, unlinked,
        //   exclusively owned `VmPage` nodes whose ownership moves into this chain.
        // - `NonNull::new_unchecked`: `chain_ptr` derives from non-null `first_buffer`.
        unsafe {
            let chain = Pin::new_unchecked(&mut *chain_ptr).project();
            chain.used_pages.push_back_raw(first_raw);
            let mut unused = chain.unused_pages;
            for &page in rest {
                unused.as_mut().push_back_raw(page.as_non_null());
            }
            NonNull::new_unchecked(chain_ptr)
        }
    }

    /// Takes an unused page, initializes a new `Buffer` in it, and appends it to `buffers`.
    fn add_next_buffer(self: Pin<&mut Self>) -> Result<(), Status> {
        let this = self.project();
        let page_raw = this.unused_pages.pop_front().ok_or(Status::OUT_OF_RANGE)?;
        let tail = this.buffer_tail.ok_or(Status::OUT_OF_RANGE)?;
        // SAFETY: `page_raw` was just unlinked from `self.unused_pages`, so it is a valid,
        // unlinked page uniquely owned by this chain.
        unsafe { this.used_pages.push_back_raw(page_raw) };
        // SAFETY: Pages placed in `unused_pages` (by `init_in_pages`) remain exclusively owned by
        // `self` (serialized `state_priv` write and exclusive physmap access, protected by
        // `Pin<&mut Self>`) in `VmPageState::ALLOC`, and `0 <= RAW_DATA_SIZE`.
        let va = unsafe { Buffer::init_in_page(page_raw, 0) };
        // SAFETY: `tail` is the current valid tail node in `this.buffers`, and `va` points to the
        // freshly initialized, unlinked `Buffer` inside `page_raw`.
        unsafe { this.buffers.insert_after_raw(tail.as_ptr(), va) };
        *this.buffer_tail = Some(va);
        Ok(())
    }

    /// Skips the specified number of bytes, so they won't be consumed by `append_user` or
    /// `append_kernel`.
    ///
    /// Assumes that it is called only at the beginning of the buffer chain.
    #[inline]
    pub fn skip(self: Pin<&mut Self>, size: usize) {
        let this = self.project();
        debug_assert_eq!(*this.buffer_offset, 0);
        debug_assert!(size <= CONTIGUOUS_SIZE);
        *this.buffer_offset += size;
    }

    /// Appends |size| bytes from |src| to this chain.
    ///
    /// If there is insufficient remaining space in the buffer chain, ZX_ERR_OUT_OF_RANGE will be
    /// returned.
    pub fn append_user(
        self: Pin<&mut Self>,
        src: UserInPtr<u8>,
        size: usize,
    ) -> Result<(), Status> {
        self.append_common(UserSource(src), size)
    }

    /// Same as Append except |src| can be in kernel space.
    ///
    /// If there is insufficient remaining space in the buffer chain, ZX_ERR_OUT_OF_RANGE will be
    /// returned.
    pub fn append_kernel(self: Pin<&mut Self>, src: &[u8]) -> Result<(), Status> {
        self.append_common(KernelSource(src), src.len())
    }

    /// Copies |size| bytes from this chain starting at offset |src_offset| to |dst|.
    ///
    /// |src_offset| must be in the range [0, CONTIGUOUS_SIZE).
    pub fn copy_out(
        &self,
        mut dst: UserOutPtr<u8>,
        src_offset: usize,
        size: usize,
    ) -> Result<(), Status> {
        debug_assert!(src_offset < self.buffers.front().unwrap().size());
        let mut copy_offset = src_offset;
        let mut rem = size;
        for buf in self.buffers.iter() {
            if rem == 0 {
                break;
            }
            let copy_len = cmp::min(rem, buf.size() - copy_offset);
            // SAFETY: `copy_len` bytes starting at `copy_offset` were written by append.
            let src = unsafe { slice::from_raw_parts(buf.data().add(copy_offset), copy_len) };
            dst.copy_slice_to_user(src)?;
            dst = dst.byte_offset(copy_len as isize);
            rem -= copy_len;
            copy_offset = 0;
        }
        Ok(())
    }

    /// Free unused pages.
    ///
    /// # Safety
    ///
    /// Caller must satisfy [`PageCache::free`]'s contract after `buffer_chain_page_cache_init`.
    pub unsafe fn free_unused_buffers(self: Pin<&mut Self>) {
        let unused = self.project().unused_pages;
        if unused.is_empty() {
            return;
        }
        // SAFETY: `unused` transfers exclusive ownership of valid, non-loaned `ALLOC`-state pages
        // allocated from `page_cache()` that are in no page queue; thread-context preconditions are
        // forwarded from `free_unused_buffers`, and `CpuCacheGuard` is private to `page_cache`.
        unsafe { page_cache().free(unused) };
    }

    /// Common implementation for appending bytes from a source reader.
    fn append_common<R: SourceReader>(
        mut self: Pin<&mut Self>,
        mut src: R,
        size: usize,
    ) -> Result<(), Status> {
        if size == 0 {
            return Ok(());
        }
        let mut rem = size;
        while rem > 0 {
            let this = self.as_mut().project();
            let Some(mut tail) = *this.buffer_tail else {
                return Err(Status::OUT_OF_RANGE);
            };
            // SAFETY: `tail` is verified non-null and points to a valid Buffer.
            let buf = unsafe { tail.as_mut() };
            let offset = *this.buffer_offset;
            let copy_len = cmp::min(rem, buf.size() - offset);
            let dst = &mut buf.as_mut_slice()[offset..offset + copy_len];
            if let Err(status) = src.copy_to(dst) {
                *this.buffer_tail = None;
                return Err(status);
            }

            *this.buffer_offset += copy_len;
            rem -= copy_len;

            if rem > 0 {
                if let Err(status) = self.as_mut().add_next_buffer() {
                    *self.as_mut().project().buffer_tail = None;
                    return Err(status);
                }
                *self.as_mut().project().buffer_offset = 0;
            }
        }
        Ok(())
    }

    /// Returns a mutable pointer to the usable data payload in the first buffer.
    #[inline]
    pub fn first_buffer_data_mut(self: Pin<&mut Self>) -> *mut u8 {
        self.project().buffers.front_mut().unwrap().data_mut()
    }

    /// Returns true if the buffer chain has no buffers.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.buffers.is_empty()
    }

    /// Returns the number of buffers currently in the chain.
    #[cfg(ktest)]
    pub fn buffer_count(&self) -> usize {
        self.buffers.size_slow()
    }

    /// Returns an iterator over byte slices of each buffer in the chain.
    #[cfg(ktest)]
    pub fn buffers_data(&self) -> impl Iterator<Item = &[MaybeUninit<u8>]> {
        self.buffers.iter().map(Buffer::as_slice)
    }
}

/// In-tree kernel unit tests for `BufferChain`.
#[cfg(ktest)]
#[unittest::suite(name = "buffer_chain_rust")]
mod tests {
    use super::{BufferChain, CONTIGUOUS_SIZE, RAW_DATA_SIZE};
    use crate::user_memory::UserMemory;
    use core::ops::Deref;
    use unittest::{expect_eq, expect_err, expect_false, expect_ok, expect_true, unwrap_ok};

    fn make_user_in_byte(size: usize, val: u8) -> Option<(UserMemory, UserInPtr<u8>)> {
        let alloc_size = size.max(1);
        let mem = UserMemory::create(alloc_size)?;
        mem.commit_and_map(0..alloc_size).ok()?;
        let chunk = [val; 256];
        let mut offset = 0;
        while offset < size {
            let to_write = cmp::min(chunk.len(), size - offset);
            mem.vmo_write(&chunk[..to_write], offset as u64).ok()?;
            offset += to_write;
        }
        let ptr = UserInPtr::new(ptr::with_exposed_provenance::<u8>(mem.base()));
        Some((mem, ptr))
    }

    fn make_user_out(size: usize) -> Option<(UserMemory, UserOutPtr<u8>)> {
        let alloc_size = size.max(1);
        let mem = UserMemory::create(alloc_size)?;
        mem.commit_and_map(0..alloc_size).ok()?;
        let ptr = UserOutPtr::new(ptr::with_exposed_provenance_mut::<u8>(mem.base()));
        Some((mem, ptr))
    }

    fn verify_user_mem_byte(mem: &UserMemory, offset: usize, size: usize, expected: u8) -> bool {
        let mut chunk = [MaybeUninit::<u8>::uninit(); 256];
        let mut curr_offset = offset;
        let end = offset + size;
        while curr_offset < end {
            let to_read = cmp::min(chunk.len(), end - curr_offset);
            let Ok(read_bytes) = mem.vmo_read(&mut chunk[..to_read], curr_offset as u64) else {
                return false;
            };
            for &mut b in read_bytes {
                if b != expected {
                    return false;
                }
            }
            curr_offset += to_read;
        }
        true
    }

    struct TestChain(NonNull<BufferChain>);

    impl TestChain {
        fn alloc(size: usize) -> Result<Self, Status> {
            // SAFETY: Kernel unit test runs after `buffer_chain_page_cache_init` in initialized,
            // non-interrupt, blockable `ThreadState::Running` context with no locks or conflicting
            // current `Thread`/`SchedulerState` references held.
            unsafe { BufferChain::alloc(size) }.map(Self)
        }

        fn pin(&mut self) -> Pin<&mut BufferChain> {
            // SAFETY: `self.0` is valid and pinned in its first buffer.
            unsafe { Pin::new_unchecked(self.0.as_mut()) }
        }

        fn skip(&mut self, size: usize) {
            self.pin().skip(size);
        }

        fn append_user(&mut self, src: UserInPtr<u8>, size: usize) -> Result<(), Status> {
            self.pin().append_user(src, size)
        }

        fn append_kernel(&mut self, src: &[u8]) -> Result<(), Status> {
            self.pin().append_kernel(src)
        }

        fn free_unused_buffers(&mut self) {
            // SAFETY: Kernel unit test runs after `buffer_chain_page_cache_init` in initialized,
            // non-interrupt, blockable `ThreadState::Running` context with no locks or conflicting
            // current `Thread`/`SchedulerState` references held.
            unsafe { self.pin().free_unused_buffers() };
        }
    }

    impl Deref for TestChain {
        type Target = BufferChain;

        fn deref(&self) -> &Self::Target {
            // SAFETY: `self.0` is non-null and valid.
            unsafe { self.0.as_ref() }
        }
    }

    impl Drop for TestChain {
        fn drop(&mut self) {
            // SAFETY: `self.0` was returned by `BufferChain::alloc` and is uniquely owned by
            // `TestChain`; kernel unit tests execute after per-CPU/thread initialization in
            // blockable, non-interrupt `ThreadState::Running` context with no locks or conflicting
            // current `Thread`/`SchedulerState` references held.
            unsafe { BufferChain::free(self.0) };
        }
    }

    /// Tests basic allocation and deallocation of BufferChain.
    #[test]
    fn test_alloc_free_basic() {
        // An empty chain requires one buffer.
        // SAFETY: Kernel unit test satisfies `BufferChain::alloc`'s post-init, blockable,
        // non-interrupt context preconditions.
        let bc = unwrap_ok!(unsafe { BufferChain::alloc(0) });
        // SAFETY: `bc` was just returned by `BufferChain::alloc` and is valid and uniquely owned;
        // the shared borrow ends before `BufferChain::free(bc)` below.
        let bc_ref = unsafe { bc.as_ref() };
        expect_false!(bc_ref.is_empty());
        expect_eq!(bc_ref.buffer_count(), 1);
        // SAFETY: `bc` is uniquely owned from `BufferChain::alloc`; test thread satisfies
        // `PageCache::allocate`'s initialized, blockable, non-interrupt context preconditions.
        unsafe { BufferChain::free(bc) };

        // One Buffer is enough to hold one byte.
        // SAFETY: Same test thread-context preconditions as above.
        let bc = unwrap_ok!(unsafe { BufferChain::alloc(1) });
        // SAFETY: `bc` is valid and uniquely owned; borrow ends before `free`.
        let bc_ref = unsafe { bc.as_ref() };
        expect_false!(bc_ref.is_empty());
        expect_eq!(bc_ref.buffer_count(), 1);
        // SAFETY: `bc` is uniquely owned and test thread satisfies `BufferChain::free`'s context
        // preconditions.
        unsafe { BufferChain::free(bc) };

        // One Buffer is still enough.
        // SAFETY: Same test thread-context preconditions as above.
        let bc = unwrap_ok!(unsafe { BufferChain::alloc(CONTIGUOUS_SIZE) });
        // SAFETY: `bc` is valid and uniquely owned; borrow ends before `free`.
        let bc_ref = unsafe { bc.as_ref() };
        expect_false!(bc_ref.is_empty());
        expect_eq!(bc_ref.buffer_count(), 1);
        // SAFETY: `bc` is uniquely owned and test thread satisfies `BufferChain::free`'s context
        // preconditions.
        unsafe { BufferChain::free(bc) };

        // Two pages allocated, only one used for the buffer.
        // SAFETY: Same test thread-context preconditions as above.
        let bc = unwrap_ok!(unsafe { BufferChain::alloc(CONTIGUOUS_SIZE + 1) });
        // SAFETY: `bc` is valid and uniquely owned; borrow ends before `free`.
        let bc_ref = unsafe { bc.as_ref() };
        expect_false!(bc_ref.is_empty());
        expect_eq!(bc_ref.buffer_count(), 1);
        // SAFETY: `bc` is uniquely owned and test thread satisfies `BufferChain::free`'s context
        // preconditions.
        unsafe { BufferChain::free(bc) };

        // Maximum supported size succeeds with one active buffer; one byte past it fails.
        // SAFETY: Same test thread-context preconditions as above.
        let bc = unwrap_ok!(unsafe { BufferChain::alloc(BufferChain::MAX_SIZE) });
        // SAFETY: `bc` is valid and uniquely owned; borrow ends before `free`.
        let bc_ref = unsafe { bc.as_ref() };
        expect_false!(bc_ref.is_empty());
        expect_eq!(bc_ref.buffer_count(), 1);
        expect_eq!(bc_ref.unused_pages.iter().count(), BufferChain::MAX_BUFFERS - 1);
        // SAFETY: `bc` is uniquely owned and test thread satisfies `BufferChain::free`'s context
        // preconditions.
        unsafe { BufferChain::free(bc) };

        expect_err!(TestChain::alloc(BufferChain::MAX_SIZE + 1), Status::OUT_OF_RANGE);
    }

    /// Tests appending data from user memory and copying it back out.
    #[test]
    fn test_append_copy_out() {
        const OFFSET: usize = 24;
        const FIRST_COPY: usize = CONTIGUOUS_SIZE + 8;
        const SECOND_COPY: usize = RAW_DATA_SIZE + 16;
        const SIZE: usize = OFFSET + FIRST_COPY + SECOND_COPY;

        let (_mem_a, mem_a_in) = make_user_in_byte(FIRST_COPY, b'A').unwrap();
        let (_mem_b, mem_b_in) = make_user_in_byte(SECOND_COPY, b'B').unwrap();
        let (mem_out_holder, mem_out) = make_user_out(SIZE).unwrap();

        let mut bc = unwrap_ok!(TestChain::alloc(SIZE));
        expect_eq!(bc.buffer_count(), 1);

        bc.skip(OFFSET);

        // Fill the chain with 'A'.
        expect_ok!(bc.append_user(mem_a_in, FIRST_COPY));

        // Verify it.
        {
            let mut bufs = bc.buffers_data();
            let buf0 = bufs.next().unwrap();
            for &byte in &buf0[OFFSET..CONTIGUOUS_SIZE] {
                // SAFETY: Byte in this range was written by append_user.
                expect_eq!(unsafe { byte.assume_init() }, b'A');
            }
            let buf1 = bufs.next().unwrap();
            for &byte in &buf1[..(OFFSET + FIRST_COPY - CONTIGUOUS_SIZE)] {
                // SAFETY: Byte in this range was written by append_user.
                expect_eq!(unsafe { byte.assume_init() }, b'A');
            }
        }

        // Write a chunk of 'B' straddling all three buffers.
        expect_ok!(bc.append_user(mem_b_in, SECOND_COPY));

        // Verify it.
        {
            let mut bufs = bc.buffers_data();
            let buf0 = bufs.next().unwrap();
            for &byte in &buf0[OFFSET..CONTIGUOUS_SIZE] {
                // SAFETY: Byte in this range was written by append.
                expect_eq!(unsafe { byte.assume_init() }, b'A');
            }
            let buf1 = bufs.next().unwrap();
            for &byte in &buf1[..(OFFSET + FIRST_COPY - CONTIGUOUS_SIZE)] {
                // SAFETY: Byte in this range was written by append.
                expect_eq!(unsafe { byte.assume_init() }, b'A');
            }
            for &byte in &buf1[(OFFSET + FIRST_COPY - CONTIGUOUS_SIZE)..RAW_DATA_SIZE] {
                // SAFETY: Byte in this range was written by append_user.
                expect_eq!(unsafe { byte.assume_init() }, b'B');
            }
            let buf2 = bufs.next().unwrap();
            for &byte in
                &buf2[..(OFFSET + FIRST_COPY + SECOND_COPY - CONTIGUOUS_SIZE - RAW_DATA_SIZE)]
            {
                // SAFETY: Byte in this range was written by append_user.
                expect_eq!(unsafe { byte.assume_init() }, b'B');
            }
            expect_true!(bufs.next().is_none());
        }

        // Copy it all out.
        expect_ok!(bc.copy_out(mem_out, 0, SIZE));

        // Verify it.
        expect_true!(verify_user_mem_byte(&mem_out_holder, OFFSET, FIRST_COPY, b'A'));
        expect_true!(verify_user_mem_byte(&mem_out_holder, OFFSET + FIRST_COPY, SECOND_COPY, b'B'));
    }

    /// Tests appending data from kernel memory and copying it back out.
    #[test]
    fn test_append_kernel() {
        const SIZE: usize = 8192;
        static KERNEL_DATA: [u8; SIZE] = [0x5A; SIZE];

        let mut bc = unwrap_ok!(TestChain::alloc(SIZE));
        expect_ok!(bc.append_kernel(&KERNEL_DATA));
        expect_eq!(bc.buffer_count(), 3);

        let (mem_out_holder, mem_out) = make_user_out(SIZE).unwrap();
        expect_ok!(bc.copy_out(mem_out, 0, SIZE));

        expect_true!(verify_user_mem_byte(&mem_out_holder, 0, SIZE, 0x5A));
    }

    /// Tests freeing unused pages from the chain.
    #[test]
    fn test_free_unused_pages() {
        const SIZE: usize = 8 * page::SIZE;
        const WRITE_SIZE: usize = CONTIGUOUS_SIZE + 1;

        let (_mem, mem_in) = make_user_in_byte(WRITE_SIZE, 0).unwrap();

        let mut bc = unwrap_ok!(TestChain::alloc(SIZE));
        expect_eq!(bc.buffer_count(), 1);

        expect_ok!(bc.append_user(mem_in, WRITE_SIZE));

        expect_eq!(bc.buffer_count(), 2);
        bc.free_unused_buffers();
        expect_eq!(bc.buffer_count(), 2);
    }

    /// Tests that appending more than allocated returns OUT_OF_RANGE.
    #[test]
    fn test_append_more_than_allocated() {
        const ALLOC_SIZE: usize = 2 * page::SIZE;
        const WRITE_SIZE: usize = 2 * ALLOC_SIZE;

        let (_mem, mem_in) = make_user_in_byte(WRITE_SIZE, 0).unwrap();

        let mut bc = unwrap_ok!(TestChain::alloc(ALLOC_SIZE));
        expect_eq!(bc.buffer_count(), 1);

        let res = bc.append_user(mem_in, WRITE_SIZE);
        expect_true!(matches!(res, Err(Status::OUT_OF_RANGE)));
    }

    /// Tests that append after a failed append also fails.
    #[test]
    fn test_append_after_fail_fails() {
        const ALLOC_SIZE: usize = 2 * page::SIZE;
        const WRITE_SIZE: usize = page::SIZE;

        let (_mem, mem_in) = make_user_in_byte(WRITE_SIZE, 0).unwrap();

        let mut bc = unwrap_ok!(TestChain::alloc(ALLOC_SIZE));
        expect_eq!(bc.buffer_count(), 1);

        let bad_in = UserInPtr::new(ptr::null());
        let res = bc.append_user(bad_in, WRITE_SIZE);
        expect_true!(matches!(res, Err(Status::INVALID_ARGS)));

        let res2 = bc.append_user(mem_in, WRITE_SIZE);
        expect_true!(matches!(res2, Err(Status::OUT_OF_RANGE)));
    }
}
