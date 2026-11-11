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
    pub cntpct_el0: u64,
    pub cntvct_el0: u64,
}

impl EarlyTicks {
    /// Samples `CNTPCT_EL0` and `CNTVCT_EL0`.
    #[cfg(target_arch = "aarch64")]
    #[inline(always)]
    pub fn get() -> Self {
        let cntpct_el0: u64;
        let cntvct_el0: u64;
        // SAFETY: Reading `cntpct_el0` and `cntvct_el0` reads the architectural counter registers
        // without modifying memory or flags.
        unsafe {
            core::arch::asm!(
                "mrs {}, cntpct_el0",
                out(reg) cntpct_el0,
                options(nomem, nostack, preserves_flags),
            );
            core::arch::asm!(
                "mrs {}, cntvct_el0",
                out(reg) cntvct_el0,
                options(nomem, nostack, preserves_flags),
            );
        }
        Self { cntpct_el0, cntvct_el0 }
    }

    /// Returns a zeroed [`EarlyTicks`] sample.
    #[inline(always)]
    pub const fn zero() -> Self {
        Self { cntpct_el0: 0, cntvct_el0: 0 }
    }
}

#[cfg(test)]
mod tests {
    use super::EarlyTicks;

    #[test]
    fn early_ticks_layout_and_zero() {
        assert_eq!(core::mem::size_of::<EarlyTicks>(), 16);
        assert_eq!(core::mem::align_of::<EarlyTicks>(), 8);
        assert_eq!(EarlyTicks::zero(), EarlyTicks { cntpct_el0: 0, cntvct_el0: 0 });
        assert_eq!(EarlyTicks::default(), EarlyTicks::zero());
    }
}
