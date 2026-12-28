//! ホスト子プロセス管理（`HostProcess`）の結合テスト（RENDER-3・RENDER-4・PLUG-1・PROF・SEC-2。
//! TASK-38・#994）。
//!
//! 偽ホストと共通ヘルパーは `support/mod.rs`（Renderer 層の `basic_api.rs` と共有）。
//! `harness = false` の理由は `Cargo.toml` の `[[test]]` コメント。
//! 待ち時間は短縮値で検証し、実秒（10 s・30 s）は待たない。既定値の assert は単体テスト側。
//! 外部入力の経路ではないため `unwrap` / `expect` / `panic!` を使う。
//!
//! Linux の隔離系テストは入口で `egress isolation probe: ...` を 1 行出し（CI ログで bwrap の
//! 分岐を読める）、`GITHUB_ACTIONS=true` で `probe_system()` が Err なら失敗にする
//! （RENDER-3・#1451。bwrap が無くて Err 分岐だけ通り緑になるのを防ぐ）。

mod support;

#[cfg(unix)]
use std::collections::BTreeSet;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::io::Read;
#[cfg(unix)]
use std::time::{Duration, Instant};

use fandhe_browser_core::EgressIsolationMode;
#[cfg(unix)]
use fandhe_browser_core::render::FrozenArea;
#[cfg(unix)]
use fandhe_browser_render::host_process::HOST_ARGS;
#[cfg(unix)]
use fandhe_browser_render::host_process::HostProcessConfig;
#[cfg(unix)]
use fandhe_browser_render::host_process::HostTimeouts;
#[cfg(unix)]
use fandhe_browser_render::host_process::TimeoutPhase;
#[cfg(unix)]
use fandhe_browser_render::host_process::{EgressIsolationStatus, EgressIsolationWarning};
use fandhe_browser_render::host_process::{
    EgressIsolationUnavailable, HostProcess, HostProcessError, IsolationProbe,
};
#[cfg(unix)]
use fandhe_browser_render::host_process::{FORCED_ENV_NAMES, PASSTHROUGH_ENV_NAMES};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use fandhe_browser_render::protocol::LoadFrozenParams;
use fandhe_browser_render::protocol::LoadParams;
#[cfg(unix)]
use fandhe_browser_render::protocol::{
    BoundingBoxParams, HostErrorKind, MeasureFrozenParams, MethodResult, ProtocolError,
    VisibilityParams,
};
#[cfg(unix)]
use fandhe_browser_render::protocol::{Request, ScreenshotParams, ViewportParams};
#[cfg(unix)]
use serde_json::Value;
use support::*;

/// `Root` から `HostProcess` を組み立てる（HostProcess 層専用のため `support` には置かない）。
#[cfg(unix)]
trait RootHost {
    fn host(&self, timeouts: HostTimeouts) -> HostProcess;
}

#[cfg(unix)]
impl RootHost for Root {
    fn host(&self, timeouts: HostTimeouts) -> HostProcess {
        HostProcess::new(self.config(timeouts))
    }
}

pub fn page() -> LoadParams {
    LoadParams::new("https://example.com/", None).expect("page")
}

#[cfg(unix)]
pub fn shot() -> Request {
    Request::Screenshot(ScreenshotParams::new(false))
}

#[cfg(unix)]
fn t_ok_roundtrip() {
    let root = Root::new("ok", "ok");
    let mut h = root.host(base_timeouts());
    assert_eq!(count(&root.0, "spawns"), 0, "lazy: no spawn at new()");
    assert_eq!(h.host_generation(), 0);
    let r = h.load(&page(), 1).expect("load");
    assert_eq!(r.final_url(), "https://example.com/");
    assert_eq!(r.status(), Some(200));
    assert_eq!(h.host_generation(), 1);
    assert_eq!(h.hello().expect("hello").host_version, "0.0.0");
    match h.call_on_page(&page(), 1, shot()).expect("shot") {
        MethodResult::Screenshot(s) => assert_eq!((s.width(), s.height()), (1280, 800)),
        other => panic!("unexpected {other:?}"),
    }
    let vis = Request::Visibility(VisibilityParams::new("#a").unwrap());
    match h.call_on_page(&page(), 1, vis).expect("vis") {
        MethodResult::Visibility(v) => assert!(v.visible()),
        other => panic!("unexpected {other:?}"),
    }
    let bb = Request::BoundingBox(BoundingBoxParams::new("#a").unwrap());
    match h.call_on_page(&page(), 1, bb).expect("bb") {
        MethodResult::BoundingBox(b) => assert_eq!((b.x(), b.width()), (8.5, 120.25)),
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(count(&root.0, "loads"), 1);
    h.shutdown();
    assert!(h.pid().is_none());
    assert_gone(child_pid(&root, 1));
}

#[cfg(unix)]
fn t_invalid_request() {
    let root = Root::new("invalid", "ok");
    let mut h = root.host(base_timeouts());
    let e = h
        .call_on_page(&page(), 1, Request::Load(page()))
        .expect_err("load rejected");
    assert!(matches!(e, HostProcessError::InvalidRequest));
    let e = h
        .call_on_page(&page(), 1, Request::Shutdown)
        .expect_err("shutdown rejected");
    assert!(matches!(e, HostProcessError::InvalidRequest));
    // 写しの撮影の要求（TASK-135・`CDP-8`）は `capture_frozen`・`measure_frozen` だけが送る。
    for req in [
        Request::InspectDom,
        Request::MeasureFrozen(MeasureFrozenParams::new(1).expect("p")),
        Request::Screenshot(ScreenshotParams::frozen(1, FrozenArea::Viewport).expect("p")),
    ] {
        let e = h
            .call_on_page(&page(), 1, req)
            .expect_err("frozen rejected");
        assert!(matches!(e, HostProcessError::InvalidRequest));
    }
    assert_eq!(count(&root.0, "spawns"), 0);
}

#[cfg(unix)]
fn t_hello_timeout() {
    let root = Root::new("hello-timeout", "hello-timeout");
    // 遅い CI（Windows 等）でも偽ホストが pid を書き終えてから kill されるよう、
    // ハンドシェイク待ちは起動時間より十分長い 2 秒にする。
    let mut h = root.host(short_timeouts().with_handshake(Duration::from_secs(2)));
    let start = Instant::now();
    let e = h.load(&page(), 1).expect_err("timeout");
    assert!(
        matches!(e, HostProcessError::Timeout(TimeoutPhase::Handshake)),
        "{e:?}"
    );
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(h.pid().is_none());
    assert_gone(child_pid(&root, 1));
}

#[cfg(unix)]
fn t_bad_protocol_range() {
    let root = Root::new("bad-range", "bad-protocol-range");
    let mut h = root.host(base_timeouts());
    let e = h.load(&page(), 1).expect_err("mismatch");
    assert!(matches!(e, HostProcessError::ProtocolMismatch), "{e:?}");
    assert!(h.pid().is_none());
    assert_eq!(h.host_generation(), 0);
}

#[cfg(unix)]
fn t_crash_then_restart() {
    let root = Root::new("crash", "crash-after-hello\nok");
    let mut h = root.host(base_timeouts());
    let e = h.load(&page(), 1).expect_err("crash");
    assert!(matches!(e, HostProcessError::Crashed), "{e:?}");
    assert_eq!(h.host_generation(), 1);
    assert!(h.pid().is_none());
    h.load(&page(), 1).expect("restarted");
    assert_eq!(h.host_generation(), 2);
    assert_eq!(count(&root.0, "spawns"), 2);
}

#[cfg(unix)]
fn t_load_timeout() {
    let root = Root::new("hang-load", "hang-load");
    let mut h = root.host(short_timeouts());
    let start = Instant::now();
    let e = h.load(&page(), 1).expect_err("timeout");
    assert!(
        matches!(e, HostProcessError::Timeout(TimeoutPhase::Load)),
        "{e:?}"
    );
    let el = start.elapsed();
    assert!(
        el >= Duration::from_millis(400) && el < Duration::from_secs(5),
        "{el:?}"
    );
    assert_gone(child_pid(&root, 1));
}

/// RENDER-4: ホスト自身が `timeout` を返したら（応答できてもエンジンが止まっていることがある）ホストを kill して
/// エラーを返し、次の呼び出しで新しいホストを立てる。ブレーカーには数えない。
#[cfg(unix)]
fn t_host_reported_timeout_restarts() {
    // ブレーカーの閾値（60 s に 3 回）と同じ回数だけ続けて時間切れにしても、4 回目は新しいホストで通る。
    let root = Root::new(
        "host-to-load",
        "host-timeout\nhost-timeout\nhost-timeout\nok",
    );
    let mut h = root.host(base_timeouts());
    for n in 1..=3 {
        let e = h.load(&page(), 1).expect_err("host timeout");
        assert!(
            matches!(&e, HostProcessError::Host(he) if he.kind() == HostErrorKind::Timeout),
            "{e:?}"
        );
        assert_eq!(h.pid(), None, "host is discarded");
        assert_gone(child_pid(&root, n));
    }
    h.load(&page(), 1).expect("restarted");
    assert_eq!(h.host_generation(), 4);

    let root = Root::new("host-to-shot", "shot-host-timeout\nok");
    let mut h = root.host(base_timeouts());
    let e = h
        .call_on_page(&page(), 1, shot())
        .expect_err("host timeout");
    assert!(
        matches!(&e, HostProcessError::Host(he) if he.kind() == HostErrorKind::Timeout),
        "{e:?}"
    );
    assert_gone(child_pid(&root, 1));
    h.call_on_page(&page(), 1, shot()).expect("restarted");
    assert_eq!(count(&root.0, "spawns"), 2);
}

/// RENDER-4（#1918）: ホストが `timeout` を返してから終了していたら `Crashed` にしてブレーカーに数える。
#[cfg(unix)]
fn t_exit_after_host_timeout() {
    use fandhe_browser_render::host_process::BREAKER_THRESHOLD;
    let root = Root::new("exit-to", "exit-after-timeout");
    let mut h = root.host(base_timeouts());
    for n in 1..=BREAKER_THRESHOLD {
        let e = h.load(&page(), 1).expect_err("exited");
        assert!(matches!(e, HostProcessError::Crashed), "{e:?}");
        assert_gone(child_pid(&root, n));
    }
    assert!(matches!(
        h.load(&page(), 1),
        Err(HostProcessError::CircuitOpen)
    ));
}

#[cfg(unix)]
fn t_query_timeouts() {
    let root = Root::new("hang-query", "hang-query");
    let mut h = root.host(short_timeouts());
    let e = h.call_on_page(&page(), 1, shot()).expect_err("timeout");
    assert!(
        matches!(e, HostProcessError::Timeout(TimeoutPhase::Screenshot)),
        "{e:?}"
    );
    assert_gone(child_pid(&root, 1));
    let bb = Request::BoundingBox(BoundingBoxParams::new("#a").unwrap());
    let e = h.call_on_page(&page(), 1, bb).expect_err("timeout");
    assert!(
        matches!(e, HostProcessError::Timeout(TimeoutPhase::ElementQuery)),
        "{e:?}"
    );
    assert_gone(child_pid(&root, 2));
}

#[cfg(unix)]
fn t_protocol_violations() {
    let root = Root::new("garbage", "garbage-frame");
    let mut h = root.host(base_timeouts());
    let e = h.load(&page(), 1).expect_err("garbage");
    assert!(
        matches!(
            e,
            HostProcessError::ProtocolViolation(ProtocolError::InvalidJson)
        ),
        "{e:?}"
    );
    let root = Root::new("oversize", "oversize-frame");
    let mut h = root.host(base_timeouts());
    let e = h.load(&page(), 1).expect_err("oversize");
    assert!(
        matches!(
            e,
            HostProcessError::ProtocolViolation(ProtocolError::FrameTooLarge { .. })
        ),
        "{e:?}"
    );
    let root = Root::new("id-mismatch", "id-mismatch");
    let mut h = root.host(base_timeouts());
    let e = h.load(&page(), 1).expect_err("id mismatch");
    assert!(
        matches!(
            e,
            HostProcessError::ProtocolViolation(ProtocolError::InvalidMessage(_))
        ),
        "{e:?}"
    );
    assert!(h.pid().is_none());
}

#[cfg(unix)]
fn t_slow_shutdown_is_killed_after_grace() {
    let root = Root::new("slow-shutdown", "slow-shutdown");
    let mut h = root.host(short_timeouts());
    h.load(&page(), 1).expect("load");
    let start = Instant::now();
    h.shutdown();
    let el = start.elapsed();
    assert!(
        el >= Duration::from_millis(300) && el < Duration::from_secs(3),
        "{el:?}"
    );
    assert!(h.pid().is_none());
    assert_gone(child_pid(&root, 1));
}

/// RENDER-3・SEC-2・TASK-38・TASK-134・MS-12: 起動時の一覧は egress の指定の後ろに `--allowed-target <url>` の組で
/// 正規形のまま渡る（ホストの読み込みの検査が主フレームと scheme を照合する）。一覧が空なら付かない（`t_dump_env_args_cwd`）。
#[cfg(unix)]
fn t_dump_args_allowed_targets() {
    use fandhe_browser_core::{AllowedTarget, AllowedTargets};
    let root = Root::new("dump-allowed", "dump");
    let list = AllowedTargets::new(
        ["http://LocalHost:3000/", "https://[0:0:0:0:0:0:0:1]:8443"]
            .map(|t| AllowedTarget::parse(t).expect("target")),
    );
    let mut h = HostProcess::new(root.config(base_timeouts()).with_allowed_targets(list));
    h.load(&page(), 1).expect("load");
    let obs: Value =
        serde_json::from_str(&std::fs::read_to_string(root.0.join("obs-dump.json")).unwrap())
            .unwrap();
    let args: Vec<&str> = obs["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(args[..2], ["--stdio", "--egress-proxy-port"], "{args:?}");
    assert_eq!(
        args[3..],
        [
            "--allowed-target",
            "http://localhost:3000",
            "--allowed-target",
            "https://[::1]:8443"
        ],
        "{args:?}"
    );
}

#[cfg(unix)]
fn t_dump_env_args_cwd() {
    let root = Root::new("dump", "dump");
    let mut h = root.host(base_timeouts());
    h.load(&page(), 1).expect("load");
    let workdir = h.workdir_path().expect("workdir");
    let obs: Value =
        serde_json::from_str(&std::fs::read_to_string(root.0.join("obs-dump.json")).unwrap())
            .unwrap();
    let args: Vec<&str> = obs["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    // 隔離なしでもプロキシ経由（RENDER-3・SEC-2）。末尾に `--egress-proxy-port <port>` が付く。
    assert_eq!(&args[..HOST_ARGS.len()], HOST_ARGS);
    assert_eq!(args.len(), HOST_ARGS.len() + 2, "{args:?}");
    assert_eq!(args[HOST_ARGS.len()], "--egress-proxy-port");
    let names: BTreeSet<String> = obs["env"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    for forced in FORCED_ENV_NAMES {
        assert!(names.contains(*forced), "missing forced {forced}");
    }
    #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
    let mut allowed: BTreeSet<String> = FORCED_ENV_NAMES
        .iter()
        .chain(PASSTHROUGH_ENV_NAMES)
        .map(|s| s.to_string())
        .collect();
    // macOS は `env_clear` 後でもプロセス起動時に CoreFoundation が
    // `__CF_USER_TEXT_ENCODING` を子の環境へ注入する。親から継承した値ではなく
    // 本 crate の許可リストの漏れでもないため、OS 注入名に限って許容する。
    #[cfg(target_os = "macos")]
    allowed.insert("__CF_USER_TEXT_ENCODING".to_string());
    assert_eq!(
        names.difference(&allowed).count(),
        0,
        "extra env: {names:?}"
    );
    assert!(!names.contains("PATH"));
    // macOS では `/var` が `/private/var` への symlink で、子は正規化済みの cwd を報告する。
    // 両辺を canonicalize してから完全一致で比べる。
    assert_eq!(
        std::fs::canonicalize(obs["cwd"].as_str().unwrap()).unwrap(),
        std::fs::canonicalize(&workdir).unwrap()
    );
    assert_eq!(obs["mode"].as_u64().unwrap(), 0o700);
    let name = workdir.file_name().unwrap().to_string_lossy().into_owned();
    assert!(name.starts_with("fandhe-render-"), "{name}");
    assert_eq!(workdir.parent().unwrap(), root.0.as_path());
    h.shutdown();
    assert!(!workdir.exists(), "workdir must be deleted");
}

#[cfg(unix)]
fn t_reload_on_generation_change() {
    let root = Root::new("reload", "ok");
    let mut h = root.host(base_timeouts());
    h.call_on_page(&page(), 1, shot()).expect("1");
    h.call_on_page(&page(), 1, shot()).expect("2");
    assert_eq!(count(&root.0, "loads"), 1, "same page, same generations");
    h.call_on_page(&page(), 2, shot()).expect("3");
    assert_eq!(count(&root.0, "loads"), 2, "navigation generation changed");
}

#[cfg(unix)]
fn t_reload_after_crash() {
    let root = Root::new("reload-crash", "crash-on-screenshot\nok");
    let mut h = root.host(base_timeouts());
    let e = h.call_on_page(&page(), 1, shot()).expect_err("crash");
    assert!(matches!(e, HostProcessError::Crashed), "{e:?}");
    assert_eq!(count(&root.0, "loads"), 1);
    h.call_on_page(&page(), 1, shot()).expect("retry");
    assert_eq!(h.host_generation(), 2);
    assert_eq!(count(&root.0, "loads"), 2, "new host must reload the page");
}

#[cfg(unix)]
fn t_circuit_breaker() {
    let root = Root::new("breaker", "crash-on-start");
    let mut h = root.host(base_timeouts());
    for _ in 0..3 {
        let e = h.load(&page(), 1).expect_err("exit before hello");
        assert!(matches!(e, HostProcessError::ExitedBeforeHello), "{e:?}");
        // 固定文言のみ（URL・パス・stderr を含めない）。
        assert_eq!(
            e.to_string(),
            "render host exited before completing startup"
        );
    }
    assert_eq!(count(&root.0, "spawns"), 3);
    let e = h.load(&page(), 1).expect_err("open");
    assert!(matches!(e, HostProcessError::CircuitOpen), "{e:?}");
    assert_eq!(count(&root.0, "spawns"), 3, "no spawn while open");
}

#[cfg(unix)]
fn t_profile_isolation() {
    let root = Root::new("prof", "ok");
    let mut a = root.host(base_timeouts());
    let mut b = root.host(base_timeouts());
    a.load(&page(), 1).expect("a");
    b.load(&page(), 1).expect("b");
    assert_ne!(a.pid(), b.pid());
    assert_ne!(a.workdir_path(), b.workdir_path());
}

#[cfg(unix)]
fn t_stderr_tail() {
    let root = Root::new("stderr", "stderr-flood");
    let mut h = root.host(base_timeouts());
    let e = h.load(&page(), 1).expect_err("crash");
    assert!(matches!(e, HostProcessError::Crashed), "{e:?}");
    let d = h.diagnostics().stderr_tail;
    assert!(d.len() <= 8192, "{}", d.len());
    assert!(
        d.ends_with("tail-marker https://a.example/p?<redacted>\n"),
        "{d:?}"
    );
    assert!(!d.contains("secret"));
    assert!(!format!("{e:?}{e}").contains("secret"));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn t_rss_limit() {
    let root = Root::new("rss", "rss");
    let cfg = root
        .config(base_timeouts())
        .with_rss_limit_bytes(48 * 1024 * 1024)
        .with_rss_poll_interval(Duration::from_millis(50));
    let mut h = HostProcess::new(cfg);
    let e = h.load(&page(), 1).expect_err("rss");
    assert!(
        matches!(e, HostProcessError::ResourceLimitExceeded),
        "{e:?}"
    );
    assert_gone(child_pid(&root, 1));
}

/// RENDER-4: ホストが時間切れを返しても、その前に RSS の上限を超えていたら `ResourceLimitExceeded` にしてブレーカーに数える。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn t_rss_limit_after_host_timeout() {
    use fandhe_browser_render::host_process::BREAKER_THRESHOLD;
    let root = Root::new("rss-to", "rss-after-timeout");
    let cfg = root
        .config(base_timeouts())
        .with_rss_limit_bytes(48 * 1024 * 1024)
        .with_rss_poll_interval(Duration::from_millis(50));
    let mut h = HostProcess::new(cfg);
    for _ in 0..BREAKER_THRESHOLD {
        let e = h.load(&page(), 1).expect_err("rss");
        assert!(
            matches!(e, HostProcessError::ResourceLimitExceeded),
            "{e:?}"
        );
    }
    assert!(matches!(
        h.load(&page(), 1),
        Err(HostProcessError::CircuitOpen)
    ));
}

/// hello 前に RSS 上限を超えた場合は、版の案内に化けず `ResourceLimitExceeded` になる（#1539）。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn t_rss_limit_before_hello() {
    let root = Root::new("rss-hello", "rss-before-hello");
    let cfg = root
        .config(base_timeouts())
        .with_rss_limit_bytes(48 * 1024 * 1024)
        .with_rss_poll_interval(Duration::from_millis(50));
    let mut h = HostProcess::new(cfg);
    let e = h.load(&page(), 1).expect_err("rss");
    assert!(
        matches!(e, HostProcessError::ResourceLimitExceeded),
        "{e:?}"
    );
}

// ---------------------------------------------------------------------------
// egress 隔離（RENDER-3・#1436）
// ---------------------------------------------------------------------------

/// 隔離できない環境で `required` なら起動せず、理由つきのエラーを返す。ブレーカーには数えない。
fn t_required_unavailable_does_not_spawn() {
    let root = Root::new("iso-required", "ok");
    let cfg = root
        .config(base_timeouts())
        .with_egress_isolation(EgressIsolationMode::Required)
        .with_isolation_probe(IsolationProbe::Unavailable(
            EgressIsolationUnavailable::SandboxToolNotFound,
        ));
    let mut h = HostProcess::new(cfg);
    for _ in 0..5 {
        let e = h.load(&page(), 1).expect_err("required must refuse");
        assert!(
            matches!(
                e,
                HostProcessError::EgressIsolationUnavailable(
                    EgressIsolationUnavailable::SandboxToolNotFound
                )
            ),
            "{e:?}"
        );
    }
    assert_eq!(count(&root.0, "spawns"), 0, "host must never be started");
    assert_eq!(
        HostProcessError::EgressIsolationUnavailable(
            EgressIsolationUnavailable::SandboxToolNotFound
        )
        .to_string(),
        "render host egress isolation is required but unavailable"
    );
    assert!(h.pid().is_none());
}

/// `$HOME`・WorkDir の親を隠せない理由（#1485・#1492）も `required` では起動せず、理由つきで拒否する。
fn t_required_hide_failures_do_not_spawn() {
    for reason in [
        EgressIsolationUnavailable::HomeNotHideable,
        EgressIsolationUnavailable::WorkDirParentNotHideable,
    ] {
        let root = Root::new("iso-required-hide", "ok");
        let cfg = root
            .config(base_timeouts())
            .with_egress_isolation(EgressIsolationMode::Required)
            .with_isolation_probe(IsolationProbe::Unavailable(reason));
        let mut h = HostProcess::new(cfg);
        for _ in 0..5 {
            let e = h.load(&page(), 1).expect_err("required must refuse");
            assert!(
                matches!(&e, HostProcessError::EgressIsolationUnavailable(r) if *r == reason),
                "{e:?}"
            );
        }
        assert_eq!(count(&root.0, "spawns"), 0, "host must never be started");
        assert!(h.pid().is_none());
    }
}

// 使うテストが unix 限定のため、Windows では dead_code にならないよう cfg を揃える。
#[cfg(unix)]
type Warnings = std::sync::Arc<std::sync::Mutex<Vec<EgressIsolationWarning>>>;

#[cfg(unix)]
fn with_warning_sink(cfg: HostProcessConfig) -> (HostProcessConfig, Warnings) {
    let sink: Warnings = Warnings::default();
    let s2 = std::sync::Arc::clone(&sink);
    let cfg = cfg.with_isolation_warning(std::sync::Arc::new(move |r| {
        s2.lock().unwrap().push(r);
    }));
    (cfg, sink)
}

/// 隔離できない環境で `best-effort` なら、警告を 1 回だけ出して従来どおり起動する。
#[cfg(unix)]
fn t_best_effort_warns_once_and_starts_unwrapped() {
    let root = Root::new("iso-besteffort", "dump");
    let reason = EgressIsolationUnavailable::UnsupportedPlatform;
    let (cfg, sink) = with_warning_sink(
        root.config(base_timeouts())
            .with_egress_isolation(EgressIsolationMode::BestEffort)
            .with_isolation_probe(IsolationProbe::Unavailable(reason)),
    );
    let mut h = HostProcess::new(cfg);
    h.load(&page(), 1).expect("starts without isolation");
    assert_eq!(
        h.egress_isolation(),
        Some(EgressIsolationStatus::Unisolated(reason))
    );
    let obs: Value =
        serde_json::from_str(&std::fs::read_to_string(root.0.join("obs-dump.json")).unwrap())
            .unwrap();
    // 隔離できなくても本体側のプロキシ経由にする（RENDER-3・SEC-2）。
    let args = obs["args"].as_array().unwrap();
    assert_eq!(args.len(), 3, "{args:?}");
    assert_eq!(args[0], "--stdio");
    assert_eq!(args[1], "--egress-proxy-port");
    assert!(args[2].as_str().unwrap().parse::<u16>().unwrap() > 0);
    assert_eq!(
        *sink.lock().unwrap(),
        vec![EgressIsolationWarning::Unisolated(reason)]
    );
    // 再起動しても警告は HostProcess ごとに 1 回。
    h.shutdown();
    h.load(&page(), 1).expect("restart");
    assert_eq!(count(&root.0, "spawns"), 2);
    assert_eq!(
        *sink.lock().unwrap(),
        vec![EgressIsolationWarning::Unisolated(reason)]
    );
}

#[cfg(target_os = "linux")]
fn wait_gone(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !std::path::Path::new(&format!("/proc/{pid}")).exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("process {pid} is still alive");
}

/// CI（GitHub Actions）では隔離が使えることを必須にするか（RENDER-3・#1451）。
/// GitHub が設定する値 `true` と完全一致する場合だけ true（大文字小文字は区別する）。
fn ci_requires_sandbox(github_actions: Option<&str>) -> bool {
    github_actions == Some("true")
}

fn t_ci_guard_requires_sandbox_only_on_github_actions() {
    assert!(ci_requires_sandbox(Some("true")));
    assert!(!ci_requires_sandbox(None));
    for v in ["false", "TRUE", "1", ""] {
        assert!(!ci_requires_sandbox(Some(v)), "{v:?}");
    }
}

/// 隔離系テストの入口。`probe_system()` の結果を 1 行出し、CI 上で Err なら理由つきで panic する。
/// ローカルで bwrap が無い場合は Err を返し、呼び出し側が Err の分岐を検証する。
#[cfg(target_os = "linux")]
fn system_probe_for(test: &str) -> Result<(), EgressIsolationUnavailable> {
    let r = fandhe_browser_render::host_process::probe_system();
    match &r {
        Ok(()) => eprintln!("{test}: egress isolation probe: bwrap available"),
        Err(reason) => {
            eprintln!("{test}: egress isolation probe: unavailable ({reason})");
            if ci_requires_sandbox(std::env::var("GITHUB_ACTIONS").ok().as_deref()) {
                panic!(
                    "GITHUB_ACTIONS=true requires bwrap egress isolation on Linux, but probe failed: {reason}"
                );
            }
        }
    }
    r
}

/// 実環境（Linux）の判定に従う。bwrap が使える環境では argv・RSS の pid・終了処理を確かめ、
/// 使えない環境では `required` が起動しないことを確かめる（どちらの分岐も具体値で assert）。
#[cfg(target_os = "linux")]
fn t_system_probe_branch() {
    use fandhe_browser_render::host_process::IsolationBackend;
    match system_probe_for("egress_system_probe_branch") {
        Ok(()) => {
            let root = Root::new_visible("ok", "dump");
            // FS の可視性の観測用（RENDER-3・#1485・#1492）。`/tmp`・`/var/tmp`・`/dev/shm` の番兵
            // （ファイルと UDS。兄弟 WorkDir 相当）と `$HOME` の既存ファイル（このクレートの
            // Cargo.toml）が内側から見えないこと。偽ホストは名前から同じパスを組み立てて確かめる。
            let pid = std::process::id();
            let mut sentinels: Vec<std::path::PathBuf> = Vec::new();
            let mut listeners = Vec::new();
            for dir in ["/tmp", "/var/tmp", "/dev/shm"] {
                let file = std::path::PathBuf::from(dir).join(format!("fb-hp-sentinel-{pid}"));
                let sock = std::path::PathBuf::from(dir).join(format!("fb-hp-sentinel-{pid}.sock"));
                let _ = std::fs::remove_file(&sock);
                let made = std::fs::write(&file, b"x").is_ok()
                    && std::os::unix::net::UnixListener::bind(&sock)
                        .map(|l| listeners.push(l))
                        .is_ok();
                if made {
                    sentinels.push(file);
                    sentinels.push(sock);
                } else {
                    // CI では 3 か所とも作れることを必須にする（空振りさせない）。
                    assert!(
                        !ci_requires_sandbox(std::env::var("GITHUB_ACTIONS").ok().as_deref()),
                        "CI must be able to create sentinels under {dir}"
                    );
                    let _ = std::fs::remove_file(&file);
                }
            }
            let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            let manifest_under_home = home
                .as_deref()
                .and_then(|h| std::fs::canonicalize(h).ok())
                .zip(std::fs::canonicalize(manifest).ok())
                .is_some_and(|(h, m)| m.starts_with(h));
            if ci_requires_sandbox(std::env::var("GITHUB_ACTIONS").ok().as_deref()) {
                assert!(manifest_under_home, "CI checks out the repo under $HOME");
            }
            let cfg = root
                .config_system(base_timeouts())
                .with_egress_isolation(EgressIsolationMode::Required)
                .with_rss_poll_interval(Duration::from_millis(50));
            let mut h = HostProcess::new(cfg);
            h.load(&page(), 1).expect("wrapped host starts");
            assert_eq!(
                h.egress_isolation(),
                Some(EgressIsolationStatus::Isolated(IsolationBackend::Bwrap))
            );
            let workdir = std::fs::canonicalize(h.workdir_path().unwrap()).unwrap();
            let obs: Value = serde_json::from_str(
                &std::fs::read_to_string(workdir.join("obs-dump.json")).unwrap(),
            )
            .unwrap();
            let args: Vec<&str> = obs["args"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            let sock = workdir.join("egress-proxy.sock");
            assert_eq!(
                args,
                ["--stdio", "--egress-relay-uds", sock.to_str().unwrap()]
            );
            // pid 名前空間（RENDER-3）: ホストから本体と起動した子（外側の pid）が見えない。
            // ns 内ではホストの親は init 役の bwrap（pid 1）で、自身の pid（pid-1 ファイル）は 2。
            let wrapper_pid = h.pid().expect("wrapper pid");
            let seen: Vec<u64> = obs["proc_pids"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_u64().unwrap())
                .collect();
            assert!(seen.contains(&1), "ns init visible: {seen:?}");
            assert!(
                !seen.contains(&u64::from(std::process::id())),
                "parent pid must be hidden: {seen:?}"
            );
            assert!(
                !seen.contains(&u64::from(wrapper_pid)),
                "wrapper pid must be hidden: {seen:?}"
            );
            assert_eq!(obs["ppid"], 1);
            assert_eq!(support::child_pid_in(&workdir, 1), 2);
            // tmpfs の容量上限（RENDER-3・#1498）: bwrap が `--size` に対応していれば、内側の `/tmp` は
            // 64 MiB（mountinfo では `size=65536k`）の tmpfs。非対応の版では上限なし（`size=65536k` を
            // 含まない）。対応の有無は同じ bwrap の `--help` で判定する（本番の機能検出と同じ根拠）。
            let help = std::process::Command::new("/usr/bin/bwrap")
                .arg("--help")
                .env_clear()
                .output();
            if let Ok(help) = &help {
                let supports_size = help
                    .stdout
                    .split(|b| b.is_ascii_whitespace())
                    .any(|t| t == b"--size");
                let tmp_mount = &obs["mounts"]["/tmp"];
                if tmp_mount.is_object() {
                    assert_eq!(tmp_mount["fstype"], "tmpfs", "{tmp_mount}");
                    let opts = tmp_mount["super_opts"].as_str().unwrap();
                    assert_eq!(
                        opts.split(',').any(|o| o == "size=65536k"),
                        supports_size,
                        "{tmp_mount}"
                    );
                } else {
                    // /tmp が別の場所への symlink などでマウント点として現れない環境。CI では必須にする。
                    assert!(
                        !ci_requires_sandbox(std::env::var("GITHUB_ACTIONS").ok().as_deref()),
                        "CI must show /tmp as a mount point: {}",
                        obs["mounts"]
                    );
                }
            } else if let Err(err) = &help {
                // 結合テストからは `select_trusted` に届かないため `/usr/bin/bwrap` 固定。CI では
                // 実行できなければ黙ってスキップせず失敗にする（#1502）。
                assert!(
                    !ci_requires_sandbox(std::env::var("GITHUB_ACTIONS").ok().as_deref()),
                    "CI must be able to run /usr/bin/bwrap --help: {err}"
                );
            }
            // FS の隠蔽（RENDER-3・#1485）: `/tmp` の番兵（ファイルと UDS）は見えない。`$HOME` 配下の
            // 既存ファイルも見えない。偽ホストが起動して応答できたこと自体が、`$HOME` 配下の実行
            // ファイルが `--ro-bind` で戻った証拠になる。
            let visible = &obs["visible"];
            for sentinel in &sentinels {
                assert_eq!(visible[sentinel.to_str().unwrap()], false, "{visible}");
            }
            if manifest_under_home {
                assert_eq!(visible[manifest], false, "{visible}");
            }
            for sentinel in &sentinels {
                let _ = std::fs::remove_file(sentinel);
            }
            drop(listeners);
            // RSS 監視は bwrap ではなく 2 段下（外側の pid でのホスト）を辿る。
            let deadline = Instant::now() + Duration::from_secs(5);
            while h.monitored_pid().is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            let host_pid = h.monitored_pid().expect("monitored host pid");
            assert_ne!(host_pid, wrapper_pid, "wrapper pid differs from host pid");
            let tree = outer_tree(wrapper_pid);
            assert_eq!(tree.len(), 2, "wrapper -> init -> host: {tree:?}");
            assert_eq!(tree[1], host_pid);
            assert_eq!(nspid(host_pid), vec![host_pid, 2], "NSpid of the host");
            // 終了処理: ラッパーを kill すると、init 役もホストも残らない。
            h.shutdown();
            assert!(!workdir.exists());
            wait_gone(host_pid);
            wait_gone(tree[0]);
            wait_gone(wrapper_pid);
        }
        Err(reason) => {
            let root = Root::new("iso-system-ng", "ok");
            let cfg = root
                .config_system(base_timeouts())
                .with_egress_isolation(EgressIsolationMode::Required);
            let mut h = HostProcess::new(cfg);
            let e = h.load(&page(), 1).expect_err("required must refuse");
            assert!(
                matches!(&e, HostProcessError::EgressIsolationUnavailable(r) if *r == reason),
                "{e:?}"
            );
            assert_eq!(count(&root.0, "spawns"), 0);
        }
    }
}

/// 外側の pid 名前空間で、`wrapper` の子孫を 1 本道で辿った pid 列（子が 1 件の間だけ）。
#[cfg(target_os = "linux")]
fn outer_tree(wrapper: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let mut cur = wrapper;
    while let Ok(t) = std::fs::read_to_string(format!("/proc/{cur}/task/{cur}/children")) {
        let kids: Vec<u32> = t.split_whitespace().map(|p| p.parse().unwrap()).collect();
        match kids.as_slice() {
            [only] => {
                out.push(*only);
                cur = *only;
            }
            _ => break,
        }
    }
    out
}

/// `/proc/<pid>/status` の `NSpid`（外側から内側へ並ぶ pid）。
#[cfg(target_os = "linux")]
fn nspid(pid: u32) -> Vec<u32> {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix("NSpid:"))
        .unwrap()
        .split_whitespace()
        .map(|p| p.parse().unwrap())
        .collect()
}

/// `root` 配下を cmdline に含むプロセス（bwrap・init 役・ホスト）の外側 pid を、`stop` が立つまで
/// 集め続ける。ns 内の pid（pid-N ファイル）は外側の `/proc` では引けないため、失敗する load の
/// 後始末（ホストの消滅）を外側の pid で確かめるために使う。
#[cfg(target_os = "linux")]
fn spawn_pid_collector(
    root: &std::path::Path,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<BTreeSet<u32>> {
    let needle = root.to_string_lossy().into_owned();
    std::thread::spawn(move || {
        let mut found = BTreeSet::new();
        while !stop.load(std::sync::atomic::Ordering::SeqCst) {
            if let Ok(d) = std::fs::read_dir("/proc") {
                for e in d.flatten() {
                    let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok())
                    else {
                        continue;
                    };
                    if pid == std::process::id() {
                        continue;
                    }
                    if let Ok(c) = std::fs::read(e.path().join("cmdline"))
                        && String::from_utf8_lossy(&c).contains(&needle)
                    {
                        found.insert(pid);
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        found
    })
}

/// bwrap 越しでも、タイムアウトで kill した後にホストが残らない。
#[cfg(target_os = "linux")]
fn t_system_probe_timeout_kills_wrapped_host() {
    if system_probe_for("egress_system_timeout_kills_wrapped_host").is_err() {
        return; // 隔離できない環境では上のテストが required の拒否を確かめる。
    }
    let root = Root::new_visible("to", "hang-load");
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let collector = spawn_pid_collector(&root.0, stop.clone());
    let mut h = HostProcess::new(root.config_system(short_timeouts()));
    let e = h.load(&page(), 1).expect_err("timeout");
    assert!(
        matches!(e, HostProcessError::Timeout(TimeoutPhase::Load)),
        "{e:?}"
    );
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let pids = collector.join().unwrap();
    assert!(pids.len() >= 3, "bwrap, init and host seen: {pids:?}");
    pids.into_iter().for_each(wait_gone);
}

/// bwrap 越しでも RSS 上限超過でホスト本体（bwrap の子）が落ちる。bwrap 自身の RSS では判定しない。
#[cfg(target_os = "linux")]
fn t_system_probe_rss_limit_kills_wrapped_host() {
    if system_probe_for("egress_system_rss_limit_kills_wrapped_host").is_err() {
        return;
    }
    let root = Root::new_visible("rss", "rss");
    let cfg = root
        .config_system(base_timeouts())
        .with_rss_limit_bytes(48 * 1024 * 1024)
        .with_rss_poll_interval(Duration::from_millis(50));
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let collector = spawn_pid_collector(&root.0, stop.clone());
    let mut h = HostProcess::new(cfg);
    let e = h.load(&page(), 1).expect_err("rss");
    assert!(
        matches!(e, HostProcessError::ResourceLimitExceeded),
        "{e:?}"
    );
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let pids = collector.join().unwrap();
    assert!(pids.len() >= 3, "bwrap, init and host seen: {pids:?}");
    pids.into_iter().for_each(wait_gone);
}

/// Windows は本体側のプロキシが無く送信先を許可リストに限れないため、`best-effort` でも隔離なしの
/// 起動を拒否し、ホストを起動しない（RENDER-3・SEC-2）。ブレーカーには数えない。
#[cfg(windows)]
fn t_windows_unisolated_launch_refused() {
    let root = Root::new("iso-windows", "ok");
    let reason = EgressIsolationUnavailable::UnsupportedPlatform;
    let cfg = root
        .config(base_timeouts())
        .with_egress_isolation(EgressIsolationMode::BestEffort)
        .with_isolation_probe(IsolationProbe::Unavailable(reason));
    let mut h = HostProcess::new(cfg);
    for _ in 0..5 {
        let e = h.load(&page(), 1).expect_err("must refuse");
        assert!(
            matches!(e, HostProcessError::EgressIsolationUnavailable(r) if r == reason),
            "{e:?}"
        );
    }
    assert_eq!(count(&root.0, "spawns"), 0, "host must never be started");
}

// ---- 操作モード（TASK-123・RENDER-10・RENDER-11・設計 §14） ----

/// 操作モードは実際の隔離状態が `Isolated` のときだけ起動する。隔離できない・内部アドレスを許す設定では
/// ホストを起動せず `InteractiveUnavailable` を返す（確定条件 7。隔離なしへ黙って落とさない）。
#[cfg(unix)]
fn t_interactive_requires_isolation() {
    use fandhe_browser_render::host_process::InteractiveUnavailable;
    let root = Root::new("int-refuse", "ok");
    let mut h = HostProcess::new(root.config(base_timeouts()).with_interactive(true));
    assert!(matches!(
        h.load(&page(), 1),
        Err(HostProcessError::InteractiveUnavailable(
            InteractiveUnavailable::NotIsolated(EgressIsolationUnavailable::SandboxToolNotFound)
        ))
    ));
    let mut h = HostProcess::new(
        root.config(base_timeouts())
            .with_interactive(true)
            .with_allow_private_network_access(true),
    );
    assert!(matches!(
        h.load(&page(), 1),
        Err(HostProcessError::InteractiveUnavailable(
            InteractiveUnavailable::PrivateNetworkAllowed
        ))
    ));
    // 起動時の一覧が空でなければ同じく起動しない（RENDER-3・SEC-2・TASK-134）。
    let list =
        fandhe_browser_core::AllowedTargets::new([fandhe_browser_core::AllowedTarget::parse(
            "http://localhost:3000",
        )
        .expect("target")]);
    let mut h = HostProcess::new(
        root.config(base_timeouts())
            .with_interactive(true)
            .with_allowed_targets(list),
    );
    assert!(matches!(
        h.load(&page(), 1),
        Err(HostProcessError::InteractiveUnavailable(
            InteractiveUnavailable::PrivateNetworkAllowed
        ))
    ));
    assert_eq!(count(&root.0, "spawns"), 0, "must not spawn");
    // 操作モードでない設定に操作モードの要求は送らない。
    let mut plain = root.host(base_timeouts());
    assert!(matches!(
        plain.call_interactive(Request::DomSnapshot),
        Err(HostProcessError::NotInteractive)
    ));
}

/// 呼び出しの合間にホストを外から kill し、終了する（ゾンビになる）まで待つ。reap は HostProcess が行う。
#[cfg(unix)]
fn kill_between_calls(pid: u32) {
    let _ = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let stat = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        if stat.is_empty() || stat.starts_with('Z') {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("process {pid} is still running");
}

/// 静的モードで合間にホストが死んだら、起動し直して読み直してから送る（TASK-123 の変更で退行しない）。
#[cfg(unix)]
fn t_static_reloads_after_host_died_between_calls() {
    let root = Root::new("dead-static", "ok");
    let mut h = root.host(base_timeouts());
    h.load(&page(), 1).expect("load");
    kill_between_calls(h.pid().expect("pid"));
    assert!(matches!(
        h.call_on_page(&page(), 1, shot()),
        Ok(MethodResult::Screenshot(_))
    ));
    assert_eq!(count(&root.0, "loads"), 2, "must reload on the new host");
    h.shutdown();
}

/// 撮影して、ホストの描画の大きさ（偽ホストは今の `set_viewport` の値を返す）を得る。
#[cfg(unix)]
fn shot_size(r: Result<MethodResult, HostProcessError>) -> (u32, u32) {
    match r {
        Ok(MethodResult::Screenshot(s)) => (s.width(), s.height()),
        other => panic!("screenshot: {other:?}"),
    }
}

#[cfg(unix)]
fn vp(w: u32, h: u32) -> ViewportParams {
    ViewportParams::new(w, h).expect("viewport")
}

/// RENDER-8・TASK-133・MS-12: 大きさは起動のたびに `hello` の後・`load` の前に送る（クラッシュ後の起動し直しを含む）。
/// 描画した後に変わったら、ホストを止めて新しい大きさで起動し直す。既定の大きさは送らない。
#[cfg(unix)]
fn t_viewport_resent_on_every_spawn() {
    let root = Root::new("vp-spawn", "ok");
    let mut h = root.host(base_timeouts());
    h.set_viewport(vp(800, 600));
    h.load(&page(), 1).expect("load");
    kill_between_calls(h.pid().expect("pid"));
    assert_eq!(shot_size(h.call_on_page(&page(), 1, shot())), (800, 600));
    h.set_viewport(vp(1280, 720));
    assert_eq!(shot_size(h.call_on_page(&page(), 1, shot())), (1280, 720));
    h.set_viewport(ViewportParams::DEFAULT);
    h.load(&page(), 2).expect("load default");
    assert_eq!(count(&root.0, "spawns"), 4);
    h.shutdown();
    let log = std::fs::read_to_string(root.0.join("requests")).expect("requests");
    let lines: Vec<&str> = log.lines().filter(|l| *l != "shutdown").collect();
    assert_eq!(
        lines,
        [
            "set_viewport 800x600",
            "load https://example.com/",
            "set_viewport 800x600",
            "load https://example.com/",
            "screenshot full_page=false",
            "set_viewport 1280x720",
            "load https://example.com/",
            "screenshot full_page=false",
            "load https://example.com/",
        ]
    );
}

/// RENDER-8・TASK-133: `hello` に `set_viewport` を載せない旧ホストには送らず、起動し直しもしない（既定の大きさで描く）。
#[cfg(unix)]
fn t_viewport_not_sent_to_old_host() {
    let root = Root::new("vp-old", "no-viewport");
    let mut h = root.host(base_timeouts());
    h.set_viewport(vp(800, 600));
    h.load(&page(), 1).expect("load");
    h.set_viewport(vp(1280, 720));
    assert_eq!(shot_size(h.call_on_page(&page(), 1, shot())), (1280, 800));
    assert_eq!(count(&root.0, "spawns"), 1);
    let log = std::fs::read_to_string(root.0.join("requests")).expect("requests");
    assert!(!log.contains("set_viewport"), "{log}");
    h.shutdown();
}

/// RENDER-8・TASK-133・MS-12: `with_require_viewport` なら、旧ホストには `load` を送る前に `MethodUnsupported` で断り、
/// ホストを残さない。既定の大きさなら旧ホストでも描く。
#[cfg(unix)]
fn t_viewport_required_refuses_old_host_before_load() {
    let root = Root::new("vp-require", "no-viewport");
    let mut h = HostProcess::new(root.config(base_timeouts()).with_require_viewport(true));
    h.set_viewport(vp(390, 844));
    let got = h.load(&page(), 1);
    assert!(
        matches!(got, Err(HostProcessError::MethodUnsupported)),
        "{got:?}"
    );
    assert_eq!(h.pid(), None, "host must not be kept");
    let log = std::fs::read_to_string(root.0.join("requests")).unwrap_or_default();
    assert!(!log.contains("load"), "{log}");
    h.set_viewport(ViewportParams::DEFAULT);
    h.load(&page(), 2).expect("load default");
    assert_eq!(shot_size(h.call_on_page(&page(), 2, shot())), (1280, 800));
    // 既定の大きさで動いている旧ホストを使い回さない（撮影だけの再読み込みでも断る）。
    h.set_viewport(vp(390, 844));
    let got = h.call_on_page(&page(), 2, shot());
    assert!(
        matches!(got, Err(HostProcessError::MethodUnsupported)),
        "{got:?}"
    );
    h.set_viewport(ViewportParams::DEFAULT);
    h.load(&page(), 3).expect("load default again");
    h.set_viewport(vp(390, 844));
    let got = h.load(&page(), 4);
    assert!(
        matches!(got, Err(HostProcessError::MethodUnsupported)),
        "{got:?}"
    );
    assert_eq!(h.pid(), None, "running host must not be reused");
    h.shutdown();
}

/// RENDER-8・TASK-133・MS-12: `with_require_viewport` なら、旧ホストが求めた大きさと違う大きさで撮ったビューポートの
/// 画像を成功にしない。全ページ・要素・範囲の撮影と、`with_require_viewport` なしでは比べない。
#[cfg(unix)]
fn t_viewport_required_checks_old_host_shot_size() {
    let root = Root::new("vp-size", "no-viewport-small");
    let mut h = HostProcess::new(root.config(base_timeouts()).with_require_viewport(true));
    h.load(&page(), 1).expect("load");
    let got = h.call_on_page(&page(), 1, shot());
    assert!(
        matches!(got, Err(HostProcessError::MethodUnsupported)),
        "{got:?}"
    );
    for (params, size) in [
        (ScreenshotParams::new(true), (1024, 2400)),
        (
            ScreenshotParams::element("#a").expect("selector"),
            (120, 18),
        ),
        (
            ScreenshotParams::page_clip([1, 2, 30, 40]).expect("clip"),
            (30, 40),
        ),
    ] {
        let got = h.call_on_page(&page(), 1, Request::Screenshot(params));
        assert_eq!(shot_size(got), size);
    }
    h.shutdown();

    let root = Root::new("vp-size-off", "no-viewport-small");
    let mut h = root.host(base_timeouts());
    h.load(&page(), 1).expect("load");
    assert_eq!(shot_size(h.call_on_page(&page(), 1, shot())), (1024, 768));
    h.shutdown();
}

/// RENDER-9・TASK-134・MS-12: `hello` に `screenshot.full_page` を載せない旧ホストへは全ページの撮影を送らず
/// `MethodUnsupported`（ホストは保ち、ビューポートの撮影は続けて使える）。載せるホストへは `full_page: true` を送る。
#[cfg(unix)]
fn t_full_page_not_sent_to_old_host() {
    let full = || Request::Screenshot(ScreenshotParams::new(true));
    let root = Root::new("fp-old", "no-full-page");
    let mut h = root.host(base_timeouts());
    h.load(&page(), 1).expect("load");
    let pid = h.pid();
    let got = h.call_on_page(&page(), 1, full());
    assert!(
        matches!(got, Err(HostProcessError::MethodUnsupported)),
        "{got:?}"
    );
    assert_eq!(h.pid(), pid, "host must be kept");
    assert_eq!(shot_size(h.call_on_page(&page(), 1, shot())), (1280, 800));
    let log = std::fs::read_to_string(root.0.join("requests")).expect("requests");
    assert!(!log.contains("full_page=true"), "{log}");
    h.shutdown();

    let root = Root::new("fp-new", "ok");
    let mut h = root.host(base_timeouts());
    h.load(&page(), 1).expect("load");
    assert_eq!(shot_size(h.call_on_page(&page(), 1, full())), (1280, 2400));
    let log = std::fs::read_to_string(root.0.join("requests")).expect("requests");
    assert!(log.contains("screenshot full_page=true"), "{log}");
    h.shutdown();
}

/// RENDER-9・TASK-134・MS-12: `hello` に `screenshot.element` を載せない旧ホストへは要素の撮影を送らず `MethodUnsupported`
/// （ホストは保ち、全ページの撮影は続けて使える）。載せるホストへは `selector` を送る（`full_page` は送らない）。
#[cfg(unix)]
fn t_element_not_sent_to_old_host() {
    let element = || Request::Screenshot(ScreenshotParams::element("#a").expect("p"));
    let root = Root::new("el-old", "no-element");
    let mut h = root.host(base_timeouts());
    h.load(&page(), 1).expect("load");
    let pid = h.pid();
    let got = h.call_on_page(&page(), 1, element());
    assert!(
        matches!(got, Err(HostProcessError::MethodUnsupported)),
        "{got:?}"
    );
    assert_eq!(h.pid(), pid, "host must be kept");
    let full = Request::Screenshot(ScreenshotParams::new(true));
    assert_eq!(shot_size(h.call_on_page(&page(), 1, full)), (1280, 2400));
    let log = std::fs::read_to_string(root.0.join("requests")).expect("requests");
    assert!(!log.contains("selector="), "{log}");
    h.shutdown();

    let root = Root::new("el-new", "ok");
    let mut h = root.host(base_timeouts());
    h.load(&page(), 1).expect("load");
    assert_eq!(shot_size(h.call_on_page(&page(), 1, element())), (120, 18));
    let log = std::fs::read_to_string(root.0.join("requests")).expect("requests");
    assert!(log.contains("screenshot selector=#a\n"), "{log}");
    h.shutdown();
}

/// RENDER-9・TASK-134: 操作モードでも、`screenshot.full_page` を載せないホストへは `call_on_page`・`call_interactive` の
/// どちらからも送らず `MethodUnsupported`（ホストとページは保ち、ビューポートの撮影は続けて使える）。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn t_interactive_full_page_not_sent_to_old_host() {
    let Some((root, mut h)) = interactive_host("int-fp", "no-full-page", base_timeouts()) else {
        return;
    };
    let full = || Request::Screenshot(ScreenshotParams::new(true));
    h.load(&page(), 1).expect("load");
    let pid = h.pid();
    for got in [
        h.call_on_page(&page(), 1, full()),
        h.call_interactive(full()),
    ] {
        assert!(
            matches!(got, Err(HostProcessError::MethodUnsupported)),
            "{got:?}"
        );
    }
    assert_eq!(h.pid(), pid, "host must be kept");
    assert_eq!(shot_size(h.call_interactive(shot())), (1280, 800));
    // Linux の bwrap 下では偽ホストは WorkDir に書く（親の Root は隠れる。#1492）。macOS は Root に書く。
    let workdir = h.workdir_path().expect("workdir");
    let log = std::fs::read_to_string(workdir.join("requests"))
        .or_else(|_| std::fs::read_to_string(root.0.join("requests")))
        .expect("requests");
    assert!(log.contains("screenshot full_page=false"), "{log}");
    assert!(!log.contains("full_page=true"), "{log}");
    h.shutdown();
}

/// RENDER-8・TASK-133: 起動直後の `set_viewport` をホストが断ったら、ホストを捨ててエラーを返す（`load` を送らず、
/// 違う大きさで描かない）。次の描画は起動し直して送り直す。
#[cfg(unix)]
fn t_viewport_rejected_discards_host() {
    let root = Root::new("vp-reject", "reject-viewport");
    let mut h = root.host(base_timeouts());
    h.set_viewport(vp(800, 600));
    for _ in 0..2 {
        assert!(matches!(h.load(&page(), 1), Err(HostProcessError::Host(_))));
        assert_eq!(h.pid(), None, "host is discarded");
    }
    assert_eq!(count(&root.0, "spawns"), 2);
    let log = std::fs::read_to_string(root.0.join("requests")).expect("requests");
    assert!(!log.contains("load"), "{log}");
}

/// RENDER-8・TASK-133: 操作モードでも起動時に送る。ページがある間に大きさが変わったら、送らず・止めず
/// `ViewportMismatch`。次の `load` で新しい大きさのホストに起動し直す。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn t_interactive_viewport() {
    let Some((_root, mut h)) = interactive_host("int-vp", "ok", base_timeouts()) else {
        return;
    };
    h.set_viewport(vp(800, 600));
    h.load(&page(), 1).expect("load");
    assert_eq!(shot_size(h.call_interactive(shot())), (800, 600));
    h.set_viewport(vp(1280, 720));
    let pid = h.pid();
    assert!(matches!(
        h.call_interactive(shot()),
        Err(HostProcessError::ViewportMismatch)
    ));
    assert!(matches!(
        h.call_on_page(&page(), 1, shot()),
        Err(HostProcessError::ViewportMismatch)
    ));
    assert_eq!(h.pid(), pid, "host is kept");
    h.load(&page(), 2).expect("load again");
    assert_eq!(shot_size(h.call_interactive(shot())), (1280, 720));
    h.shutdown();
}

/// `PROF-7`・TASK-116・MS-3・#1811: コンテキストが変わったら、前のホストの終了を待ってから起動し直す（`load`・`call_on_page`・写しの
/// 撮影と測定）。同じなら同じホストを使い、渡さなければ既定のコンテキストとして扱う。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn t_context_change_restarts_host() {
    let root = Root::new("ctx", "frozen");
    let mut h = root.host(base_timeouts());
    let frozen = || LoadFrozenParams::new("https://example.com/", "<p>a</p>").expect("params");
    let capture = |h: &mut HostProcess| {
        let shot = h.capture_frozen(frozen(), FrozenArea::Viewport, None, |_| Ok::<_, ()>(()));
        shot.expect("capture_frozen").expect("check");
    };
    let measure = |h: &mut HostProcess| {
        let m = h.measure_frozen(frozen(), None, |_| Ok::<_, ()>(()));
        m.expect("measure_frozen").expect("check");
    };
    let load = |h: &mut HostProcess| {
        h.load(&page(), 1).expect("load");
    };
    let call = |h: &mut HostProcess| {
        h.call_on_page(&page(), 1, shot()).expect("call_on_page");
    };
    type Step<'a> = (&'a str, Option<&'a str>, &'a dyn Fn(&mut HostProcess));
    // 前の段と同じ値なら同じホスト、違えば新しいホスト。前に使った値へ戻したときも起動し直す。
    let steps: [Step; 9] = [
        ("capture default", None, &capture),
        ("load default", None, &load),
        ("capture a", Some("a"), &capture),
        ("measure a", Some("a"), &measure),
        ("measure b", Some("b"), &measure),
        ("call a", Some("a"), &call),
        ("load b", Some("b"), &load),
        ("call b", Some("b"), &call),
        ("load default again", None, &load),
    ];
    let mut before: Option<(Option<&str>, u32)> = None;
    for (name, context, step) in steps {
        // 最初の 2 段は値を渡さない（既定のコンテキスト）。後の段は同じ値でも毎回渡す。
        if !name.ends_with(" default") {
            h.set_context(context.map(str::to_owned));
        }
        step(&mut h);
        let pid = h.pid().expect("pid");
        if let Some((c, old)) = before {
            assert_eq!(old == pid, c == context, "{name}");
            assert_eq!(reaped(old), c != context, "{name}: previous host");
        }
        before = Some((context, pid));
    }
    assert_eq!(count(&root.0, "spawns"), 6);
    h.shutdown();
}

/// `PROF-7`・TASK-116・MS-3・#1811: 操作モードのホストは、コンテキストの値が変わっても止めない（ページの状態を保つ）。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn t_interactive_context_change_keeps_host() {
    let Some((_root, mut h)) = interactive_host("int-ctx", "ok", base_timeouts()) else {
        return;
    };
    h.load(&page(), 1).expect("load");
    let pid = h.pid();
    h.set_context(Some("a".to_owned()));
    assert_eq!(shot_size(h.call_interactive(shot())), (1280, 800));
    assert_eq!(shot_size(h.call_on_page(&page(), 1, shot())), (1280, 800));
    h.load(&page(), 2).expect("load again");
    assert_eq!(h.pid(), pid, "host must be kept");
    h.shutdown();
}

/// 実際の隔離（Linux は bwrap、macOS は sandbox-exec）の下で偽ホストを操作モードで動かす。
/// 使えない環境（ローカルの Linux で bwrap が無い等）では `None`（CI の Linux では使えることを必須にする）。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn interactive_host(
    tag: &str,
    scenario: &str,
    timeouts: HostTimeouts,
) -> Option<(Root, HostProcess)> {
    #[cfg(target_os = "linux")]
    let root = match system_probe_for(tag) {
        Ok(()) => Root::new_visible(tag, scenario),
        Err(_) => return None,
    };
    #[cfg(target_os = "macos")]
    let root = {
        if fandhe_browser_render::host_process::probe_system().is_err() {
            eprintln!("{tag}: egress isolation probe: unavailable");
            return None;
        }
        Root::new(tag, scenario)
    };
    let h = HostProcess::new(
        root.config_system(timeouts)
            .with_egress_isolation(EgressIsolationMode::Required)
            .with_interactive(true),
    );
    Some((root, h))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn int_page(h: &HostProcess) -> fandhe_browser_render::protocol::PageInfo {
    let _ = h;
    fandhe_browser_render::protocol::PageInfo::new("0123456789abcdef0123456789abcdef", 1).unwrap()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn click(h: &HostProcess) -> Request {
    use fandhe_browser_render::protocol::{ActExpect, ActParams, Action};
    Request::Act(
        ActParams::new(
            int_page(h),
            "s1",
            0,
            ActExpect::new("html").unwrap(),
            Action::Click,
        )
        .unwrap(),
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn wait_load(h: &HostProcess) -> Request {
    use fandhe_browser_render::protocol::{WaitCondition, WaitParams};
    Request::Wait(WaitParams::new(int_page(h), WaitCondition::LoadComplete, 1000).unwrap())
}

/// TASK-123・MS-10: 操作モードのページへ dom_snapshot・act を送る。ホストが dom_snapshot に timeout を
/// 返したらホストを破棄して `SessionLost`。以後は読み直さず（ホストも起動しない）`SessionLost` を返し、
/// 新しい `load` で戻る（`AISNAP-17`・`AISNAP-21`・確定条件 3）。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn t_interactive_session_lost_is_not_reloaded() {
    let Some((_root, mut h)) = interactive_host("int-lost", "int-dom-timeout", base_timeouts())
    else {
        return;
    };
    let loaded = h.load(&page(), 1).expect("load");
    assert_eq!(loaded.page().map(|p| p.doc_seq()), Some(1));
    assert!(matches!(
        h.egress_isolation(),
        Some(EgressIsolationStatus::Isolated(_))
    ));
    match h.call_interactive(click(&h)) {
        Ok(MethodResult::Act(a)) => assert!(!a.navigated()),
        other => panic!("act: {other:?}"),
    }
    assert!(matches!(
        h.call_interactive(Request::DomSnapshot),
        Err(HostProcessError::SessionLost)
    ));
    assert_eq!(h.pid(), None, "host must be destroyed");
    // 以後は起動も読み直しもしない。
    let generation = h.host_generation();
    assert!(matches!(
        h.call_interactive(Request::DomSnapshot),
        Err(HostProcessError::SessionLost)
    ));
    assert!(matches!(
        h.call_on_page(&page(), 1, shot()),
        Err(HostProcessError::SessionLost)
    ));
    assert_eq!(h.pid(), None);
    assert_eq!(h.host_generation(), generation);
    // 新しい load で戻る。
    h.load(&page(), 2).expect("load again");
    assert_eq!(h.host_generation(), generation + 1);
    assert!(matches!(
        h.call_interactive(click(&h)),
        Ok(MethodResult::Act(_))
    ));
    h.shutdown();
}

/// TASK-123: 操作モードで合間にホストが死んだら、起動も読み直しもせず `SessionLost`（確定条件 3）。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn t_interactive_host_died_between_calls() {
    let Some((_root, mut h)) = interactive_host("int-dead", "ok", base_timeouts()) else {
        return;
    };
    h.load(&page(), 1).expect("load");
    let generation = h.host_generation();
    kill_between_calls(h.pid().expect("pid"));
    assert!(matches!(
        h.call_on_page(&page(), 1, shot()),
        Err(HostProcessError::SessionLost)
    ));
    assert_eq!(h.pid(), None, "must not respawn");
    assert!(matches!(
        h.call_interactive(Request::DomSnapshot),
        Err(HostProcessError::SessionLost)
    ));
    assert_eq!(h.host_generation(), generation);
}

/// TASK-123: 操作モードの撮影の応答待ちでホストが落ちても、`Crashed` ではなく `SessionLost`（`call_interactive` と同じ）。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn t_interactive_crash_during_screenshot_is_session_lost() {
    let Some((_root, mut h)) =
        interactive_host("int-crshot", "crash-on-screenshot", base_timeouts())
    else {
        return;
    };
    h.load(&page(), 1).expect("load");
    assert!(matches!(
        h.call_on_page(&page(), 1, shot()),
        Err(HostProcessError::SessionLost)
    ));
    assert_eq!(h.pid(), None);
}

/// `AISNAP-18`・`RENDER-10`・TASK-129・MS-11・#1653: `wait` は、ホストが `hello` に載せていても送らずに `MethodUnsupported`（main の旧ホストも同じ
/// プロトコル v1 で `wait` を申告し、直した版と区別できない）。偽ホストは送られれば `timeout` を返す。ホストとページは保つ。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn t_interactive_wait_is_not_sent() {
    let Some((_root, mut h)) = interactive_host("int-wait", "int-wait-timeout", base_timeouts())
    else {
        return;
    };
    h.load(&page(), 1).expect("load");
    assert!(
        h.hello()
            .is_some_and(|x| x.capabilities.iter().any(|c| c == "wait")),
        "fake host advertises wait"
    );
    let pid = h.pid();
    let got = h.call_interactive(wait_load(&h));
    assert!(
        matches!(got, Err(HostProcessError::MethodUnsupported)),
        "{got:?}"
    );
    assert_eq!(h.pid(), pid, "host must be kept");
    match h.call_interactive(Request::DomSnapshot) {
        Ok(MethodResult::DomSnapshot(d)) => {
            assert_eq!(
                (d.element_count(), d.snapshot(), d.url()),
                (1, "s1", "https://example.com/")
            );
            assert_eq!(d.page().doc_seq(), 1);
        }
        other => panic!("dom_snapshot: {other:?}"),
    }
    h.shutdown();
}

/// `RENDER-10`・TASK-129・MS-11: `hello` に申告のないメソッド（ここでは `act`）は送らずに `MethodUnsupported`。偽ホストは届けば終わる。
/// ホストとページは保ち、続けて使える。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn t_interactive_unadvertised_method_is_unsupported() {
    let Some((_root, mut h)) = interactive_host("int-na", "int-no-act", base_timeouts()) else {
        return;
    };
    h.load(&page(), 1).expect("load");
    assert!(
        h.hello()
            .is_some_and(|x| !x.capabilities.iter().any(|c| c == "act")),
        "fake host does not advertise act"
    );
    let pid = h.pid();
    let got = h.call_interactive(click(&h));
    assert!(
        matches!(got, Err(HostProcessError::MethodUnsupported)),
        "{got:?}"
    );
    assert_eq!(h.pid(), pid, "host must be kept");
    match h.call_interactive(Request::DomSnapshot) {
        Ok(MethodResult::DomSnapshot(d)) => {
            assert_eq!(
                (d.element_count(), d.snapshot(), d.url()),
                (1, "s1", "https://example.com/")
            );
            assert_eq!(d.page().doc_seq(), 1);
        }
        other => panic!("dom_snapshot: {other:?}"),
    }
    h.shutdown();
}

/// `RENDER-10`・TASK-129・MS-11: 操作モードの `call_on_page` も、`hello` に申告のない描画要求（ここでは `screenshot`）は送らずに
/// `MethodUnsupported`。偽ホストは届けば終わる。ホストとページは保ち、続けて使える。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn t_interactive_unadvertised_render_request_is_unsupported() {
    let Some((_root, mut h)) = interactive_host("int-ns", "int-no-shot", base_timeouts()) else {
        return;
    };
    h.load(&page(), 1).expect("load");
    assert!(
        h.hello()
            .is_some_and(|x| !x.capabilities.iter().any(|c| c == "screenshot")),
        "fake host does not advertise screenshot"
    );
    let pid = h.pid();
    let got = h.call_on_page(&page(), 1, shot());
    assert!(
        matches!(got, Err(HostProcessError::MethodUnsupported)),
        "{got:?}"
    );
    assert_eq!(h.pid(), pid, "host must be kept");
    match h.call_interactive(Request::DomSnapshot) {
        Ok(MethodResult::DomSnapshot(d)) => {
            assert_eq!(
                (d.element_count(), d.snapshot(), d.url()),
                (1, "s1", "https://example.com/")
            );
            assert_eq!(d.page().doc_seq(), 1);
        }
        other => panic!("dom_snapshot: {other:?}"),
    }
    h.shutdown();
}

/// TASK-123: 応答しない dom_snapshot は本体の期限（30 秒 + 5 秒。ここでは短縮値）でホストを破棄し、
/// `SessionLost` を返す（`timeout` は返さない。確定条件 6）。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn t_interactive_hang_destroys_host() {
    let timeouts = base_timeouts()
        .with_dom_snapshot(Duration::from_millis(300))
        .with_interactive_grace(Duration::from_millis(100));
    let Some((_root, mut h)) = interactive_host("int-hang", "int-hang-dom", timeouts) else {
        return;
    };
    h.load(&page(), 1).expect("load");
    let started = Instant::now();
    assert!(matches!(
        h.call_interactive(Request::DomSnapshot),
        Err(HostProcessError::SessionLost)
    ));
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(h.pid(), None);
}

/// RENDER-4: 操作モードでも `load` にホストが `timeout` を返したらホストを止め、次の `load` で立て直す。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn t_interactive_host_reported_load_timeout_restarts() {
    let Some((_root, mut h)) = interactive_host("int-host-to", "timeout-on-stuck", base_timeouts())
    else {
        return;
    };
    let stuck = LoadParams::new("https://example.com/stuck", None).expect("page");
    assert!(matches!(
        h.load(&stuck, 1),
        Err(HostProcessError::Host(e)) if e.kind() == HostErrorKind::Timeout
    ));
    assert_eq!(h.pid(), None);
    h.load(&page(), 1).expect("restarted");
    assert_eq!(h.host_generation(), 2);
}

/// TASK-123: hello が操作モードのメソッドを載せないホスト（版の不一致など）は使わない。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn t_interactive_requires_host_support() {
    use fandhe_browser_render::host_process::InteractiveUnavailable;
    let Some((_root, mut h)) = interactive_host("int-nocap", "int-no-caps", base_timeouts()) else {
        return;
    };
    assert!(matches!(
        h.load(&page(), 1),
        Err(HostProcessError::InteractiveUnavailable(
            InteractiveUnavailable::HostLacksSupport
        ))
    ));
    assert_eq!(h.pid(), None);
}

/// `HostRenderer` を操作モードを使える設定（実際の隔離つき）で作る（TASK-127）。使えない環境では `None`。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn interactive_renderer(
    tag: &str,
    scenario: &str,
) -> Option<(Root, fandhe_browser_render::host_renderer::HostRenderer)> {
    use fandhe_browser_render::host_renderer::{HostRenderer, HostRendererConfig};
    let (root, _) = interactive_host(tag, scenario, base_timeouts())?;
    let config = root
        .config_system(base_timeouts())
        .with_egress_isolation(EgressIsolationMode::Required);
    Some((root, HostRenderer::new(HostRendererConfig::new(config))))
}

/// TASK-127・`AISNAP-16`: `HostRenderer` は操作モードのホスト（`--interactive`）で読み込み、ページ識別子と
/// DOM を返す。静的モードの読み込み・`release_interactive` で操作モードのホストを止め、以後の `dom_snapshot` は
/// `NotInteractive`。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn t_renderer_interactive_roundtrip() {
    use fandhe_browser_core::render::{PageRef, RenderError, Renderer, ScreenshotOptions};
    // `int-linger`: 標準入力が閉じても自発的に終わらないホスト（停止の伝播を EOF での終了と区別する。#1648）。
    let Some((root, r)) = interactive_renderer("rint-ok", "int-linger") else {
        return;
    };
    assert!(matches!(r.dom_snapshot(), Err(RenderError::NotInteractive)));
    let loaded = r
        .load_interactive(&PageRef::new("https://example.com/a"))
        .expect("load_interactive");
    assert_eq!(loaded.load().final_url(), "https://example.com/a");
    assert_eq!(loaded.page().doc_seq(), 1);
    let snap = r.dom_snapshot().expect("dom_snapshot");
    let doc = fandhe_browser_core::interactive::build_interactive_document(snap).expect("doc");
    assert_eq!(doc.page().doc_seq(), 1);
    // 読み取りだけの描画要求は、読み直さず操作モードのホストへ送る（静的モードの経路なら現在のページが
    // 無く `PageNotLoaded`）。隔離下（Linux の bwrap）の偽ホストは記録を WorkDir に書き、`HostRenderer`
    // の外から数えられないため、起動・読み込みの回数ではなく振る舞いで確かめる。
    let shot = r
        .capture_screenshot(&ScreenshotOptions::new())
        .expect("screenshot on interactive page");
    assert_eq!((shot.width, shot.height), (1280, 800));
    let snap = r.dom_snapshot().expect("dom_snapshot after screenshot");
    let doc = fandhe_browser_core::interactive::build_interactive_document(snap).expect("doc");
    assert_eq!(doc.page().doc_seq(), 1, "interactive page is not reloaded");
    r.load(&PageRef::new("https://example.com/b"))
        .expect("static load");
    assert!(matches!(r.dom_snapshot(), Err(RenderError::NotInteractive)));
    // TASK-130 の指摘 S-1・`AISNAP-16`・`AISNAP-20`・MS-11・#1638: 描画の要求を待たずに止める入口でも、以後は `NotInteractive`。
    r.load_interactive(&PageRef::new("https://example.com/c"))
        .expect("load_interactive again");
    r.dom_snapshot().expect("dom_snapshot before release");
    // ホスト本体の PID は RSS 監視が解決してから得られる（上限つきで待つ）。Linux の隔離下では子は `bwrap` で、
    // ラッパーの回収だけでは名前空間の中のホスト本体に停止が伝わらない回帰を見逃すため、本体も確かめる（#1648）。
    let deadline = Instant::now() + Duration::from_secs(10);
    let (pid, host_pid, workdir) = loop {
        let (pid, host_pid, workdir) = r
            .interactive_host_for_tests()
            .expect("interactive host is running");
        if let Some(host_pid) = host_pid {
            break (pid, host_pid, workdir);
        }
        assert!(Instant::now() < deadline, "monitored host pid unresolved");
        std::thread::sleep(Duration::from_millis(20));
    };
    #[cfg(target_os = "linux")]
    assert_ne!(
        host_pid, pid,
        "isolated host differs from the bwrap wrapper"
    );
    #[cfg(target_os = "macos")]
    assert_eq!(host_pid, pid, "monitored pid is the direct child");
    assert!(workdir.exists());
    // 止める要求（`shutdown`）を送らないことも確かめる。送ると偽ホストは応じて自発的に終わり、停止の伝播と
    // 区別できない（#1682）。偽ホストは受けた要求を `requests` に追記する。隔離下（Linux）の記録は WorkDir の中で
    // 止めると消えるため、止める前に開いておき、ここまでの記録を読み進めておく（macOS は Root 直下）。
    let log_path = [workdir.join("requests"), root.0.join("requests")]
        .into_iter()
        .find(|p| p.exists())
        .expect("request log");
    let mut log = std::fs::File::open(&log_path).expect("open request log");
    let mut before = String::new();
    log.read_to_string(&mut before).expect("read request log");
    assert!(
        before.contains("dom_snapshot"),
        "log of this host: {before:?}"
    );
    r.release_interactive();
    // 次の要求を送らなくても、止めた子とホスト本体は回収され（ゾンビも残らない）、作業ディレクトリは消える
    // （上限つきで待つ）。
    let deadline = Instant::now() + Duration::from_secs(10);
    while !(reaped(pid) && reaped(host_pid) && !workdir.exists()) {
        assert!(
            Instant::now() < deadline,
            "released host is still alive: wrapper {pid} reaped={}, host {host_pid} reaped={}",
            reaped(pid),
            reaped(host_pid)
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    // ホスト本体は回収済みで、以後の追記は無い。
    let mut after = String::new();
    log.read_to_string(&mut after).expect("read request log");
    assert!(
        !after.lines().any(|l| l == "shutdown"),
        "release_interactive must not send shutdown: {after:?}"
    );
    assert!(r.interactive_host_for_tests().is_none());
    assert!(matches!(r.dom_snapshot(), Err(RenderError::NotInteractive)));
    // 止めた後も、次の操作モードの読み込みはできる（新しいホストを起動する）。
    r.load_interactive(&PageRef::new("https://example.com/d"))
        .expect("load_interactive after release");
    r.dom_snapshot().expect("dom_snapshot after reload");
}

/// RENDER-8・TASK-133・MS-12: `HostRenderer::set_viewport` は静的・操作モードの両方に効き、モードを切り替えて
/// 起動し直したホストにも送り直す。操作モードのページがある間に変えると `ViewportMismatch`。範囲外は `InvalidParams`。
/// `viewport()` は今の値を返す（TASK-135）。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn t_renderer_viewport_across_modes() {
    use fandhe_browser_core::render::{PageRef, RenderError, Renderer, ScreenshotOptions};
    let Some((_root, r)) = interactive_renderer("rint-vp", "ok") else {
        return;
    };
    let size = |r: &dyn Renderer| {
        let s = r
            .capture_screenshot(&ScreenshotOptions::new())
            .expect("shot");
        (s.width, s.height)
    };
    // 既定は 1280x800。範囲外の指定は値を変えない（cdp の `Page.captureScreenshot` が `clip` の照合に読む。TASK-135）。
    assert_eq!(r.viewport(), Some((1280, 800)));
    assert!(matches!(
        r.set_viewport(0, 600),
        Err(RenderError::InvalidParams)
    ));
    assert_eq!(r.viewport(), Some((1280, 800)));
    r.set_viewport(800, 600).expect("set_viewport");
    assert_eq!(r.viewport(), Some((800, 600)));
    r.load(&PageRef::new("https://example.com/a"))
        .expect("load");
    assert_eq!(size(&r), (800, 600));
    r.load_interactive(&PageRef::new("https://example.com/b"))
        .expect("load_interactive");
    assert_eq!(size(&r), (800, 600));
    r.set_viewport(1280, 720).expect("set_viewport");
    assert!(matches!(
        r.capture_screenshot(&ScreenshotOptions::new()),
        Err(RenderError::ViewportMismatch)
    ));
    r.load_interactive(&PageRef::new("https://example.com/c"))
        .expect("load_interactive again");
    assert_eq!(size(&r), (1280, 720));
    r.load(&PageRef::new("https://example.com/d"))
        .expect("load");
    assert_eq!(size(&r), (1280, 720));
}

/// TASK-130 の指摘 S-1・`AISNAP-16`・MS-11・#1638: 止める（`stop`）前に落ちていたホストは失敗に数える。応答の直後に
/// 落ちるホストを止めることを繰り返すと、サーキットブレーカーが開いて次の起動を断る。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn t_stop_counts_crashed_host() {
    use fandhe_browser_render::host_process::BREAKER_THRESHOLD;
    let Some((_root, mut h)) = interactive_host("int-exit", "int-exit-after-dom", base_timeouts())
    else {
        return;
    };
    for i in 0..BREAKER_THRESHOLD {
        h.load(&page(), 1)
            .unwrap_or_else(|e| panic!("load {i}: {e:?}"));
        assert!(matches!(
            h.call_interactive(Request::DomSnapshot),
            Ok(MethodResult::DomSnapshot(_))
        ));
        let pid = h.pid().expect("running");
        // 子の終了を上限つきで待つ（終わった子は wait されるまでゾンビとして残る）。
        let deadline = Instant::now() + Duration::from_secs(10);
        while !exited(pid) {
            assert!(Instant::now() < deadline, "host {pid} did not exit");
            std::thread::sleep(Duration::from_millis(20));
        }
        h.stop();
    }
    assert!(matches!(
        h.load(&page(), 1),
        Err(HostProcessError::CircuitOpen)
    ));
}

/// `pid` のプロセスの状態（`ps` の stat。無ければ空）。`ps` 自体の失敗（診断を stderr に出した）はテストの失敗にする
/// （無いことと区別する。PID が無いときの `ps -p` は何も出さずに非 0 で終わる）。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn proc_stat(pid: u32) -> String {
    let out = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .expect("ps");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() || stderr.trim().is_empty(),
        "ps failed: {stderr}"
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// `pid` のプロセスが終わったか（無い・ゾンビ。親が wait する前の状態も含む）。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn exited(pid: u32) -> bool {
    let stat = proc_stat(pid);
    stat.is_empty() || stat.starts_with('Z')
}

/// `pid` のプロセスが回収されたか（ゾンビも残っていない）。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn reaped(pid: u32) -> bool {
    proc_stat(pid).is_empty()
}

/// `PROF-7`・TASK-139: `page_cookies` は載せるホストにだけ送り、結果をそのまま渡す。上限を超えた応答・userinfo つき・正規化前の URL は断り、
/// 値をエラーに出さない。載せない古いホストには送らず（偽ホストは届けば終わる）、ページを保つ。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn t_renderer_page_cookies() {
    use fandhe_browser_core::render::{PageRef, RenderError, Renderer};
    let Some((_root, r)) = interactive_renderer("rck-ok", "ick-ok") else {
        return;
    };
    let page = PageRef::new("https://example.com/a");
    assert!(matches!(r.page_cookies(), Err(RenderError::NotInteractive)));
    let loaded = r.load_interactive(&page).expect("load_interactive");
    let c = r.page_cookies().expect("page_cookies");
    assert_eq!(c.page.session(), loaded.page().session());
    assert_eq!((c.page.doc_seq(), &*c.url), (1, "https://example.com/"));
    assert_eq!(c.cookies, ["k0=mark-v; Path=/", "k1=mark-v; Path=/"]);

    let rejected = || RenderError::Internal("cookies url rejected".into());
    for (scenario, want, host_kept) in [
        ("int-ok", RenderError::Unsupported, true),
        ("ick-timeout", RenderError::Timeout, true),
        ("ick-many", RenderError::SessionLost, false),
        ("ick-ui", rejected(), true),
        ("ick-raw", rejected(), true),
    ] {
        let Some((_root, r)) = interactive_renderer(&format!("r{scenario}"), scenario) else {
            return;
        };
        r.load_interactive(&page).expect("load_interactive");
        let got = format!("{:?}", r.page_cookies().expect_err(scenario));
        assert_eq!(got, format!("{want:?}"), "{scenario}");
        assert!(!got.contains("mark-"), "{scenario}: {got}");
        assert_eq!(r.dom_snapshot().is_ok(), host_kept, "{scenario}");
    }
}

/// TASK-127: ホストの `unsupported`（`navigator.webdriver` の確認の失敗。SEC-5）は `RenderError::Unsupported`。
/// `dom_snapshot` の URL も最終 URL と同じ検査にかけ、userinfo を含めば拒否する。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn t_renderer_interactive_errors() {
    use fandhe_browser_core::render::{PageRef, RenderError, Renderer, ScreenshotOptions};
    let Some((_root, r)) = interactive_renderer("rint-uns", "int-unsupported") else {
        return;
    };
    assert!(matches!(
        r.load_interactive(&PageRef::new("https://example.com/a")),
        Err(RenderError::Unsupported)
    ));
    assert!(matches!(r.dom_snapshot(), Err(RenderError::NotInteractive)));
    let Some((_root, r)) = interactive_renderer("rint-ui", "int-userinfo") else {
        return;
    };
    r.load_interactive(&PageRef::new("https://example.com/a"))
        .expect("load_interactive");
    assert!(matches!(r.dom_snapshot(), Err(RenderError::Internal(_))));
    let Some((_root, r)) = interactive_renderer("rint-to", "int-dom-timeout") else {
        return;
    };
    r.load_interactive(&PageRef::new("https://example.com/a"))
        .expect("load_interactive");
    assert!(matches!(r.dom_snapshot(), Err(RenderError::SessionLost)));
    // 読み取りだけの描画要求の `timeout` 応答では、操作モードのホストを破棄しない。
    let Some((_root, r)) = interactive_renderer("rint-sto", "int-shot-timeout") else {
        return;
    };
    r.load_interactive(&PageRef::new("https://example.com/a"))
        .expect("load_interactive");
    assert!(matches!(
        r.capture_screenshot(&ScreenshotOptions::new()),
        Err(RenderError::Timeout)
    ));
    // 破棄していれば `SessionLost`（読み直さない）。
    r.dom_snapshot()
        .expect("session kept after screenshot timeout");
    // 内部アドレスは送る前に拒否する（SSRF。静的の `load` と同じ検査）。
    assert!(matches!(
        r.load_interactive(&PageRef::new("http://127.0.0.1/")),
        Err(RenderError::Internal(_))
    ));
}

/// TASK-128・`AISNAP-17`: `act` は最新の取得の番号と照合値で操作モードのホストへ送り、結果のページ識別子と
/// `navigated` を返す。ホストの kind を写す（時間切れ・応答の `page` の不一致はホストを破棄して `SessionLost`）。
/// 読み込み前は `NotInteractive`。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn t_renderer_interactive_act() {
    use fandhe_browser_core::interactive::InteractivePageId;
    use fandhe_browser_core::render::{ActAction, ActRequest, PageRef, RenderError, Renderer};
    let request = || {
        ActRequest::new(
            InteractivePageId::new("0123456789abcdef0123456789abcdef", 1).unwrap(),
            "s1",
            0,
            "html",
            [Some("i"), None, None],
            ActAction::Fill {
                text: "hello".into(),
                sensitive: false,
            },
        )
        .unwrap()
    };
    let Some((root, r)) = interactive_renderer("ract-ok", "ok") else {
        return;
    };
    assert!(matches!(
        r.act(&request()),
        Err(RenderError::NotInteractive)
    ));
    r.load_interactive(&PageRef::new("https://example.com/a"))
        .expect("load_interactive");
    let out = r.act(&request()).expect("act");
    assert_eq!((out.page().doc_seq(), out.navigated()), (1, false));
    // `AISNAP-17`・TASK-128・MS-11・#1632: 件数・長さの上限の内でも、制御文字のエスケープで要求フレームの上限
    // （64 KiB）を超える `select` は送らずに `InvalidParams`（ホストは保つ）。
    let big = ActRequest::new(
        InteractivePageId::new("0123456789abcdef0123456789abcdef", 1).unwrap(),
        "s1",
        0,
        "select",
        [None; 3],
        ActAction::Select {
            values: vec!["\u{1}".repeat(512); 32],
        },
    )
    .unwrap();
    assert!(matches!(r.act(&big), Err(RenderError::InvalidParams)));
    r.act(&request())
        .expect("host kept after a rejected request");
    // #1674: 正常な `select`・`press` のフレームがホストへ届く（`kind` と `values`・`key`）。
    let with = |tag: &str, action| {
        let page = InteractivePageId::new("0123456789abcdef0123456789abcdef", 1).unwrap();
        ActRequest::new(page, "s1", 0, tag, [None; 3], action).unwrap()
    };
    let select = ActAction::Select {
        values: vec!["blue".into(), "red".into()],
    };
    r.act(&with("select", select)).expect("select");
    let press = ActAction::Press {
        key: "Enter".into(),
    };
    r.act(&with("input", press)).expect("press");
    // Linux の bwrap 下では偽ホストは WorkDir に書く（親の Root は隠れる。#1492）。macOS は Root に書く。
    let (_, _, workdir) = r.interactive_host_for_tests().expect("interactive host");
    let log = std::fs::read_to_string(workdir.join("requests"))
        .or_else(|_| std::fs::read_to_string(root.0.join("requests")))
        .expect("requests");
    let acts: Vec<&str> = log.lines().filter(|l| l.starts_with("act ")).collect();
    assert_eq!(
        acts,
        [
            "act \"fill\" values=null key=null",
            "act \"fill\" values=null key=null",
            "act \"select\" values=[\"blue\",\"red\"] key=null",
            "act \"press\" values=null key=\"Enter\"",
        ],
        "{log}"
    );
    for (kind, want) in [
        ("stale", "Stale"),
        ("not_actionable", "NotActionable"),
        ("unsupported", "Unsupported"),
        ("invalid_state", "InvalidState"),
        ("invalid_params", "InvalidParams"),
        ("timeout", "SessionLost"),
    ] {
        let Some((_root, r)) = interactive_renderer(&format!("ract-{kind}"), &format!("ia-{kind}"))
        else {
            return;
        };
        r.load_interactive(&PageRef::new("https://example.com/a"))
            .expect("load_interactive");
        let got = match r.act(&request()) {
            Err(RenderError::Stale) => "Stale",
            Err(RenderError::NotActionable) => "NotActionable",
            Err(RenderError::Unsupported) => "Unsupported",
            Err(RenderError::InvalidState) => "InvalidState",
            Err(RenderError::InvalidParams) => "InvalidParams",
            Err(RenderError::SessionLost) => "SessionLost",
            other => panic!("{kind}: unexpected {other:?}"),
        };
        assert_eq!(got, want, "{kind}");
    }
    // `AISNAP-17`（#1698）: 同じセッションで文書番号が進んだ成功の応答は受け入れ、新しい番号と `navigated` を返す。
    let Some((_root, r)) = interactive_renderer("ract-ip-new", "ip-new") else {
        return;
    };
    r.load_interactive(&PageRef::new("https://example.com/a"))
        .expect("load_interactive");
    let out = r.act(&request()).expect("act with a newer doc_seq");
    assert_eq!((out.page().doc_seq(), out.navigated()), (2, true));
    assert!(r.interactive_host_for_tests().is_some(), "host dropped");
    // `AISNAP-17`（#1663）: 成功の応答の `page` が要求と合わない（別のセッション・要求より古い文書番号）なら、ホストを破棄して
    // `SessionLost`。以後も読み直さず `SessionLost`。
    for scenario in ["ip-sess", "ip-old"] {
        let Some((_root, r)) = interactive_renderer(&format!("ract-{scenario}"), scenario) else {
            return;
        };
        r.load_interactive(&PageRef::new("https://example.com/a"))
            .expect("load_interactive");
        let got = r.act(&request());
        assert!(
            matches!(got, Err(RenderError::SessionLost)),
            "{scenario}: {got:?}"
        );
        assert!(
            r.interactive_host_for_tests().is_none(),
            "{scenario}: host kept"
        );
        let got = r.dom_snapshot();
        assert!(
            matches!(got, Err(RenderError::SessionLost)),
            "{scenario}: {got:?}"
        );
    }
}

/// `AISNAP-18`・TASK-129・MS-11: `HostRenderer::wait` はスタブ。`wait` を申告するホストでも送らずに `Unsupported`
/// （旧ホストも v1 で `wait` を申告し、直した版と区別できない。#1653）。ホストとページは保つ。
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn t_renderer_interactive_wait() {
    use fandhe_browser_core::interactive::InteractivePageId;
    use fandhe_browser_core::render::{PageRef, RenderError, Renderer, WaitCondition, WaitRequest};
    let Some((_root, r)) = interactive_renderer("rwait-stub", "ok") else {
        return;
    };
    r.load_interactive(&PageRef::new("https://example.com/a"))
        .expect("load_interactive");
    let request = WaitRequest::new(
        InteractivePageId::new("0123456789abcdef0123456789abcdef", 1).unwrap(),
        WaitCondition::LoadComplete,
        1000,
    )
    .unwrap();
    let got = r.wait(&request);
    assert!(matches!(got, Err(RenderError::Unsupported)), "{got:?}");
    r.dom_snapshot().expect("host kept");
}

/// TASK-127: 隔離が成立しない設定では、操作モードのホストを起動せず `InteractiveUnavailable`
/// （静的モードのホストへ落とさない。確定条件 7）。
#[cfg(unix)]
fn t_renderer_interactive_requires_isolation() {
    use fandhe_browser_core::render::{PageRef, RenderError, Renderer};
    use fandhe_browser_render::host_renderer::{HostRenderer, HostRendererConfig};
    let root = Root::new("rint-refuse", "ok");
    let r = HostRenderer::new(HostRendererConfig::new(root.config(base_timeouts())));
    assert!(matches!(
        r.load_interactive(&PageRef::new("https://example.com/a")),
        Err(RenderError::InteractiveUnavailable)
    ));
    // `required` で隔離が成立しない場合も `InteractiveUnavailable`（`HostUnavailable` にしない）。
    let r = HostRenderer::new(HostRendererConfig::new(
        root.config(base_timeouts())
            .with_egress_isolation(EgressIsolationMode::Required)
            .with_isolation_probe(IsolationProbe::Unavailable(
                EgressIsolationUnavailable::SandboxToolNotFound,
            )),
    ));
    assert!(matches!(
        r.load_interactive(&PageRef::new("https://example.com/a")),
        Err(RenderError::InteractiveUnavailable)
    ));
    assert_eq!(count(&root.0, "spawns"), 0, "must not spawn");
}

// Windows は隔離なしの起動を拒否するため、偽ホストを起動する試験は unix だけで動かす。
// Windows で動くのは起動拒否の試験と、起動しない試験（`required`）のみ。
#[cfg(windows)]
fn main() {
    maybe_run_fake_host();
    let tests: Vec<(&str, fn())> = vec![
        (
            "windows_unisolated_refused",
            t_windows_unisolated_launch_refused,
        ),
        (
            "egress_ci_guard_logic",
            t_ci_guard_requires_sandbox_only_on_github_actions,
        ),
        (
            "egress_required_unavailable",
            t_required_unavailable_does_not_spawn,
        ),
        (
            "egress_required_hide_failures",
            t_required_hide_failures_do_not_spawn,
        ),
    ];
    run("host_process", tests);
}

#[cfg(unix)]
fn main() {
    maybe_run_fake_host();
    #[allow(unused_mut)]
    let mut tests: Vec<(&str, fn())> = vec![
        ("ok_roundtrip", t_ok_roundtrip),
        ("invalid_request", t_invalid_request),
        ("hello_timeout", t_hello_timeout),
        ("bad_protocol_range", t_bad_protocol_range),
        ("crash_then_restart", t_crash_then_restart),
        ("load_timeout", t_load_timeout),
        ("query_timeouts", t_query_timeouts),
        (
            "host_reported_timeout_restarts",
            t_host_reported_timeout_restarts,
        ),
        ("exit_after_host_timeout", t_exit_after_host_timeout),
        ("protocol_violations", t_protocol_violations),
        ("slow_shutdown", t_slow_shutdown_is_killed_after_grace),
        ("reload_on_generation_change", t_reload_on_generation_change),
        ("reload_after_crash", t_reload_after_crash),
        ("circuit_breaker", t_circuit_breaker),
        ("profile_isolation", t_profile_isolation),
        ("stderr_tail", t_stderr_tail),
    ];
    tests.push((
        "egress_ci_guard_logic",
        t_ci_guard_requires_sandbox_only_on_github_actions,
    ));
    tests.push((
        "egress_required_unavailable",
        t_required_unavailable_does_not_spawn,
    ));
    tests.push((
        "egress_required_hide_failures",
        t_required_hide_failures_do_not_spawn,
    ));
    #[cfg(unix)]
    tests.push((
        "egress_best_effort_warns_once",
        t_best_effort_warns_once_and_starts_unwrapped,
    ));
    #[cfg(target_os = "linux")]
    {
        tests.push(("egress_system_probe_branch", t_system_probe_branch));
        tests.push((
            "egress_system_rss_limit_kills_wrapped_host",
            t_system_probe_rss_limit_kills_wrapped_host,
        ));
        tests.push((
            "egress_system_timeout_kills_wrapped_host",
            t_system_probe_timeout_kills_wrapped_host,
        ));
    }
    #[cfg(unix)]
    tests.push(("dump_env_args_cwd", t_dump_env_args_cwd));
    #[cfg(unix)]
    tests.push(("dump_args_allowed_targets", t_dump_args_allowed_targets));
    tests.push((
        "interactive_requires_isolation",
        t_interactive_requires_isolation,
    ));
    tests.push((
        "renderer_interactive_requires_isolation",
        t_renderer_interactive_requires_isolation,
    ));
    tests.push((
        "static_reloads_after_host_died_between_calls",
        t_static_reloads_after_host_died_between_calls,
    ));
    #[cfg(unix)]
    {
        tests.push((
            "viewport_resent_on_every_spawn",
            t_viewport_resent_on_every_spawn,
        ));
        tests.push((
            "viewport_not_sent_to_old_host",
            t_viewport_not_sent_to_old_host,
        ));
        tests.push((
            "viewport_required_refuses_old_host_before_load",
            t_viewport_required_refuses_old_host_before_load,
        ));
        tests.push((
            "viewport_required_checks_old_host_shot_size",
            t_viewport_required_checks_old_host_shot_size,
        ));
        tests.push((
            "viewport_rejected_discards_host",
            t_viewport_rejected_discards_host,
        ));
        tests.push((
            "full_page_not_sent_to_old_host",
            t_full_page_not_sent_to_old_host,
        ));
        tests.push((
            "element_not_sent_to_old_host",
            t_element_not_sent_to_old_host,
        ));
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        tests.push((
            "interactive_session_lost_is_not_reloaded",
            t_interactive_session_lost_is_not_reloaded,
        ));
        tests.push((
            "interactive_wait_is_not_sent",
            t_interactive_wait_is_not_sent,
        ));
        tests.push((
            "interactive_unadvertised_method_is_unsupported",
            t_interactive_unadvertised_method_is_unsupported,
        ));
        tests.push((
            "interactive_unadvertised_render_request_is_unsupported",
            t_interactive_unadvertised_render_request_is_unsupported,
        ));
        tests.push(("renderer_page_cookies", t_renderer_page_cookies));
        tests.push((
            "interactive_full_page_not_sent_to_old_host",
            t_interactive_full_page_not_sent_to_old_host,
        ));
        tests.push((
            "interactive_hang_destroys_host",
            t_interactive_hang_destroys_host,
        ));
        tests.push((
            "interactive_host_reported_load_timeout_restarts",
            t_interactive_host_reported_load_timeout_restarts,
        ));
        tests.push((
            "interactive_host_died_between_calls",
            t_interactive_host_died_between_calls,
        ));
        tests.push((
            "interactive_crash_during_screenshot_is_session_lost",
            t_interactive_crash_during_screenshot_is_session_lost,
        ));
        tests.push((
            "interactive_requires_host_support",
            t_interactive_requires_host_support,
        ));
        tests.push((
            "renderer_interactive_roundtrip",
            t_renderer_interactive_roundtrip,
        ));
        tests.push(("renderer_interactive_errors", t_renderer_interactive_errors));
        tests.push(("interactive_viewport", t_interactive_viewport));
        tests.push((
            "context_change_restarts_host",
            t_context_change_restarts_host,
        ));
        tests.push((
            "interactive_context_change_keeps_host",
            t_interactive_context_change_keeps_host,
        ));
        tests.push((
            "renderer_viewport_across_modes",
            t_renderer_viewport_across_modes,
        ));
        tests.push(("stop_counts_crashed_host", t_stop_counts_crashed_host));
        tests.push(("renderer_interactive_act", t_renderer_interactive_act));
        tests.push(("renderer_interactive_wait", t_renderer_interactive_wait));
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    tests.push(("rss_limit", t_rss_limit));
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    tests.push(("rss_limit_before_hello", t_rss_limit_before_hello));
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    tests.push((
        "rss_limit_after_host_timeout",
        t_rss_limit_after_host_timeout,
    ));
    run("host_process", tests);
}
