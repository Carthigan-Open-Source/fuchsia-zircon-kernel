// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use core::slice;

/// Stack staging buffer size used by [`for_each_crlf_chunk`].
const CHUNK_SIZE: usize = 64;

/// Translates Unix newlines (`\n`) to CRLF (`\r\n`) into a fixed 64-byte stack buffer,
/// invoking `emit` for each non-empty contiguous wire slice.
///
/// Coalescing into a contiguous buffer (rather than yielding unbuffered zero-copy slices split at
/// each `\n`) ensures callers can hand line text and its trailing `\r\n` to a single
/// [`crate::Driver::fill_tx_fifo`] call without triggering an extra hardware TX command (e.g., on
/// command-based UARTs like GENI) or an extra `tx_space` poll on every newline.
///
/// This function holds no reference to any UART driver, allowing locked callers to acquire and
/// release their spinlock around each hardware transmit attempt without fighting the borrow
/// checker.
pub(crate) fn for_each_crlf_chunk(bytes: &[u8], mut emit: impl FnMut(&[u8])) {
    let mut expanded = bytes.iter().flat_map(|b| match b {
        b'\n' => b"\r\n".as_slice(),
        other => slice::from_ref(other),
    });
    let mut buf = [0u8; CHUNK_SIZE];
    loop {
        let mut len = 0;
        // `buf.iter_mut()` is on the left so `Zip::next` stops at `CHUNK_SIZE` without pulling an
        // extra byte from `expanded`.
        for (slot, &b) in buf.iter_mut().zip(&mut expanded) {
            *slot = b;
            len += 1;
        }
        if len == 0 {
            break;
        }
        emit(&buf[..len]);
    }
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use super::*;

    fn collect_crlf(input: &[u8]) -> (Vec<u8>, Vec<usize>) {
        let mut out = Vec::new();
        let mut chunk_lens = Vec::new();
        for_each_crlf_chunk(input, |chunk| {
            assert!(!chunk.is_empty());
            assert!(chunk.len() <= CHUNK_SIZE);
            out.extend_from_slice(chunk);
            chunk_lens.push(chunk.len());
        });
        (out, chunk_lens)
    }

    #[test]
    fn empty_emits_no_chunks() {
        let (out, lens) = collect_crlf(b"");
        assert!(out.is_empty());
        assert!(lens.is_empty());
    }

    #[test]
    fn onlcr_basic_translations() {
        assert_eq!(collect_crlf(b"hello\n").0, b"hello\r\n");
        assert_eq!(collect_crlf(b"foo\nbar").0, b"foo\r\nbar");
        assert_eq!(collect_crlf(b"\nbye\n").0, b"\r\nbye\r\n");
        assert_eq!(collect_crlf(b"plain text").0, b"plain text");
        assert_eq!(collect_crlf(b"\r\n").0, b"\r\r\n");
    }

    #[test]
    fn newline_straddling_64_byte_chunk_boundary() {
        // 63 'a' bytes followed by '\n' places '\r' at index 63 (flushing chunk 1 of 64 bytes)
        // and '\n' at index 0 of chunk 2.
        let mut input = [b'a'; 64];
        input[63] = b'\n';
        let (out, lens) = collect_crlf(&input);
        assert_eq!(lens, [64, 1]);
        assert_eq!(&out[..63], &[b'a'; 63]);
        assert_eq!(&out[63..], b"\r\n");
    }

    #[test]
    fn multiple_full_chunks_and_all_newlines() {
        let input = [b'\n'; 50];
        let (out, lens) = collect_crlf(&input);
        assert_eq!(out.len(), 100);
        assert_eq!(lens, [64, 36]);
        for pair in out.chunks_exact(2) {
            assert_eq!(pair, b"\r\n");
        }
    }
}
