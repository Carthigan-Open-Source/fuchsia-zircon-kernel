// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Escaping [`core::fmt::Display`] adapter for kernel object names printed in IOMMU diagnostics.
//!
//! This file is mounted both by the kernel `iommu` module and (via `#[path]`) by the standalone
//! ARM SMMU host test crate, so it must only depend on `core`.

use core::fmt;

/// Displays a kernel object name (`ZX_PROP_NAME`), escaping invalid UTF-8 bytes, control
/// characters, quotes, and backslashes so user-controlled names cannot inject newlines, terminal
/// escapes, or ambiguous delimiters into kernel diagnostic logs.
///
/// Object names are arbitrary user-controlled bytes: the kernel does not validate them as UTF-8,
/// and truncating a name to `ZX_MAX_NAME_LEN - 1` bytes can split a multi-byte character. Printable
/// UTF-8 (other than `"` and `\`) is printed as is; `"` and `\` are escaped as `\"` and `\\`, and
/// control characters and invalid UTF-8 bytes are printed byte-for-byte as `\xNN`.
#[derive(Clone, Copy, Debug)]
pub struct EscapedName<'a>(&'a [u8]);

impl<'a> EscapedName<'a> {
    /// Wraps `name`, which is taken to end at its first NUL byte (if any).
    #[must_use]
    #[inline]
    pub fn new(name: &'a [u8]) -> Self {
        let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
        Self(&name[..end])
    }

    /// Like [`Self::new`], but substitutes `<unknown>` for an empty name.
    #[must_use]
    #[inline]
    pub fn new_or_unknown(name: &'a [u8]) -> Self {
        let this = Self::new(name);
        if this.is_empty() { Self(b"<unknown>") } else { this }
    }

    /// Returns `true` if the name has no bytes before its first NUL.
    #[must_use]
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns the raw bytes of the name, up to but not including its first NUL.
    #[must_use]
    #[inline]
    pub fn as_bytes(&self) -> &'a [u8] {
        self.0
    }
}

impl fmt::Display for EscapedName<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for chunk in self.0.utf8_chunks() {
            let valid = chunk.valid();
            let mut run_start = 0usize;
            for (idx, ch) in valid.char_indices() {
                let needs_escape = ch == '\\' || ch == '"' || ch.is_control();
                if needs_escape {
                    if run_start < idx {
                        f.write_str(&valid[run_start..idx])?;
                    }
                    let next = idx + ch.len_utf8();
                    match ch {
                        '\\' => f.write_str("\\\\")?,
                        '"' => f.write_str("\\\"")?,
                        _ => {
                            for &b in &valid.as_bytes()[idx..next] {
                                write!(f, "\\x{:02x}", b)?;
                            }
                        }
                    }
                    run_start = next;
                }
            }
            if run_start < valid.len() {
                f.write_str(&valid[run_start..])?;
            }
            for &b in chunk.invalid() {
                write!(f, "\\x{:02x}", b)?;
            }
        }
        Ok(())
    }
}
