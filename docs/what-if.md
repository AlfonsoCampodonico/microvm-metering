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
a wide one means it does. A per-VM idle sampler in the agent, recording idle
stretches on each interval, is planned to turn the range into one number.

## How it is computed

- A **run** is one sandbox's consecutive `running` intervals with known
  vCPUs. Intervals split only by an agent restart are merged, so a split
  does not hide idle time. A real pause or snapshot ends the run, so time
  already paused is never counted again.
- **Pause** saves the run's compute cost; **snapshot** also saves its memory
  cost. Snapshot storage is not priced here.
- Savings are the run's priced cost scaled by the saved share of its wall
  time, so the price model's rates, rounding and discounts carry over.
- Not modelled: resume latency, guest warm-up after a resume, and pod
  overhead.
