// Copyright 2019 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! LLVM SanitizerCoverage (`trace-pc-guard`) runtime support.
//!
//! All atomic accesses to `SANCOV_PC_TABLE`, `SANCOV_PC_COUNTS`, and the guard/counter arrays use
//! relaxed ordering: the tables are initialized once on the boot CPU at `LK_INIT_LEVEL_KERNEL`
//! before secondary CPUs are brought online (followed by a sequentially consistent compiler
//! fence), and the runtime coverage hit counters and one-time PC slot claim flags are independent
//! monotonic values that do not synchronize other memory accesses.

#[cfg(not(sancov))]
use super::InstrumentationDataVmo;

#[cfg(not(sancov))]
pub(super) fn sancov_get_pc_vmo() -> InstrumentationDataVmo {
    InstrumentationDataVmo::default()
}

#[cfg(not(sancov))]
pub(super) fn sancov_get_counts_vmo() -> InstrumentationDataVmo {
    InstrumentationDataVmo::default()
}

#[cfg(sancov)]
pub(super) use imp::{sancov_get_counts_vmo, sancov_get_pc_vmo};

#[cfg(sancov)]
mod imp {
    use core::cell::UnsafeCell;
    use core::hint::cold_path;
    use core::intrinsics::{
        AtomicOrdering, atomic_load, atomic_singlethreadfence, atomic_store, atomic_xadd,
        atomic_xchg,
    };
    use core::mem::size_of;
    use core::ptr;

    use init::{LK_INIT_LEVEL_KERNEL, LkInitLevel, lk_init_hook};
    use lazy_init::LazyInit;

    use crate::top::debug::return_address;
    use crate::vm::pmm;
    use crate::vm::vm::__executable_start;
    use crate::vm::vm_object::VmObject;
    use crate::vm::vm_object_paged::VmObjectPaged;

    use super::super::InstrumentationDataVmo;
    use super::super::kernel_mapped_vmo::KernelMappedVmo;

    // The sancov file format is trivial: magic number and array of PCs.
    // Each word after the first is either 0 or a PC that was hit.

    /// Magic number identifying the 64-bit sancov file format.
    const MAGIC64: u64 = 0xC0BFFFFFFFFFFF64;

    /// Magic number identifying the sancov edge-counts file format (`"SanCov#"` LE).
    const COUNTS_MAGIC: u64 = 0x0023766f436e6153;

    /// The sancov tool matches `<binaryname>` to `<binaryname>.%u.sancov`.
    const PC_VMO_NAME: &[u8] = b"data/vmzircon.1.sancov";

    /// Follows [`PC_VMO_NAME`] for consistency.
    const COUNTS_VMO_NAME: &[u8] = b"data/vmzircon.1.sancov-counts";

    // Go back from the return address to the call site.
    // Note this must exactly match the calculation in the sancov tool.
    #[cfg(target_arch = "aarch64")]
    // Fixed-size instructions, so go back to the previous instruction exactly.
    const RETURN_ADDRESS_BIAS: usize = 4;

    #[cfg(not(target_arch = "aarch64"))]
    // Variable-sized instructions, so just go back one byte into the middle.
    const RETURN_ADDRESS_BIAS: usize = 1;

    /// Wrapper around `UnsafeCell<*mut T>` providing relaxed atomic loads and stores via
    /// `core::intrinsics`.
    ///
    /// Under KASAN (`-Zsanitizer=address`), monomorphized `core::sync::atomic` methods carry
    /// `sanitize_address` and fail to inline into `#[sanitize(address = "off")]` functions,
    /// executing KASAN checks on every coverage edge. Lowering directly through `core::intrinsics`
    /// avoids `core` wrapper functions so atomic updates inline without KASAN checks.
    #[repr(transparent)]
    struct UnsanitizedAtomicPtr<T>(UnsafeCell<*mut T>);

    // SAFETY: All accesses to the inner pointer use atomic intrinsics.
    unsafe impl<T> Sync for UnsanitizedAtomicPtr<T> {}

    impl<T> UnsanitizedAtomicPtr<T> {
        const fn new(ptr: *mut T) -> Self {
            Self(UnsafeCell::new(ptr))
        }

        #[inline]
        #[sanitize(address = "off")]
        fn as_ptr(&self) -> *mut *mut T {
            // Avoid `UnsafeCell::get`, which carries `sanitize_address` under KASAN.
            (&raw const *self).cast::<*mut T>().cast_mut()
        }

        #[inline]
        #[sanitize(address = "off")]
        fn load_relaxed(&self) -> *mut T {
            // SAFETY: `self.as_ptr()` points to the valid, aligned `*mut T` inside `UnsafeCell`,
            // and all concurrent accesses use atomic intrinsics.
            unsafe { atomic_load::<*mut T, { AtomicOrdering::Relaxed }, false>(self.as_ptr()) }
        }

        #[inline]
        #[sanitize(address = "off")]
        fn store_relaxed(&self, val: *mut T) {
            // SAFETY: `self.as_ptr()` points to the valid, aligned `*mut T` inside `UnsafeCell`,
            // and all concurrent accesses use atomic intrinsics.
            unsafe {
                atomic_store::<*mut T, { AtomicOrdering::Relaxed }, false>(self.as_ptr(), val);
            }
        }
    }

    /// Performs a relaxed atomic load from `ptr` without KASAN instrumentation.
    ///
    /// # Safety
    ///
    /// `ptr` must be valid for aligned atomic reads of `u32`, and any concurrent accesses must be
    /// atomic.
    #[inline]
    #[sanitize(address = "off")]
    unsafe fn atomic_load_u32(ptr: *const u32) -> u32 {
        // SAFETY: Caller guarantees `ptr` is valid for aligned atomic reads of `u32`.
        unsafe { atomic_load::<u32, { AtomicOrdering::Relaxed }, false>(ptr) }
    }

    /// Performs a relaxed atomic store to `ptr` without KASAN instrumentation.
    ///
    /// # Safety
    ///
    /// `ptr` must be valid for aligned atomic writes of `u64`, and any concurrent accesses must be
    /// atomic.
    #[inline]
    #[sanitize(address = "off")]
    unsafe fn atomic_store_u64(ptr: *mut u64, val: u64) {
        // SAFETY: Caller guarantees `ptr` is valid for aligned atomic writes of `u64`.
        unsafe { atomic_store::<u64, { AtomicOrdering::Relaxed }, false>(ptr, val) }
    }

    /// Performs a relaxed atomic exchange on `ptr` without KASAN instrumentation.
    ///
    /// # Safety
    ///
    /// `ptr` must be valid for aligned atomic read-modify-writes of `u32`, and any concurrent
    /// accesses must be atomic.
    #[inline]
    #[sanitize(address = "off")]
    unsafe fn atomic_swap_u32(ptr: *mut u32, val: u32) -> u32 {
        // SAFETY: Caller guarantees `ptr` is valid for aligned atomic RMW of `u32`.
        unsafe { atomic_xchg::<u32, { AtomicOrdering::Relaxed }>(ptr, val) }
    }

    /// Performs a relaxed atomic fetch-add on `ptr` without KASAN instrumentation.
    ///
    /// # Safety
    ///
    /// `ptr` must be valid for aligned atomic read-modify-writes of `u32`, and any concurrent
    /// accesses must be atomic.
    #[inline]
    #[sanitize(address = "off")]
    unsafe fn atomic_fetch_add_u32(ptr: *mut u32, val: u32) -> u32 {
        // SAFETY: Caller guarantees `ptr` is valid for aligned atomic RMW of `u32`.
        unsafe { atomic_xadd::<u32, u32, { AtomicOrdering::Relaxed }>(ptr, val) }
    }

    /// Performs a relaxed atomic fetch-add on `ptr` without KASAN instrumentation.
    ///
    /// # Safety
    ///
    /// `ptr` must be valid for aligned atomic read-modify-writes of `u64`, and any concurrent
    /// accesses must be atomic.
    #[inline]
    #[sanitize(address = "off")]
    unsafe fn atomic_fetch_add_u64(ptr: *mut u64, val: u64) -> u64 {
        // SAFETY: Caller guarantees `ptr` is valid for aligned atomic RMW of `u64`.
        unsafe { atomic_xadd::<u64, u64, { AtomicOrdering::Relaxed }>(ptr, val) }
    }

    /// Returns the start address of the compiler-populated `__sancov_guards` section via the
    /// linker-defined `__start___sancov_guards` boundary symbol.
    ///
    /// # Safety-usable invariant
    ///
    /// Returns the boot-invariant, 4-byte-aligned start address of the kernel's compiler-populated
    /// `__sancov_guards` section, with `sancov_guards_start() <= sancov_guards_stop()` and
    /// `(sancov_guards_stop() - sancov_guards_start()) % size_of::<u32>() == 0`. Every
    /// `size_of::<u32>()`-aligned slot in `[sancov_guards_start(), sancov_guards_stop())` is a
    /// valid, writable, `'static` `u32` guard emitted by the compiler with exposed provenance.
    #[inline]
    #[sanitize(address = "off")]
    fn sancov_guards_start() -> usize {
        let start_addr: usize;
        // SAFETY: Computes the linker-defined hidden section boundary address
        // `__start___sancov_guards`, writing only its output register without accessing memory,
        // stack, or flags. Because the kernel's virtual load address is fixed before any Rust
        // code runs, the returned address is boot-invariant (`pure`).
        unsafe {
            #[cfg(target_arch = "aarch64")]
            core::arch::asm!(
                "adrp {start}, __start___sancov_guards",
                "add {start}, {start}, :lo12:__start___sancov_guards",
                start = out(reg) start_addr,
                options(pure, nomem, nostack, preserves_flags),
            );
            #[cfg(target_arch = "riscv64")]
            core::arch::asm!(
                "lla {start}, __start___sancov_guards",
                start = out(reg) start_addr,
                options(pure, nomem, nostack, preserves_flags),
            );
            #[cfg(target_arch = "x86_64")]
            core::arch::asm!(
                "lea __start___sancov_guards(%rip), {start}",
                start = out(reg) start_addr,
                options(att_syntax, pure, nomem, nostack, preserves_flags),
            );
        }
        start_addr
    }

    /// Returns the end address of the compiler-populated `__sancov_guards` section via the
    /// linker-defined `__stop___sancov_guards` boundary symbol.
    ///
    /// # Safety-usable invariant
    ///
    /// Returns the boot-invariant, 4-byte-aligned exclusive end address of the kernel's
    /// compiler-populated `__sancov_guards` section, with
    /// `sancov_guards_start() <= sancov_guards_stop()` and
    /// `(sancov_guards_stop() - sancov_guards_start()) % size_of::<u32>() == 0`.
    #[inline]
    #[sanitize(address = "off")]
    fn sancov_guards_stop() -> usize {
        let stop_addr: usize;
        // SAFETY: Computes the linker-defined hidden section boundary address
        // `__stop___sancov_guards`, writing only its output register without accessing memory,
        // stack, or flags. Because the kernel's virtual load address is fixed before any Rust
        // code runs, the returned address is boot-invariant (`pure`).
        unsafe {
            #[cfg(target_arch = "aarch64")]
            core::arch::asm!(
                "adrp {stop}, __stop___sancov_guards",
                "add {stop}, {stop}, :lo12:__stop___sancov_guards",
                stop = out(reg) stop_addr,
                options(pure, nomem, nostack, preserves_flags),
            );
            #[cfg(target_arch = "riscv64")]
            core::arch::asm!(
                "lla {stop}, __stop___sancov_guards",
                stop = out(reg) stop_addr,
                options(pure, nomem, nostack, preserves_flags),
            );
            #[cfg(target_arch = "x86_64")]
            core::arch::asm!(
                "lea __stop___sancov_guards(%rip), {stop}",
                stop = out(reg) stop_addr,
                options(att_syntax, pure, nomem, nostack, preserves_flags),
            );
        }
        stop_addr
    }

    /// Returns the number of `u32` guard slots in the compiler-populated `__sancov_guards`
    /// section.
    ///
    /// # Safety-usable invariant
    ///
    /// Returns the boot-invariant count of `u32` guard slots in
    /// `[sancov_guards_start(), sancov_guards_stop())`. For every `i < guards_count()`,
    /// `sancov_guards_start() + i * size_of::<u32>()` is the aligned address of a valid,
    /// writable, `'static` `u32` guard slot emitted by the compiler with exposed provenance.
    #[inline]
    #[sanitize(address = "off")]
    fn guards_count() -> usize {
        (sancov_guards_stop() - sancov_guards_start()) / size_of::<u32>()
    }

    /// Returns the byte size of the sancov PC or counter table for `guards_count` guards.
    #[inline]
    #[sanitize(address = "off")]
    const fn data_size(guards_count: usize) -> usize {
        (guards_count + 1) * size_of::<u64>()
    }

    // Instrumented code runs from the earliest point, before initialization.  The
    // memory for storing the PCs and counts hasn't been set up.  However, code is
    // running only on the boot CPU.  So in the pre-initialization period, we
    // accumulate 32-bit counts in the __sancov_guard slots.  Then after the full
    // buffers are set up, we copy those counts into the 64-bit counter slots and
    // re-zero all the guard slots.  Thereafter, each guard slot serves as an
    // atomic flag indicating whether its corresponding PC has been stored yet.
    // This way, no early PC hits are lost in the counts.  However, for PCs whose
    // only hits were before buffer setup, the nonzero counts will be paired with
    // zero PC slots because the PC values are only saved in the real buffers.

    static SANCOV_PC_TABLE: UnsanitizedAtomicPtr<u64> = UnsanitizedAtomicPtr::new(ptr::null_mut());
    static SANCOV_PC_COUNTS: UnsanitizedAtomicPtr<u64> = UnsanitizedAtomicPtr::new(ptr::null_mut());

    static SANCOV_PC_VMO: LazyInit<KernelMappedVmo> = LazyInit::uninit();
    static SANCOV_COUNTS_VMO: LazyInit<KernelMappedVmo> = LazyInit::uninit();

    const _: () = {
        /// Allocates the sancov PC and counter VMOs, maps them into the kernel address space, and
        /// migrates pre-initialization counts from `__sancov_guards`.
        #[sanitize(address = "off")]
        fn init_sancov(_level: LkInitLevel) {
            let guards_start = sancov_guards_start();
            let count = guards_count();
            let size = data_size(count);
            let aligned_size = VmObject::round_size(size as u64).expect("VmObject::round_size");

            let vmo = VmObjectPaged::create(pmm::ALLOC_FLAG_ANY, 0, aligned_size)
                .expect("VmObjectPaged::create");
            let pc_vmo = KernelMappedVmo::create(VmObjectPaged::into_vm_object(vmo), 0, size)
                .expect("KernelMappedVmo::create");

            let vmo = VmObjectPaged::create(pmm::ALLOC_FLAG_ANY, 0, aligned_size)
                .expect("VmObjectPaged::create");
            let counts_vmo = KernelMappedVmo::create(VmObjectPaged::into_vm_object(vmo), 0, size)
                .expect("KernelMappedVmo::create");

            // SAFETY: `init_sancov` runs once at `LK_INIT_LEVEL_KERNEL` on the boot CPU before
            // secondary CPUs start and before `sancov_get_*_vmo` can be called.
            unsafe {
                SANCOV_PC_VMO.init(pc_vmo);
                SANCOV_COUNTS_VMO.init(counts_vmo);
            }

            // SAFETY: `SANCOV_PC_VMO` and `SANCOV_COUNTS_VMO` were just initialized with
            // permanent, page-aligned kernel mappings of at least `data_size(count)` bytes
            // (`count + 1` `u64` elements). By `sancov_guards_start()` and `guards_count()`'s
            // `# Safety-usable invariant`, each `guards_start + i * size_of::<u32>()` for
            // `i < count` is an aligned, writable `'static` `u32` guard slot with exposed
            // provenance, materialized individually rather than offsetting across separate
            // object-file guard arrays.
            unsafe {
                let pc_table =
                    ptr::with_exposed_provenance_mut::<u64>(SANCOV_PC_VMO.get().base_locking().0);
                let pc_counts = ptr::with_exposed_provenance_mut::<u64>(
                    SANCOV_COUNTS_VMO.get().base_locking().0,
                );
                SANCOV_PC_TABLE.store_relaxed(pc_table);

                atomic_store_u64(pc_table, MAGIC64);
                atomic_store_u64(pc_counts, COUNTS_MAGIC);

                // Move the counts accumulated in the guard slots into their proper places,
                // and reset the guards. Use a `while` loop and `wrapping_add` so no
                // KASAN-instrumented `core` helpers (`Range::next`, `ptr::add` precondition
                // checks) are called inside the migration loop.
                let mut i = 0;
                while i < count {
                    let guard_addr = guards_start.wrapping_add(i.wrapping_mul(size_of::<u32>()));
                    let guard_ptr = ptr::with_exposed_provenance_mut::<u32>(guard_addr);
                    atomic_store_u64(
                        pc_counts.wrapping_add(i.wrapping_add(1)),
                        atomic_swap_u32(guard_ptr, 0) as u64,
                    );
                    i = i.wrapping_add(1);
                }

                SANCOV_PC_COUNTS.store_relaxed(pc_counts);

                // Just in case of LTO or whatnot, ensure that everything is in place before
                // returning to run any instrumented code.
                atomic_singlethreadfence::<{ AtomicOrdering::SeqCst }>();
            }
        }

        // This needs to happen after the full VM system is available, but while the
        // kernel is still running only in the initial thread on the boot CPU.
        lk_init_hook!(InitSancov, init_sancov, LK_INIT_LEVEL_KERNEL);
    };

    /// This is run along with static constructors, pretty early in startup.
    /// It's always run on the boot CPU before secondary CPUs are started up.
    #[unsafe(no_mangle)]
    #[sanitize(address = "off")]
    extern "C" fn __sanitizer_cov_trace_pc_guard_init(start: *const u32, end: *const u32) {
        // It's always called with the bounds of the section, which for the
        // kernel are known statically anyway.
        assert_eq!(start.addr(), sancov_guards_start());
        assert_eq!(end.addr(), sancov_guards_stop());
    }

    /// This is called every time through a covered event.
    /// This might be run before [`__sanitizer_cov_trace_pc_guard_init`] has run.
    ///
    /// # Safety
    ///
    /// - `guard_ptr` must point to a valid, aligned `u32` slot within the compiler-populated
    ///   `__sancov_guards` section (`[sancov_guards_start(), sancov_guards_stop())`).
    /// - Pre-initialization (`SANCOV_PC_COUNTS` is null), this must only be called on the boot CPU
    ///   without concurrent racing accesses to `guard_ptr`.
    #[unsafe(no_mangle)]
    #[sanitize(address = "off")]
    unsafe extern "C" fn __sanitizer_cov_trace_pc_guard(guard_ptr: *mut u32) {
        let pc_counts = SANCOV_PC_COUNTS.load_relaxed();
        if pc_counts.addr() == 0 {
            cold_path();
            // Pre-initialization, just count the hit in the guard slot.  See above.
            // SAFETY: Caller guarantees `guard_ptr` points to a valid, aligned `u32` slot in
            // `__sancov_guards`.
            unsafe {
                atomic_fetch_add_u32(guard_ptr, 1);
            }
            return;
        }

        // Compute the table index based just on the address of the guard.
        // The SANCOV_PC_TABLE and SANCOV_PC_COUNTS arrays parallel the guards,
        // but the first slot in each of those is reserved for the magic number.
        let idx = (guard_ptr.addr().wrapping_sub(sancov_guards_start()) / size_of::<u32>())
            .wrapping_add(1);

        // Every time through, increment the counter.
        // SAFETY: `SANCOV_PC_COUNTS` is published only after `SANCOV_COUNTS_VMO` maps at least
        // `guards_count() + 1` `u64` elements. By `sancov_guards_start()` and `guards_count()`'s
        // `# Safety-usable invariant` and the caller's contract on `guard_ptr`,
        // `1 <= idx <= guards_count()`.
        unsafe {
            atomic_fetch_add_u64(pc_counts.wrapping_add(idx), 1);
        }

        // Use the guard as a simple flag to indicate whether the PC has been stored.
        // SAFETY: Caller guarantees `guard_ptr` points to a valid, aligned `u32` slot in
        // `__sancov_guards`.
        if unsafe { atomic_load_u32(guard_ptr) } == 0 {
            cold_path();
            // SAFETY: Caller guarantees `guard_ptr` points to a valid, aligned `u32` slot in
            // `__sancov_guards`.
            if unsafe { atomic_swap_u32(guard_ptr, 1) } == 0 {
                // This is really the first time through this PC on any CPU.
                // This is now the only path that will ever use this slot in
                // the table, so storing there doesn't need to be atomic.
                let pc_table = SANCOV_PC_TABLE.load_relaxed();
                // SAFETY: `return_address(0)` reads the current frame's return address.
                let caller_pc = unsafe { return_address(0) }.addr();
                let executable_start = (&raw const __executable_start).addr();
                // SAFETY: `SANCOV_PC_TABLE` was published before `SANCOV_PC_COUNTS` with at least
                // `guards_count() + 1` `u64` elements and `1 <= idx <= guards_count()`. Winning
                // the `0 -> 1` swap on `guard_ptr` guarantees exclusive write access to this slot.
                unsafe {
                    atomic_store_u64(
                        pc_table.wrapping_add(idx),
                        caller_pc
                            // Take the raw return address and adjust it to point into the call
                            // instruction.
                            .wrapping_sub(RETURN_ADDRESS_BIAS)
                            // Adjust it from runtime to link-time addresses so no
                            // further adjustment is needed to decode the data.
                            .wrapping_sub(executable_start) as u64,
                    );
                }
            }
        }
    }

    /// Publishes the SanitizerCoverage PC table VMO.
    ///
    /// # Panics
    ///
    /// Panics if called before `InitSancov` (`LK_INIT_LEVEL_KERNEL`) has completed.
    pub fn sancov_get_pc_vmo() -> InstrumentationDataVmo {
        InstrumentationDataVmo {
            announce: "SanitizerCoverage",
            sink_name: "sancov",
            units: "PCs",
            scale: size_of::<u64>(),
            handle: SANCOV_PC_VMO.get().publish(PC_VMO_NAME, data_size(guards_count())),
        }
    }

    /// Publishes the SanitizerCoverage counter table VMO.
    ///
    /// # Panics
    ///
    /// Panics if called before `InitSancov` (`LK_INIT_LEVEL_KERNEL`) has completed.
    pub fn sancov_get_counts_vmo() -> InstrumentationDataVmo {
        InstrumentationDataVmo {
            announce: "SanitizerCoverage Counts",
            sink_name: "sancov-counts",
            units: "counters",
            scale: size_of::<u64>(),
            handle: SANCOV_COUNTS_VMO.get().publish(COUNTS_VMO_NAME, data_size(guards_count())),
        }
    }
}
