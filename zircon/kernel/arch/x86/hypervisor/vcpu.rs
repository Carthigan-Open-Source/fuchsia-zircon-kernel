// Copyright 2017 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Per-VCPU state.
//!
//! TODO(https://fxbug.dev/576430432): Remove the C++ copies in `<arch/hypervisor.h>` once vcpu.cc
//! is ported to Rust. These mirror the layouts of those C++ types, which C++ `Vcpu` owns.

use core::mem::{align_of, offset_of, size_of};
use core::sync::atomic::AtomicU32;
use guest_bindings as bindings;
use pin_init::pin_data;
#[cfg(ktest)]
use pin_init::{PinInit, pin_init};
use zr::static_assert;
#[cfg(ktest)]
use zx_types::ZX_CLOCK_MONOTONIC;

use crate::arch_rs::x86::interrupts::X86InterruptVector;
#[cfg(ktest)]
use crate::arch_rs::x86::lapic::LVT_MASKED;
use crate::hypervisor::interrupt_tracker::InterruptTracker;
use crate::kernel::timer::Timer;

/// Tracks the pending interrupts of a VCPU.
pub type VcpuInterruptTracker = InterruptTracker<
    { X86InterruptVector::COUNT },
    { X86InterruptVector::COUNT.div_ceil(usize::BITS as usize) },
>;

/// Stores the local APIC state for a virtual CPU.
///
/// The APIC timer callback accesses this concurrently with the VCPU thread, so it is only accessed
/// through shared references. The LVT registers are atomics, which have the same layout as the
/// `uint32_t`s of the C++ `LocalApicState`. Relaxed accesses suffice: each LVT register is an
/// independent word through which no other memory is published, and the ordering between the VCPU
/// thread and the timer callback comes from `Timer::cancel` and `Timer::set_oneshot`.
#[pin_data]
#[repr(C)]
pub struct LocalApicState {
    /// Timer for APIC timer.
    #[pin]
    pub timer: Timer,
    /// Tracks pending interrupts.
    #[pin]
    pub interrupt_tracker: VcpuInterruptTracker,
    /// LVT timer configuration. Initial state is masked (Vol 3 Section 10.12.5.1).
    pub lvt_timer: AtomicU32,
    /// LVT timer initial count.
    pub lvt_initial_count: AtomicU32,
    /// LVT timer divide configuration.
    pub lvt_divide_config: AtomicU32,
}

#[cfg(ktest)]
impl LocalApicState {
    /// Creates an in-place initializer for a `LocalApicState`.
    pub fn init() -> impl PinInit<Self> {
        pin_init!(Self {
            timer <- Timer::init(ZX_CLOCK_MONOTONIC),
            interrupt_tracker <- VcpuInterruptTracker::init(),
            lvt_timer: AtomicU32::new(LVT_MASKED),
            lvt_initial_count: AtomicU32::new(0),
            lvt_divide_config: AtomicU32::new(0),
        })
    }
}

static_assert!(size_of::<LocalApicState>() == size_of::<bindings::LocalApicState>());
static_assert!(align_of::<LocalApicState>() == align_of::<bindings::LocalApicState>());
static_assert!(offset_of!(LocalApicState, timer) == offset_of!(bindings::LocalApicState, timer));
static_assert!(
    offset_of!(LocalApicState, interrupt_tracker)
        == offset_of!(bindings::LocalApicState, interrupt_tracker)
);
static_assert!(
    offset_of!(LocalApicState, lvt_timer) == offset_of!(bindings::LocalApicState, lvt_timer)
);
static_assert!(
    offset_of!(LocalApicState, lvt_initial_count)
        == offset_of!(bindings::LocalApicState, lvt_initial_count)
);
static_assert!(
    offset_of!(LocalApicState, lvt_divide_config)
        == offset_of!(bindings::LocalApicState, lvt_divide_config)
);
