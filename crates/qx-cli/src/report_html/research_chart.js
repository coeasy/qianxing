(function (factory) {
  const api = factory();
  if (typeof module === 'object' && module.exports) module.exports = api;
  if (typeof document !== 'undefined') api.mount(document);
})(function () {
  'use strict';

  const DAY_MS = 86_400_000n;

  function utcBoundary(value, endOfDay) {
    if (!value) return { value: null, error: null };
    if (!/^\d{4}-\d{2}-\d{2}$/.test(value)) {
      return { value: null, error: '无效' };
    }
    let date;
    try {
      date = new Date(`${value}T00:00:00.000Z`);
      if (!Number.isFinite(date.getTime()) || date.toISOString().slice(0, 10) !== value) {
        return { value: null, error: '无效' };
      }
    } catch (_) {
      return { value: null, error: '无效' };
    }
    const millis = BigInt(date.getTime());
    return { value: endOfDay ? millis + DAY_MS - 1n : millis, error: null };
  }

  function visiblePointIndices(points, startDate, endDate) {
    const start = utcBoundary(startDate, false);
    const end = utcBoundary(endDate, true);
    if (start.error) return { indices: [], error: '开始日期无效' };
    if (end.error) return { indices: [], error: '结束日期无效' };
    if (start.value !== null && end.value !== null && start.value > end.value) {
      return { indices: [], error: '开始日期不能晚于结束日期' };
    }
    const indices = [];
    for (let index = 0; index < points.length; index += 1) {
      const timestamp = BigInt(points[index].ts);
      if (start.value !== null && timestamp < start.value) continue;
      if (end.value !== null && timestamp > end.value) continue;
      indices.push(index);
    }
    return { indices, error: null };
  }

  function nearestPointIndex(points, timestamp) {
    if (!points.length) return -1;
    const target = BigInt(timestamp);
    let low = 0;
    let high = points.length;
    while (low < high) {
      const middle = (low + high) >> 1;
      if (BigInt(points[middle].ts) < target) low = middle + 1;
      else high = middle;
    }
    if (low === 0) return 0;
    if (low >= points.length) return points.length - 1;
    const earlier = target - BigInt(points[low - 1].ts);
    const later = BigInt(points[low].ts) - target;
    return earlier <= later ? low - 1 : low;
  }

  function percentage(numerator, denominator) {
    if (denominator <= 0n) return null;
    return Number((numerator * 1_000_000n) / denominator) / 10_000;
  }

  function deriveSeriesValues(points) {
    if (!points.length) return { equity: [], drawdown: [], position: [] };
    const initial = BigInt(points[0].equity_raw);
    let peak = initial;
    let maxPosition = 0n;
    const equity = [];
    const drawdown = [];
    for (const point of points) {
      const value = BigInt(point.equity_raw);
      if (value > peak) peak = value;
      equity.push(initial > 0n ? percentage(value - initial, initial) : null);
      drawdown.push(peak > 0n ? percentage(value - peak, peak) : null);
      if (point.position_raw !== null) {
        const position = BigInt(point.position_raw);
        const absolute = position < 0n ? -position : position;
        if (absolute > maxPosition) maxPosition = absolute;
      }
    }
    const position = points.map((point) => {
      if (point.position_raw === null || maxPosition === 0n) return null;
      return Number((BigInt(point.position_raw) * 1_000_000n) / maxPosition) / 10_000;
    });
    return { equity, drawdown, position };
  }

  function formatTimestamp(timestamp) {
    const millis = Number(timestamp);
    if (!Number.isSafeInteger(millis) || Math.abs(millis) > 8_640_000_000_000_000) {
      return `${timestamp} ms`;
    }
    return new Date(millis).toLocaleString('zh-CN', { timeZone: 'UTC' });
  }

  function mount(documentRef) {
    const canvas = documentRef.getElementById('research-chart');
    const dataElement = documentRef.getElementById('research-chart-data');
    const tip = documentRef.getElementById('research-chart-tip');
    const count = documentRef.getElementById('research-chart-count');
    if (!canvas || !dataElement || !tip || !count) return;

    let data;
    try {
      data = JSON.parse(dataElement.textContent);
    } catch (_) {
      count.textContent = '图表数据无法读取';
      return;
    }
    const points = Array.isArray(data.points) ? data.points : [];
    const fills = Array.isArray(data.fills) ? data.fills : [];
    const ctx = canvas.getContext('2d');
    if (!ctx) {
      count.textContent = '浏览器无法绘制交互图；静态报告仍可查看';
      return;
    }
    const toggles = [...documentRef.querySelectorAll('[data-series]')];
    const startInput = documentRef.getElementById('research-chart-start');
    const endInput = documentRef.getElementById('research-chart-end');
    const resetButton = documentRef.getElementById('research-chart-reset');
    const values = deriveSeriesValues(points);

    function drawMessage(message, width) {
      ctx.clearRect(0, 0, width, 340);
      ctx.fillStyle = '#667085';
      ctx.font = '13px system-ui';
      ctx.fillText(message, 16, 28);
      canvas._chart = null;
      tip.hidden = true;
    }

    function draw() {
      const rect = canvas.getBoundingClientRect();
      const scale = window.devicePixelRatio || 1;
      const width = Math.max(1, rect.width);
      const height = 340;
      canvas.width = Math.floor(width * scale);
      canvas.height = Math.floor(height * scale);
      ctx.setTransform(scale, 0, 0, scale, 0, 0);
      ctx.clearRect(0, 0, width, height);

      const selection = visiblePointIndices(points, startInput?.value || '', endInput?.value || '');
      const selected = selection.indices;
      const fillSelection = visiblePointIndices(fills, startInput?.value || '', endInput?.value || '');
      const selectedFills = fillSelection.indices.map((index) => fills[index]);
      count.textContent = `${selected.length}/${points.length} 个权益样本 · 当前区间抽样成交标记 ${selectedFills.length}/${data.fill_total} 笔全量成交`;
      if (selection.error) {
        drawMessage(selection.error, width);
        count.textContent = selection.error;
        return;
      }
      if (!selected.length) {
        drawMessage('所选 UTC 日期范围没有权益样本', width);
        return;
      }
      const enabled = toggles.filter((item) => item.checked).map((item) => item.dataset.series);
      if (!enabled.length) {
        drawMessage('请选择至少一条曲线', width);
        return;
      }
      const plotted = enabled.flatMap((key) => selected.map((index) => values[key][index]).filter((value) => value !== null));
      if (!plotted.length) {
        drawMessage('当前区间没有可计算的百分比曲线；精确 raw 值仍在下方明细中', width);
        return;
      }

      const low = Math.min(...plotted, 0);
      const high = Math.max(...plotted, 0);
      const pad = { left: 58, right: 16, top: 14, bottom: 42 };
      const plotWidth = Math.max(1, width - pad.left - pad.right);
      const plotHeight = height - pad.top - pad.bottom;
      const x = (localIndex) => pad.left + localIndex / Math.max(1, selected.length - 1) * plotWidth;
      const y = (value) => pad.top + (high - value) / Math.max(0.0001, high - low) * plotHeight;
      ctx.strokeStyle = '#e5e7eb';
      ctx.fillStyle = '#667085';
      ctx.font = '11px system-ui';
      for (let tick = 0; tick < 5; tick += 1) {
        const value = high - (high - low) * tick / 4;
        const lineY = y(value);
        ctx.beginPath();
        ctx.moveTo(pad.left, lineY);
        ctx.lineTo(width - pad.right, lineY);
        ctx.stroke();
        ctx.fillText(`${value.toFixed(2)}%`, 4, lineY + 4);
      }
      const colors = { equity: '#2563eb', drawdown: '#dc2626', position: '#7c3aed' };
      for (const key of enabled) {
        ctx.beginPath();
        let started = false;
        selected.forEach((sourceIndex, localIndex) => {
          const value = values[key][sourceIndex];
          if (value === null) return;
          if (!started) {
            ctx.moveTo(x(localIndex), y(value));
            started = true;
          } else {
            ctx.lineTo(x(localIndex), y(value));
          }
        });
        ctx.strokeStyle = colors[key];
        ctx.lineWidth = 1.7;
        ctx.stroke();
      }
      const selectedPoints = selected.map((index) => points[index]);
      const fillsByPoint = new Map();
      ctx.fillStyle = '#d97706';
      for (const fill of selectedFills) {
        const localIndex = nearestPointIndex(selectedPoints, fill.ts);
        const sourceIndex = selected[localIndex];
        const orderIds = fillsByPoint.get(sourceIndex) || [];
        orderIds.push(fill.order_id);
        fillsByPoint.set(sourceIndex, orderIds);
        const value = values.equity[sourceIndex];
        if (localIndex === undefined || value === null) continue;
        ctx.beginPath();
        ctx.arc(x(localIndex), y(value), 2.7, 0, Math.PI * 2);
        ctx.fill();
      }
      if (selected.length === 1) {
        const sourceIndex = selected[0];
        for (const key of enabled) {
          const value = values[key][sourceIndex];
          if (value === null) continue;
          ctx.beginPath();
          ctx.arc(x(0), y(value), 3, 0, Math.PI * 2);
          ctx.fillStyle = colors[key];
          ctx.fill();
        }
      }
      ctx.fillStyle = '#667085';
      ctx.textAlign = 'left';
      ctx.fillText(formatTimestamp(points[selected[0]].ts), pad.left, height - 12);
      ctx.textAlign = 'right';
      ctx.fillText(formatTimestamp(points[selected[selected.length - 1]].ts), width - pad.right, height - 12);
      ctx.textAlign = 'left';
      canvas._chart = { values, pad, plotWidth, selected, fillsByPoint };
    }

    canvas.addEventListener('pointermove', (event) => {
      const chart = canvas._chart;
      if (!chart || !chart.selected.length) return;
      const rect = canvas.getBoundingClientRect();
      const localX = event.clientX - rect.left;
      const localIndex = Math.max(0, Math.min(chart.selected.length - 1,
        Math.round((localX - chart.pad.left) / chart.plotWidth * (chart.selected.length - 1))));
      const index = chart.selected[localIndex];
      const point = points[index];
      const linked = chart.fillsByPoint.get(index) || [];
      const show = (value) => value === null ? '不可计算' : `${value.toFixed(3)}%`;
      tip.textContent = `时间（UTC）：${formatTimestamp(point.ts)}\n权益 raw：${point.equity_raw}\n持仓 raw：${point.position_raw ?? '未提供'}\n权益变化：${show(chart.values.equity[index])}\n区间回撤：${show(chart.values.drawdown[index])}\n成交订单：${linked.length ? linked.join(', ') : '无'}`;
      tip.hidden = false;
      tip.style.left = `${Math.max(0, Math.min(Math.max(0, rect.width - 250), localX + 12))}px`;
      tip.style.top = '20px';
    });
    canvas.addEventListener('pointerleave', () => { tip.hidden = true; });
    for (const toggle of toggles) toggle.addEventListener('change', draw);
    startInput?.addEventListener('change', draw);
    endInput?.addEventListener('change', draw);
    resetButton?.addEventListener('click', () => {
      if (startInput) startInput.value = '';
      if (endInput) endInput.value = '';
      draw();
    });
    window.addEventListener('resize', draw);
    if (typeof ResizeObserver !== 'undefined') {
      new ResizeObserver(() => requestAnimationFrame(draw)).observe(canvas.parentElement);
    }
    draw();
  }

  return { deriveSeriesValues, nearestPointIndex, utcBoundary, visiblePointIndices, mount };
});
