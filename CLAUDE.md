# CLAUDE.md

## Overview

Rust 製の軽量・ミニマムなブラウザの実装リポジトリ。AI エージェントによるブラウザ操作・クラウド上のスクレイピングを、Chromium のサイズ・バージョン組み合わせ問題・トークン過剰消費なしに実現することを目指す。

- **本リポは public**。仕様・ビヘイビア定義の SSOT は private リポ [fandhe-browser-spec](https://github.com/Fandhe-AI/fandhe-browser-spec)（`docs/spec` submodule の `04-behavior/`）。spec の内容は本リポに載せてよい（機密なし）が、ビヘイビア ID を併記して SSOT へ辿れるようにする（[spec-reference](.claude/rules/spec-reference.md)）。spec 本文に残る旧称 `rust-browser` は `fandhe-browser` に読み替える
- 実装方針の要点は README「実装方針（要点）」を参照（二層アーキテクチャ・V8 既定 / boa 切替・AI 最適化 API・CDP 互換・プラグイン境界・プロファイル分離・3 OS 一級対応・AI 自己補修）
- 依存は最小・`=x.y.z` 完全固定・ユーザー承認制（[dependency-policy](.claude/rules/dependency-policy.md)）。ライセンスは MIT OR Apache-2.0、Servo（MPL-2.0）は本体の workspace に入れず、別 workspace・別プロセスの Servo ホストに隔離する（[licensing](.claude/rules/licensing.md)）
- **実装の着手はユーザーの明示指示を経てから**行う。タスク定義は spec の `05-tasks.md`（TASK-n）、マイルストーンは `06-roadmap.md`（MS-n）
- 進捗・ステータスは本ファイルに逐次記録しない（Issue で管理する）

## Repository Structure

ディレクトリの木と各所の役割は [repo-structure](.claude/rules/repo-structure.md)（paths 付き。リポ内のファイルを読むと読み込まれる）。

## 委譲方針（必読）

main セッションはオーケストレーションに徹し、調査・実装・レビューは subagent へ委譲してコンテキスト消費を抑える。詳細は [delegation](.claude/rules/delegation.md)（調査）・[delegation-impl](.claude/rules/delegation-impl.md)（実装）を参照。

## Sub-agents

| カテゴリ | subagent_type | model | 役割 |
| -------- | ------------- | ----- | ---- |
| research | explorer | sonnet | コードベース・spec 横断調査 |
| research | reference-researcher | sonnet | 外部仕様・依存候補クレートの調査 |
| implement | core-builder | sonnet | core crate（fetch・パース・DOM・CSSOM・config・可観測性） |
| implement | js-engine-builder | sonnet | js crate（エンジン抽象・V8 FFI・boa） |
| implement | ai-api-builder | sonnet | ai crate（AI 最適化 API・プラグイン API）・mcp crate |
| implement | cdp-builder | sonnet | cdp crate（CDP 互換サーバー・Playwright/Puppeteer 互換） |
| implement | render-builder | sonnet | render crate（Servo ホストへの IPC クライアント）・`servo-host/`（Servo 組込・MPL 隔離） |
| implement | profile-platform-builder | sonnet | profile crate・OS 差異吸収 |
| implement | infra-builder | sonnet | cli crate・workspace・3 OS CI・deny/NOTICE・Dockerfile・benches・harness |
| testing | test-runner | sonnet | cargo test / clippy 実行と失敗解析 |
| quality | reviewer | sonnet | 設計原則・AI 自己補修性・規約準拠のレビュー |
| quality | security-auditor | sonnet | 偽装機能・プロファイル境界・外部入力・unsafe・OWASP 監査 |
| quality | linter | haiku | rustfmt / clippy / cargo deny 等の機械的確認 |
| docs | docs-writer | haiku | README・CLAUDE.md・AGENTS.md・docs/design・.claude/ 更新 |

## Rules

「（paths 付き）」の rules は frontmatter の `paths:` に当たるファイルを読んだときだけ読み込まれる。それ以外は常時読み込まれる。

| ファイル | 内容 |
| -------- | ---- |
| [delegation.md](.claude/rules/delegation.md) | 調査フェーズの委譲原則・パスベース切り替え |
| [delegation-impl.md](.claude/rules/delegation-impl.md) | 実装フェーズの委譲マッピング・標準フロー・着手条件（明示指示・人間担当タスク） |
| [coding-rust.md](.claude/rules/coding-rust.md) | （paths 付き）Rust 規約（crate 境界・外部入力・unsafe/FFI・クロスプラットフォーム・テスト） |
| [security.md](.claude/rules/security.md) | 秘密情報・偽装機能禁止・プロファイル / プラグイン境界・OWASP Top 10 |
| [japanese-style.md](.claude/rules/japanese-style.md) | 日本語出力スタイル |
| [conventional-commits.md](.claude/rules/conventional-commits.md) | Conventional Commits 詳細規約（type/scope 一覧） |
| [code-comment-style.md](.claude/rules/code-comment-style.md) | （paths 付き）コメント規約（役割・契約・理由を短く。経緯は書かない） |
| [out-of-scope-tracking.md](.claude/rules/out-of-scope-tracking.md) | スコープ外事項の Issue 追跡フロー |
| [pr-scope.md](.claude/rules/pr-scope.md) | PR の大きさのやんわりした指針（目安 +300 行・1 時間。使える経路に欠かせない守りは同じ PR に入れる） |
| [spec-reference.md](.claude/rules/spec-reference.md) | **リポ固有**: spec（SSOT）の参照・ID 併記・編集禁止 |
| [dependency-policy.md](.claude/rules/dependency-policy.md) | （paths 付き）**リポ固有**: 依存最小・`=x.y.z` 固定・ユーザー承認制 |
| [licensing.md](.claude/rules/licensing.md) | （paths 付き）**リポ固有**: デュアルライセンス・Servo MPL 隔離・GPL 系禁止・NOTICE |
| [ci.md](.claude/rules/ci.md) | （paths 付き）**リポ固有**: ローカルゲート・3 OS CI・feature 分離検証 |
| [makefile.md](.claude/rules/makefile.md) | （paths 付き）**リポ固有**: Makefile は薄い入口・処理は scripts/ に置く・ターゲット追加手順・スクリプト規約 |
| [github-actions.md](.claude/rules/github-actions.md) | （paths 付き）**リポ固有**: runner 方針（public → GitHub-hosted。ai-review の review ジョブの専用 runner の例外と、gate / preflight / post_feedback の light-public〔`gha-light-public`〕の別枠の許可と、軽量 job の `runs-on: gha-light-public` の別枠の許可を含む）・必須チェック・発火条件・ジョブ追加チェックリスト・キャッシュ方針（上限 10GB・key 設計・保存条件）・所要時間 |
| [repo-structure.md](.claude/rules/repo-structure.md) | （paths 付き）ディレクトリの木と各所の役割 |
| [git-hooks.md](.claude/rules/git-hooks.md) | （paths 付き）**リポ固有**: lefthook のフック編集方針（時間予算・CI と重複する検査を置かない・明示的な例外） |

## Current Skills

`npx skills add`（Fandhe-AI/agent-cli-skills・Fandhe-AI/agent-reference-skills）で導入済み。ロックは `skills-lock.json`。

- **ワークフロー系**: create-commit / create-pr / create-issue / create-issue-tree / create-plan / implement-issue / implement-issue-tree / implement-review / implement-review-pr / update-issue-tree / update-docs / comment-code
- **メンテ系**: init-claude / update-claude / contribute-skill / setup-repo-guards
- **リファレンス系**: make / rust / github-docs / commitlint / lefthook / editorconfig / anthropic-claude-code / anthropic-claude-code-extend / anthropic-api-tools-mcp / anthropic-agent-sdk / openai-agents / playwright / fandhe-backend / windows-interop-modernize

## Conventions

- **ローカル検証**: `cargo fmt --all --check`・`cargo clippy --workspace --all-targets -- -D warnings`・`cargo test --workspace` を通してからコミットする（[ci](.claude/rules/ci.md)）。ビルド・テストは `docs/spec` 抜きで成立させる。失敗・警告を 1 件でも残したまま進めない。feature gate を触ったら該当 feature の有無の両方で検証する
- **CI の要点**（詳細は [ci](.claude/rules/ci.md)・[github-actions](.claude/rules/github-actions.md)）: PR は ubuntu のネイティブと `cross-target-check` だけが走り、macOS・Windows のジョブは skipped（main への push・`workflow_dispatch` で 3 OS）。docs-only の PR は `lint-docs` と `changes` だけ。テストの skip・ignore・`continue-on-error`・アサーション弱体化で CI を通さない。check-run 名を変える変更（ジョブの追加・改名）は ruleset の required checks の更新を伴い、更新はユーザー判断
- **日本語**: やりとり・報告・コミット説明文・コード内コメントは日本語（プログラム出力文字列は英語）
- **Conventional Commits**: `--no-verify` 禁止
- **セキュリティレビュー**: PR 作成前に OWASP Top 10＋偽装機能・プロファイル境界を確認
- **ユーザー承認フロー**: 実装の着手 / 依存の追加・更新 / `unsafe` の新規追加 / ライセンス判断 / Issue 起票 / 既存ファイル上書き / implement-issue の実装開始（計画承認後）は必ずユーザー承認を経る
- **非 Cargo 資産**: ビルド時に埋め込むデータ（`include_str!` 等の事前生成 JSON）・外部テストスイート・ベンダーした資産は `cargo deny` の対象外。導入時にライセンスを手動確認し、`NOTICE` に帰属表示を記載する（ライセンス判断はユーザーへ報告。[licensing](.claude/rules/licensing.md)「非 Cargo 資産」）
- **spec 参照**: `docs/spec` の内容を引用・要約する際は TASK-n・ビヘイビア ID（`<PREFIX>-<N>`）・MS-n を併記する。`docs/spec` は本リポから編集しない
- **implement-issue-tree**: `.claude/workflows/implement-issue-tree.js`（相対 symlink）を named workflow として利用できる

## hooks（settings.json）

- **SessionStart**: 日本語・委譲・Conventional Commits・`--no-verify` 禁止・spec 参照（ID 併記）・依存承認制・実装着手条件のリマインダーを表示
- **PostToolUse**（Edit|Write）: `*.rs` 編集後に rustfmt で自動整形。edition はルート `Cargo.toml` から取得し（未作成時は 2024）、jq / rustfmt 未導入時は何もしない。整形失敗で作業を止めない
