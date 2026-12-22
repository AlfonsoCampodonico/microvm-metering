"use strict";
// Tenant and session names may come from the tenants themselves: they only
// ever go in as text (textContent), never as HTML.

const $ = (id) => document.getElementById(id);
const form = $("controls");
const FIELDS = ["since", "action", "after"];
const REFRESH_MS = 60_000;

/** Tenants whose sessions are shown; survives a refresh. */
const expanded = new Set();
let current;
let money = String;

function el(tag, props = {}, ...children) {
  const e = Object.assign(document.createElement(tag), props);
  e.append(...children);
  return e;
}

function moneyFormat(currency) {
  const make = (o) => {
    try {
      return new Intl.NumberFormat(undefined, { style: "currency", currency, ...o });
    } catch {
      // Not an ISO code: show the number and the name.
      const f = new Intl.NumberFormat(undefined, o);
      return { format: (v) => `${f.format(v)} ${currency}` };
    }
  };
  const cents = make({ minimumFractionDigits: 2, maximumFractionDigits: 2 });
  const small = make({ minimumSignificantDigits: 2, maximumSignificantDigits: 2 });
  return (v) => (v !== 0 && Math.abs(v) < 0.995 ? small : cents).format(v);
}

const pct = (part, whole) => {
  if (!(whole > 0)) return "0%";
  const p = (part / whole) * 100;
  return p > 0 && p < 0.1 ? "<0.1%" : `${p.toFixed(p < 10 ? 1 : 0)}%`;
};

function range([low, high], f) {
  const [a, b] = [f(low), f(high)];
  return a === b ? a : `${a} – ${b}`;
}

function duration(secs) {
  if (secs < 60) return `${Math.round(secs)} s`;
  if (secs < 3600) return `${Math.round(secs / 60)} min`;
  const h = secs / 3600;
  const digits = h < 100 ? 1 : 0;
  return `${h.toLocaleString(undefined, { minimumFractionDigits: digits, maximumFractionDigits: digits })} h`;
}

const count = (n, one, many = `${one}s`) => `${n.toLocaleString()} ${n === 1 ? one : many}`;
const chosen = (name) => form.elements[name].selectedOptions[0].textContent;

function bar(row, max) {
  const b = el("div", { className: "bar", title: `${pct(row.idle, row.cost)} of this cost is idle compute` });
  for (const [cls, v] of [["idle", row.idle], ["busy", row.cost - row.idle]]) {
    if (!(v > 0)) continue;
    const part = el("i", { className: cls });
    part.style.width = `${(v / max) * 100}%`;
    b.append(part);
  }
  return b;
}

function cells(row, max) {
  const n = (text) => el("td", { className: "n", textContent: text });
  return [
    n(money(row.cost)),
    el("td", {}, bar(row, max)),
    n(money(row.idle)),
    n(range(row.saved, money)),
    // The row that sums up what was left out has no usage.
    n(row.sandboxes === undefined ? "" : row.sandboxes.toLocaleString()),
    n(row.wall_secs === undefined ? "" : duration(row.wall_secs)),
    n(row.active === undefined ? "" : row.active === null ? "–" : pct(row.active, 1)),
  ];
}

const label = (name, missing) =>
  name === null ? el("span", { className: "none", textContent: missing }) : name;

function sessionRows(tenant, max) {
  const { top, rest } = tenant.sessions;
  const rows = top.map((s) =>
    el("tr", { className: "session" },
      el("th", { scope: "row" }, label(s.name, "no session")), ...cells(s, max)));
  if (rest) {
    rows.push(el("tr", { className: "session" },
      el("th", { scope: "row" }, label(null, `${count(rest.count, "more session")}`)), ...cells(rest, max)));
  }
  return rows;
}

function drawRows(data) {
  const { top, rest } = data.tenants;
  const max = Math.max(...top.map((t) => t.cost), rest ? rest.cost : 0) || 1;
  const body = $("rows");
  const focused = document.activeElement?.dataset?.row;
  const out = [];
  top.forEach((t, i) => {
    const toggle = el("button", { type: "button", className: "toggle" }, label(t.name, "no tenant"));
    toggle.dataset.row = String(i);
    toggle.setAttribute("aria-expanded", String(expanded.has(t.name)));
    toggle.title = count(t.sessions.count, "session");
    toggle.onclick = () => {
      if (!expanded.delete(t.name)) expanded.add(t.name);
      drawRows(data);
    };
    out.push(el("tr", {}, el("th", { scope: "row" }, toggle), ...cells(t, max)));
    if (expanded.has(t.name)) out.push(...sessionRows(t, max));
  });
  if (rest) {
    out.push(el("tr", {},
      el("th", { scope: "row" }, label(null, `${count(rest.count, "more tenant")}`)), ...cells(rest, max)));
  }
  body.replaceChildren(...out);
  if (focused !== undefined) body.querySelector(`[data-row="${focused}"]`)?.focus();
}

function draw(data) {
  money = moneyFormat(data.currency);
  const t = data.total;
  const time = (ms) => new Date(ms).toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" });

  $("source").textContent = [
    data.nodes === 1 ? data.node : data.nodes > 1 ? count(data.nodes, "node") : null,
    data.last_end_ms ? `last usage recorded ${time(data.last_end_ms)}` : null,
  ].filter(Boolean).join(" · ");

  $("total").textContent = money(t.cost);
  $("total-sub").textContent =
    `${count(t.sandboxes, "sandbox", "sandboxes")}, ${duration(t.wall_secs)} of sandbox time`;
  $("idle").textContent = money(t.idle);
  $("idle-sub").textContent = `${pct(t.idle, t.cost)} of cost`;
  $("saved-label").textContent =
    `${form.elements.action.value === "pause" ? "Pausing" : "Snapshotting"} after ${chosen("after")} would have saved`;
  $("saved").textContent = range(t.saved, money);
  const basis = data.runs === 0 ? "no running sandboxes to judge"
    : data.measured === data.runs ? "measured from idle samples"
    : `${data.measured.toLocaleString()} of ${count(data.runs, "run")} measured, the rest estimated`;
  $("saved-sub").textContent = `${range(t.saved, (v) => pct(v, t.cost))} of cost, ${basis}`;
  $("saved-sub").title =
    `Low: only runs under ${data.idle_below * 100}% CPU count as idle. High: each run's idle time came in one stretch.`;

  const notes = [];
  if (data.example_prices) notes.push("These are built-in example prices. Start mvmeter with --rates to use your own.");
  if (data.unknown_size) {
    const n = count(data.unknown_size, "sandbox", "sandboxes");
    notes.push(`${n} had no known vCPU or memory size, so the cost shown is too low.`);
  }
  if (data.has_spans) notes.push("Model token cost is not included here. See mvmeter cost --spans.");
  $("notes").replaceChildren(...notes.map((n) => el("li", { textContent: n })));
  $("notes").hidden = notes.length === 0;

  const none = data.tenants.count === 0;
  $("empty").hidden = !none;
  $("empty").textContent = form.elements.since.value === "all"
    ? "The ledger is empty. A sandbox shows up when it stops or changes state, and every hour while it runs."
    : `No usage was recorded in the ${chosen("since")}. Try a longer period.`;
  $("table").hidden = none;
  drawRows(data);
}

async function load() {
  current?.abort();
  const mine = (current = new AbortController());
  const query = new URLSearchParams(new FormData(form));
  history.replaceState(null, "", `?${query}`);
  $("main").setAttribute("aria-busy", "true");
  try {
    const r = await fetch(`/ui/summary?${query}`, { signal: mine.signal });
    if (!r.ok) throw new Error((await r.text()).trim() || r.statusText);
    const data = await r.json();
    if (mine !== current) return;
    draw(data);
    $("error").hidden = true;
  } catch (e) {
    if (mine !== current || e.name === "AbortError") return;
    $("error").textContent = `Could not load usage: ${e.message}`;
    $("error").hidden = false;
  }
  $("main").setAttribute("aria-busy", "false");
}

const start = new URLSearchParams(location.search);
for (const f of FIELDS) {
  const select = form.elements[f];
  if ([...select.options].some((o) => o.value === start.get(f))) select.value = start.get(f);
}
form.addEventListener("submit", (e) => {
  e.preventDefault();
  load();
});
form.addEventListener("change", load);
setInterval(() => {
  if (!document.hidden) load();
}, REFRESH_MS);
load();
