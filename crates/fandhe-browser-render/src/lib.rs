//! レンダリング層（Servo 組込）を隔離する専用 crate。
//!
//! MPL-2.0 である Servo を本 crate 内に閉じ込め、既定ビルドの依存グラフへ混入させないためのライセンス境界を crate 分割として先に確保する
//! （[licensing](../../../.claude/rules/licensing.md)・RENDER-1）。対応: TASK-1（1.4）・REPAIR-1・MS-1。
//!
//! 本 crate は Servo に依存しない IPC クライアント（設計 §3.1）で、公開 API はプロトコル型・コーデック・ホスト子プロセス管理。
//! 「実装済みを装う」スタブ関数は置かない（REPAIR-3）。本体とレンダリングホストの stdio プロトコル契約の正本は
//! `docs/design/render-host-protocol.schema.json` と `tests/fixtures/protocol/`（契約テスト `tests/protocol_fixtures.rs`。
//! PLUG-1・SEC-2・REPAIR-4・TASK-38）。
//!
//! - クライアント側のプロトコル型は [`protocol`]、フレームコーデックは [`codec`]（RENDER-3・TASK-38）。
//! - 子プロセス管理は [`host_process`]（起動・タイムアウト・kill・再起動・サーキットブレーカー・RSS 監視。Windows の RSS 監視は未実装。
//!   RENDER-3・RENDER-4・PLUG-1・TASK-38）。起動を bwrap・sandbox-exec で包んで egress をプロキシに限る組み込みは済み
//!   （RENDER-3・TASK-38。[`host_process`] の「egress 隔離」節）。
//! - core の `Renderer` の実装は [`host_renderer`]（`HostProcessError` の `RenderError` への写像、`data_base64` のデコード、
//!   プライベート IP / loopback ポリシーとの統合。RENDER-3・TASK-38）。cli がホストパス解決時のみ `AppState` へ注入する（RENDER-1・TASK-38・MS-4）。
//! - Servo ホストの egress 用 CONNECT プロキシ単体は [`egress_proxy`]（RENDER-3・TASK-38）。
//! - 操作モード（`dom_snapshot`・`act`・`wait`）のクライアント側は [`protocol`] の型と [`host_process`] の `call_interactive`（RENDER-10・RENDER-11・TASK-123）。
//! - 未実装: Servo の組込・スクリーンショット取得等の本実装（RENDER-1・TASK-38・MS-4）。feature `rendering` の Cargo 定義は廃止済みで、
//!   cli の無条件依存になった（RENDER-1・MS-1）。

pub mod codec;
pub mod egress_proxy;
pub mod host_process;
pub mod host_renderer;
pub mod protocol;
