// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Warm trace processor sessions: a capture loaded once, then queried many
//! times.
//!
//! Built on `trace_processor_shell`'s own `server unix` sessions (Perfetto
//! v59+): named, daemonized, and reaped by the trace processor after 30 idle
//! minutes, so zpo keeps no pool of its own. The session name is derived from
//! the trace path, so every caller (`zpo ui`, the agent, other zpo processes)
//! shares one session per capture.
//!
//! Loading a capture takes a few seconds and a session holds roughly 2.7x the
//! trace size in memory (measured: 626 MB for a 233 MB capture).

use super::client::Client;
use crate::proc::Runner;
use anyhow::{Context, bail};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// How long an unused session lives.
pub const IDLE_TIMEOUT: &str = "30m";
/// The first trace processor release with `server unix` and `query --remote`.
pub const MIN_VERSION: u32 = 59;
/// How long stopping a session may take when nothing else says.
const KILL_TIMEOUT: Duration = Duration::from_secs(20);

/// Locks `m`. A thread that panicked while holding one of these locks
/// leaves a usable map or set behind, so poisoning is ignored.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Starts, finds and stops warm sessions.
pub struct Sessions {
    runner: Arc<dyn Runner>,
    tp: PathBuf,
    version: Mutex<HashMap<PathBuf, Option<u32>>>,
    started: Mutex<HashSet<String>>,
    /// The loads in flight and whether new ones are refused. One lock holds
    /// both, so a load is either counted before the refusal or refused.
    loads: Mutex<Loads>,
    /// Signalled when a load ends, for [`Sessions::stop_started`].
    load_ended: Condvar,
    chunk_rows: usize,
}

#[derive(Default)]
struct Loads {
    /// How many `server unix` commands are running: captures being loaded.
    loading: usize,
    /// Set by [`Sessions::refuse_loads`]: no session is started any more.
    stopping: bool,
}

/// A capture being loaded, counted in [`Loads::loading`] until dropped.
struct Loading<'a>(&'a Sessions);

impl Drop for Loading<'_> {
    fn drop(&mut self) {
        lock(&self.0.loads).loading -= 1;
        self.0.load_ended.notify_all();
    }
}

impl Sessions {
    /// Sessions of the trace processor at `tp`.
    pub fn new(runner: Arc<dyn Runner>, tp: PathBuf) -> Self {
        Sessions {
            runner,
            tp,
            version: Mutex::new(HashMap::new()),
            started: Mutex::new(HashSet::new()),
            loads: Mutex::new(Loads::default()),
            load_ended: Condvar::new(),
            chunk_rows: super::client::CHUNK_ROWS,
        }
    }

    /// Uses smaller result chunks for every client (tests).
    pub fn with_chunk_rows(mut self, n: usize) -> Self {
        self.chunk_rows = n;
        self
    }

    /// The trace processor binary.
    pub fn tp_bin(&self) -> &Path {
        &self.tp
    }

    fn run(&self, args: &[&str], timeout: Duration) -> std::io::Result<crate::proc::Output> {
        let mut v = vec![self.tp.display().to_string()];
        v.extend(args.iter().map(|s| s.to_string()));
        self.runner.run(&v, timeout)
    }

    /// The trace processor's major version (59 for v59.1), or None if unknown.
    pub fn major_version(&self) -> Option<u32> {
        let mut cache = lock(&self.version);
        if let Some(v) = cache.get(&self.tp) {
            return *v;
        }
        let v = self.run(&["--version"], Duration::from_secs(20)).ok().and_then(|o| {
            let re =
                regex_lite::Regex::new(r"Perfetto v(\d+)").expect("the pattern is a valid regex");
            re.captures(&o.stdout).and_then(|c| c[1].parse().ok())
        });
        if v.is_some() {
            cache.insert(self.tp.clone(), v);
        }
        v
    }

    /// Whether this trace processor supports warm sessions.
    pub fn supported(&self) -> bool {
        self.major_version().is_some_and(|v| v >= MIN_VERSION)
    }

    /// Whether a warm session with this name answers a query.
    pub fn alive(&self, name: &str) -> bool {
        self.run(
            &["query", "--remote", name, "--no-agent", "--quiet", "SELECT 1"],
            Duration::from_secs(20),
        )
        .is_ok_and(|o| o.success())
    }

    /// The name of a warm session for `trace`, starting one if needed.
    pub fn ensure(&self, trace: &Path, log: &dyn Fn(&str)) -> anyhow::Result<String> {
        let refused = || anyhow::anyhow!("zpo is stopping, so {} was not loaded", trace.display());
        // Checked first: no trace processor is run for a load that would be
        // refused, and no session is handed out that is about to be stopped.
        if self.stopping() {
            return Err(refused());
        }
        let ver = self.major_version();
        if !ver.is_some_and(|v| v >= MIN_VERSION) {
            if ver.is_none() && !self.tp.exists() {
                bail!(
                    "no trace processor at {}; rebuild zpo (`fx build --host //zircon/skills/zpo`), \
                     which installs it next to the binary, or set $ZPO_TRACE_PROCESSOR",
                    self.tp.display()
                );
            }
            bail!(
                "zpo needs trace processor v{MIN_VERSION} or newer ({} reports {}); update the Fuchsia checkout",
                self.tp.display(),
                ver.map_or_else(|| "no version".to_string(), |v| format!("v{v}"))
            );
        }
        let name = name_for(trace);
        if self.alive(&name) {
            return Ok(name);
        }
        // Checked again, and counted under the same lock: `stop_started`
        // either sees this load or this load is refused.
        let Some(loading) = self.begin_load() else {
            return Err(refused());
        };
        let base = trace.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
        log(&format!("loading {base} into warm session {name}"));
        let trace_s = trace.display().to_string();
        let out = self
            .run(
                &[
                    "server",
                    "unix",
                    "--name",
                    &name,
                    "--daemonize",
                    "--idle-timeout",
                    IDLE_TIMEOUT,
                    "--quiet",
                    &trace_s,
                ],
                Duration::from_secs(600),
            )
            .with_context(|| format!("could not run {}", self.tp.display()))?;
        // Another zpo process may have started the same session first, in which
        // case ours fails to bind the name but the session is alive and usable.
        if !self.alive(&name) {
            let msg = out.combined();
            let msg = msg.trim();
            let tail: String =
                msg.chars().rev().take(300).collect::<Vec<_>>().into_iter().rev().collect();
            bail!("the trace processor could not load {}: {}", trace.display(), tail);
        }
        // Only a session this process started is its own to stop: the one
        // that won the race belongs to the process that started it.
        if out.success() {
            lock(&self.started).insert(name.clone());
        }
        drop(loading);
        // `stop_started` ran while the capture loaded and may have given up
        // waiting for it, so stop the session here.
        if self.stopping() {
            if out.success() {
                self.kill(&name);
            }
            return Err(refused());
        }
        Ok(name)
    }

    /// A client for a session.
    pub fn client(&self, name: &str) -> Client {
        Client::new(self.runner.clone(), self.tp.clone(), name.to_string())
            .with_chunk_rows(self.chunk_rows)
    }

    /// Loads `trace` (or reuses its session) and returns a client for it.
    pub fn open(&self, trace: &Path, log: &dyn Fn(&str)) -> anyhow::Result<Client> {
        let name = self.ensure(trace, log)?;
        Ok(self.client(&name))
    }

    /// Stops a session.
    pub fn kill(&self, name: &str) {
        self.kill_within(name, KILL_TIMEOUT);
    }

    fn kill_within(&self, name: &str, timeout: Duration) {
        let _ = self.run(&["server", "kill", name], timeout);
        lock(&self.started).remove(name);
    }

    /// Stops the sessions this process started (the idle timeout covers crashes).
    pub fn kill_started(&self) {
        let names: Vec<String> = lock(&self.started).iter().cloned().collect();
        for n in names {
            self.kill(&n);
        }
    }

    /// Starts no session from now on: [`Sessions::ensure`] fails, also for a
    /// session that is already up. The loads in flight go on, and each stops
    /// its own session when it ends. For a process that is about to exit and
    /// still has work to wind down before [`Sessions::stop_started`].
    pub fn refuse_loads(&self) {
        lock(&self.loads).stopping = true;
    }

    fn stopping(&self) -> bool {
        lock(&self.loads).stopping
    }

    /// Counts a load that starts now, unless loads are refused.
    fn begin_load(&self) -> Option<Loading<'_>> {
        let mut loads = lock(&self.loads);
        if loads.stopping {
            return None;
        }
        loads.loading += 1;
        Some(Loading(self))
    }

    /// Stops the sessions this process started, for a process that is about
    /// to exit, and starts no more from now on.
    ///
    /// A capture can still be loading: its session only counts as started
    /// once `server unix` returns, and that command cannot be interrupted.
    /// So this first waits up to `load_wait` for the loads in flight, then
    /// stops every session at the same time, each within `kill_wait`. A load
    /// that takes longer leaves its session behind when the process exits
    /// (the idle timeout ends it).
    pub fn stop_started(&self, load_wait: Duration, kill_wait: Duration) {
        let mut loads = lock(&self.loads);
        loads.stopping = true;
        // Woken by each load that ends, and by the timeout.
        let (loads, _) = self
            .load_ended
            .wait_timeout_while(loads, load_wait, |l| l.loading > 0)
            .unwrap_or_else(PoisonError::into_inner);
        drop(loads);
        let names = self.started();
        std::thread::scope(|scope| {
            for name in &names {
                scope.spawn(move || self.kill_within(name, kill_wait));
            }
        });
    }

    /// The sessions this process started.
    pub fn started(&self) -> Vec<String> {
        let mut v: Vec<String> = lock(&self.started).iter().cloned().collect();
        v.sort();
        v
    }
}

/// The session name for a trace: `zpo-` and 12 hex digits of the SHA-256 of
/// its real path, size and modification time. Every zpo process finds the same
/// session for the same file, and a file re-recorded at the same path gets a
/// new session instead of the old trace still loaded in memory.
pub fn name_for(trace: &Path) -> String {
    let real = std::fs::canonicalize(trace).unwrap_or_else(|_| absolute(trace));
    let mut key = real.to_string_lossy().into_owned();
    if let Ok(m) = std::fs::metadata(&real) {
        let mtime = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        key.push_str(&format!("\0{}\0{mtime}", m.len()));
    }
    let digest = Sha256::digest(key.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("zpo-{}", &hex[..12])
}

fn absolute(p: &Path) -> PathBuf {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tp::fake_tp::FakeTp;
    use std::time::Instant;

    fn sessions(fake: &Arc<FakeTp>) -> Sessions {
        Sessions::new(fake.clone(), PathBuf::from("/fake/tp"))
    }

    #[test]
    fn starts_once_then_reuses() {
        let fake = FakeTp::new("Perfetto v59.1-1e9c61e98");
        let s = sessions(&fake);
        let t = Path::new("/traces/stress-1.fxt");
        let name = s.ensure(t, &|_| {}).unwrap();
        assert_eq!(name, name_for(t));
        assert_eq!(s.ensure(t, &|_| {}).unwrap(), name);
        let starts = fake.starts();
        assert_eq!(starts.len(), 1);
        assert!(starts[0].iter().any(|a| a == "--daemonize"));
        assert!(starts[0].iter().any(|a| a == IDLE_TIMEOUT));
    }

    #[test]
    fn restarts_after_the_session_died() {
        let fake = FakeTp::new("Perfetto v59.1-1e9c61e98");
        let s = sessions(&fake);
        let t = Path::new("/traces/idle-1.fxt");
        let name = s.ensure(t, &|_| {}).unwrap();
        fake.reap(&name);
        assert_eq!(s.ensure(t, &|_| {}).unwrap(), name);
        assert_eq!(fake.starts().len(), 2);
    }

    #[test]
    fn kill_started_stops_only_ours() {
        let fake = FakeTp::new("Perfetto v59.1-1e9c61e98");
        let s = sessions(&fake);
        let ours = s.ensure(Path::new("/traces/a.fxt"), &|_| {}).unwrap();
        fake.add_foreign("someone-elses");
        assert_eq!(s.started(), [ours]);
        s.kill_started();
        assert_eq!(fake.live(), ["someone-elses"]);
        assert!(s.started().is_empty());
    }

    #[test]
    fn old_trace_processor_is_an_error() {
        let fake = FakeTp::new("Perfetto v58.3-11fbaed83");
        let s = sessions(&fake);
        let e = s.ensure(Path::new("/traces/a.fxt"), &|_| {}).unwrap_err();
        assert!(e.to_string().contains("v59"), "{e}");
        assert!(fake.starts().is_empty());
    }

    #[test]
    fn unparseable_version_is_not_cached() {
        let fake = FakeTp::new("");
        let s = sessions(&fake);
        assert_eq!(s.major_version(), None);
        fake.set_version("Perfetto v59.1");
        assert_eq!(s.major_version(), Some(59));
    }

    #[test]
    fn session_name_is_stable() {
        // A path that does not exist hashes the path alone:
        // hashlib.sha256(b"/traces/stress-1.fxt").hexdigest()[:12]
        assert_eq!(name_for(Path::new("/traces/stress-1.fxt")), "zpo-5c65f4b7ec5a");
    }

    #[test]
    fn rerecorded_trace_gets_a_new_session() {
        let d = tempfile::tempdir().unwrap();
        let t = d.path().join("idle-1.fxt");
        std::fs::write(&t, b"first").unwrap();
        let first = name_for(&t);
        assert_eq!(name_for(&t), first);
        std::fs::write(&t, b"second capture").unwrap();
        assert_ne!(name_for(&t), first);
    }

    #[test]
    fn losing_the_start_race_reuses_the_live_session() {
        let fake = FakeTp::new("Perfetto v59.1-1e9c61e98");
        fake.lose_races();
        let s = sessions(&fake);
        let t = Path::new("/traces/stress-1.fxt");
        let name = s.ensure(t, &|_| {}).unwrap();
        assert_eq!(name, name_for(t));
        // The winner's session is not ours to stop.
        assert!(s.started().is_empty());
        s.stop_started(Duration::from_secs(5), Duration::from_secs(5));
        assert_eq!(fake.live(), [name]);
    }

    #[test]
    fn stopping_stops_every_session_we_started_and_starts_no_more() {
        let fake = FakeTp::new("Perfetto v59.1-1e9c61e98");
        let s = sessions(&fake);
        let a = s.ensure(Path::new("/traces/a.fxt"), &|_| {}).unwrap();
        let b = s.ensure(Path::new("/traces/b.fxt"), &|_| {}).unwrap();
        fake.add_foreign("someone-elses");
        assert_eq!(fake.live().len(), 3);
        s.stop_started(Duration::from_secs(5), Duration::from_secs(5));
        assert_eq!(fake.live(), ["someone-elses"]);
        assert!(s.started().is_empty());
        let e = s.ensure(Path::new("/traces/c.fxt"), &|_| {}).unwrap_err().to_string();
        assert!(e.contains("zpo is stopping"), "{e}");
        assert_eq!(fake.starts().len(), 2);
        assert!(!fake.live().contains(&a) && !fake.live().contains(&b));
    }

    #[test]
    fn refused_loads_run_no_trace_processor() {
        let fake = FakeTp::new("Perfetto v59.1-1e9c61e98");
        let s = sessions(&fake);
        let t = Path::new("/traces/a.fxt");
        let name = s.ensure(t, &|_| {}).unwrap();
        s.refuse_loads();
        let runs = fake.runs();
        // Neither a new capture nor the one whose session is still up.
        for trace in [Path::new("/traces/b.fxt"), t] {
            let e = s.ensure(trace, &|_| {}).unwrap_err().to_string();
            assert!(e.contains("zpo is stopping"), "{e}");
        }
        // Not even to ask for the version or whether the session answers.
        assert_eq!(fake.runs(), runs);
        // Refusing stops nothing; `stop_started` does.
        assert_eq!(fake.live(), [name.as_str()]);
        assert_eq!(s.started(), [name.as_str()]);
        s.stop_started(Duration::from_secs(5), Duration::from_secs(5));
        assert!(fake.live().is_empty());
    }

    #[test]
    fn a_load_in_flight_when_loads_are_refused_stops_its_own_session() {
        let fake = FakeTp::new("Perfetto v59.1-1e9c61e98");
        let s = sessions(&fake);
        std::thread::scope(|scope| {
            let _release = fake.hold_loads();
            let load = scope.spawn(|| s.ensure(Path::new("/traces/slow.fxt"), &|_| {}));
            fake.wait_for_starts(1);
            s.refuse_loads();
            fake.finish_loads();
            let e = load.join().unwrap().unwrap_err().to_string();
            assert!(e.contains("zpo is stopping"), "{e}");
        });
        assert!(fake.live().is_empty());
        assert!(s.started().is_empty());
    }

    #[test]
    fn stopping_waits_for_a_capture_that_is_still_loading() {
        let fake = FakeTp::new("Perfetto v59.1-1e9c61e98");
        let s = sessions(&fake);
        let t = Path::new("/traces/slow.fxt");
        // Far longer than the test may take: only the end of the load, not
        // the timeout, can end the wait in time.
        let load_wait = Duration::from_secs(3600);
        std::thread::scope(|scope| {
            let _release = fake.hold_loads();
            let load = scope.spawn(|| s.ensure(t, &|_| {}));
            fake.wait_for_starts(1);
            let t0 = Instant::now();
            let stop = scope.spawn(|| s.stop_started(load_wait, Duration::from_secs(5)));
            // The stop is waiting: the load has not finished.
            std::thread::sleep(Duration::from_millis(50));
            assert!(!stop.is_finished());
            fake.finish_loads();
            stop.join().unwrap();
            assert!(t0.elapsed() < Duration::from_secs(600), "{:?}", t0.elapsed());
            let e = load.join().unwrap().unwrap_err().to_string();
            assert!(e.contains("zpo is stopping"), "{e}");
        });
        // The session came up after all, and was stopped.
        assert!(fake.live().is_empty());
        assert!(s.started().is_empty());
    }

    #[test]
    fn a_load_that_outlasts_the_wait_is_stopped_when_it_ends() {
        let fake = FakeTp::new("Perfetto v59.1-1e9c61e98");
        let s = sessions(&fake);
        let t = Path::new("/traces/very-slow.fxt");
        std::thread::scope(|scope| {
            let _release = fake.hold_loads();
            let load = scope.spawn(|| s.ensure(t, &|_| {}));
            fake.wait_for_starts(1);
            let t0 = Instant::now();
            s.stop_started(Duration::from_millis(50), Duration::from_secs(5));
            assert!(t0.elapsed() < Duration::from_secs(60), "{:?}", t0.elapsed());
            // Should this process still be there when the load ends, the load
            // stops its own session.
            fake.finish_loads();
            let e = load.join().unwrap().unwrap_err().to_string();
            assert!(e.contains("zpo is stopping"), "{e}");
        });
        assert!(fake.live().is_empty());
    }
}
