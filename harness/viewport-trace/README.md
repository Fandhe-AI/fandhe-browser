# viewport-trace

Playwright・Puppeteer を既定のビューポートで動かしたときに送られる、画面サイズまわりの CDP を集めるハーネス
（TASK-133・Issue #1623、ビヘイビア `RENDER-8`・`CDP-2`・`CDP-3`・MS-12）。
`Emulation.setDeviceMetricsOverride` で受理して無視する項目と値の一覧を、実クライアントが送る値から決める入力にする。
本ハーネスは収集だけを行い、CDP ハンドラや no-op は足さない（`SEC-2`・`REPAIR-3`）。

## 構成

| ファイル | 役割 |
| -------- | ---- |
| `run.sh` | 接続先の起動・playwright-core と puppeteer-core の一時導入・`trace.mjs` の実行・後始末 |
| `trace.mjs` | 実クライアントを段階実行し、対象メソッドの送受信を JSONL に書く |
| `self-test.mjs` | 自己テスト（偽 playwright-core と loopback の偽の接続先。中継と偽の接続先の `ws` は導入した puppeteer-core から引く） |
| `results/<library>-<target>.jsonl` | 収集結果（コミット対象） |

## 使い方

```bash
harness/viewport-trace/run.sh --force                                   # fandhe-browser のみ
harness/viewport-trace/run.sh --force --chromium "<Chromium の実行ファイル>"  # Chromium の参照も取る
harness/viewport-trace/run.sh --self-test                               # 自己テスト（導入の後に self-test.mjs を実行）
```

- 手動専用（npm レジストリへ出る。CI 対象外）。要 node 22 以降・npm・cargo
- `run.sh` は Unix（Linux・macOS）専用。`--chromium` を指定しても `trace_server` を起動し、その Windows 向けの実装は
  `fandhe-browser-profile` の `Profile::open` が未対応（`XOS-7`・#295）のため即座に終了する。Windows（Git Bash 等）では
  導入・ビルドの前に exit 2 で止める（`harness/playwright-trace` と同じ制約）
- 版は `scripts/versions.sh` の `PLAYWRIGHT_VERSION`・`PUPPETEER_VERSION`（exact 固定）。別々の `mktemp -d` へ
  `npm install --no-save --ignore-scripts` で一時導入し、最上位の版と integrity を `harness/endpoint-swap/verify_install.mjs` で検証する。
  導入された全パッケージは結果の `meta.packages` に残す
- 接続先は 2 種類。ライブラリごとに新しく起動する
  - `fandhe-browser`: cdp crate の `examples/trace_server`（一時プロファイル・127.0.0.1 の空きポート）
  - `chromium`: 一時プロファイルの headless Chromium（既定の UA のまま）。fandhe-browser では未実装の応答で止まる段階の先
    （`goto`・`selector`）でも追加の送信が無いことを確かめる参照
- 段階は `connect` →（Playwright のみ `newContext`）→ `newPage` → `goto`（`about:blank`）→ `selector`（`body`）。最初の失敗で止める
- 既定のビューポートにするため、Playwright は `newContext` に `viewport` を渡さず、Puppeteer は `connect` に `defaultViewport` を渡さない。
  ダウンロードの条件（`noDefaults: true`・`acceptDownloads: false`）は `CDP-2` のまま
- 取得方法: 両ライブラリとも `trace.mjs` が 127.0.0.1 の空きポートに立てる中継（WebSocket。1 接続だけ）へ接続させ、
  中継が接続先との送受信を記録する。`ws` は puppeteer-core の推移的依存（導入済みの版。新しい依存は足さない）
- 上限: 超えたら記録を残さず失敗する。ライブラリ内部の受信には上限をかけられないため、接続先からの受信は中継で止める
  - 中継の両側の `maxPayload` で CDP メッセージ 1 件 4 MiB（組み立て前に打ち切る。圧縮なし）
  - 中継の送信待ち（`bufferedAmount`）16 MiB
  - 記録 1024 件・記録の合計 16 MiB
- `newPage` が成功したのに新規ページのセッションを特定できない場合と、`selector` で
  `body` が見つからない場合も失敗として扱う

## JSONL スキーマ（schema 1）

1 行 1 レコード・LF 固定。`seq`（0 始まりの連番）と `kind` を持つ。

| kind | 項目 | 内容 |
| ---- | ---- | ---- |
| `meta` | `schema`・`purpose`・`library`・`version`・`target`・`targetBrowser`・`packages` | 先頭 1 行。`targetBrowser` は `/json/version` の `Browser` |
| `stage` | `name`・`ok`（失敗時 `error`） | 段階の成否 |
| `cdp` | `dir`（`send` / `recv`）・`session`（`browser` / `newPage`）・`method`・`params` / `result` / `error` | 対象メソッドの送信とその応答 |

- 対象メソッドは `Emulation.*`・`Browser.getWindowForTarget`・`Browser.setWindowBounds` だけ（Chromium だとブラウザ固有の値が全体に混ざるため、問いに要る範囲へ絞る）
- `newPage` で作ったページ以外のターゲット宛て（Chromium の起動時のページへの `Emulation.setUserAgentOverride` 等）は捨てる
- `id`・`sessionId` は落とし、`windowId` は `<WINDOW_ID>`、ポートは `<PORT>` へ置き換える。2 回の実行で同一内容になることを確認した
- ただし段階が失敗した後に届く並行要求の応答は、その段階の記録との前後が実行ごとに入れ替わり得る
  （`puppeteer-fandhe-browser.jsonl` の `newPage` と `Emulation.setTouchEmulationEnabled` の応答）

## 収集結果（2026-11-25・macOS・Playwright 1.63.0・Puppeteer 25.12.0・Chrome 158.0.8127.37）

### Playwright（既定のビューポート 1280x720）

`newPage` のページのセッションに次を送る。`goto`・`selector` では追加の送信が無い（Chromium で確認）。

| メソッド | 送る値 | fandhe-browser の現状 | Chromium |
| -------- | ------ | --------------------- | -------- |
| `Browser.getWindowForTarget` | 引数なし | `-32601`。Playwright は失敗を握りつぶして進む | 成功。続けて `Browser.setWindowBounds`（`bounds: {width: 1280, height: 720}`）を送る |
| `Emulation.setFocusEmulationEnabled` | `{enabled: true}` | `{}`（受理済み。TASK-43.3m） | `{}` |
| `Emulation.setDeviceMetricsOverride` | `{mobile: false, width: 1280, height: 720, screenWidth: 1280, screenHeight: 720, deviceScaleFactor: 1, screenOrientation: {angle: 0, type: "landscapePrimary"}}` | `-32601`。`newPage` が失敗する | `{}` |
| `Emulation.setEmulatedMedia` | `{media: "", features: [既定 4 件]}` | `{}`（受理済み。TASK-43.3m） | `{}` |

`Browser.setWindowBounds` は `Browser.getWindowForTarget` が成功したときだけ送られる。fandhe-browser では送られない。

### Puppeteer（既定のビューポート 800x600）

`newPage` のページのセッションに次の 2 件を並行して送る。`goto`・`selector` では追加の送信が無い（Chromium で確認）。

| メソッド | 送る値 | fandhe-browser の現状 | Chromium |
| -------- | ------ | --------------------- | -------- |
| `Emulation.setDeviceMetricsOverride` | `{mobile: false, width: 800, height: 600, deviceScaleFactor: 1, screenOrientation: {angle: 0, type: "portraitPrimary"}}` | `-32601`。`newPage` が失敗する | `{}` |
| `Emulation.setTouchEmulationEnabled` | `{enabled: false}` | `-32601` | `{}` |

- `screenWidth`・`screenHeight` は送らない
- `screenOrientation` は幅と高さによらない。Puppeteer は `isLandscape` が偽なら `{angle: 0, type: "portraitPrimary"}`、
  真なら `{angle: 90, type: "landscapePrimary"}` を送る（puppeteer-core 25.12.0 の `EmulationManager` の `#applyViewport`）。
  800x600 は横長だが `portraitPrimary` になる
- 2 件は `Promise.all` で待つため、`Emulation.setTouchEmulationEnabled` が失敗しても `newPage` は失敗する（同じ `#applyViewport`）

## 受理して無視する値の一覧（TASK-133 の 2 本目・3 本目の入力）

上の事実から、既定のビューポートの Playwright・Puppeteer を通すのに要る範囲だけを挙げる。ここに無い値は足さない。

| メソッド・項目 | 受理する値 | 扱い | `RENDER-8` の本文との関係 |
| -------------- | ---------- | ---- | ------------------------- |
| `setDeviceMetricsOverride` の `width`・`height` | 上下限内の整数（上限 16,384） | 描画と撮影に効かせる | 本文どおり |
| `mobile` | `false` | 受理して無視 | 本文どおり |
| `deviceScaleFactor` | `1`（両者とも 1 を送る） | 受理して無視 | 本文は 0 または 1 |
| `screenWidth`・`screenHeight` | 無い（Puppeteer）・`width`・`height` と同じ（Playwright） | 受理して無視 | 本文は「無い・0・同じ」 |
| `screenOrientation` | 無い・`{angle: 0, type: "landscapePrimary"}` で横長（Playwright）・`{angle: 0, type: "portraitPrimary"}`（Puppeteer。幅と高さによらない） | 受理して無視 | **食い違い 1**（下記） |
| `Emulation.setTouchEmulationEnabled` | `{enabled: false}` | 受理して無視 | **食い違い 2**（下記） |
| `Browser.getWindowForTarget`・`Browser.setWindowBounds` | — | `-32601` のまま（Playwright は失敗しても進む） | 本文に記載なし。足さない |

倍率 `0` と画面サイズ `0` は両者とも送らない。本文は受理するとしているが、トレースに無いため一覧に入れていない（食い違い 3）。

### `RENDER-8` の本文と食い違う点（オーナー判断待ち）

1. **Puppeteer の `screenOrientation`**: 本文は「幅と高さから決まる向き（`landscapePrimary` か `portraitPrimary`）で `angle: 0`」を受理するとしている。
   Puppeteer は 800x600（横長）でも `{angle: 0, type: "portraitPrimary"}` を送るため、本文どおりだと `-32602` になり、
   既定のビューポートの Puppeteer が `newPage` で失敗する（TASK-133 の受け入れ条件を満たせない）
2. **`Emulation.setTouchEmulationEnabled` の `{enabled: false}`**: 本文は「タッチ系」を `-32602` とし、受理の対象を
   `setDeviceMetricsOverride` の項目に限っている。Puppeteer はこれを `setDeviceMetricsOverride` と並行して送り、
   失敗すると `newPage` が失敗する。`enabled: false` はタッチを有効にしない値（値を変えない）
3. **倍率 `0`・画面サイズ `0`**: 本文は受理するとしているが、どちらのクライアントも送らない。一覧どおりに狭めるか、本文どおりに残すか

どちらも受理した値はどこにも反映しない（`SEC-2`）。spec 側の本文の更新が要るかを含め、オーナーの判断で確定する。
