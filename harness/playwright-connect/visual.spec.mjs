// 公式の toHaveScreenshot() で見た目を比べる試験（#2047・CDP-8・RENDER-9）。visual.mjs が runner で 2 回に分けて回す。
// 1 回目は stage 1 だけ（--update-snapshots=changed で基準を書く）、2 回目は残り（--update-snapshots=none）。
// fandhe-browser には connectOverCDP でつなぐ。runner の page はブラウザを起動するため使わない。
// 既定の newContext のまま撮る（画面は 1280x720。RENDER-8）。UA・フィンガープリントは変えない（SEC-2）。

import { copyFileSync, existsSync } from "node:fs";
import { createRequire } from "node:module";
import { join } from "node:path";

// runner と同じ導入先から読む（別の写しを読むと runner が test() を受け付けない）。
const { test, expect, chromium } = createRequire(join(process.env.FANDHE_PLAYWRIGHT_MODULE_DIR, "noop.js"))("@playwright/test");

const endpoint = process.env.FANDHE_CDP_WS_ENDPOINT;
const baseUrl = process.env.FANDHE_FIXTURE_URL;
const changedUrl = process.env.FANDHE_CHANGED_URL;
const shotDir = process.env.FANDHE_PLAYWRIGHT_SHOT_DIR;
const SHOT = "page.png";

async function withPage(url, fn) {
  const browser = await chromium.connectOverCDP(endpoint, { noDefaults: true });
  try {
    // runner は指定の無い項目を use の既定で埋める（locale は en-US）。locale は識別面（SEC-2）のため、明示して空のままにする。
    const context = await browser.newContext({ acceptDownloads: false, locale: undefined });
    const page = await context.newPage();
    await page.goto(url, { waitUntil: "load" });
    await fn(page);
  } finally {
    await browser.close();
  }
}

test("stage 1: writes the baseline", async () => {
  await withPage(baseUrl, (page) => expect(page).toHaveScreenshot(SHOT));
});

test("stage 2: same page matches", async () => {
  await withPage(baseUrl, (page) => expect(page).toHaveScreenshot(SHOT));
});

test("stage 3: changed page differs and writes a diff image", async () => {
  // 差を検出して失敗すること自体を確かめるため、失敗を受け取って理由を見る。
  await withPage(changedUrl, async (page) => {
    const error = await expect(page).toHaveScreenshot(SHOT).then(() => null, (e) => e);
    const found = /\d+ pixels \(ratio [\d.]+ of all image pixels\) are different/.exec(error?.message ?? "");
    expect(found?.[0], error?.message ?? "screenshot matched").toBeTruthy();
    console.log(`stage 3: ${found[0]}`);
  });
  for (const kind of ["diff", "actual"]) {
    const found = test.info().attachments.find((a) => a.name.endsWith(`-${kind}.png`));
    expect(found?.path && existsSync(found.path), `${kind} image`).toBe(true);
    copyFileSync(found.path, join(shotDir, `changed-${kind}.png`));
  }
});
