//! `fandhe_browser_core::fetch`（TASK-24.2・ビヘイビア `CORE-1`）の受け入れ基準を検証する結合テスト。
//!
//! 外部ネットワークには依存せず、`127.0.0.1` のループバックへ最小の HTTP/1.1 応答を返すテストサーバーだけを使う（CI の決定性のため）。
//! TASK-24.2 の最低限（タイムアウト・リダイレクト上限・本文上限・scheme 拒否・内部アドレス拒否・正常系）に加え、TASK-24.3・MS-1 でタイムアウト（本文受信中）・
//! リダイレクト（相対 `Location`・userinfo 除去・`Location` 欠如の 3xx）・異常系（応答なしの接続断・不正な応答・truncated body・秘密情報除去）・本文上限の境界（ちょうど・+1・chunked）・
//! 送信前拒否（scheme・内部 IP リテラルのテーブル駆動）を具体値で検証する。
//!
//! ループバック（`127.0.0.1`）はそれ自体が内部アドレスのため、既定（`FetchOptions::allow_private_network_access == false`）ではテストサーバーへの接続自体が拒否される。
//! ループバック接続の正常系を検証するテストはすべて [`loopback_allowed_options`] で明示的に opt-in する（内部アドレス拒否そのものを検証するテストは opt-in せず既定値のまま `Error::DisallowedAddress` を確認する）。
//!
//! ## 既知の未検証経路（TASK-24.3 の範囲外。将来仕様）
//!
//! - `connect_timeout` 単体: 到達不能な非ルーティングアドレスは内部アドレス扱いで送信前に拒否され、opt-in しても実際の到達性は環境（CI ランナーのネットワーク構成）に依存してフレーキーになるため見送る
//! - 実 TLS ハンドシェイクの結合テスト: 証明書生成の dev 依存が必要（dependency-policy.md によりユーザー承認なしに追加できない）
//! - `map_reqwest_error` の `TooManyConcurrentDnsResolutions` 経由の結合経路: 単体テスト（`fetch.rs` の `mod tests`）で確認済み

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread;
use std::time::Duration;

use fandhe_browser_core::error::Error;
use fandhe_browser_core::fetch::{FetchOptions, Fetcher, check_network_target_url};
use fandhe_browser_core::{AllowedTarget, AllowedTargets};

/// 接続からリクエストヘッダ（`\r\n\r\n` まで）を読み捨てる。
///
/// クライアント（reqwest）がリクエストを送り切る前に応答を書き始めると
/// 一部プラットフォームで接続がリセットされ得るため、各テストサーバーは
/// 応答前に必ずこれを呼ぶ。
fn drain_request_head(stream: &mut TcpStream) {
    let mut buf = [0u8; 1024];
    let mut data = Vec::new();
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                data.extend_from_slice(&buf[..n]);
                if data.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
                if data.len() > 8192 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

/// ループバック（内部アドレス）への接続を明示的に許可した [`FetchOptions`]
/// を返す。本ファイルのテストサーバーはすべて `127.0.0.1` で待ち受けるため、
/// SSRF 拒否そのものを検証するテスト以外はこれを起点に組み立てる。
fn loopback_allowed_options() -> FetchOptions {
    FetchOptions::new().with_allow_private_network_access(true)
}

/// `127.0.0.1` の空きポートへ bind し、接続ごとに `handler` を新しい
/// スレッドで呼び出すループバックサーバーを起動する。戻り値は bind した
/// ポート番号（`http://127.0.0.1:<port>/` の組み立てに使う）。
fn spawn_loopback_server<F>(handler: F) -> u16
where
    F: Fn(TcpStream) + Send + 'static + Clone,
{
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
    let port = listener.local_addr().expect("local_addr").port();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let handler = handler.clone();
            thread::spawn(move || handler(stream));
        }
    });
    port
}

/// 接続そのものは受け付けるが、応答を一切書かずに接続を閉じる（FIN）
/// ループバックサーバーを起動する。
///
/// `TcpListener::bind` 直後に
/// `drop` して空きポート番号だけを再利用する方式は、`drop` から
/// `Fetcher::get` の接続までの間に他プロセス・他テストが同じポートを
/// 確保すると「接続拒否」という前提が崩れる（テストが制御できない
/// ポート再利用の競合）。本関数はリスナー自身をスレッド内で保持し続け、
/// 実際に届いた接続を `accept` したうえで応答なしに閉じることで、
/// ポートの所有権をテストの実行時間内で本プロセスに固定したまま
/// 「応答を得られない接続」を確定的に再現する（`Error::Network` へ
/// 写像される接続断の一種。厳密な `ECONNREFUSED` ではなく `accept` 後の
/// 切断だが、[`map_reqwest_error`]（`crates/fandhe-browser-core/src/fetch.rs`）
/// はタイムアウト・リダイレクト・内部アドレス以外の接続エラーを一律
/// `Error::Network` に写像するため検証対象の挙動は変わらない）。
fn spawn_close_without_response_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
    let port = listener.local_addr().expect("local_addr").port();
    thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            // 何も送らずに接続を閉じる（FIN）。クライアント（reqwest）は
            // リクエスト送信中またはレスポンス待ち中に接続断を検知し、
            // 「応答を得られない接続」を確定的に再現できる。
            drop(stream);
        }
        // listener はスコープを抜けるまで存在し続けるため、accept 完了
        // までポートは本プロセスが排他的に保持する。
    });
    port
}

/// CORE-1（#36）: 全体タイムアウトを超過すると `Error::Timeout` を返す。
/// サーバーは接続だけ受けて応答を返さず、クライアントのタイムアウト
/// （200ms）より十分長く（3 秒）沈黙する。
#[tokio::test]
async fn core_1_fetch_errors_on_timeout() {
    let port = spawn_loopback_server(|mut stream| {
        drain_request_head(&mut stream);
        thread::sleep(Duration::from_secs(3));
    });

    let options = loopback_allowed_options().with_timeout(Duration::from_millis(200));
    let fetcher = Fetcher::new(options).expect("Fetcher::new が失敗しないこと");

    let err = fetcher
        .get(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect_err("応答なしのサーバーはタイムアウトになるはず");
    assert!(
        matches!(err, Error::Timeout { limit } if limit == Duration::from_millis(200)),
        "unexpected error: {err:?}"
    );
}

/// CORE-1（#36）: リダイレクト回数が上限を超えると `Error::TooManyRedirects`
/// を返す。サーバーは自分自身への `302` を返し続ける。
#[tokio::test]
async fn core_1_fetch_errors_on_too_many_redirects() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
    let port = listener.local_addr().expect("local_addr").port();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            thread::spawn(move || {
                let mut stream = stream;
                drain_request_head(&mut stream);
                let body = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(body.as_bytes());
            });
        }
    });

    let options = loopback_allowed_options().with_max_redirects(3);
    let fetcher = Fetcher::new(options).expect("Fetcher::new が失敗しないこと");

    let err = fetcher
        .get(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect_err("無限リダイレクトは上限で打ち切られるはず");
    assert!(
        matches!(err, Error::TooManyRedirects { limit: 3 }),
        "unexpected error: {err:?}"
    );
}

/// CORE-1（#36）: `Content-Length` ヘッダが上限を超える場合、本文を読まずに
/// `Error::ResponseTooLarge` を返す（事前検査）。
#[tokio::test]
async fn core_1_fetch_rejects_oversized_content_length() {
    let port = spawn_loopback_server(|mut stream| {
        drain_request_head(&mut stream);
        // 宣言だけで実際の本文は送らない（事前検査は本文を読まずに失敗する
        // ことの確認が目的のため）。
        let head = "HTTP/1.1 200 OK\r\nContent-Length: 5000\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(head.as_bytes());
    });

    let options = loopback_allowed_options().with_max_body_bytes(1024);
    let fetcher = Fetcher::new(options).expect("Fetcher::new が失敗しないこと");

    let err = fetcher
        .get(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect_err("Content-Length が上限超過なら Err になるはず");
    assert!(
        matches!(err, Error::ResponseTooLarge { limit: 1024 }),
        "unexpected error: {err:?}"
    );
}

/// JS-6（TASK-109）: リクエスト単位の本文上限は設定値より小さければ受信中に強制される。
#[tokio::test]
async fn js_6_fetch_get_with_max_body_enforces_per_request_limit() {
    let port = spawn_loopback_server(|mut stream| {
        drain_request_head(&mut stream);
        let head = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&vec![b'a'; 4096]);
    });

    let fetcher = Fetcher::new(loopback_allowed_options()).expect("Fetcher::new");
    let err = fetcher
        .get_with_max_body(&format!("http://127.0.0.1:{port}/"), 100)
        .await
        .expect_err("リクエスト単位の上限超過は Err になるはず");
    assert!(
        matches!(err, Error::ResponseTooLarge { limit: 100 }),
        "unexpected error: {err:?}"
    );
}

/// JS-6（TASK-109）: 上限超過の本文でも非 2xx ならステータスを保った空本文で返る
/// （`src` 取得がステータスで失敗を判定できる）。
#[tokio::test]
async fn js_6_fetch_get_with_max_body_keeps_status_for_oversized_error_body() {
    let port = spawn_loopback_server(|mut stream| {
        drain_request_head(&mut stream);
        let head = "HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&vec![b'a'; 4096]);
    });

    let fetcher = Fetcher::new(loopback_allowed_options()).expect("Fetcher::new");
    let response = fetcher
        .get_with_max_body(&format!("http://127.0.0.1:{port}/"), 100)
        .await
        .expect("非 2xx は上限超過でも Ok");
    assert_eq!(response.status(), 404);
    assert!(response.body().is_empty());
}

/// CORE-1（#36）: `Content-Length` が無い（chunked でも無い）応答でも、
/// ストリーミング読み込み中の逐次検査で `Error::ResponseTooLarge` を返す。
#[tokio::test]
async fn core_1_fetch_rejects_oversized_streamed_body() {
    let port = spawn_loopback_server(|mut stream| {
        drain_request_head(&mut stream);
        let head = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(head.as_bytes());
        // Content-Length ヘッダを付けず、上限（1024 バイト）を超える本文を
        // 送ってから接続を閉じる（close-delimited body）。
        let body = vec![b'a'; 4096];
        let _ = stream.write_all(&body);
    });

    let options = loopback_allowed_options().with_max_body_bytes(1024);
    let fetcher = Fetcher::new(options).expect("Fetcher::new が失敗しないこと");

    let err = fetcher
        .get(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect_err("ヘッダ欠如でもストリーミング検査で上限超過になるはず");
    assert!(
        matches!(err, Error::ResponseTooLarge { limit: 1024 }),
        "unexpected error: {err:?}"
    );
}

/// CORE-1（#36）: `http`/`https` 以外の scheme は送信前に拒否する
/// （security.md「SSRF」）。
#[tokio::test]
async fn core_1_fetch_rejects_non_http_scheme() {
    let fetcher = Fetcher::new(FetchOptions::new()).expect("Fetcher::new が失敗しないこと");

    let err = fetcher
        .get("file:///etc/passwd")
        .await
        .expect_err("file: scheme は拒否されるはず");
    assert!(
        matches!(err, Error::DisallowedScheme { ref scheme } if scheme == "file"),
        "unexpected error: {err:?}"
    );
}

/// CORE-1（#36）: リダイレクト先が `http`/`https` 以外の scheme（`file:`）
/// になる場合、要求前の検査だけでなくリダイレクト経由の経路でも
/// `Error::DisallowedScheme` を返す（モジュール doc「要求前・リダイレクト先の
/// 両方で拒否する」の後半を検証する）。
#[tokio::test]
async fn core_1_fetch_rejects_disallowed_scheme_via_redirect() {
    let port = spawn_loopback_server(|mut stream| {
        drain_request_head(&mut stream);
        let body = "HTTP/1.1 302 Found\r\nLocation: file:///etc/passwd\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(body.as_bytes());
    });

    let fetcher = Fetcher::new(loopback_allowed_options()).expect("Fetcher::new が失敗しないこと");

    let err = fetcher
        .get(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect_err("file: へのリダイレクトは拒否されるはず");
    assert!(
        matches!(err, Error::DisallowedScheme { ref scheme } if scheme == "file"),
        "unexpected error: {err:?}"
    );
}

/// CORE-1（#36）: リダイレクト先が authority を持つ非 http/https scheme
/// （`ftp://127.0.0.1:1/`）の場合、`Fetcher::new` の `Policy::custom`
/// （scheme 拒否分岐・`RedirectMarker::DisallowedScheme` の downcast 経路）が
/// 実際に通ることを確認する。`file:///...`（authority を持たない）は
/// `reject_unresolved_disallowed_redirect` 側の未解決経路で処理されるため
/// この経路を検証できない（fetch.rs モジュール doc のコメント参照）。
#[tokio::test]
async fn core_1_fetch_rejects_disallowed_scheme_via_redirect_policy() {
    let port = spawn_loopback_server(|mut stream| {
        drain_request_head(&mut stream);
        let body = "HTTP/1.1 302 Found\r\nLocation: ftp://127.0.0.1:1/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(body.as_bytes());
    });

    let fetcher = Fetcher::new(loopback_allowed_options()).expect("Fetcher::new が失敗しないこと");

    let err = fetcher
        .get(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect_err("ftp: へのリダイレクトは Policy::custom で拒否されるはず");
    assert!(
        matches!(err, Error::DisallowedScheme { ref scheme } if scheme == "ftp"),
        "unexpected error: {err:?}"
    );
}

/// CORE-1（#36）: `max_redirects` ちょうどの回数までは追跡に成功し `Ok` を
/// 返す（境界値検証。`attempt.previous().len() > max_redirects` の判定が
/// 「N 回まで許可」の意味と一致することの確認）。サーバーはリクエストの
/// 到達回数を数え、`max_redirects` 回だけ 302 を返してから 200 を返す。
#[tokio::test]
async fn core_1_fetch_ok_when_redirects_equal_max_redirects() {
    const MAX_REDIRECTS: usize = 2;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
    let port = listener.local_addr().expect("local_addr").port();
    let counter = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let counter = counter.clone();
            thread::spawn(move || {
                let mut stream = stream;
                drain_request_head(&mut stream);
                let hop = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if hop < MAX_REDIRECTS {
                    let body = format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(body.as_bytes());
                } else {
                    let head = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(b"ok");
                }
            });
        }
    });

    let options = loopback_allowed_options().with_max_redirects(MAX_REDIRECTS);
    let fetcher = Fetcher::new(options).expect("Fetcher::new が失敗しないこと");

    let ok = fetcher
        .get(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect("ちょうど max_redirects 回のリダイレクトは Ok になるはず");
    assert_eq!(ok.status(), 200);
    assert_eq!(ok.body(), b"ok");
}

/// CORE-1（#36）: `max_redirects = 0` では最初のリダイレクトで即座に
/// `Error::TooManyRedirects { limit: 0 }` を返す（境界値検証）。
#[tokio::test]
async fn core_1_fetch_errors_immediately_when_max_redirects_is_zero() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
    let port = listener.local_addr().expect("local_addr").port();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            thread::spawn(move || {
                let mut stream = stream;
                drain_request_head(&mut stream);
                let body = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(body.as_bytes());
            });
        }
    });

    let options = loopback_allowed_options().with_max_redirects(0);
    let fetcher = Fetcher::new(options).expect("Fetcher::new が失敗しないこと");

    let err = fetcher
        .get(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect_err("max_redirects = 0 は最初のリダイレクトで打ち切られるはず");
    assert!(
        matches!(err, Error::TooManyRedirects { limit: 0 }),
        "unexpected error: {err:?}"
    );
}

/// CORE-1（#36）: `Fetcher::new` が rustls の crypto provider（ring）を
/// 正しく install することを確認する（TLS 配線の回帰検出。実際の TLS
/// ハンドシェイクを行う結合テストは証明書生成の dev 依存が必要なため
/// 本 Issue の範囲外。PR 本文に切り出し候補として記載する）。
#[test]
fn core_1_fetcher_new_installs_rustls_crypto_provider() {
    let _fetcher = Fetcher::new(FetchOptions::new()).expect("Fetcher::new が失敗しないこと");
    assert!(
        rustls::crypto::CryptoProvider::get_default().is_some(),
        "rustls の crypto provider が install されているはず"
    );
}

/// CORE-1（#36）: `FetchOptions::validate`（`Fetcher::new` 経由）はゼロ値の
/// タイムアウト・接続タイムアウト・本文上限を `Error::InvalidInput` として
/// 早期に拒否する。
/// `Fetcher::new(options)` が `Error::InvalidInput` で失敗することを確認する
/// （`Fetcher` は `Debug` を実装しないため `expect_err` は使えない）。
fn assert_invalid_input(options: FetchOptions) {
    match Fetcher::new(options) {
        Ok(_) => panic!("InvalidInput になるはずが Fetcher::new が成功した"),
        Err(err) => assert!(
            matches!(err, Error::InvalidInput { .. }),
            "unexpected error: {err:?}"
        ),
    }
}

#[test]
fn core_1_fetcher_new_rejects_zero_timeout() {
    assert_invalid_input(FetchOptions::new().with_timeout(Duration::from_secs(0)));
}

#[test]
fn core_1_fetcher_new_rejects_zero_connect_timeout() {
    assert_invalid_input(FetchOptions::new().with_connect_timeout(Duration::from_secs(0)));
}

#[test]
fn core_1_fetcher_new_rejects_zero_max_body_bytes() {
    assert_invalid_input(FetchOptions::new().with_max_body_bytes(0));
}

/// CORE-1（#36）: 解析できない URL（scheme を欠く等）を渡すと
/// `Error::InvalidInput` を返す（`Url::parse` 失敗の経路）。
#[tokio::test]
async fn core_1_fetch_rejects_unparseable_url() {
    let fetcher = Fetcher::new(FetchOptions::new()).expect("Fetcher::new が失敗しないこと");

    let err = fetcher
        .get("not a url")
        .await
        .expect_err("解析できない URL は InvalidInput のはず");
    assert!(
        matches!(err, Error::InvalidInput { .. }),
        "unexpected error: {err:?}"
    );
}

/// CORE-1（#36）: 200 応答は status・body・content_type を具体値で返す。
/// 404 応答も `Err` にならず `Ok` で返る（4xx/5xx をエラー扱いしない設計）。
#[tokio::test]
async fn core_1_fetch_ok_returns_status_and_body() {
    let ok_port = spawn_loopback_server(|mut stream| {
        drain_request_head(&mut stream);
        let body = b"hello world";
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body);
    });
    let not_found_port = spawn_loopback_server(|mut stream| {
        drain_request_head(&mut stream);
        let head = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(head.as_bytes());
    });

    let fetcher = Fetcher::new(loopback_allowed_options()).expect("Fetcher::new が失敗しないこと");

    let ok = fetcher
        .get(&format!("http://127.0.0.1:{ok_port}/"))
        .await
        .expect("200 応答は Ok になるはず");
    assert_eq!(ok.status(), 200);
    assert_eq!(ok.body(), b"hello world");
    assert_eq!(ok.body_text_lossy(), "hello world");
    assert_eq!(ok.content_type(), Some("text/plain"));
    assert_eq!(ok.final_url(), format!("http://127.0.0.1:{ok_port}/"));

    let not_found = fetcher
        .get(&format!("http://127.0.0.1:{not_found_port}/"))
        .await
        .expect("404 応答も Ok になるはず（4xx/5xx はエラー扱いしない）");
    assert_eq!(not_found.status(), 404);
    assert_eq!(not_found.body(), b"");
}

/// CORE-1: `allow_private_network_access`
/// が既定（`false`）のとき、取得先がループバック（`127.0.0.1`）へ解決される
/// 場合は接続前に `Error::DisallowedAddress` を返す（security.md「SSRF」）。
#[tokio::test]
async fn core_1_fetch_rejects_loopback_address_by_default() {
    let port = spawn_loopback_server(|mut stream| {
        drain_request_head(&mut stream);
        let head = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(head.as_bytes());
    });

    let fetcher = Fetcher::new(FetchOptions::new()).expect("Fetcher::new が失敗しないこと");

    let err = fetcher
        .get(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect_err("既定ではループバックへの接続は拒否されるはず");
    assert!(
        matches!(err, Error::DisallowedAddress { ref address } if address == "127.0.0.1"),
        "unexpected error: {err:?}"
    );
}

/// CORE-1: `allow_private_network_access`
/// を `true` にすると、ループバックへの接続が既定の拒否を回避して成功する
/// （opt-in の動作確認）。
#[tokio::test]
async fn core_1_fetch_allows_loopback_when_opted_in() {
    let port = spawn_loopback_server(|mut stream| {
        drain_request_head(&mut stream);
        let head = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(b"ok");
    });

    let fetcher = Fetcher::new(loopback_allowed_options()).expect("Fetcher::new が失敗しないこと");

    let ok = fetcher
        .get(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect("opt-in 時はループバックへの接続が成功するはず");
    assert_eq!(ok.status(), 200);
    assert_eq!(ok.body(), b"ok");
}

/// CORE-1: IP リテラル host（DNS を
/// 介さない）でも `SafeResolver` が同じ拒否を適用する（`Url::parse` を通した
/// IPv4 リテラルが `ToSocketAddrs` でそのまま解決される経路の確認）。
#[tokio::test]
async fn core_1_fetch_rejects_ipv4_literal_loopback_by_default() {
    let fetcher = Fetcher::new(FetchOptions::new()).expect("Fetcher::new が失敗しないこと");

    let err = fetcher
        .get("http://127.0.0.1:1/")
        .await
        .expect_err("IP リテラルのループバックも既定では拒否されるはず");
    assert!(
        matches!(err, Error::DisallowedAddress { ref address } if address == "127.0.0.1"),
        "unexpected error: {err:?}"
    );
}

/// CORE-1（#37。TASK-24.3・MS-1）: 全体タイムアウトは、応答ヘッダ受信後・本文
/// ストリーミング中の沈黙でも打ち切る（`core_1_fetch_errors_on_timeout`
/// はヘッダ受信前の沈黙のみを確認していたため、`chunk()` のエラー経路
/// （`map_reqwest_error` の `is_timeout()` 分岐）をここで補強する）。
#[tokio::test]
async fn core_1_fetch_errors_on_timeout_during_body_streaming() {
    let port = spawn_loopback_server(|mut stream| {
        drain_request_head(&mut stream);
        let head = "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&[b'a'; 10]);
        thread::sleep(Duration::from_secs(5));
    });

    let options = loopback_allowed_options().with_timeout(Duration::from_millis(300));
    let fetcher = Fetcher::new(options).expect("Fetcher::new が失敗しないこと");

    let started = std::time::Instant::now();
    let err = fetcher
        .get(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect_err("本文受信中の沈黙もタイムアウトになるはず");
    assert!(
        matches!(err, Error::Timeout { limit } if limit == Duration::from_millis(300)),
        "unexpected error: {err:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "タイムアウトが実際に打ち切っているはず（elapsed: {:?}）",
        started.elapsed()
    );
}

/// CORE-1（#37。TASK-24.3・MS-1）: `max_redirects` を超えるリダイレクトは
/// `Error::TooManyRedirects` になり、サーバーへの到達回数は
/// `max_redirects + 1`（初回 + 追跡した `max_redirects` 回）で打ち切られる
/// （`attempt.previous().len() > max_redirects` の判定を「追跡した回数」で
/// 具体値検証する）。
#[tokio::test]
async fn core_1_fetch_too_many_redirects_request_count() {
    const MAX_REDIRECTS: usize = 3;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
    let port = listener.local_addr().expect("local_addr").port();
    let counter = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter_for_server = counter.clone();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let counter = counter_for_server.clone();
            thread::spawn(move || {
                let mut stream = stream;
                drain_request_head(&mut stream);
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let body = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(body.as_bytes());
            });
        }
    });

    let options = loopback_allowed_options().with_max_redirects(MAX_REDIRECTS);
    let fetcher = Fetcher::new(options).expect("Fetcher::new が失敗しないこと");

    let err = fetcher
        .get(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect_err("無限リダイレクトは上限で打ち切られるはず");
    assert!(
        matches!(
            err,
            Error::TooManyRedirects {
                limit: MAX_REDIRECTS
            }
        ),
        "unexpected error: {err:?}"
    );
    // サーバーはレスポンスを書く前にカウンタをインクリメントし、reqwest は
    // 直前のレスポンスを受け取るまで次のリクエストを送らないため、`get()`
    // が返った時点でカウンタは既に確定している（ポーリング不要）。
    let reached = counter.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        reached,
        MAX_REDIRECTS + 1,
        "初回 + max_redirects 回の追跡でサーバーへ到達するはず"
    );
}

/// CORE-1（#37。TASK-24.3・MS-1）: 相対パスの `Location`（`/next`）を基準 URL に
/// 対して解決してから追跡し、`final_url()` が絶対 URL の追跡先と一致する。
#[tokio::test]
async fn core_1_fetch_follows_relative_location_and_reports_final_url() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
    let port = listener.local_addr().expect("local_addr").port();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            thread::spawn(move || {
                let mut stream = stream;
                let mut buf = [0u8; 1024];
                let mut data = Vec::new();
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            data.extend_from_slice(&buf[..n]);
                            if data.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let request_line = String::from_utf8_lossy(&data);
                if request_line.starts_with("GET /next ") {
                    let head = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(b"ok");
                } else {
                    let body = "HTTP/1.1 302 Found\r\nLocation: /next\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(body.as_bytes());
                }
            });
        }
    });

    let fetcher = Fetcher::new(loopback_allowed_options()).expect("Fetcher::new が失敗しないこと");

    let ok = fetcher
        .get(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect("相対 Location の追跡は成功するはず");
    assert_eq!(ok.status(), 200);
    assert_eq!(ok.body(), b"ok");
    assert_eq!(ok.final_url(), format!("http://127.0.0.1:{port}/next"));
}

/// CORE-1（#37。TASK-24.3・MS-1）: リダイレクト元 URL に含まれる userinfo
/// （`user:pass@host`）は、リダイレクト追跡後の `final_url()` からも常に
/// 取り除かれる（security.md 秘密情報混入防止）。相対 `Location` への
/// リダイレクトは authority（userinfo を含む）を引き継いで解決される
/// ため、初回リクエストへ 200 を返すだけでは追跡後の挙動を検証できない。
/// 302 + 相対 `Location` で追跡先へ導き、そこで 200 を返す構成にする。
#[tokio::test]
async fn core_1_fetch_strips_userinfo_from_final_url() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
    let port = listener.local_addr().expect("local_addr").port();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            thread::spawn(move || {
                let mut stream = stream;
                let mut buf = [0u8; 1024];
                let mut data = Vec::new();
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            data.extend_from_slice(&buf[..n]);
                            if data.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let request_line = String::from_utf8_lossy(&data);
                if request_line.starts_with("GET /next ") {
                    let head = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(b"ok");
                } else {
                    let body = "HTTP/1.1 302 Found\r\nLocation: /next\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(body.as_bytes());
                }
            });
        }
    });

    let fetcher = Fetcher::new(loopback_allowed_options()).expect("Fetcher::new が失敗しないこと");

    let ok = fetcher
        .get(&format!("http://user:dummy-secret@127.0.0.1:{port}/"))
        .await
        .expect("userinfo 付き URL の取得は成功するはず");
    assert_eq!(ok.status(), 200);
    assert_eq!(ok.body(), b"ok");
    assert_eq!(ok.final_url(), format!("http://127.0.0.1:{port}/next"));
    assert!(!ok.final_url().contains("dummy-secret"));
    assert!(!ok.final_url().contains('@'));
}

/// CORE-1（#37。TASK-24.3・MS-1）: `Location` ヘッダを伴わない 3xx 応答は
/// リダイレクトとして扱われず、そのまま `Ok` として返る
/// （`status()` がそのステータスコードになる）。
#[tokio::test]
async fn core_1_fetch_returns_3xx_without_location_as_ok() {
    let port = spawn_loopback_server(|mut stream| {
        drain_request_head(&mut stream);
        let head = "HTTP/1.1 302 Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(head.as_bytes());
    });

    let fetcher = Fetcher::new(loopback_allowed_options()).expect("Fetcher::new が失敗しないこと");

    let ok = fetcher
        .get(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect("Location の無い 3xx は Ok になるはず");
    assert_eq!(ok.status(), 302);
}

/// CORE-1（#37。TASK-24.3・MS-1）: リクエストヘッダを読み切った後に応答を送らず
/// 接続を閉じたサーバーへの取得は `Error::Network` になる。
#[tokio::test]
async fn core_1_fetch_network_error_when_server_closes_without_response() {
    let port = spawn_loopback_server(|mut stream| {
        drain_request_head(&mut stream);
        // 応答を送らずそのまま接続を閉じる（drop）。
    });

    let fetcher = Fetcher::new(loopback_allowed_options()).expect("Fetcher::new が失敗しないこと");

    let err = fetcher
        .get(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect_err("応答なしで接続を閉じるサーバーは Network エラーになるはず");
    assert!(
        matches!(err, Error::Network { .. }),
        "unexpected error: {err:?}"
    );
}

/// CORE-1（#37。TASK-24.3・MS-1）: HTTP として解釈できない応答（ステータス行が
/// 存在しない）を返すサーバーへの取得は `Error::Network` になる。
#[tokio::test]
async fn core_1_fetch_network_error_on_malformed_response() {
    let port = spawn_loopback_server(|mut stream| {
        drain_request_head(&mut stream);
        let _ = stream.write_all(b"garbage\r\n\r\n");
    });

    let fetcher = Fetcher::new(loopback_allowed_options()).expect("Fetcher::new が失敗しないこと");

    let err = fetcher
        .get(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect_err("不正な応答は Network エラーになるはず");
    assert!(
        matches!(err, Error::Network { .. }),
        "unexpected error: {err:?}"
    );
}

/// CORE-1（#37。TASK-24.3・MS-1）: `Content-Length` で宣言した本文サイズより
/// 少ないバイト数だけ送って接続を閉じた場合（truncated body）は
/// `Error::Network` になる。
#[tokio::test]
async fn core_1_fetch_network_error_on_truncated_body() {
    let port = spawn_loopback_server(|mut stream| {
        drain_request_head(&mut stream);
        let head = "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&[b'a'; 10]);
        // 残り 90 バイトを送らずに接続を閉じる。
    });

    let fetcher = Fetcher::new(loopback_allowed_options()).expect("Fetcher::new が失敗しないこと");

    let err = fetcher
        .get(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect_err("本文が途中で打ち切られた場合は Network エラーになるはず");
    assert!(
        matches!(err, Error::Network { .. }),
        "unexpected error: {err:?}"
    );
}

/// CORE-1（#37。TASK-24.3・MS-1）: 接続はできても応答を得られない相手への
/// 取得は `Error::Network`（接続断）になる。[`spawn_close_without_response_server`]
/// が本プロセス内でポートを保持し続けるため、空きポートを bind して即座に
/// 手放す方式と異なりポート再利用の競合が
/// 起きない。
#[tokio::test]
async fn core_1_fetch_network_error_on_no_response_before_close() {
    let port = spawn_close_without_response_server();

    let fetcher = Fetcher::new(loopback_allowed_options()).expect("Fetcher::new が失敗しないこと");

    let err = fetcher
        .get(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect_err("応答なしに閉じられた接続への取得は失敗するはず");
    assert!(
        matches!(err, Error::Network { .. }),
        "unexpected error: {err:?}"
    );
}

/// CORE-1（#37。TASK-24.3・MS-1・security.md 秘密情報混入防止）:
/// `Error::Network` の `message` は、取得元 URL に含まれる userinfo・
/// クエリパラメータの秘密情報を含まない（`reqwest::Error::without_url()`
/// の契約確認）。メッセージ全文の一致は reqwest 更新で壊れやすいため
/// assert しない。[`spawn_close_without_response_server`] を使い、ポート再利用の
/// 競合を避けて接続断を確定的に起こす。
#[tokio::test]
async fn core_1_fetch_network_error_does_not_leak_secrets_in_message() {
    let port = spawn_close_without_response_server();

    let fetcher = Fetcher::new(loopback_allowed_options()).expect("Fetcher::new が失敗しないこと");

    let err = fetcher
        .get(&format!(
            "http://user:dummy-secret@127.0.0.1:{port}/?token=dummy-token"
        ))
        .await
        .expect_err("応答なしに閉じられた接続への取得は失敗するはず");
    match err {
        Error::Network { message } => {
            assert!(
                !message.contains("dummy-secret"),
                "message に秘密情報が漏れている: {message}"
            );
            assert!(
                !message.contains("dummy-token"),
                "message に秘密情報が漏れている: {message}"
            );
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

/// CORE-1（#37。TASK-24.3・MS-1）: `Content-Length` がちょうど `max_body_bytes` と
/// 等しい応答は `Ok` になり、`body()` の長さも一致する（事前検査の境界値）。
#[tokio::test]
async fn core_1_fetch_ok_when_content_length_equals_max_body_bytes() {
    const LIMIT: usize = 1024;
    let port = spawn_loopback_server(|mut stream| {
        drain_request_head(&mut stream);
        let head =
            format!("HTTP/1.1 200 OK\r\nContent-Length: {LIMIT}\r\nConnection: close\r\n\r\n");
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&vec![b'x'; LIMIT]);
    });

    let options = loopback_allowed_options().with_max_body_bytes(LIMIT as u64);
    let fetcher = Fetcher::new(options).expect("Fetcher::new が失敗しないこと");

    let ok = fetcher
        .get(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect("Content-Length == max_body_bytes は Ok になるはず");
    assert_eq!(ok.body().len(), LIMIT);
}

/// CORE-1（#37。TASK-24.3・MS-1）: `Content-Length` ヘッダを持たない
/// close-delimited body で、ちょうど `max_body_bytes` バイトなら `Ok`、
/// 1 バイト超えると `Error::ResponseTooLarge` になる（ストリーミング検査の
/// 境界値。事前検査ではなく逐次検査側の境界を確認する）。
#[tokio::test]
async fn core_1_fetch_ok_when_streamed_body_equals_max_body_bytes() {
    const LIMIT: usize = 1024;
    let port = spawn_loopback_server(|mut stream| {
        drain_request_head(&mut stream);
        let head = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&vec![b'x'; LIMIT]);
    });

    let options = loopback_allowed_options().with_max_body_bytes(LIMIT as u64);
    let fetcher = Fetcher::new(options).expect("Fetcher::new が失敗しないこと");

    let ok = fetcher
        .get(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect("ストリーミング検査でちょうど上限のときは Ok になるはず");
    assert_eq!(ok.body().len(), LIMIT);
}

/// [`core_1_fetch_ok_when_streamed_body_equals_max_body_bytes`] の +1 バイト
/// 版: close-delimited body が上限を 1 バイト超えると
/// `Error::ResponseTooLarge` になる。
#[tokio::test]
async fn core_1_fetch_rejects_streamed_body_one_byte_over_max_body_bytes() {
    const LIMIT: usize = 1024;
    let port = spawn_loopback_server(|mut stream| {
        drain_request_head(&mut stream);
        let head = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&vec![b'x'; LIMIT + 1]);
    });

    let options = loopback_allowed_options().with_max_body_bytes(LIMIT as u64);
    let fetcher = Fetcher::new(options).expect("Fetcher::new が失敗しないこと");

    let err = fetcher
        .get(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect_err("上限を 1 バイト超える close-delimited body は Err になるはず");
    assert!(
        matches!(err, Error::ResponseTooLarge { limit } if limit == LIMIT as u64),
        "unexpected error: {err:?}"
    );
}

/// CORE-1（#37。TASK-24.3・MS-1）: `Transfer-Encoding: chunked` で送られた本文が
/// `max_body_bytes` を超える場合も `Error::ResponseTooLarge` になる
/// （`Content-Length` を持たないもう一つの実応答形状のストリーミング検査）。
/// 上限内では連結後の本文が具体値で一致することも併せて確認する。
#[tokio::test]
async fn core_1_fetch_rejects_oversized_chunked_body() {
    let port = spawn_loopback_server(|mut stream| {
        drain_request_head(&mut stream);
        let head = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(head.as_bytes());
        // 8 バイトのチャンクを 3 回（計 24 バイト）送る。
        for _ in 0..3 {
            let _ = stream.write_all(b"8\r\naaaaaaaa\r\n");
        }
        let _ = stream.write_all(b"0\r\n\r\n");
    });

    let options = loopback_allowed_options().with_max_body_bytes(16);
    let fetcher = Fetcher::new(options).expect("Fetcher::new が失敗しないこと");

    let err = fetcher
        .get(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect_err("chunked 本文の合計が上限を超える場合は Err になるはず");
    assert!(
        matches!(err, Error::ResponseTooLarge { limit: 16 }),
        "unexpected error: {err:?}"
    );
}

/// CORE-1（#37。TASK-24.3・MS-1）: 上限内の chunked 本文は連結後の本文が具体値で
/// 一致する（chunked デコード自体の回帰検出）。
#[tokio::test]
async fn core_1_fetch_ok_reassembles_chunked_body() {
    let port = spawn_loopback_server(|mut stream| {
        drain_request_head(&mut stream);
        let head = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(b"5\r\nhello\r\n");
        let _ = stream.write_all(b"1\r\n \r\n");
        let _ = stream.write_all(b"5\r\nworld\r\n");
        let _ = stream.write_all(b"0\r\n\r\n");
    });

    let fetcher = Fetcher::new(loopback_allowed_options()).expect("Fetcher::new が失敗しないこと");

    let ok = fetcher
        .get(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect("上限内の chunked 本文は Ok になるはず");
    assert_eq!(ok.body(), b"hello world");
}

/// CORE-1（#37。TASK-24.3・MS-1）: `http`/`https` 以外の scheme はネットワークに
/// 触れずに送信前で拒否される（テーブル駆動。`core_1_fetch_rejects_non_http_scheme`
/// の `file:` 単体を拡張し、拒否対象 scheme を網羅する）。
#[tokio::test]
async fn core_1_fetch_rejects_disallowed_schemes_before_send() {
    let fetcher = Fetcher::new(FetchOptions::new()).expect("Fetcher::new が失敗しないこと");

    let cases = [
        ("data:text/html,x", "data"),
        ("javascript:alert(1)", "javascript"),
        ("ftp://example.com/", "ftp"),
        ("ws://example.com/", "ws"),
        ("about:blank", "about"),
    ];
    for (url, expected_scheme) in cases {
        let err = fetcher
            .get(url)
            .await
            .expect_err(&format!("{url} は拒否されるはず"));
        assert!(
            matches!(err, Error::DisallowedScheme { ref scheme } if scheme == expected_scheme),
            "unexpected error for {url}: {err:?}"
        );
    }
}

/// CORE-1（#37。TASK-24.3・MS-1・security.md 「SSRF」）: 内部アドレスの IP
/// リテラル host（IPv6 ループバック・リンクローカルのメタデータサービス
/// アドレス・プライベートアドレス・WHATWG の 10 進/16 進正規化表記）は、
/// いずれも正規化後の表示形（`is_disallowed_address` が判定に使う
/// `IpAddr` の文字列表現）で `Error::DisallowedAddress` になる。
#[tokio::test]
async fn core_1_fetch_rejects_internal_ip_literals_before_send() {
    let fetcher = Fetcher::new(FetchOptions::new()).expect("Fetcher::new が失敗しないこと");

    let cases = [
        ("http://[::1]:1/", "::1"),
        ("http://[ff02::1]:1/", "ff02::1"), // IPv6 マルチキャスト（#464）
        (
            "http://169.254.169.254/latest/meta-data/",
            "169.254.169.254",
        ),
        ("http://10.0.0.1/", "10.0.0.1"),
        // WHATWG URL の host 正規化により 10 進数表記 2130706433 は
        // 127.0.0.1 に、16 進数表記 0x7f.1 は 127.0.0.1 に解決される。
        ("http://2130706433/", "127.0.0.1"),
        ("http://0x7f.1/", "127.0.0.1"),
    ];
    for (url, expected_address) in cases {
        let err = fetcher
            .get(url)
            .await
            .expect_err(&format!("{url} は拒否されるはず"));
        assert!(
            matches!(err, Error::DisallowedAddress { ref address } if address == expected_address),
            "unexpected error for {url}: {err:?}"
        );
    }
}

/// CORE-1（#37。TASK-24.3・MS-1・security.md 「SSRF」）: IP リテラルではなく
/// DNS 名（`localhost`）を host に持つ URL も、`SafeResolver`（`resolve_blocking`
/// 経由）が解決結果の IP を検査して拒否する。既存の内部アドレス拒否テストは
/// いずれも IP リテラル host（送信前検査）を対象にしており、DNS 名解決を
/// 経由する経路（`Policy::redirect` からも共有される `SafeResolver`）は
/// 単体テスト（`fetch.rs` の `mod tests`）でのみ検証されていたため、
/// end-to-end（`Fetcher::get` から）でも確認する。OS のリゾルバ設定により
/// `127.0.0.1`・`::1` のいずれに解決されても拒否対象であることを許容する。
#[tokio::test]
async fn core_1_fetch_rejects_localhost_dns_name_by_default() {
    let port = spawn_loopback_server(|mut stream| {
        drain_request_head(&mut stream);
        let head = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(head.as_bytes());
    });

    let fetcher = Fetcher::new(FetchOptions::new()).expect("Fetcher::new が失敗しないこと");

    let err = fetcher
        .get(&format!("http://localhost:{port}/"))
        .await
        .expect_err("localhost という DNS 名もループバックへ解決され拒否されるはず");
    assert!(
        matches!(
            err,
            Error::DisallowedAddress { ref address } if address == "127.0.0.1" || address == "::1"
        ),
        "unexpected error: {err:?}"
    );
}

/// CORE-1（#37。TASK-24.3・MS-1）: `Content-Type` ヘッダを持たない応答は
/// `content_type()` が `None` を返す（ヘッダ有無で分岐する経路の具体値検証）。
#[tokio::test]
async fn core_1_fetch_content_type_is_none_when_header_absent() {
    let port = spawn_loopback_server(|mut stream| {
        drain_request_head(&mut stream);
        let head = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(b"ok");
    });

    let fetcher = Fetcher::new(loopback_allowed_options()).expect("Fetcher::new が失敗しないこと");

    let ok = fetcher
        .get(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect("正常応答が得られるはず");
    assert_eq!(ok.content_type(), None);
}

/// CORE-1（#37。TASK-24.3・MS-1）: 本文が有効な UTF-8 でない場合、
/// `body()` は生バイト列をそのまま保持し、`body_text_lossy()` は不正な
/// バイト列を U+FFFD（置換文字）に置き換えた文字列を返す
/// （`String::from_utf8_lossy` への委譲を具体値で確認する）。
#[tokio::test]
async fn core_1_fetch_body_text_lossy_replaces_invalid_utf8() {
    const RAW_BODY: [u8; 3] = [0x61, 0xFF, 0x62];

    let port = spawn_loopback_server(|mut stream| {
        drain_request_head(&mut stream);
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            RAW_BODY.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&RAW_BODY);
    });

    let fetcher = Fetcher::new(loopback_allowed_options()).expect("Fetcher::new が失敗しないこと");

    let ok = fetcher
        .get(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect("正常応答が得られるはず");
    assert_eq!(ok.body(), &RAW_BODY);
    assert_eq!(ok.body_text_lossy(), "a\u{FFFD}b");
}

/// CORE-6（TASK-115・MS-3）: `Content-Type` の charset が Shift_JIS の本文を、`html_text()` が
/// U+FFFD を出さずに読む（`body_text_lossy()` は文字コードを判定しない）。
#[tokio::test]
async fn core_6_fetch_html_text_decodes_shift_jis_by_content_type() {
    // 「日本語」の Shift_JIS。
    const RAW_BODY: [u8; 6] = [0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA];

    let port = spawn_loopback_server(|mut stream| {
        drain_request_head(&mut stream);
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=Shift_JIS\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            RAW_BODY.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&RAW_BODY);
    });

    let fetcher = Fetcher::new(loopback_allowed_options()).expect("Fetcher::new が失敗しないこと");
    let ok = fetcher
        .get(&format!("http://127.0.0.1:{port}/"))
        .await
        .expect("正常応答が得られるはず");
    let decoded = ok.html_text();
    assert_eq!(decoded.text, "日本語");
    assert_eq!(decoded.info.encoding, "Shift_JIS");
    assert_eq!(decoded.info.diagnostics, []);
}

/// Cookie の試験の見本サーバー。本文に、受け取った `Cookie` ヘッダの値（無ければ `-`）を返す。
///
/// `/login` は Cookie を発行して `/home` へ送り、`/home` は Cookie が無ければ 401、`/logout` は
/// Cookie を消す。`/to?<URL>` は `<URL>` へリダイレクトする。
fn spawn_cookie_server() -> u16 {
    spawn_loopback_server(|mut stream| {
        let mut head = Vec::new();
        let mut buf = [0u8; 1024];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
            match stream.read(&mut buf) {
                Ok(n) if n > 0 => head.extend_from_slice(&buf[..n]),
                _ => return,
            }
        }
        let head = String::from_utf8_lossy(&head).into_owned();
        let target = head.split(' ').nth(1).unwrap_or("/");
        let cookie = head
            .lines()
            .find_map(|line| line.strip_prefix("cookie: "))
            .unwrap_or("-");
        let authorized = head.contains("authorization: Basic");
        let cookie = if target == "/auth" && authorized {
            "authorized"
        } else {
            cookie
        };
        let (status, extra) = match target {
            "/login" => (
                "302 Found",
                "Location: /home\r\n\
                 Set-Cookie: sid=secret-value; Path=/; HttpOnly\r\n\
                 Set-Cookie: strict=1; Path=/; SameSite=Strict\r\n"
                    .to_string(),
            ),
            "/remember" => (
                "200 OK",
                "Set-Cookie: sid=kept; Path=/; Max-Age=3600\r\n".to_string(),
            ),
            "/logout" => (
                "200 OK",
                "Set-Cookie: sid=; Path=/; Max-Age=0\r\n".to_string(),
            ),
            "/utf8" => ("302 Found", "Location: /ログイン\r\n".to_string()),
            "/loop" => {
                std::thread::sleep(Duration::from_millis(100));
                ("302 Found", "Location: /loop\r\n".to_string())
            }
            "/home" if cookie == "-" => ("401 Unauthorized", String::new()),
            _ => match target.strip_prefix("/to?") {
                Some(url) => ("302 Found", format!("Location: {url}\r\n")),
                None => ("200 OK", String::new()),
            },
        };
        let _ = write!(
            stream,
            "HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{cookie}",
            cookie.len()
        );
    })
}

async fn get_text(fetcher: &Fetcher, url: &str) -> (u16, String) {
    let response = fetcher.get(url).await.expect("fetch");
    (response.status(), response.body_text_lossy())
}

/// `PROF-7`・`CORE-5` (8): ログインで受け取った Cookie を、リダイレクト先と次の読み込みに返す。
#[tokio::test]
async fn prof_7_login_cookie_opens_protected_page_until_logout() {
    let base = format!("http://127.0.0.1:{}", spawn_cookie_server());
    let fetcher = Fetcher::new(loopback_allowed_options().with_session_cookies(true)).expect("new");
    let home = format!("{base}/home");

    assert_eq!(get_text(&fetcher, &home).await, (401, "-".into()));
    let logged_in = (200, "sid=secret-value; strict=1".to_string());
    let response = fetcher.get(&format!("{base}/login")).await.expect("login");
    assert_eq!(response.final_url(), home);
    assert_eq!((response.status(), response.body_text_lossy()), logged_in);
    assert_eq!(get_text(&fetcher, &home).await, logged_in);

    get_text(&fetcher, &format!("{base}/logout")).await;
    assert_eq!(get_text(&fetcher, &home).await, (200, "strict=1".into()));
}

/// `PROF-7`: 別のポート・別のホスト・別の `Fetcher` へ漏れない。リダイレクトで送られても同じ。
#[tokio::test]
async fn prof_7_cookie_does_not_leak_to_other_origins() {
    let port = spawn_cookie_server();
    let base = format!("http://127.0.0.1:{port}");
    let other_port = format!("http://127.0.0.1:{}", spawn_cookie_server());
    let other_host = format!("http://localhost:{port}");
    let options = loopback_allowed_options().with_session_cookies(true);
    let fetcher = Fetcher::new(options.clone()).expect("new");
    get_text(&fetcher, &format!("{base}/login")).await;

    for other in [&other_port, &other_host] {
        let none = (200, "-".to_string());
        assert_eq!(get_text(&fetcher, &format!("{other}/x")).await, none);
        let via_redirect = format!("{base}/to?{other}/x");
        assert_eq!(get_text(&fetcher, &via_redirect).await, none);
        // 別のオリジンを経由して戻ると `SameSite=Strict` だけ外れる。
        let back = format!("{other}/to?{base}/x");
        let lax = (200, "sid=secret-value".to_string());
        assert_eq!(get_text(&fetcher, &back).await, lax);
    }
    let another = Fetcher::new(options).expect("new");
    assert_eq!(get_text(&another, &format!("{base}/x")).await.1, "-");
}

/// `PROF-7`: 既定では覚えない。有効でも `get` 以外の取得では送らない。
#[tokio::test]
async fn prof_7_cookies_are_opt_in_and_limited_to_get() {
    let base = format!("http://127.0.0.1:{}", spawn_cookie_server());
    let login = format!("{base}/login");
    let page = format!("{base}/x");

    let off = Fetcher::new(loopback_allowed_options()).expect("new");
    assert_eq!(get_text(&off, &login).await, (401, "-".into()));

    let on = Fetcher::new(loopback_allowed_options().with_session_cookies(true)).expect("new");
    get_text(&on, &login).await;
    let script = on.get_with_max_body(&page, 1024).await.expect("script");
    assert_eq!(script.body_text_lossy(), "-");
    let limit = Duration::from_secs(10);
    let net = on.get_for_page_net(&page, 1024, limit).await.expect("net");
    assert_eq!(net.body_text_lossy(), "-");
}

/// `PROF-7`・`SEC-2`: Cookie を覚える取得でも、リダイレクトの検査は変わらない。エラーに値が出ない。
#[tokio::test]
async fn prof_7_redirect_checks_apply_and_errors_hide_cookie_value() {
    let base = format!("http://127.0.0.1:{}", spawn_cookie_server());
    let options = loopback_allowed_options()
        .with_session_cookies(true)
        .with_max_redirects(1);
    let fetcher = Fetcher::new(options).expect("new");
    get_text(&fetcher, &format!("{base}/login")).await;

    let file = fetcher.get(&format!("{base}/to?file:///etc/hosts")).await;
    let file = file.expect_err("file scheme");
    assert!(matches!(&file, Error::DisallowedScheme { scheme } if scheme == "file"));
    let many = fetcher.get(&format!("{base}/to?/to?/x")).await;
    let many = many.expect_err("too many redirects");
    assert!(matches!(many, Error::TooManyRedirects { limit: 1 }));
    let refused = fetcher.get(&format!("{base}/to?http://127.0.0.1:1/")).await;
    let refused = refused.expect_err("connection refused");
    for error in [file, many, refused] {
        assert!(!format!("{error:?} {error}").contains("secret-value"));
    }
}

/// `PROF-7`・`SEC-2`: Cookie を覚える取得でも、既定では内部アドレスへつながない。
#[tokio::test]
async fn prof_7_private_address_is_rejected_with_session_cookies() {
    let fetcher = Fetcher::new(FetchOptions::new().with_session_cookies(true)).expect("new");
    let error = fetcher.get("http://127.0.0.1:1/").await.expect_err("ssrf");
    assert!(matches!(error, Error::DisallowedAddress { .. }), "{error}");
}

/// `PROF-7`: リダイレクトのたどり方は、Cookie の有効・無効で変わらない。
#[tokio::test]
async fn prof_7_redirects_behave_the_same_with_and_without_cookies() {
    let port = spawn_cookie_server();
    let base = format!("http://127.0.0.1:{port}");
    let other = format!("http://127.0.0.1:{}", spawn_cookie_server());
    for enabled in [false, true] {
        let options = loopback_allowed_options().with_session_cookies(enabled);
        let fetcher = Fetcher::new(options.clone()).expect("new");

        let utf8 = fetcher.get(&format!("{base}/utf8")).await.expect("utf8");
        let expected = format!("{base}/%E3%83%AD%E3%82%B0%E3%82%A4%E3%83%B3");
        assert_eq!(utf8.final_url(), expected, "{enabled}");

        // URL の認証情報は、別のオリジンへ引き継がない。
        let to = format!("http://user:dummy@127.0.0.1:{port}/to?");
        let same = get_text(&fetcher, &format!("{to}/auth")).await.1;
        let cross = get_text(&fetcher, &format!("{to}{other}/auth")).await.1;
        assert_eq!((&*same, &*cross), ("authorized", "-"), "{enabled}");

        // 全体タイムアウトはリダイレクトをまたいで 1 つ。
        let options = options.with_timeout(Duration::from_millis(500));
        let hasty = Fetcher::new(options.with_max_redirects(20)).expect("new");
        let error = hasty.get(&format!("{base}/loop")).await;
        let error = error.expect_err("timeout");
        assert!(matches!(error, Error::Timeout { .. }), "{enabled} {error}");
    }
}

/// `PROF-7`（TASK-116・MS-3）: `with_profile` は開き直しても Cookie を返す。Cookie が無効なら何も保存しない。
/// Windows では保存せず、同じ取得器の中でだけ返す（`Profile::delete` が未実装。`PROF-5`・TASK-53・MS-3）。
#[tokio::test]
async fn prof_7_with_profile_keeps_login_after_reopen() {
    let root = fandhe_browser_profile::test_base_dir()
        .join(format!("fandhe-core-fetch-cookie-{}", std::process::id()));
    let open = |enabled| {
        let profile = fandhe_browser_profile::Profile::open(&root).expect("open profile");
        let options = loopback_allowed_options().with_session_cookies(enabled);
        Fetcher::with_profile(options, std::sync::Arc::new(profile)).expect("fetcher")
    };
    let base = format!("http://127.0.0.1:{}", spawn_cookie_server());

    get_text(&open(false), &format!("{base}/remember")).await;
    let saved = std::fs::read_dir(root.join("cookies")).expect("read dir");
    assert_eq!(saved.count(), 0);

    let fetcher = open(true);
    get_text(&fetcher, &format!("{base}/remember")).await;
    let same = get_text(&fetcher, &format!("{base}/home")).await;
    drop(fetcher);
    let file = root.join("cookies").join("cookies.toml").exists();
    let reopened = get_text(&open(true), &format!("{base}/home")).await;
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(same, (200, "sid=kept".to_string()));
    let expected = if cfg!(windows) {
        (401, "-")
    } else {
        (200, "sid=kept")
    };
    assert_eq!((reopened.0, reopened.1.as_str()), expected);
    assert_eq!(file, !cfg!(windows));
}

/// `PROF-5`・`PROF-7`（TASK-53・TASK-116・MS-3）: 保存した Cookie は別のプロファイルでは送らず、プロファイルを消すと消える。
/// Windows では Cookie を保存せず、プロファイルの削除も未実装。
#[cfg(unix)]
#[tokio::test]
async fn prof_5_prof_7_cookies_stay_in_profile_and_are_deleted_with_it() {
    let root = fandhe_browser_profile::test_base_dir()
        .join(format!("fandhe-core-fetch-isolated-{}", std::process::id()));
    std::fs::create_dir(&root).expect("root");
    let profile = |name| fandhe_browser_profile::Profile::open(root.join(name)).expect("profile");
    let open = |name| {
        let options = loopback_allowed_options().with_session_cookies(true);
        Fetcher::with_profile(options, std::sync::Arc::new(profile(name))).expect("fetcher")
    };
    let base = format!("http://127.0.0.1:{}", spawn_cookie_server());
    let home = format!("{base}/home");

    get_text(&open("a"), &format!("{base}/remember")).await;
    let kept = get_text(&open("a"), &home).await;
    let other = get_text(&open("b"), &home).await;
    profile("a").delete().expect("delete");
    let deleted = get_text(&open("a"), &home).await;
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(kept, (200, "sid=kept".to_string()));
    assert_eq!(other, (401, "-".to_string()));
    assert_eq!(deleted, (401, "-".to_string()));
}

/// 200 を返すサーバーを起動する。`GET /go?<Location>` には 302 で `<Location>` へ送る。
fn spawn_redirecting_server() -> u16 {
    spawn_loopback_server(|mut stream| {
        let mut buf = [0u8; 1024];
        let n = stream.read(&mut buf).unwrap_or(0);
        let head = String::from_utf8_lossy(buf.get(..n).unwrap_or_default()).into_owned();
        let path = head.split(' ').nth(1).unwrap_or("/");
        let response = match path.strip_prefix("/go?") {
            Some(location) => format!(
                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ),
            None => {
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_string()
            }
        };
        let _ = stream.write_all(response.as_bytes());
    })
}

/// `targets` だけを許す取得器（`session_cookies` で主フレームの取得の経路を切り替える）。
fn listed_fetcher(targets: &[String], allow_private: bool, session_cookies: bool) -> Fetcher {
    let targets = AllowedTargets::new(
        targets
            .iter()
            .map(|t| AllowedTarget::parse(t).expect("valid target")),
    );
    let options = FetchOptions::new()
        .with_allow_private_network_access(allow_private)
        .with_allowed_targets(targets)
        .with_session_cookies(session_cookies);
    Fetcher::new(options).expect("Fetcher::new")
}

fn assert_disallowed<T: std::fmt::Debug>(result: Result<T, Error>, expected: &str) {
    match result {
        Err(Error::DisallowedAddress { address }) => assert_eq!(address, expected),
        other => panic!("{expected} として断られるはず: {other:?}"),
    }
}

/// 名前解決の検査で断られたこと（`localhost` の解決先の順は OS で違うため、ループバックのどちらかを受ける）。
fn assert_resolved_loopback_disallowed<T: std::fmt::Debug>(result: Result<T, Error>) {
    match result {
        Err(Error::DisallowedAddress { address }) => {
            assert!(
                ["127.0.0.1", "::1"].contains(&address.as_str()),
                "{address}"
            )
        }
        other => panic!("ループバックとして断られるはず: {other:?}"),
    }
}

/// `RENDER-3`・`SEC-2`・TASK-134・MS-12: 一覧の (IP, port) だけを開き、ポート違い・scheme 違い・一覧に無い名前と、
/// リダイレクトで一覧の外の内側へ出る先は断る。主フレームの経路（Cookie なし・あり）とサブリソースで同じ。
#[tokio::test]
async fn render_3_fetch_opens_only_listed_ip_and_port() {
    let listed = spawn_redirecting_server();
    let other = spawn_redirecting_server();
    for session_cookies in [false, true] {
        let fetcher = listed_fetcher(
            &[format!("http://127.0.0.1:{listed}")],
            false,
            session_cookies,
        );
        let ok = fetcher
            .get(&format!("http://127.0.0.1:{listed}/"))
            .await
            .expect("一覧の宛先は開けるはず");
        assert_eq!((ok.status(), ok.body()), (200, &b"ok"[..]));
        let sub = fetcher
            .get_with_max_body(&format!("http://127.0.0.1:{listed}/"), 1024)
            .await
            .expect("一覧の宛先はサブリソースでも開けるはず");
        assert_eq!(sub.status(), 200);
        let go = |to: String| format!("http://127.0.0.1:{listed}/go?{to}");
        for url in [
            format!("http://127.0.0.1:{other}/"),
            format!("https://127.0.0.1:{listed}/"),
            go(format!("http://127.0.0.1:{other}/")),
        ] {
            assert_disallowed(fetcher.get(&url).await, "127.0.0.1");
            assert_disallowed(fetcher.get_with_max_body(&url, 1024).await, "127.0.0.1");
        }
        // 一覧に無い名前は、解決先が一覧の (IP, port) でも断る（主フレームは一覧、サブリソースは名前解決の検査）。
        let name = format!("http://localhost:{listed}/");
        assert_disallowed(fetcher.get(&name).await, "localhost");
        assert_resolved_loopback_disallowed(fetcher.get_with_max_body(&name, 1024).await);
    }
}

/// `RENDER-3`・`SEC-2`・TASK-134・MS-12: 一覧の `localhost` はループバックに固定して開く。ポート違いと
/// `a.localhost`・`localhost.` は断る。
#[tokio::test]
async fn render_3_fetch_opens_listed_localhost_only_by_exact_name_and_port() {
    let listed = spawn_redirecting_server();
    let other = spawn_redirecting_server();
    for session_cookies in [false, true] {
        let fetcher = listed_fetcher(
            &[format!("http://localhost:{listed}")],
            false,
            session_cookies,
        );
        let ok = fetcher
            .get(&format!(
                "http://localhost:{listed}/go?http://localhost:{listed}/"
            ))
            .await
            .expect("一覧の localhost とその中のリダイレクトは開けるはず");
        assert_eq!(ok.status(), 200);
        let other_port = format!("http://localhost:{other}/");
        assert_disallowed(fetcher.get(&other_port).await, "localhost");
        assert_disallowed(
            fetcher.get_with_max_body(&other_port, 1024).await,
            "localhost",
        );
        // 一覧の localhost から別ポートの localhost へのリダイレクトも、主フレーム・サブリソースとも断る。
        let go_other = format!("http://localhost:{listed}/go?http://localhost:{other}/");
        assert_disallowed(fetcher.get(&go_other).await, "localhost");
        assert_disallowed(
            fetcher.get_with_max_body(&go_other, 1024).await,
            "localhost",
        );
        // サブリソースでの名前解決の結果は OS で違う（解決できない環境がある）ため、主フレームだけを確かめる。
        for host in ["a.localhost", "localhost."] {
            assert_disallowed(fetcher.get(&format!("http://{host}:{listed}/")).await, host);
        }
    }
}

/// `RENDER-3`・`SEC-2`・TASK-134・MS-12: 一覧を指定すると、主フレーム（`get`・`validate_main_frame_url`）は最初の URL と
/// リダイレクト先の両方で一覧の外を公開先も含めて断る。サブリソースとページ内の取得は、一覧の宛先から公開先へ
/// 転送されても今の検査のまま通す。一覧が空なら主フレームも今と同じ。
/// 公開先の代わりに、内側を許す設定で一覧に無いループバックのサーバーを使う。
#[tokio::test]
async fn render_3_main_frame_only_is_limited_to_listed_targets() {
    let listed = spawn_redirecting_server();
    let public = spawn_redirecting_server();
    let public_url = format!("http://127.0.0.1:{public}/");
    let to_public = format!("http://127.0.0.1:{listed}/go?{public_url}");
    for session_cookies in [false, true] {
        let limited = listed_fetcher(
            &[format!("http://127.0.0.1:{listed}")],
            true,
            session_cookies,
        );
        assert_disallowed(limited.get(&public_url).await, "127.0.0.1");
        assert_disallowed(limited.validate_main_frame_url(&public_url), "127.0.0.1");
        assert_disallowed(limited.get(&to_public).await, "127.0.0.1");
        limited
            .validate_url(&public_url)
            .expect("サブリソースの事前検査は公開先を通すはず");
        let sub = limited
            .get_with_max_body(&to_public, 1024)
            .await
            .expect("サブリソースは公開先への転送を今の検査のまま通すはず");
        assert_eq!((sub.status(), sub.body()), (200, &b"ok"[..]));
        let page = limited
            .get_for_page_net(
                &format!("http://127.0.0.1:{listed}/go?/"),
                1024,
                Duration::from_secs(10),
            )
            .await
            .expect("ページ内の取得は同じオリジンへの転送を通すはず");
        assert_eq!(page.status(), 200);

        let unlimited = listed_fetcher(&[], true, session_cookies);
        let page = unlimited
            .get(&to_public)
            .await
            .expect("一覧が空なら主フレームは今と同じに通すはず");
        assert_eq!((page.status(), page.body()), (200, &b"ok"[..]));
    }
}

/// `RENDER-3`・`SEC-2`・TASK-134・MS-12: 一覧を渡した取得器の事前検査（`validate_url`・`validate_main_frame_url`）は、
/// 一覧の宛先を通し、ポート違い・一覧に無い `localhost`・IPv4 の埋め込み表記を断る。10 進で書いた一覧の宛先は
/// URL の正規化で同じ宛先になり通る。
#[test]
fn render_3_listed_fetcher_prechecks_only_listed_targets() {
    let (listed, other) = (3000, 3001);
    let ip_list = listed_fetcher(&[format!("http://127.0.0.1:{listed}")], false, false);
    for url in [
        format!("http://127.0.0.1:{listed}/"),
        format!("http://2130706433:{listed}/"),
    ] {
        ip_list.validate_url(&url).expect(&url);
        ip_list.validate_main_frame_url(&url).expect(&url);
    }
    for (url, address) in [
        (format!("http://127.0.0.1:{other}/"), "127.0.0.1"),
        (format!("http://0x7f000001:{other}/"), "127.0.0.1"),
        (
            format!("http://[::ffff:127.0.0.1]:{listed}/"),
            "::ffff:127.0.0.1",
        ),
    ] {
        assert_disallowed(ip_list.validate_url(&url), address);
        assert_disallowed(ip_list.validate_main_frame_url(&url), address);
    }
    // 名前は事前検査では解決しないため、主フレームの一覧の制限だけが断る。
    let name = format!("http://localhost:{listed}/");
    ip_list
        .validate_url(&name)
        .expect("名前の解決は取得時の検査に任せるはず");
    assert_disallowed(ip_list.validate_main_frame_url(&name), "localhost");

    let name_list = listed_fetcher(&[format!("http://localhost:{listed}")], false, false);
    name_list
        .validate_main_frame_url(&format!("http://LOCALHOST:{listed}/"))
        .expect("一覧の localhost は大文字でも同じ宛先のはず");
    let other_port = format!("http://localhost:{other}/");
    assert_disallowed(name_list.validate_url(&other_port), "localhost");
    assert_disallowed(name_list.validate_main_frame_url(&other_port), "localhost");
}

/// `RENDER-3`・`SEC-2`・TASK-134・MS-12: 一覧を渡した取得器のページ内の取得（`get_for_page_net`）は、一覧の宛先を開き、
/// ポート違いの内側と一覧に無い `localhost` を断る。
#[tokio::test]
async fn render_3_page_net_opens_only_listed_targets() {
    let listed = spawn_redirecting_server();
    let other = spawn_redirecting_server();
    let fetcher = listed_fetcher(&[format!("http://127.0.0.1:{listed}")], false, false);
    let deadline = Duration::from_secs(10);
    let ok = fetcher
        .get_for_page_net(&format!("http://127.0.0.1:{listed}/"), 1024, deadline)
        .await
        .expect("一覧の宛先はページ内の取得でも開けるはず");
    assert_eq!((ok.status(), ok.body()), (200, &b"ok"[..]));
    assert_disallowed(
        fetcher
            .get_for_page_net(&format!("http://127.0.0.1:{other}/"), 1024, deadline)
            .await,
        "127.0.0.1",
    );
    assert_resolved_loopback_disallowed(
        fetcher
            .get_for_page_net(&format!("http://localhost:{listed}/"), 1024, deadline)
            .await,
    );
}

/// `RENDER-3`・`SEC-2`・TASK-134・MS-12: 一覧の宛先から、10 進・16 進・8 進・省略形・IPv4 を埋め込んだ IPv6 で書いた
/// 内側の宛先へのリダイレクトは、主フレーム（Cookie なし・あり）とサブリソースで断る。正規化すると一覧の宛先に
/// なる 10 進表記へのリダイレクトは通す。
#[tokio::test]
async fn render_3_redirect_to_embedded_notation_is_rejected() {
    let listed = spawn_redirecting_server();
    let other = spawn_redirecting_server();
    let go = |to: String| format!("http://127.0.0.1:{listed}/go?{to}");
    for session_cookies in [false, true] {
        let fetcher = listed_fetcher(
            &[format!("http://127.0.0.1:{listed}")],
            false,
            session_cookies,
        );
        let same = go(format!("http://2130706433:{listed}/"));
        let ok = fetcher
            .get(&same)
            .await
            .expect("一覧の宛先の 10 進表記は通すはず");
        assert_eq!((ok.status(), ok.body()), (200, &b"ok"[..]));
        for (to, address) in [
            (format!("http://2130706433:{other}/"), "127.0.0.1"),
            (format!("http://0x7f000001:{other}/"), "127.0.0.1"),
            (format!("http://017700000001:{other}/"), "127.0.0.1"),
            (format!("http://127.1:{other}/"), "127.0.0.1"),
            (
                format!("http://[::ffff:127.0.0.1]:{listed}/"),
                "::ffff:127.0.0.1",
            ),
            (
                format!("http://[::ffff:7f00:1]:{listed}/"),
                "::ffff:127.0.0.1",
            ),
            (
                format!("http://[64:ff9b::7f00:1]:{listed}/"),
                "64:ff9b::7f00:1",
            ),
        ] {
            let url = go(to);
            assert_disallowed(fetcher.get(&url).await, address);
            assert_disallowed(fetcher.get_with_max_body(&url, 1024).await, address);
        }
    }
}

/// `RENDER-3`・`SEC-2`・TASK-134・MS-12: 一覧に書けないクラウドの管理用のアドレスは、一覧の有無によらず取得・事前検査・
/// render へ渡す URL の検査・リダイレクト先で断る（公開の範囲にある `168.63.129.16` を代表に使う）。
#[tokio::test]
async fn render_3_cloud_metadata_is_rejected_without_list() {
    let target = "http://168.63.129.16/";
    let fetcher = Fetcher::new(FetchOptions::new()).expect("Fetcher::new");
    assert_disallowed(fetcher.validate_url(target), "168.63.129.16");
    assert_disallowed(fetcher.get(target).await, "168.63.129.16");
    assert_disallowed(check_network_target_url(target, false), "168.63.129.16");
    let listed = spawn_redirecting_server();
    let fetcher = listed_fetcher(&[format!("http://127.0.0.1:{listed}")], false, false);
    let go = format!("http://127.0.0.1:{listed}/go?{target}");
    assert_disallowed(fetcher.get_with_max_body(&go, 1024).await, "168.63.129.16");
}
