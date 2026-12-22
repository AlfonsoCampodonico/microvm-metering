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
//! When every interval of a run carries idle stretches from the agent's
//! sampler ([`crate::idle`]), the run's saving is measured instead: each
//! stretch saves what is left of it after the timeout, and low = high.
//!
//! A *run* is a sandbox's consecutive `running` intervals (split only by
//! agent restarts and the like), merged so a split does not hide idle time.
//! A real pause or snapshot ends a run, so what is already paused is never
//! counted again.
//!
//! Pausing saves the run's compute cost; a snapshot also saves its memory
//! cost but pays for storing the snapshot while it is held (see
//! [`estimate_priced`]; sized at the run's memory peak, or its allocation
//! when the peak is unknown). Savings are the
//! interval's priced cost scaled by the saved share of its wall time, so
//! discounts and billing rules carry over. Resume latency, warm-up after
//! resume and pod overhead are not modelled.

use std::str::FromStr;

use crate::{idle, CostRecord, PriceModel, SandboxState, UsageInterval};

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
    /// Every interval of the run had idle stretches from the agent's
    /// sampler, so low and high are the same, measured figure.
    pub exact: bool,
}

/// Estimate `policy` over `intervals` priced as `costs` (same order).
/// Returns one estimate per run of running intervals with known vCPUs.
/// Snapshot storage is left unpriced; see [`estimate_priced`].
pub fn estimate(
    intervals: &[UsageInterval],
    costs: &[CostRecord],
    policy: &Policy,
) -> Vec<RunEstimate> {
    estimate_with(intervals, costs, policy, &|_| 0.0)
}

/// [`estimate`], with a `snapshot` policy paying for the snapshots it would
/// have taken at `model`'s snapshot storage rate (rate card and
/// adjustments of each interval).
pub fn estimate_priced(
    intervals: &[UsageInterval],
    costs: &[CostRecord],
    policy: &Policy,
    model: &PriceModel,
) -> Vec<RunEstimate> {
    let rate = |i: &UsageInterval| {
        let bytes = snapshot_size(i);
        model.card_for(&i.node).snapshot_cost(bytes, 1.0) * model.multiplier(i)
    };
    estimate_with(intervals, costs, policy, &rate)
}

/// What a snapshot of the running sandbox would hold on disk: the memory it
/// touched (its peak) when known, else all of its memory. Device state is
/// small next to it; disk diffs are not counted.
pub fn snapshot_size(i: &UsageInterval) -> u64 {
    let r = &i.resources;
    match r.mem_peak_bytes {
        0 => r.mem_alloc_bytes,
        p if r.mem_alloc_bytes > 0 => p.min(r.mem_alloc_bytes),
        p => p,
    }
}

/// `storage_per_sec(i)`: what holding a snapshot of interval `i`'s sandbox
/// costs per second.
fn estimate_with(
    intervals: &[UsageInterval],
    costs: &[CostRecord],
    policy: &Policy,
    storage_per_sec: &dyn Fn(&UsageInterval) -> f64,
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
        if let Some(e) = estimate_run(intervals, costs, run, policy, storage_per_sec) {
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
    storage_per_sec: &dyn Fn(&UsageInterval) -> f64,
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
            // Storage is paid only while snapshotted, i.e. for the saved
            // seconds, so it comes off the per-second saving.
            Action::Snapshot => c.compute + c.memory - storage_per_sec(iv) * d,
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
    let sampled: Option<Vec<_>> = run
        .iter()
        .map(|&i| intervals[i].resources.idle.as_ref())
        .collect();
    let after_ms = (p.after_secs * 1000.0).round() as u64;
    let exact = sampled.and_then(|parts| idle::saved_ms(parts, after_ms));
    let (low, high) = match exact {
        Some(ms) => {
            let s = (ms as f64 / 1000.0).min(wall);
            (s, s)
        }
        None => {
            let idle = wall * (1.0 - active);
            let high = (idle - p.after_secs).max(0.0);
            let low = if active < p.idle_below { high } else { 0.0 };
            (low, high)
        }
    };
    let per_sec = (saveable / wall).max(0.0);
    Some(RunEstimate {
        first,
        sandbox_id: intervals[first].sandbox_id.clone(),
        wall_secs: wall,
        active_ratio: active,
        saved_secs: (low, high),
        saved: (low * per_sec, high * per_sec),
        exact: exact.is_some(),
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
            run_start_ms: None,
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
            object_gb_month: None,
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
    fn snapshot_pays_for_storage_while_held() {
        let mut ivs = vec![iv("a", SandboxState::Running, 0, 100, 1.0)];
        ivs[0].resources.mem_peak_bytes = 500_000_000;
        let costs = price(&ivs);
        let snap: Policy = "snapshot=30s".parse().unwrap();
        let free = &estimate(&ivs, &costs, &snap)[0];
        // $1 vCPU-s + $0.5 GiB-s, 69 s saved.
        assert!((free.saved.1 - 69.0 * 1.5).abs() < 1e-9);

        // $0.1 per GB-second of snapshot: 0.5 GB costs $0.05 a second.
        let mut m = PriceModel::from(RateCard {
            node_type: "t".into(),
            vcpu_second: 1.0,
            gib_second: 0.5,
            gb_month_stored: 0.0,
            gb_egress: 0.0,
            snapshot_gb_month: Some(0.1 * 30.0 * 86_400.0),
            object_gb_month: None,
        });
        let e = &estimate_priced(&ivs, &costs, &snap, &m)[0];
        assert!((e.saved.1 - 69.0 * 1.45).abs() < 1e-9, "{e:?}");
        // Pausing stores nothing.
        let p = &estimate_priced(&ivs, &costs, &pause30(), &m)[0];
        assert!((p.saved.1 - 69.0).abs() < 1e-9);
        // Storage dearer than the memory it frees: no saving, never a loss.
        m.default.snapshot_gb_month = Some(1e9);
        assert_eq!(
            estimate_priced(&ivs, &costs, &snap, &m)[0].saved,
            (0.0, 0.0)
        );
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

    fn stretches(v: &[u64], starts: bool, ends: bool) -> Option<crate::IdleStretches> {
        Some(crate::IdleStretches {
            sample_ms: 1000,
            below_permille: 50,
            min_ms: 1000,
            stretches_ms: v.to_vec(),
            starts_idle: starts,
            ends_idle: ends,
        })
    }

    #[test]
    fn sampled_runs_are_exact() {
        // 100 s at 50%, but the idle half came as one 50 s stretch.
        let mut a = iv("a", SandboxState::Running, 0, 100, 50.0);
        a.resources.idle = stretches(&[50_000], false, false);
        // Same CPU, idle spread as ten 5 s stretches: nothing to save.
        let mut b = iv("b", SandboxState::Running, 0, 100, 50.0);
        b.resources.idle = stretches(&[5_000; 10], false, false);
        let ivs = vec![a, b];
        let est = estimate(&ivs, &price(&ivs), &pause30());
        assert!(est[0].exact && est[1].exact);
        assert_eq!(est[0].saved_secs, (20.0, 20.0));
        assert_eq!(est[1].saved_secs, (0.0, 0.0));
    }

    #[test]
    fn sampled_stretches_join_across_restart_splits() {
        let mut a = iv("a", SandboxState::Running, 0, 40, 0.0);
        a.resources.idle = stretches(&[20_000], false, true);
        let mut b = iv("a", SandboxState::Running, 40, 80, 0.0);
        b.resources.idle = stretches(&[25_000], true, false);
        let ivs = vec![a, b];
        let e = &estimate(&ivs, &price(&ivs), &pause30())[0];
        assert!(e.exact);
        assert_eq!(e.saved_secs, (15.0, 15.0));
    }

    #[test]
    fn a_run_with_an_unsampled_interval_falls_back_to_the_range() {
        let mut a = iv("a", SandboxState::Running, 0, 50, 25.0);
        a.resources.idle = stretches(&[25_000], false, false);
        let b = iv("a", SandboxState::Running, 50, 100, 25.0); // agent down
        let ivs = vec![a, b];
        let e = &estimate(&ivs, &price(&ivs), &pause30())[0];
        assert!(!e.exact);
        assert_eq!(e.saved_secs, (0.0, 20.0));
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
