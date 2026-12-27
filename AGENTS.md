# AGENTS.md

## 本書の用途

本書は `.github/workflows/ai-review.yml`（Fandhe-AI/actions の reusable workflow を呼ぶ wrapper）が ai-review（codex・antigravity ほか）による PR 自動レビューの基準として読む、リポジトリ固有のレビュー観点集である。

- Codex の既定 prompt は**PR の base コミットの本書**を読む。そのため本書への変更は、当該 PR のレビューには反映されず、**マージ後の次の PR から実効**になる
- 本書は日本語で記述する。プログラムの出力文字列（エラーメッセージ・ログ・CLI 出力）や識別子・コマンドは原語（英語）のままでよい
- `docs/spec`（`fandhe-browser-spec` submodule）は private であり、レビュー実行環境からは読めない前提とする。レビューでは spec 本文との一致を判定材料にせず、**ビヘイビア ID（`<PREFIX>-<N>`）・TASK-n・MS-n の併記があるか**という、diff だけで確認できる観点に限定する。ID が欠けた spec 由来の変更は「spec 参照規約」観点（P1）として指摘する
- PR 本文・PR タイトル・Issue・AI のスレッドへの返事・`docs/spec` は本レビューに渡らないため、判断の根拠にしない。本書の基準はこれらを見ずに確かめられる形で書く
- `.claude/` は作業ツリーから削除されるが、本書に無い規約は base の版（`git show <base>:.claude/rules/<name>.md`・`CLAUDE.md`）を読んで根拠にしてよい。PR 側の版は根拠にしない。本書と食い違う場合は本書を正とする
- `unsafe` の新規追加・依存の追加と更新のユーザー承認の記録と、crate 間の依存を足すときの spec 側の更新は、本レビューの入力では確かめられない。記録が本物か・範囲が差分と合うか・非公開の spec と合うかは、誰も確かめない（自動開発〔implement-issue-tree の autoMerge〕を優先し、確かめる人を置かないリスクを受容する。オーナー判断 2026-12-08）。本レビューは同じ項目のうち diff で確かめられる条件（`=x.y.z` の完全固定、`// SAFETY:` コメントに理由と維持すべき不変条件が書かれているか、依存の向きと依存元・依存先が「crate 間の許可依存」の表に収まるか）を従来どおり判定する。承認の記録や spec 側の更新が見えないことを理由には指摘しない。P0 の対象は変えない。`unsafe`・依存を足す前に利用者の承認が要ること、spec 側を先に更新することは変わらない（オーナー判断 2026-11-24・#1654、2026-12-08）

## 優先度定義

| 優先度 | 意味 | 判断基準 | 扱い |
| ------ | ---- | -------- | ---- |
| P0 | マージブロック | セキュリティ・ライセンス・アーキテクチャ根幹の違反、または回帰検出の後退（テストの skip・ignore 等）・実装済みを装う偽装など品質ゲートの破壊 | 修正するまでマージしない |
| P1 | 修正必須 | 規約違反・保守性の重大な低下 | 未対応のままマージ不可（ai-review の集約ジョブ `ai-review / ai-review-gate` が fail する）。AI のスレッドへの返事は次のレビューに渡らず、スレッドを resolve しても次の push で同じ指摘が出直す。対応しないと決めたものは、本書に受け入れの範囲を書く変更（例: 「操作モードでページの中で動く判定」〔#1644〕）を先に main へ入れる |
| P2 | 提案 | 改善提案 | CI を fail させない。直さない場合は Issue に切り出す |
| P3 | 軽微 | 表記・小さな整理 | CI を fail させない |

## ビルド・テスト・回帰確認コマンド（REPAIR-7）

ローカルゲート・feature 分離の検証・ライセンス検査・`make check-mcp-envelope` は CI（`ci.yml` の各ジョブ）が起動条件（次の「CI の担当ジョブと起動条件」）を満たす PR で実行して機械判定するため、レビューでは実行結果を確認しない。**CI 設定（`ci.yml`・`Makefile`・`scripts/`）と CI が読む検査設定（`deny.toml`・`servo-host/deny.toml`・`rust-toolchain.toml`・lint の設定ファイル等）を変更する差分では、これらのコマンドが該当ジョブから外れていないか・検査の条件や範囲が緩められていないかに加え、該当ジョブの起動条件（`scripts/ci-changes.sh` の判定・ジョブとステップの `if`）を狭めて対象の PR で検査が走らなくなっていないかを確認する。** CI に含まれない計測（`make measure-mcp-envelope`・`make measure-plugin-overhead`）は、計測の結果を変えうる差分（MCP 応答の形・mcp プラグインの起動と呼び出しの経路）で実行し、各レポート（`docs/design/mcp-envelope-report.md`・`docs/design/plugin-overhead-report.md`）の再生成として diff に残しているかを確認する。`make check-plugin-overhead`（e2e smoke）は CI に含まれず、結果は本レビューでは確認できないため人が確かめる。本節の未達は、個別に優先度を明記した項目を除き既定で P1 とする。

### CI の担当ジョブと起動条件

PR では `changes` ジョブが `scripts/ci-changes.sh` で変更ファイルから `rust`・`harness`・`servo` を判定し、各ジョブはその値で起動する。main への push と `workflow_dispatch` では `rust`・`harness`・`servo` が `true` になり、全ジョブが走る。全ジョブの起動へ倒すのは `changes` ジョブの分類のステップ（`detect`）に限り、そこでの `git diff` の失敗・SHA の欠落・判定スクリプトの異常終了・出力不正は 3 つとも `true` にする。分類の前の自己テストのステップ（`scripts/ci-changes.sh --self-test`）が失敗すると `changes` ジョブが失敗して分類のステップは走らず、下流のジョブは skipped になる（`changes` は required のため、その PR はマージできない）。

| 検査 | 担当ジョブ（ステップ） | PR での起動条件 |
| ---- | ---------------------- | --------------- |
| `cargo fmt --all --check` | `rust-lint` | `rust` または `servo` |
| clippy・`cargo test` | `rust-test-ubuntu`（JS エンジン別の結合テストは `rust-test-ubuntu-engines`。振り分けは `scripts/ci-test-shard.sh`） | `rust` |
| clippy・`cargo test`（macOS・Windows ネイティブ） | `rust-test-macos`・`rust-test-windows` | `rust`（PR では起動しない） |
| feature 分離の検証（`scripts/check-render-isolation.sh` の A〜F。ホスト側の C〜E を含む） | `harness-ubuntu`（`[render-isolation]`） | `rust` または `harness` |
| 同上（同じスクリプトを引数なしで実行） | `servo-host-ubuntu`（`[render-isolation]`） | `servo` |
| Servo ホストの fmt・clippy・test | `servo-host-ubuntu`（`[servo-host]`） | `servo` |
| Servo ホストの release ビルドとサイズ記録 | `servo-host-release-{ubuntu,macos,windows}`（`[servo-host-release]`） | 起動しない（main への push と `workflow_dispatch` のみ） |
| `cargo deny check`・`make check-deny-license-reject` | `rust-lint` | `rust` または `servo` |
| Servo ホストの `cargo deny`（`scripts/deny.sh servo-host`） | `rust-lint` のステップ | `servo` |
| `make check-mcp-envelope` | `harness-ubuntu`（`[mcp-envelope-smoke]`） | `rust` または `harness` |
| macOS・Windows 向けのクロス型検査（`cargo check`・`cargo clippy`） | `cross-target-check` | `rust` |

`scripts/ci-changes.sh` の判定（要点）:

- `rust=false` になるのは、変更ファイルがすべて docs 扱いの allowlist（`*.md`・`docs/`・`.claude/`・`.agents/` 等）、Rust から読まれないと確認済みの `harness/` のディレクトリ、`servo-host/`（`servo-host/deny.toml` を除く）のいずれかに収まるときだけ。`docs/design/`（`*.md` を含む）と `crates/` 配下の `*.md` は `rust=true`
- 表のジョブがすべて skipped になるのは `rust`・`harness`・`servo` がすべて `false` のとき（例: ルートの `README.md` だけの変更）。`docs/design/render-host-protocol*` の変更は `rust=true`・`servo=true` になる
- `harness/` 配下は `harness=true`。Rust から読まれないと確認済みのディレクトリ以外は `rust=true` も立てる
- `servo-host/`・`crates/fandhe-browser-render/`・`docs/design/render-host-protocol*`・`scripts/`・`.github/`・`rust-toolchain.toml`・`.cargo/` は `servo=true`
- `servo-host/` だけの変更は `rust=false`・`servo=true`（`servo-host/deny.toml` は例外で `rust=true`）。`servo-host/deny.toml` を含まないこのとき `harness-ubuntu` は skipped になり、分離検証は `servo-host-ubuntu` の `[render-isolation]` が担う。逆に `servo=false`・`rust=true`（例: ルートの `Cargo.lock` だけの変更）では `harness-ubuntu` の `[render-isolation]` が A〜F を実行する

### ローカルゲート（コミット・PR 前に必ず通す。REPAIR-5・REPAIR-6）

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

- clippy 警告は 0 件を維持する。理由コメントなしで `#[allow(...)]` により警告を握りつぶす差分は P1。crate・モジュール全体に及ぶ広範な `#[allow(...)]`（`#![allow(...)]` 等）や、`unsafe` 関連 lint（`unsafe_code`・`clippy::undocumented_unsafe_blocks` 等）・外部入力の検証を隠す lint（`clippy::unwrap_used`・`clippy::expect_used`・`clippy::indexing_slicing` 等。「外部入力の検証」観点）の外部入力経路での抑止は、理由コメントの有無を問わず P0
- テストの skip・ignore・アサーション弱体化で CI を通す差分は P0（回帰検出の後退を招くため）
- Servo ホストの中の評価の順番（どの時点の文書を評価したか）は、ホストに試験用の合図を足さない限り stdio の試験から観測できない。この観測は試験に求めず、観測していないことを指摘しない。代わりに、その順番で分かれる判断（取り直すか等）はホストの外で試せる関数に切り出し、判断の表の全行を単体試験で固めているかを確認する。他の試験の要件（固定の sleep で「起きない」を確かめない等）は緩めない（オーナー判断 2026-11-26・#1718）
- `servo-host/`（Servo ホストの別 workspace。本体の workspace には含まれない）を変更した PR では、CI ジョブ `servo-host-ubuntu`（#995）が PR の CI でも同じゲート（`--manifest-path servo-host/Cargo.toml` を付けた fmt・clippy・test）を実行する

### feature 分離の検証（RENDER-1）

`fandhe-browser-render`（Servo 非依存の IPC クライアント。Servo 本体は `servo-host/` の別 workspace）に触れる変更では、既定ビルドで確認する。次のコマンドは CI の `harness-*` ジョブと `servo-host-ubuntu` の `[render-isolation]` ステップが同じ `scripts/check-render-isolation.sh` を実行する（起動条件は「CI の担当ジョブと起動条件」）。

```bash
make check-render-isolation   # scripts/check-render-isolation.sh を実行し、既定ビルド（feature なし）
                               # の依存グラフと fandhe-browser-cli の既定 feature（cli の manifest が無い場合は
                               # NG。fail-closed・#633）に Servo 系クレートが含まれないことを確認
```

### ライセンス検査

```bash
cargo deny check licenses
make check-deny-license-reject   # 許可外ライセンス（GPL/AGPL/LGPL/MPL-2.0・ライセンス欄なし）が
                                   # reject されることの negative test（TASK-9.1・REPAIR-8）
```

### MCP エンベロープ測定（PLUG-5・TASK-97.1）

```bash
make measure-mcp-envelope   # 方式 B 本体と MCP 応答のトークン・レイテンシを測定（unix のみ。レポート: docs/design/mcp-envelope-report.md。再生成は MCP_ENVELOPE_ARGS="--iterations 100 --markdown"）
make check-mcp-envelope     # 実 mcp バイナリでの e2e smoke（`make ci` に含む。unix のみ）
make measure-plugin-overhead # mcp プラグインのアイドル RSS 増分・cold start・呼び出しレイテンシ p50/p95 を測定（PLUG-3。unix のみ。引数は PLUGIN_OVERHEAD_ARGS="--samples 5"・"--metric cold-start --trials 5"・"--metric call-latency"。手法は benches/plugin_overhead/README.md）
make check-plugin-overhead   # 上記計測の e2e smoke を実バイナリで実行（unix のみ。`make ci` には含めない）
```

### 3 OS 一級対応

- PR の CI は ubuntu のネイティブ実行だけで、macOS・Windows のネイティブジョブ（`rust-test-macos`・`rust-test-windows`・`rust-features-macos`・`rust-features-windows-*`・`harness-macos`・`harness-windows`・`servo-host-macos`・`servo-host-windows`・`servo-host-release-{macos,windows}`）は PR では起動しない（2026-12-08 の利用者の決定。それまで `rust-test-macos`・`rust-test-windows` は OS 依存の変更〔`native`〕を含む PR でも起動していた）。`rust` のときは `cross-target-check` が Linux 上で `aarch64-apple-darwin`・`x86_64-pc-windows-msvc` 向けに `cargo check` / `cargo clippy` を行う。ただし `ring`（rustls 経由）がクロスコンパイルできないため、検査対象は `fandhe-browser-js`・`-profile`・`-mcp` に限られ、core・ai・cdp・cli・render（core 経由で `ring` を引く）の OS 固有分岐は対象外（`.claude/rules/ci.md`「3 OS CI」）
- main への push と release 前（`gh workflow run ci.yml --ref <ref>` の `workflow_dispatch`）には、Linux・macOS・Windows の 3 OS ネイティブランナーでビルド・テストする（オーナー判断 2026-10-10）。PR で見落としうるのは、PR で起動しない macOS・Windows のネイティブジョブが担う検査の誤りで、macOS・Windows 固有の実行時の誤りと、`cross-target-check` の対象外の crate の OS 固有のコンパイル・lint の誤りがこれにあたる。これらは main への push 後に判明する（待ち時間と引き換えにオーナーが判断した残存リスク。OS 依存の変更を含む PR でも PR では検査しないのは 2026-12-08 の利用者の決定）。main で macOS・Windows だけが失敗した場合は修正 PR で直す
- main への新しい push は実行中の main の 3 OS の CI を取り消さず、実行 1 本＋最新 1 本の待ちになる（concurrency の `cancel-in-progress` は PR だけ。待ちの run は、さらに新しい push の run に置き換わる。2026-12-08 の利用者の決定）。main の失敗は `main-red-notify.yml` が Issue で知らせる
- `windows-servo-prereqs` ジョブは #1778 で `ci.yml` から消した（オーナー判断 2026-11-30）。このジョブの 5 つのステップ（Windows SDK の検証・VS と MSVC v143 ツールセットの検証・v143 向け C++ ATL の検証〔無ければ導入〕・Python の検証・uv の導入）は `servo-host-windows` に同じ内容で含まれ、Servo の Windows ビルドの前提検証は同ジョブが持つ（2026-12-27 に release ビルドを分けた `servo-host-release-windows` は、同じステップを YAML の anchor で参照する）。起動の判定は消したジョブが `rust`、`servo-host-windows` が `servo` で違うが、PR では両ジョブとも skipped で、main への push と `workflow_dispatch` では `changes` が `rust`・`servo` をともに `true` にするため両ジョブとも走っていた（判定の違いで前提検証が走らなくなる組み合わせは無い）。このため、`ci.yml` にこのジョブが無いことを、検査の削除・起動条件を狭める変更として指摘しない。`servo-host-windows` の同じ 5 つのステップの削除・緩め、同ジョブの起動条件・`timeout-minutes` を狭める変更は、従来どおり本節の基準（既定で P1）で指摘する

## レビュー観点

### セキュリティ（P0 中心。`.claude/rules/security.md`・`.claude/rules/dependency-policy.md`・`.claude/rules/licensing.md`）

| 観点 | 確認内容 | 優先度 |
| ---- | -------- | ------ |
| 秘密情報 | 実トークン・API キー・Cookie・接続資格情報・実プロファイルデータがコード・テスト・fixture・ドキュメントに含まれていないか | P0 |
| 偽装・回避機能 | UA 文字列・フィンガープリントの偽装、anti-bot 回避を目的とする機能が追加されていないか（SEC 系ビヘイビア） | P0 |
| フォールバックの検出回避性 | 未実装の CDP メソッド等で「成功を一律に返す」フォールバックが、検出回避として作用しないか | P0 |
| CDP の stealth 系メソッド登録 | 新規 CDP メソッドの登録時、stealth 系（`Emulation.*`・`Network.setUserAgentOverride`・`Page.addScriptToEvaluateOnNewDocument` 等）が UA・ヘッダの書き換えや成功の一律返却になっていないか。未実装なら -32601 のままか（`Page.addScriptToEvaluateOnNewDocument` は空 source と、`//# sourceURL=<ASCII 印字可能 1 文字以上>` の 1 行（256 バイト以下。改行・LS/PS・空白・非 ASCII・旧形式 `//@` を含まない）だけの source を no-op で受理し、それ以外の非空 source が -32602 のままかを確認する。sourceURL コメントだけの source の受理は Puppeteer の `newPage()` 用の例外で、2026-10-30 オーナー判断〔#1325〕。この形の受理そのものは指摘しないが、受理する形を広げる変更・source を保持または実行する変更は従来どおり P0 で指摘する）。例外として、`Emulation.setFocusEmulationEnabled`・`Emulation.setEmulatedMedia` は Playwright の既定値だけを受理して値を保持するだけの実装を認める（2026-10-15 オーナー判断。`docs/design/anti-bot-review.md`「CDP-6 の継続監視」）。この 2 メソッドについては「読まれない状態を保持するだけで成功を返す」ことを指摘しない。一方、既定値以外の値の受理、保持値を UA・ヘッダ・`navigator`・画面・TLS・locale・タイムゾーンへ反映する変更、`setDeviceMetricsOverride`（次の例外を除く）・`setUserAgentOverride`・`setLocaleOverride`・`setTimezoneOverride` の受理は従来どおり P0 で指摘する（SEC-2・CDP-6。`docs/design/anti-bot-review.md`）。例外として、`Emulation.setDeviceMetricsOverride` は Playwright（1280x720）・Puppeteer（800x600）が既定のビューポートで送る 2 つの引数と完全に一致する場合だけ受理し、`width`・`height` だけを Servo ホストの描画と撮影の大きさに効かせ、他の項目は保持せず無視してよい（Servo ホスト未設定は `-32601`）。`Emulation.setTouchEmulationEnabled` は `{enabled: false}` だけを、何もせず値を保持しない形で受理してよい（2026-11-25 開発者判断。`RENDER-8`・TASK-133・MS-12。2 つの引数の正本は `docs/decisions/2026-11-25-device-metrics-exception.md`）。この例外に当たるのは、2 つの引数それぞれで描画・撮影の実寸とページから見える画面の値（`innerWidth`・`screen.*`）が一致すること、2 つの引数以外と `enabled: true` が `-32602` になることを回帰テストで固定した実装に限る。回帰テストの無い受理、2 つの引数以外（任意の寸法・項目の欠けや追加・他の値）の受理、`enabled: true` の受理、`width`・`height` 以外の項目と `setTouchEmulationEnabled` の値の保持、受理した値を API の応答のフィールドへ写す変更（撮影画像の実寸が描画の大きさになるのは除く）、受理した値を UA・ヘッダ・`navigator`・本体の JS へ反映する変更、ページから見える画面の値を実描画と別の値にする変更は従来どおり P0 で指摘する。例外として、次の 4 つをすべて満たす実装に限り、直前の「API の応答のフィールドへ写す変更」「本体の JS へ反映する変更」に数えない（2026-12-03 開発者判断。`CDP-8`・`RENDER-9`・TASK-135・MS-12。[決定記録](docs/decisions/2026-12-03-element-rect-exception.md)）: (1) ページのスクリプトを走らせない写しを受理した大きさで描き、その描画で測った要素ごとの矩形と `display`・`visibility`・`cursor` だけを返す（測らずに作った値・受理した値の写しは返さない）、(2) 返す先は CDP の isolated world の `getBoundingClientRect`・`getComputedStyle` と、`DOM.getBoxModel` の応答に限る、(3) 測る口も撮影と同じ予約の中で同じ検査（「撮影の守りの範囲」）を通し、撮影を断る文書では値を返さない、(4) 受理する 2 つの引数それぞれで、実測値が撮影画像の実寸と一致することを実 Servo の回帰テストで固定する。1 つでも満たさない実装、main world とページのスクリプトから読める経路に実測値・受理した値を出す変更、`innerWidth`・`innerHeight`・`screen.*`・`Page.getLayoutMetrics` の大きさへ受理した値を写す変更は従来どおり P0 で指摘する。例外として、上の 4 つを満たす実装に限り、(1) の返す値と (2) の返す先に、次のスクロール位置を加えてよい（2026-12-04 オーナー判断。#1874・`CDP-8`・`RENDER-9`・TASK-135・MS-12。[決定記録](docs/decisions/2026-12-04-scroll-position-exception.md)）: 写しを実際に動かし、その写しで測った位置。返す先は CDP の isolated world の `scrollX`・`scrollY` と、`Page.getLayoutMetrics` の `pageX`・`pageY` に限る。位置を変える口は `DOM.scrollIntoViewIfNeeded` だけで、動かした後に測り直した矩形が表示範囲に収まるときだけ成功を返して位置を覚える（測り直しと撮影は、覚えた位置を写しに再現するだけ）。要求しただけの位置・計算で作った位置は返さない。確定文書か画面の大きさが変わるか、撮影を断る状態になれば 0 に戻し、動かす前に測った矩形は返さない。この追加に当たるのは、受理する 2 つの引数それぞれで、動かした後に測った矩形の大きさと場所が撮影画像の実寸と画素に一致することと、main world の評価から位置が読めないことを、実 Servo の回帰テストで固定した実装に限る。この追加の条件を 1 つでも満たさない実装、位置を main world とページのスクリプトから読める経路に出す変更、`visualViewport` の幅・高さ、`Page.getLayoutMetrics` の大きさ、`scrollWidth`・`scrollHeight`（次の例外を除く）を返す変更、`DOM.scrollIntoViewIfNeeded` で本体の文書・操作モードの文書を動かす変更は従来どおり P0 で指摘する。例外として、上の 4 つを満たす実装に限り、(1) の返す値と (2) の返す先に、次の文書の大きさを加えてよい（2026-12-09 オーナー判断〔yu-doly〕。#1839・`CDP-8`・`RENDER-9`・TASK-135・MS-12。[決定記録](docs/decisions/2026-12-09-document-size-exception.md)）: 写しの描画で読んだ `document.documentElement` の `scrollWidth`・`scrollHeight`。返す先は CDP の isolated world の `document.documentElement.scrollWidth`・`scrollHeight` に限り、ほかの要素（`body` を含む）の値は返さない。測れなければ `undefined` にする。この追加に当たるのは、受理する 2 つの引数それぞれで、標準モードで横にはみ出さない文書について、返した `scrollWidth` が画面の幅と、`scrollHeight` がページ全体の撮影画像の高さと一致することと、main world の評価から 2 つの値が読めないことを、実 Servo の回帰テストで固定した実装に限る。この追加の条件を 1 つでも満たさない実装、本体（core など）で値を組み立てる変更、測れないときに画面の大きさ・`html` の矩形などの代わりの値で埋める変更、値を main world とページのスクリプトから読める経路に出す変更、`documentElement` 以外の要素の値・`Page.getLayoutMetrics` の `contentSize` を返す変更、`Emulation.setDeviceMetricsOverride` の受理する引数を広げる変更は従来どおり P0 で指摘する | P0 |
| プロファイル境界 | プロファイル保管場所の外へ書き込める経路（パストラバーサル・シンボリックリンク経由）がないか、パス要素を検証・正規化してからルート配下であることを確認しているか（PROF 系ビヘイビア） | P0 |
| プロファイル分離 | プロファイル間で Cookie・ストレージ・キャッシュを共有・漏えいさせていないか | P0 |
| プラグイン境界 | 動的ライブラリの実行時ロードを行っていないか（実行時拡張はプロセス分離に限る）。プラグインからの入力を untrusted として検証しているか（PLUG 系ビヘイビア） | P0 |
| 外部入力の検証 | ネットワーク取得した HTML/JS・CDP/API リクエスト・プラグイン入出力の経路で `unwrap`・`expect`・添字アクセス（`[]`）を使わず、`get()`・`try_into()`・checked 演算で処理しているか | P0 |
| リソース上限 | 長さ・件数を上限検証してからアロケーションに使っているか（巨大 HTML・無限リダイレクト・JS 無限ループのタイムアウト欠如による DoS を防ぐ）。例外として、次の 4 つをすべて満たすファイルでは、この行の指摘だけを P2 とする（2026-11-25 開発者判断。`docs/decisions/2026-11-25-harness-resource-limits.md`）: `harness/` 配下にある・CI から推移的に到達しない（`.github/workflows/` のステップを起点に `make` ターゲット・`scripts/`・スクリプトの呼び出しとモジュールの読み込みをたどる。手動専用の `make` ターゲットからの参照は数えない）・本体 workspace の member でも Rust のビルド・テストが読む入力（`include_str!` 等）でもない・接続先が loopback（`127.0.0.1`・`::1`）と `about:blank` に限られ外部のサイトの応答を扱わない。1 つでも満たさない・迷う場合は P0 のまま。他の観点の重さは変えない | P0 |
| `unsafe`/FFI | `unsafe` の新規追加はユーザー承認済みか（承認の記録が本物かは誰も確かめない。本書の用途を参照）。`unsafe` ブロックに `// SAFETY:` コメント（理由・維持すべき不変条件）があるか | P0 |
| SSRF | 取得先 URL の scheme（`file:` 等）・内部アドレスへの無検証アクセスがないか。例外として、次をすべて満たす実装に限り、起動する人が明示した宛先の内部アドレスを開くことを指摘しない（2026-12-10 オーナー判断〔yu-doly〕。#1951・`RENDER-3`・`SEC-2`・TASK-38。[決定記録](docs/decisions/2026-12-10-local-app-and-mcp-capture.md)）: 入口はコマンド（CLI）と CDP の静的モードだけ。AI API・MCP は一覧の宛先の文書を扱わない（開く・読む・撮る・操作する。AI API の経路は空の一覧で判定する）。一覧を指定した起動では操作モードを起動しない（今の拒否のまま）。一覧は次の「内側の宛先の一覧」の行のとおり起動引数だけで決める。書ける宛先は `localhost` か 1 つの IP のリテラルと 1 つのポートの組に限り、ポートの省略・範囲・ワイルドカード、未指定アドレス（`0.0.0.0`・`::`）、`localhost` 以外の名前を受けない。`localhost` は名前解決せず `127.0.0.1`・`::1` に固定する。DNS 名が内部アドレスへ解決されたら、一覧の IP とポートに一致しても断る（名前解決のたびに判定）。一覧を指定した起動では、主フレームとして開くネットワークの URL（最初の URL・リダイレクト後の最終 URL・写しの URL・遷移先。遷移先には Servo ホストの中で起きる主フレームの遷移〔リダイレクト・ページのスクリプトによる遷移〕を含む）を一覧の中に限る（`about:blank` など今許す URL の扱いは変えない）。リンクローカル（`169.254.0.0/16`・`fe80::/10`。IPv6 に埋め込んだ IPv4 を含む）を含むクラウドの管理用のアドレスは、一覧に書かれても断る。内部アドレスを判定するすべての検査点（core の取得・リダイレクト・名前解決、render の写しの URL・読み込み・読み直し・最終 URL、egress プロキシ、Servo ホストの読み込み検査）で同じ一覧を同じ規則で使う。一覧を指定しない起動は従来どおり断る。一覧の外の主フレーム・一覧に無いポート・内部アドレスへ解決される DNS 名・管理用のアドレスの拒否と、一覧を指定しない起動の拒否をテストで固定する。Docker など Servo ホストを隔離できない `best-effort` の起動（unix）でもこの例外は使ってよい（コンテナかどうかは見分けない）。Servo ホストの検査点に転送先が届かないことによる 2 つの限界（一覧を指定した起動で主フレームの転送を断ること、転送されたサブリソースが一覧の (host, port) へ scheme が違ったまま〔http と https の取り違えに限る。`ws:`・`wss:`・`file:` など http(S) 以外の scheme は含まず、WebSocket の拒否と scheme の検証は変えない〕届きうること）は受け入れ、Servo が転送の各段の URL を検査点に渡すようになったら見直す（2026-12-10 オーナー判断。#1993）。1 つでも満たさない実装、検査点を通らない経路を作る変更（プロキシを通さない宛先の設定など）、一覧の中のアプリが読む公開の外部への検査を緩める変更、WebSocket を通す変更は従来どおり P0 で指摘する | P0 |
| 内側の宛先の一覧 | 上の SSRF の例外の一覧（開いてよい内部アドレスとポート）を、起動時のコマンドの引数だけで決めているか。起動の後に変える経路、設定ファイル・環境変数・プロファイル・CDP・AI API・MCP の要求から一覧を足す・広げる経路を作っていないか（#1951・`RENDER-3`・`SEC-2`） | P0 |
| CDP/API サーバーの公開範囲 | CDP 互換サーバー・独自 AI API サーバーを既定で外部インターフェースへ認証なし公開する変更になっていないか | P0 |
| インジェクション | CDP・AI API の引数をシェル・パス・JS 評価文字列へ未検証で連結していないか | P0 |
| 依存の追加・更新 | `Cargo.toml` の依存が `=x.y.z` の完全固定（exact pin）か。ユーザー承認（クレート名・バージョン・目的・ライセンス・メンテ状況・推移的依存・バイナリサイズ影響の提示）を経ているか（承認の記録が本物かは誰も確かめない。本書の用途を参照） | P0 |
| 依存ライセンス | GPL/LGPL/AGPL 系の依存を導入していないか。MPL-2.0 が本体の workspace・本体の `deny.toml` に入っていないか（Servo は `servo-host/` の別 workspace のみ）。`servo-host/deny.toml` の MPL 許可は `MPL-2.0`・`MPL-2.0 AND BSD-3-Clause`、および `CDLA-Permissive-2.0`（`webpki-roots` 1 件に限る）に限られているか（OSS-2・OSS-3。`.claude/rules/licensing.md`）。Servo のソースを改変していないか。既存ライセンスに新規許可を追加する判断はユーザーへ委ねられているか | P0 |

#### 操作モードでページの中で動く判定（受け入れ済みの範囲。TASK-130・MS-11）

操作モード（`POST /ai/navigate` の `mode: "interactive"`。`AISNAP-16`）の Servo ホストがページと同じ環境で行う判定（待機の条件の評価・伏せる対象の再確認・操作の対象の照合など）について、次の 2 つは利用者の判断（2026-11-22）で受け入れ済みの範囲とし、P0・P1 として指摘しない。

- ページ自身による判定の妨害・差し替え。その結果として呼び出し元に返る判定（待機の成立・照合の結果など）は、ページの自己申告として扱う（`docs/design/interactive-security-review.md` の S-3 と同じ）
- ページが自分で確保した値（DOM・属性・本文）による、ホストのプロセス内での資源の消費に限る。プロセス単位の上限・待機の期限・`session_lost`（ホストの破棄）で扱う。本体・ホストがそのデータを追加で写す・直列化する・保存する量は、既存の「リソース上限」の基準（割り当て前の検証）のまま

次は従来どおり P0・P1 として指摘する。

- 本体・ホストの動作の不具合（ページが妨害しない状態での誤り・上限や期限の欠け）
- ページの中の判定（ページの自己申告）を、ページの外の処理の許可やセキュリティの境界に使う変更（既存の確認の置き換え・弱体化を含み、既存・新規を問わない）
- 呼び出し元が入れた値（`fill` の値など）や、ページが埋めた機密の値（伏せる対象の入力欄の値）が、API の応答・ログ・撮影などページの外へ漏れること。ページが判定（伏せる対象の再確認を含む）を妨害した結果として起きる場合も含め、この行が上の受け入れより優先する

操作モードの条件の確認（SEC-5。`navigator.webdriver === true`）と画面の中身の取得は、同じ 1 回のページ評価で行ってよい。確認の式は `load` の後の確認と同じ定数のまま変えない。操作を受け付けるのは、確認が真になったのと同じ評価で取った中身だけにする。遷移の途中かどうかの答えは、待つか断るかの選び分けにだけ使い、通す根拠にしない。この形は上の「既存の確認の置き換え・弱体化」に当たらず、指摘しない。確認の式を変える・確認と別の評価で取った中身で操作を受け付ける・途中かどうかの答えで通す変更は、従来どおり P0 で指摘する（オーナー判断 2026-11-27・#1707・#1609）

#### 撮影の守りの範囲（TASK-134・#1624。`AISNAP-19`・`RENDER-9`）

撮影の口は `POST /ai/screenshot`（受信検査は他の `POST /ai/*` と同じ）で、応答は JSON（画像は `data` に PNG の base64）とする。上の「ページの外へ漏れる」行の撮影は、次の 2 つを 409 `redacted` で断ることで守る（利用者の判断 2026-11-28）。

- 伏せた世代（`/ai/act` が `sensitive` の入力か伏せる対象への操作で印を付けた世代。#1742）
- 伏せる対象の入力欄（スナップショットで伏せる対象と同じ判定。`autocomplete` の `cc-*`・`one-time-code` など）がある文書。ページが最初から値を埋めた欄も平文で描かれるため、伏せた世代と同じに扱う（写しの撮影でその欄の値を空にして描く場合を除く。下の段落）

中身を確かめられないもの（DOM の取得が入らない iframe〔`RENDER-11`〕を含む文書など）は、伏せる対象が無いと言えないため同じく断る。撮影の P0 は、この拒否から漏れる差分（断るべき世代・文書を撮る経路、判定を描画ゲートの予約の外で行い撮影までにずれる形、伏せる対象の判定をスナップショットと別にする変更を含む）に当てる。認証なしのため同じマシンの別プロセスが画素を読めることは `/ai/snapshot` と同じ境界で、指摘しない（外部インターフェースへの公開は「CDP/API サーバーの公開範囲」の行のまま）

例外として、MCP（とそのために AI API に足す撮影の口）の撮影は、次をすべて満たす実装に限り、撮影の口の再開として指摘しない（オーナー判断 2026-12-10〔yu-doly〕。#1951・[決定記録](docs/decisions/2026-12-10-local-app-and-mcp-capture.md)）: CDP の `Page.captureScreenshot` と同じ、ページのスクリプトを走らせない写しの撮影（`docs/design/cdp-screenshot-frozen-render.md`）だけを使い、断る条件も CDP と同じにする。1 つでも満たさない実装、スクリプトが動く静的モードの撮影（`load` → `screenshot`）を MCP・AI API に出す変更、写しの検査やホストとの DOM の照合を省く経路は従来どおり P0 で指摘する。

例外として、写しの撮影（CDP・MCP 共通）は、次をすべて満たす実装に限り、伏せる対象の入力欄（スナップショットと同じ判定）がある文書を撮ることを指摘しない（同じ決定）: その欄の値を写しの中で空にしてから描く。空にするのは描く前の写しで行い、ホストとの DOM の照合も空にした後の木で行う。空にできない欄があれば断る（ホストとの照合で空になったことを確かめられない欄〔照合が中身を比べない `textarea`、選んだ項目が描かれうる `select` など〕を含む）。伏せた世代・判定できない欄・別の文書を描く要素・shadow root・操作モードは従来どおり断る。値を埋めた欄が空で描かれ画像に値が出ないことを実 Servo の回帰テストで固定する。1 つでも満たさない実装、撮った後に画素を塗る形・スタイルで文字を隠す形で代える変更は従来どおり P0 で指摘する。

#### 受け入れた危険の台帳

次は開発担当の判断で受け入れ、直すのを後回しにした危険である。書いた経路と条件のまま残る挙動は P0・P1 として指摘しない。受け入れの範囲は本表（PR の base の版）を上限とし、決定記録は経緯の補足として同じ base の版を読む。両者が食い違えば本表を正とする。

| 危険 | 受け入れる範囲 | 決定記録 |
| ---- | -------------- | -------- |
| 操作モードのホストの停止が同期で、止まるまで同じ実行スレッドの他の接続も止まる（#1649。#1647 をまとめる。`AISNAP-16`・TASK-130・MS-11） | CDP の `Page.navigate` → `NavigationState::begin_navigation` → `HostRenderer::release_interactive` の、描画ゲートが空いている場合に限るその場での同期の停止。期限のある処理（macOS の RSS 測定のポーリング 500 ms・stderr の回収 500 ms）と、期限の無い処理（RSS の監視スレッドの `join`・kill の後の子の `wait`・egress プロキシの破棄〔起動時に egress プロキシを作った場合。`HostProcess::teardown` の `drop(r)` が accept スレッドの終了を期限なしで `join` する〕・作業ディレクトリの削除）の現行の形に限る | [2026-11-24](docs/decisions/2026-11-24-interactive-host-stop-accepted-risks.md) |
| 止める直前の自然な終了をサーキットブレーカーに数え漏らす（#1646。`RENDER-4`） | `HostProcess::stop` の `try_wait` から `kill` までの隙間に子が自然に終わった場合の、停止 1 回につき最大 1 件の取りこぼしに限る | [2026-11-24](docs/decisions/2026-11-24-interactive-host-stop-accepted-risks.md) |

次は受け入れに含めず、従来どおりの基準で指摘する。

- 停止にかかる時間を延ばす変更（期限の無い処理を遅くする変更を含む）・止まる範囲を広げる変更
- 取りこぼしが起きる隙間を広げる・起きる経路を増やす変更
- 上に書いていない経路で同じ種類の挙動を足す変更

### アーキテクチャ・設計整合（`.claude/rules/coding-rust.md`・`CLAUDE.md`）

| 観点 | 確認内容 | 優先度 |
| ---- | -------- | ------ |
| crate 境界 | 変更が `crates/fandhe-browser-{core,js,ai,cdp,render,profile,cli,mcp}` の想定責務（core: fetch・HTML パース・DOM・query・CSSOM・config・可観測性／js: エンジン抽象・V8・boa／ai: AI 最適化 API・プラグイン API／cdp: CDP 互換／render: Servo ホストへの IPC クライアント（Servo 自体は `servo-host/` 別 workspace）／profile: プロファイル分離／cli: 組み立て・CLI／mcp: 参照プラグイン）に収まっているか（REPAIR-1）。`servo-host/` は本体 workspace の外に置かれ、本体の `members` に入っていないか | P1 |
| 依存方向 | 下記「crate 間の許可依存」節に記載した依存方向に沿っているか・循環がないか・共有型（`AppState` 等）が下位 crate（core）にあるか | P0 |
| レンダリング層の隔離 | `fandhe-browser-render` が Servo 系クレートに依存していないか（Servo は本体 workspace に入れない）。既定ビルド（cli の既定 feature を含む）の依存グラフに Servo 系が含まれないか（RENDER-1）。render は cli の無条件依存（#236）。Servo 本体は別 workspace の子プロセスに限られているかも確認する | P0 |
| JS エンジン抽象 | V8（`rusty_v8`）・`boa` の具象型が `fandhe-browser-js` の外（上位 crate）へ漏れていないか。トレイト抽象越しに利用しているか（JS-1） | P1 |
| 3 OS 対応 | パスを `PathBuf`/`Path::join` で組み立てているか（文字列連結・区切り文字のハードコードがないか）。Windows の長パス・大文字小文字非区別ファイルシステムを考慮しているか。内部データファイルの改行が LF 固定か。OS 固有処理が `cfg(target_os = ...)` で局所化されているか | P1 |
| `docs/spec` 非依存ビルド | コード・`build.rs`・テストが `docs/spec` 配下を読み込んでいないか（`docs/spec` 抜きでビルド・テストが成立するか） | P0 |
| spec 参照規約 | spec の内容を引用・要約する箇所にビヘイビア ID・TASK-n・MS-n が併記されているか（spec ファイルの丸ごとコピーになっていないか）。`docs/spec` 配下自体を本リポ側で編集していないか | P1 |
| エラーハンドリング | ライブラリコードが `Result` を返し panic させていないか（release は `panic = "abort"` 前提） | P0 |

#### crate 間の許可依存

spec `docs/spec/04-behavior/self-repair-design.md`「crate 間の依存方向と `AppState` の配置」節の転記（REPAIR-1 の crate 分割を実装する際の設計制約。本書の表を正とする。TASK-1・TASK-19・TASK-33・TASK-38・TASK-41・TASK-47・TASK-92・TASK-94 が参照）。

| crate | 依存してよい workspace 内 crate |
| ----- | ------------------------------ |
| `fandhe-browser-js` | なし |
| `fandhe-browser-profile` | なし |
| `fandhe-browser-core` | js・profile |
| `fandhe-browser-render` | core |
| `fandhe-browser-ai` | core・profile |
| `fandhe-browser-cdp` | core・profile |
| `fandhe-browser-cli` | core・profile・ai・cdp・render（無条件に依存し、ホストはパスを設定したときだけ起動する。#236） |
| `fandhe-browser-mcp` | なし（HTTP・stdio・JSON Schema の契約のみ） |

- 同じ層の crate 間（ai ⇔ cdp）の依存は禁止する
- `fandhe-browser-js` は core からのみ依存される。cli・ai・cdp・render・mcp は直接依存しない（エンジン feature `js-v8`/`js-boa` は cli → core → js の順に転送し、選択は core の設定で行う）
- `fandhe-browser-render` は cli からのみ依存される（無条件。#236）。render は Servo 系に依存せず core のみに依存する（Servo ホストは `servo-host/` の別 workspace で、本体からは子プロセスとして起動する）。ai・cdp は core が定義する `Renderer` トレイト経由で呼び出し、render に直接依存しない
- 共有型（`AppState` 等）は下位 crate（core）に置く
- 上表に記載のない依存はすべて禁止する（依存は上位から下位への一方向に限る）。追加する場合は下位方向への追加に限り、先に spec 側「crate 間の依存方向と `AppState` の配置」節を更新する（spec 側の更新は誰も確かめない。本書の用途を参照）

### 再利用・アセット化（AI 自己補修性。REPAIR 系ビヘイビア）

| 観点 | 確認内容 | 優先度 |
| ---- | -------- | ------ |
| 単一責務・疎結合 | 1 回の改修が波及する crate・モジュールが最小に保たれているか（REPAIR-1・REPAIR-2） | P1 |
| 構造化された戻り値 | 公開 API の戻り値が将来拡張できる構造を持つ型か（真偽値・フラットな文字列で済ませていないか。REPAIR-4） | P1 |
| スタブの明示 | 未実装・簡易実装箇所が「実装済みを装って」いないか。ドキュメントコメントに将来仕様と対応するビヘイビア ID が明記されているか（REPAIR-3） | P0 |
| コメント規約 | crate・モジュールの入口に `//!`、公開 API に `///` で役割要約があるか。呼び出し元・呼び出し先の文脈、他 crate との契約（公開トレイト・エラー型・前提条件・スレッド安全性）が書かれているか。逐語説明や spec 本文の長い引用になっていないか | P2 |
| テストとビヘイビア ID の対応 | 挙動がビヘイビア ID（例: `CORE-1`）に対応づけてテストされ、テスト名またはドキュメントコメントに ID が記されているか。ユニットテストと結合テストが併置され、期待値が具体値で書かれているか | P1 |
| スコープ外事項の追跡 | diff 全体から読める当該 PR の主題と関係のない変更が混入していないか。混入していれば別 PR に分け、Issue で追跡する（`.claude/rules/out-of-scope-tracking.md`。スコープ外混入は `.claude/rules/conventional-commits.md` の禁止事項） | P1 |

### 規約（表記・コミット）

| 観点 | 確認内容 | 優先度 |
| ---- | -------- | ------ |
| 日本語規約 | コード内コメント・ドキュメントが日本語で書かれているか。エラーメッセージ・ログ・CLI 出力・API レスポンス等プログラムの出力文字列が英語になっているか（`.claude/rules/japanese-style.md`） | P2 |
| Conventional Commits | コミットメッセージと PR タイトルの type（`commitlint.config.mjs` の 9 種）と形式は、CI（`ci.yml` の `lint-docs`）が commitlint で検査する（コミットは PR のコミット範囲、PR タイトルは API で取り直した今の題名。squash マージで PR タイトルが main のコミットになるため）。PR タイトルだけの編集では CI が走らないため、題名を直したら `lint-docs` を再実行する。マージ時の題名（マージ画面での書き換えを含む）と、説明文が日本語かは CI が検査せず、マージする人が見る（#1655）。題名だけの編集で検査が走らないことは受け入れ済みで、指摘しない（2026-11-25 開発者判断。`docs/decisions/2026-11-25-pr-title-edit-gap.md`）。受け入れはこの 1 点に限り、PR を開いたとき・push したときの題名の検査の欠けや、他の検査の欠け・緩めの根拠にしない。PR タイトルは本レビューに渡らないため、レビューでは確認しない。`commitlint.config.mjs`・`commitlint.pr-title.config.mjs`・`scripts/lint-docs.sh`・`lint-docs` ジョブの変更で、検査の対象（コミット範囲・PR タイトル）と type の範囲を狭めていないかは「CI・ワークフロー」と同じく確認する | 指摘しない（CI が検査）。検査を狭める変更は P1 |

### CI・ワークフロー

| 観点 | 確認内容 | 優先度 |
| ---- | -------- | ------ |
| 第三者 action の固定 | サードパーティ action はコミット SHA で固定されているか | P0 |
| Fandhe-AI/actions の例外 | `Fandhe-AI/actions` は組織内（first-party）の上流リポジトリであり、上記「第三者 action の固定」の対象ではない。reusable workflow への参照は組織方針（2026-08-18 オーナー判断）により可変タグ `@latest` の使用が認められている。`@latest` への統一・SHA pin の除去を指摘しない。`release.yml` が呼ぶ `crates-release.yml`（crates.io 公開）も例外ではなく `@latest` で参照する（2026-12-06 に置いた 40 桁 SHA 固定の例外は、2026-12-11 のオーナー決定で撤回した）。この参照を SHA 固定へ戻すよう指摘しない | 指摘しない（例外） |
| `ai-review.yml` の同期 PR skip | `ai-review.yml` の `skip-branch-prefixes: chore/skills-update-,chore/submodule-update-` は、`update-external.yml` が生成する日次同期 PR（上流の取り込みで、指摘があってもその PR では直せない。修正先は取り込み元の上流リポジトリ）の AI レビューを skip するためのオーナー判断による受容済みの設定である（2026-10-05 オーナー判断。Fandhe-AI/actions の `ai-review/README.md`「`skip-branch-prefixes` の受容済み残留リスク」〔2026-09-24〕と同じ運用で、yadori・fandhe-container・fandhe-backend も同じ設定）。ブランチ名接頭辞のみで判定するため push 権限者が gate を回避できる点は受容済みで、この 2 接頭辞の設定そのもの・その追加を指摘しない。第三者の write コラボレーターを迎える場合は入力を空に戻す。2026-12-07 から、skip 対象 PR に付く AI レビューは無い（`ai-review / ai-review-gate` も skip を通す）。これで残留リスクは増えており、残る防御は CI の必須チェックとレビュースレッドの解決だけである。これを承知のうえで 2026-12-07 にオーナーが再受容した。一方、この 2 接頭辞以外の追加・`skip-*` 系の条件拡大（actor・ラベル等による skip の新設）・fork PR への拡大は従来どおり「品質ゲートの破壊」として P0 で指摘する | 指摘しない（受容済みの例外。範囲拡大は P0） |
| runner 方針 | public リポジトリのため既定は GitHub ホステッドランナー。self-hosted の使用が許可されるのは `ai-review.yml` が呼ぶ reusable workflow（`ai-review-multi.yml`）の review ジョブのみ（provider: codex・antigravity・local LLM。組織承認済み例外。codex は 2026-08-07、antigravity は 2026-12-05、local LLM は 2026-12-06。provider ごとの専用ランナーは非 root・sudo なし・docker.sock なし・PAT なし・1 ランナー 1 provider）。`preflight`/`post_feedback`/集約の `ai-review-gate` を含む他ジョブ・他 workflow は GitHub ホステッドランナーになっているか（次の 2 つの別枠を除く。どちらも review ジョブの例外とは別枠の限定的な許可。(a) `ai-review.yml` の wrapper が `post-feedback-runner: gha-light-public`〔preflight と post_feedback〕と `gate-runner: gha-light-public`〔gate〕を渡すことは可。組織承認済み 2026-12-09。wrapper に渡す runner 宣言はこの 2 つだけで、wrapper に `runs-on`・`runner`・`runner-label` など他の runner 宣言を足さない。(b) 軽量の job〔`ci.yml` の `changes` など〕の `runs-on` は、単独のラベル `runs-on: gha-light-public` と書いて light-public へ載せてよい。組織承認済み 2026-12-10。条件は Fandhe-AI/actions の `docs/runner-policy.md` §3 に従い、ここへ書き写さない〔要点: ビルド・テスト・Docker・sudo・apt を使わず、`GITHUB_TOKEN` 以外の secrets を受け取らず、影響の大きい書き込みをしない〕。`self-hosted` などほかのセルフホストのラベル・配列〔`[self-hosted, gha-light-public]`〕は従来どおり禁止。(a)(b) とも条件は同 §3 に従う）。適用条件・例外が及ばない範囲は Fandhe-AI/actions の `ai-review/docs/runner-exception.md` に従う | P0 |
| permissions | ワークフロー・ジョブの `permissions` が最小権限で明示されているか | P0 |
| secrets の扱い | secrets が `pull_request` イベントのログへ出力されていないか | P0 |
| CI パイプライン本体（`ci.yml`・`release.yml`） | `ci.yml` は `push`（main）/`pull_request` で起動する（`workflow_dispatch` は手動再実行用に併存）。`release.yml` は crates.io 公開用（#1531・#1543。8 crate と別 workspace の Servo ホストの 9 件・dry-run 既定・Environment 承認・途中再開）で、意図的設計として引き続き `workflow_dispatch` 限定。package・build・verify・precheck〔dry-run のときだけ〕・publish は Fandhe-AI/actions の `crates-release.yml` の呼び出し（本体とホストで 2 回）が担い、認証は `auth: oidc`（crates.io の Trusted Publishing。Fandhe-AI/actions#421）。呼び出しジョブの `permissions` はそのまま publish ジョブの権限になるため、呼び出しジョブ（`release`・`release-host`）は `contents: read` と `id-token: write` の 2 つだけにする（呼び出しジョブへのそれ以外の権限の追加、呼び出しでないジョブ〔`guard`・smoke〕・トップレベルへの `id-token` の付与、書き込み権限、`auth: token` への戻し、secret の受け渡し〔`secrets: inherit`・`CARGO_REGISTRY_TOKEN` を含む〕は P0。新しい crate の初回公開は `release.yml` に token の経路を足さず、`.claude/rules/ci.md`「公開」の手順で所有者が手元で行う）。共通ワークフローが持たない公開前の検査（main の ref・公開済み crate の commit・Environment の required reviewers）は `guard` ジョブ（`scripts/release.sh guard`）、検証ビルドの前提とスモークは `scripts/release-build-prepare.sh`・`scripts/release-build-check.sh`、公開後のスモークは `scripts/release-smoke.sh`・`scripts/release-install.sh`・`scripts/release-host-env.sh`、公開可否と呼び出しの形の検査は `make check-publish-ready`。`ci.yml` への変更では、3 OS（Linux・macOS・Windows）を OS ごとの明示ジョブで備えているか（matrix は required の check 名が変わるため使わない）、`changes` ジョブの docs-only 判定（`scripts/ci-changes.sh`）が fail-closed のままか、本リポに存在しない `make` ターゲット・`scripts/` を前提にした（fandhe-db 由来のような）ジョブが混入していないかを確認する | P1 |
| 依存監査パイプライン | `rust-lint` ジョブ（ubuntu。OS 非依存）の `cargo deny check` が advisories・bans・licenses・sources の 4 つを維持しているか（TASK-77・#64）。許可外ライセンスを reject する fail-closed 性の negative test（`make check-deny-license-reject`。同ジョブ内のステップ。TASK-9.1・#338・REPAIR-8）を外していないか | P2 |
| 対象サイト群の回帰チェック | `harness-*` ジョブの `[compat-regression]` ステップ（`harness/compat-regression/check-matrix.sh`。閾値 70%・TASK-9.2・REPAIR-8・COMPAT-1/COMPAT-4）。判定は全体・static/spa/form（lazy・table は実測が 70% 未満のため判定対象外。含める基準変更は人間判断が必要で別 Issue）。実マトリクス `harness/compat-practical/results/matrix.json`（TASK-71.3・#920）は実測から `make_matrix.sh` で生成したもので、ファイル不在は exit 2（fail-closed）。`ci.yml`・`Makefile`・`scripts/harness.sh` の変更では (1) `matrix.json` が実測から生成されたもので手編集されていないこと、(2) 閾値 70 を下げていないこと・類型別の閾値上書き（`--category-threshold` 等）を導入していないこと・判定類型を減らしていないこと、(3) `--allow-missing` を再導入していないこと、を確認する。同ジョブは `harness/compat-practical/` の自己テスト・tasks.json 検証も実行する（TASK-71.1・TASK-71.2・MEAS-4。`make check-compat-practical`。要 node 22 以降（組み込み WebSocket）・jq。実バイナリ起動の `run_core.sh` 本番実行は CI 対象外で、自己テストは偽 CDP サーバーのみ使う。ネットワーク・secrets 不使用） | P2 |
