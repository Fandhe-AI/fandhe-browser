//! `server` の単体テスト（`RENDER-3`・`RENDER-4`・`PLUG-1`・`SEC-2`）。
//!
//! 偽ハンドラと in-memory の入出力で、フレーム codec・ディスパッチ・上限・識別面の拒否・
//! ログの秘匿を具体値で検証する。ゴールデン fixture（本体側と共有する契約）も全件読む。

use std::cell::RefCell;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::*;

/// 偽ハンドラ。呼ばれたメソッドを記録し、既定の成功値か指定したエラーを返す。
struct FakeHandler {
    calls: Rc<RefCell<Vec<&'static str>>>,
    final_url: String,
    error: Option<ErrorKind>,
    /// 真なら操作モードのハンドラとして振る舞う（`dom_snapshot` を載せ、`load` に `page` を返す）。
    interactive: bool,
    /// `dom_snapshot` が返す HTML。
    html: String,
    /// `idle` のたびに、それまでの `load` の回数を送る（待つ間の経路の試験だけが設定する。#1708）。
    idle_tx: Option<mpsc::Sender<usize>>,
    /// `page_cookies` が返す Cookie。
    cookies: Vec<String>,
}

impl FakeHandler {
    fn new() -> (Self, Rc<RefCell<Vec<&'static str>>>) {
        let calls = Rc::new(RefCell::new(Vec::new()));
        (
            Self {
                calls: Rc::clone(&calls),
                final_url: "https://example.com/".to_owned(),
                error: None,
                interactive: false,
                html: "<html data-fandhe-n=\"0\"></html>".to_owned(),
                idle_tx: None,
                cookies: Vec::new(),
            },
            calls,
        )
    }
    fn record(&self, name: &'static str) -> Result<(), HandlerError> {
        self.calls.borrow_mut().push(name);
        self.error.map_or(Ok(()), |k| Err(HandlerError(k)))
    }
}

impl Handler for FakeHandler {
    fn features(&self) -> &'static [&'static str] {
        &[SCREENSHOT_FULL_PAGE, SCREENSHOT_ELEMENT]
    }
    fn capabilities(&self) -> &'static [Method] {
        if self.interactive {
            &[
                Method::Load,
                Method::Screenshot,
                Method::Visibility,
                Method::BoundingBox,
                Method::SetViewport,
                Method::DomSnapshot,
                Method::Act,
                Method::PageCookies,
                Method::Wait,
                Method::Shutdown,
            ]
        } else {
            &[
                Method::Load,
                Method::Screenshot,
                Method::Visibility,
                Method::BoundingBox,
                Method::SetViewport,
                Method::Shutdown,
            ]
        }
    }
    fn load(&mut self, _p: &LoadParams) -> Result<LoadResult, HandlerError> {
        self.record("load")?;
        Ok(LoadResult {
            final_url: self.final_url.clone(),
            status: Some(200),
            page: self.interactive.then(page_info),
        })
    }
    fn dom_snapshot(&mut self) -> Result<DomSnapshotResult, HandlerError> {
        self.record("dom_snapshot")?;
        Ok(DomSnapshotResult {
            page: page_info(),
            url: "https://example.com/".to_owned(),
            html: self.html.clone(),
            element_count: 1,
            snapshot: "s1".to_owned(),
            iframes: 2,
            shadow_roots: 0,
            redacted: 1,
            sensitive: SensitiveReport {
                remembered: 1,
                nodes: vec![0],
            },
        })
    }
    fn discard_snapshot(&mut self) {
        self.calls.borrow_mut().push("discard_snapshot");
    }
    fn idle(&mut self) {
        // `calls` には残さない（入力の届く時機で回数が変わり、他の試験の期待値を揺らすため）。
        if let Some(tx) = &self.idle_tx {
            let loads = self.calls.borrow().iter().filter(|c| **c == "load").count();
            let _ = tx.send(loads);
        }
    }
    fn act(&mut self, p: &ActParams) -> Result<ActResult, HandlerError> {
        self.record(match p.action {
            Action::Fill {
                sensitive: true, ..
            } => "act_sensitive",
            _ => "act",
        })?;
        Ok(ActResult {
            page: page_info(),
            navigated: false,
        })
    }
    fn page_cookies(&mut self) -> Result<PageCookiesResult, HandlerError> {
        self.record("page_cookies")?;
        Ok(PageCookiesResult {
            page: page_info(),
            url: "https://example.com/".to_owned(),
            cookies: self.cookies.clone(),
        })
    }
    fn wait(&mut self, _p: &WaitParams) -> Result<WaitResult, HandlerError> {
        self.record("wait")?;
        Ok(WaitResult { page: page_info() })
    }
    fn screenshot(&mut self, _p: &ScreenshotParams) -> Result<ScreenshotResult, HandlerError> {
        self.record("screenshot")?;
        Ok(ScreenshotResult {
            width: 1280,
            height: 800,
            data_base64: "iVBORw0KGgo=".to_owned(),
        })
    }
    fn visibility(&mut self, _p: &SelectorParams) -> Result<VisibilityResult, HandlerError> {
        self.record("visibility")?;
        Ok(VisibilityResult {
            visible: true,
            reason: None,
        })
    }
    fn set_viewport(&mut self, _p: &ViewportParams) -> Result<(), HandlerError> {
        self.record("set_viewport")
    }
    fn bounding_box(&mut self, _p: &SelectorParams) -> Result<BoundingBoxResult, HandlerError> {
        self.record("bounding_box")?;
        Ok(BoundingBoxResult {
            x: 8.5,
            y: -2.0,
            width: 120.25,
            height: 18.0,
        })
    }
}

fn page_info() -> PageInfo {
    PageInfo {
        session: "0123456789abcdef0123456789abcdef".to_owned(),
        doc_seq: 3,
    }
}

fn frame(body: &[u8]) -> Vec<u8> {
    let mut v = (body.len() as u32).to_le_bytes().to_vec();
    v.extend_from_slice(body);
    v
}

fn jframe(v: &Value) -> Vec<u8> {
    frame(&serde_json::to_vec(v).unwrap())
}

/// 出力バイト列をフレーム列に分解する。
fn split_frames(mut out: &[u8]) -> Vec<Value> {
    let mut v = Vec::new();
    while !out.is_empty() {
        let len = u32::from_le_bytes(out[..4].try_into().unwrap()) as usize;
        v.push(serde_json::from_slice(&out[4..4 + len]).unwrap());
        out = &out[4 + len..];
    }
    v
}

struct Run {
    outcome: ServeOutcome,
    frames: Vec<Value>,
    log: String,
}

fn run_with<H: Handler>(h: &mut H, input: Vec<u8>) -> Run {
    let mut out = Vec::new();
    let mut log = Vec::new();
    let outcome = serve(Cursor::new(input), &mut out, h, &mut log);
    Run {
        outcome,
        frames: split_frames(&out),
        log: String::from_utf8(log).unwrap(),
    }
}

fn run(input: Vec<u8>) -> (Run, Vec<&'static str>) {
    let (mut h, calls) = FakeHandler::new();
    let r = run_with(&mut h, input);
    let c = calls.borrow().clone();
    (r, c)
}

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("crates")
        .join("fandhe-browser-render")
        .join("tests")
        .join("fixtures")
        .join("protocol")
}

fn load_fixture(name: &str) -> Value {
    let text = std::fs::read_to_string(fixture_dir().join(name)).unwrap();
    serde_json::from_str(&text).unwrap()
}

/// 本体側と共有するゴールデン fixture の要求を全件、ホストへ通す。
#[test]
fn request_fixtures_match_host_behavior() {
    let mut count = 0;
    let mut entries: Vec<_> = std::fs::read_dir(fixture_dir())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("request-") && n.ends_with(".json"))
        })
        .collect();
    entries.sort();
    for path in entries {
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        let fx = load_fixture(&name);
        let body = match (fx.get("message"), fx.get("raw").and_then(Value::as_str)) {
            (Some(m), _) => serde_json::to_vec(m).unwrap(),
            (None, Some(raw)) => raw.as_bytes().to_vec(),
            _ => panic!("{name}: neither message nor raw"),
        };
        let (r, calls) = run(frame(&body));
        count += 1;
        if fx.get("expected_host_action").and_then(Value::as_str) == Some("close_connection") {
            assert!(
                matches!(r.outcome, ServeOutcome::ProtocolViolation(_)),
                "{name}: {:?}",
                r.outcome
            );
            assert_eq!(r.frames.len(), 1, "{name}: only hello expected");
            assert!(calls.is_empty(), "{name}");
        } else if let Some(expected) = fx.get("expected_response") {
            assert_eq!(r.frames.get(1), Some(expected), "{name}");
            assert!(calls.is_empty(), "{name}: handler must not be called");
        } else {
            let parsed: Value = serde_json::from_slice(&body).unwrap();
            let method = parsed["method"].as_str().unwrap().to_owned();
            let resp = r
                .frames
                .get(1)
                .unwrap_or_else(|| panic!("{name}: no response"));
            assert!(resp.get("result").is_some(), "{name}: {resp}");
            assert!(resp.get("error").is_none(), "{name}");
            if method == "shutdown" {
                assert_eq!(resp["result"], json!({}), "{name}");
                assert_eq!(r.outcome, ServeOutcome::Shutdown, "{name}");
                assert!(calls.is_empty(), "{name}");
            } else {
                assert_eq!(calls, vec![method.as_str()], "{name}");
            }
        }
    }
    assert!(count >= 30, "fixture count too small: {count}");
}

#[test]
fn hello_is_first_frame_and_matches_fixture() {
    let (r, _) = run(Vec::new());
    assert_eq!(r.outcome, ServeOutcome::InputClosed);
    assert_eq!(r.frames.len(), 1);
    let hello = &r.frames[0];
    let fx = load_fixture("hello-ok.json");
    let expected = &fx["message"];
    assert_eq!(hello["v"], 1);
    assert_eq!(hello["event"], "hello");
    assert!(hello.get("id").is_none());
    assert_eq!(hello["data"]["limits"], expected["data"]["limits"]);
    assert_eq!(hello["data"]["protocol"], json!({"min": 1, "max": 1}));
    assert_eq!(
        hello["data"]["capabilities"],
        expected["data"]["capabilities"]
    );
    assert_eq!(hello["data"]["servo_version"], "0.8.0");
    assert_eq!(hello["data"]["host_version"], env!("CARGO_PKG_VERSION"));
    let bytes = serde_json::to_vec(hello).unwrap();
    assert!(bytes.len() <= MAX_HELLO_FRAME_BYTES);
}

#[test]
fn unimplemented_handler_advertises_only_shutdown_and_refuses_everything() {
    let mut h = UnimplementedHandler;
    let input = [
        jframe(&json!({"v":1,"id":1,"method":"load","params":{"url":"https://example.com/"}})),
        jframe(&json!({"v":1,"id":2,"method":"screenshot"})),
        jframe(&json!({"v":1,"id":3,"method":"visibility","params":{"selector":"a"}})),
        jframe(&json!({"v":1,"id":4,"method":"bounding_box","params":{"selector":"a"}})),
    ]
    .concat();
    let r = run_with(&mut h, input);
    assert_eq!(r.frames[0]["data"]["capabilities"], json!(["shutdown"]));
    for (i, id) in (1..=4).enumerate() {
        assert_eq!(
            r.frames[i + 1],
            json!({"v":1,"id":id,"error":{"kind":"unsupported","message":"Method is not supported."}})
        );
    }
}

#[test]
fn codec_violations_end_without_response() {
    let cases: Vec<(&str, Vec<u8>, &str)> = vec![
        (
            "zero length",
            0u32.to_le_bytes().to_vec(),
            "frame length is zero",
        ),
        (
            "over limit without body",
            65_537u32.to_le_bytes().to_vec(),
            "frame length exceeds limit",
        ),
        (
            "u32 max",
            u32::MAX.to_le_bytes().to_vec(),
            "frame length exceeds limit",
        ),
        ("partial header", vec![1, 0], "truncated frame header"),
        (
            "short body",
            [10u32.to_le_bytes().to_vec(), b"{}".to_vec()].concat(),
            "truncated frame body",
        ),
        (
            "invalid utf8",
            frame(&[0xff, 0xfe, 0x7b]),
            "request is not valid UTF-8",
        ),
        (
            "text as length",
            b"{\"v\":1}".to_vec(),
            "frame length exceeds limit",
        ),
        ("not object", frame(b"[1]"), "request is not a JSON object"),
    ];
    for (name, input, reason) in cases {
        let (r, calls) = run(input);
        assert_eq!(r.outcome, ServeOutcome::ProtocolViolation(reason), "{name}");
        assert_eq!(r.frames.len(), 1, "{name}");
        assert!(calls.is_empty(), "{name}");
    }
}

#[test]
fn request_of_exactly_max_size_is_accepted() {
    // 64 KiB ちょうどのフレーム: params を巨大にして invalid_params（長さではなく中身で拒否）になる。
    let prefix = br#"{"v":1,"id":1,"method":"shutdown","params":{"pad":""#;
    let suffix = br#""}}"#;
    let pad = MAX_REQUEST_FRAME_BYTES - prefix.len() - suffix.len();
    let mut body = prefix.to_vec();
    body.extend(std::iter::repeat_n(b'a', pad));
    body.extend_from_slice(suffix);
    assert_eq!(body.len(), MAX_REQUEST_FRAME_BYTES);
    let (r, _) = run(frame(&body));
    assert_eq!(r.frames[1]["error"]["kind"], "invalid_params");
}

fn resp_kind(input: Value) -> Option<String> {
    let (r, _) = run(jframe(&input));
    r.frames
        .get(1)?
        .get("error")
        .and_then(|e| e["kind"].as_str())
        .map(str::to_owned)
}

/// RENDER-9・TASK-134: 撮影の `selector` は 1〜1024 バイトの文字列だけを受け、`full_page: true` とは同時に受けない。
#[test]
fn render9_screenshot_selector_params() {
    let shot = |params: Value| json!({"v":1,"id":1,"method":"screenshot","params":params});
    for ok in [
        json!({"selector": "#a"}),
        json!({"selector": "a".repeat(1024)}),
        json!({"selector": "#a", "full_page": false}),
    ] {
        let (r, calls) = run(jframe(&shot(ok.clone())));
        assert!(r.frames[1]["result"].is_object(), "{ok}: {}", r.frames[1]);
        assert_eq!(calls, vec!["screenshot"]);
    }
    for bad in [
        json!({"selector": ""}),
        json!({"selector": "a".repeat(1025)}),
        json!({"selector": 1}),
        json!({"selector": null}),
        json!({"selector": "#a", "full_page": true}),
    ] {
        assert_eq!(
            resp_kind(shot(bad.clone())).as_deref(),
            Some("invalid_params"),
            "{bad}"
        );
    }
}

/// TASK-135・`CDP-8`: 撮影の `clip` は 4 つの数の組だけを受け、`full_page: true`・`selector` とは同時に受けない。
#[test]
fn cdp8_screenshot_clip_params() {
    let shot = |params: Value| json!({"v":1,"id":1,"method":"screenshot","params":params});
    let rect = json!({"x": -1.5, "y": 0, "width": 10.5, "height": 0});
    for ok in [
        json!({"clip": rect, "doc_seq": 3}),
        json!({"clip": rect, "full_page": false}),
    ] {
        let (r, calls) = run(jframe(&shot(ok.clone())));
        assert!(r.frames[1]["result"].is_object(), "{ok}: {}", r.frames[1]);
        assert_eq!(calls, vec!["screenshot"]);
    }
    for bad in [
        json!({"clip": null}),
        json!({"clip": [0, 0, 10, 10]}),
        json!({"clip": {"x": 0, "y": 0, "width": 10}}),
        json!({"clip": {"x": "0", "y": 0, "width": 10, "height": 10}}),
        json!({"clip": {"x": 0, "y": 0, "width": -1, "height": 10}}),
        json!({"clip": {"x": 0, "y": 0, "width": 10, "height": -0.5}}),
        json!({"clip": {"x": 0, "y": 0, "width": 10, "height": 10, "scale": 1}}),
        json!({"clip": rect, "full_page": true}),
        json!({"clip": rect, "selector": "#a"}),
    ] {
        assert_eq!(
            resp_kind(shot(bad.clone())).as_deref(),
            Some("invalid_params"),
            "{bad}"
        );
    }
}

fn load_req(url: &str) -> Value {
    json!({"v":1,"id":1,"method":"load","params":{"url":url}})
}

#[test]
fn size_limits_are_enforced_in_bytes() {
    let host = |n: usize| format!("https://e.com/{}", "a".repeat(n - "https://e.com/".len()));
    assert_eq!(resp_kind(load_req(&host(2048))), None);
    assert_eq!(
        resp_kind(load_req(&host(2049))).as_deref(),
        Some("invalid_params")
    );
    let sel = |s: String| json!({"v":1,"id":1,"method":"visibility","params":{"selector":s}});
    assert_eq!(resp_kind(sel("a".repeat(1024))), None);
    assert_eq!(
        resp_kind(sel("a".repeat(1025))).as_deref(),
        Some("invalid_params")
    );
    // 多バイト文字はバイト数で数える（341 文字 x 3 バイト = 1023、342 文字 = 1026）。
    assert_eq!(resp_kind(sel("あ".repeat(341))), None);
    assert_eq!(
        resp_kind(sel("あ".repeat(342))).as_deref(),
        Some("invalid_params")
    );
    assert_eq!(
        resp_kind(sel(String::new())).as_deref(),
        Some("invalid_params")
    );
}

#[test]
fn timeout_and_id_boundaries() {
    let t = |raw: &str| {
        let body = format!(
            r#"{{"v":1,"id":1,"method":"load","params":{{"url":"https://e.com/","timeout_ms":{raw}}}}}"#
        );
        let (r, _) = run(frame(body.as_bytes()));
        r.frames[1]["error"]["kind"].as_str().map(str::to_owned)
    };
    assert_eq!(t("1"), None);
    assert_eq!(t("60000"), None);
    assert_eq!(t("10000.0"), None);
    assert_eq!(t("0").as_deref(), Some("invalid_params"));
    assert_eq!(t("60001").as_deref(), Some("invalid_params"));
    assert_eq!(t("10000.5").as_deref(), Some("invalid_params"));
    assert_eq!(t("-5").as_deref(), Some("invalid_params"));
    assert_eq!(t("\"10\"").as_deref(), Some("invalid_params"));

    let id = |raw: &str| {
        let body = format!(r#"{{"v":1,"id":{raw},"method":"shutdown"}}"#);
        run(frame(body.as_bytes())).0.outcome
    };
    assert_eq!(id("9007199254740991"), ServeOutcome::Shutdown);
    assert!(matches!(
        id("9007199254740992"),
        ServeOutcome::ProtocolViolation(_)
    ));
    assert!(matches!(id("1.5"), ServeOutcome::ProtocolViolation(_)));
    assert!(matches!(id("null"), ServeOutcome::ProtocolViolation(_)));
}

/// 識別面（UA・ヘッダ・Cookie・locale・TZ・proxy・画面サイズ）は params として受け付けない（SEC-2）。
#[test]
fn identity_surface_params_are_rejected_for_every_method() {
    let base = |m: &str| match m {
        "load" => json!({"url":"https://e.com/"}),
        "screenshot" => json!({}),
        _ => json!({"selector":"a"}),
    };
    for method in [
        "load",
        "screenshot",
        "visibility",
        "bounding_box",
        "shutdown",
    ] {
        for key in [
            "user_agent",
            "headers",
            "cookie",
            "locale",
            "timezone",
            "proxy",
            "width",
            "height",
        ] {
            let mut params = base(method);
            if method == "shutdown" {
                params = json!({});
            }
            params[key] = json!("x");
            let (r, calls) = run(jframe(
                &json!({"v":1,"id":3,"method":method,"params":params}),
            ));
            assert_eq!(
                r.frames[1],
                json!({"v":1,"id":3,"error":{"kind":"invalid_params","message":"Invalid parameters."}}),
                "{method}/{key}"
            );
            assert!(calls.is_empty(), "{method}/{key}");
        }
    }
}

/// RENDER-8・SEC-2・TASK-133・MS-12: `set_viewport` が受けるのは `width`・`height` だけ。値を変える指定（`mobile`・倍率・
/// 画面サイズ・向き・タッチ）は値によらず `invalid_params` で、ハンドラへ渡さない。寸法は 1〜16,384、総画素数は
/// [`MAX_VIEWPORT_PIXELS`] 以下（描画先を作り直す前に断る。RENDER-9）。
#[test]
fn render8_set_viewport_accepts_only_width_and_height_in_bounds() {
    let send = |params: Value| {
        run(jframe(
            &json!({"v":1,"id":5,"method":"set_viewport","params":params}),
        ))
    };
    let ok = |w: Value, h: Value| json!({"width": w, "height": h});
    let mut rejected: Vec<Value> = [
        ("mobile", json!(false)),
        ("device_scale_factor", json!(1)),
        ("screen_width", json!(1280)),
        (
            "screen_orientation",
            json!({"angle": 0, "type": "landscapePrimary"}),
        ),
        ("has_touch", json!(false)),
    ]
    .into_iter()
    .map(|(k, v)| {
        let mut p = ok(json!(1280), json!(720));
        p[k] = v;
        p
    })
    .collect();
    rejected.extend(
        [
            (0, 720),
            (1280, 0),
            (16_385, 1),
            (1, 16_385),
            (16_384, 16_384),
            (16_384, 2_049),
        ]
        .map(|(w, h)| ok(json!(w), json!(h))),
    );
    rejected.extend([
        ok(json!(1280.5), json!(720)),
        ok(json!("1280"), json!(720)),
        json!({"width": 1280}),
    ]);
    for params in rejected {
        let (r, calls) = send(params.clone());
        assert_eq!(r.frames[1]["error"]["kind"], "invalid_params", "{params}");
        assert!(calls.is_empty(), "{params}");
    }
    // 上限ちょうど（16,384 × 2,048 = 2^25）と最小、整数表記の小数は通す。
    assert_eq!(16_384 * 2_048, MAX_VIEWPORT_PIXELS);
    for params in [
        ok(json!(16_384), json!(2_048)),
        ok(json!(1), json!(1)),
        ok(json!(1280.0), json!(720)),
    ] {
        let (r, calls) = send(params.clone());
        assert_eq!(r.frames[1], json!({"v":1,"id":5,"result":{}}), "{params}");
        assert_eq!(calls, vec!["set_viewport"], "{params}");
    }
}

#[test]
fn url_validation_cases() {
    for ok in [
        "https://example.com/",
        "HTTPS://EXAMPLE.COM/",
        "http://[::1]:8080/p?q=1#f",
        "https://example.com:443",
    ] {
        assert_eq!(resp_kind(load_req(ok)), None, "{ok}");
    }
    for bad in [
        "about:blank",
        "file:///etc/passwd",
        "data:text/html,x",
        "javascript:alert(1)",
        "https://u:p@example.com/",
        "https://:80/",
        "https://example.com:8a/",
        "https://exa mple.com/",
        "https://example.com/\u{7}",
        "https://example.com\\evil",
        "https://",
        "",
    ] {
        assert_eq!(
            resp_kind(load_req(bad)).as_deref(),
            Some("invalid_params"),
            "{bad:?}"
        );
    }
}

#[test]
fn requests_are_processed_one_at_a_time_in_order() {
    let input = [
        jframe(&load_req("https://example.com/a")),
        jframe(&json!({"v":1,"id":2,"method":"screenshot"})),
    ]
    .concat();
    let (r, calls) = run(input);
    assert_eq!(r.outcome, ServeOutcome::InputClosed);
    assert_eq!(r.frames[1]["id"], 1);
    assert_eq!(r.frames[2]["id"], 2);
    assert_eq!(r.frames[2]["result"]["format"], "png");
    assert_eq!(calls, vec!["load", "screenshot"]);
}

#[test]
fn shutdown_stops_without_reading_further() {
    let input = [
        jframe(&json!({"v":1,"id":1,"method":"shutdown"})),
        jframe(&load_req("https://example.com/")),
    ]
    .concat();
    let (r, calls) = run(input);
    assert_eq!(r.outcome, ServeOutcome::Shutdown);
    assert_eq!(r.frames.len(), 2);
    assert_eq!(r.frames[1], json!({"v":1,"id":1,"result":{}}));
    assert!(calls.is_empty());
}

#[test]
fn handler_errors_map_to_fixed_messages() {
    let table = [
        (ErrorKind::NotLoaded, "not_loaded", "No page is loaded."),
        (
            ErrorKind::NotFound,
            "not_found",
            "No element matches the selector.",
        ),
        (ErrorKind::Timeout, "timeout", "Operation timed out."),
        (ErrorKind::LoadFailed, "load_failed", "Navigation failed."),
        (ErrorKind::Internal, "internal", "Internal host error."),
        (
            ErrorKind::Unsupported,
            "unsupported",
            "Method is not supported.",
        ),
        (
            ErrorKind::InvalidState,
            "invalid_state",
            "Current document is not an http(s) page.",
        ),
        (
            ErrorKind::ViewportInUse,
            "invalid_state",
            "Viewport cannot change while a page is loaded.",
        ),
        (
            ErrorKind::NotFrozen,
            "invalid_state",
            "Current page was not loaded with load_frozen.",
        ),
        (
            ErrorKind::ScrolledPage,
            "invalid_state",
            "Cannot capture a clip after the page has scrolled.",
        ),
        (
            ErrorKind::ClipInInteractive,
            "invalid_state",
            "Cannot capture a clip of an interactive page.",
        ),
    ];
    for (kind, name, msg) in table {
        let (mut h, _) = FakeHandler::new();
        h.error = Some(kind);
        let r = run_with(&mut h, jframe(&load_req("https://example.com/")));
        assert_eq!(
            r.frames[1],
            json!({"v":1,"id":1,"error":{"kind":name,"message":msg}})
        );
        assert!(msg.len() <= MAX_ERROR_MESSAGE_BYTES);
    }
}

#[test]
fn error_messages_match_golden_fixtures() {
    for (file, kind) in [
        ("response-error-internal.json", ErrorKind::Internal),
        (
            "response-error-invalid-params.json",
            ErrorKind::InvalidParams,
        ),
        (
            "response-error-invalid-request.json",
            ErrorKind::InvalidRequest,
        ),
        ("response-error-load-failed.json", ErrorKind::LoadFailed),
        ("response-error-not-found.json", ErrorKind::NotFound),
        ("response-error-not-loaded.json", ErrorKind::NotLoaded),
        ("response-error-timeout.json", ErrorKind::Timeout),
        ("response-error-unsupported.json", ErrorKind::Unsupported),
    ] {
        let fx = load_fixture(file);
        let err = &fx["message"]["error"];
        assert_eq!(err["kind"], kind.as_str(), "{file}");
        assert_eq!(err["message"], kind.message(), "{file}");
    }
}

#[test]
fn oversized_response_is_replaced_by_internal_error_and_loop_continues() {
    let (mut h, _) = FakeHandler::new();
    h.final_url = "a".repeat(MAX_RESPONSE_FRAME_BYTES + 1);
    let input = [
        jframe(&load_req("https://example.com/")),
        jframe(&json!({"v":1,"id":2,"method":"visibility","params":{"selector":"a"}})),
    ]
    .concat();
    let r = run_with(&mut h, input);
    assert_eq!(
        r.frames[1],
        json!({"v":1,"id":1,"error":{"kind":"internal","message":"Internal host error."}})
    );
    assert_eq!(r.frames[2], json!({"v":1,"id":2,"result":{"visible":true}}));
    assert_eq!(r.outcome, ServeOutcome::InputClosed);
}

#[test]
fn frame_size_limits_are_checked_before_writing() {
    let mut out = Vec::new();
    assert!(write_frame(&mut out, &[b'x'; 16], 16).is_ok());
    assert!(matches!(
        write_frame(&mut out, &[b'x'; 17], 16),
        Err(FrameError::Violation(_))
    ));
    assert_eq!(MAX_SCREENSHOT_FRAME_BYTES, 24 * 1024 * 1024);
}

#[test]
fn logs_never_contain_url_or_selector() {
    let input = [
        jframe(&load_req("https://example.com/secret?token=abc123")),
        jframe(
            &json!({"v":1,"id":2,"method":"visibility","params":{"selector":"#private-selector"}}),
        ),
    ]
    .concat();
    let (r, _) = run(input);
    for needle in ["example.com", "token", "abc123", "private-selector"] {
        assert!(!r.log.contains(needle), "log leaked {needle}: {}", r.log);
    }
    assert!(r.log.contains("method=load id=1 result=ok"), "{}", r.log);
}

struct BrokenPipe;
impl Write for BrokenPipe {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::ErrorKind::BrokenPipe.into())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn write_failure_ends_with_io_outcome() {
    let (mut h, _) = FakeHandler::new();
    let mut log = Vec::new();
    let outcome = serve(Cursor::new(Vec::new()), BrokenPipe, &mut h, &mut log);
    assert_eq!(outcome, ServeOutcome::Io(std::io::ErrorKind::BrokenPipe));
}

#[test]
fn servo_version_matches_manifest_pin() {
    let manifest = include_str!("../../Cargo.toml");
    assert!(
        manifest.contains(&format!("servo = {{ version = \"={SERVO_VERSION}\"")),
        "SERVO_VERSION is out of sync with Cargo.toml"
    );
}

fn interactive() -> (FakeHandler, Rc<RefCell<Vec<&'static str>>>) {
    let (mut h, calls) = FakeHandler::new();
    h.interactive = true;
    (h, calls)
}

/// RENDER-11・TASK-122: `--interactive` でないホストは dom_snapshot を unsupported で返し、ハンドラを呼ばない。
/// hello に操作モードの上限も載せない（設計 §14.1）。
#[test]
fn dom_snapshot_is_unsupported_without_interactive() {
    let (r, calls) = run(jframe(&json!({"v":1,"id":5,"method":"dom_snapshot"})));
    assert_eq!(
        r.frames[1],
        json!({"v":1,"id":5,"error":{"kind":"unsupported","message":"Method is not supported."}})
    );
    assert!(calls.is_empty());
    let caps = r.frames[0]["data"]["capabilities"].as_array().unwrap();
    assert!(!caps.contains(&json!("dom_snapshot")));
    assert!(
        r.frames[0]["data"]["limits"]
            .get("dom_snapshot_html_bytes")
            .is_none()
    );
}

/// RENDER-10・AISNAP-18・TASK-126: `--interactive` でないホストは act・wait を unsupported で返し、ハンドラを呼ばず、
/// capabilities と limits にも載せない。
#[test]
fn act_and_wait_are_unsupported_without_interactive() {
    let page = json!({"session":"s","doc_seq":1});
    let input = [
        jframe(&json!({"v":1,"id":5,"method":"act","params":{"page":page,"snapshot":"s1","node":0,"expect":{"tag":"button"},"action":{"kind":"click"}}})),
        jframe(&json!({"v":1,"id":6,"method":"wait","params":{"page":page,"condition":{"kind":"load_complete"},"timeout_ms":100}})),
    ]
    .concat();
    let (r, calls) = run(input);
    for (i, id) in [(1, 5), (2, 6)] {
        assert_eq!(
            r.frames[i],
            json!({"v":1,"id":id,"error":{"kind":"unsupported","message":"Method is not supported."}})
        );
    }
    assert!(calls.is_empty());
    let caps = r.frames[0]["data"]["capabilities"].as_array().unwrap();
    assert!(!caps.contains(&json!("act")) && !caps.contains(&json!("wait")));
    assert!(
        r.frames[0]["data"]["limits"]
            .get("act_timeout_ms")
            .is_none()
    );
}

/// RENDER-10・TASK-126・MS-11: `fill` の `text`・`select` の値の上限はバイトで数える（本体と同じ）。多バイトで上限を超える
/// 要求は invalid_params で、ハンドラを呼ばない。
#[test]
fn interactive_byte_limits_count_utf8_bytes() {
    let page = json!({"session":"s","doc_seq":1});
    let (mut h, calls) = interactive();
    let input = [
        jframe(&json!({"v":1,"id":1,"method":"act","params":{"page":page,"snapshot":"s1","node":0,"expect":{"tag":"input"},"action":{"kind":"fill","text":"あ".repeat(2731)}}})),
        jframe(&json!({"v":1,"id":2,"method":"act","params":{"page":page,"snapshot":"s1","node":0,"expect":{"tag":"input"},"action":{"kind":"fill","text":"あ".repeat(2730)}}})),
        // `wait` のセレクタ・テキストの条件は受け付けない（後続。TASK-130（MS-11）の指摘 S-8）。
        jframe(&json!({"v":1,"id":3,"method":"wait","params":{"page":page,"condition":{"kind":"text_present","text":"a"},"timeout_ms":100}})),
        // select の値は 1 件ずつ 512 バイトまで（多バイトの境界をまたぐ 512 は受理、513 は拒否）。
        jframe(&json!({"v":1,"id":4,"method":"act","params":{"page":page,"snapshot":"s1","node":0,"expect":{"tag":"select"},"action":{"kind":"select","values":[format!("ab{}", "あ".repeat(170))]}}})),
        jframe(&json!({"v":1,"id":5,"method":"act","params":{"page":page,"snapshot":"s1","node":0,"expect":{"tag":"select"},"action":{"kind":"select","values":["a", format!("abc{}", "あ".repeat(170))]}}})),
        // 上限は値 1 件ごと（合計ではない）。512 バイトの値 2 件は受理する。
        jframe(&json!({"v":1,"id":6,"method":"act","params":{"page":page,"snapshot":"s1","node":0,"expect":{"tag":"select"},"action":{"kind":"select","values":[format!("ab{}", "あ".repeat(170)), format!("cd{}", "あ".repeat(170))]}}})),
    ]
    .concat();
    let r = run_with(&mut h, input);
    assert_eq!(
        r.frames[1]["error"]["kind"], "invalid_params",
        "{}",
        r.frames[1]
    );
    assert!(r.frames[2]["result"].is_object(), "{}", r.frames[2]);
    assert_eq!(
        r.frames[3]["error"]["kind"], "invalid_params",
        "{}",
        r.frames[3]
    );
    assert!(r.frames[4]["result"].is_object(), "{}", r.frames[4]);
    assert_eq!(
        r.frames[5]["error"]["kind"], "invalid_params",
        "{}",
        r.frames[5]
    );
    assert!(r.frames[6]["result"].is_object(), "{}", r.frames[6]);
    assert_eq!(calls.borrow().clone(), vec!["act", "act", "act"]);
}

/// `PROF-7`・TASK-139: 操作モードでないホストは page_cookies を unsupported で返し、ハンドラを呼ばない。
#[test]
fn prof7_page_cookies_is_unsupported_without_interactive() {
    let (r, calls) = run(jframe(&json!({"v":1,"id":5,"method":"page_cookies"})));
    assert_eq!(
        r.frames[1],
        json!({"v":1,"id":5,"error":{"kind":"unsupported","message":"Method is not supported."}})
    );
    assert!(calls.is_empty());
}

/// `PROF-7`・TASK-139: Cookie は順を変えずに応答だけに載せ、ログと `Debug` に値を出さない。
#[test]
fn prof7_page_cookies_keep_order_and_stay_out_of_logs() {
    let (mut h, _) = interactive();
    h.cookies = vec!["k=marker-b; HttpOnly".into(), "k=marker-a".into()];
    let debug = format!("{:?}", h.page_cookies());
    assert!(debug.contains("cookies: 2"), "{debug}");
    assert!(!debug.contains("marker"), "{debug}");
    let r = run_with(
        &mut h,
        jframe(&json!({"v":1,"id":1,"method":"page_cookies"})),
    );
    assert_eq!(
        r.frames[1]["result"],
        json!({
            "page": {"session":"0123456789abcdef0123456789abcdef","doc_seq":3},
            "url": "https://example.com/",
            "cookies": ["k=marker-b; HttpOnly", "k=marker-a"]
        })
    );
    assert!(r.log.contains("method=page_cookies"), "{}", r.log);
    assert!(!r.log.contains("marker"), "{}", r.log);
}

/// `PROF-7`・TASK-139: 件数・1 件の長さ・フレームの上限を超えたら、切り詰めずに値を含まない too_large。
#[test]
fn prof7_page_cookies_over_limits_are_too_large() {
    let line = |n: usize| format!("k={}", "m".repeat(n - 2));
    for (cookies, ok) in [
        (vec![line(8192); 50], true),
        (vec!["k=m".to_owned(); 51], false),
        (vec![line(8193)], false),
        // 制御文字は JSON で 6 バイトに増える。
        (vec!["\u{1}".repeat(8192); 50], false),
    ] {
        let (mut h, _) = interactive();
        h.cookies = cookies;
        let r = run_with(
            &mut h,
            jframe(&json!({"v":1,"id":1,"method":"page_cookies"})),
        );
        if ok {
            assert_eq!(r.frames[1]["result"]["cookies"], json!(h.cookies));
        } else {
            assert_eq!(
                r.frames[1],
                json!({"v":1,"id":1,"error":{"kind":"too_large","message":"Result exceeds the size limit."}})
            );
        }
    }
}

/// RENDER-11・TASK-122: 操作モードのホストは dom_snapshot を載せ、上限を申告し、結果をスキーマの形で返す。
#[test]
fn interactive_host_serves_dom_snapshot() {
    let (mut h, calls) = interactive();
    let input = [
        jframe(&json!({"v":1,"id":1,"method":"load","params":{"url":"https://example.com/"}})),
        jframe(&json!({"v":1,"id":2,"method":"dom_snapshot","params":{}})),
        jframe(&json!({"v":1,"id":3,"method":"dom_snapshot","params":{"page":{"session":"x","doc_seq":1}}})),
    ]
    .concat();
    let r = run_with(&mut h, input);
    let hello = &r.frames[0]["data"];
    assert!(
        hello["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("dom_snapshot"))
    );
    assert_eq!(hello["limits"]["dom_snapshot_html_bytes"], 8_388_608);
    assert_eq!(hello["limits"]["dom_snapshot_frame_bytes"], 12_582_912);
    assert_eq!(hello["limits"]["dom_snapshot_timeout_ms"], 30_000);
    assert_eq!(
        r.frames[1]["result"]["page"],
        json!({"session":"0123456789abcdef0123456789abcdef","doc_seq":3})
    );
    assert_eq!(
        r.frames[2]["result"],
        json!({
            "page": {"session":"0123456789abcdef0123456789abcdef","doc_seq":3},
            "url": "https://example.com/",
            "html": "<html data-fandhe-n=\"0\"></html>",
            "element_count": 1,
            "snapshot": "s1",
            "excluded": {"iframes": 2, "shadow_roots": 0},
            "redacted": 1,
            "sensitive": {"remembered": 1, "nodes": [0]}
        })
    );
    // params を持たない（page を照合しない。設計 §14.2）。
    assert_eq!(r.frames[3]["error"]["kind"], "invalid_params");
    assert_eq!(calls.borrow().clone(), vec!["load", "dom_snapshot"]);
}

/// RENDER-11: 符号化した後のフレーム長が 12 MiB を超える dom_snapshot は、切り詰めずに too_large。
/// ハンドラの取得は取り消し（返していない取得の要素を操作させない。`SEC-5`・#1726）、次の要求は続けて処理する。
#[test]
fn dom_snapshot_over_frame_limit_is_too_large() {
    let (mut h, calls) = interactive();
    // `"` は JSON で 2 バイトに増えるため、HTML の上限（8 MiB）内でもフレームは 12 MiB を超える。
    h.html = "\"".repeat(7 * 1024 * 1024);
    let input = [
        jframe(&json!({"v":1,"id":1,"method":"dom_snapshot"})),
        jframe(&json!({"v":1,"id":2,"method":"visibility","params":{"selector":"a"}})),
    ]
    .concat();
    let r = run_with(&mut h, input);
    assert_eq!(
        r.frames[1],
        json!({"v":1,"id":1,"error":{"kind":"too_large","message":"Result exceeds the size limit."}})
    );
    assert_eq!(r.frames[2]["result"]["visible"], true);
    assert_eq!(
        *calls.borrow(),
        vec!["dom_snapshot", "discard_snapshot", "visibility"]
    );
}

/// `RENDER-10`・`RENDER-11`・`AISNAP-18`・TASK-121・TASK-122・TASK-126・MS-10・MS-11: 操作モードの契約 fixture（`interactive/` の dom_snapshot・act・wait の要求）を
/// ホストへ通す。正常な要求は対応するハンドラを呼び、不正な要求は `expected_response`（invalid_params）を返してハンドラを呼ばない。
#[test]
fn interactive_request_fixtures_match_host_behavior() {
    let dir = fixture_dir().join("interactive");
    let mut seen = std::collections::BTreeMap::new();
    for e in std::fs::read_dir(&dir).unwrap() {
        let path = e.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        let Some(method) = ["dom-snapshot", "act", "wait", "page-cookies"]
            .into_iter()
            .find(|m| name.starts_with(&format!("request-{m}-")))
        else {
            continue;
        };
        let fx: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let (mut h, calls) = interactive();
        let r = run_with(&mut h, jframe(&fx["message"]));
        let call = method.replace('-', "_");
        match fx["expect"].as_str().unwrap() {
            "valid" => {
                assert!(
                    r.frames[1].get("result").is_some(),
                    "{name}: {}",
                    r.frames[1]
                );
                assert_eq!(calls.borrow().clone(), vec![call.as_str()], "{name}");
            }
            _ => {
                // 不正な要求の応答は fixture の `expected_response` と一致させる（kind だけでなく message・id まで）。
                let expected = fx
                    .get("expected_response")
                    .unwrap_or_else(|| panic!("{name}: invalid fixture without expected_response"));
                assert_eq!(
                    expected["error"]["kind"], "invalid_params",
                    "{name}: fixture must expect invalid_params"
                );
                assert_eq!(r.frames.get(1), Some(expected), "{name}");
                assert!(calls.borrow().is_empty(), "{name}");
            }
        }
        *seen.entry(method).or_insert(0) += 1;
    }
    assert!(seen.get("dom-snapshot") >= Some(&2), "{seen:?}");
    assert!(seen.get("act") >= Some(&10), "{seen:?}");
    assert!(seen.get("wait") >= Some(&3), "{seen:?}");
    assert!(seen.get("page-cookies") >= Some(&2), "{seen:?}");
}

/// TASK-126: 操作モードのホストの hello は、fixture `hello-interactive-ok` と同じ capabilities・limits を申告する。
#[test]
fn interactive_hello_matches_fixture() {
    let (mut h, _calls) = interactive();
    let r = run_with(&mut h, Vec::new());
    let fx = load_fixture("interactive/hello-interactive-ok.json");
    // capabilities は集合として比べる（並びは契約に含めない）。
    let set = |v: &Value| {
        v.as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap().to_owned())
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(
        set(&r.frames[0]["data"]["capabilities"]),
        set(&fx["message"]["data"]["capabilities"])
    );
    assert_eq!(
        r.frames[0]["data"]["limits"],
        fx["message"]["data"]["limits"]
    );
}

/// TASK-129・`AISNAP-18`・MS-11: 実ハンドラ（`ServoHandler` の操作モード）の hello は、契約 fixture
/// `hello-interactive-current` と同じ capabilities（集合）・limits を申告する（`wait` はまだ載せない。#1653）。
#[test]
fn servo_handler_interactive_hello_matches_current_fixture() {
    let h = crate::page::ServoHandler::new(None, true);
    let msg = hello_message(h.capabilities(), h.features());
    let fx = load_fixture("interactive/hello-interactive-current.json");
    let set = |v: &Value| {
        v.as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap().to_owned())
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(
        set(&msg["data"]["capabilities"]),
        set(&fx["message"]["data"]["capabilities"])
    );
    assert_eq!(msg["data"]["limits"], fx["message"]["data"]["limits"]);
}

/// TASK-129・`AISNAP-18`・MS-11: `wait_timeout_max_ms` は `wait` を載せるホストだけが申告する（`act` の有無に連動させない）。
#[test]
fn hello_declares_wait_limit_only_with_wait() {
    let limit =
        |caps: &[Method]| hello_message(caps, &[])["data"]["limits"]["wait_timeout_max_ms"].clone();
    assert_eq!(
        limit(&[Method::Load, Method::DomSnapshot, Method::Act]),
        Value::Null
    );
    assert_eq!(
        limit(&[Method::Load, Method::Wait]),
        json!(WAIT_TIMEOUT_MAX_MS)
    );
}

/// チャネルから届いたバイト列を順に読ませる入力（送り手が捨てられたら EOF）。要求を待つ間の経路の試験用（#1708）。
struct ChanReader {
    rx: mpsc::Receiver<Vec<u8>>,
    buf: Cursor<Vec<u8>>,
}

impl std::io::Read for ChanReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let n = self.buf.read(out)?;
            if n > 0 || out.is_empty() {
                return Ok(n);
            }
            match self.rx.recv() {
                Ok(b) => self.buf = Cursor::new(b),
                Err(_) => return Ok(0),
            }
        }
    }
}

/// `idle` が `loads` 回目の `load` の後に呼ばれるまで待つ（期限 10 秒。過ぎたら失敗）。
fn wait_idle(rx: &mpsc::Receiver<usize>, loads: usize) {
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let left = until.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(n) if n == loads => return,
            Ok(_) => {}
            Err(e) => panic!("idle was not called after {loads} load(s): {e:?}"),
        }
    }
}

/// `AISNAP-18` の前提・`RENDER-3`・#1708: 要求を待つ間は `idle` が呼ばれ、その後に届いた要求は従来どおり処理され、
/// 入力が閉じれば `InputClosed` で終わる。要求は `idle` が呼ばれたのを見てから送る（固定の待ちに頼らない）。
#[test]
fn idle_runs_while_waiting_and_frames_still_flow() {
    let (mut h, calls) = FakeHandler::new();
    let (idle_tx, idle_rx) = mpsc::channel();
    h.idle_tx = Some(idle_tx);
    let (frame_tx, frame_rx) = mpsc::channel();
    let feeder = std::thread::spawn(move || {
        wait_idle(&idle_rx, 0);
        frame_tx
            .send(jframe(&load_req("https://example.com/a")))
            .unwrap();
        // 応答の後も待つ間は回る。
        wait_idle(&idle_rx, 1);
    });
    let input = ChanReader {
        rx: frame_rx,
        buf: Cursor::new(Vec::new()),
    };
    let mut out = Vec::new();
    let mut log = Vec::new();
    let outcome = serve(input, &mut out, &mut h, &mut log);
    feeder.join().expect("feeder");
    assert_eq!(outcome, ServeOutcome::InputClosed);
    let frames = split_frames(&out);
    assert_eq!(frames.len(), 2, "{frames:?}");
    assert_eq!(
        frames[1],
        json!({"v":1,"id":1,"result":{"final_url":"https://example.com/","status":200}})
    );
    assert_eq!(*calls.borrow(), vec!["load"]);
}

/// `AISNAP-18` の前提・`RENDER-3`・#1708: `next_frame` は待つ間 `idle` を回し、届いたフレームをそのまま返す。
/// 読み取りスレッドが結果を渡さずに消えた（送り手の破棄）ときは `Io(Other)` を返し、待ち続けない。
#[test]
fn next_frame_idles_then_returns_frame_and_reports_reader_loss() {
    let (mut h, _) = FakeHandler::new();
    let (idle_tx, idle_rx) = mpsc::channel();
    h.idle_tx = Some(idle_tx);
    let (tx, rx) = mpsc::sync_channel::<FrameResult>(0);
    let feeder = std::thread::spawn(move || {
        wait_idle(&idle_rx, 0);
        tx.send(Ok(Some(b"frame".to_vec()))).unwrap();
        wait_idle(&idle_rx, 0);
    });
    assert!(matches!(next_frame(&rx, &mut h), Ok(Some(f)) if f == b"frame"));
    assert!(matches!(
        next_frame(&rx, &mut h),
        Err(FrameError::Io(IoErrorKind::Other))
    ));
    feeder.join().expect("feeder");
}

/// AISNAP-17・#1631: `fill` の `sensitive` は真偽値だけを受け、ハンドラへ渡す（省略は偽）。他の型は invalid_params で、
/// ハンドラを呼ばない。
#[test]
fn interactive_fill_passes_sensitive_flag() {
    let page = json!({"session":"s","doc_seq":1});
    let act = |id: u64, action: Value| {
        jframe(
            &json!({"v":1,"id":id,"method":"act","params":{"page":page,"snapshot":"s1","node":0,"expect":{"tag":"input"},"action":action}}),
        )
    };
    let (mut h, calls) = interactive();
    let input = [
        act(1, json!({"kind":"fill","text":"a","sensitive":true})),
        act(2, json!({"kind":"fill","text":"a","sensitive":false})),
        act(3, json!({"kind":"fill","text":"a"})),
        act(4, json!({"kind":"fill","text":"a","sensitive":"yes"})),
    ]
    .concat();
    let r = run_with(&mut h, input);
    assert_eq!(
        r.frames[4]["error"]["kind"], "invalid_params",
        "{}",
        r.frames[4]
    );
    assert_eq!(calls.borrow().clone(), vec!["act_sensitive", "act", "act"]);
}

/// `load_frozen`・`inspect_dom` を載せる偽ハンドラ。受けた写しの長さ・入口の呼び出し（検証を通った要求のメソッド）・
/// 撮影の `doc_seq`・取り消しの回数を記録し、文書番号 7 を返す。`inspect_dom` は `attr` の長さの値を 1 つ持つ要素を返す。
#[derive(Default)]
struct FrozenHandler {
    html_lens: Vec<usize>,
    begins: Vec<Option<Method>>,
    shot_seqs: Vec<Option<u64>>,
    discards: usize,
    attr: usize,
}

impl Handler for FrozenHandler {
    fn capabilities(&self) -> &'static [Method] {
        &[
            Method::Screenshot,
            Method::LoadFrozen,
            Method::InspectDom,
            Method::MeasureFrozen,
        ]
    }
    fn load(&mut self, _p: &LoadParams) -> Result<LoadResult, HandlerError> {
        Err(HandlerError(ErrorKind::Unsupported))
    }
    fn screenshot(&mut self, p: &ScreenshotParams) -> Result<ScreenshotResult, HandlerError> {
        self.shot_seqs.push(p.doc_seq);
        Err(HandlerError(ErrorKind::Stale))
    }
    fn inspect_dom(&mut self) -> Result<InspectDomResult, HandlerError> {
        Ok(InspectDomResult {
            doc_seq: 7,
            elements: vec![
                InspectedElement {
                    ns: Some("http://www.w3.org/1999/xhtml".to_owned()),
                    name: "a".to_owned(),
                    attrs: vec![("href".to_owned(), "x".repeat(self.attr))],
                },
                InspectedElement {
                    ns: None,
                    name: "b".to_owned(),
                    attrs: vec![],
                },
            ],
            frames: 1,
            shadow_roots: 2,
        })
    }
    /// 契約 fixture `frozen/response-measure-frozen-ok` の値。`attr` が 0 でなければ、その件数の要素を足す。
    /// `scroll` があれば、0.5px 手前で止まったことにする。
    fn measure_frozen(
        &mut self,
        _doc_seq: u64,
        scroll: Option<[u64; 2]>,
    ) -> Result<Measured, HandlerError> {
        let style = |display: &str, cursor: Option<&str>, edges| MeasuredStyle {
            display: Some(display.to_owned()),
            visibility: Some("visible".to_owned()),
            cursor: cursor.map(str::to_owned),
            edges,
        };
        let element = |style, rect| MeasuredElement { style, rect };
        let mut edges = [0.0; 12];
        edges[..4].fill(8.0);
        let mut elements = vec![
            element(0, Some([8.0, 8.0, 1264.0, 18.5])),
            element(1, None),
            element(2, Some([-4.5, 20.0, 30.0, 10.0])),
        ];
        elements.extend((0..self.attr).map(|_| element(1, None)));
        Ok(Measured {
            styles: vec![
                style("block", Some("auto"), Some(edges)),
                style("none", Some("auto"), None),
                style("inline-block", None, None),
            ],
            elements,
            scroll: scroll.map(|[x, y]| [x as f64, y as f64 - 0.5]),
            document_size: Some([1280.0, 2000.0]),
        })
    }
    fn discard_snapshot(&mut self) {
        self.discards += 1;
    }
    fn visibility(&mut self, _p: &SelectorParams) -> Result<VisibilityResult, HandlerError> {
        Err(HandlerError(ErrorKind::Unsupported))
    }
    fn bounding_box(&mut self, _p: &SelectorParams) -> Result<BoundingBoxResult, HandlerError> {
        Err(HandlerError(ErrorKind::Unsupported))
    }
    fn load_frozen(&mut self, p: &LoadFrozenParams) -> Result<u64, HandlerError> {
        self.html_lens.push(p.html.len());
        Ok(7)
    }
    fn begin_request(&mut self, method: Option<Method>) {
        self.begins.push(method);
    }
}

/// TASK-135・`CDP-8`（設計 `cdp-screenshot-frozen-render.md`「撮る流れ」の 9）: 入口はすべての要求で呼ばれ、
/// 検証を通った要求だけがメソッドを持つ。検証で断った撮影（空のセレクタ・`full_page` とセレクタの併用）は `None` で、
/// `load_frozen` のページはそこで閉じる。
#[test]
fn begin_request_marks_only_valid_screenshots() {
    let shot = |id: u64, params: Value| {
        jframe(&json!({"v":1,"id":id,"method":"screenshot","params":params}))
    };
    let input = [
        shot(1, json!({})),
        shot(2, json!({"selector": ""})),
        shot(3, json!({"full_page": true, "selector": "#a"})),
        jframe(&json!({"v":1,"id":4,"method":"visibility","params":{"selector":"#a"}})),
    ]
    .concat();
    let mut h = FrozenHandler::default();
    let r = run_with(&mut h, input);
    assert_eq!(
        r.frames[2]["error"]["kind"], "invalid_params",
        "{}",
        r.frames[2]
    );
    assert_eq!(
        r.frames[3]["error"]["kind"], "invalid_params",
        "{}",
        r.frames[3]
    );
    assert_eq!(
        h.begins,
        vec![
            Some(Method::Screenshot),
            None,
            None,
            Some(Method::Visibility)
        ]
    );
}

/// TASK-135・S-3・S-4（設計 `cdp-screenshot-frozen-render.md` の流れ 6・8）: `inspect_dom` は params を持たず、要素
/// （名前空間なしは null）と数を返す。撮影の `doc_seq` は 0 以上の整数だけを受けてハンドラへ渡す。
#[test]
fn inspect_dom_and_screenshot_doc_seq_are_validated() {
    let req = |id: u64, method: &str, params: Value| {
        jframe(&json!({"v":1,"id":id,"method":method,"params":params}))
    };
    let input = [
        req(1, "inspect_dom", json!({})),
        req(2, "inspect_dom", json!({"doc_seq": 7})),
        req(3, "screenshot", json!({"doc_seq": 7})),
        req(4, "screenshot", json!({"doc_seq": -1})),
        req(5, "screenshot", json!({"doc_seq": "7"})),
        req(6, "screenshot", json!({})),
    ]
    .concat();
    let mut h = FrozenHandler::default();
    let r = run_with(&mut h, input);
    assert_eq!(
        r.frames[1],
        json!({"v":1,"id":1,"result":{
            "doc_seq": 7,
            "elements": [
                {"ns": "http://www.w3.org/1999/xhtml", "name": "a", "attrs": [["href", ""]]},
                {"ns": null, "name": "b", "attrs": []}
            ],
            "frames": 1,
            "shadow_roots": 2
        }})
    );
    let kinds: Vec<&Value> = r.frames[2..].iter().map(|f| &f["error"]["kind"]).collect();
    assert_eq!(
        kinds,
        vec![
            "invalid_params",
            "stale",
            "invalid_params",
            "invalid_params",
            "stale"
        ]
    );
    assert_eq!(h.shot_seqs, vec![Some(7), None]);
}

/// TASK-135・`CDP-8`: 契約 fixture（`frozen/` の要求）をホストへ通す。正常な要求は検証を通って入口にメソッドが渡り、
/// 不正な要求は `expected_response`（invalid_params）と同じ応答を返して入口にメソッドを渡さない。
#[test]
fn frozen_request_fixtures_match_host_behavior() {
    let mut seen = 0;
    for e in std::fs::read_dir(fixture_dir().join("frozen")).unwrap() {
        let path = e.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        if !name.starts_with("request-") {
            continue;
        }
        let fx: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let method = Method::from_name(fx["method"].as_str().unwrap()).unwrap();
        let mut h = FrozenHandler::default();
        let r = run_with(&mut h, jframe(&fx["message"]));
        if fx["expect"] == "valid" {
            assert_eq!(h.begins, vec![Some(method)], "{name}: {}", r.frames[1]);
        } else {
            assert_eq!(r.frames.get(1), Some(&fx["expected_response"]), "{name}");
            assert_eq!(h.begins, vec![None], "{name}");
        }
        seen += 1;
    }
    assert!(seen >= 8, "{seen}");
}

/// TASK-135: 実ハンドラ（`ServoHandler` の静的モード）の hello は、契約 fixture `frozen/hello-frozen-current` と
/// 同じ capabilities（集合）・limits を申告する。
#[test]
fn servo_handler_static_hello_matches_frozen_fixture() {
    let h = crate::page::ServoHandler::new(None, false);
    let msg = hello_message(h.capabilities(), h.features());
    let fx = load_fixture("frozen/hello-frozen-current.json");
    let set = |v: &Value| {
        v.as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap().to_owned())
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(
        set(&msg["data"]["capabilities"]),
        set(&fx["message"]["data"]["capabilities"])
    );
    assert_eq!(msg["data"]["limits"], fx["message"]["data"]["limits"]);
}

/// TASK-135: 応答フレームが上限（12 MiB）を超える `inspect_dom` は切り詰めず `too_large` にし、ハンドラに取り消させる
/// （返していない検査の後に `load_frozen` のページを撮らせない）。
#[test]
fn oversized_inspect_dom_is_too_large_and_discarded() {
    let mut h = FrozenHandler {
        attr: MAX_INSPECT_DOM_FRAME_BYTES,
        ..FrozenHandler::default()
    };
    let r = run_with(
        &mut h,
        jframe(&json!({"v":1,"id":1,"method":"inspect_dom","params":{}})),
    );
    assert_eq!(r.frames[1]["error"]["kind"], "too_large", "{}", r.frames[1]);
    assert_eq!(h.discards, 1);
}

/// TASK-135・`CDP-8`（設計 `cdp-element-screenshot.md`）: `measure_frozen` の応答は契約 fixture と同じ形で、応答フレームが
/// 上限を超えたら切り詰めず `too_large` にする。
#[test]
fn measure_frozen_response_matches_fixture_and_is_not_truncated() {
    // 数は 8 と 8.0 を同じとみなす。
    fn floats(v: &Value) -> Value {
        match v {
            Value::Number(n) => json!(n.as_f64()),
            Value::Array(a) => a.iter().map(floats).collect(),
            Value::Object(o) => o.iter().map(|(k, v)| (k.clone(), floats(v))).collect(),
            v => v.clone(),
        }
    }
    for case in ["ok", "scroll"] {
        let req = load_fixture(&format!("frozen/request-measure-frozen-{case}.json"));
        let res = load_fixture(&format!("frozen/response-measure-frozen-{case}.json"));
        let r = run_with(&mut FrozenHandler::default(), jframe(&req["message"]));
        assert_eq!(floats(&r.frames[1]), floats(&res["message"]), "{case}");
    }
    let mut h = FrozenHandler {
        attr: MAX_INSPECT_DOM_FRAME_BYTES / 4,
        ..FrozenHandler::default()
    };
    let req = json!({"v":1,"id":3,"method":"measure_frozen","params":{"doc_seq":3}});
    let r = run_with(&mut h, jframe(&req));
    assert_eq!(r.frames[1]["error"]["kind"], "too_large", "{}", r.frames[1]);
}

/// `html` を base64 にした `load_frozen` の要求。
fn frozen_req(html_b64: &str) -> Value {
    json!({"v":1,"id":1,"method":"load_frozen","params":{"url":"http://127.0.0.1:1/p","html":html_b64}})
}

/// base64 の符号化（試験の入力を作るためだけ）。
fn b64(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in bytes.chunks(3) {
        let n = c
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            s.push(if i <= c.len() {
                A[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    s
}

/// TASK-135・`CDP-8`: 要求フレームの上限は `load_frozen` を載せるホストの `load_frozen` だけ広がる（HTML 8 MiB の
/// base64 に通常の上限を足した大きさ）。ほかの要求は 64 KiB のまま。長さは本体を読む前に検査する。
#[test]
fn load_frozen_widens_frame_limit_only_for_itself() {
    assert_eq!(MAX_LOAD_FROZEN_HTML_BASE64_BYTES, 11_184_812);
    assert_eq!(MAX_LOAD_FROZEN_FRAME_BYTES, 11_250_348);
    // 8 MiB ちょうどの写しは受ける。
    let html = vec![b'a'; MAX_LOAD_FROZEN_HTML_BYTES];
    let mut h = FrozenHandler::default();
    let r = run_with(&mut h, jframe(&frozen_req(&b64(&html))));
    assert_eq!(r.frames[1], json!({"v":1,"id":1,"result":{"doc_seq":7}}));
    assert_eq!(h.html_lens, vec![MAX_LOAD_FROZEN_HTML_BYTES]);
    // 64 KiB を超えるほかの要求は違反（ハンドラを呼ばない）。
    let pad = "a".repeat(MAX_REQUEST_FRAME_BYTES);
    let big = json!({"v":1,"id":2,"method":"visibility","params":{"selector":pad}});
    let r = run_with(&mut FrozenHandler::default(), jframe(&big));
    assert_eq!(
        r.outcome,
        ServeOutcome::ProtocolViolation("frame length exceeds limit")
    );
    assert_eq!(r.frames.len(), 1);
    // 上限を超える長さは本体を読む前に違反。
    let over = u32::try_from(MAX_LOAD_FROZEN_FRAME_BYTES + 1).unwrap();
    let r = run_with(&mut FrozenHandler::default(), over.to_le_bytes().to_vec());
    assert_eq!(
        r.outcome,
        ServeOutcome::ProtocolViolation("frame length exceeds limit")
    );
    // 載せないホストでは 64 KiB を超える `load_frozen` も違反。
    let r = run_with(
        &mut UnimplementedHandler,
        jframe(&frozen_req(&b64(&[b'a'; 70_000]))),
    );
    assert_eq!(
        r.outcome,
        ServeOutcome::ProtocolViolation("frame length exceeds limit")
    );
}

/// TASK-135・`CDP-8`: `load_frozen` の params は `url`・`html` だけで、`html` は 8 MiB 以下の UTF-8 を厳密な base64 にしたもの。
#[test]
fn load_frozen_params_are_validated() {
    let ok = |v: Value| {
        let mut h = FrozenHandler::default();
        let r = run_with(&mut h, jframe(&v));
        (r.frames[1].clone(), h.html_lens)
    };
    let (resp, lens) = ok(frozen_req(&b64("<p>あ</p>".as_bytes())));
    assert_eq!(resp["result"]["doc_seq"], 7);
    assert_eq!(lens, vec!["<p>あ</p>".len()]);
    let req = |params: Value| json!({"v":1,"id":1,"method":"load_frozen","params":params});
    for bad in [
        req(json!({"url":"http://127.0.0.1:1/p"})),
        req(json!({"html":"PHA+"})),
        req(json!({"url":"http://127.0.0.1:1/p","html":"PHA+","timeout_ms":1})),
        req(json!({"url":"file:///p","html":"PHA+"})),
        req(json!({"url":"http://127.0.0.1:1/p","html":"PHA"})),
        req(json!({"url":"http://127.0.0.1:1/p","html":1})),
        frozen_req(&b64(&[0xff, 0xfe])),
        frozen_req(&b64(&vec![b'a'; MAX_LOAD_FROZEN_HTML_BYTES + 1])),
    ] {
        let (resp, lens) = ok(bad.clone());
        let shown: String = bad.to_string().chars().take(120).collect();
        assert_eq!(resp["error"]["kind"], "invalid_params", "{shown}");
        assert!(lens.is_empty(), "{shown}");
    }
}
