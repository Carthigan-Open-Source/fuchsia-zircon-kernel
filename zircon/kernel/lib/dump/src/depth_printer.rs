// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Printing of 'dump' style information at different depths.

use core::fmt::{self, Write};
use debug::KernelConsoleWriter;

/// Formats a single item and emits it to a [`DepthPrinter`].
///
/// This wraps [`DepthPrinter::emit`], building the [`core::fmt::Arguments`] from the given format
/// string and arguments.
///
/// ```ignore
/// dump::emit!(printer, "physical_page_provider {:p} phys_base_ 0x{:x}", self_ptr, phys_base);
/// ```
#[macro_export]
macro_rules! emit {
    ($printer:expr, $($args:tt)*) => {
        $printer.emit(core::format_args!($($args)*))
    };
}

/// Helper for printing 'dump' style information at different depths (i.e. with space prefixes).
///
/// This type is not thread safe.
pub struct DepthPrinter<W: Write> {
    writer: W,
    depth: usize,
    list_max: usize,
    list_emitted: usize,
    in_list: bool,
}

impl<W: Write> DepthPrinter<W> {
    /// Creates a printer emitting items at `depth` to `writer`.
    pub fn new(writer: W, depth: usize) -> Self {
        Self { writer, depth, list_max: 0, list_emitted: 0, in_list: false }
    }

    /// Emit a single item. It will have spaces prefixed based on the depth and a newline added
    /// to the end.
    ///
    /// Use the [`emit!`] macro to construct the [`core::fmt::Arguments`] and emit an item in one
    /// step.
    #[inline(never)]
    pub fn emit(&mut self, args: fmt::Arguments<'_>) {
        if self.in_list {
            self.list_emitted += 1;
            if self.list_emitted > self.list_max {
                return;
            }
        }
        self.print_depth();
        let _ = self.writer.write_fmt(args);
        let _ = self.writer.write_str("\n");
    }

    /// Indicates a list is about to be emitted. Only at most `max` emit calls will result in
    /// output, with any additional being counted. [`DepthPrinter::end_list`] must be called once
    /// finished emitting the list.
    pub fn begin_list(&mut self, max: usize) {
        debug_assert!(!self.in_list);
        self.list_max = max;
        self.list_emitted = 0;
        self.in_list = true;
    }

    /// Indicates that printing of the list is finished and, if relevant, will emit a message
    /// indicating how many items were skipped.
    pub fn end_list(&mut self) {
        debug_assert!(self.in_list);
        self.in_list = false;
        if self.list_emitted > self.list_max {
            let not_emitted = self.list_emitted - self.list_max;
            crate::emit!(self, "[{} items not emitted]", not_emitted);
        }
    }

    fn print_depth(&mut self) {
        for _ in 0..self.depth {
            let _ = self.writer.write_str("  ");
        }
    }
}

impl DepthPrinter<KernelConsoleWriter> {
    /// Creates a printer emitting items at `depth` to the kernel console.
    pub fn console(depth: usize) -> Self {
        Self::new(KernelConsoleWriter, depth)
    }
}

impl<W: Write> Drop for DepthPrinter<W> {
    fn drop(&mut self) {
        debug_assert!(!self.in_list);
    }
}
