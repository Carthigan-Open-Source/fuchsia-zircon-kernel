// Copyright 2018 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

/// Test arch enable/disable interrupt routines.
#[cfg(ktest)]
#[unittest::suite(name = "interrupt_tests_rust")]
mod interrupt_disable_tests {
    use unittest::{assert_eq, expect_eq};

    use crate::arch_rs::{
        InterruptDisableGuard, InterruptSavedState, arch_interrupt_restore, arch_interrupt_save,
        disable_ints, enable_ints, ints_disabled,
    };

    /// interrupt_disable_test
    #[test]
    fn interrupt_disable_test() {
        // make sure ints are disabled and that a simple enable/disable tracks
        assert_eq!(false, ints_disabled());
        disable_ints();
        expect_eq!(true, ints_disabled());
        enable_ints();
        assert_eq!(false, ints_disabled());
    }

    /// interrupt_save_restore_test
    #[test]
    fn interrupt_save_restore_test() {
        // validate that a simple save/restore works
        {
            assert_eq!(false, ints_disabled());
            let state: InterruptSavedState = arch_interrupt_save();
            expect_eq!(true, ints_disabled());
            arch_interrupt_restore(state);
            assert_eq!(false, ints_disabled());
        }

        // validate that a nested save/restore works
        {
            assert_eq!(false, ints_disabled());
            let state: InterruptSavedState = arch_interrupt_save();
            expect_eq!(true, ints_disabled());
            let state2: InterruptSavedState = arch_interrupt_save();
            expect_eq!(true, ints_disabled());
            arch_interrupt_restore(state2);
            expect_eq!(true, ints_disabled());
            arch_interrupt_restore(state);
            assert_eq!(false, ints_disabled());
        }
    }

    /// interrupt_save_restore_guard_test
    #[test]
    fn interrupt_save_restore_guard_test() {
        // validate that a save/restore guard works
        assert_eq!(false, ints_disabled());
        {
            let _irqd = InterruptDisableGuard::new();
            expect_eq!(true, ints_disabled());
        }
        assert_eq!(false, ints_disabled());

        // validate that a nested guard works
        {
            let _irqd = InterruptDisableGuard::new();
            expect_eq!(true, ints_disabled());
            {
                let _irqd2 = InterruptDisableGuard::new();
                expect_eq!(true, ints_disabled());
            }
            expect_eq!(true, ints_disabled());
        }
        assert_eq!(false, ints_disabled());

        // validate that early drop reenables interrupts
        {
            let irqd = InterruptDisableGuard::new();
            expect_eq!(true, ints_disabled());
            drop(irqd);
            expect_eq!(false, ints_disabled());
        }
        assert_eq!(false, ints_disabled());

        // validate that nested early drop works
        {
            let _irqd = InterruptDisableGuard::new();
            expect_eq!(true, ints_disabled());
            {
                let irqd2 = InterruptDisableGuard::new();
                expect_eq!(true, ints_disabled());
                drop(irqd2);
                expect_eq!(true, ints_disabled());
            }
            expect_eq!(true, ints_disabled());
        }
        assert_eq!(false, ints_disabled());
    }
}

/// Test the native arch per-CPU accessors; `interrupt_tests_rust` has the C++-mirror cases.
#[cfg(ktest)]
#[unittest::suite(name = "interrupt_disable_rust")]
mod interrupt_disable_rust {
    use unittest::{assert_true, expect_eq, expect_true};

    #[cfg(target_arch = "x86_64")]
    use crate::arch_rs::max_num_cpus;
    use crate::arch_rs::{
        InterruptDisableGuard, blocking_disallowed, curr_cpu_num, get_curr_percpu,
        get_restricted_flag, set_blocking_disallowed, set_restricted_flag,
    };
    use crate::kernel::percpu::PerCpu;

    /// blocking_disallowed_round_trip_test
    #[test]
    fn blocking_disallowed_round_trip_test() {
        // Stay on this CPU while its flag is changed, and put the flag back afterwards.
        let _irqd = InterruptDisableGuard::new();
        let original = blocking_disallowed();
        set_blocking_disallowed(!original);
        expect_eq!(!original, blocking_disallowed());
        set_blocking_disallowed(original);
        expect_eq!(original, blocking_disallowed());
    }

    /// restricted_flag_round_trip_test
    #[test]
    fn restricted_flag_round_trip_test() {
        // Stay on this CPU while its flag is changed, and put the flag back afterwards.
        let _irqd = InterruptDisableGuard::new();
        // SAFETY: This runs on a kernel thread, so the calling CPU's per-CPU state is initialized.
        let original = unsafe { get_restricted_flag() };
        // SAFETY: Per-CPU state is initialized on this kernel thread, `_irqd` keeps interrupts
        // disabled (preventing CPU migration and preemption), and the test stays in kernel mode
        // without returning to user mode and restores `original` below before `_irqd` drops.
        unsafe { set_restricted_flag(!original) };
        // SAFETY: As above.
        expect_eq!(!original, unsafe { get_restricted_flag() });
        // SAFETY: Restores the original restricted-mode flag on this CPU while interrupts are
        // still disabled.
        unsafe { set_restricted_flag(original) };
        // SAFETY: As above.
        expect_eq!(original, unsafe { get_restricted_flag() });
    }

    /// curr_percpu_test
    #[test]
    fn curr_percpu_test() {
        // Stay on this CPU while its number and per-CPU struct are compared.
        let _irqd = InterruptDisableGuard::new();
        let cpu = curr_cpu_num();
        // Only x86 guarantees that every started CPU's number is below `max_num_cpus()`.
        #[cfg(target_arch = "x86_64")]
        expect_true!(cpu < max_num_cpus());
        assert_true!((cpu as usize) < PerCpu::processor_count());
        // SAFETY: The `assert_true!` above checked `cpu < PerCpu::processor_count()`.
        let indexed = unsafe { PerCpu::get(cpu) };
        expect_true!(core::ptr::eq(get_curr_percpu(), indexed));
    }
}
