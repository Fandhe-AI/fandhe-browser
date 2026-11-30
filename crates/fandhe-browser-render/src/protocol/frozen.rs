//! 写しをスクリプトなしで描く撮影（`load_frozen`・`inspect_dom`）のクライアント側型（TASK-135・`CDP-8`・#1625。
//! 設計 `docs/design/cdp-screenshot-frozen-render.md`）。
//!
//! 親モジュール [`crate::protocol`] と同じ方針で、要求は検証付きコンストラクタでだけ作り、応答は untrusted として
//! スキーマ相当の検証を fail-closed で行う。契約の正本はスキーマと `tests/fixtures/protocol/frozen/` の fixture。
//! 要素の並びの中身（伏せる対象の欄・木 A との比較）は見ない（core の撮影の口の検査。#1625 の PR 4）。
//! `html` と属性の値は `Debug` に出さない（ページの内容をログへ出さない）。

use std::fmt;

use fandhe_browser_core::base64;
use serde_json::{Map, Value};

use super::{
    MAX_DOM_SNAPSHOT_HTML_BYTES, MAX_REQUEST_ID, ProtocolError, bad, uint_field, validate_url,
};

/// `load_frozen` の HTML の上限（復号後の UTF-8 のバイト。8 MiB。`RENDER-11` の `dom_snapshot` と同じ）。
pub const MAX_LOAD_FROZEN_HTML_BYTES: usize = MAX_DOM_SNAPSHOT_HTML_BYTES;
/// `inspect_dom` の要素数の上限（ホストの上限と同じ）。
pub const MAX_INSPECT_DOM_ELEMENTS: usize = 200_000;

/// `load_frozen` のパラメータ。URL は `load` と同じ規則で検証し、HTML は送る前に base64 にする。
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LoadFrozenParams {
    pub(super) url: String,
    pub(super) html_base64: String,
    html_bytes: usize,
}

impl LoadFrozenParams {
    /// URL（`http` / `https`・userinfo 禁止・2048 バイト以下）と HTML（8 MiB 以下）を検証して作る。
    pub fn new(url: &str, html: &str) -> Result<Self, ProtocolError> {
        validate_url(url)?;
        if html.len() > MAX_LOAD_FROZEN_HTML_BYTES {
            return Err(ProtocolError::InvalidParams("html too large"));
        }
        let html_base64 = base64::encode(html.as_bytes())
            .ok_or(ProtocolError::InvalidParams("html too large"))?;
        Ok(Self {
            url: url.to_owned(),
            html_base64,
            html_bytes: html.len(),
        })
    }

    /// 検証済みの URL。
    pub fn url(&self) -> &str {
        &self.url
    }

    /// 符号化する前の HTML のバイト数（ホストの申告上限との比較に使う）。
    pub fn html_bytes(&self) -> usize {
        self.html_bytes
    }
}

impl fmt::Debug for LoadFrozenParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoadFrozenParams")
            .field("url", &self.url)
            .field("html_bytes", &self.html_bytes)
            .finish()
    }
}

/// `load_frozen` の結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct LoadFrozenResult {
    doc_seq: u64,
}

impl LoadFrozenResult {
    /// 描いた文書の番号（`inspect_dom` の結果と比べ、`screenshot` に渡す）。
    pub fn doc_seq(&self) -> u64 {
        self.doc_seq
    }
}

/// `inspect_dom` の要素 1 つ。
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct InspectedElement {
    /// 名前空間 URI（無ければ `None`）。
    pub ns: Option<String>,
    /// localName（空でない）。
    pub name: String,
    /// 属性の `(名前, 値)`（文書の順）。
    pub attrs: Vec<(String, String)>,
}

/// `inspect_dom` の結果。
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct InspectDomResult {
    doc_seq: u64,
    elements: Vec<InspectedElement>,
    frames: u64,
    shadow_roots: u64,
}

impl InspectDomResult {
    /// 読んだ文書の番号。
    pub fn doc_seq(&self) -> u64 {
        self.doc_seq
    }

    /// 主フレームの文書の要素の前順。
    pub fn elements(&self) -> &[InspectedElement] {
        &self.elements
    }

    /// 別の文書（iframe など）の数。
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// ホストから見える shadow root の数。
    pub fn shadow_roots(&self) -> u64 {
        self.shadow_roots
    }

    /// 要素の並びを取り出す（core の型へ写し替えるときに複製しないため）。
    pub fn into_elements(self) -> Vec<InspectedElement> {
        self.elements
    }
}

impl fmt::Debug for InspectedElement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InspectedElement")
            .field("ns", &self.ns)
            .field("name", &self.name)
            .field("attrs", &self.attrs.len())
            .finish()
    }
}

impl fmt::Debug for InspectDomResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InspectDomResult")
            .field("doc_seq", &self.doc_seq)
            .field("elements", &self.elements.len())
            .field("frames", &self.frames)
            .field("shadow_roots", &self.shadow_roots)
            .finish()
    }
}

fn doc_seq_field(obj: &Map<String, Value>) -> Result<u64, ProtocolError> {
    match uint_field(obj, "doc_seq", "invalid doc_seq")? {
        n if n <= MAX_REQUEST_ID => Ok(n),
        _ => Err(bad("invalid doc_seq")),
    }
}

pub(super) fn parse_load_frozen(
    obj: &Map<String, Value>,
) -> Result<LoadFrozenResult, ProtocolError> {
    Ok(LoadFrozenResult {
        doc_seq: doc_seq_field(obj)?,
    })
}

/// `inspect_dom` の結果を検証する。要素数は確保の前に上限と比べる（フレームは 12 MiB 以下で読み済み）。
pub(super) fn parse_inspect_dom(
    obj: &Map<String, Value>,
) -> Result<InspectDomResult, ProtocolError> {
    let doc_seq = doc_seq_field(obj)?;
    let arr = obj
        .get("elements")
        .and_then(Value::as_array)
        .ok_or(bad("invalid elements"))?;
    if arr.len() > MAX_INSPECT_DOM_ELEMENTS {
        return Err(bad("too many elements"));
    }
    let mut elements = Vec::with_capacity(arr.len());
    for e in arr {
        let e = e.as_object().ok_or(bad("invalid element"))?;
        let ns = match e.get("ns") {
            Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            _ => return Err(bad("invalid element ns")),
        };
        let name = match e.get("name").and_then(Value::as_str) {
            Some(s) if !s.is_empty() => s.to_owned(),
            _ => return Err(bad("invalid element name")),
        };
        let raw = e
            .get("attrs")
            .and_then(Value::as_array)
            .ok_or(bad("invalid element attrs"))?;
        let mut attrs = Vec::with_capacity(raw.len());
        for a in raw {
            match a.as_array().map(Vec::as_slice) {
                Some([Value::String(k), Value::String(v)]) => attrs.push((k.clone(), v.clone())),
                _ => return Err(bad("invalid element attr")),
            }
        }
        elements.push(InspectedElement { ns, name, attrs });
    }
    let count = |key: &str| match uint_field(obj, key, "invalid count")? {
        n if n <= MAX_REQUEST_ID => Ok(n),
        _ => Err(bad("invalid count")),
    };
    Ok(InspectDomResult {
        doc_seq,
        elements,
        frames: count("frames")?,
        shadow_roots: count("shadow_roots")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// TASK-135: HTML の上限（8 MiB）は送る前に断り、URL は `load` と同じ規則。`Debug` に HTML を出さない。
    #[test]
    fn cdp8_load_frozen_params_boundaries() {
        let ok = "a".repeat(MAX_LOAD_FROZEN_HTML_BYTES);
        let p = LoadFrozenParams::new("https://e.com/", &ok).unwrap();
        assert_eq!(p.html_bytes(), MAX_LOAD_FROZEN_HTML_BYTES);
        assert_eq!(p.html_base64.len(), 11_184_812);
        assert!(LoadFrozenParams::new("https://e.com/", &format!("{ok}a")).is_err());
        assert!(LoadFrozenParams::new("file:///etc/passwd", "x").is_err());
        assert!(LoadFrozenParams::new("https://u@e.com/", "x").is_err());
        let p = LoadFrozenParams::new("https://e.com/", "<p>secret</p>").unwrap();
        assert_eq!(
            format!("{p:?}"),
            r#"LoadFrozenParams { url: "https://e.com/", html_bytes: 13 }"#
        );
    }

    /// TASK-135: `inspect_dom` の結果は untrusted として境界で断り、`Debug` に属性の値を出さない。
    #[test]
    fn cdp8_parse_inspect_dom_boundaries() {
        let parse = |v: Value| parse_inspect_dom(v.as_object().unwrap());
        let el = serde_json::json!({"ns": null, "name": "p", "attrs": [["value", "secret"]]});
        let ok = |patch: &dyn Fn(&mut Value)| {
            let mut v = serde_json::json!({"doc_seq": 3, "elements": [el.clone()], "frames": 0, "shadow_roots": 0});
            patch(&mut v);
            parse(v)
        };
        let r = ok(&|_| {}).unwrap();
        assert_eq!(
            format!("{r:?}"),
            "InspectDomResult { doc_seq: 3, elements: 1, frames: 0, shadow_roots: 0 }"
        );
        assert_eq!(
            format!("{:?}", r.elements()[0]),
            r#"InspectedElement { ns: None, name: "p", attrs: 1 }"#
        );
        assert!(ok(&|v| v["elements"][0]["name"] = "".into()).is_err());
        assert!(ok(&|v| v["elements"][0]["ns"] = 1.into()).is_err());
        assert!(
            ok(&|v| {
                v["elements"][0].as_object_mut().unwrap().remove("ns");
            })
            .is_err()
        );
        assert!(ok(&|v| v["doc_seq"] = (MAX_REQUEST_ID + 1).into()).is_err());
        assert!(ok(&|v| v["frames"] = (-1).into()).is_err());
        let many = vec![
            serde_json::json!({"ns": null, "name": "a", "attrs": []});
            MAX_INSPECT_DOM_ELEMENTS + 1
        ];
        assert!(ok(&|v| v["elements"] = Value::Array(many.clone())).is_err());
        let max = vec![
            serde_json::json!({"ns": null, "name": "a", "attrs": []});
            MAX_INSPECT_DOM_ELEMENTS
        ];
        assert_eq!(
            ok(&|v| v["elements"] = Value::Array(max.clone()))
                .unwrap()
                .elements()
                .len(),
            MAX_INSPECT_DOM_ELEMENTS
        );
    }
}
