//! `/ai/*` HTTP API の入口（`AISNAP-6`・TASK-19.1・`MS-4`、`PLUG-2`・TASK-92.3・`MS-9`）。
//!
//! 直近ナビゲート結果から [`Snapshot`]（`AISNAP-1` 方式 B）を構築する `GET /ai/snapshot` と、プラグイン系の
//! `GET /ai/plugins`・`POST /ai/plugins/register` のルータを提供する（後者は `plugin-registry` feature で、off では
//! 404。`PERF-7`・TASK-104）。[`router`] は bind・アクセス制御（loopback 限定。`SEC-4`）を行わず、DNS rebinding 対策に
//! `Host` ヘッダ（localhost / IP リテラルのみ許可）を cdp と共通の core 実装で検証する。cli が `RouterFactory` として
//! 受け取り cdp のルータと合成する（TASK-19.3）。ai と cdp は互いに依存しない。
//!
//! 暫定仕様（REPAIR-3）:
//! - JSON の形は spec `api-ai-snapshot.md` の想定スキーマ（検討中）に寄せた暫定形で、エンベロープは
//!   `{"url", "generation", "mode", "tree", "truncated"}`。`generation` と `mode`（`static` / `interactive`）は互換のある追加（`AISNAP-20`・TASK-125）
//! - 操作モードの確定結果は要約の前にホストの DOM を取り直す（[`crate::interactive::sync_interactive`]）。失敗は `session_lost`・
//!   `rendering_disabled`・`stale`（409）と `sync_failed`（502）で返して古い内容を返さず（`AISNAP-20`・`AISNAP-21`）、`stale` 以外は
//!   確定結果を無効にする。`navigator.webdriver` の確認の失敗（SEC-5）は `interactive_unavailable`（409）。同期は専用スレッドへ
//!   移して待つ（[`fandhe_browser_core::blocking`]。current_thread のサーバーで直接呼ぶと全要求が止まる。TASK-127）
//! - `POST /ai/navigate`（TASK-127・`AISNAP-16`・TASK-131・MS-11）の検査と失敗の写像は [`crate::navigate`]。前段の検査は register と同じ
//!   （Host → `Origin` 付きは 403 → JSON でなければ 415）。未ナビゲート時は 409 `no_navigation`（TASK-19.2・`AISNAP-14`）。結合テストは cli の `server.rs`（TASK-19.4）
//! - `POST /ai/login/save`・`/ai/login/clear`（`PROF-7`・TASK-139・MS-11）の本体は `login` モジュール。前段の検査は navigate と同じ
//! - `POST /ai/screenshot`（`AISNAP-19`・`RENDER-9`・TASK-134・MS-12）の本体は `screenshot` モジュール。前段の検査は navigate と同じ
//! - プラグイン: `AiState`（TASK-92.2）が登録を保持する。`GET /ai/plugins`（TASK-92.4）は申告値（`runtime`・`language`。PLUG-6・TASK-98.1）を
//!   そのまま返すだけで接続・権限付与は意味せず、ページングは無い（上限 `MAX_PLUGINS`。正式スキーマは TASK-92.5）。register（TASK-92.3）は申告値の保持のみでプロセスの起動・接続・権限付与は行わず、状態を変更する POST のため cross-site 登録を防ぐ目的で
//!   `Origin` 付きを一律拒否し JSON を必須とする（CORS 許可ヘッダは付けない）。パースは [`ParseOptions::default`] の上限に従い（深さは `MAX_TREE_DEPTH` 以下）、巨大文書ではその間要求処理を占有する

use std::fmt;
use std::sync::Arc;

use fandhe_backend_http::response::Response;
use fandhe_backend_routes::Router;
use fandhe_browser_core::host::{Authority, HostError};
use fandhe_browser_core::parse::{ParseOptions, parse_document};
use fandhe_browser_core::state::PageMode;
use fandhe_browser_core::{AppState, NavigationGeneration, NavigationState};
use serde_json::{Map, Value, json};

use crate::act::{ActError, act};
use crate::interactive::{SyncFailure, sync_interactive};
use crate::login::{self, MAX_LOGIN_BODY_BYTES};
use crate::navigate::{NavigateError, navigate_interactive, navigate_static_mode, parse};
use crate::plugin_api::AiState;
#[cfg(feature = "plugin-registry")]
use crate::plugin_api::{ManifestError, PluginManifest, PluginRegistry, RegistryError};
use crate::screenshot;
use crate::snapshot::build::build_interactive_snapshot;
use crate::snapshot::{CheckedState, DataLeafKind, Node, Snapshot, TableSummary, build_snapshot};
use crate::wait::{MAX_WAIT_BODY_BYTES, WaitError, wait};
use fandhe_browser_core::blocking::run_blocking;

const JSON_CONTENT_TYPE: &str = "application/json; charset=UTF-8";

/// `/ai/snapshot` 処理の失敗。`Display` は固定の英語文言で、URL・HTML・内部エラーの
/// 詳細を含めない（情報漏えい防止）。応答本文の `message` に使われる。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ApiError {
    /// 直近のナビゲート結果がない。409 / `no_navigation` で返す（`AISNAP-14`・TASK-19.2）。
    NoNavigation,
    /// HTML のパースに失敗した。
    Parse,
    /// snapshot の構築に失敗した。
    Snapshot,
    /// JSON 化に失敗した。
    Serialize,
    /// 操作モードの同期に失敗した（`AISNAP-20`・TASK-125）。
    Sync(SyncFailure),
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ApiError::NoNavigation => "no navigation has been performed yet",
            ApiError::Parse => "failed to parse document",
            ApiError::Snapshot => "failed to build snapshot",
            ApiError::Serialize => "failed to serialize snapshot",
            ApiError::Sync(SyncFailure::SessionLost) => "rendering host session was lost",
            ApiError::Sync(SyncFailure::RenderingDisabled) => "rendering is disabled",
            ApiError::Sync(SyncFailure::Stale) => "page changed during synchronization",
            ApiError::Sync(SyncFailure::Unavailable) => {
                "page does not meet interactive mode requirements"
            }
            ApiError::Sync(_) => "failed to synchronize interactive page",
        })
    }
}

impl std::error::Error for ApiError {}

/// `/ai/*` ルータを返す。cli が合成する（TASK-19.3）。内部で空のプラグインレジストリを持つ
/// [`AiState`] を構築し [`router_with_state`] へ委譲する（シグネチャは cli の `RouterFactory` 互換）。
pub fn router(app: Arc<AppState>) -> Router {
    router_with_state(Arc::new(AiState::new(app)))
}

/// ai 固有状態 [`AiState`] を使う `/ai/*` のルータを返す。
///
/// snapshot・plugins は Host 検証のみ行う読み取り専用 GET で、CORS 許可ヘッダは付けない。
/// `/ai/plugins` は `PLUG-2`・TASK-92.4・Issue #356、register は TASK-92.3・Issue #355。
///
/// `plugin-registry` feature が off のとき、`/ai/plugins` と `/ai/plugins/register` は
/// ルートそのものが存在せず 404 になる（空配列や成功を返して実装済みを装わない。`PERF-7`・
/// TASK-104・Issue #822）。切り替えの実体はルート登録と [`AiState`] のレジストリ保持で、
/// 静的な初期化処理ではない。
pub fn router_with_state(state: Arc<AiState>) -> Router {
    let snapshot_state = Arc::clone(&state);
    let navigate_state = Arc::clone(&state);
    let act_state = Arc::clone(&state);
    let wait_state = Arc::clone(&state);
    let login_state = Arc::clone(&state);
    #[cfg(feature = "plugin-registry")]
    let plugins_state = Arc::clone(&state);
    #[cfg(feature = "plugin-registry")]
    let register_state = state;
    let mut router = Router::new()
        .route_async("GET", "/ai/snapshot", move |head, _body| {
            // DNS rebinding 対策: cdp の `/json/*` と同じ Host 検証（core の `host` モジュール）を
            // 応答前に行い、不正な Host には snapshot（直近ページの URL・内容）を渡さない。
            let host = Authority::from_host_header(head.header("host")).map(|_| ());
            let state = Arc::clone(&snapshot_state);
            async move {
                if let Err(e) = host {
                    return host_error_response(e);
                }
                // 操作モードの同期はブロッキングするため、スレッドへ移して待つ（`fandhe_browser_core::blocking`）。
                run_blocking(move || snapshot_response(&state))
                    .await
                    .unwrap_or_else(internal_error_response)
            }
        })
        .route_async("POST", "/ai/navigate", move |head, body| {
            // 検査順は register と同じ: Host -> Origin -> Content-Type -> 本文。前段で拒否した要求は
            // 本文をパースせず、状態を変えない（TASK-127・`AISNAP-16`）。
            let pre = post_precheck(head);
            let body = body.to_vec();
            let state = Arc::clone(&navigate_state);
            async move {
                if let Err(r) = pre {
                    return r;
                }
                let request = match parse(&body) {
                    Ok(r) => r,
                    Err(e) => return navigate_error_response(e),
                };
                let result = if request.mode == PageMode::Static {
                    // 取得は async（tokio 上の `Fetcher`）で、ブロッキングしないためスレッドへ移さない。
                    navigate_static_mode(&state, &request.url).await
                } else {
                    match run_blocking(move || {
                        navigate_interactive(state.app(), state.sync_tracker(), &request.url)
                    })
                    .await
                    {
                        Some(r) => r,
                        None => return internal_error_response(),
                    }
                };
                match result.map(|ok| (mode_name(ok.mode()), ok)) {
                    Ok((Some(mode), ok)) => {
                        let body = json!({
                            "ok": true,
                            "url": ok.url(),
                            "generation": ok.generation().get(),
                            "mode": mode,
                        })
                        .to_string()
                        .into_bytes();
                        Response::new(200, body).with_content_type(JSON_CONTENT_TYPE)
                    }
                    Ok((None, _)) => internal_error_response(),
                    Err(e) => navigate_error_response(e),
                }
            }
        })
        .route_async("POST", "/ai/act", move |head, body| {
            // 前段の検査は navigate と同じ（TASK-128・`AISNAP-17`）。
            let pre = post_precheck(head);
            let body = body.to_vec();
            let state = Arc::clone(&act_state);
            async move {
                if let Err(r) = pre {
                    return r;
                }
                match run_blocking(move || act(&state, &body)).await {
                    Some(Ok(ok)) => {
                        let body = json!({
                            "ok": true,
                            "generation": ok.generation().get(),
                            "navigated": ok.navigated(),
                        })
                        .to_string()
                        .into_bytes();
                        Response::new(200, body).with_content_type(JSON_CONTENT_TYPE)
                    }
                    Some(Err(e)) => act_error_response(e),
                    None => internal_error_response(),
                }
            }
        })
        .route_async("POST", "/ai/wait", move |head, body| {
            // 前段の検査は navigate と同じ（TASK-129・`AISNAP-18`・MS-11）。断る要求と上限を超える本文は複製しない。
            let pre = post_precheck(head).and_then(|()| {
                if body.len() > MAX_WAIT_BODY_BYTES {
                    Err(wait_error_response(WaitError::InvalidParams))
                } else {
                    Ok(body.to_vec())
                }
            });
            let state = Arc::clone(&wait_state);
            async move {
                let body = match pre {
                    Ok(b) => b,
                    Err(r) => return r,
                };
                match run_blocking(move || wait(&state, &body)).await {
                    Some(Ok(ok)) => {
                        let body = json!({ "ok": true, "generation": ok.generation().get() })
                            .to_string()
                            .into_bytes();
                        Response::new(200, body).with_content_type(JSON_CONTENT_TYPE)
                    }
                    Some(Err(e)) => wait_error_response(e),
                    None => internal_error_response(),
                }
            }
        });
    for (path, handle, invalid) in [
        (
            "/ai/login/save",
            login::save as login::Handler,
            login::INVALID_PARAMS,
        ),
        ("/ai/login/clear", login::clear, login::INVALID_PARAMS),
        (
            "/ai/screenshot",
            screenshot::capture,
            screenshot::INVALID_PARAMS,
        ),
    ] {
        let state = Arc::clone(&login_state);
        router = router.route_async("POST", path, move |head, body| {
            // 前段の検査は navigate と同じ（`PROF-7`・`SEC-4`・TASK-139・MS-11。撮影は `AISNAP-19`・TASK-134）。
            // 断る要求の本文は複製しない。上限・`Failure` は login と撮影で共有する。
            let pre = post_precheck(head).and_then(|()| {
                if body.len() > MAX_LOGIN_BODY_BYTES {
                    Err(login_error_response(invalid))
                } else {
                    Ok(body.to_vec())
                }
            });
            let state = Arc::clone(&state);
            async move {
                let body = match pre {
                    Ok(b) => b,
                    Err(r) => return r,
                };
                match run_blocking(move || handle(&state, &body)).await {
                    Some(Ok(ok)) => Response::new(200, ok.to_string().into_bytes())
                        .with_content_type(JSON_CONTENT_TYPE),
                    Some(Err(e)) => login_error_response(e),
                    None => internal_error_response(),
                }
            }
        });
    }
    #[cfg(feature = "plugin-registry")]
    let router = router
        .route("GET", "/ai/plugins", move |head, _body| {
            // snapshot と同じ Host 検証で DNS rebinding 経由の列挙を防ぐ。
            if let Err(e) = Authority::from_host_header(head.header("host")) {
                return host_error_response(e);
            }
            Response::new(200, plugins_body(plugins_state.plugins()))
                .with_content_type(JSON_CONTENT_TYPE)
        })
        .route("POST", "/ai/plugins/register", move |head, body| {
            // 検査順: Host -> Origin -> Content-Type -> 本文検証 -> 登録。前段で拒否した要求は
            // 本文をパースしない。
            if let Err(r) = post_precheck(head) {
                return r;
            }
            match register_plugin(register_state.plugins(), body) {
                Ok(result) => {
                    let body = json!({ "ok": true, "id": result.id() })
                        .to_string()
                        .into_bytes();
                    Response::new(200, body).with_content_type(JSON_CONTENT_TYPE)
                }
                Err(e) => register_error_response(e),
            }
        });
    router
}

/// 登録済みプラグイン一覧の JSON 本文 `{"plugins":[...]}` を作る純粋部（`PLUG-2`・TASK-92.4）。
///
/// `GET /ai/plugins` ハンドラから呼ばれ、レジストリの登録順を保って各マニフェストを
/// [`PluginManifest::to_value`](crate::plugin_api::PluginManifest::to_value) で出力する。
/// `Value` の文字列化は失敗しないため `Result` にしない。
#[cfg(feature = "plugin-registry")]
pub fn plugins_body(registry: &PluginRegistry) -> Vec<u8> {
    let plugins: Vec<Value> = registry.list().iter().map(|m| m.to_value()).collect();
    json!({ "plugins": plugins }).to_string().into_bytes()
}

/// プラグイン登録の失敗（`PLUG-2`・TASK-92.3・Issue #355）。マニフェスト検証とレジストリ登録の
/// 失敗を包み、[`register_error_response`] が HTTP ステータスへ写像する。`Display` は内包エラーの
/// 固定英語文言で、untrusted な入力値を含めない。
#[cfg(feature = "plugin-registry")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RegisterError {
    /// マニフェストがスキーマ制約に違反した。
    Manifest(ManifestError),
    /// レジストリが拒否した（重複・満杯）。
    Registry(RegistryError),
}

#[cfg(feature = "plugin-registry")]
impl fmt::Display for RegisterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Manifest(e) => e.fmt(f),
            Self::Registry(e) => e.fmt(f),
        }
    }
}

#[cfg(feature = "plugin-registry")]
impl std::error::Error for RegisterError {}

#[cfg(feature = "plugin-registry")]
impl From<ManifestError> for RegisterError {
    fn from(e: ManifestError) -> Self {
        Self::Manifest(e)
    }
}

#[cfg(feature = "plugin-registry")]
impl From<RegistryError> for RegisterError {
    fn from(e: RegistryError) -> Self {
        Self::Registry(e)
    }
}

/// プラグイン登録の成功結果（`PLUG-2`・TASK-92.3・Issue #355・REPAIR-4）。
/// 将来のフィールド追加に備え構造体で返す（`#[non_exhaustive]`）。
#[cfg(feature = "plugin-registry")]
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RegisterResult {
    id: String,
}

#[cfg(feature = "plugin-registry")]
impl RegisterResult {
    /// 登録したプラグインの id。
    pub fn id(&self) -> &str {
        &self.id
    }
}

/// 本文をマニフェストとして検証しレジストリへ登録する純粋部。成功時は登録結果（id）を返す。
/// `Profile` に依存せず 3 OS でテストできる。登録は申告値の保持のみ（接続・権限付与はしない）。
#[cfg(feature = "plugin-registry")]
pub fn register_plugin(
    registry: &PluginRegistry,
    body: &[u8],
) -> Result<RegisterResult, RegisterError> {
    let manifest = PluginManifest::from_slice(body)?;
    let id = manifest.id().to_owned();
    registry.register(manifest)?;
    Ok(RegisterResult { id })
}

/// 登録失敗を HTTP 応答へ写像する。マニフェスト不正は 400（`TooLarge` も PoC-15 契約に合わせ 400）、
/// id 重複 409、満杯 429。本文は `{"code","message"}` で入力値を含めない。
#[cfg(feature = "plugin-registry")]
fn register_error_response(e: RegisterError) -> Response {
    let (status, code) = match e {
        RegisterError::Manifest(m) => (400, m.code()),
        RegisterError::Registry(RegistryError::DuplicateId) => {
            (409, RegistryError::DuplicateId.code())
        }
        RegisterError::Registry(RegistryError::Full) => (429, RegistryError::Full.code()),
    };
    fixed_error_response(status, code, &e.to_string())
}

/// 状態を変える POST の前段の検査（Host → Origin 付きは 403 → Content-Type JSON 以外は 415）。
/// cross-site からの要求を防ぐため `Origin` 付きを一律に拒否し、CORS 許可ヘッダは付けない。
fn post_precheck(head: &fandhe_backend_http::request::RequestHead) -> Result<(), Response> {
    if let Err(e) = Authority::from_host_header(head.header("host")) {
        return Err(host_error_response(e));
    }
    if head.header("origin").is_some() {
        return Err(fixed_error_response(
            403,
            "origin_not_allowed",
            "origin is not allowed",
        ));
    }
    if !is_json_content_type(head.header("content-type")) {
        return Err(fixed_error_response(
            415,
            "unsupported_media_type",
            "content type must be application/json",
        ));
    }
    Ok(())
}

/// `/ai/snapshot` の応答（操作モードの同期を含む。ブロッキングする）。
///
/// 操作の排他を読み取りで `try_read` し、`/ai/act` の実行中なら待たせずに `busy`（409）を返す（確定結果は無効に
/// しない。`AISNAP-20`）。確定結果のモードによらず取る（先にモードを見て省くと、
/// 見た後に操作モードの結果が確定した場合に排他の外で同期し、`/ai/act` を同期のロックで待たせてしまう）。
fn snapshot_response(state: &AiState) -> Response {
    let _guard = match state.operation_lock().try_read() {
        Ok(g) => g,
        Err(std::sync::TryLockError::WouldBlock) => {
            return act_error_response(ActError::Busy);
        }
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
    };
    // 操作モードなら先にホストの DOM を取り直す。失敗したら古い内容を返さない（`AISNAP-20`・TASK-125）。
    if let Err(e) = sync_interactive(state.app(), state.sync_tracker()) {
        return error_response(ApiError::Sync(e));
    }
    match snapshot_body(state.app().navigation()) {
        Ok(body) => Response::new(200, body).with_content_type(JSON_CONTENT_TYPE),
        Err(e) => error_response(e),
    }
}

/// 応答の `mode` の値。未知のモードを `static` と偽らない（`PageMode` は `#[non_exhaustive]`）。
fn mode_name(mode: PageMode) -> Option<&'static str> {
    match mode {
        PageMode::Static => Some("static"),
        PageMode::Interactive => Some("interactive"),
        _ => None,
    }
}

/// `POST /ai/navigate` の失敗の応答（本文は `{"code","message"}`）。
fn navigate_error_response(e: NavigateError) -> Response {
    let (status, code) = e.status_and_code();
    fixed_error_response(status, code, &e.to_string())
}

/// `POST /ai/act` の失敗の応答（本文は `{"code","message"}`）。
fn act_error_response(e: ActError) -> Response {
    let (status, code) = e.status_and_code();
    fixed_error_response(status, code, &e.to_string())
}

/// `POST /ai/wait` の失敗の応答（本文は `{"code","message"}`）。
fn wait_error_response(e: WaitError) -> Response {
    let (status, code) = e.status_and_code();
    fixed_error_response(status, code, &e.to_string())
}

/// `POST /ai/login/*` の失敗の応答（本文は `{"code","message"}`）。
fn login_error_response(login::Failure(status, code, message): login::Failure) -> Response {
    fixed_error_response(status, code, message)
}

/// ブロッキングの処理を動かせなかった（スレッドを作れない・処理の panic）。
fn internal_error_response() -> Response {
    fixed_error_response(500, "internal_error", "internal error")
}

/// `{"code","message"}` の固定内容エラー応答。
fn fixed_error_response(status: u16, code: &str, message: &str) -> Response {
    let body = json!({ "code": code, "message": message })
        .to_string()
        .into_bytes();
    Response::new(status, body).with_content_type(JSON_CONTENT_TYPE)
}

/// `Content-Type` が `application/json`（パラメータ・大文字小文字は不問）か。ヘッダ欠落は偽。
fn is_json_content_type(value: Option<&str>) -> bool {
    value
        .and_then(|v| v.split(';').next())
        .is_some_and(|m| m.trim().eq_ignore_ascii_case("application/json"))
}

/// Host 検証エラーを 400（形式不正）/ 403（許可外ホスト）へ写像する。本体は固定コードのみで
/// ヘッダ値を含めない。
fn host_error_response(e: HostError) -> Response {
    let (status, code) = match e {
        HostError::NotAllowed => (403, "host_not_allowed"),
        _ => (400, "invalid_host"),
    };
    let body = json!({ "code": code }).to_string().into_bytes();
    Response::new(status, body).with_content_type(JSON_CONTENT_TYPE)
}

/// 固定文言のエラー応答 `{"code", "message"}`。`NoNavigation` は 409（200 で成功を装わない）、他は 500。
/// `message` は [`ApiError`] の `Display`（固定文言）で、リクエスト由来の値を含めない。
fn error_response(e: ApiError) -> Response {
    let (status, code) = match e {
        ApiError::NoNavigation => (409, "no_navigation"),
        ApiError::Parse => (500, "parse_failed"),
        ApiError::Snapshot => (500, "snapshot_failed"),
        ApiError::Serialize => (500, "serialize_failed"),
        ApiError::Sync(SyncFailure::SessionLost) => (409, "session_lost"),
        ApiError::Sync(SyncFailure::RenderingDisabled) => (409, "rendering_disabled"),
        ApiError::Sync(SyncFailure::Stale) => (409, "stale"),
        // `navigator.webdriver` の確認の失敗など（SEC-5）。
        ApiError::Sync(SyncFailure::Unavailable) => (409, "interactive_unavailable"),
        ApiError::Sync(_) => (502, "sync_failed"),
    };
    let body = json!({ "code": code, "message": e.to_string() })
        .to_string()
        .into_bytes();
    Response::new(status, body).with_content_type(JSON_CONTENT_TYPE)
}

/// 直近のナビゲート結果から JSON 本文を作る純粋部（同期はしない。操作モードの同期は
/// [`sync_interactive`] が先に行う）。`Profile` に依存せず 3 OS でテストできる。
///
/// 操作モードの確定結果は、保存済みの写し（番号の対応表を持つ文書）から要約を作る。HTML を
/// 再パースしないため、ref の解決（[`crate::interactive::resolve_target`]）と同じ要素を指す。
pub fn snapshot_body(nav: &NavigationState) -> Result<Vec<u8>, ApiError> {
    let (generation, latest) = nav.latest_with_generation().ok_or(ApiError::NoNavigation)?;
    let snapshot = match latest.interactive() {
        Some(doc) => build_interactive_snapshot(doc.document()).map_err(|_| ApiError::Snapshot)?,
        None => {
            let parsed = parse_document(latest.html(), &ParseOptions::default())
                .map_err(|_| ApiError::Parse)?;
            build_snapshot(&parsed.document).map_err(|_| ApiError::Snapshot)?
        }
    };
    let mode = mode_name(latest.mode()).ok_or(ApiError::Snapshot)?;
    let value = envelope(latest.url(), generation, mode, &snapshot);
    serde_json::to_vec(&value).map_err(|_| ApiError::Serialize)
}

/// `{"url", "generation", "mode", "tree", "truncated"}` のエンベロープを作る。`generation`・`mode` は
/// 互換のある追加（`AISNAP-6` への追記・`AISNAP-20`。静的モードでも含む）。
fn envelope(url: &str, generation: NavigationGeneration, mode: &str, snapshot: &Snapshot) -> Value {
    json!({
        "url": url,
        "generation": generation.get(),
        "mode": mode,
        "tree": node_json(&snapshot.tree),
        "truncated": snapshot.truncated,
    })
}

/// [`Node`] を JSON にする。`#[non_exhaustive]` 型へフィールドが増えたら本関数の更新が必要。
///
/// 再帰の深さは [`build_snapshot`] が `MAX_TREE_DEPTH` 以下に保証するため有界。
/// 既定値のフィールド（`ref` なし（TASK-23.4）・`disabled: false`・`checked`/`data_leaf`/`table`/`selected_options` なし・折り畳み行なし）は
/// トークン量削減のため省略する。
fn node_json(node: &Node) -> Value {
    let mut m = Map::new();
    m.insert("role".into(), json!(node.role));
    m.insert("name".into(), json!(node.name));
    if let Some(r) = &node.r#ref {
        m.insert("ref".into(), json!(r));
    }
    if node.state.disabled {
        m.insert("disabled".into(), json!(true));
    }
    if let Some(c) = node.state.checked {
        m.insert("checked".into(), json!(c == CheckedState::Checked));
    }
    if !node.selected_options.is_empty() {
        m.insert("selected_options".into(), json!(node.selected_options));
    }
    if let Some(h) = node.name_source.output_hint() {
        m.insert("name_source".into(), json!(h));
    }
    if let Some(k) = node.data_leaf {
        m.insert("data_leaf".into(), json!(data_leaf_str(k)));
    }
    if let Some(t) = &node.table {
        table_into(&mut m, t);
    }
    if !node.folded_rows.is_empty() {
        let rows: Vec<Value> = node
            .folded_rows
            .iter()
            .map(|r| json!({"index": r.index, "text": r.text, "truncated": r.truncated}))
            .collect();
        m.insert("folded_rows".into(), Value::Array(rows));
    }
    if node.folded_rows_omitted > 0 {
        m.insert(
            "folded_rows_omitted".into(),
            json!(node.folded_rows_omitted),
        );
    }
    m.insert(
        "children".into(),
        Value::Array(node.children.iter().map(node_json).collect()),
    );
    Value::Object(m)
}

fn data_leaf_str(k: DataLeafKind) -> &'static str {
    match k {
        DataLeafKind::TableCell => "table_cell",
        DataLeafKind::PriceClass => "price_class",
        // 拡充したデータ葉（TASK-15.1・15.2。統合は TASK-15.3・Issue #101・`AISNAP-11`）。
        DataLeafKind::ProseClass => "prose_class",
        DataLeafKind::Quote => "quote",
    }
}

/// 圧縮表の `header`・`rows`・`truncated_rows` をノードへ平坦化する。
fn table_into(m: &mut Map<String, Value>, t: &TableSummary) {
    let header: Vec<Value> = t
        .header
        .iter()
        .map(|h| {
            let mut hm = Map::new();
            hm.insert("role".into(), json!(h.role));
            hm.insert("name".into(), json!(h.name));
            hm.insert("ref".into(), json!(h.r#ref));
            if let Some(k) = h.data_leaf {
                hm.insert("data_leaf".into(), json!(data_leaf_str(k)));
            }
            Value::Object(hm)
        })
        .collect();
    let rows: Vec<Value> = t
        .rows
        .iter()
        .map(|r| {
            let controls: Vec<Value> = r
                .controls
                .iter()
                .map(|c| {
                    let mut cm = Map::new();
                    cm.insert("role".into(), json!(c.role));
                    cm.insert("name".into(), json!(c.name));
                    cm.insert("ref".into(), json!(c.r#ref));
                    if c.state.disabled {
                        cm.insert("disabled".into(), json!(true));
                    }
                    if let Some(ch) = c.state.checked {
                        cm.insert("checked".into(), json!(ch == CheckedState::Checked));
                    }
                    Value::Object(cm)
                })
                .collect();
            json!({
                "text": r.text,
                "truncated": r.truncated,
                "controls": controls,
                "controls_truncated": r.controls_truncated,
            })
        })
        .collect();
    m.insert("header".into(), Value::Array(header));
    m.insert("rows".into(), Value::Array(rows));
    m.insert("truncated_rows".into(), json!(t.truncated_rows));
}

#[cfg(test)]
mod tests {
    use super::*;
    use fandhe_browser_core::NavigationResult;

    fn nav_with(url: &str, html: &str) -> NavigationState {
        let nav = NavigationState::new();
        let g = nav.begin_navigation().expect("begin");
        nav.commit_navigation(g, NavigationResult::new(url, html))
            .expect("commit");
        nav
    }

    /// 木を深さ優先で走査し、`name` が一致する最初のノードを返す。
    fn find_by_name<'a>(v: &'a Value, name: &str) -> Option<&'a Value> {
        if v["name"] == name {
            return Some(v);
        }
        v["children"]
            .as_array()?
            .iter()
            .find_map(|c| find_by_name(c, name))
    }

    fn body_json(nav: &NavigationState) -> Value {
        serde_json::from_slice(&snapshot_body(nav).expect("body")).expect("json")
    }

    #[test]
    fn aisnap6_snapshot_body_has_url_tree_truncated() {
        let nav = nav_with(
            "https://example.com/",
            "<title>Example Domain</title><h1>Example Domain</h1><a href=\"/x\">More</a>",
        );
        let v = body_json(&nav);
        assert_eq!(v["url"], "https://example.com/");
        assert_eq!(v["truncated"], false);
        assert_eq!(v["tree"]["role"], "document");
        assert_eq!(v["tree"]["name"], "Example Domain");
        assert!(
            v["tree"]
                .as_object()
                .is_some_and(|o| !o.contains_key("ref"))
        );
        let link = find_by_name(&v["tree"], "More").expect("link");
        assert_eq!(link["role"], "link");
        assert_eq!(link["name"], "More");
        assert!(link["ref"].as_str().is_some_and(|r| r.starts_with('e')));
    }

    #[test]
    fn aisnap6_state_fields_are_emitted_only_when_set() {
        let nav = nav_with(
            "https://example.com/",
            "<button disabled>Cancel</button><input type=\"checkbox\" aria-label=\"Agree\" checked><button>Ok</button>",
        );
        let v = body_json(&nav);
        let cancel = find_by_name(&v["tree"], "Cancel").expect("cancel");
        assert_eq!(cancel["disabled"], true);
        let agree = find_by_name(&v["tree"], "Agree").expect("agree");
        assert_eq!(agree["checked"], true);
        let ok = find_by_name(&v["tree"], "Ok").expect("ok");
        assert!(ok.get("disabled").is_none());
        assert!(ok.get("checked").is_none());
    }

    #[test]
    fn aisnap6_data_leaf_and_compressed_table_are_emitted() {
        let mut rows = String::new();
        for i in 0..5 {
            rows.push_str(&format!("<tr><td>item{i}</td><td>{i}00</td></tr>"));
        }
        let nav = nav_with(
            "https://example.com/t",
            &format!(
                "<table><tr><th>Name</th><th>Price</th></tr>{rows}</table><span class=\"price\">9</span>"
            ),
        );
        let text = String::from_utf8(snapshot_body(&nav).expect("body")).expect("utf8");
        assert!(text.contains("\"truncated_rows\":0"), "{text}");
        assert!(text.contains("\"header\""), "{text}");
        assert!(text.contains("item3"), "{text}");
        assert!(text.contains("\"data_leaf\":\"price_class\""), "{text}");
    }

    /// 拡充したデータ葉（引用・地の文クラス）が ref 付きで `/ai/snapshot` の JSON へ出る
    /// （`AISNAP-6`・`AISNAP-11`・TASK-15.3・Issue #101）。
    #[test]
    fn aisnap6_expanded_data_leaves_are_emitted_with_refs() {
        let nav = nav_with(
            "https://example.com/q",
            "<blockquote><p>Quoted</p></blockquote><p><q>short</q></p><div><span class=\"text\">Prose body.</span></div>",
        );
        let text = String::from_utf8(snapshot_body(&nav).expect("body")).expect("utf8");
        assert_eq!(text.matches("\"data_leaf\":\"quote\"").count(), 2, "{text}");
        assert_eq!(
            text.matches("\"data_leaf\":\"prose_class\"").count(),
            1,
            "{text}"
        );
        let v: serde_json::Value = serde_json::from_str(&text).expect("json");
        let mut found = Vec::new();
        collect_leaves(&v["tree"], &mut found);
        assert_eq!(found.len(), 3, "{text}");
        for (kind, r) in found {
            assert!(!r.is_empty(), "{kind} has empty ref: {text}");
        }
    }

    /// `data_leaf` を持つノードの (種別, ref) を文書順に集める。
    fn collect_leaves(n: &serde_json::Value, out: &mut Vec<(String, String)>) {
        if let Some(k) = n.get("data_leaf").and_then(|x| x.as_str()) {
            let r = n
                .get("ref")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            out.push((k.to_string(), r));
        }
        if let Some(c) = n.get("children").and_then(|x| x.as_array()) {
            for ch in c {
                collect_leaves(ch, out);
            }
        }
    }

    #[test]
    fn aisnap6_about_blank_is_a_normal_snapshot() {
        let nav = nav_with("https://example.com/", "<h1>x</h1>");
        let g = nav.begin_navigation().expect("begin");
        nav.clear_navigation(g).expect("clear");
        let v = body_json(&nav);
        assert_eq!(v["url"], "about:blank");
        assert_eq!(v["tree"]["role"], "document");
    }

    fn error_json(e: ApiError) -> (u16, Value) {
        let res = error_response(e);
        let v: Value = serde_json::from_slice(&res.body).expect("json");
        (res.status, v)
    }

    #[test]
    fn aisnap14_no_navigation_is_409_with_code_and_message() {
        let nav = NavigationState::new();
        assert_eq!(snapshot_body(&nav), Err(ApiError::NoNavigation));
        let res = error_response(ApiError::NoNavigation);
        assert_eq!(res.status, 409);
        let v: Value = serde_json::from_slice(&res.body).expect("json");
        assert_eq!(v["code"], "no_navigation");
        assert_eq!(v["message"], "no navigation has been performed yet");
        assert_eq!(v.as_object().expect("object").len(), 2);
    }

    #[test]
    fn aisnap14_error_bodies_have_code_and_fixed_message() {
        for (e, status, code, message) in [
            (
                ApiError::Parse,
                500,
                "parse_failed",
                "failed to parse document",
            ),
            (
                ApiError::Snapshot,
                500,
                "snapshot_failed",
                "failed to build snapshot",
            ),
            (
                ApiError::Serialize,
                500,
                "serialize_failed",
                "failed to serialize snapshot",
            ),
        ] {
            let (s, v) = error_json(e);
            assert_eq!(s, status);
            assert_eq!(v["code"], code);
            assert_eq!(v["message"], message);
        }
    }

    #[cfg(feature = "plugin-registry")]
    fn registry_with(ids: &[&str]) -> PluginRegistry {
        let r = PluginRegistry::new();
        for id in ids {
            r.register(
                crate::plugin_api::PluginManifest::from_value(
                    &json!({"id": id, "version": "1.0.0", "transport": "stdio", "tools": ["t"]}),
                )
                .expect("manifest"),
            )
            .expect("register");
        }
        r
    }

    #[cfg(feature = "plugin-registry")]
    #[test]
    fn plug2_plugins_body_is_empty_array_when_unregistered() {
        let body = plugins_body(&PluginRegistry::new());
        assert_eq!(body, b"{\"plugins\":[]}");
    }

    #[cfg(feature = "plugin-registry")]
    #[test]
    fn plug2_plugins_body_lists_manifests_in_registration_order() {
        let r = PluginRegistry::new();
        r.register(
            crate::plugin_api::PluginManifest::from_value(&json!({
                "id": "b", "version": "2.0.0", "transport": "tcp", "tools": ["x", "y"],
                "permissions": ["network.fetch"], "protocolVersion": "1"
            }))
            .expect("m"),
        )
        .expect("reg");
        r.register(
            crate::plugin_api::PluginManifest::from_value(
                &json!({"id": "a", "version": "1.0.0", "transport": "stdio", "tools": ["t"]}),
            )
            .expect("m"),
        )
        .expect("reg");
        let v: Value = serde_json::from_slice(&plugins_body(&r)).expect("json");
        assert_eq!(
            v,
            json!({"plugins": [
                {"id": "b", "version": "2.0.0", "transport": "tcp", "tools": ["x", "y"],
                 "permissions": ["network.fetch"], "protocolVersion": "1", "runtime": "unspecified", "language": "unspecified"},
                {"id": "a", "version": "1.0.0", "transport": "stdio", "tools": ["t"],
                 "permissions": [], "protocolVersion": "unspecified", "runtime": "unspecified", "language": "unspecified"},
            ]})
        );
    }

    #[cfg(feature = "plugin-registry")]
    #[test]
    fn plug2_plugins_body_round_trips_through_manifest() {
        let r = registry_with(&["p1", "p2"]);
        let v: Value = serde_json::from_slice(&plugins_body(&r)).expect("json");
        let back: Vec<_> = v["plugins"]
            .as_array()
            .expect("array")
            .iter()
            .map(|e| crate::plugin_api::PluginManifest::from_value(e).expect("manifest"))
            .collect();
        assert_eq!(back, r.list());
    }

    // --- PLUG-2・TASK-92.3 ---

    #[cfg(feature = "plugin-registry")]
    const VALID: &str = r#"{"id":"mcp-ref","version":"0.1.0","transport":"stdio","tools":["t"]}"#;

    #[cfg(feature = "plugin-registry")]
    #[test]
    fn plug2_register_plugin_accepts_valid_manifest() {
        let reg = PluginRegistry::new();
        let result = register_plugin(&reg, VALID.as_bytes()).expect("register");
        assert_eq!(result.id(), "mcp-ref");
        assert_eq!(reg.len(), 1);
        assert_eq!(reg.list()[0].id(), "mcp-ref");
    }

    #[cfg(feature = "plugin-registry")]
    #[test]
    fn plug2_register_plugin_rejects_invalid_manifests() {
        let reg = PluginRegistry::new();
        let big = vec![b' '; crate::plugin_api::MAX_MANIFEST_BYTES + 1];
        for (body, err) in [
            (&b"{"[..], ManifestError::InvalidJson),
            (
                &br#"{"id":"a","version":"1","transport":"stdio","tools":["t"],"x":1}"#[..],
                ManifestError::UnknownField,
            ),
            (&big[..], ManifestError::TooLarge),
        ] {
            assert_eq!(
                register_plugin(&reg, body),
                Err(RegisterError::Manifest(err))
            );
        }
        assert!(matches!(
            register_plugin(&reg, br#"{"id":"a"}"#),
            Err(RegisterError::Manifest(ManifestError::MissingField(_)))
        ));
        assert_eq!(reg.len(), 0);
    }

    #[cfg(feature = "plugin-registry")]
    #[test]
    fn plug2_register_plugin_rejects_duplicate_and_full() {
        let reg = PluginRegistry::new();
        register_plugin(&reg, VALID.as_bytes()).expect("first");
        assert_eq!(
            register_plugin(&reg, VALID.as_bytes()),
            Err(RegisterError::Registry(RegistryError::DuplicateId))
        );
        for i in 1..crate::plugin_api::MAX_PLUGINS {
            let b =
                format!(r#"{{"id":"p{i}","version":"0.1.0","transport":"stdio","tools":["t"]}}"#);
            register_plugin(&reg, b.as_bytes()).expect("fill");
        }
        let over = br#"{"id":"over","version":"0.1.0","transport":"stdio","tools":["t"]}"#;
        assert_eq!(
            register_plugin(&reg, over),
            Err(RegisterError::Registry(RegistryError::Full))
        );
    }

    #[cfg(feature = "plugin-registry")]
    #[test]
    fn plug2_register_error_response_maps_status_and_code() {
        for (e, status, code, message) in [
            (
                RegisterError::Manifest(ManifestError::UnknownField),
                400,
                "unknown_field",
                "manifest has an unknown field",
            ),
            (
                RegisterError::Manifest(ManifestError::TooLarge),
                400,
                "manifest_too_large",
                "manifest is too large",
            ),
            (
                RegisterError::Registry(RegistryError::DuplicateId),
                409,
                "duplicate_plugin_id",
                "plugin id is already registered",
            ),
            (
                RegisterError::Registry(RegistryError::Full),
                429,
                "plugin_registry_full",
                "plugin registry is full",
            ),
        ] {
            let res = register_error_response(e);
            assert_eq!(res.status, status);
            let v: Value = serde_json::from_slice(&res.body).expect("json");
            assert_eq!(v["code"], code);
            assert_eq!(v["message"], message);
            assert_eq!(v.as_object().expect("object").len(), 2);
        }
    }

    #[cfg(feature = "plugin-registry")]
    #[test]
    fn plug2_is_json_content_type() {
        assert!(is_json_content_type(Some("application/json")));
        assert!(is_json_content_type(Some(
            "Application/JSON; charset=utf-8"
        )));
        assert!(!is_json_content_type(Some("text/plain")));
        assert!(!is_json_content_type(Some("")));
        assert!(!is_json_content_type(None));
    }

    /// AISNAP-2・TASK-23.7: `folded_rows_omitted` は 0 のとき出さず、正のときだけ出す。
    #[test]
    fn aisnap2_node_json_emits_folded_rows_omitted_only_when_positive() {
        let mut n = Node::new("table", "");
        assert!(node_json(&n).get("folded_rows_omitted").is_none());
        n.folded_rows_omitted = 30;
        assert_eq!(node_json(&n)["folded_rows_omitted"], 30);
    }

    /// AISNAP-1・Issue #874: `name_source` は placeholder 由来のときだけ出す。
    #[test]
    fn aisnap1_node_json_emits_name_source_only_for_placeholder() {
        use crate::snapshot::NameSource;
        let n = Node::new("textbox", "search").with_name_source(NameSource::Placeholder);
        assert_eq!(node_json(&n)["name_source"], "placeholder");
        for s in [
            NameSource::Label,
            NameSource::AriaLabel,
            NameSource::Content,
        ] {
            let n = Node::new("textbox", "search").with_name_source(s);
            assert!(node_json(&n).get("name_source").is_none(), "{s:?}");
        }
    }
}
