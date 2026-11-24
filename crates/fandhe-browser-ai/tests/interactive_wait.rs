//! `POST /ai/wait`（操作モードの待機）を、偽の描画ホストで HTTP の層から確かめる結合テスト（TASK-129・`AISNAP-18`・MS-11・
//! `AISNAP-21`・TASK-129・MS-11）。
//!
//! 偽ホストは `dom_snapshot` で固定の HTML と設定した文書番号を返し、`wait` の要求を記録する。条件はまだどれも
//! 受け付けない入口だけの段階（#1652・#1653）のため、ホストへ `wait` が届かないことを確かめる。操作モードの許可は core の
//! `test-support`（dev-dependencies で有効にする）の入口だけで立てる。

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};

use fandhe_backend_http::request::{ParseOutcome, parse_request_head};
use fandhe_backend_http::response::Response;
use fandhe_browser_ai::api::router_with_state;
use fandhe_browser_ai::plugin_api::AiState;
use fandhe_browser_core::interactive::{HostDomSnapshot, InteractivePageId};
use fandhe_browser_core::render::{
    ActOutcome, ActRequest, BoundingBox, ElementRef, ElementVisibility, InteractivePageLoad,
    PageLoad, PageRef, RenderError, Renderer, Screenshot, ScreenshotOptions, WaitCondition,
    WaitOutcome, WaitRequest,
};
use fandhe_browser_core::{AppState, NavigationResult};
use fandhe_browser_profile::Profile;
use serde_json::Value;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        Self(
            fandhe_browser_profile::test_base_dir()
                .join(format!("fandhe-ai-wait-{}-{n}", std::process::id())),
        )
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

type Gate = Option<(SyncSender<()>, Receiver<()>)>;

struct FakeHost {
    snapshots: AtomicUsize,
    waits: Mutex<Vec<WaitRequest>>,
    /// 置くと、次の `act` は入ったことを知らせ、解放されるまで止まる（sleep に頼らず操作の実行中を作る）。
    act_gate: Mutex<Gate>,
}

impl Default for FakeHost {
    fn default() -> Self {
        Self {
            snapshots: AtomicUsize::new(0),
            waits: Mutex::new(Vec::new()),
            act_gate: Mutex::new(None),
        }
    }
}

impl FakeHost {
    fn snapshots(&self) -> usize {
        self.snapshots.load(Ordering::SeqCst)
    }
    fn waits(&self) -> Vec<WaitRequest> {
        self.waits.lock().unwrap().clone()
    }
    fn page(&self) -> InteractivePageId {
        InteractivePageId::new("s1", 1).unwrap()
    }
}

fn pass_gate(gate: &Mutex<Gate>) {
    let gate = gate.lock().unwrap().take();
    if let Some((entered, release)) = gate {
        entered.send(()).unwrap();
        release.recv().unwrap();
    }
}

const HTML: &str = r#"<html data-fandhe-n="0"><head data-fandhe-n="1"></head><body data-fandhe-n="2"><button id="go" data-fandhe-n="3">Go</button></body></html>"#;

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
    fn load_interactive(&self, page: &PageRef) -> Result<InteractivePageLoad, RenderError> {
        Ok(InteractivePageLoad::new(
            PageLoad::new(page.url()),
            self.page(),
        ))
    }
    fn dom_snapshot(&self) -> Result<HostDomSnapshot, RenderError> {
        self.snapshots.fetch_add(1, Ordering::SeqCst);
        Ok(HostDomSnapshot::new(
            self.page(),
            "https://a.example/",
            HTML.to_owned(),
            4,
            "snap",
        )
        .unwrap())
    }
    fn act(&self, _: &ActRequest) -> Result<ActOutcome, RenderError> {
        pass_gate(&self.act_gate);
        Ok(ActOutcome::new(self.page(), false))
    }
    fn wait(&self, request: &WaitRequest) -> Result<WaitOutcome, RenderError> {
        self.waits.lock().unwrap().push(request.clone());
        Ok(WaitOutcome::new(self.page()))
    }
}

fn state(dir: &TempDir, host: Arc<FakeHost>) -> Arc<AiState> {
    let profile = Arc::new(Profile::open(&dir.0).expect("profile"));
    let app = AppState::new(profile, host).allow_interactive_for_tests();
    Arc::new(AiState::new(Arc::new(app)))
}

async fn send(state: &Arc<AiState>, raw_head: &str, body: &str) -> Response {
    let head = match parse_request_head(raw_head.as_bytes()).expect("parse") {
        ParseOutcome::Complete { head, .. } => head,
        ParseOutcome::Incomplete => panic!("incomplete"),
    };
    router_with_state(Arc::clone(state))
        .dispatch(&head, body.as_bytes())
        .await
}

async fn post(state: &Arc<AiState>, path: &str, body: &str) -> Response {
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:9222\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    send(state, &head, body).await
}

fn json(res: &Response) -> Value {
    serde_json::from_slice(&res.body).expect("json")
}

fn code(res: &Response) -> (u16, String) {
    (
        res.status,
        json(res)["code"].as_str().unwrap_or_default().to_owned(),
    )
}

async fn navigate(state: &Arc<AiState>) -> u64 {
    let res = post(
        state,
        "/ai/navigate",
        r#"{"url":"https://a.example/","mode":"interactive"}"#,
    )
    .await;
    assert_eq!(res.status, 200);
    json(&res)["generation"].as_u64().unwrap()
}

fn wait_body(g: u64, condition: &str, ms: u64) -> String {
    format!(r#"{{"generation":{g},"condition":{condition},"timeout_ms":{ms}}}"#)
}

const LOAD: &str = r#"{"type":"load_complete"}"#;

/// `AISNAP-18`・TASK-129・MS-11: 本文と前提の検査を通った `load_complete` も、条件をまだ受け付けないため
/// `invalid_params`（400）で、ホストへ `wait` を送らず、DOM も取り直さない（#1652・#1653）。
#[tokio::test]
async fn aisnap18_wait_refuses_conditions_without_reaching_the_host() {
    let dir = TempDir::new();
    let host = Arc::new(FakeHost::default());
    let s = state(&dir, Arc::clone(&host));
    let g = navigate(&s).await;
    assert_eq!(host.snapshots(), 1);
    let res = post(&s, "/ai/wait", &wait_body(g, LOAD, 1500)).await;
    assert_eq!(code(&res), (400, "invalid_params".into()));
    assert_eq!(host.snapshots(), 1, "no DOM snapshot for the wait");
    assert!(host.waits().is_empty());
    // 断った後もページは保たれ、操作できる。
    let click = format!(r##"{{"selector":"#go","generation":{g},"action":{{"type":"click"}}}}"##);
    assert_eq!(post(&s, "/ai/act", &click).await.status, 200);
}

/// `AISNAP-18`・`AISNAP-21`・TASK-129・MS-11: 本文の不正（未ナビゲートで送り前提の検査と区別）・世代違い・静的モードの写像と受け口の検査。
#[tokio::test]
async fn aisnap21_wait_error_mapping() {
    let dir = TempDir::new();
    let host = Arc::new(FakeHost::default());
    let s = state(&dir, Arc::clone(&host));
    // 本文の検査はページの前提より先。未ナビゲートで送り、妥当な本文の `no_navigation` と区別する。
    let max = fandhe_browser_ai::wait::MAX_WAIT_BODY_BYTES;
    let padded = |len: usize| {
        let b = wait_body(1, LOAD, 100);
        format!("{b}{}", " ".repeat(len - b.len()))
    };
    for (body, want) in [
        (wait_body(1, LOAD, 100), (409, "no_navigation")),
        // 上限ちょうどの妥当な JSON は通り、1 バイト超えると本文の上限で断る（構文エラーと区別）。
        (padded(max), (409, "no_navigation")),
        (padded(max + 1), (400, "invalid_params")),
        (wait_body(1, LOAD, 60_001), (400, "invalid_params")),
        (
            wait_body(1, r#"{"type":"load_complete","x":1}"#, 100),
            (400, "invalid_params"),
        ),
    ] {
        let res = post(&s, "/ai/wait", &body).await;
        assert_eq!(code(&res), (want.0, want.1.into()), "{body}");
    }

    let g = navigate(&s).await;
    let res = post(&s, "/ai/wait", &wait_body(g + 1, LOAD, 100)).await;
    assert_eq!(code(&res), (409, "stale".into()));
    // 受け口の検査（Origin 付き・Content-Type 違い）は本文を見る前に断る。
    let body = wait_body(g, LOAD, 100);
    for (extra, ct, status) in [
        ("Origin: https://evil.example\r\n", "application/json", 403),
        ("", "text/plain", 415),
    ] {
        let head = format!(
            "POST /ai/wait HTTP/1.1\r\nHost: 127.0.0.1:9222\r\n{extra}Content-Type: {ct}\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        assert_eq!(send(&s, &head, &body).await.status, status, "{extra}{ct}");
    }

    // 静的モードのページでの待機は `not_interactive`。
    let nav = s.app().navigation();
    let g2 = nav.begin_navigation().unwrap();
    nav.commit_navigation(g2, NavigationResult::new("https://a.example/", "<p>x</p>"))
        .unwrap();
    let res = post(&s, "/ai/wait", &wait_body(g2.get(), LOAD, 100)).await;
    assert_eq!(code(&res), (409, "not_interactive".into()));
    assert!(host.waits().is_empty());
}

/// `AISNAP-18`・TASK-129・MS-11: 操作の実行中の待機は、待たせずに `busy`（`/ai/act` と同じ排他）。
#[tokio::test]
async fn aisnap18_busy_while_acting() {
    let dir = TempDir::new();
    let host = Arc::new(FakeHost::default());
    let s = state(&dir, Arc::clone(&host));
    let g = navigate(&s).await;
    let click = format!(r##"{{"selector":"#go","generation":{g},"action":{{"type":"click"}}}}"##);
    let (entered_tx, entered_rx) = sync_channel(1);
    let (release_tx, release_rx) = sync_channel(1);
    *host.act_gate.lock().unwrap() = Some((entered_tx, release_rx));
    let running = {
        let s = Arc::clone(&s);
        std::thread::spawn(move || fandhe_browser_ai::act::act(&s, click.as_bytes()))
    };
    entered_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the operation did not reach the host");
    // 待機は別スレッドで送り、期限を設ける（排他が待つ取得に変わる退行でも互いを待ち続けず、操作を解放してから報告する）。
    let (done_tx, done_rx) = sync_channel(1);
    let waiting = {
        let s = Arc::clone(&s);
        let body = wait_body(g, LOAD, 100);
        std::thread::spawn(move || {
            let r = fandhe_browser_ai::wait::wait(&s, body.as_bytes())
                .map(|_| ())
                .map_err(|e| e.status_and_code());
            let _ = done_tx.send(r);
        })
    };
    let got = done_rx.recv_timeout(std::time::Duration::from_secs(10));
    release_tx.send(()).unwrap();
    assert_eq!(got, Ok(Err((409, "busy"))));
    assert!(running.join().unwrap().is_ok());
    waiting.join().unwrap();
    assert!(host.waits().is_empty());
}

/// `AISNAP-18`・TASK-129・MS-11: ai が世代を確かめた後に静的な navigate が確定していたら、描画層のゲートの中で
/// 気づき、静的ページを読み込まず、ホストへ待機を送らずに `Stale`。
#[tokio::test]
async fn aisnap18_wait_gate_rejects_static_page_committed_after_check() {
    let dir = TempDir::new();
    let host = Arc::new(FakeHost::default());
    let s = state(&dir, Arc::clone(&host));
    let g = navigate(&s).await;
    let req = WaitRequest::new(host.page(), WaitCondition::LoadComplete, 100).unwrap();
    let old = s.app().navigation().latest_with_generation().unwrap().0;
    assert_eq!(old.get(), g);
    let nav = s.app().navigation();
    let g2 = nav.begin_navigation().unwrap();
    nav.commit_navigation(g2, NavigationResult::new("https://a.example/", "<p>x</p>"))
        .unwrap();
    assert!(matches!(s.app().wait(old, &req), Err(RenderError::Stale)));
    // 新しい世代でも静的モードなら送らない。
    assert!(matches!(s.app().wait(g2, &req), Err(RenderError::Stale)));
    assert!(host.waits().is_empty());
}
