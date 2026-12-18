// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Per-CPU AMD SVM state: capability probing, enabling SVM across all CPUs, lock-free per-CPU
//! ASID allocation, and synchronous NPT TLB shootdowns.

use core::pin::Pin;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use debug::dprintf;
use kalloc::Box;
use kalloc::prelude::*;
use ksync::{KCell, KMutex};
use lazy_init::{LazyInit, NoCheck};
use pin_init::pin_init;
use zx_status::Status;

use super::vmcb::TlbControl;
use crate::arch_rs::x86::feature::{
    CpuidLeaf, X86_FEATURE_SVM, X86_FEATURE_SVM_DECODE_ASSISTS, X86_FEATURE_SVM_FLUSH_BY_ASID,
    X86_FEATURE_SVM_NP, X86_FEATURE_SVM_NRIPS, X86_FEATURE_SVM_PAUSE_FILTER,
    X86_FEATURE_SVM_PAUSE_FILTER_THRESHOLD, X86_FEATURE_SVM_VMCB_CLEAN, X86_FEATURE_SVM_VNMI,
    X86CpuidLeafNum, x86_feature_test, x86_get_cpuid_leaf,
};
use crate::arch_rs::x86::registers::{
    X86_EFER_SVME, X86_MSR_AMD_VM_CR, X86_MSR_AMD_VM_CR_SVMDIS, X86_MSR_AMD_VM_HSAVE_PA,
    X86_MSR_IA32_EFER,
};
use crate::arch_rs::x86::x86::{read_msr, write_msr};
use crate::arch_rs::{curr_cpu_num, ints_disabled, max_num_cpus};
use crate::hypervisor::cpu::percpu_exec;
use crate::hypervisor::page::Page;
use crate::kernel::mp::{self, INVALID_CPU, MpIpiTarget, SMP_MAX_CPUS, cpu_num_t, sync_exec};
use crate::kernel::types::PAddr;
use crate::ksync_kernel::TrackedMutex;

/// AMD SVM capabilities reported by CPUID leaf `0x8000_000A`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) struct SvmInfo {
    pub(in super::super) revision: u8,
    pub(in super::super) nasid: u32,
    pub(in super::super) np: bool,
    pub(in super::super) nrips: bool,
    pub(in super::super) vmcb_clean: bool,
    pub(in super::super) flush_by_asid: bool,
    pub(in super::super) decode_assists: bool,
    pub(in super::super) pause_filter: bool,
    pub(in super::super) pause_filter_threshold: bool,
    pub(in super::super) vnmi: bool,
}

impl SvmInfo {
    /// Parses and validates an AMD SVM CPUID leaf (`0x8000_000A`).
    ///
    /// Requires `revision >= 1`, `nasid >= 2` (ASID 0 is reserved for the host), Nested Paging
    /// (`NP`), and Next RIP Save (`NRIPS`). Decode Assists (`DecodeAssists`) is optional; when
    /// absent, `#NPF` traps and `CR0`/`CR4` write intercepts fall back to fetching guest
    /// instruction bytes via `GuestPhysicalAspace::read`.
    pub(in super::super) fn from_cpuid(leaf: CpuidLeaf) -> Result<Self, Status> {
        let revision = (leaf.a & 0xff) as u8;
        let nasid = leaf.b;
        let edx = leaf.d;

        let info = Self {
            revision,
            nasid,
            np: (edx & (1u32 << X86_FEATURE_SVM_NP.bit)) != 0,
            nrips: (edx & (1u32 << X86_FEATURE_SVM_NRIPS.bit)) != 0,
            vmcb_clean: (edx & (1u32 << X86_FEATURE_SVM_VMCB_CLEAN.bit)) != 0,
            flush_by_asid: (edx & (1u32 << X86_FEATURE_SVM_FLUSH_BY_ASID.bit)) != 0,
            decode_assists: (edx & (1u32 << X86_FEATURE_SVM_DECODE_ASSISTS.bit)) != 0,
            pause_filter: (edx & (1u32 << X86_FEATURE_SVM_PAUSE_FILTER.bit)) != 0,
            pause_filter_threshold: (edx & (1u32 << X86_FEATURE_SVM_PAUSE_FILTER_THRESHOLD.bit))
                != 0,
            vnmi: (edx & (1u32 << X86_FEATURE_SVM_VNMI.bit)) != 0,
        };

        if info.revision < 1 || info.nasid < 2 || !info.np || !info.nrips {
            return Err(Status::NOT_SUPPORTED);
        }
        Ok(info)
    }

    /// Reads and validates AMD SVM capabilities from the cached CPUID tables.
    ///
    /// # Safety-usable invariant
    ///
    /// When this returns `Ok(info)`, all online CPUs support AMD SVM (`X86_FEATURE_SVM`, so
    /// `X86_MSR_AMD_VM_CR` and `X86_MSR_AMD_VM_HSAVE_PA` exist on every CPU), `info.revision >= 1`,
    /// `info.nasid >= 2`, and `NP` and `NRIPS` are supported.
    pub(in super::super) fn read() -> Result<Self, Status> {
        if !x86_feature_test(X86_FEATURE_SVM) {
            return Err(Status::NOT_SUPPORTED);
        }
        let leaf = x86_get_cpuid_leaf(X86CpuidLeafNum::SvmFeatures).ok_or(Status::NOT_SUPPORTED)?;
        Self::from_cpuid(leaf)
    }
}

// -----------------------------------------------------------------------------
// Per-physical-CPU ASID allocator
// -----------------------------------------------------------------------------

/// Per-VCPU cached ASID assignment bound to a specific physical CPU and generation.
///
/// Decoupled from per-guest `vcpu_id` (`1..=64`) so guests with more VCPUs than `NASID - 1`
/// (including the architectural minimum `NASID == 2`) operate seamlessly via rollover.
/// Intentionally neither `Clone` nor `Copy` so safe code cannot duplicate an ASID token across
/// VCPUs.
#[derive(Debug)]
pub(super) struct SvmVcpuAsid {
    /// Physical CPU on which `asid` was allocated, or [`INVALID_CPU`] if unassigned.
    cpu: cpu_num_t,
    /// Assigned guest ASID (`1..nasid`), or `0` if unassigned. ASID 0 is reserved for the host.
    asid: u32,
    /// Per-CPU ASID generation in which `asid` was allocated (`0` if unassigned).
    generation: u64,
    /// Whether a TLB flush for this ASID is still pending completion by a non-aborted `VMRUN`.
    pending_flush: bool,
}

impl SvmVcpuAsid {
    /// Creates an unassigned [`SvmVcpuAsid`].
    #[inline]
    pub(super) const fn new() -> Self {
        Self { cpu: INVALID_CPU, asid: 0, generation: 0, pending_flush: false }
    }

    /// Returns the currently assigned guest ASID (`1..nasid`), or `0` if unassigned.
    #[inline]
    pub(super) const fn asid(&self) -> u32 {
        self.asid
    }

    /// Marks this VCPU's cached ASID as needing a TLB flush on the next `VMRUN`.
    #[inline]
    pub(super) fn request_tlb_flush(&mut self) {
        self.pending_flush = true;
    }

    /// Clears `pending_flush` after `VMRUN` executed and applied any requested `TLB_CONTROL` flush.
    ///
    /// Callers must call this **only** after `VMRUN` returns with
    /// `exit_code != ExitCode::INVALID && exit_code != ExitCode::BUSY` (per AMD APM Vol. 2
    /// Sections 15.5.1 and 15.16); see [`svm_enter_asm`](super::state::svm_enter_asm) for the full
    /// entry protocol.
    #[inline]
    pub(super) fn note_tlb_flushed(&mut self) {
        self.pending_flush = false;
    }
}

/// Output of [`assign_asid`] describing the `TLB_CONTROL` flush and VMCB clean-bit invalidation
/// required before the upcoming `VMRUN`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct AsidAssignment {
    /// `TLB_CONTROL` value to program into the guest VMCB before `VMRUN`.
    pub(super) tlb_control: TlbControl,
    /// `true` on the VCPU's first assignment or when switching physical CPUs (when callers must
    /// clear all `VMCB.control.clean` bits per AMD APM Vol. 2 Section 15.15).
    pub(super) clean_all: bool,
}

/// Per-physical-CPU ASID allocator.
///
/// Every access to `SVM_PER_CPU_ASIDS[cpu]` (`svm_on_task` via `percpu_exec`,
/// `broadcast_svm_tlb_shootdown` inside `sync_exec`, and `assign_asid` under `AutoVmcb`) runs
/// strictly on the local CPU with interrupts disabled (`ints_disabled()`). Because there is no
/// cross-CPU concurrency on a single CPU's slot, separate full-width `generation: AtomicU64` and
/// `next_asid: AtomicU32` fields with `Ordering::Relaxed` loads and stores require no CAS retry
/// loop and impose no bit-packing limits. Aligned to a 64-byte cache line to avoid false sharing
/// across CPUs.
#[repr(align(64))]
struct SvmPerCpuAsid {
    generation: AtomicU64,
    next_asid: AtomicU32,
}

impl SvmPerCpuAsid {
    /// Creates a new per-CPU ASID allocator starting at generation `1` and `next_asid = 1`.
    #[inline]
    const fn new() -> Self {
        Self { generation: AtomicU64::new(1), next_asid: AtomicU32::new(1) }
    }

    #[inline]
    const fn next_gen(generation: u64) -> u64 {
        let next = generation.wrapping_add(1);
        if next == 0 { 1 } else { next }
    }

    /// Returns the current non-zero ASID generation for this CPU.
    ///
    /// Must be called on the owning CPU with interrupts disabled.
    #[cfg(ktest)]
    #[inline]
    fn generation(&self) -> u64 {
        debug_assert!(ints_disabled());
        // Relaxed: accessed only on the owning CPU with interrupts disabled.
        self.generation.load(Ordering::Relaxed)
    }

    /// Invalidates all previously assigned ASIDs on this CPU by advancing the generation and
    /// resetting `next_asid` to `1`.
    ///
    /// Must be called on the owning CPU with interrupts disabled.
    #[inline]
    fn invalidate_all(&self) {
        debug_assert!(ints_disabled());
        // Relaxed: accessed only on the owning CPU with interrupts disabled.
        let new_gen = Self::next_gen(self.generation.load(Ordering::Relaxed));
        self.generation.store(new_gen, Ordering::Relaxed);
        self.next_asid.store(1, Ordering::Relaxed);
    }

    /// Reuses or allocates a guest ASID (`1..nasid`) on `cpu_num` for `vcpu_asid`, returning the
    /// [`AsidAssignment`] required on the upcoming `VMRUN`.
    ///
    /// Must be called on the owning CPU with interrupts disabled.
    ///
    /// - Reuses the cached ASID with [`TlbControl::DO_NOTHING`] and `clean_all = false` when
    ///   `vcpu_asid` matches `cpu_num` and the current generation and `vcpu_asid.pending_flush` is
    ///   `false`.
    /// - On first use, CPU migration (`clean_all = true`), generation mismatch (rollover or
    ///   shootdown), rollover, or when `vcpu_asid.pending_flush` is `true`, keeps or allocates an
    ///   ASID with `vcpu_asid.pending_flush = true` and returns [`TlbControl::FLUSH_ASID`] when
    ///   `flush_by_asid` is `true`, or [`TlbControl::FLUSH_ALL`] otherwise.
    #[inline]
    fn assign(
        &self,
        cpu_num: cpu_num_t,
        nasid: u32,
        flush_by_asid: bool,
        vcpu_asid: &mut SvmVcpuAsid,
    ) -> AsidAssignment {
        debug_assert!(ints_disabled());
        assert!(nasid >= 2);

        // Hot path: single relaxed load (owning CPU with interrupts disabled).
        let cur_gen = self.generation.load(Ordering::Relaxed);
        let clean_all = if vcpu_asid.cpu == cpu_num
            && vcpu_asid.generation == cur_gen
            && vcpu_asid.asid >= 1
            && vcpu_asid.asid < nasid
        {
            if !vcpu_asid.pending_flush {
                return AsidAssignment { tlb_control: TlbControl::DO_NOTHING, clean_all: false };
            }
            core::hint::cold_path();
            false
        } else {
            core::hint::cold_path();
            self.assign_slow(cpu_num, nasid, vcpu_asid)
        };

        let tlb_control =
            if flush_by_asid { TlbControl::FLUSH_ASID } else { TlbControl::FLUSH_ALL };
        AsidAssignment { tlb_control, clean_all }
    }

    /// Outlined slow path for [`Self::assign`]: allocates the next ASID in `1..nasid`, rolling
    /// over the generation if all ASIDs have been handed out, and returns whether `vcpu_asid.cpu`
    /// changed (`clean_all`).
    #[cold]
    #[inline(never)]
    fn assign_slow(&self, cpu_num: cpu_num_t, nasid: u32, vcpu_asid: &mut SvmVcpuAsid) -> bool {
        debug_assert!(ints_disabled());
        assert!(nasid >= 2);

        // Relaxed: accessed only on the owning CPU with interrupts disabled.
        let generation = self.generation.load(Ordering::Relaxed);
        let next_asid = self.next_asid.load(Ordering::Relaxed);
        let (assigned_asid, assigned_gen) = if next_asid < nasid {
            self.next_asid.store(next_asid + 1, Ordering::Relaxed);
            (next_asid, generation)
        } else {
            let new_gen = Self::next_gen(generation);
            self.generation.store(new_gen, Ordering::Relaxed);
            self.next_asid.store(2, Ordering::Relaxed);
            (1, new_gen)
        };

        debug_assert!(assigned_asid >= 1 && assigned_asid < nasid);
        let clean_all = vcpu_asid.cpu != cpu_num;
        vcpu_asid.cpu = cpu_num;
        vcpu_asid.asid = assigned_asid;
        vcpu_asid.generation = assigned_gen;
        vcpu_asid.pending_flush = true;
        clean_all
    }
}

// -----------------------------------------------------------------------------
// Global per-CPU SVM pages and lifecycle state
// -----------------------------------------------------------------------------

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Box<[Page]>>();
};

#[ksync::guarded]
struct SvmGlobalState {
    #[mutex]
    lock: KMutex<TrackedMutex>,
    /// Dedicated per-CPU 4-KiB pages programmed into `VM_HSAVE_PA` (`0xC001_0117`).
    /// Never passed to `VMSAVE`/`VMLOAD`.
    #[guarded_by(lock)]
    hsave_pages: Box<[Page]>,
    /// Separate per-CPU 4-KiB pages passed to `VMSAVE`/`VMLOAD` for additional host state.
    #[guarded_by(lock)]
    host_vmcb_pages: Box<[Page]>,
}

static SVM_GLOBAL_STATE: LazyInit<SvmGlobalState, NoCheck> = LazyInit::uninit();

impl SvmGlobalState {
    /// Returns a reference to the globally initialized [`SvmGlobalState`].
    ///
    /// # Safety
    ///
    /// `LK_INIT_LEVEL_KERNEL` initialization (`init_svm_cpu_state`) must have completed.
    #[inline]
    unsafe fn get() -> &'static Self {
        // SAFETY: Caller guarantees `init_svm_cpu_state` completed at `LK_INIT_LEVEL_KERNEL`.
        unsafe { SVM_GLOBAL_STATE.get_unchecked() }
    }
}

/// Atomic only for reads; mutations hold the `SvmGlobalState` mutex.
static NUM_GUESTS: AtomicUsize = AtomicUsize::new(0);

/// Per-CPU ASID allocators, indexed by physical CPU number (`< SMP_MAX_CPUS`).
static SVM_PER_CPU_ASIDS: [SvmPerCpuAsid; SMP_MAX_CPUS] =
    [const { SvmPerCpuAsid::new() }; SMP_MAX_CPUS];

/// Lock-free table of per-CPU `host_vmcb_pages[cpu].physical_address()` values, published while
/// `NUM_GUESTS > 0` so `VMRUN` paths with interrupts disabled can read them without locking.
static HOST_VMCB_PAS: [AtomicU64; SMP_MAX_CPUS] = [const { AtomicU64::new(0) }; SMP_MAX_CPUS];

const _: () = {
    fn init_svm_cpu_state(_level: init::LkInitLevel) {
        // SAFETY: Init hooks run once on the boot CPU at `LK_INIT_LEVEL_KERNEL` before secondary
        // CPUs start and before any guest can be created (`broadcast_svm_tlb_shootdown` returns
        // early when `NUM_GUESTS == 0` and never accesses `SVM_GLOBAL_STATE`).
        unsafe {
            let Ok(()) = Pin::static_ref(&SVM_GLOBAL_STATE).init_pin(pin_init!(SvmGlobalState {
                lock <- KMutex::init(),
                hsave_pages: KCell::new(Box::empty_slice()),
                host_vmcb_pages: KCell::new(Box::empty_slice()),
            }));
        }
    }

    init::lk_init_hook!(x86_svm_cpu_state, init_svm_cpu_state, init::LK_INIT_LEVEL_KERNEL);
};

/// Enables SVM on the current CPU, programming `VM_HSAVE_PA` with `hsave_pages[cpu_num]`.
///
/// Returns `Ok(())` only after `EFER.SVME` is set and `VM_HSAVE_PA` is programmed, and `Err` only
/// before modifying either MSR.
///
/// # Safety
///
/// - Caller must execute at `CPL == 0` with interrupts and preemption disabled (`ints_disabled()`)
///   so the non-atomic `IA32_EFER` read-modify-write cannot race and this thread cannot migrate
///   between entry and `write_msr(VM_HSAVE_PA, hsave_pa)` (which would alias two CPUs onto one
///   HSAVE page).
/// - The current CPU must support SVM (`X86_FEATURE_SVM`).
/// - `cpu_num` must equal `curr_cpu_num()`, be `< hsave_pages.len()`, and be `< SMP_MAX_CPUS`.
/// - `hsave_pages[cpu_num]` must be an allocated, wired 4-KiB RAM page (non-zero, page-aligned
///   physical address `< MAXPHYADDR`) not otherwise accessed while SVM is enabled on this CPU
///   until `svm_off_task` clears `VM_HSAVE_PA` and `EFER.SVME`.
unsafe fn svm_on_task(hsave_pages: &[Page], cpu_num: cpu_num_t) -> Result<(), Status> {
    debug_assert!(ints_disabled());
    debug_assert_eq!(cpu_num, curr_cpu_num());

    // Check whether SVM is disabled in VM_CR (e.g. locked off by firmware).
    // SAFETY: Caller guarantees CPL 0 and `X86_FEATURE_SVM`, so `X86_MSR_AMD_VM_CR` exists.
    let vm_cr = unsafe { read_msr(X86_MSR_AMD_VM_CR) };
    if (vm_cr & X86_MSR_AMD_VM_CR_SVMDIS) != 0 {
        dprintf!(CRITICAL, "hypervisor: SVM disabled in VM_CR\n");
        return Err(Status::NOT_SUPPORTED);
    }

    let hsave_pa = hsave_pages[cpu_num as usize].physical_address();
    debug_assert!(hsave_pa.0 != 0 && page::is_aligned(hsave_pa.0));

    // Enable EFER.SVME.
    // SAFETY: Caller guarantees CPL 0, interrupts/preemption disabled (so the RMW on `IA32_EFER`
    // is atomic on this CPU), and `X86_FEATURE_SVM`; `VM_CR.SVMDIS == 0` was just verified above,
    // so setting `EFER.SVME` in `X86_MSR_IA32_EFER` is valid and will not `#GP`.
    unsafe {
        let efer = read_msr(X86_MSR_IA32_EFER);
        write_msr(X86_MSR_IA32_EFER, efer | X86_EFER_SVME);
    }

    // Program `VM_HSAVE_PA` with this CPU's dedicated HSAVE page.
    // SAFETY: Caller guarantees CPL 0, interrupts/preemption disabled (preventing CPU migration),
    // `X86_FEATURE_SVM` (so `X86_MSR_AMD_VM_HSAVE_PA` exists), and that `hsave_pa` is the
    // non-zero, page-aligned physical address (`< MAXPHYADDR`) of this CPU's dedicated wired RAM
    // page, which remains allocated and unaccessed until `svm_off_task` clears `VM_HSAVE_PA` and
    // `EFER.SVME`.
    unsafe { write_msr(X86_MSR_AMD_VM_HSAVE_PA, hsave_pa.0 as u64) };

    // Advance this CPU's ASID generation so the first VMRUN flushes any stale guest TLB entries.
    SVM_PER_CPU_ASIDS[cpu_num as usize].invalidate_all();

    Ok(())
}

/// Disables SVM on the current CPU by clearing `VM_HSAVE_PA` and `EFER.SVME`.
///
/// # Safety
///
/// - Caller must execute at `CPL == 0` with interrupts and preemption disabled (`ints_disabled()`)
///   so the non-atomic `IA32_EFER` read-modify-write cannot race and this thread cannot migrate
///   between clearing `VM_HSAVE_PA` and `EFER.SVME`.
/// - The current CPU must support SVM (`X86_FEATURE_SVM`) so `X86_MSR_AMD_VM_HSAVE_PA` exists.
/// - Global interrupts must be enabled (`GIF == 1`), and no guest may be executing `VMRUN` on
///   this CPU.
unsafe fn svm_off_task() {
    debug_assert!(ints_disabled());
    // SAFETY: Caller guarantees CPL 0, interrupts/preemption disabled, `X86_FEATURE_SVM` (so
    // `X86_MSR_AMD_VM_HSAVE_PA` exists), `GIF == 1`, and no guest is executing `VMRUN` on this
    // CPU, so clearing `VM_HSAVE_PA` and `EFER.SVME` in `IA32_EFER` is safe.
    unsafe {
        write_msr(X86_MSR_AMD_VM_HSAVE_PA, 0);
        let efer = read_msr(X86_MSR_IA32_EFER);
        write_msr(X86_MSR_IA32_EFER, efer & !X86_EFER_SVME);
    }
}

/// Allocates an array of `num_cpus` zero-filled wired 4-KiB pages.
///
/// # Safety-usable invariant
///
/// When this returns `Ok(pages)`, `pages.len() == num_cpus` and every element owns a distinct,
/// zero-filled, wired 4-KiB RAM page whose `physical_address()` is non-zero, page-aligned, and
/// within physical RAM (`< MAXPHYADDR`).
fn alloc_percpu_pages(num_cpus: usize) -> Result<Box<[Page]>, Status> {
    let mut pages =
        Box::<[Page]>::try_new_default_slice(num_cpus).map_err(|_| Status::NO_MEMORY)?;
    for page in pages.iter_mut() {
        page.alloc(0)?;
    }
    Ok(pages)
}

/// Enables AMD SVM on every online CPU if this is the first SVM guest.
///
/// Allocates two separate 4-KiB wired pages per CPU: one for `VM_HSAVE_PA` and a distinct host
/// VMCB page for `VMSAVE`/`VMLOAD`. Rolls back every CPU that enabled SVM on partial failure.
///
/// # Errors
///
/// - [`Status::NOT_SUPPORTED`] if the CPU lacks AMD SVM (`X86_FEATURE_SVM`), mandatory SVM
///   features ([`SvmInfo::read`]), or has firmware lock `VM_CR.SVMDIS` set on any online CPU
///   (after rolling back any CPUs already enabled).
/// - [`Status::NO_MEMORY`] if allocating either per-CPU page array fails.
///
/// # Panics
///
/// Panics if `max_num_cpus() > SMP_MAX_CPUS` or if `NUM_GUESTS` overflows `usize::MAX`.
///
/// # Safety
///
/// `LK_INIT_LEVEL_KERNEL` initialization must have completed (`init_svm_cpu_state`), and no CPU
/// may be unplugged or hotplug-onlined (`mp_cpu_hotplug` brings a secondary CPU online with
/// `EFER.SVME == 0` and `VM_HSAVE_PA == 0`) while `alloc_svm_state` runs or, if it returns
/// `Ok(())`, until the matching call to [`free_svm_state`] completes.
///
/// # Postconditions
///
/// - On `Ok(())`, every online CPU supports validated AMD SVM capabilities ([`SvmInfo::read`]),
///   has `EFER.SVME == 1` with `VM_HSAVE_PA` programmed to its dedicated wired 4-KiB RAM HSAVE
///   page, has its distinct dedicated wired 4-KiB RAM host VMCB page physical address published in
///   `HOST_VMCB_PAS` (accessible via [`host_vmcb_pa`]), and had its per-CPU ASID generation
///   invalidated (remaining active until the matching [`free_svm_state`] drops `NUM_GUESTS` to 0,
///   assuming no CPU hotplug per the precondition above).
// TODO(https://fxbug.dev/576430432): Coordinate SVM operation with `HotplugLock` / CPU hotplug
// so this can be safe once guest lifetime is managed in Rust.
pub(super) unsafe fn alloc_svm_state() -> Result<(), Status> {
    // SAFETY: Caller guarantees `LK_INIT_LEVEL_KERNEL` initialization has completed.
    let global_state = unsafe { SvmGlobalState::get() };
    ksync::lock!(let mut guard = global_state.lock_lock());
    if NUM_GUESTS.load(Ordering::SeqCst) == 0 {
        if !x86_feature_test(X86_FEATURE_SVM) {
            return Err(Status::NOT_SUPPORTED);
        }
        let _info = SvmInfo::read().inspect_err(|_| {
            dprintf!(CRITICAL, "hypervisor: required AMD SVM features not supported\n");
        })?;

        let num_cpus = max_num_cpus() as usize;
        assert!(num_cpus <= SMP_MAX_CPUS);

        // Allocate two strictly separate 4-KiB wired pages per CPU: HSAVE must never be passed to
        // VMSAVE/VMLOAD (AMD APM Vol. 2, Section 15.30.4).
        let hsave_pages = alloc_percpu_pages(num_cpus)?;
        let host_vmcb_pages = alloc_percpu_pages(num_cpus)?;
        for cpu in 0..num_cpus {
            debug_assert!(
                hsave_pages[cpu].physical_address() != host_vmcb_pages[cpu].physical_address()
            );
        }

        // Enable SVM on all online CPUs, rolling back any CPUs that succeeded on partial failure.
        // SAFETY: `percpu_exec` executes the task once on every online CPU (`< max_num_cpus() <=
        // SMP_MAX_CPUS`) with interrupts and preemption disabled (`mp::sync_exec`), passing
        // `curr_cpu_num()`. `SvmInfo::read()` confirmed homogeneous SVM support across all online
        // CPUs; kernel code runs at CPL 0; `alloc_percpu_pages` allocated `num_cpus` distinct
        // wired 4-KiB RAM pages in `hsave_pages` not otherwise accessed; and rollback below (on
        // partial failure) or `free_svm_state` (on success, given the caller's no-hotplug
        // precondition) clears `VM_HSAVE_PA` and `EFER.SVME` on every enabled CPU before dropping
        // `hsave_pages`.
        let cpu_mask = percpu_exec(|cpu_num| unsafe { svm_on_task(&hsave_pages, cpu_num) });
        if cpu_mask != mp::get_online_mask() {
            if cpu_mask != 0 {
                // SAFETY: Kernel code runs at CPL 0; `sync_exec` executes the callback with
                // interrupts and preemption disabled; `SvmInfo::read()` confirmed
                // `X86_FEATURE_SVM`; `GIF == 1` outside `svm_enter_asm`; and no guest is running
                // yet (`NUM_GUESTS == 0`).
                let task = || unsafe { svm_off_task() };
                // SAFETY: `MpIpiTarget::Mask` does not require interrupts to be disabled.
                unsafe { sync_exec(MpIpiTarget::Mask, cpu_mask, task) };
            }
            return Err(Status::NOT_SUPPORTED);
        }

        for cpu in 0..num_cpus {
            // Release pairs with `host_vmcb_pa`'s Acquire load to publish each freshly allocated
            // host VMCB page before any VCPU observes `NUM_GUESTS > 0`.
            HOST_VMCB_PAS[cpu]
                .store(host_vmcb_pages[cpu].physical_address().0 as u64, Ordering::Release);
        }

        *guard.as_mut().hsave_pages_mut() = hsave_pages;
        *guard.as_mut().host_vmcb_pages_mut() = host_vmcb_pages;
    }

    let prev_guests = NUM_GUESTS.fetch_add(1, Ordering::SeqCst);
    assert!(prev_guests != usize::MAX);
    Ok(())
}

/// Disables AMD SVM on every online CPU if this is the last SVM guest.
///
/// # Safety
///
/// Must be called after `LK_INIT_LEVEL_KERNEL` initialization has completed, at most once for each
/// prior successful call to [`alloc_svm_state`], only after all VCPUs of that guest have stopped
/// calling [`host_vmcb_pa`], [`assign_asid`], and [`svm_enter_asm`](super::state::svm_enter_asm)
/// (and will not call them again), and while no CPUs have been unplugged or hotplug-onlined since
/// SVM was enabled or are being hotplugged concurrently.
pub(super) unsafe fn free_svm_state() {
    // SAFETY: Caller guarantees `LK_INIT_LEVEL_KERNEL` initialization has completed.
    let global_state = unsafe { SvmGlobalState::get() };
    ksync::lock!(let mut guard = global_state.lock_lock());
    let prev_guests = NUM_GUESTS.fetch_sub(1, Ordering::SeqCst);
    debug_assert!(prev_guests != 0);
    if prev_guests == 1 {
        // SAFETY: Kernel code runs at CPL 0; `sync_exec` executes the callback with interrupts and
        // preemption disabled; `alloc_svm_state` previously verified `X86_FEATURE_SVM` before
        // enabling SVM; `GIF == 1` outside `svm_enter_asm`; and the caller guarantees no guest
        // VCPUs are running and no CPUs were unplugged or hotplug-onlined.
        let task = || unsafe { svm_off_task() };
        // SAFETY: `MpIpiTarget::All` does not require interrupts to be disabled.
        unsafe { sync_exec(MpIpiTarget::All, 0, task) };

        let num_cpus = max_num_cpus() as usize;
        for slot in &HOST_VMCB_PAS[..num_cpus] {
            // Relaxed: `SvmGlobalState::lock` is held and the caller guarantees no concurrent
            // `host_vmcb_pa()` readers remain once `NUM_GUESTS` drops to 0.
            slot.store(0, Ordering::Relaxed);
        }
        *guard.as_mut().hsave_pages_mut() = Box::empty_slice();
        *guard.as_mut().host_vmcb_pages_mut() = Box::empty_slice();
    }
}

/// Synchronously shoots down SVM NPT TLB state across all online CPUs.
///
/// Because AMD SVM has no host-mode `INVEPT` equivalent, this sends a synchronous IPI to every
/// online CPU (`MpIpiTarget::All`) when `NUM_GUESTS > 0`. Any CPU currently inside `VMRUN` takes
/// `#VMEXIT(VMEXIT_INTR)` (with `V_INTR_MASKING = 1`, `INTERCEPT_MISC1_INTR = 1`, and host
/// `RFLAGS.IF = 1` set inside `svm_enter_asm`) and exits the guest, and each CPU invalidates its
/// [`SvmPerCpuAsid`] generation inside the IPI callback so the next `VMRUN` flushes stale NPT TLB
/// entries before executing any guest instruction.
///
/// # Safety-usable invariant
///
/// Provided all SVM guests and VCPUs uphold the [`svm_enter_asm`](super::state::svm_enter_asm)
/// entry protocol (SVM enabled via [`alloc_svm_state`] without CPU unplug/hotplug-online, guest
/// VMCBs enabling `INTERCEPT_MISC1_INTR` and `IntCtl::V_INTR_MASKING`, calling [`assign_asid`]
/// with interrupts disabled continuously through `clgi`/`vmrun`, clearing `VMCB_CLEAN_ASID`
/// whenever `guest_asid` changes [per AMD APM Vol. 2 Table 15-3, `VMCB_CLEAN_ASID` covers only
/// `guest_asid` at `0x058`; `tlb_control` at `0x05C` is uncached and always read by `VMRUN`],
/// clearing all `control.clean` bits whenever [`AsidAssignment::clean_all`] is `true`, calling
/// [`SvmVcpuAsid::note_tlb_flushed`] only after a non-`INVALID`/`BUSY` exit, and on
/// `ExitCode::INTR` re-enabling host interrupts by dropping `AutoVmcb` before re-entering `VMRUN`
/// so pending LAPIC interrupts are acknowledged and do not deadlock `sync_exec`), upon return no
/// online CPU is executing a guest using pre-call NPT translations, and any future `VMRUN` on any
/// online CPU programs [`TlbControl::FLUSH_ASID`] (`0x03`) or [`TlbControl::FLUSH_ALL`] (`0x01`),
/// invalidating both nested TLB entries and nested paging-structure cache entries (AMD APM Vol. 2
/// Sections 15.16 and 15.25) before executing any guest instruction:
///
/// - When `NUM_GUESTS > 0`, `sync_exec(MpIpiTarget::All, ...)` synchronously interrupts every
///   online CPU and advances its [`SvmPerCpuAsid`] generation before returning.
/// - When `NUM_GUESTS == 0`, no SVM guest VCPUs are running, and the guest lifecycle ensures
///   `NUM_GUESTS` transitions `0 -> 1` in [`alloc_svm_state`] (invalidating every online CPU's
///   [`SvmPerCpuAsid`] generation) before any new guest can enter `VMRUN`, with no concurrent NPT
///   unmap during that `0 -> 1` transition on the same NPT.
pub(in super::super::super) fn broadcast_svm_tlb_shootdown() {
    // Fast path when no SVM guests exist (note that an NPT aspace can outlive its Guest due to
    // userspace handles). Re-enabling SVM in `alloc_svm_state` invalidates every CPU's ASID
    // generation before any new guest can enter `VMRUN`.
    if NUM_GUESTS.load(Ordering::SeqCst) == 0 {
        return;
    }

    // Because `invalidate_all()` only updates static `SVM_PER_CPU_ASIDS` memory and executes no
    // SVM instructions, it remains safe even if `free_svm_state()` concurrently disables SVM.
    // SAFETY: `MpIpiTarget::All` does not require interrupts to be disabled, and `sync_exec` runs
    // the callback on each online CPU (`curr_cpu_num() < SMP_MAX_CPUS`) with interrupts disabled.
    unsafe {
        sync_exec(MpIpiTarget::All, 0, || {
            SVM_PER_CPU_ASIDS[curr_cpu_num() as usize].invalidate_all();
        });
    }
}

/// Returns the physical address of the current CPU's dedicated host VMCB page (for
/// `VMSAVE`/`VMLOAD`).
///
/// Must be called with interrupts disabled (for example, under an active
/// [`AutoVmcb`](super::vmcb::AutoVmcb)) while SVM state is active (`NUM_GUESTS > 0`). Callers
/// must fetch this address inside the same interrupts-disabled critical section as each
/// [`svm_enter_asm`](super::state::svm_enter_asm) /
/// [`AutoVmcb::enter`](super::vmcb::AutoVmcb::enter) call and must never cache it across guest
/// exits or re-entries (where preemption/interrupt re-enabling could migrate the thread to a
/// different CPU and cause two CPUs to `VMSAVE`/`VMLOAD` the same host VMCB page).
///
/// # Safety-usable invariant
///
/// While interrupts remain disabled and SVM state remains active (`NUM_GUESTS > 0`), the returned
/// [`PAddr`] is non-zero, page-aligned (`< MAXPHYADDR`), and points to the current CPU's
/// dedicated wired RAM host VMCB page (distinct from `VM_HSAVE_PA`), which remains allocated until
/// [`free_svm_state`] drops `NUM_GUESTS` to 0.
///
/// # Panics
///
/// Panics if interrupts are enabled (`!ints_disabled()`), if `curr_cpu_num() >= SMP_MAX_CPUS`, or
/// if SVM state is not active on the current CPU (the published host VMCB physical address is zero
/// or not page-aligned).
#[inline]
pub(super) fn host_vmcb_pa() -> PAddr {
    assert!(ints_disabled());
    let cpu_num = curr_cpu_num();
    assert!((cpu_num as usize) < SMP_MAX_CPUS);
    // Acquire pairs with `alloc_svm_state`'s Release store publishing the initialized page.
    let pa = HOST_VMCB_PAS[cpu_num as usize].load(Ordering::Acquire) as usize;
    assert!(pa != 0 && page::is_aligned(pa));
    PAddr(pa)
}

/// Reuses or allocates a guest ASID for `vcpu_asid` on the current physical CPU, returning the
/// [`AsidAssignment`] (`tlb_control` and `clean_all`) required before the next `VMRUN`.
///
/// Callers must follow the ASID/TLB/clean-bit entry protocol documented on
/// [`svm_enter_asm`](super::state::svm_enter_asm): hold interrupts disabled continuously from
/// before calling `assign_asid` through `clgi`/`vmrun`, clear `VMCB_CLEAN_ASID` whenever
/// `guest_asid` changes, clear all `control.clean` bits whenever [`AsidAssignment::clean_all`] is
/// `true` (first run or CPU change, per AMD APM Vol. 2 Section 15.15), and call
/// [`SvmVcpuAsid::note_tlb_flushed`] only after a non-`INVALID`/`BUSY` exit.
///
/// # Panics
///
/// Panics if interrupts are enabled (`!ints_disabled()`), if `curr_cpu_num() >= SMP_MAX_CPUS`, if
/// the CPU lacks the cached SVM CPUID leaf (`0x8000_000A`), or if `NASID < 2`.
#[inline]
pub(super) fn assign_asid(vcpu_asid: &mut SvmVcpuAsid) -> AsidAssignment {
    assert!(ints_disabled());
    let cpu_num = curr_cpu_num();
    assert!((cpu_num as usize) < SMP_MAX_CPUS);
    let leaf = x86_get_cpuid_leaf(X86CpuidLeafNum::SvmFeatures)
        .expect("assign_asid called without SVM CPUID leaf");
    let nasid = leaf.b;
    let flush_by_asid = (leaf.d & (1u32 << X86_FEATURE_SVM_FLUSH_BY_ASID.bit)) != 0;
    SVM_PER_CPU_ASIDS[cpu_num as usize].assign(cpu_num, nasid, flush_by_asid, vcpu_asid)
}

/// Unit tests for AMD SVM per-CPU state, capability validation, and ASID allocation.
#[cfg(ktest)]
#[unittest::suite(name = "x86_svm_cpu_state")]
mod tests {
    use core::sync::atomic::{AtomicU32, AtomicU64};
    use kprint::kprintln;
    use unittest::{
        assert_ok, expect_eq, expect_err, expect_false, expect_ne, expect_true, unwrap_ok,
    };
    use zx_status::Status;

    use super::{
        AsidAssignment, SVM_PER_CPU_ASIDS, SvmInfo, SvmPerCpuAsid, SvmVcpuAsid, alloc_svm_state,
        assign_asid, broadcast_svm_tlb_shootdown, free_svm_state, host_vmcb_pa,
    };
    use crate::arch_rs::x86::feature::{
        CpuidLeaf, X86_FEATURE_SVM_DECODE_ASSISTS, X86_FEATURE_SVM_FLUSH_BY_ASID,
        X86_FEATURE_SVM_NP, X86_FEATURE_SVM_NRIPS, X86_FEATURE_SVM_PAUSE_FILTER,
        X86_FEATURE_SVM_PAUSE_FILTER_THRESHOLD, X86_FEATURE_SVM_VMCB_CLEAN, X86_FEATURE_SVM_VNMI,
    };
    use crate::arch_rs::x86::hypervisor::svm::state::{SvmGuestState, SvmState};
    use crate::arch_rs::x86::hypervisor::svm::vmcb::{AutoVmcb, ExitCode, TlbControl, Vmcb};
    use crate::arch_rs::x86::registers::{
        X86_EFER_SVME, X86_MSR_AMD_VM_HSAVE_PA, X86_MSR_IA32_EFER,
    };
    use crate::arch_rs::x86::x86::read_msr;
    use crate::arch_rs::{InterruptDisableGuard, curr_cpu_num, ints_disabled};
    use crate::hypervisor::page::PagePtr;

    const REQUIRED_SVM_EDX: u32 =
        (1u32 << X86_FEATURE_SVM_NP.bit) | (1u32 << X86_FEATURE_SVM_NRIPS.bit);

    /// Verifies `SvmInfo::from_cpuid` validates required SVM features and parses optional flags.
    #[test]
    fn svm_info_from_cpuid_validation() {
        let full_edx = REQUIRED_SVM_EDX
            | (1u32 << X86_FEATURE_SVM_DECODE_ASSISTS.bit)
            | (1u32 << X86_FEATURE_SVM_VMCB_CLEAN.bit)
            | (1u32 << X86_FEATURE_SVM_FLUSH_BY_ASID.bit)
            | (1u32 << X86_FEATURE_SVM_PAUSE_FILTER.bit)
            | (1u32 << X86_FEATURE_SVM_PAUSE_FILTER_THRESHOLD.bit)
            | (1u32 << X86_FEATURE_SVM_VNMI.bit);

        let valid_leaf = CpuidLeaf { a: 1, b: 64, c: 0, d: full_edx };
        let info = unwrap_ok!(SvmInfo::from_cpuid(valid_leaf));
        expect_eq!(info.revision, 1);
        expect_eq!(info.nasid, 64);
        expect_true!(info.np);
        expect_true!(info.nrips);
        expect_true!(info.decode_assists);
        expect_true!(info.vmcb_clean);
        expect_true!(info.flush_by_asid);
        expect_true!(info.pause_filter);
        expect_true!(info.pause_filter_threshold);
        expect_true!(info.vnmi);

        // Minimal required features only (no optional features, including no Decode Assists,
        // nasid == 2).
        let min_leaf = CpuidLeaf { a: 1, b: 2, c: 0, d: REQUIRED_SVM_EDX };
        let min_info = unwrap_ok!(SvmInfo::from_cpuid(min_leaf));
        expect_eq!(min_info.nasid, 2);
        expect_false!(min_info.decode_assists);
        expect_false!(min_info.vmcb_clean);
        expect_false!(min_info.flush_by_asid);
        expect_false!(min_info.pause_filter);
        expect_false!(min_info.pause_filter_threshold);
        expect_false!(min_info.vnmi);

        // Missing revision.
        expect_err!(
            SvmInfo::from_cpuid(CpuidLeaf { a: 0, b: 64, c: 0, d: REQUIRED_SVM_EDX }),
            Status::NOT_SUPPORTED
        );
        // Insufficient NASID (< 2).
        expect_err!(
            SvmInfo::from_cpuid(CpuidLeaf { a: 1, b: 0, c: 0, d: REQUIRED_SVM_EDX }),
            Status::NOT_SUPPORTED
        );
        expect_err!(
            SvmInfo::from_cpuid(CpuidLeaf { a: 1, b: 1, c: 0, d: REQUIRED_SVM_EDX }),
            Status::NOT_SUPPORTED
        );
        // Missing each required EDX feature bit.
        for missing_bit in [X86_FEATURE_SVM_NP.bit, X86_FEATURE_SVM_NRIPS.bit] {
            let leaf =
                CpuidLeaf { a: 1, b: 64, c: 0, d: REQUIRED_SVM_EDX & !(1u32 << missing_bit) };
            expect_err!(SvmInfo::from_cpuid(leaf), Status::NOT_SUPPORTED);
        }
    }

    /// Verifies ASID allocation, pending_flush tracking, reuse, request_tlb_flush, and rollover.
    #[test]
    fn asid_allocator_reuse_and_rollover() {
        let _irq_guard = InterruptDisableGuard::new();

        for (flush_by_asid, expected_flush) in
            [(true, TlbControl::FLUSH_ASID), (false, TlbControl::FLUSH_ALL)]
        {
            let alloc = SvmPerCpuAsid::new();
            let nasid = 4; // Valid guest ASIDs: 1, 2, 3 (0 reserved for host).
            let mut v1 = SvmVcpuAsid::new();
            let mut v2 = SvmVcpuAsid::new();
            let mut v3 = SvmVcpuAsid::new();
            let mut v4 = SvmVcpuAsid::new();
            expect_eq!(v1.asid(), 0);

            // First three VCPUs receive distinct non-zero ASIDs in generation 1 with flush and
            // `clean_all` set on first run.
            expect_true!(
                alloc.assign(0, nasid, flush_by_asid, &mut v1)
                    == AsidAssignment { tlb_control: expected_flush, clean_all: true }
            );
            expect_true!(
                alloc.assign(0, nasid, flush_by_asid, &mut v2)
                    == AsidAssignment { tlb_control: expected_flush, clean_all: true }
            );
            expect_true!(
                alloc.assign(0, nasid, flush_by_asid, &mut v3)
                    == AsidAssignment { tlb_control: expected_flush, clean_all: true }
            );
            expect_eq!(v1.asid(), 1);
            expect_eq!(v2.asid(), 2);
            expect_eq!(v3.asid(), 3);
            expect_eq!(v1.generation, 1);
            expect_eq!(v2.generation, 1);
            expect_eq!(v3.generation, 1);
            expect_true!(v1.pending_flush);

            // If VMRUN does not complete (`note_tlb_flushed()` not called), the next `assign` on
            // the same CPU and generation still requests a flush, without setting `clean_all`.
            expect_true!(
                alloc.assign(0, nasid, flush_by_asid, &mut v1)
                    == AsidAssignment { tlb_control: expected_flush, clean_all: false }
            );
            expect_eq!(v1.asid(), 1);

            // Once VMRUN completes (`note_tlb_flushed()`), hot-path reuse does not flush.
            v1.note_tlb_flushed();
            v2.note_tlb_flushed();
            expect_false!(v1.pending_flush);
            expect_true!(
                alloc.assign(0, nasid, flush_by_asid, &mut v1)
                    == AsidAssignment { tlb_control: TlbControl::DO_NOTHING, clean_all: false }
            );
            expect_true!(
                alloc.assign(0, nasid, flush_by_asid, &mut v2)
                    == AsidAssignment { tlb_control: TlbControl::DO_NOTHING, clean_all: false }
            );

            // Explicit `request_tlb_flush()` keeps the same ASID, sets `pending_flush`, and
            // persists until `note_tlb_flushed()` is called.
            v2.request_tlb_flush();
            expect_true!(
                alloc.assign(0, nasid, flush_by_asid, &mut v2)
                    == AsidAssignment { tlb_control: expected_flush, clean_all: false }
            );
            expect_eq!(v2.asid(), 2);
            expect_eq!(v2.generation, 1);
            expect_true!(v2.pending_flush);
            expect_true!(
                alloc.assign(0, nasid, flush_by_asid, &mut v2)
                    == AsidAssignment { tlb_control: expected_flush, clean_all: false }
            );
            v2.note_tlb_flushed();
            expect_true!(
                alloc.assign(0, nasid, flush_by_asid, &mut v2)
                    == AsidAssignment { tlb_control: TlbControl::DO_NOTHING, clean_all: false }
            );

            // Fourth VCPU overflows `nasid` -> generation advances to 2, wraps ASID to 1.
            expect_true!(
                alloc.assign(0, nasid, flush_by_asid, &mut v4)
                    == AsidAssignment { tlb_control: expected_flush, clean_all: true }
            );
            expect_eq!(v4.asid(), 1);
            expect_eq!(v4.generation, 2);
            expect_eq!(alloc.generation(), 2);

            // Previously cached VCPU sees generation mismatch on the same CPU -> gets fresh ASID in
            // generation 2 (`clean_all == false` because `cpu` is unchanged).
            expect_true!(
                alloc.assign(0, nasid, flush_by_asid, &mut v1)
                    == AsidAssignment { tlb_control: expected_flush, clean_all: false }
            );
            expect_eq!(v1.asid(), 2);
            expect_eq!(v1.generation, 2);
            v1.note_tlb_flushed();
            expect_true!(
                alloc.assign(0, nasid, flush_by_asid, &mut v1)
                    == AsidAssignment { tlb_control: TlbControl::DO_NOTHING, clean_all: false }
            );
        }
    }

    /// Verifies decoupled ASID allocation with the minimum `nasid == 2` across 64 VCPUs.
    #[test]
    fn asid_allocator_minimum_nasid_two_for_64_vcpus() {
        let _irq_guard = InterruptDisableGuard::new();
        let alloc = SvmPerCpuAsid::new();
        let mut vcpus: [SvmVcpuAsid; 64] = core::array::from_fn(|_| SvmVcpuAsid::new());

        for (i, vcpu) in vcpus.iter_mut().enumerate() {
            expect_true!(
                alloc.assign(0, 2, true, vcpu)
                    == AsidAssignment { tlb_control: TlbControl::FLUSH_ASID, clean_all: true }
            );
            expect_eq!(vcpu.asid(), 1);
            expect_eq!(vcpu.generation, (i as u64) + 1);
            vcpu.note_tlb_flushed();
            // Immediate re-entry on same VCPU reuses ASID 1 with no flush.
            expect_true!(
                alloc.assign(0, 2, true, vcpu)
                    == AsidAssignment { tlb_control: TlbControl::DO_NOTHING, clean_all: false }
            );
        }
    }

    /// Verifies `invalidate_all` and cross-CPU migration force fresh ASID allocation and flushes.
    #[test]
    fn asid_allocator_shootdown_and_migration() {
        let _irq_guard = InterruptDisableGuard::new();
        let cpu0 = SvmPerCpuAsid::new();
        let cpu1 = SvmPerCpuAsid::new();
        let mut vcpu = SvmVcpuAsid::new();

        // First assignment triggers `clean_all == true`; same-CPU reuse keeps `clean_all == false`.
        expect_true!(
            cpu0.assign(0, 16, true, &mut vcpu)
                == AsidAssignment { tlb_control: TlbControl::FLUSH_ASID, clean_all: true }
        );
        let gen_before = vcpu.generation;
        vcpu.note_tlb_flushed();
        expect_true!(
            cpu0.assign(0, 16, true, &mut vcpu)
                == AsidAssignment { tlb_control: TlbControl::DO_NOTHING, clean_all: false }
        );

        // Simulate NPT shootdown invalidating CPU 0 (`clean_all == false` on the same CPU).
        cpu0.invalidate_all();
        let cpu0_gen = cpu0.generation();
        expect_ne!(cpu0_gen, gen_before);
        expect_true!(
            cpu0.assign(0, 16, true, &mut vcpu)
                == AsidAssignment { tlb_control: TlbControl::FLUSH_ASID, clean_all: false }
        );
        expect_eq!(vcpu.asid(), 1);
        expect_eq!(vcpu.generation, cpu0_gen);
        vcpu.note_tlb_flushed();

        // Advance CPU 1's generation to match CPU 0 so migrating to CPU 1 isolates the
        // `vcpu_asid.cpu == cpu_num` check under matching generations (`clean_all == true`).
        cpu1.invalidate_all();
        let cpu1_gen = cpu1.generation();
        expect_eq!(cpu1_gen, vcpu.generation);
        expect_true!(
            cpu1.assign(1, 16, true, &mut vcpu)
                == AsidAssignment { tlb_control: TlbControl::FLUSH_ASID, clean_all: true }
        );
        expect_eq!(vcpu.cpu, 1);
        expect_eq!(vcpu.asid(), 1);
        expect_eq!(vcpu.generation, cpu1_gen);
        vcpu.note_tlb_flushed();
        expect_true!(
            cpu1.assign(1, 16, true, &mut vcpu)
                == AsidAssignment { tlb_control: TlbControl::DO_NOTHING, clean_all: false }
        );
    }

    /// Verifies full 32-bit `nasid` rollover and 64-bit generation wrap skipping 0.
    #[test]
    fn asid_allocator_full_32bit_nasid_and_64bit_gen_wrap() {
        let _irq_guard = InterruptDisableGuard::new();
        let alloc = SvmPerCpuAsid {
            generation: AtomicU64::new(u64::MAX),
            next_asid: AtomicU32::new(u32::MAX - 1),
        };
        let mut v1 = SvmVcpuAsid::new();
        let mut v2 = SvmVcpuAsid::new();

        // Last ASID (`u32::MAX - 1`) stays in generation `u64::MAX` without overflowing `u32`.
        expect_true!(
            alloc.assign(0, u32::MAX, true, &mut v1)
                == AsidAssignment { tlb_control: TlbControl::FLUSH_ASID, clean_all: true }
        );
        expect_eq!(v1.asid(), u32::MAX - 1);
        expect_eq!(v1.generation, u64::MAX);
        v1.note_tlb_flushed();
        expect_true!(
            alloc.assign(0, u32::MAX, true, &mut v1)
                == AsidAssignment { tlb_control: TlbControl::DO_NOTHING, clean_all: false }
        );

        // Next allocation rolls over `u64::MAX` -> `1` (skipping `0`) and resets ASID to `1`.
        expect_true!(
            alloc.assign(0, u32::MAX, true, &mut v2)
                == AsidAssignment { tlb_control: TlbControl::FLUSH_ASID, clean_all: true }
        );
        expect_eq!(v2.asid(), 1);
        expect_eq!(v2.generation, 1);
        expect_eq!(alloc.generation(), 1);

        expect_eq!(SvmPerCpuAsid::next_gen(u64::MAX), 1);
    }

    /// Verifies `broadcast_svm_tlb_shootdown` is a safe no-op when no SVM guests exist.
    #[test]
    fn broadcast_svm_tlb_shootdown_noop_without_guests() {
        let guests_before = NUM_GUESTS.load(Ordering::SeqCst);
        let (cpu_before, gen_before) = {
            let _irq_guard = InterruptDisableGuard::new();
            let cpu = curr_cpu_num();
            (cpu, SVM_PER_CPU_ASIDS[cpu as usize].generation())
        };
        broadcast_svm_tlb_shootdown();
        let (cpu_after, gen_after) = {
            let _irq_guard = InterruptDisableGuard::new();
            let cpu = curr_cpu_num();
            (cpu, SVM_PER_CPU_ASIDS[cpu as usize].generation())
        };
        if cpu_before == cpu_after && guests_before == 0 && NUM_GUESTS.load(Ordering::SeqCst) == 0 {
            expect_eq!(gen_after, gen_before);
        }
    }

    /// Hardware-gated smoke test for SVM lifecycle, shootdowns, and `ExitCode::INVALID`.
    #[test]
    fn svm_lifecycle_and_invalid_vmcb() {
        let info = SvmInfo::read();
        if info == Err(Status::NOT_SUPPORTED) {
            kprintln!("SVM not supported (or missing NP/NRIPS). Skipping test.");
            return true;
        }
        let info = unwrap_ok!(info);

        // SAFETY: Kernel unit tests run after `LK_INIT_LEVEL_KERNEL` initialization has completed,
        // CPU hotplug does not run during this unit test, and `_free_svm` below pairs with this
        // call if it succeeds.
        let alloc_res = unsafe { alloc_svm_state() };
        if alloc_res == Err(Status::NOT_SUPPORTED) {
            kprintln!("SVM disabled in VM_CR. Skipping test.");
            return true;
        }
        assert_ok!(alloc_res);
        // SAFETY: Kernel unit tests run after `LK_INIT_LEVEL_KERNEL` initialization has completed,
        // this matches the successful `alloc_svm_state()` call above, all `AutoVmcb` and
        // `AutoVmcb::enter` uses finish before `_free_svm` drops, and CPU hotplug does not run.
        let _free_svm = zr::defer(|| unsafe { free_svm_state() });

        // Verify `EFER.SVME` and `VM_HSAVE_PA` are active, and exercise the multi-guest refcount
        // path (`NUM_GUESTS`: 1 -> 2 -> 1) confirming `host_vmcb_pa()` stays published and distinct
        // from `VM_HSAVE_PA`.
        let (nested_cpu, host_pa_before, active_efer, active_hsave) = {
            let _irq_guard = InterruptDisableGuard::new();
            let cpu = curr_cpu_num();
            let host_pa = host_vmcb_pa();
            // SAFETY: Kernel unit tests run at CPL 0 and `info` confirmed `X86_FEATURE_SVM`.
            let (efer, hsave) =
                unsafe { (read_msr(X86_MSR_IA32_EFER), read_msr(X86_MSR_AMD_VM_HSAVE_PA)) };
            (cpu, host_pa, efer, hsave)
        };
        expect_ne!(active_efer & X86_EFER_SVME, 0);
        expect_ne!(active_hsave, 0);
        expect_ne!(active_hsave, host_pa_before.0 as u64);

        // SAFETY: Same preconditions as the outer `alloc_svm_state()` call above; paired
        // immediately with `free_svm_state()` below.
        assert_ok!(unsafe { alloc_svm_state() });
        // SAFETY: Matches the nested `alloc_svm_state()` call immediately above; outer `_free_svm`
        // keeps SVM state active.
        unsafe { free_svm_state() };
        {
            let _irq_guard = InterruptDisableGuard::new();
            if curr_cpu_num() == nested_cpu {
                expect_eq!(host_vmcb_pa().0, host_pa_before.0);
            }
        }

        let mut vmcb_page = PagePtr::<Vmcb>::new();
        assert_ok!(vmcb_page.alloc());
        let guest_vmcb_pa = vmcb_page.physical_address();
        let expected_flush =
            if info.flush_by_asid { TlbControl::FLUSH_ASID } else { TlbControl::FLUSH_ALL };

        // Assign an ASID, mark flushed, run an active `broadcast_svm_tlb_shootdown()`, and verify
        // the next `assign_asid()` requires a flush (whether on the same CPU or after migration).
        let mut vcpu_asid = SvmVcpuAsid::new();
        let cpu1 = {
            // SAFETY: `vmcb_page` owns a live, zero-initialized (all 4,096 bytes initialized)
            // wired 4-KiB VMCB page at `guest_vmcb_pa` with no aliases or concurrent accesses;
            // interrupts are enabled, blocking is allowed, no other `AutoVmcb`, spinlocks, or
            // active `ChainLockTransaction` are held; this block neither blocks nor re-enables
            // interrupts/preemption early, and drops on this thread.
            let _vmcb = unsafe { AutoVmcb::new(guest_vmcb_pa) };
            let cpu = curr_cpu_num();
            expect_true!(
                assign_asid(&mut vcpu_asid)
                    == AsidAssignment { tlb_control: expected_flush, clean_all: true }
            );
            vcpu_asid.note_tlb_flushed();
            cpu
        };
        let gen1 = vcpu_asid.generation;

        broadcast_svm_tlb_shootdown();

        // Enter via `AutoVmcb::enter` twice (`fill_ras = true` and `false`) against an invalid
        // guest VMCB (`guest_asid == 0`, `EFER.SVME == 0`, `INTERCEPT_VMRUN == 0`), which AMD SVM
        // consistency checks reject immediately with `ExitCode::INVALID` before guest execution.
        let sentinel_gs = SvmGuestState {
            vmcb_pa: guest_vmcb_pa.0 as u64,
            rcx: 0x0102_0304_0506_0708,
            rdx: 0x1112_1314_1516_1718,
            rbx: 0x2122_2324_2526_2728,
            rbp: 0x3132_3334_3536_3738,
            rsi: 0x4142_4344_4546_4748,
            rdi: 0x5152_5354_5556_5758,
            r8: 0x6162_6364_6566_6768,
            r9: 0x7172_7374_7576_7778,
            r10: 0x8182_8384_8586_8788,
            r11: 0x9192_9394_9596_9798,
            r12: 0xa1a2_a3a4_a5a6_a7a8,
            r13: 0xb1b2_b3b4_b5b6_b7b8,
            r14: 0xc1c2_c3c4_c5c6_c7c8,
            r15: 0xd1d2_d3d4_d5d6_d7d8,
            xcr0: 0,
        };
        for fill_ras in [true, false] {
            let mut state = SvmState { guest_state: sentinel_gs, ..SvmState::default() };
            // Clear `guest_state.vmcb_pa` so `AutoVmcb::enter` must populate it before `VMRUN`.
            state.guest_state.vmcb_pa = 0;

            // SAFETY: Same `AutoVmcb::new` preconditions as above; `AutoVmcb::enter` preserves
            // `ints_disabled()` and preemption disabled, does not block, and statically guarantees
            // no `&Vmcb`/`&mut Vmcb` borrow returned by `vmcb` is live across `VMRUN`.
            let mut vmcb = unsafe { AutoVmcb::new(guest_vmcb_pa) };
            // Clear `exit_code` before each entry so the second iteration also proves hardware
            // wrote `ExitCode::INVALID`.
            vmcb.vmcb_mut().control.exit_code = ExitCode(0);
            let cpu = curr_cpu_num();
            let prev_cpu = vcpu_asid.cpu;
            let assignment = assign_asid(&mut vcpu_asid);
            expect_eq!(assignment.tlb_control.0, expected_flush.0);
            expect_eq!(assignment.clean_all, cpu != prev_cpu);
            if cpu == cpu1 {
                expect_ne!(vcpu_asid.generation, gen1);
            }
            state.host_state.vmcb_pa = host_vmcb_pa().0 as u64;

            // SAFETY: Executing at CPL 0 with `GIF == 1`, `RFLAGS.DF == 0`, and `alloc_svm_state()`
            // active (`EFER.SVME == 1`, `VM_HSAVE_PA`, distinct per-CPU `host_vmcb_pa()` fetched
            // inside this `AutoVmcb`); `&mut state` is unaliased with >= 328 bytes of kernel
            // stack headroom for `x86_ras_fill`; and `vmcb` backs a wired 4-KiB VMCB (zeroed on
            // iteration 1 and retaining canonical `VMLOAD` fields saved by iteration 1's `vmsave`
            // on iteration 2) guaranteed to abort with `ExitCode::INVALID` before guest execution.
            unsafe { vmcb.enter(&mut state, fill_ras) };

            expect_true!(ints_disabled());
            expect_eq!(vmcb.vmcb().control.exit_code.0, ExitCode::INVALID.0);
            // `vmcb_pa` and all 14 `SVM_GS_*` guest GPRs must round-trip untouched on abort.
            expect_true!(state.guest_state == sentinel_gs);
            // Do not call `vcpu_asid.note_tlb_flushed()` on `ExitCode::INVALID`, so the second
            // iteration verifies `pending_flush` stays armed.
        }

        expect_false!(ints_disabled());

        // Explicitly tear down SVM state and verify hardware MSRs are cleared when no other
        // SVM guest remains active.
        drop(_free_svm);
        if NUM_GUESTS.load(Ordering::SeqCst) == 0 {
            let (post_efer, post_hsave) = {
                let _irq_guard = InterruptDisableGuard::new();
                // SAFETY: Kernel unit tests run at CPL 0 and `info` confirmed `X86_FEATURE_SVM`.
                unsafe { (read_msr(X86_MSR_IA32_EFER), read_msr(X86_MSR_AMD_VM_HSAVE_PA)) }
            };
            if NUM_GUESTS.load(Ordering::SeqCst) == 0 {
                expect_eq!(post_efer & X86_EFER_SVME, 0);
                expect_eq!(post_hsave, 0);
            }
        }
    }
}
