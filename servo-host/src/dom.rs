//! 操作モードの DOM の取得（`dom_snapshot`）の直列化スクリプトと結果の解釈（Servo の WebView に触れない部分）。
//!
//! 役割: `page::ServoHandler::dom_snapshot` が現在ページで評価する固定のスクリプトと、返ってきた `servo::JSValue` を
//! 検証済みの [`Serialized`] へ変換する処理を担う（`RENDER-11`・TASK-122。設計 `docs/design/servo-host-design.md` §14.3・§14.4）。
//!
//! 直列化の規則（スクリプト側）:
//! - 主フレームを前順に歩き、各要素の開始タグの先頭に `data-fandhe-n="<番号>"` を付ける。番号はスクリプトの整数の
//!   カウンタから作り、ページの DOM には書かない。ページ自身の同名の属性は出さない
//! - `input`・`option`・`textarea` は現在値を書く。伏せる対象（`type=password`、`autocomplete` が `current-password`・
//!   `new-password`・`one-time-code`・`cc-*`）は値を書かず数を返す（第 1 層。本体の第 2 層は TASK-125）。`type=file` の値も書かない
//! - iframe・shadow root・`template` の中身は含めない（開いた shadow root を持つ要素の数は返す）。`srcdoc` と、解決後の
//!   scheme が http / https 以外の `src`（`object` は `data`、`embed` は `src`）は書かない（`data:`・`blob:` の中身を出さない）
//! - 要素名の表は `Object.create(null)` で作る。空要素・生テキスト要素・`template`・`textarea` の扱いは HTML 名前空間の要素だけに適用する
//! - HTML の UTF-16 の長さが上限（8 MiB）を超えた時点で打ち切り `tooLarge` を返す。ページ由来の文字列は連結・エスケープする前に
//!   元の長さで残りの容量を確かめる。上限内でも UTF-8 のバイト数は Rust 側で数え直す
//! - 番号を振った要素そのものを配列で返し、ホストは番号の順に保持する（`act` が `window.webdriverElement(id)` で引き直す。TASK-126）
//!
//! スクリプトは即時関数で、ページのグローバルへ書き込まない。ページは prototype を書き換えて出力を変えられるため、結果は自己申告として扱う
//! （本体の検査が前提。§14.3）。静的モードの `inspect_dom`（TASK-135・`CDP-8`・設計 `cdp-screenshot-frozen-render.md` の流れ 6・T-3）の
//! 検査スクリプトと結果の解釈もここに置く。木は prototype の getter を `Reflect.apply` で呼んで読み、別の文書の数と開いた shadow root の数を返す。
//! 同じ並びの要素の位置と見た目を測る `measure_frozen`（設計 `cdp-element-screenshot.md`「測る口」）も同じ歩き方で読む。

use servo::JSValue;

use crate::server::{
    ErrorKind, InspectedElement, MAX_DOM_SNAPSHOT_HTML_BYTES, MAX_INSPECT_DOM_FRAME_BYTES,
    Measured, MeasuredElement, MeasuredStyle,
};

/// 直列化の関数式。引数は HTML の上限（UTF-16 の長さ）で、呼び出し側が整数から整形して渡す。
const SERIALIZE_FN: &str = r#"(function(LIMIT){
var out = [], len = 0, big = false, els = [], ifr = 0, shd = 0, red = 0, hideSel = false;
var XHTML = "http://www.w3.org/1999/xhtml";
function set(names, v) { var m = Object.create(null), a = names.split(" "); for (var i = 0; i < a.length; i++) { m[a[i]] = v; } return m; }
var VOID = set("area base br col embed hr img input link meta source track wbr param keygen basefont bgsound frame", true);
var RAW = set("style script xmp iframe noembed noframes plaintext noscript", true);
var LF = set("pre textarea listing", true);
var EMBED = Object.create(null); EMBED.iframe = "src"; EMBED.frame = "src"; EMBED.object = "data"; EMBED.embed = "src";
function room(n) { if (big) { return false; } if (len + n > LIMIT) { big = true; return false; } return true; }
function push(s) { if (!room(s.length)) { return; } len += s.length; out.push(s); }
function escT(s) { return s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/\u00a0/g, "&nbsp;"); }
function escA(s) { return s.replace(/&/g, "&amp;").replace(/"/g, "&quot;").replace(/\u00a0/g, "&nbsp;"); }
function text(s) { if (room(s.length)) { push(escT(s)); } }
function attr(n, v) { if (room(n.length + v.length + 4)) { push(" " + n + "=\"" + escA(v) + "\""); } }
function redacted(el) {
  if (el.localName === "input" && String(el.type).toLowerCase() === "password") { return true; }
  var ac = String(el.getAttribute("autocomplete") || "").toLowerCase().split(/\s+/);
  for (var i = 0; i < ac.length; i++) {
    var t = ac[i];
    if (t === "current-password" || t === "new-password" || t === "one-time-code" || t.indexOf("cc-") === 0) { return true; }
  }
  return false;
}
function httpUrl(v) {
  try { var p = new URL(v, document.baseURI).protocol; return p === "http:" || p === "https:"; }
  catch (e) { return false; }
}
function element(el) {
  var name = el.localName, n = els.length, html = el.namespaceURI === XHTML;
  els.push(el);
  if (el.shadowRoot) { shd++; }
  var isInput = html && name === "input", isOption = html && name === "option", isSelect = html && name === "select";
  var isArea = html && name === "textarea", embed = html ? EMBED[name] : undefined;
  if (html && (name === "iframe" || name === "frame")) { ifr++; }
  var hide = (isInput || isArea || isSelect) && redacted(el);
  if (hide) { red++; }
  if (!room(name.length + 32)) { return; }
  push("<" + name + " data-fandhe-n=\"" + n + "\"");
  var as = el.attributes;
  for (var i = 0; i < as.length; i++) {
    var a = as[i], an = a.name;
    if (an === "data-fandhe-n") { continue; }
    if (isInput && (an === "value" || an === "checked")) { continue; }
    if (isOption && an === "selected") { continue; }
    if (embed && (an === "srcdoc" || (an === embed && !httpUrl(a.value)))) { continue; }
    attr(an, a.value);
  }
  if (isInput && !hide) {
    var t = String(el.type).toLowerCase();
    if (t !== "file") { attr("value", String(el.value)); }
    if ((t === "checkbox" || t === "radio") && el.checked) { push(" checked"); }
  }
  if (isOption && el.selected && !hideSel) { push(" selected"); }
  push(">");
  if (html && VOID[name]) { return; }
  if (isArea) {
    var v = hide ? "" : String(el.value);
    if (v.charAt(0) === "\n") { push("\n"); }
    text(v);
  } else if (html && RAW[name]) {
    var c = el.childNodes;
    for (var j = 0; j < c.length && !big; j++) { if (c[j].nodeType === 3) { push(c[j].data); } }
  } else if (!(html && name === "template")) {
    var f = el.firstChild;
    if (html && LF[name] && f && f.nodeType === 3 && f.data.charAt(0) === "\n") { push("\n"); }
    var outer = hideSel;
    if (isSelect && hide) { hideSel = true; }
    children(el);
    hideSel = outer;
  }
  push("</" + name + ">");
}
function node(x) {
  if (big) { return; }
  switch (x.nodeType) {
    case 1: element(x); break;
    case 3: text(x.data); break;
    case 8: if (room(x.data.length + 7)) { push("<!--" + x.data + "-->"); } break;
    case 10: if (room(x.name.length + 11)) { push("<!DOCTYPE " + x.name + ">"); } break;
  }
}
function children(p) { var c = p.childNodes; for (var i = 0; i < c.length && !big; i++) { node(c[i]); } }
children(document);
if (big) { return {tooLarge: true}; }
return [out.join(""), els, ifr, shd, red];
})"#;

/// 直列化スクリプト（上限を整数から整形して渡す）。ページ由来の値を含まない固定の文字列。
pub(crate) fn serialize_script() -> String {
    format!("{SERIALIZE_FN}({MAX_DOM_SNAPSHOT_HTML_BYTES})")
}

/// `inspect_dom` の要素数の上限（本体の `MAX_INTERACTIVE_ELEMENTS` と同じ。`RENDER-11`）。超えたら `too_large`。
pub(crate) const MAX_INSPECT_ELEMENTS: usize = 200_000;

/// 検査と測定の関数式の共通の前半。要素を前順に歩く `each` を同じにして、並びと件数がずれないようにする。
/// `each` は要素ごとに `f` を呼び、要素数の上限を超えるか `f` が `false` を返したら `false` で止まる。
macro_rules! walk_prelude {
    () => {
        r#"(function(MAX_ELEMENTS, MAX_SIZE){
var R = Reflect.apply, D = Object.getOwnPropertyDescriptor;
function get(o, p) { var d = D(o, p); if (!d || typeof d.get !== "function") { throw new TypeError("getter"); } return d.get; }
var firstChild = get(Node.prototype, "firstChild"), nextSibling = get(Node.prototype, "nextSibling"),
  parentNode = get(Node.prototype, "parentNode"), nodeType = get(Node.prototype, "nodeType");
var doc = document, isEl = false;
function next(n) {
  if (isEl) { var c = R(firstChild, n, []); if (c !== null) { return c; } }
  while (n !== doc) { var s = R(nextSibling, n, []); if (s !== null) { return s; } n = R(parentNode, n, []); }
  return null;
}
function each(f) {
  for (var n = R(firstChild, doc, []), count = 0; n !== null; n = next(n)) {
    isEl = R(nodeType, n, []) === 1;
    if (isEl && (++count > MAX_ELEMENTS || f(n) === false)) { return false; }
  }
  return true;
}
"#
    };
}

/// 検査の関数式。引数は要素数の上限と、符号化した応答の大きさの見積もりの上限（応答フレームの上限）。見積もりは名前と
/// 属性の名前・値の UTF-16 の長さに、要素ごと 64・属性ごと 8（JSON の枠と名前空間 URI）を足したもの。値の短い属性を
/// 大量に並べた文書も、ホストが応答を組み立てる前に断る（ASCII 以外・エスケープで膨らむ分はフレーム長の検査が断る）。
const INSPECT_FN: &str = concat!(
    walk_prelude!(),
    r#"var nsOf = get(Element.prototype, "namespaceURI"), localName = get(Element.prototype, "localName"),
  attributes = get(Element.prototype, "attributes"), shadowRoot = get(Element.prototype, "shadowRoot"),
  mapLength = get(NamedNodeMap.prototype, "length"), item = D(NamedNodeMap.prototype, "item").value,
  attrName = get(Attr.prototype, "name"), attrValue = get(Attr.prototype, "value"),
  frames = get(D(window, "length") ? window : Window.prototype, "length");
var els = [], size = 0, shadows = 0;
var done = each(function(n) {
  var name = R(localName, n, []), map = R(attributes, n, []), len = R(mapLength, map, []), e = [R(nsOf, n, []), name];
  size += name.length + 64;
  for (var i = 0; i < len; i++) {
    var a = R(item, map, [i]), an = R(attrName, a, []), av = R(attrValue, a, []);
    size += an.length + av.length + 8;
    if (size > MAX_SIZE) { return false; }
    e.push(an, av);
  }
  if (size > MAX_SIZE) { return false; }
  els.push(e);
  if (R(shadowRoot, n, []) !== null) { shadows++; }
});
return done ? [els, R(frames, window, []), shadows] : {tooLarge: true};
})"#
);

/// 検査スクリプト（上限を整数から整形して渡す）。ページ由来の値を含まない固定の文字列。
pub(crate) fn inspect_script() -> String {
    format!("{INSPECT_FN}({MAX_INSPECT_ELEMENTS}, {MAX_INSPECT_DOM_FRAME_BYTES})")
}

/// 測定の関数式（設計 `cdp-element-screenshot.md`「ホストと本体の間の型」）。引数は [`INSPECT_FN`] と同じで、見積もりは
/// まとめた見た目の値の長さだけを足す（実際の応答より必ず小さい。残りはフレーム長の検査が断る）。
/// 線の無い枠（`border-style` が `none`・`hidden`）は、計算値の幅が残っていても 0 にする。幅が px で決まらない要素と、平行移動以外の変形の
/// 指定がある要素・その子孫は `edges` を `null` にする（変形が効かない行内の要素も含む。測れない値を作らない側に倒す）。
/// 3 つ目は `documentElement` の `scrollWidth`・`scrollHeight`（#1839。文書の要素が無ければ `null`）。
const MEASURE_FN: &str = concat!(
    walk_prelude!(),
    r#"function fn(o, p) { var d = D(o, p); if (!d || typeof d.value !== "function") { throw new TypeError("method"); } return d.value; }
var computed = fn(D(window, "getComputedStyle") ? window : Window.prototype, "getComputedStyle"),
  prop = fn(CSSStyleDeclaration.prototype, "getPropertyValue"),
  clientRects = fn(Element.prototype, "getClientRects"), boundingRect = fn(Element.prototype, "getBoundingClientRect"),
  rectCount = get(DOMRectList.prototype, "length"),
  rx = get(DOMRectReadOnly.prototype, "x"), ry = get(DOMRectReadOnly.prototype, "y"),
  rw = get(DOMRectReadOnly.prototype, "width"), rh = get(DOMRectReadOnly.prototype, "height");
var SIDES = ["top", "right", "bottom", "left"], styles = [], els = [], seen = new Map(), warped = new Set(), size = 0;
function word(v) { return /^[a-z -]{1,64}$/.test(v) ? v : null; }
function warps(css) {
  return !/^(none$|matrix\(1, 0, 0, 1, )/.test(css("transform")) || css("rotate") !== "none" || css("scale") !== "none" ||
    css("translate").replace(/\(.*?\)/g, "").split(" ").length > 2;
}
function edges(css) {
  var out = [];
  function add(v) { out.push(/px$/.test(v) ? +v.slice(0, -2) : NaN); }
  SIDES.forEach(function(s) { add(css("margin-" + s)); });
  SIDES.forEach(function(s) { add(/^(none|hidden)$/.test(css("border-" + s + "-style")) ? "0px" : css("border-" + s + "-width")); });
  SIDES.forEach(function(s) { add(css("padding-" + s)); });
  return out.every(isFinite) ? out : null;
}
var done = each(function(n) {
  var decl = R(computed, window, [n]), css = function(p) { return R(prop, decl, [p]); };
  if (warped.has(R(parentNode, n, [])) || warps(css)) { warped.add(n); }
  var drawn = R(rectCount, R(clientRects, n, []), []) > 0;
  var style = [word(css("display")), word(css("visibility")), word(css("cursor")), drawn && !warped.has(n) ? edges(css) : null];
  var key = style.join(), i = seen.get(key);
  if (i === undefined) {
    size += key.length;
    if (size > MAX_SIZE) { return false; }
    i = styles.push(style) - 1;
    seen.set(key, i);
  }
  var r = drawn && R(boundingRect, n, []);
  els.push(drawn ? [i, R(rx, r, []), R(ry, r, []), R(rw, r, []), R(rh, r, [])] : [i]);
});
if (!done) { return {tooLarge: true}; }
var root = R(get(Document.prototype, "documentElement"), doc, []);
var docSize = root === null ? null :
  [R(get(Element.prototype, "scrollWidth"), root, []), R(get(Element.prototype, "scrollHeight"), root, [])];
return [styles, els, docSize];
})"#
);

/// 写しを動かす関数式（#1874）。引数は動かす先 `[x, y]`（`null` なら動かさない）、戻り値は実際の位置。ページが上書きできない
/// 記述子の関数を呼ぶ。Servo の `scrollX`・`scrollY` は小数を切り捨てるため、読んだ整数の位置へ動かし直して実際の位置と揃える。
const SCROLL_FN: &str = r#"(function(to){
var R = Reflect.apply, D = Object.getOwnPropertyDescriptor;
function own(p) { return D(window, p) || D(Window.prototype, p); }
function at() { return [R(own("scrollX").get, window, []), R(own("scrollY").get, window, [])]; }
function go(p) { R(own("scrollTo").value, window, [{left: p[0], top: p[1], behavior: "instant"}]); }
if (to) { go(to); go(at()); }
return at();
})"#;

/// 写しを動かして（`None` なら動かさず）実際の位置を返すスクリプト。整数から整形した固定の文字列。
pub(crate) fn scroll_script(to: Option<[u64; 2]>) -> String {
    match to {
        Some([x, y]) => format!("{SCROLL_FN}([{x}, {y}])"),
        None => format!("{SCROLL_FN}(null)"),
    }
}

/// [`scroll_script`] の戻り値。0 以上の有限の数 2 つ。
pub(crate) fn parse_scroll(value: &JSValue) -> Result<[f64; 2], DomError> {
    numbers::<2>(value)
        .filter(|p| p.iter().all(|n| *n >= 0.0))
        .ok_or(DomError::Malformed)
}

/// 測定スクリプト（上限を整数から整形して渡す）。ページ由来の値を含まない固定の文字列。`scroll` があれば、同じ評価の中で
/// 動かしてから測り、`[実際の位置, 測定の結果]` を返す。
pub(crate) fn measure_script(scroll: Option<[u64; 2]>) -> String {
    let measure = format!("{MEASURE_FN}({MAX_INSPECT_ELEMENTS}, {MAX_INSPECT_DOM_FRAME_BYTES})");
    match scroll {
        Some(_) => format!("[{}, {measure}]", scroll_script(scroll)),
        None => measure,
    }
}

/// `scroll` を付けた [`measure_script`] の戻り値を検証して [`Measured`] にする。
pub(crate) fn parse_scrolled_measured(value: JSValue) -> Result<Measured, DomError> {
    let parts = match value {
        JSValue::Array(parts) => <[JSValue; 2]>::try_from(parts).ok(),
        _ => None,
    };
    let [scroll, measured] = parts.ok_or(DomError::Malformed)?;
    Ok(Measured {
        scroll: Some(parse_scroll(&scroll)?),
        ..parse_measured(measured)?
    })
}

/// 測定スクリプトの戻り値（`[見た目の並び, 要素の並び, 文書の大きさ]`）を検証して [`Measured`] にする。
pub(crate) fn parse_measured(value: JSValue) -> Result<Measured, DomError> {
    let mut it = script_items(value)?.into_iter();
    let (Some(JSValue::Array(styles)), Some(JSValue::Array(elements)), Some(size), None) =
        (it.next(), it.next(), it.next(), it.next())
    else {
        return Err(DomError::Malformed);
    };
    let document_size = match size {
        JSValue::Null => None,
        v => Some(
            numbers::<2>(&v)
                .filter(|p| p.iter().all(|n| *n >= 0.0))
                .ok_or(DomError::Malformed)?,
        ),
    };
    let count = styles.len();
    Ok(Measured {
        styles: styles
            .into_iter()
            .map(|v| measured_style(v).ok_or(DomError::Malformed))
            .collect::<Result<_, _>>()?,
        elements: elements
            .into_iter()
            .map(|v| measured_element(v, count).ok_or(DomError::Malformed))
            .collect::<Result<_, _>>()?,
        scroll: None,
        document_size,
    })
}

fn measured_style(v: JSValue) -> Option<MeasuredStyle> {
    let JSValue::Array(parts) = v else {
        return None;
    };
    let [display, visibility, cursor, edges] = <[JSValue; 4]>::try_from(parts).ok()?;
    let word = |v| match v {
        JSValue::String(s) => Some(Some(s)),
        JSValue::Null => Some(None),
        _ => None,
    };
    Some(MeasuredStyle {
        display: word(display)?,
        visibility: word(visibility)?,
        cursor: word(cursor)?,
        edges: match edges {
            JSValue::Null => None,
            // margin（先頭の 4 つ）だけが負になりうる。
            v => Some(numbers::<12>(&v).filter(|e| e.iter().skip(4).all(|n| *n >= 0.0))?),
        },
    })
}

fn measured_element(v: JSValue, styles: usize) -> Option<MeasuredElement> {
    let (style, rect) = match numbers::<5>(&v) {
        Some([style, x, y, w, h]) if w >= 0.0 && h >= 0.0 => (style, Some([x, y, w, h])),
        Some(_) => return None,
        None => (numbers::<1>(&v)?[0], None),
    };
    let style = usize::try_from(count(JSValue::Number(style)).ok()?).ok()?;
    (style < styles).then_some(MeasuredElement { style, rect })
}

/// 有限の数 `N` 個の配列。
fn numbers<const N: usize>(v: &JSValue) -> Option<[f64; N]> {
    let JSValue::Array(parts) = v else {
        return None;
    };
    let nums: Vec<f64> = parts
        .iter()
        .map(|p| match p {
            JSValue::Number(n) if n.is_finite() => Some(*n),
            _ => None,
        })
        .collect::<Option<_>>()?;
    nums.try_into().ok()
}

/// スクリプトの戻り値の配列。`{tooLarge: true}` は上限超え、ほかの形は不正。
fn script_items(value: JSValue) -> Result<Vec<JSValue>, DomError> {
    match value {
        JSValue::Array(items) => Ok(items),
        JSValue::Object(map) if map.get("tooLarge") == Some(&JSValue::Boolean(true)) => {
            Err(DomError::TooLarge)
        }
        _ => Err(DomError::Malformed),
    }
}

/// 検証済みの検査結果（`doc_seq` は呼び出し元が付ける）。
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Inspected {
    pub elements: Vec<InspectedElement>,
    pub frames: u64,
    pub shadow_roots: u64,
}

/// 検査スクリプトの戻り値を検証して [`Inspected`] にする。要素は `[名前空間, 名前, 属性名, 値, …]` の配列。
pub(crate) fn parse_inspected(value: JSValue) -> Result<Inspected, DomError> {
    let mut it = script_items(value)?.into_iter();
    let (Some(JSValue::Array(els)), Some(frames), Some(shadows), None) =
        (it.next(), it.next(), it.next(), it.next())
    else {
        return Err(DomError::Malformed);
    };
    if els.len() > MAX_INSPECT_ELEMENTS {
        return Err(DomError::TooLarge);
    }
    let elements = els
        .into_iter()
        .map(element)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Inspected {
        elements,
        frames: count(frames)?,
        shadow_roots: count(shadows)?,
    })
}

fn element(v: JSValue) -> Result<InspectedElement, DomError> {
    let JSValue::Array(parts) = v else {
        return Err(DomError::Malformed);
    };
    let mut it = parts.into_iter();
    let ns = match it.next() {
        Some(JSValue::String(ns)) => Some(ns),
        Some(JSValue::Null) => None,
        _ => return Err(DomError::Malformed),
    };
    let Some(JSValue::String(name)) = it.next() else {
        return Err(DomError::Malformed);
    };
    let mut attrs = Vec::new();
    while let Some(n) = it.next() {
        let (JSValue::String(n), Some(JSValue::String(v))) = (n, it.next()) else {
            return Err(DomError::Malformed);
        };
        attrs.push((n, v));
    }
    Ok(InspectedElement { ns, name, attrs })
}

/// 検証済みの直列化結果。
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Serialized {
    pub html: String,
    /// 番号の順の要素 ID（`JSValue::Element`）。長さが要素数。
    pub element_ids: Vec<String>,
    pub iframes: u64,
    pub shadow_roots: u64,
    pub redacted: u64,
}

/// 結果の解釈の失敗。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DomError {
    /// HTML が上限（8 MiB）を超えた。
    TooLarge,
    /// 結果が想定した形でない。
    Malformed,
}

impl DomError {
    pub(crate) fn kind(self) -> ErrorKind {
        match self {
            Self::TooLarge => ErrorKind::TooLarge,
            Self::Malformed => ErrorKind::Internal,
        }
    }
}

/// スクリプトの戻り値を検証して [`Serialized`] にする。UTF-8 のバイト数で上限を数え直す。
pub(crate) fn parse_serialized(value: JSValue) -> Result<Serialized, DomError> {
    let mut it = script_items(value)?.into_iter();
    let (
        Some(JSValue::String(html)),
        Some(JSValue::Array(els)),
        Some(ifr),
        Some(shd),
        Some(red),
        None,
    ) = (
        it.next(),
        it.next(),
        it.next(),
        it.next(),
        it.next(),
        it.next(),
    )
    else {
        return Err(DomError::Malformed);
    };
    if html.len() > MAX_DOM_SNAPSHOT_HTML_BYTES {
        return Err(DomError::TooLarge);
    }
    let element_ids = els
        .into_iter()
        .map(|v| match v {
            JSValue::Element(id) => Ok(id),
            _ => Err(DomError::Malformed),
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Serialized {
        html,
        element_ids,
        iframes: count(ifr)?,
        shadow_roots: count(shd)?,
        redacted: count(red)?,
    })
}

/// 0 以上の整数の数（f64）を `u64` にする。小数・負数・非有限は不正。
fn count(v: JSValue) -> Result<u64, DomError> {
    match v {
        JSValue::Number(n)
            if n.is_finite() && n >= 0.0 && n.fract() == 0.0 && n <= u32::MAX as f64 =>
        {
            Ok(n as u64)
        }
        _ => Err(DomError::Malformed),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn ok_value(html: &str, ids: &[&str]) -> JSValue {
        JSValue::Array(vec![
            JSValue::String(html.to_owned()),
            JSValue::Array(
                ids.iter()
                    .map(|i| JSValue::Element((*i).to_owned()))
                    .collect(),
            ),
            JSValue::Number(1.0),
            JSValue::Number(0.0),
            JSValue::Number(2.0),
        ])
    }

    /// RENDER-11: 正常な結果は要素 ID を番号の順に保ち、数を整数で返す。
    #[test]
    fn parses_well_formed_result() {
        let s =
            parse_serialized(ok_value("<html data-fandhe-n=\"0\"></html>", &["a", "b"])).unwrap();
        assert_eq!(s.html, "<html data-fandhe-n=\"0\"></html>");
        assert_eq!(s.element_ids, vec!["a".to_owned(), "b".to_owned()]);
        assert_eq!((s.iframes, s.shadow_roots, s.redacted), (1, 0, 2));
    }

    /// RENDER-11: 上限超過はスクリプトの打ち切りでも、UTF-8 で数え直した場合でも too_large。
    #[test]
    fn too_large_is_reported_without_truncation() {
        let mut m = HashMap::new();
        m.insert("tooLarge".to_owned(), JSValue::Boolean(true));
        assert_eq!(
            parse_serialized(JSValue::Object(m)),
            Err(DomError::TooLarge)
        );
        // UTF-16 では上限内でも UTF-8 では超える（3 バイトの文字）。
        let html = "あ".repeat(MAX_DOM_SNAPSHOT_HTML_BYTES / 3 + 1);
        assert_eq!(
            parse_serialized(ok_value(&html, &[])),
            Err(DomError::TooLarge)
        );
        assert_eq!(DomError::TooLarge.kind(), ErrorKind::TooLarge);
    }

    /// 想定外の形（要素でない ID・小数の数・余分な項目・別の型）は internal に倒す。
    #[test]
    fn malformed_results_are_rejected() {
        let mut bad_id = ok_value("", &[]);
        if let JSValue::Array(v) = &mut bad_id {
            v[1] = JSValue::Array(vec![JSValue::String("x".into())]);
        }
        let mut frac = ok_value("", &[]);
        if let JSValue::Array(v) = &mut frac {
            v[2] = JSValue::Number(1.5);
        }
        let mut extra = ok_value("", &[]);
        if let JSValue::Array(v) = &mut extra {
            v.push(JSValue::Null);
        }
        for v in [
            bad_id,
            frac,
            extra,
            JSValue::Null,
            JSValue::Object(HashMap::new()),
        ] {
            assert_eq!(parse_serialized(v), Err(DomError::Malformed));
        }
        assert_eq!(DomError::Malformed.kind(), ErrorKind::Internal);
    }

    /// TASK-135・`CDP-8`: 検査の結果は要素（名前空間なしを含む）と数に分け、形の違う値・上限超えは受けない。
    #[test]
    fn parses_inspected_and_rejects_malformed() {
        let s = |v: &str| JSValue::String(v.to_owned());
        let ok = JSValue::Array(vec![
            JSValue::Array(vec![
                JSValue::Array(vec![s(XHTML_NS), s("html"), s("lang"), s("ja")]),
                JSValue::Array(vec![JSValue::Null, s("x")]),
            ]),
            JSValue::Number(1.0),
            JSValue::Number(2.0),
        ]);
        assert_eq!(
            parse_inspected(ok),
            Ok(Inspected {
                elements: vec![
                    InspectedElement {
                        ns: Some(XHTML_NS.to_owned()),
                        name: "html".to_owned(),
                        attrs: vec![("lang".to_owned(), "ja".to_owned())],
                    },
                    InspectedElement {
                        ns: None,
                        name: "x".to_owned(),
                        attrs: vec![],
                    },
                ],
                frames: 1,
                shadow_roots: 2,
            })
        );
        let mut m = HashMap::new();
        m.insert("tooLarge".to_owned(), JSValue::Boolean(true));
        assert_eq!(parse_inspected(JSValue::Object(m)), Err(DomError::TooLarge));
        let wrap = |e: JSValue| {
            JSValue::Array(vec![
                JSValue::Array(vec![e]),
                JSValue::Number(0.0),
                JSValue::Number(0.0),
            ])
        };
        for bad in [
            // 属性の値が欠ける・名前が文字列でない・名前空間が数・要素が配列でない。
            wrap(JSValue::Array(vec![s(XHTML_NS), s("a"), s("href")])),
            wrap(JSValue::Array(vec![s(XHTML_NS), JSValue::Null])),
            wrap(JSValue::Array(vec![JSValue::Number(1.0), s("a")])),
            wrap(s("a")),
            JSValue::Array(vec![
                JSValue::Array(vec![]),
                JSValue::Number(0.5),
                JSValue::Number(0.0),
            ]),
            JSValue::Array(vec![JSValue::Array(vec![]), JSValue::Number(0.0)]),
            JSValue::Null,
        ] {
            assert_eq!(parse_inspected(bad), Err(DomError::Malformed));
        }
    }

    const XHTML_NS: &str = "http://www.w3.org/1999/xhtml";

    /// 検査のスクリプトは固定で、上限は整数から整形して渡す。木は prototype の getter で読む（T-3）。
    #[test]
    fn inspect_script_is_fixed_and_reads_through_prototype_getters() {
        let s = inspect_script();
        assert!(s.ends_with(&format!(
            "({MAX_INSPECT_ELEMENTS}, {MAX_INSPECT_DOM_FRAME_BYTES})"
        )));
        // 節点のプロパティを直に読まない（`n.firstChild` などは名前付きのプロパティ・改変した prototype に負ける）。
        for p in [
            "childNodes",
            "firstChild",
            "nextSibling",
            "parentNode",
            "nodeType",
            "namespaceURI",
            "localName",
            "attributes",
            "shadowRoot",
        ] {
            assert!(!s.contains(&format!(".{p}")), "{p}");
            assert!(p == "childNodes" || s.contains(&format!("\"{p}\"")), "{p}");
        }
    }

    /// TASK-135・`CDP-8`（設計 `cdp-element-screenshot.md`）: 測定の結果は見た目と要素に分け、決まりから外れる値は受けない。
    #[test]
    fn parses_measured_and_rejects_malformed() {
        let n = |v: &[f64]| JSValue::Array(v.iter().copied().map(JSValue::Number).collect());
        let style = |edges: JSValue| {
            let s = |v: &str| JSValue::String(v.to_owned());
            JSValue::Array(vec![s("block"), s("visible"), JSValue::Null, edges])
        };
        let wrap_sized = |style: JSValue, element: JSValue, size: JSValue| {
            JSValue::Array(vec![
                JSValue::Array(vec![style]),
                JSValue::Array(vec![element]),
                size,
            ])
        };
        let wrap = |style, element| wrap_sized(style, element, n(&[800.0, 2000.0]));
        let mut edges = [1.0; 12];
        edges[0] = -1.0;
        assert_eq!(
            parse_measured(wrap(style(n(&edges)), n(&[0.0, -1.5, 2.0, 3.0, 0.0]))),
            Ok(Measured {
                styles: vec![MeasuredStyle {
                    display: Some("block".to_owned()),
                    visibility: Some("visible".to_owned()),
                    cursor: None,
                    edges: Some(edges),
                }],
                elements: vec![MeasuredElement {
                    style: 0,
                    rect: Some([-1.5, 2.0, 3.0, 0.0]),
                }],
                scroll: None,
                document_size: Some([800.0, 2000.0]),
            })
        );
        // 文書の要素が無ければ大きさは無い（作らない）。
        let no_root = parse_measured(wrap_sized(style(JSValue::Null), n(&[0.0]), JSValue::Null));
        assert_eq!(no_root.map(|m| m.document_size), Ok(None));
        let mut negative_border = [0.0; 12];
        negative_border[4] = -1.0;
        let none = || style(JSValue::Null);
        for bad in [
            wrap(style(n(&negative_border)), n(&[0.0])),
            wrap(style(n(&[0.0; 11])), n(&[0.0])),
            wrap(n(&[0.0; 4]), n(&[0.0])),
            // 添字が範囲の外・小数、要素の長さ違い、負の幅、有限でない値。
            wrap(none(), n(&[1.0])),
            wrap(none(), n(&[0.5])),
            wrap(none(), n(&[0.0, 1.0])),
            wrap(none(), n(&[0.0, 0.0, 0.0, -1.0, 0.0])),
            wrap(none(), n(&[0.0, f64::NAN, 0.0, 1.0, 0.0])),
            // 文書の大きさの欠け・負・数の数の違い。
            JSValue::Array(vec![JSValue::Array(vec![]), JSValue::Array(vec![])]),
            wrap_sized(none(), n(&[0.0]), n(&[800.0, -1.0])),
            wrap_sized(none(), n(&[0.0]), n(&[800.0])),
            JSValue::Null,
        ] {
            assert_eq!(parse_measured(bad), Err(DomError::Malformed));
        }
        let big = HashMap::from([("tooLarge".to_owned(), JSValue::Boolean(true))]);
        assert_eq!(
            parse_measured(JSValue::Object(big)),
            Err(DomError::TooLarge)
        );
    }

    /// スクリプトは固定で、上限は整数から整形して渡す（ページ由来の値を含まない。確定条件 8）。
    #[test]
    fn script_is_fixed_and_passes_integer_limit() {
        let s = serialize_script();
        assert!(s.ends_with(&format!("({MAX_DOM_SNAPSHOT_HTML_BYTES})")));
        assert!(s.starts_with("(function(LIMIT){"));
    }
}
