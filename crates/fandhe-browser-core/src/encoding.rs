//! 取得した HTML の文字コードを決めて UTF-8 の文字列にする（`CORE-6`・TASK-115・MS-3）。
//!
//! 優先順は BOM → `Content-Type` の `charset` → 先頭 1024 バイトの `<meta>` の事前走査 → UTF-8（WHATWG Encoding）。
//! 事前走査は WHATWG HTML の prescan を簡略化したもので、`<meta>` 以外のタグは次の `>` まで読み飛ばす。
//! 入力の大きさは呼び出し元が上限を持つ（`fetch` は `FetchOptions::max_body_bytes`）。出力は入力の最大 3 倍。

use encoding_rs::{Encoding, UTF_8, WINDOWS_1252, X_USER_DEFINED};

/// `<meta>` を探す範囲（WHATWG HTML の prescan と同じ）。
const PRESCAN_BYTES: usize = 1024;

/// 文字コードを何から決めたか。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum EncodingSource {
    /// 本文先頭の BOM。
    Bom,
    /// 応答の `Content-Type` の `charset`。
    ContentType,
    /// 本文先頭の `<meta charset>`・`<meta http-equiv="Content-Type">`。
    Meta,
    /// 宣言が無い（または使えない）ため既定の UTF-8。
    Default,
}

/// 判定・変換で起きた、黙って成功を装わないための診断。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum EncodingDiagnostic {
    /// 宣言された charset 名が分からないため無視した（値は外部入力のため持たない）。
    UnknownLabel {
        /// 宣言の出どころ（`ContentType` か `Meta`）。
        source: EncodingSource,
    },
    /// 宣言の文字コードでは不正なバイトがあり、UTF-8 としては正しいため UTF-8 に切り替えた。
    DeclaredMismatch {
        /// 宣言されていた文字コードの名前。
        declared: &'static str,
    },
    /// 採用した文字コードで不正なバイトがあり、U+FFFD に置き換えた。
    MalformedBytes,
}

/// 採用した文字コードと、その根拠・診断。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DecodeInfo {
    /// 採用した文字コードの WHATWG 名（例: `Shift_JIS`）。
    pub encoding: &'static str,
    /// 文字コードを決めた手がかりの出どころ。`DeclaredMismatch` で UTF-8 に切り替えても宣言の出どころのまま。
    pub source: EncodingSource,
    /// 起きた診断（出どころごとに高々 1 件）。
    pub diagnostics: Vec<EncodingDiagnostic>,
}

/// [`decode_html`] の結果。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DecodedHtml {
    /// UTF-8 に変換した本文（BOM は除く）。
    pub text: String,
    /// 採用した文字コードと診断。
    pub info: DecodeInfo,
}

/// HTML の本文を、`content_type`（応答の `Content-Type` 生値）と本文から決めた文字コードで UTF-8 にする。
///
/// - 宣言（BOM 以外）の文字コードで不正なバイトがあり、UTF-8 としては正しいなら UTF-8 を採る
/// - 不明な charset 名は無視して次の手がかりへ進む
pub fn decode_html(body: &[u8], content_type: Option<&str>) -> DecodedHtml {
    let mut diagnostics = Vec::new();
    if let Some((encoding, bom_len)) = Encoding::for_bom(body) {
        let rest = body.get(bom_len..).unwrap_or_default();
        return finish(encoding, EncodingSource::Bom, rest, diagnostics);
    }
    let (encoding, source) = content_type
        .and_then(|c| {
            declared(
                charset_param(c).as_deref(),
                EncodingSource::ContentType,
                &mut diagnostics,
            )
        })
        .map(|e| (e, EncodingSource::ContentType))
        .or_else(|| prescan(body, &mut diagnostics).map(|e| (e, EncodingSource::Meta)))
        .unwrap_or((UTF_8, EncodingSource::Default));
    finish(encoding, source, body, diagnostics)
}

/// 宣言された名前を文字コードにする。不明なら診断を残して `None`。
fn declared(
    label: Option<&[u8]>,
    source: EncodingSource,
    diagnostics: &mut Vec<EncodingDiagnostic>,
) -> Option<&'static Encoding> {
    let encoding = Encoding::for_label(label?);
    let unknown = EncodingDiagnostic::UnknownLabel { source };
    if encoding.is_none() && !diagnostics.contains(&unknown) {
        diagnostics.push(unknown);
    }
    encoding
}

fn finish(
    encoding: &'static Encoding,
    source: EncodingSource,
    bytes: &[u8],
    mut diagnostics: Vec<EncodingDiagnostic>,
) -> DecodedHtml {
    let (text, had_errors) = encoding.decode_without_bom_handling(bytes);
    let mut chosen = encoding;
    let mut text = text.into_owned();
    if had_errors {
        let utf8 = (source != EncodingSource::Bom && encoding != UTF_8)
            .then(|| UTF_8.decode_without_bom_handling_and_without_replacement(bytes))
            .flatten();
        if let Some(utf8) = utf8 {
            diagnostics.push(EncodingDiagnostic::DeclaredMismatch {
                declared: encoding.name(),
            });
            chosen = UTF_8;
            text = utf8.into_owned();
        } else {
            diagnostics.push(EncodingDiagnostic::MalformedBytes);
        }
    }
    DecodedHtml {
        text,
        info: DecodeInfo {
            encoding: chosen.name(),
            source,
            diagnostics,
        },
    }
}

/// `Content-Type` の最初の `charset` 引数の値を取り出す（WHATWG MIME Sniffing の引数の解析）。
///
/// 引用符の中の `;`・`=` は区切りにせず、`\` の次の 1 文字はそのまま値に入れる。
fn charset_param(content_type: &str) -> Option<Vec<u8>> {
    let bytes = content_type.as_bytes();
    // 不変条件: `rest` は `;` で始まるか空。
    let mut rest = bytes.get(bytes.iter().position(|b| *b == b';')?..)?;
    while !rest.is_empty() {
        rest = trim_start(rest.get(1..)?);
        let name_end = rest
            .iter()
            .position(|b| b";=".contains(b))
            .unwrap_or(rest.len());
        let name = rest.get(..name_end)?;
        rest = rest.get(name_end..)?;
        if rest.first() != Some(&b'=') {
            continue;
        }
        rest = rest.get(1..)?;
        let value = if rest.first() == Some(&b'"') {
            let mut value = Vec::new();
            let mut j = 1;
            while let Some(&b) = rest.get(j) {
                j += 1;
                match b {
                    b'"' => break,
                    b'\\' => {
                        value.push(rest.get(j).copied().unwrap_or(b'\\'));
                        j += 1;
                    }
                    _ => value.push(b),
                }
            }
            rest = rest.get(j.min(rest.len())..)?;
            value
        } else {
            let end = rest.iter().position(|b| *b == b';').unwrap_or(rest.len());
            trim_end(rest.get(..end)?).to_vec()
        };
        rest = rest.get(rest.iter().position(|b| *b == b';').unwrap_or(rest.len())..)?;
        if name.eq_ignore_ascii_case(b"charset") {
            return Some(value);
        }
    }
    None
}

/// 先頭 [`PRESCAN_BYTES`] から `<meta>` の宣言を探す（WHATWG HTML の prescan の簡略版）。
fn prescan(body: &[u8], diagnostics: &mut Vec<EncodingDiagnostic>) -> Option<&'static Encoding> {
    let head = body.get(..PRESCAN_BYTES).unwrap_or(body);
    let mut i = 0;
    while let Some(rest) = head.get(i..).filter(|r| !r.is_empty()) {
        if rest.starts_with(b"<!--") {
            i += find(rest.get(2..)?, b"-->")? + 5;
        } else if starts_with_ci(rest, b"<meta")
            && rest
                .get(5)
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b'/')
        {
            let (attrs, len) = attributes(rest.get(5..)?);
            i += 5 + len;
            let label = meta_charset(&attrs);
            if let Some(e) =
                label.and_then(|l| declared(Some(l), EncodingSource::Meta, diagnostics))
            {
                // UTF-16 の宣言は ASCII 互換でないため UTF-8 と読む（WHATWG HTML）。
                return Some(match e.name() {
                    "UTF-16LE" | "UTF-16BE" => UTF_8,
                    _ if e == X_USER_DEFINED => WINDOWS_1252,
                    _ => e,
                });
            }
        } else if tag_start(rest) {
            // 属性値の引用符の中の `>`・`<meta` を宣言と取り違えないよう、属性を読んで読み飛ばす。
            let name_start = if rest.get(1) == Some(&b'/') { 2 } else { 1 };
            let name_end = name_start
                + rest
                    .get(name_start..)?
                    .iter()
                    .position(|b| b.is_ascii_whitespace() || b"/>".contains(b))?;
            i += name_end + attributes(rest.get(name_end..)?).1;
        } else if rest.first() == Some(&b'<') && rest.get(1).is_some_and(|b| b"!/?".contains(b)) {
            i += find(rest, b">")? + 1;
        } else {
            i += 1;
        }
    }
    None
}

/// `<meta>` の属性から charset 名を取り出す。`content` 由来は `http-equiv="content-type"` があるときだけ使う。
fn meta_charset<'a>(attrs: &[Attribute<'a>]) -> Option<&'a [u8]> {
    let value = |name: &[u8]| attrs.iter().find(|(n, _)| n == name).map(|(_, v)| *v);
    if let Some(charset) = value(b"charset") {
        return Some(charset);
    }
    let pragma = value(b"http-equiv").is_some_and(|v| v.eq_ignore_ascii_case(b"content-type"));
    value(b"content")
        .filter(|_| pragma)
        .and_then(content_charset)
}

/// `content="text/html; charset=..."` から charset 名を取り出す（WHATWG HTML の抽出の簡略版）。
fn content_charset(content: &[u8]) -> Option<&[u8]> {
    let lower = content.to_ascii_lowercase();
    let at = find(&lower, b"charset")? + 7;
    let rest = trim_start(content.get(at..)?).strip_prefix(b"=")?;
    let rest = trim_start(rest);
    match rest.first() {
        Some(&q @ (b'"' | b'\'')) => {
            let inner = rest.get(1..)?;
            inner.get(..inner.iter().position(|b| *b == q)?)
        }
        _ => {
            let end = rest
                .iter()
                .position(|b| b.is_ascii_whitespace() || *b == b';');
            rest.get(..end.unwrap_or(rest.len()))
        }
    }
}

/// 属性の小文字の名前と値。
type Attribute<'a> = (Vec<u8>, &'a [u8]);

/// タグ名の後ろから `>` までの属性を読む。戻り値は（属性、読んだバイト数）。
fn attributes(bytes: &[u8]) -> (Vec<Attribute<'_>>, usize) {
    let mut attrs = Vec::new();
    let mut i = 0;
    loop {
        while bytes
            .get(i)
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'/')
        {
            i += 1;
        }
        match bytes.get(i) {
            None => return (attrs, i),
            Some(b'>') => return (attrs, i + 1),
            Some(_) => {}
        }
        let start = i;
        while bytes
            .get(i)
            .is_some_and(|b| !b.is_ascii_whitespace() && !b"=/>".contains(b))
        {
            i += 1;
        }
        let name = bytes.get(start..i).unwrap_or_default().to_ascii_lowercase();
        while bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
            i += 1;
        }
        let mut value: &[u8] = &[];
        if bytes.get(i) == Some(&b'=') {
            i += 1;
            while bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
                i += 1;
            }
            let (start, end, next) = match bytes.get(i) {
                Some(&q @ (b'"' | b'\'')) => {
                    let close = bytes
                        .get(i + 1..)
                        .and_then(|r| r.iter().position(|b| *b == q));
                    match close {
                        Some(len) => (i + 1, i + 1 + len, i + 2 + len),
                        None => return (attrs, bytes.len()),
                    }
                }
                _ => {
                    let len = bytes
                        .get(i..)
                        .unwrap_or_default()
                        .iter()
                        .position(|b| b.is_ascii_whitespace() || *b == b'>');
                    let end = len.map_or(bytes.len(), |l| i + l);
                    (i, end, end)
                }
            };
            value = bytes.get(start..end).unwrap_or_default();
            i = next;
        }
        if attrs.iter().all(|(n, _)| *n != name) {
            attrs.push((name, value));
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn starts_with_ci(bytes: &[u8], prefix: &[u8]) -> bool {
    bytes
        .get(..prefix.len())
        .is_some_and(|b| b.eq_ignore_ascii_case(prefix))
}

/// `<` に英字か `</` に英字が続く、開始・終了タグの始まりか。
fn tag_start(bytes: &[u8]) -> bool {
    let name = match bytes {
        [b'<', b'/', rest @ ..] | [b'<', rest @ ..] => rest,
        _ => return false,
    };
    name.first().is_some_and(u8::is_ascii_alphabetic)
}

fn trim_end(bytes: &[u8]) -> &[u8] {
    let end = bytes
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(0, |p| p + 1);
    bytes.get(..end).unwrap_or_default()
}

fn trim_start(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    bytes.get(start..).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 「日本語」の Shift_JIS・EUC-JP・UTF-8 のバイト列。
    const SJIS: &[u8] = b"\x93\xfa\x96\x7b\x8c\xea";
    const EUC: &[u8] = b"\xc6\xfc\xcb\xdc\xb8\xec";
    const UTF8: &[u8] = "日本語".as_bytes();

    fn page(head: &str, text: &[u8]) -> Vec<u8> {
        [
            format!("<html><head>{head}</head><body>").as_bytes(),
            text,
            b"</body></html>",
        ]
        .concat()
    }

    fn body_of(decoded: &DecodedHtml) -> &str {
        let text = decoded.text.split("<body>").nth(1).unwrap_or_default();
        text.split("</body>").next().unwrap_or_default()
    }

    /// `CORE-6`: `Content-Type` の charset で Shift_JIS を読む。
    #[test]
    fn core_6_content_type_charset_decodes_shift_jis() {
        let d = decode_html(&page("", SJIS), Some("text/html; charset=\"Shift_JIS\""));
        assert_eq!(
            (body_of(&d), d.info.encoding, d.info.source),
            ("日本語", "Shift_JIS", EncodingSource::ContentType)
        );
        assert_eq!(d.info.diagnostics, []);
    }

    /// `CORE-6`: `<meta charset>` と `<meta http-equiv>` で読む。コメントの中の宣言は無視する。
    #[test]
    fn core_6_meta_declarations_decode_euc_jp_and_shift_jis() {
        let head = r#"<!-- <meta charset="shift_jis"> --><meta charset='euc-jp'>"#;
        let d = decode_html(&page(head, EUC), Some("text/html"));
        assert_eq!(
            (body_of(&d), d.info.encoding, d.info.source),
            ("日本語", "EUC-JP", EncodingSource::Meta)
        );
        let head = r#"<meta http-equiv="Content-Type" content="text/html; charset=Shift_JIS">"#;
        let d = decode_html(&page(head, SJIS), None);
        assert_eq!((body_of(&d), d.info.encoding), ("日本語", "Shift_JIS"));
    }

    /// `CORE-6`: `Content-Type` の引用符の中の `;charset=` は引数にしない。引用符の中の `\` の次は値に入れる。
    #[test]
    fn core_6_content_type_quoted_params_are_not_split() {
        let ct = r#"text/html; note=";charset=windows-1252;"; charset=UTF-8"#;
        let d = decode_html(&page("", UTF8), Some(ct));
        assert_eq!(
            (body_of(&d), d.info.encoding, d.info.source),
            ("日本語", "UTF-8", EncodingSource::ContentType)
        );
        let d = decode_html(
            &page("", SJIS),
            Some(r#"text/html;charset="shift\_jis" ; x=1"#),
        );
        assert_eq!((body_of(&d), d.info.encoding), ("日本語", "Shift_JIS"));
    }

    /// `CORE-6`: ほかのタグの属性値の中の `<meta>` は宣言にしない。
    #[test]
    fn core_6_meta_inside_attribute_value_is_ignored() {
        let head = "<div title='><meta charset=windows-1252>'></div>";
        let d = decode_html(&page(head, UTF8), None);
        assert_eq!(
            (body_of(&d), d.info.encoding, d.info.source),
            ("日本語", "UTF-8", EncodingSource::Default)
        );
        // `/` で区切った属性も読む（#1945）。
        let head = "<div/title='><meta charset=windows-1252>'>";
        let d = decode_html(&page(head, UTF8), None);
        assert_eq!(
            (body_of(&d), d.info.encoding, d.info.source),
            ("日本語", "UTF-8", EncodingSource::Default)
        );
        let head = "<div title='>'><meta charset=euc-jp>";
        let d = decode_html(&page(head, EUC), None);
        assert_eq!((body_of(&d), d.info.encoding), ("日本語", "EUC-JP"));
    }

    /// `CORE-6`: BOM は `Content-Type` より優先し、本文から除く。
    #[test]
    fn core_6_bom_wins_over_content_type() {
        let body = [b"\xef\xbb\xbf".as_slice(), UTF8].concat();
        let d = decode_html(&body, Some("text/html; charset=Shift_JIS"));
        assert_eq!(
            (d.text.as_str(), d.info.encoding, d.info.source),
            ("日本語", "UTF-8", EncodingSource::Bom)
        );
    }

    /// `CORE-6`: 不明な charset 名は無視して UTF-8 にし、診断に残す。
    #[test]
    fn core_6_unknown_label_falls_back_to_utf8_with_diagnostic() {
        let d = decode_html(
            &page(r#"<meta charset="no-such">"#, UTF8),
            Some("text/html; charset=bogus"),
        );
        assert_eq!(
            (body_of(&d), d.info.encoding, d.info.source),
            ("日本語", "UTF-8", EncodingSource::Default)
        );
        assert_eq!(
            d.info.diagnostics,
            [
                EncodingDiagnostic::UnknownLabel {
                    source: EncodingSource::ContentType
                },
                EncodingDiagnostic::UnknownLabel {
                    source: EncodingSource::Meta
                },
            ]
        );
    }

    /// `CORE-6`: 宣言と実体が食い違い、UTF-8 として正しければ UTF-8 にして診断に残す。どちらでも不正なら宣言のまま置き換える。
    #[test]
    fn core_6_declared_mismatch_and_malformed_bytes_are_reported() {
        let d = decode_html(&page("", UTF8), Some("text/html; charset=euc-jp"));
        assert_eq!((body_of(&d), d.info.encoding), ("日本語", "UTF-8"));
        assert_eq!(
            d.info.diagnostics,
            [EncodingDiagnostic::DeclaredMismatch { declared: "EUC-JP" }]
        );
        let d = decode_html(&page("", b"\xff"), None);
        assert_eq!(
            (body_of(&d), d.info.diagnostics.as_slice()),
            ("\u{FFFD}", [EncodingDiagnostic::MalformedBytes].as_slice())
        );
    }

    /// `CORE-6`: 先頭 1024 バイトより後ろの `<meta>` は見ない。
    #[test]
    fn core_6_meta_after_prescan_window_is_ignored() {
        let head = format!("{}<meta charset=shift_jis>", " ".repeat(PRESCAN_BYTES));
        let d = decode_html(&page(&head, b"ok"), None);
        assert_eq!(
            (d.info.encoding, d.info.source),
            ("UTF-8", EncodingSource::Default)
        );
    }
}
