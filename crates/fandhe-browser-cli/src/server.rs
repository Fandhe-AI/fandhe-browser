//! cli のサーバー組み立て（TASK-41・MS-3・`CDP-1`・`AISNAP-6`）。
//!
//! `main` から呼ばれ、プロファイルを開いて core の `AppState` を 1 つ生成し、cdp のルータ・WS 受け口（`fandhe_browser_cdp::endpoints`）と
//! AI API ルータ（TASK-19.3。[`default_router_factories`] が返す [`RouterFactory`] 経由）を同じ `Arc<AppState>` から同一リスナーへ載せて待ち受ける。
//! `launch --allowed-target` の起動だけは、AI API へ別の `AppState` を渡す（[`ai_app_state`]・`CDP-8`）。
//! 依存方向は cli → cdp / ai / core / profile の一方向（`self-repair-design.md` 決定 3）。
//!
//! # スタブについて（REPAIR-3）
//!
//! - graceful shutdown 未対応: `BoundServer::run` で動かし続け、Ctrl-C は OS 既定のシグナル動作で終了する（advisory lock は OS が解放する）。
//!   `run_until` による正常停止には tokio の `signal` feature（依存変更・要承認）が要る
//! - bind 先の IP は loopback 固定で変更手段を設けない（SEC-4）。ポートは `launch --port`（`CLI-3`）で指定し、既定は [`DEFAULT_ADDR`]
//! - 描画ホストパスの設定ファイル指定は未配線（設定キーが core の `Config` に未定義。`render_host`・TASK-38.7・`RENDER-3`）
//!
//! # 対応 OS・セキュリティ
//!
//! Windows ではプロファイルルートが `%LOCALAPPDATA%` 配下のときだけ起動できる（`XOS-7`・`XOS-10`。新規ルートには保護付き DACL を付け、
//! 既存ルートは所有者・DACL を検証して拒否する）。配下外や Windows・unix 以外の OS では `Profile::open` が `Unsupported` を返し、
//! cli は [`UNSUPPORTED_OS_MESSAGE`] を出して非ゼロ終了する（fail-closed。成功を装わない）。
//! CDP は任意操作を許すため bind 先は loopback に限定し、それ以外は bind 前に拒否する（`SEC-2`・OWASP A01/A05）。
//! 接続上限・read timeout・body 上限は core の `Server` 既定値（DoS 安全側）のまま使い、ここでは緩めない。

use std::fmt;
use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use fandhe_backend_core::server::{BoundServer, Server};
use fandhe_backend_routes::{Router, RouterMergeError};
use fandhe_browser_cdp::{CdpState, WsConfigError, endpoints_with_allowed_targets};
use fandhe_browser_core::render::Renderer;
use fandhe_browser_core::{
    AllowedTargets, AppState, Config, FetchOptions, PageScriptHandle, ScriptContextHandle,
};
use fandhe_browser_profile::{ProfileError, ProfileStore, RootSource};
use fandhe_browser_render::host_process::{EgressIsolationUnavailable, HostProcessError};

/// 既定の待ち受けアドレス。9333 は spec `api-cdp.md` のレスポンス例（`CDP-1`）に合わせた値。
pub(crate) const DEFAULT_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9333);

/// 追加ルータ（AI API 等）を、CDP と同じ `Arc<AppState>` から組み立てるファクトリ。
///
/// 組み立て済みの `Router` ではなくファクトリを渡させることで、`AppState` の共有
/// （`AISNAP-6`）を型の上で強制する。既定の一覧は [`default_router_factories`]。
pub(crate) type RouterFactory = Box<dyn FnOnce(Arc<AppState>) -> Router>;

/// 既定で CDP のルータへ合成する追加ルータ（現状は ai の `/ai/*` のみ。`AISNAP-6`・TASK-19.3）。
///
/// `main` が [`run`] へ渡す。ai の `router` は cdp と互いに依存せず、`Arc<AppState>` だけを共有する。
/// ルート衝突は [`StartupError::RouteConflict`] で起動を失敗させる（fail-closed）。
pub(crate) fn default_router_factories() -> Vec<RouterFactory> {
    vec![Box::new(fandhe_browser_ai::api::router)]
}

/// `Profile::open` が `ProfileError::Unsupported` を返して起動に失敗した際の固定文言（`XOS-7`・`XOS-10`）。
///
/// Windows では、プロファイルルートが `%LOCALAPPDATA%` 配下でない（`LOCALAPPDATA` 未設定・
/// 判定不能を含む）ことが拒否理由で、配下のルートだけを許す（所有者・DACL が許可外の既存ルートは
/// `InvalidLayout` で別に拒否される。#953）
/// fail-closed の意図を伝える。それ以外の OS（unix 以外）はプロファイル隔離が未対応であることを伝える。
/// 入力のパス・環境変数の値は含めない。`main` が `error: ` を前置して stderr へ出し、非ゼロで終了する。
#[cfg(windows)]
pub(crate) const UNSUPPORTED_OS_MESSAGE: &str =
    "on Windows, the profile root must be located under %LOCALAPPDATA% (XOS-7, XOS-10)";

/// 非 Windows 版の固定文言（上記 Windows 版の doc 参照）。unix では通常到達しない。
#[cfg(not(windows))]
pub(crate) const UNSUPPORTED_OS_MESSAGE: &str =
    "profile isolation is not supported on this OS (XOS-7, XOS-10)";

/// `FANDHE_BROWSER_CONFIG` が空文字だった場合の固定文言（`startup_config` が返す）。
pub(crate) const CONFIG_PATH_EMPTY_MESSAGE: &str = "FANDHE_BROWSER_CONFIG is set but empty";

/// 設定の `[profile] root` が指定されたが cli へ未配線の場合の固定文言。
///
/// 黙って無視すると既定プロファイルへ書き込む（設定が効いているように装う）ため拒否する。
pub(crate) const PROFILE_ROOT_NOT_WIRED_MESSAGE: &str =
    "profile.root in the config file is not yet supported by the CLI (TASK-47/TASK-60.4)";

/// 設定ファイルの I/O エラー（`ConfigError::Io`）の固定文言。core のメッセージは
/// `path.display()` を含むため、表示せずこの文言へ写像する。
pub(crate) const CONFIG_IO_MESSAGE: &str = "failed to read the config file";

/// `profile.root` の値検証エラー（`ConfigError::InvalidValue`）の固定文言。core の
/// メッセージは「設定ファイルの親ディレクトリの絶対パス」を含み得るため、表示せずこの文言へ写像する。
pub(crate) const CONFIG_PROFILE_ROOT_INVALID_MESSAGE: &str =
    "profile.root in the config file is invalid";

/// 描画ホストのバイナリが不正だった場合の固定文言（`RENDER-3`・TASK-38.7）。パスは含めない。
pub(crate) const RENDER_HOST_INVALID_MESSAGE: &str = "render host binary is invalid (FANDHE_BROWSER_RENDER_HOST or the adjacent fandhe-browser-servo-host)";

/// 起動時のエラー。`Display` は固定の英語文言で、入力値（パス・アドレス等）を埋め込まない。
///
/// 例外は [`StartupError::Config`] と、文法検証済みのホスト版を表示する [`StartupError::RenderHostVersion`] で、core の設定エラー文言（指定値・同梱エンジン一覧・
/// 必要な feature）を透過する（spec `JS-1` 切替方式ケース (3) の要求。値は運用者自身の
/// ローカル設定由来）。ただしファイルパスを含み得る I/O エラー（`ConfigError::Io`）と
/// `profile.root` の値検証エラー（親ディレクトリの絶対パスを含み得る）は
/// [`CONFIG_IO_MESSAGE`]・[`CONFIG_PROFILE_ROOT_INVALID_MESSAGE`] の固定文言へ写像し、パスを表示しない。
#[derive(Debug)]
#[non_exhaustive]
pub(crate) enum StartupError {
    /// 設定ファイルの読み込み・検証の失敗（未同梱エンジン指定を含む。`JS-2`・TASK-30.5）。
    Config(fandhe_browser_core::Error),
    /// `FANDHE_BROWSER_CONFIG` が空文字。
    ConfigPathEmpty,
    /// `[profile] root` 指定は cli 未配線のため拒否した。
    ProfileRootNotWired,
    /// プロファイルのルート解決・open の失敗（Windows で `%LOCALAPPDATA%` 配下でない場合などの `Unsupported`・二重起動の `Locked` を含む）。
    Profile(ProfileError),
    /// プロファイルに保存した Cookie を開けない（`PROF-7`・TASK-116・MS-3）。
    Cookies(fandhe_browser_core::Error),
    /// CDP の WebSocket 設定の構築失敗。
    WebSocketConfig(WsConfigError),
    /// 追加ルータが既存ルートと衝突した。
    RouteConflict(RouterMergeError),
    /// loopback 以外のアドレスを拒否した。
    NonLoopbackAddr,
    /// bind の失敗。
    Bind(io::Error),
    /// 描画ホストの解決の失敗（未設定の `Disabled` は無効レンダラーになり、ここへは来ない）。
    RenderHost(HostProcessError),
    /// `[rendering] egress_isolation = "required"` だが、この環境では隔離できない
    /// （`RENDER-3`・TASK-38・#1436）。理由は固定文言で、パスを含まない。
    RenderIsolation(EgressIsolationUnavailable),
    /// 描画ホストの版が CLI と一致しない、または確認できない（`RENDER-3`・`SEC-2`・#1540）。
    RenderHostVersion(crate::render_host::HostVersionError),
    /// 非同期ランタイムの構築失敗。
    Runtime(io::Error),
    /// 待ち受けループの異常終了。
    Serve(io::Error),
}

impl fmt::Display for StartupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(fandhe_browser_core::Error::Config(
                fandhe_browser_core::config::ConfigError::Io { .. },
            )) => f.write_str(CONFIG_IO_MESSAGE),
            Self::Config(fandhe_browser_core::Error::Config(
                fandhe_browser_core::config::ConfigError::InvalidValue {
                    key: "profile.root",
                    ..
                },
            )) => f.write_str(CONFIG_PROFILE_ROOT_INVALID_MESSAGE),
            Self::Config(e) => write!(f, "{e}"),
            Self::ConfigPathEmpty => f.write_str(CONFIG_PATH_EMPTY_MESSAGE),
            Self::ProfileRootNotWired => f.write_str(PROFILE_ROOT_NOT_WIRED_MESSAGE),
            Self::Profile(ProfileError::Unsupported { .. }) => f.write_str(UNSUPPORTED_OS_MESSAGE),
            // InvalidLayout の理由はパスを含まない固定文言のため表示する
            // （symlink 祖先の実体パス案内など。PROF-4・#1089）。
            Self::Profile(ProfileError::InvalidLayout { reason, .. }) => {
                write!(f, "invalid profile directory: {reason}")
            }
            Self::Profile(_) => f.write_str("failed to open profile"),
            Self::Cookies(_) => f.write_str("failed to open the profile cookies"),
            Self::WebSocketConfig(_) => f.write_str("failed to build websocket config"),
            Self::RouteConflict(_) => f.write_str("router merge conflict"),
            Self::NonLoopbackAddr => f.write_str("refusing to bind a non-loopback address"),
            Self::RenderHost(_) => f.write_str(RENDER_HOST_INVALID_MESSAGE),
            Self::RenderIsolation(reason) => write!(
                f,
                "render host egress isolation is required but unavailable: {reason}"
            ),
            Self::RenderHostVersion(e) => write!(f, "{e}"),
            Self::Bind(_) => f.write_str("failed to bind listener"),
            Self::Runtime(_) => f.write_str("failed to build async runtime"),
            Self::Serve(_) => f.write_str("server terminated abnormally"),
        }
    }
}

impl std::error::Error for StartupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Config(e) | Self::Cookies(e) => Some(e),
            Self::ConfigPathEmpty | Self::ProfileRootNotWired => None,
            Self::Profile(e) => Some(e),
            Self::WebSocketConfig(e) => Some(e),
            Self::RouteConflict(e) => Some(e),
            Self::NonLoopbackAddr | Self::RenderIsolation(_) | Self::RenderHostVersion(_) => None,
            Self::RenderHost(e) => Some(e),
            Self::Bind(e) | Self::Runtime(e) | Self::Serve(e) => Some(e),
        }
    }
}

/// ストアからプロファイルを開き、`AppState` を 1 つだけ生成する（`AISNAP-6`・`PROF-1`）。
///
/// ページスクリプト無効の既定構成（テスト用の薄いラッパー。本番は `run` が [`open_app_state_with`] を呼ぶ）。
/// 描画実装は常に無効レンダラーを使う。
#[cfg(test)]
pub(crate) fn open_app_state(store: &dyn ProfileStore) -> Result<Arc<AppState>, StartupError> {
    open_app_state_with(
        store,
        PageScriptHandle::disabled(),
        ScriptContextHandle::disabled(),
        Arc::new(fandhe_browser_core::render::DisabledRenderer::new()),
        false,
        &[],
        &AllowedTargets::default(),
    )
}

/// [`open_app_state`] に、ページスクリプト実行アクターのハンドルを渡す版（TASK-112・`JS-1`・`JS-4`）。
///
/// ハンドルは [`open_app_state_from_config`] が設定 `[js] execute_page_scripts` から構築する（無効なら無効ハンドル）。
/// `AppState` → `CdpState::app_state()` 経由で cdp の `Page.navigate` 経路から到達できる
/// （cdp の `navigate_gated` へ接続済み。TASK-112・#785）。ハンドルを渡してもスレッドは起動しない（遅延起動）。
///
/// `script_contexts` は評価コンテキスト（`Page.createIsolatedWorld`・`Runtime.*` のゲート）で、
/// `commands::launch::start_server` が `[js] engine` の解決結果から `ScriptContextHandle::new` で作る。
/// エンジンなしのビルド・生成不能なら無効のままで、cdp は固定エラーを返す（TASK-44.9・#1220・`CDP-2`）。
/// 構築時にスレッドも子プロセスも作らない（遅延起動。`PERF-7`）。
///
/// `renderer` は `main` が `render_host` で選んだ描画実装（ホスト解決時のみ `HostRenderer`、
/// 未設定なら無効レンダラー。TASK-38.7・#236・`RENDER-3`）。
///
/// `interactive` は設定キー `[rendering] interactive`（操作モードを許すか。既定 false。`AISNAP-16`・`AISNAP-21`・
/// TASK-131・MS-11）。
///
/// プロファイルを明示したときだけ、Cookie を保存・送出する（`PROF-7`・TASK-116・MS-3）。`login_origins` は設定キー
/// `[profile] login_origins`（操作モードのログインを保存してよいオリジン。`PROF-7`・TASK-139・MS-11）。
/// `allowed_targets` は Cookie を使う取得器の一覧（CDP 用の状態だけが起動引数の一覧を渡す。`RENDER-3`・TASK-134）。
pub(crate) fn open_app_state_with(
    store: &dyn ProfileStore,
    page_scripts: PageScriptHandle,
    script_contexts: ScriptContextHandle,
    renderer: Arc<dyn Renderer>,
    interactive: bool,
    login_origins: &[String],
    allowed_targets: &AllowedTargets,
) -> Result<Arc<AppState>, StartupError> {
    let source = store
        .resolve_root()
        .map_err(StartupError::Profile)?
        .source();
    let profile = store.open_or_create().map_err(StartupError::Profile)?;
    let app = AppState::new(Arc::new(profile), renderer)
        .with_page_scripts(page_scripts)
        .with_script_contexts(script_contexts)
        .with_interactive(interactive)
        .with_login_origins(login_origins);
    if source != RootSource::Explicit {
        return Ok(Arc::new(app));
    }
    let fetch = FetchOptions::default().with_allowed_targets(allowed_targets.clone());
    app.with_profile_cookies(fetch, warn_cookies_not_saved)
        .map(Arc::new)
        .map_err(StartupError::Cookies)
}

/// Cookie を保存できなかったことを stderr へ出す（`PROF-7`・TASK-116・MS-3）。値・サイト・パスは出さない。
fn warn_cookies_not_saved() {
    // `eprintln!` は stderr が閉じていると panic し、サーバーごと止まる。
    let _ = writeln!(
        io::stderr(),
        "warning: failed to save cookies to the profile; will retry on the next page load"
    );
}

/// 起動時の設定 `config` から [`open_app_state_with`] の引数を組み立てて開く（本番の起動経路。`run` から呼ばれる）。
///
/// ページスクリプト実行アクターのハンドルは `[js] execute_page_scripts` から（TASK-112・`JS-1`・`JS-4`）、
/// 評価コンテキストは同じ `[js] engine` の解決結果から（TASK-44.9・#1220・`CDP-2`）、操作モードの許可は
/// `[rendering] interactive` から作る（`AISNAP-16`・`AISNAP-21`・TASK-131・MS-11）。構築だけではスレッドも子プロセスも作らない
/// （遅延起動。`PERF-7`）。
pub(crate) fn open_app_state_from_config(
    store: &dyn ProfileStore,
    config: &Config,
    renderer: Arc<dyn Renderer>,
    allowed_targets: &AllowedTargets,
) -> Result<Arc<AppState>, StartupError> {
    open_app_state_with(
        store,
        crate::page_scripts::handle_from_config(config.js()),
        ScriptContextHandle::new(config.js()),
        renderer,
        config.rendering().interactive(),
        config.profile().login_origins(),
        allowed_targets,
    )
}

/// `launch --allowed-target` を指定した起動の材料（`CDP-8`・`RENDER-3`・`SEC-2`・TASK-134・MS-12）。
pub(crate) struct ListedLaunch {
    /// 起動引数だけから作った一覧（`launch` は空でないときだけ作る）。CDP の取得器と CDP 用の描画実装だけに届く。
    pub(crate) targets: AllowedTargets,
    /// AI API 用の描画実装（空の一覧で作ったもの）。
    pub(crate) ai_renderer: Arc<dyn Renderer>,
}

/// AI API（`/ai/*`）用の `AppState` を作る（`CDP-8`・`RENDER-3`・`SEC-2`・TASK-134・MS-12）。
///
/// - 一覧なし: CDP と同じ `AppState` を共有する（`AISNAP-6`）
/// - 一覧あり: 同じプロファイルで、遷移状態と描画実装（空の一覧）を CDP と分ける。描画実装だけを分けても、共有の遷移状態から
///   CDP が開いた一覧の宛先の文書を AI API が読めるため（AGENTS.md「SSRF」: AI API の経路は空の一覧で判定する）
/// - 一覧ありの AI 側は操作モードを起動せず、プロファイルの Cookie も使わない（同じ保存先を 2 つの保管が上書きし合わないため）
fn ai_app_state(
    cdp: &Arc<AppState>,
    config: &Config,
    listed: Option<&ListedLaunch>,
) -> Arc<AppState> {
    let Some(listed) = listed else {
        return Arc::clone(cdp);
    };
    let app = AppState::new(Arc::clone(cdp.profile()), Arc::clone(&listed.ai_renderer))
        .with_page_scripts(crate::page_scripts::handle_from_config(config.js()))
        .with_script_contexts(ScriptContextHandle::new(config.js()));
    Arc::new(app)
}

/// loopback 以外（`0.0.0.0`・`::`・LAN アドレス）を bind 前に拒否する。
fn ensure_loopback(addr: SocketAddr) -> Result<SocketAddr, StartupError> {
    if addr.ip().is_loopback() {
        Ok(addr)
    } else {
        Err(StartupError::NonLoopbackAddr)
    }
}

/// CDP のルータ・WS 受け口と追加ルータを合成した `Server` を組み立てる。
///
/// cdp の `endpoints` は `(router, ws)` を必ず対で `Server` へ渡す契約。追加ルータは
/// `ai_app` を渡したファクトリから作り、ルート重複は `RouteConflict` にする。
/// `allowed_targets` は CDP の取得器だけに渡す（[`ai_app_state`]・`RENDER-3`・TASK-134）。
fn assemble(
    app: &Arc<AppState>,
    ai_app: &Arc<AppState>,
    extra: Vec<RouterFactory>,
    allowed_targets: AllowedTargets,
) -> Result<(Server, Arc<CdpState>), StartupError> {
    let cdp = Arc::new(CdpState::new(Arc::clone(app)));
    let (mut router, ws) = endpoints_with_allowed_targets(&cdp, allowed_targets)
        .map_err(StartupError::WebSocketConfig)?
        .into_parts();
    for factory in extra {
        router = router
            .merge(factory(Arc::clone(ai_app)))
            .map_err(StartupError::RouteConflict)?;
    }
    Ok((Server::new().handler(router).websocket(ws), cdp))
}

/// 一覧なしで CDP と追加ルータが `app` を共有する [`bind_with`]（テスト用）。
#[cfg(test)]
async fn bind(
    app: &Arc<AppState>,
    addr: SocketAddr,
    extra: Vec<RouterFactory>,
) -> Result<(BoundServer, Arc<CdpState>), StartupError> {
    bind_with(app, app, addr, extra, AllowedTargets::default()).await
}

/// loopback 検査 → 組み立て → bind。`run` とテストから呼ばれる。
async fn bind_with(
    app: &Arc<AppState>,
    ai_app: &Arc<AppState>,
    addr: SocketAddr,
    extra: Vec<RouterFactory>,
    allowed_targets: AllowedTargets,
) -> Result<(BoundServer, Arc<CdpState>), StartupError> {
    let addr = ensure_loopback(addr)?;
    let (server, cdp) = assemble(app, ai_app, extra, allowed_targets)?;
    let bound = server.bind(addr).await.map_err(StartupError::Bind)?;
    Ok((bound, cdp))
}

/// 起動通知 1 行を組み立てる。ポート 0 指定時も `local` は OS 割り当て後の実アドレス（`CLI-3`・#823。暫定形式）。
pub(crate) fn listening_line(local: SocketAddr, browser_id: &str) -> String {
    format!("DevTools listening on ws://{local}/devtools/browser/{browser_id}")
}

/// プロファイルを開き、CDP 用と AI API 用の状態を組んで bind する（[`run`] の本体。`listed` は [`ai_app_state`]）。
async fn bind_from_config(
    store: &dyn ProfileStore,
    addr: SocketAddr,
    extra: Vec<RouterFactory>,
    config: &Config,
    renderer: Arc<dyn Renderer>,
    listed: Option<ListedLaunch>,
) -> Result<(BoundServer, Arc<CdpState>), StartupError> {
    let targets = listed
        .as_ref()
        .map(|l| l.targets.clone())
        .unwrap_or_default();
    let app = open_app_state_from_config(store, config, renderer, &targets)?;
    let ai_app = ai_app_state(&app, config, listed.as_ref());
    bind_with(&app, &ai_app, addr, extra, targets).await
}

/// プロファイルを開いてサーバーを起動し、終了まで待つ（`main` から呼ばれる）。
///
/// stderr へ Chromium 互換の `DevTools listening on ws://...` を 1 行出す
/// （Puppeteer 等が launch 時に読む形式）。プロファイルのパスは出さない。
pub(crate) async fn run(
    store: &dyn ProfileStore,
    addr: SocketAddr,
    extra: Vec<RouterFactory>,
    config: &Config,
    renderer: Arc<dyn Renderer>,
    listed: Option<ListedLaunch>,
) -> Result<(), StartupError> {
    let (bound, cdp) = bind_from_config(store, addr, extra, config, renderer, listed).await?;
    let local = bound.local_addr().map_err(StartupError::Bind)?;
    eprintln!("{}", listening_line(local, cdp.browser_id().as_str()));
    bound.run().await.map_err(StartupError::Serve)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn cli3_listening_line_format() {
        let local: SocketAddr = "127.0.0.1:9333".parse().unwrap();
        assert_eq!(
            listening_line(local, "ABC"),
            "DevTools listening on ws://127.0.0.1:9333/devtools/browser/ABC"
        );
    }

    #[test]
    fn sec_ensure_loopback_rejects_non_loopback() {
        for bad in ["0.0.0.0:0", "[::]:0", "192.168.0.1:9333"] {
            let addr: SocketAddr = bad.parse().unwrap();
            let err = ensure_loopback(addr).unwrap_err();
            assert!(matches!(err, StartupError::NonLoopbackAddr));
            assert_eq!(err.to_string(), "refusing to bind a non-loopback address");
        }
        for ok in ["127.0.0.1:0", "[::1]:0"] {
            let addr: SocketAddr = ok.parse().unwrap();
            assert_eq!(ensure_loopback(addr).unwrap(), addr);
        }
    }

    /// `XOS-7`・`XOS-10`: `Unsupported` だけが固定の理由文言になり（パスは含まない）、他の
    /// プロファイルエラーの表示は変わらない（3 OS とも実行。文言は OS ごとに `cfg` で分かれる）。
    #[test]
    fn xos7_unsupported_profile_error_displays_fixed_message() {
        let err = StartupError::Profile(ProfileError::Unsupported { reason: "x" });
        #[cfg(windows)]
        let expected =
            "on Windows, the profile root must be located under %LOCALAPPDATA% (XOS-7, XOS-10)";
        #[cfg(not(windows))]
        let expected = "profile isolation is not supported on this OS (XOS-7, XOS-10)";
        assert_eq!(err.to_string(), expected);
        let other = StartupError::Profile(ProfileError::Locked {
            path: std::path::PathBuf::from("p"),
        });
        assert_eq!(other.to_string(), "failed to open profile");

        // PROF-4・#1089: InvalidLayout は理由のみ表示しパスは出さない。
        let layout = StartupError::Profile(ProfileError::InvalidLayout {
            path: "secret-dir".into(),
            reason: "x",
        });
        assert_eq!(layout.to_string(), "invalid profile directory: x");
    }

    /// 設定ファイルの I/O エラーは固定文言へ写像され、パスが表示に漏れない。
    #[test]
    fn config_io_error_displays_fixed_message_without_path() {
        let io = fandhe_browser_core::Error::Config(fandhe_browser_core::config::ConfigError::Io {
            message: "failed to open /secret/dir/cfg.toml: No such file".to_string(),
        });
        let shown = StartupError::Config(io).to_string();
        assert_eq!(shown, "failed to read the config file");
        assert!(!shown.contains("/secret"));
    }

    /// `profile.root` の値検証エラーは固定文言へ写像され、親ディレクトリのパスが漏れない。
    #[test]
    fn config_profile_root_invalid_displays_fixed_message_without_path() {
        let e = fandhe_browser_core::Error::Config(
            fandhe_browser_core::config::ConfigError::InvalidValue {
                key: "profile.root",
                message: "profile.root \"../x\" must resolve under (/secret/dir)".to_string(),
            },
        );
        let shown = StartupError::Config(e).to_string();
        assert_eq!(shown, "profile.root in the config file is invalid");
        assert!(!shown.contains("/secret"));
    }

    /// `RENDER-3`・TASK-38.7: 描画ホストの不正は固定文言で表示し（パスを含めない）、原因を連鎖する。
    #[test]
    fn render_host_error_displays_fixed_message_and_chains_source() {
        use std::error::Error;
        let err = StartupError::RenderHost(HostProcessError::Disabled);
        assert_eq!(err.to_string(), RENDER_HOST_INVALID_MESSAGE);
        assert!(err.source().is_some());
    }

    #[test]
    fn cdp1_default_addr_is_loopback_9333() {
        assert_eq!(DEFAULT_ADDR.to_string(), "127.0.0.1:9333");
    }

    // Windows 以外の非 unix は `Profile::open` が常に `Unsupported` を返すが、CI に該当 OS が
    // 無いため、そのためのテストは置かない。
    #[cfg(windows)]
    mod windows {
        use std::path::{Path, PathBuf};

        use super::super::*;
        use crate::server::tests::support::{FixedStore, TempDir};

        /// `%LOCALAPPDATA%` を `canonicalize` して返す。未設定・解決不能なら失敗させる（黙って通さない）。
        fn local_app_data() -> PathBuf {
            let raw = std::env::var_os("LOCALAPPDATA").expect("LOCALAPPDATA must be set");
            std::fs::canonicalize(&raw).expect("LOCALAPPDATA must exist")
        }

        /// `XOS-7`・`XOS-10`（Issue #928）: `%LOCALAPPDATA%` 配下のルートで `open_app_state` が成功し、
        /// ルートに `profile.lock` が作られる。
        #[test]
        fn xos7_open_app_state_succeeds_under_local_app_data_on_windows() {
            let dir = TempDir::new();
            // 前提: 一時ディレクトリ（`test_base_dir()` 基点）が `%LOCALAPPDATA%` 配下であること。
            let base = local_app_data();
            let owned = std::fs::canonicalize(&dir.owned).expect("temp dir exists");
            assert!(
                owned.starts_with(&base),
                "test precondition: temp dir {owned:?} must be under %LOCALAPPDATA% {base:?}"
            );

            let app =
                open_app_state(&FixedStore(dir.path.clone())).expect("open under LOCALAPPDATA");
            let root = app.profile().root();
            assert!(
                std::fs::canonicalize(root)
                    .expect("root exists")
                    .starts_with(&base),
                "{root:?}"
            );
            assert!(root.join("profile.lock").is_file(), "{root:?}");
        }

        /// `XOS-7`・`XOS-10`: `%LOCALAPPDATA%` 配下でないルートは `Unsupported` で拒否され、
        /// 固定文言が表示され、ディレクトリは作られない。
        #[test]
        fn xos10_open_app_state_rejects_root_outside_local_app_data_on_windows() {
            let base = local_app_data();
            let parent = base.parent().expect("LOCALAPPDATA has a parent");
            // 判定だけで拒否される、`%LOCALAPPDATA%` の親直下の存在しない名前（何も作らない）。
            let root = parent.join(format!("fandhe-cli-test-outside-{}", std::process::id()));
            assert!(!Path::new(&root).exists(), "test precondition: {root:?}");

            let err = open_app_state(&FixedStore(root.clone())).unwrap_err();
            assert!(matches!(
                err,
                StartupError::Profile(ProfileError::Unsupported { .. })
            ));
            assert_eq!(
                err.to_string(),
                "on Windows, the profile root must be located under %LOCALAPPDATA% (XOS-7, XOS-10)"
            );
            assert!(!root.exists(), "directory must not be created: {root:?}");
        }
    }

    // Windows でも `%LOCALAPPDATA%` 配下なら `Profile::open` で構築できる（Issue #928・#955）。
    // テストの一時ルートは `%TEMP%`（`%LOCALAPPDATA%\Temp`）配下のため 3 OS 共通で実行する。
    mod listener {
        use std::io::{Read, Write};
        use std::net::TcpStream;
        use std::time::Duration;

        use fandhe_backend_http::response::Response;
        use serde_json::Value;

        use super::super::*;
        use crate::server::tests::support::{FixedStore, OsDefaultStore, TempDir};

        const WS_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
        const WS_ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";

        /// 応答ヘッドと本文を文字列で返す簡易 HTTP クライアント（接続ごとに 1 要求）。
        fn http(addr: SocketAddr, request: String) -> (u16, String, String) {
            let mut s = TcpStream::connect(addr).expect("connect");
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
            s.write_all(request.as_bytes()).unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            // ヘッド終端まで読み、Content-Length 分の本文（WS の 101 は本文なし）も読む。
            loop {
                if let Some(pos) = find(&buf, b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                    let want = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if buf.len() >= pos + 4 + want {
                        let body = String::from_utf8_lossy(&buf[pos + 4..pos + 4 + want]);
                        let status = head
                            .split_whitespace()
                            .nth(1)
                            .and_then(|c| c.parse().ok())
                            .expect("status");
                        return (status, head, body.to_string());
                    }
                }
                let n = s.read(&mut chunk).expect("read");
                assert!(n > 0, "unexpected EOF: {:?}", String::from_utf8_lossy(&buf));
                buf.extend_from_slice(&chunk[..n]);
            }
        }

        fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
            hay.windows(needle.len()).position(|w| w == needle)
        }

        fn get(addr: SocketAddr, path: &str) -> (u16, String, String) {
            http(
                addr,
                format!(
                    "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
                    addr.port()
                ),
            )
        }

        fn upgrade(addr: SocketAddr, path: &str) -> (u16, String, String) {
            http(
                addr,
                format!(
                    "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nUpgrade: websocket\r\n\
                     Connection: Upgrade\r\nSec-WebSocket-Key: {WS_KEY}\r\n\
                     Sec-WebSocket-Version: 13\r\n\r\n",
                    addr.port()
                ),
            )
        }

        async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
            tokio::task::spawn_blocking(f).await.expect("join")
        }

        #[test]
        fn aisnap6_open_app_state_uses_store_root() {
            let dir = TempDir::new();
            let store = FixedStore(dir.path.clone());
            let app = open_app_state(&store).expect("open");
            assert_eq!(app.profile().root(), dir.path.as_path());
            // 同じルートを二重に開けない（PROF-1）。
            let err = open_app_state(&store).unwrap_err();
            assert!(matches!(
                err,
                StartupError::Profile(ProfileError::Locked { .. })
            ));
        }

        /// `CLI-3`（#823）: ポート 0 で bind すると OS 割り当ての実ポートが通知行に入る。
        #[tokio::test]
        async fn cli3_port_zero_bind_reports_os_assigned_port() {
            let dir = TempDir::new();
            let app = open_app_state(&FixedStore(dir.path.clone())).unwrap();
            let (bound, cdp) = bind(&app, "127.0.0.1:0".parse().unwrap(), vec![])
                .await
                .unwrap();
            let local = bound.local_addr().unwrap();
            assert_ne!(local.port(), 0);
            let line = listening_line(local, cdp.browser_id().as_str());
            assert!(
                line.starts_with(&format!(
                    "DevTools listening on ws://127.0.0.1:{}/",
                    local.port()
                )),
                "{line}"
            );
        }

        /// TASK-112（`JS-1`・`JS-4`）: `open_app_state_with` に渡したハンドルが、bind 後の
        /// `CdpState::app_state()` から同じ状態で見える。既定の `open_app_state` は無効ハンドル。
        #[tokio::test]
        async fn js4_page_script_handle_reaches_cdp_state() {
            let dir = TempDir::new();
            let default = open_app_state(&FixedStore(dir.path.clone())).unwrap();
            assert!(!default.page_scripts().is_enabled());
            drop(default);

            let handle = crate::page_scripts::test_enabled_handle();
            let enabled = handle.is_enabled();
            let app = open_app_state_with(
                &FixedStore(dir.path.clone()),
                handle,
                ScriptContextHandle::disabled(),
                Arc::new(fandhe_browser_core::render::DisabledRenderer::new()),
                false,
                &[],
                &AllowedTargets::default(),
            )
            .unwrap();
            let (bound, cdp) = bind(&app, "127.0.0.1:0".parse().unwrap(), vec![])
                .await
                .unwrap();
            drop(bound);
            assert_eq!(cdp.app_state().page_scripts().is_enabled(), enabled);
            assert_eq!(cdp.app_state().page_scripts().stats().worker_spawns(), 0);
        }

        /// TASK-44.9（#1220・`CDP-2`・`PERF-7`）: `open_app_state_with` に渡した評価コンテキストが
        /// bind 後の `CdpState::app_state()` から同じ状態で見え、構築だけでは worker を起動しない。
        /// 既定の `open_app_state` は無効。
        #[tokio::test]
        async fn cdp2_script_context_handle_reaches_cdp_state() {
            let dir = TempDir::new();
            let default = open_app_state(&FixedStore(dir.path.clone())).unwrap();
            assert!(!default.script_contexts().is_enabled());
            drop(default);

            let handle = ScriptContextHandle::new(&fandhe_browser_core::JsConfig::default());
            let enabled = handle.is_enabled();
            let app = open_app_state_with(
                &FixedStore(dir.path.clone()),
                PageScriptHandle::disabled(),
                handle,
                Arc::new(fandhe_browser_core::render::DisabledRenderer::new()),
                false,
                &[],
                &AllowedTargets::default(),
            )
            .unwrap();
            let (bound, cdp) = bind(&app, "127.0.0.1:0".parse().unwrap(), vec![])
                .await
                .unwrap();
            drop(bound);
            assert_eq!(cdp.app_state().script_contexts().is_enabled(), enabled);
            assert_eq!(cdp.app_state().script_contexts().stats().worker_spawns(), 0);
        }

        /// TASK-44.9（`CDP-2`・`JS-1`）: エンジンなしのビルドでは評価コンテキストは無効のまま。
        #[cfg(not(any(feature = "js-v8", feature = "js-boa")))]
        #[test]
        fn cdp2_script_contexts_disabled_without_engine() {
            let handle = ScriptContextHandle::new(&fandhe_browser_core::JsConfig::default());
            assert!(!handle.is_enabled());
        }

        /// TASK-44.9（`CDP-2`・`JS-1`）: 既定構成（V8）では有効（生成は子プロセスを起動しない）。
        /// boa 単独は macOS で生成失敗し得るため、有効の assert は V8 に限る。
        #[cfg(feature = "js-v8")]
        #[test]
        fn cdp2_script_contexts_enabled_with_v8() {
            let handle = ScriptContextHandle::new(&fandhe_browser_core::JsConfig::default());
            assert!(handle.is_enabled());
            assert_eq!(handle.stats().worker_spawns(), 0);
        }

        #[tokio::test]
        async fn cdp1_serves_json_version_and_list_on_same_listener() {
            let dir = TempDir::new();
            let app = open_app_state(&FixedStore(dir.path.clone())).unwrap();
            let (bound, cdp) = bind(&app, "127.0.0.1:0".parse().unwrap(), vec![])
                .await
                .unwrap();
            let addr = bound.local_addr().unwrap();
            tokio::spawn(bound.run());
            let id = cdp.browser_id().as_str().to_string();

            let (status, _, body) = blocking(move || get(addr, "/json/version")).await;
            assert_eq!(status, 200);
            let v: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(
                v["webSocketDebuggerUrl"],
                format!("ws://127.0.0.1:{}/devtools/browser/{id}", addr.port())
            );
            let (status, _, body) = blocking(move || get(addr, "/json/list")).await;
            assert_eq!(status, 200);
            assert_eq!(
                serde_json::from_str::<Value>(&body).unwrap(),
                serde_json::json!([])
            );
        }

        #[tokio::test]
        async fn cdp1_devtools_browser_upgrade_on_same_listener() {
            let dir = TempDir::new();
            let app = open_app_state(&FixedStore(dir.path.clone())).unwrap();
            let (bound, cdp) = bind(&app, "127.0.0.1:0".parse().unwrap(), vec![])
                .await
                .unwrap();
            let addr = bound.local_addr().unwrap();
            tokio::spawn(bound.run());
            let id = cdp.browser_id().as_str().to_string();

            let path = format!("/devtools/browser/{id}");
            let (status, head, _) = blocking(move || upgrade(addr, &path)).await;
            assert_eq!(status, 101);
            assert!(
                head.contains(&format!("Sec-WebSocket-Accept: {WS_ACCEPT}")),
                "{head}"
            );

            let (status, _, _) =
                blocking(move || upgrade(addr, "/devtools/browser/no-such-id")).await;
            assert_ne!(status, 101);
        }

        #[tokio::test]
        async fn aisnap6_extra_router_factory_shares_app_state() {
            let dir = TempDir::new();
            let app = open_app_state(&FixedStore(dir.path.clone())).unwrap();
            let received: Arc<std::sync::Mutex<Option<Arc<AppState>>>> = Arc::default();
            let slot = Arc::clone(&received);
            let factory: RouterFactory = Box::new(move |a| {
                *slot.lock().unwrap() = Some(a);
                Router::new().route("GET", "/ai/ping", |_, _| {
                    Response::new(200, b"pong".to_vec())
                })
            });
            let (bound, cdp) = bind(&app, "127.0.0.1:0".parse().unwrap(), vec![factory])
                .await
                .unwrap();
            let addr = bound.local_addr().unwrap();
            tokio::spawn(bound.run());

            let got = received.lock().unwrap().take().expect("factory called");
            assert!(Arc::ptr_eq(&got, &app));
            assert!(Arc::ptr_eq(&got, cdp.app_state()));
            let (status, _, body) = blocking(move || get(addr, "/ai/ping")).await;
            assert_eq!((status, body.as_str()), (200, "pong"));
            let (status, _, _) = blocking(move || get(addr, "/json/version")).await;
            assert_eq!(status, 200);
        }

        /// 合成済みの実 ai ルータ（`main` と同じ `default_router_factories`）で、`/json/*` と
        /// `/ai/snapshot` が同一リスナーから返ること（`AISNAP-6`・TASK-19.3）。
        #[tokio::test]
        async fn aisnap6_serves_json_and_ai_snapshot_on_same_listener() {
            let dir = TempDir::new();
            let app = open_app_state(&FixedStore(dir.path.clone())).unwrap();
            let (bound, cdp) = bind(
                &app,
                "127.0.0.1:0".parse().unwrap(),
                default_router_factories(),
            )
            .await
            .unwrap();
            let addr = bound.local_addr().unwrap();
            tokio::spawn(bound.run());
            let id = cdp.browser_id().as_str().to_string();

            let (status, _, body) = blocking(move || get(addr, "/json/version")).await;
            assert_eq!(status, 200);
            let v: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(
                v["webSocketDebuggerUrl"],
                format!("ws://127.0.0.1:{}/devtools/browser/{id}", addr.port())
            );
            let (status, _, _) = blocking(move || get(addr, "/json/list")).await;
            assert_eq!(status, 200);

            // 未ナビゲートでも 404 ではなく 409 が返る = ai ルータへ到達している（AISNAP-14）。
            let (status, _, body) = blocking(move || get(addr, "/ai/snapshot")).await;
            assert_eq!(status, 409);
            assert_eq!(
                serde_json::from_str::<Value>(&body).unwrap(),
                serde_json::json!({
                    "code": "no_navigation",
                    "message": "no navigation has been performed yet"
                })
            );
        }

        #[tokio::test]
        async fn aisnap6_ai_snapshot_returns_200_after_navigation_commit() {
            use fandhe_browser_core::NavigationResult;

            let dir = TempDir::new();
            let app = open_app_state(&FixedStore(dir.path.clone())).unwrap();
            let (bound, _cdp) = bind(
                &app,
                "127.0.0.1:0".parse().unwrap(),
                default_router_factories(),
            )
            .await
            .unwrap();
            let addr = bound.local_addr().unwrap();
            tokio::spawn(bound.run());

            let nav = app.navigation();
            let g = nav.begin_navigation().expect("begin");
            nav.commit_navigation(
                g,
                NavigationResult::new(
                    "https://example.com/",
                    "<title>Example Domain</title><h1>Example Domain</h1>",
                ),
            )
            .expect("commit");

            let (status, head, body) = blocking(move || get(addr, "/ai/snapshot")).await;
            assert_eq!(status, 200);
            assert!(
                head.to_ascii_lowercase()
                    .contains("content-type: application/json; charset=utf-8"),
                "{head}"
            );
            let v: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(v["url"], "https://example.com/");
            assert_eq!(v["tree"]["role"], "document");
            assert_eq!(v["tree"]["name"], "Example Domain");
        }

        /// 合成後も DNS rebinding 対策（Host 検証）が効くこと（SEC 系・OWASP A01/A05）。
        #[tokio::test]
        async fn sec_ai_snapshot_rejects_disallowed_host_on_composed_listener() {
            let dir = TempDir::new();
            let app = open_app_state(&FixedStore(dir.path.clone())).unwrap();
            let (bound, _cdp) = bind(
                &app,
                "127.0.0.1:0".parse().unwrap(),
                default_router_factories(),
            )
            .await
            .unwrap();
            let addr = bound.local_addr().unwrap();
            tokio::spawn(bound.run());

            let (status, _, body) = blocking(move || {
                http(
                    addr,
                    "GET /ai/snapshot HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n"
                        .to_string(),
                )
            })
            .await;
            assert_eq!(status, 403);
            let v: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(v["code"], "host_not_allowed");
        }
        // ---- CDP と独自 API の AppState 共有結合テスト（AISNAP-6・TASK-19.4・Issue #226） ----
        //
        // ai ⇔ cdp の crate 間依存は AGENTS.md で禁止のため、両者を合成できる cli に置く。
        // 実 HTML を取得する `Page.navigate` は、本番 `Fetcher` が内部アドレスを拒否する既定
        // （SEC-2）のためここでは駆動しない（cdp crate 内テストが担う）。ここでは取得を伴わず
        // 確定する `about:blank` と、拒否される遷移で「CDP が書いた共有状態を `/ai/snapshot`
        // が読む」経路を固定する。

        /// `/devtools/browser/{id}` へ WS 接続する（応答ヘッドは 1 バイトずつ読む）。
        fn ws_connect(addr: SocketAddr, browser_id: &str) -> TcpStream {
            let mut s = TcpStream::connect(addr).expect("connect");
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
            let req = format!(
                "GET /devtools/browser/{browser_id} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\
                 Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {WS_KEY}\r\n\
                 Sec-WebSocket-Version: 13\r\n\r\n",
                addr.port()
            );
            s.write_all(req.as_bytes()).unwrap();
            let mut buf = Vec::new();
            let mut b = [0u8; 1];
            while !buf.ends_with(b"\r\n\r\n") {
                assert_eq!(s.read(&mut b).expect("read head"), 1, "unexpected EOF");
                buf.push(b[0]);
            }
            let head = String::from_utf8(buf).unwrap();
            assert!(head.starts_with("HTTP/1.1 101"), "{head}");
            assert!(
                head.contains(&format!("Sec-WebSocket-Accept: {WS_ACCEPT}")),
                "{head}"
            );
            s
        }

        /// マスク付きテキストフレームを送る（125 バイト以下の 7 bit 長のみ）。
        fn ws_send_text(s: &mut TcpStream, text: &str) {
            let payload = text.as_bytes();
            assert!(
                payload.len() < 126,
                "test helper supports short frames only"
            );
            let key = [0x11u8, 0x22, 0x33, 0x44];
            let mut frame = vec![0x81, 0x80 | payload.len() as u8];
            frame.extend_from_slice(&key);
            frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ key[i % 4]));
            s.write_all(&frame).unwrap();
        }

        /// サーバー発の非マスクテキストフレームを 1 つ読んで JSON にする（7 bit / 16 bit 長）。
        fn ws_read_json(s: &mut TcpStream) -> Value {
            let mut h = [0u8; 2];
            s.read_exact(&mut h).expect("frame header");
            assert_eq!(h[0], 0x81, "expected FIN + text frame");
            assert_eq!(h[1] & 0x80, 0, "server frames must not be masked");
            let mut len = usize::from(h[1] & 0x7f);
            assert!(len <= 126, "unsupported frame length");
            if len == 126 {
                let mut ext = [0u8; 2];
                s.read_exact(&mut ext).expect("extended length");
                len = usize::from(u16::from_be_bytes(ext));
            }
            let mut payload = vec![0u8; len];
            s.read_exact(&mut payload).expect("payload");
            serde_json::from_slice(&payload).expect("json")
        }

        /// 合成サーバーを起動し、`https://example.com/` を確定済みにして返す。
        async fn spawn_with_committed_example() -> (SocketAddr, String, Arc<AppState>, TempDir) {
            use fandhe_browser_core::NavigationResult;

            let dir = TempDir::new();
            let app = open_app_state(&FixedStore(dir.path.clone())).unwrap();
            let (bound, cdp) = bind(
                &app,
                "127.0.0.1:0".parse().unwrap(),
                default_router_factories(),
            )
            .await
            .unwrap();
            let addr = bound.local_addr().unwrap();
            tokio::spawn(bound.run());
            assert!(Arc::ptr_eq(cdp.app_state(), &app));

            let nav = app.navigation();
            let g = nav.begin_navigation().expect("begin");
            nav.commit_navigation(
                g,
                NavigationResult::new(
                    "https://example.com/",
                    "<title>Example Domain</title><h1>Example Domain</h1>",
                ),
            )
            .expect("commit");
            let id = cdp.browser_id().as_str().to_string();
            (addr, id, app, dir)
        }

        async fn snapshot_json(addr: SocketAddr) -> Value {
            let (status, _, body) = blocking(move || get(addr, "/ai/snapshot")).await;
            assert_eq!(status, 200, "{body}");
            serde_json::from_str(&body).unwrap()
        }

        /// CDP `Page.navigate`（WS 経由）が書いた共有状態を `/ai/snapshot` が読むこと。
        #[tokio::test]
        async fn aisnap6_cdp_page_navigate_is_visible_to_ai_snapshot() {
            let (addr, id, app, _dir) = spawn_with_committed_example().await;
            let before = snapshot_json(addr).await;
            assert_eq!(before["url"], "https://example.com/");
            assert_eq!(before["tree"]["name"], "Example Domain");

            let frames = blocking(move || {
                let mut s = ws_connect(addr, &id);
                ws_send_text(
                    &mut s,
                    r#"{"id":1,"method":"Page.navigate","params":{"url":"about:blank"}}"#,
                );
                [
                    ws_read_json(&mut s),
                    ws_read_json(&mut s),
                    ws_read_json(&mut s),
                ]
            })
            .await;
            assert_eq!(frames[0]["id"], 1);
            assert_eq!(frames[0]["result"]["frameId"], "main");
            assert!(
                frames[0]["result"].get("errorText").is_none(),
                "{}",
                frames[0]
            );
            assert_eq!(frames[1]["method"], "Page.frameNavigated");
            assert_eq!(frames[1]["params"]["frame"]["url"], "about:blank");
            assert_eq!(frames[2]["method"], "Page.loadEventFired");

            let after = snapshot_json(addr).await;
            assert_eq!(after["url"], "about:blank");
            assert_eq!(after["tree"]["role"], "document");
            assert!(
                !after.to_string().contains("Example Domain"),
                "stale content: {after}"
            );
            assert_eq!(
                app.navigation().latest().expect("latest").url(),
                "about:blank"
            );
        }

        /// 拒否された CDP 遷移（内部アドレス）は共有状態を変えず、`/ai/snapshot` も不変（SEC-2）。
        #[tokio::test]
        async fn aisnap6_rejected_cdp_navigate_keeps_ai_snapshot_unchanged() {
            let (addr, id, _app, _dir) = spawn_with_committed_example().await;

            let (nav_resp, next) = blocking(move || {
                let mut s = ws_connect(addr, &id);
                ws_send_text(
                    &mut s,
                    r#"{"id":1,"method":"Page.navigate","params":{"url":"http://127.0.0.1:1/"}}"#,
                );
                let nav_resp = ws_read_json(&mut s);
                // イベントが出ていなければ、次に届くのは続けて送った未実装メソッドの応答。
                ws_send_text(
                    &mut s,
                    r#"{"id":2,"method":"Emulation.setUserAgentOverride"}"#,
                );
                (nav_resp, ws_read_json(&mut s))
            })
            .await;
            assert_eq!(nav_resp["id"], 1);
            assert_eq!(nav_resp["result"]["errorText"], "net::ERR_ACCESS_DENIED");
            assert_eq!(next["id"], 2);
            assert_eq!(next["error"]["code"], -32601);

            let after = snapshot_json(addr).await;
            assert_eq!(after["url"], "https://example.com/");
            assert_eq!(after["tree"]["name"], "Example Domain");
        }

        /// 1 回だけ応答するページの宛先を一覧に入れ、`store` のプロファイルで `launch` と同じ組み立て（[`bind_from_config`]）で起動する。
        /// 戻り値は `(ページのポート, サーバーのアドレス, browser id, CDP の状態)`。
        async fn spawn_listed_launch(
            store: &dyn ProfileStore,
        ) -> (u16, SocketAddr, String, Arc<CdpState>) {
            use crate::commands::test_support::serve_once;
            use fandhe_browser_core::AllowedTarget;

            let port = serve_once(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 21\r\n\
                 Connection: close\r\n\r\n<title>Listed</title>",
            );
            let target = format!("http://127.0.0.1:{port}");
            let targets = AllowedTargets::new([AllowedTarget::parse(&target).unwrap()]);
            let config = Config::from_toml_str("").unwrap();
            let disabled = || -> Arc<dyn Renderer> {
                Arc::new(fandhe_browser_core::render::DisabledRenderer::new())
            };
            let listed = ListedLaunch {
                targets,
                ai_renderer: disabled(),
            };
            let (bound, cdp) = bind_from_config(
                store,
                "127.0.0.1:0".parse().unwrap(),
                default_router_factories(),
                &config,
                disabled(),
                Some(listed),
            )
            .await
            .unwrap();
            let addr = bound.local_addr().unwrap();
            tokio::spawn(bound.run());
            let id = cdp.browser_id().as_str().to_string();
            (port, addr, id, cdp)
        }

        /// `method` を送り、同じ `id` の応答まで（間のイベントは捨てて）読む。
        fn cdp_call(
            s: &mut TcpStream,
            n: u32,
            method: &str,
            params: Value,
            session: Option<&str>,
        ) -> Value {
            let mut req = serde_json::json!({"id": n, "method": method, "params": params});
            if let Some(sid) = session {
                req["sessionId"] = sid.into();
            }
            ws_send_text(s, &req.to_string());
            loop {
                let v = ws_read_json(s);
                if v["id"] == n {
                    return v;
                }
            }
        }

        /// `(一覧の宛先, ポート違い)` へ順に `Page.navigate` し、2 つの応答を返す。
        fn navigate_listed_and_other(
            s: &mut TcpStream,
            port: u16,
            session: Option<&str>,
        ) -> (Value, Value) {
            let other = port.checked_add(1).unwrap_or(1);
            let nav = |s: &mut TcpStream, n, url: String| {
                cdp_call(
                    s,
                    n,
                    "Page.navigate",
                    serde_json::json!({"url": url}),
                    session,
                )
            };
            let ok = nav(s, 101, format!("http://127.0.0.1:{port}/"));
            let denied = nav(s, 102, format!("http://127.0.0.1:{other}/"));
            (ok, denied)
        }

        /// `CDP-8`・`RENDER-3`・`SEC-2`・TASK-134・MS-12: 一覧つきの起動では CDP だけが一覧の宛先を開け、ポート違いは断る。
        /// AI API は同じ宛先を断り、CDP が開いた文書も読めず撮れない（AI API の経路は空の一覧で判定する）。
        #[tokio::test]
        async fn cdp8_listed_launch_opens_target_only_for_cdp() {
            let dir = TempDir::new();
            let (port, addr, id, cdp) = spawn_listed_launch(&FixedStore(dir.path.clone())).await;
            let (ok, denied) = blocking(move || {
                let mut s = ws_connect(addr, &id);
                navigate_listed_and_other(&mut s, port, None)
            })
            .await;
            assert!(ok["result"].get("errorText").is_none(), "{ok}");
            assert_eq!(denied["result"]["errorText"], "net::ERR_ACCESS_DENIED");
            let cdp_url = cdp
                .app_state()
                .navigation()
                .latest()
                .expect("latest")
                .url()
                .to_string();
            assert_eq!(cdp_url, format!("http://127.0.0.1:{port}/"));

            let (status, _, body) = blocking(move || get(addr, "/ai/snapshot")).await;
            let v: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(
                (status, v["code"].as_str()),
                (409, Some("no_navigation")),
                "{body}"
            );
            let nav_body = format!(r#"{{"url":"http://127.0.0.1:{port}/"}}"#);
            let (status2, _, resp) = blocking(move || {
                http(
                    addr,
                    format!(
                        "POST /ai/navigate HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\
                         Content-Type: application/json\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n{nav_body}",
                        addr.port(),
                        nav_body.len()
                    ),
                )
            })
            .await;
            let v: Value = serde_json::from_str(&resp).unwrap();
            assert_eq!(
                (status2, v["code"].as_str()),
                (400, Some("invalid_params")),
                "{resp}"
            );
            // `AISNAP-19`・`RENDER-9`: AI API の撮影も、CDP が開いた一覧の宛先の文書を撮らない。
            let (status3, _, shot) = blocking(move || {
                http(
                    addr,
                    format!(
                        "POST /ai/screenshot HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\
                         Content-Type: application/json\r\nContent-Length: 2\r\n\
                         Connection: close\r\n\r\n{{}}",
                        addr.port()
                    ),
                )
            })
            .await;
            let v: Value = serde_json::from_str(&shot).unwrap();
            assert_eq!(
                (status3, v["code"].as_str()),
                (409, Some("no_navigation")),
                "{shot}"
            );
        }

        /// `CDP-8`・`RENDER-3`・`SEC-2`・TASK-134・MS-12: `--profile-dir` なし（プロファイルの取得器なし）の起動でも、
        /// `Dispatcher` 自身の取得器に一覧が届き、一覧の宛先を開けてポート違いは断る。
        #[tokio::test]
        async fn cdp8_listed_launch_without_profile_fetcher_uses_list() {
            let dir = TempDir::new();
            let store = OsDefaultStore(dir.path.clone());
            let (port, addr, id, cdp) = spawn_listed_launch(&store).await;
            assert!(cdp.app_state().profile_fetcher().is_none());
            let (ok, denied) = blocking(move || {
                let mut s = ws_connect(addr, &id);
                navigate_listed_and_other(&mut s, port, None)
            })
            .await;
            assert!(ok["result"].get("errorText").is_none(), "{ok}");
            assert_eq!(denied["result"]["errorText"], "net::ERR_ACCESS_DENIED");
            let url = cdp
                .app_state()
                .navigation()
                .latest()
                .expect("latest")
                .url()
                .to_string();
            assert_eq!(url, format!("http://127.0.0.1:{port}/"));
        }

        /// `CDP-8`・`RENDER-3`・`SEC-2`・TASK-134・MS-12: `Target.createBrowserContext` で作った context の取得器にも
        /// 一覧が届き、その context のページは一覧の宛先を開けてポート違いは断る。
        #[tokio::test]
        async fn cdp8_listed_launch_created_context_uses_list() {
            let dir = TempDir::new();
            let (port, addr, id, cdp) = spawn_listed_launch(&FixedStore(dir.path.clone())).await;
            let reg = Arc::clone(&cdp);
            let (ctx, ok, denied, info) = blocking(move || {
                let mut s = ws_connect(addr, &id);
                let params = serde_json::json!({"disposeOnDetach": true});
                let ctx = cdp_call(&mut s, 1, "Target.createBrowserContext", params, None);
                let ctx = ctx["result"]["browserContextId"]
                    .as_str()
                    .unwrap_or_else(|| panic!("{ctx}"))
                    .to_string();
                let params = serde_json::json!({"autoAttach": true, "flatten": true});
                cdp_call(&mut s, 2, "Target.setAutoAttach", params, None);
                let params = serde_json::json!({"url": "about:blank", "browserContextId": ctx});
                let req =
                    serde_json::json!({"id": 3, "method": "Target.createTarget", "params": params});
                ws_send_text(&mut s, &req.to_string());
                // 自動 attach の `Target.attachedToTarget` は応答より先に届くため、溜めて応答の targetId で選ぶ。
                let mut attached = Vec::new();
                let tid = loop {
                    let v = ws_read_json(&mut s);
                    if v["method"] == "Target.attachedToTarget" {
                        attached.push(v["params"].clone());
                    } else if v["id"] == 3 {
                        let t = v["result"]["targetId"].as_str();
                        break t.unwrap_or_else(|| panic!("{v}")).to_string();
                    }
                };
                let sid = attached
                    .iter()
                    .find(|p| p["targetInfo"]["targetId"] == tid.as_str())
                    .and_then(|p| p["sessionId"].as_str())
                    .expect("sessionId")
                    .to_string();
                let (ok, denied) = navigate_listed_and_other(&mut s, port, Some(&sid));
                // context は切断で破棄されるため、接続中に読む。
                let info = reg
                    .registry()
                    .targets()
                    .into_iter()
                    .find(|t| t.target_id().as_str() == tid);
                (ctx, ok, denied, info.expect("target"))
            })
            .await;
            assert!(ok["result"].get("errorText").is_none(), "{ok}");
            assert_eq!(denied["result"]["errorText"], "net::ERR_ACCESS_DENIED");
            assert_eq!(info.browser_context_id().as_str(), ctx);
            assert_eq!(info.url(), format!("http://127.0.0.1:{port}/"));
            // 既定の context の遷移状態は使われない。
            assert!(cdp.app_state().navigation().latest().is_none());
        }

        /// `CDP-8`・`AISNAP-6`・TASK-134: 一覧なしの起動は AI API と CDP が同じ状態を共有し、一覧つきは分ける。
        #[test]
        fn cdp8_ai_state_is_shared_only_without_list() {
            let dir = TempDir::new();
            let app = open_app_state(&FixedStore(dir.path.clone())).unwrap();
            // 操作モードを許す設定でも、一覧つきの AI 側では無効になることを確かめる。
            let config = Config::from_toml_str("[rendering]\ninteractive = true\n").unwrap();
            assert!(config.rendering().interactive());
            assert!(Arc::ptr_eq(&ai_app_state(&app, &config, None), &app));
            let listed = ListedLaunch {
                targets: AllowedTargets::default(),
                ai_renderer: Arc::new(fandhe_browser_core::render::DisabledRenderer::new()),
            };
            let ai = ai_app_state(&app, &config, Some(&listed));
            assert!(!Arc::ptr_eq(&ai, &app));
            assert!(Arc::ptr_eq(ai.profile(), app.profile()));
            assert!(!ai.interactive_allowed());
        }

        #[tokio::test]
        async fn cdp1_extra_router_conflict_is_rejected() {
            let dir = TempDir::new();
            let app = open_app_state(&FixedStore(dir.path.clone())).unwrap();
            let factory: RouterFactory = Box::new(|_| {
                Router::new().route("GET", "/json/version", |_, _| {
                    Response::new(200, Vec::new())
                })
            });
            let err = bind(&app, "127.0.0.1:0".parse().unwrap(), vec![factory])
                .await
                .err()
                .expect("conflict");
            assert!(matches!(err, StartupError::RouteConflict(_)));
        }

        /// `load_interactive` が呼ばれた回数を数え、`SessionLost` を返す偽の描画層（許可の結合テスト用）。
        #[derive(Default)]
        struct CountingRenderer {
            loads: std::sync::atomic::AtomicUsize,
        }

        impl Renderer for CountingRenderer {
            fn capture_screenshot(
                &self,
                _: &fandhe_browser_core::render::ScreenshotOptions,
            ) -> Result<
                fandhe_browser_core::render::Screenshot,
                fandhe_browser_core::render::RenderError,
            > {
                Err(fandhe_browser_core::render::RenderError::RenderingDisabled)
            }
            fn element_visibility(
                &self,
                _: &fandhe_browser_core::render::ElementRef,
            ) -> Result<
                fandhe_browser_core::render::ElementVisibility,
                fandhe_browser_core::render::RenderError,
            > {
                Err(fandhe_browser_core::render::RenderError::RenderingDisabled)
            }
            fn bounding_box(
                &self,
                _: &fandhe_browser_core::render::ElementRef,
            ) -> Result<
                fandhe_browser_core::render::BoundingBox,
                fandhe_browser_core::render::RenderError,
            > {
                Err(fandhe_browser_core::render::RenderError::RenderingDisabled)
            }
            fn load_interactive(
                &self,
                _: &fandhe_browser_core::render::PageRef,
            ) -> Result<
                fandhe_browser_core::render::InteractivePageLoad,
                fandhe_browser_core::render::RenderError,
            > {
                self.loads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err(fandhe_browser_core::render::RenderError::SessionLost)
            }
        }

        /// TASK-131・`AISNAP-16`・`AISNAP-21`・MS-11 の結合テスト: 設定から本番と同じ
        /// [`open_app_state_from_config`] と合成ルーターで立てた本体へ `POST /ai/navigate`（`mode: "interactive"`）を
        /// 送る。省略・`false` は 409 `interactive_unavailable` で描画層を呼ばず、`true` は描画層まで届く
        /// （偽の描画層の `SessionLost` が 409 `session_lost` として返る）。
        #[tokio::test]
        async fn aisnap16_config_gates_interactive_navigate_over_http() {
            for (toml, want_code, want_loads) in [
                ("", "interactive_unavailable", 0),
                (
                    "[rendering]\ninteractive = false\n",
                    "interactive_unavailable",
                    0,
                ),
                ("[rendering]\ninteractive = true\n", "session_lost", 1),
            ] {
                let config = Config::from_toml_str(toml).unwrap();
                let dir = TempDir::new();
                let renderer = Arc::new(CountingRenderer::default());
                let app = open_app_state_from_config(
                    &FixedStore(dir.path.clone()),
                    &config,
                    Arc::clone(&renderer) as Arc<dyn Renderer>,
                    &AllowedTargets::default(),
                )
                .unwrap();
                let (bound, _cdp) = bind(
                    &app,
                    "127.0.0.1:0".parse().unwrap(),
                    default_router_factories(),
                )
                .await
                .unwrap();
                let addr = bound.local_addr().unwrap();
                tokio::spawn(bound.run());

                let body = r#"{"url":"https://a.example/","mode":"interactive"}"#;
                let (status, _, resp) = blocking(move || {
                    http(
                        addr,
                        format!(
                            "POST /ai/navigate HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\
                             Content-Type: application/json\r\nContent-Length: {}\r\n\
                             Connection: close\r\n\r\n{body}",
                            addr.port(),
                            body.len()
                        ),
                    )
                })
                .await;
                let v: Value = serde_json::from_str(&resp).unwrap();
                assert_eq!(
                    (status, v["code"].as_str()),
                    (409, Some(want_code)),
                    "{toml:?}"
                );
                assert_eq!(
                    renderer.loads.load(std::sync::atomic::Ordering::SeqCst),
                    want_loads,
                    "{toml:?}"
                );
            }
        }
    }

    /// TASK-131・`AISNAP-16`・`AISNAP-21`・MS-11: 設定キー `[rendering] interactive` の値が、本番の `run` と同じ
    /// [`open_app_state_from_config`] を通って共通状態の操作モードの許可になる（省略・`false` は許さない）。
    #[test]
    fn aisnap16_interactive_permission_follows_config() {
        for (toml, want) in [
            ("", false),
            ("[rendering]\ninteractive = false\n", false),
            ("[rendering]\ninteractive = true\n", true),
        ] {
            let config = fandhe_browser_core::Config::from_toml_str(toml).unwrap();
            let dir = support::TempDir::new();
            let app = open_app_state_from_config(
                &support::FixedStore(dir.path.clone()),
                &config,
                Arc::new(fandhe_browser_core::render::DisabledRenderer::new()),
                &AllowedTargets::default(),
            )
            .unwrap();
            assert_eq!(app.interactive_allowed(), want, "{toml:?}");
        }
    }

    /// `PROF-7`・`SEC-2`・TASK-139・MS-11: 設定キー `[profile] login_origins` の値が、本番の `run` と同じ
    /// [`open_app_state_from_config`] を通って、ログインを保存してよいサイトになる（省略なら、どこも許さない）。
    #[test]
    fn prof_7_login_origins_follow_config() {
        use fandhe_browser_core::state::LoginError;
        for (toml, allowed) in [
            ("", false),
            ("[profile]\nlogin_origins = [\"https://a.example\"]\n", true),
        ] {
            let config = fandhe_browser_core::Config::from_toml_str(toml).unwrap();
            let dir = support::TempDir::new();
            let app = open_app_state_from_config(
                &support::FixedStore(dir.path.clone()),
                &config,
                Arc::new(fandhe_browser_core::render::DisabledRenderer::new()),
                &AllowedTargets::default(),
            )
            .unwrap();
            let g = app.navigation().current_generation();
            let e = app
                .save_interactive_login(g, "https://a.example")
                .unwrap_err();
            assert_eq!(!matches!(e, LoginError::NotAllowed), allowed, "{toml:?}");
        }
    }

    /// `PROF-7`・TASK-116・MS-3: プロファイルを明示したときだけ、Cookie を保存・送出する取得器を持つ。
    #[test]
    fn prof_7_profile_cookies_need_explicit_profile() {
        use support::OsDefaultStore;
        let (a, b) = (support::TempDir::new(), support::TempDir::new());
        let explicit = open_app_state(&support::FixedStore(a.path.clone())).unwrap();
        let os_default = open_app_state(&OsDefaultStore(b.path.clone())).unwrap();
        assert!(explicit.profile_fetcher().is_some());
        assert!(os_default.profile_fetcher().is_none());
    }

    /// SEC-4・TASK-127 の受け入れ条件: `bind` は loopback 以外のアドレスを bind の前に拒否する（`/ai/navigate`
    /// を足しても、外のインターフェースへ出す経路を作らない）。
    #[tokio::test]
    async fn sec4_bind_rejects_non_loopback() {
        let dir = support::TempDir::new();
        let app = open_app_state(&support::FixedStore(dir.path.clone())).unwrap();
        for addr in ["0.0.0.0:0", "[::]:0"] {
            match bind(&app, addr.parse().unwrap(), default_router_factories()).await {
                Err(StartupError::NonLoopbackAddr) => {}
                Err(e) => panic!("{addr}: unexpected error: {e}"),
                Ok(_) => panic!("{addr}: must not bind"),
            }
        }
    }

    /// 定例の撮影用の内部の入口（TASK-127）。cli の `#[ignore]` テストとして置き、配布するバイナリと通常のビルドには
    /// 入らない。設定ファイルを読まずに操作モードを許す。
    ///
    /// 実ホスト（`FANDHE_BROWSER_RENDER_HOST`）を egress 隔離つき（`required`）でつなぎ、操作モードを許した
    /// 本体を loopback に立てて、止められるまで待つ。bind 先は `127.0.0.1` 固定で、ポートは
    /// `FANDHE_INTERACTIVE_DEMO_PORT`（省略時は OS の割り当て）。手順は README には書かない。
    #[tokio::test]
    #[ignore = "manual: interactive demo server (TASK-127). Needs FANDHE_BROWSER_RENDER_HOST"]
    async fn interactive_demo_server() {
        use fandhe_browser_core::EgressIsolationMode;
        use fandhe_browser_profile::ProfileStore;
        let renderer =
            crate::render_host::renderer_from_process(None, EgressIsolationMode::Required)
                .expect("render host (set FANDHE_BROWSER_RENDER_HOST)");
        let dir = support::TempDir::new();
        let profile = support::FixedStore(dir.path.clone())
            .open_or_create()
            .expect("profile");
        let app =
            Arc::new(AppState::new(Arc::new(profile), renderer).allow_interactive_for_tests());
        let port: u16 = std::env::var("FANDHE_INTERACTIVE_DEMO_PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(0);
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let (bound, _cdp) = bind(&app, addr, default_router_factories())
            .await
            .expect("bind");
        eprintln!(
            "interactive demo listening on http://{}",
            bound.local_addr().expect("addr")
        );
        bound.run().await.expect("serve");
    }

    pub(crate) mod support {
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use fandhe_browser_profile::{ProfileError, ProfileStore, ResolvedRoot, RootSource};

        static COUNTER: AtomicUsize = AtomicUsize::new(0);

        /// 一時ディレクトリ（drop で再帰削除。外部依存は追加しない）。
        ///
        /// `.0` は自前で新規作成した親ディレクトリ配下の未作成パス（プロファイルルート用）。
        /// 親は `create_dir` の排他的作成に成功したものだけを使い、既存パスと衝突した場合は
        /// 連番を進めて別名を選ぶ。drop では自分が作った親だけを削除する。
        pub(crate) struct TempDir {
            pub(crate) owned: PathBuf,
            pub(crate) path: PathBuf,
        }

        impl TempDir {
            pub(crate) fn new() -> Self {
                let base = fandhe_browser_profile::test_base_dir();
                loop {
                    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
                    let owned = base.join(format!("fandhe-cli-test-{}-{n}", std::process::id()));
                    match std::fs::create_dir(&owned) {
                        Ok(()) => {
                            let path = owned.join("profile");
                            return Self { owned, path };
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                        Err(e) => panic!("failed to create test temp dir: {e}"),
                    }
                }
            }
        }

        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.owned);
            }
        }

        /// 固定パスを返すストア（テスト専用）。
        pub(crate) struct FixedStore(pub(crate) PathBuf);

        impl ProfileStore for FixedStore {
            fn resolve_root(&self) -> Result<ResolvedRoot, ProfileError> {
                Ok(ResolvedRoot::new(self.0.clone(), RootSource::Explicit))
            }
        }

        /// OS 既定の保存先として返すストア（`--profile-dir` なしの起動。プロファイルの取得器を持たない。テスト専用）。
        pub(crate) struct OsDefaultStore(pub(crate) PathBuf);

        impl ProfileStore for OsDefaultStore {
            fn resolve_root(&self) -> Result<ResolvedRoot, ProfileError> {
                Ok(ResolvedRoot::new(self.0.clone(), RootSource::OsDefault))
            }
        }
    }
}
