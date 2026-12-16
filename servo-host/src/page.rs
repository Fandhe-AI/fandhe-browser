//! Servo ホストの WebView 生成・ナビゲーション・post-load フレーム待機と、`load` ハンドラ。
//!
//! 役割: `engine` が作った Servo 上で WebView を 1 枚生成し、読み込み完了と最初の描画フレームを
//! 期限付きで待つ層（`RENDER-3`・`RENDER-4`・TASK-38.2。設計 §2.2・§2.4・§2.5）。呼び出し元は `server` のディスパッチ
//! （[`ServoHandler`] 経由）と `main` の `--selftest`（低レベルの [`navigate`]）。この層が保持する現在ページの上で、
//! スクリーンショット（TASK-38.3）は `WebView::take_screenshot`、可視性・境界ボックス（TASK-38.4）は
//! `WebView::evaluate_javascript` を期限付きで待ち、PNG 化は `screenshot`、スクリプト生成と結果解釈は `layout` に任せる。
//! 操作モード（`--interactive`。TASK-122・設計 §14）では DOM の取得（`dom_snapshot`。直列化は `dom`）も同じ経路で行い、
//! ページ識別子（起動ごとの `session` と文書番号 `doc_seq`）を持つ。`doc_seq` は `load`・URL 変更の通知・新しい文書の
//! 読み込みの開始で上げる。操作（`act`）も同じ現在ページの上で行う（TASK-126・MS-11。スクリプトは `act`、クリックの判定は
//! WebDriver の命令〔`servo-base` の受け口〕。設計 §14.4）。`wait` は未実装で capabilities に載せない（`AISNAP-18`・TASK-129・MS-11）。
//! 静的モードの `load_frozen`（TASK-135・`CDP-8`）は、主フレームの文書を本体の写しに差し替え、CSP の `sandbox` で
//! ページのスクリプトを止めた新しい WebView を作る（[`FrozenDoc`]。設計 `cdp-screenshot-frozen-render.md`）。
//!
//! 待機の方針: 条件は「`LoadStatus::Complete` かつ受信フレーム数が 1 以上」。Complete より前に届いたフレームも数え、
//! 「Complete より後の新しいフレーム」は要求しない（静的ページでは来ないことがある）。`notify_new_frame_ready` では
//! 必ず `WebView::paint()` を呼ぶ（呼ばないとフレームが進まない。TASK-36）。JS の評価でフレームを起こす手法は使わない
//! （ページ状態を書き換えるため）。`SoftwareRenderingContext` では `show()` を呼ばずにフレームが届く。
//! 制約: HTTP ステータスは Servo 0.7.0 の埋め込み API から取得できないため `None` を返す（固定値で成功を装わない。
//! `REPAIR-3`・`REPAIR-4`）。標準出力へは書かず、ログに URL・タイトル・クラッシュ理由を出さない（機密を含みうる。設計 §2.1）。

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::time::{Duration, Instant};

use servo::{
    CookieSource, InputEvent, InputEventId, InputEventResult, JSValue, JavaScriptEvaluationError,
    Key, KeyState, KeyboardEvent, LoadStatus, MouseButton, MouseButtonAction, MouseButtonEvent,
    MouseMoveEvent, RgbaImage, ScreenshotCaptureError, ServoUrl, WebDriverCommandMsg,
    WebDriverScriptCommand, WebResourceLoad, WebResourceResponse, WebView, WebViewBuilder,
    WebViewDelegate, WebViewPoint,
};
use servo_base::generic_channel::{TryReceiveError, channel, oneshot};
use servo_base::id::BrowsingContextId;

use crate::act::{self, ExpectOutcome};
use crate::engine::VIEWPORT;

use crate::dom;
use crate::engine::{Engine, LoopbackProxy};
use crate::layout;
use crate::screenshot::{self, SCREENSHOT_TIMEOUT};
use crate::sensitive::SensitiveElements;
use crate::server::{
    ACT_TIMEOUT_MS, ActParams, ActResult, Action, BoundingBoxResult, DOM_SNAPSHOT_TIMEOUT_MS,
    DomSnapshotResult, ErrorKind, Handler, HandlerError, InspectDomResult, LOAD_TIMEOUT_DEFAULT_MS,
    LoadFrozenParams, LoadParams, LoadResult, MAX_PAGE_COOKIE_BYTES, MAX_PAGE_COOKIES,
    MAX_URL_BYTES, Measured, Method, PageCookiesResult, PageInfo, QUERY_TIMEOUT_MS,
    ScreenshotParams, ScreenshotResult, SelectorParams, ViewportParams, VisibilityResult,
    is_valid_url,
};

/// イベントループのポーリング間隔（ビジーループにしない）。
const POLL_INTERVAL: Duration = Duration::from_millis(5);
/// Complete 到達後に最初のフレームを待つ上限（全体の期限と小さい方を採る。`RENDER-4`）。
const POST_LOAD_FRAME_WAIT_MAX: Duration = Duration::from_secs(10);

/// Servo が組み込みのエラーページに付けるタイトル（ネットワークエラー・証明書エラー）。
const ERROR_PAGE_TITLES: [&str; 2] = ["Error loading page", "Certificate error"];

/// 操作モードの条件の確認の式（SEC-5）。`load` の後と `dom_snapshot` で同じ定数を使う。
const WEBDRIVER_CHECK_SCRIPT: &str = "navigator.webdriver===true";

/// ページ層の失敗。`server::ErrorKind` への対応は [`PageError::kind`] に置く。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) enum PageError {
    /// URL が許可規則（http / https のみ・userinfo なし）に合わない。
    InvalidUrl,
    /// 期限内に読み込みまたは最初のフレームが完了しなかった。
    Timeout,
    /// ナビゲーションが失敗した（エラーページ・不正な最終 URL）。
    LoadFailed,
    /// ページのプロセスがクラッシュした。
    Crashed,
    /// Servo の生成に失敗した（再生成は不可。設計 §2.7）。
    Engine,
    /// 描画結果の取得に失敗した（コンテキストからの読み出し失敗）。
    Capture,
    /// スクリプト評価が失敗した（コンパイル・実行・シリアライズ）。
    Script,
    /// 評価の時点で主フレームの文書が無い（遷移で文書が入れ替わる途中。ページは持つ。[`eval_error`]）。
    /// `dom_snapshot`・`visibility`・`bounding_box` は期限内で取り直し、取り直さない呼び出し元は `internal`。
    DocumentGone,
    /// 操作モードで、主フレームの `navigator.webdriver` が `true` でない（SEC-5。ページを破棄する）。
    WebdriverUnset,
    /// 主フレームの URL が http / https でない（`about:blank` へ移った後など。ページは持つ）。
    InvalidState,
    /// 全ページ撮影の大きさが上限を超えた（描画先を伸ばす前に断る。切り詰めない。`RENDER-9`）。
    TooLarge,
    /// 要素か写しの位置の理由で撮影を断った（一致なし・大きさ 0・上限超え・位置のずれ等。kind をそのまま返す。`RENDER-9`・TASK-134）。
    Element(ErrorKind),
}

impl PageError {
    fn kind(self) -> ErrorKind {
        match self {
            Self::InvalidUrl => ErrorKind::InvalidParams,
            Self::Timeout => ErrorKind::Timeout,
            Self::LoadFailed | Self::Crashed => ErrorKind::LoadFailed,
            Self::Engine | Self::Capture | Self::Script | Self::DocumentGone => ErrorKind::Internal,
            Self::WebdriverUnset => ErrorKind::Unsupported,
            Self::InvalidState => ErrorKind::InvalidState,
            Self::TooLarge => ErrorKind::TooLarge,
            Self::Element(kind) => kind,
        }
    }
}

/// `poll` が値を返すまでイベントループを回して待つ。`deadline` 超過は `Timeout`、
/// `crashed` が真なら `Crashed`（フレーム・コールバックが来ない場合も待ち続けない。`RENDER-4`）。
///
/// `navigate` と `CurrentPage::capture` が共有する。Servo に依存しない形にして単体テストできる。
fn wait_until<T>(
    deadline: Instant,
    mut poll: impl FnMut() -> Option<T>,
    crashed: impl Fn() -> bool,
    mut spin: impl FnMut(),
) -> Result<T, PageError> {
    loop {
        if let Some(v) = poll() {
            return Ok(v);
        }
        if crashed() {
            return Err(PageError::Crashed);
        }
        if Instant::now() >= deadline {
            return Err(PageError::Timeout);
        }
        spin();
    }
}

/// ページ層の読み込み結果。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) struct PageLoad {
    pub final_url: String,
    /// HTTP ステータス。Servo 0.7.0 では取得できないため常に `None`（`REPAIR-3`・`REPAIR-4`）。
    pub status: Option<u16>,
}

/// フレーム受信とクラッシュを数える delegate。WebView と共有する（`Rc`）。
#[derive(Default)]
struct PageDelegate {
    frames: Cell<u64>,
    crashed: Cell<bool>,
    /// 文書番号（`doc_seq`）。[`ServoHandler`] と共有し、WebView を作り直しても続けて数える（設計 §14.2）。
    doc_seq: Rc<Cell<u64>>,
    /// 送ったがまだ処理の済んでいない入力イベント（`act` が処理の完了を待つ。TASK-126）。
    pending_inputs: RefCell<HashSet<InputEventId>>,
    /// `act` の間に、ページから始まる遷移を許可したか（`navigated` の判定で読み込みの開始まで待つ。TASK-126）。
    navigation_requested: Cell<bool>,
    /// `act` の間に、扱わない要求（新しいウィンドウ・ファイル選択）が来たか（`unsupported` で返す。設計 §14.4）。
    unsupported_requested: Cell<bool>,
    /// WebView を作った時の描画の大きさ（`set_viewport`）。ページから見える画面の値（`screen.*`）をこれにする。
    viewport: (u32, u32),
    /// `load_frozen` で作ったページの写し。`Some` の WebView は主フレームの文書を写しに差し替え、遷移をすべて断る。
    frozen: Option<FrozenDoc>,
}

/// `load_frozen` の写し（設計 `cdp-screenshot-frozen-render.md` の流れ 5・T-9・TASK-135・`CDP-8`）。
pub(crate) struct FrozenDoc {
    /// 読み込む URL（fragment を外した形）。主フレームの最初の要求がこれと一致したときだけ写しを返す。
    url: ServoUrl,
    /// まだ返していない写しの HTML。返したら `None` にする（返したかの印を兼ねる。T-9）。
    html: RefCell<Option<Vec<u8>>>,
}

/// 写しの応答ヘッダ。`sandbox` に `allow-scripts` を付けないことでページのスクリプト（classic・module・
/// イベントハンドラ属性）を一度も走らせない。charset は `<meta charset>` より先に採られ、本体と同じ UTF-8 で読ませる（T-12）。
const FROZEN_CONTENT_TYPE: &str = "text/html; charset=utf-8";
const FROZEN_CSP: &str = "sandbox allow-same-origin";

impl FrozenDoc {
    /// 主フレームの文書の要求に答える。`url` と一致する最初の要求だけに写しとヘッダを返し、それ以外
    /// （2 回目以降・一致しない URL）は空の応答で終える。主フレームの要求をホストが取りに行くことはない（S-2）。
    /// ヘッダを作れなければ写しを返さない（印が立たず `load_frozen` は失敗する。fail-closed）。
    /// Servo は差し替えの前に HSTS を当てるため、HSTS で https に上がる http の `url` は一致せず `load_failed` になる
    /// （本物の文書は読まない側に倒れる）。
    fn serve(&self, load: WebResourceLoad) {
        let req = load.request();
        let mut url = req.url.clone();
        url.set_fragment(None);
        let mut resp = WebResourceResponse::new(req.url.clone().into_url());
        let headers = (FROZEN_CONTENT_TYPE.parse(), FROZEN_CSP.parse());
        let html = match headers {
            (Ok(ct), Ok(csp)) if url == self.url => {
                resp.headers.insert("content-type", ct);
                resp.headers.insert("content-security-policy", csp);
                self.html.borrow_mut().take()
            }
            _ => None,
        };
        match html {
            Some(html) => {
                let mut i = load.intercept(resp);
                i.send_body_data(html);
                i.finish();
            }
            None => load
                .intercept(WebResourceResponse::new(url.into_url()))
                .finish(),
        }
    }
}

/// ページから始まる遷移を許すか。`load_frozen` のページは常に断る（`meta refresh`・フォーム・リンクで
/// スクリプトの動く本物の文書へ移らせない。S-2・T-9）。それ以外は [`crate::guard::navigation_allowed`]。
fn navigation_permitted(frozen: bool, url: &str) -> bool {
    !frozen && crate::guard::navigation_allowed(url)
}

/// `load_frozen` のページで、要求を通信に出さず空の応答で終えるか（S-2・T-10・`CDP-8`）。
/// Servo 0.9.0 は `<link rel=icon>` の無い http(s) の文書で同じ origin の `/favicon.ico` を自ら取りに行き
/// （servo/servo#49513）、止める pref は無い。写しの撮影で対象へ Cookie と写しの URL の Referer 付きの
/// 新しい通信を出さないため、写しの URL と同じ origin の `/favicon.ico` の画像の要求を塞ぐ。
/// 要求から自動取得と明示の参照は見分けられないため、写しのページが同じ URL を `<img>`・CSS で明示しても描かれない。
fn frozen_blocks(frozen_url: Option<&ServoUrl>, req: &servo::WebResourceRequest) -> bool {
    frozen_url.is_some_and(|doc| {
        !req.is_for_main_frame
            && req.destination.as_str() == "image"
            && req.url.path() == "/favicon.ico"
            && req.url.query().is_none()
            && req.url.origin() == doc.origin()
    })
}

impl PageDelegate {
    fn bump_doc_seq(&self) {
        self.doc_seq.set(self.doc_seq.get().saturating_add(1));
    }
}

impl WebViewDelegate for PageDelegate {
    fn notify_new_frame_ready(&self, webview: WebView) {
        self.frames.set(self.frames.get().saturating_add(1));
        // paint() を呼ばないとフレームが進まない（TASK-36）。
        webview.paint();
    }

    fn load_web_resource(&self, _webview: WebView, load: servo::WebResourceLoad) {
        // 読み込み先を許可リストで制限する（RENDER-3・SEC-2）。`load_frozen` のページの主フレームの文書だけは写しに差し替える。
        match &self.frozen {
            Some(frozen) if load.request().is_for_main_frame => frozen.serve(load),
            Some(frozen) if frozen_blocks(Some(&frozen.url), load.request()) => {
                let url = load.request().url.clone().into_url();
                load.intercept(WebResourceResponse::new(url)).finish();
            }
            _ => crate::guard::check(load),
        }
    }

    fn request_navigation(&self, _webview: WebView, request: servo::NavigationRequest) {
        // ページから始まる遷移の scheme を絞る（RENDER-10・TASK-120）。既定（drop）は許可になるため、
        // 許可・拒否を必ず明示する（fail-closed）。
        if navigation_permitted(self.frozen.is_some(), request.url.as_str()) {
            self.navigation_requested.set(true);
            request.allow();
        } else {
            request.deny();
        }
    }

    fn notify_url_changed(&self, _webview: WebView, _url: url::Url) {
        // 同じ文書の中の変更（`pushState`・`replaceState`・hash）でも上げる。
        self.bump_doc_seq();
    }

    fn notify_load_status_changed(&self, _webview: WebView, status: LoadStatus) {
        // 新しい文書の読み込みの開始（スクリプト起点の遷移・戻る・進む）。初回の読み込みは `Started` が
        // 来ないため、`ServoHandler::load_page` が別に上げる。
        if status == LoadStatus::Started {
            self.bump_doc_seq();
        }
    }

    fn request_create_new(&self, _parent: WebView, _request: servo::CreateNewWebViewRequest) {
        // 新しいウィンドウは作らない（要求は捨てると拒否になる。ページから見ると `window.open` が `null`）。
        self.unsupported_requested.set(true);
    }

    fn show_embedder_control(&self, _webview: WebView, control: servo::EmbedderControl) {
        // ファイル選択は扱わない（捨てると「選ばなかった」になる）。`select` の選択肢・IME・ダイアログは既定の
        // まま捨てる。
        if matches!(control, servo::EmbedderControl::FilePicker(_)) {
            self.unsupported_requested.set(true);
        }
    }

    fn notify_input_event_handled(
        &self,
        _webview: WebView,
        event_id: InputEventId,
        _result: InputEventResult,
    ) {
        self.pending_inputs.borrow_mut().remove(&event_id);
    }

    /// 画面（`screen.width`・`availWidth`・`outerWidth` 等）を描画の大きさと同じにし、原点に置く。未実装だと
    /// `screen.*` が 0 になり、実描画と食い違う（決定記録 2026-11-25-device-metrics-exception・`RENDER-8`・`SEC-2`）。
    /// ページがある間は大きさが変わらないため（`set_viewport` が断る）、WebView を作った時の値で足りる。
    fn screen_geometry(&self, _webview: WebView) -> Option<servo::ScreenGeometry> {
        let (w, h) = self.viewport;
        let size = servo::DeviceIntSize::new(i32::try_from(w).ok()?, i32::try_from(h).ok()?);
        Some(servo::ScreenGeometry {
            size,
            available_size: size,
            window_rect: servo::DeviceIntRect::from_size(size),
        })
    }

    fn notify_crashed(&self, _webview: WebView, _reason: String, _backtrace: Option<String>) {
        // 理由と backtrace は URL 等の機密を含みうるため記録しない。
        self.crashed.set(true);
    }
}

/// 現在ページ。WebView は Engine より先に drop する必要がある（所有側のフィールド順で担保）。
pub(crate) struct CurrentPage {
    webview: WebView,
    delegate: Rc<PageDelegate>,
}

impl CurrentPage {
    /// 現在のビューポート全体を `deadline` まで待って取得する（`take_screenshot`。TASK-38.3）。
    ///
    /// コールバックが来ない場合も `deadline` で `Timeout` を返す。
    fn capture(&self, engine: &Engine, deadline: Instant) -> Result<RgbaImage, PageError> {
        let slot: Rc<Cell<Option<Result<RgbaImage, ScreenshotCaptureError>>>> =
            Rc::new(Cell::new(None));
        let writer = slot.clone();
        self.webview
            .take_screenshot(None, move |r| writer.set(Some(r)));
        let result = wait_until(
            deadline,
            || slot.take(),
            || self.delegate.crashed.get(),
            || {
                engine.servo().spin_event_loop();
                std::thread::sleep(POLL_INTERVAL);
            },
        )?;
        result.map_err(|e| match e {
            ScreenshotCaptureError::WebViewDoesNotExist => PageError::Crashed,
            _ => PageError::Capture,
        })
    }

    /// ページ全体を撮る（`RENDER-9`・TASK-134・MS-12）。`take_screenshot` の矩形は描画先に丸められるため、描画先の高さを
    /// 文書の高さまで一時的に伸ばして撮り、元の大きさ `viewport` へ戻す（試作 `docs/design/servo-interactive-poc.md`）。
    /// 幅は変えない（幅を変えるとレイアウトが組み直され、描画の大きさで見た姿と違う画像になるため。横にはみ出した部分は写らない）。
    /// 大きさは伸ばす前に上限で検査し、超えたら `TooLarge`。撮る間はページから見える `innerHeight`・`vh` が伸びた
    /// 高さになり（`screen.*` は変えない）、`vh` で高さを決める要素・`position: fixed` の要素は伸びた高さで写る（既知の制約）。
    /// 伸ばす・戻すの指示は、撮影・評価の要求と同じ順で Servo の各スレッドへ届くため、撮影は伸びた後、後の要求は戻った後を見る。
    fn capture_full_page(
        &self,
        engine: &Engine,
        viewport: (u32, u32),
        deadline: Instant,
    ) -> Result<RgbaImage, PageError> {
        let value = self.evaluate(engine, layout::PAGE_HEIGHT_SCRIPT.to_owned(), deadline)?;
        let height = layout::parse_page_height(value).map_err(|_| PageError::Script)?;
        let size = screenshot::full_page_size(viewport, height).ok_or(PageError::TooLarge)?;
        self.capture_resized(engine, viewport, size, deadline)
    }

    /// 要素を撮る（`RENDER-9`・TASK-134・MS-12）。`script`（`layout::bounding_box_script`）で境界ボックスを測り、
    /// [`screenshot::element_clip`] で範囲を決めてから、下へはみ出す分だけ描画先を伸ばして撮り、切り出す
    /// （伸ばし方と既知の制約は [`Self::capture_full_page`] と同じ）。一致なしは `not_found`、大きさ 0・写る部分なしは
    /// `not_actionable`、上限超えは `too_large`（伸ばす前に断る）。測った後に要素が動いた分は追わない。
    fn capture_element(
        &self,
        engine: &Engine,
        viewport: (u32, u32),
        script: String,
        deadline: Instant,
    ) -> Result<RgbaImage, PageError> {
        let value = query_rounds(
            || (self.delegate.crashed.get(), Instant::now() >= deadline),
            || self.evaluate(engine, script.clone(), deadline),
        )?;
        let b = layout::parse_bounding_box(value).map_err(|e| PageError::Element(e.kind()))?;
        self.capture_clip(engine, viewport, (b.x, b.y, b.width, b.height), deadline)
    }

    /// 写しを `to` へ動かし（`None` なら動かさず）、実際の位置を返す（#1874・`CDP-8`）。
    fn scroll(
        &self,
        engine: &Engine,
        to: Option<[u64; 2]>,
        deadline: Instant,
    ) -> Result<[f64; 2], PageError> {
        let value = self.evaluate(engine, dom::scroll_script(to), deadline)?;
        dom::parse_scroll(&value).map_err(|e| PageError::Element(e.kind()))
    }

    /// 範囲 `rect`（ビューポート相対の CSS px）を撮る。丸め・はみ出し・上限は [`screenshot::element_clip`]。ページの値は
    /// 読まないため、画像の大きさは `rect` と描画の大きさだけで決まる。
    fn capture_clip(
        &self,
        engine: &Engine,
        viewport: (u32, u32),
        rect: (f64, f64, f64, f64),
        deadline: Instant,
    ) -> Result<RgbaImage, PageError> {
        let clip = screenshot::element_clip(viewport, rect).map_err(PageError::Element)?;
        let image =
            self.capture_resized(engine, viewport, (viewport.0, clip.canvas_height), deadline)?;
        Ok(image::imageops::crop_imm(&image, clip.x, clip.y, clip.width, clip.height).to_image())
    }

    /// `load` のページの範囲 `rect`（文書の左上からの CSS px）を撮る（CLI の `screenshot --clip`。`RENDER-9`・TASK-134）。
    /// [`Self::capture_full_page`] と同じ大きさで描いてから切り出す（下端固定の要素なども全ページの画像の同じ範囲と一致させる）。
    /// - 負・全ページの画像からのはみ出しは `invalid_params`。丸めと大きさ 0 は [`screenshot::element_clip`]
    /// - 範囲の下端か全ページの大きさが上限を超えれば、描画先を伸ばす前に `too_large`
    /// - スクロールしたページは表示範囲の原点が文書の左上でないため `invalid_state`
    fn capture_page_clip(
        &self,
        engine: &Engine,
        viewport: (u32, u32),
        rect: (f64, f64, f64, f64),
        deadline: Instant,
    ) -> Result<RgbaImage, PageError> {
        let (x, y, width, height) = rect;
        let outside = PageError::Element(ErrorKind::InvalidParams);
        if x < 0.0 || y < 0.0 || x + width > f64::from(viewport.0) {
            return Err(outside);
        }
        let clip = screenshot::element_clip(viewport, rect).map_err(PageError::Element)?;
        let scrolled = self.evaluate(engine, "scrollX!==0||scrollY!==0".to_owned(), deadline)?;
        if !matches!(scrolled, JSValue::Boolean(false)) {
            return Err(PageError::Element(ErrorKind::ScrolledPage));
        }
        let value = self.evaluate(engine, layout::PAGE_HEIGHT_SCRIPT.to_owned(), deadline)?;
        let page = layout::parse_page_height(value).map_err(|_| PageError::Script)?;
        let size = screenshot::full_page_size(viewport, page).ok_or(PageError::TooLarge)?;
        if y + height > f64::from(size.1) {
            return Err(outside);
        }
        let image = self.capture_resized(engine, viewport, size, deadline)?;
        Ok(image::imageops::crop_imm(&image, clip.x, clip.y, clip.width, clip.height).to_image())
    }

    /// 描画先を `size` に伸ばして撮り、`viewport` へ戻す（`size == viewport` なら伸ばさない）。撮れた画像が `size` と違えば
    /// 違う範囲の画像を返さず `Capture`。
    fn capture_resized(
        &self,
        engine: &Engine,
        viewport: (u32, u32),
        size: (u32, u32),
        deadline: Instant,
    ) -> Result<RgbaImage, PageError> {
        if size == viewport {
            return self.capture(engine, deadline);
        }
        self.webview.resize(size.into());
        let shot = self.capture(engine, deadline);
        // 失敗しても戻す（後の要求とページから見える大きさを `set_viewport` の値に揃える）。
        self.webview.resize(viewport.into());
        let image = shot?;
        // 伸ばした大きさで撮れていなければ、違う範囲の画像を返さない。
        if (image.width(), image.height()) != size {
            return Err(PageError::Capture);
        }
        Ok(image)
    }

    /// 操作モードの条件の確認（SEC-5・TASK-127）: 主フレームで
    /// `navigator.webdriver === true` でなければ [`PageError::WebdriverUnset`]。
    ///
    /// 文書の最初に走らせる定義（`engine::NAVIGATOR_WEBDRIVER_SCRIPT`）は、Servo では `head` 要素が文書に
    /// 入った時点で走るため、`head` の無い XML の文書には入らない。そうした文書では操作モードを使わせない。
    /// ページが `navigator` の個体を上書きした場合も同じく断る（偽る方向には働かない）。
    fn check_webdriver(&self, engine: &Engine, deadline: Instant) -> Result<(), PageError> {
        match self.evaluate(engine, WEBDRIVER_CHECK_SCRIPT.to_owned(), deadline)? {
            JSValue::Boolean(true) => Ok(()),
            _ => Err(PageError::WebdriverUnset),
        }
    }

    /// 読み取り専用スクリプトを `deadline` まで待って評価する（`evaluate_javascript`。TASK-38.4）。
    ///
    /// エラー詳細（メッセージ・スタック）はセレクタ等を含みうるため捨てる。呼び出しごとに新しい
    /// スロットを使い、期限後に届いたコールバックは捨てられたスロットへ書くだけで実害はない。
    fn evaluate(
        &self,
        engine: &Engine,
        script: String,
        deadline: Instant,
    ) -> Result<JSValue, PageError> {
        let slot: Rc<Cell<Option<Result<JSValue, JavaScriptEvaluationError>>>> =
            Rc::new(Cell::new(None));
        let writer = slot.clone();
        self.webview
            .evaluate_javascript(script, move |r| writer.set(Some(r)));
        let result = wait_until(
            deadline,
            || slot.take(),
            || self.delegate.crashed.get(),
            || {
                engine.servo().spin_event_loop();
                std::thread::sleep(POLL_INTERVAL);
            },
        )?;
        result.map_err(eval_error)
    }

    /// 今の URL。http / https でなければ `invalid_state`、長すぎれば `too_large`。
    fn http_url(&self) -> Result<url::Url, ErrorKind> {
        let url = self
            .webview
            .url()
            .filter(|u| matches!(u.scheme(), "http" | "https"))
            .ok_or(ErrorKind::InvalidState)?;
        if url.as_str().len() > MAX_URL_BYTES {
            return Err(ErrorKind::TooLarge);
        }
        Ok(url)
    }
}

/// 評価の失敗の写像。文書が無い評価は [`PageError::DocumentGone`]: Servo 0.8.0 は主フレームの window が無いとき
/// `WebViewNotReady` を返す（`script_thread.rs` の `handle_evaluate_javascript`）。`DocumentNotFound` はいまは WebDriver の
/// 経路だけが返すが、同じ意味のため同じ扱いにする。
fn eval_error(e: JavaScriptEvaluationError) -> PageError {
    match e {
        JavaScriptEvaluationError::WebViewNotReady
        | JavaScriptEvaluationError::DocumentNotFound => PageError::DocumentGone,
        _ => PageError::Script,
    }
}

/// WebView を生成して描画の大きさを `viewport` にし、`Complete` と最初のフレームを `deadline` まで待つ。
///
/// URL の scheme 検証はしない（`--selftest` の `data:` を通すため）。外部入力の経路
/// （[`ServoHandler`]）は呼び出し前に必ず検証すること。
pub(crate) fn navigate(
    engine: &Engine,
    url: ServoUrl,
    deadline: Instant,
    doc_seq: Rc<Cell<u64>>,
    viewport: (u32, u32),
    frozen: Option<FrozenDoc>,
) -> Result<CurrentPage, PageError> {
    let delegate = Rc::new(PageDelegate {
        doc_seq,
        viewport,
        frozen,
        ..PageDelegate::default()
    });
    // 画面の大きさ（CSS の `device-width`・`device-height`）は WebView を作った時の描画先の大きさで決まり、
    // 後から変える公開 API が無い（Servo 0.8.0）。作る前に描画先を合わせ、`innerWidth` と食い違わせない
    // （決定記録 2026-11-25-device-metrics-exception）。描画先だけを直接変えると Servo の描画側と食い違うため、
    // 空の WebView 越しに変える。
    if engine.rendering_context().size2d().to_tuple() != viewport {
        WebViewBuilder::new(engine.servo(), engine.rendering_context())
            .build()
            .resize(viewport.into());
    }
    let webview = WebViewBuilder::new(engine.servo(), engine.rendering_context())
        .delegate(delegate.clone())
        .user_content_manager(engine.user_content_manager())
        .url(url.into_url())
        .build();

    let spin = || {
        engine.servo().spin_event_loop();
        std::thread::sleep(POLL_INTERVAL);
    };
    let crashed = || delegate.crashed.get();
    wait_until(
        deadline,
        || (webview.load_status() == LoadStatus::Complete).then_some(()),
        crashed,
        spin,
    )?;
    // Complete より前に届いたフレームも数える。上限は全体の期限と専用上限の小さい方。
    let frame_deadline = deadline.min(Instant::now() + POST_LOAD_FRAME_WAIT_MAX);
    wait_until(
        frame_deadline,
        || (delegate.frames.get() > 0).then_some(()),
        crashed,
        spin,
    )?;
    // コンテキストに最新フレームが描かれた状態を保証する。
    webview.paint();
    Ok(CurrentPage { webview, delegate })
}

/// ホストの起動ごとに変わる値（32 桁の 16 進）。`RandomState` の鍵は OS の乱数から作られるため、
/// 起動ごとに変わる（予測できないことは求めない。設計 §14.2）。依存を足さずに作る。
fn new_session() -> String {
    use std::hash::{BuildHasher, Hasher};
    let part = || {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(0);
        h.finish()
    };
    format!("{:016x}{:016x}", part(), part())
}

/// Servo 組み込みのエラーページのタイトルか。
///
/// ヒューリスティックで、ページ側が同じタイトルを付けると `load_failed` に倒れる（fail-closed）。
/// 将来仕様: Servo がナビゲーション失敗を通知する API を出したらそれへ置き換える（`REPAIR-3`）。
fn is_error_page_title(title: Option<&str>) -> bool {
    title.is_some_and(|t| ERROR_PAGE_TITLES.contains(&t))
}

/// `server::Handler` の実装。Engine は最初の `load` で遅延生成する。
///
/// 呼び出し元は `main` の `--stdio`。hello 送信後に Servo を起動するため、ハンドシェイクの
/// 10 秒制約に影響しない（`new` は何も起動しない）。
pub(crate) struct ServoHandler {
    // 宣言順が drop 順: WebView を Engine（Servo）より先に破棄する。入れ替えないこと。
    page: Option<CurrentPage>,
    /// 入口で `page` から取り出した `load_frozen` のページ。直後の撮影だけが使い、次の要求の入口で必ず捨てる
    /// （[`Handler::begin_request`]）。`engine` より先に宣言する（drop 順）。
    frozen_shot: Option<CurrentPage>,
    engine: Option<Engine>,
    /// 生成に失敗済み。Servo は 1 プロセス 1 回のため再試行しない（親がプロセスを作り直す）。
    engine_failed: bool,
    /// egress プロキシの場所。`Engine` 生成時に Servo の proxy pref へ渡す。
    proxy: Option<LoopbackProxy>,
    /// 操作モード（`--interactive`）。真のときだけ `dom_snapshot` を載せ、`load` に `page` を返す（設計 §14.1）。
    interactive: bool,
    /// ホストの起動ごとに変わる値（設計 §14.2）。
    session: String,
    /// 文書番号。delegate と共有する。
    doc_seq: Rc<Cell<u64>>,
    /// 最新の `dom_snapshot` の識別子の通し番号。
    snapshot_seq: u64,
    /// 最新の `dom_snapshot` の対応（番号 → 要素 ID）。文書が変わる `load` で捨てる。
    snapshot: Option<Snapshot>,
    /// 描画と撮影の大きさ（`set_viewport`。既定は [`VIEWPORT`]）。次の `load` からも使う（`RENDER-8`・TASK-133・MS-12）。
    viewport: (u32, u32),
    /// `sensitive` の `fill` をした要素（`AISNAP-17`）。`load` で忘れ、ページから始まる遷移では忘れない。
    sensitive: SensitiveElements,
}

/// `dom_snapshot` 1 回分の対応。ホストは最新の 1 件だけを持つ（設計 §14.4）。
struct Snapshot {
    /// `act` の `snapshot` と照合する識別子。
    id: String,
    /// 取得した文書の番号。`act` は現在の番号と違えば `stale`（取得の後に遷移・URL の変更があった。
    /// 確かめていない文書へ操作を届けない。SEC-5）。
    doc_seq: u64,
    /// 番号の順の要素 ID（`JSValue::Element`）。`act` が照合と WebDriver の命令に使う。
    element_ids: Vec<String>,
}

/// `act` の対象の要素 ID。最新の取得の識別子が `id` で、取得した文書の番号が現在の番号 `doc_seq` のときだけ返す
/// （取得の後に遷移・URL の変更があった取得の要素へは、現在のページ識別子と組んでも操作を届けない。SEC-5・TASK-126・MS-11）。
fn snapshot_element<'a>(
    latest: Option<&'a Snapshot>,
    id: &str,
    doc_seq: u64,
    node: usize,
) -> Option<&'a String> {
    latest
        .filter(|s| s.id == id && s.doc_seq == doc_seq)
        .and_then(|s| s.element_ids.get(node))
}

/// `dom_snapshot` で評価する式。操作モードの条件の確認（[`WEBDRIVER_CHECK_SCRIPT`]）と直列化を同じ 1 回の評価で
/// 行う。答えは、通れば直列化の結果、通らなければ遷移の途中か（真偽値）。
/// 根の要素が無いことも途中に数える（Servo 0.8.0 は本文の最初の塊が届くまで、新しい文書を `readyState` が `complete`・
/// 根の要素なしで置く）。
fn snapshot_script() -> String {
    format!(
        "{WEBDRIVER_CHECK_SCRIPT}?{}:(document.readyState==='loading'||document.documentElement===null)",
        dom::serialize_script()
    )
}

/// 取得の関所。評価の前と後で同じものを呼び、停止 > 期限 > URL が対象外 の順で最初の 1 つを返す（設計 §14.3）。
/// `http` は停止・期限に当たらなかったときだけ呼ぶ。
fn checkpoint(crashed: bool, expired: bool, http: impl FnOnce() -> bool) -> Result<(), PageError> {
    if crashed {
        Err(PageError::Crashed)
    } else if expired {
        Err(PageError::Timeout)
    } else if !http() {
        Err(PageError::InvalidState)
    } else {
        Ok(())
    }
}

/// `page_cookies` の待ちの結果を、応答とページを閉じるかに分ける。`waited` の中の `None` は上限超え、`same_doc` は
/// 待つ前と後で文書番号が同じか（違えば別のページの Cookie として渡さない。`PROF-7`）。
fn cookies_outcome<T>(
    waited: Result<Option<T>, PageError>,
    same_doc: bool,
) -> (Result<T, ErrorKind>, bool) {
    match waited {
        Err(e) => (Err(e.kind()), e == PageError::Crashed),
        Ok(_) if !same_doc => (Err(ErrorKind::Stale), false),
        Ok(cookies) => (cookies.ok_or(ErrorKind::TooLarge), false),
    }
}

/// `dom_snapshot` の周回: 関所 → [`snapshot_script`] の評価 1 回 → 関所 → 答えの扱い を繰り返す（設計 §14.3）。
///
/// 返すのは「確認を通り、評価の間に文書番号が変わらなかった」答えと、その番号だけ。通っても通らなくても番号が
/// 進んでいれば取り直す（どの文書の答えか分からない）。番号が同じで通らなければ `WebdriverUnset`。遷移の途中
/// （`true`）と文書が消えた評価は、番号によらず期限内で取り直す。途中かの答えはページの自己申告で、
/// 待つか断るかの選び分けにだけ使い、通す根拠には使わない（偽っても期限で `timeout`）。`stopped` は (停止したか, 期限を過ぎたか)。
/// `is_http` は文書番号が前に見た時から変わったときだけ呼ぶ（Servo の `WebView::url()` は呼ぶたびに URL を複製する。
/// URL が変われば通知が来て文書番号が進む）。Servo に依存しない形にして総当たりで試す。
fn snapshot_rounds(
    stopped: impl Fn() -> (bool, bool),
    is_http: impl Fn() -> bool,
    doc_seq: impl Fn() -> u64,
    mut eval: impl FnMut() -> Result<JSValue, PageError>,
) -> Result<(JSValue, u64), PageError> {
    let mut http_seen = None;
    let mut gate = || {
        let ((crashed, expired), seq) = (stopped(), doc_seq());
        checkpoint(crashed, expired, || http_seen == Some(seq) || is_http())?;
        http_seen = Some(seq);
        Ok(())
    };
    loop {
        let before = doc_seq();
        gate()?;
        let answer = eval();
        gate()?;
        let same = doc_seq() == before;
        match answer {
            Ok(JSValue::Boolean(false)) if same => return Err(PageError::WebdriverUnset),
            Ok(JSValue::Boolean(_)) | Err(PageError::DocumentGone) => {}
            Ok(v) if same => return Ok((v, before)),
            Ok(_) => {}
            Err(e) => return Err(e),
        }
    }
}

/// `visibility`・`bounding_box` の周回: 関所（停止 > 期限）→ 評価 1 回 を、文書が無い評価（遷移の入れ替わりの途中）の
/// 間だけ繰り返す。他の答えはそのまま返す。読み取りだけで確認（SEC-5）をせず、通す条件を持たない（§14.3）。
/// `stopped` は (停止したか, 期限を過ぎたか)。Servo に依存しない形にして単体で試す。
fn query_rounds(
    stopped: impl Fn() -> (bool, bool),
    mut eval: impl FnMut() -> Result<JSValue, PageError>,
) -> Result<JSValue, PageError> {
    loop {
        let (crashed, expired) = stopped();
        checkpoint(crashed, expired, || true)?;
        match eval() {
            Err(PageError::DocumentGone) => {}
            r => return r,
        }
    }
}

impl ServoHandler {
    pub(crate) fn new(proxy: Option<LoopbackProxy>, interactive: bool) -> Self {
        Self {
            page: None,
            frozen_shot: None,
            engine: None,
            engine_failed: false,
            proxy,
            interactive,
            session: new_session(),
            doc_seq: Rc::default(),
            snapshot_seq: 0,
            snapshot: None,
            viewport: VIEWPORT,
            sensitive: SensitiveElements::default(),
        }
    }

    fn page_info(&self) -> PageInfo {
        PageInfo {
            session: self.session.clone(),
            doc_seq: self.doc_seq.get(),
        }
    }

    fn ensure_engine(&mut self) -> Result<(), PageError> {
        if self.engine.is_some() {
            return Ok(());
        }
        if self.engine_failed {
            return Err(PageError::Engine);
        }
        match Engine::new(self.proxy) {
            Ok(e) => {
                self.engine = Some(e);
                Ok(())
            }
            Err(_) => {
                self.engine_failed = true;
                Err(PageError::Engine)
            }
        }
    }

    fn load_page(&mut self, p: &LoadParams) -> Result<PageLoad, PageError> {
        self.open_page(&p.url, p.timeout, None)
    }

    /// 新しい WebView で `url` を開く。`html` があれば主フレームの文書をその写しに差し替える（`load_frozen`）。
    /// 写しのページは、写しを返したこと（T-9）と、最後の URL が fragment を外した `url` のままであることを確かめる。
    /// どちらでも失敗したら WebView は保持せず閉じる（設計の流れ 9）。
    fn open_page(
        &mut self,
        url: &str,
        timeout: Duration,
        html: Option<Vec<u8>>,
    ) -> Result<PageLoad, PageError> {
        // 失敗しても現在のページは捨てる（クライアントと同じ意味論）。`load` は常に新しい文書なので
        // 文書番号を上げ、前の `dom_snapshot` の対応も捨てる（設計 §14.2）。
        self.page = None;
        self.snapshot = None;
        self.sensitive.clear();
        self.doc_seq.set(self.doc_seq.get().saturating_add(1));
        // 入口（request.rs）に加えてホスト側でも再検証する（二重化。SSRF）。
        if !is_valid_url(url) {
            return Err(PageError::InvalidUrl);
        }
        let mut url = ServoUrl::parse(url).map_err(|_| PageError::InvalidUrl)?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(PageError::InvalidUrl);
        }
        let frozen = html.map(|html| {
            // 位置 0 から描くため fragment を外す（設計「表示範囲と全ページ」）。
            url.set_fragment(None);
            FrozenDoc {
                url: url.clone(),
                html: RefCell::new(Some(html)),
            }
        });
        let deadline = Instant::now() + timeout;
        self.ensure_engine()?;
        let engine = self.engine.as_ref().ok_or(PageError::Engine)?;
        let page = navigate(
            engine,
            url,
            deadline,
            self.doc_seq.clone(),
            self.viewport,
            frozen,
        )?;
        if page.delegate.crashed.get() {
            return Err(PageError::Crashed);
        }
        if is_error_page_title(page.webview.page_title().as_deref()) {
            return Err(PageError::LoadFailed);
        }
        let final_url = page
            .webview
            .url()
            .map(|u| u.to_string())
            .ok_or(PageError::LoadFailed)?;
        // リダイレクト後に許可外の URL へ移った場合も切り詰めず拒否する。
        if !is_valid_url(&final_url) {
            return Err(PageError::LoadFailed);
        }
        if let Some(frozen) = &page.delegate.frozen
            && (frozen.html.borrow().is_some() || final_url != frozen.url.as_str())
        {
            return Err(PageError::LoadFailed);
        }
        if self.interactive {
            page.check_webdriver(engine, deadline)?;
        }
        self.page = Some(page);
        Ok(PageLoad {
            final_url,
            status: None,
        })
    }
}

impl Handler for ServoHandler {
    fn features(&self) -> &'static [&'static str] {
        use crate::server::{
            MEASURE_FROZEN_SCROLL, SCREENSHOT_CLIP, SCREENSHOT_ELEMENT, SCREENSHOT_FULL_PAGE,
            SCREENSHOT_PAGE_CLIP, SCREENSHOT_SCROLL,
        };
        if self.interactive {
            &[SCREENSHOT_FULL_PAGE, SCREENSHOT_ELEMENT]
        } else {
            &[
                SCREENSHOT_FULL_PAGE,
                SCREENSHOT_ELEMENT,
                SCREENSHOT_CLIP,
                SCREENSHOT_PAGE_CLIP,
                SCREENSHOT_SCROLL,
                MEASURE_FROZEN_SCROLL,
            ]
        }
    }

    fn capabilities(&self) -> &'static [Method] {
        if self.interactive {
            &[
                Method::Load,
                Method::Screenshot,
                Method::Visibility,
                Method::BoundingBox,
                Method::SetViewport,
                Method::DomSnapshot,
                Method::Act,
                Method::PageCookies,
            ]
        } else {
            &[
                Method::Load,
                Method::Screenshot,
                Method::Visibility,
                Method::BoundingBox,
                Method::SetViewport,
                Method::LoadFrozen,
                Method::InspectDom,
                Method::MeasureFrozen,
            ]
        }
    }

    fn load(&mut self, p: &LoadParams) -> Result<LoadResult, HandlerError> {
        let page = self.load_page(p).map_err(|e| HandlerError(e.kind()))?;
        Ok(LoadResult {
            final_url: page.final_url,
            status: page.status,
            page: self.interactive.then(|| self.page_info()),
        })
    }

    /// `load_frozen` のページに答えるのは `inspect_dom` と、直後の撮影か測定（`measure_frozen`）だけにする（設計
    /// `cdp-screenshot-frozen-render.md`「撮る流れ」の 6・9）。`inspect_dom` はページを残し（失敗したらハンドラが閉じる）、
    /// 撮影と測定は入口でページから外して終わった後に捨てる。検証より前に外すため、検証で断った要求・ほかの要求（`visibility` など。not_loaded になる）でも閉じる。
    fn begin_request(&mut self, method: Option<Method>) {
        if method == Some(Method::InspectDom) {
            return;
        }
        let frozen = self.page.take_if(|pg| pg.delegate.frozen.is_some());
        self.frozen_shot =
            frozen.filter(|_| matches!(method, Some(Method::Screenshot | Method::MeasureFrozen)));
    }

    /// `load_frozen` のページの要素の並びと、別の文書・開いた shadow root の数を返す（TASK-135・`CDP-8`・設計
    /// `cdp-screenshot-frozen-render.md` の流れ 6・T-3。スクリプトと解釈は `dom`）。ほかのページには `invalid_state`
    /// （ページが動く文書の検査を撮影の許可に使わせない。ページは閉じない）。読む前と後で文書の番号が違えば `stale`。
    /// 失敗したら `load_frozen` のページを閉じる（流れ 9。以後の撮影は not_loaded）。
    fn inspect_dom(&mut self) -> Result<InspectDomResult, HandlerError> {
        let (Some(page), Some(engine)) = (self.page.as_ref(), self.engine.as_ref()) else {
            return Err(HandlerError(ErrorKind::NotLoaded));
        };
        if page.delegate.frozen.is_none() {
            return Err(HandlerError(ErrorKind::NotFrozen));
        }
        let start = self.doc_seq.get();
        let deadline = Instant::now() + Duration::from_millis(DOM_SNAPSHOT_TIMEOUT_MS);
        let result = query_rounds(
            || (page.delegate.crashed.get(), Instant::now() >= deadline),
            || page.evaluate(engine, dom::inspect_script(), deadline),
        )
        .map_err(PageError::kind)
        .and_then(|v| dom::parse_inspected(v).map_err(|e| e.kind()))
        .and_then(|r| {
            if self.doc_seq.get() == start {
                Ok(r)
            } else {
                Err(ErrorKind::Stale)
            }
        });
        match result {
            Ok(r) => Ok(InspectDomResult {
                doc_seq: start,
                elements: r.elements,
                frames: r.frames,
                shadow_roots: r.shadow_roots,
            }),
            Err(kind) => {
                self.page = None;
                Err(HandlerError(kind))
            }
        }
    }

    /// `load_frozen` のページの要素の位置と見た目を測る（TASK-135・`CDP-8`・設計 `cdp-element-screenshot.md`「測る口」。
    /// スクリプトと解釈は `dom`）。撮影と同じく 1 回だけ答え、成否に関わらずそのページを閉じる。ほかのページには
    /// `invalid_state`（閉じない）。測る前と後の文書番号が `doc_seq` と違えば `stale`。`scroll` があれば動かしてから測る。
    fn measure_frozen(
        &mut self,
        doc_seq: u64,
        scroll: Option<[u64; 2]>,
    ) -> Result<Measured, HandlerError> {
        let page = self.frozen_shot.take();
        let (Some(page), Some(engine)) = (page, self.engine.as_ref()) else {
            return Err(HandlerError(match self.page {
                Some(_) => ErrorKind::NotFrozen,
                None => ErrorKind::NotLoaded,
            }));
        };
        let current = || {
            if self.doc_seq.get() == doc_seq {
                Ok(())
            } else {
                Err(HandlerError(ErrorKind::Stale))
            }
        };
        current()?;
        let deadline = Instant::now() + Duration::from_millis(DOM_SNAPSHOT_TIMEOUT_MS);
        let value = query_rounds(
            || (page.delegate.crashed.get(), Instant::now() >= deadline),
            || page.evaluate(engine, dom::measure_script(scroll), deadline),
        )
        .map_err(|e| HandlerError(e.kind()))?;
        let measured = match scroll {
            Some(_) => dom::parse_scrolled_measured(value),
            None => dom::parse_measured(value),
        }
        .map_err(|e| HandlerError(e.kind()))?;
        current()?;
        Ok(measured)
    }

    /// 主フレームの文書を `html` の写しに差し替え、ページのスクリプトを止めて描く（TASK-135・`CDP-8`。設計
    /// `cdp-screenshot-frozen-render.md` の流れ 5）。今のページは閉じる。結果は読み込み後の文書番号。
    /// 静的モードだけ（操作モードの文書は撮らない）。
    fn load_frozen(&mut self, p: &LoadFrozenParams) -> Result<u64, HandlerError> {
        if self.interactive {
            return Err(HandlerError(ErrorKind::Unsupported));
        }
        let timeout = Duration::from_millis(LOAD_TIMEOUT_DEFAULT_MS);
        self.open_page(&p.url, timeout, Some(p.html.as_bytes().to_vec()))
            .map(|_| self.doc_seq.get())
            .map_err(|e| HandlerError(e.kind()))
    }

    /// 描画と撮影の大きさを決める（`RENDER-8`・TASK-133・MS-12）。値は覚えて次の `load` から効かせる。
    /// ページがある間は、今と同じ大きさなら何もせず通し、違えば何も変えずに `invalid_state` で断る。
    /// 画面の大きさ（CSS の `device-width`・`device-height`）は WebView を作った時に決まり、Servo 0.8.0 には
    /// 作った後に揃える公開 API が無いため、今のページを描き直すと `innerWidth` と食い違う（ページから見える値を
    /// 実描画と一致させる条件を破る。決定記録 2026-11-25-device-metrics-exception・`SEC-2`）。
    fn set_viewport(&mut self, p: &ViewportParams) -> Result<(), HandlerError> {
        let size = (p.width, p.height);
        if self.page.is_some() && size != self.viewport {
            return Err(HandlerError(ErrorKind::ViewportInUse));
        }
        self.viewport = size;
        Ok(())
    }

    fn discard_snapshot(&mut self) {
        self.snapshot = None;
        // 返していない `inspect_dom` の後に `load_frozen` のページを撮らせない（流れ 9）。
        self.page.take_if(|pg| pg.delegate.frozen.is_some());
    }

    /// 要求を待つ間もイベントループを回し、ページから始まる遷移・取得を進める（`AISNAP-18` の前提）。
    /// 文書が変われば文書番号が進み、次の取得・操作がそれを見る（`dom_snapshot`・`act` の照合はそのまま）。
    fn idle(&mut self) {
        if let Some(engine) = &self.engine {
            engine.servo().spin_event_loop();
        }
    }

    /// 主フレームの DOM を番号つきの HTML で返す（`RENDER-11`・TASK-122。設計 §14.3）。
    ///
    /// `page` は照合しない（いまの文書を返す。§14.2）。現在の URL が http / https でなければ
    /// `invalid_state`（`about:blank` へ移った後など）。
    fn dom_snapshot(&mut self) -> Result<DomSnapshotResult, HandlerError> {
        // 取得が成功するまで、前の取得の要素も操作させない（`act` は `stale`。失敗の枝ごとに書かない）。
        self.snapshot = None;
        let (Some(page), Some(engine)) = (self.page.as_ref(), self.engine.as_ref()) else {
            return Err(HandlerError(ErrorKind::NotLoaded));
        };
        let http = || {
            page.webview
                .url()
                .is_some_and(|u| matches!(u.scheme(), "http" | "https"))
        };
        // 評価の待ちの間もイベントループが回り、遷移や `pushState` の通知が処理されうる。古い文書の HTML・要素 ID に
        // 新しい URL・番号を付けないよう、評価の間に文書番号が変わった答えは捨てて期限内で取り直す（§14.2・§14.3）。
        let deadline = Instant::now() + Duration::from_millis(DOM_SNAPSHOT_TIMEOUT_MS);
        let rounds = snapshot_rounds(
            || (page.delegate.crashed.get(), Instant::now() >= deadline),
            http,
            || self.doc_seq.get(),
            || page.evaluate(engine, snapshot_script(), deadline),
        );
        let (value, doc_seq) = match rounds {
            Ok(r) => r,
            Err(e) => {
                if matches!(e, PageError::Crashed | PageError::WebdriverUnset) {
                    self.page = None;
                }
                return Err(HandlerError(e.kind()));
            }
        };
        let s = dom::parse_serialized(value).map_err(|e| HandlerError(e.kind()))?;
        // 周回の後はイベントループを回していないため、URL は答えと同じ文書のもの。長さを確かめてから文字列にする。
        let url = String::from(page.http_url().map_err(HandlerError)?);
        self.snapshot_seq = self.snapshot_seq.saturating_add(1);
        let id = format!("s{}", self.snapshot_seq);
        let element_count = s.element_ids.len() as u64;
        let sensitive = self.sensitive.report(&s.element_ids);
        self.snapshot = Some(Snapshot {
            id: id.clone(),
            doc_seq,
            element_ids: s.element_ids,
        });
        Ok(DomSnapshotResult {
            page: PageInfo {
                session: self.session.clone(),
                doc_seq,
            },
            url,
            html: s.html,
            element_count,
            snapshot: id,
            iframes: s.iframes,
            shadow_roots: s.shadow_roots,
            redacted: s.redacted,
            sensitive,
        })
    }

    /// 今のページの URL へ送られる Cookie を返す（`HttpOnly` も含む。`PROF-7`・TASK-139）。値はログ・エラーに出さない。
    /// 待つ間に文書番号が変わったら `stale`（別のページの Cookie として渡さない）。
    fn page_cookies(&mut self) -> Result<PageCookiesResult, HandlerError> {
        let (Some(page), Some(engine)) = (self.page.as_ref(), self.engine.as_ref()) else {
            return Err(HandlerError(ErrorKind::NotLoaded));
        };
        let info = self.page_info();
        let url = page.http_url().map_err(HandlerError)?;
        let slot: Rc<Cell<Option<Option<Vec<String>>>>> = Rc::default();
        let writer = slot.clone();
        engine.servo().site_data_manager().cookies_for_url_async(
            url.clone(),
            CookieSource::HTTP,
            move |cookies| {
                // 文字列に写す前に上限を見る（`Path` などを足した後の長さはサーバーが見る）。
                let fits = cookies.len() <= MAX_PAGE_COOKIES
                    && cookies
                        .iter()
                        .all(|c| c.name().len() + c.value().len() <= MAX_PAGE_COOKIE_BYTES);
                writer.set(Some(
                    fits.then(|| cookies.iter().map(|c| c.to_string()).collect()),
                ));
            },
        );
        let waited = wait_until(
            Instant::now() + Duration::from_millis(QUERY_TIMEOUT_MS),
            || slot.take(),
            || page.delegate.crashed.get(),
            || {
                engine.servo().spin_event_loop();
                std::thread::sleep(POLL_INTERVAL);
            },
        );
        let (result, close) = cookies_outcome(waited, self.doc_seq.get() == info.doc_seq);
        if close {
            self.page = None;
        }
        result
            .map(|cookies| PageCookiesResult {
                page: info,
                url: String::from(url),
                cookies,
            })
            .map_err(HandlerError)
    }

    /// 要素を操作する（`RENDER-10`・TASK-126。設計 §14.4）。
    ///
    /// 検査の順: キーの解釈（`invalid_params`）→ 現在の URL（`invalid_state`）→ `page`・`snapshot`・番号（`stale`）
    /// → `sensitive` の `fill` の要素を覚える → 照合値（`stale`）・`disabled`（`not_actionable`）→ 操作 → 入力の処理の完了。入力文字・キーはログ・エラー・
    /// 応答に出さない（応答は `page` と `navigated` だけ）。人の操作に見せる遅延・軌跡・乱数は入れない（`SEC-2`）。
    /// 期限（[`ACT_TIMEOUT_MS`]）を過ぎたら `timeout`（本体はホストを破棄して `session_lost` にする。§14.6）。
    fn act(&mut self, p: &ActParams) -> Result<ActResult, HandlerError> {
        let key = match &p.action {
            Action::Press { key } => {
                Some(act::parse_key(key).ok_or(HandlerError(ErrorKind::InvalidParams))?)
            }
            _ => None,
        };
        let (Some(page), Some(engine)) = (self.page.as_ref(), self.engine.as_ref()) else {
            return Err(HandlerError(ErrorKind::NotLoaded));
        };
        if page
            .webview
            .url()
            .is_none_or(|u| !matches!(u.scheme(), "http" | "https"))
        {
            return Err(HandlerError(ErrorKind::InvalidState));
        }
        let start = self.doc_seq.get();
        if p.page.session != self.session || p.page.doc_seq != start {
            return Err(HandlerError(ErrorKind::Stale));
        }
        let element = snapshot_element(self.snapshot.as_ref(), &p.snapshot, start, p.node)
            .ok_or(HandlerError(ErrorKind::Stale))?
            .clone();
        // 入力の前に覚える（照合・操作の失敗や期限切れでも、途中まで入力されうるため。本体の印と同じ順）。
        if let Action::Fill {
            sensitive: true, ..
        } = p.action
        {
            self.sensitive.remember(&element);
        }
        let deadline = Instant::now() + Duration::from_millis(ACT_TIMEOUT_MS);
        let result = page.perform(engine, &element, p, key.as_ref(), deadline, start);
        if page.delegate.crashed.get() {
            self.page = None;
            return Err(HandlerError(ErrorKind::LoadFailed));
        }
        if result.is_err()
            && let Action::Fill {
                sensitive: true, ..
            } = p.action
        {
            // フォーカスが移って入力が別の欄へこぼれうるため、どの欄か特定できない数として足す。
            self.sensitive.count_unlocated();
        }
        result.map_err(HandlerError)?;
        Ok(ActResult {
            page: self.page_info(),
            navigated: self.doc_seq.get() != start,
        })
    }

    /// 現在ページのビューポート（既定 1280x800。`set_viewport` で変わる）を PNG の base64 で返す（`RENDER-3`・TASK-38.3）。
    /// `full_page` ならページ全体（幅はビューポートのまま。[`CurrentPage::capture_full_page`]。`RENDER-9`・TASK-134）、
    /// `selector` なら最初の一致要素（[`CurrentPage::capture_element`]）、`clip` ならその範囲（写しは
    /// [`CurrentPage::capture_clip`]、`load` のページは [`CurrentPage::capture_page_clip`]。操作モードのページは受けない）。セレクタの検証を最初に行うため、未ロードでも不正なセレクタは `invalid_params`（`bounding_box` と同じ）。要素の測定と撮影は同じ期限（20 秒）の中で行う。
    fn screenshot(&mut self, p: &ScreenshotParams) -> Result<ScreenshotResult, HandlerError> {
        // `load_frozen` のページは入口で取り出してある（[`Handler::begin_request`]）。戻るときに捨てる。
        let frozen = self.frozen_shot.take();
        let script = p
            .selector
            .as_deref()
            .map(layout::bounding_box_script)
            .transpose()
            .map_err(|e| HandlerError(e.kind()))?;
        let (Some(page), Some(engine)) =
            (frozen.as_ref().or(self.page.as_ref()), self.engine.as_ref())
        else {
            return Err(HandlerError(ErrorKind::NotLoaded));
        };
        // `load_frozen` のページは番号を照合して撮る（読み込みの後に別の文書へ移っていない。T-7・流れ 8）。
        if frozen.is_some() && p.doc_seq.is_none() {
            return Err(HandlerError(ErrorKind::InvalidParams));
        }
        // 動かしてからの撮影は写しだけで受ける（CDP-8）。範囲の撮影は操作モードのページでは受けない（機密の欄。#1951）。
        if frozen.is_none() && p.scroll.is_some() {
            return Err(HandlerError(ErrorKind::NotFrozen));
        }
        if frozen.is_none() && p.clip.is_some() && self.interactive {
            return Err(HandlerError(ErrorKind::ClipInInteractive));
        }
        let start = self.doc_seq.get();
        if p.doc_seq.is_some_and(|seq| seq != start) {
            return Err(HandlerError(ErrorKind::Stale));
        }
        let deadline = Instant::now() + SCREENSHOT_TIMEOUT;
        let is_frozen = frozen.is_some();
        // 描画先を伸ばすと動ける範囲が縮んで位置がずれるため、動かしたときは表示範囲に収まる範囲だけ撮る。
        let vh = f64::from(self.viewport.1);
        if p.scroll.is_some() && p.clip.is_some_and(|(_, y, _, h)| y + h > vh) {
            return Err(HandlerError(ErrorKind::InvalidParams));
        }
        let capture = || match (script, p.clip) {
            (Some(script), _) => page.capture_element(engine, self.viewport, script, deadline),
            (None, Some(rect)) if is_frozen => {
                page.capture_clip(engine, self.viewport, rect, deadline)
            }
            (None, Some(rect)) => page.capture_page_clip(engine, self.viewport, rect, deadline),
            (None, None) if p.full_page => page.capture_full_page(engine, self.viewport, deadline),
            (None, None) => page.capture(engine, deadline),
        };
        let captured = match p.scroll {
            Some(to) => capture_at(to, |to| page.scroll(engine, to, deadline), capture),
            None => capture(),
        };
        // クラッシュしたページは保持しない（以後は not_loaded になる。`run_query` と同じ）。
        if matches!(captured, Err(PageError::Crashed)) {
            self.page = None;
        }
        let image = captured.map_err(|e| HandlerError(e.kind()))?;
        // 撮る間もイベントループが回る。撮った後に番号が進んでいれば、どの文書の画像か決まらないため返さない。
        if p.doc_seq.is_some() && self.doc_seq.get() != start {
            return Err(HandlerError(ErrorKind::Stale));
        }
        screenshot::build_result(image.width(), image.height(), image.as_raw())
            .map_err(|e| HandlerError(e.kind()))
    }

    /// 現在ページで `selector` の最初の一致要素が描画されるかを返す（`RENDER-3`・TASK-38.4）。
    ///
    /// セレクタの検証を最初に行うため、未ロードでも不正なセレクタは `invalid_params`。
    fn visibility(&mut self, p: &SelectorParams) -> Result<VisibilityResult, HandlerError> {
        let script = layout::visibility_script(&p.selector).map_err(|e| HandlerError(e.kind()))?;
        let value = self.run_query(script)?;
        layout::parse_visibility(value).map_err(|e| HandlerError(e.kind()))
    }

    /// 現在ページで `selector` の最初の一致要素の境界ボックスを返す（`RENDER-3`・TASK-38.5）。
    ///
    /// 座標はビューポート相対の CSS px。描画されない要素は (0,0,0,0)（`layout` の `//!` 参照）。
    /// セレクタの検証を最初に行うため、未ロードでも不正なセレクタは `invalid_params`。
    fn bounding_box(&mut self, p: &SelectorParams) -> Result<BoundingBoxResult, HandlerError> {
        let script =
            layout::bounding_box_script(&p.selector).map_err(|e| HandlerError(e.kind()))?;
        let value = self.run_query(script)?;
        layout::parse_bounding_box(value).map_err(|e| HandlerError(e.kind()))
    }
}

/// `to` へ動かしてから撮る。撮る前か撮った後の実際の位置が `to` と違えば、画像を返さず `stale`（撮る間に配置が変わって
/// 位置がずれうる。#1874・`CDP-8`）。`scroll` は [`CurrentPage::scroll`]。
fn capture_at<T>(
    to: [u64; 2],
    scroll: impl Fn(Option<[u64; 2]>) -> Result<[f64; 2], PageError>,
    capture: impl FnOnce() -> Result<T, PageError>,
) -> Result<T, PageError> {
    let check = |target| match scroll(target)? == to.map(|n| n as f64) {
        true => Ok(()),
        false => Err(PageError::Element(ErrorKind::Stale)),
    };
    check(Some(to))?;
    let image = capture()?;
    check(None)?;
    Ok(image)
}

/// 入力イベントの処理が済んでから、遷移の要求の通知を受け取るために回す時間。
const ACT_SETTLE: Duration = Duration::from_millis(100);
/// 遷移の要求を許可した後、新しい文書の読み込みの開始を待つ上限。`act` は読み込みを待たない（設計 §14.6）ため
/// 短く切り、過ぎたらその時点の文書番号で `navigated` を返す（最善努力。応答の遅い遷移・iframe の遷移・
/// 文書のできない応答では偽になりうる）。
const ACT_NAVIGATION_WAIT: Duration = Duration::from_secs(2);

/// WebDriver の命令の答えを 1 回受け取る。まだ来ていなければ `None`、受け口が切れていれば `stale`
/// （閲覧文脈が入れ替わって命令が捨てられた。遷移と重なった場合）。
fn reply<T>(r: Result<T, TryReceiveError>) -> Option<Result<T, ErrorKind>> {
    match r {
        Ok(v) => Some(Ok(v)),
        Err(TryReceiveError::Empty) => None,
        Err(_) => Some(Err(ErrorKind::Stale)),
    }
}

impl CurrentPage {
    /// WebDriver の命令（ページの JS を通らない Rust 側の判定）を送り、`deadline` まで答えを待つ。受け口は
    /// 呼び出し側が `servo-base` の `channel()` で作る（答えの型を命令から推論させ、`ErrorStatus` を名指ししない
    /// ため `webdriver` crate の依存が要らない）。
    fn webdriver<R>(
        &self,
        engine: &Engine,
        deadline: Instant,
        command: WebDriverScriptCommand,
        recv: impl FnMut() -> Option<Result<R, ErrorKind>>,
    ) -> Result<R, ErrorKind> {
        engine
            .servo()
            .execute_webdriver_command(WebDriverCommandMsg::ScriptCommand(
                BrowsingContextId::from(self.webview.id()),
                command,
            ));
        wait_until(
            deadline,
            recv,
            || self.delegate.crashed.get(),
            || {
                engine.servo().spin_event_loop();
                std::thread::sleep(POLL_INTERVAL);
            },
        )
        .map_err(PageError::kind)?
    }

    /// 入力イベントを送り、処理が済んだかを [`PageDelegate::pending_inputs`] で追えるように記録する。
    fn send_input(&self, event: InputEvent) {
        let id = self.webview.notify_input_event(event);
        self.delegate.pending_inputs.borrow_mut().insert(id);
    }

    /// 送った入力イベントの処理がすべて済むまで待つ。その後、遷移の要求が来ていれば新しい文書の読み込みの
    /// 開始（文書番号の更新）まで待ち、来ていなければ要求の通知を受け取る分だけ回す（`navigated` の判定）。
    fn settle(&self, engine: &Engine, deadline: Instant, start: u64) -> Result<(), ErrorKind> {
        let spin = || {
            engine.servo().spin_event_loop();
            std::thread::sleep(POLL_INTERVAL);
        };
        wait_until(
            deadline,
            || {
                self.delegate
                    .pending_inputs
                    .borrow()
                    .is_empty()
                    .then_some(())
            },
            || self.delegate.crashed.get(),
            spin,
        )
        .map_err(PageError::kind)?;
        let until = (Instant::now() + ACT_SETTLE).min(deadline);
        while Instant::now() < until && !self.delegate.navigation_requested.get() {
            spin();
        }
        if self.delegate.navigation_requested.replace(false) {
            let until = (Instant::now() + ACT_NAVIGATION_WAIT).min(deadline);
            while Instant::now() < until
                && self.delegate.doc_seq.get() == start
                && !self.delegate.crashed.get()
            {
                spin();
            }
        }
        Ok(())
    }

    /// クリックしてよいかを WebDriver の `ElementClick` で確かめる（要素を画面に入れ、他の要素〔iframe を含む〕に
    /// 隠れていないことをページが偽れない形で調べる。`option` 以外では副作用はスクロールだけ）。`option` は Servo が
    /// 選択とイベントまで済ませてしまうため `not_actionable`（`select` を使う）。
    fn check_clickable(
        &self,
        engine: &Engine,
        element: &str,
        deadline: Instant,
    ) -> Result<(), ErrorKind> {
        let (tx, rx) = channel().ok_or(ErrorKind::Internal)?;
        let r = self.webdriver(
            engine,
            deadline,
            WebDriverScriptCommand::ElementClick(element.to_owned(), tx),
            || reply(rx.try_recv()),
        )?;
        match r {
            Ok(Some(_)) => Ok(()),
            _ => Err(ErrorKind::NotActionable),
        }
    }

    /// 要素をクリックする（設計 §14.4）。[`Self::check_clickable`] と同じ点（WebDriver の
    /// `GetElementInViewCenterPoint`。最初の矩形を画面で切り取った中心）へ、マウスの入力イベントを送る。
    fn click(&self, engine: &Engine, element: &str, deadline: Instant) -> Result<(), ErrorKind> {
        self.check_clickable(engine, element, deadline)?;
        // 一回限りの受け口は待ち時間つきで受け取れないため、別のスレッドで受けて渡す。
        let (tx, rx) = oneshot().ok_or(ErrorKind::Internal)?;
        let (done, got) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .spawn(move || {
                let _ = done.send(rx.recv().ok());
            })
            .map_err(|_| ErrorKind::Internal)?;
        let point = self.webdriver(
            engine,
            deadline,
            WebDriverScriptCommand::GetElementInViewCenterPoint(element.to_owned(), tx),
            || match got.try_recv() {
                Ok(Some(v)) => Some(Ok(v)),
                Ok(None) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Some(Err(ErrorKind::Stale))
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
            },
        )?;
        let Ok(Some((x, y))) = point else {
            return Err(ErrorKind::NotActionable);
        };
        let size = self.webview.size();
        if !(0..size.width as i64).contains(&x) || !(0..size.height as i64).contains(&y) {
            return Err(ErrorKind::NotActionable);
        }
        // CSS px の点（`Point2D<f32, CSSPixel>`。euclid は再輸出されないため、再輸出された型から単位を付け替える）。
        let point = WebViewPoint::Page(servo::DevicePoint::new(x as f32, y as f32).cast_unit());
        self.send_input(InputEvent::MouseMove(MouseMoveEvent::new(point)));
        for action in [MouseButtonAction::Down, MouseButtonAction::Up] {
            self.send_input(InputEvent::MouseButton(MouseButtonEvent::new(
                action,
                MouseButton::Primary,
                point,
            )));
        }
        Ok(())
    }

    /// 要素にフォーカスがあるか（WebDriver の `GetActiveElement`。ページの JS を通らない）。
    fn focused(
        &self,
        engine: &Engine,
        element: &str,
        deadline: Instant,
    ) -> Result<bool, ErrorKind> {
        let (tx, rx) = channel().ok_or(ErrorKind::Internal)?;
        let active = self.webdriver(
            engine,
            deadline,
            WebDriverScriptCommand::GetActiveElement(tx),
            || reply(rx.try_recv()),
        )?;
        Ok(active.as_deref() == Some(element))
    }

    /// キーを 1 回押して離す（入力イベント。JS へ連結しない）。
    fn press(&self, key: &Key) {
        for state in [KeyState::Down, KeyState::Up] {
            self.send_input(InputEvent::Keyboard(KeyboardEvent::from_state_and_key(
                state,
                key.clone(),
            )));
        }
    }

    /// `act` の操作の本体。照合 → 操作してよいかの検査 → 操作 → 入力の処理が済むまで待つ（設計 §14.4 の検査の順）。
    /// 副作用（値の消去・選択）は、操作してよいかを確かめてから行う。
    fn perform(
        &self,
        engine: &Engine,
        element: &str,
        p: &ActParams,
        key: Option<&Key>,
        deadline: Instant,
        start: u64,
    ) -> Result<(), ErrorKind> {
        let v = self
            .evaluate(engine, act::expect_script(element, &p.expect), deadline)
            .map_err(PageError::kind)?;
        match act::parse_expect(&v) {
            ExpectOutcome::Ok => {}
            ExpectOutcome::Stale => return Err(ErrorKind::Stale),
            ExpectOutcome::Disabled => return Err(ErrorKind::NotActionable),
        }
        self.delegate.navigation_requested.set(false);
        self.delegate.unsupported_requested.set(false);
        // `option` は WebDriver の `ElementClick` が選択とイベントまで行うため、命令を送る前に断る（`select` は
        // `select` 要素を対象にする）。
        if p.expect.tag == "option" {
            return Err(ErrorKind::NotActionable);
        }
        match &p.action {
            Action::Click => self.click(engine, element, deadline)?,
            Action::Fill { text, .. } => {
                // 操作してよいかを確かめてから既存の値を消し（WebDriver の `ElementClear`。フォーカスが外れる）、
                // クリックでフォーカスを移して 1 文字ずつキーの入力イベントで渡す（JS へ連結しない）。
                self.check_clickable(engine, element, deadline)?;
                let (tx, rx) = channel().ok_or(ErrorKind::Internal)?;
                self.webdriver(
                    engine,
                    deadline,
                    WebDriverScriptCommand::ElementClear(element.to_owned(), tx),
                    || reply(rx.try_recv()),
                )?
                .map_err(|_| ErrorKind::NotActionable)?;
                self.click(engine, element, deadline)?;
                self.settle(engine, deadline, start)?;
                if !self.focused(engine, element, deadline)? {
                    return Err(ErrorKind::NotActionable);
                }
                // 文字はまとめて送る。途中でページがフォーカスを移すと残りは移った先へ入りうる（既知の制約。
                // 1 文字ごとに確かめる形は期限に届くため採らない。設計 §14.4）。
                for ch in text.chars() {
                    self.press(&Key::Character(ch.to_string()));
                }
                self.settle(engine, deadline, start)?;
                if !self.focused(engine, element, deadline)? {
                    return Err(ErrorKind::NotActionable);
                }
            }
            Action::Select { values } => {
                // 操作してよいかを確かめてから、スクリプトで選択肢を設定する（単一選択の `select` は WebDriver の
                // 命令では選べない。`act::select_script`）。
                self.check_clickable(engine, element, deadline)?;
                let v = self
                    .evaluate(engine, act::select_script(element, values), deadline)
                    .map_err(PageError::kind)?;
                match v {
                    JSValue::String(s) if s == "ok" => {}
                    JSValue::String(s) if s == "stale" => return Err(ErrorKind::Stale),
                    JSValue::String(s) if s == "multi" => return Err(ErrorKind::InvalidParams),
                    _ => return Err(ErrorKind::NotActionable),
                }
            }
            Action::Press { .. } => {
                // フォーカスがあっても、隠れた要素へは送らない（操作してよいかを先に確かめる）。フォーカスが無ければ
                // クリックで移す（リンクの遷移・チェックボックスの反転などクリックの副作用も起きる）。
                let key = key.ok_or(ErrorKind::InvalidParams)?;
                self.check_clickable(engine, element, deadline)?;
                if !self.focused(engine, element, deadline)? {
                    self.click(engine, element, deadline)?;
                    self.settle(engine, deadline, start)?;
                    if !self.focused(engine, element, deadline)? {
                        return Err(ErrorKind::NotActionable);
                    }
                }
                self.press(key);
            }
        }
        self.settle(engine, deadline, start)?;
        if self.delegate.unsupported_requested.get() {
            return Err(ErrorKind::Unsupported);
        }
        Ok(())
    }
}

impl ServoHandler {
    /// 要素クエリ用スクリプトを現在ページで 5 秒の期限付きで評価する（visibility・bounding_box 共通。[`query_rounds`]）。
    fn run_query(&mut self, script: String) -> Result<servo::JSValue, HandlerError> {
        let (Some(page), Some(engine)) = (self.page.as_ref(), self.engine.as_ref()) else {
            return Err(HandlerError(ErrorKind::NotLoaded));
        };
        let deadline = Instant::now() + layout::QUERY_TIMEOUT;
        let result = query_rounds(
            || (page.delegate.crashed.get(), Instant::now() >= deadline),
            || page.evaluate(engine, script.clone(), deadline),
        );
        result.map_err(|e| {
            // クラッシュしたページは保持しない（以後は not_loaded になる）。
            if e == PageError::Crashed {
                self.page = None;
            }
            HandlerError(e.kind())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `CDP-8`・S-2: 写しの撮影でだけ、写しと同じ origin の `/favicon.ico` の画像の要求を塞ぐ。
    /// 通常の撮影・主フレーム・画像でない要求・別 origin・別パス・クエリ付きは塞がない。
    #[test]
    fn cdp8_frozen_blocks_only_same_origin_favicon_image() {
        let url = |s: &str| ServoUrl::parse(s).expect("url");
        let req = |u: &str, main: bool, dest: &str| servo::WebResourceRequest {
            // http の型を名指しする依存は持たないため既定値（GET・空のヘッダ）で作る。
            method: Default::default(),
            headers: Default::default(),
            url: url(u),
            destination: dest.parse().ok().expect("destination"),
            referrer_url: None,
            is_for_main_frame: main,
            is_redirect: false,
        };
        let doc = url("https://a.example/p/frozen?x=1");
        let favicon = "https://a.example/favicon.ico";
        assert!(frozen_blocks(Some(&doc), &req(favicon, false, "image")));
        assert!(!frozen_blocks(None, &req(favicon, false, "image")));
        assert!(!frozen_blocks(Some(&doc), &req(favicon, true, "image")));
        assert!(!frozen_blocks(Some(&doc), &req(favicon, false, "style")));
        for other in [
            "https://b.example/favicon.ico",
            "http://a.example/favicon.ico",
            "https://a.example:444/favicon.ico",
            "https://a.example/img/favicon.ico",
            "https://a.example/favicon.ico?v=2",
            "https://a.example/logo.png",
        ] {
            assert!(
                !frozen_blocks(Some(&doc), &req(other, false, "image")),
                "{other}"
            );
        }
    }

    /// SEC-5・TASK-126・MS-11: `act` は最新の取得の識別子と、取得した文書の番号の両方が合うときだけ要素を返す（識別子が合っても、
    /// 取得の後に番号が進んでいれば返さない）。
    #[test]
    fn sec5_snapshot_element_requires_snapshot_doc_seq() {
        let snap = Snapshot {
            id: "s1".into(),
            doc_seq: 3,
            element_ids: vec!["e0".into(), "e1".into()],
        };
        assert_eq!(
            snapshot_element(Some(&snap), "s1", 3, 1).map(String::as_str),
            Some("e1")
        );
        assert_eq!(snapshot_element(Some(&snap), "s1", 4, 1), None);
        assert_eq!(snapshot_element(Some(&snap), "s1", 5, 0), None);
        assert_eq!(snapshot_element(Some(&snap), "s0", 3, 1), None);
        assert_eq!(snapshot_element(Some(&snap), "s1", 3, 2), None);
        assert_eq!(snapshot_element(None, "s1", 3, 0), None);
    }

    /// `CDP-8`・#1874: 撮る前と撮った後の両方の位置が求めたとおりのときだけ画像を返す。動かせなければ撮らない。
    #[test]
    fn cdp8_capture_at_returns_the_image_only_at_the_requested_position() {
        for (before, after, want) in [
            (1200.0, 1200.0, Ok("image")),
            (1200.0, 1199.0, Err(ErrorKind::Stale)),
            (1199.5, 1200.0, Err(ErrorKind::Stale)),
        ] {
            let shot = Cell::new(false);
            let scroll = |to: Option<[u64; 2]>| {
                // 動かすのは撮る前の 1 回だけ。
                assert_eq!(to, (!shot.get()).then_some([0, 1200]));
                Ok([0.0, if shot.get() { after } else { before }])
            };
            let capture = || {
                shot.set(true);
                Ok("image")
            };
            let got = capture_at([0, 1200], scroll, capture).map_err(|e| e.kind());
            assert_eq!((got, shot.get()), (want, before == 1200.0));
        }
    }

    /// RENDER-4: ページ層のエラーはプロトコルの kind へ固定で対応する。
    #[test]
    fn page_error_maps_to_error_kind() {
        assert_eq!(PageError::InvalidUrl.kind(), ErrorKind::InvalidParams);
        assert_eq!(PageError::Timeout.kind(), ErrorKind::Timeout);
        assert_eq!(PageError::LoadFailed.kind(), ErrorKind::LoadFailed);
        assert_eq!(PageError::Crashed.kind(), ErrorKind::LoadFailed);
        assert_eq!(PageError::Engine.kind(), ErrorKind::Internal);
        assert_eq!(PageError::Capture.kind(), ErrorKind::Internal);
        assert_eq!(PageError::Script.kind(), ErrorKind::Internal);
        assert_eq!(PageError::DocumentGone.kind(), ErrorKind::Internal);
        assert_eq!(PageError::WebdriverUnset.kind(), ErrorKind::Unsupported);
        assert_eq!(PageError::InvalidState.kind(), ErrorKind::InvalidState);
        assert_eq!(PageError::TooLarge.kind(), ErrorKind::TooLarge);
        for k in [
            ErrorKind::NotFound,
            ErrorKind::EmptyElement,
            ErrorKind::TooLarge,
        ] {
            assert_eq!(PageError::Element(k).kind(), k);
        }
    }

    /// SEC-5: 取得の式は確認の定数で始まり、通れば直列化、通らなければ遷移の途中かを返す。定数は変えない。
    #[test]
    fn sec5_snapshot_script_starts_with_the_check() {
        assert_eq!(WEBDRIVER_CHECK_SCRIPT, "navigator.webdriver===true");
        assert_eq!(
            snapshot_script(),
            format!(
                "navigator.webdriver===true?{}:(document.readyState==='loading'||document.documentElement===null)",
                dom::serialize_script()
            )
        );
    }

    /// RENDER-4: 文書が無い評価（Servo 0.8.0 は `WebViewNotReady`）は `DocumentGone`（取り直す側）。他は `Script`。
    #[test]
    fn eval_error_maps_missing_document_to_document_gone() {
        use JavaScriptEvaluationError as E;
        assert_eq!(eval_error(E::WebViewNotReady), PageError::DocumentGone);
        assert_eq!(eval_error(E::DocumentNotFound), PageError::DocumentGone);
        assert_eq!(eval_error(E::InternalError), PageError::Script);
        assert_eq!(eval_error(E::CompilationFailure), PageError::Script);
        assert_eq!(eval_error(E::EvaluationFailure(None)), PageError::Script);
    }

    /// RENDER-3・RENDER-4: `visibility`・`bounding_box` は文書が無い評価だけを取り直し、消えたままなら期限で
    /// `Timeout`、停止は `Crashed`（どちらも次の評価を出さない）。他の答えは 1 回で返す。
    #[test]
    fn query_rounds_retries_only_missing_document() {
        // 答えが尽きたら期限切れ。`crash` なら 1 回目の評価の後に停止する。戻り値は (結果, 評価の回数)。
        let run = |answers: &[Result<JSValue, PageError>], crash: bool| {
            let n = Cell::new(0);
            let r = query_rounds(
                || (crash && n.get() > 0, n.get() >= answers.len()),
                || {
                    n.set(n.get() + 1);
                    answers[n.get() - 1].clone()
                },
            );
            (r, n.get())
        };
        let (gone, ok) = (Err(PageError::DocumentGone), Ok(JSValue::Boolean(true)));
        assert_eq!(
            run(&[gone.clone(), gone.clone(), ok.clone()], false),
            (ok.clone(), 3)
        );
        for e in [PageError::Script, PageError::Timeout, PageError::Crashed] {
            assert_eq!(run(&[Err(e), ok.clone()], false), (Err(e), 1), "{e:?}");
        }
        assert_eq!(
            run(&[gone.clone(), ok.clone()], true),
            (Err(PageError::Crashed), 1)
        );
        assert_eq!(run(&[gone], false), (Err(PageError::Timeout), 1));
    }

    /// RENDER-11: 関所は 停止 > 期限 > URL が対象外 の順。
    #[test]
    fn checkpoint_order() {
        assert_eq!(
            checkpoint(true, true, || unreachable!()),
            Err(PageError::Crashed)
        );
        assert_eq!(
            checkpoint(true, false, || unreachable!()),
            Err(PageError::Crashed)
        );
        assert_eq!(
            checkpoint(false, true, || unreachable!()),
            Err(PageError::Timeout)
        );
        assert_eq!(
            checkpoint(false, false, || false),
            Err(PageError::InvalidState)
        );
        assert_eq!(checkpoint(false, false, || true), Ok(()));
    }

    /// 評価 1 回分の答え（試験用）。
    #[derive(Clone, Copy, Debug)]
    enum A {
        Pass,
        Loading,
        Fail,
        Gone,
        Script,
        Crash,
        Late,
    }

    /// 1 周の筋書き: 答えと、評価の間に起きること（文書番号が進む・期限が過ぎる・停止の旗）。
    #[derive(Clone, Copy, Debug)]
    struct Round(A, bool, bool, bool);

    /// 筋書きどおりに [`snapshot_rounds`] を回す。筋書きが尽きたら時間切れ。戻り値は (結果, 評価の回数)。
    fn run(rounds: &[Round]) -> (Result<(JSValue, u64), PageError>, usize) {
        run_with(rounds, |_| true)
    }

    /// [`run`] の、文書番号ごとの URL が http / https かを `http` で与える形。
    fn run_with(
        rounds: &[Round],
        http: impl Fn(u64) -> bool,
    ) -> (Result<(JSValue, u64), PageError>, usize) {
        let (seq, crashed, expired, n) = (
            Cell::new(0),
            Cell::new(false),
            Cell::new(false),
            Cell::new(0),
        );
        let r = snapshot_rounds(
            || (crashed.get(), expired.get()),
            || http(seq.get()),
            || seq.get(),
            || {
                assert!(
                    !expired.get() && !crashed.get(),
                    "evaluated after a stop: {rounds:?}"
                );
                let i = n.get();
                n.set(i + 1);
                let Some(&Round(a, advance, expire, crash)) = rounds.get(i) else {
                    expired.set(true);
                    return Err(PageError::Timeout);
                };
                seq.set(seq.get() + u64::from(advance));
                expired.set(expire);
                crashed.set(crash);
                match a {
                    A::Pass => Ok(JSValue::Number(i as f64)),
                    A::Loading => Ok(JSValue::Boolean(true)),
                    A::Fail => Ok(JSValue::Boolean(false)),
                    A::Gone => Err(PageError::DocumentGone),
                    A::Script => Err(PageError::Script),
                    A::Crash => {
                        crashed.set(true);
                        Err(PageError::Crashed)
                    }
                    A::Late => {
                        expired.set(true);
                        Err(PageError::Timeout)
                    }
                }
            },
        );
        (r, n.get().min(rounds.len()))
    }

    /// RENDER-11・SEC-5: 長さ 3 までの全部の筋書きで、成功は「最後の答えが通る・番号が同じ」ときだけで値は
    /// その答えのもの、`WebdriverUnset` は「通らない・番号が同じ」ときだけ、停止は何と重なっても `Crashed`、期限の後は評価しない。
    #[test]
    fn sec5_snapshot_rounds_exhaustive() {
        use A::*;
        let one: Vec<Round> = [Pass, Loading, Fail, Gone, Script, Crash, Late]
            .into_iter()
            .flat_map(|a| (0..8u8).map(move |b| Round(a, b & 1 != 0, b & 2 != 0, b & 4 != 0)))
            .collect();
        let one = &one;
        let seqs = (0..=3u32).flat_map(|len| {
            (0..one.len().pow(len)).map(move |code| {
                let digit = |i: u32| one[code / one.len().pow(i) % one.len()];
                (0..len).map(digit).collect::<Vec<_>>()
            })
        });
        for s in seqs {
            let (r, n) = run(&s);
            let stopped = s[..n].iter().any(|r| r.3 || matches!(r.0, Crash));
            assert_eq!(stopped, r == Err(PageError::Crashed), "{s:?} {r:?}");
            let last = n.checked_sub(1).and_then(|i| s.get(i));
            match (r, last) {
                (Ok((v, seq)), Some(&Round(Pass, false, false, false))) => {
                    assert_eq!(v, JSValue::Number((n - 1) as f64), "{s:?}");
                    assert_eq!(seq, s[..n].iter().filter(|r| r.1).count() as u64, "{s:?}");
                }
                (Ok(_), _) => panic!("success without a clean pass: {s:?}"),
                (r, Some(&Round(Fail, false, false, false))) => {
                    assert_eq!(r, Err(PageError::WebdriverUnset), "{s:?}");
                }
                // ページを捨てる不成立は「通らない・番号が同じ」の答えからだけ（途中・消えた では捨てない）。
                (Err(PageError::WebdriverUnset | PageError::DocumentGone), _) => {
                    panic!("dropped without a settled failure: {s:?}")
                }
                _ => {}
            }
        }
    }

    /// RENDER-11・SEC-5: 表の各行（1 周目の答えと、取り直した場合の 2 周目）。
    #[test]
    fn snapshot_rounds_table() {
        use A::*;
        let r = |a, advance| Round(a, advance, false, false);
        assert_eq!(run(&[r(Pass, false)]), (Ok((JSValue::Number(0.0), 0)), 1));
        assert_eq!(run(&[r(Fail, false)]).0, Err(PageError::WebdriverUnset));
        assert_eq!(
            run(&[r(Pass, true), r(Pass, false)]),
            (Ok((JSValue::Number(1.0), 1)), 2)
        );
        assert_eq!(
            run(&[r(Fail, true), r(Pass, false)]),
            (Ok((JSValue::Number(1.0), 1)), 2)
        );
        // 遷移の途中・文書が消えた は番号によらず取り直す。消えたままなら期限で `timeout`（ページは持つ）。
        for a in [Loading, Gone] {
            for advance in [false, true] {
                assert_eq!(
                    run(&[r(a, advance), r(Pass, false)]),
                    (Ok((JSValue::Number(1.0), u64::from(advance))), 2),
                    "{a:?} {advance}"
                );
            }
            assert_eq!(run(&[r(a, false)]), (Err(PageError::Timeout), 1), "{a:?}");
        }
        assert_eq!(run(&[r(Script, false)]).0, Err(PageError::Script));
        // スクリプトの失敗は文書番号が進んでも取り直さない（期限内・URL は有効で、2 周目なら通る筋書きでも 1 回で返す）。
        assert_eq!(
            run(&[r(Script, true), r(Pass, false)]),
            (Err(PageError::Script), 1)
        );
        assert_eq!(run(&[r(Crash, false)]).0, Err(PageError::Crashed));
        assert_eq!(run(&[r(Late, false)]).0, Err(PageError::Timeout));
        assert_eq!(
            run(&[Round(Pass, false, true, false)]).0,
            Err(PageError::Timeout)
        );
        assert_eq!(
            run(&[Round(Pass, false, true, true)]).0,
            Err(PageError::Crashed)
        );
        assert_eq!(run(&[r(Pass, true)]), (Err(PageError::Timeout), 1));
        // 期限は答えより先（ページは持つ）。
        for a in [Fail, Loading, Gone] {
            assert_eq!(
                run(&[Round(a, false, true, false)]).0,
                Err(PageError::Timeout),
                "{a:?}"
            );
        }
        // 入口で停止を検出していれば評価を出さない。
        let entry = snapshot_rounds(|| (true, false), || true, || 0, || unreachable!());
        assert_eq!(entry, Err(PageError::Crashed));
    }

    /// RENDER-11: URL が http / https でなければ invalid_state（評価を出さない）。評価の間に文書番号が進んだら見直す。
    #[test]
    fn snapshot_rounds_rechecks_url_when_doc_seq_advances() {
        let r = |a, advance| Round(a, advance, false, false);
        assert_eq!(run_with(&[], |_| false), (Err(PageError::InvalidState), 0));
        for first in [A::Pass, A::Fail, A::Gone] {
            let (res, _) = run_with(&[r(first, true)], |seq| seq == 0);
            assert_eq!(res, Err(PageError::InvalidState), "{first:?}");
        }
    }

    /// RENDER-11: 文書番号が同じ間は URL を見直さない（`WebView::url()` は呼ぶたびに URL を複製する）。
    #[test]
    fn snapshot_rounds_checks_url_once_per_doc_seq() {
        let looked = Cell::new(0);
        let count = |_| {
            looked.set(looked.get() + 1);
            true
        };
        let ok = run_with(&[Round(A::Pass, false, false, false)], count);
        assert_eq!((ok, looked.get()), ((Ok((JSValue::Number(0.0), 0)), 1), 1));
        looked.set(0);
        let retried = run_with(
            &[
                Round(A::Pass, true, false, false),
                Round(A::Pass, false, false, false),
            ],
            count,
        );
        assert_eq!(
            (retried.0, looked.get()),
            (Ok((JSValue::Number(1.0), 1)), 2)
        );
    }

    /// `PROF-7`・TASK-139: 文書が変わった答え・上限超え・時間切れ・クラッシュでは Cookie を返さない。
    #[test]
    fn prof7_cookies_outcome_table() {
        let crashed = (Err(ErrorKind::LoadFailed), true);
        for (waited, same_doc, want) in [
            (Ok(Some(1)), true, (Ok(1), false)),
            (Ok(Some(1)), false, (Err(ErrorKind::Stale), false)),
            (Ok(None), true, (Err(ErrorKind::TooLarge), false)),
            (Ok(None), false, (Err(ErrorKind::Stale), false)),
            (
                Err(PageError::Timeout),
                true,
                (Err(ErrorKind::Timeout), false),
            ),
            (
                Err(PageError::Timeout),
                false,
                (Err(ErrorKind::Timeout), false),
            ),
            (Err(PageError::Crashed), true, crashed),
            (Err(PageError::Crashed), false, crashed),
        ] {
            assert_eq!(
                cookies_outcome(waited, same_doc),
                want,
                "{waited:?} {same_doc}"
            );
        }
    }

    /// RENDER-4: 来ないフレーム・コールバックを待ち続けず、期限で Timeout を返す。
    #[test]
    fn wait_until_times_out_when_nothing_arrives() {
        let started = Instant::now();
        let r: Result<(), PageError> = wait_until(
            started + Duration::from_millis(50),
            || None,
            || false,
            || std::thread::sleep(Duration::from_millis(1)),
        );
        assert_eq!(r, Err(PageError::Timeout));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn wait_until_reports_crash_and_value() {
        let far = Instant::now() + Duration::from_secs(60);
        let crashed: Result<(), PageError> = wait_until(far, || None, || true, || {});
        assert_eq!(crashed, Err(PageError::Crashed));
        let mut n = 0;
        let value = wait_until(
            far,
            || {
                n += 1;
                (n == 3).then_some(n)
            },
            || false,
            || {},
        );
        assert_eq!(value, Ok(3));
    }

    /// RENDER-3・RENDER-9: 未ロードは full_page・要素でも not_loaded（Engine を作らない）。不正なセレクタは未ロードでも
    /// invalid_params（先に検証する）。
    #[test]
    fn screenshot_without_page_is_rejected() {
        let mut h = ServoHandler::new(None, false);
        let shot = |h: &mut ServoHandler, full_page, selector: Option<&str>| {
            h.screenshot(&ScreenshotParams {
                full_page,
                selector: selector.map(str::to_owned),
                clip: None,
                scroll: None,
                doc_seq: None,
            })
            .err()
            .expect("must fail")
            .0
        };
        assert_eq!(shot(&mut h, false, None), ErrorKind::NotLoaded);
        assert_eq!(shot(&mut h, true, None), ErrorKind::NotLoaded);
        assert_eq!(shot(&mut h, false, Some("#a")), ErrorKind::NotLoaded);
        assert_eq!(shot(&mut h, false, Some("#a\n")), ErrorKind::InvalidParams);
    }

    #[test]
    fn error_page_titles_are_detected() {
        assert!(is_error_page_title(Some("Error loading page")));
        assert!(is_error_page_title(Some("Certificate error")));
        assert!(!is_error_page_title(Some("Example Domain")));
        assert!(!is_error_page_title(None));
    }

    #[test]
    fn capabilities_list_all_implemented_methods() {
        assert_eq!(
            ServoHandler::new(None, false).capabilities(),
            &[
                Method::Load,
                Method::Screenshot,
                Method::Visibility,
                Method::BoundingBox,
                Method::SetViewport,
                Method::LoadFrozen,
                Method::InspectDom,
                Method::MeasureFrozen,
            ]
        );
    }

    /// TASK-135・S-2: `load_frozen` のページは許可リストに載る遷移も断る（`meta refresh`・リンク・フォーム）。
    /// それ以外のページは許可リストで決める。操作モードは `load_frozen` を断る（未ロードでも Engine を作らない）。
    #[test]
    fn frozen_page_denies_every_navigation() {
        for url in ["http://a/", "https://a/", "about:blank", "data:text/html,x"] {
            assert!(!navigation_permitted(true, url), "{url}");
        }
        assert!(navigation_permitted(false, "http://a/"));
        assert!(!navigation_permitted(false, "data:text/html,x"));
        let mut h = ServoHandler::new(None, true);
        let p = LoadFrozenParams {
            url: "http://a/".to_owned(),
            html: String::new(),
        };
        assert_eq!(
            h.load_frozen(&p).err(),
            Some(HandlerError(ErrorKind::Unsupported))
        );
        assert!(h.engine.is_none());
    }

    /// TASK-135・S-3: 未ロードの `inspect_dom` は not_loaded（Engine を作らない）。
    #[test]
    fn inspect_dom_without_page_is_rejected() {
        let mut h = ServoHandler::new(None, false);
        assert_eq!(
            h.inspect_dom().err(),
            Some(HandlerError(ErrorKind::NotLoaded))
        );
        assert!(h.engine.is_none());
    }

    /// RENDER-11・TASK-122: 操作モードのハンドラだけが dom_snapshot を載せる。未ロードは not_loaded。
    #[test]
    fn interactive_handler_advertises_dom_snapshot() {
        let mut h = ServoHandler::new(None, true);
        assert!(h.capabilities().contains(&Method::DomSnapshot));
        assert!(
            !ServoHandler::new(None, false)
                .capabilities()
                .contains(&Method::DomSnapshot)
        );
        assert_eq!(
            h.dom_snapshot().err(),
            Some(HandlerError(ErrorKind::NotLoaded))
        );
    }

    /// 設計 §14.2: session は 32 桁の 16 進で、起動（ハンドラ）ごとに変わる。
    #[test]
    fn session_is_hex_and_changes() {
        let a = new_session();
        assert_eq!(a.len(), 32);
        assert!(a.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(a, new_session());
    }

    /// RENDER-3: 未ロードは not_loaded、不正なセレクタは未ロードでも invalid_params。
    #[test]
    fn visibility_without_page_is_rejected() {
        let mut h = ServoHandler::new(None, false);
        let params = |s: &str| SelectorParams {
            selector: s.to_string(),
        };
        let err = h.visibility(&params("#a")).err().expect("must fail");
        assert_eq!(err.0, ErrorKind::NotLoaded);
        let err = h.visibility(&params("a\u{1}")).err().expect("must fail");
        assert_eq!(err.0, ErrorKind::InvalidParams);
        assert!(h.engine.is_none());
    }

    /// RENDER-3（TASK-38.5）: 未ロードは not_loaded、不正なセレクタは未ロードでも invalid_params。
    #[test]
    fn bounding_box_without_page_is_rejected() {
        let mut h = ServoHandler::new(None, false);
        let params = |s: &str| SelectorParams {
            selector: s.to_string(),
        };
        let err = h.bounding_box(&params("#a")).err().expect("must fail");
        assert_eq!(err.0, ErrorKind::NotLoaded);
        let err = h.bounding_box(&params("a\u{1}")).err().expect("must fail");
        assert_eq!(err.0, ErrorKind::InvalidParams);
        assert!(h.engine.is_none());
    }
}
