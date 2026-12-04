//! `POST /ai/login/save`・`POST /ai/login/clear`（操作モードのログインの保存と消去）を、偽の描画ホストで HTTP の層から
//! 確かめる結合テスト（`PROF-7`・`AISNAP-22`・TASK-139・MS-11）。

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use fandhe_backend_http::request::{ParseOutcome, parse_request_head};
use fandhe_browser_ai::api::router_with_state;
use fandhe_browser_ai::plugin_api::AiState;
use fandhe_browser_core::fetch::FetchOptions;
use fandhe_browser_core::interactive::{HostDomSnapshot, InteractivePageId};
use fandhe_browser_core::render::{
    BoundingBox, ElementRef, ElementVisibility, InteractivePageLoad, PageCookies, PageLoad,
    PageRef, RenderError, Renderer, Screenshot, ScreenshotOptions,
};
use fandhe_browser_core::{AppState, NavigationResult};
use fandhe_browser_profile::Profile;
use serde_json::{Value, json};

static COUNTER: AtomicUsize = AtomicUsize::new(0);
const SAVE: &str = "/ai/login/save";
const CLEAR: &str = "/ai/login/clear";
const A: &str = "https://a.example";
/// 応答・エラー・`Debug` に出てはいけない Cookie の値。
const MARK: &str = "mark-v";

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        Self(
            fandhe_browser_profile::test_base_dir()
                .join(format!("fandhe-ai-login-{}-{n}", std::process::id())),
        )
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `page_cookies` に `answer` を 1 回だけ返し、頼まれた回数を数えるホスト。
#[derive(Default)]
struct FakeHost {
    asked: AtomicUsize,
    answer: Mutex<Option<Result<PageCookies, RenderError>>>,
}

fn page() -> InteractivePageId {
    InteractivePageId::new("s1", 1).unwrap()
}

impl Renderer for FakeHost {
    fn capture_screenshot(&self, _: &ScreenshotOptions) -> Result<Screenshot, RenderError> {
        Err(RenderError::RenderingDisabled)
    }
    fn element_visibility(&self, _: &ElementRef) -> Result<ElementVisibility, RenderError> {
        Err(RenderError::RenderingDisabled)
    }
    fn bounding_box(&self, _: &ElementRef) -> Result<BoundingBox, RenderError> {
        Err(RenderError::RenderingDisabled)
    }
    fn load_interactive(&self, p: &PageRef) -> Result<InteractivePageLoad, RenderError> {
        Ok(InteractivePageLoad::new(PageLoad::new(p.url()), page()))
    }
    fn dom_snapshot(&self) -> Result<HostDomSnapshot, RenderError> {
        let html = r#"<html data-fandhe-n="0"><head data-fandhe-n="1"></head><body data-fandhe-n="2"></body></html>"#;
        Ok(HostDomSnapshot::new(page(), "https://a.example/", html.to_owned(), 8, "s").unwrap())
    }
    fn page_cookies(&self) -> Result<PageCookies, RenderError> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        self.answer.lock().unwrap().take().expect("answer")
    }
}

/// `profile` はプロファイルに Cookie を保存する構成か、`origins` は設定で許したオリジン。
fn state(dir: &TempDir, host: &Arc<FakeHost>, profile: bool, origins: &[&str]) -> Arc<AiState> {
    let opened = Arc::new(Profile::open(&dir.0).expect("profile"));
    let origins: Vec<String> = origins.iter().map(|o| (*o).to_owned()).collect();
    let mut app = AppState::new(opened, Arc::clone(host) as Arc<dyn Renderer>)
        .with_interactive(true)
        .with_login_origins(&origins);
    if profile {
        app = app
            .with_profile_cookies(FetchOptions::new(), || {})
            .unwrap();
    }
    Arc::new(AiState::new(Arc::new(app)))
}

/// `headers` を付けて送り、ステータスと本文を返す。応答・状態の `Debug` に Cookie の値が出ないことを毎回確かめる。
async fn send(state: &Arc<AiState>, path: &str, headers: &str, body: &str) -> (u16, Value) {
    let raw = format!(
        "POST {path} HTTP/1.1\r\n{headers}Content-Length: {}\r\n\r\n",
        body.len()
    );
    let head = match parse_request_head(raw.as_bytes()).expect("parse") {
        ParseOutcome::Complete { head, .. } => head,
        ParseOutcome::Incomplete => panic!("incomplete"),
    };
    let res = router_with_state(Arc::clone(state))
        .dispatch(&head, body.as_bytes())
        .await;
    let text = String::from_utf8(res.body.to_vec()).unwrap();
    let shown = format!("{text} {:?} {:?}", state.app(), state);
    assert!(!shown.contains(MARK), "{shown}");
    (res.status, serde_json::from_str(&text).expect("json"))
}

const HEADERS: &str = "Host: 127.0.0.1:9222\r\nContent-Type: application/json\r\n";

async fn post(state: &Arc<AiState>, path: &str, body: &Value) -> (u16, Value) {
    send(state, path, HEADERS, &body.to_string()).await
}

async fn code(state: &Arc<AiState>, path: &str, body: &Value) -> (u16, String) {
    let (status, v) = post(state, path, body).await;
    (status, v["code"].as_str().unwrap_or_default().to_owned())
}

async fn navigate(state: &Arc<AiState>) -> u64 {
    let body = json!({"url": "https://a.example/", "mode": "interactive"});
    let (status, v) = post(state, "/ai/navigate", &body).await;
    assert_eq!(status, 200);
    v["generation"].as_u64().unwrap()
}

/// プロファイルに保存された Cookie のファイルの中身（無ければ空）。
fn saved_file(dir: &TempDir) -> String {
    std::fs::read_to_string(dir.0.join("cookies/cookies.toml")).unwrap_or_default()
}

#[cfg(not(windows))]
fn cookies(url: &str) -> PageCookies {
    let keep = format!("keep={MARK}; Expires=Fri, 31 Dec 2094 00:00:00 GMT");
    PageCookies::new(page(), url, vec![keep, format!("session={MARK}")])
}

/// `PROF-7`・`SEC-2`・TASK-139・MS-11: 許すサイトを設定しなければ、ページを開いていても保存を断り、ホストへ頼まない。
/// 許したサイトと違うサイトも同じ。
#[tokio::test]
async fn prof_7_login_is_not_saved_unless_the_site_is_allowed() {
    for origins in [&[][..], &["https://b.example"][..]] {
        let (dir, host) = (TempDir::new(), Arc::new(FakeHost::default()));
        let s = state(&dir, &host, true, origins);
        let g = navigate(&s).await;
        let got = code(&s, SAVE, &json!({"origin": A, "generation": g})).await;
        assert_eq!(got, (403, "login_origin_not_allowed".into()));
        assert_eq!(host.asked.load(Ordering::SeqCst), 0);
        assert!(!saved_file(&dir).contains("keep"));
    }
}

/// `PROF-7`・`AISNAP-22`・TASK-139・MS-11: 保存と消去の応答は件数だけ。消去は、許す一覧から外した後も、ページが無くても使える。
#[cfg(not(windows))]
#[tokio::test]
async fn prof_7_login_is_saved_and_cleared_over_http() {
    let (dir, host) = (TempDir::new(), Arc::new(FakeHost::default()));
    let s = state(&dir, &host, true, &[A]);
    let g = navigate(&s).await;
    *host.answer.lock().unwrap() = Some(Ok(cookies("https://a.example/")));
    let saved = post(&s, SAVE, &json!({"origin": A, "generation": g})).await;
    assert_eq!(
        saved,
        (200, json!({"ok": true, "saved": 1, "memory_only": 1}))
    );
    let file = || saved_file(&dir);
    assert!(file().contains(MARK));

    // ファイルに書けなければ、保存も消去も成功を返さない。
    let path = dir.0.join("cookies/cookies.toml");
    let moved = dir.0.join("moved");
    std::fs::rename(&path, &moved).unwrap();
    std::fs::create_dir(&path).unwrap();
    let not_written = (500, "login_not_written".to_owned());
    assert_eq!(code(&s, CLEAR, &json!({"origin": A})).await, not_written);
    *host.answer.lock().unwrap() = Some(Ok(cookies("https://a.example/")));
    let body = json!({"origin": A, "generation": g});
    assert_eq!(code(&s, SAVE, &body).await, not_written);
    std::fs::remove_dir(&path).unwrap();
    std::fs::rename(&moved, &path).unwrap();

    drop(s);
    let s = state(&dir, &host, true, &[]);
    let other = post(&s, CLEAR, &json!({"origin": "https://b.example"})).await;
    assert_eq!(other, (200, json!({"ok": true, "cleared": 0})));
    assert!(file().contains(MARK));
    let cleared = post(&s, CLEAR, &json!({"origin": A})).await;
    assert_eq!(cleared, (200, json!({"ok": true, "cleared": 1})));
    assert!(!file().contains(MARK));
}

/// `PROF-7`・`SEC-4`・TASK-139・MS-11: 受け口の検査（Host → Origin → Content-Type → 本文）で断り、ホストへ頼まない。
#[tokio::test]
async fn prof_7_login_requests_are_checked_before_use() {
    let (dir, host) = (TempDir::new(), Arc::new(FakeHost::default()));
    let s = state(&dir, &host, true, &[A]);
    let g = navigate(&s).await;
    let max = 8 * 1024;
    for (path, good) in [
        (SAVE, json!({"origin": A, "generation": g})),
        (CLEAR, json!({"origin": A})),
    ] {
        let good = good.to_string();
        for (headers, status) in [
            (HEADERS.replace("127.0.0.1", "evil.example"), 403),
            (format!("{HEADERS}Origin: {A}\r\n"), 403),
            (HEADERS.replace("application/json", "text/plain"), 415),
        ] {
            assert_eq!(send(&s, path, &headers, &good).await.0, status, "{headers}");
        }
        let with = |from: &str, to: &str| good.replace(from, to);
        for bad in [
            String::new(),
            "[]".to_owned(),
            with(A, "https://a.example/"),
            with(A, "https://A.example"),
            with(A, "null"),
            with("\"origin\"", "\"x\":1,\"origin\""),
            with("\"origin\"", "\"origins\""),
            format!("{good}{}", " ".repeat(max + 1 - good.len())),
        ] {
            let (status, v) = send(&s, path, HEADERS, &bad).await;
            assert_eq!((status, &v["code"]), (400, &json!("invalid_params")));
        }
    }
    for generation in [json!(null), json!(-1), json!("1")] {
        let got = code(&s, SAVE, &json!({"origin": A, "generation": generation})).await;
        assert_eq!(got, (400, "invalid_params".into()));
    }
    assert_eq!(host.asked.load(Ordering::SeqCst), 0);
}

/// `PROF-7`・`REPAIR-3`・TASK-139・MS-11: 保存できない状態は、ホストへ頼まずに明示のエラーにする。
#[tokio::test]
async fn prof_7_login_is_refused_in_unusable_states() {
    let (dir, host) = (TempDir::new(), Arc::new(FakeHost::default()));
    let s = state(&dir, &host, false, &[A]);
    let body = |g: u64| json!({"origin": A, "generation": g});
    let refused = |c: &str| (409, c.to_owned());
    assert_eq!(code(&s, SAVE, &body(1)).await, refused("no_navigation"));
    let g = navigate(&s).await;
    assert_eq!(code(&s, SAVE, &body(g + 1)).await, refused("stale"));
    // プロファイルを明示していない。
    let want = refused("login_not_persistent");
    assert_eq!(code(&s, SAVE, &body(g)).await, want);
    assert_eq!(code(&s, CLEAR, &json!({"origin": A})).await, want);
    let nav = s.app().navigation();
    let g = nav.begin_navigation().unwrap();
    nav.commit_navigation(g, NavigationResult::new("https://a.example/", "<p>x</p>"))
        .unwrap();
    let got = code(&s, SAVE, &body(g.get())).await;
    assert_eq!(got, refused("not_interactive"));
    assert_eq!(host.asked.load(Ordering::SeqCst), 0);
}

/// `PROF-7`・TASK-139・MS-11: 操作の実行中は、保存を待たせずに断る。消去は断らない。
#[test]
fn prof_7_login_is_not_saved_while_an_operation_runs() {
    let (dir, host) = (TempDir::new(), Arc::new(FakeHost::default()));
    let s = state(&dir, &host, false, &[A]);
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let _running = s.operation_lock().write().unwrap();
    let body = json!({"origin": A, "generation": 1});
    let saved = rt.block_on(code(&s, SAVE, &body));
    assert_eq!(saved, (409, "busy".into()));
    let cleared = rt.block_on(code(&s, CLEAR, &json!({"origin": A})));
    assert_eq!(cleared, (409, "login_not_persistent".into()));
}

/// `PROF-7`・`REPAIR-3`・TASK-139・MS-11: ホストの答えを受け取れなければ、何も保存せず、値も出さずにエラーにする。
#[cfg(not(windows))]
#[tokio::test]
async fn prof_7_login_host_failures_are_reported_without_values() {
    let (dir, host) = (TempDir::new(), Arc::new(FakeHost::default()));
    let s = state(&dir, &host, true, &[A]);
    let g = navigate(&s).await;
    let none = PageCookies::new(page(), "https://a.example/", vec![]);
    let large = format!("keep={MARK}{}", "x".repeat(1024 * 1024));
    let large = PageCookies::new(page(), "https://a.example/", vec![large]);
    for (answer, status, want) in [
        (Ok(cookies("https://b.example/")), 409, "origin_mismatch"),
        (Ok(none), 409, "no_cookies"),
        (Ok(large), 409, "cookies_too_large"),
        (Err(RenderError::Unsupported), 409, "unsupported"),
        (Err(RenderError::Internal(MARK.into())), 502, "login_failed"),
        (
            Err(RenderError::RenderingDisabled),
            409,
            "rendering_disabled",
        ),
        (Err(RenderError::SessionLost), 409, "session_lost"),
    ] {
        assert!(s.app().navigation().latest().is_some(), "{want}");
        *host.answer.lock().unwrap() = Some(answer);
        let got = code(&s, SAVE, &json!({"origin": A, "generation": g})).await;
        assert_eq!(got, (status, want.into()));
    }
    // ホストが失われたら、`/ai/act` と同じくページを無効にし、次はホストへ頼まない。
    assert!(s.app().navigation().latest().is_none());
    let asked = host.asked.load(Ordering::SeqCst);
    let got = code(&s, SAVE, &json!({"origin": A, "generation": g})).await;
    assert_eq!(got, (409, "session_lost".into()));
    assert_eq!(host.asked.load(Ordering::SeqCst), asked);
    assert!(!saved_file(&dir).contains("keep"));
}
