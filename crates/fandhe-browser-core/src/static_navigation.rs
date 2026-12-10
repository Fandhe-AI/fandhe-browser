//! 静的モードの読み込み（取得・ページ JS の処理・確定。TASK-42・TASK-112・`CDP-1`・`JS-4`・`JS-6`）。
//!
//! 呼び出し元は cdp の `Page.navigate`（`navigate_gated`）と ai の `POST /ai/navigate` の静的モード（`AISNAP-16`）。結果の確定は [`NavigationState`] の世代で審判し、
//! CDP の文言（`errorText`・`loaderId`）・HTTP の `code` への写しは呼び出し側が行う。本モジュールは非同期ランタイムに依存しない
//! （`await` するのは [`Fetcher::get`] とページスクリプト実行アクターだけ）。
//!
//! 順序の不変条件: 世代の払い出し（[`NavigationState::begin_navigation`]）と結果の確定（[`NavigationState::commit_navigation`]・
//! [`NavigationState::clear_navigation`]）は [`CommitGate`] のロック内で行い、操作モードのホストの停止はこれらが [`NavigationState`] の中で登録する。
//! 本モジュールはその順序を変えない。
//!
//! # スタブ・範囲外（`REPAIR-3`）
//!
//! HTML は `FetchResponse::html_text`（`CORE-6`）で UTF-8 にする。`<meta>` の事前走査は WHATWG の prescan の簡略版。
//!
//! # ページ JS 実行（TASK-112・`JS-4`・`JS-6`）
//!
//! `page_scripts` が有効なとき、HTML 取得後・確定前にページスクリプト実行アクターを呼び、実行後の HTML で確定する。アクターの待機中に `gate` のロックを保持しない。
//! 上限超過・失敗・`Busy`・`Cancelled` でも読み込み自体は成功とし、実行前の HTML（打ち切り時はその時点の DOM）で確定する。

use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Instant;

use crate::{
    Error, Fetcher, LifecycleEvent, LifecycleOutcome, NavigationGeneration, NavigationResult,
    NavigationState, PageRunRequest, PageScriptError, PageScriptHandle, PageScriptOutcome,
    PageScriptSkipReason, ScriptContextError, ScriptContextHandle, StateError,
    encoding::DecodeInfo, page_actor::ActorFailureKind,
};

/// [`navigate_static`] の結果（`REPAIR-4`）。CDP の応答へは cdp が写す。
#[derive(Debug)]
#[non_exhaustive]
pub struct StaticNavigation {
    /// 遷移を識別する世代番号（cdp の `loaderId`）。検証で弾いたときは今の世代、`about:blank` は clear で進めた後の
    /// 世代、それ以外は払い出した世代。
    pub id_generation: u64,
    /// 失敗・中断の理由。成功時は `None`。
    pub failure: Option<StaticNavFailure>,
    /// 今回の遷移が確定した場合の確定 URL と世代。失敗・中断時は `None`。
    pub committed: Option<CommittedNavigation>,
    /// 今回の遷移で払い出した世代（検証で弾いて払い出す前に返した場合は `None`）。
    pub began: Option<NavigationGeneration>,
    /// ページ JS 実行段の結果（どの経路を通ったか）。
    pub script: ScriptStage,
    /// 実際に取得して確定した文書の取得結果。`about:blank`・検証失敗・取得失敗・中断では `None`
    /// （値を捏造しない。`CDP-6`・`SEC-2`）。
    pub document: Option<DocumentResponse>,
}

/// [`navigate_static`] の失敗・中断の理由。入力由来の文字列は [`Error`] の中だけで、cdp は固定文言へ写す。
#[derive(Debug)]
#[non_exhaustive]
pub enum StaticNavFailure {
    /// URL の検証（世代の払い出し前）か取得の失敗。
    Fetch(Error),
    /// 確定 URL が呼び出し側の上限を超えた（確定しない。`CDP-1`・`SEC-2`）。
    FinalUrlTooLong,
    /// 後続の遷移に追い越された（何も確定しない）。
    Superseded,
    /// 評価コンテキストへの世代通知に失敗した（追跡 scope 数の上限。`CDP-7`。古い世代のコンテキストを残さない
    /// ため遷移を失敗にする）。
    ScriptContexts(ScriptContextError),
}
/// `Content-Type` 生値の長さ上限（バイト）。超過・制御文字を含む値は切り詰めずに捨てる（`SEC-2`）。
pub const MAX_CONTENT_TYPE_LEN: usize = 1024;

/// commit した文書について core が実際に観測した取得結果（#1364・`CDP-4`・`CDP-6`・`SEC-2`）。
///
/// [`navigate_static`] が `Fetcher::get` の結果から作り、cdp の `Page.navigate` ハンドラが
/// `Network.requestWillBeSent`・`Network.responseReceived`・`Network.loadingFinished` の
/// 組み立てに使う。Playwright・Puppeteer は `page.goto()` の `Response`（ステータス）を
/// これらのイベントから作る。観測していない値（他の応答ヘッダ・reason phrase・タイミング内訳）は持たない。
#[derive(Debug, Clone, PartialEq)]
pub struct DocumentResponse {
    /// 最後のホップの HTTP ステータス。
    pub status: u16,
    /// 応答の `Content-Type` 生値。長さ上限超過・制御文字を含む場合は `None`。
    pub content_type: Option<String>,
    /// `Content-Type` の `;` より前を trim して ASCII 小文字にした値（無ければ空文字）。
    pub mime_type: String,
    /// 受信した本文のバイト数（reqwest は展開しないためワイヤ上の本文長と同じ。ヘッダ長は含まない）。
    pub encoded_body_len: u64,
    /// 取得開始直前の単調時計（秒）。
    pub request_time: f64,
    /// 取得開始直前の壁時計（UNIX 秒）。
    pub wall_time: f64,
    /// 取得完了直後の単調時計（秒）。
    pub response_time: f64,
    /// 本文の文字コードの判定結果と診断（`CORE-6`）。[`DocumentResponse::new`] では `None`。
    pub text_encoding: Option<DecodeInfo>,
}

impl DocumentResponse {
    /// `Content-Type` 生値を検査し、本文長などと合わせて組み立てる。`times` は
    /// （取得開始の単調時計、取得開始の壁時計、取得完了の単調時計）。
    pub fn new(
        status: u16,
        content_type: Option<&str>,
        encoded_body_len: usize,
        times: (f64, f64, f64),
    ) -> Self {
        let content_type = content_type
            .filter(|c| c.len() <= MAX_CONTENT_TYPE_LEN && !c.chars().any(char::is_control))
            .map(str::to_owned);
        let mime_type = content_type
            .as_deref()
            .and_then(|c| c.split(';').next())
            .map(|m| m.trim().to_ascii_lowercase())
            .unwrap_or_default();
        Self {
            status,
            content_type,
            mime_type,
            encoded_body_len: u64::try_from(encoded_body_len).unwrap_or(u64::MAX),
            request_time: times.0,
            wall_time: times.1,
            response_time: times.2,
            text_encoding: None,
        }
    }
}

/// 壁時計の UNIX 秒（CDP `TimeSinceEpoch`）。時計が epoch 前なら 0。
fn wall_clock_seconds() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// ページ JS 実行段の結果。テストと診断が通った経路を具体値で確認できるようにする（`REPAIR-4`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptStage {
    /// 設定無効・`about:blank`・取得失敗・検証で弾いた遷移（アクターを呼んでいない）。
    NotAttempted,
    /// 最終 URL が `validate_main_frame_url` を通らないため実行しなかった。
    BaseUrlRejected,
    /// アクターが実行しなかった。
    Skipped(PageScriptSkipReason),
    /// 実行した。`abort` は打ち切り理由の安定表記（打ち切りなしなら `None`）。
    /// `dom_content_loaded` は core が記録した `DOMContentLoaded` の発火結果（#1322）。
    Executed {
        abort: Option<&'static str>,
        dom_content_loaded: DomContentLoaded,
    },
    /// 実行できなかった。取得した HTML のまま確定する。
    Failed(ScriptFailure),
}

/// 確定した文書で `DOMContentLoaded` が発火したか（`CDP-2`・`CDP-4`・Issue #1322）。
///
/// bool ではなく列挙にして将来の拡張（発火時刻の保持など）に備える（`REPAIR-4`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DomContentLoaded {
    /// 発火した、または JS を実行しておらず文書が解析済みのため発火済みとみなせる。
    Fired,
    /// 打ち切り・記録なし・未知の結果のため、発火したと言えない（送らない。fail-closed）。
    NotFired,
}

/// core の `DOMContentLoaded` 記録から [`DomContentLoaded`] を判定する純粋関数。
/// `Dispatched` だけを `Fired` とし、`Aborted`・`NotFired`・記録なし・未知の腕は `NotFired`
/// （`LifecycleOutcome` は `#[non_exhaustive]`。偽の値で埋めない。`SEC-2`）。
fn dom_content_loaded_from(outcome: Option<&LifecycleOutcome>) -> DomContentLoaded {
    match outcome {
        Some(LifecycleOutcome::Dispatched) => DomContentLoaded::Fired,
        _ => DomContentLoaded::NotFired,
    }
}

impl ScriptStage {
    /// この段の結果から見た `DOMContentLoaded` の扱い。`Executed` 以外はページスクリプトを
    /// 実行していない（または結果を採用していない）ため、取得した HTML は解析済みで `Fired`。
    pub fn dom_content_loaded(&self) -> DomContentLoaded {
        match self {
            ScriptStage::Executed {
                dom_content_loaded, ..
            } => *dom_content_loaded,
            _ => DomContentLoaded::Fired,
        }
    }
}

/// [`ScriptStage::Failed`] の理由（入力由来の文字列を持たない）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptFailure {
    Busy,
    Cancelled,
    ActorUnavailable(ActorFailureKind),
    Run,
    Unknown,
}

/// アクターの結果を「確定する HTML」と [`ScriptStage`] へ畳み込む。`Executed` 以外はすべて
/// 取得したままの `original` で確定する（fail-closed。`#[non_exhaustive]` の未知の腕も同様）。
fn settle(
    original: &str,
    result: Result<PageScriptOutcome, PageScriptError>,
) -> (String, ScriptStage) {
    let fallback = |stage| (original.to_owned(), stage);
    match result {
        Ok(PageScriptOutcome::Executed(out)) => {
            let abort = out.abort().map(|a| a.kind().as_str());
            // `into_html()` が out を消費するため、先に発火記録を読む。
            let dom_content_loaded = dom_content_loaded_from(
                out.lifecycle()
                    .iter()
                    .find(|r| r.event() == LifecycleEvent::DomContentLoaded)
                    .map(|r| r.outcome()),
            );
            (
                out.into_html(),
                ScriptStage::Executed {
                    abort,
                    dom_content_loaded,
                },
            )
        }
        Ok(PageScriptOutcome::Skipped(reason)) => fallback(ScriptStage::Skipped(reason)),
        Err(PageScriptError::Busy { .. }) => fallback(ScriptStage::Failed(ScriptFailure::Busy)),
        Err(PageScriptError::Cancelled) => fallback(ScriptStage::Failed(ScriptFailure::Cancelled)),
        Err(PageScriptError::ActorUnavailable { kind }) => {
            fallback(ScriptStage::Failed(ScriptFailure::ActorUnavailable(kind)))
        }
        Err(PageScriptError::Run(_)) => fallback(ScriptStage::Failed(ScriptFailure::Run)),
        #[allow(unreachable_patterns)]
        Err(_) => fallback(ScriptStage::Failed(ScriptFailure::Unknown)),
        #[allow(unreachable_patterns)]
        Ok(_) => fallback(ScriptStage::Failed(ScriptFailure::Unknown)),
    }
}

/// 最終 URL に対してページスクリプトを実行してよいか（アクターへ渡す前の再検証。`SEC-2`）。
fn can_run_scripts(fetcher: &Fetcher, final_url: &str) -> bool {
    fetcher.validate_main_frame_url(final_url).is_ok()
}

/// commit に成功した遷移の確定 URL と、commit 直後の世代。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommittedNavigation {
    pub url: String,
    pub generation: NavigationGeneration,
    /// 確定の完了順を表す通し番号（[`CommitGate`] のロック内で採番）。共有状態へのミラーを
    /// 遷移の完了順に一致させるために使う（`CDP-1`）。
    pub seq: u64,
    /// 今回確定した結果そのもの（`nav.latest()` の再読込で別遷移の結果を拾わないため）。
    /// 確定直後に別の遷移が始まって無効化された場合は `None`。
    pub result: Option<Arc<NavigationResult>>,
}

/// 結果確定の直列化と完了順の採番を行うゲート。確定は同期処理のため `await` を跨がない。
pub type CommitGate = Mutex<u64>;

/// [`CommitGate`] を取る（毒されていても中身を使う）。
pub fn lock_gate(gate: &CommitGate) -> std::sync::MutexGuard<'_, u64> {
    gate.lock().unwrap_or_else(PoisonError::into_inner)
}

/// プロセス内の単調時計（秒）。[`DocumentResponse`] の時刻と、cdp の `Page.loadEventFired` 等の `timestamp`（CDP
/// `MonotonicTime`）に使う（同じ基点で比べられるよう、cdp もこれを使う）。
/// 基点は初回呼び出し時で、システム時刻の変更に影響されない。
pub fn monotonic_seconds() -> f64 {
    static BASE: OnceLock<Instant> = OnceLock::new();
    BASE.get_or_init(Instant::now).elapsed().as_secs_f64()
}

/// `url` を静的モードで読み込み、`nav` の直近結果を更新する。結果の確定を `gate` のロック内で行い、完了順の通し番号を
/// 付ける。呼び出し元は cdp の `navigate_gated` と ai の `navigate_static_mode`。
///
/// 4xx/5xx も完了したナビゲーションとして確定する（[`Fetcher::get`] は判断を呼び出し側へ委ねる）。取得失敗時は直近結果が
/// `None` のまま（begin で無効化済み）。確定 URL が `max_final_url_len` を超えたら確定しない。`Err` は世代の払い出し・
/// 確定での [`StateError`]（[`StateError::Superseded`] は [`StaticNavFailure::Superseded`] に畳む）。
pub async fn navigate_static(
    fetcher: &Fetcher,
    nav: &NavigationState,
    url: &str,
    gate: &CommitGate,
    page_scripts: &PageScriptHandle,
    script_contexts: &ScriptContextHandle,
    max_final_url_len: usize,
) -> Result<StaticNavigation, StateError> {
    // 共有状態を変更する前に URL の形式・scheme を検証する。不正 URL や `file:` で
    // 保存済みの URL / HTML を失わせない（`about:blank` は下で個別に扱う）。
    if url != "about:blank"
        && let Err(e) = fetcher.validate_main_frame_url(url)
    {
        return Ok(StaticNavigation {
            id_generation: nav.current_generation().get(),
            failure: Some(StaticNavFailure::Fetch(e)),
            committed: None,
            began: None,
            script: ScriptStage::NotAttempted,
            document: None,
        });
    }
    // 世代の払い出しは `gate` のロック内で行う。呼び出し側（cdp の `PageNavigate::handle`）は世代確認から
    // ターゲット表の更新・公開までを同じ `gate` のロック内で行うため、同一ターゲットの後続遷移の
    // 開始と排他になり、確認後に追い越されて URL と HTML が食い違うことがない（`CDP-1`）。
    let generation = {
        let _guard = lock_gate(gate);
        nav.begin_navigation()
    }?;
    // 新しい遷移の開始と同時に、同じターゲットの古い世代の JS 実行・ページ内 fetch を打ち切る。
    // `about:blank`・取得失敗・取得の遅延のどの経路でも古いページの JS を走らせ続けない（`JS-4`・`JS-6`）。
    page_scripts.begin_generation(nav.scope(), generation);
    let mut outcome = StaticNavigation {
        id_generation: generation.get(),
        failure: None,
        committed: None,
        began: Some(generation),
        script: ScriptStage::NotAttempted,
        document: None,
    };
    // 評価コンテキスト（`Runtime.evaluate` の世代別コンテキスト）も同じ世代で失効させる。失敗は取得の
    // 失敗と同じ後処理（直近結果の無効化・URL を試行 URL へ）に乗せる。
    if let Err(e) = script_contexts.begin_generation(nav.scope(), generation) {
        outcome.failure = Some(StaticNavFailure::ScriptContexts(e));
        return Ok(outcome);
    }

    if url == "about:blank" {
        // clear_navigation は成功時に自身で世代を 1 つ進める。返す識別子は進めた後の
        // 世代（`current_generation`）に合わせ、次の遷移で番号が飛ばないようにする。
        let mut seq = lock_gate(gate);
        return match nav.clear_navigation(generation) {
            Ok(()) => {
                let advanced = nav.current_generation();
                outcome.id_generation = generation.get().saturating_add(1);
                *seq = seq.saturating_add(1);
                outcome.committed = Some(CommittedNavigation {
                    url: "about:blank".to_owned(),
                    generation: advanced,
                    seq: *seq,
                    result: nav.latest(),
                });
                Ok(outcome)
            }
            Err(StateError::Superseded { .. }) => {
                outcome.failure = Some(StaticNavFailure::Superseded);
                Ok(outcome)
            }
            Err(e) => Err(e),
        };
    }

    let request_time = monotonic_seconds();
    let wall_time = wall_clock_seconds();
    match fetcher.get(url).await {
        Ok(resp) => {
            let response_time = monotonic_seconds();
            // 共有状態・ターゲット表を更新する前に確定 URL の長さを検証する。超過分を確定
            // したうえでターゲット表だけ古いまま成功を返す不整合を作らない（`CDP-1`・`SEC-2`）。
            if resp.final_url().len() > max_final_url_len {
                outcome.failure = Some(StaticNavFailure::FinalUrlTooLong);
                return Ok(outcome);
            }
            let final_url = resp.final_url().to_owned();
            // 取得中に後続の遷移が始まっていれば、無効なページの JS を起動せず中断する。
            if nav.current_generation() != generation {
                outcome.failure = Some(StaticNavFailure::Superseded);
                return Ok(outcome);
            }
            let mut document = DocumentResponse::new(
                resp.status(),
                resp.content_type(),
                resp.body().len(),
                (request_time, wall_time, response_time),
            );
            let decoded = resp.html_text();
            document.text_encoding = Some(decoded.info);
            let fetched = decoded.text;
            // ページ JS 実行段。アクターの待機中は `gate` を保持しない（他ターゲットを塞がない）。
            // 確定の審判は従来どおり `commit_navigation`（追い越された場合は `Superseded`）。
            let html = if !page_scripts.is_enabled() {
                fetched
            } else if !can_run_scripts(fetcher, &final_url) {
                outcome.script = ScriptStage::BaseUrlRejected;
                fetched
            } else {
                let original: Arc<str> = Arc::from(fetched);
                let request = PageRunRequest::new(
                    Arc::clone(&original),
                    final_url.clone(),
                    nav.scope(),
                    generation,
                );
                let run = page_scripts.run_page_scripts(request).await;
                let (html, stage) = settle(&original, run);
                outcome.script = stage;
                html
            };
            let result = NavigationResult::new(&final_url, html);
            let mut seq = lock_gate(gate);
            match nav.commit_navigation(generation, result) {
                Ok(()) => {
                    *seq = seq.saturating_add(1);
                    outcome.committed = Some(CommittedNavigation {
                        url: final_url,
                        generation,
                        seq: *seq,
                        result: nav.latest(),
                    });
                    outcome.document = Some(document);
                }
                Err(StateError::Superseded { .. }) => {
                    outcome.failure = Some(StaticNavFailure::Superseded);
                }
                Err(e) => return Err(e),
            }
        }
        Err(e) => outcome.failure = Some(StaticNavFailure::Fetch(e)),
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AbortKind, FetchOptions};

    /// core の発火記録から `DomContentLoaded` を判定する（`Dispatched` だけが `Fired`。#1322 AC3）。
    #[test]
    fn cdp2_dom_content_loaded_from_outcome() {
        assert_eq!(
            dom_content_loaded_from(Some(&LifecycleOutcome::Dispatched)),
            DomContentLoaded::Fired
        );
        assert_eq!(
            dom_content_loaded_from(Some(&LifecycleOutcome::Aborted {
                kind: AbortKind::ResourceLimit
            })),
            DomContentLoaded::NotFired
        );
        assert_eq!(
            dom_content_loaded_from(Some(&LifecycleOutcome::NotFired {
                kind: AbortKind::ResourceLimit
            })),
            DomContentLoaded::NotFired
        );
        assert_eq!(dom_content_loaded_from(None), DomContentLoaded::NotFired);
    }

    /// `JS-4`: `Executed` 以外の結果はすべて取得した HTML で確定する。
    #[test]
    fn js4_settle_falls_back_to_original_html() {
        let cases = [
            (
                Ok(PageScriptOutcome::Skipped(
                    PageScriptSkipReason::NoScriptElement,
                )),
                ScriptStage::Skipped(PageScriptSkipReason::NoScriptElement),
            ),
            (
                Err(PageScriptError::Busy { capacity: 1 }),
                ScriptStage::Failed(ScriptFailure::Busy),
            ),
            (
                Err(PageScriptError::Cancelled),
                ScriptStage::Failed(ScriptFailure::Cancelled),
            ),
            (
                Err(PageScriptError::ActorUnavailable {
                    kind: ActorFailureKind::Terminated,
                }),
                ScriptStage::Failed(ScriptFailure::ActorUnavailable(
                    ActorFailureKind::Terminated,
                )),
            ),
            (
                Err(PageScriptError::Run(Error::InvalidInput {
                    message: "x".to_owned(),
                })),
                ScriptStage::Failed(ScriptFailure::Run),
            ),
        ];
        for (result, expected) in cases {
            let (html, stage) = settle("orig", result);
            assert_eq!(html, "orig");
            assert_eq!(stage, expected);
        }
    }

    /// `SEC-2`: 実行可否は `validate_main_frame_url`。`file:` と内部アドレスは不可、公開ホストの https は可。
    #[test]
    fn sec2_can_run_scripts_follows_url_validation() {
        let f = Fetcher::new(FetchOptions::default()).unwrap();
        assert!(!can_run_scripts(&f, "file:///etc/passwd"));
        assert!(!can_run_scripts(&f, "http://127.0.0.1/"));
        assert!(can_run_scripts(&f, "https://example.com/"));
    }
}
