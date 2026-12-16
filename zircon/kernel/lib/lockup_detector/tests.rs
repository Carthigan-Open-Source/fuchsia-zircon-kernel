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
    use core::sync::atomic::{AtomicBool, Ordering};

    use boot_options::BootOptions;
    #[cfg(target_arch = "aarch64")]
    use fbl::NameArray;
    use libc::stdio::StringFile;
    #[cfg(target_arch = "aarch64")]
    use unittest::{assert_eq, assert_err, assert_false, assert_ok, assert_true, unwrap_some};
    use unittest::{
        expect_eq, expect_false, expect_ge, expect_lt, expect_true, subtest, unwrap_ok,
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
    use crate::kernel::types::cpu_num_t;
    use crate::lockup_detector::diagnostics::{self, FailureSeverity};
    use crate::lockup_detector::{
        CriticalSectionLockupChecker, LockupDetectorState, lockup_begin, lockup_end,
        lockup_timed_begin, lockup_timed_end,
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

            let check_backtrace =
                subtest!(|bt: &Backtrace,
                          size: usize,
                          slot0: usize,
                          slot1: usize,
                          top_of_stack_value: usize| {
                    assert_eq!(size, bt.size());
                    expect_eq!(slot0, bt.data()[0]);
                    expect_eq!(slot1, bt.data()[1]);
                    for (offset, &addr) in bt.data()[2..size].iter().enumerate() {
                        expect_eq!(top_of_stack_value - offset, addr);
                    }
                });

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
        let mut dump_buf: kalloc::Box<[u8]> = unwrap_ok!(kalloc::Box::try_new_zeroed_slice(4096));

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
        let expect_dump_result =
            subtest!(|name: &str, expected: TryDumpResult, actual: TryDumpResult| {
                if actual != expected {
                    kprint::kprint!("{:s}: expected ", name);
                    print_dump_result(expected);
                    kprint::kprint!(", got ");
                    print_dump_result(actual);
                    kprint::kprint!("\n");
                }
                expect_true!(actual == expected);
            });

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
                    unwrap_ok!(kalloc::Box::try_new_zeroed_slice(4096));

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
}
