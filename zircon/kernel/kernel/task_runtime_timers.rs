// Copyright 2021 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Timers that charge elapsed time to a thread's task runtime statistics.

use core::marker::PhantomData;

use crate::kernel::thread::{Thread, ThreadPtr};
use crate::platform_rs::timer::{InstantMonoTicks, timer_current_mono_ticks};

/// Charges the time between `start_ticks` (passed at construction) and its drop to the lock
/// contention runtime statistics of the given thread's `ThreadDispatcher`, if it has one.
///
/// This guard is `!Send` and `!Sync` because it must be dropped on `current_thread`.
#[repr(C)]
pub struct ContentionTimer<'a> {
    current_thread: &'a Thread,
    start_ticks: InstantMonoTicks,
    _marker: PhantomData<*mut ()>,
}

zr::static_assert_size_and_align!(ContentionTimer<'_>, 16, 8);

impl<'a> ContentionTimer<'a> {
    /// Starts timing contention for `current_thread` from `start_ticks`.
    ///
    /// # Safety
    ///
    /// `current_thread` must be the current thread, and the timer must be dropped on it.
    pub unsafe fn new(current_thread: &'a Thread, start_ticks: InstantMonoTicks) -> Self {
        Self { current_thread, start_ticks, _marker: PhantomData }
    }
}

impl Drop for ContentionTimer<'_> {
    fn drop(&mut self) {
        // SAFETY: `current_thread` is a live `Thread`, borrowed for the lifetime of `self`, and
        // is the current thread (guaranteed by the caller of `new`), so its `user_thread` is not
        // changing concurrently.
        let user_thread = unsafe { ThreadPtr::from(self.current_thread).user_thread_raw() };
        // SAFETY: A non-null `user_thread` is the `ThreadDispatcher` of the current thread, which
        // outlives the `Thread` it is bound to.
        if let Some(user_thread) = unsafe { user_thread.as_ref() } {
            user_thread
                .add_lock_contention_ticks(timer_current_mono_ticks().0 - self.start_ticks.0);
        } else {
            // Contention is expected to be charged to user threads.
            core::hint::cold_path();
        }
    }
}

/// Charges the time between `start_ticks` (passed at construction) and its drop to the page
/// fault runtime statistics of the given thread's `ThreadDispatcher`, if it has one.
///
/// This guard is `!Send` and `!Sync` because it must be dropped on `current_thread`.
#[repr(C)]
pub struct PageFaultTimer<'a> {
    current_thread: &'a Thread,
    start_ticks: InstantMonoTicks,
    _marker: PhantomData<*mut ()>,
}

zr::static_assert_size_and_align!(PageFaultTimer<'_>, 16, 8);

impl<'a> PageFaultTimer<'a> {
    /// Starts timing a page fault for `current_thread` from `start_ticks`.
    ///
    /// # Safety
    ///
    /// `current_thread` must be the current thread, and the timer must be dropped on it.
    pub unsafe fn new(current_thread: &'a Thread, start_ticks: InstantMonoTicks) -> Self {
        Self { current_thread, start_ticks, _marker: PhantomData }
    }
}

impl Drop for PageFaultTimer<'_> {
    fn drop(&mut self) {
        // SAFETY: `current_thread` is a live `Thread`, borrowed for the lifetime of `self`, and
        // is the current thread (guaranteed by the caller of `new`), so its `user_thread` is not
        // changing concurrently.
        let user_thread = unsafe { ThreadPtr::from(self.current_thread).user_thread_raw() };
        // SAFETY: A non-null `user_thread` is the `ThreadDispatcher` of the current thread, which
        // outlives the `Thread` it is bound to.
        if let Some(user_thread) = unsafe { user_thread.as_ref() } {
            user_thread.add_page_fault_ticks(timer_current_mono_ticks().0 - self.start_ticks.0);
        } else {
            // Page faults are expected to be charged to user threads.
            core::hint::cold_path();
        }
    }
}

/// Drops `timer` in place.
///
/// # Safety
///
/// `timer` must point to a valid, initialized [`ContentionTimer`] whose `current_thread` is the
/// current thread and remains alive for the duration of this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_contention_timer_destroy(timer: *mut ContentionTimer<'_>) {
    // SAFETY: Caller guarantees `timer` is valid to drop in place.
    unsafe {
        core::ptr::drop_in_place(timer);
    }
}

/// Drops `timer` in place.
///
/// # Safety
///
/// `timer` must point to a valid, initialized [`PageFaultTimer`] whose `current_thread` is the
/// current thread and remains alive for the duration of this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_page_fault_timer_destroy(timer: *mut PageFaultTimer<'_>) {
    // SAFETY: Caller guarantees `timer` is valid to drop in place.
    unsafe {
        core::ptr::drop_in_place(timer);
    }
}

/// Task runtime timers unit tests.
#[cfg(ktest)]
#[unittest::suite(name = "task_runtime_timers")]
mod tests {
    use core::mem::ManuallyDrop;

    use unittest::expect_true;

    use super::{
        ContentionTimer, PageFaultTimer, rust_contention_timer_destroy,
        rust_page_fault_timer_destroy,
    };
    use crate::kernel::thread::{ThreadPtr, current_get};
    use crate::platform_rs::timer::timer_current_mono_ticks;

    /// Verifies that runtime timers safely handle kernel-only threads without a `ThreadDispatcher`.
    #[test]
    fn kernel_thread_timers_test() {
        // SAFETY: `current_get()` returns the non-null current kernel thread, which remains alive
        // for the duration of this test.
        let current = unsafe { &*current_get() };
        // SAFETY: `current` is the current thread.
        expect_true!(unsafe { ThreadPtr::from(current).user_thread_raw() }.is_null());

        let start = timer_current_mono_ticks();
        // SAFETY: `current` is the current thread and the timers are dropped on it.
        unsafe {
            let _contention = ContentionTimer::new(current, start);
            let _page_fault = PageFaultTimer::new(current, start);

            let mut contention_ffi = ManuallyDrop::new(ContentionTimer::new(current, start));
            rust_contention_timer_destroy(&raw mut *contention_ffi);

            let mut page_fault_ffi = ManuallyDrop::new(PageFaultTimer::new(current, start));
            rust_page_fault_timer_destroy(&raw mut *page_fault_ffi);
        }
    }
}
