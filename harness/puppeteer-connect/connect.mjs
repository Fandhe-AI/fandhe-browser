// Puppeteer 接続試験スクリプト（TASK-45.1・#480 / TASK-45.2・#481、ビヘイビア CDP-3・MS-4）。
//
// 役割: テスト基盤（crates/fandhe-browser-cdp/tests/script_harness）が起動した
// fandhe-browser の CDP サーバーへ puppeteer-core で接続し、結果を stdout の 1 行
// （FANDHE_SCRIPT_RESULT + JSON）で報告する。接続 → newPage → goto → セレクタ取得の
// 段階別到達結果（stages。ロジックは stages.mjs）を最終 1 行に載せる。
// 環境変数: FANDHE_CDP_WS_ENDPOINT（ループバックの ws://）・FANDHE_FIXTURE_URL（撮影段階の遷移先。ループバックの
// http:// のみ。必須。TASK-135・CDP-8）。実 Servo ホストで撮るとき（run.sh。#1793）だけ、FANDHE_FIXTURE_HEIGHT（遷移先の
// 文書の高さ。fullPage の期待値）と FANDHE_PUPPETEER_SHOT_DIR（撮れた PNG の保存先。既存のディレクトリ）も渡す。
// UA・フィンガープリントを偽装するオプションは指定しない。

import { writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { join } from "node:path";
import { runStages, toError } from "./stages.mjs";

const PREFIX = "FANDHE_SCRIPT_RESULT ";

// 結果行の書き込み完了（パイプへのフラッシュ）まで待つ Promise を返す。完了前の
// process.exit で結果行が失われないよう、終了前に必ず await する。
function emit(result) {
  return new Promise((resolve) => {
    process.stdout.write(`${PREFIX}${JSON.stringify(result)}\n`, () => resolve());
  });
}

function report(ok, step, err) {
  return emit({ ok, step, error: err ? toError(err) : null });
}

// 実行中の段階名（想定外の reject を正しい段階へ帰属させる）。
let currentStage = "connect";
process.on("unhandledRejection", async (e) => {
  await report(false, currentStage, e);
  process.exit(1);
});

// fixture ページの URL がループバックの http:// であることを確かめる（userinfo・ポートなしを断る）。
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

// 接続先がループバックの ws:// URL であることを URL 解析で厳密に検証する。
// 正規表現の前方一致では `ws://localhost:80@evil.example/` のようにユーザー情報で
// ホストを偽装できるため、hostname・port・userinfo を個別に確認する。
function isLoopbackWsEndpoint(value) {
  let url;
  try {
    url = new URL(value);
  } catch {
    return false;
  }
  if (url.protocol !== "ws:") return false;
  if (url.username !== "" || url.password !== "") return false;
  if (!["localhost", "127.0.0.1", "[::1]"].includes(url.hostname)) return false;
  const port = Number(url.port);
  return url.port !== "" && Number.isInteger(port) && port >= 1 && port <= 65535;
}

const endpoint = process.env.FANDHE_CDP_WS_ENDPOINT ?? "";
if (!isLoopbackWsEndpoint(endpoint)) {
  await report(false, "connect", new Error("endpoint must be a loopback ws:// URL"));
  process.exit(1);
}
// 撮影段階の遷移先もループバック http:// に限る（外部・file: へ出さない。SSRF 防止）。パスは許可する。
const fixtureUrl = process.env.FANDHE_FIXTURE_URL ?? "";
if (!isLoopbackHttpUrl(fixtureUrl)) {
  await report(false, "screenshot", new Error("fixture url must be a loopback http:// URL"));
  process.exit(1);
}

// 実ホストは最初の撮影でプロセスを起動するため、段階の期限を延ばす。
const fullPageHeight = Number(process.env.FANDHE_FIXTURE_HEIGHT ?? 0);
const realHost = fullPageHeight > 0 && { fullPageHeight, stageTimeoutMs: 60000 };
const shotDir = process.env.FANDHE_PUPPETEER_SHOT_DIR;

try {
  const puppeteer = createRequire(import.meta.url)("puppeteer-core");
  const result = await runStages({
    puppeteer,
    endpoint,
    fixtureUrl,
    onStage: (name) => {
      currentStage = name;
    },
    onShot: (name, png) => {
      if (shotDir) writeFileSync(join(shotDir, `${name}.png`), png);
    },
    ...realHost,
  });
  await emit(result);
  process.exit(result.ok ? 0 : 1);
} catch (e) {
  await report(false, currentStage, e);
  process.exit(1);
}
