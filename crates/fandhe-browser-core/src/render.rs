//! 描画機能への境界を定義するモジュール（RENDER-1・TASK-33（サブタスク 33.2）・MS-1）。
//!
//! `fandhe-browser-cdp`・`fandhe-browser-ai` は Servo 実装（`fandhe-browser-render`）へ
//! 直接依存せず、本モジュールが公開する [`Renderer`] トレイト経由でのみスクリーンショット
//! 取得・要素可視性判定・境界ボックス取得へアクセスする
//! （`self-repair-design.md`「crate 間の依存方向と `AppState` の配置」決定 4）。
//!
//! 本モジュールはトレイトと入出力型・エラー型の定義に加え、feature `rendering` 無効時
//! （または `fandhe-browser-cli` 側で具象実装がまだ結線されていない時）に用いる既定実装
//! [`DisabledRenderer`] を提供する（TASK-33（サブタスク 33.3）・issue #47）。
//!
//! ページ指定（[`Renderer::load`]・[`PageRef`]・[`PageLoad`]）は TASK-38・#987（`RENDER-1`・
//! `RENDER-3`）で追加した。`HostRenderer` による実装は #235（済み）。
//!
//! ## 本モジュールの範囲外（将来仕様。REPAIR-3: 実装済みを装わない）
//!
//! - （済み）feature `rendering` の Cargo 定義: workspace 登録は #45、cli 側の feature 結線は TASK-33.4・#459（`RENDER-1`、`MS-1`）
//! - cli による具象実装の注入（`RENDER-1`、`TASK-38`、`MS-3`。cli の feature 結線は済みで、具象実装と注入は未実装）。`AppState` への
//!   格納自体は [`crate::state::AppState`] で実装済み（TASK-41.1・#169）
//! - `fandhe-browser-render`（Servo）側の本実装（`RENDER-1`、`TASK-33` 本体・`TASK-38`、`MS-1`/`MS-4`）

use crate::interactive::{HostDomSnapshot, InteractivePageId};

/// 描画機能（スクリーンショット・可視性判定・境界ボックス取得）への唯一の境界となるトレイト
/// （RENDER-1）。
///
/// `cdp`・`ai` はこのトレイトのオブジェクト（`dyn Renderer`）を介してのみ描画機能へアクセスする
/// 想定のため、object-safe（`dyn` 互換）である必要がある。`AppState` から複数の呼び出し元
/// （CDP ハンドラ・AI API）へ共有される前提のため `Send + Sync` を要求する。
///
/// 非同期ランタイムへの依存を本 crate に持ち込まないため、メソッドは `async fn` にせず
/// 同期シグネチャとする（実装側で必要であれば内部的にブロッキング呼び出しへ変換する）。
pub trait Renderer: Send + Sync {
    /// 描画対象のページを読み込ませる（RENDER-1・RENDER-3・TASK-38）。
    ///
    /// Servo ホスト方式（別プロセス。`docs/design/servo-host-design.md` §3.3）では、描画系
    /// メソッドの前にホストへ URL を `load` させる必要がある。[`crate::state::AppState`] の
    /// 描画ラッパーがナビゲーション世代の変化を検出したときだけ本メソッドを呼ぶ。
    ///
    /// 既定実装は常に [`RenderError::RenderingDisabled`] を返す。`Ok` を返さないのは
    /// 成功を装わないため（REPAIR-3・security.md「偽装・回避機能の禁止」）。ページ指定を
    /// 必要としない実装（テスト用のモック等）は本メソッドを実装せず、既存コードを
    /// 無改修のままコンパイルできる。
    fn load(&self, page: &PageRef) -> Result<PageLoad, RenderError> {
        let _ = page;
        Err(RenderError::RenderingDisabled)
    }

    /// 現在の描画内容のスクリーンショットを取得する（RENDER-1）。
    fn capture_screenshot(&self, options: &ScreenshotOptions) -> Result<Screenshot, RenderError>;

    /// 指定した要素の可視性を判定する（RENDER-1）。
    fn element_visibility(&self, element: &ElementRef) -> Result<ElementVisibility, RenderError>;

    /// 指定した要素の境界ボックスを取得する（RENDER-1）。
    fn bounding_box(&self, element: &ElementRef) -> Result<BoundingBox, RenderError>;

    /// 操作モードでページを読み込む（TASK-124・`AISNAP-16`。設計 §14.1・§14.2）。
    ///
    /// 既定実装は [`RenderError::InteractiveUnavailable`]（成功を装わない。REPAIR-3）。実装は
    /// render crate の `HostRenderer`（TASK-127）。呼び出し元は [`crate::state::AppState::load_interactive`]。
    /// 操作モードのページは [`crate::state::AppState`] の描画ゲートから読み直されない（ホストの状態が失われるため）。
    fn load_interactive(&self, page: &PageRef) -> Result<InteractivePageLoad, RenderError> {
        let _ = page;
        Err(RenderError::InteractiveUnavailable)
    }

    /// 操作モードのページの DOM を取得する（TASK-124・`RENDER-11`・`AISNAP-20`。設計 §14.3）。
    ///
    /// 既定実装は [`RenderError::NotInteractive`]。結果は [`crate::interactive::build_interactive_document`]
    /// で検査してから確定結果へ差し替える。
    fn dom_snapshot(&self) -> Result<HostDomSnapshot, RenderError> {
        Err(RenderError::NotInteractive)
    }

    /// 操作モードのページの要素を操作する（TASK-128・`AISNAP-17`・`RENDER-10`。設計 §14.4）。
    ///
    /// 既定実装は [`RenderError::NotInteractive`]。要素は最新の [`Self::dom_snapshot`] の番号で指し、照合値が
    /// 一致しなければ実装は [`RenderError::Stale`] を返す。時間切れは実装がホストを破棄して
    /// [`RenderError::SessionLost`] にする（`timeout` は返さない）。
    fn act(&self, request: &ActRequest) -> Result<ActOutcome, RenderError> {
        let _ = request;
        Err(RenderError::NotInteractive)
    }

    /// 操作モードのページで条件の成立を待つ（TASK-129・`AISNAP-18`・MS-11。設計 §14.5）。
    ///
    /// 既定実装は [`RenderError::NotInteractive`]。上限時間までに成立しなければ [`RenderError::Timeout`]（ホストは
    /// 保つ）、待機中に文書が変わったら [`RenderError::Stale`]（`load_complete` を除く）。ホストが応答しなければ
    /// 実装がホストを破棄して [`RenderError::SessionLost`] にする。
    fn wait(&self, request: &WaitRequest) -> Result<WaitOutcome, RenderError> {
        let _ = request;
        Err(RenderError::NotInteractive)
    }

    /// 操作モードの今のページの Cookie を取得する（`PROF-7`・TASK-139・MS-11）。照合と保存は
    /// [`crate::state::AppState::save_interactive_login`]。
    ///
    /// 既定実装と、要求に対応しない古いホストは [`RenderError::Unsupported`]。
    fn page_cookies(&self) -> Result<PageCookies, RenderError> {
        Err(RenderError::Unsupported)
    }

    /// 操作モードのページとホストを捨てる（TASK-130 の指摘 S-1・`AISNAP-16`・`AISNAP-20`・MS-11・#1638）。確定結果が操作モードでなくなったときに
    /// [`crate::state::AppState`] の描画ゲートから呼ばれる。既定実装は何もしない（操作モードを持たない実装）。
    fn release_interactive(&self) {}

    /// 描画の大きさ（CSS px）を決める（TASK-133・`RENDER-8`・MS-12。cdp の `Emulation.setDeviceMetricsOverride` から
    /// 呼ばれる）。値を覚えるだけで I/O はせず、次の描画から効く。一度描画した後に変わったら、実装は次の描画で
    /// ホストを起動し直す。操作モードのページがある間に違う大きさで操作すると [`RenderError::ViewportMismatch`]。
    /// 範囲外は [`RenderError::InvalidParams`]。既定実装は [`RenderError::RenderingDisabled`]（成功を装わない）。
    fn set_viewport(&self, width: u32, height: u32) -> Result<(), RenderError> {
        let _ = (width, height);
        Err(RenderError::RenderingDisabled)
    }

    /// [`Self::set_viewport`] を受けられるか（cdp が、引数を見る前に描画層の無効〔`-32601`〕を判定するため）。
    /// 既定実装は `false`。
    fn supports_viewport(&self) -> bool {
        false
    }

    /// 次の描画の大きさ（CSS px の幅・高さ。[`Self::set_viewport`] の値か実装の既定）。`clip` の照合と、写しを測る大きさ・
    /// 要素が表示範囲に収まるかの判定に読む（TASK-135・`CDP-8`・`RENDER-8`）。受理した大きさを API の応答へ写す用途には
    /// 使わない（`SEC-2`）。
    /// 既定実装は `None`（大きさを持たない）。
    fn viewport(&self) -> Option<(u32, u32)> {
        None
    }

    /// 本体の確定文書の写しを、スクリプトを走らせずに描いて撮る（TASK-135・`CDP-8`・#1625。設計
    /// `docs/design/cdp-screenshot-frozen-render.md`「撮る流れ」の 5〜9）。
    ///
    /// 実装は写しを描かせた後、描画層が実際に作った DOM の並びを `check` に渡し、`check` が `Ok` のときだけ撮る。
    /// `check` が `Err` ならそのエラーを返し、撮らない。描画層で文書が変わった・読んだ文書と違う文書を撮りかけたら
    /// [`RenderError::Stale`]（画像なし）。失敗のとき、スクリプトが動く撮影（[`Self::capture_screenshot`]）へ落とさない。
    /// 成否に関わらず、それまで読み込んでいたページは失われる（呼び出し元は読み込み済みの世代を無効にする）。
    /// 写しの検査と木の比較（`check` の中身）は呼び出し元（[`crate::state::AppState`] の撮影の口。#1625 の PR 4）が持つ。
    ///
    /// 既定実装は [`RenderError::Unsupported`]（写しを描けない描画層。成功を装わない。REPAIR-3）。
    fn capture_frozen_screenshot(
        &self,
        capture: &FrozenCapture,
        check: &mut dyn FnMut(&FrozenDom) -> Result<(), RenderError>,
    ) -> Result<Screenshot, RenderError> {
        let _ = (capture, check);
        Err(RenderError::Unsupported)
    }

    /// 本体の確定文書の写しを、スクリプトを走らせずに描いて、全要素の位置・大きさと見た目の値を測る（TASK-135・`CDP-8`・
    /// #1790。設計 `docs/design/cdp-element-screenshot.md`「測る口」）。
    ///
    /// `check`・失敗・読み込み済みのページの扱いは [`Self::capture_frozen_screenshot`] と同じ。
    /// `capture.area` は [`FrozenArea::Viewport`] だけを受け、ほかは [`RenderError::InvalidParams`]。
    /// 既定実装は [`RenderError::Unsupported`]（成功を装わない。REPAIR-3）。
    fn measure_frozen(
        &self,
        capture: &FrozenCapture,
        check: &mut dyn FnMut(&FrozenDom) -> Result<(), RenderError>,
    ) -> Result<FrozenLayout, RenderError> {
        let _ = (capture, check);
        Err(RenderError::Unsupported)
    }
}

/// 写しの撮影で撮る範囲（TASK-135・`CDP-8`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrozenArea {
    /// 表示範囲。
    Viewport,
    /// ページ全体。
    FullPage,
    /// 表示範囲の左上からの位置と大きさ（CSS px）。画像をこの大きさにするため、呼び出し元は、大きさが 1 以上で
    /// 表示範囲に収まる値だけを渡す（はみ出しは描画層が切る）。
    Clip {
        /// 左端。
        x: u32,
        /// 上端。
        y: u32,
        /// 幅。
        width: u32,
        /// 高さ。
        height: u32,
    },
}

impl FrozenArea {
    /// 文書の座標の範囲を、写しを `scroll` へ動かした表示範囲の座標に直す（`CDP-8`・#1874）。はみ出すなら `None`。
    pub(crate) fn in_viewport(self, scroll: [u32; 2], viewport: (u32, u32)) -> Option<Self> {
        let Self::Clip {
            x,
            y,
            width,
            height,
        } = self
        else {
            return Some(self);
        };
        let (x, y) = (x.checked_sub(scroll[0])?, y.checked_sub(scroll[1])?);
        if x.checked_add(width)? > viewport.0 || y.checked_add(height)? > viewport.1 {
            return None;
        }
        // 表示範囲そのものは `clip` なしで撮る（`screenshot.clip` の無い旧ホストでも撮れる）。
        Some(if (width, height) == viewport {
            Self::Viewport
        } else {
            Self::Clip {
                x,
                y,
                width,
                height,
            }
        })
    }
}

/// [`Renderer::capture_frozen_screenshot`] の要求（TASK-135・`CDP-8`）。`html` は本体の確定文書の写し（UTF-8）で、
/// 大きさの上限（8 MiB。`RENDER-11`）は描画実装が送る前に検証する。`Debug` に HTML を出さない（ページの内容をログへ出さない）。
#[non_exhaustive]
#[derive(Clone, PartialEq, Eq)]
pub struct FrozenCapture {
    /// 写しの URL（描画層はこの URL で読み込み、主フレームの文書を写しに差し替える）。
    pub url: String,
    /// 写しの HTML。
    pub html: String,
    /// 撮る範囲。
    pub area: FrozenArea,
    /// 呼び出し元が照合に使った大きさ（CSS px の幅・高さ）。`Some` なら、描画実装は撮影に使う大きさを同じロックの中で
    /// 確定してから比べ、違えば [`RenderError::ViewportMismatch`] で撮らない（cdp の `clip` の照合と撮影の間に、別の接続の
    /// `Emulation.setDeviceMetricsOverride` が大きさを変えた場合。TASK-135・`CDP-8`・`RENDER-8`）。`None` は比べない。
    pub viewport: Option<(u32, u32)>,
    /// 写しがどのブラウザコンテキストのものか（`None` は既定）。描画実装は、これが前の描画と違えば
    /// ホストを起動し直す（`PROF-7`・TASK-116・MS-3）。
    pub context: Option<String>,
    /// 写しを動かしてから撮る・測る位置（CSS px。`CDP-8`・#1874）。実際の位置が違えば、描画実装は撮らずに
    /// [`RenderError::Stale`]、測定は実際の位置を [`FrozenLayout::with_scroll`] で返す。[`FrozenArea::FullPage`] では 0。
    pub scroll: [u32; 2],
}

impl FrozenCapture {
    /// [`FrozenCapture`] を構築する（TASK-135）。大きさは比べない（[`Self::with_viewport`] で足す）。
    pub fn new(url: impl Into<String>, html: impl Into<String>, area: FrozenArea) -> Self {
        Self {
            url: url.into(),
            html: html.into(),
            area,
            viewport: None,
            context: None,
            scroll: [0, 0],
        }
    }

    /// 撮影に使う大きさが `viewport` と同じときだけ撮らせる（[`Self::viewport`]）。
    #[must_use]
    pub fn with_viewport(mut self, viewport: Option<(u32, u32)>) -> Self {
        self.viewport = viewport;
        self
    }

    /// 写しのブラウザコンテキストを渡す（[`Self::context`]）。
    #[must_use]
    pub fn with_context(mut self, context: Option<String>) -> Self {
        self.context = context;
        self
    }

    /// 写しを動かす位置を渡す（[`Self::scroll`]）。
    #[must_use]
    pub fn with_scroll(mut self, scroll: [u32; 2]) -> Self {
        self.scroll = scroll;
        self
    }
}

impl std::fmt::Debug for FrozenCapture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrozenCapture")
            .field("url", &self.url)
            .field("html_bytes", &self.html.len())
            .field("area", &self.area)
            .field("viewport", &self.viewport)
            .field("context", &self.context)
            .field("scroll", &self.scroll)
            .finish()
    }
}

/// 描画層が写しから作った DOM の要素 1 つ（TASK-135・`CDP-8`。ホストの `inspect_dom` の 1 件）。
/// `Debug` は属性の値を出さない（ページの内容をログへ出さない）。
#[non_exhaustive]
#[derive(Clone, PartialEq, Eq)]
pub struct FrozenElement {
    /// 名前空間 URI（無ければ `None`）。
    pub namespace: Option<String>,
    /// localName。
    pub local_name: String,
    /// 属性の `(名前, 値)` を文書の順に並べたもの。
    pub attrs: Vec<(String, String)>,
}

impl FrozenElement {
    /// [`FrozenElement`] を構築する（TASK-135）。
    pub fn new(
        namespace: Option<String>,
        local_name: impl Into<String>,
        attrs: Vec<(String, String)>,
    ) -> Self {
        Self {
            namespace,
            local_name: local_name.into(),
            attrs,
        }
    }
}

/// 描画層が写しから作った DOM（TASK-135・`CDP-8`。設計「撮る流れ」の 6）。[`Renderer::capture_frozen_screenshot`] の
/// `check` に渡る。`elements` は主フレームの文書の要素の前順（`template` の中身・shadow root の中身を含まない）。
/// `Debug` は要素の数だけを出す。
#[non_exhaustive]
#[derive(Clone, PartialEq, Eq)]
pub struct FrozenDom {
    /// 要素の並び。
    pub elements: Vec<FrozenElement>,
    /// 別の文書（iframe など）の数。
    pub frames: u64,
    /// 描画層から見える shadow root の数（closed は数えられない）。
    pub shadow_roots: u64,
}

impl std::fmt::Debug for FrozenElement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrozenElement")
            .field("namespace", &self.namespace)
            .field("local_name", &self.local_name)
            .field("attrs", &self.attrs.len())
            .finish()
    }
}

impl std::fmt::Debug for FrozenDom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrozenDom")
            .field("elements", &self.elements.len())
            .field("frames", &self.frames)
            .field("shadow_roots", &self.shadow_roots)
            .finish()
    }
}

impl FrozenDom {
    /// [`FrozenDom`] を構築する（TASK-135）。
    pub fn new(elements: Vec<FrozenElement>, frames: u64, shadow_roots: u64) -> Self {
        Self {
            elements,
            frames,
            shadow_roots,
        }
    }
}

/// 写しの要素の見た目の値（`CDP-8`・#1790。ホストの `measure_frozen` の `styles` の 1 件）。
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq)]
pub struct FrozenStyle {
    /// `display` の計算値（キーワードで表せない値は `None`。ほかの 2 つも同じ）。
    pub display: Option<String>,
    /// `visibility` の計算値。
    pub visibility: Option<String>,
    /// `cursor` の計算値。
    pub cursor: Option<String>,
    /// margin・border・padding の順に、それぞれ上・右・下・左の幅（CSS px）。描かれない要素・平行移動以外の変形が
    /// 指定された要素とその子孫・幅が px で決まらない要素は `None`。
    pub edges: Option<[f64; 12]>,
}

impl FrozenStyle {
    /// [`FrozenStyle`] を構築する。
    pub fn new(
        display: Option<String>,
        visibility: Option<String>,
        cursor: Option<String>,
        edges: Option<[f64; 12]>,
    ) -> Self {
        Self {
            display,
            visibility,
            cursor,
            edges,
        }
    }
}

/// 描画の画面の大きさの既定（CSS px の幅・高さ。`RENDER-8`。ホストの既定と同じ）。
pub const DEFAULT_VIEWPORT: (u32, u32) = (1280, 800);

/// 写しの全要素の位置・大きさと見た目の値（`CDP-8`・#1790。[`Renderer::measure_frozen`] の結果）。
/// `Debug` は要素の数だけを出す（ページの内容をログへ出さない）。
#[derive(Clone, PartialEq)]
pub struct FrozenLayout {
    elements: Vec<FrozenElement>,
    styles: Vec<FrozenStyle>,
    boxes: Vec<(usize, Option<BoundingBox>)>,
    viewport: (u32, u32),
    scroll: [f64; 2],
    document_size: Option<[f64; 2]>,
}

impl FrozenLayout {
    /// [`FrozenLayout`] を構築する。`boxes` は `elements` と同じ順の（`styles` の添字, 矩形）。
    /// 件数と添字は呼び出し元（描画実装）が検証する。
    pub fn new(
        elements: Vec<FrozenElement>,
        styles: Vec<FrozenStyle>,
        boxes: Vec<(usize, Option<BoundingBox>)>,
    ) -> Self {
        Self {
            elements,
            styles,
            boxes,
            viewport: (0, 0),
            scroll: [0.0; 2],
            document_size: None,
        }
    }

    /// 測ったときの写しの実際の位置を持たせる（既定は 0。`CDP-8`・#1874）。0 以上の有限の数であることは呼び出し元が検証する。
    #[must_use]
    pub fn with_scroll(mut self, scroll: [f64; 2]) -> Self {
        self.scroll = scroll;
        self
    }

    /// 写しの `documentElement` の `scrollWidth`・`scrollHeight` を持たせる（既定は `None`。#1839）。
    /// 描画実装が測った値だけを渡す（作った値・代わりの値で埋めない。`SEC-2`）。0 以上の有限の数であることは呼び出し元が検証する。
    #[must_use]
    pub fn with_document_size(mut self, size: Option<[f64; 2]>) -> Self {
        self.document_size = size;
        self
    }

    /// 写しの `documentElement` の `scrollWidth`・`scrollHeight`。測れていなければ `None`。
    pub(crate) fn document_size(&self) -> Option<[f64; 2]> {
        self.document_size
    }

    /// 測ったときの画面の大きさを持たせる（[`Self::in_viewport`] が使う）。
    pub(crate) fn at_viewport(mut self, viewport: (u32, u32)) -> Self {
        self.viewport = viewport;
        self
    }

    /// 要素の並び（[`FrozenDom::elements`] と同じ順）。
    pub fn elements(&self) -> &[FrozenElement] {
        &self.elements
    }

    /// `index` 番目の要素の見た目の値。
    pub fn style(&self, index: usize) -> Option<&FrozenStyle> {
        self.styles.get(self.boxes.get(index)?.0)
    }

    /// `index` 番目の要素の矩形（表示範囲の左上から。CSS px）。描かれない要素は `None`。
    pub fn rect(&self, index: usize) -> Option<BoundingBox> {
        self.boxes.get(index)?.1
    }

    /// `index` 番目の要素が、測ったときの表示範囲に完全に収まるか。描かれない要素は `None`。
    pub fn in_viewport(&self, index: usize) -> Option<bool> {
        let r = self.rect(index)?;
        let (width, height) = self.viewport;
        Some(
            r.x >= 0.0
                && r.y >= 0.0
                && r.x + r.width <= f64::from(width)
                && r.y + r.height <= f64::from(height),
        )
    }

    /// 測ったときの写しの位置。小数なら `None`（`clip` が整数で、別の範囲になるため覚えない）。
    pub(crate) fn scroll(&self) -> Option<[u32; 2]> {
        let at = self.scroll.map(|n| n as u32);
        (at.map(f64::from) == self.scroll).then_some(at)
    }

    /// 画面の大きさ `viewport`・写しの位置 `scroll` で測った値か。
    pub(crate) fn measured_at(&self, viewport: (u32, u32), scroll: [u32; 2]) -> bool {
        self.viewport == viewport && self.scroll() == Some(scroll)
    }

    /// `index` 番目の要素を画面の中央へ出す写しの位置。収まっている・画面より大きい・描かれない・もうその位置にある
    /// 要素は `None`（動かさない）。
    pub(crate) fn centering(&self, index: usize) -> Option<[u32; 2]> {
        let r = self.rect(index)?;
        let (width, height) = (f64::from(self.viewport.0), f64::from(self.viewport.1));
        if self.in_viewport(index)? || r.width > width || r.height > height {
            return None;
        }
        // 負の値は 0 になる（`as` は範囲の端に丸める）。
        let to = [
            (self.scroll[0] + r.x + (r.width - width) / 2.0).round() as u32,
            (self.scroll[1] + r.y + (r.height - height) / 2.0).round() as u32,
        ];
        (Some(to) != self.scroll()).then_some(to)
    }
}

impl std::fmt::Debug for FrozenLayout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrozenLayout")
            .field("elements", &self.elements.len())
            .finish_non_exhaustive()
    }
}

/// 待機の上限時間の最大（ミリ秒。ホストの `wait_timeout_max_ms` と同じ。`AISNAP-18`・TASK-129・MS-11）。
pub const MAX_WAIT_TIMEOUT_MS: u32 = 60_000;

/// 待機の条件（`AISNAP-18`・TASK-129・MS-11。設計 §14.5）。
///
/// スタブ: 型はいまは `load_complete` だけで、ai はまだ受け付けず、ホストは `wait` を実装しない（入口だけ）。
/// セレクタ・テキストの条件（`AISNAP-18`（TASK-129・MS-11））はこの型に足さない。ai が `dom_snapshot` を取り直し、伏せた写しに対して
/// 判定する（条件の文字列をホスト・ページへ渡さない。ページの JS で評価すると、ページが判定を差し替えて伏せる対象の値や条件の文字列に
/// 触れうるため。#1652。どちらも ai の `wait` に入れた）。
/// `load_complete` は入れない（#1653。理由と型を残す理由は設計 §14.5）。`ref` での待機は後続。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum WaitCondition {
    /// 読み込みが終わる（待機中の文書の入れ替わりを失敗にしない）。
    LoadComplete,
}

/// 待機の要求（`AISNAP-18`・TASK-129・MS-11）。ページ識別子は確定結果の文書のもの（ホストは文書番号を下限として受ける）。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct WaitRequest {
    page: InteractivePageId,
    condition: WaitCondition,
    timeout_ms: u32,
}

impl WaitRequest {
    /// 作る。上限時間は 1〜[`MAX_WAIT_TIMEOUT_MS`]（外れれば [`RenderError::InvalidParams`]）。
    pub fn new(
        page: InteractivePageId,
        condition: WaitCondition,
        timeout_ms: u32,
    ) -> Result<Self, RenderError> {
        if timeout_ms == 0 || timeout_ms > MAX_WAIT_TIMEOUT_MS {
            return Err(RenderError::InvalidParams);
        }
        Ok(Self {
            page,
            condition,
            timeout_ms,
        })
    }
    /// 待機を始める文書のページ識別子。
    pub fn page(&self) -> &InteractivePageId {
        &self.page
    }
    /// 条件。
    pub fn condition(&self) -> &WaitCondition {
        &self.condition
    }
    /// 上限時間（ミリ秒）。
    pub fn timeout_ms(&self) -> u32 {
        self.timeout_ms
    }
}

/// 待機の結果（条件が成立した時点のページ識別子）。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct WaitOutcome {
    page: InteractivePageId,
}

impl WaitOutcome {
    /// 作る（`HostRenderer` が成功結果を作る経路）。
    pub fn new(page: InteractivePageId) -> Self {
        Self { page }
    }
    /// 成立した時点のページ識別子。
    pub fn page(&self) -> &InteractivePageId {
        &self.page
    }
}

/// `fill` の文字列の上限（バイト。ホストの `fill_text_bytes` と同じ。設計 §14.6）。
pub const MAX_FILL_TEXT_BYTES: usize = 8192;

/// 照合値（`id`・`name`・`type`）の上限（バイト）。超える値は送らない（送ったものだけを照合する。設計 §14.4）。
pub const MAX_EXPECT_VALUE_BYTES: usize = 256;

/// 照合値の要素名の上限（バイト。ホストの照合値 `tag` の上限と同じ。設計 §14.4）。
pub const MAX_ACT_TAG_BYTES: usize = 64;

/// `select` の値の件数の上限（ホストの `select` の `values` と同じ。設計 §14.6・`AISNAP-17`・TASK-128・MS-11・#1632）。
pub const MAX_SELECT_VALUES: usize = 32;

/// `select` の値 1 件の上限（バイト。ホストと同じ。設計 §14.6・`AISNAP-17`・TASK-128・MS-11・#1632）。
pub const MAX_SELECT_VALUE_BYTES: usize = 512;

/// `press` のキーの上限（バイト。ホストと同じ。キーの一覧はホストが検査する。設計 §14.4・`AISNAP-17`・TASK-128・
/// MS-11・#1632）。
pub const MAX_PRESS_KEY_BYTES: usize = 32;

/// 操作の種類（`AISNAP-17`・TASK-128・MS-11。`click`・`fill`・`select`・`press`）。`Debug` は入力文字列を出さない。
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ActAction {
    /// クリック。
    Click,
    /// 文字の入力。`sensitive` は本体が伏せる対象に加える印（ホストへもそのまま渡す）。
    Fill {
        /// 入力する文字列（[`MAX_FILL_TEXT_BYTES`] 以下）。
        text: String,
        /// 伏せる対象として扱うか。
        sensitive: bool,
    },
    /// `select` の選択肢を選ぶ（`option` の `value`。1〜[`MAX_SELECT_VALUES`] 件・各
    /// [`MAX_SELECT_VALUE_BYTES`] 以下）。単一選択に 2 件以上を渡すとホストが `invalid_params` で断る。
    Select {
        /// 選ぶ値。
        values: Vec<String>,
    },
    /// キーの押下（1〜[`MAX_PRESS_KEY_BYTES`] バイト。キー名か 1 文字かはホストが検査する）。
    Press {
        /// キー。
        key: String,
    },
}

impl ActAction {
    /// 上限を満たすか（[`ActRequest::new`] が使う。`AISNAP-17`・TASK-128・MS-11）。
    pub fn within_limits(&self) -> bool {
        match self {
            Self::Click => true,
            Self::Fill { text, .. } => text.len() <= MAX_FILL_TEXT_BYTES,
            Self::Select { values } => {
                (1..=MAX_SELECT_VALUES).contains(&values.len())
                    && values.iter().all(|v| v.len() <= MAX_SELECT_VALUE_BYTES)
            }
            Self::Press { key } => (1..=MAX_PRESS_KEY_BYTES).contains(&key.len()),
        }
    }
}

impl std::fmt::Debug for ActAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Click => f.write_str("Click"),
            Self::Fill { text, sensitive } => f
                .debug_struct("Fill")
                .field("text_len", &text.len())
                .field("sensitive", sensitive)
                .finish(),
            Self::Select { values } => f
                .debug_struct("Select")
                .field("values_len", &values.len())
                .finish(),
            Self::Press { .. } => f.write_str("Press"),
        }
    }
}

/// 操作の要求（`AISNAP-17`。設計 §14.4）。照合値は本体の写しの要素から作る。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ActRequest {
    page: InteractivePageId,
    snapshot: String,
    node: u32,
    tag: String,
    id: Option<String>,
    name: Option<String>,
    type_: Option<String>,
    action: ActAction,
}

impl ActRequest {
    /// 作る。操作が上限（[`ActAction::within_limits`]）を外れれば [`RenderError::InvalidParams`]。
    /// `tag` は写しのローカル名をそのまま渡す（ホストは `localName` と厳密に比べるため、SVG の
    /// `foreignObject` のような大小混じりを変えない）。空か [`MAX_ACT_TAG_BYTES`] を超える要素は照合値を
    /// 作れないため [`RenderError::NotActionable`]。`id`・`name`・`type` は [`MAX_EXPECT_VALUE_BYTES`] を
    /// 超えれば送らない。
    pub fn new(
        page: InteractivePageId,
        snapshot: &str,
        node: u32,
        tag: &str,
        attrs: [Option<&str>; 3],
        action: ActAction,
    ) -> Result<Self, RenderError> {
        if tag.is_empty() || tag.len() > MAX_ACT_TAG_BYTES {
            return Err(RenderError::NotActionable);
        }
        if !action.within_limits() {
            return Err(RenderError::InvalidParams);
        }
        let keep = |v: Option<&str>| {
            v.filter(|v| v.len() <= MAX_EXPECT_VALUE_BYTES)
                .map(str::to_owned)
        };
        let [id, name, type_] = attrs;
        Ok(Self {
            page,
            snapshot: snapshot.to_owned(),
            node,
            tag: tag.to_owned(),
            id: keep(id),
            name: keep(name),
            type_: keep(type_),
            action,
        })
    }
    /// 取得時のページ識別子。
    pub fn page(&self) -> &InteractivePageId {
        &self.page
    }
    /// 取得の識別子。
    pub fn snapshot(&self) -> &str {
        &self.snapshot
    }
    /// ホストの番号。
    pub fn node(&self) -> u32 {
        self.node
    }
    /// 照合値の `tag`。
    pub fn tag(&self) -> &str {
        &self.tag
    }
    /// 照合値の `id`（送るものだけ）。
    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }
    /// 照合値の `name`（送るものだけ）。
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }
    /// 照合値の `type`（送るものだけ）。
    pub fn type_attr(&self) -> Option<&str> {
        self.type_.as_deref()
    }
    /// 操作。
    pub fn action(&self) -> &ActAction {
        &self.action
    }
}

/// 操作の結果（`AISNAP-17`）。`navigated` は最善努力（設計 §14.4）。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ActOutcome {
    page: InteractivePageId,
    navigated: bool,
}

impl ActOutcome {
    /// 作る（`HostRenderer` が成功結果を作る経路）。
    pub fn new(page: InteractivePageId, navigated: bool) -> Self {
        Self { page, navigated }
    }
    /// 操作の後のページ識別子。
    pub fn page(&self) -> &InteractivePageId {
        &self.page
    }
    /// 操作で遷移が始まったか（最善努力）。
    pub fn navigated(&self) -> bool {
        self.navigated
    }
}

/// 操作モードの読み込み結果（最終 URL とページ識別子。TASK-124）。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct InteractivePageLoad {
    load: PageLoad,
    page: InteractivePageId,
}

impl InteractivePageLoad {
    /// 作る（`HostRenderer` が成功結果を作る経路）。
    pub fn new(load: PageLoad, page: InteractivePageId) -> Self {
        Self { load, page }
    }
    /// 読み込みの結果。
    pub fn load(&self) -> &PageLoad {
        &self.load
    }
    /// ページ識別子。
    pub fn page(&self) -> &InteractivePageId {
        &self.page
    }
}

/// レンダリング層が無効（feature `rendering` 無効時、または `fandhe-browser-render`
/// 側の実装がまだ結線されていない状態）であることを表す既定の [`Renderer`] 実装
/// （RENDER-1・TASK-33（33.3）・MS-1）。
///
/// スタブ（常に [`RenderError::RenderingDisabled`] を返し、成功を装わない。REPAIR-3）。
///
/// `cdp`・`ai` は、`rendering` feature を有効化した `fandhe-browser-cli` が
/// 具象実装（`fandhe-browser-render` 側。TASK-33 本体・別 issue）を注入しない限り、
/// この既定実装を介してのみ描画機能へアクセスする（`AppState` への格納は
/// [`crate::state::AppState`] で実装済み。具象実装の注入は TASK-38。現状 cli は `with_disabled_renderer` を使う）。すべてのメソッドは入力によらず常に
/// [`RenderError::RenderingDisabled`] を返し、`Ok` を返すことは決してない。
/// 未実装の機能で「成功を一律に返す」フォールバックは検出回避として作用しうるため
/// 明示的にエラーを返す（security.md「偽装・回避機能の禁止」・REPAIR-3）。
/// cdp/ai はこのエラーを呼び出し元（CDP クライアント等）へそのまま伝播させる想定とする。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DisabledRenderer;

impl DisabledRenderer {
    /// [`DisabledRenderer`] を構築する（RENDER-1）。本モジュールの他の型と
    /// 構築経路を揃えるためのコンストラクタ（`Default::default()` と同値）。
    pub fn new() -> Self {
        Self
    }
}

impl Renderer for DisabledRenderer {
    fn load(&self, _page: &PageRef) -> Result<PageLoad, RenderError> {
        Err(RenderError::RenderingDisabled)
    }

    fn capture_screenshot(&self, _options: &ScreenshotOptions) -> Result<Screenshot, RenderError> {
        Err(RenderError::RenderingDisabled)
    }

    fn element_visibility(&self, _element: &ElementRef) -> Result<ElementVisibility, RenderError> {
        Err(RenderError::RenderingDisabled)
    }

    fn bounding_box(&self, _element: &ElementRef) -> Result<BoundingBox, RenderError> {
        Err(RenderError::RenderingDisabled)
    }

    // 操作モードも描画層が無効であることを返す（`AISNAP-21` の `rendering_disabled`）。
    fn load_interactive(&self, _page: &PageRef) -> Result<InteractivePageLoad, RenderError> {
        Err(RenderError::RenderingDisabled)
    }

    fn dom_snapshot(&self) -> Result<HostDomSnapshot, RenderError> {
        Err(RenderError::RenderingDisabled)
    }

    fn capture_frozen_screenshot(
        &self,
        _capture: &FrozenCapture,
        _check: &mut dyn FnMut(&FrozenDom) -> Result<(), RenderError>,
    ) -> Result<Screenshot, RenderError> {
        Err(RenderError::RenderingDisabled)
    }

    fn measure_frozen(
        &self,
        _capture: &FrozenCapture,
        _check: &mut dyn FnMut(&FrozenDom) -> Result<(), RenderError>,
    ) -> Result<FrozenLayout, RenderError> {
        Err(RenderError::RenderingDisabled)
    }
}

/// 描画対象ページの参照（RENDER-1・RENDER-3・TASK-38）。
///
/// v1 は URL だけを運ぶ（`servo-host-design.md` §3.4）。core は値を運ぶだけで検証しない。
/// scheme（`http` / `https` のみ）・userinfo・プライベート IP の検証と `about:blank` の扱いは
/// IPC クライアント側（`fandhe-browser-render`。設計 §2.5・#235）の責務。UA・ヘッダ等の
/// 識別面を変えるパラメータは持たない（SEC-2）。将来のフィールド追加に備え
/// `#[non_exhaustive]` とし、フィールドは非公開とする（REPAIR-4）。
#[non_exhaustive]
#[derive(Clone, PartialEq, Eq)]
pub struct PageRef {
    url: String,
}

impl PageRef {
    /// URL から [`PageRef`] を構築する（RENDER-1・RENDER-3・TASK-38）。
    pub fn new(url: impl Into<String>) -> Self {
        Self { url: url.into() }
    }

    /// URL を返す。
    pub fn url(&self) -> &str {
        &self.url
    }
}

impl std::fmt::Debug for PageRef {
    /// URL のクエリ等にトークンが入りうるため、長さだけを出力する（OWASP A02）。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageRef")
            .field("url_len", &self.url.len())
            .finish_non_exhaustive()
    }
}

/// [`Renderer::load`] の成功結果（RENDER-1・RENDER-3・TASK-38）。
///
/// 真偽値や `()` で済ませず構造体にする（REPAIR-4）。v1 は最終 URL だけを持つ。
/// 将来仕様: プロトコルの `load -> final_url, status`（設計 §2.2）に合わせて HTTP
/// ステータス等を追加する（未実装。REPAIR-3）。
#[non_exhaustive]
#[derive(Clone, PartialEq, Eq)]
pub struct PageLoad {
    final_url: String,
}

impl PageLoad {
    /// 最終 URL から [`PageLoad`] を構築する。`HostRenderer`（#235）が成功結果を作る経路。
    pub fn new(final_url: impl Into<String>) -> Self {
        Self {
            final_url: final_url.into(),
        }
    }

    /// リダイレクト後の最終 URL を返す。
    pub fn final_url(&self) -> &str {
        &self.final_url
    }
}

impl std::fmt::Debug for PageLoad {
    /// URL にトークンが入りうるため、長さだけを出力する（OWASP A02）。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageLoad")
            .field("final_url_len", &self.final_url.len())
            .finish_non_exhaustive()
    }
}

/// スクリーンショット取得時のオプション（RENDER-1）。
///
/// 将来的にクリップ領域・スケールなどのフィールドを追加できるよう、フィールド追加のみで
/// 済むようにするため `#[non_exhaustive]` を付与する。
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ScreenshotOptions {
    /// ビューポート外を含むページ全体を取得するかどうか。
    pub full_page: bool,
    /// 撮る要素の CSS セレクタ（最初の一致。`RENDER-9`・TASK-134・#1624）。`None` は表示範囲かページ全体。
    /// untrusted の値で、長さ（1〜1024 バイト）は描画実装が送る前に検証する。`full_page` との同時指定は
    /// 描画実装が [`RenderError::InvalidParams`] で断る（どちらかを黙って選ばない）。
    pub selector: Option<String>,
    /// 撮る範囲 `[x, y, 幅, 高さ]`（文書の左上からの CSS px。`RENDER-9`・TASK-134）。`None` は範囲を切らない。
    /// 全ページの画像の中だけ撮り、ページの外・上限超えは描画実装が断る。`full_page`・`selector` との同時指定は
    /// [`RenderError::InvalidParams`]。ai・mcp の撮影は設定しない（#1951）。
    pub clip: Option<[u32; 4]>,
}

impl ScreenshotOptions {
    /// 既定値（ビューポートのみを取得）で [`ScreenshotOptions`] を構築する（RENDER-1）。
    ///
    /// フィールドは `pub` のため `Self::default()` に対する代入でも構築できるが、
    /// [`Screenshot::new`] 等の他のコンストラクタと入力・出力双方で構築経路を揃え、
    /// 将来フィールドを追加する際にビルダー的な `with_*` メソッドを増やすだけで
    /// 済むようにするため、明示的なコンストラクタを提供する。
    pub fn new() -> Self {
        Self::default()
    }

    /// ページ全体を取得するかどうかを指定する（RENDER-1）。
    ///
    /// `cdp`・`ai` 等の外部 crate からページ全体のスクリーンショットを要求できるように
    /// する経路（`ScreenshotOptions::new().with_full_page(true)`）。
    pub fn with_full_page(mut self, full_page: bool) -> Self {
        self.full_page = full_page;
        self
    }

    /// 最初の一致要素だけを撮るよう指定する（`RENDER-9`・TASK-134）。cli の `screenshot --selector` から使う。
    pub fn with_selector(mut self, selector: impl Into<String>) -> Self {
        self.selector = Some(selector.into());
        self
    }

    /// 範囲 `[x, y, 幅, 高さ]` だけを撮るよう指定する（`RENDER-9`・TASK-134）。cli の `screenshot --clip` から使う。
    pub fn with_clip(mut self, clip: [u32; 4]) -> Self {
        self.clip = Some(clip);
        self
    }
}

/// 取得したスクリーンショットの画像形式（RENDER-1）。
///
/// 将来的な形式追加に備え `#[non_exhaustive]` を付与する。
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    /// PNG 形式。
    Png,
}

/// スクリーンショット取得結果（RENDER-1）。
///
/// `data` は画像バイト列。本モジュールはトレイト定義のみを提供するため実データ生成は行わず、
/// サイズ上限の検証は実装側（`fandhe-browser-render` 等。TASK-33 本体）の責務とする
/// （coding-rust.md「長さ・件数を上限検証してからアロケーションに使う」）。
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq)]
pub struct Screenshot {
    /// 画像形式。
    pub format: ImageFormat,
    /// 画像の幅（ピクセル）。
    pub width: u32,
    /// 画像の高さ（ピクセル）。
    pub height: u32,
    /// 画像バイト列。
    pub data: Vec<u8>,
}

impl Screenshot {
    /// [`Screenshot`] を構築する（RENDER-1）。
    ///
    /// `#[non_exhaustive]` により定義元 crate の外から構造体リテラルで生成できないため、
    /// `fandhe-browser-render`（TASK-33 本体）が `Renderer::capture_screenshot` の成功結果を
    /// 構築するための唯一の経路として提供する。将来のフィールド追加時も本コンストラクタへの
    /// 引数追加のみで済むよう、フィールドを直接公開しない設計を維持する。
    pub fn new(format: ImageFormat, width: u32, height: u32, data: Vec<u8>) -> Self {
        Self {
            format,
            width,
            height,
            data,
        }
    }
}

/// 描画対象の要素を指す暫定的な参照型（RENDER-1）。
///
/// 簡易実装: DOM（[`dom::NodeId`](crate::dom::NodeId)）は `TASK-24`（24.5）で実装済みだが、
/// render 側と統合するまで本 variant は暫定的に `Selector` のみを持つ。統合先の
/// TASK は未定（対応 TASK・MS 未定・spec 側で未割当）であり、`RENDER-1` の本実装
/// （`TASK-38`、`MS-4`）で見直す想定である（REPAIR-3: 実装済みを装わない）。
///
/// `Selector` は CSS セレクタ等、cdp・ai からの外部入力をそのまま保持しうる。本モジュールは
/// 型定義のみを提供し検証・評価ロジックを持たないため、セレクタの検証は将来の実装
/// （render 側・DOM 統合時）の責務となる（OWASP A03: インジェクション対策は呼び出し先で行う）。
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElementRef {
    /// CSS セレクタによる暫定的な要素参照。
    Selector(String),
}

/// 要素の可視性判定結果（RENDER-1）。
///
/// 真偽値のみで済ませず、将来「非表示の理由」等のフィールドを拡張できるよう構造体にする
/// （coding-rust.md「公開 API」・REPAIR-4）。
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ElementVisibility {
    /// 要素が可視かどうか。
    pub visible: bool,
}

impl ElementVisibility {
    /// [`ElementVisibility`] を構築する（RENDER-1）。
    ///
    /// `#[non_exhaustive]` のため定義元 crate の外から構造体リテラルで生成できず、
    /// `fandhe-browser-render`（TASK-33 本体）が `Renderer::element_visibility` の成功結果を
    /// 構築するための唯一の経路として提供する。
    pub fn new(visible: bool) -> Self {
        Self { visible }
    }
}

/// 要素の境界ボックス（RENDER-1）。
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BoundingBox {
    /// 左上 X 座標。
    pub x: f64,
    /// 左上 Y 座標。
    pub y: f64,
    /// 幅。
    pub width: f64,
    /// 高さ。
    pub height: f64,
}

impl BoundingBox {
    /// [`BoundingBox`] を構築する（RENDER-1）。
    ///
    /// `#[non_exhaustive]` のため定義元 crate の外から構造体リテラルで生成できず、
    /// `fandhe-browser-render`（TASK-33 本体）が `Renderer::bounding_box` の成功結果を
    /// 構築するための唯一の経路として提供する。
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

/// 操作モードの今のページの Cookie（`PROF-7`・TASK-139・MS-11）。ホストの応答なので、使う前に照合と検査をする。
#[derive(Clone)]
#[non_exhaustive]
pub struct PageCookies {
    /// Cookie を取得したページ。
    pub page: InteractivePageId,
    /// 取得に使った URL。
    pub url: String,
    /// `Set-Cookie` の形の値。秘密情報。
    pub cookies: Vec<String>,
}

impl PageCookies {
    /// 検査はしない。
    pub fn new(page: InteractivePageId, url: &str, cookies: Vec<String>) -> Self {
        Self {
            page,
            url: url.to_owned(),
            cookies,
        }
    }
}

impl std::fmt::Debug for PageCookies {
    /// Cookie の値と URL を出さない。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageCookies")
            .field("cookies_len", &self.cookies.len())
            .finish_non_exhaustive()
    }
}

/// [`Renderer`] の各メソッドが返すエラー（RENDER-1）。
///
/// 将来の variant 追加に備え `#[non_exhaustive]` を付与する。新規依存（`thiserror` 等）を
/// 追加しない方針（dependency-policy.md）のため手書きで `Display` / `Error` を実装する。
#[non_exhaustive]
pub enum RenderError {
    /// feature `rendering` が無効、または描画実装が未接続の状態を表す。
    ///
    /// この variant は既定実装 [`DisabledRenderer`]（TASK-33.3・issue #47）が常に返す。
    /// 呼び出し失敗時に「成功を一律に返す」フォールバックにしないための土台であり、
    /// 偽装的な検出回避にならないよう常に `Err` を返せる設計とする
    /// （security.md「偽装・回避機能の禁止」）。
    RenderingDisabled,
    /// 指定した要素が見つからない場合。
    ElementNotFound,
    /// load・描画・ハンドシェイクがタイムアウトした（RENDER-3・TASK-38。設計 §2.4）。
    Timeout,
    /// ホストが未起動・クラッシュ済み、またはサーキットブレーカー作動中（RENDER-3・TASK-38。
    /// 設計 §2.6・§2.7）。
    HostUnavailable,
    /// `hello` を返す前にホストが終了した（RENDER-3・TASK-38・#1539）。`hello` 後の終了や
    /// ブレーカー作動中の [`RenderError::HostUnavailable`] と区別する。CLI とホストの版の
    /// 不一致が典型だが、版以外の原因でも同じ分類になるため断定しない。
    HostExitedBeforeHello,
    /// `hello` のプロトコル版の不一致、またはプロトコル違反（RENDER-3・TASK-38。設計 §2.2）。
    ProtocolMismatch,
    /// 描画するページがない（ナビゲーション未実行、または遷移中で結果なし）。
    /// [`crate::state::AppState`] が前ページの描画を返さず fail-closed にするために使う
    /// （RENDER-3・TASK-38）。要素が無い [`RenderError::ElementNotFound`] とは意味が異なる。
    PageNotLoaded,
    /// 操作モードのページを保っていたホストが破棄・再起動された。自動で読み直さない
    /// （`AISNAP-21`・TASK-121 の確定条件 3）。
    SessionLost,
    /// 操作モードでないページ・描画実装に、操作モードの要求をした（`AISNAP-21` の `not_interactive`）。
    NotInteractive,
    /// 操作モードを始められない（隔離が成立しない・内部アドレスを許す設定・ホストが未対応。
    /// `AISNAP-16`・`AISNAP-21` の `interactive_unavailable`）。
    InteractiveUnavailable,
    /// 現在の URL が http / https でない（`RENDER-10`・`RENDER-11` の `invalid_state`）。
    InvalidState,
    /// 上限を超えた（切り詰めない。`RENDER-11` の `too_large`、全ページの撮影の大きさ。`RENDER-9`）。
    TooLarge,
    /// 操作モードのページが、求められた大きさと違う大きさで描かれている。ページを読み込み直すと新しい大きさになる
    /// （`RENDER-8`・TASK-133。[`Renderer::set_viewport`]）。写しの撮影では、撮影に使う大きさが呼び出し元の照合した
    /// 大きさ（[`FrozenCapture::viewport`]）と違うこと（TASK-135・`CDP-8`）。
    ViewportMismatch,
    /// ホストが要求を受け付けなかった（ホストの kind `unsupported`）。操作モードの `load`・`dom_snapshot` では、
    /// 主フレームの `navigator.webdriver` が `true` でない文書を断ったことを表す（SEC-5・#1609。設計 §14.3）。
    /// ai はこれを `interactive_unavailable` で返す（TASK-127）。`act` では、操作が
    /// 新しいウィンドウ・ファイル選択を要求したことを表す（`AISNAP-17` の `unsupported`）。
    Unsupported,
    /// 操作の対象が取得の後に変わった（文書・取得・要素・照合値。`AISNAP-17` の `stale`）。
    Stale,
    /// 対象を操作できない（不可視・`disabled`・隠れている・フォーカスが外れた。`AISNAP-17` の `not_actionable`）。
    NotActionable,
    /// 要求の引数が不正（`AISNAP-17` の `invalid_params`）。
    InvalidParams,
    /// 描画ゲート（[`crate::state::AppState`] の描画系の直列化）が使用中で、待たずに断った（#1709・`AISNAP-18`・TASK-129・
    /// MS-11）。ゲートを一度も持っておらず、ホストへ要求を送っていない。期限は呼び出し側が持ち、取り直すかを決める。
    Busy,
    /// 操作モードで、`sensitive` の操作か伏せる対象への操作があった世代のページは撮影しない（入力した機密の値が
    /// 画素でページの外へ出るため。`AISNAP-17`・`RENDER-9`・TASK-134・MS-12・#1624）。[`crate::state::AppState::capture_screenshot`] が
    /// 描画ゲートの予約の中で判定して返し、ホストへ要求を送っていない。新しい navigate で外れる。
    Redacted,
    /// 写しの撮影（[`crate::state::AppState::capture_frozen_screenshot`]。TASK-135・`CDP-8`）で、文書を安全に撮れない
    /// と判断して断った（伏せる `textarea`・`select`・判定できない欄・別の文書・shadow root がある、描画層の DOM が本体の写しと食い違う、操作モード
    /// の文書。設計 `cdp-screenshot-frozen-render.md`「検査（4 と 7）」）。画像は返さない。
    NotCapturable,
    /// 上記に分類できない内部エラー。
    ///
    /// `message` はファイルパス等の内部実装詳細を含みうるため、`Display` と `Debug`
    /// （`cdp`・`ai` が呼び出し元へそのまま文字列化・ログ出力しうる経路。OWASP A02:
    /// 機密情報の露出対策）のどちらにも出力しない（`Debug` は `#[derive]` を使わず
    /// 手書きし、`format!("{err:?}")` でも詳細が漏れないようにする）。詳細を診断目的で
    /// 取得する場合は [`RenderError::internal_detail`] を使い、ログ等の非公開経路に
    /// 限定する。
    Internal(String),
}

impl std::fmt::Debug for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RenderingDisabled => f.write_str("RenderingDisabled"),
            Self::ElementNotFound => f.write_str("ElementNotFound"),
            Self::Timeout => f.write_str("Timeout"),
            Self::HostUnavailable => f.write_str("HostUnavailable"),
            Self::HostExitedBeforeHello => f.write_str("HostExitedBeforeHello"),
            Self::ProtocolMismatch => f.write_str("ProtocolMismatch"),
            Self::PageNotLoaded => f.write_str("PageNotLoaded"),
            Self::SessionLost => f.write_str("SessionLost"),
            Self::NotInteractive => f.write_str("NotInteractive"),
            Self::InteractiveUnavailable => f.write_str("InteractiveUnavailable"),
            Self::InvalidState => f.write_str("InvalidState"),
            Self::ViewportMismatch => f.write_str("ViewportMismatch"),
            Self::TooLarge => f.write_str("TooLarge"),
            Self::Unsupported => f.write_str("Unsupported"),
            Self::Stale => f.write_str("Stale"),
            Self::NotActionable => f.write_str("NotActionable"),
            Self::InvalidParams => f.write_str("InvalidParams"),
            Self::Busy => f.write_str("Busy"),
            Self::Redacted => f.write_str("Redacted"),
            Self::NotCapturable => f.write_str("NotCapturable"),
            // 内部詳細（ファイルパス等）を含みうるため、variant 名のみを出力し
            // メッセージ本体は伏せる。詳細取得は `internal_detail()` を使うこと。
            Self::Internal(_) => f.write_str("Internal(..)"),
        }
    }
}

impl RenderError {
    /// [`RenderError::Internal`] が保持する内部詳細メッセージを返す（RENDER-1）。
    ///
    /// `Display` はこの詳細を含まない固定文言のみを返すため、ファイルパス等の
    /// 内部情報を診断ログへ残したい呼び出し元はこのメソッドを使う。CDP / AI API の
    /// レスポンス等、外部へそのまま返す文字列の構築には使わないこと。
    pub fn internal_detail(&self) -> Option<&str> {
        match self {
            Self::Internal(message) => Some(message.as_str()),
            _ => None,
        }
    }
}

impl std::fmt::Display for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RenderingDisabled => write!(f, "rendering layer is disabled"),
            Self::ElementNotFound => write!(f, "element not found"),
            Self::Timeout => write!(f, "render operation timed out"),
            Self::HostUnavailable => write!(f, "render host is unavailable"),
            Self::HostExitedBeforeHello => {
                write!(f, "render host exited before completing startup")
            }
            Self::ProtocolMismatch => write!(f, "render host protocol mismatch"),
            Self::PageNotLoaded => write!(f, "no page is loaded for rendering"),
            Self::SessionLost => write!(f, "interactive session was lost"),
            Self::NotInteractive => write!(f, "page is not in interactive mode"),
            Self::InteractiveUnavailable => write!(f, "interactive mode is unavailable"),
            Self::InvalidState => write!(f, "current document is not an http(s) page"),
            Self::TooLarge => write!(f, "render result exceeds the size limit"),
            Self::ViewportMismatch => {
                write!(
                    f,
                    "page was rendered at a different viewport; reload the page"
                )
            }
            Self::Unsupported => write!(f, "render host does not support the request"),
            Self::Stale => write!(f, "target changed after the snapshot"),
            Self::NotActionable => write!(f, "target is not actionable"),
            Self::InvalidParams => write!(f, "invalid render request parameters"),
            Self::Busy => write!(f, "render gate is busy"),
            Self::Redacted => write!(f, "page holds redacted input and cannot be captured"),
            Self::NotCapturable => write!(f, "document cannot be captured safely"),
            Self::Internal(_) => write!(f, "internal render error"),
        }
    }
}

impl std::error::Error for RenderError {}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Renderer` が object-safe（`dyn` 互換）であることをコンパイル時に検証する（RENDER-1）。
    fn _assert_object_safe(_: &dyn Renderer) {}

    /// `Renderer` トレイトオブジェクトが `Send + Sync` であることをコンパイル時に検証する
    /// （RENDER-1）。`AppState` から複数スレッド間で共有される前提のため。
    fn _assert_send_sync() {
        fn assert<T: Send + Sync>() {}
        assert::<Box<dyn Renderer>>();
    }

    /// `CDP-8`・#1874: 収まらない要素の中央が画面の中央に来る、0 以上の整数の位置を返す。動かしても変わらない・画面より大きい
    /// 要素は動かさない。
    #[test]
    fn cdp8_centering_position() {
        for (scroll, [x, y, w, h], want) in [
            ([0.0, 0.0], [1200.0, 900.0, 100.0, 50.0], Some([750, 525])),
            ([5.0, 300.5], [10.0, 900.0, 100.0, 50.0], Some([0, 826])),
            ([5.0, 300.0], [10.0, -200.0, 100.0, 50.0], Some([0, 0])),
            ([0.0, 0.0], [10.0, -20.0, 100.0, 50.0], None),
            ([0.0, 0.0], [900.0, 750.0, 100.0, 50.0], None),
            ([0.0, 0.0], [0.0, 900.0, 1001.0, 50.0], None),
            ([0.0, 0.0], [0.0, 900.0, 100.0, 801.0], None),
        ] {
            let rect = Some(BoundingBox::new(x, y, w, h));
            let layout = FrozenLayout::new(Vec::new(), Vec::new(), vec![(0, rect)])
                .with_scroll(scroll)
                .at_viewport((1000, 800));
            assert_eq!(layout.centering(0), want, "{scroll:?} {x},{y} {w}x{h}");
        }
    }

    /// テスト専用のモック実装。本番の既定実装（`RenderingDisabled` を返す実装）は
    /// [`DisabledRenderer`]（TASK-33.3・issue #47）として本モジュール上部に実装済み。
    /// `MockRenderer` は成功パス・`ElementNotFound` 等の可変な戻り値を検証するための
    /// テスト専用の別実装として残す。
    struct MockRenderer {
        screenshot_ok: bool,
        visible: bool,
        bounding_box_ok: bool,
    }

    impl Renderer for MockRenderer {
        fn capture_screenshot(
            &self,
            _options: &ScreenshotOptions,
        ) -> Result<Screenshot, RenderError> {
            if self.screenshot_ok {
                Ok(Screenshot {
                    format: ImageFormat::Png,
                    width: 800,
                    height: 600,
                    data: vec![0u8; 16],
                })
            } else {
                Err(RenderError::Internal("capture failed".to_string()))
            }
        }

        fn element_visibility(
            &self,
            element: &ElementRef,
        ) -> Result<ElementVisibility, RenderError> {
            match element {
                ElementRef::Selector(selector) if selector.is_empty() => {
                    Err(RenderError::ElementNotFound)
                }
                ElementRef::Selector(_) => Ok(ElementVisibility {
                    visible: self.visible,
                }),
            }
        }

        fn bounding_box(&self, element: &ElementRef) -> Result<BoundingBox, RenderError> {
            match element {
                ElementRef::Selector(selector) if selector.is_empty() => {
                    Err(RenderError::ElementNotFound)
                }
                ElementRef::Selector(_) if self.bounding_box_ok => Ok(BoundingBox {
                    x: 10.0,
                    y: 20.0,
                    width: 100.0,
                    height: 50.0,
                }),
                ElementRef::Selector(_) => Err(RenderError::ElementNotFound),
            }
        }
    }

    /// RENDER-1: `ScreenshotOptions` が `fandhe-browser-render` を経由せず外部 crate から
    /// ページ全体のスクリーンショットを要求できる（`with_full_page` 経由の構築）ことを確認する。
    #[test]
    fn screenshot_options_with_full_page_sets_expected_value() {
        let options = ScreenshotOptions::new().with_full_page(true);
        assert_eq!(
            options,
            ScreenshotOptions {
                full_page: true,
                selector: None,
                clip: None
            }
        );
        let element = ScreenshotOptions::new().with_selector("#a");
        assert_eq!(
            (element.full_page, element.selector.as_deref()),
            (false, Some("#a"))
        );
        let clip = ScreenshotOptions::new().with_clip([10, 20, 100, 50]);
        assert_eq!(
            (clip.full_page, clip.selector, clip.clip),
            (false, None, Some([10, 20, 100, 50]))
        );
    }

    /// RENDER-1: `ScreenshotOptions::new()` が既定値（ビューポートのみ）と等しいことを確認する。
    #[test]
    fn screenshot_options_new_matches_default() {
        assert_eq!(ScreenshotOptions::new(), ScreenshotOptions::default());
    }

    /// RENDER-1: `capture_screenshot` が成功時に具体的な値を返すことを確認する。
    #[test]
    fn capture_screenshot_returns_ok_with_expected_values() {
        let renderer = MockRenderer {
            screenshot_ok: true,
            visible: true,
            bounding_box_ok: true,
        };
        let screenshot = renderer
            .capture_screenshot(&ScreenshotOptions::default())
            .expect("screenshot should succeed");
        assert_eq!(screenshot.format, ImageFormat::Png);
        assert_eq!(screenshot.width, 800);
        assert_eq!(screenshot.height, 600);
        assert_eq!(screenshot.data.len(), 16);
    }

    /// RENDER-1: `capture_screenshot` が失敗時に `RenderError` を返すことを確認する。
    #[test]
    fn capture_screenshot_returns_err_on_failure() {
        let renderer = MockRenderer {
            screenshot_ok: false,
            visible: true,
            bounding_box_ok: true,
        };
        let err = renderer
            .capture_screenshot(&ScreenshotOptions::default())
            .expect_err("screenshot should fail");
        assert!(matches!(err, RenderError::Internal(ref message) if message == "capture failed"));
        assert_eq!(err.internal_detail(), Some("capture failed"));
    }

    /// RENDER-1: `element_visibility` が成功時に具体的な可視性を返すことを確認する。
    #[test]
    fn element_visibility_returns_ok_with_expected_value() {
        let renderer = MockRenderer {
            screenshot_ok: true,
            visible: true,
            bounding_box_ok: true,
        };
        let visibility = renderer
            .element_visibility(&ElementRef::Selector("#app".to_string()))
            .expect("visibility should succeed");
        assert_eq!(visibility, ElementVisibility { visible: true });
    }

    /// RENDER-1: `element_visibility` が要素未検出時に `ElementNotFound` を返すことを確認する。
    #[test]
    fn element_visibility_returns_element_not_found() {
        let renderer = MockRenderer {
            screenshot_ok: true,
            visible: true,
            bounding_box_ok: true,
        };
        let err = renderer
            .element_visibility(&ElementRef::Selector(String::new()))
            .expect_err("visibility should fail");
        assert!(matches!(err, RenderError::ElementNotFound));
    }

    /// RENDER-1: `bounding_box` が成功時に具体的な座標・サイズを返すことを確認する。
    #[test]
    fn bounding_box_returns_ok_with_expected_values() {
        let renderer = MockRenderer {
            screenshot_ok: true,
            visible: true,
            bounding_box_ok: true,
        };
        let bbox = renderer
            .bounding_box(&ElementRef::Selector("#app".to_string()))
            .expect("bounding box should succeed");
        assert_eq!(bbox.x, 10.0);
        assert_eq!(bbox.y, 20.0);
        assert_eq!(bbox.width, 100.0);
        assert_eq!(bbox.height, 50.0);
    }

    /// RENDER-1: `bounding_box` が要素未検出時に `ElementNotFound` を返すことを確認する。
    #[test]
    fn bounding_box_returns_element_not_found() {
        let renderer = MockRenderer {
            screenshot_ok: true,
            visible: true,
            bounding_box_ok: false,
        };
        let err = renderer
            .bounding_box(&ElementRef::Selector("#app".to_string()))
            .expect_err("bounding box should fail");
        assert!(matches!(err, RenderError::ElementNotFound));
    }

    /// japanese-style.md: プログラム出力文字列（エラーメッセージ）は英語であることの回帰防止。
    #[test]
    fn render_error_display_is_english() {
        assert_eq!(
            RenderError::RenderingDisabled.to_string(),
            "rendering layer is disabled"
        );
        assert_eq!(
            RenderError::ElementNotFound.to_string(),
            "element not found"
        );
        assert_eq!(
            RenderError::Internal("boom".to_string()).to_string(),
            "internal render error"
        );
        assert_eq!(
            RenderError::Timeout.to_string(),
            "render operation timed out"
        );
        assert_eq!(
            RenderError::HostUnavailable.to_string(),
            "render host is unavailable"
        );
        assert_eq!(
            RenderError::HostExitedBeforeHello.to_string(),
            "render host exited before completing startup"
        );
        assert_eq!(
            RenderError::ProtocolMismatch.to_string(),
            "render host protocol mismatch"
        );
        assert_eq!(
            RenderError::PageNotLoaded.to_string(),
            "no page is loaded for rendering"
        );
        assert_eq!(
            RenderError::Unsupported.to_string(),
            "render host does not support the request"
        );
        assert_eq!(format!("{:?}", RenderError::Unsupported), "Unsupported");
    }

    /// AISNAP-18・TASK-129・MS-11: 待機の要求の検査。上限時間は 1〜60,000 ms。
    #[test]
    fn aisnap18_wait_request_validation() {
        let page = || InteractivePageId::new("s", 1).unwrap();
        let req = |c: WaitCondition, ms: u32| WaitRequest::new(page(), c, ms);
        assert!(req(WaitCondition::LoadComplete, 1).is_ok());
        assert!(req(WaitCondition::LoadComplete, MAX_WAIT_TIMEOUT_MS).is_ok());
        for ms in [0, MAX_WAIT_TIMEOUT_MS + 1] {
            assert!(matches!(
                req(WaitCondition::LoadComplete, ms),
                Err(RenderError::InvalidParams)
            ));
        }
    }

    /// AISNAP-17・TASK-128: 操作の要求の検査。`fill` の文字列の上限、照合値の長さ（超えた値は送らない）、
    /// `tag` は小文字にする。`Debug` は入力文字列を出さない。
    #[test]
    fn aisnap17_act_request_validation() {
        let page = || InteractivePageId::new("s", 1).unwrap();
        let fill = |n: usize| ActAction::Fill {
            text: "x".repeat(n),
            sensitive: false,
        };
        assert!(
            ActRequest::new(
                page(),
                "snap",
                3,
                "INPUT",
                [None; 3],
                fill(MAX_FILL_TEXT_BYTES)
            )
            .is_ok()
        );
        assert!(matches!(
            ActRequest::new(
                page(),
                "snap",
                3,
                "input",
                [None; 3],
                fill(MAX_FILL_TEXT_BYTES + 1)
            ),
            Err(RenderError::InvalidParams)
        ));
        for tag in [String::new(), "x".repeat(MAX_ACT_TAG_BYTES + 1)] {
            assert!(matches!(
                ActRequest::new(page(), "snap", 3, &tag, [None; 3], ActAction::Click),
                Err(RenderError::NotActionable)
            ));
        }
        // 要素名は大小を変えずに渡す（SVG の `foreignObject` 等。ホストは厳密に比べる）。
        let r = ActRequest::new(
            page(),
            "snap",
            3,
            "foreignObject",
            [None; 3],
            ActAction::Click,
        )
        .unwrap();
        assert_eq!(r.tag(), "foreignObject");
        let long = "i".repeat(MAX_EXPECT_VALUE_BYTES + 1);
        let r = ActRequest::new(
            page(),
            "snap",
            3,
            "input",
            [Some(long.as_str()), Some("n"), Some("text")],
            ActAction::Click,
        )
        .unwrap();
        assert_eq!(
            (r.tag(), r.id(), r.name(), r.type_attr()),
            ("input", None, Some("n"), Some("text"))
        );
        let secret = ActAction::Fill {
            text: "hunter2".into(),
            sensitive: true,
        };
        assert!(!format!("{secret:?}").contains("hunter2"));
        // #1632: `select`・`press` の上限。`Debug` は値を出さない。
        let select = |n: usize, len: usize| ActAction::Select {
            values: vec!["v".repeat(len); n],
        };
        let press = |n: usize| ActAction::Press { key: "k".repeat(n) };
        let req = |a: ActAction| ActRequest::new(page(), "snap", 3, "select", [None; 3], a);
        for ok in [
            select(1, 0),
            select(MAX_SELECT_VALUES, MAX_SELECT_VALUE_BYTES),
            press(1),
            press(MAX_PRESS_KEY_BYTES),
        ] {
            assert!(req(ok.clone()).is_ok(), "{ok:?}");
        }
        for bad in [
            select(0, 1),
            select(MAX_SELECT_VALUES + 1, 1),
            select(1, MAX_SELECT_VALUE_BYTES + 1),
            press(0),
            press(MAX_PRESS_KEY_BYTES + 1),
        ] {
            assert!(
                matches!(req(bad.clone()), Err(RenderError::InvalidParams)),
                "{bad:?}"
            );
        }
        let dbg = format!(
            "{:?} {:?}",
            ActAction::Select {
                values: vec!["secret-opt".into()]
            },
            ActAction::Press { key: "Q".into() }
        );
        assert_eq!(dbg, "Select { values_len: 1 } Press");
        assert_eq!(
            RenderError::Stale.to_string(),
            "target changed after the snapshot"
        );
        assert_eq!(format!("{:?}", RenderError::NotActionable), "NotActionable");
    }

    /// RENDER-3: 新 variant の `Debug` は variant 名のみ。
    #[test]
    fn render3_new_variants_debug_is_variant_name() {
        assert_eq!(format!("{:?}", RenderError::Timeout), "Timeout");
        assert_eq!(
            format!("{:?}", RenderError::HostExitedBeforeHello),
            "HostExitedBeforeHello"
        );
        assert_eq!(
            format!("{:?}", RenderError::HostUnavailable),
            "HostUnavailable"
        );
        assert_eq!(
            format!("{:?}", RenderError::ProtocolMismatch),
            "ProtocolMismatch"
        );
        assert_eq!(format!("{:?}", RenderError::PageNotLoaded), "PageNotLoaded");
    }

    /// RENDER-3: `load` を実装しないレンダラーの既定実装は `RenderingDisabled`。
    #[test]
    fn render3_renderer_load_default_returns_rendering_disabled() {
        let renderer = MockRenderer {
            screenshot_ok: true,
            visible: true,
            bounding_box_ok: true,
        };
        let err = renderer
            .load(&PageRef::new("https://a.example/"))
            .expect_err("default load must not succeed");
        assert!(matches!(err, RenderError::RenderingDisabled));
    }

    /// RENDER-3: `DisabledRenderer::load` は常に `RenderingDisabled`。
    #[test]
    fn render3_disabled_renderer_load_always_returns_rendering_disabled() {
        let err = DisabledRenderer::new()
            .load(&PageRef::new("https://a.example/"))
            .expect_err("rendering is disabled");
        assert!(matches!(err, RenderError::RenderingDisabled));
    }

    /// RENDER-3: `PageRef` / `PageLoad` の `Debug` は URL を出さず長さだけを出す。
    #[test]
    fn render3_page_ref_debug_hides_url() {
        let page = PageRef::new("https://a.example/?token=secret");
        assert_eq!(page.url(), "https://a.example/?token=secret");
        let d = format!("{page:?}");
        assert!(d.contains("url_len: 31"), "{d}");
        assert!(!d.contains("secret"), "{d}");
        assert!(!d.contains("a.example"), "{d}");
        let load = PageLoad::new("https://b.example/?token=secret");
        assert_eq!(load.final_url(), "https://b.example/?token=secret");
        let d = format!("{load:?}");
        assert!(d.contains("final_url_len: 31"), "{d}");
        assert!(!d.contains("secret"), "{d}");
    }

    /// RENDER-1: `Internal` の `Display` が内部詳細（ファイルパス等になりうる `message`）を
    /// 含まず、詳細取得は `internal_detail` 経由に限られることを確認する
    /// （OWASP A02: 機密情報の露出対策）。
    #[test]
    fn render_error_internal_display_hides_detail() {
        let err = RenderError::Internal("/etc/secret/path.txt".to_string());
        assert_eq!(err.to_string(), "internal render error");
        assert!(!err.to_string().contains("/etc/secret/path.txt"));
        assert_eq!(err.internal_detail(), Some("/etc/secret/path.txt"));
    }

    /// RENDER-1: `internal_detail` は `Internal` 以外の variant では `None` を返す。
    #[test]
    fn render_error_internal_detail_none_for_other_variants() {
        assert_eq!(RenderError::RenderingDisabled.internal_detail(), None);
        assert_eq!(RenderError::ElementNotFound.internal_detail(), None);
        assert_eq!(RenderError::Timeout.internal_detail(), None);
        assert_eq!(RenderError::HostUnavailable.internal_detail(), None);
        assert_eq!(RenderError::HostExitedBeforeHello.internal_detail(), None);
        assert_eq!(RenderError::ProtocolMismatch.internal_detail(), None);
        assert_eq!(RenderError::PageNotLoaded.internal_detail(), None);
    }

    /// RENDER-1: `Internal` の `Debug`（`format!("{err:?}")`）も内部詳細（ファイルパス等に
    /// なりうる `message`）を含まないことを確認する。`#[derive(Debug)]` のままだと
    /// `Display` を伏せても `{:?}` 経由でそのまま露出するため、手書き `Debug` 実装で
    /// 伏せていることを検証する（OWASP A02: 機密情報の露出対策）。
    #[test]
    fn render_error_internal_debug_hides_detail() {
        let err = RenderError::Internal("/etc/secret/path.txt".to_string());
        let debug_output = format!("{err:?}");
        assert_eq!(debug_output, "Internal(..)");
        assert!(!debug_output.contains("/etc/secret/path.txt"));
        assert_eq!(err.internal_detail(), Some("/etc/secret/path.txt"));
    }

    /// RENDER-1: `DisabledRenderer::capture_screenshot` が入力によらず常に
    /// `RenderError::RenderingDisabled` を返すことを確認する（成功を装わないことの固定）。
    #[test]
    fn disabled_renderer_capture_screenshot_always_returns_rendering_disabled() {
        let renderer = DisabledRenderer::new();
        let err = renderer
            .capture_screenshot(&ScreenshotOptions::default())
            .expect_err("rendering is disabled, so this must fail");
        assert!(matches!(err, RenderError::RenderingDisabled));
    }

    /// TASK-135・`CDP-8`: 写しの撮影と測定は、既定実装（写しを描けない描画層）が `Unsupported`、`DisabledRenderer` が
    /// `RenderingDisabled` で、どちらも `check` を呼ばない。
    #[test]
    fn cdp8_capture_frozen_screenshot_defaults_do_not_call_check() {
        let capture = FrozenCapture::new("https://example.com/", "<p>x</p>", FrozenArea::Viewport);
        let mut called = 0;
        let mut check = |_: &FrozenDom| -> Result<(), RenderError> {
            called += 1;
            Ok(())
        };
        let mock = MockRenderer {
            screenshot_ok: true,
            visible: true,
            bounding_box_ok: true,
        };
        let err = mock
            .capture_frozen_screenshot(&capture, &mut check)
            .unwrap_err();
        assert!(matches!(err, RenderError::Unsupported), "{err:?}");
        let err = mock.measure_frozen(&capture, &mut check).unwrap_err();
        assert!(matches!(err, RenderError::Unsupported), "{err:?}");
        let disabled = DisabledRenderer::new();
        let err = disabled
            .capture_frozen_screenshot(&capture, &mut check)
            .unwrap_err();
        assert!(matches!(err, RenderError::RenderingDisabled), "{err:?}");
        let err = disabled.measure_frozen(&capture, &mut check).unwrap_err();
        assert!(matches!(err, RenderError::RenderingDisabled), "{err:?}");
        assert_eq!(called, 0);
        // HTML は Debug に出さない。
        assert_eq!(
            format!("{capture:?}"),
            r#"FrozenCapture { url: "https://example.com/", html_bytes: 8, area: Viewport, viewport: None, context: None, scroll: [0, 0] }"#
        );
    }

    /// RENDER-1: `DisabledRenderer::element_visibility` が入力によらず常に
    /// `RenderError::RenderingDisabled` を返すことを確認する（成功を装わないことの固定）。
    #[test]
    fn disabled_renderer_element_visibility_always_returns_rendering_disabled() {
        let renderer = DisabledRenderer::new();
        let err = renderer
            .element_visibility(&ElementRef::Selector("#app".to_string()))
            .expect_err("rendering is disabled, so this must fail");
        assert!(matches!(err, RenderError::RenderingDisabled));
    }

    /// RENDER-1: `DisabledRenderer::bounding_box` が入力によらず常に
    /// `RenderError::RenderingDisabled` を返すことを確認する（成功を装わないことの固定）。
    #[test]
    fn disabled_renderer_bounding_box_always_returns_rendering_disabled() {
        let renderer = DisabledRenderer::new();
        let err = renderer
            .bounding_box(&ElementRef::Selector("#app".to_string()))
            .expect_err("rendering is disabled, so this must fail");
        assert!(matches!(err, RenderError::RenderingDisabled));
    }

    /// RENDER-1: `DisabledRenderer` が返す `RenderError::RenderingDisabled` の `Display`
    /// が固定の英語文言 "rendering layer is disabled" であることを確認する
    /// （japanese-style.md: プログラム出力文字列は英語、の回帰防止）。
    #[test]
    fn disabled_renderer_error_display_is_english() {
        let renderer = DisabledRenderer::new();
        let err = renderer
            .capture_screenshot(&ScreenshotOptions::default())
            .expect_err("rendering is disabled, so this must fail");
        assert_eq!(err.to_string(), "rendering layer is disabled");
    }

    /// RENDER-1: `DisabledRenderer` が `Box<dyn Renderer>` として保持できる
    /// （object-safe な `Renderer` に既定実装がそのまま当てはまる）ことを確認する。
    #[test]
    fn disabled_renderer_can_be_boxed_as_dyn_renderer() {
        let renderer: Box<dyn Renderer> = Box::new(DisabledRenderer::new());
        let err = renderer
            .capture_screenshot(&ScreenshotOptions::default())
            .expect_err("rendering is disabled, so this must fail");
        assert!(matches!(err, RenderError::RenderingDisabled));
    }
}
