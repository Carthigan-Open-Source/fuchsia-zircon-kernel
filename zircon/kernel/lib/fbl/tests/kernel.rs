// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

/// Test suite for Rust fbl::Name implementation.
#[cfg(ktest)]
#[unittest::suite(name = "name")]
mod tests {
    type Name<const SIZE: usize> = fbl::Name<SIZE, crate::ksync_kernel::TrackedSpinlock>;
    use pin_init::stack_pin_init;
    use unittest::{assert_eq, assert_false, assert_true, subtest};

    const FILL: u8 = 0x7f;
    // Test the smallest useful size and a typical size.
    const SMALLEST_NAME_SIZE: usize = 2;
    const TYPICAL_NAME_SIZE: usize = 32;

    fn buffer_invariants_hold(buf: &[u8]) -> bool {
        let mut idx = 0;
        while idx < buf.len() && buf[idx] != 0 {
            idx += 1;
        }
        if idx == buf.len() {
            return false;
        }
        idx += 1;
        while idx < buf.len() {
            if buf[idx] != 0 {
                return false;
            }
            idx += 1;
        }
        true
    }

    fn check_basic_for_size<const SIZE: usize>() -> bool {
        const { assert!(SIZE >= 2 && SIZE <= TYPICAL_NAME_SIZE) };

        subtest!(|| {
            // Note on output buffer sizes: most checks use SIZE * 2 to ensure the out buffer is
            // more than big enough to read the entire name with room to spare.
            let mut out_storage = [FILL; TYPICAL_NAME_SIZE * 4];

            // Empty initialization.
            stack_pin_init!(let empty = Name::<SIZE>::init());
            let empty = &*empty;
            assert_true!(empty.is_empty());
            assert_eq!(empty.len(), 0);
            {
                let out = &mut out_storage[..SIZE * 2];
                out.fill(FILL);
                empty.get(out);
                assert_eq!(out[0], 0);
                assert_true!(buffer_invariants_hold(out));
            }

            // Setting a small 1-character name.
            stack_pin_init!(let name = Name::<SIZE>::init());
            let name = &*name;
            name.set(b"a\0");
            assert_false!(name.is_empty());
            assert_eq!(name.len(), 1);
            {
                let out = &mut out_storage[..SIZE * 2];
                out.fill(FILL);
                name.get(out);
                assert_eq!(out[0], b'a');
                assert_eq!(out[1], 0);
                assert_true!(buffer_invariants_hold(out));
            }

            // Setting an empty name clears previous contents.
            name.set(b"\0");
            assert_true!(name.is_empty());
            assert_eq!(name.len(), 0);
            {
                let out = &mut out_storage[..SIZE * 2];
                out.fill(FILL);
                name.get(out);
                assert_eq!(out[0], 0);
                assert_true!(buffer_invariants_hold(out));
            }

            // Exact maximum length (SIZE - 1 non-NUL bytes + NUL).
            let mut exact_input = [b'z'; TYPICAL_NAME_SIZE];
            exact_input[SIZE - 1] = 0;
            name.set(&exact_input[..SIZE]);
            assert_eq!(name.len(), SIZE - 1);
            {
                let out = &mut out_storage[..SIZE * 2];
                out.fill(FILL);
                name.get(out);
                assert_true!(out[..SIZE - 1].iter().all(|&b| b == b'z'));
                assert_eq!(out[SIZE - 1], 0);
                assert_true!(buffer_invariants_hold(out));
            }

            // Overflow input (2 * SIZE bytes, NUL-terminated) truncates to SIZE - 1 bytes + NUL.
            // Use a fresh Name instance and distinct fill byte so this cannot pass via stale data
            // from the exact-length check above.
            stack_pin_init!(let overflow_name = Name::<SIZE>::init());
            let overflow_name = &*overflow_name;
            let mut overflow_input = [b'y'; TYPICAL_NAME_SIZE * 2];
            overflow_input[SIZE * 2 - 1] = 0;
            overflow_name.set(&overflow_input[..SIZE * 2]);
            assert_eq!(overflow_name.len(), SIZE - 1);
            {
                let out = &mut out_storage[..SIZE * 4];
                out.fill(FILL);
                overflow_name.get(out);
                assert_true!(out[..SIZE - 1].iter().all(|&b| b == b'y'));
                assert_eq!(out[SIZE - 1], 0);
                assert_true!(buffer_invariants_hold(out));
            }

            // Zero-sized output buffer should not be modified or panic.
            let mut zero_out = [FILL; 2];
            name.set(b"a");
            name.get(&mut zero_out[..0]);
            assert_eq!(zero_out[0], FILL);
            assert_eq!(zero_out[1], FILL);
        })()
    }

    fn check_output_buffer_size(out_size: usize) -> bool {
        subtest!(|| {
            assert_true!(out_size > 0 && out_size <= TYPICAL_NAME_SIZE);

            let mut expected_name = [b'z'; TYPICAL_NAME_SIZE];
            expected_name[TYPICAL_NAME_SIZE - 1] = 0;

            stack_pin_init!(let name = Name::<TYPICAL_NAME_SIZE>::init());
            let name = &*name;
            name.set(&expected_name);

            // Extra fill bytes at the end must stay untouched.
            let mut out = [FILL; TYPICAL_NAME_SIZE + 2];
            name.get(&mut out[..out_size]);

            assert_true!(out[..out_size - 1].iter().all(|&b| b == b'z'));
            assert_eq!(out[out_size - 1], 0);
            assert_true!(buffer_invariants_hold(&out[..out_size]));
            assert_eq!(out[out_size], FILL);
            assert_eq!(out[out_size + 1], FILL);
        })()
    }

    /// Test in-place pin initialization, emptiness, getting the name, and embedded null.
    #[test]
    fn test_basic() {
        assert_true!(check_basic_for_size::<SMALLEST_NAME_SIZE>());
        assert_true!(check_basic_for_size::<TYPICAL_NAME_SIZE>());

        stack_pin_init!(let name = Name::<TYPICAL_NAME_SIZE>::init());
        let name = &*name;
        name.set(b"hello");
        assert_false!(name.is_empty());
        assert_eq!(name.len(), 5);

        let mut out = [FILL; TYPICAL_NAME_SIZE];
        name.get(&mut out);
        assert_true!(&out[..5] == b"hello");
        assert_eq!(out[5], 0);
        assert_true!(buffer_invariants_hold(&out));

        // Test that an embedded null byte terminates the name.
        name.set(b"hello\0world");
        assert_eq!(name.len(), 5);
        name.get(&mut out);
        assert_true!(&out[..5] == b"hello");
        assert_eq!(out[5], 0);
        assert_true!(buffer_invariants_hold(&out));
    }

    /// Test input truncation beyond SIZE - 1 and output buffer boundary sizes.
    #[test]
    fn test_truncation() {
        // Non-NUL-terminated oversized input truncates to SIZE - 1 bytes + NUL.
        stack_pin_init!(let name = Name::<TYPICAL_NAME_SIZE>::init());
        let name = &*name;
        let long_input = [b'x'; TYPICAL_NAME_SIZE + 10];
        name.set(&long_input);
        assert_eq!(name.len(), TYPICAL_NAME_SIZE - 1);

        let mut out = [FILL; TYPICAL_NAME_SIZE * 2];
        name.get(&mut out);
        assert_true!(out[..TYPICAL_NAME_SIZE - 1] == [b'x'; TYPICAL_NAME_SIZE - 1]);
        assert_eq!(out[TYPICAL_NAME_SIZE - 1], 0);
        assert_true!(buffer_invariants_hold(&out));

        // Output buffer only contains NUL (1), smallest useful (2), intermediate (8),
        // and edge cases around matching the Name length.
        for out_size in [1, 2, 8, TYPICAL_NAME_SIZE - 2, TYPICAL_NAME_SIZE - 1, TYPICAL_NAME_SIZE] {
            assert_true!(check_output_buffer_size(out_size));
        }
    }

    /// Test set, set_str, copy_name, and copy_from.
    #[test]
    fn test_set_and_copy() {
        stack_pin_init!(let name = Name::<TYPICAL_NAME_SIZE>::init());
        let name = &*name;
        name.set_str("test_name");
        assert_eq!(name.len(), 9);

        let copied = name.copy_name();
        assert_true!(&copied[..9] == b"test_name");
        assert_eq!(copied[9], 0);

        stack_pin_init!(let dst = Name::<TYPICAL_NAME_SIZE>::init());
        let dst = &*dst;
        dst.copy_from(name);
        assert_true!(dst.copy_name() == name.copy_name());

        // Self-copy is a no-op and should preserve content.
        dst.copy_from(dst);
        assert_true!(dst.copy_name() == name.copy_name());
    }
}
