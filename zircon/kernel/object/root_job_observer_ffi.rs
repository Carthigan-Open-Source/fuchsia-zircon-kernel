// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::process_dispatcher::ProcessDispatcher;
use super::root_job_observer::RootJobObserver;

/// Notifies Rust that a critical process is dying.
///
/// TODO(adanis): Remove once remaining C++ callers (`process_dispatcher.cc`) are ported to Rust.
// SAFETY: `rust_root_job_observer_set_critical_process_dying` is a unique global symbol matching
// the `extern "C"` declaration in `//zircon/kernel/object/include/object/root_job_observer.h`.
#[unsafe(no_mangle)]
pub extern "C" fn rust_root_job_observer_set_critical_process_dying() {
    RootJobObserver::set_critical_process_dying();
}

/// Records the dead process causing root job kill.
///
/// TODO(adanis): Remove once remaining C++ callers (`job_dispatcher.cc`, `process_dispatcher.cc`)
/// are ported to Rust.
// SAFETY: `rust_root_job_observer_critical_process_kill` is a unique global symbol matching the
// `extern "C"` declaration in `//zircon/kernel/object/include/object/root_job_observer.h`.
#[unsafe(no_mangle)]
pub extern "C" fn rust_root_job_observer_critical_process_kill(dead_process: &ProcessDispatcher) {
    RootJobObserver::critical_process_kill(dead_process);
}
