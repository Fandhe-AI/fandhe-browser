//! 操作モードのメソッド（`dom_snapshot`・`act`・`wait`・`page_cookies`）のクライアント側型（RENDER-10・RENDER-11・
//! TASK-123。設計 `docs/design/servo-host-design.md` §14）。
//!
//! 親モジュール [`crate::protocol`] と同じ方針で、要求は検証付きコンストラクタでだけ作り、応答は
//! untrusted としてスキーマ相当の検証を fail-closed で行う。契約の正本はスキーマと
//! `tests/fixtures/protocol/interactive/` の fixture。
//!
//! 本体側の検査（要素数 200,000・深さ 512・番号の一意性。§14.3）は HTML をパースする側
//! （TASK-124・TASK-125）が行う。ここでは長さ・URL の scheme・数の範囲など、応答の形だけを見る。
//! `act` の値（`fill` の `text` 等）は `Debug` に出さない（入力値をログ・エラーに出さない。AISNAP 共通条件）。

use std::fmt;

use serde_json::{Map, Value, json};

use super::{MAX_REQUEST_ID, MAX_URL_BYTES, ProtocolError, bad, str_field, uint_field};

/// `dom_snapshot` の HTML の上限（UTF-8 のバイト。8 MiB。`RENDER-11`）。
pub const MAX_DOM_SNAPSHOT_HTML_BYTES: usize = 8_388_608;
/// `page.session`・`snapshot` の上限（文字列の長さ）。
pub const MAX_SESSION_BYTES: usize = 64;
/// `act` の `node` の最大値（要素数の上限 200,000 未満）。
pub const MAX_NODE: u32 = 199_999;
/// 照合値の `tag` の上限。
pub const MAX_EXPECT_TAG_BYTES: usize = 64;
/// 照合値の `id`・`name`・`type` の上限（超える属性は送らない。§14.4）。
pub const MAX_EXPECT_ATTR_BYTES: usize = 256;
/// `fill` の `text` の上限。
pub const MAX_FILL_TEXT_BYTES: usize = 8192;
/// `select` の `values` の件数の上限。
pub const MAX_SELECT_VALUES: usize = 32;
/// `select` の値 1 件の上限。
pub const MAX_SELECT_VALUE_BYTES: usize = 512;
/// `press` の `key` の上限。
pub const MAX_KEY_BYTES: usize = 32;
/// `wait` の `timeout_ms` の上限（`AISNAP-18`）。
pub const MAX_WAIT_TIMEOUT_MS: u32 = 60_000;
/// `page_cookies` の件数の上限（`PROF-7`・TASK-139）。
pub const MAX_PAGE_COOKIES: usize = 50;
/// `page_cookies` の 1 件の上限。
pub const MAX_PAGE_COOKIE_BYTES: usize = 8192;

const MAX_COUNT: u64 = MAX_REQUEST_ID;

/// ページ識別子（ホストの起動ごとに変わる `session` と文書番号 `doc_seq`。§14.2）。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PageInfo {
    session: String,
    doc_seq: u64,
}

impl PageInfo {
    /// 作る（`session` は 1〜64 バイト、`doc_seq` は 2^53-1 以下）。
    pub fn new(session: &str, doc_seq: u64) -> Result<Self, ProtocolError> {
        if session.is_empty() || session.len() > MAX_SESSION_BYTES {
            return Err(ProtocolError::InvalidParams(
                "page session length out of range",
            ));
        }
        if doc_seq > MAX_REQUEST_ID {
            return Err(ProtocolError::InvalidParams("page doc_seq out of range"));
        }
        Ok(Self {
            session: session.to_owned(),
            doc_seq,
        })
    }

    /// ホストの起動ごとに変わる値。
    pub fn session(&self) -> &str {
        &self.session
    }

    /// 文書番号。
    pub fn doc_seq(&self) -> u64 {
        self.doc_seq
    }

    pub(super) fn to_json(&self) -> Value {
        json!({ "session": self.session, "doc_seq": self.doc_seq })
    }

    pub(super) fn from_json(v: &Value) -> Result<Self, ProtocolError> {
        let obj = v.as_object().ok_or(bad("page is not an object"))?;
        let session = str_field(obj, "session", MAX_SESSION_BYTES, "invalid page session")?;
        if session.is_empty() {
            return Err(bad("invalid page session"));
        }
        let doc_seq = uint_field(obj, "doc_seq", "invalid page doc_seq")?;
        if doc_seq > MAX_REQUEST_ID {
            return Err(bad("invalid page doc_seq"));
        }
        Ok(Self {
            session: session.to_owned(),
            doc_seq,
        })
    }
}

/// `dom_snapshot` の結果（§14.3）。HTML は番号（`data-fandhe-n`）つきで、外して対応表にするのは本体。
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DomSnapshotResult {
    page: PageInfo,
    url: String,
    html: String,
    element_count: u64,
    snapshot: String,
    iframes: u64,
    shadow_roots: u64,
    redacted: u64,
    sensitive: Option<SensitiveNodes>,
}

/// `dom_snapshot` の `sensitive`（§14.3・`AISNAP-17`・#1631）。`sensitive` の `fill` をした要素の番号をホストが返す。
///
/// 番号との対応はページの JS の中の直列化の結果（自己申告）で決まるため、伏せる欄を広げる側にだけ使う。
/// `nodes` の数が `remembered` に届かない（要素が消えた・遷移した・ホストの上限を超えた・`fill` が失敗した）ときは、
/// 要素ごとに絞らず全部伏せる前提で扱う。`remembered` が 0 のときも絞る根拠にしない（本体の印とホストの記憶がずれうる）。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SensitiveNodes {
    remembered: u64,
    nodes: Vec<u64>,
}

impl SensitiveNodes {
    /// ホストが覚えるよう求められた別々の要素の数（`load` の後から数える）。
    pub fn remembered(&self) -> u64 {
        self.remembered
    }
    /// この取得で見つかった、覚えた要素の番号（狭義の昇順・`element_count` 未満・数は `remembered` 以下に検証済み）。
    pub fn nodes(&self) -> &[u64] {
        &self.nodes
    }
}

impl fmt::Debug for DomSnapshotResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // URL・HTML はページの内容（入力値を含みうる）なので、長さだけを出す。
        f.debug_struct("DomSnapshotResult")
            .field("page", &self.page)
            .field("url_len", &self.url.len())
            .field("html_len", &self.html.len())
            .field("element_count", &self.element_count)
            .field("snapshot", &self.snapshot)
            .finish_non_exhaustive()
    }
}

impl DomSnapshotResult {
    /// 取得した時点のページ識別子。保存済みの値と違えば文書が変わっている。
    pub fn page(&self) -> &PageInfo {
        &self.page
    }
    /// 現在の URL（http / https・2048 バイト以下に検証済み）。
    pub fn url(&self) -> &str {
        &self.url
    }
    /// 番号つきの HTML（8 MiB 以下に検証済み）。
    pub fn html(&self) -> &str {
        &self.html
    }
    /// ホストが番号を振った要素の数。
    pub fn element_count(&self) -> u64 {
        self.element_count
    }
    /// この取得の識別子（`act` に付ける）。
    pub fn snapshot(&self) -> &str {
        &self.snapshot
    }
    /// 中身を含めなかった iframe の数。
    pub fn iframes(&self) -> u64 {
        self.iframes
    }
    /// 中身を含めなかった shadow root の数。
    pub fn shadow_roots(&self) -> u64 {
        self.shadow_roots
    }
    /// 値を伏せた要素の数（キーが無ければ 0）。
    pub fn redacted(&self) -> u64 {
        self.redacted
    }
    /// `sensitive` の `fill` をした要素の番号。キーが無い（古いホスト）ときは `None`（要素ごとに絞らない）。
    pub fn sensitive(&self) -> Option<&SensitiveNodes> {
        self.sensitive.as_ref()
    }
}

/// 照合値（§14.4）。`tag` は必須、`id`・`name`・`type` は送ったものだけをホストが照合する。
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ActExpect {
    tag: String,
    id: Option<String>,
    name: Option<String>,
    kind: Option<String>,
}

impl fmt::Debug for ActExpect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ActExpect")
            .field("tag", &self.tag)
            .finish_non_exhaustive()
    }
}

impl ActExpect {
    /// `tag`（小文字のローカル名）だけの照合値。
    pub fn new(tag: &str) -> Result<Self, ProtocolError> {
        if tag.is_empty() || tag.len() > MAX_EXPECT_TAG_BYTES {
            return Err(ProtocolError::InvalidParams(
                "expect tag length out of range",
            ));
        }
        Ok(Self {
            tag: tag.to_owned(),
            id: None,
            name: None,
            kind: None,
        })
    }

    /// `id` 属性も照合する。256 バイトを超える値は照合に使わない（呼び出し側が送らない。§14.4）。
    pub fn with_id(mut self, v: &str) -> Result<Self, ProtocolError> {
        self.id = Some(attr(v)?);
        Ok(self)
    }
    /// `name` 属性も照合する。
    pub fn with_name(mut self, v: &str) -> Result<Self, ProtocolError> {
        self.name = Some(attr(v)?);
        Ok(self)
    }
    /// `type` 属性も照合する。
    pub fn with_type(mut self, v: &str) -> Result<Self, ProtocolError> {
        self.kind = Some(attr(v)?);
        Ok(self)
    }

    fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("tag".into(), json!(self.tag));
        for (k, v) in [("id", &self.id), ("name", &self.name), ("type", &self.kind)] {
            if let Some(v) = v {
                m.insert(k.into(), json!(v));
            }
        }
        Value::Object(m)
    }
}

fn attr(v: &str) -> Result<String, ProtocolError> {
    if v.len() > MAX_EXPECT_ATTR_BYTES {
        return Err(ProtocolError::InvalidParams("expect attribute too long"));
    }
    Ok(v.to_owned())
}

/// `act` の操作（`RENDER-10`）。値は `Debug` に出さない。
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Action {
    /// クリック。
    Click,
    /// 文字の入力。`sensitive` は本体が伏せる対象に加えるための印。
    Fill {
        /// 入力する文字列（8192 バイト以下）。
        text: String,
        /// 伏せる対象として扱うか。
        sensitive: bool,
    },
    /// `select` の選択（`option` の `value`）。
    Select {
        /// 選ぶ値（1〜32 件・各 512 バイト以下）。
        values: Vec<String>,
    },
    /// キーの押下（キー名か 1 文字。一覧はホストが検査する）。
    Press {
        /// キー（1〜32 バイト）。
        key: String,
    },
}

impl fmt::Debug for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Click => "Click",
            Self::Fill { .. } => "Fill",
            Self::Select { .. } => "Select",
            Self::Press { .. } => "Press",
        })
    }
}

impl Action {
    /// `fill`（長さを検証する）。
    pub fn fill(text: &str, sensitive: bool) -> Result<Self, ProtocolError> {
        if text.len() > MAX_FILL_TEXT_BYTES {
            return Err(ProtocolError::InvalidParams("fill text too long"));
        }
        Ok(Self::Fill {
            text: text.to_owned(),
            sensitive,
        })
    }

    /// `select`（件数と長さを検証する）。
    pub fn select(values: &[&str]) -> Result<Self, ProtocolError> {
        if values.is_empty() || values.len() > MAX_SELECT_VALUES {
            return Err(ProtocolError::InvalidParams(
                "select values count out of range",
            ));
        }
        if values.iter().any(|v| v.len() > MAX_SELECT_VALUE_BYTES) {
            return Err(ProtocolError::InvalidParams("select value too long"));
        }
        Ok(Self::Select {
            values: values.iter().map(|v| (*v).to_owned()).collect(),
        })
    }

    /// `press`（長さを検証する）。
    pub fn press(key: &str) -> Result<Self, ProtocolError> {
        if key.is_empty() || key.len() > MAX_KEY_BYTES {
            return Err(ProtocolError::InvalidParams(
                "press key length out of range",
            ));
        }
        Ok(Self::Press {
            key: key.to_owned(),
        })
    }

    /// 上限を検査する（variant を直接組んだ値も、送信前にここで拒否する）。
    fn validate(&self) -> Result<(), ProtocolError> {
        match self {
            Self::Click => Ok(()),
            Self::Fill { text, .. } if text.len() > MAX_FILL_TEXT_BYTES => {
                Err(ProtocolError::InvalidParams("fill text too long"))
            }
            Self::Select { values }
                if values.is_empty()
                    || values.len() > MAX_SELECT_VALUES
                    || values.iter().any(|v| v.len() > MAX_SELECT_VALUE_BYTES) =>
            {
                Err(ProtocolError::InvalidParams("select values out of range"))
            }
            Self::Press { key } if key.is_empty() || key.len() > MAX_KEY_BYTES => Err(
                ProtocolError::InvalidParams("press key length out of range"),
            ),
            _ => Ok(()),
        }
    }

    fn to_json(&self) -> Value {
        match self {
            Self::Click => json!({ "kind": "click" }),
            Self::Fill { text, sensitive } => {
                json!({ "kind": "fill", "text": text, "sensitive": sensitive })
            }
            Self::Select { values } => json!({ "kind": "select", "values": values }),
            Self::Press { key } => json!({ "kind": "press", "key": key }),
        }
    }
}

/// `act` のパラメータ（§14.4）。セレクタは持たない（本体が写しの上で解決し番号で送る。確定条件 8）。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ActParams {
    page: PageInfo,
    snapshot: String,
    node: u32,
    expect: ActExpect,
    action: Action,
}

impl ActParams {
    /// 作る。`snapshot` は `dom_snapshot` の結果の値、`node` は番号（199,999 以下）。
    pub fn new(
        page: PageInfo,
        snapshot: &str,
        node: u32,
        expect: ActExpect,
        action: Action,
    ) -> Result<Self, ProtocolError> {
        if snapshot.is_empty() || snapshot.len() > MAX_SESSION_BYTES {
            return Err(ProtocolError::InvalidParams("snapshot length out of range"));
        }
        if node > MAX_NODE {
            return Err(ProtocolError::InvalidParams("node out of range"));
        }
        action.validate()?;
        Ok(Self {
            page,
            snapshot: snapshot.to_owned(),
            node,
            expect,
            action,
        })
    }

    /// 操作するページ（現在の値と完全に一致しなければホストは `stale` を返す）。
    pub fn page(&self) -> &PageInfo {
        &self.page
    }

    /// 操作。
    pub fn action(&self) -> &Action {
        &self.action
    }

    pub(super) fn to_json(&self) -> Value {
        json!({
            "page": self.page.to_json(),
            "snapshot": self.snapshot,
            "node": self.node,
            "expect": self.expect.to_json(),
            "action": self.action.to_json(),
        })
    }
}

/// `act` の結果。遷移先の URL は返らない（クエリを応答に出さないため。§14.4）。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ActResult {
    page: PageInfo,
    navigated: bool,
}

impl ActResult {
    /// 操作の後のページ識別子。
    pub fn page(&self) -> &PageInfo {
        &self.page
    }
    /// 文書番号が変わったか。
    pub fn navigated(&self) -> bool {
        self.navigated
    }
}

/// `wait` の条件（`AISNAP-18`・TASK-129・MS-11。設計 §14.5）。
///
/// スタブ: いまは `load_complete` だけ（ホストはまだ `wait` を capabilities に載せない。#1653）。セレクタ・テキストの
/// 条件（`AISNAP-18`（TASK-129・MS-11）の残り）はホストのページの JS では評価せず、本体が伏せた写しに対して判定する形で後続に足す
/// （TASK-130（MS-11）の指摘 S-8・#1652）。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum WaitCondition {
    /// 読み込みの完了。
    LoadComplete,
}

impl WaitCondition {
    fn to_json(&self) -> Value {
        match self {
            Self::LoadComplete => json!({ "kind": "load_complete" }),
        }
    }
}

/// `wait` のパラメータ（§14.5）。`timeout_ms` は必須で 1〜60,000。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct WaitParams {
    page: PageInfo,
    condition: WaitCondition,
    timeout_ms: u32,
}

impl WaitParams {
    /// 作る（上限時間を検証する）。
    pub fn new(
        page: PageInfo,
        condition: WaitCondition,
        timeout_ms: u32,
    ) -> Result<Self, ProtocolError> {
        if timeout_ms == 0 || timeout_ms > MAX_WAIT_TIMEOUT_MS {
            return Err(ProtocolError::InvalidParams("wait timeout_ms out of range"));
        }
        Ok(Self {
            page,
            condition,
            timeout_ms,
        })
    }

    /// 待つページ（文書番号は下限）。
    pub fn page(&self) -> &PageInfo {
        &self.page
    }

    /// 上限時間（ミリ秒）。
    pub fn timeout_ms(&self) -> u32 {
        self.timeout_ms
    }

    pub(super) fn to_json(&self) -> Value {
        json!({
            "page": self.page.to_json(),
            "condition": self.condition.to_json(),
            "timeout_ms": self.timeout_ms,
        })
    }
}

/// `wait` の結果（条件が成立した時点のページ識別子）。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct WaitResult {
    page: PageInfo,
}

impl WaitResult {
    /// 条件が成立した時点のページ識別子。
    pub fn page(&self) -> &PageInfo {
        &self.page
    }
}

fn count_field(obj: &Map<String, Value>, key: &str) -> Result<u64, ProtocolError> {
    uint_field(obj, key, "invalid count").and_then(|n| {
        if n <= MAX_COUNT {
            Ok(n)
        } else {
            Err(bad("invalid count"))
        }
    })
}

/// `page_cookies` の結果（`PROF-7`・TASK-139）。`cookies` は `Set-Cookie` の値の形で、ホストの並びのまま渡す。
///
/// 使う側の前提:
/// - 期限は `Expires` で読む（`Max-Age` は設定した時点の秒数のまま）
/// - `Domain` は host-only の Cookie にも付くため信じない
/// - 同じ名前が複数あれば先のものが優先
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PageCookiesResult {
    page: PageInfo,
    url: String,
    cookies: Vec<String>,
}

impl fmt::Debug for PageCookiesResult {
    /// Cookie の値と URL を出さない（OWASP A02）。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PageCookiesResult")
            .field("page", &self.page)
            .field("url_len", &self.url.len())
            .field("cookies_len", &self.cookies.len())
            .finish()
    }
}

impl PageCookiesResult {
    /// 取得した時点のページ識別子。
    pub fn page(&self) -> &PageInfo {
        &self.page
    }
    /// Cookie を読んだページの URL（http / https・2048 バイト以下に検証済み）。
    pub fn url(&self) -> &str {
        &self.url
    }
    /// Cookie（50 件・1 件 8192 バイト以下に検証済み。中身の構文は見ていない）。
    pub fn cookies(&self) -> &[String] {
        &self.cookies
    }
}

/// `page_cookies` の結果を検証する。上限を超えた応答は切り詰めず、応答ごと断る。
pub(super) fn parse_page_cookies(
    obj: &Map<String, Value>,
) -> Result<PageCookiesResult, ProtocolError> {
    let page = PageInfo::from_json(obj.get("page").ok_or(bad("page missing"))?)?;
    let url = http_url_field(obj)?.to_owned();
    let cookies = obj
        .get("cookies")
        .and_then(Value::as_array)
        .filter(|a| a.len() <= MAX_PAGE_COOKIES)
        .ok_or(bad("invalid cookies"))?
        .iter()
        .map(|c| match c.as_str() {
            Some(s) if !s.is_empty() && s.len() <= MAX_PAGE_COOKIE_BYTES => Ok(s.to_owned()),
            _ => Err(bad("invalid cookies")),
        })
        .collect::<Result<_, _>>()?;
    Ok(PageCookiesResult { page, url, cookies })
}

/// 現在の URL。長さと scheme（http / https）を見る（確定条件 4）。
fn http_url_field(obj: &Map<String, Value>) -> Result<&str, ProtocolError> {
    let url = str_field(obj, "url", MAX_URL_BYTES, "invalid url")?;
    let lower: String = url.chars().take(8).collect::<String>().to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err(bad("url scheme must be http or https"));
    }
    Ok(url)
}

/// `dom_snapshot` の結果を検証する。
pub(super) fn parse_dom_snapshot(
    obj: &Map<String, Value>,
) -> Result<DomSnapshotResult, ProtocolError> {
    let page = PageInfo::from_json(obj.get("page").ok_or(bad("page missing"))?)?;
    let url = http_url_field(obj)?;
    let html = str_field(obj, "html", MAX_DOM_SNAPSHOT_HTML_BYTES, "invalid html")?;
    let snapshot = str_field(obj, "snapshot", MAX_SESSION_BYTES, "invalid snapshot")?;
    if snapshot.is_empty() {
        return Err(bad("invalid snapshot"));
    }
    let excluded = obj
        .get("excluded")
        .and_then(Value::as_object)
        .ok_or(bad("excluded missing"))?;
    let redacted = if obj.contains_key("redacted") {
        count_field(obj, "redacted")?
    } else {
        0
    };
    let element_count = count_field(obj, "element_count")?;
    let sensitive = match obj.get("sensitive") {
        None => None,
        Some(v) => Some(parse_sensitive(v, element_count)?),
    };
    Ok(DomSnapshotResult {
        page,
        url: url.to_owned(),
        html: html.to_owned(),
        element_count,
        snapshot: snapshot.to_owned(),
        iframes: count_field(excluded, "iframes")?,
        shadow_roots: count_field(excluded, "shadow_roots")?,
        redacted,
        sensitive,
    })
}

/// `sensitive` を検証する。番号は狭義の昇順で `element_count` 未満、数は `remembered` 以下に限る（外れたら応答ごと拒否）。
fn parse_sensitive(v: &Value, element_count: u64) -> Result<SensitiveNodes, ProtocolError> {
    let obj = v.as_object().ok_or(bad("invalid sensitive"))?;
    let remembered = count_field(obj, "remembered")?;
    let arr = obj
        .get("nodes")
        .and_then(Value::as_array)
        .ok_or(bad("invalid sensitive"))?;
    let len = arr.len() as u64;
    if len > remembered || len > element_count {
        return Err(bad("invalid sensitive"));
    }
    let mut nodes = Vec::with_capacity(arr.len());
    for n in arr {
        let n = n.as_u64().ok_or(bad("invalid sensitive"))?;
        if n >= element_count || nodes.last().is_some_and(|&prev| n <= prev) {
            return Err(bad("invalid sensitive"));
        }
        nodes.push(n);
    }
    Ok(SensitiveNodes { remembered, nodes })
}

pub(super) fn parse_act(obj: &Map<String, Value>) -> Result<ActResult, ProtocolError> {
    let page = PageInfo::from_json(obj.get("page").ok_or(bad("page missing"))?)?;
    let navigated = obj
        .get("navigated")
        .and_then(Value::as_bool)
        .ok_or(bad("invalid navigated"))?;
    Ok(ActResult { page, navigated })
}

pub(super) fn parse_wait(obj: &Map<String, Value>) -> Result<WaitResult, ProtocolError> {
    let page = PageInfo::from_json(obj.get("page").ok_or(bad("page missing"))?)?;
    Ok(WaitResult { page })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page() -> PageInfo {
        PageInfo::new("0123456789abcdef0123456789abcdef", 3).unwrap()
    }

    /// RENDER-10: 要求の上限（照合値・fill・select・press・node・snapshot）を送信前に検査する。
    #[test]
    fn render10_act_params_boundaries() {
        assert!(Action::fill(&"a".repeat(MAX_FILL_TEXT_BYTES), false).is_ok());
        assert!(Action::fill(&"a".repeat(MAX_FILL_TEXT_BYTES + 1), false).is_err());
        assert!(Action::select(&[]).is_err());
        assert!(Action::select(&["x"; MAX_SELECT_VALUES]).is_ok());
        assert!(Action::select(&["x"; MAX_SELECT_VALUES + 1]).is_err());
        assert!(Action::select(&[&"v".repeat(MAX_SELECT_VALUE_BYTES + 1)]).is_err());
        assert!(Action::press("").is_err());
        assert!(Action::press(&"k".repeat(MAX_KEY_BYTES + 1)).is_err());
        assert!(ActExpect::new("").is_err());
        assert!(
            ActExpect::new("button")
                .unwrap()
                .with_id(&"i".repeat(MAX_EXPECT_ATTR_BYTES + 1))
                .is_err()
        );
        let e = ActExpect::new("button").unwrap();
        assert!(ActParams::new(page(), "s1", MAX_NODE, e.clone(), Action::Click).is_ok());
        assert!(ActParams::new(page(), "s1", MAX_NODE + 1, e.clone(), Action::Click).is_err());
        assert!(ActParams::new(page(), "", 0, e, Action::Click).is_err());
        // variant を直接組んでも ActParams::new が拒否する。
        for bad in [
            Action::Fill {
                text: "a".repeat(MAX_FILL_TEXT_BYTES + 1),
                sensitive: false,
            },
            Action::Select { values: vec![] },
            Action::Press { key: String::new() },
        ] {
            assert!(ActParams::new(page(), "s1", 0, ActExpect::new("a").unwrap(), bad).is_err());
        }
        assert!(PageInfo::new("", 0).is_err());
        assert!(PageInfo::new("s", MAX_REQUEST_ID + 1).is_err());
    }

    /// AISNAP-18・TASK-129・MS-11: wait の上限時間。
    #[test]
    fn aisnap18_wait_params_boundaries() {
        let ok = WaitCondition::LoadComplete;
        assert!(WaitParams::new(page(), ok.clone(), 1).is_ok());
        assert!(WaitParams::new(page(), ok.clone(), MAX_WAIT_TIMEOUT_MS).is_ok());
        assert!(WaitParams::new(page(), ok.clone(), 0).is_err());
        assert!(WaitParams::new(page(), ok, MAX_WAIT_TIMEOUT_MS + 1).is_err());
    }

    /// 入力値（fill の text・select の値・照合値の属性）を Debug に出さない。
    #[test]
    fn debug_does_not_leak_input_values() {
        let p = ActParams::new(
            page(),
            "s1",
            1,
            ActExpect::new("input")
                .unwrap()
                .with_name("secret-name")
                .unwrap(),
            Action::fill("secret-text", true).unwrap(),
        )
        .unwrap();
        let s = format!("{p:?}");
        assert!(
            !s.contains("secret-text") && !s.contains("secret-name"),
            "{s}"
        );
        assert!(!format!("{:?}", Action::select(&["secret-v"]).unwrap()).contains("secret-v"));
    }

    /// RENDER-11: url の scheme・HTML の上限・必須の excluded を検査する。
    #[test]
    fn render11_dom_snapshot_result_validation() {
        let base = json!({
            "page": {"session": "s", "doc_seq": 1},
            "url": "https://example.com/",
            "html": "<html data-fandhe-n=\"0\"></html>",
            "element_count": 1,
            "snapshot": "s1",
            "excluded": {"iframes": 0, "shadow_roots": 0}
        });
        let parse = |v: &Value| parse_dom_snapshot(v.as_object().unwrap());
        let r = parse(&base).unwrap();
        assert_eq!(
            (r.element_count(), r.redacted(), r.snapshot()),
            (1, 0, "s1")
        );
        assert!(!format!("{r:?}").contains("example.com"));
        for (k, v) in [
            ("url", json!("about:blank")),
            ("url", json!("data:text/html,x")),
            ("html", json!("a".repeat(MAX_DOM_SNAPSHOT_HTML_BYTES + 1))),
            ("snapshot", json!("")),
            ("element_count", json!(-1)),
            ("excluded", json!({"iframes": 0})),
        ] {
            let mut b = base.clone();
            b[k] = v;
            assert!(parse(&b).is_err(), "{k}");
        }
    }

    /// `PROF-7`・TASK-139: `page_cookies` は順も中身もそのまま渡し、上限を超えた応答は断る。値は `Debug`・エラーに出さない。
    #[test]
    fn prof7_page_cookies_result_validation() {
        let parse = |url: &str, cookies: Value| {
            let v = json!({"page": page().to_json(), "url": url, "cookies": cookies});
            parse_page_cookies(v.as_object().unwrap())
        };
        let url = "https://example.com/mark-url";
        let sent = ["k=mark-1; Max-Age=60; Domain=example.com", "k=mark-2"];
        let r = parse(url, json!(sent)).unwrap();
        assert_eq!((r.page(), r.url()), (&page(), url));
        assert_eq!(r.cookies(), sent);
        assert!(!format!("{r:?}").contains("mark-"), "{r:?}");
        assert_eq!(parse(url, json!([])).unwrap().cookies().len(), 0);

        let max = "m".repeat(MAX_PAGE_COOKIE_BYTES);
        let r = parse(url, json!(vec![&max; MAX_PAGE_COOKIES])).unwrap();
        assert_eq!(r.cookies().len(), 50);
        for (url, cookies) in [
            (url, json!(vec!["mark-v"; MAX_PAGE_COOKIES + 1])),
            (url, json!([format!("mark-{max}")])),
            (url, json!(["k=mark-v", ""])),
            (url, json!(["k=mark-v", 1])),
            (url, json!("k=mark-v")),
            (url, Value::Null),
            ("file:///mark-url", json!(["k=mark-v"])),
        ] {
            let e = parse(url, cookies).unwrap_err();
            assert!(!format!("{e:?} {e}").contains("mark-"), "{e:?}");
        }
        let no_page = json!({"url": url, "cookies": []});
        assert!(parse_page_cookies(no_page.as_object().unwrap()).is_err());
    }

    /// AISNAP-17・#1631: `sensitive` は無ければ `None`（古いホスト）。番号は昇順・`element_count` 未満・数は `remembered` 以下。
    #[test]
    fn aisnap17_dom_snapshot_sensitive_validation() {
        let base = json!({
            "page": {"session": "s", "doc_seq": 1},
            "url": "https://example.com/",
            "html": "<html data-fandhe-n=\"0\"></html>",
            "element_count": 4,
            "snapshot": "s1",
            "excluded": {"iframes": 0, "shadow_roots": 0}
        });
        let parse = |v: &Value| parse_dom_snapshot(v.as_object().unwrap());
        assert_eq!(parse(&base).unwrap().sensitive(), None);
        let with = |s: Value| {
            let mut b = base.clone();
            b["sensitive"] = s;
            parse(&b)
        };
        let r = with(json!({"remembered": 2, "nodes": [1, 3]})).unwrap();
        let s = r.sensitive().unwrap();
        assert_eq!((s.remembered(), s.nodes()), (2, &[1, 3][..]));
        // 覚えた要素が見つからない取得も受け取る（数の比べは使う側が行う）。
        let r = with(json!({"remembered": 2, "nodes": [3]})).unwrap();
        assert_eq!(r.sensitive().unwrap().nodes(), &[3]);
        let r = with(json!({"remembered": 0, "nodes": []})).unwrap();
        assert_eq!(r.sensitive().unwrap().nodes(), &[] as &[u64]);
        for bad_v in [
            json!(null),
            json!([1]),
            json!({"nodes": []}),
            json!({"remembered": 1}),
            json!({"remembered": -1, "nodes": []}),
            json!({"remembered": 1, "nodes": [4]}),
            json!({"remembered": 2, "nodes": [2, 2]}),
            json!({"remembered": 2, "nodes": [3, 1]}),
            json!({"remembered": 1, "nodes": [0, 1]}),
            json!({"remembered": 1, "nodes": ["0"]}),
            json!({"remembered": 1, "nodes": [-1]}),
        ] {
            assert!(with(bad_v.clone()).is_err(), "{bad_v}");
        }
    }
}
