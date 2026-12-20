# The problem

Cost tools for Kubernetes (OpenCost, Kubecost) split shared node cost across
long-lived pods by sampling resource requests and usage. Sandbox fleets, where
every agent step, build or code execution gets its own microVM, break the
assumptions behind that model.

## Lifetimes are shorter than the scrape interval

A sandbox that lives 20 seconds can start and stop between two 30-second
Prometheus scrapes and never appear in any time series. Sampling-based tools
under-count exactly the workloads that dominate these fleets. Metering has to
be event-driven: record the interval when the lifecycle changes, not when a
scraper happens to look.

## The VM ID is the wrong key

Billing and chargeback happen per tenant, per session, per task. A single agent
session can span several microVMs: it is paused while waiting on a model,
snapshotted to free memory, restored on another host. Aggregating by VM ID
splits one logical unit of work into many unrelated lines.

## Idle time drives cost

Agents spend most of their wall time waiting on model calls. A running VM pays
for its allocated vCPUs and memory the whole time. Nobody reports how much of
a session was idle, or what a 30-second pause policy would have saved. The
`active_ratio` of an interval (CPU used / CPU allocated) makes this visible.

## Overhead has no owner

VMM process memory, warm pools of pre-booted VMs, snapshot storage and unused
node capacity are all paid for but never allocated. A credible meter needs
explicit, configurable policies for who pays for them.

## Compute is only half the bill

Token spend lives with the model provider. Answering "what did this task
cost?" means joining compute intervals with LLM usage, keyed by session.

## Prior art

| Project | Covers | Gap |
| --- | --- | --- |
| [OpenCost](https://www.opencost.io) / Kubecost | Pod and namespace cost on Kubernetes | Short lifetimes, VM overhead, sessions across VMs |
| Hosted sandbox platforms | Per-sandbox usage for their own billing | Self-hosted fleets; tenant and session attribution |
| [opsen](https://pypi.org/project/opsen/) | Per-agent cost tracking in Python | Host-level metering; runtime-agnostic |
| [OpenMeter](https://openmeter.io) | Usage metering and billing pipeline | A downstream consumer, not a competitor |
