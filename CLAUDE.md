# CLAUDE.md

## Overview

Rust 製の軽量・ミニマムなブラウザの実装リポジトリ。AI エージェントによるブラウザ操作・クラウド上のスクレイピングを、Chromium のサイズ・バージョン組み合わせ問題・トークン過剰消費なしに実現することを目指す。

- **本リポは public**。仕様・ビヘイビア定義の SSOT は private リポ [fandhe-browser-spec](https://github.com/Fandhe-AI/fandhe-browser-spec)（`docs/spec` submodule の `04-behavior/`）。spec の内容は本リポに載せてよい（機密なし）が、ビヘイビア ID を併記して SSOT へ辿れるようにする（[spec-reference](.claude/rules/spec-reference.md)）。spec 本文に残る旧称 `rust-browser` は `fandhe-browser` に読み替える
- 実装方針の要点: `docs/claude-md-details.md`
- 依存は最小・`=x.y.z` 完全固定・ユーザー承認制（[dependency-policy](.claude/rules/dependency-policy.md)）。ライセンスは MIT OR Apache-2.0、Servo（MPL-2.0）は本体の workspace に入れず、別 workspace・別プロセスの Servo ホストに隔離する（[licensing](.claude/rules/licensing.md)）
- **実装の着手はユーザーの明示指示を経てから**行う。タスク定義は spec の `05-tasks.md`（TASK-n）、マイルストーンは `06-roadmap.md`（MS-n）
- 進捗・ステータスは本ファイルに逐次記録しない（Issue で管理する）

## Repository Structure

<!-- update-docs:tree-details .claude/rules/repo-structure.md .agents .cargo .claude .github benches crates docker docs harness scripts servo-host tests -->
ディレクトリの木と各所の役割は [repo-structure](.claude/rules/repo-structure.md)。

## 委譲方針（必読）

main セッションはオーケストレーションに徹し、調査・実装・レビューは subagent へ委譲してコンテキスト消費を抑える。詳細は [delegation](.claude/rules/delegation.md)（調査）・[delegation-impl](.claude/rules/delegation-impl.md)（実装）を参照。

## Sub-agents / Rules

subagent の一覧・model・役割は `.claude/agents/<category>/<name>.md` の frontmatter、運用ルールの一覧は `.claude/rules/` を参照。ルール入口: `docs/claude-md-details.md`。常時ロード（CLAUDE.md・`paths:` の無い rules）の予算と書き足すときの原則は [context-budget](.claude/rules/context-budget.md)。

## Current Skills

`npx skills add`（Fandhe-AI/agent-cli-skills・Fandhe-AI/agent-reference-skills）で導入済み。ロックは `skills-lock.json`。

- **ワークフロー系**: create-commit / create-pr / create-issue / create-issue-tree / create-plan / implement-issue / implement-issue-tree / implement-review / implement-review-pr / update-issue-tree / update-docs / comment-code
- **メンテ系**: init-claude / update-claude / contribute-skill / setup-repo-guards
- **リファレンス系**: make / rust / github-docs / commitlint / lefthook / editorconfig / anthropic-claude-code / anthropic-claude-code-extend / anthropic-api-tools-mcp / anthropic-agent-sdk / openai-agents / playwright / fandhe-backend / windows-interop-modernize
- **運用・原則系**: manage-worktrees / dev-principles / decide-before-ask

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
- `.claude/rules/worktree.md`: worktree を作成・削除・棚卸しする前に必ず読む（`paths:` 付き。置き場は `_/worktrees/`、操作は `manage-worktrees`）
- 開発原則: 設計・実装・レビュー・デバッグで判断に迷ったら、`dev-principles` の索引から場面に合う原則を選び、`references/<群>.md` の該当節だけを読む（本書と rules の規約が優先）
- 確認の前: ユーザーに質問・確認する前に `decide-before-ask` の手順で判定し、判断記録と判断軸で決まるものは決めて報告する（計画承認・安全上の確認・手順や規約が定める確認は省かない）

## hooks

SessionStart のリマインダーと PostToolUse の rustfmt 整形は `.claude/settings.json` を参照。
