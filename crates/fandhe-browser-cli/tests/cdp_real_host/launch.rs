//! `launch --allowed-target` の CDP から実ホストの撮影までを、本物の起動と WebSocket で通す（`CDP-8`・`RENDER-3`・`SEC-2`・
//! TASK-134・MS-12）。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::context_server::ContextServer;

/// 一覧に載せたループバックのページを `Page.navigate` で開いて撮れ、ポート違いの宛先は断られる。
pub fn cdp8_launch_captures_allowed_target(profile: &Path) {
    let srv = ContextServer::start();
    let url = srv.url();
    let mut child = Command::new(env!("CARGO_BIN_EXE_fandhe-browser"))
        .args(["launch", "--port", "0", "--allowed-target"])
        .arg(url.trim_end_matches('/'))
        .arg("--profile-dir")
        .arg(profile)
        .env_remove("FANDHE_BROWSER_CONFIG")
        .stderr(Stdio::piped())
        .spawn()
        .expect("launch");
    // 子の stderr は最後まで読み続ける（閉じると子の警告の書き込みが失敗するため）。
    let stderr = child.stderr.take().expect("stderr");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if let Some(rest) = line.strip_prefix("DevTools listening on ws://") {
                let _ = tx.send(rest.to_owned());
            }
        }
    });
    let ws = rx.recv_timeout(Duration::from_secs(60));
    // 失敗しても子を残さないよう、止めてから結果を返す。
    let result = ws.map(|ws| std::panic::catch_unwind(|| drive(&ws, &url)));
    let _ = child.kill();
    let _ = child.wait();
    if let Err(panic) = result.expect("listening line") {
        std::panic::resume_unwind(panic);
    }
    srv.assert_requests(false);
}

fn drive(ws: &str, url: &str) {
    let (addr, path) = ws.split_once('/').expect("ws url");
    let mut s = Ws::connect(addr, &format!("/{path}"));
    // Playwright と同じく、自動 attach を有効にしてからページを作り、`Target.attachedToTarget` のセッションを使う。
    let auto = json!({"autoAttach": true, "flatten": true, "waitForDebuggerOnStart": false});
    s.ok(None, "Target.setAutoAttach", auto);
    let target = s.ok(None, "Target.createTarget", json!({"url": "about:blank"}));
    let attached = s.event(|e| {
        e["method"] == "Target.attachedToTarget"
            && e["params"]["targetInfo"]["targetId"] == target["targetId"]
    });
    let session = attached["params"]["sessionId"].clone();
    let session = session.as_str().expect("session");
    let opened = s.ok(Some(session), "Page.navigate", json!({"url": url}));
    assert!(opened.get("errorText").is_none(), "{opened}");
    let port = url.trim_end_matches('/').rsplit(':').next();
    let port: u16 = port.and_then(|p| p.parse().ok()).expect("port");
    let other = format!("http://127.0.0.1:{}/", port.checked_add(1).unwrap_or(1));
    let denied = s.ok(Some(session), "Page.navigate", json!({"url": other}));
    assert_eq!(denied["errorText"], "net::ERR_ACCESS_DENIED", "{denied}");
    let png = s.ok(
        Some(session),
        "Page.captureScreenshot",
        json!({"format": "png"}),
    );
    // PNG の先頭 8 バイトの base64。
    let data = png["data"].as_str().expect("data");
    assert!(data.starts_with("iVBORw0KGgo"), "not a PNG");
}

/// 1 本の CDP の WebSocket（クライアント側。テスト用の最小限）。
struct Ws {
    stream: TcpStream,
    next_id: u64,
    /// 応答を待つ間に届いたイベント。
    events: Vec<Value>,
}

impl Ws {
    fn connect(addr: &str, path: &str) -> Self {
        let mut stream = TcpStream::connect(addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(120)))
            .unwrap();
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).unwrap();
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            assert_eq!(stream.read(&mut b).expect("head"), 1, "unexpected EOF");
            head.push(b[0]);
        }
        assert!(
            head.starts_with(b"HTTP/1.1 101"),
            "{}",
            String::from_utf8_lossy(&head)
        );
        Self {
            stream,
            next_id: 0,
            events: Vec::new(),
        }
    }

    /// 要求を送り、同じ `id` の応答の `result` を返す（成功を要求する。イベントは [`Self::event`] 用に溜める）。
    fn ok(&mut self, session: Option<&str>, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let mut req = json!({"id": self.next_id, "method": method, "params": params});
        if let Some(session) = session {
            req["sessionId"] = json!(session);
        }
        self.send(0x81, req.to_string().as_bytes());
        loop {
            let mut v = self.read();
            if v["id"] == self.next_id {
                assert!(v["error"].is_null(), "{method}: {v}");
                return v["result"].take();
            }
            self.events.push(v);
        }
    }

    /// `pick` に合うイベントを、溜めた分から、無ければ届くまで読んで返す。
    fn event(&mut self, pick: impl Fn(&Value) -> bool) -> Value {
        if let Some(i) = self.events.iter().position(&pick) {
            return self.events.swap_remove(i);
        }
        loop {
            let v = self.read();
            if pick(&v) {
                return v;
            }
        }
    }

    /// マスクした 1 フレームを送る（`head` は FIN と opcode）。
    fn send(&mut self, head: u8, payload: &[u8]) {
        let mut frame = vec![head];
        match u16::try_from(payload.len()) {
            Ok(n) if n < 126 => frame.push(0x80 | n as u8),
            Ok(n) => {
                frame.push(0x80 | 126);
                frame.extend_from_slice(&n.to_be_bytes());
            }
            Err(_) => panic!("frame too large"),
        }
        let key = [0x11u8, 0x22, 0x33, 0x44];
        frame.extend_from_slice(&key);
        frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ key[i % 4]));
        self.stream.write_all(&frame).unwrap();
    }

    /// テキストフレームを 1 つ読む。サーバーの ping には pong を返す（撮影が長いと ping が挟まるため）。
    fn read(&mut self) -> Value {
        loop {
            let (head, payload) = self.read_frame();
            match head {
                0x81 => return serde_json::from_slice(&payload).expect("json"),
                0x89 => self.send(0x8A, &payload),
                0x8A => {}
                other => panic!("unexpected frame {other:#x}"),
            }
        }
    }

    fn read_frame(&mut self) -> (u8, Vec<u8>) {
        let mut h = [0u8; 2];
        self.stream.read_exact(&mut h).expect("frame header");
        let len = match h[1] & 0x7f {
            126 => {
                let mut ext = [0u8; 2];
                self.stream.read_exact(&mut ext).unwrap();
                u64::from(u16::from_be_bytes(ext))
            }
            127 => {
                let mut ext = [0u8; 8];
                self.stream.read_exact(&mut ext).unwrap();
                u64::from_be_bytes(ext)
            }
            n => u64::from(n),
        };
        let mut payload = vec![0u8; usize::try_from(len).expect("len")];
        self.stream.read_exact(&mut payload).expect("payload");
        (h[0], payload)
    }
}
