//! MCP サーバーのハンドラ実装（TASK-94.2・TASK-94.3・PLUG-3・MS-9。操作のツールは TASK-132・PLUG-11・MS-11）。
//!
//! `main.rs` が stdio トランスポート上でこのハンドラを起動する。initialize に応答し、
//! `navigate` ツール（TASK-94.3）を公開する。navigate はホストの `POST /ai/navigate`
//! （AISNAP-16。いまのホストは操作モードだけを受け、`interactive` が偽の要求は 501。REPAIR-3）を
//! `host.rs` 経由で呼び、失敗は必ず `isError` で返す（成功を装わない）。
//! `snapshot` ツール（TASK-94.4・PLUG-4）はホストの `GET /ai/snapshot` の簡約スナップショットを
//! text コンテンツ 1 件で返す（`structuredContent` との二重出力でトークンを増やさない）。
//! `click`・`fill` ツール（TASK-132・PLUG-11）はホストの `POST /ai/act` を呼び、`navigate` の `interactive` 引数で
//! 入った操作モードのページを操作する。`select`・`press` ツール（同・AISNAP-17）も同じ口で、選択肢の
//! 選択とキー入力を送る。`wait_for` ツール（同）はホストの `POST /ai/wait` で、セレクタに一致する要素かテキストが
//! 現れるまで待つ（読み込みの完了は待たない。#1653）。`screenshot` ツール（AISNAP-19・RENDER-9・TASK-134）はホストの
//! `POST /ai/screenshot` で今の静的モードの文書を撮り、PNG を image コンテンツで返す（撮れるかはホストが決める）。
//! 起動時のホストへの自己申告は `register.rs` が担う（TASK-94.5・PLUG-3）。

use rmcp::handler::server::common::schema_for_input;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, Implementation, JsonObject, ProtocolVersion, ServerCapabilities,
    ServerConfig,
};
use rmcp::serde::Deserialize;
use rmcp::serde_json::json;
use rmcp::{ServerHandler, schemars, tool, tool_handler, tool_router};

use crate::act::{self, ActOutcome, Action};
use crate::host;
use crate::navigate::{self, NavigateOutcome};
use crate::screenshot::{self, ScreenshotOutcome};
use crate::snapshot::{self, SnapshotOutcome};
use crate::wait::{self, WaitOutcome};

/// サーバーが採用する MCP プロトコル版。stdio は initialize ハンドシェイクを使うため、
/// それを持つ 2025-11-25 に固定する（`LATEST` は将来 initialize を廃した版へ進み得る）。
/// `register.rs` の自己申告（TASK-94.5）も同じ定数を参照する。
pub(crate) const SERVER_PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion::V_2025_11_25;

/// fandhe-browser の MCP 参照プラグイン本体。状態を持たない。
pub(crate) struct FandheBrowserMcp;

/// navigate ツールの入力。
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(crate = "rmcp::serde")]
#[schemars(crate = "rmcp::schemars")]
pub(crate) struct NavigateParams {
    /// 遷移先 URL（http / https / about:blank）。
    url: String,
    /// 真なら操作モード（Servo ホストのページ）で開く。click・fill はこのページに対して使う。
    #[serde(default)]
    interactive: bool,
}

/// click ツールの入力。
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(crate = "rmcp::serde")]
#[schemars(crate = "rmcp::schemars")]
pub(crate) struct ClickParams {
    /// snapshot の要素の ref（selector と排他）。
    #[serde(rename = "ref")]
    r#ref: Option<String>,
    /// CSS セレクタ（ref と排他）。
    selector: Option<String>,
    /// ref・selector を得た snapshot（または navigate）の generation。
    generation: u64,
}

/// fill ツールの入力。
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(crate = "rmcp::serde")]
#[schemars(crate = "rmcp::schemars")]
pub(crate) struct FillParams {
    /// snapshot の要素の ref（selector と排他）。
    #[serde(rename = "ref")]
    r#ref: Option<String>,
    /// CSS セレクタ（ref と排他）。
    selector: Option<String>,
    /// ref・selector を得た snapshot（または navigate）の generation。
    generation: u64,
    /// 入力する文字列。
    text: String,
    /// 真なら、この世代の間すべての入力欄の値を snapshot に出さない（パスワード等）。
    #[serde(default)]
    sensitive: bool,
}

/// select ツールの入力（PLUG-11・AISNAP-17・TASK-132）。知らない引数は [`act::parse_arguments`] が断る。
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(crate = "rmcp::serde", deny_unknown_fields)]
#[schemars(crate = "rmcp::schemars")]
pub(crate) struct SelectParams {
    /// snapshot の要素の ref（selector と排他）。
    #[serde(rename = "ref")]
    r#ref: Option<String>,
    /// CSS セレクタ（ref と排他）。
    selector: Option<String>,
    /// ref・selector を得た snapshot（または navigate）の generation。
    generation: u64,
    /// 選ぶ option の value（1〜32 件・各 512 バイトまで。2 件以上は複数選択の欄だけ）。
    values: Vec<String>,
}

/// press ツールの入力（PLUG-11・AISNAP-17・TASK-132）。知らない引数は [`act::parse_arguments`] が断る。
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(crate = "rmcp::serde", deny_unknown_fields)]
#[schemars(crate = "rmcp::schemars")]
pub(crate) struct PressParams {
    /// snapshot の要素の ref（selector と排他）。
    #[serde(rename = "ref")]
    r#ref: Option<String>,
    /// CSS セレクタ（ref と排他）。
    selector: Option<String>,
    /// ref・selector を得た snapshot（または navigate）の generation。
    generation: u64,
    /// キー名（Enter など）か 1 文字。1〜32 バイト。許すキー名の一覧はホストが検査する。
    key: String,
}

/// wait_for ツールの入力。
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(crate = "rmcp::serde")]
#[schemars(crate = "rmcp::schemars")]
pub(crate) struct WaitForParams {
    /// この CSS セレクタに一致する要素が現れるまで待つ（text と排他）。
    selector: Option<String>,
    /// このテキストがページの本文に現れるまで待つ（大文字小文字・空白を区別する部分一致。selector と排他）。
    text: Option<String>,
    /// snapshot（または navigate）の generation。
    generation: u64,
    /// 待つ上限（ミリ秒。1〜60000）。
    timeout_ms: u64,
}

/// screenshot ツールの入力（`AISNAP-19`・`RENDER-9`・TASK-134・MS-12）。宛先・URL は受けない（撮るのはホストの今の文書だけ）。
///
/// 知らない引数（範囲・要素・画面サイズなど）は無視せず `invalid_params` のツールのエラーで断る（`PLUG-11`。
/// ホストの `POST /ai/screenshot` の 400 と同じ扱い）。`deny_unknown_fields` は rmcp が JSON-RPC のエラーにして
/// AI が読める結果にならないため、残りを `unknown` に集めてハンドラで断る。
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(crate = "rmcp::serde")]
#[schemars(crate = "rmcp::schemars", deny_unknown_fields)]
pub(crate) struct ScreenshotParams {
    /// 真ならページ全体、偽（既定）なら表示範囲を撮る。
    #[serde(default)]
    full_page: bool,
    /// 宣言していない引数。空でなければ撮らずに断る。
    #[serde(flatten)]
    #[schemars(skip)]
    unknown: rmcp::serde_json::Map<String, rmcp::serde_json::Value>,
}

fn error_result(message: &str, extra: rmcp::serde_json::Value) -> CallToolResult {
    let mut v = json!({ "ok": false, "error": message });
    if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
        o.extend(e.clone());
    }
    CallToolResult::structured_error(v)
}

#[tool_router]
impl FandheBrowserMcp {
    /// ホストへページ遷移を依頼する。検証失敗・接続失敗・ホストの失敗応答は `isError`。
    #[tool(description = "Navigate the browser to a URL (http, https or about:blank).")]
    async fn navigate(&self, Parameters(params): Parameters<NavigateParams>) -> CallToolResult {
        let url = match navigate::validate_url(&params.url) {
            Ok(u) => u,
            Err(e) => return error_result(&e.to_string(), json!({})),
        };
        let addr = match host::resolve_from_env() {
            Ok(a) => a,
            Err(e) => return error_result(&e.to_string(), json!({})),
        };
        let body = navigate::request_body(url, params.interactive);
        let resp = match post_host(addr, "/ai/navigate", body, host::DEFAULT_TOTAL_TIMEOUT).await {
            Ok(r) => r,
            Err(e) => return e,
        };
        match navigate::interpret(resp.status, &resp.body) {
            NavigateOutcome::Success {
                url,
                generation,
                mode,
            } => {
                let mut v = json!({
                    "ok": true,
                    "url": url.unwrap_or_else(|| params.url.clone()),
                });
                if let Some(o) = v.as_object_mut() {
                    if let Some(g) = generation {
                        o.insert("generation".into(), json!(g));
                    }
                    if let Some(m) = mode {
                        o.insert("mode".into(), json!(m));
                    }
                }
                CallToolResult::structured(v)
            }
            NavigateOutcome::Failure { status, code } => error_result(
                "host rejected navigation",
                json!({ "status": status, "code": code }),
            ),
        }
    }

    /// ホストの簡約スナップショットを取得する。失敗・不完全な応答はすべて `isError`。
    #[tool(
        description = "Return the simplified accessibility snapshot of the most recently navigated page."
    )]
    async fn snapshot(&self) -> CallToolResult {
        let addr = match host::resolve_from_env() {
            Ok(a) => a,
            Err(e) => return error_result(&e.to_string(), json!({})),
        };
        let Some(permit) = host::try_acquire() else {
            return error_result("too many concurrent host requests", json!({}));
        };
        // 枠は blocking クロージャが終わるまで保持する（呼び出しが取り消されても解放しない）。
        // 最大 4 MiB の JSON 解析・再直列化も同じクロージャで行い、current_thread ランタイムを塞がない。
        let res = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let resp = host::get(
                addr,
                snapshot::SNAPSHOT_PATH,
                snapshot::MAX_SNAPSHOT_RESPONSE_BYTES,
            )?;
            Ok::<_, host::HostError>(snapshot::interpret(resp.status, &resp.body))
        })
        .await;
        let outcome = match res {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => return error_result(&e.to_string(), json!({})),
            Err(_) => return error_result("snapshot task failed", json!({})),
        };
        match outcome {
            SnapshotOutcome::Success { text } => {
                CallToolResult::success(vec![ContentBlock::text(text)])
            }
            SnapshotOutcome::Failure { status, code } => error_result(
                "host rejected snapshot",
                json!({ "status": status, "code": code }),
            ),
        }
    }

    /// 今の静的モードの文書を撮る（`AISNAP-19`・`RENDER-9`・TASK-134・MS-12）。撮れるかはホストが決め、ここで緩めない。
    #[tool(
        description = "Capture a PNG screenshot of the current page loaded in static mode (navigate without interactive). Set full_page to capture the whole page instead of the viewport. Password and other sensitive input fields are drawn empty. Pages that may still show redacted content (sensitive textarea or select fields, embedded documents) and pages opened with interactive: true are refused."
    )]
    async fn screenshot(&self, Parameters(p): Parameters<ScreenshotParams>) -> CallToolResult {
        // 引数名・値は untrusted のため返さない。ホストへは接続しない。
        if !p.unknown.is_empty() {
            return error_result("unknown argument", json!({ "code": "invalid_params" }));
        }
        let addr = match host::resolve_from_env() {
            Ok(a) => a,
            Err(e) => return error_result(&e.to_string(), json!({})),
        };
        let Some(permit) = host::try_acquire() else {
            return error_result("too many concurrent host requests", json!({}));
        };
        let body = screenshot::request_body(p.full_page);
        // 枠は blocking クロージャが終わるまで保持する。最大 4 MiB の base64 の検査も同じクロージャで行う。
        let res = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            match host::post_json_limited(
                addr,
                screenshot::SCREENSHOT_PATH,
                &body,
                screenshot::MAX_SCREENSHOT_RESPONSE_BYTES,
            ) {
                Ok(resp) => Ok(screenshot::interpret(resp.status, &resp.body)),
                // 読み取り上限で打ち切った応答は、状態コードによらず画像の上限超えとして返す。
                Err(host::HostError::ResponseTooLarge) => Ok(ScreenshotOutcome::TooLarge),
                Err(e) => Err(e),
            }
        })
        .await;
        match res {
            Ok(Ok(o)) => screenshot_result(o),
            Ok(Err(e)) => error_result(&e.to_string(), json!({})),
            Err(_) => error_result("screenshot task failed", json!({})),
        }
    }

    /// 操作モードのページの要素をクリックする。検証失敗・接続失敗・ホストの失敗応答は `isError`。
    #[tool(
        description = "Click an element on a page opened with navigate(interactive: true). Pass exactly one of ref (from snapshot) or selector, and the generation from the same snapshot or navigate."
    )]
    async fn click(&self, Parameters(p): Parameters<ClickParams>) -> CallToolResult {
        act_on_host(
            p.r#ref.as_deref(),
            p.selector.as_deref(),
            p.generation,
            Action::Click,
        )
        .await
    }

    /// 操作モードのページの入力欄へ文字列を入れる。文字列は結果・エラーに出さない。
    #[tool(
        description = "Fill a text field on a page opened with navigate(interactive: true). Pass exactly one of ref (from snapshot) or selector, and the generation from the same snapshot or navigate. Set sensitive for passwords and other secrets."
    )]
    async fn fill(&self, Parameters(p): Parameters<FillParams>) -> CallToolResult {
        let text = match act::validate_text(&p.text) {
            Ok(t) => t,
            Err(e) => return invalid_params(&e),
        };
        act_on_host(
            p.r#ref.as_deref(),
            p.selector.as_deref(),
            p.generation,
            Action::Fill {
                text,
                sensitive: p.sensitive,
            },
        )
        .await
    }

    /// 操作モードのページのプルダウンで選択肢を選ぶ（PLUG-11・AISNAP-17・TASK-132）。値は結果・エラーに出さない。
    #[tool(
        description = "Select options of a <select> element on a page opened with navigate(interactive: true). Pass exactly one of ref (from snapshot) or selector, the generation from the same snapshot or navigate, and values (the value attributes of the options to select).",
        input_schema = input_schema::<SelectParams>()
    )]
    async fn select(&self, arguments: JsonObject) -> CallToolResult {
        let p: SelectParams = match act::parse_arguments(arguments) {
            Ok(p) => p,
            Err(e) => return invalid_params(&e),
        };
        let values = match act::validate_values(&p.values) {
            Ok(v) => v,
            Err(e) => return invalid_params(&e),
        };
        act_on_host(
            p.r#ref.as_deref(),
            p.selector.as_deref(),
            p.generation,
            Action::Select { values },
        )
        .await
    }

    /// 操作モードのページの要素へキーを送る（PLUG-11・AISNAP-17・TASK-132）。キーは結果・エラーに出さない。
    #[tool(
        description = "Press a key on an element of a page opened with navigate(interactive: true), for example Enter to submit a search field. Pass exactly one of ref (from snapshot) or selector, the generation from the same snapshot or navigate, and key (1-32 bytes: a key name such as Enter, or a single character; the host checks the list of allowed key names). If navigated is true, call snapshot to read the new page.",
        input_schema = input_schema::<PressParams>()
    )]
    async fn press(&self, arguments: JsonObject) -> CallToolResult {
        let p: PressParams = match act::parse_arguments(arguments) {
            Ok(p) => p,
            Err(e) => return invalid_params(&e),
        };
        let key = match act::validate_key(&p.key) {
            Ok(k) => k,
            Err(e) => return invalid_params(&e),
        };
        act_on_host(
            p.r#ref.as_deref(),
            p.selector.as_deref(),
            p.generation,
            Action::Press { key },
        )
        .await
    }

    /// 操作モードのページで、要素かテキストが現れるまで待つ。条件の文字列は結果・エラーに出さない。
    #[tool(
        description = "Wait on a page opened with navigate(interactive: true) until an element matching selector, or the given text, appears. Pass exactly one of selector or text, the generation from snapshot or navigate, and timeout_ms (1-60000). Does not wait for page load completion."
    )]
    async fn wait_for(&self, Parameters(p): Parameters<WaitForParams>) -> CallToolResult {
        let checked = wait::validate_condition(p.selector.as_deref(), p.text.as_deref())
            .and_then(|c| Ok((c, wait::validate_timeout(p.timeout_ms)?)));
        let (condition, timeout_ms) = match checked {
            Ok(v) => v,
            Err(e) => return error_result(&e.to_string(), json!({ "code": "invalid_params" })),
        };
        let addr = match host::resolve_from_env() {
            Ok(a) => a,
            Err(e) => return error_result(&e.to_string(), json!({})),
        };
        let body = wait::request_body(&condition, p.generation, timeout_ms);
        let timeout = wait::request_timeout(timeout_ms);
        let resp = match post_host(addr, "/ai/wait", body, timeout).await {
            Ok(r) => r,
            Err(e) => return e,
        };
        match wait::interpret(resp.status, &resp.body) {
            WaitOutcome::Success { generation } => {
                CallToolResult::structured(json!({ "ok": true, "generation": generation }))
            }
            WaitOutcome::Failure { status, code } => error_result(
                "host rejected wait",
                json!({ "status": status, "code": code }),
            ),
        }
    }
}

/// screenshot の解釈結果をツールの結果へ写す（`AISNAP-19`・`RENDER-9`・TASK-134・MS-12）。
///
/// - 成功: text（`{"ok","generation","width","height"}`）と image（`image/png`）の 2 件
/// - 409 `redacted`: 伏せる内容を写しうるため撮れない、と分かる文言で `isError`
/// - 上限超え: code `image_too_large` の `isError`。ほかの失敗は status と code を落とさず `isError`
fn screenshot_result(outcome: ScreenshotOutcome) -> CallToolResult {
    match outcome {
        ScreenshotOutcome::Success {
            generation,
            data,
            width,
            height,
        } => CallToolResult::success(vec![
            ContentBlock::text(
                json!({ "ok": true, "generation": generation, "width": width, "height": height })
                    .to_string(),
            ),
            ContentBlock::image(data, "image/png"),
        ]),
        ScreenshotOutcome::TooLarge => error_result(
            "screenshot exceeds the size limit (about 4 MiB of base64, 16384 px per side)",
            json!({ "code": "image_too_large" }),
        ),
        ScreenshotOutcome::Failure { status, code } => {
            let message = match code.as_deref() {
                Some("redacted") => "page cannot be captured because it may show redacted content",
                _ => "host rejected screenshot",
            };
            error_result(message, json!({ "status": status, "code": code }))
        }
    }
}

/// 引数を自前で読むツール（select・press）の入力スキーマ。型 `T` はコンパイル時に決まり外部入力は通らないため、
/// 失敗は実装の誤りとして panic する（rmcp の `#[tool]` が `Parameters<T>` に対して生成するコードと同じ）。
/// 使う型すべてで生成が成功することは `plug11_self_parsed_tools_generate_input_schema` で固定する。
fn input_schema<T: schemars::JsonSchema + std::any::Any>() -> std::sync::Arc<JsonObject> {
    schema_for_input::<T>().unwrap_or_else(|e| panic!("invalid input schema: {e}"))
}

/// click・fill・select・press の引数の検証失敗。ホストの `/ai/act` が同じ入力に返す `invalid_params` を code に入れ、本体と同じ
/// 失敗の表にそろえる（TASK-130 のレビュー記録「TASK-131・TASK-132 へ進める条件」）。
fn invalid_params(e: &act::ActParamError) -> CallToolResult {
    error_result(&e.to_string(), json!({ "code": "invalid_params" }))
}

/// 検証済みの本文をホストへ POST する。接続先の解決・同時実行枠・ブロッキング I/O の退避をまとめ、失敗は `isError`。
async fn post_host(
    addr: std::net::SocketAddr,
    path: &'static str,
    body: Vec<u8>,
    timeout: std::time::Duration,
) -> Result<host::HostResponse, CallToolResult> {
    let Some(permit) = host::try_acquire() else {
        return Err(error_result("too many concurrent host requests", json!({})));
    };
    // main は current_thread ランタイムのため、ブロッキング I/O は専用スレッドへ逃がす。
    // 枠は blocking クロージャが終わるまで保持する（呼び出しが取り消されても解放しない）。
    let res = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        host::post_json(addr, path, &body, timeout)
    })
    .await;
    match res {
        Ok(Ok(r)) => Ok(r),
        Ok(Err(e)) => Err(error_result(&e.to_string(), json!({}))),
        Err(_) => Err(error_result("host task failed", json!({}))),
    }
}

/// click・fill・select・press の共通処理。対象の検証 → `POST /ai/act` → 応答の解釈。入力の値は結果・エラーに出さない。
async fn act_on_host(
    r#ref: Option<&str>,
    selector: Option<&str>,
    generation: u64,
    action: Action<'_>,
) -> CallToolResult {
    let target = match act::validate_target(r#ref, selector) {
        Ok(t) => t,
        Err(e) => return invalid_params(&e),
    };
    let addr = match host::resolve_from_env() {
        Ok(a) => a,
        Err(e) => return error_result(&e.to_string(), json!({})),
    };
    let body = act::request_body(&target, generation, &action);
    let resp = match post_host(addr, "/ai/act", body, host::DEFAULT_TOTAL_TIMEOUT).await {
        Ok(r) => r,
        Err(e) => return e,
    };
    match act::interpret(resp.status, &resp.body) {
        ActOutcome::Success {
            generation,
            navigated,
        } => CallToolResult::structured(json!({
            "ok": true,
            "generation": generation,
            "navigated": navigated,
        })),
        ActOutcome::Failure { status, code } => error_result(
            "host rejected action",
            json!({ "status": status, "code": code }),
        ),
    }
}

#[tool_handler]
impl ServerHandler for FandheBrowserMcp {
    /// initialize 要求への応答内容を返す。サーバー名・版は自 crate の値を使う。
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION"),
            ))
            .with_protocol_version(SERVER_PROTOCOL_VERSION)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::serde_json::{self, Value, json};

    /// PLUG-3 / TASK-94.2: get_info は tools capabilities・自 crate の serverInfo・固定プロトコル版を返す。
    #[test]
    fn plug3_get_info_returns_tools_capability_and_server_info() {
        let info = serde_json::to_value(FandheBrowserMcp.get_info()).expect("serialize");
        assert_eq!(info["capabilities"], json!({"tools":{}}));
        assert_eq!(info["serverInfo"]["name"], "fandhe-browser-mcp");
        assert_eq!(info["serverInfo"]["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(info["protocolVersion"], "2025-11-25");
    }

    /// PLUG-3 / PLUG-11 / TASK-94.3 / TASK-94.4 / TASK-132: ツール一覧は navigate（url 必須）・snapshot（必須引数なし）・
    /// click（generation 必須）・fill（generation・text 必須）・select（generation・values 必須）・
    /// press（generation・key 必須）・wait_for（generation・timeout_ms 必須）。
    #[test]
    fn plug3_tool_list_has_every_tool_with_required_arguments() {
        let router = FandheBrowserMcp::tool_router();
        let tools = serde_json::to_value(router.list_all()).expect("serialize");
        let find = |name: &str| {
            tools
                .as_array()
                .and_then(|a| a.iter().find(|t| t["name"] == name))
                .cloned()
        };
        assert_eq!(tools.as_array().map(Vec::len), Some(8));
        // 起動時の自己申告（TASK-94.5）で申告するツール名と公開ツールが一致すること。
        let mut names: Vec<&str> = tools
            .as_array()
            .map(|a| a.iter().filter_map(|t| t["name"].as_str()).collect())
            .unwrap_or_default();
        names.sort_unstable();
        assert_eq!(names, crate::register::DECLARED_TOOLS.to_vec());
        let nav = find("navigate").expect("navigate");
        assert_eq!(nav["inputSchema"]["required"], json!(["url"]));
        let snap = find("snapshot").expect("snapshot");
        assert_eq!(snap["inputSchema"]["type"], "object");
        assert!(snap["inputSchema"].get("required").is_none());
        let click = find("click").expect("click");
        assert_eq!(click["inputSchema"]["required"], json!(["generation"]));
        let required = |name: &str| {
            let mut r: Vec<String> = find(name).expect(name)["inputSchema"]["required"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            r.sort_unstable();
            r
        };
        assert_eq!(required("fill"), ["generation", "text"]);
        assert_eq!(required("select"), ["generation", "values"]);
        assert_eq!(required("press"), ["generation", "key"]);
        for name in ["select", "press"] {
            let schema = &find(name).expect(name)["inputSchema"];
            assert_eq!(schema["additionalProperties"], false, "{name}");
        }
        assert_eq!(required("wait_for"), ["generation", "timeout_ms"]);
        // screenshot は full_page だけを受ける（宛先・URL の引数を持たない。AISNAP-19・TASK-134）。
        let shot = find("screenshot").expect("screenshot");
        assert!(shot["inputSchema"].get("required").is_none());
        let props: Vec<&String> = shot["inputSchema"]["properties"]
            .as_object()
            .map(|o| o.keys().collect())
            .unwrap_or_default();
        assert_eq!(props, ["full_page"]);
    }

    /// PLUG-11 / AISNAP-17 / TASK-132: `input_schema` に渡す型はどれもスキーマを生成でき、panic の経路に入らない。
    #[test]
    fn plug11_self_parsed_tools_generate_input_schema() {
        assert!(schema_for_input::<SelectParams>().is_ok());
        assert!(schema_for_input::<PressParams>().is_ok());
    }

    /// AISNAP-19 / RENDER-9 / TASK-134: 撮れた結果は幅・高さの text と PNG の image。
    #[test]
    fn aisnap19_screenshot_result_success_has_size_and_image() {
        let data = crate::screenshot::tests::png_b64(800, 600);
        let r = serde_json::to_value(screenshot_result(screenshot::interpret(
            200,
            json!({ "ok": true, "generation": 3, "data": data })
                .to_string()
                .as_bytes(),
        )))
        .expect("serialize");
        assert_ne!(r["isError"], true);
        let text: Value =
            serde_json::from_str(r["content"][0]["text"].as_str().expect("text")).expect("json");
        assert_eq!(
            text,
            json!({ "ok": true, "generation": 3, "width": 800, "height": 600 })
        );
        assert_eq!(r["content"][1]["type"], "image");
        assert_eq!(r["content"][1]["mimeType"], "image/png");
        assert_eq!(r["content"][1]["data"], data.as_str());
    }

    /// AISNAP-19 / TASK-134: 409 redacted は理由の分かる isError。ホストの自由文は流さない。
    #[test]
    fn aisnap19_screenshot_result_redacted_explains_refusal() {
        let body = br#"{"code":"redacted","message":"SECRET"}"#;
        let r = serde_json::to_value(screenshot_result(screenshot::interpret(409, body)))
            .expect("serialize");
        assert_eq!(r["isError"], true);
        assert_eq!(
            r["structuredContent"],
            json!({
                "ok": false,
                "error": "page cannot be captured because it may show redacted content",
                "status": 409,
                "code": "redacted",
            })
        );
        assert!(!r.to_string().contains("SECRET"));
        let other = serde_json::to_value(screenshot_result(screenshot::interpret(
            409,
            br#"{"code":"no_navigation"}"#,
        )))
        .expect("serialize");
        assert_eq!(
            other["structuredContent"],
            json!({ "ok": false, "error": "host rejected screenshot", "status": 409, "code": "no_navigation" })
        );
        let large = serde_json::to_value(screenshot_result(ScreenshotOutcome::TooLarge))
            .expect("serialize");
        assert_eq!(large["isError"], true);
        assert_eq!(large["structuredContent"]["code"], "image_too_large");
    }

    /// PLUG-11 / AISNAP-19 / RENDER-9: 知らない引数は unknown に集まり、スキーマは full_page だけで追加の引数を許さない。
    #[test]
    fn plug11_screenshot_params_collect_unknown_and_schema_denies_them() {
        let p: ScreenshotParams =
            serde_json::from_value(json!({"full_page": true, "selector": "p"})).expect("parse");
        assert!(p.full_page);
        assert_eq!(p.unknown.keys().collect::<Vec<_>>(), ["selector"]);
        let p: ScreenshotParams = serde_json::from_value(json!({})).expect("parse");
        assert!(!p.full_page);
        assert!(p.unknown.is_empty());

        let tools = serde_json::to_value(FandheBrowserMcp::tool_router().list_all()).expect("ser");
        let shot = tools
            .as_array()
            .and_then(|a| a.iter().find(|t| t["name"] == "screenshot"))
            .expect("screenshot");
        let props: Vec<&String> = shot["inputSchema"]["properties"]
            .as_object()
            .expect("properties")
            .keys()
            .collect();
        assert_eq!(props, ["full_page"]);
        assert_eq!(shot["inputSchema"]["additionalProperties"], false);
    }

    /// PLUG-3 / TASK-94.2: 採用するプロトコル版は 2025-11-25 に固定されている。
    #[test]
    fn plug3_protocol_version_is_pinned() {
        assert_eq!(SERVER_PROTOCOL_VERSION.as_str(), "2025-11-25");
    }
}
