//! What a pause (or snapshot) timeout would have saved: "pause any sandbox
//! after 30 s idle".
//!
//! An interval records how much CPU a sandbox used, not when, so the time it
//! sat idle can be totalled but not placed. The estimate is a range:
//!
//! - **High**: each run's idle time, `wall × (1 − active_ratio)`, came in one
//!   stretch. The timeout is paid once, the rest is saved.
//! - **Low**: only runs that were nearly idle throughout (active ratio under
//!   `idle_below`, 5% by default) would have been paused; busier runs save
//!   nothing.
//!
//! A *run* is a sandbox's consecutive `running` intervals (split only by
//! agent restarts and the like), merged so a split does not hide idle time.
//! A real pause or snapshot ends a run, so what is already paused is never
//! counted again.
//!
//! Pausing saves the run's compute cost; a snapshot also saves its memory
//! cost (storage for the snapshot is not priced here). Savings are the
//! interval's priced cost scaled by the saved share of its wall time, so
//! discounts and billing rules carry over. Resume latency, warm-up after
//! resume and pod overhead are not modelled.

use std::str::FromStr;

use crate::{CostRecord, SandboxState, UsageInterval};

/// What the timeout does to an idle sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Stop vCPUs, keep memory: saves compute.
    Pause,
    /// Write memory to disk and free it: saves compute and memory.
    Snapshot,
}

/// A what-if policy, e.g. `pause=30s`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Policy {
    pub action: Action,
    /// Idle time before the action, in seconds.
    pub after_secs: f64,
    /// Active ratio under which a run counts as idle throughout (low end).
    pub idle_below: f64,
}

impl FromStr for Policy {
    type Err = String;

    /// `pause=30s`, `snapshot=5m`. Units: ms, s, m, h.
    fn from_str(s: &str) -> Result<Self, String> {
        let (action, after) = s
            .split_once('=')
            .ok_or_else(|| format!("{s:?}: expected pause=<duration> or snapshot=<duration>"))?;
        let action = match action.trim() {
            "pause" => Action::Pause,
            "snapshot" => Action::Snapshot,
            other => return Err(format!("unknown action {other:?}; use pause or snapshot")),
        };
        Ok(Policy {
            action,
            after_secs: parse_secs(after.trim())?,
            idle_below: 0.05,
        })
    }
}

fn parse_secs(s: &str) -> Result<f64, String> {
    let split = s.trim_end_matches(char::is_alphabetic).len();
    let (num, unit) = s.split_at(split);
    let n: f64 = num
        .parse()
        .map_err(|_| format!("bad duration {s:?}; e.g. 30s, 5m"))?;
    let mult = match unit {
        "ms" => 0.001,
        "s" | "" => 1.0,
        "m" => 60.0,
        "h" => 3600.0,
        _ => return Err(format!("bad duration unit in {s:?}; use ms, s, m or h")),
    };
    if !n.is_finite() || n < 0.0 {
        return Err(format!("bad duration {s:?}"));
    }
    Ok(n * mult)
}

/// The estimate for one run.
#[derive(Debug, Clone, PartialEq)]
pub struct RunEstimate {
    /// Index into the input of the run's first interval (for grouping).
    pub first: usize,
    pub sandbox_id: String,
    pub wall_secs: f64,
    pub active_ratio: f64,
    /// Seconds the policy would have saved, low and high end.
    pub saved_secs: (f64, f64),
    /// Cost it would have saved, low and high end.
    pub saved: (f64, f64),
}

/// Estimate `policy` over `intervals` priced as `costs` (same order).
/// Returns one estimate per run of running intervals with known vCPUs.
pub fn estimate(
    intervals: &[UsageInterval],
    costs: &[CostRecord],
    policy: &Policy,
) -> Vec<RunEstimate> {
    // Runs: per sandbox, in time order, adjacent running intervals.
    let mut order: Vec<usize> = (0..intervals.len()).collect();
    order.sort_by(|&a, &b| {
        let (x, y) = (&intervals[a], &intervals[b]);
        (&x.sandbox_id, x.start_ms).cmp(&(&y.sandbox_id, y.start_ms))
    });
    let mut out = Vec::new();
    let mut run: Vec<usize> = Vec::new();
    let flush = |run: &mut Vec<usize>, out: &mut Vec<RunEstimate>| {
        if let Some(e) = estimate_run(intervals, costs, run, policy) {
            out.push(e);
        }
        run.clear();
    };
    for &i in &order {
        let iv = &intervals[i];
        let joins = run.last().is_some_and(|&p| {
            let prev = &intervals[p];
            prev.sandbox_id == iv.sandbox_id && iv.start_ms <= prev.end_ms + 1_000
        });
        if !joins {
            flush(&mut run, &mut out);
        }
        if iv.state == SandboxState::Running && iv.resources.vcpu_alloc > 0 {
            run.push(i);
        } else {
            // A pause, snapshot or unknown allocation ends the run.
            flush(&mut run, &mut out);
        }
    }
    flush(&mut run, &mut out);
    out
}

fn estimate_run(
    intervals: &[UsageInterval],
    costs: &[CostRecord],
    run: &[usize],
    p: &Policy,
) -> Option<RunEstimate> {
    let &first = run.first()?;
    let (mut wall, mut alloc_usec, mut used_usec, mut saveable) = (0.0, 0.0, 0.0, 0.0);
    for &i in run {
        let iv = &intervals[i];
        let d = iv.duration_secs();
        wall += d;
        alloc_usec += iv.resources.vcpu_alloc as f64 * d * 1e6;
        used_usec += iv.resources.cpu_usage_usec as f64;
        let c = &costs[i];
        saveable += match p.action {
            Action::Pause => c.compute,
            Action::Snapshot => c.compute + c.memory,
        };
    }
    if wall <= 0.0 {
        return None;
    }
    let active = if alloc_usec > 0.0 {
        (used_usec / alloc_usec).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let idle = wall * (1.0 - active);
    let high = (idle - p.after_secs).max(0.0);
    let low = if active < p.idle_below { high } else { 0.0 };
    let per_sec = saveable / wall;
    Some(RunEstimate {
        first,
        sandbox_id: intervals[first].sandbox_id.clone(),
        wall_secs: wall,
        active_ratio: active,
        saved_secs: (low, high),
        saved: (low * per_sec, high * per_sec),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Identity, RateCard, Resources};

    fn iv(id: &str, state: SandboxState, start_s: u64, end_s: u64, cpu_s: f64) -> UsageInterval {
        UsageInterval {
            interval_id: format!("{id}-{start_s}"),
            sandbox_id: id.into(),
            node: "n".into(),
            runtime: "firecracker".into(),
            state,
            start_ms: start_s * 1000,
            end_ms: end_s * 1000,
            identity: Identity::default(),
            resources: Resources {
                vcpu_alloc: 1,
                cpu_usage_usec: (cpu_s * 1e6) as u64,
                mem_alloc_bytes: 1 << 30,
                ..Default::default()
            },
            flags: vec![],
        }
    }

    fn price(ivs: &[UsageInterval]) -> Vec<CostRecord> {
        let r = RateCard {
            node_type: "t".into(),
            vcpu_second: 1.0,
            gib_second: 0.5,
            gb_month_stored: 0.0,
            gb_egress: 0.0,
            snapshot_gb_month: None,
        };
        ivs.iter().map(|i| CostRecord::price(i, &r)).collect()
    }

    fn pause30() -> Policy {
        "pause=30s".parse().unwrap()
    }

    #[test]
    fn parses_policies() {
        let p: Policy = "snapshot=5m".parse().unwrap();
        assert_eq!((p.action, p.after_secs), (Action::Snapshot, 300.0));
        assert_eq!("pause=1500ms".parse::<Policy>().unwrap().after_secs, 1.5);
        assert!("sleep=30s".parse::<Policy>().is_err());
        assert!("pause".parse::<Policy>().is_err());
        assert!("pause=30y".parse::<Policy>().is_err());
    }

    #[test]
    fn idle_run_saves_everything_after_the_timeout() {
        // 100 s, 1 CPU-second used: 99% idle.
        let ivs = vec![iv("a", SandboxState::Running, 0, 100, 1.0)];
        let e = &estimate(&ivs, &price(&ivs), &pause30())[0];
        assert!((e.saved_secs.0 - 69.0).abs() < 1e-9);
        assert_eq!(e.saved_secs.0, e.saved_secs.1);
        assert!((e.saved.1 - 69.0).abs() < 1e-9); // $1 per vCPU-second
    }

    #[test]
    fn busy_run_has_a_wide_range() {
        // 100 s at 50%: 50 s idle somewhere.
        let ivs = vec![iv("a", SandboxState::Running, 0, 100, 50.0)];
        let e = &estimate(&ivs, &price(&ivs), &pause30())[0];
        assert_eq!(e.saved_secs, (0.0, 20.0));
    }

    #[test]
    fn short_runs_save_nothing() {
        let ivs = vec![iv("a", SandboxState::Running, 0, 20, 0.0)];
        let e = &estimate(&ivs, &price(&ivs), &pause30())[0];
        assert_eq!(e.saved, (0.0, 0.0));
    }

    #[test]
    fn restart_splits_are_merged_and_real_pauses_split() {
        let ivs = vec![
            iv("a", SandboxState::Running, 0, 20, 0.0),
            iv("a", SandboxState::Running, 20, 40, 0.0), // agent restart split
            iv("a", SandboxState::Paused, 40, 100, 0.0),
            iv("a", SandboxState::Running, 100, 120, 0.0),
            iv("b", SandboxState::Running, 0, 40, 0.0),
        ];
        let est = estimate(&ivs, &price(&ivs), &pause30());
        let secs: Vec<(String, f64, f64)> = est
            .iter()
            .map(|e| (e.sandbox_id.clone(), e.wall_secs, e.saved_secs.1))
            .collect();
        assert_eq!(
            secs,
            vec![
                ("a".into(), 40.0, 10.0),
                ("a".into(), 20.0, 0.0),
                ("b".into(), 40.0, 10.0),
            ]
        );
    }

    #[test]
    fn snapshot_also_saves_memory() {
        let ivs = vec![iv("a", SandboxState::Running, 0, 100, 0.0)];
        let costs = price(&ivs);
        let p = estimate(&ivs, &costs, &pause30())[0].saved.1;
        let s = estimate(&ivs, &costs, &"snapshot=30s".parse().unwrap())[0]
            .saved
            .1;
        assert!((p - 70.0).abs() < 1e-9);
        assert!((s - 70.0 * 1.5).abs() < 1e-9);
    }
}
