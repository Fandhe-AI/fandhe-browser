# MCP エンベロープのトークン量・レイテンシ増分の測定レポート（PLUG-5）

- **対応ビヘイビア**: PLUG-5（方式 B 本体を MCP エンベロープで包んだときのトークン増分・レイテンシ増分の実測）
- **対応タスク**: TASK-97（97.2）
- **マイルストーン**: MS-9
- **参考**: 方式 B（`AISNAP-1`・`GET /ai/snapshot`）・PoC-15・[PLUG-4 レポート](./mcp-token-reduction-report.md)
- **基準コミット**: `3a12b99a`（#1621・PR #1745。MCP の公開ツールを 2 件から 4 件〔navigate・snapshot・click・fill〕にした後。トークン表・レイテンシとも 100 回で再生成した。トークン数は前回〔`5383534`・TASK-125 後〕と同じ）。前回までの測定は Linux・`5383534`（当初は `5142a53`）
- **関連 Issue**: #385（ハーネス）・#386（実測とレポート化）・#830（TASK-23.8 の再測定）・#387（目標妥当性の判断）

本レポートは測定結果の記録であり、`PLUG-5` に数値目標はないため判定は含まない。目標としての妥当性の判断は #387 が行う。

## 測定方法

- 実行: `make measure-mcp-envelope MCP_ENVELOPE_ARGS="--iterations 100 --markdown"`
- 構成: loopback の本物の ai ルータ（`GET /ai/snapshot`）に、mcp バイナリ（`snapshot` ツール）を stdio で接続する
- 実装: `crates/fandhe-browser-ai/benches/mcp_envelope.rs` ほか `benches/mcp_envelope/`
- 入力: `crates/fandhe-browser-ai/benches/fixtures/` の合成 5 ページ（実サイトではない）
- トークナイザ: `cl100k_base`
- 系列: rawHtml = 生 HTML、direct = 方式 B 本体（応答本文）、mcpText = MCP の `result.content[0].text`、mcpLine = JSON-RPC 応答行全体（改行除く）
- 増分: envelope = mcpLine - direct。envelopePct = envelope / direct * 100。削減率 = `(1 - 系列 / raw) * 100`
- レイテンシ増分: 同じ反復番号どうしの MCP - 直接。MCP 経路は mcp から ai ホストへの HTTP ホップを含む。パーセンタイルは nearest-rank。反復は 1 fixture あたり 100 回（ウォームアップ別）
- 注記: JSON-RPC 応答行のバイト数は request id の桁数で変わるため、表には載せない（TSV 出力には出る）。トークン数は id が 3 桁以内なら変わらない
- 同期: トークンブロックは `render_markdown` の出力を逐語で貼ったもので、e2e テスト `plug5_e2e_mcp_snapshot_matches_direct_and_envelope_is_positive` が一致を検査する。snapshot の形が変わったらテストが落ちるので、上記コマンドで再生成して貼り直す。レイテンシは環境依存のため検査しない

## 測定環境

- OS: macOS（Darwin 25.6.0 arm64）
- CPU: Apple M5
- Rust: rustc 1.100.0（release ビルド）
- iterations: 100

## 結果

### トークン

### Per site (tokens)

| name | rawHtmlTokens | directTokens | mcpTextTokens | mcpLineTokens | envelopeTokens | envelopePct | directBytes | directReductionPct | mcpReductionPct |
| ---- | ------------- | ------------ | ------------- | ------------- | -------------- | ----------- | ----------- | ------------------ | --------------- |
| example-minimal | 103 | 76 | 76 | 117 | 41 | 53.9 | 307 | 26.2 | -13.6 |
| wikipedia-article | 56482 | 33176 | 33176 | 39054 | 5878 | 17.7 | 115821 | 41.3 | 30.9 |
| hn-list | 10220 | 11315 | 11315 | 13490 | 2175 | 19.2 | 37969 | -10.7 | -32.0 |
| login-form | 284 | 173 | 173 | 232 | 59 | 34.1 | 651 | 39.1 | 18.3 |
| mdn-docs | 19005 | 25199 | 25199 | 28086 | 2887 | 11.5 | 80377 | -32.6 | -47.8 |

### Summary (tokens)

| metric | mean | min | max |
| ------ | ---- | --- | --- |
| DirectReductionPct | 12.7 | -32.6 | 41.3 |
| McpReductionPct | -8.8 | -47.8 | 30.9 |
| EnvelopeTokens | 2208.0 | 41.0 | 5878.0 |
| EnvelopePct | 27.3 | 11.5 | 53.9 |

### レイテンシ

### Latency (iterations=100)

| fixture | path | p50Ms | p95Ms | meanMs |
| ------- | ---- | ----- | ----- | ------ |
| example-minimal | direct | 0.192 | 0.252 | 0.183 |
| example-minimal | mcp | 0.292 | 0.442 | 0.293 |
| example-minimal | increment | 0.096 | 0.189 | 0.110 |
| wikipedia-article | direct | 11.904 | 12.713 | 12.001 |
| wikipedia-article | mcp | 13.405 | 14.384 | 13.521 |
| wikipedia-article | increment | 1.496 | 1.918 | 1.520 |
| hn-list | direct | 3.769 | 3.886 | 3.772 |
| hn-list | mcp | 4.360 | 4.510 | 4.373 |
| hn-list | increment | 0.601 | 0.746 | 0.601 |
| login-form | direct | 0.202 | 0.255 | 0.199 |
| login-form | mcp | 0.272 | 0.331 | 0.269 |
| login-form | increment | 0.071 | 0.080 | 0.070 |
| mdn-docs | direct | 5.087 | 5.267 | 5.106 |
| mdn-docs | mcp | 6.129 | 6.285 | 6.144 |
| mdn-docs | increment | 1.033 | 1.213 | 1.038 |
| ALL | direct | 3.769 | 12.130 | 4.252 |
| ALL | mcp | 4.360 | 13.631 | 4.920 |
| ALL | increment | 0.596 | 1.668 | 0.668 |

## 所見

- 方式 B 本体の対生 HTML 削減率は 5 サイト中 3 サイトで正（example-minimal 26.2%・wikipedia-article 41.3%・login-form 39.1%）、hn-list（-10.7%）・mdn-docs（-32.6%）は負（平均 12.7%、範囲 -32.6% から 41.3%）。MCP 応答行全体では平均 -8.8%。TASK-125 で応答に `generation`・`mode` を足し（`AISNAP-20`）、方式 B 本体が各サイト 8 トークン増えた。snapshot が JSON ツリー形式のため一部ページで生 HTML より大きい（`AISNAP-6`・TASK-19 の論点）
- エンベロープ（JSON-RPC フレーム等）のトークン増分は 41 から 5878 トークン（平均 2208.0）、方式 B 本体に対して 11.5% から 53.9%（平均 27.3%）。小さいページほど比率が大きい
- レイテンシ増分（MCP - 直接）は全体で p50 0.596 ms、p95 1.668 ms、平均 0.668 ms。小ページ（example-minimal・login-form）は約 0.1 ms、wikipedia-article は p50 1.496 ms。前回（Linux・`5383534`）は全体で p50 0.997 ms、p95 2.687 ms。環境が違うため参考比較にとどまる
- PLUG-4 レポートは MCP の text コンテンツのみを数えるが、本レポートの mcpLine は JSON-RPC 応答行全体を数える。両レポートの数値は定義が異なる
- 入力は合成 fixture であり、実ページの値ではない。レイテンシは測定環境に依存する

### TASK-23 改善前後（#830）

| 指標 | 改善前（`82ab0dd` のレポート値） | 改善後（`5383534`） |
| ---- | -------------------------------- | ------------------- |
| DirectReductionPct の平均 | -73.2% | 16.6% |
| McpReductionPct の平均 | -107.8% | -5.2% |
| EnvelopeTokens の平均 | 3486.2 | 2266.2 |
| EnvelopePct の平均（最小〜最大） | 19.5%（12.0〜32.1） | 29.5%（12.3〜60.3） |
| レイテンシ増分 全体 p50 / p95 | 1.330 / 3.867 ms | 0.940 / 2.571 ms |

改善前のレイテンシは別コミット・別の実行での計測のため、参考比較にとどまる。達成可否の判断はしない（#387）。全体の対照表は [TASK-23 再測定レポート](./token-reduction-remeasurement-report.md) を参照。

## 引き継ぎ・スコープ外

- 目標妥当性の判断: #387（人間担当）
- in-process の `dispatch`（TCP なし）系列のレイテンシ追加（#385 からの申し送り。別 Issue 候補）
- ホストへの `/ai/navigate` 実装後の、MCP の navigate 経由での測定への切り替え（REPAIR-3）
- snapshot 形式の縮小による削減率の改善（`AISNAP-6`・TASK-19）
- 実ページ（PoC-15 相当）での再測定、Windows での測定（Profile が unix 専用）
