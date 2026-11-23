//! core の [`Renderer`] を Servo ホスト（別プロセス）越しに実装する `HostRenderer`
//! （RENDER-1・RENDER-3・PLUG-1・SEC-2。TASK-38（38.6）・#235・設計
//! `docs/design/servo-host-design.md` §2.2・§2.4・§2.5・§2.7・§3.1・§3.3）。
//!
//! `dyn Renderer` 越しの結合テストは `tests/basic_api.rs`（偽ホスト。TASK-38.8a・#237）。
//! cdp・ai は `AppState` 経由の `dyn Renderer` でしか描画に触れない。本型は [`HostProcess`]
//! （子プロセス管理）を包み、ホストのメソッドを次のように対応させる。cli への注入は #236。
//!
//! | [`Renderer`] | ホストのメソッド |
//! | ------------ | ---------------- |
//! | `load` | `load` |
//! | `capture_screenshot` | `screenshot` |
//! | `element_visibility` | `visibility` |
//! | `bounding_box` | `bounding_box` |
//! | `load_interactive` | 操作モードのホスト（`--interactive`）の `load` |
//! | `dom_snapshot` | 操作モードのホストの `dom_snapshot` |
//! | `act` | 操作モードのホストの `act`（TASK-128） |
//!
//! 操作モード（TASK-127・`AISNAP-16`・設計 §14.1）は、静的モードとは別の [`HostProcess`]
//! （[`HostProcessConfig::with_interactive`]）で扱う。同時に動かすホストは 1 つにする（片方を読み込むときに
//! もう片方を止める。RSS の上限をホスト 2 つ分にしない）。隔離が成立しない・内部アドレスを許す設定では、
//! `HostProcess` が [`RenderError::InteractiveUnavailable`] を返し、静的モードへ落とさない。
//!
//! # 方針
//!
//! - ホストの応答は untrusted。フレーム長・画像寸法は codec・protocol が確保前に検証済みで、
//!   本モジュールは base64 の出力サイズ（確保前）と PNG シグネチャを追加で検査する。期待と違う
//!   結果 variant・不正な画像は [`RenderError::ProtocolMismatch`] にし、成功を装わない。
//! - `load` の送信前に URL の到達先を core の [`check_network_target_url`] で検査する
//!   （scheme・IP リテラル・`localhost`）。ホストが返した `final_url`（クラッシュ後の再ロード分を含む）も同じ検査を通し、userinfo を含む
//!   URL は拒否する。
//!   これは Servo 内部のリダイレクトやサブリソース取得の部分的な緩和にすぎず、DNS 名が
//!   プライベート IP に解決される場合・DNS リバインディングは防げない（設計 §2.5・§13 の
//!   オーナー判断待ち）。
//! - 失敗した `load` のあとは「現在のページ」を捨てる。以降の描画系は
//!   [`RenderError::PageNotLoaded`] になり、前ページの描画を返さない（fail-closed）。
//! - ホストの起動世代の管理とクラッシュ後の再ロードは [`HostProcess::call_on_page`] が担う。
//!   本型は追跡せず、ナビゲーション世代だけを持つ。
//! - UA・ヘッダ・ビューポート等の識別面を変える設定は持たない（SEC-2）。
//!
//! # 未実装・暫定
//!
//! - URL 拒否専用の `RenderError` variant は無い（core の公開 API 変更になるため）。拒否は
//!   [`RenderError::Internal`] の固定文言で表す（URL・アドレスは含めない）。
//! - 描画系の同時 in-flight は 1（`Mutex` を呼び出しの間だけ持つ。設計 §2.4）。

mod base64;

use std::fmt;
use std::sync::Mutex;

use fandhe_browser_core::check_network_target_url;
use fandhe_browser_core::interactive::{HostDomSnapshot, InteractivePageId};
use fandhe_browser_core::render::{
    ActAction, ActOutcome, ActRequest, BoundingBox, ElementRef, ElementVisibility, ImageFormat,
    InteractivePageLoad, PageLoad, PageRef, RenderError, Renderer, Screenshot, ScreenshotOptions,
    WaitCondition as CoreWaitCondition, WaitOutcome, WaitRequest,
};

use crate::host_process::{HostProcess, HostProcessConfig, HostProcessError};
use crate::protocol::{
    ActExpect, ActParams, Action, BoundingBoxParams, HostErrorKind, LoadParams, MethodResult,
    PageInfo, Request, ScreenshotParams, VisibilityParams, WaitCondition, WaitParams,
};

/// PNG ファイルの先頭 8 バイト。
const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

/// [`HostRenderer`] の設定。フィールドは非公開（REPAIR-4）。
///
/// UA 等の識別面を変えるパラメータは意図的に持たない（SEC-2）。
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct HostRendererConfig {
    process: HostProcessConfig,
    allow_private_network_access: bool,
    load_timeout_ms: Option<u32>,
}

impl HostRendererConfig {
    /// 子プロセス設定から作る。プライベートネットワークは既定で拒否（core の fetch と同じ）。
    pub fn new(process: HostProcessConfig) -> Self {
        Self {
            process,
            allow_private_network_access: false,
            load_timeout_ms: None,
        }
    }

    /// loopback・プライベート IP・`localhost` への `load` を許可するか（既定 false）。
    pub fn with_allow_private_network_access(mut self, allow: bool) -> Self {
        self.allow_private_network_access = allow;
        self
    }

    /// `load` のタイムアウト（ms）。`None` はホスト側の既定。範囲は `load` 時に検証する。
    pub fn with_load_timeout_ms(mut self, timeout_ms: Option<u32>) -> Self {
        self.load_timeout_ms = timeout_ms;
        self
    }
}

struct Inner {
    process: HostProcess,
    /// 操作モードのホスト（`--interactive`。TASK-127）。静的モードの `process` と同時には動かさない。
    interactive: HostProcess,
    /// 操作モードのページを読み込んだか（失敗した読み込み・静的モードの読み込みで偽に戻す）。
    interactive_loaded: bool,
    /// ナビゲーション世代。成功・失敗を問わず `load` のたびに増やす。
    nav_generation: u64,
    /// 直近に成功した `load` の URL。`None` なら描画系は `PageNotLoaded`。
    current: Option<LoadParams>,
}

/// core の [`Renderer`] を Servo ホスト越しに実装する（プロファイルごとに 1 つ作る）。
///
/// 遅延起動で、`new` ではホストを起動しない。cli（#236）が `AppState` へ注入する。
pub struct HostRenderer {
    inner: Mutex<Inner>,
    allow_private_network_access: bool,
    load_timeout_ms: Option<u32>,
}

impl HostRenderer {
    /// 操作モードのホストの PID と作業ディレクトリ（動いていなければ `None`）。結合テストが、止めた後に子が終わり
    /// 作業ディレクトリが消えることを確かめるための入口（TASK-130 の指摘 S-1・#1638）。
    #[doc(hidden)]
    pub fn interactive_host_for_tests(&self) -> Option<(u32, std::path::PathBuf)> {
        let inner = self.inner.lock().ok()?;
        Some((inner.interactive.pid()?, inner.interactive.workdir_path()?))
    }

    /// 設定から作る。ホストは最初の `load` で起動する。
    pub fn new(config: HostRendererConfig) -> Self {
        // egress プロキシの内部アドレス判定と `load` の URL 検査を同じ設定値にそろえる（SSRF。
        // 食い違うと片方だけが許す経路ができる）。
        let mut process = config.process;
        process.allow_private_network_access = config.allow_private_network_access;
        let interactive = process.clone().with_interactive(true);
        Self {
            inner: Mutex::new(Inner {
                process: HostProcess::new(process),
                interactive: HostProcess::new(interactive),
                interactive_loaded: false,
                nav_generation: 0,
                current: None,
            }),
            allow_private_network_access: config.allow_private_network_access,
            load_timeout_ms: config.load_timeout_ms,
        }
    }

    /// 状態のロックを取る。poison 時は複数段階の状態（子プロセス・世代）が不整合でありうる
    /// ため回復せず、fail-closed でエラーにする。
    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Inner>, RenderError> {
        self.inner
            .lock()
            .map_err(|_| RenderError::Internal("renderer state poisoned".to_owned()))
    }

    /// 現在のページに対する描画系要求を送る共通経路。
    ///
    /// クラッシュ後の再ロードが起きた場合、その `final_url` も `load` と同じ検査にかける。
    /// 不許可なら描画要求を送らず、現在のページを無効化する（以降は `PageNotLoaded`）。
    fn call(&self, request: Request) -> Result<MethodResult, RenderError> {
        let mut inner = self.lock()?;
        // 操作モードで読んだページはホストが保っており、core の `RenderGate` は読み直さない。
        // 同じホストへ送る（読み直すと入力・遷移の状態が失われる。TASK-127）。
        if inner.interactive_loaded {
            return inner
                .interactive
                .call_interactive(request)
                .map_err(map_host_error);
        }
        let Inner {
            process,
            nav_generation,
            current,
            ..
        } = &mut *inner;
        let page = current.as_ref().ok_or(RenderError::PageNotLoaded)?;
        let allow = self.allow_private_network_access;
        let mut rejected = false;
        let result = process.call_on_page_checked(page, *nav_generation, request, |loaded| {
            if validate_final_url(loaded.final_url(), allow).is_err() {
                rejected = true;
                // 送信中止の目印。呼び出し側は `rejected` を見て写像する。
                return Err(HostProcessError::InvalidRequest);
            }
            Ok(())
        });
        if rejected {
            *current = None;
            return Err(internal("final url rejected"));
        }
        result.map_err(map_host_error)
    }
}

/// ホストが返した `final_url` を検査して正規化済み文字列を返す。
///
/// core の [`check_network_target_url`] に加え、userinfo（`user:pass@host`）を含む URL は
/// 拒否する（untrusted な応答の資格情報を `PageLoad` へ載せない。core の fetch は除去するが、
/// 本 crate は URL パーサーを持たないため拒否で代える）。
fn validate_final_url(raw: &str, allow_private: bool) -> Result<String, ()> {
    let url = check_network_target_url(raw, allow_private).map_err(|_| ())?;
    let after_scheme = url.split_once("://").map(|(_, r)| r).ok_or(())?;
    let authority = after_scheme
        .split(['/', '?', '#', '\\'])
        .next()
        .unwrap_or_default();
    if authority.contains('@') {
        return Err(());
    }
    Ok(url)
}

impl fmt::Debug for HostRenderer {
    /// URL にトークンが入りうるため、長さだけを出す（OWASP A02）。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_struct("HostRenderer");
        match self.inner.lock() {
            Ok(inner) => s.field("nav_generation", &inner.nav_generation).field(
                "current_url_len",
                &inner.current.as_ref().map(|p| p.url().len()),
            ),
            Err(_) => s.field("state", &"poisoned"),
        };
        s.finish_non_exhaustive()
    }
}

fn internal(reason: &'static str) -> RenderError {
    RenderError::Internal(reason.to_owned())
}

/// [`HostProcessError`] を [`RenderError`] へ写像する（`host_process` のモジュール表の実装）。
///
/// ホスト由来の message・URL は `Internal` に詰めない（外部へ漏れる経路を作らない）。
fn map_host_error(err: HostProcessError) -> RenderError {
    match err {
        HostProcessError::Disabled | HostProcessError::InvalidHostBinary(_) => {
            RenderError::RenderingDisabled
        }
        HostProcessError::ExitedBeforeHello => RenderError::HostExitedBeforeHello,
        HostProcessError::SpawnFailed
        | HostProcessError::WorkDirFailed
        | HostProcessError::Crashed
        | HostProcessError::ResourceLimitExceeded
        | HostProcessError::CircuitOpen
        | HostProcessError::EgressIsolationUnavailable(_) => RenderError::HostUnavailable,
        HostProcessError::Timeout(_) => RenderError::Timeout,
        HostProcessError::ProtocolMismatch | HostProcessError::ProtocolViolation(_) => {
            RenderError::ProtocolMismatch
        }
        HostProcessError::Host(e) => match e.kind() {
            HostErrorKind::NotLoaded => RenderError::PageNotLoaded,
            HostErrorKind::NotFound => RenderError::ElementNotFound,
            HostErrorKind::Timeout => RenderError::Timeout,
            HostErrorKind::InvalidState => RenderError::InvalidState,
            HostErrorKind::TooLarge => RenderError::TooLarge,
            // 操作モードの `load`・`dom_snapshot` では、`navigator.webdriver` の確認の失敗（SEC-5・#1609）。
            HostErrorKind::Unsupported => RenderError::Unsupported,
            // 操作モードの `act`（TASK-128・設計 §14.7）。
            HostErrorKind::Stale => RenderError::Stale,
            HostErrorKind::NotActionable => RenderError::NotActionable,
            HostErrorKind::InvalidParams => RenderError::InvalidParams,
            _ => internal("render host reported an error"),
        },
        HostProcessError::InvalidRequest => internal("invalid render host request"),
        // 操作モード（TASK-123・TASK-124・TASK-127）。
        HostProcessError::NotInteractive => RenderError::NotInteractive,
        HostProcessError::InteractiveUnavailable(_) => RenderError::InteractiveUnavailable,
        HostProcessError::SessionLost => RenderError::SessionLost,
    }
}

/// 要素参照をセレクタ文字列にする。未知の参照種別は成功にせずエラーにする。
fn selector_of(element: &ElementRef) -> Result<&str, RenderError> {
    match element {
        ElementRef::Selector(s) => Ok(s.as_str()),
        _ => Err(internal("unsupported element reference")),
    }
}

impl Renderer for HostRenderer {
    fn load(&self, page: &PageRef) -> Result<PageLoad, RenderError> {
        // 失敗経路（入力検証の拒否を含む）のあとの描画が前ページを返さないよう、検証より前に
        // ロックを取って現在のページを捨てる（RenderGate と同じ fail-closed）。
        let mut inner = self.lock()?;
        inner.current = None;
        // 操作モードのホストは止める（同時に動かすホストは 1 つ。CDP の navigate は静的モードへ戻す）。
        inner.interactive.stop();
        inner.interactive_loaded = false;
        inner.nav_generation = inner
            .nav_generation
            .checked_add(1)
            .ok_or_else(|| internal("navigation generation overflow"))?;
        let generation = inner.nav_generation;

        if page.url() == "about:blank" {
            return Err(RenderError::PageNotLoaded);
        }
        let url = check_network_target_url(page.url(), self.allow_private_network_access)
            .map_err(|_| internal("url rejected"))?;
        let params = LoadParams::new(&url, self.load_timeout_ms)
            .map_err(|_| internal("invalid load parameters"))?;

        let result = inner
            .process
            .load(&params, generation)
            .map_err(map_host_error)?;
        // ホストが返した最終 URL も同じポリシーで再検査する（Servo 内部リダイレクトの部分的な緩和）。
        let final_url = validate_final_url(result.final_url(), self.allow_private_network_access)
            .map_err(|_| internal("final url rejected"))?;
        inner.current = Some(params);
        Ok(PageLoad::new(final_url))
    }

    fn capture_screenshot(&self, options: &ScreenshotOptions) -> Result<Screenshot, RenderError> {
        let result = self.call(Request::Screenshot(ScreenshotParams::new(
            options.full_page,
        )))?;
        let MethodResult::Screenshot(shot) = result else {
            return Err(RenderError::ProtocolMismatch);
        };
        let data = base64::decode(shot.data_base64(), base64::MAX_DECODED_BYTES)
            .map_err(|_| RenderError::ProtocolMismatch)?;
        if !data.starts_with(&PNG_SIGNATURE) {
            return Err(RenderError::ProtocolMismatch);
        }
        Ok(Screenshot::new(
            ImageFormat::Png,
            shot.width(),
            shot.height(),
            data,
        ))
    }

    fn element_visibility(&self, element: &ElementRef) -> Result<ElementVisibility, RenderError> {
        let params = VisibilityParams::new(selector_of(element)?)
            .map_err(|_| internal("invalid selector"))?;
        match self.call(Request::Visibility(params))? {
            MethodResult::Visibility(v) => Ok(ElementVisibility::new(v.visible())),
            _ => Err(RenderError::ProtocolMismatch),
        }
    }

    fn bounding_box(&self, element: &ElementRef) -> Result<BoundingBox, RenderError> {
        let params = BoundingBoxParams::new(selector_of(element)?)
            .map_err(|_| internal("invalid selector"))?;
        match self.call(Request::BoundingBox(params))? {
            MethodResult::BoundingBox(b) => {
                Ok(BoundingBox::new(b.x(), b.y(), b.width(), b.height()))
            }
            _ => Err(RenderError::ProtocolMismatch),
        }
    }

    /// 操作モードの Servo ホストを止める（TASK-130 の指摘 S-1・`AISNAP-16`・`AISNAP-20`・MS-11・#1638）。core の描画ゲートが、確定結果が操作モードで
    /// なくなったときに呼ぶ。止めた後の操作モードの要求は `NotInteractive`。
    fn release_interactive(&self) {
        // poison 時は状態が不整合でありうるが、止める向きの操作なので回復して行う。
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.interactive_loaded = false;
        // 同期に止める（猶予を待たずに落とし、待つのは後始末の時間だけ。CDP の navigate の開始もそれだけ待つ。利用者の
        // 判断で同期の停止を受け入れ。止める要求の前に落ちていたらブレーカーに数える）。
        inner.interactive.stop();
    }

    fn load_interactive(&self, page: &PageRef) -> Result<InteractivePageLoad, RenderError> {
        // 静的の `load` と同じく、検証より前に現在のページを捨てる（fail-closed）。静的モードのホストは止める。
        let mut inner = self.lock()?;
        inner.current = None;
        inner.interactive_loaded = false;
        inner.process.shutdown();
        inner.nav_generation = inner
            .nav_generation
            .checked_add(1)
            .ok_or_else(|| internal("navigation generation overflow"))?;
        let generation = inner.nav_generation;

        let url = check_network_target_url(page.url(), self.allow_private_network_access)
            .map_err(|_| internal("url rejected"))?;
        let params = LoadParams::new(&url, self.load_timeout_ms)
            .map_err(|_| internal("invalid load parameters"))?;
        let result = inner
            .interactive
            .load(&params, generation)
            .map_err(|e| match e {
                // `required` で隔離が成立しない場合も、操作モードを始められない（`AISNAP-21` の
                // `interactive_unavailable`。静的モードの `HostUnavailable` にしない）。
                HostProcessError::EgressIsolationUnavailable(_) => {
                    RenderError::InteractiveUnavailable
                }
                e => map_host_error(e),
            })?;
        let final_url = validate_final_url(result.final_url(), self.allow_private_network_access)
            .map_err(|_| internal("final url rejected"))?;
        let info = result.page().ok_or(RenderError::ProtocolMismatch)?;
        let id = InteractivePageId::new(info.session(), info.doc_seq())
            .map_err(|_| RenderError::ProtocolMismatch)?;
        inner.interactive_loaded = true;
        Ok(InteractivePageLoad::new(PageLoad::new(final_url), id))
    }

    fn dom_snapshot(&self) -> Result<HostDomSnapshot, RenderError> {
        let mut inner = self.lock()?;
        if !inner.interactive_loaded {
            return Err(RenderError::NotInteractive);
        }
        let result = inner
            .interactive
            .call_interactive(Request::DomSnapshot)
            .map_err(map_host_error);
        let MethodResult::DomSnapshot(d) = result? else {
            return Err(RenderError::ProtocolMismatch);
        };
        // 現在の URL も `load` の最終 URL と同じ検査にかける（要約・CDP に出るため。userinfo を拒否する）。
        let url = validate_final_url(d.url(), self.allow_private_network_access)
            .map_err(|_| internal("snapshot url rejected"))?;
        let id = InteractivePageId::new(d.page().session(), d.page().doc_seq())
            .map_err(|_| RenderError::ProtocolMismatch)?;
        HostDomSnapshot::new(
            id,
            &url,
            d.html().to_owned(),
            d.element_count(),
            d.snapshot(),
        )
        .map_err(|_| RenderError::ProtocolMismatch)
    }

    fn act(&self, request: &ActRequest) -> Result<ActOutcome, RenderError> {
        let params = act_params(request)?;
        let mut inner = self.lock()?;
        if !inner.interactive_loaded {
            return Err(RenderError::NotInteractive);
        }
        let result = inner
            .interactive
            .call_interactive(Request::Act(params))
            .map_err(map_host_error);
        let MethodResult::Act(a) = result? else {
            return Err(RenderError::ProtocolMismatch);
        };
        let id = InteractivePageId::new(a.page().session(), a.page().doc_seq())
            .map_err(|_| RenderError::ProtocolMismatch)?;
        Ok(ActOutcome::new(id, a.navigated()))
    }

    /// 操作モードのホストへ `wait` を送る（TASK-129・`AISNAP-18`・MS-11）。ホストの `timeout` は [`RenderError::Timeout`]
    /// でホストを保ち、応答が来なければ `host_process` がホストを破棄して [`RenderError::SessionLost`] にする。
    /// 待機の間はロックを持ち続ける（ホストを占有する。呼び出し元の ai が `busy` を返して他の要求を待たせない）。
    fn wait(&self, request: &WaitRequest) -> Result<WaitOutcome, RenderError> {
        let params = wait_params(request)?;
        let mut inner = self.lock()?;
        if !inner.interactive_loaded {
            return Err(RenderError::NotInteractive);
        }
        let result = inner
            .interactive
            .call_interactive(Request::Wait(params))
            .map_err(map_host_error);
        let MethodResult::Wait(w) = result? else {
            return Err(RenderError::ProtocolMismatch);
        };
        let id = InteractivePageId::new(w.page().session(), w.page().doc_seq())
            .map_err(|_| RenderError::ProtocolMismatch)?;
        check_wait_page(request, &id)?;
        Ok(WaitOutcome::new(id))
    }
}

/// 待機の成功応答のページが要求と合うかを確かめる（`AISNAP-18`・TASK-129・MS-11）。セッションは常に同じ、文書番号は
/// `load_complete` 以外では同じ（ホストは文書が変わったら `stale` を返す契約）、`load_complete` では要求以上。違えば応答の
/// 不正。
fn check_wait_page(request: &WaitRequest, got: &InteractivePageId) -> Result<(), RenderError> {
    let want = request.page();
    // 文書番号は単調に増える。`load_complete` は待機中の遷移を許すが、要求より古い文書の応答は契約違反。
    let same_doc = if matches!(request.condition(), CoreWaitCondition::LoadComplete) {
        got.doc_seq() >= want.doc_seq()
    } else {
        got.doc_seq() == want.doc_seq()
    };
    if got.session() == want.session() && same_doc {
        Ok(())
    } else {
        Err(RenderError::ProtocolMismatch)
    }
}

/// core の待機の要求をプロトコルの `wait` のパラメータにする。検査に通らなければ [`RenderError::InvalidParams`]
/// （ホストへ送らない）。条件の文字列はエラーに含めない。
fn wait_params(request: &WaitRequest) -> Result<WaitParams, RenderError> {
    let invalid = |_| RenderError::InvalidParams;
    let page =
        PageInfo::new(request.page().session(), request.page().doc_seq()).map_err(invalid)?;
    let condition = match request.condition() {
        CoreWaitCondition::SelectorPresent(s) => WaitCondition::SelectorPresent(s.clone()),
        CoreWaitCondition::SelectorAbsent(s) => WaitCondition::SelectorAbsent(s.clone()),
        CoreWaitCondition::TextPresent(t) => WaitCondition::TextPresent(t.clone()),
        CoreWaitCondition::LoadComplete => WaitCondition::LoadComplete,
        _ => return Err(RenderError::InvalidParams),
    };
    WaitParams::new(page, condition, request.timeout_ms()).map_err(invalid)
}

/// core の操作の要求をプロトコルの `act` のパラメータにする。検査に通らなければ [`RenderError::InvalidParams`]
/// （ホストへ送らない）。入力文字列はエラーに含めない。
fn act_params(request: &ActRequest) -> Result<ActParams, RenderError> {
    let invalid = |_| RenderError::InvalidParams;
    let page =
        PageInfo::new(request.page().session(), request.page().doc_seq()).map_err(invalid)?;
    let mut expect = ActExpect::new(request.tag()).map_err(invalid)?;
    if let Some(v) = request.id() {
        expect = expect.with_id(v).map_err(invalid)?;
    }
    if let Some(v) = request.name() {
        expect = expect.with_name(v).map_err(invalid)?;
    }
    if let Some(v) = request.type_attr() {
        expect = expect.with_type(v).map_err(invalid)?;
    }
    let action = match request.action() {
        ActAction::Click => Action::Click,
        ActAction::Fill { text, sensitive } => Action::fill(text, *sensitive).map_err(invalid)?,
        _ => return Err(RenderError::InvalidParams),
    };
    ActParams::new(page, request.snapshot(), request.node(), expect, action).map_err(invalid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_process::{InvalidBinaryReason, TimeoutPhase};
    use crate::protocol::{Method, Response};
    use serde_json::json;

    /// `AISNAP-18`・TASK-129・MS-11: 待機の成功応答は、要求と同じセッションで、`load_complete` 以外は同じ文書番号、
    /// `load_complete` は要求以上の文書番号。
    #[test]
    fn aisnap18_wait_response_page_must_match_request() {
        let page = |s: &str, d: u64| InteractivePageId::new(s, d).unwrap();
        let req = |c: CoreWaitCondition| WaitRequest::new(page("s1", 2), c, 100).unwrap();
        let sel = || CoreWaitCondition::SelectorPresent("#a".into());
        assert!(check_wait_page(&req(sel()), &page("s1", 2)).is_ok());
        assert!(matches!(
            check_wait_page(&req(sel()), &page("s1", 3)),
            Err(RenderError::ProtocolMismatch)
        ));
        assert!(matches!(
            check_wait_page(&req(sel()), &page("s2", 2)),
            Err(RenderError::ProtocolMismatch)
        ));
        let load = || CoreWaitCondition::LoadComplete;
        assert!(check_wait_page(&req(load()), &page("s1", 5)).is_ok());
        assert!(check_wait_page(&req(load()), &page("s1", 2)).is_ok());
        assert!(
            matches!(
                check_wait_page(&req(load()), &page("s1", 1)),
                Err(RenderError::ProtocolMismatch)
            ),
            "an older document is a protocol violation"
        );
        assert!(matches!(
            check_wait_page(&req(load()), &page("s2", 5)),
            Err(RenderError::ProtocolMismatch)
        ));
    }

    /// `AISNAP-18`・TASK-129: core が検査する待機の上限は protocol の上限と同じ（食い違うと正しい要求が送る直前に断られる）。
    #[test]
    fn task129_wait_limits_match_protocol() {
        use fandhe_browser_core::render::{MAX_WAIT_CONDITION_BYTES, MAX_WAIT_TIMEOUT_MS};
        assert_eq!(
            MAX_WAIT_CONDITION_BYTES,
            crate::protocol::MAX_WAIT_CONDITION_BYTES
        );
        assert_eq!(MAX_WAIT_TIMEOUT_MS, crate::protocol::MAX_WAIT_TIMEOUT_MS);
    }

    /// TASK-128: core が照合値の要素名を検査する上限は、protocol の上限と同じ（食い違うと正しい要求が
    /// 送る直前に `invalid_params` で断られる）。
    #[test]
    fn task128_act_tag_limit_matches_protocol() {
        assert_eq!(
            fandhe_browser_core::render::MAX_ACT_TAG_BYTES,
            crate::protocol::MAX_EXPECT_TAG_BYTES
        );
    }

    fn host_error(kind: &str) -> HostProcessError {
        let v = json!({"v": 1, "id": 1, "error": {"kind": kind, "message": "https://secret.example/?t=1"}});
        let r = Response::from_json(&v, Method::Screenshot).expect("response");
        HostProcessError::Host(r.outcome.expect_err("error response"))
    }

    /// RENDER-3: `HostProcessError` の写像表（host_process のモジュールコメント）を全 arm 検証する。
    #[test]
    fn render_3_error_mapping_table() {
        use RenderError as R;
        let cases: Vec<(HostProcessError, R)> = vec![
            (HostProcessError::Disabled, R::RenderingDisabled),
            (
                HostProcessError::InvalidHostBinary(InvalidBinaryReason::NotFound),
                R::RenderingDisabled,
            ),
            (HostProcessError::SpawnFailed, R::HostUnavailable),
            (HostProcessError::WorkDirFailed, R::HostUnavailable),
            (HostProcessError::Crashed, R::HostUnavailable),
            (
                HostProcessError::ExitedBeforeHello,
                R::HostExitedBeforeHello,
            ),
            (HostProcessError::ResourceLimitExceeded, R::HostUnavailable),
            (HostProcessError::CircuitOpen, R::HostUnavailable),
            (
                HostProcessError::EgressIsolationUnavailable(
                    crate::host_process::EgressIsolationUnavailable::SandboxToolNotFound,
                ),
                R::HostUnavailable,
            ),
            (HostProcessError::Timeout(TimeoutPhase::Load), R::Timeout),
            (HostProcessError::ProtocolMismatch, R::ProtocolMismatch),
            (
                HostProcessError::ProtocolViolation(crate::protocol::ProtocolError::InvalidParams(
                    "x",
                )),
                R::ProtocolMismatch,
            ),
            (host_error("not_loaded"), R::PageNotLoaded),
            (host_error("not_found"), R::ElementNotFound),
            (host_error("timeout"), R::Timeout),
            // 操作モード（TASK-123・TASK-124）。
            (host_error("invalid_state"), R::InvalidState),
            (host_error("too_large"), R::TooLarge),
            (HostProcessError::SessionLost, R::SessionLost),
            (HostProcessError::NotInteractive, R::NotInteractive),
            (
                HostProcessError::InteractiveUnavailable(
                    crate::host_process::InteractiveUnavailable::PrivateNetworkAllowed,
                ),
                R::InteractiveUnavailable,
            ),
        ];
        for (input, expected) in cases {
            let label = format!("{input:?}");
            let got = map_host_error(input);
            assert_eq!(format!("{got:?}"), format!("{expected:?}"), "{label}");
        }
        for e in [
            host_error("internal"),
            host_error("load_failed"),
            HostProcessError::InvalidRequest,
        ] {
            let got = map_host_error(e);
            let detail = got.internal_detail().expect("Internal");
            assert!(!detail.contains("secret.example"), "{detail}");
        }
    }

    /// REPAIR-4: `dyn Renderer` として使え、`Send + Sync` である。
    #[test]
    fn render_3_host_renderer_is_object_safe_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<HostRenderer>();
        fn _object(_: &dyn Renderer) {}
    }

    /// OWASP A02: `Debug` に URL を出さない。
    #[test]
    fn render_3_debug_does_not_leak_url() {
        let bin = crate::host_process::resolve_host_binary(
            std::env::current_exe().ok().as_deref(),
            None,
            None,
        )
        .expect("binary");
        let r = HostRenderer::new(HostRendererConfig::new(HostProcessConfig::new(bin)));
        let s = format!("{r:?}");
        assert!(s.contains("nav_generation"), "{s}");
        assert!(!s.contains("http"), "{s}");
    }

    /// SEC: ホストの `final_url` は userinfo を含むと拒否し、不許可アドレスも拒否する。
    #[test]
    fn render_3_final_url_rejects_userinfo_and_private() {
        assert_eq!(
            validate_final_url("https://example.com/a", false),
            Ok("https://example.com/a".to_owned())
        );
        for bad in [
            "https://user:pw@example.com/",
            "https://user@example.com/",
            "http://127.0.0.1/",
            "file:///etc/passwd",
        ] {
            assert_eq!(validate_final_url(bad, false), Err(()), "{bad}");
        }
        // userinfo 風の文字列がパス・クエリにあるだけなら許可する。
        assert!(validate_final_url("https://example.com/p?x=a@b", false).is_ok());
    }

    /// 入力検証で拒否された `load` も現在のページを捨て、以降の描画系は `PageNotLoaded` になる。
    #[test]
    fn render_3_rejected_load_clears_current_page() {
        let bin = crate::host_process::resolve_host_binary(
            std::env::current_exe().ok().as_deref(),
            None,
            None,
        )
        .expect("binary");
        let r = HostRenderer::new(HostRendererConfig::new(HostProcessConfig::new(bin)));
        for url in ["about:blank", "http://127.0.0.1/", "file:///etc/passwd"] {
            r.inner.lock().expect("lock").current =
                Some(LoadParams::new("https://example.com/", None).expect("params"));
            assert!(r.load(&PageRef::new(url)).is_err(), "{url}");
            assert!(r.inner.lock().expect("lock").current.is_none(), "{url}");
            assert!(matches!(
                r.element_visibility(&ElementRef::Selector("a".to_owned())),
                Err(RenderError::PageNotLoaded)
            ));
        }
    }
}
