// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crate::kernel::types::cpu_num_t;
use debug::dprintf;
use kalloc::prelude::*;
use lazy_init::LazyInit;
use zerocopy::FromZeros;

/// The value type for metric distances.
pub type Distance = u32;

/// The global CPU distance map instance. Do not use directly; use [`CpuDistanceMap::get()`].
static CPU_DISTANCE_MAP: LazyInit<CpuDistanceMap> = LazyInit::uninit();

/// A single entry in the compact distance matrix.
#[derive(Clone, Copy, FromZeros)]
struct Entry {
    /// Metric distance for this CPU pair.
    distance: Distance,
}

/// A compact distance matrix storing the metric distance between CPUs.
pub struct CpuDistanceMap {
    /// Number of CPUs represented in the distance matrix.
    cpu_count: usize,
    /// Metric distance representing the first significant distance in the map.
    distance_threshold: Distance,
    /// Upper-triangle entries of the symmetric, hollow distance matrix.
    entries: kalloc::Box<[Entry]>,
}

// TODO(https://fxbug.dev/575987745): Drop once `kalloc::Box` implements `Sync` when `T: Sync`.
// SAFETY: `CpuDistanceMap` uniquely owns its `kalloc::Box<[Entry]>` heap allocation of plain
// integer data (`Distance`) with no interior mutability, so shared references `&CpuDistanceMap`
// only permit concurrent read-only access.
unsafe impl Sync for CpuDistanceMap {}

impl CpuDistanceMap {
    /// Creates a distance map with the given number of CPUs. Invokes `callable` with each unique
    /// pair of CPUs `(i, j)`, excluding `i == j`, to compute the distance between each pair.
    ///
    /// Returns `None` if `cpu_count == 0` or if backing storage allocation fails.
    ///
    /// # Panics
    ///
    /// Panics if `cpu_count > (1usize << 32)`.
    pub fn create<F>(cpu_count: usize, mut callable: F) -> Option<Self>
    where
        F: FnMut(cpu_num_t, cpu_num_t) -> Distance,
    {
        if cpu_count == 0 {
            return None;
        }

        let entry_count = Self::entry_count_from_cpu_count(cpu_count);
        if entry_count == 0 {
            return Some(Self {
                cpu_count,
                distance_threshold: Distance::MAX,
                entries: kalloc::Box::empty_slice(),
            });
        }

        let mut distance_map = Self::allocate_entries(entry_count)?;
        dprintf!(INFO, "Allocated {} entries for CPU distance map.\n", entry_count);

        // Fill the distance map entries with CPU distances.
        for i in 0..cpu_count {
            for j in (i + 1)..cpu_count {
                let i = i as cpu_num_t;
                let j = j as cpu_num_t;
                let linear_index = Self::linear_index(i, j, cpu_count);
                debug_assert!(linear_index < entry_count);

                distance_map[linear_index] = Entry { distance: callable(i, j) };
            }
        }

        Some(Self { cpu_count, distance_threshold: Distance::MAX, entries: distance_map })
    }

    /// Publishes the finished [`CpuDistanceMap`] as the global instance, after which it is
    /// permanently immutable.
    ///
    /// # Panics
    ///
    /// Panics if the global distance map has already been initialized.
    ///
    /// # Safety
    ///
    /// Must be called at most once, on the boot CPU before any secondary CPU starts and before
    /// anything uses [`CpuDistanceMap::get()`].
    pub unsafe fn initialize(map: Self) {
        // SAFETY: The caller guarantees `initialize` is called at most once on the boot CPU before
        // any secondary CPU starts and before any access to `CPU_DISTANCE_MAP`.
        unsafe {
            CPU_DISTANCE_MAP.init(map);
        }
    }

    /// Returns the global [`CpuDistanceMap`] instance.
    ///
    /// # Panics
    ///
    /// Panics if [`CpuDistanceMap::initialize`] has not been called.
    #[inline]
    pub fn get() -> &'static Self {
        CPU_DISTANCE_MAP.get()
    }

    /// Returns the distance for the given index pair `(i, j)`.
    ///
    /// # Panics
    ///
    /// Panics if `i != j` and either CPU index is `>= self.cpu_count()`.
    #[inline]
    pub fn distance(&self, i: cpu_num_t, j: cpu_num_t) -> Distance {
        if i == j {
            return 0;
        }
        let (i, j) = if i < j { (i, j) } else { (j, i) };
        // Unconditional check: slice indexing alone would not catch an out-of-range `j`, which can
        // alias into a valid upper-triangle slot (e.g. `(0, cpu_count)` maps to `(1, 2)`) and
        // silently return another pair's distance.
        assert!((j as usize) < self.cpu_count, "i={i} j={j} count={}", self.cpu_count);
        self.entries[Self::linear_index(i, j, self.cpu_count)].distance
    }

    /// Returns the number of CPUs in the distance map.
    #[inline]
    pub fn cpu_count(&self) -> usize {
        self.cpu_count
    }

    /// Returns the number of entries in the compact distance matrix.
    #[inline]
    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    /// Returns the metric distance representing the first significant distance in the map.
    #[inline]
    pub fn distance_threshold(&self) -> Distance {
        self.distance_threshold
    }

    /// Sets the metric distance representing the first significant distance in the map. The value
    /// is not used directly by this type. Instead, it is provided as a convenience for reference
    /// by consumers when processing map values.
    ///
    /// For example, this value may be used to communicate the threshold for auto clustering from
    /// the producer of the map to the clustering logic.
    #[inline]
    pub fn set_distance_threshold(&mut self, distance_threshold: Distance) {
        self.distance_threshold = distance_threshold;
    }

    /// Prints the CPU distance map and distance threshold to the debug log.
    pub fn dump(&self) {
        dprintf!(INFO, "CPU distance map:\n");
        for i in 0..self.cpu_count {
            let i = i as cpu_num_t;
            dprintf!(INFO, "CPU {:2}: ", i);
            for j in 0..self.cpu_count {
                let sep = if j < self.cpu_count - 1 { ":" } else { "" };
                dprintf!(INFO, "{:02}{}", self.distance(i, j as cpu_num_t), sep);
            }
            dprintf!(INFO, "\n");
        }
        dprintf!(INFO, "Distance Threshold {}\n", self.distance_threshold);
    }

    fn entry_count_from_cpu_count(cpu_count: usize) -> usize {
        // Avoid silent integer overflow.
        assert!(cpu_count <= (1usize << 32));
        (cpu_count * cpu_count.saturating_sub(1)) / 2
    }

    /// Returns a linear index into the compact distance matrix.
    ///
    /// The compact distance matrix is the upper triangle of the full distance
    /// matrix, arranged in a compacted row-major linear array. It is unnecessary
    /// to store the lower triangle or the diagonal, as the full distance matrix
    /// is both symmetric around the diagonal and hollow (diagonal is zero).
    ///
    /// This function maps the row-by-column indices `(i, j)` to the linear index `k`.
    /// The mapping is defined for `0 <= i < j < n`, undefined otherwise.
    ///
    /// Example of a full 5x5 distance matrix and the linearized upper triangle,
    /// with corresponding entries of the upper, lower, and linearized triangles
    /// labeled a-j:
    ///
    /// ```text
    ///           0 a b c d
    ///           a 0 e f g
    ///           b e 0 h i    ->    [a b c d e f g h i j]
    ///           c f h 0 j
    ///           d g i j 0
    /// ```
    ///
    /// The mapping `(i, j) -> k` is derived from the following terms:
    ///
    /// ```text
    /// The order of the square distance matrix:              n
    /// The row-major linear offset:                          S = n*i + j
    /// The triangular number of index i:                     T = (i*i + i)/2
    /// The number of diagonal zeros up to row i, inclusive:  D = i + 1
    ///
    /// k(i, j, n) = S - T - D
    /// ```
    ///
    /// The mapping computes the row-major linear offset of `(i, j)` and subtracts
    /// the offsets of the lower triangle and diagonal entries up to row `i`.
    fn linear_index(i: cpu_num_t, j: cpu_num_t, cpu_count: usize) -> usize {
        debug_assert!(
            (i as usize) < cpu_count && (j as usize) < cpu_count && i < j,
            "i={i} j={j} count={cpu_count}"
        );

        let i = i as usize;
        let j = j as usize;
        let square = cpu_count * i + j;
        let triangle = (i * i + i) / 2;
        let diagonal = i + 1;

        square - triangle - diagonal
    }

    fn allocate_entries(entry_count: usize) -> Option<kalloc::Box<[Entry]>> {
        kalloc::Box::<[Entry]>::try_new_zeroed_init_slice(entry_count).ok()
    }
}

/// CPU distance map unit tests.
#[cfg(ktest)]
#[unittest::suite(name = "cpu_distance_map_tests")]
mod tests {
    use super::{CpuDistanceMap, cpu_num_t};
    use unittest::{expect_eq, expect_false, expect_gt, unwrap_some};

    /// distance_map_linear_index
    #[test]
    fn distance_map_linear_index() {
        // Test that the linear index function does not underflow over a large set of
        // values. The function is mathematically proven to never underflow, but we
        // test anyway in case someone changes the function.
        let cpu_count: usize = 8192;
        let entry_count = CpuDistanceMap::entry_count_from_cpu_count(cpu_count);
        for i in 0..(cpu_count as cpu_num_t) {
            for j in (i + 1)..(cpu_count as cpu_num_t) {
                expect_gt!(entry_count, CpuDistanceMap::linear_index(i, j, cpu_count));
            }
        }
    }

    /// allocate_distance_map
    #[test]
    fn allocate_distance_map() {
        {
            let cpu_count: usize = 0;
            let mut invocations: usize = 0;
            let map = CpuDistanceMap::create(cpu_count, |_, _| {
                invocations += 1;
                1
            });
            expect_false!(map.is_some());
            expect_eq!(0, invocations);
        }

        {
            let cpu_count: usize = 1;
            let entry_count = CpuDistanceMap::entry_count_from_cpu_count(cpu_count);
            let mut invocations: usize = 0;
            let map = unwrap_some!(CpuDistanceMap::create(cpu_count, |_, _| {
                invocations += 1;
                1
            }));
            expect_eq!(cpu_count, map.cpu_count());
            expect_eq!(entry_count, map.entry_count());
            expect_eq!(entry_count, invocations);
        }

        {
            let cpu_count: usize = 2;
            let entry_count = CpuDistanceMap::entry_count_from_cpu_count(cpu_count);
            let mut invocations: usize = 0;
            let map = unwrap_some!(CpuDistanceMap::create(cpu_count, |_, _| {
                invocations += 1;
                1
            }));
            expect_eq!(cpu_count, map.cpu_count());
            expect_eq!(entry_count, map.entry_count());
            expect_eq!(entry_count, invocations);
        }

        {
            let cpu_count: usize = 32;
            let entry_count = CpuDistanceMap::entry_count_from_cpu_count(cpu_count);
            let mut invocations: usize = 0;
            let map = unwrap_some!(CpuDistanceMap::create(cpu_count, |_, _| {
                invocations += 1;
                1
            }));
            expect_eq!(cpu_count, map.cpu_count());
            expect_eq!(entry_count, map.entry_count());
            expect_eq!(entry_count, invocations);
        }

        {
            // Request a large number of CPUs without triggering the integer overflow assert.
            let cpu_count: usize = cpu_num_t::MAX as usize;
            let mut invocations: usize = 0;
            let map = CpuDistanceMap::create(cpu_count, |_, _| {
                invocations += 1;
                1
            });
            // Prevent the compiler from proving the allocation never escapes, optimizing away the
            // allocation/free pair, and unconditionally assuming the allocation succeeded. This is
            // only needed for test code that intentionally tests allocation failure without
            // reading back the entries, not production code.
            let map = core::hint::black_box(map);
            expect_false!(map.is_some());
            expect_eq!(0, invocations);
        }
    }

    /// distance_map_entries
    #[test]
    fn distance_map_entries() {
        {
            let cpu_count: usize = 1;
            let map = unwrap_some!(CpuDistanceMap::create(cpu_count, |_, _| 1));

            for i in 0..(cpu_count as cpu_num_t) {
                for j in 0..(cpu_count as cpu_num_t) {
                    if i == j {
                        expect_eq!(0, map.distance(i, j));
                    } else {
                        expect_eq!(1, map.distance(i, j));
                    }
                }
            }
        }

        {
            let cpu_count: usize = 2;
            let map = unwrap_some!(CpuDistanceMap::create(cpu_count, |_, _| 1));

            for i in 0..(cpu_count as cpu_num_t) {
                for j in 0..(cpu_count as cpu_num_t) {
                    if i == j {
                        expect_eq!(0, map.distance(i, j));
                    } else {
                        expect_eq!(1, map.distance(i, j));
                    }
                }
            }
        }

        {
            let cpu_count: usize = 32;
            let map = unwrap_some!(CpuDistanceMap::create(cpu_count, |_, _| 1));

            for i in 0..(cpu_count as cpu_num_t) {
                for j in 0..(cpu_count as cpu_num_t) {
                    if i == j {
                        expect_eq!(0, map.distance(i, j));
                    } else {
                        expect_eq!(1, map.distance(i, j));
                    }
                }
            }
        }

        {
            let cpu_count: usize = 1;
            let map = unwrap_some!(CpuDistanceMap::create(cpu_count, core::cmp::max));

            for i in 0..(cpu_count as cpu_num_t) {
                for j in 0..(cpu_count as cpu_num_t) {
                    if i == j {
                        expect_eq!(0, map.distance(i, j));
                    } else {
                        expect_eq!(core::cmp::max(i, j), map.distance(i, j));
                    }
                }
            }
        }

        {
            let cpu_count: usize = 32;
            let map = unwrap_some!(CpuDistanceMap::create(cpu_count, core::cmp::max));

            for i in 0..(cpu_count as cpu_num_t) {
                for j in 0..(cpu_count as cpu_num_t) {
                    if i == j {
                        expect_eq!(0, map.distance(i, j));
                    } else {
                        expect_eq!(core::cmp::max(i, j), map.distance(i, j));
                    }
                }
            }
        }
    }
}
