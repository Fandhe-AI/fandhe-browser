//! 本物の Servo ホストバイナリと `HostRenderer`（core `Renderer` 実装）を繋ぐ結合テスト
//! （RENDER-3・RENDER-4・SEC-2。TASK-38.8b。設計 `docs/design/servo-host-design.md` §7・§8.1）。
//!
//! 偽ホストを使う `basic_api.rs` と対になり、ループバックの固定 HTML を配信して load・screenshot・visibility・bounding_box、
//! load タイムアウト、不許可 URL の拒否を実 Servo で確認する。ホストバイナリが要るため `Cargo.toml` で `test = false`
//! （既定の `cargo test` から外す）とし、`servo-host-ubuntu` が次のコマンドで明示実行する。
//! `FANDHE_BROWSER_RENDER_HOST=<絶対パス> cargo test -p fandhe-browser-render --test real_host -- --test-threads=1`
//! 環境変数が未設定・不正なら skip せず panic する（fail-closed。通ったように見せない）。外部入力の経路ではないため `unwrap` / `expect` / `panic!` を使う。
//!
//! # egress 隔離の実ホスト検証（RENDER-3・SEC-2・TASK-38）
//!
//! `render3_egress_*` の 3 本は、`FANDHE_BROWSER_RENDER_EGRESS_ISOLATION=required` のときだけ実ホストを bwrap（Linux）・sandbox-exec（macOS）で
//! 隔離して検証する。隔離できない環境では `Required` の起動が `EgressIsolationUnavailable` で失敗し、テストも落ちる（pass にしない）。
//! 未設定のときは隔離なしの既存実行を壊さないよう、`Required` が隔離不能の環境で起動を拒否することだけを確かめて終わる。他の値は panic する。
//! 手動の実測は xos-measure の suite `egress-host`。使うのは loopback のテストサーバーだけで、外部ネットワークには出ない。
//!
//! Linux（bwrap）では、隔離下の読み込み後にプロセスツリー（ラッパー -> ns 内 pid 1 -> ホスト -> 子孫）を辿り、`EGRESS-PROCTREE` 接頭辞の
//! 1 行を 3 本のテストが 1 行ずつ（計 3 行）出す（rss 監視の pid 解決の前提の実測）。ns 内 pid 1 の子が 1 件でなければ失敗する。
//! 走査失敗・pid 未解決のときは、成功行の件数判定を崩さないよう別の `EGRESS-PROCTREE-FAIL` 接頭辞の行を出してから落ちる。
//! `status`: core の `PageLoad` は `final_url` しか持たず Servo 0.7.0 のホストも返さないため、`HostProcess` 層で `status() == None` を確認する（REPAIR-3）。

#[path = "support/context_server.rs"]
mod context_server;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use fandhe_browser_core::EgressIsolationMode;
use fandhe_browser_core::render::{
    ElementRef, FrozenArea, FrozenCapture, ImageFormat, PageRef, RenderError, Renderer,
    ScreenshotOptions,
};
use fandhe_browser_render::host_process::{
    EgressIsolationStatus, EgressIsolationUnavailable, HOST_BINARY_ENV, HostProcess,
    HostProcessConfig, HostProcessError, HostTimeouts, IsolationBackend, IsolationProbe,
    resolve_host_binary, walk_wrapped_proc_tree_live,
};
use fandhe_browser_render::host_renderer::{HostRenderer, HostRendererConfig};
use fandhe_browser_render::protocol::{HostErrorKind, LoadParams, Request, VisibilityParams};

/// スクリーンショット用（上半分が赤・下半分が青）。
const SHOT_BODY: &str = "<html><head><title>fixture</title></head><body style=\"margin:0\"><div style=\"height:400px;background:#f00\"></div><div style=\"height:400px;background:#00f\"></div></body></html>";

/// 可視性判定用。
const VIS_BODY: &str = "<html><head><title>vis</title></head><body style=\"margin:0\">\
<div id=\"shown\" style=\"width:100px;height:100px\">a</div>\
<div id=\"none\" style=\"display:none\">b</div>\
<div id=\"vh\" style=\"visibility:hidden;width:50px;height:50px\">c</div>\
<div id=\"off\" style=\"position:absolute;top:-1000px;width:50px;height:50px\">d</div>\
<div data-k=\"x'y\" style=\"width:10px;height:10px\">e</div>\
</body></html>";

/// 境界ボックス用（全要素が絶対配置で期待矩形が既知）。
const BOX_BODY: &str = "<html><head><title>box</title></head><body style=\"margin:0\">\
<div id=\"abs\" style=\"position:absolute;left:10px;top:20px;width:30px;height:40px\"></div>\
<div id=\"frac\" style=\"position:absolute;left:5.5px;top:7.25px;width:12.5px;height:3.75px\"></div>\
<div id=\"off\" style=\"position:absolute;left:0;top:-1000px;width:50px;height:50px\"></div>\
<div id=\"none\" style=\"display:none\"></div>\
</body></html>";

fn host_config(timeouts: HostTimeouts) -> HostProcessConfig {
    let env = std::env::var_os(HOST_BINARY_ENV)
        .unwrap_or_else(|| panic!("{HOST_BINARY_ENV} must be set to the servo host binary"));
    // exe_dir は渡さない（隣接ファイルを誤って拾わない）。
    let bin = resolve_host_binary(None, Some(env.as_os_str()), None)
        .unwrap_or_else(|e| panic!("invalid host binary: {e}"));
    // 隔離なしに固定する（隔離の検証は `render3_egress_*` を参照。本テストは従来どおりの起動を確かめる）。
    // 隔離なしでもプロキシ経由になる（RENDER-3・SEC-2）。loopback のテストサーバーへ出すため許可する。
    HostProcessConfig::new(bin)
        .with_timeouts(timeouts)
        .with_allow_private_network_access(true)
        .with_isolation_probe(IsolationProbe::Unavailable(
            EgressIsolationUnavailable::SandboxToolNotFound,
        ))
        // 既定の stderr 警告（RENDER-3）は CI ログのノイズになるため捨てる。
        .with_isolation_warning(std::sync::Arc::new(|_| {}))
}

fn renderer(timeouts: HostTimeouts, allow_private: bool, load_ms: Option<u32>) -> HostRenderer {
    HostRenderer::new(
        HostRendererConfig::new(host_config(timeouts))
            .with_allow_private_network_access(allow_private)
            .with_load_timeout_ms(load_ms),
    )
}

fn sel(s: &str) -> ElementRef {
    ElementRef::Selector(s.to_owned())
}

fn variant(e: &RenderError) -> &'static str {
    match e {
        RenderError::RenderingDisabled => "RenderingDisabled",
        RenderError::ElementNotFound => "ElementNotFound",
        RenderError::Timeout => "Timeout",
        RenderError::HostUnavailable => "HostUnavailable",
        RenderError::HostExitedBeforeHello => "HostExitedBeforeHello",
        RenderError::ProtocolMismatch => "ProtocolMismatch",
        RenderError::PageNotLoaded => "PageNotLoaded",
        RenderError::Internal(_) => "Internal",
        RenderError::Unsupported => "Unsupported",
        RenderError::NotActionable => "NotActionable",
        _ => "Other",
    }
}

/// ループバックの小さな HTTP サーバー。パスで本文を出し分け、`hang` なら応答しない。
struct Server {
    port: u16,
    accepted: Arc<AtomicUsize>,
    paths: Arc<Mutex<Vec<String>>>,
    stop: mpsc::Sender<()>,
    handle: Option<JoinHandle<()>>,
}

/// `/ws` のページ。ページ内から loopback の別ポートへ WebSocket を張り、失敗（error・close・例外）の
/// 印だけを要素の出現で示す。open の印は出さない（リスナーはハンドシェイクしないため判定に使えない）。
fn ws_page(ws_port: u16) -> String {
    format!(
        "<html><body><script>\
function mark(id){{var d=document.createElement('div');d.id=id;d.style.width='10px';d.style.height='10px';document.body.appendChild(d);}}\
try{{var w=new WebSocket('ws://127.0.0.1:{ws_port}/');\
w.onerror=function(){{mark('ws-error');}};\
w.onclose=function(){{mark('ws-closed');}};}}catch(e){{mark('ws-throw');}}\
</script></body></html>"
    )
}

impl Server {
    fn start(hang: bool) -> Self {
        Self::start_inner(hang, None)
    }

    /// `/ws` で WebSocket の接続先を `ws_port` にしたページを返す。
    fn start_with_ws_page(ws_port: u16) -> Self {
        Self::start_inner(false, Some(ws_page(ws_port)))
    }

    /// accept した接続の件数（プロキシ経由の到達を数える）。
    fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }

    /// 受けた要求のパス（読めなかった接続は空文字）。
    fn paths(&self) -> Vec<String> {
        self.paths.lock().expect("paths").clone()
    }

    /// 主フレームの文書の要求が届いていない（S-2）。届いてよいのは Servo 0.9.0 が `<link rel=icon>` の無い
    /// http(s) の文書で自ら取りに行く `/favicon.ico` だけ（servo/servo#49513。サブリソースは従来どおりホストが取得する）。
    fn assert_only_favicon(&self) {
        let paths = self.paths();
        assert!(paths.iter().all(|p| p == "/favicon.ico"), "{paths:?}");
    }

    fn start_inner(hang: bool, ws_body: Option<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        listener.set_nonblocking(true).expect("nonblocking");
        let (stop, stop_rx) = mpsc::channel::<()>();
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&accepted);
        let paths = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&paths);
        let handle = std::thread::spawn(move || {
            let mut held = Vec::new();
            while stop_rx.try_recv().is_err() {
                match listener.accept() {
                    Ok((mut conn, _)) => {
                        counter.fetch_add(1, Ordering::SeqCst);
                        let _ = conn.set_nonblocking(false);
                        if hang {
                            held.push(conn);
                            continue;
                        }
                        // 無送信の接続で read が無期限に塞がり停止通知を確認できなくなるのを防ぐ
                        let _ = conn.set_read_timeout(Some(Duration::from_millis(500)));
                        let mut buf = [0u8; 4096];
                        let n = conn.read(&mut buf).unwrap_or(0);
                        let head = String::from_utf8_lossy(buf.get(..n).unwrap_or(&[]));
                        let path = head.split_whitespace().nth(1).unwrap_or("");
                        seen.lock().expect("paths").push(path.to_owned());
                        let (status, body) = match (path, ws_body.as_deref()) {
                            ("/shot", _) => ("200 OK", SHOT_BODY),
                            ("/vis", _) => ("200 OK", VIS_BODY),
                            ("/box", _) => ("200 OK", BOX_BODY),
                            ("/ws", Some(b)) => ("200 OK", b),
                            _ => ("404 Not Found", "<html><body>nf</body></html>"),
                        };
                        let resp = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = conn.write_all(resp.as_bytes());
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
        });
        Self {
            port,
            accepted,
            paths,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// 接続を受けて数えるだけの loopback リスナー（WebSocket の到達検出用。ハンドシェイクはしない）。
struct CountingListener {
    port: u16,
    accepted: Arc<AtomicUsize>,
    stop: mpsc::Sender<()>,
    handle: Option<JoinHandle<()>>,
}

impl CountingListener {
    /// エフェメラル範囲の外のポートで待ち受ける（netns 内の中継が `:0` で取るポートと衝突させない）。
    fn start() -> Self {
        let listener = bind_non_ephemeral_loopback();
        let port = listener.local_addr().expect("addr").port();
        listener.set_nonblocking(true).expect("nonblocking");
        let (stop, stop_rx) = mpsc::channel::<()>();
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&accepted);
        let handle = std::thread::spawn(move || {
            while stop_rx.try_recv().is_err() {
                match listener.accept() {
                    Ok((conn, _)) => {
                        counter.fetch_add(1, Ordering::SeqCst);
                        drop(conn);
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
        });
        Self {
            port,
            accepted,
            stop,
            handle: Some(handle),
        }
    }

    fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }
}

impl Drop for CountingListener {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// 接続拒否になるループバックのポート番号を返す（`RENDER-3`・`RENDER-4`・`REPAIR-5`）。
/// `:0` で取って閉じる方式は再割り当てや自己接続で接続が成立しうるため、
/// エフェメラル範囲の外のポートを使う。
fn closed_port() -> u16 {
    let l = bind_non_ephemeral_loopback();
    l.local_addr().expect("addr").port()
}

/// OS が `:0` bind や送信元ポートに割り当てるエフェメラル範囲 `(下限, 上限)`（両端含む）。
/// Linux は sysctl を読み、読めない・解釈できない場合と他 OS は既定値（macOS・Windows は 49152 から）を使う。
fn ephemeral_port_range() -> (u32, u32) {
    #[cfg(target_os = "linux")]
    {
        if let Ok(text) = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range") {
            let mut it = text
                .split_whitespace()
                .filter_map(|v| v.parse::<u32>().ok());
            if let (Some(lo), Some(hi)) = (it.next(), it.next())
                && lo <= hi
                && hi <= 65535
            {
                return (lo, hi);
            }
        }
        (32768, 60999)
    }
    #[cfg(not(target_os = "linux"))]
    {
        (49152, 65535)
    }
}

/// 正本は `crates/fandhe-browser-mcp/tests/common/mod.rs`。servo-host（別 workspace）と
/// render の real_host.rs にコピーを置くため、変更時は 3 つを同期する。
///
/// エフェメラル範囲の外から loopback の空きポートを 1 つ bind して返す。
///
/// `:0` で取ったポートを閉じて「接続拒否」を再現する方式では、閉じた直後に同じプロセス内の
/// 別テストの `:0` bind へ同じポートが再割り当てされ、接続が成立して `HostError::Io` になる
/// ことがある。`:0` はエフェメラル範囲からしか割り当てないため、範囲外のポートを使えば
/// 再割り当てが起きない。候補が尽きた場合はテストを黙って通さず panic する（fail-closed）。
fn bind_non_ephemeral_loopback() -> TcpListener {
    static CURSOR: AtomicU32 = AtomicU32::new(0);
    let (lo, hi) = ephemeral_port_range();
    // 下限側（20000 以上）を優先し、空きが無ければ上限より上を使う。
    let (start, end) = if lo > 20000 {
        (20000u32, lo - 1)
    } else if hi < 65535 {
        (hi + 1, 65535)
    } else {
        panic!("no non-ephemeral port range available (ephemeral {lo}-{hi})");
    };
    let span = end - start + 1;
    // プロセス間の衝突を減らすため、初回は PID 由来のオフセットから始める。
    let _ = CURSOR.compare_exchange(
        0,
        std::process::id() % span + 1,
        Ordering::SeqCst,
        Ordering::SeqCst,
    );
    for _ in 0..span.min(1000) {
        let n = CURSOR.fetch_add(1, Ordering::SeqCst);
        let port = start + n % span;
        match TcpListener::bind(("127.0.0.1", port as u16)) {
            Ok(l) => return l,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::AddrInUse
                        | std::io::ErrorKind::PermissionDenied
                        | std::io::ErrorKind::AddrNotAvailable
                ) => {}
            Err(e) => panic!("bind 127.0.0.1:{port}: {e}"),
        }
    }
    panic!("no free non-ephemeral port in {start}-{end}");
}

fn be32(data: &[u8], at: usize) -> u32 {
    let b: [u8; 4] = data
        .get(at..at + 4)
        .expect("png header")
        .try_into()
        .expect("4 bytes");
    u32::from_be_bytes(b)
}

/// テスト用の最小 DEFLATE 伸長（RFC 1951。puff 方式）。依存を増やさず PNG の画素を検証するために置く。
struct Bits<'a> {
    d: &'a [u8],
    pos: usize,
    bit: u32,
}

impl Bits<'_> {
    fn one(&mut self) -> u32 {
        let byte = *self.d.get(self.pos).expect("deflate eof");
        let v = (u32::from(byte) >> self.bit) & 1;
        self.bit += 1;
        if self.bit == 8 {
            self.bit = 0;
            self.pos += 1;
        }
        v
    }
    fn bits(&mut self, n: u32) -> u32 {
        (0..n).fold(0, |acc, i| acc | (self.one() << i))
    }
}

/// 正準 Huffman 表（長さ別の個数とシンボル列）。
struct Huff {
    count: [u16; 16],
    symbol: Vec<u16>,
}

impl Huff {
    fn new(lengths: &[u8]) -> Self {
        let mut count = [0u16; 16];
        for &l in lengths {
            count[usize::from(l)] += 1;
        }
        let mut offs = [0u16; 16];
        for i in 1..15 {
            offs[i + 1] = offs[i] + count[i];
        }
        let mut symbol = vec![0u16; lengths.len()];
        for (s, &l) in lengths.iter().enumerate() {
            if l != 0 {
                symbol[usize::from(offs[usize::from(l)])] = u16::try_from(s).expect("sym");
                offs[usize::from(l)] += 1;
            }
        }
        Self { count, symbol }
    }
    fn decode(&self, b: &mut Bits) -> usize {
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for len in 1..16 {
            code |= i32::try_from(b.one()).expect("bit");
            let c = i32::from(self.count[len]);
            if code - c < first {
                return usize::from(
                    self.symbol[usize::try_from(index + (code - first)).expect("idx")],
                );
            }
            index += c;
            first = (first + c) << 1;
            code <<= 1;
        }
        panic!("bad huffman code");
    }
}

fn inflate(data: &[u8]) -> Vec<u8> {
    const LBASE: [u16; 29] = [
        3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
        131, 163, 195, 227, 258,
    ];
    const LEXT: [u8; 29] = [
        0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
    ];
    const DBASE: [u16; 30] = [
        1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
        2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
    ];
    const DEXT: [u8; 30] = [
        0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12,
        13, 13,
    ];
    let mut b = Bits {
        d: data,
        pos: 0,
        bit: 0,
    };
    let mut out: Vec<u8> = Vec::new();
    loop {
        let last = b.one();
        match b.bits(2) {
            0 => {
                if b.bit != 0 {
                    b.bit = 0;
                    b.pos += 1;
                }
                let len = usize::from(data[b.pos]) | (usize::from(data[b.pos + 1]) << 8);
                out.extend_from_slice(&data[b.pos + 4..b.pos + 4 + len]);
                b.pos += 4 + len;
            }
            t @ (1 | 2) => {
                let (lit, dist) = if t == 1 {
                    let mut l = [8u8; 288];
                    l[144..256].fill(9);
                    l[256..280].fill(7);
                    (Huff::new(&l), Huff::new(&[5u8; 30]))
                } else {
                    let nlen = usize::try_from(b.bits(5)).expect("n") + 257;
                    let ndist = usize::try_from(b.bits(5)).expect("n") + 1;
                    let ncode = usize::try_from(b.bits(4)).expect("n") + 4;
                    const ORDER: [usize; 19] = [
                        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
                    ];
                    let mut cl = [0u8; 19];
                    for &o in ORDER.iter().take(ncode) {
                        cl[o] = u8::try_from(b.bits(3)).expect("len");
                    }
                    let clh = Huff::new(&cl);
                    let mut lens = vec![0u8; nlen + ndist];
                    let mut i = 0;
                    while i < nlen + ndist {
                        let sym = clh.decode(&mut b);
                        if sym < 16 {
                            lens[i] = u8::try_from(sym).expect("len");
                            i += 1;
                        } else {
                            let (v, rep) = match sym {
                                16 => (lens[i - 1], 3 + b.bits(2)),
                                17 => (0, 3 + b.bits(3)),
                                _ => (0, 11 + b.bits(7)),
                            };
                            for _ in 0..rep {
                                lens[i] = v;
                                i += 1;
                            }
                        }
                    }
                    (Huff::new(&lens[..nlen]), Huff::new(&lens[nlen..]))
                };
                loop {
                    let sym = lit.decode(&mut b);
                    if sym < 256 {
                        out.push(u8::try_from(sym).expect("lit"));
                    } else if sym == 256 {
                        break;
                    } else {
                        let s = sym - 257;
                        let len = usize::from(LBASE[s])
                            + usize::try_from(b.bits(u32::from(LEXT[s]))).expect("e");
                        let ds = dist.decode(&mut b);
                        let d = usize::from(DBASE[ds])
                            + usize::try_from(b.bits(u32::from(DEXT[ds]))).expect("e");
                        for _ in 0..len {
                            out.push(out[out.len() - d]);
                        }
                    }
                }
            }
            _ => panic!("bad deflate block"),
        }
        if last == 1 {
            return out;
        }
    }
}

/// 8bit RGBA・非インターレースの PNG を復号して (x, y) の画素を返す。
fn png_pixel(png: &[u8], x: usize, y: usize) -> [u8; 4] {
    let (w, img) = png_rgba(png);
    let o = (y * w + x) * 4;
    [img[o], img[o + 1], img[o + 2], img[o + 3]]
}

/// 8bit RGBA・非インターレースの PNG を復号して、幅と画素の並びを返す。IDAT を連結して zlib を剥がし、
/// 行フィルタ（None/Sub/Up/Average/Paeth）を戻す。
fn png_rgba(png: &[u8]) -> (usize, Vec<u8>) {
    assert_eq!(
        png.get(24..29),
        Some(&[8u8, 6, 0, 0, 0][..]),
        "RGBA8 non-interlaced"
    );
    let (w, h) = (be32(png, 16) as usize, be32(png, 20) as usize);
    let mut idat = Vec::new();
    let mut at = 8;
    while at + 8 <= png.len() {
        let len = be32(png, at) as usize;
        if png.get(at + 4..at + 8) == Some(&b"IDAT"[..]) {
            idat.extend_from_slice(&png[at + 8..at + 8 + len]);
        }
        at += 12 + len;
    }
    let raw = inflate(&idat[2..]);
    let stride = w * 4;
    assert_eq!(raw.len(), (stride + 1) * h);
    let mut img = vec![0u8; stride * h];
    for r in 0..h {
        let f = raw[r * (stride + 1)];
        for i in 0..stride {
            let cur = raw[r * (stride + 1) + 1 + i];
            let a = if i >= 4 { img[r * stride + i - 4] } else { 0 };
            let b = if r > 0 { img[(r - 1) * stride + i] } else { 0 };
            let c = if r > 0 && i >= 4 {
                img[(r - 1) * stride + i - 4]
            } else {
                0
            };
            let pred = match f {
                0 => 0,
                1 => a,
                2 => b,
                3 => u8::try_from((u16::from(a) + u16::from(b)) / 2).expect("avg"),
                4 => {
                    let p = i32::from(a) + i32::from(b) - i32::from(c);
                    let (pa, pb, pc) = (
                        (p - i32::from(a)).abs(),
                        (p - i32::from(b)).abs(),
                        (p - i32::from(c)).abs(),
                    );
                    if pa <= pb && pa <= pc {
                        a
                    } else if pb <= pc {
                        b
                    } else {
                        c
                    }
                }
                _ => panic!("bad filter"),
            };
            img[r * stride + i] = cur.wrapping_add(pred);
        }
    }
    (w, img)
}

/// RENDER-3: load・screenshot・visibility・bounding_box が実ホストで具体値どおりに返る。
#[test]
fn render3_real_host_roundtrip() {
    let srv = Server::start(false);
    let concrete = renderer(HostTimeouts::default(), true, Some(20_000));
    let r: &dyn Renderer = &concrete;

    let shot_url = srv.url("/shot");
    let loaded = r.load(&PageRef::new(shot_url.as_str())).expect("load");
    assert_eq!(loaded.final_url(), shot_url);

    let shot = r
        .capture_screenshot(&ScreenshotOptions::new())
        .expect("screenshot");
    assert_eq!(shot.format, ImageFormat::Png);
    assert_eq!((shot.width, shot.height), (1280, 800));
    assert_eq!(
        shot.data.get(..8),
        Some(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a][..])
    );
    assert_eq!(shot.data.get(12..16), Some(&b"IHDR"[..]));
    assert_eq!((be32(&shot.data, 16), be32(&shot.data, 20)), (1280, 800));
    // 描画内容: 上部は赤（#f00）、下部は青（#00f）。白紙や前ページの画像を返す回帰を検出する。
    // ソフトウェアレンダラは厳密な色値を保証しないため、ホスト側テストと同じ許容帯で判定する。
    let top = png_pixel(&shot.data, 640, 100);
    let bottom = png_pixel(&shot.data, 640, 700);
    assert!(top[0] > 200 && top[1] < 60 && top[2] < 60, "top {top:?}");
    assert!(
        bottom[2] > 200 && bottom[0] < 60 && bottom[1] < 60,
        "bottom {bottom:?}"
    );

    // 全ページ（RENDER-9・TASK-134）: 文書の高さ（800px）がビューポートと同じなので同じ大きさで撮れる。
    // 伸ばして撮る経路はホスト側の `render9_full_page_extends_height_and_restores` が見る。
    let full = r
        .capture_screenshot(&ScreenshotOptions::new().with_full_page(true))
        .expect("full_page");
    assert_eq!((full.width, full.height), (1280, 800));

    r.load(&PageRef::new(srv.url("/vis"))).expect("load vis");
    for (s, expected) in [
        ("#shown", true),
        ("#none", false),
        ("#vh", false),
        ("#off", false),
        ("div[data-k=\"x'y\"]", true),
    ] {
        let v = r.element_visibility(&sel(s)).expect(s);
        assert_eq!(v.visible, expected, "{s}");
    }
    let e = r.element_visibility(&sel("#missing")).expect_err("missing");
    assert_eq!(variant(&e), "ElementNotFound");

    r.load(&PageRef::new(srv.url("/box"))).expect("load box");
    for (s, exp) in [
        ("#abs", (10.0, 20.0, 30.0, 40.0)),
        ("#frac", (5.5, 7.25, 12.5, 3.75)),
        ("#off", (0.0, -1000.0, 50.0, 50.0)),
        ("#none", (0.0, 0.0, 0.0, 0.0)),
    ] {
        let b = r.bounding_box(&sel(s)).expect(s);
        assert_eq!((b.x, b.y, b.width, b.height), exp, "{s}");
    }
    // 要素の撮影（RENDER-9・TASK-134）: HostRenderer から境界ボックスの大きさで撮れ、誤りを分けて返す。
    // 切り出しの画素・下へはみ出す要素はホスト側の `render9_element_screenshot_clips_and_restores` が見る。
    let element = |s: &str| ScreenshotOptions::new().with_selector(s);
    let shot = r.capture_screenshot(&element("#abs")).expect("element");
    assert_eq!((shot.width, shot.height), (30, 40));
    for (s, expected) in [("#missing", "ElementNotFound"), ("#none", "NotActionable")] {
        let e = r.capture_screenshot(&element(s)).expect_err(s);
        assert_eq!(variant(&e), expected, "{s}");
    }

    // 接続拒否の load は失敗し、その後は前のページを返さない。
    let dead = format!("http://127.0.0.1:{}/", closed_port());
    assert!(r.load(&PageRef::new(dead)).is_err());
    let e = r
        .capture_screenshot(&ScreenshotOptions::new())
        .expect_err("after failed load");
    assert_eq!(variant(&e), "PageNotLoaded");
}

/// 写しの撮影用の静的ページ（TASK-135）。SVG（`viewBox` の大文字・`xmlns:xlink`・`xlink:href` の修飾名）・`noscript`・
/// `template`・`script` を含む。スクリプトが走れば背景が緑になる。
const FROZEN_BODY: &str = "<!doctype html><html lang=\"ja\"><head><meta charset=\"utf-8\"><title>frozen</title>\
<style>body{margin:0}</style></head><body>\
<div id=\"top\" style=\"height:400px;background:#f00\"></div>\
<svg xmlns=\"http://www.w3.org/2000/svg\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" viewBox=\"0 0 10 10\" width=\"10\" height=\"10\">\
<defs><rect id=\"r\" width=\"10\" height=\"10\"/></defs><use xlink:href=\"#r\" fill=\"#00f\"/></svg>\
<noscript><p>no script</p></noscript><template><p>tpl</p></template>\
<script>document.getElementById('top').style.background='#0f0'</script>\
</body></html>";

/// `CDP-8`・TASK-135: core の木 A（`frozen::check_copy`）が、実 Servo の `inspect_dom` が写しから作る DOM と
/// 同じ形になり、比較を通って撮れる。木 A の形（属性の修飾名・名前空間・`noscript` の中身）がホストとずれると、どの撮影も
/// `NotCapturable` になり CI では気づけないため、ここで固める。画素は写しのまま（スクリプトが走っていない赤）で、
/// 主フレームの文書の要求はサーバーへ届かない（差し替え）。
#[test]
fn cdp8_real_host_frozen_capture_matches_tree_a() {
    let srv = Server::start(false);
    let concrete = renderer(HostTimeouts::default(), true, Some(20_000));
    let r: &dyn Renderer = &concrete;
    let capture = FrozenCapture::new(srv.url("/frozen"), FROZEN_BODY, FrozenArea::Viewport);
    let mut checked = 0;
    let shot = r
        .capture_frozen_screenshot(&capture, &mut |dom| {
            checked += 1;
            fandhe_browser_core::frozen::check_copy(FROZEN_BODY, dom)
        })
        .expect("frozen capture");
    assert_eq!(checked, 1);
    assert_eq!(shot.format, ImageFormat::Png);
    assert_eq!((shot.width, shot.height), (1280, 800));
    let top = png_pixel(&shot.data, 640, 100);
    assert!(top[0] > 200 && top[1] < 60 && top[2] < 60, "top {top:?}");

    // 範囲の撮影は、その大きさで切り出す（#1790）。赤の帯（高さ 400）の下端をまたぐ範囲で、位置も確かめる。
    let area = FrozenArea::Clip {
        x: 600,
        y: 390,
        width: 80,
        height: 30,
    };
    let capture = FrozenCapture::new(srv.url("/frozen"), FROZEN_BODY, area);
    let shot = r
        .capture_frozen_screenshot(&capture, &mut |dom| {
            fandhe_browser_core::frozen::check_copy(FROZEN_BODY, dom)
        })
        .expect("frozen clip");
    assert_eq!((shot.width, shot.height), (80, 30));
    assert_eq!(png_pixel(&shot.data, 40, 5), top);
    assert_ne!(png_pixel(&shot.data, 40, 20), top);
    srv.assert_only_favicon();
}

/// 値の入った伏せる欄（赤い文字）と、ふつうの `input`（緑）・`textarea`（青）のページ。スクリプトが走れば伏せる欄の値が戻る。
/// 最後の選択済みの checkbox（伏せる・ふつう）は画面の外（画素は見ず、ホストの DOM の `checked` だけを見る）。
const BLANK_BODY: &str = "<!doctype html><html lang=\"ja\"><head><meta charset=\"utf-8\"><title>blank</title>\
<style>body{margin:0}input,textarea{display:block;width:1200px;height:160px;font:120px monospace;border:0;padding:0;\
background:#fff;resize:none;overflow:hidden}.s{color:#f00}.p{color:#0f0}.t{color:#00f}</style></head><body>\
<input class=\"s\" autocomplete=\"one-time-code\" value=\"WWWW\">\
<textarea class=\"s\" autocomplete=\"cc-number\">WWWW</textarea>\
<input class=\"s\" type=\"password\" value=\"WWWW\">\
<input class=\"p\" name=\"q\" value=\"WWWW\">\
<textarea class=\"t\">WWWW</textarea>\
<input type=\"checkbox\" autocomplete=\"cc-type\" checked><input type=\"checkbox\" name=\"c\" checked>\
<script>for(const e of document.querySelectorAll('.s'))e.value='WWWW'</script>\
</body></html>";

/// `RENDER-9`・`AISNAP-19`・`CDP-8`・TASK-134・MS-12・#1963: core が伏せる欄の値を空にした写し（`frozen::blank_copy`）を
/// 実 Servo で描くと、その欄の値の画素（赤）が出ない。ふつうの欄の値（緑・青）は描かれるため、文字が描ける環境で見ている。
/// 写しではスクリプトが走らないため、値を戻すスクリプトがあっても空のまま。ホストの DOM も空にした後の木（伏せる欄に
/// `value`・`checked` が無い）。
#[test]
fn render9_real_host_frozen_copy_blanks_sensitive_values() {
    let srv = Server::start(false);
    let concrete = renderer(HostTimeouts::default(), true, Some(20_000));
    let r: &dyn Renderer = &concrete;
    let html = fandhe_browser_core::frozen::blank_copy(BLANK_BODY)
        .expect("blank")
        .into_html();
    let capture = FrozenCapture::new(srv.url("/blank"), html, FrozenArea::Viewport);
    let mut fields = Vec::new();
    let shot = r
        .capture_frozen_screenshot(&capture, &mut |dom| {
            fields = dom
                .elements
                .iter()
                .filter(|e| matches!(e.local_name.as_str(), "input" | "textarea"))
                .map(|e| ["value", "checked"].map(|a| e.attrs.iter().any(|(n, _)| n == a)))
                .collect();
            Ok(())
        })
        .expect("frozen capture");
    let none = [false, false];
    assert_eq!(
        fields,
        [none, none, none, [true, false], none, none, [false, true]]
    );
    assert_eq!((shot.width, shot.height), (1280, 800));
    let (_, img) = png_rgba(&shot.data);
    let count =
        |want: fn(&[u8; 4]) -> bool| img.as_chunks::<4>().0.iter().filter(|p| want(p)).count();
    let red = count(|p| p[0] > 150 && p[1] < 100 && p[2] < 100);
    let green = count(|p| p[1] > 150 && p[0] < 100 && p[2] < 100);
    let blue = count(|p| p[2] > 150 && p[0] < 100 && p[1] < 100);
    assert_eq!(red, 0);
    assert!(green > 1000 && blue > 1000, "green {green} blue {blue}");
    srv.assert_only_favicon();
}

/// 画面の大きさで位置と大きさが変わる赤い要素（最後の要素）だけのページ。
const SIZED_BODY: &str = "<!doctype html><html lang=\"ja\"><head><meta charset=\"utf-8\"><title>sized</title>\
<style>body{margin:0}div{position:absolute;left:25%;top:25vh;width:50%;height:50vh;background:#f00}</style></head>\
<body><div></div></body></html>";

/// `SEC-2`・`CDP-8`・#1790: CDP が受ける大きさのそれぞれで、写しの実測の矩形と撮影画像が一致する（実測値を返してよい条件。
/// `docs/decisions/2026-12-03-element-rect-exception.md`）。画像の大きさと、矩形の四隅の内側・外側の画素で確かめる。
#[test]
fn sec2_real_host_measured_rect_matches_screenshot() {
    let srv = Server::start(false);
    let concrete = renderer(HostTimeouts::default(), true, Some(20_000));
    let r: &dyn Renderer = &concrete;
    let mut check = |dom: &_| fandhe_browser_core::frozen::check_copy(SIZED_BODY, dom);
    for ((width, height), (x, y, w, h)) in [
        ((1280, 720), (320, 180, 640, 360)),
        ((800, 600), (200, 150, 400, 300)),
    ] {
        r.set_viewport(width, height).expect("viewport");
        let capture = |area| {
            FrozenCapture::new(srv.url("/sized"), SIZED_BODY, area)
                .with_viewport(Some((width, height)))
        };
        let layout = r
            .measure_frozen(&capture(FrozenArea::Viewport), &mut check)
            .expect("measure");
        let rect = layout.rect(layout.elements().len() - 1).expect("rect");
        let expected = [x, y, w, h].map(f64::from);
        assert_eq!([rect.x, rect.y, rect.width, rect.height], expected);

        let shot = r
            .capture_frozen_screenshot(&capture(FrozenArea::Viewport), &mut check)
            .expect("viewport");
        assert_eq!((shot.width, shot.height), (width, height));
        let pixel = |x: u32, y: u32| png_pixel(&shot.data, x as usize, y as usize);
        let (right, bottom) = (x + w, y + h);
        for (inner, outer) in [
            ((x, y), (x - 1, y - 1)),
            ((right - 1, y), (right, y - 1)),
            ((x, bottom - 1), (x - 1, bottom)),
            ((right - 1, bottom - 1), (right, bottom)),
        ] {
            assert_eq!(pixel(inner.0, inner.1), [255, 0, 0, 255], "{inner:?}");
            assert_eq!(pixel(outer.0, outer.1), [255; 4], "{outer:?}");
        }

        let area = FrozenArea::Clip {
            x,
            y,
            width: w,
            height: h,
        };
        let shot = r
            .capture_frozen_screenshot(&capture(area), &mut check)
            .expect("clip");
        assert_eq!((shot.width, shot.height), (w, h));
    }
}

/// 画面の外に赤い要素（最後の要素。上端 2000・高さ 50）がある長いページ。
const LONG_BODY: &str = "<!doctype html><html lang=\"ja\"><head><meta charset=\"utf-8\"><title>long</title>\
<style>body{margin:0;height:3000px}div{position:absolute;left:20px;top:2000px;width:100px;height:50px;background:#f00}</style></head>\
<body><div></div></body></html>";

/// `SEC-2`・`CDP-8`・#1874: CDP が受ける大きさのそれぞれで、写しを動かした後の矩形が返り、同じ位置で撮った画像の
/// その範囲だけが要素の画素になる。
#[test]
fn sec2_real_host_scrolled_rect_matches_screenshot() {
    let srv = Server::start(false);
    let concrete = renderer(HostTimeouts::default(), true, Some(20_000));
    let r: &dyn Renderer = &concrete;
    let mut check = |dom: &_| fandhe_browser_core::frozen::check_copy(LONG_BODY, dom);
    for (width, height) in [(1280, 720), (800, 600)] {
        r.set_viewport(width, height).expect("viewport");
        let capture = FrozenCapture::new(srv.url("/long"), LONG_BODY, FrozenArea::Viewport)
            .with_viewport(Some((width, height)))
            .with_scroll([0, 1900]);
        let layout = r.measure_frozen(&capture, &mut check).expect("measure");
        let rect = layout.rect(layout.elements().len() - 1).expect("rect");
        let expected = [20.0, 100.0, 100.0, 50.0];
        assert_eq!([rect.x, rect.y, rect.width, rect.height], expected);

        let shot = r
            .capture_frozen_screenshot(&capture, &mut check)
            .expect("shot");
        assert_eq!((shot.width, shot.height), (width, height));
        for ((x, y), color) in [
            ((20, 100), [255, 0, 0, 255]),
            ((119, 149), [255, 0, 0, 255]),
            ((19, 99), [255; 4]),
            ((120, 150), [255; 4]),
        ] {
            assert_eq!(png_pixel(&shot.data, x, y), color, "{x},{y}");
        }
        // 動かせる範囲の外では撮らない。
        let beyond = capture.with_scroll([0, 2900]);
        let shot = r.capture_frozen_screenshot(&beyond, &mut check);
        assert!(matches!(shot, Err(RenderError::Stale)));
    }
}

/// `PROF-7`・TASK-116・#1811: 撮影はブラウザコンテキストごとに分かれる。同じコンテキストの続けての撮影だけが、前の撮影の
/// Cookie とキャッシュを使う。
#[test]
fn prof7_real_host_captures_are_separate_per_context() {
    let srv = context_server::ContextServer::start();
    let concrete = renderer(HostTimeouts::default(), true, Some(20_000));
    let r: &dyn Renderer = &concrete;
    for (context, reused) in [
        (Some("b"), false),
        (Some("a"), false),
        (Some("a"), true),
        (Some("b"), false),
        (None, false),
        (None, true),
        (Some("a"), false),
        (Some("c"), false),
    ] {
        let capture = FrozenCapture::new(srv.url(), context_server::PAGE, FrozenArea::Viewport)
            .with_context(context.map(str::to_owned));
        r.capture_frozen_screenshot(&capture, &mut |dom| {
            fandhe_browser_core::frozen::check_copy(context_server::PAGE, dom)
        })
        .unwrap_or_else(|e| panic!("{context:?}: {e:?}"));
        srv.assert_requests(reused);
    }
}

/// 切り替えを伴う回（2 回目以降）のいちばん速い回が 3 秒未満か（`CDP-8`・#1869）。1 回目は切り替えを伴わないので外す。
/// 混んだランナーの揺れで落ちないよう、最速の回で判定する。切り替えの回が無ければ偽。
fn switches_in_time(times: &[Duration]) -> bool {
    times
        .get(1..)
        .and_then(|switched| switched.iter().min())
        .is_some_and(|t| *t < Duration::from_secs(3))
}

/// `CDP-8`・#1869: 1 回目だけ速くても、切り替えを伴う回がどれも 3 秒以上なら落とす。
#[test]
fn cdp8_switch_time_ignores_first_run() {
    let ms = |v: &[u64]| {
        v.iter()
            .map(|&m| Duration::from_millis(m))
            .collect::<Vec<_>>()
    };
    assert!(!switches_in_time(&ms(&[300, 3000, 3000, 3100, 3000, 4000])));
    assert!(switches_in_time(&ms(&[5000, 3000, 2999, 3100, 3000, 4000])));
    assert!(!switches_in_time(&ms(&[300])));
    assert!(!switches_in_time(&[]));
}

/// `CDP-8`・`PROF-7`・#1811: 2 つのコンテキストを交互に測っても、ページ内の API が測定を待つ 3 秒に収まる。
#[test]
fn cdp8_real_host_measures_alternating_contexts_in_time() {
    let concrete = renderer(HostTimeouts::default(), true, Some(20_000));
    let r: &dyn Renderer = &concrete;
    let mut check = |dom: &_| fandhe_browser_core::frozen::check_copy(SIZED_BODY, dom);
    let times: Vec<Duration> = ["a", "b", "a", "b", "a", "b"]
        .into_iter()
        .map(|context| {
            let capture =
                FrozenCapture::new("http://127.0.0.1:9/", SIZED_BODY, FrozenArea::Viewport)
                    .with_viewport(Some((1280, 800)))
                    .with_context(Some(context.to_owned()));
            let start = Instant::now();
            r.measure_frozen(&capture, &mut check).expect("measure");
            start.elapsed()
        })
        .collect();
    // 通ったときも CI のログに残す（`println!` は libtest が隠す）。
    let _ = writeln!(std::io::stdout(), "CONTEXT-SWITCH-TIMES {times:?}");
    assert!(switches_in_time(&times), "{times:?}");
}

/// `PROF-7`・`RENDER-3`・#1811: bwrap で隔離しても、コンテキストを変えると、前のホストが終わってから次のホストが要求を出す。
/// 隔離できない環境では確かめられない。`ci.yml` では失敗にし、公開後のスモーク（`release.yml`）では飛ばす。
#[cfg(target_os = "linux")]
#[test]
fn prof7_real_host_isolated_host_exits_before_next_context() {
    if let Err(e) = fandhe_browser_render::host_process::probe_system() {
        assert_ne!(std::env::var("GITHUB_WORKFLOW").as_deref(), Ok("CI"), "{e}");
        let _ = writeln!(std::io::stdout(), "skipped: no egress isolation ({e})");
        return;
    }
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let previous = Arc::new(AtomicU32::new(0));
    let pid = Arc::clone(&previous);
    let (requests, seen) = mpsc::channel();
    std::thread::spawn(move || {
        for mut conn in listener.incoming().flatten() {
            let pid = pid.load(Ordering::SeqCst);
            let alive = std::path::Path::new(&format!("/proc/{pid}")).exists();
            // 何も送らない接続で、次の要求を待たせない。
            let _ = conn.set_read_timeout(Some(Duration::from_millis(500)));
            let mut buf = [0u8; 4096];
            let n = conn.read(&mut buf).unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]).into_owned();
            let path = head.split_whitespace().nth(1).unwrap_or("").to_owned();
            let _ = requests.send((path, alive));
            let _ = conn.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
            );
        }
    });
    let mut p = required_host(true);
    // 1 回目は前のホストが無い（`/proc/0` は無い）。
    for path in ["/a", "/b", "/c"] {
        p.set_context(Some(path.to_owned()));
        let params =
            LoadParams::new(&format!("http://{addr}{path}"), Some(20_000)).expect("params");
        p.load(&params, 1).expect("load");
        let alive = seen.try_iter().find(|(p, _)| p == path);
        assert_eq!(alive, Some((path.to_owned(), false)));
        let wrapper = p.pid().expect("wrapper pid");
        let host = walk_wrapped_proc_tree_live(wrapper)
            .expect("proc tree")
            .host;
        previous.store(host.expect("host pid"), Ordering::SeqCst);
    }
}

/// RENDER-4: 応答しないサーバーへの load は Timeout で失敗し、同じホストで回復できる。
///
/// load の timeout は load ごとにホストへ送られる。cold な CI で初期化・初回フレームが 1 秒を
/// 超えても落ちないよう、ウォームアップと回復の load は 20 秒、ハング検証の load だけ 1 秒にする
/// ため、load ごとに timeout を指定できる HostProcess 層を使う。
#[test]
fn render4_real_host_load_timeout() {
    let hang = Server::start(true);
    let ok = Server::start(false);
    let timeouts = HostTimeouts::default()
        .with_load_default(Duration::from_secs(2))
        .with_load_max(Duration::from_secs(25));
    let mut p = HostProcess::new(host_config(timeouts));

    // ウォームアップ（Servo の初期化を長い timeout で済ませる）。
    let warm = ok.url("/warm");
    p.load(&LoadParams::new(&warm, Some(20_000)).expect("params"), 1)
        .expect("warmup");

    let started = Instant::now();
    let hang_url = hang.url("/");
    let e = p
        .load(&LoadParams::new(&hang_url, Some(1_000)).expect("params"), 2)
        .expect_err("hang must fail");
    assert!(
        matches!(&e, HostProcessError::Timeout(_))
            || matches!(&e, HostProcessError::Host(h) if h.kind() == HostErrorKind::Timeout),
        "{e:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(15));

    let url = ok.url("/shot");
    let loaded = p
        .load(&LoadParams::new(&url, Some(20_000)).expect("params"), 3)
        .expect("recover");
    assert_eq!(loaded.final_url(), url);
}

/// RENDER-3・SEC-2: 許可外 URL はクライアントが拒否し（ホスト起動前）、通常利用は壊れない。
#[test]
fn render3_real_host_rejects_disallowed_urls_client_side() {
    let srv = Server::start(false);
    let r = renderer(HostTimeouts::default(), true, Some(20_000));
    let userinfo = format!("http://user:pw@127.0.0.1:{}/", srv.port);
    for (url, expected) in [
        ("file:///etc/passwd", "Internal"),
        ("data:text/html,x", "Internal"),
        ("javascript:alert(1)", "Internal"),
        (userinfo.as_str(), "Internal"),
        ("about:blank", "PageNotLoaded"),
    ] {
        let e = r.load(&PageRef::new(url)).expect_err(url);
        assert_eq!(variant(&e), expected, "{url}");
        if let Some(d) = e.internal_detail() {
            assert!(!d.contains("passwd") && !d.contains("127.0.0.1"), "{d}");
        }
    }
    let url = srv.url("/shot");
    let loaded = r.load(&PageRef::new(url.as_str())).expect("load");
    assert_eq!(loaded.final_url(), url);

    // ループバックは既定（allow=false）で拒否される。
    let deny = renderer(HostTimeouts::default(), false, Some(20_000));
    let e = deny.load(&PageRef::new(url)).expect_err("loopback denied");
    assert_eq!(variant(&e), "Internal");
}

/// RENDER-3: HostProcess 層。hello の capabilities と、`status` を作り出さないこと（REPAIR-3）。
#[test]
fn render3_real_host_process_layer() {
    let srv = Server::start(false);
    let mut p = HostProcess::new(host_config(HostTimeouts::default()));
    let url = srv.url("/shot");
    let res = p
        .load(&LoadParams::new(&url, Some(20_000)).expect("params"), 1)
        .expect("load");
    assert_eq!(res.final_url(), url);
    assert_eq!(res.status(), None);

    let hello = p.hello().expect("hello");
    let mut caps = hello.capabilities.clone();
    caps.sort();
    assert_eq!(
        caps,
        [
            "bounding_box",
            "inspect_dom",
            "load",
            "load_frozen",
            "measure_frozen",
            "measure_frozen.scroll",
            "screenshot",
            "screenshot.clip",
            "screenshot.element",
            "screenshot.full_page",
            "screenshot.page_clip",
            "screenshot.scroll",
            "set_viewport",
            "shutdown",
            "visibility"
        ]
    );

    let workdir = p.workdir_path().expect("workdir");
    assert!(workdir.exists());
    p.shutdown();
    assert!(!workdir.exists(), "workdir must be removed after shutdown");
}

/// 隔離できない起動（unix）でも、ホストの通信が本体側のプロキシを経由すること（RENDER-3・SEC-2）。
/// Windows はプロキシが無く隔離なしの起動を拒否するため対象外。
///
/// 経由の確認は、`allow_private_network_access` だけを変えた 2 回で比べる（許可の設定は 1 つで、
/// 主フレームだけ許して子だけ拒否する構成はできない）。許可あり: iframe の赤が撮影に写り、サブ用
/// サーバーにも届く（対照）。許可なし: 主フレームごとプロキシに拒否され、どちらのサーバーにも
/// 届かない。直接接続なら許可なしでも読み込めてサブ用サーバーに届くため、本テストは失敗する。
/// サブリソース単体の遮断は検証しない（主フレームも同じプロキシを通るため区別できない）。
/// 外部ネットワークには出ない。
#[cfg(unix)]
#[test]
fn render3_unisolated_launch_routes_through_proxy() {
    let sub = Server::start(false);
    let page_html = format!(
        "<html><body style=\"margin:0\">\
<iframe src=\"{u}\" style=\"border:0;width:600px;height:400px\"></iframe>\
<img src=\"{u}\" width=\"10\" height=\"10\"></body></html>",
        u = sub.url("/shot")
    );
    // `/ws` は本文付きサーバーが返す唯一のパス（名前は WebSocket 用だが中身は任意の HTML）。
    let main = Server::start_inner(false, Some(page_html));
    let url = main.url("/ws");

    // 拒否側。許可なしでは主フレームもプロキシに拒否され、サブ用サーバーへは何も届かない。
    // 拒否は読み込み失敗または時間切れで返るため、待ちを短くする（対照側は別設定で十分な時間を取る）。
    let mut denied = HostProcess::new(
        host_config(HostTimeouts::default()).with_allow_private_network_access(false),
    );
    let e = denied
        .load(&LoadParams::new(&url, Some(5_000)).expect("params"), 1)
        .expect_err("internal address must be denied");
    assert!(
        matches!(&e, HostProcessError::Host(_) | HostProcessError::Timeout(_)),
        "unexpected error kind: {e:?}"
    );
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(main.accepted(), 0, "main frame reached the server");
    assert_eq!(sub.accepted(), 0, "subresource reached the server");
    denied.shutdown();

    // 対照: 許可だけを変えると iframe が読めて赤が写り、サブ用サーバーに届く。
    let allowed = renderer(HostTimeouts::default(), true, Some(20_000));
    let r: &dyn Renderer = &allowed;
    r.load(&PageRef::new(url.as_str())).expect("control load");
    let shot = r
        .capture_screenshot(&ScreenshotOptions::new())
        .expect("control screenshot");
    let px = png_pixel(&shot.data, 100, 100);
    assert!(
        px[0] > 200 && px[1] < 60 && px[2] < 60,
        "control pixel {px:?}"
    );
    assert!(sub.accepted() >= 1, "control: subresource not requested");
}

/// 一覧に `http://localhost:<port>` だけを渡し、内部アドレスは許さない `HostRenderer`（unix の隔離なし起動）。
#[cfg(unix)]
fn localhost_listed_renderer(port: u16) -> HostRenderer {
    let target = fandhe_browser_core::AllowedTarget::parse(&format!("http://localhost:{port}"))
        .expect("allowed target");
    HostRenderer::new(
        HostRendererConfig::new(host_config(HostTimeouts::default()))
            .with_allow_private_network_access(false)
            .with_allowed_targets(fandhe_browser_core::AllowedTargets::new([target]))
            .with_load_timeout_ms(Some(20_000)),
    )
}

/// 一覧の `localhost` へは、Servo が名前のまま `CONNECT localhost:<port>` を送り、egress プロキシ経由で届く
/// （`RENDER-3`・`SEC-2`・`RENDER-1`・TASK-38・TASK-134・MS-12）。
///
/// - 前提: プロキシは CONNECT の host が `localhost` の字面のときだけ一覧の `localhost` と一致させ、`127.0.0.1:<port>` は断る
/// - 主フレームと一覧のポートの iframe が写る: Servo は自分で解決した IP ではなく名前を送っている
/// - 一覧外のポートの iframe（ホストの検査はサブフレームを通す）は届かない: 直接でなくプロキシを通っている
#[cfg(unix)]
#[test]
fn render3_listed_localhost_connects_by_name_via_proxy() {
    let unlisted = Server::start(false);
    let page = format!(
        "<html><body style=\"margin:0\">\
<iframe src=\"/shot\" style=\"border:0;width:600px;height:300px\"></iframe>\
<iframe src=\"http://localhost:{}/shot\" style=\"border:0;width:600px;height:300px\"></iframe>\
</body></html>",
        unlisted.port
    );
    let listed = Server::start_inner(false, Some(page));
    let url = format!("http://localhost:{}/ws", listed.port);
    let concrete = localhost_listed_renderer(listed.port);
    let r: &dyn Renderer = &concrete;
    r.load(&PageRef::new(url.as_str()))
        .expect("load listed localhost");
    let shot = r
        .capture_screenshot(&ScreenshotOptions::new())
        .expect("screenshot");
    let px = png_pixel(&shot.data, 100, 100);
    assert!(
        px[0] > 200 && px[1] < 60 && px[2] < 60,
        "listed iframe pixel {px:?}"
    );
    // load は子フレームの読み込みの終わりを待って返るため、ここで数えてよい。
    assert_eq!(
        unlisted.accepted(),
        0,
        "unlisted localhost port was reached"
    );
}

/// Service Worker の API は公開されない（`RENDER-3`・`SEC-2`・`RENDER-1`・TASK-38・TASK-134・MS-12）。
///
/// - 前提: ホストは `dom_serviceworker_enabled` を false に固定する（`servo-host/src/engine.rs`）
/// - 確かめること: 一覧の `localhost` のページで `navigator.serviceWorker` が無い。登録の経路が無いため、
///   egress プロキシや一覧の外へ抜ける取得も無い。公開されたら本試験が落ち、経路を確かめ直す
#[cfg(unix)]
#[test]
fn render3_service_worker_is_not_exposed() {
    let page = "<html><body><script>\
function mark(id){var d=document.createElement('div');d.id=id;d.style.width='10px';d.style.height='10px';document.body.appendChild(d);}\
mark(('serviceWorker' in navigator)?'sw-api':'sw-none');\
</script></body></html>";
    let srv = Server::start_inner(false, Some(page.to_owned()));
    let url = format!("http://localhost:{}/ws", srv.port);
    let concrete = localhost_listed_renderer(srv.port);
    let r: &dyn Renderer = &concrete;
    r.load(&PageRef::new(url.as_str())).expect("load");
    let v = r.element_visibility(&sel("#sw-none")).expect("sw-none");
    assert!(v.visible);
    let e = r.element_visibility(&sel("#sw-api")).expect_err("sw-api");
    assert_eq!(variant(&e), "ElementNotFound");
}

/// 隔離検証を明示する環境変数（値は `required` のみ。RENDER-3）。
const EGRESS_ENV: &str = "FANDHE_BROWSER_RENDER_EGRESS_ISOLATION";

/// 隔離検証を明示されたか。未設定は false、`required` は true、それ以外は panic（fail-closed）。
fn egress_requested() -> bool {
    match std::env::var(EGRESS_ENV) {
        Err(std::env::VarError::NotPresent) => false,
        Ok(v) if v == "required" => true,
        other => panic!("{EGRESS_ENV} must be unset or \"required\": {other:?}"),
    }
}

/// 実行 OS で期待する隔離バックエンド。対象外の OS は panic する。
fn expected_backend() -> IsolationBackend {
    match std::env::consts::OS {
        "linux" => IsolationBackend::Bwrap,
        "macos" => IsolationBackend::SandboxExec,
        os => panic!("egress isolation is not supported on this OS: {os}"),
    }
}

/// 隔離を明示した `HostProcess`（`Required`・実環境の判定）。
fn required_host(allow_private: bool) -> HostProcess {
    let env = std::env::var_os(HOST_BINARY_ENV)
        .unwrap_or_else(|| panic!("{HOST_BINARY_ENV} must be set to the servo host binary"));
    let bin = resolve_host_binary(None, Some(env.as_os_str()), None)
        .unwrap_or_else(|e| panic!("invalid host binary: {e}"));
    HostProcess::new(
        HostProcessConfig::new(bin)
            .with_egress_isolation(EgressIsolationMode::Required)
            .with_isolation_probe(IsolationProbe::System)
            .with_allow_private_network_access(allow_private),
    )
}

/// 隔離を明示しないときの確認。`Required` が隔離不能の環境で起動を拒否し、子を作らないこと。
fn assert_required_refuses_without_sandbox() {
    let mut p = HostProcess::new(
        host_config(HostTimeouts::default())
            .with_egress_isolation(EgressIsolationMode::Required)
            .with_isolation_probe(IsolationProbe::Unavailable(
                EgressIsolationUnavailable::SandboxToolNotFound,
            )),
    );
    let params = LoadParams::new("http://127.0.0.1:9/", Some(1_000)).expect("params");
    let e = p.load(&params, 1).expect_err("required must refuse");
    assert!(
        matches!(
            e,
            HostProcessError::EgressIsolationUnavailable(
                EgressIsolationUnavailable::SandboxToolNotFound
            )
        ),
        "{e:?}"
    );
    assert_eq!(p.pid(), None);
}

/// 条件が成立するまで最大 `limit` 待つ（上限つきポーリング）。
fn wait_until(limit: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    cond()
}

/// 記録に失敗したときの 1 行（RENDER-3）。接頭辞を `EGRESS-PROCTREE-FAIL` に分け、
/// xos-measure の `grep -c 'EGRESS-PROCTREE '`（成功行 3 件の判定）に数えられないようにする。
/// 失敗行は別の件数（期待値 0）として数える。`reason` は固定の識別子だけを渡す。
fn proctree_fail_line(test: &str, reason: &str) -> String {
    format!("EGRESS-PROCTREE-FAIL test={test} backend=Bwrap reason={reason}")
}

/// RENDER-3: 失敗行は成功行の接頭辞（末尾の空白つき）に一致しない。
/// 名前に `render3_egress_` を含めない（xos-measure のフィルタが拾って passed 件数が変わるため）。
#[test]
fn render3_proctree_fail_line_is_distinct_prefix() {
    let line = proctree_fail_line("t1", "walk_failed");
    assert_eq!(
        line,
        "EGRESS-PROCTREE-FAIL test=t1 backend=Bwrap reason=walk_failed"
    );
    assert!(!line.starts_with("EGRESS-PROCTREE "));
}

/// 隔離下のホストのプロセスツリーを記録し、rss 監視の pid 解決の前提を確かめる（RENDER-3・RENDER-4）。
///
/// Linux（bwrap）だけ。macOS の sandbox-exec は exec するのでラッパーも ns 内 pid 1 も無い。
/// `EGRESS-PROCTREE` 行を assert より先に出し、失敗時にも記録を残す。合否は「ns 内 pid 1 の子が
/// 1 件」「主スレッドだけの数と全スレッドの数が一致」「打ち切りなし」「本番の pid 解決と同じ
/// ホスト」。ホストの子孫数は記録だけで合否に使わない。
fn record_proc_tree(p: &HostProcess, test: &str) {
    if expected_backend() != IsolationBackend::Bwrap {
        return;
    }
    let wrapper = p.pid().expect("wrapper pid");
    // 監視が pid を解決できず wrapper を kill する前に、先にツリーを走査して記録する。
    let tree = walk_wrapped_proc_tree_live(wrapper).unwrap_or_else(|e| {
        println!("{}", proctree_fail_line(test, "walk_failed"));
        panic!("proc tree walk failed: {e:?}")
    });
    println!(
        "EGRESS-PROCTREE test={test} backend=Bwrap {}",
        tree.summary_line()
    );
    // 監視スレッドは 500 ms 間隔で解決する。解決できたことが本番の前提の主たる確認。
    // 未解決でも上の行は出済み。失敗時は unresolved を明記してから落とす。
    if !wait_until(Duration::from_secs(10), || p.monitored_pid().is_some()) {
        println!("{}", proctree_fail_line(test, "monitored_pid_unresolved"));
        panic!("rss monitor never resolved the wrapped host pid; {tree:?}");
    }
    assert_eq!(tree.wrapper_children.len(), 1, "{tree:?}");
    assert_eq!(tree.init_children.len(), 1, "{tree:?}");
    assert_eq!(
        tree.init_children, tree.init_children_main_thread,
        "{tree:?}"
    );
    assert!(!tree.truncated, "{tree:?}");
    assert_eq!(tree.host, p.monitored_pid(), "{tree:?}");
}

/// RENDER-3: 隔離下でも、内部アドレスを許可すれば loopback のページがプロキシ経由で読める。
#[test]
fn render3_egress_required_loads_loopback_via_proxy() {
    if !egress_requested() {
        assert_required_refuses_without_sandbox();
        return;
    }
    let backend = expected_backend();
    let srv = Server::start(false);
    let mut p = required_host(true);
    let url = srv.url("/shot");
    let res = p
        .load(&LoadParams::new(&url, Some(20_000)).expect("params"), 1)
        .expect("load via proxy");
    assert_eq!(res.final_url(), url);
    assert_eq!(
        p.egress_isolation(),
        Some(EgressIsolationStatus::Isolated(backend))
    );
    // 隔離下の出口はプロキシだけなので、成功自体がプロキシ経由の証拠になる。
    assert!(srv.accepted() >= 1, "server saw no connection");
    record_proc_tree(&p, "render3_egress_required_loads_loopback_via_proxy");
    p.shutdown();
    println!(
        "EGRESS-VERIFIED render3_egress_required_loads_loopback_via_proxy backend={backend:?}"
    );
}

/// RENDER-3・SEC-2: 内部アドレスを許可しないと、プロキシが拒否して読み込みが失敗する。
///
/// 失敗の原因が許可リスト（`allow_private_network_access`）であることを、同じテスト内の対照で
/// 示す。拒否側の後に、**同じ `Server`** へ `required_host(true)` で同じ URL を読み、
/// 成功して接続が届くことを確かめる。2 回で違うのは `allow_private_network_access` だけなので、
/// 隔離まわりの別の不具合なら対照の側も落ちる。プロキシの拒否件数（`denied_address`）は、失敗した
/// load がホストごとプロキシを破棄するため取り出せない（本番コードは変えない）。エラー種別は
/// 実ホストで観測できるまで `Host | Timeout` に留める。隣の
/// `render3_egress_required_loads_loopback_via_proxy` は成功側だけの単独確認。
#[test]
fn render3_egress_required_denies_internal_address_at_proxy() {
    if !egress_requested() {
        assert_required_refuses_without_sandbox();
        return;
    }
    // 失敗した load はホストを破棄するため、隔離状態は起動の成否（Required）とエラー種別で示す。
    let srv = Server::start(false);
    let mut p = required_host(false);
    let url = srv.url("/shot");
    let e = p
        .load(&LoadParams::new(&url, Some(20_000)).expect("params"), 1)
        .expect_err("internal address must be denied");
    assert!(
        matches!(&e, HostProcessError::Host(_) | HostProcessError::Timeout(_)),
        "unexpected error kind (not a load failure): {e:?}"
    );
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(srv.accepted(), 0, "request reached the server");
    p.shutdown();

    // 対照: 許可だけを変えた同条件では、同じ URL が読めてサーバーに届く。
    let backend = expected_backend();
    let mut allowed = required_host(true);
    let res = allowed
        .load(&LoadParams::new(&url, Some(20_000)).expect("params"), 1)
        .expect("control: allowed load must succeed");
    assert_eq!(res.final_url(), url);
    assert_eq!(
        allowed.egress_isolation(),
        Some(EgressIsolationStatus::Isolated(backend))
    );
    assert!(srv.accepted() >= 1, "control: server saw no connection");
    record_proc_tree(
        &allowed,
        "render3_egress_required_denies_internal_address_at_proxy",
    );
    allowed.shutdown();
    println!(
        "EGRESS-VERIFIED render3_egress_required_denies_internal_address_at_proxy mode=required"
    );
}

/// RENDER-3: 隔離下ではページ内の WebSocket が loopback の別ポートへ直接届かない。
/// 同じページを隔離なしで読む対照で、受信 0 件が空振りでないことを示す。
#[test]
fn render3_egress_required_blocks_direct_websocket() {
    if !egress_requested() {
        assert_required_refuses_without_sandbox();
        return;
    }
    let backend = expected_backend();

    // 対照: 隔離なし（隔離不能固定）では WebSocket が届く。
    {
        let ws = CountingListener::start();
        let srv = Server::start_with_ws_page(ws.port);
        let mut p = HostProcess::new(
            host_config(HostTimeouts::default()).with_allow_private_network_access(true),
        );
        let page = LoadParams::new(&srv.url("/ws"), Some(20_000)).expect("params");
        p.load(&page, 1).expect("control load");
        assert!(
            wait_until(Duration::from_secs(10), || ws.accepted() >= 1),
            "control: websocket did not reach the listener"
        );
        p.shutdown();
    }

    // 本検証: 隔離下では届かない。
    let ws = CountingListener::start();
    let srv = Server::start_with_ws_page(ws.port);
    let mut p = required_host(true);
    let page = LoadParams::new(&srv.url("/ws"), Some(20_000)).expect("params");
    p.load(&page, 1).expect("load via proxy");
    assert_eq!(
        p.egress_isolation(),
        Some(EgressIsolationStatus::Isolated(backend))
    );
    let mut probe = |id: &str| -> bool {
        let req = Request::Visibility(VisibilityParams::new(id).expect("selector"));
        match p.call_on_page(&page, 1, req) {
            Ok(_) => true,
            Err(HostProcessError::Host(h)) if h.kind() == HostErrorKind::NotFound => false,
            Err(e) => panic!("visibility {id}: {e:?}"),
        }
    };
    // 接続を試みて失敗した（error / close / 例外のいずれかの印が出る）まで待つ。
    let attempted = wait_until(Duration::from_secs(10), || {
        ["#ws-error", "#ws-closed", "#ws-throw"]
            .iter()
            .any(|id| probe(id))
    });
    assert!(attempted, "page never reported a websocket failure");
    // `#ws-open` は見ない: `CountingListener` は accept してすぐ閉じ、ハンドシェイクしないため、
    // 隔離がなくても open は立たず、検証にならない。判定は下の `ws.accepted() == 0`
    // （隔離なしの対照では `>= 1` になる）が担う。
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(ws.accepted(), 0, "websocket reached the listener directly");
    record_proc_tree(&p, "render3_egress_required_blocks_direct_websocket");
    p.shutdown();
    println!("EGRESS-VERIFIED render3_egress_required_blocks_direct_websocket backend={backend:?}");
}
