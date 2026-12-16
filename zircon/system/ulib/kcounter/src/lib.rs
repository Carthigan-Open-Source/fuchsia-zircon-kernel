// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Provider for `fuchsia.kernel.Counter`, which publishes the kernel counters
//! as Inspect data.
//!
//! [`Counter::init()`] builds the Inspect hierarchy and publishes it with
//! `fuchsia.inspect.InspectSink`; [`Counter::serve_counter()`] serves one
//! `fuchsia.kernel.Counter` connection.

/// Like `std::eprintln!`, but ignores errors as `fprintf(stderr, ...)` does,
/// rather than panicking.
macro_rules! eprintln {
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        let _ = ::std::writeln!(::std::io::stderr(), $($arg)*);
    }};
}

mod kcounter;
mod provider;

pub use provider::Counter;

/// Returns the `zx_status_get_string()` text for a status.
fn status_string(status: zx::Status) -> String {
    match status.as_str() {
        "UNKNOWN" => "(UNKNOWN)".to_owned(),
        name => format!("ZX_ERR_{name}"),
    }
}
