//! fetch: URL からの HTTP/HTTPS 取得を担うモジュール。
//!
//! `cdp`（`Page.navigate` 等）や将来の CLI から呼ばれ、取得した生のバイト列を `parse`（TASK-24.4）へ渡す下位レイヤー（TASK-24.2・ビヘイビア `CORE-1`）。
//! ネットワーク応答は信頼できない外部入力として扱い、次を徹底する（coding-rust.md「エラーハンドリング」・security.md「不安全な設計」「SSRF」）:
//!
//! - 全体タイムアウト・接続タイムアウト・リダイレクト回数・レスポンス本文の各上限を [`FetchOptions`] で設定し、超過時は `panic` せず [`crate::Error`] を返す。
//! - `http`/`https` 以外の scheme（`file:` 等）は要求前・リダイレクト先の両方で拒否する。
//! - 接続先アドレス（初回・各リダイレクト先の双方、DNS 解決結果・IP リテラル host の双方）がループバック・プライベート等の内部アドレスなら、
//!   [`FetchOptions::allow_private_network_access`] が `false`（既定）のとき拒否する（DNS 名は [`SafeResolver`]、IP リテラルは [`reject_disallowed_address`]。
//!   IP リテラルは hyper-util が DNS 解決を経由せず直接使うため `SafeResolver` だけでは検出できない）。`localhost` への到達に正当な用途があるため、呼び出し側が明示的に opt-in できる。
//! - 起動時に許す宛先の一覧（[`AllowedTargets`]。`RENDER-3`・`SEC-2`・TASK-134・MS-12）に (scheme, host, port) が一致する URL は、同じ検査点で通す。
//!   一覧が空でなければ、主フレーム（[`Fetcher::get`]・[`check_main_frame_url`]）だけは公開先を含め一覧の外を断る。
//!   主フレーム・サブリソース・ページ内の取得は別の `Client` で、リダイレクトの検査も別に持つ（主フレームの制限をサブリソースへ及ぼさない）。
//! - 外部入力の経路（レスポンスヘッダ・本文）で `unwrap`/`expect`/添字アクセスを使わない。
//! - DNS 解決（[`SafeResolver`]）は名前解決のたびに専用の OS スレッドを生成するため、同時実行数に [`MAX_CONCURRENT_DNS_RESOLUTIONS`] の上限を設け、
//!   上限到達時は新規スレッドを生成せず [`crate::Error::TooManyConcurrentDnsResolutions`] を返す（無制限なスレッド生成による DoS を防ぐ）。
//!
//! async API（[`Fetcher::get`]）のみを提供し、`reqwest::blocking` は使わない（tokio ランタイム内から呼ぶと panic するため。CDP サーバー（TASK-41）は tokio 前提）。
//! # 範囲外（将来仕様。REPAIR-3: 実装済みを装わない。いずれも対応 TASK・MS は未割当）
//! - `file:` の取得。DNS リバインディング対策の強化（TOCTOU: [`SafeResolver`] は解決の都度検証するが、解決と TCP 接続確立の間に別 IP へ切り替わる極端な race までは保証しない）。
//! - 文字コード判定（`CORE-5` (7)・`TASK-25`・`MS-3`。本文は常にバイト列で返す）。
//! - gzip 等の展開・HTTP/2・プロキシ設定（挙動の決定性を優先し、`no_proxy()` で環境変数のプロキシ設定を無視する）。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use fandhe_browser_profile::Profile;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{COOKIE, LOCATION};
use reqwest::redirect::Policy;
use reqwest::{Client, ClientBuilder, Url};

use crate::allowed_targets::{AllowedTargets, CLOUD_METADATA_V4};
use crate::blocking::run_blocking;
use crate::cookie_jar::{CookieJar, SaveFailureHook, Saving};
use crate::error::{Error, Result};
use crate::observability::{OperationKind, OperationRecorder, RecorderHandle};

/// デフォルトの全体タイムアウト（30 秒）。
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
/// デフォルトの接続タイムアウト（10 秒）。
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// デフォルトの最大リダイレクト回数。
const DEFAULT_MAX_REDIRECTS: usize = 10;
/// デフォルトの最大レスポンス本文サイズ（16 MiB）。
const DEFAULT_MAX_BODY_BYTES: u64 = 16 * 1024 * 1024;

/// 本文読み込み用バッファの初期確保サイズの上限（64 KiB）。
///
/// `Content-Length` ヘッダは外部入力であり、事前検査（[`Fetcher::get`]）を
/// 通過した後でも `max_body_bytes` に近い巨大な値を偽って宣言し得る
/// （ヘッダ自体は上限以下でも、単に大きい確保を要求してくる場合）。
/// 初期確保をこの固定上限で頭打ちにし、実際の受信量に応じて `extend_from_slice`
/// が必要な分だけ再確保するようにすることで、宣言だけによるアロケーション
/// の増幅（DoS。security.md「不安全な設計」）を避ける。
const INITIAL_BODY_CAPACITY_LIMIT: u64 = 64 * 1024;

/// `Fetcher::new` の呼び出し元が指定する取得条件。
///
/// `#[non_exhaustive]` により、後続タスクでのフィールド追加（gzip 展開の
/// 有効化等）が呼び出し側の構造体リテラル初期化を破壊的変更にしない
/// （REPAIR-4: 戻り値・入力は将来拡張できる構造にする）。`Default` と
/// `with_*` メソッドで組み立てる。
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct FetchOptions {
    /// リクエスト全体のタイムアウト（接続確立からレスポンス完了まで）。
    pub timeout: Duration,
    /// TCP/TLS 接続確立のタイムアウト。
    pub connect_timeout: Duration,
    /// 許可する最大リダイレクト回数。リダイレクト先への遷移がこの回数を
    /// 超えた時点（`attempt.previous().len() > max_redirects` となった
    /// 時点）で [`Error::TooManyRedirects`] を返す。
    pub max_redirects: usize,
    /// 許可する最大レスポンス本文サイズ（バイト）。`Content-Length` による
    /// 事前検査と、ストリーミング読み込み中の逐次検査の両方で使う。
    pub max_body_bytes: u64,
    /// ループバック・プライベートアドレス等の内部アドレスへの接続を許可
    /// するか（既定 `false` = 拒否）。
    ///
    /// `false` の場合、初回リクエスト・各リダイレクト先の双方について、
    /// DNS 名は解決結果を（[`SafeResolver`]）、IP リテラル host はそのまま
    /// （[`reject_disallowed_address`]）検査し、内部アドレスであれば接続前に
    /// [`Error::DisallowedAddress`] を返す（security.md「SSRF」）。ブラウザ的
    /// な用途では `localhost`（開発サーバー等）への到達が正当な場合がある
    /// ため、呼び出し側が明示的に `true` を設定すれば許可できる。既定は
    /// 安全側（拒否）に倒す。
    pub allow_private_network_access: bool,
    /// 起動時に許す内側の宛先（既定は空）。[`FetchOptions::with_allowed_targets`] で渡す。
    allowed_targets: AllowedTargets,
    /// 操作レコードの記録先（`REPAIR-9`・`TASK-10.2.1`）。既定は無効。
    recorder: RecorderHandle,
    session_cookies: bool,
}

impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            max_redirects: DEFAULT_MAX_REDIRECTS,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            allow_private_network_access: false,
            allowed_targets: AllowedTargets::default(),
            recorder: RecorderHandle::default(),
            session_cookies: false,
        }
    }
}

impl FetchOptions {
    /// 既定値で [`FetchOptions`] を作る（[`Default`] と同義）。
    pub fn new() -> Self {
        Self::default()
    }

    /// [`Fetcher::get`] の操作レコードの記録先を設定する（`REPAIR-9`・`TASK-10.2.1`）。
    ///
    /// 1 回の `get` につきレコード 1 件（操作種別 `Fetch`）。4xx/5xx は `Ok` のため
    /// `Success`。URL・host・本文はレコードに含めない。未設定なら記録しない。
    #[must_use]
    pub fn with_recorder(mut self, recorder: Arc<dyn OperationRecorder>) -> Self {
        self.recorder = RecorderHandle::new(recorder);
        self
    }

    /// [`Fetcher::get`] が Cookie を覚えて返すかを設定する（既定 `false`。`PROF-7`・`CORE-5` (8)）。
    ///
    /// Cookie は `Fetcher` ごとにメモリ上へ持つ（プロファイルへの保存は [`Fetcher::with_profile`]）。別のプロファイル・ブラウザコンテキストと
    /// 同じ `Fetcher` を共有すると Cookie も共有されるため、共有する `Fetcher` では有効にしない。
    /// `get` 以外の取得（スクリプト・ページ内取得・module）では送らず、覚えない。
    /// 有効にすると、リダイレクト先の要求に `Referer` を付けない。
    #[must_use]
    pub fn with_session_cookies(mut self, session_cookies: bool) -> Self {
        self.session_cookies = session_cookies;
        self
    }

    /// リクエスト全体のタイムアウトを設定する。
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// 接続確立のタイムアウトを設定する。
    #[must_use]
    pub fn with_connect_timeout(mut self, connect_timeout: Duration) -> Self {
        self.connect_timeout = connect_timeout;
        self
    }

    /// 許可する最大リダイレクト回数を設定する。
    #[must_use]
    pub fn with_max_redirects(mut self, max_redirects: usize) -> Self {
        self.max_redirects = max_redirects;
        self
    }

    /// 許可する最大レスポンス本文サイズ（バイト）を設定する。
    #[must_use]
    pub fn with_max_body_bytes(mut self, max_body_bytes: u64) -> Self {
        self.max_body_bytes = max_body_bytes;
        self
    }

    /// ループバック・プライベートアドレス等の内部アドレスへの接続許可を
    /// 設定する（既定 `false`。`true` にすると `localhost` 等の開発用途を
    /// 許可する。security.md「SSRF」・[`FetchOptions::allow_private_network_access`]）。
    #[must_use]
    pub fn with_allow_private_network_access(mut self, allow_private_network_access: bool) -> Self {
        self.allow_private_network_access = allow_private_network_access;
        self
    }

    /// 起動時に許す内側の宛先の一覧を設定する（`RENDER-3`・`SEC-2`・TASK-134・MS-12）。
    ///
    /// - 前提: 一覧は起動引数だけから作る。AI API・MCP の経路の取得器には渡さない（空のまま）
    /// - 主フレームは [`Fetcher::get`]・[`Fetcher::validate_main_frame_url`]、サブリソースはそれ以外の取得の口を使う
    #[must_use]
    pub fn with_allowed_targets(mut self, allowed_targets: AllowedTargets) -> Self {
        self.allowed_targets = allowed_targets;
        self
    }

    /// 起動時に許す内側の宛先の一覧（`RENDER-3`・`SEC-2`・TASK-134・MS-12）。描画ホストの検査へ同じ一覧を渡すために使う。
    pub fn allowed_targets(&self) -> &AllowedTargets {
        &self.allowed_targets
    }

    /// 各フィールドが `Fetcher::new` で受理できる値かを検証する
    /// （ゼロ値は「即座に失敗する設定」であり呼び出し側の誤りである
    /// 可能性が高いため、`InvalidInput` として早期に拒否する）。
    fn validate(&self) -> Result<()> {
        if self.timeout.is_zero() {
            return Err(Error::InvalidInput {
                message: "FetchOptions::timeout must not be zero".to_string(),
            });
        }
        if self.connect_timeout.is_zero() {
            return Err(Error::InvalidInput {
                message: "FetchOptions::connect_timeout must not be zero".to_string(),
            });
        }
        if self.max_body_bytes == 0 {
            return Err(Error::InvalidInput {
                message: "FetchOptions::max_body_bytes must not be zero".to_string(),
            });
        }
        Ok(())
    }
}

/// [`Fetcher`] が送る `User-Agent` で、JS shim の `navigator.userAgent` が返す値と同一の
/// 単一の定義（`JS-5`・`SEC-2`。TASK-108・#779）。自動化ブラウザであることを正直に示し、
/// 実ブラウザを装う値へ変えない（security.md「偽装・回避機能の禁止」）。
pub const USER_AGENT: &str = concat!("fandhe-browser/", env!("CARGO_PKG_VERSION"));

/// HTTP/HTTPS でページを取得するクライアント。内部に `reqwest::Client` を
/// 保持し、接続プールを再利用する（呼び出しのたびに構築しない）。
///
/// `cdp` の `Page.navigate` ハンドラ・将来の CLI から生成・保持され、
/// [`Fetcher::get`] を介して呼び出される想定（TASK-24.2・CORE-1）。
pub struct Fetcher {
    /// 主フレーム（[`Fetcher::get`]）専用。一覧が空なら `client` と同じ。
    main_frame_client: Client,
    /// サブリソース（[`Fetcher::get_with_max_body`]）専用。
    client: Client,
    /// ページ内取得専用。リダイレクト先が最初の要求と別オリジンなら送信前に打ち切る。
    page_client: Client,
    /// Cookie を覚える取得。`FetchOptions::with_session_cookies` が真のときだけ持つ。
    cookies: Option<CookieSession>,
    options: FetchOptions,
}

/// Cookie と、リダイレクトを自動でたどらないクライアント（[`Fetcher::get_with_cookies`] 用）。
struct CookieSession {
    client: Client,
    jar: Mutex<CookieJar>,
}

impl CookieSession {
    fn jar(&self) -> std::sync::MutexGuard<'_, CookieJar> {
        self.jar
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// rustls の crypto provider を 1 回だけ install するためのガード。
///
/// `Fetcher::new` は複数回呼ばれ得るが、`rustls::crypto::CryptoProvider` の
/// install はプロセス全体で 1 回のみ許可される（2 回目以降は `Err` を返す）。
/// 既に別の provider（例: 呼び出し元アプリケーションが独自に install した
/// もの）が入っている場合は、そのエラーを無視して既存の provider を使う
/// （`unwrap` しない。coding-rust.md「エラーハンドリング」）。
static CRYPTO_PROVIDER_INIT: OnceLock<()> = OnceLock::new();

fn ensure_crypto_provider_installed() {
    CRYPTO_PROVIDER_INIT.get_or_init(|| {
        // 戻り値の `Result<(), Arc<CryptoProvider>>` は「既に別の provider が
        // install 済み」を示すだけで、この crate にとってはどちらの provider
        // が実際に使われるかに関わらず後続の TLS 接続は成立する。
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// リダイレクトポリシーが打ち切りを検出したときに埋め込む非公開マーカー。
/// `reqwest::Error::source()` を辿って `downcast_ref` で判定するためだけに
/// 存在し、Display 文字列を外部へ公開しない（送信エラーの写像内で判定した
/// 後、`Error::TooManyRedirects`/`Error::DisallowedScheme` へ書き換える）。
#[derive(Debug)]
enum RedirectMarker {
    TooManyRedirects {
        limit: usize,
    },
    DisallowedScheme {
        scheme: String,
    },
    /// リダイレクト先の host が IP リテラルで、かつループバック・
    /// プライベートアドレス等の内部アドレスである場合（security.md
    /// 「SSRF」）。[`SafeResolver`] は IP リテラル host に対しては呼ばれない
    /// （hyper-util の `HttpConnector` が IP リテラルを DNS 解決なしで直接
    /// 使うため。`try_parse` 経路）ため、`Policy::custom` 側でも
    /// [`reject_disallowed_address`] を呼んで同じ検証をする。
    DisallowedAddress {
        address: String,
    },
    /// ページ内取得（[`Fetcher::get_for_page_net`]）で、リダイレクト先が最初の要求と
    /// 別オリジンになった場合（`JS-8`）。CORS 未実装の間は送信前に打ち切る。
    CrossOriginRedirect,
}

impl std::fmt::Display for RedirectMarker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RedirectMarker::TooManyRedirects { limit } => {
                write!(f, "too many redirects (limit: {limit})")
            }
            RedirectMarker::DisallowedScheme { scheme } => {
                write!(f, "disallowed redirect scheme: {scheme}")
            }
            RedirectMarker::CrossOriginRedirect => {
                write!(f, "cross-origin redirect is not allowed")
            }
            RedirectMarker::DisallowedAddress { address } => {
                write!(f, "disallowed redirect target address: {address}")
            }
        }
    }
}

impl std::error::Error for RedirectMarker {}

/// [`SafeResolver`] が内部アドレスを検出したときに埋め込む非公開マーカー。
/// `RedirectMarker` と同じ downcast の仕組み（[`map_reqwest_error`]）で
/// [`Error::DisallowedAddress`] へ書き換える。
#[derive(Debug)]
struct DisallowedAddressMarker {
    address: IpAddr,
}

/// 同時に起動できる DNS 解決専用スレッド（[`resolve_blocking`]）の上限。
///
/// `SafeResolver::resolve` は名前解決のたびに `resolve_blocking` を呼び、
/// 都度専用の OS スレッドを新規生成する。外部から多数の異なる URL を
/// 取得させられる経路（`cdp` の `Page.navigate` 等）では、DNS 応答が
/// 遅延・停止してもこの同期呼び出しは中断されないため、上限を設けないと
/// スレッド・メモリが無制限に増える（security.md「不安全な設計」）。
/// 値はプロセス全体で共有するリソース
/// 上限の経験則的な固定値であり、`FetchOptions` のフィールドにはしない
/// （`Fetcher` インスタンスごとに変えられると、複数の `Fetcher` を生成
/// された場合に上限の意味が失われるため）。
const MAX_CONCURRENT_DNS_RESOLUTIONS: usize = 64;

/// 現在実行中の DNS 解決スレッド数。プロセス全体で共有し、
/// [`resolve_blocking`] がスレッド生成前に
/// [`try_acquire_dns_resolution_slot`] で確保、スレッド完了時に
/// [`release_dns_resolution_slot`] で解放する。
static ACTIVE_DNS_RESOLUTIONS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// 実行中の DNS 解決スレッド数が [`MAX_CONCURRENT_DNS_RESOLUTIONS`] 未満で
/// あれば 1 枠確保する（CAS ループ）。確保できた場合のみ `true` を返す。
/// 呼び出し元（[`resolve_blocking`]）は、スレッド生成に成功した場合・
/// 失敗した場合のいずれの経路でも必ず [`release_dns_resolution_slot`] を
/// 呼んで解放する契約を守る。
fn try_acquire_dns_resolution_slot() -> bool {
    use std::sync::atomic::Ordering;
    let mut current = ACTIVE_DNS_RESOLUTIONS.load(Ordering::Relaxed);
    loop {
        if current >= MAX_CONCURRENT_DNS_RESOLUTIONS {
            return false;
        }
        match ACTIVE_DNS_RESOLUTIONS.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => return true,
            Err(observed) => current = observed,
        }
    }
}

/// [`try_acquire_dns_resolution_slot`] で確保した枠を解放する。
fn release_dns_resolution_slot() {
    ACTIVE_DNS_RESOLUTIONS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
}

/// [`resolve_blocking`] が同時実行の DNS 解決スレッド上限
/// （[`MAX_CONCURRENT_DNS_RESOLUTIONS`]）に達したときに埋め込む非公開
/// マーカー。`DisallowedAddressMarker` と同じ downcast の仕組み
/// （[`map_reqwest_error`]）で [`Error::TooManyConcurrentDnsResolutions`]
/// へ書き換える。
#[derive(Debug)]
struct TooManyDnsResolutionsMarker;

impl std::fmt::Display for TooManyDnsResolutionsMarker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "too many concurrent DNS resolutions (limit: {MAX_CONCURRENT_DNS_RESOLUTIONS})"
        )
    }
}

impl std::error::Error for TooManyDnsResolutionsMarker {}

impl std::fmt::Display for DisallowedAddressMarker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "disallowed target address: {}", self.address)
    }
}

impl std::error::Error for DisallowedAddressMarker {}

/// [`reqwest::dns::Resolve`] へ渡す `BoxError`（`reqwest` 内部の型 alias は
/// `pub(crate)` のため名指しできず、同じ具象型を直接綴る）。
type DnsBoxError = Box<dyn std::error::Error + Send + Sync>;

/// IPv4 アドレスが一般公開向けの到達性を持たない特殊用途アドレスかを
/// 判定する（security.md「SSRF」）。
///
/// `std::net::Ipv4Addr` の安定 API（`is_loopback`・`is_private` 等）は
/// IANA の "IANA IPv4 Special-Purpose Address Registry" の一部しか
/// カバーしない（共有アドレス空間 `100.64.0.0/10`・ベンチマーク用
/// `198.18.0.0/15` 等が抜け落ちる）ため、それらだけでは内部・非公開
/// アドレスの一部を許可してしまう。ここでは「一般公開アドレスとして
/// 到達を許可してよい」を明確に定義し、レジストリに列挙された特殊用途
/// ブロックを漏れなく列挙することでその補集合（= 拒否対象）を判定する
/// （個別分類の enum ではなく既知ブロックの網羅的な denylist で
/// allowlist と同義の判定にする）。
fn is_disallowed_ipv4(v4: Ipv4Addr) -> bool {
    let octets = v4.octets();
    v4.is_loopback() // 127.0.0.0/8
        || v4.is_private() // 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16
        || v4.is_link_local() // 169.254.0.0/16
        || v4.is_unspecified() // 0.0.0.0
        || v4.is_broadcast() // 255.255.255.255
        || v4.is_documentation() // 192.0.2.0/24, 198.51.100.0/24, 203.0.113.0/24
        || octets[0] == 0 // 0.0.0.0/8 ("this network")
        || (octets[0] == 100 && (64..=127).contains(&octets[1])) // 100.64.0.0/10 共有アドレス空間（CGN）
        || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0) // 192.0.0.0/24 IETF Protocol Assignments
        || (octets[0] == 192 && octets[1] == 88 && octets[2] == 99) // 192.88.99.0/24 6to4 Relay Anycast
        || (octets[0] == 198 && (18..=19).contains(&octets[1])) // 198.18.0.0/15 ベンチマーク用
        || octets[0] >= 224 // 224.0.0.0/4 マルチキャスト + 240.0.0.0/4 予約済み
        || CLOUD_METADATA_V4.contains(&v4) // 公開の範囲にあるクラウドの管理用（RENDER-3・SEC-2）
}

/// IPv6 アドレスが非推奨のサイトローカルブロック `fec0::/10`
/// （RFC 3879 で非推奨だが到達可能な環境が残る内部アドレス）に属するかを
/// 判定する。`std::net::Ipv6Addr` にはこの判定の安定 API が無い
/// （`is_unique_local` は現行の `fc00::/7` のみを対象とし `fec0::/10` を
/// カバーしない）ため、先頭 10 ビット（`segments()[0] & 0xffc0 == 0xfec0`）
/// を直接検査する（CORE-1）。
fn is_ipv6_site_local(v6: Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xffc0) == 0xfec0
}

/// IPv6 アドレスに埋め込まれた IPv4 が拒否対象か（曖昧で拒否する場合を含む）を返す
/// （CORE-1・RENDER-3。[`is_disallowed_address`] から呼ばれ、fetch と render の egress プロキシの双方に効く）。取り出し位置は形式ごとに次のとおり。
/// - v4-mapped `::ffff:0:0/96`・IPv4 互換 `::/96`（RFC 4291）・NAT64 既知 `64:ff9b::/96`（RFC 6052）: 末尾 32 ビット
/// - IPv4-translated `::ffff:0:0:0/96`（RFC 2765・RFC 6145 の SIIT）: 末尾 32 ビット（`::ffff:0:7f00:1` は 127.0.0.1 として拒否する）
/// - 6to4 `2002::/16`（RFC 3056）: ビット 16〜47
/// - Teredo `2001::/32`（RFC 4380）: サーバー（ビット 32〜63）と、反転されたクライアント（末尾 32 ビット）の両方。どちらかが拒否対象なら拒否する
/// - NAT64 ローカル用 `64:ff9b:1::/48`（RFC 8215）: 運用者が /48〜/96 のどの長さでも使え IPv4 の位置がアドレスだけでは決まらない
///   （`64:ff9b:1::800:0` は /96 なら公開 8.0.0.0、/64 なら内部 0.0.0.8）ため、/48 全体を fail-closed で拒否する
///
/// 判定しないもの（残余リスク。CORE-1・RENDER-3）:
/// - 運用者が独自に決めた NAT64 プレフィクス（RFC 6052 §2.2 の /32〜/64 を含むネットワーク固有プレフィクス。例: `2001:db8:64::/96`）: プレフィクス長と
///   IPv4 の位置がアドレスだけでは決まらずコードでは判別できない。独自プレフィクスで DNS64/NAT64 を運用する環境では、内部 IPv4 宛ての合成アドレスが許可されうる。
///   egress は netns 隔離（RENDER-3）など別の層でも抑える前提とする
/// - ISATAP（`…:0:5efe:a.b.c.d`）: ISATAP ルーター宛ての通信で、埋め込まれた IPv4 へ直接は届かないため対象外
fn is_disallowed_embedded_ipv4(v6: Ipv6Addr) -> bool {
    embedded_ipv4_matches(v6, is_disallowed_ipv4)
}

/// IPv6 に埋め込まれた IPv4 のどれかが `pred` を満たすか（形式の一覧は [`is_disallowed_embedded_ipv4`]）。
///
/// - 戻り値: 埋め込みの形でなければ `false`。IPv4 の位置が決まらない NAT64 ローカル用 /48 は `pred` によらず `true`
/// - 一覧の構築時の拒否（`allowed_targets`）と fetch の拒否が同じ分類を使うための唯一の判定
pub(crate) fn embedded_ipv4_matches(v6: Ipv6Addr, pred: impl Fn(Ipv4Addr) -> bool) -> bool {
    let [s0, s1, s2, s3, s4, s5, s6, s7] = v6.segments();
    let v4 = |hi: u16, lo: u16| Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo));
    let tail_zero = s0 == 0 && s1 == 0 && s2 == 0 && s3 == 0 && s4 == 0;
    if tail_zero && (s5 == 0 || s5 == 0xffff) {
        return pred(v4(s6, s7));
    }
    if s0 == 0 && s1 == 0 && s2 == 0 && s3 == 0 && s4 == 0xffff && s5 == 0 {
        // IPv4-translated `::ffff:0:0:0/96`（RFC 2765・RFC 6145）
        return pred(v4(s6, s7));
    }
    if s0 == 0x0064 && s1 == 0xff9b {
        if s2 == 0 && s3 == 0 && s4 == 0 && s5 == 0 {
            return pred(v4(s6, s7));
        }
        // ローカル用 /48 は丸ごと該当（プレフィクス長が不定で IPv4 位置が決まらない）
        return s2 == 0x0001;
    }
    if s0 == 0x2002 {
        return pred(v4(s1, s2));
    }
    if s0 == 0x2001 && s1 == 0 {
        return pred(v4(s2, s3)) || pred(v4(s6 ^ 0xffff, s7 ^ 0xffff));
    }
    false
}

/// [`IpAddr`] が内部アドレス（ループバック・プライベートアドレス等）か
/// どうかを判定する（[`SafeResolver`] から使う）。IPv6 に埋め込まれた IPv4
/// （v4-mapped・IPv4 互換・IPv4-translated・NAT64・6to4・Teredo。
/// [`is_disallowed_embedded_ipv4`]。運用者独自の NAT64 プレフィクスは判定外で残余リスク）は
/// 埋め込まれた IPv4 として判定し、v4 側の分類をすり抜けられないようにする
/// （#1443）。埋め込みが公開 IPv4 なら許可する（表のクラウドの管理用を除く。NAT64 プレフィクスを丸ごと拒否すると
/// IPv6 only 環境で公開 IPv4 に届かなくなるため）。マルチキャスト（`ff00::/8`）は
/// IPv4 側の `224.0.0.0/4`（[`is_disallowed_ipv4`]）に対応する拒否対象で、
/// `std::net::Ipv6Addr::is_multicast` の安定 API で判定する（CORE-1・
/// TASK-24.2・#464。IPv4 側にあった判定が IPv6 側に抜けていた分の追補）。
/// IP リテラル指定経路（[`url_ip_literal`]）・DNS 解決経路
/// （[`SafeResolver::resolve`]）の双方がこの関数を経由するため、ここで
/// 拒否対象を追加すれば両経路に反映される。
///
/// 公開 API（CORE-1・RENDER-3・TASK-38・#1434）: render crate の egress 用 CONNECT
/// プロキシ（Servo ホストの宛先 IP 判定。SSRF・DNS リバインディング対策。security.md
/// 「SSRF」）が、fetch と同一の判定を共有するために使う。戻り値 `true` は「拒否対象」。
/// 判定ロジックは fetch 経路と同一で、公開によって変わらない（REPAIR-4）。
pub fn is_disallowed_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_disallowed_ipv4(v4),
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || is_ipv6_site_local(v6)
                || v6.is_multicast() // ff00::/8 マルチキャスト
                || is_disallowed_embedded_ipv4(v6)
        }
    }
}

/// [`Fetcher::new`] が `ClientBuilder::dns_resolver` へ渡すカスタムリゾルバ。
///
/// `http`/`https` の全接続（初回・リダイレクト先の双方）は必ず [`Resolve::resolve`] を経由するため、`Policy::custom`（scheme 検査）と異なり
/// リダイレクト先ごとの個別配線を要さず、ここ 1 箇所で「取得先とリダイレクト先の内部アドレスを検証する」（security.md「SSRF」）を満たす。
/// host が IP リテラルの場合は DNS を介さずそのまま検証される（`std::net::ToSocketAddrs` が IP リテラルをそのまま返すため）。
///
/// DNS 解決は同期 API の `std::net::ToSocketAddrs`（getaddrinfo）なので、非同期ブロック内で直接呼ぶと DNS 遅延時に tokio ワーカースレッドを占有し、
/// 他タスクや `FetchOptions::connect_timeout`/`timeout` の計時まで止める（security.md「不安全な設計」）。本 crate は tokio を直接の依存に持たない契約
/// （`Cargo.toml`: tokio は結合テスト用の dev-dependency のみ。dependency-policy.md によりユーザー承認なしにランタイム依存へ昇格できない）ため `spawn_blocking` は使えない。
/// 代わりに [`resolve_blocking`] が `std::thread::spawn` の専用 OS スレッドへオフロードし、[`BlockingDnsFuture`]（`std` のみの最小限の oneshot future）で
/// 非同期に結果を受け取り、呼び出し元の非同期ランタイムのスレッドをブロックしない。
///
/// 一覧に `localhost` があれば、名前がちょうど `localhost` のときだけ `127.0.0.1`・`::1` に固定して通す（hosts を経由しない）。
/// ポートの一致は [`reject_disallowed_address`] が確かめる。ほかの名前は一覧によらず内側なら断る。
struct SafeResolver {
    allow_private_network_access: bool,
    /// 一覧に `localhost` があるか（`RENDER-3`・`SEC-2`・TASK-134・MS-12）。
    allow_listed_localhost: bool,
}

impl Resolve for SafeResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let allow_private_network_access = self.allow_private_network_access;
        let host = name.as_str().to_string();
        let listed_localhost = self.allow_listed_localhost && host == "localhost";
        Box::pin(async move {
            if listed_localhost {
                let addrs = [
                    SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
                    SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
                ];
                return Ok(Box::new(addrs.into_iter()) as Addrs);
            }
            let addrs = resolve_blocking(host).await?;
            if !allow_private_network_access
                && let Some(addr) = addrs.iter().find(|addr| is_disallowed_address(addr.ip()))
            {
                return Err(Box::new(DisallowedAddressMarker { address: addr.ip() }) as DnsBoxError);
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

/// [`resolve_blocking`] の完了通知を保持する内部状態。
///
/// `result` と `waker` を同一の `Mutex` の下に置くことで、送信側
/// （解決スレッド）と受信側（[`BlockingDnsFuture::poll`]）のどちらが先に
/// 実行されても「結果を書き込んだのに waker が未登録で wake が失われる」
/// レースを起こさない（両者とも同じロックを取ってから読み書きするため）。
struct BlockingDnsInner {
    result: Option<std::result::Result<Vec<SocketAddr>, DnsBoxError>>,
    waker: Option<std::task::Waker>,
}

/// `host` を専用スレッドで解決した結果を運ぶ、`std` のみで組んだ最小限の
/// oneshot future（[`SafeResolver::resolve`] 用。tokio 非依存の理由は
/// [`SafeResolver`] のドキュメント参照）。
struct BlockingDnsFuture(Arc<std::sync::Mutex<BlockingDnsInner>>);

impl std::future::Future for BlockingDnsFuture {
    type Output = std::result::Result<Vec<SocketAddr>, DnsBoxError>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let mut inner = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(result) = inner.result.take() {
            return std::task::Poll::Ready(result);
        }
        inner.waker = Some(cx.waker().clone());
        std::task::Poll::Pending
    }
}

/// `host` の名前解決（`std::net::ToSocketAddrs`）を専用の OS スレッドで
/// 実行し、[`BlockingDnsFuture`] で非同期に結果を返す。ポートは `reqwest`
/// が URL 由来の値で上書きする契約（`Resolve` のドキュメント）のため、
/// ここでは 0 を渡す。スレッド生成自体が失敗した場合（OS リソース枯渇等）
/// もエラーとして返し、`panic`/`unwrap` はしない。
///
/// - 空文字列 host は明示的に拒否する。Unix/macOS の `getaddrinfo` は
///   空文字列に対して `Err` を返すが、Windows は同じ空文字列に対して
///   ローカルインターフェースのアドレス群を返す（`Err` にならない）ため、
///   OS の解決結果に処理を委ねると 3 OS で挙動が食い違う（CI 実測。
///   ci.md「3 OS 一級対応」）。OS の意味論差を吸収し、3 OS で
///   同一の `Err` 挙動にするため、スレッド生成前にここで判定する
/// - 同時実行の DNS 解決スレッド数が [`MAX_CONCURRENT_DNS_RESOLUTIONS`]
///   に達している場合、新規スレッドを生成せず [`TooManyDnsResolutionsMarker`]
///   を伴う `Err` を返す（security.md「不安全な設計」）
fn resolve_blocking(host: String) -> BlockingDnsFuture {
    let state = Arc::new(std::sync::Mutex::new(BlockingDnsInner {
        result: None,
        waker: None,
    }));

    if host.is_empty() {
        {
            let mut inner = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.result = Some(Err(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "empty DNS host",
            )) as DnsBoxError));
        }
        return BlockingDnsFuture(state);
    }

    if !try_acquire_dns_resolution_slot() {
        {
            let mut inner = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.result = Some(Err(Box::new(TooManyDnsResolutionsMarker) as DnsBoxError));
        }
        return BlockingDnsFuture(state);
    }

    let spawn_result = std::thread::Builder::new()
        .name("fandhe-browser-dns-resolve".to_string())
        .spawn({
            let state = Arc::clone(&state);
            move || {
                let outcome = (host.as_str(), 0u16)
                    .to_socket_addrs()
                    .map(|addrs| addrs.collect::<Vec<SocketAddr>>())
                    .map_err(|source| Box::new(source) as DnsBoxError);
                release_dns_resolution_slot();
                let mut inner = state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                inner.result = Some(outcome);
                if let Some(waker) = inner.waker.take() {
                    waker.wake();
                }
            }
        });
    if let Err(source) = spawn_result {
        release_dns_resolution_slot();
        let mut inner = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.result = Some(Err(Box::new(source) as DnsBoxError));
    }
    BlockingDnsFuture(state)
}

/// 取得の口の種類。口ごとに `Client` とリダイレクトの検査を分ける（`RENDER-3`・`SEC-2`・TASK-134・MS-12）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    /// 主フレーム（[`Fetcher::get`]）。一覧が空でなければ各リダイレクト先も一覧の中に限る。
    MainFrame,
    /// サブリソース（`src` の取得）。公開先へのリダイレクトは一覧の有無によらず通す。
    Subresource,
    /// ページ内の取得・module。別オリジンへのリダイレクトを打ち切る（`JS-8`・`SEC-2`）。
    PageSameOrigin,
}

/// `route` のリダイレクトの検査を作る。
///
/// - [`Route::PageSameOrigin`]: リダイレクト先が最初の要求と別オリジンなら送信前に [`Error::CrossOriginRedirect`]
/// - [`Route::MainFrame`]: 各リダイレクト先に [`reject_main_frame_outside_targets`] も通す
fn redirect_policy(options: &FetchOptions, route: Route) -> Policy {
    let max_redirects = options.max_redirects;
    let allow_private_network_access = options.allow_private_network_access;
    let allowed_targets = options.allowed_targets.clone();
    Policy::custom(move |attempt| {
        if attempt.previous().len() > max_redirects {
            return attempt.error(RedirectMarker::TooManyRedirects {
                limit: max_redirects,
            });
        }
        let scheme = attempt.url().scheme().to_string();
        match scheme.as_str() {
            "http" | "https" => {}
            other => {
                return attempt.error(RedirectMarker::DisallowedScheme {
                    scheme: other.to_string(),
                });
            }
        }
        // scheme 検査より後に置く。先に origin を比べると `file:`/`ftp:` 等の
        // Location が `CrossOriginRedirect` に化け、`DisallowedScheme` の分類が
        // 遮られる（origin は scheme を含むため必ず不一致になる）。
        if route == Route::PageSameOrigin
            && attempt
                .previous()
                .first()
                .is_none_or(|first| first.origin() != attempt.url().origin())
        {
            return attempt.error(RedirectMarker::CrossOriginRedirect);
        }
        // IP リテラルと一覧のポートは `SafeResolver` では見えないため、要求の前と同じ URL の検査を通す。
        let mut checked = reject_disallowed_address(
            attempt.url(),
            allow_private_network_access,
            &allowed_targets,
        );
        if route == Route::MainFrame {
            checked = checked
                .and_then(|()| reject_main_frame_outside_targets(attempt.url(), &allowed_targets));
        }
        if let Err(err) = checked {
            let address = match err {
                Error::DisallowedAddress { address } => address,
                // 上の 2 つの検査は DisallowedAddress しか返さない。変わっても拒否は保つ。
                other => other.to_string(),
            };
            return attempt.error(RedirectMarker::DisallowedAddress { address });
        }
        attempt.follow()
    })
}

/// `reqwest::Client` を構築する。接続先アドレスの検査（[`SafeResolver`]）は常に入る。
fn build_client(options: &FetchOptions, redirect_policy: Policy) -> Result<Client> {
    let resolver = Arc::new(SafeResolver {
        allow_private_network_access: options.allow_private_network_access,
        allow_listed_localhost: options.allowed_targets.has_localhost(),
    });
    let client = ClientBuilder::new()
        .timeout(options.timeout)
        .connect_timeout(options.connect_timeout)
        .redirect(redirect_policy)
        .no_proxy()
        .dns_resolver(resolver)
        .user_agent(USER_AGENT)
        .build()
        .map_err(|source| map_reqwest_error(source, options))?;

    Ok(client)
}

impl Fetcher {
    /// `options` を検証したうえで `Fetcher` を構築する。
    ///
    /// - crypto provider（ring）をプロセス内で 1 回だけ install する
    /// - `options` の不正な値（ゼロのタイムアウト・ゼロの本文上限）を
    ///   [`Error::InvalidInput`] として拒否する
    /// - タイムアウト・接続タイムアウト・リダイレクトポリシー・User-Agent を
    ///   設定し、環境変数のプロキシ設定は `no_proxy()` で無視する（挙動の
    ///   決定性のため。プロキシ対応自体は将来仕様。対応 TASK・MS 未定・
    ///   spec 側で未割当）
    pub fn new(options: FetchOptions) -> Result<Self> {
        Self::build(options, CookieJar::default())
    }

    /// [`Fetcher::new`] に加え、期限のある Cookie を `profile` に保存し、保存済みのものを読み込む
    /// （`PROF-7`・TASK-116・MS-3）。[`FetchOptions::with_session_cookies`] が偽なら何も保存しない。
    ///
    /// 同じプロファイルには 1 つだけ作る（2 つ作ると、保存した Cookie を互いに上書きする）。
    /// Windows では保存せず、メモリだけに持つ（`Profile::delete` が未実装で、保存すると消せない。`PROF-5`・TASK-53）。
    /// 使い捨てのブラウザコンテキストには使わない。保存先を開けない・読めないときは [`Error::Io`]。
    /// [`Fetcher::get`] は保存が終わるのを待つが、[`FetchOptions::timeout`] を過ぎたら待たずに返す（保存は続く）。
    /// 保存できたかは [`Fetcher::save_cookies`] で確かめる。
    pub fn with_profile(options: FetchOptions, profile: Arc<Profile>) -> Result<Self> {
        let jar = if options.session_cookies && cfg!(unix) {
            CookieJar::open(profile)?
        } else {
            CookieJar::default()
        };
        Self::build(options, jar)
    }

    fn build(options: FetchOptions, jar: CookieJar) -> Result<Self> {
        ensure_crypto_provider_installed();
        options.validate()?;

        let client = build_client(&options, redirect_policy(&options, Route::Subresource))?;
        // 一覧が空なら主フレームの検査は何もしないため、同じ接続プールを使う。
        let main_frame_client = if options.allowed_targets.is_empty() {
            client.clone()
        } else {
            build_client(&options, redirect_policy(&options, Route::MainFrame))?
        };
        let page_client = build_client(&options, redirect_policy(&options, Route::PageSameOrigin))?;
        let cookies = if options.session_cookies {
            Some(CookieSession {
                client: build_client(&options, Policy::none())?,
                jar: Mutex::new(jar),
            })
        } else {
            None
        };

        Ok(Self {
            main_frame_client,
            client,
            page_client,
            cookies,
            options,
        })
    }

    /// Cookie をファイルに保存する取得器なら、その保管（`PROF-7`・TASK-139・MS-11）。
    pub(crate) fn saved_jar(&self) -> Option<std::sync::MutexGuard<'_, CookieJar>> {
        let jar = self.cookies.as_ref()?.jar();
        jar.is_saved().then_some(jar)
    }

    /// [`Fetcher::save_cookies`] の、呼び出し元のスレッドを止める版（`PROF-7`・TASK-139・MS-11）。
    pub(crate) fn save_cookies_blocking(&self) -> Result<()> {
        let saving = self.cookies.as_ref().and_then(|s| s.jar().save());
        saving.map_or(Ok(()), |saving| saving.wait(self.options.timeout))
    }

    /// Cookie の保存に失敗したときに `hook` を呼ぶ（`PROF-7`・TASK-116・MS-3）。失敗が続く間は最初の 1 回だけ。
    pub(crate) fn on_cookie_save_failure(&self, hook: Arc<SaveFailureHook>) {
        if let Some(session) = &self.cookies {
            session.jar().on_save_failure(hook);
        }
    }

    /// Cookie をプロファイルに保存できたかを確かめ、失敗していれば保存し直す（`PROF-7`・TASK-116・MS-3）。
    ///
    /// - 戻り値: 保存できていない変更が無ければ `Ok`。保存しない取得器と、上限を超えて保存の対象外の Cookie も `Ok`
    /// - エラー: 書き込みの失敗は [`Error::Io`]（種類だけで、Cookie とパスを含まない）。
    ///   [`FetchOptions::timeout`] までに終わらなければ [`Error::Timeout`]（保存は続く）
    /// - 失敗したまま `Fetcher` を捨てると、その変更は保存されない
    pub async fn save_cookies(&self) -> Result<()> {
        let saving = self.cookies.as_ref().and_then(|s| s.jar().save());
        let Some(saving) = saving else {
            return Ok(());
        };
        let limit = self.options.timeout;
        run_blocking(move || saving.wait(limit))
            .await
            .unwrap_or_else(|| Err(Error::Io(std::io::ErrorKind::Other.into())))
    }

    /// `url` を GET で取得する。
    ///
    /// 呼び出し元との契約: ランタイムを内蔵しない async fn だが、内部の `reqwest::Client`（hyper 経由）は tokio 前提のため、
    /// 呼び出し元（`cdp` の `Page.navigate` ハンドラ・将来の CLI 等）が tokio ランタイム上で await する（外で呼ぶと失敗する）。
    ///
    /// - `http`/`https` 以外の scheme（`file:`・`data:` 等）は送信前に [`Error::DisallowedScheme`] で拒否する（`url` の解析失敗は [`Error::InvalidInput`]）
    /// - host が IP リテラルで `FetchOptions::allow_private_network_access` が `false`（既定）のとき、ループバック・プライベートアドレス等なら送信前に
    ///   [`Error::DisallowedAddress`] で拒否する（[`reject_disallowed_address`]。security.md「SSRF」）
    /// - `Content-Length` が `max_body_bytes` を超えるなら本文を読まずに [`Error::ResponseTooLarge`]（(a) 事前検査）。ヘッダが無い・嘘の値でも、
    ///   `chunk()` による逐次読み込み中に蓄積サイズを `checked_add` で検査し、上限超過時点で同じエラーを返す（(b) ストリーミング検査）
    /// - 4xx/5xx は `Err` にせず `Ok` で返す（404 ページ等もパース対象になり得るため、判断は呼び出し側に委ねる）
    /// - 主フレームの取得の口（`RENDER-3`・`SEC-2`・TASK-134・MS-12）。一覧（[`AllowedTargets`]）が空でなければ、最初の URL と
    ///   各リダイレクト先を一覧の中に限る。サブリソースには使わず [`Fetcher::get_with_max_body`] などを使う
    pub async fn get(&self, url: &str) -> Result<FetchResponse> {
        // 無効時は Instant::now() も呼ばない。
        let start = self.options.recorder.is_enabled().then(Instant::now);
        let result = match (self.validate_main_frame_url(url), &self.cookies) {
            (Err(e), _) => Err(e),
            (Ok(()), Some(session)) => self.get_with_cookies(session, url).await,
            (Ok(()), None) => {
                self.get_inner(url, u64::MAX, false, None, Route::MainFrame)
                    .await
            }
        };
        if let Some(start) = start {
            self.options
                .recorder
                .record_result(OperationKind::Fetch, &result, start.elapsed());
        }
        result
    }

    /// [`Fetcher::get`] に、このリクエスト限りの本文上限 `max_body_bytes` を加えた版。
    ///
    /// 実効上限は `FetchOptions::max_body_bytes` と引数の小さい方で、`Content-Length` の
    /// 事前検査と受信中の逐次検査の両方に適用する（上限超過分を確保しない。`JS-6`・
    /// ページランナーの `src` 取得が呼ぶ）。超過時は [`Error::ResponseTooLarge`]（`limit` は実効上限）。
    pub async fn get_with_max_body(&self, url: &str, max_body_bytes: u64) -> Result<FetchResponse> {
        let start = self.options.recorder.is_enabled().then(Instant::now);
        let result = self
            .get_inner(url, max_body_bytes, true, None, Route::Subresource)
            .await;
        if let Some(start) = start {
            self.options
                .recorder
                .record_result(OperationKind::Fetch, &result, start.elapsed());
        }
        result
    }

    /// ページ内 `fetch` / `XMLHttpRequest` 用の取得（`JS-8`・`JS-6`）。
    ///
    /// [`Fetcher::get_with_max_body`] との違いは 2 点。(1) 本文上限超過は非 2xx でも
    /// [`Error::ResponseTooLarge`] にする（空本文の成功に化けさせず、呼び出し側が上限超過を
    /// 検出できるようにする）。(2) このリクエスト限りの `deadline`（ページの残り実時間）を
    /// `FetchOptions::timeout` との小さい方で全体タイムアウトに適用し、期限到達時は取得を
    /// キャンセルして [`Error::Timeout`] を返す。`deadline` が 0 なら送信せず [`Error::Timeout`]。
    pub async fn get_for_page_net(
        &self,
        url: &str,
        max_body_bytes: u64,
        deadline: Duration,
    ) -> Result<FetchResponse> {
        if deadline.is_zero() {
            return Err(Error::Timeout {
                limit: Duration::ZERO,
            });
        }
        let start = self.options.recorder.is_enabled().then(Instant::now);
        let result = self
            .get_inner(
                url,
                max_body_bytes,
                false,
                Some(deadline),
                Route::PageSameOrigin,
            )
            .await;
        if let Some(start) = start {
            self.options
                .recorder
                .record_result(OperationKind::Fetch, &result, start.elapsed());
        }
        result
    }

    /// ES module のグラフ取得用の取得（`JS-8`・`JS-6`・`SEC-2`。呼び出し元は `page_runner` の
    /// module グラフ解決）。
    ///
    /// [`Fetcher::get_for_page_net`] と同じく同一オリジンのリダイレクトだけを許し（別オリジンへの
    /// リダイレクトは送信前に [`Error::CrossOriginRedirect`]）、`deadline`（ページの残り実時間）を
    /// 全体タイムアウトに適用する。`deadline` が 0 なら送信せず [`Error::Timeout`]。
    ///
    /// [`Fetcher::get_with_max_body`] と同様、非 2xx で本文が上限を超える応答は空本文のまま
    /// ステータスを返す（巨大なエラーページが「サイズ超過」に化けず、`HttpStatus` として分類される。
    /// classic の `src` 取得と同じ扱い）。`get_with_max_body` には期限の引数が無く、取得待ちを
    /// ページ時計で打ち切れないため、本メソッドを別に設けた。
    pub(crate) async fn get_for_module(
        &self,
        url: &str,
        max_body_bytes: u64,
        deadline: Duration,
    ) -> Result<FetchResponse> {
        if deadline.is_zero() {
            return Err(Error::Timeout {
                limit: Duration::ZERO,
            });
        }
        let start = self.options.recorder.is_enabled().then(Instant::now);
        let result = self
            .get_inner(
                url,
                max_body_bytes,
                true,
                Some(deadline),
                Route::PageSameOrigin,
            )
            .await;
        if let Some(start) = start {
            self.options
                .recorder
                .record_result(OperationKind::Fetch, &result, start.elapsed());
        }
        result
    }

    /// `url` の形式・scheme・IP リテラル host を、ネットワークへ出ずに事前検査する。
    ///
    /// [`Fetcher::get`] が送信前に行う検査（解析・scheme・アドレス）と同一（`CDP-1`・`SEC-2`）。
    /// 呼び出し元: CLI の `navigate`・`page_runner` のページ内の取得と module の解決・[`Fetcher::validate_main_frame_url`]。
    /// DNS 解決後のアドレス検査はここでは行わない（取得時の resolver が担う）。
    /// サブリソースの事前検査で、一覧（[`AllowedTargets`]）の宛先は通し、公開先は一覧の外でも通す。
    pub fn validate_url(&self, url: &str) -> Result<()> {
        let parsed = Url::parse(url).map_err(|source| Error::InvalidInput {
            message: format!("invalid URL: {source}"),
        })?;
        reject_disallowed_scheme(&parsed)?;
        reject_disallowed_address(
            &parsed,
            self.options.allow_private_network_access,
            &self.options.allowed_targets,
        )
    }

    /// 主フレームとして開く URL の事前検査（`RENDER-3`・`SEC-2`・TASK-134・MS-12）。
    ///
    /// [`Fetcher::validate_url`] に加え、一覧（[`AllowedTargets`]）が空でなければ一覧の外の URL を公開先も含めて
    /// [`Error::DisallowedAddress`] で断る。一覧が空なら [`Fetcher::validate_url`] と同じ。
    /// 呼び出し元: [`Fetcher::get`] と静的モードの遷移（`static_navigation`）。共有状態を変える前に呼ぶ。
    pub fn validate_main_frame_url(&self, url: &str) -> Result<()> {
        self.validate_url(url)?;
        let parsed = Url::parse(url).map_err(|source| Error::InvalidInput {
            message: format!("invalid URL: {source}"),
        })?;
        reject_main_frame_outside_targets(&parsed, &self.options.allowed_targets)
    }

    /// URL を解析し、userinfo（`user:pass@host`）を除去した文字列を返す。
    ///
    /// 取得に失敗した URL を呼び出し側が記録・公開する際に、認証情報を残さないために使う
    /// （`final_url` と同じ扱い。security.md 秘密情報混入防止）。形式不正は `InvalidInput`。
    pub fn sanitize_url(&self, url: &str) -> Result<String> {
        let mut parsed = Url::parse(url).map_err(|source| Error::InvalidInput {
            message: format!("invalid URL: {source}"),
        })?;
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        Ok(parsed.into())
    }

    /// [`Fetcher::get`] の本体（計装の内側。SSRF 検査の順序・内容は不変）。
    ///
    /// `drop_oversized_error_body` が真のとき、2xx 以外の応答で本文が実効上限を超える場合は
    /// `ResponseTooLarge` にせず、ステータスを保った空本文の応答を返す（呼び出し側が
    /// ステータスで失敗を判定できるようにする。`src` 取得の非 2xx が本文サイズ超過に
    /// 化けないための扱い。`JS-6`）。
    async fn get_inner(
        &self,
        url: &str,
        max_body_bytes: u64,
        drop_oversized_error_body: bool,
        deadline: Option<Duration>,
        route: Route,
    ) -> Result<FetchResponse> {
        // 実効上限は設定値と呼び出し単位の上限の小さい方（受信中に強制する）。
        let limit = self.options.max_body_bytes.min(max_body_bytes);
        let parsed = Url::parse(url).map_err(|source| Error::InvalidInput {
            message: format!("invalid URL: {source}"),
        })?;
        reject_disallowed_scheme(&parsed)?;
        reject_disallowed_address(
            &parsed,
            self.options.allow_private_network_access,
            &self.options.allowed_targets,
        )?;

        let client = match route {
            Route::MainFrame => &self.main_frame_client,
            Route::Subresource => &self.client,
            Route::PageSameOrigin => &self.page_client,
        };
        let mut request = client.get(parsed);
        if let Some(deadline) = deadline {
            // リクエスト単位の全体タイムアウト（本文受信を含む）。クライアント既定より長くしない。
            request = request.timeout(deadline.min(self.options.timeout));
        }
        let response = request
            .send()
            .await
            .map_err(|source| map_reqwest_error(source, &self.options))?;
        self.read_response(response, limit, drop_oversized_error_body)
            .await
    }

    /// Cookie を覚えて返す取得（`PROF-7`・`CORE-5` (8)）。保存を待つのも取得の期限まで。
    async fn get_with_cookies(&self, session: &CookieSession, url: &str) -> Result<FetchResponse> {
        let start = Instant::now();
        let mut saving = None;
        let result = self
            .follow_with_cookies(session, url, start, &mut saving)
            .await;
        if let Some(saving) = saving {
            let remaining = self.options.timeout.saturating_sub(start.elapsed());
            // 保存の失敗では取得を失敗にしない。呼び出し元は `save_cookies` で知る。
            let _ = run_blocking(move || saving.wait(remaining)).await;
        }
        result
    }

    /// [`Fetcher::get_with_cookies`] の取得。保存を始めたら `saving` に入れる。
    ///
    /// リダイレクトを 1 回ずつたどり、毎回 scheme と宛先の検査を通してから Cookie を付ける。
    /// 最初の要求は利用者が始めた移動とみなす（`SameSite=Strict` も送る）。
    async fn follow_with_cookies(
        &self,
        session: &CookieSession,
        url: &str,
        start: Instant,
        saving: &mut Option<Arc<Saving>>,
    ) -> Result<FetchResponse> {
        let mut url = Url::parse(url).map_err(|source| Error::InvalidInput {
            message: format!("invalid URL: {source}"),
        })?;
        let mut cross_origin = false;
        let mut redirects = 0;
        let response = loop {
            reject_disallowed_scheme(&url)?;
            reject_disallowed_address(
                &url,
                self.options.allow_private_network_access,
                &self.options.allowed_targets,
            )?;
            // `get` からだけ呼ばれる主フレームの取得のため、各リダイレクト先も一覧の中に限る。
            reject_main_frame_outside_targets(&url, &self.options.allowed_targets)?;
            // 全体タイムアウトはリダイレクトをまたいで 1 つ。
            let remaining = self.options.timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Err(Error::Timeout {
                    limit: self.options.timeout,
                });
            }
            let mut request = session.client.get(url.clone()).timeout(remaining);
            let mark = session.jar().mark(&url.origin().ascii_serialization());
            if let Some(cookie) = session.jar().header(&url, cross_origin) {
                request = request.header(COOKIE, cookie);
            }
            let response = request
                .send()
                .await
                .map_err(|source| map_reqwest_error(source, &self.options))?;
            let stored = session.jar().store(response.headers(), &url, &mark);
            *saving = stored.or(saving.take());

            let Some(mut next) = redirect_target(&response, &url) else {
                break response;
            };
            redirects += 1;
            if redirects > self.options.max_redirects {
                return Err(Error::TooManyRedirects {
                    limit: self.options.max_redirects,
                });
            }
            // URL の認証情報は同じオリジンにだけ引き継ぎ、`Location` が指定したものは使わない。
            let same_origin = next.origin() == url.origin();
            let (user, password) = if same_origin {
                (url.username(), url.password())
            } else {
                ("", None)
            };
            let _ = next.set_username(user);
            let _ = next.set_password(password);
            cross_origin |= !same_origin;
            url = next;
        };
        self.read_response(response, self.options.max_body_bytes, false)
            .await
    }

    /// 応答の検査と本文の読み込み（`limit` は本文の上限。リダイレクトをたどり終えた応答を渡す）。
    async fn read_response(
        &self,
        response: reqwest::Response,
        limit: u64,
        drop_oversized_error_body: bool,
    ) -> Result<FetchResponse> {
        let status = response.status().as_u16();
        reject_unresolved_disallowed_redirect(&response)?;
        let drop_oversized = drop_oversized_error_body && !(200..300).contains(&status);
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);

        if let Some(content_length) = response.content_length()
            && content_length > limit
        {
            if drop_oversized {
                let mut url = response.url().clone();
                let _ = url.set_username("");
                let _ = url.set_password(None);
                return Ok(FetchResponse {
                    status,
                    final_url: url.to_string(),
                    content_type,
                    body: Vec::new(),
                });
            }
            return Err(Error::ResponseTooLarge { limit });
        }

        let mut final_url = response.url().clone();
        // userinfo（`user:pass@host`）はリダイレクト後の URL にも残り得る
        // ため、公開する `final_url` からは常に取り除く（security.md
        // 秘密情報混入防止）。`set_username`/`set_password` は既に空の
        // 場合も含め常に `Ok` を返す入力（空文字列・`None`）のみを渡す。
        let _ = final_url.set_username("");
        let _ = final_url.set_password(None);

        // 初期確保は宣言された `Content-Length` をそのまま信用せず、固定の
        // 小さい上限（`INITIAL_BODY_CAPACITY_LIMIT`）で頭打ちにする。事前検査
        // （上の `content_length` チェック）は「宣言値が上限を超えていないか」
        // しか見ないため、上限ぎりぎりの巨大な値を宣言されると、そのまま
        // `with_capacity` に渡すと確保だけで数十 MiB を要求されかねない
        // （security.md「不安全な設計」: 宣言だけによるアロケーション増幅）。
        let capacity = response
            .content_length()
            .unwrap_or(0)
            .min(limit)
            .min(INITIAL_BODY_CAPACITY_LIMIT);
        let mut body = Vec::with_capacity(usize::try_from(capacity).unwrap_or(0));

        let mut response = response;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|source| map_reqwest_error(source, &self.options))?
        {
            let new_len = body
                .len()
                .checked_add(chunk.len())
                .ok_or(Error::ResponseTooLarge { limit })?;
            // `new_len`（`usize`）と `max_body_bytes`（`u64`）の比較は、
            // 32bit ターゲットで `usize` が `u64` より小さい可能性があるため
            // `as u64` によるキャストではなく `u64::try_from` を使う
            // （変換失敗時もアロケーション増幅を避けるため安全側の `Err` に
            // 倒す。coding-rust.md「エラーハンドリング」: checked 演算）。
            let new_len_u64 =
                u64::try_from(new_len).map_err(|_| Error::ResponseTooLarge { limit })?;
            if new_len_u64 > limit {
                if drop_oversized {
                    return Ok(FetchResponse {
                        status,
                        final_url: final_url.to_string(),
                        content_type,
                        body: Vec::new(),
                    });
                }
                return Err(Error::ResponseTooLarge { limit });
            }
            body.extend_from_slice(&chunk);
        }

        Ok(FetchResponse {
            status,
            final_url: final_url.to_string(),
            content_type,
            body,
        })
    }
}

/// 応答がリダイレクトなら行き先を返す。`Location` が無い・解析できない応答は `None`（そのまま返す）。
fn redirect_target(response: &reqwest::Response, url: &Url) -> Option<Url> {
    if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
        return None;
    }
    let location = response.headers().get(LOCATION)?;
    url.join(std::str::from_utf8(location.as_bytes()).ok()?)
        .ok()
}

/// URL の scheme を検証し、`http`/`https` 以外を拒否する
/// （security.md「SSRF」: `file:`・`data:` 等の無検証アクセスを避ける）。
fn reject_disallowed_scheme(url: &Url) -> Result<()> {
    match url.scheme() {
        "http" | "https" => Ok(()),
        other => Err(Error::DisallowedScheme {
            scheme: other.to_string(),
        }),
    }
}

/// [`url_origin`] の結果。origin の状態を区別する（`REPAIR-4`。将来の拡張に備え `non_exhaustive`）。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum UrlOrigin {
    /// tuple origin（`http`・`https` 等）。`ascii_serialization`（既定ポートは省略・host は小文字）。
    Tuple(String),
    /// 不透明 origin（`about:blank`・`data:` 等）。
    Opaque,
    /// URL として解析できない。
    ParseError,
}

/// 確定 URL から origin を導く（cdp の実行コンテキスト表が呼ぶ。`CDP-2`・TASK-44.6）。
///
/// scheme・host・port だけを [`UrlOrigin::Tuple`] に入れ、path・query・fragment・userinfo は含めない。
/// 不透明 origin は [`UrlOrigin::Opaque`]、解析失敗は [`UrlOrigin::ParseError`]（偽の origin を作らない）。
/// CDP 用の文字列化（不透明・失敗は空文字）は利用側が行う。
pub fn url_origin(url: &str) -> UrlOrigin {
    match Url::parse(url) {
        Ok(u) => {
            let origin = u.origin();
            if origin.is_tuple() {
                UrlOrigin::Tuple(origin.ascii_serialization())
            } else {
                UrlOrigin::Opaque
            }
        }
        Err(_) => UrlOrigin::ParseError,
    }
}

/// `url` の host が IP リテラルの場合に取り出す。ホスト名（DNS 名）の場合は
/// `None`（[`SafeResolver`] が DNS 解決時に検証するため、ここでは扱わない）。
///
/// `url` クレート（`reqwest::Url` の実体）は `pub(crate)`／`reqwest` が
/// 型を再公開していない `url::Host` を返す `Url::host()` の代わりに、
/// `Url::host_str()`（IPv6 は `[` `]` 付き。`Ipv6Addr` は `[`/`]` を含む
/// 文字列を `FromStr` で受理しないため `trim_matches` で除去してから解析
/// する）を経由して `IpAddr::parse` する。ホスト名（DNS 名）は
/// `IpAddr::parse` が `Err` になるため自然に `None` へ落ちる。
fn url_ip_literal(url: &Url) -> Option<IpAddr> {
    let host = url.host_str()?;
    let trimmed = host.trim_start_matches('[').trim_end_matches(']');
    trimmed.parse().ok()
}

/// `url` の host が IP リテラルで、かつループバック・プライベートアドレス
/// 等の内部アドレスである場合に拒否する（security.md「SSRF」）。
///
/// [`SafeResolver`] は DNS 名の解決結果を検証するが、hyper-util の
/// `HttpConnector` は host が既に IP リテラルであれば DNS 解決を経由せず
/// 直接そのアドレスへ接続する（`dns::SocketAddrs::try_parse` が成功する
/// 経路）ため、[`Resolve::resolve`] は一切呼ばれない。そのため IP リテラル
/// host は本関数で個別に検証する必要がある（`Fetcher::get` の初回リクエスト
/// と `Policy::custom` のリダイレクト先の両方から呼ぶ）。
///
/// 一覧（[`AllowedTargets`]）に (scheme, host, port) が一致する URL は通す。host がちょうど `localhost` で一致しないのに
/// 一覧に `localhost` があるときは、[`SafeResolver`] がループバックを通してしまうため、ここで断る。
fn reject_disallowed_address(
    url: &Url,
    allow_private_network_access: bool,
    allowed_targets: &AllowedTargets,
) -> Result<()> {
    if allow_private_network_access || allowed_targets.permits(url) {
        return Ok(());
    }
    if url.host_str() == Some("localhost") && allowed_targets.has_localhost() {
        return Err(Error::DisallowedAddress {
            address: "localhost".to_string(),
        });
    }
    if let Some(ip) = url_ip_literal(url)
        && is_disallowed_address(ip)
    {
        return Err(Error::DisallowedAddress {
            address: ip.to_string(),
        });
    }
    Ok(())
}

/// 描画ホスト（別プロセスの Servo ホスト）へ渡す URL のネットワーク到達先を検証し、
/// 正規化した文字列を返す（`RENDER-3`・`SEC-2`・TASK-38・#235。設計 `servo-host-design.md` §2.5）。
///
/// `fandhe-browser-render` の `HostRenderer` が `load` の送信前と、ホストが返した `final_url` の
/// 再検査に呼ぶ。検査内容は [`Fetcher::validate_url`] と同じ scheme（`http`/`https` のみ）・
/// IP リテラルに加え、ホスト名 `localhost`・`*.localhost`（大文字小文字と末尾ドットを
/// 正規化して判定）を `allow_private_network_access == false` のとき拒否する。
/// 解析は `Url`（rust-url）で行うため、数値・16 進・パーセントエンコードで書かれたホストも
/// Servo と同じ形に正規化されてから判定される。
///
/// 残存リスク（クライアント側では防げない。設計 §2.5・§13 のオーナー判断事項）: DNS 名が
/// プライベート IP に解決される場合、DNS リバインディング、ホスト内部のサブリソース取得。
pub fn check_network_target_url(url: &str, allow_private_network_access: bool) -> Result<String> {
    check_network_target_url_with_targets(
        url,
        allow_private_network_access,
        &AllowedTargets::default(),
    )
}

/// [`check_network_target_url`] に起動時に許す宛先の一覧を加えた、サブリソース用の検査（`RENDER-3`・`SEC-2`・TASK-134・MS-12）。
///
/// - 内側のアドレスは一覧に (scheme, host, port) が一致するときだけ通す。`localhost.`・`*.localhost` は一覧があっても断る
/// - 公開先は一覧の外でも通す。主フレームには [`check_main_frame_url`] を使う
/// - AI API・MCP の経路は一覧を扱わないため、[`check_network_target_url`]（空の一覧）を使う
pub fn check_network_target_url_with_targets(
    url: &str,
    allow_private_network_access: bool,
    allowed_targets: &AllowedTargets,
) -> Result<String> {
    let parsed = Url::parse(url).map_err(|source| Error::InvalidInput {
        message: format!("invalid URL: {source}"),
    })?;
    reject_disallowed_scheme(&parsed)?;
    reject_disallowed_address(&parsed, allow_private_network_access, allowed_targets)?;
    if !allow_private_network_access
        && !allowed_targets.permits(&parsed)
        && let Some(host) = parsed.host_str()
    {
        let host = host.trim_end_matches('.');
        if host == "localhost" || host.ends_with(".localhost") {
            return Err(Error::DisallowedAddress {
                address: "localhost".to_string(),
            });
        }
    }
    Ok(parsed.to_string())
}

/// 主フレームとして開く URL の検査（`RENDER-3`・`SEC-2`・TASK-134・MS-12）。描画ホストの最初の URL・最終 URL・遷移先に使う。
///
/// - 戻り値: [`check_network_target_url_with_targets`] と同じ正規化済みの URL（userinfo は残す。除くのは呼び出し側）
/// - エラー: 一覧が空でなく (scheme, host, port) が一覧に無ければ、公開先も含めて [`Error::DisallowedAddress`]。
///   `allow_private_network_access` が真でも一覧の制限は外さない
/// - 呼び出し元: render の `HostRenderer`（最初の URL・写しの URL・`final_url`）
pub fn check_main_frame_url(
    url: &str,
    allow_private_network_access: bool,
    allowed_targets: &AllowedTargets,
) -> Result<String> {
    let checked =
        check_network_target_url_with_targets(url, allow_private_network_access, allowed_targets)?;
    let parsed = Url::parse(&checked).map_err(|source| Error::InvalidInput {
        message: format!("invalid URL: {source}"),
    })?;
    reject_main_frame_outside_targets(&parsed, allowed_targets)?;
    Ok(checked)
}

/// 一覧を指定した起動で、主フレームの URL を一覧の中に限る（決定記録 `docs/decisions/2026-12-10-local-app-and-mcp-capture.md`）。
///
/// 一覧が空なら何もしない。公開先も断るのは、一覧を指定した起動で一覧の外のページを主フレームとして開かないため。
fn reject_main_frame_outside_targets(url: &Url, allowed_targets: &AllowedTargets) -> Result<()> {
    if allowed_targets.is_empty() || allowed_targets.permits(url) {
        return Ok(());
    }
    let address = match url_ip_literal(url) {
        Some(ip) => ip.to_string(),
        None => url.host_str().unwrap_or_default().to_string(),
    };
    Err(Error::DisallowedAddress { address })
}

/// `Fetcher::new` のリダイレクトポリシー（`Policy::custom`）が発火しない
/// リダイレクトを検出し、scheme を検証する。
///
/// 内部で使う `reqwest`（`tower-http` の `follow_redirect` ミドルウェア）は、
/// `Location` ヘッダをリクエスト URL に対して解決した結果が
/// `http::Uri`（authority 必須）としてパースできない場合（例:
/// `file:///etc/passwd` のように authority を持たない URL）、リダイレクト
/// ポリシーを一切呼び出さずに、その 3xx 応答をそのまま最終応答として返す。
/// このため `Policy::custom` 内の scheme チェックだけでは、この種の
/// リダイレクト先を拒否できない（未解決のまま `Ok` になってしまう）。
///
/// ここでは、応答が 3xx かつ `Location` ヘッダを持つ場合に限り、リクエスト
/// URL（`response.url()`）を基準に `Location` を手動で解決し、scheme を
/// 検証する。`http`/`https` の場合は `Policy::custom` 側で正常に追跡される
/// はずなので、ここに到達すること自体が想定外だが、念のため許可する
/// （二重チェックにしかならず、実害はない）。
fn reject_unresolved_disallowed_redirect(response: &reqwest::Response) -> Result<()> {
    if !(300..400).contains(&response.status().as_u16()) {
        return Ok(());
    }
    let Some(location) = response.headers().get(reqwest::header::LOCATION) else {
        return Ok(());
    };
    let Ok(location_str) = location.to_str() else {
        return Ok(());
    };
    let Ok(location_url) = response.url().join(location_str) else {
        return Ok(());
    };
    reject_disallowed_scheme(&location_url)
}

/// `reqwest::Error` を [`Error`] へ写像する。
///
/// - タイムアウト（`is_timeout()`）は [`Error::Timeout`]。全体と接続のタイムアウトを reqwest 側は区別しないため `options.timeout` を代表値にする
/// - リダイレクト起因のエラーは、`source()` を辿って [`RedirectMarker`] へ `downcast_ref` できれば対応する `Error` に写像する。マーカーが見つからない場合は
///   `TooManyRedirects` へ憶測で丸めず `Network` 経路へ流す（`TooManyRedirects`/`DisallowedScheme` は `Policy::custom`（[`RedirectMarker`] downcast 経路）からしか出さない）
/// - [`SafeResolver`] が内部アドレスを検出したエラーは、同じ `source()` 走査で [`DisallowedAddressMarker`] へ `downcast_ref` できれば [`Error::DisallowedAddress`] に写像する
///   （`reqwest` は DNS リゾルバのエラーを `DnsError`（`source()` で内側へ連鎖する）でラップして返すため、`RedirectMarker` と同じ走査ループで検出できる）
/// - [`resolve_blocking`] が同時実行の DNS 解決スレッド上限に達したエラーは、同じ走査で [`TooManyDnsResolutionsMarker`] へ `downcast_ref` できれば
///   [`Error::TooManyConcurrentDnsResolutions`] に写像する
/// - それ以外は `without_url()` で URL（userinfo・クエリを含み得る）を取り除いたメッセージを [`Error::Network`] に詰める（外部型 `reqwest::Error` 自体は保持しない）
fn map_reqwest_error(source: reqwest::Error, options: &FetchOptions) -> Error {
    if source.is_timeout() {
        return Error::Timeout {
            limit: options.timeout,
        };
    }

    let mut cause: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(&source);
    while let Some(err) = cause {
        if let Some(marker) = err.downcast_ref::<RedirectMarker>() {
            return match marker {
                RedirectMarker::TooManyRedirects { limit } => {
                    Error::TooManyRedirects { limit: *limit }
                }
                RedirectMarker::DisallowedScheme { scheme } => Error::DisallowedScheme {
                    scheme: scheme.clone(),
                },
                RedirectMarker::DisallowedAddress { address } => Error::DisallowedAddress {
                    address: address.clone(),
                },
                RedirectMarker::CrossOriginRedirect => Error::CrossOriginRedirect,
            };
        }
        if let Some(marker) = err.downcast_ref::<DisallowedAddressMarker>() {
            return Error::DisallowedAddress {
                address: marker.address.to_string(),
            };
        }
        if err.downcast_ref::<TooManyDnsResolutionsMarker>().is_some() {
            return Error::TooManyConcurrentDnsResolutions {
                limit: MAX_CONCURRENT_DNS_RESOLUTIONS,
            };
        }
        cause = err.source();
    }

    Error::Network {
        message: source.without_url().to_string(),
    }
}

/// [`Fetcher::get`] の結果。
///
/// `#[non_exhaustive]` により、後続タスクでのフィールド追加（レスポンス
/// ヘッダ全体の保持等）が呼び出し側の構造体リテラル・非網羅 `match` を
/// 破壊的変更にしない（REPAIR-4）。
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct FetchResponse {
    status: u16,
    final_url: String,
    content_type: Option<String>,
    body: Vec<u8>,
}

impl FetchResponse {
    /// HTTP ステータスコード。4xx/5xx でも `Err` にはならず、ここに格納
    /// される（呼び出し側がハンドリングを判断する）。
    pub fn status(&self) -> u16 {
        self.status
    }

    /// リダイレクト後の最終 URL（userinfo は除去済み）。
    pub fn final_url(&self) -> &str {
        &self.final_url
    }

    /// `Content-Type` レスポンスヘッダの値（存在する場合）。
    pub fn content_type(&self) -> Option<&str> {
        self.content_type.as_deref()
    }

    /// レスポンス本文の生バイト列。HTML の文字コード判定は [`FetchResponse::html_text`]。
    pub fn body(&self) -> &[u8] {
        &self.body
    }

    /// レスポンス本文を UTF-8 として非可逆変換した文字列（不正なバイト列は置換文字にする）。
    /// 文字コードを判定しない。HTML 文書は [`FetchResponse::html_text`] を使う。
    pub fn body_text_lossy(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// 本文を HTML として、`Content-Type`・BOM・`<meta>` から決めた文字コードで UTF-8 にする（`CORE-6`）。
    pub fn html_text(&self) -> crate::encoding::DecodedHtml {
        crate::encoding::decode_html(&self.body, self.content_type())
    }
}

#[cfg(test)]
mod tests {
    /// `Set-Cookie` を 1 回だけ返すサーバーの URL。
    fn cookie_server() -> String {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/", listener.local_addr().expect("addr"));
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = stream.read(&mut [0; 4096]);
            let response = "HTTP/1.1 200 OK\r\nSet-Cookie: sid=a; Max-Age=3600\r\n\
                            Content-Length: 2\r\nConnection: close\r\n\r\nok";
            let _ = stream.write_all(response.as_bytes());
        });
        url
    }

    /// `PROF-7`（TASK-139・MS-11）: 消去の前に送った要求の応答は Cookie を書き戻さず、後に送った要求（リダイレクトを含む）は残す。
    #[tokio::test]
    async fn prof_7_cleared_cookie_is_not_restored_by_response_in_flight() {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let origin = format!("http://{}", listener.local_addr().expect("addr"));
        let fetcher = Arc::new(saving_fetcher(Duration::from_secs(30), |_| Ok(())));
        let (clearing, cleared) = (Arc::clone(&fetcher), origin.clone());
        let server = std::thread::spawn(move || {
            for head in [
                "302 Found\r\nLocation: /next\r\nSet-Cookie: before=1",
                "200 OK\r\nSet-Cookie: after=1",
            ] {
                let (mut stream, _) = listener.accept().expect("accept");
                let _ = stream.read(&mut [0; 4096]);
                if head.contains("before") {
                    clearing.saved_jar().expect("saved").clear(&cleared);
                }
                let response =
                    format!("HTTP/1.1 {head}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = stream.write_all(response.as_bytes());
            }
        });
        fetcher.get(&origin).await.expect("response");
        server.join().expect("server");
        let url = reqwest::Url::parse(&origin).expect("url");
        let sent = fetcher.saved_jar().expect("saved").header(&url, false);
        assert_eq!(sent.expect("cookie"), "after=1");
    }

    /// Cookie を `write` で保存する取得器。
    fn saving_fetcher(
        timeout: Duration,
        write: impl Fn(&str) -> std::io::Result<()> + Send + Sync + 'static,
    ) -> Fetcher {
        let options = FetchOptions::new()
            .with_allow_private_network_access(true)
            .with_session_cookies(true)
            .with_timeout(timeout);
        let jar = CookieJar::with_file(Saving::new(""), Arc::new(write));
        Fetcher::build(options, jar).expect("fetcher")
    }

    /// `PROF-7`（TASK-116・MS-3）: 保存の失敗は取得を失敗にせず、`save_cookies` で知れて、保存し直せる。
    #[tokio::test]
    async fn prof_7_failed_cookie_save_is_reported_and_retried() {
        use std::io::ErrorKind::StorageFull;

        let (written, writes) = std::sync::mpsc::channel();
        let full = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let is_full = Arc::clone(&full);
        let fetcher = saving_fetcher(Duration::from_secs(30), move |text| {
            written.send(text.to_owned()).expect("send");
            if is_full.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(std::io::Error::new(StorageFull, text));
            }
            Ok(())
        });

        let response = fetcher.get(&cookie_server()).await.expect("response");
        assert_eq!(response.body(), b"ok");
        let error = fetcher.save_cookies().await.expect_err("disk is full");
        assert!(
            matches!(&error, Error::Io(source) if source.kind() == StorageFull),
            "{error:?}"
        );
        assert!(!format!("{error:?} {error}").contains("sid"), "{error:?}");
        full.store(false, std::sync::atomic::Ordering::SeqCst);
        fetcher.save_cookies().await.expect("saved");
        // 保存できた後は書かない。
        fetcher.save_cookies().await.expect("saved");
        let writes: Vec<String> = writes.try_iter().collect();
        assert_eq!(writes.len(), 3);
        assert!(writes.iter().all(|text| text.contains("sid=a")));
    }

    /// `PROF-7`（TASK-116・MS-3）: Cookie の保存が止まっても、取得は期限で返り、実行スレッドも止まらない。
    #[tokio::test]
    async fn prof_7_stalled_cookie_save_does_not_block_fetch() {
        use std::sync::mpsc;

        let (release, released) = mpsc::channel::<()>();
        let (finished, has_finished) = mpsc::channel();
        let released = Mutex::new(released);
        let write = move |_: &str| {
            // 取得がここを待つ実装なら、合図が来ないまま時間切れになる。
            let released = released.lock().expect("lock");
            let in_time = released.recv_timeout(Duration::from_secs(20)).is_ok();
            let _ = finished.send(in_time);
            Ok(())
        };
        let fetcher = saving_fetcher(Duration::from_secs(2), write);

        let response = fetcher.get(&cookie_server()).await.expect("response");
        assert_eq!(response.body(), b"ok");
        let saved = fetcher.save_cookies().await;
        assert!(matches!(saved, Err(Error::Timeout { .. })), "{saved:?}");
        // 保存はまだ止まっていて、取得が返った後も裏で続く。
        assert_eq!(has_finished.try_recv(), Err(mpsc::TryRecvError::Empty));
        drop(fetcher);
        release.send(()).expect("save is still waiting");
        assert_eq!(has_finished.recv(), Ok(true));
    }

    /// `CDP-2`・TASK-44.6: origin は scheme・host・port のみ。不透明と解析失敗は区別する。
    #[test]
    fn cdp2_url_origin_distinguishes_tuple_opaque_and_parse_error() {
        use super::UrlOrigin::{Opaque, ParseError, Tuple};
        let t = |s: &str| Tuple(s.to_string());
        let cases = [
            ("http://a.example:8080/x?y#z", t("http://a.example:8080")),
            ("https://A.example/", t("https://a.example")),
            ("https://u:p@a.example:443/p", t("https://a.example")),
            ("http://127.0.0.1:3000/", t("http://127.0.0.1:3000")),
            ("about:blank", Opaque),
            ("data:text/html,x", Opaque),
            ("not a url", ParseError),
            ("", ParseError),
        ];
        for (input, want) in cases {
            assert_eq!(super::url_origin(input), want, "{input}");
        }
    }

    /// `JS-5`・`SEC-2`: UA は固定書式で、実ブラウザを装う語を含まない。
    #[test]
    fn js_5_user_agent_is_honest_and_single_sourced() {
        assert_eq!(
            super::USER_AGENT,
            format!("fandhe-browser/{}", env!("CARGO_PKG_VERSION"))
        );
        for banned in ["Chrome", "Mozilla", "Safari", "Headless", "Gecko"] {
            assert!(!super::USER_AGENT.contains(banned), "{banned}");
        }
    }

    use super::*;
    use std::net::Ipv6Addr;

    /// [`ACTIVE_DNS_RESOLUTIONS`]（プロセス全体で共有するグローバル状態）に
    /// 依存するテスト同士を直列化するためのテスト専用ロック。`cargo test`
    /// は同一バイナリ内のテストを既定で並列実行するため、このロックなしで
    /// 同時実行数の上限到達を検証すると、他の DNS 解決テストが偶発的に
    /// 上限超過と誤判定されてフレーキーになる。
    static DNS_CONCURRENCY_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// CORE-1: `url_ip_literal` が IPv4
    /// リテラル host を `IpAddr` として取り出す。
    #[test]
    fn core_1_url_ip_literal_extracts_ipv4() {
        let url = Url::parse("http://127.0.0.1:8080/").expect("valid URL");
        assert_eq!(
            url_ip_literal(&url),
            Some(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)))
        );
    }

    /// CORE-1: `url_ip_literal` が IPv6
    /// リテラル host（`[` `]` 付き）を `IpAddr` として取り出す。
    #[test]
    fn core_1_url_ip_literal_extracts_ipv6() {
        let url = Url::parse("http://[::1]:8080/").expect("valid URL");
        assert_eq!(url_ip_literal(&url), Some(IpAddr::V6(Ipv6Addr::LOCALHOST)));
    }

    /// CORE-1: `url_ip_literal` は
    /// ホスト名（DNS 名）に対しては `None` を返す（[`SafeResolver`] が別途
    /// 検証するため、ここでは扱わない）。
    #[test]
    fn core_1_url_ip_literal_is_none_for_domain_name() {
        let url = Url::parse("http://example.com/").expect("valid URL");
        assert_eq!(url_ip_literal(&url), None);
    }

    /// CORE-1: `is_disallowed_address` が
    /// ループバック・プライベート・リンクローカル・未指定・ブロードキャスト
    /// ・ドキュメント用の各 IPv4 アドレスを内部アドレスとして判定する
    /// （security.md「SSRF」）。
    #[test]
    fn core_1_is_disallowed_address_detects_ipv4_categories() {
        let disallowed = [
            "127.0.0.1",       // loopback
            "10.0.0.1",        // private (10/8)
            "172.16.0.1",      // private (172.16/12)
            "192.168.1.1",     // private (192.168/16)
            "169.254.1.1",     // link-local
            "0.0.0.0",         // unspecified
            "255.255.255.255", // broadcast
            "192.0.2.1",       // documentation (TEST-NET-1)
        ];
        for addr in disallowed {
            let ip: IpAddr = addr.parse().expect("valid IPv4 literal");
            assert!(is_disallowed_address(ip), "{addr} should be disallowed");
        }
    }

    /// CORE-1:
    /// `is_disallowed_address` は `std::net::Ipv4Addr` の安定 API が
    /// カバーしない特殊用途ブロック（共有アドレス空間・ベンチマーク用等）
    /// も内部アドレスとして拒否する（`is_disallowed_ipv4` のドキュメント
    /// 参照）。
    #[test]
    fn core_1_is_disallowed_address_detects_ipv4_special_purpose_blocks() {
        let disallowed = [
            "100.64.0.1",      // 100.64.0.0/10 共有アドレス空間（CGN）
            "100.127.255.254", // 100.64.0.0/10 の範囲末尾
            "198.18.0.1",      // 198.18.0.0/15 ベンチマーク用
            "198.19.255.254",  // 198.18.0.0/15 の範囲末尾
            "192.0.0.1",       // 192.0.0.0/24 IETF Protocol Assignments
            "192.88.99.1",     // 192.88.99.0/24 6to4 Relay Anycast
            "224.0.0.1",       // マルチキャスト
            "240.0.0.1",       // 予約済み
            "0.0.0.1",         // 0.0.0.0/8 ("this network")
        ];
        for addr in disallowed {
            let ip: IpAddr = addr.parse().expect("valid IPv4 literal");
            assert!(is_disallowed_address(ip), "{addr} should be disallowed");
        }
    }

    /// `RENDER-3`・`SEC-2`・TASK-134・MS-12: 一覧に書けないクラウドの管理用のアドレスは、公開の範囲にあっても
    /// 内側として断る（埋め込み表記を含む）。隣のアドレスは公開のまま。
    #[test]
    fn render_3_is_disallowed_address_rejects_cloud_metadata() {
        let disallowed = [
            "168.63.129.16",
            "::ffff:168.63.129.16",
            "64:ff9b::a83f:8110",
            "100.100.100.200",
            "192.0.0.192",
            "fd00:ec2::254",
            "fd20:ce::254",
            "fd00:c1::a9fe:a9fe",
            "fd00:42::42",
        ];
        for addr in disallowed {
            let ip: IpAddr = addr.parse().expect("valid IP literal");
            assert!(is_disallowed_address(ip), "{addr} should be disallowed");
        }
        for addr in ["168.63.129.15", "168.63.129.17", "::ffff:168.63.129.15"] {
            let ip: IpAddr = addr.parse().expect("valid IP literal");
            assert!(!is_disallowed_address(ip), "{addr} should be allowed");
        }
    }

    /// CORE-1: `is_disallowed_address` は
    /// グローバルに到達可能な IPv4 アドレスを内部アドレスとして誤判定しない。
    #[test]
    fn core_1_is_disallowed_address_allows_global_ipv4() {
        let allowed = ["8.8.8.8", "1.1.1.1", "93.184.216.34"];
        for addr in allowed {
            let ip: IpAddr = addr.parse().expect("valid IPv4 literal");
            assert!(!is_disallowed_address(ip), "{addr} should be allowed");
        }
    }

    /// CORE-1:
    /// `is_disallowed_address` は IPv6 のループバック・ユニークローカル・
    /// リンクローカル・非推奨のサイトローカル（`fec0::/10`。
    /// RFC 3879 で非推奨だが到達可能な環境が残るため
    /// 引き続き拒否する）・マルチキャスト（`ff00::/8`。スコープ
    /// （link-local/site-local/global）によらず拒否する）、および
    /// v4-mapped アドレス（`::ffff:127.0.0.1`・`::ffff:224.0.0.1`）に
    /// 埋め込まれた IPv4 側の分類のいずれもすり抜けない。
    #[test]
    fn core_1_is_disallowed_address_detects_ipv6_categories() {
        let disallowed = [
            "::1",              // loopback
            "::",               // unspecified
            "fc00::1",          // unique local
            "fe80::1",          // unicast link-local
            "fec0::1",          // 非推奨サイトローカル（fec0::/10 の先頭）
            "feff:ffff::1",     // 非推奨サイトローカル（fec0::/10 の末尾）
            "ff02::1",          // マルチキャスト（link-local scope）
            "ff05::2",          // マルチキャスト（site-local scope）
            "ff0e::1",          // マルチキャスト（global scope）
            "::ffff:127.0.0.1", // v4-mapped loopback
            "::ffff:10.0.0.1",  // v4-mapped private
            "::ffff:224.0.0.1", // v4-mapped マルチキャスト（#464）
        ];
        for addr in disallowed {
            let ip: IpAddr = addr.parse().expect("valid IPv6 literal");
            assert!(is_disallowed_address(ip), "{addr} should be disallowed");
        }
    }

    /// CORE-1: `is_disallowed_address` は
    /// グローバルに到達可能な IPv6 アドレスを内部アドレスとして誤判定しない。
    #[test]
    fn core_1_is_disallowed_address_allows_global_ipv6() {
        let ip: IpAddr = "2606:4700:4700::1111".parse().expect("valid IPv6 literal");
        assert!(!is_disallowed_address(ip), "global IPv6 should be allowed");
    }

    /// CORE-1・RENDER-3・SEC-4: IPv4-translated の内部 IPv4 を拒否する。
    #[test]
    fn core_1_is_disallowed_address_rejects_ipv4_translated_internal() {
        for s in [
            "::ffff:0:7f00:1",
            "::ffff:0:a00:1",
            "::ffff:0:a9fe:a9fe",
            "::ffff:0:c0a8:1",
            "::ffff:0:0:0",
            // 224.0.0.1（224/4）・100.64.0.1（100.64/10。#1458）
            "::ffff:0:e000:1",
            "::ffff:0:6440:1",
        ] {
            let ip: IpAddr = s.parse().expect("valid ipv6");
            assert!(is_disallowed_address(ip), "{s} must be rejected");
        }
    }

    /// CORE-1: IPv4-translated の公開 IPv4 は許可する。
    #[test]
    fn core_1_is_disallowed_address_allows_ipv4_translated_global() {
        for s in ["::ffff:0:808:808", "::ffff:0:101:101"] {
            let ip: IpAddr = s.parse().expect("valid ipv6");
            assert!(!is_disallowed_address(ip), "{s} must be allowed");
        }
    }

    /// CORE-1・RENDER-3・SEC-4（#1458）: IPv4-translated `::ffff:0:0:0/96` のプレフィクス境界。
    /// 末尾が内部 IPv4（127.0.0.1・10.0.0.1）でも、プレフィクスが translated と一致しない
    /// アドレスは許可する。translated 分岐の `s0..s3 == 0`（s0・s1・s2・s3 それぞれ）・
    /// `s4 == 0xffff`・`s5 == 0` の各条件が落ちると拒否に変わるため、取りこぼしを検出できる。`::/8` の未割当は
    /// denylist 方式なので「許可」で一貫する（`2003::1` の許可と同じ扱い）。
    #[test]
    fn core_1_is_disallowed_address_ipv4_translated_prefix_boundary() {
        for s in [
            // s5 != 0（`s5 == 0` の検査を検出）
            "::ffff:1:7f00:1",
            "::ffff:1:a00:1",
            // s0 != 0（`s0 == 0` の検査を検出）
            "1::ffff:0:7f00:1",
            // s1 != 0（`s1 == 0` の検査を検出）
            "0:1:0:0:ffff:0:7f00:1",
            // s2 != 0（`s2 == 0` の検査を検出）
            "0:0:1:0:ffff:0:7f00:1",
            // s3 != 0（`s3 == 0` の検査を検出）
            "0:0:0:1:ffff:0:7f00:1",
            // 公開 IPv4 の過剰拒否がないことの確認
            "::ffff:1:808:808",
            "1::ffff:0:808:808",
        ] {
            let ip: IpAddr = s.parse().expect("valid ipv6");
            assert!(!is_disallowed_address(ip), "{s} must be allowed");
        }
    }

    /// CORE-1・RENDER-3: v4-mapped の内部 IPv4 と、Teredo のサーバー / クライアント
    /// 片方だけが内部のアドレスを拒否する。Teredo のクライアントは IPv4 のビット反転
    /// （127.0.0.1 = 7f00:0001 -> 80ff:fffe、10.0.0.1 = 0a00:0001 -> f5ff:fffe）。
    #[test]
    fn core_1_is_disallowed_address_rejects_mapped_and_teredo_mixed() {
        for s in [
            "::ffff:127.0.0.1",
            "2001:0:808:808:8000:63bf:80ff:fffe",
            "2001:0:808:808:8000:63bf:f5ff:fffe",
            "2001:0:c0a8:1:8000:63bf:fefe:fefe",
        ] {
            let ip: IpAddr = s.parse().expect("valid ipv6");
            assert!(is_disallowed_address(ip), "{s} must be rejected");
        }
        // サーバー・クライアントとも公開（8.8.8.8 / 1.1.1.1）
        let ok: IpAddr = "2001:0:808:808:8000:63bf:fefe:fefe".parse().expect("valid");
        assert!(!is_disallowed_address(ok));
    }

    /// CORE-1（#1443）: 内部 IPv4 を埋め込んだ NAT64・6to4・IPv4 互換・Teredo は拒否する。
    #[test]
    fn core_1_is_disallowed_address_rejects_embedded_internal_ipv4() {
        for addr in [
            "64:ff9b::7f00:1",                      // NAT64 127.0.0.1
            "64:ff9b::a00:1",                       // NAT64 10.0.0.1
            "64:ff9b::a9fe:a9fe",                   // NAT64 169.254.169.254
            "64:ff9b::c0a8:1",                      // NAT64 192.168.0.1
            "64:ff9b:1::a9fe:a9fe",                 // NAT64 ローカル用 /96 169.254.169.254
            "64:ff9b:1::a00:1",                     // NAT64 ローカル用 /96 10.0.0.1
            "64:ff9b:1::800:0",                     // /96 では公開 8.0.0.0・/64 では内部 0.0.0.8
            "64:ff9b:1::808:808",                   // ローカル用 /48 は公開に見えても拒否
            "64:ff9b:1:a9fe:a9:fe00::",             // NAT64 ローカル用 /48（曖昧・fail-closed）
            "64:ff9b:1:1::808:808",                 // 中間が 0 でない（fail-closed）
            "2002:7f00:1::",                        // 6to4 127.0.0.1
            "2002:a00:1::1",                        // 6to4 10.0.0.1
            "2002:a9fe:a9fe::",                     // 6to4 169.254.169.254
            "2002:c0a8:1::1",                       // 6to4 192.168.0.1
            "::7f00:1",                             // 互換 127.0.0.1
            "::a00:1",                              // 互換 10.0.0.1
            "::a9fe:a9fe",                          // 互換 169.254.169.254
            "::c0a8:1",                             // 互換 192.168.0.1
            "2001:0:4136:e378:8000:63bf:80ff:fffe", // Teredo client 127.0.0.1
            "2001:0:4136:e378:8000:63bf:f5ff:fffe", // Teredo client 10.0.0.1
            "2001:0:4136:e378:8000:63bf:5601:5601", // Teredo client 169.254.169.254
            "2001:0:4136:e378:8000:63bf:3f57:fffe", // Teredo client 192.168.0.1
            "2001:0:a00:1:8000:63bf:f7f7:f7f7",     // Teredo server 10.0.0.1
        ] {
            let ip: IpAddr = addr.parse().expect("valid IPv6 literal");
            assert!(is_disallowed_address(ip), "{addr} should be disallowed");
        }
    }

    /// CORE-1（#1443）: 公開 IPv4 の埋め込みと形式の範囲外は許可する。
    #[test]
    fn core_1_is_disallowed_address_allows_embedded_global_ipv4() {
        for addr in [
            "64:ff9b::808:808",                     // NAT64 8.8.8.8
            "2002:808:808::1",                      // 6to4 8.8.8.8
            "::808:808",                            // 互換 8.8.8.8
            "::ffff:808:808",                       // mapped 8.8.8.8
            "2001:0:4136:e378:8000:63bf:f7f7:f7f7", // Teredo 公開サーバー・公開クライアント
            "2001:4860:4860::8888",                 // Teredo ではない
            "2003::1",                              // 6to4 ではない
        ] {
            let ip: IpAddr = addr.parse().expect("valid IPv6 literal");
            assert!(!is_disallowed_address(ip), "{addr} should be allowed");
        }
    }

    /// CORE-1（#464）: `SafeResolver::resolve` は
    /// `allow_private_network_access == false`（既定）のとき、host が
    /// IPv6 マルチキャストの IP リテラルであれば
    /// `DisallowedAddressMarker`（`downcast_ref` で判別できるマーカー）を
    /// 返す。`(&str, u16)::to_socket_addrs` は IPv6 リテラルを getaddrinfo に
    /// 渡さずそのまま解析するため、ネットワークに依存せず 3 OS で安定する
    /// （DNS 解決経路も `is_disallowed_address` の判定を必ず通ることの確認。
    /// [`is_disallowed_address`] のドキュメント参照）。
    #[tokio::test]
    // DNS_CONCURRENCY_TEST_LOCK は `#[tokio::test]` の既定（単一スレッド
    // ランタイム）で、同一テスト内に他タスクが存在しないため await を挟んでも
    // デッドロックしない（テスト間の直列化のみが目的）。
    #[allow(clippy::await_holding_lock)]
    async fn core_1_safe_resolver_rejects_ipv6_multicast_by_default() {
        let _guard = DNS_CONCURRENCY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let resolver = SafeResolver {
            allow_private_network_access: false,
            allow_listed_localhost: false,
        };
        let name: Name = "ff02::1".parse().expect("valid resolver name");
        match resolver.resolve(name).await {
            Ok(_) => panic!("既定では IPv6 マルチキャストの解決結果は拒否されるはず"),
            Err(err) => assert!(
                err.downcast_ref::<DisallowedAddressMarker>().is_some(),
                "unexpected error: {err}"
            ),
        }
    }

    /// CORE-1: `SafeResolver::resolve` は
    /// `allow_private_network_access == false`（既定）のとき、host が
    /// ループバックの IP リテラルであれば
    /// `DisallowedAddressMarker`（`downcast_ref` で判別できるマーカー）を
    /// 返す。`Fetcher::get` はこのリゾルバを初回リクエスト・リダイレクト先の
    /// 両方の接続で使う（[`Fetcher::new`] の `ClientBuilder::dns_resolver`）
    /// ため、この単体テストは「接続の種類（初回かリダイレクト先か）に関係
    /// なく同一の判定になる」ことをリゾルバ単体で保証する。
    #[tokio::test]
    // DNS_CONCURRENCY_TEST_LOCK は `#[tokio::test]` の既定（単一スレッド
    // ランタイム）で、同一テスト内に他タスクが存在しないため await を挟んでも
    // デッドロックしない（テスト間の直列化のみが目的）。
    #[allow(clippy::await_holding_lock)]
    async fn core_1_safe_resolver_rejects_loopback_by_default() {
        let _guard = DNS_CONCURRENCY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let resolver = SafeResolver {
            allow_private_network_access: false,
            allow_listed_localhost: false,
        };
        let name: Name = "127.0.0.1".parse().expect("valid resolver name");
        // `Addrs`（`Ok` 側の型）は `Iterator` トレイトオブジェクトで `Debug`
        // を実装しないため、`expect_err` は使えず `match` で判定する。
        match resolver.resolve(name).await {
            Ok(_) => panic!("既定ではループバックの解決結果は拒否されるはず"),
            Err(err) => assert!(
                err.downcast_ref::<DisallowedAddressMarker>().is_some(),
                "unexpected error: {err}"
            ),
        }
    }

    /// CORE-1: `SafeResolver::resolve` は
    /// `allow_private_network_access == true` のとき、同じループバックの
    /// host を許可する（opt-in の単体確認）。
    #[tokio::test]
    // DNS_CONCURRENCY_TEST_LOCK は `#[tokio::test]` の既定（単一スレッド
    // ランタイム）で、同一テスト内に他タスクが存在しないため await を挟んでも
    // デッドロックしない（テスト間の直列化のみが目的）。
    #[allow(clippy::await_holding_lock)]
    async fn core_1_safe_resolver_allows_loopback_when_opted_in() {
        let _guard = DNS_CONCURRENCY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let resolver = SafeResolver {
            allow_private_network_access: true,
            allow_listed_localhost: false,
        };
        let name: Name = "127.0.0.1".parse().expect("valid resolver name");
        let mut addrs = resolver
            .resolve(name)
            .await
            .expect("opt-in 時はループバックの解決結果が許可されるはず");
        assert_eq!(
            addrs.next().map(|addr| addr.ip()),
            Some(IpAddr::V4(Ipv4Addr::LOCALHOST))
        );
    }

    /// `RENDER-3`・`SEC-2`・TASK-134・MS-12: 一覧の `localhost` は名前がちょうど `localhost` のときだけ OS に問わず
    /// ループバックの 2 つに固定して通す。ほかの名前（ここでは IP の文字列で代える）は一覧があっても内側なら断る。
    #[tokio::test]
    // DNS_CONCURRENCY_TEST_LOCK は単一スレッドのランタイムでテスト間を直列にするだけ（上の試験と同じ）。
    #[allow(clippy::await_holding_lock)]
    async fn render_3_safe_resolver_fixes_only_listed_localhost() {
        let _guard = DNS_CONCURRENCY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let resolve = |allow_listed_localhost: bool, name: &'static str| {
            let resolver = SafeResolver {
                allow_private_network_access: false,
                allow_listed_localhost,
            };
            resolver.resolve(name.parse().expect("valid name"))
        };
        let addrs: Vec<IpAddr> = match resolve(true, "localhost").await {
            Ok(addrs) => addrs.map(|addr| addr.ip()).collect(),
            Err(err) => panic!("一覧の localhost は通るはず: {err}"),
        };
        assert_eq!(
            addrs,
            [
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V6(Ipv6Addr::LOCALHOST)
            ]
        );
        match resolve(true, "127.0.0.1").await {
            Ok(_) => panic!("localhost 以外の名前は一覧があっても断られるはず"),
            Err(err) => assert_eq!(
                err.downcast_ref::<DisallowedAddressMarker>()
                    .map(|marker| marker.address),
                Some(IpAddr::V4(Ipv4Addr::LOCALHOST))
            ),
        }
        match resolve(false, "localhost").await {
            Ok(_) => panic!("一覧に localhost が無ければ断られるはず"),
            Err(err) => assert!(
                err.downcast_ref::<DisallowedAddressMarker>()
                    .is_some_and(|marker| marker.address.is_loopback()),
                "unexpected error: {err}"
            ),
        }
    }

    /// CORE-1: `resolve_blocking` は
    /// `std::net::ToSocketAddrs` による同期 DNS 解決を非同期に完了させ、
    /// 成功時は解決結果（`SocketAddr` の一覧）を返す（[`SafeResolver`] の
    /// ドキュメント「解決専用の OS スレッドへオフロードする」の機能確認）。
    #[tokio::test]
    // DNS_CONCURRENCY_TEST_LOCK は `#[tokio::test]` の既定（単一スレッド
    // ランタイム）で、同一テスト内に他タスクが存在しないため await を挟んでも
    // デッドロックしない（テスト間の直列化のみが目的）。
    #[allow(clippy::await_holding_lock)]
    async fn core_1_resolve_blocking_resolves_ip_literal_host() {
        let _guard = DNS_CONCURRENCY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let addrs = resolve_blocking("127.0.0.1".to_string())
            .await
            .expect("127.0.0.1 の解決は成功するはず");
        assert!(
            addrs
                .iter()
                .any(|addr| addr.ip() == IpAddr::V4(Ipv4Addr::LOCALHOST)),
            "127.0.0.1 の解決結果に自身のアドレスが含まれるはず: {addrs:?}"
        );
    }

    /// CORE-1:
    /// `resolve_blocking` は空文字列 host を明示的に拒否し `Err` を返す
    /// （`panic` しない。[`SafeResolver::resolve`] が `?` でそのまま伝播する
    /// 経路の確認）。Unix/macOS の `getaddrinfo` は空文字列 host に対して
    /// `Err` を返すが、Windows は同じ入力に対してローカルインターフェース
    /// のアドレス群を返すため、OS の解決結果に委ねると 3 OS で挙動が
    /// 食い違う（`resolve_blocking` のドキュメント参照）。この明示チェックに
    /// より 3 OS で同一の `Err` になることをここで確認する。
    #[tokio::test]
    // DNS_CONCURRENCY_TEST_LOCK は `#[tokio::test]` の既定（単一スレッド
    // ランタイム）で、同一テスト内に他タスクが存在しないため await を挟んでも
    // デッドロックしない（テスト間の直列化のみが目的）。
    #[allow(clippy::await_holding_lock)]
    async fn core_1_resolve_blocking_returns_err_on_resolution_failure() {
        let _guard = DNS_CONCURRENCY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let result = resolve_blocking(String::new()).await;
        assert!(
            result.is_err(),
            "空文字列 host の解決は Err になるはず: {result:?}"
        );
    }

    /// CORE-1: 同時実行の DNS 解決数が
    /// 上限（[`MAX_CONCURRENT_DNS_RESOLUTIONS`]）に達している間、
    /// `resolve_blocking` は新規スレッドを生成せず、
    /// `TooManyDnsResolutionsMarker`（`downcast_ref` で判別できるマーカー）
    /// を伴う `Err` を即座に返す（無制限なスレッド生成による DoS を防ぐ。
    /// security.md「不安全な設計」）。
    #[tokio::test]
    // DNS_CONCURRENCY_TEST_LOCK は `#[tokio::test]` の既定（単一スレッド
    // ランタイム）で、同一テスト内に他タスクが存在しないため await を挟んでも
    // デッドロックしない（テスト間の直列化のみが目的）。
    #[allow(clippy::await_holding_lock)]
    async fn core_1_resolve_blocking_rejects_when_concurrency_limit_reached() {
        let _guard = DNS_CONCURRENCY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut acquired = 0usize;
        while try_acquire_dns_resolution_slot() {
            acquired += 1;
        }
        assert_eq!(
            acquired, MAX_CONCURRENT_DNS_RESOLUTIONS,
            "テスト開始時点で他の枠が確保されていないはず"
        );

        let result = resolve_blocking("127.0.0.1".to_string()).await;
        match result {
            Ok(addrs) => panic!("上限到達時は解決を試みないはず: {addrs:?}"),
            Err(err) => assert!(
                err.downcast_ref::<TooManyDnsResolutionsMarker>().is_some(),
                "unexpected error: {err}"
            ),
        }

        for _ in 0..acquired {
            release_dns_resolution_slot();
        }
    }

    /// CORE-1（#37。TASK-24.3・MS-1）: `FetchOptions::default()`（`FetchOptions::new()`
    /// と同義）が具体値の既定値を返す（REPAIR-4「戻り値は具体値で書く」の
    /// 単体確認。既存の結合テストはこれらの既定値を前提にするだけで、値
    /// そのものは検証していなかった）。
    #[test]
    fn core_1_fetch_options_default_values() {
        let options = FetchOptions::default();
        assert_eq!(options.timeout, Duration::from_secs(30));
        assert_eq!(options.connect_timeout, Duration::from_secs(10));
        assert_eq!(options.max_redirects, 10);
        assert_eq!(options.max_body_bytes, 16 * 1024 * 1024);
        assert!(!options.allow_private_network_access);

        let via_new = FetchOptions::new();
        assert_eq!(via_new.timeout, options.timeout);
        assert_eq!(via_new.connect_timeout, options.connect_timeout);
        assert_eq!(via_new.max_redirects, options.max_redirects);
        assert_eq!(via_new.max_body_bytes, options.max_body_bytes);
        assert_eq!(
            via_new.allow_private_network_access,
            options.allow_private_network_access
        );
    }

    /// CORE-1（#37。TASK-24.3・MS-1）: 各 `with_*` ビルダーが対応フィールドを
    /// 指定した具体値に設定する（他のフィールドは既定値のまま変わらない）。
    #[test]
    fn core_1_fetch_options_builders_set_fields() {
        let options = FetchOptions::new()
            .with_timeout(Duration::from_millis(1234))
            .with_connect_timeout(Duration::from_millis(567))
            .with_max_redirects(3)
            .with_max_body_bytes(2048)
            .with_allow_private_network_access(true);

        assert_eq!(options.timeout, Duration::from_millis(1234));
        assert_eq!(options.connect_timeout, Duration::from_millis(567));
        assert_eq!(options.max_redirects, 3);
        assert_eq!(options.max_body_bytes, 2048);
        assert!(options.allow_private_network_access);
    }

    /// CORE-1（#37。TASK-24.3・MS-1）: `FetchOptions::validate` はゼロ値の
    /// `timeout`・`connect_timeout`・`max_body_bytes` それぞれについて
    /// `Error::InvalidInput` を返し、`message` にフィールド名を含む
    /// （既存の結合テスト `core_1_fetcher_new_rejects_zero_*` はバリアントの
    /// 種類のみ確認していたため、メッセージの具体値でここを補強する）。
    #[test]
    fn core_1_validate_rejects_zero_values_with_message() {
        let cases: [(FetchOptions, &str); 3] = [
            (FetchOptions::new().with_timeout(Duration::ZERO), "timeout"),
            (
                FetchOptions::new().with_connect_timeout(Duration::ZERO),
                "connect_timeout",
            ),
            (FetchOptions::new().with_max_body_bytes(0), "max_body_bytes"),
        ];
        for (options, expected_field) in cases {
            match options.validate() {
                Ok(()) => panic!("{expected_field} = 0 は InvalidInput になるはず"),
                Err(Error::InvalidInput { message }) => {
                    assert!(
                        message.contains(expected_field),
                        "message は {expected_field:?} を含むはず: {message}"
                    );
                }
                Err(other) => panic!("unexpected error: {other:?}"),
            }
        }
    }

    /// CORE-1（#37。TASK-24.3・MS-1）: `reject_disallowed_scheme` は `http`/`https`
    /// を許可し、それ以外（`file`・`data`・`javascript`・`ftp`・`ws`・`about`）
    /// を `Error::DisallowedScheme { scheme }` として拒否する
    /// （テーブル駆動。security.md「SSRF」）。
    #[test]
    fn core_1_reject_disallowed_scheme_table() {
        let allowed = ["http://example.com/", "https://example.com/"];
        for url in allowed {
            let parsed = Url::parse(url).expect("valid URL");
            assert!(
                reject_disallowed_scheme(&parsed).is_ok(),
                "{url} は許可されるはず"
            );
        }

        let disallowed = [
            ("file:///etc/passwd", "file"),
            ("data:text/html,x", "data"),
            ("javascript:alert(1)", "javascript"),
            ("ftp://example.com/", "ftp"),
            ("ws://example.com/", "ws"),
            ("about:blank", "about"),
        ];
        for (url, expected_scheme) in disallowed {
            let parsed = Url::parse(url).expect("valid URL");
            match reject_disallowed_scheme(&parsed) {
                Ok(()) => panic!("{url} は拒否されるはず"),
                Err(Error::DisallowedScheme { scheme }) => {
                    assert_eq!(scheme, expected_scheme, "unexpected scheme for {url}");
                }
                Err(other) => panic!("unexpected error for {url}: {other:?}"),
            }
        }
    }

    /// CORE-1（#37。TASK-24.3・MS-1）: `reject_disallowed_address` は
    /// `allow_private_network_access` の値で挙動を切り替える。
    /// - `false`（既定）: ループバック IP リテラルを `DisallowedAddress` で拒否
    /// - `true`（opt-in）: 同じループバック IP リテラルを許可
    /// - host が DNS 名（IP リテラルでない）の場合は `allow` の値に関わらず
    ///   `Ok`（[`SafeResolver`] が解決結果側で別途検証するため、この関数の
    ///   責務範囲外であることの確認）
    #[test]
    fn core_1_reject_disallowed_address_bypassed_when_opted_in() {
        let loopback = Url::parse("http://127.0.0.1:8080/").expect("valid URL");
        match reject_disallowed_address(&loopback, false, &AllowedTargets::default()) {
            Ok(()) => panic!("既定ではループバック IP リテラルは拒否されるはず"),
            Err(Error::DisallowedAddress { address }) => {
                assert_eq!(address, "127.0.0.1");
            }
            Err(other) => panic!("unexpected error: {other:?}"),
        }
        assert!(
            reject_disallowed_address(&loopback, true, &AllowedTargets::default()).is_ok(),
            "opt-in 時はループバック IP リテラルが許可されるはず"
        );

        let domain = Url::parse("http://example.com/").expect("valid URL");
        assert!(
            reject_disallowed_address(&domain, false, &AllowedTargets::default()).is_ok(),
            "DNS 名の host は allow=false でも Ok（SafeResolver が別途検証する）はず"
        );
        assert!(
            reject_disallowed_address(&domain, true, &AllowedTargets::default()).is_ok(),
            "DNS 名の host は allow=true でも Ok のはず"
        );
    }

    /// RENDER-3・CORE-1（TASK-38・#235）: `check_network_target_url` は許可外の到達先を拒否し、
    /// 許可時は正規化した URL を返す。
    #[test]
    fn render_3_check_network_target_url_table() {
        for url in [
            "http://127.0.0.1/",
            "http://[::1]/",
            "http://2130706433/",
            "http://0x7f.1/",
            "http://LOCALHOST./",
            "http://a.localhost/",
            "http://10.0.0.1/",
        ] {
            assert!(
                check_network_target_url(url, false).is_err(),
                "{url} は拒否されるはず"
            );
            assert!(
                check_network_target_url(url, true).is_ok(),
                "{url} は allow=true で許可されるはず"
            );
        }
        for url in ["file:///etc/passwd", "data:text/html,x", "javascript:1"] {
            assert!(check_network_target_url(url, true).is_err(), "{url}");
        }
        assert!(check_network_target_url("not a url", true).is_err());
        assert_eq!(
            check_network_target_url("https://Example.com/a?b", false).expect("ok"),
            "https://example.com/a?b"
        );
        assert_eq!(
            check_network_target_url("http://2130706433/", true).expect("ok"),
            "http://127.0.0.1/"
        );
    }

    fn targets(list: &[&str]) -> AllowedTargets {
        use crate::allowed_targets::AllowedTarget;
        AllowedTargets::new(
            list.iter()
                .map(|t| AllowedTarget::parse(t).expect("valid target")),
        )
    }

    /// `RENDER-3`・`SEC-2`・TASK-134・MS-12: 一覧を指定すると、主フレームの検査は一覧の外の公開先も断る（内側を許す設定でも同じ）。
    /// サブリソースの検査は公開先を通し、一覧が空なら主フレームの検査も今と同じ。戻り値は userinfo を残す。
    #[test]
    fn render_3_check_main_frame_url_limits_to_list_only_when_listed() {
        let listed = targets(&["http://localhost:3000"]);
        let empty = AllowedTargets::default();
        assert_eq!(
            check_main_frame_url("http://u:p@localhost:3000/a", false, &listed).expect("ok"),
            "http://u:p@localhost:3000/a"
        );
        for allow_private in [false, true] {
            for (url, address) in [
                ("https://example.com/", "example.com"),
                ("http://93.184.215.14/", "93.184.215.14"),
                (
                    "http://[2606:2800:21f:cb07:6820:80da:af6b:8b2c]/",
                    "2606:2800:21f:cb07:6820:80da:af6b:8b2c",
                ),
            ] {
                assert!(
                    matches!(
                        check_main_frame_url(url, allow_private, &listed),
                        Err(Error::DisallowedAddress { address: ref a }) if a == address
                    ),
                    "{url}"
                );
                let sub = check_network_target_url_with_targets(url, allow_private, &listed);
                assert_eq!(sub.expect("サブリソースは公開先を通す"), url);
                let main = check_main_frame_url(url, allow_private, &empty);
                assert_eq!(main.expect("一覧が空なら今と同じ"), url);
            }
        }
    }

    /// `RENDER-3`・`SEC-2`・TASK-134・MS-12: 一覧に一致する URL だけを通し、ポート違い・`localhost` の表記ゆれ・一覧に無い内側は断る。
    #[test]
    fn render_3_check_network_target_url_with_targets_table() {
        let listed = targets(&["http://localhost:3000", "http://127.0.0.1:8080"]);
        let check = |url| check_network_target_url_with_targets(url, false, &listed);
        assert_eq!(
            check("http://localhost:3000/a").expect("ok"),
            "http://localhost:3000/a"
        );
        assert_eq!(
            check("http://2130706433:8080/").expect("ok"),
            "http://127.0.0.1:8080/"
        );
        for (url, address) in [
            ("http://localhost:3001/", "localhost"),
            ("https://localhost:3000/", "localhost"),
            ("http://localhost.:3000/", "localhost"),
            ("http://a.localhost:3000/", "localhost"),
            ("http://127.0.0.1:3000/", "127.0.0.1"),
            ("http://[::ffff:127.0.0.1]:8080/", "::ffff:127.0.0.1"),
            ("http://169.254.169.254:8080/", "169.254.169.254"),
        ] {
            assert!(
                matches!(check(url), Err(Error::DisallowedAddress { address: ref a }) if a == address),
                "{url}: {:?}",
                check(url)
            );
        }
    }
}
