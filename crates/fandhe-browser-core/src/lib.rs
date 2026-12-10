//! `fandhe-browser-core`: fandhe-browser のコア crate。
//!
//! fetch・HTML パース・DOM・query・CSSOM・config・可観測性・描画機能への境界（[`render`]）を担う。`fandhe-browser-profile`（`state` が `Profile` を保持）・`fandhe-browser-js`（`js_stub` が評価を委譲）に依存し
//! （AGENTS.md「crate 間の許可依存」: js・profile）、`fandhe-browser-ai`・`fandhe-browser-cdp` 等の上位 crate から一方向に依存される（coding-rust.md「循環依存を作らない」）。`html5ever = "=0.40.1"`・reqwest・rustls は承認済みで、
//! 他の依存追加は該当タスクで dependency-policy.md のユーザー承認制に従う。対応タスクと実装状況（未実装・簡易実装の詳細は各モジュールの `//!`。`REPAIR-3`: 実装済みを装わない）:
//! - 基盤: REPAIR-1（TASK-1・MS-1）の空 skeleton から出発し、TASK-24（24.1）で [`error::Error`] / [`error::Result`] と `fetch`・`parse`・`dom`・`query` の構成を追加した。
//!   本実装は `fetch`（TASK-24.2。reqwest・rustls）・`parse`（TASK-24.4。html5ever の `TreeSink` 自作）・`dom`（TASK-24.5。arena・走査 API・`text_content`）・`selector`（TASK-24.7）・`query`（TASK-24.10）
//! - [`js_stub`]（`JS-2`・TASK-24（24.9）→ TASK-30（30.3）・MS-3）: 設定が選んだ js エンジンへ評価を委譲する（boa は TASK-32 まで未実装）。`run_js_worker_if_requested` は cli が js へ直接依存せず呼べるよう再エクスポート（配線は TASK-41）
//! - [`render`]・[`render::DisabledRenderer`]（`RENDER-1`・TASK-33（33.2・33.3）・TASK-38・MS-1・MS-4）: 描画トレイトと feature `rendering` 無効時の既定実装のみ。Servo 側の本実装・cli による具象実装の注入は含まない
//! - [`state`]（TASK-41.1・`CDP-1`・`AISNAP-6`）は cdp と ai が共有する [`state::AppState`]（`Profile`・描画ハンドル・ナビゲート状態）。[`script_context`]（`CDP-2`・`JS-1`・`JS-6`・`PERF-7`・TASK-44.5・MS-4）は
//!   確定文書の上で `JsRuntime` + `DomBridge` を保持する評価コンテキストで、`AppState` が保持し cdp の Runtime ドメインが使う
//! - [`observability`]（`REPAIR-9`・TASK-10（10.1）・TASK-10.2.1・TASK-10.2.2・TASK-10.3・MS-4）: 操作計測のレコード型と recorder を `fetch`・`parse`・`dom`・`query`・`js_stub` に組み込み済み。本番の出力先は
//!   [`observability::StderrRecorder`]（JSON Lines・stderr。config・CLI・ファイル出力は未配線）で、[`observability::InMemoryRecorder`] はテスト・簡易集計用
//! - [`config`]（TASK-91（91.1・91.2・91.3）・基盤タスク）: `fandhe-browser.toml` の `[profile]`・`[js] engine`・`[rendering] enabled` を読む（未同梱ビルドでの有効化は暫定でエラー）
//! - [`cssom`]（`CORE-5`・TASK-105（105.1〜105.8）・MS-8）: 型定義・宣言パーサー・詳細度計算・ルール分割・スタイル源収集・マッチング・カスケード・上限検証・結合テスト（`tests/cssom.rs`）。`!important` 未反映・継承等は未実装
//! - [`cssom_profile`]（`PLUG-8`・TASK-100.2・TASK-100.3・TASK-100.4・MS-8）: `profiles/*.json` を埋め込み CSS プロパティの対応可否を照会する。公開入口 [`profile_gate`]・gating 本体（宣言の除去）
//! - [`page_script`]・[`dom_bridge`]・[`js_shim`]（`JS-4`・`JS-5`・`JS-6`・TASK-109・TASK-108・MS-6）: 実行対象の `<script>` の収集（SVG の script・`language`・module 実行等は未実装）と、
//!   ページ内 JS の `__dom.op` を `Document` へ転送するブリッジ（操作名ディスパッチ・ID 検証・上限）・`install_dom_shim` で注入する JS shim（DOM 操作以外の op は未実装）
//! - [`page_runner`]・[`event_loop`]（`JS-4`・`JS-6`・`JS-7`・TASK-109・TASK-110・MS-6）: inline `<script>` を文書順に実行して変更後の HTML を返す。`src` 取得・DOMContentLoaded / load・仮想時間のタイマーキュー・実時間上限まで実装済み
//! - [`page_actor`]（`JS-4`・`JS-6`・`JS-1`・TASK-112・MS-6）: ページスクリプトを専用スレッドで実行するアクター（`AppState` が保持し、cdp の `navigate_gated` へ接続済み）。[`page_net`]（`JS-8`・`JS-6`・TASK-111・MS-6）: ページ内 `fetch` / `XMLHttpRequest` の GET 最小版（GET 以外・ヘッダ・CORS は未実装）
//! - [`allowed_targets`]（`RENDER-3`・`SEC-2`・TASK-134・MS-12）: 起動時に許す内側の宛先の一覧の型・構築時の拒否・照合。`fetch` の検査点と render の入口（`HostRenderer`・egress プロキシ）へ接続済み（CLI・CDP の入口からはまだ渡さない）

pub mod allowed_targets;
pub mod base64;
pub mod blocking;
pub mod config;
mod cookie_jar;
pub mod cssom;
pub mod cssom_profile;
pub mod dom;
pub mod dom_bridge;
pub mod encoding;
pub mod error;
pub mod event_loop;
mod exception_summary;
pub mod fetch;
pub mod frozen;
pub mod host;
pub mod interactive;
pub mod js_shim;
pub mod js_stub;
pub mod observability;
pub mod page_actor;
pub mod page_net;
pub mod page_runner;
pub mod page_script;
pub mod parse;
pub mod query;
pub mod render;
pub mod script_context;
pub mod selector;
pub mod state;
pub mod static_navigation;

pub use allowed_targets::{AllowedTarget, AllowedTargets};
pub use config::{
    Config, ConfigError, EgressIsolationMode, EngineKind, IsolationStrength, JsConfig,
    ProfileConfig, RenderingConfig, bundled_engines,
};
pub use cssom::{
    ComputedDeclaration, ComputedStyle, Declaration, DeclarationOrigin, Importance, Specificity,
    StyleRule, Stylesheet,
};
pub use cssom_profile::{
    BrowserProfile, GatedStyle, ProfileGate, profile_gate, profile_gate_from_name,
};
pub use dom::{
    Ancestors, Attribute, Children, DEFAULT_MAX_SERIALIZED_BYTES, Descendants, Document, DomLimits,
    ElementNamespace, InnerHtmlOutcome, Node, NodeData, NodeId, QuirksMode, SerializeResult,
    SerializeScope,
};
pub use dom_bridge::{
    BridgeDiagnostics, ConsoleLevel, ConsoleMessage, DOM_BRIDGE_METHOD_NAME,
    DOM_BRIDGE_OBJECT_NAME, DocumentReadyState, DomBridge, DomBridgeError, DomBridgeLimits,
    IgnoredLocationChange, InitialNodeOrder, LocationChangeKind, MAX_BRIDGE_DIAGNOSTICS,
    MAX_CONSOLE_MESSAGE_BYTES,
};
pub use error::{DomError, Error, NameKind, ParseError, Result};
pub use event_loop::{
    DEFAULT_MAX_REGISTERED_TIMERS, DEFAULT_MAX_TIMER_FIRES, DEFAULT_MAX_VIRTUAL_TIME,
    EventLoopLimits, MAX_TIMER_DELAY_MS,
};
pub use fetch::{
    FetchOptions, FetchResponse, Fetcher, USER_AGENT, UrlOrigin, check_main_frame_url,
    check_network_target_url, check_network_target_url_with_targets, is_disallowed_address,
    url_origin,
};
// js crate のワーカー入口をそのまま再エクスポートする（ラッパーを挟まない）。ラッパーで
// マーカー設定時にも `None` を返すと fail-closed が崩れるため（security.md・`JS-2`・#513）。
pub use fandhe_browser_js::run_js_worker_if_requested;
// `JsRuntime::inject_global_function` の引数・エラー型。利用側（WPT ランナー等）が js crate へ
// 直接依存せず core 経由で扱えるようにする（PLUG-10・TASK-101.2.1・#553）。
pub use fandhe_browser_js::{EvaluateOptions, JsEngineError, JsValue, NativeFn};
pub use observability::{
    DEFAULT_JSON_LINES_QUEUE_CAPACITY, FailureKind, InMemoryRecorder, JsonLinesRecorder,
    MAX_JSON_LINES_QUEUE_CAPACITY, OperationCounts, OperationKind, OperationOutcome,
    OperationRecord, OperationRecorder, RecorderHandle, StderrRecorder,
};
pub use page_actor::{
    ActorFailureKind, DEFAULT_PAGE_SCRIPT_QUEUE_CAPACITY, PageRunFuture, PageRunRequest,
    PageScriptActorOptions, PageScriptActorStats, PageScriptError, PageScriptExecutor,
    PageScriptHandle, PageScriptOutcome, PageScriptSkipReason,
};
pub use page_net::{
    DEFAULT_MAX_PAGE_NET_REQUESTS, DEFAULT_MAX_PAGE_NET_RESPONSE_BYTES, NetRejectKind,
    NetRejection, NetReport, NetRequestKind, PageNetLimits,
};
pub use page_runner::{
    AbortKind, DEFAULT_MAX_PAGE_MODULES, DEFAULT_MAX_SRC_SCRIPT_BYTES,
    DEFAULT_MAX_TOTAL_SCRIPT_BYTES, DEFAULT_PAGE_WALL_TIME, DEFAULT_SCRIPT_WALL_TIME,
    DynamicImportFailureKind, DynamicImportReport, EventLoopReport, ExceptionKind,
    ExceptionMessageClass, ExceptionSummary, LifecycleEvent, LifecycleEventRecord,
    LifecycleOutcome, MAX_MODULE_GRAPH_DEPTH, MAX_PAGE_DYNAMIC_IMPORTS,
    MAX_REPORTED_PENDING_TIMERS, MAX_SCRIPT_ERROR_MESSAGE_BYTES, PageAbort, PageRunInput,
    PageRunOptions, PageRunOutput, PendingTimer, ScriptBytesScope, ScriptOutcome, ScriptRunRecord,
    SrcFetchErrorKind, WallTimeScope, page_script_fetch_options, run_page_scripts,
};
pub use page_script::{
    CollectedScripts, DEFAULT_MAX_INLINE_SCRIPT_BYTES, DEFAULT_MAX_PAGE_SCRIPTS,
    ScriptCollectionOptions, ScriptDiagnostic, ScriptDiagnosticKind, ScriptEntry, ScriptKind,
    ScriptSource, collect_page_scripts,
};
pub use parse::{
    ParseDiagnostics, ParseErrorPolicy, ParseOptions, ParsedDocument, parse_document,
    parse_document_bytes,
};
pub use query::{
    closest_str, element_matches, element_matches_str, query_selector, query_selector_all,
    query_selector_all_str, query_selector_str, query_selector_where,
};
pub use script_context::{
    DEFAULT_MAX_LIVE_SCRIPT_CONTEXTS, DEFAULT_MAX_SCRIPT_CONTEXTS_PER_SCOPE,
    DEFAULT_MAX_SCRIPT_RESULT_BYTES, DEFAULT_SCRIPT_CONTEXT_QUEUE_CAPACITY,
    DEFAULT_SCRIPT_EVAL_TIMEOUT, IsolatedLayout, MAX_SCRIPT_CONTEXT_SOURCE_BYTES,
    MAX_SCRIPT_EVAL_TIMEOUT, RestartCause, ScriptContextError, ScriptContextHandle,
    ScriptContextKey, ScriptContextLimit, ScriptContextOptions, ScriptContextStats,
    ScriptEvalFuture, ScriptEvalOptions, ScriptEvalOutput, UnavailableReason,
};
pub use state::{
    AppState, InteractiveLoadError, NavigationGeneration, NavigationResult, NavigationScope,
    NavigationState, StateError,
};
