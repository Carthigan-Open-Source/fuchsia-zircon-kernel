// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

/// In-kernel unit tests for the Iris power driver.
#[unittest::suite(name = "iris_power")]
mod tests {
    use super::super::{
        ArmPsciCpuSuspendStateFlags, BOOT_BOOST_ACTIVE, Box, ControlInterface, DOMAIN_CPU_MASKS,
        DOMAIN_INFOS, DSU_ARMED_DEADLINE_NS, DSU_BOOT_OPP, DSU_DOWN_TIMER_INIT, DSU_HOLD_UNTIL_NS,
        DSU_IDLE_OPP, DSU_LAST_WRITTEN_OPP, IdleNameBuf, IdlePowerModel, IdleStateFlags,
        InstantMono, MAX_PSCI_IDLE_STATES, NO_DSU_OPP, NO_REQUESTED_OPP, OPP_BANK_SIZE,
        OPP_REG_BASE, Ordering, POWER_DOMAIN_COUNT, PdevPowerOps, PowerDomainConfig,
        PsciCpuSuspendState, REQUESTED_OPPS, arm_dsu_down_timer_with, build_domain_energy_model,
        compute_boot_boost_rate, coupled_dsu_opp_for_domain,
        disable_and_cancel_dsu_down_timer_for_test, handle_dsu_down_timer_at, iris_get_cpu_state,
        iris_opp_get, iris_opp_get_domain_count, iris_opp_set, iris_opp_set_inner, iris_power_init,
        iris_system_resume, power_management_rppm_enabled, reset_dsu_hold_state, set_domain_opp,
        system_resume, update_dsu_opp, update_dsu_opp_at, with_domain_lock, zbi_domains_complete,
    };
    use crate::pdev_power::pdev_swap_power_for_test;
    use crate::power_management::EnergyModel;
    use core::cell::UnsafeCell;
    use kalloc::prelude::*;
    use unittest::{
        assert_eq, assert_err, assert_false, assert_ok, assert_true, unwrap_ok, unwrap_some,
    };
    use zx_status::Status;

    const MOCK_OPP_BANK_WORDS: usize = OPP_BANK_SIZE / core::mem::size_of::<u32>();

    #[repr(transparent)]
    struct MockBankStorage(UnsafeCell<[u32; MOCK_OPP_BANK_WORDS]>);

    // SAFETY: `MockOppBankGuard` serializes access within unit tests and detaches `POWER_OPS` so
    // concurrent scheduler calls cannot access `MOCK_BANK_STORAGE` while a test holds the guard.
    unsafe impl Sync for MockBankStorage {}

    static MOCK_BANK_STORAGE: MockBankStorage =
        MockBankStorage(UnsafeCell::new([0u32; MOCK_OPP_BANK_WORDS]));

    struct MockOppBankGuard {
        base: *mut u32,
        prev_base: *mut u32,
        prev_ops: *const PdevPowerOps,
        prev_requested_opps: [u64; POWER_DOMAIN_COUNT],
        prev_boot_boost_active: bool,
        prev_dsu_last_opp: u32,
        prev_dsu_hold_until_ns: i64,
        prev_dsu_timer_init: bool,
    }

    impl MockOppBankGuard {
        /// Returns `None` when RPPM is active on live hardware so swapping `POWER_OPS` to
        /// `DEFAULT_OPS` cannot trigger `KERNEL_OOPS` or leave domains at stale power levels.
        fn try_new() -> Option<Self> {
            if power_management_rppm_enabled() {
                return None;
            }
            // Detach live `POWER_OPS` and quiesce `DSU_DOWN_TIMER` before swapping `OPP_REG_BASE`
            // so concurrent RPPM calls or an already-armed timer cannot touch mock state.
            // SAFETY: Passing null resets `POWER_OPS` to `DEFAULT_OPS` for the duration of the
            // guard.
            let prev_ops = unsafe { pdev_swap_power_for_test(core::ptr::null()) };
            let prev_dsu_timer_init = disable_and_cancel_dsu_down_timer_for_test();

            let base = MOCK_BANK_STORAGE.0.get().cast::<u32>();
            for idx in 0..MOCK_OPP_BANK_WORDS {
                // SAFETY: `base` points to `'static` `UnsafeCell<[u32; MOCK_OPP_BANK_WORDS]>`, and
                // `idx < MOCK_OPP_BANK_WORDS`.
                unsafe {
                    base.add(idx).write_volatile(0);
                }
            }

            let prev_base = OPP_REG_BASE.swap(base, Ordering::SeqCst);
            let mut prev_requested_opps = [NO_REQUESTED_OPP; POWER_DOMAIN_COUNT];
            for (dst, src) in prev_requested_opps.iter_mut().zip(REQUESTED_OPPS.iter()) {
                *dst = src.swap(NO_REQUESTED_OPP, Ordering::SeqCst);
            }
            let prev_boot_boost_active = BOOT_BOOST_ACTIVE.swap(false, Ordering::SeqCst);
            let prev_dsu_last_opp = DSU_LAST_WRITTEN_OPP.swap(NO_DSU_OPP, Ordering::SeqCst);
            let prev_dsu_hold_until_ns =
                DSU_HOLD_UNTIL_NS.swap(InstantMono::INFINITE_PAST.0, Ordering::SeqCst);
            let _ = DSU_ARMED_DEADLINE_NS.swap(InstantMono::INFINITE_PAST.0, Ordering::SeqCst);

            Some(Self {
                base,
                prev_base,
                prev_ops,
                prev_requested_opps,
                prev_boot_boost_active,
                prev_dsu_last_opp,
                prev_dsu_hold_until_ns,
                prev_dsu_timer_init,
            })
        }

        fn read(&self, idx: usize) -> u32 {
            assert!(idx < MOCK_OPP_BANK_WORDS);
            // SAFETY: `self.base` points to `'static` `UnsafeCell<[u32; MOCK_OPP_BANK_WORDS]>`,
            // `idx < MOCK_OPP_BANK_WORDS`, and volatile access avoids aliasing UB with MMIO ops.
            unsafe { self.base.add(idx).read_volatile() }
        }

        fn write(&self, idx: usize, val: u32) {
            assert!(idx < MOCK_OPP_BANK_WORDS);
            // SAFETY: Same as `read`.
            unsafe {
                self.base.add(idx).write_volatile(val);
            }
        }
    }

    impl Drop for MockOppBankGuard {
        fn drop(&mut self) {
            // `try_new()` already cancelled any armed timer and only succeeds when RPPM is
            // disabled, so leave `DSU_ARMED_DEADLINE_NS` cleared without calling
            // `update_dsu_opp()`.
            DSU_ARMED_DEADLINE_NS.store(InstantMono::INFINITE_PAST.0, Ordering::SeqCst);
            DSU_HOLD_UNTIL_NS.store(self.prev_dsu_hold_until_ns, Ordering::SeqCst);
            DSU_LAST_WRITTEN_OPP.store(self.prev_dsu_last_opp, Ordering::SeqCst);
            BOOT_BOOST_ACTIVE.store(self.prev_boot_boost_active, Ordering::SeqCst);
            for (dst, prev) in REQUESTED_OPPS.iter().zip(self.prev_requested_opps.iter()) {
                dst.store(*prev, Ordering::SeqCst);
            }
            OPP_REG_BASE.store(self.prev_base, Ordering::SeqCst);
            DSU_DOWN_TIMER_INIT.store(self.prev_dsu_timer_init, Ordering::SeqCst);
            // SAFETY: Restores the previous `POWER_OPS` table saved in `MockOppBankGuard::try_new`.
            unsafe {
                pdev_swap_power_for_test(self.prev_ops);
            }
        }
    }

    /// Tests that passing a null output pointer to get_cpu_state returns INVALID_ARGS.
    #[test]
    fn test_iris_get_cpu_state_null_arg() {
        assert_err!(iris_get_cpu_state(0, core::ptr::null_mut()), Status::INVALID_ARGS);
    }

    /// Tests that with_domain_lock acquires and releases domain spinlocks properly.
    #[test]
    fn test_iris_domain_spinlock() {
        for domain in 0..4 {
            assert_ok!(with_domain_lock(domain, || Ok(())));
        }
        assert_err!(with_domain_lock(4, || Ok(())), Status::INVALID_ARGS);
    }

    /// Tests opp_get_domain_count.
    #[test]
    fn test_iris_opp_get_domain_count() {
        assert_err!(iris_opp_get_domain_count(core::ptr::null_mut()), Status::INVALID_ARGS);

        let mut count = 0usize;
        assert_ok!(iris_opp_get_domain_count(&mut count));
        assert_eq!(count, 4);
    }

    /// Tests opp_get and opp_set with mock backing memory, verifying the hardware is the source of truth.
    #[test]
    fn test_iris_opp_get_set() {
        let Some(mock_reg_bank) = MockOppBankGuard::try_new() else {
            return true;
        };

        // Without RPPM (`try_new()` guarantees `!power_management_rppm_enabled()`),
        // `iris_opp_set` updates only the domain register and leaves DSU/TCI untouched.
        assert_ok!(iris_opp_set(0, 6));
        assert_eq!(mock_reg_bank.read(4), 8); // 6 + 2
        assert_eq!(mock_reg_bank.read(0), 0);

        // Test Domain 0 (mmio_offset = 2, reg offset 0x10 -> index 4) with DSU co-scaling enabled.
        // Step strictly upward in DSU OPP (15 -> 13 -> 12) so the 8 ms down-hold does not defer.
        assert_ok!(iris_opp_set_inner(0, 6, true));
        assert_eq!(mock_reg_bank.read(4), 8); // 6 + 2
        assert_eq!(mock_reg_bank.read(0), 15); // Coupled DSU OPP for Little opp 6
        assert_eq!(REQUESTED_OPPS[0].load(Ordering::SeqCst), 6);

        let mut opp = 0u64;
        assert_ok!(iris_opp_get(0, &mut opp));
        assert_eq!(opp, 6);

        // Setting the same OPP again must still write the hardware, so that an out-of-band
        // change to the register (e.g. firmware re-initialization on resume) is corrected.
        mock_reg_bank.write(4, 0xbeef);
        assert_ok!(iris_opp_set_inner(0, 6, true));
        assert_eq!(mock_reg_bank.read(4), 8); // Rewritten despite matching the last request.

        // Getting the OPP must reflect an out-of-band change to the register.
        mock_reg_bank.write(4, 9); // OPP 7 + mmio_offset 2
        assert_ok!(iris_opp_get(0, &mut opp));
        assert_eq!(opp, 7);
        // The last request is unaffected by reads.
        assert_eq!(REQUESTED_OPPS[0].load(Ordering::SeqCst), 6);

        // Setting a different OPP writes to MMIO and records the request.
        assert_ok!(iris_opp_set_inner(0, 5, true));
        assert_eq!(mock_reg_bank.read(4), 7); // 5 + 2
        assert_eq!(mock_reg_bank.read(0), 13); // Coupled DSU OPP for Little opp 5 (upward)
        assert_eq!(REQUESTED_OPPS[0].load(Ordering::SeqCst), 5);

        // Test Domain 3 (mmio_offset = 1, reg offset 0x28 -> index 10)
        assert_ok!(iris_opp_set_inner(3, 10, true));
        assert_eq!(mock_reg_bank.read(10), 11); // 10 + 1
        assert_eq!(mock_reg_bank.read(0), 12); // Big opp 10 -> DSU op12 (faster than Little op13)

        assert_ok!(iris_opp_get(3, &mut opp));
        assert_eq!(opp, 10);

        // Test Out of bounds domain
        assert_err!(iris_opp_set(4, 0), Status::INVALID_ARGS);
        assert_err!(iris_opp_get(4, &mut opp), Status::INVALID_ARGS);

        // Test Out of bounds opp
        assert_err!(iris_opp_set(0, 22), Status::INVALID_ARGS);
    }

    /// Tests that system_resume restores the last requested OPPs and coupled DSU/TCI OPP.
    #[test]
    fn test_iris_system_resume_restores_requested_opps() {
        let Some(mock_reg_bank) = MockOppBankGuard::try_new() else {
            return true;
        };

        // With nothing requested yet, resume is a no-op (even with RPPM enabled).
        assert_ok!(iris_system_resume());
        assert_ok!(system_resume(true));
        for idx in 0..MOCK_OPP_BANK_WORDS {
            assert_eq!(mock_reg_bank.read(idx), 0);
        }

        // Request OPPs on domains 0 and 3 only.
        assert_ok!(iris_opp_set_inner(0, 5, true)); // reg index 4 = 5 + 2
        assert_ok!(iris_opp_set_inner(3, 10, true)); // reg index 10 = 10 + 1
        assert_eq!(mock_reg_bank.read(4), 7);
        assert_eq!(mock_reg_bank.read(10), 11);
        assert_eq!(mock_reg_bank.read(0), 12);

        // Simulate firmware re-initializing the registers while suspended (including DSU boot op5).
        mock_reg_bank.write(0, 5);
        mock_reg_bank.write(4, 0xa + 2);
        mock_reg_bank.write(6, 0xb); // domain 1, never requested
        mock_reg_bank.write(8, 0xb); // domain 2, never requested
        mock_reg_bank.write(10, 0xa + 1);

        // When RPPM is disabled, requested domains are restored and DSU keeps firmware op5.
        assert_ok!(system_resume(false));
        assert_eq!(mock_reg_bank.read(0), 5);
        assert_eq!(mock_reg_bank.read(4), 7);
        assert_eq!(mock_reg_bank.read(6), 0xb);
        assert_eq!(mock_reg_bank.read(8), 0xb);
        assert_eq!(mock_reg_bank.read(10), 11);

        // Simulate another resume with RPPM enabled: coupled DSU is also restored to op12.
        mock_reg_bank.write(4, 0xa + 2);
        mock_reg_bank.write(10, 0xa + 1);
        assert_ok!(system_resume(true));
        assert_eq!(mock_reg_bank.read(0), 12);
        assert_eq!(mock_reg_bank.read(4), 7);
        assert_eq!(mock_reg_bank.read(6), 0xb);
        assert_eq!(mock_reg_bank.read(8), 0xb);
        assert_eq!(mock_reg_bank.read(10), 11);
    }

    /// Tests coupled DSU/TCI OPP scaling across all 4 CPU domains and idle-floor drop to op21.
    #[test]
    fn test_iris_dsu_co_scaling() {
        let Some(mock_reg_bank) = MockOppBankGuard::try_new() else {
            return true;
        };

        // Table-drive every domain's coupled OPP boundary (all other domains stay at idle floor).
        fn set_all_idle() -> Result<(), Status> {
            for (d, info) in DOMAIN_INFOS.iter().enumerate() {
                set_domain_opp(d as u32, info.floor_opp)?;
            }
            reset_dsu_hold_state();
            update_dsu_opp()
        }

        // When all domains are uninitialized (`NO_REQUESTED_OPP`), DSU hardware and hold state are
        // left untouched.
        assert_true!(unwrap_ok!(update_dsu_opp_at(InstantMono(1_000_000))).is_none());
        assert_eq!(mock_reg_bank.read(0), 0);
        assert_eq!(DSU_LAST_WRITTEN_OPP.load(Ordering::SeqCst), NO_DSU_OPP);
        assert_eq!(DSU_HOLD_UNTIL_NS.load(Ordering::SeqCst), InstantMono::INFINITE_PAST.0);

        assert_ok!(set_all_idle());
        assert_eq!(mock_reg_bank.read(0), DSU_IDLE_OPP);

        const DOMAIN_CASES: &[(u32, &[(u64, u32)])] = &[
            (0, &[(15, 21), (14, 19), (11, 18), (9, 17), (7, 16), (6, 15), (5, 13), (0, 13)]),
            (
                1,
                &[
                    (20, 21),
                    (19, 20),
                    (18, 19),
                    (15, 17),
                    (11, 16),
                    (10, 13),
                    (7, 12),
                    (4, 10),
                    (3, 9),
                    (1, 8),
                ],
            ),
            (
                2,
                &[
                    (20, 21),
                    (19, 20),
                    (18, 19),
                    (15, 17),
                    (11, 16),
                    (10, 13),
                    (7, 12),
                    (4, 10),
                    (3, 9),
                    (1, 8),
                ],
            ),
            (
                3,
                &[
                    (21, 21),
                    (20, 19),
                    (18, 18),
                    (17, 17),
                    (16, 16),
                    (14, 15),
                    (13, 14),
                    (11, 12),
                    (8, 10),
                    (5, 8),
                    (3, 5),
                ],
            ),
        ];
        for &(domain, cases) in DOMAIN_CASES {
            assert_ok!(set_all_idle());
            for &(cpu_opp, expected_dsu_opp) in cases {
                reset_dsu_hold_state();
                mock_reg_bank.write(0, 0xbeef);
                assert_ok!(iris_opp_set_inner(domain, cpu_opp, true));
                assert_eq!(mock_reg_bank.read(0), expected_dsu_opp);
            }
        }

        // Verify cross-domain max-frequency (min OPP index) aggregation.
        assert_ok!(set_all_idle());
        assert_ok!(iris_opp_set_inner(0, 5, true)); // Little -> op13
        assert_eq!(mock_reg_bank.read(0), 13);
        // Mid 1 -> op8 (faster than Little op13).
        assert_ok!(iris_opp_set_inner(1, 1, true));
        assert_eq!(mock_reg_bank.read(0), 8);
        reset_dsu_hold_state();
        mock_reg_bank.write(0, 0xbeef);
        // Mid 2 -> op16 (slower than Mid 1 op8).
        assert_ok!(iris_opp_set_inner(2, 11, true));
        assert_eq!(mock_reg_bank.read(0), 8);
        // Mid 1 back to floor -> Little's op13 wins.
        assert_ok!(set_domain_opp(1, 20));
        reset_dsu_hold_state();
        assert_ok!(update_dsu_opp());
        assert_eq!(mock_reg_bank.read(0), 13);
        // Big -> op8 (faster than Little's op13).
        assert_ok!(iris_opp_set_inner(3, 5, true));
        assert_eq!(mock_reg_bank.read(0), 8);

        // Returning all clusters to idle floors drops DSU/TCI back to op21.
        assert_ok!(set_all_idle());
        assert_eq!(mock_reg_bank.read(0), DSU_IDLE_OPP);
    }

    /// Tests the coupled CPU-to-DSU/TCI table lookup without MMIO, so it runs even with RPPM.
    #[test]
    fn test_iris_coupled_dsu_opp_table() {
        // Little (domain 0): op15 (floor) -> 21, op19 (below floor) -> 21, op14 -> 19, op11 -> 18.
        for &(cpu_opp, expected_dsu_opp) in
            &[(19, 21), (15, 21), (14, 19), (11, 18), (9, 17), (6, 15), (5, 13), (0, 13)]
        {
            assert_eq!(unwrap_some!(coupled_dsu_opp_for_domain(0, cpu_opp)), expected_dsu_opp);
        }
        // Big (domain 3): op21 (floor) -> 21, op16 -> 16, op13 -> 14, op8 -> 10, op3 -> 5.
        for &(cpu_opp, expected_dsu_opp) in &[(21, 21), (16, 16), (13, 14), (8, 10), (3, 5)] {
            assert_eq!(unwrap_some!(coupled_dsu_opp_for_domain(3, cpu_opp)), expected_dsu_opp);
        }
        assert_true!(coupled_dsu_opp_for_domain(0, NO_REQUESTED_OPP).is_none());
        assert_true!(coupled_dsu_opp_for_domain(4, 0).is_none());
    }

    /// Tests that DSU/TCI holds op5 during boot boost and co-scales off boot_opp.
    #[test]
    fn test_iris_dsu_boot_boost_holds_op5() {
        let Some(mock_reg_bank) = MockOppBankGuard::try_new() else {
            return true;
        };
        BOOT_BOOST_ACTIVE.store(true, Ordering::SeqCst);

        for (d, info) in DOMAIN_INFOS.iter().enumerate() {
            assert_ok!(iris_opp_set_inner(d as u32, info.boot_opp, false));
            assert_true!(unwrap_ok!(update_dsu_opp_at(InstantMono(1_000_000))).is_none());
            assert_eq!(mock_reg_bank.read(0), DSU_BOOT_OPP);
        }
        assert_eq!(BOOT_BOOST_ACTIVE.load(Ordering::SeqCst), true);

        // Moving any domain away from its boot_opp clears boot boost; the op5 -> op14 drop is a
        // downward DSU step and holds at op5 until the 8 ms down-hold elapses at t = 9 ms.
        assert_ok!(iris_opp_set_inner(3, 12, false));
        assert_eq!(BOOT_BOOST_ACTIVE.load(Ordering::SeqCst), false);
        let deadline = unwrap_some!(unwrap_ok!(update_dsu_opp_at(InstantMono(2_000_000))));
        assert_eq!(deadline.0, 9_000_000);
        assert_eq!(mock_reg_bank.read(0), DSU_BOOT_OPP);

        assert_true!(unwrap_ok!(update_dsu_opp_at(InstantMono(9_000_000))).is_none());
        assert_eq!(mock_reg_bank.read(0), 14);
    }

    /// Tests asymmetric 8 ms DSU down-hold: up-steps apply immediately and down-steps defer.
    #[test]
    fn test_iris_dsu_asymmetric_down_hold() {
        let Some(mock_reg_bank) = MockOppBankGuard::try_new() else {
            return true;
        };
        for (d, info) in DOMAIN_INFOS.iter().enumerate() {
            assert_ok!(set_domain_opp(d as u32, info.floor_opp));
        }

        // First write at t = 1 ms establishes op21 and hold_until = 9 ms.
        assert_true!(unwrap_ok!(update_dsu_opp_at(InstantMono(1_000_000))).is_none());
        assert_eq!(mock_reg_bank.read(0), DSU_IDLE_OPP);

        // Scale up to op8 (Big opp 5) immediately at t = 2 ms (< 9 ms); hold_until = 10 ms.
        assert_ok!(set_domain_opp(3, 5));
        assert_true!(unwrap_ok!(update_dsu_opp_at(InstantMono(2_000_000))).is_none());
        assert_eq!(mock_reg_bank.read(0), 8);

        // Scale further up to op5 (Big opp 3) immediately at t = 3 ms; hold_until = 11 ms.
        assert_ok!(set_domain_opp(3, 3));
        assert_true!(unwrap_ok!(update_dsu_opp_at(InstantMono(3_000_000))).is_none());
        assert_eq!(mock_reg_bank.read(0), 5);

        // Same-OPP call at t = 4 ms skips MMIO write and does not extend hold_until past 11 ms.
        mock_reg_bank.write(0, 0xbeef);
        assert_true!(unwrap_ok!(update_dsu_opp_at(InstantMono(4_000_000))).is_none());
        assert_eq!(mock_reg_bank.read(0), 0xbeef);

        // Dropping Big back to idle at t = 5 ms (< 11 ms) is held and skips MMIO write.
        assert_ok!(set_domain_opp(3, 21));
        let deadline = unwrap_some!(unwrap_ok!(update_dsu_opp_at(InstantMono(5_000_000))));
        assert_eq!(deadline.0, 11_000_000);
        assert_eq!(mock_reg_bank.read(0), 0xbeef);

        // Moving to an intermediate target (Big opp 12 -> op14) while held stays deferred, then
        // applies op14 (not stale op21) at 11 ms and starts a fresh hold until 19 ms.
        assert_ok!(set_domain_opp(3, 12));
        let deadline = unwrap_some!(unwrap_ok!(update_dsu_opp_at(InstantMono(10_999_999))));
        assert_eq!(deadline.0, 11_000_000);
        assert_eq!(mock_reg_bank.read(0), 0xbeef);

        assert_true!(unwrap_ok!(update_dsu_opp_at(InstantMono(11_000_000))).is_none());
        assert_eq!(mock_reg_bank.read(0), 14);

        // Dropping to idle at 12 ms is held at op14 until 19 ms, and reset_dsu_hold_state bypasses.
        assert_ok!(set_domain_opp(3, 21));
        let next_deadline = unwrap_some!(unwrap_ok!(update_dsu_opp_at(InstantMono(12_000_000))));
        assert_eq!(next_deadline.0, 19_000_000);
        assert_eq!(mock_reg_bank.read(0), 14);

        reset_dsu_hold_state();
        assert_true!(unwrap_ok!(update_dsu_opp_at(InstantMono(13_000_000))).is_none());
        assert_eq!(mock_reg_bank.read(0), DSU_IDLE_OPP);
    }

    /// Tests timer deadline deduplication, rescheduling, and callback completion/re-arming.
    #[test]
    fn test_iris_dsu_down_timer_arm_dedup_and_callback() {
        let Some(mock_reg_bank) = MockOppBankGuard::try_new() else {
            return true;
        };
        for (d, info) in DOMAIN_INFOS.iter().enumerate() {
            assert_ok!(set_domain_opp(d as u32, info.floor_opp));
        }

        // Ramp up to op5 at t = 3 ms (hold_until = 11 ms), then drop to idle at t = 5 ms.
        assert_ok!(set_domain_opp(3, 3));
        assert_true!(unwrap_ok!(update_dsu_opp_at(InstantMono(3_000_000))).is_none());
        assert_ok!(set_domain_opp(3, 21));
        let dl1 = unwrap_some!(unwrap_ok!(update_dsu_opp_at(InstantMono(5_000_000))));
        assert_eq!(dl1.0, 11_000_000);

        let mut armed = [0i64; 5];
        let mut arm_count = 0usize;
        arm_dsu_down_timer_with(dl1, |dl| {
            armed[arm_count] = dl.0;
            arm_count += 1;
        });
        // Repeated arm for the same deadline deduplicates without calling `arm_fn`.
        arm_dsu_down_timer_with(dl1, |dl| {
            armed[arm_count] = dl.0;
            arm_count += 1;
        });
        assert_eq!(arm_count, 1);
        assert_eq!(armed[0], 11_000_000);

        // Early callback at t = 10 ms re-arms for 11 ms without writing op21.
        mock_reg_bank.write(0, 0xbeef);
        handle_dsu_down_timer_at(InstantMono(10_000_000), |dl| {
            armed[arm_count] = dl.0;
            arm_count += 1;
        });
        assert_eq!(arm_count, 2);
        assert_eq!(armed[1], 11_000_000);
        assert_eq!(mock_reg_bank.read(0), 0xbeef);
        assert_eq!(DSU_ARMED_DEADLINE_NS.load(Ordering::SeqCst), 11_000_000);
        arm_dsu_down_timer_with(dl1, |dl| {
            armed[arm_count] = dl.0;
            arm_count += 1;
        });
        assert_eq!(arm_count, 2);

        // Callback at t = 11 ms applies op21, clears armed deadline, and does not re-arm.
        handle_dsu_down_timer_at(InstantMono(11_000_000), |dl| {
            armed[arm_count] = dl.0;
            arm_count += 1;
        });
        assert_eq!(arm_count, 2);
        assert_eq!(mock_reg_bank.read(0), DSU_IDLE_OPP);
        assert_eq!(DSU_ARMED_DEADLINE_NS.load(Ordering::SeqCst), InstantMono::INFINITE_PAST.0);

        // Ramp to op8 at t = 12 ms (hold_until = 20 ms) and record `dl2 = 20 ms`, then spike up to
        // op5 at t = 15 ms (extending hold_until to 23 ms) while `DSU_ARMED_DEADLINE_NS == dl2`, so
        // `arm_dsu_down_timer_with` must invoke `arm_fn` again for the later deadline (20 -> 23 ms).
        assert_ok!(set_domain_opp(3, 5));
        assert_true!(unwrap_ok!(update_dsu_opp_at(InstantMono(12_000_000))).is_none());
        assert_ok!(set_domain_opp(3, 21));
        let dl2 = unwrap_some!(unwrap_ok!(update_dsu_opp_at(InstantMono(13_000_000))));
        assert_eq!(dl2.0, 20_000_000);
        arm_dsu_down_timer_with(dl2, |dl| {
            armed[arm_count] = dl.0;
            arm_count += 1;
        });
        assert_eq!(arm_count, 3);
        assert_eq!(armed[2], 20_000_000);
        assert_eq!(DSU_ARMED_DEADLINE_NS.load(Ordering::SeqCst), 20_000_000);

        assert_ok!(set_domain_opp(3, 3));
        assert_true!(unwrap_ok!(update_dsu_opp_at(InstantMono(15_000_000))).is_none());
        assert_ok!(set_domain_opp(3, 21));
        let dl3 = unwrap_some!(unwrap_ok!(update_dsu_opp_at(InstantMono(16_000_000))));
        assert_eq!(dl3.0, 23_000_000);
        arm_dsu_down_timer_with(dl3, |dl| {
            armed[arm_count] = dl.0;
            arm_count += 1;
        });
        assert_eq!(arm_count, 4);
        assert_eq!(armed[3], 23_000_000);
        assert_eq!(DSU_ARMED_DEADLINE_NS.load(Ordering::SeqCst), 23_000_000);

        // Stale callback after ramping back up (`target_dsu_opp == last_opp`) clears the armed
        // deadline without writing MMIO or re-arming.
        assert_ok!(set_domain_opp(3, 3));
        assert_true!(unwrap_ok!(update_dsu_opp_at(InstantMono(17_000_000))).is_none());
        mock_reg_bank.write(0, 0xbeef);
        handle_dsu_down_timer_at(InstantMono(23_000_000), |_| {
            arm_count += 1;
        });
        assert_eq!(arm_count, 4);
        assert_eq!(mock_reg_bank.read(0), 0xbeef);
        assert_eq!(DSU_ARMED_DEADLINE_NS.load(Ordering::SeqCst), InstantMono::INFINITE_PAST.0);
    }

    /// Tests integer-floor boot-boost rate calculation, overflow, and zero-max safety.
    #[test]
    fn test_iris_compute_boot_boost_rate() {
        assert_true!(compute_boot_boost_rate(500, 0).is_none());
        assert_true!(compute_boot_boost_rate(u64::MAX, u64::MAX).is_none());
        assert_eq!(unwrap_some!(compute_boot_boost_rate(1000, 1000)), 1000);
        // Integer floor keeps rate at/below exact ratio so `find_active_power_level_for_rate`
        // selects `boot_opp` rather than rounding up to `boot_opp - 1`.
        assert_eq!(unwrap_some!(compute_boot_boost_rate(333, 1000)), 333);
        assert_eq!(unwrap_some!(compute_boot_boost_rate(1, 3)), 333);
        assert_eq!(unwrap_some!(compute_boot_boost_rate(2, 3)), 666);
        assert_eq!(unwrap_some!(compute_boot_boost_rate(811, 1024)), 791);
        assert_eq!(unwrap_some!(compute_boot_boost_rate(0, 1000)), 0);
    }

    const EMPTY_DOMAINS: [zbi::CpuEnergyModelDomain; 4] = [zbi::CpuEnergyModelDomain {
        cpu_mask: 0,
        max_rate: 0,
        domain_id: 0,
        opp_count: 0,
        opps: [zbi::CpuEnergyModelOpp {
            frequency_khz: 0,
            capacity: 0,
            power_uw: 0,
            voltage_mv: 0,
            static_power_uw: 0,
        }; zbi::KERNEL_DRIVER_CPU_ENERGY_MODEL_MAX_OPPS as usize],
    }; 4];

    /// Tests that passing an empty or incomplete config to `iris_power_init` returns gracefully.
    #[test]
    fn test_iris_power_init_empty_or_incomplete_config() {
        iris_power_init(&[]);
        iris_power_init(&EMPTY_DOMAINS);
    }

    /// Tests `zbi_domains_complete` across domain counts and per-domain `opp_count` values.
    #[test]
    fn test_zbi_domains_complete() {
        assert_false!(zbi_domains_complete(&EMPTY_DOMAINS[..3]));
        assert_false!(zbi_domains_complete(&EMPTY_DOMAINS));

        // Allocate the 2,656-byte 4-domain fixture on the kernel heap to keep it off the 8 KB
        // kernel thread stack.
        let mut uninit =
            Box::<[zbi::CpuEnergyModelDomain]>::try_new_uninit_slice(EMPTY_DOMAINS.len()).unwrap();
        for slot in uninit.iter_mut() {
            slot.write(EMPTY_DOMAINS[0]);
        }
        // SAFETY: Every element in `uninit` was initialized above.
        let mut domains = unsafe { uninit.assume_init() };
        domains[0].opp_count = 1;
        domains[1].opp_count = 1;
        domains[2].opp_count = 1;
        assert_false!(zbi_domains_complete(&domains));

        domains[3].opp_count = 1;
        assert_true!(zbi_domains_complete(&domains));
    }

    /// Tests that zero-capacity OPPs clamp frequency-derived processing rates to at least 1.
    #[test]
    fn test_build_domain_energy_model_zero_capacity_clamps_rate() {
        let mut domain = zbi::CpuEnergyModelDomain {
            cpu_mask: 0x03,
            max_rate: 0,
            domain_id: 0,
            opp_count: 2,
            opps: [zbi::CpuEnergyModelOpp {
                frequency_khz: 0,
                capacity: 0,
                power_uw: 0,
                voltage_mv: 0,
                static_power_uw: 0,
            }; zbi::KERNEL_DRIVER_CPU_ENERGY_MODEL_MAX_OPPS as usize],
        };
        domain.opps[0].frequency_khz = 500_000;
        domain.opps[1].frequency_khz = 1_000_000;

        let mut names = [IdleNameBuf::EMPTY; MAX_PSCI_IDLE_STATES];
        let levels =
            unwrap_some!(build_domain_energy_model(0, &domain, 0x03, &[], true, &mut names))
                .active_levels;
        assert_eq!(levels.len(), 2);
        assert_eq!(levels[0].processing_rate, 1);
        assert_eq!(levels[1].processing_rate, 1);

        // With a non-zero `max_rate`, zero-capacity OPPs scale proportionally by frequency via
        // `div_ceil`, while `frequency_khz == 0` still clamps to 1.
        domain.max_rate = 100;
        domain.opp_count = 3;
        domain.opps[0].frequency_khz = 0;
        domain.opps[1].frequency_khz = 500_000;
        domain.opps[2].frequency_khz = 1_000_000;
        let scaled =
            unwrap_some!(build_domain_energy_model(0, &domain, 0x03, &[], true, &mut names))
                .active_levels;
        assert_eq!(scaled.len(), 3);
        assert_eq!(scaled[0].processing_rate, 1);
        assert_eq!(scaled[1].processing_rate, 50);
        assert_eq!(scaled[2].processing_rate, 100);
    }

    /// Tests OPP sorting and `static_power_uw` conversion in `build_domain_energy_model`.
    #[test]
    fn test_build_domain_energy_model_opp_sorting() {
        // Ascending OPPs (500MHz, 1000MHz, 2000MHz) with non-monotonic static leakage (1800 uW ->
        // 1500 uW -> 3200 uW).
        let mut domain = zbi::CpuEnergyModelDomain {
            cpu_mask: 0x03,
            max_rate: 150,
            domain_id: 0,
            opp_count: 3,
            opps: [zbi::CpuEnergyModelOpp {
                frequency_khz: 0,
                capacity: 0,
                power_uw: 0,
                voltage_mv: 0,
                static_power_uw: 0,
            }; zbi::KERNEL_DRIVER_CPU_ENERGY_MODEL_MAX_OPPS as usize],
        };
        domain.opps[0] = zbi::CpuEnergyModelOpp {
            frequency_khz: 500_000,
            capacity: 50,
            power_uw: 100,
            voltage_mv: 700,
            static_power_uw: 1_800,
        };
        domain.opps[1] = zbi::CpuEnergyModelOpp {
            frequency_khz: 1_000_000,
            capacity: 100,
            power_uw: 200,
            voltage_mv: 800,
            static_power_uw: 1_500,
        };
        domain.opps[2] = zbi::CpuEnergyModelOpp {
            frequency_khz: 2_000_000,
            capacity: 150,
            power_uw: 300,
            voltage_mv: 900,
            static_power_uw: 3_200,
        };

        let mut names = [IdleNameBuf::EMPTY; MAX_PSCI_IDLE_STATES];
        let asc_levels =
            unwrap_some!(build_domain_energy_model(0, &domain, 0x03, &[], true, &mut names))
                .active_levels;

        // Reverse in place to test descending OPPs (2000MHz, 1000MHz, 500MHz) without allocating a
        // second 664-byte `CpuEnergyModelDomain` on the kernel stack.
        domain.opps[..3].reverse();
        let desc_levels =
            unwrap_some!(build_domain_energy_model(0, &domain, 0x03, &[], true, &mut names))
                .active_levels;

        assert_eq!(asc_levels.len(), 3);
        assert_eq!(desc_levels.len(), 3);
        for (asc, desc) in asc_levels.iter().zip(desc_levels.iter()) {
            assert_eq!(asc.options, desc.options);
            assert_eq!(asc.processing_rate, desc.processing_rate);
            assert_eq!(asc.frequency_khz, desc.frequency_khz);
            assert_eq!(asc.active_power_nw, desc.active_power_nw);
            assert_eq!(asc.static_power_nw, desc.static_power_nw);
            assert_eq!(asc.control_interface, desc.control_interface);
            assert_eq!(asc.control_argument, desc.control_argument);
            assert_true!(asc.diagnostic_name == desc.diagnostic_name);
        }
        assert_true!(*asc_levels == *desc_levels);

        // Verify 0-based active level ordering: Level 0 = 50 (ctrl arg 2), Level 1 = 100 (ctrl arg
        // 1), Level 2 = 150 (ctrl arg 0).
        assert_eq!(asc_levels[0].processing_rate, 50);
        assert_eq!(asc_levels[0].frequency_khz, 500_000);
        assert_eq!(asc_levels[0].active_power_nw, 100_000);
        assert_eq!(asc_levels[0].static_power_nw, 1_800_000);
        assert_eq!(asc_levels[0].control_interface, ControlInterface::CpuDriver);
        assert_eq!(asc_levels[0].control_argument, 2);

        assert_eq!(asc_levels[1].processing_rate, 100);
        assert_eq!(asc_levels[1].frequency_khz, 1_000_000);
        assert_eq!(asc_levels[1].active_power_nw, 200_000);
        assert_eq!(asc_levels[1].static_power_nw, 1_500_000);
        assert_eq!(asc_levels[1].control_argument, 1);

        assert_eq!(asc_levels[2].processing_rate, 150);
        assert_eq!(asc_levels[2].frequency_khz, 2_000_000);
        assert_eq!(asc_levels[2].active_power_nw, 300_000);
        assert_eq!(asc_levels[2].static_power_nw, 3_200_000);
        assert_eq!(asc_levels[2].control_argument, 0);
    }

    /// Tests that `build_domain_energy_model` filters out power levels below `floor_opp`.
    #[test]
    fn test_build_domain_energy_model_opp_filtering_below_floor() {
        // Create a domain with 24 OPPs (frequencies 100MHz to 2400MHz, ctrl args 0..23).
        let mut domain = zbi::CpuEnergyModelDomain {
            cpu_mask: 0x60,
            max_rate: 2400,
            domain_id: 2,
            opp_count: 24,
            opps: [zbi::CpuEnergyModelOpp {
                frequency_khz: 0,
                capacity: 0,
                power_uw: 0,
                voltage_mv: 0,
                static_power_uw: 0,
            }; zbi::KERNEL_DRIVER_CPU_ENERGY_MODEL_MAX_OPPS as usize],
        };
        for (i, opp) in domain.opps.iter_mut().enumerate().take(24) {
            *opp = zbi::CpuEnergyModelOpp {
                frequency_khz: ((i + 1) * 100_000) as u32,
                capacity: ((i + 1) * 100) as u32,
                power_uw: ((i + 1) * 50) as u32,
                voltage_mv: 800,
                static_power_uw: ((i + 1) * 10) as u32,
            };
        }

        // Domain 2 has floor_opp = 20. Control args > 20 (i.e. 21..23) must be filtered out.
        let mut names = [IdleNameBuf::EMPTY; MAX_PSCI_IDLE_STATES];
        let levels =
            unwrap_some!(build_domain_energy_model(2, &domain, 0x60, &[], true, &mut names))
                .active_levels;

        // 21 active OPP levels (ctrl args 0..20).
        assert_eq!(levels.len(), 21);

        // Slowest active level (index 0) should correspond to floor_opp (ctrl arg 20).
        assert_eq!(levels[0].control_argument, 20);
        assert_eq!(levels[0].processing_rate, 400);
        assert_eq!(levels[0].static_power_nw, 40_000);

        // Fastest active level (index 20) should correspond to max OPP (ctrl arg 0).
        assert_eq!(levels[20].control_argument, 0);
        assert_eq!(levels[20].processing_rate, 2400);
        assert_eq!(levels[20].static_power_nw, 240_000);
    }

    // Builds an Extended-format PSCI state (`StateType` is bit 30).
    const fn make_psci_state(
        power_state: u32,
        flags: u32,
        entry_latency_us: u32,
        exit_latency_us: u32,
        min_residency_us: u32,
        cpu_mask: u64,
    ) -> PsciCpuSuspendState {
        PsciCpuSuspendState {
            power_state,
            flags: ArmPsciCpuSuspendStateFlags::from_bits_retain(flags),
            is_powerdown: (power_state & (1 << 30)) != 0,
            cpu_mask_is_fallback: false,
            entry_latency_us,
            exit_latency_us,
            min_residency_us,
            cpu_mask,
        }
    }

    const fn make_fallback_psci_state(
        power_state: u32,
        flags: u32,
        entry_latency_us: u32,
        exit_latency_us: u32,
        min_residency_us: u32,
        cpu_mask: u64,
    ) -> PsciCpuSuspendState {
        let mut state = make_psci_state(
            power_state,
            flags,
            entry_latency_us,
            exit_latency_us,
            min_residency_us,
            cpu_mask,
        );
        state.cpu_mask_is_fallback = true;
        state
    }

    // Two-OPP test domain and synthetic PSCI idle states stored in `.rodata` to keep the 856-byte
    // fixtures off the 8 KB kernel thread stack.
    const SAMPLE_DOMAIN: zbi::CpuEnergyModelDomain = {
        let mut domain = EMPTY_DOMAINS[0];
        domain.cpu_mask = 0x60;
        domain.max_rate = 500;
        domain.domain_id = 2;
        domain.opp_count = 2;
        domain.opps[0] = zbi::CpuEnergyModelOpp {
            frequency_khz: 1_000_000,
            capacity: 250,
            power_uw: 200,
            voltage_mv: 800,
            static_power_uw: 1_200,
        };
        domain.opps[1] = zbi::CpuEnergyModelOpp {
            frequency_khz: 2_000_000,
            capacity: 500,
            power_uw: 400,
            voltage_mv: 900,
            static_power_uw: 2_800,
        };
        domain
    };

    // Deliberately unsorted, with states that only some or none of the domain's CPUs may enter.
    const SAMPLE_PSCI_STATES: [PsciCpuSuspendState; 6] = [
        // System-wide C4.
        make_psci_state(0x4002_0100, 0x3, 400, 1_000, 5_000, 0xff),
        // Other cluster's C2 shares `power_state` but must not merge its slower timings.
        make_psci_state(0x4000_0002, 0x1, 900, 900, 9_000, 0x1c),
        // Cluster C3 spanning domains 2 and 3.
        make_psci_state(0x4001_0010, 0x3, 200, 500, 2_000, 0xe0),
        // This domain's per-CPU C2.
        make_psci_state(0x4000_0002, 0x1, 50, 100, 500, 0x60),
        // Per-CPU retention (`!is_powerdown`, timer kept on).
        make_psci_state(0x0000_0001, 0x0, 20, 40, 120, 0x60),
        // Only CPU 6: excluded because CPU 5 cannot enter it.
        make_psci_state(0x4000_0005, 0x1, 1, 1, 1, 0x40),
    ];

    /// Tests PSCI diagnostic name formatting at zero, multi-digit hex, and max-width bounds.
    #[test]
    fn test_idle_name_buf_formats_zero_and_max_power_state() {
        let mut name = IdleNameBuf::EMPTY;
        assert_true!(name.set_psci_name(true, 0xffff_ffff) == "PSCI_DOMAIN_0xffffffff");
        assert_true!(name.set_psci_name(true, 0x89ab_cdef) == "PSCI_DOMAIN_0x89abcdef");
        // Reusing the same buffer for `power_state == 0` truncates cleanly to 12 bytes.
        assert_true!(name.set_psci_name(false, 0) == "PSCI_CPU_0x0");
    }

    /// Tests that the domain's PSCI idle states are populated with latencies, scope, and flags.
    #[test]
    fn test_build_domain_energy_model_psci_idle_states() {
        let mut names = [IdleNameBuf::EMPTY; MAX_PSCI_IDLE_STATES];
        let model = unwrap_some!(build_domain_energy_model(
            2,
            &SAMPLE_DOMAIN,
            0x60,
            &SAMPLE_PSCI_STATES,
            true,
            &mut names,
        ));

        assert_eq!(model.active_levels.len(), 2);
        assert_eq!(model.active_levels[0].control_interface, ControlInterface::CpuDriver);
        assert_eq!(model.active_levels[0].processing_rate, 250);
        assert_eq!(model.active_levels[0].control_argument, 1);
        assert_eq!(model.active_levels[0].active_power_nw, 200_000);
        assert_eq!(model.active_levels[0].static_power_nw, 1_200_000);
        assert_eq!(model.active_levels[1].control_interface, ControlInterface::CpuDriver);
        assert_eq!(model.active_levels[1].processing_rate, 500);
        assert_eq!(model.active_levels[1].control_argument, 0);
        assert_eq!(model.active_levels[1].active_power_nw, 400_000);
        assert_eq!(model.active_levels[1].static_power_nw, 2_800_000);

        // WFI + retention + C2 + C3 + C4 = 5 idle states, ordered shallowest to deepest.
        assert_eq!(model.idle_states.len(), 5);
        let wfi = &model.idle_states[0];
        assert_true!(wfi.power_model == IdlePowerModel::ClockGated);
        assert_eq!(wfi.entry_latency_ns, 0);
        assert_eq!(wfi.exit_latency_ns, 0);
        assert_eq!(wfi.min_residency_ns, 0);
        assert_eq!(wfi.scope_cpu_mask, 0);
        assert_eq!(wfi.flags.bits(), 0);
        assert_eq!(wfi.control_interface, ControlInterface::ArmWfi);
        assert_eq!(wfi.control_argument, 0);
        assert_true!(wfi.diagnostic_name == "WFI");

        // Index 1: per-CPU retention (clock-gated static leakage, timer kept on).
        let retention = &model.idle_states[1];
        assert_true!(retention.power_model == IdlePowerModel::ClockGated);
        assert_eq!(retention.entry_latency_ns, 20_000);
        assert_eq!(retention.exit_latency_ns, 40_000);
        assert_eq!(retention.min_residency_ns, 120_000);
        assert_eq!(retention.scope_cpu_mask, 0);
        assert_eq!(retention.flags.bits(), 0);
        assert_eq!(retention.control_interface, ControlInterface::ArmPsci);
        assert_eq!(retention.control_argument, 0x0000_0001);
        assert_true!(retention.diagnostic_name == "PSCI_CPU_0x1");

        // Index 2: per-CPU C2 (local timer stops).
        let c2 = &model.idle_states[2];
        assert_true!(c2.power_model == IdlePowerModel::PowerGated { residual_power_nw: 0 });
        assert_eq!(c2.entry_latency_ns, 50_000);
        assert_eq!(c2.exit_latency_ns, 100_000);
        assert_eq!(c2.min_residency_ns, 500_000);
        assert_eq!(c2.scope_cpu_mask, 0);
        assert_eq!(c2.flags.bits(), IdleStateFlags::LOCAL_TIMER_STOPS.bits());
        assert_eq!(c2.control_interface, ControlInterface::ArmPsci);
        assert_eq!(c2.control_argument, 0x4000_0002);
        assert_true!(c2.diagnostic_name == "PSCI_CPU_0x40000002");

        // Index 3: cluster C3 spanning domains 2 and 3.
        let c3 = &model.idle_states[3];
        assert_true!(c3.power_model == IdlePowerModel::PowerGated { residual_power_nw: 0 });
        assert_eq!(c3.entry_latency_ns, 200_000);
        assert_eq!(c3.exit_latency_ns, 500_000);
        assert_eq!(c3.min_residency_ns, 2_000_000);
        assert_eq!(c3.scope_cpu_mask, 0xe0);
        assert_eq!(c3.flags.bits(), IdleStateFlags::LOCAL_TIMER_STOPS.bits());
        assert_eq!(c3.control_interface, ControlInterface::ArmPsci);
        assert_eq!(c3.control_argument, 0x4001_0010);
        assert_true!(c3.diagnostic_name == "PSCI_DOMAIN_0x40010010");

        // Index 4: system-wide C4.
        let c4 = &model.idle_states[4];
        assert_true!(c4.power_model == IdlePowerModel::PowerGated { residual_power_nw: 0 });
        assert_eq!(c4.entry_latency_ns, 400_000);
        assert_eq!(c4.exit_latency_ns, 1_000_000);
        assert_eq!(c4.min_residency_ns, 5_000_000);
        assert_eq!(c4.scope_cpu_mask, 0xff);
        assert_eq!(c4.flags.bits(), IdleStateFlags::LOCAL_TIMER_STOPS.bits());
        assert_eq!(c4.control_interface, ControlInterface::ArmPsci);
        assert_eq!(c4.control_argument, 0x4002_0100);
        assert_true!(c4.diagnostic_name == "PSCI_DOMAIN_0x40020100");
    }

    /// Tests that `EnergyModel::create_from_config` accepts Iris PSCI idle states.
    #[test]
    fn test_psci_idle_model_is_accepted_by_energy_model() {
        let mut names = [IdleNameBuf::EMPTY; MAX_PSCI_IDLE_STATES];
        let allocated = unwrap_some!(build_domain_energy_model(
            2,
            &SAMPLE_DOMAIN,
            0x60,
            &SAMPLE_PSCI_STATES,
            true,
            &mut names,
        ));
        let config = PowerDomainConfig {
            domain_id: 2,
            cpu_mask: 0x60,
            active_levels: &allocated.active_levels,
            idle_states: &allocated.idle_states,
            active_transitions: &[],
        };
        let energy_model =
            unwrap_ok!(EnergyModel::create_from_config(&config, 0), "valid iris energy model");

        assert_eq!(energy_model.active_levels().len(), 2);
        assert_eq!(energy_model.idle_states().len(), 5);

        // Indices 0..=1 are ClockGated (WFI and retention); indices 2..=4 are PowerGated PSCI
        // power-down states shallowest-first.
        assert_eq!(energy_model.idle_states()[0].control(), ControlInterface::ArmWfi);
        assert_true!(energy_model.idle_states()[0].power_model() == IdlePowerModel::ClockGated);
        assert_eq!(energy_model.idle_states()[1].control_argument(), 0x0000_0001);
        assert_true!(energy_model.idle_states()[1].power_model() == IdlePowerModel::ClockGated);
        assert_false!(energy_model.idle_states()[1].local_timer_stops());
        assert_eq!(energy_model.idle_states()[1].scope_cpu_mask(), 0);
        assert_eq!(energy_model.idle_states()[2].control_argument(), 0x4000_0002);
        assert_true!(energy_model.idle_states()[2].local_timer_stops());
        assert_eq!(energy_model.idle_states()[2].scope_cpu_mask(), 0);
        assert_eq!(energy_model.idle_states()[3].state_index(), 3);
        assert_true!(
            energy_model.idle_states()[3].power_model()
                == IdlePowerModel::PowerGated { residual_power_nw: 0 }
        );
        assert_eq!(energy_model.idle_states()[3].control_argument(), 0x4001_0010);
        assert_eq!(energy_model.idle_states()[3].scope_cpu_mask(), 0xe0);
        assert_eq!(energy_model.idle_states()[3].exit_latency_ns(), 500_000);
        assert_eq!(energy_model.idle_states()[4].control_argument(), 0x4002_0100);
        assert_eq!(energy_model.idle_states()[4].scope_cpu_mask(), 0xff);

        // Clock-gated WFI and standby/retention states scale with the active OPP's
        // static_power_nw, whereas power-gated PSCI states consume 0 nW independent of active OPP.
        for clock_gated_idx in 0..=1 {
            assert_eq!(energy_model.idle_power_nw(clock_gated_idx, Some(0)), 1_200_000);
            assert_eq!(energy_model.idle_power_nw(clock_gated_idx, Some(1)), 2_800_000);
        }
        for state_idx in 2..5 {
            assert_eq!(energy_model.idle_power_nw(state_idx, Some(0)), 0);
            assert_eq!(energy_model.idle_power_nw(state_idx, Some(1)), 0);
        }

        // Verify `EnergyModel` copied diagnostic names inline out of `allocated` and `names`, and
        // check `u32::MAX` microsecond-to-nanosecond widening without 32-bit overflow.
        drop(allocated);
        names.fill(IdleNameBuf::EMPTY);
        assert_true!(energy_model.idle_states()[0].name() == b"WFI".as_slice());
        assert_true!(energy_model.idle_states()[1].name() == b"PSCI_CPU_0x1".as_slice());
        assert_true!(energy_model.idle_states()[2].name() == b"PSCI_CPU_0x40000002".as_slice());
        assert_true!(energy_model.idle_states()[3].name() == b"PSCI_DOMAIN_0x40010010".as_slice());
        assert_true!(energy_model.idle_states()[4].name() == b"PSCI_DOMAIN_0x40020100".as_slice());

        const MAX_US_STATE: [PsciCpuSuspendState; 1] =
            [make_psci_state(0x4000_00ff, 0x1, u32::MAX, u32::MAX, u32::MAX, 0x60)];
        let max_us_model = unwrap_some!(build_domain_energy_model(
            2,
            &SAMPLE_DOMAIN,
            0x60,
            &MAX_US_STATE,
            true,
            &mut names,
        ));
        assert_eq!(max_us_model.idle_states[1].entry_latency_ns, 4_294_967_295_000);
        assert_eq!(max_us_model.idle_states[1].exit_latency_ns, 4_294_967_295_000);
        assert_eq!(max_us_model.idle_states[1].min_residency_ns, 4_294_967_295_000);
    }

    /// Tests that cluster and system PSCI states route across `DOMAIN_CPU_MASKS` domains.
    #[test]
    fn test_build_domain_energy_model_psci_cluster_state_spans_domains() {
        // Domain 0 (`0x03`) matches only system C4 (`0xff`); domain 1 (`0x1c`) matches its per-CPU
        // C2 (`0x1c`) and system C4 (`0xff`).
        let mut d0_names = [IdleNameBuf::EMPTY; MAX_PSCI_IDLE_STATES];
        let d0_model = unwrap_some!(build_domain_energy_model(
            0,
            &SAMPLE_DOMAIN,
            DOMAIN_CPU_MASKS[0],
            &SAMPLE_PSCI_STATES,
            true,
            &mut d0_names,
        ));
        assert_eq!(d0_model.idle_states.len(), 2);
        assert_eq!(d0_model.idle_states[1].control_argument, 0x4002_0100);

        let mut d1_names = [IdleNameBuf::EMPTY; MAX_PSCI_IDLE_STATES];
        let d1_model = unwrap_some!(build_domain_energy_model(
            1,
            &SAMPLE_DOMAIN,
            DOMAIN_CPU_MASKS[1],
            &SAMPLE_PSCI_STATES,
            true,
            &mut d1_names,
        ));
        assert_eq!(d1_model.idle_states.len(), 3);
        assert_eq!(d1_model.idle_states[1].control_argument, 0x4002_0100);
        assert_eq!(d1_model.idle_states[2].control_argument, 0x4000_0002);

        let mut names = [IdleNameBuf::EMPTY; MAX_PSCI_IDLE_STATES];
        let big_model = unwrap_some!(build_domain_energy_model(
            3,
            &SAMPLE_DOMAIN,
            DOMAIN_CPU_MASKS[3],
            &SAMPLE_PSCI_STATES,
            true,
            &mut names,
        ));
        assert_eq!(big_model.active_levels.len(), 2);
        // WFI + cluster C3 (0xe0) + system C4 (0xff).
        assert_eq!(big_model.idle_states.len(), 3);
        assert_eq!(big_model.idle_states[1].control_argument, 0x4001_0010);
        assert_eq!(big_model.idle_states[1].scope_cpu_mask, 0xe0);
        assert_eq!(big_model.idle_states[1].exit_latency_ns, 500_000);
        assert_eq!(big_model.idle_states[2].control_argument, 0x4002_0100);
        assert_eq!(big_model.idle_states[2].scope_cpu_mask, 0xff);
    }

    /// Tests that domain-targeted PSCI states are omitted when OS-initiated mode is disabled.
    #[test]
    fn test_build_domain_energy_model_psci_omits_domain_states_without_osi() {
        // Domain 2 keeps WFI + retention + per-CPU C2 while omitting cluster C3 and system C4.
        let mut names = [IdleNameBuf::EMPTY; MAX_PSCI_IDLE_STATES];
        let model = unwrap_some!(build_domain_energy_model(
            2,
            &SAMPLE_DOMAIN,
            0x60,
            &SAMPLE_PSCI_STATES,
            false,
            &mut names,
        ));
        assert_eq!(model.idle_states.len(), 3);
        assert_eq!(model.idle_states[0].control_interface, ControlInterface::ArmWfi);
        assert_eq!(model.idle_states[1].control_argument, 0x0000_0001);
        assert_eq!(model.idle_states[1].scope_cpu_mask, 0);
        assert_true!(model.idle_states[1].diagnostic_name == "PSCI_CPU_0x1");
        assert_eq!(model.idle_states[2].control_argument, 0x4000_0002);
        assert_eq!(model.idle_states[2].scope_cpu_mask, 0);
        assert_true!(model.idle_states[2].diagnostic_name == "PSCI_CPU_0x40000002");

        // Domain 3 (`0x80`) only matches domain-targeted states in `SAMPLE_PSCI_STATES`, so
        // disabling domain states leaves clock-gated WFI only.
        let mut big_names = [IdleNameBuf::EMPTY; MAX_PSCI_IDLE_STATES];
        let big_model = unwrap_some!(build_domain_energy_model(
            3,
            &SAMPLE_DOMAIN,
            0x80,
            &SAMPLE_PSCI_STATES,
            false,
            &mut big_names,
        ));
        assert_eq!(big_model.idle_states.len(), 1);
        assert_eq!(big_model.idle_states[0].control_interface, ControlInterface::ArmWfi);
    }

    /// Tests mixed-flag duplicate PSCI states and the 8-state cap without OS-initiated mode.
    #[test]
    fn test_build_domain_energy_model_psci_mixed_duplicates_and_cap_without_osi() {
        // A duplicate `power_state` on this domain that carries `TARGETS_POWER_DOMAIN` on only one
        // entry is still excluded after merging, while an unrelated cluster's domain state
        // (`0x1c`) sharing a `power_state` ID does not suppress this domain's per-CPU state
        // (`0x60`), and omitted shallow domain states do not consume `MAX_PSCI_IDLE_STATES` slots.
        const MIXED_STATES: [PsciCpuSuspendState; 12] = [
            make_psci_state(0x4001_0010, 0x1, 5, 10, 50, 0x60),
            make_psci_state(0x4001_0010, 0x2, 5, 10, 50, 0xe0),
            make_psci_state(0x4002_0100, 0x3, 6, 12, 60, 0xff),
            make_psci_state(0x4000_0001, 0x3, 1, 1, 1, 0x1c),
            make_psci_state(0x4000_0001, 0x1, 10, 100, 300, 0x60),
            make_psci_state(0x4000_0002, 0x1, 20, 200, 600, 0x60),
            make_psci_state(0x4000_0003, 0x1, 30, 300, 900, 0x60),
            make_psci_state(0x4000_0004, 0x1, 40, 400, 1_200, 0x60),
            make_psci_state(0x4000_0005, 0x1, 50, 500, 1_500, 0x60),
            make_psci_state(0x4000_0006, 0x1, 60, 600, 1_800, 0x60),
            make_psci_state(0x4000_0007, 0x1, 70, 700, 2_100, 0x60),
            make_psci_state(0x4000_0008, 0x1, 80, 800, 2_400, 0x60),
        ];
        const EXPECTED_NAMES: [&str; MAX_PSCI_IDLE_STATES] = [
            "PSCI_CPU_0x40000001",
            "PSCI_CPU_0x40000002",
            "PSCI_CPU_0x40000003",
            "PSCI_CPU_0x40000004",
            "PSCI_CPU_0x40000005",
            "PSCI_CPU_0x40000006",
            "PSCI_CPU_0x40000007",
            "PSCI_CPU_0x40000008",
        ];
        let mut names = [IdleNameBuf::EMPTY; MAX_PSCI_IDLE_STATES];
        let mixed_model = unwrap_some!(build_domain_energy_model(
            2,
            &SAMPLE_DOMAIN,
            0x60,
            &MIXED_STATES,
            false,
            &mut names,
        ));
        assert_eq!(mixed_model.idle_states.len(), 1 + MAX_PSCI_IDLE_STATES);
        for (idx, id_low) in (1u64..=8).enumerate() {
            assert_eq!(mixed_model.idle_states[1 + idx].control_argument, 0x4000_0000 | id_low);
            assert_eq!(mixed_model.idle_states[1 + idx].scope_cpu_mask, 0);
            assert_true!(mixed_model.idle_states[1 + idx].diagnostic_name == EXPECTED_NAMES[idx]);
        }
    }

    /// Tests that a domain-targeted PSCI state without `LOCAL_TIMER_STOPS` keeps the local timer.
    #[test]
    fn test_build_domain_energy_model_psci_domain_state_without_timer_stop() {
        let psci_states = [make_psci_state(0x4001_0011, 0x2, 100, 200, 1_000, 0xe0)];
        let mut names = [IdleNameBuf::EMPTY; MAX_PSCI_IDLE_STATES];

        let model = unwrap_some!(build_domain_energy_model(
            2,
            &SAMPLE_DOMAIN,
            0x60,
            &psci_states,
            true,
            &mut names,
        ));

        assert_eq!(model.idle_states.len(), 2);
        assert_eq!(model.idle_states[1].flags.bits(), 0);
        assert_eq!(model.idle_states[1].scope_cpu_mask, 0xe0);
        assert_true!(model.idle_states[1].diagnostic_name == "PSCI_DOMAIN_0x40010011");
    }

    /// Tests that duplicate `power_state` entries merge flags, domain masks, and timings.
    #[test]
    fn test_build_domain_energy_model_psci_deduplicates_power_state() {
        // When a per-CPU entry (`0x70`, `flags = 0x1`) merges with a domain-targeted entry
        // (`0xe0`, `flags = 0x2`), `scope_cpu_mask` retains only the domain-targeted mask (`0xe0`)
        // in either input order so CPU 4 (`0x10`) outside the PSCI domain is not required-idle.
        let per_cpu_then_domain = [
            make_psci_state(0x4001_0010, 0x1, 300, 400, 2_500, 0x70),
            make_psci_state(0x4001_0010, 0x2, 200, 600, 2_000, 0xe0),
        ];
        let mut names = [IdleNameBuf::EMPTY; MAX_PSCI_IDLE_STATES];
        let model = unwrap_some!(build_domain_energy_model(
            2,
            &SAMPLE_DOMAIN,
            0x60,
            &per_cpu_then_domain,
            true,
            &mut names,
        ));
        assert_eq!(model.idle_states.len(), 2);
        let merged = &model.idle_states[1];
        assert_true!(merged.power_model == IdlePowerModel::PowerGated { residual_power_nw: 0 });
        assert_eq!(merged.control_argument, 0x4001_0010);
        assert_eq!(merged.entry_latency_ns, 300_000);
        assert_eq!(merged.exit_latency_ns, 600_000);
        assert_eq!(merged.min_residency_ns, 2_500_000);
        assert_eq!(merged.scope_cpu_mask, 0xe0);
        assert_eq!(merged.flags.bits(), IdleStateFlags::LOCAL_TIMER_STOPS.bits());
        assert_true!(merged.diagnostic_name == "PSCI_DOMAIN_0x40010010");

        let domain_then_per_cpu = [per_cpu_then_domain[1], per_cpu_then_domain[0]];
        let mut rev_names = [IdleNameBuf::EMPTY; MAX_PSCI_IDLE_STATES];
        let rev_model = unwrap_some!(build_domain_energy_model(
            2,
            &SAMPLE_DOMAIN,
            0x60,
            &domain_then_per_cpu,
            true,
            &mut rev_names,
        ));
        assert_true!(
            rev_model.idle_states[1].power_model
                == IdlePowerModel::PowerGated { residual_power_nw: 0 }
        );
        assert_eq!(rev_model.idle_states[1].scope_cpu_mask, 0xe0);
        assert_eq!(rev_model.idle_states[1].flags.bits(), IdleStateFlags::LOCAL_TIMER_STOPS.bits());

        // Two domain-targeted entries sharing a `power_state` still union their `cpu_mask`s.
        let two_domain_entries = [
            make_psci_state(0x4001_0010, 0x3, 300, 400, 2_500, 0x70),
            make_psci_state(0x4001_0010, 0x2, 200, 600, 2_000, 0xe0),
        ];
        let mut dom_names = [IdleNameBuf::EMPTY; MAX_PSCI_IDLE_STATES];
        let dom_model = unwrap_some!(build_domain_energy_model(
            2,
            &SAMPLE_DOMAIN,
            0x60,
            &two_domain_entries,
            true,
            &mut dom_names,
        ));
        assert_eq!(dom_model.idle_states[1].scope_cpu_mask, 0xf0);
    }

    /// Tests that duplicate `power_state` entries are collapsed before applying the 8-state cap.
    #[test]
    fn test_build_domain_energy_model_psci_dedups_before_capping() {
        // Nine unique per-CPU `power_state`s (`0x4000_0001..=0x4000_0009`) plus a duplicate of
        // `0x4000_0002` at index 9 (`>= MAX_PSCI_IDLE_STATES`) carrying worse timings and a
        // superset `cpu_mask`.
        const PSCI_STATES: [PsciCpuSuspendState; 10] = [
            make_psci_state(0x4000_0001, 0x1, 10, 100, 300, 0xff),
            make_psci_state(0x4000_0002, 0x1, 20, 200, 600, 0x60),
            make_psci_state(0x4000_0003, 0x1, 30, 300, 900, 0xff),
            make_psci_state(0x4000_0004, 0x1, 40, 400, 1_200, 0xff),
            make_psci_state(0x4000_0005, 0x1, 50, 500, 1_500, 0xff),
            make_psci_state(0x4000_0006, 0x1, 60, 600, 1_800, 0xff),
            make_psci_state(0x4000_0007, 0x1, 70, 700, 2_100, 0xff),
            make_psci_state(0x4000_0008, 0x1, 80, 800, 2_400, 0xff),
            make_psci_state(0x4000_0009, 0x1, 90, 900, 2_700, 0xff),
            make_psci_state(0x4000_0002, 0x1, 75, 250, 650, 0xff),
        ];

        let mut names = [IdleNameBuf::EMPTY; MAX_PSCI_IDLE_STATES];
        let model = unwrap_some!(build_domain_energy_model(
            2,
            &SAMPLE_DOMAIN,
            0x60,
            &PSCI_STATES,
            true,
            &mut names,
        ));
        // 10 entries collapse to 9 unique `power_state`s, then cap to WFI + 8 (`1..=8`).
        assert_eq!(model.idle_states.len(), 1 + MAX_PSCI_IDLE_STATES);

        // `0x4000_0002` merged the trailing duplicate's slower timings before capping, while
        // keeping `scope_cpu_mask == 0` because it remains per-CPU (`flags == 0x1`).
        let merged = &model.idle_states[2];
        assert_eq!(merged.control_argument, 0x4000_0002);
        assert_eq!(merged.entry_latency_ns, 75_000);
        assert_eq!(merged.exit_latency_ns, 250_000);
        assert_eq!(merged.min_residency_ns, 650_000);
        assert_eq!(merged.scope_cpu_mask, 0);

        assert_eq!(model.idle_states[1].control_argument, 0x4000_0001);
        assert_eq!(model.idle_states[1].scope_cpu_mask, 0);
        assert_eq!(model.idle_states[8].control_argument, 0x4000_0008);
        assert_eq!(model.idle_states[8].scope_cpu_mask, 0);
    }

    /// Tests that unmapped boot-shim fallback masks and zero-residency entries are skipped on Iris.
    #[test]
    fn test_build_domain_energy_model_psci_skips_fallback_and_zero_residency() {
        const FALLBACK_ZERO_AND_EXPLICIT: [PsciCpuSuspendState; 5] = [
            make_fallback_psci_state(0x4000_0002, 0x1, 50, 100, 500, 0xff),
            make_fallback_psci_state(0x4001_0010, 0x3, 200, 500, 2_000, 0xff),
            // Zero-residency retention and power-down states must be dropped so `ARM_WFI` stays at
            // `idle_states()[0]` and power-collapse never advertises 0 ns break-even residency.
            make_psci_state(0x0000_0001, 0x0, 0, 0, 0, 0x60),
            make_psci_state(0x4000_0003, 0x1, 50, 100, 0, 0x60),
            // Explicit system-wide `0xff` state (`cpu_mask_is_fallback == false`) is still kept.
            make_psci_state(0x4002_0100, 0x3, 400, 1_000, 5_000, 0xff),
        ];

        let mut names = [IdleNameBuf::EMPTY; MAX_PSCI_IDLE_STATES];
        let model = unwrap_some!(build_domain_energy_model(
            2,
            &SAMPLE_DOMAIN,
            0x60,
            &FALLBACK_ZERO_AND_EXPLICIT,
            true,
            &mut names,
        ));
        assert_eq!(model.idle_states.len(), 2);
        assert_eq!(model.idle_states[0].control_interface, ControlInterface::ArmWfi);
        assert_eq!(model.idle_states[1].control_argument, 0x4002_0100);
        assert_eq!(model.idle_states[1].scope_cpu_mask, 0xff);

        // If only fallback or zero-residency entries exist, the domain degrades cleanly to WFI.
        let mut skipped_only_names = [IdleNameBuf::EMPTY; MAX_PSCI_IDLE_STATES];
        let skipped_only = unwrap_some!(build_domain_energy_model(
            2,
            &SAMPLE_DOMAIN,
            0x60,
            &FALLBACK_ZERO_AND_EXPLICIT[..4],
            true,
            &mut skipped_only_names,
        ));
        assert_eq!(skipped_only.idle_states.len(), 1);
        assert_eq!(skipped_only.idle_states[0].control_interface, ControlInterface::ArmWfi);

        // A zero-residency duplicate merges into its characterized twin before the zero-residency
        // filter runs, so the kept state retains the duplicate's worst-case latencies.
        const ZERO_RESIDENCY_DUPLICATE: [PsciCpuSuspendState; 2] = [
            make_psci_state(0x4000_0002, 0x1, 50, 100, 500, 0x60),
            make_psci_state(0x4000_0002, 0x1, 80, 300, 0, 0x60),
        ];
        let mut dup_names = [IdleNameBuf::EMPTY; MAX_PSCI_IDLE_STATES];
        let dup_model = unwrap_some!(build_domain_energy_model(
            2,
            &SAMPLE_DOMAIN,
            0x60,
            &ZERO_RESIDENCY_DUPLICATE,
            true,
            &mut dup_names,
        ));
        assert_eq!(dup_model.idle_states.len(), 2);
        assert_eq!(dup_model.idle_states[1].entry_latency_ns, 80_000);
        assert_eq!(dup_model.idle_states[1].exit_latency_ns, 300_000);
        assert_eq!(dup_model.idle_states[1].min_residency_ns, 500_000);

        // Zero-residency entries are filtered before the 8-state cap and never evict a
        // characterized state.
        drop(model);
        const ZERO_RESIDENCY_PLUS_FULL_CAP: [PsciCpuSuspendState; 9] = [
            make_psci_state(0x0000_0001, 0x0, 0, 0, 0, 0x60),
            make_psci_state(0x4000_0001, 0x1, 10, 100, 300, 0x60),
            make_psci_state(0x4000_0002, 0x1, 20, 200, 600, 0x60),
            make_psci_state(0x4000_0003, 0x1, 30, 300, 900, 0x60),
            make_psci_state(0x4000_0004, 0x1, 40, 400, 1_200, 0x60),
            make_psci_state(0x4000_0005, 0x1, 50, 500, 1_500, 0x60),
            make_psci_state(0x4000_0006, 0x1, 60, 600, 1_800, 0x60),
            make_psci_state(0x4000_0007, 0x1, 70, 700, 2_100, 0x60),
            make_psci_state(0x4000_0008, 0x1, 80, 800, 2_400, 0x60),
        ];
        let cap_model = unwrap_some!(build_domain_energy_model(
            2,
            &SAMPLE_DOMAIN,
            0x60,
            &ZERO_RESIDENCY_PLUS_FULL_CAP,
            true,
            &mut names,
        ));
        assert_eq!(cap_model.idle_states.len(), 1 + MAX_PSCI_IDLE_STATES);
        assert_eq!(cap_model.idle_states[1].control_argument, 0x4000_0001);
        assert_eq!(cap_model.idle_states[8].control_argument, 0x4000_0008);
    }

    /// Tests that a domain without PSCI idle states keeps only clock-gated WFI.
    #[test]
    fn test_build_domain_energy_model_without_psci_states_keeps_wfi_only() {
        let mut names = [IdleNameBuf::EMPTY; MAX_PSCI_IDLE_STATES];
        let wfi_only_model =
            unwrap_some!(build_domain_energy_model(2, &SAMPLE_DOMAIN, 0x60, &[], true, &mut names));
        assert_eq!(wfi_only_model.active_levels.len(), 2);
        assert_eq!(wfi_only_model.idle_states.len(), 1);
        assert_eq!(wfi_only_model.idle_states[0].control_interface, ControlInterface::ArmWfi);
    }

    /// Tests that a zero `cpu_mask` does not match any PSCI idle states.
    #[test]
    fn test_build_domain_energy_model_psci_zero_cpu_mask_skips_idle_states() {
        let mut names = [IdleNameBuf::EMPTY; MAX_PSCI_IDLE_STATES];
        let model = unwrap_some!(build_domain_energy_model(
            2,
            &SAMPLE_DOMAIN,
            0,
            &SAMPLE_PSCI_STATES,
            true,
            &mut names,
        ));
        assert_eq!(model.active_levels.len(), 2);
        assert_eq!(model.idle_states.len(), 1);
        assert_eq!(model.idle_states[0].control_interface, ControlInterface::ArmWfi);
    }

    /// Tests that power-down states take priority under the 8-state cap before `EnergyModel` sort.
    #[test]
    fn test_build_domain_energy_model_psci_caps_at_max_idle_states() {
        // Eight power-down states (`0x4000_005b` and `0x4000_005d..=0x4000_0063`) plus two
        // retention states (`0x0000_005a` and `0x0000_005c`) exercise cap-survival priority and
        // every tiebreaker in `(min_residency_us, exit_latency_us, entry_latency_us, power_state)`.
        const PSCI_STATES: [PsciCpuSuspendState; 10] = [
            // Deepest power-down state: survives ahead of shallower retention states when 8
            // power-down states compete for 8 slots.
            make_psci_state(0x4000_005b, 0x1, 90, 900, 4_000, 0x60),
            // Deeper retention state (`!is_powerdown`): dropped ahead of `0x0000_005c`.
            make_psci_state(0x0000_005a, 0x0, 85, 850, 3_600, 0x60),
            // Shallower retention state (`!is_powerdown`): dropped when all 8 power-down states are
            // present, but survives and re-sorts to `idle_states[1]` when `<= 7` power-down states
            // are present.
            make_psci_state(0x0000_005c, 0x0, 80, 800, 100, 0x60),
            // Ties residency=2_000, higher exit latency.
            make_psci_state(0x4000_005d, 0x1, 70, 700, 2_000, 0x60),
            // Ties residency=2_000 and exit=500, higher entry latency.
            make_psci_state(0x4000_005e, 0x1, 95, 500, 2_000, 0x60),
            make_psci_state(0x4000_005f, 0x1, 20, 500, 2_000, 0x60),
            // Ties all timings with `0x4000_0060`, higher `power_state`.
            make_psci_state(0x4000_0061, 0x1, 40, 300, 1_000, 0x60),
            make_psci_state(0x4000_0060, 0x1, 40, 300, 1_000, 0x60),
            make_psci_state(0x4000_0062, 0x1, 30, 200, 800, 0x60),
            make_psci_state(0x4000_0063, 0x1, 10, 100, 400, 0x60),
        ];

        // Case 1: 8 power-down + 2 retention -> all 8 power-down states (including deepest
        // `0x4000_005b`) survive, while both retention states are dropped.
        let mut names = [IdleNameBuf::EMPTY; MAX_PSCI_IDLE_STATES];
        let all_powerdown = unwrap_some!(build_domain_energy_model(
            2,
            &SAMPLE_DOMAIN,
            0x60,
            &PSCI_STATES,
            true,
            &mut names,
        ));
        assert_eq!(all_powerdown.idle_states.len(), 1 + MAX_PSCI_IDLE_STATES);
        assert_eq!(all_powerdown.idle_states[1].control_argument, 0x4000_0063);
        assert_eq!(all_powerdown.idle_states[2].control_argument, 0x4000_0062);
        assert_eq!(all_powerdown.idle_states[3].control_argument, 0x4000_0060);
        assert_eq!(all_powerdown.idle_states[4].control_argument, 0x4000_0061);
        assert_eq!(all_powerdown.idle_states[5].control_argument, 0x4000_005f);
        assert_eq!(all_powerdown.idle_states[6].control_argument, 0x4000_005e);
        assert_eq!(all_powerdown.idle_states[7].control_argument, 0x4000_005d);
        assert_eq!(all_powerdown.idle_states[8].control_argument, 0x4000_005b);

        // Case 2: 7 power-down + 2 retention (`&PSCI_STATES[1..]`) -> shallower retention
        // `0x0000_005c` takes the 8th slot ahead of `0x0000_005a`, then re-sorts to index 1
        // (`ClockGated`) ahead of the 7 `PowerGated` power-down states to match `EnergyModel`.
        let mut mixed_names = [IdleNameBuf::EMPTY; MAX_PSCI_IDLE_STATES];
        let model = unwrap_some!(build_domain_energy_model(
            2,
            &SAMPLE_DOMAIN,
            0x60,
            &PSCI_STATES[1..],
            true,
            &mut mixed_names,
        ));
        assert_eq!(model.idle_states.len(), 1 + MAX_PSCI_IDLE_STATES);
        assert_eq!(model.idle_states[1].control_argument, 0x0000_005c);
        assert_true!(model.idle_states[1].power_model == IdlePowerModel::ClockGated);
        assert_eq!(model.idle_states[2].control_argument, 0x4000_0063);
        assert_eq!(model.idle_states[3].control_argument, 0x4000_0062);
        assert_eq!(model.idle_states[4].control_argument, 0x4000_0060);
        assert_eq!(model.idle_states[5].control_argument, 0x4000_0061);
        assert_eq!(model.idle_states[6].control_argument, 0x4000_005f);
        assert_eq!(model.idle_states[7].control_argument, 0x4000_005e);
        assert_eq!(model.idle_states[8].control_argument, 0x4000_005d);

        // Verify `EnergyModel::create_from_config` ranks the re-sorted survivors identically.
        let config = PowerDomainConfig {
            domain_id: 2,
            cpu_mask: 0x60,
            active_levels: &model.active_levels,
            idle_states: &model.idle_states,
            active_transitions: &[],
        };
        let energy_model = unwrap_ok!(EnergyModel::create_from_config(&config, 0));
        assert_eq!(energy_model.idle_states()[0].control(), ControlInterface::ArmWfi);
        for idx in 1..=MAX_PSCI_IDLE_STATES {
            assert_eq!(
                energy_model.idle_states()[idx].control_argument(),
                model.idle_states[idx].control_argument
            );
        }
    }

    /// Tests that cap eviction breaks `min_residency_us` ties by exit, entry, and `power_state`.
    #[test]
    fn test_build_domain_energy_model_psci_cap_eviction_tiebreakers() {
        const CAP_TIE_STATES: [PsciCpuSuspendState; 11] = [
            make_psci_state(0x4000_0001, 0x1, 10, 100, 100, 0x60),
            make_psci_state(0x4000_0002, 0x1, 10, 100, 200, 0x60),
            make_psci_state(0x4000_0003, 0x1, 10, 100, 300, 0x60),
            make_psci_state(0x4000_0004, 0x1, 10, 100, 400, 0x60),
            make_psci_state(0x4000_0005, 0x1, 10, 100, 500, 0x60),
            make_psci_state(0x4000_0006, 0x1, 10, 100, 600, 0x60),
            make_psci_state(0x4000_0007, 0x1, 10, 100, 700, 0x60),
            // Worse exit_latency_us (700 > 500), despite lower entry_latency_us and power_state.
            make_psci_state(0x4000_0070, 0x1, 10, 700, 2_000, 0x60),
            // Tied exit_latency_us (500), worse entry_latency_us (95 > 40), lower power_state.
            make_psci_state(0x4000_0071, 0x1, 95, 500, 2_000, 0x60),
            // Tied residency/exit/entry, higher power_state (0x73 > 0x72).
            make_psci_state(0x4000_0073, 0x1, 40, 500, 2_000, 0x60),
            // Winner for the 8th PSCI slot.
            make_psci_state(0x4000_0072, 0x1, 40, 500, 2_000, 0x60),
        ];

        let mut names = [IdleNameBuf::EMPTY; MAX_PSCI_IDLE_STATES];
        let model = unwrap_some!(build_domain_energy_model(
            2,
            &SAMPLE_DOMAIN,
            0x60,
            &CAP_TIE_STATES,
            true,
            &mut names,
        ));
        assert_eq!(model.idle_states.len(), 1 + MAX_PSCI_IDLE_STATES);
        assert_eq!(model.idle_states[8].control_argument, 0x4000_0072);
    }
}
