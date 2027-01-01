"use strict";
// Payees and file names come from outside, so they only ever reach the page as text nodes.

const PAGE_SIZE = 50;
const VIEWS = {
  overview: ["Overview", overview],
  transactions: ["Transactions", transactions],
  compare: ["Compare months", compare],
  ledger: ["Ledger", ledger],
  shops: ["Shops", shops],
  duplicates: ["Duplicates", duplicates],
  files: ["Files", files],
};
const main = document.getElementById("main");
let drawing = 0;

/* ---------- helpers ---------- */

function h(tag, props, ...kids) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(props || {})) {
    if (v === null || v === undefined || v === false) continue;
    if (k === "class") e.className = v;
    else if (k.startsWith("on")) e.addEventListener(k.slice(2), v);
    else if (k === "value" || k === "checked") e[k] = v;
    else e.setAttribute(k, v === true ? "" : v);
  }
  e.append(...kids.flat().filter((k) => k !== null && k !== undefined && k !== false));
  return e;
}

function svg(tag, attrs, ...kids) {
  const e = document.createElementNS("http://www.w3.org/2000/svg", tag);
  for (const [k, v] of Object.entries(attrs || {})) e.setAttribute(k, v);
  e.append(...kids);
  return e;
}

const usd = new Intl.NumberFormat("en-US", { style: "currency", currency: "USD" });
const usd0 = new Intl.NumberFormat("en-US", { style: "currency", currency: "USD", maximumFractionDigits: 0 });
const money = (cents) => usd.format(cents / 100);
const signed = (cents) => (cents > 0 ? "+" : "") + money(cents);
/** "-1234.56" from the server to whole cents. */
const cents = (s) => Math.round(Number(s) * 100);
const sum = (list, f) => list.reduce((n, x) => n + f(x), 0);

function monthName(m, style = "long") {
  const [y, mo] = m.split("-").map(Number);
  return new Date(y, mo - 1, 1).toLocaleDateString("en-US", { month: style, year: "numeric" });
}
function addMonths(m, n) {
  const [y, mo] = m.split("-").map(Number);
  const i = y * 12 + mo - 1 + n;
  return `${Math.floor(i / 12)}-${String((i % 12) + 1).padStart(2, "0")}`;
}

async function api(name, params = {}) {
  const q = new URLSearchParams();
  for (const [k, v] of Object.entries(params)) if (v !== "" && v !== undefined && v !== null) q.set(k, v);
  // Cloudflare Access answers an expired session with a redirect to its login page.
  const r = await fetch(`/api/${name}?${q}`, { redirect: "manual" });
  if (r.type === "opaqueredirect" || r.status === 401) throw new Error("Your sign-in has expired. Reload the page to sign in again.");
  const body = await r.json().catch(() => ({ error: `The server answered ${r.status}.` }));
  if (!r.ok) throw new Error(body.error || `The server answered ${r.status}.`);
  return body;
}

function link(view, params = {}) {
  const q = new URLSearchParams(Object.entries(params).filter(([, v]) => v)).toString();
  return `#/${view}${q ? "?" + q : ""}`;
}
function route() {
  const [view, q] = location.hash.replace(/^#\/?/, "").split("?");
  return [VIEWS[view] ? view : "overview", Object.fromEntries(new URLSearchParams(q || ""))];
}

/* Categories left out of the totals, remembered in this browser. Card payments and moves
   between accounts would otherwise count the same money twice. */
const LEFT_OUT = "bank-drop.left-out";
function leftOut() {
  try {
    const v = JSON.parse(localStorage.getItem(LEFT_OUT));
    if (Array.isArray(v)) return new Set(v);
  } catch { /* use the default */ }
  return new Set(["Card payments", "Account transfers"]);
}
function setLeftOut(category, out) {
  const s = leftOut();
  if (out) s.add(category); else s.delete(category);
  try { localStorage.setItem(LEFT_OUT, JSON.stringify([...s])); } catch { /* not remembered */ }
}

/* ---------- small pieces ---------- */

const heading = (text, ...extra) => h("div", { class: "mb-3 flex flex-wrap items-center gap-3" }, h("h2", { class: "text-base font-semibold" }, text), ...extra);
const empty = (text) => h("p", { class: "text-sm text-muted" }, text);

function table(heads, rows) {
  return h("div", { class: "card overflow-x-auto p-0" },
    h("table", { class: "w-full text-sm" },
      h("thead", {}, h("tr", {}, heads.map(([t, num, extra]) => h("th", { class: "th" + (num ? " num" : "") + (extra ? ` ${extra}` : ""), scope: "col" }, t)))),
      h("tbody", {}, rows)));
}

function select(label, options, value, onchange) {
  const known = options.some(([v]) => v === value);
  return h("select", { class: "field", "aria-label": label, onchange: (e) => onchange(e.target.value) },
    (known ? options : [[value, value], ...options]).map(([v, t]) => h("option", { value: v, selected: v === value }, t)));
}

function monthOptions(data) {
  const now = data.today.slice(0, 7);
  const first = data.rows.length ? data.rows[0].month : now;
  const out = [];
  for (let m = now; m >= first; m = addMonths(m, -1)) out.push([m, monthName(m)]);
  return out;
}

/* ---------- overview ---------- */

async function overview(params) {
  const [acc, data] = await Promise.all([api("accounts"), api("monthly")]);
  const month = params.month || data.today.slice(0, 7);
  return [balances(acc.accounts), monthSection(data, month)];
}

const isBank = (a) => ["checking", "savings", "moneymrkt", "cd"].includes(a.type);

function balances(accounts) {
  const known = accounts.filter((a) => a.balance !== null);
  const group = (title, list, total) => list.length && h("div", { class: "card" },
    h("div", { class: "mb-2 flex items-baseline justify-between gap-3" },
      h("h3", { class: "text-sm text-muted" }, title),
      h("span", { class: "text-2xl font-semibold" }, money(total))),
    h("ul", {}, list.map((a) => h("li", { class: "flex items-baseline justify-between gap-3 border-t border-line py-2 text-sm" },
      h("span", {},
        h("a", { class: "hover:underline", href: link("transactions", { account: a.last4 }) }, a.account),
        h("span", { class: "block text-xs text-muted" }, a.balance === null ? "no balance in its files" : `as of ${a.balance_as_of}`)),
      h("span", { class: "num" }, a.balance === null ? "–" : money(cents(a.balance)))))));
  const total = (list) => sum(list.filter((a) => a.balance !== null), (a) => cents(a.balance));
  const bank = accounts.filter(isBank), owed = accounts.filter((a) => !isBank(a));
  return h("section", {},
    heading("Balances"),
    known.length === 0 && empty("No balances yet. They come from QFX or OFX files."),
    h("div", { class: "grid gap-4 md:grid-cols-2" },
      group("Checking and savings", bank, total(bank)),
      group("Cards and loans (negative is owed)", owed, total(owed))));
}

function monthSection(data, month) {
  const section = h("section", {});
  const go = (m) => { location.hash = link("overview", { month: m }); };
  const draw = () => {
    const out = leftOut();
    const rows = data.rows.filter((r) => r.month === month);
    const counted = rows.filter((r) => !out.has(r.category));
    const income = sum(counted, (r) => r.in), spent = sum(counted, (r) => r.out);
    const skipped = rows.filter((r) => out.has(r.category));
    const now = data.today.slice(0, 7);
    const tile = (label, value) => h("div", { class: "card" },
      h("p", { class: "text-sm text-muted" }, label), h("p", { class: "text-2xl font-semibold" }, value));
    section.replaceChildren(
      heading("Summary",
        h("button", { class: "btn", type: "button", "aria-label": "Previous month", onclick: () => go(addMonths(month, -1)) }, "←"),
        select("Month", monthOptions(data), month, go),
        h("button", { class: "btn", type: "button", "aria-label": "Next month", disabled: month >= now, onclick: () => go(addMonths(month, 1)) }, "→"),
        month === now && h("span", { class: "text-sm text-muted" }, "month in progress")),
      h("div", { class: "grid gap-4 sm:grid-cols-3" },
        tile("Money in", money(income)), tile("Money out", money(-spent)), tile("Net", signed(income + spent))),
      skipped.length ? h("p", { class: "mt-2 text-sm text-muted" },
        `Not counted: ${skipped.map((r) => `${r.category} (${[r.out && money(-r.out) + " out", r.in && money(r.in) + " in"].filter(Boolean).join(", ")})`).join("; ")}.`) : "",
      h("div", { class: "mt-4 grid items-start gap-4 lg:grid-cols-2" },
        categoryCard("Money out by category", rows, "out", month, out, draw),
        categoryCard("Money in by category", rows, "in", month, out, draw)),
      trend(data, month, out, go));
  };
  draw();
  return section;
}

function categoryCard(title, rows, side, month, out, redraw) {
  // More refunded than spent is a negative amount, with no bar.
  const value = (r) => (side === "out" ? -r.out : r.in);
  const list = rows.filter((r) => r[side] !== 0).sort((a, b) => value(b) - value(a));
  const top = Math.max(1, ...list.filter((r) => !out.has(r.category)).map(value));
  return h("div", { class: "card" },
    h("h3", { class: "text-sm font-medium" }, title),
    h("p", { class: "mb-2 text-xs text-muted" }, "Untick a category to leave it out of the totals."),
    list.length === 0 && empty("Nothing this month."),
    h("ul", {}, list.map((r) => {
      const off = out.has(r.category);
      const bar = h("div", { class: `h-2 rounded-r ${side === "in" ? "bg-in" : "bg-out"}` });
      bar.style.width = `${off ? 0 : Math.max(0.5, (value(r) / top) * 100)}%`;
      return h("li", { class: "py-1.5 text-sm" },
        h("div", { class: "flex items-center gap-2" },
          h("input", { type: "checkbox", checked: !off, "aria-label": `Count ${r.category}`, onchange: (e) => { setLeftOut(r.category, !e.target.checked); redraw(); } }),
          h("a", { class: "min-w-0 flex-1 truncate hover:underline" + (off ? " text-muted" : ""), href: link("transactions", { month, category: r.category, transfers: "hide" }) }, r.category),
          h("span", { class: "num" + (off ? " text-muted" : "") }, money(value(r)))),
        h("div", { class: "mt-1 ml-5" }, bar));
    })));
}

/** Round step so the axis has about four lines. */
function niceStep(max) {
  const raw = max / 4, p = 10 ** Math.floor(Math.log10(raw));
  return [1, 2, 2.5, 5, 10].map((k) => k * p).find((s) => s >= raw);
}

function trend(data, month, out, go) {
  const now = data.today.slice(0, 7);
  const months = Array.from({ length: 12 }, (_, i) => addMonths(now, i - 11));
  const pts = months.map((m) => {
    const rows = data.rows.filter((r) => r.month === m && !out.has(r.category));
    return { m, in: sum(rows, (r) => r.in), out: -sum(rows, (r) => r.out) };
  });
  const W = 720, H = 220, L = 56, B = 24, T = 8;
  const max = Math.max(100, ...pts.flatMap((p) => [p.in, p.out]));
  const step = niceStep(max), top = Math.ceil(max / step) * step;
  const y = (v) => T + (H - T - B) * (1 - v / top);
  const band = (W - L) / 12, w = Math.min(20, band / 2 - 6);
  const chart = svg("svg", { viewBox: `0 0 ${W} ${H}`, class: "w-full min-w-[36rem]", role: "group", "aria-label": "Money in and out, last 12 months" });
  for (let v = 0; v <= top + 1; v += step) {
    chart.append(svg("line", { x1: L, x2: W, y1: y(v), y2: y(v), class: "stroke-line" }),
      svg("text", { x: L - 8, y: y(v) + 4, "text-anchor": "end", class: "fill-muted text-[11px] tabular-nums" }, usd0.format(v / 100)));
  }
  const column = (x, v, cls) => {
    const t = y(v), b = y(0), r = Math.min(4, b - t);
    return svg("path", { class: cls, d: `M${x},${b}V${t + r}q0,${-r} ${r},${-r}H${x + w - r}q${r},0 ${r},${r}V${b}Z` });
  };
  const tip = h("p", { class: "min-h-5 text-sm text-muted" });
  const show = (p) => { tip.textContent = `${monthName(p.m)}: ${money(p.in)} in, ${money(p.out)} out, ${signed(p.in - p.out)} net`; };
  const current = pts.find((p) => p.m === month);
  const rest = () => { if (current) show(current); else tip.textContent = "Point at a month for its totals."; };
  rest();
  pts.forEach((p, i) => {
    const x = L + band * i, mid = x + band / 2;
    const g = svg("g", { class: "group cursor-pointer outline-none", tabindex: "0", role: "button", "aria-label": `${monthName(p.m)}: ${money(p.in)} in, ${money(p.out)} out` },
      svg("rect", { x, y: 0, width: band, height: H, rx: 4, class: p.m === month ? "fill-muted/15" : "fill-transparent group-hover:fill-muted/10 group-focus-visible:fill-muted/25" }));
    if (p.in > 0) g.append(column(mid - w - 1, p.in, "fill-in"));
    if (p.out > 0) g.append(column(mid + 1, p.out, "fill-out"));
    g.append(svg("text", { x: mid, y: H - 7, "text-anchor": "middle", class: "fill-muted text-[11px]" }, monthName(p.m, "short").slice(0, 3)));
    g.addEventListener("pointerenter", () => show(p));
    g.addEventListener("focus", () => show(p));
    g.addEventListener("pointerleave", rest);
    g.addEventListener("click", () => go(p.m));
    g.addEventListener("keydown", (e) => { if (e.key === "Enter" || e.key === " ") { e.preventDefault(); go(p.m); } });
    chart.append(g);
  });
  const key = (cls, t) => h("span", { class: "flex items-center gap-1.5 text-xs text-muted" }, h("span", { class: `size-2.5 rounded-sm ${cls}` }), t);
  return h("div", { class: "card mt-4" },
    h("div", { class: "mb-1 flex flex-wrap items-center gap-4" }, h("h3", { class: "text-sm font-medium" }, "Last 12 months"), key("bg-in", "Money in"), key("bg-out", "Money out")),
    tip,
    h("div", { class: "overflow-x-auto" }, chart),
    h("details", { class: "mt-2 text-sm" }, h("summary", { class: "cursor-pointer text-muted" }, "Show as a table"),
      h("div", { class: "mt-2" }, table([["Month"], ["In", 1], ["Out", 1], ["Net", 1]], [...pts].reverse().map((p) => h("tr", {},
        h("td", { class: "td" }, monthName(p.m)), h("td", { class: "td num" }, money(p.in)), h("td", { class: "td num" }, money(p.out)), h("td", { class: "td num" }, signed(p.in - p.out))))))));
}

/* ---------- transactions ---------- */

async function transactions(params) {
  const offset = Math.max(0, parseInt(params.offset, 10) || 0);
  const [acc, data, page] = await Promise.all([api("accounts"), api("monthly"), api("transactions", {
    month: params.month, account: params.account, category: params.category, text: params.text, transfer_id: params.transfer_id,
    include_transfers: params.transfers === "hide" ? "false" : "", limit: PAGE_SIZE + 1, offset,
  })]);
  const go = (change) => { location.hash = link("transactions", { ...params, offset: "", transfer_id: "", ...change }); };
  const more = page.transactions.length > PAGE_SIZE;
  const rows = page.transactions.slice(0, PAGE_SIZE);
  const search = h("input", { class: "field min-w-48 flex-1", type: "search", placeholder: "Search name, memo or amount", "aria-label": "Search name, memo or amount", value: params.text || "" });
  const form = h("form", { class: "flex flex-wrap items-center gap-3", onsubmit: (e) => { e.preventDefault(); go({ text: search.value.trim() }); } },
    search,
    h("button", { class: "btn", type: "submit" }, "Search"),
    select("Month", [["", "All months"], ...monthOptions(data)], params.month || "", (v) => go({ month: v })),
    select("Account", [["", "All accounts"], ...acc.accounts.map((a) => [a.last4, a.account])], params.account || "", (v) => go({ account: v })),
    select("Category", [["", "All categories"], ...data.categories.map((c) => [c, c])], params.category || "", (v) => go({ category: v })),
    h("label", { class: "flex items-center gap-2 text-sm" },
      h("input", { type: "checkbox", checked: params.transfers === "hide", onchange: (e) => go({ transfers: e.target.checked ? "hide" : "" }) }), "Hide transfers"),
    Object.values(params).some(Boolean) && h("a", { class: "text-sm text-muted hover:underline", href: link("transactions") }, "Clear"));
  const pager = h("div", { class: "flex items-center gap-3 text-sm" },
    h("button", { class: "btn", type: "button", disabled: offset === 0, onclick: () => go({ offset: Math.max(0, offset - PAGE_SIZE) }) }, "Newer"),
    h("button", { class: "btn", type: "button", disabled: !more, onclick: () => go({ offset: offset + PAGE_SIZE }) }, "Older"),
    rows.length > 0 && h("span", { class: "text-muted" }, `${offset + 1} to ${offset + rows.length}${more ? "" : ", the last ones"}`));
  return [heading("Transactions"), form,
    params.transfer_id && h("p", { class: "text-sm text-muted" }, "Both sides of one transfer."),
    rows.length === 0 ? empty("No transactions match.") : table([["Date"], ["Payee"], ["Category"], ["Account"], ["Amount", 1]], rows.map((t) => h("tr", { title: t.source },
      h("td", { class: "td whitespace-nowrap" }, t.date),
      h("td", { class: "td min-w-56" }, t.label || t.payee,
        t.transfer && (t.transfer_account
          ? h("a", { class: "tag hover:underline", title: "Show both sides", href: link("transactions", { transfer_id: t.id }) }, `transfer ${cents(t.amount) < 0 ? "to" : "from"} ${t.transfer_account}`)
          : h("span", { class: "tag" }, "transfer")),
        t.not_counted && h("span", { class: "tag", title: "Paid with someone else's card, or no matching charge" }, "not in totals"),
        t.possible_duplicate && h("a", { class: "tag hover:underline", href: link("duplicates") }, "possible duplicate"),
        t.label && h("span", { class: "block text-xs text-muted" }, t.payee),
        t.memo && t.memo !== t.payee && h("span", { class: "block text-xs text-muted" }, t.memo)),
      h("td", { class: "td whitespace-nowrap" }, h("a", { class: "hover:underline", href: link("transactions", { ...params, offset: "", transfer_id: "", category: t.category }) }, t.category)),
      h("td", { class: "td whitespace-nowrap" }, t.account),
      h("td", { class: "td num" }, signed(cents(t.amount)))))),
    pager];
}

/* ---------- compare ---------- */

async function compare(params) {
  const data = await api("monthly");
  const now = data.today.slice(0, 7);
  const a = params.a || addMonths(now, -2), b = params.b || addMonths(now, -1);
  const go = (change) => { location.hash = link("compare", { a, b, ...change }); };
  const net = (m, c) => sum(data.rows.filter((r) => r.month === m && r.category === c), (r) => r.in + r.out);
  const rows = [...new Set(data.rows.filter((r) => r.month === a || r.month === b).map((r) => r.category))]
    .map((c) => ({ c, a: net(a, c), b: net(b, c) }))
    .sort((x, y) => Math.abs(y.b - y.a) - Math.abs(x.b - x.a));
  return [heading("Compare months", select("First month", monthOptions(data), a, (v) => go({ a: v })), h("span", { class: "text-sm text-muted" }, "with"), select("Second month", monthOptions(data), b, (v) => go({ b: v }))),
    h("p", { class: "text-sm text-muted" }, "Money in minus money out for each category, biggest change first. Transfers between your accounts are left out."),
    rows.length === 0 ? empty("No transactions in these months.") : table([["Category"], [monthName(a, "short"), 1], [monthName(b, "short"), 1], ["Change", 1]], rows.map((r) => h("tr", {},
      h("td", { class: "td" }, h("a", { class: "hover:underline", href: link("transactions", { month: b, category: r.c, transfers: "hide" }) }, r.c)),
      h("td", { class: "td num" }, money(r.a)), h("td", { class: "td num" }, money(r.b)), h("td", { class: "td num" }, signed(r.b - r.a)))))];
}

/* ---------- ledger and shops ---------- */

const KINDS = {
  asset: ["What you have", "Checking, savings and gift card balance."],
  liability: ["What you owe", "Cards and loans. Negative is owed."],
  clearing: ["Clearing", "Money on its way between two accounts. Zero means everything is explained."],
  equity: ["Opening balances", "Where the accounts stood before the first row."],
  income: ["Income", "Negative, because income is a credit."],
  expense: ["Spending", "By category, net of refunds."],
};

async function ledger(params) {
  if (params.account) return ledgerAccount(params);
  const d = await api("ledger", { until: params.until });
  const until = h("input", { class: "field", type: "date", "aria-label": "Up to", value: params.until || "", onchange: (e) => { location.hash = link("ledger", { until: e.target.value }); } });
  return [heading("Ledger", h("span", { class: "text-sm text-muted" }, "up to"), until),
    h("p", { class: "text-sm text-muted" }, `Every entry has two sides, so all accounts add up to zero. Now: ${money(cents(d.total))}.`),
    d.accounts.length === 0 ? empty("Nothing in the ledger.") : h("div", { class: "grid items-start gap-4 md:grid-cols-2" }, Object.entries(KINDS).map(([kind, [title, note]]) => {
      const list = d.accounts.filter((a) => a.kind === kind);
      return list.length > 0 && h("div", { class: "card" },
        h("div", { class: "flex items-baseline justify-between gap-3" }, h("h3", { class: "text-sm font-medium" }, title), h("span", { class: "text-2xl font-semibold" }, money(sum(list, (a) => cents(a.balance))))),
        h("p", { class: "mb-2 text-xs text-muted" }, note),
        h("ul", {}, list.map((a) => h("li", { class: "flex items-baseline justify-between gap-3 border-t border-line py-2 text-sm" },
          h("a", { class: "min-w-0 break-words hover:underline", href: link("ledger", { account: a.account, kind: a.kind, until: params.until }) }, a.account),
          h("span", { class: "num" }, money(cents(a.balance)))))));
    }))];
}

/** One ledger account: its entries, each opening to show all its sides. */
async function ledgerAccount(params) {
  const offset = Math.max(0, parseInt(params.offset, 10) || 0);
  const { account, kind, until, month } = params;
  const d = await api("ledger_entries", { account, kind, until, month, limit: PAGE_SIZE + 1, offset });
  const go = (change) => { location.hash = link("ledger", { ...params, offset: "", ...change }); };
  const more = d.entries.length > PAGE_SIZE;
  const rows = d.entries.slice(0, PAGE_SIZE);
  const months = [["", "All months"], ...d.months.map((m) => [m.month, `${monthName(m.month)}: ${signed(cents(m.change))}`])];
  const title = KINDS[kind] ? KINDS[kind][0] : "Ledger account";
  const pager = (offset > 0 || more) && h("div", { class: "flex items-center gap-3 text-sm" },
    h("button", { class: "btn", type: "button", disabled: offset === 0, onclick: () => go({ offset: Math.max(0, offset - PAGE_SIZE) }) }, "Newer"),
    h("button", { class: "btn", type: "button", disabled: !more, onclick: () => go({ offset: offset + PAGE_SIZE }) }, "Older"),
    rows.length > 0 && h("span", { class: "text-muted" }, `${offset + 1} to ${offset + rows.length}${more ? "" : ", the last ones"}`));
  return [
    h("a", { class: "text-sm text-muted hover:underline", href: link("ledger", { until }) }, "← All accounts"),
    heading(account, h("span", { class: "text-2xl font-semibold" }, money(cents(d.balance))), select("Month", months, month || "", (v) => go({ month: v }))),
    h("p", { class: "text-sm text-muted" }, `${title}${until ? `, up to ${until}` : ""}. Click an entry to see all its sides.`),
    rows.length === 0 ? empty("No entries.") : table([["Date"], ["Entry"], ["Other side", 0, "max-sm:hidden"], ["Amount", 1], ["Balance", 1]], rows.flatMap((e) => entryRows(e, until))),
    pager];
}

function entryRows(e, until) {
  const me = e.sides.find((s) => s.this);
  const others = [...new Set(e.sides.filter((s) => s.account !== me.account || s.kind !== me.kind).map((s) => s.account))];
  const mark = h("span", { class: "mr-2 inline-block text-muted", "aria-hidden": "true" }, "▸");
  const button = h("button", { class: "cursor-pointer text-left", type: "button", "aria-expanded": "false" }, mark, e.description);
  let detail = null;
  const toggle = () => {
    // Selecting text to copy it is not a click on the row.
    if (String(getSelection())) return;
    if (!detail) {
      detail = h("tr", {}, h("td", { class: "bg-page px-3 py-2", colspan: "5" }, entrySides(e, until)));
      detail.hidden = true;
      row.after(detail);
    }
    detail.hidden = !detail.hidden;
    button.setAttribute("aria-expanded", String(!detail.hidden));
    mark.textContent = detail.hidden ? "▸" : "▾";
  };
  const row = h("tr", { class: "cursor-pointer hover:bg-page", onclick: toggle },
    h("td", { class: "td whitespace-nowrap" }, e.date),
    h("td", { class: "td min-w-36" }, button),
    h("td", { class: "td text-muted max-sm:hidden" }, others.length > 2 ? `${others.length} accounts` : others.join(", ")),
    h("td", { class: "td num" }, signed(cents(e.amount))),
    h("td", { class: "td num" }, money(cents(e.balance))));
  return [row];
}

/** Every side of one entry, with where each came from. */
function entrySides(e, until) {
  return h("ul", {}, e.sides.map((s) => {
    const notes = [s.date && s.date !== e.date && s.date, s.payee, s.memo && s.memo !== s.payee && s.memo !== s.description && s.memo,
      s.order && `Order ${s.order}`, s.reason, s.source].filter(Boolean);
    return h("li", { class: "flex items-baseline justify-between gap-3 py-1.5 text-sm" },
      h("div", { class: "min-w-0 break-words" },
        s.this ? h("span", { class: "font-medium" }, s.account)
          : h("a", { class: "font-medium underline underline-offset-4", href: link("ledger", { account: s.account, kind: s.kind, until }) }, s.account),
        h("span", { class: "block" }, s.description),
        notes.length > 0 && h("span", { class: "block text-xs text-muted" }, notes.join(" · "))),
      h("span", { class: "num" }, signed(cents(s.amount))));
  }));
}

async function shops(params) {
  const y = params.year;
  const d = await api("shops", y ? { since: `${y}-01-01`, until: `${y}-12-31` } : {});
  if (!d.first_item) return [heading("Shops"), empty("No shop orders yet. Upload Order History.csv from Amazon's data export, or your Costco receipts.")];
  const years = [["", "All years"]];
  for (let n = new Date().getFullYear(); n >= Number(d.first_item.slice(0, 4)); n--) years.push([String(n), String(n)]);
  return [heading("Shops", select("Year", years, y || "", (v) => { location.hash = link("shops", { year: v }); }), h("span", { class: "text-sm text-muted" }, `${money(cents(d.total))} net of refunds`)),
    table([["Category"], ["Items", 1], ["Bought", 1], ["Refunded", 1], ["Net", 1]], d.categories.map((r) => h("tr", {},
      h("td", { class: "td" }, h("a", { class: "hover:underline", href: link("transactions", { category: r.category }) }, r.category)),
      h("td", { class: "td num" }, String(r.items)), h("td", { class: "td num" }, money(cents(r.bought))), h("td", { class: "td num" }, money(cents(r.refunded))), h("td", { class: "td num" }, money(cents(r.net))))))];
}

/* ---------- duplicates and files ---------- */

async function duplicates(params) {
  const all = params.show === "all";
  const d = await api("duplicates", { include_decided: all ? "true" : "", limit: 500 });
  const side = (x) => h("div", { class: "text-sm" }, h("p", {}, `${x.date}  ${signed(cents(x.amount))}  ${x.payee}`),
    h("p", { class: "text-xs text-muted break-words" }, `${x.id} · ${x.source}`));
  return [heading("Possible duplicates", h("label", { class: "flex items-center gap-2 text-sm" },
    h("input", { type: "checkbox", checked: all, onchange: (e) => { location.hash = link("duplicates", { show: e.target.checked ? "all" : "" }); } }), "Show decided pairs")),
  h("p", { class: "text-sm text-muted" }, "This page is read-only. Settle a pair in decisions.toml."),
  d.pairs.length === 0 ? empty("Nothing to decide.") : h("div", { class: "grid gap-4 md:grid-cols-2" }, d.pairs.map((p) => h("div", { class: "card space-y-2" },
    h("p", { class: "text-sm font-medium" }, p.account, p.decision && h("span", { class: "tag" }, p.decision === "same" ? "same" : "keep both")),
    h("p", { class: "text-xs text-muted" }, p.explanation), side(p.a), side(p.b))))];
}

async function files() {
  const d = await api("files", { limit: 1000 });
  return [heading("Files received"),
    d.config_problems.length > 0 && h("div", { class: "card" }, h("p", { class: "text-sm font-medium" }, "⚠ Problems in the settings files"),
      h("ul", { class: "mt-1 list-disc pl-5 text-sm" }, d.config_problems.map((p) => h("li", {}, p)))),
    d.files.length === 0 ? empty("No files yet.") : table([["Received"], ["File"], ["Type"], ["Status"]], d.files.map((f) => h("tr", {},
      h("td", { class: "td whitespace-nowrap" }, new Date(f.received_at).toLocaleString("en-US", { dateStyle: "medium", timeStyle: "short" })),
      h("td", { class: "td break-all" }, f.name), h("td", { class: "td" }, f.kind),
      h("td", { class: "td" }, f.status.replaceAll("_", " "), f.detail && h("span", { class: "block text-xs text-muted" }, f.detail)))))];
}

/* ---------- start ---------- */

async function render() {
  const mine = ++drawing;
  const [view, params] = route();
  document.title = `${VIEWS[view][0]} · bank-drop`;
  document.getElementById("nav").replaceChildren(...Object.entries(VIEWS).map(([k, [name]]) =>
    h("a", { href: link(k), class: k === view ? "font-medium underline underline-offset-4" : "text-muted hover:text-ink", "aria-current": k === view && "page" }, name)));
  let out;
  try {
    out = await VIEWS[view][1](params);
  } catch (e) {
    out = [h("div", { class: "card", role: "alert" }, h("p", { class: "font-medium" }, "Couldn't load this page"), h("p", { class: "text-sm text-muted" }, e.message))];
  }
  // A newer click may have finished first.
  if (mine === drawing) main.replaceChildren(...out.filter(Boolean));
}
addEventListener("hashchange", render);
render();
