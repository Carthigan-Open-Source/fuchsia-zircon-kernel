// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use core::fmt::{self, Write};
use core::panic::PanicInfo;

use libc::stdio::{FILE, stdout};

unsafe extern "C" {
    /// The first and last steps of a phys panic, from `<phys/runtime/main.h>`.
    /// The panic message is printed in between.
    pub(crate) fn CppPreparePanic();
    pub(crate) fn CppFinishPanic() -> !;
}

// TODO(https://fxbug.dev/570645527): Generalize this as the stdout writer of
// the Rust port of //zircon/kernel/phys/output and use that here instead.
//
/// A [`core::fmt::Write`] sink for the phys `<stdio.h>` `stdout`.
///
/// This writes through [`FILE::write_raw`] rather than `FILE`'s own
/// [`core::fmt::Write`] implementation, so that no `&mut` reference to the
/// global `stdout` is ever formed: C++ code reachable from the panic path
/// may use it too.
struct StdoutWriter;

impl Write for StdoutWriter {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        // SAFETY: `stdout()` points to phys's `gStdout`, which is statically
        // initialized and never modified afterwards (only the sinks behind it
        // change), and its write callback accepts any byte slice.
        if unsafe { FILE::write_raw(stdout(), text.as_bytes()) } < 0 {
            Err(fmt::Error)
        } else {
            Ok(())
        }
    }
}

#[panic_handler]
fn rust_panic(info: &PanicInfo<'_>) -> ! {
    unsafe { CppPreparePanic() };

    let mut writer = StdoutWriter;

    // The results below are ignored because there is nothing more to do if
    // writing the panic message itself fails.  `PanicMessage`'s `Display`
    // renders a formatted message piecewise into `writer`.
    let message = info.message();
    let _ = match info.location() {
        Some(location) => write!(writer, "{}:{}: {message}", location.file(), location.line()),
        None => write!(writer, "{message}"),
    };
    let _ = writer.write_str("\n");

    unsafe { CppFinishPanic() }
}
