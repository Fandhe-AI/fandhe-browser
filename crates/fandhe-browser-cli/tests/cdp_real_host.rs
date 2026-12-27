//! CDP・AI API の要求から実 Servo ホストまでを通す結合テスト（`PROF-7`・TASK-116・MS-3・#1811 と、`CDP-8`・`SEC-2`・TASK-135・MS-12・#1874
//! と、`PROF-7`・TASK-139・MS-11・#1622 と、`CLI-1`・`RENDER-3`・TASK-134・MS-12・#1959・#1960 と、`RENDER-9`・`AISNAP-19`・#1964）。
//!
//! cdp は render に依存できないため、両方に依存する cli に置く。ホストバイナリが要るため `test = false` で、`servo-host-ubuntu` が
//! 明示実行する。`FANDHE_BROWSER_RENDER_HOST` が無ければ失敗する（飛ばさない）。JS ワーカーの役を兼ねるため独自の `main` を持つ。

#[path = "../../fandhe-browser-render/tests/support/context_server.rs"]
mod context_server;
#[path = "../../fandhe-browser-cdp/tests/script_harness/fixture.rs"]
mod fixture;
#[path = "../../fandhe-browser-render/tests/support/interactive_host.rs"]
mod interactive_host;
#[path = "cdp_real_host/launch.rs"]
mod launch;
#[path = "cdp_real_host/login.rs"]
mod login;

use std::future::Future;
use std::pin::Pin;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use fandhe_browser_cdp::test_support::RuntimeDispatcher;
use fandhe_browser_cdp::{BrowserContextId, CdpState, SessionId, TargetId, TargetKind};
use fandhe_browser_core::render::FrozenArea;
use fandhe_browser_core::{
    AppState, Config, PageScriptExecutor, PageScriptHandle, ScriptContextHandle, base64,
};
use fandhe_browser_profile::Profile;
use fandhe_browser_render::host_process::{
    HOST_BINARY_ENV, HostProcessConfig, HostTimeouts, resolve_host_binary,
};
use fandhe_browser_render::host_renderer::{HostRenderer, HostRendererConfig};
use serde_json::{Value, json};

fn main() -> ExitCode {
    if let Some(code) = fandhe_browser_core::run_js_worker_if_requested() {
        return code;
    }
    let dir = fandhe_browser_profile::test_base_dir()
        .join(format!("fandhe-cdp-real-host-{}", std::process::id()));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    println!("case: PROF-7 separate browser contexts");
    rt.block_on(prof7_cdp_screenshots_are_separate_per_browser_context(
        Cdp::new(&dir),
    ));
    println!("case: CDP-8 elements outside the viewport");
    rt.block_on(cdp8_elements_outside_the_viewport(Cdp::new(&dir)));
    println!("case: RENDER-9 login page with a filled password");
    rt.block_on(render9_login_page_is_captured_blank(Cdp::new(&dir)));
    println!("case: CDP-8 document size");
    rt.block_on(cdp8_document_size_matches_full_page(Cdp::new(&dir)));
    println!("case: PROF-7 saved login");
    rt.block_on(login::prof7_login_is_kept_until_cleared(&dir.join("login")));
    println!("case: RENDER-3 CLI screenshot of an allowed target");
    render3_cli_screenshot_reaches_allowed_target(&dir.join("shot"));
    println!("case: RENDER-8 CLI screenshot at two viewport sizes");
    render8_cli_screenshot_follows_viewport(&dir.join("viewport"));
    println!("case: CDP-8 launch with an allowed target");
    launch::cdp8_launch_captures_allowed_target(&dir.join("launch"));
    let _ = std::fs::remove_dir_all(&dir);
    println!("cdp_real_host: all cases passed");
    ExitCode::SUCCESS
}

/// `CLI-1`・`RENDER-3`・`SEC-2`・TASK-134・MS-12: `screenshot --allowed-target` で、一覧に載せたループバックのページを実ホストで撮れる。
/// ページの画像も egress プロキシを通って届く。
fn render3_cli_screenshot_reaches_allowed_target(dir: &std::path::Path) {
    let srv = context_server::ContextServer::start();
    let url = srv.url();
    let output = dir.join("listed.png");
    std::fs::create_dir_all(dir).expect("dir");
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_fandhe-browser"))
        .args([
            "screenshot",
            "--allowed-target",
            url.trim_end_matches('/'),
            &url,
        ])
        .arg(&output)
        .env_remove("FANDHE_BROWSER_CONFIG")
        .output()
        .expect("cli");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.trim_end().ends_with(&format!(" url={url}")),
        "{stdout}"
    );
    let png = std::fs::read(&output).expect("png");
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"), "not a PNG");
    srv.assert_requests(false);
}

/// `CLI-1`・`RENDER-8`・TASK-133・MS-12: `screenshot --viewport` で、画像の大きさと折り返しが指定した幅になる。指定なしは 1280x800。
/// 200x300 の箱 24 個は、幅 390 で 1 列（24 段）、幅 1280 で 6 列（4 段）に並ぶ。
fn render8_cli_screenshot_follows_viewport(dir: &std::path::Path) {
    let boxes = "<i></i>".repeat(24);
    let html = format!(
        "<!doctype html><title>wrap</title><style>body{{margin:0}}i{{float:left;width:200px;height:300px;background:teal}}\
         #grid{{display:flow-root}}</style><div id=grid>{boxes}</div>"
    );
    let srv = fixture::start_fixture_server(vec![fixture::FixtureRoute::html("/", &html)]);
    let url = srv.url("/");
    std::fs::create_dir_all(dir).expect("dir");
    let cases = [
        ("", "width=1280 height=800 "),
        ("--viewport 390x844", "width=390 height=844 "),
        ("--viewport 1280x720", "width=1280 height=720 "),
        ("--viewport 390x844 --full-page", "width=390 height=7200 "),
        ("--viewport 1280x720 --full-page", "width=1280 height=1200 "),
        (
            "--viewport 390x844 --selector #grid",
            "width=390 height=7200 ",
        ),
    ];
    for (i, (options, expected)) in cases.into_iter().enumerate() {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_fandhe-browser"))
            .args(["screenshot", "--allowed-target", url.trim_end_matches('/')])
            .args(options.split_whitespace())
            .arg(&url)
            .arg(dir.join(format!("{i}.png")))
            .env_remove("FANDHE_BROWSER_CONFIG")
            .output()
            .expect("cli");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{options:?} {stderr}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.starts_with(expected), "{options:?} {stdout}");
        println!("  {options:?}: {expected}");
    }
}

struct TokioExecutor;

impl PageScriptExecutor for TokioExecutor {
    fn block_on<'a>(&self, future: Pin<Box<dyn Future<Output = ()> + 'a>>) -> std::io::Result<()> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(future);
        Ok(())
    }
}

/// 実 Servo ホストにつながる CDP の状態。
struct Cdp {
    state: Arc<CdpState>,
    dispatcher: RuntimeDispatcher,
}

impl Cdp {
    fn new(profile: &std::path::Path) -> Self {
        let host = std::env::var_os(HOST_BINARY_ENV);
        let host = resolve_host_binary(None, host.as_deref(), None).expect("host binary");
        // ビルド直後の最初の起動は遅いことがあるため、起動の期限を延ばす。
        let timeouts = HostTimeouts::default().with_handshake(Duration::from_secs(60));
        let renderer = HostRenderer::new(
            HostRendererConfig::new(HostProcessConfig::new(host).with_timeouts(timeouts))
                .with_allow_private_network_access(true),
        );
        let profile = Arc::new(Profile::open(profile).expect("profile"));
        let config = Config::from_toml_str("[js]\nexecute_page_scripts = true\n").expect("config");
        let app = AppState::new(profile, Arc::new(renderer))
            .with_script_contexts(ScriptContextHandle::new(config.js()))
            .with_page_scripts(PageScriptHandle::new(config.js(), Arc::new(TokioExecutor)));
        Self {
            state: Arc::new(CdpState::new(Arc::new(app))),
            dispatcher: RuntimeDispatcher::new().expect("dispatcher"),
        }
    }

    fn page(&self, context: &BrowserContextId) -> (TargetId, SessionId) {
        let registry = self.state.registry();
        let target = registry
            .create_target_in(context, TargetKind::Page, "about:blank")
            .expect("target");
        let session = registry.attach(&target).expect("attach");
        (target, session)
    }

    /// 応答を返す。
    async fn call(&self, session: &SessionId, method: &str, params: Value) -> Value {
        let request =
            json!({"id": 1, "method": method, "sessionId": session.as_str(), "params": params});
        self.dispatcher
            .dispatch(&self.state, &request.to_string())
            .await
            .iter()
            .map(|f| serde_json::from_str::<Value>(f).expect("json"))
            .find(|f| f["id"] == 1)
            .expect("response")
    }

    /// 応答の `result`（成功を要求する）。
    async fn ok(&self, session: &SessionId, method: &str, params: Value) -> Value {
        let mut response = self.call(session, method, params).await;
        assert!(response["error"].is_null(), "{method}: {response}");
        response["result"].take()
    }
}

async fn prof7_cdp_screenshots_are_separate_per_browser_context(cdp: Cdp) {
    let srv = context_server::ContextServer::start();
    let registry = cdp.state.registry();
    let default = registry.default_browser_context();
    let [a, b] = [(); 2].map(|()| registry.create_browser_context().expect("context"));
    let steps: [(&BrowserContextId, bool); 6] = [
        (&a, false),
        (&a, true),
        (&b, false),
        (&default, false),
        (&default, true),
        (&a, false),
    ];
    for (context, reused) in steps {
        let (_, session) = cdp.page(context);
        let url = json!({"url": srv.url()});
        cdp.ok(&session, "Page.navigate", url).await;
        let png = json!({"format": "png"});
        cdp.ok(&session, "Page.captureScreenshot", png).await;
        srv.assert_requests(reused);
    }
}

/// ログイン画面。`{}` に 2 つ目の欄の属性を入れる（伏せる欄は赤い文字）。
const LOGIN: &str = "<!doctype html><html><head><title>login</title><style>body{margin:0}\
input{display:block;box-sizing:border-box;width:600px;height:100px;margin:0;padding:0;border:0;font:60px monospace}\
.s{color:#f00}</style></head><body><form><input name=user value=alice><input class=s {}></form></body></html>";

/// `RENDER-9`・`AISNAP-19`・`CDP-8`・`RENDER-11`・TASK-134・MS-12・#1964: Playwright の大きさで、値を入れたパスワード欄のある
/// ログイン画面を撮ると、その欄を空にした画面と同じ画素になる（同じ値をふつうの欄に入れた画面とは違う）。isolated world の
/// 矩形も取れる。伏せる `textarea`・`select`・判定できない欄のある文書は `-32000` で画像を返さない。
async fn render9_login_page_is_captured_blank(cdp: Cdp) {
    let long = format!("autocomplete=\"{}\" value=WWWW", "x ".repeat(1024));
    let pages = [
        (
            "/login",
            "type=password autocomplete=current-password value=WWWW",
        ),
        ("/empty", "type=password autocomplete=current-password"),
        ("/plain", "value=WWWW"),
        ("/unknown", long.as_str()),
    ];
    let mut routes: Vec<_> = pages
        .iter()
        .map(|(path, attrs)| fixture::FixtureRoute::html(path, &LOGIN.replace("{}", attrs)))
        .collect();
    let textarea = LOGIN.replace(
        "<input class=s {}>",
        "<textarea autocomplete=cc-number></textarea>",
    );
    let select = LOGIN.replace(
        "<input class=s {}>",
        "<select autocomplete=cc-exp></select>",
    );
    routes.push(fixture::FixtureRoute::html("/textarea", &textarea));
    routes.push(fixture::FixtureRoute::html("/select", &select));
    let srv = fixture::start_fixture_server(routes);
    let (target, session) = cdp.page(&cdp.state.registry().default_browser_context());
    let angle = json!({"angle": 0, "type": "landscapePrimary"});
    let playwright = json!({"mobile": false, "width": 1280, "height": 720, "screenWidth": 1280, "screenHeight": 720,
        "deviceScaleFactor": 1, "screenOrientation": angle});
    cdp.ok(&session, "Emulation.setDeviceMetricsOverride", playwright)
        .await;
    let png = json!({"format": "png"});
    let mut shots = Vec::new();
    for path in ["/login", "/empty", "/plain"] {
        cdp.ok(&session, "Page.navigate", json!({"url": srv.url(path)}))
            .await;
        shots.push(
            cdp.ok(&session, "Page.captureScreenshot", png.clone())
                .await["data"]
                .take(),
        );
    }
    assert_eq!(shots[0], shots[1], "the filled password is drawn blank");
    assert_ne!(
        shots[0], shots[2],
        "a plain field with the same value is drawn"
    );

    cdp.ok(&session, "Page.navigate", json!({"url": srv.url("/login")}))
        .await;
    let world = json!({"frameId": target.as_str(), "worldName": "u"});
    let world = cdp.ok(&session, "Page.createIsolatedWorld", world).await;
    let rect = "(r => [r.x, r.y, r.width, r.height])(document.querySelector('.s').getBoundingClientRect())";
    let params = json!({"expression": rect, "returnByValue": true, "contextId": world["executionContextId"]});
    let rect = cdp.ok(&session, "Runtime.evaluate", params).await;
    assert_eq!(rect["result"]["value"], json!([0, 100, 600, 100]), "{rect}");

    for path in ["/textarea", "/select", "/unknown"] {
        cdp.ok(&session, "Page.navigate", json!({"url": srv.url(path)}))
            .await;
        let response = cdp
            .call(&session, "Page.captureScreenshot", png.clone())
            .await;
        assert_eq!(response["error"]["code"], -32000, "{path} {response}");
        assert!(response["result"].is_null(), "{path}");
    }
}

/// 高さ 2000px で横にはみ出さない標準モードの文書。スクリプトは、文書の大きさの型を `#seen` に書く。
const TALL_PAGE: &str = "<!doctype html><html><head><title>size</title><style>\
body{margin:0;height:2000px}p{margin:0}</style></head><body><p id=seen></p>\
<script>document.querySelector('#seen').textContent = [document.documentElement.scrollWidth, \
document.documentElement.scrollHeight].map(v => typeof v).join();</script></body></html>";

/// `CDP-8`・`SEC-2`・#1839: 受理する 2 つの引数のそれぞれで、isolated world の `documentElement` の `scrollWidth`・`scrollHeight` が
/// 画面の幅とページ全体の撮影画像の高さに一致する。ほかの要素では読めず、main world の評価とページのスクリプトからも読めない。
async fn cdp8_document_size_matches_full_page(cdp: Cdp) {
    let srv = fixture::start_fixture_server(vec![fixture::FixtureRoute::html("/", TALL_PAGE)]);
    let (target, session) = cdp.page(&cdp.state.registry().default_browser_context());
    let evaluate = async |context: Option<&Value>, expression: &str| {
        let mut params = json!({"expression": expression, "returnByValue": true});
        if let Some(context) = context {
            params["contextId"] = context.clone();
        }
        let mut result = cdp.ok(&session, "Runtime.evaluate", params).await;
        assert!(result["exceptionDetails"].is_null(), "{result}");
        result["result"]["value"].take()
    };
    let angle = |kind: &str| json!({"angle": 0, "type": kind});
    let playwright = json!({"mobile": false, "width": 1280, "height": 720, "screenWidth": 1280, "screenHeight": 720,
        "deviceScaleFactor": 1, "screenOrientation": angle("landscapePrimary")});
    let puppeteer = json!({"mobile": false, "width": 800, "height": 600, "deviceScaleFactor": 1,
        "screenOrientation": angle("portraitPrimary")});
    for (metrics, (width, height)) in [(playwright, (1280, 720)), (puppeteer, (800, 600))] {
        let case = format!("{width}x{height}");
        cdp.ok(&session, "Emulation.setDeviceMetricsOverride", metrics)
            .await;
        cdp.ok(&session, "Page.navigate", json!({"url": srv.url("/")}))
            .await;
        let world = json!({"frameId": target.as_str(), "worldName": "u"});
        let world = cdp.ok(&session, "Page.createIsolatedWorld", world).await;
        let world = &world["executionContextId"];
        let size = "[document.documentElement.scrollWidth, document.documentElement.scrollHeight, \
            typeof document.body.scrollWidth, typeof document.body.scrollHeight]";
        let size = evaluate(Some(world), size).await;
        let full = cdp
            .state
            .app_state()
            .capture_frozen_screenshot(FrozenArea::FullPage, Some((width, height)))
            .expect("full page")
            .screenshot;
        assert_eq!((full.width, full.height), (width, 2000), "{case}");
        let number = |i: usize| size[i].as_f64().expect("number");
        assert_eq!(
            [number(0), number(1)],
            [f64::from(width), 2000.0],
            "{case} {size}"
        );
        assert_eq!([&size[2], &size[3]], ["undefined", "undefined"], "{case}");
        let types = "[document.documentElement.scrollWidth, document.documentElement.scrollHeight]\
            .map(v => typeof v).join()";
        let seen = "document.querySelector('#seen').textContent";
        for expression in [types, seen] {
            let value = evaluate(None, expression).await;
            assert_eq!(value, "undefined,undefined", "{case} {expression}");
        }
    }
}

/// 100x50 の赤い要素を、画面の中（`.ref`）・下・右・`fixed`・`sticky` に置いたページ。`#big` は画面より大きく、`#off` は動かしても
/// 画面に入らない。スクリプトは、読める口の型を `#seen` に書き、位置が変わったら赤い要素の色を変える。
const PAGE: &str = "<!doctype html><html><head><title>scroll</title><style>\
body{margin:0;width:4000px;height:4000px}\
.r{position:absolute;width:100px;height:50px;background:#f00}\
</style></head><body><div class=\"r ref\" style=\"left:300px;top:100px\"></div>\
<div class=r id=down style=\"left:20px;top:2000px\"></div>\
<div class=r id=side style=\"left:2500px;top:1000px\"></div>\
<div class=r id=fixed style=\"position:fixed;left:500px;top:200px\"></div>\
<div style=\"position:absolute;left:700px;top:1500px;height:2000px\">\
<div class=r id=sticky style=\"position:sticky;top:30px\"></div></div>\
<div class=r id=big style=\"left:3500px;top:1000px;height:900px\"></div>\
<div class=r id=off style=\"position:fixed;left:20px;top:3000px\"></div><p id=seen></p>\
<script>document.querySelector('#seen').textContent = \
['scrollX', 'scrollY', 'pageXOffset', 'pageYOffset', 'visualViewport'].map(n => typeof globalThis[n]).join();\
</script><script>onscroll = () => document.querySelectorAll('.r').forEach(e => e.style.background = '#00f');</script>\
</body></html>";

/// `CDP-8`・`SEC-2`・#1874: 受理する 2 つの引数のそれぞれで、写しを動かした後に測った矩形が、撮影画像の実寸と画素に一致する。
/// 位置は main world の評価とページのスクリプトから読めない。動かしても収まらない要素は断る。
async fn cdp8_elements_outside_the_viewport(cdp: Cdp) {
    const SCROLL: &str = "DOM.scrollIntoViewIfNeeded";
    const UNREADABLE: &str = "undefined,undefined,undefined,undefined,undefined";
    let srv = fixture::start_fixture_server(vec![fixture::FixtureRoute::html("/", PAGE)]);
    let (target, session) = cdp.page(&cdp.state.registry().default_browser_context());
    let evaluate = async |context: Option<&Value>, expression: &str, by_value: bool| {
        let mut params = json!({"expression": expression, "returnByValue": by_value});
        if let Some(context) = context {
            params["contextId"] = context.clone();
        }
        let mut result = cdp.ok(&session, "Runtime.evaluate", params).await;
        assert!(result["exceptionDetails"].is_null(), "{result}");
        result["result"].take()
    };
    let angle = |kind: &str| json!({"angle": 0, "type": kind});
    let playwright = json!({"mobile": false, "width": 1280, "height": 720, "screenWidth": 1280, "screenHeight": 720,
        "deviceScaleFactor": 1, "screenOrientation": angle("landscapePrimary")});
    let puppeteer = json!({"mobile": false, "width": 800, "height": 600, "deviceScaleFactor": 1,
        "screenOrientation": angle("portraitPrimary")});
    for (metrics, (width, height)) in [(playwright, (1280, 720)), (puppeteer, (800, 600))] {
        let app = cdp.state.app_state();
        cdp.ok(&session, "Emulation.setDeviceMetricsOverride", metrics)
            .await;
        let url = json!({"url": srv.url("/")});
        cdp.ok(&session, "Page.navigate", url).await;
        // 画面の中の赤い要素。100x50 がすべて赤の PNG になる。
        let area = FrozenArea::Clip {
            x: 300,
            y: 100,
            width: 100,
            height: 50,
        };
        let red = app
            .capture_frozen_screenshot(area, Some((width, height)))
            .expect("red")
            .screenshot;
        assert_eq!((red.width, red.height), (100, 50));
        let red = base64::encode(&red.data).expect("base64");

        let world = json!({"frameId": target.as_str(), "worldName": "u"});
        let world = cdp.ok(&session, "Page.createIsolatedWorld", world).await;
        let world = &world["executionContextId"];
        for (id, [x, y], moves) in [
            ("down", [20, 2000], true),
            ("side", [2500, 1000], true),
            ("sticky", [700, 1500], true),
            // 今の画面に入っているため、動かさない。
            ("fixed", [500, 200], false),
        ] {
            let case = format!("{width}x{height} {id}");
            let before = evaluate(Some(world), "[scrollX, scrollY]", true).await;
            let element = format!("document.querySelector('#{id}')");
            let node = evaluate(Some(world), &element, false).await;
            let node = json!({"objectId": node["objectId"]});
            assert_eq!(cdp.ok(&session, SCROLL, node).await, json!({}), "{case}");
            // Playwright と同じく、矩形に位置を足して文書の座標にする。
            let rect = format!(
                "(r => [r.x, r.y, r.width, r.height, scrollX, scrollY])({element}.getBoundingClientRect())"
            );
            let rect = evaluate(Some(world), &rect, true).await;
            let [left, top, w, h, sx, sy] =
                [0, 1, 2, 3, 4, 5].map(|i| rect["value"][i].as_i64().expect("integer"));
            assert_eq!([w, h], [100, 50], "{case}");
            assert!(left >= 0 && left + w <= i64::from(width), "{case} {rect}");
            assert!(top >= 0 && top + h <= i64::from(height), "{case} {rect}");
            assert_eq!(before["value"] != json!([sx, sy]), moves, "{case} {before}");
            let base = if moves { [0, 0] } else { [sx, sy] };
            assert_eq!([left + sx, top + sy], [x + base[0], y + base[1]], "{case}");
            let metrics = cdp.ok(&session, "Page.getLayoutMetrics", json!({})).await;
            let visual = &metrics["cssVisualViewport"];
            assert_eq!([&visual["pageX"], &visual["pageY"]], [sx, sy], "{case}");

            let shot = async |x: i64| {
                let clip = json!({"x": x, "y": top + sy, "width": w, "height": h, "scale": 1});
                let params = json!({"format": "png", "clip": clip, "captureBeyondViewport": false});
                cdp.ok(&session, "Page.captureScreenshot", params).await["data"].take()
            };
            assert_eq!(shot(left + sx).await, red, "{case}");
            assert_ne!(shot(left + sx + 1).await, red, "{case}");

            let types = "['scrollX', 'scrollY', 'pageXOffset', 'pageYOffset', 'visualViewport']\
                .map(n => typeof globalThis[n]).join()";
            let seen = "document.querySelector('#seen').textContent";
            for expression in [types, seen] {
                let value = evaluate(None, expression, true).await;
                assert_eq!(value["value"], UNREADABLE, "{case} {expression}");
            }
        }
        let before = cdp.ok(&session, "Page.getLayoutMetrics", json!({})).await;
        for id in ["big", "off"] {
            let node = format!("document.querySelector('#{id}')");
            let node = evaluate(Some(world), &node, false).await;
            let node = json!({"objectId": node["objectId"]});
            let response = cdp.call(&session, SCROLL, node).await;
            let message = "element does not fit in the viewport and scrolling is not supported";
            assert_eq!(response["error"]["message"], message, "{id}");
        }
        let after = cdp.ok(&session, "Page.getLayoutMetrics", json!({})).await;
        assert_eq!(before, after);
    }
}
