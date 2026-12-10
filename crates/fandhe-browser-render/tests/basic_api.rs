//! `HostRenderer` を core の `Renderer` トレイト越し（`&dyn Renderer`）に検証する結合テスト
//! （RENDER-3・RENDER-4。TASK-38.8a・#237。設計 `docs/design/servo-host-design.md` §7・§8.1）。
//!
//! Servo を含まない偽ホスト（`support/mod.rs`。プロトコルを話すだけのテスト用プロセス）を相手に、
//! 正常系 4 API（load・screenshot・visibility・bounding_box）と異常系（タイムアウト・プロトコル
//! 違反・巨大フレーム・不正 JSON・クラッシュ後の再起動）を既定 feature で検証する。実ホストでの
//! 試験は `real_host.rs`（#998・TASK-38.8b）。HostProcess 層の試験は `host_process.rs`。
//! 外部入力の経路ではないため `unwrap` / `expect` / `panic!` を使う。

mod support;

#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
use fandhe_browser_core::render::{BoundingBox, FrozenLayout};
use fandhe_browser_core::render::{ElementRef, PageRef, RenderError, Renderer, ScreenshotOptions};
#[cfg(unix)]
use fandhe_browser_core::render::{FrozenArea, FrozenCapture, FrozenDom, ImageFormat, Screenshot};
use fandhe_browser_render::host_process::HostTimeouts;
use fandhe_browser_render::host_renderer::{HostRenderer, HostRendererConfig};
use support::*;

pub fn renderer(root: &Root, timeouts: HostTimeouts, allow_private: bool) -> HostRenderer {
    HostRenderer::new(
        HostRendererConfig::new(root.config(timeouts))
            .with_allow_private_network_access(allow_private),
    )
}

pub fn sel(s: &str) -> ElementRef {
    ElementRef::Selector(s.to_owned())
}

pub fn variant(e: &RenderError) -> &'static str {
    match e {
        RenderError::RenderingDisabled => "RenderingDisabled",
        RenderError::ElementNotFound => "ElementNotFound",
        RenderError::Timeout => "Timeout",
        RenderError::HostUnavailable => "HostUnavailable",
        RenderError::HostExitedBeforeHello => "HostExitedBeforeHello",
        RenderError::ProtocolMismatch => "ProtocolMismatch",
        RenderError::PageNotLoaded => "PageNotLoaded",
        RenderError::Internal(_) => "Internal",
        RenderError::NotActionable => "NotActionable",
        RenderError::TooLarge => "TooLarge",
        RenderError::InvalidParams => "InvalidParams",
        RenderError::Unsupported => "Unsupported",
        RenderError::InvalidState => "InvalidState",
        RenderError::Stale => "Stale",
        RenderError::ViewportMismatch => "ViewportMismatch",
        _ => "Other",
    }
}

#[cfg(unix)]
fn t_renderer_roundtrip() {
    let root = Root::new("r-ok", "ok");
    let concrete = renderer(&root, base_timeouts(), false);
    let r: &dyn Renderer = &concrete;
    let loaded = r
        .load(&PageRef::new("https://example.com/a"))
        .expect("load");
    assert_eq!(loaded.final_url(), "https://example.com/a");
    let shot = r
        .capture_screenshot(&ScreenshotOptions::new())
        .expect("shot");
    assert_eq!(shot.format, ImageFormat::Png);
    assert_eq!((shot.width, shot.height), (1280, 800));
    assert_eq!(
        shot.data,
        vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]
    );
    assert!(r.element_visibility(&sel("#a")).expect("vis").visible);
    let bb = r.bounding_box(&sel("#a")).expect("bb");
    assert_eq!((bb.x, bb.y, bb.width, bb.height), (8.5, -2.0, 120.25, 18.0));
    assert_eq!(count(&root.0, "loads"), 1);
    // 2 回目の load（別 URL）はナビゲーション世代が進み、ホストへ再 load される。
    r.load(&PageRef::new("https://example.com/b"))
        .expect("load2");
    r.capture_screenshot(&ScreenshotOptions::new())
        .expect("shot2");
    assert_eq!(count(&root.0, "loads"), 2);
    assert_eq!(count(&root.0, "spawns"), 1);
}

#[cfg(unix)]
fn t_renderer_not_loaded_before_load() {
    let root = Root::new("r-notloaded", "ok");
    let r = renderer(&root, base_timeouts(), false);
    let e = r
        .capture_screenshot(&ScreenshotOptions::new())
        .expect_err("shot");
    assert_eq!(variant(&e), "PageNotLoaded");
    let e = r.element_visibility(&sel("#a")).expect_err("vis");
    assert_eq!(variant(&e), "PageNotLoaded");
    let e = r.bounding_box(&sel("#a")).expect_err("bb");
    assert_eq!(variant(&e), "PageNotLoaded");
    assert_eq!(count(&root.0, "spawns"), 0, "no host spawn before load");
}

#[cfg(unix)]
fn t_renderer_rejects_urls() {
    let root = Root::new("r-urls", "ok");
    let r = renderer(&root, base_timeouts(), false);
    for (url, expected) in [
        ("file:///etc/passwd", "Internal"),
        ("javascript:alert(1)", "Internal"),
        ("https://user:pw@example.com/", "Internal"),
        ("http://127.0.0.1/", "Internal"),
        ("http://localhost/", "Internal"),
        ("http://2130706433/", "Internal"),
        ("about:blank", "PageNotLoaded"),
    ] {
        let e = r.load(&PageRef::new(url)).expect_err(url);
        assert_eq!(variant(&e), expected, "{url}");
        if let Some(d) = e.internal_detail() {
            assert!(!d.contains("127.0.0.1") && !d.contains("passwd"), "{d}");
        }
    }
    assert_eq!(
        count(&root.0, "spawns"),
        0,
        "rejected URLs never spawn the host"
    );

    // allow=true なら loopback も load できる。
    let root2 = Root::new("r-urls-allow", "ok");
    let r2 = renderer(&root2, base_timeouts(), true);
    let loaded = r2
        .load(&PageRef::new("http://127.0.0.1/"))
        .expect("allowed");
    assert_eq!(loaded.final_url(), "http://127.0.0.1/");
}

#[cfg(unix)]
fn t_renderer_host_failures() {
    let root = Root::new("r-crash", "crash-on-screenshot");
    let r = renderer(&root, short_timeouts(), false);
    r.load(&PageRef::new("https://example.com/")).expect("load");
    let e = r
        .capture_screenshot(&ScreenshotOptions::new())
        .expect_err("crash");
    assert_eq!(variant(&e), "HostUnavailable");

    let root = Root::new("r-hang", "hang-query");
    let r = renderer(&root, short_timeouts(), false);
    r.load(&PageRef::new("https://example.com/")).expect("load");
    let e = r.element_visibility(&sel("#a")).expect_err("hang");
    assert_eq!(variant(&e), "Timeout");

    let root = Root::new("r-garbage", "garbage-frame");
    let r = renderer(&root, short_timeouts(), false);
    let e = r
        .load(&PageRef::new("https://example.com/"))
        .expect_err("garbage");
    assert_eq!(variant(&e), "ProtocolMismatch");

    let root = Root::new("r-range", "bad-protocol-range");
    let r = renderer(&root, short_timeouts(), false);
    let e = r
        .load(&PageRef::new("https://example.com/"))
        .expect_err("range");
    assert_eq!(variant(&e), "ProtocolMismatch");
}

#[cfg(unix)]
fn t_renderer_untrusted_responses() {
    let root = Root::new("r-b64", "bad-base64");
    let r = renderer(&root, short_timeouts(), false);
    r.load(&PageRef::new("https://example.com/")).expect("load");
    let e = r
        .capture_screenshot(&ScreenshotOptions::new())
        .expect_err("b64");
    assert_eq!(variant(&e), "ProtocolMismatch");

    let root = Root::new("r-notpng", "not-png");
    let r = renderer(&root, short_timeouts(), false);
    r.load(&PageRef::new("https://example.com/")).expect("load");
    let e = r
        .capture_screenshot(&ScreenshotOptions::new())
        .expect_err("png");
    assert_eq!(variant(&e), "ProtocolMismatch");

    let root = Root::new("r-nf", "not-found");
    let r = renderer(&root, short_timeouts(), false);
    r.load(&PageRef::new("https://example.com/")).expect("load");
    let e = r.element_visibility(&sel("#a")).expect_err("nf");
    assert_eq!(variant(&e), "ElementNotFound");
    let e = r.bounding_box(&sel("#a")).expect_err("nf");
    assert_eq!(variant(&e), "ElementNotFound");
    assert!(!format!("{e:?}{e}").contains("secret.example"));
}

#[cfg(unix)]
fn t_renderer_final_url_rechecked() {
    let root = Root::new("r-redirect", "redirect-private");
    let r = renderer(&root, short_timeouts(), false);
    let e = r
        .load(&PageRef::new("https://example.com/"))
        .expect_err("redirect");
    assert_eq!(variant(&e), "Internal");
    let e = r
        .capture_screenshot(&ScreenshotOptions::new())
        .expect_err("after");
    assert_eq!(
        variant(&e),
        "PageNotLoaded",
        "failed load must not leave a page"
    );
}

const URL_A: &str = "https://example.com/a";

/// RENDER-3・SEC-2・TASK-134・MS-12: 一覧つきの起動は主フレーム（最初の URL・写しの URL・`final_url`）を一覧に限る。
/// 一覧外は公開先でもホストへ送らず断る。一覧が空の既定は `t_renderer_rejects_urls` が見る。
#[cfg(unix)]
fn t_renderer_allowed_targets() {
    use fandhe_browser_core::{AllowedTarget, AllowedTargets};
    let listed = |root: &Root| {
        let list =
            AllowedTargets::new([AllowedTarget::parse("http://127.0.0.1:80").expect("target")]);
        HostRenderer::new(
            HostRendererConfig::new(root.config(base_timeouts())).with_allowed_targets(list),
        )
    };
    let root = Root::new("r-listed", "ok");
    let r = listed(&root);
    for url in [
        "https://example.com/",
        "http://127.0.0.1:81/",
        "http://localhost/",
    ] {
        let e = r.load(&PageRef::new(url)).expect_err(url);
        assert_eq!(variant(&e), "Internal", "{url}");
    }
    let (shot, seen) = frozen(&r, URL_A, FROZEN_HTML, VIEW, false);
    assert_eq!(variant(&shot.expect_err("frozen outside list")), "Internal");
    assert!(seen.is_empty());
    assert_eq!(
        count(&root.0, "spawns"),
        0,
        "rejected URLs never spawn the host"
    );
    let page = r.load(&PageRef::new("http://127.0.0.1/")).expect("listed");
    assert_eq!(page.final_url(), "http://127.0.0.1/");
    assert_eq!(log(&root), "load http://127.0.0.1/\n");

    let root = Root::new("r-listed-redirect", "redirect-public");
    let r = listed(&root);
    let e = r
        .load(&PageRef::new("http://127.0.0.1/"))
        .expect_err("final_url outside list");
    assert_eq!(variant(&e), "Internal");
    assert_eq!(count(&root.0, "loads"), 1, "rejected after the host loaded");
    let e = r
        .capture_screenshot(&ScreenshotOptions::new())
        .expect_err("after");
    assert_eq!(variant(&e), "PageNotLoaded", "rejected page is dropped");
}

#[cfg(unix)]
const PNG_SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

#[cfg(unix)]
fn log(root: &Root) -> String {
    std::fs::read_to_string(root.0.join("requests")).unwrap_or_default()
}

#[cfg(unix)]
fn loaded(
    root_name: &str,
    scenario: &str,
    t: fandhe_browser_render::host_process::HostTimeouts,
) -> (Root, HostRenderer) {
    let root = Root::new(root_name, scenario);
    let r = renderer(&root, t, false);
    (root, r)
}

/// 正常系 4 API を具体値で検証し、ホストが受けた要求内容も照合する（受け入れ条件 1）。
#[cfg(unix)]
fn t_api_roundtrip_concrete() {
    let root = Root::new("b-concrete", "ok");
    let concrete = renderer(&root, base_timeouts(), false);
    let r: &dyn Renderer = &concrete;
    let l = r.load(&PageRef::new(URL_A)).expect("load");
    assert_eq!(l.final_url(), URL_A);
    let s = r
        .capture_screenshot(&ScreenshotOptions::new())
        .expect("shot");
    assert_eq!(s.format, ImageFormat::Png);
    assert_eq!((s.width, s.height), (1280, 800));
    assert_eq!(s.data, PNG_SIG.to_vec());
    let s = r
        .capture_screenshot(&ScreenshotOptions::new().with_full_page(true))
        .expect("full");
    assert_eq!((s.width, s.height), (1280, 2400));
    assert!(r.element_visibility(&sel("#a")).expect("vis").visible);
    assert!(!r.element_visibility(&sel("#hidden")).expect("vis").visible);
    let bb = r.bounding_box(&sel("#a")).expect("bb");
    assert_eq!((bb.x, bb.y, bb.width, bb.height), (8.5, -2.0, 120.25, 18.0));
    assert_eq!(
        log(&root),
        format!(
            "load {URL_A}\nscreenshot full_page=false\nscreenshot full_page=true\nvisibility #a\nvisibility #hidden\nbounding_box #a\n"
        )
    );
    assert_eq!(count(&root.0, "spawns"), 1);
    assert_eq!(count(&root.0, "loads"), 1);
}

/// RENDER-9・TASK-134・#1624: 要素の撮影は `selector` だけを送る。ホストの kind は利用者向けの誤りへ写し、
/// 不正な指定（全ページとの同時・長さの範囲外）はホストへ送らずに `InvalidParams`。旧ホストへは送らず `Unsupported`。
#[cfg(unix)]
fn t_api_element_screenshot() {
    let (root, r) = loaded("b-element", "ok", base_timeouts());
    r.load(&PageRef::new(URL_A)).expect("load");
    let shot = |s: &str| ScreenshotOptions::new().with_selector(s);
    let s = r.capture_screenshot(&shot("#a")).expect("element");
    assert_eq!((s.width, s.height, s.data), (120, 18, PNG_SIG.to_vec()));
    for (selector, expected) in [
        ("#none", "ElementNotFound"),
        ("#zero", "NotActionable"),
        ("#huge", "TooLarge"),
    ] {
        let e = r.capture_screenshot(&shot(selector)).expect_err(selector);
        assert_eq!(variant(&e), expected, "{selector}");
    }
    let too_long = "a".repeat(1025);
    for bad in [shot("#a").with_full_page(true), shot(""), shot(&too_long)] {
        let e = r.capture_screenshot(&bad).expect_err("invalid");
        assert_eq!(variant(&e), "InvalidParams");
    }
    // 1024 バイトちょうどは送る。
    let max = "a".repeat(1024);
    r.capture_screenshot(&shot(&max)).expect("max");
    assert_eq!(
        log(&root),
        format!(
            "load {URL_A}\nscreenshot selector=#a\nscreenshot selector=#none\nscreenshot selector=#zero\nscreenshot selector=#huge\nscreenshot selector={max}\n"
        )
    );
    let (old_root, old) = loaded("b-element-old", "no-element", base_timeouts());
    old.load(&PageRef::new(URL_A)).expect("load");
    let e = old.capture_screenshot(&shot("#a")).expect_err("old host");
    assert_eq!(variant(&e), "Unsupported");
    assert_eq!(log(&old_root), format!("load {URL_A}\n"));
    assert_eq!(count(&old_root.0, "spawns"), 1, "old host is kept");
}

/// RENDER-9・TASK-134: 範囲の撮影は `full_page: false` と `clip` を送り、要求の大きさの画像を返す。ホストの
/// `invalid_params`（ページの外）は `InvalidParams`。全ページ・要素との同時指定と大きさ 0 はホストへ送らずに
/// `InvalidParams`。`screenshot.page_clip` を載せない旧ホスト（写しの `screenshot.clip` だけを載せるものを含む）へは
/// 送らず `Unsupported`（ホストは保つ）。
#[cfg(unix)]
fn t_api_clip_screenshot() {
    let (root, r) = loaded("b-clip", "clip", base_timeouts());
    r.load(&PageRef::new(URL_A)).expect("load");
    let shot = |rect| ScreenshotOptions::new().with_clip(rect);
    let s = r
        .capture_screenshot(&shot([10, 20, 100, 50]))
        .expect("clip");
    assert_eq!((s.width, s.height, s.data), (100, 50, PNG_SIG.to_vec()));
    let e = r
        .capture_screenshot(&shot([1280, 0, 1, 1]))
        .expect_err("outside");
    assert_eq!(variant(&e), "InvalidParams");
    for bad in [
        shot([0, 0, 10, 10]).with_full_page(true),
        shot([0, 0, 10, 10]).with_selector("#a"),
        shot([0, 0, 0, 10]),
        shot([0, 0, 10, 0]),
    ] {
        let e = r.capture_screenshot(&bad).expect_err("invalid");
        assert_eq!(variant(&e), "InvalidParams", "{bad:?}");
    }

    assert_eq!(
        log(&root),
        format!(
            "load {URL_A}\nscreenshot full_page=false clip={}\nscreenshot full_page=false clip={}\n",
            r#"{"height":50,"width":100,"x":10,"y":20}"#,
            r#"{"height":1,"width":1,"x":1280,"y":0}"#
        )
    );
    // `frozen` は写しの範囲（`screenshot.clip`）だけを載せる古い静的ホスト。`load` のページの範囲は送らない。
    for (name, scenario) in [("b-clip-old", "ok"), ("b-clip-frozen-only", "frozen")] {
        let (old_root, old) = loaded(name, scenario, base_timeouts());
        old.load(&PageRef::new(URL_A)).expect("load");
        let e = old
            .capture_screenshot(&shot([10, 20, 100, 50]))
            .expect_err("old host");
        assert_eq!(variant(&e), "Unsupported", "{scenario}");
        assert_eq!(log(&old_root), format!("load {URL_A}\n"), "{scenario}");
        assert_eq!(count(&old_root.0, "spawns"), 1, "old host is kept");
    }
}

/// `Arc<dyn Renderer>` を複数スレッドから使える（Send + Sync。同時 in-flight 1 に直列化）。
#[cfg(unix)]
fn t_api_shared_across_threads() {
    let root = Root::new("b-threads", "ok");
    let r: std::sync::Arc<dyn Renderer> =
        std::sync::Arc::new(renderer(&root, base_timeouts(), false));
    r.load(&PageRef::new(URL_A)).expect("load");
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let r = std::sync::Arc::clone(&r);
            std::thread::spawn(move || {
                for _ in 0..3 {
                    let s = r
                        .capture_screenshot(&ScreenshotOptions::new())
                        .expect("shot");
                    assert_eq!((s.width, s.height), (1280, 800));
                    let bb = r.bounding_box(&sel("#a")).expect("bb");
                    assert_eq!((bb.x, bb.width), (8.5, 120.25));
                }
            })
        })
        .collect();
    for h in handles {
        h.join().expect("thread");
    }
    assert_eq!(count(&root.0, "spawns"), 1);
}

fn expect_variant(r: &dyn Renderer, op: &str, expected: &str) {
    let e = match op {
        "load" => r.load(&PageRef::new(URL_A)).err(),
        "shot" => r.capture_screenshot(&ScreenshotOptions::new()).err(),
        "vis" => r.element_visibility(&sel("#a")).err(),
        "bb" => r.bounding_box(&sel("#a")).err(),
        _ => unreachable!(),
    };
    let e = e.unwrap_or_else(|| panic!("{op} must fail"));
    assert_eq!(variant(&e), expected, "{op}");
    assert!(!format!("{e:?}{e}").contains("secret.example"));
}

/// タイムアウト（load・screenshot・bounding_box・ハンドシェイク・ホスト自身の timeout）。
#[cfg(unix)]
fn t_api_timeouts() {
    let started = Instant::now();
    let (root, r) = loaded("b-hang-load", "hang-load", short_timeouts());
    expect_variant(&r, "load", "Timeout");
    assert_gone(child_pid(&root, 1));
    expect_variant(&r, "shot", "PageNotLoaded");

    let root = Root::new("b-hang-query", "hang-query");
    let r = renderer(&root, short_timeouts(), false);
    r.load(&PageRef::new(URL_A)).expect("load");
    expect_variant(&r, "shot", "Timeout");
    let root = Root::new("b-hang-bb", "hang-query");
    let r = renderer(&root, short_timeouts(), false);
    r.load(&PageRef::new(URL_A)).expect("load");
    expect_variant(&r, "bb", "Timeout");

    let (_root, r) = loaded(
        "b-hello-timeout",
        "hello-timeout",
        short_timeouts().with_handshake(Duration::from_millis(200)),
    );
    expect_variant(&r, "load", "Timeout");

    let (_root, r) = loaded("b-host-timeout", "host-timeout", short_timeouts());
    expect_variant(&r, "load", "Timeout");
    assert!(started.elapsed() < Duration::from_secs(20));
}

/// プロトコル違反・巨大フレーム・不正 JSON。巨大フレームは確保前に弾かれ孤児を残さない。
#[cfg(unix)]
fn t_api_protocol_violations() {
    let started = Instant::now();
    let (_root, r) = loaded("b-idmis", "id-mismatch", short_timeouts());
    expect_variant(&r, "load", "ProtocolMismatch");

    let root = Root::new("b-wrong", "wrong-result");
    let r = renderer(&root, short_timeouts(), false);
    r.load(&PageRef::new(URL_A)).expect("load");
    expect_variant(&r, "shot", "ProtocolMismatch");

    let (root, r) = loaded("b-oversize", "oversize-frame", short_timeouts());
    expect_variant(&r, "load", "ProtocolMismatch");
    assert_gone(child_pid(&root, 1));

    let root = Root::new("b-oversize-vis", "oversize-visibility");
    let r = renderer(&root, short_timeouts(), false);
    r.load(&PageRef::new(URL_A)).expect("load");
    expect_variant(&r, "vis", "ProtocolMismatch");
    assert_gone(child_pid(&root, 1));

    let root = Root::new("b-oversize-shot", "oversize-screenshot");
    let r = renderer(&root, short_timeouts(), false);
    r.load(&PageRef::new(URL_A)).expect("load");
    expect_variant(&r, "shot", "ProtocolMismatch");
    assert_gone(child_pid(&root, 1));

    let (_root, r) = loaded("b-garbage", "garbage-frame", short_timeouts());
    expect_variant(&r, "load", "ProtocolMismatch");
    assert!(started.elapsed() < Duration::from_secs(20));
}

/// クラッシュ・違反の後、呼び出し側が load し直さなくても新ホストで再ロードされ回復する。
#[cfg(unix)]
fn t_api_recovery_after_failure() {
    for (name, scenario, op) in [
        ("b-rec-shot", "crash-on-screenshot\nok", "shot"),
        ("b-rec-bb", "crash-on-bbox\nok", "bb"),
    ] {
        let root = Root::new(name, scenario);
        let r = renderer(&root, short_timeouts(), false);
        r.load(&PageRef::new(URL_A)).expect("load");
        expect_variant(&r, op, "HostUnavailable");
        assert_gone(child_pid(&root, 1));
        if op == "shot" {
            let s = r
                .capture_screenshot(&ScreenshotOptions::new())
                .expect("again");
            assert_eq!((s.width, s.height), (1280, 800));
        } else {
            let bb = r.bounding_box(&sel("#a")).expect("again");
            assert_eq!((bb.x, bb.y, bb.width, bb.height), (8.5, -2.0, 120.25, 18.0));
        }
        assert_eq!(count(&root.0, "spawns"), 2, "{name}");
        assert_eq!(
            count(&root.0, "loads"),
            2,
            "{name}: page reloaded on new host"
        );
    }

    let root = Root::new("b-rec-garbage", "garbage-on-screenshot\nok");
    let r = renderer(&root, short_timeouts(), false);
    r.load(&PageRef::new(URL_A)).expect("load");
    expect_variant(&r, "shot", "ProtocolMismatch");
    assert_gone(child_pid(&root, 1));
    r.capture_screenshot(&ScreenshotOptions::new())
        .expect("again");
    assert_eq!(count(&root.0, "loads"), 2);

    let root = Root::new("b-rec-start", "crash-after-hello\nok");
    let r = renderer(&root, short_timeouts(), false);
    expect_variant(&r, "load", "HostUnavailable");
    assert_eq!(
        r.load(&PageRef::new(URL_A)).expect("again").final_url(),
        URL_A
    );
}

/// 写しを撮り、`check` に渡った DOM を返す。`reject` なら `check` は断る（`InvalidState`）。
#[cfg(unix)]
fn frozen(
    r: &dyn Renderer,
    url: &str,
    html: &str,
    area: FrozenArea,
    reject: bool,
) -> (Result<Screenshot, RenderError>, Vec<FrozenDom>) {
    let mut seen = Vec::new();
    let mut check = |dom: &FrozenDom| {
        seen.push(dom.clone());
        if reject {
            Err(RenderError::InvalidState)
        } else {
            Ok(())
        }
    };
    // 照合した大きさは今の大きさ（cdp の `Page.captureScreenshot` と同じ渡し方）。
    let capture = FrozenCapture::new(url, html, area).with_viewport(r.viewport());
    let shot = r.capture_frozen_screenshot(&capture, &mut check);
    (shot, seen)
}

#[cfg(unix)]
const FROZEN_HTML: &str = "<p id=\"a\">写し</p>";
#[cfg(unix)]
const VIEW: FrozenArea = FrozenArea::Viewport;
#[cfg(unix)]
const CLIP: FrozenArea = FrozenArea::Clip {
    x: 1,
    y: 2,
    width: 30,
    height: 40,
};

/// S-7・TASK-135・`CDP-8`・#1625: `load_frozen` → `inspect_dom` → 検査 → `screenshot { doc_seq }` の順で送り、
/// `doc_seq` を受け渡す。`full_page`・`clip` はその範囲のときだけ送る。撮った後の通常の撮影はページを読み直す。
#[cfg(unix)]
fn t_frozen_capture_order() {
    let root = Root::new("b-frozen", "frozen");
    let concrete = renderer(&root, base_timeouts(), false);
    let r: &dyn Renderer = &concrete;
    r.load(&PageRef::new(URL_A)).expect("load");
    let (shot, seen) = frozen(r, URL_A, FROZEN_HTML, VIEW, false);
    let shot = shot.expect("frozen shot");
    assert_eq!((shot.width, shot.height), (1280, 800));
    assert_eq!(shot.data, PNG_SIG.to_vec());
    let [dom] = seen.as_slice() else {
        panic!("check must run once: {seen:?}")
    };
    let names: Vec<_> = dom
        .elements
        .iter()
        .map(|e| {
            (
                e.namespace.as_deref(),
                e.local_name.as_str(),
                e.attrs.clone(),
            )
        })
        .collect();
    let html = Some("http://www.w3.org/1999/xhtml");
    assert_eq!(
        names,
        vec![
            (html, "html", vec![]),
            (html, "p", vec![("id".to_owned(), "a".to_owned())]),
            (None, "x-y", vec![]),
        ]
    );
    assert_eq!((dom.frames, dom.shadow_roots), (0, 1));
    let (shot, _) = frozen(r, URL_A, FROZEN_HTML, FrozenArea::FullPage, false);
    assert_eq!((shot.expect("full").height), 2400);
    let (shot, _) = frozen(r, URL_A, FROZEN_HTML, CLIP, false);
    let shot = shot.expect("clip");
    assert_eq!((shot.width, shot.height), (30, 40));
    r.capture_screenshot(&ScreenshotOptions::new())
        .expect("plain shot after frozen");
    let clip = r#"{"height":40,"width":30,"x":1,"y":2}"#;
    let b64 = fandhe_browser_core::base64::encode(FROZEN_HTML.as_bytes()).expect("b64");
    assert_eq!(
        log(&root),
        format!(
            "load {URL_A}\nload_frozen {URL_A} html={b64}\ninspect_dom params=false\n\
             screenshot doc_seq=42 full_page=null\nload_frozen {URL_A} html={b64}\n\
             inspect_dom params=false\nscreenshot doc_seq=43 full_page=true\n\
             load_frozen {URL_A} html={b64}\ninspect_dom params=false\n\
             screenshot doc_seq=44 full_page=null clip={clip}\n\
             load {URL_A}\nscreenshot full_page=false\n"
        )
    );
    assert_eq!(count(&root.0, "spawns"), 1);
}

/// S-7: `load_frozen` と `inspect_dom` の両方（全ページなら `screenshot.full_page`、範囲なら `screenshot.clip` も）を載せないホストには何も送らず
/// `Unsupported`。送る前に断る入力（URL・HTML の上限）もホストへ届かない。
#[cfg(unix)]
fn t_frozen_refused_before_sending() {
    for (scenario, area) in [
        ("ok", VIEW),
        ("frozen-no-inspect", VIEW),
        ("frozen-no-full-page", FrozenArea::FullPage),
        ("frozen-no-clip", CLIP),
    ] {
        let root = Root::new("b-frozen-old", scenario);
        let r = renderer(&root, base_timeouts(), false);
        let (shot, seen) = frozen(&r, URL_A, FROZEN_HTML, area, false);
        assert_eq!(
            variant(&shot.expect_err("old host")),
            "Unsupported",
            "{scenario}"
        );
        assert!(seen.is_empty(), "{scenario}");
        assert_eq!(log(&root), "", "{scenario}: nothing sent");
    }
    let root = Root::new("b-frozen-input", "frozen-small-html");
    let r = renderer(&root, base_timeouts(), false);
    let too_big = "a".repeat(8 * 1024 * 1024 + 1);
    for (url, html, want) in [
        ("file:///etc/passwd", FROZEN_HTML, "Internal"),
        // `about:blank` 専用の経路は持たない（Puppeteer の接続試験は http の fixture へ遷移してから撮る）。
        ("about:blank", FROZEN_HTML, "Internal"),
        ("http://127.0.0.1/", FROZEN_HTML, "Internal"),
        (URL_A, too_big.as_str(), "TooLarge"),
        // ホストの申告（16 バイト）を超える。
        (URL_A, "<p>seventeen b</p>", "Internal"),
    ] {
        let (shot, seen) = frozen(&r, url, html, VIEW, false);
        assert_eq!(variant(&shot.expect_err("refused")), want, "{url}");
        assert!(seen.is_empty());
    }
    assert_eq!(log(&root), "", "nothing sent");
    // 照合した大きさ（cdp の `clip`）と、撮影に使う大きさ（ロックの中で読み直した値）が違えば送らない（照合と撮影の間に
    // 別の接続が `set_viewport` した場合。TASK-135・`CDP-8`・`RENDER-8`）。同じなら撮る。
    let resized = Root::new("b-frozen-resized", "frozen");
    let rr = renderer(&resized, base_timeouts(), false);
    rr.set_viewport(800, 600).expect("set viewport");
    let mut check = |_: &FrozenDom| Ok(());
    for (want, ok) in [((1280, 800), false), ((800, 600), true)] {
        let capture = FrozenCapture::new(URL_A, FROZEN_HTML, VIEW).with_viewport(Some(want));
        let shot = rr.capture_frozen_screenshot(&capture, &mut check);
        if ok {
            let shot = shot.expect("same viewport");
            assert_eq!((shot.width, shot.height), (800, 600));
        } else {
            assert_eq!(variant(&shot.expect_err("resized")), "ViewportMismatch");
            assert_eq!(log(&resized), "", "nothing sent after resize");
        }
    }
    assert!(
        log(&resized).contains("\nload_frozen "),
        "{}",
        log(&resized)
    );
    // 送る前に断ったときはホストのページを変えないため、読み込み済みの記録を保ち、読み直さない。
    r.load(&PageRef::new(URL_A)).expect("load");
    let (shot, _) = frozen(&r, URL_A, "<p>seventeen b</p>", VIEW, false);
    assert_eq!(variant(&shot.expect_err("over declared")), "Internal");
    r.capture_screenshot(&ScreenshotOptions::new())
        .expect("plain");
    assert_eq!(
        log(&root),
        format!("load {URL_A}\nscreenshot full_page=false\n")
    );
}

/// S-7: 検査で断る・`inspect_dom` の `doc_seq` の食い違い・撮影の `stale` では画像を返さない。検査で断ったら撮影を
/// 送らず、食い違いはホストを破棄する。どの場合も後の通常の撮影はページを読み直す。
#[cfg(unix)]
fn t_frozen_failures() {
    let root = Root::new("b-frozen-reject", "frozen");
    let r = renderer(&root, base_timeouts(), false);
    r.load(&PageRef::new(URL_A)).expect("load");
    let (shot, seen) = frozen(&r, URL_A, FROZEN_HTML, VIEW, true);
    assert_eq!(variant(&shot.expect_err("rejected")), "InvalidState");
    assert_eq!(seen.len(), 1);
    r.capture_screenshot(&ScreenshotOptions::new())
        .expect("plain");
    let b64 = fandhe_browser_core::base64::encode(FROZEN_HTML.as_bytes()).expect("b64");
    assert_eq!(
        log(&root),
        format!(
            "load {URL_A}\nload_frozen {URL_A} html={b64}\ninspect_dom params=false\n\
             load {URL_A}\nscreenshot full_page=false\n"
        )
    );

    let root = Root::new("b-frozen-mismatch", "frozen-seq-mismatch");
    let r = renderer(&root, base_timeouts(), false);
    r.load(&PageRef::new(URL_A)).expect("load");
    let (shot, seen) = frozen(&r, URL_A, FROZEN_HTML, VIEW, false);
    assert_eq!(variant(&shot.expect_err("mismatch")), "ProtocolMismatch");
    assert!(seen.is_empty());
    r.capture_screenshot(&ScreenshotOptions::new())
        .expect("plain");
    assert!(!log(&root).contains("screenshot doc_seq"), "{}", log(&root));
    assert_eq!(count(&root.0, "spawns"), 2, "host discarded");

    let root = Root::new("b-frozen-stale", "frozen-stale");
    let r = renderer(&root, base_timeouts(), false);
    r.load(&PageRef::new(URL_A)).expect("load");
    let (shot, seen) = frozen(&r, URL_A, FROZEN_HTML, VIEW, false);
    assert_eq!(variant(&shot.expect_err("stale")), "Stale");
    assert_eq!(seen.len(), 1);
    r.capture_screenshot(&ScreenshotOptions::new())
        .expect("plain");
    assert!(
        log(&root).ends_with("screenshot doc_seq=42 full_page=null\nload https://example.com/a\nscreenshot full_page=false\n"),
        "{}",
        log(&root)
    );
    assert_eq!(count(&root.0, "spawns"), 1);
}

/// `CDP-8`・#1790: `load_frozen` → `inspect_dom` → 検査 → `measure_frozen { doc_seq }` の順で送り、要素ごとの値を返す。
/// 測った後の通常の撮影はページを読み直す。
#[cfg(unix)]
fn t_measure_frozen_order() {
    let root = Root::new("b-measure", "frozen");
    let r = renderer(&root, base_timeouts(), false);
    let layout = measure(&r, VIEW, false).expect("layout");
    let names: Vec<_> = layout.elements().iter().map(|e| &*e.local_name).collect();
    assert_eq!(names, ["html", "p", "x-y"]);
    assert_eq!(
        layout.rect(1),
        Some(BoundingBox::new(8.0, 16.5, 30.0, 18.0))
    );
    assert_eq!((layout.rect(2), layout.rect(3)), (None, None));
    let style = layout.style(2).expect("style");
    assert_eq!(
        (style.display.as_deref(), &style.cursor),
        (Some("block"), &None)
    );
    assert!(layout.style(3).is_none());
    r.load(&PageRef::new(URL_A)).expect("load");
    measure(&r, VIEW, false).expect("again");
    r.capture_screenshot(&ScreenshotOptions::new())
        .expect("plain");
    let b64 = fandhe_browser_core::base64::encode(FROZEN_HTML.as_bytes()).expect("b64");
    let sent = |seq: u32| {
        format!(
            "load_frozen {URL_A} html={b64}\ninspect_dom params=false\n\
             measure_frozen {{\"doc_seq\":{seq}}}\n"
        )
    };
    assert_eq!(
        log(&root),
        format!(
            "{}load {URL_A}\n{}load {URL_A}\nscreenshot full_page=false\n",
            sent(42),
            sent(43)
        )
    );
}

/// `PROF-7`・TASK-116・MS-3・#1811: 写しの撮影と測定は、そのコンテキストのホストで行う。値を渡さない描画は既定の
/// コンテキストに戻る。
#[cfg(unix)]
fn t_frozen_context_restarts_host() {
    let root = Root::new("b-frozen-context", "frozen");
    let r = renderer(&root, base_timeouts(), false);
    let capture = |context: Option<&str>| {
        FrozenCapture::new(URL_A, FROZEN_HTML, VIEW).with_context(context.map(str::to_owned))
    };
    // どちらも、終わった時点のホストの起動の回数を返す。
    let shot = |context| {
        r.capture_frozen_screenshot(&capture(context), &mut |_| Ok(()))
            .expect("shot");
        count(&root.0, "spawns")
    };
    let measure = |context| {
        r.measure_frozen(&capture(context), &mut |_| Ok(()))
            .expect("layout");
        count(&root.0, "spawns")
    };
    r.load(&PageRef::new(URL_A)).expect("load");
    assert_eq!((shot(None), measure(None)), (1, 1));
    assert_eq!((shot(Some("a")), measure(Some("a"))), (2, 2));
    assert_eq!((measure(Some("b")), shot(Some("a"))), (3, 4));
    r.load(&PageRef::new(URL_A)).expect("load");
    assert_eq!(count(&root.0, "spawns"), 5);
    assert_eq!(measure(None), 5);
}

/// M-3・M-5（`CDP-8`・#1790）: 旧ホスト・違う大きさ・表示範囲以外には何も送らない。検査で断ったら `measure_frozen` を
/// 送らない。`inspect_dom` と合わない応答はホストを捨てる。
#[cfg(unix)]
fn t_measure_frozen_refusals() {
    for (scenario, area, want) in [
        ("ok", VIEW, "Unsupported"),
        ("frozen-no-inspect", VIEW, "Unsupported"),
        ("frozen-no-measure", VIEW, "Unsupported"),
        ("frozen", FrozenArea::FullPage, "InvalidParams"),
        ("frozen", CLIP, "InvalidParams"),
    ] {
        let root = Root::new("b-measure-old", scenario);
        let r = renderer(&root, base_timeouts(), false);
        let e = measure(&r, area, false).expect_err("refused");
        assert_eq!(variant(&e), want, "{scenario}");
        assert_eq!(log(&root), "", "{scenario}: nothing sent");
    }
    let root = Root::new("b-measure-resized", "frozen");
    let r = renderer(&root, base_timeouts(), false);
    r.set_viewport(800, 600).expect("set viewport");
    let capture = FrozenCapture::new(URL_A, FROZEN_HTML, VIEW).with_viewport(Some((1280, 800)));
    let e = r
        .measure_frozen(&capture, &mut |_| Ok(()))
        .expect_err("resized");
    assert_eq!(variant(&e), "ViewportMismatch");
    assert_eq!(log(&root), "", "nothing sent after resize");

    for (scenario, reject, want, measured, spawns) in [
        ("frozen", true, "InvalidState", false, 1),
        ("frozen-seq-mismatch", false, "ProtocolMismatch", false, 2),
        ("frozen-stale", false, "Stale", true, 1),
        ("frozen-measure-short", false, "ProtocolMismatch", true, 2),
        ("frozen-measure-seq", false, "ProtocolMismatch", true, 2),
    ] {
        let root = Root::new("b-measure-fail", scenario);
        let r = renderer(&root, base_timeouts(), false);
        r.load(&PageRef::new(URL_A)).expect("load");
        let e = measure(&r, VIEW, reject).expect_err("refused");
        assert_eq!(variant(&e), want, "{scenario}");
        assert_eq!(
            log(&root).contains("measure_frozen"),
            measured,
            "{scenario}"
        );
        r.capture_screenshot(&ScreenshotOptions::new())
            .expect("plain");
        assert_eq!(count(&root.0, "spawns"), spawns, "{scenario}");
        assert_eq!(count(&root.0, "loads"), 2, "{scenario}: page reloaded");
    }
}

/// S-4（`CDP-8`・#1874）: 写しの位置は、0 でなければ `measure_frozen` と `screenshot` の両方に載せ、測った位置を返す。
/// 片方でも動かせない旧ホストには何も送らず、0 なら今までと同じ要求を送る。応答の位置の有無が要求と違えばホストを捨てる。
#[cfg(unix)]
fn t_frozen_scroll() {
    let capture = |area, y| FrozenCapture::new(URL_A, FROZEN_HTML, area).with_scroll([0, y]);
    let measure = |r: &dyn Renderer, y| r.measure_frozen(&capture(VIEW, y), &mut |_| Ok(()));
    let shoot = |r: &dyn Renderer, y| {
        r.capture_frozen_screenshot(&capture(CLIP, y), &mut |_| Ok(()))
            .map(|_| ())
    };

    let root = Root::new("b-scroll", "frozen-scroll");
    let r = renderer(&root, base_timeouts(), false);
    measure(&r, 1200).expect("measure");
    shoot(&r, 1200).expect("shot");
    let sent = log(&root);
    assert!(
        sent.contains("measure_frozen {\"doc_seq\":42,\"scroll\":[0,1200]}\n"),
        "{sent}"
    );
    assert!(sent.ends_with(" scroll=[0,1200]\n"), "{sent}");

    for scenario in [
        "frozen",
        "frozen-scroll-no-shot",
        "frozen-scroll-no-measure",
    ] {
        let root = Root::new("b-scroll-old", scenario);
        let r = renderer(&root, base_timeouts(), false);
        assert_eq!(variant(&measure(&r, 1).expect_err("old")), "Unsupported");
        assert_eq!(variant(&shoot(&r, 1).expect_err("old")), "Unsupported");
        assert_eq!(log(&root), "", "{scenario}: nothing sent");
        measure(&r, 0).expect("measure");
        shoot(&r, 0).expect("shot");
        assert!(!log(&root).contains("scroll"), "{scenario}");
    }

    for (scenario, y) in [("frozen-scroll-dropped", 1), ("frozen-scroll-extra", 0)] {
        let root = Root::new("b-scroll-bad", scenario);
        let r = renderer(&root, base_timeouts(), false);
        let e = measure(&r, y).expect_err("mismatch");
        assert_eq!(variant(&e), "ProtocolMismatch", "{scenario}");
        r.load(&PageRef::new(URL_A)).expect("load");
        assert_eq!(count(&root.0, "spawns"), 2, "{scenario}: host discarded");
    }
}

/// 写しを測る。`reject` なら `check` は断る（`InvalidState`）。
#[cfg(unix)]
fn measure(r: &dyn Renderer, area: FrozenArea, reject: bool) -> Result<FrozenLayout, RenderError> {
    let capture = FrozenCapture::new(URL_A, FROZEN_HTML, area).with_viewport(r.viewport());
    r.measure_frozen(&capture, &mut |_| match reject {
        true => Err(RenderError::InvalidState),
        false => Ok(()),
    })
}

/// 起動直後の crash が 3 回続いたら以後ホストを起動しない（サーキットブレーカー）。
#[cfg(unix)]
fn t_api_circuit_breaker() {
    let (root, r) = loaded("b-breaker", "crash-on-start", short_timeouts());
    for _ in 0..3 {
        expect_variant(&r, "load", "HostExitedBeforeHello");
    }
    assert_eq!(count(&root.0, "spawns"), 3);
    expect_variant(&r, "load", "HostUnavailable");
    assert_eq!(count(&root.0, "spawns"), 3, "breaker open: no more spawns");
}

/// Windows は隔離なしの起動を拒否する（RENDER-3・SEC-2）ため、偽ホストを起動するこのファイルの
/// 試験は unix だけで動かす。Windows では拒否が `HostUnavailable` で返り、ホストが起動しないことだけ見る。
#[cfg(windows)]
fn t_windows_unisolated_launch_refused() {
    let root = Root::new("basic-windows", "ok");
    let r = renderer(&root, base_timeouts(), false);
    expect_variant(&r, "load", "HostUnavailable");
    assert_eq!(count(&root.0, "spawns"), 0, "host must never be started");
}

#[cfg(windows)]
fn main() {
    maybe_run_fake_host();
    run(
        "basic_api",
        vec![(
            "windows_unisolated_refused",
            t_windows_unisolated_launch_refused as fn(),
        )],
    );
}

#[cfg(unix)]
fn main() {
    maybe_run_fake_host();
    let tests: Vec<(&str, fn())> = vec![
        ("renderer_roundtrip", t_renderer_roundtrip),
        ("renderer_not_loaded", t_renderer_not_loaded_before_load),
        ("renderer_rejects_urls", t_renderer_rejects_urls),
        ("renderer_host_failures", t_renderer_host_failures),
        ("renderer_untrusted", t_renderer_untrusted_responses),
        ("renderer_final_url", t_renderer_final_url_rechecked),
        ("renderer_allowed_targets", t_renderer_allowed_targets),
        ("api_roundtrip_concrete", t_api_roundtrip_concrete),
        ("api_element_screenshot", t_api_element_screenshot),
        ("api_clip_screenshot", t_api_clip_screenshot),
        ("api_shared_across_threads", t_api_shared_across_threads),
        ("api_timeouts", t_api_timeouts),
        ("api_protocol_violations", t_api_protocol_violations),
        ("api_recovery_after_failure", t_api_recovery_after_failure),
        ("api_circuit_breaker", t_api_circuit_breaker),
        ("frozen_capture_order", t_frozen_capture_order),
        (
            "frozen_refused_before_sending",
            t_frozen_refused_before_sending,
        ),
        ("frozen_failures", t_frozen_failures),
        ("measure_frozen_order", t_measure_frozen_order),
        ("measure_frozen_refusals", t_measure_frozen_refusals),
        ("frozen_scroll", t_frozen_scroll),
        (
            "frozen_context_restarts_host",
            t_frozen_context_restarts_host,
        ),
    ];
    run("basic_api", tests);
}
