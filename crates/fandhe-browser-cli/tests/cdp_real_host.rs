//! CDP の `Page.captureScreenshot` から実 Servo ホストまでを通し、撮影がブラウザコンテキストごとに分かれることを確かめる
//! （`PROF-7`・TASK-116・MS-3・#1811）。
//!
//! cdp は render に依存できないため、両方に依存する cli に置く。ホストバイナリが要るため `test = false` で、`servo-host-ubuntu` が
//! 明示実行する。`FANDHE_BROWSER_RENDER_HOST` が無ければ失敗する（飛ばさない）。

#[path = "../../fandhe-browser-render/tests/support/context_server.rs"]
mod context_server;

use std::sync::Arc;
use std::time::Duration;

use fandhe_browser_cdp::test_support::RuntimeDispatcher;
use fandhe_browser_cdp::{BrowserContextId, CdpState, TargetKind};
use fandhe_browser_core::AppState;
use fandhe_browser_profile::Profile;
use fandhe_browser_render::host_process::{
    HOST_BINARY_ENV, HostProcessConfig, HostTimeouts, resolve_host_binary,
};
use fandhe_browser_render::host_renderer::{HostRenderer, HostRendererConfig};
use serde_json::{Value, json};

#[tokio::test]
async fn prof7_cdp_screenshots_are_separate_per_browser_context() {
    let host = std::env::var_os(HOST_BINARY_ENV);
    let host = resolve_host_binary(None, host.as_deref(), None).expect("host binary");
    // ビルド直後の最初の起動は遅いことがあるため、起動の期限を延ばす。
    let timeouts = HostTimeouts::default().with_handshake(Duration::from_secs(60));
    let renderer = HostRenderer::new(
        HostRendererConfig::new(HostProcessConfig::new(host).with_timeouts(timeouts))
            .with_allow_private_network_access(true),
    );
    let dir = fandhe_browser_profile::test_base_dir()
        .join(format!("fandhe-cdp-real-host-{}", std::process::id()));
    let profile = Arc::new(Profile::open(&dir).expect("profile"));
    let state = Arc::new(CdpState::new(Arc::new(AppState::new(
        profile,
        Arc::new(renderer),
    ))));
    let cdp = RuntimeDispatcher::new().expect("dispatcher");
    let srv = context_server::ContextServer::start();

    let registry = state.registry();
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
    for (i, (context, reused)) in steps.into_iter().enumerate() {
        let target = registry
            .create_target_in(context, TargetKind::Page, "about:blank")
            .expect("target");
        let session = registry.attach(&target).expect("attach");
        for (method, params) in [
            ("Page.navigate", json!({"url": srv.url()})),
            ("Page.captureScreenshot", json!({"format": "png"})),
        ] {
            let request =
                json!({"id": 1, "method": method, "sessionId": session.as_str(), "params": params});
            let frames = cdp.dispatch(&state, &request.to_string()).await;
            let response = frames
                .iter()
                .map(|f| serde_json::from_str::<Value>(f).expect("json"))
                .find(|f| f["id"] == 1)
                .expect("response");
            assert!(response["error"].is_null(), "{i} {method}: {response}");
        }
        srv.assert_requests(reused);
    }
    let _ = std::fs::remove_dir_all(&dir);
}
