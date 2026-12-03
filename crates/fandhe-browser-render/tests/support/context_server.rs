//! 撮影がブラウザコンテキストごとに分かれることを、届いた要求で確かめるループバックのサーバー（`PROF-7`・TASK-116・MS-3・
//! #1811）。`real_host.rs` と cli の `cdp_real_host.rs` が取り込む。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

/// 画像を 2 つ持つページ。`/state.png` は応答のたびに Cookie を渡し、`/cached.png` はキャッシュに残してよい。
pub const PAGE: &str = "<!doctype html><html><head><title>context</title></head>\
<body><img src=\"/state.png\"><img src=\"/cached.png\"></body></html>";

/// 1x1 の PNG。
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\0\0\0\0:~\x9bU\0\0\0\nIDATx\xdac\xf8\x0f\0\x01\x01\x01\0\x1c\xb0\x8c\x99\0\0\0\0IEND\xaeB`\x82";

/// 届いた画像の要求（パスと `Cookie`）。
type Requests = Vec<(String, Option<String>)>;

/// 受け付けのスレッドはテストプロセスの終了まで動く。
pub struct ContextServer {
    port: u16,
    seen: Arc<Mutex<Requests>>,
}

impl ContextServer {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let seen = Arc::new(Mutex::new(Requests::new()));
        let log = Arc::clone(&seen);
        std::thread::spawn(move || {
            for mut conn in listener.incoming().flatten() {
                let log = Arc::clone(&log);
                std::thread::spawn(move || {
                    let mut head = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match conn.read(&mut buf) {
                            Ok(n) if n > 0 => head.extend_from_slice(&buf[..n]),
                            _ => return,
                        }
                    }
                    let head = String::from_utf8_lossy(&head);
                    let path = head.split_whitespace().nth(1).unwrap_or("").to_owned();
                    let cookie = head.lines().find_map(|l| {
                        let (name, value) = l.split_once(": ")?;
                        name.eq_ignore_ascii_case("cookie")
                            .then(|| value.to_owned())
                    });
                    let (headers, body) = match path.as_str() {
                        "/state.png" => (
                            "Content-Type: image/png\r\nCache-Control: no-store\r\nSet-Cookie: c=1; Path=/state.png",
                            PNG,
                        ),
                        "/cached.png" => (
                            "Content-Type: image/png\r\nCache-Control: max-age=3600",
                            PNG,
                        ),
                        _ => ("Content-Type: text/html", PAGE.as_bytes()),
                    };
                    if path.ends_with(".png") {
                        log.lock().expect("log").push((path, cookie));
                    }
                    let len = body.len();
                    let _ = write!(
                        conn,
                        "HTTP/1.1 200 OK\r\n{headers}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
                    );
                    let _ = conn.write_all(body);
                });
            }
        });
        Self { port, seen }
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.port)
    }

    /// 前に呼んでから届いた画像の要求が、`reused`（同じコンテキストの 2 回目以降）か、初めての撮影のものかを確かめる。
    #[track_caller]
    pub fn assert_requests(&self, reused: bool) {
        let mut seen = std::mem::take(&mut *self.seen.lock().expect("log"));
        seen.sort();
        let expected = if reused {
            vec![("/state.png".to_owned(), Some("c=1".to_owned()))]
        } else {
            vec![
                ("/cached.png".to_owned(), None),
                ("/state.png".to_owned(), None),
            ]
        };
        assert_eq!(seen, expected);
    }
}
