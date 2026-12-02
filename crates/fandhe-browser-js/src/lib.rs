//! JS エンジン抽象を担う crate（REPAIR-1・TASK-1（1.3）・MS-1）。
//!
//! `fandhe-browser-core` の DOM 実装から呼ばれ、JS 実行系（既定 V8 / `rusty_v8`、切替先 boa / `boa_engine`）をトレイト越しに
//! 抽象化する。上位 crate（core・cdp・ai 等）へ具象型を漏らさない（coding-rust.md「JS エンジンはトレイト抽象越しに使い、…」）。
//! [`engine_trait`] が種別の列挙（[`EngineKind`]。TASK-28.2）・同梱一覧（[`bundled_engines`]）・抽象トレイト（[`JsEngine`]。
//! TASK-28.3）・生成関数（[`create_engine`]）を持つ。共通のコンフォーマンステスト（TASK-28.4）は `tests/conformance.rs`。
//! # スタブについて
//! [`create_engine`] は V8・boa とも子プロセス版を返し（`TASK-29.6.2`・`TASK-32.2`。遅延起動で、ホストは `main` の先頭で
//! [`run_js_worker_if_requested`] を呼ぶ義務がある。詳細は [`engine_trait`]・`boa_worker`）、macOS の boa は確保時に効く
//! メモリ上限を強制できないため無効で `NotYetImplemented`（`JS-1`・`REPAIR-3`）、未同梱の種別は `NotBundled` を返す。
//! 以下は未実装（実装済みを装わない。REPAIR-3）。V8・boa の実装切替（JS-3）は依存追加（TASK-29・TASK-32）を経て別途行う。
//! - V8 の具象実装（`JS-1`、`TASK-29`、`MS-3`）は配線まで完了。`NativeFn` は `Send` 境界付きの専用スレッド経路で期限を強制できるが、
//!   `NativeCallContext` は渡らず協調的な中断はできない（`process_engine` の「既知の制限」）
//! - core への統合（`js_stub` の置換。`JS-2`、`TASK-30`、`MS-3`）
//!
//! # 公開境界（`JS-1`・TASK-29.6.1）
//! `v8` crate の型は公開 API に現れない。検査は 3 層: (1) `tests/public_api_boundary.rs` が公開シグネチャを `fandhe_browser_js` と
//! `std` の型だけの関数ポインタ型注釈へ固定する、(2) 下記の `compile_fail` doctest、(3) `#![deny(private_interfaces, private_bounds)]`。
//! 限界: 外部型が新規の `pub` 項目へ混入することを網羅検出する手段は stable に無い。新しい `pub` 項目は (1) にも追加する。
//! 下記は参照先の存在確認と、`v8` の再エクスポート・非公開モジュール（`v8_engine`・`worker`・`resource_limits`・`boa_engine`）への非到達:
//! ```
//! use fandhe_browser_js::{JsEngine, JsEngineError, create_engine};
//! ```
//! ```compile_fail
//! use fandhe_browser_js::v8::V8;
//! ```
//! ```compile_fail
//! use fandhe_browser_js::v8_engine::V8Engine;
//! ```
//! ```compile_fail
//! use fandhe_browser_js::worker;
//! ```
//! ```compile_fail
//! use fandhe_browser_js::resource_limits;
//! ```
//! ```compile_fail
//! use fandhe_browser_js::boa_engine::BoaEngine;
//! ```
//! ```compile_fail
//! use fandhe_browser_js::boa_engine::Context;
//! ```

#![deny(private_interfaces, private_bounds)]

pub mod engine_trait;
// V8（`rusty_v8`）の Platform/Isolate 初期化（TASK-29.2）と、
// [`worker`] が子プロセスの中で使うスクリプト評価本体（TASK-29.3）を
// 担う非公開モジュール。具象型を上位 crate へ漏らさないため `pub` を
// 付けず、`pub use` もしない（AC-2・coding-rust.md「JS エンジンはトレイト
// 抽象越しに使い、V8 / boa の具象型を上位 crate へ漏らさない」）。
#[cfg(feature = "js-v8")]
mod v8_engine;
// boa（`boa_engine`）による [`JsEngine`] 実装（TASK-32.2）。
// V8 と同じく具象型を上位 crate へ漏らさないため `pub` を付けず、`pub use`
// もしない（coding-rust.md「V8 / boa の具象型を上位 crate へ漏らさない」）。
// macOS では boa を無効にしている（`engine_trait::create_boa_engine`）ため
// 呼び出し元が無くなり dead_code になる。呼び出し元と同じ条件で閉じる。
#[cfg(all(feature = "js-boa", not(target_os = "macos")))]
mod boa_engine;
// boa を子プロセス（`worker`）の評価エンジンとして使うためのアダプタ
// （TASK-32.2）。boa の具象型は本 crate 内に閉じる。
#[cfg(all(feature = "js-boa", not(target_os = "macos")))]
mod boa_worker;
// V8 子プロセス・boa 子プロセスが共有する定数と逆方向 RPC の窓口。
#[cfg(any(feature = "js-v8", feature = "js-boa"))]
mod shared;
// 子プロセスのヒープ外メモリに OS 側の上限を掛ける（TASK-29。設計書 §5）。
// [`worker`]（子側の起動時強制）と [`process_engine`]（親側の RSS 監視）の
// 両方から使う非公開モジュール。
#[cfg(any(feature = "js-v8", feature = "js-boa"))]
mod resource_limits;
// JS 評価用の子プロセスと stdio でやり取りするバイナリプロトコルの
// フレーミング・コーデック（TASK-29「JS プロセス分離」
// 設計書 §3.5・§7 W2）。`v8` crate に依存しない（`js-v8` feature の
// 有無に関わらずコンパイル・テストできる）。[`MARKER_ENV_VAR`] 相当の
// 定数は [`run_js_worker_if_requested`] から feature の有無に関わらず
// 参照するが、フレームのエンコード・デコード関数群は [`worker`]
// （`js-v8` feature 有効時のみ）からしか使われないため、`js-v8` 無効かつ
// 非テストビルドでは引き続き `dead_code` の期待を宣言する（REPAIR-3）。
// `js-v8` feature 無効時は本モジュールの大半（フレームのエンコード・
// デコード関数群）が非テストビルドで未使用になる。項目ごとの
// `dead_code` 抑制は `worker_protocol.rs` 側で個別に宣言する
// （モジュール直下へまとめて属性を付けると、`decode_js_value` 等の
// 個別 `expect(dead_code)` が外側の属性に握りつぶされて
// `unfulfilled_lint_expectations` になるため。REPAIR-3）。
mod worker_protocol;
// JS 評価を行う子プロセスの入口（TASK-29 設計書 §3.1・
// §7 W3）。`js-v8` feature 有効時のみ、実際に V8 を組み込んだ子プロセス
// として動作できる。
#[cfg(any(feature = "js-v8", feature = "js-boa"))]
mod worker;
// 子プロセスへの親側プロキシ（TASK-29 設計書 §3.2〜§3.4・
// §7 W4）。`create_engine` へは TASK-29.6.2 で配線済み。
//
// `pub` にする理由: `tests/v8_worker.rs`（`harness = false`。W6）は結合
// テストであり、別クレートとしてコンパイルされるため `pub(crate)` の
// 項目を参照できない。`V8ProcessEngine`・`new`・`evaluate_script` は
// 本番ビルド（`test-support` feature 無効）でも `#[doc(hidden)] pub` の
// まま残す（`create_engine` から配線した（`TASK-29.6.2`）本番 API の
// 一部であり、テスト専用ではない）。一方、テスト専用の入口
// （`new_for_test`・`send_raw_frame_for_test`・`worker_pid_for_test`・
// `max_script_source_bytes_for_test`・`max_raw_frame_bytes_for_test`・
// `WorkerSpawnConfigForTest`）は feature `test-support` が有効なときだけ
// `pub` になり、無効時（本番ビルドを含む既定の `js-v8` ビルド）は crate
// 外から名前を一切付けられない（TASK-29・`JS-1`。詳細は
// `process_engine.rs` の各項目のドキュメントコメント参照）。
// `V8ProcessEngine` は `Child`・パイプ・チャネルしか保持せず `v8` crate の
// 型を一切参照しないため、coding-rust.md「V8 / boa の具象型を上位 crate
// へ漏らさない」には抵触しない。
#[cfg(any(feature = "js-v8", feature = "js-boa"))]
#[doc(hidden)]
pub mod process_engine;

pub use engine_trait::{
    CreateEngineError, DynamicImportId, DynamicImportRequest, EngineKind, EvaluateOptions,
    JsEngine, JsEngineError, JsValue, ModuleEvaluation, ModuleId, ModuleRecord, ModuleRequest,
    ModuleResolution, NativeCallContext, NativeFn, ObjectHandle, bundled_engines, create_engine,
};

/// この呼び出しが JS 評価用の子プロセスとして起動されたものかどうかを判定する（`JS-1`・`TASK-29`「JS プロセス分離」
/// 設計書 §3.1・§7 W3）。
///
/// - 呼び出し元: `fandhe-browser-core` が `pub use` で再エクスポート済み（`TASK-30`）。`fandhe-browser-cli` の `main` が
///   tokio ランタイム・ロギング・設定読み込みより**前**に呼ぶ契約（`TASK-41` で配線）
/// - 戻り値: 環境変数 `worker_protocol::MARKER_ENV_VAR`（`FANDHE_BROWSER_JS_WORKER`）が未設定なら `None`（呼び出し元は
///   通常どおり続ける。設計書 §3.1「フックを呼ばないホストへの対策」）。設定されていれば子プロセスとして動作し、
///   終了コードを返す（呼び出し元は `main` からそのまま `return` する想定）
/// - エラー: `js-v8`・`js-boa` とも無効なビルドでこの環境変数が設定されていたら `ExitCode::FAILURE`（成功を一律に返す
///   フォールバックはしない。security.md「偽装・回避機能の禁止」）
///
/// # スレッドに関する不変条件（`JS-1`・`TASK-29`）
///
/// 子プロセスモードでは、この関数から `worker::worker_main` を経て V8 の Platform 初期化・Isolate 生成まで**呼び出し
/// スレッドの上で直線的に**進む。`worker_main` は V8 の Platform を protected 版（thread-isolated allocation 有効）で
/// 要求する（`v8_engine::ensure_v8_initialized_with` 参照）ため、Isolate に入れるのは Platform 初期化を行ったスレッド
/// （＝この関数を呼んだスレッド）とその子孫だけである（PKU を持つ x86-64 Linux での制約）。したがって呼ぶ側は、
/// **本関数を呼ぶより前に**別スレッドを作ってそこから V8 の Isolate に入る構成にしてはならない。
pub fn run_js_worker_if_requested() -> Option<std::process::ExitCode> {
    let marker_value = std::env::var(worker_protocol::MARKER_ENV_VAR).ok()?;
    Some(dispatch_worker(&marker_value))
}

#[cfg(any(feature = "js-v8", feature = "js-boa"))]
fn dispatch_worker(marker_value: &str) -> std::process::ExitCode {
    // boa は評価・shim の install で再帰が深くなる。Windows のメインスレッドは
    // 既定 1MB のためスタックオーバーフローする（TASK-108）。
    // boa には V8 のような「Platform 初期化スレッド」制約が無いので、
    // 明示的に大きいスタックのスレッドで実行する。V8 は上記不変条件のため
    // 呼び出しスレッドのまま実行する。
    if std::env::var(worker::ENGINE_ENV_VAR).as_deref() == Ok("boa") {
        const BOA_WORKER_STACK_BYTES: usize = 64 * 1024 * 1024;
        let marker = marker_value.to_owned();
        let spawned = std::thread::Builder::new()
            .name("boa-worker".into())
            .stack_size(BOA_WORKER_STACK_BYTES)
            .spawn(move || worker::worker_main(&marker));
        return match spawned {
            Ok(handle) => handle.join().unwrap_or(std::process::ExitCode::FAILURE),
            Err(err) => {
                eprintln!("fandhe-browser-js worker: failed to spawn boa worker thread: {err}");
                std::process::ExitCode::FAILURE
            }
        };
    }
    worker::worker_main(marker_value)
}

#[cfg(not(any(feature = "js-v8", feature = "js-boa")))]
fn dispatch_worker(_marker_value: &str) -> std::process::ExitCode {
    eprintln!(
        "fandhe-browser-js worker: this binary was not built with the js-v8 or js-boa feature and \
         cannot run as a JS evaluation worker"
    );
    std::process::ExitCode::FAILURE
}
