// Playwright・Puppeteer を既定のビューポートで動かし、画面サイズまわりの CDP 送受信を記録する
// （TASK-133・#1623、ビヘイビア RENDER-8・CDP-2・CDP-3・MS-12）。
//
// 呼び出し元は run.sh（接続先を起動してから実行）。`Emulation.setDeviceMetricsOverride` で受理して
// 無視する項目と値の一覧を、実クライアントが送る値から決めるための入力を作る（推測で項目を足さない）。
// 本スクリプトは収集だけを行い、CDP ハンドラや no-op は足さない（SEC-2・REPAIR-3）。
//
// - 既定のビューポート: Playwright は newContext に viewport を渡さず、Puppeteer は connect に defaultViewport を渡さない
//   （CDP-2・CDP-3 の適合条件から viewport: null・defaultViewport: null を外した状態）。ダウンロードの条件
//   （noDefaults: true・acceptDownloads: false）は CDP-2 のまま変えない
// - 段階: connect →（Playwright のみ newContext）→ newPage → goto(about:blank) → selector(body)。最初の失敗で止める
// - 記録するのは `Emulation.*` と `Browser.getWindowForTarget`・`Browser.setWindowBounds` の送信と、その応答だけ
//   （接続先が Chromium だとブラウザ固有の値が全体に混ざるため、問いに要る範囲へ絞る）。`id`・`sessionId` は
//   落とし、どのセッション宛てかを `session`（browser / newPage）で残す。newPage で作ったページ以外のターゲット宛ては捨てる。`windowId` は `<WINDOW_ID>` へ置き換える
// - 取得方法: 両ライブラリとも 127.0.0.1 の中継（WebSocket）へ接続させ、中継が接続先との送受信を記録する。
//   中継は接続先からの受信を `ws` の maxPayload で組み立て前に打ち切る（ライブラリ内部の受信には上限をかけられないため、
//   ライブラリへ届く前に中継で止める）。`ws` は puppeteer-core の推移的依存（導入済みの版。新しい依存は足さない）
//
// 使い方: node trace.mjs --library playwright|puppeteer --target fandhe-browser|chromium
//         --endpoint http://127.0.0.1:<port> --module-dir <dir> --ws-module-dir <dir> --version <x.y.z> --out <path>
//         [--packages-file <json>] [--stage-timeout-ms N] [--force]

import { createRequire } from "node:module";
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import {
  MAX_RECORDS,
  normalizeString,
  normalizeValue,
  readBodyLimited,
  toJsonl,
  validateDiscoveredWs,
  validateEndpoint,
  validateOutPath,
} from "../playwright-trace/lib.mjs";

const SCHEMA_VERSION = 1;
const WINDOW_ID = "<WINDOW_ID>";
// 段階の後、対象の要求の応答を待つ間隔。待ちの上限は段階の期限（--stage-timeout-ms）と同じ。
const POLL_MS = 50;
// CDP メッセージ 1 件（中継の WebSocket の 1 メッセージ）の上限。接続先が Chromium だと
// Playwright の注入スクリプト（Runtime.evaluate）が playwright-trace の上限（128KiB）を超えるため、こちらは広く取る。
// 中継の両側の maxPayload で組み立て前に打ち切る（無制限確保の防止）。
const MAX_PROTOCOL_LINE_BYTES = 4 * 1024 * 1024;
// 中継の送信待ち（bufferedAmount）の上限。相手が読まないまま送り続けられても抱え込まない。
const MAX_BUFFERED_BYTES = 16 * 1024 * 1024;
// 覚えておくターゲットの件数の上限（newPage のターゲットを Target.attachedToTarget から引くため）。
const MAX_TARGETS = 64;
// 保持する記録の合計バイト数（JSON 化した長さ）の上限。1 件の上限の数倍に留め、件数上限（MAX_RECORDS）との
// 掛け算で数 GiB を抱え込めないようにする。正規化・JSONL 化のコピーもこの量に比例する。
const MAX_TOTAL_RECORD_BYTES = 16 * 1024 * 1024;

/** 記録対象のメソッドか。画面サイズの指定に関わる送信だけに絞る。 */
function isTracked(method) {
  return typeof method === "string" && (method.startsWith("Emulation.") || method === "Browser.getWindowForTarget" || method === "Browser.setWindowBounds");
}

function parseArgs(argv) {
  const keys = ["--library", "--target", "--endpoint", "--module-dir", "--ws-module-dir", "--version", "--out", "--packages-file", "--stage-timeout-ms"];
  const a = { force: false };
  for (let i = 0; i < argv.length; i++) {
    if (argv[i] === "--force") a.force = true;
    else if (keys.includes(argv[i]) && i + 1 < argv.length) a[argv[i].slice(2)] = argv[++i];
    else throw new Error(`unknown argument: ${argv[i]}`);
  }
  if (!["playwright", "puppeteer"].includes(a.library)) throw new Error("--library must be playwright or puppeteer");
  if (!["fandhe-browser", "chromium"].includes(a.target)) throw new Error("--target must be fandhe-browser or chromium");
  if (typeof a["module-dir"] !== "string" || typeof a["ws-module-dir"] !== "string" || typeof a.version !== "string") {
    throw new Error("--module-dir, --ws-module-dir and --version are required");
  }
  a.endpoint = validateEndpoint(a.endpoint ?? "");
  if (a.endpoint.protocol !== "http:") throw new Error("--endpoint must be http://");
  validateOutPath(a.out);
  a.timeout = 10_000;
  if (a["stage-timeout-ms"] !== undefined) {
    const n = Number(a["stage-timeout-ms"]);
    if (!Number.isInteger(n) || n < 1 || n > 60_000) throw new Error("--stage-timeout-ms must be an integer in 1..60000");
    a.timeout = n;
  }
  if (existsSync(a.out) && !a.force) throw new Error(`output exists (use --force to overwrite): ${a.out}`);
  return a;
}

let args;
try {
  args = parseArgs(process.argv.slice(2));
} catch (e) {
  console.error(`error: ${e.message}`);
  process.exit(2);
}

const port = args.endpoint.port;
const host = args.endpoint.hostname;
const origin = `http://${host}:${port}`;
const fatal = (msg) => {
  process.stderr.write(`error: ${msg}; aborting without writing trace\n`);
  process.exit(1);
};

// 生の記録（sessionId 付き）。セッションの種別は newPage の targetId が確定してから書き出し時に決める
// （fandhe-browser は Target.attachedToTarget を Target.createTarget の応答より先に送るため）。
const raw = [];
let rawBytes = 0;
const push = (r) => {
  if (raw.length >= MAX_RECORDS) fatal("record limit exceeded");
  // 追加する前に合計を検査する（1 件の大きさは受信時に MAX_PROTOCOL_LINE_BYTES 以下と確かめ済み）。
  const bytes = Buffer.byteLength(JSON.stringify(r) ?? "");
  if (rawBytes + bytes > MAX_TOTAL_RECORD_BYTES) fatal("total record size limit exceeded");
  rawBytes += bytes;
  raw.push(r);
};
const pending = new Map();
const attached = new Map();
let createTargetId = null;
let newTargetId = null;
let capturing = true;

function onMessage(dir, msg) {
  if (!capturing || msg === null || typeof msg !== "object") return;
  const key = `${msg.sessionId ?? ""}/${msg.id}`;
  if (dir === "send") {
    if (msg.method === "Target.createTarget") createTargetId = key;
    if (isTracked(msg.method)) {
      pending.set(key, { method: msg.method, sessionId: msg.sessionId });
      push({ kind: "cdp", dir, sessionId: msg.sessionId, method: msg.method, params: msg.params });
    }
    return;
  }
  if (key === createTargetId && typeof msg.result?.targetId === "string") newTargetId = msg.result.targetId;
  if (msg.method === "Target.attachedToTarget" && typeof msg.params?.targetInfo?.targetId === "string") {
    if (attached.size >= MAX_TARGETS) fatal("too many attached targets");
    attached.set(msg.params.targetInfo.targetId, msg.params.sessionId);
  }
  if (msg.id !== undefined && pending.has(key)) {
    const { method } = pending.get(key);
    pending.delete(key);
    const body = "error" in msg ? { error: msg.error } : { result: msg.result };
    push({ kind: "cdp", dir, sessionId: msg.sessionId, method, ...body });
  }
}

/** `windowId` を固定表現へ置き換える（Chromium は実行ごとに値が変わる）。 */
function maskWindowId(v) {
  if (Array.isArray(v)) return v.map(maskWindowId);
  if (v !== null && typeof v === "object") {
    return Object.fromEntries(Object.entries(v).map(([k, x]) => [k, k === "windowId" ? WINDOW_ID : maskWindowId(x)]));
  }
  return v;
}

/**
 * 書き出す記録を作る。newPage で作ったページ以外のターゲット宛て（Chromium の起動時のページ等）は捨てる
 * （画面サイズの問いに関わらず、接続先の既存ターゲットの数で順序が揺れるため）。
 */
function finalize() {
  const pageSession = newTargetId === null ? undefined : attached.get(newTargetId);
  return raw.flatMap((r) => {
    if (r.kind !== "cdp") return [r];
    const { sessionId, ...rest } = r;
    if (sessionId !== undefined && sessionId !== pageSession) return [];
    const session = sessionId === undefined ? "browser" : "newPage";
    return [{ kind: "cdp", dir: rest.dir, session, ...normalizeValue(maskWindowId(rest), port, host) }];
  });
}

// 収集側の期限切れだけを表す。接続先が返した CDP エラーの本文で判定しないよう、型で見分ける。
class StageTimeout extends Error {}
const withTimeout = (p, label) => {
  let timer;
  const t = new Promise((_, rej) => {
    timer = setTimeout(() => rej(new StageTimeout(`${label} timed out after ${args.timeout}ms`)), args.timeout);
  });
  return Promise.race([p, t]).finally(() => clearTimeout(timer));
};
let timedOut = null;
async function stage(name, fn) {
  try {
    const v = await withTimeout(fn(), name);
    push({ kind: "stage", name, ok: true });
    return { ok: true, value: v };
  } catch (e) {
    if (e instanceof StageTimeout) timedOut ??= name;
    push({ kind: "stage", name, ok: false, error: normalizeString(String(e.message), port, host) });
    return { ok: false };
  }
}

const req = createRequire(path.join(path.resolve(args["module-dir"]), "noop.js"));
// 中継に使う ws は puppeteer-core の推移的依存（run.sh が導入・検証した版）から引く。
let wsLib;
try {
  wsLib = createRequire(createRequire(path.join(path.resolve(args["ws-module-dir"]), "noop.js")).resolve("puppeteer-core"))("ws");
} catch (e) {
  fatal(`cannot load ws via puppeteer-core in --ws-module-dir: ${e.message}`);
}
let packages = [];
if (args["packages-file"]) {
  try {
    packages = JSON.parse(readFileSync(args["packages-file"], "utf8"));
    if (!Array.isArray(packages) || !packages.every((p) => typeof p === "string")) throw new Error("not a string array");
  } catch (e) {
    fatal(`invalid --packages-file: ${e.message}`);
  }
}

/** WebSocket の 1 メッセージを解析する。大きさは中継の maxPayload が組み立て前に効かせ、ここでは解析の前に再確認する。 */
function parseFrame(data, isBinary) {
  if (isBinary || !Buffer.isBuffer(data) || data.length > MAX_PROTOCOL_LINE_BYTES) fatal("CDP frame is not text or exceeds size limit");
  const text = data.toString("utf8");
  try {
    return { text, msg: JSON.parse(text) };
  } catch (e) {
    fatal(`unparsable CDP frame: ${e.message}`);
  }
}

/**
 * 記録する中継を立てる。先に接続先へつなぎ、127.0.0.1 の空きポートで 1 接続だけ受けて、両方向の送受信を
 * onMessage に渡してから相手へ送る。両側とも maxPayload（組み立て前に打ち切る）・圧縮なし・送信待ちの上限を効かせる。
 * 上限超過・異常は ws が error を出して閉じるので、収集を失敗させる。返り値は中継の URL。
 */
async function startRelay(upstreamUrl) {
  const { WebSocket, WebSocketServer } = wsLib;
  const wsOpts = { maxPayload: MAX_PROTOCOL_LINE_BYTES, perMessageDeflate: false };
  const upstream = new WebSocket(upstreamUrl, wsOpts);
  await new Promise((resolve, reject) => {
    upstream.once("open", resolve);
    upstream.once("error", () => reject(new Error("WebSocket connection to the target failed")));
  });
  const server = new WebSocketServer({ host: "127.0.0.1", port: 0, ...wsOpts });
  await new Promise((resolve, reject) => {
    server.once("listening", resolve);
    server.once("error", reject);
  });
  const forward = (to, text) => {
    if (to.readyState !== WebSocket.OPEN) return;
    to.send(text);
    if (to.bufferedAmount > MAX_BUFFERED_BYTES) fatal("relay send buffer exceeds limit");
  };
  let client = null;
  upstream.on("message", (data, isBinary) => {
    const { text, msg } = parseFrame(data, isBinary);
    // 接続先は要求の前に送ってこない。クライアントが居ない間の受信は行き先が無いため失敗にする。
    if (client === null) fatal("unexpected message from the target before the client connected");
    onMessage("recv", msg);
    forward(client, text);
  });
  upstream.on("error", (e) => {
    if (capturing) fatal(`WebSocket error (target): ${e.message}`);
  });
  upstream.on("close", () => client?.close());
  server.on("connection", (c) => {
    if (client !== null) {
      c.close(1008, "only one client");
      return;
    }
    client = c;
    c.on("message", (data, isBinary) => {
      const { text, msg } = parseFrame(data, isBinary);
      onMessage("send", msg);
      forward(upstream, text);
    });
    c.on("error", (e) => {
      if (capturing) fatal(`WebSocket error (client): ${e.message}`);
    });
    c.on("close", () => upstream.close());
  });
  closeRelay = () => {
    for (const c of server.clients) c.terminate();
    upstream.terminate();
    server.close();
  };
  return `ws://127.0.0.1:${server.address().port}/devtools/browser/relay`;
}
let closeRelay = () => {};

/** /json/version を読み、接続先の製品名（meta に残す）と検証済みの WebSocket URL を返す。 */
async function discover() {
  const res = await fetch(`${origin}/json/version`, { redirect: "manual", signal: AbortSignal.timeout(args.timeout) });
  if (res.status !== 200) throw new Error(`/json/version returned ${res.status}`);
  const body = JSON.parse(await readBodyLimited(res));
  const ws = validateDiscoveredWs(String(body.webSocketDebuggerUrl ?? ""), args.endpoint);
  if (ws.protocol !== "ws:") throw new Error("webSocketDebuggerUrl must be ws://");
  return { browser: String(body.Browser ?? ""), ws: ws.href };
}
let discovered;
try {
  discovered = await discover();
} catch (e) {
  fatal(`discovery failed: ${e.message}`);
}

push({
  kind: "meta",
  schema: SCHEMA_VERSION,
  purpose: "Emulation.* / Browser window CDP traffic with the default viewport (RENDER-8, TASK-133)",
  library: args.library,
  version: args.version,
  target: args.target,
  targetBrowser: discovered.browser,
  packages,
});

let relayUrl;
try {
  relayUrl = await startRelay(discovered.ws);
} catch (e) {
  fatal(`relay setup failed: ${e.message}`);
}

let close = async () => {};
let page;
let newPageOk = false;
if (args.library === "playwright") {
  const { chromium } = req("playwright-core");
  const c = await stage("connect", () => chromium.connectOverCDP(relayUrl, { timeout: args.timeout, noDefaults: true }));
  if (c.ok) {
    close = () => c.value.close();
    const ctx = await stage("newContext", () => c.value.newContext({ acceptDownloads: false }));
    if (ctx.ok) {
      const p = await stage("newPage", () => ctx.value.newPage());
      newPageOk = p.ok;
      if (p.ok) page = { value: p.value, goto: () => p.value.goto("about:blank", { waitUntil: "domcontentloaded" }) };
    }
  }
} else {
  const puppeteer = req("puppeteer-core");
  const c = await stage("connect", () => puppeteer.connect({ browserWSEndpoint: relayUrl }));
  if (c.ok) {
    close = () => c.value.disconnect();
    const p = await stage("newPage", () => c.value.newPage());
    newPageOk = p.ok;
    if (p.ok) page = { value: p.value, goto: () => p.value.goto("about:blank") };
  }
}
// `$` は一致が無ければ null で解決するため、null を段階の失敗にする。
if (page && (await stage("goto", page.goto)).ok) {
  await stage("selector", async () => {
    const body = await page.value.$("body");
    if (body === null) throw new Error("selector did not match: body");
    return body;
  });
}

// 失敗の後に届く応答（並行して送られた要求の応答）も待つ。期限までに届かなければ、応答の欠けた記録を残さず失敗させる。
// 待つのは書き出す送信（ブラウザ宛てと newPage のページ宛て）だけ。finalize で捨てるターゲット宛ては問わない。
const missing = () => {
  const pageSession = newTargetId === null ? undefined : attached.get(newTargetId);
  return [...pending.values()].filter((p) => p.sessionId === undefined || p.sessionId === pageSession).map((p) => p.method);
};
const deadline = Date.now() + args.timeout;
while (missing().length > 0 && Date.now() < deadline) await new Promise((r) => setTimeout(r, POLL_MS));
capturing = false;
if (missing().length > 0) fatal(`no response for: ${missing().join(", ")}`);
// newPage が成功した・作成先の targetId を得たのにセッションを特定できなければ、ページ宛ての記録が
// finalize で全部落ちる。欠けた記録を成功として出さないよう失敗させる。
if ((newPageOk || newTargetId !== null) && (newTargetId === null || attached.get(newTargetId) === undefined)) {
  fatal("could not identify the newPage session (Target.createTarget / Target.attachedToTarget)");
}
await Promise.race([Promise.resolve().then(close).catch(() => {}), new Promise((r) => setTimeout(r, 2000))]);
closeRelay();
if (timedOut) fatal(`stage timed out: ${timedOut}`);

const records = finalize();
if (!records.some((r) => r.kind === "cdp")) fatal("no tracked CDP messages were captured");
writeFileSync(args.out, toJsonl(records), { flag: args.force ? "w" : "wx" });
process.exit(0);
