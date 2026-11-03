// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

pub mod syscall_signatures {
    include!(rustenv_path::envpath!("SYSCALL_SIGS_PATH"));
}

mod bti;
mod channel;
mod clock;
mod counter;
mod cprng;
mod debug;
mod debuglog;
mod driver;
mod event;
mod exceptions;
mod fifo;
mod futex;
mod guest;
mod handle_ops;
mod interrupt;
mod iob;
mod iommu;
mod job;
mod membarrier;
mod msi;
mod nanosleep;
mod object;
mod object_info;
mod object_property;
mod object_wait;
mod pager;
mod pmt;
mod port;
mod process;
mod profile;
mod resource;
mod restricted;
mod sampler;
mod smc;
mod socket;
mod stream;
mod system;
#[cfg(all(target_arch = "x86_64", console_enabled))]
mod system_x86;
mod task;
mod test;
mod thread;
mod ticks;
mod timer;
mod vcpu;
mod vmar;
mod vmo;

use ::debug::ltracef;
use zx_status::Status;
use zx_types::ZX_EXCP_POLICY_CODE_BAD_SYSCALL;

const LOCAL_TRACE: u32 = 0;

/// Signals a `ZX_EXCP_POLICY_CODE_BAD_SYSCALL` policy exception for an invalid syscall or vDSO
/// return address and returns `Status::BAD_SYSCALL`.
///
/// # Safety
///
/// The caller must be executing in a valid thread context after `ConstructFirstThread` with no
/// active `ChainLockTransaction` on the current CPU.
#[cold]
#[inline(never)]
// SAFETY: `rust_sys_invalid_syscall` is a unique global symbol matching the `extern "C"`
// declaration in `//zircon/kernel/lib/syscalls/syscalls.cc`.
#[unsafe(no_mangle)]
unsafe extern "C" fn rust_sys_invalid_syscall(
    num: u64,
    pc: u64,
    vdso_code_address: usize,
) -> Status {
    ltracef!("invalid syscall {} from PC {:#x} vDSO code {:#x}\n", num, pc, vdso_code_address);
    crate::kernel::thread::signal_policy_exception(ZX_EXCP_POLICY_CODE_BAD_SYSCALL, num as u32);
    Status::BAD_SYSCALL
}
