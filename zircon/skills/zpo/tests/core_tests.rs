// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Core tests (stats, .profiles edits, deadline parameters) on hand-built data.

use zpo::model::{SchedSlice, SchedulingParams};
use zpo::profiles_file::{read_role, set_role};
use zpo::stats;

/// A sched slice whose parameters are given as the trace's `sched.priority`.
fn sl(ts: i64, dur: i64, cpu: i64, sched_priority: i64) -> SchedSlice {
    SchedSlice {
        ts,
        dur,
        cpu,
        scheduling_params: SchedulingParams::from_sched_priority(sched_priority),
    }
}

#[test]
fn deadline_params_unpack() {
    assert_eq!(sl(0, 1, 0, -150085).deadline_params(), Some((150_000, 850_000)));
    assert_eq!(sl(0, 1, 0, 12).deadline_params(), None);
}

#[test]
fn quantiles() {
    let xs: Vec<f64> = (1..=100).map(|x| x as f64).collect();
    assert!((stats::quantile(&xs, 0.5) - 50.5).abs() < 1e-9);
    assert!((stats::quantile(&xs, 0.99) - 99.01).abs() < 1e-9);
}

#[test]
fn improved_regressed() {
    let base: Vec<f64> = (0..200).map(|i| (100 + i % 7) as f64).collect();
    let better: Vec<f64> = (0..200).map(|i| (60 + i % 7) as f64).collect();
    assert!(stats::improved(&base, &better, 0.9, 0.05));
    assert!(!stats::regressed(&base, &better, 0.9, 0.05));
    assert!(stats::regressed(&better, &base, 0.9, 0.05));
    assert!(!stats::improved(&base, &base, 0.9, 0.05));
}

#[test]
fn compensated_sum_is_exact_where_naive_sums_drift() {
    assert_eq!(stats::compensated_sum(&[0.1; 10]), 1.0);
    assert_eq!(stats::compensated_sum(&[1e100, 1.0, -1e100]), 1.0);
}

const PROFILES: &str = r#"{
  "scope": "board",
  "profiles": {
    // keep me
    "a.role": { "capacity": "100us", "period": "1ms", "affinity": [2, 3] },
    "b.role": { "priority": 20, "affinity": [7] }
  },
  "memory": { "x": { "priority": 24 } },
}
"#;

#[test]
fn update_keeps_comment() {
    let (new, act) = set_role(PROFILES, "a.role", 150, 850, &[2, 3, 4], "").unwrap();
    assert_eq!(act, "updated");
    assert!(new.contains("// keep me"));
    assert!(new.contains(
        r#""a.role": { "capacity": "150us", "period": "850us", "affinity": [2, 3, 4] },"#
    ));
    assert_eq!(read_role(&new, "a.role").unwrap().capacity.as_deref(), Some("150us"));
}

#[test]
fn add_appends_with_comma() {
    let (new, act) = set_role(PROFILES, "c.role", 10, 100, &[0], "").unwrap();
    assert_eq!(act, "added");
    assert!(new.contains(r#""b.role": { "priority": 20, "affinity": [7] },"#));
    assert!(
        new.contains(r#""c.role": { "capacity": "10us", "period": "100us", "affinity": [0] },"#)
    );
    // Still parses as JSON once comments and trailing commas are stripped.
    let j = regex_lite::Regex::new(r"//.*").unwrap().replace_all(&new, "").into_owned();
    let j = regex_lite::Regex::new(r",(\s*[}\]])").unwrap().replace_all(&j, "$1").into_owned();
    let d: serde_json::Value = serde_json::from_str(&j).unwrap();
    assert!(d["profiles"].get("c.role").is_some());
}
