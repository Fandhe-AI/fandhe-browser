//! MCP サーバーのハンドラ実装（TASK-94.2・TASK-94.3・PLUG-3・MS-9。操作のツールは TASK-132・PLUG-11・MS-11）。
//!
//! `main.rs` が stdio トランスポート上でこのハンドラを起動する。initialize に応答し、
//! `navigate` ツール（TASK-94.3）を公開する。navigate はホストの `POST /ai/navigate`
//! （AISNAP-16。いまのホストは操作モードだけを受け、`interactive` が偽の要求は 501。REPAIR-3）を
//! `host.rs` 経由で呼び、失敗は必ず `isError` で返す（成功を装わない）。
//! `snapshot` ツール（TASK-94.4・PLUG-4）はホストの `GET /ai/snapshot` の簡約スナップショットを
//! text コンテンツ 1 件で返す（`structuredContent` との二重出力でトークンを増やさない）。
//! `click`・`fill` ツール（TASK-132・PLUG-11）はホストの `POST /ai/act` を呼び、`navigate` の `interactive` 引数で
//! 入った操作モードのページを操作する。`wait_for` ツール（同）はホストの `POST /ai/wait` で、セレクタに一致する要素か
//! テキストが現れるまで待つ（読み込みの完了は待たない。#1653）。撮影のツールは持たない（AI 向けの撮影は 2026-11-28 のオーナー判断で
//! 止めた。#1624）。
//! 起動時のホストへの自己申告は `register.rs` が担う（TASK-94.5・PLUG-3）。

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, Implementation, ProtocolVersion, ServerCapabilities, ServerConfig,
};
use rmcp::serde::Deserialize;
use rmcp::serde_json::json;
use rmcp::{ServerHandler, schemars, tool, tool_handler, tool_router};

use crate::act::{self, ActOutcome, Action};
use crate::host;
use crate::navigate::{self, NavigateOutcome};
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
    /// 真なら、この世代の間、文字を打つ欄の値を snapshot に出さない（パスワード等。ボタンの表示名・チェックの状態・
    /// 選ばれた項目は出す。入力した文字列と照合が当たればボタンの表示名は出さない）。
    #[serde(default)]
    sensitive: bool,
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

/// click・fill の引数の検証失敗。ホストの `/ai/act` が同じ入力に返す `invalid_params` を code に入れ、本体と同じ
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

/// click・fill の共通処理。対象の検証 → `POST /ai/act` → 応答の解釈。入力の値は結果・エラーに出さない。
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
    use rmcp::serde_json::{self, json};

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
    /// click（generation 必須）・fill（generation・text 必須）・wait_for（generation・timeout_ms 必須）。
    #[test]
    fn plug3_tool_list_has_navigate_snapshot_click_fill_wait_for() {
        let router = FandheBrowserMcp::tool_router();
        let tools = serde_json::to_value(router.list_all()).expect("serialize");
        let find = |name: &str| {
            tools
                .as_array()
                .and_then(|a| a.iter().find(|t| t["name"] == name))
                .cloned()
        };
        assert_eq!(tools.as_array().map(Vec::len), Some(5));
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
        assert_eq!(required("wait_for"), ["generation", "timeout_ms"]);
    }

    /// PLUG-3 / TASK-94.2: 採用するプロトコル版は 2025-11-25 に固定されている。
    #[test]
    fn plug3_protocol_version_is_pinned() {
        assert_eq!(SERVER_PROTOCOL_VERSION.as_str(), "2025-11-25");
    }
}
