//! egress 用 CONNECT プロキシの結合テスト（RENDER-3・SEC-2・CORE-1・TASK-38・#1434）。
//!
//! 相手は `127.0.0.1:0` の echo サーバーで、外部ネットワークへは出ない。上限値は短縮して
//! 実秒（10 s・300 s）を待たない。テスト内の `unwrap` は外部入力の経路ではないため許す。

#[cfg(windows)]
#[test]
fn render_3_windows_is_unsupported() {
    use fandhe_browser_render::egress_proxy::{
        EgressEndpoint, EgressProxy, EgressProxyConfig, EgressProxyError,
    };
    let r = EgressProxy::start(EgressEndpoint::LoopbackTcp, EgressProxyConfig::default());
    assert!(matches!(r, Err(EgressProxyError::UnsupportedPlatform)));
}

#[cfg(unix)]
mod unix_tests {
    use std::io::{Read, Write};
    use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    use fandhe_browser_render::egress_proxy::{
        BoundEndpoint, EgressAddressPolicy, EgressEndpoint, EgressProxy, EgressProxyConfig,
        EgressProxyError, EgressProxyLimits, EgressResolver, MAX_RESOLVER_THREADS,
    };

    static DIR_SEQ: AtomicUsize = AtomicUsize::new(0);

    /// 0700 の短い名前の一時ディレクトリ（macOS の `sun_path` 上限対策）。
    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let n = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!("efp{}_{n}", std::process::id()));
            std::fs::DirBuilder::new().mode(0o700).create(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 受信した接続数を数える echo サーバー。
    struct Echo {
        addr: SocketAddr,
        accepted: Arc<AtomicUsize>,
    }
    fn echo() -> Echo {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&accepted);
        thread::spawn(move || {
            for s in l.incoming().flatten() {
                count.fetch_add(1, Ordering::SeqCst);
                thread::spawn(move || {
                    let mut s = s;
                    let mut buf = [0u8; 1024];
                    while let Ok(n) = s.read(&mut buf) {
                        if n == 0 || s.write_all(&buf[..n]).is_err() {
                            break;
                        }
                    }
                });
            }
        });
        Echo { addr, accepted }
    }

    trait Rw: Read + Write {}
    impl<T: Read + Write> Rw for T {}

    fn open(ep: &BoundEndpoint) -> Box<dyn Rw> {
        let t = Some(Duration::from_secs(5));
        match ep {
            BoundEndpoint::Unix(p) => {
                let s = UnixStream::connect(p).unwrap();
                s.set_read_timeout(t).unwrap();
                Box::new(s)
            }
            BoundEndpoint::Tcp(a) => {
                let s = TcpStream::connect(a).unwrap();
                s.set_read_timeout(t).unwrap();
                Box::new(s)
            }
        }
    }

    /// 応答ヘッダ（`\r\n\r\n` まで）を読む。EOF・エラーならそこまで。
    fn read_head(c: &mut dyn Rw) -> String {
        let mut out = Vec::new();
        let mut b = [0u8; 1];
        while !out.ends_with(b"\r\n\r\n") {
            match c.read(&mut b) {
                Ok(1) => out.push(b[0]),
                _ => break,
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    fn connect_req(host: &str, port: u16) -> String {
        format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n\r\n")
    }

    fn allow_private() -> EgressProxyConfig {
        EgressProxyConfig::default().with_allow_private_network_access(true)
    }

    fn roundtrip(c: &mut dyn Rw) {
        c.write_all(b"nonce-1234").unwrap();
        let mut got = [0u8; 10];
        c.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"nonce-1234");
    }

    fn assert_eof(c: &mut dyn Rw) {
        let mut b = [0u8; 1];
        assert!(matches!(c.read(&mut b), Ok(0) | Err(_)));
    }

    /// RENDER-3: UDS で CONNECT → 200 → 往復できる。
    #[test]
    fn render_3_uds_roundtrip() {
        let dir = TempDir::new();
        let e = echo();
        let p = EgressProxy::start(EgressEndpoint::UnixSocketIn(dir.0.clone()), allow_private())
            .unwrap();
        let mut c = open(p.endpoint());
        c.write_all(connect_req("127.0.0.1", e.addr.port()).as_bytes())
            .unwrap();
        assert!(read_head(&mut *c).starts_with("HTTP/1.1 200 "));
        roundtrip(&mut *c);
        assert_eq!(p.stats().allowed, 1);
    }

    /// RENDER-3: loopback TCP でも往復でき、待ち受けは 127.0.0.1。
    #[test]
    fn render_3_tcp_roundtrip() {
        let e = echo();
        let p = EgressProxy::start(EgressEndpoint::LoopbackTcp, allow_private()).unwrap();
        match p.endpoint() {
            BoundEndpoint::Tcp(a) => assert_eq!(a.ip(), IpAddr::from([127, 0, 0, 1])),
            other => panic!("unexpected endpoint {other:?}"),
        }
        let mut c = open(p.endpoint());
        c.write_all(connect_req("127.0.0.1", e.addr.port()).as_bytes())
            .unwrap();
        assert!(read_head(&mut *c).starts_with("HTTP/1.1 200 "));
        roundtrip(&mut *c);
    }

    /// CORE-1・RENDER-3: 既定では内部アドレス宛て（IP リテラル・名前）が 403 で、上流へ届かない。
    #[test]
    fn core_1_default_denies_loopback_literal_and_name() {
        let e = echo();
        let p =
            EgressProxy::start(EgressEndpoint::LoopbackTcp, EgressProxyConfig::default()).unwrap();
        for host in ["127.0.0.1", "localhost"] {
            let mut c = open(p.endpoint());
            c.write_all(connect_req(host, e.addr.port()).as_bytes())
                .unwrap();
            assert!(read_head(&mut *c).starts_with("HTTP/1.1 403 "), "{host}");
        }
        assert_eq!(e.accepted.load(Ordering::SeqCst), 0);
        assert_eq!(p.stats().denied_address, 2);
        assert_eq!(p.stats().allowed, 0);
    }

    struct FnPolicy(fn(IpAddr) -> bool);
    impl EgressAddressPolicy for FnPolicy {
        fn is_allowed(&self, ip: IpAddr) -> bool {
            (self.0)(ip)
        }
    }

    struct FixedResolver {
        addrs: Vec<SocketAddr>,
        calls: Arc<AtomicUsize>,
    }
    impl EgressResolver for FixedResolver {
        fn resolve(&self, _host: &str, _port: u16) -> std::io::Result<Vec<SocketAddr>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.addrs.clone())
        }
    }

    /// CORE-1・SEC-2: 解決結果に許可と拒否が混在すれば 403（全 IP を検査）。解決は 1 回だけ。
    #[test]
    fn core_1_mixed_resolution_is_denied_and_resolved_once() {
        let e = echo();
        let calls = Arc::new(AtomicUsize::new(0));
        let cfg = EgressProxyConfig::default()
            .with_address_policy(Arc::new(FnPolicy(|ip| ip.is_loopback())))
            .with_resolver(Arc::new(FixedResolver {
                addrs: vec![
                    e.addr,
                    SocketAddr::new("192.0.2.1".parse().unwrap(), e.addr.port()),
                ],
                calls: Arc::clone(&calls),
            }));
        let p = EgressProxy::start(EgressEndpoint::LoopbackTcp, cfg).unwrap();
        let mut c = open(p.endpoint());
        c.write_all(connect_req("mixed.test", e.addr.port()).as_bytes())
            .unwrap();
        assert!(read_head(&mut *c).starts_with("HTTP/1.1 403 "));
        assert_eq!(e.accepted.load(Ordering::SeqCst), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// RENDER-3: 注入ポリシーが許可すれば名前経路でも 200 で往復でき、名前は引き直さない。
    #[test]
    fn render_3_resolved_address_is_used_without_reresolving() {
        let e = echo();
        let calls = Arc::new(AtomicUsize::new(0));
        let cfg = EgressProxyConfig::default()
            .with_address_policy(Arc::new(FnPolicy(|ip| ip.is_loopback())))
            .with_resolver(Arc::new(FixedResolver {
                addrs: vec![e.addr],
                calls: Arc::clone(&calls),
            }));
        let p = EgressProxy::start(EgressEndpoint::LoopbackTcp, cfg).unwrap();
        let mut c = open(p.endpoint());
        c.write_all(connect_req("named.test", e.addr.port()).as_bytes())
            .unwrap();
        assert!(read_head(&mut *c).starts_with("HTTP/1.1 200 "));
        roundtrip(&mut *c);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// RENDER-3: GET は 405。
    #[test]
    fn render_3_non_connect_is_405() {
        let p = EgressProxy::start(EgressEndpoint::LoopbackTcp, allow_private()).unwrap();
        let mut c = open(p.endpoint());
        c.write_all(b"GET http://127.0.0.1/ HTTP/1.1\r\n\r\n")
            .unwrap();
        assert!(read_head(&mut *c).starts_with("HTTP/1.1 405 "));
        assert_eq!(p.stats().method_not_allowed, 1);
    }

    /// SEC-2: 要求行への LF 混入は 400 で閉じる。
    #[test]
    fn sec_2_bare_lf_is_400() {
        let p = EgressProxy::start(EgressEndpoint::LoopbackTcp, allow_private()).unwrap();
        let mut c = open(p.endpoint());
        c.write_all(b"CONNECT 127.0.0.1:1 HTTP/1.1\nHost: x\r\n\r\n")
            .unwrap();
        assert!(read_head(&mut *c).starts_with("HTTP/1.1 400 "));
        assert_eq!(p.stats().bad_request, 1);
    }

    /// RENDER-3: ヘッダ 8 KiB 超は閉じる。
    #[test]
    fn render_3_oversized_header_is_closed() {
        let p = EgressProxy::start(EgressEndpoint::LoopbackTcp, allow_private()).unwrap();
        let mut c = open(p.endpoint());
        let mut req = b"CONNECT 127.0.0.1:1 HTTP/1.1\r\nX: ".to_vec();
        req.extend(std::iter::repeat_n(b'a', 9000));
        // 閉じられた後の書き込み失敗は想定内。
        let _ = c.write_all(&req);
        assert!(read_head(&mut *c).starts_with("HTTP/1.1 431 "));
        assert_eq!(p.stats().header_too_large, 1);
    }

    fn short_limits() -> EgressProxyLimits {
        EgressProxyLimits {
            header_deadline: Duration::from_millis(200),
            idle_timeout: Duration::from_millis(300),
            ..Default::default()
        }
    }

    /// RENDER-3: ヘッダ受信の期限超過で閉じる。
    #[test]
    fn render_3_header_deadline_closes() {
        let cfg = EgressProxyConfig::default()
            .with_allow_private_network_access(true)
            .with_limits(short_limits());
        let p = EgressProxy::start(EgressEndpoint::LoopbackTcp, cfg).unwrap();
        let mut c = open(p.endpoint());
        c.write_all(b"CONNECT 127.0.0.1:1 HTT").unwrap();
        assert!(read_head(&mut *c).starts_with("HTTP/1.1 408 "));
        assert_eq!(p.stats().header_deadline, 1);
    }

    /// RENDER-3: 同時接続数の上限を超えた接続は 503 で拒否され、空けば再び受け付ける。
    #[test]
    fn render_3_connection_cap_rejects_then_recovers() {
        let e = echo();
        let cfg = EgressProxyConfig::default()
            .with_allow_private_network_access(true)
            .with_limits(EgressProxyLimits {
                max_connections: 2,
                ..Default::default()
            });
        let p = EgressProxy::start(EgressEndpoint::LoopbackTcp, cfg).unwrap();
        let mut a = open(p.endpoint());
        let b = open(p.endpoint());
        a.write_all(b"CONNECT 127.0.0.1:1 HTTP/1.1\r\n").unwrap();
        // 2 本が枠を取るまで待つ（accept は順序どおりに処理される）。
        let mut b = b;
        b.write_all(b"CONNECT 127.0.0.1:1 HTTP/1.1\r\n").unwrap();
        thread::sleep(Duration::from_millis(200));
        let mut third = open(p.endpoint());
        assert!(read_head(&mut *third).starts_with("HTTP/1.1 503 "));
        assert_eq!(p.stats().over_capacity, 1);
        drop(a);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut c = open(p.endpoint());
            c.write_all(connect_req("127.0.0.1", e.addr.port()).as_bytes())
                .unwrap();
            if read_head(&mut *c).starts_with("HTTP/1.1 200 ") {
                break;
            }
            assert!(Instant::now() < deadline, "slot was not released");
            thread::sleep(Duration::from_millis(50));
        }
        drop(b);
    }

    /// RENDER-3: 無通信のトンネルはアイドル timeout で閉じ、通信中は閉じない。
    #[test]
    fn render_3_idle_tunnel_closes_but_active_one_stays() {
        let e = echo();
        let cfg = EgressProxyConfig::default()
            .with_allow_private_network_access(true)
            .with_limits(short_limits());
        let p = EgressProxy::start(EgressEndpoint::LoopbackTcp, cfg).unwrap();
        let mut c = open(p.endpoint());
        c.write_all(connect_req("127.0.0.1", e.addr.port()).as_bytes())
            .unwrap();
        assert!(read_head(&mut *c).starts_with("HTTP/1.1 200 "));
        // アイドル上限（300 ms）より短い間隔で通信し続ける間は閉じない。
        for _ in 0..8 {
            thread::sleep(Duration::from_millis(100));
            roundtrip(&mut *c);
        }
        assert_eq!(p.stats().idle_timeout, 0);
        assert_eof(&mut *c);
        assert_eq!(p.stats().idle_timeout, 1);
    }

    /// 応答しない名前解決。
    struct HangResolver;
    impl EgressResolver for HangResolver {
        fn resolve(&self, _host: &str, _port: u16) -> std::io::Result<Vec<SocketAddr>> {
            thread::sleep(Duration::from_secs(30));
            Ok(Vec::new())
        }
    }

    /// RENDER-3: 応答しない名前解決は connect_timeout で 502 になり、接続枠が解放される。
    #[test]
    fn render_3_hanging_resolution_times_out_and_frees_slot() {
        let cfg = EgressProxyConfig::default()
            .with_resolver(Arc::new(HangResolver))
            .with_limits(EgressProxyLimits {
                connect_timeout: Duration::from_millis(200),
                max_connections: 1,
                ..Default::default()
            });
        let p = EgressProxy::start(EgressEndpoint::LoopbackTcp, cfg).unwrap();
        for i in 1..=2 {
            let started = Instant::now();
            let mut c = open(p.endpoint());
            c.write_all(connect_req("hang.example", 443).as_bytes())
                .unwrap();
            assert!(read_head(&mut *c).starts_with("HTTP/1.1 502 "));
            assert!(started.elapsed() < Duration::from_secs(3));
            assert_eq!(p.stats().resolve_failed, i);
            assert_eq!(p.stats().over_capacity, 0);
        }
    }

    /// RENDER-3: 名前解決の待機中でも停止（Drop）で中断される。
    #[test]
    fn render_3_shutdown_interrupts_hanging_resolution() {
        let cfg = EgressProxyConfig::default().with_resolver(Arc::new(HangResolver));
        let p = EgressProxy::start(EgressEndpoint::LoopbackTcp, cfg).unwrap();
        let mut c = open(p.endpoint());
        c.write_all(connect_req("hang.example", 443).as_bytes())
            .unwrap();
        thread::sleep(Duration::from_millis(300));
        let started = Instant::now();
        p.shutdown();
        assert!(read_head(&mut *c).starts_with("HTTP/1.1 503 "));
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    /// accept しない待ち受けの backlog を埋め、以後の接続が終わらない口を作る（外の網に依らない）。
    ///
    /// accept キューが満杯の待ち受けへの SYN は、Linux（`tcp_abort_on_overflow` 既定 0）も
    /// macOS（XNU）も応答せず捨てるため、相手の connect は SYN の再送を続けて期限まで終わらない。
    /// 満杯になったことは、短い期限の接続が成功せず期限切れになることで確かめる。返す接続を
    /// 保持している間だけ満杯が続く。
    fn pending_connect_listener() -> (TcpListener, Vec<TcpStream>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let mut held = Vec::new();
        // std の backlog は 128（somaxconn で頭打ち）。上限は満杯にならない環境で止めるため。
        for _ in 0..1024 {
            match TcpStream::connect_timeout(&addr, Duration::from_millis(500)) {
                Ok(s) => held.push(s),
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => return (l, held),
                Err(e) => panic!("unexpected connect error while filling backlog: {e}"),
            }
        }
        panic!("backlog never filled after {} connections", held.len());
    }

    /// 呼ばれたことを知らせて全 IP を許す判定。プロキシは判定の直後に接続スレッドを起こし、
    /// 停止フラグを見る接続待ちへ入る（その間に停止フラグを見る箇所は無い）。
    struct NotifyPolicy(mpsc::Sender<()>);
    impl EgressAddressPolicy for NotifyPolicy {
        fn is_allowed(&self, _ip: IpAddr) -> bool {
            let _ = self.0.send(());
            true
        }
    }

    /// RENDER-3: 終わらない上流への接続待機中でも停止（Drop 相当）で短時間に中断される。
    /// 宛先判定を通った後に停止し、503 で connect_timeout（10 s）を待たず 3 s 未満で終わる。
    #[test]
    fn render_3_shutdown_interrupts_pending_upstream_connect() {
        let (l, _held) = pending_connect_listener();
        let (tx, rx) = mpsc::channel();
        let cfg = EgressProxyConfig::default().with_address_policy(Arc::new(NotifyPolicy(tx)));
        let p = EgressProxy::start(EgressEndpoint::LoopbackTcp, cfg).unwrap();
        let mut c = open(p.endpoint());
        let port = l.local_addr().unwrap().port();
        c.write_all(connect_req("127.0.0.1", port).as_bytes())
            .unwrap();
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let started = Instant::now();
        p.shutdown();
        let head = read_head(&mut *c);
        assert!(head.starts_with("HTTP/1.1 503 "), "unexpected head: {head}");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    /// RENDER-3: 相手が読まず反対方向が EOF 済みでも、停止でトンネルが短時間で閉じる。
    #[test]
    fn render_3_shutdown_closes_tunnel_blocked_on_write() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        // 受け付けて書き込み側だけ閉じ、以後一切読まない上流。
        let sink = thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            s.shutdown(std::net::Shutdown::Write).unwrap();
            thread::sleep(Duration::from_secs(8));
        });
        let p = EgressProxy::start(EgressEndpoint::LoopbackTcp, allow_private()).unwrap();
        let BoundEndpoint::Tcp(ep) = p.endpoint().clone() else {
            panic!("expected tcp endpoint");
        };
        let mut c = TcpStream::connect(ep).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        c.write_all(connect_req("127.0.0.1", addr.port()).as_bytes())
            .unwrap();
        assert!(read_head(&mut c).starts_with("HTTP/1.1 200 "));
        c.set_write_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let chunk = vec![0u8; 64 * 1024];
        let fill_until = Instant::now() + Duration::from_secs(5);
        loop {
            match c.write(&chunk) {
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(e) => panic!("unexpected: {e}"),
                Ok(_) => assert!(Instant::now() < fill_until, "buffers never filled"),
            }
        }
        let started = Instant::now();
        p.shutdown();
        let close_until = Instant::now() + Duration::from_secs(3);
        loop {
            if c.write(&chunk).is_err_and(|e| {
                !matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                )
            }) {
                break;
            }
            assert!(Instant::now() < close_until, "tunnel stayed open");
        }
        assert!(started.elapsed() < Duration::from_secs(3));
        drop(c);
        drop(sink);
    }

    /// RENDER-3: Drop でソケットファイルが消え、待ち受けが閉じる。ソケットは 0600。
    #[test]
    fn render_3_drop_removes_socket_and_closes_listener() {
        let dir = TempDir::new();
        let p = EgressProxy::start(EgressEndpoint::UnixSocketIn(dir.0.clone()), allow_private())
            .unwrap();
        let BoundEndpoint::Unix(path) = p.endpoint().clone() else {
            panic!("expected unix endpoint");
        };
        let meta = std::fs::symlink_metadata(&path).unwrap();
        assert!(meta.file_type().is_socket());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        drop(p);
        assert!(std::fs::symlink_metadata(&path).is_err());

        let p = EgressProxy::start(EgressEndpoint::LoopbackTcp, allow_private()).unwrap();
        let BoundEndpoint::Tcp(addr) = p.endpoint().clone() else {
            panic!("expected tcp endpoint");
        };
        p.shutdown();
        assert!(TcpStream::connect(addr).is_err());
    }

    /// SEC-2: ソケット用ディレクトリの検証（0755・既存ファイル・長すぎるパス・相対パス）。
    #[test]
    fn sec_2_socket_dir_is_validated() {
        let dir = TempDir::new();
        std::fs::set_permissions(&dir.0, std::fs::Permissions::from_mode(0o755)).unwrap();
        let r = EgressProxy::start(EgressEndpoint::UnixSocketIn(dir.0.clone()), allow_private());
        assert!(matches!(r, Err(EgressProxyError::InvalidSocketDir)));

        std::fs::set_permissions(&dir.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(dir.0.join("egress-proxy.sock"), b"x").unwrap();
        let r = EgressProxy::start(EgressEndpoint::UnixSocketIn(dir.0.clone()), allow_private());
        assert!(matches!(r, Err(EgressProxyError::AlreadyExists)));
        // 既存ファイルは消されない。
        assert!(dir.0.join("egress-proxy.sock").exists());

        let long = dir.0.join("d".repeat(150));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&long)
            .unwrap();
        let r = EgressProxy::start(EgressEndpoint::UnixSocketIn(long), allow_private());
        assert!(matches!(r, Err(EgressProxyError::SocketPathTooLong)));

        let r = EgressProxy::start(
            EgressEndpoint::UnixSocketIn(PathBuf::from("relative")),
            allow_private(),
        );
        assert!(matches!(r, Err(EgressProxyError::InvalidSocketDir)));
    }

    /// RENDER-3: 0 の上限は `InvalidConfig`。
    #[test]
    fn render_3_zero_limits_are_invalid() {
        let cfg = EgressProxyConfig::default().with_limits(EgressProxyLimits {
            max_connections: 0,
            ..Default::default()
        });
        let r = EgressProxy::start(EgressEndpoint::LoopbackTcp, cfg);
        assert!(matches!(r, Err(EgressProxyError::InvalidConfig)));
    }

    /// RENDER-3（#1444）: アイドルのトンネルも接続枠を握り、アイドル timeout で閉じるまで返らない。
    #[test]
    fn render_3_idle_tunnels_hold_cap_until_idle_timeout() {
        let e = echo();
        let cfg = EgressProxyConfig::default()
            .with_allow_private_network_access(true)
            .with_limits(EgressProxyLimits {
                max_connections: 1,
                idle_timeout: Duration::from_millis(300),
                ..Default::default()
            });
        let p = EgressProxy::start(EgressEndpoint::LoopbackTcp, cfg).unwrap();
        let mut first = open(p.endpoint());
        first
            .write_all(connect_req("127.0.0.1", e.addr.port()).as_bytes())
            .unwrap();
        assert!(read_head(&mut *first).starts_with("HTTP/1.1 200 "));
        // 通信しないトンネルが枠を握っている間、次の接続は 503。
        let mut second = open(p.endpoint());
        assert!(read_head(&mut *second).starts_with("HTTP/1.1 503 "));
        assert_eq!(p.stats().over_capacity, 1);
        let deadline = Instant::now() + Duration::from_secs(5);
        while p.stats().idle_timeout < 1 {
            assert!(Instant::now() < deadline, "idle timeout did not fire");
            thread::sleep(Duration::from_millis(20));
        }
        // 枠の返却はハンドラの終了後。空くまで待ってから 3 本目が通ることを確かめる。
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut third = open(p.endpoint());
            third
                .write_all(connect_req("127.0.0.1", e.addr.port()).as_bytes())
                .unwrap();
            if read_head(&mut *third).starts_with("HTTP/1.1 200 ") {
                break;
            }
            assert!(Instant::now() < deadline, "slot was not released");
            thread::sleep(Duration::from_millis(20));
        }
        drop(first);
    }

    /// 解除されるまでブロックし、呼び出し回数を数えるリゾルバ。
    struct GateResolver {
        calls: Arc<AtomicUsize>,
        open: Arc<(Mutex<bool>, Condvar)>,
    }
    impl EgressResolver for GateResolver {
        fn resolve(&self, _host: &str, _port: u16) -> std::io::Result<Vec<SocketAddr>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let (lock, cv) = &*self.open;
            let mut released = lock.lock().unwrap();
            while !*released {
                released = cv.wait(released).unwrap();
            }
            Ok(Vec::new())
        }
    }

    /// RENDER-3（#1444）: 解決スレッドの残存数が上限に達したら、解決せずに 502 を即返す。
    /// 解除されて枠が戻れば、再び解決が呼ばれる。
    #[test]
    fn render_3_resolver_thread_cap_returns_502_without_resolving() {
        let calls = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let cfg = EgressProxyConfig::default()
            .with_resolver(Arc::new(GateResolver {
                calls: Arc::clone(&calls),
                open: Arc::clone(&gate),
            }))
            .with_limits(EgressProxyLimits {
                connect_timeout: Duration::from_secs(1),
                ..Default::default()
            });
        let p = EgressProxy::start(EgressEndpoint::LoopbackTcp, cfg).unwrap();
        let ep = p.endpoint().clone();
        let clients: Vec<_> = (0..MAX_RESOLVER_THREADS)
            .map(|_| {
                let ep = ep.clone();
                thread::spawn(move || {
                    let mut c = open(&ep);
                    c.write_all(connect_req("gate.example", 443).as_bytes())
                        .unwrap();
                    read_head(&mut *c)
                })
            })
            .collect();
        let deadline = Instant::now() + Duration::from_secs(10);
        while calls.load(Ordering::SeqCst) < MAX_RESOLVER_THREADS {
            assert!(Instant::now() < deadline, "resolvers did not start");
            thread::sleep(Duration::from_millis(5));
        }
        // 上限到達後の 1 本: 解決は呼ばれず、connect_timeout を待たずに 502。
        let started = Instant::now();
        let mut over = open(&ep);
        over.write_all(connect_req("gate.example", 443).as_bytes())
            .unwrap();
        assert!(read_head(&mut *over).starts_with("HTTP/1.1 502 "));
        assert!(started.elapsed() < Duration::from_millis(800));
        assert_eq!(calls.load(Ordering::SeqCst), MAX_RESOLVER_THREADS);
        for c in clients {
            assert!(c.join().unwrap().starts_with("HTTP/1.1 502 "));
        }
        // 解除すると、切り離されていたスレッドが戻って枠が返り、解決が再び呼ばれる。
        {
            let (lock, cv) = &*gate;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while calls.load(Ordering::SeqCst) == MAX_RESOLVER_THREADS {
            assert!(Instant::now() < deadline, "resolver slot was not released");
            let mut c = open(&ep);
            c.write_all(connect_req("gate.example", 443).as_bytes())
                .unwrap();
            assert!(read_head(&mut *c).starts_with("HTTP/1.1 502 "));
        }
    }

    fn listed(targets: &[String]) -> EgressProxyConfig {
        use fandhe_browser_core::{AllowedTarget, AllowedTargets};
        let list = targets.iter().map(|t| AllowedTarget::parse(t).unwrap());
        EgressProxyConfig::default().with_allowed_targets(AllowedTargets::new(list))
    }

    fn status(p: &EgressProxy, host: &str, port: u16) -> (String, Box<dyn Rw>) {
        let mut c = open(p.endpoint());
        c.write_all(connect_req(host, port).as_bytes()).unwrap();
        (read_head(&mut *c), c)
    }

    /// RENDER-3・SEC-2・TASK-134: 一覧の IP の宛先だけ内側でも届き、同じ IP の一覧外のポートは 403。
    #[test]
    fn render_3_listed_ip_reaches_and_unlisted_port_is_denied() {
        let e = echo();
        let other = echo();
        let port = e.addr.port();
        let p = EgressProxy::start(
            EgressEndpoint::LoopbackTcp,
            listed(&[format!("http://127.0.0.1:{port}")]),
        )
        .unwrap();
        let (head, mut c) = status(&p, "127.0.0.1", port);
        assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
        roundtrip(&mut *c);
        let (head, _) = status(&p, "127.0.0.1", other.addr.port());
        assert!(head.starts_with("HTTP/1.1 403 "), "{head}");
        assert_eq!(other.accepted.load(Ordering::SeqCst), 0);
    }

    /// RENDER-3・SEC-2・TASK-134: 一覧に無い名前は、一覧の IP・ポートへ解決されても 403。
    #[test]
    fn sec_2_unlisted_name_resolving_to_listed_ip_is_denied() {
        let e = echo();
        let port = e.addr.port();
        let calls = Arc::new(AtomicUsize::new(0));
        let cfg =
            listed(&[format!("http://127.0.0.1:{port}")]).with_resolver(Arc::new(FixedResolver {
                addrs: vec![e.addr],
                calls: Arc::clone(&calls),
            }));
        let p = EgressProxy::start(EgressEndpoint::LoopbackTcp, cfg).unwrap();
        let (head, _) = status(&p, "rebind.test", port);
        assert!(head.starts_with("HTTP/1.1 403 "), "{head}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(e.accepted.load(Ordering::SeqCst), 0);
    }

    /// RENDER-3・TASK-134: `localhost` は解決器（OS の hosts）を呼ばず 127.0.0.1・::1 に固定。
    /// 一覧にあれば届き、一覧外のポートは 403。
    #[test]
    fn render_3_localhost_is_fixed_without_resolver() {
        let e = echo();
        let other = echo();
        let port = e.addr.port();
        let calls = Arc::new(AtomicUsize::new(0));
        let cfg =
            listed(&[format!("http://localhost:{port}")]).with_resolver(Arc::new(FixedResolver {
                addrs: vec![SocketAddr::new("192.0.2.1".parse().unwrap(), port)],
                calls: Arc::clone(&calls),
            }));
        let p = EgressProxy::start(EgressEndpoint::LoopbackTcp, cfg).unwrap();
        let (head, mut c) = status(&p, "LocalHost", port);
        assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
        roundtrip(&mut *c);
        let (head, _) = status(&p, "localhost", other.addr.port());
        assert!(head.starts_with("HTTP/1.1 403 "), "{head}");
        // 一覧は IP の `127.0.0.1` と `localhost` を混ぜない。
        let (head, _) = status(&p, "127.0.0.1", port);
        assert!(head.starts_with("HTTP/1.1 403 "), "{head}");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(e.accepted.load(Ordering::SeqCst), 1);
        assert_eq!(other.accepted.load(Ordering::SeqCst), 0);
    }

    /// RENDER-3: 一覧が空でも `localhost` は解決器を呼ばず固定（内部アドレスを許す設定で届く）。
    #[test]
    fn render_3_localhost_is_fixed_with_empty_list() {
        let e = echo();
        let calls = Arc::new(AtomicUsize::new(0));
        let cfg = allow_private().with_resolver(Arc::new(FixedResolver {
            addrs: vec![SocketAddr::new("192.0.2.1".parse().unwrap(), 9)],
            calls: Arc::clone(&calls),
        }));
        let p = EgressProxy::start(EgressEndpoint::LoopbackTcp, cfg).unwrap();
        let (head, mut c) = status(&p, "localhost", e.addr.port());
        assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
        roundtrip(&mut *c);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    /// `RENDER-3`・`SEC-2`・TASK-134・MS-12: 一覧が無く内側を断る既定でも `localhost` は解決器を呼ばず固定し、
    /// 解決器が公開側を返す設定でも 403（決定記録 `docs/decisions/2026-12-11-localhost-fixed-loopback.md`）。
    /// 公開側は注入ポリシーでループバック以外を許可して模す。
    #[test]
    fn render_3_localhost_is_fixed_and_denied_without_list() {
        let calls = Arc::new(AtomicUsize::new(0));
        let cfg = EgressProxyConfig::default()
            .with_address_policy(Arc::new(FnPolicy(|ip| !ip.is_loopback())))
            .with_resolver(Arc::new(FixedResolver {
                addrs: vec![SocketAddr::new("192.0.2.1".parse().unwrap(), 9)],
                calls: Arc::clone(&calls),
            }));
        let p = EgressProxy::start(EgressEndpoint::LoopbackTcp, cfg).unwrap();
        let (head, _) = status(&p, "localhost", 9);
        assert!(head.starts_with("HTTP/1.1 403 "), "{head}");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    /// RENDER-3・TASK-134: 一覧があっても、一覧外の名前で公開側へ解決される宛先（サブリソース）は今のまま通る。
    /// 公開側は注入ポリシーで loopback を許可して模す。
    #[test]
    fn render_3_list_keeps_public_subresources() {
        let e = echo();
        let calls = Arc::new(AtomicUsize::new(0));
        let cfg = listed(&["http://localhost:1".to_owned()])
            .with_address_policy(Arc::new(FnPolicy(|ip| ip.is_loopback())))
            .with_resolver(Arc::new(FixedResolver {
                addrs: vec![e.addr],
                calls: Arc::clone(&calls),
            }));
        let p = EgressProxy::start(EgressEndpoint::LoopbackTcp, cfg).unwrap();
        let (head, mut c) = status(&p, "cdn.test", e.addr.port());
        assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
        roundtrip(&mut *c);
    }
}
