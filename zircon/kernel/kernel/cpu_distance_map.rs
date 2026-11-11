// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crate::kernel::types::cpu_num_t;
use core::ffi::c_void;
use zr::OpaqueFacade;

/// The signature of the distance callback `cpp_cpu_distance_map_init` takes.
type CpuDistanceCallback =
    extern "C" fn(from_id: cpu_num_t, to_id: cpu_num_t, ctx: *mut c_void) -> u32;

/// A compact distance matrix storing the metric distance between CPUs.
#[repr(C)]
pub struct CpuDistanceMap {
    _facade: OpaqueFacade,
}

impl CpuDistanceMap {
    /// Initializes the global [`CpuDistanceMap`] with distances computed by `f`, which is called
    /// once for each unique pair of the `cpu_count` CPUs.
    ///
    /// # Safety
    ///
    /// Must be called at most once, on the boot CPU before it starts any secondary CPU, and before
    /// anything else uses the global map.
    pub unsafe fn initialize<F>(cpu_count: usize, mut f: F)
    where
        F: FnMut(cpu_num_t, cpu_num_t) -> u32,
    {
        extern "C" fn trampoline<F>(from_id: cpu_num_t, to_id: cpu_num_t, ctx: *mut c_void) -> u32
        where
            F: FnMut(cpu_num_t, cpu_num_t) -> u32,
        {
            // SAFETY: `ctx` is a valid pointer to `f` for the duration of
            // `cpp_cpu_distance_map_init`.
            let cb = unsafe { &mut *ctx.cast::<F>() };
            cb(from_id, to_id)
        }

        let ctx = core::ptr::from_mut(&mut f).cast::<c_void>();
        // SAFETY: `trampoline::<F>` and `ctx` are valid for the synchronous callbacks made during
        // `cpp_cpu_distance_map_init`, and the caller guarantees that nothing else is using the
        // global map.
        unsafe {
            cpp_cpu_distance_map_init(cpu_count, trampoline::<F>, ctx);
        }
    }

    /// Returns the global [`CpuDistanceMap`] instance.
    ///
    /// # Safety
    ///
    /// `CpuDistanceMap::Initialize` must have succeeded before calling this function so that
    /// `g_cpu_distance_map` holds an initialized instance.
    #[inline]
    pub unsafe fn get() -> &'static Self {
        // SAFETY: Caller guarantees `CpuDistanceMap::Initialize` has succeeded, so
        // `CpuDistanceMap::Get()` returns a valid reference living for `'static`.
        unsafe { &*cpp_cpu_distance_map_get() }
    }

    /// Returns the number of CPUs in the distance map.
    #[inline]
    pub fn cpu_count(&self) -> usize {
        // SAFETY: `self` is a valid reference to an initialized `CpuDistanceMap`.
        unsafe { cpp_cpu_distance_map_cpu_count(self) }
    }

    /// Sets the metric distance representing the first significant distance in the global map.
    /// The value is not used directly by this class. Instead, it is provided as a convenience for
    /// reference by consumers when processing map values.
    ///
    /// For example, this value may be used to communicate the threshold for auto clustering from
    /// the producer of the map to the clustering logic.
    ///
    /// # Safety
    ///
    /// [`Self::initialize`] must have been called, and nothing else may be using the global map.
    /// `CpuDistanceMap::Get()` does not check that the allocation in `initialize` succeeded.
    #[inline]
    pub unsafe fn set_distance_threshold(distance_threshold: u32) {
        // SAFETY: The callee takes a plain integer, and the caller meets the requirements of the
        // `CpuDistanceMap::Get().set_distance_threshold()` it makes.
        unsafe { cpp_cpu_distance_map_set_distance_threshold(distance_threshold) };
    }

    /// Prints the global map.
    ///
    /// # Safety
    ///
    /// [`Self::initialize`] must have been called, as for [`Self::set_distance_threshold`].
    #[inline]
    pub unsafe fn dump() {
        // SAFETY: The callee takes no arguments, and the caller meets the requirements of the
        // `CpuDistanceMap::Get().Dump()` it makes.
        unsafe { cpp_cpu_distance_map_dump() };
    }
}

unsafe extern "C" {
    fn cpp_cpu_distance_map_init(cpu_count: usize, cb: CpuDistanceCallback, ctx: *mut c_void);
    fn cpp_cpu_distance_map_set_distance_threshold(threshold: u32);
    fn cpp_cpu_distance_map_dump();
    fn cpp_cpu_distance_map_get() -> *const CpuDistanceMap;
    fn cpp_cpu_distance_map_cpu_count(map: *const CpuDistanceMap) -> usize;
}
