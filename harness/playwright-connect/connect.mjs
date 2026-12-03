// Playwright 接続試験スクリプト（TASK-44.1・#476、ビヘイビア CDP-2・MS-4）。
//
// 役割: テスト基盤（crates/fandhe-browser-cdp/tests/script_harness）が起動した
// fandhe-browser の CDP サーバーへ playwright-core で接続し、結果を stdout の 1 行
// （FANDHE_SCRIPT_RESULT + JSON）で報告する。段階（stages。ロジックは stages.mjs）は
// connect → newContext → newPage → goto → selector。外部 URL へはアクセスしない（fixture URL もループバックのみ許可）。
//
// 入力（環境変数）:
//   FANDHE_CDP_WS_ENDPOINT        ループバックの http:// URL（connectOverCDP は HTTP エンドポイントを取る）
//   FANDHE_PLAYWRIGHT_MODULE_DIR  playwright-core を導入したディレクトリ（node_modules を含む）
//   FANDHE_FIXTURE_URL            goto 先の fixture ページ URL（ループバック http:// のみ。必須。TASK-44.3）
// 実 Servo ホストで撮るとき（real_host.rs。#1806）だけ渡す入力:
//   FANDHE_FIXTURE_HEIGHT         fixture の文書の高さ（px）。fullPage の期待値にする
//   FANDHE_PLAYWRIGHT_SHOT_DIR    撮れた PNG の保存先（既存のディレクトリ）
// UA・フィンガープリントを偽装するオプションは指定しない。

import { writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { join } from "node:path";
import { FIXTURE_EXPECT, runStages, shootElements, toError } from "./stages.mjs";

const PREFIX = "FANDHE_SCRIPT_RESULT ";

// 結果行の書き込み完了まで待つ（完了前の process.exit で結果行が失われないため）。
function emit(result) {
  return new Promise((resolve) => {
    process.stdout.write(`${PREFIX}${JSON.stringify(result)}\n`, () => resolve());
  });
}

function report(ok, step, err) {
  return emit({ ok, step, error: err ? toError(err) : null });
}

let currentStage = "connect";
process.on("unhandledRejection", async (e) => {
  await report(false, currentStage, e);
  process.exit(1);
});

// 接続先・fixture URL がループバック IP リテラルの http:// URL（パスは許可） であることを URL 解析で厳密に検証する
// （前方一致ではユーザー情報でホストを偽装できる）。
function isLoopbackHttpUrl(value) {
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

const endpoint = process.env.FANDHE_CDP_WS_ENDPOINT ?? "";
if (!isLoopbackHttpUrl(endpoint)) {
  await report(false, "connect", new Error("endpoint must be a loopback http:// URL"));
  process.exit(1);
}
// goto 先もループバック http:// に限る（外部・file: へ出さない。SSRF 防止）。パスは許可する。
const fixtureUrl = process.env.FANDHE_FIXTURE_URL ?? "";
if (!isLoopbackHttpUrl(fixtureUrl)) {
  await report(false, "goto", new Error("fixture url must be a loopback http:// URL"));
  process.exit(1);
}
const moduleDir = process.env.FANDHE_PLAYWRIGHT_MODULE_DIR ?? "";
if (moduleDir === "") {
  await report(false, "connect", new Error("FANDHE_PLAYWRIGHT_MODULE_DIR is not set"));
  process.exit(1);
}

// 実ホストは最初の撮影でプロセスを起動するため、段階の期限を延ばす。
const fixtureHeight = Number(process.env.FANDHE_FIXTURE_HEIGHT ?? 0);
const realHost = fixtureHeight > 0 && {
  expect: { ...FIXTURE_EXPECT, fullPage: { width: FIXTURE_EXPECT.viewport.width, height: fixtureHeight } },
  stageTimeoutMs: 60000,
};
const shotDir = process.env.FANDHE_PLAYWRIGHT_SHOT_DIR;
const onShot = (name, png) => {
  if (shotDir) writeFileSync(join(shotDir, `${name}.png`), png);
};

try {
  const { chromium } = createRequire(join(moduleDir, "noop.js"))("playwright-core");
  if (realHost) {
    currentStage = "element";
    await shootElements({ chromium, endpoint, fixtureUrl, timeout: realHost.stageTimeoutMs, onShot });
  }
  const result = await runStages({
    chromium,
    endpoint,
    fixtureUrl,
    onStage: (name) => {
      currentStage = name;
    },
    onShot,
    ...realHost,
  });
  await emit(result);
  process.exit(result.ok ? 0 : 1);
} catch (e) {
  await report(false, currentStage, e);
  process.exit(1);
}
