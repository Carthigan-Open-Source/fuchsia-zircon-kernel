// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use ::bitmap::{Bitmap, DefaultStorage, RawBitmapGeneric};
use arbitrary::{Arbitrary, Result, Unstructured};
use fuzz::fuzz;

/// Maximum number of operations executed per fuzzing iteration.
const MAX_OPS: usize = 256;

/// Maximum bitmap size in bits (1,024 `u64` words = 8 KiB), large enough to cover word and page
/// boundaries and multi-block runs without timing out under ASan.
const MAX_BITMAP_BITS: usize = 65_536;

/// Upper bound on bit-index arguments, slightly above `MAX_BITMAP_BITS` so out-of-bounds error
/// paths remain reachable even at maximum bitmap size.
const MAX_BIT_ARG: usize = MAX_BITMAP_BITS + 64;

#[derive(Debug)]
struct BitArg(usize);

impl<'a> Arbitrary<'a> for BitArg {
    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        Ok(Self(u.int_in_range(0..=MAX_BIT_ARG)?))
    }

    fn size_hint(_depth: usize) -> (usize, Option<usize>) {
        (3, Some(3))
    }
}

#[derive(Debug)]
struct BitmapSize(usize);

impl<'a> Arbitrary<'a> for BitmapSize {
    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        Ok(Self(u.int_in_range(0..=MAX_BITMAP_BITS)?))
    }

    fn size_hint(_depth: usize) -> (usize, Option<usize>) {
        (3, Some(3))
    }
}

#[derive(Arbitrary, Debug)]
enum BitmapOp {
    Set { index: BitArg, next: BitArg },
    Clear { index: BitArg, next: BitArg },
    ClearAll,
    Scan { off: BitArg, max: BitArg, set: bool },
    ReverseScan { off: BitArg, max: BitArg, set: bool },
    Find { set: bool, off: BitArg, max: BitArg, run_len: BitArg },
    ReverseFind { set: bool, off: BitArg, max: BitArg, run_len: BitArg },
    Get { bit: BitArg, last_bit: BitArg },
    Reset { size: BitmapSize },
    Shrink { size: BitArg },
}

#[derive(Debug)]
struct BitmapFuzzerInput {
    ops: Vec<BitmapOp>,
}

impl<'a> Arbitrary<'a> for BitmapFuzzerInput {
    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        let mut ops = Vec::new();
        while ops.len() < MAX_OPS && !u.is_empty() {
            match BitmapOp::arbitrary(u) {
                Ok(op) => ops.push(op),
                Err(_) => break,
            }
        }
        Ok(Self { ops })
    }

    fn size_hint(_depth: usize) -> (usize, Option<usize>) {
        (0, None)
    }
}

#[fuzz]
fn raw_bitmap_fuzzer(input: BitmapFuzzerInput) {
    let mut bitmap = RawBitmapGeneric::new(DefaultStorage::new());
    for op in input.ops {
        match op {
            BitmapOp::Set { index: BitArg(index), next: BitArg(next) } => {
                let _ = bitmap.set(index, next);
            }
            BitmapOp::Clear { index: BitArg(index), next: BitArg(next) } => {
                let _ = bitmap.clear(index, next);
            }
            BitmapOp::ClearAll => {
                bitmap.clear_all();
            }
            BitmapOp::Scan { off: BitArg(off), max: BitArg(max), set } => {
                let _ = bitmap.scan(off, max, set);
            }
            BitmapOp::ReverseScan { off: BitArg(off), max: BitArg(max), set } => {
                let _ = bitmap.reverse_scan(off, max, set);
            }
            BitmapOp::Find {
                set,
                off: BitArg(off),
                max: BitArg(max),
                run_len: BitArg(run_len),
            } => {
                let _ = bitmap.find(set, off, max, run_len);
            }
            BitmapOp::ReverseFind {
                set,
                off: BitArg(off),
                max: BitArg(max),
                run_len: BitArg(run_len),
            } => {
                let _ = bitmap.reverse_find(set, off, max, run_len);
            }
            BitmapOp::Get { bit: BitArg(bit), last_bit: BitArg(last_bit) } => {
                let _ = bitmap.get(bit, last_bit);
            }
            BitmapOp::Reset { size: BitmapSize(size) } => {
                let _ = bitmap.reset(size);
            }
            BitmapOp::Shrink { size: BitArg(size) } => {
                let _ = bitmap.shrink(size);
            }
        }
    }
}
