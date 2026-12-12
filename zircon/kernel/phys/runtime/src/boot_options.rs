// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! The storage of the global `BootOptions` instance of a phys executable,
//! which the `boot-options` crate reaches through the link-time hooks that it
//! declares under `--cfg=storage="extern-mut"`.

use core::cell::UnsafeCell;

use ::boot_options::BootOptions;

/// The storage for the global `BootOptions` instance.
struct Storage(UnsafeCell<BootOptions>);

// SAFETY: Phys is a single-threaded environment, so the instance is never
// accessed concurrently.
unsafe impl Sync for Storage {}

/// The global `BootOptions` instance. It holds the default values until the
/// options are parsed, so it is valid from the very first instruction.
static STORAGE: Storage = Storage(UnsafeCell::new(BootOptions::new()));

/// Provides the `boot-options` crate with the global `BootOptions` instance,
/// for reading.
#[unsafe(no_mangle)]
fn boot_options_extern_storage() -> &'static BootOptions {
    // SAFETY: The instance is always initialized. It is only modified through
    // `BootOptions::get_mut()` and its C++ counterpart, whose callers are to
    // ensure that no reference given out here beforehand is used again.
    unsafe { &*STORAGE.0.get() }
}

/// Provides the `boot-options` crate with the storage of the global
/// `BootOptions` instance, for modification.
#[unsafe(no_mangle)]
fn boot_options_extern_storage_mut() -> *mut BootOptions {
    STORAGE.0.get()
}
