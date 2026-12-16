---
paths:
  - ".github/workflows/ci.yml"
  - "Makefile"
  - "Cargo.toml"
  - "Cargo.lock"
  - "crates/fandhe-browser-cli/Cargo.toml"
  - "crates/fandhe-browser-render/**"
  - "scripts/check-render-isolation.sh"
  - "scripts/check-servo-host-isolation.sh"
  - "scripts/check-egress-constants.sh"
  - "scripts/check-js-engine-isolation.sh"
  - "scripts/check-static-link.sh"
  - "scripts/check-dynamic-link-macos.sh"
  - "scripts/macos-dylib-allowlist.txt"
  - "scripts/check-dynamic-link-windows.sh"
  - "scripts/windows-dll-allowlist.txt"
  - "scripts/harness.sh"
  - "scripts/deny.sh"
  - "servo-host/Cargo.toml"
  - "servo-host/Cargo.lock"
  - "servo-host/deny.toml"
  - "deny.toml"
  - "harness/compat-regression/**"
  - "harness/compat-practical/**"
  - "harness/container-memory/**"
  - "harness/puppeteer-connect/**"
  - "harness/binary-size/**"
description: >
  既定ビルド・Servo ホスト・JS エンジン構成の分離、配布バイナリのリンク検査、ライセンス・動作率回帰・ハーネス自己テスト・
  バイナリサイズの検証（XOS・REPAIR 系）。ci.md の「分離・構成の検証」から分けた。ジョブ構成・3 OS CI は ci.md を読む。
---

# CI・ローカル検証規約（分離・構成の検証）

`.claude/rules/ci.md` の「分離・構成の検証」を分けた。ローカルゲート・ジョブ構成と required checks・3 OS CI・公開の要点は同ファイルを読む。

## 分離・構成の検証

- 既定ビルドに Servo が含まれないことを `cargo tree` で検証する（RENDER-1）。判定ロジックの正本は `scripts/check-render-isolation.sh`（`make check-render-isolation` から呼ぶ薄いラッパー）で、CI では `harness-*` ジョブの `[render-isolation]` ステップが同スクリプトを直接実行する（TASK-34.1・Issue #465）。`fandhe-browser-cli` の既定 feature も検査対象だが、cli の manifest が無い場合は NG（fail-closed。TASK-41.5・#174・#633）
- Servo ホスト（`servo-host/`。別 workspace・別 `Cargo.lock`）が本体 workspace から分離されていることを `scripts/check-servo-host-isolation.sh` で検証する（TASK-38・`RENDER-1`・#985）。`cargo metadata --no-deps` の members に `servo-host` が現れないことと、ルート `Cargo.lock` に `servo`・`mozjs` 系パッケージが無いことを判定する。`make check-workspace-manifest` から呼ばれ、CI では `servo-host-ubuntu` の `[render-isolation]` ステップが `scripts/check-render-isolation.sh`（検査 C として本スクリプトとその自己テストを呼ぶ）経由で実行する（`harness-*` にあった重複ステップは #995 で削除）
- egress プロキシ（本体）と servo-host の中継で複製している上限値の一致を `scripts/check-egress-constants.sh`（`make check-egress-constants`。RENDER-3・#1450）で検証する。`check-render-isolation.sh` の検査 F として呼ばれ、`[render-isolation]` ステップ（`harness-*`・`servo-host-ubuntu`）が実行する。
- JS エンジン構成の依存グラフを `cargo tree` で検証する（TASK-32.4・`JS-1`・Issue #168）。軽量ビルド（`--no-default-features --features js-boa,plugin-registry`）に `v8` が、エンジンなし（`--no-default-features`）に `v8`・`boa_engine` が含まれないことを `scripts/check-js-engine-isolation.sh`（`make check-js-engine-isolation`）で判定し、CI では `harness-*` ジョブの `[js-engine-isolation]` ステップが直接実行する。軽量ビルドの build・test は `rust-features-*` ジョブの `[js-boa]` ステップ、両エンジン同梱の共通テストは同ジョブの `[default]` ステップで実行する
- musl 配布バイナリ（既定・軽量）の動的リンクなし検査（TASK-93.3・`PLUG-1`・`CTR-4`・Issue #362）: 判定の正本は `scripts/check-static-link.sh`（`make check-static-link`）。CI では `harness-ubuntu` の `[static-link]` ステップ（musl-tools の導入・自己テスト・検査）が実行する。Linux の ELF 成果物の検査のため ubuntu のみ（macOS・Windows は次項以降。`[mcp-envelope-smoke]` と同様に OS 固有の検査で、3 OS 共通の検査を特定 OS だけ飛ばすものではない）。`make ci` には含めない。ビルド先は `target/` の外（`RUNNER_TEMP`）で cache 対象外。`*-linux-gnu` のネイティブ配布物は対象外（#363）
- macOS 配布バイナリ（既定・軽量）の動的リンク検査（TASK-93.4・`PLUG-1`・Issue #364）: 判定の正本は `scripts/check-dynamic-link-macos.sh`（`make check-dynamic-link-macos`。許可リストは `scripts/macos-dylib-allowlist.txt`）。#363 のオーナー判断（2026-10-12）で当面は記録のみ（許可リスト外は warning で失敗させない。検査不能はモードに関係なく NG）。許可リスト確定後に `MACOS_DYLIB_MODE` の既定（`scripts/harness.sh`）を `enforce` へ切り替える。CI では `harness-macos` の `[dynamic-link-macos]` ステップ（PR では skipped。main・`workflow_dispatch` のみ）が実行し、`harness-ubuntu` は合成データの自己テストだけを PR でも回す。`make ci` には含めない。ビルド先は `RUNNER_TEMP` で cache 対象外
- Windows 配布バイナリ（既定・軽量）の動的リンク検査（TASK-93.5・`PLUG-1`・Issue #365）: 判定の正本は `scripts/check-dynamic-link-windows.sh`（`make check-dynamic-link-windows`。許可リストは `scripts/windows-dll-allowlist.txt`。`dumpbin -dependents` で通常・delay load の DLL を照合）。#363 のオーナー判断で当面は記録のみ（検査不能はモードに関係なく NG。CRT 系 DLL が出たら `+crt-static`〔#917〕の確認用 warning）。許可リスト確定後に `WINDOWS_DLL_MODE` の既定（`scripts/harness.sh`）を `enforce` へ切り替える。CI では `harness-windows` の `[dynamic-link-windows]` ステップ（PR では skipped。main・`workflow_dispatch` のみ）が実行し、`harness-ubuntu` は合成データの自己テストだけを PR でも回す。`make ci` には含めない。ビルド先は `RUNNER_TEMP` で cache 対象外
- ライセンス検査は `rust-lint` ジョブの `cargo deny check advisories bans licenses sources` で行う（[licensing](./licensing.md)）。Servo ホストは同ジョブの `scripts/deny.sh servo-host` ステップ（servo 時。`servo-host/deny.toml`。OSS-2・OSS-3）
- 対象サイト群の動作率回帰チェック（`REPAIR-8`・`COMPAT-1`・`COMPAT-4`。TASK-9.2）:
  `make check-compat-regression`（CI では `harness-*` ジョブの `[compat-regression]` ステップ）が
  `harness/compat-regression/check-matrix.sh --threshold 70 --categories static,spa,form` で
  全体と static/spa/form（存在必須として明示列挙）の動作率が閾値 70% 以上かを判定する。
  lazy・table は実測が 70% 未満のため判定対象に含めていない（閾値は緩めていない。含める基準変更は人間判断が必要なため別 Issue で扱う）。
  実マトリクス `harness/compat-practical/results/matrix.json` は実測（`run_core.sh`）から
  `make_matrix.sh` で生成してコミット済み（TASK-71.3・#920）。`--allow-missing` は渡さず、
  ファイル不在は exit 2（fail-closed）。手編集せず、再計測して再生成する
  スキーマ契約・終了コードは `harness/compat-regression/README.md` を参照
- コミット済み実マトリクスの生成スクリプト `harness/compat-practical/make_matrix.sh`（TASK-71.3・Issue #312・#920。`core_results.jsonl` と PoC-9 の Chromium 参照データ `reference/chromium_results.json` を `id` で突合。CI では `--validate-only` で入力の整合のみ検査。詳細は `harness/compat-practical/README.md`）
- 実測ハーネス compat-practical の自己テスト（`MEAS-4`。TASK-71.1・TASK-71.2・TASK-71.3）は `make check-compat-practical`（`make ci` に含む。要 jq・node 22 以降）。CI では `harness-*` ジョブの `[compat-regression]` ステップ内で `harness/compat-practical/self-test.sh` を実行する。`run_core.sh` の自己テストは偽 CDP サーバー（`fake_cdp_server.mjs`）のみを使い、実バイナリ・ネットワークへは出ない
- 許可外ライセンス（GPL/AGPL/LGPL/MPL-2.0・ライセンス未記載）を持つ canary を `cargo deny` が reject することを `make check-deny-license-reject` で検証する（TASK-9.1・REPAIR-8）
- コンテナ同時起動の集約メモリ測定スクリプトのオフライン自己テスト（`CTR-3`・`CTR-7`・`MEAS-6`。TASK-67・#929）は `make check-container-memory`（`make ci` に含む。要 jq・Linux のみ）。CI では `harness-ubuntu` の `[container-memory-selftest]` ステップが `harness/container-memory/self-test.sh` を実行する。偽 docker シムと偽の cgroup / proc / meminfo を使い、実 docker・実測は行わない。測定対象がホストの cgroup v2・`/proc` で Linux 固有のため ubuntu のみ（`[static-link]` と同じ。3 OS 共通の検査を特定 OS だけ飛ばすものではない）。実測（`make measure-container-memory`）は専用マシンで人間が実行し、`make ci` と CI には含めない
- Puppeteer 接続試験ハーネスのオフライン自己テスト（`CDP-3`。TASK-45.2）は `make check-puppeteer-connect`（`make ci` に含む。要 node）。CI では `harness-*` ジョブの `[puppeteer-connect-selftest]` ステップが `harness/puppeteer-connect/self-test.sh` を実行する。`stages.mjs` と Rust パーサーの契約テスト `cdp3_stages_mjs_result_line_satisfies_rust_contract`（`tests/puppeteer_contract.rs`。要 node）は `#[ignore]` で既定の `cargo test` から外れ、self-test.sh が `--ignored` 付きで実行する（0 件実行は fail-closed）
- feature 無効（既定）時のリリースバイナリサイズが `RENDER-2`（基準は `CORE-2` と同じ「Chromium 比 80% 以上削減」）の上限以下かを `make check-binary-size`（CI では `harness-*` ジョブの `[binary-size]` ステップ・3 OS）で検証する（TASK-34.2・TASK-34.3）。既定 package `fandhe-browser-cli` が workspace に無い場合は exit 2（fail-closed。#633。詳細は `harness/binary-size/README.md`）
