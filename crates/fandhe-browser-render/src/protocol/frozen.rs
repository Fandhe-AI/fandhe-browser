//! 写しをスクリプトなしで描く撮影と測定（`load_frozen`・`inspect_dom`・`measure_frozen`）のクライアント側型（TASK-135・`CDP-8`・#1625。
//! 設計 `docs/design/cdp-screenshot-frozen-render.md`）。
//!
//! 親モジュール [`crate::protocol`] と同じ方針で、要求は検証付きコンストラクタでだけ作り、応答は untrusted として
//! スキーマ相当の検証を fail-closed で行う。契約の正本はスキーマと `tests/fixtures/protocol/frozen/` の fixture。
//! 要素の並びの中身（伏せる対象の欄・木 A との比較）は見ない（core の撮影の口の検査。#1625 の PR 4）。
//! `html` と属性の値は `Debug` に出さない（ページの内容をログへ出さない）。

use std::fmt;

use fandhe_browser_core::base64;
use fandhe_browser_core::render::{BoundingBox, FrozenStyle};
use serde_json::{Map, Value};

use super::{
    MAX_DOM_SNAPSHOT_HTML_BYTES, MAX_REQUEST_ID, ProtocolError, as_uint, bad, uint_field,
    validate_url,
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

/// `measure_frozen` のパラメータ（`CDP-8`・#1790）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct MeasureFrozenParams {
    pub(super) doc_seq: u64,
    pub(super) scroll: Option<[u32; 2]>,
}

impl MeasureFrozenParams {
    /// 測る文書の番号（`load_frozen` の結果）を検証して作る。
    pub fn new(doc_seq: u64) -> Result<Self, ProtocolError> {
        if doc_seq > MAX_REQUEST_ID {
            return Err(ProtocolError::InvalidParams("doc_seq out of range"));
        }
        Ok(Self {
            doc_seq,
            scroll: None,
        })
    }

    /// 写しを動かしてから測る位置（CSS px）。`None` ならキーを送らない。
    #[must_use]
    pub fn with_scroll(mut self, scroll: Option<[u32; 2]>) -> Self {
        self.scroll = scroll;
        self
    }
}

/// `measure_frozen` の結果。要素は `inspect_dom` と同じ順（件数の照合は [`crate::host_process`]）。
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub struct MeasureFrozenResult {
    pub(crate) doc_seq: u64,
    pub(crate) styles: Vec<FrozenStyle>,
    /// 要素ごとの（`styles` の添字, 矩形）。添字は検証済み。
    pub(crate) boxes: Vec<(usize, Option<BoundingBox>)>,
    /// 測ったときの実際の位置。要求に `scroll` があるときだけ返る（有無の照合は [`crate::host_process`]）。
    pub(crate) scroll: Option<[f64; 2]>,
    /// `documentElement` の `scrollWidth`・`scrollHeight`（#1839）。返さないホスト・文書の要素が無いときは `None`。
    pub(crate) document_size: Option<[f64; 2]>,
}

impl fmt::Debug for MeasureFrozenResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MeasureFrozenResult")
            .field("doc_seq", &self.doc_seq)
            .field("elements", &self.boxes.len())
            .finish_non_exhaustive()
    }
}

/// 見た目の値: 英小文字・`-`・空白の 1〜64 文字か `null`。
fn style_keyword(obj: &Map<String, Value>, key: &str) -> Result<Option<String>, ProtocolError> {
    match obj.get(key) {
        Some(Value::Null) => Ok(None),
        Some(Value::String(s))
            if (1..=64).contains(&s.len())
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || b == b'-' || b == b' ') =>
        {
            Ok(Some(s.clone()))
        }
        _ => Err(bad("invalid style value")),
    }
}

/// `N` 個の有限の数の並び。`from` 番目からは 0 以上。
fn lengths<const N: usize>(values: &[Value], from: usize) -> Result<[f64; N], ProtocolError> {
    let mut out = [0.0; N];
    if values.len() != N {
        return Err(bad("invalid length count"));
    }
    for (i, (slot, v)) in out.iter_mut().zip(values).enumerate() {
        *slot = match v.as_f64() {
            Some(n) if n.is_finite() && (i < from || n >= 0.0) => n,
            _ => return Err(bad("invalid length")),
        };
    }
    Ok(out)
}

/// `measure_frozen` の結果を検証する。件数は確保の前に上限と比べる（フレームは 12 MiB 以下で読み済み）。
pub(super) fn parse_measure_frozen(
    obj: &Map<String, Value>,
) -> Result<MeasureFrozenResult, ProtocolError> {
    let list = |key: &str| {
        obj.get(key)
            .and_then(Value::as_array)
            .ok_or(bad("invalid layout"))
    };
    let (raw_styles, raw_elements) = (list("styles")?, list("elements")?);
    if raw_elements.len() > MAX_INSPECT_DOM_ELEMENTS || raw_styles.len() > raw_elements.len() {
        return Err(bad("too many elements"));
    }
    let mut styles = Vec::with_capacity(raw_styles.len());
    for s in raw_styles {
        let s = s.as_object().ok_or(bad("invalid style"))?;
        let edges = match s.get("edges") {
            Some(Value::Null) => None,
            // margin（先頭の 4 個）だけは負になりうる。
            Some(Value::Array(a)) => Some(lengths::<12>(a, 4)?),
            _ => return Err(bad("invalid edges")),
        };
        styles.push(FrozenStyle::new(
            style_keyword(s, "display")?,
            style_keyword(s, "visibility")?,
            style_keyword(s, "cursor")?,
            edges,
        ));
    }
    let mut boxes = Vec::with_capacity(raw_elements.len());
    for e in raw_elements {
        let Some((style, rect)) = e.as_array().and_then(|e| e.split_first()) else {
            return Err(bad("invalid element"));
        };
        let style = as_uint(style)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or(bad("invalid style index"))?;
        let edges = match styles.get(style) {
            Some(s) => &s.edges,
            None => return Err(bad("invalid style index")),
        };
        let rect = if rect.is_empty() {
            // 描かれない要素は幅を持たない。
            if edges.is_some() {
                return Err(bad("edges without a box"));
            }
            None
        } else {
            let [x, y, width, height] = lengths::<4>(rect, 2)?;
            Some(BoundingBox::new(x, y, width, height))
        };
        boxes.push((style, rect));
    }
    let scroll = match obj.get("scroll") {
        None => None,
        Some(Value::Array(a)) => Some(lengths::<2>(a, 0)?),
        _ => return Err(bad("invalid scroll")),
    };
    let document_size = match obj.get("document_size") {
        None => None,
        Some(Value::Array(a)) => Some(lengths::<2>(a, 0)?),
        _ => return Err(bad("invalid document size")),
    };
    Ok(MeasureFrozenResult {
        doc_seq: doc_seq_field(obj)?,
        styles,
        boxes,
        scroll,
        document_size,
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

    /// 設計 `cdp-element-screenshot.md`「ホストと本体の間の型」の応答。
    fn measured() -> Value {
        serde_json::json!({
            "doc_seq": 3,
            "styles": [
                { "display": "block", "visibility": "visible", "cursor": "auto",
                  "edges": [8, 8, 8, 8, 0, 0, 0, 0, 0, 0, 0, 0] },
                { "display": "none", "visibility": "visible", "cursor": "auto", "edges": null }
            ],
            "elements": [[0, 8, 8.0, 1264.0, 18.5], [1]]
        })
    }

    /// `CDP-8`・#1790: 設計の JSON をそのまま読み、要求は `doc_seq` だけを送る。
    #[test]
    fn cdp8_measure_frozen_reads_the_designed_shape() {
        let v = measured();
        let r = parse_measure_frozen(v.as_object().unwrap()).unwrap();
        assert_eq!(r.doc_seq, 3);
        assert_eq!(
            r.boxes,
            vec![
                (0, Some(BoundingBox::new(8.0, 8.0, 1264.0, 18.5))),
                (1, None)
            ]
        );
        assert_eq!(r.styles[0].display.as_deref(), Some("block"));
        assert_eq!(
            r.styles[0].edges,
            Some([8.0, 8.0, 8.0, 8.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0])
        );
        assert_eq!((&r.styles[1].edges, r.scroll), (&None, None));
        let mut scrolled = measured();
        scrolled["scroll"] = serde_json::json!([0, 1199.5]);
        let scrolled = parse_measure_frozen(scrolled.as_object().unwrap()).unwrap();
        assert_eq!(scrolled.scroll, Some([0.0, 1199.5]));
        // #1839: 文書の大きさは 0 以上の数 2 つだけを受け、無ければ `None`（作らない）。
        assert_eq!(r.document_size, None);
        for (size, want) in [
            (serde_json::json!([1280, 2000.5]), Some([1280.0, 2000.5])),
            (serde_json::json!([1280, -1]), None),
            (serde_json::json!([1280]), None),
            (serde_json::json!(null), None),
        ] {
            let mut v = measured();
            v["document_size"] = size.clone();
            let got = parse_measure_frozen(v.as_object().unwrap()).map(|r| r.document_size);
            match want {
                Some(_) => assert_eq!(got.ok(), Some(want), "{size}"),
                None => assert!(got.is_err(), "{size}"),
            }
        }
        assert_eq!(
            format!("{r:?}"),
            "MeasureFrozenResult { doc_seq: 3, elements: 2, .. }"
        );
        let id = crate::protocol::RequestId::new(3).unwrap();
        let request = crate::protocol::Request::MeasureFrozen(MeasureFrozenParams::new(3).unwrap());
        assert_eq!(
            request.to_json(id),
            serde_json::json!({"v": 1, "id": 3, "method": "measure_frozen", "params": {"doc_seq": 3}})
        );
        assert!(MeasureFrozenParams::new(MAX_REQUEST_ID + 1).is_err());
        assert_eq!(
            crate::codec::response_frame_limit(crate::protocol::Method::MeasureFrozen),
            12 * 1024 * 1024
        );
    }

    /// M-5（`CDP-8`・#1790）: 件数・添字・数値・文字列の決まりから外れる応答を断り、境目の値は通す。
    #[test]
    fn cdp8_measure_frozen_refuses_out_of_contract_values() {
        use serde_json::json;
        let patched = |pointer: &str, value: Value| {
            let mut v = measured();
            *v.pointer_mut(pointer).expect(pointer) = value;
            parse_measure_frozen(v.as_object().unwrap())
        };
        for (pointer, value) in [
            ("/elements/0", json!([0, -1.5, -2, 0, 0])),
            ("/styles/0/edges/0", json!(-8)),
            ("/styles/0/edges", json!(null)),
            ("/styles/0/cursor", json!(null)),
            ("/styles/0/display", json!("inline flow-root")),
            ("/styles/0/display", json!("a".repeat(64))),
        ] {
            assert!(patched(pointer, value.clone()).is_ok(), "{pointer} {value}");
        }
        for (pointer, value) in [
            ("/doc_seq", json!(-1)),
            ("/doc_seq", json!(MAX_REQUEST_ID + 1)),
            ("/styles", json!({})),
            ("/elements", json!(null)),
            // `styles` が `elements` より多い。
            ("/elements", json!([[0, 8, 8, 1, 1]])),
            (
                "/elements",
                json!(vec![json!([1]); MAX_INSPECT_DOM_ELEMENTS + 1]),
            ),
            // 要素の形と添字。
            ("/elements/0", json!([])),
            ("/elements/0", json!(0)),
            ("/elements/0", json!([0, 8, 8, 1264])),
            ("/elements/0", json!([0, 8, 8, 1264, 18.5, 1])),
            ("/elements/0/0", json!(2)),
            ("/elements/0/0", json!(-1)),
            ("/elements/0/0", json!(0.5)),
            ("/elements/0/0", json!("0")),
            // 矩形。
            ("/elements/0/1", json!(null)),
            ("/elements/0/3", json!(-1)),
            ("/elements/0/4", json!(-0.5)),
            // 描かれない要素が幅を持つ。
            ("/elements/1", json!([0])),
            // 見た目の値。
            ("/styles/0/display", json!("")),
            ("/styles/0/display", json!("Block")),
            ("/styles/0/visibility", json!(1)),
            ("/styles/0/cursor", json!("url(https://e.com/)")),
            ("/styles/0/cursor", json!("a".repeat(65))),
            ("/styles/0/edges", json!([8, 8, 8, 8])),
            ("/styles/0/edges", json!("8")),
            ("/styles/0/edges/4", json!(-1)),
            ("/styles/0/edges/11", json!(-1)),
        ] {
            assert!(patched(pointer, value.clone()).is_err(), "{pointer}");
        }
        // 測った位置（`CDP-8`・#1874）。
        for scroll in [
            json!(null),
            json!(0),
            json!([0]),
            json!([0, 1, 2]),
            json!([0, -1]),
            json!([0, "1"]),
        ] {
            let mut v = measured();
            v["scroll"] = scroll.clone();
            assert!(
                parse_measure_frozen(v.as_object().unwrap()).is_err(),
                "{scroll}"
            );
        }
        // 必須の項目が無い。
        for key in ["display", "visibility", "cursor", "edges"] {
            let mut v = measured();
            v["styles"][0].as_object_mut().unwrap().remove(key);
            assert!(
                parse_measure_frozen(v.as_object().unwrap()).is_err(),
                "{key}"
            );
        }
    }
}
