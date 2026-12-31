// Copyright 2024 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Memory console (`k`) commands (`mem`).

use core::ffi::c_int;
use core::pin::Pin;
use kprint::kprintln;
use zx_status::Status;

use crate::console::{CMD_AVAIL_NORMAL, CmdArgs, static_command};
use crate::kernel::thread::sleep_relative;
use crate::object::{NUM_LEVELS, PressureLevel, get_memory_watchdog};
use crate::platform_rs::timer::DurationMono;
use crate::vm::evictor::{EvictionLevel, Output, TriggerReason};
use crate::vm::page::VmPageDoublyLinkedList;
use crate::vm::{pmm, scanner};

/// Maximum number of pages requested per chunked waitable allocation in `k mem avail_state`.
const MAX_AVAIL_STATE_CHUNK_PAGES: u64 = (16 * 1024 * 1024) / (page::SIZE as u64);
zr::static_assert!(MAX_AVAIL_STATE_CHUNK_PAGES >= 1);
/// Delay between [`Status::SHOULD_WAIT`] retries while waiting for reclamation in
/// `k mem avail_state`.
const AVAIL_STATE_SHOULD_WAIT_DELAY: DurationMono = DurationMono::from_millis(10);
/// Maximum consecutive single-page [`Status::SHOULD_WAIT`] failures without allocating a page
/// before `k mem avail_state` gives up (roughly 1 second of retry sleeps).
const MAX_AVAIL_STATE_SHOULD_WAIT_RETRIES: u32 = 100;

/// Allocates pages until `bytes_remaining` reaches zero for `k mem avail_state`.
///
/// For [`PressureLevel::OutOfMemory`], allocates directly without [`pmm::ALLOC_FLAG_CAN_WAIT`] so
/// the request can cross `delay_allocations_pages` (even while allocations are delayed) and
/// trigger OOM. For non-OOM levels, allocates with [`pmm::ALLOC_FLAG_CAN_WAIT`] and re-queries
/// `bytes_remaining` before every attempt so concurrent allocations cannot cause overshoot.
///
/// When a non-OOM request fits within `count_free_pages` and no prior chunking has started, tries
/// the full remaining count in one call to preserve direct multi-level transitions. When the
/// request exceeds current free pages or returns [`Status::SHOULD_WAIT`], allocates in chunks
/// capped at [`MAX_AVAIL_STATE_CHUNK_PAGES`] so reclamation can free pages instead of triggering
/// an immediate [`Status::NO_MEMORY`] failure.
///
/// Returns the total number of pages allocated alongside the final status.
///
/// # Errors
///
/// Returns [`Status::SHOULD_WAIT`] after [`MAX_AVAIL_STATE_SHOULD_WAIT_RETRIES`] consecutive
/// single-page [`Status::SHOULD_WAIT`] failures with no progress, or immediately returns any other
/// error from `alloc_pages`.
fn alloc_until_avail_state_with(
    level: PressureLevel,
    mut bytes_remaining: impl FnMut() -> u64,
    mut count_free_pages: impl FnMut() -> u64,
    mut alloc_pages: impl FnMut(u64, u32) -> Result<(), Status>,
    mut sleep_on_wait: impl FnMut(),
) -> (u64, Result<(), Status>) {
    let mut pages_allocated: u64 = 0;
    let mut max_chunk: Option<u64> = None;
    let mut should_wait_retries: u32 = 0;
    // Re-check the remaining count before every attempt in case other threads are concurrently
    // allocating or freeing pages.
    loop {
        let remaining = bytes_remaining().div_ceil(page::SIZE as u64);
        if remaining == 0 {
            return (pages_allocated, Ok(()));
        }
        if level == PressureLevel::OutOfMemory {
            if let Err(status) = alloc_pages(remaining, 0) {
                return (pages_allocated, Err(status));
            }
            pages_allocated += remaining;
            continue;
        }
        let free_pages = count_free_pages();
        let chunk = if remaining > free_pages {
            let cap = *max_chunk.get_or_insert(MAX_AVAIL_STATE_CHUNK_PAGES);
            (free_pages / 2).clamp(1, cap).min(remaining)
        } else if let Some(cap) = max_chunk {
            remaining.min(cap)
        } else {
            remaining
        };
        match alloc_pages(chunk, pmm::ALLOC_FLAG_CAN_WAIT) {
            Ok(()) => {
                pages_allocated += chunk;
                should_wait_retries = 0;
                if max_chunk == Some(chunk) {
                    max_chunk = Some(chunk.saturating_mul(2).min(MAX_AVAIL_STATE_CHUNK_PAGES));
                }
            }
            Err(Status::SHOULD_WAIT) => {
                if chunk > 1 {
                    // Multi-page waitable allocations roll back the entire chunk if it crosses
                    // `delay_allocations_pages` (single-page allocations check the delay state
                    // before decrementing and can cross by one page). Halve the cap down to 1 page
                    // so subsequent attempts can approach the threshold without livelocking.
                    max_chunk = Some((chunk / 2).min(MAX_AVAIL_STATE_CHUNK_PAGES));
                    sleep_on_wait();
                    continue;
                }
                should_wait_retries += 1;
                if should_wait_retries >= MAX_AVAIL_STATE_SHOULD_WAIT_RETRIES {
                    return (pages_allocated, Err(Status::SHOULD_WAIT));
                }
                // Stay at a 1-page chunk while retrying so we do not repeatedly re-halve from
                // `MAX_AVAIL_STATE_CHUNK_PAGES` while stalled at `delay_allocations_pages`.
                max_chunk = Some(1);
                sleep_on_wait();
            }
            Err(status) => return (pages_allocated, Err(status)),
        }
    }
}

/// Allocates pages into `list` until `level` is reached for `k mem avail_state`.
///
/// Returns the total number of pages appended to `list` (including pages allocated before an error,
/// so the caller can free them) alongside the final status.
///
/// # Errors
///
/// Propagates allocation errors from [`pmm::alloc_pages`], returning [`Status::SHOULD_WAIT`] once
/// [`MAX_AVAIL_STATE_SHOULD_WAIT_RETRIES`] consecutive single-page waits make no progress.
fn alloc_until_avail_state(
    level: PressureLevel,
    mut list: Pin<&mut VmPageDoublyLinkedList>,
) -> (u64, Result<(), Status>) {
    let watchdog = get_memory_watchdog();
    let (pages_allocated, result) = alloc_until_avail_state_with(
        level,
        || watchdog.debug_num_bytes_till_pressure_level(level),
        || pmm::node().count_free_pages(),
        |count, flags| pmm::alloc_pages(count as usize, flags, list.as_mut()),
        || {
            let _ = sleep_relative(AVAIL_STATE_SHOULD_WAIT_DELAY);
        },
    );
    if pages_allocated > 0 {
        kprintln!("Leaked {} pages", pages_allocated);
    }
    (pages_allocated, result)
}

/// Allocate memory until the PMM returns `Status::NO_MEMORY`, then free it all.
///
/// The idea is to cause the system to briefly dip into an out of memory state.
fn cmd_oom_dip() -> c_int {
    pin_init::stack_pin_init!(let list = VmPageDoublyLinkedList::new());
    while pmm::alloc_pages(1, 0, list.as_mut()) != Err(Status::NO_MEMORY) {}
    // SAFETY: `list` contains valid allocated PMM pages.
    unsafe {
        pmm::free_list(list.as_mut());
    }
    kprintln!("allocated until ZX_ERR_NO_MEMORY (and then freed)");
    zx_status::sys::ZX_OK
}

fn cmd_oom(argc: c_int, argv: &[CmdArgs]) -> c_int {
    let mut rate: u64 = 0;
    let mut hard = false;
    if argc > 2 {
        if argv[2].as_str() == "dip" {
            return cmd_oom_dip();
        }

        if argv[2].as_str() == "hard" {
            hard = true;
        } else {
            rate = argv[2].arg_uint.saturating_mul(1024 * 1024) / (page::SIZE as u64);
        }
    }

    // When we reach the oom state the kernel may 'try harder' to reclaim memory and prevent us from
    // hitting OOM. To avoid this we disable the scanner (and evictor) to prevent additional memory
    // from becoming classified as evictable, and then evict anything that is already considered.
    kprintln!("Disabling VM scanner");
    scanner::push_disable_count();
    let pages_evicted = pmm::evictor()
        .evict_synchronous(
            /*min_mem_to_free=*/ u64::MAX,
            /*free_mem_target=*/ 0,
            EvictionLevel::IncludeNewest,
            Output::NoPrint,
            TriggerReason::Other,
        )
        .counts
        .non_loaned_total();
    if pages_evicted > 0 {
        kprintln!("Leaked {} pages from eviction", pages_evicted);
    }

    let mut pages_till_oom;
    // In case we are racing with someone freeing pages we will leak in a loop until we are sure
    // we have hit the oom state.
    while {
        pages_till_oom = get_memory_watchdog()
            .debug_num_bytes_till_pressure_level(PressureLevel::OutOfMemory)
            / (page::SIZE as u64);
        pages_till_oom > 0
    } {
        pin_init::stack_pin_init!(let list = VmPageDoublyLinkedList::new());
        if rate > 0 {
            let mut pages_leaked: u64 = 0;
            while pages_leaked < pages_till_oom {
                let alloc_pages = core::cmp::min(rate, pages_till_oom - pages_leaked);
                if pmm::alloc_pages(alloc_pages as usize, 0, list.as_mut()).is_ok() {
                    pages_leaked += alloc_pages;
                    kprintln!("Leaked {} pages", pages_leaked);
                }
                let _ = sleep_relative(DurationMono::from_seconds(1));
            }
        } else if pmm::alloc_pages(pages_till_oom as usize, 0, list.as_mut()).is_ok() {
            kprintln!("Leaked {} pages", pages_till_oom);
        }
        // We are deliberately leaking the allocated pages, so clear the list structure
        // without freeing the pages to avoid the empty assertion.
        list.as_mut().clear();
        // Ignore any errors under the assumption we had a racy allocation and try again next time
        // around the loop.
    }

    if hard {
        kprintln!("Continuing to leak pages forever");
        // Keep leaking as fast possible.
        loop {
            let _ = pmm::alloc_page(0);
        }
    }

    zx_status::sys::ZX_OK
}

fn cmd_usage(cmd_name: &str) -> c_int {
    kprintln!("usage:");
    kprintln!(
        "{:s} dump                                     : dump memory availability state info ",
        cmd_name
    );
    kprintln!(
        "{:s} oom [<rate>]                             : leak memory until OOM is triggered, \
         optionally specify the rate at which to leak (in MB per second). \
         This tries to reliably get the system into OOM state, so might disable some kinds of \
         kernel reclamation that prevent going into OOM. If you want to test system response \
         to memory pressure, unaltered from the default behavior, use avail_state instead.",
        cmd_name
    );
    kprintln!(
        "{:s} oom dip                                  : allocate until no mem, then free",
        cmd_name
    );
    kprintln!(
        "{:s} oom hard                                 : leak memory aggressively and keep on \
         leaking",
        cmd_name
    );
    kprintln!(
        "{:s} avail_state [step] <state> [<nsecs>] : allocate memory to go to memstate \
         <state>, hold the state for <nsecs> (10s by default). Only works if going to <state> \
         from current state requires allocating memory, can't free up pre-allocated memory. In \
         optional [step] mode, allocation pauses for 1 second at each intermediate memory \
         availability state until <state> is reached.",
        cmd_name
    );
    Status::INTERNAL.into_raw()
}

/// # Safety
///
/// `argv` must point to a valid array of at least `argc` [`CmdArgs`] elements, where `argc >= 1`
/// and each element's `arg_str` is a valid null-terminated C string.
unsafe extern "C" fn cmd_mem(argc: c_int, argv: *const CmdArgs, _flags: u32) -> c_int {
    // SAFETY: The console dispatcher guarantees `argc >= 1` and `argv` is non-null and points to
    // `argc` valid `CmdArgs` elements.
    let argv = unsafe { zr::slice_from_raw_parts(argv, argc as usize) };
    let name = argv[0].as_str();

    if argc < 2 {
        kprintln!("not enough arguments");
        return cmd_usage(name);
    }

    if argv[1].as_str() == "dump" {
        get_memory_watchdog().dump();
    } else if argv[1].as_str() == "oom" {
        if argc > 3 {
            return cmd_usage(name);
        }
        return cmd_oom(argc, argv);
    } else if argv[1].as_str() == "avail_state" {
        if argc < 3 {
            return cmd_usage(name);
        }
        let mut step = false;
        let mut index = 2usize;
        if argv[2].as_str() == "step" {
            step = true;
            index += 1;
        }

        let raw_state = argv[index].arg_uint;
        index += 1;
        let Some(state) =
            u8::try_from(raw_state).ok().and_then(|s| PressureLevel::try_from(s).ok())
        else {
            kprintln!(
                "Invalid memstate {}. Specify a value between 0 and {}.",
                raw_state,
                NUM_LEVELS - 1
            );
            return cmd_usage(name);
        };

        let mut pages_to_free: u64 = 0;
        let mut alloc_result: Result<(), Status> = Ok(());
        pin_init::stack_pin_init!(let list = VmPageDoublyLinkedList::new());

        if step {
            for s in (state as u8..NUM_LEVELS as u8).rev() {
                let level = PressureLevel::try_from(s).unwrap();
                let (pages_allocated, result) = alloc_until_avail_state(level, list.as_mut());
                pages_to_free += pages_allocated;
                if let Err(status) = result {
                    kprintln!("Failed to allocate pages: {}", status.into_raw());
                    alloc_result = Err(status);
                    break;
                }
                if level != state && pages_allocated != 0 {
                    kprintln!("Sleeping for 1 second...");
                    let _ = sleep_relative(DurationMono::from_seconds(1));
                }
            }
        } else {
            let (pages_allocated, result) = alloc_until_avail_state(state, list.as_mut());
            pages_to_free += pages_allocated;
            if let Err(status) = result {
                kprintln!("Failed to allocate pages: {}", status.into_raw());
                alloc_result = Err(status);
            }
        }

        if pages_to_free > 0 {
            if alloc_result.is_ok() {
                let mut nsecs: u64 = 10;
                if (argc as usize) > index {
                    nsecs = argv[index].arg_uint;
                }
                kprintln!("Sleeping for {} seconds...", nsecs);
                let _ = sleep_relative(DurationMono::from_seconds(nsecs as i64));
            }
            // SAFETY: `list` contains valid allocated PMM pages.
            unsafe {
                pmm::free_list(list.as_mut());
            }
            kprintln!("Freed {} pages", pages_to_free);
        }
        if let Err(status) = alloc_result {
            return status.into_raw();
        }
    } else {
        kprintln!("unknown command");

        return cmd_usage(name);
    }

    zx_status::sys::ZX_OK
}

static_command!(MEM_CMD, c"mem".as_ptr(), c"memory commands".as_ptr(), cmd_mem, CMD_AVAIL_NORMAL);

/// Unit tests for `k mem avail_state` allocation chunking and retry logic.
#[cfg(ktest)]
#[unittest::suite(name = "mem_command")]
mod tests {
    use super::{
        MAX_AVAIL_STATE_CHUNK_PAGES, MAX_AVAIL_STATE_SHOULD_WAIT_RETRIES,
        alloc_until_avail_state_with,
    };
    use crate::object::PressureLevel;
    use crate::vm::pmm;
    use core::cell::Cell;
    use unittest::{expect_eq, expect_ok, expect_true};
    use zx_status::Status;

    const PAGE_BYTES: u64 = page::SIZE as u64;

    /// Verifies zero-byte and full-fit non-OOM requests avoid unnecessary chunking.
    #[test]
    fn full_fit_allocates_in_single_waitable_call() {
        let mut zero_calls = 0usize;
        let (allocated, result) = alloc_until_avail_state_with(
            PressureLevel::Critical,
            || 0,
            || 100,
            |_, _| {
                zero_calls += 1;
                Ok(())
            },
            || {},
        );
        expect_eq!(allocated, 0);
        expect_ok!(result);
        expect_eq!(zero_calls, 0);

        let expected_pages = 2 * MAX_AVAIL_STATE_CHUNK_PAGES + 5;
        // Leave one trailing byte to confirm `bytes_remaining` rounds up to whole pages.
        let remaining_bytes = Cell::new((expected_pages - 1) * PAGE_BYTES + 1);
        let free_pages = 3 * MAX_AVAIL_STATE_CHUNK_PAGES;
        let mut calls = 0usize;
        let mut last_count = 0u64;
        let mut last_flags = 0u32;
        let sleeps = Cell::new(0u32);
        let (allocated, result) = alloc_until_avail_state_with(
            PressureLevel::Critical,
            || remaining_bytes.get(),
            || free_pages,
            |count, flags| {
                calls += 1;
                last_count = count;
                last_flags = flags;
                remaining_bytes.set(remaining_bytes.get().saturating_sub(count * PAGE_BYTES));
                Ok(())
            },
            || sleeps.set(sleeps.get() + 1),
        );
        expect_eq!(allocated, expected_pages);
        expect_ok!(result);
        expect_eq!(calls, 1);
        expect_eq!(last_count, expected_pages);
        expect_eq!(last_flags, pmm::ALLOC_FLAG_CAN_WAIT);
        expect_eq!(sleeps.get(), 0);
    }

    /// Verifies OutOfMemory requests bypass chunking and `ALLOC_FLAG_CAN_WAIT`.
    #[test]
    fn oom_bypasses_chunking_and_wait_flag() {
        let target_pages = 3 * MAX_AVAIL_STATE_CHUNK_PAGES;
        let remaining_bytes = Cell::new(target_pages * PAGE_BYTES);
        let free_queries = Cell::new(0u32);
        let sleeps = Cell::new(0u32);
        let mut calls = 0usize;
        let mut first_call = (0u64, u32::MAX);
        let mut second_call = (0u64, u32::MAX);
        let (allocated, result) = alloc_until_avail_state_with(
            PressureLevel::OutOfMemory,
            || remaining_bytes.get(),
            || {
                free_queries.set(free_queries.get() + 1);
                10
            },
            |count, flags| {
                calls += 1;
                if calls == 1 {
                    first_call = (count, flags);
                    // Simulate another thread freeing 4 pages before the next check.
                    remaining_bytes.set(4 * PAGE_BYTES);
                    Ok(())
                } else {
                    second_call = (count, flags);
                    Err(Status::NO_MEMORY)
                }
            },
            || sleeps.set(sleeps.get() + 1),
        );
        expect_eq!(allocated, target_pages);
        expect_true!(result == Err(Status::NO_MEMORY));
        expect_eq!(calls, 2);
        expect_eq!(first_call.0, target_pages);
        expect_eq!(first_call.1, 0);
        expect_eq!(second_call.0, 4);
        expect_eq!(second_call.1, 0);
        expect_eq!(free_queries.get(), 0);
        expect_eq!(sleeps.get(), 0);
    }

    /// Verifies chunk sizing when remaining exceeds free pages, including zero free pages.
    #[test]
    fn chunks_when_remaining_exceeds_free_and_handles_zero_free() {
        let max_chunk = MAX_AVAIL_STATE_CHUNK_PAGES;
        let remaining_bytes = Cell::new(3 * max_chunk * PAGE_BYTES);
        let free_pages = Cell::new(2 * max_chunk + 10);
        let mut chunks = [0u64; 4];
        let mut calls = 0usize;
        let mut all_waitable = true;
        let (allocated, result) = alloc_until_avail_state_with(
            PressureLevel::Warning,
            || remaining_bytes.get(),
            || free_pages.get(),
            |count, flags| {
                all_waitable &= flags == pmm::ALLOC_FLAG_CAN_WAIT;
                if calls < chunks.len() {
                    chunks[calls] = count;
                }
                calls += 1;
                remaining_bytes.set(remaining_bytes.get() - count * PAGE_BYTES);
                Ok(())
            },
            || {},
        );
        expect_eq!(allocated, 3 * max_chunk);
        expect_ok!(result);
        expect_true!(all_waitable);
        expect_eq!(calls, 3);
        expect_eq!(chunks[0], max_chunk);
        expect_eq!(chunks[1], max_chunk);
        expect_eq!(chunks[2], max_chunk);

        let remaining_small = Cell::new(25 * PAGE_BYTES);
        let mut small_chunks = [0u64; 4];
        let mut small_calls = 0usize;
        let (allocated, result) = alloc_until_avail_state_with(
            PressureLevel::Warning,
            || remaining_small.get(),
            || 20,
            |count, _| {
                if small_calls < small_chunks.len() {
                    small_chunks[small_calls] = count;
                }
                small_calls += 1;
                remaining_small.set(remaining_small.get() - count * PAGE_BYTES);
                Ok(())
            },
            || {},
        );
        expect_eq!(allocated, 25);
        expect_ok!(result);
        expect_eq!(small_calls, 2);
        expect_eq!(small_chunks[0], 10);
        expect_eq!(small_chunks[1], 15);

        let mut zero_free_chunk = 0u64;
        let (allocated, result) = alloc_until_avail_state_with(
            PressureLevel::Warning,
            || 5 * PAGE_BYTES,
            || 0,
            |count, _| {
                zero_free_chunk = count;
                Err(Status::NO_MEMORY)
            },
            || {},
        );
        expect_eq!(allocated, 0);
        expect_true!(result == Err(Status::NO_MEMORY));
        expect_eq!(zero_free_chunk, 1);
    }

    /// Verifies `SHOULD_WAIT` caps and halves chunks, and full-cap successes double them.
    #[test]
    fn should_wait_halves_caps_and_grows_on_progress() {
        let max_chunk = MAX_AVAIL_STATE_CHUNK_PAGES;
        let initial_target = 2 * max_chunk + 10;
        let remaining_large = Cell::new(initial_target * PAGE_BYTES);
        let mut large_chunks = [0u64; 4];
        let mut large_calls = 0usize;
        let large_sleeps = Cell::new(0u32);
        let (allocated, result) = alloc_until_avail_state_with(
            PressureLevel::Critical,
            || remaining_large.get(),
            || 3 * max_chunk,
            |count, _| {
                if large_calls < large_chunks.len() {
                    large_chunks[large_calls] = count;
                }
                large_calls += 1;
                if large_calls == 1 {
                    return Err(Status::SHOULD_WAIT);
                }
                remaining_large.set(remaining_large.get() - count * PAGE_BYTES);
                Ok(())
            },
            || large_sleeps.set(large_sleeps.get() + 1),
        );
        expect_eq!(allocated, initial_target);
        expect_ok!(result);
        expect_eq!(large_calls, 4);
        expect_eq!(large_chunks[0], initial_target);
        expect_eq!(large_chunks[1], max_chunk);
        expect_eq!(large_chunks[2], max_chunk);
        expect_eq!(large_chunks[3], 10);
        expect_eq!(large_sleeps.get(), 1);

        let remaining_bytes = Cell::new(16 * PAGE_BYTES);
        let mut chunks = [0u64; 10];
        let mut calls = 0usize;
        let sleeps = Cell::new(0u32);
        let (allocated, result) = alloc_until_avail_state_with(
            PressureLevel::Critical,
            || remaining_bytes.get(),
            || 100,
            |count, _| {
                if calls < chunks.len() {
                    chunks[calls] = count;
                }
                calls += 1;
                if calls <= 4 {
                    return Err(Status::SHOULD_WAIT);
                }
                remaining_bytes.set(remaining_bytes.get() - count * PAGE_BYTES);
                Ok(())
            },
            || sleeps.set(sleeps.get() + 1),
        );
        let expected = [16u64, 8, 4, 2, 1, 2, 4, 8, 1];
        expect_eq!(allocated, 16);
        expect_ok!(result);
        expect_eq!(calls, expected.len());
        for (index, &expected_chunk) in expected.iter().enumerate() {
            expect_eq!(chunks[index], expected_chunk);
        }
        expect_eq!(sleeps.get(), 4);
    }

    /// Verifies single-page `SHOULD_WAIT` stays at one page, resets on progress, and caps retries.
    #[test]
    fn should_wait_retry_limit_and_reset_on_progress() {
        let remaining_bytes = Cell::new(10 * PAGE_BYTES);
        let sleeps = Cell::new(0u32);
        let mut multi_page_waits = 0u32;
        let mut single_page_waits = 0u32;
        let mut max_chunk_after_stall = 0u64;
        let mut stalled = false;
        let mut calls = 0u32;
        let (allocated, result) = alloc_until_avail_state_with(
            PressureLevel::ImminentOutOfMemory,
            || remaining_bytes.get(),
            || 100,
            |count, _| {
                calls += 1;
                if calls == 2 {
                    // Succeed once at chunk 5 after 10 halves to 5.
                    remaining_bytes.set(remaining_bytes.get() - count * PAGE_BYTES);
                    return Ok(());
                }
                if count == 1 {
                    stalled = true;
                    single_page_waits += 1;
                } else {
                    multi_page_waits += 1;
                }
                if stalled {
                    max_chunk_after_stall = max_chunk_after_stall.max(count);
                }
                Err(Status::SHOULD_WAIT)
            },
            || sleeps.set(sleeps.get() + 1),
        );
        expect_eq!(allocated, 5);
        expect_true!(result == Err(Status::SHOULD_WAIT));
        // Multi-page waits: 10 (before the 5-page success), then 5 and 2 (halving to 1).
        expect_eq!(multi_page_waits, 3);
        expect_eq!(single_page_waits, MAX_AVAIL_STATE_SHOULD_WAIT_RETRIES);
        expect_eq!(max_chunk_after_stall, 1);
        expect_eq!(sleeps.get(), 3 + MAX_AVAIL_STATE_SHOULD_WAIT_RETRIES - 1);

        let remaining_reset = Cell::new(5 * PAGE_BYTES);
        let mut total_single_waits = 0u32;
        let mut succeeded_once = false;
        let (allocated, result) = alloc_until_avail_state_with(
            PressureLevel::ImminentOutOfMemory,
            || remaining_reset.get(),
            || 0,
            |count, _| {
                if count == 1 && !succeeded_once && total_single_waits == 50 {
                    succeeded_once = true;
                    remaining_reset.set(remaining_reset.get() - PAGE_BYTES);
                    return Ok(());
                }
                if count == 1 {
                    total_single_waits += 1;
                }
                Err(Status::SHOULD_WAIT)
            },
            || {},
        );
        expect_eq!(allocated, 1);
        expect_true!(result == Err(Status::SHOULD_WAIT));
        expect_eq!(total_single_waits, 50 + MAX_AVAIL_STATE_SHOULD_WAIT_RETRIES);
    }

    /// Verifies non-`SHOULD_WAIT` errors stop immediately without swallowing partial progress.
    #[test]
    fn non_should_wait_error_stops_after_partial_progress() {
        let remaining_bytes = Cell::new(20 * PAGE_BYTES);
        let sleeps = Cell::new(0u32);
        let mut calls = 0usize;
        let (allocated, result) = alloc_until_avail_state_with(
            PressureLevel::Critical,
            || remaining_bytes.get(),
            || 10,
            |count, _| {
                calls += 1;
                if calls == 1 {
                    remaining_bytes.set(remaining_bytes.get() - count * PAGE_BYTES);
                    Ok(())
                } else {
                    Err(Status::NO_MEMORY)
                }
            },
            || sleeps.set(sleeps.get() + 1),
        );
        expect_eq!(allocated, 5);
        expect_true!(result == Err(Status::NO_MEMORY));
        expect_eq!(calls, 2);
        expect_eq!(sleeps.get(), 0);
    }

    /// Verifies remaining bytes are re-queried after retry sleeps and after each chunk.
    #[test]
    fn rechecks_remaining_after_wait_and_chunk() {
        let remaining_wait = Cell::new(16 * PAGE_BYTES);
        let mut wait_calls = 0usize;
        let (allocated, result) = alloc_until_avail_state_with(
            PressureLevel::ImminentOutOfMemory,
            || remaining_wait.get(),
            || 100,
            |_, _| {
                wait_calls += 1;
                Err(Status::SHOULD_WAIT)
            },
            || remaining_wait.set(0),
        );
        expect_eq!(allocated, 0);
        expect_ok!(result);
        expect_eq!(wait_calls, 1);

        let remaining_chunk = Cell::new(20 * PAGE_BYTES);
        let mut chunk_calls = 0usize;
        let (allocated, result) = alloc_until_avail_state_with(
            PressureLevel::ImminentOutOfMemory,
            || remaining_chunk.get(),
            || 10,
            |_, _| {
                chunk_calls += 1;
                remaining_chunk.set(0);
                Ok(())
            },
            || {},
        );
        expect_eq!(allocated, 5);
        expect_ok!(result);
        expect_eq!(chunk_calls, 1);
    }
}
