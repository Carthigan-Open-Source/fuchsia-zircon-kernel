// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use core::ffi::{CStr, c_char};

/// # Safety
///
/// `name` is null or points to a NUL-terminated string that is not modified while the returned
/// slice is live.
pub(super) unsafe fn name_or_unnamed<'a>(name: *const c_char) -> &'a [u8] {
    if name.is_null() {
        b"unnamed".as_slice()
    } else {
        // SAFETY: `name` points to a NUL-terminated string that is not modified while the returned
        // slice is live.
        unsafe { CStr::from_ptr(name) }.to_bytes()
    }
}
