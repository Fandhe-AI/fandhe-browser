// Puppeteer 基本操作の段階実行ロジック（TASK-45.2・#481、ビヘイビア CDP-3・MS-4）。
//
// 役割: connect.mjs から呼ばれ、接続 → newPage → goto → セレクタ取得 → 撮影を順に実行して
// 段階別の到達結果（stages）を返す純粋ロジック。puppeteer を注入できるため、
// self-test.mjs が偽クライアントでオフライン検証する。最初の失敗で止め、残りは not_reached。
// UA・フィンガープリントを変えるオプションは渡さない（SEC-2）。
// screenshot 段階は fixtureUrl（ループバック http の fixture ページ）へ遷移してから、表示範囲・fullPage・clip の
// page.screenshot()（Page.captureScreenshot。TASK-135・CDP-8）が PNG を返し、表示範囲は既定の大きさ（800x600）、
// fullPage は幅が同じ、clip は指定した大きさであることを IHDR で確かめる。captureBeyondViewport: false の fullPage は
// ページ全体の画像か ProtocolError のどちらかで、断られた後の撮影が既定の大きさのままであることも見る。about:blank の写しは描画層が http・https 以外として断るため撮れない
// （専用の経路は作らない。RENDER-3）。要素の撮影は cdp が未対応のため試さない。

const MAX_LEN = 500;
export const STAGE_NAMES = ["connect", "newPage", "goto", "selector", "screenshot", "disconnect"];
export const VIEWPORT = { width: 800, height: 600 };
export const CLIP = { x: 40, y: 40, width: 640, height: 200 };

const PNG_SIGNATURE = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];

// PNG の署名と IHDR の幅・高さを読む（画素は見ない）。PNG でなければ ScreenshotMismatch。
export function pngSize(bytes) {
  const b = Buffer.from(bytes ?? []);
  if (b.length < 24 || PNG_SIGNATURE.some((v, i) => b[i] !== v) || b.toString("latin1", 12, 16) !== "IHDR") {
    throw mismatch(`not a PNG (${b.length} bytes)`);
  }
  return { width: b.readUInt32BE(16), height: b.readUInt32BE(20) };
}

function mismatch(message) {
  const e = new Error(message);
  e.name = "ScreenshotMismatch";
  return e;
}

export function toError(err) {
  return {
    name: String(err?.name ?? "Error").slice(0, MAX_LEN),
    message: String(err?.message ?? err).slice(0, MAX_LEN),
  };
}

// 段階を期限と競わせる（イベント待ちで止まる場合の保護）。
// 敗者側（期限後に遅れて reject する段階 promise）は no-op の catch で購読しておく。
// 未処理だと unhandledRejection となり、connect.mjs が結果行を二重に出して stages を失う。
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

// onStage は実行中の段階名の通知（unhandledRejection 時の報告用）。onShot は撮れた画像の通知（大きさの検査の前に呼ぶ）。
// fullPageHeight は fullPage の期待する高さ（省略時は幅だけを見る）。
export async function runStages({
  puppeteer,
  endpoint,
  fixtureUrl,
  fullPageHeight,
  stageTimeoutMs = 10000,
  onStage = () => {},
  onShot = () => {},
}) {
  const stages = STAGE_NAMES.map((name) => ({ name, status: "not_reached", error: null }));
  let browser;
  let page;
  const steps = [
    async () => {
      browser = await puppeteer.connect({
        browserWSEndpoint: endpoint,
        protocolTimeout: stageTimeoutMs,
        // defaultViewport は既定（800x600）のまま。newPage が送る Emulation.setDeviceMetricsOverride・
        // setTouchEmulationEnabled は既定の値だけ受理される（#1623・TASK-133・RENDER-8・SEC-2）。
      });
    },
    async () => {
      page = await browser.newPage();
    },
    // about:blank はネットワーク取得なしで確定遷移として扱われる（SSRF 防御を緩めない）。
    async () => {
      await page.goto("about:blank", { timeout: stageTimeoutMs });
    },
    async () => {
      const el = await page.$("body");
      if (el === null || el === undefined) {
        const e = new Error("selector `body` matched no element");
        e.name = "SelectorNotFound";
        throw e;
      }
    },
    async () => {
      await page.goto(fixtureUrl, { timeout: stageTimeoutMs });
      const viewPng = await page.screenshot();
      onShot("viewport", viewPng);
      const view = pngSize(viewPng);
      if (view.width !== VIEWPORT.width || view.height !== VIEWPORT.height) {
        throw mismatch(`expected ${VIEWPORT.width}x${VIEWPORT.height} got ${view.width}x${view.height}`);
      }
      const fullPng = await page.screenshot({ fullPage: true });
      onShot("full-page", fullPng);
      const full = pngSize(fullPng);
      if (full.width !== VIEWPORT.width) {
        throw mismatch(`expected fullPage width ${VIEWPORT.width} got ${full.width}`);
      }
      if (fullPageHeight !== undefined && full.height !== fullPageHeight) {
        throw mismatch(`expected fullPage height ${fullPageHeight} got ${full.height}`);
      }
      // captureBeyondViewport: false は測った文書の大きさへ setViewport する（#1839）。受理しない大きさなら
      // ProtocolError で断られ、続く撮影は既定の表示範囲のまま。画像が返るならページ全体の大きさ。
      let fitPng = null;
      try {
        fitPng = await page.screenshot({ fullPage: true, captureBeyondViewport: false });
      } catch (e) {
        if (e?.name !== "ProtocolError") throw e;
      }
      if (fitPng === null) {
        const afterPng = await page.screenshot();
        onShot("after-refused", afterPng);
        const after = pngSize(afterPng);
        if (after.width !== VIEWPORT.width || after.height !== VIEWPORT.height) {
          throw mismatch(`expected ${VIEWPORT.width}x${VIEWPORT.height} after refused fullPage got ${after.width}x${after.height}`);
        }
      } else {
        onShot("full-page-fit", fitPng);
        const fit = pngSize(fitPng);
        // 直前の fullPage と同じ大きさを求める。fullPageHeight があれば full はそれと一致済みなので、指定の有無で検査は変わらない。
        if (fit.width !== VIEWPORT.width || fit.height !== full.height) {
          throw mismatch(`expected fitted fullPage ${VIEWPORT.width}x${full.height} got ${fit.width}x${fit.height}`);
        }
      }
      const clipPng = await page.screenshot({ clip: CLIP });
      onShot("clip", clipPng);
      const clip = pngSize(clipPng);
      if (clip.width !== CLIP.width || clip.height !== CLIP.height) {
        throw mismatch(`expected clip ${CLIP.width}x${CLIP.height} got ${clip.width}x${clip.height}`);
      }
    },
  ];
  try {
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
  } finally {
    // 切断は最後の段階。切断が応答しなくても stages を返せるよう期限を設ける。先行段階が
    // 失敗済みなら切断は後始末のみ（失敗・時間切れは先行段階の結果を上書きしない）。
    onStage("disconnect");
    const allOk = stages.slice(0, -1).every((s) => s.status === "ok");
    try {
      if (browser) {
        await withTimeout(Promise.resolve().then(() => browser.disconnect()), stageTimeoutMs);
        if (allOk) stages[stages.length - 1].status = "ok";
      }
    } catch (e) {
      if (allOk) {
        stages[stages.length - 1].status = "failed";
        stages[stages.length - 1].error = toError(e);
      }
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
