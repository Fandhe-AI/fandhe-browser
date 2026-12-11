//! CDP と AI API が共有する最小の共通状態 [`AppState`]（TASK-41（41.1）・MS-3・ビヘイビア `CDP-1`・`AISNAP-6`）。
//!
//! `fandhe-browser-cli`（TASK-41.5。`server` モジュールが生成し、ai ルータへも同じ `Arc` を共有する。TASK-19.3）が `Profile::open` の結果と描画ハンドルから [`AppState`] を 1 つ生成し、
//! `Arc<AppState>` として `fandhe-browser-cdp`（TASK-41.2。状態型が内包）と `fandhe-browser-ai` のルータへ同じインスタンスを渡す。共有型を下位の core に置くことで、ai と cdp の間に依存を作らずに
//! 同一ブラウザインスタンスの状態を参照できる（`self-repair-design.md`「crate 間の依存方向と `AppState` の配置」決定 1・4）。関連ビヘイビア: `RENDER-1`（描画ハンドルの保持と既定の [`DisabledRenderer`]）・`PROF-1`（[`Profile`] の共有）。
//! 例外: `launch --allowed-target` の起動では、cli が AI API 用に別の `AppState`（同じ [`Profile`]・空の一覧）を作る。
//! CDP にだけ許した宛先の文書を AI API から読ませないため（`CDP-8`・`SEC-2`）。
//!
//! ## 含めないもの
//!
//! - HTTP フレームワーク・WebSocket・非同期ランタイムの型、CDP セッション表・ターゲット表（cdp 側の状態型）、プラグインレジストリ（ai 側。`PLUG-2`）
//! - 文字コード判定（`CORE-5`）と HTML の上限サイズ検証。これらは取得層と `Page.navigate` 等の呼び出し側の責務で、本モジュールは渡された文字列を解釈せずそのまま保持する
//!
//! ## スレッド安全性と poison 方針
//!
//! 同期には `std::sync::Mutex` と `AtomicU64` だけを使い、全メソッドは同期でロックをメソッド内で解放する（ガードを返さない）。このため await をまたいだロック保持は起こらない。
//! ロックの書き込みは常に `Option<Arc<NavigationResult>>` 全体の置き換えで途中まで書かれた状態が存在しないため、poison されても内部値をそのまま回復して使う（ライブラリコードで panic しない。coding-rust.md）。

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError, Weak};

use fandhe_browser_profile::Profile;
use reqwest::Url;

use crate::cookie_jar::CookieJar;
pub use crate::cookie_jar::{ClearedLogin, LoginError, SavedLogin};
use crate::fetch::{FetchOptions, Fetcher, UrlOrigin, url_origin};
use crate::interactive::{
    HostDomSnapshot, InteractiveDocument, InteractivePageId, InteractiveSync,
};
use crate::page_actor::PageScriptHandle;
use crate::render::{
    ActOutcome, ActRequest, BoundingBox, DisabledRenderer, ElementRef, ElementVisibility,
    FrozenArea, FrozenCapture, FrozenDom, FrozenLayout, InteractivePageLoad, PageCookies, PageRef,
    RenderError, Renderer, Screenshot, ScreenshotOptions, WaitOutcome, WaitRequest,
};
use crate::script_context::ScriptContextHandle;

/// 直近のナビゲート結果（最終 URL と HTML）。
///
/// HTML と URL を 1 つの値にまとめ、[`NavigationState`] のロック内で丸ごと置き換える
/// ことで、別ページの組み合わせが観測されないようにする（`CDP-1`・`AISNAP-6`）。
/// URL には `FetchResponse::final_url()`（userinfo 除去済み）を渡すこと。HTML は呼び出し側が
/// 文字コード判定（`CORE-5`・本モジュールの範囲外）を終えた文字列を渡す。
/// 将来のフィールド追加（ステータスコード等。`REPAIR-4`）に備え `#[non_exhaustive]`
/// とし、フィールドは非公開とする。
#[derive(Clone)]
#[non_exhaustive]
pub struct NavigationResult {
    url: String,
    html: String,
    /// 操作モードの中身（静的モードでは `None`。TASK-124・`AISNAP-20`）。
    interactive: Option<Arc<InteractiveDocument>>,
}

impl PartialEq for NavigationResult {
    fn eq(&self, other: &Self) -> bool {
        self.url == other.url
            && self.html == other.html
            && match (&self.interactive, &other.interactive) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            }
    }
}

impl Eq for NavigationResult {}

/// 確定結果のモード（`AISNAP-16`・`AISNAP-20`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PageMode {
    /// 本体が取得し、自前の DOM を正とする（従来の動作）。
    Static,
    /// Servo ホストのページを正とし、その DOM を同期した結果。
    Interactive,
}

impl fmt::Debug for NavigationResult {
    /// URL（クエリ・フラグメントにトークン等の秘密情報を含み得る）と HTML をログへ漏らさないよう、
    /// どちらも長さだけを出力する（`AppState` の方針と揃える。security.md の秘密情報 P0）。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NavigationResult")
            .field("url_len", &self.url.len())
            .field("html_len", &self.html.len())
            .field("mode", &self.mode())
            .finish_non_exhaustive()
    }
}

impl NavigationResult {
    /// 最終 URL と HTML から結果を構築する。
    pub fn new(url: impl Into<String>, html: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            html: html.into(),
            interactive: None,
        }
    }

    fn from_sync(sync: InteractiveSync, revision: u64) -> Self {
        Self {
            url: sync.url,
            html: sync.html,
            interactive: Some(Arc::new(sync.document.with_revision(revision))),
        }
    }

    /// モード（静的・操作）。
    pub fn mode(&self) -> PageMode {
        if self.interactive.is_some() {
            PageMode::Interactive
        } else {
            PageMode::Static
        }
    }

    /// 操作モードの中身（ページ識別子・版・対応表・番号を外した文書）。静的モードでは `None`。
    ///
    /// 操作モードの利用側（ai・cdp）は [`Self::html`] を再パースせず、ここで保持した文書を使う
    /// （再パースすると要素の並びが変わりうるため。§14.3）。
    pub fn interactive(&self) -> Option<&Arc<InteractiveDocument>> {
        self.interactive.as_ref()
    }

    /// 最終 URL を返す。
    pub fn url(&self) -> &str {
        &self.url
    }

    /// HTML を返す。
    pub fn html(&self) -> &str {
        &self.html
    }
}

/// navigate の世代番号（`u64` の newtype。`CDP-1`）。
///
/// [`NavigationState::begin_navigation`] が単調増加で払い出す。後から新しい navigate が
/// 始まった場合に、古い navigate の結果が保存されないようにするために使う。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NavigationGeneration(u64);

impl NavigationGeneration {
    /// 世代番号の数値を返す。
    pub fn get(&self) -> u64 {
        self.0
    }
}

/// 遷移系列（[`NavigationState`] 1 つ）の識別子（TASK-112・`JS-4`）。
///
/// [`NavigationGeneration`] は [`NavigationState`] ごとの連番で、cdp はターゲットごとに別の
/// [`NavigationState`] を持つため、世代の大小だけではターゲットをまたいだ比較ができない。
/// ページスクリプトのアクター（`page_actor`）は「同じ scope で世代が新しい要求」だけを
/// 古い要求の打ち切り対象にし、別ターゲットの実行を巻き込まない。
/// 値はプロセス内で一意に採番する（比較・ハッシュ以外の意味は持たない）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NavigationScope(u64);

/// [`NavigationScope`] の採番元（プロセス内で単調増加）。
static NEXT_NAVIGATION_SCOPE: AtomicU64 = AtomicU64::new(1);

/// [`NavigationState`] の操作が失敗した理由（`CDP-1`）。
///
/// 本モジュール内に閉じた契約であり、crate 全体の [`crate::error::Error`] には統合しない。
/// 将来の理由追加に備え `#[non_exhaustive]` とする（`REPAIR-4`）。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum StateError {
    /// 後から新しい navigate が始まったため、古い世代の結果を破棄した。状態は変更していない。
    Superseded {
        /// 操作しようとした世代。
        attempted: NavigationGeneration,
        /// 操作時点の最新世代。
        current: NavigationGeneration,
    },
    /// 世代番号が `u64` の上限に達した。wrap による世代の取り違えを避けるため失敗させる。
    GenerationExhausted,
    /// [`NavigationState::begin_navigation`] が払い出していない世代（初期値 0）が渡された。
    /// begin 無しでの保存を許さないため、状態は変更しない。
    NotStarted,
    /// 操作モードの確定結果が無いのに差し替えようとした（静的モードのページ・結果なし。TASK-124）。
    NotInteractive,
    /// 差し替えの `session` が保存済みの値と違う（ホストが再起動した。黙って差し替えない。`AISNAP-21`）。
    SessionMismatch,
    /// 操作モードが許されていない（設定キー `[rendering] interactive` が `false`・省略。`AISNAP-16`・`AISNAP-21`・TASK-131・MS-11）。
    InteractiveNotAllowed,
    /// `sensitive` の操作があった世代に、すべての入力欄の値を消していない同期の結果を保存しようとした
    /// （`AISNAP-17`・TASK-128。[`NavigationState::mark_redact_all`]）。
    RedactionRequired,
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Superseded { attempted, current } => write!(
                f,
                "navigation superseded by a newer navigation (attempted {}, current {})",
                attempted.get(),
                current.get()
            ),
            Self::GenerationExhausted => f.write_str("navigation generation counter exhausted"),
            Self::NotStarted => f.write_str("navigation generation was never started"),
            Self::NotInteractive => f.write_str("current navigation result is not interactive"),
            Self::SessionMismatch => f.write_str("interactive session does not match"),
            Self::InteractiveNotAllowed => f.write_str("interactive mode is not allowed"),
            Self::RedactionRequired => {
                f.write_str("all input values must be redacted in this generation")
            }
        }
    }
}

impl std::error::Error for StateError {}

/// OS 非依存のナビゲート状態（世代番号と直近結果）。
///
/// [`AppState`] が内包する。`Profile::open` が使えない OS でも単体で生成・テストできるよう
/// 別型に切り出している。cdp の `Page.navigate` ハンドラが [`Self::begin_navigation`] →
/// 取得 → [`Self::commit_navigation`] の順で呼び、ai は [`Self::latest`] で読む想定。
pub struct NavigationState {
    latest: Mutex<Option<Arc<NavigationResult>>>,
    generation: AtomicU64,
    /// 操作モードの確定結果を同期の失敗で無効にした世代（0 は無し）。[`Self::interactive_lost`] が使う。
    lost_generation: AtomicU64,
    /// `sensitive` の操作があった世代（0 は無し。[`NavigationState::mark_redact_all`]）。
    redact_all_generation: AtomicU64,
    scope: NavigationScope,
    /// この状態の文書を描くブラウザコンテキスト（内側の `None` は既定）。外側の `None` は未指定で、写しを描かせない
    /// （既定として扱わない。`PROF-7`・TASK-116・MS-3）。
    context: Option<Option<String>>,
    /// 確定結果が操作モードでなくなったときに呼ぶ（静的な navigate の開始・操作モードの無効化。引数はその時点の世代）。
    /// [`AppState::new`] が描画層のゲートへつなぎ、操作モードの Servo ホストを止める（TASK-130 の指摘 S-1・
    /// `AISNAP-16`・`AISNAP-20`・MS-11・#1638）。
    left_interactive: std::sync::OnceLock<LeftInteractiveHook>,
    /// 停止の登録がロックの競合を観測したことを知らせる先（テストの同期点。#1650）。
    #[cfg(test)]
    stop_lock_probe: std::sync::OnceLock<std::sync::mpsc::Sender<()>>,
}

/// [`NavigationState`] の `left_interactive` の型。`register` は世代の更新と同じロックの中で呼ぶ（ロックを取らない
/// 処理に限る。登録の前に操作モードの読み込みが割り込まないため）。`drain` はロックの外で呼ぶ（描画ゲートを試す。引数が
/// `true` なら別のスレッドで行い、呼び出し元を待たせない。#1649）。
/// `confirm` は操作モードの確定結果を保存したのと同じロックの中で呼ぶ（ロックを取らない処理に限る。保存から
/// 確定の記録までに次の navigate が割り込まないため）。
struct LeftInteractiveHook {
    register: Box<dyn Fn(NavigationGeneration) + Send + Sync>,
    drain: Box<dyn Fn(bool) + Send + Sync>,
    confirm: Box<dyn Fn(NavigationGeneration) + Send + Sync>,
}

impl Default for NavigationState {
    fn default() -> Self {
        Self::with_initial_generation(0)
    }
}

impl fmt::Debug for NavigationState {
    /// 直近結果の HTML を出さないため、世代と結果の有無だけを出力する。
    /// ロック競合・poison 時に待たないよう `try_lock` で判定する。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let has_result = match self.latest.try_lock() {
            Ok(g) => Some(g.is_some()),
            Err(_) => None,
        };
        f.debug_struct("NavigationState")
            .field("generation", &self.generation.load(Ordering::SeqCst))
            .field("has_result", &has_result)
            .finish_non_exhaustive()
    }
}

impl NavigationState {
    /// 世代 0・結果なしの状態を構築する。写しの撮影と測定には使えない（[`Self::in_context`] で作る）。
    pub fn new() -> Self {
        Self::default()
    }

    /// `context`（`None` は既定）のブラウザコンテキストに属する状態を構築する。写しの撮影と測定は、この値を描画層へ渡す
    /// （[`FrozenCapture::context`]。`PROF-7`・TASK-116・MS-3）。
    pub fn in_context(context: Option<String>) -> Self {
        Self {
            context: Some(context),
            ..Self::default()
        }
    }

    fn with_initial_generation(generation: u64) -> Self {
        Self {
            latest: Mutex::new(None),
            generation: AtomicU64::new(generation),
            lost_generation: AtomicU64::new(0),
            redact_all_generation: AtomicU64::new(0),
            // wrap は実用上起こらない（u64）。起きても scope が重なるだけで安全側（打ち切り過多）。
            scope: NavigationScope(NEXT_NAVIGATION_SCOPE.fetch_add(1, Ordering::Relaxed)),
            context: None,
            left_interactive: std::sync::OnceLock::new(),
            #[cfg(test)]
            stop_lock_probe: std::sync::OnceLock::new(),
        }
    }

    /// 停止を登録するためのロックを取る。テストで同期点があれば、ロックが他で持たれていた（競合を観測した）ときに
    /// 知らせてから待つ（#1650。テスト以外は [`Self::lock`] と同じ）。
    fn lock_for_stop(&self) -> MutexGuard<'_, Option<Arc<NavigationResult>>> {
        #[cfg(test)]
        if let Some(tx) = self.stop_lock_probe.get() {
            match self.latest.try_lock() {
                Ok(guard) => return guard,
                Err(std::sync::TryLockError::Poisoned(p)) => return p.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    let _ = tx.send(());
                }
            }
        }
        self.lock()
    }

    /// 確定結果が操作モードでなくなったことを登録する（フックが無ければ何もしない）。世代を更新したロックの中で呼ぶ。
    fn register_left_interactive(&self, generation: NavigationGeneration) {
        if let Some(hook) = self.left_interactive.get() {
            (hook.register)(generation);
        }
    }

    /// 登録した停止を、描画ゲートが空いていれば行う。ロックの外で呼ぶこと。`detach` なら別のスレッドで行い、止めきるのを
    /// 待たずに戻る（CDP のハンドラが呼ぶ静的な navigate の開始・保存。cli は CDP と AI API を同じ `current_thread` の
    /// ランタイムで動かすため、同期に止めると他の接続も止まる。#1649）。ai の経路（無効化・失敗の知らせ）は既に専用の
    /// スレッドで動くため同期に止める。
    fn drain_left_interactive(&self, detach: bool) {
        if let Some(hook) = self.left_interactive.get() {
            (hook.drain)(detach);
        }
    }

    #[cfg(test)]
    fn with_generation(generation: u64) -> Self {
        Self::with_initial_generation(generation)
    }

    /// この遷移系列の識別子を返す（インスタンスの生存中は不変。TASK-112・`JS-4`）。
    pub fn scope(&self) -> NavigationScope {
        self.scope
    }

    /// 世代番号をインクリメントし、新しい世代を返す。
    ///
    /// `u64` を使い切った場合は wrap せず [`StateError::GenerationExhausted`] を返す。
    ///
    /// 開始時に直近結果（前ページの URL と HTML）も無効化するため、commit されるまでの間
    /// [`Self::latest`] は `None` を返す。
    ///
    /// 世代の更新は結果保存（[`Self::commit_navigation`]）と同じロック内で行う。
    /// ロック無しだと、保存側の世代確認の直後に新しい navigate が始まり、古い結果が
    /// 保存されたうえで `Superseded` も返らない競合が生じる（`CDP-1`）。
    ///
    /// 前の確定結果を消すため、操作モードの Servo ホストを止めるよう描画層へ知らせる（取得の失敗で確定に至らない
    /// 場合も含む。TASK-130 の指摘 S-1・`AISNAP-16`・`AISNAP-20`・MS-11・#1638）。止めるのは別のスレッドで、止めきるのを待たずに
    /// 戻る（#1649）。操作モード同士の navigate はホストを使い続けるため [`Self::begin_interactive_navigation`] を使う。
    pub fn begin_navigation(&self) -> Result<NavigationGeneration, StateError> {
        let next = self.begin_inner(true)?;
        self.drain_left_interactive(true);
        Ok(next)
    }

    /// 操作モードの navigate を始める（`POST /ai/navigate`。TASK-127・`AISNAP-16`・MS-11）。[`Self::begin_navigation`] と
    /// 同じだが、操作モードの Servo ホストを止めない（続く操作モードの読み込みが同じホストを使う。失敗したときは
    /// 呼び出し元が [`AppState::release_failed_interactive`] で止める）。
    pub fn begin_interactive_navigation(&self) -> Result<NavigationGeneration, StateError> {
        self.begin_inner(false)
    }

    fn begin_inner(&self, leave_interactive: bool) -> Result<NavigationGeneration, StateError> {
        let mut guard = if leave_interactive {
            self.lock_for_stop()
        } else {
            self.lock()
        };
        let next = self
            .generation
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| v.checked_add(1))
            .map(|prev| NavigationGeneration(prev.saturating_add(1)))
            .map_err(|_| StateError::GenerationExhausted)?;
        // 前ページの結果を同じロック内で無効化する。残すと、取得中や取得失敗後に
        // `latest()` が古いページを現在の結果として返してしまう（`CDP-1`・`AISNAP-6`）。
        // 世代の払い出しに失敗した場合は状態を変更しない。
        *guard = None;
        if leave_interactive {
            self.register_left_interactive(next);
        }
        Ok(next)
    }

    /// 現在の（最後に開始された）世代を返す。
    pub fn current_generation(&self) -> NavigationGeneration {
        NavigationGeneration(self.generation.load(Ordering::SeqCst))
    }

    /// `generation` が最新のときに限り、結果を HTML・URL 同時に原子的に保存する。
    ///
    /// 後から新しい navigate が始まっていれば [`StateError::Superseded`] を、
    /// 未開始の世代 0 なら [`StateError::NotStarted`] を返し、状態は書き換えない。
    /// `Arc` で渡してよいのは、同じブラウザコンテキストの状態が持つ確定結果だけ（写しの位置を共有する。`PROF-7`・`CDP-8`）。
    pub fn commit_navigation(
        &self,
        generation: NavigationGeneration,
        result: impl Into<Arc<NavigationResult>>,
    ) -> Result<(), StateError> {
        self.replace_if_current(generation, result.into(), false)
    }

    /// `about:blank`（URL は `about:blank`・HTML は空）へ遷移済みの結果を同時に保存する。世代の
    /// 判定は [`Self::commit_navigation`] と同じ。
    ///
    /// 成功時は世代も 1 つ進める。同じ世代で進行中の取得が後から
    /// [`Self::commit_navigation`] しても `Superseded` となり、クリア前のページが復活しない
    /// （`CDP-1`・`AISNAP-6`）。世代を使い切っている場合は [`StateError::GenerationExhausted`]
    /// を返し状態を変更しない。
    ///
    /// `None` を保存しないため、[`Self::latest`] の利用者は「`about:blank` へ遷移済み」
    /// （`Some`・`url() == "about:blank"`）と「取得中・取得失敗で結果なし」（`None`）を区別できる
    /// （`CDP-1`・`AISNAP-6`）。
    pub fn clear_navigation(&self, generation: NavigationGeneration) -> Result<(), StateError> {
        self.replace_if_current(
            generation,
            Arc::new(NavigationResult::new("about:blank", "")),
            true,
        )
    }

    /// 直近の結果を返す。ロック内では `Arc` の clone だけを行い、HTML をコピーしない。
    pub fn latest(&self) -> Option<Arc<NavigationResult>> {
        self.lock().clone()
    }

    /// 直近の結果と、それを保存した時点の世代の組を返す（結果が無ければ `None`）。
    ///
    /// [`Self::latest`] と [`Self::current_generation`] を別々に読むと、その間に新しい navigate が
    /// 始まって食い違った組になりうる。ai の `/ai/snapshot` が応答の `generation` と操作モードの
    /// 差し替え（[`AppState::replace_interactive`]）に使う（`AISNAP-20`・TASK-125）。
    pub fn latest_with_generation(&self) -> Option<(NavigationGeneration, Arc<NavigationResult>)> {
        let (generation, latest) = self.snapshot();
        latest.map(|r| (generation, r))
    }

    /// 操作モードの最初の確定結果を保存する（版 1。世代の判定は [`Self::commit_navigation`] と同じ）。
    /// その世代の結果がまだ無いときだけ保存する。同じ世代に静的な結果が先に入っていたら、または無効にした世代なら
    /// （どちらもホストは止まっている）[`StateError::Superseded`] で断る（#1638）。呼び出し元は [`AppState::commit_interactive`]（操作モードが
    /// 許されているかを確かめる）。
    fn commit_interactive(
        &self,
        generation: NavigationGeneration,
        sync: InteractiveSync,
    ) -> Result<(), StateError> {
        // 保存と同じロックの中で、ホストのページが確定したことを描画ゲートへ記録する（#1638）。
        self.replace_if_current_then(
            generation,
            Arc::new(NavigationResult::from_sync(sync, 1)),
            false,
            true,
            || {
                if let Some(hook) = self.left_interactive.get() {
                    (hook.confirm)(generation);
                }
            },
        )
    }

    /// 操作モードの確定結果を、同期の結果で差し替える（スクリプトを実行しない専用の入口。TASK-124）。
    ///
    /// 世代が最新で、現在の結果が操作モードで、`session` が同じときだけ差し替える。`doc_seq` と URL は
    /// 変わってよい（ページ自身の遷移）。版は 1 上げ、世代は進めない。パースと保存だけで、ページの
    /// スクリプト・`meta refresh` を動かす経路を通らない（試作 (12)）。
    fn replace_interactive(
        &self,
        generation: NavigationGeneration,
        sync: InteractiveSync,
    ) -> Result<(), StateError> {
        let mut guard = self.lock();
        let current = self.current_generation();
        if generation.get() == 0 {
            return Err(StateError::NotStarted);
        }
        if generation != current {
            return Err(StateError::Superseded {
                attempted: generation,
                current,
            });
        }
        let Some(prev) = guard.as_ref().and_then(|r| r.interactive.clone()) else {
            return Err(StateError::NotInteractive);
        };
        if prev.page().session() != sync.page().session() {
            return Err(StateError::SessionMismatch);
        }
        // `sensitive` の操作があった世代では、すべての値を消した結果しか保存しない（1 か所で守る。`AISNAP-17`）。
        if !sync.all_redacted
            && self.redact_all_generation.load(Ordering::SeqCst) == generation.get()
        {
            return Err(StateError::RedactionRequired);
        }
        let revision = prev
            .revision()
            .checked_add(1)
            .ok_or(StateError::GenerationExhausted)?;
        *guard = Some(Arc::new(NavigationResult::from_sync(sync, revision)));
        Ok(())
    }

    /// 操作モードの確定結果を、同期の失敗で無効にする（`AISNAP-20`・`AISNAP-21`・TASK-125）。
    ///
    /// 無効にした後は新しい navigate まで、[`Self::latest`] が `None` を返し
    /// （CDP は文書なし）、[`Self::interactive_lost`] が `true` を返す（ai の `/ai/snapshot` は `session_lost`）。
    /// 世代が最新で現在の結果が操作モードのときだけ無効にする（新しい navigate を壊さない）。呼び出し元は
    /// ai の同期（同期の途中で新しい navigate が始まった場合は呼ばない）。
    pub fn invalidate_interactive(
        &self,
        generation: NavigationGeneration,
    ) -> Result<(), StateError> {
        let mut guard = self.lock();
        let current = self.current_generation();
        if generation != current {
            return Err(StateError::Superseded {
                attempted: generation,
                current,
            });
        }
        if guard
            .as_ref()
            .is_none_or(|r| r.mode() != PageMode::Interactive)
        {
            return Err(StateError::NotInteractive);
        }
        *guard = None;
        self.lost_generation
            .store(generation.get(), Ordering::SeqCst);
        self.register_left_interactive(generation);
        drop(guard);
        self.drain_left_interactive(false);
        Ok(())
    }

    /// `generation` の間、操作モードの同期の結果はすべての入力欄の値を消したものだけを保存する、と印を付ける
    /// （`AISNAP-17`・TASK-128）。呼び出し元は `/ai/act` で、`sensitive` の操作か、
    /// 伏せる対象だった要素への操作を、ホストへ送る前に付ける。新しい navigate で外れる（世代が進むため）。
    /// 世代が最新でなければ [`StateError::Superseded`]。
    ///
    /// 保存済みの操作モードの結果も、同じロックの中で値を全部伏せた写しへ置き換える（版を 1 上げる）。CDP は
    /// 保存済みの結果を直接読むため、次の同期を待つと直前の同期で保存した値が見えてしまう。写しを作れなければ
    /// 印を付けず [`StateError::RedactionRequired`]（呼び出し元は操作を送らない）。
    pub fn mark_redact_all(&self, generation: NavigationGeneration) -> Result<(), StateError> {
        let mut guard = self.lock();
        let current = self.current_generation();
        if generation != current {
            return Err(StateError::Superseded {
                attempted: generation,
                current,
            });
        }
        let redacted = match guard.as_ref() {
            Some(record) => match record.interactive.as_ref() {
                Some(doc) => {
                    let sync = doc
                        .redacted_all(&record.url)
                        .map_err(|_| StateError::RedactionRequired)?;
                    let revision = doc
                        .revision()
                        .checked_add(1)
                        .ok_or(StateError::GenerationExhausted)?;
                    Some(Arc::new(NavigationResult::from_sync(sync, revision)))
                }
                None => None,
            },
            None => None,
        };
        if let Some(r) = redacted {
            *guard = Some(r);
        }
        self.redact_all_generation
            .store(generation.get(), Ordering::SeqCst);
        Ok(())
    }

    /// `generation` に [`Self::mark_redact_all`] の印があるか（ai の同期が、すべての値を消して組み立てるかに使う）。
    pub fn redacts_all(&self, generation: NavigationGeneration) -> bool {
        generation.get() != 0
            && self.redact_all_generation.load(Ordering::SeqCst) == generation.get()
    }

    /// 現在の世代の操作モードの確定結果を [`Self::invalidate_interactive`] で無効にしたか。新しい navigate で
    /// `false` に戻る（世代が進むため）。
    pub fn interactive_lost(&self) -> bool {
        let guard = self.lock();
        self.lost_in(self.current_generation(), guard.as_ref())
    }

    /// [`Self::interactive_lost`] の判定を、ロックを持つ側（[`Self::reserve`] の中）が渡した `current`・`latest` で行う。
    fn lost_in(
        &self,
        current: NavigationGeneration,
        latest: Option<&Arc<NavigationResult>>,
    ) -> bool {
        let lost = self.lost_generation.load(Ordering::SeqCst);
        latest.is_none() && lost != 0 && lost == current.get()
    }

    fn replace_if_current(
        &self,
        generation: NavigationGeneration,
        value: Arc<NavigationResult>,
        advance: bool,
    ) -> Result<(), StateError> {
        self.replace_if_current_then(generation, value, advance, false, || {})
    }

    /// [`Self::replace_if_current`] と同じで、置き換えた後、同じロックの中で `then` を呼ぶ。`only_if_empty` なら、
    /// その世代の結果が既にあるときは置き換えずに [`StateError::Superseded`]。
    fn replace_if_current_then(
        &self,
        generation: NavigationGeneration,
        value: Arc<NavigationResult>,
        advance: bool,
        only_if_empty: bool,
        then: impl FnOnce(),
    ) -> Result<(), StateError> {
        // 世代の判定と置き換えを同じロック内で行い、判定後の割り込みを防ぐ。
        let mut guard = self.lock();
        let current = self.current_generation();
        if generation.get() == 0 {
            return Err(StateError::NotStarted);
        }
        // `only_if_empty`: その世代の結果が既にあれば（同じ世代に先に保存された）、または無効にした世代なら
        // （`invalidate_interactive` でホストも止めた。`AISNAP-20`）置き換えない。
        let refused = only_if_empty
            && (guard.is_some() || self.lost_generation.load(Ordering::SeqCst) == generation.get());
        if generation != current || refused {
            return Err(StateError::Superseded {
                attempted: generation,
                current,
            });
        }
        if advance {
            // ロックを保持しているため、判定から加算までに他の begin は割り込めない。
            self.generation
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| v.checked_add(1))
                .map_err(|_| StateError::GenerationExhausted)?;
        }
        // 静的な結果を保存する（`commit_navigation`・`clear_navigation`）なら、同じロックの中で停止を登録し、ロックの外で
        // 止める（TASK-130 の指摘 S-1・`AISNAP-16`・MS-11・#1638）。前の結果の有無・モードによらない（操作モードの
        // navigate の途中で結果が空でも、ホストは前の世代のまま残る）。止めるホストがあるかと世代の比較は描画ゲートが行う。
        let leaves = value.mode() != PageMode::Interactive;
        *guard = Some(value);
        if leaves {
            self.register_left_interactive(self.current_generation());
        }
        then();
        drop(guard);
        if leaves {
            self.drain_left_interactive(true);
        }
        Ok(())
    }

    /// 世代と直近結果の組を同じロック内で取得する（`RENDER-3`・TASK-38）。
    ///
    /// `begin_navigation` / `replace_if_current` は世代と結果を同じロック内で更新するため、
    /// 食い違った組（新しい世代に古い結果）は観測されない。
    fn snapshot(&self) -> (NavigationGeneration, Option<Arc<NavigationResult>>) {
        self.reserve(|generation, latest| (generation, latest.cloned()))
    }

    /// 停止の登録と描画ゲートの要求の開始を直列化する点（TASK-130 の指摘 S-1・`AISNAP-16`・MS-11・#1638）。
    ///
    /// 操作モードのホストの停止は、どれもこのロックの中で登録する（静的な navigate の開始・静的な結果の保存・
    /// 無効化・操作モードの navigate の失敗〔[`Self::leave_failed_interactive`]〕）。描画ゲートは、ホストへ要求を
    /// 送る直前に、このロックの中で `decide` を評価し（予約）、ロックを放してすぐ送る（[`RenderGate::send_reserved`]）。
    /// 順序は予約の時点で決まる: 停止の登録が先なら、予約は送らないと決める。予約が先なら、その要求は停止より前に
    /// 始まったものとして扱い、停止は要求が終わってからゲートの持ち主が行う（送信中の要求は止めない。実行中の
    /// 要求に停止が来た場合と同じ）。ロックは応答待ちの間は持たないため、navigate は要求の終わりを待たない。
    fn reserve<T>(
        &self,
        decide: impl FnOnce(NavigationGeneration, Option<&Arc<NavigationResult>>) -> T,
    ) -> T {
        let guard = self.lock();
        decide(self.current_generation(), guard.as_ref())
    }

    /// 操作モードの navigate が開始の後に失敗したことを、停止として登録する（登録は [`Self::reserve`] と同じロックの
    /// 中で行い、停止はロックの外で描画ゲートが空いていれば行う）。呼び出し元は [`AppState::release_failed_interactive`]。
    fn leave_failed_interactive(&self, generation: NavigationGeneration) {
        let guard = self.lock_for_stop();
        self.register_left_interactive(generation);
        drop(guard);
        self.drain_left_interactive(false);
    }

    fn lock(&self) -> MutexGuard<'_, Option<Arc<NavigationResult>>> {
        // 書き込みは値全体の置き換えのみで途中状態が無いため、poison は回復して使う。
        self.latest.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// ナビゲーション世代を見て [`Renderer::load`] を挟む内部ゲート（`RENDER-1`・`RENDER-3`・
/// TASK-38。`servo-host-design.md` §3.3）。
///
/// [`AppState`] が内包し、描画系メソッドの呼び出しごとに [`NavigationState`] の世代を
/// 比べる。最後に `load` が成功した世代と異なるときだけ `load` を呼ぶ。`Profile` に依存しない
/// 型として切り出し、3 OS で単体テストできるようにしている。
///
/// `load` から描画までを 1 つのロックで直列化する（設計 §2.4「同時に処理中の要求は 1」）。
/// ロック取得順は「gate → navigation（短時間）」に固定する。`NavigationState` 側は navigation のロックを持ったまま
/// gate を取らず（停止のフックはロックの外で `try_lock` するだけ）、`Renderer` は `AppState` を参照しないため
/// デッドロックも再入も起きない。
/// ホストへ要求を送る経路はすべて [`Self::send_reserved`] を通し、停止の登録との順序を予約の時点で確定させる
/// （[`NavigationState::reserve`]）。予約の後に `begin_navigation` が走った場合、その予約で送る要求は直前のページに
/// 対して行われ、止める・読み直すのは要求が終わった後になる（送信中の要求は止めない）。静的なページは `load` と
/// 描画を 1 回の予約で送る（静的な分岐では操作モードのホストは止めた後で、停止の対象が無い）。次の呼び出しで世代の違いが
/// 検出され再ロードされる。ホストの起動世代（設計 §2.7）の管理は `HostRenderer`（#235）側の責務。
struct RenderGate {
    renderer: Arc<dyn Renderer>,
    /// 最後に `load` が成功した世代。
    loaded: Mutex<Option<NavigationGeneration>>,
    /// 確定結果が操作モードでなくなった世代のうち、まだ止めていない最大のもの（0 は無し）。ゲートを取れた側
    /// （[`Self::drain_released`]・操作モードの読み込み）が下ろす（操作・待機の実行中に CDP の navigate を待たせない）。
    release_pending: AtomicU64,
    /// いまの操作モードの Servo ホストへ読み込んだ世代（0 は無し）。これより古い世代の停止の知らせ（遅れて届いた
    /// もの）では止めない（新しいページのホストを止めないため）。ゲートの中でだけ書く。
    interactive_generation: AtomicU64,
    /// 操作モードの確定結果を保存できた最後の世代（0 は無し。[`NavigationState`] が保存と同じロックの中で書く）。
    /// `interactive_generation` と違えば、いまのホストのページは確定に至っていない（検証・保存に失敗した、または
    /// その途中）。次の操作モードの読み込みはそのホストを使い回さない（TASK-130 の指摘 S-1・#1638）。
    interactive_confirmed: AtomicU64,
    /// 最後に測った写しの要素の値（[`Self::frozen_layout`]。短時間だけ取る）。
    layout: Mutex<Option<(LayoutKey, Arc<FrozenLayout>)>>,
    /// 写しを動かした位置。文書ごとに 1 件で、無い文書は 0（`CDP-8`・#1874。短時間だけ取る）。覚えるのは描画ゲートの中だけ。
    /// ロックの順は [`NavigationState`]・`scrolled`・`layout`。持ったまま、描画ゲートと [`NavigationState`] のロックを取らない。
    scrolled: Mutex<Vec<LayoutKey>>,
    /// 画面の大きさが変わった回数。`scrolled` のロックの中で増やす。測る間に変わって元に戻ったことも見分ける。
    resized: AtomicU64,
    /// 写しの測定を 1 本にまとめるロック。`loaded` より先に取り、`loaded` を持ったまま取らない。
    measuring: Mutex<()>,
    /// [`Self::drain_released_detached`] が作ったスレッド（テストが終わりを待つため）。
    #[cfg(test)]
    detached: Mutex<Vec<std::thread::JoinHandle<()>>>,
}

/// 測った値がどの文書・どの画面の大きさ・写しのどの位置のものか（`CDP-8`・#1790・#1874）。
///
/// 文書は確定結果そのものの同一性で見る（世代の番号は [`NavigationState`] ごとに重なるため、番号だけでは別の
/// ブラウザコンテキストの値を返しうる）。`Weak` は確保した場所を残すため、別の結果が同じ位置に来ない。
/// 前提: 確定結果は同じブラウザコンテキストの [`NavigationState`] にしか入らない（文書が決まれば、描いたコンテキストも決まる。`PROF-7`）。
pub(crate) struct LayoutKey {
    document: Weak<NavigationResult>,
    viewport: (u32, u32),
    scroll: [u32; 2],
    /// 鍵を作ったときの `RenderGate::resized`。照合には使わず、測る前に古い鍵を断るのに使う。
    resized: u64,
}

impl LayoutKey {
    fn same(&self, other: &Self) -> bool {
        self.document.ptr_eq(&other.document)
            && self.viewport == other.viewport
            && self.scroll == other.scroll
    }
}

/// `all` から `document` を `viewport` で描くときの位置を返す。無ければ 0。
fn scroll_of(
    all: &[LayoutKey],
    document: &Weak<NavigationResult>,
    viewport: (u32, u32),
) -> [u32; 2] {
    all.iter()
        .find(|k| k.document.ptr_eq(document) && k.viewport == viewport)
        .map_or([0, 0], |k| k.scroll)
}

/// 写しを撮る・測ってよい確定文書を返す（TASK-135・`CDP-8`）。[`NavigationState::reserve`] の中で呼ぶ。
/// `expected` を渡したら、確定文書がそれでなければ [`RenderError::Stale`]（遷移の後の文書を測らない）。
fn frozen_source(
    nav: &NavigationState,
    generation: NavigationGeneration,
    latest: Option<&Arc<NavigationResult>>,
    expected: Option<&Arc<NavigationResult>>,
) -> Result<Arc<NavigationResult>, RenderError> {
    let latest = latest.ok_or(RenderError::PageNotLoaded)?;
    // 印は操作モードに限らず断る（静的な文書でも、伏せた世代の画素と値を出さない側に倒す）。
    if nav.redacts_all(generation) {
        return Err(RenderError::Redacted);
    }
    // 操作モードの文書は撮らない（ページのスクリプトが動いている文書を止めて描くと、今の画面と変わる）。
    if latest.mode() != PageMode::Static {
        return Err(RenderError::NotCapturable);
    }
    if expected.is_some_and(|e| !Arc::ptr_eq(e, latest)) {
        return Err(RenderError::Stale);
    }
    Ok(Arc::clone(latest))
}

impl RenderGate {
    fn new(renderer: Arc<dyn Renderer>) -> Self {
        Self {
            renderer,
            loaded: Mutex::new(None),
            release_pending: AtomicU64::new(0),
            interactive_generation: AtomicU64::new(0),
            interactive_confirmed: AtomicU64::new(0),
            layout: Mutex::new(None),
            scrolled: Mutex::new(Vec::new()),
            resized: AtomicU64::new(0),
            measuring: Mutex::new(()),
            #[cfg(test)]
            detached: Mutex::new(Vec::new()),
        }
    }

    /// 確定結果が操作モードでなくなったことを、停止の保留に登録する（TASK-130 の指摘 S-1・`AISNAP-16`・`AISNAP-20`・
    /// MS-11・#1638）。ロックを取らない。[`NavigationState`] のフックから、そのロックの中で呼ばれる（予約との順序を
    /// 確定させるため。[`NavigationState::reserve`]）。止めるのは [`Self::drain_released`]（ゲートが空いていればすぐ、
    /// 使用中なら使い終わった時点。[`Renderer::release_interactive`]）。
    fn register_release(&self, generation: NavigationGeneration) {
        self.release_pending
            .fetch_max(generation.get(), Ordering::SeqCst);
    }

    /// 保留中の停止を、ゲートを取れれば行う。取れなければ、いまの使用者が使い終わった後に行う。
    fn drain_released(&self) {
        while self.release_pending.load(Ordering::SeqCst) != 0 {
            let _gate = match self.loaded.try_lock() {
                Ok(g) => g,
                Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => return,
            };
            self.take_release_locked();
        }
    }

    /// [`Self::drain_released`] を別のスレッドで行い、止めきるのを待たずに戻る（#1649。呼び出し元は CDP のハンドラ）。
    ///
    /// 止めるのはゲートを取れたスレッドだけで、止めている間はゲートを持ち続ける。ホストを起動・要求する経路はすべて
    /// ゲートを取ってから保留中の停止を先に下ろす（[`Self::take_release_locked`]・[`Self::send_reserved`]）ため、次の
    /// ホストの起動は旧ホストの回収の後になる（同時に動くホストは 1 つ。#1641 で別スレッドの停止をやめたのは、ゲートの
    /// 外で落としていたため）。いまのホストに効く停止が無ければスレッドを作らない（ゲートの持ち主が使い終わった時点で
    /// 下ろす）。スレッドを作れなければ、その場で止める（ホストを残さない）。
    fn drain_released_detached(self: &Arc<Self>) {
        if !self.release_applies() {
            return;
        }
        let gate = Arc::clone(self);
        match std::thread::Builder::new()
            .name("fandhe-release-interactive".into())
            .spawn(move || gate.drain_released())
        {
            #[cfg(test)]
            Ok(h) => self
                .detached
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(h),
            #[cfg(not(test))]
            Ok(_) => {}
            Err(_) => self.drain_released(),
        }
    }

    /// [`Self::drain_released_detached`] が作ったスレッドの終わりを待つ（テスト用）。
    #[cfg(test)]
    fn join_detached(&self) {
        let handles =
            std::mem::take(&mut *self.detached.lock().unwrap_or_else(PoisonError::into_inner));
        for h in handles {
            h.join().expect("detached release");
        }
    }

    /// ゲートを持った状態で保留を取り出し、止めるべきなら止める。保留の世代が、いまのホストを読み込んだ世代以上の
    /// ときだけ止める（操作モードを抜けたのはそのホストの後。遅れて届いた古い知らせでは、新しいホストを止めない）。
    fn take_release_locked(&self) {
        let pending = self.release_pending.swap(0, Ordering::SeqCst);
        let held = self.interactive_generation.load(Ordering::SeqCst);
        // 操作モードのホストを読み込んでいなければ（0）止めるものが無い。
        if pending != 0 && held != 0 && pending >= held {
            self.interactive_generation.store(0, Ordering::SeqCst);
            self.renderer.release_interactive();
        }
    }

    /// 必要なら `load` を呼んでから `f` を実行する。使い終わったら保留中の停止を行う。
    fn with_page<T>(
        &self,
        nav: &NavigationState,
        f: impl FnOnce(&dyn Renderer) -> Result<T, RenderError>,
    ) -> Result<T, RenderError> {
        self.with_page_checked(nav, false, |r, _, _| f(r))
    }

    /// [`Self::with_page`] と同じで、`f` に予約の中で確定した世代とモードを渡す。`refuse_redacted` なら、予約の中で
    /// 操作モードかつ [`NavigationState::mark_redact_all`] の印がある世代を、ホストへ送らずに
    /// [`RenderError::Redacted`] で断る（撮影。`AISNAP-17`・`RENDER-9`・TASK-134・MS-12・#1624）。印は予約と同じロックの中で付き、
    /// `/ai/act` の入力はこのゲートを待ってから送られるため、「印なしで予約 → 入力 → 撮影」の順は起きない。
    fn with_page_checked<T>(
        &self,
        nav: &NavigationState,
        refuse_redacted: bool,
        f: impl FnOnce(&dyn Renderer, NavigationGeneration, PageMode) -> Result<T, RenderError>,
    ) -> Result<T, RenderError> {
        let r = self.with_page_locked(nav, refuse_redacted, f);
        self.drain_released();
        r
    }

    /// 必要なら `load` を呼んでから `f` を実行する（ゲートを持つ間の本体）。
    ///
    /// ページが無い（結果が `None`）ときは [`RenderError::PageNotLoaded`] を返し、前のページの
    /// 描画を返さない（fail-closed）。`load` が失敗したら世代を記録せず、そのエラーを返す
    /// （次の呼び出しで再試行する）。
    fn with_page_locked<T>(
        &self,
        nav: &NavigationState,
        refuse_redacted: bool,
        f: impl FnOnce(&dyn Renderer, NavigationGeneration, PageMode) -> Result<T, RenderError>,
    ) -> Result<T, RenderError> {
        // 書き込みは値全体の置き換えのみで途中状態が無いため、poison は回復して使う。
        let mut loaded = self.loaded.lock().unwrap_or_else(PoisonError::into_inner);
        self.send_reserved(
            nav,
            |generation, latest| {
                let redacted = refuse_redacted
                    && latest.is_some_and(|l| l.mode() == PageMode::Interactive)
                    && nav.redacts_all(generation);
                (generation, latest.cloned(), redacted)
            },
            |(generation, latest, redacted), renderer| {
                let Some(latest) = latest else {
                    return Err(RenderError::PageNotLoaded);
                };
                if redacted {
                    return Err(RenderError::Redacted);
                }
                // 操作モードのページはホストが保っている。静的な `load` で読み直すと入力・遷移の状態が
                // 失われるため呼ばない（ホストが居なくなっていれば描画実装が `SessionLost` を返す。TASK-124）。
                if latest.mode() == PageMode::Interactive {
                    return f(renderer, generation, PageMode::Interactive);
                }
                if *loaded != Some(generation) {
                    // 静的な読み込みは操作モードのホストを止める。保留中の停止があれば先に下ろし、止める経路を一つにする
                    // （落ちていたホストを失敗に数える差し替えを通す。#1638）。
                    self.take_release_locked();
                    renderer.load(&PageRef::new(latest.url()))?;
                    *loaded = Some(generation);
                }
                f(renderer, generation, latest.mode())
            },
        )
    }

    /// 今の確定文書の写しを、スクリプトを走らせずに描いて撮る（[`AppState::capture_frozen_screenshot`] の本体。TASK-135・
    /// `CDP-8`。設計 `cdp-screenshot-frozen-render.md`「撮る流れ」の 2〜9）。予約から撮影までゲートを持ち続ける。
    fn capture_frozen(
        &self,
        nav: &NavigationState,
        area: FrozenArea,
        viewport: Option<(u32, u32)>,
    ) -> Result<CapturedScreenshot, RenderError> {
        let (screenshot, generation) = self.with_frozen(
            nav,
            None,
            area,
            viewport,
            None,
            |renderer, capture, check| renderer.capture_frozen_screenshot(capture, check),
        )?;
        Ok(CapturedScreenshot {
            screenshot,
            generation,
            mode: PageMode::Static,
        })
    }

    /// 今の確定文書の写しの要素を測る（[`AppState::frozen_layout`] の本体。`CDP-8`・#1790）。
    ///
    /// 覚えた値を返すときも、伏せた世代・操作モードの文書は毎回断る。同時に来た測定は先の 1 本の結果を待って使う
    /// （失敗したら次の呼び出しが測り直す）。測る間に文書・画面の大きさ・写しの位置が変わったら [`RenderError::Stale`]。
    /// `expected` を渡したら、今の確定文書がそれでなければ測らずに [`RenderError::Stale`]。
    fn frozen_layout(
        &self,
        nav: &NavigationState,
        expected: Option<&Arc<NavigationResult>>,
        refresh: bool,
    ) -> Result<Arc<FrozenLayout>, RenderError> {
        let key = self.layout_key(nav, expected)?;
        let before = self.remembered(&key);
        if let (false, Some(layout)) = (refresh, &before) {
            return Ok(Arc::clone(layout));
        }
        self.measure_layout(nav, expected, key, before)
    }

    /// `key` で測った値を覚えていれば返す。
    fn remembered(&self, key: &LayoutKey) -> Option<Arc<FrozenLayout>> {
        let layout = self.layout.lock().unwrap_or_else(PoisonError::into_inner);
        layout
            .as_ref()
            .filter(|(k, _)| k.same(key))
            .map(|(_, l)| Arc::clone(l))
    }

    /// [`Self::frozen_layout`] の後半。`key` の大きさで測る。`before` は呼び出し元が先に見た覚えた値。
    fn measure_layout(
        &self,
        nav: &NavigationState,
        expected: Option<&Arc<NavigationResult>>,
        key: LayoutKey,
        before: Option<Arc<FrozenLayout>>,
    ) -> Result<Arc<FrozenLayout>, RenderError> {
        let remembered = || self.remembered(&key);
        let _one = self
            .measuring
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let layout = match remembered() {
            // 待つ間に先の 1 本が測り終えた。
            Some(l) if !before.is_some_and(|b| Arc::ptr_eq(&b, &l)) => l,
            _ => {
                // 古い鍵なら、新しい条件で覚えた値を消さず、描かずに断る。
                self.key_unchanged(nav, expected, &key)?;
                // 測り直しに失敗したとき、前の値を残さない。
                *self.layout.lock().unwrap_or_else(PoisonError::into_inner) = None;
                let (layout, _) = self.with_frozen(
                    nav,
                    expected,
                    FrozenArea::Viewport,
                    Some(key.viewport),
                    None,
                    |renderer, capture, check| {
                        let layout = renderer.measure_frozen(capture, check)?;
                        // 覚えた位置を再現できなければ、別の位置の値を返さない。
                        match layout.scroll() == Some(capture.scroll) {
                            true => Ok(layout),
                            false => Err(RenderError::Stale),
                        }
                    },
                )?;
                Arc::new(layout.at_viewport(key.viewport))
            }
        };
        if !self.layout_key(nav, expected)?.same(&key) {
            return Err(RenderError::Stale);
        }
        *self.layout.lock().unwrap_or_else(PoisonError::into_inner) =
            Some((key, Arc::clone(&layout)));
        Ok(layout)
    }

    /// `key` を作った後に、文書・画面の大きさ（[`Self::set_viewport`] での変更）・写しの位置が変わっていなければ `Ok`。
    /// 変わっていれば [`RenderError::Stale`]。画面の大きさは読み直さない（`SEC-2`）。
    fn key_unchanged(
        &self,
        nav: &NavigationState,
        expected: Option<&Arc<NavigationResult>>,
        key: &LayoutKey,
    ) -> Result<(), RenderError> {
        nav.reserve(|generation, latest| {
            let document = frozen_source(nav, generation, latest, expected)?;
            let all = self.scrolled.lock().unwrap_or_else(PoisonError::into_inner);
            match std::ptr::eq(key.document.as_ptr(), Arc::as_ptr(&document))
                && self.resized.load(Ordering::SeqCst) == key.resized
                && scroll_of(&all, &key.document, key.viewport) == key.scroll
            {
                true => Ok(()),
                false => Err(RenderError::Stale),
            }
        })
    }

    /// `document` の写しを `to` へ動かして測り、`index` 番目の要素が収まれば、実際の位置と実測値を覚えて返す（`CDP-8`・#1874）。
    ///
    /// - 前提: `from` は動かす前の実測値。今の画面の大きさと位置で測ったものでなければ [`RenderError::Stale`]
    /// - 収まらない・実際の位置が小数・動かせない旧ホストなら `None` で、位置も覚えた値も変えない（`from` がまだ使える）
    /// - `document` が今の確定文書でない・測る間に文書か画面の大きさか位置が変わったら、測定の成否によらず [`RenderError::Stale`]
    fn scroll_frozen(
        &self,
        nav: &NavigationState,
        document: &Arc<NavigationResult>,
        from: &FrozenLayout,
        index: usize,
        to: [u32; 2],
    ) -> Result<Option<Arc<FrozenLayout>>, RenderError> {
        let _one = self
            .measuring
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let resized = self.resized.load(Ordering::SeqCst);
        let key = self.layout_key(nav, Some(document))?;
        if !from.measured_at(key.viewport, key.scroll) {
            return Err(RenderError::Stale);
        }
        self.with_frozen(
            nav,
            Some(document),
            FrozenArea::Viewport,
            Some(key.viewport),
            Some(to),
            |renderer, capture, check| {
                let measured = renderer.measure_frozen(capture, check);
                // 測った後の出口は、失敗も含めてすべてこの確認を通す。覚えるのも同じロックの中で、後に断る確認を置かない。
                nav.reserve(|generation, latest| {
                    frozen_source(nav, generation, latest, Some(document))?;
                    let mut all = self.scrolled.lock().unwrap_or_else(PoisonError::into_inner);
                    if self.resized.load(Ordering::SeqCst) != resized
                        || self.renderer.viewport() != Some(key.viewport)
                        || scroll_of(&all, &key.document, key.viewport) != key.scroll
                    {
                        return Err(RenderError::Stale);
                    }
                    let layout = match measured {
                        Ok(l) => l.at_viewport(key.viewport),
                        Err(RenderError::Unsupported) => return Ok(None),
                        Err(e) => return Err(e),
                    };
                    let scroll = match layout.scroll() {
                        Some(at) if layout.in_viewport(index) == Some(true) => at,
                        _ => return Ok(None),
                    };
                    let moved = || LayoutKey {
                        document: Weak::clone(&key.document),
                        viewport: key.viewport,
                        scroll,
                        resized: key.resized,
                    };
                    all.retain(|k| {
                        k.document.strong_count() > 0 && !k.document.ptr_eq(&key.document)
                    });
                    all.push(moved());
                    let layout = Arc::new(layout);
                    *self.layout.lock().unwrap_or_else(PoisonError::into_inner) =
                        Some((moved(), Arc::clone(&layout)));
                    Ok(Some(layout))
                })
            },
        )
        .map(|(layout, _)| layout)
    }

    /// [`AppState::frozen_moved_of`] の本体。撮影を断る文書と、大きさが分からないときは動いていない。
    fn frozen_moved(&self, nav: &NavigationState) -> bool {
        self.layout_key(nav, None).is_ok_and(|k| k.scroll != [0, 0])
    }

    /// [`AppState::set_viewport`] の本体。位置を覚える側（[`Self::scroll_frozen`]）と同じロックの中で、大きさを変えて位置を消す。
    fn set_viewport(&self, width: u32, height: u32) -> Result<(), RenderError> {
        let mut all = self.scrolled.lock().unwrap_or_else(PoisonError::into_inner);
        let before = self.renderer.viewport();
        self.renderer.set_viewport(width, height)?;
        if before != Some((width, height)) {
            self.resized.fetch_add(1, Ordering::SeqCst);
            all.clear();
        }
        Ok(())
    }

    /// すべての文書の位置を 0 に戻す。
    fn forget_scroll(&self) {
        self.scrolled
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// `document` を `viewport` で描くときのキー（覚えた位置を含む）。
    fn key_of(&self, document: &Arc<NavigationResult>, viewport: (u32, u32)) -> LayoutKey {
        let document = Arc::downgrade(document);
        let all = self.scrolled.lock().unwrap_or_else(PoisonError::into_inner);
        LayoutKey {
            scroll: scroll_of(&all, &document, viewport),
            document,
            viewport,
            resized: self.resized.load(Ordering::SeqCst),
        }
    }

    /// いま測ってよい文書と画面の大きさ。測れない文書は撮影と同じエラーで、大きさが分からなければ
    /// [`RenderError::ViewportMismatch`] で断る。文書が `expected` でなければ [`RenderError::Stale`]。描画ゲートは待たない。
    fn layout_key(
        &self,
        nav: &NavigationState,
        expected: Option<&Arc<NavigationResult>>,
    ) -> Result<LayoutKey, RenderError> {
        let document =
            nav.reserve(|generation, latest| frozen_source(nav, generation, latest, expected))?;
        // 大きさより先に読む（間で変われば、測る前の確かめで断る側に倒れる）。
        let resized = self.resized.load(Ordering::SeqCst);
        let viewport = self
            .renderer
            .viewport()
            .ok_or(RenderError::ViewportMismatch)?;
        Ok(LayoutKey {
            resized,
            ..self.key_of(&document, viewport)
        })
    }

    /// 写しの検査と予約をして `f`（撮影か測定）を呼び、結果と予約した世代を返す（TASK-135・`CDP-8`・#1790）。
    /// `f` には描画層・写し・木の比較を渡す。
    ///
    /// 写しは `to` へ動かす。`None` なら文書ごとに覚えた位置（ページ全体と、大きさを指定しない撮影は 0。`CDP-8`・#1874）。
    /// 位置を再現できない・撮影を断ったときは、覚えた位置を 0 に戻す。予約した文書が `expected` でなければ [`RenderError::Stale`]。
    fn with_frozen<T>(
        &self,
        nav: &NavigationState,
        expected: Option<&Arc<NavigationResult>>,
        area: FrozenArea,
        viewport: Option<(u32, u32)>,
        to: Option<[u32; 2]>,
        f: impl FnOnce(
            &dyn Renderer,
            &FrozenCapture,
            &mut dyn FnMut(&FrozenDom) -> Result<(), RenderError>,
        ) -> Result<T, RenderError>,
    ) -> Result<(T, NavigationGeneration), RenderError> {
        let r = {
            let mut loaded = self.loaded.lock().unwrap_or_else(PoisonError::into_inner);
            self.send_reserved(
                nav,
                |generation, latest| (generation, frozen_source(nav, generation, latest, expected)),
                |(generation, latest), renderer| {
                    let latest = latest?;
                    let context = nav.context.clone().ok_or(RenderError::NotCapturable)?;
                    // 確定結果は丸ごと置き換わるだけで、この `Arc` の HTML は変わらない。検査と描画は同じ写しを使う（T-1）。
                    // 伏せる欄の値は予約の中で空にし、検査・ホストとの照合・描画は空にした後の写しで行う（`RENDER-9`・#1963）。
                    let html = crate::frozen::blank_copy(latest.html())?.html;
                    let tree_a = crate::frozen::inspect_copy(&html)?;
                    self.take_release_locked();
                    // 操作モードのページがホストに残っていれば、閉じさせずに断る（`nav` が共有の状態でないとき。`AISNAP-16`）。
                    if self.interactive_generation.load(Ordering::SeqCst) != 0 {
                        return Err(RenderError::NotCapturable);
                    }
                    // ここから先は描画層が今のページを閉じうる。どう終わっても、次の描画系の呼び出しで読み直させる
                    // （検査で断ったときも、写しのページはホストが次の要求の前に閉じる）。
                    *loaded = None;
                    // 大きさの指定が無ければ 0x0 になり、どの覚えた位置にも当たらない。
                    let key = self.key_of(&latest, viewport.unwrap_or_default());
                    let scroll = match (to, area) {
                        (Some(to), _) => to,
                        (None, FrozenArea::FullPage) => [0, 0],
                        (None, _) => key.scroll,
                    };
                    // 描く位置と同じ値で直す。予約の前に直すと、間に位置が変わったとき別の範囲が写る。
                    let area = match viewport {
                        Some(v) => area.in_viewport(scroll, v),
                        None => Some(area),
                    }
                    .ok_or(RenderError::InvalidParams)?;
                    let capture = FrozenCapture::new(latest.url(), html, area)
                        .with_viewport(viewport)
                        .with_context(context)
                        .with_scroll(scroll);
                    let r = f(renderer, &capture, &mut |dom| {
                        crate::frozen::compare(&tree_a, dom)
                    });
                    if let Err(RenderError::Stale | RenderError::NotCapturable) = r {
                        self.scrolled
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .retain(|k| !k.document.ptr_eq(&key.document));
                    }
                    r.map(|t| (t, generation))
                },
            )
        };
        self.drain_released();
        r
    }

    /// ホストへ要求を送る経路はすべてここを通す（TASK-130 の指摘 S-1・`AISNAP-16`・MS-11・#1638）。ゲートを持った
    /// 状態で呼ぶ。[`NavigationState::reserve`] の中で `decide` を評価し（予約。停止の登録と同じロック）、その結果を
    /// 受けて `send` がすぐ続けて要求を送るか決める。予約と送信の間に停止の登録を待つ処理を挟まないため、停止の登録が
    /// 予約より先なら `send` は送らないと決められ、後なら停止は要求が終わってからゲートの持ち主が行う。
    ///
    /// 予約の中で、いまのホストに効く保留中の停止（ゲートの使用中に登録されたもの）があれば予約を取り消し、ゲートの
    /// 中で止めてから予約し直す（止めると決まったホストへ送らない・新しい世代がそのホストを引き継いで停止を捨てない）。
    /// 止めるたびに保留は空になるため、繰り返すのは登録が続く間だけ。
    fn send_reserved<U, T>(
        &self,
        nav: &NavigationState,
        decide: impl Fn(NavigationGeneration, Option<&Arc<NavigationResult>>) -> U,
        send: impl FnOnce(U, &dyn Renderer) -> T,
    ) -> T {
        loop {
            let reserved = nav.reserve(|generation, latest| {
                (!self.release_applies()).then(|| decide(generation, latest))
            });
            match reserved {
                Some(u) => return send(u, self.renderer.as_ref()),
                None => self.take_release_locked(),
            }
        }
    }

    /// 保留中の停止が、いまのホスト（操作モードで読み込んだ世代）に効くか。
    fn release_applies(&self) -> bool {
        let pending = self.release_pending.load(Ordering::SeqCst);
        let held = self.interactive_generation.load(Ordering::SeqCst);
        pending != 0 && held != 0 && pending >= held
    }

    /// 操作モードのページだけに `f` を実行する（TASK-129・`AISNAP-18`・MS-11）。描画系と同じロックの中で、最新の
    /// 確定結果が `generation` の操作モードのものかを予約で確かめ（[`Self::send_reserved`]）、違えば描画層を呼ばずに
    /// [`RenderError::Stale`]（確認の後に静的な navigate が確定しても、その静的ページを読み込んで古い文書向けの要求を
    /// 送らない）。その世代の確定結果を無効にした後なら [`RenderError::SessionLost`]。`page` を渡したら、確定結果に
    /// 保存した文書のページ識別子とも一致を求める（同じホストを使い続ける操作モード同士の遷移で、新しい世代と古い
    /// 文書の識別子を組んだ要求を送らない）。要求の間に登録された停止は、
    /// 使い終わった時点で行う（TASK-130（MS-11）の指摘 S-1・#1638）。
    fn with_interactive<T>(
        &self,
        nav: &NavigationState,
        generation: NavigationGeneration,
        page: Option<&InteractivePageId>,
        f: impl FnOnce(&dyn Renderer) -> Result<T, RenderError>,
    ) -> Result<T, RenderError> {
        let loaded = self.loaded.lock().unwrap_or_else(PoisonError::into_inner);
        self.with_interactive_locked(loaded, nav, generation, page, f)
    }

    /// [`Self::with_interactive`] の待たない入口（#1709・`AISNAP-18`・TASK-129・MS-11）。ゲートを `try_lock` で 1 回だけ
    /// 取りにいき、使用中なら予約もホストへの要求もせずに [`RenderError::Busy`]（ゲートを一度も持たないため、停止の保留は
    /// 持ち主が使い終わった時点で行う）。取れたら [`Self::with_interactive`] と同じ本体を通す。期限は呼び出し側が持つ。
    /// 待たないのはゲートの取得だけで、取れた後の本体（ナビゲーションのロック・ホストの応答待ち・保留中の停止）は同期で
    /// 行い、呼び出し側の期限は効かない（#1717）。
    fn try_with_interactive<T>(
        &self,
        nav: &NavigationState,
        generation: NavigationGeneration,
        page: Option<&InteractivePageId>,
        f: impl FnOnce(&dyn Renderer) -> Result<T, RenderError>,
    ) -> Result<T, RenderError> {
        let loaded = match self.loaded.try_lock() {
            Ok(g) => g,
            // 書き込みは値全体の置き換えのみで途中状態が無いため、poison は回復して使う。
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
            Err(TryLockError::WouldBlock) => return Err(RenderError::Busy),
        };
        self.with_interactive_locked(loaded, nav, generation, page, f)
    }

    /// [`Self::with_interactive`]・[`Self::try_with_interactive`] の、ゲートを取った後の本体。ゲートを離してから
    /// [`Self::drain_released`] を通す。
    fn with_interactive_locked<T>(
        &self,
        loaded: MutexGuard<'_, Option<NavigationGeneration>>,
        nav: &NavigationState,
        generation: NavigationGeneration,
        page: Option<&InteractivePageId>,
        f: impl FnOnce(&dyn Renderer) -> Result<T, RenderError>,
    ) -> Result<T, RenderError> {
        let r = {
            let _loaded = loaded;
            self.send_reserved(
                nav,
                |g, latest| {
                    let current = g == generation
                        && latest.is_some_and(|l| {
                            l.mode() == PageMode::Interactive
                                && page
                                    .is_none_or(|p| l.interactive().is_some_and(|d| d.page() == p))
                        });
                    if current {
                        Ok(())
                    } else if g == generation && nav.lost_in(g, latest) {
                        Err(RenderError::SessionLost)
                    } else {
                        Err(RenderError::Stale)
                    }
                },
                |current, renderer| current.and_then(|()| f(renderer)),
            )
        };
        self.drain_released();
        r
    }

    /// 操作モードでページを読み込み、続けて DOM を取得する（TASK-127・`AISNAP-16`）。
    ///
    /// 描画系と同じロックの中で、`generation` が最新かを予約で確かめてから `load_interactive`・`dom_snapshot` を
    /// 送る（[`Self::send_reserved`]）。追い越された navigate がホストのページを差し替えて、勝った世代の確定結果へ
    /// 別のページが入ることを防ぐ（後から始まった navigate は、このロックを待ってから自分のページを読む）。
    /// 静的モードの読み込みの記録は捨てる（ホストの静的なページは、この読み込みで無くなるため）。
    fn load_interactive(
        &self,
        nav: &NavigationState,
        generation: NavigationGeneration,
        page: &PageRef,
    ) -> Result<(InteractivePageLoad, HostDomSnapshot), InteractiveLoadError> {
        let r = self.load_interactive_locked(nav, generation, page);
        self.drain_released();
        r
    }

    fn load_interactive_locked(
        &self,
        nav: &NavigationState,
        generation: NavigationGeneration,
        page: &PageRef,
    ) -> Result<(InteractivePageLoad, HostDomSnapshot), InteractiveLoadError> {
        let mut loaded = self.loaded.lock().unwrap_or_else(PoisonError::into_inner);
        // 操作モードを抜けた後の古いホストを使い回さない（保留があれば止めてから読み込む。#1638）。
        self.take_release_locked();
        // 追い越された世代か、同じ世代に静的な結果が先に保存されていたら、または無効にした世代なら、ホストへ要求を
        // 送らない（どれも後の確定は断られる〔`commit_interactive`〕ため、読み込む意味が無い。`AISNAP-20`）。
        // 無効にした印は予約と同じロックの中で書かれる。
        let awaiting = move |current: NavigationGeneration,
                             latest: Option<&Arc<NavigationResult>>| {
            current == generation
                && latest.is_none()
                && nav.lost_generation.load(Ordering::SeqCst) != generation.get()
        };
        if !nav.reserve(awaiting) {
            return Err(InteractiveLoadError::Superseded);
        }
        // 確定に至っていないページのホストも使い回さない（失敗の知らせより先にこの読み込みがゲートを取った場合。
        // 知らせの順序に頼らない。#1638）。追い越された読み込みは上で戻り、後の世代のホストを止めない。
        let held = self.interactive_generation.load(Ordering::SeqCst);
        if held != 0 && held != self.interactive_confirmed.load(Ordering::SeqCst) {
            self.interactive_generation.store(0, Ordering::SeqCst);
            self.renderer.release_interactive();
        }
        // 止めている間に後の navigate が始まった・静的な結果が保存されたら、新しいホストを起動しない（#1638）。
        let load = self.send_reserved(nav, awaiting, |ok, renderer| {
            if !ok {
                return Err(InteractiveLoadError::Superseded);
            }
            // 静的なページの読み込みの記録は、ホストの静的なページを差し替えるこの時点で捨てる（追い越された要求が、
            // 後から確定した静的なページの記録を消さない）。
            *loaded = None;
            // 読み込みを始めた時点で、ホストはこの世代のもの（途中で失敗しても、後の停止の知らせで止める対象になる）。
            self.interactive_generation
                .store(generation.get(), Ordering::SeqCst);
            // ここから写しの撮影を断るため、写しの位置も戻す（`CDP-8`・#1874）。
            self.forget_scroll();
            renderer
                .load_interactive(page)
                .map_err(InteractiveLoadError::Render)
        })?;
        // 読み込みの間に後の navigate が始まった・同じ世代に静的な結果が保存されたら、止めると決まったホストへ続けて
        // 要求を送らない（停止はゲートを出た後の drain が行う。TASK-130 の指摘 S-1・#1638）。
        let snapshot = self.send_reserved(nav, awaiting, |ok, renderer| {
            if !ok {
                return Err(InteractiveLoadError::Superseded);
            }
            renderer
                .dom_snapshot()
                .map_err(InteractiveLoadError::Render)
        })?;
        Ok((load, snapshot))
    }
}

/// [`AppState::capture_screenshot`] の結果（`RENDER-9`・TASK-134・MS-12・#1624）。世代とモードは、撮影を送った描画ゲートの予約の中で
/// 確定した値（`RENDER-9` の「どちらのモードかを応答に構造化して含める」に使う）。
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct CapturedScreenshot {
    /// 撮影した画像。
    pub screenshot: Screenshot,
    /// 撮影したページの世代。
    pub generation: NavigationGeneration,
    /// 撮影したページのモード。
    pub mode: PageMode,
}

/// 操作モードの読み込み（[`AppState::load_interactive`]）の失敗（TASK-127・`AISNAP-16`・`AISNAP-21`）。
#[derive(Debug)]
#[non_exhaustive]
pub enum InteractiveLoadError {
    /// 操作モードが許されていない（設定キー `[rendering] interactive` が `false`・省略。`AISNAP-16`・`AISNAP-21`・TASK-131・MS-11）。ホストを起動しない。
    NotAllowed,
    /// 読み込みの前、または読み込みと DOM の取得の間に、後から新しい navigate が始まった、または同じ世代に静的な
    /// 結果が保存された。`dom_snapshot` を送っていない。
    Superseded,
    /// 描画実装の失敗。
    Render(RenderError),
}

impl fmt::Display for InteractiveLoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAllowed => f.write_str("interactive mode is not allowed"),
            Self::Superseded => f.write_str("navigation superseded by a newer navigation"),
            Self::Render(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for InteractiveLoadError {}

/// CDP ルータと AI API ルータが共有する共通状態（`CDP-1`・`AISNAP-6`）。
///
/// `Clone` は実装しない。共有は常に `Arc<AppState>` で行い、単一インスタンスであることを
/// 型の上で保つ（`AISNAP-6`）。1 つの `AppState` は 1 つの [`Profile`] に対応し、
/// プロファイル間でデータを共有する経路は持たない（`PROF-1`）。
/// `launch --allowed-target` の起動だけは AI API 用の別インスタンスがある（モジュール doc の「例外」）。
pub struct AppState {
    navigation: NavigationState,
    /// 操作モードを許すか（既定 false。設定キー `[rendering] interactive` を cli が [`AppState::with_interactive`]
    /// で渡す。`AISNAP-16`・`AISNAP-21`・TASK-124・TASK-131・MS-11）。
    interactive_allowed: bool,
    profile: Arc<Profile>,
    profile_fetcher: Option<Fetcher>,
    /// 操作モードのログインを保存してよいオリジン（既定は空。`PROF-7`・TASK-139・MS-11）。起動した後は変えない。
    login_origins: Vec<String>,
    render: Arc<RenderGate>,
    page_scripts: PageScriptHandle,
    script_contexts: ScriptContextHandle,
}

impl AppState {
    /// プロファイルと描画ハンドルから構築する。cli が feature `rendering` 有効時に
    /// TASK-38 で cli が具象実装を注入する予定の経路（`RENDER-1`。現状 cli は `with_disabled_renderer` を使う）。
    pub fn new(profile: Arc<Profile>, renderer: Arc<dyn Renderer>) -> Self {
        let render = Arc::new(RenderGate::new(renderer));
        let navigation = NavigationState::in_context(None);
        let gate = Arc::clone(&render);
        let drain_gate = Arc::clone(&render);
        let confirm_gate = Arc::clone(&render);
        // 新しく作った状態のため、フックは未設定（失敗しない）。
        let _ = navigation.left_interactive.set(LeftInteractiveHook {
            register: Box::new(move |g| gate.register_release(g)),
            drain: Box::new(move |detach| {
                if detach {
                    drain_gate.drain_released_detached();
                } else {
                    drain_gate.drain_released();
                }
            }),
            confirm: Box::new(move |g| {
                confirm_gate
                    .interactive_confirmed
                    .store(g.get(), Ordering::SeqCst)
            }),
        });
        Self {
            navigation,
            interactive_allowed: false,
            profile,
            profile_fetcher: None,
            login_origins: Vec::new(),
            render,
            // 既定は無効（スレッドも子プロセスも作らない。`JS-1`）。有効化は `with_page_scripts`。
            page_scripts: PageScriptHandle::disabled(),
            // 既定は無効（スレッドも子プロセスも作らない。`PERF-7`）。有効化は `with_script_contexts`。
            script_contexts: ScriptContextHandle::disabled(),
        }
    }

    /// 共有プロファイルの Cookie を保存・送出する取得器を作る（既定は無し。`PROF-7`・TASK-116・MS-3）。
    ///
    /// - 前提: `options` の宛先の検査と上限は、ほかの browser context の取得器と揃える
    /// - `on_save_failure`: Cookie を保存できなかったときに呼ぶ。取得は失敗にせず、次の読み込みで保存し直す。
    ///   失敗が続く間は最初の 1 回だけ
    /// - エラー: 保存済みの Cookie を開けない・読めないときは [`Error::Io`](crate::Error::Io)
    pub fn with_profile_cookies(
        mut self,
        options: FetchOptions,
        on_save_failure: impl Fn() + Send + Sync + 'static,
    ) -> crate::Result<Self> {
        let options = options.with_session_cookies(true);
        let fetcher = Fetcher::with_profile(options, Arc::clone(&self.profile))?;
        fetcher.on_cookie_save_failure(Arc::new(on_save_failure));
        self.profile_fetcher = Some(fetcher);
        Ok(self)
    }

    /// 操作モードを許すかを決める（設定キー `[rendering] interactive` の値。既定 false。`AISNAP-16`・`AISNAP-21`・
    /// TASK-131・MS-11）。cli の起動（`server::open_app_state_from_config`）が設定から渡す。
    #[must_use]
    pub fn with_interactive(mut self, allowed: bool) -> Self {
        self.interactive_allowed = allowed;
        self
    }

    /// 操作モードのログインを保存してよいオリジンを決める（設定キー `[profile] login_origins` の値。既定は空。
    /// `PROF-7`・TASK-139・MS-11）。cli の起動が設定から渡す。
    #[must_use]
    pub fn with_login_origins(mut self, origins: &[String]) -> Self {
        self.login_origins = origins.to_vec();
        self
    }

    /// 操作モードを許す（テストの入口。TASK-124）。[`Self::with_interactive`] の `true` と同じ。
    ///
    /// `cfg(test)` か feature `test-support`（結合テスト専用。ai 等の dev-dependencies だけが有効にする）のときだけ
    /// コンパイルされる。
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    #[must_use]
    pub fn allow_interactive_for_tests(self) -> Self {
        self.with_interactive(true)
    }

    /// 操作モードの最初の確定結果を保存する（版 1。`AISNAP-16`・`AISNAP-20`）。操作モードが許されていなければ
    /// [`StateError::InteractiveNotAllowed`]。世代の判定は [`NavigationState::commit_navigation`] と同じ。
    pub fn commit_interactive(
        &self,
        generation: NavigationGeneration,
        sync: InteractiveSync,
    ) -> Result<(), StateError> {
        if !self.interactive_allowed {
            return Err(StateError::InteractiveNotAllowed);
        }
        self.navigation.commit_interactive(generation, sync)
    }

    /// 操作モードの navigate が開始の後に失敗したときに呼ぶ（TASK-130 の指摘 S-1・`AISNAP-16`・`AISNAP-20`・MS-11・#1638）。
    /// `generation` の停止を描画ゲートへ登録する。登録が、後の世代の読み込みがホストを引き継ぐ（描画ゲートの中で
    /// 保留を下ろす）より先なら、その読み込みの前に止める。後なら止めない（ゲートが保留の世代とホストを読み込んだ
    /// 世代を比べる）。どちらの順序でも、確定に至っていないページのホストは使い回さない（ゲートの確定世代の比較）。
    /// `generation` がホストに触れる前に失敗した場合、ホストのページは前の確定済みのもので、後の世代が引き継ぐのは
    /// 操作モード同士の navigate と同じ。呼び出し元は ai の `POST /ai/navigate`。
    /// 確定に成功した世代には呼ばない（確定結果を変えないため、操作モードのまま `with_page` が予約を通してしまう）。
    pub fn release_failed_interactive(&self, generation: NavigationGeneration) {
        self.navigation.leave_failed_interactive(generation);
    }

    /// 操作モードの確定結果を同期の結果で差し替える（スクリプトを実行しない専用の入口。`AISNAP-20`）。
    /// 条件は [`NavigationState`] の差し替え（世代・モード・`session`）と同じ。
    pub fn replace_interactive(
        &self,
        generation: NavigationGeneration,
        sync: InteractiveSync,
    ) -> Result<(), StateError> {
        if !self.interactive_allowed {
            return Err(StateError::InteractiveNotAllowed);
        }
        self.navigation.replace_interactive(generation, sync)
    }

    /// ページスクリプトのアクターのハンドルを差し替える（TASK-112・`JS-4`）。cli が設定
    /// `[js] execute_page_scripts` から構築したハンドルを起動時に 1 度だけ渡す。
    #[must_use]
    pub fn with_page_scripts(mut self, handle: PageScriptHandle) -> Self {
        self.page_scripts = handle;
        self
    }

    /// ページスクリプトのアクターのハンドルを返す。cdp の `Page.navigate` 経路
    /// （`CdpState::app_state()` 経由。TASK-112・#785）が使う。
    pub fn page_scripts(&self) -> &PageScriptHandle {
        &self.page_scripts
    }

    /// 確定文書の上で保持する評価コンテキストのハンドルを差し替える（TASK-44.5・`CDP-2`・`JS-1`）。
    /// cli が `[js] engine` から構築したハンドルを起動時に 1 度だけ渡す（配線は cli の `commands::launch::start_server`、#1220）。
    #[must_use]
    pub fn with_script_contexts(mut self, handle: ScriptContextHandle) -> Self {
        self.script_contexts = handle;
        self
    }

    /// 評価コンテキストのハンドルを返す。cdp の Runtime ドメイン（#1217〜#1219）が
    /// `CdpState::app_state()` 経由で使う。
    pub fn script_contexts(&self) -> &ScriptContextHandle {
        &self.script_contexts
    }

    /// 描画ハンドルに [`DisabledRenderer`]（常に `RenderingDisabled` を返す）を使って構築する。
    /// feature `rendering` 無効時の既定（`RENDER-1`）。
    pub fn with_disabled_renderer(profile: Arc<Profile>) -> Self {
        Self::new(profile, Arc::new(DisabledRenderer::new()))
    }

    /// 共有プロファイルを返す。
    pub fn profile(&self) -> &Arc<Profile> {
        &self.profile
    }

    /// 共有プロファイルの Cookie を使う取得器（[`Self::with_profile_cookies`]）。
    ///
    /// 利用者が始めた文書の読み込みだけに使う。使い捨ての browser context には使わない（`PROF-7`・TASK-116・MS-3）。
    pub fn profile_fetcher(&self) -> Option<&Fetcher> {
        self.profile_fetcher.as_ref()
    }

    /// 描画ハンドルを返す。
    ///
    /// 世代の判定（`load` の挿入）を経ない生のハンドル。ページを描画するときは、世代を
    /// 判定する [`Self::capture_screenshot`]・[`Self::element_visibility`]・
    /// [`Self::bounding_box`] を使うこと（`RENDER-3`・TASK-38）。撮影をこのハンドルで直に呼ぶと、機密の入力があった
    /// 世代の拒否（[`RenderError::Redacted`]）も通らない。大きさは [`Self::set_viewport`] で変える。
    pub fn renderer(&self) -> &Arc<dyn Renderer> {
        &self.render.renderer
    }

    /// 描画の大きさを決める（[`Renderer::set_viewport`]）。大きさが変われば、写しを動かした位置を 0 に戻す（`CDP-8`・#1874）。
    pub fn set_viewport(&self, width: u32, height: u32) -> Result<(), RenderError> {
        self.render.set_viewport(width, height)
    }

    /// 現在のページのスクリーンショットを取得する（`RENDER-1`・`RENDER-3`・`RENDER-9`・TASK-38・TASK-134・#1624）。
    ///
    /// ナビゲーション世代が前回の `load` 成功時から変わっていれば、先に [`Renderer::load`] を
    /// 呼ぶ。ページが無ければ [`RenderError::PageNotLoaded`]。操作モードで機密の入力があった世代
    /// （[`NavigationState::redacts_all`]）は、描画ゲートの予約の中で断り [`RenderError::Redacted`]（ホストへ送らない）。
    /// 画像と一緒に、同じ予約で確定した世代とモードを返す（後から読んだ値と画素を取り違えない）。同期でブロックしうるため、
    /// async の呼び出し元（cdp・ai。結線は別 issue）は `spawn_blocking` 等で呼ぶこと。
    pub fn capture_screenshot(
        &self,
        options: &ScreenshotOptions,
    ) -> Result<CapturedScreenshot, RenderError> {
        self.render
            .with_page_checked(&self.navigation, true, |r, generation, mode| {
                r.capture_screenshot(options)
                    .map(|screenshot| CapturedScreenshot {
                        screenshot,
                        generation,
                        mode,
                    })
            })
    }

    /// 今の確定文書（静的モード）の写しを、ページのスクリプトを走らせずに描いて撮る（TASK-135・`CDP-8`・#1625。設計
    /// `docs/design/cdp-screenshot-frozen-render.md`「撮る流れ」の 2〜9。呼び出し元は cdp の `Page.captureScreenshot`）。
    ///
    /// 描画ゲートの 1 回の予約の中で、ページが無ければ [`RenderError::PageNotLoaded`]、伏せた世代は
    /// [`RenderError::Redacted`]、操作モードの文書は [`RenderError::NotCapturable`] で断る。写しは描画層へ送る前に検査し
    /// （伏せる対象の入力欄・別の文書・shadow root の宣言は `NotCapturable`、8 MiB・要素数・深さの上限超えは
    /// [`RenderError::TooLarge`]）、描画層が作った DOM が写しの木と食い違えば撮らない（`NotCapturable`）。描画層の
    /// 失敗（`Stale` など）はそのまま返し、スクリプトが動く撮影（[`Self::capture_screenshot`]）へ落とさない。描画層へ
    /// 送った後はどう終わっても読み込み済みの世代を無効にし、次の描画系の呼び出しで今のページを読み直す。
    /// `area` は撮る範囲（[`FrozenArea`]）。`viewport` が `Some` なら、描画層が撮影に使う大きさがそれと違うとき [`RenderError::ViewportMismatch`] で撮らない
    /// （呼び出し元が照合した大きさと撮った画像の大きさを揃える。[`FrozenCapture::viewport`]）。
    /// 同期でブロックしうるため、async の呼び出し元は `spawn_blocking` 等で呼ぶこと。
    pub fn capture_frozen_screenshot(
        &self,
        area: FrozenArea,
        viewport: Option<(u32, u32)>,
    ) -> Result<CapturedScreenshot, RenderError> {
        self.render.capture_frozen(&self.navigation, area, viewport)
    }

    /// [`Self::capture_frozen_screenshot`] と同じ撮影を、共有の状態ではなく `nav` の確定文書で行う
    /// （既定以外の browser context のページ。`PROF-7`・TASK-116・MS-3）。
    ///
    /// - 大きさを指定した撮影の [`FrozenArea::Clip`] は文書の座標。表示範囲からはみ出せば [`RenderError::InvalidParams`]（`CDP-8`・#1874）
    /// - `nav` のブラウザコンテキストで描く。[`NavigationState::in_context`] で作った状態でなければ [`RenderError::NotCapturable`]
    /// - 共有の状態の操作モードのページがホストに残っている間は、それを閉じずに [`RenderError::NotCapturable`] で断る
    pub fn capture_frozen_screenshot_of(
        &self,
        nav: &NavigationState,
        area: FrozenArea,
        viewport: Option<(u32, u32)>,
    ) -> Result<CapturedScreenshot, RenderError> {
        self.render.capture_frozen(nav, area, viewport)
    }

    /// 今の確定文書（静的モード）の写しを描いて、全要素の位置・大きさと見た目の値を測る（`CDP-8`・#1790。設計
    /// `docs/design/cdp-element-screenshot.md`「本体の中の口」）。
    ///
    /// - 断る条件とエラー: [`Self::capture_frozen_screenshot`] と同じ。測る間に文書か画面の大きさが変われば
    ///   [`RenderError::Stale`] か [`RenderError::ViewportMismatch`]（大きさが分からないときも後者）
    /// - 同じ文書・同じ画面の大きさで測った値があれば、それを返す。`refresh` なら測り直す
    /// - 同期でブロックしうる（async の呼び出し元は `spawn_blocking` 等で呼ぶ）
    pub fn frozen_layout(&self, refresh: bool) -> Result<Arc<FrozenLayout>, RenderError> {
        self.frozen_layout_of(&self.navigation, refresh)
    }

    /// [`Self::frozen_layout`] を `nav`（ブラウザコンテキストごとの状態）の文書に対して行う。その文書が無ければ
    /// [`RenderError::PageNotLoaded`]（ほかの状態の文書は測らない）。コンテキストの扱いは [`Self::capture_frozen_screenshot_of`] と同じ。
    pub fn frozen_layout_of(
        &self,
        nav: &NavigationState,
        refresh: bool,
    ) -> Result<Arc<FrozenLayout>, RenderError> {
        self.render.frozen_layout(nav, None, refresh)
    }

    /// [`Self::frozen_layout_of`] を `document` に限って行う。今の確定文書が `document` でなければ、測らずに
    /// [`RenderError::Stale`]。
    pub(crate) fn frozen_layout_at(
        &self,
        nav: &NavigationState,
        document: &Arc<NavigationResult>,
        refresh: bool,
    ) -> Result<Arc<FrozenLayout>, RenderError> {
        self.render.frozen_layout(nav, Some(document), refresh)
    }

    /// [`Self::frozen_layout_at`] の前半（`refresh` なし）。覚えた値があれば返し、無ければ
    /// [`Self::measure_frozen_layout_at`] に渡す鍵を返す。描画ゲートを待たない。
    ///
    /// 画面の大きさはここで 1 回だけ読み、測るときは鍵の大きさを使う（`SEC-2`）。
    pub(crate) fn frozen_layout_lookup(
        &self,
        nav: &NavigationState,
        document: &Arc<NavigationResult>,
    ) -> Result<Result<Arc<FrozenLayout>, LayoutKey>, RenderError> {
        let key = self.render.layout_key(nav, Some(document))?;
        Ok(self.render.remembered(&key).ok_or(key))
    }

    /// [`Self::frozen_layout_lookup`] の鍵の画面の大きさで測る。同期でブロックしうる。
    pub(crate) fn measure_frozen_layout_at(
        &self,
        nav: &NavigationState,
        document: &Arc<NavigationResult>,
        key: LayoutKey,
    ) -> Result<Arc<FrozenLayout>, RenderError> {
        self.render.measure_layout(nav, Some(document), key, None)
    }

    /// `nav` の文書の写しの位置を返す（`Page.getLayoutMetrics` 用。`CDP-8`・#1874）。渡してよい先は AGENTS.md の例外が
    /// 決める（`SEC-2`）。
    ///
    /// 動かしていなければ測らずに 0（測れない文書・旧ホストの撮影は位置 0 のまま）。動かしていれば実測値だけを返し、
    /// 測れなければ 0 にせずエラーにする。同期でブロックしうる。
    pub fn frozen_scroll_of(&self, nav: &NavigationState) -> Result<[u32; 2], RenderError> {
        if !self.frozen_moved_of(nav) {
            return Ok([0, 0]);
        }
        let layout = self.frozen_layout_of(nav, false)?;
        layout.scroll().ok_or(RenderError::Stale)
    }

    /// `nav` の文書の写しを動かしてあるか。測らない。
    pub(crate) fn frozen_moved_of(&self, nav: &NavigationState) -> bool {
        self.render.frozen_moved(nav)
    }

    /// 要素を画面へ出すために写しを動かす（[`RenderGate::scroll_frozen`]。呼び出し元は [`crate::script_context`]）。
    pub(crate) fn scroll_frozen_of(
        &self,
        nav: &NavigationState,
        document: &Arc<NavigationResult>,
        from: &FrozenLayout,
        index: usize,
        to: [u32; 2],
    ) -> Result<Option<Arc<FrozenLayout>>, RenderError> {
        self.render.scroll_frozen(nav, document, from, index, to)
    }

    /// 現在のページ上の要素の可視性を判定する（`RENDER-1`・`RENDER-3`・TASK-38）。
    /// 世代の扱いとブロッキングの注意は [`Self::capture_screenshot`] と同じ。
    pub fn element_visibility(
        &self,
        element: &ElementRef,
    ) -> Result<ElementVisibility, RenderError> {
        self.render
            .with_page(&self.navigation, |r| r.element_visibility(element))
    }

    /// 現在のページ上の要素の境界ボックスを取得する（`RENDER-1`・`RENDER-3`・TASK-38）。
    /// 世代の扱いとブロッキングの注意は [`Self::capture_screenshot`] と同じ。
    pub fn bounding_box(&self, element: &ElementRef) -> Result<BoundingBox, RenderError> {
        self.render
            .with_page(&self.navigation, |r| r.bounding_box(element))
    }

    /// 操作モードのページの DOM をホストから取得する（`RENDER-11`・`AISNAP-20`・TASK-125）。
    ///
    /// 描画系メソッドと同じゲートを通し、撮影などと直列にする（操作モードのページは読み直さない）。
    /// ページが無ければ [`RenderError::PageNotLoaded`]。結果は untrusted で、呼び出し元が
    /// [`crate::interactive::build_interactive_document`] で検査してから [`Self::replace_interactive`] へ渡す。
    /// ブロッキングの注意は [`Self::capture_screenshot`] と同じ。
    pub fn dom_snapshot(&self) -> Result<HostDomSnapshot, RenderError> {
        self.render
            .with_page(&self.navigation, |r| r.dom_snapshot())
    }

    /// [`Self::dom_snapshot`] を、描画ゲートの中で最新の確定結果が `generation` の操作モードのときだけ行う
    /// （`AISNAP-20`・`AISNAP-18`・TASK-129・MS-11）。違えば静的ページを読み込まず、ホストへ送らずに
    /// [`RenderError::Stale`]。呼び出し元は ai の操作モードの同期（世代を確かめてから取り直す経路）。
    pub fn dom_snapshot_at(
        &self,
        generation: NavigationGeneration,
    ) -> Result<HostDomSnapshot, RenderError> {
        self.render
            .with_interactive(&self.navigation, generation, None, |r| r.dom_snapshot())
    }

    /// [`Self::dom_snapshot_at`] の待たない入口（#1709・`AISNAP-18`・TASK-129・MS-11）。先行する描画処理がゲートを持って
    /// いれば、待たずにホストへ送らずに [`RenderError::Busy`]。取れたら [`Self::dom_snapshot_at`] と同じ道を通る。期限は
    /// 呼び出し側が持ち、`Busy` の後に取り直すかを決める（ai の `operation_lock().try_write()` と同じ型）。待たないのは
    /// ゲートの取得だけで、取れた後（ナビゲーションのロック・ホストの応答待ち・保留中のホストの停止）は同期で行い、
    /// 呼び出し側の期限は効かない（#1717）。
    /// 呼び出し元は ai の `/ai/wait` のセレクタ・テキストの条件の取り直し（`try_sync_interactive_now_at`。#1652）。
    pub fn try_dom_snapshot_at(
        &self,
        generation: NavigationGeneration,
    ) -> Result<HostDomSnapshot, RenderError> {
        self.render
            .try_with_interactive(&self.navigation, generation, None, |r| r.dom_snapshot())
    }

    /// 操作モードでページを読み込み、DOM を取得する（TASK-127・`AISNAP-16`）。
    ///
    /// 呼び出し元は ai の `POST /ai/navigate`。`generation` は呼び出し元が
    /// [`NavigationState::begin_interactive_navigation`] で払い出したもの（操作モード同士ではホストを使い続ける）。
    /// 結果は保存しない（呼び出し元が [`crate::interactive::build_interactive_document`] で検査して
    /// [`Self::commit_interactive`] で保存する）。開始の後に失敗したら、呼び出し元は
    /// [`Self::release_failed_interactive`] でホストを止める。操作モードが許されていなければホストを起動せずに
    /// [`InteractiveLoadError::NotAllowed`]。ブロッキングの注意は [`Self::capture_screenshot`] と同じ。
    pub fn load_interactive(
        &self,
        generation: NavigationGeneration,
        page: &PageRef,
    ) -> Result<(InteractivePageLoad, HostDomSnapshot), InteractiveLoadError> {
        if !self.interactive_allowed {
            return Err(InteractiveLoadError::NotAllowed);
        }
        self.render
            .load_interactive(&self.navigation, generation, page)
    }

    /// 操作モードのページの要素を操作する（TASK-128・`AISNAP-17`）。描画系と同じゲートを通し、撮影などと直列にする
    /// （操作モードのページは読み直さない）。ページが無ければ [`RenderError::PageNotLoaded`]。世代を固定しないため、
    /// 確定結果が静的ページに変わっていれば読み込んでから送る。世代を確かめてから操作する呼び出し元（ai の
    /// `POST /ai/act`）は [`Self::act_at`] を使う。ブロッキングの注意は [`Self::capture_screenshot`] と同じ。
    pub fn act(&self, request: &ActRequest) -> Result<ActOutcome, RenderError> {
        self.render.with_page(&self.navigation, |r| r.act(request))
    }

    /// 操作モードのページの要素を、確定結果が `generation` のときだけ操作する（TASK-128・`AISNAP-17`・MS-11・#1637）。
    /// 描画系と同じゲートを通し、撮影などと直列にする（操作モードのページは読み直さない）。ゲートの中で確定結果が
    /// 無いか、最新の確定結果が `generation` の操作モードでないか、要求のページ識別子が確定結果の文書のものでなければ、
    /// 静的ページを読み込まずホストへ送らずに [`RenderError::Stale`]（ai が世代を確かめた後に静的な navigate が確定した
    /// 場合。[`Self::wait`] と同じ。その世代を無効にした後なら [`RenderError::SessionLost`]）。照合を通った後は
    /// ホストの応答をそのまま返す（ホストに現在のページが無ければ [`RenderError::PageNotLoaded`]）。呼び出し元は ai の
    /// `POST /ai/act`（直前に同期し、写しの上で対象を解決してから呼ぶ）。ブロッキングの注意は [`Self::capture_screenshot`] と同じ。
    pub fn act_at(
        &self,
        generation: NavigationGeneration,
        request: &ActRequest,
    ) -> Result<ActOutcome, RenderError> {
        self.render
            .with_interactive(&self.navigation, generation, Some(request.page()), |r| {
                r.act(request)
            })
    }

    /// 操作モードのページで条件の成立を待つ（TASK-129・`AISNAP-18`・MS-11）。描画系と同じゲートを通す（待機中はホストを
    /// 占有する。ゲートを取った後のホストの応答待ちは最大 [`crate::render::MAX_WAIT_TIMEOUT_MS`] に応答待ちの余裕を足した
    /// 時間。ゲートの取得には期限が無く、先行する描画処理がゲートを持つ間の待ちがそれとは別にかかる）。ゲートの中で
    /// 最新の確定結果が `generation` の操作モードでないか、要求のページ識別子が確定結果の文書のものでなければ、ホストへ
    /// 送らずに [`RenderError::Stale`]。呼び出し元は
    /// ai の `POST /ai/wait` になる予定（操作の排他を取り、DOM を取り直さずに、確定結果に保存した文書の識別子で呼ぶ。
    /// ホストは文書番号を下限として受ける）。スタブ: ai は `load_complete` をまだ受け付けず、これを呼ばない（#1653）。セレクタ・テキストの条件はこれを使わず、ai が取り直して判定する（#1652）。
    pub fn wait(
        &self,
        generation: NavigationGeneration,
        request: &WaitRequest,
    ) -> Result<WaitOutcome, RenderError> {
        self.render
            .with_interactive(&self.navigation, generation, Some(request.page()), |r| {
                r.wait(request)
            })
    }

    /// 操作モードの今のページのログイン（Cookie）を、プロファイルの `origin` の分と入れ替えて保存する
    /// （`PROF-7`・TASK-139・MS-11。設計 `docs/design/interactive-login-persistence.md`）。
    ///
    /// ファイルに書き終わるまで、呼び出し元のスレッドを止める。[`Self::with_login_origins`] に無いオリジンは断る。
    pub fn save_interactive_login(
        &self,
        generation: NavigationGeneration,
        origin: &str,
    ) -> Result<SavedLogin, LoginError> {
        if !self.login_origins.iter().any(|allowed| allowed == origin) {
            return Err(LoginError::NotAllowed);
        }
        let mark = self.saved_jar()?.mark(origin);
        let got = self
            .render
            .with_interactive(&self.navigation, generation, None, |r| r.page_cookies());
        let saved = self.settle_login(generation, origin, &mark, got)?;
        self.login_written(saved)
    }

    /// ホストに頼んだ後の、ただ 1 つの出口。頼んだときから変わっていないかを確かめ、同じロックの中で入れ替える。
    ///
    /// 変わっていれば、ほかのエラーより先に返す。
    fn settle_login(
        &self,
        generation: NavigationGeneration,
        origin: &str,
        mark: &Arc<()>,
        got: Result<PageCookies, RenderError>,
    ) -> Result<SavedLogin, LoginError> {
        self.navigation.reserve(|current, latest| {
            let mut jar = self.saved_jar()?;
            if current != generation || !jar.is_current(mark) {
                return Err(LoginError::Render(RenderError::Stale));
            }
            // 頼んだ後に、ほかの要求がホストを失ってページを無効にしていれば `SessionLost`（#1893）。
            let document = latest.and_then(|l| l.interactive()).ok_or_else(|| {
                LoginError::Render(if self.navigation.lost_in(current, latest) {
                    RenderError::SessionLost
                } else {
                    RenderError::NotInteractive
                })
            })?;
            let got = got.map_err(LoginError::Render)?;
            if got.page != *document.page() {
                return Err(LoginError::Render(RenderError::Stale));
            }
            let url = Url::parse(&got.url)
                .ok()
                .filter(|_| is_origin(&got.url, origin))
                .ok_or(LoginError::OriginMismatch)?;
            jar.replace(&got.cookies, &url)
        })
    }

    /// プロファイルに保存した `origin` の Cookie を消し、消した数を返す（`PROF-7`・TASK-139・MS-11）。
    ///
    /// 許すオリジンの一覧と、操作モードのページの有無によらない。ファイルに書き終わるまで、呼び出し元の
    /// スレッドを止める。サイトの側のログインは終わらない。
    pub fn clear_saved_login(&self, origin: &str) -> Result<ClearedLogin, LoginError> {
        if !is_origin(origin, origin) {
            return Err(LoginError::NotAllowed);
        }
        let cleared = self.saved_jar()?.clear(origin);
        self.login_written(ClearedLogin { cleared })
    }

    /// ファイルに保存する Cookie の保管。保存しない構成なら [`LoginError::NotPersistent`]。
    fn saved_jar(&self) -> Result<MutexGuard<'_, CookieJar>, LoginError> {
        let fetcher = self.profile_fetcher.as_ref();
        fetcher
            .and_then(Fetcher::saved_jar)
            .ok_or(LoginError::NotPersistent)
    }

    /// Cookie をファイルに書き終えたら `done` を返す。
    fn login_written<T>(&self, done: T) -> Result<T, LoginError> {
        let fetcher = self.profile_fetcher.as_ref();
        fetcher
            .map_or(Ok(()), Fetcher::save_cookies_blocking)
            .map_err(LoginError::NotWritten)?;
        Ok(done)
    }

    /// 操作モードが許されているか（設定キー `[rendering] interactive`。`AISNAP-16`・`AISNAP-21`・TASK-131・MS-11）。
    pub fn interactive_allowed(&self) -> bool {
        self.interactive_allowed
    }

    /// ナビゲート状態を返す。
    pub fn navigation(&self) -> &NavigationState {
        &self.navigation
    }
}

impl fmt::Debug for AppState {
    /// `dyn Renderer` は `Debug` ではなく、HTML の中身も出したくないため、
    /// プロファイルのルートと現在の世代だけを出力する。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppState")
            .field("profile_root", &self.profile.root())
            .field("generation", &self.navigation.current_generation().get())
            .field("page_scripts_enabled", &self.page_scripts.is_enabled())
            .field(
                "script_contexts_enabled",
                &self.script_contexts.is_enabled(),
            )
            .finish_non_exhaustive()
    }
}

/// `url` のオリジンが、正規の表記の `origin` か。不透明なオリジンは、どれとも一致しない。
fn is_origin(url: &str, origin: &str) -> bool {
    url_origin(url) == UrlOrigin::Tuple(origin.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn aisnap6_debug_output_hides_html() {
        let r = NavigationResult::new("https://example.com/", "<p>secret-body</p>");
        let d = format!("{r:?}");
        assert!(d.contains("html_len: 18"), "{d}");
        assert!(d.contains("url_len: 20"), "{d}");
        assert!(!d.contains("secret-body"), "{d}");
        let t = NavigationResult::new("https://example.com/?token=secret-token", "");
        let d = format!("{t:?}");
        assert!(!d.contains("secret-token"), "{d}");
        assert!(!d.contains("example.com"), "{d}");
        let s = NavigationState::new();
        let g = s.begin_navigation().unwrap();
        s.commit_navigation(g, r).unwrap();
        let d = format!("{s:?}");
        assert!(d.contains("has_result: Some(true)"), "{d}");
        assert!(!d.contains("secret-body"), "{d}");
    }

    #[test]
    fn aisnap6_navigation_state_starts_empty() {
        let s = NavigationState::new();
        assert!(s.latest().is_none());
        assert_eq!(s.current_generation().get(), 0);
    }

    #[test]
    fn cdp1_begin_navigation_increments_generation() {
        let s = NavigationState::new();
        let gens: Vec<u64> = (0..3)
            .map(|_| s.begin_navigation().map(|g| g.get()))
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(gens, vec![1, 2, 3]);
    }

    #[test]
    fn cdp1_commit_with_current_generation_stores_result() {
        let s = NavigationState::new();
        let g = s.begin_navigation().unwrap();
        s.commit_navigation(g, NavigationResult::new("https://a.example/", "<p>a</p>"))
            .unwrap();
        let r = s.latest().unwrap();
        assert_eq!(r.url(), "https://a.example/");
        assert_eq!(r.html(), "<p>a</p>");
    }

    #[test]
    fn cdp1_stale_commit_is_superseded_and_not_stored() {
        let s = NavigationState::new();
        let g1 = s.begin_navigation().unwrap();
        let g2 = s.begin_navigation().unwrap();
        let err = s
            .commit_navigation(g1, NavigationResult::new("https://old/", "old"))
            .unwrap_err();
        assert_eq!(
            err,
            StateError::Superseded {
                attempted: g1,
                current: g2
            }
        );
        assert!(s.latest().is_none());
        assert_eq!(
            err.to_string(),
            "navigation superseded by a newer navigation (attempted 1, current 2)"
        );
    }

    #[test]
    fn cdp1_clear_navigation_resets_url_and_html_together() {
        let s = NavigationState::new();
        let g = s.begin_navigation().unwrap();
        s.commit_navigation(g, NavigationResult::new("https://a/", "a"))
            .unwrap();
        assert_eq!(s.latest().unwrap().url(), "https://a/");
        // begin_navigation を挟まず、保存済み結果を clear_navigation 自体が消すことを検証する。
        s.clear_navigation(g).unwrap();
        // about:blank へ遷移済みであることが None（結果なし）と区別できる。
        let blank = s.latest().unwrap();
        assert_eq!(blank.url(), "about:blank");
        assert_eq!(blank.html(), "");
        // clear は世代を進めるため、同じ世代の遅れた commit は復活させられない。
        assert_eq!(s.current_generation().get(), g.get() + 1);
        assert!(matches!(
            s.commit_navigation(g, NavigationResult::new("https://a/", "a")),
            Err(StateError::Superseded { .. })
        ));
        assert_eq!(s.latest().unwrap().url(), "about:blank");
        // 古い世代での clear は拒否され、新しい結果を消さない。
        let g2 = s.begin_navigation().unwrap();
        s.commit_navigation(g2, NavigationResult::new("https://b/", "b"))
            .unwrap();
        let g3 = s.begin_navigation().unwrap();
        assert!(s.clear_navigation(g2).is_err());
        assert_eq!(s.current_generation(), g3);
    }

    #[test]
    fn cdp1_generation_zero_is_rejected_without_begin() {
        let s = NavigationState::new();
        let zero = s.current_generation();
        assert_eq!(
            s.commit_navigation(zero, NavigationResult::new("https://a/", "a")),
            Err(StateError::NotStarted)
        );
        assert_eq!(s.clear_navigation(zero), Err(StateError::NotStarted));
        assert!(s.latest().is_none());
        assert_eq!(s.current_generation().get(), 0);
        assert_eq!(
            StateError::NotStarted.to_string(),
            "navigation generation was never started"
        );
    }

    #[test]
    fn cdp1_clear_at_max_generation_is_rejected_unchanged() {
        let s = NavigationState::with_generation(u64::MAX);
        let g = s.current_generation();
        assert_eq!(s.clear_navigation(g), Err(StateError::GenerationExhausted));
        assert!(s.latest().is_none());
    }

    #[test]
    fn cdp1_begin_navigation_invalidates_previous_result() {
        // 取得中・取得失敗後に前ページが現在結果として見えないこと（コミットされない場合を含む）。
        let s = NavigationState::new();
        let g1 = s.begin_navigation().unwrap();
        s.commit_navigation(g1, NavigationResult::new("https://a/", "a"))
            .unwrap();
        assert_eq!(s.latest().unwrap().url(), "https://a/");
        let g2 = s.begin_navigation().unwrap();
        assert!(s.latest().is_none());
        assert_eq!(s.current_generation(), g2);
    }

    #[test]
    fn cdp1_exhausted_begin_keeps_previous_result() {
        let s = NavigationState::with_generation(u64::MAX - 1);
        let g = s.begin_navigation().unwrap();
        s.commit_navigation(g, NavigationResult::new("https://a/", "a"))
            .unwrap();
        assert_eq!(s.begin_navigation(), Err(StateError::GenerationExhausted));
        assert_eq!(s.latest().unwrap().url(), "https://a/");
    }

    #[test]
    fn cdp1_generation_exhaustion_is_rejected() {
        let s = NavigationState::with_generation(u64::MAX);
        assert_eq!(s.begin_navigation(), Err(StateError::GenerationExhausted));
        assert_eq!(s.current_generation().get(), u64::MAX);
        assert_eq!(
            StateError::GenerationExhausted.to_string(),
            "navigation generation counter exhausted"
        );
    }

    #[test]
    fn aisnap6_latest_returns_shared_arc() {
        let s = NavigationState::new();
        let g = s.begin_navigation().unwrap();
        s.commit_navigation(g, NavigationResult::new("https://a/", "a"))
            .unwrap();
        assert!(Arc::ptr_eq(&s.latest().unwrap(), &s.latest().unwrap()));
    }

    #[test]
    fn cdp1_concurrent_commits_keep_url_and_html_paired() {
        let s = NavigationState::new();
        std::thread::scope(|scope| {
            for t in 0..4 {
                let s = &s;
                scope.spawn(move || {
                    for i in 0..200 {
                        let n = format!("{t}-{i}");
                        if let Ok(g) = s.begin_navigation() {
                            let _ = s.commit_navigation(
                                g,
                                NavigationResult::new(format!("https://x/{n}"), format!("<{n}>")),
                            );
                        }
                        if let Some(r) = s.latest() {
                            assert_eq!(
                                r.url().trim_start_matches("https://x/"),
                                r.html().trim_matches(|c| c == '<' || c == '>')
                            );
                        }
                    }
                });
            }
        });
        assert_eq!(s.current_generation().get(), 800);
    }

    #[test]
    fn cdp1_begin_navigation_waits_for_commit_lock() {
        // 結果保存側がロックを保持している間は世代が進まないこと（確認直後の割り込みの防止）。
        let s = NavigationState::new();
        let g1 = s.begin_navigation().unwrap();
        let guard = s.lock();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let s = &s;
            scope.spawn(move || {
                let g = s.begin_navigation().unwrap();
                tx.send(g.get()).unwrap();
            });
            assert!(
                rx.recv_timeout(std::time::Duration::from_millis(200))
                    .is_err()
            );
            assert_eq!(s.current_generation(), g1);
            drop(guard);
            assert_eq!(rx.recv().unwrap(), 2);
        });
        assert_eq!(s.current_generation().get(), 2);
    }

    #[test]
    fn cdp1_stale_result_never_survives_newer_begin() {
        // 保存と begin が競合しても、begin 完了後に古い結果は残らない。
        for _ in 0..200 {
            let s = NavigationState::new();
            let g1 = s.begin_navigation().unwrap();
            let committed = std::thread::scope(|scope| {
                let h = scope.spawn(|| {
                    s.commit_navigation(g1, NavigationResult::new("https://old/", "old"))
                });
                let g2 = s.begin_navigation().unwrap();
                (h.join().unwrap(), g2)
            });
            let (res, g2) = committed;
            match res {
                // 保存が先に直列化された場合でも、後続の begin_navigation が結果を無効化する。
                Ok(()) => assert!(s.latest().is_none()),
                Err(e) => {
                    assert_eq!(
                        e,
                        StateError::Superseded {
                            attempted: g1,
                            current: g2
                        }
                    );
                    assert!(s.latest().is_none());
                }
            }
        }
    }

    /// 別のスレッドの停止（[`RenderGate::drain_released_detached`]）の終わりを待ってから、停止の回数を返す（#1649）。
    fn released(app: &AppState, r: &CountingRenderer) -> usize {
        app.render.join_detached();
        r.releases()
    }

    /// `load` と描画の呼び出し回数・渡された URL を記録するテスト用レンダラー。
    struct CountingRenderer {
        loads: std::sync::atomic::AtomicUsize,
        renders: std::sync::atomic::AtomicUsize,
        urls: Mutex<Vec<String>>,
        load_error: Mutex<Option<RenderError>>,
        releases: std::sync::atomic::AtomicUsize,
        /// 操作モードの読み込みの途中で 1 回だけ呼ぶ（読み込み中に別の要求が来た場合の再現用）。
        during_load_interactive: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        /// 操作モードのホストを止める途中で 1 回だけ呼ぶ（止めている間に別の要求が来た場合の再現用）。
        during_release: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        /// `dom_snapshot` の途中で 1 回だけ呼ぶ（送信中の要求に停止が来た場合の再現用）。
        during_dom_snapshot: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        /// 写しの撮影（TASK-135）で受けた `(url, full_page)`。
        frozen: Mutex<Vec<(String, FrozenArea)>>,
        /// 写しの撮影と測定で受けたブラウザコンテキスト。
        contexts: Mutex<Vec<Option<String>>>,
        /// 写しの撮影で画像を返した回数（検査を通った後だけ数える）。
        frozen_shots: std::sync::atomic::AtomicUsize,
        /// 写しの撮影と測定で受けた写しの HTML。
        frozen_htmls: Mutex<Vec<String>>,
        /// 次の写しの撮影で描画層が作った DOM（`None` は写しをそのまま木にしたもの）。
        frozen_dom: Mutex<Option<crate::render::FrozenDom>>,
        /// 次の写しの撮影で、検査を通った後に返すエラー（`Stale` の再現用）。
        frozen_error: Mutex<Option<RenderError>>,
        /// 写しを測って値を返した回数（検査を通った後だけ数える。#1790）。
        measures: std::sync::atomic::AtomicUsize,
        /// 写しを測る途中で 1 回だけ呼ぶ（測る間に文書や画面の大きさが変わった場合の再現用）。
        during_measure: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        viewport: Mutex<Option<(u32, u32)>>,
        /// 画面の大きさを読むときに 1 回だけ呼ぶ（2 つ目の測定が始まったことを知るため）。
        during_viewport: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        /// 写しの撮影と測定で受けた位置（#1874）。
        scrolls: Mutex<Vec<[u32; 2]>>,
        /// 長いページ（[`LONG_HTML`]）を装うときの、縦に動かせる上限。
        long: Mutex<Option<f64>>,
        /// 次の `page_cookies` の応答を作る（途中でページが移った場合の再現にも使う）。
        page_cookies: Mutex<Option<Box<CookiesHook>>>,
    }

    type CookiesHook = dyn FnOnce() -> Result<PageCookies, RenderError> + Send;

    impl CountingRenderer {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                loads: Default::default(),
                renders: Default::default(),
                urls: Mutex::new(Vec::new()),
                load_error: Mutex::new(None),
                releases: Default::default(),
                during_load_interactive: Mutex::new(None),
                during_release: Mutex::new(None),
                during_dom_snapshot: Mutex::new(None),
                frozen: Mutex::new(Vec::new()),
                contexts: Mutex::new(Vec::new()),
                frozen_shots: Default::default(),
                frozen_dom: Mutex::new(None),
                frozen_htmls: Mutex::new(Vec::new()),
                frozen_error: Mutex::new(None),
                measures: Default::default(),
                during_measure: Mutex::new(None),
                viewport: Mutex::new(Some((1280, 800))),
                during_viewport: Mutex::new(None),
                scrolls: Mutex::new(Vec::new()),
                long: Mutex::new(None),
                page_cookies: Mutex::new(None),
            })
        }
        fn measures(&self) -> usize {
            self.measures.load(Ordering::SeqCst)
        }
        /// 写しの撮影と測定に共通の前段（受けた写しを記録し、`check` に描画層の DOM を渡す）。
        fn check_frozen(
            &self,
            capture: &FrozenCapture,
            check: &mut dyn FnMut(&FrozenDom) -> Result<(), RenderError>,
        ) -> Result<FrozenDom, RenderError> {
            self.frozen
                .lock()
                .unwrap()
                .push((capture.url.clone(), capture.area));
            self.contexts.lock().unwrap().push(capture.context.clone());
            self.scrolls.lock().unwrap().push(capture.scroll);
            self.frozen_htmls.lock().unwrap().push(capture.html.clone());
            let dom = self.frozen_dom.lock().unwrap().take().unwrap_or_else(|| {
                FrozenDom::new(crate::frozen::inspect_copy(&capture.html).unwrap(), 0, 0)
            });
            check(&dom)?;
            match self.frozen_error.lock().unwrap().take() {
                Some(e) => Err(e),
                None => Ok(dom),
            }
        }
        fn frozen(&self) -> Vec<(String, FrozenArea)> {
            self.frozen.lock().unwrap().clone()
        }
        fn frozen_shots(&self) -> usize {
            self.frozen_shots.load(Ordering::SeqCst)
        }
        fn loads(&self) -> usize {
            self.loads.load(Ordering::SeqCst)
        }
        fn renders(&self) -> usize {
            self.renders.load(Ordering::SeqCst)
        }
        fn urls(&self) -> Vec<String> {
            self.urls.lock().unwrap().clone()
        }
        fn fail_load_with(&self, e: Option<RenderError>) {
            *self.load_error.lock().unwrap() = e;
        }
        fn releases(&self) -> usize {
            self.releases.load(Ordering::SeqCst)
        }
    }

    impl Renderer for CountingRenderer {
        fn load(&self, page: &PageRef) -> Result<crate::render::PageLoad, RenderError> {
            self.loads.fetch_add(1, Ordering::SeqCst);
            self.urls.lock().unwrap().push(page.url().to_string());
            match self.load_error.lock().unwrap().take() {
                Some(e) => Err(e),
                None => Ok(crate::render::PageLoad::new(page.url())),
            }
        }
        fn capture_screenshot(&self, _: &ScreenshotOptions) -> Result<Screenshot, RenderError> {
            self.renders.fetch_add(1, Ordering::SeqCst);
            Ok(Screenshot::new(
                crate::render::ImageFormat::Png,
                1,
                1,
                vec![0],
            ))
        }
        fn element_visibility(&self, _: &ElementRef) -> Result<ElementVisibility, RenderError> {
            self.renders.fetch_add(1, Ordering::SeqCst);
            Ok(ElementVisibility::new(true))
        }
        fn bounding_box(&self, _: &ElementRef) -> Result<BoundingBox, RenderError> {
            self.renders.fetch_add(1, Ordering::SeqCst);
            Ok(BoundingBox::new(1.0, 2.0, 3.0, 4.0))
        }
        fn load_interactive(&self, page: &PageRef) -> Result<InteractivePageLoad, RenderError> {
            self.loads.fetch_add(1, Ordering::SeqCst);
            self.urls.lock().unwrap().push(page.url().to_string());
            if let Some(f) = self.during_load_interactive.lock().unwrap().take() {
                f();
            }
            Ok(InteractivePageLoad::new(
                crate::render::PageLoad::new(page.url()),
                crate::interactive::InteractivePageId::new("s", 0).unwrap(),
            ))
        }
        fn dom_snapshot(&self) -> Result<HostDomSnapshot, RenderError> {
            self.renders.fetch_add(1, Ordering::SeqCst);
            if let Some(f) = self.during_dom_snapshot.lock().unwrap().take() {
                f();
            }
            Ok(HostDomSnapshot::new(
                crate::interactive::InteractivePageId::new("s", 0).unwrap(),
                "https://a.example/",
                r#"<p data-fandhe-n="0">a</p>"#.to_owned(),
                1,
                "snap",
            )
            .unwrap())
        }
        fn page_cookies(&self) -> Result<PageCookies, RenderError> {
            self.page_cookies.lock().unwrap().take().expect("asked")()
        }
        fn release_interactive(&self) {
            self.releases.fetch_add(1, Ordering::SeqCst);
            if let Some(f) = self.during_release.lock().unwrap().take() {
                f();
            }
        }
        fn capture_frozen_screenshot(
            &self,
            capture: &crate::render::FrozenCapture,
            check: &mut dyn FnMut(&crate::render::FrozenDom) -> Result<(), RenderError>,
        ) -> Result<Screenshot, RenderError> {
            self.check_frozen(capture, check)?;
            self.frozen_shots.fetch_add(1, Ordering::SeqCst);
            Ok(Screenshot::new(
                crate::render::ImageFormat::Png,
                1,
                1,
                vec![7],
            ))
        }
        fn measure_frozen(
            &self,
            capture: &FrozenCapture,
            check: &mut dyn FnMut(&FrozenDom) -> Result<(), RenderError>,
        ) -> Result<FrozenLayout, RenderError> {
            let dom = self.check_frozen(capture, check);
            let hook = self.during_measure.lock().unwrap().take();
            if let Some(f) = hook {
                f();
            }
            let dom = dom?;
            let n = self.measures.fetch_add(1, Ordering::SeqCst);
            // 1 つ目の要素の x に、何回目の測定かを入れる。
            let mut boxes = vec![(0, None); dom.elements.len()];
            boxes[0].1 = Some(BoundingBox::new(n as f64, 0.0, 1.0, 1.0));
            let mut y = f64::from(capture.scroll[1]);
            if let Some(max) = *self.long.lock().unwrap() {
                y = y.min(max);
                // html・head・body の次から。
                for (b, (top, height)) in boxes.iter_mut().skip(3).zip(LONG_RECTS) {
                    b.1 = Some(BoundingBox::new(0.0, top - y, 100.0, height));
                }
            }
            Ok(FrozenLayout::new(dom.elements, Vec::new(), boxes).with_scroll([0.0, y]))
        }
        fn set_viewport(&self, width: u32, height: u32) -> Result<(), RenderError> {
            *self.viewport.lock().unwrap() = Some((width, height));
            Ok(())
        }
        fn viewport(&self) -> Option<(u32, u32)> {
            let hook = self.during_viewport.lock().unwrap().take();
            if let Some(f) = hook {
                f();
            }
            *self.viewport.lock().unwrap()
        }
    }

    /// テスト用のプロファイルのディレクトリを、破棄（アサーションの失敗を含む）のときに消す。
    struct DirGuard(std::path::PathBuf);

    impl Drop for DirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 戻り値は `let (_dir, app) = ...` で受ける（後に束縛した `app` が先に破棄され、その後でディレクトリを消す）。
    fn interactive_app(r: Arc<CountingRenderer>, name: &str) -> (DirGuard, AppState) {
        let dir = fandhe_browser_profile::test_base_dir()
            .join(format!("fandhe-core-{name}-{}", std::process::id()));
        let profile = Arc::new(Profile::open(&dir).expect("profile"));
        (
            DirGuard(dir),
            AppState::new(profile, r).allow_interactive_for_tests(),
        )
    }

    /// 操作モードの確定結果まで進める（読み込み → 検査 → 保存）。
    fn commit_interactive_page(app: &AppState) -> NavigationGeneration {
        let g = app.navigation().begin_interactive_navigation().unwrap();
        let (_, snap) = app
            .load_interactive(g, &PageRef::new("https://b.example/"))
            .unwrap();
        let sync = crate::interactive::build_interactive_document(snap).unwrap();
        app.commit_interactive(g, sync).unwrap();
        g
    }

    /// `try_dom_snapshot_at` を別スレッドで呼び、期限までに戻った結果を返す（#1716・#1712）。待つ取り方に戻って期限に
    /// 達したら、`release` でゲートの持ち主を離してからスレッドを回収し、失敗にする（固まらずに落ちる）。戻った場合は
    /// 期限まで待たない。
    fn try_dom_snapshot_at_or_release(
        app: &AppState,
        g: NavigationGeneration,
        release: impl FnOnce(),
    ) -> Result<HostDomSnapshot, RenderError> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            s.spawn(move || {
                let _ = tx.send(app.try_dom_snapshot_at(g));
            });
            match rx.recv_timeout(std::time::Duration::from_secs(10)) {
                Ok(r) => r,
                Err(e) => {
                    // 先に離す（scope は抜ける前に、ゲートを待つスレッドを回収する）。
                    release();
                    panic!("try_dom_snapshot_at waited for the gate: {e}");
                }
            }
        })
    }

    const A: &str = "https://a.example";
    #[cfg(not(windows))]
    const MARK: &str = "mark-v";

    /// 操作モードのログインを `A` と b.example で保存できる、操作モードのページを開いた状態。
    #[cfg(not(windows))]
    fn login_app(name: &str) -> (DirGuard, Arc<AppState>, Arc<CountingRenderer>) {
        let r = CountingRenderer::new();
        let (dir, app) = interactive_app(Arc::clone(&r), name);
        let app = app
            .with_profile_cookies(FetchOptions::new(), || {})
            .unwrap()
            .with_login_origins(&[A.to_owned(), "https://b.example".to_owned()]);
        commit_interactive_page(&app);
        (dir, Arc::new(app), r)
    }

    #[cfg(not(windows))]
    fn cookies(doc_seq: u64, url: &str, cookies: &[&str]) -> PageCookies {
        let page = InteractivePageId::new("s", doc_seq).unwrap();
        let cookies = cookies.iter().map(|c| (*c).to_owned()).collect();
        PageCookies::new(page, url, cookies)
    }

    #[cfg(not(windows))]
    fn answer(
        r: &CountingRenderer,
        f: impl FnOnce() -> Result<PageCookies, RenderError> + Send + 'static,
    ) {
        *r.page_cookies.lock().unwrap() = Some(Box::new(f));
    }

    /// プロファイルから `url` へ送る Cookie。
    #[cfg(not(windows))]
    fn profile_cookie(app: &AppState, url: &str) -> Option<String> {
        let mut jar = app.profile_fetcher.as_ref().unwrap().saved_jar().unwrap();
        let value = jar.header(&Url::parse(url).unwrap(), false)?;
        Some(value.to_str().unwrap().to_owned())
    }

    /// `PROF-7`（TASK-139・MS-11）: 頼んだときだけ保存し、ほかのプロファイルへは渡らない。消すとそのオリジンの分だけが消え、
    /// 書けなければエラーになり、やり直せる。
    #[cfg(not(windows))]
    #[test]
    fn prof_7_interactive_login_is_saved_and_cleared_on_request() {
        let (dir, app, r) = login_app("login-save");
        let (_other_dir, other, _) = login_app("login-save-other");
        let path = dir.0.join("cookies/cookies.toml");
        let file = || std::fs::read_to_string(&path).unwrap();
        let g = app.navigation.current_generation();
        assert_eq!(profile_cookie(&app, "https://a.example/"), None);

        let keep = format!("keep={MARK}; Expires=Fri, 31 Dec 2094 00:00:00 GMT");
        answer(&r, move || {
            Ok(cookies(0, "https://a.example/x", &[&keep, "session=1"]))
        });
        let saved = app.save_interactive_login(g, A).unwrap();
        assert_eq!((saved.saved, saved.memory_only), (1, 1));
        let sent = profile_cookie(&app, "https://a.example/x");
        assert_eq!(sent.as_deref(), Some("keep=mark-v; session=1"));
        assert!(file().contains(MARK) && !file().contains("session"));
        assert_eq!(profile_cookie(&other, "https://a.example/x"), None);

        let b = "b=1; Expires=Fri, 31 Dec 2094 00:00:00 GMT";
        answer(&r, move || Ok(cookies(0, "https://b.example/", &[b])));
        app.save_interactive_login(g, "https://b.example").unwrap();

        // 頼んだ後に消したら、後から届いたものを書き戻さない。
        let clearing = Arc::clone(&app);
        answer(&r, move || {
            let done = clearing.clear_saved_login("https://b.example").unwrap();
            assert_eq!(done.cleared, 1);
            Ok(cookies(0, "https://b.example/", &[b]))
        });
        let e = app
            .save_interactive_login(g, "https://b.example")
            .unwrap_err();
        assert!(matches!(e, LoginError::Render(RenderError::Stale)), "{e:?}");
        assert_eq!(profile_cookie(&app, "https://b.example/"), None);
        answer(&r, move || Ok(cookies(0, "https://b.example/", &[b])));
        app.save_interactive_login(g, "https://b.example").unwrap();

        // 消すのは、操作モードのページが無くてもできる。
        commit_static_page(&app, "<p>a</p>");
        let moved = dir.0.join("moved");
        std::fs::rename(&path, &moved).unwrap();
        std::fs::create_dir(&path).unwrap();
        let failed = app.clear_saved_login(A).unwrap_err();
        assert!(matches!(failed, LoginError::NotWritten(_)), "{failed:?}");
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&moved, &path).unwrap();
        assert!(file().contains(MARK));
        app.clear_saved_login(A).unwrap();
        assert!(!file().contains(MARK) && file().contains("b=1"));
        assert_eq!(profile_cookie(&app, "https://a.example/x"), None);
        let sent = profile_cookie(&app, "https://b.example/");
        assert_eq!(sent.as_deref(), Some("b=1"));
        for bad in [
            "null",
            "*",
            "https://a.example/",
            "about:blank",
            "a.example",
        ] {
            let e = app.clear_saved_login(bad).unwrap_err();
            assert!(matches!(e, LoginError::NotAllowed), "{bad}");
        }
    }

    /// `PROF-7`（TASK-139・MS-11）: 断ったときは保存済みの Cookie を変えず、エラーに値を出さない。ページの違いは、
    /// 描画層のエラーより先に返す。
    #[cfg(not(windows))]
    #[test]
    fn prof_7_refused_interactive_login_changes_nothing() {
        type Make = fn(Arc<AppState>) -> Result<PageCookies, RenderError>;
        const OK: &[&str] = &["sid=mark-v"];
        let url = "https://a.example/";
        let cases: [(&str, Make); 14] = [
            ("Render(Stale)", |app| {
                app.navigation().begin_interactive_navigation().unwrap();
                Ok(cookies(0, "https://a.example/", OK))
            }),
            // 頼んでいる間に、ほかの要求（`/ai/snapshot` の取り直し）がホストを失ってページを無効にした（#1893）。
            ("Render(SessionLost)", |app| {
                let nav = app.navigation();
                nav.invalidate_interactive(nav.current_generation())
                    .unwrap();
                Err(RenderError::SessionLost)
            }),
            ("Render(SessionLost)", |app| {
                let nav = app.navigation();
                nav.invalidate_interactive(nav.current_generation())
                    .unwrap();
                Ok(cookies(0, "https://a.example/", OK))
            }),
            ("Render(Stale)", |app| {
                commit_static_page(&app, "<p>a</p>");
                Err(RenderError::HostUnavailable)
            }),
            ("Render(Stale)", |_| {
                Ok(cookies(1, "https://a.example/", OK))
            }),
            ("Render(Unsupported)", |_| Err(RenderError::Unsupported)),
            ("OriginMismatch", |_| {
                Ok(cookies(0, "https://b.example/", OK))
            }),
            ("OriginMismatch", |_| {
                Ok(cookies(0, "http://a.example/", OK))
            }),
            ("OriginMismatch", |_| {
                Ok(cookies(0, "https://a.example:8443/", OK))
            }),
            ("OriginMismatch", |_| Ok(cookies(0, "about:blank", OK))),
            ("NoCookies", |_| Ok(cookies(0, "https://a.example/", &[]))),
            ("NoCookies", |_| {
                let other_path = ["sid=mark-v; Path=/other"];
                Ok(cookies(0, "https://a.example/", &other_path))
            }),
            ("TooLarge", |_| {
                Ok(cookies(0, "https://a.example/", &["sid=mark-v"; 51]))
            }),
            ("TooLarge", |_| {
                let long = format!("sid=mark-v{}", "x".repeat(5120));
                Ok(cookies(0, "https://a.example/", &[&long]))
            }),
        ];
        for (i, (want, make)) in cases.into_iter().enumerate() {
            let (_dir, app, r) = login_app(&format!("login-refuse-{i}"));
            let g = app.navigation.current_generation();
            answer(&r, || Ok(cookies(0, "https://a.example/", &["old=1"])));
            app.save_interactive_login(g, A).unwrap();
            let moving = Arc::clone(&app);
            answer(&r, move || make(moving));
            let e = app.save_interactive_login(g, A).unwrap_err();
            assert_eq!(format!("{e:?}"), want, "{i}");
            assert!(!e.to_string().contains(MARK), "{i}");
            assert_eq!(profile_cookie(&app, url).as_deref(), Some("old=1"), "{i}");
        }
        let debug = format!("{:?}", cookies(0, url, OK));
        assert_eq!(debug, "PageCookies { cookies_len: 1, .. }");
    }

    /// `PROF-7`・`AISNAP-21`（TASK-139・MS-11・#1893）: ai が世代を確かめた後に、ほかの要求がホストを失ってページを
    /// 無効にしていたら、ホストへ頼まずに `SessionLost`（`NotInteractive`・`Stale` にしない）。操作モードの要求に共通。
    #[cfg(not(windows))]
    #[test]
    fn aisnap21_requests_after_host_lost_are_session_lost() {
        let (_dir, app, r) = login_app("login-lost");
        let g = app.navigation.current_generation();
        app.navigation.invalidate_interactive(g).unwrap();
        let renders = r.renders();
        // `page_cookies` は、応答を用意していないと panic する。
        let e = app.save_interactive_login(g, A).unwrap_err();
        assert_eq!(format!("{e:?}"), "Render(SessionLost)");
        let e = app.dom_snapshot_at(g).unwrap_err();
        assert_eq!(format!("{e:?}"), "SessionLost");
        assert_eq!(r.renders(), renders, "no request to the host");
        // 新しい navigate が始まった後は `Stale`。
        app.navigation.begin_interactive_navigation().unwrap();
        let e = app.dom_snapshot_at(g).unwrap_err();
        assert_eq!(format!("{e:?}"), "Stale");
    }

    /// `PROF-7`・`REPAIR-3`（TASK-139・MS-11）: 許していないオリジン・保存しない構成・操作モードでないページは、
    /// 描画層へ送る前に断る。
    #[test]
    fn prof_7_interactive_login_is_refused_before_asking_host() {
        let r = CountingRenderer::new();
        let (_dir, mut app) = interactive_app(Arc::clone(&r), "login-before");
        let g = commit_interactive_page(&app);
        let save = |app: &AppState, g| {
            let e = app.save_interactive_login(g, A).unwrap_err();
            format!("{e:?}")
        };
        // `page_cookies` は、応答を用意していないと panic する。
        assert_eq!(save(&app, g), "NotAllowed");
        app.login_origins = vec![A.to_owned()];
        assert_eq!(save(&app, g), "NotPersistent");
        let e = app.clear_saved_login(A).unwrap_err();
        assert!(matches!(e, LoginError::NotPersistent));

        let app = app
            .with_profile_cookies(FetchOptions::new(), || {})
            .unwrap();
        if cfg!(windows) {
            assert_eq!(save(&app, g), "NotPersistent");
            return;
        }
        let static_page = commit_static_page(&app, "<p>a</p>");
        assert_eq!(save(&app, g), "Render(Stale)");
        assert_eq!(save(&app, static_page), "Render(NotInteractive)");
    }

    /// 静的なページを確定させる（写しの撮影の試験用）。
    fn commit_static_page(app: &AppState, html: &str) -> NavigationGeneration {
        let g = app.navigation().begin_navigation().unwrap();
        app.navigation()
            .commit_navigation(g, NavigationResult::new("https://c.example/#top", html))
            .unwrap();
        g
    }

    /// `CDP-8`・S-6: 静的なページの写しを描いて撮り、予約の世代と静的モードを返す。スクリプトが動く撮影は呼ばず、
    /// 撮った後の描画系の呼び出しは今のページを読み直す（写しを描くとホストは今のページを閉じるため）。
    #[test]
    fn cdp8_frozen_capture_returns_shot_and_invalidates_loaded() {
        let r = CountingRenderer::new();
        let (_dir, app) = interactive_app(Arc::clone(&r), "frozen-ok");
        let g = commit_static_page(&app, "<p>a</p><input name=q>");
        app.element_visibility(&ElementRef::Selector("p".into()))
            .unwrap();
        assert_eq!(r.loads(), 1);
        let renders = r.renders();

        let clip = FrozenArea::Clip {
            x: 1,
            y: 2,
            width: 3,
            height: 4,
        };
        let shot = app.capture_frozen_screenshot(clip, None).unwrap();
        assert_eq!((shot.generation, shot.mode), (g, PageMode::Static));
        assert_eq!(shot.screenshot.data, vec![7]);
        assert_eq!(r.frozen(), [("https://c.example/#top".to_owned(), clip)]);
        assert_eq!(
            (r.renders(), r.loads()),
            (renders, 1),
            "no script-running capture"
        );

        app.element_visibility(&ElementRef::Selector("p".into()))
            .unwrap();
        assert_eq!(
            r.loads(),
            2,
            "the page is loaded again after the frozen capture"
        );
    }

    /// `RENDER-9`・`AISNAP-19`・`CDP-8`・TASK-134・#1964: 値の入った伏せる `input` がある文書は、値を空にした写しを描画層へ渡して
    /// 撮る。描画層が値の残る DOM を作れば、木 A との照合で断って画像を返さない。
    #[test]
    fn render9_frozen_capture_sends_blanked_copy() {
        let r = CountingRenderer::new();
        let (_dir, app) = interactive_app(Arc::clone(&r), "frozen-blank");
        let login = "<form><input name=user value=alice><input type=password value=secret></form>";
        commit_static_page(&app, login);
        app.capture_frozen_screenshot(FrozenArea::Viewport, None)
            .unwrap();
        let blanked = "<html><head></head><body><form><input name=\"user\" value=\"alice\">\
            <input type=\"password\"></form></body></html>";
        assert_eq!(*r.frozen_htmls.lock().unwrap(), [blanked]);
        assert_eq!(r.frozen_shots(), 1);

        let mut leaked = crate::frozen::inspect_copy(blanked).unwrap();
        leaked[5].attrs.push(("value".into(), "secret".into()));
        *r.frozen_dom.lock().unwrap() = Some(FrozenDom::new(leaked, 0, 0));
        let shot = app.capture_frozen_screenshot(FrozenArea::Viewport, None);
        assert!(matches!(shot, Err(RenderError::NotCapturable)), "{shot:?}");
        assert_eq!(r.frozen_shots(), 1);
    }

    /// `CDP-8`・`RENDER-9`・S-6・M-3: ページが無い・伏せた世代（静的な世代の印も）・操作モード・値を空にした後の検査で
    /// 断る文書は、描画層へ何も送らない。
    /// 送っていないため、読み込み済みの世代は保つ。
    #[test]
    fn cdp8_frozen_capture_refusals_send_nothing() {
        let r = CountingRenderer::new();
        let (_dir, app) = interactive_app(Arc::clone(&r), "frozen-refuse");
        let err = |app: &AppState| {
            let shot = app.capture_frozen_screenshot(FrozenArea::Viewport, None);
            let shot = format!("{:?}", shot.unwrap_err());
            // #1790: 測る口も同じ文書を同じエラーで断る。
            assert_eq!(format!("{:?}", app.frozen_layout(false).unwrap_err()), shot);
            shot
        };
        assert_eq!(err(&app), "PageNotLoaded");

        commit_static_page(
            &app,
            "<form><textarea autocomplete=cc-number></textarea></form>",
        );
        app.element_visibility(&ElementRef::Selector("form".into()))
            .unwrap();
        let (loads, renders) = (r.loads(), r.renders());
        assert_eq!(err(&app), "NotCapturable");
        assert_eq!(r.renders(), renders, "no script-running capture");
        app.element_visibility(&ElementRef::Selector("form".into()))
            .unwrap();
        assert_eq!(r.loads(), loads, "the loaded generation is kept");
        commit_static_page(&app, "<iframe></iframe>");
        assert_eq!(err(&app), "NotCapturable");
        // `RENDER-9`・TASK-134・MS-12: 値を空にした後の写しを検査して断る文書（`noscript` の中の値・判定できない欄）。
        let long = format!(r#"<input autocomplete="{}" value=s>"#, "x ".repeat(1024));
        for html in [
            "<input type=password value=x><noscript><input type=password value=s></noscript>",
            &long,
        ] {
            crate::frozen::blank_copy(html).unwrap();
            commit_static_page(&app, html);
            assert_eq!(err(&app), "NotCapturable", "{html:.40}");
        }
        let big = "a".repeat(crate::interactive::MAX_INTERACTIVE_HTML_BYTES + 1);
        commit_static_page(&app, &big);
        assert_eq!(err(&app), "TooLarge");
        let g = commit_static_page(&app, "<p>a</p>");
        app.navigation().mark_redact_all(g).unwrap();
        assert_eq!(err(&app), "Redacted");

        commit_interactive_page(&app);
        assert_eq!(err(&app), "NotCapturable");
        assert!(r.frozen().is_empty(), "nothing reaches the renderer");
        assert_eq!(r.frozen_shots(), 0);
    }

    /// `PROF-7`・TASK-116・MS-3、`AISNAP-16`・TASK-127・MS-11: 別の遷移状態の撮影はその文書だけを撮り、共有の状態の
    /// 操作モードのページがホストにある間は、何も送らずに断る。
    #[test]
    fn prof_7_frozen_capture_of_other_state_keeps_interactive_page() {
        let r = CountingRenderer::new();
        let (_dir, app) = interactive_app(Arc::clone(&r), "frozen-of");
        let other = NavigationState::in_context(None);
        let shot = || app.capture_frozen_screenshot_of(&other, FrozenArea::Viewport, None);
        commit_static_page(&app, "<p>shared</p>");
        assert!(matches!(shot(), Err(RenderError::PageNotLoaded)));

        navigate(&other, "https://other.example/");
        shot().unwrap();
        let sent = [("https://other.example/".to_owned(), FrozenArea::Viewport)];
        assert_eq!(r.frozen(), sent);

        commit_interactive_page(&app);
        assert!(matches!(shot(), Err(RenderError::NotCapturable)));
        assert_eq!((r.frozen(), r.releases()), (sent.to_vec(), 0));

        // 操作モードを抜けたら撮れる。
        commit_static_page(&app, "<p>shared</p>");
        shot().unwrap();
    }

    /// `PROF-7`・TASK-116・MS-3: 写しの撮影と測定は、ブラウザコンテキストの値を描画層へ渡す（既定は `None`）。同じ文書でも、
    /// 別のコンテキストで測った値は使い回さない。
    #[test]
    fn prof_7_frozen_capture_and_layout_carry_the_browser_context() {
        let r = CountingRenderer::new();
        let (_dir, app) = interactive_app(Arc::clone(&r), "frozen-context");
        commit_static_page(&app, "<p>shared</p>");
        let [a_nav, b_nav] = ["a", "b"].map(|c| NavigationState::in_context(Some(c.to_owned())));
        navigate(&a_nav, "https://other.example/");
        navigate(&b_nav, "https://other.example/");
        let nth = |nav| app.frozen_layout_of(nav, false).unwrap().rect(0);

        app.capture_frozen_screenshot(FrozenArea::Viewport, None)
            .unwrap();
        app.capture_frozen_screenshot_of(&a_nav, FrozenArea::Viewport, None)
            .unwrap();
        app.frozen_layout(false).unwrap();
        let a = nth(&a_nav);
        assert_eq!(nth(&a_nav), a, "remembered");
        assert_ne!(nth(&b_nav), a);
        let want = [None, Some("a"), None, Some("a"), Some("b")];
        assert_eq!(
            *r.contexts.lock().unwrap(),
            want.map(|c| c.map(str::to_owned))
        );
    }

    /// `PROF-7`・TASK-116・MS-3: ブラウザコンテキストを指定せずに作った状態は、既定のものとして描かずに断る。
    #[test]
    fn prof_7_state_without_a_browser_context_is_not_drawn() {
        let r = CountingRenderer::new();
        let (_dir, app) = interactive_app(Arc::clone(&r), "frozen-no-context");
        let nav = NavigationState::new();
        navigate(&nav, "https://other.example/");
        let shot = app.capture_frozen_screenshot_of(&nav, FrozenArea::Viewport, None);
        assert!(matches!(shot, Err(RenderError::NotCapturable)));
        let layout = app.frozen_layout_of(&nav, false);
        assert!(matches!(layout, Err(RenderError::NotCapturable)));
        assert!(r.frozen().is_empty(), "nothing reaches the renderer");
    }

    /// `CDP-8`・S-6: 描画層の DOM が写しの木と食い違う（欄が増えた・属性が違う）・別の文書や shadow root がある・`Stale`
    /// のときは画像を返さず、スクリプトが動く撮影へ落とさない。どれも読み込み済みの世代を無効にする。
    #[test]
    fn cdp8_frozen_capture_failures_after_sending_invalidate_loaded() {
        use crate::render::{FrozenDom, FrozenElement};
        let html = "<p id=a>a</p>";
        let tree = crate::frozen::inspect_copy(html).unwrap();
        let mut extra = tree.clone();
        extra.push(FrozenElement::new(
            Some("http://www.w3.org/1999/xhtml".into()),
            "input",
            vec![("type".into(), "password".into())],
        ));
        let mut attr = tree.clone();
        attr[3].attrs[0].1 = "b".into();
        let cases: Vec<(Option<FrozenDom>, Option<RenderError>, &str)> = vec![
            (Some(FrozenDom::new(extra, 0, 0)), None, "NotCapturable"),
            (Some(FrozenDom::new(attr, 0, 0)), None, "NotCapturable"),
            (
                Some(FrozenDom::new(tree.clone(), 1, 0)),
                None,
                "NotCapturable",
            ),
            (
                Some(FrozenDom::new(tree.clone(), 0, 1)),
                None,
                "NotCapturable",
            ),
            (None, Some(RenderError::Stale), "Stale"),
        ];
        for (dom, error, want) in cases {
            let r = CountingRenderer::new();
            let (_dir, app) = interactive_app(Arc::clone(&r), "frozen-fail");
            commit_static_page(&app, html);
            app.element_visibility(&ElementRef::Selector("p".into()))
                .unwrap();
            let renders = r.renders();
            *r.frozen_dom.lock().unwrap() = dom;
            *r.frozen_error.lock().unwrap() = error;
            let got = app
                .capture_frozen_screenshot(FrozenArea::Viewport, None)
                .unwrap_err();
            assert_eq!(format!("{got:?}"), want);
            assert_eq!(r.frozen().len(), 1);
            assert_eq!(
                (r.frozen_shots(), r.renders()),
                (0, renders),
                "no image, no fallback"
            );
            app.element_visibility(&ElementRef::Selector("p".into()))
                .unwrap();
            assert_eq!(r.loads(), 2, "{want}: the page is loaded again");
        }
    }

    /// M-4（`CDP-8`・#1790）: 同じ文書・同じ画面の大きさなら覚えた値を返し、`refresh` なら測り直す。文書か画面の大きさが
    /// 変わった後と、別の状態の（世代の番号が同じ）文書には返さない。伏せた世代と操作モードになった後は断る。
    #[test]
    fn cdp8_frozen_layout_is_remembered_per_document_and_viewport() {
        let r = CountingRenderer::new();
        let (_dir, app) = interactive_app(Arc::clone(&r), "layout-memo");
        let nth = |refresh| app.frozen_layout(refresh).unwrap().rect(0).unwrap().x;
        commit_static_page(&app, "<p>a</p><input name=q>");
        app.element_visibility(&ElementRef::Selector("p".into()))
            .unwrap();
        assert_eq!((nth(false), nth(false)), (0.0, 0.0));
        assert_eq!(r.measures(), 1);
        assert_eq!(nth(true), 1.0);
        assert_eq!(
            r.frozen()[0],
            ("https://c.example/#top".to_owned(), FrozenArea::Viewport)
        );
        app.element_visibility(&ElementRef::Selector("p".into()))
            .unwrap();
        assert_eq!(r.loads(), 2, "the page is loaded again after measuring");

        *r.viewport.lock().unwrap() = Some((800, 600));
        assert_eq!(nth(false), 2.0, "another viewport");
        let g = commit_static_page(&app, "<p>a</p><input name=q>");
        assert_eq!(nth(false), 3.0, "another document");

        let other = NavigationState::in_context(None);
        assert!(matches!(
            app.frozen_layout_of(&other, false),
            Err(RenderError::PageNotLoaded)
        ));
        while other.begin_navigation().unwrap() != g {}
        other
            .commit_navigation(g, NavigationResult::new("https://d.example/", "<b>d</b>"))
            .unwrap();
        let layout = app.frozen_layout_of(&other, false).unwrap();
        assert_eq!(layout.elements().last().unwrap().local_name, "b");

        assert_eq!(nth(false), 5.0);
        app.navigation().mark_redact_all(g).unwrap();
        assert!(matches!(
            app.frozen_layout(false),
            Err(RenderError::Redacted)
        ));
        commit_static_page(&app, "<p>a</p>");
        assert_eq!(nth(false), 6.0);
        commit_interactive_page(&app);
        for nav in [app.navigation(), &other] {
            assert!(
                matches!(
                    app.frozen_layout_of(nav, true),
                    Err(RenderError::NotCapturable)
                ),
                "the interactive page is not closed"
            );
        }
        assert_eq!(r.measures(), 7);
    }

    /// M-4（`CDP-8`・#1790）: 測る間に文書・画面の大きさが変わるか世代が伏せられたら、値を返さず、覚えもしない。
    /// 描画層の木が写しと食い違うときと、測る途中の失敗も同じ。
    #[test]
    fn cdp8_frozen_layout_is_dropped_when_the_page_changes_while_measuring() {
        type Hook = fn(&CountingRenderer, &NavigationState);
        let cases: [(Hook, &str); 3] = [
            (
                |_, nav| {
                    let g = nav.begin_navigation().unwrap();
                    nav.commit_navigation(g, NavigationResult::new("https://c.example/", "<p>"))
                        .unwrap();
                },
                "Stale",
            ),
            (
                |r, _| *r.viewport.lock().unwrap() = Some((800, 600)),
                "Stale",
            ),
            (
                |_, nav| nav.mark_redact_all(nav.current_generation()).unwrap(),
                "Redacted",
            ),
        ];
        for (hook, want) in cases {
            let r = CountingRenderer::new();
            let (_dir, app) = interactive_app(Arc::clone(&r), "layout-change");
            let app = Arc::new(app);
            commit_static_page(&app, "<p>a</p>");
            let (r2, app2) = (Arc::clone(&r), Arc::clone(&app));
            *r.during_measure.lock().unwrap() =
                Some(Box::new(move || hook(&r2, app2.navigation())));
            let got = format!("{:?}", app.frozen_layout(false).unwrap_err());
            assert_eq!(got, want);
            assert!(app.render.layout.lock().unwrap().is_none(), "{want}");
        }

        let r = CountingRenderer::new();
        let (_dir, app) = interactive_app(Arc::clone(&r), "layout-fail");
        commit_static_page(&app, "<p>a</p>");
        *r.frozen_dom.lock().unwrap() = Some(FrozenDom::new(Vec::new(), 0, 0));
        assert!(matches!(
            app.frozen_layout(false),
            Err(RenderError::NotCapturable)
        ));
        *r.frozen_error.lock().unwrap() = Some(RenderError::Stale);
        assert!(matches!(app.frozen_layout(false), Err(RenderError::Stale)));
        assert_eq!(r.measures(), 0, "not measured after a refusal");
        app.frozen_layout(false).expect("measured again");
        *r.frozen_error.lock().unwrap() = Some(RenderError::Stale);
        assert!(matches!(app.frozen_layout(true), Err(RenderError::Stale)));
        assert!(app.render.layout.lock().unwrap().is_none());
    }

    /// `CDP-8`・#1790: 同じ文書を測る要求が同時に来たら、描くのは 1 回にして同じ値を返す。
    #[test]
    fn cdp8_concurrent_frozen_layouts_measure_once() {
        let r = CountingRenderer::new();
        let (_dir, app) = interactive_app(Arc::clone(&r), "layout-once");
        commit_static_page(&app, "<p>a</p>");
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        *r.during_measure.lock().unwrap() = Some(Box::new(move || {
            entered_tx.send(()).unwrap();
            let _ = go_rx.recv_timeout(std::time::Duration::from_secs(30));
        }));
        std::thread::scope(|s| {
            // 2 つ目の要求が画面の大きさを読んだ時点で、1 つ目の測定を進める。
            let first = s.spawn(|| app.frozen_layout(false).unwrap());
            entered_rx.recv().unwrap();
            *r.during_viewport.lock().unwrap() = Some(Box::new(move || go_tx.send(()).unwrap()));
            let second = app.frozen_layout(false).unwrap();
            assert!(Arc::ptr_eq(&first.join().unwrap(), &second));
        });
        assert_eq!(r.measures(), 1);
    }

    /// 画面の外の要素の試験（#1874）。文書は `LONG_HTML`、画面は 1280x800。
    struct LongPage {
        r: Arc<CountingRenderer>,
        app: Arc<AppState>,
        nav: Arc<NavigationState>,
        _dir: DirGuard,
    }

    /// 要素の文書順番号は 5（収まる）・6（画面の外）・7（画面より大きい）。
    const LONG_HTML: &str = "<a></a><b></b><i></i>";
    /// 要素の、文書の座標での上端と高さ。
    const LONG_RECTS: [(f64, f64); 3] = [(10.0, 50.0), (2000.0, 50.0), (0.0, 900.0)];
    /// `b`（上端 2000・高さ 50）が画面の中央に来る位置。
    const CENTERED: [u32; 2] = [0, 1625];

    impl LongPage {
        fn new(name: &str) -> Self {
            let r = CountingRenderer::new();
            *r.long.lock().unwrap() = Some(3e3);
            let (dir, app) = interactive_app(Arc::clone(&r), name);
            let nav = Arc::new(NavigationState::in_context(None));
            let page = Self {
                r,
                app: Arc::new(app),
                nav,
                _dir: dir,
            };
            page.commit();
            page
        }

        fn commit(&self) {
            let g = self.nav.begin_navigation().unwrap();
            let page = NavigationResult::new("https://c.example/", LONG_HTML);
            self.nav.commit_navigation(g, page).unwrap();
        }

        /// 要素を画面へ出し、収まったかを返す。
        fn scroll_to(&self, order: u64) -> Result<bool, RenderError> {
            crate::script_context::IsolatedLayout::new(&self.app, Arc::clone(&self.nav))
                .scroll_into_view(&self.nav.latest().unwrap(), order)
                .map(|(layout, i)| layout.in_viewport(i).unwrap())
        }

        fn last(&self) -> [u32; 2] {
            *self.r.scrolls.lock().unwrap().last().unwrap()
        }

        /// 測り直したときに、描画層が受けた位置。
        fn measured_at(&self) -> [u32; 2] {
            self.app.frozen_layout_of(&self.nav, true).unwrap();
            self.last()
        }

        fn shot_at(&self, area: FrozenArea, viewport: Option<(u32, u32)>) -> [u32; 2] {
            self.app
                .capture_frozen_screenshot_of(&self.nav, area, viewport)
                .unwrap();
            self.last()
        }
    }

    /// S-3（`CDP-8`・#1874）: 測り直すのは、はみ出した要素を出すときの 1 回だけ。覚えた位置は、その後の測定と、大きさを指定した
    /// 撮影に渡る。ページ全体と、大きさを指定しない撮影は 0。動かす前の矩形は返さず、別の文書を測っても位置は残る。
    #[test]
    fn cdp8_scroll_into_view_moves_the_copy_and_is_remembered() {
        let p = LongPage::new("scroll");
        let y = |order: usize| {
            let layout = p.app.frozen_layout_of(&p.nav, false).unwrap();
            layout.rect(order - 2).unwrap().y
        };
        assert_eq!(y(6), 2000.0);
        assert!(p.scroll_to(5).unwrap());
        assert!(!p.scroll_to(7).unwrap(), "larger than the viewport");
        assert_eq!(p.r.measures(), 1, "not measured again");
        assert!(p.scroll_to(6).unwrap());
        assert_eq!((p.r.measures(), p.last()), (2, CENTERED));
        assert_eq!(y(6), 375.0);
        assert!(p.scroll_to(6).unwrap());
        assert_eq!(p.r.measures(), 2, "already in the viewport");

        let size = Some((1280, 800));
        assert_eq!(p.shot_at(FrozenArea::Viewport, size), CENTERED);
        assert_eq!(p.shot_at(FrozenArea::FullPage, size), [0, 0]);
        assert_eq!(p.shot_at(FrozenArea::Viewport, None), [0, 0]);
        commit_static_page(&p.app, "<p>other</p>");
        p.app.frozen_layout(false).unwrap();
        assert_eq!(p.last(), [0, 0], "another document");
        assert_eq!((y(6), p.last()), (375.0, CENTERED));

        assert!(p.scroll_to(5).unwrap());
        assert_eq!((y(5), p.measured_at()), (10.0, [0, 0]));
    }

    /// S-3（`CDP-8`・#1874）: 文書・画面の大きさが変わった後（元の大きさに戻しても）と、撮影を断る状態になった後は、位置が 0 になる。
    #[test]
    fn cdp8_scroll_position_returns_to_zero() {
        type Change = fn(&LongPage);
        let cases: [(&str, Change); 5] = [
            ("document", LongPage::commit),
            ("viewport", |p| {
                p.app.set_viewport(800, 600).unwrap();
                p.app.set_viewport(1280, 800).unwrap();
            }),
            ("interactive", |p| {
                commit_interactive_page(&p.app);
                commit_static_page(&p.app, "<p>");
            }),
            ("refused", |p| {
                *p.r.frozen_dom.lock().unwrap() = Some(FrozenDom::new(Vec::new(), 0, 0));
                let shot = p
                    .app
                    .capture_frozen_screenshot_of(&p.nav, FrozenArea::FullPage, None);
                assert!(matches!(shot, Err(RenderError::NotCapturable)));
            }),
            // 覚えた位置まで動かせなくなったら、別の位置の値を返さない。
            ("moved", |p| {
                *p.r.long.lock().unwrap() = Some(1000.0);
                let layout = p.app.frozen_layout_of(&p.nav, true);
                assert!(matches!(layout, Err(RenderError::Stale)));
            }),
        ];
        for (name, change) in cases {
            let p = LongPage::new(&format!("scroll-{name}"));
            assert!(p.scroll_to(6).unwrap());
            p.app.set_viewport(1280, 800).unwrap();
            assert_eq!(p.measured_at(), CENTERED, "{name}: the same size");
            change(&p);
            assert_eq!(p.measured_at(), [0, 0], "{name}");
        }
    }

    /// S-3・S-4（`CDP-8`・#1874）: 動かしても収まらない・実際の位置が小数・動かせない旧ホストでは、位置も覚えた値も変えない。
    /// 動かす間に文書か画面の大きさが変わったら（元の大きさに戻っても）、値を返さず 0 のままにする。
    #[test]
    fn cdp8_scroll_into_view_keeps_the_position_when_it_fails() {
        let p = LongPage::new("scroll-fail");
        let before = p.app.frozen_layout_of(&p.nav, false).unwrap();
        for (max, error) in [
            (1000.0, None),
            (1600.5, None),
            (3e3, Some(RenderError::Unsupported)),
        ] {
            *p.r.long.lock().unwrap() = Some(max);
            if let Some(e) = error {
                // 先に今の位置の値を覚えさせてあるので、次に描くのは動かす測定。
                *p.r.frozen_error.lock().unwrap() = Some(e);
            }
            p.r.scrolls.lock().unwrap().clear();
            assert!(!p.scroll_to(6).unwrap());
            assert_eq!(*p.r.scrolls.lock().unwrap(), [CENTERED], "tried once");
            let after = p.app.frozen_layout_of(&p.nav, false).unwrap();
            assert!(Arc::ptr_eq(&before, &after));
        }
        assert_eq!(p.measured_at(), [0, 0]);

        assert!(p.scroll_to(6).unwrap());
        *p.r.frozen_error.lock().unwrap() = Some(RenderError::Unsupported);
        assert!(!p.scroll_to(5).unwrap());
        assert_eq!(p.measured_at(), CENTERED, "not from zero");
    }

    /// S-3・S-4（`CDP-8`・#1874）: 動かす間に文書か画面の大きさが変わったら（元の大きさに戻っても）、測った結果が何でも
    /// [`RenderError::Stale`] で、位置は 0。伏せた世代になったら [`RenderError::Redacted`]。
    #[test]
    fn cdp8_scroll_into_view_is_refused_when_the_page_changes_while_measuring() {
        type Failure = fn() -> Option<RenderError>;
        let outcomes: [(&str, f64, Failure); 5] = [
            ("fits", 3e3, || None),
            ("does not fit", 1000.0, || None),
            ("fraction", 1600.5, || None),
            ("unsupported", 3e3, || Some(RenderError::Unsupported)),
            ("timeout", 3e3, || Some(RenderError::Timeout)),
        ];
        type Change = fn(&LongPage);
        let changes: [(&str, Change, &str); 4] = [
            ("document", LongPage::commit, "Err(Stale)"),
            (
                "resized",
                |p| p.app.set_viewport(800, 600).unwrap(),
                "Err(Stale)",
            ),
            (
                "resized and back",
                |p| {
                    p.app.set_viewport(800, 600).unwrap();
                    p.app.set_viewport(1280, 800).unwrap();
                },
                "Err(Stale)",
            ),
            (
                "redacted",
                |p| p.nav.mark_redact_all(p.nav.current_generation()).unwrap(),
                "Err(Redacted)",
            ),
        ];
        let mut wrong = Vec::new();
        for (outcome, max, error) in outcomes {
            for (name, change, want) in changes {
                // 位置が 0 のときと、動かした後（画面の外は 5 番）。
                for order in [6, 5] {
                    let p = Arc::new(LongPage::new("scroll-change"));
                    if order == 5 {
                        assert!(p.scroll_to(6).unwrap());
                    }
                    p.app.frozen_layout_of(&p.nav, false).unwrap();
                    *p.r.long.lock().unwrap() = Some(max);
                    *p.r.frozen_error.lock().unwrap() = error();
                    let p2 = Arc::clone(&p);
                    *p.r.during_measure.lock().unwrap() = Some(Box::new(move || change(&p2)));
                    let got = format!("{:?}", p.scroll_to(order));
                    // 描画層だけを元の大きさに戻す（`AppState::set_viewport` が位置を消すのに頼らない）。
                    p.r.set_viewport(1280, 800).unwrap();
                    if got != want || (want == "Err(Stale)" && p.measured_at() != [0, 0]) {
                        wrong.push(format!("{outcome} / {name} / {order}: {got}"));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// S-3（`CDP-8`・#1874）: 動かす前の値を測った後に位置が 0 に戻っていたら、その値をもとに動かさない。
    #[test]
    fn cdp8_scroll_into_view_refuses_a_value_of_another_position() {
        let p = LongPage::new("scroll-from");
        assert!(p.scroll_to(6).unwrap());
        let document = p.nav.latest().unwrap();
        let (from, index) = crate::script_context::IsolatedLayout::new(&p.app, Arc::clone(&p.nav))
            .measure_element(&document, 5)
            .unwrap();
        p.app.set_viewport(800, 600).unwrap();
        p.app.set_viewport(1280, 800).unwrap();
        *p.r.frozen_error.lock().unwrap() = Some(RenderError::Unsupported);
        let moved = p
            .app
            .scroll_frozen_of(&p.nav, &document, &from, index, [0, 0]);
        assert!(matches!(moved, Err(RenderError::Stale)), "{moved:?}");
    }

    /// `AISNAP-17`・`RENDER-9`・#1624: 操作モードで機密の入力の印がある世代は撮影せず、ホストへ送らずに
    /// [`RenderError::Redacted`]。新しい navigate で印が外れると撮れ、予約で確定した世代とモードを返す。
    #[test]
    fn render9_capture_refuses_redacted_interactive_generation() {
        let r = CountingRenderer::new();
        let (_dir, app) = interactive_app(Arc::clone(&r), "capture-redacted");
        let g = commit_interactive_page(&app);
        app.navigation().mark_redact_all(g).unwrap();
        let renders = r.renders();
        assert!(matches!(
            app.capture_screenshot(&ScreenshotOptions::new()),
            Err(RenderError::Redacted)
        ));
        assert_eq!(r.renders(), renders, "no request to the host");

        let g2 = app.navigation().begin_navigation().unwrap();
        app.navigation()
            .commit_navigation(g2, NavigationResult::new("https://c.example/", "<p>c</p>"))
            .unwrap();
        let shot = app.capture_screenshot(&ScreenshotOptions::new()).unwrap();
        assert_eq!((shot.generation, shot.mode), (g2, PageMode::Static));
        assert_eq!(shot.screenshot.data, vec![0]);
        assert_eq!(
            r.urls().last().map(String::as_str),
            Some("https://c.example/")
        );
    }

    /// `RENDER-9`・#1624: 印のない操作モードの世代は、読み直さずに撮り、その世代と操作モードを返す。印で断るのは操作
    /// モードだけ（静的なページはホストが URL を読み直し、入力した値を持たない）。
    #[test]
    fn render9_capture_returns_generation_and_mode() {
        let r = CountingRenderer::new();
        let (_dir, app) = interactive_app(Arc::clone(&r), "capture-mode");
        let g = commit_interactive_page(&app);
        let loads = r.loads();
        let shot = app.capture_screenshot(&ScreenshotOptions::new()).unwrap();
        assert_eq!((shot.generation, shot.mode), (g, PageMode::Interactive));
        assert_eq!(r.loads(), loads, "no static reload");

        let g2 = app.navigation().begin_navigation().unwrap();
        app.navigation()
            .commit_navigation(g2, NavigationResult::new("https://c.example/", "<p>c</p>"))
            .unwrap();
        app.navigation().mark_redact_all(g2).unwrap();
        let shot = app.capture_screenshot(&ScreenshotOptions::new()).unwrap();
        assert_eq!((shot.generation, shot.mode), (g2, PageMode::Static));
    }

    /// #1709・`AISNAP-18`・TASK-129・MS-11: 先行する処理が描画ゲートを持つ間に `try_dom_snapshot_at` を呼ぶと、待たずに
    /// [`RenderError::Busy`] が返り、ホストへ要求を送らない。確定結果は残る。
    #[test]
    fn try_dom_snapshot_at_is_busy_while_the_gate_is_held() {
        let r = CountingRenderer::new();
        let (_dir, app) = interactive_app(r.clone(), "try-busy");
        let g = commit_interactive_page(&app);
        let renders = r.renders();
        let held = app.render.loaded.lock().unwrap();
        let got = try_dom_snapshot_at_or_release(&app, g, || drop(held));
        assert!(matches!(got, Err(RenderError::Busy)));
        assert_eq!(r.renders(), renders, "no request while the gate is held");
        assert!(app.navigation().latest().is_some(), "the result is kept");
    }

    /// #1709・`AISNAP-18`・TASK-129・MS-11: ゲートが空いていれば、`try_dom_snapshot_at` は `dom_snapshot_at` と同じ結果を
    /// 返す（いまの世代なら同じ DOM、古い世代なら [`RenderError::Stale`]）。
    #[test]
    fn try_dom_snapshot_at_matches_dom_snapshot_at_when_free() {
        let r = CountingRenderer::new();
        let (_dir, app) = interactive_app(r.clone(), "try-free");
        let old = commit_interactive_page(&app);
        let g = commit_interactive_page(&app);
        let renders = r.renders();
        assert_eq!(
            app.try_dom_snapshot_at(g).unwrap(),
            app.dom_snapshot_at(g).unwrap()
        );
        assert_eq!(r.renders(), renders + 2);
        assert!(matches!(app.dom_snapshot_at(old), Err(RenderError::Stale)));
        assert!(matches!(
            app.try_dom_snapshot_at(old),
            Err(RenderError::Stale)
        ));
        assert_eq!(
            r.renders(),
            renders + 2,
            "no request for a stale generation"
        );
    }

    /// #1709・`AISNAP-18`・TASK-129・MS-11・#1638: 持ち主がゲートを持つ間に登録された停止（静的な navigate の開始）は、
    /// `Busy` を返した側が取り残さず、持ち主が使い終わった時点で行う（持ち主の要求の中で同期して止め、固定の待ちを使わない）。
    #[test]
    fn try_dom_snapshot_at_busy_leaves_the_stop_to_the_holder() {
        let r = CountingRenderer::new();
        let (_dir, app) = interactive_app(r.clone(), "try-stop");
        let g = commit_interactive_page(&app);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|s| {
            // 送り手を scope の中へ移す（途中の assert が落ちても、送り手が捨てられて持ち主の `recv` が戻る）。
            let go_tx = go_tx;
            let holder = s.spawn(|| {
                app.render
                    .with_interactive(app.navigation(), g, None, move |_| {
                        entered_tx.send(()).unwrap();
                        let _ = go_rx.recv();
                        Ok(())
                    })
            });
            entered_rx.recv().unwrap();
            app.navigation().begin_navigation().unwrap();
            let got = try_dom_snapshot_at_or_release(&app, g, || {
                let _ = go_tx.send(());
            });
            assert!(matches!(got, Err(RenderError::Busy)));
            assert_eq!(released(&app, &r), 0, "deferred while the gate is busy");
            assert_ne!(app.render.release_pending.load(Ordering::SeqCst), 0);
            go_tx.send(()).unwrap();
            assert!(holder.join().unwrap().is_ok());
        });
        assert_eq!(app.render.release_pending.load(Ordering::SeqCst), 0);
        assert_eq!(released(&app, &r), 1, "stopped after the holder is done");
    }

    /// TASK-130 の指摘 S-1・`AISNAP-16`・`AISNAP-20`・MS-11・#1638: 確定結果が操作モードでなくなったら（静的な
    /// navigate の開始・無効化・読み込みの後の失敗）、操作モードのホストを止める。操作モードの navigate・確定では
    /// 止めない。後から始まった navigate のホストは止めない。
    #[test]
    fn s1_interactive_host_is_released_when_leaving_interactive() {
        let r = CountingRenderer::new();
        let (_dir, app) = interactive_app(r.clone(), "release");
        commit_interactive_page(&app);
        assert_eq!(released(&app, &r), 0, "interactive commit keeps the host");
        navigate(app.navigation(), "https://a.example/");
        assert_eq!(released(&app, &r), 1, "static commit releases the host");

        let g = commit_interactive_page(&app);
        app.navigation().invalidate_interactive(g).unwrap();
        assert_eq!(released(&app, &r), 2, "invalidation releases the host");

        // 静的な navigate が確定に至らなくても（取得の失敗）、開始の時点で止める。
        commit_interactive_page(&app);
        app.navigation().begin_navigation().unwrap();
        assert_eq!(
            released(&app, &r),
            3,
            "static navigation start releases the host"
        );

        // 操作モードの navigate の開始の後の失敗: その世代のホストを止める。
        commit_interactive_page(&app);
        let g = app.navigation().begin_interactive_navigation().unwrap();
        assert_eq!(
            released(&app, &r),
            3,
            "interactive navigation keeps the host"
        );
        app.release_failed_interactive(g);
        assert_eq!(released(&app, &r), 4);
        // 読み込んだ後に失敗し、その前に次の操作モードの navigate が始まった（まだ読み込んでいない）: 失敗した
        // ホストを次の読み込みに使い回さない。
        let page = PageRef::new("https://b.example/");
        let old = app.navigation().begin_interactive_navigation().unwrap();
        app.load_interactive(old, &page).unwrap();
        let new = app.navigation().begin_interactive_navigation().unwrap();
        app.release_failed_interactive(old);
        assert_eq!(released(&app, &r), 5, "a failed host is not reused");
        app.load_interactive(new, &page).unwrap();
        assert_eq!(released(&app, &r), 5);
        // 前の世代の失敗の知らせより先に次の世代が読み込んだ: 確定に至っていないホストは、知らせを待たずに止めて
        // から読み込む。後から届いた前の世代の知らせでは、次の世代のホストを止めない。
        // （直前の `new` のホストも確定に至っていないため、`old` の読み込みの前に止まる。）
        let old = app.navigation().begin_interactive_navigation().unwrap();
        app.load_interactive(old, &page).unwrap();
        assert_eq!(
            released(&app, &r),
            6,
            "the unconfirmed host of the previous `new`"
        );
        let new = app.navigation().begin_interactive_navigation().unwrap();
        app.load_interactive(new, &page).unwrap();
        assert_eq!(released(&app, &r), 7, "an unconfirmed host is not reused");
        app.release_failed_interactive(old);
        assert_eq!(released(&app, &r), 7, "a newer navigation keeps its host");
        // 確定まで済んだホストは、次の操作モードの読み込みで使い続ける（`new` の未確定のホストは先に止まる）。
        commit_interactive_page(&app);
        assert_eq!(released(&app, &r), 8);
        commit_interactive_page(&app);
        assert_eq!(released(&app, &r), 8, "a confirmed host is reused");
        // 追い越された読み込みは、後の世代の未確定のホスト（検証の途中）を止めずに戻る。
        let older = app.navigation().begin_interactive_navigation().unwrap();
        let newer = app.navigation().begin_interactive_navigation().unwrap();
        app.load_interactive(newer, &page).unwrap();
        assert!(matches!(
            app.load_interactive(older, &page),
            Err(InteractiveLoadError::Superseded)
        ));
        assert_eq!(
            released(&app, &r),
            8,
            "a superseded load keeps the newer host"
        );

        // 操作モードの確定結果を、同じ世代で静的な結果・`about:blank` へ置き換えた場合も止める。
        let g = commit_interactive_page(&app);
        let before = released(&app, &r);
        app.navigation()
            .commit_navigation(g, NavigationResult::new("https://a.example/", "<p></p>"))
            .unwrap();
        assert_eq!(
            released(&app, &r),
            before + 1,
            "static result in the same generation"
        );
        let g = commit_interactive_page(&app);
        app.navigation().clear_navigation(g).unwrap();
        assert_eq!(released(&app, &r), before + 2, "cleared to about:blank");
        app.navigation()
            .clear_navigation(app.navigation().current_generation())
            .unwrap();
        assert_eq!(
            released(&app, &r),
            before + 2,
            "static to static does not release"
        );
        // 操作モードの navigate の途中（結果が空）に `about:blank` へ戻しても、前の世代のホストを止める。
        commit_interactive_page(&app);
        let g = app.navigation().begin_interactive_navigation().unwrap();
        app.navigation().clear_navigation(g).unwrap();
        assert_eq!(
            released(&app, &r),
            before + 3,
            "cleared during an interactive navigation"
        );
    }

    /// TASK-130 の指摘 S-1・`AISNAP-16`・`AISNAP-20`・MS-11・#1638: 描画ゲートの使用中（操作・待機の実行中）に静的な
    /// navigate が始まったら、待たずに戻り、ゲートを使い終わった時点で止める。保留の後にさらに静的な navigate が
    /// 始まっても取りこぼさない。
    #[test]
    fn s1_release_is_deferred_while_the_gate_is_busy() {
        let r = CountingRenderer::new();
        let (_dir, app) = interactive_app(r.clone(), "release-deferred");
        commit_interactive_page(&app);
        let busy = app.render.loaded.lock().unwrap();
        navigate(app.navigation(), "https://a.example/");
        // 保留の後にさらに静的な navigate が始まり、確定に至らない場合。
        app.navigation().begin_navigation().unwrap();
        assert_eq!(released(&app, &r), 0, "deferred while the gate is held");
        drop(busy);
        // ゲートの次の使用者（確定結果が無いので描画は失敗する）が使い終わった時点で、最新の世代に対して止める。
        let _ = app.capture_screenshot(&ScreenshotOptions::default());
        assert_eq!(
            released(&app, &r),
            1,
            "released when the gate user finishes"
        );
        let _ = app.capture_screenshot(&ScreenshotOptions::default());
        assert_eq!(released(&app, &r), 1, "released only once");

        // ゲートの使用中に静的な navigate が始まり、ゲートが空く前に操作モードの navigate が始まっても、その読み込みは
        // 古いホストを使い回さない（止めてから読み込む）。
        commit_interactive_page(&app);
        let busy = app.render.loaded.lock().unwrap();
        app.navigation().begin_navigation().unwrap();
        let g = app.navigation().begin_interactive_navigation().unwrap();
        assert_eq!(released(&app, &r), 1);
        drop(busy);
        app.load_interactive(g, &PageRef::new("https://b.example/"))
            .unwrap();
        assert_eq!(
            released(&app, &r),
            2,
            "the stale host is stopped before reuse"
        );

        // 遅れて届いた古い世代の停止の知らせでは、後から読み込んだ操作モードのホストを止めない（直前の `g` は
        // 確定していないため、次の読み込みの前に止まる）。
        let old = app.navigation().current_generation();
        let g = commit_interactive_page(&app);
        assert!(g > old);
        assert_eq!(
            released(&app, &r),
            3,
            "the unconfirmed host is stopped first"
        );
        app.release_failed_interactive(old);
        assert_eq!(
            released(&app, &r),
            3,
            "a newer host survives a stale notification"
        );
        app.release_failed_interactive(g);
        assert_eq!(released(&app, &r), 4);
    }

    /// TASK-127・`AISNAP-16`: 追い越された世代ではホストへ要求を送らない。読み込んだら静的な読み込みの
    /// 記録を捨て、次の静的なページの描画で読み直す。
    #[test]
    fn aisnap16_gate_load_interactive_checks_generation_and_resets_static_load() {
        let r = CountingRenderer::new();
        let gate = RenderGate::new(r.clone());
        let nav = NavigationState::new();
        navigate(&nav, "https://a.example/");
        shot(&gate, &nav).unwrap();
        assert_eq!(r.loads(), 1);

        let old = nav.begin_navigation().unwrap();
        let new = nav.begin_navigation().unwrap();
        let page = PageRef::new("https://b.example/");
        assert!(matches!(
            gate.load_interactive(&nav, old, &page),
            Err(InteractiveLoadError::Superseded)
        ));
        assert_eq!((r.loads(), r.renders()), (1, 1));

        let (load, snap) = gate.load_interactive(&nav, new, &page).unwrap();
        assert_eq!(load.load().final_url(), "https://b.example/");
        assert!(crate::interactive::build_interactive_document(snap).is_ok());
        assert_eq!((r.loads(), r.renders()), (2, 2));

        navigate(&nav, "https://a.example/");
        shot(&gate, &nav).unwrap();
        assert_eq!(
            r.loads(),
            3,
            "static page is reloaded after an interactive load"
        );
    }

    /// TASK-130 の指摘 S-1・`AISNAP-16`・MS-11・#1638: 読み込みの間に後の navigate が始まったら、止めると決まったホストへ
    /// `dom_snapshot` を送らずに `Superseded` を返す。
    #[test]
    fn s1_gate_load_interactive_skips_snapshot_when_superseded_during_load() {
        let r = CountingRenderer::new();
        let gate = RenderGate::new(r.clone());
        let nav = Arc::new(NavigationState::new());
        let g = nav.begin_navigation().unwrap();
        let n = Arc::clone(&nav);
        *r.during_load_interactive.lock().unwrap() = Some(Box::new(move || {
            n.begin_navigation().unwrap();
        }));
        assert!(matches!(
            gate.load_interactive(&nav, g, &PageRef::new("https://b.example/")),
            Err(InteractiveLoadError::Superseded)
        ));
        assert_eq!(
            (r.loads(), r.renders()),
            (1, 0),
            "no dom_snapshot after supersede"
        );
    }

    /// TASK-130 の指摘 S-1・`AISNAP-16`・MS-11・#1638: 同じ世代に静的な結果が先に保存されていたら、操作モードの読み込みは
    /// ホストへ要求を送らずに `Superseded` を返す。読み込みの間に保存された場合も `dom_snapshot` を送らない。
    #[test]
    fn s1_gate_load_interactive_refuses_a_generation_with_a_static_result() {
        let r = CountingRenderer::new();
        let gate = RenderGate::new(r.clone());
        let nav = Arc::new(NavigationState::new());
        let page = PageRef::new("https://b.example/");
        let g = nav.begin_interactive_navigation().unwrap();
        nav.commit_navigation(g, NavigationResult::new("https://a.example/", "<p>a</p>"))
            .unwrap();
        assert!(matches!(
            gate.load_interactive(&nav, g, &page),
            Err(InteractiveLoadError::Superseded)
        ));
        assert_eq!((r.loads(), r.renders()), (0, 0), "no request to the host");

        let g = nav.begin_interactive_navigation().unwrap();
        let n = Arc::clone(&nav);
        *r.during_load_interactive.lock().unwrap() = Some(Box::new(move || {
            n.commit_navigation(g, NavigationResult::new("https://a.example/", "<p>a</p>"))
                .unwrap();
        }));
        assert!(matches!(
            gate.load_interactive(&nav, g, &page),
            Err(InteractiveLoadError::Superseded)
        ));
        assert_eq!(
            (r.loads(), r.renders()),
            (1, 0),
            "no dom_snapshot after a static commit"
        );
    }

    /// TASK-130 の指摘 S-1・`AISNAP-16`・MS-11・#1638: 確定に至っていないホストを止めている間に後の navigate が始まったら、
    /// 新しいホストへ読み込みを送らずに `Superseded` を返す。
    #[test]
    fn s1_gate_load_interactive_rechecks_after_releasing_an_unconfirmed_host() {
        let r = CountingRenderer::new();
        let gate = RenderGate::new(r.clone());
        let nav = Arc::new(NavigationState::new());
        let page = PageRef::new("https://b.example/");
        // 確定しないまま読み込んだホスト（確定の記録は AppState のフックが行うため、ここでは未確定のまま）。
        let g = nav.begin_interactive_navigation().unwrap();
        gate.load_interactive(&nav, g, &page).unwrap();
        assert_eq!((r.loads(), r.renders(), r.releases()), (1, 1, 0));

        let g = nav.begin_interactive_navigation().unwrap();
        let n = Arc::clone(&nav);
        *r.during_release.lock().unwrap() = Some(Box::new(move || {
            n.begin_navigation().unwrap();
        }));
        assert!(matches!(
            gate.load_interactive(&nav, g, &page),
            Err(InteractiveLoadError::Superseded)
        ));
        assert_eq!(
            (r.loads(), r.renders(), r.releases()),
            (1, 1, 1),
            "the unconfirmed host is released and no new host is loaded"
        );
    }

    /// #1649・TASK-130 の指摘 S-1・`AISNAP-16`・MS-11: 静的な navigate の開始・保存は、操作モードのホストを止めきるのを
    /// 待たずに戻る（止めるのは別のスレッドで、ゲートを持ったまま行う）。止めている間も navigate の状態は進み、止めている
    /// 間に始めた操作モードの読み込みは、旧ホストを止めきるまで次のホストを起動しない（同時に動くホストは 1 つ）。
    #[test]
    fn s1_static_navigation_does_not_wait_for_the_host_stop() {
        let r = CountingRenderer::new();
        let (_dir, app) = interactive_app(r.clone(), "release-detached");
        commit_interactive_page(&app);
        let loads = r.loads();
        let limit = std::time::Duration::from_secs(10);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let (loads_tx, loads_rx) = std::sync::mpsc::channel();
        let during = r.clone();
        *r.during_release.lock().unwrap() = Some(Box::new(move || {
            let _ = started_tx.send(());
            let _ = go_rx.recv_timeout(limit);
            // 止めきる時点で、次のホストはまだ起動していない。
            let _ = loads_tx.send(during.loads());
        }));
        std::thread::scope(|s| {
            let go_tx = go_tx;
            let (begun_tx, begun_rx) = std::sync::mpsc::channel();
            let app = &app;
            s.spawn(move || {
                let _ = begun_tx.send(app.navigation().begin_navigation());
            });
            let begun = match begun_rx.recv_timeout(limit) {
                Ok(g) => g.unwrap(),
                Err(e) => {
                    let _ = go_tx.send(());
                    panic!("begin_navigation waited for the host stop: {e}");
                }
            };
            started_rx.recv_timeout(limit).expect("stop started");
            // 止めている間も、別の接続の navigate は進む。
            app.navigation()
                .commit_navigation(
                    begun,
                    NavigationResult::new("https://a.example/", "<p></p>"),
                )
                .unwrap();
            let g = app.navigation().begin_interactive_navigation().unwrap();
            let load =
                s.spawn(move || app.load_interactive(g, &PageRef::new("https://c.example/")));
            go_tx.send(()).unwrap();
            assert!(load.join().unwrap().is_ok());
        });
        assert_eq!(loads_rx.recv_timeout(limit), Ok(loads), "no host started");
        assert_eq!(released(&app, &r), 1, "stopped once");
        assert_eq!(r.loads(), loads + 1);
    }

    /// TASK-130 の指摘 S-1・`AISNAP-16`・MS-11・#1638: ゲートを持つ要求（操作モードの読み込み）の途中で静的な navigate が始まったら、
    /// その要求が終わった時点で、後続の要求を待たずにホストを止める。
    #[test]
    fn s1_release_runs_when_the_gate_holder_finishes_without_another_request() {
        let r = CountingRenderer::new();
        let (_dir, app) = interactive_app(r.clone(), "release-on-holder-exit");
        commit_interactive_page(&app);
        let before = released(&app, &r);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        // 待ちには期限を付ける（回帰で途中の assert が失敗しても、読み込みのスレッドが戻り、scope が終わる）。
        let limit = std::time::Duration::from_secs(10);
        *r.during_load_interactive.lock().unwrap() = Some(Box::new(move || {
            let _ = entered_tx.send(());
            let _ = go_rx.recv_timeout(limit);
        }));
        let g = app.navigation().begin_interactive_navigation().unwrap();
        std::thread::scope(|s| {
            let h = s.spawn(|| app.load_interactive(g, &PageRef::new("https://b.example/")));
            entered_rx
                .recv_timeout(limit)
                .expect("load reached the renderer");
            app.navigation().begin_navigation().unwrap();
            assert_eq!(
                released(&app, &r),
                before,
                "deferred while the load holds the gate"
            );
            go_tx.send(()).unwrap();
            assert!(matches!(
                h.join().unwrap(),
                Err(InteractiveLoadError::Superseded)
            ));
        });
        assert_eq!(
            released(&app, &r),
            before + 1,
            "released when the holder finishes"
        );
    }

    /// TASK-129・`AISNAP-18`・TASK-130 の指摘 S-1・MS-11・#1638: 操作モードの世代を指す要求（待機・取り直し）の途中で
    /// 静的な navigate が始まったら、その要求が終わった時点で、後続の要求を待たずにホストを止める。
    #[test]
    fn s1_release_runs_when_an_interactive_request_finishes() {
        let r = CountingRenderer::new();
        let (_dir, app) = interactive_app(r.clone(), "release-on-interactive-exit");
        let g = commit_interactive_page(&app);
        let before = released(&app, &r);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let limit = std::time::Duration::from_secs(10);
        *r.during_dom_snapshot.lock().unwrap() = Some(Box::new(move || {
            let _ = entered_tx.send(());
            let _ = go_rx.recv_timeout(limit);
        }));
        std::thread::scope(|s| {
            let h = s.spawn(|| app.dom_snapshot_at(g));
            entered_rx
                .recv_timeout(limit)
                .expect("request reached the renderer");
            app.navigation().begin_navigation().unwrap();
            assert_eq!(
                released(&app, &r),
                before,
                "deferred while the request holds the gate"
            );
            go_tx.send(()).unwrap();
            assert!(h.join().unwrap().is_ok(), "the reserved request completes");
        });
        assert_eq!(
            released(&app, &r),
            before + 1,
            "released when the holder finishes"
        );
        // 停止の後は、古い世代への要求をホストへ送らない。
        let renders = r.renders();
        assert!(matches!(app.dom_snapshot_at(g), Err(RenderError::Stale)));
        assert_eq!(r.renders(), renders);
    }

    /// TASK-130 の指摘 S-1・`AISNAP-16`・`AISNAP-20`・MS-11・#1638・#1641 の指摘 uDL3: 無効にした世代では、操作モードの
    /// 読み込みもホストへ要求を送らずに断る（後の確定は断られるため）。
    #[test]
    fn s1_gate_load_interactive_refuses_an_invalidated_generation() {
        let r = CountingRenderer::new();
        let (_dir, app) = interactive_app(r.clone(), "load-invalidated");
        let g = commit_interactive_page(&app);
        app.navigation().invalidate_interactive(g).unwrap();
        let before = (r.loads(), r.renders());
        assert!(matches!(
            app.load_interactive(g, &PageRef::new("https://b.example/")),
            Err(InteractiveLoadError::Superseded)
        ));
        assert_eq!((r.loads(), r.renders()), before, "no request to the host");
    }

    /// TASK-130 の指摘 S-1・`AISNAP-16`・MS-11・#1638・#1641 の指摘 trQA: 追い越された操作モードの読み込みは、後から
    /// 確定した静的なページの読み込みの記録を消さない（次の描画で読み直さない）。
    #[test]
    fn s1_superseded_interactive_load_keeps_the_static_load_record() {
        let r = CountingRenderer::new();
        let (_dir, app) = interactive_app(r.clone(), "superseded-keeps-static");
        let old = app.navigation().begin_interactive_navigation().unwrap();
        navigate(app.navigation(), "https://a.example/");
        shot(&app.render, app.navigation()).unwrap();
        assert_eq!(r.loads(), 1);
        assert!(matches!(
            app.load_interactive(old, &PageRef::new("https://b.example/")),
            Err(InteractiveLoadError::Superseded)
        ));
        shot(&app.render, app.navigation()).unwrap();
        assert_eq!(r.loads(), 1, "static page is not reloaded");
    }

    /// TASK-130 の指摘 S-1・`AISNAP-16`・MS-11・#1638・#1641 の指摘 s5h8: ゲートの使用中に登録された停止がいまのホストに
    /// 効くなら、予約はそれを先に行ってから送る。ホストに触れずに失敗した navigate の知らせが、後の navigate の
    /// 読み込みの途中（保留を下ろした後・最後の予約の前）に来ても、その読み込みは古いホストを引き継がない。
    #[test]
    fn s1_reservation_takes_a_pending_stop_for_the_held_host_first() {
        let r = CountingRenderer::new();
        let (_dir, app) = interactive_app(r.clone(), "reserve-pending");
        commit_interactive_page(&app);
        let failed = app.navigation().begin_interactive_navigation().unwrap();
        let next = app.navigation().begin_interactive_navigation().unwrap();
        let gate = &app.render;
        // 後の読み込みがゲートを持ち、保留を下ろした後の状態を作る。
        let loaded = gate.loaded.lock().unwrap();
        app.release_failed_interactive(failed);
        assert_eq!(released(&app, &r), 0, "deferred while the gate is busy");
        let sent = gate.send_reserved(
            app.navigation(),
            |current, latest| current == next && latest.is_none(),
            |ok, _| (ok, released(&app, &r)),
        );
        drop(loaded);
        assert_eq!(sent, (true, 1), "stopped before sending");
        assert_eq!(gate.interactive_generation.load(Ordering::SeqCst), 0);
        assert_eq!(gate.release_pending.load(Ordering::SeqCst), 0);
    }

    /// TASK-130 の指摘 S-1・`AISNAP-16`・MS-11・#1638: 予約（[`NavigationState::reserve`]）は停止の登録と同じロックの
    /// 中で評価する。予約の判定の途中に始まった静的な navigate・操作モードの navigate の失敗の知らせは、予約が済むまで
    /// 停止を登録できない（順序は予約の時点で確定する）。
    #[test]
    fn s1_reservation_and_stop_registration_are_serialized() {
        let r = CountingRenderer::new();
        let (_dir, app) = interactive_app(r.clone(), "reserve-serialized");
        let g = commit_interactive_page(&app);
        let app = &app;
        let limit = std::time::Duration::from_secs(10);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            // 送り手を scope の中へ移す（途中の assert が失敗すると巻き戻しで落ち、予約が解ける）。
            let go_tx = go_tx;
            let holder = s.spawn(move || {
                app.navigation().reserve(|current, latest| {
                    let _ = entered_tx.send(());
                    // 検証が終わるまで期限なしで予約を持つ（期限で先に解けると、遅れた登録が競合を観測できない。#1650）。
                    let _ = go_rx.recv();
                    current == g && latest.is_some_and(|l| l.mode() == PageMode::Interactive)
                })
            });
            entered_rx.recv_timeout(limit).expect("reservation entered");
            // 停止を登録する 2 スレッドが、予約の持つロックとの競合を観測したことを同期点で受けてから、待つことを確かめる
            // （実行の遅れで、下の待ちが登録の前に終わらないように）。
            let (locking_tx, locking_rx) = std::sync::mpsc::channel();
            app.navigation()
                .stop_lock_probe
                .set(locking_tx)
                .expect("probe set once");
            let navigated = done_tx.clone();
            s.spawn(move || {
                app.navigation().begin_navigation().unwrap();
                let _ = navigated.send("navigate");
            });
            s.spawn(move || {
                app.release_failed_interactive(g);
                let _ = done_tx.send("failed");
            });
            for _ in 0..2 {
                locking_rx
                    .recv_timeout(limit)
                    .expect("stop registration contended for the lock");
            }
            assert!(
                done_rx
                    .recv_timeout(std::time::Duration::from_millis(200))
                    .is_err(),
                "stop registration waits for the reservation"
            );
            assert_eq!(app.navigation().current_generation(), g);
            assert_eq!(app.render.release_pending.load(Ordering::SeqCst), 0);
            assert_eq!(released(app, &r), 0);
            go_tx.send(()).unwrap();
            assert!(holder.join().unwrap(), "decided before the stop");
            for _ in 0..2 {
                done_rx.recv_timeout(limit).expect("stop registered");
            }
        });
        assert_eq!(released(app, &r), 1, "stopped once after the reservation");
    }

    /// TASK-130 の指摘 S-1・`AISNAP-16`・MS-11・#1638: 予約の後に始まった静的な navigate は、送信中の要求の応答を待たずに
    /// 戻る（予約は応答待ちの間ロックを持たない）。停止は送信中の要求が終わった時点で行う（送信中の要求は止めない）。
    #[test]
    fn s1_stop_after_the_reservation_runs_when_the_request_ends() {
        let r = CountingRenderer::new();
        let (_dir, app) = interactive_app(r.clone(), "reserved-request");
        let app = &app;
        let limit = std::time::Duration::from_secs(10);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        *r.during_dom_snapshot.lock().unwrap() = Some(Box::new(move || {
            let _ = entered_tx.send(());
            let _ = go_rx.recv_timeout(limit);
        }));
        let g = app.navigation().begin_interactive_navigation().unwrap();
        std::thread::scope(|s| {
            let holder =
                s.spawn(move || app.load_interactive(g, &PageRef::new("https://b.example/")));
            entered_rx.recv_timeout(limit).expect("dom_snapshot sent");
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            s.spawn(move || {
                app.navigation().begin_navigation().unwrap();
                let _ = done_tx.send(());
            });
            done_rx
                .recv_timeout(limit)
                .expect("navigate does not wait for the in-flight request");
            assert_eq!(
                released(app, &r),
                0,
                "deferred while the request is in flight"
            );
            go_tx.send(()).unwrap();
            assert!(holder.join().unwrap().is_ok(), "reserved before the stop");
        });
        assert_eq!((r.loads(), r.renders()), (1, 1));
        assert_eq!(released(app, &r), 1, "stopped when the request ends");
    }

    /// TASK-127: 操作モードが許されていなければ、描画実装を呼ばない。
    #[test]
    fn aisnap16_app_load_interactive_requires_permission() {
        let r = CountingRenderer::new();
        let dir = fandhe_browser_profile::test_base_dir().join(format!(
            "fandhe-core-load-interactive-{}",
            std::process::id()
        ));
        let profile = Arc::new(Profile::open(&dir).expect("profile"));
        let app = AppState::new(profile, r.clone());
        let g = app.navigation().begin_navigation().unwrap();
        assert!(matches!(
            app.load_interactive(g, &PageRef::new("https://b.example/")),
            Err(InteractiveLoadError::NotAllowed)
        ));
        assert_eq!(r.loads(), 0);
        assert!(!app.interactive_allowed());
    }

    fn navigate(nav: &NavigationState, url: &str) {
        let g = nav.begin_navigation().unwrap();
        nav.commit_navigation(g, NavigationResult::new(url, "<p></p>"))
            .unwrap();
    }

    fn shot(gate: &RenderGate, nav: &NavigationState) -> Result<Screenshot, RenderError> {
        gate.with_page(nav, |r| r.capture_screenshot(&ScreenshotOptions::new()))
    }

    fn sync(session: &str, doc_seq: u64, html: &str) -> crate::interactive::InteractiveSync {
        use crate::interactive::{HostDomSnapshot, InteractivePageId, build_interactive_document};
        build_interactive_document(
            HostDomSnapshot::new(
                InteractivePageId::new(session, doc_seq).unwrap(),
                "https://a.example/",
                html.to_owned(),
                10,
                "s1",
            )
            .unwrap(),
        )
        .unwrap()
    }

    /// TASK-124・AISNAP-20: 操作モードの確定結果は版 1 で始まり、差し替えのたびに版が上がる。
    /// `session` が違う差し替え・静的モードのページ・古い世代は拒否する（黙って差し替えない。AISNAP-21）。
    #[test]
    fn aisnap20_interactive_commit_and_replace() {
        let nav = NavigationState::new();
        let g = nav.begin_navigation().unwrap();
        nav.commit_interactive(g, sync("s", 1, r#"<p data-fandhe-n="0">a</p>"#))
            .unwrap();
        let latest = nav.latest().unwrap();
        assert_eq!(latest.mode(), PageMode::Interactive);
        assert_eq!(latest.interactive().unwrap().revision(), 1);
        assert!(!latest.html().contains("data-fandhe-n"));
        nav.replace_interactive(g, sync("s", 2, r#"<p data-fandhe-n="1">b</p>"#))
            .unwrap();
        let latest = nav.latest().unwrap();
        let doc = latest.interactive().unwrap();
        assert_eq!((doc.revision(), doc.page().doc_seq()), (2, 2));
        assert_eq!(
            nav.replace_interactive(g, sync("other", 3, "<p></p>")),
            Err(StateError::SessionMismatch)
        );
        assert_eq!(nav.latest().unwrap().interactive().unwrap().revision(), 2);
        // 新しい navigate の後は古い世代で差し替えられない。静的モードのページは差し替えない。
        let g2 = nav.begin_navigation().unwrap();
        assert!(matches!(
            nav.replace_interactive(g, sync("s", 4, "<p></p>")),
            Err(StateError::Superseded { .. })
        ));
        nav.commit_navigation(g2, NavigationResult::new("https://b.example/", "<p></p>"))
            .unwrap();
        assert_eq!(nav.latest().unwrap().mode(), PageMode::Static);
        assert_eq!(
            nav.replace_interactive(g2, sync("s", 5, "<p></p>")),
            Err(StateError::NotInteractive)
        );
    }

    /// AISNAP-17・TASK-128: 印を付けた世代では、すべての値を消していない同期の結果を差し替えない。
    /// 印は最新の世代にだけ付き、新しい navigate で外れる。
    #[test]
    fn aisnap17_redact_all_mark_is_enforced_until_next_navigation() {
        use crate::interactive::{
            HostDomSnapshot, InteractivePageId, build_interactive_document_with,
        };
        let built = |all: bool| {
            build_interactive_document_with(
                HostDomSnapshot::new(
                    InteractivePageId::new("s", 2).unwrap(),
                    "https://a.example/",
                    r#"<input data-fandhe-n="0" value="v">"#.to_owned(),
                    1,
                    "snap",
                )
                .unwrap(),
                all,
            )
            .unwrap()
        };
        let nav = NavigationState::new();
        let g = nav.begin_navigation().unwrap();
        nav.commit_interactive(g, sync("s", 1, "<p></p>")).unwrap();
        assert!(!nav.redacts_all(g));
        nav.replace_interactive(g, built(false)).unwrap();
        assert!(nav.latest().unwrap().html().contains("value=\"v\""));
        let before = nav.latest().unwrap().interactive().unwrap().revision();
        nav.mark_redact_all(g).unwrap();
        assert!(nav.redacts_all(g));
        // 印と同時に、保存済みの結果も値を全部伏せた写しへ置き換わる（次の同期を待たない）。
        let latest = nav.latest().unwrap();
        assert!(!latest.html().contains("value=\"v\""), "{}", latest.html());
        let doc = latest.interactive().unwrap();
        assert_eq!(doc.revision(), before + 1);
        let input = doc
            .document()
            .descendants(doc.document().root())
            .find(|&n| doc.document().local_name(n) == Some("input"))
            .unwrap();
        assert_eq!(doc.document().attribute(input, "value"), None);
        assert_eq!(doc.host_number(input), Some(0), "numbers are kept");
        assert_eq!(
            nav.replace_interactive(g, built(false)),
            Err(StateError::RedactionRequired)
        );
        nav.replace_interactive(g, built(true)).unwrap();
        assert!(!nav.latest().unwrap().html().contains("value=\"v\""));
        let g2 = nav.begin_navigation().unwrap();
        assert!(matches!(
            nav.mark_redact_all(g),
            Err(StateError::Superseded { .. })
        ));
        assert!(!nav.redacts_all(g2));
    }

    /// AISNAP-21・TASK-125: 同期の失敗で無効にすると、新しい navigate まで結果は無く `interactive_lost` が立つ。
    /// 古い世代・静的モードの結果は無効にしない。
    #[test]
    fn aisnap21_invalidate_interactive_until_next_navigation() {
        let nav = NavigationState::new();
        let g = nav.begin_navigation().unwrap();
        assert_eq!(
            nav.invalidate_interactive(g),
            Err(StateError::NotInteractive)
        );
        nav.commit_interactive(g, sync("s", 1, "<p></p>")).unwrap();
        assert!(!nav.interactive_lost());
        nav.invalidate_interactive(g).unwrap();
        assert!(nav.latest().is_none());
        assert!(nav.interactive_lost());
        assert_eq!(
            nav.replace_interactive(g, sync("s", 2, "<p></p>")),
            Err(StateError::NotInteractive)
        );
        // 無効にした世代へ確定し直さない（ホストは止まっている）。
        assert!(matches!(
            nav.commit_interactive(g, sync("s", 1, "<p></p>")),
            Err(StateError::Superseded { .. })
        ));
        assert!(nav.latest().is_none());
        assert!(nav.interactive_lost());
        let g2 = nav.begin_navigation().unwrap();
        assert!(!nav.interactive_lost());
        assert!(matches!(
            nav.invalidate_interactive(g),
            Err(StateError::Superseded { .. })
        ));
        nav.commit_navigation(g2, NavigationResult::new("https://b.example/", "<p></p>"))
            .unwrap();
        assert_eq!(
            nav.invalidate_interactive(g2),
            Err(StateError::NotInteractive)
        );
        assert!(nav.latest().is_some());
    }

    /// TASK-130 の指摘 S-1・`AISNAP-16`・`AISNAP-20`・MS-11・#1638: 操作モードの読み込みの後、確定の前に同じ世代へ静的な
    /// 結果が保存されたら（ホストは止まる）、操作モードの確定は `Superseded` で断り、静的な結果を残す。
    #[test]
    fn s1_interactive_commit_is_refused_after_static_commit_in_same_generation() {
        let r = CountingRenderer::new();
        let (_dir, app) = interactive_app(r.clone(), "commit-after-static");
        let g = app.navigation().begin_interactive_navigation().unwrap();
        let (_, snap) = app
            .load_interactive(g, &PageRef::new("https://b.example/"))
            .unwrap();
        app.navigation()
            .commit_navigation(g, NavigationResult::new("https://a.example/", "<p></p>"))
            .unwrap();
        let sync = crate::interactive::build_interactive_document(snap).unwrap();
        assert!(matches!(
            app.commit_interactive(g, sync),
            Err(StateError::Superseded { .. })
        ));
        let latest = app.navigation().latest().unwrap();
        assert_eq!(
            (latest.mode(), latest.url()),
            (PageMode::Static, "https://a.example/")
        );
    }

    /// TASK-124・TASK-131・`AISNAP-16`・`AISNAP-21`・MS-11: 操作モードは許可（設定キー `[rendering] interactive`）が無ければ保存できない。
    #[test]
    fn aisnap16_app_state_requires_interactive_permission() {
        let dir = fandhe_browser_profile::test_base_dir()
            .join(format!("fandhe-core-interactive-{}", std::process::id()));
        let profile = Arc::new(Profile::open(&dir).expect("profile"));
        let state = AppState::with_disabled_renderer(Arc::clone(&profile));
        let g = state.navigation().begin_navigation().unwrap();
        assert_eq!(
            state.commit_interactive(g, sync("s", 1, "<p></p>")),
            Err(StateError::InteractiveNotAllowed)
        );
        assert_eq!(
            state.replace_interactive(g, sync("s", 1, "<p></p>")),
            Err(StateError::InteractiveNotAllowed)
        );
        drop(state);
        let state = AppState::with_disabled_renderer(profile).with_interactive(true);
        let g = state.navigation().begin_navigation().unwrap();
        state
            .commit_interactive(g, sync("s", 1, "<p></p>"))
            .unwrap();
        assert_eq!(
            state.navigation().latest().unwrap().mode(),
            PageMode::Interactive
        );
        drop(state);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `AISNAP-18`・TASK-129・MS-11: 待機は確定結果に保存した文書のページ識別子でだけ描画層へ送る。新しい世代と古い文書の
    /// 識別子の組は、ホストへ送らずに `Stale`（ホストは文書番号を下限として受けるため、送ると新しいページで成立し得る）。
    #[test]
    fn aisnap18_wait_requires_committed_page() {
        use crate::interactive::InteractivePageId;
        use crate::render::{WaitCondition, WaitRequest};
        let r = CountingRenderer::new();
        let (_dir, app) = interactive_app(r.clone(), "wait-page");
        let g = commit_interactive_page(&app);
        let req = |seq| {
            WaitRequest::new(
                InteractivePageId::new("s", seq).unwrap(),
                WaitCondition::LoadComplete,
                100,
            )
            .unwrap()
        };
        let old = app.wait(g, &req(1)).unwrap_err();
        assert!(matches!(old, RenderError::Stale), "{old:?}");
        let other = InteractivePageId::new("t", 0).unwrap();
        let other = WaitRequest::new(other, WaitCondition::LoadComplete, 100).unwrap();
        let e = app.wait(g, &other).unwrap_err();
        assert!(matches!(e, RenderError::Stale), "{e:?}");
        // 確定結果の文書の識別子なら描画層まで届く（偽の描画層は待機を持たず NotInteractive を返す）。
        let ok = app.wait(g, &req(0)).unwrap_err();
        assert!(matches!(ok, RenderError::NotInteractive), "{ok:?}");
    }

    /// TASK-124: 操作モードのページは描画ゲートから静的な `load` で読み直さない（ホストの状態を保つ）。
    #[test]
    fn aisnap20_gate_does_not_reload_interactive_page() {
        let r = CountingRenderer::new();
        let gate = RenderGate::new(r.clone());
        let nav = NavigationState::new();
        let g = nav.begin_navigation().unwrap();
        nav.commit_interactive(g, sync("s", 1, "<p></p>")).unwrap();
        shot(&gate, &nav).unwrap();
        shot(&gate, &nav).unwrap();
        assert_eq!((r.loads(), r.renders()), (0, 2));
    }

    #[test]
    fn render3_gate_returns_page_not_loaded_without_navigation() {
        let r = CountingRenderer::new();
        let gate = RenderGate::new(r.clone());
        let nav = NavigationState::new();
        assert!(matches!(shot(&gate, &nav), Err(RenderError::PageNotLoaded)));
        assert_eq!((r.loads(), r.renders()), (0, 0));
    }

    #[test]
    fn render3_gate_loads_once_then_reuses_same_generation() {
        let r = CountingRenderer::new();
        let gate = RenderGate::new(r.clone());
        let nav = NavigationState::new();
        navigate(&nav, "https://a.example/");
        shot(&gate, &nav).unwrap();
        shot(&gate, &nav).unwrap();
        assert_eq!((r.loads(), r.renders()), (1, 2));
        assert_eq!(r.urls(), vec!["https://a.example/".to_string()]);
    }

    #[test]
    fn render3_gate_reloads_after_generation_change() {
        let r = CountingRenderer::new();
        let gate = RenderGate::new(r.clone());
        let nav = NavigationState::new();
        navigate(&nav, "https://a.example/");
        shot(&gate, &nav).unwrap();
        navigate(&nav, "https://b.example/");
        shot(&gate, &nav).unwrap();
        assert_eq!((r.loads(), r.renders()), (2, 2));
        assert_eq!(
            r.urls(),
            vec![
                "https://a.example/".to_string(),
                "https://b.example/".to_string()
            ]
        );
    }

    #[test]
    fn render3_gate_does_not_record_failed_load() {
        let r = CountingRenderer::new();
        let gate = RenderGate::new(r.clone());
        let nav = NavigationState::new();
        navigate(&nav, "https://a.example/");
        r.fail_load_with(Some(RenderError::HostUnavailable));
        assert!(matches!(
            shot(&gate, &nav),
            Err(RenderError::HostUnavailable)
        ));
        assert_eq!((r.loads(), r.renders()), (1, 0));
        shot(&gate, &nav).unwrap();
        assert_eq!((r.loads(), r.renders()), (2, 1));
    }

    #[test]
    fn render3_gate_page_not_loaded_while_navigating() {
        let r = CountingRenderer::new();
        let gate = RenderGate::new(r.clone());
        let nav = NavigationState::new();
        navigate(&nav, "https://a.example/");
        shot(&gate, &nav).unwrap();
        nav.begin_navigation().unwrap();
        assert!(matches!(shot(&gate, &nav), Err(RenderError::PageNotLoaded)));
        assert_eq!((r.loads(), r.renders()), (1, 1));
    }

    #[test]
    fn render3_gate_disabled_renderer_propagates_rendering_disabled() {
        let gate = RenderGate::new(Arc::new(DisabledRenderer::new()));
        let nav = NavigationState::new();
        navigate(&nav, "https://a.example/");
        assert!(matches!(
            shot(&gate, &nav),
            Err(RenderError::RenderingDisabled)
        ));
    }

    #[test]
    fn state_types_are_send_sync() {
        assert_send_sync::<AppState>();
        assert_send_sync::<ScriptContextHandle>();
        assert_send_sync::<NavigationState>();
        assert_send_sync::<NavigationResult>();
        assert_send_sync::<StateError>();
    }
}
