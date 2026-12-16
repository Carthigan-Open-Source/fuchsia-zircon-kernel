// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use core::sync::atomic::{AtomicU64, Ordering};

use crate::kernel::align::cpu_align_exclusive;

// Decrease the likelihood of collisions with zero-based userspace flow ID
// generators by starting in the second half of the flow ID space.
const FIRST_KERNEL_FLOW_ID: u64 = 1 << 63;

cpu_align_exclusive! {
    static FLOW_ID_GENERATOR: AtomicU64 = AtomicU64::new(FIRST_KERNEL_FLOW_ID);
}

/// Generates globally unique 64-bit flow IDs for tracing.
pub fn generate() -> u64 {
    FLOW_ID_GENERATOR.get().fetch_add(1, Ordering::Relaxed)
}

#[cfg(ktest)]
/// Flow ID generator unit tests.
#[unittest::suite(name = "flow_id")]
mod tests {
    use crate::kernel::align::is_in_cpu_align_exclusive;
    use unittest::expect_true;

    /// Verifies `FLOW_ID_GENERATOR` cache-line isolation and monotonic flow ID allocation.
    #[test]
    fn flow_id_generator_placement_and_monotonicity() {
        expect_true!(is_in_cpu_align_exclusive(core::ptr::from_ref(FLOW_ID_GENERATOR.get())));

        let first = generate();
        let second = generate();
        expect_true!(first >= FIRST_KERNEL_FLOW_ID);
        expect_true!(second > first);
    }
}
