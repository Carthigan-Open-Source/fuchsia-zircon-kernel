// Copyright 2021 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Facade for the arm64 Debug Access Port (DAP) driver in `dap.cc`.

use core::mem::offset_of;

use libc::stdio::FILE;
use zx_status::Status;
use zx_types::zx_status_t;

use crate::kernel::types::cpu_num_t;

unsafe extern "C" {
    fn cpp_arm64_dap_is_enabled() -> bool;
    fn cpp_arm64_dap_read_processor_state(
        victim: cpu_num_t,
        state: *mut Arm64DapProcessorState,
    ) -> zx_status_t;
    fn cpp_arm64_dap_processor_state_dump(state: *const Arm64DapProcessorState, fp: *mut FILE);
}

/// The register state of a CPU read through its DAP (`arm64_dap_processor_state`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Arm64DapProcessorState {
    pub r: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub cpsr: u64,
    pub edscr: u32,

    pub esr_el1: u64,
    pub far_el1: u64,
    pub elr_el1: u64,

    pub esr_el2: u64,
    pub far_el2: u64,
    pub elr_el2: u64,
}

// `arm64_ffi.cc` asserts the same layout for the C++ `arm64_dap_processor_state`.
zr::static_assert!(size_of::<Arm64DapProcessorState>() == 328);
zr::static_assert!(align_of::<Arm64DapProcessorState>() == 8);
zr::static_assert!(offset_of!(Arm64DapProcessorState, r) == 0);
zr::static_assert!(offset_of!(Arm64DapProcessorState, sp) == 248);
zr::static_assert!(offset_of!(Arm64DapProcessorState, pc) == 256);
zr::static_assert!(offset_of!(Arm64DapProcessorState, cpsr) == 264);
zr::static_assert!(offset_of!(Arm64DapProcessorState, edscr) == 272);
zr::static_assert!(offset_of!(Arm64DapProcessorState, esr_el1) == 280);
zr::static_assert!(offset_of!(Arm64DapProcessorState, far_el1) == 288);
zr::static_assert!(offset_of!(Arm64DapProcessorState, elr_el1) == 296);
zr::static_assert!(offset_of!(Arm64DapProcessorState, esr_el2) == 304);
zr::static_assert!(offset_of!(Arm64DapProcessorState, far_el2) == 312);
zr::static_assert!(offset_of!(Arm64DapProcessorState, elr_el2) == 320);

impl Arm64DapProcessorState {
    /// bits [9:8] of EDSCR is the EL level of the cpu
    #[inline]
    pub fn get_el_level(&self) -> u8 {
        ((self.edscr >> 8) & 0x3) as u8
    }

    /// Prints the register state to `fp`.
    ///
    /// # Safety
    ///
    /// `fp` must point to a valid `FILE` for the duration of the call.
    #[inline]
    pub unsafe fn dump(&self, fp: *mut FILE) {
        // SAFETY: `self` is a valid shared reference, and the caller guarantees `fp` points to a
        // valid `FILE`.
        unsafe { cpp_arm64_dap_processor_state_dump(self, fp) }
    }
}

/// Returns true if DAP ports have been detected and initialized for all the CPUs.
#[inline]
pub fn arm64_dap_is_enabled() -> bool {
    // SAFETY: Reads the DAP driver's initialization state with no caller preconditions.
    unsafe { cpp_arm64_dap_is_enabled() }
}

/// Attempt to use the DAP debugger interface to put the victim cpu into
/// the debug state and get a snapshot of its register state.
///
/// NOTE: will leave the cpu in a stuck state. Also makes no attempt to validate
/// that the current cpu is the victim cpu. Suggest pinning the code to a single
/// cpu that is something other than the victim.
///
/// # Safety
///
/// - `victim` must be less than `max_num_cpus()`.
/// - `victim` must not be the calling CPU, and the caller must not be able to migrate to `victim`
///   for the duration of the call.
/// - A current `Thread` must be initialized on the calling CPU, and either interrupts/preemption
///   must already be disabled or the caller must be in a thread context where
///   `AutoPreemptDisabler` re-enabling preemption on return is valid.
/// - No concurrent caller may invoke `arm64_dap_read_processor_state` for the same `victim`.
/// - This must only be called during a terminal kernel panic where permanently halting `victim`
///   into hardware debug state and clobbering its `x0` register cannot violate safety invariants
///   on `victim`.
#[inline]
pub unsafe fn arm64_dap_read_processor_state(
    victim: cpu_num_t,
) -> Result<Arm64DapProcessorState, Status> {
    let mut state = Arm64DapProcessorState::default();
    // SAFETY: `state` is valid and exclusively borrowed, and the caller upholds the `victim`
    // bounds, non-self/no-migration, `AutoPreemptDisabler`, exclusivity, and terminal-panic
    // preconditions.
    Status::ok(unsafe { cpp_arm64_dap_read_processor_state(victim, &mut state) })?;
    Ok(state)
}
