// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Main syscall dispatch routine. For every syscall in the system stamp out a separate
//! `wrapper_<name of syscall>` routine using the `do_syscall` inline function instantiated
//! by Zither-generated wrapper functions.
//!
//! The end result is a `wrapper_<syscall>` that does per syscall argument validation and
//! argument marshalling to an inner routine called `sys_<syscall>`.

use super::syscall_numbers::SYSCALL_NAME_REFS;
use crate::object::ProcessDispatcher;
use crate::userabi::valid_syscall_pc as ValidSyscallPC;
use ::debug::{ltracef, ltracef_level};
use zr::static_assert_size_and_align;
use zx_status::Status;
use zx_types::ZX_EXCP_POLICY_CODE_BAD_SYSCALL;

const LOCAL_TRACE: u32 = 0;

/// Result returned from a syscall wrapper.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SyscallResult {
    /// The assembler relies on the fact that the ABI will return this in
    /// `x0`,`x1` (arm) or `rax`,`rdx` (x86) so we use plain types here to ensure this.
    pub status: u64,
    /// Non-zero if thread was signaled.
    pub is_signaled: u64,
}

static_assert_size_and_align!(SyscallResult, 16, 8);

/// Sanitization of raw 64-bit register arguments passed from user mode.
pub mod safe_syscall_argument {
    use crate::object::HandleValue;
    use crate::user_copy::{UserInOutPtr, UserInPtr, UserOutPtr};
    use zx_types::zx_handle_t;

    /// Function arguments of types narrower than a 64-bit register are passed in a
    /// full 64-bit register or a full 64-bit stack slot.  The machine calling
    /// conventions either say that the high bits are unspecified, or that the
    /// narrow integer value is zero-extended or sign-extended as appropriate to its
    /// type or thereabouts, or doesn't specify it clearly.
    ///
    ///  * The aarch64 psABI says high bits are unspecified so the compiler is
    ///    obliged to ignore them.
    ///
    ///  * The x86-64 psABI doesn't clearly specify it (except that bool values are
    ///    zero-extended from 1 bit to 8 bits); in observed fact, compilers do
    ///    sometimes assume incoming register values have no excess high bits set.
    ///
    ///  * The RISC-V psABI says that values of types narrower than 32 bits are
    ///    extended as appropriate for their type to 32 bits, and then (they and
    ///    original 32-bit values) are zero-extended to 64 bits.
    ///
    /// Even in a case like aarch64 where the compiler is unambiguously obliged to
    /// ignore the high bits rather than assume they have been correctly zeroed or
    /// sign-extended, the kernel should not trust the compiler not to slip up here,
    /// nor otherwise allow unintended input noise from the user to have any effect
    /// whatsoever on the kernel (ideally, not even littering the spilled values in
    /// kernel stack frames differently in case those are accessible via exploits).
    ///
    /// So this trait handles sanitizing the user argument values into Rust values
    /// that are safe to trust the compiler with.
    pub trait SafeSyscallArgument {
        /// This returns a safely valid (if not trustworthy) value of type `Self` by
        /// sanitizing the incoming 64-bit register or stack value from the user of
        /// any excess high bits. This is a direct user value of type `Self` and not
        /// to be considered "safe" as an input value, but it is safely actually of
        /// type `Self` by Rust semantics rather than potentially having undefined
        /// behavior at the language level.
        fn sanitize(value: u64) -> Self;
    }

    macro_rules! impl_safe_syscall_int {
        ($($ty:ty),* $(,)?) => {
            $(
                impl SafeSyscallArgument for $ty {
                    #[inline]
                    fn sanitize(value: u64) -> Self {
                        // This will just truncate the high bits so they are sign- or
                        // zero-extended from the narrower integer type in the low bits.
                        value as Self
                    }
                }
            )*
        };
    }

    impl_safe_syscall_int!(u8, u16, u32, u64, usize, i8, i16, i32, i64, isize);

    /// `bool` arguments are not currently used, but this would make them safe.
    /// (They must still be excluded from struct layouts used via copy-in.)
    impl SafeSyscallArgument for bool {
        #[inline]
        fn sanitize(value: u64) -> Self {
            (value & 1) != 0
        }
    }

    impl SafeSyscallArgument for HandleValue {
        #[inline]
        fn sanitize(value: u64) -> Self {
            Self::new(zx_handle_t::sanitize(value))
        }
    }

    impl<T> SafeSyscallArgument for UserInPtr<T> {
        #[inline]
        fn sanitize(value: u64) -> Self {
            Self::new(core::ptr::with_exposed_provenance(usize::sanitize(value)))
        }
    }

    impl<T> SafeSyscallArgument for UserOutPtr<T> {
        #[inline]
        fn sanitize(value: u64) -> Self {
            Self::new(core::ptr::with_exposed_provenance_mut(usize::sanitize(value)))
        }
    }

    impl<T> SafeSyscallArgument for UserInOutPtr<T> {
        #[inline]
        fn sanitize(value: u64) -> Self {
            Self::new(core::ptr::with_exposed_provenance_mut(usize::sanitize(value)))
        }
    }
}

/// Conversion into the raw 64-bit value returned to user mode.
trait SyscallReturn {
    /// Converts `self` into a raw 64-bit return register value.
    fn into_raw_return(self) -> u64;
}

impl SyscallReturn for Status {
    #[inline]
    fn into_raw_return(self) -> u64 {
        i64::from(self.into_raw()) as u64
    }
}

impl SyscallReturn for Result<(), Status> {
    #[inline]
    fn into_raw_return(self) -> u64 {
        i64::from(Status::result_into_raw(self)) as u64
    }
}

impl SyscallReturn for i64 {
    #[inline]
    fn into_raw_return(self) -> u64 {
        self as u64
    }
}

impl SyscallReturn for u64 {
    #[inline]
    fn into_raw_return(self) -> u64 {
        self
    }
}

impl SyscallReturn for u32 {
    #[inline]
    fn into_raw_return(self) -> u64 {
        u64::from(self)
    }
}

impl SyscallReturn for i32 {
    #[inline]
    fn into_raw_return(self) -> u64 {
        i64::from(self) as u64
    }
}

impl SyscallReturn for usize {
    #[inline]
    fn into_raw_return(self) -> u64 {
        self as u64
    }
}

/// Signals a `ZX_EXCP_POLICY_CODE_BAD_SYSCALL` policy exception for an invalid syscall or vDSO
/// return address and returns `Status::BAD_SYSCALL`.
#[cold]
#[inline(never)]
fn sys_invalid_syscall(num: u64, pc: u64, vdso_code_address: usize) -> Status {
    ltracef!("invalid syscall {} from PC {:#x} vDSO code {:#x}\n", num, pc, vdso_code_address);
    crate::kernel::thread::signal_policy_exception(ZX_EXCP_POLICY_CODE_BAD_SYSCALL, num as u32);
    Status::BAD_SYSCALL
}

/// Returns the interned ktrace string for `syscall_num`, or `"[out of range]"` if invalid.
#[inline]
fn syscall_name_ref(syscall_num: u64) -> &'static crate::ktrace_rs::InternedString {
    if let Some(&name_ref) = SYSCALL_NAME_REFS.get(syscall_num as usize) {
        return name_ref;
    }
    core::hint::cold_path();
    crate::ktrace_rs::resolve_string!("[out of range]")
}

#[cold]
#[inline(never)]
fn ktrace_syscall_begin(syscall_num: u64) {
    crate::ktrace_rs::duration_begin!("kernel:syscall", (syscall_name_ref(syscall_num)));
}

#[cold]
#[inline(never)]
fn ktrace_syscall_end(syscall_num: u64) {
    crate::ktrace_rs::duration_end!("kernel:syscall", (syscall_name_ref(syscall_num)));
}

/// Try to do as much as possible in the shared preamble code to maximize code reuse
/// between syscalls.
///
/// Interrupts must be disabled on entry (for the ktrace and per-CPU stats calls) and
/// are enabled on exit to maintain kernel preemptiveness.
#[inline(never)]
fn do_syscall_pre(syscall_num: u64) -> usize {
    if crate::ktrace_rs::category_enabled!("kernel:syscall") {
        ktrace_syscall_begin(syscall_num);
    }

    crate::kernel::stats::inc_syscalls();

    // re-enable interrupts to maintain kernel preemptiveness
    // This must be done after the above ktrace_syscall_begin call, and after the
    // above inc_syscalls call as it also calls curr_cpu_num.
    crate::arch_rs::enable_ints();

    ProcessDispatcher::with_current(|up| up.vdso_code_address())
}

/// Shared syscall postamble that disables interrupts, ends the ktrace duration, and checks for
/// pending thread signals.
#[inline(never)]
fn do_syscall_post(ret: u64, syscall_num: u64) -> SyscallResult {
    ltracef_level!(2, "t {:p} ret {:#x}\n", crate::kernel::thread::current_get(), ret);

    // Disable interrupts on the way out before checking thread signals.
    //
    // To avoid a situation where fail to process a thread signal (the "lost wakeup" problem), it's
    // critical that once we've check for thread signals, we do not enable interrupts until we have
    // either processed all pending signals or we have returned to user mode.
    //
    // Also, disable interrupts before the ktrace_syscall_end call below.
    crate::arch_rs::disable_ints();

    if crate::ktrace_rs::category_enabled!("kernel:syscall") {
        ktrace_syscall_end(syscall_num);
    }

    // The assembler caller will re-disable interrupts at the appropriate time.
    SyscallResult {
        status: ret,
        is_signaled: u64::from(crate::kernel::thread::current_is_signaled()),
    }
}

/// Stamped out syscall veneer routine for every syscall. Try to maximize shared code by forcing
/// most of the setup and teardown code into non-inlined preamble and postamble code.
///
/// N.B. Interrupts must be disabled on entry and they will be disabled on exit.
/// The reason is the two calls to `curr_cpu_num` in the ktrace calls: we
/// don't want the cpu changing during the call.
///
/// # Safety
///
/// Must only be called on the syscall path of the current user thread with interrupts disabled.
#[inline(always)]
unsafe fn do_syscall<F: FnOnce() -> u64>(
    syscall_num: u64,
    pc: u64,
    valid_pc: fn(usize) -> bool,
    make_call: F,
) -> SyscallResult {
    // Call the shared preamble code
    let vdso_code_address = do_syscall_pre(syscall_num);

    ltracef_level!(
        2,
        "t {:p} syscall {} ip/pc {:#x}\n",
        crate::kernel::thread::current_get(),
        syscall_name_ref(syscall_num).as_c_str().to_str().unwrap_or(""),
        pc
    );

    // Validate the user space program counter originated from the vdso at the proper location,
    // otherwise call through to the invalid syscall handler
    let ret = if !valid_pc((pc as usize).wrapping_sub(vdso_code_address)) {
        core::hint::cold_path();
        sys_invalid_syscall(syscall_num, pc, vdso_code_address).into_raw_return()
    } else {
        // Per syscall inlined routine to marshall args appropriately
        make_call()
    };

    // Call through to the shared postamble code
    do_syscall_post(ret, syscall_num)
}

/// Called when an out of bounds syscall number is passed from user space.
///
/// # Safety
///
/// Must only be called from the architecture syscall entry path on a user thread with interrupts
/// disabled.
// SAFETY: Exported symbol called only from the architecture assembly syscall dispatchers.
#[unsafe(no_mangle)]
unsafe extern "C" fn unknown_syscall(syscall_num: u64, pc: u64) -> SyscallResult {
    // SAFETY: The caller upholds the `do_syscall` contract: this is the syscall path of the
    // current user thread and interrupts are disabled.
    unsafe {
        do_syscall(
            syscall_num,
            pc,
            |_| false,
            || -> u64 {
                unreachable!();
                #[allow(unreachable_code)]
                {
                    Status::INTERNAL.into_raw_return()
                }
            },
        )
    }
}

/// Autogenerated per-syscall wrapper functions.
pub mod kernel_wrappers {
    include!(rustenv_path::envpath!("SYSCALL_KERNEL_WRAPPERS_PATH"));
}
