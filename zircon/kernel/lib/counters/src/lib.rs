// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Kernel counters for field diagnostics and resource dimensioning.
//!
//! Counters are exposed to userland via the `kcounter` command and follow the naming convention
//! `"subsystem.thing_or_action"` (for example, `"dispatcher.destroy"`, `"exceptions.fpu"`,
//! `"handles.live"`).
//!
//! Update methods use relaxed atomic loads and stores only to avoid formal data races, not to
//! ensure atomicity with respect to concurrent updates; read-modify-write operations can incur
//! significant overhead when preemption/interrupts are not disabled. Because counter accuracy and
//! consistency are not guaranteed, values read via [`Counter::value_curr_cpu`],
//! [`Counter::sum_across_all_cpus`], [`Counter::min_across_all_cpus`], or
//! [`Counter::max_across_all_cpus`] are for diagnostic use only and are NOT reliable for
//! production logic.

use core::cmp::{max, min};
use core::hint::black_box;
use core::mem::{offset_of, size_of_val};
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicI64, Ordering};

use counters_abi::DescriptorVmo;

use crate::kernel::percpu::PerCpu;
use crate::platform_rs::timer::{DurationMono, current_mono_time};

/// The maximum number of CPUs that this counter descriptor supports.
/// This value is read from the `SMP_MAX_CPUS` environment variable at build time.
pub const SMP_MAX_CPUS: usize =
    zr::parse_usize(env!("SMP_MAX_CPUS")).expect("SMP_MAX_CPUS invalid");

pub use counters_abi::{ARENA_VMO_NAME, DESCRIPTOR_VMO_NAME, Descriptor, Type};
pub use zr::to_array;

// `Counter::slot_for_cpu` accesses 8-byte `i64` arena slots through `&AtomicI64`.
zr::static_assert!(size_of::<AtomicI64>() == size_of::<i64>());
zr::static_assert!(align_of::<AtomicI64>() == align_of::<i64>());

// Via magic in `kernel.ld`, all the descriptors wind up in a contiguous
// array bounded by `kcountdesc_begin` and `kcountdesc_end`, sorted by name.
//
// That array sits inside a region that's page-aligned and padded out to
// page size. The region as a whole has the `DescriptorVmo` layout.
//
// Parallel magic in `kernel.ld` allocates `i64[SMP_MAX_CPUS]` worth
// of data space for each counter, page-aligned and padded out to page size.
//
// SAFETY: `zircon/kernel/kernel.ld` defines each symbol via `PROVIDE_HIDDEN(...)` as a section
// boundary marker. Declaring them as `[u8; 0]` imposes no dereferenceability or alignment
// assumptions, and this module only reads their addresses via `&raw const`.
unsafe extern "C" {
    static kcountdesc_begin: [u8; 0];
    static kcountdesc_end: [u8; 0];
    static k_counter_desc_vmo_begin: [u8; 0];
    static k_counter_desc_vmo_end: [u8; 0];
    static kcounters_arena: [u8; 0];
    static kcounters_arena_end: [u8; 0];
    static kcounters_arena_page_end: [u8; 0];
}

/// Diagnostic descriptor table metadata.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CounterDesc;

impl CounterDesc {
    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline(always)]
    const fn new() -> Self {
        Self
    }

    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline(always)]
    fn begin_addr(&self) -> usize {
        (&raw const kcountdesc_begin).addr()
    }

    fn end_addr(&self) -> usize {
        (&raw const kcountdesc_end).addr()
    }

    fn size(&self) -> usize {
        (self.end_addr() - self.begin_addr()) / size_of::<Descriptor>()
    }

    /// Returns the start and the size in bytes of the static, page-aligned counter descriptor
    /// VMO region defined by `kernel.ld`.
    pub fn vmo_data(&self) -> (NonNull<u8>, usize) {
        let begin_addr = black_box((&raw const k_counter_desc_vmo_begin).addr());
        let size = (&raw const k_counter_desc_vmo_end).addr() - begin_addr;
        // `kernel.ld` places `.kcounter.desc` (`k_counter_desc_vmo_begin`) after the ELF headers
        // (`. += SIZEOF_HEADERS`) at a page-aligned, non-zero virtual address in the kernel image.
        let begin = NonNull::new(ptr::with_exposed_provenance_mut(begin_addr))
            .expect("k_counter_desc_vmo_begin must be non-null");
        (begin, size)
    }

    pub fn vmo_stream_size(&self) -> usize {
        self.end_addr() - (&raw const k_counter_desc_vmo_begin).addr()
    }
}

/// Live counter arena metadata.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CounterArena;

impl CounterArena {
    pub const fn new() -> Self {
        Self
    }

    /// Returns a pointer to `idx`'s per-CPU counter slice in `kcounters_arena`.
    pub fn cpu_data(&self, idx: usize) -> *mut i64 {
        assert!(idx < SMP_MAX_CPUS);
        // Pass the linker-symbol address through `black_box` so LLVM InstCombine cannot fold
        // `inttoptr(ptrtoint(@kcounters_arena))` back to the zero-sized extern static.
        let base_addr = black_box((&raw const kcounters_arena).addr());
        let byte_offset = idx * CounterDesc::new().size() * size_of::<i64>();
        ptr::with_exposed_provenance_mut(base_addr.wrapping_add(byte_offset))
    }

    /// Returns the start and the size in bytes of the static, page-aligned counter arena VMO
    /// region defined by `kernel.ld`.
    pub fn vmo_data(&self) -> (NonNull<u8>, usize) {
        let begin_addr = black_box((&raw const kcounters_arena).addr());
        let size = (&raw const kcounters_arena_page_end).addr() - begin_addr;
        // `kernel.ld` places `kcounters_arena` in `.bss` after the ELF headers and earlier
        // segments at a page-aligned, non-zero virtual address in the kernel image.
        let begin = NonNull::new(ptr::with_exposed_provenance_mut(begin_addr))
            .expect("kcounters_arena must be non-null");
        (begin, size)
    }

    pub fn vmo_stream_size(&self) -> usize {
        (&raw const kcounters_arena_end).addr() - (&raw const kcounters_arena).addr()
    }
}

/// A thread-safe diagnostic handle representing a self-declared kernel counter.
///
/// This structure contains a pointer to the counter's static `Descriptor` layout in memory,
/// and provides methods to directly query and manipulate the counter across per-CPU slots.
#[derive(Copy, Clone)]
pub struct Counter {
    // Safety invariant: `descriptor` points to a static `Descriptor` placed in a `kcountdesc.*`
    // section collected by `kernel.ld` into `[kcountdesc_begin, kcountdesc_end)` at a
    // `size_of::<Descriptor>()`-aligned offset, paired with a matching `[i64; SMP_MAX_CPUS]`
    // reservation in `.bss.kcounter.*` so `self.index()` is in-bounds of every CPU's
    // `kcounters_arena` slice. `Counter` never dereferences `descriptor`.
    descriptor: *const Descriptor,
}

// SAFETY: `Counter` stores only the address of an immutable linker-placed descriptor; all slot
// accesses go through per-CPU `AtomicI64` entries in `kcounters_arena`.
unsafe impl Sync for Counter {}
// SAFETY: `Counter` holds no thread-local state and only identifies a static descriptor slot.
unsafe impl Send for Counter {}

impl Counter {
    /// Creates a new [`Counter`] handle from a static descriptor address.
    ///
    /// Prefer [`define_kcounter!`] instead of calling this constructor directly.
    ///
    /// # Safety
    ///
    /// `descriptor` must point to a static [`Descriptor`] placed in a `kcountdesc.*` linker
    /// section collected by `kernel.ld` into `[kcountdesc_begin, kcountdesc_end)` at a
    /// `size_of::<Descriptor>()`-aligned offset, and must be paired with a matching
    /// `[i64; SMP_MAX_CPUS]` reservation in `.bss.kcounter.*` so that the counter's index falls
    /// within every CPU's `kcounters_arena` slice.
    #[doc(hidden)]
    pub const unsafe fn new_with_ptr(descriptor: *const Descriptor) -> Self {
        Self { descriptor }
    }

    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline(always)]
    fn index(self) -> usize {
        let desc_addr = self.descriptor.addr();
        let begin_addr = CounterDesc::new().begin_addr();
        desc_addr.wrapping_sub(begin_addr) / size_of::<Descriptor>()
    }

    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline(always)]
    fn slot_for_cpu(self, p: &PerCpu) -> &AtomicI64 {
        let slot_addr =
            p.counters.addr().wrapping_add(self.index().wrapping_mul(size_of::<AtomicI64>()));
        // SAFETY:
        // - `PerCpu::init` initializes `p.counters` via `CounterArena::cpu_data(cpu_num)` to this
        //   CPU's `CounterDesc::size()`-element slice inside `[kcounters_arena,
        //   kcounters_arena_end)`, which `kernel.ld` page-aligns and backs with zero-initialized
        //   `.bss.kcounter.*` storage sized to `SMP_MAX_CPUS * CounterDesc::size()` `i64` slots.
        // - By `Counter`'s field invariant, `self.descriptor` lies in `[kcountdesc_begin,
        //   kcountdesc_end)` at a `Descriptor`-aligned offset, so `self.index() <
        //   CounterDesc::size()` and `slot_addr` points to a valid, 8-byte-aligned `'static` slot
        //   whose layout matches `AtomicI64` (statically asserted above).
        // - Materializing each slot via `ptr::with_exposed_provenance_mut` avoids sized-static
        //   provenance from `kcounters_arena` and cross-allocation arithmetic across
        //   `.bss.kcounter.*` statics. All kernel accesses use relaxed `AtomicI64` operations, and
        //   userspace maps the arena VMO read-only.
        unsafe { &*ptr::with_exposed_provenance_mut::<AtomicI64>(slot_addr) }
    }

    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline(always)]
    fn slot(self) -> &'static AtomicI64 {
        self.slot_for_cpu(PerCpu::get_current())
    }

    /// Return the sum of the per-cpu slots for this counter across all CPUs.
    #[inline]
    pub fn sum_across_all_cpus(self) -> i64 {
        let mut sum: i64 = 0;
        PerCpu::for_each(|_cpu_num, p| {
            sum = sum.wrapping_add(self.slot_for_cpu(p).load(Ordering::Relaxed));
        });
        sum
    }

    /// Return the max of the per-cpu slots for this counter.
    #[inline]
    pub fn max_across_all_cpus(self) -> i64 {
        let mut max_value = i64::MIN;
        PerCpu::for_each(|_cpu_num, p| {
            max_value = max(max_value, self.slot_for_cpu(p).load(Ordering::Relaxed));
        });
        max_value
    }

    /// Return the min of the per-cpu slots for this counter.
    #[inline]
    pub fn min_across_all_cpus(self) -> i64 {
        let mut min_value = i64::MAX;
        PerCpu::for_each(|_cpu_num, p| {
            min_value = min(min_value, self.slot_for_cpu(p).load(Ordering::Relaxed));
        });
        min_value
    }

    /// Return the value of the calling cpu's slot for this counter.
    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline(always)]
    pub fn value_curr_cpu(self) -> i64 {
        self.slot().load(Ordering::Relaxed)
    }

    /// Set the value of calling cpu's slot to `value`. No memory order is implied.
    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline(always)]
    pub fn set(self, value: u64) {
        self.slot().store(value as i64, Ordering::Relaxed);
    }

    /// Add the given delta value to the calling CPU's counter slot.
    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline(always)]
    pub fn add(self, delta: i64) {
        let slot = self.slot();
        slot.store(slot.load(Ordering::Relaxed).wrapping_add(delta), Ordering::Relaxed);
    }

    /// Update the calling CPU's counter slot to the minimum of its current value and the given
    /// value.
    ///
    /// Note: Since counters are defined in zero-initialized storage, a min counter must be set to
    /// the maximum value using [`Self::set`] at some time during boot.
    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline(always)]
    pub fn min(self, value: i64) {
        let slot = self.slot();
        let current = slot.load(Ordering::Relaxed);
        if value < current {
            slot.store(value, Ordering::Relaxed);
        }
    }

    /// Update the calling CPU's counter slot to the maximum of its current value and the given
    /// value.
    // TODO(https://fxbug.dev/581987928): Remove `#[coverage(off)]` once compiler options can
    // control atomic coverage counter updates.
    #[coverage(off)]
    #[inline(always)]
    pub fn max(self, value: i64) {
        let slot = self.slot();
        let current = slot.load(Ordering::Relaxed);
        if value > current {
            slot.store(value, Ordering::Relaxed);
        }
    }
}

/// Defines a new kernel [`Counter`] visible to the kernel and userspace diagnostic tools.
///
/// Counter names must be unique across the kernel; defining multiple counters with the same name
/// creates multiple unrelated descriptors that share the same name.
///
/// Internally, the macro places `DESC` in `kcountdesc.<name>` and `ARENA` in
/// `.bss.kcounter.<name>`, which `kernel.ld` collects into the contiguous descriptor table and
/// `kcounters_arena`. Note that `ARENA` does not hold the slots used for this specific counter
/// (storing all CPUs' slots for one counter adjacently would cause false sharing); it only
/// reserves `SMP_MAX_CPUS` `i64` slots for [`CounterArena::cpu_data`] to carve up into per-CPU
/// chunks.
///
/// # Example
///
/// ```rust
/// define_kcounter!(MY_COUNTER, "my.custom.counter", Sum);
///
/// fn some_kernel_code() {
///     MY_COUNTER.add(1);
/// }
/// ```
#[macro_export]
macro_rules! define_kcounter {
    ($rust_var:ident, $name:expr, $type:ident) => {
        pub const $rust_var: $crate::counters::Counter = {
            #[unsafe(link_section = concat!(".bss.kcounter.", $name))]
            #[used]
            static mut ARENA: [i64; $crate::counters::SMP_MAX_CPUS] =
                [0; $crate::counters::SMP_MAX_CPUS];

            #[unsafe(link_section = concat!("kcountdesc.", $name))]
            #[used]
            static DESC: $crate::counters::Descriptor = $crate::counters::Descriptor::new(
                $crate::counters::to_array::<56>($name),
                $crate::counters::Type::$type as u64,
            );

            // SAFETY: `DESC` is a static `Descriptor` placed in a `kcountdesc.*` section collected
            // by `kernel.ld` into `[kcountdesc_begin, kcountdesc_end)`, and `ARENA` reserves the
            // matching `SMP_MAX_CPUS` `i64` slots in `.bss.kcounter.*`.
            unsafe { $crate::counters::Counter::new_with_ptr(&raw const DESC) }
        };
    };
}
pub use define_kcounter;

/// `kernel.ld` uses this and fills in the descriptor table size after it and then
/// places the sorted descriptor table after that (and then pads to page size),
/// so as to fully populate the [`DescriptorVmo`] layout.
#[unsafe(link_section = ".kcounter.desc.header")]
#[used]
static VMO_HEADER: [u64; 2] = [DescriptorVmo::MAGIC, SMP_MAX_CPUS as u64];

zr::static_assert!(size_of_val(&VMO_HEADER) == offset_of!(DescriptorVmo, descriptor_table_size));

// This counter tracks how long it takes for Zircon to reach the last init level
// It also can show if the target does not reset the internal clock upon reboot.
define_kcounter!(INIT_TIME, "init.target.time.msec", Sum);

fn counters_init(_level: init::LkInitLevel) {
    INIT_TIME.add(DurationMono::from_nanos(current_mono_time().0).into_millis());
}

init::lk_init_hook!(kcounters, counters_init, init::LkInitLevel(init::LK_INIT_LEVEL_USER.0 - 1));
