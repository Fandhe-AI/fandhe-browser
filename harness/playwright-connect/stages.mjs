// Playwright 基本操作の段階実行ロジック（TASK-44.1、ビヘイビア CDP-2・MS-4）。
//
// 役割: connect.mjs から呼ばれ、connectOverCDP → newContext → newPage → goto → セレクタ取得を順に実行して
// 段階別の到達結果（stages）を返す純粋ロジック。chromium を注入できるため、self-test.mjs と
// contract-sample.mjs が偽クライアントでオフライン検証する。最初の失敗で止め、残りは not_reached。
// goto・セレクタ取得は TASK-44.3。セレクタ段階は FIXTURE_EXPECT（テキスト・属性の具体値）と
// 比較し、不一致は SelectorMismatch の段階失敗で表す（結果行のスキーマは変えない）。UA・フィンガープリントを変える
// オプションは渡さない（SEC-2）。Playwright 既定オプションは Browser.setDownloadBehavior 等で
// 失敗するため noDefaults / acceptDownloads:false を指定する（harness/playwright-trace/README.md）。
// ビューポートは既定（1280x720）のまま。newPage が送る Emulation.setDeviceMetricsOverride は既定の値だけ受理される
// （TASK-133・RENDER-8。docs/decisions/2026-11-25-device-metrics-exception.md）。
// goto 段階は waitUntil: "domcontentloaded" で遷移し、続けて waitForLoadState("load") を待つ。
// DOMContentLoaded の lifecycleEvent を cdp が送ること（CDP-2・CDP-4）の実クライアントでの確認。
// screenshot 段階は表示範囲・fullPage・clip の page.screenshot()（Page.captureScreenshot。TASK-135・CDP-8）が、それぞれ
// 期待どおりの大きさの PNG を返すことを IHDR の幅・高さで確かめる。要素の撮影は shootElements（実 Servo ホストのときだけ）。

const MAX_LEN = 500;
export const STAGE_NAMES = ["connect", "newContext", "newPage", "goto", "selector", "screenshot"];

// fixture ページ（crates/fandhe-browser-cdp/tests/playwright_flow.rs の FIXTURE_HTML）と対応する期待値。
// fullPage の高さは偽の描画層（tests/script_harness/server.rs）が返す値で、fixture の文書の高さではない。
export const FIXTURE_EXPECT = {
  selector: "#target",
  text: "Hello fixture",
  attribute: { name: "data-role", value: "greeting" },
  viewport: { width: 1280, height: 720 },
  fullPage: { width: 1280, height: 1440 },
  clip: { x: 96, y: 64, width: 640, height: 200 },
};

function stageError(name, message) {
  const e = new Error(message);
  e.name = name;
  return e;
}

const PNG_SIGNATURE = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];

// PNG の署名と IHDR の幅・高さを確かめる（画素は見ない）。不一致は ScreenshotMismatch の段階失敗。
export function checkPng(bytes, { width, height }) {
  const b = Buffer.from(bytes ?? []);
  if (b.length < 24 || PNG_SIGNATURE.some((v, i) => b[i] !== v) || b.toString("latin1", 12, 16) !== "IHDR") {
    throw stageError("ScreenshotMismatch", `not a PNG (${b.length} bytes)`);
  }
  const got = `${b.readUInt32BE(16)}x${b.readUInt32BE(20)}`;
  if (got !== `${width}x${height}`) {
    throw stageError("ScreenshotMismatch", `expected ${width}x${height} got ${got}`);
  }
}

// 接続先・fixture URL がループバック IP リテラルの http:// URL（パスは許可） であることを URL 解析で厳密に検証する
// （前方一致ではユーザー情報でホストを偽装できる）。
export function isLoopbackHttpUrl(value) {
  let url;
  try {
    url = new URL(value);
  } catch {
    return false;
  }
  if (url.protocol !== "http:") return false;
  if (url.username !== "" || url.password !== "") return false;
  if (!["127.0.0.1", "[::1]"].includes(url.hostname)) return false;
  const port = Number(url.port);
  return url.port !== "" && Number.isInteger(port) && port >= 1 && port <= 65535;
}

export function toError(err) {
  return {
    name: String(err?.name ?? "Error").slice(0, MAX_LEN),
    message: String(err?.message ?? err).slice(0, MAX_LEN),
  };
}

// 段階を期限と競わせる（イベント待ちで止まる場合の保護）。敗者側の遅延 reject は購読して
// unhandledRejection による結果行の二重出力を防ぐ。
async function withTimeout(promise, ms) {
  promise.catch(() => {});
  let timer;
  const timeout = new Promise((_, reject) => {
    timer = setTimeout(() => {
      const e = new Error(`stage timed out after ${ms} ms`);
      e.name = "StageTimeout";
      reject(e);
    }, ms);
  });
  try {
    return await Promise.race([promise, timeout]);
  } finally {
    clearTimeout(timer);
  }
}

// real_host.html の要素と、撮れる大きさ。outside（y 1600〜2000）だけが下の 2 つの画面の外にある。続く header で、上へ戻ることも確かめる。
// ページは行の高さを px で決まる値にしてある（書体で変わると位置が端数になり、撮れる大きさが 1px 増える）。
export const ELEMENT_EXPECT = [
  { name: "target", selector: "#target", width: 1088, height: 36 },
  { name: "outside", selector: "#end", width: 1280, height: 400 },
  { name: "header", selector: "header", width: 1280, height: 400 },
  { name: "heading", selector: "h2", width: 1088, height: 36 },
];

// newPage の画面の大きさの指定。画面の大きさは全ページで 1 つのため、指定しない方（1280x800）を先に撮る。
export const ELEMENT_PAGES = [
  { name: "no-viewport", options: { viewport: null } },
  { name: "default", options: {} },
];

// どちらの newPage でも、locator.screenshot() が要素の大きさの PNG を返し、画面より大きい要素は失敗することを確かめる
// （CDP-8・#1790・#1874）。
export async function shootElements({ chromium, endpoint, fixtureUrl, timeout, onShot = () => {} }) {
  const browser = await chromium.connectOverCDP(endpoint, { noDefaults: true, timeout });
  for (const { name: pageName, options } of ELEMENT_PAGES) {
    const context = await browser.newContext({ acceptDownloads: false, ...options });
    const page = await context.newPage();
    await page.goto(fixtureUrl, { timeout });
    for (const { name, selector, ...size } of ELEMENT_EXPECT) {
      const png = await page.locator(selector).first().screenshot({ timeout });
      onShot(`element-${pageName}-${name}`, png);
      checkPng(png, size);
    }
    const result = await page.locator("body").first().screenshot({ timeout }).catch(toError);
    if (!result.message?.includes("element does not fit in the viewport")) {
      throw stageError("ScreenshotMismatch", `element larger than the viewport: ${result.message ?? "captured"}`);
    }
  }
}

// onStage は実行中の段階名の通知（unhandledRejection 時の報告用）。onShot は撮れた画像の通知（大きさの検査の前に呼ぶ）。
export async function runStages({
  chromium,
  endpoint,
  fixtureUrl,
  expect = FIXTURE_EXPECT,
  stageTimeoutMs = 10000,
  onStage = () => {},
  onShot = () => {},
}) {
  const stages = STAGE_NAMES.map((name) => ({ name, status: "not_reached", error: null }));
  let browser;
  let context;
  let page;
  const steps = [
    async () => {
      browser = await chromium.connectOverCDP(endpoint, { noDefaults: true, timeout: stageTimeoutMs });
    },
    async () => {
      context = await browser.newContext({ acceptDownloads: false });
    },
    async () => {
      page = await context.newPage();
    },
    async () => {
      const resp = await page.goto(fixtureUrl, { waitUntil: "domcontentloaded", timeout: stageTimeoutMs });
      // 文書取得時のステータスが Response に届くこと（CDP-4）。null は Network イベント未通知。
      if (resp === null || resp === undefined) {
        throw stageError("StatusMismatch", "goto returned no Response (document status not reported)");
      }
      if (resp.status() !== (expect.status ?? 200)) {
        throw stageError("StatusMismatch", `expected status ${expect.status ?? 200} got ${resp.status()}`);
      }
      await page.waitForLoadState("load", { timeout: stageTimeoutMs });
    },
    async () => {
      const locator = page.locator(expect.selector);
      if ((await locator.count()) === 0) {
        throw stageError("SelectorNotFound", `no element matches ${expect.selector}`);
      }
      const text = ((await locator.first().textContent({ timeout: stageTimeoutMs })) ?? "").trim();
      if (text !== expect.text) {
        throw stageError("SelectorMismatch", `expected text "${expect.text}" got "${text}"`);
      }
      const { name, value } = expect.attribute;
      const attr = await locator.first().getAttribute(name, { timeout: stageTimeoutMs });
      if (attr !== value) {
        throw stageError("SelectorMismatch", `expected attribute ${name} "${value}" got "${attr}"`);
      }
    },
    async () => {
      const shots = [
        ["viewport", () => page.screenshot({ timeout: stageTimeoutMs }), expect.viewport],
        ["full-page", () => page.screenshot({ fullPage: true, timeout: stageTimeoutMs }), expect.fullPage],
        ["clip", () => page.screenshot({ clip: expect.clip, timeout: stageTimeoutMs }), expect.clip],
      ];
      for (const [name, take, size] of shots) {
        const png = await take();
        onShot(name, png);
        checkPng(png, size);
      }
    },
  ];
  for (let i = 0; i < steps.length; i++) {
    onStage(stages[i].name);
    try {
      await withTimeout(steps[i](), stageTimeoutMs);
      stages[i].status = "ok";
    } catch (e) {
      stages[i].status = "failed";
      stages[i].error = toError(e);
      break;
    }
  }
  const bad = stages.find((s) => s.status !== "ok");
  const last = stages[stages.length - 1];
  return {
    ok: bad === undefined,
    step: (bad ?? last).name,
    error: bad?.error ?? null,
    stages,
  };
}
