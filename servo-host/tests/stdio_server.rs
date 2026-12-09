//! `--stdio` の実バイナリを子プロセスとして起動するブラックボックス結合テスト
//! （`RENDER-3`・`RENDER-4`・`PLUG-1`・`SEC-2`）。
//!
//! フレーム（u32 LE 長さ接頭辞 + UTF-8 JSON）を対話的に読み書きし、hello・`load`（ループバック
//! HTTP サーバー相手。外部ネットワークへ出ない）・`screenshot`（PNG の復号と上下の色）・
//! 未実装メソッドの `unsupported`・`shutdown`・プロトコル違反時の終了コード・stdout の純粋性・
//! ログの秘匿・IntersectionObserver の公開とコールバック・ページから始まる遷移の scheme 制限（`RENDER-10`）・
//! `navigator.webdriver` の定義（`SEC-5`・TASK-119）・要求を待つ間のページの進みを確かめる。
//! このテストバイナリ自体は Servo をリンクしない（`image` は PNG の復号のみ）。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(60);

struct Host {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Vec<u8>,
    stderr: std::thread::JoinHandle<String>,
}

fn spawn(args: &[&str]) -> Host {
    spawn_with_env(args, &[])
}

/// 環境変数を足して起動する（Cookie が一時領域の外に残らないことの検査で、HOME などを空の場所へ向ける）。
fn spawn_with_env(args: &[&str], envs: &[(&str, &std::path::Path)]) -> Host {
    let mut child = Command::new(env!("CARGO_BIN_EXE_fandhe-browser-servo-host"))
        .args(args)
        .envs(envs.iter().map(|(k, v)| (*k, *v)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn servo host");
    let stdin = child.stdin.take();
    let mut err = child.stderr.take().expect("stderr");
    let stderr = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    });
    Host {
        child,
        stdin,
        stdout: Vec::new(),
        stderr,
    }
}

impl Host {
    fn send_raw(&mut self, bytes: &[u8]) {
        let stdin = self.stdin.as_mut().expect("stdin open");
        stdin.write_all(bytes).expect("write");
        stdin.flush().expect("flush");
    }

    fn send(&mut self, json: &str) {
        let mut v = (json.len() as u32).to_le_bytes().to_vec();
        v.extend_from_slice(json.as_bytes());
        self.send_raw(&v);
    }

    /// 次のフレームを読む（制限時間付き。超過なら子を kill して失敗）。
    fn recv(&mut self) -> String {
        self.recv_stalled(Duration::ZERO, || {}).0
    }

    /// 次のフレームを読む。`first` の間に届かなければ `stalled` を 1 回呼び、そこから [`LIMIT`] まで待つ。
    /// 戻り値の真偽は `stalled` を呼んだか（応答の保留中に合図を出す試験用）。
    fn recv_stalled(&mut self, first: Duration, stalled: impl FnOnce()) -> (String, bool) {
        // 子の stdout は借用で別スレッドへ渡せないため、1 フレームずつ都度スレッドで読む。
        let mut out = self.child.stdout.take().expect("stdout");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut hdr = [0u8; 4];
            let r = out.read_exact(&mut hdr).and_then(|()| {
                let mut body = vec![0u8; u32::from_le_bytes(hdr) as usize];
                out.read_exact(&mut body).map(|()| body)
            });
            let _ = tx.send((out, r));
        });
        let mut waited = false;
        let got = rx.recv_timeout(first).or_else(|_| {
            waited = !first.is_zero();
            stalled();
            rx.recv_timeout(LIMIT)
        });
        match got {
            Ok((out, r)) => {
                self.child.stdout = Some(out);
                let body = r.expect("read frame");
                self.stdout.extend_from_slice(&body);
                (String::from_utf8(body).expect("utf8"), waited)
            }
            Err(_) => {
                let _ = self.child.kill();
                panic!("no frame within {LIMIT:?}");
            }
        }
    }

    /// stdin を閉じて終了を待ち、(終了コード, 残りの stdout バイト数, stderr) を返す。
    fn finish(mut self) -> (Option<i32>, usize, String) {
        drop(self.stdin.take());
        // 残りの stdout は別スレッドで読む。EOF 待ちで期限判定より前に固まらないため。
        let rest_reader = self.child.stdout.take().map(|mut o| {
            std::thread::spawn(move || {
                let mut rest = Vec::new();
                let _ = o.read_to_end(&mut rest);
                rest
            })
        });
        // 終了処理が固まってもテストが固まらないよう上限つきで待つ。
        let start = std::time::Instant::now();
        let status = loop {
            if let Some(s) = self.child.try_wait().expect("try_wait") {
                break s;
            }
            if start.elapsed() > LIMIT {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!("servo host did not exit within {LIMIT:?}");
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        // 終了または kill 後は stdout が閉じるため読み取り結果を回収できる。
        let rest = rest_reader
            .map(|h| h.join().unwrap_or_default())
            .unwrap_or_default();
        (
            status.code(),
            rest.len(),
            self.stderr.join().unwrap_or_default(),
        )
    }
}

#[test]
fn hello_then_unsupported_then_shutdown() {
    let mut h = spawn(&["--stdio"]);
    let hello: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    assert_eq!(hello["event"], "hello");
    assert_eq!(
        hello["data"]["capabilities"],
        serde_json::json!([
            "load",
            "screenshot",
            "visibility",
            "bounding_box",
            "set_viewport",
            "load_frozen",
            "inspect_dom",
            "measure_frozen",
            "shutdown",
            "screenshot.full_page",
            "screenshot.element",
            "screenshot.clip",
            "screenshot.page_clip",
            "screenshot.scroll",
            "measure_frozen.scroll"
        ])
    );

    h.send(r#"{"v":1,"id":1,"method":"evaluate","params":{"script":"1"}}"#);
    assert_eq!(
        h.recv(),
        r#"{"v":1,"id":1,"error":{"kind":"unsupported","message":"Method is not supported."}}"#
    );
    h.send(r#"{"v":1,"id":2,"method":"load","params":{"url":"file:///etc/passwd"}}"#);
    assert_eq!(
        h.recv(),
        r#"{"v":1,"id":2,"error":{"kind":"invalid_params","message":"Invalid parameters."}}"#
    );
    // SEC-2: UA 等の識別面を受け取るパラメータは持たない。
    h.send(
        r#"{"v":1,"id":3,"method":"load","params":{"url":"http://127.0.0.1:1/","user_agent":"x"}}"#,
    );
    assert_eq!(
        h.recv(),
        r#"{"v":1,"id":3,"error":{"kind":"invalid_params","message":"Invalid parameters."}}"#
    );
    // 未ロードの screenshot は成功を装わない（REPAIR-3）。
    h.send(r#"{"v":1,"id":4,"method":"screenshot"}"#);
    assert_eq!(
        h.recv(),
        r#"{"v":1,"id":4,"error":{"kind":"not_loaded","message":"No page is loaded."}}"#
    );
    h.send(r#"{"v":1,"id":5,"method":"shutdown"}"#);
    assert_eq!(h.recv(), r#"{"v":1,"id":5,"result":{}}"#);

    let (code, rest, stderr) = h.finish();
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert_eq!(rest, 0, "stdout must contain frames only");
}

/// ループバックの小さな HTTP サーバー。`hang` なら接続を受けても応答しない。
/// 戻り値は (ポート, スレッド, 停止通知)。
fn serve_http(hang: bool) -> (u16, std::thread::JoinHandle<()>, mpsc::Sender<()>) {
    serve_http_with(SHOT_BODY, hang)
}

/// 可視性判定用の fixture 本文。
const VIS_BODY: &str = "<html><head><title>vis</title></head><body style=\"margin:0\">\
<div id=\"shown\" style=\"width:100px;height:100px\">a</div>\
<div id=\"none\" style=\"display:none\">b</div>\
<div style=\"display:none\"><span id=\"child\">x</span></div>\
<div id=\"vh\" style=\"visibility:hidden;width:50px;height:50px\">c</div>\
<div id=\"zero\" style=\"width:0;height:0\"></div>\
<div id=\"off\" style=\"position:absolute;top:-1000px;width:50px;height:50px\">d</div>\
<div data-k=\"x'y\" style=\"width:10px;height:10px\">e</div>\
</body></html>";

/// 境界ボックス用の fixture 本文（全要素が絶対配置で、期待矩形が既知）。
const BOX_BODY: &str = "<html><head><title>box</title></head><body style=\"margin:0\">\
<div id=\"abs\" style=\"position:absolute;left:10px;top:20px;width:30px;height:40px\"></div>\
<div id=\"frac\" style=\"position:absolute;left:5.5px;top:7.25px;width:12.5px;height:3.75px\"></div>\
<div id=\"off\" style=\"position:absolute;left:0;top:-1000px;width:50px;height:50px\"></div>\
<div id=\"none\" style=\"display:none\"></div>\
<div data-k=\"x'y\" style=\"position:absolute;left:100px;top:200px;width:60px;height:70px\"></div>\
</body></html>";

/// IntersectionObserver 用の fixture 本文。`#exposed` は未公開なら非表示になり、
/// `#fired` は意味のある entry でコールバックが呼ばれたときだけ表示される。
const IO_BODY: &str = "<html><head><title>io</title></head><body style=\"margin:0\">\
<div id=\"exposed\" style=\"position:absolute;left:0;top:0;width:20px;height:20px\"></div>\
<div id=\"target\" style=\"position:absolute;left:100px;top:100px;width:50px;height:50px\"></div>\
<div id=\"fired\" style=\"display:none;position:absolute;left:200px;top:200px;width:30px;height:30px\"></div>\
<script>\
if (typeof IntersectionObserver !== 'function') {\
  document.getElementById('exposed').style.display = 'none';\
} else {\
  try {\
    var io = new IntersectionObserver(function (entries) {\
      if (entries.length > 0 && entries[0].isIntersecting === true && entries[0].target.id === 'target') {\
        document.getElementById('fired').style.display = 'block';\
      }\
    });\
    io.observe(document.getElementById('target'));\
  } catch (e) {}\
}\
</script>\
</body></html>";

/// スクリーンショット用の fixture 本文（上半分が赤・下半分が青）。
const SHOT_BODY: &str = "<html><head><title>fixture</title></head><body style=\"margin:0\"><div style=\"height:400px;background:#f00\"></div><div style=\"height:400px;background:#00f\"></div></body></html>";

/// `serve_http` の本文を指定できる版。
fn serve_http_with(
    body: &'static str,
    hang: bool,
) -> (u16, std::thread::JoinHandle<()>, mpsc::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    listener.set_nonblocking(true).expect("nonblocking");
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let handle = std::thread::spawn(move || {
        let mut held = Vec::new();
        while stop_rx.try_recv().is_err() {
            match listener.accept() {
                Ok((mut conn, _)) => {
                    let _ = conn.set_nonblocking(false);
                    if hang {
                        held.push(conn);
                        continue;
                    }
                    let mut buf = [0u8; 4096];
                    let _ = conn.read(&mut buf);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = conn.write_all(resp.as_bytes());
                }
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    });
    (port, handle, stop_tx)
}

fn load_req(id: u64, url: &str, timeout_ms: u64) -> String {
    format!(
        r#"{{"v":1,"id":{id},"method":"load","params":{{"url":"{url}","timeout_ms":{timeout_ms}}}}}"#
    )
}

/// RENDER-3・RENDER-4: post-load フレームまでタイムアウトせずに完了する。失敗・タイムアウトの後も
/// 同一プロセスで再度 load でき、stdout はフレームのみ、ログに URL・クエリ値が出ない。
#[test]
fn load_succeeds_fails_and_recovers_in_one_process() {
    let (port, srv, stop) = serve_http(false);
    let (hang_port, hang_srv, hang_stop) = serve_http(true);
    // bind して閉じたポート（接続拒否になる）。
    let closed_port = closed_port();

    let mut h = spawn(&["--stdio"]);
    let _hello = h.recv();

    let ok_url = format!("http://127.0.0.1:{port}/page?token=abc123");
    h.send(&load_req(1, &ok_url, 20_000));
    let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    assert_eq!(r["id"], 1, "{r}");
    assert_eq!(r["result"]["final_url"], ok_url, "{r}");
    // Servo 0.7.0 は HTTP ステータスを返せないため、キーを出さない（REPAIR-3）。
    assert!(r["result"].get("status").is_none(), "{r}");

    // 接続拒否は load_failed（エラーページの判定経路）。
    h.send(&load_req(
        2,
        &format!("http://127.0.0.1:{closed_port}/"),
        20_000,
    ));
    assert_eq!(
        h.recv(),
        r#"{"v":1,"id":2,"error":{"kind":"load_failed","message":"Navigation failed."}}"#
    );

    // 応答しないサーバーは timeout（上限 + 余裕以内に返る）。
    let started = std::time::Instant::now();
    h.send(&load_req(
        3,
        &format!("http://127.0.0.1:{hang_port}/"),
        1_000,
    ));
    assert_eq!(
        h.recv(),
        r#"{"v":1,"id":3,"error":{"kind":"timeout","message":"Operation timed out."}}"#
    );
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "{:?}",
        started.elapsed()
    );

    // 失敗後も同じプロセスで正常に load できる（Engine を再利用）。
    h.send(&load_req(4, &ok_url, 20_000));
    let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    assert_eq!(r["result"]["final_url"], ok_url, "{r}");

    h.send(r#"{"v":1,"id":5,"method":"shutdown"}"#);
    assert_eq!(h.recv(), r#"{"v":1,"id":5,"result":{}}"#);
    let (code, rest, stderr) = h.finish();
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert_eq!(rest, 0, "stdout must contain frames only");
    // Windows では Engine 生成後も後始末を通さず終了する。
    assert_eq!(
        stderr.contains("host exiting before servo teardown"),
        cfg!(windows),
        "{stderr}"
    );
    assert!(
        !stderr.contains("abc123") && !stderr.contains("127.0.0.1"),
        "{stderr}"
    );

    let _ = stop.send(());
    let _ = hang_stop.send(());
    let _ = srv.join();
    let _ = hang_srv.join();
}

/// 標準アルファベットの base64 を復号する（テスト用。パディングは無視）。
fn decode_b64(s: &str) -> Vec<u8> {
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes().filter(|c| *c != b'=') {
        let v = alphabet.iter().position(|a| *a == c).expect("alphabet") as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}

/// RENDER-3・RENDER-4: load 後の screenshot は 1280x800 の有効な PNG で、上半分が赤・下半分が青。
/// full_page は unsupported、load 失敗後は not_loaded（前ページの描画を返さない）。
#[test]
fn screenshot_returns_decodable_png_after_load() {
    let (port, srv, stop) = serve_http(false);
    let closed_port = closed_port();
    let mut h = spawn(&["--stdio"]);
    let _hello = h.recv();

    h.send(&load_req(
        1,
        &format!("http://127.0.0.1:{port}/shot"),
        20_000,
    ));
    let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    assert!(r["result"].is_object(), "{r}");

    h.send(r#"{"v":1,"id":2,"method":"screenshot"}"#);
    let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    assert_eq!(r["result"]["format"], "png", "{}", r["error"]);
    assert_eq!(r["result"]["width"], 1280);
    assert_eq!(r["result"]["height"], 800);
    let png = decode_b64(r["result"]["data_base64"].as_str().expect("data_base64"));
    let img = image::load_from_memory(&png)
        .expect("decode png")
        .to_rgba8();
    assert_eq!((img.width(), img.height()), (1280, 800));
    let top = img.get_pixel(640, 100).0;
    let bottom = img.get_pixel(640, 700).0;
    assert!(top[0] > 200 && top[1] < 60 && top[2] < 60, "top {top:?}");
    assert!(
        bottom[2] > 200 && bottom[0] < 60 && bottom[1] < 60,
        "bottom {bottom:?}"
    );

    // 文書の高さ（800px）がビューポートと同じページの全ページは、同じ大きさ（RENDER-9）。
    h.send(r#"{"v":1,"id":3,"method":"screenshot","params":{"full_page":true}}"#);
    let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    assert_eq!(
        (&r["result"]["width"], &r["result"]["height"]),
        (&serde_json::json!(1280), &serde_json::json!(800)),
        "{r}"
    );

    h.send(&load_req(
        4,
        &format!("http://127.0.0.1:{closed_port}/"),
        20_000,
    ));
    let _ = h.recv();
    h.send(r#"{"v":1,"id":5,"method":"screenshot"}"#);
    assert_eq!(
        h.recv(),
        r#"{"v":1,"id":5,"error":{"kind":"not_loaded","message":"No page is loaded."}}"#
    );

    h.send(r#"{"v":1,"id":6,"method":"shutdown"}"#);
    assert_eq!(h.recv(), r#"{"v":1,"id":6,"result":{}}"#);
    let (code, rest, stderr) = h.finish();
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert_eq!(rest, 0, "stdout must contain frames only");
    assert!(!stderr.contains("127.0.0.1"), "{stderr}");

    let _ = stop.send(());
    let _ = srv.join();
}

/// 画面いっぱいの要素（`100vw`・`100vh`）だけのページ。描画の大きさがレイアウトに効くかを見る。
/// `#dev` は画面の大きさ（`device-width`・`device-height`）が 800x600 のときだけ幅 800。
const FULL_BODY: &str = "<html><head><title>full</title></head><body style=\"margin:0\">\
<div id=\"full\" style=\"position:fixed;left:0;top:0;width:100vw;height:100vh;background:#0f0\"></div>\
<style>#dev{position:fixed;width:1px;height:1px}@media (device-width:800px) and (device-height:600px){#dev{width:800px}}</style>\
<div id=\"dev\"></div><script>var innerWidth = innerWidth, innerHeight = innerHeight;</script></body></html>";

/// RENDER-8・TASK-133・MS-12: `set_viewport` は描画・撮影・レイアウトの大きさを決める。ページが無い間に受けた値は
/// 次の `load` から効き、後の `load` にも残る。`load` の時の画面の大きさ（`device-width`）も揃う。ページがある間は
/// 同じ大きさなら通し、違う大きさは `invalid_state` で断って何も変えない（画面の大きさを今のページで揃えられず、
/// ページから見える値が描画と食い違うため。`SEC-2`）。倍率などの指定は断る。ページが `innerWidth` を代入で
/// 置き換えても影響しない。
#[test]
fn render8_set_viewport_resizes_rendering_and_layout() {
    use serde_json::{Value, json};
    struct Rpc(Host, u64);
    impl Rpc {
        fn call(&mut self, method: &str, params: Value) -> Value {
            self.1 += 1;
            let req = json!({"v": 1, "id": self.1, "method": method, "params": params});
            self.0.send(&req.to_string());
            serde_json::from_str(&self.0.recv()).unwrap()
        }
        /// 大きさを撮影の寸法・右下の画素・`#full` の箱で確かめる。
        fn check(&mut self, w: u32, h: u32) {
            let r = self.call("screenshot", json!({}));
            assert_eq!(
                (&r["result"]["width"], &r["result"]["height"]),
                (&json!(w), &json!(h)),
                "{r}"
            );
            let png = decode_b64(r["result"]["data_base64"].as_str().expect("data_base64"));
            let img = image::load_from_memory(&png).expect("png").to_rgba8();
            let px = img.get_pixel(w - 1, h - 1).0;
            assert!(px[1] > 200 && px[0] < 60 && px[2] < 60, "{w}x{h}: {px:?}");
            let r = self.call("bounding_box", json!({"selector": "#full"}));
            let expected =
                json!({"x": 0.0, "y": 0.0, "width": f64::from(w), "height": f64::from(h)});
            assert_eq!(r["result"], expected, "{r}");
        }
    }
    let (port, srv, stop) = serve_http_with(FULL_BODY, false);
    let mut rpc = Rpc(spawn(&["--stdio"]), 0);
    let _hello = rpc.0.recv();
    let load = json!({"url": format!("http://127.0.0.1:{port}/full"), "timeout_ms": 20_000});

    assert_eq!(
        rpc.call("set_viewport", json!({"width": 800, "height": 600})),
        json!({"v": 1, "id": 1, "result": {}})
    );
    assert!(rpc.call("load", load.clone())["result"].is_object());
    rpc.check(800, 600);
    let r = rpc.call("bounding_box", json!({"selector": "#dev"}));
    assert_eq!(r["result"]["width"], json!(800.0), "{r}");

    // 違う大きさは断り、描画・レイアウト・画面の大きさのどれも変えない。
    assert_eq!(
        rpc.call("set_viewport", json!({"width": 1024, "height": 300}))["error"]["kind"],
        "invalid_state"
    );
    rpc.check(800, 600);
    let r = rpc.call("bounding_box", json!({"selector": "#dev"}));
    assert_eq!(r["result"]["width"], json!(800.0), "{r}");
    assert_eq!(
        rpc.call("set_viewport", json!({"width": 800, "height": 600}))["result"],
        json!({})
    );

    let bad = json!({"width": 640, "height": 480, "device_scale_factor": 1});
    assert_eq!(
        rpc.call("set_viewport", bad)["error"]["kind"],
        "invalid_params"
    );
    assert!(rpc.call("load", load)["result"].is_object());
    rpc.check(800, 600);

    assert_eq!(rpc.call("shutdown", json!({}))["result"], json!({}));
    let (code, _, stderr) = rpc.0.finish();
    assert_eq!(code, Some(0), "stderr: {stderr}");
    let _ = stop.send(());
    let _ = srv.join();
}

/// 高さをクエリ（`?3000`）で決める縦長のページ（赤・下端 10px は青）と、`100vh` の箱 `#vh`。
const TALL_BODY: &str = "<html><head><title>tall</title></head><body style=\"margin:0\">\
<div id=\"tall\" style=\"background:#f00;border-bottom:10px solid #00f\"></div>\
<div id=\"vh\" style=\"position:absolute;top:0;width:10px;height:100vh\"></div>\
<script>document.getElementById(\"tall\").style.height = (Number(location.search.slice(1)) - 10) + \"px\";</script>\
</body></html>";

/// RENDER-9・TASK-134・MS-12: 全ページは幅をビューポートのまま、高さを文書の高さまで伸ばして撮り、後の要求は元の
/// 大きさを見る（`100vh` の箱・ビューポートの撮影）。上限（高さ 16384）ちょうどは撮れ、超える文書は切り詰めず `too_large` で、
/// 描画先を伸ばさない（続くビューポートの撮影がそのまま撮れる）。
#[test]
fn render9_full_page_extends_height_and_restores() {
    use serde_json::{Value, json};
    let (port, srv, stop) = serve_http_with(TALL_BODY, false);
    let mut host = spawn(&["--stdio"]);
    let _hello = host.recv();
    let mut id = 0;
    let mut call = |method: &str, params: Value| -> Value {
        id += 1;
        host.send(&json!({"v": 1, "id": id, "method": method, "params": params}).to_string());
        serde_json::from_str(&host.recv()).unwrap()
    };
    let load =
        |h: u32| json!({"url": format!("http://127.0.0.1:{port}/tall?{h}"), "timeout_ms": 20_000});
    let size = |r: &Value| (r["result"]["width"].clone(), r["result"]["height"].clone());

    assert!(call("load", load(3000))["result"].is_object());
    let r = call("screenshot", json!({"full_page": true}));
    assert_eq!(size(&r), (json!(1280), json!(3000)), "{r}");
    let png = decode_b64(r["result"]["data_base64"].as_str().expect("data_base64"));
    let img = image::load_from_memory(&png).expect("png").to_rgba8();
    let top = img.get_pixel(640, 100).0;
    let bottom = img.get_pixel(640, 2995).0;
    assert!(top[0] > 200 && top[1] < 60 && top[2] < 60, "top {top:?}");
    assert!(
        bottom[2] > 200 && bottom[0] < 60 && bottom[1] < 60,
        "bottom {bottom:?}"
    );
    let r = call("bounding_box", json!({"selector": "#vh"}));
    assert_eq!(r["result"]["height"], json!(800.0), "{r}");
    let r = call("screenshot", json!({}));
    assert_eq!(size(&r), (json!(1280), json!(800)), "{r}");

    // 上限ちょうど（高さ 16384）も描画先を伸ばして撮れる（寸法だけでなく最下行の画素まで見る）。
    assert!(call("load", load(16_384))["result"].is_object());
    let r = call("screenshot", json!({"full_page": true}));
    assert_eq!(size(&r), (json!(1280), json!(16_384)), "{r}");
    let png = decode_b64(r["result"]["data_base64"].as_str().expect("data_base64"));
    let img = image::load_from_memory(&png).expect("png").to_rgba8();
    let bottom = img.get_pixel(640, 16_383).0;
    assert!(
        bottom[2] > 200 && bottom[0] < 60 && bottom[1] < 60,
        "bottom {bottom:?}"
    );

    assert!(call("load", load(20_000))["result"].is_object());
    let r = call("screenshot", json!({"full_page": true}));
    assert_eq!(r["error"]["kind"], "too_large", "{r}");
    let r = call("screenshot", json!({}));
    assert_eq!(size(&r), (json!(1280), json!(800)), "{r}");

    assert_eq!(call("shutdown", json!({}))["result"], json!({}));
    let (code, _, stderr) = host.finish();
    assert_eq!(code, Some(0), "stderr: {stderr}");
    let _ = stop.send(());
    let _ = srv.join();
}

/// 要素の撮影の fixture: 表示範囲の内（`#a` 赤）・下へはみ出す（`#low` 青）・大きさ 0・非表示・上限を超える下端・`100vh`。
const ELEMENT_BODY: &str = "<html><head><title>element</title></head><body style=\"margin:0\">\
<div id=\"a\" style=\"position:absolute;left:10px;top:20px;width:100px;height:50px;background:#f00\"></div>\
<div id=\"low\" style=\"position:absolute;left:0;top:1500px;width:200px;height:100px;background:#00f\"></div>\
<div id=\"zero\" style=\"position:absolute;left:0;top:0;width:0;height:10px\"></div>\
<div id=\"hidden\" style=\"display:none\">x</div>\
<div id=\"huge\" style=\"position:absolute;left:300px;top:0;width:10px;height:20000px\"></div>\
<div id=\"vh\" style=\"position:absolute;top:0;width:10px;height:100vh\"></div>\
</body></html>";

/// RENDER-9・TASK-134・MS-12: 要素の撮影は境界ボックスの大きさで撮り、下へはみ出す要素は描画先を伸ばして撮って元へ戻す
/// （`100vh`・続くビューポートの撮影。SEC-2）。一致なし・大きさ 0・上限超えは別の誤りで、上限超えは描画先を伸ばさない。
#[test]
fn render9_element_screenshot_clips_and_restores() {
    use serde_json::{Value, json};
    let (port, srv, stop) = serve_http_with(ELEMENT_BODY, false);
    let mut host = spawn(&["--stdio"]);
    let _hello = host.recv();
    let mut id = 0;
    let mut call = |method: &str, params: Value| -> Value {
        id += 1;
        host.send(&json!({"v": 1, "id": id, "method": method, "params": params}).to_string());
        serde_json::from_str(&host.recv()).unwrap()
    };
    let size = |r: &Value| (r["result"]["width"].clone(), r["result"]["height"].clone());
    let pixel = |r: &Value| {
        let png = decode_b64(r["result"]["data_base64"].as_str().expect("data_base64"));
        let img = image::load_from_memory(&png).expect("png").to_rgba8();
        img.get_pixel(img.width() / 2, img.height() / 2).0
    };
    let load = json!({"url": format!("http://127.0.0.1:{port}/element"), "timeout_ms": 20_000});
    assert!(call("load", load)["result"].is_object());

    let r = call("screenshot", json!({"selector": "#a"}));
    assert_eq!(size(&r), (json!(100), json!(50)), "{r}");
    let p = pixel(&r);
    assert!(p[0] > 200 && p[1] < 60 && p[2] < 60, "#a {p:?}");

    let r = call("screenshot", json!({"selector": "#low"}));
    assert_eq!(size(&r), (json!(200), json!(100)), "{r}");
    let p = pixel(&r);
    assert!(p[2] > 200 && p[0] < 60 && p[1] < 60, "#low {p:?}");
    let r = call("bounding_box", json!({"selector": "#vh"}));
    assert_eq!(r["result"]["height"], json!(800.0), "{r}");
    let r = call("screenshot", json!({}));
    assert_eq!(size(&r), (json!(1280), json!(800)), "{r}");

    for (sel, kind) in [
        ("#nothing", "not_found"),
        ("#zero", "not_actionable"),
        ("#hidden", "not_actionable"),
        ("#huge", "too_large"),
    ] {
        let r = call("screenshot", json!({"selector": sel}));
        assert_eq!(r["error"]["kind"], kind, "{sel}: {r}");
    }
    let r = call("screenshot", json!({}));
    assert_eq!(size(&r), (json!(1280), json!(800)), "{r}");
    let r = call("screenshot", json!({"selector": "#a", "full_page": true}));
    assert_eq!(r["error"]["kind"], "invalid_params", "{r}");

    assert_eq!(call("shutdown", json!({}))["result"], json!({}));
    let (code, _, stderr) = host.finish();
    assert_eq!(code, Some(0), "stderr: {stderr}");
    let _ = stop.send(());
    let _ = srv.join();
}

/// 範囲の撮影の fixture。高さ 2000（`?<高さ>` で変える）の文書に、`#a`（(10, 20) から 100x50 の赤）・`#low`
/// （(0, 1500) から 200x100 の青）と、表示範囲の下端に固定した緑の帯（高さ 40）を置く。
const CLIP_BODY: &str = "<html><head><title>clip</title></head><body style=\"margin:0\">\
<div id=\"a\" style=\"position:absolute;left:10px;top:20px;width:100px;height:50px;background:#f00\"></div>\
<div id=\"low\" style=\"position:absolute;left:0;top:1500px;width:200px;height:100px;background:#00f\"></div>\
<div style=\"position:fixed;left:0;bottom:0;width:100%;height:40px;background:#0f0\"></div>\
<div id=\"h\" style=\"position:absolute;left:600px;top:0;width:10px;height:2000px\"></div>\
<script>if (location.search) document.getElementById(\"h\").style.height = location.search.slice(1) + \"px\";</script>\
</body></html>";

/// RENDER-9・TASK-134: `load` のページの範囲の撮影（CLI の `--clip`）は、全ページの画像（幅 1280・高さは文書の 2000）を
/// 切り出したものと画素まで同じ（下端固定の帯は全ページの下端にだけ写る）。負・右や下へのはみ出しは `invalid_params`、
/// 範囲の下端か全ページの大きさの上限超えは `too_large` で、どれも続くビューポートの撮影を変えない。
#[test]
fn render9_load_page_clip_matches_full_page() {
    use serde_json::{Value, json};
    let (port, srv, stop) = serve_http_with(CLIP_BODY, false);
    let mut h = spawn(&["--stdio"]);
    let _hello = h.recv();
    let mut id = 0;
    load_page(&mut h, &mut id, &format!("http://127.0.0.1:{port}/clip"));
    let clip = |x: f64, y: f64, width: f64, height: f64| -> Value {
        json!({"clip": {"x": x, "y": y, "width": width, "height": height}})
    };
    let r = request_with(&mut h, &mut id, "screenshot", &json!({"full_page": true}));
    let full = png_of(&r);
    assert_eq!((full.width(), full.height()), (1280, 2000), "{r}");
    assert!(
        is_green(full.get_pixel(640, 1980).0),
        "fixed bar at the bottom"
    );
    for (x, y, w, h_) in [
        (0, 0, 1280, 800),
        (10, 20, 100, 50),
        (0, 1500, 200, 100),
        (0, 1960, 1280, 40),
        (1270, 1590, 10, 10),
    ] {
        let params = clip(f64::from(x), f64::from(y), f64::from(w), f64::from(h_));
        let r = request_with(&mut h, &mut id, "screenshot", &params);
        let img = png_of(&r);
        let want = image::imageops::crop_imm(&full, x, y, w, h_).to_image();
        assert_eq!((img.width(), img.height()), (w, h_), "{params}");
        let differ = img
            .pixels()
            .zip(want.pixels())
            .filter(|(a, b)| a != b)
            .count();
        assert_eq!(differ, 0, "{params}: pixels differ from the full page");
    }
    for (params, kind) in [
        (clip(-1.0, 0.0, 10.0, 10.0), "invalid_params"),
        (clip(0.0, -1.0, 10.0, 10.0), "invalid_params"),
        (clip(1271.0, 0.0, 10.0, 10.0), "invalid_params"),
        (clip(0.0, 1991.0, 10.0, 10.0), "invalid_params"),
        (clip(0.0, 16_384.0, 10.0, 1.0), "too_large"),
        (clip(0.0, 0.0, 0.0, 10.0), "not_actionable"),
    ] {
        let r = request_with(&mut h, &mut id, "screenshot", &params);
        assert_eq!(r["error"]["kind"], kind, "{params}: {r}");
        let r = request_with(&mut h, &mut id, "screenshot", &json!({}));
        assert_eq!(
            (&r["result"]["width"], &r["result"]["height"]),
            (&json!(1280), &json!(800)),
            "{r}"
        );
    }
    // 全ページが上限（高さ 16384）を超える文書は、範囲が上端にあっても描画先を伸ばさずに断る。
    load_page(
        &mut h,
        &mut id,
        &format!("http://127.0.0.1:{port}/clip?20000"),
    );
    let r = request_with(
        &mut h,
        &mut id,
        "screenshot",
        &clip(10.0, 20.0, 100.0, 50.0),
    );
    assert_eq!(r["error"]["kind"], "too_large", "{r}");
    let r = request_with(&mut h, &mut id, "screenshot", &json!({}));
    assert_eq!(r["result"]["height"], json!(800), "{r}");
    // `#low` へスクロールしたページは、文書の座標で撮れないため断る。
    load_page(
        &mut h,
        &mut id,
        &format!("http://127.0.0.1:{port}/clip#low"),
    );
    let r = request_with(
        &mut h,
        &mut id,
        "screenshot",
        &clip(0.0, 1500.0, 200.0, 100.0),
    );
    assert_eq!(
        r["error"],
        json!({"kind": "invalid_state", "message": "Cannot capture a clip after the page has scrolled."}),
        "{r}"
    );
    finish_host(h, id + 1);
    let _ = stop.send(());
    let _ = srv.join();
}

/// RENDER-9・#1951: 操作モードのページは範囲の撮影を断り、描画先を変えない。
#[test]
fn interactive_screenshot_refuses_clip() {
    use serde_json::json;
    let (l, port) = bind_loopback();
    let mut m = std::collections::HashMap::new();
    m.insert(
        "/c".to_owned(),
        ("text/html", ELEMENT_BODY.as_bytes().to_vec()),
    );
    let _stop = serve_routes(l, std::sync::Arc::new(m));
    let (proxy, _pstop) = serve_forwarding_proxy();
    let (mut h, mut id, _) = interactive_page(&format!("http://127.0.0.1:{port}/c"), proxy);
    let clip = json!({"clip": {"x": 10, "y": 20, "width": 100, "height": 50}});
    let r = request_with(&mut h, &mut id, "screenshot", &clip);
    assert_eq!(
        r["error"],
        json!({"kind": "invalid_state", "message": "Cannot capture a clip of an interactive page."}),
        "{r}"
    );
    let r = request_with(&mut h, &mut id, "screenshot", &json!({}));
    assert_eq!(
        (&r["result"]["width"], &r["result"]["height"]),
        (&json!(1280), &json!(800)),
        "{r}"
    );
    finish_host(h, id + 1);
}

/// ページから見える大きさ（`innerWidth`・`screen.*`）を、それぞれ同じ幅・高さの箱にする fixture。
const SCREEN_BODY: &str = "<html><head><title>screen</title></head><body style=\"margin:0\">\
<div id=\"inner\" style=\"position:fixed\"></div><div id=\"screen\" style=\"position:fixed\"></div>\
<div id=\"avail\" style=\"position:fixed\"></div><script>\
for (const [id, w, h] of [[\"inner\", innerWidth, innerHeight], [\"screen\", screen.width, screen.height], \
[\"avail\", screen.availWidth, screen.availHeight]]) { const e = document.getElementById(id); \
e.style.width = w + \"px\"; e.style.height = h + \"px\"; }</script></body></html>";

/// RENDER-8・SEC-2・TASK-133・MS-12: CDP で受ける 2 組の大きさ（Playwright 1280x720・Puppeteer 800x600。決定記録
/// 2026-11-25-device-metrics-exception）で、ページから見える `innerWidth`・`screen.*` が実描画と一致する。
#[test]
fn render8_screen_matches_viewport_for_client_defaults() {
    use serde_json::{Value, json};
    let (port, srv, stop) = serve_http_with(SCREEN_BODY, false);
    for (w, h) in [(1280u32, 720u32), (800, 600)] {
        let mut host = spawn(&["--stdio"]);
        let _hello = host.recv();
        let mut id = 0;
        let mut call = |method: &str, params: Value| -> Value {
            id += 1;
            host.send(&json!({"v": 1, "id": id, "method": method, "params": params}).to_string());
            serde_json::from_str(&host.recv()).unwrap()
        };
        let size = json!({"width": w, "height": h});
        assert_eq!(call("set_viewport", size)["result"], json!({}));
        let load = json!({"url": format!("http://127.0.0.1:{port}/screen"), "timeout_ms": 20_000});
        assert!(call("load", load)["result"].is_object());
        let r = call("screenshot", json!({}));
        assert_eq!(
            (&r["result"]["width"], &r["result"]["height"]),
            (&json!(w), &json!(h)),
            "{r}"
        );
        for sel in ["#inner", "#screen", "#avail"] {
            let r = call("bounding_box", json!({"selector": sel}));
            let got = (&r["result"]["width"], &r["result"]["height"]);
            let want = (&json!(f64::from(w)), &json!(f64::from(h)));
            assert_eq!(got, want, "{w}x{h} {sel}: {r}");
        }
        assert_eq!(call("shutdown", json!({}))["result"], json!({}));
        let (code, _, stderr) = host.finish();
        assert_eq!(code, Some(0), "stderr: {stderr}");
    }
    let _ = stop.send(());
    let _ = srv.join();
}

/// RENDER-3: 既知の表示・非表示要素に対し正しい可視性と理由を返す。引用符を含むセレクタは
/// データとして解釈され、不正・制御文字は invalid_params、一致なしは not_found。
#[test]
fn visibility_reports_known_states_after_load() {
    let (port, srv, stop) = serve_http_with(VIS_BODY, false);
    let closed_port = closed_port();
    let mut h = spawn(&["--stdio"]);
    let _hello = h.recv();

    let vis = |id: u64, selector_json: &str| {
        format!(
            r#"{{"v":1,"id":{id},"method":"visibility","params":{{"selector":{selector_json}}}}}"#
        )
    };
    h.send(&vis(1, r##""#shown""##));
    assert_eq!(
        h.recv(),
        r#"{"v":1,"id":1,"error":{"kind":"not_loaded","message":"No page is loaded."}}"#
    );

    h.send(&load_req(
        2,
        &format!("http://127.0.0.1:{port}/vis"),
        20_000,
    ));
    let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    assert!(r["result"].is_object(), "{r}");

    let visible = |id: u64| format!(r#"{{"v":1,"id":{id},"result":{{"visible":true}}}}"#);
    let hidden = |id: u64, reason: &str| {
        format!(r#"{{"v":1,"id":{id},"result":{{"visible":false,"reason":"{reason}"}}}}"#)
    };
    let cases: [(&str, String); 7] = [
        (r##""#shown""##, visible(10)),
        (r##""#none""##, hidden(11, "display_none")),
        (r##""#child""##, hidden(12, "display_none")),
        (r##""#vh""##, hidden(13, "visibility_hidden")),
        (r##""#zero""##, hidden(14, "zero_size")),
        (r##""#off""##, hidden(15, "offscreen")),
        (r#""div[data-k=\"x'y\"]""#, visible(16)),
    ];
    for (i, (sel, expected)) in cases.iter().enumerate() {
        h.send(&vis(10 + i as u64, sel));
        assert_eq!(&h.recv(), expected, "selector {sel}");
    }
    h.send(&vis(20, r##""#missing""##));
    assert_eq!(
        h.recv(),
        r#"{"v":1,"id":20,"error":{"kind":"not_found","message":"No element matches the selector."}}"#
    );
    for (id, sel) in [(21, r#""[[""#), (22, r#""a\u0001""#)] {
        h.send(&vis(id, sel));
        assert_eq!(
            h.recv(),
            format!(
                r#"{{"v":1,"id":{id},"error":{{"kind":"invalid_params","message":"Invalid parameters."}}}}"#
            ),
            "selector {sel}"
        );
    }

    // load 失敗後は前ページの結果を返さない。
    h.send(&load_req(
        30,
        &format!("http://127.0.0.1:{closed_port}/"),
        20_000,
    ));
    let _ = h.recv();
    h.send(&vis(31, r##""#shown""##));
    assert_eq!(
        h.recv(),
        r#"{"v":1,"id":31,"error":{"kind":"not_loaded","message":"No page is loaded."}}"#
    );

    h.send(r#"{"v":1,"id":32,"method":"shutdown"}"#);
    assert_eq!(h.recv(), r#"{"v":1,"id":32,"result":{}}"#);
    let (code, rest, stderr) = h.finish();
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert_eq!(rest, 0, "stdout must contain frames only");
    assert!(
        !stderr.contains("data-k") && !stderr.contains("missing") && !stderr.contains("127.0.0.1"),
        "{stderr}"
    );

    let _ = stop.send(());
    let _ = srv.join();
}

/// RENDER-3・RENDER-5（TASK-38）: IntersectionObserver が公開され、load 後に
/// コールバックが意味のある entry で呼ばれる。servo 0.7.0 で上流のハング修正（servo/servo#47693）を
/// 取り込んだため有効にしている（0.6.0 ではハングした）。ホストに JS 評価メソッドは無いため、
/// ページ JS の副作用を `visibility` で観測する。外部ネットワークへは出ない。
#[test]
fn intersection_observer_is_exposed_and_fires_after_load() {
    let (port, srv, stop) = serve_http_with(IO_BODY, false);
    let mut h = spawn(&["--stdio"]);
    let _hello = h.recv();

    h.send(&load_req(1, &format!("http://127.0.0.1:{port}/io"), 20_000));
    let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    assert!(r["result"].is_object(), "{r}");

    let vis = |id: u64, sel: &str| {
        format!(r#"{{"v":1,"id":{id},"method":"visibility","params":{{"selector":"{sel}"}}}}"#)
    };
    h.send(&vis(2, "#exposed"));
    assert_eq!(h.recv(), r#"{"v":1,"id":2,"result":{"visible":true}}"#);

    // コールバックは update the rendering 後に呼ばれるため、有限回だけ再試行する。
    let mut last = String::new();
    for i in 0..20u64 {
        let id = 10 + i;
        h.send(&vis(id, "#fired"));
        last = h.recv();
        if last == format!(r#"{{"v":1,"id":{id},"result":{{"visible":true}}}}"#) {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    assert!(
        last.ends_with(r#""result":{"visible":true}}"#),
        "IntersectionObserver callback did not fire: {last}"
    );

    h.send(r#"{"v":1,"id":99,"method":"shutdown"}"#);
    assert_eq!(h.recv(), r#"{"v":1,"id":99,"result":{}}"#);
    let (code, rest, stderr) = h.finish();
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert_eq!(rest, 0, "stdout must contain frames only");
    assert!(!stderr.contains("127.0.0.1"), "{stderr}");

    let _ = stop.send(());
    let _ = srv.join();
}

/// RENDER-3（TASK-38.5）: 既知のレイアウトの要素に対し正しい境界ボックスを返す。
/// 描画されない要素は (0,0,0,0)、引用符を含むセレクタはデータとして解釈され、不正・制御文字は
/// invalid_params、一致なしは not_found。
#[test]
fn bounding_box_reports_known_layout_after_load() {
    let (port, srv, stop) = serve_http_with(BOX_BODY, false);
    let closed_port = closed_port();
    let mut h = spawn(&["--stdio"]);
    let _hello = h.recv();

    let req = |id: u64, selector_json: &str| {
        format!(
            r#"{{"v":1,"id":{id},"method":"bounding_box","params":{{"selector":{selector_json}}}}}"#
        )
    };
    h.send(&req(1, r##""#abs""##));
    assert_eq!(
        h.recv(),
        r#"{"v":1,"id":1,"error":{"kind":"not_loaded","message":"No page is loaded."}}"#
    );

    h.send(&load_req(
        2,
        &format!("http://127.0.0.1:{port}/box"),
        20_000,
    ));
    let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    assert!(r["result"].is_object(), "{r}");

    let cases: [(&str, [f64; 4]); 5] = [
        (r##""#abs""##, [10.0, 20.0, 30.0, 40.0]),
        (r##""#frac""##, [5.5, 7.25, 12.5, 3.75]),
        (r##""#off""##, [0.0, -1000.0, 50.0, 50.0]),
        (r##""#none""##, [0.0, 0.0, 0.0, 0.0]),
        (r#""div[data-k=\"x'y\"]""#, [100.0, 200.0, 60.0, 70.0]),
    ];
    for (i, (sel, expected)) in cases.iter().enumerate() {
        let id = 10 + i as u64;
        h.send(&req(id, sel));
        let v: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
        assert!(v.get("error").is_none(), "selector {sel}: {v}");
        let result = v["result"].as_object().expect("result object");
        let mut keys: Vec<&str> = result.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["height", "width", "x", "y"], "selector {sel}");
        let got = [
            result["x"].as_f64().unwrap(),
            result["y"].as_f64().unwrap(),
            result["width"].as_f64().unwrap(),
            result["height"].as_f64().unwrap(),
        ];
        assert_eq!(&got, expected, "selector {sel}");
    }
    h.send(&req(20, r##""#missing""##));
    assert_eq!(
        h.recv(),
        r#"{"v":1,"id":20,"error":{"kind":"not_found","message":"No element matches the selector."}}"#
    );
    for (id, sel) in [(21, r#""[[""#), (22, r#""a\u0001""#)] {
        h.send(&req(id, sel));
        assert_eq!(
            h.recv(),
            format!(
                r#"{{"v":1,"id":{id},"error":{{"kind":"invalid_params","message":"Invalid parameters."}}}}"#
            ),
            "selector {sel}"
        );
    }

    // load 失敗後は前ページの結果を返さない。
    h.send(&load_req(
        30,
        &format!("http://127.0.0.1:{closed_port}/"),
        20_000,
    ));
    let _ = h.recv();
    h.send(&req(31, r##""#abs""##));
    assert_eq!(
        h.recv(),
        r#"{"v":1,"id":31,"error":{"kind":"not_loaded","message":"No page is loaded."}}"#
    );

    h.send(r#"{"v":1,"id":32,"method":"shutdown"}"#);
    assert_eq!(h.recv(), r#"{"v":1,"id":32,"result":{}}"#);
    let (code, rest, stderr) = h.finish();
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert_eq!(rest, 0, "stdout must contain frames only");
    assert!(
        !stderr.contains("data-k") && !stderr.contains("missing") && !stderr.contains("127.0.0.1"),
        "{stderr}"
    );

    let _ = stop.send(());
    let _ = srv.join();
}

#[test]
fn protocol_violations_exit_with_code_2() {
    for bad in [
        0u32.to_le_bytes().to_vec(),
        65_537u32.to_le_bytes().to_vec(),
        {
            let mut v = 7u32.to_le_bytes().to_vec();
            v.extend_from_slice(b"{\"v\":1,");
            v
        },
    ] {
        let mut h = spawn(&["--stdio"]);
        let _hello = h.recv();
        h.send_raw(&bad);
        let (code, rest, stderr) = h.finish();
        assert_eq!(code, Some(2), "stderr: {stderr}");
        assert_eq!(rest, 0, "no response expected");
    }
}

#[test]
fn closing_stdin_at_frame_boundary_exits_zero() {
    let mut h = spawn(&["--stdio"]);
    let _hello = h.recv();
    let (code, _, stderr) = h.finish();
    assert_eq!(code, Some(0), "stderr: {stderr}");
}

#[test]
fn stdio_rejects_extra_arguments() {
    let h = spawn(&["--stdio", "extra"]);
    let (code, _, stderr) = h.finish();
    assert_eq!(code, Some(1));
    assert!(stderr.contains("supports only --version, --selftest and --stdio"));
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

/// 接続拒否になるループバックのポート番号を返す（`RENDER-3`・`RENDER-4`・`REPAIR-5`）。
///
/// `:0` で取って閉じる方式では、同じバイナリで並行する `serve_http_with`（`:0`）に同じ番号が
/// 再割り当てされたり自己接続が成立したりして、load が成功してしまう。エフェメラル範囲の外の
/// ポートを bind して閉じれば、`:0` からは再割り当てされない。
fn closed_port() -> u16 {
    let l = bind_non_ephemeral_loopback();
    l.local_addr().expect("addr").port()
}

/// RENDER-3・REPAIR-5: 接続拒否用ポートはエフェメラル範囲の外にあり、
/// 閉じた後に `:0` bind へ再割り当てされない。
#[test]
fn closed_port_is_outside_ephemeral_range_and_not_reassigned() {
    let (lo, hi) = ephemeral_port_range();
    let l = bind_non_ephemeral_loopback();
    let port = u32::from(l.local_addr().expect("addr").port());
    assert!(port < lo || port > hi, "port {port} is inside {lo}-{hi}");
    drop(l);
    let held: Vec<TcpListener> = (0..100)
        .map(|_| TcpListener::bind("127.0.0.1:0").expect("bind"))
        .collect();
    assert!(
        held.iter()
            .all(|l| u32::from(l.local_addr().expect("addr").port()) != port),
        "port {port} was reassigned to a :0 bind"
    );
}

/// hello を受けて shutdown し、終了コード 0 と stdout がフレームのみであることを確かめる。
fn assert_starts_and_shuts_down(args: &[&str]) {
    let mut h = spawn(args);
    let hello: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    assert_eq!(hello["event"], "hello", "args: {args:?}");
    h.send(r#"{"v":1,"id":1,"method":"shutdown"}"#);
    assert_eq!(h.recv(), r#"{"v":1,"id":1,"result":{}}"#);
    let (code, rest, stderr) = h.finish();
    assert_eq!(code, Some(0), "args: {args:?} stderr: {stderr}");
    assert_eq!(rest, 0, "stdout must contain frames only");
}

/// RENDER-3・SEC-2: egress 引数つきでも hello を出し、shutdown で 0 終了する。
#[test]
fn egress_arguments_are_accepted() {
    let port = closed_port().to_string();
    assert_starts_and_shuts_down(&["--stdio", "--egress-proxy-port", &port]);
}

#[cfg(unix)]
#[test]
fn egress_relay_uds_argument_is_accepted() {
    // 中継は bind するだけで UDS へは接続しない（接続は Servo の通信時）ため、不在のパスでよい。
    assert_starts_and_shuts_down(&["--stdio", "--egress-relay-uds", "/nonexistent/proxy.sock"]);
}

/// RENDER-3・SEC-2: 不正な egress 引数は失敗終了（コード 1）し、フレームを出さない。
#[test]
fn invalid_egress_arguments_are_rejected_without_frames() {
    for args in [
        &["--stdio", "--egress-proxy-port"][..],
        &["--stdio", "--egress-proxy-port", "0"],
        &["--stdio", "--egress-proxy-port", "65536"],
        &[
            "--stdio",
            "--egress-proxy-port",
            "80",
            "--egress-relay-uds",
            "/a",
        ],
        &["--stdio", "--egress-relay-uds", "rel.sock"],
        &["--stdio", "--egress-relay-uds", "/a/../b.sock"],
        &["--stdio", "--bogus", "1"],
    ] {
        let h = spawn(args);
        let (code, rest, stderr) = h.finish();
        assert_eq!(code, Some(1), "args: {args:?} stderr: {stderr}");
        assert_eq!(rest, 0, "args: {args:?}: no frames expected");
        assert!(stderr.starts_with("error: "), "stderr: {stderr}");
    }
}
/// 受けた接続の先頭行（リクエストライン）を記録する偽 proxy。すべてのリクエストに 502 で答える
/// （CONNECT でも絶対形式 GET でも読み込みは失敗する。成功扱いにしない）。
/// 戻り値は (ポート, スレッド, 停止通知, 記録した先頭行)。
#[allow(clippy::type_complexity)]
fn serve_recording_proxy() -> (
    u16,
    std::thread::JoinHandle<()>,
    mpsc::Sender<()>,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    listener.set_nonblocking(true).expect("nonblocking");
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = std::sync::Arc::clone(&lines);
    let handle = std::thread::spawn(move || {
        while stop_rx.try_recv().is_err() {
            match listener.accept() {
                Ok((mut conn, _)) => {
                    let _ = conn.set_nonblocking(false);
                    let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut buf = [0u8; 4096];
                    let n = conn.read(&mut buf).unwrap_or(0);
                    let head = String::from_utf8_lossy(buf.get(..n).unwrap_or(&[]));
                    let first = head.lines().next().unwrap_or("").to_string();
                    if let Ok(mut v) = seen.lock() {
                        v.push(first);
                    }
                    let resp = "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = conn.write_all(resp.as_bytes());
                }
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    });
    (port, handle, stop_tx, lines)
}

/// RENDER-3・SEC-2: `--egress-proxy-port` で指定した proxy を Servo の通信が実際に通る。
/// 解決できないホスト宛て（`.invalid`）の読み込みが、直接のホスト解決ではなく proxy への
/// CONNECT として届くことで、引数から proxy pref までの受け渡しと CONNECT プロキシとの互換性を
/// 確かめる（proxy は 502 で拒否するため読み込み自体は失敗する）。外部ネットワークへは出ない。
#[test]
fn load_goes_through_the_egress_proxy() {
    let (proxy_port, srv, stop, lines) = serve_recording_proxy();
    let port = proxy_port.to_string();
    let mut h = spawn(&["--stdio", "--egress-proxy-port", &port]);
    let _hello = h.recv();

    for (id, url) in [
        (1, "https://egress-target.invalid/"),
        (2, "http://egress-plain.invalid/page"),
    ] {
        h.send(&load_req(id, url, 20_000));
        let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
        assert_eq!(r["id"], id, "{r}");
        assert_eq!(r["error"]["kind"], "load_failed", "{r}");
    }

    h.send(r#"{"v":1,"id":3,"method":"shutdown"}"#);
    assert_eq!(h.recv(), r#"{"v":1,"id":3,"result":{}}"#);
    let (code, rest, stderr) = h.finish();
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert_eq!(rest, 0, "stdout must contain frames only");

    let _ = stop.send(());
    let _ = srv.join();
    let seen = lines.lock().unwrap().clone();
    // https は CONNECT host:443。平文 http は Servo が HTTPS へ昇格するか否かで形が変わるため、
    // 絶対形式 GET・CONNECT :80・CONNECT :443 のいずれかが当該ホスト宛てで届けば proxy 経由とみなす。
    let accepts = |host: &str, l: &str| {
        l.starts_with(&format!("CONNECT {host}:443 "))
            || l.starts_with(&format!("CONNECT {host}:80 "))
            || l.starts_with(&format!("GET http://{host}/"))
    };
    for host in ["egress-target.invalid", "egress-plain.invalid"] {
        assert!(seen.iter().any(|l| accepts(host, l)), "proxy saw: {seen:?}");
    }
    assert!(
        seen.iter()
            .any(|l| l.starts_with("CONNECT egress-target.invalid:443 ")),
        "https must be CONNECT :443, proxy saw: {seen:?}"
    );
}

// ---- 読み込み先の許可リスト（RENDER-3・SEC-2） ----

type Routes = std::sync::Arc<std::collections::HashMap<String, (&'static str, Vec<u8>)>>;

/// ループバックの待ち受けを先に作る（ページ内の URL に使うポートを、ルート登録の前に確定するため）。
fn bind_loopback() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    (listener, port)
}

/// パス別に固定応答を返すループバックサーバー（接続ごとにスレッドで処理）。
/// 種別が [`REDIRECT`] なら本文を `Location` にした 302、[`REFRESH`] なら本文を `Refresh` ヘッダの
/// 移動先にした空の 200 を返す（RENDER-10 の遷移経路の試験用）。
fn serve_routes(listener: TcpListener, routes: Routes) -> mpsc::Sender<()> {
    listener.set_nonblocking(true).expect("nonblocking");
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        while stop_rx.try_recv().is_err() {
            match listener.accept() {
                Ok((mut conn, _)) => {
                    let routes = routes.clone();
                    std::thread::spawn(move || {
                        let _ = conn.set_nonblocking(false);
                        let mut buf = [0u8; 4096];
                        let n = conn.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req.split(' ').nth(1).unwrap_or("/");
                        let (ct, body) = routes
                            .get(path)
                            .cloned()
                            .unwrap_or(("text/plain", b"nf".to_vec()));
                        if ct == STEP {
                            // テストが [`STEPS_OPENED`] を本文の数まで進めるまで応答しない（上限つき）。
                            let n: usize =
                                String::from_utf8_lossy(&body).parse().unwrap_or(usize::MAX);
                            let until = std::time::Instant::now() + Duration::from_secs(30);
                            while STEPS_OPENED.load(std::sync::atomic::Ordering::SeqCst) < n
                                && std::time::Instant::now() < until
                            {
                                std::thread::sleep(Duration::from_millis(20));
                            }
                        }
                        if ct == SLOW_HTML {
                            if let Ok(mut at) = SLOW_ARRIVED.lock() {
                                at.get_or_insert_with(std::time::Instant::now);
                            }
                            // テストが解放するまで応答しない（上限つき。解放し忘れでスレッドを残さない）。
                            let until = std::time::Instant::now() + Duration::from_secs(30);
                            while !SLOW_RELEASE.load(std::sync::atomic::Ordering::SeqCst)
                                && std::time::Instant::now() < until
                            {
                                std::thread::sleep(Duration::from_millis(20));
                            }
                        }
                        let to = String::from_utf8_lossy(&body);
                        let (head, body) = match ct {
                            REDIRECT => (
                                format!(
                                    "HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                ),
                                Vec::new(),
                            ),
                            REFRESH => (
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nRefresh: 0;url={to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                ),
                                Vec::new(),
                            ),
                            _ => (
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    if ct == SLOW_HTML || ct == HEAD_FIRST_HTML {
                                        "text/html"
                                    } else if ct == STEP {
                                        "text/plain"
                                    } else {
                                        ct
                                    },
                                    body.len()
                                ),
                                body,
                            ),
                        };
                        let _ = conn.write_all(head.as_bytes());
                        if ct == HEAD_FIRST_HTML {
                            // ヘッダだけを先に届け、本文はテストが解放するまで書かない（上限つき。解放し忘れでスレッドを
                            // 残さない）。
                            let _ = conn.flush();
                            let until = std::time::Instant::now() + Duration::from_secs(30);
                            while !HEAD_FIRST_RELEASE.load(std::sync::atomic::Ordering::SeqCst)
                                && std::time::Instant::now() < until
                            {
                                std::thread::sleep(Duration::from_millis(20));
                            }
                        }
                        let _ = conn.write_all(&body);
                    });
                }
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    });
    stop_tx
}

/// [`serve_routes`] の擬似種別: 302 で本文の URL へ移す。
const REDIRECT: &str = "redirect";
/// [`serve_routes`] の擬似種別: `Refresh` ヘッダで本文の URL へ移す。
const REFRESH: &str = "refresh";
/// [`serve_routes`] の擬似種別: [`SLOW_RELEASE`] が立つまで応答を止め、その後に本文を `text/html` で返す（`act` の遷移の
/// 待ちの打ち切りの試験用。実時間の差に頼らず「遷移の完了前に `act` が戻る」ことを確かめる）。
const SLOW_HTML: &str = "slow-html";
/// [`SLOW_HTML`] の応答を解放する。使うのは `interactive_act_edge_paths` だけ。
static SLOW_RELEASE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// [`SLOW_HTML`] の要求が最初に届いた時刻（遷移が始まった時刻の近似。クリックの処理の時間を測定から外す）。
static SLOW_ARRIVED: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
/// [`serve_routes`] の擬似種別: ヘッダを書き、[`HEAD_FIRST_RELEASE`] が立つまで本文（`text/html`）を書かない
/// （ヘッダと本文の間の `dom_snapshot` の試験用）。[`SLOW_HTML`] とは合図を分ける（別の試験と干渉させない）。
const HEAD_FIRST_HTML: &str = "head-first-html";
/// [`HEAD_FIRST_HTML`] の本文を解放する。使うのは `interactive_snapshot_between_headers_and_body` だけ。
static HEAD_FIRST_RELEASE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// [`serve_routes`] の擬似種別: [`STEPS_OPENED`] が本文の数（`b"1"` など）以上になるまで応答を止める。ページの
/// 移り変わりを時刻でなくテストの合図で進める（`interactive_dom_snapshot_follows_document_changes` だけが使う）。
const STEP: &str = "step";
/// [`STEP`] の応答を本文の数まで解放する。
static STEPS_OPENED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
const RED_HTML: &str = "<body style=\"margin:0;background:#f00\">";
const RED_SVG: &str = "<svg xmlns='http://www.w3.org/2000/svg' width='200' height='200'><rect width='200' height='200' fill='red'/></svg>";
const RED_CSS: &str = "#t{background:#f00}";
const RED_JS: &str = "document.getElementById('t').style.background='#f00'";
const RED_WORKER_JS: &str = "postMessage('red')";
const BODY_MARK: &str = "DISALLOWED_BODY";
const DATA_RED_HTML: &str =
    "data:text/html,%3Cbody%20style%3D%22margin%3A0%3Bbackground%3A%23f00%22%3E";
/// ページ側で対象 `#t` を赤くする JS 式。
const PAINT: &str = "document.getElementById('t').style.background='#f00'";

/// 同じ内容を http（ルート）と file（一時ディレクトリ）の両方で提供する資源。
const FIXTURES: [(&str, &str, &str); 6] = [
    ("red.html", "text/html", RED_HTML),
    ("red.svg", "image/svg+xml", RED_SVG),
    ("red.css", "text/css", RED_CSS),
    ("red.js", "text/javascript", RED_JS),
    ("red.worker.js", "text/javascript", RED_WORKER_JS),
    ("red.txt", "text/plain", BODY_MARK),
];

/// 資源を一時ディレクトリへ書き、http 用のルートの初期値を返す。
fn fixtures(
    tag: &str,
) -> (
    std::path::PathBuf,
    std::collections::HashMap<String, (&'static str, Vec<u8>)>,
) {
    let dir = std::env::temp_dir().join(format!("fandhe_{tag}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let mut routes = std::collections::HashMap::new();
    for (n, ct, body) in FIXTURES {
        std::fs::write(dir.join(n), body).expect("write");
        routes.insert(format!("/{n}"), (ct, body.as_bytes().to_vec()));
    }
    (dir, routes)
}

/// 対象 `#t`（x=440）と対照 2 つ（x=0 の http iframe・x=220 の data: iframe）を並べたページ。
fn page(base: &str, head: &str, target: &str, script: &str) -> String {
    let style = "iframe,#t,img{position:absolute;top:0;width:200px;height:200px;border:0;margin:0}";
    let ctl = format!(
        "<iframe style=\"left:0\" src=\"{base}/red.html\"></iframe><iframe style=\"left:220px\" src=\"{DATA_RED_HTML}\"></iframe>"
    );
    format!(
        "<html><head><style>{style}</style>{head}</head><body style=\"margin:0\">{ctl}{target}<script>{script}</script></body></html>"
    )
}

/// 矩形内で条件を満たす画素の割合。
fn fraction(img: &image::RgbaImage, x0: u32, w: u32, pred: fn([u8; 4]) -> bool) -> f32 {
    let mut n = 0u32;
    for y in 0..200 {
        for x in x0..x0 + w {
            if pred(img.get_pixel(x, y).0) {
                n += 1;
            }
        }
    }
    n as f32 / (200 * w) as f32
}

fn is_red(p: [u8; 4]) -> bool {
    p[0] > 200 && p[1] < 60 && p[2] < 60
}

fn is_green(p: [u8; 4]) -> bool {
    p[0] < 60 && p[1] > 200 && p[2] < 60
}

fn red_fraction(img: &image::RgbaImage, x0: u32, w: u32) -> f32 {
    fraction(img, x0, w, is_red)
}

fn file_url(path: &std::path::Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    if s.starts_with('/') {
        format!("file://{s}")
    } else {
        format!("file:///{s}")
    }
}

/// 要求 id を進めながら `load` を送り、結果が成功であることを確かめる。
fn load_page(h: &mut Host, id: &mut u64, url: &str) {
    *id += 1;
    h.send(&load_req(*id, url, 30_000));
    let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    assert!(r["result"].is_object(), "{r}");
}

fn shoot(h: &mut Host, id: &mut u64) -> image::RgbaImage {
    *id += 1;
    h.send(&format!(r#"{{"v":1,"id":{id},"method":"screenshot"}}"#));
    let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    let png = decode_b64(r["result"]["data_base64"].as_str().expect("png"));
    image::load_from_memory(&png).expect("png").to_rgba8()
}

/// 条件を満たすまで撮り直す（期限は 10 秒。超過時は最後の画像を返し、判定は呼び出し側の assert に任せる）。
/// 画像と、条件を満たすまでにかかった時間を返す。
fn poll_shot(
    h: &mut Host,
    id: &mut u64,
    done: impl Fn(&image::RgbaImage) -> bool,
) -> (image::RgbaImage, Duration) {
    let start = Instant::now();
    loop {
        let img = shoot(h, id);
        if done(&img) || start.elapsed() > Duration::from_secs(10) {
            return (img, start.elapsed());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn finish_host(mut h: Host, id: u64) {
    h.send(&format!(r#"{{"v":1,"id":{id},"method":"shutdown"}}"#));
    let _ = h.recv();
    let (code, _, stderr) = h.finish();
    assert_eq!(code, Some(0), "stderr: {stderr}");
}

type Case = (
    &'static str,
    Box<dyn Fn(&dyn Fn(&str) -> String, &str) -> String>,
);

/// 経路ごとのページ。第 1 引数は `red.*` の URL を作る関数、第 2 引数は http サーバーの base。
/// どの経路がどの delegate を通るかは、各ケースの注記を参照（`WebViewDelegate` は `page.rs`、
/// `ServoDelegate` は `engine.rs` の `set_delegate`）。
fn cases() -> Vec<Case> {
    // 対象 `#t`（x=440）。
    let t = "<div id=t style=\"left:440px\"></div>";
    // Worker は load の後に作る。Servo 0.8.0 の内部の停止（上流の不具合）を避けるため（#1859）。
    let after_load = |js: String| format!("addEventListener('load',function(){{{js}}})");
    // blob Worker を作り、`red` を受けたら対象を赤くする。`body` は Worker 内のスクリプト（JS 式の文字列連結用）。
    let blob_worker = move |body: String| {
        after_load(format!(
            "var b=new Blob([{body}]);var w=new Worker(URL.createObjectURL(b));w.onmessage=function(){{{PAINT}}}"
        ))
    };
    vec![
        // WebViewDelegate（子フレーム）。
        (
            "iframe_initial",
            Box::new(|u, b| {
                page(
                    b,
                    "",
                    &format!(
                        "<iframe id=t style=\"left:440px\" src=\"{}\"></iframe>",
                        u("red.html")
                    ),
                    "",
                )
            }),
        ),
        (
            "iframe_js_rewrite",
            Box::new(|u, b| {
                page(
                    b,
                    "",
                    "<iframe id=t style=\"left:440px\" src=\"about:blank\"></iframe>",
                    &format!("document.getElementById('t').src='{}'", u("red.html")),
                )
            }),
        ),
        (
            "img",
            Box::new(|u, b| {
                page(
                    b,
                    "",
                    &format!("<img id=t style=\"left:440px\" src=\"{}\">", u("red.svg")),
                    "",
                )
            }),
        ),
        (
            "css_url",
            Box::new(|u, b| {
                page(
                    b,
                    "",
                    &format!(
                        "<div id=t style=\"left:440px;background:url({})\"></div>",
                        u("red.svg")
                    ),
                    "",
                )
            }),
        ),
        (
            "link_stylesheet",
            Box::new(|u, b| {
                page(
                    b,
                    &format!("<link rel=stylesheet href=\"{}\">", u("red.css")),
                    t,
                    "",
                )
            }),
        ),
        (
            "css_import",
            Box::new(|u, b| {
                page(
                    b,
                    &format!("<style>@import url({});</style>", u("red.css")),
                    t,
                    "",
                )
            }),
        ),
        (
            "script_src",
            Box::new(|u, b| {
                page(
                    b,
                    "",
                    &format!(
                        "<div id=t style=\"left:440px\"></div><script src=\"{}\"></script>",
                        u("red.js")
                    ),
                    "",
                )
            }),
        ),
        (
            "iframe_uppercase_scheme",
            Box::new(|u, b| {
                let s = u("red.html");
                let (sch, rest) = s.split_once(':').unwrap();
                page(
                    b,
                    "",
                    &format!(
                        "<iframe id=t style=\"left:440px\" src=\"{}:{rest}\"></iframe>",
                        sch.to_uppercase()
                    ),
                    "",
                )
            }),
        ),
        // 以降はページから起こす Worker・XHR 経路。実測（Servo 0.7.0）では Worker 内の要求も
        // `WebViewDelegate` を通り、`ServoDelegate` を通る経路はこのテストには無い。
        // 予防: Servo 0.7.0 が元から止めるため、検査を外しても落ちない。上流の挙動が変わったときに検出するために置く。
        (
            "worker_script",
            Box::new(move |u, b| {
                page(
                    b,
                    "",
                    t,
                    &after_load(format!(
                        "try{{var w=new Worker('{}');w.onmessage=function(){{{PAINT}}}}}catch(e){{}}",
                        u("red.worker.js")
                    )),
                )
            }),
        ),
        (
            "blob_worker_import_scripts",
            Box::new({
                let bw = blob_worker;
                move |u, b| {
                    page(
                        b,
                        "",
                        t,
                        &bw(format!("\"importScripts('{}')\"", u("red.worker.js"))),
                    )
                }
            }),
        ),
        // 予防: Servo 0.7.0 が元から止めるため、検査を外しても落ちない。上流の挙動が変わったときに検出するために置く。
        (
            "worker_fetch_cors",
            Box::new({
                let bw = blob_worker;
                move |u, b| {
                    page(
                        b,
                        "",
                        t,
                        &bw(format!(
                            "\"fetch('{}').then(function(r){{return r.text()}}).then(function(x){{if(x.indexOf('{BODY_MARK}')>=0)postMessage('red')}}).catch(function(){{}})\"",
                            u("red.txt")
                        )),
                    )
                }
            }),
        ),
        // 予防: Servo 0.7.0 が元から止めるため、検査を外しても落ちない。上流の挙動が変わったときに検出するために置く。
        (
            "worker_fetch_no_cors",
            Box::new({
                let bw = blob_worker;
                move |u, b| {
                    page(
                        b,
                        "",
                        t,
                        &bw(format!(
                            "\"fetch('{}',{{mode:'no-cors'}}).then(function(r){{return r.text()}}).then(function(x){{if(x.indexOf('{BODY_MARK}')>=0)postMessage('red')}}).catch(function(){{}})\"",
                            u("red.txt")
                        )),
                    )
                }
            }),
        ),
        // 予防: Servo 0.7.0 が元から止めるため、検査を外しても落ちない。上流の挙動が変わったときに検出するために置く。
        (
            "xhr",
            Box::new(move |u, b| {
                page(
                    b,
                    "",
                    t,
                    &format!(
                        "try{{var x=new XMLHttpRequest();x.open('GET','{}');x.onload=function(){{if(x.responseText.indexOf('{BODY_MARK}')>=0){{{PAINT}}}}};x.send()}}catch(e){{}}",
                        u("red.txt")
                    ),
                )
            }),
        ),
    ]
}

/// RENDER-3・SEC-2: 許可外 scheme（例として `file:`）を読み込み先にした各経路は空の応答で終わって何も描かれず、同じページの http・data: の
/// 対照と、同じ経路の http 版は赤く描かれる（対照が赤いので、読み込み完了後に撮れていることも保証する）。
/// 撮影は条件を満たすまで撮り直す。file 版は、同じ経路の http 版が赤くなるまでにかかった時間
/// （下限 300ms）だけ、対照が赤くなった後も待ってから最終判定の画像を撮る。
#[test]
fn load_allowlist_rejects_disallowed_scheme() {
    let (dir, mut routes) = fixtures("allowlist");
    let (listener, port) = bind_loopback();
    let base = format!("http://127.0.0.1:{port}");

    // 経路 × (http, file) のページを 1 つのサーバーへ登録する。
    let cases = cases();
    for (name, build) in &cases {
        for kind in ["http", "file"] {
            let u: Box<dyn Fn(&str) -> String> = if kind == "http" {
                let base = base.clone();
                Box::new(move |n| format!("{base}/{n}"))
            } else {
                let dir = dir.clone();
                Box::new(move |n| file_url(&dir.join(n)))
            };
            routes.insert(
                format!("/p_{name}_{kind}"),
                ("text/html", build(&*u, &base).into_bytes()),
            );
        }
    }
    let stop = serve_routes(listener, std::sync::Arc::new(routes));

    let mut h = spawn(&["--stdio"]);
    let _hello = h.recv();
    let mut id = 0;
    for (name, _) in &cases {
        let mut http_time = Duration::from_millis(300);
        for (kind, want_red) in [("http", true), ("file", false)] {
            load_page(&mut h, &mut id, &format!("{base}/p_{name}_{kind}"));
            let ctl = |i: &image::RgbaImage| {
                red_fraction(i, 0, 200) > 0.9 && red_fraction(i, 220, 200) > 0.9
            };
            let img = if want_red {
                let (img, t) = poll_shot(&mut h, &mut id, |i| {
                    ctl(i) && red_fraction(i, 440, 200) > 0.9
                });
                http_time = http_time.max(t);
                img
            } else {
                poll_shot(&mut h, &mut id, ctl);
                std::thread::sleep(http_time);
                shoot(&mut h, &mut id)
            };
            let ctl_http = red_fraction(&img, 0, 200);
            let ctl_data = red_fraction(&img, 220, 200);
            let target = red_fraction(&img, 440, 200);
            assert!(ctl_http > 0.9, "{name}/{kind}: http control {ctl_http}");
            assert!(ctl_data > 0.9, "{name}/{kind}: data control {ctl_data}");
            if want_red {
                assert!(
                    target > 0.9,
                    "{name}/{kind}: target should be red: {target}"
                );
            } else {
                assert!(
                    target < 0.01,
                    "{name}/{kind}: disallowed target unexpectedly loaded: {target}"
                );
            }
        }
    }
    finish_host(h, id + 1);
    let _ = stop.send(());
    let _ = std::fs::remove_dir_all(&dir);
}

/// RENDER-3・SEC-2・RENDER-10: 主フレームを `location` で許可外 scheme（例として `file:`）へ移しても読み込まれない。
/// 初期ページは緑。http 版は赤い全面ページへ遷移し、file 版は遷移の検査（`request_navigation`。TASK-120）が
/// 先に拒否して緑のまま残る。TASK-120 より前は、遷移が始まって読み込み先の許可リストが空の応答で白くしていた。
/// 許可リストは主フレームにも効くが、この経路では遷移の検査の後ろの二重化になる。
#[test]
fn load_allowlist_rejects_disallowed_main_frame() {
    let (dir, mut routes) = fixtures("mainframe");
    let (listener, port) = bind_loopback();
    let base = format!("http://127.0.0.1:{port}");
    for (kind, url) in [
        ("http", format!("{base}/red.html")),
        ("file", file_url(&dir.join("red.html"))),
    ] {
        routes.insert(
            format!("/p_{kind}"),
            (
                "text/html",
                format!(
                    "<html><body style=\"margin:0;background:#0f0\"><script>setTimeout(function(){{location='{url}'}},200)</script></body></html>"
                )
                .into_bytes(),
            ),
        );
    }
    let stop = serve_routes(listener, std::sync::Arc::new(routes));

    let mut h = spawn(&["--stdio"]);
    let _hello = h.recv();
    let mut id = 0;
    let mut http_time = Duration::from_millis(300);
    for kind in ["http", "file"] {
        load_page(&mut h, &mut id, &format!("{base}/p_{kind}"));
        let img = if kind == "http" {
            // 緑でなくなる（遷移が済む）まで待つ。
            let (img, t) = poll_shot(&mut h, &mut id, |i| fraction(i, 0, 200, is_green) < 0.5);
            http_time = http_time.max(t);
            img
        } else {
            // http 版が遷移を終えるまでにかかった時間と 1 秒の大きい方だけ待ってから撮る。
            std::thread::sleep(http_time.max(Duration::from_secs(1)));
            shoot(&mut h, &mut id)
        };
        let red = red_fraction(&img, 0, 200);
        if kind == "http" {
            assert!(red > 0.9, "{kind}: should navigate to red page: {red}");
        } else {
            assert!(red < 0.01, "{kind}: main frame unexpectedly loaded: {red}");
            assert!(
                fraction(&img, 0, 200, is_green) > 0.9,
                "{kind}: navigation should be denied before loading"
            );
        }
    }
    finish_host(h, id + 1);
    let _ = stop.send(());
    let _ = std::fs::remove_dir_all(&dir);
}

/// RENDER-3: ページからの WebSocket 接続はホストが拒否し、サーバーへ届かない
/// （egress 隔離ありで WebSocket が使えない挙動と揃える）。
/// ページは `WebSocket` の生成が例外なく済んだこと（または `onerror`・`onclose`）で DOM を赤くする
/// （スクリプトが実行され生成まで進んだ証明。拒否時は応答が空のためイベントは来ない）。
/// ホストの検査を外すとハンドシェイクがサーバーへ届き、`seen` が真になって失敗する（確認済み）。
#[test]
fn websocket_connections_are_refused() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    let ws = TcpListener::bind("127.0.0.1:0").expect("bind");
    let ws_port = ws.local_addr().expect("addr").port();
    ws.set_nonblocking(true).expect("nonblocking");
    let seen = Arc::new(AtomicBool::new(false));
    let seen_w = seen.clone();
    let (ws_stop_tx, ws_stop_rx) = mpsc::channel::<()>();
    let ws_thread = std::thread::spawn(move || {
        while ws_stop_rx.try_recv().is_err() {
            if let Ok((mut c, _)) = ws.accept() {
                let _ = c.set_nonblocking(false);
                let _ = c.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 4096];
                let n = c.read(&mut buf).unwrap_or(0);
                if String::from_utf8_lossy(&buf[..n])
                    .to_ascii_lowercase()
                    .contains("upgrade: websocket")
                {
                    seen_w.store(true, Ordering::SeqCst);
                }
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    });
    let html = format!(
        "<html><body style=\"margin:0\"><div id=t style=\"width:200px;height:200px;background:#0f0\"></div><script>\
         function f(){{document.getElementById('t').style.background='#f00'}}\
         try{{var s=new WebSocket('ws://127.0.0.1:{ws_port}/');s.onerror=f;s.onclose=f;f()}}catch(e){{}}</script></body></html>"
    );
    let mut routes = std::collections::HashMap::new();
    routes.insert("/ws".to_owned(), ("text/html", html.into_bytes()));
    let (listener, port) = bind_loopback();
    let stop = serve_routes(listener, Arc::new(routes));

    let mut h = spawn(&["--stdio"]);
    let _hello = h.recv();
    let mut id = 0;
    load_page(&mut h, &mut id, &format!("http://127.0.0.1:{port}/ws"));
    let (img, _) = poll_shot(&mut h, &mut id, |i| red_fraction(i, 0, 200) > 0.9);
    assert!(
        red_fraction(&img, 0, 200) > 0.9,
        "websocket attempt was not observed (no onerror/onclose)"
    );
    // 届くなら数 ms で届く。撮影の直後に取りこぼさないよう少し待つ。
    std::thread::sleep(Duration::from_millis(500));
    finish_host(h, id + 1);
    assert!(
        !seen.load(Ordering::SeqCst),
        "websocket handshake reached the server"
    );
    let _ = ws_stop_tx.send(());
    let _ = ws_thread.join();
    let _ = stop.send(());
}

/// 主フレームを `data:`・`blob:`・`file:` へ移そうとする経路と、その移動先を受け取ってページを返す関数。
/// 第 1 引数は移動先 URL（JS 文字列リテラルに入れる）。初期ページは全面が緑。
type NavCase = (&'static str, fn(&str) -> String);

/// 全面を緑にし、`script` を 200ms 後に実行するページ。
fn green_page(head: &str, script: &str) -> String {
    format!(
        "<html><head>{head}</head><body style=\"margin:0;background:#0f0\"><script>setTimeout(function(){{{script}}},200)</script></body></html>"
    )
}

/// RENDER-10 の遷移経路。`{to}` を移動先として使う。
fn nav_cases() -> Vec<NavCase> {
    vec![
        ("location", |to| green_page("", &format!("location='{to}'"))),
        ("window_open_self", |to| {
            green_page("", &format!("window.open('{to}','_self')"))
        }),
        ("top_location_from_blob_iframe", |to| {
            // blob: の iframe（読み込みは許す）の中から主フレームを移す。
            green_page(
                "",
                &format!(
                    "var b=new Blob([\"<script>top.location='{to}'<\\/script>\"],{{type:'text/html'}});\
                     var f=document.createElement('iframe');f.style.display='none';f.src=URL.createObjectURL(b);document.body.appendChild(f)"
                ),
            )
        }),
        ("target_blank", |to| {
            green_page(
                "",
                &format!(
                    "var a=document.createElement('a');a.href='{to}';a.target='_blank';document.body.appendChild(a);a.click()"
                ),
            )
        }),
        ("meta_refresh", |to| {
            green_page(
                &format!("<meta http-equiv=refresh content=\"0;url={to}\">"),
                "",
            )
        }),
        ("redirect", |_| String::new()), // 本文は使わない（/r_* の 302 を `location` で踏む）。
        ("refresh_header", |_| String::new()), // 同上（/h_* の Refresh ヘッダ）。
    ]
}

/// RENDER-10（TASK-120）: ページから始まる主フレームの遷移は、移動先が `data:`・`blob:`・`file:`
/// なら起きず、赤い移動先は描かれない。同じ経路で http の移動先へは遷移する（対照。経路が実際に
/// 動いたことと待ち時間の目安を与える）。`blob:` の移動先はページ内で作る（`location` 経路のみ）。
/// 302・`Refresh` ヘッダ・`meta refresh` の移動先の拒否は Servo 内部の制限に頼る経路で、servo の
/// 版更新で黙って変わらないよう固定する（TASK-117 の ★2 の読み替えの条件）。
/// 実測（Servo 0.7.0）: ホストの遷移の検査を外すと、`location`・`window.open(_self)`・
/// `top.location`・`meta refresh`・`Refresh` ヘッダで `data:`・`blob:` へ移れてしまう（Servo 自身は止めない）。
/// `file:` は読み込み先の許可リストが、302 の移動先は Servo の fetch が止める。`target=_blank` と別文書への
/// `history.back()` は `request_navigation` を通らない（前者は新しいウィンドウを作らず、後者は検査済みの
/// 履歴にしか戻れない）。
#[test]
fn main_frame_navigation_to_disallowed_scheme_is_blocked() {
    let (dir, mut routes) = fixtures("navscheme");
    let (listener, port) = bind_loopback();
    let base = format!("http://127.0.0.1:{port}");
    let targets = [
        ("http", format!("{base}/red.html")),
        ("data", DATA_RED_HTML.to_owned()),
        ("file", file_url(&dir.join("red.html"))),
    ];
    let cases = nav_cases();
    for (name, build) in &cases {
        for (kind, to) in &targets {
            let body = match *name {
                "redirect" => {
                    routes.insert(format!("/r_{kind}"), (REDIRECT, to.clone().into_bytes()));
                    green_page("", &format!("location='/r_{kind}'"))
                }
                "refresh_header" => {
                    routes.insert(format!("/h_{kind}"), (REFRESH, to.clone().into_bytes()));
                    green_page("", &format!("location='/h_{kind}'"))
                }
                _ => build(to),
            };
            routes.insert(
                format!("/p_{name}_{kind}"),
                ("text/html", body.into_bytes()),
            );
        }
    }
    // blob: の移動先（ページ内で赤い文書の blob URL を作って移る）。
    routes.insert(
        "/p_location_blob".to_owned(),
        (
            "text/html",
            green_page(
                "",
                &format!(
                    "location=URL.createObjectURL(new Blob(['{RED_HTML}'],{{type:'text/html'}}))"
                ),
            )
            .into_bytes(),
        ),
    );
    let stop = serve_routes(listener, std::sync::Arc::new(routes));

    let mut h = spawn(&["--stdio"]);
    let _hello = h.recv();
    let mut id = 0;
    let mut runs: Vec<(String, bool)> = Vec::new();
    for (name, _) in &cases {
        for (kind, _) in &targets {
            // 新しいウィンドウは作られない（RENDER-10 の `unsupported`）ため、主フレームは http でも移らない。
            runs.push((
                format!("{name}_{kind}"),
                *kind == "http" && *name != "target_blank",
            ));
        }
    }
    runs.push(("location_blob".to_owned(), false));
    let mut wait = Duration::from_millis(300);
    for (run, want_red) in runs {
        load_page(&mut h, &mut id, &format!("{base}/p_{run}"));
        let img = if want_red {
            let (img, t) = poll_shot(&mut h, &mut id, |i| red_fraction(i, 0, 200) > 0.9);
            wait = wait.max(t);
            img
        } else {
            // 拒否されると緑のまま、Servo が失敗させると白い空ページやエラーページになる。
            // どちらでも赤くならないことを、http 版が赤くなるまでの最長時間と 1 秒の大きい方まで見る。
            let start = Instant::now();
            loop {
                let img = shoot(&mut h, &mut id);
                if start.elapsed() > wait.max(Duration::from_secs(1)) {
                    break img;
                }
                assert!(
                    red_fraction(&img, 0, 200) < 0.01,
                    "{run}: navigated to disallowed target"
                );
                std::thread::sleep(Duration::from_millis(100));
            }
        };
        let red = red_fraction(&img, 0, 200);
        if want_red {
            assert!(
                red > 0.9,
                "{run}: control should navigate to red page: {red}"
            );
        } else {
            assert!(red < 0.01, "{run}: navigated to disallowed target: {red}");
        }
    }
    finish_host(h, id + 1);
    let _ = stop.send(());
    let _ = std::fs::remove_dir_all(&dir);
}

/// RENDER-10（TASK-120）: 主フレームの初回の `load` で 302 の移動先が `data:`・`file:` なら、移動先へは
/// 移らない（Servo 内部の制限に頼る経路の固定）。Servo 0.7.0 は `data:` への 302 を失敗にせず、元の
/// URL の空のページで止める（実測）ため、`load_failed` か「最終 URL が元の URL のまま赤く描かれない」の
/// どちらかを合格にする。http の移動先は成功し、最終 URL が移動先になる（対照）。
#[test]
fn initial_load_redirect_to_disallowed_scheme_does_not_reach_target() {
    let (dir, mut routes) = fixtures("loadredirect");
    let (listener, port) = bind_loopback();
    let base = format!("http://127.0.0.1:{port}");
    for (kind, to) in [
        ("http", format!("{base}/red.html")),
        ("data", DATA_RED_HTML.to_owned()),
        ("file", file_url(&dir.join("red.html"))),
    ] {
        routes.insert(format!("/r_{kind}"), (REDIRECT, to.into_bytes()));
    }
    let stop = serve_routes(listener, std::sync::Arc::new(routes));

    let mut h = spawn(&["--stdio"]);
    let _hello = h.recv();
    let mut id = 0;
    for kind in ["http", "data", "file"] {
        id += 1;
        let start = format!("{base}/r_{kind}");
        h.send(&load_req(id, &start, 30_000));
        let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
        if kind == "http" {
            assert_eq!(r["result"]["final_url"], format!("{base}/red.html"), "{r}");
        } else if r["error"]["kind"] != "load_failed" {
            assert_eq!(r["result"]["final_url"], start.as_str(), "{kind}: {r}");
            let red = red_fraction(&shoot(&mut h, &mut id), 0, 200);
            assert!(red < 0.01, "{kind}: redirect target rendered: {red}");
        }
    }
    finish_host(h, id + 1);
    let _ = stop.send(());
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- 操作モードの DOM の取得（RENDER-11・TASK-122） ----

/// ループバック宛てだけを転送する最小の egress プロキシ（`--interactive` は egress の指定が必須のため）。
/// CONNECT はトンネルにし、絶対形式の GET は経路形式に直して転送する。外部ネットワークへは出ない。
fn serve_forwarding_proxy() -> (u16, mpsc::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    listener.set_nonblocking(true).expect("nonblocking");
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        while stop_rx.try_recv().is_err() {
            let Ok((mut conn, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            };
            std::thread::spawn(move || {
                let _ = conn.set_nonblocking(false);
                let mut buf = vec![0u8; 65536];
                let n = conn.read(&mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let mut words = head.split(' ');
                let (method, target) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
                let (authority, rest) = if method == "CONNECT" {
                    (target.to_owned(), None)
                } else {
                    let t = target.strip_prefix("http://").unwrap_or(target);
                    let (a, p) = t.split_at(t.find('/').unwrap_or(t.len()));
                    (
                        a.to_owned(),
                        Some(head.replacen(target, if p.is_empty() { "/" } else { p }, 1)),
                    )
                };
                if !authority.starts_with("127.0.0.1:") {
                    let _ = conn.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n");
                    return;
                }
                let Ok(mut up) = std::net::TcpStream::connect(&authority) else {
                    return;
                };
                match rest {
                    None => {
                        let _ = conn.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n");
                    }
                    Some(req) => {
                        let _ = up.write_all(req.as_bytes());
                    }
                }
                let (mut a, mut b) = (conn.try_clone().unwrap(), up.try_clone().unwrap());
                let t = std::thread::spawn(move || {
                    let _ = std::io::copy(&mut a, &mut b);
                    let _ = b.shutdown(std::net::Shutdown::Write);
                });
                let _ = std::io::copy(&mut up, &mut conn);
                let _ = conn.shutdown(std::net::Shutdown::Both);
                let _ = t.join();
            });
        }
    });
    (port, stop_tx)
}

/// 操作モードのホストを起動し、hello を読む。
fn spawn_interactive(proxy_port: u16) -> (Host, serde_json::Value) {
    spawn_interactive_with_env(proxy_port, &[])
}

fn spawn_interactive_with_env(
    proxy_port: u16,
    envs: &[(&str, &std::path::Path)],
) -> (Host, serde_json::Value) {
    let port = proxy_port.to_string();
    let mut h = spawn_with_env(
        &["--stdio", "--interactive", "--egress-proxy-port", &port],
        envs,
    );
    let hello: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    (h, hello)
}

fn request(h: &mut Host, id: u64, method: &str) -> serde_json::Value {
    h.send(&format!(r#"{{"v":1,"id":{id},"method":"{method}"}}"#));
    let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    assert_eq!(r["id"], id, "{r}");
    r
}

/// `data-fandhe-n` の値を出現順に集める。
fn numbers(html: &str) -> Vec<u64> {
    html.match_indices("data-fandhe-n=\"")
        .map(|(i, m)| {
            let rest = &html[i + m.len()..];
            rest[..rest.find('"').unwrap()].parse().unwrap()
        })
        .collect()
}

/// RENDER-11・TASK-122: 番号つきの HTML・現在値・伏せる値（第 1 層）・iframe の中身の除外・ページの
/// 同名属性の無視を、実ホストで確かめる。egress の指定なしの `--interactive` は起動しない（設計 §14.1）。
#[test]
fn interactive_dom_snapshot_numbers_elements_and_redacts() {
    let (l, port) = bind_loopback();
    let mut m = std::collections::HashMap::new();
    let page = concat!(
        "<!doctype html><html><head><title>t</title></head><body>",
        "<input id=q name=q value=initial>",
        "<input id=pw type=password value=pw-attr-secret>",
        "<input id=cc autocomplete=\"section-a cc-number\" value=cc-attr-secret>",
        "<textarea id=ta>orig</textarea>",
        "<input type=checkbox id=cb>",
        "<select id=s><option value=a selected>A<option value=b>B</select>",
        "<div data-fandhe-n=\"999\" id=spoof>x</div>",
        "<iframe id=f1 srcdoc=\"<p>SRCDOC_SECRET</p>\"></iframe>",
        "<iframe id=f2 src=\"data:text/html,DATAURL_SECRET\"></iframe>",
        "<iframe id=f3 src=\"/rel\"></iframe>",
        "<object id=ob data=\"data:text/html,OBJECT_SECRET\"></object>",
        "<select id=ccm autocomplete=cc-exp-month><option value=m12 selected>12</option><option value=m01>01</option></select>",
        "<p id=e>a &lt; b &amp; c</p>",
        "<input type=radio id=rx name=size value=express checked>",
        "<constructor id=k><b>kid</b></constructor>",
        "<svg><script>if(1<2){}</script></svg>",
        "<script>",
        "document.getElementById('q').value='typed-value';",
        "document.getElementById('pw').value='typed-'+'pw';",
        "document.getElementById('ta').value='ta-value';",
        "document.getElementById('cb').checked=true;",
        "document.getElementById('s').value='b';",
        "var f=document.createElement('iframe');",
        "f.src=URL.createObjectURL(new Blob(['<p>BLOB_'+'SECRET</p>'],{type:'text/html'}));",
        "document.body.appendChild(f);",
        "</script></body></html>"
    );
    m.insert("/p".to_owned(), ("text/html", page.as_bytes().to_vec()));
    let _stop = serve_routes(l, std::sync::Arc::new(m));
    let (proxy, _pstop) = serve_forwarding_proxy();

    // egress の指定なしの --interactive はフレームを出さずに失敗する。
    let (code, rest, _) = spawn(&["--stdio", "--interactive"]).finish();
    assert_ne!(code, Some(0));
    assert_eq!(rest, 0);

    let (mut h, hello) = spawn_interactive(proxy);
    let caps = hello["data"]["capabilities"].as_array().unwrap();
    assert!(caps.contains(&serde_json::json!("dom_snapshot")), "{hello}");
    assert_eq!(
        hello["data"]["limits"]["dom_snapshot_html_bytes"],
        8_388_608
    );

    let url = format!("http://127.0.0.1:{port}/p");
    h.send(&load_req(1, &url, 30_000));
    let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    let page_id = r["result"]["page"].clone();
    assert_eq!(page_id["session"].as_str().unwrap().len(), 32, "{r}");
    assert!(page_id["doc_seq"].as_u64().unwrap() >= 1, "{r}");

    let r = request(&mut h, 2, "dom_snapshot");
    let res = &r["result"];
    let html = res["html"].as_str().unwrap_or_else(|| panic!("{r}"));
    assert_eq!(res["url"], url.as_str());
    assert_eq!(res["page"]["session"], page_id["session"]);
    assert_eq!(res["snapshot"], "s1");
    // 番号は前順の 0 起点で重複なく振られ、ページ自身の同名属性（999）は出ない。
    let ns = numbers(html);
    assert_eq!(ns, (0..ns.len() as u64).collect::<Vec<_>>());
    assert_eq!(res["element_count"], ns.len() as u64);
    assert!(
        html.starts_with("<!DOCTYPE html><html data-fandhe-n=\"0\">"),
        "{html}"
    );
    // 現在値を書く。
    assert!(
        html.contains("id=\"q\" name=\"q\" value=\"typed-value\""),
        "{html}"
    );
    assert!(html.contains(">ta-value</textarea>"), "{html}");
    assert!(html.contains("id=\"cb\" value=\"on\" checked>"), "{html}");
    // checkbox・radio も value を残す（選択肢を見分けるため）。
    assert!(
        html.contains("id=\"rx\" name=\"size\" value=\"express\" checked>"),
        "{html}"
    );
    // 要素名が Object.prototype の名前と同じでも空要素扱いにしない。
    assert!(html.contains("id=\"k\"><b data-fandhe-n="), "{html}");
    assert!(html.contains(">kid</b></constructor>"), "{html}");
    assert!(html.contains("value=\"b\" selected>"), "{html}");
    assert!(!html.contains("value=\"a\" selected"), "{html}");
    // 伏せる対象の値（属性・現在値とも）は出さず、数を返す。
    for secret in ["pw-attr-secret", "typed-pw", "cc-attr-secret"] {
        assert!(!html.contains(secret), "{secret} leaked: {html}");
    }
    assert!(!html.contains("value=\"m12\" selected"), "{html}");
    assert_eq!(res["redacted"], 3);
    // テキストはエスケープし、SVG の script は HTML の生テキスト扱いにしない（再パースで偽の要素を作らない）。
    assert!(html.contains("a &lt; b &amp; c"), "{html}");
    assert!(html.contains("if(1&lt;2){}"), "{html}");
    // 相対 URL の iframe の src は http(s) に解決されるため残す。
    assert!(html.contains("id=\"f3\" src=\"/rel\""), "{html}");
    // iframe の中身（srcdoc・data:・blob:）は出さず、数を返す。
    for secret in [
        "SRCDOC_SECRET",
        "DATAURL_SECRET",
        "BLOB_SECRET",
        "OBJECT_SECRET",
    ] {
        assert!(!html.contains(secret), "{secret} leaked: {html}");
    }
    assert_eq!(
        res["excluded"],
        serde_json::json!({"iframes": 4, "shadow_roots": 0})
    );
    // 2 回目は新しい識別子。
    assert_eq!(
        request(&mut h, 3, "dom_snapshot")["result"]["snapshot"],
        "s2"
    );

    h.send(r#"{"v":1,"id":4,"method":"shutdown"}"#);
    assert_eq!(h.recv(), r#"{"v":1,"id":4,"result":{}}"#);
    let (code, rest, stderr) = h.finish();
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert_eq!(rest, 0, "stdout must contain frames only");
    for secret in ["typed-value", "pw-attr-secret", "SRCDOC_SECRET"] {
        assert!(!stderr.contains(secret), "{secret} in log: {stderr}");
    }
}

/// RENDER-11・TASK-121 の確定条件 3: ページ自身の `pushState` で doc_seq が上がり、page なしの
/// dom_snapshot で取り直せる。主フレームが `about:blank` へ移ったら invalid_state。
/// ページは [`STEP`] の応答を待って移る（時刻で移すと、遅いときに `load` の応答より先に `pushState` が走る）。
#[test]
fn interactive_dom_snapshot_follows_document_changes() {
    use std::sync::atomic::Ordering::SeqCst;
    let (l, port) = bind_loopback();
    let mut m = std::collections::HashMap::new();
    let page = "<p id=x>x</p><script>fetch('/step1').then(function(){history.pushState({},'','/p2');\
                return fetch('/step2')}).then(function(){location='about:blank'})</script>";
    m.insert("/p".to_owned(), ("text/html", page.as_bytes().to_vec()));
    m.insert("/step1".to_owned(), (STEP, b"1".to_vec()));
    m.insert("/step2".to_owned(), (STEP, b"2".to_vec()));
    let _stop = serve_routes(l, std::sync::Arc::new(m));
    let (proxy, _pstop) = serve_forwarding_proxy();
    let (mut h, _) = spawn_interactive(proxy);
    h.send(&load_req(1, &format!("http://127.0.0.1:{port}/p"), 30_000));
    let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    let first = r["result"]["page"]["doc_seq"].as_u64().unwrap();

    STEPS_OPENED.store(1, SeqCst);
    let mut id = 1;
    let start = Instant::now();
    let moved = loop {
        id += 1;
        let r = request(&mut h, id, "dom_snapshot");
        if r["result"]["url"]
            .as_str()
            .is_some_and(|u| u.ends_with("/p2"))
        {
            break r;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "pushState not observed: {r}"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(
        moved["result"]["page"]["doc_seq"].as_u64().unwrap() > first,
        "{moved}"
    );

    STEPS_OPENED.store(2, SeqCst);
    let start = Instant::now();
    loop {
        id += 1;
        let r = request(&mut h, id, "dom_snapshot");
        if r["error"]["kind"] == "invalid_state" {
            assert_eq!(
                r["error"]["message"],
                "Current document is not an http(s) page."
            );
            // Cookie も同じく断る（`PROF-7`）。
            id += 1;
            let r = request(&mut h, id, "page_cookies");
            assert_eq!(r["error"]["kind"], "invalid_state", "{r}");
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "about:blank not observed: {r}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    id += 1;
    h.send(&format!(r#"{{"v":1,"id":{id},"method":"shutdown"}}"#));
    let _ = h.recv();
    let (code, rest, stderr) = h.finish();
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert_eq!(rest, 0);
}

/// RENDER-11: HTML が 8 MiB を超えるページは、切り詰めずに too_large。
/// 中身は `hidden` の要素に置き、レイアウトと描画をさせない。見える 8 MiB の文字列は読み込みの
/// 大半をレイアウトと描画に使い、macOS の CI で `load` の 60 秒を超えていた（手元の単独実行で 49 秒。
/// `hidden` では 8 秒で、16 バイトのページの 7 秒とほぼ同じ）。届く HTML の大きさと、直列化が通る
/// テキストの経路は変わらない。
#[test]
fn interactive_dom_snapshot_rejects_oversized_html() {
    let (l, port) = bind_loopback();
    let mut m = std::collections::HashMap::new();
    let mut page = String::from("<p hidden>");
    page.push_str(&"a".repeat(8 * 1024 * 1024 + 16));
    page.push_str("</p>");
    m.insert("/big".to_owned(), ("text/html", page.into_bytes()));
    let _stop = serve_routes(l, std::sync::Arc::new(m));
    let (proxy, _pstop) = serve_forwarding_proxy();
    let (mut h, _) = spawn_interactive(proxy);
    h.send(&load_req(
        1,
        &format!("http://127.0.0.1:{port}/big"),
        60_000,
    ));
    let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    assert!(r["result"].is_object(), "{r}");
    let r = request(&mut h, 2, "dom_snapshot");
    assert_eq!(r["error"]["kind"], "too_large", "{r}");
    h.send(r#"{"v":1,"id":3,"method":"shutdown"}"#);
    let _ = h.recv();
    let (code, rest, _) = h.finish();
    assert_eq!(code, Some(0));
    assert_eq!(rest, 0);
}

/// RENDER-11・SEC-5: 取得が成功しなかった後は、前の取得の要素も操作させない。クリックでページを 8 MiB 超に
/// 増やすと次の取得は too_large（遷移は無く文書番号は同じ）で、前の取得の識別子の `act` は stale。
#[test]
fn interactive_failed_snapshot_invalidates_previous_snapshot() {
    let (l, port) = bind_loopback();
    let mut m = std::collections::HashMap::new();
    m.insert(
        "/grow".to_owned(),
        ("text/html", concat!(
            "<!doctype html><button id=b style=\"display:block;width:100px;height:30px\" onclick=\"",
            "var p=document.createElement('p');p.hidden=true;p.textContent='a'.repeat(8*1024*1024+16);",
            "document.body.appendChild(p)\">grow</button>"
        ).as_bytes().to_vec()),
    );
    let _stop = serve_routes(l, std::sync::Arc::new(m));
    let (proxy, _pstop) = serve_forwarding_proxy();
    let (mut h, id, snap) = interactive_page(&format!("http://127.0.0.1:{port}/grow"), proxy);
    let b = node_of(snap["html"].as_str().unwrap(), "b");
    let click = |h: &mut Host, id| {
        act_req(
            h,
            id,
            &snap,
            b,
            r#"{"tag":"button","id":"b"}"#,
            r#"{"kind":"click"}"#,
        )
    };
    let r = click(&mut h, id);
    assert_eq!(r["result"]["navigated"], false, "{r}");
    let r = request(&mut h, id + 1, "dom_snapshot");
    assert_eq!(r["error"]["kind"], "too_large", "{r}");
    let r = click(&mut h, id + 2);
    assert_eq!(r["error"]["kind"], "stale", "{r}");
    finish_host(h, id + 3);
}

/// RENDER-11・SEC-5: HTML は上限内でも、符号化した応答が上限を超えて `too_large` になった取得は
/// 残らない。返していない次の識別子を当てた `act` も `stale`。
#[test]
fn interactive_oversized_response_leaves_no_snapshot() {
    let (l, port) = bind_loopback();
    let mut m = std::collections::HashMap::new();
    // `"` は HTML では 1 バイト、JSON では `\"` の 2 バイト。7 MiB で HTML は 8 MiB 以内、応答は 12 MiB 超。
    m.insert(
        "/quote".to_owned(),
        ("text/html", concat!(
            "<!doctype html><button id=b style=\"display:block;width:100px;height:30px\" onclick=\"",
            "var p=document.createElement('p');p.hidden=true;p.textContent=String.fromCharCode(34).repeat(7*1024*1024);",
            "document.body.appendChild(p)\">grow</button>"
        ).as_bytes().to_vec()),
    );
    let _stop = serve_routes(l, std::sync::Arc::new(m));
    let (proxy, _pstop) = serve_forwarding_proxy();
    let (mut h, id, snap) = interactive_page(&format!("http://127.0.0.1:{port}/quote"), proxy);
    let b = node_of(snap["html"].as_str().unwrap(), "b");
    let expect = r#"{"tag":"button","id":"b"}"#;
    let click = r#"{"kind":"click"}"#;
    let r = act_req(&mut h, id, &snap, b, expect, click);
    assert_eq!(r["result"]["navigated"], false, "{r}");
    let r = request(&mut h, id + 1, "dom_snapshot");
    assert_eq!(r["error"]["kind"], "too_large", "{r}");
    let n: u64 = snap["snapshot"].as_str().unwrap()[1..].parse().unwrap();
    let mut next = snap.clone();
    next["snapshot"] = serde_json::json!(format!("s{}", n + 1));
    let r = act_req(&mut h, id + 2, &next, b, expect, click);
    assert_eq!(r["error"]["kind"], "stale", "{r}");
    finish_host(h, id + 3);
}

// ---- navigator.webdriver の定義（SEC-5・TASK-119） ----

/// SEC-5: head 内の最初のインラインスクリプトの時点の検査結果を、`#wd` の `data-wd` に書く。
/// 順に: 値が `true`・再定義が `TypeError`・`delete` が `false`・記述子が getter だけ（setter なし・
/// `configurable: false`・`enumerable: true`）・個体に自前の項目なし・最後にもう一度 `true`。
const WEBDRIVER_PAGE: &str = concat!(
    "<!doctype html><html><head><script>",
    "var r=[navigator.webdriver===true];",
    "try{Object.defineProperty(Navigator.prototype,'webdriver',{get:function(){return false}});r.push(false)}",
    "catch(e){r.push(e instanceof TypeError)}",
    "r.push(delete Navigator.prototype.webdriver===false);",
    "var d=Object.getOwnPropertyDescriptor(Navigator.prototype,'webdriver');",
    "r.push(!!d&&typeof d.get==='function'&&d.set===undefined&&d.configurable===false&&d.enumerable===true);",
    "r.push(!Object.prototype.hasOwnProperty.call(navigator,'webdriver'));",
    "r.push(navigator.webdriver===true);",
    "window.__wd=r.join(',');",
    "</script></head><body>",
    "<div id=wd style=\"width:20px;height:20px;background:#0f0\"></div>",
    "<script>document.getElementById('wd').setAttribute('data-wd',window.__wd);</script>",
    "</body></html>"
);

/// `WEBDRIVER_PAGE` の検査がすべて成り立つときの `data-wd`。
const WEBDRIVER_ALL_TRUE: &str = "true,true,true,true,true,true";

/// SEC-5・TASK-119: 撮影（静的モード）と操作モードの両方のホストで、定義が最初のスクリプトから効き、消えない。
#[test]
fn navigator_webdriver_is_true_from_first_script_in_both_modes() {
    let (l, port) = bind_loopback();
    let mut m = std::collections::HashMap::new();
    m.insert(
        "/wd".to_owned(),
        ("text/html", WEBDRIVER_PAGE.as_bytes().to_vec()),
    );
    let _stop = serve_routes(l, std::sync::Arc::new(m));
    let url = format!("http://127.0.0.1:{port}/wd");

    // 撮影（静的モード）: 検査結果を書いた要素が、可視性の判定で見つかる。
    let mut h = spawn(&["--stdio"]);
    let _hello = h.recv();
    let mut id = 1;
    load_page(&mut h, &mut id, &url);
    id += 1;
    h.send(&format!(
        r##"{{"v":1,"id":{id},"method":"visibility","params":{{"selector":"#wd[data-wd='{WEBDRIVER_ALL_TRUE}']"}}}}"##
    ));
    assert_eq!(
        h.recv(),
        format!(r#"{{"v":1,"id":{id},"result":{{"visible":true}}}}"#)
    );
    finish_host(h, id + 1);

    // 操作モード: DOM の取得に検査結果が出る。
    let (proxy, _pstop) = serve_forwarding_proxy();
    let (mut h, _hello) = spawn_interactive(proxy);
    h.send(&load_req(1, &url, 20_000));
    let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    assert!(r["result"].is_object(), "{r}");
    let snap = request(&mut h, 2, "dom_snapshot");
    let html = snap["result"]["html"].as_str().unwrap();
    assert!(
        html.contains(&format!("data-wd=\"{WEBDRIVER_ALL_TRUE}\"")),
        "{html}"
    );
    finish_host(h, 3);
}

/// SEC-5: 操作モードでは、主フレームで `navigator.webdriver` が `true` でない
/// 文書（`head` の無い XHTML）を `load`・`dom_snapshot` で `unsupported` として断り、ページを捨てる。遷移した
/// 先の文書も `dom_snapshot` で断る。撮影（静的モード）では読み込める。
#[test]
fn interactive_mode_rejects_documents_without_navigator_webdriver() {
    const XHTML: &str = "application/xhtml+xml";
    let (l, port) = bind_loopback();
    let mut m = std::collections::HashMap::new();
    m.insert(
        "/nohead".to_owned(),
        (
            XHTML,
            // 背景は赤（遷移先の文書が描画されたことを撮影で確かめる）。
            b"<html xmlns=\"http://www.w3.org/1999/xhtml\"><body style=\"background:#f00\"><p>x</p></body></html>".to_vec(),
        ),
    );
    m.insert(
        "/head".to_owned(),
        (XHTML, b"<html xmlns=\"http://www.w3.org/1999/xhtml\"><head><title>h</title></head><body><p>x</p></body></html>".to_vec()),
    );
    m.insert(
        "/override".to_owned(),
        ("text/html", b"<!doctype html><head><script>Object.defineProperty(navigator,'webdriver',{value:false})</script></head><p>x</p>".to_vec()),
    );
    m.insert(
        "/from".to_owned(),
        ("text/html", b"<!doctype html><button id=ps onclick=\"history.pushState(null,'','/from?x')\" style=\"display:block;width:200px;height:30px\">P</button><a id=go href=\"/nohead\" style=\"display:block;width:200px;height:30px\">go</a><a id=ok href=\"/dest\" style=\"display:block;width:200px;height:30px\">ok</a>".to_vec()),
    );
    m.insert(
        "/dest".to_owned(),
        // 検査を通る遷移先（背景は緑。描画されたことを撮影で確かめる）。
        (
            "text/html",
            b"<!doctype html><body style=\"background:#0f0\"><p>d</p></body>".to_vec(),
        ),
    );
    let _stop = serve_routes(l, std::sync::Arc::new(m));
    let url = |path: &str| format!("http://127.0.0.1:{port}{path}");

    // 撮影（静的モード）: 断らない。
    let mut h = spawn(&["--stdio"]);
    let _hello = h.recv();
    let mut id = 0;
    load_page(&mut h, &mut id, &url("/nohead"));
    finish_host(h, id + 1);

    let (proxy, _pstop) = serve_forwarding_proxy();
    let (mut h, _hello) = spawn_interactive(proxy);
    // head の無い XHTML は load で断り、ページを捨てる。
    h.send(&load_req(1, &url("/nohead"), 20_000));
    let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    assert_eq!(r["error"]["kind"], "unsupported", "{r}");
    let r = request(&mut h, 2, "dom_snapshot");
    assert_eq!(r["error"]["kind"], "not_loaded", "{r}");
    // head のある XHTML は使える。
    h.send(&load_req(3, &url("/head"), 20_000));
    let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    assert!(r["result"].is_object(), "{r}");
    let r = request(&mut h, 4, "dom_snapshot");
    assert!(r["result"].is_object(), "{r}");
    // 遷移した先が head の無い XHTML なら、dom_snapshot で断ってページを捨てる。
    h.send(&load_req(5, &url("/from"), 20_000));
    let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    assert!(r["result"].is_object(), "{r}");
    let snap = request(&mut h, 6, "dom_snapshot")["result"].clone();
    let html = snap["html"].as_str().unwrap().to_owned();
    // 同じ文書の中の URL の変更の後も、前の取得の要素へは操作を届けない（取得した文書の番号の照合）。
    let r = act_req(
        &mut h,
        20,
        &snap,
        node_of(&html, "ps"),
        r#"{"tag":"button","id":"ps"}"#,
        r#"{"kind":"click"}"#,
    );
    assert!(r["result"].is_object(), "{r}");
    let mut old = snap.clone();
    old["page"] = r["result"]["page"].clone();
    let a = act_req(
        &mut h,
        21,
        &old,
        node_of(&html, "ps"),
        r#"{"tag":"button","id":"ps"}"#,
        r#"{"kind":"click"}"#,
    );
    assert_eq!(a["error"]["kind"], "stale", "{a}");
    let snap = request(&mut h, 22, "dom_snapshot")["result"].clone();
    let html = snap["html"].as_str().unwrap().to_owned();
    let r = act_req(
        &mut h,
        7,
        &snap,
        node_of(&html, "go"),
        r#"{"tag":"a","id":"go"}"#,
        r#"{"kind":"click"}"#,
    );
    assert_eq!(r["result"]["navigated"], true, "{r}");
    // Servo は遷移先の読み込みの開始より先に URL の変更を届けうる。遷移元の文書が残る間の取得は遷移元を返すため、
    // 撮影（JS を評価しない）で遷移先の赤い背景が描画されるまで待ってから取得する（入れ替わりの最中の取得は取り直す）。
    let mut sid = 30;
    let (img, _) = poll_shot(&mut h, &mut sid, |i| {
        i.get_pixel(5, i.height() - 5).0 == [255, 0, 0, 255]
    });
    assert_eq!(
        img.get_pixel(5, img.height() - 5).0,
        [255, 0, 0, 255],
        "target document must be painted"
    );
    // 遷移の前の取得の要素へは、遷移先の文書の page と組んでも操作を届けない（取得した文書の番号の照合。確かめていない
    // 文書。SEC-5・TASK-126・MS-11）。遷移先の取得は断られ、その前に取得すると最新の取得が入れ替わって照合を素通りするため、遷移先の page は
    // 観測しない。Servo は URL の変更と読み込みの開始で番号を 1 つずつ進めるため、遷移先の番号はクリックの応答の番号から
    // 2 つ先までにある。その全部と組んで `stale` を確かめる。遷移先の番号の観測は、検査を通る文書への遷移（後半の
    // `/dest`）で行う。別文書では遷移先に遷移前の要素が無く要素の検索でも断るため、取得の番号の照合の分岐そのものは
    // 前半の同じ文書の中の URL 変更（`ps`。観測した page と古い取得の組）が確かめる。
    let clicked = r["result"]["page"]["doc_seq"].as_u64().unwrap();
    for (n, seq) in (clicked..=clicked + 2).enumerate() {
        let mut old = snap.clone();
        old["page"]["doc_seq"] = seq.into();
        let a = act_req(
            &mut h,
            40 + n as u64,
            &old,
            node_of(&html, "go"),
            r#"{"tag":"a","id":"go"}"#,
            r#"{"kind":"click"}"#,
        );
        assert_eq!(a["error"]["kind"], "stale", "doc_seq {seq}: {a}");
    }
    let r = request(&mut h, 10, "dom_snapshot");
    assert_eq!(r["error"]["kind"], "unsupported", "{r}");
    let r = request(&mut h, 11, "dom_snapshot");
    assert_eq!(r["error"]["kind"], "not_loaded", "{r}");
    // ページが navigator の個体を上書きして true でなくした文書も断る。
    h.send(&load_req(12, &url("/override"), 20_000));
    let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    assert_eq!(r["error"]["kind"], "unsupported", "{r}");
    // 検査を通る文書へ遷移した場合は、断った後に遷移先を取得して現在の番号を観測し、その番号と遷移前の取得の組が
    // 候補に含まれていた（現在のページ識別子と遷移前の取得の組が断られた）ことを確かめる（SEC-5・TASK-126・MS-11）。
    // 取得は番号を進めないため、観測した番号は断った時点の番号と同じ。
    h.send(&load_req(13, &url("/from"), 20_000));
    let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    assert!(r["result"].is_object(), "{r}");
    let snap = request(&mut h, 14, "dom_snapshot")["result"].clone();
    let html = snap["html"].as_str().unwrap().to_owned();
    let r = act_req(
        &mut h,
        15,
        &snap,
        node_of(&html, "ok"),
        r#"{"tag":"a","id":"ok"}"#,
        r#"{"kind":"click"}"#,
    );
    assert_eq!(r["result"]["navigated"], true, "{r}");
    let mut sid = 60;
    let (img, _) = poll_shot(&mut h, &mut sid, |i| {
        i.get_pixel(5, i.height() - 5).0 == [0, 255, 0, 255]
    });
    assert_eq!(
        img.get_pixel(5, img.height() - 5).0,
        [0, 255, 0, 255],
        "target document must be painted"
    );
    let clicked = r["result"]["page"]["doc_seq"].as_u64().unwrap();
    for (n, seq) in (clicked..=clicked + 2).enumerate() {
        let mut old = snap.clone();
        old["page"]["doc_seq"] = seq.into();
        let a = act_req(
            &mut h,
            50 + n as u64,
            &old,
            node_of(&html, "ok"),
            r#"{"tag":"a","id":"ok"}"#,
            r#"{"kind":"click"}"#,
        );
        assert_eq!(a["error"]["kind"], "stale", "doc_seq {seq}: {a}");
    }
    let dest = request(&mut h, sid, "dom_snapshot");
    // 観測したのは遷移先の文書の番号（遷移元が残っていない）。
    assert!(
        dest["result"]["html"]
            .as_str()
            .unwrap()
            .contains("background:#0f0"),
        "{dest}"
    );
    assert_eq!(dest["result"]["url"], url("/dest"), "{dest}");
    let cur = dest["result"]["page"]["doc_seq"].as_u64().unwrap();
    assert!(
        (clicked..=clicked + 2).contains(&cur),
        "current doc_seq {cur} must be one of the rejected candidates ({clicked}..={})",
        clicked + 2
    );
    finish_host(h, sid + 1);
}

// ---- 操作モードの操作（act）と待機（wait）（RENDER-10・AISNAP-18・TASK-126） ----

/// 操作の試験ページ。結果は `#out` の文字列に書く（`dom_snapshot` で読む）。
const ACT_PAGE: &str = concat!(
    "<!doctype html><html><head><title>act</title><style>body{margin:0}button,input,select{display:block;width:200px;height:30px}</style></head><body>",
    "<p id=out>none</p>",
    "<button id=b onclick=\"document.getElementById('out').textContent='clicked:'+event.isTrusted\">B</button>",
    "<input id=q name=q value=old onkeydown=\"if(event.key==='Enter')document.getElementById('out').textContent='enter:'+this.value\">",
    "<input id=jump oninput=\"document.getElementById('out').textContent='jump:'+this.value;document.getElementById('sink').focus()\">",
    "<input id=sink oninput=\"document.getElementById('out').textContent='sink:'+this.value\">",
    "<select id=s name=s onchange=\"document.getElementById('out').textContent='sel:'+this.value\"><option value=a selected>A</option><option value=b>B</option><option value=c disabled>C</option></select>",
    "<button id=pop onclick=\"window.open('/x')\">P</button>",
    "<div style=\"position:relative;width:200px;height:30px\"><input id=fq onkeydown=\"document.getElementById('out').textContent='fq'\"></div>",
    "<button id=coverfq onclick=\"var f=document.getElementById('fq');var d=document.createElement('div');d.style.cssText='position:absolute;left:0;top:0;width:200px;height:30px;background:#fff';f.parentNode.appendChild(d);f.focus()\">V</button>",
    "<iframe id=fr srcdoc=\"<p>f</p>\" style=\"width:100px;height:30px\"></iframe>",
    "<button id=frnav onclick=\"document.getElementById('fr').src='/act?frame';document.getElementById('out').textContent='frnav'\">N</button>",
    "<button id=dis disabled onclick=\"document.getElementById('out').textContent='dis'\">D</button>",
    "<div style=\"position:relative;width:200px;height:30px\"><button id=cov onclick=\"document.getElementById('out').textContent='cov'\">C</button>",
    "<div style=\"position:absolute;left:0;top:0;width:200px;height:30px;background:#fff\"></div></div>",
    "<div style=\"position:relative;width:200px;height:30px\"><button id=ifr onclick=\"document.getElementById('out').textContent='ifr'\">I</button>",
    "<iframe srcdoc=\"<p>x</p>\" style=\"position:absolute;left:0;top:0;width:200px;height:30px;border:0\"></iframe></div>",
    "<div style=\"position:relative;width:200px;height:30px\"><input id=covq value=keep>",
    "<div style=\"position:absolute;left:0;top:0;width:200px;height:30px;background:#fff\"></div></div>",
    "<select id=hid style=\"display:none\"><option value=a>A</option></select>",
    "<button id=edge style=\"position:fixed;left:300px;top:790px\" onclick=\"document.getElementById('out').textContent='edge'\">E</button>",
    "<button id=far style=\"margin-top:3000px\" onclick=\"document.getElementById('out').textContent='far'\">F</button>",
    "</body></html>"
);

/// `dom_snapshot` の HTML から、属性 `id="<id>"` を持つ要素の番号を引く。
fn node_of(html: &str, id: &str) -> u64 {
    let needle = format!(" id=\"{id}\"");
    html.split('<')
        .find(|tag| tag.split('>').next().is_some_and(|t| t.contains(&needle)))
        .and_then(|tag| tag.split("data-fandhe-n=\"").nth(1))
        .and_then(|rest| rest.split('"').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("no element with id {id}: {html}"))
}

/// 操作モードのホストでページを読み込み、`dom_snapshot` を取る。戻り値は (ホスト, 次の id, 取得結果)。
fn interactive_page(url: &str, proxy: u16) -> (Host, u64, serde_json::Value) {
    let (mut h, hello) = spawn_interactive(proxy);
    // `wait` はまだ載せない（`AISNAP-18`・TASK-129・MS-11）。期待値はパッケージ単体で通るよう
    // ここに置く（契約 fixture `hello-interactive-current` との一致は `src/server/tests.rs` が確かめる）。
    let caps: std::collections::BTreeSet<_> = hello["data"]["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap())
        .collect();
    assert_eq!(
        caps,
        [
            "load",
            "screenshot",
            "visibility",
            "bounding_box",
            "set_viewport",
            "shutdown",
            "dom_snapshot",
            "act",
            "page_cookies",
            "screenshot.full_page",
            "screenshot.element"
        ]
        .into_iter()
        .collect(),
        "{hello}"
    );
    assert_eq!(
        hello["data"]["limits"],
        serde_json::json!({
            "request_frame_bytes": 65536,
            "response_frame_bytes": 1048576,
            "hello_frame_bytes": 16384,
            "screenshot_frame_bytes": 25165824,
            "url_bytes": 2048,
            "selector_bytes": 1024,
            "error_message_bytes": 512,
            "max_in_flight": 1,
            "handshake_timeout_ms": 10000,
            "load_timeout_default_ms": 30000,
            "load_timeout_max_ms": 60000,
            "screenshot_timeout_ms": 20000,
            "query_timeout_ms": 5000,
            "shutdown_grace_ms": 3000,
            "dom_snapshot_html_bytes": 8388608,
            "dom_snapshot_frame_bytes": 12582912,
            "dom_snapshot_timeout_ms": 30000,
            "act_timeout_ms": 10000,
            "fill_text_bytes": 8192
        }),
        "{hello}"
    );
    h.send(&load_req(1, url, 20_000));
    let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    assert!(r["result"].is_object(), "{r}");
    let snap = request(&mut h, 2, "dom_snapshot");
    (h, 3, snap["result"].clone())
}

/// `act` を送って応答を返す。
fn act_req(
    h: &mut Host,
    id: u64,
    snap: &serde_json::Value,
    node: u64,
    expect: &str,
    action: &str,
) -> serde_json::Value {
    let page = snap["page"].to_string();
    let s = snap["snapshot"].as_str().unwrap();
    h.send(&format!(
        r#"{{"v":1,"id":{id},"method":"act","params":{{"page":{page},"snapshot":"{s}","node":{node},"expect":{expect},"action":{action}}}}}"#
    ));
    let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    assert_eq!(r["id"], id, "{r}");
    r
}

fn out_text(h: &mut Host, id: u64) -> (String, serde_json::Value) {
    let snap = request(h, id, "dom_snapshot");
    let html = snap["result"]["html"].as_str().unwrap().to_owned();
    let start = html
        .find(" id=\"out\">")
        .map(|i| i + " id=\"out\">".len())
        .unwrap();
    let text = html[start..].split('<').next().unwrap().to_owned();
    (text, snap["result"].clone())
}

/// RENDER-10・TASK-126: クリック・文字入力・選択・キーを入力イベント（`isTrusted`）で渡し、照合値・`page`・
/// `snapshot` が違えば `stale`、`disabled`・他の要素や iframe に隠れた要素は `not_actionable`。画面の外の要素は
/// スクロールして押す。
#[test]
fn interactive_act_operates_elements_and_rejects_unsafe_targets() {
    let (l, port) = bind_loopback();
    let mut m = std::collections::HashMap::new();
    m.insert(
        "/act".to_owned(),
        ("text/html", ACT_PAGE.as_bytes().to_vec()),
    );
    let _stop = serve_routes(l, std::sync::Arc::new(m));
    let (proxy, _pstop) = serve_forwarding_proxy();
    let (mut h, mut id, mut snap) =
        interactive_page(&format!("http://127.0.0.1:{port}/act"), proxy);
    let html = snap["html"].as_str().unwrap().to_owned();
    let ok = |r: &serde_json::Value| {
        assert!(r["result"]["page"].is_object(), "{r}");
        assert_eq!(r["result"]["navigated"], false, "{r}");
    };
    let kind = |r: &serde_json::Value| r["error"]["kind"].as_str().unwrap_or("").to_owned();

    // クリック（入力イベントなので isTrusted は true）。
    let r = act_req(
        &mut h,
        id,
        &snap,
        node_of(&html, "b"),
        r#"{"tag":"button","id":"b"}"#,
        r#"{"kind":"click"}"#,
    );
    ok(&r);
    id += 1;
    let old = snap.clone();
    {
        let (t, s2) = out_text(&mut h, id);
        snap = s2;
        assert_eq!(t, "clicked:true");
    }
    id += 1;

    // 取り直した後は、前の取得の snapshot では stale。
    let r = act_req(
        &mut h,
        id,
        &old,
        node_of(&html, "b"),
        r#"{"tag":"button"}"#,
        r#"{"kind":"click"}"#,
    );
    assert_eq!(kind(&r), "stale", "{r}");
    id += 1;

    // 文字入力（既存の値を消してから入れる）→ Enter。
    let q = node_of(&html, "q");
    let r = act_req(
        &mut h,
        id,
        &snap,
        q,
        r#"{"tag":"input","name":"q"}"#,
        r#"{"kind":"fill","text":"hi あ","sensitive":false}"#,
    );
    ok(&r);
    id += 1;
    let r = act_req(
        &mut h,
        id,
        &snap,
        q,
        r#"{"tag":"input"}"#,
        r#"{"kind":"press","key":"Enter"}"#,
    );
    ok(&r);
    id += 1;
    {
        let (t, s2) = out_text(&mut h, id);
        snap = s2;
        assert_eq!(t, "enter:hi あ");
    }
    id += 1;

    // 文字入力の途中でページがフォーカスを移すと、残りの文字は移った先へ入りうる（既知の制約。設計 §14.4。
    // どちらへ入るかは入力の処理の時機による）。最後のフォーカスの確認で外れたことを `not_actionable` で返す。
    let r = act_req(
        &mut h,
        id,
        &snap,
        node_of(&html, "jump"),
        r#"{"tag":"input"}"#,
        r#"{"kind":"fill","text":"abc"}"#,
    );
    assert_eq!(kind(&r), "not_actionable", "{r}");
    id += 1;
    {
        let (t, s2) = out_text(&mut h, id);
        snap = s2;
        assert!(
            matches!(t.as_str(), "jump:abc" | "sink:bc" | "sink:c"),
            "{t}"
        );
    }
    id += 1;

    // 選択。
    let r = act_req(
        &mut h,
        id,
        &snap,
        node_of(&html, "s"),
        r#"{"tag":"select"}"#,
        r#"{"kind":"select","values":["b"]}"#,
    );
    ok(&r);
    id += 1;
    {
        let (t, s2) = out_text(&mut h, id);
        snap = s2;
        assert_eq!(t, "sel:b");
    }
    id += 1;

    // 選択: 一致する選択肢が無い・単一選択に 2 つ・表示されていない select は選ばない。
    for (target, values, want) in [
        ("s", r#"["zz"]"#, "not_actionable"),
        ("s", r#"["c"]"#, "not_actionable"),
        ("s", r#"["a","b"]"#, "invalid_params"),
        ("hid", r#"["a"]"#, "not_actionable"),
    ] {
        let r = act_req(
            &mut h,
            id,
            &snap,
            node_of(&html, target),
            r#"{"tag":"select"}"#,
            &format!(r#"{{"kind":"select","values":{values}}}"#),
        );
        assert_eq!(kind(&r), want, "{target} {values}: {r}");
        id += 1;
    }

    // 新しいウィンドウは開かず unsupported。
    let r = act_req(
        &mut h,
        id,
        &snap,
        node_of(&html, "pop"),
        r#"{"tag":"button"}"#,
        r#"{"kind":"click"}"#,
    );
    assert_eq!(kind(&r), "unsupported", "{r}");
    id += 1;

    // iframe の遷移を許可しても、読み込みを待ち続けない（期限までに返る）。ホストの文書番号はフレームを区別せず
    // 上がるため、navigated は真になりうる（取り直して続ける）。
    let started = std::time::Instant::now();
    let r = act_req(
        &mut h,
        id,
        &snap,
        node_of(&html, "frnav"),
        r#"{"tag":"button"}"#,
        r#"{"kind":"click"}"#,
    );
    assert!(r["result"]["page"].is_object(), "{r}");
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "{:?}",
        started.elapsed()
    );
    id += 1;
    {
        let (t, s2) = out_text(&mut h, id);
        snap = s2;
        assert_eq!(t, "frnav");
    }
    id += 1;

    // フォーカスがあっても、覆われた入力欄へはキーを送らない（覆ってからフォーカスを戻すボタンで作る）。
    let r = act_req(
        &mut h,
        id,
        &snap,
        node_of(&html, "coverfq"),
        r#"{"tag":"button"}"#,
        r#"{"kind":"click"}"#,
    );
    ok(&r);
    id += 1;
    let r = act_req(
        &mut h,
        id,
        &snap,
        node_of(&html, "fq"),
        r#"{"tag":"input"}"#,
        r#"{"kind":"press","key":"Enter"}"#,
    );
    assert_eq!(kind(&r), "not_actionable", "{r}");
    id += 1;
    {
        let (t, s2) = out_text(&mut h, id);
        snap = s2;
        assert_ne!(t, "fq", "a key reached a covered input");
    }
    id += 1;
    // 覆いの要素が増えて番号がずれたため、以後は取り直した HTML から番号を引く。
    let html = snap["html"].as_str().unwrap().to_owned();

    // 隠れた入力欄は、値を消す前に断る（既存の値が残る）。
    let r = act_req(
        &mut h,
        id,
        &snap,
        node_of(&html, "covq"),
        r#"{"tag":"input"}"#,
        r#"{"kind":"fill","text":"zz"}"#,
    );
    assert_eq!(kind(&r), "not_actionable", "{r}");
    id += 1;
    {
        let (_, s2) = out_text(&mut h, id);
        snap = s2;
        assert!(
            snap["html"]
                .as_str()
                .unwrap()
                .contains(r#"id="covq" value="keep""#),
            "{}",
            snap["html"]
        );
    }
    id += 1;

    // 画面の下端にまたがる要素は、画面の中に入っている部分の中心を押す（判定した点と同じ点）。
    let r = act_req(
        &mut h,
        id,
        &snap,
        node_of(&html, "edge"),
        r#"{"tag":"button"}"#,
        r#"{"kind":"click"}"#,
    );
    ok(&r);
    id += 1;
    {
        let (t, s2) = out_text(&mut h, id);
        snap = s2;
        assert_eq!(t, "edge");
    }
    id += 1;

    // 画面の外の要素はスクロールして押す。
    let r = act_req(
        &mut h,
        id,
        &snap,
        node_of(&html, "far"),
        r#"{"tag":"button"}"#,
        r#"{"kind":"click"}"#,
    );
    ok(&r);
    id += 1;
    {
        let (t, s2) = out_text(&mut h, id);
        snap = s2;
        assert_eq!(t, "far");
    }
    id += 1;

    // 押さない: disabled・他の要素に隠れている・iframe に隠れている。
    for (target, want) in [
        ("dis", "not_actionable"),
        ("cov", "not_actionable"),
        ("ifr", "not_actionable"),
    ] {
        let r = act_req(
            &mut h,
            id,
            &snap,
            node_of(&html, target),
            r#"{"tag":"button"}"#,
            r#"{"kind":"click"}"#,
        );
        assert_eq!(kind(&r), want, "{target}: {r}");
        id += 1;
    }
    assert_eq!(
        out_text(&mut h, id).0,
        "far",
        "a rejected target must not be clicked"
    );
    id += 1;

    // stale: 照合値の違い・番号の範囲外・page の違い。
    let r = act_req(
        &mut h,
        id,
        &snap,
        node_of(&html, "b"),
        r#"{"tag":"input"}"#,
        r#"{"kind":"click"}"#,
    );
    assert_eq!(kind(&r), "stale", "{r}");
    id += 1;
    let r = act_req(
        &mut h,
        id,
        &snap,
        199_999,
        r#"{"tag":"button"}"#,
        r#"{"kind":"click"}"#,
    );
    assert_eq!(kind(&r), "stale", "{r}");
    id += 1;
    let mut other = snap.clone();
    other["page"]["doc_seq"] = 999.into();
    let r = act_req(
        &mut h,
        id,
        &other,
        node_of(&html, "b"),
        r#"{"tag":"button"}"#,
        r#"{"kind":"click"}"#,
    );
    assert_eq!(kind(&r), "stale", "{r}");
    id += 1;
    // 解釈できないキーは invalid_params。
    let r = act_req(
        &mut h,
        id,
        &snap,
        q,
        r#"{"tag":"input"}"#,
        r#"{"kind":"press","key":"NotAKey"}"#,
    );
    assert_eq!(kind(&r), "invalid_params", "{r}");
    id += 1;

    // 待機はまだ実装しない（capabilities に無いため unsupported。`AISNAP-18`・TASK-129・MS-11）。
    let page = snap["page"].to_string();
    h.send(&format!(
        r#"{{"v":1,"id":{id},"method":"wait","params":{{"page":{page},"condition":{{"kind":"load_complete"}},"timeout_ms":1000}}}}"#
    ));
    let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    assert_eq!(kind(&r), "unsupported", "{r}");
    id += 1;

    h.send(&format!(r#"{{"v":1,"id":{id},"method":"shutdown"}}"#));
    let _ = h.recv();
    let (code, rest, stderr) = h.finish();
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert_eq!(rest, 0);
    assert!(
        !stderr.contains('あ'),
        "input text leaked to the log: {stderr}"
    );
}

/// `sensitive` の要素の記憶を試すページ（`AISNAP-17`）。`add` は本文の先頭に要素を足して番号をずらし、
/// `rm` は `pw` を消す。`pw` は伏せる対象（第 1 層）でない欄で、`sensitive` の印だけで覚える。
const SENSITIVE_PAGE: &str = concat!(
    "<!doctype html><html><head><title>s</title><style>body{margin:0}button,input{display:block;width:200px;height:30px}</style></head><body>",
    "<button id=add onclick=\"document.body.prepend(document.createElement('p'))\">A</button>",
    "<button id=rm onclick=\"document.getElementById('pw').remove()\">R</button>",
    "<input id=q name=q>",
    "<input id=pw name=pw>",
    "<input id=dis name=dis disabled>",
    "</body></html>"
);

/// AISNAP-17: `sensitive` の `fill` をした要素を覚え、`dom_snapshot` の `sensitive` でその取得の番号を返す
/// （番号が振り直されても同じ要素）。`sensitive` でない `fill` は覚えない。要素が消えると番号の数が `remembered` より
/// 少なくなり、`load` で忘れる。失敗した `sensitive` の `fill` は、要素を覚えたうえで数をもう 1 つ足す。
#[test]
fn interactive_dom_snapshot_reports_sensitive_elements() {
    let (l, port) = bind_loopback();
    let mut m = std::collections::HashMap::new();
    m.insert(
        "/s".to_owned(),
        ("text/html", SENSITIVE_PAGE.as_bytes().to_vec()),
    );
    let _stop = serve_routes(l, std::sync::Arc::new(m));
    let (proxy, _pstop) = serve_forwarding_proxy();
    let url = format!("http://127.0.0.1:{port}/s");
    let (mut h, mut id, mut snap) = interactive_page(&url, proxy);
    assert_eq!(
        snap["sensitive"],
        serde_json::json!({"remembered": 0, "nodes": []})
    );
    let ok = |r: &serde_json::Value| assert!(r["result"]["page"].is_object(), "{r}");
    let html = snap["html"].as_str().unwrap().to_owned();
    let r = act_req(
        &mut h,
        id,
        &snap,
        node_of(&html, "pw"),
        r#"{"tag":"input","id":"pw"}"#,
        r#"{"kind":"fill","text":"s3cret","sensitive":true}"#,
    );
    ok(&r);
    id += 1;
    let r = act_req(
        &mut h,
        id,
        &snap,
        node_of(&html, "q"),
        r#"{"tag":"input","id":"q"}"#,
        r#"{"kind":"fill","text":"x","sensitive":false}"#,
    );
    ok(&r);
    id += 1;
    snap = request(&mut h, id, "dom_snapshot")["result"].clone();
    id += 1;
    let html = snap["html"].as_str().unwrap().to_owned();
    let before = node_of(&html, "pw");
    assert_eq!(
        snap["sensitive"],
        serde_json::json!({"remembered": 1, "nodes": [before]})
    );

    // 前に要素が足されて番号がずれても、同じ要素の番号を返す。
    let r = act_req(
        &mut h,
        id,
        &snap,
        node_of(&html, "add"),
        r#"{"tag":"button","id":"add"}"#,
        r#"{"kind":"click"}"#,
    );
    ok(&r);
    id += 1;
    snap = request(&mut h, id, "dom_snapshot")["result"].clone();
    id += 1;
    let html = snap["html"].as_str().unwrap().to_owned();
    let after = node_of(&html, "pw");
    assert_eq!(after, before + 1, "{html}");
    assert_eq!(
        snap["sensitive"],
        serde_json::json!({"remembered": 1, "nodes": [after]})
    );

    // 覚えた要素が消えた取得では、番号の数が remembered より少ない。
    let r = act_req(
        &mut h,
        id,
        &snap,
        node_of(&html, "rm"),
        r#"{"tag":"button","id":"rm"}"#,
        r#"{"kind":"click"}"#,
    );
    ok(&r);
    id += 1;
    snap = request(&mut h, id, "dom_snapshot")["result"].clone();
    id += 1;
    assert!(
        !snap["html"].as_str().unwrap().contains("id=\"pw\""),
        "{snap}"
    );
    assert_eq!(
        snap["sensitive"],
        serde_json::json!({"remembered": 1, "nodes": []})
    );

    // load で忘れる。
    h.send(&load_req(id, &url, 20_000));
    let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    assert!(r["result"].is_object(), "{r}");
    id += 1;
    snap = request(&mut h, id, "dom_snapshot")["result"].clone();
    id += 1;
    assert_eq!(
        snap["sensitive"],
        serde_json::json!({"remembered": 0, "nodes": []})
    );

    // 失敗した fill（disabled で not_actionable）も要素を覚え、こぼれうる分の数を足す。
    let html = snap["html"].as_str().unwrap().to_owned();
    let dis = node_of(&html, "dis");
    let r = act_req(
        &mut h,
        id,
        &snap,
        dis,
        r#"{"tag":"input","id":"dis"}"#,
        r#"{"kind":"fill","text":"s3cret","sensitive":true}"#,
    );
    assert_eq!(r["error"]["kind"], "not_actionable", "{r}");
    id += 1;
    snap = request(&mut h, id, "dom_snapshot")["result"].clone();
    id += 1;
    assert_eq!(
        snap["sensitive"],
        serde_json::json!({"remembered": 2, "nodes": [dis]})
    );
    finish_host(h, id);
}

/// `RENDER-10`・TASK-126: 操作モードで Cookie（永続の `max-age`）を作って操作しても、ホストの終了後にその値を含むファイルが
/// ホームや一時ディレクトリに残らない（`temporary_storage`。操作モードでは永続 Cookie を使わない。
/// `rendering-layer.md` の判断 5）。HOME・TMPDIR・XDG の各ディレクトリを空の場所へ向けて確かめる。
#[test]
fn interactive_cookies_do_not_outlive_the_host() {
    let marker = format!("cookie-marker-{}", std::process::id());
    let root = std::env::temp_dir().join(format!("fandhe-host-cookie-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dirs: Vec<(&str, std::path::PathBuf)> = [
        "HOME",
        "TMPDIR",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
    ]
    .into_iter()
    .map(|k| (k, root.join(k.to_ascii_lowercase())))
    .collect();
    for (_, d) in &dirs {
        std::fs::create_dir_all(d).unwrap();
    }
    let page = format!(
        "<!doctype html><html><body><script>document.cookie='k={marker}; max-age=3600; path=/';</script>\
<input id=q name=q style=\"display:block;width:200px;height:30px\"></body></html>"
    );
    let (l, port) = bind_loopback();
    let mut m = std::collections::HashMap::new();
    m.insert("/c".to_owned(), ("text/html", page.into_bytes()));
    let _stop = serve_routes(l, std::sync::Arc::new(m));
    let (proxy, _pstop) = serve_forwarding_proxy();
    let envs: Vec<(&str, &std::path::Path)> = dirs.iter().map(|(k, d)| (*k, d.as_path())).collect();
    let (mut h, _hello) = spawn_interactive_with_env(proxy, &envs);
    h.send(&load_req(1, &format!("http://127.0.0.1:{port}/c"), 20_000));
    let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    assert!(r["result"].is_object(), "{r}");
    let snap = request(&mut h, 2, "dom_snapshot")["result"].clone();
    let html = snap["html"].as_str().unwrap().to_owned();
    let r = act_req(
        &mut h,
        3,
        &snap,
        node_of(&html, "q"),
        r#"{"tag":"input"}"#,
        r#"{"kind":"fill","text":"x"}"#,
    );
    assert!(r["result"].is_object(), "{r}");
    finish_host(h, 4);

    fn scan(dir: &std::path::Path, marker: &str, hits: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                scan(&p, marker, hits);
            } else if std::fs::read(&p)
                .is_ok_and(|b| b.windows(marker.len()).any(|w| w == marker.as_bytes()))
            {
                hits.push(p);
            }
        }
    }
    let mut hits = Vec::new();
    scan(&root, &marker, &mut hits);
    let _ = std::fs::remove_dir_all(&root);
    assert!(hits.is_empty(), "cookie value persisted: {hits:?}");
}

/// `PROF-7`・TASK-139: 今のページの URL へ送られる Cookie だけを、属性と順を保って返す。値は stderr に出ない。
#[test]
fn prof7_page_cookies_return_only_the_current_page() {
    const PAGE: &str = "text/html\r\nSet-Cookie: s=marker-root; Path=/; Max-Age=3600; HttpOnly; SameSite=Strict\r\n\
Set-Cookie: s=marker-app; Path=/app\r\nSet-Cookie: o=marker-other; Path=/other";
    let (l, port) = bind_loopback();
    let mut m = std::collections::HashMap::new();
    for path in ["/app/a", "/b"] {
        m.insert(path.to_owned(), (PAGE, b"<!doctype html><p>x".to_vec()));
    }
    let _stop = serve_routes(l, std::sync::Arc::new(m));
    let (proxy, _pstop) = serve_forwarding_proxy();
    let (mut h, _hello) = spawn_interactive(proxy);
    let r = request(&mut h, 1, "page_cookies");
    assert_eq!(r["error"]["kind"], "not_loaded", "{r}");

    let mut id = 2;
    for (path, values) in [
        ("/app/a", &["s=marker-app", "s=marker-root"][..]),
        ("/b", &["s=marker-root"][..]),
    ] {
        let url = format!("http://127.0.0.1:{port}{path}");
        h.send(&load_req(id, &url, 20_000));
        let loaded: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
        let r = request(&mut h, id + 1, "page_cookies");
        assert_eq!(r["result"]["url"], url, "{r}");
        assert_eq!(
            r["result"]["page"]["session"], loaded["result"]["page"]["session"],
            "{r}"
        );
        assert!(r["result"]["page"]["doc_seq"].is_u64(), "{r}");
        let cookies: Vec<&str> = r["result"]["cookies"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c.as_str().unwrap())
            .collect();
        let got: Vec<&str> = cookies
            .iter()
            .map(|c| c.split(';').next().unwrap())
            .collect();
        assert_eq!(got, values, "{r}");
        let root: Vec<&str> = cookies.last().unwrap().split("; ").collect();
        for attr in ["HttpOnly", "SameSite=Strict", "Path=/"] {
            assert!(root.contains(&attr), "{attr}: {root:?}");
        }
        assert!(root.iter().any(|a| a.starts_with("Expires=")), "{root:?}");
        id += 2;
    }
    h.send(&format!(r#"{{"v":1,"id":{id},"method":"shutdown"}}"#));
    let _ = h.recv();
    let (code, _, stderr) = h.finish();
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert!(stderr.contains("method=page_cookies"), "{stderr}");
    assert!(!stderr.contains("marker-"), "{stderr}");
}

/// RENDER-10・TASK-126: クリックで遷移したら `navigated` が真になり、`page` の `doc_seq` が進む。
#[test]
fn interactive_act_reports_navigation() {
    let (l, port) = bind_loopback();
    let mut m = std::collections::HashMap::new();
    m.insert(
        "/from".to_owned(),
        ("text/html", b"<!doctype html><a id=go href=\"/to\" style=\"display:block;width:200px;height:30px\">go</a>".to_vec()),
    );
    m.insert(
        "/to".to_owned(),
        ("text/html", b"<!doctype html><p id=arrived>ok</p>".to_vec()),
    );
    let _stop = serve_routes(l, std::sync::Arc::new(m));
    let (proxy, _pstop) = serve_forwarding_proxy();
    let (mut h, id, snap) = interactive_page(&format!("http://127.0.0.1:{port}/from"), proxy);
    let html = snap["html"].as_str().unwrap().to_owned();
    let r = act_req(
        &mut h,
        id,
        &snap,
        node_of(&html, "go"),
        r#"{"tag":"a","id":"go"}"#,
        r#"{"kind":"click"}"#,
    );
    assert_eq!(r["result"]["navigated"], true, "{r}");
    let before = snap["page"]["doc_seq"].as_u64().unwrap();
    assert!(
        r["result"]["page"]["doc_seq"].as_u64().unwrap() > before,
        "{r}"
    );
    finish_host(h, id + 1);
}

/// RENDER-10・TASK-126・MS-11: フォーカスの無い欄への `press` はクリックしてから送る、折り返したリンクは
/// 最初の行を押す、遷移先の応答が 2 秒以上来なければ待ちを打ち切って `navigated` を偽で返す、主フレームが
/// `about:blank` へ移った後の `act` は `invalid_state`。
#[test]
fn interactive_act_edge_paths() {
    let (l, port) = bind_loopback();
    let out = "document.getElementById('out').textContent";
    let page = format!(
        "<!doctype html><html><head><style>body{{margin:0}}input,button{{display:block;width:200px;height:30px}}</style></head><body>\
<p id=out>none</p>\
<input id=nf onkeydown=\"{out}='nf:'+event.key+':'+(document.activeElement===this)\">\
<div style=\"width:9.5ch;font:16px monospace\">xxxxx <a id=wrap href=\"#\" onclick=\"var r=this.getClientRects();{out}='wrap:'+r.length+':'+(event.clientY>=r[0].top&&event.clientY<r[0].bottom);return false\">aaa bbb</a></div>\
<a id=slow href=\"/slow\" style=\"display:block;width:200px;height:30px\">slow</a>\
</body></html>"
    );
    let mut m = std::collections::HashMap::new();
    m.insert("/edge".to_owned(), ("text/html", page.into_bytes()));
    m.insert(
        "/slow".to_owned(),
        (
            SLOW_HTML,
            b"<!doctype html><button id=blank style=\"display:block;width:200px;height:30px\" onclick=\"location='about:blank'\">B</button>".to_vec(),
        ),
    );
    let _stop = serve_routes(l, std::sync::Arc::new(m));
    let (proxy, _pstop) = serve_forwarding_proxy();
    let (mut h, mut id, mut snap) =
        interactive_page(&format!("http://127.0.0.1:{port}/edge"), proxy);
    let html = snap["html"].as_str().unwrap().to_owned();

    // フォーカスが無ければクリックでフォーカスを移してからキーを送る。
    let r = act_req(
        &mut h,
        id,
        &snap,
        node_of(&html, "nf"),
        r#"{"tag":"input"}"#,
        r#"{"kind":"press","key":"a"}"#,
    );
    assert_eq!(r["result"]["navigated"], false, "{r}");
    id += 1;
    {
        let (t, s2) = out_text(&mut h, id);
        snap = s2;
        assert_eq!(t, "nf:a:true");
    }
    id += 1;

    // 行の途中から始まって折り返したリンク（外接矩形の中心はリンクの文字から外れる）も、最初の行の矩形の中心で押せる。
    let r = act_req(
        &mut h,
        id,
        &snap,
        node_of(&html, "wrap"),
        r#"{"tag":"a","id":"wrap"}"#,
        r#"{"kind":"click"}"#,
    );
    assert!(r["result"]["page"].is_object(), "{r}");
    id += 1;
    {
        let (t, s2) = out_text(&mut h, id);
        snap = s2;
        // 2 行に折り返していて、押した点は最初の行の矩形の中。
        assert_eq!(t, "wrap:2:true");
    }
    id += 1;

    // 遷移先の応答が来ない: 2 秒で待ちを打ち切り、navigated は偽（文書番号はまだ変わっていない）。応答は `act` が
    // 戻ってから解放する。
    let started = std::time::Instant::now();
    let r = act_req(
        &mut h,
        id,
        &snap,
        node_of(&html, "slow"),
        r#"{"tag":"a","id":"slow"}"#,
        r#"{"kind":"click"}"#,
    );
    let took = started.elapsed();
    let since_request = SLOW_ARRIVED
        .lock()
        .unwrap()
        .expect("navigation request reached the server")
        .elapsed();
    assert_eq!(r["result"]["navigated"], false, "{r}");
    assert_eq!(r["result"]["page"], snap["page"], "{r}");
    // 下限: 待ちはこの `act` の中で 2 秒続くため、全体は必ず 2 秒以上。上限: 遷移の要求が届いてから応答までを測り
    // （クリックの処理を外す）、2 秒の打ち切りにプロキシと IPC の余裕を足した 4 秒未満（打ち切りが延びる回帰を拾う）。
    assert!(took >= Duration::from_secs(2), "{took:?}");
    assert!(
        since_request < Duration::from_secs(4),
        "{since_request:?} (total {took:?})"
    );
    SLOW_RELEASE.store(true, std::sync::atomic::Ordering::SeqCst);
    id += 1;

    // 遅れて届いた文書へ移ったら、その文書で about:blank へ移らせる。
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let slow = loop {
        let s = request(&mut h, id, "dom_snapshot");
        id += 1;
        // URL が変わっただけでは本文の解析が済んでいないことがあるため、操作する要素が現れるまで待つ。
        if s["result"]["url"]
            .as_str()
            .is_some_and(|u| u.ends_with("/slow"))
            && s["result"]["html"]
                .as_str()
                .is_some_and(|h| h.contains(r#"id="blank""#))
        {
            break s["result"].clone();
        }
        assert!(std::time::Instant::now() < deadline, "{s}");
        std::thread::sleep(Duration::from_millis(200));
    };
    let shtml = slow["html"].as_str().unwrap().to_owned();
    let r = act_req(
        &mut h,
        id,
        &slow,
        node_of(&shtml, "blank"),
        r#"{"tag":"button","id":"blank"}"#,
        r#"{"kind":"click"}"#,
    );
    assert!(r["result"]["page"].is_object(), "{r}");
    id += 1;
    // クリックは 1 回だけ。about:blank へ移ったことは読み取りだけの dom_snapshot で待つ。
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let r = request(&mut h, id, "dom_snapshot");
        id += 1;
        if r["error"]["kind"] == "invalid_state" {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{r}");
        std::thread::sleep(Duration::from_millis(200));
    }
    // about:blank の上では操作しない（前の取得の page・snapshot のままでも、照合より先に invalid_state で断る）。
    let r = act_req(
        &mut h,
        id,
        &slow,
        node_of(&shtml, "blank"),
        r#"{"tag":"button"}"#,
        r#"{"kind":"click"}"#,
    );
    assert_eq!(r["error"]["kind"], "invalid_state", "{r}");
    finish_host(h, id + 1);
}

/// `RENDER-11`・`SEC-5`・TASK-122: 遷移の途中（ヘッダが届き本文がまだ）に `dom_snapshot` を取っても
/// ページを捨てず（`unsupported`・`not_loaded` にしない）、本文が届いて確認を通るまで期限内で取り直して遷移先を返す。
///
/// サーバーは本文を合図まで書かない。本文の保留中は取得を繰り返し、応答は成功（遷移元）だけ許す。ホストが応答を
/// 2 秒返さなくなったら（遷移先の文書で取り直している）本文を解放し、保留されていた応答が遷移先の DOM（`#arrived`）
/// であることを確かめる。2 秒は解放の合図にだけ使い、「起きない」ことの確認には使わない。
#[test]
fn interactive_snapshot_between_headers_and_body() {
    let (l, port) = bind_loopback();
    let mut m = std::collections::HashMap::new();
    m.insert(
        "/from".to_owned(),
        (
            "text/html",
            b"<!doctype html><a id=go href=\"/to\" style=\"display:block;width:200px;height:30px\">go</a>".to_vec(),
        ),
    );
    m.insert(
        "/to".to_owned(),
        (
            HEAD_FIRST_HTML,
            b"<!doctype html><p id=arrived>ok</p>".to_vec(),
        ),
    );
    let _stop = serve_routes(l, std::sync::Arc::new(m));
    let (proxy, _pstop) = serve_forwarding_proxy();
    let (mut h, mut id, snap) = interactive_page(&format!("http://127.0.0.1:{port}/from"), proxy);
    let html = snap["html"].as_str().unwrap().to_owned();
    let r = act_req(
        &mut h,
        id,
        &snap,
        node_of(&html, "go"),
        r#"{"tag":"a","id":"go"}"#,
        r#"{"kind":"click"}"#,
    );
    id += 1;
    assert_eq!(r["result"]["navigated"], true, "{r}");

    let deadline = std::time::Instant::now() + LIMIT;
    loop {
        assert!(
            std::time::Instant::now() < deadline,
            "the host never stalled"
        );
        h.send(&format!(r#"{{"v":1,"id":{id},"method":"dom_snapshot"}}"#));
        let (raw, released) = h.recv_stalled(Duration::from_secs(2), || {
            HEAD_FIRST_RELEASE.store(true, std::sync::atomic::Ordering::SeqCst)
        });
        let r: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(r["id"], id, "{r}");
        id += 1;
        let url = r["result"]["url"].as_str().unwrap_or_else(|| {
            panic!("dom_snapshot failed during navigation: {r}");
        });
        if !released {
            assert!(url.ends_with("/from"), "{r}");
            continue;
        }
        assert!(url.ends_with("/to"), "{r}");
        assert!(
            r["result"]["html"]
                .as_str()
                .is_some_and(|s| s.contains(r#"id="arrived""#)),
            "{r}"
        );
        break;
    }
    // ページは保たれ、次の取得も遷移先を返す。
    let r = request(&mut h, id, "dom_snapshot");
    assert!(
        r["result"]["url"]
            .as_str()
            .is_some_and(|u| u.ends_with("/to")),
        "{r}"
    );
    finish_host(h, id + 1);
}

// ---- ページの alert() ----

/// `RENDER-3`・`RENDER-4`・設計 §2.1: ページが `alert()` を呼んでも読み込みは止まらず、Servo が書く文字列はフレームの流れにも
/// ログにも出ない（stdout はフレーム専用のまま）。Windows は付け替えないため対象外（既知の制約）。
#[cfg(unix)]
#[test]
fn page_alert_does_not_block_load_or_pollute_stdout() {
    let (l, port) = bind_loopback();
    let mut m = std::collections::HashMap::new();
    let page = concat!(
        "<!doctype html><html><head><script>alert('ALERT_MARKER_1597')</script></head>",
        "<body style=\"margin:0;background:#00ff00\"><script>alert('SECOND_ALERT_1597')</script></body></html>"
    );
    m.insert("/alert".to_owned(), ("text/html", page.as_bytes().to_vec()));
    let _stop = serve_routes(l, std::sync::Arc::new(m));
    let mut h = spawn(&["--stdio"]);
    let _hello = h.recv();
    let mut id = 1;
    load_page(&mut h, &mut id, &format!("http://127.0.0.1:{port}/alert"));
    let img = shoot(&mut h, &mut id);
    assert!(fraction(&img, 0, img.width(), is_green) > 0.9);
    // 同じホストで続けて読み込める。
    load_page(&mut h, &mut id, &format!("http://127.0.0.1:{port}/alert"));
    id += 1;
    h.send(&format!(r#"{{"v":1,"id":{id},"method":"shutdown"}}"#));
    assert_eq!(h.recv(), format!(r#"{{"v":1,"id":{id},"result":{{}}}}"#));
    let (code, rest, stderr) = h.finish();
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert_eq!(rest, 0, "stdout must contain frames only");
    assert!(!stderr.contains("ALERT_MARKER_1597"), "{stderr}");
    assert!(!stderr.contains("SECOND_ALERT_1597"), "{stderr}");
}

/// `probe` に `paths` の要求がすべて届くまで、ホストへ要求を送らずに待つ（期限 10 秒）。届いた要求には空の HTML を
/// 返す。期限までに揃わなければ、届いた経路を添えて失敗させる。
fn wait_for_requests(probe: &TcpListener, paths: &[&str]) {
    let until = Instant::now() + Duration::from_secs(10);
    let mut seen = Vec::new();
    while !paths.iter().all(|p| seen.iter().any(|s: &String| s == p)) {
        assert!(
            Instant::now() < until,
            "requests did not arrive while the host waited: want {paths:?}, got {seen:?}"
        );
        let Ok((mut conn, _)) = probe.accept() else {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        };
        let _ = conn.set_nonblocking(false);
        let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
        let mut buf = [0u8; 4096];
        let n = conn.read(&mut buf).unwrap_or(0);
        let req = String::from_utf8_lossy(&buf[..n]);
        if let Some(path) = req.split(' ').nth(1) {
            seen.push(path.to_owned());
        }
        let _ = conn.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
    }
}

/// `AISNAP-18`・TASK-129: ホストは次の要求を待つ間もイベントループを回す。クリックの
/// 1 秒後にページが始める fetch・XHR と遷移の要求が、ホストへ要求を送らない間に届くことを期限つきで待つ
/// （`act` は遷移の要求を `ACT_SETTLE` しか待たないため、1 秒後の要求は `act` の中では出ない）。
#[test]
fn interactive_page_progresses_while_host_waits_for_requests() {
    let (l, port) = bind_loopback();
    let (probe, probe_port) = bind_loopback();
    probe.set_nonblocking(true).expect("nonblocking");
    let to = format!("http://127.0.0.1:{probe_port}");
    let button = "style=\"display:block;width:200px;height:30px\"";
    let html = format!(
        "<!doctype html>\
<button id=fx {button} onclick=\"setTimeout(function(){{fetch('{to}/fetch');\
var x=new XMLHttpRequest();x.open('GET','{to}/xhr');x.send()}},1000)\">fx</button>\
<button id=nav {button} onclick=\"setTimeout(function(){{location='{to}/nav'}},1000)\">nav</button>"
    );
    let mut m = std::collections::HashMap::new();
    m.insert("/from".to_owned(), ("text/html", html.into_bytes()));
    let _stop = serve_routes(l, std::sync::Arc::new(m));
    let (proxy, _pstop) = serve_forwarding_proxy();
    let (mut h, mut id, snap) = interactive_page(&format!("http://127.0.0.1:{port}/from"), proxy);
    let html = snap["html"].as_str().unwrap().to_owned();

    let r = act_req(
        &mut h,
        id,
        &snap,
        node_of(&html, "fx"),
        r#"{"tag":"button","id":"fx"}"#,
        r#"{"kind":"click"}"#,
    );
    id += 1;
    assert!(r["result"].is_object(), "{r}");
    wait_for_requests(&probe, &["/fetch", "/xhr"]);

    let r = act_req(
        &mut h,
        id,
        &snap,
        node_of(&html, "nav"),
        r#"{"tag":"button","id":"nav"}"#,
        r#"{"kind":"click"}"#,
    );
    id += 1;
    assert_eq!(r["result"]["navigated"], false, "{r}");
    wait_for_requests(&probe, &["/nav"]);
    finish_host(h, id);
}

/// S-1 の fixture（設計 `cdp-screenshot-frozen-render.md`「実機の確認の結果」と同じ形）。スクリプトの全形
/// （パース中の classic・`document.write`・`body` の `onload`・画像の `onerror`・`setTimeout`・module）が、
/// それぞれ印の要素を足す。`#static` だけがスクリプトなしで描かれる（緑の 100x100）。
const FROZEN_BODY: &str = "<html><head><meta charset=\"shift_jis\"><title>frozen</title>\
<script>document.write('<div id=\"ran_write\">w</div>');</script></head>\
<body style=\"margin:0\" onload=\"var d=document.createElement('div');d.id='ran_onload';d.textContent='o';document.body.appendChild(d)\">\
<div id=\"static\" style=\"width:100px;height:100px;background:#0f0\">s</div><div id=\"字\">字</div>\
<noscript><div id=\"ns\">n</div></noscript>\
<img src=\"/missing.png\" onerror=\"var d=document.createElement('div');d.id='ran_onerror';d.textContent='e';document.body.appendChild(d)\">\
<script>var d=document.createElement('div');d.id='ran_inline';d.textContent='i';document.body.appendChild(d);\
setTimeout(function(){var e=document.createElement('div');e.id='ran_timer';e.textContent='t';document.body.appendChild(e)},0);</script>\
<script type=\"module\">var d=document.createElement('div');d.id='ran_module';d.textContent='m';document.body.appendChild(d);</script>\
</body></html>";

/// S-1 の印の要素。
const FROZEN_MARKS: [&str; 6] = [
    "ran_write",
    "ran_inline",
    "ran_module",
    "ran_onload",
    "ran_onerror",
    "ran_timer",
];

/// 届いた要求のパスを記録するループバックサーバー。`/control` に [`FROZEN_BODY`]、それ以外は 404 を返す。
fn serve_recording(
    listener: TcpListener,
) -> (
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    mpsc::Sender<()>,
) {
    let paths = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = paths.clone();
    listener.set_nonblocking(true).expect("nonblocking");
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        while stop_rx.try_recv().is_err() {
            let Ok((mut conn, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            };
            let seen = seen.clone();
            std::thread::spawn(move || {
                let _ = conn.set_nonblocking(false);
                let mut buf = [0u8; 4096];
                let n = conn.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req.split(' ').nth(1).unwrap_or("/").to_owned();
                // 応答の前に記録する（ホストが応答を受けた時点で記録は済んでいる）。
                seen.lock().unwrap().push(path.clone());
                let (status, body) = if path == "/control" {
                    ("200 OK", FROZEN_BODY)
                } else {
                    ("404 Not Found", "")
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = conn.write_all(head.as_bytes());
                let _ = conn.write_all(body.as_bytes());
            });
        }
    });
    (paths, stop_tx)
}

/// base64 の符号化（`load_frozen` の `html` を作るためだけ）。
fn encode_b64(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in bytes.chunks(3) {
        let n = c
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            s.push(if i <= c.len() {
                A[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    s
}

/// `visibility` の結果（成功の `result` か、エラーの `kind`）。
fn visibility_of(h: &mut Host, id: &mut u64, id_attr: &str) -> serde_json::Value {
    *id += 1;
    h.send(&format!(
        r##"{{"v":1,"id":{id},"method":"visibility","params":{{"selector":"#{id_attr}"}}}}"##
    ));
    let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    r.get("result")
        .cloned()
        .unwrap_or_else(|| r["error"]["kind"].clone())
}

/// `load_frozen` で `http://127.0.0.1:{port}/p#x` に [`FROZEN_BODY`] の写しを描く。結果は文書番号。
fn load_frozen(h: &mut Host, id: &mut u64, port: u16) -> u64 {
    load_frozen_at(h, id, &format!("http://127.0.0.1:{port}/p#x"))
}

/// `load_frozen` で `url` に [`FROZEN_BODY`] の写しを描く。結果は文書番号。
fn load_frozen_at(h: &mut Host, id: &mut u64, url: &str) -> u64 {
    load_frozen_html(h, id, url, FROZEN_BODY)
}

/// `load_frozen` で `url` に `html` の写しを描く。結果は文書番号。
fn load_frozen_html(h: &mut Host, id: &mut u64, url: &str, html: &str) -> u64 {
    *id += 1;
    h.send(&format!(
        r#"{{"v":1,"id":{id},"method":"load_frozen","params":{{"url":"{url}","html":"{}"}}}}"#,
        encode_b64(html.as_bytes())
    ));
    let r: serde_json::Value = serde_json::from_str(&h.recv()).unwrap();
    r["result"]["doc_seq"]
        .as_u64()
        .unwrap_or_else(|| panic!("{r}"))
}

/// `load_frozen` のページを、文書番号 `seq` を付けて撮る（`params` に `doc_seq` を足す）。
fn shoot_frozen(
    h: &mut Host,
    id: &mut u64,
    seq: u64,
    mut params: serde_json::Value,
) -> serde_json::Value {
    params["doc_seq"] = seq.into();
    request_with(h, id, "screenshot", &params)
}

/// 応答の PNG を画像にする。
fn png_of(r: &serde_json::Value) -> image::RgbaImage {
    let png = decode_b64(r["result"]["data_base64"].as_str().expect("data_base64"));
    image::load_from_memory(&png).expect("png").to_rgba8()
}

/// `params` を付けた要求の応答。
fn request_with(
    h: &mut Host,
    id: &mut u64,
    method: &str,
    params: &serde_json::Value,
) -> serde_json::Value {
    *id += 1;
    h.send(&format!(
        r#"{{"v":1,"id":{id},"method":"{method}","params":{params}}}"#
    ));
    serde_json::from_str(&h.recv()).unwrap()
}

/// TASK-135・`CDP-8`・S-1・S-2（設計 `cdp-screenshot-frozen-render.md`）: 同じ fixture を `load` で描いた対照では
/// 6 つの印がすべて現れ、`load_frozen` で描くと 1 つも無い（CSP の `sandbox` が効く。Servo の版上げで効かなくなれば落ちる。
/// T-11）。写しは要素を選んだ撮影（無い要素は not_found）と全体の撮影で確かめる。`load_frozen` の主フレームの文書はホストが
/// 取りに行かず（ループバックに `/p` が届かない。差し替えが外れたら落ちる）、画像はホストが自分で取得する。
/// `<meta charset>` が別の文字コードでも UTF-8 で読ませる（T-12）。撮った後はページを閉じる（以後は not_loaded）。
#[test]
fn s1_s2_load_frozen_stops_every_script_form() {
    let (listener, port) = bind_loopback();
    let (paths, stop) = serve_recording(listener);

    // 対照: 印は後から現れうる（timer 等）ため、現れるまで待つ（現れることの確認だけを待つ）。
    let mut h = spawn(&["--stdio"]);
    let _hello = h.recv();
    let mut id = 0;
    load_page(&mut h, &mut id, &format!("http://127.0.0.1:{port}/control"));
    for mark in FROZEN_MARKS {
        let start = Instant::now();
        while visibility_of(&mut h, &mut id, mark) != serde_json::json!({"visible": true}) {
            assert!(start.elapsed() < Duration::from_secs(10), "control: {mark}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    finish_host(h, id + 1);
    let control_requests = paths.lock().unwrap().len();

    // 写し: 新しいホストで、fragment 付きの URL に同じ fixture を描く。写しに答えるのは直後の撮影だけのため、
    // 確かめるたびに描き直す（`load_frozen_page_answers_only_the_next_screenshot`）。
    let mut h = spawn(&["--stdio"]);
    let _hello = h.recv();
    let mut id = 0;
    // 印も `noscript` の中身（設計「実機の確認の結果」。テキストのまま）も要素にならない。
    let absent: Vec<String> = FROZEN_MARKS
        .iter()
        .chain(&["ns"])
        .map(|m| format!("#{m}"))
        .collect();
    let seq = load_frozen(&mut h, &mut id, port);
    let r = shoot_frozen(
        &mut h,
        &mut id,
        seq,
        serde_json::json!({"selector": absent.join(", ")}),
    );
    assert_eq!(r["error"]["kind"], "not_found", "frozen: {r}");
    // `Content-Type` の charset が `<meta charset>` より先に採られ、UTF-8 のまま読まれる（T-12）。
    let seq = load_frozen(&mut h, &mut id, port);
    let r = shoot_frozen(&mut h, &mut id, seq, serde_json::json!({"selector": "#字"}));
    assert!(r["result"]["data_base64"].is_string(), "{r}");
    let seq = load_frozen(&mut h, &mut id, port);
    let img = png_of(&shoot_frozen(&mut h, &mut id, seq, serde_json::json!({})));
    assert!(
        is_green(img.get_pixel(50, 50).0),
        "{:?}",
        img.get_pixel(50, 50)
    );
    assert_eq!(
        visibility_of(&mut h, &mut id, "static"),
        serde_json::json!("not_loaded")
    );
    finish_host(h, id + 1);
    let _ = stop.send(());

    let frozen = paths.lock().unwrap().split_off(control_requests);
    assert!(!frozen.iter().any(|p| p.starts_with("/p")), "{frozen:?}");
    assert!(frozen.iter().any(|p| p == "/missing.png"), "{frozen:?}");
}

/// TASK-135・`CDP-8`（設計 `cdp-screenshot-frozen-render.md`「撮る流れ」の 9）: `load_frozen` のページに答えるのは
/// 直後の撮影だけ。要求の検証で断った撮影（空のセレクタ・`full_page` とセレクタの併用）・撮る前に断った撮影
/// （不正なセレクタ・`doc_seq` なし・違う `doc_seq`〔流れ 8〕）・撮影以外の要求（`visibility`。写しに答えず not_loaded）の
/// どれでもページを閉じ、次の撮影は not_loaded。
#[test]
fn load_frozen_page_answers_only_the_next_screenshot() {
    let (listener, port) = bind_loopback();
    let (_paths, stop) = serve_recording(listener);
    let mut h = spawn(&["--stdio"]);
    let _hello = h.recv();
    let mut id = 0;
    for (method, params, kind) in [
        (
            "screenshot",
            serde_json::json!({"selector": ""}),
            "invalid_params",
        ),
        (
            "screenshot",
            serde_json::json!({"full_page": true, "selector": "#static"}),
            "invalid_params",
        ),
        (
            "screenshot",
            serde_json::json!({"selector": "#a\n"}),
            "invalid_params",
        ),
        ("screenshot", serde_json::json!({}), "invalid_params"),
        (
            "screenshot",
            serde_json::json!({"doc_seq": 9_007_199_254_740_991_u64}),
            "stale",
        ),
        (
            "visibility",
            serde_json::json!({"selector": "#static"}),
            "not_loaded",
        ),
    ] {
        load_frozen(&mut h, &mut id, port);
        let r = request_with(&mut h, &mut id, method, &params);
        assert_eq!(r["error"]["kind"], kind, "{method} {params}: {r}");
        let r = request_with(&mut h, &mut id, "screenshot", &serde_json::json!({}));
        assert_eq!(
            r["error"]["kind"], "not_loaded",
            "after {method} {params}: {r}"
        );
    }
    finish_host(h, id + 1);
    let _ = stop.send(());
}

/// TASK-135・`CDP-8`: `load_frozen` の写しは同じ Engine の後の `load` に残らない。写しを描いた URL を続けて
/// `load` すると、ホストが本物の文書を取りに行き（ループバックに届く）、スクリプトが動く（印が現れる）。Servo 0.8.0 では
/// 差し替えの応答は HTTP キャッシュに入らない（格納は `http_network_or_cache_fetch` だけで、差し替えはその手前の
/// `main_fetch` で終わる）。版上げで写しがキャッシュから返るようになれば、要求が届かず印も現れないため落ちる。
#[test]
fn load_after_load_frozen_fetches_the_real_document() {
    let (listener, port) = bind_loopback();
    let (paths, stop) = serve_recording(listener);
    let mut h = spawn(&["--stdio"]);
    let _hello = h.recv();
    let mut id = 0;
    let url = format!("http://127.0.0.1:{port}/control");
    let seq = load_frozen_at(&mut h, &mut id, &url);
    let img = png_of(&shoot_frozen(&mut h, &mut id, seq, serde_json::json!({})));
    assert!(is_green(img.get_pixel(50, 50).0));
    assert!(!paths.lock().unwrap().iter().any(|p| p == "/control"));
    load_page(&mut h, &mut id, &url);
    assert!(paths.lock().unwrap().iter().any(|p| p == "/control"));
    let start = Instant::now();
    while visibility_of(&mut h, &mut id, "ran_inline") != serde_json::json!({"visible": true}) {
        assert!(start.elapsed() < Duration::from_secs(10), "ran_inline");
        std::thread::sleep(Duration::from_millis(50));
    }
    finish_host(h, id + 1);
    let _ = stop.send(());
}

/// S-3 の fixture。名前付きの要素（`document` の `childNodes`・`firstChild` などを上書きしうる名前、`window` の
/// `Node`・`Reflect` と同じ名前。Servo 0.8.0 の `document`・`form` の名前付きプロパティは組み込みを上書きしないため、
/// 上書きへの守りは `dom.rs` の単体試験〔節点のプロパティを直に読まない〕が見る）・`<meta charset>` と違う文字コードの属性・iframe・開いた / 閉じた宣言的 shadow root・SVG を持つ。
const INSPECT_BODY: &str = "<html><head><meta charset=\"shift_jis\"><title>t</title></head><body>\
<form name=\"childNodes\"><input name=\"firstChild\"></form><img name=\"nextSibling\"><img name=\"Reflect\">\
<div id=\"Node\" data-x=\"値\">字</div><iframe></iframe>\
<div><template shadowrootmode=\"open\"><span>o</span></template></div>\
<div><template shadowrootmode=\"closed\"><span>c</span></template></div>\
<svg><circle r=\"1\"></circle></svg></body></html>";

/// TASK-135・`CDP-8`・S-3（設計 `cdp-screenshot-frozen-render.md` の流れ 6・T-3・T-12）: `inspect_dom` は写しの要素を前順に
/// 並べ（名前付きの要素があっても並びが変わらない。shadow root の中・宣言の `template` は並びに出ない）、別の文書の数と
/// 開いた shadow root の数を返す。`<meta charset>` が別の文字コードでも属性は UTF-8 で読まれる。ページは残り、続けて
/// 同じ `doc_seq` で撮れる。`load` で作ったページには `invalid_state` で、そのページは閉じない。
#[test]
fn s3_inspect_dom_lists_frozen_elements() {
    use serde_json::json;
    let (listener, port) = bind_loopback();
    let (_paths, stop) = serve_recording(listener);
    let mut h = spawn(&["--stdio"]);
    let _hello = h.recv();
    let mut id = 0;
    let r = request_with(&mut h, &mut id, "inspect_dom", &json!({}));
    assert_eq!(r["error"]["kind"], "not_loaded", "{r}");

    let seq = load_frozen_html(
        &mut h,
        &mut id,
        &format!("http://127.0.0.1:{port}/p"),
        INSPECT_BODY,
    );
    let r = request_with(&mut h, &mut id, "inspect_dom", &json!({}));
    let res = &r["result"];
    assert_eq!(res["doc_seq"], seq, "{r}");
    assert_eq!(
        (&res["frames"], &res["shadow_roots"]),
        (&json!(1), &json!(1)),
        "{r}"
    );
    let names: Vec<&str> = res["elements"]
        .as_array()
        .expect("elements")
        .iter()
        .map(|e| e["name"].as_str().expect("name"))
        .collect();
    assert_eq!(
        names,
        [
            "html", "head", "meta", "title", "body", "form", "input", "img", "img", "div",
            "iframe", "div", "div", "svg", "circle"
        ],
        "{r}"
    );
    let html = "http://www.w3.org/1999/xhtml";
    assert_eq!(
        res["elements"][9],
        json!({"ns": html, "name": "div", "attrs": [["id", "Node"], ["data-x", "値"]]})
    );
    assert_eq!(
        res["elements"][14]["ns"], "http://www.w3.org/2000/svg",
        "{r}"
    );
    // 2 度目の検査も同じ答えで、ページは残る（撮影の前に何度読んでもよい）。
    let again = request_with(&mut h, &mut id, "inspect_dom", &json!({}));
    assert_eq!(again["result"], r["result"]);
    let shot = shoot_frozen(&mut h, &mut id, seq, json!({}));
    assert!(shot["result"]["data_base64"].is_string(), "{shot}");
    let r = request_with(&mut h, &mut id, "inspect_dom", &json!({}));
    assert_eq!(r["error"]["kind"], "not_loaded", "after shot: {r}");

    load_page(&mut h, &mut id, &format!("http://127.0.0.1:{port}/control"));
    let r = request_with(&mut h, &mut id, "inspect_dom", &json!({}));
    assert_eq!(r["error"]["kind"], "invalid_state", "{r}");
    assert_eq!(
        visibility_of(&mut h, &mut id, "static"),
        json!({"visible": true})
    );
    finish_host(h, id + 1);
    let _ = stop.send(());
}

/// TASK-135・`CDP-8`（設計の流れ 9）: `inspect_dom` が `too_large` を返したら `load_frozen` のページを閉じ、同じ番号でも
/// 撮れない（`not_loaded`）。見積もりで断る経路（値の短い属性を大量に並べる。検査のスクリプトの中で断る）と、応答
/// フレームの長さで断る経路（見積もりは小さいが JSON のエスケープで膨らむ値。`discard_snapshot`）の両方。
#[test]
fn inspect_dom_too_large_closes_frozen_page() {
    use serde_json::json;
    let (listener, port) = bind_loopback();
    let (_paths, stop) = serve_recording(listener);
    let mut h = spawn(&["--stdio"]);
    let _hello = h.recv();
    let mut id = 0;
    let url = format!("http://127.0.0.1:{port}/p");
    // 見積もりは要素 1 つで名前 + 64、値の空の属性 1 つで名前 + 8。`<p a0 a1 a2>` は 1 つ 95 で、14 万個で応答の上限
    // （12 MiB）を超える約 13.3 MB（要素の上限 20 万未満）。debug ビルドの Servo の解析と検査は要素・属性の数で伸び、
    // `load_frozen` の期限（30 s）に近づくため、見積もりの大きい要素で数を抑える。
    let many = format!("<body>{}</body>", "<p a0 a1 a2>".repeat(140_000));
    let escaped = format!(
        "<body><i title=\"{}\"></i></body>",
        "\u{1}".repeat(2_200_000)
    );
    for (case, html) in [("many attrs", many), ("escaped", escaped)] {
        let seq = load_frozen_html(&mut h, &mut id, &url, &html);
        let r = request_with(&mut h, &mut id, "inspect_dom", &json!({}));
        assert_eq!(r["error"]["kind"], "too_large", "{case}: {r}");
        let r = shoot_frozen(&mut h, &mut id, seq, json!({}));
        assert_eq!(r["error"]["kind"], "not_loaded", "{case}: {r}");
    }
    finish_host(h, id + 1);
    let _ = stop.send(());
}

/// S-4 の fixture: 高さ 3000px の緑の文書。`resize` で赤に塗るハンドラを持つ（スクリプトが動けば全ページの撮影で赤くなる）。
const RESIZE_BODY: &str = "<html><head><title>r</title>\
<script>addEventListener('resize', function(){document.body.style.background='#f00'});</script></head>\
<body style=\"margin:0;background:#0f0\" onresize=\"document.body.style.background='#f00'\">\
<div style=\"height:3000px\"></div></body></html>";

/// TASK-135・`CDP-8`・S-4（設計 `cdp-screenshot-frozen-render.md`「表示範囲と全ページ」）: `load_frozen` のページの全ページの撮影は
/// 描画先を文書の高さまで伸ばしても `resize` のハンドラが動かない（上端も下端も緑）。撮った後はページを閉じるため、
/// 元の大きさへの戻しはこのページでは観測できない（`load` のページの全ページの撮影の試験が見る）。
/// 対照: 同じ文書を `load` で描くと、全ページの撮影でハンドラが動いて赤くなる（ハンドラが効かなくなれば落ちる）。
#[test]
fn s4_frozen_full_page_does_not_run_resize_handlers() {
    use serde_json::json;
    let (port, srv, stop) = serve_http_with(RESIZE_BODY, false);
    let mut h = spawn(&["--stdio"]);
    let _hello = h.recv();
    let mut id = 0;
    let url = format!("http://127.0.0.1:{port}/r");
    load_page(&mut h, &mut id, &url);
    let r = request_with(&mut h, &mut id, "screenshot", &json!({"full_page": true}));
    assert!(is_red(png_of(&r).get_pixel(640, 10).0), "control");
    let url = url.as_str();
    let seq = load_frozen_html(&mut h, &mut id, url, RESIZE_BODY);
    let r = shoot_frozen(&mut h, &mut id, seq, json!({"full_page": true}));
    assert_eq!(
        (&r["result"]["width"], &r["result"]["height"]),
        (&json!(1280), &json!(3000)),
        "{r}"
    );
    let img = png_of(&r);
    for y in [10, 2990] {
        assert!(
            is_green(img.get_pixel(640, y).0),
            "y={y} {:?}",
            img.get_pixel(640, y)
        );
    }
    finish_host(h, id + 1);
    let _ = stop.send(());
    let _ = srv.join();
}

/// TASK-135・`CDP-8`: 写しの範囲の撮影。外側の画素へ丸め、左・上へはみ出した部分は切り、下へはみ出した部分は描画先を伸ばして
/// 写す（`resize` のハンドラは動かない）。写る部分なしは `not_actionable`、上限超えは `too_large`。どう終わっても 1 回でページを
/// 閉じる。`load` のページの範囲の撮影は `render9_load_page_clip_matches_full_page`。
#[test]
fn cdp8_frozen_clip_crops_and_checks_bounds() {
    use serde_json::json;
    let html = ELEMENT_BODY.replace("<body ", "<body onresize=\"document.body.innerHTML=''\" ");
    let (port, srv, stop) = serve_http_with(ELEMENT_BODY, false);
    let mut h = spawn(&["--stdio"]);
    let _hello = h.recv();
    let mut id = 0;
    let url = format!("http://127.0.0.1:{port}/c");
    let clip = |x: f64, y: f64, width: f64, height: f64| json!({"clip": {"x": x, "y": y, "width": width, "height": height}});
    let blue = |p: [u8; 4]| p[2] > 200 && p[0] < 60 && p[1] < 60;

    // `#a` は (10, 20) から 100x50 の赤、`#low` は (0, 1500) から 200x100 の青。
    for (params, size, red, is_blue) in [
        (clip(10.0, 20.0, 100.0, 50.0), (100, 50), true, false),
        (clip(10.5, 20.5, 99.0, 49.0), (100, 50), true, false),
        (clip(-10.0, -5.0, 120.0, 75.0), (110, 70), true, false),
        (clip(0.0, 1500.0, 200.0, 100.0), (200, 100), false, true),
        (clip(1270.0, 100.0, 100.0, 10.0), (10, 10), false, false),
    ] {
        let seq = load_frozen_html(&mut h, &mut id, &url, &html);
        let r = shoot_frozen(&mut h, &mut id, seq, params.clone());
        let img = png_of(&r);
        assert_eq!((img.width(), img.height()), size, "{params}");
        let mid = img.get_pixel(size.0 / 2, size.1 / 2).0;
        assert_eq!(
            (is_red(mid), blue(mid)),
            (red, is_blue),
            "{params}: {mid:?}"
        );
        let r = shoot_frozen(&mut h, &mut id, seq, params);
        assert_eq!(r["error"]["kind"], "not_loaded", "{r}");
    }
    for (params, kind) in [
        (clip(0.0, 0.0, 0.0, 10.0), "not_actionable"),
        (clip(1280.0, 0.0, 10.0, 10.0), "not_actionable"),
        (clip(0.0, -10.0, 10.0, 10.0), "not_actionable"),
        (clip(0.0, 16_384.0, 10.0, 1.0), "too_large"),
    ] {
        let seq = load_frozen_html(&mut h, &mut id, &url, &html);
        let r = shoot_frozen(&mut h, &mut id, seq, params.clone());
        assert_eq!(r["error"]["kind"], kind, "{params}: {r}");
        let r = shoot_frozen(&mut h, &mut id, seq, json!({}));
        assert_eq!(r["error"]["kind"], "not_loaded", "{r}");
    }
    // `doc_seq` の照合は範囲の撮影にも効く。
    for (extra, kind) in [(json!(null), "invalid_params"), (json!(0), "stale")] {
        load_frozen_html(&mut h, &mut id, &url, &html);
        let mut params = clip(0.0, 0.0, 10.0, 10.0);
        if !extra.is_null() {
            params["doc_seq"] = extra;
        }
        let r = request_with(&mut h, &mut id, "screenshot", &params);
        assert_eq!(r["error"]["kind"], kind, "{params}: {r}");
    }

    finish_host(h, id + 1);
    let _ = stop.send(());
    let _ = srv.join();
}

/// M-1・M-2 の fixture。`#t` は枠・余白・割合の幅を持つ赤い箱。続けて平行移動・拡大・拡大の子・描かれない要素・線の無い枠を並べる。
/// 最初の要素の並びは html・head・script・body・img・img で、`#t` は 6 番目（0 から）。
const MEASURE_BODY: &str = "<html><head><script>\
Element.prototype.getBoundingClientRect = function(){ return {x:1,y:2,left:1,top:2,width:3,height:4,right:4,bottom:6}; };\
Element.prototype.getClientRects = function(){ return []; };\
CSSStyleDeclaration.prototype.getPropertyValue = function(){ return 'fake'; };\
window.getComputedStyle = function(){ return {display:'block',visibility:'visible'}; };\
</script></head><body style=\"margin:0\">\
<img name=\"getComputedStyle\" style=\"display:none\"><img name=\"DOMRectList\" style=\"display:none\">\
<div id=\"t\" style=\"height:40px;margin:20px 50% 0 30px;border:3px solid #f00;padding:4px;background:#f00;cursor:pointer\"></div>\
<div style=\"height:10px;transform:translate(5px,0);cursor:url(x.png),auto\"></div>\
<div style=\"height:10px;width:10px;transform:scale(2)\"><p style=\"margin:0\"></p></div>\
<div style=\"display:none\"></div>\
<div style=\"height:10px;border:5px none\"></div></body></html>";

/// TASK-135・`CDP-8`・M-1（設計 `cdp-element-screenshot.md`「確認」）: `measure_frozen` の矩形は、同じ写しを撮った画像で要素の色が
/// 占める範囲と、要素の撮影の大きさに一致する。画面の大きさが変われば矩形も変わる。並びは `inspect_dom` と同じ件数で、
/// 見た目の値・枠の幅は決まりどおり（平行移動は測る。拡大とその子は `edges` なし。描かれない要素は矩形なし）。
#[test]
fn m1_measured_rect_matches_screenshot_pixels() {
    use serde_json::json;
    let (listener, port) = bind_loopback();
    let (_paths, stop) = serve_recording(listener);
    let mut h = spawn(&["--stdio"]);
    let _hello = h.recv();
    let mut id = 0;
    let url = format!("http://127.0.0.1:{port}/p");
    for (vw, vh) in [(1280, 720), (800, 600)] {
        let size = json!({"width": vw, "height": vh});
        let r = request_with(&mut h, &mut id, "set_viewport", &size);
        assert_eq!(r["result"], json!({}), "{r}");
        let seq = load_frozen_html(&mut h, &mut id, &url, MEASURE_BODY);
        let dom = request_with(&mut h, &mut id, "inspect_dom", &json!({}));
        let r = request_with(&mut h, &mut id, "measure_frozen", &json!({"doc_seq": seq}));
        let (els, styles) = (&r["result"]["elements"], &r["result"]["styles"]);
        assert_eq!(r["result"]["doc_seq"], seq, "{r}");
        let count = |v: &serde_json::Value| v.as_array().map(Vec::len);
        assert_eq!(count(els), count(&dom["result"]["elements"]), "{r}");
        let style = |i: usize| &styles[els[i][0].as_u64().expect("style") as usize];
        let nums = |v: &serde_json::Value| -> Vec<f64> {
            let v = v.as_array().expect("array");
            v.iter().map(|n| n.as_f64().expect("number")).collect()
        };

        let half = f64::from(vw) / 2.0;
        let rect = nums(&els[6])[1..].to_vec();
        assert_eq!(rect, [30.0, 20.0, half - 30.0, 54.0], "{r}");
        assert_eq!(
            nums(&style(6)["edges"]),
            [
                20.0, half, 0.0, 30.0, 3.0, 3.0, 3.0, 3.0, 4.0, 4.0, 4.0, 4.0
            ]
        );
        assert_eq!(style(6)["display"], "block");
        assert_eq!(style(6)["visibility"], "visible");
        assert_eq!(style(6)["cursor"], "pointer");
        // 平行移動は測る。`cursor: url(…)` は null。
        assert_eq!(nums(&els[7])[1..], [5.0, 74.0, f64::from(vw), 10.0], "{r}");
        assert_eq!(nums(&style(7)["edges"]), [0.0; 12]);
        assert_eq!(style(7)["cursor"], json!(null));
        for warped in [8, 9] {
            assert_eq!(style(warped)["edges"], json!(null), "{warped}: {r}");
            assert_eq!(count(&els[warped]), Some(5), "{warped}: {r}");
        }
        assert_eq!(count(&els[10]), Some(1), "{r}");
        assert_eq!(style(10)["display"], "none");
        assert_eq!(nums(&style(11)["edges"]), [0.0; 12], "border none");

        let seq = load_frozen_html(&mut h, &mut id, &url, MEASURE_BODY);
        let img = png_of(&shoot_frozen(&mut h, &mut id, seq, json!({})));
        assert_eq!((img.width(), img.height()), (vw, vh));
        let red = || img.enumerate_pixels().filter(|(_, _, p)| is_red(p.0));
        let (x0, x1) = (red().map(|p| p.0).min(), red().map(|p| p.0).max());
        let (y0, y1) = (red().map(|p| p.1).min(), red().map(|p| p.1).max());
        let [x0, x1, y0, y1] = [x0, x1, y0, y1].map(|v| f64::from(v.expect("red")));
        assert_eq!([x0, y0, x1 - x0 + 1.0, y1 - y0 + 1.0], rect[..]);
        let seq = load_frozen_html(&mut h, &mut id, &url, MEASURE_BODY);
        let img = png_of(&shoot_frozen(
            &mut h,
            &mut id,
            seq,
            json!({"selector": "#t"}),
        ));
        assert_eq!([f64::from(img.width()), f64::from(img.height())], rect[2..]);
    }
    finish_host(h, id + 1);
    let _ = stop.send(());
}

/// TASK-135・`CDP-8`・M-2（設計 `cdp-element-screenshot.md`「確認」）: ページが測る関数を上書きし、同じ名前の要素を置いても、
/// 上書きの無い同じ形の HTML と同じ値になる。対照: `load` で描くと上書きが効く（`bounding_box` が偽の値になる）。
/// `load` のページは `invalid_state` で残る。測定は 1 回だけで、番号違い（`stale`）・不正な params でもページを閉じる。
#[test]
fn m2_measure_frozen_ignores_page_overrides_and_answers_once() {
    use serde_json::json;
    let (port, srv, stop) = serve_http_with(MEASURE_BODY, false);
    let mut h = spawn(&["--stdio"]);
    let _hello = h.recv();
    let mut id = 0;
    let url = format!("http://127.0.0.1:{port}/m");
    let r = request_with(&mut h, &mut id, "measure_frozen", &json!({"doc_seq": 0}));
    assert_eq!(r["error"]["kind"], "not_loaded", "{r}");

    let (head, rest) = MEASURE_BODY.split_once("<script>").expect("script");
    let (_, rest) = rest.split_once("</script>").expect("script end");
    let plain = format!("{head}<script></script>{rest}").replace("name=", "data-x=");
    let mut results = Vec::new();
    for html in [MEASURE_BODY, &plain] {
        let seq = load_frozen_html(&mut h, &mut id, &url, html);
        let params = json!({"doc_seq": seq});
        let mut r = request_with(&mut h, &mut id, "measure_frozen", &params);
        assert_eq!(r["result"]["doc_seq"], seq, "{r}");
        r["result"]["doc_seq"] = json!(null);
        results.push(r["result"].take());
        let r = request_with(&mut h, &mut id, "measure_frozen", &params);
        assert_eq!(r["error"]["kind"], "not_loaded", "second: {r}");
    }
    assert_eq!(results[0], results[1]);

    for (wrong, kind) in [
        (json!({"doc_seq": 0}), "stale"),
        (json!({}), "invalid_params"),
    ] {
        let seq = load_frozen_html(&mut h, &mut id, &url, MEASURE_BODY);
        let r = request_with(&mut h, &mut id, "measure_frozen", &wrong);
        assert_eq!(r["error"]["kind"], kind, "{r}");
        let r = request_with(&mut h, &mut id, "measure_frozen", &json!({"doc_seq": seq}));
        assert_eq!(r["error"]["kind"], "not_loaded", "after {kind}: {r}");
    }

    load_page(&mut h, &mut id, &url);
    let r = request_with(&mut h, &mut id, "measure_frozen", &json!({"doc_seq": 0}));
    assert_eq!(r["error"]["kind"], "invalid_state", "{r}");
    let r = request_with(&mut h, &mut id, "bounding_box", &json!({"selector": "#t"}));
    assert_eq!(r["result"]["width"], 3.0, "control: {r}");
    finish_host(h, id + 1);
    let _ = stop.send(());
    let _ = srv.join();
}

/// 画面の外の印 `#t`（赤。最後の要素）を、位置 `[x, y]` へ動かして測る・撮る形。`scrollTo` などの上書き（sandbox が
/// 外れたら落ちる）と、同じ名前の要素・なめらかなスクロールの指定も置く。
const SCROLL_HEAD: &str = "<html style=\"scroll-behavior:smooth\"><head><script>\
window.scrollTo = function(){}; Window.prototype.scrollTo = function(){};\
Object.defineProperty(window, 'scrollX', {get: function(){ return 7; }});\
Object.defineProperty(window, 'scrollY', {get: function(){ return 7; }});\
</script></head><body style=\"margin:0;width:3000px;height:4000px;position:relative\">\
<img name=\"scrollTo\" style=\"display:none\"><img name=\"scrollY\" style=\"display:none\">";

/// #1874・`CDP-8`・S-1・S-2（設計 `cdp-element-screenshot.md`「画面の外の要素」）: 写しを動かして測った矩形は、同じ位置へ動かして
/// 撮った画像で印の色が占める範囲と、その範囲だけの撮影の大きさに一致する。
#[test]
fn s1_s2_scrolled_rect_matches_screenshot_pixels() {
    use serde_json::json;
    let (listener, port) = bind_loopback();
    let (_paths, stop) = serve_recording(listener);
    let mut h = spawn(&["--stdio"]);
    let _hello = h.recv();
    let mut id = 0;
    let url = format!("http://127.0.0.1:{port}/p");
    let mark =
        |style: &str| format!("<div style=\"width:120px;height:40px;background:#f00;{style}\">");
    let cases = [
        (
            "down",
            mark("position:absolute;left:30px;top:2000px"),
            [0, 1900],
            [30.0, 100.0],
        ),
        (
            "right",
            mark("position:absolute;left:2000px;top:2000px"),
            [1500, 1900],
            [500.0, 100.0],
        ),
        (
            "fixed",
            mark("position:fixed;left:60px;top:50px"),
            [0, 1900],
            [60.0, 50.0],
        ),
        (
            "sticky",
            mark("position:sticky;top:10px"),
            [0, 1900],
            [0.0, 10.0],
        ),
        (
            "inner",
            "<div style=\"position:absolute;top:2000px;width:300px;height:100px;overflow:auto\">\
             <p style=\"margin:0;height:50px\"></p>"
                .to_owned()
                + &mark("margin-bottom:900px"),
            [0, 1900],
            [0.0, 150.0],
        ),
    ];
    for (vw, vh) in [(1280, 720), (800, 600)] {
        let size = json!({"width": vw, "height": vh});
        request_with(&mut h, &mut id, "set_viewport", &size);
        for (name, body, to, at) in &cases {
            let html = format!("{SCROLL_HEAD}{body}");
            let seq = load_frozen_html(&mut h, &mut id, &url, &html);
            let params = json!({"doc_seq": seq, "scroll": to});
            let r = request_with(&mut h, &mut id, "measure_frozen", &params);
            assert_eq!(
                r["result"]["scroll"],
                json!([to[0] as f64, to[1] as f64]),
                "{name}: {r}"
            );
            let els = r["result"]["elements"].as_array().expect("elements");
            let rect: Vec<f64> = els.last().expect("mark").as_array().expect("rect")[1..]
                .iter()
                .map(|n| n.as_f64().expect("number"))
                .collect();
            assert_eq!(rect, [at[0], at[1], 120.0, 40.0], "{name} {vw}x{vh}");

            let seq = load_frozen_html(&mut h, &mut id, &url, &html);
            let img = png_of(&shoot_frozen(&mut h, &mut id, seq, json!({"scroll": to})));
            assert_eq!((img.width(), img.height()), (vw, vh));
            let red = || img.enumerate_pixels().filter(|(_, _, p)| is_red(p.0));
            let (x0, x1) = (red().map(|p| p.0).min(), red().map(|p| p.0).max());
            let (y0, y1) = (red().map(|p| p.1).min(), red().map(|p| p.1).max());
            let [x0, x1, y0, y1] = [x0, x1, y0, y1].map(|v| f64::from(v.expect("red")));
            assert_eq!(
                [x0, y0, x1 - x0 + 1.0, y1 - y0 + 1.0],
                rect[..],
                "{name} {vw}x{vh}"
            );

            let seq = load_frozen_html(&mut h, &mut id, &url, &html);
            let clip = json!({"x": rect[0], "y": rect[1], "width": rect[2], "height": rect[3]});
            let shot = shoot_frozen(&mut h, &mut id, seq, json!({"scroll": to, "clip": clip}));
            let img = png_of(&shot);
            assert_eq!((img.width(), img.height()), (120, 40), "{name}");
            assert!(img.pixels().all(|p| is_red(p.0)), "{name} {vw}x{vh}");
        }
    }
    finish_host(h, id + 1);
    let _ = stop.send(());
}

/// #1874・`CDP-8`: 届かない位置は、測定なら実際の位置を返し、撮影なら画像を返さず `stale`。表示範囲の下へはみ出す範囲は
/// `invalid_params`、`load` のページは `invalid_state`。
#[test]
fn scrolled_screenshot_rejects_other_positions() {
    use serde_json::json;
    let (port, srv, stop) = serve_http_with(MEASURE_BODY, false);
    let mut h = spawn(&["--stdio"]);
    let _hello = h.recv();
    let mut id = 0;
    let url = format!("http://127.0.0.1:{port}/m");
    let size = json!({"width": 800, "height": 600});
    request_with(&mut h, &mut id, "set_viewport", &size);
    // 端が小数（2440.8）でも、返す位置と矩形は同じ位置のもの。
    let html = "<body style=\"margin:0\"><div style=\"height:3000.8px\"></div><p style=\"margin:0;height:40px\">";
    let seq = load_frozen_html(&mut h, &mut id, &url, html);
    let params = json!({"doc_seq": seq, "scroll": [0, 9000]});
    let r = request_with(&mut h, &mut id, "measure_frozen", &params);
    assert_eq!(r["result"]["scroll"], json!([0.0, 2440.0]), "{r}");
    let els = r["result"]["elements"].as_array().expect("elements");
    let y = els.last().expect("end")[2].as_f64().expect("y");
    assert!((y - 560.8).abs() < 0.05, "{r}");
    let low = json!({"x": 0, "y": 590, "width": 10, "height": 11});
    for (params, kind) in [
        (json!({"scroll": [0, 9000]}), "stale"),
        (json!({"scroll": [0, 100], "clip": low}), "invalid_params"),
    ] {
        let seq = load_frozen_html(&mut h, &mut id, &url, SCROLL_HEAD);
        let r = shoot_frozen(&mut h, &mut id, seq, params);
        assert_eq!(r["error"]["kind"], kind, "{r}");
    }
    load_page(&mut h, &mut id, &url);
    let params = json!({"scroll": [0, 0]});
    let r = request_with(&mut h, &mut id, "screenshot", &params);
    assert_eq!(r["error"]["kind"], "invalid_state", "{r}");
    finish_host(h, id + 1);
    let _ = stop.send(());
    let _ = srv.join();
}
