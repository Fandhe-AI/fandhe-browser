//! Servo ホストの Servo インスタンスと `SoftwareRenderingContext` のライフサイクル管理。
//!
//! 役割: 固定の許可リスト構成で Servo とソフトウェア描画コンテキストを 1 組生成し、
//! `Drop` で確実に破棄する層（RENDER-3・TASK-38.1。設計 §1・§2.3・§2.6）。
//! ただし Windows の `main` は ROUTER 回避のため、drop 前にプロセスを終了する。
//! 呼び出し元は `main` の `--selftest`。stdio サーバーと WebView を扱う
//! `page` がこの層の上に載る。
//!
//! 制約と不変条件:
//! - Servo は 1 プロセスにつき 1 回しか初期化できない（`servo-config` の `initialize_options`
//!   が二重初期化で panic する）。プロセス全体のガードで 2 回目以降の生成は
//!   [`EngineError::AlreadyCreated`] にする。破棄後も再生成はできず、作り直すときはホストの
//!   プロセスごと作り直す（設計 §2.7）。
//! - 起動構成は [`fixed_opts`]・[`fixed_preferences`] のコード内固定値だけで作る。
//!   argv からは `args` が検証した loopback ポートだけが [`LoopbackProxy`] として proxy pref に入る。
//!   環境変数・ファイルから Servo の設定へ流す経路は持たない（SEC-2・RENDER-3）。
//!   ビューポートの既定は定数 [`VIEWPORT`]。変えられるのはプロトコルの `set_viewport`（幅・高さだけ。
//!   `RENDER-8`・TASK-133・MS-12・`page::ServoHandler`）だけで、引数・環境変数からは変えない。起動時に、全ページの文書の最初に走らせる固定の定義
//!   （[`NAVIGATOR_WEBDRIVER_SCRIPT`]。SEC-5・TASK-119）を登録する
//! - 標準出力へは書かない（将来 stdout はフレーム専用になる。設計 §2.1）。

use std::fmt;
use std::num::NonZeroU16;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};

use servo::{
    Opts, Preferences, RenderingContext, Servo, ServoBuilder, SoftwareRenderingContext,
    UserContentManager, UserScript,
};

/// 描画ビューポートの既定（幅, 高さ。px。設計 §2.3）。引数や設定にしない（SEC-2）。`set_viewport` を受けるまでの大きさ。
pub(crate) const VIEWPORT: (u32, u32) = (1280, 800);

/// プロセス内で `Engine` を生成済みかどうか。破棄してもリセットしない（Servo の制約）。
static ENGINE_CREATED: AtomicBool = AtomicBool::new(false);

/// `Engine` 生成の失敗。メッセージは英語（ログ・連携向け）。
#[derive(Debug)]
#[non_exhaustive]
pub(crate) enum EngineError {
    /// このプロセスで既に生成済み（Servo は 1 プロセス 1 回のみ）。
    AlreadyCreated,
    /// レンダリングコンテキストの作成・有効化に失敗した。
    RenderingContext(String),
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyCreated => {
                write!(f, "servo engine was already created in this process")
            }
            Self::RenderingContext(detail) => {
                write!(f, "cannot set up software rendering context: {detail}")
            }
        }
    }
}

impl std::error::Error for EngineError {}

/// `network_http_disk_cache` に入れる「開けないパス」。HTTP ディスクキャッシュ（SQLite）を無効にする。
///
/// servo-net 0.7.0・0.8.0 の `storage_dir()`（`disk_cache.rs`）は `temporary_storage: true` かつ値が空だと
/// `tempfile::tempdir()` のパスの `file_name` を `cache.sqlite3` に差し替えるため、DB と WAL が
/// 一時ディレクトリ直下の固定名（`$TMPDIR/cache.sqlite3`）にでき、他ユーザーの先置き・キャッシュ汚染・
/// インスタンス間の共有を許す（RUSTSEC-2026-0459・設計 §2.6・`RENDER-1`・TASK-38）。
/// `(true, 空でない)` の分岐は `error!` を出して `None` を返し、ディスクキャッシュを作らない
/// （メモリキャッシュは残る）。上流が将来この値をパスとして使っても `Connection::open` が必ず
/// 失敗し、他ユーザーが作れない場所になるよう、親が作成不能な絶対パスにする（相対パスは cwd に、
/// `/tmp` 等の共有領域は先置きに使われる）。Unix は `/dev/null` が通常ファイルでなく配下を作れない。
/// Windows は `<`・`>` がパスに使えない文字で必ず開けない。環境変数・argv・ファイルは読まない（SEC-2）。
/// servo の版を上げるときは `storage_dir()` の分岐を再確認する（`Cargo.toml` のコメント参照）。
#[cfg(unix)]
const DISABLED_HTTP_DISK_CACHE: &str = "/dev/null/fandhe-browser-disk-cache-disabled/cache.sqlite3";
#[cfg(windows)]
const DISABLED_HTTP_DISK_CACHE: &str = r"C:\<fandhe-browser-disk-cache-disabled>\cache.sqlite3";

/// 固定の Servo `Opts`。引数を取らず、環境変数・argv・ファイルを読まない（SEC-2）。
///
/// `hard_fail: true`（既定）はスレッド失敗時に終了する fail-closed 側なので変えない。
/// `temporary_storage` でホストがディスクへデータを残さないようにする（設計 §2.6）。
/// `Opts::default()` の `debug` は `Default::default()` を使い、環境変数（`SERVO_DIAGNOSTICS`）を
/// 読む `DiagnosticsLogging::new` を経由しない。`HOST_FILE` は Servo 側が読むため、親プロセスの `env_clear` で防ぐ。
fn fixed_opts() -> Opts {
    Opts {
        temporary_storage: true,
        config_dir: None,
        certificate_path: None,
        host_file: None,
        ignore_certificate_errors: false,
        multiprocess: false,
        sandbox: false,
        time_profiling: None,
        ..Opts::default()
    }
}

/// egress プロキシの場所。IP は `127.0.0.1` 固定で、ポートだけを持つ（任意の宛先を運べない型）。
///
/// `args` が検証した `--egress-proxy-port`、または netns 内の中継（`relay`）の待ち受けポートから
/// `main` が作る。Servo の http・https プロキシ pref にだけ使う（RENDER-3・SEC-2）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LoopbackProxy(NonZeroU16);

impl LoopbackProxy {
    pub(crate) fn new(port: NonZeroU16) -> Self {
        Self(port)
    }

    /// Servo の proxy pref に渡す URI（`http://127.0.0.1:<port>`）。
    pub(crate) fn uri(self) -> String {
        format!("http://127.0.0.1:{}", self.0)
    }
}

/// 固定の Servo `Preferences`。
///
/// `Preferences::default()` は `http_proxy` 等の環境変数から proxy を設定するため、
/// 3 フィールドを常に明示代入して環境由来の値を持ち込ませない（proxy は識別面・SSRF 経路）。
/// `proxy` が `Some` のときだけ http・https をその URI にする（`no_proxy` は常に空で、loopback 宛ても
/// 含めて全通信が proxy 経由になる）。
/// あわせて IntersectionObserver を有効にし（理由は本体のコメント）、HTTP ディスク
/// キャッシュを無効にする（[`DISABLED_HTTP_DISK_CACHE`]）。
/// ほかの pref は既定のまま。UA 等の識別面には触れない（SEC-2）。
fn fixed_preferences(proxy: Option<LoopbackProxy>) -> Preferences {
    let proxy_uri = proxy.map(LoopbackProxy::uri).unwrap_or_default();
    Preferences {
        network_http_proxy_uri: proxy_uri.clone(),
        network_https_proxy_uri: proxy_uri,
        network_http_no_proxy: String::new(),
        // servo 0.6.0 は IntersectionObserver を既定で無効にしており、これを前提にする
        // Next.js 系のページが `ReferenceError` で JS を止め、白紙を撮影成功として返してしまう。
        // 0.6.0 で有効にすると、ボックスを持たない祖先で包含ブロックの探索が無限ループして Script
        // スレッドがハングしたため無効に戻していた（上流 servo/servo#45915）。0.7.0 で上流の
        // 修正（servo/servo#47693）を取り込んだので再び有効にする（TASK-38・
        // `RENDER-3`・`RENDER-5`）。標準 API を公開するだけで UA・ヘッダ・`navigator`・画面・TLS・
        // locale 等の識別面は変えない（SEC-2）。Servo 側では実装途中の機能で、IntersectionObserver
        // の panic（servo/servo#47875。未修正）が残る可能性があるため、クラッシュ・ハングが出たら
        // 無効に戻すかオーナーに判断を仰ぐ。Servo のソースは改変せず設定値だけを変える。
        dom_intersection_observer_enabled: true,
        network_http_disk_cache: DISABLED_HTTP_DISK_CACHE.to_owned(),
        // `file:` の許可外化（`guard`）に加え、ディレクトリ一覧の生成も止める（RENDER-3・SEC-2）。
        network_local_directory_listing_enabled: false,
        // Service Worker は公開しない。登録・取得が egress プロキシと一覧の検査を通るかは確かめていない（RENDER-3・SEC-2）。
        dom_serviceworker_enabled: false,
        ..Preferences::default()
    }
}

/// 全ページの文書の最初に走らせる定義（SEC-5・TASK-119。判断の記録は `docs/design/anti-bot-review.md`）。
///
/// `navigator.webdriver` を `Navigator.prototype` の getter として `true` に固定する（`configurable: false`
/// なので再定義は `TypeError`、`delete` は `false` になる）。他の `navigator` の項目は変えない。値を消す・
/// `false` にする経路は作らない（設定・引数・API から変えられない）。既知の制約: iframe の子文書には
/// 入らない、ページは `navigator` の個体を上書きできる、Worker では未定義、getter の `toString()` が見える。
/// また Servo は登録した定義を `head` 要素が文書に入った時点で走らせるため、`head` の無い XML の文書
/// （`application/xhtml+xml` 等。HTML と違いパーサーが `head` を補わない）では主フレームでも未定義になる
/// （実ホストで確認済み。`head` があれば最初のスクリプトから `true`）。操作モードでは、`load` の後と
/// `dom_snapshot` のたびに主フレームで `true` かを確かめ、満たさなければ `unsupported` で断る（SEC-5。
/// `page::CurrentPage::check_webdriver`）。撮影では断らず、未定義のまま撮る。
pub(crate) const NAVIGATOR_WEBDRIVER_SCRIPT: &str = "Object.defineProperty(Navigator.prototype,\"webdriver\",{get:function(){return true},configurable:false,enumerable:true});";

/// Servo とソフトウェア描画コンテキストの組。`Drop` で Servo を停止してから解放する。
pub(crate) struct Engine {
    // フィールドの宣言順が drop 順になる。Servo の `Drop` はイベントループを回して
    // constellation の終了を待つ間もレンダリングコンテキストを必要とするため、
    // servo を context より先に宣言する。順序を入れ替えないこと。
    // `UserContentManager` は Servo の複製を持ち、最後の複製が落ちた時点で Servo の停止が走る。
    // context の解放より前に停止させるため、context より前に宣言する。
    user_content: Rc<UserContentManager>,
    servo: Servo,
    context: Rc<SoftwareRenderingContext>,
}

impl Engine {
    /// 固定構成で Servo と描画コンテキストを生成する。受け取るのは検証済みの `LoopbackProxy` だけ（SEC-2）。
    ///
    /// 2 回目以降の呼び出しは [`EngineError::AlreadyCreated`]。コンテキスト作成に
    /// 失敗した場合もガードは戻さない（Servo 側の状態を確定できないため fail-closed）。
    pub(crate) fn new(proxy: Option<LoopbackProxy>) -> Result<Self, EngineError> {
        if ENGINE_CREATED
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(EngineError::AlreadyCreated);
        }
        let context = SoftwareRenderingContext::new(VIEWPORT.into())
            .map_err(|e| EngineError::RenderingContext(format!("{e:?}")))?;
        context
            .make_current()
            .map_err(|e| EngineError::RenderingContext(format!("make_current: {e:?}")))?;
        let servo = ServoBuilder::default()
            .opts(fixed_opts())
            .preferences(fixed_preferences(proxy))
            .build();
        // WebView に紐づかない読み込み（Worker 等）の検査。最初の WebView より前に設定する（RENDER-3）。
        servo.set_delegate(crate::guard::GuardDelegate::new());
        // 全 WebView が共有する。登録は最初の WebView より前に行う（後からの追加は再読み込みまで効かない）。
        // 撮影（静的モード）と操作モードの両方で同じものを使う（SEC-5）。
        let user_content = Rc::new(UserContentManager::new(&servo));
        user_content.add_script(Rc::new(UserScript::new(
            NAVIGATOR_WEBDRIVER_SCRIPT.to_owned(),
            None,
        )));
        Ok(Self {
            user_content,
            servo,
            context: Rc::new(context),
        })
    }

    /// WebView 生成・イベントループ駆動用の Servo 参照（`page` が使う）。
    pub(crate) fn servo(&self) -> &Servo {
        &self.servo
    }

    /// WebView 生成用の、文書の最初に走らせる定義の組（[`NAVIGATOR_WEBDRIVER_SCRIPT`]）。
    pub(crate) fn user_content_manager(&self) -> Rc<UserContentManager> {
        self.user_content.clone()
    }

    /// WebView 生成用の描画コンテキスト。複製した `Rc` は WebView の寿命内だけで持つ契約。
    pub(crate) fn rendering_context(&self) -> Rc<dyn RenderingContext> {
        self.context.clone()
    }

    /// 破棄後の解放確認用の弱参照（selftest が `Engine` の drop 後に None を確かめる）。
    pub(crate) fn context_weak(&self) -> Weak<SoftwareRenderingContext> {
        Rc::downgrade(&self.context)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SEC-2: 固定構成は proxy を持ち込まず、一時ストレージ・単一プロセスに固定される。
    #[test]
    fn fixed_config_is_closed() {
        let opts = fixed_opts();
        assert!(opts.temporary_storage);
        assert!(!opts.multiprocess);
        assert!(!opts.ignore_certificate_errors);
        assert_eq!(opts.host_file, None);
        let prefs = fixed_preferences(None);
        assert_eq!(prefs.network_http_proxy_uri, "");
        assert_eq!(prefs.network_https_proxy_uri, "");
        assert_eq!(prefs.network_http_no_proxy, "");
        // IntersectionObserver を公開する（0.7.0 で上流のハング修正を取り込み済み）。
        assert!(prefs.dom_intersection_observer_enabled);
        // Service Worker は公開しない（render の `render3_service_worker_is_not_exposed`。RENDER-3）。
        assert!(!prefs.dom_serviceworker_enabled);
    }

    /// RUSTSEC-2026-0459・`RENDER-1`: `temporary_storage` と空でない disk cache 値の組が不変条件
    /// （空のままだと `$TMPDIR/cache.sqlite3` に DB ができる）。
    #[test]
    fn http_disk_cache_is_disabled_with_temporary_storage() {
        assert!(fixed_opts().temporary_storage);
        let v = fixed_preferences(None).network_http_disk_cache;
        assert_eq!(v, DISABLED_HTTP_DISK_CACHE);
        assert!(!v.is_empty());
    }

    /// RENDER-3・SEC-2: 指定時は http・https がその URI になり、`no_proxy` は空のまま。
    #[test]
    fn loopback_proxy_sets_http_and_https() {
        let proxy = LoopbackProxy::new(NonZeroU16::new(8080).unwrap());
        assert_eq!(proxy.uri(), "http://127.0.0.1:8080");
        let prefs = fixed_preferences(Some(proxy));
        assert_eq!(prefs.network_http_proxy_uri, "http://127.0.0.1:8080");
        assert_eq!(prefs.network_https_proxy_uri, "http://127.0.0.1:8080");
        assert_eq!(prefs.network_http_no_proxy, "");
        assert!(prefs.dom_intersection_observer_enabled);
    }

    #[test]
    fn default_viewport_is_1280x800() {
        assert_eq!(VIEWPORT, (1280, 800));
    }

    #[test]
    fn already_created_message_is_english() {
        assert_eq!(
            EngineError::AlreadyCreated.to_string(),
            "servo engine was already created in this process"
        );
    }
}
