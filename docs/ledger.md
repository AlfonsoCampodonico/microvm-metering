# Ledger

The agent appends one usage interval per closed lifecycle span. The ledger
format follows the `--ledger` path, for both `mvmeter-agent` and `mvmeter`:

| Path | Format |
| --- | --- |
| `*.db`, `*.sqlite`, `*.sqlite3`, or an existing SQLite file | SQLite |
| anything else | JSON lines, one interval per line |
| `-` | JSON lines on stdout (agent) or stdin (CLI) |

The default, for both, is `/var/lib/mvmeter/intervals.db` (SQLite). Pass a
`.jsonl` path to keep JSON lines.

Cost records are never stored. They are derived from intervals and the price
model, so new prices need no migration.

## SQLite

```bash
sudo mvmeter-agent --ledger /var/lib/mvmeter/intervals.db ...
mvmeter --ledger /var/lib/mvmeter/intervals.db cost --by session --since 24h
```

One table, `intervals`, in WAL mode so the agent writes while `mvmeter`
reads. Each row keeps the interval as JSON in `body` (identical to a JSONL
line, so new fields need no migration) plus columns to query on:
`interval_id` (unique), `sandbox_id`, `node`, `runtime`, `state`, `start_ms`,
`end_ms`, `tenant`, `session`, `task`. Indexes cover `end_ms` (so `--since`
reads only the window), `(sandbox_id, start_ms)` and `session`.

- Writing an interval whose `interval_id` is already stored is a no-op, so
  replays and re-imports never double count.
- `seq` only grows, also when the newest rows are deleted. `mvmeter serve` remembers the last `seq` it read and asks
  only for newer rows on each scrape.
- A `meta` table holds a random `ledger_id`, created with the file. The
  fleet aggregator keys its cursors by it ([fleet.md](fleet.md)).
- `PRAGMA user_version` holds the schema version. A build refuses a ledger
  written by a newer schema instead of misreading it.
- `synchronous=NORMAL`: committed intervals survive a process crash; a power
  cut can lose the last few, like an unsynced JSONL append.

It is plain SQLite, so ad hoc questions work too:

```bash
sqlite3 /var/lib/mvmeter/intervals.db \
  "SELECT session, COUNT(*), SUM(end_ms - start_ms) / 1000.0
     FROM intervals GROUP BY session ORDER BY 3 DESC LIMIT 10"
```

### Moving from JSON lines

```bash
mvmeter --ledger /var/lib/mvmeter/intervals.db import /var/lib/mvmeter/intervals.jsonl
```

Safe to re-run: intervals already in the database are skipped. Lines that are
not intervals are reported and skipped, and the command then exits non-zero.

### Retention

The ledger keeps everything by default. To cap it:

```bash
mvmeter-agent --retain 90d ...                                    # hourly, in the agent
mvmeter --ledger /var/lib/mvmeter/intervals.db prune --older-than 90d   # once, by hand
```

Both delete whole sandboxes, and only once all of a sandbox's intervals are
that old, so billing minimums of the remaining ones don't move. Before turning
it on:

- Keep the period well above the longest time the fleet aggregator, or whatever
  reads `--events-checkpoint`, can be down. Rows deleted before they were read
  are gone.
- Run `serve` with `--state`, or its counters drop after a restart.

SQLite reuses the freed space, but the file does not shrink. JSON-lines ledgers
are not pruned; rotate them.

## How `serve` reads

`mvmeter serve` keeps running totals in memory. Each scrape reads only what
was added since the previous one (new rows for SQLite, new complete lines for
JSONL) and prices just those, so a scrape costs the same on a day-old ledger
as on a year-old one. On a 200,000-interval ledger, a scrape went from about
0.33 s (full re-read and re-price) to about 1 ms after the first.

If the ledger is replaced (a JSONL file truncated or rotated, a SQLite file
deleted and recreated), `serve` notices, drops its totals and recounts from
the top.

Restarting `serve` also recounts, unless it runs with `--state FILE` (or
`MVMETER_STATE`): the totals are then saved about once a minute together with
the `seq` they belong to, and a restart carries on from there. The file is only
used with the same ledger, price model and labels. After a change to any of
them `serve` says so and counts the ledger from the start, which no longer
includes what was pruned.
`--since` is still refused for `serve`, since a sliding window would make
counters go down.

`cost`, `idle`, `intervals` and `export` are one-shot and read the ledger
once (only the `--since` window, for SQLite).
