---
paths:
  - ".github/**"
  - "scripts/**"
  - "Makefile"
  - "harness/**"
  - "**/Cargo.toml"
  - "**/Cargo.lock"
  - "**/deny.toml"
  - "**/about.toml"
  - "rust-toolchain.toml"
  - ".cargo/**"
  - "servo-host/**"
  - "crates/fandhe-browser-render/**"
  - "benches/**"
  - "tests/**"
  - "lefthook.yml"
  - "commitlint*.mjs"
  - "Dockerfile"
  - "compose.yaml"
  - "docker/**"
---

# CI・ローカル検証規約（リポ固有。XOS・REPAIR 系ビヘイビア）

## 分割先（paths を狭めた rule）

次の節は、その作業ファイルの編集時だけ読み込まれる別の rule に分けた。旧節名で参照されたときはここから辿る。

| 旧節名 | 分割先 | 読み込み条件 |
| --- | --- | --- |
| 「分離・構成の検証」 | [ci-isolation](./ci-isolation.md) | 検証のスクリプト・ハーネス等の編集時 |
| 「手動計測 workflow」・「main の CI の失敗通知」 | [ci-aux-workflows](./ci-aux-workflows.md) | `xos-measure.yml`・`main-red-notify.yml` の編集時 |
| 「公開」（`make check-publish-ready` の項を除く） | [ci-release](./ci-release.md) | `release.yml`・release 系 scripts・`rust-toolchain.toml`・`.cargo/config.toml` の編集時 |

本ファイルに残す主題: ローカルゲート・ジョブ構成と required checks・docs-only の判定・3 OS CI・`make check-publish-ready`・ワークフロー変更時の注意。

## ローカルゲート（コミット・PR 前）

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

- テストは変更のたびに全件実行し、失敗・警告を 1 件でも残したまま進めない（fail-closed。REPAIR-5・REPAIR-6）
- feature gate を触った場合は該当 feature の有無の両方で検証する（`rendering` feature は #236 で廃止済み。Servo 隔離は `make check-render-isolation`）
- 上記ゲートは手動で実行する規約で、git hooks（lefthook）では強制しない。GitHub Actions で実行する検査は hooks で重複実行せず、hooks は CI に無い秘密情報検査と軽量な整形・コミットメッセージ検査に限る（`lefthook.yml`。pre-push は置かない。フック編集の方針・時間予算は [git-hooks](./git-hooks.md)）

## ジョブ構成と required checks

`ci.yml` は matrix・reusable workflow 呼び出しを使わない OS ごとの明示ジョブで構成する。job-level `if` でスキップされた matrix ジョブは展開されず check 名が変わり、required を満たせなくなるため。`ci.yml` が出す check-run はすべて required にする（自動マージは required でない check-run が 1 件でもあるとマージしない）。非 required の補助ジョブを追加しない（`rust-features-ubuntu` の 3 分割〔#1764〕で足した `rust-features-ubuntu-engines`・`rust-features-ubuntu-boa` は、マージ直後〔2026-11-28〕に ruleset の required へ追加済みで、ほかのジョブと同じく required。[github-actions](./github-actions.md)「必須チェックとジョブ名」の例外 1。オーナー判断 2026-11-28。`rust-test-ubuntu` の 2 分割〔#1796〕で足した `rust-test-ubuntu-engines` も、分割の PR のマージの後〔2026-11-30〕に ruleset の required へ追加済み。同じく例外 3。オーナー判断 2026-11-30）。

| ジョブ | OS | 実行条件 | 内容 |
| ------ | -- | -------- | ---- |
| `changes` | `gha-light-public`（軽量 job の別枠。[github-actions](./github-actions.md)「runner 方針」） | 常時 | 変更ファイルから `rust`・`harness`・`servo` を判定（`scripts/ci-changes.sh`。`servo` は `servo-host-{ubuntu,macos,windows}` と `rust-lint` のホスト deny ステップが消費する） |
| `lint-docs` | ubuntu | 常時 | markdownlint・yamllint・editorconfig-checker・commitlint（PR のみ。PR のコミット範囲と PR 題名。題名は API で取り直し `scripts/lint-docs.sh pr-title`〔`defaultIgnores` を無効にした `commitlint.pr-title.config.mjs`〕で検査する。#1655。題名だけの編集では走らないため、題名を直したら `lint-docs` を再実行する。マージ時の題名はマージする人が見る） |
| `rust-lint` | ubuntu | rust または servo | `cargo fmt --all --check`・`cargo deny check`・`make check-deny-license-reject`。servo 時はさらにホストの `cargo deny`（`scripts/deny.sh servo-host`。ホスト用 `servo-host/deny.toml`） |
| `rust-test-{ubuntu,macos,windows}` | 3 OS（macOS・Windows は PR では skipped） | rust | clippy（`--all-features -D warnings`）・`cargo test --workspace --all-features`。ubuntu はさらに `real_host`・`cdp_real_host`（`test = false` で `--all-targets` から外れる）の明示 clippy（コンパイル確認のみ・ホスト不要。#998）。ubuntu の `cargo test` は次の `rust-test-ubuntu-engines` と分担する（`rust-test-ubuntu` は lib・bin・`test = true` の example・doc test と、JS エンジン別でない結合テスト） |
| `rust-test-ubuntu-engines` | ubuntu（PR でも実行） | rust | `cargo test --workspace --all-features` のうち JS エンジン別の結合テスト（名前が `_boa`・`_v8` で終わるか `boa_`・`v8_` で始まるもの）。1 ジョブでは PR の CI の最長（504〜707 秒）だったため 2 ジョブに分けた（オーナー判断 2026-11-30。[github-actions](./github-actions.md)「必須チェックとジョブ名」の例外 3）。振り分けは `scripts/ci-test-shard.sh`（`cargo metadata` の target から毎回作り、当たらない target はすべて `rust-test-ubuntu` に入る。`-p` は依存の feature の解決が変わるため使わず、`--lib`・`--test <name>` などの target の選択で分ける）。両ジョブとも先に `cargo test --workspace --all-features --no-run` で全 target をビルドする。cache は `test-v6` を共有し、保存は `rust-test-ubuntu` だけ |
| `rust-features-macos` | macOS（PR では skipped） | rust | 既定 feature・エンジンなし・両エンジン同梱・`js-boa` 軽量ビルド・`js-v8` 単独の clippy / test。さらに `[plugin-registry]` ステップで ai の登録機構 off（`--no-default-features`）の clippy / test（#822） |
| `rust-features-ubuntu{,-engines,-boa}` | ubuntu（PR でも実行） | rust | 上と同じ検査を Windows と同じ組で 3 ジョブへ並列分割（1 ジョブでは PR の CI の最長〔868〜1226 秒。2026-11-28 時点の直近の成功した PR 8 件〕だったため。オーナー判断 2026-11-28）。`rust-features-ubuntu`: 既定 feature・`[plugin-registry]`・`js-v8` 単独・cli エンジンなし check、`-engines`: core 単独・両エンジン同梱、`-boa`: `js-boa` 軽量ビルド・`js-boa` 単独。cache は 3 ジョブで 1 個（`features-v4`）を共有し、保存は `rust-features-ubuntu` だけ（容量の上限に近いため。[github-actions](./github-actions.md)「キャッシュ方針」） |
| `rust-features-windows-{default,engines,boa}` | windows（PR は skipped） | rust | 上と同じ検査を feature 構成の組ごとに 3 ジョブへ並列分割（`rust-features-windows` 1 ジョブでは cache なしで約 32 分・cache ありでも 15〜17 分かかったため。オーナー判断 2026-10-12。`default`: 既定 feature・`js-v8` 単独・cli エンジンなし check、`engines`: core 単独・両エンジン同梱、`boa`: `js-boa` 軽量ビルド・`js-boa` 単独） |
| `harness-{ubuntu,macos,windows}` | 3 OS（macOS・Windows は PR では skipped） | rust または harness | 分離検証・ハーネス自己テスト・サイズ検査（[ci-isolation](./ci-isolation.md)。`mcp-envelope` は unix のみ） |
| `servo-host-ubuntu` | ubuntu | servo（PR でも実行） | Servo ホスト（`servo-host/`。別 workspace）の `cargo fmt --check`・clippy（dev・`--all-targets`・`-D warnings`）・test（契約テストを含む）・render の実ホスト結合テスト `tests/real_host.rs`（`[render-real-host]`。ホストの dev バイナリを `FANDHE_BROWSER_RENDER_HOST` に渡して `cargo test -p fandhe-browser-render --test real_host` を明示実行。`test = false` のため既定の `cargo test` に入らず、明示 clippy を持つ。未設定は panic で fail-closed、実行件数 0 も失敗。本体 workspace のコールドビルドが加わる。TASK-38.8b・#998）・CDP から実ホストまでの通し `cdp_real_host`（`[cdp-real-host]`。cli のテスト。独自 `main` を明示実行し、終了コードで判定。`PROF-7`・#1811・`CDP-8`・#1874・TASK-139〔操作モードのログインの保存〕・#1892）・分離検証（`scripts/check-render-isolation.sh`。C〜E がホスト側）。main・`workflow_dispatch` のみ release ビルドとサイズ記録（`RUNNER_TEMP` に出力し cache しない。閾値ゲートは SSOT に無いため置かない）。release の前に cache 保存後の dev `servo-host/target` を削除し（小さい runner のディスク枯渇対策。#1525）、前後の `df -h /` を記録する。cache は ubuntu のみ・種別 `servohost` |
| `servo-host-macos` | macOS（PR は skipped） | servo（main・`workflow_dispatch` のみ） | Servo ホストの `cargo build --locked`（dev）・`--selftest`・`cargo test`。Xcode 同梱の objdump を `xcrun` で探して `LLVM_OBJDUMP` に設定。末尾に `[servo-host-release]`（release ビルドとサイズ記録。`RUNNER_TEMP` に出力・実行はしない・cache しない・閾値ゲートなし。#1279・親 #293・`XOS-4`）。cache なし。`timeout-minutes` は 75（オーナー承認 2026-11-04）。main push の実測は 26〜48 分（成功 8 件。最大 48 分 × 約 1.5 ≒ 72 → 75）で、run 41711653563 は 55 分で timeout（再実行は 36 分で成功。release ビルドの遅延）。当初は 55（release を含むジョブ全体の `workflow_dispatch` 実測 35.3 分〔release 23.9 分。run 40396545036〕× 約 1.5。#1279） |
| `servo-host-windows` | windows（PR は skipped） | servo（main・`workflow_dispatch` のみ） | 上と同じ検査に加え、前提検証（SDK・MSVC v143 の選択〔`vcvarsall -vcvars_ver`〕・ATL・libclang・Python・uv・MozTools 4.0〔zip を sha256 固定で取得し `MOZTOOLS_PATH` を設定〕）を内包。短い `--target-dir`・長パス有効化。ルート `.cargo/config.toml` の `+crt-static`（本体向け。#917）は動的 CRT 前提の mozjs_sys とリンクできないため、ジョブの `CARGO_ENCODED_RUSTFLAGS=-Ctarget-feature=-crt-static` で打ち消す（`--manifest-path` で呼ぶため `servo-host/.cargo/config.toml` は読まれない）。Windows は `no-wgl`（ANGLE）で動くため、ビルド後に mozangle の `OUT_DIR` から `libEGL.dll`・`libGLESv2.dll` を `debug`（exe の隣）へ置く（テストバイナリは `build\<pkg>\<hash>\out` にあり、`cargo test` が PATH に足す mozangle の `OUT_DIR`・`debug` から見つかる。`debug\deps` には置かない。#1566・#1780）（該当 `OUT_DIR` が 1 件でなければ fail。`--selftest`・テストの前）。末尾に macOS と同じ `[servo-host-release]`（出力先は `D:\sr`。C: の空きが約 33.5GB で dev〔`C:\st`〕と 2 本のフルビルドが収まらないおそれがあるため。`-crt-static` はジョブの env が release にも効く。ANGLE の DLL は実行しないため配置しない）。cache なし。`timeout-minutes` は 90（release を含むジョブ全体の `workflow_dispatch` 実測 57.6 分〔ANGLE のビルドを含む dev 21.1 分・release 27.9 分。run 40396545036〕× 約 1.5。#1279） |
| `cross-target-check` | ubuntu | rust（PR でも実行） | macOS・Windows 向けのクロス型検査（`aarch64-apple-darwin`・`x86_64-pc-windows-msvc`。後述の範囲に限る） |

- required checks は上表のジョブ名 21 件（`{...}` は展開して数える）に加え、`ai-review.yml` が呼ぶ `ai-review-multi.yml` の集約ジョブ `ai-review / ai-review-gate`（provider ごとの `ai-review / codex|antigravity|local-llm / *` は required にしない。autoMerge の G0 との関係と `coveredChecks` の宣言は [github-actions](./github-actions.md)「必須チェックとジョブ名」）の計 22 件。ジョブの追加・改名時は GitHub の ruleset の required checks を同時に更新する（更新はユーザー判断事項。`rust-features-ubuntu` の 3 分割で足した 2 件は、分割の PR〔#1764〕のマージ直後にエージェントが追加した。廃止した `windows-servo-prereqs`〔次項〕の 1 件は、ジョブを消す PR〔#1778〕のマージの直前にエージェントが外した。`rust-test-ubuntu` の 2 分割で足した `rust-test-ubuntu-engines` の 1 件は、分割の PR〔#1796〕のマージの後、main の CI で success を確かめてからエージェントが追加した。[github-actions](./github-actions.md)「必須チェックとジョブ名」の例外）
- `windows-servo-prereqs`（Servo の Windows ビルド前提〔SDK・MSVC v143・ATL・Python・uv〕の検証。#999）は廃止した（オーナー判断 2026-11-30。#1778 で `ci.yml` から消し、required からも外した）。同じ 5 つのステップ（Windows SDK の検証・VS と MSVC v143 ツールセットの検証・v143 向け C++ ATL の検証〔無ければ導入〕・Python の検証・uv の導入）は `servo-host-windows` が同じ内容で持つ。起動の判定は旧ジョブが `rust`、`servo-host-windows` が `servo` で違うが、どちらも `pull_request` では `if:` で skipped になり、main への push・`workflow_dispatch` では `changes` が `rust`・`servo` をともに `true` にするため両方走っていた。判定の違いで前提検証が走らなくなる組み合わせは無く、検査は減っていない
- macOS・Windows のジョブは `pull_request` では `if:` により skipped になる（skipped は required を満たす。`rust-test-macos`・`rust-test-windows` も例外なし。2026-12-08 の利用者の決定）。push（main）・`workflow_dispatch` では実行される
- 旧ジョブ名との対応: `rust-ci`（fmt・deny は `rust-lint`、clippy・test は `rust-test-*`）、`rust-ci-default-features`・`rust-ci-js-boa`・`rust-ci-js-v8` は `rust-features-*`（Windows は `rust-features-windows-*`）、`render-isolation`・`js-engine-isolation`・`compat-regression`・`puppeteer-connect-selftest`・`bench-record-selftest`・`mcp-envelope-smoke`・`binary-size` は `harness-*` のステップ（ステップ名の `[...]` 接頭辞が旧ジョブ名）、`deny-license-reject` は `rust-lint` のステップ。`servo-host-ubuntu` は新規ジョブ（#995）、`servo-host-macos`・`servo-host-windows` は新規ジョブ（#999）。いずれも ruleset への登録はオーナーが行い、登録されるまで自動マージが止まるのは想定内

### docs-only の判定（fail-closed）

- `changes` ジョブは、push（main）・`workflow_dispatch` では常に `rust=true`・`harness=true`・`servo=true` にする。`pull_request` では `git diff --name-only <base.sha>...<head.sha>` を `scripts/ci-changes.sh` に渡して判定する
- `rust=false` になるのは、変更ファイルがすべて docs 扱いの allowlist（`*.md`（任意階層）・`docs/**`（`docs/spec` submodule ポインタを含む）・`.claude/**`・`.agents/**`・`LICENSE-*`・`NOTICE`・`skills-lock.json`・`.markdownlint.jsonc`・`.yamllint`・`.editorconfig-checker.json`・`commitlint.config.mjs`・`lefthook.yml`）に一致するときだけ。allowlist 外のパスが 1 つでもあれば `rust=true`。ただし `docs/design/**` はテスト・ビルドが読む（`include_str!` の `host-api.schema.json`・`read_to_string` のレポート md 等）ため、`*.md` であっても `rust=true` 扱い。`docs/` 配下を読むコードを追加したら `scripts/ci-changes.sh` の判定と自己テストを見直す
- `.github/**`・`Cargo.*`・`crates/**`（配下の `*.md` を含む）・`scripts/**`・`Makefile`・`deny.toml`・`rust-toolchain.toml`・`benches/**`・`tests/**`・`Dockerfile`・`compose.yaml` は常に `rust=true`。`harness/**` の変更は `harness=true`。Rust のテスト・ビルドから読まれないと確認済みのディレクトリ（`binary-size`・`render-screenshot`・`cold-start`・`multi-instance-memory`・`container-memory`・`cli-conformance`・`endpoint-swap`・`egress-isolation`）だけを harness のみ扱いにし、それ以外（`compat_fixtures`・`playwright-trace` 等の `include_str!` 入力、workspace メンバーの `wpt_subset_runner`、未知の新規ディレクトリ）は `rust=true` も立てる（fail-closed）。harness ディレクトリを Rust から読むようにしたら、この allowlist から外す
- 以前は `native` 軸（OS 依存の変更を含む PR で `rust-test-macos`・`rust-test-windows` を走らせる判定。2026-10-17 のユーザー承認）があったが、PR では macOS・Windows を走らせない方針（2026-12-08 の利用者の決定）で消した
- `servo=true` は独立軸（TASK-38・`RENDER-1`・設計 `servo-host-design.md` §6.1）。`servo-host/**`・`crates/fandhe-browser-render/**`（契約 fixture を含む）・`docs/design/render-host-protocol*`・`scripts/**`・`.github/**`・`rust-toolchain.toml`・`.cargo/**`（`servo-host/` にも効くため）と、`cdp_real_host` にリンクされる crate（core・js・profile・ai・cdp）の `src/**`・`Cargo.toml`（core は `profiles/**` も）・cdp の `tests/script_harness/fixture.rs`・cli の `tests/cdp_real_host*`・`Cargo.toml` で立ち（#1889。cli の `src/` は bin だけでテストにリンクされず、各 crate のほかのテスト・benches・examples は通しの挙動に入らないため立てない）、入力が空のときも true。`servo-host/**` だけの変更は `rust=false`・`servo=true`（ただし `servo-host/deny.toml` は `make check-deny-license-reject`〔`rust-lint`〕が読むため `rust=true` にする。#991。別 workspace でルート `Cargo.toml` が `exclude` しており、本体のビルド・テストは読まない。契約 fixture は `crates/` 側に置く）
- `servo=true` のとき `servo-host-ubuntu` と `rust-lint` が走る（main・`workflow_dispatch` ではさらに `servo-host-macos`・`servo-host-windows`。PR では skipped）。docs-only（`rust=false`・`servo=false`）の PR は従来どおり `lint-docs` と `changes` だけが走る
- `git diff` の失敗・SHA の欠落・判定スクリプトの出力不正は `rust`・`harness`・`servo` のすべて `true`（全実行）に倒す。判定ロジックの変更後は `bash scripts/ci-changes.sh --self-test` を通す
- 下流ジョブが skipped になっても、`changes` 自身が required かつ失敗し得るため見逃さない。docs-only PR では `lint-docs` と `changes` だけが走る

## 3 OS CI（Linux・macOS・Windows 一級対応）

3 OS のネイティブ実行の時機（オーナー判断 2026-10-10。macOS ランナーの同時実行枠待ちで全 PR の CI が詰まるため。参考: Fandhe-AI/fandhe-container の CI）:

- **pull_request**: ubuntu のネイティブでビルド・テスト・分離検証を行う。macOS・Windows のネイティブジョブ（`*-macos`・`*-windows`）はすべて skipped にする（2026-12-08 の利用者の決定。macOS・Windows の枠待ちでマージできない PR が出ていたため。それまでは OS 依存の変更を含む PR で `rust-test-macos`・`rust-test-windows` だけ実行していた）。また、代わりに `cross-target-check` が Linux 上で macOS・Windows 向けの型検査を行う（範囲は下記）
- **main への push**: 3 OS すべてのネイティブランナーで全ジョブを実行する（OS 依存のファイルシステム挙動のテスト〔パス・大文字小文字・ロック〕を含む）
- **release 前**: 3 OS のネイティブで全部回す。`release.yml`（crates.io 公開。発火条件は `workflow_dispatch` 限定）は 3 OS の検査を持たない（検証ビルドは ubuntu と macOS）ため、公開前に `gh workflow run ci.yml --ref <ref>` で `ci.yml` を実行する（`workflow_dispatch` では 3 OS で回る）
- 見落とすのは macOS・Windows 固有の **実行時の誤り**（テストの失敗・BSD / Git Bash のツール差・パス・大文字小文字・改行）で、PR では検出できず main への push 後に判明する。これはマージ前の待ち時間と引き換えにオーナーが判断した残存リスク。main の push で macOS・Windows だけが失敗した場合は、修正 PR で直す
- concurrency: group は `pull_request` が `ci-CI-pr-<PR 番号>`、`push`（main）が `ci-CI-refs/heads/main`、`workflow_dispatch` が run ごとに一意の `ci-CI-run-<run_id>`。`cancel-in-progress` は `pull_request` だけ true。main への新しい push は実行中の main の CI（3 OS）を取り消さず、実行 1 本＋最新 1 本の待ちになる（待ちの run は、さらに新しい push の run に置き換わる。2026-12-08 の利用者の決定）。連続マージでも実行中の commit の 3 OS の結果が残り、最新の push の run が赤なら `main-red-notify.yml` が Issue で知らせる。`workflow_dispatch`（release 前の 3 OS 実行など）は push と別 group のため、main への push に取り消されず、main の push の run も取り消さない
- ruleset の required には PR で生成される check-run をすべて登録する。macOS・Windows のジョブは PR で skipped の check-run になるため required に含める（skipped は required を満たす。PR の全 check-run が required であることを autoMerge の G0 が求めるため、外さない）
- main・`workflow_dispatch` の macOS・Windows ジョブを、特定 OS のみの skip や `continue-on-error` で通さない。PR で省くのはイベント単位の方針であり、個別のテスト・ステップを特定 OS だけ飛ばしてよいという意味ではない
- クロス型検査（`cross-target-check`）は ubuntu 上で `aarch64-apple-darwin` と `x86_64-pc-windows-msvc` に対し `cargo check --workspace --all-targets --all-features --target <t>` と `cargo clippy ... -- -D warnings`（`--all-features` と既定 feature）を実行する。リンクもテスト実行もしない型検査で、ネイティブ実行の代わりにはならない。**範囲は限定される**（2026-10-10 にローカル実測）: 依存の `rustls` が使う `ring` は build.rs で C / アセンブラをクロスコンパイルし、macOS SDK / MSVC のヘッダ・`lib.exe` が要るため ubuntu 上では成立しない。そのため `ring` を引く `fandhe-browser-core` とそれに依存する `-ai`・`-cdp`・`-cli`・`-render`（HostRenderer が core に依存。TASK-38・#235）、および `wpt-subset-runner` は `--exclude` で外し、`fandhe-browser-js`（V8・boa）・`-profile`・`-mcp` だけを検査する（この 3 crate は `cargo tree` で `cc`・`ring`・`cmake` を持たないことを確認済み）。core・ai・cdp・cli・render の OS 固有分岐のコンパイル・lint の誤りは PR では検出されず、main の macOS・Windows ネイティブ実行で初めて判明する。`--exclude` 方式のため、新たに `ring` 等を引く crate が増えると失敗として表面化する。`cc` を使う依存を js・profile・mcp に追加する場合は、その crate もここで `--exclude` する。v8 の build.rs が prebuilt 静的ライブラリ（約 150MB / ターゲット）をダウンロードするため、target は cache しない。将来の拡張候補は Windows 向けの `x86_64-pc-windows-gnu` + mingw（macOS には効かない）で、導入にはユーザー判断が要る
- `cargo tree` による分離検証（`harness-*` の `[render-isolation]`・`[js-engine-isolation]`）は target 依存のため 3 OS で実行する。`cargo fmt`・`cargo deny` は OS 非依存のため ubuntu のみ（`rust-lint`）
- cache（`actions/cache/restore`・`actions/cache/save`。保存は main のみで、`scripts/ci-prune-target.sh` で workspace 成果物を除いてから保存。key 設計・上限・予算は [github-actions](./github-actions.md)「キャッシュ方針」）は ubuntu のジョブだけで使い、macOS・Windows のジョブは cache なし（2026-12-14。1 世代を 10GB に余裕をもって収め、PR が使う servohost を追い出さないため。#2031）。以下は Windows に cache があった頃の経緯: Windows は prune が「想定外の crate / target 名」で fail したため除外していたが、Windows の jq の CRLF 出力が原因と推定し、`scripts/ci-prune-target.sh` で CR を落とす形に直して cache を入れた（修正後に Windows で prune が通ることを `workflow_dispatch` で確認した。原因は jq の CRLF 出力と推定で、CRLF 出力自体は直接観測していない。Windows ジョブの timeout は cache 導入後も変えない）。`scripts/ci-prune-target.sh --self-test`（CRLF の jq と Windows の成果物名を Linux 上で模擬。`make check-ci-changes` に含む）で回帰を防ぐ（`--workspace-root` 指定で別 workspace の成果物だけを prune し、cwd 側の `target` が不変なことも検証する）。`servo-host-macos`・`servo-host-windows` は cache なし（設計 §6.3。1 世代を 10GB 以内に保つため）。Servo ホストの cache（`servo-host/target`・種別 `servohost`・key は `servo-host/Cargo.lock` を hash）は ubuntu のみで、保存前に `scripts/ci-prune-target.sh --workspace-root servo-host` を呼ぶ（設計 `servo-host-design.md` §6.3）

## 分離・構成の検証

この節は [ci-isolation](./ci-isolation.md) を読む。

## 手動計測 workflow（`xos-measure.yml`。required に含めない）

この節は [ci-aux-workflows](./ci-aux-workflows.md) を読む。

## main の CI の失敗通知（`main-red-notify.yml`。required に含めない）

この節は [ci-aux-workflows](./ci-aux-workflows.md) を読む。

## 公開（`release.yml`。crates.io。#1531）

- 次の `make check-publish-ready` 以外の項（`release.yml` の構成・公開の手順・安全策・初回公開・公開後スモーク等）は [ci-release](./ci-release.md) を読む
- `make check-publish-ready`（`make ci` に含む）: 全 member が「公開 allowlist の 8 crate」か「`publish = false`」のどちらかであること（新規 crate が黙って公開可能にならない。`all` は公開可能な member 全部を対象にするため、この検査が対象を 8 crate に限る）、公開 crate の description・repository・license・readme、path 依存の version、cli の `[profile.release]` がルートと一致すること、ホスト（別 workspace）が member でないこと・description・repository・license（ルートと同じ）・readme を持ち path 依存と publish 制限が無いこと・版が workspace と一致すること・`[profile.release]` がルートと一致すること、`release.yml` の crate 選択肢が公開対象 9 件と一致すること・共通ワークフローの呼び出しの形（`@latest`・`auth: oidc`・トップレベルは `permissions: {}`・全ジョブがブロック形式の permissions を持ち値は許可リスト〔`contents: read`、呼び出しでないジョブの `actions: read`、呼び出しジョブの `id-token: write`〕・呼び出しジョブの権限が `contents: read` と `id-token: write` だけ・書き込み権限と secret が無い・`environment: crates-io-release` は呼び出しの `with:` だけ）を行単位で検査する（YAML は解釈せず、ブロック形式以外の書き方は違反に倒す）。`release.sh` の自己テスト（`guard`・`is-published`・`check-environment`）も含む

## ワークフロー変更時の注意

- ジョブ追加・変更時は [github-actions](./github-actions.md)（runner 方針・発火条件・追加チェックリスト・計測方法）に従う

- GitHub Actions のサードパーティ action はコミット SHA で固定し、新しい action を安易に追加しない（cache は `actions/cache`〔`/restore`・`/save` を含む〕、toolchain は `dtolnay/rust-toolchain` のみ）
- `permissions` は最小権限で明示する
- 出る check-run の名前を変える変更（ジョブ・`name:` の追加 / 改名）は ruleset の required checks との同時更新が必要（`rust-features-ubuntu` の 3 分割〔#1764〕では、足した 2 件をマージ直後に追加した。`windows-servo-prereqs` の削除〔#1778〕では、その 1 件をマージの直前に外した。`rust-test-ubuntu` の 2 分割〔#1796〕では、足した `rust-test-ubuntu-engines` をマージの後に追加した。[github-actions](./github-actions.md)「必須チェックとジョブ名」の例外）。reusable workflow 呼び出し（`caller / callee` 形式の名前）や matrix は required にするジョブでは使わない（例外は ai-review の集約ジョブ `ai-review / ai-review-gate` の 1 本だけ。[github-actions](./github-actions.md)「必須チェックとジョブ名」）
- secrets を `pull_request` イベントのログへ出力しない
- CI 設定の変更は infra-builder が担当し、reviewer / security-auditor のレビューを経る
