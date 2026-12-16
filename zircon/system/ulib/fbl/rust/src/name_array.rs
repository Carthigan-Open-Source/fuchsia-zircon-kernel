// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use core::ffi::{c_char, c_int};
use core::fmt;
use core::str::Utf8Error;

use kprint::backend::{AsKPrintCString, AsKPrintStr};

/// A NUL-terminated name in an `N`-byte array, such as a `ZX_MAX_NAME_LEN` object name. Every
/// byte after the first NUL is NUL.
///
/// A `NameArray` has the layout of `[u8; N]`, for names stored in place or shared with C.
///
/// Comparison and hashing use all `N` bytes. Because every byte after the name is NUL, names
/// order as their bytes do.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NameArray<const N: usize> {
    /// # Safety
    ///
    /// `bytes[N - 1]` is 0, and every byte after the first NUL is NUL.
    bytes: [u8; N],
}

impl<const N: usize> NameArray<N> {
    /// The empty name.
    pub const EMPTY: Self = {
        assert!(N > 0, "N must be non-zero");
        // Every byte is 0.
        Self { bytes: [0; N] }
    };

    /// Copies `bytes` up to its first NUL, truncated to `N - 1` bytes.
    pub const fn from_bytes(bytes: &[u8]) -> Self {
        let mut name = Self::EMPTY;
        name.copy_prefix(0, bytes);
        name
    }

    /// Copies `prefix` and then `bytes`, each up to its first NUL, truncated to `N - 1` bytes in
    /// all.
    pub const fn from_concat(prefix: &[u8], bytes: &[u8]) -> Self {
        let mut name = Self::EMPTY;
        let len = name.copy_prefix(0, prefix);
        name.copy_prefix(len, bytes);
        name
    }

    /// Creates a name from the `N` bytes that `fill` writes, up to the first NUL and at most
    /// `N - 1` bytes.
    pub fn from_fill(fill: impl FnOnce(&mut [u8; N])) -> Self {
        /// Zeroes every byte from the first NUL in the first `N - 1` bytes on, or the last byte
        /// if there is none.
        ///
        /// This is out of line so that each `from_fill` closure doesn't get its own copy.
        #[inline(never)]
        fn truncate_after_nul<const N: usize>(bytes: &mut [u8; N]) {
            let len = bytes[..N - 1].iter().position(|&b| b == 0).unwrap_or(N - 1);
            bytes[len..].fill(0);
        }

        let mut bytes = Self::EMPTY.bytes;
        fill(&mut bytes);
        truncate_after_nul(&mut bytes);
        // `bytes[N - 1]` is 0, and every byte from the first NUL on is 0.
        Self { bytes }
    }

    /// Borrows `bytes` as a name.
    ///
    /// `N` must be non-zero.
    ///
    /// # Safety
    ///
    /// The caller must ensure that `bytes[N - 1]` is 0 and every byte after the first NUL is NUL.
    pub const unsafe fn from_array_ref(bytes: &[u8; N]) -> &Self {
        const {
            assert!(N > 0, "N must be non-zero");
        }
        // SAFETY: `NameArray<N>` is `#[repr(transparent)]` over `[u8; N]`. `bytes` is a shared
        // reference to `[u8; N]`, so it is non-null, aligned, dereferenceable for `N` initialized
        // bytes in one allocation, and immutable for the returned lifetime, and the caller
        // upholds the field's NUL-padding invariant.
        unsafe { &*core::ptr::from_ref(bytes).cast::<Self>() }
    }

    /// Formats `args` into a name, truncated to `N - 1` bytes. A NUL ends the name: nothing
    /// after it is written.
    #[inline(never)]
    pub fn from_fmt(args: fmt::Arguments<'_>) -> Self {
        let mut name = Self::EMPTY;
        let mut writer = NameWriter { bytes: &mut name.bytes[..N - 1], ended: false };
        let _ = fmt::write(&mut writer, args);
        name
    }

    /// Replaces the name with `bytes` up to its first NUL, truncated to `N - 1` bytes.
    pub const fn set(&mut self, bytes: &[u8]) {
        // Every byte is 0.
        self.bytes = [0; N];
        self.copy_prefix(0, bytes);
    }

    /// Copies `bytes` up to its first NUL, starting at `offset` and truncated to `N - 1` total
    /// bytes, into a name whose bytes from `offset` on are all 0. Returns the new length.
    #[inline(always)]
    const fn copy_prefix(&mut self, mut offset: usize, bytes: &[u8]) -> usize {
        let mut i = 0;
        while i < bytes.len() && offset < N - 1 && bytes[i] != 0 {
            // `offset < N - 1` and `bytes[i]` is not NUL, and the bytes before `offset` are not
            // NUL, so `self.bytes[N - 1]` and every byte after the first NUL stay 0.
            self.bytes[offset] = bytes[i];
            offset += 1;
            i += 1;
        }
        offset
    }

    /// Returns the name up to its NUL terminator.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.bytes.iter().position(|&b| b == 0).unwrap_or(N)]
    }

    /// Returns the name as a UTF-8 string slice, or an error if it is not valid UTF-8.
    pub fn as_str(&self) -> Result<&str, Utf8Error> {
        core::str::from_utf8(self.as_bytes())
    }

    /// Returns a pointer to the NUL-terminated name.
    pub fn as_ptr(&self) -> *const c_char {
        self.bytes.as_ptr().cast()
    }

    /// Borrows the underlying array, with every byte after the name zeroed.
    pub const fn as_array(&self) -> &[u8; N] {
        &self.bytes
    }

    /// Returns the name truncated to `M - 1` bytes.
    pub const fn truncated<const M: usize>(&self) -> NameArray<M> {
        let mut name = NameArray::<M>::EMPTY;
        // `self.bytes` has only NULs after its first NUL, so this copies the name, truncated to
        // `M - 1` bytes, into a name that is all 0.
        name.copy_prefix(0, &self.bytes);
        name
    }

    /// Returns the array, with every byte after the name zeroed.
    pub const fn into_array(self) -> [u8; N] {
        self.bytes
    }
}

impl<const N: usize> Default for NameArray<N> {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl<const N: usize> fmt::Display for NameArray<N> {
    /// Prints the name, with invalid UTF-8 replaced as by `zr::from_utf8_lossy`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&zr::from_utf8_lossy(self.as_bytes()), f)
    }
}

impl<const N: usize> fmt::Debug for NameArray<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("NameArray").field(&zr::from_utf8_lossy(self.as_bytes())).finish()
    }
}

/// Formats into a [`NameArray`] for [`NameArray::from_fmt`].
struct NameWriter<'a> {
    bytes: &'a mut [u8],
    /// Whether a NUL has been written.
    ended: bool,
}

impl fmt::Write for NameWriter<'_> {
    #[inline(never)]
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if self.ended {
            return Ok(());
        }
        let bytes = s.as_bytes();
        let bytes = &bytes[..bytes.len().min(self.bytes.len())];
        let nul = bytes.iter().position(|&b| b == 0);
        let len = nul.unwrap_or(bytes.len());
        // `len <= self.bytes.len()`, the copied bytes are not NUL and follow the non-NUL prefix,
        // and nothing is written after a NUL, so `rest` and the caller's trailing NUL stay 0.
        let (dst, rest) = core::mem::take(&mut self.bytes).split_at_mut(len);
        dst.copy_from_slice(&bytes[..len]);
        self.bytes = rest;
        self.ended = nul.is_some();
        Ok(())
    }
}

impl<const N: usize> AsKPrintStr for NameArray<N> {
    #[inline(always)]
    fn kprint_len(&self) -> c_int {
        self.as_bytes().len() as c_int
    }
    #[inline(always)]
    fn kprint_ptr(&self) -> *const c_char {
        self.as_ptr()
    }
}

impl<const N: usize> AsKPrintStr for &NameArray<N> {
    #[inline(always)]
    fn kprint_len(&self) -> c_int {
        self.as_bytes().len() as c_int
    }
    #[inline(always)]
    fn kprint_ptr(&self) -> *const c_char {
        self.as_ptr()
    }
}

impl<const N: usize> AsKPrintCString for NameArray<N> {
    #[inline(always)]
    fn as_c_ptr(&self) -> *const c_char {
        self.as_ptr()
    }
}

impl<const N: usize> AsKPrintCString for &NameArray<N> {
    #[inline(always)]
    fn as_c_ptr(&self) -> *const c_char {
        self.as_ptr()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    extern crate alloc;

    use alloc::format;
    use core::ffi::CStr;

    #[test]
    fn empty_and_default() {
        assert_eq!(NameArray::<8>::EMPTY.as_bytes(), b"");
        assert_eq!(NameArray::<8>::EMPTY.into_array(), [0; 8]);
        assert_eq!(NameArray::<8>::default(), NameArray::EMPTY);
    }

    #[test]
    fn zero_payload() {
        let mut name = NameArray::<1>::from_bytes(b"abc");
        assert_eq!(name.as_bytes(), b"");
        assert_eq!(name.into_array(), [0]);
        name.set(b"x");
        assert_eq!(name, NameArray::EMPTY);
        assert_eq!(NameArray::<1>::from_fill(|buf| buf.fill(b'x')), NameArray::EMPTY);
        assert_eq!(NameArray::<1>::from_fmt(format_args!("x")), NameArray::EMPTY);
    }

    #[test]
    fn from_bytes_stops_at_nul() {
        let name = NameArray::<8>::from_bytes(b"ab\0cd");
        assert_eq!(name.as_bytes(), b"ab");
        assert_eq!(name.into_array(), *b"ab\0\0\0\0\0\0");
    }

    #[test]
    fn from_bytes_truncates() {
        let name = NameArray::<4>::from_bytes(b"abcdef");
        assert_eq!(name.as_bytes(), b"abc");
        assert_eq!(name.into_array(), *b"abc\0");
    }

    #[test]
    fn set_zeroes_the_tail() {
        let mut name = NameArray::<8>::from_bytes(b"abcdef");
        name.set(b"xy");
        assert_eq!(name, NameArray::from_bytes(b"xy"));
        assert_eq!(name.into_array(), *b"xy\0\0\0\0\0\0");
    }

    #[test]
    fn set_stops_at_interior_nul() {
        let mut name = NameArray::<8>::from_bytes(b"abcdef");
        name.set(b"x\0yz");
        assert_eq!(name, NameArray::from_bytes(b"x"));
        assert_eq!(name.into_array(), *b"x\0\0\0\0\0\0\0");
    }

    #[test]
    fn set_truncates() {
        let mut name = NameArray::<4>::EMPTY;
        name.set(b"abcdef");
        assert_eq!(name, NameArray::from_bytes(b"abc"));
        assert_eq!(name.into_array(), *b"abc\0");
    }

    #[test]
    fn as_str() {
        assert_eq!(NameArray::<8>::from_bytes(b"abc").as_str(), Ok("abc"));
        assert!(NameArray::<8>::from_bytes(b"a\xffb").as_str().is_err());
        let name = NameArray::<4>::from_bytes("abé".as_bytes());
        assert_eq!(name.as_bytes(), b"ab\xc3");
        assert!(name.as_str().is_err());
    }

    #[test]
    fn display_and_debug() {
        let name = NameArray::<8>::from_bytes(b"abc");
        assert_eq!(format!("{name}"), "abc");
        assert_eq!(format!("{name:?}"), "NameArray(\"abc\")");
        assert_eq!(format!("{:?}", NameArray::<8>::EMPTY), "NameArray(\"\")");
        let name = NameArray::<8>::from_bytes(b"a\xffb");
        assert_eq!(format!("{name}"), "a\u{FFFD}b");
        assert_eq!(format!("{name:?}"), "NameArray(\"a\u{FFFD}b\")");
        let name = NameArray::<8>::from_bytes(b"a\n\"b)");
        assert_eq!(format!("{name:?}"), "NameArray(\"a\\n\\\"b)\")");
    }

    #[test]
    fn as_ptr_is_nul_terminated() {
        let name = NameArray::<4>::from_bytes(b"abcdef");
        // SAFETY: `as_ptr` points to `name`'s 4 bytes, of which the last is NUL, and `name` is
        // live and unchanged while the `CStr` is used.
        let c_str = unsafe { CStr::from_ptr(name.as_ptr()) };
        assert_eq!(c_str.to_bytes(), b"abc");
    }

    #[test]
    fn kprint() {
        let name = NameArray::<8>::from_bytes(b"abc");
        assert_eq!(AsKPrintStr::kprint_len(&name), 3);
        assert_eq!(AsKPrintStr::kprint_ptr(&name), name.as_ptr());
        assert_eq!(AsKPrintCString::as_c_ptr(&name), name.as_ptr());
        let name_ref = &name;
        assert_eq!(AsKPrintStr::kprint_len(&name_ref), 3);
        assert_eq!(AsKPrintStr::kprint_ptr(&name_ref), name.as_ptr());
        assert_eq!(AsKPrintCString::as_c_ptr(&name_ref), name.as_ptr());
    }

    #[test]
    fn from_fill_zeroes_after_nul() {
        let name = NameArray::<8>::from_fill(|buf| buf.copy_from_slice(b"ab\0cdefg"));
        assert_eq!(name.as_bytes(), b"ab");
        assert_eq!(name.into_array(), *b"ab\0\0\0\0\0\0");
    }

    #[test]
    fn from_fill_without_nul() {
        let name = NameArray::<4>::from_fill(|buf| buf.fill(b'x'));
        assert_eq!(name.as_bytes(), b"xxx");
        assert_eq!(name.into_array(), *b"xxx\0");
    }

    #[test]
    fn from_fmt_truncates() {
        let name = NameArray::<8>::from_fmt(format_args!("{}{}", "abcde", "fghij"));
        assert_eq!(name.as_bytes(), b"abcdefg");
        assert_eq!(name.into_array(), *b"abcdefg\0");
    }

    #[test]
    fn from_fmt_stops_at_nul() {
        let name = NameArray::<8>::from_fmt(format_args!("{}{}", "a\0b", "c"));
        assert_eq!(name.as_bytes(), b"a");
        assert_eq!(name.into_array(), *b"a\0\0\0\0\0\0\0");
    }
}
