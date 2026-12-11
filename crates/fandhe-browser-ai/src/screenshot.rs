//! `POST /ai/screenshot` の本体（`AISNAP-19`・`RENDER-9`・TASK-134・MS-12）。
//!
//! 今の確定文書（静的モード）の写しを、ページのスクリプトを走らせずに描いて撮る。撮影と断る判定は CDP の
//! `Page.captureScreenshot` と同じ core の [`AppState::capture_frozen_screenshot`] に任せ、ここに別の判定を持たない
//! （AGENTS.md「撮影の守りの範囲」・設計 `docs/design/cdp-screenshot-frozen-render.md`「撮る流れ」）。
//!
//! - 要求: `{}` か `{"full_page": <bool>}` → 応答: `{"ok": true, "generation", "data": <PNG の base64>}`
//! - 断る文書（伏せた世代・伏せる `textarea`・`select`・判定できない欄・別の文書を描く要素・shadow root・上限超え・操作モード）は 409 `redacted`
//! - スクリプトが動く撮影（`AppState::capture_screenshot`）へは落とさない。ブロッキングするため、呼び出し元はスレッドへ移す

use fandhe_browser_core::base64;
use fandhe_browser_core::render::{FrozenArea, ImageFormat, RenderError};
use serde_json::{Value, json};

use crate::login::Failure;
use crate::plugin_api::AiState;

pub(crate) const INVALID_PARAMS: Failure = Failure(
    400,
    "invalid_params",
    "invalid screenshot parameters; only full_page (boolean) is accepted",
);
const REDACTED: Failure = Failure(
    409,
    "redacted",
    "page cannot be captured because it may show redacted content",
);
const FAILED: Failure = Failure(502, "capture_failed", "failed to capture the page");

/// 撮影の入口（`AISNAP-19`・`RENDER-9`・TASK-134・MS-12）。`body` は JSON のオブジェクトで、未知の項目は断る。
///
/// - 戻り値: 撮った世代と PNG の base64。撮る範囲は表示範囲（`full_page` ならページ全体）で、位置は常に 0
/// - エラー: 断る文書は [`REDACTED`]、ページが無ければ 409 `no_navigation`。本文は固定の英文で、URL・内部のエラーを含めない
pub(crate) fn capture(state: &AiState, body: &[u8]) -> Result<Value, Failure> {
    let area = parse(body).ok_or(INVALID_PARAMS)?;
    let shot = state
        .app()
        .capture_frozen_screenshot(area, None)
        .map_err(failure)?;
    if shot.screenshot.format != ImageFormat::Png {
        return Err(FAILED);
    }
    let data = base64::encode(&shot.screenshot.data).ok_or(FAILED)?;
    Ok(json!({ "ok": true, "generation": shot.generation.get(), "data": data }))
}

/// 本文から撮る範囲を読む。`{}` は表示範囲。
fn parse(body: &[u8]) -> Option<FrozenArea> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let mut full = false;
    for (k, v) in value.as_object()? {
        match k.as_str() {
            "full_page" => full = v.as_bool()?,
            _ => return None,
        }
    }
    Some(match full {
        true => FrozenArea::FullPage,
        false => FrozenArea::Viewport,
    })
}

fn failure(e: RenderError) -> Failure {
    match e {
        // 中身を確かめられない文書（上限超え）も、伏せる対象が無いと言えないため同じに断る。
        RenderError::Redacted | RenderError::NotCapturable | RenderError::TooLarge => REDACTED,
        RenderError::PageNotLoaded => {
            Failure(409, "no_navigation", "no navigation has been performed yet")
        }
        RenderError::RenderingDisabled => {
            Failure(409, "rendering_disabled", "rendering is disabled")
        }
        RenderError::Stale => Failure(409, "stale", "page changed during capture; retry"),
        RenderError::SessionLost => Failure(409, "session_lost", "rendering host session was lost"),
        _ => FAILED,
    }
}
