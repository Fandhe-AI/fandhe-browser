//! `POST /ai/wait` の本体（TASK-129・`AISNAP-18`・`AISNAP-21`・MS-11）。
//!
//! HTTP の受け口（Host・Origin・Content-Type の検査と応答）は [`crate::api`]。本モジュールは本文の検査と、
//! 待機の前提（操作の排他・確定結果と世代の照合）の確認を行う。ブロッキングしうるため、呼び出し元はスレッドへ移して
//! 呼ぶ（[`crate::blocking`]）。
//!
//! # セレクタ・テキストの条件（#1652）
//!
//! `selector_present`・`selector_absent`・`text_present` は、ページの JS の外で判定する（ページの JS で評価すると、ページが判定を差し替えて
//! 伏せる対象の値や条件の文字列に触れうるため。TASK-130（MS-11）の指摘 S-8）。[`WAIT_POLL_INTERVAL`] ごとに
//! [`try_sync_interactive_now_at`] で `dom_snapshot`（params なし）を取り直し、伏せた写し（`/ai/snapshot`・`/ai/act` と同じ）に
//! core の `query_selector_where` を当て、ホストの番号を持つ一致が見つかった時点で照合を打ち切る（#1710）。`text_present` は同じ写しの本文テキスト
//! （[`body_text`]。フォームの値を含めない）に部分一致するかで判定する。条件の文字列はホストにもページにも渡さない。
//!
//! - `stale` は世代（新しい navigate）だけで決め、取り直しと照合の後に確かめ直してから答えを返す。同じ世代の中の
//!   文書の入れ替わり（クリックの遷移・`pushState` 等）では判定を続ける。`selector_absent` は「その時点の写しに一致する要素が無い」だけを意味し、遷移で消えた場合も成功にする
//! - 期限は取得の結果を見た直後の時刻で判定する（成立していれば期限を過ぎていても成功）。取得はホスト側の 30 秒の期限で
//!   打ち切られるため、待機は最長で `timeout_ms` に取得 1 回分を足した時間になる
//! - 描画ゲートが使用中なら待たずに次の周回へ回す（排他を持ったまま期限なしで待たない。#1709）
//!
//! # スタブ（残り）
//!
//! - `load_complete` は本文と前提の検査を通っても `invalid_params`（400）で断り、ホストへ `wait` を送らない（ホストも
//!   `wait` を capabilities に載せない）。クリックの遷移で前の文書の完了と取り違えうるため（Servo は URL の変更を読み込みの
//!   開始より先に届け、取り消し〔`204` 等〕は届けない）、入れないと決めた（#1653。理由と代わりの待ち方は設計 §14.5）
//!
//! # spec に未記載の挙動（spec へは後追いで足す）
//!
//! - 本文は `{"generation": <整数>, "condition": <条件>, "timeout_ms": <整数>}`。条件は `/ai/act` の `action` と同じく
//!   `type` で選び、`{"type": "selector_present" | "selector_absent", "selector": <1〜1,024 バイト>}`・
//!   `{"type": "text_present", "text": <1〜1,024 バイト>}`（大文字小文字・空白を区別する部分一致）か
//!   `{"type": "load_complete"}`（いまは断る）。セレクタの構文の誤りは排他を取る前に `invalid_params`
//! - 成功応答は `{"ok": true, "generation"}`。上限時間までに成立しなければ `timeout`（409。ホストは保つ）、ホストへの
//!   待機の失敗は `wait_failed`（502）。セレクタ・テキストの条件では照合・取り直しの失敗も `wait_failed`
//!
//! # `busy`
//!
//! 待機の間は `/ai/act` と同じ排他を書き込みで持つ。待機中の別の待機・操作・操作モードの `/ai/snapshot` は、待たせずに
//! `busy`（409）になる（`AISNAP-18`・MS-11）。撮影の入口（TASK-134）を足すときは、同じ排他を読み取りで取って `busy` を返すこと。

use std::fmt;
use std::sync::TryLockError;
use std::time::{Duration, Instant};

use fandhe_browser_core::NodeData;
use fandhe_browser_core::interactive::{InteractiveDocument, MAX_INTERACTIVE_HTML_BYTES};
use fandhe_browser_core::render::{MAX_WAIT_TIMEOUT_MS, RenderError, WaitCondition, WaitRequest};
use fandhe_browser_core::selector::{SelectorList, parse_selector_list};
use fandhe_browser_core::{NavigationGeneration, query_selector_where};
use serde_json::{Map, Value};

use crate::act::{ActError, check_current};
use crate::interactive::{MAX_TARGET_BYTES, SyncFailure, try_sync_interactive_now_at};
use crate::plugin_api::AiState;

/// 本文の上限（バイト）。1,024 バイトの条件を最も長く符号化（1 バイトごとに `\uXXXX`）しても収まる（#1652）。
pub const MAX_WAIT_BODY_BYTES: usize = 8 * 1024;

/// セレクタ・テキストの条件の取り直しの間隔（前の取得の終わりから次の取得まで。#1652。実測は設計 `servo-host-design.md` §14.6）。
pub const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// 待機の成功結果。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct WaitOk {
    generation: NavigationGeneration,
}

impl WaitOk {
    /// 待機したページのナビゲーション世代。
    pub fn generation(&self) -> NavigationGeneration {
        self.generation
    }
}

/// `POST /ai/wait` の失敗（`AISNAP-18`・`AISNAP-21`・TASK-129・MS-11）。[`Self::status_and_code`] が HTTP へ写す。
/// `Display` は固定の英文で、条件の文字列を含めない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum WaitError {
    /// 本文の不正（JSON・未知のキー・型・上限時間の範囲・未知の条件）。
    InvalidParams,
    /// 別の待機・操作の実行中。
    Busy,
    /// 直近のナビゲート結果が無い。
    NoNavigation,
    /// 確定結果が静的モード。
    NotInteractive,
    /// 取り直しでページが操作モードの条件を満たさなくなった（SEC-5・#1609。`/ai/act` と同じ）。
    Unavailable,
    /// 世代が最新と違う・待機中に世代が変わった（同じ世代の中の文書の入れ替わりは除く。#1707）。
    Stale,
    /// 上限時間までに条件が成立しなかった（ホストは保つ）。
    Timeout,
    /// 描画層が無効。
    RenderingDisabled,
    /// ホストが破棄・再起動された（新しい navigate まで戻らない）。
    SessionLost,
    /// ホストへの待機に失敗した。
    Failed,
}

impl WaitError {
    /// HTTP ステータスとエラーコード（`/ai/act` と同じ表に `timeout` 409 と `wait_failed` 502 を足す）。
    pub fn status_and_code(self) -> (u16, &'static str) {
        match self {
            Self::InvalidParams => (400, "invalid_params"),
            Self::Busy => (409, "busy"),
            Self::NoNavigation => (409, "no_navigation"),
            Self::NotInteractive => (409, "not_interactive"),
            Self::Unavailable => (409, "interactive_unavailable"),
            Self::Stale => (409, "stale"),
            Self::Timeout => (409, "timeout"),
            Self::RenderingDisabled => (409, "rendering_disabled"),
            Self::SessionLost => (409, "session_lost"),
            Self::Failed => (502, "wait_failed"),
        }
    }

    fn from_render(e: &RenderError) -> Self {
        match e {
            RenderError::Stale | RenderError::PageNotLoaded => Self::Stale,
            RenderError::Timeout => Self::Timeout,
            RenderError::InvalidParams => Self::InvalidParams,
            RenderError::SessionLost => Self::SessionLost,
            RenderError::RenderingDisabled => Self::RenderingDisabled,
            RenderError::NotInteractive => Self::NotInteractive,
            _ => Self::Failed,
        }
    }

    fn from_sync(e: SyncFailure) -> Self {
        match e {
            SyncFailure::SessionLost => Self::SessionLost,
            SyncFailure::RenderingDisabled => Self::RenderingDisabled,
            SyncFailure::Stale => Self::Stale,
            SyncFailure::Unavailable => Self::Unavailable,
            _ => Self::Failed,
        }
    }
}

/// 確定結果の確認（[`crate::act`] と共有）の失敗を写す。
impl From<ActError> for WaitError {
    fn from(e: ActError) -> Self {
        match e {
            ActError::NoNavigation => Self::NoNavigation,
            ActError::NotInteractive => Self::NotInteractive,
            ActError::Stale => Self::Stale,
            ActError::RenderingDisabled => Self::RenderingDisabled,
            ActError::SessionLost => Self::SessionLost,
            _ => Self::Failed,
        }
    }
}

impl fmt::Display for WaitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidParams => "invalid wait parameters",
            Self::Busy => "another operation is in progress",
            Self::NoNavigation => "no navigation has been performed yet",
            Self::NotInteractive => "page is not in interactive mode",
            Self::Unavailable => "page does not meet interactive mode requirements",
            Self::Stale => "page changed since the snapshot",
            Self::Timeout => "condition was not met within the timeout",
            Self::RenderingDisabled => "rendering is disabled",
            Self::SessionLost => "rendering host session was lost",
            Self::Failed => "failed to wait for the condition",
        })
    }
}

impl std::error::Error for WaitError {}

/// 本文を検査した結果。
#[derive(Debug, PartialEq, Eq)]
struct Request {
    generation: u64,
    condition: Condition,
    timeout_ms: u32,
}

/// 待機の条件（ai の中だけの型。core・protocol の [`WaitCondition`] には足さない。#1652）。
#[derive(PartialEq, Eq)]
enum Condition {
    LoadComplete,
    /// `present` が真なら `selector_present`、偽なら `selector_absent`。`len` は元の文字列の長さ（`Debug` 用）。
    Selector {
        present: bool,
        selectors: SelectorList,
        len: usize,
    },
    /// `text_present`（本文テキストの部分一致）。
    Text(String),
}

impl Condition {
    /// 伏せた写しで条件が成立するか（`LoadComplete` は呼ばれない。呼ばれたら不成立）。
    fn met(&self, doc: &InteractiveDocument) -> Result<bool, WaitError> {
        match self {
            Self::LoadComplete => Ok(false),
            Self::Selector {
                present, selectors, ..
            } => selector_found(doc, selectors).map(|found| found == *present),
            Self::Text(text) => body_text(doc).map(|body| body.contains(text.as_str())),
        }
    }
}

/// 条件の文字列を出さない（長さだけ。ログ・エラーへ漏らさない。#1652）。
impl fmt::Debug for Condition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LoadComplete => f.write_str("LoadComplete"),
            Self::Selector { present, len, .. } => f
                .debug_struct("Selector")
                .field("present", present)
                .field("len", len)
                .finish_non_exhaustive(),
            Self::Text(text) => f
                .debug_struct("Text")
                .field("len", &text.len())
                .finish_non_exhaustive(),
        }
    }
}

/// 本文を検査する（副作用なし）。
fn parse(body: &[u8]) -> Result<Request, WaitError> {
    if body.len() > MAX_WAIT_BODY_BYTES {
        return Err(WaitError::InvalidParams);
    }
    let v: Value = serde_json::from_slice(body).map_err(|_| WaitError::InvalidParams)?;
    let obj = v.as_object().ok_or(WaitError::InvalidParams)?;
    only_keys(obj, &["generation", "condition", "timeout_ms"])?;
    let generation = obj
        .get("generation")
        .and_then(Value::as_u64)
        .ok_or(WaitError::InvalidParams)?;
    let timeout_ms = obj
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| (1..=MAX_WAIT_TIMEOUT_MS).contains(n))
        .ok_or(WaitError::InvalidParams)?;
    let c = obj
        .get("condition")
        .and_then(Value::as_object)
        .ok_or(WaitError::InvalidParams)?;
    let condition = match c.get("type").and_then(Value::as_str) {
        Some("load_complete") => {
            only_keys(c, &["type"])?;
            Condition::LoadComplete
        }
        Some(t @ ("selector_present" | "selector_absent")) => {
            only_keys(c, &["type", "selector"])?;
            let s = c
                .get("selector")
                .and_then(Value::as_str)
                .filter(|s| (1..=MAX_TARGET_BYTES).contains(&s.len()))
                .ok_or(WaitError::InvalidParams)?;
            Condition::Selector {
                present: t == "selector_present",
                selectors: parse_selector_list(s).map_err(|_| WaitError::InvalidParams)?,
                len: s.len(),
            }
        }
        Some("text_present") => {
            only_keys(c, &["type", "text"])?;
            let s = c
                .get("text")
                .and_then(Value::as_str)
                .filter(|s| (1..=MAX_TARGET_BYTES).contains(&s.len()))
                .ok_or(WaitError::InvalidParams)?;
            Condition::Text(s.to_owned())
        }
        _ => return Err(WaitError::InvalidParams),
    };
    Ok(Request {
        generation,
        condition,
        timeout_ms,
    })
}

fn only_keys(obj: &Map<String, Value>, allowed: &[&str]) -> Result<(), WaitError> {
    if obj.keys().all(|k| allowed.contains(&k.as_str())) {
        Ok(())
    } else {
        Err(WaitError::InvalidParams)
    }
}

/// `POST /ai/wait` を処理する（ブロッキングする。呼び出し元はスレッドへ移す）。
pub fn wait(state: &AiState, body: &[u8]) -> Result<WaitOk, WaitError> {
    let request = parse(body)?;
    let _guard = match state.operation_lock().try_write() {
        Ok(g) => g,
        Err(TryLockError::WouldBlock) => return Err(WaitError::Busy),
        // 書き込みは `()` だけで壊れる状態が無いため、poison は回復して使う。
        Err(TryLockError::Poisoned(p)) => p.into_inner(),
    };
    let app = state.app();
    let nav = app.navigation();
    let generation = check_current(state, request.generation)?;
    if request.condition == Condition::LoadComplete {
        let (g, latest) = nav.latest_with_generation().ok_or(WaitError::Stale)?;
        if g != generation {
            return Err(WaitError::Stale);
        }
        let doc = latest.interactive().ok_or(WaitError::Stale)?;
        // 要求の組み立て（上限時間の検査）までは行う。
        let _req = WaitRequest::new(
            doc.page().clone(),
            WaitCondition::LoadComplete,
            request.timeout_ms,
        )
        .map_err(|e| WaitError::from_render(&e))?;
        // スタブ: `load_complete` は受け付けない（#1653・設計 §14.5）。ホストへは送らないため、確定結果と描画の取り直しの印
        // （`crate::interactive`）はそのまま。
        return Err(WaitError::InvalidParams);
    }
    let deadline = Instant::now() + Duration::from_millis(u64::from(request.timeout_ms));
    loop {
        // この回の答え（成立したか・失敗）をいったん持ち、世代を確かめ直してから返す。
        let met = match try_sync_interactive_now_at(app, state.sync_tracker(), generation) {
            Ok(()) => match nav.latest_with_generation() {
                Some((g, latest)) if g == generation => {
                    latest.interactive().map(|doc| request.condition.met(doc))
                }
                _ => None,
            },
            Err(SyncFailure::Busy) => Some(Ok(false)),
            Err(e) => Some(Err(WaitError::from_sync(e))),
        };
        #[cfg(test)]
        tests::after_match();
        let now = Instant::now();
        // 取り直し・照合の間に新しい navigate が始まっていれば、成否・判定・期限によらず `stale`（世代だけで決める。
        // `/ai/act` と同じ）。
        if nav.current_generation() != generation {
            return Err(WaitError::Stale);
        }
        if met.ok_or(WaitError::Stale)?? {
            return Ok(WaitOk { generation });
        }
        if now >= deadline {
            return Err(WaitError::Timeout);
        }
        std::thread::sleep(WAIT_POLL_INTERVAL.min(deadline - now));
    }
}

/// 伏せた写しに、ホストの番号を持つ要素で `selectors` に一致するものがあるか（番号の無い要素は再パースで補われたもので
/// 数えない。`/ai/act` の解決と同じ）。最初の番号付きの一致で照合を打ち切り、それより前に照合の上限
/// （`MatchCacheLimitExceeded`）に達したときだけ `wait_failed`（#1710）。
fn selector_found(doc: &InteractiveDocument, selectors: &SelectorList) -> Result<bool, WaitError> {
    let document = doc.document();
    query_selector_where(document, document.root(), selectors, |n| {
        doc.host_number(n).is_some()
    })
    .map(|found| found.is_some())
    .map_err(|_| WaitError::Failed)
}

/// テキストの条件で見ない要素（直下のテキストを本文に含めない。名前空間は問わない）。`textarea` の中身はフォームの値
/// （伏せる対象でなくても含めない。#1652）、ほかは描画されない生テキストの中身。
const NON_BODY_TEXT_PARENTS: [&str; 9] = [
    "textarea", "script", "style", "noscript", "template", "title", "iframe", "noembed", "noframes",
];

/// 伏せた写しの本文テキスト（テキストノードを文書順に区切りなしで連結。`textContent` と同じく要素の境目に空白を足さない）。
/// 入力欄の値は属性のため入らず、伏せた値は写しに無い。長さは写しの HTML の上限（[`MAX_INTERACTIVE_HTML_BYTES`]）までで、
/// 超えたら `wait_failed`（パーサーが NUL を U+FFFD に置き換えるため、HTML より長くなりうる）。
fn body_text(doc: &InteractiveDocument) -> Result<String, WaitError> {
    let document = doc.document();
    let mut out = String::new();
    for n in document.descendants(document.root()) {
        let Some(NodeData::Text { contents }) = document.node_data(n) else {
            continue;
        };
        if document
            .parent(n)
            .and_then(|p| document.local_name(p))
            .is_some_and(|name| NON_BODY_TEXT_PARENTS.contains(&name))
        {
            continue;
        }
        if out.len().saturating_add(contents.len()) > MAX_INTERACTIVE_HTML_BYTES {
            return Err(WaitError::Failed);
        }
        out.push_str(contents);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::Arc;

    use fandhe_browser_core::AppState;
    use fandhe_browser_core::interactive::{HostDomSnapshot, InteractivePageId};
    use fandhe_browser_core::render::{
        BoundingBox, ElementRef, ElementVisibility, InteractivePageLoad, PageLoad, PageRef,
        RenderError, Renderer, Screenshot, ScreenshotOptions,
    };
    use fandhe_browser_profile::Profile;

    thread_local! {
        /// 照合の後・世代を確かめ直す前に 1 回だけ呼ぶ合図（sleep に頼らず「照合の間に navigate が始まった」を作る）。
        static AFTER_MATCH: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
    }

    /// `wait` の待機の回から呼ばれる（`cfg(test)` のときだけ）。
    pub(super) fn after_match() {
        if let Some(hook) = AFTER_MATCH.with(|h| h.borrow_mut().take()) {
            hook();
        }
    }

    /// `#go` だけを持つ文書（番号は 0〜3）。
    const GO_HTML: &str = r#"<html data-fandhe-n="0"><head data-fandhe-n="1"></head><body data-fandhe-n="2"><button id="go" data-fandhe-n="3">Go</button></body></html>"#;

    /// `dom_snapshot` で決まった文書（番号は 0〜3）を返すだけの偽ホスト。
    struct Host(String);

    impl Renderer for Host {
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
            HostDomSnapshot::new(
                InteractivePageId::new("s1", 1).unwrap(),
                "https://a.example/",
                self.0.clone(),
                4,
                "snap",
            )
            .map_err(|_| RenderError::RenderingDisabled)
        }
    }

    /// `AISNAP-18`・TASK-129・MS-11・#1652: 照合の間に新しい navigate が始まったら、条件の成立（ok）・期限切れ
    /// （timeout）によらず、セレクタでもテキストでも `stale`（世代だけで決める。`/ai/act` と同じ）。
    #[test]
    fn aisnap18_selector_wait_is_stale_when_navigate_starts_during_match() {
        let (state, dir) = state_with("stale", GO_HTML.to_owned());
        for (condition, ms) in [
            (r##"{"type":"selector_present","selector":"#go"}"##, 30_000),
            (r##"{"type":"selector_present","selector":"#nope"}"##, 1),
            (r#"{"type":"text_present","text":"Go"}"#, 30_000),
            (r#"{"type":"text_present","text":"nope"}"#, 1),
        ] {
            crate::navigate::navigate_interactive(
                state.app(),
                state.sync_tracker(),
                "https://a.example/",
            )
            .expect("navigate");
            let g = state.app().navigation().current_generation().get();
            let app = Arc::clone(state.app());
            AFTER_MATCH.with(|h| {
                *h.borrow_mut() = Some(Box::new(move || {
                    app.navigation().begin_navigation().unwrap();
                }))
            });
            let body = format!(r#"{{"generation":{g},"condition":{condition},"timeout_ms":{ms}}}"#);
            let got = wait(&state, body.as_bytes()).map_err(|e| e.status_and_code());
            assert_eq!(got, Err((409, "stale")), "{condition}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 偽ホストで `html` を返す状態と、そのプロファイルの置き場（試験の終わりに消す）。
    fn state_with(name: &str, html: String) -> (AiState, std::path::PathBuf) {
        let dir = fandhe_browser_profile::test_base_dir()
            .join(format!("fandhe-ai-wait-unit-{name}-{}", std::process::id()));
        let profile = Arc::new(Profile::open(&dir).expect("profile"));
        let app = AppState::new(profile, Arc::new(Host(html))).allow_interactive_for_tests();
        (AiState::new(Arc::new(app)), dir)
    }

    /// navigate してから `condition` で待つ（照合の間に navigate は始めない）。成功ならその世代を返したことを確かめる。
    fn wait_once(state: &AiState, condition: &str, ms: u32) -> Result<(), (u16, &'static str)> {
        crate::navigate::navigate_interactive(
            state.app(),
            state.sync_tracker(),
            "https://a.example/",
        )
        .expect("navigate");
        let g = state.app().navigation().current_generation().get();
        let body = format!(r#"{{"generation":{g},"condition":{condition},"timeout_ms":{ms}}}"#);
        wait(state, body.as_bytes())
            .map(|ok| assert_eq!(ok.generation().get(), g))
            .map_err(|e| e.status_and_code())
    }

    /// `AISNAP-18`・TASK-129・MS-11・#1710: 番号付きの `#go` の後ろに、照合の上限（`MatchCacheLimitExceeded`）を
    /// 超える要素を置いた文書では、`#go` の一致で照合を打ち切る。`selector_present` は成立し、`selector_absent` は
    /// 不成立のまま期限まで取り直して `timeout`（`wait_failed` にしない）。一致の前に上限に当たる文書では、
    /// どちらも `wait_failed`。
    #[test]
    fn aisnap18_selector_wait_stops_at_numbered_match_before_match_cache_limit() {
        // `#go` 以外の 63 個（`x i`）は各 `<i>` でキャッシュに 2 件ずつ足し、`#go` も 1 件足すため、
        // `<i>` 1 個で 127 件。10,000 個で上限（100 万件）を超える。
        let selector = format!("#go{}", ",x i".repeat(63));
        let filler = "<i></i>".repeat(10_000);
        let go = r#"<button id="go" data-fandhe-n="3">Go</button>"#;
        let head =
            r#"<html data-fandhe-n="0"><head data-fandhe-n="1"></head><body data-fandhe-n="2">"#;
        let present = format!(r#"{{"type":"selector_present","selector":"{selector}"}}"#);
        let absent = format!(r#"{{"type":"selector_absent","selector":"{selector}"}}"#);

        let (state, dir) = state_with("after", format!("{head}{go}{filler}</body></html>"));
        assert_eq!(wait_once(&state, &present, 1), Ok(()));
        assert_eq!(wait_once(&state, &absent, 1), Err((409, "timeout")));
        let _ = std::fs::remove_dir_all(&dir);

        let (state, dir) = state_with("before", format!("{head}{filler}{go}</body></html>"));
        assert_eq!(wait_once(&state, &present, 1), Err((502, "wait_failed")));
        assert_eq!(wait_once(&state, &absent, 1), Err((502, "wait_failed")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `AISNAP-18`・TASK-129・MS-11・#1652: 本文テキストは要素をまたいで区切りなしに連結し、除外する要素の直下
    /// （伏せない `textarea`・SVG の中の `textarea`・`style`・`noscript` 等）を含めず、`option` のラベルは含める。
    #[test]
    fn aisnap18_body_text_excludes_form_values_and_raw_text() {
        let html = concat!(
            r#"<html data-fandhe-n="0"><head data-fandhe-n="1"><style data-fandhe-n="2">s1</style></head>"#,
            r#"<body data-fandhe-n="3">a<b data-fandhe-n="4">b</b><textarea data-fandhe-n="5">t1</textarea>"#,
            r#"<noscript data-fandhe-n="6">n1</noscript><noframes data-fandhe-n="7">f1</noframes>"#,
            r#"<svg data-fandhe-n="8"><textarea data-fandhe-n="9">t2</textarea></svg>"#,
            r#"<select data-fandhe-n="10"><option data-fandhe-n="11" selected>o1</option></select>c</body></html>"#,
        );
        let snap = HostDomSnapshot::new(
            InteractivePageId::new("s1", 1).unwrap(),
            "https://a.example/",
            html.to_owned(),
            12,
            "snap",
        )
        .unwrap();
        let sync = fandhe_browser_core::interactive::build_interactive_document(snap).unwrap();
        assert_eq!(body_text(sync.document()), Ok("abo1c".to_owned()));
    }

    /// `AISNAP-18`・TASK-129・MS-11: 本文の検査。条件は `type` で選び、上限時間は 1〜60,000 ms で必須。
    #[test]
    fn aisnap18_parse_body() {
        let p = |s: &str| parse(s.as_bytes());
        assert_eq!(
            p(r#"{"generation":1,"condition":{"type":"load_complete"},"timeout_ms":60000}"#),
            Ok(Request {
                generation: 1,
                condition: Condition::LoadComplete,
                timeout_ms: 60_000
            })
        );
        assert!(
            p(r#"{"generation":1,"condition":{"type":"load_complete"},"timeout_ms":1}"#).is_ok()
        );
        for body in [
            r#"{"generation":1,"condition":{"type":"load_complete"}}"#,
            r#"{"generation":1,"condition":{"type":"load_complete"},"timeout_ms":0}"#,
            r#"{"generation":1,"condition":{"type":"load_complete"},"timeout_ms":60001}"#,
            r#"{"generation":1,"condition":{"type":"load_complete"},"timeout_ms":1.5}"#,
            r#"{"generation":1,"condition":{"type":"load_complete"},"timeout_ms":4294967297}"#,
            r#"{"condition":{"type":"load_complete"},"timeout_ms":1}"#,
            r#"{"generation":-1,"condition":{"type":"load_complete"},"timeout_ms":1}"#,
            r#"{"generation":1,"condition":{"type":"load_complete","selector":"a"},"timeout_ms":1}"#,
            // テキストは 1〜1,024 バイトの文字列で、ほかのキーを持たない。
            r#"{"generation":1,"condition":{"type":"text_present","text":""},"timeout_ms":1}"#,
            r#"{"generation":1,"condition":{"type":"text_present","text":1},"timeout_ms":1}"#,
            r#"{"generation":1,"condition":{"type":"text_present"},"timeout_ms":1}"#,
            r#"{"generation":1,"condition":{"type":"text_present","selector":"a"},"timeout_ms":1}"#,
            // セレクタは 1〜1,024 バイトの文字列で、構文の誤り・未対応の構文は受け付け時に断る。
            r#"{"generation":1,"condition":{"type":"selector_present","selector":""},"timeout_ms":1}"#,
            r#"{"generation":1,"condition":{"type":"selector_absent","selector":1},"timeout_ms":1}"#,
            r#"{"generation":1,"condition":{"type":"selector_present"},"timeout_ms":1}"#,
            r#"{"generation":1,"condition":{"type":"selector_present","selector":"a >"},"timeout_ms":1}"#,
            r#"{"generation":1,"condition":{"type":"selector_present","selector":"a","text":"b"},"timeout_ms":1}"#,
            r#"{"generation":1,"condition":{"type":"ref_present","ref":"e1"},"timeout_ms":1}"#,
            r#"{"generation":1,"condition":{"type":"load_complete"},"timeout_ms":1,"x":1}"#,
            "[]",
        ] {
            assert_eq!(p(body), Err(WaitError::InvalidParams), "{body}");
        }
        assert_eq!(
            p(&"x".repeat(MAX_WAIT_BODY_BYTES + 1)),
            Err(WaitError::InvalidParams)
        );
        let sel = |s: &str| {
            p(&format!(
                r#"{{"generation":1,"condition":{{"type":"selector_absent","selector":{}}},"timeout_ms":1}}"#,
                serde_json::to_string(s).unwrap()
            ))
        };
        let max = "a".repeat(MAX_TARGET_BYTES);
        let Ok(Request {
            condition: Condition::Selector { present, len, .. },
            ..
        }) = sel(&max)
        else {
            panic!("max-length selector rejected");
        };
        assert_eq!((present, len), (false, MAX_TARGET_BYTES));
        assert_eq!(
            sel(&"a".repeat(MAX_TARGET_BYTES + 1)),
            Err(WaitError::InvalidParams)
        );
        let text = |s: &str| {
            p(&format!(
                r#"{{"generation":1,"condition":{{"type":"text_present","text":{}}},"timeout_ms":1}}"#,
                serde_json::to_string(s).unwrap()
            ))
            .map(|r| r.condition)
        };
        assert_eq!(text(&max), Ok(Condition::Text(max.clone())));
        assert_eq!(
            text(&"a".repeat(MAX_TARGET_BYTES + 1)),
            Err(WaitError::InvalidParams)
        );
        // 1,024 バイトの条件を最も長く符号化しても本文の上限に収まる。
        let escaped = format!(
            r#"{{"generation":1,"condition":{{"type":"selector_present","selector":"{}"}},"timeout_ms":60000}}"#,
            "\\u0061".repeat(MAX_TARGET_BYTES)
        );
        assert!(escaped.len() <= MAX_WAIT_BODY_BYTES);
        assert!(p(&escaped).is_ok());
    }

    /// #1652: 条件を持つ型の `Debug` は条件の文字列を出さない（長さだけ）。
    #[test]
    fn aisnap18_condition_debug_hides_selector() {
        let r = parse(
            br#"{"generation":1,"condition":{"type":"selector_present","selector":"input.secret-token"},"timeout_ms":1}"#,
        )
        .unwrap();
        let shown = format!("{r:?}");
        assert!(!shown.contains("secret-token"), "{shown}");
        assert!(shown.contains("len: 18"), "{shown}");
        let r = parse(
            br#"{"generation":1,"condition":{"type":"text_present","text":"secret-token"},"timeout_ms":1}"#,
        )
        .unwrap();
        let shown = format!("{r:?}");
        assert!(!shown.contains("secret-token"), "{shown}");
        assert!(shown.contains("len: 12"), "{shown}");
    }

    /// `AISNAP-18`・`AISNAP-21`・TASK-129・MS-11: 写像の表（`timeout`・状態は 409、`invalid_params` 400、失敗は 502）。
    #[test]
    fn aisnap18_status_table() {
        use WaitError::*;
        assert_eq!(InvalidParams.status_and_code(), (400, "invalid_params"));
        assert_eq!(Timeout.status_and_code(), (409, "timeout"));
        assert_eq!(Failed.status_and_code(), (502, "wait_failed"));
        assert_eq!(
            Unavailable.status_and_code(),
            (409, "interactive_unavailable")
        );
        for e in [
            Busy,
            NoNavigation,
            NotInteractive,
            Stale,
            RenderingDisabled,
            SessionLost,
        ] {
            assert_eq!(e.status_and_code().0, 409, "{e:?}");
        }
    }
}
