//! Idle stretches: when, within a running interval, the sandbox sat idle.
//!
//! An interval's CPU counter says how much a sandbox used, not when. The
//! agent's idle sampler (`mvmeter-agent --idle-sample`) reads the sandbox's
//! `cpu.stat` every tick and calls a tick idle when the CPU used in it was
//! under a threshold share of the vCPUs. Consecutive idle ticks make a
//! stretch, and the interval records the stretch lengths. With them, "pause
//! after 30 s idle" has one answer: each stretch saves whatever is left of it
//! after the timeout.

use serde::{Deserialize, Serialize};

/// Idle stretches of one running interval, in time order.
///
/// The first stretch may have begun at the interval's start
/// (`starts_idle`) and the last may run to its end (`ends_idle`); those two
/// are always kept, so stretches can be joined across intervals that an
/// agent restart split. Interior stretches shorter than `min_ms` are left
/// out: they cannot matter to a timeout of `min_ms` or more.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdleStretches {
    /// Sampling period, milliseconds. Stretch ends are this precise.
    pub sample_ms: u64,
    /// A tick is idle when its CPU use was under this many thousandths of
    /// the sandbox's vCPUs (50 = 5%).
    pub below_permille: u32,
    /// Interior stretches shorter than this were not recorded.
    pub min_ms: u64,
    /// Stretch lengths, milliseconds.
    pub stretches_ms: Vec<u64>,
    /// The first stretch began at the interval's start.
    #[serde(default, skip_serializing_if = "is_false")]
    pub starts_idle: bool,
    /// The last stretch ran to the interval's end.
    #[serde(default, skip_serializing_if = "is_false")]
    pub ends_idle: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl IdleStretches {
    /// Total recorded idle time, milliseconds (short interior stretches
    /// left out).
    pub fn idle_ms(&self) -> u64 {
        self.stretches_ms.iter().sum()
    }
}

/// Builds [`IdleStretches`] from cumulative CPU readings. Used by the agent;
/// kept here so the rule that turns samples into stretches lives next to
/// the type.
#[derive(Debug, Clone)]
pub struct IdleTracker {
    vcpus: u32,
    below_permille: u32,
    sample_ms: u64,
    min_ms: u64,
    max_stretches: usize,
    start_ms: u64,
    last_ms: u64,
    last_usec: u64,
    /// Start of the stretch in progress.
    current: Option<u64>,
    out: IdleStretches,
}

/// Default cap on recorded stretches per interval.
pub const MAX_STRETCHES: usize = 512;

impl IdleTracker {
    /// Start tracking an interval opened at `start_ms` with the sandbox's
    /// cumulative CPU counter at `usec`. `None` if `vcpus` is unknown (0),
    /// since then "idle" has no meaning.
    pub fn new(
        vcpus: u32,
        below_permille: u32,
        sample_ms: u64,
        start_ms: u64,
        usec: u64,
    ) -> Option<Self> {
        (vcpus > 0 && sample_ms > 0).then(|| IdleTracker {
            vcpus,
            below_permille,
            sample_ms,
            min_ms: sample_ms,
            max_stretches: MAX_STRETCHES,
            start_ms,
            last_ms: start_ms,
            last_usec: usec,
            current: None,
            out: IdleStretches {
                sample_ms,
                below_permille,
                min_ms: sample_ms,
                ..Default::default()
            },
        })
    }

    /// Leave out interior stretches shorter than `ms` (default: one tick).
    pub fn with_min_ms(mut self, ms: u64) -> Self {
        self.min_ms = ms.max(self.sample_ms);
        self.out.min_ms = self.min_ms;
        self
    }

    /// Keep at most `n` stretches; past that, the shortest interior ones are
    /// dropped and `min_ms` raised to match.
    pub fn with_max_stretches(mut self, n: usize) -> Self {
        self.max_stretches = n.max(2);
        self
    }

    /// Feed a reading: the cumulative CPU counter `usec` at `now_ms`.
    pub fn sample(&mut self, now_ms: u64, usec: u64) {
        if now_ms <= self.last_ms {
            return;
        }
        let dt_ms = now_ms - self.last_ms;
        let used = usec.saturating_sub(self.last_usec);
        // used / (vcpus × dt) < below / 1000, in integers.
        let idle = (used as u128) * 1000
            < (self.below_permille as u128) * (self.vcpus as u128) * (dt_ms as u128) * 1000;
        match (idle, self.current) {
            (true, None) => self.current = Some(self.last_ms),
            (false, Some(s)) => {
                self.push(s, self.last_ms, false);
                self.current = None;
            }
            _ => {}
        }
        self.last_ms = now_ms;
        self.last_usec = usec;
    }

    /// Close the interval at `end_ms` with the final reading `usec`.
    pub fn finish(mut self, end_ms: u64, usec: u64) -> IdleStretches {
        self.sample(end_ms, usec);
        if let Some(s) = self.current.take() {
            let end = self.last_ms;
            self.out.ends_idle = true;
            self.push(s, end, true);
        }
        self.out
    }

    /// Record a stretch; `trailing` is the one that ran to the end.
    fn push(&mut self, from: u64, to: u64, trailing: bool) {
        let len = to.saturating_sub(from);
        if from == self.start_ms {
            self.out.starts_idle = true;
        } else if len < self.min_ms && !trailing {
            return;
        }
        self.out.stretches_ms.push(len);
        if self.out.stretches_ms.len() > self.max_stretches {
            self.shed();
        }
    }

    /// Drop the shortest interior stretch (never a boundary one) and raise
    /// `min_ms` past it, so what is kept stays exact for longer timeouts.
    fn shed(&mut self) {
        let lead = self.out.starts_idle;
        let trail = self.out.ends_idle;
        let v = &mut self.out.stretches_ms;
        let n = v.len();
        let interior = |i: usize| !(lead && i == 0) && !(trail && i + 1 == n);
        let Some(len) = (0..n).filter(|&i| interior(i)).map(|i| v[i]).min() else {
            return;
        };
        self.min_ms = self.min_ms.max(len + 1);
        self.out.min_ms = self.min_ms;
        let min = self.min_ms;
        let mut i = 0;
        v.retain(|&l| {
            let keep = !interior(i) || l >= min;
            i += 1;
            keep
        });
    }
}

/// Idle time a timeout of `after_ms` would have cut, given stretches that
/// may continue across consecutive intervals: `parts` in time order, each
/// joined to the next when one ends idle and the next starts idle.
/// Returns `None` if a timeout this short could hit stretches that were not
/// recorded (`after_ms < min_ms`).
pub fn saved_ms<'a>(
    parts: impl IntoIterator<Item = &'a IdleStretches>,
    after_ms: u64,
) -> Option<u64> {
    let mut saved = 0u64;
    let mut carry: Option<u64> = None;
    for p in parts {
        if after_ms < p.min_ms {
            return None;
        }
        let n = p.stretches_ms.len();
        for (i, &len) in p.stretches_ms.iter().enumerate() {
            let len = match carry.take() {
                Some(c) if i == 0 && p.starts_idle => c + len,
                Some(c) => {
                    saved += c.saturating_sub(after_ms);
                    len
                }
                None => len,
            };
            if i + 1 == n && p.ends_idle {
                carry = Some(len);
            } else {
                saved += len.saturating_sub(after_ms);
            }
        }
        if n == 0 {
            if let Some(c) = carry.take() {
                saved += c.saturating_sub(after_ms);
            }
        }
    }
    if let Some(c) = carry {
        saved += c.saturating_sub(after_ms);
    }
    Some(saved)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1 vCPU, 5% threshold, 1 s ticks. `busy` lists, per tick, whether the
    /// sandbox used a full CPU in it.
    fn run(busy: &[bool], ends: bool) -> IdleStretches {
        let mut t = IdleTracker::new(1, 50, 1000, 0, 0).unwrap();
        let mut usec = 0;
        let n = busy.len() - ends as usize;
        for (i, &b) in busy[..n].iter().enumerate() {
            usec += if b { 1_000_000 } else { 10_000 };
            t.sample((i as u64 + 1) * 1000, usec);
        }
        let last = if ends {
            usec += if busy[n] { 1_000_000 } else { 10_000 };
            usec
        } else {
            usec
        };
        t.finish(busy.len() as u64 * 1000, last)
    }

    #[test]
    fn records_stretches_and_boundaries() {
        // idle idle busy idle×3 busy idle idle
        let s = run(
            &[false, false, true, false, false, false, true, false, false],
            true,
        );
        assert_eq!(s.stretches_ms, vec![2000, 3000, 2000]);
        assert!(s.starts_idle && s.ends_idle);
        assert_eq!(s.idle_ms(), 7000);
    }

    #[test]
    fn busy_edges_are_not_open() {
        let s = run(&[true, false, false, true], true);
        assert_eq!(s.stretches_ms, vec![2000]);
        assert!(!s.starts_idle && !s.ends_idle);
    }

    #[test]
    fn threshold_scales_with_vcpus() {
        // 2 vCPUs, 5%: under 0.1 CPU-second per second is idle.
        let mut t = IdleTracker::new(2, 50, 1000, 0, 0).unwrap();
        t.sample(1000, 90_000); // 4.5%: idle
        t.sample(2000, 90_000 + 150_000); // 7.5%: busy
        let s = t.finish(2000, 240_000);
        assert_eq!(s.stretches_ms, vec![1000]);
        assert!(s.starts_idle && !s.ends_idle);
    }

    #[test]
    fn unknown_vcpus_has_no_tracker() {
        assert!(IdleTracker::new(0, 50, 1000, 0, 0).is_none());
    }

    #[test]
    fn short_interior_stretches_are_dropped() {
        let mut t = IdleTracker::new(1, 50, 1000, 0, 0)
            .unwrap()
            .with_min_ms(3000);
        let mut usec = 0;
        // busy, idle, busy, idle×3, busy
        for (i, b) in [true, false, true, false, false, false, true]
            .iter()
            .enumerate()
        {
            usec += if *b { 1_000_000 } else { 0 };
            t.sample((i as u64 + 1) * 1000, usec);
        }
        let s = t.finish(7000, usec);
        assert_eq!(s.stretches_ms, vec![3000]);
        assert_eq!(s.min_ms, 3000);
    }

    #[test]
    fn cap_sheds_the_shortest_and_raises_the_minimum() {
        let mut t = IdleTracker::new(1, 50, 1000, 0, 0)
            .unwrap()
            .with_max_stretches(3);
        let (mut now, mut usec) = (0u64, 0u64);
        // Busy first, then idle runs of 1, 4, 2, 5 s separated by busy ticks.
        let mut tick = |idle: bool| {
            now += 1000;
            usec += if idle { 0 } else { 1_000_000 };
            t.sample(now, usec);
        };
        tick(false);
        for len in [1, 4, 2, 5] {
            for _ in 0..len {
                tick(true);
            }
            tick(false);
        }
        let s = t.finish(now, usec);
        assert_eq!(s.stretches_ms, vec![4000, 2000, 5000]);
        assert_eq!(s.min_ms, 1001);
    }

    #[test]
    fn saved_joins_across_intervals() {
        let a = IdleStretches {
            sample_ms: 1000,
            min_ms: 1000,
            stretches_ms: vec![40_000, 20_000],
            ends_idle: true,
            ..Default::default()
        };
        let b = IdleStretches {
            sample_ms: 1000,
            min_ms: 1000,
            stretches_ms: vec![20_000, 5_000],
            starts_idle: true,
            ..Default::default()
        };
        // 40 s → 10 saved; 20+20 joined → 10 saved; 5 s → 0.
        assert_eq!(saved_ms([&a, &b], 30_000), Some(20_000));
        // Not joined when b did not start idle.
        let b2 = IdleStretches {
            starts_idle: false,
            ..b.clone()
        };
        assert_eq!(saved_ms([&a, &b2], 30_000), Some(10_000));
        // An all-idle middle interval bridges.
        let mid = IdleStretches {
            sample_ms: 1000,
            min_ms: 1000,
            stretches_ms: vec![15_000],
            starts_idle: true,
            ends_idle: true,
            ..Default::default()
        };
        assert_eq!(saved_ms([&a, &mid, &b], 30_000), Some(10_000 + 25_000));
        // Timeout under the recorded minimum: not exact.
        assert_eq!(saved_ms([&a], 500), None);
    }
}
