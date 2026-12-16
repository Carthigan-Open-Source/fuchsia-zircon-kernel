// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use core::mem::{self, MaybeUninit};
use core::ops::{Deref, DerefMut};
use core::{fmt, slice};

/// A vector of at most `N` elements stored inline.
// `repr(C)` keeps `len` ahead of `buf`, so that it stays at a small offset when `N` is large.
#[repr(C)]
pub struct BoundedVec<T, const N: usize> {
    /// # Safety
    ///
    /// `len <= N`, and `buf[..len]` is initialized and owned by `self`.
    len: usize,
    buf: [MaybeUninit<T>; N],
}

impl<T, const N: usize> BoundedVec<T, N> {
    pub const fn new() -> Self {
        // `len` is 0 and `buf[..0]` is empty.
        Self { len: 0, buf: [const { MaybeUninit::uninit() }; N] }
    }

    /// # Safety-usable invariant
    ///
    /// The returned length is at most `N`.
    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// # Safety-usable invariant
    ///
    /// Returns `true` if and only if `self.len() == 0`.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// # Safety-usable invariant
    ///
    /// Returns `true` if and only if `self.len() == N`.
    #[inline]
    pub const fn is_full(&self) -> bool {
        self.len >= N
    }

    /// Appends `value`. Panics if `self` is full.
    #[inline]
    pub const fn push(&mut self, value: T) {
        assert!(self.len < N);
        // SAFETY: `self.len < N` was just checked.
        unsafe { self.push_unchecked(value) }
    }

    /// Appends `value`.
    ///
    /// # Safety
    ///
    /// `self` is not full: `self.len() < N`.
    #[inline]
    pub const unsafe fn push_unchecked(&mut self, value: T) {
        // SAFETY: Per `# Safety`, `self.len < N`.
        unsafe { core::hint::assert_unchecked(self.len < N) };
        // SAFETY: The caller guarantees `self.len < N`, so the slot is in bounds of `buf`.
        let slot = unsafe { &mut *self.buf.as_mut_ptr().add(self.len) };
        // Only `buf[..len]` is initialized, so writing `buf[len]` overwrites nothing that needs
        // dropping.
        slot.write(value);
        // `len < N`, and `buf[len]` was just initialized.
        self.len += 1;
    }

    /// The unused slots `len..N`, to fill in place before `set_len`.
    ///
    /// # Safety-usable invariant
    ///
    /// The returned slice is exactly the slots `self.len()..N`, in order. After a `set_len` that
    /// shrinks the length from `old_len`, its first `old_len - self.len()` slots hold the leaked
    /// elements.
    #[inline]
    pub const fn spare_capacity_mut(&mut self) -> &mut [MaybeUninit<T>] {
        // SAFETY: `len <= N`, so `buf[len..]` is in bounds of `buf` and is `N - len` slots long.
        unsafe { slice::from_raw_parts_mut(self.buf.as_mut_ptr().add(self.len), N - self.len) }
    }

    /// Sets the length to `new_len` without initializing, moving or dropping any element.
    /// Shrinking leaks the elements `new_len..self.len()`: it does not drop them, and they stay
    /// initialized as the first slots of `self.spare_capacity_mut()`.
    ///
    /// # Safety
    ///
    /// `new_len <= N`, and if `new_len > self.len()`, the first `new_len - self.len()` slots of
    /// `self.spare_capacity_mut()` are initialized.
    #[inline]
    pub const unsafe fn set_len(&mut self, new_len: usize) {
        debug_assert!(new_len <= N);
        // The caller guarantees `new_len <= N` and that `buf[..new_len]` is initialized.
        self.len = new_len;
    }

    /// Drops the elements and sets the length to 0.
    ///
    /// # Safety-usable invariant
    ///
    /// Afterwards `self.len() == 0`.
    #[inline]
    pub fn clear(&mut self) {
        // `self.len` becomes 0, and `buf[..0]` is empty.
        let old_len = mem::replace(&mut self.len, 0);
        // SAFETY: `old_len <= N`.
        let initialized = unsafe { self.buf.get_unchecked_mut(..old_len) };
        // SAFETY: `initialized` is `buf[..old_len]`, which is initialized and owned by `self`.
        // `self.len` no longer counts it, so each element is dropped exactly once.
        unsafe { initialized.assume_init_drop() };
    }
}

impl<T, const N: usize> Default for BoundedVec<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T, const N: usize> Deref for BoundedVec<T, N> {
    type Target = [T];

    /// # Safety-usable invariant
    ///
    /// The returned slice is exactly the `self.len()` initialized slots `0..self.len()`, in order,
    /// so the element appended when the length was `i` is at index `i`.
    #[inline]
    fn deref(&self) -> &[T] {
        // SAFETY: `len <= N`.
        let initialized = unsafe { self.buf.get_unchecked(..self.len) };
        // SAFETY: `buf[..len]` is initialized.
        unsafe { initialized.assume_init_ref() }
    }
}

impl<T, const N: usize> DerefMut for BoundedVec<T, N> {
    #[inline]
    fn deref_mut(&mut self) -> &mut [T] {
        // SAFETY: `len <= N`.
        let initialized = unsafe { self.buf.get_unchecked_mut(..self.len) };
        // SAFETY: `buf[..len]` is initialized.
        unsafe { initialized.assume_init_mut() }
    }
}

impl<T: fmt::Debug, const N: usize> fmt::Debug for BoundedVec<T, N> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, formatter)
    }
}

impl<T, const N: usize> Drop for BoundedVec<T, N> {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;
    use core::sync::atomic::{AtomicUsize, Ordering};

    /// Counts its drops in the `Cell` it points to.
    struct DropCounter<'a>(&'a Cell<usize>);

    impl Drop for DropCounter<'_> {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }

    #[test]
    fn push_to_full() {
        let mut vec = BoundedVec::<u32, 3>::new();
        assert!(vec.is_empty());
        vec.push(1);
        vec.push(2);
        assert_eq!(vec.len(), 2);
        assert!(!vec.is_full());
        vec.push(3);
        assert!(vec.is_full());
        assert_eq!(*vec, [1, 2, 3]);
    }

    #[test]
    fn push_unchecked() {
        let mut vec = BoundedVec::<u32, 2>::new();
        // SAFETY: `vec` is empty and `N` is 2.
        unsafe { vec.push_unchecked(7) };
        // SAFETY: `vec` has one element and `N` is 2.
        unsafe { vec.push_unchecked(8) };
        assert_eq!(*vec, [7, 8]);
    }

    #[test]
    fn as_mut_slice() {
        let mut vec = BoundedVec::<u32, 4>::new();
        assert!(vec.deref_mut().is_empty());
        vec.push(1);
        vec.push(2);
        vec.push(3);
        vec.reverse();
        vec[0] = 4;
        assert_eq!(*vec, [4, 2, 1]);
    }

    #[test]
    fn spare_capacity_and_set_len() {
        let mut vec = BoundedVec::<u32, 4>::new();
        vec.push(1);
        let spare = vec.spare_capacity_mut();
        assert_eq!(spare.len(), 3);
        spare[0].write(2);
        spare[1].write(3);
        // SAFETY: `1 + 2 <= 4`, and the first two spare slots were just initialized.
        unsafe { vec.set_len(3) };
        assert_eq!(*vec, [1, 2, 3]);
        assert_eq!(vec.spare_capacity_mut().len(), 1);
    }

    #[test]
    fn clear_drops() {
        let drops = Cell::new(0);
        let mut vec = BoundedVec::<DropCounter<'_>, 3>::new();
        vec.push(DropCounter(&drops));
        vec.push(DropCounter(&drops));
        vec.clear();
        assert_eq!(drops.get(), 2);
        assert!(vec.is_empty());
        drop(vec);
        assert_eq!(drops.get(), 2);
    }

    #[test]
    fn drop_drops() {
        let drops = Cell::new(0);
        {
            let mut vec = BoundedVec::<DropCounter<'_>, 3>::new();
            vec.push(DropCounter(&drops));
            vec.push(DropCounter(&drops));
        }
        assert_eq!(drops.get(), 2);
    }

    /// Pushing to a full vector panics.
    #[test]
    #[should_panic(expected = "assertion failed: self.len < N")]
    fn full_push_assert() {
        let mut vec = BoundedVec::<u32, 2>::new();
        vec.push(1);
        vec.push(2);
        vec.push(3);
    }

    /// A zero-capacity vector is both empty and full, and has no slots.
    #[test]
    fn zero_capacity() {
        let mut vec = BoundedVec::<u32, 0>::new();
        assert!(vec.is_empty());
        assert!(vec.is_full());
        assert!(vec.spare_capacity_mut().is_empty());
        assert!(vec.deref().is_empty());
        vec.clear();
        assert!(vec.is_empty());
        assert!(vec.is_full());
    }

    /// Pushing to a zero-capacity vector panics.
    #[test]
    #[should_panic(expected = "assertion failed: self.len < N")]
    fn zero_capacity_push_assert() {
        let mut vec = BoundedVec::<u32, 0>::new();
        vec.push(1);
    }

    /// A vector of a zero-sized type counts its elements.
    #[test]
    fn zero_sized_type() {
        let mut vec = BoundedVec::<(), 3>::new();
        vec.push(());
        vec.push(());
        assert_eq!(vec.len(), 2);
        assert_eq!(vec.spare_capacity_mut().len(), 1);
        vec.push(());
        assert!(vec.is_full());
        assert_eq!(*vec, [(), (), ()]);
        assert!(vec.spare_capacity_mut().is_empty());
    }

    /// Elements of a zero-sized type with `Drop` are dropped once each.
    #[test]
    fn zero_sized_type_drops() {
        static DROPS: AtomicUsize = AtomicUsize::new(0);

        /// Counts its drops in `DROPS`.
        struct ZeroSizedDropCounter;

        impl Drop for ZeroSizedDropCounter {
            fn drop(&mut self) {
                DROPS.fetch_add(1, Ordering::Relaxed);
            }
        }

        assert_eq!(mem::size_of::<ZeroSizedDropCounter>(), 0);
        let mut vec = BoundedVec::<ZeroSizedDropCounter, 3>::new();
        vec.push(ZeroSizedDropCounter);
        vec.push(ZeroSizedDropCounter);
        vec.clear();
        assert_eq!(DROPS.load(Ordering::Relaxed), 2);
        vec.push(ZeroSizedDropCounter);
        drop(vec);
        assert_eq!(DROPS.load(Ordering::Relaxed), 3);
    }

    /// A full vector has no spare capacity.
    #[test]
    fn spare_capacity_when_full() {
        let mut vec = BoundedVec::<u32, 2>::new();
        vec.push(1);
        vec.push(2);
        assert!(vec.is_full());
        assert!(vec.spare_capacity_mut().is_empty());
        assert_eq!(*vec, [1, 2]);
    }

    /// Shrinking with `set_len` leaks the removed elements into the spare capacity.
    #[test]
    fn set_len_shrink_leaks() {
        let drops = Cell::new(0);
        let mut vec = BoundedVec::<DropCounter<'_>, 3>::new();
        vec.push(DropCounter(&drops));
        vec.push(DropCounter(&drops));
        vec.push(DropCounter(&drops));
        // SAFETY: `1 <= N`, which is 3. The length is 3, so 1 does not grow it and no spare slot
        // needs to be initialized.
        unsafe { vec.set_len(1) };
        assert_eq!(vec.len(), 1);
        assert_eq!(drops.get(), 0);
        let spare = vec.spare_capacity_mut();
        assert_eq!(spare.len(), 2);
        // SAFETY: `set_len(1)` shrank the length from 3, so the first two spare slots hold the
        // two leaked elements and are initialized. `vec` no longer counts the first one, and it
        // is read only here, so it is dropped once.
        let first = unsafe { spare[0].assume_init_read() };
        // SAFETY: The second spare slot holds the second leaked element and is initialized.
        // `vec` no longer counts it, and it is read only here, so it is dropped once.
        let second = unsafe { spare[1].assume_init_read() };
        drop(first);
        drop(second);
        assert_eq!(drops.get(), 2);
        drop(vec);
        assert_eq!(drops.get(), 3);
    }

    /// Clearing an empty vector drops nothing.
    #[test]
    fn clear_empty() {
        let drops = Cell::new(0);
        let mut vec = BoundedVec::<DropCounter<'_>, 3>::new();
        vec.clear();
        assert!(vec.is_empty());
        assert_eq!(drops.get(), 0);
    }

    /// A cleared vector can be filled again.
    #[test]
    fn push_clear_push() {
        let mut vec = BoundedVec::<u32, 2>::new();
        vec.push(1);
        vec.push(2);
        vec.clear();
        assert_eq!(vec.spare_capacity_mut().len(), 2);
        vec.push(3);
        vec.push(4);
        assert!(vec.is_full());
        assert_eq!(*vec, [3, 4]);
    }

    /// `Default` makes an empty vector.
    #[test]
    fn default() {
        let vec = BoundedVec::<u32, 2>::default();
        assert!(vec.is_empty());
        assert!(!vec.is_full());
    }

    /// `Debug` formats the elements as a slice.
    #[test]
    fn debug() {
        extern crate alloc;
        let mut vec = BoundedVec::<u32, 3>::new();
        assert_eq!(alloc::format!("{:?}", vec), "[]");
        vec.push(1);
        vec.push(2);
        assert_eq!(alloc::format!("{:?}", vec), "[1, 2]");
    }

    /// `new` and `push` can be evaluated at compile time.
    #[test]
    fn const_evaluation() {
        const VEC: BoundedVec<u32, 3> = {
            let mut vec = BoundedVec::new();
            vec.push(1);
            vec.push(2);
            vec
        };
        let vec = VEC;
        assert_eq!(vec.len(), 2);
        assert_eq!(*vec, [1, 2]);
    }
}
