//! isolated world の評価環境へ、写しの実測値（要素の位置・大きさと見た目）を渡す口（`CDP-8`・`SEC-2`・#1790。設計
//! `docs/design/cdp-element-screenshot.md`「ページ内の API」）。JS 側は `js_shim/isolated_layout.js`。

use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use fandhe_browser_js::{EvaluateOptions, JsEngineError, JsValue};

use crate::dom_bridge::{DomBridge, DomBridgeLimits, InitialNodeOrder};
use crate::js_shim::ISOLATED_LAYOUT_SOURCE;
use crate::js_stub::JsRuntime;
use crate::parse::{ParseOptions, parse_document};
use crate::render::{FrozenLayout, RenderError};
use crate::state::{AppState, LayoutKey, NavigationResult, NavigationState};

/// JS から 1 回呼ばれるごとに測定を待つ上限（評価の期限の既定 5 秒に収める）。
const LAYOUT_WAIT: Duration = Duration::from_secs(3);

/// 測定を断った後、評価が期限までに終わるための残り。待つのは評価の期限のこれだけ前まで。
const LAYOUT_SLACK: Duration = Duration::from_secs(1);

type Measured = Result<Arc<FrozenLayout>, RenderError>;

/// `nav` の確定文書の写しを測る口。[`super::ScriptContextHandle::evaluate_isolated`] に渡す。
///
/// 評価環境が `AppState` を生かし続けないよう、弱い参照で持つ。
#[derive(Clone)]
pub struct IsolatedLayout {
    app: Weak<AppState>,
    nav: Arc<NavigationState>,
}

impl std::fmt::Debug for IsolatedLayout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IsolatedLayout").finish_non_exhaustive()
    }
}

impl IsolatedLayout {
    /// `nav` はそのターゲットのナビゲーション状態（[`NavigationState::in_context`] で作ったもの。`PROF-7`）。
    pub fn new(app: &Arc<AppState>, nav: Arc<NavigationState>) -> Self {
        Self {
            app: Arc::downgrade(app),
            nav,
        }
    }

    /// `document` の写しの実測値を返す。同期でブロックしうる。
    ///
    /// - 値は今の画面の大きさで描いて測ったもの。渡してよい先は AGENTS.md「CDP の stealth 系メソッド登録」の例外が
    ///   決める（`SEC-2`）
    /// - `document` が今の確定文書でなければ、測らずに [`RenderError::Stale`]。測る間に変わったときも同じ
    /// - そのほかは [`AppState::frozen_layout_of`] と同じ
    pub fn measure(&self, document: &Arc<NavigationResult>, refresh: bool) -> Measured {
        let app = self.app.upgrade().ok_or(RenderError::PageNotLoaded)?;
        self.current(
            document,
            app.frozen_layout_at(&self.nav, document, refresh)?,
        )
    }

    /// [`Self::measure`]（`refresh` なし）の前半。覚えた値があれば返し、無ければ [`Self::measure_with`] に渡す鍵を返す。
    /// 描画ゲートを待たない。
    fn lookup(
        &self,
        document: &Arc<NavigationResult>,
    ) -> Result<Result<Measured, LayoutKey>, RenderError> {
        let app = self.app.upgrade().ok_or(RenderError::PageNotLoaded)?;
        Ok(app
            .frozen_layout_lookup(&self.nav, document)?
            .map(|layout| self.current(document, layout)))
    }

    /// [`Self::lookup`] の鍵の画面の大きさで測る（大きさを読み直さない。`SEC-2`）。
    fn measure_with(&self, document: &Arc<NavigationResult>, key: LayoutKey) -> Measured {
        let app = self.app.upgrade().ok_or(RenderError::PageNotLoaded)?;
        self.current(
            document,
            app.measure_frozen_layout_at(&self.nav, document, key)?,
        )
    }

    /// `layout` を、`document` が今も確定文書なら返す。確定文書は前の値に戻らないため、後で見れば足りる。
    fn current(&self, document: &Arc<NavigationResult>, layout: Arc<FrozenLayout>) -> Measured {
        match self.nav.latest() {
            Some(latest) if Arc::ptr_eq(&latest, document) => Ok(layout),
            _ => Err(RenderError::Stale),
        }
    }

    /// [`Self::measure`] の実測値と、`document` の文書順番号 `order` の要素の添字を返す（`DOM.getBoxModel` 用）。
    ///
    /// 要素でない番号は [`RenderError::ElementNotFound`]。文書の木と実測値の並びが違えば [`RenderError::NotCapturable`]。
    pub fn measure_element(
        &self,
        document: &Arc<NavigationResult>,
        order: u64,
    ) -> Result<(Arc<FrozenLayout>, usize), RenderError> {
        let layout = self.measure(document, false)?;
        // 番号は評価環境と同じ読み方で作った木で数える。
        let bridge = DomBridge::new(DomBridgeLimits::default());
        let orders = parse_document(document.html(), &ParseOptions::default())
            .ok()
            .and_then(|p| bridge.attach(p.document).ok())
            .and_then(|_| bridge.match_elements(layout.elements()).ok()?)
            .ok_or(RenderError::NotCapturable)?;
        let index = orders
            .binary_search_by_key(&order, |o| o.get())
            .map_err(|_| RenderError::ElementNotFound)?;
        Ok((layout, index))
    }

    /// [`Self::measure_element`] と同じで、要素が画面からはみ出していれば、写しを動かして測り直した値を返す
    /// （`DOM.scrollIntoViewIfNeeded` 用。`CDP-8`・#1874。設計「画面の外の要素」）。
    ///
    /// - 呼び出し元は、返した値の [`FrozenLayout::in_viewport`] が `Some(true)` のときだけ成功にする。ほかは位置を変えていない
    /// - 返す値は、最後に確かめた時点の位置と画面の大きさで測ったもの。確かめられなければ [`RenderError::Stale`]
    /// - 覚えた位置は、その後の測定と写しの撮影に効く。位置を返してよい先は AGENTS.md の例外が決める（`SEC-2`）
    pub fn scroll_into_view(
        &self,
        document: &Arc<NavigationResult>,
        order: u64,
    ) -> Result<(Arc<FrozenLayout>, usize), RenderError> {
        let (layout, index) = self.measure_element(document, order)?;
        let Some(to) = layout.centering(index) else {
            return Ok((layout, index));
        };
        let app = self.app.upgrade().ok_or(RenderError::PageNotLoaded)?;
        let moved = app.scroll_frozen_of(&self.nav, document, &layout, index, to)?;
        Ok((moved.unwrap_or(layout), index))
    }

    /// 評価環境に API を足す。戻り値は、評価のたびにその期限を書く先。
    pub(super) fn install(
        self,
        runtime: &mut JsRuntime,
        bridge: &DomBridge,
        document: &Arc<NavigationResult>,
        opts: &EvaluateOptions,
    ) -> crate::Result<EvalDeadline> {
        let mut host = LayoutHost::new(self, bridge.clone(), Arc::clone(document), LAYOUT_WAIT);
        let deadline = host.deadline.clone();
        runtime.inject_global_function("__fandheLayout", Box::new(move |args| host.call(args)))?;
        runtime
            .execute_with_options(ISOLATED_LAYOUT_SOURCE, opts)
            .map(|_| deadline)
    }
}

/// 評価環境で今走っている評価の期限。評価の経路が評価の前に書き、[`LayoutHost`] が測定を待つ上限に使う。
#[derive(Clone, Default)]
pub(super) struct EvalDeadline(Arc<Mutex<Option<Instant>>>);

impl EvalDeadline {
    pub(super) fn set(&self, at: Instant) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(at);
    }

    fn get(&self) -> Option<Instant> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// 評価環境 1 つ分の、JS からの呼び出しを受ける側。
pub(super) struct LayoutHost {
    source: IsolatedLayout,
    bridge: DomBridge,
    document: Arc<NavigationResult>,
    wait: Duration,
    deadline: EvalDeadline,
    /// 待ちきれなかった測定。終わるまで次を始めない。
    pending: Option<Receiver<Measured>>,
    /// 測定のために作ったスレッドの数。
    #[cfg(test)]
    started: usize,
    /// 最後に木と照らした実測値と、その要素の文書順番号。
    matched: Option<(Arc<FrozenLayout>, Vec<InitialNodeOrder>)>,
}

impl LayoutHost {
    pub(super) fn new(
        source: IsolatedLayout,
        bridge: DomBridge,
        document: Arc<NavigationResult>,
        wait: Duration,
    ) -> Self {
        Self {
            source,
            bridge,
            document,
            wait,
            deadline: EvalDeadline::default(),
            pending: None,
            #[cfg(test)]
            started: 0,
            matched: None,
        }
    }

    /// `(文書順番号, "rect" | "style" | "size")` か `(0, "scroll")` を受け、値を改行でつないで返す。
    /// `"size"` は先頭の要素（`documentElement`）だけに答え、測れていなければ空文字列（#1839）。
    pub(super) fn call(&mut self, args: &[JsValue]) -> Result<JsValue, JsEngineError> {
        let fail = |m: &str| JsEngineError::EvaluationFailed(m.to_owned());
        let [JsValue::Number(order), JsValue::String(what)] = args else {
            return Err(fail("invalid layout arguments"));
        };
        // 写しの位置は要素によらない。評価環境で DOM を変えた後も、撮影と同じ位置を返す。
        if what == "scroll" {
            return match self.scroll() {
                Ok([x, y]) => Ok(JsValue::String(format!("{x}\n{y}"))),
                Err(e) => Err(fail(&format!("scroll position is unavailable: {e}"))),
            };
        }
        if self.bridge.tree_changed()? {
            return Err(fail("layout is unavailable after the DOM was changed"));
        }
        let layout = self
            .measure()
            .map_err(|e| fail(&format!("layout is unavailable: {e}")))?;
        let orders = match self.matched.take() {
            Some((l, orders)) if Arc::ptr_eq(&l, &layout) => orders,
            _ => self
                .bridge
                .match_elements(layout.elements())?
                .ok_or_else(|| fail("layout does not match the DOM"))?,
        };
        // 番号は dom.js が返した 1 以上の整数。外れる値はどの要素にも当たらない。
        let index = orders.binary_search_by(|o| (o.get() as f64).total_cmp(order));
        self.matched = Some((Arc::clone(&layout), orders));
        let index = index.map_err(|_| fail("not an element"))?;
        let values = if what == "size" {
            if index != 0 {
                return Err(fail("not the document element"));
            }
            layout
                .document_size()
                .map(|s| s.map(|n| n.to_string()).join("\n"))
                .unwrap_or_default()
        } else if what == "rect" {
            // 描かれない要素の矩形はすべて 0（`getBoundingClientRect` の決まり）。
            let b = layout.rect(index);
            b.map_or([0.0; 4], |b| [b.x, b.y, b.width, b.height])
                .map(|n| n.to_string())
                .join("\n")
        } else {
            let s = layout.style(index).ok_or_else(|| fail("no style"))?;
            [&s.display, &s.visibility, &s.cursor]
                .map(|v| v.as_deref().unwrap_or_default())
                .join("\n")
        };
        Ok(JsValue::String(values))
    }

    /// 写しの位置。扱いは [`AppState::frozen_scroll_of`] と同じで、測るときは [`Self::measure`] で待つ。
    fn scroll(&mut self) -> Result<[u32; 2], RenderError> {
        let app = self.source.app.upgrade();
        if !app.is_some_and(|a| a.frozen_moved_of(&self.source.nav)) {
            return Ok([0, 0]);
        }
        self.measure()?.scroll().ok_or(RenderError::Stale)
    }

    /// 覚えた値があればそのまま返す。無ければ別スレッドで測り、`wait` か評価の期限の [`LAYOUT_SLACK`] 前の早い方まで待つ。
    /// 過ぎたら [`RenderError::Timeout`] にし、測定は続けて次の呼び出しで使う。
    pub(super) fn measure(&mut self) -> Measured {
        let now = Instant::now();
        let mut deadline = now + self.wait;
        if let Some(end) = self.deadline.get() {
            deadline = deadline.min(end.checked_sub(LAYOUT_SLACK).unwrap_or(now));
        }
        loop {
            let (rx, late) = match self.pending.take() {
                Some(rx) => (rx, true),
                None => match self.source.lookup(&self.document)? {
                    Ok(measured) => return measured,
                    Err(key) => (self.start(key)?, false),
                },
            };
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                // 前の呼び出しの結果は今の条件で確かめていない。core が覚えた値を取り直す。
                Ok(_) if late => {}
                Ok(measured) => return measured,
                Err(RecvTimeoutError::Timeout) => {
                    self.pending = Some(rx);
                    return Err(RenderError::Timeout);
                }
                Err(RecvTimeoutError::Disconnected) => return Err(RenderError::HostUnavailable),
            }
        }
    }

    fn start(&mut self, key: LayoutKey) -> Result<Receiver<Measured>, RenderError> {
        let (tx, rx) = sync_channel(1);
        let (source, document) = (self.source.clone(), Arc::clone(&self.document));
        std::thread::Builder::new()
            .name("fandhe-browser-layout".to_owned())
            .spawn(move || {
                let _ = tx.send(source.measure_with(&document, key));
            })
            .map_err(|_| RenderError::Busy)?;
        #[cfg(test)]
        {
            self.started += 1;
        }
        Ok(rx)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::{Sender, channel};

    use fandhe_browser_profile::Profile;

    use super::*;
    use crate::render::{
        BoundingBox, DEFAULT_VIEWPORT, ElementRef, ElementVisibility, FrozenCapture, FrozenDom,
        Renderer, Screenshot, ScreenshotOptions,
    };

    /// 写しの測定だけをする偽の描画層。`gate` があれば、測る前に合図を送り、1 通届くまで待つ。`during` は測る間に大きさを変える。
    /// `reads` は大きさを読まれるたびに先頭から返す値（尽きたら `viewport`）。`html` の矩形は、測る大きさと同じ。
    #[derive(Default)]
    struct Fake {
        viewport: Mutex<Option<(u32, u32)>>,
        during: Mutex<Option<(u32, u32)>>,
        reads: Mutex<std::collections::VecDeque<(u32, u32)>>,
        gate: Mutex<Option<(Sender<()>, Receiver<()>)>>,
        measures: AtomicUsize,
    }

    impl Renderer for Fake {
        fn capture_screenshot(&self, _: &ScreenshotOptions) -> Result<Screenshot, RenderError> {
            Err(RenderError::Unsupported)
        }
        fn element_visibility(&self, _: &ElementRef) -> Result<ElementVisibility, RenderError> {
            Err(RenderError::Unsupported)
        }
        fn bounding_box(&self, _: &ElementRef) -> Result<BoundingBox, RenderError> {
            Err(RenderError::Unsupported)
        }
        fn viewport(&self) -> Option<(u32, u32)> {
            let scripted = self.reads.lock().unwrap().pop_front();
            scripted.or(*self.viewport.lock().unwrap())
        }
        fn set_viewport(&self, width: u32, height: u32) -> Result<(), RenderError> {
            *self.viewport.lock().unwrap() = Some((width, height));
            Ok(())
        }
        fn measure_frozen(
            &self,
            capture: &FrozenCapture,
            check: &mut dyn FnMut(&FrozenDom) -> Result<(), RenderError>,
        ) -> Result<FrozenLayout, RenderError> {
            let gate = self.gate.lock().unwrap().take();
            if let Some((entered, open)) = gate {
                let _ = entered.send(());
                let _ = open.recv();
            }
            let elements = crate::frozen::inspect_copy(&capture.html)?;
            check(&FrozenDom::new(elements.clone(), 0, 0))?;
            self.measures.fetch_add(1, Ordering::SeqCst);
            if let Some(size) = self.during.lock().unwrap().take() {
                *self.viewport.lock().unwrap() = Some(size);
            }
            let mut boxes = vec![(0, None); elements.len()];
            let (w, h) = capture.viewport.unwrap();
            boxes[0].1 = Some(BoundingBox::new(0.0, 0.0, f64::from(w), f64::from(h)));
            Ok(FrozenLayout::new(elements, Vec::new(), boxes))
        }
    }

    struct Page {
        fake: Arc<Fake>,
        app: Arc<AppState>,
        nav: Arc<NavigationState>,
        host: LayoutHost,
        dir: std::path::PathBuf,
    }

    impl Drop for Page {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    impl Page {
        fn new(name: &str, html: &str) -> Self {
            let dir = fandhe_browser_profile::test_base_dir()
                .join(format!("fandhe-core-layout-{name}-{}", std::process::id()));
            let fake = Arc::new(Fake::default());
            *fake.viewport.lock().unwrap() = Some(DEFAULT_VIEWPORT);
            let app = Arc::new(AppState::new(
                Arc::new(Profile::open(&dir).unwrap()),
                Arc::clone(&fake) as Arc<dyn Renderer>,
            ));
            let nav = Arc::new(NavigationState::in_context(None));
            commit(&nav, html);
            let document = nav.latest().unwrap();
            let bridge = DomBridge::new(DomBridgeLimits::default());
            bridge
                .attach(
                    parse_document(html, &ParseOptions::default())
                        .unwrap()
                        .document,
                )
                .unwrap();
            let source = IsolatedLayout::new(&app, Arc::clone(&nav));
            Self {
                host: LayoutHost::new(source, bridge, document, LAYOUT_WAIT),
                fake,
                app,
                nav,
                dir,
            }
        }

        /// `html` 要素（文書順番号 2）の矩形を読む。失敗は理由の文。
        fn rect(&mut self) -> Result<String, String> {
            let args = [JsValue::Number(2.0), JsValue::String("rect".to_owned())];
            match self.host.call(&args) {
                Ok(JsValue::String(s)) => Ok(s),
                other => Err(format!("{other:?}")),
            }
        }

        /// 次の測定を止める。戻り値は（測定を進める口, 測定に入った合図）。
        fn hold(&self) -> (Sender<()>, Receiver<()>) {
            let (open, opened) = channel();
            let (enter, entered) = channel();
            *self.fake.gate.lock().unwrap() = Some((enter, opened));
            (open, entered)
        }

        fn measures(&self) -> usize {
            self.fake.measures.load(Ordering::SeqCst)
        }
    }

    fn commit(nav: &NavigationState, html: &str) {
        let g = nav.begin_navigation().unwrap();
        nav.commit_navigation(g, NavigationResult::new("https://a.example/", html))
            .unwrap();
    }

    /// [`DEFAULT_VIEWPORT`] で測った `html` の矩形。
    const DEFAULT_RECT: &str = "0\n0\n1280\n800";

    fn refused(page: &mut Page, reason: &RenderError) {
        let message = page.rect().unwrap_err();
        assert!(message.contains(&reason.to_string()), "{message}");
    }

    /// `SEC-2`・#1790: 今の大きさで測った値だけを返す。大きさが変われば、覚えた値を使わずに測り直す。大きさが分からない
    /// ときは測らずに断り、測る間に変わったら値を返さない。
    #[test]
    fn sec2_layout_is_measured_at_the_current_viewport() {
        let mut page = Page::new("viewport", "<p>a</p>");
        for (size, rect) in [
            ((1280, 720), "0\n0\n1280\n720"),
            ((800, 600), "0\n0\n800\n600"),
            (DEFAULT_VIEWPORT, DEFAULT_RECT),
        ] {
            *page.fake.viewport.lock().unwrap() = Some(size);
            assert_eq!(page.rect().as_deref(), Ok(rect));
        }
        assert_eq!(page.measures(), 3);

        *page.fake.viewport.lock().unwrap() = None;
        refused(&mut page, &RenderError::ViewportMismatch);
        assert_eq!(page.measures(), 3);

        *page.fake.viewport.lock().unwrap() = Some((1280, 720));
        *page.fake.during.lock().unwrap() = Some((800, 600));
        refused(&mut page, &RenderError::Stale);
        assert_eq!(page.measures(), 4);
    }

    /// `SEC-2`・#1790: 測る大きさは 1 回だけ読む。測り始めた後に別の大きさになったら、その大きさで測った値・覚えた値を
    /// 返さない。
    #[test]
    fn sec2_layout_is_refused_when_the_viewport_changes_after_the_first_read() {
        let set = (1280, 720);
        for remembered in [false, true] {
            let mut page = Page::new(&format!("one-{remembered}"), "<p>a</p>");
            if remembered {
                *page.fake.viewport.lock().unwrap() = Some(set);
                page.app.frozen_layout_of(&page.nav, false).unwrap();
                *page.fake.viewport.lock().unwrap() = Some(DEFAULT_VIEWPORT);
            }
            // 1 回目の読みだけが既定の大きさ。測る前に読み直す実装は、ここで `set` の値を返す。
            let mut reads = vec![DEFAULT_VIEWPORT, set];
            if !remembered {
                reads.push(set);
            }
            *page.fake.reads.lock().unwrap() = reads.into();
            refused(&mut page, &RenderError::Stale);
        }
    }

    /// `CDP-8`・#1790: 評価環境の文書が今の確定文書でない・並びが写しと違うなら、ほかの文書の値を返さない。
    #[test]
    fn cdp8_layout_of_another_document_is_refused() {
        let mut page = Page::new("document", "<p>a</p>");
        assert_eq!(page.rect().as_deref(), Ok(DEFAULT_RECT));
        commit(&page.nav, "<p>a</p>");
        refused(&mut page, &RenderError::Stale);

        let mut page = Page::new("elements", "<p>a</p>");
        let other = parse_document("<b>a</b>", &ParseOptions::default()).unwrap();
        page.host.bridge.attach(other.document).unwrap();
        let message = page.rect().unwrap_err();
        assert!(message.contains("does not match the DOM"), "{message}");
    }

    /// `CDP-8`・#1862: 評価環境の文書から遷移した後は、新しい文書を測らずに断る（コマ送りの測り直しも同じ）。
    #[test]
    fn cdp8_layout_after_navigation_does_not_measure_the_new_document() {
        let mut page = Page::new("navigated", "<p>a</p>");
        let document = page.nav.latest().unwrap();
        commit(&page.nav, "<p>a</p>");
        refused(&mut page, &RenderError::Stale);
        let source = &page.host.source;
        assert!(matches!(
            source.measure(&document, true),
            Err(RenderError::Stale)
        ));
        assert_eq!(page.measures(), 0);
    }

    /// `CDP-8`・#1862: 測定を待つのは、評価の期限の [`LAYOUT_SLACK`] 前まで。過ぎていれば待たずに断る。
    #[test]
    fn cdp8_layout_wait_ends_before_the_evaluation_deadline() {
        let mut page = Page::new("deadline", "<p>a</p>");
        let (_gate, entered) = page.hold();
        page.host.wait = Duration::from_secs(20);
        page.host.deadline.set(Instant::now() + LAYOUT_SLACK);
        let started = Instant::now();
        refused(&mut page, &RenderError::Timeout);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
        // 測定は続けている（次の呼び出しで使う）。
        entered.recv_timeout(Duration::from_secs(20)).unwrap();
    }

    /// `CDP-8`・#1862: 覚えた値で足りる呼び出しは、測定のスレッドを作らない。大きさが変われば 1 本作って測り直す。
    #[test]
    fn cdp8_remembered_layout_does_not_start_a_thread() {
        let mut page = Page::new("threads", "<p>a</p>");
        for (size, rect, started) in [
            (DEFAULT_VIEWPORT, DEFAULT_RECT, 1),
            ((800, 600), "0\n0\n800\n600", 2),
        ] {
            *page.fake.viewport.lock().unwrap() = Some(size);
            for _ in 0..3 {
                assert_eq!(page.rect().as_deref(), Ok(rect));
            }
            assert_eq!((page.measures(), page.host.started), (started, started));
        }
    }

    /// `CDP-8`・#1862: 鍵を取った後に大きさが変わり、新しい大きさで覚えた値があれば、古い鍵の測定は描かずに断り、
    /// その値を消さない。
    #[test]
    fn cdp8_stale_key_does_not_drop_the_newer_layout() {
        let page = Page::new("stale-key", "<p>a</p>");
        let document = page.nav.latest().unwrap();
        let Ok(Err(old)) = page.app.frozen_layout_lookup(&page.nav, &document) else {
            panic!("nothing should be remembered yet");
        };
        page.app.set_viewport(800, 600).unwrap();
        let newer = page
            .app
            .frozen_layout_at(&page.nav, &document, false)
            .unwrap();
        assert!(matches!(
            page.app.measure_frozen_layout_at(&page.nav, &document, old),
            Err(RenderError::Stale)
        ));
        assert_eq!(page.measures(), 1);
        let Ok(Ok(kept)) = page.app.frozen_layout_lookup(&page.nav, &document) else {
            panic!("the newer layout should be kept");
        };
        assert!(Arc::ptr_eq(&kept, &newer));
    }

    /// `CDP-8`・#1790: 期限を過ぎたら断り、測定は 1 本のまま続ける。終わった後の値は、今の条件で確かめ直して返す。
    #[test]
    fn cdp8_slow_layout_times_out_and_is_reused() {
        let mut page = Page::new("slow", "<p>a</p>");
        let (gate, _entered) = page.hold();
        page.host.wait = Duration::ZERO;
        refused(&mut page, &RenderError::Timeout);
        refused(&mut page, &RenderError::Timeout);
        gate.send(()).unwrap();
        page.host.wait = Duration::from_secs(20);
        assert_eq!(page.rect().as_deref(), Ok(DEFAULT_RECT));
        // 終わった測定の値は core が覚えており、取り直しにスレッドを作らない。
        assert_eq!((page.measures(), page.host.started), (1, 1));

        // 待ちきれなかった測定の結果は、条件が変わっていれば使わない（使えば、その測定の `Stale` が返る）。
        let mut page = Page::new("late", "<p>a</p>");
        let (gate, entered) = page.hold();
        page.host.wait = Duration::ZERO;
        refused(&mut page, &RenderError::Timeout);
        entered.recv_timeout(Duration::from_secs(20)).unwrap();
        *page.fake.viewport.lock().unwrap() = Some((800, 600));
        gate.send(()).unwrap();
        page.host.wait = Duration::from_secs(20);
        assert_eq!(page.rect().as_deref(), Ok("0\n0\n800\n600"));
    }
}
