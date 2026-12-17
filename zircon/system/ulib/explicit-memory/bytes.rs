// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Safe wrappers for explicit memory clearing.

#![cfg_attr(not(test), no_std)]

use core::mem::{DropGuard, ManuallyDrop, MaybeUninit};
use core::ops::{Deref, DerefMut};
use core::{ptr, slice};

use zerocopy::{FromBytes, FromZeros};

mod ffi {
    unsafe extern "C" {
        /// Invocations of this implementation are guaranteed to not be optimized away.
        ///
        /// Writes `c` (converted to an `unsigned char`) into each of the first `n` bytes of the
        /// object pointed to by `dst`, even if `dst` will not be read from again for the rest of
        /// its lifetime.
        pub fn mandatory_memset(dst: *mut u8, c: core::ffi::c_int, n: usize) -> *mut u8;
    }
}

/// Overwrites every byte of `dst` with `value` in a way that is guaranteed to not be optimized
/// away, even if `dst` will not be read from again for the rest of its lifetime.
pub fn mandatory_memset<T: FromBytes + ?Sized>(dst: &mut T, value: u8) {
    let len = size_of_val(dst);
    if len == 0 {
        return;
    }
    // SAFETY: `dst` is exclusively borrowed and valid for writes of `len` (> 0) bytes. Because
    // `T: FromBytes`, any resulting bit pattern is a valid `T`.
    unsafe { ffi::mandatory_memset(ptr::from_mut(dst).cast::<u8>(), value.into(), len) };
}

/// Guarantees that the wrapped value will be zeroed using [`mandatory_memset`] when dropped.
///
/// This prevents sensitive data held in `self` from leaking after going out of scope, ensuring
/// that the zeroing cannot be elided by the compiler.
///
/// Note that `ZeroOnDrop<T>` is `Unpin` (when `T: Unpin`) and only zeroes the storage at its final
/// address when dropped. Passing sensitive data by value to [`ZeroOnDrop::new`], moving a
/// populated `ZeroOnDrop<T>`, or copying/swapping values out of it (for example via `*` or
/// [`core::mem::replace`]) can leave unwiped copies behind. Callers should initialize `ZeroOnDrop`
/// with non-sensitive values (such as zeroes or [`MaybeUninit::uninit`]) and mutate it in place
/// without moving it once it holds sensitive data.
#[repr(transparent)]
pub struct ZeroOnDrop<T: FromZeros>(ManuallyDrop<T>);

impl<T: FromZeros> ZeroOnDrop<T> {
    /// Creates a new [`ZeroOnDrop`] wrapping `val`.
    ///
    /// To avoid leaving unwiped copies of sensitive data on the stack, prefer passing a
    /// non-sensitive initial value (such as zeroes or [`MaybeUninit::uninit`]) and populating the
    /// wrapped storage in place.
    pub const fn new(val: T) -> Self {
        Self(ManuallyDrop::new(val))
    }
}

impl<T: FromZeros> Deref for ZeroOnDrop<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T: FromZeros> DerefMut for ZeroOnDrop<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<T: FromZeros> Drop for ZeroOnDrop<T> {
    fn drop(&mut self) {
        // Guard against panics in `T::drop` (when unwinding is enabled) so the storage is still
        // zeroed even if dropping `T` unwinds.
        let mut slot = DropGuard::new(&mut self.0, |slot| {
            // SAFETY: `slot` exclusively owns `size_of::<T>()` bytes of storage, which is valid as
            // `[MaybeUninit<u8>]` regardless of its contents (including padding bytes). `T` has
            // already been dropped (or panicked during drop), and `ManuallyDrop<T>` will not run
            // `T::drop` again.
            let bytes = unsafe {
                slice::from_raw_parts_mut(
                    ptr::from_mut(slot).cast::<MaybeUninit<u8>>(),
                    size_of::<T>(),
                )
            };
            mandatory_memset(bytes, 0);
        });
        // SAFETY: `slot` contains a live `T` in `ManuallyDrop` and is never accessed as a `T`
        // again after this call.
        unsafe { ManuallyDrop::drop(*slot) };
    }
}

#[cfg(test)]
mod tests {
    use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
    use std::panic;

    use super::*;

    #[test]
    fn mandatory_memset_array_slice_and_scalar() {
        let mut arr = [0u8; 32];
        mandatory_memset(&mut arr, 0xa5);
        assert_eq!(arr, [0xa5; 32]);

        mandatory_memset(&mut arr[4..20], 0x3c);
        assert_eq!(&arr[..4], &[0xa5; 4]);
        assert_eq!(&arr[4..20], &[0x3c; 16]);
        assert_eq!(&arr[20..], &[0xa5; 12]);

        let mut val = 0x1122_3344_5566_7788u64;
        mandatory_memset(&mut val, 0);
        assert_eq!(val, 0);
    }

    #[test]
    fn mandatory_memset_struct() {
        #[repr(C)]
        #[derive(Debug, PartialEq, Eq, FromBytes)]
        struct Pair {
            a: u32,
            b: u32,
        }

        let mut pair = Pair { a: 0xdead_beef, b: 0xcafe_babe };
        mandatory_memset(&mut pair, 0x5a);
        assert_eq!(pair, Pair { a: 0x5a5a_5a5a, b: 0x5a5a_5a5a });
    }

    #[test]
    fn mandatory_memset_zero_sized_and_empty_slice() {
        let mut unit = ();
        mandatory_memset(&mut unit, 0xff);

        let mut empty_arr: [u8; 0] = [];
        mandatory_memset(&mut empty_arr, 0xff);

        let empty_slice: &mut [u8] = &mut [];
        mandatory_memset(empty_slice, 0xff);
    }

    #[test]
    fn zero_on_drop_layout_and_deref() {
        assert_eq!(size_of::<ZeroOnDrop<[u8; 32]>>(), size_of::<[u8; 32]>());
        assert_eq!(align_of::<ZeroOnDrop<[u8; 32]>>(), align_of::<[u8; 32]>());
        assert_eq!(size_of::<ZeroOnDrop<u128>>(), size_of::<u128>());
        assert_eq!(align_of::<ZeroOnDrop<u128>>(), align_of::<u128>());

        let mut wrapped = ZeroOnDrop::new(0u32);
        assert_eq!(*wrapped, 0);
        *wrapped = 0x1234_5678;
        assert_eq!(*wrapped, 0x1234_5678);
    }

    #[test]
    fn zero_on_drop_scrubs_bytes() {
        let mut slot = MaybeUninit::new(ZeroOnDrop::new([0u8; 32]));
        // SAFETY: `slot` was just initialized above.
        unsafe { slot.assume_init_mut() }.fill(0x5a);

        // SAFETY: `slot` is initialized and not accessed as `ZeroOnDrop` after this drop.
        unsafe { slot.assume_init_drop() };

        // SAFETY: `slot` is live storage; `ZeroOnDrop<[u8; 32]>` is `#[repr(transparent)]` over
        // `[u8; 32]`, and `ZeroOnDrop::drop` zeroed all 32 bytes via `mandatory_memset`.
        let bytes = unsafe { ptr::read_volatile(slot.as_ptr().cast::<[u8; 32]>()) };
        assert_eq!(bytes, [0u8; 32]);
    }

    #[test]
    fn zero_on_drop_scrubs_maybe_uninit_array() {
        let mut slot = MaybeUninit::new(ZeroOnDrop::new([MaybeUninit::<u8>::uninit(); 16]));
        // SAFETY: `slot` was just initialized above.
        for byte in unsafe { slot.assume_init_mut() }.iter_mut() {
            byte.write(0xfe);
        }

        // SAFETY: `slot` is initialized and not accessed as `ZeroOnDrop` after this drop.
        unsafe { slot.assume_init_drop() };

        // SAFETY: `slot` is live storage and `ZeroOnDrop::drop` zeroed all 16 bytes.
        let bytes = unsafe { ptr::read_volatile(slot.as_ptr().cast::<[u8; 16]>()) };
        assert_eq!(bytes, [0u8; 16]);
    }

    #[test]
    fn zero_on_drop_scrubs_padding_bytes() {
        #[repr(C)]
        #[derive(FromZeros)]
        struct Padded {
            a: u8,
            b: u64,
        }

        const SIZE: usize = size_of::<Padded>();
        assert!(SIZE > size_of::<u8>() + size_of::<u64>());

        // Pre-fill the entire backing storage (including padding bytes) with 0xff, then initialize
        // each field in place so the compiler cannot overwrite padding with uninitialized bytes
        // from a struct temporary.
        let mut slot = MaybeUninit::<ZeroOnDrop<Padded>>::uninit();
        // SAFETY: `ZeroOnDrop<Padded>` is `#[repr(transparent)]` over `ManuallyDrop<Padded>`, so
        // `slot` is valid for writes of `SIZE` bytes.
        unsafe { slot.as_mut_ptr().cast::<u8>().write_bytes(0xff, SIZE) };
        let padded = slot.as_mut_ptr().cast::<Padded>();
        // SAFETY: `padded` has the layout and alignment of `Padded` and is valid for writes.
        // Writing each field through a raw pointer initializes the wrapped `Padded` in place.
        unsafe {
            (&raw mut (*padded).a).write(0x11);
            (&raw mut (*padded).b).write(0x2233_4455_6677_8899);
        }

        // SAFETY: `slot` is initialized and not accessed as `ZeroOnDrop` after this drop.
        unsafe { slot.assume_init_drop() };

        // SAFETY: `slot` is live storage and `ZeroOnDrop::drop` zeroed all `SIZE` bytes.
        let bytes = unsafe { ptr::read_volatile(slot.as_ptr().cast::<[u8; SIZE]>()) };
        assert_eq!(bytes, [0u8; SIZE]);
    }

    #[test]
    fn zero_on_drop_zero_sized() {
        let _unit = ZeroOnDrop::new(());
    }

    #[test]
    fn zero_on_drop_runs_inner_drop_once_before_zeroing() {
        static DROP_COUNT: AtomicUsize = AtomicUsize::new(0);
        static OBSERVED_VALUE: AtomicU32 = AtomicU32::new(0);

        #[repr(C)]
        #[derive(FromZeros)]
        struct Tracked {
            value: u32,
        }

        impl Drop for Tracked {
            fn drop(&mut self) {
                DROP_COUNT.fetch_add(1, Ordering::SeqCst);
                OBSERVED_VALUE.store(self.value, Ordering::SeqCst);
            }
        }

        DROP_COUNT.store(0, Ordering::SeqCst);
        OBSERVED_VALUE.store(0, Ordering::SeqCst);

        let mut slot = MaybeUninit::new(ZeroOnDrop::new(Tracked { value: 0 }));
        // SAFETY: `slot` was just initialized above.
        unsafe { slot.assume_init_mut() }.value = 0xfeed_face;

        // SAFETY: `slot` is initialized and not accessed as `ZeroOnDrop` after this drop.
        unsafe { slot.assume_init_drop() };

        assert_eq!(DROP_COUNT.load(Ordering::SeqCst), 1);
        assert_eq!(OBSERVED_VALUE.load(Ordering::SeqCst), 0xfeed_face);

        // SAFETY: `slot` is live storage and `ZeroOnDrop::drop` zeroed all `size_of::<u32>()`
        // bytes after `Tracked::drop` ran.
        let raw = unsafe { ptr::read_volatile(slot.as_ptr().cast::<u32>()) };
        assert_eq!(raw, 0);
    }

    #[cfg(panic = "unwind")]
    #[test]
    fn zero_on_drop_scrubs_even_if_inner_drop_panics() {
        static DROP_COUNT: AtomicUsize = AtomicUsize::new(0);

        #[repr(C)]
        #[derive(FromZeros)]
        struct PanickingDrop {
            value: u64,
        }

        impl Drop for PanickingDrop {
            fn drop(&mut self) {
                DROP_COUNT.fetch_add(1, Ordering::SeqCst);
                let _ = self.value;
                panic!("simulated drop failure");
            }
        }

        DROP_COUNT.store(0, Ordering::SeqCst);

        let mut slot = MaybeUninit::new(ZeroOnDrop::new(PanickingDrop { value: 0 }));
        // SAFETY: `slot` was just initialized above.
        unsafe { slot.assume_init_mut() }.value = 0xdead_beef_cafe_babe;

        let res = panic::catch_unwind(panic::AssertUnwindSafe(|| {
            // SAFETY: `slot` is initialized and not accessed as `ZeroOnDrop` after this drop.
            unsafe { slot.assume_init_drop() };
        }));
        assert!(res.is_err());
        assert_eq!(DROP_COUNT.load(Ordering::SeqCst), 1);

        // SAFETY: `slot` is live storage and `DropGuard` zeroed all `size_of::<u64>()` bytes
        // while unwinding from `PanickingDrop::drop`.
        let raw = unsafe { ptr::read_volatile(slot.as_ptr().cast::<u64>()) };
        assert_eq!(raw, 0);
    }
}
