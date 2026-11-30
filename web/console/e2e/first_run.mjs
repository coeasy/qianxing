import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { chromium } from "playwright";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../../..");
const cliPath = process.argv[2] || process.env.QX_CLI_TEST_BINARY;
if (!cliPath) {
  throw new Error("Pass the built qx-cli executable path as the first argument.");
}

const safeName = (value, token) => String(value).replaceAll(token, "[redacted]");

async function unusedLoopbackPort() {
  const listener = net.createServer();
  await new Promise((resolve, reject) => {
    listener.once("error", reject);
    listener.listen(0, "127.0.0.1", resolve);
  });
  const { port } = listener.address();
  await new Promise((resolve, reject) => listener.close((error) => error ? reject(error) : resolve()));
  return port;
}

async function waitForConsole(url, child, getLogs, token) {
  const deadline = Date.now() + 60_000;
  let lastError = "not started";
  while (Date.now() < deadline) {
    if (child.exitCode !== null) {
      throw new Error(`qx-cli exited before becoming ready: ${safeName(getLogs(), token)}`);
    }
    try {
      const response = await fetch(url, { signal: AbortSignal.timeout(1_500) });
      if (response.status === 401 && (await response.text()).includes("console_bootstrap_token_required")) return;
      lastError = `unexpected readiness response ${response.status}`;
    } catch (error) {
      lastError = error.message;
    }
    await new Promise((resolve) => setTimeout(resolve, 200));
  }
  throw new Error(`qx-cli did not become ready (${safeName(lastError, token)}): ${safeName(getLogs(), token)}`);
}

async function stopChild(child) {
  if (child.exitCode !== null || child.signalCode !== null) return;
  const exited = new Promise((resolve) => child.once("exit", resolve));
  child.kill("SIGTERM");
  const graceful = await Promise.race([
    exited.then(() => true),
    new Promise((resolve) => setTimeout(() => resolve(false), 5_000)),
  ]);
  if (!graceful && child.exitCode === null && child.signalCode === null) {
    child.kill("SIGKILL");
    await exited;
  }
}

const tempRoot = await mkdtemp(path.join(os.tmpdir(), "qianxing-console-e2e-"));
const token = randomBytes(48).toString("hex");
const dataRoot = path.join(tempRoot, "api-data");
const artifactRoot = path.join(tempRoot, "artifacts");
const bindPort = await unusedLoopbackPort();
const apiPort = await unusedLoopbackPort();
const base = `http://127.0.0.1:${bindPort}`;
const runtimePath = path.join(tempRoot, "runtime.json");
let child;
let browser;
let logs = "";
const apiStatuses = new Map();
const externalRequests = [];

try {
  const runtime = JSON.parse(await readFile(path.join(repoRoot, "deploy/qianxing.runtime.console.example.json"), "utf8"));
  runtime.api.bind = `127.0.0.1:${apiPort}`;
  runtime.api.console.bind = `127.0.0.1:${bindPort}`;
  runtime.api.console.static_dir = path.join(repoRoot, "web/console");
  runtime.storage.data_dir = path.join(tempRoot, "control-data");
  await writeFile(runtimePath, `${JSON.stringify(runtime, null, 2)}\n`, { flag: "wx" });

  child = spawn(path.resolve(cliPath), ["console", runtimePath], {
    cwd: repoRoot,
    env: {
      ...process.env,
      QX_CONSOLE_BOOTSTRAP_TOKEN: token,
      QX_API_DATA_ROOT: dataRoot,
      QX_API_ARTIFACT_ROOT: artifactRoot,
    },
    stdio: ["ignore", "pipe", "pipe"],
    windowsHide: true,
  });
  const appendLog = (chunk) => {
    logs = `${logs}${chunk.toString("utf8")}`.slice(-24_000);
  };
  child.stdout.on("data", appendLog);
  child.stderr.on("data", appendLog);
  await waitForConsole(`${base}/`, child, () => logs, token);

  const browserChannel = process.env.QX_E2E_BROWSER === "msedge" ? "msedge" : undefined;
  browser = await chromium.launch({ headless: true, ...(browserChannel ? { channel: browserChannel } : {}) });
  const context = await browser.newContext();
  const page = await context.newPage();
  page.on("request", (request) => {
    const requestUrl = new URL(request.url());
    if (!["http:", "https:", "ws:", "wss:"].includes(requestUrl.protocol)) return;
    if (requestUrl.host !== new URL(base).host) externalRequests.push(`${requestUrl.origin}${requestUrl.pathname}`);
    const referer = request.headers().referer || "";
    if (referer.includes(token)) externalRequests.push("referrer-[token]");
  });
  page.on("response", (response) => {
    const request = response.request();
    const url = new URL(response.url());
    if (request.method() === "POST" && [
      "/console/sample-data",
      "/app/validate-dataset",
      "/app/backtest",
      "/app/verify",
    ].includes(url.pathname)) {
      apiStatuses.set(url.pathname, response.status());
    }
  });

  const loginResponse = await page.goto(`${base}/?token=${token}`, { waitUntil: "domcontentloaded" });
  assert.equal(loginResponse?.status(), 200, "one-time bootstrap login serves the console");
  assert.equal(loginResponse.headers()["referrer-policy"], "no-referrer");
  await page.waitForFunction(() => !new URL(location.href).searchParams.has("token"));
  assert.equal(new URL(page.url()).searchParams.has("token"), false, "the address bar must not retain the bootstrap token");

  await page.locator("#connect").click();
  await page.waitForFunction(() => document.querySelector("#conn-state")?.textContent.startsWith("已连接"), null, { timeout: 30_000 });
  await page.locator("#run-console-quickstart").click();
  await page.waitForFunction(
    () => document.querySelector("#console-quickstart-status")?.textContent.includes("教学首跑完成，回测产物复核通过"),
    null,
    { timeout: 60_000 },
  );
  assert.equal(await page.locator("#card-research-report").isVisible(), true, "verified research report is rendered");
  assert.ok(await page.locator("#research-report-table tbody tr").count() > 0, "report contains a backtest row");
  for (const route of ["/console/sample-data", "/app/validate-dataset", "/app/backtest", "/app/verify"]) {
    assert.ok(apiStatuses.has(route), `browser should call ${route}`);
    assert.ok([200, 201].includes(apiStatuses.get(route)), `${route} returned ${apiStatuses.get(route)}`);
  }
  assert.deepEqual(externalRequests, [], `the quickstart must stay on its local origin: ${externalRequests.join(", ")}`);

  const reloadResponse = await page.reload({ waitUntil: "domcontentloaded" });
  assert.equal(reloadResponse?.status(), 200, "the authenticated session can reload without the bootstrap token");
  assert.equal(new URL(page.url()).searchParams.has("token"), false);

  const replayContext = await browser.newContext();
  const replayPage = await replayContext.newPage();
  const replayResponse = await replayPage.goto(`${base}/?token=${token}`, { waitUntil: "domcontentloaded" });
  assert.equal(replayResponse?.status(), 403, "an anonymous browser cannot redeem the one-time token twice");
  assert.match(await replayPage.locator("body").innerText(), /console_bootstrap_token_invalid/);
  await replayContext.close();

  console.log("PASS: browser login, token scrubbing/replay rejection, sample install, dataset validation, backtest, verification, and report rendering");
} catch (error) {
  const message = safeName(error?.stack || error, token);
  throw new Error(`${message}\n${safeName(logs, token)}`);
} finally {
  if (browser) await browser.close();
  if (child) await stopChild(child);
  await rm(tempRoot, { recursive: true, force: true });
}
