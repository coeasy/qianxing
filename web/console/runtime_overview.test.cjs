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
    eventDelivery: null,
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

test("runtime event age reports the last browser receipt without claiming source freshness", () => {
  const from = source.indexOf("function runtimeEventDeliveryText(");
  const to = source.indexOf("function noteEventDelivery(", from);
  assert.notEqual(from, -1, "missing runtime event delivery projection");
  assert.notEqual(to, -1, "missing event delivery recorder");
  const context = { Date: { now: () => 2_000 } };
  vm.runInNewContext(`${source.slice(from, to)}\nglobalThis.describe = runtimeEventDeliveryText;`, context);
  assert.equal(context.describe(null), "尚未收到事件");
  assert.equal(context.describe({ receivedAt: "bad" }), "接收时点无效");
  assert.match(context.describe({ receivedAt: 2_500 }), /接收时点超前/);
  assert.equal(
    context.describe({ receivedAt: 1_500, source: "WebSocket event", eventSeq: "42" }),
    "WebSocket event；event_seq=42；500ms 前（浏览器接收时间）",
  );
});

test("accepted WebSocket event frames update the runtime overview receipt", () => {
  const noteStart = source.indexOf("function noteEventDelivery(");
  const noteEnd = source.indexOf("function runtimeOverviewRows(", noteStart);
  const acceptStart = source.indexOf("function acceptEnvelope(");
  const acceptEnd = source.indexOf("function openSocket(", acceptStart);
  assert.notEqual(noteStart, -1, "missing event delivery recorder");
  assert.notEqual(noteEnd, -1, "missing runtime overview projection");
  assert.notEqual(acceptStart, -1, "missing WebSocket envelope adapter");
  assert.notEqual(acceptEnd, -1, "missing WebSocket connection boundary");
  const context = {
    Date: { now: () => 2_000 },
    state: { runtimeOverview: {}, events: [], wsFramesSeen: 0, wsUnknownFrames: [], cursor: null },
    asNumber(value) { return Number.isSafeInteger(Number(value)) ? Number(value) : null; },
    noteMissing() {},
    noteCursor() {},
    renderEvents() {},
    renderRuntimeOverview() {},
  };
  const code = source.slice(noteStart, noteEnd) + source.slice(acceptStart, acceptEnd)
    + "\nglobalThis.accept = acceptEnvelope;";
  vm.runInNewContext(code, context);
  assert.equal(context.accept({ event_seq: 42, data: { kind: "order" } }, "event"), true);
  assert.deepEqual(JSON.parse(JSON.stringify(context.state.runtimeOverview.eventDelivery)), {
    receivedAt: 2_000,
    source: "WebSocket event",
    eventSeq: 42,
  });
});

test("WebSocket event batches render once and retain the newest receipt", () => {
  const noteStart = source.indexOf("function noteEventDelivery(");
  const noteEnd = source.indexOf("function runtimeOverviewRows(", noteStart);
  const acceptStart = source.indexOf("function acceptEnvelope(");
  const acceptEnd = source.indexOf("function openSocket(", acceptStart);
  const handleStart = source.indexOf("function handleFrame(", acceptEnd);
  const handleEnd = source.indexOf("function closeSocket(", handleStart);
  assert.notEqual(noteStart, -1, "missing event delivery recorder");
  assert.notEqual(noteEnd, -1, "missing runtime overview projection");
  assert.notEqual(acceptStart, -1, "missing WebSocket envelope adapter");
  assert.notEqual(handleStart, -1, "missing WebSocket frame dispatcher");
  assert.notEqual(handleEnd, -1, "missing WebSocket close boundary");
  let eventRenders = 0;
  let overviewRenders = 0;
  const context = {
    Date: { now: () => 2_000 },
    WS_FRAME_KINDS: ["connected", "snapshot", "event", "events", "resync_required", "idle_timeout", "server_shutdown"],
    state: { runtimeOverview: {}, events: [], wsFramesSeen: 0, wsUnknownFrames: [], cursor: null },
    asNumber(value) { return Number.isSafeInteger(Number(value)) ? Number(value) : null; },
    noteMissing() {},
    noteCursor() {},
    renderEvents() { eventRenders += 1; },
    renderRuntimeOverview() { overviewRenders += 1; },
  };
  const code = source.slice(noteStart, noteEnd)
    + source.slice(acceptStart, acceptEnd)
    + source.slice(handleStart, handleEnd)
    + "\nglobalThis.handle = handleFrame;";
  vm.runInNewContext(code, context);
  context.handle({ type: "events", data: [
    { event_seq: 41, data: { kind: "order", seq: 41 } },
    { event_seq: 42, data: { kind: "fill", seq: 42 } },
    null,
  ] });

  assert.equal(context.state.events.length, 2);
  assert.deepEqual(context.state.wsUnknownFrames, ["events:非对象"]);
  assert.equal(eventRenders, 1);
  assert.equal(overviewRenders, 1);
  assert.equal(context.state.runtimeOverview.eventDelivery.eventSeq, 42);
});

test("HTTP event polling updates receipt age only when a new event arrives", async () => {
  const noteStart = source.indexOf("function noteEventDelivery(");
  const noteEnd = source.indexOf("function runtimeOverviewRows(", noteStart);
  const refreshStart = source.indexOf("async function refreshEvents()");
  const refreshEnd = source.indexOf("function renderEvents(", refreshStart);
  assert.notEqual(noteStart, -1, "missing event delivery recorder");
  assert.notEqual(noteEnd, -1, "missing runtime overview projection");
  assert.notEqual(refreshStart, -1, "missing HTTP event polling path");
  assert.notEqual(refreshEnd, -1, "missing event renderer boundary");
  const context = {
    API_PATHS: { events: "/events" },
    Date: { now: () => 2_000 },
    state: { cursor: null, events: [], runtimeOverview: { eventDelivery: null } },
    async getJson() { return { ok: true, status: 200, body: [{ seq: 17 }] }; },
    asNumber(value) { return Number.isSafeInteger(Number(value)) ? Number(value) : null; },
    noteMissing() {},
    noteCursor() {},
    renderEvents() {},
    renderRuntimeOverview() {},
  };
  const code = source.slice(noteStart, noteEnd) + source.slice(refreshStart, refreshEnd)
    + "\nglobalThis.refresh = refreshEvents;";
  vm.runInNewContext(code, context);
  await context.refresh();
  assert.deepEqual(JSON.parse(JSON.stringify(context.state.runtimeOverview.eventDelivery)), {
    receivedAt: 2_000,
    source: "HTTP /events 轮询",
    eventSeq: 17,
  });

  context.getJson = async () => ({ ok: true, status: 200, body: [] });
  await context.refresh();
  assert.equal(context.state.runtimeOverview.eventDelivery.eventSeq, 17);
  assert.equal(context.state.events.length, 1);
});

test("runtime overview shows exact reconciliation totals and deployment blockers", () => {
  const rows = overviewRows({
    health: { ok: true, status: 200, body: { status: "ok" } },
    ready: { ok: true, status: 200, body: { ready: true } },
    snapshot: { ok: true, status: 200, body: { header: { account_id: "paper-main", venue_id: "OKX", as_of: 1_500, event_seq: 12 } } },
    eventDelivery: { receivedAt: 1_500, source: "HTTP /events 轮询", eventSeq: 11 },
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
  assert.match(rows.find(([label]) => label === "最近事件")[1], /HTTP \/events 轮询；event_seq=11；500ms 前（浏览器接收时间）/);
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
