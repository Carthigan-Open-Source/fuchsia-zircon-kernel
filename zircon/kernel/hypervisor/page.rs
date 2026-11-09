// Copyright 2018 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Pages of physical memory used by the hypervisor.

use core::mem::{align_of, offset_of, size_of};
use core::ptr;
use zr::static_assert;
use zx_status::Status;

use crate::kernel::types::PAddr;
use crate::vm::page::VmPagePtr;
use crate::vm::page_state::VmPageState;
use crate::vm::{physmap, pmm};

/// A wired page of physical memory, which is freed when dropped.
///
/// This mirrors the layout of the C++ `hypervisor::Page` in `<hypervisor/page.h>`, so that
/// layout-compatible Rust and C++ objects can embed it.
#[repr(C)]
pub struct Page {
    /// The allocated page, or `None` if no page has been allocated.
    ///
    /// # Safety invariant
    ///
    /// If `Some`, the page was allocated from the PMM without allowing loaned pages, is in the
    /// WIRED state, and is exclusively owned by this `Page`.
    page: Option<VmPagePtr>,
    /// The physical address of `page`, or 0 if no page has been allocated.
    ///
    /// # Safety invariant
    ///
    /// `pa` is `PAddr(0)` if and only if `page` is `None`. When `page` is `Some(p)`, `pa` is
    /// `p`'s non-zero, `page::SIZE`-aligned physical address mapped in the kernel physmap.
    pa: PAddr,
}

static_assert!(offset_of!(Page, page) == 0);
static_assert!(offset_of!(Page, pa) == 8);
static_assert!(size_of::<Page>() == 16);
static_assert!(align_of::<Page>() == 8);
// `None` is represented as a null pointer, matching a null C++ `vm_page*`.
static_assert!(size_of::<Option<VmPagePtr>>() == size_of::<usize>());

// SAFETY: `Page` uniquely owns its page, so it may be dropped (freeing the page) on any thread.
unsafe impl Send for Page {}
// SAFETY: Shared references only read `page` and `pa`, which are never mutated through `&Page`.
// Accesses to the page's memory are made through raw pointers, which callers must synchronize.
unsafe impl Sync for Page {}

impl Page {
    /// Creates a `Page` with no page allocated.
    #[inline]
    pub const fn new() -> Self {
        Self { page: None, pa: PAddr(0) }
    }

    /// Allocates a wired page, and fills it with `fill`.
    pub fn alloc(&mut self, fill: u8) -> Result<(), Status> {
        // Allocating again would leak the previously allocated page.
        debug_assert!(!self.is_allocated());
        let (page, pa) = pmm::alloc_page(0)?;
        self.page = Some(page);
        self.pa = pa;

        // SAFETY: `page` was just allocated, so `self` has exclusive ownership of it.
        unsafe { page.set_state(VmPageState::WIRED) };
        // SAFETY: `virtual_address` is the physmap mapping of the page that was just allocated,
        // which is `page::SIZE` bytes long and not referenced by anything else.
        unsafe { ptr::write_bytes(self.virtual_address::<u8>(), fill, page::SIZE) };
        Ok(())
    }

    /// Returns the address of the page in the physmap.
    ///
    /// # Safety-usable invariant
    ///
    /// When `self.is_allocated()` is `true`, returns the `page::SIZE`-aligned kernel physmap
    /// address of the `page::SIZE` writable bytes owned by `self`. Must not be dereferenced when
    /// `self.is_allocated()` is `false` (checked only by `debug_assert!`).
    #[inline]
    pub fn virtual_address<T>(&self) -> *mut T {
        debug_assert!(self.pa.0 != 0);
        physmap::paddr_to_physmap_mut(self.pa)
    }

    /// Returns the physical address of the page.
    ///
    /// # Safety-usable invariant
    ///
    /// When `self.is_allocated()` is `true`, returns the non-zero, `page::SIZE`-aligned physical
    /// address of the wired page owned by `self`.
    #[inline]
    pub fn physical_address(&self) -> PAddr {
        debug_assert!(self.pa.0 != 0);
        self.pa
    }

    /// Returns whether a page has been allocated.
    ///
    /// # Safety-usable invariant
    ///
    /// Returns `true` if and only if `self` owns an allocated wired page mapped in the physmap.
    #[inline]
    pub fn is_allocated(&self) -> bool {
        self.pa.0 != 0
    }
}

impl Default for Page {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        if let Some(page) = self.page {
            // SAFETY: `page` was allocated from the PMM by `alloc` without allowing loaned pages,
            // `self` exclusively owns it, and as a wired page it is not in any page queue.
            unsafe { pmm::free_page(page) };
        }
    }
}

/// Unit tests for `Page`.
#[cfg(ktest)]
#[unittest::suite(name = "hypervisor_page")]
mod tests {
    use super::Page;
    use unittest::{assert_ok, expect_false, expect_ne, expect_true};

    /// Verifies that a `Page` is only allocated after `alloc`, which fills it.
    #[test]
    fn alloc_fills_page() {
        const FILL: u8 = 0xa5;

        let mut page = Page::new();
        expect_false!(page.is_allocated());

        assert_ok!(page.alloc(FILL));
        expect_true!(page.is_allocated());
        expect_ne!(0, page.physical_address().0);
        // SAFETY: `virtual_address` maps the `page::SIZE` bytes of the page `page` owns, which
        // nothing else accesses while the slice is alive.
        let bytes =
            unsafe { core::slice::from_raw_parts(page.virtual_address::<u8>(), page::SIZE) };
        expect_true!(bytes.iter().all(|&b| b == FILL));
    }
}
