//! core の [`Renderer`] を Servo ホスト（別プロセス）越しに実装する `HostRenderer`（RENDER-1・RENDER-3・PLUG-1・SEC-2。TASK-38（38.6）。
//! 設計 `docs/design/servo-host-design.md` §2.2・§2.4・§2.5・§2.7・§3.1・§3.3）。
//!
//! cdp・ai は `AppState` 経由の `dyn Renderer` でしか描画に触れない。本型は [`HostProcess`]（子プロセス管理）を包み、`load`・`capture_screenshot`・
//! `element_visibility`・`bounding_box` をホストの `load`・`screenshot`・`visibility`・`bounding_box` に、`load_interactive`・`dom_snapshot`・`act` を操作モードのホストの
//! 同名メソッドに対応させる（`act` は TASK-128）。結合テストは `tests/basic_api.rs`（偽ホスト。TASK-38.8a）。操作モード（TASK-127・`AISNAP-16`・設計 §14.1）は静的モードとは別の
//! [`HostProcess`]（[`HostProcessConfig::with_interactive`]）で扱い、同時に動かすホストは 1 つ（片方を読み込むときにもう片方を止める。RSS の上限をホスト 2 つ分にしない）。
//! 隔離が成立しない・内部アドレスを許す設定では [`RenderError::InteractiveUnavailable`] を返し、静的モードへ落とさない。
//!
//! # 方針
//!
//! - ホストの応答は untrusted。フレーム長・画像寸法は codec・protocol が確保前に検証済みで、本モジュールは base64 の出力サイズ（確保前）と PNG シグネチャを追加で検査する。
//!   期待と違う結果 variant・不正な画像は [`RenderError::ProtocolMismatch`] にし、成功を装わない。
//! - `load` の送信前に URL の到達先を core の [`check_main_frame_url`] で検査する（scheme・IP リテラル・`localhost`・起動時に許す宛先の一覧）。ホストが返した `final_url`（クラッシュ後の再ロード分を含む）も
//!   同じ検査を通し、userinfo を含む URL は拒否する。一覧を指定した起動では主フレームを一覧の中に限る（`RENDER-3`・`SEC-2`・TASK-134・MS-12）。Servo 内部のリダイレクトやサブリソース取得の部分的な緩和にすぎず、DNS 名がプライベート IP に解決される場合・DNS リバインディングは防げない（設計 §2.5・§13 のオーナー判断待ち）。
//! - 失敗した `load` のあとは「現在のページ」を捨て、以降の描画系は [`RenderError::PageNotLoaded`]（前ページの描画を返さない。fail-closed）。
//! - ホストの起動世代の管理とクラッシュ後の再ロードは [`HostProcess::call_on_page`] が担い、本型はナビゲーション世代だけを持つ。UA・ヘッダ・ビューポート等の識別面を変える設定は持たない（SEC-2）。
//! - 未実装・暫定: URL 拒否専用の `RenderError` variant は無く（core の公開 API 変更になるため）、拒否は [`RenderError::Internal`] の固定文言（URL・アドレスは含めない）。
//!   描画系の同時 in-flight は 1（`Mutex` を呼び出しの間だけ持つ。設計 §2.4）。

mod base64;

use std::fmt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use fandhe_browser_core::interactive::{HostDomSnapshot, InteractivePageId};
use fandhe_browser_core::render::{
    ActAction, ActOutcome, ActRequest, BoundingBox, ElementRef, ElementVisibility, FrozenArea,
    FrozenCapture, FrozenDom, FrozenElement, FrozenLayout, ImageFormat, InteractivePageLoad,
    PageCookies, PageLoad, PageRef, RenderError, Renderer, Screenshot, ScreenshotOptions,
    WaitCondition as CoreWaitCondition, WaitOutcome, WaitRequest,
};
use fandhe_browser_core::{AllowedTargets, check_main_frame_url};

use crate::host_process::{HostProcess, HostProcessConfig, HostProcessError};
use crate::protocol::{
    ActExpect, ActParams, Action, BoundingBoxParams, HostErrorKind, InspectDomResult,
    LoadFrozenParams, LoadParams, MAX_LOAD_FROZEN_HTML_BYTES, MethodResult, PageInfo, Request,
    ScreenshotParams, ScreenshotResult, ViewportParams, VisibilityParams, WaitCondition,
    WaitParams,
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
    allowed_targets: AllowedTargets,
    load_timeout_ms: Option<u32>,
}

impl HostRendererConfig {
    /// 子プロセス設定から作る。プライベートネットワークは既定で拒否（core の fetch と同じ）。
    pub fn new(process: HostProcessConfig) -> Self {
        Self {
            process,
            allow_private_network_access: false,
            allowed_targets: AllowedTargets::default(),
            load_timeout_ms: None,
        }
    }

    /// loopback・プライベート IP・`localhost` への `load` を許可するか（既定 false）。
    pub fn with_allow_private_network_access(mut self, allow: bool) -> Self {
        self.allow_private_network_access = allow;
        self
    }

    /// 起動時に許す宛先の一覧（既定は空。`RENDER-3`・`SEC-2`・`RENDER-1`・TASK-38・TASK-134・MS-12）。
    ///
    /// - 前提: 起動引数だけから作った一覧。AI API・MCP の経路には渡さない（空の一覧で判定する）
    /// - 効果: 主フレーム（`load`・写し・`final_url`）を一覧の中に限り、egress プロキシは一覧の宛先だけ内部アドレスでも通す。
    ///   一覧が空でなければ操作モードを起動しない
    pub fn with_allowed_targets(mut self, targets: AllowedTargets) -> Self {
        self.allowed_targets = targets;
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
/// 遅延起動で、`new` ではホストを起動しない。cliが `AppState` へ注入する。
pub struct HostRenderer {
    inner: Mutex<Inner>,
    /// 求められている描画の大きさ（上位 32 ビットが幅・下位が高さ。検証済み）。cdp の非同期のハンドラが描画中の
    /// ロックを待たずに書けるよう、ロックの外に置き、[`Self::lock`] で両方のホストへ写す（RENDER-8・TASK-133）。
    viewport: AtomicU64,
    allow_private_network_access: bool,
    allowed_targets: AllowedTargets,
    load_timeout_ms: Option<u32>,
}

impl HostRenderer {
    /// 操作モードのホストの子の PID・ホスト本体の PID（RSS 監視が未解決なら `None`）・作業ディレクトリ（動いて
    /// いなければ `None`）。結合テストが、止めた後に子とホスト本体が終わり作業ディレクトリが消えることを確かめる
    /// ための入口（TASK-130）。Linux の egress 隔離下では子は `bwrap` で、ホスト本体は
    /// 名前空間の中にいるため 2 つの PID は異なる。
    #[doc(hidden)]
    pub fn interactive_host_for_tests(&self) -> Option<(u32, Option<u32>, std::path::PathBuf)> {
        let inner = self.inner.lock().ok()?;
        Some((
            inner.interactive.pid()?,
            inner.interactive.monitored_pid(),
            inner.interactive.workdir_path()?,
        ))
    }

    /// 設定から作る。ホストは最初の `load` で起動する。
    pub fn new(config: HostRendererConfig) -> Self {
        // egress プロキシの内部アドレス判定と `load` の URL 検査を同じ設定値・一覧にそろえる（SSRF。
        // 食い違うと片方だけが許す経路ができる）。
        let mut process = config.process;
        process.allow_private_network_access = config.allow_private_network_access;
        process.allowed_targets = config.allowed_targets.clone();
        let interactive = process.clone().with_interactive(true);
        Self {
            inner: Mutex::new(Inner {
                process: HostProcess::new(process),
                interactive: HostProcess::new(interactive),
                interactive_loaded: false,
                nav_generation: 0,
                current: None,
            }),
            viewport: AtomicU64::new(pack(ViewportParams::DEFAULT)),
            allow_private_network_access: config.allow_private_network_access,
            allowed_targets: config.allowed_targets,
            load_timeout_ms: config.load_timeout_ms,
        }
    }

    /// 状態のロックを取る。poison 時は複数段階の状態（子プロセス・世代）が不整合でありうる
    /// ため回復せず、fail-closed でエラーにする。
    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Inner>, RenderError> {
        self.lock_with_viewport().map(|(inner, _)| inner)
    }

    /// [`Self::lock`] と同じで、両方のホストへ写した大きさ（このロックの間の描画に使う大きさ）も返す。
    fn lock_with_viewport(
        &self,
    ) -> Result<(std::sync::MutexGuard<'_, Inner>, ViewportParams), RenderError> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| RenderError::Internal("renderer state poisoned".to_owned()))?;
        let viewport = unpack(self.viewport.load(Ordering::Acquire));
        inner.process.set_viewport(viewport);
        inner.interactive.set_viewport(viewport);
        // コンテキストを渡さない描画は既定のコンテキストで行う（前の描画の値を残さない。`PROF-7`・TASK-116・MS-3・#1811）。
        inner.process.set_context(None);
        Ok((inner, viewport))
    }

    /// 写しの撮影と測定の、ホストへ送る前の検査（TASK-135・`CDP-8`）。返したロックを持ったまま続けて送る。
    fn prepare_frozen(
        &self,
        capture: &FrozenCapture,
    ) -> Result<(std::sync::MutexGuard<'_, Inner>, LoadFrozenParams), RenderError> {
        let (mut inner, viewport) = self.lock_with_viewport()?;
        // ロックのたびに既定へ戻るため、取った後に渡す。
        inner.process.set_context(capture.context.clone());
        if capture
            .viewport
            .is_some_and(|v| v != (viewport.width(), viewport.height()))
        {
            return Err(RenderError::ViewportMismatch);
        }
        if inner.interactive_loaded {
            return Err(RenderError::InvalidState);
        }
        // 読み込みに失敗した操作モードのホストが残っていれば止める（同時に動かすホストは 1 つ。`load` と同じ）。
        inner.interactive.stop();
        // 主フレームの文書は写しに差し替えるが、CSS・画像などはホストが取得するため `load` と同じ到達先の検査をする。
        let url = self
            .check_main_frame(&capture.url)
            .map_err(|_| internal("url rejected"))?;
        if capture.html.len() > MAX_LOAD_FROZEN_HTML_BYTES {
            return Err(RenderError::TooLarge);
        }
        let params =
            LoadFrozenParams::new(&url, &capture.html).map_err(|_| RenderError::InvalidParams)?;
        Ok((inner, params))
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
        let mut rejected = false;
        let result = process.call_on_page_checked(page, *nav_generation, request, |loaded| {
            if self.validate_final_url(loaded.final_url()).is_err() {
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

    /// 主フレームとして開く URL の検査（core の [`check_main_frame_url`]。`RENDER-3`・`SEC-2`・TASK-134・MS-12）。
    fn check_main_frame(&self, url: &str) -> fandhe_browser_core::Result<String> {
        check_main_frame_url(
            url,
            self.allow_private_network_access,
            &self.allowed_targets,
        )
    }

    /// ホストが返した `final_url` を検査して正規化済み文字列を返す。
    ///
    /// [`Self::check_main_frame`] に加え、userinfo（`user:pass@host`）を含む URL は
    /// 拒否する（untrusted な応答の資格情報を `PageLoad` へ載せない。core の fetch は除去するが、
    /// 本 crate は URL パーサーを持たないため拒否で代える）。
    fn validate_final_url(&self, raw: &str) -> Result<String, ()> {
        validate_final_url(
            raw,
            self.allow_private_network_access,
            &self.allowed_targets,
        )
    }
}

/// [`HostRenderer::validate_final_url`] の本体（設定を引数で受ける）。
fn validate_final_url(
    raw: &str,
    allow_private: bool,
    targets: &AllowedTargets,
) -> Result<String, ()> {
    let url = check_main_frame_url(raw, allow_private, targets).map_err(|_| ())?;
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

/// 大きさを 1 つの `u64` にする（上位 32 ビットが幅）。
fn pack(v: ViewportParams) -> u64 {
    (u64::from(v.width()) << 32) | u64::from(v.height())
}

/// [`pack`] の逆。壊れた値は既定の大きさにする。
fn unpack(v: u64) -> ViewportParams {
    u32::try_from(v >> 32)
        .ok()
        .zip(u32::try_from(v & u64::from(u32::MAX)).ok())
        .and_then(|(w, h)| ViewportParams::new(w, h).ok())
        .unwrap_or(ViewportParams::DEFAULT)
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
            // 操作モードの `load`・`dom_snapshot` では、`navigator.webdriver` の確認の失敗（SEC-5）。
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
        // `wait` を申告しないホスト（いまの実ホスト）。`call_interactive` が生存の確認の後、上限の検査より先に断る。
        HostProcessError::MethodUnsupported => RenderError::Unsupported,
        // 操作モードのページがある間に大きさが変わった（RENDER-8・TASK-133）。
        HostProcessError::ViewportMismatch => RenderError::ViewportMismatch,
    }
}

/// ホストの撮影結果を PNG として検査して core の型にする（ホストの応答は untrusted）。
fn decode_png(shot: &ScreenshotResult) -> Result<Screenshot, RenderError> {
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

/// 要素参照をセレクタ文字列にする。未知の参照種別は成功にせずエラーにする。
fn selector_of(element: &ElementRef) -> Result<&str, RenderError> {
    match element {
        ElementRef::Selector(s) => Ok(s.as_str()),
        _ => Err(internal("unsupported element reference")),
    }
}

/// ホストへ送る位置。0 は送らない（写しは位置 0 から描かれるため、旧ホストでも同じ結果になる。`CDP-8`・#1874）。
fn host_scroll(capture: &FrozenCapture) -> Option<[u32; 2]> {
    (capture.scroll != [0, 0]).then_some(capture.scroll)
}

/// `inspect_dom` の結果を core の型へ写し替える（TASK-135・`CDP-8`）。
fn frozen_dom(dom: InspectDomResult) -> FrozenDom {
    let (frames, shadow_roots) = (dom.frames(), dom.shadow_roots());
    let elements = dom
        .into_elements()
        .into_iter()
        .map(|e| FrozenElement::new(e.ns, e.name, e.attrs))
        .collect();
    FrozenDom::new(elements, frames, shadow_roots)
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
        let url = self
            .check_main_frame(page.url())
            .map_err(|_| internal("url rejected"))?;
        let params = LoadParams::new(&url, self.load_timeout_ms)
            .map_err(|_| internal("invalid load parameters"))?;

        let result = inner
            .process
            .load(&params, generation)
            .map_err(map_host_error)?;
        // ホストが返した最終 URL も同じポリシーで再検査する（Servo 内部リダイレクトの部分的な緩和）。
        let final_url = self
            .validate_final_url(result.final_url())
            .map_err(|_| internal("final url rejected"))?;
        inner.current = Some(params);
        Ok(PageLoad::new(final_url))
    }

    fn capture_screenshot(&self, options: &ScreenshotOptions) -> Result<Screenshot, RenderError> {
        // 範囲は 1 つだけ（RENDER-9・TASK-134）。不正な指定はホストへ送らずに断る。`screenshot.element`・`screenshot.page_clip` を
        // 載せない旧ホストへは `HostProcess` が送らずに `MethodUnsupported`（→ `Unsupported`）にする。
        let params = match (&options.selector, options.full_page, options.clip) {
            (Some(selector), false, None) => {
                ScreenshotParams::element(selector).map_err(|_| RenderError::InvalidParams)?
            }
            (None, false, Some(rect)) => {
                ScreenshotParams::page_clip(rect).map_err(|_| RenderError::InvalidParams)?
            }
            (None, full_page, None) => ScreenshotParams::new(full_page),
            _ => return Err(RenderError::InvalidParams),
        };
        let result = self.call(Request::Screenshot(params))?;
        let MethodResult::Screenshot(shot) = result else {
            return Err(RenderError::ProtocolMismatch);
        };
        decode_png(&shot)
    }

    /// 写しをスクリプトなしで描いて撮る（TASK-135・`CDP-8`。設計 `cdp-screenshot-frozen-render.md`
    /// 「撮る流れ」の 5〜9）。`load_frozen` から撮影までを 1 つのロックの中で続け、間に他の描画系の要求を挟ませない。
    ///
    /// `check` はホストが作った DOM の並び（`inspect_dom`）を受け、`Err` なら撮らずにそれを返す（木 A との比較は core。
    /// PR 4）。`load_frozen`・`inspect_dom`・`capture.area` に要る拡張のどれかを載せない旧ホストには何も送らず `Unsupported`。操作モードのページがある間は
    /// 断る（`InvalidState`。操作モードの文書は撮らない）。`current` は変えず、ホストの読み込み済みの記録を捨てるため、
    /// 次の描画系の要求は `current` を読み直す。`capture.viewport` が、このロックで写した大きさ（撮影に使う大きさ）と
    /// 違えば何も送らず `ViewportMismatch`（照合の後に別の接続が大きさを変えた。ロックの後の変更は次の描画から効く）。
    fn capture_frozen_screenshot(
        &self,
        capture: &FrozenCapture,
        check: &mut dyn FnMut(&FrozenDom) -> Result<(), RenderError>,
    ) -> Result<Screenshot, RenderError> {
        let (mut inner, params) = self.prepare_frozen(capture)?;
        let shot = inner
            .process
            .capture_frozen(params, capture.area, host_scroll(capture), |dom| {
                check(&frozen_dom(dom))
            })
            .map_err(map_host_error)??;
        decode_png(&shot)
    }

    /// 写しをスクリプトなしで描いて測る（`CDP-8`・#1790）。送る前の検査と、`check`・旧ホスト・読み込み済みの記録の扱いは
    /// [`Self::capture_frozen_screenshot`] と同じ。
    fn measure_frozen(
        &self,
        capture: &FrozenCapture,
        check: &mut dyn FnMut(&FrozenDom) -> Result<(), RenderError>,
    ) -> Result<FrozenLayout, RenderError> {
        if capture.area != FrozenArea::Viewport {
            return Err(RenderError::InvalidParams);
        }
        let (mut inner, params) = self.prepare_frozen(capture)?;
        let mut elements = Vec::new();
        let measured = inner
            .process
            .measure_frozen(params, host_scroll(capture), |dom| {
                let dom = frozen_dom(dom);
                check(&dom)?;
                elements = dom.elements;
                Ok::<_, RenderError>(())
            })
            .map_err(map_host_error)??;
        let layout = FrozenLayout::new(elements, measured.styles, measured.boxes)
            .with_document_size(measured.document_size);
        Ok(match measured.scroll {
            Some(at) => layout.with_scroll(at),
            None => layout,
        })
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

    /// 大きさを覚える（ロックも I/O もしない。両方のホストへ写すのは次の描画の [`Self::lock`]。RENDER-8・TASK-133）。
    fn set_viewport(&self, width: u32, height: u32) -> Result<(), RenderError> {
        let viewport =
            ViewportParams::new(width, height).map_err(|_| RenderError::InvalidParams)?;
        self.viewport.store(pack(viewport), Ordering::Release);
        Ok(())
    }

    fn supports_viewport(&self) -> bool {
        true
    }

    fn viewport(&self) -> Option<(u32, u32)> {
        let v = unpack(self.viewport.load(Ordering::Acquire));
        Some((v.width(), v.height()))
    }

    /// 操作モードの Servo ホストを止める（TASK-130・`AISNAP-16`・`AISNAP-20`・MS-11）。core の描画ゲートが、確定結果が操作モードで
    /// なくなったときに呼ぶ。止めた後の操作モードの要求は `NotInteractive`。
    fn release_interactive(&self) {
        // poison 時は状態が不整合でありうるが、止める向きの操作なので回復して行う。
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.interactive_loaded = false;
        // 同期に止める（猶予を待たずに落とし、待つのは後始末の時間だけ。止める要求の前に落ちていたらブレーカーに数える）。
        // 呼び出し元の core の描画ゲートは、ゲートを持ったまま呼ぶ（次のホストの起動は回収の後）。CDP の navigate から
        // 届いた停止は、ゲートが別のスレッドで行い、CDP のハンドラを待たせない。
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

        let url = self
            .check_main_frame(page.url())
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
        let final_url = self
            .validate_final_url(result.final_url())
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
        let url = self
            .validate_final_url(d.url())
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

    fn page_cookies(&self) -> Result<PageCookies, RenderError> {
        let mut inner = self.lock()?;
        if !inner.interactive_loaded {
            return Err(RenderError::NotInteractive);
        }
        let result = inner
            .interactive
            .call_interactive(Request::PageCookies)
            .map_err(map_host_error);
        let MethodResult::PageCookies(c) = result? else {
            return Err(RenderError::ProtocolMismatch);
        };
        // 検査した値と渡す値を同じにするため、正規化で変わる URL も断る。
        if self.validate_final_url(c.url()).as_deref() != Ok(c.url()) {
            return Err(internal("cookies url rejected"));
        }
        let id = InteractivePageId::new(c.page().session(), c.page().doc_seq())
            .map_err(|_| RenderError::ProtocolMismatch)?;
        Ok(PageCookies::new(id, c.url(), c.cookies().to_vec()))
    }

    fn act(&self, request: &ActRequest) -> Result<ActOutcome, RenderError> {
        let params = act_params(request)?;
        let mut inner = self.lock()?;
        if !inner.interactive_loaded {
            return Err(RenderError::NotInteractive);
        }
        // 送る前に断った要求（符号化した後の要求フレームの上限〔64 KiB〕超え等）は呼び出し側の入力の問題で、
        // ホストの状態は変わらない。`select` の値に制御文字が多いと件数・長さの上限の内でも超えうるため、
        // `invalid_params` で返す（設計 §14.6・`AISNAP-17`・TASK-128・MS-11）。
        let result = inner
            .interactive
            .call_interactive(Request::Act(params))
            .map_err(|e| match e {
                HostProcessError::InvalidRequest => RenderError::InvalidParams,
                e => map_host_error(e),
            });
        let MethodResult::Act(a) = result? else {
            return Err(RenderError::ProtocolMismatch);
        };
        let id = InteractivePageId::new(a.page().session(), a.page().doc_seq())
            .map_err(|_| RenderError::ProtocolMismatch)?;
        Ok(ActOutcome::new(id, a.navigated()))
    }

    /// 待機（TASK-129・`AISNAP-18`・MS-11）。スタブ: 引数を検査して、常に [`RenderError::Unsupported`]（ホストへ送らない）。
    /// main の旧ホストも同じプロトコル v1 で `wait` を申告し、遷移元の読み込みの完了を遷移先の完了と取り違えるため、
    /// `hello` の申告だけでは直した版と区別できない。版で区別する仕組みと送信は `load_complete` を入れるときに戻す（設計 §14.5）。
    fn wait(&self, request: &WaitRequest) -> Result<WaitOutcome, RenderError> {
        wait_params(request)?;
        Err(RenderError::Unsupported)
    }
}

/// core の待機の要求をプロトコルの `wait` のパラメータにする。検査に通らなければ [`RenderError::InvalidParams`]
/// （ホストへ送らない）。
fn wait_params(request: &WaitRequest) -> Result<WaitParams, RenderError> {
    let invalid = |_| RenderError::InvalidParams;
    let page =
        PageInfo::new(request.page().session(), request.page().doc_seq()).map_err(invalid)?;
    let condition = match request.condition() {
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
        ActAction::Select { values } => {
            let values: Vec<&str> = values.iter().map(String::as_str).collect();
            Action::select(&values).map_err(invalid)?
        }
        ActAction::Press { key } => Action::press(key).map_err(invalid)?,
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

    /// `AISNAP-18`・TASK-129・MS-11: core が検査する待機の上限は protocol の上限と同じ（食い違うと正しい要求が送る直前に断られる）。
    #[test]
    fn task129_wait_limits_match_protocol() {
        use fandhe_browser_core::render::MAX_WAIT_TIMEOUT_MS;
        assert_eq!(MAX_WAIT_TIMEOUT_MS, crate::protocol::MAX_WAIT_TIMEOUT_MS);
    }

    /// `RENDER-8`: core の既定の画面の大きさは、ホストの既定と同じ（食い違うと、指定を解除しても元の大きさに戻らない）。
    #[test]
    fn render8_default_viewport_matches_protocol() {
        let (width, height) = fandhe_browser_core::render::DEFAULT_VIEWPORT;
        assert_eq!(
            ViewportParams::DEFAULT,
            ViewportParams::new(width, height).unwrap()
        );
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

    /// `AISNAP-17`・TASK-128・MS-11: core が検査する `fill`・`select`・`press` の上限は protocol の上限と同じ。
    #[test]
    fn aisnap17_act_action_limits_match_protocol() {
        use crate::protocol as p;
        use fandhe_browser_core::render as core;
        assert_eq!(
            (
                core::MAX_FILL_TEXT_BYTES,
                core::MAX_SELECT_VALUES,
                core::MAX_SELECT_VALUE_BYTES,
                core::MAX_PRESS_KEY_BYTES
            ),
            (
                p::MAX_FILL_TEXT_BYTES,
                p::MAX_SELECT_VALUES,
                p::MAX_SELECT_VALUE_BYTES,
                p::MAX_KEY_BYTES
            )
        );
    }

    /// `AISNAP-17`・TASK-128・MS-11: `select`・`press` はプロトコルの同じ操作へ写す。
    #[test]
    fn aisnap17_act_params_maps_select_and_press() {
        let params = |action: ActAction| {
            let req = ActRequest::new(
                InteractivePageId::new("0123456789abcdef0123456789abcdef", 1).unwrap(),
                "s1",
                3,
                "select",
                [None; 3],
                action,
            )
            .unwrap();
            act_params(&req).unwrap().action().clone()
        };
        assert!(
            params(ActAction::Select {
                values: vec!["a".into(), "b".into()]
            }) == Action::select(&["a", "b"]).unwrap()
        );
        assert!(
            params(ActAction::Press {
                key: "Enter".into()
            }) == Action::press("Enter").unwrap()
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
            (HostProcessError::MethodUnsupported, R::Unsupported),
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
        let none = AllowedTargets::default();
        assert_eq!(
            validate_final_url("https://example.com/a", false, &none),
            Ok("https://example.com/a".to_owned())
        );
        for bad in [
            "https://user:pw@example.com/",
            "https://user@example.com/",
            "http://127.0.0.1/",
            "file:///etc/passwd",
        ] {
            assert_eq!(validate_final_url(bad, false, &none), Err(()), "{bad}");
        }
        // userinfo 風の文字列がパス・クエリにあるだけなら許可する。
        assert!(validate_final_url("https://example.com/p?x=a@b", false, &none).is_ok());
    }

    /// RENDER-3・SEC-2・TASK-134: 一覧つきでは `final_url` を一覧に限る（公開先も断る）。userinfo は一覧でも断る。
    #[test]
    fn render_3_final_url_limited_to_allowed_targets() {
        let list = AllowedTargets::new([fandhe_browser_core::AllowedTarget::parse(
            "http://localhost:3000",
        )
        .expect("target")]);
        assert_eq!(
            validate_final_url("http://localhost:3000/a", false, &list),
            Ok("http://localhost:3000/a".to_owned())
        );
        for bad in [
            "https://example.com/",
            "http://localhost:3001/",
            "http://127.0.0.1:3000/",
            "http://u@localhost:3000/",
        ] {
            assert_eq!(validate_final_url(bad, false, &list), Err(()), "{bad}");
            assert_eq!(validate_final_url(bad, true, &list), Err(()), "{bad}");
        }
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
