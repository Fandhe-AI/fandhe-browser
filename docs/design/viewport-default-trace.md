# 既定のビューポートで Playwright・Puppeteer が送る画面サイズの CDP

TASK-133 / MS-12 / `RENDER-8`・`CDP-2`・`CDP-3`。Issue #1623 の下調べの記録。
`Emulation.setDeviceMetricsOverride` で受理して無視する項目と値を、実際のクライアントが送る値から決めるための入力である。
本書は事実の記録で、CDP ハンドラや no-op は足していない（`SEC-2`・`REPAIR-3`）。

## 集めた条件

| 項目 | 値 |
| ---- | -- |
| 日付 | 2026-11-25 |
| OS | macOS |
| クライアント | Playwright 1.63.0（playwright-core）・Puppeteer 25.12.0（puppeteer-core） |
| 参照ブラウザ | Chrome 158.0.8127.37（headless・一時プロファイル・既定の UA） |
| 接続先 | fandhe-browser（cdp crate の `examples/trace_server`）と上記 Chrome |
| 集めたコミット | `5d950135`（ブランチ `feat/1623-viewport-trace`） |

- 記録用のスクリプトと JSONL の結果は main に入れず、ブランチ `feat/1623-viewport-trace` に残す（PR #1685 は閉じた）
- 既定のビューポートにするため、Playwright は `newContext` に `viewport` を渡さず、Puppeteer は `connect` に `defaultViewport` を渡さない。
  ダウンロードの条件（`noDefaults: true`・`acceptDownloads: false`）は `CDP-2` のまま
- 段階は `connect` →（Playwright のみ `newContext`）→ `newPage` → `goto`（`about:blank`）→ `selector`（`body`）。最初の失敗で止める
- 記録したのは `Emulation.*`・`Browser.getWindowForTarget`・`Browser.setWindowBounds` だけで、`newPage` で作ったページ以外のターゲット宛ては捨てた
- 「fandhe-browser の現状」は集めたコミット時点の応答

## 収集結果

### Playwright（既定のビューポート 1280x720）

`newPage` のページのセッションに次を送る。`goto`・`selector` では追加の送信が無い（Chrome で確認）。

| メソッド | 送る値 | fandhe-browser の現状 | Chrome |
| -------- | ------ | --------------------- | ------ |
| `Browser.getWindowForTarget` | 引数なし | `-32601`。Playwright は失敗を握りつぶして進む | 成功。続けて `Browser.setWindowBounds`（`bounds: {width: 1280, height: 720}`）を送る |
| `Emulation.setFocusEmulationEnabled` | `{enabled: true}` | `{}`（受理済み。TASK-43.3m） | `{}` |
| `Emulation.setDeviceMetricsOverride` | `{mobile: false, width: 1280, height: 720, screenWidth: 1280, screenHeight: 720, deviceScaleFactor: 1, screenOrientation: {angle: 0, type: "landscapePrimary"}}` | `-32601`。`newPage` が失敗する | `{}` |
| `Emulation.setEmulatedMedia` | `{media: "", features: [既定 4 件]}` | `{}`（受理済み。TASK-43.3m） | `{}` |

`Browser.setWindowBounds` は `Browser.getWindowForTarget` が成功したときだけ送られる。fandhe-browser では送られない。

### Puppeteer（既定のビューポート 800x600）

`newPage` のページのセッションに次の 2 件を並行して送る。`goto`・`selector` では追加の送信が無い（Chrome で確認）。

| メソッド | 送る値 | fandhe-browser の現状 | Chrome |
| -------- | ------ | --------------------- | ------ |
| `Emulation.setDeviceMetricsOverride` | `{mobile: false, width: 800, height: 600, deviceScaleFactor: 1, screenOrientation: {angle: 0, type: "portraitPrimary"}}` | `-32601`。`newPage` が失敗する | `{}` |
| `Emulation.setTouchEmulationEnabled` | `{enabled: false}` | `-32601` | `{}` |

- `screenWidth`・`screenHeight` は送らない
- `screenOrientation` は幅と高さによらない。Puppeteer は `isLandscape` が偽なら `{angle: 0, type: "portraitPrimary"}`、
  真なら `{angle: 90, type: "landscapePrimary"}` を送る（puppeteer-core 25.12.0 の `EmulationManager` の `#applyViewport`）。
  800x600 は横長だが `portraitPrimary` になる
- 2 件は `Promise.all` で待つため、`Emulation.setTouchEmulationEnabled` が失敗しても `newPage` は失敗する（同じ `#applyViewport`）

## 受ける値の一覧（TASK-133 の入力）

上の事実から、既定のビューポートの Playwright・Puppeteer を通すのに要る範囲だけを挙げる。
「扱い」欄は決定済みである（2026-11-25 の開発者の判断。[決定記録](../decisions/2026-11-25-device-metrics-exception.md)）。
AGENTS.md「CDP の stealth 系メソッド登録」は今も `Emulation.setDeviceMetricsOverride` の受理を P0 で禁じており、決定記録の例外は別の PR で AGENTS.md と [anti-bot-review.md](./anti-bot-review.md) へ写してから効く。例外が受理するのは、下の表の値を組にした 2 つの引数（Playwright の 1280x720・Puppeteer の 800x600）と完全に一致する場合だけである。
任意の寸法の指定（`RENDER-8` が目指す、上下限の内側の幅・高さ）はこの例外に含まず、入れるときは SEC-2 への影響の評価と合わせて別に決める。

| メソッド・項目 | クライアントが送る値 | 扱い |
| -------------- | -------------------- | ---- |
| `setDeviceMetricsOverride` の `width`・`height` | `1280`・`720`（Playwright）・`800`・`600`（Puppeteer） | 受理して描画と撮影に効かせる。受理するのはこの 2 組だけ |
| `mobile` | `false` | 受理して無視 |
| `deviceScaleFactor` | `1`（両者とも 1 を送る） | 受理して無視 |
| `screenWidth`・`screenHeight` | 無い（Puppeteer）・`width`・`height` と同じ（Playwright） | 受理して無視 |
| `screenOrientation` | `{angle: 0, type: "landscapePrimary"}`（Playwright・横長）・`{angle: 0, type: "portraitPrimary"}`（Puppeteer。幅と高さによらない） | 受理して無視 |
| `Emulation.setTouchEmulationEnabled` | `{enabled: false}` | 受理して何もしない |
| `Browser.getWindowForTarget`・`Browser.setWindowBounds` | — | `-32601` のまま（Playwright は失敗しても進む）。足さない |

倍率 `0` と画面サイズ `0` は、どちらのクライアントも送らないため、例外に含めない（`-32602`）。

## `RENDER-8` の本文との照合

下調べの時点で本文と食い違っていた 3 点を、main の `RENDER-8`（docs/spec `14e2e46`。#1686 で取り込み）と照らす。

1. **Puppeteer の `screenOrientation`**: 下調べ時の本文は「幅と高さから決まる向きで `angle: 0`」だけを受理するとしており、
   Puppeteer の 800x600 での `portraitPrimary` が `-32602` になって `newPage` が失敗するはずだった。
   main の本文は「`screenOrientation` は値によらない」に改められた（オーナー判断 2026-11-25）。**解消**
2. **`Emulation.setTouchEmulationEnabled` の `{enabled: false}`**: 下調べ時の本文は「タッチ系」を `-32602` としていた。
   main の本文は「`enabled: false` に限り受理して何もしない（`enabled: true` は `-32602`）」に改められた（オーナー判断 2026-11-25）。**解消**
3. **倍率 `0`・画面サイズ `0`**: main の本文は今も「`deviceScaleFactor` が 0 または 1」「`screenWidth`・`screenHeight` が無い・0・同じ」を受理するとしている。
   どちらのクライアントも送らないが、本文は狭めていない。本文はそのまま残すが、決定記録の例外は送られる値だけを受理し、この 2 つを含めない（任意の寸法と同じく、入れるときは別に決める）

TASK-133 の受け入れ条件は、`CDP-2`・`CDP-3` の適合条件から `viewport: null`・`defaultViewport: null` を外した状態で、
Playwright・Puppeteer の接続試験が通ることである。上の一覧は、その条件を満たすのに要る範囲である。`width`・`height` は描画と撮影に反映する。
表で「受理して無視」「受理して何もしない」とした項目は、受理した値をどこにも反映しない（`SEC-2`）。
