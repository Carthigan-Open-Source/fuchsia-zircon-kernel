// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Unit tests for the lockup detector.

/// lockup_detector tests
#[unittest::suite(name = "lockup_detector")]
mod lockup_detector_tests {
    use core::ffi::{CStr, c_int, c_void};
    use core::mem::DropGuard;
    use core::ptr;
    use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use boot_options::BootOptions;
    #[cfg(target_arch = "aarch64")]
    use fbl::NameArray;
    use kalloc::prelude::*;
    use libc::stdio::StringFile;
    #[cfg(target_arch = "aarch64")]
    use unittest::{assert_eq, assert_err, assert_false, assert_ok, assert_true, unwrap_some};
    use unittest::{
        expect_eq, expect_false, expect_ge, expect_le, expect_lt, expect_true, subtest,
        test_helper, unwrap_ok,
    };
    use zr::defer;
    #[cfg(target_arch = "aarch64")]
    use zx_status::Status;
    #[cfg(target_arch = "aarch64")]
    use zx_types::ZX_MAX_NAME_LEN;

    #[cfg(target_arch = "aarch64")]
    use crate::arch_rs::arm64::dap::Arm64DapProcessorState;
    #[cfg(target_arch = "aarch64")]
    use crate::arch_rs::arm64::vm::is_kernel_address;
    use crate::arch_rs::{InterruptDisableGuard, curr_cpu_num as arch_curr_cpu_num};
    #[cfg(target_arch = "aarch64")]
    use crate::backtrace::Backtrace;
    use crate::kernel::mp::{cpu_num_to_mask, get_online_mask};
    use crate::kernel::percpu::PerCpu;
    use crate::kernel::scheduler::{self, TryDumpResult};
    use crate::kernel::thread::{AutoPreemptDisabler, DEFAULT_PRIORITY, ThreadPtr, create_etc};
    use crate::kernel::types::{INVALID_CPU, cpu_num_t};
    use crate::lockup_detector::diagnostics::{self, FailureSeverity};
    use crate::lockup_detector::{
        CriticalSectionLockupChecker, LockupDetectorState, check_peer_cpu, credit_sleep_duration,
        idle_enter_on, lockup_begin, lockup_end, lockup_timed_begin, lockup_timed_end,
    };
    use crate::platform_rs::timer::{
        DurationBoot, InstantBoot, InstantMono, current_boot_time, current_mono_time,
        timer_current_boot_ticks, zx_msec, zx_sec,
    };
    #[cfg(target_arch = "aarch64")]
    use crate::vm::arch_vm_aspace::{ARCH_MMU_FLAG_PERM_READ, ARCH_MMU_FLAG_PERM_WRITE};
    #[cfg(target_arch = "aarch64")]
    use crate::vm::pmm::ALLOC_FLAG_ANY;
    #[cfg(target_arch = "aarch64")]
    use crate::vm::vm_address_region;
    #[cfg(target_arch = "aarch64")]
    use crate::vm::vm_aspace::VmAspace;
    #[cfg(target_arch = "aarch64")]
    use crate::vm::vm_object_paged::VmObjectPaged;

    /// Nested untimed critical sections only track the outermost one.
    #[test]
    fn nested_critical_section() {
        let _ap_disabler = AutoPreemptDisabler::new();

        // For the context of this test, use the maximum threshold to prevent the detector from
        // "firing".
        let orig = CriticalSectionLockupChecker::threshold_ticks();
        let _cleanup = defer(move || CriticalSectionLockupChecker::set_threshold_ticks(orig));
        CriticalSectionLockupChecker::set_threshold_ticks(i64::MAX);

        let state = LockupDetectorState::get(arch_curr_cpu_num());
        let cs_state = &state.critical_section;

        expect_eq!(0, cs_state.depth.load(Ordering::Relaxed));
        expect_eq!(0, cs_state.begin_ticks.load(Ordering::Relaxed));

        const OUTER: &CStr = c"NestedCriticalSectionTest-outer";
        // SAFETY: Preemption is disabled by `_ap_disabler`, and the call is balanced below.
        unsafe { lockup_begin(OUTER) };
        expect_eq!(1, cs_state.depth.load(Ordering::Relaxed));
        expect_eq!(0, cs_state.begin_ticks.load(Ordering::Relaxed));
        expect_eq!(cs_state.name.load(Ordering::Relaxed).cast_const(), OUTER.as_ptr());

        const INNER: &CStr = c"NestedCriticalSectionTest-inner";
        // SAFETY: Preemption is disabled by `_ap_disabler`, and the call is balanced below.
        unsafe { lockup_begin(INNER) };
        expect_eq!(2, cs_state.depth.load(Ordering::Relaxed));
        // No change because only the outermost critical section is tracked.
        expect_eq!(0, cs_state.begin_ticks.load(Ordering::Relaxed));
        expect_eq!(cs_state.name.load(Ordering::Relaxed).cast_const(), OUTER.as_ptr());

        // SAFETY: Preemption is disabled by `_ap_disabler`; balances `lockup_begin(INNER)`.
        unsafe { lockup_end() };
        expect_eq!(1, cs_state.depth.load(Ordering::Relaxed));
        expect_eq!(0, cs_state.begin_ticks.load(Ordering::Relaxed));
        expect_eq!(cs_state.name.load(Ordering::Relaxed).cast_const(), OUTER.as_ptr());

        // SAFETY: Preemption is disabled by `_ap_disabler`; balances `lockup_begin(OUTER)`.
        unsafe { lockup_end() };
        expect_eq!(0, cs_state.depth.load(Ordering::Relaxed));
        expect_eq!(0, cs_state.begin_ticks.load(Ordering::Relaxed));
        expect_eq!(cs_state.name.load(Ordering::Relaxed), ptr::null_mut());
    }

    /// Nested timed critical sections only time the outermost one.
    #[test]
    fn nested_timed_critical_section() {
        let _ap_disabler = AutoPreemptDisabler::new();

        // For the context of this test, use the maximum threshold to prevent the detector from
        // "firing".
        let orig = CriticalSectionLockupChecker::threshold_ticks();
        let _cleanup = defer(move || CriticalSectionLockupChecker::set_threshold_ticks(orig));
        CriticalSectionLockupChecker::set_threshold_ticks(i64::MAX);

        let state = LockupDetectorState::get(arch_curr_cpu_num());
        let cs_state = &state.critical_section;

        expect_eq!(0, cs_state.depth.load(Ordering::Relaxed));
        expect_eq!(0, cs_state.begin_ticks.load(Ordering::Relaxed));

        let now = timer_current_boot_ticks().0;

        const OUTER: &CStr = c"NestedTimedCriticalSectionTest-outer";
        // SAFETY: Preemption is disabled by `_ap_disabler`, and the call is balanced below.
        unsafe { lockup_timed_begin(OUTER) };
        expect_eq!(1, cs_state.depth.load(Ordering::Relaxed));

        let begin_ticks = cs_state.begin_ticks.load(Ordering::Relaxed);
        expect_ge!(cs_state.begin_ticks.load(Ordering::Relaxed), now);
        expect_eq!(cs_state.name.load(Ordering::Relaxed).cast_const(), OUTER.as_ptr());

        const INNER: &CStr = c"NestedTimedCriticalSectionTest-inner";
        // SAFETY: Preemption is disabled by `_ap_disabler`, and the call is balanced below.
        unsafe { lockup_timed_begin(INNER) };
        expect_eq!(2, cs_state.depth.load(Ordering::Relaxed));

        // No change because only the outermost critical section is tracked.
        expect_eq!(begin_ticks, cs_state.begin_ticks.load(Ordering::Relaxed));
        expect_eq!(cs_state.name.load(Ordering::Relaxed).cast_const(), OUTER.as_ptr());

        // SAFETY: Preemption is disabled by `_ap_disabler`; balances `lockup_timed_begin(INNER)`.
        unsafe { lockup_timed_end() };
        expect_eq!(1, cs_state.depth.load(Ordering::Relaxed));

        expect_eq!(begin_ticks, cs_state.begin_ticks.load(Ordering::Relaxed));
        expect_eq!(cs_state.name.load(Ordering::Relaxed).cast_const(), OUTER.as_ptr());

        // SAFETY: Preemption is disabled by `_ap_disabler`; balances `lockup_timed_begin(OUTER)`.
        unsafe { lockup_timed_end() };
        expect_eq!(0, cs_state.depth.load(Ordering::Relaxed));
        expect_eq!(0, cs_state.begin_ticks.load(Ordering::Relaxed));
        expect_eq!(cs_state.name.load(Ordering::Relaxed), ptr::null_mut());
    }

    /// `get_backtrace_from_dap_state` validates the SCSP and never crosses a page boundary.
    #[test]
    fn get_backtrace_from_dap_state() {
        #[cfg(not(target_arch = "aarch64"))]
        kprint::kprintln!("this is an arm64-only test, skipping");

        #[cfg(target_arch = "aarch64")]
        {
            const PC: u64 = 0xffffffff10000000;
            const LR: u64 = 0xffffffff10000001;
            const EDSCR_EL0: u32 = 0x3053a13;
            const EDSCR_EL1: u32 = 0x3053d13;

            // A DAP state at `PC`/`LR` in the exception level `edscr` encodes, with `scsp` in x18.
            let dap_state = |edscr: u32, scsp: u64| {
                let mut r = [0u64; 31];
                r[18] = scsp;
                r[30] = LR;
                Arm64DapProcessorState { r, pc: PC, edscr, ..Default::default() }
            };

            // CPU is in EL0.
            {
                let state = dap_state(EDSCR_EL0, 0);
                let mut bt = Backtrace::new();
                // SAFETY: `state` is in EL0, so `scsp` is never dereferenced.
                assert_err!(
                    unsafe { diagnostics::get_backtrace_from_dap_state(&state, &mut bt) },
                    Status::BAD_STATE
                );
                assert_eq!(0, bt.size());
            }

            #[test_helper]
            fn check_backtrace(
                bt: &Backtrace,
                size: usize,
                slot0: usize,
                slot1: usize,
                top_of_stack_value: usize,
            ) -> bool {
                assert_eq!(size, bt.size());
                expect_eq!(slot0, bt.data()[0]);
                expect_eq!(slot1, bt.data()[1]);
                for (offset, &addr) in bt.data()[2..size].iter().enumerate() {
                    expect_eq!(top_of_stack_value - offset, addr);
                }
            }

            // Misaligned SCSP.
            {
                let state = dap_state(EDSCR_EL1, 0xffff0000172cc4b1);
                let mut bt = Backtrace::new();
                // SAFETY: `scsp` is misaligned, so `get_backtrace_from_dap_state` returns before
                // dereferencing it.
                assert_err!(
                    unsafe { diagnostics::get_backtrace_from_dap_state(&state, &mut bt) },
                    Status::INVALID_ARGS
                );
                expect_true!(check_backtrace(&bt, 2, PC as usize, LR as usize, 0));
            }

            // Null SCSP.
            {
                let state = dap_state(EDSCR_EL1, 0x0);
                let mut bt = Backtrace::new();
                // SAFETY: `scsp` is null, so `get_backtrace_from_dap_state` returns before
                // dereferencing it.
                assert_err!(
                    unsafe { diagnostics::get_backtrace_from_dap_state(&state, &mut bt) },
                    Status::INVALID_ARGS
                );
                expect_true!(check_backtrace(&bt, 2, PC as usize, LR as usize, 0));
            }

            // SCSP is not a kernel address.
            {
                let state = dap_state(EDSCR_EL1, 0xdc050800);
                assert_false!(is_kernel_address(state.r[18] as usize));
                let mut bt = Backtrace::new();
                // SAFETY: `scsp` is outside kernel address space, so `get_backtrace_from_dap_state`
                // returns before dereferencing it.
                assert_err!(
                    unsafe { diagnostics::get_backtrace_from_dap_state(&state, &mut bt) },
                    Status::OUT_OF_RANGE
                );
                expect_true!(check_backtrace(&bt, 2, PC as usize, LR as usize, 0));
            }

            // Create a region of four pages.  The middle two are mapped and the ends are "holes".
            const REGION_SIZE: usize = page::SIZE * 4;
            const VMO_SIZE: usize = page::SIZE * 2;
            const VMAR_FLAGS: u32 = vm_address_region::flag::CAN_MAP_SPECIFIC
                | vm_address_region::flag::CAN_MAP_READ
                | vm_address_region::flag::CAN_MAP_WRITE;
            const NAME: NameArray<ZX_MAX_NAME_LEN> = NameArray::from_bytes(b"lockup_detector test");
            let root_vmar = unwrap_some!(VmAspace::kernel_aspace().root_vmar());
            let vmar = unwrap_ok!(root_vmar.create_sub_vmar(0, REGION_SIZE, 0, VMAR_FLAGS, &NAME));
            let vmar = DropGuard::new(vmar, |vmar| {
                let _ = vmar.destroy();
            });

            // Create a VMO of two pages and map it in the middle.
            //
            //         mapping.base()
            //         V
            // [-hole-][page-1][page-2][-hole-]
            // ^
            // vmar.base()
            //
            let vmo = unwrap_ok!(VmObjectPaged::create(
                ALLOC_FLAG_ANY,
                VmObjectPaged::ALWAYS_PINNED,
                VMO_SIZE as u64
            ));
            let mapping_result = unwrap_ok!(vmar.create_vm_mapping_no_overwrite(
                page::SIZE,
                VMO_SIZE,
                0,
                vm_address_region::flag::SPECIFIC,
                VmObjectPaged::into_vm_object(vmo),
                0,
                ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_WRITE,
            ));
            // Eagerly fault in the pages.
            assert_ok!(mapping_result.mapping.map_range(0, VMO_SIZE, true, false));

            // Fill the two middle pages with some "return addresses".
            let num_elements = VMO_SIZE / size_of::<usize>();
            let p = core::ptr::with_exposed_provenance_mut::<usize>(mapping_result.base);
            for i in 0..num_elements {
                // SAFETY: `p` points to `num_elements` mapped, writable, pointer-aligned slots that
                // nothing else references while this test runs.
                unsafe { p.add(i).write(i) };
            }

            // SCSP points to middle of an unmapped region.
            //
            // [-hole-][page-1][page-2][-hole-]
            //    ^
            {
                let state = dap_state(EDSCR_EL1, (vmar.base().0 + 64) as u64);
                assert_true!(is_kernel_address(state.r[18] as usize));
                let mut bt = Backtrace::new();
                // SAFETY: `scsp - 8` lies in the unmapped hole, so `arm64_mmu_translate` fails
                // before any memory read occurs.
                assert_err!(
                    unsafe { diagnostics::get_backtrace_from_dap_state(&state, &mut bt) },
                    Status::NOT_FOUND
                );
                expect_true!(check_backtrace(&bt, 2, PC as usize, LR as usize, 0));
            }

            // SCSP points to the first address of an unmapped page that follows a mapped page.
            //
            // [-hole-][page-1][page-2][-hole-]
            //                         ^
            {
                let state = dap_state(EDSCR_EL1, (vmar.base().0 + page::SIZE * 3) as u64);
                assert_true!(is_kernel_address(state.r[18] as usize));
                let mut bt = Backtrace::new();
                // See that we get a full backtrace.  The fact that SCSP pointed at an unmapped
                // page didn't matter because it was post-increment semantics (it was pointing at
                // an empty slot).
                // SAFETY: `scsp - 8` is the last slot of `page-2`, which is mapped, initialized
                // kernel RAM disjoint from `bt`.
                assert_ok!(unsafe { diagnostics::get_backtrace_from_dap_state(&state, &mut bt) });
                // SAFETY: The slot before `r[18]` is the last slot of `page-2`, which is mapped and
                // was filled in above.
                let top_of_stack_value = unsafe {
                    core::ptr::with_exposed_provenance::<usize>(state.r[18] as usize).sub(1).read()
                };
                expect_true!(check_backtrace(
                    &bt,
                    Backtrace::MAX_SIZE,
                    PC as usize,
                    LR as usize,
                    top_of_stack_value
                ));
            }

            // SCS crosses a page boundary.  See that the backtrace does not.
            //
            // [-hole-][page-1][page-2][-hole-]
            //                  ^
            {
                let state = dap_state(EDSCR_EL1, (vmar.base().0 + page::SIZE * 2 + 16) as u64);
                assert_true!(is_kernel_address(state.r[18] as usize));
                let mut bt = Backtrace::new();
                // SAFETY: `state.r[18]` is at offset `+ 16` (`2 * size_of::<usize>()`) into
                // `page-2`, so `scsp - 8` (`state.r[18] - size_of::<usize>()`) lies in `page-2`,
                // which is mapped, initialized kernel RAM disjoint from `bt`.
                assert_ok!(unsafe { diagnostics::get_backtrace_from_dap_state(&state, &mut bt) });
                // SAFETY: `state.r[18]` is at offset `+ 16` (`2 * size_of::<usize>()`) into
                // `page-2`, so `.sub(1)` remains `usize`-aligned and in bounds of `page-2`, which
                // is mapped and was filled in above.
                let top_of_stack_value = unsafe {
                    core::ptr::with_exposed_provenance::<usize>(state.r[18] as usize).sub(1).read()
                };
                expect_true!(check_backtrace(&bt, 4, PC as usize, LR as usize, top_of_stack_value));
            }

            // Unmapped page, followed by small SCS (less than Backtrace::MAX_SIZE).
            //
            // [-hole-][page-1][page-2][-hole-]
            //           ^
            {
                let state = dap_state(EDSCR_EL1, (vmar.base().0 + page::SIZE + 16) as u64);
                assert_true!(is_kernel_address(state.r[18] as usize));
                let mut bt = Backtrace::new();
                // SAFETY: `state.r[18]` is at offset `+ 16` (`2 * size_of::<usize>()`) into
                // `page-1`, so `scsp - 8` (`state.r[18] - size_of::<usize>()`) lies in `page-1`,
                // which is mapped, initialized kernel RAM disjoint from `bt`.
                assert_ok!(unsafe { diagnostics::get_backtrace_from_dap_state(&state, &mut bt) });
                // SAFETY: `state.r[18]` is at offset `+ 16` (`2 * size_of::<usize>()`) into
                // `page-1`, so `.sub(1)` remains `usize`-aligned and in bounds of `page-1`, which
                // is mapped and was filled in above.
                let top_of_stack_value = unsafe {
                    core::ptr::with_exposed_provenance::<usize>(state.r[18] as usize).sub(1).read()
                };
                expect_true!(check_backtrace(&bt, 4, PC as usize, LR as usize, top_of_stack_value));
            }
        }
    }

    fn bytes_contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    /// `try_dump_with_active_thread_to` fails fast when `queue_lock_` is held.
    #[test]
    fn try_dump_scheduler_when_queue_lock_held() {
        let mut dump_buf: kalloc::Box<[u8]> =
            unwrap_ok!(kalloc::Box::try_new_zeroed_init_slice(4096));

        const SELF_HELD_TIMEOUT_NS: i64 = zx_msec(500);
        let (
            held_zero_res,
            held_nonzero_res,
            held_nonzero_elapsed,
            free_zero_res,
            free_zero_saw_self_holder,
            free_zero_has_expected,
            free_res,
            dump_len,
        ) = {
            let _irqd = InterruptDisableGuard::new();
            let sched = &PerCpu::get_current().scheduler;
            let raw_lock = sched.queue_lock().raw_mutex();
            const TAG: ksync::SourceTag =
                ksync::SourceTag::from_cstr(c"LockupDetectorSelfHeldQueueLock");

            // SAFETY: Interrupts are disabled by `_irqd`, this CPU does not hold `queue_lock_`,
            // and `_unlock` immediately below pairs this with `raw_lock.release()` on this CPU
            // before `_irqd` re-enables interrupts.
            unsafe { raw_lock.acquire(TAG) };
            let _unlock = defer(|| {
                // SAFETY: Interrupts remain disabled, `raw_lock` is still held by this same CPU
                // from the `acquire` above with no intervening release, no borrows of
                // `queue_lock_`-guarded data exist, and the backing `'static` `PerCpu` stays live
                // until `release()` returns.
                unsafe { raw_lock.release() };
            });

            let mut held_zero = TryDumpResult::Dumped;
            let mut held_nonzero = TryDumpResult::Dumped;
            let mut held_nonzero_elapsed = 0i64;
            {
                let mut file = StringFile::new(&mut dump_buf);
                file.with_file(|f| {
                    // SAFETY: `f.as_mut_ptr()` points to a valid, aligned, initialized `FILE`
                    // backed by `StringFile` (with immutable `write`/`ptr` for `with_file`), whose
                    // `write` callback only copies into `dump_buf` without touching scheduler
                    // state or re-enabling interrupts.
                    held_zero = unsafe {
                        sched.try_dump_with_active_thread_to(f.as_mut_ptr(), DurationBoot(0))
                    };
                    let start = current_boot_time();
                    // SAFETY: Same as above; exercises immediate self-held fail-fast with a
                    // non-zero timeout (500 ms stays well below the 3 s heartbeat OOPS threshold).
                    held_nonzero = unsafe {
                        sched.try_dump_with_active_thread_to(
                            f.as_mut_ptr(),
                            DurationBoot(SELF_HELD_TIMEOUT_NS),
                        )
                    };
                    held_nonzero_elapsed = current_boot_time().0.saturating_sub(start.0);
                });
            }

            drop(_unlock);

            // Verify zero timeout still performs one attempt and succeeds when unlocked.
            // Retry briefly in case a peer CPU transiently acquires this CPU's `queue_lock_`
            // (e.g., `unblock`, `steal_work`, or `project_cpu_stats`).
            let retry_deadline = InstantBoot(current_boot_time().0.saturating_add(zx_msec(50)));
            let mut free_zero = TryDumpResult::HolderUnknown;
            let mut free_zero_saw_self_holder = false;
            let mut free_zero_has_expected = false;
            loop {
                let mut file = StringFile::new(&mut dump_buf);
                file.with_file(|f| {
                    // SAFETY: `f.as_mut_ptr()` points to a valid, initialized `FILE` backed by
                    // `StringFile` for the duration of `with_file`, whose `write` callback only
                    // copies into `dump_buf` without re-entering the scheduler or re-enabling
                    // interrupts.
                    free_zero = unsafe {
                        sched.try_dump_with_active_thread_to(f.as_mut_ptr(), DurationBoot(0))
                    };
                });
                match free_zero {
                    TryDumpResult::Dumped => {
                        let out = file.as_bytes();
                        free_zero_has_expected =
                            bytes_contains(out, b"w_sum=") && bytes_contains(out, b"thread: pid=");
                        break;
                    }
                    TryDumpResult::SelfHeld => {
                        free_zero_saw_self_holder = true;
                        break;
                    }
                    TryDumpResult::HeldBy(_) | TryDumpResult::HolderUnknown => {
                        if current_boot_time().0 >= retry_deadline.0 {
                            break;
                        }
                        libarch::r#yield();
                    }
                }
            }

            let mut free = TryDumpResult::HolderUnknown;
            let dump_len = {
                let mut file = StringFile::new(&mut dump_buf);
                file.with_file(|f| {
                    // SAFETY: Same as the unlocked `try_dump_with_active_thread_to` call above.
                    free = unsafe {
                        sched.try_dump_with_active_thread_to(
                            f.as_mut_ptr(),
                            DurationBoot(zx_msec(10)),
                        )
                    };
                });
                file.as_bytes().len()
            };

            (
                held_zero,
                held_nonzero,
                held_nonzero_elapsed,
                free_zero,
                free_zero_saw_self_holder,
                free_zero_has_expected,
                free,
                dump_len,
            )
        };

        // `unittest::expect_eq!` casts operands `as isize`, so print the observed variant on
        // mismatch.
        fn print_dump_result(res: TryDumpResult) {
            match res {
                TryDumpResult::Dumped => kprint::kprint!("Dumped"),
                TryDumpResult::SelfHeld => kprint::kprint!("SelfHeld"),
                TryDumpResult::HeldBy(holder) => kprint::kprint!("HeldBy({})", holder),
                TryDumpResult::HolderUnknown => kprint::kprint!("HolderUnknown"),
            }
        }
        #[test_helper]
        fn expect_dump_result(name: &str, expected: TryDumpResult, actual: TryDumpResult) -> bool {
            if actual != expected {
                kprint::kprint!("{:s}: expected ", name);
                print_dump_result(expected);
                kprint::kprint!(", got ");
                print_dump_result(actual);
                kprint::kprint!("\n");
            }
            expect_true!(actual == expected);
        }

        expect_true!(expect_dump_result("held_zero", TryDumpResult::SelfHeld, held_zero_res));
        expect_true!(expect_dump_result("held_nonzero", TryDumpResult::SelfHeld, held_nonzero_res));
        expect_lt!(held_nonzero_elapsed, SELF_HELD_TIMEOUT_NS);
        expect_false!(free_zero_saw_self_holder);
        expect_true!(expect_dump_result("free_zero", TryDumpResult::Dumped, free_zero_res));
        expect_true!(free_zero_has_expected);
        expect_true!(expect_dump_result("free", TryDumpResult::Dumped, free_res));
        expect_true!(bytes_contains(&dump_buf[..dump_len], b"w_sum="));
        expect_true!(bytes_contains(&dump_buf[..dump_len], b"thread: pid="));
    }

    struct HeldQueueLockWorkerArgs {
        target_cpu: cpu_num_t,
        ready: AtomicBool,
        go: AtomicBool,
        locked: AtomicBool,
        release: AtomicBool,
    }

    const HELD_QUEUE_LOCK_TAG: ksync::SourceTag =
        ksync::SourceTag::from_cstr(c"LockupDetectorHeldQueueLockTest");

    const WORKER_RELEASED: c_int = 0;
    const WORKER_GO_TIMED_OUT: c_int = 1;
    const WORKER_HOLD_TIMED_OUT: c_int = 2;

    /// Worker thread pinned to `target_cpu` that coordinates with `checker_cpu` via a two-stage
    /// handshake (`ready` -> `go` -> `locked` -> `release`), acquiring `target_cpu`'s scheduler
    /// `queue_lock_` with interrupts disabled only after `checker_cpu` has disabled its own
    /// interrupts.
    ///
    /// # Safety
    ///
    /// - `void_arg` must be non-null, properly aligned, and valid for reads of a live, initialized
    ///   `HeldQueueLockWorkerArgs` with no conflicting `&mut` aliases until after this function
    ///   returns and the worker thread is joined; `target_cpu` must not be mutated while this
    ///   function runs, and the remaining `AtomicBool` fields may only be accessed atomically.
    /// - `target_cpu` in `*void_arg` must satisfy `(target_cpu as usize) <
    ///   PerCpu::processor_count()`.
    /// - The calling CPU must not already hold `target_cpu`'s `queue_lock_`.
    unsafe extern "C" fn held_queue_lock_worker(void_arg: *mut c_void) -> c_int {
        // SAFETY: By caller contract, `void_arg` is non-null, properly aligned, and points to a
        // live, initialized `HeldQueueLockWorkerArgs` with no conflicting `&mut` aliases until
        // after this function returns and is joined; `target_cpu` is immutable while this function
        // runs and the remaining fields are `AtomicBool` (interior mutability).
        let arg = unsafe { &*void_arg.cast::<HeldQueueLockWorkerArgs>() };
        let target_cpu = arg.target_cpu;

        // Disable preemption while keeping interrupts enabled during stage 1 so no peer thread on
        // `target_cpu` can preempt this worker (and e.g. initiate a synchronous IPI to
        // `checker_cpu`) between `ready` and `InterruptDisableGuard::new()`.
        let _ap_disabler = AutoPreemptDisabler::new();

        // Stage 1 (with IRQs enabled): notify `checker_cpu` that we are running on `target_cpu`,
        // then wait for `checker_cpu` to disable local interrupts and signal `go`.
        arg.ready.store(true, Ordering::Release);

        let go_deadline = InstantBoot(current_boot_time().0.saturating_add(zx_sec(5)));
        while !arg.go.load(Ordering::Acquire) {
            if arg.release.load(Ordering::Acquire) {
                return WORKER_RELEASED;
            }
            if current_boot_time().0 >= go_deadline.0 {
                return WORKER_GO_TIMED_OUT;
            }
            libarch::r#yield();
        }

        // Stage 2: `checker_cpu` already has IRQs disabled, so holding `queue_lock_` cannot stall
        // an IRQ handler on `checker_cpu`. Re-check `release` before acquiring in case
        // `checker_cpu` already timed out waiting for `locked`.
        let released = {
            let _irqd = InterruptDisableGuard::new();
            if arg.release.load(Ordering::Acquire) {
                return WORKER_RELEASED;
            }

            // SAFETY: By caller contract, `(target_cpu as usize) < PerCpu::processor_count()`.
            let raw_lock = unsafe { PerCpu::get(target_cpu) }.scheduler.queue_lock().raw_mutex();
            // SAFETY: Interrupts are disabled by `_irqd`, this CPU does not already hold
            // `target_cpu`'s `queue_lock_` by caller contract, and `_unlock` pairs this with
            // `raw_lock.release()` on this CPU before `_irqd` re-enables interrupts.
            unsafe { raw_lock.acquire(HELD_QUEUE_LOCK_TAG) };
            let _unlock = defer(|| {
                // SAFETY: Interrupts remain disabled, `raw_lock` is still held by this same CPU
                // from the `acquire` above with no intervening release, no borrows of
                // `queue_lock_`-guarded data exist, and the backing `'static` `PerCpu` stays live
                // until `release()` returns.
                unsafe { raw_lock.release() };
            });

            // Bound the IRQ-off hold to 1 s (100x the default 10 ms dump timeout and well below
            // the 3 s default heartbeat OOPS threshold) as a safety net if the parent thread
            // stalls.
            let hold_deadline = InstantBoot(current_boot_time().0.saturating_add(zx_sec(1)));

            arg.locked.store(true, Ordering::Release);

            while !arg.release.load(Ordering::Acquire) && current_boot_time().0 < hold_deadline.0 {
                libarch::r#yield();
            }
            // Read `release` before `_unlock` drops so we only report a hold timeout when the
            // deadline actually caused `queue_lock_` to be released early.
            arg.release.load(Ordering::Acquire)
        };
        if released { WORKER_RELEASED } else { WORKER_HOLD_TIMED_OUT }
    }

    /// `dump_common_diagnostics` skips scheduler dump when a peer holds `queue_lock_`.
    #[test]
    fn dump_common_diagnostics_skips_when_queue_lock_held() {
        const MAX_TEST_DUMP_TIMEOUT_MS: u64 = 250;
        let timeout_ms = BootOptions::get().lockup_detector_scheduler_dump_timeout_ms;
        let mask = get_online_mask() & scheduler::peek_active_mask();
        if mask.count_ones() < 2 {
            kprint::kprintln!(
                "skipping cross-CPU queue_lock test, fewer than 2 online active cpus"
            );
        } else if timeout_ms > MAX_TEST_DUMP_TIMEOUT_MS {
            kprint::kprintln!(
                "skipping cross-CPU queue_lock test, scheduler-dump-timeout-ms ({}) > {}",
                timeout_ms,
                MAX_TEST_DUMP_TIMEOUT_MS
            );
        } else {
            let checker_cpu = mask.trailing_zeros() as cpu_num_t;
            let target_cpu = (mask & !cpu_num_to_mask(checker_cpu)).trailing_zeros() as cpu_num_t;

            expect_true!((subtest!(|| {
                // Allocate output buffer before wedging `target_cpu` so we never block on
                // `TheHeapLock` while `target_cpu` holds `queue_lock_` with interrupts disabled.
                let mut buf: kalloc::Box<[u8]> =
                    unwrap_ok!(kalloc::Box::try_new_zeroed_init_slice(4096));

                // SAFETY: Kernel unit tests run on a live thread after `LK_INIT_LEVEL_THREADING`
                // with no locks or `ChainLockTransaction` held.
                let current = unsafe { ThreadPtr::current() };
                // SAFETY: `current` is live, `checker_cpu` is in `peek_active_mask()`, and no
                // locks or `ChainLockTransaction` are held.
                let prev_affinity =
                    unsafe { current.set_cpu_affinity(cpu_num_to_mask(checker_cpu)) };
                let _restore_affinity = defer(move || {
                    // SAFETY: Restores affinity on the live current thread with no locks or
                    // `ChainLockTransaction` held.
                    let _ = unsafe { current.set_cpu_affinity(prev_affinity) };
                });

                let arg_ptr: *mut HeldQueueLockWorkerArgs = kalloc::Box::into_raw(unwrap_ok!(
                    kalloc::Box::try_new(HeldQueueLockWorkerArgs {
                        target_cpu,
                        ready: AtomicBool::new(false),
                        go: AtomicBool::new(false),
                        locked: AtomicBool::new(false),
                        release: AtomicBool::new(false),
                    })
                ));
                let free_arg = DropGuard::new(arg_ptr, |ptr| {
                    // SAFETY: `ptr` came from `kalloc::Box::into_raw` on a non-ZST
                    // `HeldQueueLockWorkerArgs` allocated via `kalloc::Box::try_new`
                    // (`DefaultAllocator`), no worker thread was resumed with it, and no
                    // references or other raw-pointer accesses remain.
                    unsafe { drop(kalloc::Box::from_raw(ptr)) };
                });

                // SAFETY:
                // - `t` is null so `create_etc` allocates the `Thread`, and `alt_trampoline` is
                //   `None`.
                // - `held_queue_lock_worker` is sound to execute with `arg_ptr`: `arg_ptr` points
                //   to a live, aligned, initialized `HeldQueueLockWorkerArgs` with no conflicting
                //   `&mut` aliases, `target_cpu` is never mutated after construction, and
                //   `arg_ptr` stays alive until after `worker.join` returns `Ok` (or is leaked on
                //   join error); `target_cpu` is online (`< PerCpu::processor_count()`); and the
                //   new worker starts with interrupts enabled and no `queue_lock_` held.
                // - Kernel unit tests may block and have no active `ChainLockTransaction`.
                let worker = unwrap_ok!(unsafe {
                    create_etc(
                        ptr::null_mut(),
                        b"lockup-held-qlock",
                        Some(held_queue_lock_worker),
                        arg_ptr.cast(),
                        &scheduler::BaseProfile::new_fair(DEFAULT_PRIORITY),
                        None,
                    )
                });
                // SAFETY: `worker` is newly created and live, `target_cpu` is in
                // `peek_active_mask()`, and no locks or `ChainLockTransaction` are held.
                let _ = unsafe { worker.set_cpu_affinity(cpu_num_to_mask(target_cpu)) };
                // SAFETY: `worker` is a newly created, non-idle, non-detached thread in
                // `ThreadStateKind::Initial` with no concurrent start or free,
                // `num_spinlocks_held() == 0`, and no active `ChainLockTransaction`.
                unsafe { worker.resume() };

                // Transfer `arg_ptr` ownership to `join_worker`, which unblocks and joins `worker`
                // on early return and only frees `arg_ptr` once `join` succeeds (leaking it on
                // join failure so `worker` cannot dereference freed memory).
                let join_deadline =
                    || InstantMono(current_mono_time().0.saturating_add(zx_sec(10)));
                let arg_ptr = DropGuard::dismiss(free_arg);
                let join_worker = DropGuard::new((worker, arg_ptr), |(worker, arg_ptr)| {
                    // SAFETY: `arg_ptr` is non-null, properly aligned, and points to a live,
                    // initialized `HeldQueueLockWorkerArgs` with no conflicting `&mut` aliases
                    // until `worker.join` returns `Ok` below; `release` is `AtomicBool` and this
                    // temporary borrow ends before `worker.join`.
                    unsafe { &*arg_ptr }.release.store(true, Ordering::Release);
                    // SAFETY: `worker` is valid, non-detached, resumed, not yet joined/forgotten,
                    // and not the current thread; no `&Thread` references exist; no locks or
                    // `ChainLockTransaction` are held and blocking is permitted.
                    if unsafe { worker.join(join_deadline()) }.is_ok() {
                        // SAFETY: `arg_ptr` came from `kalloc::Box::into_raw` on a non-ZST
                        // `HeldQueueLockWorkerArgs` allocated via `DefaultAllocator`; `join`
                        // returning `Ok` synchronizes-with worker exit, and no references or
                        // raw-pointer accesses remain.
                        unsafe { drop(kalloc::Box::from_raw(arg_ptr)) };
                    }
                });

                let (worker_ready, worker_locked, held_len) = {
                    // SAFETY: `arg_ptr` is non-null, properly aligned, and points to a live,
                    // initialized `HeldQueueLockWorkerArgs` with no conflicting `&mut` aliases for
                    // this block (which ends before `join_worker` is dismissed or dropped);
                    // `target_cpu` is immutable and the remaining fields are `AtomicBool`.
                    let arg = unsafe { &*arg_ptr };

                    // Stage 1: Wait (with IRQs enabled) for the worker to start on `target_cpu`.
                    let startup_deadline =
                        InstantBoot(current_boot_time().0.saturating_add(zx_sec(5)));
                    while !arg.ready.load(Ordering::Acquire)
                        && current_boot_time().0 < startup_deadline.0
                    {
                        libarch::r#yield();
                    }
                    let worker_ready = arg.ready.load(Ordering::Acquire);
                    expect_true!(worker_ready);

                    let mut worker_locked = false;
                    let mut held_len = 0usize;
                    if worker_ready {
                        let _irqd = InterruptDisableGuard::new();
                        // Signal `release` before `_irqd` drops so `checker_cpu` never re-enables
                        // interrupts while `worker` holds `queue_lock_` waiting for `release`.
                        let _release_worker = defer(|| {
                            arg.release.store(true, Ordering::Release);
                        });

                        // Stage 2: With IRQs disabled on `checker_cpu`, tell `worker` to disable
                        // IRQs and acquire `target_cpu`'s `queue_lock_`, then wait with a short
                        // bounded timeout for `locked`.
                        arg.go.store(true, Ordering::Release);

                        let lock_deadline =
                            InstantBoot(current_boot_time().0.saturating_add(zx_msec(500)));
                        while !arg.locked.load(Ordering::Acquire)
                            && current_boot_time().0 < lock_deadline.0
                        {
                            libarch::r#yield();
                        }
                        worker_locked = arg.locked.load(Ordering::Acquire);

                        if worker_locked {
                            let mut file = StringFile::new(&mut buf);
                            file.with_file(|f| {
                                // SAFETY: Interrupts are disabled by `_irqd`, `target_cpu` is
                                // online (`< PerCpu::processor_count()`), this CPU holds no
                                // scheduler `queue_lock_`, `f.as_mut_ptr()` points to a non-null,
                                // aligned, initialized `FILE` backed by `StringFile` (immutable
                                // `write`/`ptr` for `with_file`) whose `write` callback only
                                // copies into `buf` without touching scheduler state or
                                // re-enabling interrupts, and `FailureSeverity::Oops` does not
                                // require terminal panic preconditions.
                                unsafe {
                                    diagnostics::dump_common_diagnostics(
                                        target_cpu,
                                        f.as_mut_ptr(),
                                        FailureSeverity::Oops,
                                    );
                                }
                            });
                            held_len = file.as_bytes().len();
                        }
                    }
                    // Ensure the worker is released even if stage 1 timed out.
                    arg.release.store(true, Ordering::Release);
                    (worker_ready, worker_locked, held_len)
                };
                if worker_ready {
                    expect_true!(worker_locked);
                }

                // Join the worker and verify its exit status before checking output.
                let (worker, arg_ptr) = DropGuard::dismiss(join_worker);
                // SAFETY: `worker` is valid, non-detached, resumed, not yet joined/forgotten, and
                // not the current thread; no `&Thread` references exist; no locks or
                // `ChainLockTransaction` are held and blocking is permitted.
                let join_res = unsafe { worker.join(join_deadline()) };
                if let Ok(retcode) = join_res {
                    // SAFETY: `arg_ptr` came from `kalloc::Box::into_raw` on a non-ZST
                    // `HeldQueueLockWorkerArgs` allocated via `DefaultAllocator`; `join` returning
                    // `Ok` synchronizes-with worker exit, and no references or raw-pointer
                    // accesses remain.
                    unsafe { drop(kalloc::Box::from_raw(arg_ptr)) };
                    expect_eq!(WORKER_RELEASED, retcode);
                } else {
                    // Intentionally leak `arg_ptr` on join failure so `worker` cannot
                    // use-after-free it.
                    expect_true!(join_res.is_ok());
                }

                if worker_locked {
                    let held_out = &buf[..held_len];
                    let mut expected_holder_buf = [0u8; 48];
                    let expected_holder = kprint::kformat!(
                        &mut expected_holder_buf,
                        "queue_lock held by CPU-{} ",
                        target_cpu
                    );
                    expect_true!(bytes_contains(held_out, b"timer_ints: "));
                    expect_true!(bytes_contains(
                        held_out,
                        b"lockup_detector: skipping scheduler dump"
                    ));
                    expect_true!(bytes_contains(held_out, expected_holder));
                    expect_true!(bytes_contains(
                        held_out,
                        b"(outermost critical section: LockupDetectorHeldQueueLockTest)"
                    ));
                }

                // Once `queue_lock_` is released, `dump_common_diagnostics` dumps scheduler state.
                // Retry briefly when `queue_lock_` is transiently held (e.g., under
                // `kernel.lockup-detector.scheduler-dump-timeout-ms=0`), re-enabling interrupts
                // between attempts and stopping immediately on non-skip output.
                let free_retry_deadline =
                    InstantBoot(current_boot_time().0.saturating_add(zx_msec(50)));
                let free_len = loop {
                    let len = {
                        let _irqd = InterruptDisableGuard::new();
                        let mut file = StringFile::new(&mut buf);
                        file.with_file(|f| {
                            // SAFETY: Same as the `dump_common_diagnostics` call above.
                            unsafe {
                                diagnostics::dump_common_diagnostics(
                                    target_cpu,
                                    f.as_mut_ptr(),
                                    FailureSeverity::Oops,
                                );
                            }
                        });
                        file.as_bytes().len()
                    };
                    if !bytes_contains(&buf[..len], b"lockup_detector: skipping scheduler dump")
                        || current_boot_time().0 >= free_retry_deadline.0
                    {
                        break len;
                    }
                    libarch::r#yield();
                };
                let free_out = &buf[..free_len];
                expect_true!(bytes_contains(free_out, b"w_sum="));
                expect_true!(bytes_contains(free_out, b"thread: pid="));
            }))());
        }
    }

    /// `credit_sleep_duration` credits idle time without erasing pre-sleep active age.
    #[test]
    fn idle_lockup_sleep_credit_math() {
        // Normal sleep: 500 ms active age before a 60 s sleep preserves the 500 ms active age.
        expect_eq!(credit_sleep_duration(zx_sec(1), zx_msec(1_500), zx_msec(61_500)), zx_sec(61));
        // Zero sleep leaves `last_heartbeat` unchanged.
        expect_eq!(credit_sleep_duration(zx_sec(1), zx_msec(1_500), zx_msec(1_500)), zx_sec(1));
        // Already-stale heartbeat (4 s active age) retains its full active age across sleep.
        expect_eq!(credit_sleep_duration(zx_sec(1), zx_sec(5), zx_sec(6)), zx_sec(2));
        // Monotonic clock edge case (`wake_boot < sleep_start_boot`) clamps sleep to 0 and caps at
        // `wake_boot`.
        expect_eq!(credit_sleep_duration(zx_sec(1), zx_sec(5), zx_sec(4)), zx_sec(1));
        expect_eq!(credit_sleep_duration(zx_sec(6), zx_sec(5), zx_sec(4)), zx_sec(4));
        // Saturates cleanly near `i64::MAX`.
        expect_eq!(credit_sleep_duration(i64::MAX - 10, 0, i64::MAX), i64::MAX);
    }

    /// `check_peer_cpu` skips checks when inactive or contended, and runs them when active.
    #[test]
    fn idle_lockup_peer_check_skips_inactive_and_contended() {
        let local_state = LockupDetectorState::new();
        let cpu = arch_curr_cpu_num();
        let peer_checker = cpu.wrapping_add(1);
        // Use synthetic timestamps well above any critical-section threshold so skip checks are
        // uptime-independent. Leave `begin_ticks == 0` so a regressed gate triggers only the
        // non-fatal worst-case check instead of a fatal reboot or self-DAP halt.
        let now_ticks = 1i64.saturating_add(CriticalSectionLockupChecker::threshold_ticks());
        let now_boot = zx_sec(10);

        // 1. Inactive heartbeat skips both checkers and releases `current_checker_id`.
        local_state.heartbeat.active.store(false, Ordering::SeqCst);
        local_state.heartbeat.last_heartbeat.store(now_boot - zx_msec(500), Ordering::SeqCst);
        local_state.critical_section.worst_case_ticks.store(i64::MAX, Ordering::Relaxed);

        check_peer_cpu(&local_state, peer_checker, cpu, now_ticks, now_boot);

        expect_eq!(local_state.current_checker_id.load(Ordering::SeqCst), INVALID_CPU);
        expect_eq!(local_state.heartbeat.max_gap.load(Ordering::SeqCst), 0);
        expect_eq!(
            local_state.critical_section.reported_worst_case_ticks.load(Ordering::Relaxed),
            0
        );

        // 2. When `current_checker_id` is already held, `check_peer_cpu` skips even when `active`
        //    is `true` and leaves `current_checker_id` intact.
        local_state.heartbeat.active.store(true, Ordering::SeqCst);
        local_state.current_checker_id.store(peer_checker, Ordering::SeqCst);
        check_peer_cpu(&local_state, cpu, cpu, now_ticks, now_boot);
        expect_eq!(local_state.current_checker_id.load(Ordering::SeqCst), peer_checker);
        expect_eq!(local_state.heartbeat.max_gap.load(Ordering::SeqCst), 0);
        expect_eq!(
            local_state.critical_section.reported_worst_case_ticks.load(Ordering::Relaxed),
            0
        );

        // 3. Positive control: active and uncontended state runs both checkers (1 ns heartbeat age
        //    is below any millisecond threshold), updates `max_gap` and (when enabled)
        //    `reported_worst_case_ticks`, and releases `current_checker_id`.
        let cs_threshold = CriticalSectionLockupChecker::worst_case_threshold_ticks();
        let expected_worst_case = if cs_threshold < i64::MAX { cs_threshold + 1 } else { 0 };
        local_state.critical_section.worst_case_ticks.store(expected_worst_case, Ordering::Relaxed);
        local_state.current_checker_id.store(INVALID_CPU, Ordering::SeqCst);
        local_state.heartbeat.last_heartbeat.store(now_boot - 1, Ordering::SeqCst);
        local_state.heartbeat.active.store(true, Ordering::SeqCst);
        check_peer_cpu(&local_state, peer_checker, cpu, now_ticks, now_boot);
        expect_eq!(local_state.current_checker_id.load(Ordering::SeqCst), INVALID_CPU);
        expect_eq!(local_state.heartbeat.max_gap.load(Ordering::SeqCst), 1);
        expect_eq!(
            local_state.critical_section.reported_worst_case_ticks.load(Ordering::Relaxed),
            expected_worst_case
        );
    }

    /// `idle_enter_on` pauses, credits sleep, handles contention, and skips inactive hermetically.
    #[test]
    fn idle_lockup_guard_enter_credit_contention_and_inactive() {
        let local_state = LockupDetectorState::new();
        let _ap_disabler = AutoPreemptDisabler::new();
        let cpu = arch_curr_cpu_num();
        let fake_checker = cpu.wrapping_add(1);

        // 1. Active entry pauses `active` and credits sleep duration on drop without erasing
        //    pre-sleep active age.
        let (
            entered_active,
            active_while_guarded,
            active_after_drop,
            initial_last,
            min_slept,
            credited,
            after_drop,
        ) = {
            let _irqd = InterruptDisableGuard::new();
            let initial_last = current_boot_time().0.saturating_sub(zx_msec(200));
            local_state.heartbeat.last_heartbeat.store(initial_last, Ordering::SeqCst);
            local_state.heartbeat.active.store(true, Ordering::SeqCst);
            // SAFETY: Interrupts and preemption are disabled on `cpu`, `local_state` is isolated
            // with `begin_ticks == 0`, and `guard` drops before `_irqd`.
            let guard = unsafe { idle_enter_on(&local_state, cpu) };
            let entered_active = guard.is_some();
            let active_while_guarded = local_state.heartbeat.active.load(Ordering::SeqCst);
            let sleep_start = current_boot_time().0;
            let spin_until = sleep_start.saturating_add(zx_msec(2));
            while current_boot_time().0 < spin_until {
                libarch::r#yield();
            }
            let min_slept = current_boot_time().0.saturating_sub(sleep_start);
            drop(guard);
            let after_drop = current_boot_time().0;
            (
                entered_active,
                active_while_guarded,
                local_state.heartbeat.active.load(Ordering::SeqCst),
                initial_last,
                min_slept,
                local_state.heartbeat.last_heartbeat.load(Ordering::SeqCst),
                after_drop,
            )
        };
        expect_true!(entered_active);
        expect_false!(active_while_guarded);
        expect_true!(active_after_drop);
        expect_ge!(credited, initial_last.saturating_add(min_slept));
        expect_le!(credited, after_drop);
        // Pre-sleep active age (~200 ms) must remain reflected in `after_drop - credited`.
        expect_ge!(after_drop.saturating_sub(credited), zx_msec(100));

        // 2. Peer-checker contention (`current_checker_id != INVALID_CPU`) returns `None`,
        //    restores `heartbeat.active`, and leaves `last_heartbeat` unchanged.
        let (
            contended_active_none,
            restored_active,
            unchanged_last,
            before_last,
            contended_inactive_none,
            still_inactive,
        ) = {
            let _irqd = InterruptDisableGuard::new();
            local_state.current_checker_id.store(fake_checker, Ordering::SeqCst);
            let before_last = current_boot_time().0.saturating_sub(zx_msec(100));
            local_state.heartbeat.last_heartbeat.store(before_last, Ordering::SeqCst);
            local_state.heartbeat.active.store(true, Ordering::SeqCst);
            // SAFETY: Interrupts and preemption are disabled on `cpu`, isolated `local_state`.
            let contended = unsafe { idle_enter_on(&local_state, cpu) };
            let contended_active_none = contended.is_none();
            let restored_active = local_state.heartbeat.active.load(Ordering::SeqCst);
            let unchanged_last = local_state.heartbeat.last_heartbeat.load(Ordering::SeqCst);

            // Even when `active` is `false`, a live peer checker aborts entry without flipping
            // `active` back to `true`.
            local_state.heartbeat.active.store(false, Ordering::SeqCst);
            // SAFETY: Same as above.
            let contended_inactive = unsafe { idle_enter_on(&local_state, cpu) };
            let contended_inactive_none = contended_inactive.is_none();
            let still_inactive = local_state.heartbeat.active.load(Ordering::SeqCst);
            local_state.current_checker_id.store(INVALID_CPU, Ordering::SeqCst);
            (
                contended_active_none,
                restored_active,
                unchanged_last,
                before_last,
                contended_inactive_none,
                still_inactive,
            )
        };
        expect_true!(contended_active_none);
        expect_true!(restored_active);
        expect_eq!(unchanged_last, before_last);
        expect_true!(contended_inactive_none);
        expect_false!(still_inactive);

        // 3. Inactive CPU without peer contention succeeds and leaves `active == false` and
        //    `last_heartbeat` unchanged on drop.
        let (inactive_entered, inactive_active_after, inactive_last_after, inactive_last) = {
            let _irqd = InterruptDisableGuard::new();
            let inactive_last = current_boot_time().0.saturating_sub(zx_msec(300));
            local_state.heartbeat.last_heartbeat.store(inactive_last, Ordering::SeqCst);
            local_state.heartbeat.active.store(false, Ordering::SeqCst);
            // SAFETY: Same as above.
            let inactive_guard = unsafe { idle_enter_on(&local_state, cpu) };
            let inactive_entered = inactive_guard.is_some();
            drop(inactive_guard);
            (
                inactive_entered,
                local_state.heartbeat.active.load(Ordering::SeqCst),
                local_state.heartbeat.last_heartbeat.load(Ordering::SeqCst),
                inactive_last,
            )
        };
        expect_true!(inactive_entered);
        expect_false!(inactive_active_after);
        expect_eq!(inactive_last_after, inactive_last);
    }

    /// Two-CPU smoke test of the Dekker handshake between `idle_enter_on` and `check_peer_cpu`.
    #[test]
    fn idle_lockup_dekker_mutual_exclusion() {
        let active_mask = scheduler::peek_active_mask() & get_online_mask();
        if active_mask.count_ones() < 2 {
            return true;
        }
        let local_cpu = active_mask.trailing_zeros() as cpu_num_t;
        let peer_cpu = (active_mask & !cpu_num_to_mask(local_cpu)).trailing_zeros() as cpu_num_t;

        // SAFETY: Called from a kernel unittest thread with no spinlocks held.
        let orig_affinity = unsafe { ThreadPtr::current().get_cpu_affinity() };
        let _restore_affinity = defer(move || {
            // SAFETY: Restores the original CPU affinity on exit.
            let _ = unsafe { ThreadPtr::current().set_cpu_affinity(orig_affinity) };
        });
        // SAFETY: `local_cpu` is active and online, and no spinlocks are held.
        let _ = unsafe { ThreadPtr::current().set_cpu_affinity(cpu_num_to_mask(local_cpu)) };
        {
            let _ap = AutoPreemptDisabler::new();
            expect_eq!(arch_curr_cpu_num(), local_cpu);
        }

        struct DekkerWorkerArgs {
            state: LockupDetectorState,
            local_cpu: cpu_num_t,
            peer_cpu: cpu_num_t,
            ready: AtomicBool,
            go: AtomicBool,
            stop: AtomicBool,
            checks: AtomicU64,
        }

        unsafe extern "C" fn peer_checker_worker(raw_arg: *mut c_void) -> c_int {
            // SAFETY: `raw_arg` points to a heap-allocated `DekkerWorkerArgs` that stays alive
            // until `worker.join` returns `Ok` (or is leaked on join timeout).
            let arg = unsafe { &*raw_arg.cast::<DekkerWorkerArgs>() };
            arg.ready.store(true, Ordering::Release);
            while !arg.go.load(Ordering::Acquire) && !arg.stop.load(Ordering::Acquire) {
                libarch::r#yield();
            }
            while !arg.stop.load(Ordering::Acquire) {
                // Pass `last_heartbeat + 1` so an unguarded check always computes a 1 ns age
                // (updating `max_gap` to 1 without ever approaching a millisecond threshold).
                let now_boot =
                    arg.state.heartbeat.last_heartbeat.load(Ordering::Relaxed).saturating_add(1);
                {
                    // Disable interrupts like production timer IRQ context so this worker cannot
                    // be preempted while holding `current_checker_id`.
                    let _irqd = InterruptDisableGuard::new();
                    check_peer_cpu(&arg.state, arg.peer_cpu, arg.local_cpu, 0, now_boot);
                }
                arg.checks.fetch_add(1, Ordering::Relaxed);
                libarch::r#yield();
            }
            0
        }

        let state = LockupDetectorState::new();
        state.heartbeat.last_heartbeat.store(current_boot_time().0, Ordering::SeqCst);
        state.heartbeat.active.store(true, Ordering::SeqCst);

        let arg_ptr = kalloc::Box::into_raw(unwrap_ok!(kalloc::Box::try_new(DekkerWorkerArgs {
            state,
            local_cpu,
            peer_cpu,
            ready: AtomicBool::new(false),
            go: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            checks: AtomicU64::new(0),
        })));
        let free_arg = DropGuard::new(arg_ptr, |ptr| {
            // SAFETY: `ptr` came from `kalloc::Box::into_raw` and no worker was resumed with it.
            unsafe { drop(kalloc::Box::from_raw(ptr)) };
        });

        // SAFETY: `peer_checker_worker` only reads/updates atomic fields of `DekkerWorkerArgs`,
        // which outlives the worker thread; kernel unit tests may block with no
        // `ChainLockTransaction`.
        let worker = unwrap_ok!(unsafe {
            create_etc(
                ptr::null_mut(),
                b"lockup-dekker-peer",
                Some(peer_checker_worker),
                arg_ptr.cast(),
                &scheduler::BaseProfile::new_fair(DEFAULT_PRIORITY),
                None,
            )
        });
        // SAFETY: `worker` is newly created and `peer_cpu` is active and online.
        let _ = unsafe { worker.set_cpu_affinity(cpu_num_to_mask(peer_cpu)) };
        // SAFETY: `worker` is newly created, non-detached, and no spinlocks are held.
        unsafe { worker.resume() };

        let join_deadline = || InstantMono(current_mono_time().0.saturating_add(zx_sec(10)));
        let arg_ptr = DropGuard::dismiss(free_arg);
        let join_worker = DropGuard::new((worker, arg_ptr), |(worker, arg_ptr)| {
            // SAFETY: `arg_ptr` stays valid until `worker.join` succeeds below.
            unsafe { &*arg_ptr }.stop.store(true, Ordering::Release);
            // SAFETY: `worker` is valid, non-detached, resumed, and blocking is permitted.
            if unsafe { worker.join(join_deadline()) }.is_ok() {
                // SAFETY: Worker has exited; no references or raw pointers to `arg_ptr` remain.
                unsafe { drop(kalloc::Box::from_raw(arg_ptr)) };
            }
        });

        let (worker_ready, acquired, overlap_detected) = {
            // SAFETY: `arg_ptr` stays valid for this block (before `join_worker` runs).
            let arg = unsafe { &*arg_ptr };
            let startup_deadline = current_boot_time().0.saturating_add(zx_sec(5));
            while !arg.ready.load(Ordering::Acquire) && current_boot_time().0 < startup_deadline {
                libarch::r#yield();
            }
            let worker_ready = arg.ready.load(Ordering::Acquire);
            let mut acquired = 0u32;
            let mut overlap_detected = false;
            if worker_ready {
                arg.go.store(true, Ordering::Release);
                let run_deadline = current_boot_time().0.saturating_add(zx_msec(500));
                while arg.checks.load(Ordering::Relaxed) == 0
                    && current_boot_time().0 < run_deadline
                {
                    libarch::r#yield();
                }

                let loop_deadline = current_boot_time().0.saturating_add(zx_msec(500));
                let mut iters = 0u32;
                while (iters < 2_000 || acquired == 0) && current_boot_time().0 < loop_deadline {
                    iters = iters.saturating_add(1);
                    {
                        let _ap = AutoPreemptDisabler::new();
                        let _irqd = InterruptDisableGuard::new();
                        // SAFETY: Pinned to `local_cpu` with interrupts and preemption disabled,
                        // isolated `arg.state` (`begin_ticks == 0`), guard dropped before `_irqd`.
                        if let Some(guard) = unsafe { idle_enter_on(&arg.state, local_cpu) } {
                            acquired += 1;
                            // Clear `max_gap` after acquiring the guard; if `peer_checker_worker`
                            // concurrently ran `HeartbeatLockupChecker::perform_check`, it would
                            // overwrite `max_gap` with `1`.
                            arg.state.heartbeat.max_gap.store(0, Ordering::SeqCst);
                            libarch::r#yield();
                            if arg.state.heartbeat.max_gap.load(Ordering::SeqCst) != 0 {
                                overlap_detected = true;
                            }
                            drop(guard);
                        }
                    }
                    if iters >= 2_000 && acquired == 0 {
                        crate::kernel::thread::r#yield();
                    } else {
                        libarch::r#yield();
                    }
                }
            }
            arg.stop.store(true, Ordering::Release);
            (worker_ready, acquired, overlap_detected)
        };

        let (worker, arg_ptr) = DropGuard::dismiss(join_worker);
        // SAFETY: `worker` is valid, non-detached, resumed, and blocking is permitted.
        let join_res = unsafe { worker.join(join_deadline()) };
        if let Ok(retcode) = join_res {
            // SAFETY: Worker has exited; no references or raw pointers to `arg_ptr` remain.
            let arg = unsafe { kalloc::Box::from_raw(arg_ptr) };
            expect_eq!(retcode, 0);
            expect_true!(arg.checks.load(Ordering::Relaxed) > 0);
            expect_true!(arg.state.heartbeat.active.load(Ordering::SeqCst));
            expect_eq!(arg.state.current_checker_id.load(Ordering::SeqCst), INVALID_CPU);
        } else {
            expect_true!(false, "dekker peer worker join timed out");
        }

        expect_true!(worker_ready);
        expect_false!(overlap_detected);
        expect_true!(acquired > 0);
    }
}
