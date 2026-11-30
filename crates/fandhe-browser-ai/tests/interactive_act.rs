//! `POST /ai/act`（操作モードの click・fill・select・press）を、偽の描画ホストで HTTP の層から確かめる結合テスト
//! （TASK-128・`AISNAP-17`・`AISNAP-20`・`AISNAP-21`）。
//!
//! 偽ホストは `dom_snapshot` で用意した HTML を順に返し、`act` の要求を記録する。操作モードの許可は core の
//! `test-support`（dev-dependencies で有効にする）の入口だけで立てる。2026-11-19 のオーナー判断: `sensitive` の
//! 操作があった世代はすべての入力値を伏せる、操作の実行中は `busy`。`select`・`press` は #1632 で足した。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};

use fandhe_backend_http::request::{ParseOutcome, parse_request_head};
use fandhe_backend_http::response::Response;
use fandhe_browser_ai::act::ActError;
use fandhe_browser_ai::api::router_with_state;
use fandhe_browser_ai::interactive::{SyncFailure, sync_interactive_now_at};
use fandhe_browser_ai::plugin_api::AiState;
use fandhe_browser_core::interactive::{HostDomSnapshot, InteractivePageId};
use fandhe_browser_core::render::{
    ActAction, ActOutcome, ActRequest, BoundingBox, ElementRef, ElementVisibility,
    InteractivePageLoad, PageLoad, PageRef, RenderError, Renderer, Screenshot, ScreenshotOptions,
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
                .join(format!("fandhe-ai-act-{}-{n}", std::process::id())),
        )
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 記録した `act` の要求（入力文字列を含むのでテストの中だけで見る）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    node: u32,
    tag: String,
    id: Option<String>,
    action: ActAction,
}

#[derive(Default)]
struct FakeHost {
    /// `dom_snapshot` が順に返す本文（最後の 1 件は繰り返す）。
    bodies: Mutex<VecDeque<String>>,
    snapshots: AtomicUsize,
    acts: Mutex<Vec<Seen>>,
    act_error: Mutex<Option<RenderError>>,
    snapshot_error: Mutex<Option<RenderError>>,
    /// 置くと、次の `act` は入ったことを知らせ、解放されるまで止まる（sleep に頼らず実行中を作る）。
    act_gate: Mutex<Option<(SyncSender<()>, Receiver<()>)>>,
    /// `act_gate` と同じ形で、次の `dom_snapshot` を止める。
    snapshot_gate: Mutex<Option<(SyncSender<()>, Receiver<()>)>>,
}

impl FakeHost {
    fn push(&self, body: &str) {
        self.bodies.lock().unwrap().push_back(body.to_owned());
    }
    fn snapshots(&self) -> usize {
        self.snapshots.load(Ordering::SeqCst)
    }
    fn acts(&self) -> Vec<Seen> {
        self.acts.lock().unwrap().clone()
    }
}

const PAGE: &str = r#"<input id="q" name="q" data-fandhe-n="3"><input id="pw" type="password" data-fandhe-n="4"><button id="go" data-fandhe-n="5">Go</button><button class="dup" data-fandhe-n="6">A</button><button class="dup" data-fandhe-n="7">B</button>"#;

fn html(body: &str) -> String {
    format!(
        r#"<html data-fandhe-n="0"><head data-fandhe-n="1"></head><body data-fandhe-n="2">{body}</body></html>"#
    )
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
    fn load_interactive(&self, page: &PageRef) -> Result<InteractivePageLoad, RenderError> {
        Ok(InteractivePageLoad::new(
            PageLoad::new(page.url()),
            InteractivePageId::new("s1", 1).unwrap(),
        ))
    }
    fn dom_snapshot(&self) -> Result<HostDomSnapshot, RenderError> {
        self.snapshots.fetch_add(1, Ordering::SeqCst);
        let gate = self.snapshot_gate.lock().unwrap().take();
        if let Some((entered, release)) = gate {
            entered.send(()).unwrap();
            release.recv().unwrap();
        }
        if let Some(e) = self.snapshot_error.lock().unwrap().take() {
            return Err(e);
        }
        let mut q = self.bodies.lock().unwrap();
        let body = if q.len() > 1 {
            q.pop_front().unwrap()
        } else {
            q.front().cloned().unwrap_or_else(|| PAGE.to_owned())
        };
        Ok(HostDomSnapshot::new(
            InteractivePageId::new("s1", 1).unwrap(),
            "https://a.example/form",
            html(&body),
            16,
            "snap",
        )
        .unwrap())
    }
    fn act(&self, request: &ActRequest) -> Result<ActOutcome, RenderError> {
        let gate = self.act_gate.lock().unwrap().take();
        if let Some((entered, release)) = gate {
            entered.send(()).unwrap();
            release.recv().unwrap();
        }
        self.acts.lock().unwrap().push(Seen {
            node: request.node(),
            tag: request.tag().to_owned(),
            id: request.id().map(str::to_owned),
            action: request.action().clone(),
        });
        if let Some(e) = self.act_error.lock().unwrap().take() {
            return Err(e);
        }
        Ok(ActOutcome::new(
            InteractivePageId::new("s1", 1).unwrap(),
            false,
        ))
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

async fn snapshot(state: &Arc<AiState>) -> Response {
    send(
        state,
        "GET /ai/snapshot HTTP/1.1\r\nHost: 127.0.0.1:9222\r\n\r\n",
        "",
    )
    .await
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

/// 操作モードで navigate して世代を返す。
async fn navigate(state: &Arc<AiState>) -> u64 {
    let res = post(
        state,
        "/ai/navigate",
        r#"{"url":"https://a.example/form","mode":"interactive"}"#,
    )
    .await;
    assert_eq!(res.status, 200);
    json(&res)["generation"].as_u64().unwrap()
}

fn act_body(g: u64, target: &str, action: &str) -> String {
    format!(r#"{{{target},"generation":{g},"action":{action}}}"#)
}

/// `AISNAP-17`・`AISNAP-20`: 直前に取り直し、セレクタ・ref を一意に解決して番号と照合値で送る。操作の後の
/// `/ai/snapshot` は最小間隔によらず取り直し、操作の結果（入力値・変わった見出し）を返す。
#[tokio::test]
async fn aisnap17_click_and_fill_are_reflected_in_snapshot() {
    let dir = TempDir::new();
    let host = Arc::new(FakeHost::default());
    let s = state(&dir, Arc::clone(&host));
    let g = navigate(&s).await;
    assert_eq!(host.snapshots(), 1);

    let res = post(
        &s,
        "/ai/act",
        &act_body(
            g,
            r##""selector":"#q""##,
            r#"{"type":"fill","text":"hello"}"#,
        ),
    )
    .await;
    assert_eq!(res.status, 200, "{}", String::from_utf8_lossy(&res.body));
    let v = json(&res);
    assert_eq!(
        (
            v["ok"].as_bool(),
            v["generation"].as_u64(),
            v["navigated"].as_bool()
        ),
        (Some(true), Some(g), Some(false))
    );
    assert_eq!(host.snapshots(), 2, "re-synced right before the act");
    assert_eq!(
        host.acts(),
        vec![Seen {
            node: 3,
            tag: "input".into(),
            id: Some("q".into()),
            action: ActAction::Fill {
                text: "hello".into(),
                sensitive: false
            }
        }]
    );

    // ref で click する（要約の ref を使う）。
    host.push(
        &PAGE
            .replace("data-fandhe-n=\"3\"", "value=\"hello\" data-fandhe-n=\"3\"")
            .replace(">Go<", ">Saved<"),
    );
    let snap = json(&snapshot(&s).await);
    assert_eq!(host.snapshots(), 3, "snapshot after act re-syncs");
    // 入力値は要約の木には出ない（ラベルの中でなければ）。保存した写し（CDP の `DOM.*` も読む）で確かめる。
    assert!(
        saved_html(&s).contains("value=\"hello\""),
        "{}",
        saved_html(&s)
    );
    let go_ref = find_ref(&snap["tree"], "Saved").expect("ref");
    let res = post(
        &s,
        "/ai/act",
        &act_body(g, &format!(r#""ref":"{go_ref}""#), r#"{"type":"click"}"#),
    )
    .await;
    assert_eq!(res.status, 200, "{}", String::from_utf8_lossy(&res.body));
    assert_eq!(host.acts().last().unwrap().node, 5);
}

/// `AISNAP-17`・TASK-128・MS-11・#1632: `select`・`press` も直前に取り直して解決し、番号と照合値でホストへ送る。ホストの
/// `invalid_params`（単一選択に 2 件・一覧に無いキー）は 400 で返す。
#[tokio::test]
async fn aisnap17_select_and_press_are_sent_to_host() {
    let dir = TempDir::new();
    let host = Arc::new(FakeHost::default());
    let s = state(&dir, Arc::clone(&host));
    host.push(&format!(
        r#"{PAGE}<select id="s" name="s" data-fandhe-n="8"><option value="a" data-fandhe-n="9">A</option><option value="b" data-fandhe-n="10">B</option></select>"#
    ));
    let g = navigate(&s).await;
    for (target, action, want) in [
        (
            r##""selector":"#s""##,
            r#"{"type":"select","values":["b"]}"#,
            Seen {
                node: 8,
                tag: "select".into(),
                id: Some("s".into()),
                action: ActAction::Select {
                    values: vec!["b".into()],
                },
            },
        ),
        (
            r##""selector":"#q""##,
            r#"{"type":"press","key":"Enter"}"#,
            Seen {
                node: 3,
                tag: "input".into(),
                id: Some("q".into()),
                action: ActAction::Press {
                    key: "Enter".into(),
                },
            },
        ),
    ] {
        let before = host.snapshots();
        let res = post(&s, "/ai/act", &act_body(g, target, action)).await;
        assert_eq!(res.status, 200, "{}", String::from_utf8_lossy(&res.body));
        assert_eq!(
            host.snapshots(),
            before + 1,
            "re-synced right before the act"
        );
        assert_eq!(host.acts().last(), Some(&want));
        // 押したキー・選んだ値は応答に出さない。
        let body = String::from_utf8_lossy(&res.body).into_owned();
        assert!(!body.contains("Enter") && !body.contains("\"b\""), "{body}");
    }
    *host.act_error.lock().unwrap() = Some(RenderError::InvalidParams);
    let res = post(
        &s,
        "/ai/act",
        &act_body(
            g,
            r##""selector":"#s""##,
            r#"{"type":"select","values":["a","b"]}"#,
        ),
    )
    .await;
    assert_eq!(code(&res), (400, "invalid_params".into()));
}

fn saved_html(s: &Arc<AiState>) -> String {
    s.app()
        .navigation()
        .latest()
        .map(|r| r.html().to_owned())
        .unwrap_or_default()
}

fn find_ref(v: &Value, name: &str) -> Option<String> {
    if v["name"].as_str() == Some(name) {
        return v["ref"].as_str().map(str::to_owned);
    }
    v["children"]
        .as_array()?
        .iter()
        .find_map(|c| find_ref(c, name))
}

/// `AISNAP-17`・2026-11-19 の判断: `sensitive` の `fill` と、伏せる対象（パスワード）への操作の後は、その世代の間
/// すべての入力値を要約に出さない。新しい navigate で外れる。
#[tokio::test]
async fn aisnap17_sensitive_redacts_all_values_for_the_generation() {
    // 3 件目: ホストへの操作が失敗しても、印は送る前に付いているので伏せる（印の順序の確認）。
    for (target, action, fail) in [
        (
            r##""selector":"#q""##,
            r#"{"type":"fill","text":"s3cret","sensitive":true}"#,
            false,
        ),
        (
            r##""selector":"#pw""##,
            r#"{"type":"fill","text":"s3cret"}"#,
            false,
        ),
        (
            r##""selector":"#q""##,
            r#"{"type":"fill","text":"s3cret","sensitive":true}"#,
            true,
        ),
        // `press` でも、伏せる対象への操作なら同じ（#1632）。
        (
            r##""selector":"#pw""##,
            r#"{"type":"press","key":"a"}"#,
            false,
        ),
    ] {
        let dir = TempDir::new();
        let host = Arc::new(FakeHost::default());
        let s = state(&dir, Arc::clone(&host));
        let filled = PAGE.replace(
            "data-fandhe-n=\"3\"",
            "value=\"visible-value\" data-fandhe-n=\"3\"",
        );
        host.push(PAGE);
        host.push(&filled);
        let g = navigate(&s).await;
        if fail {
            *host.act_error.lock().unwrap() = Some(RenderError::NotActionable);
        }
        let res = post(&s, "/ai/act", &act_body(g, target, action)).await;
        assert_eq!(res.status, if fail { 409 } else { 200 }, "{target}");
        // 次の取得を待たずに、直前の取り直しで保存した値も伏せられている（CDP は保存済みの結果を読む）。
        let body = saved_html(&s);
        assert!(!body.contains("visible-value"), "{target}: {body}");
        assert_eq!(snapshot(&s).await.status, 200);
        let body = saved_html(&s);
        assert!(!body.contains("visible-value"), "{target}: {body}");
        assert!(!body.contains("s3cret"), "{target}: {body}");
        // 新しい navigate の後は外れる（伏せる対象でない値は出る）。
        navigate(&s).await;
        std::thread::sleep(fandhe_browser_ai::interactive::MIN_SYNC_INTERVAL);
        assert_eq!(snapshot(&s).await.status, 200);
        let body = saved_html(&s);
        assert!(body.contains("visible-value"), "{target}: {body}");
    }
}

/// `AISNAP-17`・#1631・2026-11-30 の利用者の判断: 全部伏せた世代でも、ボタンの表示名・checkbox の `checked`・
/// `select` の選ばれた項目は出す。文字を打つ欄の値は伏せたまま。入力した欄の `type` をページが `password` から
/// `button` へ書き換えたら、入力した文字列もほかのボタンの表示名も出ない。
#[tokio::test]
async fn aisnap17_redact_all_keeps_buttons_checks_and_selection() {
    let dir = TempDir::new();
    let host = Arc::new(FakeHost::default());
    let s = state(&dir, Arc::clone(&host));
    let extra = concat!(
        r#"<input id="ok" type="submit" value="Send" data-fandhe-n="8">"#,
        r#"<input id="agree" type="checkbox" checked data-fandhe-n="9">"#,
        r#"<select id="lang" data-fandhe-n="10"><option data-fandhe-n="11">Ja</option>"#,
        r#"<option selected data-fandhe-n="12">En</option></select>"#,
    );
    let before = format!("{PAGE}{extra}");
    let after = before.replace(
        r#"<input id="q" name="q""#,
        r#"<input id="q" name="q" value="typed-plain""#,
    );
    let rewritten = after.replace(
        r#"<input id="pw" type="password""#,
        r#"<input id="pw" type="button" value="s3cret-pw""#,
    );
    host.push(&before);
    host.push(&before);
    host.push(&after);
    host.push(&rewritten);
    let g = navigate(&s).await;
    let action = r#"{"type":"fill","text":"s3cret-pw","sensitive":true}"#;
    let res = post(&s, "/ai/act", &act_body(g, r##""selector":"#pw""##, action)).await;
    assert_eq!(res.status, 200);
    let res = snapshot(&s).await;
    assert_eq!(res.status, 200);
    let summary = json(&res);
    assert!(find_ref(&summary["tree"], "Send").is_some(), "{summary}");
    assert!(
        summary.to_string().contains(r#""checked":true"#),
        "{summary}"
    );
    let saved = saved_html(&s);
    for shown in [r#"value="Send""#, " checked", " selected"] {
        assert!(saved.contains(shown), "{shown}: {saved}");
    }
    for hidden in ["s3cret", "typed-plain"] {
        assert!(!saved.contains(hidden), "{hidden}: {saved}");
        assert!(!summary.to_string().contains(hidden), "{hidden}: {summary}");
    }
    // ページが入力した欄を `button` へ書き換えた写し（次の操作の取り直しで読む）。
    let click = r#"{"type":"click"}"#;
    let res = post(&s, "/ai/act", &act_body(g, r##""selector":"#go""##, click)).await;
    assert_eq!(res.status, 200);
    let res = snapshot(&s).await;
    assert_eq!(res.status, 200);
    let summary = json(&res);
    let saved = saved_html(&s);
    for hidden in ["s3cret", "Send"] {
        assert!(!saved.contains(hidden), "{hidden}: {saved}");
        assert!(!summary.to_string().contains(hidden), "{hidden}: {summary}");
    }
    assert!(saved.contains(" checked"), "{saved}");
}

/// `AISNAP-17`・`AISNAP-21`: 失敗の写像（世代違い・静的・未ナビゲート・解決の失敗・ホストの失敗・501）。
/// エラー本文に入力文字列を出さない。
#[tokio::test]
async fn aisnap21_act_error_mapping() {
    let dir = TempDir::new();
    let host = Arc::new(FakeHost::default());
    let s = state(&dir, Arc::clone(&host));
    let click = r#"{"type":"click"}"#;
    let res = post(&s, "/ai/act", &act_body(1, r##""selector":"#go""##, click)).await;
    assert_eq!(code(&res), (409, "no_navigation".into()));

    let g = navigate(&s).await;
    for (body, want) in [
        (
            act_body(g + 1, r##""selector":"#go""##, click),
            (409, "stale"),
        ),
        (
            act_body(g, r##""selector":"#none""##, click),
            (404, "not_found"),
        ),
        (
            act_body(g, r#""selector":".dup""#, click),
            (409, "ambiguous"),
        ),
        (
            act_body(g, r#""selector":"[[""#, click),
            (400, "invalid_params"),
        ),
        (
            act_body(g, r##""selector":"#go""##, r#"{"type":"press","key":""}"#),
            (400, "invalid_params"),
        ),
    ] {
        let res = post(&s, "/ai/act", &body).await;
        assert_eq!(code(&res), (want.0, want.1.into()), "{body}");
    }
    // 受け口の検査（Origin 付き・Content-Type 違い）は本文を見る前に断る。
    let body = act_body(g, r##""selector":"#go""##, click);
    for (extra, ct, status) in [
        ("Origin: https://evil.example\r\n", "application/json", 403),
        ("", "text/plain", 415),
    ] {
        let head = format!(
            "POST /ai/act HTTP/1.1\r\nHost: 127.0.0.1:9222\r\n{extra}Content-Type: {ct}\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        assert_eq!(send(&s, &head, &body).await.status, status, "{extra}{ct}");
    }
    assert!(host.acts().is_empty());

    // 直前の取り直しで操作モードの条件を満たさなくなったら `interactive_unavailable`。操作は送らない。
    *host.snapshot_error.lock().unwrap() = Some(RenderError::Unsupported);
    let res = post(&s, "/ai/act", &body).await;
    assert_eq!(code(&res), (409, "interactive_unavailable".into()));
    assert!(host.acts().is_empty());
    let g = navigate(&s).await;

    for (e, want) in [
        (RenderError::NotActionable, (409, "not_actionable")),
        (RenderError::Stale, (409, "stale")),
        (RenderError::Unsupported, (409, "unsupported")),
        (RenderError::InvalidState, (409, "not_actionable")),
        (RenderError::Timeout, (502, "act_failed")),
    ] {
        *host.act_error.lock().unwrap() = Some(e);
        let res = post(
            &s,
            "/ai/act",
            &act_body(
                g,
                r##""selector":"#q""##,
                r#"{"type":"fill","text":"tok-secret"}"#,
            ),
        )
        .await;
        assert_eq!(code(&res), (want.0, want.1.into()));
        assert!(!String::from_utf8_lossy(&res.body).contains("tok-secret"));
    }

    // ホストが失われたら確定結果を無効にし、以後は新しい navigate まで `session_lost`。
    *host.act_error.lock().unwrap() = Some(RenderError::SessionLost);
    let res = post(&s, "/ai/act", &act_body(g, r##""selector":"#go""##, click)).await;
    assert_eq!(code(&res), (409, "session_lost".into()));
    assert_eq!(code(&snapshot(&s).await), (409, "session_lost".into()));
    assert_eq!(
        code(&post(&s, "/ai/act", &act_body(g, r##""selector":"#go""##, click)).await),
        (409, "session_lost".into())
    );

    // 静的モードのページへの操作は `not_interactive`。
    let nav = s.app().navigation();
    let g2 = nav.begin_navigation().unwrap();
    nav.commit_navigation(g2, NavigationResult::new("https://a.example/", "<p>x</p>"))
        .unwrap();
    let res = post(
        &s,
        "/ai/act",
        &act_body(g2.get(), r#""selector":"p""#, click),
    )
    .await;
    assert_eq!(code(&res), (409, "not_interactive".into()));
}

/// `AISNAP-17`・2026-11-19 の判断: 操作の実行中は、操作モードの `/ai/snapshot` と別の操作を待たせずに `busy`。
/// 実行中でなければ `/ai/snapshot` は通る。
#[tokio::test]
async fn aisnap17_busy_while_acting() {
    let dir = TempDir::new();
    let host = Arc::new(FakeHost::default());
    let s = state(&dir, Arc::clone(&host));
    let g = navigate(&s).await;
    let (entered_tx, entered_rx) = sync_channel(1);
    let (release_tx, release_rx) = sync_channel(1);
    *host.act_gate.lock().unwrap() = Some((entered_tx, release_rx));
    let running = {
        let s = Arc::clone(&s);
        let body = act_body(g, r##""selector":"#go""##, r#"{"type":"click"}"#);
        std::thread::spawn(move || fandhe_browser_ai::act::act(&s, body.as_bytes()))
    };
    entered_rx.recv().unwrap();
    assert_eq!(code(&snapshot(&s).await), (409, "busy".into()));
    // 実行中に新しい navigate が確定結果を消していても、`/ai/snapshot` は排他を見て `busy`。
    let nav = s.app().navigation();
    let _ = nav.begin_navigation().unwrap();
    assert_eq!(code(&snapshot(&s).await), (409, "busy".into()));
    let res = post(
        &s,
        "/ai/act",
        &act_body(g, r##""selector":"#go""##, r#"{"type":"click"}"#),
    )
    .await;
    assert_eq!(code(&res), (409, "busy".into()));
    release_tx.send(()).unwrap();
    // 実行中に navigate が始まったため、操作は `stale`（#1637。`aisnap17_act_is_stale_when_navigate_starts_during_act`）。
    assert_eq!(running.join().unwrap().map(|_| ()), Err(ActError::Stale));
    // 操作が終われば `busy` ではない（確定結果は上の navigate で消えている）。
    assert_ne!(code(&snapshot(&s).await).1, "busy");
    assert_eq!(host.acts().len(), 1);
}

/// `AISNAP-17`・`AISNAP-20`・TASK-128・MS-11（#1637）: 操作がホストにある間に新しい navigate が始まったら（`/ai/navigate` は
/// 操作の排他を取らず、描画ゲートより前に世代を進める）、ホストの応答が成功でも `stale`（409）で返す。
#[tokio::test]
async fn aisnap17_act_is_stale_when_navigate_starts_during_act() {
    let dir = TempDir::new();
    let host = Arc::new(FakeHost::default());
    let s = state(&dir, Arc::clone(&host));
    let g = navigate(&s).await;
    let (entered_tx, entered_rx) = sync_channel(1);
    let (release_tx, release_rx) = sync_channel(1);
    *host.act_gate.lock().unwrap() = Some((entered_tx, release_rx));
    let running = {
        let s = Arc::clone(&s);
        let body = act_body(g, r##""selector":"#go""##, r#"{"type":"click"}"#);
        std::thread::spawn(move || fandhe_browser_ai::act::act(&s, body.as_bytes()))
    };
    entered_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the operation did not reach the host");
    let _ = s.app().navigation().begin_navigation().unwrap();
    release_tx.send(()).unwrap();
    let got = running.join().unwrap();
    assert_eq!(got.map_err(|e| e.status_and_code()), Err((409, "stale")));
    assert_eq!(host.acts().len(), 1, "the host received the operation");
}

/// `AISNAP-17`・TASK-128・MS-11（#1637）: ai が世代を確かめた後に静的な navigate が確定していたら、描画ゲートの中で
/// 気づき、静的ページを読み込まず、ホストへ操作を送らずに `Stale`。確定結果の文書と違うページ識別子の要求も送らない。
#[tokio::test]
async fn aisnap17_act_gate_rejects_page_changed_after_check() {
    let dir = TempDir::new();
    let host = Arc::new(FakeHost::default());
    let s = state(&dir, Arc::clone(&host));
    navigate(&s).await;
    let nav = s.app().navigation();
    let (old, latest) = nav.latest_with_generation().unwrap();
    let req = |page: InteractivePageId| {
        ActRequest::new(
            page,
            "snap",
            5,
            "button",
            [Some("go"), None, None],
            ActAction::Click,
        )
        .unwrap()
    };
    let page = latest.interactive().unwrap().page().clone();
    let other = InteractivePageId::new("s1", 2).unwrap();
    assert_ne!(page, other);
    assert!(matches!(
        s.app().act_at(old, &req(other)),
        Err(RenderError::Stale)
    ));
    let g2 = nav.begin_navigation().unwrap();
    nav.commit_navigation(g2, NavigationResult::new("https://a.example/", "<p>x</p>"))
        .unwrap();
    assert!(matches!(
        s.app().act_at(old, &req(page.clone())),
        Err(RenderError::Stale)
    ));
    // 新しい世代でも静的モードなら送らない。
    assert!(matches!(
        s.app().act_at(g2, &req(page)),
        Err(RenderError::Stale)
    ));
    assert!(host.acts().is_empty());
}

/// `AISNAP-17`・TASK-128・MS-11・#1672: 世代の照合だけで断る。新しい操作モードの世代を確定し（ホストのページ識別子は
/// 前と同じ）、そのページ識別子の要求を古い世代で渡すと、モード・識別子は合っていても `Stale` でホストへ送らない。
#[tokio::test]
async fn aisnap17_act_gate_rejects_old_generation_of_same_interactive_page() {
    let dir = TempDir::new();
    let host = Arc::new(FakeHost::default());
    let s = state(&dir, Arc::clone(&host));
    navigate(&s).await;
    let nav = s.app().navigation();
    let (old, before) = nav.latest_with_generation().unwrap();
    let page = before.interactive().unwrap().page().clone();
    navigate(&s).await;
    let (g, latest) = nav.latest_with_generation().unwrap();
    assert_ne!(old, g);
    assert_eq!(latest.interactive().unwrap().page(), &page);
    let req = ActRequest::new(
        page,
        "snap",
        5,
        "button",
        [Some("go"), None, None],
        ActAction::Click,
    )
    .unwrap();
    assert!(matches!(s.app().act_at(old, &req), Err(RenderError::Stale)));
    assert!(host.acts().is_empty());
    // 同じ要求を新しい世代で渡すと送る（断ったのは世代の違いだけ）。
    assert!(s.app().act_at(g, &req).is_ok());
    assert_eq!(host.acts().len(), 1);
}

/// `AISNAP-17`・`AISNAP-20`・TASK-128・MS-11（#1637）: 操作の直前の取り直しは要求の世代に固定する。確かめた後に新しい
/// ページが確定していたら、そのページを取り直さず、無効にもせずに `Stale`。
#[tokio::test]
async fn aisnap17_resync_before_act_is_pinned_to_the_generation() {
    let dir = TempDir::new();
    let host = Arc::new(FakeHost::default());
    let s = state(&dir, Arc::clone(&host));
    navigate(&s).await;
    let old = s.app().navigation().latest_with_generation().unwrap().0;
    let g2 = navigate(&s).await;
    let fetched = host.snapshots();
    // 取り直すと失敗する状態にしておく（固定していなければ新しいページを取り直し、失敗で無効にする）。
    *host.snapshot_error.lock().unwrap() = Some(RenderError::Timeout);
    assert_eq!(
        sync_interactive_now_at(s.app(), s.sync_tracker(), old),
        Err(SyncFailure::Stale)
    );
    assert_eq!(host.snapshots(), fetched, "did not re-sync the newer page");
    let (g, _) = s
        .app()
        .navigation()
        .latest_with_generation()
        .expect("not invalidated");
    assert_eq!(g.get(), g2);
    // 新しい navigate が始まって確定結果が無い間も、世代が違えば `Stale`（`Ok`・`session_lost` にしない）。
    let _ = s.app().navigation().begin_navigation().unwrap();
    assert!(s.app().navigation().latest().is_none());
    assert_eq!(
        sync_interactive_now_at(s.app(), s.sync_tracker(), old),
        Err(SyncFailure::Stale)
    );
    assert_eq!(host.snapshots(), fetched);
}

/// `AISNAP-17`・`AISNAP-20`・TASK-128・MS-11（#1637）: 操作の直前の取り直しがホストにある間に新しい navigate が始まり、
/// 取り直しが失敗しても、`session_lost` ではなく `stale` で返す（操作は送らない）。
#[tokio::test]
async fn aisnap17_act_is_stale_when_navigate_starts_during_resync() {
    let dir = TempDir::new();
    let host = Arc::new(FakeHost::default());
    let s = state(&dir, Arc::clone(&host));
    let g = navigate(&s).await;
    let (entered_tx, entered_rx) = sync_channel(1);
    let (release_tx, release_rx) = sync_channel(1);
    *host.snapshot_gate.lock().unwrap() = Some((entered_tx, release_rx));
    *host.snapshot_error.lock().unwrap() = Some(RenderError::SessionLost);
    let running = {
        let s = Arc::clone(&s);
        let body = act_body(g, r##""selector":"#go""##, r#"{"type":"click"}"#);
        std::thread::spawn(move || fandhe_browser_ai::act::act(&s, body.as_bytes()))
    };
    entered_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the re-sync did not reach the host");
    let _ = s.app().navigation().begin_navigation().unwrap();
    release_tx.send(()).unwrap();
    let got = running.join().unwrap();
    assert_eq!(got.map_err(|e| e.status_and_code()), Err((409, "stale")));
    assert!(host.acts().is_empty());
}
