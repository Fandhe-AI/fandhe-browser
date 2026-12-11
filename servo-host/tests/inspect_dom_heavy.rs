//! 重い `inspect_dom` の結合テスト（TASK-135・`CDP-8`）。`stdio_server.rs` から分けた別のテストバイナリ。
//!
//! 14 万個の要素を並べた文書の `load_frozen` は、debug ビルドの Servo で 30 秒の読み込みの期限（ホスト固定）に
//! 近い。`stdio_server.rs` の中では、同じバイナリで並列に走る Servo ホストの起動と CPU を取り合い、遅い runner で
//! 期限を超えて `timeout` になる。`cargo test` はテストバイナリを順に走らせるため、別ファイルにすれば他の
//! 重いテストと並列にならない。テストの中身・文書の大きさ・期限は `stdio_server.rs` にあったときと同じ。
//! このテストバイナリ自体は Servo をリンクしない。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

/// 1 フレームを待つ上限と、終了を待つ上限。`stdio_server.rs` の `LIMIT` と同じ値。
const LIMIT: Duration = Duration::from_secs(60);

/// `stdio_server.rs` の `Host` の写し（このテストが使う分だけ）。
struct Host {
    child: Child,
    stdin: Option<ChildStdin>,
    stderr: std::thread::JoinHandle<String>,
}

fn spawn(args: &[&str]) -> Host {
    let mut child = Command::new(env!("CARGO_BIN_EXE_fandhe-browser-servo-host"))
        .args(args)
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
        stderr,
    }
}

impl Host {
    fn send(&mut self, json: &str) {
        let mut v = (json.len() as u32).to_le_bytes().to_vec();
        v.extend_from_slice(json.as_bytes());
        let stdin = self.stdin.as_mut().expect("stdin open");
        stdin.write_all(&v).expect("write");
        stdin.flush().expect("flush");
    }

    /// 次のフレームを読む（制限時間付き。超過なら子を kill して失敗）。
    fn recv(&mut self) -> String {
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
        match rx.recv_timeout(LIMIT) {
            Ok((out, r)) => {
                self.child.stdout = Some(out);
                String::from_utf8(r.expect("read frame")).expect("utf8")
            }
            Err(_) => {
                let _ = self.child.kill();
                panic!("no frame within {LIMIT:?}");
            }
        }
    }

    /// stdin を閉じて終了を待ち、(終了コード, stderr) を返す。
    fn finish(mut self) -> (Option<i32>, String) {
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
        if let Some(h) = rest_reader {
            let _ = h.join();
        }
        (status.code(), self.stderr.join().unwrap_or_default())
    }
}

fn finish_host(mut h: Host, id: u64) {
    h.send(&format!(r#"{{"v":1,"id":{id},"method":"shutdown"}}"#));
    let _ = h.recv();
    let (code, stderr) = h.finish();
    assert_eq!(code, Some(0), "stderr: {stderr}");
}

/// ループバックの待ち受けを先に作る（ページ内の URL に使うポートを、ルート登録の前に確定するため）。
fn bind_loopback() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    (listener, port)
}

/// 届いた要求のパスを記録するループバックサーバー。どのパスにも 404 を返す
/// （`load_frozen` の主フレームの文書はホストが取りに行かないため、このテストでは本文を返す経路が要らない）。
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
                seen.lock().unwrap().push(path);
                let head = "HTTP/1.1 404 Not Found\r\nContent-Type: text/html\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = conn.write_all(head.as_bytes());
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
