//! 操作モードの `GET /ai/snapshot`（同期・最小間隔・`generation`・`mode`）を、偽の描画ホストで確かめる
//! 結合テスト（TASK-125・`AISNAP-20`・`AISNAP-21`）。
//!
//! 偽ホストは core の `Renderer` を実装し、`dom_snapshot` で番号付きの HTML を順に返す。操作モードの
//! 許可は core の `test-support`（dev-dependencies で有効にする）の入口だけで立てる。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fandhe_backend_http::request::{ParseOutcome, parse_request_head};
use fandhe_backend_http::response::Response;
use fandhe_browser_ai::api::router_with_state;
use fandhe_browser_ai::interactive::sync_interactive;
use fandhe_browser_ai::plugin_api::AiState;
use fandhe_browser_core::interactive::{
    HostDomSnapshot, InteractivePageId, build_interactive_document,
};
use fandhe_browser_core::render::{
    BoundingBox, ElementRef, ElementVisibility, RenderError, Renderer, Screenshot,
    ScreenshotOptions,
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
                .join(format!("fandhe-ai-interactive-{}-{n}", std::process::id())),
        )
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `dom_snapshot` で用意した応答を順に返す偽ホスト。呼ばれた回数を数える。
#[derive(Default)]
struct FakeHost {
    replies: Mutex<VecDeque<Result<HostDomSnapshot, RenderError>>>,
    calls: AtomicUsize,
    /// 取得にかかる時間（並行する同期の検査に使う）。
    delay: Duration,
}

impl FakeHost {
    fn push(&self, reply: Result<HostDomSnapshot, RenderError>) {
        self.replies.lock().unwrap().push_back(reply);
    }
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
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
    fn dom_snapshot(&self) -> Result<HostDomSnapshot, RenderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(self.delay);
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Err(RenderError::SessionLost))
    }
}

fn host_snapshot(session: &str, doc_seq: u64, body: &str) -> HostDomSnapshot {
    let html = format!(
        r#"<html data-fandhe-n="0"><head data-fandhe-n="1"><title data-fandhe-n="2">Form</title></head><body data-fandhe-n="3">{body}</body></html>"#
    );
    HostDomSnapshot::new(
        InteractivePageId::new(session, doc_seq).unwrap(),
        "https://a.example/form",
        html,
        32,
        "snap",
    )
    .unwrap()
}

const FORM: &str = r#"<label data-fandhe-n="4">Agree <input type="checkbox" data-fandhe-n="5"></label><h1 data-fandhe-n="6">initial-heading</h1>"#;
const FILLED: &str = r#"<label data-fandhe-n="4">Agree <input type="checkbox" checked data-fandhe-n="5"></label><h1 data-fandhe-n="6">Saved</h1>"#;

/// 操作モードで確定済みの状態を作る（navigate の代わりに最初の同期結果を保存する）。
fn interactive_state(dir: &TempDir, host: Arc<FakeHost>) -> Arc<AiState> {
    let profile = Arc::new(Profile::open(&dir.0).expect("profile"));
    let app = AppState::new(profile, host).allow_interactive_for_tests();
    let g = app.navigation().begin_navigation().unwrap();
    app.commit_interactive(
        g,
        build_interactive_document(host_snapshot("s1", 1, FORM)).unwrap(),
    )
    .unwrap();
    Arc::new(AiState::new(Arc::new(app)))
}

async fn get_snapshot(state: &Arc<AiState>) -> Response {
    let raw = "GET /ai/snapshot HTTP/1.1\r\nHost: 127.0.0.1:9222\r\n\r\n";
    let head = match parse_request_head(raw.as_bytes()).expect("parse") {
        ParseOutcome::Complete { head, .. } => head,
        ParseOutcome::Incomplete => panic!("incomplete"),
    };
    router_with_state(Arc::clone(state))
        .dispatch(&head, &[])
        .await
}

fn json(res: &Response) -> Value {
    serde_json::from_slice(&res.body).expect("json")
}

/// `AISNAP-20`: 読み取りの前にホストの DOM を取り直し、操作の結果（チェック状態・変わった見出し）を静的モードと
/// 同じ形式で返す。応答は `generation`・`mode` を含む。1 秒以内の 2 回目は取り直さない（設計 §14.6）。
#[tokio::test]
async fn aisnap20_snapshot_reflects_host_dom_and_keeps_min_interval() {
    let dir = TempDir::new();
    let host = Arc::new(FakeHost::default());
    host.push(Ok(host_snapshot("s1", 2, FILLED)));
    let state = interactive_state(&dir, Arc::clone(&host));

    let res = get_snapshot(&state).await;
    assert_eq!(res.status, 200);
    let v = json(&res);
    assert_eq!(
        (v["generation"].clone(), v["mode"].clone()),
        (1.into(), "interactive".into())
    );
    assert_eq!(v["url"], "https://a.example/form");
    let text = String::from_utf8(res.body.clone()).unwrap();
    assert!(text.contains(r#""checked":true"#), "{text}");
    assert!(text.contains("Saved"), "{text}");
    assert!(!text.contains("initial-heading"), "{text}");
    assert!(!text.contains("data-fandhe-n"), "{text}");
    let latest = state.app().navigation().latest().unwrap();
    assert_eq!(latest.interactive().unwrap().revision(), 2);

    // 直前の同期から 1 秒未満なので取り直さない（用意した応答が無くても成功する）。
    let again = get_snapshot(&state).await;
    assert_eq!(again.status, 200);
    assert_eq!(again.body, res.body);
    assert_eq!(host.calls(), 1);
}

/// `AISNAP-20`・`AISNAP-21`: 同期に失敗したら古い内容を返さずエラーにし、確定結果を無効にする。
/// ホストが作り直された（`session` が変わった）結果も差し替えない。無効にした後は、新しい navigate
/// まで `/ai/snapshot` は `session_lost`、CDP が読む確定結果は無い（ホストへは取りに行かない）。
#[tokio::test]
async fn aisnap21_sync_failure_invalidates_and_does_not_return_old_content() {
    for (reply, status, code) in [
        (Err(RenderError::SessionLost), 409, "session_lost"),
        (Ok(host_snapshot("s2", 1, FILLED)), 409, "session_lost"),
        (Err(RenderError::Timeout), 502, "sync_failed"),
        (
            Err(RenderError::RenderingDisabled),
            409,
            "rendering_disabled",
        ),
    ] {
        let dir = TempDir::new();
        let host = Arc::new(FakeHost::default());
        host.push(reply);
        let state = interactive_state(&dir, Arc::clone(&host));
        let res = get_snapshot(&state).await;
        assert_eq!(
            (res.status, json(&res)["code"].clone()),
            (status, code.into())
        );
        let text = String::from_utf8(res.body.clone()).unwrap();
        assert!(!text.contains("initial-heading"), "{text}");
        assert!(!text.contains("Saved"), "{text}");
        assert!(state.app().navigation().latest().is_none());

        let again = get_snapshot(&state).await;
        assert_eq!(
            (again.status, json(&again)["code"].clone()),
            (409, "session_lost".into())
        );
        assert_eq!(host.calls(), 1);
    }
}

/// `AISNAP-20`・`AISNAP-21`: 検査の失敗（番号の重複）は `sync_failed`、同じ世代でホストに現在のページが無い
/// （`PageNotLoaded`）は `session_lost` で、どちらも確定結果を無効にする。新しい navigate の後は 200 に戻る。
#[tokio::test]
async fn aisnap21_bad_snapshot_and_lost_page_invalidate_until_next_navigation() {
    let dup = concat!(
        r#"<p data-fandhe-n="4">a</p>"#,
        r#"<p data-fandhe-n="4">b</p>"#
    );
    for (reply, status, code) in [
        (Ok(host_snapshot("s1", 2, dup)), 502, "sync_failed"),
        (Err(RenderError::PageNotLoaded), 409, "session_lost"),
    ] {
        let dir = TempDir::new();
        let host = Arc::new(FakeHost::default());
        host.push(reply);
        let state = interactive_state(&dir, Arc::clone(&host));
        let res = get_snapshot(&state).await;
        assert_eq!(
            (res.status, json(&res)["code"].clone()),
            (status, code.into())
        );
        assert!(state.app().navigation().latest().is_none());

        let nav = state.app().navigation();
        let g = nav.begin_navigation().unwrap();
        nav.commit_navigation(g, NavigationResult::new("https://a.example/", "<p>x</p>"))
            .unwrap();
        let back = get_snapshot(&state).await;
        assert_eq!(back.status, 200);
        assert_eq!(json(&back)["mode"], "static");
    }
}

/// `AISNAP-20`: 伏せないホストが入力欄の値を返しても、要約と、CDP の `DOM.*` が読む保存済みの HTML に出ない
/// （第 2 層。core が保存の前に消す）。伏せる対象でない入力欄の状態は残る。
#[tokio::test]
async fn aisnap20_unredacting_host_values_do_not_reach_summary_or_saved_html() {
    let dir = TempDir::new();
    let host = Arc::new(FakeHost::default());
    let leaky = concat!(
        r#"<label data-fandhe-n="4">Password <input type="password" value="pw-secret-1" data-fandhe-n="5"></label>"#,
        r#"<label data-fandhe-n="6">Card <input autocomplete="cc-number" value="4111-secret" data-fandhe-n="7"></label>"#,
        r#"<button data-fandhe-n="8">Pay <input value="plain-shown" data-fandhe-n="9"></button>"#,
    );
    host.push(Ok(host_snapshot("s1", 2, leaky)));
    let state = interactive_state(&dir, Arc::clone(&host));
    let res = get_snapshot(&state).await;
    assert_eq!(res.status, 200);
    let text = String::from_utf8(res.body.clone()).unwrap();
    assert!(text.contains("plain-shown"), "{text}");
    let latest = state.app().navigation().latest().unwrap();
    for secret in ["pw-secret-1", "4111-secret"] {
        assert!(!text.contains(secret), "{secret}: {text}");
        assert!(
            !latest.html().contains(secret),
            "{secret}: {}",
            latest.html()
        );
    }
}

/// `AISNAP-20`・`AISNAP-17`（#2074）: `select` のノードに同期時点の選択中の文字が出て、選び直すと変わる。
/// `select` と `option` の ref は変わらない。伏せる対象は、伏せないホストが返しても出さない。
#[tokio::test]
async fn aisnap20_selected_options_follow_host_state_and_stay_redacted() {
    let body = |a: &str, b: &str| {
        format!(
            r#"<select data-fandhe-n="4"><option{a} data-fandhe-n="5">Option 1</option><option{b} data-fandhe-n="6">Option 2</option></select><select autocomplete="cc-exp-month" data-fandhe-n="7"><option data-fandhe-n="8">01</option><option selected data-fandhe-n="9">12</option></select>"#
        )
    };
    let mut seen = Vec::new();
    for (a, b, want) in [(" selected", "", "Option 1"), ("", " selected", "Option 2")] {
        let dir = TempDir::new();
        let host = Arc::new(FakeHost::default());
        host.push(Ok(host_snapshot("s1", 2, &body(a, b))));
        let state = interactive_state(&dir, Arc::clone(&host));
        let mut v = json(&get_snapshot(&state).await);
        let selects = v["tree"]["children"].as_array_mut().unwrap();
        assert_eq!(selects.len(), 2);
        let picked = selects[0]
            .as_object_mut()
            .unwrap()
            .remove("selected_options");
        assert_eq!(picked, Some(serde_json::json!([want])));
        assert_eq!(selects[1].get("selected_options"), None);
        seen.push(v["tree"].clone());
    }
    // 変わるのは選択中の文字だけ。
    assert_eq!(seen[0], seen[1]);
}

/// `AISNAP-20`: 静的モードのページは取り直さず、`mode` は `static`。`select` は HTML の初期状態で
/// 選択中の文字を出し、伏せる対象は出さない（#2074）。
#[tokio::test]
async fn aisnap20_static_page_is_not_synced() {
    let dir = TempDir::new();
    let host = Arc::new(FakeHost::default());
    let profile = Arc::new(Profile::open(&dir.0).expect("profile"));
    let app = AppState::new(profile, host.clone()).allow_interactive_for_tests();
    let g = app.navigation().begin_navigation().unwrap();
    app.navigation()
        .commit_navigation(
            g,
            NavigationResult::new(
                "https://a.example/",
                "<select><option>A</option></select><select autocomplete=cc-exp><option>12</option></select>",
            ),
        )
        .unwrap();
    let state = Arc::new(AiState::new(Arc::new(app)));
    let v = json(&get_snapshot(&state).await);
    assert_eq!(
        (v["generation"].clone(), v["mode"].clone()),
        (1.into(), "static".into())
    );
    let selects = &v["tree"]["children"];
    assert_eq!(selects[0]["selected_options"], serde_json::json!(["A"]));
    assert_eq!(selects[1]["role"], "combobox");
    assert_eq!(selects[1].get("selected_options"), None);
    assert_eq!(host.calls(), 0);
}

/// 設計 §14.6・`AISNAP-20`: 並行する同期は直列になり、後の要求は前の同期の記録を見て取り直さない
/// （先に取得した古い DOM が後から保存されて巻き戻らない）。
#[test]
fn aisnap20_concurrent_syncs_take_host_dom_once() {
    let dir = TempDir::new();
    let host = Arc::new(FakeHost {
        delay: Duration::from_millis(200),
        ..FakeHost::default()
    });
    host.push(Ok(host_snapshot("s1", 2, FILLED)));
    host.push(Ok(host_snapshot("s1", 3, FORM)));
    let state = interactive_state(&dir, Arc::clone(&host));
    let workers: Vec<_> = (0..2)
        .map(|_| {
            let state = Arc::clone(&state);
            std::thread::spawn(move || sync_interactive(state.app(), state.sync_tracker()))
        })
        .collect();
    for w in workers {
        assert_eq!(w.join().unwrap(), Ok(()));
    }
    assert_eq!(host.calls(), 1);
    let latest = state.app().navigation().latest().unwrap();
    let doc = latest.interactive().unwrap();
    assert_eq!((doc.revision(), doc.page().doc_seq()), (2, 2));
}
