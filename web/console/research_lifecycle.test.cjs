"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const vm = require("node:vm");

const source = fs.readFileSync(path.join(__dirname, "app.js"), "utf8");
const from = source.indexOf("function lifecycleTimestamp(");
const to = source.indexOf("function renderOrderLifecycle(", from);
const renderTo = source.indexOf("function renderResearchEventPage(", from);
assert.notEqual(from, -1, "missing order-lifecycle timestamp and projection helpers");
assert.notEqual(to, -1, "missing order-lifecycle renderer boundary");
assert.notEqual(renderTo, -1, "missing order-lifecycle event-page boundary");

const context = {};
context.tsText = (value) => {
  const raw = BigInt(value);
  if (raw === 0n) return "—";
  if (raw > 8_640_000_000_000_000n) return "Invalid Date";
  return `time:${raw}`;
};
vm.runInNewContext(
  `${source.slice(from, to)}\nglobalThis.orderLifecycle = { buildOrderLifecycleModel, lifecycleEventCategory, lifecycleTimestampText };`,
  context,
);
const plain = (value) => JSON.parse(JSON.stringify(value));

class FakeElement {
  constructor(tagName) {
    this.tagName = tagName;
    this.children = [];
    this.dataset = {};
    this.style = { setProperty() {} };
    this.listeners = new Map();
    this.attributes = {};
    this.events = [];
    this.value = "";
  }

  append(...nodes) { this.children.push(...nodes); }
  replaceChildren(...nodes) { this.children = [...nodes]; }
  addEventListener(type, handler) { this.listeners.set(type, handler); }
  setAttribute(name, value) { this.attributes[name] = value; }
  dispatchEvent(event) { this.events.push(event); }
}

const domNodes = new Map([
  ["research-order-lifecycle", new FakeElement("div")],
  ["research-timeline-filter", new FakeElement("input")],
]);
const renderContext = {
  document: {
    createElement(tagName) { return new FakeElement(tagName); },
    createTextNode(text) { return { textContent: text }; },
  },
  $(id) { return domNodes.get(id); },
  tsText(value) { return `time:${value}`; },
  Event: class { constructor(type, init) { this.type = type; this.bubbles = init?.bubbles ?? false; } },
};
vm.runInNewContext(
  `${source.slice(from, renderTo)}\nglobalThis.renderOrderLifecycle = renderOrderLifecycle;`,
  renderContext,
);

test("order events cluster by exact timestamp and retain lifecycle semantics", () => {
  const model = context.orderLifecycle.buildOrderLifecycleModel([
    { account_id: "main", order_id: "7", event: "Filled", seq: 3, ts: "2000" },
    { account_id: "main", order_id: "7", event: "OrderSubmitted", seq: 1, ts: "1000" },
    { account_id: "main", order_id: "7", event: "Accepted", seq: 2, ts: "1000" },
    { account_id: "main", order_id: "—", event: "MarketQuote", seq: 0, ts: "500" },
  ]);

  assert.equal(model.lanes.length, 1);
  assert.equal(model.lanes[0].account_id, "main");
  assert.equal(model.lanes[0].order_id, "7");
  assert.equal(model.sequence_axis, false);
  assert.deepEqual(plain(model.lanes[0].markers.map((marker) => [marker.position_pct, marker.events.length, marker.category])), [
    [0, 2, "accepted"],
    [100, 1, "filled"],
  ]);
  assert.equal(model.unlinked_events, 1);
  assert.equal(model.hidden_order_groups, 0);
});

test("same-timestamp events use event sequence instead of implying elapsed time", () => {
  const model = context.orderLifecycle.buildOrderLifecycleModel([
    { account_id: "main", order_id: "2", event: "Filled", seq: 3, ts: "9007199254740999" },
    { account_id: "main", order_id: "2", event: "OrderSubmitted", seq: 1, ts: "9007199254740999" },
    { account_id: "main", order_id: "2", event: "Accepted", seq: 2, ts: "9007199254740999" },
  ]);

  assert.equal(model.sequence_axis, true);
  assert.equal(String(model.sequence_start), "1");
  assert.equal(String(model.sequence_end), "3");
  assert.deepEqual(plain(model.lanes[0].markers.map((marker) => marker.position_pct)), [0, 50, 100]);
});

test("identical order IDs in different accounts remain separate lanes", () => {
  const model = context.orderLifecycle.buildOrderLifecycleModel([
    { account_id: "spot", order_id: "5", event: "Accepted", seq: 1, ts: "1000" },
    { account_id: "futures", order_id: "5", event: "Accepted", seq: 2, ts: "2000" },
  ]);

  assert.deepEqual(plain(model.lanes.map((lane) => [lane.account_id, lane.order_id])), [
    ["spot", "5"],
    ["futures", "5"],
  ]);
});

test("the display cap keeps the most recent order groups and reports omitted lanes", () => {
  const rows = [
    { account_id: "main", order_id: "old", event: "Accepted", seq: 1, ts: "1000" },
    { account_id: "main", order_id: "middle", event: "Accepted", seq: 2, ts: "2000" },
    { account_id: "main", order_id: "new", event: "Accepted", seq: 3, ts: "3000" },
  ];
  const model = context.orderLifecycle.buildOrderLifecycleModel(rows, 2);

  assert.deepEqual(plain(model.lanes.map((lane) => lane.order_id)), ["middle", "new"]);
  assert.equal(model.total_order_groups, 3);
  assert.equal(model.hidden_order_groups, 1);
});

test("unlinked and malformed-time events are counted, not guessed into a lane", () => {
  const model = context.orderLifecycle.buildOrderLifecycleModel([
    { account_id: "main", order_id: "—", event: "RiskDecision", seq: 1, ts: "1000" },
    { account_id: "main", order_id: "8", event: "Accepted", seq: 2, ts: "not-a-time" },
    { account_id: "main", order_id: "9", event: "Accepted", seq: 3, ts: "-4" },
  ]);

  assert.equal(model.lanes.length, 0);
  assert.equal(model.unlinked_events, 1);
  assert.equal(model.invalid_timestamp_events, 2);
});

test("order event categories highlight rejection and unresolved reconciliation", () => {
  assert.equal(context.orderLifecycle.lifecycleEventCategory("OrderSubmitted"), "submitted");
  assert.equal(context.orderLifecycle.lifecycleEventCategory("Accepted"), "accepted");
  assert.equal(context.orderLifecycle.lifecycleEventCategory("Filled"), "filled");
  assert.equal(context.orderLifecycle.lifecycleEventCategory("Cancelled"), "cancelled");
  assert.equal(context.orderLifecycle.lifecycleEventCategory("OrderAmended"), "amended");
  assert.equal(context.orderLifecycle.lifecycleEventCategory("OrderStatusReconciled"), "reconciled");
  assert.equal(context.orderLifecycle.lifecycleEventCategory("ReconcileRequired"), "attention");
  assert.equal(context.orderLifecycle.lifecycleEventCategory("Rejected"), "attention");
});

test("zero and out-of-range timestamps remain readable instead of becoming blank or Invalid Date", () => {
  assert.equal(context.orderLifecycle.lifecycleTimestampText(0n), "ts 0");
  assert.equal(context.orderLifecycle.lifecycleTimestampText(9_007_199_254_740_999n), "ts 9007199254740999");
});

test("rendered lifecycle markers are accessible and filter the verified event table", () => {
  const host = domNodes.get("research-order-lifecycle");
  renderContext.renderOrderLifecycle([
    { account_id: "main", order_id: "11", event: "OrderSubmitted", seq: 4, ts: "1000" },
    { account_id: "main", order_id: "11", event: "ReconcileRequired", seq: 5, ts: "2000" },
  ]);

  const lane = host.children.find((node) => node.className === "order-lifecycle-lane");
  assert.ok(lane, "a visual lane is rendered for the explicitly linked order");
  const marker = lane.children[1].children[1];
  assert.equal(marker.tagName, "button");
  assert.equal(marker.dataset.kind, "attention");
  assert.match(marker.attributes["aria-label"], /ReconcileRequired/);

  marker.listeners.get("click")();
  const filter = domNodes.get("research-timeline-filter");
  assert.equal(filter.value, "11");
  assert.equal(filter.events[0].type, "input");
});
