//! 起動時に許す内側の宛先の一覧（`RENDER-3`・`SEC-2`・TASK-134・MS-12。決定記録 `docs/decisions/2026-12-10-local-app-and-mcp-capture.md`）。
//!
//! SSRF の既定の拒否の例外として、起動する人が明示した宛先だけを開くための型。一覧は作った後に変えられない
//! （足す・広げる API を持たない）。空の一覧は従来どおりの拒否と同じ。
//!
//! 実装範囲（`REPAIR-3`）: 型・構築時の拒否・照合だけ。取得の検査点（`fetch`・主フレームの検査・名前解決）には
//! まだつないでいない。取得の口はこの一覧を受け取らず、内側の宛先は従来どおり断る。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use reqwest::Url;

use crate::error::{Error, Result};

/// 一覧の 1 件の宛先の host。名前は `localhost` だけを受ける。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetHost {
    /// 名前解決せずループバック（`127.0.0.1`・`::1`）として扱う名前。守るのは取得の検査点の側（未接続）。
    Localhost,
    Ip(IpAddr),
}

/// 一覧の 1 件（scheme・host・port の組。`RENDER-3`・`SEC-2`・TASK-134・MS-12）。[`AllowedTarget::parse`] でだけ作る。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AllowedTarget {
    https: bool,
    host: TargetHost,
    port: u16,
}

impl AllowedTarget {
    /// `http://localhost:3000`・`http://127.0.0.1:8080`・`https://[::1]:8443` の形を解釈する。
    ///
    /// - 受ける: scheme は `http`・`https`、host は `localhost` か IP のリテラル（IPv6 は `[]` 付き）、明示した 1 つのポート、末尾の `/` は任意
    /// - 断る（[`Error::InvalidInput`]）: ポートの省略・`0`・範囲・ワイルドカード、`localhost` 以外の名前（`*.localhost`・`localhost.` を含む）、
    ///   パス・userinfo・クエリ、未指定アドレス・`0.0.0.0/8`・リンクローカル（`169.254.169.254` を含む）・クラウドの管理用・マルチキャストと予約・IPv4 を埋め込んだ IPv6
    pub fn parse(target: &str) -> Result<Self> {
        let invalid = || Error::InvalidInput {
            message: "allowed target must be http(s)://<localhost|IP literal>:<port>".to_string(),
        };
        let (scheme, rest) = target.split_once("://").ok_or_else(invalid)?;
        let https = match scheme {
            "http" => false,
            "https" => true,
            _ => return Err(invalid()),
        };
        let authority = rest.strip_suffix('/').unwrap_or(rest);
        let (host, port) = authority.rsplit_once(':').ok_or_else(invalid)?;
        // `u16::from_str` は `+3000` を受けるため、数字だけかを先に確かめる。
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        let port: u16 = port.parse().map_err(|_| invalid())?;
        if port == 0 {
            return Err(invalid());
        }
        let host = if host.eq_ignore_ascii_case("localhost") {
            TargetHost::Localhost
        } else if let Some(v6) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
            TargetHost::Ip(IpAddr::V6(v6.parse().map_err(|_| invalid())?))
        } else {
            TargetHost::Ip(IpAddr::V4(host.parse().map_err(|_| invalid())?))
        };
        if let TargetHost::Ip(ip) = host
            && is_unlistable(ip)
        {
            return Err(Error::InvalidInput {
                message: format!("allowed target address is not permitted: {ip}"),
            });
        }
        Ok(Self { https, host, port })
    }
}

/// リンクローカルの外にあるクラウドの管理用のアドレス（各社の公式資料に載るもの）。
///
/// Alibaba Cloud ECS のメタデータ（`100.100.100.200`）と Azure の WireServer（`168.63.129.16`）。
const CLOUD_METADATA_V4: [Ipv4Addr; 2] = [
    Ipv4Addr::new(100, 100, 100, 200),
    Ipv4Addr::new(168, 63, 129, 16),
];

/// IPv6 のクラウドの管理用のアドレス。AWS IMDS（`fd00:ec2::254`）・Google Compute Engine（`fd20:ce::254`）・
/// OCI（`fd00:c1::a9fe:a9fe`）のメタデータ。
const CLOUD_METADATA_V6: [Ipv6Addr; 3] = [
    Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254),
    Ipv6Addr::new(0xfd20, 0x00ce, 0, 0, 0, 0, 0, 0x0254),
    Ipv6Addr::new(0xfd00, 0x00c1, 0, 0, 0, 0, 0xa9fe, 0xa9fe),
];

/// 一覧に書けないアドレス（未指定・リンクローカル・クラウドの管理用・マルチキャスト・IPv4 の埋め込み）。
fn is_unlistable(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_unlistable_v4(v4),
        IpAddr::V6(v6) => {
            v6.is_unspecified()
                || v6.is_unicast_link_local()
                || v6.is_multicast()
                || has_embedded_ipv4(v6)
                || CLOUD_METADATA_V6.contains(&v6)
        }
    }
}

fn is_unlistable_v4(v4: Ipv4Addr) -> bool {
    let first = v4.octets()[0];
    // 0.0.0.0/8・169.254.0.0/16・224.0.0.0/4（マルチキャスト）と 240.0.0.0/4（予約・ブロードキャスト）
    first == 0 || v4.is_link_local() || first >= 224 || CLOUD_METADATA_V4.contains(&v4)
}

/// IPv4 を埋め込む形の IPv6 か（`fetch::is_disallowed_embedded_ipv4` と同じ形の一覧。`::1` は除く）。
fn has_embedded_ipv4(v6: Ipv6Addr) -> bool {
    let [s0, s1, s2, s3, s4, s5, ..] = v6.segments();
    let head_zero = s0 == 0 && s1 == 0 && s2 == 0 && s3 == 0;
    (head_zero && s4 == 0 && (s5 == 0 || s5 == 0xffff) && !v6.is_loopback()) // ::/96・::ffff:0:0/96
        || (head_zero && s4 == 0xffff && s5 == 0) // ::ffff:0:0:0/96
        || (s0 == 0x0064 && s1 == 0xff9b) // NAT64（/96 とローカル用 /48）
        || s0 == 0x2002 // 6to4
        || (s0 == 0x2001 && s1 == 0) // Teredo
}

/// 起動時に許す宛先の一覧（`RENDER-3`・`SEC-2`・TASK-134・MS-12）。既定（[`Default`]）は空。
///
/// - 前提: 起動引数からだけ作る。作った後に足す口は無い
/// - 判定: URL の (scheme, host, port) が一覧の 1 件と一致するときだけ通す。DNS 名（`localhost` を除く）は一覧に書けない
#[derive(Debug, Clone, Default)]
pub struct AllowedTargets(Arc<[AllowedTarget]>);

impl AllowedTargets {
    /// `targets` から一覧を作る（重複は残してよい）。
    pub fn new(targets: impl IntoIterator<Item = AllowedTarget>) -> Self {
        Self(targets.into_iter().collect())
    }

    /// 一覧が空か。
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// `url` が一覧のどれかと (scheme, host, port) で一致するか。
    ///
    /// host は `localhost` ちょうど（`localhost.`・`*.localhost` は一致しない）か、
    /// 正規化後の IP のリテラルの値で比べる（`[::ffff:127.0.0.1]` は `127.0.0.1` と一致しない）。
    // 取得の検査点へつなぐまでは試験だけが呼ぶ。つないだら `expect` が満たされず警告になり、外し忘れない。
    #[cfg_attr(not(test), expect(dead_code, reason = "not wired into fetch yet"))]
    pub(crate) fn permits(&self, url: &Url) -> bool {
        let https = match url.scheme() {
            "http" => false,
            "https" => true,
            _ => return false,
        };
        let Some(port) = url.port_or_known_default() else {
            return false;
        };
        let host = match url.host_str() {
            Some("localhost") => TargetHost::Localhost,
            Some(host) => {
                let trimmed = host.trim_start_matches('[').trim_end_matches(']');
                match trimmed.parse() {
                    Ok(ip) => TargetHost::Ip(ip),
                    Err(_) => return false,
                }
            }
            None => return false,
        };
        self.0
            .iter()
            .any(|t| t.https == https && t.host == host && t.port == port)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn permits(list: &[&str], url: &str) -> bool {
        let targets = AllowedTargets::new(list.iter().map(|t| AllowedTarget::parse(t).unwrap()));
        targets.permits(&Url::parse(url).unwrap())
    }

    /// `RENDER-3`・`SEC-2`: 受ける書き方。
    #[test]
    fn render_3_allowed_target_parses_localhost_and_ip_literals() {
        let target = |https, host, port| AllowedTarget { https, host, port };
        let ip = |s: &str| TargetHost::Ip(s.parse().unwrap());
        for (input, expected) in [
            (
                "http://localhost:3000",
                target(false, TargetHost::Localhost, 3000),
            ),
            (
                "http://LocalHost:03000/",
                target(false, TargetHost::Localhost, 3000),
            ),
            (
                "https://127.0.0.1:8443",
                target(true, ip("127.0.0.1"), 8443),
            ),
            ("http://[::1]:8080", target(false, ip("::1"), 8080)),
            ("http://10.0.0.5:80", target(false, ip("10.0.0.5"), 80)),
            (
                "http://100.100.100.201:80",
                target(false, ip("100.100.100.201"), 80),
            ),
            (
                "http://[fd00:ec2::253]:80",
                target(false, ip("fd00:ec2::253"), 80),
            ),
        ] {
            assert_eq!(AllowedTarget::parse(input).ok(), Some(expected), "{input}");
        }
    }

    /// `RENDER-3`・`SEC-2`: ポートの省略・範囲・ワイルドカード、localhost 以外の名前、入れられない宛先は構築時に断る。
    #[test]
    fn render_3_allowed_target_rejects_unlistable_forms() {
        for target in [
            "http://localhost",
            "http://localhost:",
            "http://localhost:0",
            "http://localhost:+3000",
            "http://localhost:3000-3010",
            "http://localhost:*",
            "http://*:3000",
            "http://a.localhost:3000",
            "http://localhost.:3000",
            "http://example.com:3000",
            "http://user@localhost:3000",
            "http://localhost:3000/app",
            "ftp://localhost:21",
            "localhost:3000",
            "HTTP://localhost:3000",
            " http://localhost:3000",
            "http://localhost:65536",
            "http://localhost:3000?x",
            "http://localhost:3000#x",
            "http://[::1]",
            "http://[::1%25lo0]:80",
            "http://127.1:3000",
            "http://010.0.0.1:80",
            "http://0x7f.0.0.1:80",
            "http://2130706433:80",
            "http://127.0.0.1.:80",
            "http://::1:3000",
            "http://0.0.0.0:3000",
            "http://0.1.2.3:3000",
            "http://[::]:3000",
            "http://169.254.169.254:80",
            "http://169.254.1.1:80",
            "http://[fe80::1]:80",
            "http://224.0.0.1:80",
            "http://255.255.255.255:80",
            "http://[ff02::1]:80",
            "http://[::ffff:127.0.0.1]:80",
            "http://[::127.0.0.1]:80",
            "http://[::ffff:0:7f00:1]:80",
            "http://[64:ff9b::7f00:1]:80",
            "http://[2002:7f00:1::]:80",
            "http://[2001:0:7f00:1::]:80",
            "http://100.100.100.200:80",
            "http://168.63.129.16:80",
            "http://[fd00:ec2::254]:80",
            "http://[FD00:EC2:0::254]:80",
            "http://[fd20:ce::254]:80",
            "http://[fd00:c1::a9fe:a9fe]:80",
        ] {
            assert!(
                matches!(
                    AllowedTarget::parse(target),
                    Err(Error::InvalidInput { .. })
                ),
                "{target}"
            );
        }
    }

    /// `RENDER-3`・`SEC-2`: 一致は (scheme, host, port) の組。名前の表記ゆれ・ポート違い・埋め込み表記は一致しない。
    #[test]
    fn render_3_allowed_targets_match_scheme_host_and_port() {
        let list = [
            "http://localhost:3000",
            "http://127.0.0.1:8080",
            "http://[::1]:9000",
        ];
        assert!(permits(&list, "http://localhost:3000/a?b"));
        assert!(permits(&list, "http://LOCALHOST:3000/"));
        assert!(permits(&list, "http://127.0.0.1:8080/"));
        assert!(permits(&list, "http://2130706433:8080/"));
        assert!(permits(&list, "http://[0:0:0:0:0:0:0:1]:9000/"));
        assert!(!permits(&list, "http://localhost:3001/"));
        assert!(!permits(&list, "https://localhost:3000/"));
        assert!(!permits(&list, "http://127.0.0.1:3000/"));
        assert!(!permits(&list, "http://localhost.:3000/"));
        assert!(!permits(&list, "http://a.localhost:3000/"));
        assert!(!permits(&list, "http://[::ffff:127.0.0.1]:8080/"));
        assert!(!permits(&list, "http://127.0.0.2:8080/"));
        assert!(!permits(&[], "http://localhost:3000/"));
        assert!(permits(&["http://127.0.0.1:80"], "http://127.0.0.1/"));
    }
}
