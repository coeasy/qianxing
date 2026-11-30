'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');

const {
  deriveSeriesValues,
  mount,
  nearestPointIndex,
  visiblePointIndices,
} = require('../../crates/qx-cli/src/report_html/research_chart.js');

function eventTarget(properties = {}) {
  const handlers = new Map();
  return {
    ...properties,
    addEventListener(name, handler) {
      handlers.set(name, handler);
    },
    dispatch(name, event = {}) {
      handlers.get(name)?.(event);
    },
  };
}

function reportDocument(data) {
  const messages = [];
  const context = {
    setTransform() {}, clearRect() {}, beginPath() {}, moveTo() {}, lineTo() {}, stroke() {}, arc() {}, fill() {},
    fillText(message) { messages.push(message); },
  };
  const canvas = eventTarget({
    width: 0,
    height: 0,
    parentElement: {},
    getContext: () => context,
    getBoundingClientRect: () => ({ width: 800, left: 0 }),
  });
  const dataElement = { textContent: JSON.stringify(data) };
  const tip = { hidden: true, style: {}, textContent: '' };
  const count = { textContent: '' };
  const startInput = eventTarget({ value: '' });
  const endInput = eventTarget({ value: '' });
  const reset = eventTarget();
  const controls = ['equity', 'drawdown', 'position'].map((series) =>
    eventTarget({ checked: true, dataset: { series } }));
  const elements = new Map([
    ['research-chart', canvas],
    ['research-chart-data', dataElement],
    ['research-chart-tip', tip],
    ['research-chart-count', count],
    ['research-chart-start', startInput],
    ['research-chart-end', endInput],
    ['research-chart-reset', reset],
  ]);
  return {
    canvas, count, endInput, messages, reset, startInput, tip,
    document: {
      getElementById: (id) => elements.get(id),
      querySelectorAll: () => controls,
    },
  };
}

test('date range includes both UTC boundary days and preserves millisecond identity', () => {
  const points = [
    { ts: '1704067199999' },
    { ts: '1704067200000' },
    { ts: '1704153599999' },
    { ts: '1704153600000' },
  ];

  assert.deepEqual(visiblePointIndices(points, '2024-01-01', '2024-01-01'), {
    indices: [1, 2],
    error: null,
  });
  assert.deepEqual(visiblePointIndices(points, '', ''), {
    indices: [0, 1, 2, 3],
    error: null,
  });
});

test('date range rejects invalid dates and reversed ranges without selecting data', () => {
  const points = [{ ts: '1704067200000' }];
  assert.deepEqual(visiblePointIndices(points, '2024-02-30', ''), {
    indices: [],
    error: '开始日期无效',
  });
  assert.deepEqual(visiblePointIndices(points, '2024-02-02', '2024-02-01'), {
    indices: [],
    error: '开始日期不能晚于结束日期',
  });
});

test('nearest fill association compares large timestamps exactly', () => {
  const points = [
    { ts: '90071992547409920' },
    { ts: '90071992547409924' },
    { ts: '90071992547409928' },
  ];
  assert.equal(nearestPointIndex(points, '90071992547409925'), 1);
  assert.equal(nearestPointIndex(points, '90071992547409926'), 1);
});

test('zero or negative equity bases yield unavailable percentages instead of division by zero', () => {
  const zero = deriveSeriesValues([
    { equity_raw: '0', position_raw: null },
    { equity_raw: '0', position_raw: '5' },
  ]);
  assert.deepEqual(zero.equity, [null, null]);
  assert.deepEqual(zero.drawdown, [null, null]);
  assert.deepEqual(zero.position, [null, 100]);

  const negative = deriveSeriesValues([
    { equity_raw: '-10', position_raw: null },
    { equity_raw: '-20', position_raw: null },
  ]);
  assert.deepEqual(negative.equity, [null, null]);
  assert.deepEqual(negative.drawdown, [null, null]);
});

test('positive equity keeps full precision for the plotted percentage projection', () => {
  const values = deriveSeriesValues([
    { equity_raw: '100000000000000', position_raw: '-20' },
    { equity_raw: '110000000000000', position_raw: '10' },
    { equity_raw: '99000000000000', position_raw: '0' },
  ]);
  assert.deepEqual(values.equity, [0, 10, -1]);
  assert.deepEqual(values.drawdown, [0, 0, -10]);
  assert.deepEqual(values.position, [-100, 50, 0]);
});

test('interactive chart filters fills by their own UTC timestamps and keeps tooltip links in range', () => {
  const oldWindow = global.window;
  const oldResizeObserver = global.ResizeObserver;
  global.window = { devicePixelRatio: 1, addEventListener() {} };
  global.ResizeObserver = undefined;
  try {
    const view = reportDocument({
      points: [
        { ts: '1704067200000', equity_raw: '100', position_raw: '0' },
        { ts: '1704240000000', equity_raw: '110', position_raw: '1' },
      ],
      fills: [
        { ts: '1704153600000', order_id: 'outside-range' },
        { ts: '1704240000000', order_id: 'inside-range' },
      ],
      fill_total: 2,
    });
    mount(view.document);

    view.startInput.value = '2024-01-03';
    view.endInput.value = '2024-01-03';
    view.startInput.dispatch('change');
    assert.match(view.count.textContent, /1\/2 个权益样本/);
    assert.match(view.count.textContent, /抽样成交标记 1\/2 笔全量成交/);

    view.canvas.dispatch('pointermove', { clientX: 799 });
    assert.match(view.tip.textContent, /inside-range/);
    assert.doesNotMatch(view.tip.textContent, /outside-range/);
  } finally {
    if (oldWindow === undefined) delete global.window;
    else global.window = oldWindow;
    if (oldResizeObserver === undefined) delete global.ResizeObserver;
    else global.ResizeObserver = oldResizeObserver;
  }
});
