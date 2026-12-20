# Example: one agent session, compute plus tokens

An agent works on a ticket for ten minutes in one Firecracker sandbox. It
calls a model four times, runs the tests once, and sits paused for four
minutes in the middle while it waits. What did that session cost?

The sandbox side comes from the agent's ledger. The model side comes from the
OpenTelemetry GenAI spans the agent already emits. mvmeter joins the two on
the session id and prices both with one price model.

| File | What it is |
|---|---|
| [`intervals.jsonl`](intervals.jsonl) | Ledger: `sess-agent-42` (running, paused, running) and a second session, `sess-agent-43`. |
| [`spans.jsonl`](spans.jsonl) | OTLP/JSON traces, one request per line, as the Collector's `file` exporter writes them. |
| [`price-model.json`](price-model.json) | Rate card plus `tokens` prices for two models. Prices are illustrative. |

What is in the spans:

- `sess-agent-42`: an `invoke_agent` root span with `session.id`, four
  `chat` spans under it and one `execute_tool` span. The framework also put
  the summed usage on the root span; mvmeter skips it so tokens count once.
- `sess-agent-43`: two `chat` spans that carry `gen_ai.conversation.id`
  instead. No tenant on the spans: it comes from the ledger's intervals for
  that session.
- One `chat` span from an eval job with no session at all. It still shows,
  as `(unattributed)`.

## Run it

```bash
cargo build
cd docs/examples/agent-session
M=../../../target/debug/mvmeter
$M --ledger intervals.jsonl --rates price-model.json --spans spans.jsonl cost --by session
```

```
mvmeter: spans.jsonl: 9 spans, 7 model calls (1 without a session, 1 parent totals skipped)
GROUP                    SANDBOXES  WALL SECS      SANDBOX   CALLS      TOKENS   TOKEN COST        TOTAL
sess-agent-42                    1      600.0    $0.015972       4      117600    $0.298650    $0.314622
(unattributed)                   0        0.0    $0.000000       1       12800    $0.048000    $0.048000
sess-agent-43                    1      300.0    $0.004710       2       16100    $0.012800    $0.017510
TOTAL                                            $0.020682                        $0.359450    $0.380132
```

`sess-agent-42` cost $0.3146: $0.0160 for the sandbox and $0.2987 for the
model. The sandbox line is 2 vCPUs for the 360 running seconds ($0.0084),
4 GiB for all 600 seconds including the pause ($0.0031), and 50 MB of egress
($0.0045). The token line is worked out call by call below.

By tenant, and by model:

```bash
$M --ledger intervals.jsonl --rates price-model.json --spans spans.jsonl cost --by tenant
$M --ledger intervals.jsonl --rates price-model.json --spans spans.jsonl tokens
```

```
GROUP                    SANDBOXES  WALL SECS      SANDBOX   CALLS      TOKENS   TOKEN COST        TOTAL
acme                             1      600.0    $0.015972       4      117600    $0.298650    $0.314622
(unattributed)                   0        0.0    $0.000000       1       12800    $0.048000    $0.048000
globex                           1      300.0    $0.004710       2       16100    $0.012800    $0.017510
TOTAL                                            $0.020682                        $0.359450    $0.380132

GROUP                          CALLS        INPUT   CACHE READ       OUTPUT         COST
example-large                      5       121000        68000         9400    $0.346650
example-small                      2        15000         5000         1100    $0.012800
TOTAL                              7       136000        73000        10500    $0.359450
```

## The token math for `sess-agent-42`

`example-large` is priced at $3 input, $15 output, $0.30 cache read and
$3.75 cache write per million tokens. `input_tokens` includes cached tokens
(as the GenAI conventions say), so plain input is what is left after the
cache reads and writes.

| Call | Input | Cache read | Cache write | Plain input | Output | Cost |
|---|---:|---:|---:|---:|---:|---:|
| 1 | 18,000 | 0 | 16,000 | 2,000 | 900 | $0.079500 |
| 2 | 24,000 | 16,000 | 6,000 | 2,000 | 1,200 | $0.051300 |
| 3 | 31,000 | 22,000 | 8,000 | 1,000 | 2,500 | $0.077100 |
| 4 | 36,000 | 30,000 | 5,000 | 1,000 | 4,000 | $0.090750 |
| | | | | | | **$0.298650** |

For this session the model was 95% of the bill and the sandbox 5%. Run
`mvmeter idle --by session` on the same ledger to see how much of that 5%
was spent idle.

`crates/mvmeter/tests/tokens.rs` runs these commands and checks the numbers.
