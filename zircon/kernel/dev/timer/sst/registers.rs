// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Register layout and MMIO offset definitions for the Subsystem Timer (`SST`) block.
//!
//! An SST block starts with a 4 KiB global CSR frame at `+0x0000` followed by `NUM_TIMERS` 4 KiB
//! per-channel CSR frames at `+0x1000 * (channel + 1)`. Channel 0's `TIMER_VALUE` is read-only and
//! hardwired to `GLOBAL_COUNTER_LOW`, whereas Channel 1+ exposes an independent 32-bit writable
//! up-counter suitable for oneshot wakeup programming.

use bitrs::layout;
use regio::{Offset, Ro, RwSafe};

/// Size in bytes of each 4 KiB MMIO CSR frame (global frame and each channel frame).
pub const MMIO_FRAME_SIZE: usize = 0x1000;

/// Architectural upper bound on SST timer channels representable by 5-bit `ID_CONFIG.NUM_TIMERS`.
pub const MAX_CHANNELS: u32 = global_regs::IdConfig::NUM_TIMERS_MASK;

/// Expected ASCII `"SST"` magic value in `ID_PART_NUM` (`0x0053_5354`).
pub const EXPECTED_PART_NUM: u32 = 0x0053_5354;

const _: () = assert!(global_regs::GLOBAL_REG_SPAN <= MMIO_FRAME_SIZE);
const _: () = assert!(channel_regs::CHANNEL_REG_SPAN <= MMIO_FRAME_SIZE);

/// Returns the byte offset from the SST block base to `channel`'s 4 KiB CSR frame, or `None` if
/// `channel >= MAX_CHANNELS`.
#[inline]
pub const fn channel_frame_offset(channel: u32) -> Option<usize> {
    if channel >= MAX_CHANNELS {
        return None;
    }
    Some((channel as usize + 1) * MMIO_FRAME_SIZE)
}

/// Returns the byte span covering the global CSR frame through `channel`'s 4 KiB CSR frame
/// inclusive, or `None` if `channel >= MAX_CHANNELS`.
#[inline]
pub const fn required_block_size(channel: u32) -> Option<usize> {
    if channel >= MAX_CHANNELS {
        return None;
    }
    Some((channel as usize + 2) * MMIO_FRAME_SIZE)
}

/// Global CSR frame offsets (`base + 0x0000`).
pub mod global_regs {
    /// 32-bit part-number identifier register (`EXPECTED_PART_NUM`).
    pub const ID_PART_NUM: super::Offset<u32, super::Ro> = super::Offset::new(0x000);

    /// Hardware configuration register (`[4:0] NUM_TIMERS`).
    pub const ID_CONFIG: super::Offset<IdConfig, super::Ro> = super::Offset::new(0x008);

    /// Size of the identification register prefix within the global frame (`0x000..0x00c`).
    pub const GLOBAL_REG_SPAN: usize = 0x00c;

    super::layout!({
        /// Hardware configuration register (`ID_CONFIG` at `+0x008`).
        pub struct IdConfig(u32);
        {
            let __ @ 31..5;
            /// Total number of hardware timer channels in this SST block (including read-only
            /// Channel 0).
            let num_timers @ 4..0;
        }
    });
}

/// Per-channel CSR frame offsets (`base + 0x1000 * (channel + 1)`).
pub mod channel_regs {
    /// 32-bit writable up-counter register (`+0x000`; read-only on Channel 0).
    pub const TIMER_VALUE: super::Offset<u32, super::RwSafe> = super::Offset::new(0x000);

    /// Channel mode, enable, comparator-trip status, W1C reset, and IRQ-enable control register.
    pub const TIMER_CONTROL: super::Offset<TimerControl, super::RwSafe> = super::Offset::new(0x004);

    /// 32-bit comparator match threshold register (`+0x008`).
    pub const TIMER_COMPARATOR: super::Offset<u32, super::RwSafe> = super::Offset::new(0x008);

    /// Size of the active register prefix within a channel frame (`0x000..0x00c`).
    pub const CHANNEL_REG_SPAN: usize = 0x00c;

    super::layout!({
        /// Per-channel control register (`TIMER_CONTROL` at `+0x004`).
        pub struct TimerControl(u32);
        {
            let __ @ 31..5;
            /// Enables interrupt generation when `COMPARATOR_TRIP` is set.
            let interrupt_enable @ 4;
            /// Write-1-to-clear (`W1C`) reset of `COMPARATOR_TRIP`.
            let comparator_reset @ 3;
            /// Sticky comparator match status (`1` = matched / IRQ asserted).
            let comparator_trip @ 2;
            /// `0` = free-running mode, `1` = oneshot mode.
            let mode_oneshot @ 1;
            /// Enables channel counting.
            let timer_enable @ 0;
        }
    });

    impl TimerControl {
        /// Control word that disables counting, masks the IRQ output, keeps oneshot mode selected,
        /// and writes `COMPARATOR_RESET` (W1C) to clear any latched `COMPARATOR_TRIP` state
        /// (`0x0A`).
        pub const DISARM_AND_CLEAR: Self =
            *Self::new().set_mode_oneshot(true).set_comparator_reset(true);

        /// Control word that enables counting in oneshot mode with interrupt generation enabled
        /// (`0x13`).
        pub const RUNNING: Self =
            *Self::new().set_timer_enable(true).set_mode_oneshot(true).set_interrupt_enable(true);
    }
}
