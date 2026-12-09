//! `POST /ai/navigate` の本体（TASK-127・`AISNAP-16`・`AISNAP-21`）。
//!
//! HTTP の受け口（Host・Origin・Content-Type の検査と応答）は [`crate::api`]。本モジュールは本文の検査（[`parse`]）と、
//! 2 つのモードの読み込みを行う。
//!
//! - 静的モード（`mode` の省略・`static`）: [`navigate_static_mode`]。取得・ページ JS の処理・確定は core の
//!   [`navigate_static`]（cdp の `Page.navigate` と同じ経路）。async で、サーバーの tokio ランタイムの上で待つ
//!   （`Fetcher` は tokio 前提で ai は tokio に依存しないため専用スレッドへは移さない）。操作モードのホストの
//!   停止は core が別のスレッドで行い、待たない
//! - 操作モード（`mode: "interactive"`）: [`navigate_interactive`]。core の [`AppState::load_interactive`] → 検査 →
//!   [`AppState::commit_interactive`]。ブロッキングするため、呼び出し元はスレッドへ移して呼ぶ（[`fandhe_browser_core::blocking`]）
//!
//! 操作モード（TASK-127）は、設定（`[rendering] interactive`。`AISNAP-16`・`AISNAP-21`・TASK-131・MS-11）で許されていて、ホストの実際の
//! 隔離状態が `Isolated` で、内部アドレスを許さない設定のときだけ始める。満たさなければ `interactive_unavailable` で、静的
//! モードへ黙って落とさない。ホストが主フレームの `navigator.webdriver` の確認で断った場合（SEC-5）も `interactive_unavailable`
//! （409）で、message で区別する。描画ホストが未設定（描画層が無効）なら、設定で許されていても 409 `rendering_disabled`。
//! 既知の制約（TASK-130）: セッション付きの CDP の `DOM.*` は target ごとのナビゲーション状態を読むため、`/ai/navigate` の
//! 結果は見えない（target の前のページが返る）。CDP がこの結果を読むのはセッション無しの経路だけ。

use std::fmt;

use fandhe_browser_core::interactive::{MAX_INTERACTIVE_URL_BYTES, build_interactive_document};
use fandhe_browser_core::render::{PageRef, RenderError};
use fandhe_browser_core::state::PageMode;
use fandhe_browser_core::static_navigation::{StaticNavFailure, navigate_static};
use fandhe_browser_core::{
    AppState, InteractiveLoadError, NavigationGeneration, StateError, check_network_target_url,
};
use serde_json::Value;

use crate::interactive::SyncTracker;
use crate::plugin_api::AiState;

/// 本文の上限（バイト）。URL の上限（2048）に余裕を足したもの。
pub const MAX_NAVIGATE_BODY_BYTES: usize = 8 * 1024;

/// 読み込みの成功結果（`AISNAP-16`「結果（最終 URL・状態・モード）を返す」）。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct NavigateOk {
    url: String,
    generation: NavigationGeneration,
    mode: PageMode,
}

impl NavigateOk {
    /// 最終 URL（読み込みと同時に取った DOM の URL。保存する文書・`/ai/snapshot` と同じ）。
    pub fn url(&self) -> &str {
        &self.url
    }
    /// ナビゲーション世代（`/ai/snapshot` の `generation` と同じ値）。
    pub fn generation(&self) -> NavigationGeneration {
        self.generation
    }
    /// 読み込んだモード。
    pub fn mode(&self) -> PageMode {
        self.mode
    }
}

/// `POST /ai/navigate` の失敗（`AISNAP-16`・`AISNAP-21`）。[`Self::status_and_code`] が HTTP へ写す。
/// `Display` は固定の英文で、URL などの入力値を含めない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum NavigateError {
    /// 本文が JSON でない・未知のキー・型の違い・URL の不正（scheme・内部アドレス・長さ）。
    InvalidParams,
    /// 操作モードを始められない（設定で許されていない・隔離が成立しない・内部アドレスを許す設定・
    /// ホストが未対応）。
    Unavailable,
    /// ページが操作モードの条件を満たさない（主フレームの `navigator.webdriver` が `true` でない。SEC-5）。
    PageUnsupported,
    /// 読み込みの途中で新しい navigate が始まった。
    Stale,
    /// 描画層が無効。
    RenderingDisabled,
    /// 読み込みの直後にホストが失われた。
    SessionLost,
    /// 読み込み・DOM の取得・検査に失敗した。
    LoadFailed,
    /// 静的モードの取得・確定に失敗した（取得の失敗・確定 URL の長さ超過・評価コンテキストの上限。#1630）。
    FetchFailed,
    /// 静的モードの取得器を作れなかった（起動時の `Fetcher::new` の失敗）。
    Internal,
}

impl NavigateError {
    /// HTTP ステータスとエラーコード。
    pub fn status_and_code(self) -> (u16, &'static str) {
        match self {
            Self::InvalidParams => (400, "invalid_params"),
            Self::Unavailable | Self::PageUnsupported => (409, "interactive_unavailable"),
            Self::Stale => (409, "stale"),
            Self::RenderingDisabled => (409, "rendering_disabled"),
            Self::SessionLost => (409, "session_lost"),
            Self::LoadFailed | Self::FetchFailed => (502, "load_failed"),
            Self::Internal => (500, "internal_error"),
        }
    }
}

impl fmt::Display for NavigateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidParams => "invalid navigate parameters",
            Self::Unavailable => "interactive mode is unavailable",
            Self::PageUnsupported => "page does not meet interactive mode requirements",
            Self::Stale => "navigation superseded by a newer navigation",
            Self::RenderingDisabled => "rendering is disabled",
            Self::SessionLost => "rendering host session was lost",
            Self::LoadFailed => "failed to load page in interactive mode",
            Self::FetchFailed => "failed to load page",
            Self::Internal => "internal error",
        })
    }
}

impl std::error::Error for NavigateError {}

/// 本文を検査した結果（読み込む URL とモード）。
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Request {
    pub(crate) url: String,
    pub(crate) mode: PageMode,
}

/// 本文を検査する（副作用なし）。`{"url": <文字列>, "mode": "static" | "interactive"}`。`mode` の省略は `static`。
/// 未知のキーは拒否する。
pub(crate) fn parse(body: &[u8]) -> Result<Request, NavigateError> {
    if body.len() > MAX_NAVIGATE_BODY_BYTES {
        return Err(NavigateError::InvalidParams);
    }
    let v: Value = serde_json::from_slice(body).map_err(|_| NavigateError::InvalidParams)?;
    let obj = v.as_object().ok_or(NavigateError::InvalidParams)?;
    if obj.keys().any(|k| k != "url" && k != "mode") {
        return Err(NavigateError::InvalidParams);
    }
    let url = obj
        .get("url")
        .and_then(Value::as_str)
        .ok_or(NavigateError::InvalidParams)?;
    let mode = match obj.get("mode") {
        None => PageMode::Static,
        Some(Value::String(m)) if m == "static" => PageMode::Static,
        Some(Value::String(m)) if m == "interactive" => PageMode::Interactive,
        Some(_) => return Err(NavigateError::InvalidParams),
    };
    if url.len() > MAX_INTERACTIVE_URL_BYTES {
        return Err(NavigateError::InvalidParams);
    }
    if mode == PageMode::Static {
        // scheme・IP リテラルの検査は core の `navigate_static` が `Fetcher::validate_url` で行う（cdp の
        // `Page.navigate` と同じ規則・同じ 1 か所。名前解決後の内部アドレスは取得時に断る。SSRF）。
        return Ok(Request {
            url: url.to_owned(),
            mode,
        });
    }
    // 描画ホストへ渡す URL の検査（scheme・IP リテラル・`localhost`。SSRF）。操作モードは内部アドレスを許す
    // 設定では始めないため、常に許さない側で検査する（`AISNAP-16`）。
    let url = check_network_target_url(url, false).map_err(|_| NavigateError::InvalidParams)?;
    Ok(Request { url, mode })
}

/// 静的モードで読み込む（`AISNAP-16`・#1630）。取得・ページ JS の処理・確定は core の [`navigate_static`] が行い、
/// 世代の払い出しと確定は [`AiState::commit_gate`] のロック内で行う（#1750 の順序）。前の確定結果が操作モードなら、
/// その Servo ホストは core が別のスレッドで止める（待たない）。
///
/// 失敗の写し: 世代を払い出す前の URL の検証で弾いたら `invalid_params`（状態を変えない）、追い越されたら
/// `stale`、それ以外（取得の失敗・確定 URL の長さ超過・評価コンテキストの上限・世代の枯渇）は `load_failed`。
pub(crate) async fn navigate_static_mode(
    state: &AiState,
    url: &str,
) -> Result<NavigateOk, NavigateError> {
    let fetcher = state.fetcher().ok_or(NavigateError::Internal)?;
    let app = state.app();
    let out = navigate_static(
        fetcher,
        app.navigation(),
        url,
        state.commit_gate(),
        app.page_scripts(),
        app.script_contexts(),
        MAX_INTERACTIVE_URL_BYTES,
    )
    .await
    .map_err(|_| NavigateError::FetchFailed)?;
    match (out.committed, &out.failure) {
        (Some(c), None) => Ok(NavigateOk {
            url: c.url,
            generation: c.generation,
            mode: PageMode::Static,
        }),
        (_, failure) => Err(from_static(failure.as_ref(), out.began.is_some())),
    }
}

/// 確定しなかった静的モードの読み込みを写す（`began` は世代を払い出したか）。
fn from_static(failure: Option<&StaticNavFailure>, began: bool) -> NavigateError {
    match failure {
        Some(StaticNavFailure::Fetch(_)) if !began => NavigateError::InvalidParams,
        Some(StaticNavFailure::Superseded) => NavigateError::Stale,
        _ => NavigateError::FetchFailed,
    }
}

/// 操作モードで読み込む（ブロッキングする。呼び出し元はスレッドへ移す）。`url` は [`parse`] が検査した値。
///
/// 許可の確認 → 世代の払い出し → 読み込みと DOM の取得 → 検査 → 保存。世代を払い出す前の失敗では
/// 状態を変えない。払い出した後の失敗では、確定結果は無いまま（CDP の `Page.navigate` の失敗と同じ）。
pub(crate) fn navigate_interactive(
    app: &AppState,
    tracker: &SyncTracker,
    url: &str,
) -> Result<NavigateOk, NavigateError> {
    if !app.interactive_allowed() {
        return Err(NavigateError::Unavailable);
    }
    let nav = app.navigation();
    // 操作モード同士の navigate はホストを使い続ける（止めない開始。失敗したら下で止める。#1638）。
    let generation = nav
        .begin_interactive_navigation()
        .map_err(|_| NavigateError::LoadFailed)?;
    // 前のページの JS 実行・評価コンテキストを打ち切る（CDP の `Page.navigate` と同じ。`JS-4`・`JS-6`）。
    // 評価コンテキストを失効できなければ、CDP と同じく読み込まずに失敗にする（fail-closed）。
    // 開始の後の失敗では、操作モードのホストを残さない（TASK-130 の指摘 S-1・`AISNAP-16`・`AISNAP-20`・MS-11・#1638）。
    let release = || app.release_failed_interactive(generation);
    app.page_scripts().begin_generation(nav.scope(), generation);
    app.script_contexts()
        .begin_generation(nav.scope(), generation)
        .inspect_err(|_| release())
        .map_err(|_| NavigateError::LoadFailed)?;
    let (_load, snapshot) = app
        .load_interactive(generation, &PageRef::new(url))
        .inspect_err(|_| release())
        .map_err(|e| match e {
            InteractiveLoadError::NotAllowed => NavigateError::Unavailable,
            InteractiveLoadError::Superseded => NavigateError::Stale,
            InteractiveLoadError::Render(r) => from_render(&r),
            _ => NavigateError::LoadFailed,
        })?;
    let sync = build_interactive_document(snapshot).map_err(|_| {
        release();
        NavigateError::LoadFailed
    })?;
    // 応答の URL は保存する文書と同じ取得時の URL にする（読み込みから取得までにページが自分で
    // 遷移しても `/ai/snapshot` と食い違わない）。保存後に共有状態を読み直すと別の navigate と競合する。
    let url = sync.url().to_owned();
    app.commit_interactive(generation, sync)
        .inspect_err(|_| release())
        .map_err(|e| match e {
            StateError::Superseded { .. } => NavigateError::Stale,
            StateError::InteractiveNotAllowed => NavigateError::Unavailable,
            _ => NavigateError::LoadFailed,
        })?;
    tracker.record(generation);
    Ok(NavigateOk {
        url,
        generation,
        mode: PageMode::Interactive,
    })
}

fn from_render(e: &RenderError) -> NavigateError {
    match e {
        RenderError::Unsupported => NavigateError::PageUnsupported,
        RenderError::InteractiveUnavailable => NavigateError::Unavailable,
        RenderError::RenderingDisabled => NavigateError::RenderingDisabled,
        RenderError::SessionLost => NavigateError::SessionLost,
        _ => NavigateError::LoadFailed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `AISNAP-16`: 本文の検査。`mode` の省略・`static` は静的モード（#1630。URL の scheme・アドレスの検査は core の
    /// `navigate_static` が行う）。操作モードの内部アドレス・不正な scheme、未知のキー・長すぎる URL は `invalid_params`。
    #[test]
    fn aisnap16_parse_body() {
        let p = |s: &str| parse(s.as_bytes());
        assert_eq!(
            p(r#"{"url":"https://a.example/","mode":"interactive"}"#),
            Ok(Request {
                url: "https://a.example/".into(),
                mode: PageMode::Interactive,
            })
        );
        for body in [
            r#"{"url":"https://a.example/"}"#,
            r#"{"url":"https://a.example/","mode":"static"}"#,
        ] {
            assert_eq!(
                p(body),
                Ok(Request {
                    url: "https://a.example/".into(),
                    mode: PageMode::Static,
                })
            );
        }
        for bad in [
            r#"{"url":"https://a.example/","mode":"x"}"#,
            r#"{"url":"https://a.example/","mode":"interactive","x":1}"#,
            r#"{"mode":"interactive"}"#,
            r#"{"url":1,"mode":"interactive"}"#,
            r#"{"url":"file:///etc/passwd","mode":"interactive"}"#,
            r#"{"url":"http://127.0.0.1/","mode":"interactive"}"#,
            r#"{"url":"http://localhost/","mode":"interactive"}"#,
            "[]",
            "not json",
        ] {
            assert_eq!(p(bad), Err(NavigateError::InvalidParams), "{bad}");
        }
        for mode in ["interactive", "static"] {
            let long = format!(
                r#"{{"url":"https://a.example/{}","mode":"{mode}"}}"#,
                "a".repeat(MAX_INTERACTIVE_URL_BYTES)
            );
            assert_eq!(p(&long), Err(NavigateError::InvalidParams), "{mode}");
        }
    }

    /// #1630: 静的モードの失敗の写し。払い出す前の URL の検証は `invalid_params`、払い出した後の取得の失敗・
    /// 確定 URL の長さ超過は `load_failed`、追い越しは `stale`。
    #[test]
    fn aisnap16_static_failure_mapping() {
        let fetch = || {
            StaticNavFailure::Fetch(fandhe_browser_core::Error::InvalidInput {
                message: "x".to_owned(),
            })
        };
        let cases = [
            (Some(fetch()), false, NavigateError::InvalidParams),
            (Some(fetch()), true, NavigateError::FetchFailed),
            (
                Some(StaticNavFailure::FinalUrlTooLong),
                true,
                NavigateError::FetchFailed,
            ),
            (
                Some(StaticNavFailure::Superseded),
                true,
                NavigateError::Stale,
            ),
            (None, true, NavigateError::FetchFailed),
        ];
        for (failure, began, want) in cases {
            assert_eq!(from_static(failure.as_ref(), began), want, "{failure:?}");
        }
    }

    /// HTTP ステータスとエラーコードの表。
    #[test]
    fn aisnap21_status_table() {
        use NavigateError::*;
        let got: Vec<_> = [
            InvalidParams,
            Unavailable,
            PageUnsupported,
            Stale,
            RenderingDisabled,
            SessionLost,
            LoadFailed,
            FetchFailed,
            Internal,
        ]
        .into_iter()
        .map(NavigateError::status_and_code)
        .collect();
        assert_eq!(
            got,
            vec![
                (400, "invalid_params"),
                (409, "interactive_unavailable"),
                (409, "interactive_unavailable"),
                (409, "stale"),
                (409, "rendering_disabled"),
                (409, "session_lost"),
                (502, "load_failed"),
                (502, "load_failed"),
                (500, "internal_error"),
            ]
        );
        assert_eq!(
            PageUnsupported.to_string(),
            "page does not meet interactive mode requirements"
        );
    }

    /// ループバックで `html` と受け取った Cookie（無ければ `-`）を返す HTTP サーバー。URL を返す。
    fn serve(html: &'static str) -> String {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/page", listener.local_addr().expect("addr"));
        std::thread::spawn(move || {
            for mut s in listener.incoming().flatten() {
                let cookie = BufReader::new(&s)
                    .lines()
                    .map_while(Result::ok)
                    .take_while(|line| !line.is_empty())
                    .filter_map(|line| line.strip_prefix("cookie: ").map(str::to_string))
                    .last();
                let html = format!("{html}<p>{}</p>", cookie.as_deref().unwrap_or("-"));
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nSet-Cookie: keep=dummy; Max-Age=3600\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                    html.len()
                );
            }
        });
        url
    }

    /// `PROF-7`・TASK-116・MS-3: 静的モードの読み込みは、プロファイルの Cookie を有効にしたときだけ Cookie を送る。
    #[tokio::test]
    async fn prof_7_static_navigate_uses_profile_cookies_only_when_enabled() {
        for (tag, enabled, want) in [
            ("on", true, "<p>keep=dummy</p>"),
            ("off", false, "<p>-</p>"),
        ] {
            let dir = fandhe_browser_profile::test_base_dir()
                .join(format!("fandhe-ai-cookie-{tag}-{}", std::process::id()));
            let profile = fandhe_browser_profile::Profile::open(&dir).expect("profile");
            let mut app = AppState::with_disabled_renderer(std::sync::Arc::new(profile));
            let options =
                fandhe_browser_core::FetchOptions::new().with_allow_private_network_access(true);
            if enabled {
                app = app
                    .with_profile_cookies(options.clone(), || {})
                    .expect("cookies");
            }
            let state = AiState::with_fetch_options(std::sync::Arc::new(app), options);
            let url = serve("");
            for html in ["<p>-</p>", want] {
                navigate_static_mode(&state, &url).await.expect("navigated");
                let latest = state.app().navigation().latest().expect("committed");
                assert_eq!(latest.html(), html, "{tag}");
            }
            // プロファイルの取得器を使うなら、静的モード用の取得器は作らない（#1976）。
            assert_eq!(state.fetcher_built(), !enabled, "{tag}");
            drop(state);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// `AISNAP-16`・`SEC-2`（SSRF）: 本番の [`AiState::new`] の静的モードは内部アドレスへ接続しない。
    /// IP リテラルは世代を払い出す前に `invalid_params`、名前解決で内部アドレスになる `localhost` は取得時に
    /// 断り `load_failed`。どちらもサーバーへの接続は 0 件。取得器は初めての静的モードまで作らず（`PERF-4`・#1976）、
    /// 後から作っても同じ既定の設定で断る。
    #[tokio::test]
    async fn aisnap16_static_navigate_default_options_reject_internal_address() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("addr").port();
        let dir = fandhe_browser_profile::test_base_dir()
            .join(format!("fandhe-ai-static-ssrf-{}", std::process::id()));
        let profile = fandhe_browser_profile::Profile::open(&dir).expect("profile");
        let app = AppState::with_disabled_renderer(std::sync::Arc::new(profile));
        let state = AiState::new(std::sync::Arc::new(app));
        assert!(!state.fetcher_built(), "not built at startup");
        for (url, want) in [
            (
                format!("http://127.0.0.1:{port}/"),
                NavigateError::InvalidParams,
            ),
            (
                format!("http://localhost:{port}/"),
                NavigateError::FetchFailed,
            ),
        ] {
            assert_eq!(navigate_static_mode(&state, &url).await, Err(want), "{url}");
            assert!(state.fetcher_built(), "built on first use");
        }
        assert_eq!(
            listener.accept().map_err(|e| e.kind()).err(),
            Some(std::io::ErrorKind::WouldBlock),
            "no connection reached the server"
        );
        assert!(state.app().navigation().latest().is_none());
        drop(state);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `CORE-6`・TASK-115・MS-3: 静的モードの読み込みは `<meta charset>` の EUC-JP を UTF-8 にして確定する。
    #[tokio::test]
    async fn core_6_static_navigate_decodes_meta_charset() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/page", listener.local_addr().expect("addr"));
        std::thread::spawn(move || {
            // 「日本語」の EUC-JP。
            let body = b"<meta charset=\"EUC-JP\"><p>\xc6\xfc\xcb\xdc\xb8\xec</p>";
            if let Some(mut s) = listener.incoming().flatten().next() {
                // 要求を読み切らずに閉じると RST になり取得が失敗する。
                let _ = std::io::BufRead::lines(std::io::BufReader::new(&s))
                    .map_while(Result::ok)
                    .take_while(|line| !line.is_empty())
                    .count();
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(head.as_bytes());
                let _ = s.write_all(body);
            }
        });
        let dir = fandhe_browser_profile::test_base_dir()
            .join(format!("fandhe-ai-charset-{}", std::process::id()));
        let profile = fandhe_browser_profile::Profile::open(&dir).expect("profile");
        let app = AppState::with_disabled_renderer(std::sync::Arc::new(profile));
        let options =
            fandhe_browser_core::FetchOptions::new().with_allow_private_network_access(true);
        let state = AiState::with_fetch_options(std::sync::Arc::new(app), options);
        navigate_static_mode(&state, &url).await.expect("navigated");
        let latest = state.app().navigation().latest().expect("committed");
        assert_eq!(latest.html(), "<meta charset=\"EUC-JP\"><p>日本語</p>");
        drop(state);
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn dispatch(state: &std::sync::Arc<AiState>, raw_head: &str, body: &str) -> Value {
        use fandhe_backend_http::request::{ParseOutcome, parse_request_head};
        let ParseOutcome::Complete { head, .. } =
            parse_request_head(raw_head.as_bytes()).expect("parse")
        else {
            panic!("incomplete");
        };
        let res = crate::api::router_with_state(std::sync::Arc::clone(state))
            .dispatch(&head, body.as_bytes())
            .await;
        let mut v: Value = serde_json::from_slice(&res.body).expect("json");
        v["status"] = res.status.into();
        v
    }

    /// #1630・`AISNAP-16`: MCP の navigate ツールが送る `mode` 無しの本文（`fandhe-browser-mcp` の
    /// `request_body(url, false)`）で 501 にならず、静的モードで取得・確定し、`/ai/snapshot` が同じ世代の
    /// 静的モードの要約を返す。取得に失敗したら `load_failed` で、確定結果は残らない。
    #[tokio::test]
    async fn aisnap16_static_navigate_without_mode() {
        let dir = fandhe_browser_profile::test_base_dir()
            .join(format!("fandhe-ai-static-nav-{}", std::process::id()));
        let profile =
            std::sync::Arc::new(fandhe_browser_profile::Profile::open(&dir).expect("profile"));
        let app = std::sync::Arc::new(AppState::with_disabled_renderer(profile));
        let options =
            fandhe_browser_core::FetchOptions::new().with_allow_private_network_access(true);
        let state = std::sync::Arc::new(AiState::with_fetch_options(app, options));
        let post = |len: usize| {
            format!(
                "POST /ai/navigate HTTP/1.1\r\nHost: 127.0.0.1:9222\r\nContent-Type: application/json\r\nContent-Length: {len}\r\n\r\n"
            )
        };
        let snapshot = "GET /ai/snapshot HTTP/1.1\r\nHost: 127.0.0.1:9222\r\n\r\n";

        let url = serve("<title>Static</title><h1>Hello static</h1>");
        let body = serde_json::json!({ "url": url }).to_string();
        let v = dispatch(&state, &post(body.len()), &body).await;
        assert_eq!(v["status"], 200, "{v}");
        assert_eq!(v["ok"], true);
        assert_eq!(v["mode"], "static");
        assert_eq!(v["url"], url.as_str());
        let generation = v["generation"].as_u64().expect("generation");
        assert_eq!(generation, 1);

        let v = dispatch(&state, snapshot, "").await;
        assert_eq!(v["status"], 200, "{v}");
        assert_eq!(v["mode"], "static");
        assert_eq!(v["generation"].as_u64(), Some(generation));
        assert!(v["tree"].to_string().contains("Hello static"));

        // 閉じたポート（接続の拒否）: 世代は払い出した後の失敗。
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            format!("http://{}/", l.local_addr().expect("addr"))
        };
        let body = serde_json::json!({ "url": closed, "mode": "static" }).to_string();
        let v = dispatch(&state, &post(body.len()), &body).await;
        assert_eq!(
            (v["status"].as_u64(), v["code"].as_str()),
            (Some(502), Some("load_failed"))
        );
        let v = dispatch(&state, snapshot, "").await;
        assert_eq!(
            (v["status"].as_u64(), v["code"].as_str()),
            (Some(409), Some("no_navigation"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
