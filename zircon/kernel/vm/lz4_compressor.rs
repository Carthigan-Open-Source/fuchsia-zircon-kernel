// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Kernel [`VmCompressionStrategy`] wrapper around the pure-Rust single-page LZ4 codec in
//! `//third_party/lz4/rust/page_codec`.

use crate::ksync_kernel::TrackedMutex;
use crate::vm::compression::{CompressionEffort, StrategyCompressResult, VmCompressionStrategy};
use boot_options::BootOptions;
use core::hint::cold_path;
use core::mem::MaybeUninit;
use core::pin::Pin;
use kalloc::Box;
use kalloc::prelude::*;
use ksync::{KMutex, guarded, kcell_init};
use pin_init::{PinInit, pin_data, pin_init};

const PAGE_SIZE: usize = page::SIZE;
const HASH_TABLE_SIZE: usize = lz4_page_codec::hash_table_size(PAGE_SIZE);
const MIN_COMPRESSED_PAGE_LEN: usize = lz4_page_codec::min_compressed_page_len(PAGE_SIZE);

/// Direct-mapped hash table storing candidate match offsets within a single page.
type HashTable = [u16; HASH_TABLE_SIZE];

/// [`VmCompressionStrategy`] implementation using a kernel-tailored pure-Rust LZ4 codec.
#[guarded]
#[pin_data]
#[repr(C)]
pub struct VmLz4Compressor {
    #[mutex]
    compress_lock: KMutex<TrackedMutex>,

    /// Clamped acceleration factor controlling how quickly match search skips ahead on misses.
    acceleration: u32,

    /// Reusable hash table for single-page compression.
    #[guarded_by(compress_lock)]
    table: HashTable,
}

// Verify `VmLz4Compressor` remains automatically `Send + Sync` without manual `unsafe impl`.
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<VmLz4Compressor>();
};

impl VmLz4Compressor {
    /// Returns `None` on allocation failure.
    pub fn create() -> Option<Pin<Box<Self>>> {
        let acceleration = BootOptions::get().compression_lz4_acceleration;
        Box::try_pin_init(Self::new(acceleration)).ok()
    }

    /// Creates a compressor with an explicit acceleration factor for unit testing.
    #[cfg(ktest)]
    pub fn create_with_acceleration(acceleration: u32) -> Option<Pin<Box<Self>>> {
        Box::try_pin_init(Self::new(acceleration)).ok()
    }

    fn new(acceleration: u32) -> impl PinInit<Self> {
        pin_init!(Self {
            compress_lock <- KMutex::init(),
            acceleration: lz4_page_codec::clamp_acceleration(acceleration),
            table <- kcell_init(pin_init::init_zeroed::<HashTable>()),
        })
    }
    fn compress_with_acceleration(
        &self,
        src: &[u8],
        dst: &mut [MaybeUninit<u8>],
        acceleration: u32,
    ) -> StrategyCompressResult {
        let src: &[u8; PAGE_SIZE] = src.try_into().expect("src must be PAGE_SIZE bytes");

        // No `PAGE_SIZE` page (even all zeroes) can compress into fewer than
        // `MIN_COMPRESSED_PAGE_LEN` bytes, so fail fast without touching `dst` or taking the lock.
        if dst.len() < MIN_COMPRESSED_PAGE_LEN {
            cold_path();
            return StrategyCompressResult::Fail;
        }
        if lz4_page_codec::is_zero_page(src) {
            cold_path();
            return StrategyCompressResult::Zero;
        }

        let compressed_size = ksync::with_lock(self.lock_compress_lock(), |mut guard| {
            let table = guard.as_mut().table_mut();
            lz4_page_codec::compress_page(table, src, dst, acceleration)
        });
        match compressed_size {
            Some(size) => {
                debug_assert!(size > 0 && size <= dst.len());
                StrategyCompressResult::Compressed(size)
            }
            None => StrategyCompressResult::Fail,
        }
    }
}

// SAFETY:
// 1. When `compress` or `compress_with_effort` returns `StrategyCompressResult::Compressed(size)`,
//    `lz4_page_codec::compress_page` returned `Some(size)`, whose `# Safety-usable invariant`
//    guarantees `0 < size <= dst.len()` and that every byte in `dst[..size]` is initialized.
// 2. `decompress` checks `dst.len() == PAGE_SIZE == page::SIZE` via `dst.try_into().expect(...)`
//    and panics unless `lz4_page_codec::decompress_page` returns `Ok(_)`, whose
//    `# Safety-usable invariant` guarantees all `page::SIZE` bytes of `dst` are initialized.
unsafe impl VmCompressionStrategy for VmLz4Compressor {
    fn compress(&self, src: &[u8], dst: &mut [MaybeUninit<u8>]) -> StrategyCompressResult {
        self.compress_with_acceleration(src, dst, self.acceleration)
    }

    fn compress_with_effort(
        &self,
        src: &[u8],
        dst: &mut [MaybeUninit<u8>],
        effort: CompressionEffort,
    ) -> StrategyCompressResult {
        let acceleration = match effort {
            CompressionEffort::Fast => self.acceleration,
            CompressionEffort::High => 1,
        };
        self.compress_with_acceleration(src, dst, acceleration)
    }

    fn decompress(&self, src: &[u8], dst: &mut [MaybeUninit<u8>]) {
        let dst: &mut [MaybeUninit<u8>; PAGE_SIZE] =
            dst.try_into().expect("dst must be PAGE_SIZE bytes");
        lz4_page_codec::decompress_page(src, dst)
            .expect("corrupt compressed page in kernel storage");
    }

    fn dump(&self) {}
}
