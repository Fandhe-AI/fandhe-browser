//! 日本語のページの文字コード判定（`CORE-6`・TASK-115・MS-3）。
//!
//! 本文のバイト列は `encoding_rs` の `encode` で試験の中で作る。

use encoding_rs::{EUC_JP, Encoding, GBK, ISO_2022_JP, SHIFT_JIS, UTF_8};
use fandhe_browser_core::encoding::{DecodedHtml, EncodingDiagnostic, EncodingSource, decode_html};

const TEXT: &str = "こんにちは、日本語のページです。ｶﾀｶﾅ・①・髙";

/// `head` を入れた HTML を `encoding` で符号化する。
fn page(encoding: &'static Encoding, head: &str, text: &str) -> Vec<u8> {
    let html = format!("<html><head>{head}</head><body>{text}</body></html>");
    let (bytes, _, unmappable) = encoding.encode(&html);
    assert!(!unmappable, "{} で表せない文字がある", encoding.name());
    bytes.into_owned()
}

fn body_of(decoded: &DecodedHtml) -> &str {
    let text = decoded.text.split("<body>").nth(1).unwrap_or_default();
    text.split("</body>").next().unwrap_or_default()
}

fn summary(d: &DecodedHtml) -> (&str, &'static str, EncodingSource, &[EncodingDiagnostic]) {
    (
        body_of(d),
        d.info.encoding,
        d.info.source,
        d.info.diagnostics.as_slice(),
    )
}

/// `CORE-6`: `<meta charset>` の Shift_JIS（半角カナ・丸数字を含む）を読む。
#[test]
fn core_6_ja_shift_jis_meta_charset() {
    let d = decode_html(
        &page(SHIFT_JIS, r#"<meta charset="Shift_JIS">"#, TEXT),
        Some("text/html"),
    );
    assert_eq!(
        summary(&d),
        (TEXT, "Shift_JIS", EncodingSource::Meta, [].as_slice())
    );
}

/// `CORE-6`: `Content-Type` の charset の EUC-JP を読む。
#[test]
fn core_6_ja_euc_jp_content_type() {
    let text = "こんにちは、日本語のページです。ｶﾀｶﾅ";
    let d = decode_html(&page(EUC_JP, "", text), Some("text/html; charset=EUC-JP"));
    assert_eq!(
        summary(&d),
        (text, "EUC-JP", EncodingSource::ContentType, [].as_slice())
    );
}

/// `CORE-6`: `<meta http-equiv>` の ISO-2022-JP を読む（エスケープ列で切り替わる 7 ビットの文字コード）。
#[test]
fn core_6_ja_iso_2022_jp_meta_http_equiv() {
    let text = "こんにちは、日本語のページです。";
    let head = r#"<meta http-equiv="Content-Type" content="text/html; charset=ISO-2022-JP">"#;
    let body = page(ISO_2022_JP, head, text);
    assert!(
        body.windows(3).any(|w| w == b"\x1b$B"),
        "JIS X 0208 への切り替えが無い"
    );
    let d = decode_html(&body, None);
    assert_eq!(
        summary(&d),
        (text, "ISO-2022-JP", EncodingSource::Meta, [].as_slice())
    );
}

/// `CORE-6`: BOM 付き UTF-8 は `Content-Type`・`<meta>` の Shift_JIS より優先し、BOM を本文から除く。
#[test]
fn core_6_ja_utf8_bom_wins_over_declarations() {
    let body = [
        b"\xef\xbb\xbf".as_slice(),
        &page(UTF_8, r#"<meta charset="Shift_JIS">"#, TEXT),
    ]
    .concat();
    let d = decode_html(&body, Some("text/html; charset=Shift_JIS"));
    assert_eq!(
        summary(&d),
        (TEXT, "UTF-8", EncodingSource::Bom, [].as_slice())
    );
    assert!(d.text.starts_with("<html>"), "BOM が残っている");
}

/// `CORE-6`: `Content-Type`（EUC-JP）と `<meta>`（Shift_JIS）が食い違うと `Content-Type` を採る。
#[test]
fn core_6_ja_content_type_wins_over_meta() {
    let text = "こんにちは、日本語のページです。";
    let body = page(EUC_JP, r#"<meta charset="Shift_JIS">"#, text);
    let d = decode_html(&body, Some("text/html; charset=euc-jp"));
    assert_eq!(
        summary(&d),
        (text, "EUC-JP", EncodingSource::ContentType, [].as_slice())
    );
}

/// `CORE-6`: 宣言の無い日本語のページは UTF-8 で読む。
#[test]
fn core_6_ja_no_declaration_is_utf8() {
    let d = decode_html(&page(UTF_8, "<title>題名</title>", TEXT), Some("text/html"));
    assert_eq!(
        summary(&d),
        (TEXT, "UTF-8", EncodingSource::Default, [].as_slice())
    );
}

/// `CORE-6`: 宣言の無い Shift_JIS は UTF-8 として不正なバイトを U+FFFD にし、診断に残す（推定はしない）。
#[test]
fn core_6_ja_undeclared_shift_jis_is_reported_malformed() {
    let d = decode_html(&page(SHIFT_JIS, "", TEXT), None);
    assert_eq!(
        (
            d.info.encoding,
            d.info.source,
            d.info.diagnostics.as_slice()
        ),
        (
            "UTF-8",
            EncodingSource::Default,
            [EncodingDiagnostic::MalformedBytes].as_slice()
        )
    );
    assert!(body_of(&d).contains('\u{FFFD}'));
}

/// `CORE-6`: `<meta>` の GBK を読む。
#[test]
fn core_6_gbk_meta_charset() {
    let text = "你好，世界。中文页面";
    let d = decode_html(&page(GBK, "<meta charset=gbk>", text), None);
    assert_eq!(
        summary(&d),
        (text, "GBK", EncodingSource::Meta, [].as_slice())
    );
}

/// `CORE-6`: 先頭 1024 バイトの最後で終わる `<meta>` は採り、1024 バイト目の直後から始まる `<meta>` は採らない。
#[test]
fn core_6_ja_meta_prescan_window_boundary() {
    let meta = r#"<meta charset="Shift_JIS">"#;
    let prefix = "<html><head>".len();
    let cases = [
        (1024 - meta.len(), ("Shift_JIS", EncodingSource::Meta)),
        (1024, ("UTF-8", EncodingSource::Default)),
    ];
    for (start, expected) in cases {
        let body = page(
            SHIFT_JIS,
            &format!("{}{meta}", " ".repeat(start - prefix)),
            TEXT,
        );
        let at = body.windows(meta.len()).position(|w| w == meta.as_bytes());
        assert_eq!(at, Some(start));
        let d = decode_html(&body, None);
        assert_eq!((d.info.encoding, d.info.source), expected);
    }
}
