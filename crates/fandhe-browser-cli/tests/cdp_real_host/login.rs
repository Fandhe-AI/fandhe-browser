//! 操作モードのログインの保存を、実 Servo ホストと AI API で通す（`PROF-7`・`AISNAP-22`・TASK-139・MS-11）。
//!
//! 相手はループバックのログインページ。操作モードの最初の読み込みだけは、`/ai/navigate` がループバックを断るため、
//! 同じ順で core の口を呼ぶ。ほかは HTTP の入口を通す。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use fandhe_backend_http::request::{ParseOutcome, parse_request_head};
use fandhe_browser_ai::api::router_with_state;
use fandhe_browser_ai::plugin_api::AiState;
use fandhe_browser_core::interactive::build_interactive_document;
use fandhe_browser_core::render::PageRef;
use fandhe_browser_core::{AppState, FetchOptions};
use fandhe_browser_profile::Profile;
use fandhe_browser_render::host_process::HOST_BINARY_ENV;
use serde_json::{Value, json};

use crate::interactive_host::InteractiveHost;

/// 応答・状態の `Debug` に出てはいけない Cookie の値。
const MARK: &str = "mark-login";
const LOGGED_IN: &str = "Signed in";

/// ログインページのサーバー。正しいフォームを受け取ると、期限つきと期限なしの Cookie を渡す。
/// ホストの egress のプロキシも兼ね、`CONNECT` の後は、どの宛先でも自分が答える。
fn start_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            std::thread::spawn(move || answer(BufReader::new(conn)));
        }
    });
    port
}

fn answer(mut conn: BufReader<std::net::TcpStream>) -> Option<()> {
    let (mut head, mut line) = (String::new(), String::new());
    while line != "\r\n" {
        line.clear();
        if conn.read_line(&mut line).ok()? == 0 {
            return None;
        }
        head.push_str(&line.to_ascii_lowercase());
    }
    if head.starts_with("connect ") {
        let established = b"HTTP/1.1 200 Connection Established\r\n\r\n";
        conn.get_mut().write_all(established).ok()?;
        return answer(conn);
    }
    let len = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length: "));
    let mut form = vec![0; len.map_or(Some(0), |l| l.parse().ok().filter(|n| *n <= 1024))?];
    conn.read_exact(&mut form).ok()?;
    let (status, body) = if head.starts_with("post ") && form == b"pass=open" {
        let cookies = format!(
            "303 See Other\r\nLocation: /\r\nSet-Cookie: keep={MARK}; Path=/; Max-Age=3600; HttpOnly; SameSite=Lax\r\n\
             Set-Cookie: tab={MARK}; Path=/"
        );
        (cookies, String::new())
    } else if head.contains(&format!("keep={MARK}")) {
        ("200 OK".to_owned(), format!("<h1>{LOGGED_IN}</h1>"))
    } else {
        let form = "<form method=post><input id=pass type=password name=pass><button id=go>Go</button></form>";
        ("200 OK".to_owned(), form.to_owned())
    };
    write!(
        conn.get_mut(),
        "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .ok()
}

/// 起動したサーバーの状態（落とすと止めたことになる）。
struct Ai(Arc<AiState>);

impl Ai {
    fn open(profile: &Path, port: u16, login_origin: &str) -> Self {
        let host = std::env::var_os(HOST_BINARY_ENV).expect("host binary");
        let profile = Arc::new(Profile::open(profile).expect("profile"));
        let options = FetchOptions::new().with_allow_private_network_access(true);
        let app = AppState::new(profile, Arc::new(InteractiveHost::start(&host, port)))
            .with_interactive(true)
            .with_login_origins(&[login_origin.to_owned()])
            .with_profile_cookies(options, || panic!("cookies not saved"))
            .expect("cookies");
        Self(Arc::new(AiState::new(Arc::new(app))))
    }

    /// ステータスと本文を返す。応答と状態の `Debug` に Cookie の値が出ないことを毎回確かめる。
    async fn call(&self, request: &str, body: &str) -> (u16, Value) {
        let head = format!(
            "{request} HTTP/1.1\r\nHost: 127.0.0.1:9222\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        let Ok(ParseOutcome::Complete { head, .. }) = parse_request_head(head.as_bytes()) else {
            panic!("request head");
        };
        let router = router_with_state(Arc::clone(&self.0));
        let response = router.dispatch(&head, body.as_bytes()).await;
        let text = String::from_utf8(response.body.to_vec()).expect("utf-8");
        assert!(!format!("{text} {:?}", self.0).contains(MARK), "{request}");
        (response.status, serde_json::from_str(&text).expect("json"))
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        self.call(&format!("POST {path}"), &body.to_string()).await
    }

    async fn signed_in(&self) -> bool {
        let (status, page) = self.call("GET /ai/snapshot", "").await;
        assert_eq!(status, 200, "{page}");
        page.to_string().contains(LOGGED_IN)
    }

    /// 静的モードで開き、ログイン後のページが読めたかを返す。
    async fn static_signed_in(&self, url: &str) -> bool {
        let (status, page) = self.post("/ai/navigate", json!({"url": url})).await;
        assert_eq!((status, &page["mode"]), (200, &json!("static")), "{page}");
        self.signed_in().await
    }

    /// 操作モードでログインし、ログイン後のページの世代を返す。
    async fn login(&self, url: &str) -> u64 {
        let app = self.0.app();
        let generation = app.navigation().begin_interactive_navigation();
        let generation = generation.expect("generation");
        let loaded = app.load_interactive(generation, &PageRef::new(url));
        let page = build_interactive_document(loaded.expect("load").1).expect("document");
        app.commit_interactive(generation, page).expect("commit");
        let generation = generation.get();
        for (selector, action) in [
            (
                "#pass",
                json!({"type": "fill", "text": "open", "sensitive": true}),
            ),
            ("#go", json!({"type": "click"})),
        ] {
            let body = json!({"generation": generation, "selector": selector, "action": action});
            let (status, acted) = self.post("/ai/act", body).await;
            assert_eq!(status, 200, "{selector} {acted}");
        }
        let start = Instant::now();
        while !self.signed_in().await {
            assert!(start.elapsed() < Duration::from_secs(20), "not signed in");
            std::thread::sleep(Duration::from_millis(100));
        }
        generation
    }
}

/// ログイン → 保存 → 静的モードで読む → 起動し直して読む → 消去 → 読めない。許していないサイトは保存しない。
pub async fn prof7_login_is_kept_until_cleared(profile: &Path) {
    let port = start_server();
    let origin = format!("http://127.0.0.1:{port}");
    let url = format!("{origin}/");

    let ai = Ai::open(profile, port, "https://other.example");
    let save = json!({"origin": origin, "generation": ai.login(&url).await});
    let (status, refused) = ai.post("/ai/login/save", save).await;
    let code = &refused["code"];
    assert_eq!((status, code), (403, &json!("login_origin_not_allowed")));
    assert!(!ai.static_signed_in(&url).await);
    drop(ai);

    let ai = Ai::open(profile, port, &origin);
    let save = json!({"origin": origin, "generation": ai.login(&url).await});
    let saved = ai.post("/ai/login/save", save).await;
    let counts = json!({"ok": true, "saved": 1, "memory_only": 1});
    assert_eq!(saved, (200, counts));
    assert!(ai.static_signed_in(&url).await);
    drop(ai);

    let ai = Ai::open(profile, port, &origin);
    assert!(ai.static_signed_in(&url).await);
    let cleared = ai.post("/ai/login/clear", json!({"origin": origin})).await;
    assert_eq!(cleared, (200, json!({"ok": true, "cleared": 1})));
    assert!(!ai.static_signed_in(&url).await);
}
