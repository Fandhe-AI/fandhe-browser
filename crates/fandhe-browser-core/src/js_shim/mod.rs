//! js_shim: ページ内 JS に `document` / Node 系などの Web API を見せる JS shim の埋め込みと注入
//! （TASK-108・ビヘイビア `JS-5`。SSOT: `js-engine.md`「ページ内 JS 実行の設計制約」決定 3）。
//!
//! shim 本体は JS ソース（`dom.js` ほか）で、`include_str!` によりバイナリへ埋め込む（実行時に外部ファイル・ネットワークから読まない）。
//! shim はノード ID を隠したラッパーを作り、操作をすべて [`crate::dom_bridge`] のネイティブ関数 `__dom.op` へ転送する
//! （DOM の実体・HTML パース・上限検証は core 側）。
//!
//! 呼び出し元は [`crate::js_stub::JsRuntime::install_dom_shim`]（ページ実行ランナー（TASK-109）がページごとに呼ぶ）。
//! エンジンは `dyn JsEngine` 越しに使い、同一ソースが V8 / boa の両方で動く（ES2015 の範囲）。
//!
//! # 構成
//!
//! 各 shim の契約・上限・未実装は各 `.js` の冒頭コメントを参照する。評価は [`JS_SHIM_SOURCES`] の配列順で、後ろの shim は前の shim の
//! 窓口・クラス（`DOMException` / `queueMicrotask` / `Event` など）を install 時に捕捉する。`window.js` の `navigator` は自動化ブラウザであることを正直に示す（`SEC-2`）。
//! `timers.js` は `JS-7`、`abort.js` は `JS-5`〜`JS-8`、`net.js` は `JS-8`、`observers.js` は `JS-5`〜`JS-7`、
//! `style.js`・`stylesheet.js`・`url.js`・`storage.js`・`history.js` は `JS-5`・`JS-6` に対応する。
//! `dom.js` は初期ノード同一性の窓口 `__fandheDomIdentity`（`orderOf` / `nodeAt`。`CDP-2`）も出す（cdp ヘルパーが注入時に捕捉して使う。実体は core の `DomBridge::initial_order`）。
//!
//! # 未実装（REPAIR-3）
//! DOMException 写像・NodeList 互換・木に沿ったイベント伝播・focusin / focusout・FocusEvent・`document.hasFocus()` など。詳細は各 `.js` 冒頭の「未実装」節。

use fandhe_browser_js::{EvaluateOptions, JsEngine, JsEngineError};

/// 埋め込み済みの shim ソース 1 本。
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct JsShimSource {
    /// ソース名（ログ・[`JsShimInstallation`] 用。パスではない）。
    pub name: &'static str,
    /// JS ソース本体。
    pub source: &'static str,
}

/// 評価順に並べた shim ソース（`JS-5`）。
pub const JS_SHIM_SOURCES: &[JsShimSource] = &[
    JsShimSource {
        name: "dom.js",
        source: include_str!("dom.js"),
    },
    JsShimSource {
        name: "window.js",
        source: include_str!("window.js"),
    },
    JsShimSource {
        name: "timers.js",
        source: include_str!("timers.js"),
    },
    JsShimSource {
        name: "abort.js",
        source: include_str!("abort.js"),
    },
    JsShimSource {
        name: "events.js",
        source: include_str!("events.js"),
    },
    JsShimSource {
        name: "net.js",
        source: include_str!("net.js"),
    },
    JsShimSource {
        name: "observers.js",
        source: include_str!("observers.js"),
    },
    JsShimSource {
        name: "style.js",
        source: include_str!("style.js"),
    },
    JsShimSource {
        name: "stylesheet.js",
        source: include_str!("stylesheet.js"),
    },
    JsShimSource {
        name: "url.js",
        source: include_str!("url.js"),
    },
    JsShimSource {
        name: "storage.js",
        source: include_str!("storage.js"),
    },
    JsShimSource {
        name: "history.js",
        source: include_str!("history.js"),
    },
];

/// isolated world だけで評価する、写しの実測値を返す API（`CDP-8`・#1790）。[`JS_SHIM_SOURCES`] には入れない
/// （ページのスクリプトと main world に見せない。`SEC-2`）。
pub(crate) const ISOLATED_LAYOUT_SOURCE: &str = include_str!("isolated_layout.js");

/// [`install`] の結果（REPAIR-4: 将来の拡張に備え構造体で返す）。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct JsShimInstallation {
    /// 評価したソース名（評価順）。
    pub evaluated: Vec<&'static str>,
}

/// shim ソースを順にエンジンで評価する。
///
/// 前提: エンジンに `__dom.op` が bind 済みであること
/// （[`crate::dom_bridge::DomBridge::register`]。`JsRuntime::install_dom_shim` が行う）。
/// 失敗した時点で打ち切り、以降のソースは評価しない。
pub fn install(
    engine: &mut dyn JsEngine,
    options: &EvaluateOptions,
) -> Result<JsShimInstallation, JsEngineError> {
    install_with(engine, &mut || Ok(options.clone()))
}

/// [`install`] の評価オプションを shim ごとに決め直す版。
///
/// `next_options` は各 shim の評価直前に呼ばれ、その shim に課す [`EvaluateOptions`] を返す。
/// `Err` を返すとその時点で打ち切る。ページ実行ランナー（`page_runner`）が、先行 shim の
/// 消費時間を差し引いたページの残り予算を課すために使う（`JS-6`）。
pub fn install_with(
    engine: &mut dyn JsEngine,
    next_options: &mut dyn FnMut() -> Result<EvaluateOptions, JsEngineError>,
) -> Result<JsShimInstallation, JsEngineError> {
    let mut evaluated = Vec::with_capacity(JS_SHIM_SOURCES.len());
    for shim in JS_SHIM_SOURCES {
        let options = next_options()?;
        engine.evaluate_script(shim.source, &options)?;
        evaluated.push(shim.name);
    }
    Ok(JsShimInstallation { evaluated })
}
