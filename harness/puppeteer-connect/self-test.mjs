// stages.mjs のオフライン自己テスト（TASK-45.2、ビヘイビア CDP-3）。
// 偽 puppeteer で段階別結果を具体値検証する。Puppeteer・ネットワーク不要。
import assert from "node:assert/strict";
import { CLIP, runStages } from "./stages.mjs";

// PNG の署名と IHDR（幅・高さ）だけのバイト列。
function pngHead(w, h) {
  const b = Buffer.alloc(24);
  Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13]).copy(b);
  b.write("IHDR", 12, "latin1");
  b.writeUInt32BE(w, 16);
  b.writeUInt32BE(h, 20);
  return b;
}

function fake({ failAt, nullBody, hangAt, lateRejectAt, hangDisconnect, failDisconnect, shot = pngHead(800, 600), full = pngHead(800, 1500), fit = full, afterRefused = shot, clip = pngHead(640, 200) } = {}) {
  const calls = { disconnect: 0, screenshot: [], goto: [] };
  let refused = false;
  const maybe = async (name, v) => {
    if (hangAt === name) await new Promise(() => {});
    if (lateRejectAt === name) {
      await new Promise((r) => setTimeout(r, 120));
      throw new Error(`${name} late boom`);
    }
    if (failAt === name) {
      const e = new Error(`${name} boom`);
      e.name = "ProtocolError";
      throw e;
    }
    return v;
  };
  const page = {
    goto: (url) => {
      calls.goto.push(url);
      return maybe("goto");
    },
    $: () => maybe("selector", nullBody ? null : {}),
    screenshot: (o) => {
      calls.screenshot.push(o);
      if (o?.captureBeyondViewport === false && fit instanceof Error) {
        refused = true;
        return Promise.reject(fit);
      }
      return maybe("screenshot", o?.clip ? clip : o?.captureBeyondViewport === false ? fit : o?.fullPage ? full : refused ? afterRefused : shot);
    },
  };
  const browser = {
    newPage: () => maybe("newPage", page),
    disconnect: async () => {
      calls.disconnect++;
      if (hangDisconnect) await new Promise(() => {});
      if (failDisconnect) throw new Error("disconnect boom");
    },
  };
  return {
    calls,
    puppeteer: {
      connect: (opts) => {
        calls.connectOpts = opts;
        return maybe("connect", browser);
      },
    },
  };
}

const statuses = (r) => r.stages.map((s) => `${s.name}:${s.status}`);
const FIXTURE_URL = "http://127.0.0.1:2/index.html";
const run = (f, ms = 200) =>
  runStages({ puppeteer: f.puppeteer, endpoint: "ws://127.0.0.1:1/x", fixtureUrl: FIXTURE_URL, stageTimeoutMs: ms });

{
  const f = fake();
  const r = await run(f);
  assert.equal(r.ok, true);
  assert.equal(r.step, "disconnect");
  assert.deepEqual(statuses(r), ["connect:ok", "newPage:ok", "goto:ok", "selector:ok", "screenshot:ok", "disconnect:ok"]);
  assert.equal(f.calls.disconnect, 1);
  // 測定条件: defaultViewport は既定のまま渡さない（RENDER-8）。
  assert.equal("defaultViewport" in f.calls.connectOpts, false);
  assert.equal(f.calls.connectOpts.browserWSEndpoint, "ws://127.0.0.1:1/x");
}
for (const [at, expected] of [
  ["connect", ["connect:failed", "newPage:not_reached", "goto:not_reached", "selector:not_reached", "screenshot:not_reached", "disconnect:not_reached"]],
  ["newPage", ["connect:ok", "newPage:failed", "goto:not_reached", "selector:not_reached", "screenshot:not_reached", "disconnect:not_reached"]],
  ["goto", ["connect:ok", "newPage:ok", "goto:failed", "selector:not_reached", "screenshot:not_reached", "disconnect:not_reached"]],
  ["selector", ["connect:ok", "newPage:ok", "goto:ok", "selector:failed", "screenshot:not_reached", "disconnect:not_reached"]],
  ["screenshot", ["connect:ok", "newPage:ok", "goto:ok", "selector:ok", "screenshot:failed", "disconnect:not_reached"]],
]) {
  const f = fake({ failAt: at });
  const r = await run(f);
  assert.equal(r.ok, false);
  assert.equal(r.step, at);
  assert.deepEqual(statuses(r), expected);
  assert.deepEqual(r.error, { name: "ProtocolError", message: `${at} boom` });
  // connect 失敗時は browser が無いので disconnect は呼ばれない。
  assert.equal(f.calls.disconnect, at === "connect" ? 0 : 1);
}
{
  // 撮影段階: fixture ページ（http）へ遷移してから、表示範囲（引数なし）・fullPage・clip を順に撮る。表示範囲は 800x600、
  // fullPage は幅 800 だけ、clip は指定した大きさを見る。about:blank の写しは描画層が撮らないため、goto 段階の about:blank では撮らない。
  const f = fake();
  await run(f);
  assert.deepEqual(f.calls.goto, ["about:blank", FIXTURE_URL]);
  assert.deepEqual(f.calls.screenshot, [undefined, { fullPage: true }, { fullPage: true, captureBeyondViewport: false }, { clip: CLIP }]);
  for (const [opts, message] of [
    [{ shot: pngHead(1280, 720) }, "expected 800x600 got 1280x720"],
    [{ full: pngHead(1024, 1500) }, "expected fullPage width 800 got 1024"],
    [{ clip: pngHead(800, 600) }, "expected clip 640x200 got 800x600"],
    [{ shot: Buffer.from("not png") }, "not a PNG (7 bytes)"],
    [{ full: new Uint8Array(0) }, "not a PNG (0 bytes)"],
    [{ fit: pngHead(800, 600), full: pngHead(800, 600) }, null],
    [{ fit: pngHead(1024, 1500) }, "expected fitted fullPage 800x1500 got 1024x1500"],
    [{ fit: pngHead(800, 600) }, "expected fitted fullPage 800x1500 got 800x600"],
  ]) {
    const r = await run(fake(opts));
    if (message === null) {
      assert.equal(r.ok, true);
      continue;
    }
    assert.equal(r.step, "screenshot");
    assert.deepEqual(r.error, { name: "ScreenshotMismatch", message });
  }
}
{
  // captureBeyondViewport: false が ProtocolError で断られたら、続く撮影が既定の大きさのままかを見る（#1839）。
  // ProtocolError 以外は失敗のまま返す。
  const refused = Object.assign(new Error("Protocol error (Emulation.setDeviceMetricsOverride): bad size"), { name: "ProtocolError" });
  const f = fake({ fit: refused });
  const ok = await run(f);
  assert.equal(ok.ok, true);
  assert.deepEqual(f.calls.screenshot, [undefined, { fullPage: true }, { fullPage: true, captureBeyondViewport: false }, undefined, { clip: CLIP }]);
  const stuck = await run(fake({ fit: refused, afterRefused: pngHead(1280, 2000) }));
  assert.deepEqual(stuck.error, { name: "ScreenshotMismatch", message: "expected 800x600 after refused fullPage got 1280x2000" });
  const other = await run(fake({ fit: new TypeError("boom") }));
  assert.equal(other.step, "screenshot");
  assert.deepEqual(other.error, { name: "TypeError", message: "boom" });
}
{
  // 高さを渡したときだけ fullPage の高さも見る（実ホスト。#1793）。画像は検査の前に渡す（失敗の調査に使う）。
  for (const [fullPageHeight, error] of [
    [1500, null],
    [2000, { name: "ScreenshotMismatch", message: "expected fullPage height 2000 got 1500" }],
  ]) {
    const shots = [];
    const r = await runStages({
      puppeteer: fake().puppeteer,
      endpoint: "ws://127.0.0.1:1/x",
      fixtureUrl: FIXTURE_URL,
      fullPageHeight,
      stageTimeoutMs: 200,
      onShot: (name, png) => shots.push([name, png.readUInt32BE(20)]),
    });
    assert.deepEqual(r.error, error);
    assert.deepEqual(shots, [["viewport", 600], ["full-page", 1500], ...(error ? [] : [["full-page-fit", 1500], ["clip", 200]])]);
  }
}
{
  const r = await run(fake({ nullBody: true }));
  assert.equal(r.step, "selector");
  assert.equal(r.error.name, "SelectorNotFound");
}
{
  const f = fake({ hangAt: "goto" });
  const r = await run(f, 50);
  assert.equal(r.step, "goto");
  assert.equal(r.error.name, "StageTimeout");
  assert.equal(r.error.message, "stage timed out after 50 ms");
  assert.equal(f.calls.disconnect, 1);
}
{
  // ガード（Promise.race が敗者を購読するため防御的テスト）: 期限後に遅れて reject する段階が unhandledRejection を起こさず、
  // stages（StageTimeout の到達結果）が保持されること。
  let unhandled = 0;
  process.on("unhandledRejection", () => {
    unhandled++;
  });
  const f = fake({ lateRejectAt: "goto" });
  const r = await run(f, 50);
  await new Promise((res) => setTimeout(res, 200));
  assert.equal(unhandled, 0);
  assert.equal(r.step, "goto");
  assert.equal(r.error.name, "StageTimeout");
  assert.deepEqual(statuses(r), ["connect:ok", "newPage:ok", "goto:failed", "selector:not_reached", "screenshot:not_reached", "disconnect:not_reached"]);
}
{
  // 切断が応答しなくても stages を返す（切断にも期限）。
  const f = fake({ failAt: "goto", hangDisconnect: true });
  const r = await run(f, 50);
  assert.equal(r.step, "goto");
  assert.deepEqual(statuses(r), ["connect:ok", "newPage:ok", "goto:failed", "selector:not_reached", "screenshot:not_reached", "disconnect:not_reached"]);
  assert.equal(f.calls.disconnect, 1);
}
{
  // 全段階成功でも切断の失敗・時間切れは成功扱いにしない。
  const r = await run(fake({ failDisconnect: true }));
  assert.equal(r.ok, false);
  assert.equal(r.step, "disconnect");
  assert.deepEqual(r.error, { name: "Error", message: "disconnect boom" });
  const h = await run(fake({ hangDisconnect: true }), 50);
  assert.equal(h.ok, false);
  assert.equal(h.step, "disconnect");
  assert.equal(h.error.name, "StageTimeout");
}
{
  // 切断中も onStage が通知され、想定外の reject が disconnect 段階へ帰属する。
  const seen = [];
  await runStages({
    puppeteer: fake().puppeteer,
    endpoint: "ws://127.0.0.1:1/x",
    fixtureUrl: FIXTURE_URL,
    stageTimeoutMs: 200,
    onStage: (n) => seen.push(n),
  });
  assert.deepEqual(seen, ["connect", "newPage", "goto", "selector", "screenshot", "disconnect"]);
}
console.log("puppeteer-connect self-test: all passed");
process.exit(0);
