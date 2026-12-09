//! Servo ホストの stdio サーバーループ（フレーム I/O・`hello`・ディスパッチ・上限検証・`shutdown`）。
//!
//! 呼び出し元は `main` の `--stdio`（本体 `fandhe-browser-render` の `host_process` が固定引数
//! `HOST_ARGS` で起動する）。実処理（load・screenshot・visibility・bounding_box、操作モードの dom_snapshot）は [`Handler`] の
//! 向こうに置き、本モジュールは Servo に依存しない（`servo::*` を import しない）。後続の
//! `page::ServoHandler`（load は #231、screenshot は #232、visibility は #233、bounding_box は #234 で実装済み）を `main` が使う。
//!
//! 契約の正本は `docs/design/render-host-protocol.schema.json` と
//! `crates/fandhe-browser-render/tests/fixtures/protocol/`（本体側とは型を共有しない）。
//! フレームは u32 LE の長さ接頭辞 + UTF-8 JSON。同時 in-flight は 1 で、要求を 1 件受けて処理し、
//! 応答を返してから次を受ける同期ループ。フレームの読み取りは専用スレッドが担い（容量 0 のチャネルで 1 件ずつ渡す）、
//! 要求を待つ間はハンドラの [`Handler::idle`] を回す（ページから始まる遷移・取得を進める。#1708）。対応ビヘイビア: `RENDER-3`・`RENDER-4`・`PLUG-1`・`SEC-2`
//! （関連 `REPAIR-3`・`REPAIR-4`。設計 `docs/design/servo-host-design.md` §2.1〜§2.5）。
//!
//! 操作モードのメソッド（dom_snapshot は TASK-122、act・wait は TASK-126。設計 §14）は、ハンドラの `capabilities` に載るときだけ受け付け、
//! 載らなければ実装の有無にかかわらず `unsupported` を返す。dom_snapshot の応答フレームは 12 MiB までで、
//! 超えたら切り詰めずに `too_large` を返す（`RENDER-11`）。
//!
//! ログは stderr のみ（stdout はフレーム専用）。URL・セレクタ・params の中身は出さない。
//! エラーの `message` は kind ごとの固定英語文字列で、入力値や機密を含めない。

mod request;

use std::io::{ErrorKind as IoErrorKind, Read, Write};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub(crate) use request::is_valid_url;
pub(crate) use request::{
    ActExpect, ActParams, Action, LoadFrozenParams, LoadParams, ScreenshotParams, SelectorParams,
    ViewportParams, WaitParams,
};
use request::{Request, parse_request};

use crate::sensitive::SensitiveReport;

/// 要求フレームの上限（バイト）。長さ接頭辞の段階で確保前に検証する。
pub(crate) const MAX_REQUEST_FRAME_BYTES: usize = 65_536;
/// `load_frozen` の HTML の上限（UTF-8 のバイト。`dom_snapshot` と同じ 8 MiB。`RENDER-11`・設計
/// `cdp-screenshot-frozen-render.md` の手順 3）。
pub(crate) const MAX_LOAD_FROZEN_HTML_BYTES: usize = MAX_DOM_SNAPSHOT_HTML_BYTES;
/// `load_frozen` の HTML の base64 の長さの上限（4 × ⌈8 MiB ÷ 3⌉）。
pub(crate) const MAX_LOAD_FROZEN_HTML_BASE64_BYTES: usize =
    MAX_LOAD_FROZEN_HTML_BYTES.div_ceil(3) * 4;
/// `load_frozen` を載せるホストの要求フレームの上限（base64 の HTML に、ほかの要求と同じ上限を足した大きさ）。
/// 長さ接頭辞の段階で確保前に検証し、`load_frozen` 以外の要求が [`MAX_REQUEST_FRAME_BYTES`] を超えたら違反にする。
pub(crate) const MAX_LOAD_FROZEN_FRAME_BYTES: usize =
    MAX_LOAD_FROZEN_HTML_BASE64_BYTES + MAX_REQUEST_FRAME_BYTES;
/// 通常応答フレームの上限。
pub(crate) const MAX_RESPONSE_FRAME_BYTES: usize = 1_048_576;
/// `hello` フレームの上限。
pub(crate) const MAX_HELLO_FRAME_BYTES: usize = 16_384;
/// `screenshot` 応答フレームの上限。
pub(crate) const MAX_SCREENSHOT_FRAME_BYTES: usize = 25_165_824;
/// `set_viewport` の総画素数の上限（2^25。RGBA で 128 MiB。`RENDER-8`・TASK-133・MS-12・`RENDER-9`）。幅・高さの上限
/// （[`crate::screenshot::MAX_DIMENSION`]）と合わせて、描画先を作り直す前に検査する。本体（render の
/// `protocol::ViewportParams`）も同じ値で送る前に検査する。
pub(crate) const MAX_VIEWPORT_PIXELS: u64 = 33_554_432;
/// `screenshot` の待機上限（ミリ秒。20 秒。`RENDER-4`）。hello の `limits` と共有する。
pub(crate) const SCREENSHOT_TIMEOUT_MS: u64 = 20_000;
pub(crate) const MAX_URL_BYTES: usize = 2048;
/// 要素クエリ（visibility・bounding_box）の待機上限（ミリ秒。`RENDER-4`）。
pub(crate) const QUERY_TIMEOUT_MS: u64 = 5_000;
/// セレクタ長の上限（バイト）。
pub(crate) const MAX_SELECTOR_BYTES: usize = 1024;
pub(crate) const MAX_ERROR_MESSAGE_BYTES: usize = 512;
pub(crate) const MAX_METHOD_BYTES: usize = 64;
/// 要求 `id` の最大値（2^53 - 1。JSON 数値として厳密に扱える範囲）。
pub(crate) const MAX_REQUEST_ID: u64 = (1 << 53) - 1;
pub(crate) const LOAD_TIMEOUT_DEFAULT_MS: u64 = 30_000;
pub(crate) const LOAD_TIMEOUT_MAX_MS: u64 = 60_000;
/// `dom_snapshot` の HTML の上限（UTF-8 のバイト。8 MiB。`RENDER-11`・設計 §14.6）。
pub(crate) const MAX_DOM_SNAPSHOT_HTML_BYTES: usize = 8_388_608;
/// `dom_snapshot` 応答フレームの上限（12 MiB。`RENDER-11`）。
pub(crate) const MAX_DOM_SNAPSHOT_FRAME_BYTES: usize = 12_582_912;
/// `inspect_dom` の応答フレームの上限（`dom_snapshot` と同じ 12 MiB）。超えたら `too_large`（切り詰めない）。
// ponytail: 要素ごとに名前空間 URI を載せるため、要素数の上限（[`crate::dom::MAX_INSPECT_ELEMENTS`]）近くの文書は
// この上限で `too_large` になる（撮らずに断るだけ）。断る文書が実際に出たら、名前空間を短い符号にする。
pub(crate) const MAX_INSPECT_DOM_FRAME_BYTES: usize = MAX_DOM_SNAPSHOT_FRAME_BYTES;
/// `dom_snapshot` の待機上限（ミリ秒。30 秒。設計 §14.6）。
pub(crate) const DOM_SNAPSHOT_TIMEOUT_MS: u64 = 30_000;
/// `act` の時間切れ（設計 §14.6）。過ぎたらホストは `timeout` を返し、本体はホストを破棄して `session_lost` にする
/// （本体は 5 秒の余裕を足した期限でも破棄する）。
pub(crate) const ACT_TIMEOUT_MS: u64 = 10_000;
/// `wait` の `timeout_ms` の上限（`AISNAP-18`）。
pub(crate) const WAIT_TIMEOUT_MAX_MS: u64 = 60_000;
/// `fill` の `text` の上限（バイト）。
pub(crate) const MAX_FILL_TEXT_BYTES: usize = 8192;
/// `select` の `values` の件数と各値の上限。
pub(crate) const MAX_SELECT_VALUES: usize = 32;
pub(crate) const MAX_SELECT_VALUE_BYTES: usize = 512;
/// `press` の `key` の上限（バイト）。
pub(crate) const MAX_KEY_BYTES: usize = 32;
/// `act` の照合値（`id`・`name`・`type`）と `tag` の上限（バイト）。
pub(crate) const MAX_EXPECT_VALUE_BYTES: usize = 256;
/// `act` の `node` の上限（`dom_snapshot` の要素数の上限 200,000 未満）。
pub(crate) const MAX_NODE: u64 = 199_999;
/// `snapshot` の識別子の上限（バイト）。
pub(crate) const MAX_SNAPSHOT_ID_BYTES: usize = 64;

/// `page_cookies` の件数の上限（`PROF-7`）。超えたら切り詰めずに `too_large`。
pub(crate) const MAX_PAGE_COOKIES: usize = 50;
/// `page_cookies` の 1 件の上限（バイト）。
pub(crate) const MAX_PAGE_COOKIE_BYTES: usize = 8192;

/// 要求を待つ間に [`Handler::idle`] を呼ぶ間隔（受信の待ちの上限。#1708）。
const IDLE_INTERVAL: Duration = Duration::from_millis(10);

/// 同梱する Servo の版。`servo` crate は版の定数を公開しないため手で持ち、
/// `Cargo.toml` の pin との一致をテストで検証する。
pub(crate) const SERVO_VERSION: &str = "0.8.0";

/// 要求メソッド。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Method {
    Load,
    Screenshot,
    Visibility,
    BoundingBox,
    /// 描画と撮影の大きさ（幅・高さだけ。`RENDER-8`・TASK-133・MS-12）。
    SetViewport,
    /// 操作モードだけ（`--interactive`。設計 §14.3）。
    DomSnapshot,
    /// 操作モードだけ（設計 §14.4。TASK-126）。
    Act,
    /// 操作モードだけ（設計 §14.5。TASK-126）。
    Wait,
    /// 操作モードだけ（設計 `interactive-login-persistence.md`。`PROF-7`・TASK-139）。
    PageCookies,
    /// 本体の写しの HTML をスクリプトを止めて描く（静的モードだけ。TASK-135・`CDP-8`・設計 `cdp-screenshot-frozen-render.md`）。
    LoadFrozen,
    /// `load_frozen` のページの要素の並びと、別の文書・shadow root の数（静的モードだけ。設計 `cdp-screenshot-frozen-render.md` の流れ 6）。
    InspectDom,
    /// `load_frozen` のページの要素の位置と見た目（静的モードだけ。設計 `cdp-element-screenshot.md`「測る口」）。
    MeasureFrozen,
    Shutdown,
}

impl Method {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Load => "load",
            Self::Screenshot => "screenshot",
            Self::Visibility => "visibility",
            Self::BoundingBox => "bounding_box",
            Self::SetViewport => "set_viewport",
            Self::DomSnapshot => "dom_snapshot",
            Self::Act => "act",
            Self::Wait => "wait",
            Self::PageCookies => "page_cookies",
            Self::LoadFrozen => "load_frozen",
            Self::InspectDom => "inspect_dom",
            Self::MeasureFrozen => "measure_frozen",
            Self::Shutdown => "shutdown",
        }
    }

    /// 大文字小文字を区別して照合する。未知は `None`。
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        [
            Self::Load,
            Self::Screenshot,
            Self::Visibility,
            Self::BoundingBox,
            Self::SetViewport,
            Self::DomSnapshot,
            Self::Act,
            Self::Wait,
            Self::PageCookies,
            Self::LoadFrozen,
            Self::InspectDom,
            Self::MeasureFrozen,
            Self::Shutdown,
        ]
        .into_iter()
        .find(|m| m.as_str() == name)
    }
}

/// 応答 `error.kind`。メッセージは kind ごとの固定文字列（[`ErrorKind::message`]）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ErrorKind {
    InvalidRequest,
    InvalidParams,
    Unsupported,
    NotLoaded,
    NotFound,
    Timeout,
    LoadFailed,
    Internal,
    /// 現在の URL が http / https 以外（操作モード。設計 §14.7）。
    InvalidState,
    /// ページがある間に、違う大きさの `set_viewport` を受けた（kind は `invalid_state`。文言だけ分ける。`RENDER-8`・TASK-133・MS-12）。
    ViewportInUse,
    /// `inspect_dom`・`measure_frozen` の今のページが `load_frozen` で作ったものでない（kind は `invalid_state`。文言だけ分ける。設計の流れ 6）。
    NotFrozen,
    /// スクロールしたページの範囲の撮影（範囲は文書の座標。kind は `invalid_state`。文言だけ分ける。`RENDER-9`・TASK-134）。
    ScrolledPage,
    /// 操作モードのページの範囲の撮影（機密の欄を写さない。kind は `invalid_state`。文言だけ分ける。`RENDER-9`・TASK-134）。
    ClipInInteractive,
    /// 上限を超えた（切り詰めない。操作モード）。
    TooLarge,
    /// 撮る要素の大きさが 0、または描画先に写る部分が無い（kind は `not_actionable`。文言だけ分ける。`RENDER-9`・TASK-134）。
    EmptyElement,
    /// `page`・`snapshot`・番号・照合値が現在と違う、要素が消えた、待機中に文書が変わった（設計 §14.7）。
    Stale,
    /// 不可視・`disabled`・他の要素に隠れている・画面に入らない・フォーカスが外れた（設計 §14.4）。
    NotActionable,
}

impl ErrorKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::InvalidParams => "invalid_params",
            Self::Unsupported => "unsupported",
            Self::NotLoaded => "not_loaded",
            Self::NotFound => "not_found",
            Self::Timeout => "timeout",
            Self::LoadFailed => "load_failed",
            Self::Internal => "internal",
            Self::InvalidState
            | Self::ViewportInUse
            | Self::NotFrozen
            | Self::ScrolledPage
            | Self::ClipInInteractive => "invalid_state",
            Self::TooLarge => "too_large",
            Self::Stale => "stale",
            Self::NotActionable | Self::EmptyElement => "not_actionable",
        }
    }

    /// 入力値を含まない固定の英語メッセージ（512 バイト以下を構造で保証する）。
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::InvalidRequest => "Invalid request.",
            Self::InvalidParams => "Invalid parameters.",
            Self::Unsupported => "Method is not supported.",
            Self::NotLoaded => "No page is loaded.",
            Self::NotFound => "No element matches the selector.",
            Self::Timeout => "Operation timed out.",
            Self::LoadFailed => "Navigation failed.",
            Self::Internal => "Internal host error.",
            Self::InvalidState => "Current document is not an http(s) page.",
            Self::ViewportInUse => "Viewport cannot change while a page is loaded.",
            Self::NotFrozen => "Current page was not loaded with load_frozen.",
            Self::ScrolledPage => "Cannot capture a clip after the page has scrolled.",
            Self::ClipInInteractive => "Cannot capture a clip of an interactive page.",
            Self::TooLarge => "Result exceeds the size limit.",
            Self::Stale => "The page or element is stale.",
            Self::NotActionable => "The element is not actionable.",
            Self::EmptyElement => "The target has no area to capture.",
        }
    }
}

/// ハンドラの失敗。自由文を持たせず kind だけを返す（メッセージに入力値や機密を混ぜない）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HandlerError(pub ErrorKind);

/// `load` の結果。
pub(crate) struct LoadResult {
    pub final_url: String,
    /// HTTP ステータス。取得できない場合は `None` で、応答に `status` キーを出さない
    /// （固定値で成功を装わない。`REPAIR-3`・`REPAIR-4`）。
    pub status: Option<u16>,
    /// ページ識別子。`--interactive` のホストだけが返す（設計 §14.2）。
    pub page: Option<PageInfo>,
}

/// ページ識別子（設計 §14.2・TASK-121 の確定条件 3）。`session` はホストの起動ごとに変わる値、
/// `doc_seq` は文書番号。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PageInfo {
    pub session: String,
    pub doc_seq: u64,
}

impl PageInfo {
    fn to_json(&self) -> Value {
        json!({ "session": self.session, "doc_seq": self.doc_seq })
    }
}

/// `dom_snapshot` の結果（`RENDER-11`・設計 §14.3）。`html` は 8 MiB 以下に検証済み。
pub(crate) struct DomSnapshotResult {
    pub page: PageInfo,
    pub url: String,
    pub html: String,
    pub element_count: u64,
    pub snapshot: String,
    pub iframes: u64,
    pub shadow_roots: u64,
    pub redacted: u64,
    /// `sensitive` の `fill` をした要素の、この取得での番号（`AISNAP-17`・#1631）。
    pub sensitive: SensitiveReport,
}

/// `page_cookies` の結果（`PROF-7`・TASK-139）。
pub(crate) struct PageCookiesResult {
    pub page: PageInfo,
    /// Cookie を取り出した URL。
    pub url: String,
    /// `Set-Cookie` の値の形。順は Servo が返したまま。
    pub cookies: Vec<String>,
}

/// Cookie の値を出さない（`PROF-7`）。
impl std::fmt::Debug for PageCookiesResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageCookiesResult")
            .field("cookies", &self.cookies.len())
            .finish_non_exhaustive()
    }
}

/// `inspect_dom` の結果（設計 `cdp-screenshot-frozen-render.md` の流れ 6・T-3）。`doc_seq` は読んだ文書の番号。
pub(crate) struct InspectDomResult {
    pub doc_seq: u64,
    /// 主フレームの文書の要素の前順の並び（`template` の中身・shadow root の中は含めない）。
    pub elements: Vec<InspectedElement>,
    /// 別の文書（iframe など。`window.length`）の数。
    pub frames: u64,
    /// ホストから見える（開いた）shadow root の数。
    pub shadow_roots: u64,
}

/// `inspect_dom` の要素 1 つ。`ns` は名前空間 URI（無ければ `None`）、`attrs` は属性の名前と値の並び。
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct InspectedElement {
    pub ns: Option<String>,
    pub name: String,
    pub attrs: Vec<(String, String)>,
}

/// `measure_frozen` の結果（設計 `cdp-element-screenshot.md`「ホストと本体の間の型」）。
#[derive(Debug, PartialEq)]
pub(crate) struct Measured {
    /// 要素の見た目。同じ値の組は 1 件にまとめる。
    pub styles: Vec<MeasuredStyle>,
    /// `inspect_dom` の `elements` と同じ順・同じ件数。
    pub elements: Vec<MeasuredElement>,
    /// 動かした後に読んだ実際の位置（要求に `scroll` があるときだけ）。
    pub scroll: Option<[f64; 2]>,
    /// `documentElement` の `scrollWidth`・`scrollHeight`（#1839）。文書の要素が無ければ `None`。
    pub document_size: Option<[f64; 2]>,
}

/// 要素の見た目。`None` は決まりに合わない値（`cursor: url(…)` など）・測れない幅。
#[derive(Debug, PartialEq)]
pub(crate) struct MeasuredStyle {
    pub display: Option<String>,
    pub visibility: Option<String>,
    pub cursor: Option<String>,
    /// margin・border・padding の順に、それぞれ上・右・下・左の幅（CSS px）。
    pub edges: Option<[f64; 12]>,
}

/// 要素 1 つ。`style` は [`Measured::styles`] の添字、`rect` は x・y・width・height（描かれない要素は `None`）。
#[derive(Debug, PartialEq)]
pub(crate) struct MeasuredElement {
    pub style: usize,
    pub rect: Option<[f64; 4]>,
}

/// `act` の結果（設計 §14.4）。`page` は処理の後の値、`navigated` は文書が変わったか。
pub(crate) struct ActResult {
    pub page: PageInfo,
    pub navigated: bool,
}

/// `wait` の結果（設計 §14.5）。
pub(crate) struct WaitResult {
    pub page: PageInfo,
}

/// `screenshot` の結果（`format` は常に `png` でサーバーが付ける。PNG と base64 の生成は `screenshot` モジュール。#232）。
pub(crate) struct ScreenshotResult {
    pub width: u32,
    pub height: u32,
    pub data_base64: String,
}

/// `visibility` の結果。`reason` は不可視のときの既知値（`display_none` 等）。
pub(crate) struct VisibilityResult {
    pub visible: bool,
    pub reason: Option<&'static str>,
}

/// `bounding_box` の結果（ビューポート相対の CSS px。有限で width・height は 0 以上。#234）。
pub(crate) struct BoundingBoxResult {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// 撮影の拡張: ページ全体（`screenshot` の `full_page: true`。`RENDER-9`・TASK-134・MS-12）。`hello.capabilities` の
/// メソッド名の後に載せる（`<method>.<feature>` の形で、メソッド名とは重ならない）。載せないホストへ本体は送らない。
pub(crate) const SCREENSHOT_FULL_PAGE: &str = "screenshot.full_page";
/// 撮影の拡張: 要素（`screenshot` の `selector`。`RENDER-9`・TASK-134・MS-12）。載せ方は [`SCREENSHOT_FULL_PAGE`] と同じ。
pub(crate) const SCREENSHOT_ELEMENT: &str = "screenshot.element";
/// 撮影の拡張: 写しの範囲（`load_frozen` のページの `screenshot` の `clip`。TASK-135・`CDP-8`）。静的モードだけが載せる。
pub(crate) const SCREENSHOT_CLIP: &str = "screenshot.clip";
/// 撮影の拡張: `load` のページの範囲（`clip`。`RENDER-9`・TASK-134）。静的モードだけが載せる。[`SCREENSHOT_CLIP`] だけを
/// 載せる古いホストは `load` のページの `clip` を `invalid_state` で断るため、名前を分けて本体が送る先を選べるようにする。
pub(crate) const SCREENSHOT_PAGE_CLIP: &str = "screenshot.page_clip";
/// 写しを動かしてからの撮影と測定（`scroll`。#1874・`CDP-8`・設計 `cdp-element-screenshot.md`「ホストへの要求」）。静的モードだけ。
pub(crate) const SCREENSHOT_SCROLL: &str = "screenshot.scroll";
pub(crate) const MEASURE_FROZEN_SCROLL: &str = "measure_frozen.scroll";

/// 実処理の差し替え点。サーバーは検証済みの params だけを渡す。
pub(crate) trait Handler {
    /// 実装済みのメソッド（`hello.capabilities` の元。`shutdown` はサーバーが常に足す）。
    fn capabilities(&self) -> &'static [Method];
    /// 実装済みのメソッドの拡張（[`SCREENSHOT_FULL_PAGE`] など。`hello.capabilities` のメソッド名の後に載る）。既定はなし。
    fn features(&self) -> &'static [&'static str] {
        &[]
    }
    fn load(&mut self, p: &LoadParams) -> Result<LoadResult, HandlerError>;
    fn screenshot(&mut self, p: &ScreenshotParams) -> Result<ScreenshotResult, HandlerError>;
    fn visibility(&mut self, p: &SelectorParams) -> Result<VisibilityResult, HandlerError>;
    fn bounding_box(&mut self, p: &SelectorParams) -> Result<BoundingBoxResult, HandlerError>;
    /// 描画と撮影の大きさを変える（`RENDER-8`・TASK-133・MS-12）。params は検証済み。既定は `unsupported`。
    fn set_viewport(&mut self, _p: &ViewportParams) -> Result<(), HandlerError> {
        Err(HandlerError(ErrorKind::Unsupported))
    }
    /// 主フレームの DOM の取得（操作モードだけ。設計 §14.3）。`capabilities` に載せない
    /// ハンドラへはサーバーが渡さないため、既定は `unsupported`。
    fn dom_snapshot(&mut self) -> Result<DomSnapshotResult, HandlerError> {
        Err(HandlerError(ErrorKind::Unsupported))
    }
    /// 直前の `dom_snapshot`・`inspect_dom` の成功を取り消す（応答が上限を超えて `too_large` に差し替えたときに
    /// サーバーが呼ぶ。返していない取得の要素を `act` で操作させない〔設計 §14.3〕。返していない検査の後に
    /// `load_frozen` のページを撮らせない）。既定は何もしない。
    fn discard_snapshot(&mut self) {}
    /// 要求の入口（検証の結果を見てハンドラを呼ぶ前）でサーバーが毎回呼ぶ。`method` は検証を通った要求のメソッド
    /// （通らなければ `None`）。`load_frozen` のページを閉じる 1 か所（設計 `cdp-screenshot-frozen-render.md`「撮る流れ」の 9）。
    /// 既定は何もしない。
    fn begin_request(&mut self, _method: Option<Method>) {}
    /// `load_frozen` のページの要素の並びを読む（設計 `cdp-screenshot-frozen-render.md` の流れ 6）。既定は `unsupported`。
    fn inspect_dom(&mut self) -> Result<InspectDomResult, HandlerError> {
        Err(HandlerError(ErrorKind::Unsupported))
    }
    /// `load_frozen` のページの要素を測る（設計 `cdp-element-screenshot.md`「測る口」）。成功は、測る前も後も文書番号が
    /// `doc_seq` だったことを表す。既定は `unsupported`。
    fn measure_frozen(
        &mut self,
        _doc_seq: u64,
        _scroll: Option<[u64; 2]>,
    ) -> Result<Measured, HandlerError> {
        Err(HandlerError(ErrorKind::Unsupported))
    }
    /// 操作（操作モードだけ。設計 §14.4）。既定は `unsupported`。
    fn act(&mut self, _p: &ActParams) -> Result<ActResult, HandlerError> {
        Err(HandlerError(ErrorKind::Unsupported))
    }
    /// 今のページの Cookie を返す（操作モードだけ。`PROF-7`・TASK-139）。既定は `unsupported`。
    fn page_cookies(&mut self) -> Result<PageCookiesResult, HandlerError> {
        Err(HandlerError(ErrorKind::Unsupported))
    }
    /// 本体の写しを、ページのスクリプトを止めた新しい WebView に描く（TASK-135・設計 `cdp-screenshot-frozen-render.md`）。
    /// 成功は文書番号（`doc_seq`）。既定は `unsupported`。
    fn load_frozen(&mut self, _p: &LoadFrozenParams) -> Result<u64, HandlerError> {
        Err(HandlerError(ErrorKind::Unsupported))
    }
    /// 待機（操作モードだけ。`AISNAP-18`・TASK-129・MS-11。設計 §14.5）。既定は `unsupported`（`ServoHandler` はまだ実装しない）。
    fn wait(&mut self, _p: &WaitParams) -> Result<WaitResult, HandlerError> {
        Err(HandlerError(ErrorKind::Unsupported))
    }
    /// 次の要求を待つ間に [`IDLE_INTERVAL`] ごとに呼ばれる（`ServoHandler` はイベントループを 1 回回し、ページから
    /// 始まる遷移・取得を進める。#1708）。待たずに戻ること。既定は何もしない。
    fn idle(&mut self) {}
}

/// 全メソッドを `unsupported` で拒否するスタブ（サーバーループの単体テスト専用）。
///
/// 将来仕様: 実ハンドラは `page::ServoHandler`（全メソッド実装済み）。
/// Servo を使うハンドラに置き換える（`RENDER-3`・`RENDER-4`）。それまで成功を装わず、
/// `hello.capabilities` にも載せない（`REPAIR-3`・`SEC-2`）。
#[cfg(test)]
pub(crate) struct UnimplementedHandler;

#[cfg(test)]
impl Handler for UnimplementedHandler {
    fn capabilities(&self) -> &'static [Method] {
        &[]
    }
    fn load(&mut self, _p: &LoadParams) -> Result<LoadResult, HandlerError> {
        Err(HandlerError(ErrorKind::Unsupported))
    }
    fn screenshot(&mut self, _p: &ScreenshotParams) -> Result<ScreenshotResult, HandlerError> {
        Err(HandlerError(ErrorKind::Unsupported))
    }
    fn visibility(&mut self, _p: &SelectorParams) -> Result<VisibilityResult, HandlerError> {
        Err(HandlerError(ErrorKind::Unsupported))
    }
    fn bounding_box(&mut self, _p: &SelectorParams) -> Result<BoundingBoxResult, HandlerError> {
        Err(HandlerError(ErrorKind::Unsupported))
    }
}

/// `serve` の終了理由。`main` が終了コードへ対応づける。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ServeOutcome {
    /// `shutdown` 要求を処理して終了した。
    Shutdown,
    /// フレーム境界で入力が閉じられた。
    InputClosed,
    /// プロトコル違反（応答なしで終了。理由は固定の英語文字列）。
    ProtocolViolation(&'static str),
    /// 読み書きの失敗（EPIPE 等）。
    Io(IoErrorKind),
}

enum FrameError {
    Violation(&'static str),
    Io(IoErrorKind),
}

/// 1 フレームを読む。境界での EOF は `Ok(None)`。長さは本体を読む前に検証する（確保前検証）。
fn read_frame<R: Read>(r: &mut R, max: usize) -> Result<Option<Vec<u8>>, FrameError> {
    let mut header = [0u8; 4];
    let mut got = 0usize;
    while got < header.len() {
        let Some(buf) = header.get_mut(got..) else {
            break;
        };
        match r.read(buf) {
            Ok(0) if got == 0 => return Ok(None),
            Ok(0) => return Err(FrameError::Violation("truncated frame header")),
            Ok(n) => got += n,
            Err(e) if e.kind() == IoErrorKind::Interrupted => {}
            Err(e) => return Err(FrameError::Io(e.kind())),
        }
    }
    let len = usize::try_from(u32::from_le_bytes(header))
        .map_err(|_| FrameError::Violation("frame length exceeds limit"))?;
    if len == 0 {
        return Err(FrameError::Violation("frame length is zero"));
    }
    if len > max {
        return Err(FrameError::Violation("frame length exceeds limit"));
    }
    let mut body = Vec::with_capacity(len);
    r.take(len as u64)
        .read_to_end(&mut body)
        .map_err(|e| FrameError::Io(e.kind()))?;
    if body.len() != len {
        return Err(FrameError::Violation("truncated frame body"));
    }
    Ok(Some(body))
}

/// 読み取り専用スレッドを起こし、読んだフレームを 1 件ずつ渡す受け口を返す。EOF・違反・読み取りの失敗を渡したら
/// 終わる。容量 0 のため、先読みは渡す前の 1 件まで（応答の前に次の要求を処理しない）。受け口が捨てられた後は
/// 次に渡すときに終わり、stdin の読み取りで止まっていればプロセスの終了で消える。
type FrameResult = Result<Option<Vec<u8>>, FrameError>;

fn spawn_reader<R: Read + Send + 'static>(
    mut r: R,
    max: usize,
) -> std::io::Result<mpsc::Receiver<FrameResult>> {
    let (tx, rx) = mpsc::sync_channel(0);
    std::thread::Builder::new()
        .name("frame-reader".into())
        .spawn(move || {
            loop {
                let frame = read_frame(&mut r, max);
                let last = !matches!(frame, Ok(Some(_)));
                if tx.send(frame).is_err() || last {
                    break;
                }
            }
        })?;
    Ok(rx)
}

/// 次のフレームを待つ。待つ間は [`Handler::idle`] を回す。
fn next_frame<H: Handler>(rx: &mpsc::Receiver<FrameResult>, h: &mut H) -> FrameResult {
    loop {
        match rx.recv_timeout(IDLE_INTERVAL) {
            Ok(f) => return f,
            Err(RecvTimeoutError::Timeout) => h.idle(),
            // 読み取りスレッドが結果を渡さずに消えた（panic）。
            Err(RecvTimeoutError::Disconnected) => return Err(FrameError::Io(IoErrorKind::Other)),
        }
    }
}

/// 1 フレームを書いて flush する。上限超過は書く前に `Violation` で返す。
fn write_frame<W: Write>(w: &mut W, body: &[u8], limit: usize) -> Result<(), FrameError> {
    if body.len() > limit {
        return Err(FrameError::Violation("frame exceeds size limit"));
    }
    let len =
        u32::try_from(body.len()).map_err(|_| FrameError::Violation("frame exceeds size limit"))?;
    w.write_all(&len.to_le_bytes())
        .and_then(|()| w.write_all(body))
        .and_then(|()| w.flush())
        .map_err(|e| FrameError::Io(e.kind()))
}

fn io_outcome(e: FrameError) -> ServeOutcome {
    match e {
        FrameError::Violation(m) => ServeOutcome::ProtocolViolation(m),
        FrameError::Io(k) => ServeOutcome::Io(k),
    }
}

fn hello_message(caps: &[Method], features: &[&str]) -> Value {
    let mut msg = hello_base(caps, features);
    // 操作モードの上限は、そのメソッドを載せるホストだけが申告する（設計 §14.1・§14.6）。
    if caps.contains(&Method::DomSnapshot)
        && let Some(limits) = msg
            .pointer_mut("/data/limits")
            .and_then(Value::as_object_mut)
    {
        limits.insert(
            "dom_snapshot_html_bytes".into(),
            MAX_DOM_SNAPSHOT_HTML_BYTES.into(),
        );
        limits.insert(
            "dom_snapshot_frame_bytes".into(),
            MAX_DOM_SNAPSHOT_FRAME_BYTES.into(),
        );
        limits.insert(
            "dom_snapshot_timeout_ms".into(),
            DOM_SNAPSHOT_TIMEOUT_MS.into(),
        );
    }
    if caps.contains(&Method::Act)
        && let Some(limits) = msg
            .pointer_mut("/data/limits")
            .and_then(Value::as_object_mut)
    {
        limits.insert("act_timeout_ms".into(), ACT_TIMEOUT_MS.into());
        limits.insert("fill_text_bytes".into(), MAX_FILL_TEXT_BYTES.into());
    }
    if caps.contains(&Method::Wait)
        && let Some(limits) = msg
            .pointer_mut("/data/limits")
            .and_then(Value::as_object_mut)
    {
        limits.insert("wait_timeout_max_ms".into(), WAIT_TIMEOUT_MAX_MS.into());
    }
    if caps.contains(&Method::LoadFrozen)
        && let Some(limits) = msg
            .pointer_mut("/data/limits")
            .and_then(Value::as_object_mut)
    {
        limits.insert(
            "load_frozen_html_bytes".into(),
            MAX_LOAD_FROZEN_HTML_BYTES.into(),
        );
        limits.insert(
            "load_frozen_frame_bytes".into(),
            MAX_LOAD_FROZEN_FRAME_BYTES.into(),
        );
    }
    if caps.contains(&Method::InspectDom)
        && let Some(limits) = msg
            .pointer_mut("/data/limits")
            .and_then(Value::as_object_mut)
    {
        limits.insert(
            "inspect_dom_frame_bytes".into(),
            MAX_INSPECT_DOM_FRAME_BYTES.into(),
        );
        limits.insert(
            "inspect_dom_timeout_ms".into(),
            DOM_SNAPSHOT_TIMEOUT_MS.into(),
        );
    }
    msg
}

fn hello_base(caps: &[Method], features: &[&str]) -> Value {
    let mut capabilities: Vec<&str> = caps
        .iter()
        .filter(|m| **m != Method::Shutdown)
        .map(|m| m.as_str())
        .collect();
    capabilities.push(Method::Shutdown.as_str());
    capabilities.extend_from_slice(features);
    json!({
        "v": 1,
        "event": "hello",
        "data": {
            "host_version": env!("CARGO_PKG_VERSION"),
            "servo_version": SERVO_VERSION,
            "protocol": { "min": 1, "max": 1 },
            "capabilities": capabilities,
            "limits": {
                "request_frame_bytes": MAX_REQUEST_FRAME_BYTES,
                "response_frame_bytes": MAX_RESPONSE_FRAME_BYTES,
                "hello_frame_bytes": MAX_HELLO_FRAME_BYTES,
                "screenshot_frame_bytes": MAX_SCREENSHOT_FRAME_BYTES,
                "url_bytes": MAX_URL_BYTES,
                "selector_bytes": MAX_SELECTOR_BYTES,
                "error_message_bytes": MAX_ERROR_MESSAGE_BYTES,
                "max_in_flight": 1,
                "handshake_timeout_ms": 10_000,
                "load_timeout_default_ms": LOAD_TIMEOUT_DEFAULT_MS,
                "load_timeout_max_ms": LOAD_TIMEOUT_MAX_MS,
                "screenshot_timeout_ms": SCREENSHOT_TIMEOUT_MS,
                "query_timeout_ms": QUERY_TIMEOUT_MS,
                "shutdown_grace_ms": 3_000
            }
        }
    })
}

fn ok_response(id: u64, result: Value) -> Value {
    json!({ "v": 1, "id": id, "result": result })
}

fn error_response(id: u64, kind: ErrorKind) -> Value {
    json!({ "v": 1, "id": id, "error": { "kind": kind.as_str(), "message": kind.message() } })
}

/// 検証済みの要求をハンドラへ渡し、応答値とログ用の結果 kind（成功は `ok`）を返す。
fn dispatch<H: Handler>(h: &mut H, id: u64, req: &Request) -> (Value, &'static str) {
    let result = match req {
        Request::Load(p) => h.load(p).map(|r| {
            let mut v = json!({ "final_url": r.final_url });
            if let Some(status) = r.status {
                v["status"] = status.into();
            }
            if let Some(page) = &r.page {
                v["page"] = page.to_json();
            }
            v
        }),
        Request::Screenshot(p) => h.screenshot(p).map(|r| {
            json!({ "format": "png", "width": r.width, "height": r.height, "data_base64": r.data_base64 })
        }),
        Request::Visibility(p) => h.visibility(p).map(|r| match r.reason {
            Some(reason) if !r.visible => json!({ "visible": false, "reason": reason }),
            _ => json!({ "visible": r.visible }),
        }),
        Request::BoundingBox(p) => h
            .bounding_box(p)
            .map(|r| json!({ "x": r.x, "y": r.y, "width": r.width, "height": r.height })),
        Request::SetViewport(p) => h.set_viewport(p).map(|()| json!({})),
        Request::DomSnapshot => h.dom_snapshot().map(|r| {
            json!({
                "page": r.page.to_json(),
                "url": r.url,
                "html": r.html,
                "element_count": r.element_count,
                "snapshot": r.snapshot,
                "excluded": { "iframes": r.iframes, "shadow_roots": r.shadow_roots },
                "redacted": r.redacted,
                "sensitive": { "remembered": r.sensitive.remembered, "nodes": r.sensitive.nodes },
            })
        }),
        Request::Act(p) => h
            .act(p)
            .map(|r| json!({ "page": r.page.to_json(), "navigated": r.navigated })),
        Request::Wait(p) => h.wait(p).map(|r| json!({ "page": r.page.to_json() })),
        Request::PageCookies => h.page_cookies().and_then(|r| {
            if r.cookies.len() > MAX_PAGE_COOKIES
                || r.cookies.iter().any(|c| c.len() > MAX_PAGE_COOKIE_BYTES)
            {
                return Err(HandlerError(ErrorKind::TooLarge));
            }
            Ok(json!({ "page": r.page.to_json(), "url": r.url, "cookies": r.cookies }))
        }),
        Request::LoadFrozen(p) => h.load_frozen(p).map(|doc_seq| json!({ "doc_seq": doc_seq })),
        Request::InspectDom => h.inspect_dom().map(|r| {
            let elements: Vec<Value> = r
                .elements
                .into_iter()
                .map(|e| json!({ "ns": e.ns, "name": e.name, "attrs": e.attrs }))
                .collect();
            json!({
                "doc_seq": r.doc_seq,
                "elements": elements,
                "frames": r.frames,
                "shadow_roots": r.shadow_roots,
            })
        }),
        Request::MeasureFrozen { doc_seq, scroll } => h.measure_frozen(*doc_seq, *scroll).map(|r| {
            let styles: Vec<Value> = r
                .styles
                .into_iter()
                .map(|s| {
                    json!({
                        "display": s.display,
                        "visibility": s.visibility,
                        "cursor": s.cursor,
                        "edges": s.edges,
                    })
                })
                .collect();
            let elements: Vec<Value> = r
                .elements
                .into_iter()
                .map(|e| match e.rect {
                    Some([x, y, w, h]) => json!([e.style, x, y, w, h]),
                    None => json!([e.style]),
                })
                .collect();
            let mut result = json!({ "doc_seq": doc_seq, "styles": styles, "elements": elements });
            if let Some(scroll) = r.scroll {
                result["scroll"] = json!(scroll);
            }
            if let Some(size) = r.document_size {
                result["document_size"] = json!(size);
            }
            result
        }),
        // shutdown は serve が処理する。ここへ来た場合は成功を装わず内部エラーにする。
        Request::Shutdown => Err(HandlerError(ErrorKind::Internal)),
    };
    match result {
        Ok(v) => (ok_response(id, v), "ok"),
        Err(HandlerError(kind)) => (error_response(id, kind), kind.as_str()),
    }
}

/// `label`（検証済みのメソッド名）が `hello.capabilities` に載るか。`shutdown` は常に載る。
fn is_advertised(caps: &[Method], label: &str) -> bool {
    label == Method::Shutdown.as_str() || caps.iter().any(|m| m.as_str() == label)
}

/// ログ 1 行を stderr 側のライタへ書く（失敗は無視。ログのために処理を止めない）。
fn log_line(log: &mut impl Write, line: std::fmt::Arguments<'_>) {
    let _ = writeln!(log, "{line}");
    let _ = log.flush();
}

/// stdio サーバーループ。`hello` を最初の 1 フレームとして送り、要求を 1 件ずつ処理する。
///
/// 戻り値が終了理由。違反時は応答を返さない。`log` へは要求ごとのメソッド名・`id`・結果の
/// kind・所要時間と終了理由だけを書く（URL・セレクタ・params は出さない）。
pub(crate) fn serve<R: Read + Send + 'static, W: Write, H: Handler>(
    r: R,
    mut w: W,
    h: &mut H,
    log: &mut impl Write,
) -> ServeOutcome {
    let outcome = serve_inner(r, &mut w, h, log);
    match &outcome {
        ServeOutcome::Shutdown => log_line(log, format_args!("host stopping: shutdown requested")),
        ServeOutcome::InputClosed => log_line(log, format_args!("host stopping: input closed")),
        ServeOutcome::ProtocolViolation(reason) => {
            log_line(log, format_args!("protocol violation: {reason}"));
        }
        ServeOutcome::Io(kind) => log_line(log, format_args!("host stopping: i/o error {kind:?}")),
    }
    outcome
}

fn serve_inner<R: Read + Send + 'static, W: Write, H: Handler>(
    r: R,
    w: &mut W,
    h: &mut H,
    log: &mut impl Write,
) -> ServeOutcome {
    log_line(log, format_args!("host started"));
    let hello = match serde_json::to_vec(&hello_message(h.capabilities(), h.features())) {
        Ok(b) => b,
        Err(_) => return ServeOutcome::ProtocolViolation("hello encoding failed"),
    };
    if let Err(e) = write_frame(w, &hello, MAX_HELLO_FRAME_BYTES) {
        return io_outcome(e);
    }
    // `load_frozen` を載せるホストだけが大きいフレームを受ける（読む前に長さで検証する。超えた分は下で違反にする）。
    let max_frame = if h.capabilities().contains(&Method::LoadFrozen) {
        MAX_LOAD_FROZEN_FRAME_BYTES
    } else {
        MAX_REQUEST_FRAME_BYTES
    };
    let rx = match spawn_reader(r, max_frame) {
        Ok(rx) => rx,
        Err(e) => return ServeOutcome::Io(e.kind()),
    };
    loop {
        let frame = match next_frame(&rx, h) {
            Ok(Some(f)) => f,
            Ok(None) => return ServeOutcome::InputClosed,
            Err(e) => return io_outcome(e),
        };
        let started = Instant::now();
        let parsed = match parse_request(&frame) {
            Ok(p) => p,
            Err(reason) => return ServeOutcome::ProtocolViolation(reason),
        };
        // 大きいフレームは `load_frozen` の分だけ（ほかの要求の上限は従来どおり）。
        if frame.len() > MAX_REQUEST_FRAME_BYTES && parsed.label != Method::LoadFrozen.as_str() {
            return ServeOutcome::ProtocolViolation("frame length exceeds limit");
        }
        h.begin_request(
            parsed
                .request
                .is_ok()
                .then(|| Method::from_name(parsed.label))
                .flatten(),
        );
        let (response, limit, kind) = match &parsed.request {
            Err(kind) => (
                error_response(parsed.id, *kind),
                MAX_RESPONSE_FRAME_BYTES,
                kind.as_str(),
            ),
            Ok(Request::Shutdown) => {
                let body = match serde_json::to_vec(&ok_response(parsed.id, json!({}))) {
                    Ok(b) => b,
                    Err(_) => return ServeOutcome::ProtocolViolation("response encoding failed"),
                };
                return match write_frame(w, &body, MAX_RESPONSE_FRAME_BYTES) {
                    Ok(()) => ServeOutcome::Shutdown,
                    Err(e) => io_outcome(e),
                };
            }
            // capabilities に無いメソッドは、実装の有無にかかわらず unsupported（操作モードのメソッドを
            // `--interactive` でないホストで受けない。設計 §14.1）。
            Ok(_) if !is_advertised(h.capabilities(), parsed.label) => (
                error_response(parsed.id, ErrorKind::Unsupported),
                MAX_RESPONSE_FRAME_BYTES,
                ErrorKind::Unsupported.as_str(),
            ),
            Ok(req) => {
                let limit = match req {
                    Request::Screenshot(_) => MAX_SCREENSHOT_FRAME_BYTES,
                    Request::DomSnapshot => MAX_DOM_SNAPSHOT_FRAME_BYTES,
                    Request::InspectDom | Request::MeasureFrozen { .. } => {
                        MAX_INSPECT_DOM_FRAME_BYTES
                    }
                    _ => MAX_RESPONSE_FRAME_BYTES,
                };
                let (resp, kind) = dispatch(h, parsed.id, req);
                (resp, limit, kind)
            }
        };
        let mut body = match serde_json::to_vec(&response) {
            Ok(b) => b,
            Err(_) => return ServeOutcome::ProtocolViolation("response encoding failed"),
        };
        let mut kind = kind;
        if body.len() > limit {
            // 上限超過の応答は書かず、同じ id のエラーに差し替えてループを続ける。dom_snapshot は
            // 符号化した後のフレーム長で判定する契約のため too_large（切り詰めない。`RENDER-11`）、
            // 他は想定外の超過として internal。
            log_line(log, format_args!("response exceeded size limit"));
            let replaced = if [
                Method::DomSnapshot,
                Method::PageCookies,
                Method::InspectDom,
                Method::MeasureFrozen,
            ]
            .iter()
            .any(|m| m.as_str() == parsed.label)
            {
                h.discard_snapshot();
                ErrorKind::TooLarge
            } else {
                ErrorKind::Internal
            };
            kind = replaced.as_str();
            body = match serde_json::to_vec(&error_response(parsed.id, replaced)) {
                Ok(b) => b,
                Err(_) => return ServeOutcome::ProtocolViolation("response encoding failed"),
            };
        }
        if let Err(e) = write_frame(w, &body, limit) {
            return io_outcome(e);
        }
        log_line(
            log,
            format_args!(
                "request method={} id={} result={} elapsed_ms={}",
                parsed.label,
                parsed.id,
                kind,
                started.elapsed().as_millis()
            ),
        );
    }
}

#[cfg(test)]
mod tests;
