// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! The pool of SMMUv3 context descriptors.
//!
//! A [`ContextTable`] is owned by its [`SmmuV3`](super::smmu::SmmuV3), which allocates it at
//! initialization and keeps it for its whole life. Which slots are in use is tracked by the
//! `SmmuV3` in a bitmap (`available_ctxs`), the way SMMUv2 tracks context banks; the holder of a
//! slot is a [`ContextDescriptor`](super::context_descriptor::ContextDescriptor).
//!
//! This is a driver data structure, not an architectural context descriptor table: every
//! translating stream table entry points directly at one slot (`STE.S1CDMax == 0`), and the
//! hardware is never told the slots are adjacent.

use core::ptr::NonNull;

use zx_status::Status;

use super::structures::{
    CFG_STRUCT_BYTES, CFG_STRUCTS_PER_PAGE, CfgStruct, cfg_struct_in_page, zero_and_clean_page,
};
use crate::arm_smmu::common::env::{SmmuEnv, SmmuPage};
use crate::arm_smmu::common::utils::Bitmask128;
use crate::arm_smmu::common::vmsav8_64::assert_table_page_addressable;

/// Number of context descriptor slots per SMMU. This bounds the number of translating BTIs.
pub const MAX_CONTEXTS: u32 = Bitmask128::NUM_BITS;

const CONTEXT_PAGES: usize = (MAX_CONTEXTS as usize) / CFG_STRUCTS_PER_PAGE;

const _: () = assert!((MAX_CONTEXTS as usize).is_multiple_of(CFG_STRUCTS_PER_PAGE));

/// The context descriptor pool of one SMMU.
pub struct ContextTable {
    pages: [Option<SmmuPage>; CONTEXT_PAGES],
}

// SAFETY: The only `!Send` field is `pages: [Option<SmmuPage>; CONTEXT_PAGES]` (wrapping
// `NonNull<VmPage>`). `ContextTable` owns those PMM pages exclusively, only reads their immutable
// physical addresses, and frees them in `Drop`, with no thread-affine state.
unsafe impl Send for ContextTable {}

impl Default for ContextTable {
    fn default() -> Self {
        Self::new()
    }
}

impl ContextTable {
    /// Constructs a pool with no memory. [`ContextTable::init`] makes it usable.
    pub const fn new() -> Self {
        Self { pages: [None; CONTEXT_PAGES] }
    }

    /// Allocates and zeroes the pool. A zeroed context descriptor is invalid (`V == 0`).
    pub fn init(&mut self) -> Result<(), Status> {
        assert!(!self.is_initialized());
        for i in 0..CONTEXT_PAGES {
            let page = match SmmuEnv::alloc_page(0) {
                Ok(page) => page,
                Err(status) => {
                    self.release();
                    return Err(status);
                }
            };
            assert_table_page_addressable(page.paddr());
            let vaddr = SmmuEnv::paddr_to_physmap(page.paddr());
            // SAFETY: The page was just allocated and nothing else references it.
            unsafe {
                zero_and_clean_page(vaddr);
            }
            self.pages[i] = Some(page);
        }
        Ok(())
    }

    /// Returns `true` once [`ContextTable::init`] has succeeded.
    #[inline]
    pub fn is_initialized(&self) -> bool {
        self.pages[CONTEXT_PAGES - 1].is_some()
    }

    /// Returns a pointer to, and the physical address of, context descriptor slot `ctx_ndx`.
    ///
    /// The pointer stays valid until this pool is dropped.
    pub fn slot(&self, ctx_ndx: u32) -> Option<(NonNull<CfgStruct>, u64)> {
        if ctx_ndx >= MAX_CONTEXTS {
            return None;
        }
        let page = self.pages[(ctx_ndx as usize) / CFG_STRUCTS_PER_PAGE]?;
        let index = (ctx_ndx as usize) % CFG_STRUCTS_PER_PAGE;
        // SAFETY: The page stays allocated until `self` is dropped.
        let cd = unsafe { cfg_struct_in_page(SmmuEnv::paddr_to_physmap(page.paddr()), index) };
        Some((NonNull::from(cd), page.paddr() + (index * CFG_STRUCT_BYTES) as u64))
    }

    fn release(&mut self) {
        for slot in self.pages.iter_mut() {
            if let Some(page) = slot.take() {
                let vaddr = SmmuEnv::paddr_to_physmap(page.paddr());
                // SAFETY: The page is ours. The owner disabled the SMMU and dropped every
                // `ContextDescriptor` first, so nothing else reads it. Pages go back to the PMM
                // zeroed.
                unsafe {
                    zero_and_clean_page(vaddr);
                    SmmuEnv::free_page(page);
                }
            }
        }
    }
}

impl Drop for ContextTable {
    fn drop(&mut self) {
        self.release();
    }
}
