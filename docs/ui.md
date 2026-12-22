# Cost page

`mvmeter serve` has a small read-only web page for whoever runs the sandboxes:

```bash
mvmeter --ledger /var/lib/mvmeter/intervals.db --rates prices.json serve
# open http://127.0.0.1:9464
```

It shows, for the chosen period:

- total cost, and the part of it that is idle compute
- what pausing or snapshotting idle sandboxes after a timeout would have saved
- the same per tenant, and per session when you open a tenant

It refreshes once a minute while it is visible. The choices are in the URL, so
a view can be bookmarked. There is nothing to install and it loads nothing from
the internet.

On a remote host, forward the port: `ssh -L 9464:127.0.0.1:9464 <host>`. On
Kubernetes, see [kubernetes.md](kubernetes.md#cost-page).

## Who can see it

The page lists **every tenant** and has **no login**. So:

| `serve` flags | Page |
| --- | --- |
| `--listen` on a loopback address (the default) | on `--listen`, at `/` |
| `--listen` elsewhere, e.g. `0.0.0.0:9464` | off, also with `--tls-client-ca` or `--fleet-api` |
| `--ui-listen 127.0.0.1:9465` | on that address only, over plain HTTP |
| `--ui-listen` on any other address | on that address, with the `--tls-*` flags if given. `serve` warns unless `--tls-client-ca` is set |
| `--no-ui` | off |

"Loopback" covers everyone with a shell or a process on the host, not just you.

On a loopback address the page only answers to `localhost`, `*.localhost` and
loopback IPs, so a web site you visit can't read it by pointing its own name at
`127.0.0.1`. A reverse proxy in front, to add a login for instance, has to send
`Host: localhost`.

## What the figures are

The same as the CLI's, from the same ledger and price model:

```bash
mvmeter --rates prices.json --since 24h idle --by tenant --what-if pause=30s
```

- A period covers the intervals that **ended** in it, at their full length. A
  running sandbox shows up when it changes state, or every `--rollover` (1 hour).
- **Idle compute** is the share of compute cost for vCPU time that was
  allocated and not used. It is part of the cost, not on top of it.
- **Would save** is a range when the ledger can't say when the idle time fell,
  and one figure when it was sampled ([what-if.md](what-if.md)). Runs under 5%
  CPU count as idle for the low end.
- Without `--rates` the prices are only examples, and the page says so.
- Model token cost (`--spans`) is left out; use `mvmeter cost --spans`.
- It shows the 200 costliest tenants and the 50 costliest sessions of each. The
  others are summed in a last row, so the table still adds up.

One node's `serve` shows that node. For all of them, run it on the fleet store
([fleet.md](fleet.md)):

```bash
mvmeter --ledger /var/lib/mvmeter/fleet.db --rates prices.json serve
```

In the Helm chart that is `fleet.ui.enabled`.

That is each sandbox's own cost. Shared cost such as warm pools and idle nodes
is only in `mvmeter fleet cost`.

The figures are computed from the ledger when the page asks for them, one
sandbox at a time, on a thread of their own: scrapes are not held up. On a
200,000-interval SQLite ledger that took about 0.7 s for the whole ledger and
16 MB of memory in total. A JSON-lines ledger is read into memory whole.
