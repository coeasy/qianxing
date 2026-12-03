"""Offline interactive HTML for Rust-verified multi-account research batches."""

from __future__ import annotations

import html
import json
import os
import re
import tempfile
from collections.abc import Mapping
from dataclasses import asdict, is_dataclass
from pathlib import Path
from typing import Any

from qianxing.app import read_multi_account_report_v1


MAX_ACCOUNTS = 32
MAX_EQUITY_ROWS_PER_ACCOUNT = 1_000
MAX_FILL_ROWS_PER_ACCOUNT = 200
MAX_INLINE_REPORT_BYTES = 16 * 1024 * 1024
_RAW_INTEGER = re.compile(r"^-?\d+$")


def _escape(value: Any) -> str:
    if value is None:
        text = "—"
    elif isinstance(value, (dict, list, tuple)):
        text = json.dumps(value, ensure_ascii=False, sort_keys=True, default=str)
    else:
        text = str(value)
    return html.escape(text, quote=True)


def _inline_json(value: Any) -> str:
    return (
        json.dumps(value, ensure_ascii=False, separators=(",", ":"), default=str)
        .replace("&", r"\u0026")
        .replace("<", r"\u003c")
        .replace(">", r"\u003e")
        .replace("\u2028", r"\u2028")
        .replace("\u2029", r"\u2029")
    )


def _mapping(value: Any) -> Mapping[str, Any]:
    return value if isinstance(value, Mapping) else {}


def _verified_child(account: Mapping[str, Any], index: int) -> Mapping[str, Any] | None:
    status = account.get("status")
    if status not in {"succeeded", "failed"}:
        raise ValueError(f"multi-account report account[{index}] has an unsupported status")
    child = account.get("report")
    if status == "failed":
        if child is not None:
            raise ValueError(f"failed account[{index}] unexpectedly contains a report")
        return None
    if not isinstance(child, Mapping):
        raise ValueError(f"succeeded account[{index}] is missing its verified report")
    verification = child.get("verification")
    if not isinstance(verification, Mapping) or verification.get("verified") is not True:
        raise ValueError(f"account[{index}] report is not Rust-verified")
    if verification.get("mismatches"):
        raise ValueError(f"account[{index}] report contains verification mismatches")
    equity = child.get("equity")
    fills = child.get("fills")
    if not isinstance(equity, Mapping) or not isinstance(equity.get("rows"), list):
        raise ValueError(f"account[{index}] equity rows are invalid")
    if len(equity["rows"]) > MAX_EQUITY_ROWS_PER_ACCOUNT:
        raise ValueError(f"account[{index}] equity rows exceed their bound")
    if not isinstance(fills, Mapping) or not isinstance(fills.get("rows"), list):
        raise ValueError(f"account[{index}] fill rows are invalid")
    if len(fills["rows"]) > MAX_FILL_ROWS_PER_ACCOUNT:
        raise ValueError(f"account[{index}] fill rows exceed their bound")
    for row_index, row in enumerate(equity["rows"]):
        if not isinstance(row, Mapping) or not _RAW_INTEGER.fullmatch(str(row.get("equity_raw", ""))):
            raise ValueError(f"account[{index}] equity row[{row_index}] has an invalid raw value")
    for row_index, row in enumerate(fills["rows"]):
        if not isinstance(row, Mapping):
            raise ValueError(f"account[{index}] fill row[{row_index}] must be an object")
    return child


def _validate_report(report: Mapping[str, Any]) -> tuple[Mapping[str, Any], list[Mapping[str, Any]]]:
    if report.get("schema_version") != 1:
        raise ValueError("unsupported MultiAccountResearchReport schema_version")
    verification = report.get("verification")
    if not isinstance(verification, Mapping) or verification.get("verified") is not True:
        raise ValueError("multi-account HTML requires a Rust-verified report")
    if verification.get("mismatches"):
        raise ValueError("verified multi-account report contains mismatches")
    summary = report.get("summary")
    if not isinstance(summary, Mapping):
        raise ValueError("multi-account report summary must be an object")
    accounts = report.get("accounts")
    if not isinstance(accounts, list) or not 2 <= len(accounts) <= MAX_ACCOUNTS:
        raise ValueError(f"multi-account report must contain 2..={MAX_ACCOUNTS} accounts")
    succeeded = 0
    failed = 0
    for index, account in enumerate(accounts):
        if not isinstance(account, Mapping):
            raise ValueError(f"multi-account report account[{index}] must be an object")
        child = _verified_child(account, index)
        if child is None:
            failed += 1
        else:
            succeeded += 1
    if summary.get("accounts_total") != len(accounts):
        raise ValueError("multi-account report account total does not match its rows")
    if summary.get("accounts_succeeded") != succeeded or summary.get("accounts_failed") != failed:
        raise ValueError("multi-account report status totals do not match its rows")
    return summary, accounts


def _child_metric(account: Mapping[str, Any], key: str, fallback: Any = None) -> Any:
    child = _mapping(account.get("report"))
    summary = _mapping(child.get("summary"))
    if key == "fills":
        value = summary.get("successful_fills")
        if value is not None:
            return value
        return _mapping(child.get("fills")).get("total", fallback)
    return summary.get(key, fallback)


def _client_projection(accounts: list[Mapping[str, Any]]) -> dict[str, Any]:
    """Keep paths, raw error documents and unused verification metadata out of HTML."""
    projected: list[dict[str, Any]] = []
    equity_keys = ("ts", "equity_raw", "equity_exact")
    fill_keys = ("ts", "order_id", "strategy_id", "qty_raw", "price_raw", "fee_raw")
    for account in accounts:
        child = _mapping(account.get("report"))
        equity = _mapping(child.get("equity"))
        fills = _mapping(child.get("fills"))
        if account.get("status") == "succeeded":
            report_view: dict[str, Any] | None = {
                "instrument": child.get("instrument"),
                "equity": {
                    "total": equity.get("total"),
                    "truncated": equity.get("truncated"),
                    "rows": [
                        {key: row[key] for key in equity_keys if key in row}
                        for row in equity.get("rows", [])
                    ],
                },
                "fills": {
                    "total": fills.get("total"),
                    "truncated": fills.get("truncated"),
                    "rows": [
                        {key: row[key] for key in fill_keys if key in row}
                        for row in fills.get("rows", [])
                    ],
                },
            }
        else:
            report_view = None
        projected.append(
            {
                "account_id": account.get("account_id"),
                "status": account.get("status"),
                "run_id": account.get("run_id"),
                "report": report_view,
            }
        )
    return {"accounts": projected}


def _render_verified_report(report: Mapping[str, Any]) -> str:
    summary, accounts = _validate_report(report)
    payload = _inline_json(_client_projection(accounts))
    if len(payload.encode("utf-8")) > MAX_INLINE_REPORT_BYTES:
        raise ValueError(
            f"multi-account report exceeds the {MAX_INLINE_REPORT_BYTES}-byte HTML payload bound"
        )

    cards = (
        ("批次", report.get("run_id")),
        ("结算币种", report.get("settlement_currency")),
        ("账户总数", summary.get("accounts_total")),
        ("成功 / 失败", f"{summary.get('accounts_succeeded')} / {summary.get('accounts_failed')}"),
        ("成功账户初始资金 raw", summary.get("successful_initial_cash_raw")),
        ("成功成交数", summary.get("successful_fills")),
        ("资金加权收益 bps", summary.get("weighted_return_bps")),
    )
    cards_html = "".join(
        f'<div class="card"><span>{_escape(label)}</span><strong>{_escape(value)}</strong></div>'
        for label, value in cards
    )

    options = ['<option value="">选择账户</option>']
    rows: list[str] = []
    for index, account in enumerate(accounts):
        account_id = account.get("account_id")
        status = account.get("status")
        child = _mapping(account.get("report"))
        child_summary = _mapping(child.get("summary"))
        search_text = " ".join(
            str(value)
            for value in (account_id, account.get("run_id"), child.get("instrument"))
            if value is not None
        )
        options.append(
            f'<option value="{index}">{_escape(account_id)} · {_escape(status)}</option>'
        )
        rows.append(
            f'<tr data-index="{index}" data-status="{_escape(status)}" '
            f'data-search="{_escape(search_text)}">'
            f'<td><button type="button" class="account-select" data-index="{index}">{_escape(account_id)}</button></td>'
            f'<td>{_escape(status)}</td><td><code>{_escape(account.get("run_id"))}</code></td>'
            f'<td>{_escape(child.get("instrument"))}</td><td>{_escape(_child_metric(account, "return_bps"))}</td>'
            f'<td>{_escape(_child_metric(account, "max_drawdown_bps"))}</td>'
            f'<td>{_escape(_child_metric(account, "fills"))}</td>'
            f'<td><code>{_escape(child_summary.get("result_hash"))}</code></td></tr>'
        )

    warnings: list[str] = []
    if summary.get("complete") is not True:
        warnings.append("批次不完整；加权汇总只代表成功账户，不应解释为完整账户表现。")
    if any(
        _mapping(_mapping(account.get("report")).get("equity")).get("truncated")
        or _mapping(_mapping(account.get("report")).get("fills")).get("truncated")
        for account in accounts
        if account.get("status") == "succeeded"
    ):
        warnings.append("权益曲线或成交行经过有界抽样；完整事实仍以已验证的原始产物为准。")
    warning_html = "".join(f'<p class="warning">{_escape(warning)}</p>' for warning in warnings)

    template = """<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>__TITLE__</title><style>
:root{--ink:#17212b;--muted:#61717e;--line:#dbe3e8;--panel:#fff;--bg:#f3f6f8;--accent:#176b87;--warn:#fff4d6}
*{box-sizing:border-box}body{margin:0;background:var(--bg);color:var(--ink);font:14px/1.5 system-ui,"Microsoft YaHei",sans-serif}
main{max-width:1480px;margin:0 auto;padding:26px}h1{font-size:24px;margin:0 0 18px}h2{font-size:18px;margin:0 0 12px}
section{background:var(--panel);border:1px solid var(--line);border-radius:10px;padding:18px;margin:14px 0;box-shadow:0 1px 3px #14202a0a}
.cards{display:grid;grid-template-columns:repeat(auto-fit,minmax(145px,1fr));gap:9px}.card{padding:11px;background:#f7fafb;border:1px solid var(--line);border-radius:8px;min-width:0}
.card span{display:block;color:var(--muted);font-size:12px}.card strong{display:block;overflow-wrap:anywhere;margin-top:4px}
.toolbar{display:flex;gap:12px;align-items:end;flex-wrap:wrap;margin:10px 0}.toolbar label{display:grid;gap:4px;color:var(--muted)}
input,select,button{font:inherit;border:1px solid var(--line);border-radius:6px;padding:7px 9px;background:#fff;color:var(--ink)}
button{cursor:pointer;color:var(--accent)}.scroll{overflow:auto}table{border-collapse:collapse;width:100%;font-size:13px}th,td{text-align:left;border-bottom:1px solid var(--line);padding:8px;vertical-align:top}
th{position:sticky;top:0;background:#f7fafb;color:var(--muted)}code{overflow-wrap:anywhere}.muted{color:var(--muted)}
.warning{background:var(--warn);border-left:4px solid #d69e00;padding:9px 12px;margin:10px 0}
canvas{display:block;width:100%;height:300px}.chart-note{color:var(--muted);font-size:12px}.selected{background:#e8f4f7}
@media(max-width:640px){main{padding:12px}section{padding:12px}.cards{grid-template-columns:repeat(2,minmax(0,1fr))}}
</style></head><body><main>
<h1>牵星多账户研究报告</h1>
<p class="muted">各账户独立运行、独立本金。页面只展示 Rust 复核后的事实；这不是跨账户资金池，也不提供策略级盈亏归因。</p>
<section><div class="cards">__CARDS__</div>__WARNINGS__</section>
<section><h2>账户结果</h2><div class="toolbar">
<label>搜索账户或运行<input id="search" type="search" placeholder="账户、运行 ID 或标的"></label>
<label>状态<select id="statusFilter"><option value="">全部状态</option><option value="succeeded">成功</option><option value="failed">失败</option></select></label>
<label>查看权益曲线<select id="accountSelect">__OPTIONS__</select></label>
<span id="visibleCount" class="muted" aria-live="polite"></span></div>
<div class="scroll"><table id="accounts"><thead><tr><th>账户</th><th>状态</th><th>运行 ID</th><th>标的</th><th>收益 bps</th><th>最大回撤 bps</th><th>成交数</th><th>结果哈希</th></tr></thead><tbody>__ROWS__</tbody></table></div></section>
<section><h2 id="chartTitle">账户权益变化</h2><p id="chartMeta" class="muted">选择成功账户查看其独立权益曲线。</p>
<canvas id="equityChart" aria-label="选中账户权益变化图" role="img"></canvas>
<p class="chart-note">纵轴为相对首个已返回权益样本的变化（bps）；横轴按该账户样本顺序展示，不与其他账户时间轴强行对齐。raw 数值使用 BigInt 计算。</p></section>
<section><h2>成交样本</h2><p id="fillsMeta" class="muted">选择成功账户查看其有界成交样本。</p>
<div class="scroll"><table><thead><tr><th>时间</th><th>订单</th><th>策略</th><th>数量 raw</th><th>价格 raw</th><th>费用 raw</th></tr></thead><tbody id="fillsBody"></tbody></table></div></section>
</main><script type="application/json" id="qx-data">__PAYLOAD__</script><script>
(function(){
"use strict";
const report=JSON.parse(document.getElementById("qx-data").textContent);
const rows=Array.from(document.querySelectorAll("#accounts tbody tr"));
const search=document.getElementById("search");
const statusFilter=document.getElementById("statusFilter");
const accountSelect=document.getElementById("accountSelect");
const visibleCount=document.getElementById("visibleCount");
const chart=document.getElementById("equityChart");
const chartMeta=document.getElementById("chartMeta");
const fillsMeta=document.getElementById("fillsMeta");
const fillsBody=document.getElementById("fillsBody");
function filterRows(){
 const query=search.value.trim().toLocaleLowerCase();
 const status=statusFilter.value;
 let count=0;
 rows.forEach(function(row){
  const shown=(!status||row.dataset.status===status)&&row.dataset.search.toLocaleLowerCase().includes(query);
  row.hidden=!shown;if(shown)count++;
 });
 visibleCount.textContent=count+" / "+rows.length+" 个账户";
}
function clearFills(){
 fillsBody.replaceChildren();
}
function draw(index){
 const ctx=chart.getContext("2d");
 const ratio=window.devicePixelRatio||1;
 const width=Math.max(320,chart.clientWidth);
 const height=300;
 chart.width=Math.round(width*ratio);chart.height=Math.round(height*ratio);
 ctx.setTransform(ratio,0,0,ratio,0,0);ctx.clearRect(0,0,width,height);
 ctx.strokeStyle="#dbe3e8";ctx.lineWidth=1;
 ctx.beginPath();ctx.moveTo(42,18);ctx.lineTo(42,height-30);ctx.lineTo(width-12,height-30);ctx.stroke();
 if(index===""){chartMeta.textContent="选择成功账户查看其独立权益曲线。";fillsMeta.textContent="选择成功账户查看其有界成交样本。";clearFills();return;}
 const account=report.accounts[Number(index)];
 if(!account||account.status!=="succeeded"){chartMeta.textContent="该账户没有成功报告，无法绘制权益曲线。";fillsMeta.textContent="该账户没有成功成交样本。";clearFills();return;}
 const child=account.report||{};
 const points=((child.equity||{}).rows)||[];
 if(points.length<2){chartMeta.textContent="该账户可用权益样本不足，未绘制曲线。";}else{
  try{
   const first=BigInt(points[0].equity_raw);
   if(first<=0n)throw new Error("non-positive starting equity");
   const values=points.map(function(point){return Number((BigInt(point.equity_raw)-first)*10000n/first);});
   if(values.some(function(v){return !Number.isFinite(v);}))throw new Error("invalid chart values");
   let min=Math.min(0,...values),max=Math.max(0,...values);
   if(min===max){min-=1;max+=1;}
   const left=48,right=width-16,top=22,bottom=height-38;
   ctx.strokeStyle="#176b87";ctx.lineWidth=2;ctx.beginPath();
   values.forEach(function(value,i){
    const x=left+(right-left)*(i/(values.length-1));
    const y=bottom-(bottom-top)*((value-min)/(max-min));
    if(i===0)ctx.moveTo(x,y);else ctx.lineTo(x,y);
   });ctx.stroke();
   ctx.fillStyle="#61717e";ctx.font="12px system-ui";
   ctx.fillText(Math.round(max)+" bps",4,top+4);ctx.fillText(Math.round(min)+" bps",4,bottom);
   chartMeta.textContent=account.account_id+" · "+points.length+" 个有界权益点 · 首样本 "+String(points[0].ts??"未知")+"，末样本 "+String(points[points.length-1].ts??"未知");
  }catch(error){chartMeta.textContent="权益值无法安全绘制："+String(error);}
 }
 const fills=((child.fills||{}).rows)||[];
 fillsMeta.textContent=account.account_id+" · 显示 "+fills.length+" 条样本（总数 "+String((child.fills||{}).total??fills.length)+"）"+(((child.fills||{}).truncated)?"；已截断":"");
 clearFills();
 fills.slice().reverse().forEach(function(fill){
  const tr=document.createElement("tr");
  ["ts","order_id","strategy_id","qty_raw","price_raw","fee_raw"].forEach(function(key){
   const td=document.createElement("td");const value=fill[key];
   td.textContent=value===undefined||value===null?"—":String(value);tr.appendChild(td);
  });fillsBody.appendChild(tr);
 });
}
search.addEventListener("input",filterRows);statusFilter.addEventListener("change",filterRows);
accountSelect.addEventListener("change",function(){draw(accountSelect.value);});
document.querySelectorAll(".account-select").forEach(function(button){
 button.addEventListener("click",function(){
  accountSelect.value=button.dataset.index;draw(accountSelect.value);
  rows.forEach(function(row){row.classList.toggle("selected",row.dataset.index===button.dataset.index);});
 });
});
window.addEventListener("resize",function(){if(accountSelect.value!=="")draw(accountSelect.value);});
filterRows();
})();
</script></body></html>"""
    title = f"牵星多账户研究报告 — {_escape(report.get('run_id'))}"
    return (
        template.replace("__TITLE__", title)
        .replace("__CARDS__", cards_html)
        .replace("__WARNINGS__", warning_html)
        .replace("__OPTIONS__", "".join(options))
        .replace("__ROWS__", "".join(rows))
        .replace("__PAYLOAD__", payload)
    )


def render_multi_account_report_html(outcome: Any) -> str:
    """Verify the batch through qx-app, then render its bounded offline report."""
    report = read_multi_account_report_v1(outcome)
    if not isinstance(report, Mapping):
        raise ValueError("Rust multi-account report reader returned a non-object")
    return _render_verified_report(report)


def _as_mapping(value: Any) -> Mapping[str, Any]:
    if is_dataclass(value) and not isinstance(value, type):
        return asdict(value)
    if isinstance(value, Mapping):
        return value
    raise TypeError("multi-account outcome must be a dataclass or mapping")


def _protected_paths(value: Any) -> list[str]:
    protected: set[str] = set()

    def visit(item: Any) -> None:
        if is_dataclass(item) and not isinstance(item, type):
            visit(asdict(item))
        elif isinstance(item, Mapping):
            for key, child in item.items():
                name = str(key)
                if isinstance(child, str) and (name.endswith("_path") or name in {"run_record", "manifest_path"}):
                    protected.add(child)
                elif name == "artifact_locations" and isinstance(child, Mapping):
                    protected.update(str(path) for path in child.values() if isinstance(path, str))
                visit(child)
        elif isinstance(item, (list, tuple)):
            for child in item:
                visit(child)

    visit(value)
    return sorted(protected)


def _default_report_path(outcome: Mapping[str, Any]) -> Path:
    artifact_path = outcome.get("artifact_path")
    if not isinstance(artifact_path, str) or not artifact_path:
        raise ValueError("multi-account outcome has no artifact_path; pass an explicit HTML output path")
    source = Path(artifact_path)
    return source.with_suffix(".report.html") if source.suffix else Path(f"{source}.report.html")


def write_multi_account_report_html(
    outcome: Any,
    output_path: str | os.PathLike[str] | None = None,
) -> Path:
    """Atomically write the verified HTML report without overwriting batch artifacts."""
    outcome_mapping = _as_mapping(outcome)
    target = Path(output_path) if output_path is not None else _default_report_path(outcome_mapping)
    target_key = os.path.normcase(str(target.resolve(strict=False)))
    for source in _protected_paths(outcome):
        if os.path.normcase(str(Path(source).resolve(strict=False))) == target_key:
            raise ValueError(f"HTML report output would overwrite a multi-account artifact: {source}")

    content = render_multi_account_report_html(outcome)
    target.parent.mkdir(parents=True, exist_ok=True)
    temporary: Path | None = None
    try:
        with tempfile.NamedTemporaryFile(
            mode="w",
            encoding="utf-8",
            newline="\n",
            dir=target.parent,
            prefix=f".{target.name}.",
            suffix=".tmp",
            delete=False,
        ) as handle:
            temporary = Path(handle.name)
            handle.write(content)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(temporary, target)
    finally:
        if temporary is not None and temporary.exists():
            temporary.unlink()
    return target


__all__ = ["render_multi_account_report_html", "write_multi_account_report_html"]
