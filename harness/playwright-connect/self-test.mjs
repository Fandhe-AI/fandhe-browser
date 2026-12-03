// stages.mjs のオフライン自己テスト（TASK-44.1・#476、ビヘイビア CDP-2）。
// 偽 chromium で段階別結果を具体値検証する。Playwright・ネットワーク不要。
import assert from "node:assert/strict";
import { ELEMENT_EXPECT, ELEMENT_PAGES, FIXTURE_EXPECT, runStages, shootElements } from "./stages.mjs";

// PNG の署名と IHDR（幅・高さ）だけのバイト列。
function pngHead(w, h) {
  const b = Buffer.alloc(24);
  Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13]).copy(b);
  b.write("IHDR", 12, "latin1");
  b.writeUInt32BE(w, 16);
  b.writeUInt32BE(h, 20);
  return b;
}

function fake({ failAt, hangAt, lateRejectAt, text = FIXTURE_EXPECT.text, attr = FIXTURE_EXPECT.attribute.value, count = 1, shot = pngHead(1280, 720), full = pngHead(1280, 1440), clip = pngHead(640, 200) } = {}) {
  const calls = { connectArgs: null, contextArgs: null, gotoArgs: null, loadStateArgs: null, attrArgs: null, screenshotArgs: [] };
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
  const locator = {
    count: () => maybe("selector", count),
    first: () => locator,
    textContent: () => maybe("selector", text),
    getAttribute: (n, o) => {
      calls.attrArgs = [n, o];
      return maybe("selector", attr);
    },
  };
  const page = {
    goto: (u, o) => {
      calls.gotoArgs = [u, o];
      return maybe("goto", { status: () => 200 });
    },
    waitForLoadState: (s, o) => {
      calls.loadStateArgs = [s, o];
      return maybe("goto", null);
    },
    locator: (sel) => {
      calls.selector = sel;
      return locator;
    },
    screenshot: (o) => {
      calls.screenshotArgs.push(o);
      return maybe("screenshot", o.fullPage ? full : o.clip ? clip : shot);
    },
  };
  const context = { newPage: () => maybe("newPage", page) };
  const browser = {
    newContext: (o) => {
      calls.contextArgs = o;
      return maybe("newContext", context);
    },
  };
  return {
    calls,
    chromium: {
      connectOverCDP: (url, o) => {
        calls.connectArgs = [url, o];
        return maybe("connect", browser);
      },
    },
  };
}

const statuses = (r) => r.stages.map((s) => `${s.name}:${s.status}`);
const run = (f, ms = 200) =>
  runStages({
    chromium: f.chromium,
    endpoint: "http://127.0.0.1:1",
    fixtureUrl: "http://127.0.0.1:2/index.html",
    stageTimeoutMs: ms,
  });
const ALL = ["connect", "newContext", "newPage", "goto", "selector", "screenshot"];

{
  const f = fake();
  const r = await run(f);
  assert.equal(r.ok, true);
  assert.equal(r.step, "screenshot");
  assert.deepEqual(statuses(r), ALL.map((n) => `${n}:ok`));
  assert.deepEqual(f.calls.screenshotArgs, [
    { timeout: 200 },
    { fullPage: true, timeout: 200 },
    { clip: { x: 96, y: 64, width: 640, height: 200 }, timeout: 200 },
  ]);
  assert.deepEqual(f.calls.gotoArgs, [
    "http://127.0.0.1:2/index.html",
    { waitUntil: "domcontentloaded", timeout: 200 },
  ]);
  assert.deepEqual(f.calls.loadStateArgs, ["load", { timeout: 200 }]);
  assert.equal(f.calls.selector, "#target");
  assert.deepEqual(f.calls.attrArgs, ["data-role", { timeout: 200 }]);
  // 既知の失敗回避オプションが渡ること（harness/playwright-trace/README.md）。
  assert.deepEqual(f.calls.connectArgs, ["http://127.0.0.1:1", { noDefaults: true, timeout: 200 }]);
  assert.deepEqual(f.calls.contextArgs, { acceptDownloads: false });
}
for (const at of ALL) {
  const r = await run(fake({ failAt: at }));
  const i = ALL.indexOf(at);
  const expected = ALL.map((n, k) => `${n}:${k < i ? "ok" : k === i ? "failed" : "not_reached"}`);
  assert.equal(r.ok, false);
  assert.equal(r.step, at);
  assert.deepEqual(statuses(r), expected);
  assert.deepEqual(r.error, { name: "ProtocolError", message: `${at} boom` });
}
{
  const r = await run(fake({ hangAt: "goto" }), 50);
  assert.equal(r.step, "goto");
  assert.equal(r.error.name, "StageTimeout");
  assert.equal(r.error.message, "stage timed out after 50 ms");
}
{
  // 期限後に遅れて reject する段階が unhandledRejection を起こさないこと。
  let unhandled = 0;
  process.on("unhandledRejection", () => {
    unhandled++;
  });
  const r = await run(fake({ lateRejectAt: "newPage" }), 50);
  await new Promise((res) => setTimeout(res, 200));
  assert.equal(unhandled, 0);
  assert.deepEqual(statuses(r), ["connect:ok", "newContext:ok", "newPage:failed", "goto:not_reached", "selector:not_reached", "screenshot:not_reached"]);
}
{
  // セレクタ段階: テキスト不一致・属性不一致・要素なしは具体値のエラーで失敗する。
  let r = await run(fake({ text: "  Bye " }));
  assert.equal(r.step, "selector");
  assert.deepEqual(r.error, { name: "SelectorMismatch", message: 'expected text "Hello fixture" got "Bye"' });
  r = await run(fake({ attr: "other" }));
  assert.deepEqual(r.error, { name: "SelectorMismatch", message: 'expected attribute data-role "greeting" got "other"' });
  r = await run(fake({ attr: null }));
  assert.deepEqual(r.error, { name: "SelectorMismatch", message: 'expected attribute data-role "greeting" got "null"' });
  r = await run(fake({ count: 0 }));
  assert.deepEqual(r.error, { name: "SelectorNotFound", message: "no element matches #target" });
  // 前後の空白は無視する（trim）。
  r = await run(fake({ text: "\n Hello fixture \n" }));
  assert.equal(r.ok, true);
}
{
  // 撮影段階: 表示範囲（1280x720）・fullPage（1280x1440）・clip（640x200）の PNG でなければ具体値のエラーで失敗する。
  for (const [images, message] of [
    [{ shot: pngHead(1280, 800) }, "expected 1280x720 got 1280x800"],
    [{ shot: Buffer.from("not png") }, "not a PNG (7 bytes)"],
    [{ shot: new Uint8Array(0) }, "not a PNG (0 bytes)"],
    [{ full: pngHead(1280, 720) }, "expected 1280x1440 got 1280x720"],
    [{ clip: pngHead(640, 199) }, "expected 640x200 got 640x199"],
  ]) {
    const r = await run(fake(images));
    assert.equal(r.step, "screenshot");
    assert.deepEqual(r.error, { name: "ScreenshotMismatch", message });
  }
}
{
  // 撮れた画像は大きさが期待と違っても onShot に届く（失敗の調査に残すため）。
  const seen = [];
  const r = await runStages({
    chromium: fake({ full: pngHead(1280, 720) }).chromium,
    endpoint: "http://127.0.0.1:1",
    fixtureUrl: "http://127.0.0.1:2/index.html",
    stageTimeoutMs: 200,
    onShot: (name, png) => seen.push([name, png.readUInt32BE(20)]),
  });
  assert.equal(r.step, "screenshot");
  assert.deepEqual(seen, [["viewport", 720], ["full-page", 720]]);
}
{
  const seen = [];
  await runStages({
    chromium: fake().chromium,
    endpoint: "http://127.0.0.1:1",
    fixtureUrl: "http://127.0.0.1:2/index.html",
    stageTimeoutMs: 200,
    onStage: (n) => seen.push(n),
  });
  assert.deepEqual(seen, ALL);
}
{
  // 要素の撮影: 指定なし・既定の newPage の順に撮る。大きさが違う・表示範囲の外の要素が撮れてしまう・別の理由で失敗する、のどれも失敗にする。
  let contexts;
  const shoot = async ({ height = 0, outside = new Error("element does not fit in the viewport") }) => {
    const inside = ELEMENT_EXPECT.map((e) => pngHead(e.width, e.height + height));
    const shots = ELEMENT_PAGES.flatMap(() => [...inside, outside]);
    const screenshot = async () => {
      const next = shots.shift();
      if (next instanceof Error) throw next;
      return next;
    };
    const locator = { first: () => ({ screenshot }), nth: () => ({ screenshot }) };
    const page = { goto: async () => {}, locator: () => locator };
    contexts = [];
    const browser = { newContext: async (o) => (contexts.push(o), { newPage: async () => page }) };
    return shootElements({ chromium: { connectOverCDP: async () => browser } }).then(() => "ok", (e) => e.message);
  };
  assert.equal(await shoot({}), "ok");
  assert.deepEqual(contexts, [{ acceptDownloads: false, viewport: null }, { acceptDownloads: false }]);
  assert.equal(await shoot({ height: 1 }), "expected 1088x36 got 1088x37");
  assert.equal(await shoot({ outside: pngHead(1, 1) }), "element outside the viewport: captured");
  assert.equal(await shoot({ outside: new Error("boom") }), "element outside the viewport: boom");
}
console.log("playwright-connect self-test: all passed");
process.exit(0);
