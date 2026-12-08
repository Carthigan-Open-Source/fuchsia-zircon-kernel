// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! UEFI UTF-8 / UCS-2 string representation and conversions.

#[derive(Clone, Copy, PartialEq, Eq)]
enum Endianness {
    Host,
    Invert,
}

#[inline]
const fn read_code_unit(val: u16, endianness: Endianness) -> u16 {
    match endianness {
        Endianness::Host => val,
        Endianness::Invert => val.swap_bytes(),
    }
}

#[inline]
const fn is_high_surrogate(val: u16) -> bool {
    (val >= 0xD800) && (val <= 0xDBFF)
}

#[inline]
const fn is_low_surrogate(val: u16) -> bool {
    (val >= 0xDC00) && (val <= 0xDFFF)
}

const MAX_UNICODE_CODE_POINT: u32 = 0x10FFFF;
const SUPPLEMENTARY_PLANE_START: u32 = 0x10000;
const UNICODE_REPLACEMENT_CHAR: u32 = 0xFFFD;

/// If there is space to do so, encodes `code_point` as UTF-8 into `tgt` at `offset`.
/// Always returns the number of UTF-8 bytes required (`1..=4`).
///
/// Code points above `U+10FFFF` are replaced with `U+FFFD` (3 bytes).
#[inline]
fn encode_utf8_code_point(mut code_point: u32, tgt: Option<&mut [u8]>, offset: usize) -> usize {
    // If this codepoint is illegal (for whatever reason), replace it with the
    // Unicode replacement character instead.
    if code_point > MAX_UNICODE_CODE_POINT {
        code_point = UNICODE_REPLACEMENT_CHAR;
    }

    if code_point < 0x80 {
        if let Some(tgt) = tgt
            && tgt.len() > offset
            && (tgt.len() - offset) >= 1
        {
            tgt[offset] = code_point as u8;
        }
        return 1;
    } else if code_point < 0x800 {
        if let Some(tgt) = tgt
            && tgt.len() > offset
            && (tgt.len() - offset) >= 2
        {
            tgt[offset] = (0xC0 | (code_point >> 6)) as u8;
            tgt[offset + 1] = (0x80 | (code_point & 0x3F)) as u8;
        }
        return 2;
    } else if code_point < 0x10000 {
        if let Some(tgt) = tgt
            && tgt.len() > offset
            && (tgt.len() - offset) >= 3
        {
            tgt[offset] = (0xE0 | (code_point >> 12)) as u8;
            tgt[offset + 1] = (0x80 | ((code_point >> 6) & 0x3F)) as u8;
            tgt[offset + 2] = (0x80 | (code_point & 0x3F)) as u8;
        }
        return 3;
    }

    debug_assert!(code_point <= MAX_UNICODE_CODE_POINT);
    if let Some(tgt) = tgt
        && tgt.len() > offset
        && (tgt.len() - offset) >= 4
    {
        tgt[offset] = (0xF0 | (code_point >> 18)) as u8;
        tgt[offset + 1] = (0x80 | ((code_point >> 12) & 0x3F)) as u8;
        tgt[offset + 2] = (0x80 | ((code_point >> 6) & 0x3F)) as u8;
        tgt[offset + 3] = (0x80 | (code_point & 0x3F)) as u8;
    }
    4
}

fn utf16_to_utf8_with_endian(
    src: &[u16],
    mut dst: Option<&mut [u8]>,
    endianness: Endianness,
) -> usize {
    let mut rd = 0;
    let mut wr = 0;

    // Process all of our source characters. Even if we run out of space in our
    // destination, we need to compute the space that we would have needed.
    while rd < src.len() {
        let mut code_unit = read_code_unit(src[rd], endianness);
        rd += 1;
        let code_point: u32;

        // If this is a high surrogate, go looking for its low surrogate pair.
        if is_high_surrogate(code_unit) {
            let high = code_unit;

            // Fetch the next code unit, if any, and then attempt to pair it up
            // with this high surrogate.
            code_unit = if rd < src.len() { read_code_unit(src[rd], endianness) } else { 0 };

            // If the next code unit we peeked at is a low surrogate, then
            // combine high and low to form the code point and then encode that.
            // Otherwise, the high surrogate is unpaired and replaced with U+FFFD.
            if is_low_surrogate(code_unit) {
                const SHIFT: u32 = 10;
                const MASK: u32 = (1 << SHIFT) - 1;
                code_point = (((code_unit as u32) & MASK) | (((high as u32) & MASK) << SHIFT))
                    + SUPPLEMENTARY_PLANE_START;
                rd += 1;
            } else {
                code_point = UNICODE_REPLACEMENT_CHAR;
            }
        } else if is_low_surrogate(code_unit) {
            code_point = UNICODE_REPLACEMENT_CHAR;
        } else {
            code_point = code_unit as u32;
        }

        wr += encode_utf8_code_point(code_point, dst.as_deref_mut(), wr);
    }

    wr
}

/// Converts a UTF-16 slice to UTF-8 using BOM-based endianness detection (defaulting to host
/// endianness when no BOM is present).
///
/// Embedded NUL code units within the source are preserved and encoded. *No* NUL terminator is
/// appended to `dst`.
fn utf16_to_utf8(src: &[u16], dst: Option<&mut [u8]>) -> usize {
    // Handle the special case of an empty source string.
    if src.is_empty() {
        return 0;
    }

    // Deal with endian detection.
    const HOST_BOM: u16 = 0xFEFF;
    const INVERT_BOM: u16 = 0xFFFE;
    let bom = src[0];
    let bom_detected = (bom == HOST_BOM) || (bom == INVERT_BOM);
    let detected =
        if bom_detected && (bom == INVERT_BOM) { Endianness::Invert } else { Endianness::Host };

    utf16_to_utf8_with_endian(src, dst, detected)
}

/// If there is space to do so, encodes `code_point` as UTF-16 into `tgt` at `offset`.
/// Returns the number of 16-bit code units required: `1`, or `0` if `code_point > U+10FFFF`.
///
/// Code points above `U+FFFF` are currently truncated to 16 bits instead of being encoded as a
/// surrogate pair.
#[inline]
fn encode_utf16_code_point(code_point: u32, tgt: Option<&mut [u16]>, offset: usize) -> usize {
    if code_point > MAX_UNICODE_CODE_POINT {
        return 0;
    }

    // TODO(https://fxbug.dev/592193132): Encode code points above U+FFFF as UTF-16 surrogate pairs
    // instead of truncating; matches the existing limitation in utf_conversion.cc.
    if let Some(tgt) = tgt
        && tgt.len() > offset
    {
        tgt[offset] = code_point as u16;
    }
    1
}

/// Converts UTF-8 bytes to UTF-16 code units, returning the number of 16-bit units required.
///
/// Only ASCII input converts accurately for now; each byte is currently zero-extended as a
/// separate 16-bit code unit.
fn utf8_to_utf16(src: &[u8], mut dst: Option<&mut [u16]>) -> usize {
    let mut rd = 0;
    let mut wr = 0;

    while rd < src.len() {
        let code_point = src[rd] as u32;
        rd += 1;

        // TODO(https://fxbug.dev/592192935): Decode multibyte UTF-8 sequences instead of treating
        // each byte as a code point; matches the existing limitation in utf_conversion.cc.
        wr += encode_utf16_code_point(code_point, dst.as_deref_mut(), wr);
    }

    wr
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Term {
    Omit,
    Add,
}

/// Converts between UTF-8 and UTF-16 while allocating an appropriately-sized vector.
///
/// If `term` is set to `Term::Add`, this allocates an additional terminator character when
/// resizing the destination vector so the caller doesn't need to reallocate again.
fn convert_to_utf16(source: &[u8], dest: &mut fbl::Vector<u16>, term: Term) -> bool {
    // Dry-run convert to get required length for dest buffer.
    let dest_length = utf8_to_utf16(source, None);

    // Resize the dest buffer and convert again.
    let total_len = match term {
        Term::Omit => dest_length,
        Term::Add => dest_length + 1,
    };
    if dest.resize_with_default(total_len).is_err() {
        *dest = fbl::Vector::new();
        return false;
    }
    if term == Term::Add {
        dest[dest_length] = 0;
    }
    let written = utf8_to_utf16(source, Some(&mut dest[..dest_length]));
    debug_assert_eq!(written, dest_length);
    true
}

/// Converts between UTF-16 and UTF-8 while allocating an appropriately-sized vector.
///
/// If `term` is set to `Term::Add`, this allocates an additional terminator character when
/// resizing the destination vector so the caller doesn't need to reallocate again.
fn convert_to_utf8(source: &[u16], dest: &mut fbl::Vector<u8>, term: Term) -> bool {
    // Dry-run convert to get required length for dest buffer.
    let dest_length = utf16_to_utf8(source, None);

    // Resize the dest buffer and convert again.
    let total_len = match term {
        Term::Omit => dest_length,
        Term::Add => dest_length + 1,
    };
    if dest.resize_with_default(total_len).is_err() {
        *dest = fbl::Vector::new();
        return false;
    }
    if term == Term::Add {
        dest[dest_length] = 0;
    }
    let written = utf16_to_utf8(source, Some(&mut dest[..dest_length]));
    debug_assert_eq!(written, dest_length);
    true
}

/// Wraps `convert_to_utf16()`, but on failure, frees and resets both vectors to empty.
fn convert_or_erase_to_utf16(source: &mut fbl::Vector<u8>, dest: &mut fbl::Vector<u16>) {
    if !convert_to_utf16(source, dest, Term::Omit) {
        *source = fbl::Vector::new();
        *dest = fbl::Vector::new();
    }
}

/// Wraps `convert_to_utf8()`, but on failure, frees and resets both vectors to empty.
fn convert_or_erase_to_utf8(source: &mut fbl::Vector<u16>, dest: &mut fbl::Vector<u8>) {
    if !convert_to_utf8(source, dest, Term::Omit) {
        *source = fbl::Vector::new();
        *dest = fbl::Vector::new();
    }
}

/// UEFI string type holding paired NUL-terminated UTF-8 and UCS-2 buffers.
///
/// UEFI uses UCS-2 (a subset of UTF-16) as its string representation, while most Rust code uses
/// UTF-8. Unlike `alloc::string::String` or `str`, this type uses fallible allocation
/// (`fbl::Vector`) and keeps a NUL-terminated UCS-2 copy alongside the UTF-8 copy.
///
/// This struct stores both the UTF-8 and UCS-2 representation of the string on the heap, so
/// avoid it unless both formats are needed. There is no support for borrowing either format as a
/// view, so constructing one from a literal allocates heap memory.
///
/// Note: UTF-16-to-UTF-8 conversion handles full UTF-16 surrogate pairs rather than strict UCS-2,
/// and UTF-8-to-UTF-16 conversion currently supports only ASCII input accurately (non-ASCII bytes
/// are zero-extended one byte per 16-bit code unit).
pub struct EfiString {
    utf8: fbl::Vector<u8>,
    ucs2: fbl::Vector<u16>,
}

impl EfiString {
    /// Constructs an empty valid `EfiString` (`""`).
    ///
    /// Users should check `is_valid()` after construction to ensure the conversion was successful.
    /// On failure both representations will be erased (i.e. it will not have one valid format and
    /// the other invalid).
    pub fn new() -> Self {
        Self::from_utf8(b"")
    }

    /// Constructs an `EfiString` from an unterminated UTF-8 byte slice or string slice.
    ///
    /// Constructors taking slices expect unterminated input; a NUL terminator is always appended
    /// to the internal storage.
    ///
    /// Only ASCII input converts accurately to UTF-16 for now; non-ASCII bytes are zero-extended
    /// one byte per 16-bit code unit.
    pub fn from_utf8(contents: impl AsRef<[u8]>) -> Self {
        let contents = contents.as_ref();
        let mut utf8 = fbl::Vector::new();
        let mut ucs2 = fbl::Vector::new();

        // Copy locally first so we can append the null terminator.
        if utf8.resize_with_default(contents.len() + 1).is_ok() {
            utf8[..contents.len()].copy_from_slice(contents);
            utf8[contents.len()] = b'\0';

            convert_or_erase_to_utf16(&mut utf8, &mut ucs2);
        }

        Self { utf8, ucs2 }
    }

    /// Constructs an `EfiString` from an unterminated UTF-16 slice.
    ///
    /// Constructors taking slices expect unterminated input; a NUL terminator is always appended
    /// to the internal storage.
    pub fn from_utf16(contents: &[u16]) -> Self {
        let mut utf8 = fbl::Vector::new();
        let mut ucs2 = fbl::Vector::new();

        if ucs2.resize_with_default(contents.len() + 1).is_ok() {
            ucs2[..contents.len()].copy_from_slice(contents);
            ucs2[contents.len()] = 0;

            convert_or_erase_to_utf8(&mut ucs2, &mut utf8);
        }

        Self { utf8, ucs2 }
    }

    /// Returns an invalid `EfiString` with both backing vectors empty (zero heap allocation).
    const fn invalid() -> Self {
        Self { utf8: fbl::Vector::new(), ucs2: fbl::Vector::new() }
    }

    /// Constructs an `EfiString` by taking ownership of a NUL-terminated UTF-8 `fbl::Vector<u8>`.
    ///
    /// Expects terminated input and does *not* append a terminator internally. If `contents` is
    /// empty or does not end with `0`, it is dropped and an invalid `EfiString`
    /// (`is_valid() == false`) is returned.
    ///
    /// Only ASCII input converts accurately to UTF-16 for now; non-ASCII bytes are zero-extended
    /// one byte per 16-bit code unit.
    pub fn from_utf8_vector(mut contents: fbl::Vector<u8>) -> Self {
        if contents.last() != Some(&0) {
            return Self::invalid();
        }
        let mut ucs2 = fbl::Vector::new();
        convert_or_erase_to_utf16(&mut contents, &mut ucs2);
        Self { utf8: contents, ucs2 }
    }

    /// Constructs an `EfiString` by taking ownership of a NUL-terminated UCS-2 `fbl::Vector<u16>`.
    ///
    /// Expects terminated input and does *not* append a terminator internally. If `contents` is
    /// empty or does not end with `0`, it is dropped and an invalid `EfiString`
    /// (`is_valid() == false`) is returned.
    pub fn from_utf16_vector(mut contents: fbl::Vector<u16>) -> Self {
        if contents.last() != Some(&0) {
            return Self::invalid();
        }
        let mut utf8 = fbl::Vector::new();
        convert_or_erase_to_utf8(&mut contents, &mut utf8);
        Self { utf8, ucs2: contents }
    }

    /// Fallibly deep-copies this `EfiString`, returning `None` if memory allocation fails.
    ///
    /// Cloning an invalid `EfiString` does not allocate and returns `Some` invalid `EfiString`.
    pub fn try_clone(&self) -> Option<Self> {
        if !self.is_valid() {
            return Some(Self::invalid());
        }
        let utf8 = fbl::Vector::try_from_iter(self.utf8.iter().copied()).ok()?;
        let ucs2 = fbl::Vector::try_from_iter(self.ucs2.iter().copied()).ok()?;
        Some(Self { utf8, ucs2 })
    }

    /// Returns true if the string is valid in both UTF-8 and UCS-2.
    pub fn is_valid(&self) -> bool {
        !self.utf8.is_empty() && !self.ucs2.is_empty()
    }

    /// Conversion to a UTF-8 byte slice (excluding any trailing NUL terminator).
    ///
    /// For C FFI callers requiring a NUL-terminated buffer whose provenance includes the trailing
    /// NUL byte, use [`EfiString::as_c_str`] (and [`core::ffi::CStr::as_ptr`] if a raw pointer is
    /// needed) instead.
    ///
    /// If `is_valid()` is false, the returned slice will be 0-length.
    pub fn as_bytes(&self) -> &[u8] {
        if self.is_valid() { &self.utf8[..self.utf8.len() - 1] } else { &[] }
    }

    /// Conversion to a UTF-8 `&str` if the contents are valid UTF-8.
    pub fn as_str(&self) -> Option<&str> {
        core::str::from_utf8(self.as_bytes()).ok()
    }

    /// Conversion to a UTF-16 / UCS-2 slice (excluding any trailing NUL terminator).
    ///
    /// If `is_valid()` is false, the returned slice will be 0-length.
    pub fn as_utf16(&self) -> &[u16] {
        if self.is_valid() { &self.ucs2[..self.ucs2.len() - 1] } else { &[] }
    }

    /// Returns the UTF-8 contents up to the first NUL byte as a [`core::ffi::CStr`], or `None`
    /// if the string is invalid.
    ///
    /// Note that if the string contains embedded NUL bytes, the returned [`core::ffi::CStr`] stops
    /// at the first NUL byte; use [`EfiString::as_bytes`] or [`EfiString::as_str`] to access the
    /// full slice including embedded NULs.
    pub fn as_c_str(&self) -> Option<&core::ffi::CStr> {
        if !self.is_valid() {
            return None;
        }
        core::ffi::CStr::from_bytes_until_nul(&self.utf8).ok()
    }

    /// Moves ownership of the backing UTF-8 and UCS-2 vectors to the caller.
    ///
    /// Leaves this `EfiString` in the invalid state (`is_valid() == false`, with both vectors
    /// empty), unlike [`EfiString::new`] which yields a valid `""`.
    ///
    /// Example:
    ///
    /// ```ignore
    /// let (name_utf8, name_ucs2) = variable_id.name.take_data();
    /// ```
    pub fn take_data(&mut self) -> (fbl::Vector<u8>, fbl::Vector<u16>) {
        (core::mem::take(&mut self.utf8), core::mem::take(&mut self.ucs2))
    }

    /// Converts from UCS-2 / UTF-16 to UTF-8.
    ///
    /// Standalone conversion function for cases where we don't need to track both formats
    /// persistently, but just need a one-time allocation and conversion.
    ///
    /// As with construction, the slice input is not expected to be NUL-terminated, and a
    /// terminator will be automatically appended in the returned storage.
    ///
    /// On conversion failure, the returned vector will be empty.
    pub fn to_utf8(contents: &[u16]) -> fbl::Vector<u8> {
        let mut result = fbl::Vector::new();
        let _ = convert_to_utf8(contents, &mut result, Term::Add);
        result
    }

    /// Converts from UTF-8 to UCS-2 / UTF-16.
    ///
    /// Standalone conversion function for cases where we don't need to track both formats
    /// persistently, but just need a one-time allocation and conversion.
    ///
    /// As with construction, the slice input is not expected to be NUL-terminated, and a
    /// terminator will be automatically appended in the returned storage.
    ///
    /// Only ASCII input converts accurately to UTF-16 for now; non-ASCII bytes are zero-extended
    /// one byte per 16-bit code unit.
    ///
    /// On conversion failure, the returned vector will be empty.
    pub fn to_utf16(contents: impl AsRef<[u8]>) -> fbl::Vector<u16> {
        let mut result = fbl::Vector::new();
        let _ = convert_to_utf16(contents.as_ref(), &mut result, Term::Add);
        result
    }
}

impl Default for EfiString {
    fn default() -> Self {
        Self::new()
    }
}

/// Deep-copies both backing UTF-8 and UCS-2 vectors.
///
/// If memory allocation fails, returns an invalid `EfiString` (`is_valid() == false`). Prefer
/// [`EfiString::try_clone`] when allocation failure must be detected.
impl Clone for EfiString {
    fn clone(&self) -> Self {
        self.try_clone().unwrap_or_else(Self::invalid)
    }
}

impl core::fmt::Debug for EfiString {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("EfiString")
            .field("utf8", &&self.utf8[..])
            .field("ucs2", &&self.ucs2[..])
            .finish()
    }
}

/// Converts a UTF-8 `&str` via [`EfiString::from_utf8`]. Only ASCII input converts accurately to
/// UTF-16 for now.
impl From<&str> for EfiString {
    fn from(contents: &str) -> Self {
        Self::from_utf8(contents.as_bytes())
    }
}

/// Converts a UTF-8 byte slice via [`EfiString::from_utf8`]. Only ASCII input converts accurately
/// to UTF-16 for now.
impl From<&[u8]> for EfiString {
    fn from(contents: &[u8]) -> Self {
        Self::from_utf8(contents)
    }
}

/// Converts a UTF-8 byte array via [`EfiString::from_utf8`]. Only ASCII input converts accurately
/// to UTF-16 for now.
impl<const N: usize> From<&[u8; N]> for EfiString {
    fn from(contents: &[u8; N]) -> Self {
        Self::from_utf8(contents.as_slice())
    }
}

impl From<&[u16]> for EfiString {
    fn from(contents: &[u16]) -> Self {
        Self::from_utf16(contents)
    }
}

impl<const N: usize> From<&[u16; N]> for EfiString {
    fn from(contents: &[u16; N]) -> Self {
        Self::from_utf16(contents.as_slice())
    }
}

/// Converts a NUL-terminated UTF-8 vector via [`EfiString::from_utf8_vector`]. Only ASCII input
/// converts accurately to UTF-16 for now.
impl From<fbl::Vector<u8>> for EfiString {
    fn from(contents: fbl::Vector<u8>) -> Self {
        Self::from_utf8_vector(contents)
    }
}

impl From<fbl::Vector<u16>> for EfiString {
    fn from(contents: fbl::Vector<u16>) -> Self {
        Self::from_utf16_vector(contents)
    }
}

impl PartialEq for EfiString {
    fn eq(&self, other: &Self) -> bool {
        // Compare the UTF-8 byte representations. Note that the UCS-2 buffer currently diverges
        // for non-ASCII UTF-8 input because `utf8_to_utf16` does not decode multibyte sequences.
        self.as_bytes() == other.as_bytes()
    }
}

impl Eq for EfiString {}

impl PartialEq<str> for EfiString {
    fn eq(&self, other: &str) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl PartialEq<&str> for EfiString {
    fn eq(&self, other: &&str) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl PartialEq<[u8]> for EfiString {
    fn eq(&self, other: &[u8]) -> bool {
        self.as_bytes() == other
    }
}

impl PartialEq<&[u8]> for EfiString {
    fn eq(&self, other: &&[u8]) -> bool {
        self.as_bytes() == *other
    }
}

impl<const N: usize> PartialEq<[u8; N]> for EfiString {
    fn eq(&self, other: &[u8; N]) -> bool {
        self.as_bytes() == other.as_slice()
    }
}

impl<const N: usize> PartialEq<&[u8; N]> for EfiString {
    fn eq(&self, other: &&[u8; N]) -> bool {
        self.as_bytes() == other.as_slice()
    }
}

impl PartialEq<[u16]> for EfiString {
    fn eq(&self, other: &[u16]) -> bool {
        self.as_utf16() == other
    }
}

impl PartialEq<&[u16]> for EfiString {
    fn eq(&self, other: &&[u16]) -> bool {
        self.as_utf16() == *other
    }
}

impl<const N: usize> PartialEq<[u16; N]> for EfiString {
    fn eq(&self, other: &[u16; N]) -> bool {
        self.as_utf16() == other.as_slice()
    }
}

impl<const N: usize> PartialEq<&[u16; N]> for EfiString {
    fn eq(&self, other: &&[u16; N]) -> bool {
        self.as_utf16() == other.as_slice()
    }
}

impl PartialEq<EfiString> for str {
    fn eq(&self, other: &EfiString) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl PartialEq<EfiString> for &str {
    fn eq(&self, other: &EfiString) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl PartialEq<EfiString> for [u8] {
    fn eq(&self, other: &EfiString) -> bool {
        self == other.as_bytes()
    }
}

impl PartialEq<EfiString> for &[u8] {
    fn eq(&self, other: &EfiString) -> bool {
        *self == other.as_bytes()
    }
}

impl<const N: usize> PartialEq<EfiString> for [u8; N] {
    fn eq(&self, other: &EfiString) -> bool {
        self.as_slice() == other.as_bytes()
    }
}

impl<const N: usize> PartialEq<EfiString> for &[u8; N] {
    fn eq(&self, other: &EfiString) -> bool {
        self.as_slice() == other.as_bytes()
    }
}

impl PartialEq<EfiString> for [u16] {
    fn eq(&self, other: &EfiString) -> bool {
        self == other.as_utf16()
    }
}

impl PartialEq<EfiString> for &[u16] {
    fn eq(&self, other: &EfiString) -> bool {
        *self == other.as_utf16()
    }
}

impl<const N: usize> PartialEq<EfiString> for [u16; N] {
    fn eq(&self, other: &EfiString) -> bool {
        self.as_slice() == other.as_utf16()
    }
}

impl<const N: usize> PartialEq<EfiString> for &[u16; N] {
    fn eq(&self, other: &EfiString) -> bool {
        self.as_slice() == other.as_utf16()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ABC_123_UTF16: [u16; 7] =
        [b'a' as u16, b'b' as u16, b'c' as u16, b' ' as u16, b'1' as u16, b'2' as u16, b'3' as u16];
    const FOO_BAR_UTF16: [u16; 7] =
        [b'f' as u16, b'o' as u16, b'o' as u16, b' ' as u16, b'b' as u16, b'a' as u16, b'r' as u16];

    #[test]
    fn test_construct_default() {
        let string = EfiString::default();

        assert!(string.is_valid());
        assert_eq!(string, "");
        assert_eq!(string, [] as [u16; 0]);
    }

    #[test]
    fn test_construct_utf8() {
        let string = EfiString::from("abc 123");

        assert!(string.is_valid());
        assert_eq!(string, "abc 123");
        assert_eq!(string, ABC_123_UTF16);
    }

    #[test]
    fn test_construct_utf16() {
        let string = EfiString::from(&ABC_123_UTF16);

        assert!(string.is_valid());
        assert_eq!(string, "abc 123");
        assert_eq!(string, ABC_123_UTF16);
    }

    #[test]
    fn test_construct_utf8_vector() {
        let vector =
            fbl::Vector::try_from_iter([b'a', b'b', b'c', b' ', b'1', b'2', b'3', b'\0']).unwrap();
        let string = EfiString::from(vector);

        assert!(string.is_valid());
        assert_eq!(string, "abc 123");
        assert_eq!(string, ABC_123_UTF16);
    }

    #[test]
    fn test_construct_utf16_vector() {
        let vector = fbl::Vector::try_from_iter([
            b'a' as u16,
            b'b' as u16,
            b'c' as u16,
            b' ' as u16,
            b'1' as u16,
            b'2' as u16,
            b'3' as u16,
            0u16,
        ])
        .unwrap();
        let string = EfiString::from(vector);

        assert!(string.is_valid());
        assert_eq!(string, "abc 123");
        assert_eq!(string, ABC_123_UTF16);
    }

    #[test]
    fn test_copy() {
        let original = EfiString::from("abc 123");
        let copy = original.clone();
        let fallible = original.try_clone().unwrap();

        for string in [&original, &copy, &fallible] {
            assert!(string.is_valid());
            assert_eq!(*string, "abc 123");
            assert_eq!(*string, ABC_123_UTF16);
        }
    }

    #[test]
    fn test_move() {
        let mut original = EfiString::from("abc 123");
        let (utf8, _ucs2) = original.take_data();
        let final_str = EfiString::from(utf8);

        assert!(!original.is_valid());
        assert!(final_str.is_valid());
        assert_eq!(final_str, "abc 123");
        assert_eq!(final_str, ABC_123_UTF16);
    }

    /// Make sure equality and inequality comparisons work for `EfiString` and UTF-8/UTF-16 slices.
    #[test]
    fn test_equality() {
        let string = EfiString::from("abc 123");
        let same = string.clone();
        let different = EfiString::from("foo bar");

        assert_eq!(string, same);
        assert_eq!(string, "abc 123");
        assert_eq!("abc 123", string);
        assert_eq!(string, ABC_123_UTF16);
        assert_eq!(ABC_123_UTF16, string);
        assert_eq!(string, b"abc 123".as_slice());
        assert_eq!(b"abc 123".as_slice(), string);
        assert_eq!(string, ABC_123_UTF16.as_slice());
        assert_eq!(ABC_123_UTF16.as_slice(), string);
        assert_eq!(string.as_c_str().unwrap().to_bytes(), b"abc 123");

        assert_ne!(string, different);
        assert_ne!(string, "foo bar");
        assert_ne!("foo bar", string);
        assert_ne!(string, FOO_BAR_UTF16);
        assert_ne!(FOO_BAR_UTF16, string);
        assert_ne!(string, b"foo bar".as_slice());
        assert_ne!(b"foo bar".as_slice(), string);
        assert_ne!(string, FOO_BAR_UTF16.as_slice());
        assert_ne!(FOO_BAR_UTF16.as_slice(), string);
    }

    #[test]
    fn test_embedded_nulls() {
        let string = EfiString::from("\0abc\0123\0");
        let expected_utf16: [u16; 9] =
            [0, b'a' as u16, b'b' as u16, b'c' as u16, 0, b'1' as u16, b'2' as u16, b'3' as u16, 0];

        assert!(string.is_valid());
        assert_eq!(string, "\0abc\0123\0");
        assert_eq!(string, expected_utf16.as_slice());
    }

    #[test]
    fn test_to_utf8() {
        let expected =
            fbl::Vector::try_from_iter([b'a', b'b', b'c', b' ', b'1', b'2', b'3', b'\0']).unwrap();
        assert_eq!(&EfiString::to_utf8(&ABC_123_UTF16)[..], &expected[..]);
    }

    #[test]
    fn test_to_utf16() {
        let expected = fbl::Vector::try_from_iter([
            b'a' as u16,
            b'b' as u16,
            b'c' as u16,
            b' ' as u16,
            b'1' as u16,
            b'2' as u16,
            b'3' as u16,
            0u16,
        ])
        .unwrap();
        assert_eq!(&EfiString::to_utf16("abc 123")[..], &expected[..]);
    }

    #[test]
    fn test_unterminated_vectors_are_invalid() {
        let utf8 = fbl::Vector::try_from_iter(*b"abc").unwrap();
        let s8 = EfiString::from_utf8_vector(utf8);
        assert!(!s8.is_valid());
        assert!(s8.as_c_str().is_none());

        let utf16 = fbl::Vector::try_from_iter([b'a' as u16, b'b' as u16]).unwrap();
        let s16 = EfiString::from_utf16_vector(utf16);
        assert!(!s16.is_valid());
        assert!(s16.as_c_str().is_none());
    }

    #[test]
    fn test_utf16_to_utf8_multibyte_and_surrogates() {
        let input: [u16; 4] = [0x00E9, 0x20AC, 0xD83D, 0xDE00];
        let string = EfiString::from_utf16(&input);
        assert!(string.is_valid());
        assert_eq!(string, "é€😀");
        assert_eq!(string, input);
        assert_eq!(&EfiString::to_utf8(&input)[..], "é€😀\0".as_bytes());
    }

    #[test]
    fn test_utf16_to_utf8_unpaired_surrogates() {
        assert_eq!(EfiString::from_utf16(&[0xD800]), "\u{FFFD}");
        assert_eq!(EfiString::from_utf16(&[0xD800, b'A' as u16]), "\u{FFFD}A");
        assert_eq!(EfiString::from_utf16(&[0xDC00]), "\u{FFFD}");
    }

    #[test]
    fn test_utf16_to_utf8_bom() {
        let inverted = EfiString::from_utf16(&[0xFFFE, 0x4100]);
        assert_eq!(inverted, "\u{FEFF}A");
        assert_eq!(inverted, [0xFFFEu16, 0x4100]);
        assert_eq!(EfiString::from_utf16(&[0xFEFF, 0x0041]), "\u{FEFF}A");
    }
}
