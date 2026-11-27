//! `POST /ai/wait`（操作モードの待機）を、偽の描画ホストで HTTP の層から確かめる結合テスト（TASK-129・`AISNAP-18`・MS-11・
//! `AISNAP-21`・TASK-129・MS-11）。
//!
//! 偽ホストは `dom_snapshot` で設定した順に文書番号と HTML を返し、`wait` の要求を記録する。セレクタ・テキストの条件（#1652）は
//! `dom_snapshot` の取り直しだけで判定し、`load_complete`（#1653）は断るため、どちらもホストへ `wait` が届かないことを
//! 確かめる。操作モードの許可は core の `test-support`（dev-dependencies で有効にする）の入口だけで立てる。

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
    /// `act_gate` と同じ形で、次の `dom_snapshot` を止める。
    snap_gate: Mutex<Gate>,
    /// n 回目の `dom_snapshot` が返す文書番号と HTML（尽きたら最後のもの。空なら `(1, HTML)`）。
    docs: Mutex<Vec<(u64, &'static str)>>,
    /// 置くと、次の `dom_snapshot` はこの誤りを返す（1 回だけ）。
    snapshot_error: Mutex<Option<RenderError>>,
}

impl Default for FakeHost {
    fn default() -> Self {
        Self {
            snapshots: AtomicUsize::new(0),
            waits: Mutex::new(Vec::new()),
            act_gate: Mutex::new(None),
            snap_gate: Mutex::new(None),
            docs: Mutex::new(Vec::new()),
            snapshot_error: Mutex::new(None),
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
        let n = self.snapshots.fetch_add(1, Ordering::SeqCst);
        pass_gate(&self.snap_gate);
        if let Some(e) = self.snapshot_error.lock().unwrap().take() {
            return Err(e);
        }
        let docs = self.docs.lock().unwrap();
        let (seq, html) = docs.get(n).or(docs.last()).copied().unwrap_or((1, HTML));
        Ok(HostDomSnapshot::new(
            InteractivePageId::new("s1", seq).unwrap(),
            "https://a.example/",
            html.to_owned(),
            8,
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

/// `AISNAP-18`・TASK-129・MS-11・#1672: 世代の照合だけで断る。新しい操作モードの世代を確定し（ホストのページ識別子は
/// 前と同じ）、そのページ識別子の要求を古い世代で渡すと、モード・識別子は合っていても `Stale` でホストへ送らない。
#[tokio::test]
async fn aisnap18_wait_gate_rejects_old_generation_of_same_interactive_page() {
    let dir = TempDir::new();
    let host = Arc::new(FakeHost::default());
    let s = state(&dir, Arc::clone(&host));
    navigate(&s).await;
    let nav = s.app().navigation();
    let old = nav.latest_with_generation().unwrap().0;
    let new = navigate(&s).await;
    let (g, latest) = nav.latest_with_generation().unwrap();
    assert_eq!(g.get(), new);
    assert_ne!(old, g);
    let page = latest.interactive().unwrap().page().clone();
    assert_eq!(page, host.page());
    let req = WaitRequest::new(page, WaitCondition::LoadComplete, 100).unwrap();
    assert!(matches!(s.app().wait(old, &req), Err(RenderError::Stale)));
    assert!(host.waits().is_empty());
    // 同じ要求を新しい世代で渡すと送る（断ったのは世代の違いだけ）。
    assert!(s.app().wait(g, &req).is_ok());
    assert_eq!(host.waits().len(), 1);
}

fn selector(kind: &str, sel: &str) -> String {
    format!(
        r#"{{"type":"{kind}","selector":{}}}"#,
        serde_json::to_string(sel).unwrap()
    )
}

/// 遷移の後の文書（`#go` が無く、`#done` と値を伏せる入力欄と、パーサーが補う番号の無い `tbody` がある）。
const NEXT: &str = r#"<html data-fandhe-n="0"><head data-fandhe-n="1"></head><body data-fandhe-n="2"><p id="done" data-fandhe-n="3">ok</p><input type="password" value="hunter2" data-fandhe-n="4"><table data-fandhe-n="5"><tr data-fandhe-n="6"><td data-fandhe-n="7">c</td></tr></table></body></html>"#;

/// `AISNAP-18`・TASK-129・MS-11・#1652: セレクタの条件は取り直した伏せた写しで判定する。同じ世代の中の文書の入れ替わり
/// （文書番号 1 → 2）では判定を続けて成立し、遷移で消えた要素は `selector_absent` で成立する。伏せた値に当たるセレクタは
/// 成立しない（期限で `timeout`）。番号の無い要素（`tbody`）は数えない。条件の文字列はホストへ渡らない（ホストへ送るのは params なしの `dom_snapshot` だけ）。
#[tokio::test]
async fn aisnap18_selector_conditions_on_redacted_copy() {
    let dir = TempDir::new();
    let host = Arc::new(FakeHost::default());
    *host.docs.lock().unwrap() = vec![(1, HTML), (1, HTML), (2, NEXT)];
    let s = state(&dir, Arc::clone(&host));
    let g = navigate(&s).await;
    let sel = |kind, sel, ms| wait_body(g, &selector(kind, sel), ms);
    let res = post(&s, "/ai/wait", &sel("selector_present", "#done", 30_000)).await;
    assert_eq!(res.status, 200, "{:?}", json(&res));
    assert_eq!(json(&res), serde_json::json!({"ok": true, "generation": g}));
    // 1 回目の取り直しは前の文書（不成立）、2 回目で入れ替わった文書に成立。
    assert_eq!(host.snapshots(), 3);
    for (kind, target, want) in [
        ("selector_absent", "#go", (200, String::new())),
        ("selector_present", "body > #done", (200, String::new())),
        // 番号の無い要素は数えない（ホストの文書に無い）。
        ("selector_present", "td", (200, String::new())),
        ("selector_present", "tbody", (409, "timeout".into())),
        ("selector_absent", "tbody", (200, String::new())),
        // 伏せた値は写しに無い。
        (
            "selector_absent",
            r#"input[value="hunter2"]"#,
            (200, String::new()),
        ),
        (
            "selector_present",
            r#"input[value="hunter2"]"#,
            (409, "timeout".into()),
        ),
    ] {
        let res = post(&s, "/ai/wait", &sel(kind, target, 1)).await;
        assert_eq!(code(&res), want, "{kind} {target}");
    }
    assert!(host.waits().is_empty());
    // 期限切れの後もページは保たれる。
    assert_eq!(
        s.app()
            .navigation()
            .latest_with_generation()
            .unwrap()
            .0
            .get(),
        g
    );
}

/// `AISNAP-18`・TASK-129・MS-11・#1652: 取り直しの間に新しい navigate が始まったら、条件が成立する写しでも `stale`
/// （世代だけで決める）。
#[tokio::test]
async fn aisnap18_selector_wait_is_stale_when_navigate_starts() {
    let dir = TempDir::new();
    let host = Arc::new(FakeHost::default());
    let s = state(&dir, Arc::clone(&host));
    let g = navigate(&s).await;
    let (entered_tx, entered_rx) = sync_channel(1);
    let (release_tx, release_rx) = sync_channel(1);
    *host.snap_gate.lock().unwrap() = Some((entered_tx, release_rx));
    let waiting = {
        let s = Arc::clone(&s);
        let body = wait_body(g, &selector("selector_absent", "#missing"), 30_000);
        std::thread::spawn(move || {
            fandhe_browser_ai::wait::wait(&s, body.as_bytes()).map_err(|e| e.status_and_code())
        })
    };
    entered_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the wait did not take a DOM snapshot");
    s.app().navigation().begin_navigation().unwrap();
    release_tx.send(()).unwrap();
    assert_eq!(waiting.join().unwrap(), Err((409, "stale")));
}

/// `AISNAP-18`・TASK-129・MS-11・#1652・#1709: 描画ゲートが使用中なら待たずにホストへ送らず、期限で `timeout`。
/// 確定結果は無効にせず、ゲートが空いた後の待機は成立する。
#[tokio::test]
async fn aisnap18_selector_wait_skips_busy_gate_without_losing_page() {
    let dir = TempDir::new();
    let host = Arc::new(FakeHost::default());
    let s = state(&dir, Arc::clone(&host));
    let g = navigate(&s).await;
    let generation = s.app().navigation().latest_with_generation().unwrap().0;
    let (entered_tx, entered_rx) = sync_channel(1);
    let (release_tx, release_rx) = sync_channel(1);
    *host.snap_gate.lock().unwrap() = Some((entered_tx, release_rx));
    let holder = {
        let s = Arc::clone(&s);
        std::thread::spawn(move || s.app().dom_snapshot_at(generation).map(|_| ()))
    };
    entered_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the holder did not take the gate");
    let body = wait_body(g, &selector("selector_absent", "#missing"), 1);
    // 待機は別スレッドで送り、期限を設ける（ゲートを待つ取得に変わる退行でも持ち主と互いを待ち続けず、解放してから報告する。#1732）。
    let (done_tx, done_rx) = sync_channel(1);
    let waiting = {
        let s = Arc::clone(&s);
        let body = body.clone();
        std::thread::spawn(move || {
            let r = fandhe_browser_ai::wait::wait(&s, body.as_bytes())
                .map(|_| ())
                .map_err(|e| e.status_and_code());
            let _ = done_tx.send(r);
        })
    };
    let got = done_rx.recv_timeout(std::time::Duration::from_secs(10));
    release_tx.send(()).unwrap();
    assert!(holder.join().unwrap().is_ok());
    waiting.join().unwrap();
    assert_eq!(got, Ok(Err((409, "timeout"))));
    assert_eq!(host.snapshots(), 2, "no snapshot while the gate was busy");
    assert!(!s.app().navigation().interactive_lost());
    let res = post(&s, "/ai/wait", &body).await;
    assert_eq!(res.status, 200);
}

/// テキストの条件の試験用の文書（要素をまたぐ本文、伏せる値と伏せない値の入力欄、描画されない中身）。
const TEXT_DOC: &str = r#"<html data-fandhe-n="0"><head data-fandhe-n="1"><title data-fandhe-n="2">in-title</title></head><body data-fandhe-n="3"><p data-fandhe-n="4">Order <b data-fandhe-n="5">complete</b></p><input type="password" value="hunter2" data-fandhe-n="6"><textarea autocomplete="current-password" data-fandhe-n="7">ta-secret</textarea></body></html>"#;

/// 伏せない `textarea` と `script` を持つ文書（偽ホストの要素数 8 に収めるため分ける）。
const TEXT_DOC2: &str = r#"<html data-fandhe-n="0"><head data-fandhe-n="1"></head><body data-fandhe-n="2"><p data-fandhe-n="3">next</p><textarea data-fandhe-n="4">plain-text</textarea><script data-fandhe-n="5">var s = "in-script";</script></body></html>"#;

/// `AISNAP-18`・TASK-129・MS-11・#1652: `text_present` は取り直した伏せた写しの本文テキストで判定する。文書の入れ替わりの
/// 後に要素をまたぐ本文で成立し、入力欄の値（伏せた値・伏せない `textarea` の中身）・`script`・`title` の中身では成立しない
/// （期限で `timeout`）。条件の文字列はホストへ渡らない。
#[tokio::test]
async fn aisnap18_text_present_on_redacted_copy() {
    let dir = TempDir::new();
    let host = Arc::new(FakeHost::default());
    *host.docs.lock().unwrap() = vec![(1, HTML), (1, HTML), (2, TEXT_DOC)];
    let s = state(&dir, Arc::clone(&host));
    let g = navigate(&s).await;
    let text = |t: &str, ms| {
        let c = format!(
            r#"{{"type":"text_present","text":{}}}"#,
            serde_json::to_string(t).unwrap()
        );
        wait_body(g, &c, ms)
    };
    let res = post(&s, "/ai/wait", &text("Order complete", 30_000)).await;
    assert_eq!(json(&res), serde_json::json!({"ok": true, "generation": g}));
    assert_eq!(host.snapshots(), 3);
    for (t, want) in [
        ("complete", (200, String::new())),
        ("hunter2", (409, "timeout".into())),
        ("ta-secret", (409, "timeout".into())),
        ("in-title", (409, "timeout".into())),
        // 大文字小文字を区別する。
        ("order complete", (409, "timeout".into())),
    ] {
        let res = post(&s, "/ai/wait", &text(t, 1)).await;
        assert_eq!(code(&res), want, "{t}");
    }
    host.docs.lock().unwrap().push((3, TEXT_DOC2));
    for (t, want) in [
        ("next", (200, String::new())),
        ("plain-text", (409, "timeout".into())),
        ("in-script", (409, "timeout".into())),
    ] {
        let res = post(&s, "/ai/wait", &text(t, 1)).await;
        assert_eq!(code(&res), want, "{t}");
    }
    assert!(host.waits().is_empty());
}

/// `AISNAP-18`・`AISNAP-20`・`AISNAP-21`・TASK-129・MS-11・#1731: 待機中の取り直しが失敗したら、その種類の誤りで終わり、
/// 確定結果を無効にする。前の写しで成立する条件（`#go`）でも成功を返さず、次の待機はホストへ取りに行かずに `session_lost`。
#[tokio::test]
async fn aisnap18_selector_wait_fails_on_snapshot_error() {
    for (error, want) in [
        (RenderError::SessionLost, (409, "session_lost")),
        (
            RenderError::InteractiveUnavailable,
            (409, "interactive_unavailable"),
        ),
        (RenderError::Unsupported, (409, "interactive_unavailable")),
        (RenderError::Timeout, (502, "wait_failed")),
        // 同じ世代でホストにページが無い（新しい navigate ではない）は、無効にしてページが失われたとする。
        (RenderError::PageNotLoaded, (409, "session_lost")),
    ] {
        let label = format!("{error:?}");
        let dir = TempDir::new();
        let host = Arc::new(FakeHost::default());
        let s = state(&dir, Arc::clone(&host));
        let g = navigate(&s).await;
        *host.snapshot_error.lock().unwrap() = Some(error);
        let body = wait_body(g, &selector("selector_present", "#go"), 30_000);
        let res = post(&s, "/ai/wait", &body).await;
        assert_eq!(code(&res), (want.0, want.1.into()), "{label}");
        assert_eq!(host.snapshots(), 2, "{label}");
        assert!(s.app().navigation().interactive_lost(), "{label}");
        assert!(
            s.app().navigation().latest_with_generation().is_none(),
            "{label}"
        );
        let res = post(&s, "/ai/wait", &body).await;
        assert_eq!(code(&res), (409, "session_lost".into()), "{label}");
        assert_eq!(
            host.snapshots(),
            2,
            "{label}: no snapshot after the page was lost"
        );
        assert!(host.waits().is_empty(), "{label}");
    }
}
