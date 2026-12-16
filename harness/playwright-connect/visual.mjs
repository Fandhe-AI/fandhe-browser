// 公式の toHaveScreenshot() で見た目の比較を 3 段回す（#2047・CDP-8・RENDER-9）。real_host.rs が実 Servo ホストで呼ぶ。
// 段: 1. 基準を撮る 2. 同じページで一致する 3. 見出しに 1 文字足したページで差を検出し、差分の画像を書く。
// 入力（環境変数）:
//   FANDHE_CDP_WS_ENDPOINT・FANDHE_FIXTURE_URL  ループバックの http:// URL（それ以外は runner を起動する前に拒否）
//   FANDHE_PLAYWRIGHT_MODULE_DIR                @playwright/test の導入先（visual.sh が検証済みのもの）
//   FANDHE_PLAYWRIGHT_SHOT_DIR                  基準（baseline.png）・変えたページ（changed-actual.png）・差分（changed-diff.png）の保存先
// 終了コード: 0 は 3 段とも通った、1 は失敗。

import { spawnSync } from "node:child_process";
import { copyFileSync, existsSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { isLoopbackHttpUrl } from "./stages.mjs";

function check() {
  const { FANDHE_CDP_WS_ENDPOINT: endpoint = "", FANDHE_FIXTURE_URL: fixtureUrl = "" } = process.env;
  if (!isLoopbackHttpUrl(endpoint)) throw new Error("endpoint must be a loopback http:// URL");
  if (!isLoopbackHttpUrl(fixtureUrl)) throw new Error("fixture url must be a loopback http:// URL");
  for (const name of ["FANDHE_PLAYWRIGHT_MODULE_DIR", "FANDHE_PLAYWRIGHT_SHOT_DIR"]) {
    if (!process.env[name]) throw new Error(`${name} is not set`);
  }
  // 変えたページは real_host.rs が同じ fixture サーバーに置く。
  return new URL("/changed.html", fixtureUrl).href;
}

function run(work, changedUrl) {
  const here = fileURLToPath(new URL(".", import.meta.url));
  const cli = join(process.env.FANDHE_PLAYWRIGHT_MODULE_DIR, "node_modules", "@playwright", "test", "cli.js");
  const env = { ...process.env, FANDHE_VISUAL_WORK: work, FANDHE_CHANGED_URL: changedUrl };
  const runner = (...args) =>
    spawnSync(process.execPath, [cli, "test", "--config", join(here, "visual.config.mjs"), ...args], { env, stdio: "inherit" })
      .status === 0;
  const baseline = join(work, "snapshots", "page.png");
  if (!runner("--update-snapshots=changed", "--grep", "stage 1:") || !existsSync(baseline)) {
    throw new Error("stage 1 (write the baseline) failed");
  }
  copyFileSync(baseline, join(process.env.FANDHE_PLAYWRIGHT_SHOT_DIR, "baseline.png"));
  if (!runner("--update-snapshots=none", "--grep-invert", "stage 1:")) {
    throw new Error("stage 2 (same page matches) or 3 (changed page differs) failed");
  }
}

let work;
try {
  const changedUrl = check();
  work = mkdtempSync(join(tmpdir(), "fandhe-visual-"));
  run(work, changedUrl);
  console.log("playwright visual: 3 stages passed");
} catch (e) {
  console.error(`error: ${e.message}`);
  process.exitCode = 1;
} finally {
  if (work) rmSync(work, { recursive: true, force: true });
}
