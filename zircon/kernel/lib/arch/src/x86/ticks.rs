// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

/// Early boot tick sample delivered by the assembly macro `sample_ticks`.
///
/// Higher-level kernel code translates this into the Zircon monotonic clock's
/// `zx_instant_mono_ticks_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EarlyTicks {
    pub tsc: u64,
}

impl EarlyTicks {
    /// Samples the CPU timestamp counter via `rdtsc`.
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    #[inline(always)]
    pub fn get() -> Self {
        Self { tsc: super::cycles() }
    }

    /// Returns a zeroed [`EarlyTicks`] sample.
    #[inline(always)]
    pub const fn zero() -> Self {
        Self { tsc: 0 }
    }
}

#[cfg(test)]
mod tests {
    use super::EarlyTicks;

    #[test]
    fn early_ticks_layout_and_zero() {
        assert_eq!(core::mem::size_of::<EarlyTicks>(), 8);
        assert_eq!(core::mem::align_of::<EarlyTicks>(), 8);
        assert_eq!(EarlyTicks::zero(), EarlyTicks { tsc: 0 });
        assert_eq!(EarlyTicks::default(), EarlyTicks::zero());
    }

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    #[test]
    fn early_ticks_get_monotonic() {
        let first = EarlyTicks::get();
        let second = EarlyTicks::get();
        assert!(second.tsc >= first.tsc);
    }
}
