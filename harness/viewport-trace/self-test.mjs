// harness/viewport-trace のオフライン自己テスト（TASK-133・#1623、ビヘイビア RENDER-8）。
// 実 Playwright・ネットワークは使わない。/json/version だけを返す loopback の HTTP サーバーと、pw:protocol 行を
// 書くだけの偽 playwright-core で trace.mjs を動かし、次を確かめる:
// - 引数の誤りは exit 2
// - newContext に viewport を渡さない（既定のビューポート）。connectOverCDP には noDefaults: true
// - 記録は対象メソッドの送信と応答だけ。newPage のページ以外のターゲット宛ては捨てる。windowId は固定表現になる
// - 書き出す送信の応答が欠けたら記録を残さず失敗する
// - newPage のセッションを特定できなければ記録を残さず失敗する。body が無ければ selector 段階を失敗にする
// - 接続先のエラー本文に「timed out after」があっても、収集側の期限切れとは扱わず段階の失敗として記録する
// 使い方: node self-test.mjs（self-test.sh から呼ぶ）
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { existsSync, mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const TRACE = path.join(path.dirname(fileURLToPath(import.meta.url)), "trace.mjs");
const dir = mkdtempSync(path.join(os.tmpdir(), "viewport-trace-selftest-"));
const server = http.createServer((req, res) => {
  const { port } = server.address();
  res.setHeader("content-type", "application/json");
  res.end(JSON.stringify({ Browser: "Fake/1.0", webSocketDebuggerUrl: `ws://127.0.0.1:${port}/devtools/browser/x` }));
});
await new Promise((r) => server.listen(0, "127.0.0.1", r));
const endpoint = `http://127.0.0.1:${server.address().port}`;

try {
  // 同じプロセスの HTTP サーバーが応答できるよう、子プロセスは非同期で待つ。
  const run = (extra, env = {}) =>
    new Promise((resolve) => {
      const c = spawn(process.execPath, [TRACE, ...extra], { env: { ...process.env, OPTS_LOG: path.join(dir, "opts.log"), ...env } });
      let stderr = "";
      c.stderr.on("data", (d) => (stderr += d));
      c.on("close", (status) => resolve({ status, stderr }));
    });

  // 引数の誤り
  for (const [name, a] of [
    ["bad library", ["--library", "x", "--target", "chromium", "--endpoint", endpoint, "--module-dir", dir, "--version", "0", "--out", path.join(dir, "o")]],
    ["non-loopback", ["--library", "playwright", "--target", "chromium", "--endpoint", "http://example.com:1", "--module-dir", dir, "--version", "0", "--out", path.join(dir, "o")]],
    ["unknown", ["--bogus"]],
  ]) {
    assert.equal((await run(a)).status, 2, name);
    console.log(`ok: ${name} is rejected with exit 2`);
  }

  // 偽 playwright-core: 送受信を pw:protocol 行で書く
  const mod = path.join(dir, "node_modules", "playwright-core");
  mkdirSync(mod, { recursive: true });
  writeFileSync(
    path.join(mod, "index.js"),
    `const fs = require("node:fs");
const rec = (k, v) => fs.appendFileSync(process.env.OPTS_LOG, k + " " + JSON.stringify(v) + "\\n");
const line = (dir, m) => process.stderr.write("t pw:protocol " + (dir === "send" ? "SEND \\u25ba " : "\\u25c0 RECV ") + JSON.stringify(m) + "\\n");
exports.chromium = { connectOverCDP: async (_u, o) => {
  rec("connect", o);
  return {
    newContext: async (c) => { rec("context", c); return { newPage: async () => {
      line("send", { id: 1, method: "Target.createTarget", params: { url: "about:blank" } });
      if (!process.env.OMIT_ATTACH) line("recv", { method: "Target.attachedToTarget", params: { sessionId: "S1", targetInfo: { targetId: "T1" } } });
      line("recv", { id: 1, result: { targetId: "T1" } });
      line("send", { id: 2, method: "Emulation.setUserAgentOverride", params: { userAgent: "" }, sessionId: "S0" });
      line("send", { id: 3, method: "Page.enable", sessionId: "S1" });
      line("send", { id: 4, method: "Browser.setWindowBounds", params: { windowId: 7, bounds: { width: 1 } }, sessionId: "S1" });
      line("send", { id: 5, method: "Emulation.setDeviceMetricsOverride", params: { width: 1, height: 2 }, sessionId: "S1" });
      line("recv", { id: 5, error: { code: -32601, message: "m" }, sessionId: "S1" });
      if (!process.env.OMIT_RECV) line("recv", { id: 4, result: {}, sessionId: "S1" });
      line("recv", { id: 3, result: {}, sessionId: "S1" });
      return { goto: async () => { if (process.env.GOTO_ERR) throw new Error("Protocol error: navigation timed out after 1ms"); return {}; }, $: async () => (process.env.NO_BODY ? null : {}) };
    } }; },
    close: async () => {},
  };
} };
`,
  );
  const out = path.join(dir, "out.jsonl");
  const r = await run(["--library", "playwright", "--target", "fandhe-browser", "--endpoint", endpoint, "--module-dir", dir, "--version", "0.0.0", "--out", out]);
  assert.equal(r.status, 0, r.stderr);

  const opts = readFileSync(path.join(dir, "opts.log"), "utf8");
  assert.match(opts, /^connect .*"noDefaults":true/m);
  assert.match(opts, /^context \{"acceptDownloads":false\}$/m);
  console.log("ok: newContext gets no viewport option (default viewport) and connect gets noDefaults");

  const recs = readFileSync(out, "utf8").trim().split("\n").map((l) => JSON.parse(l));
  assert.equal(recs[0].kind, "meta");
  assert.equal(recs[0].targetBrowser, "Fake/1.0");
  assert.deepEqual(recs.slice(1), [
    { seq: 1, kind: "stage", name: "connect", ok: true },
    { seq: 2, kind: "stage", name: "newContext", ok: true },
    { seq: 3, kind: "cdp", dir: "send", session: "newPage", method: "Browser.setWindowBounds", params: { windowId: "<WINDOW_ID>", bounds: { width: 1 } } },
    { seq: 4, kind: "cdp", dir: "send", session: "newPage", method: "Emulation.setDeviceMetricsOverride", params: { width: 1, height: 2 } },
    { seq: 5, kind: "cdp", dir: "recv", session: "newPage", method: "Emulation.setDeviceMetricsOverride", error: { code: -32601, message: "m" } },
    { seq: 6, kind: "cdp", dir: "recv", session: "newPage", method: "Browser.setWindowBounds", result: {} },
    { seq: 7, kind: "stage", name: "newPage", ok: true },
    { seq: 8, kind: "stage", name: "goto", ok: true },
    { seq: 9, kind: "stage", name: "selector", ok: true },
  ]);
  console.log("ok: only tracked methods of the new page are recorded, with windowId masked");

  assert.equal((await run(["--library", "playwright", "--target", "fandhe-browser", "--endpoint", endpoint, "--module-dir", dir, "--version", "0.0.0", "--out", out])).status, 2);
  console.log("ok: an existing output is not overwritten without --force");

  // 書き出す送信の応答が欠けたら、記録を残さず失敗する（他ターゲット宛ての S0 の応答は無くてよい）
  const out2 = path.join(dir, "out2.jsonl");
  const m = await run(["--library", "playwright", "--target", "fandhe-browser", "--endpoint", endpoint, "--module-dir", dir, "--version", "0.0.0", "--out", out2, "--stage-timeout-ms", "300"], { OMIT_RECV: "1" });
  assert.equal(m.status, 1, m.stderr);
  assert.match(m.stderr, /no response for: Browser\.setWindowBounds;/);
  assert.equal(existsSync(out2), false);
  console.log("ok: a missing response of a recorded send fails without writing the trace");

  const out3 = path.join(dir, "out3.jsonl");
  const a = await run(["--library", "playwright", "--target", "fandhe-browser", "--endpoint", endpoint, "--module-dir", dir, "--version", "0.0.0", "--out", out3], { OMIT_ATTACH: "1" });
  assert.equal(a.status, 1, a.stderr);
  assert.match(a.stderr, /could not identify the newPage session/);
  assert.equal(existsSync(out3), false);
  console.log("ok: an unidentified newPage session fails without writing the trace");

  const out4 = path.join(dir, "out4.jsonl");
  const b = await run(["--library", "playwright", "--target", "fandhe-browser", "--endpoint", endpoint, "--module-dir", dir, "--version", "0.0.0", "--out", out4], { NO_BODY: "1" });
  assert.equal(b.status, 0, b.stderr);
  assert.deepEqual(JSON.parse(readFileSync(out4, "utf8").trim().split("\n").at(-1)), { seq: 9, kind: "stage", name: "selector", ok: false, error: "selector did not match: body" });
  console.log("ok: a null body fails the selector stage");

  const out5 = path.join(dir, "out5.jsonl");
  const g = await run(["--library", "playwright", "--target", "fandhe-browser", "--endpoint", endpoint, "--module-dir", dir, "--version", "0.0.0", "--out", out5], { GOTO_ERR: "1" });
  assert.equal(g.status, 0, g.stderr);
  assert.deepEqual(JSON.parse(readFileSync(out5, "utf8").trim().split("\n").at(-1)), { seq: 8, kind: "stage", name: "goto", ok: false, error: "Protocol error: navigation timed out after 1ms" });
  console.log("ok: a target error mentioning 'timed out after' is recorded as a stage failure, not a collector timeout");
  console.log("viewport-trace self-test: all passed");
} finally {
  server.close();
  rmSync(dir, { recursive: true, force: true });
}
