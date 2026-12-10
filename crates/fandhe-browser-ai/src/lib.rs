//! fandhe-browser の AI 最適化 API・プラグイン API を担う crate。
//!
//! `fandhe-browser-core` が保持する DOM を、AI エージェントが効率よく読める形（アクセシビリティツリー・役割ベースの簡約表現）へ
//! 変換して提供する層。依存方向（spec `04-behavior/self-repair-design.md`「crate 間の依存方向と `AppState` の配置」・`AGENTS.md`「crate 間の
//! 許可依存」）により、`fandhe-browser-core`・`fandhe-browser-profile`（dev-dependency のみ）にだけ依存してよく、cdp・render・cli・mcp・js には依存しない
//! （一方向依存。coding-rust.md）。同じ層の cdp との相互依存も禁止で、`Arc<AppState>` だけを共有する。`/ai/*` の `Router` は [`api::router`] として公開し、
//! cdp のルータとの合成は両者に依存できる cli が担う（mcp などの外部プラグインからの利用も cli 層の配線を経由する）。
//!
//! 機能と対応する spec・タスク（各モジュールの暫定仕様は冒頭に書く）:
//! - [`snapshot`]（`AISNAP-1`・TASK-11・`MS-2`）: 役割ベース DOM 簡約表現。TASK-1（旧 TASK-1.5）の骨格から、TASK-11.1 core 依存・TASK-11.2 公開型・TASK-11.5 状態・
//!   TASK-11.3.1〜TASK-11.3.3 role・TASK-11.4.1〜TASK-11.4.3 accessible name・TASK-11.6 ref・TASK-11.7 ツリー構築・TASK-11.8 結合テスト（`tests/snapshot.rs`）
//! - [`compress_table`]（`AISNAP-2`・TASK-12・`MS-2`）: 表・一覧の圧縮。TASK-12.1 検出・TASK-12.2 ヘッダ ref（`assign_header_refs`）・TASK-12.3 1 行表現（`compress_rows`）・
//!   TASK-12.4 超過行数（`CompressedRows`）・TASK-12.5 ツリー統合（`Node::table`）・TASK-12.6 回帰テスト（圧縮されない忠実な HN 形状の既知ギャップの固定を含む）
//! - [`data_leaf`]（`AISNAP-3`・TASK-13・`MS-2`）: TASK-13.1 `td`/`th`・TASK-13.2 価格クラス名・TASK-15.1 引用・TASK-15.2 地の文。TASK-13.3・TASK-15.3 で構築へ統合
//! - [`retention`]（`AISNAP-12`・TASK-16・`MS-2`）: 重要要素の優先保持。TASK-16.1 予算モデル・TASK-16.2 `pagination`・TASK-16.3 `submit_button`・TASK-16.4 固定キャップの置換・TASK-16.5 境界耐性テスト
//! - `/ai/*` ルータ（`AISNAP-6`・`AISNAP-14`・`CDP-1`〔API 単体動作は `AISNAP-7`〕・TASK-19〔単体動作確認は TASK-20〕・`MS-4`）: TASK-19.1 `GET /ai/snapshot`・TASK-19.2 未ナビゲート時 409 `no_navigation`・TASK-19.3 cli への合成・TASK-19.4 cli の結合テスト
//! - 操作モードの `/ai/snapshot` の同期と最小間隔、応答の `generation`・`mode`、ref・セレクタの解決（`AISNAP-20`・`AISNAP-17`・TASK-125。[`interactive`]）。伏せる値の第 2 層は core が保存の前に行う
//! - プラグインレジストリ（`PLUG-2`・TASK-92・`MS-9`。プロセス分離・stdio 経由の呼び出しで、動的ライブラリの実行時ロードは行わない。security.md 参照）: TASK-92.1 マニフェスト型・
//!   TASK-92.2 レジストリと [`plugin_api::AiState`]・TASK-92.3 `POST /ai/plugins/register`・TASK-92.4 `GET /ai/plugins`・TASK-98.2 `PLUG-3` 目標の適用判定（`PLUG-6`・[`plugin_api::SupportTier`]）。
//!   2 ルートとレジストリ保持は `plugin-registry` feature（既定 on）で切り替わり、off では 404（`PERF-7`・TASK-104）

pub mod act;
pub mod api;
pub mod compress_table;
pub mod data_leaf;
pub mod interactive;
mod login;
pub mod navigate;
pub mod plugin_api;
pub mod retention;
mod screenshot;
pub mod snapshot;
pub mod wait;

#[cfg(test)]
mod reference_stability;
