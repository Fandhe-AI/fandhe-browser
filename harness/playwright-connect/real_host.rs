//! 実 Playwright・実 Puppeteer の `page.screenshot()` を実 Servo ホストで通す入口
//! （#1806・#1793・TASK-135・`CDP-8`・`RENDER-9`・MS-12）。
//!
//! 引数は `playwright`・`puppeteer`・`playwright-visual`。`run.sh`・`visual.sh` が cli の example として実行する（手動専用）。
//! `playwright-visual` は公式の `toHaveScreenshot()` で見た目を比べる（`visual.mjs`。#2047）。
//! `playwright_flow.rs` の偽の描画層の代わりに [`HostRenderer`] を使う。cdp は render に依存できないため、両方に依存する cli に置く。
//! ループバックの許可は feature `test-support` とこの入口の設定だけにあり、配布物には入らない（`SEC-2`・`RENDER-3`）。

#[path = "../../crates/fandhe-browser-cdp/tests/script_harness/fixture.rs"]
mod fixture;

use std::error::Error;
use std::process::{Command, ExitCode};
use std::sync::Arc;
use std::time::Duration;

use fandhe_backend_core::server::Server;
use fandhe_browser_cdp::{CdpState, test_support::endpoints_allowing_loopback};
use fandhe_browser_core::render::{PageRef, Renderer};
use fandhe_browser_core::{AppState, JsConfig, ScriptContextHandle};
use fandhe_browser_profile::Profile;
use fandhe_browser_render::host_process::{
    HOST_BINARY_ENV, HostProcessConfig, HostTimeouts, resolve_host_binary,
};
use fandhe_browser_render::host_renderer::{HostRenderer, HostRendererConfig};
use fixture::{FIXTURE_URL_ENV, FixtureRoute, start_fixture_server};

const PAGE: &str = include_str!("real_host.html");
/// 見た目の比較で差として出すため、[`PAGE`] の見出しに 1 文字足す。
const HEADING: &str = "Headless screenshot</h1>";
const CHANGED_HEADING: &str = "Headless screenshot!</h1>";
/// [`PAGE`] の文書の高さ（400px の帯が 5 つ）。`fullPage` の PNG の高さと比べる。
const PAGE_HEIGHT: &str = "2000";

fn main() -> ExitCode {
    if let Some(code) = fandhe_browser_core::run_js_worker_if_requested() {
        return code;
    }
    let dir = fandhe_browser_profile::test_base_dir().join(format!(
        "fandhe-playwright-real-host-{}",
        std::process::id()
    ));
    let result = std::fs::create_dir(&dir)
        .map_err(Into::into)
        .and_then(|()| run(&dir));
    let _ = std::fs::remove_dir_all(&dir);
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(profile_dir: &std::path::Path) -> Result<(), Box<dyn Error>> {
    let client = std::env::args().nth(1).unwrap_or_default();
    let script = match client.as_str() {
        "playwright" => "harness/playwright-connect/connect.mjs",
        "puppeteer" => "harness/puppeteer-connect/connect.mjs",
        "playwright-visual" => "harness/playwright-connect/visual.mjs",
        _ => {
            return Err(
                "usage: cdp_client_real_host <playwright|puppeteer|playwright-visual>".into(),
            );
        }
    };
    let host = std::env::var_os(HOST_BINARY_ENV);
    let host = resolve_host_binary(None, host.as_deref(), None)?;
    // ビルド直後の最初の起動は遅いことがあるため、起動の期限を延ばす。
    let timeouts = HostTimeouts::default().with_handshake(Duration::from_secs(60));
    let renderer = HostRenderer::new(
        HostRendererConfig::new(HostProcessConfig::new(host).with_timeouts(timeouts))
            .with_allow_private_network_access(true),
    );
    if !PAGE.contains(HEADING) {
        return Err("real_host.html lost the heading that the visual comparison changes".into());
    }
    let page = start_fixture_server(vec![
        FixtureRoute::html("/index.html", PAGE),
        FixtureRoute::html("/changed.html", &PAGE.replace(HEADING, CHANGED_HEADING)),
    ]);
    // CDP の応答は描画の失敗の理由を返さないため、ホストが動かないときの理由をここで出す。
    renderer.load(&PageRef::new(page.url("/index.html")))?;
    let app = AppState::new(Arc::new(Profile::open(profile_dir)?), Arc::new(renderer))
        .with_script_contexts(ScriptContextHandle::new(&JsConfig::default()));
    let state = Arc::new(CdpState::new(Arc::new(app)));

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let status = runtime.block_on(async {
        let (router, ws) = endpoints_allowing_loopback(&state)?.into_parts();
        let bound = Server::new()
            .handler(router)
            .websocket(ws)
            .bind("127.0.0.1:0")
            .await?;
        let addr = bound.local_addr()?;
        // Playwright は HTTP の入口から、Puppeteer は WebSocket へ直接つなぐ。
        let endpoint = if client == "puppeteer" {
            format!(
                "ws://{addr}/devtools/browser/{}",
                state.browser_id().as_str()
            )
        } else {
            format!("http://{addr}")
        };
        let mut node = Command::new("node");
        node.arg(script)
            .env("FANDHE_CDP_WS_ENDPOINT", endpoint)
            .env(FIXTURE_URL_ENV, page.url("/index.html"))
            .env("FANDHE_FIXTURE_HEIGHT", PAGE_HEIGHT);
        // サーバーは node が終わるまで動かす。
        let mut status = None;
        bound
            .run_until(async {
                status = Some(tokio::task::spawn_blocking(move || node.status()).await);
            })
            .await?;
        Ok::<_, Box<dyn Error>>(status.ok_or("server stopped before the client finished")???)
    })?;
    if !status.success() {
        return Err(format!("{client} script failed: {status}").into());
    }
    Ok(())
}
