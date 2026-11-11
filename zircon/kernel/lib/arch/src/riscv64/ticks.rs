// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

/// Early boot tick sample delivered by the `rdtime` instruction.
///
/// Higher-level kernel code translates this into the Zircon monotonic clock's
/// `zx_instant_mono_ticks_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EarlyTicks {
    pub time: u64,
}

impl EarlyTicks {
    /// Samples the `time` CSR via `rdtime`.
    #[cfg(target_arch = "riscv64")]
    #[inline(always)]
    pub fn get() -> Self {
        let time: u64;
        // SAFETY: `rdtime` reads the architectural time counter without modifying memory or flags.
        unsafe {
            core::arch::asm!(
                "rdtime {}",
                out(reg) time,
                options(nomem, nostack, preserves_flags),
            );
        }
        Self { time }
    }

    /// Returns a zeroed [`EarlyTicks`] sample.
    #[inline(always)]
    pub const fn zero() -> Self {
        Self { time: 0 }
    }
}

#[cfg(test)]
mod tests {
    use super::EarlyTicks;

    #[test]
    fn early_ticks_layout_and_zero() {
        assert_eq!(core::mem::size_of::<EarlyTicks>(), 8);
        assert_eq!(core::mem::align_of::<EarlyTicks>(), 8);
        assert_eq!(EarlyTicks::zero(), EarlyTicks { time: 0 });
        assert_eq!(EarlyTicks::default(), EarlyTicks::zero());
    }
}
