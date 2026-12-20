# What a pause policy would save

`mvmeter idle --what-if` estimates what pausing (or snapshotting) idle
sandboxes after a timeout would have saved, from the ledger you already
have:

```bash
mvmeter --ledger /var/lib/mvmeter/intervals.db --rates prices.json \
  --since 24h idle --by session --what-if pause=30s
```

```
GROUP                    SANDBOXES  ACTIVE    IDLE COST       PAUSES      SAVED LOW     SAVED HIGH        TOTAL
sess-9k2                         2      9%    $0.006925          0-1      $0.000000      $0.005777    $0.013367
(unattributed)                   1      5%    $0.000661          0-1      $0.000000      $0.000313    $0.000774
sess-x7                          1     83%    $0.000093          0-0      $0.000000      $0.000000    $0.000682
TOTAL                                         $0.007679                   $0.000000      $0.006090    $0.014823

Pausing after 30s idle would have saved $0.000000 to $0.006090 (0.0% to 41.1% of total).
Low: only runs under 5% CPU count as idle. High: each run's idle time came in one stretch.
```

Policies are `pause=<after>` or `snapshot=<after>`, with `ms`, `s`, `m` or
`h`. `IDLE COST` is today's idle share of compute (the ceiling for any
policy); `PAUSES` is how many runs the policy would have acted on, low to
high.

## Why a range

An interval records how much CPU a sandbox used between two lifecycle
events, not when it used it. Ten minutes at 10% could be one minute of work
and nine idle, or a little work every few seconds and never 30 s of quiet.
So the estimate brackets the answer:

- **High.** Each run's idle time, `wall × (1 − active_ratio)`, came in one
  stretch: the timeout is paid once and the rest is saved.
- **Low.** Only runs that were nearly idle throughout save anything:
  CPU under `--idle-below` percent of their vCPUs (5 by default).

A narrow range means the answer barely depends on when the idle time fell;
a wide one means it does.

## One number, from the idle sampler

When the agent runs its idle sampler (on by default, `--idle-sample 1s`;
see [collectors.md](collectors.md#idle-sampler)), each running interval
records how long each idle stretch lasted. A run whose intervals all have
stretches is **measured**: every stretch saves what is left of it after the
timeout, low and high are the same, and the summary gives one figure:

```
Pausing after 30s idle would have saved $0.007888 (26.8% of total).
Measured from the agent's idle samples (2 runs).
```

Two sandboxes with the same 10% CPU can come out very differently: one idle
for a single 5-minute stretch saves most of it; one idle in 20-second gaps
saves nothing at `pause=30s`.

When only some runs were sampled (an older agent, the sampler off, a run
spanning an agent outage), the measured runs count exactly in both columns
and the rest are estimated:

```
Pausing after 30s idle would have saved $0.007888 to $0.020416 (17.9% to 46.3% of total).
2 of 3 runs measured from the agent's idle samples; the rest are estimated:
```

For measured runs the idle threshold is the agent's `--idle-below` at
sample time; the CLI's `--idle-below` only shapes the estimate. A timeout
shorter than the recorded `min_ms` (normally one tick) also falls back to
the estimate.

## How it is computed

- A **run** is one sandbox's consecutive `running` intervals with known
  vCPUs. Intervals split only by an agent restart are merged, so a split
  does not hide idle time. A real pause or snapshot ends the run, so time
  already paused is never counted again.
- **Pause** saves the run's compute cost; **snapshot** also saves its memory
  cost, minus storing the snapshot for the time it would have been held, at
  the price model's snapshot rate ([snapshots.md](snapshots.md#pricing)). The
  snapshot is sized at the run's memory peak, or its whole allocation when
  the peak is unknown. A saving never goes below zero.
- Savings are the run's priced cost scaled by the saved share of its wall
  time, so the price model's rates, rounding and discounts carry over.
- Not modelled: resume latency, guest warm-up after a resume, and pod
  overhead.
