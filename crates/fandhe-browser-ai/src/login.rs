//! `POST /ai/login/save`・`POST /ai/login/clear` の本体（`PROF-7`・`AISNAP-22`・TASK-139・MS-11）。
//!
//! HTTP の受け口（Host・Origin・Content-Type の検査）は [`crate::api`]。照合と保存は core の
//! [`AppState::save_interactive_login`](fandhe_browser_core::AppState::save_interactive_login) が行う。
//! 設計は `docs/design/interactive-login-persistence.md`。
//!
//! - 保存: `{"origin": <オリジン>, "generation": <整数>}` → `{"ok": true, "saved", "memory_only"}`
//! - 消去: `{"origin": <オリジン>}` → `{"ok": true, "cleared"}`
//! - 応答は件数と固定の英文だけで、Cookie の値・URL・内部のエラーを含めない
//! - どちらもブロッキングするため、呼び出し元はスレッドへ移して呼ぶ（[`fandhe_browser_core::blocking`]）

use std::sync::TryLockError;

use fandhe_browser_core::fetch::{UrlOrigin, url_origin};
use fandhe_browser_core::render::RenderError;
use fandhe_browser_core::state::LoginError;
use serde_json::{Value, json};

use crate::act::{ActError, check_current};
use crate::plugin_api::AiState;

/// 本文の上限（バイト）。
pub(crate) const MAX_LOGIN_BODY_BYTES: usize = 8 * 1024;

/// 入口の処理。成功は応答の本文を返す。
pub(crate) type Handler = fn(&AiState, &[u8]) -> Result<Value, Failure>;

/// 失敗の応答（HTTP ステータス・コード・固定の英文）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Failure(pub u16, pub &'static str, pub &'static str);

pub(crate) const INVALID_PARAMS: Failure = Failure(
    400,
    "invalid_params",
    "invalid login parameters; origin must be exact, such as https://example.com",
);
const BUSY: Failure = Failure(409, "busy", "another operation is in progress");
const STALE: Failure = Failure(
    409,
    "stale",
    "page or saved login changed; take a new snapshot and retry",
);
const NOT_INTERACTIVE: Failure = Failure(409, "not_interactive", "page is not in interactive mode");
const SESSION_LOST: Failure = Failure(409, "session_lost", "rendering host session was lost");
const FAILED: Failure = Failure(
    502,
    "login_failed",
    "failed to read the login from the page",
);

impl From<LoginError> for Failure {
    fn from(e: LoginError) -> Self {
        match e {
            LoginError::NotAllowed => Self(
                403,
                "login_origin_not_allowed",
                "saving a login for this origin is not allowed",
            ),
            LoginError::NotPersistent => Self(
                409,
                "login_not_persistent",
                "logins are not saved to a profile in this configuration",
            ),
            LoginError::OriginMismatch => Self(
                409,
                "origin_mismatch",
                "current page has a different origin",
            ),
            LoginError::NoCookies => Self(409, "no_cookies", "page has no cookies to save"),
            LoginError::TooLarge => Self(409, "cookies_too_large", "cookies exceed the size limit"),
            LoginError::NotWritten(_) => Self(
                500,
                "login_not_written",
                "login changed in memory but is not written to the profile yet; retry",
            ),
            LoginError::Render(RenderError::Stale | RenderError::PageNotLoaded) => STALE,
            LoginError::Render(RenderError::NotInteractive) => NOT_INTERACTIVE,
            LoginError::Render(RenderError::SessionLost) => SESSION_LOST,
            LoginError::Render(RenderError::RenderingDisabled) => {
                Self(409, "rendering_disabled", "rendering is disabled")
            }
            LoginError::Render(RenderError::Unsupported) => Self(
                409,
                "unsupported",
                "rendering host does not support saving a login",
            ),
            _ => FAILED,
        }
    }
}

/// 確定結果の確認（[`check_current`]）の失敗を写す。
impl From<ActError> for Failure {
    fn from(e: ActError) -> Self {
        match e {
            ActError::NoNavigation => {
                Self(409, "no_navigation", "no navigation has been performed yet")
            }
            ActError::NotInteractive => NOT_INTERACTIVE,
            ActError::SessionLost => SESSION_LOST,
            ActError::Stale => STALE,
            _ => FAILED,
        }
    }
}

/// 本文を検査し、オリジン（正規の表記だけ）と、`with_generation` なら世代を返す。キーの過不足は断る。
fn parse(body: &[u8], with_generation: bool) -> Option<(String, u64)> {
    let body: Value = serde_json::from_slice(body).ok()?;
    let body = body.as_object()?;
    let origin = body.get("origin")?.as_str()?;
    let generation = if with_generation {
        body.get("generation")?.as_u64()?
    } else {
        0
    };
    (body.len() == 1 + usize::from(with_generation)
        && url_origin(origin) == UrlOrigin::Tuple(origin.to_owned()))
    .then(|| (origin.to_owned(), generation))
}

/// 操作モードの今のページのログインを保存する。操作・待機の実行中は、待たせずに `busy`。
pub(crate) fn save(state: &AiState, body: &[u8]) -> Result<Value, Failure> {
    let (origin, generation) = parse(body, true).ok_or(INVALID_PARAMS)?;
    let _guard = match state.operation_lock().try_read() {
        Ok(g) => g,
        Err(TryLockError::WouldBlock) => return Err(BUSY),
        // 書き込みは `()` だけで壊れる状態が無いため、poison は回復して使う。
        Err(TryLockError::Poisoned(p)) => p.into_inner(),
    };
    let generation = check_current(state, generation)?;
    let app = state.app();
    let ok = app
        .save_interactive_login(generation, &origin)
        .inspect_err(|e| {
            if matches!(e, LoginError::Render(RenderError::SessionLost)) {
                // ホストが失われた。`/ai/act` と同じく、古い内容を今のページと取り違えないよう確定結果を無効にする。
                let _ = app.navigation().invalidate_interactive(generation);
            }
        })?;
    Ok(json!({ "ok": true, "saved": ok.saved, "memory_only": ok.memory_only }))
}

/// 保存したログインを消す。許すオリジンの一覧・操作モードのページ・実行中の操作によらない。
pub(crate) fn clear(state: &AiState, body: &[u8]) -> Result<Value, Failure> {
    let (origin, _) = parse(body, false).ok_or(INVALID_PARAMS)?;
    let ok = state.app().clear_saved_login(&origin)?;
    Ok(json!({ "ok": true, "cleared": ok.cleared }))
}
