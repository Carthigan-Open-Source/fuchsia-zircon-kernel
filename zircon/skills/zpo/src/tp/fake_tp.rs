// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A stand-in for `trace_processor_shell` in tests: it answers `--version`,
//! `query`, `server unix` and `server kill`, and keeps the set of live
//! sessions in memory.

use crate::proc::{Output, Runner};
use std::collections::HashSet;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Lets the held loads return when dropped (see [`FakeTp::hold_loads`]).
pub(crate) struct HeldLoads<'a>(&'a FakeTp);

impl Drop for HeldLoads<'_> {
    fn drop(&mut self) {
        self.0.finish_loads();
    }
}

/// Plays `trace_processor_shell`.
pub(crate) struct FakeTp {
    version: Mutex<String>,
    live: Mutex<HashSet<String>>,
    /// `server unix` fails to bind the name, as if another process got it
    /// first, but the session is up.
    lose_race: Mutex<bool>,
    /// While set, `server unix` does not return: the capture is still loading.
    loading: Mutex<bool>,
    loaded: Condvar,
    calls: Mutex<Vec<Vec<String>>>,
}

impl FakeTp {
    pub(crate) fn new(version: &str) -> Arc<Self> {
        Arc::new(FakeTp {
            version: Mutex::new(version.into()),
            live: Mutex::new(HashSet::new()),
            lose_race: Mutex::new(false),
            loading: Mutex::new(false),
            loaded: Condvar::new(),
            calls: Mutex::new(Vec::new()),
        })
    }

    /// What `--version` prints from now on.
    pub(crate) fn set_version(&self, version: &str) {
        *lock(&self.version) = version.into();
    }

    /// From now on another process wins every start: `server unix` fails,
    /// and the session is up.
    pub(crate) fn lose_races(&self) {
        *lock(&self.lose_race) = true;
    }

    /// Adds a live session that another process started.
    pub(crate) fn add_foreign(&self, name: &str) {
        lock(&self.live).insert(name.into());
    }

    /// Ends a session, as its idle timeout does.
    pub(crate) fn reap(&self, name: &str) {
        lock(&self.live).remove(name);
    }

    /// The live sessions, sorted.
    pub(crate) fn live(&self) -> Vec<String> {
        let mut v: Vec<String> = lock(&self.live).iter().cloned().collect();
        v.sort();
        v
    }

    /// From now on `server unix` does not return until [`Self::finish_loads`]
    /// or until the returned guard is dropped.
    ///
    /// Keep the guard inside the `std::thread::scope` closure whose threads
    /// load: a failed assertion then releases them while it unwinds, and the
    /// test fails. Without it the scope would wait forever for a held load.
    #[must_use]
    pub(crate) fn hold_loads(&self) -> HeldLoads<'_> {
        *lock(&self.loading) = true;
        HeldLoads(self)
    }

    /// Lets the held `server unix` calls return.
    pub(crate) fn finish_loads(&self) {
        *lock(&self.loading) = false;
        self.loaded.notify_all();
    }

    /// How many times the trace processor was run, for any command.
    pub(crate) fn runs(&self) -> usize {
        lock(&self.calls).len()
    }

    /// Waits until `n` sessions were asked for, counting those still held.
    pub(crate) fn wait_for_starts(&self, n: usize) {
        let t0 = Instant::now();
        while self.starts().len() < n {
            assert!(t0.elapsed() < Duration::from_secs(60), "no start within 60 s");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// The `server unix` calls so far, including those still held.
    pub(crate) fn starts(&self) -> Vec<Vec<String>> {
        lock(&self.calls).iter().filter(|c| c[0] == "server" && c[1] == "unix").cloned().collect()
    }
}

impl Runner for FakeTp {
    fn run(&self, args: &[String], _timeout: Duration) -> std::io::Result<Output> {
        let a: Vec<String> = args[1..].to_vec();
        lock(&self.calls).push(a.clone());
        let ok = Output { code: Some(0), ..Default::default() };
        let fail = Output { code: Some(1), stderr: "no such session".into(), ..Default::default() };
        Ok(match (a[0].as_str(), a.get(1).map(String::as_str)) {
            ("--version", _) => {
                Output { code: Some(0), stdout: lock(&self.version).clone(), ..Default::default() }
            }
            ("query", _) => {
                if lock(&self.live).contains(&a[2]) {
                    ok
                } else {
                    fail
                }
            }
            ("server", Some("unix")) => {
                let mut loading = lock(&self.loading);
                while *loading {
                    loading = self.loaded.wait(loading).unwrap_or_else(PoisonError::into_inner);
                }
                drop(loading);
                let i = a.iter().position(|x| x == "--name").unwrap();
                lock(&self.live).insert(a[i + 1].clone());
                if *lock(&self.lose_race) {
                    Output { code: Some(1), stderr: "name in use".into(), ..Default::default() }
                } else {
                    ok
                }
            }
            ("server", Some("kill")) => {
                lock(&self.live).remove(&a[2]);
                ok
            }
            _ => fail,
        })
    }
}
