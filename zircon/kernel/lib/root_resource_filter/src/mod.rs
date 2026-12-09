// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

// Root resource filter implementation in Rust.
//
// Tracks denied resource regions (such as RAM and exclusive peripherals) to ensure
// that userspace access cannot be granted even with the root resource.

use crate::counters::define_kcounter;
use core::mem::MaybeUninit;
use core::ptr;
use debug::dprintf::{SPEW, dprintf_enabled};
use debug::{dprintf, ltracef};
use handoff::PhysHandoff;
use memalloc::{NormalizedRangeIterator, NormalizedRangeUncheckedIterator};
use pin_init::{InPlaceWrite as _, PinInit, pin_data, pin_init};
use region_alloc::{AllowOverlap, RegionSpan, TestRegionSet};
use zx_types::{ZX_RSRC_KIND_MMIO, zx_rsrc_kind_t};

#[cfg(target_arch = "x86_64")]
use zx_types::ZX_RSRC_KIND_IOPORT;

type RegionAllocator = region_alloc::RegionAllocator<crate::ksync_kernel::TrackedMutex>;

const LOCAL_TRACE: u32 = 0;

define_kcounter!(RESOURCE_RANGES_DENIED, "resource.denied_ranges", Sum);

/// The exclusive upper bound of the physical addresses a page table entry can encode.
const MMIO_ADDRESS_LIMIT: u64 = 1 << page::MAX_PHYSICAL_ADDRESS_SIZE;

/// Returns whether `[base, base + size)` lies within the physical address space that a page
/// table entry can encode.
///
/// Address bits at or above `page::MAX_PHYSICAL_ADDRESS_SIZE` are not part of the output
/// address of a page table entry: when mapped, they would either be ignored by the hardware or
/// be interpreted as entry attributes. Such an address aliases a lower one while numerically
/// evading the deny list.
fn is_mmio_range_addressable(base: usize, size: usize) -> bool {
    (base as u64).checked_add(size as u64).is_some_and(|end| end <= MMIO_ADDRESS_LIMIT)
}

/// The `RootResourceFilter` tracks the regions of the various resource address
/// spaces we may never grant access to, even if the user has access to the root
/// resource. Currently this only affects the MMIO space (and I/O port space on x86_64).
/// Any attempt to register a deny range for some other resource will succeed, but no
/// enforcement will happen. The current set of denied MMIO ranges should consist of:
///
/// 1) All physical RAM. RAM is under the control of the PMM. If a user wants
///    access to RAM, they need to obtain it via VMO allocations, not by
///    requesting a specific region of the physical bus using
///    `zx_vmo_create_physical`.
/// 2) Any other regions the platform code considers to be off limits. This
///    usually means things like the interrupt controller registers, the IOMMU
///    registers, and so on.
///
/// In addition, any MMIO range that is not within the physical address space
/// encodable in a page table entry is always denied, as it could otherwise
/// alias one of the ranges above.
///
/// Note that we don't bother assigning a `RegionPool` to our region allocator,
/// instead we permit it to allocate directly from the heap. The set of
/// regions that we need to deny is 100% known to us, but it is never going to
/// be a large number of regions, and once established it will never change.
/// There is no good reason to partition the bookkeeping allocations into their
/// own separate slab allocated pool.
#[pin_data]
pub struct RootResourceFilter {
    #[pin]
    mmio_deny: RegionAllocator,
    #[cfg(target_arch = "x86_64")]
    #[pin]
    ioport_deny: RegionAllocator,
}

static mut GLOBAL_FILTER: MaybeUninit<RootResourceFilter> = MaybeUninit::uninit();

/// Initializes `GLOBAL_FILTER` during early boot before any other subsystem runs.
fn init_root_resource_filter(_level: init::LkInitLevel) {
    // SAFETY: Called once during single-threaded early boot before any other CPUs, threads, or
    // subsystems exist.
    unsafe {
        let filter = &mut *ptr::addr_of_mut!(GLOBAL_FILTER);
        let _ = filter.write_pin_init(RootResourceFilter::init());
    }
}

init::lk_init_hook!(
    init_root_resource_filter,
    init_root_resource_filter,
    init::LK_INIT_LEVEL_EARLIEST
);

impl RootResourceFilter {
    /// Initializes a new `RootResourceFilter` via `PinInit`.
    pub fn init() -> impl PinInit<Self> {
        pin_init!(Self {
            mmio_deny <- RegionAllocator::init(),
            #[cfg(target_arch = "x86_64")]
            ioport_deny <- RegionAllocator::init(),
        })
    }

    /// Returns the global singleton instance of the `RootResourceFilter`.
    pub fn global() -> &'static RootResourceFilter {
        // SAFETY: `GLOBAL_FILTER` is initialized during early boot via `lk_init_hook` at
        // `LK_INIT_LEVEL_EARLIEST`, before any architecture, platform, or driver code runs.
        unsafe { &*ptr::addr_of!(GLOBAL_FILTER).cast::<RootResourceFilter>() }
    }

    /// Adds the range `[base, base + size)` to the range of regions for `kind` to
    /// deny access to. In the event that this range intersects any other
    /// pre-existing ranges, the ranges will be merged as appropriate.
    pub fn add_deny_region(&self, base: usize, size: usize, kind: zx_rsrc_kind_t) {
        // Currently, we only support enforcement of denied MMIO/IOPort ranges depending on the
        // architecture.
        //
        // Any unsupported range `kind` is silently accepted.
        let res = match kind {
            ZX_RSRC_KIND_MMIO => {
                let aligned_base = page::round_down(base);
                let aligned_size = page::round_up((base - aligned_base) + size);
                self.mmio_deny.add_region(
                    RegionSpan { base: aligned_base as u64, size: aligned_size as u64 },
                    AllowOverlap::Yes,
                )
            }
            #[cfg(target_arch = "x86_64")]
            ZX_RSRC_KIND_IOPORT => self
                .ioport_deny
                .add_region(RegionSpan { base: base as u64, size: size as u64 }, AllowOverlap::Yes),
            _ => Ok(()),
        };
        // All deny regions should end up getting added early during kernel
        // startup. Failure to add a region implies heap allocation failure. Not
        // only should it never happen, _not_ enforcing our deny list is not an
        // option. Panic if this happens.
        assert_eq!(res, Ok(()));
    }

    /// Test to see if the specified region is permitted or not.
    pub fn is_region_allowed(&self, base: usize, size: usize, kind: zx_rsrc_kind_t) -> bool {
        let allocator = match kind {
            ZX_RSRC_KIND_MMIO => {
                if !is_mmio_range_addressable(base, size) {
                    return false;
                }
                &self.mmio_deny
            }
            #[cfg(target_arch = "x86_64")]
            ZX_RSRC_KIND_IOPORT => &self.ioport_deny,
            _ => return true,
        };
        !allocator
            .test_region_intersects(
                RegionSpan { base: base as u64, size: size as u64 },
                TestRegionSet::Available,
            )
            .unwrap_or(true)
    }

    /// Populates `mmio_deny` with normalized RAM ranges from `memory` and explicit non-RAM deny
    /// ranges from `mmio_deny`.
    fn populate_finalized_ranges(
        &self,
        memory: impl NormalizedRangeIterator,
        mmio_deny: &[RegionSpan],
    ) {
        let add_region = |span: RegionSpan| {
            let status = self.mmio_deny.add_region(span, AllowOverlap::No);
            // If we cannot add the range to our set of regions to deny, it can only be
            // because we failed a heap allocation which should be impossible at this
            // point. If it does happen, panic. We cannot run if we cannot enforce the
            // deny list.
            assert_eq!(status, Ok(()));
        };

        // Add all (normalized) RAM ranges to the set of regions to deny.
        let filter_for_ram = |ty: memalloc::Type| -> Option<memalloc::Type> {
            // Treat reserved test RAM as MMIO.
            if ty == memalloc::Type::TestRamReserve || !ty.is_ram() {
                return None;
            }
            Some(memalloc::Type::FreeRam)
        };
        for range in memory.filter_map_ranges(filter_for_ram) {
            add_region(RegionSpan { base: range.addr(), size: range.size() });
        }

        // Also handle any special non-RAM ranges mapped by physboot.
        for &region in mmio_deny {
            add_region(region);
        }
    }

    /// Called just before going to user-mode. This will add to the filter all
    /// of the areas known to the PMM at the time, and finally subtract out any
    /// regions present in the ZBI memory config which are flagged as "reserved".
    ///
    /// # Safety
    ///
    /// The caller must ensure that `post_handoff_bootstrap` has initialized `gPhysHandoff` from
    /// `physboot`, `end_handoff` has not yet begun, and the temporary hand-off memory referenced by
    /// `gPhysHandoff` remains mapped and unmodified for the duration of this call.
    pub unsafe fn finalize(&self) {
        // SAFETY: The caller guarantees `post_handoff_bootstrap` has initialized `gPhysHandoff`
        // and `end_handoff` has not yet begun, and `handoff` is not held past this call.
        let handoff = unsafe { PhysHandoff::get() };
        // SAFETY: The caller guarantees `handoff` was initialized by `physboot` and that its
        // backing temporary hand-off memory remains mapped and unmodified for this call.
        let memory = unsafe { handoff.memory() };
        // SAFETY: `PhysHandoff::memory`'s postcondition guarantees that the returned slice is
        // normalized (lexicographically sorted on endpoint, mutually disjoint, and maximally
        // contiguous).
        let memory = unsafe { NormalizedRangeUncheckedIterator::new(memory.iter().copied()) };
        // SAFETY: The caller guarantees `handoff` was initialized by `physboot` and that its
        // backing temporary hand-off memory remains mapped and unmodified for this call.
        let mmio_deny = unsafe { handoff.mmio_deny() };
        self.populate_finalized_ranges(memory, mmio_deny);

        // Dump the deny list at spew level for debugging purposes.
        if dprintf_enabled(SPEW) {
            dprintf!(SPEW, "Final MMIO Deny list is:\n");
            self.mmio_deny.walk_available_regions(|region| {
                dprintf!(
                    SPEW,
                    "Region [{:#x}, {:#x})\n",
                    region.base(),
                    region.base() + region.size()
                );
                true
            });
            #[cfg(target_arch = "x86_64")]
            {
                self.ioport_deny.walk_available_regions(|region| {
                    dprintf!(
                        SPEW,
                        "IoPort [{:#x}, {:#x})\n",
                        region.base(),
                        region.base() + region.size()
                    );
                    true
                });
            }
        }
    }
}

/// Called by platform specific code to add a range to a specific resource type's
/// deny list. Must be called after global .ctors, heap initialization, and
/// after blocking is permitted. Once added to the deny list, resource ranges
/// which intersect any of the denied ranges may not be created, even with the
/// root resource. This is primarily used to ensure that even user-mode code may
/// not gain direct access to RAM, or to other kernel exclusive resources such as
/// the interrupt controller or IOMMU.
///
/// In the case of MMIO, automatic page rounding will be applied, as we cannot
/// restrict access to only part of a page of MMIO.
pub fn root_resource_filter_add_deny_region(base: usize, size: usize, kind: zx_rsrc_kind_t) {
    // We only enforce deny regions for MMIO right now. In the future, if someone
    // wants to limit other regions as well (perhaps the I/O port space for x64),
    // they need to come back here and add another RegionAllocator instance to
    // enforce the rules for the new zone.
    RootResourceFilter::global().add_deny_region(base, size, kind);
}

/// Called by object/resource code to check whether or not a resource of the
/// specified range and kind may be created. This restriction applies even to
/// users with access to the root resource.
pub fn root_resource_filter_can_access_region(
    base: usize,
    size: usize,
    kind: zx_rsrc_kind_t,
) -> bool {
    // Keep track of the number of regions that we end up denying. Typically, in
    // a properly operating system (aside from explicit tests) this should be 0.
    // Anything else probably indicates either malice or a bug somewhere.
    if !RootResourceFilter::global().is_region_allowed(base, size, kind) {
        ltracef!(
            "WARNING - Denying range request [{:016x}, {:016x}) kind ({})\n",
            base,
            base + size,
            kind
        );
        RESOURCE_RANGES_DENIED.add(1);
        return false;
    }

    true
}

fn finalize_root_resource_filter(_level: init::LkInitLevel) {
    // SAFETY: `finalize_root_resource_filter` is registered at `LK_INIT_LEVEL_USER - 1`, which
    // runs on the boot CPU in `bootstrap2` after `post_handoff_bootstrap` has initialized
    // `gPhysHandoff` from `physboot` and before `end_handoff` begins, while temporary hand-off
    // memory remains mapped and unmodified.
    unsafe { RootResourceFilter::global().finalize() };
}

init::lk_init_hook!(
    finalize_root_resource_filter,
    finalize_root_resource_filter,
    init::LkInitLevel(init::LK_INIT_LEVEL_USER.0 - 1)
);

/// Kernel unit tests for `RootResourceFilter`.
#[cfg(ktest)]
#[unittest::suite(name = "root_resource_filter_rust")]
mod tests {
    use super::RootResourceFilter;
    use memalloc::testing::NormalizedRangeCheckingIterator;
    use memalloc::{Range, Type};
    use pin_init::stack_pin_init;
    use region_alloc::RegionSpan;
    use unittest::{expect_eq, expect_false, expect_true};
    use zr::static_assert;
    use zx_types::{
        ZX_RSRC_KIND_COUNT, ZX_RSRC_KIND_IOPORT, ZX_RSRC_KIND_IRQ, ZX_RSRC_KIND_MMIO,
        ZX_RSRC_KIND_SMC, ZX_RSRC_KIND_SYSTEM, zx_rsrc_kind_t,
    };

    /// Test root_resource_filter default behaviour.
    #[test]
    fn test_default_behaviour() {
        stack_pin_init!(let filter = RootResourceFilter::init());

        // Start with asking for access to all of the various resource range kinds.
        // None of these requests should be denied, not even the ones which have no
        // meaningful concept of "range" associated with this. Unless explicitly
        // disallowed, all requests should default to OK.
        const RESOURCE_KINDS: [zx_rsrc_kind_t; 5] = [
            ZX_RSRC_KIND_MMIO,
            ZX_RSRC_KIND_IRQ,
            ZX_RSRC_KIND_IOPORT,
            ZX_RSRC_KIND_SMC,
            ZX_RSRC_KIND_SYSTEM,
        ];

        // Make sure that if someone adds new resource type, that someone comes back
        // here and adds it to this test.
        static_assert!(RESOURCE_KINDS.len() == (ZX_RSRC_KIND_COUNT - 1) as usize);

        for kind in RESOURCE_KINDS {
            expect_true!(filter.is_region_allowed(0, 1, kind));
        }
    }

    /// Test root_resource_filter (non-MMIO).
    #[test]
    fn test_non_mmio() {
        stack_pin_init!(let filter = RootResourceFilter::init());

        // Now manually add some ranges to the set of ranges to be denied. Test both
        // before and after to make sure that the ranges are allowed before they have
        // been added to the filter, and are properly denied afterwards.
        const RANGE_SIZE: usize = 128;
        struct TestVector {
            base: usize,
            size: usize,
            kind: zx_rsrc_kind_t,
        }
        let test_vectors = [
            TestVector { base: 0x0040, size: RANGE_SIZE, kind: ZX_RSRC_KIND_IOPORT },
            TestVector { base: 0x01c0, size: RANGE_SIZE, kind: ZX_RSRC_KIND_IOPORT },
            TestVector { base: 0x70ef, size: RANGE_SIZE, kind: ZX_RSRC_KIND_IOPORT },
            TestVector { base: 0x80ef, size: RANGE_SIZE, kind: ZX_RSRC_KIND_SMC },
            TestVector { base: 0x90ef, size: RANGE_SIZE, kind: ZX_RSRC_KIND_SMC },
        ];

        for pass in 0..2 {
            const TEST_SIZE: usize = 16;
            // Test range size must be at least twice as small as the test vector deny-range size.
            static_assert!((TEST_SIZE * 2) < RANGE_SIZE);

            for v in &test_vectors {
                // Entirely before and entirely after ranges should always pass.
                expect_true!(filter.is_region_allowed(v.base - TEST_SIZE, TEST_SIZE / 2, v.kind));
                expect_true!(filter.is_region_allowed(v.base + RANGE_SIZE, TEST_SIZE / 2, v.kind));

                // Now check ranges which overlap the start, overlap the end, and are
                // entirely contained within the deny ranges. These should succeed on the
                // first pass, but fail on the second (after we have added the deny-ranges
                // to the filter), or if the kind of range is SMC (currently the
                // deny list does not yet apply to the SMC domain).
                #[cfg(target_arch = "x86_64")]
                let expected = (pass == 0) || (v.kind == ZX_RSRC_KIND_SMC);
                #[cfg(not(target_arch = "x86_64"))]
                let expected = (pass == 0) || (v.kind != ZX_RSRC_KIND_MMIO);

                expect_eq!(
                    expected,
                    filter.is_region_allowed(v.base - (TEST_SIZE / 2), TEST_SIZE, v.kind)
                );
                expect_eq!(
                    expected,
                    filter.is_region_allowed(v.base + TEST_SIZE, TEST_SIZE, v.kind)
                );
                expect_eq!(
                    expected,
                    filter.is_region_allowed(
                        v.base + RANGE_SIZE - (TEST_SIZE / 2),
                        TEST_SIZE,
                        v.kind
                    )
                );
            }

            // If this was the first pass, add in our deny ranges.
            if pass == 0 {
                for v in &test_vectors {
                    filter.add_deny_region(v.base, v.size, v.kind);
                }
            }
        }
    }

    /// Test root_resource_filter (MMIO).
    #[test]
    fn test_mmio() {
        stack_pin_init!(let filter = RootResourceFilter::init());

        const HALF_PAGE_SIZE: usize = page::SIZE / 2;
        const PAGE_SIZE_X2: usize = page::SIZE * 2;
        const PAGE_SIZE_X3: usize = page::SIZE * 3;
        const PAGE_SIZE_X4: usize = page::SIZE * 4;

        // By default, [0, 0x4000) should be allowed.
        expect_true!(filter.is_region_allowed(0, PAGE_SIZE_X4, ZX_RSRC_KIND_MMIO));

        // Check that we can indeed deny [0, PAGE_SIZE)
        filter.add_deny_region(0, page::SIZE, ZX_RSRC_KIND_MMIO);
        expect_false!(filter.is_region_allowed(0, page::SIZE, ZX_RSRC_KIND_MMIO));
        expect_false!(filter.is_region_allowed(0, HALF_PAGE_SIZE, ZX_RSRC_KIND_MMIO));
        expect_false!(filter.is_region_allowed(HALF_PAGE_SIZE, HALF_PAGE_SIZE, ZX_RSRC_KIND_MMIO));
        expect_true!(filter.is_region_allowed(page::SIZE, PAGE_SIZE_X3, ZX_RSRC_KIND_MMIO));

        // With page rounding, denying [PAGE_SIZE + 0x100, PAGE_SIZE * 2) should be the same as
        // denying [PAGE_SIZE, PAGE_SIZE * 2), after which [PAGE_SIZE * 2, PAGE_SIZE * 4) should
        // still be allowed.
        filter.add_deny_region(page::SIZE + 0x100, page::SIZE - 0x100, ZX_RSRC_KIND_MMIO);
        expect_false!(filter.is_region_allowed(page::SIZE, page::SIZE, ZX_RSRC_KIND_MMIO));
        expect_false!(filter.is_region_allowed(page::SIZE, 0x100, ZX_RSRC_KIND_MMIO));
        expect_false!(filter.is_region_allowed(page::SIZE, HALF_PAGE_SIZE, ZX_RSRC_KIND_MMIO));
        expect_false!(filter.is_region_allowed(
            page::SIZE + HALF_PAGE_SIZE,
            page::SIZE - HALF_PAGE_SIZE,
            ZX_RSRC_KIND_MMIO
        ));
        expect_true!(filter.is_region_allowed(PAGE_SIZE_X2, PAGE_SIZE_X2, ZX_RSRC_KIND_MMIO));

        // With page rounding, denying [PAGE_SIZE * 2, PAGE_SIZE * 2 - 0x100) should be the same as
        // denying [PAGE_SIZE * 2, PAGE_SIZE * 3), after which [PAGE_SIZE * 3, PAGE_SIZE * 4) should
        // still be allowed.
        filter.add_deny_region(PAGE_SIZE_X2, page::SIZE - 0x100, ZX_RSRC_KIND_MMIO);
        expect_false!(filter.is_region_allowed(
            PAGE_SIZE_X2,
            page::SIZE - 0x100,
            ZX_RSRC_KIND_MMIO
        ));
        expect_false!(filter.is_region_allowed(PAGE_SIZE_X2 - 0x100, 0x100, ZX_RSRC_KIND_MMIO));
        expect_false!(filter.is_region_allowed(PAGE_SIZE_X2, HALF_PAGE_SIZE, ZX_RSRC_KIND_MMIO));
        expect_false!(filter.is_region_allowed(
            PAGE_SIZE_X2 + HALF_PAGE_SIZE,
            HALF_PAGE_SIZE,
            ZX_RSRC_KIND_MMIO
        ));
        expect_true!(filter.is_region_allowed(PAGE_SIZE_X3, page::SIZE, ZX_RSRC_KIND_MMIO));

        // With page rounding, denying [PAGE_SIZE * 3 + 0x100, PAGE_SIZE * 4 - 0x100) should be
        // the same as denying [PAGE_SIZE * 3, PAGE_SIZE * 4), after which all of
        // [0x0, PAGE_SIZE * 4) should still be denied.
        filter.add_deny_region(PAGE_SIZE_X3 + 0x100, page::SIZE - 0x200, ZX_RSRC_KIND_MMIO);
        expect_false!(filter.is_region_allowed(PAGE_SIZE_X3, page::SIZE, ZX_RSRC_KIND_MMIO));
        expect_false!(filter.is_region_allowed(PAGE_SIZE_X4 - 0x100, 0x100, ZX_RSRC_KIND_MMIO));
        expect_false!(filter.is_region_allowed(PAGE_SIZE_X3, HALF_PAGE_SIZE, ZX_RSRC_KIND_MMIO));
        expect_false!(filter.is_region_allowed(
            PAGE_SIZE_X3 + HALF_PAGE_SIZE,
            HALF_PAGE_SIZE,
            ZX_RSRC_KIND_MMIO
        ));
        expect_false!(filter.is_region_allowed(0x0, PAGE_SIZE_X4, ZX_RSRC_KIND_MMIO));
    }

    /// Test that MMIO ranges beyond the encodable physical address space are denied.
    #[test]
    fn test_mmio_unaddressable() {
        stack_pin_init!(let filter = RootResourceFilter::init());

        const LIMIT: usize = 1 << page::MAX_PHYSICAL_ADDRESS_SIZE;

        // Any range with a bit set that is not part of the physical address must be denied, even
        // with an empty deny list.
        for bit in page::MAX_PHYSICAL_ADDRESS_SIZE..(usize::BITS as usize) {
            expect_false!(filter.is_region_allowed(1 << bit, page::SIZE, ZX_RSRC_KIND_MMIO));
        }

        // The last addressable page is allowed, but nothing that reaches past it.
        expect_true!(filter.is_region_allowed(LIMIT - page::SIZE, page::SIZE, ZX_RSRC_KIND_MMIO));
        expect_false!(filter.is_region_allowed(
            LIMIT - page::SIZE,
            2 * page::SIZE,
            ZX_RSRC_KIND_MMIO
        ));

        // Ranges whose end overflows are denied.
        expect_false!(filter.is_region_allowed(
            usize::MAX - page::MASK,
            page::SIZE,
            ZX_RSRC_KIND_MMIO
        ));
        expect_false!(filter.is_region_allowed(page::SIZE, usize::MAX, ZX_RSRC_KIND_MMIO));
    }

    /// Test finalized RAM normalization and hand-off MMIO deny regions.
    #[test]
    fn test_populate_finalized_ranges() {
        stack_pin_init!(let filter = RootResourceFilter::init());

        // Normalized hand-off memory layout:
        //   [0x0000, 0x1000) FreeRam          \
        //   [0x1000, 0x2000) Kernel            > coalesced into [0x0000, 0x3000) denied
        //   [0x2000, 0x3000) DataZbi          /
        //   [0x3000, 0x4000) TestRamReserve   -> treated as MMIO (allowed)
        //   [0x4000, 0x5000) PoolBookkeeping  -> denied
        //   [0x5000, 0x6000) (gap)            -> allowed
        //   [0x6000, 0x7000) Peripheral       -> allowed
        //   [0x7000, 0x8000) Reserved         -> allowed
        //   [0x8000, 0x9000) FreeRam          -> denied
        let memory = NormalizedRangeCheckingIterator::new([
            Range::new(0x0000, 0x1000, Type::FreeRam),
            Range::new(0x1000, 0x1000, Type::Kernel),
            Range::new(0x2000, 0x1000, Type::DataZbi),
            Range::new(0x3000, 0x1000, Type::TestRamReserve),
            Range::new(0x4000, 0x1000, Type::PoolBookkeeping),
            Range::new(0x6000, 0x1000, Type::Peripheral),
            Range::new(0x7000, 0x1000, Type::Reserved),
            Range::new(0x8000, 0x1000, Type::FreeRam),
        ]);
        let mmio_deny = [RegionSpan { base: 0xa000, size: 0x2000 }];

        filter.populate_finalized_ranges(memory, &mmio_deny);

        // Coalesced RAM run [0x0000, 0x3000), including ranges straddling original boundaries.
        expect_false!(filter.is_region_allowed(0x0000, 0x3000, ZX_RSRC_KIND_MMIO));
        expect_false!(filter.is_region_allowed(0x0800, 0x1000, ZX_RSRC_KIND_MMIO));
        expect_false!(filter.is_region_allowed(0x1800, 0x1000, ZX_RSRC_KIND_MMIO));
        expect_false!(filter.is_region_allowed(0x2ff0, 0x0020, ZX_RSRC_KIND_MMIO));

        // `TestRamReserve` is exempted so tests can map reserved RAM as MMIO.
        expect_true!(filter.is_region_allowed(0x3000, 0x1000, ZX_RSRC_KIND_MMIO));

        // Allocated RAM after `TestRamReserve` is denied.
        expect_false!(filter.is_region_allowed(0x4000, 0x1000, ZX_RSRC_KIND_MMIO));

        // Unlisted gap, `Peripheral`, and `Reserved` ranges remain allowed.
        expect_true!(filter.is_region_allowed(0x5000, 0x3000, ZX_RSRC_KIND_MMIO));

        // Trailing `FreeRam` is denied.
        expect_false!(filter.is_region_allowed(0x8000, 0x1000, ZX_RSRC_KIND_MMIO));

        // Handed-off `mmio_deny` range is denied while neighboring gaps remain allowed.
        expect_true!(filter.is_region_allowed(0x9000, 0x1000, ZX_RSRC_KIND_MMIO));
        expect_false!(filter.is_region_allowed(0xa000, 0x2000, ZX_RSRC_KIND_MMIO));
        expect_false!(filter.is_region_allowed(0xb000, 0x1000, ZX_RSRC_KIND_MMIO));
        expect_true!(filter.is_region_allowed(0xc000, 0x1000, ZX_RSRC_KIND_MMIO));

        // Non-MMIO resource domains are unaffected by finalized MMIO/RAM ranges.
        expect_true!(filter.is_region_allowed(0x0000, 0x1000, ZX_RSRC_KIND_IOPORT));
    }
}
