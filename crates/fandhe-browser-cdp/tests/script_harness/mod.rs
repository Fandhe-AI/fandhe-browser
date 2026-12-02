//! 外部スクリプト（Node 製クライアント等）を実サーバーへ接続させて結果を構造化回収する共有基盤（TASK-45.1、`CDP-2`・`CDP-3`・MS-4）。
//!
//! `puppeteer_connect.rs`・`puppeteer_contract.rs`・`playwright_flow.rs`・`playwright_contract.rs` が
//! `mod script_harness;` で取り込む。クライアント固有の事柄は呼び出し側へ寄せ、ここは「サーバー起動・子プロセス実行・
//! 結果行の解析」だけを担う。
//!
//! # スクリプトとの契約
//! - WS エンドポイントは環境変数 [`ENDPOINT_ENV`] で渡す（シェル文字列は経由しない）。Playwright の
//!   `connectOverCDP` は HTTP エンドポイント（[`http_endpoint`]。`http://127.0.0.1:<port>`）を受け取る。
//! - スクリプトは stdout に [`RESULT_PREFIX`] で始まる 1 行の JSON
//!   `{"ok": bool, "step": string, "error": {"name": string, "message": string} | null}` を出す。
//! - 任意フィールド `stages`（TASK-45.2）: 段階ごとの到達結果の配列
//!   `[{"name": string, "status": "ok" | "failed" | "not_reached", "error": {...} | null}]`。無ければ空。件数は [`MAX_STAGES`]、名前長は [`MAX_STAGE_NAME_BYTES`] が上限で、整合性（`failed` は error 必須・`ok` 後続の
//!   矛盾・トップレベル `ok` との不一致・`step` が最初の失敗段階名と異なる矛盾）を検証し、違反は `Malformed`。
//! - Playwright（TASK-44.1）: fixture ページの URL は [`FIXTURE_URL_ENV`]（[`start_fixture_server`]）、playwright-core の導入先は
//!   [`PLAYWRIGHT_MODULE_DIR_ENV`]（[`preflight_playwright`] が検査）。
//!
//! # 安全性
//! 子プロセスは締め切りで kill し、stderr は末尾のみ・stdout は結果行のみを上限付きで保持し、kill 後のリーダー
//! 待機にも上限を設ける（無制限確保による DoS の防止）。サーバーは `127.0.0.1:0` にのみ bind する。
mod fixture;
mod preflight;
mod runner;
mod server;

#[allow(unused_imports)] // fixture を使わないテストバイナリでは未使用
pub use fixture::*;
pub use preflight::*;
pub use runner::*;
pub use server::*;
