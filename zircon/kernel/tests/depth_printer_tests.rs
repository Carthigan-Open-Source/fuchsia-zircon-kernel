// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

/// Test suite for the Rust `DepthPrinter` implementation.
#[cfg(ktest)]
#[unittest::suite(name = "depth_printer_rust")]
mod depth_printer_tests {
    use core::cell::RefCell;
    use core::fmt;
    use dump::{DepthPrinter, emit};
    use fbl::StringBuffer;
    use unittest::{expect_eq, expect_true};

    /// A [`core::fmt::Write`] sink accumulating everything written to it in a [`StringBuffer`],
    /// which can be shared by multiple [`DepthPrinter`]s.
    struct StringSink {
        buffer: RefCell<StringBuffer<2048>>,
    }

    impl StringSink {
        fn new() -> Self {
            Self { buffer: RefCell::new(StringBuffer::new()) }
        }
    }

    impl fmt::Write for &StringSink {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            self.buffer.borrow_mut().write_str(s)
        }
    }

    /// Tests that items are emitted at their depth and that lists elide their excess items.
    #[test]
    fn depth_printer_smoke_test() {
        const EXPECTED: &[u8] = concat!(
            "Hello\n",
            "        World\n",
            "One\n",
            "Two\n",
            "[2 items not emitted]\n",
            "        One\n",
            "        Two\n",
            "        Goodbye\n",
            "foo bar baz\n",
        )
        .as_bytes();

        let buffer = StringSink::new();

        let mut no_depth = DepthPrinter::new(&buffer, 0);
        let mut depth = DepthPrinter::new(&buffer, 4);

        emit!(no_depth, "Hello");
        emit!(depth, "World");
        no_depth.begin_list(2);
        emit!(no_depth, "One");
        emit!(no_depth, "Two");
        emit!(no_depth, "Three");
        emit!(no_depth, "Four");
        no_depth.end_list();
        depth.begin_list(4);
        emit!(depth, "One");
        emit!(depth, "Two");
        depth.end_list();
        emit!(depth, "Goodbye");
        emit!(no_depth, "foo {} baz", "bar");

        let output = buffer.buffer.borrow();
        expect_eq!(EXPECTED.len(), output.len());
        expect_true!(EXPECTED == &output[..]);
    }
}
