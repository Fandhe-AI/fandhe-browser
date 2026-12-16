# playwright-connect

Playwright 接続試験の実行基盤（TASK-44.1・Issue #476・ビヘイビア `CDP-2`・MS-4）。
`chromium.connectOverCDP` → `newContext` → `newPage` → `goto` → セレクタ取得 → 撮影の一連フローを、実クライアントで
試すための土台。共有基盤 `crates/fandhe-browser-cdp/tests/script_harness/`（TASK-45.1）を再利用する。

## 役割分担

| 範囲 | Issue |
| ---- | ----- |
| 実行基盤（サーバー・fixture 起動、スクリプト実行、結果の構造化回収、未導入時の明示的失敗） | #476（本ディレクトリ） |
| `newPage()` 到達の確認（実 Playwright テストは 44.3 で `cdp2_real_playwright_goto_and_selector` に置き換え） | #477（TASK-44.2） |
| `goto`・セレクタ取得（5 段階の実 Playwright テストとループバック fixture 用の `test-support` 入口） | #478（TASK-44.3） |
| 結果レポート | #479（TASK-44.4） |

先行の `harness/playwright-trace/`（TASK-43.1）は CDP トレース収集用で、本ディレクトリはテスト基盤用。

## 構成

| ファイル | 内容 |
| -------- | ---- |
| `connect.mjs` | `playwright-core` で段階実行し、結果を 1 行で報告するスクリプト |
| `stages.mjs` | 段階実行の純粋ロジック（クライアント注入可）。connect → newContext → newPage → goto → selector → screenshot。期待値 `FIXTURE_EXPECT`（`#target` のテキスト・`data-role` 属性） |
| `contract-sample.mjs` | Rust 側パーサーとの契約テスト用に `stages.mjs` の出力を再現する |
| `self-test.mjs` / `self-test.sh` | オフライン自己テスト（`make check-playwright-connect`。要 node。Playwright・ネットワーク不要） |
| `run.sh` | 実 Playwright 実行の入口（`make test-playwright-connect`。手動・要ネットワーク・CI 対象外） |
| `real_host.rs` / `real_host.html` | 実 Servo ホストで撮る入口（cli の example。#1806。Puppeteer と共用。#1793）と、撮るページ（文書の高さ 2000px） |
| `visual.sh` / `visual.mjs` / `visual.spec.mjs` / `visual.config.mjs` | 公式の `toHaveScreenshot()` で見た目を比べる試験（`make test-playwright-visual`。#2047）。入口・3 段の進行・試験本体・runner の設定 |
| `tests/script_harness/fixture.rs` | ローカル fixture HTTP サーバー（`127.0.0.1:0` のみ。到達パスを記録） |
| `tests/playwright_flow.rs` | 基盤の自己テスト（node 不要）と実 Playwright 実行テスト。独自 `main`（`harness = false`。V8 ワーカー役を兼ねる）で、ケース名 `cdp2_real_playwright_goto_and_selector` を引数に渡したときだけ実ケースを実行する（TASK-44.9・#1220） |
| `tests/playwright_contract.rs` | `stages.mjs` と Rust パーサーの契約テスト（`#[ignore]`。`self-test.sh` が実行し、0 件実行は fail） |

## スクリプトとの契約

- 環境変数（シェル文字列は経由しない。実 Servo ホストで撮るときだけの 2 つは `connect.mjs` の先頭を参照）:
  - `FANDHE_CDP_WS_ENDPOINT`: サーバーの HTTP エンドポイント `http://127.0.0.1:<port>`
    （名前は共有基盤のまま。Playwright の `connectOverCDP` は HTTP を受け取る。ループバック IP リテラル以外は拒否）
  - `FANDHE_PLAYWRIGHT_MODULE_DIR`: `node_modules/playwright-core` を持つ導入先
  - `FANDHE_FIXTURE_URL`: `goto` 先の fixture ページ URL（必須。ループバック IP リテラルの `http://` 以外は、Playwright 読み込み前に `goto` 段階の結果行つきで拒否）
- 結果行・`stages` の形式は `harness/puppeteer-connect/README.md` と同じ。段階は `connect` / `newContext` / `newPage` / `goto` / `selector` / `screenshot`。
  `goto` 段階は `waitUntil: "domcontentloaded"` で遷移し、同じ段階内で続けて `waitForLoadState("load")` を待つ（`Page.lifecycleEvent` の `DOMContentLoaded` と `load` の送出確認。#1322・`CDP-2`・`CDP-4`）。
  セレクタ段階は `FIXTURE_EXPECT` と比べ、不一致は `SelectorMismatch`（期待値と実測値をメッセージに含む）、要素なしは `SelectorNotFound` で失敗する。
  撮影段階は表示範囲・`fullPage`・`clip` の `page.screenshot()`（`Page.captureScreenshot`。TASK-135・`CDP-8`）が PNG を返し、IHDR の大きさが既定のビューポート（1280x720）・偽の描画層が返すページ全体（1280x1440）・`clip` の大きさ（640x200）と一致することを確かめる。
  不一致・PNG でないものは `ScreenshotMismatch`。要素の撮影（`locator.screenshot()`）は、実 Servo ホストのときだけ試す（下の「実行方法」。#1790）
- 既知の回避策: `connectOverCDP(url, { noDefaults: true })`・`newContext({ acceptDownloads: false })`
  （`harness/playwright-trace/README.md`）。ビューポートは既定（1280x720）のまま（#1623・`RENDER-8`）。UA・フィンガープリントは変更しない（SEC-2）

## 実行方法

- 基盤の自己テスト: `cargo test -p fandhe-browser-cdp --test playwright_flow`（node 不要）
- スクリプト・契約の自己テスト: `make check-playwright-connect`（要 node）
- 実 Playwright: `make test-playwright-connect`（`--features test-support` 付きで実行。`playwright-core` を `mktemp -d` へ一時導入。
  `scripts/versions.sh` の `PLAYWRIGHT_VERSION` / `PLAYWRIGHT_INTEGRITY`、`verify-install.mjs` で検証）
- 実 Playwright と実 Servo ホスト（#1806・`CDP-8`・`RENDER-9`）: 次のコマンドで表示範囲（`viewport.png`）・`fullPage`（`full-page.png`）・`clip`（`clip.png`）を撮る。
  その前に、`viewport: null` と既定の `newPage` のそれぞれで要素だけを撮り（`element-no-viewport-*.png`・`element-default-*.png`）、要素の大きさと比べる。画面の外の要素（`element-*-outside.png`。#1874）も含み、画面より大きい要素が失敗することも確かめる。
  `fullPage` は実際の文書の高さと比べる。画素は検査しないため、PNG は人が見る。画面のない Ubuntu では `xos-measure.yml` の
  `suite=playwright-screenshot` が同じコマンドを実行する

  ```bash
  FANDHE_BROWSER_RENDER_HOST=<ホストのバイナリ> PLAYWRIGHT_SHOT_DIR=<PNG の保存先> make test-playwright-connect
  ```

## 見た目の比較（`toHaveScreenshot()`。#2047）

`@playwright/test` の公式の `expect(page).toHaveScreenshot()` を、実 Servo ホストにつないで 3 段回す（`CDP-8`・`RENDER-9`）。
内部の API（`page._expectScreenshot` など。#1953 の測定で使った）は使わない。

1. 基準を撮る（`real_host.html`。`--update-snapshots=changed`）
2. 同じページで一致する（`--update-snapshots=none`）
3. 見出しに 1 文字（`!`）足したページ（`/changed.html`）で差を検出し、差分の画像を書く

比較は `toHaveScreenshot()` の既定のまま（閾値 0.2・許す差 0 画素・`animations: "disabled"`・`caret: "hide"`）。画面は既定の 1280x720（`RENDER-8`）。

```bash
FANDHE_BROWSER_RENDER_HOST=<ホストのバイナリ> PLAYWRIGHT_SHOT_DIR=<画像の保存先> make test-playwright-visual
```

- ホストは `cargo build --manifest-path servo-host/Cargo.toml --locked` で作る（`servo-host/target/debug/fandhe-browser-servo-host`）
- 保存先には `baseline.png`（基準）・`changed-actual.png`（変えたページ）・`changed-diff.png`（差分）が残る。基準は毎回作り直し、リポには置かない
- 成功すると、段 3 の差の画素数（`stage 3: <N> pixels ... are different`）と `playwright visual: 3 stages passed` を出す。どの段で止まったかは runner の出力と `error:` の行に出る
- `@playwright/test` も測定時の一時導入（下の「導入状況」）。`visual.sh` が `verify-install.mjs` で、推移依存の `playwright`・`playwright-core` を含む
  3 つだけが `scripts/versions.sh` の版・integrity で入ったことを確かめる

## 未導入時の扱い（AC3）

`preflight_playwright` は導入先未指定・`playwright-core` 不在・版不一致・`node` 不在のいずれでも
skip せず、理由と導入手順（`PLAYWRIGHT_INSTALL_HINT`）つきの `HarnessError::ToolUnavailable` を返す。
実 Playwright 実行テストはこれを panic として表面化させる（成功を装わない）。

## 導入状況

- **承認済み（2026-10-29 オーナー）**: `playwright-core` を**測定時の一時導入のみ**で使う。`run.sh`（本実行基盤）と
  `harness/endpoint-swap/run.sh`（TASK-46・#252）が `mktemp -d` へ導入し、終了時に削除する。
  `scripts/versions.sh` の exact 固定版・integrity で検証し、ブラウザ本体は取得しない。リポジトリに `package.json`・lockfile・
  `node_modules` は置かない
- 手動専用の `xos-measure.yml`（`suite=playwright-screenshot`・#1806）も、測定時の一時導入として `run.sh` を使う。
  runner にある node を使い、`actions/setup-node` は足さない
- **承認済み（2026-12-17 利用者）**: `@playwright/test@1.63.0`（Apache-2.0。増えるのは推移依存の `playwright@1.63.0` だけ）を、
  `playwright-core` と同じく測定時の一時導入で使う（`visual.sh`。#2047）
- **未承認**: `ci.yml` への組み込み（`actions/setup-node` の SHA 固定・npm レジストリへのネットワークアクセス）と、
  `package.json` + lockfile のコミット（`npm ci --ignore-scripts`）。必要になった場合は別途承認を得る。
  `ci.yml` のジョブには組み込んでいない

## 既知の制約（TASK-44.3）

- ループバック fixture への `goto`: 本番の `endpoints()` は `Page.navigate` を内部アドレス拒否（SSRF ガード）で構築する。
  実テストは feature `test-support` の `test_support::endpoints_allowing_loopback` でサーバーを起動して許可する
  （既定ビルド・本番の `endpoints()` は拒否のまま）。
- 評価コンテキスト（TASK-44.9・#1220）: 実ケースは cli 本番と同じ `ScriptContextHandle::new(&JsConfig::default())` を
  テストサーバーへ渡す。`run.sh` は `--features test-support,js-v8` で実行し、評価器が無効なら（feature の付け忘れ）
  起動前に panic する。成功は完了マーカー行 `playwright_flow: real playwright case passed (1 case)` がちょうど 1 件のときだけ。
- セレクタ段階: 実行コンテキストは成立し `StageTimeout` は解消した。core が `*` に対応した（#1237）ため `locator.count` は通り、js_shim に `CustomEvent` と要素の
  `dispatchEvent`（#1242）、`Element.attributes`（#1245。`previewNode` が読む）を補ったため `locator.textContent` も通り、5 段階すべてに到達する（撮影段階は #1625 で足した。実 Playwright 1.63.0 と偽の描画層〔IHDR だけの PNG を返す〕での到達は 2026-11-28 に確認）。
  結果は `docs/design/playwright-compat.md` の「再実測（#1245）」を参照。

`Profile::open` は Windows でも `%LOCALAPPDATA%` 配下なら成功するため、`playwright_flow.rs` は 3 OS 共通（#955）。
