// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use ksync::{ExclusiveLockPolicy, KCell, KMutex, RawLock, guarded, lock};
use pin_init::{PinInit, pin_init};

use crate::NameArray;

/// A fixed-size, thread-safe name buffer with automatic truncation and null-termination.
///
/// Names include the trailing null byte as part of their `SIZE`-sized buffer.
/// Constructors and setters automatically truncate inputs to `SIZE - 1` bytes to ensure
/// the string is always null-terminated.
///
/// Corresponds to `fbl::Name<Size>` in C++.
///
/// `L` is the raw lock type protecting the name. The C++ `fbl::Name` uses a `SpinLock`, so the
/// kernel supplies its `TrackedSpinlock` (which is not visible to this crate).
#[guarded]
#[repr(C)]
pub struct Name<const SIZE: usize, L: RawLock> {
    #[mutex]
    lock: KMutex<L>,
    #[guarded_by(lock)]
    name: NameArray<SIZE>,
}

impl<const SIZE: usize, L: RawLock> Name<SIZE, L>
where
    // `L` must be a lock which takes no acquisition arguments.
    L::DefaultPolicy: ExclusiveLockPolicy<L, AcquireArgs = ()>,
{
    /// Asserts that `SIZE >= 1` at compile time.
    const CHECK_SIZE: () = assert!(SIZE >= 1, "Names must have SIZE >= 1");

    /// Creates a `PinInit` initializer for `Name` initialized to an empty string.
    ///
    /// Initializes storage directly in-place without stack copies.
    pub fn init() -> impl PinInit<Self, core::convert::Infallible> {
        let () = Self::CHECK_SIZE;
        pin_init!(Self {
            lock <- KMutex::init(),
            name: KCell::new(NameArray::EMPTY),
        })
    }

    /// Returns the length of the string (excluding the null terminator).
    pub fn len(&self) -> usize {
        lock!(let guard = self.lock_lock());
        guard.fields().name.as_bytes().len()
    }

    /// Returns true if the string is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Copies the name out into `out_name`.
    ///
    /// `out_name` is zeroed first. If `out_name` is non-empty, up to
    /// `min(out_name.len() - 1, SIZE - 1)` characters are copied up to the first null byte.
    /// If `out_name` is empty, no data is written.
    pub fn get(&self, out_name: &mut [u8]) {
        out_name.fill(0);
        let Some((_nul, dst)) = out_name.split_last_mut() else {
            return;
        };
        lock!(let guard = self.lock_lock());
        let name = guard.fields().name.as_bytes();
        let copy_len = dst.len().min(name.len());
        dst[..copy_len].copy_from_slice(&name[..copy_len]);
    }

    /// Resets the `Name` to the given data under lock.
    ///
    /// Any characters after the first null byte are ignored. If `name` is longer than
    /// `SIZE - 1`, it will be truncated to ensure null-termination. The remainder of the
    /// internal buffer is filled with null bytes.
    pub fn set(&self, name: &[u8]) {
        lock!(let guard = self.lock_lock());
        guard.fields_mut().name.set(name);
    }

    /// Resets the `Name` to the given string slice under lock.
    pub fn set_str(&self, name: &str) {
        self.set(name.as_bytes())
    }

    /// Copies the internal name into a newly stack-allocated buffer of size `SIZE`.
    pub fn copy_name(&self) -> NameArray<SIZE> {
        lock!(let guard = self.lock_lock());
        *guard.fields().name
    }

    /// Copies the contents of `other` into `self`.
    pub fn copy_from(&self, other: &Self) {
        if !core::ptr::eq(self, other) {
            let name = other.copy_name();
            lock!(let guard = self.lock_lock());
            *guard.fields_mut().name = name;
        }
    }
}

impl<const SIZE: usize, L: RawLock> core::fmt::Debug for Name<SIZE, L>
where
    L::DefaultPolicy: ExclusiveLockPolicy<L, AcquireArgs = ()>,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let name = self.copy_name();
        f.debug_tuple("Name").field(&zr::from_utf8_lossy(name.as_bytes())).finish()
    }
}
