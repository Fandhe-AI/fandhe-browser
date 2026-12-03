//! cookie_jar: 文書の読み込みで使う Cookie の保管（`PROF-7`・`CORE-5` (8)・TASK-116）。
//!
//! メモリ上だけに持つ（プロファイルへの保存は未実装）。呼び出し元は `fetch` だけ。
//!
//! - 発行したオリジン（scheme・host・port）にだけ返す。`Domain` 属性は無視する
//! - Cookie の値は秘密情報。ログ・エラー・`Debug` に出さない。値をログに出す
//!   `CookieStore::store_response_cookies` は使わない（`clippy.toml` で禁止）
//! - 応答は信頼できない外部入力。大きさと件数の上限を、覚える前に検査する

use cookie_store::{Cookie, CookieStore, RawCookie};
use reqwest::Url;
use reqwest::header::{HeaderMap, HeaderValue, SET_COOKIE};

/// `Set-Cookie` 1 行の上限（名前と値 4096 バイト・属性 1024 バイト）。超えた Cookie は覚えない。
const MAX_SET_COOKIE_BYTES: usize = 4096 + 1024;
/// 1 オリジンの Cookie の上限。超えた分は覚えない。
const MAX_COOKIES_PER_ORIGIN: usize = 50;
/// 覚えるオリジンの上限。超えたら、最も長く使っていないオリジンを忘れる。
const MAX_ORIGINS: usize = 200;

/// オリジンごとの Cookie。末尾ほど最近使ったもの。値を出さないため `Debug` は実装しない。
#[derive(Default)]
pub(crate) struct CookieJar {
    stores: Vec<(String, CookieStore)>,
}

impl CookieJar {
    /// `url` からの応答の `Set-Cookie` を覚える。不正・上限超過の Cookie は黙って捨てる。
    pub(crate) fn store(&mut self, headers: &HeaderMap, url: &Url) {
        if !headers.contains_key(SET_COOKIE) {
            return;
        }
        let mut store = self.take(url).unwrap_or_default();
        for value in headers.get_all(SET_COOKIE) {
            insert(&mut store, value, url);
        }
        self.put(url, store);
    }

    /// `url` へ送る `Cookie` ヘッダの値。無ければ `None`。
    ///
    /// `cross_origin` は、別のオリジンを経由したリダイレクトか。真なら `SameSite=Strict` を送らない。
    pub(crate) fn header(&mut self, url: &Url, cross_origin: bool) -> Option<HeaderValue> {
        let store = self.take(url)?;
        let mut cookies = store.matches(url);
        cookies.retain(|c| !(cross_origin && c.same_site().is_some_and(|s| s.is_strict())));
        // パスの長い順（RFC 6265 5.4）。同じ長さは名前順にして決定的にする。
        cookies.sort_by(|a, b| (b.path.len(), a.name()).cmp(&(a.path.len(), b.name())));
        let pairs: Vec<String> = cookies
            .iter()
            .map(|c| format!("{}={}", c.name(), c.value()))
            .collect();
        self.put(url, store);
        if pairs.is_empty() {
            return None;
        }
        let mut value = HeaderValue::from_str(&pairs.join("; ")).ok()?;
        value.set_sensitive(true);
        Some(value)
    }

    fn take(&mut self, url: &Url) -> Option<CookieStore> {
        let origin = url.origin().ascii_serialization();
        let index = self.stores.iter().position(|(key, _)| *key == origin)?;
        Some(self.stores.remove(index).1)
    }

    fn put(&mut self, url: &Url, store: CookieStore) {
        if store.iter_unexpired().next().is_none() {
            return;
        }
        if self.stores.len() >= MAX_ORIGINS {
            self.stores.remove(0);
        }
        self.stores
            .push((url.origin().ascii_serialization(), store));
    }
}

fn insert(store: &mut CookieStore, value: &HeaderValue, url: &Url) {
    if value.len() > MAX_SET_COOKIE_BYTES {
        return;
    }
    let Ok(text) = std::str::from_utf8(value.as_bytes()) else {
        return;
    };
    let Ok(mut raw) = RawCookie::parse(text) else {
        return;
    };
    raw.unset_domain();
    let secure = raw.secure() == Some(true);
    let same_site_none = raw.same_site().is_some_and(|s| s.is_none());
    if (secure && url.scheme() != "https") || (same_site_none && !secure) {
        return;
    }
    let Ok(cookie) = Cookie::try_from_raw_cookie(&raw, url) else {
        return;
    };
    let known = cookie
        .domain
        .as_cow()
        .is_some_and(|host| store.contains(&host, &cookie.path, cookie.name()));
    if !known && store.iter_any().count() >= MAX_COOKIES_PER_ORIGIN {
        // cookie_store は期限切れを残すため、ここで捨てて空きを作る。
        let live = store.iter_unexpired().cloned().map(Ok::<_, ()>);
        let Ok(live) = CookieStore::from_cookies(live, false) else {
            return;
        };
        *store = live;
        if store.iter_any().count() >= MAX_COOKIES_PER_ORIGIN {
            return;
        }
    }
    // 期限切れの Cookie は既存の削除として働き、`Err` は「覚えるものが無い」だけ。
    let _ = store.insert(cookie.into_owned(), url);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(url: &str) -> Url {
        Url::parse(url).expect("valid url")
    }

    fn jar_with(set_cookies: &[&str], from: &str) -> CookieJar {
        let mut jar = CookieJar::default();
        set(&mut jar, set_cookies, from);
        jar
    }

    fn set(jar: &mut CookieJar, set_cookies: &[&str], from: &str) {
        let mut headers = HeaderMap::new();
        for value in set_cookies {
            headers.append(SET_COOKIE, HeaderValue::from_str(value).expect("header"));
        }
        jar.store(&headers, &url(from));
    }

    fn sent(jar: &mut CookieJar, to: &str) -> Option<String> {
        sent_after(jar, to, false)
    }

    fn sent_after(jar: &mut CookieJar, to: &str, cross_origin: bool) -> Option<String> {
        jar.header(&url(to), cross_origin)
            .map(|v| v.to_str().expect("ascii").to_string())
    }

    /// `PROF-7`: 発行したオリジンにだけ返す（`Domain` を指定しても広がらない）。
    #[test]
    fn prof_7_cookie_is_returned_only_to_issuing_origin() {
        for domain in ["", "; Domain=example.com", "; Domain=other.test"] {
            let mut jar = jar_with(&[&format!("sid=a{domain}")], "https://app.example.com/");
            for other in [
                "http://app.example.com/",
                "https://app.example.com:8443/",
                "https://example.com/",
                "https://x.app.example.com/",
                "https://other.test/",
            ] {
                assert_eq!(sent(&mut jar, other), None, "{domain} {other}");
            }
            assert_eq!(
                sent(&mut jar, "https://app.example.com/x").as_deref(),
                Some("sid=a")
            );
        }
        for origin in ["http://127.0.0.1:8080/", "http://[::1]:8080/"] {
            let mut jar = jar_with(&["sid=a"], origin);
            assert_eq!(sent(&mut jar, origin).as_deref(), Some("sid=a"), "{origin}");
        }
    }

    /// `PROF-7`: `Secure` は https の応答からだけ覚える。`SameSite=None` は `Secure` が要る。
    #[test]
    fn prof_7_secure_and_same_site_none_rules() {
        for http in ["http://example.com/", "http://127.0.0.1/"] {
            let mut jar = jar_with(
                &["a=1; Secure", "b=2; SameSite=None", "c=3; HttpOnly"],
                http,
            );
            assert_eq!(sent(&mut jar, http).as_deref(), Some("c=3"), "{http}");
        }
        let https = "https://example.com/";
        let mut jar = jar_with(&["a=1; Secure", "b=2; SameSite=None; Secure"], https);
        assert_eq!(sent(&mut jar, https).as_deref(), Some("a=1; b=2"));
    }

    /// `PROF-7`: `Path` に合う要求にだけ、長い順で返す。
    #[test]
    fn prof_7_path_is_respected() {
        let mut jar = jar_with(&["a=root; Path=/", "b=in; Path=/in"], "https://e.test/");
        let cases = [
            ("/", "a=root"),
            ("/inner", "a=root"),
            ("/in/x", "b=in; a=root"),
        ];
        for (path, expected) in cases {
            let to = format!("https://e.test{path}");
            assert_eq!(sent(&mut jar, &to).as_deref(), Some(expected), "{path}");
        }
    }

    /// `PROF-7`: 別のオリジンを経由したら `SameSite=Strict` は送らない。
    #[test]
    fn prof_7_same_site_strict_is_withheld_after_cross_origin_redirect() {
        let set_cookies = ["a=1; SameSite=Strict", "b=2; SameSite=Lax", "c=3"];
        let mut jar = jar_with(&set_cookies, "https://e.test/");
        let to = "https://e.test/";
        assert_eq!(sent(&mut jar, to).as_deref(), Some("a=1; b=2; c=3"));
        assert_eq!(sent_after(&mut jar, to, true).as_deref(), Some("b=2; c=3"));
    }

    /// `PROF-7`: 期限切れは覚えず、期限切れの `Set-Cookie` は既存を消す。極端な値でも落ちない。
    #[test]
    fn prof_7_expiry_and_deletion() {
        let e = "https://e.test/";
        let past = "Expires=Thu, 01 Jan 1970 00:00:00 GMT";
        for expired in ["Max-Age=0", "Max-Age=-1", past] {
            let mut jar = jar_with(&["sid=a; Max-Age=3600"], e);
            assert_eq!(sent(&mut jar, e).as_deref(), Some("sid=a"));
            set(&mut jar, &[&format!("sid=; {expired}")], e);
            assert_eq!(sent(&mut jar, e), None, "{expired}");
        }
        let mut jar = jar_with(&["sid=a; Max-Age=99999999999999999999"], e);
        assert_eq!(sent(&mut jar, e).as_deref(), Some("sid=a"));
    }

    /// `PROF-7`: 大きさ・件数・オリジンの数に上限がある。
    #[test]
    fn prof_7_limits_are_enforced() {
        let e = "https://e.test/";
        let big = format!("big={}", "x".repeat(MAX_SET_COOKIE_BYTES));
        let mut jar = jar_with(&[&big], e);
        assert_eq!(sent(&mut jar, e), None);

        for i in 0..MAX_COOKIES_PER_ORIGIN + 5 {
            set(&mut jar, &[&format!("c{i}=1")], e);
        }
        let header = sent(&mut jar, e).expect("cookies");
        assert_eq!(header.split("; ").count(), MAX_COOKIES_PER_ORIGIN);
        // 上限でも既存は更新でき、消せば空きができる。
        set(&mut jar, &["c0=; Max-Age=0", "new=1", "c1=2"], e);
        let header = sent(&mut jar, e).expect("cookies");
        assert!(
            header.contains("new=1") && header.contains("c1=2"),
            "{header}"
        );
        assert_eq!(header.split("; ").count(), MAX_COOKIES_PER_ORIGIN);

        for i in 0..MAX_ORIGINS {
            set(&mut jar, &["a=1"], &format!("https://h{i}.test/"));
        }
        assert_eq!(jar.stores.len(), MAX_ORIGINS);
        assert_eq!(sent(&mut jar, e), None);
        assert_eq!(sent(&mut jar, "https://h0.test/").as_deref(), Some("a=1"));
    }

    /// `PROF-7`・`SEC-2`: 送るヘッダの `Debug` に値が出ない。
    #[test]
    fn prof_7_header_debug_does_not_expose_value() {
        let mut jar = jar_with(&["sid=secret-value"], "https://e.test/");
        let header = jar.header(&url("https://e.test/"), false).expect("header");
        assert_eq!(format!("{header:?}"), "Sensitive");
    }
}
