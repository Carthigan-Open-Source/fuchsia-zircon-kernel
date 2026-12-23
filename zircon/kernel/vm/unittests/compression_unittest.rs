// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

/// Unit tests for `VmCompression`, `VmCompressor`, `VmSlotPageStorage` and `VmLz4Compressor`.
#[cfg(ktest)]
#[unittest::suite]
mod compression_rs {
    use crate::vm::compression::{
        CompressionEffort, MemoryUsage, StrategyCompressResult, VmCompressedStorage, VmCompression,
        VmCompressionStrategy,
    };
    use crate::vm::compressor::{
        CompressFailReason, CompressResult, CompressedRef, PageAndMetadata,
    };
    use crate::vm::lz4_compressor::VmLz4Compressor;
    use crate::vm::page::VmPagePtr;
    use crate::vm::physmap::paddr_to_physmap;
    use crate::vm::pmm;
    use crate::vm::scanner::AutoVmScannerDisable;
    use crate::vm::slot_page_storage::{NUM_SLOTS, SLOT_SIZE, VmSlotPageStorage};
    use crate::vm::vm_cow_pages::VmCowReclaimFailure;
    use crate::vm::vm_object::VmObjectInterface;
    use crate::vm::vm_object_paged::VmObjectPaged;
    use core::mem::{DropGuard, MaybeUninit};
    use kalloc::Box;
    use kalloc::prelude::*;
    use page::SIZE as PAGE_SIZE_USIZE;
    use pin_init::stack_pin_init;
    use unittest::{
        assert_ok, assert_true, expect_eq, expect_false, expect_lt, expect_true, unwrap_ok,
        unwrap_some,
    };

    /// # Safety
    ///
    /// `page` must be a valid, exclusively owned page, and `len` must be `<= PAGE_SIZE_USIZE`.
    unsafe fn write_zeros(page: VmPagePtr, len: usize) {
        debug_assert!(len <= PAGE_SIZE_USIZE);
        // SAFETY: By caller precondition, `page` is a valid, exclusively owned page.
        let paddr = unsafe { page.paddr() };
        let addr = paddr_to_physmap(paddr);
        let data = core::ptr::with_exposed_provenance_mut::<u8>(addr.0);
        // SAFETY: Physical pages mapped in the kernel physmap consist of `page::SIZE` initialized
        // `u8` bytes valid for reads and exclusive writes by the page owner, and
        // `len <= PAGE_SIZE_USIZE`.
        let slice = unsafe { core::slice::from_raw_parts_mut(data, len) };
        for byte in slice.iter_mut() {
            *byte = 0;
        }
    }

    /// # Safety
    ///
    /// `page` must be a valid, exclusively owned page, and `len` must be `<= PAGE_SIZE_USIZE`.
    unsafe fn write_pattern(page: VmPagePtr, len: usize, offset: u64) {
        debug_assert!(len <= PAGE_SIZE_USIZE);
        // SAFETY: By caller precondition, `page` is a valid, exclusively owned page.
        let paddr = unsafe { page.paddr() };
        let addr = paddr_to_physmap(paddr);
        let data = core::ptr::with_exposed_provenance_mut::<u8>(addr.0);
        // SAFETY: Physical pages mapped in the kernel physmap consist of `page::SIZE` initialized
        // `u8` bytes valid for reads and exclusive writes by the page owner, and
        // `len <= PAGE_SIZE_USIZE`.
        let slice = unsafe { core::slice::from_raw_parts_mut(data, len) };
        for (i, byte) in slice.iter_mut().enumerate() {
            *byte = ((i as u64 + offset) % 256) as u8;
        }
    }

    fn validate_pattern(data: &[u8], offset: u64) -> bool {
        for (i, &byte) in data.iter().enumerate() {
            if byte != ((i as u64 + offset) % 256) as u8 {
                return false;
            }
        }
        true
    }

    /// # Safety
    ///
    /// `reference` must be a valid, live reference returned by `storage.store`.
    unsafe fn validate_pattern_ref(
        storage: &VmSlotPageStorage,
        reference: CompressedRef,
        expected_len: usize,
        offset: u64,
    ) -> bool {
        // SAFETY: By caller precondition, `reference` is a valid, live reference of `storage`.
        let (data, _metadata) = unsafe { storage.compressed_data(reference) };
        if data.len() != expected_len {
            return false;
        }
        validate_pattern(data, offset)
    }

    /// # Safety
    ///
    /// `page` must be a valid, exclusively owned page in the `Alloc` state that is not in any list,
    /// with at least `len` (`0 < len <= PAGE_SIZE_USIZE`) initialized bytes.
    unsafe fn store(storage: &VmSlotPageStorage, page: VmPagePtr, len: usize) -> CompressedRef {
        // SAFETY: Discharged by caller's `# Safety` precondition.
        let (maybe_ref, return_page) = unsafe { storage.store(page, len) };
        if let Some(return_page) = return_page {
            // SAFETY: `return_page` is now exclusively owned by us.
            unsafe { pmm::free_page(return_page) };
        }
        maybe_ref.expect("store must succeed")
    }

    fn store_pattern(storage: &VmSlotPageStorage, len: usize, offset: u64) -> CompressedRef {
        let (page, _) = pmm::alloc_page(0).expect("page allocation must succeed");

        // SAFETY: `page` was just allocated from the PMM and is exclusively owned.
        unsafe { write_pattern(page, len, offset) };

        // SAFETY: `page` is exclusively owned, in the `Alloc` state, not in any list, and has `len`
        // initialized bytes.
        unsafe { store(storage, page, len) }
    }

    /// Test that slot page storage rounds item sizes to slots and tracks the remainder correctly.
    #[test]
    fn slot_page_storage_size_rounding() {
        let storage = VmSlotPageStorage::create();
        assert_true!(storage.is_some());
        let storage = storage.unwrap();

        const NUM_ITEMS: usize = 5;
        const ITEMS: [usize; NUM_ITEMS] = [64, 128, 63, 1, 65];

        // Store items that are a perfect multiple of the slot size, as well as +/- 1 byte, to
        // ensure that the correct number of slots is used and the remainder is calculated
        // correctly.
        let refs: [CompressedRef; NUM_ITEMS] = [
            store_pattern(&storage, ITEMS[0], 0),
            store_pattern(&storage, ITEMS[1], 1),
            store_pattern(&storage, ITEMS[2], 2),
            store_pattern(&storage, ITEMS[3], 3),
            store_pattern(&storage, ITEMS[4], 4),
        ];

        // So far should have used 7 slots to store our 5 items. Using the remaining 57 slots
        // should not cause us to need a second storage page.
        let padding = store_pattern(&storage, 57 * 64, 5);
        expect_eq!(storage.get_internal_memory_usage().data_bytes, PAGE_SIZE_USIZE);

        for (i, (&r, &len)) in refs.iter().zip(ITEMS.iter()).enumerate() {
            // SAFETY: `r` is a live reference returned by `storage.store`.
            expect_true!(unsafe { validate_pattern_ref(&storage, r, len, i as u64) });
        }

        for r in refs {
            // SAFETY: `r` is a live reference returned by `storage.store` that is not used again.
            unsafe { storage.free(r) };
        }
        // SAFETY: `padding` is a live reference returned by `storage.store` that is not used
        // again.
        unsafe { storage.free(padding) };
    }

    /// Test that slot page storage handles items that need every slot of a page.
    #[test]
    fn slot_page_storage_full_page_items() {
        let storage = VmSlotPageStorage::create();
        assert_true!(storage.is_some());
        let storage = storage.unwrap();

        const NUM_ITEMS: usize = 2;
        // The smallest item that needs every slot, and the largest item that may be stored.
        const ITEMS: [usize; NUM_ITEMS] = [(NUM_SLOTS - 1) * SLOT_SIZE + 1, PAGE_SIZE_USIZE];

        let refs: [CompressedRef; NUM_ITEMS] =
            [store_pattern(&storage, ITEMS[0], 0), store_pattern(&storage, ITEMS[1], 1)];

        // Each item fills an entire page, so they cannot share a storage page.
        expect_eq!(storage.get_internal_memory_usage().data_bytes, NUM_ITEMS * PAGE_SIZE_USIZE);
        expect_eq!(
            storage.get_memory_usage().compressed_storage_used_bytes,
            (ITEMS[0] + ITEMS[1]) as u64
        );

        for (i, (&r, &len)) in refs.iter().zip(ITEMS.iter()).enumerate() {
            // SAFETY: `r` is a live reference returned by `storage.store`.
            expect_true!(unsafe { validate_pattern_ref(&storage, r, len, i as u64) });
        }

        for r in refs {
            // SAFETY: `r` is a live reference returned by `storage.store` that is not used again.
            unsafe { storage.free(r) };
        }

        // Freeing the items should have returned both storage pages to the PMM.
        expect_eq!(storage.get_internal_memory_usage().data_bytes, 0);
        expect_eq!(storage.get_memory_usage().uncompressed_content_bytes, 0);
        expect_eq!(storage.get_memory_usage().compressed_storage_used_bytes, 0);
    }

    /// Test that the high-level compression-deconmpression flow preserves page data and metadata.
    #[test]
    fn compression_smoke_test() {
        const COMPRESSION_THRESHHOLD: usize = PAGE_SIZE_USIZE * 70 / 100;
        let lz4 = VmLz4Compressor::create();
        assert_true!(lz4.is_some());
        let lz4 = lz4.unwrap();
        let storage = VmSlotPageStorage::create();
        assert_true!(storage.is_some());
        let storage = storage.unwrap();
        let compression = unwrap_ok!(VmCompression::new(storage, lz4, COMPRESSION_THRESHHOLD));

        const METADATA_START: u32 = 0xdeadbeef;
        const METADATA_UPDATE: u32 = 0xc0ffee;

        // Compress a page full of content and get its ref.
        let compressed_ref: CompressedRef;
        {
            let (page, _) = unwrap_ok!(pmm::alloc_page(0));
            // SAFETY: `page` was just allocated from the PMM and is exclusively owned.
            unsafe { write_pattern(page, PAGE_SIZE_USIZE, 0) };

            stack_pin_init!(let compressor_guard = compression.acquire_compressor());
            let compressor = compressor_guard.get();

            assert_ok!(compressor.arm());
            // SAFETY: We own `compressor` in the `Ready` state, `page` is valid and unmodified
            // until `finalize`, and this single-threaded test acts as the VMO lock holder.
            let temp_ref = unsafe {
                compressor.start(PageAndMetadata { page: Some(page), metadata: METADATA_START })
            };
            // SAFETY: `temp_ref` is valid and owned by this test.
            expect_eq!(METADATA_START, unsafe { compression.get_metadata(temp_ref) });

            // SAFETY: `compressor` is in the `Started` state, `page` remains valid, and no locks
            // are held.
            unsafe { compressor.compress() };

            // Modifying metadata while before acquiring the compression result is legal - the
            // final result should reflect the modifications.
            // SAFETY: `temp_ref` is valid and owned by this test.
            unsafe { compression.set_metadata(temp_ref, METADATA_UPDATE) };
            // SAFETY: `temp_ref` is valid and owned by this test.
            expect_eq!(METADATA_UPDATE, unsafe { compression.get_metadata(temp_ref) });

            // SAFETY: `compressor` is in the `Compressed` state and we hold logical ownership of
            // `temp_ref`.
            let compress_result = unsafe { compressor.take_compression_result() };
            assert_true!(matches!(compress_result, CompressResult::CompressedRef(_)));
            let CompressResult::CompressedRef(r) = compress_result else {
                unreachable!();
            };
            compressed_ref = r;
            // SAFETY: `temp_ref` and `compressed_ref` are valid and owned by this test.
            expect_eq!(METADATA_UPDATE, unsafe { compression.get_metadata(temp_ref) });
            // SAFETY: `compressed_ref` is valid and owned by this test.
            expect_eq!(METADATA_UPDATE, unsafe { compression.get_metadata(compressed_ref) });

            // SAFETY: We hold logical ownership of `temp_ref` and return it before `finalize`.
            unsafe {
                compressor.return_temp_reference(temp_ref);
                compressor.finalize();
                pmm::free_page(page);
            }
        }

        // Decompress the previous page and check that the data and metadata were preserved.
        {
            let (page, paddr) = unwrap_ok!(pmm::alloc_page(0));

            let mut page_metadata: u32 = 0;
            let page_addr = paddr_to_physmap(paddr);
            let page_data = core::ptr::with_exposed_provenance_mut::<u8>(page_addr.0);
            // SAFETY: `compressed_ref` is a valid reference produced by `compression`,
            // `page_data` points to `PAGE_SIZE_USIZE` writable bytes of `page`, and no locks are
            // held.
            unsafe {
                compression.decompress(compressed_ref, page_data, &mut page_metadata);
            }
            // SAFETY: `decompress` initialized all `PAGE_SIZE_USIZE` bytes at `page_data`.
            let page_slice = unsafe { core::slice::from_raw_parts(page_data, PAGE_SIZE_USIZE) };
            expect_true!(validate_pattern(page_slice, 0));
            expect_eq!(METADATA_UPDATE, page_metadata);

            // SAFETY: `page` was allocated from the PMM and is no longer used.
            unsafe { pmm::free_page(page) };
        }
    }

    /// Test that compression can detect zero pages as input and flag them appropriately.
    #[test]
    fn compression_zero_test() {
        const COMPRESSION_THRESHHOLD: usize = PAGE_SIZE_USIZE * 70 / 100;
        let lz4 = VmLz4Compressor::create();
        assert_true!(lz4.is_some());
        let lz4 = lz4.unwrap();
        let storage = VmSlotPageStorage::create();
        assert_true!(storage.is_some());
        let storage = storage.unwrap();
        let compression = unwrap_ok!(VmCompression::new(storage, lz4, COMPRESSION_THRESHHOLD));

        // Compress a page full of zeros and ensure the compression system detects this.
        {
            let (page, _) = unwrap_ok!(pmm::alloc_page(0));
            // SAFETY: `page` was just allocated from the PMM and is exclusively owned.
            unsafe { write_zeros(page, PAGE_SIZE_USIZE) };

            stack_pin_init!(let compressor_guard = compression.acquire_compressor());
            let compressor = compressor_guard.get();

            assert_ok!(compressor.arm());
            // SAFETY: We own `compressor` in the `Ready` state and `page` is valid until
            // `finalize`.
            let temp_ref =
                unsafe { compressor.start(PageAndMetadata { page: Some(page), metadata: 0 }) };

            // SAFETY: `compressor` is in the `Started` state, `page` remains valid, and no locks
            // are held.
            unsafe { compressor.compress() };
            // SAFETY: `compressor` is in the `Compressed` state.
            let compress_result = unsafe { compressor.take_compression_result() };
            expect_true!(matches!(compress_result, CompressResult::Zero));

            // SAFETY: `temp_ref` is returned before `finalize`, and `page` is freed afterwards.
            unsafe {
                compressor.return_temp_reference(temp_ref);
                compressor.finalize();
                pmm::free_page(page);
            }
        }
    }

    /// Test that compression correctly handles failure to compress a page.
    #[test]
    fn compression_fail_test() {
        const COMPRESSION_THRESHHOLD: usize = 0; // Guarantee failure to compress.
        let lz4 = VmLz4Compressor::create();
        assert_true!(lz4.is_some());
        let lz4 = lz4.unwrap();
        let storage = VmSlotPageStorage::create();
        assert_true!(storage.is_some());
        let storage = storage.unwrap();
        let compression = unwrap_ok!(VmCompression::new(storage, lz4, COMPRESSION_THRESHHOLD));

        const METADATA_START: u32 = 0xdeadbeef;
        const METADATA_UPDATE: u32 = 0xc0ffee;

        // Compress a page full of content, which fails, and ensure the compression system handles
        // this.
        {
            let (page, _) = unwrap_ok!(pmm::alloc_page(0));
            // SAFETY: `page` was just allocated from the PMM and is exclusively owned.
            unsafe { write_pattern(page, PAGE_SIZE_USIZE, 0) };

            stack_pin_init!(let compressor_guard = compression.acquire_compressor());
            let compressor = compressor_guard.get();

            assert_ok!(compressor.arm());
            // SAFETY: We own `compressor` in the `Ready` state and `page` is valid until
            // `finalize`.
            let temp_ref = unsafe {
                compressor.start(PageAndMetadata { page: Some(page), metadata: METADATA_START })
            };
            // SAFETY: `temp_ref` is valid and owned by this test.
            expect_eq!(METADATA_START, unsafe { compression.get_metadata(temp_ref) });

            // SAFETY: `compressor` is in the `Started` state, `page` remains valid, and no locks
            // are held.
            unsafe { compressor.compress() };

            // Modifying metadata while before acquiring the compression result is legal - the
            // final result should reflect the modifications.
            // SAFETY: `temp_ref` is valid and owned by this test.
            unsafe { compression.set_metadata(temp_ref, METADATA_UPDATE) };
            // SAFETY: `temp_ref` is valid and owned by this test.
            expect_eq!(METADATA_UPDATE, unsafe { compression.get_metadata(temp_ref) });

            // SAFETY: `compressor` is in the `Compressed` state.
            let compress_result = unsafe { compressor.take_compression_result() };
            assert_true!(matches!(compress_result, CompressResult::Fail(_)));
            let CompressResult::Fail(fail) = compress_result else {
                unreachable!();
            };
            expect_true!(fail.src_page.page == Some(page));
            expect_eq!(METADATA_UPDATE, fail.src_page.metadata);
            expect_eq!(CompressFailReason::Incompressible, fail.reason);

            // SAFETY: `temp_ref` is returned before `finalize`, and `page` is freed afterwards.
            unsafe {
                compressor.return_temp_reference(temp_ref);
                compressor.finalize();
                pmm::free_page(page);
            }
        }
    }

    /// Storage implementation whose `store` always fails, simulating storage allocation failure.
    struct FailingStorage;

    // SAFETY:
    // 1. `store` returns `(None, Some(page))` without modifying `page`, so the returned page is
    //    still a valid, uniquely owned PMM page in the `Alloc` state that is not in any list, and
    //    by the kernel physmap invariant its physmap mapping is valid for reads and exclusive
    //    writes of `page::SIZE` initialized bytes.
    // 2-3. Vacuously satisfied: `store` never returns `Some(reference)`, so the remaining methods
    //    are unreachable under their `# Safety` contracts.
    unsafe impl VmCompressedStorage for FailingStorage {
        unsafe fn store(
            &self,
            page: VmPagePtr,
            _len: usize,
        ) -> (Option<CompressedRef>, Option<VmPagePtr>) {
            (None, Some(page))
        }

        unsafe fn free(&self, _reference: CompressedRef) {
            unreachable!("FailingStorage never returns a CompressedRef");
        }

        unsafe fn compressed_data(&self, _reference: CompressedRef) -> (&[u8], u32) {
            unreachable!("FailingStorage never returns a CompressedRef");
        }

        unsafe fn get_metadata(&self, _reference: CompressedRef) -> u32 {
            unreachable!("FailingStorage never returns a CompressedRef");
        }

        unsafe fn set_metadata(&self, _reference: CompressedRef, _metadata: u32) {
            unreachable!("FailingStorage never returns a CompressedRef");
        }

        fn dump(&self) {}

        fn get_memory_usage(&self) -> MemoryUsage {
            MemoryUsage::default()
        }
    }

    /// Test that storage allocation failure reports `AllocationFailed` and preserves metadata.
    #[test]
    fn compression_storage_fail_test() {
        // Note: the buffer-page `pmm::alloc_page(0)` failure branch in `VmCompression::compress`
        // is not exercised directly at runtime because `alloc_flags == 0` bypasses
        // delayed-allocation injection and only fails when the global PMM `free_list` is
        // exhausted.
        const COMPRESSION_THRESHOLD: usize = PAGE_SIZE_USIZE * 70 / 100;
        const METADATA_START: u32 = 0x12345678;
        const METADATA_UPDATE: u32 = 0x87654321;

        let lz4 = unwrap_some!(VmLz4Compressor::create());
        let storage = core::pin::Pin::new(unwrap_ok!(Box::try_new(FailingStorage)));
        let compression = unwrap_ok!(VmCompression::new(storage, lz4, COMPRESSION_THRESHOLD));

        let (page, _) = unwrap_ok!(pmm::alloc_page(0));
        let page_guard = DropGuard::new(page, |p| {
            // SAFETY: `p` is a non-loaned page from `pmm::alloc_page(0)` that is exclusively owned
            // by this test, not in any page queue, and not previously freed; `finalize_guard` and
            // `compressor_guard` are declared later so `compressor` is finalized before drop.
            unsafe { pmm::free_page(p) };
        });
        // SAFETY: `*page_guard` was just allocated from the PMM and is exclusively owned.
        unsafe { write_pattern(*page_guard, PAGE_SIZE_USIZE, 0) };

        stack_pin_init!(let compressor_guard = compression.acquire_compressor());
        let compressor = compressor_guard.get();
        assert_ok!(compressor.arm());

        // SAFETY: We exclusively own `compressor` in `Ready`, `*page_guard` stays live and
        // unmodified until `finalize`, and this test owns the logical VMO lock for `temp_ref`.
        let temp_ref = unsafe {
            compressor.start(PageAndMetadata { page: Some(*page_guard), metadata: METADATA_START })
        };

        // SAFETY: `compressor` is in `Started`, `*page_guard` stays live and unmodified, and no
        // locks or active `ChainLockTransaction` are held in this blockable ktest context.
        unsafe { compressor.compress() };
        let finalize_guard = DropGuard::new(temp_ref, |r| {
            // SAFETY: `r` is the active `temp_ref` from `start`, and this test holds the logical
            // VMO lock for the duration of the call.
            unsafe { compressor.return_temp_reference(r) };
            // SAFETY: We exclusively own `compressor` in `Compressed` (established by `compress()`
            // above), and `return_temp_reference` just ended all use of the temporary reference.
            unsafe { compressor.finalize() };
        });
        // SAFETY: `*finalize_guard` is the active `temp_ref` and this test owns its logical VMO
        // lock.
        unsafe { compression.set_metadata(*finalize_guard, METADATA_UPDATE) };

        // SAFETY: We own `compressor` in `Compressed` and hold the logical VMO lock for
        // `temp_ref`.
        let result = unsafe { compressor.take_compression_result() };
        assert_true!(matches!(result, CompressResult::Fail(_)));
        let CompressResult::Fail(fail) = result else { unreachable!() };
        expect_true!(fail.src_page.page == Some(*page_guard));
        expect_eq!(METADATA_UPDATE, fail.src_page.metadata);
        expect_eq!(CompressFailReason::AllocationFailed, fail.reason);

        let stats = compression.get_stats();
        expect_eq!(1u64, stats.total_page_compression_attempts);
        expect_eq!(1u64, stats.failed_page_compression_attempts);
    }

    /// Test that reclaim only moves pages to `FAILED_RECLAIM` when incompressible.
    #[test]
    fn reclaim_page_compress_fail_reason_test() {
        let _scanner_disable = AutoVmScannerDisable::new();
        let pq = pmm::page_queues();

        let vmo = unwrap_ok!(VmObjectPaged::create(pmm::ALLOC_FLAG_ANY, 0, PAGE_SIZE_USIZE as u64));
        assert_ok!(vmo.commit_range(0, PAGE_SIZE_USIZE as u64));
        let (page, _) = unwrap_ok!(vmo.get_page_blocking(0, 0));
        // Write a compressible non-zero pattern so strategy compression succeeds.
        // SAFETY: `page` is owned by `vmo` and no other actor accesses this private unmapped VMO.
        unsafe { write_pattern(page, PAGE_SIZE_USIZE, 0) };
        let cow = unwrap_some!(vmo.debug_get_cow_pages());

        // Storage allocation failure must not quarantine the page in `FAILED_RECLAIM`.
        let lz4 = unwrap_some!(VmLz4Compressor::create());
        let storage = core::pin::Pin::new(unwrap_ok!(Box::try_new(FailingStorage)));
        let alloc_fail_comp =
            unwrap_ok!(VmCompression::new(storage, lz4, PAGE_SIZE_USIZE * 70 / 100));
        {
            stack_pin_init!(let guard = alloc_fail_comp.acquire_compressor());
            assert_ok!(guard.get().arm());
            // SAFETY: `page` is owned by `vmo` and assigned to `pq`.
            unsafe { pq.move_to_reclaim_dont_need(page) };
            // SAFETY: `offset` is 0 (page aligned); `cow` is anonymous and non-discardable; `guard`
            // is exclusively owned and armed in `Ready`; `vmo` is uniquely owned and unmapped,
            // `AutoVmScannerDisable` disables the scanner, eviction thread, aging, and
            // `DebugCompressor`, and `COMMAND_LOCK` serializes `k ut` against `ALL_VMOS` console
            // walkers (e.g. `dump_locked`); `FailingStorage` never returns `Some(CompressedRef)`;
            // and this runs in non-interrupt, blockable ktest context with no conflicting locks or
            // active `ChainLockTransaction` held.
            let res = unsafe { cow.debug_reclaim_page_for_compression(page, 0, guard.get()) };
            assert_true!(res == Err(VmCowReclaimFailure::CompressAllocFailed));
            // SAFETY: By `debug_reclaim_page_for_compression`'s `# Safety-usable invariant` (and
            // the `assert_true!` above ruling out `Ok` and `IncorrectPage`), `page` remains a live
            // `OBJECT`-state page owned by `vmo` in `pq` for the duration of each call below.
            expect_false!(unsafe { pq.debug_page_is_failed_reclaim(page) });
            if pq.reclaim_is_only_pager_backed() {
                // SAFETY: Same as `debug_page_is_failed_reclaim` above.
                expect_true!(unsafe { pq.debug_page_is_anonymous(page) });
            } else {
                // SAFETY: Same as `debug_page_is_failed_reclaim` above.
                expect_true!(unsafe { pq.debug_page_is_reclaim(page) } == Some(0usize));
            }
        }

        // Incompressible failure (threshold 0) must still quarantine the page when anonymous pages
        // are reclaimable. Reuse `FailingStorage` so `incomp` cannot produce a `CompressedRef` by
        // construction; threshold 0 makes `VmLz4Compressor` fail before `store`, yielding
        // `CompressFailed` rather than `CompressAllocFailed`.
        let lz4 = unwrap_some!(VmLz4Compressor::create());
        let storage = core::pin::Pin::new(unwrap_ok!(Box::try_new(FailingStorage)));
        let incomp = unwrap_ok!(VmCompression::new(storage, lz4, 0));
        {
            stack_pin_init!(let guard = incomp.acquire_compressor());
            assert_ok!(guard.get().arm());
            // SAFETY: Same as the `alloc_fail_comp` call above; `FailingStorage` never returns
            // `Some(CompressedRef)`, so `incomp` cannot produce `CompressResult::CompressedRef`.
            let res = unsafe { cow.debug_reclaim_page_for_compression(page, 0, guard.get()) };
            assert_true!(res == Err(VmCowReclaimFailure::CompressFailed));
            // SAFETY: By `debug_reclaim_page_for_compression`'s `# Safety-usable invariant` (and
            // the `assert_true!` above), `page` remains owned by `vmo` in `pq` for this call.
            expect_eq!(!pq.reclaim_is_only_pager_backed(), unsafe {
                pq.debug_page_is_failed_reclaim(page)
            });
        }
    }

    /// Test that compression correctly handles moving of temp references.
    #[test]
    fn compression_move_reference_test() {
        const COMPRESSION_THRESHHOLD: usize = PAGE_SIZE_USIZE * 70 / 100;
        let lz4 = VmLz4Compressor::create();
        assert_true!(lz4.is_some());
        let lz4 = lz4.unwrap();
        let storage = VmSlotPageStorage::create();
        assert_true!(storage.is_some());
        let storage = storage.unwrap();
        let compression = unwrap_ok!(VmCompression::new(storage, lz4, COMPRESSION_THRESHHOLD));

        const METADATA_START: u32 = 0xdeadbeef;
        const METADATA_UPDATE: u32 = 0xc0ffee;

        // Compress a page full of content but move the ref while compression is in progress.
        {
            let (page, _) = unwrap_ok!(pmm::alloc_page(0));
            // SAFETY: `page` was just allocated from the PMM and is exclusively owned.
            unsafe { write_pattern(page, PAGE_SIZE_USIZE, 0) };

            stack_pin_init!(let compressor_guard = compression.acquire_compressor());
            let compressor = compressor_guard.get();

            assert_ok!(compressor.arm());
            // SAFETY: We own `compressor` in the `Ready` state and `page` is valid until
            // `finalize`.
            let temp_ref = unsafe {
                compressor.start(PageAndMetadata { page: Some(page), metadata: METADATA_START })
            };
            // SAFETY: `temp_ref` is valid and owned by this test.
            expect_eq!(METADATA_START, unsafe { compression.get_metadata(temp_ref) });

            // SAFETY: `compressor` is in the `Started` state, `page` remains valid, and no locks
            // are held.
            unsafe { compressor.compress() };

            // Modifying metadata while before acquiring the compression result is legal - the
            // final result should reflect the modifications.
            // SAFETY: `temp_ref` is valid and owned by this test.
            unsafe { compression.set_metadata(temp_ref, METADATA_UPDATE) };
            // SAFETY: `temp_ref` is valid and owned by this test.
            expect_eq!(METADATA_UPDATE, unsafe { compression.get_metadata(temp_ref) });

            // Move the temp reference before acquiring the compression result, which will
            // invalidate it.
            // SAFETY: `temp_ref` is currently in use and owned by this test.
            let maybe_page = unsafe { compression.move_reference(temp_ref) };
            assert_true!(maybe_page.is_some());
            let moved_page = maybe_page.unwrap();
            expect_eq!(METADATA_UPDATE, moved_page.metadata);
            // SAFETY: We hold logical ownership of the temporary reference state.
            expect_true!(unsafe { !compressor.is_temp_reference_in_use() });

            // The compression result can still be obtained, but the metadata will be empty.
            // SAFETY: `compressor` is in the `Compressed` state.
            let compress_result = unsafe { compressor.take_compression_result() };
            assert_true!(matches!(compress_result, CompressResult::CompressedRef(_)));
            let CompressResult::CompressedRef(compressed_ref) = compress_result else {
                unreachable!();
            };
            // SAFETY: `compressed_ref` is valid and owned by this test.
            expect_eq!(0u32, unsafe { compression.get_metadata(compressed_ref) });

            // SAFETY: `compressed_ref` is a valid non-temporary reference, `temp_ref` was already
            // returned by `move_reference`, and `moved_page.page` and `page` are owned by us.
            unsafe {
                compressor.free(compressed_ref);
                compressor.finalize();

                pmm::free_page(moved_page.page.unwrap());
                pmm::free_page(page);
            }
        }
    }

    /// Test that decompressing a temporary reference copies data and skips decompression stats.
    #[test]
    fn compression_decompress_temp_reference_test() {
        const COMPRESSION_THRESHOLD: usize = PAGE_SIZE_USIZE * 70 / 100;
        const METADATA_VALUE: u32 = 0xdeadbeef;

        let lz4_compressor = unwrap_some!(VmLz4Compressor::create());
        let page_storage = unwrap_some!(VmSlotPageStorage::create());
        let compression =
            unwrap_ok!(VmCompression::new(page_storage, lz4_compressor, COMPRESSION_THRESHOLD));

        let (source_page, _) = unwrap_ok!(pmm::alloc_page(0));
        let source_page_guard = DropGuard::new(source_page, |page| {
            // SAFETY: `page` was allocated from the PMM and `compressor` is finalized before this
            // guard drops.
            unsafe { pmm::free_page(page) };
        });
        let (destination_page, destination_paddr) = unwrap_ok!(pmm::alloc_page(0));
        let destination_page_guard = DropGuard::new(destination_page, |page| {
            // SAFETY: `page` was allocated from the PMM and is no longer referenced when dropped.
            unsafe { pmm::free_page(page) };
        });

        // SAFETY: `source_page` was just allocated from the PMM and is exclusively owned.
        unsafe { write_pattern(*source_page_guard, PAGE_SIZE_USIZE, 0) };
        // Pre-fill `destination_page` with a distinct pattern so PMM free-list reuse from prior
        // tests cannot mask a missing copy during `decompress`.
        // SAFETY: `destination_page` was just allocated from the PMM and is exclusively owned.
        unsafe { write_pattern(*destination_page_guard, PAGE_SIZE_USIZE, 1) };

        stack_pin_init!(let compressor_guard = compression.acquire_compressor());
        let compressor = compressor_guard.get();
        assert_ok!(compressor.arm());

        // SAFETY: We own `compressor` in the `Ready` state, hold exclusive ownership of
        // `source_page` until `finalize`, and simulate holding the owning VMO lock in this test.
        let temporary_reference = unsafe {
            compressor
                .start(PageAndMetadata { page: Some(*source_page_guard), metadata: METADATA_VALUE })
        };

        // SAFETY: `compressor` is in the `Started` state, `source_page` remains valid and
        // unmodified, and no chain lock transaction or thread lock is held.
        unsafe { compressor.compress() };

        let destination_address = paddr_to_physmap(destination_paddr);
        let destination_data = core::ptr::with_exposed_provenance_mut::<u8>(destination_address.0);
        let mut output_metadata: u32 = 0;
        // SAFETY: `temporary_reference` belongs to `compression`, we hold logical ownership of the
        // temporary reference, and `destination_data` points to `PAGE_SIZE_USIZE` exclusively
        // writable bytes disjoint from `source_page` and compressed storage.
        unsafe {
            compression.decompress(temporary_reference, destination_data, &mut output_metadata);
        }

        // SAFETY: `destination_data` is a non-null, byte-aligned physmap pointer to the single
        // exclusively owned `destination_page`, `PAGE_SIZE_USIZE <= isize::MAX`, `decompress`
        // initialized all `PAGE_SIZE_USIZE` bytes, and nothing mutates the page while
        // `destination_slice` is live.
        let destination_slice =
            unsafe { core::slice::from_raw_parts(destination_data, PAGE_SIZE_USIZE) };
        expect_true!(validate_pattern(destination_slice, 0));
        expect_eq!(METADATA_VALUE, output_metadata);
        // SAFETY: We hold logical ownership of the temporary reference state.
        expect_true!(unsafe { !compressor.is_temp_reference_in_use() });
        expect_eq!(0u64, compression.get_stats().total_page_decompressions);

        // SAFETY: `compressor` is in the `Compressed` state and we hold logical ownership of the
        // temporary reference state.
        let compress_result = unsafe { compressor.take_compression_result() };
        if let CompressResult::CompressedRef(compressed_reference) = compress_result {
            // SAFETY: `compressed_reference` is a valid non-temporary reference owned by this test.
            unsafe { compressor.free(compressed_reference) };
        }
        // SAFETY: `compressor` is in the `Compressed` state and the temporary reference was
        // returned by `decompress`.
        unsafe { compressor.finalize() };
    }

    /// Test that lz4 compression of compressible data can be decompressed back to the original.
    #[test]
    fn lz4_compress_smoke_test() {
        let lz4 = unwrap_some!(VmLz4Compressor::create());

        let mut src = unwrap_some!(Box::<[u8]>::try_new_zeroed_init_slice(PAGE_SIZE_USIZE).ok());
        let mut compressed = unwrap_some!(Box::<[u8]>::try_new_uninit_slice(PAGE_SIZE_USIZE).ok());
        let mut uncompressed =
            unwrap_some!(Box::<[u8]>::try_new_uninit_slice(PAGE_SIZE_USIZE).ok());

        // Cannot generate random data, as it might not compress, so generate something that would
        // definitely be RLE compressible.
        for (i, byte) in src.iter_mut().enumerate() {
            *byte = ((i / 128) & 0xff) as u8;
        }

        let result = lz4.compress(&src, &mut compressed);
        assert_true!(matches!(result, StrategyCompressResult::Compressed(_)));
        let StrategyCompressResult::Compressed(compressed_size) = result else {
            unreachable!();
        };

        // SAFETY: `compress` initialized the first `compressed_size` bytes of `compressed`.
        let compressed = unsafe { compressed[..compressed_size].assume_init_ref() };
        lz4.decompress(compressed, &mut uncompressed);
        // SAFETY: `decompress` initialized all `PAGE_SIZE_USIZE` bytes of `uncompressed`.
        let uncompressed = unsafe { uncompressed.assume_init() };
        expect_true!(*src == *uncompressed);
    }

    /// Test that lz4 compression detects zero pages, even with a restricted output size.
    #[test]
    fn lz4_zero_dedupe_test() {
        let lz4 = unwrap_some!(VmLz4Compressor::create());

        let mut zero = unwrap_some!(Box::<[u8]>::try_new_zeroed_init_slice(PAGE_SIZE_USIZE).ok());
        let mut dst = unwrap_some!(Box::<[u8]>::try_new_uninit_slice(PAGE_SIZE_USIZE).ok());

        // Check the zero page is determined to be zero.
        expect_true!(lz4.compress(&zero, &mut dst) == StrategyCompressResult::Zero);

        // Restricting the output size somewhat significantly should not prevent zero detection.
        const MAX_SIZE: usize = if PAGE_SIZE_USIZE == 0x4000 { 128 } else { 64 };
        const {
            assert!(
                PAGE_SIZE_USIZE == 0x1000 || PAGE_SIZE_USIZE == 0x4000,
                "update test to handle 64k pages"
            )
        };
        expect_true!(lz4.compress(&zero, &mut dst[..MAX_SIZE]) == StrategyCompressResult::Zero);

        // Setting a byte should prevent zero detection.
        zero[4] = 1;
        expect_true!(matches!(
            lz4.compress(&zero, &mut dst),
            StrategyCompressResult::Compressed(_)
        ));
    }

    /// Test that lz4 compression fails cleanly, without overrunning `dst`, when it does not fit.
    #[test]
    fn lz4_compress_fail_test() {
        let lz4 = unwrap_some!(VmLz4Compressor::create());

        let mut src = unwrap_some!(Box::<[u8]>::try_new_zeroed_init_slice(PAGE_SIZE_USIZE).ok());
        let mut dst = unwrap_some!(Box::<[u8]>::try_new_uninit_slice(PAGE_SIZE_USIZE).ok());
        const LIMIT: usize = 8;
        const SENTINEL: u8 = 0xaa;
        dst.fill(MaybeUninit::new(SENTINEL));

        // Compressible, non-zero data that cannot fit in `LIMIT` bytes must fail, and must not
        // write beyond the provided output. `src` contains `PAGE_SIZE_USIZE / 128 >= 32` distinct
        // byte values, each of which must appear as a literal at least once in an LZ4 block, so it
        // can never compress into `LIMIT` bytes.
        for (i, byte) in src.iter_mut().enumerate() {
            *byte = ((i / 128) & 0xff) as u8;
        }
        expect_true!(lz4.compress(&src, &mut dst[..LIMIT]) == StrategyCompressResult::Fail);
        // SAFETY: `dst` was filled with `MaybeUninit::new(SENTINEL)` above and only `dst[..LIMIT]`
        // was passed to `compress`, so `dst[LIMIT..]` remains initialized.
        expect_true!(unsafe { dst[LIMIT..].assume_init_ref() }.iter().all(|&b| b == SENTINEL));

        // A zero page whose compressed form is truncated must report failure, not a zero page.
        src.fill(0);
        expect_true!(lz4.compress(&src, &mut dst[..4]) == StrategyCompressResult::Fail);
    }

    /// Compresses `src` with `lz4` and, when `compress` returns `Compressed(size)`, decompresses
    /// back into `uncompressed` (pre-filled with a sentinel byte) and verifies that `src == out`.
    ///
    /// Returns `Some(result)` when no decompression mismatch occurred, or `None` after reporting a
    /// failure.
    fn try_roundtrip(
        lz4: &VmLz4Compressor,
        src: &[u8],
        compressed: &mut [MaybeUninit<u8>],
        uncompressed: &mut [MaybeUninit<u8>],
    ) -> Option<StrategyCompressResult> {
        let result = lz4.compress(src, compressed);
        let ok = (unittest::subtest!(|| {
            if let StrategyCompressResult::Compressed(compressed_size) = result {
                // SAFETY: `VmCompressionStrategy::compress` initializes
                // `compressed[..compressed_size]` on `Compressed(compressed_size)`.
                let comp_slice = unsafe { compressed[..compressed_size].assume_init_ref() };
                uncompressed.fill(MaybeUninit::new(0x5a));
                lz4.decompress(comp_slice, uncompressed);
                // SAFETY: `VmLz4Compressor::decompress` requires `uncompressed.len() == PAGE_SIZE`
                // and initializes all bytes of `uncompressed` before returning.
                let out = unsafe { uncompressed.assume_init_ref() };
                expect_true!(src == out);
            }
        }))();
        ok.then_some(result)
    }

    /// Compresses `src` with `lz4`, verifies compression succeeded and roundtripped cleanly into
    /// `uncompressed`, and returns the compressed size on success.
    fn assert_roundtrip(
        lz4: &VmLz4Compressor,
        src: &[u8],
        compressed: &mut [MaybeUninit<u8>],
        uncompressed: &mut [MaybeUninit<u8>],
    ) -> Option<usize> {
        let result = try_roundtrip(lz4, src, compressed, uncompressed)?;
        let mut size = None;
        let ok = (unittest::subtest!(|| {
            assert_true!(matches!(result, StrategyCompressResult::Compressed(_)));
            if let StrategyCompressResult::Compressed(compressed_size) = result {
                size = Some(compressed_size);
            }
        }))();
        ok.then_some(size).flatten()
    }

    /// Test overlapping small offsets (`1..=16`) and larger periods across fast and tail paths.
    #[test]
    fn lz4_small_offset_and_long_match_test() {
        let lz4 = unwrap_some!(VmLz4Compressor::create_with_acceleration(1));

        let mut src = unwrap_some!(Box::<[u8]>::try_new_zeroed_init_slice(PAGE_SIZE_USIZE).ok());
        let mut compressed = unwrap_some!(Box::<[u8]>::try_new_uninit_slice(PAGE_SIZE_USIZE).ok());
        let mut uncompressed =
            unwrap_some!(Box::<[u8]>::try_new_uninit_slice(PAGE_SIZE_USIZE).ok());

        const PERIODS: &[usize] =
            &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 24, 32, 64, 257, 1024];

        for &period in PERIODS {
            // Fill the full page with a repeating non-zero pattern of `period` distinct bytes so
            // the match extends all the way to the tail boundary.
            for (i, byte) in src.iter_mut().enumerate() {
                *byte = (((i % period).wrapping_mul(37).wrapping_add(13)) & 0xff) as u8;
                if *byte == 0 {
                    *byte = 0xa5;
                }
            }
            unwrap_some!(assert_roundtrip(&lz4, &src, &mut compressed, &mut uncompressed));

            // Also test a short match of the same period placed inside the fast loop, followed by
            // a distinct tail so both `copy_small_offset_fast` and `copy_match_tail` are covered.
            let mid = PAGE_SIZE_USIZE / 2;
            for i in mid..PAGE_SIZE_USIZE {
                src[i] = (((i % period).wrapping_mul(73).wrapping_add(5)) & 0xff) as u8;
            }
            unwrap_some!(assert_roundtrip(&lz4, &src, &mut compressed, &mut uncompressed));
        }
    }

    /// Test long literals, single-byte non-zero pages, and exact output-buffer capacity bounds.
    #[test]
    fn lz4_long_literals_and_boundaries_test() {
        let lz4 = unwrap_some!(VmLz4Compressor::create());

        let mut src = unwrap_some!(Box::<[u8]>::try_new_zeroed_init_slice(PAGE_SIZE_USIZE).ok());
        let mut compressed = unwrap_some!(Box::<[u8]>::try_new_uninit_slice(PAGE_SIZE_USIZE).ok());
        let mut uncompressed =
            unwrap_some!(Box::<[u8]>::try_new_uninit_slice(PAGE_SIZE_USIZE).ok());

        // Single non-zero byte at probe and boundary offsets must never be misclassified as zero.
        let single_byte_positions = [
            0,
            1,
            7,
            8,
            31,
            32,
            PAGE_SIZE_USIZE / 2 - 1,
            PAGE_SIZE_USIZE / 2,
            PAGE_SIZE_USIZE / 2 + 8,
            PAGE_SIZE_USIZE - 64,
            PAGE_SIZE_USIZE - 16,
            PAGE_SIZE_USIZE - 9,
            PAGE_SIZE_USIZE - 8,
            PAGE_SIZE_USIZE - 1,
        ];
        for pos in single_byte_positions {
            src.fill(0);
            src[pos] = 0x80;
            unwrap_some!(assert_roundtrip(&lz4, &src, &mut compressed, &mut uncompressed));
        }

        // Long pseudo-random literal runs (> 254 bytes, forcing 2-byte extended literal lengths)
        // interleaved with long zero matches.
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next_byte = || -> u8 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state & 0xff) as u8
        };
        src.fill(0);
        for byte in &mut src[0..400] {
            *byte = next_byte() | 1;
        }
        for byte in &mut src[1024..1024 + 512] {
            *byte = next_byte() | 1;
        }
        for byte in &mut src[PAGE_SIZE_USIZE - 300..PAGE_SIZE_USIZE] {
            *byte = next_byte() | 1;
        }

        let exact_size =
            unwrap_some!(assert_roundtrip(&lz4, &src, &mut compressed, &mut uncompressed));

        // Compressing into exactly `exact_size` bytes must succeed without touching sentinels,
        // while `exact_size - 1` must fail without touching sentinels.
        const SENTINEL: u8 = 0xcc;
        compressed.fill(MaybeUninit::new(SENTINEL));
        let exact_res = lz4.compress(&src, &mut compressed[..exact_size]);
        expect_true!(exact_res == StrategyCompressResult::Compressed(exact_size));
        // SAFETY: `compressed` was filled with `SENTINEL` and only `..exact_size` was passed.
        expect_true!(
            unsafe { compressed[exact_size..].assume_init_ref() }.iter().all(|&b| b == SENTINEL)
        );

        let too_small = exact_size - 1;
        compressed.fill(MaybeUninit::new(SENTINEL));
        let fail_res = lz4.compress(&src, &mut compressed[..too_small]);
        expect_true!(fail_res == StrategyCompressResult::Fail);
        // SAFETY: `compressed` was filled with `SENTINEL` and only `..too_small` was passed.
        expect_true!(
            unsafe { compressed[too_small..].assume_init_ref() }.iter().all(|&b| b == SENTINEL)
        );
    }

    /// Test compression and decompression across extreme acceleration configurations.
    #[test]
    fn lz4_acceleration_modes_test() {
        let mut src = unwrap_some!(Box::<[u8]>::try_new_zeroed_init_slice(PAGE_SIZE_USIZE).ok());
        let mut compressed = unwrap_some!(Box::<[u8]>::try_new_uninit_slice(PAGE_SIZE_USIZE).ok());
        let mut uncompressed =
            unwrap_some!(Box::<[u8]>::try_new_uninit_slice(PAGE_SIZE_USIZE).ok());

        // Structured table with repeating headers and varying payloads.
        for i in 0..(PAGE_SIZE_USIZE / 64) {
            let slot = &mut src[i * 64..(i + 1) * 64];
            slot[0..4].copy_from_slice(&0x564d_4f50u32.to_ne_bytes());
            slot[4..8].copy_from_slice(&((i as u32) % 5).to_ne_bytes());
            slot[8..16].copy_from_slice(&0xffff_ff80_0000_0000u64.to_ne_bytes());
            slot[16..20].copy_from_slice(&(i as u32).to_ne_bytes());
        }

        const ACCELERATIONS: &[u32] = &[0, 1, 11, 65537, u32::MAX];
        for &acc in ACCELERATIONS {
            let lz4 = unwrap_some!(VmLz4Compressor::create_with_acceleration(acc));

            // Structured page roundtrip: high acceleration may legitimately fail to fit a page
            // within `PAGE_SIZE_USIZE`, but must never classify non-zero data as `Zero`.
            let result =
                unwrap_some!(try_roundtrip(&lz4, &src, &mut compressed, &mut uncompressed));
            expect_true!(matches!(
                result,
                StrategyCompressResult::Compressed(_) | StrategyCompressResult::Fail
            ));

            // Zero page detection must hold for every acceleration value.
            let zero = unwrap_some!(Box::<[u8]>::try_new_zeroed_init_slice(PAGE_SIZE_USIZE).ok());
            expect_true!(lz4.compress(&zero, &mut compressed) == StrategyCompressResult::Zero);
        }
    }

    /// Test `CompressionEffort::Fast` vs `High` wire compatibility and ratio.
    #[test]
    fn lz4_compression_effort_test() {
        let lz4 = unwrap_some!(VmLz4Compressor::create_with_acceleration(11));

        let mut src = unwrap_some!(Box::<[u8]>::try_new_zeroed_init_slice(PAGE_SIZE_USIZE).ok());
        let mut compressed = unwrap_some!(Box::<[u8]>::try_new_uninit_slice(PAGE_SIZE_USIZE).ok());
        let mut uncompressed =
            unwrap_some!(Box::<[u8]>::try_new_uninit_slice(PAGE_SIZE_USIZE).ok());

        // Mix pseudo-random noise with short 8-byte repeated tokens that `acc=11` skips past.
        let mut state: u64 = 0x1234_5678_9abc_def0;
        let mut next_byte = || -> u8 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state & 0xff) as u8
        };
        let mut token = [0u8; 8];
        for b in &mut token {
            *b = next_byte();
        }
        for i in 0..(PAGE_SIZE_USIZE / 32) {
            let chunk = &mut src[i * 32..(i + 1) * 32];
            for b in &mut chunk[0..24] {
                *b = next_byte();
            }
            chunk[24..32].copy_from_slice(&token);
        }

        let fast_res = lz4.compress_with_effort(&src, &mut compressed, CompressionEffort::Fast);
        assert_true!(matches!(fast_res, StrategyCompressResult::Compressed(_)));
        let StrategyCompressResult::Compressed(fast_size) = fast_res else {
            unreachable!();
        };

        let high_res = lz4.compress_with_effort(&src, &mut compressed, CompressionEffort::High);
        assert_true!(matches!(high_res, StrategyCompressResult::Compressed(_)));
        let StrategyCompressResult::Compressed(high_size) = high_res else {
            unreachable!();
        };
        expect_lt!(high_size, fast_size);

        // Verify the High-effort output decompresses cleanly via the standard `decompress`.
        // SAFETY: `compress_with_effort` initialized `compressed[..high_size]`.
        let high_slice = unsafe { compressed[..high_size].assume_init_ref() };
        lz4.decompress(high_slice, &mut uncompressed);
        // SAFETY: `decompress` initialized all `PAGE_SIZE_USIZE` bytes.
        expect_true!(unsafe { uncompressed.assume_init_ref() } == &*src);
    }
}
