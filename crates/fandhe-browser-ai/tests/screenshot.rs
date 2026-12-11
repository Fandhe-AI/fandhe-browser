//! `POST /ai/screenshot`（静的モードの写しの撮影）を、偽の描画層で確かめる結合テスト（`AISNAP-19`・`RENDER-9`・TASK-134・MS-12）。
//!
//! 断る判定は core の写しの撮影（CDP の `Page.captureScreenshot` と同じ口）が持つ。ここでは、AI API から同じ条件で
//! 断られること（409 `redacted`）と、スクリプトが動く撮影へ落ちないことを見る。実 Servo での照合は core・cdp の試験が見る。

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use fandhe_backend_http::request::{ParseOutcome, parse_request_head};
use fandhe_backend_http::response::Response;
use fandhe_browser_ai::api::router_with_state;
use fandhe_browser_ai::plugin_api::AiState;
use fandhe_browser_core::interactive::{
    HostDomSnapshot, InteractivePageId, build_interactive_document,
};
use fandhe_browser_core::render::{
    BoundingBox, ElementRef, ElementVisibility, FrozenArea, FrozenCapture, FrozenDom, ImageFormat,
    PageLoad, PageRef, RenderError, Renderer, Screenshot, ScreenshotOptions,
};
use fandhe_browser_core::{AppState, NavigationGeneration, NavigationResult};
use fandhe_browser_profile::Profile;
use serde_json::Value;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        Self(
            fandhe_browser_profile::test_base_dir()
                .join(format!("fandhe-ai-screenshot-{}-{n}", std::process::id())),
        )
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
/// [`PNG_SIGNATURE`] の base64。
const PNG_SIGNATURE_B64: &str = "iVBORw0KGgo=";

/// 写しの撮影の範囲を記録して PNG の署名を返す描画層。スクリプトが動く撮影は数えるだけで撮らない。
#[derive(Default)]
struct ShotHost {
    frozen: Mutex<Vec<FrozenArea>>,
    script_shots: AtomicUsize,
    frozen_error: Mutex<Option<RenderError>>,
}

impl Renderer for ShotHost {
    fn load(&self, page: &PageRef) -> Result<PageLoad, RenderError> {
        Ok(PageLoad::new(page.url()))
    }
    fn capture_screenshot(&self, _: &ScreenshotOptions) -> Result<Screenshot, RenderError> {
        self.script_shots.fetch_add(1, Ordering::SeqCst);
        Err(RenderError::Internal("script-running capture".to_owned()))
    }
    fn element_visibility(&self, _: &ElementRef) -> Result<ElementVisibility, RenderError> {
        Err(RenderError::RenderingDisabled)
    }
    fn bounding_box(&self, _: &ElementRef) -> Result<BoundingBox, RenderError> {
        Err(RenderError::RenderingDisabled)
    }
    fn capture_frozen_screenshot(
        &self,
        capture: &FrozenCapture,
        _check: &mut dyn FnMut(&FrozenDom) -> Result<(), RenderError>,
    ) -> Result<Screenshot, RenderError> {
        self.frozen.lock().unwrap().push(capture.area);
        if let Some(e) = self.frozen_error.lock().unwrap().take() {
            return Err(e);
        }
        Ok(Screenshot::new(
            ImageFormat::Png,
            1,
            1,
            PNG_SIGNATURE.to_vec(),
        ))
    }
}

fn app(dir: &TempDir, host: Arc<ShotHost>) -> Arc<AppState> {
    let profile = Arc::new(Profile::open(&dir.0).expect("profile"));
    Arc::new(AppState::new(profile, host).allow_interactive_for_tests())
}

/// 静的モードの文書を確定し、世代を返す。
fn commit_static(app: &AppState, body: &str) -> NavigationGeneration {
    let nav = app.navigation();
    let g = nav.begin_navigation().unwrap();
    let html = format!("<html><head><title>t</title></head><body>{body}</body></html>");
    nav.commit_navigation(g, NavigationResult::new("https://a.example/", html))
        .unwrap();
    g
}

const HEAD: &str = "Host: 127.0.0.1:9222\r\nContent-Type: application/json\r\n";

async fn post(app: &Arc<AppState>, body: &str, head: &str) -> Response {
    let raw = format!(
        "POST /ai/screenshot HTTP/1.1\r\n{head}Content-Length: {}\r\n\r\n",
        body.len()
    );
    let head = match parse_request_head(raw.as_bytes()).expect("parse") {
        ParseOutcome::Complete { head, .. } => head,
        ParseOutcome::Incomplete => panic!("incomplete"),
    };
    router_with_state(Arc::new(AiState::new(Arc::clone(app))))
        .dispatch(&head, body.as_bytes())
        .await
}

async fn shot(app: &Arc<AppState>, body: &str) -> (u16, Value) {
    let res = post(app, body, HEAD).await;
    (res.status, serde_json::from_slice(&res.body).expect("json"))
}

/// `AISNAP-19`・`RENDER-9`・#1964: 静的な文書は撮れ、PNG を base64 で返す。`full_page` はページ全体で撮る。
/// 伏せる `input` は core が写しの中で値を空にして描く（描画層へ渡る写しは core の試験が見る）。
#[tokio::test]
async fn aisnap19_captures_static_document_with_blanked_inputs() {
    let dir = TempDir::new();
    let host = Arc::new(ShotHost::default());
    let app = app(&dir, Arc::clone(&host));
    let body = r#"<p>hello</p><input type="text" name="q"><input type="password" value="s">"#;
    let g = commit_static(&app, body);
    for body in ["{}", r#"{"full_page":false}"#, r#"{"full_page":true}"#] {
        let (status, v) = shot(&app, body).await;
        assert_eq!(status, 200, "{body}: {v}");
        assert_eq!(
            v,
            serde_json::json!({"ok": true, "generation": g.get(), "data": PNG_SIGNATURE_B64})
        );
    }
    use FrozenArea::{FullPage, Viewport};
    assert_eq!(*host.frozen.lock().unwrap(), [Viewport, Viewport, FullPage]);
    assert_eq!(host.script_shots.load(Ordering::SeqCst), 0);
}

/// `AISNAP-19`・`RENDER-9`: CDP の写しの撮影と同じ条件の文書は、描画層へ送らずに 409 `redacted` で断る。
#[tokio::test]
async fn aisnap19_refuses_documents_with_redacted_fields_or_hidden_content() {
    for body in [
        r#"<textarea autocomplete="one-time-code"></textarea>"#,
        r#"<select autocomplete="cc-exp"></select>"#,
        r#"<iframe src="https://b.example/"></iframe>"#,
        r#"<object data="x"></object>"#,
        r#"<embed src="x">"#,
        r#"<div><template shadowrootmode="closed"><p>x</p></template></div>"#,
    ] {
        let dir = TempDir::new();
        let host = Arc::new(ShotHost::default());
        let app = app(&dir, Arc::clone(&host));
        commit_static(&app, body);
        let (status, v) = shot(&app, "{}").await;
        assert_eq!(
            (status, v["code"].as_str()),
            (409, Some("redacted")),
            "{body}"
        );
        assert!(v.get("data").is_none(), "{body}");
        assert!(host.frozen.lock().unwrap().is_empty(), "{body}");
        assert_eq!(host.script_shots.load(Ordering::SeqCst), 0, "{body}");
    }
}

/// `AISNAP-19`・`AISNAP-17`・`RENDER-9`: 伏せた世代と操作モードの文書は 409 `redacted`。スクリプトが動く撮影へ落とさない。
#[tokio::test]
async fn aisnap19_refuses_redacted_generation_and_interactive_mode() {
    let dir = TempDir::new();
    let host = Arc::new(ShotHost::default());
    let app = app(&dir, Arc::clone(&host));
    let g = commit_static(&app, "<p>a</p>");
    let nav = app.navigation();
    nav.mark_redact_all(g).unwrap();
    let (status, v) = shot(&app, "{}").await;
    assert_eq!((status, v["code"].as_str()), (409, Some("redacted")), "{v}");

    let g = nav.begin_navigation().unwrap();
    let html = r#"<html data-fandhe-n="0"><head data-fandhe-n="1"></head><body data-fandhe-n="2"><p data-fandhe-n="3">a</p></body></html>"#;
    let snapshot = HostDomSnapshot::new(
        InteractivePageId::new("s1", 1).unwrap(),
        "https://a.example/",
        html.to_owned(),
        4,
        "snap",
    )
    .unwrap();
    app.commit_interactive(g, build_interactive_document(snapshot).unwrap())
        .unwrap();
    let (status, v) = shot(&app, "{}").await;
    assert_eq!((status, v["code"].as_str()), (409, Some("redacted")), "{v}");

    assert!(host.frozen.lock().unwrap().is_empty());
    assert_eq!(host.script_shots.load(Ordering::SeqCst), 0);
}

/// `AISNAP-19`・`RENDER-9`: 未ナビゲート・描画層の失敗・不正な引数・`Origin` 付きの写像。描画層が写しを描けなくても、
/// スクリプトが動く撮影へ落とさない。
#[tokio::test]
async fn aisnap19_error_mapping_does_not_fall_back() {
    let dir = TempDir::new();
    let host = Arc::new(ShotHost::default());
    let app = app(&dir, Arc::clone(&host));
    let (status, v) = shot(&app, "{}").await;
    assert_eq!((status, v["code"].as_str()), (409, Some("no_navigation")));

    commit_static(&app, "<p>a</p>");
    for (error, want) in [
        (RenderError::Unsupported, (502, "capture_failed")),
        (RenderError::Stale, (409, "stale")),
        (RenderError::RenderingDisabled, (409, "rendering_disabled")),
        (RenderError::NotCapturable, (409, "redacted")),
        (RenderError::TooLarge, (409, "redacted")),
        (RenderError::Redacted, (409, "redacted")),
        (RenderError::SessionLost, (409, "session_lost")),
    ] {
        *host.frozen_error.lock().unwrap() = Some(error);
        let (status, v) = shot(&app, "{}").await;
        assert_eq!((status, v["code"].as_str()), (want.0, Some(want.1)), "{v}");
        assert!(v.get("data").is_none());
    }
    assert_eq!(host.script_shots.load(Ordering::SeqCst), 0);

    for body in [
        "[]",
        "x",
        r#"{"full_page":"yes"}"#,
        r#"{"clip":{"x":0}}"#,
        r#"{"url":"http://127.0.0.1:1/"}"#,
    ] {
        let (status, v) = shot(&app, body).await;
        assert_eq!(
            (status, v["code"].as_str()),
            (400, Some("invalid_params")),
            "{body}"
        );
    }
    let big = format!(r#"{{"full_page":false,"x":"{}"}}"#, "a".repeat(9000));
    let (status, v) = shot(&app, &big).await;
    assert_eq!((status, v["code"].as_str()), (400, Some("invalid_params")));
    assert!(v["message"].as_str().unwrap().contains("screenshot"), "{v}");
    // 前段の検査（navigate と同じ）: Origin 付き・Host 違いは 403、JSON 以外は 415。
    let calls = host.frozen.lock().unwrap().len();
    for (head, want) in [
        (format!("Origin: https://evil.example\r\n{HEAD}"), 403),
        (
            "Host: evil.example\r\nContent-Type: application/json\r\n".to_owned(),
            403,
        ),
        (
            "Host: 127.0.0.1:9222\r\nContent-Type: text/plain\r\n".to_owned(),
            415,
        ),
    ] {
        assert_eq!(post(&app, "{}", &head).await.status, want, "{head}");
    }
    assert_eq!(host.frozen.lock().unwrap().len(), calls);
}
