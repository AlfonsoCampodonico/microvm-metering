# Token cost

An agent session pays for two things: the sandbox it runs in and the model
calls it makes. mvmeter meters the first itself. For the second it reads the
OpenTelemetry GenAI spans that agent frameworks and model SDKs already emit,
prices them per model, and joins them to sandbox usage by session id.

Worked example: [examples/agent-session](examples/agent-session/README.md).

## Input

`--spans PATH` takes OTLP/JSON trace data (`ExportTraceServiceRequest`):
one request per line, as the OpenTelemetry Collector's `file` exporter
writes it, or whole documents back to back. Repeat `--spans` for several
files; `-` reads stdin. Spans seen twice (same trace and span id) count once.

A Collector config that writes GenAI spans to a file:

```yaml
exporters:
  file/genai:
    path: /var/lib/mvmeter/spans.jsonl
processors:
  filter/genai:
    error_mode: ignore
    traces:
      span:
        # keep only spans that report token usage, or carry the session
        - 'attributes["gen_ai.usage.input_tokens"] == nil and attributes["gen_ai.usage.output_tokens"] == nil and attributes["session.id"] == nil'
service:
  pipelines:
    traces/genai:
      receivers: [otlp]
      processors: [filter/genai]
      exporters: [file/genai]
```

If you filter, keep the spans that carry the session id (often the agent's
root span), or set the session on every model call or on the resource.

## Which spans count

A span counts as one model call when it has `gen_ai.usage.input_tokens` or
`gen_ai.usage.output_tokens` (or the older `gen_ai.usage.prompt_tokens` /
`completion_tokens`). From it mvmeter takes:

| Field | Attribute |
|---|---|
| input tokens | `gen_ai.usage.input_tokens`, includes cached tokens |
| output tokens | `gen_ai.usage.output_tokens` |
| cache reads | `gen_ai.usage.cache_read.input_tokens` |
| cache writes | `gen_ai.usage.cache_creation.input_tokens` |
| model | `gen_ai.response.model`, else `gen_ai.request.model` |
| provider | `gen_ai.provider.name`, else `gen_ai.system` |
| time | span end (`--since` applies to it) |

Some frameworks also put the summed usage of a run on the parent
`invoke_agent` span. A usage span with another usage span anywhere below it
in the same input is skipped, so tokens are counted once. The summary line
on stderr says how many were skipped.

## Identity and the join

The session id is the first of these found on the span, then on its
ancestors, then on the resource (closest level wins):

- `--session-attrs`, default `mvmeter.session,session.id,gen_ai.conversation.id`
- `--tenant-attrs`, default `mvmeter.tenant,tenant.id`
- task: `mvmeter.task`

Use the same session id the orchestrator stamps on the sandbox (the
identity sidecar's `session`, or the `mvmeter.io/session` pod annotation on
Kata). A model call with no tenant or task borrows them from the ledger's
intervals for its session. Calls with no session show as `(unattributed)`.

## Prices

Add `tokens` to the price model. Prices are per million tokens; the first
entry that matches wins. `model` matches exactly, or as a prefix when it ends
in `*`; `"*"` matches everything. `provider` narrows a match. Cache prices
default to the input price.

```json
"tokens": [
  { "model": "example-large*", "input_per_mtok": 3.0, "output_per_mtok": 15.0,
    "cache_read_per_mtok": 0.3, "cache_write_per_mtok": 3.75 },
  { "model": "*", "provider": "example-ai", "input_per_mtok": 1.0, "output_per_mtok": 5.0 }
]
```

Plain input is `input_tokens - cache reads - cache writes`. Calls whose model
matches no price are counted at $0, and stderr names the models. Token prices
are list prices: `adjustments` apply to sandbox usage only.

## Commands

```bash
mvmeter --spans spans.jsonl cost --by session   # also tenant, task
mvmeter --spans spans.jsonl tokens              # by model; --by tenant|session|task
```

`cost` adds CALLS, TOKENS, TOKEN COST and TOTAL columns; SANDBOX is the cost
it showed before. `tokens` runs without a ledger; with one, it fills in
tenant and task from it.

## Metrics and CloudEvents

`--spans` also works with `export` and `serve`.

**Metrics.** Three more counter families, only when `--spans` is given. They
carry the `--labels` grouping labels plus `model`. Of the grouping labels
only `tenant`, `session` and `task` have values on token series; `node`,
`state` and the rest are empty.

| Prometheus | OpenTelemetry | Unit | Extra labels |
| --- | --- | --- | --- |
| `mvmeter_token_cost_total` | `mvmeter.token.cost` | currency | `currency`, `type` (input, cache_read, cache_write, output) |
| `mvmeter_tokens_total` | `mvmeter.token.usage` | tokens | `type`; `input` excludes cache reads and writes |
| `mvmeter_model_calls_total` | `mvmeter.model.calls` | calls | |

Sandbox plus model cost for a tenant:

```promql
sum by (tenant) (rate(mvmeter_cost_total[1h]))
  + sum by (tenant) (rate(mvmeter_token_cost_total[1h]))
```

**`serve`** follows each span file as it grows (JSON lines only, whole lines
only, so a half-written line waits for the next scrape). A file that shrinks
or is replaced is read from the top. The calls of a trace are counted once
its root span arrives, since the root span often carries the session id, or
once no span of that trace has arrived for `--trace-idle` (default `2m`). A
call that arrives after its trace was counted still counts. Tenant and task
come from the ledger intervals seen so far for the session, so a call whose
session has no interval in the ledger yet stays under `tenant=""`.

**CloudEvents.** `export --format cloudevents` (or `--events-endpoint`)
sends one event per model call after the interval events:

```json
{
  "specversion": "1.0",
  "type": "mvmeter.model.usage.v1",
  "source": "mvmeter/tokens",
  "id": "<trace_id>/<span_id>",
  "subject": "acme",
  "time": "2026-12-20T14:50:00.000Z",
  "data": {
    "identity": { "tenant": "acme", "session": "sess-agent-42", "task": "fix-issue-1187" },
    "provider": "example-ai", "model": "example-large",
    "tokens": { "input": 24000, "uncached_input": 2000, "cache_read": 16000, "cache_write": 6000, "output": 1200 },
    "cost": { "currency": "USD", "priced": true, "input": 0.006, "cache_read": 0.0048,
              "cache_write": 0.0225, "output": 0.018, "total": 0.0513 }
  }
}
```

`--subject` picks tenant, session or task as for intervals; `sandbox` and
`node` give `unattributed`. With `--events-checkpoint`, intervals resume
from the checkpoint but every token event in the span files (within
`--since`) is sent each run, and receivers deduplicate on `source` and `id`.
In that mode tenant and task are not filled in from the ledger.

Not yet: an OTLP/HTTP receiver, so spans don't have to go through a file.
