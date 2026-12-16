//! 起動時に許す宛先の一覧と、読み込みの照合（Servo 非依存の純関数。`RENDER-3`・`SEC-2`・`RENDER-1`・TASK-38・TASK-134・MS-12）。
//!
//! 一覧は本体が起動引数 `--allowed-target <url>` で渡す（`args`）。作った後に足す口は無い。
//! 書ける宛先の検査（管理用のアドレス・名前の禁止など）は本体の core の `AllowedTarget::parse` が済ませ、ここは
//! その正規形（`http://localhost:3000`・`http://127.0.0.1:8080`・`https://[::1]:8443`）だけを受ける。
//! ホストの一覧は読み込みを狭めるだけで、内側のアドレスへ届くかは本体の egress プロキシが決める。
//! 照合の規則は core の `AllowedTargets::permits` と同じ（scheme・host・port の組。host は `localhost` ちょうどか IP の値）。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use url::{Host, Url};

/// 一覧の 1 件の host。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetHost {
    Localhost,
    Ip(IpAddr),
}

/// 一覧の 1 件（scheme・host・port の組）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AllowedTarget {
    https: bool,
    host: TargetHost,
    port: u16,
}

impl AllowedTarget {
    /// 本体の正規形だけを受ける（大文字・末尾の `/`・先頭 0 のポート・IP の別表記は断る）。
    pub(crate) fn parse(value: &str) -> Option<Self> {
        let (https, rest) = if let Some(rest) = value.strip_prefix("https://") {
            (true, rest)
        } else {
            (false, value.strip_prefix("http://")?)
        };
        let (host, port) = rest.rsplit_once(':')?;
        let canonical_port = !port.is_empty()
            && port.len() <= 5
            && port.bytes().all(|b| b.is_ascii_digit())
            && !port.starts_with('0');
        if !canonical_port {
            return None;
        }
        let port: u16 = port.parse().ok()?;
        let host = if host == "localhost" {
            TargetHost::Localhost
        } else if let Some(v6) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
            let ip: Ipv6Addr = v6.parse().ok()?;
            // 圧縮形以外（`0:0:...:1` 等）は正規形でない。
            if ip.to_string() != v6 {
                return None;
            }
            TargetHost::Ip(IpAddr::V6(ip))
        } else {
            // `Ipv4Addr` の解釈は 10 進の 4 つ組だけ（先頭 0・8 進・16 進は断る）。
            TargetHost::Ip(IpAddr::V4(host.parse::<Ipv4Addr>().ok()?))
        };
        Some(Self { https, host, port })
    }
}

/// 起動時に許す宛先の一覧。既定（[`Default`]）は空で、空なら照合は従来どおり（何も狭めない）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AllowedTargets(Vec<AllowedTarget>);

impl AllowedTargets {
    pub(crate) fn new(targets: Vec<AllowedTarget>) -> Self {
        Self(targets)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// 読み込みを一覧で許すか（`RENDER-3`・`SEC-2`・TASK-38・TASK-134・MS-12）。scheme の許可リストは別（`guard::url_allowed`）。
    ///
    /// - 主フレーム（`Destination::Document`。iframe 内のスクリプトによる遷移も含む）: http(s) は一覧の 1 件と
    ///   (scheme, host, port) で一致するときだけ。リダイレクト（`redirect`）は断る。Servo 0.8.0・0.9.0 の検査点に届く URL は
    ///   最初の URL のままで転送先が見えないため（fail-closed）
    ///   一覧のアプリの中の転送（`/` → `/login` など）は転送先の URL を直接開いて使う
    /// - それ以外: (host, port) が一覧のどれかと一致するなら scheme まで一致を求める（egress プロキシの CONNECT は scheme を見ないため）。
    ///   一致しない宛先（公開の外部・DNS 名）は従来どおりで、内側かどうかは egress プロキシが判定する。
    ///   限界: 転送されたサブリソースは転送先が見えず、一覧の (host, port) へ scheme が違ったまま届きうる
    ///   （同じソケットへのプロトコル違いに限る。2 つの限界は #1993）
    /// - 一覧が空・http(s) 以外: 常に許す（従来どおり）
    pub(crate) fn permits_load(&self, url: &Url, main_frame: bool, redirect: bool) -> bool {
        if self.0.is_empty() {
            return true;
        }
        if main_frame && redirect {
            return false;
        }
        let https = match url.scheme() {
            "http" => false,
            "https" => true,
            _ => return true,
        };
        let Some((host, port)) = host_port(url) else {
            return !main_frame;
        };
        let mut listed = self.0.iter().filter(|t| t.host == host && t.port == port);
        match listed.next() {
            None => !main_frame,
            Some(first) => first.https == https || listed.any(|t| t.https == https),
        }
    }
}

/// URL の host が `localhost` ちょうどか IP のリテラルなら、ポート（省略時は scheme の既定）と組で返す。
fn host_port(url: &Url) -> Option<(TargetHost, u16)> {
    let host = match url.host()? {
        Host::Domain("localhost") => TargetHost::Localhost,
        Host::Domain(_) => return None,
        Host::Ipv4(v4) => TargetHost::Ip(IpAddr::V4(v4)),
        Host::Ipv6(v6) => TargetHost::Ip(IpAddr::V6(v6)),
    };
    Some((host, url.port_or_known_default()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(targets: &[&str]) -> AllowedTargets {
        AllowedTargets::new(
            targets
                .iter()
                .map(|t| AllowedTarget::parse(t).unwrap())
                .collect(),
        )
    }

    fn permits(targets: &AllowedTargets, url: &str, main_frame: bool) -> bool {
        targets.permits_load(&Url::parse(url).unwrap(), main_frame, false)
    }

    fn permits_redirect(targets: &AllowedTargets, url: &str, main_frame: bool) -> bool {
        targets.permits_load(&Url::parse(url).unwrap(), main_frame, true)
    }

    /// RENDER-3・SEC-2・TASK-134: 一覧つきでは主フレームのリダイレクトを断る（検査点に届くのは最初の URL で、
    /// 一覧の中のページから公開の URL へ 302 しても転送先が見えないため）。サブリソースのリダイレクトは従来どおり通す。
    #[test]
    fn render_3_main_frame_redirect_is_refused_with_list() {
        let targets = list(&["http://localhost:3000"]);
        assert!(!permits_redirect(&targets, "http://localhost:3000/", true));
        assert!(permits_redirect(
            &targets,
            "http://localhost:3000/x.js",
            false
        ));
        assert!(permits_redirect(
            &targets,
            "https://cdn.example.com/lib.js",
            false
        ));
        let empty = AllowedTargets::default();
        assert!(permits_redirect(&empty, "http://localhost:3000/", true));
        assert!(permits_redirect(&empty, "https://example.com/", true));
    }

    /// RENDER-3・SEC-2・TASK-134: 本体の正規形（core の `AllowedTarget` の `Display`）だけを受ける。
    #[test]
    fn render_3_parses_only_canonical_targets() {
        for ok in [
            "http://localhost:3000",
            "https://127.0.0.1:8443",
            "http://[::1]:9000",
            "http://[fd00:ec2::253]:80",
            "http://10.0.0.5:65535",
        ] {
            assert!(AllowedTarget::parse(ok).is_some(), "{ok}");
        }
        for bad in [
            "",
            "localhost:3000",
            "HTTP://localhost:3000",
            "ftp://localhost:21",
            "http://LocalHost:3000",
            "http://localhost:3000/",
            "http://localhost",
            "http://localhost:",
            "http://localhost:0",
            "http://localhost:03000",
            "http://localhost:+3000",
            "http://localhost:65536",
            "http://example.com:80",
            "http://a.localhost:3000",
            "http://127.1:3000",
            "http://010.0.0.1:80",
            "http://[0:0:0:0:0:0:0:1]:9000",
            "http://::1:9000",
            "http://[::1%25lo0]:80",
            "http://user@localhost:3000",
            " http://localhost:3000",
        ] {
            assert!(AllowedTarget::parse(bad).is_none(), "{bad}");
        }
    }

    /// RENDER-3・SEC-2・TASK-134: 一覧つきでは、主フレーム（ページのスクリプトによる遷移を含む）を
    /// 一覧の中に限る。一覧の中のページから一覧外の公開の URL へ移る読み込みは断る。
    #[test]
    fn render_3_main_frame_is_limited_to_list() {
        let targets = list(&["http://localhost:3000", "https://127.0.0.1:8443"]);
        assert!(permits(&targets, "http://localhost:3000/app?x", true));
        assert!(permits(&targets, "http://LOCALHOST:3000/", true));
        assert!(permits(&targets, "https://127.0.0.1:8443/", true));
        for url in [
            "https://example.com/",
            "http://93.184.216.34/",
            "http://localhost:3001/",
            "https://localhost:3000/",
            "http://127.0.0.1:8443/",
            "http://[::1]:3000/",
            "http://localhost.:3000/",
            "http://a.localhost:3000/",
            "http://[::ffff:127.0.0.1]:8443/",
        ] {
            assert!(!permits(&targets, url, true), "{url}");
        }
        // http(s) 以外は scheme の許可リスト（`guard`）に任せる。
        assert!(permits(&targets, "about:blank", true));
    }

    /// RENDER-3・SEC-2・TASK-134: サブリソースは一覧の内側の宛先なら scheme まで照合し、公開の外部・DNS 名・一覧に無い宛先は従来どおり通す
    /// （内側かどうかは egress プロキシが断る）。
    #[test]
    fn render_3_subresource_checks_scheme_only_for_listed_host_port() {
        let targets = list(&[
            "https://127.0.0.1:8443",
            "http://localhost:3000",
            "http://[::1]:9000",
        ]);
        assert!(!permits(&targets, "http://127.0.0.1:8443/x.js", false));
        assert!(!permits(&targets, "https://localhost:3000/x.js", false));
        assert!(!permits(&targets, "https://[::1]:9000/x.js", false));
        assert!(permits(&targets, "https://127.0.0.1:8443/x.js", false));
        assert!(permits(&targets, "http://localhost:3000/x.js", false));
        assert!(permits(&targets, "http://[0:0::1]:9000/x.js", false));
        for url in [
            "https://cdn.example.com/lib.js",
            "http://93.184.216.34/a.png",
            "http://internal.example/x",
            "http://127.0.0.1:3000/",
            "http://localhost.:3000/",
        ] {
            assert!(permits(&targets, url, false), "{url}");
        }
        assert!(permits(&targets, "data:text/plain,x", false));
    }

    /// RENDER-3・SEC-2: 一覧が空なら主フレームもサブリソースも従来どおり（何も狭めない）。
    #[test]
    fn render_3_empty_list_keeps_current_behavior() {
        let empty = AllowedTargets::default();
        assert!(empty.is_empty());
        for url in [
            "https://example.com/",
            "http://127.0.0.1:8443/",
            "http://localhost:3000/",
        ] {
            assert!(permits(&empty, url, true), "{url}");
            assert!(permits(&empty, url, false), "{url}");
        }
    }
}
