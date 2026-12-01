"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const vm = require("node:vm");

const source = fs.readFileSync(path.join(__dirname, "app.js"), "utf8");

function overviewRows(facts) {
  const from = source.indexOf("function runtimeSnapshotAgeText(");
  const to = source.indexOf("function renderRuntimeOverview()", from);
  assert.notEqual(from, -1, "missing runtime snapshot age projection");
  assert.notEqual(to, -1, "missing runtime overview renderer");
  const context = {
    Date: { now: () => 2_000 },
    errorOf: (body) => body && typeof body.detail === "string" ? body.detail : "",
    tsText: (value) => String(value ?? "未知"),
  };
  vm.runInNewContext(`${source.slice(from, to)}\nglobalThis.project = runtimeOverviewRows;`, context);
  return context.project(facts);
}

test("runtime overview never treats absent account or reconciliation facts as healthy", () => {
  const rows = overviewRows({
    health: { ok: true, status: 200, body: { status: "ok" } },
    ready: { ok: true, status: 200, body: { ready: true } },
    snapshot: { ok: false, status: 404, body: { detail: "snapshot_not_found" } },
    reconciliation: { ok: true, status: 200, body: [] },
    deployments: { ok: true, status: 200, body: [] },
    refreshError: null,
  });

  const service = rows.find(([label]) => label === "服务")[1];
  const account = rows.find(([label]) => label === "账户")[1];
  const reconciliation = rows.find(([label]) => label === "对账")[1];
  assert.match(service, /ready=true/);
  assert.match(account, /状态未知|不可用/);
  assert.match(reconciliation, /状态未知：没有持久化对账报告/);
  assert.doesNotMatch(reconciliation, /0 项差异/);
});

test("runtime snapshot age handles missing, invalid, and future timestamps explicitly", () => {
  const from = source.indexOf("function runtimeSnapshotAgeText(");
  const to = source.indexOf("function runtimeOverviewRows(", from);
  assert.notEqual(from, -1, "missing runtime snapshot age projection");
  assert.notEqual(to, -1, "missing runtime overview projection");
  const context = { Date: { now: () => 2_000 } };
  vm.runInNewContext(`${source.slice(from, to)}\nglobalThis.age = runtimeSnapshotAgeText;`, context);
  assert.equal(context.age(1_500), "500ms");
  assert.equal(context.age(null), "未知");
  assert.equal(context.age("bad"), "时点无效");
  assert.equal(context.age(2_500), "时间超前");
});

test("runtime overview shows exact reconciliation totals and deployment blockers", () => {
  const rows = overviewRows({
    health: { ok: true, status: 200, body: { status: "ok" } },
    ready: { ok: true, status: 200, body: { ready: true } },
    snapshot: { ok: true, status: 200, body: { header: { account_id: "paper-main", venue_id: "OKX", as_of: 1_500, event_seq: 12 } } },
    reconciliation: {
      ok: true,
      status: 200,
      body: [
        { order_issues: [{ kind: "unknown_order" }], balance_discrepancies: [{ asset: "USDT" }], observed_ts: 1_000 },
        { order_issues: [], balance_discrepancies: [] },
      ],
    },
    deployments: {
      ok: true,
      status: 200,
      body: [
        { blocking_reasons: ["reconcile_required"], trading_enabled: false },
        { trading_enabled: null },
      ],
    },
    refreshError: null,
  });

  assert.match(rows.find(([label]) => label === "账户")[1], /paper-main \/ OKX; as_of=1500; age=500ms; event_seq=12/);
  assert.match(rows.find(([label]) => label === "对账")[1], /需要处理：订单差异 1 项、余额差异 1 项/);
  assert.match(rows.find(([label]) => label === "策略 worker")[1], /2 个；1 个报告阻塞原因/);
  assert.match(rows.find(([label]) => label === "策略 worker")[1], /1 个阻塞信息不完整/);
});

test("refreshAll overlaps independent panels but waits for the account snapshot first", async () => {
  const from = source.indexOf("async function refreshAll() {");
  const to = source.indexOf("// ---- WebSocket 增量", from);
  assert.notEqual(from, -1, "missing refreshAll orchestration");
  assert.notEqual(to, -1, "missing WebSocket boundary");

  let releaseHealth;
  let releaseFollowups;
  const healthGate = new Promise((resolve) => { releaseHealth = resolve; });
  const followupGate = new Promise((resolve) => { releaseFollowups = resolve; });
  const started = [];
  const nodes = { "last-refresh": { textContent: "" }, "health-rows": "health-rows" };
  const context = {
    Promise,
    Date,
    Error,
    String,
    state: {
      base: "http://127.0.0.1:8080",
      refreshInFlight: false,
      cycleNon200: 0,
      runtimeOverview: { refreshError: null },
    },
    $(id) { return nodes[id] || id; },
    renderRuntimeOverview() {},
    setConnState() {},
    rows() {},
    async refreshHealth() { started.push("health"); await healthGate; },
    async refreshSnapshot() { started.push("snapshot"); },
    async refreshAccountActivity() { started.push("activity"); await followupGate; },
    async refreshBalances() { started.push("balances"); await followupGate; },
    async refreshTables() { started.push("tables"); await followupGate; },
    async refreshReadModels() { started.push("readModels"); await followupGate; },
    async refreshEvents() { started.push("events"); await followupGate; },
  };
  vm.runInNewContext(`${source.slice(from, to)}\nglobalThis.refresh = refreshAll;`, context);

  const pending = context.refresh();
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(started, ["health", "snapshot"], "health and account snapshot should start together");
  releaseHealth();
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(started.slice(2), ["activity", "balances", "tables", "readModels", "events"]);
  releaseFollowups();
  await pending;
  assert.equal(context.state.refreshInFlight, false);
});
