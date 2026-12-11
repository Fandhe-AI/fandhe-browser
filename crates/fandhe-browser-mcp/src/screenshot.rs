//! screenshot ツールの要求と応答の解釈（`AISNAP-19`・`RENDER-9`・TASK-134・MS-12）。
//!
//! `server.rs` の screenshot ハンドラから呼ばれる純関数群。ホストへの送信は `host.rs` が担う。
//! ホスト（ai crate）の `POST /ai/screenshot` へ `{"full_page": bool}` を送り、成功応答
//! `{"ok": true, "generation", "data": <PNG の base64>}` を MCP の画像へ写す。
//!
//! 撮れるかどうかはホストが決める（伏せる `input` は空で描き、伏せる `textarea`・`select` のある文書・操作モードは 409 `redacted`）。ここは判定を緩めず、
//! 宛先・URL を受ける引数も持たない。画像はデコードせず base64 のまま渡し、確かめるのは大きさと PNG の頭だけ。

use rmcp::serde_json::{self, Value, json};

use crate::navigate::host_code;

/// `POST /ai/screenshot` のパス。
pub(crate) const SCREENSHOT_PATH: &str = "/ai/screenshot";
/// 応答全体の読み取り上限。4 MiB。`host.rs` はこれを超えた時点で読むのをやめるため、確保はこの大きさで止まる。
///
/// 結果は MCP の 1 メッセージ（stdio の 1 行）でクライアントへ渡る。本 crate が受ける 1 メッセージの上限
/// （`limit::MAX_MESSAGE_BYTES`）を目安に、出す側も同じ大きさに収める。超える画像（長いページなど）は断る。
pub(crate) const MAX_SCREENSHOT_RESPONSE_BYTES: usize = crate::limit::MAX_MESSAGE_BYTES;
/// 画像の base64 の長さの上限。応答の上限から、包み（HTTP のヘッダ・JSON-RPC・text の結果）の分の 4 KiB を引く。
pub(crate) const MAX_IMAGE_BASE64_BYTES: usize = MAX_SCREENSHOT_RESPONSE_BYTES - 4 * 1024;
/// 画像の幅・高さの上限（px）。描画ホストの `MAX_IMAGE_DIM`（render の `protocol.rs`）と同じ値。
///
/// 小さな PNG でも頭に大きな幅・高さを書けば、受け取る側のデコードで幅 × 高さ分の確保が起きる。
/// ホストはこれを超える画像を作らないため、超えたら渡さずに断る。PLUG-1 で render へ依存できず値を写す。
pub(crate) const MAX_IMAGE_DIM: u32 = 16_384;
/// 画像の画素数の上限。描画ホストの `MAX_VIEWPORT_PIXELS`（render の `protocol.rs`）と同じ値。
pub(crate) const MAX_IMAGE_PIXELS: u64 = 33_554_432;

/// PNG の頭（シグネチャ 8 バイト・IHDR の長さ 4 バイト・種別 4 バイト・幅 4 バイト・高さ 4 バイト）。
const PNG_HEAD_BYTES: usize = 24;
const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
const IHDR_HEAD: [u8; 8] = [0, 0, 0, 13, b'I', b'H', b'D', b'R'];

/// ホスト応答の解釈結果。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ScreenshotOutcome {
    /// 撮れた画像。`data` は PNG の base64（検査済み）、幅・高さは PNG の頭から読んだ値。
    Success {
        generation: u64,
        data: String,
        width: u32,
        height: u32,
    },
    /// 応答・画像が上限を超えた（[`MAX_SCREENSHOT_RESPONSE_BYTES`]・[`MAX_IMAGE_BASE64_BYTES`]・幅・高さ・画素数）。
    TooLarge,
    /// ホストの失敗応答か、形の違う応答。`code` はホストの安全な `code` だけ。
    Failure { status: u16, code: Option<String> },
}

/// ホストへ送る JSON 本文を生成する。
pub(crate) fn request_body(full_page: bool) -> Vec<u8> {
    json!({ "full_page": full_page }).to_string().into_bytes()
}

/// ホスト応答を解釈する（`AISNAP-19`・`RENDER-9`・TASK-134・MS-12）。
///
/// - 成功: 2xx・`ok == true`・`generation` が整数・`data` が上限内の正しい base64 で、PNG の頭の幅・高さが上限内
/// - 上限超え: [`ScreenshotOutcome::TooLarge`]。長さ・頭は base64 全体をデコードする前に見る
/// - それ以外: [`ScreenshotOutcome::Failure`]（fail-closed）。ホスト本文の自由文は流さない
pub(crate) fn interpret(status: u16, body: &[u8]) -> ScreenshotOutcome {
    let parsed: Option<Value> = serde_json::from_slice(body).ok();
    let failure = |v: Option<&Value>| ScreenshotOutcome::Failure {
        status,
        code: v.and_then(host_code),
    };
    let Some(v) = parsed.as_ref() else {
        return failure(None);
    };
    if !(200..300).contains(&status) || v.get("ok").and_then(Value::as_bool) != Some(true) {
        return failure(Some(v));
    }
    let (Some(generation), Some(data)) = (
        v.get("generation").and_then(Value::as_u64),
        v.get("data").and_then(Value::as_str),
    ) else {
        return failure(None);
    };
    if data.len() > MAX_IMAGE_BASE64_BYTES {
        return ScreenshotOutcome::TooLarge;
    }
    let Some((width, height)) = is_base64(data).then(|| png_size(data)).flatten() else {
        return failure(None);
    };
    if width > MAX_IMAGE_DIM
        || height > MAX_IMAGE_DIM
        || u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS
    {
        return ScreenshotOutcome::TooLarge;
    }
    ScreenshotOutcome::Success {
        generation,
        data: data.to_owned(),
        width,
        height,
    }
}

/// 標準の base64（RFC 4648 §4・パディングあり）として正しいか。デコードはしない。
fn is_base64(s: &str) -> bool {
    let b = s.as_bytes();
    let body = b
        .strip_suffix(b"==")
        .or_else(|| b.strip_suffix(b"="))
        .unwrap_or(b);
    !b.is_empty()
        && b.len().is_multiple_of(4)
        && body
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == b'+' || *c == b'/')
}

/// base64 の先頭だけをデコードし、PNG の IHDR の幅・高さ（どちらも 1 以上）を返す。PNG でなければ `None`。
fn png_size(b64: &str) -> Option<(u32, u32)> {
    let head = decode_head(b64.as_bytes().get(..PNG_HEAD_BYTES / 3 * 4)?)?;
    if head.get(..8)? != PNG_SIGNATURE || head.get(8..16)? != IHDR_HEAD {
        return None;
    }
    let be = |r: std::ops::Range<usize>| Some(u32::from_be_bytes(head.get(r)?.try_into().ok()?));
    let (w, h) = (be(16..20)?, be(20..24)?);
    (w > 0 && h > 0).then_some((w, h))
}

/// パディングを含まない base64（長さは 4 の倍数）をデコードする。PNG の頭の 32 文字だけに使う。
fn decode_head(s: &[u8]) -> Option<[u8; PNG_HEAD_BYTES]> {
    let sextet = |c: u8| -> Option<u32> {
        Some(u32::from(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        }))
    };
    let mut out = [0u8; PNG_HEAD_BYTES];
    for (quad, dst) in s.as_chunks::<4>().0.iter().zip(out.as_chunks_mut::<3>().0) {
        let n = quad
            .iter()
            .try_fold(0u32, |acc, &c| Some((acc << 6) | sextet(c)?))?;
        dst.copy_from_slice(n.to_be_bytes().get(1..)?);
    }
    Some(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// 幅・高さを頭に持つ PNG（IHDR 以降は試験に要らないため省く）の標準 base64。
    pub(crate) fn png_b64(width: u32, height: u32) -> String {
        let mut png = PNG_SIGNATURE.to_vec();
        png.extend_from_slice(&IHDR_HEAD);
        png.extend_from_slice(&width.to_be_bytes());
        png.extend_from_slice(&height.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0, 0xde, 0xad, 0xbe]);
        encode(&png)
    }

    fn encode(data: &[u8]) -> String {
        const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for c in data.chunks(3) {
            let n = c.iter().fold(0u32, |a, &b| (a << 8) | u32::from(b)) << (8 * (3 - c.len()));
            for i in 0..4 {
                let ch = if i <= c.len() {
                    A[((n >> (18 - 6 * i)) & 63) as usize] as char
                } else {
                    '='
                };
                out.push(ch);
            }
        }
        out
    }

    fn ok_body(data: &str) -> Vec<u8> {
        json!({ "ok": true, "generation": 7, "data": data })
            .to_string()
            .into_bytes()
    }

    fn fail(status: u16, code: Option<&str>) -> ScreenshotOutcome {
        ScreenshotOutcome::Failure {
            status,
            code: code.map(str::to_owned),
        }
    }

    /// AISNAP-19 / RENDER-9 / TASK-134: 本文は full_page だけを持つ。
    #[test]
    fn aisnap19_request_body_shape() {
        assert_eq!(request_body(false), br#"{"full_page":false}"#);
        assert_eq!(request_body(true), br#"{"full_page":true}"#);
    }

    /// AISNAP-19 / RENDER-9 / TASK-134: 撮れた画像は base64 のまま渡し、PNG の頭の幅・高さを返す。
    #[test]
    fn aisnap19_interpret_success_reads_width_and_height() {
        let data = png_b64(1280, 720);
        assert_eq!(
            interpret(200, &ok_body(&data)),
            ScreenshotOutcome::Success {
                generation: 7,
                data,
                width: 1280,
                height: 720,
            }
        );
        let edge = png_b64(MAX_IMAGE_DIM, MAX_IMAGE_PIXELS as u32 / MAX_IMAGE_DIM);
        assert!(matches!(
            interpret(200, &ok_body(&edge)),
            ScreenshotOutcome::Success {
                width: 16_384,
                height: 2_048,
                ..
            }
        ));
    }

    /// AISNAP-19 / TASK-134: 断る応答は code だけを残し、本文の自由文は流さない。
    #[test]
    fn aisnap19_interpret_host_refusal_keeps_code_only() {
        let redacted = br#"{"code":"redacted","message":"page cannot be captured because it may show redacted content"}"#;
        assert_eq!(interpret(409, redacted), fail(409, Some("redacted")));
        for code in [
            "no_navigation",
            "stale",
            "session_lost",
            "rendering_disabled",
        ] {
            let body = json!({ "code": code, "message": "SECRET" }).to_string();
            assert_eq!(interpret(409, body.as_bytes()), fail(409, Some(code)));
        }
        let failed = br#"{"code":"capture_failed","message":"x"}"#;
        assert_eq!(interpret(502, failed), fail(502, Some("capture_failed")));
        // 2xx 以外は ok が真でも成功にしない。
        assert_eq!(interpret(500, &ok_body(&png_b64(1, 1))), fail(500, None));
    }

    /// AISNAP-19 / TASK-134: 形の違う応答・base64 でない・PNG でない・幅や高さが 0 は失敗。
    #[test]
    fn aisnap19_interpret_malformed_is_failure() {
        let not_png = encode(&[0u8; 32]);
        let zero = png_b64(0, 10);
        let bad_b64 = format!("{}*", &png_b64(1, 1)[1..]);
        for body in [
            b"not json".to_vec(),
            br#"{"ok":true,"generation":"7","data":"AAAA"}"#.to_vec(),
            br#"{"ok":true,"generation":7}"#.to_vec(),
            br#"{"ok":false,"generation":7,"data":"AAAA"}"#.to_vec(),
            ok_body(""),
            ok_body("AAAA"),
            ok_body(&not_png),
            ok_body(&zero),
            ok_body(&bad_b64),
            ok_body(&png_b64(1, 1).replace('=', "")),
        ] {
            assert_eq!(interpret(200, &body), fail(200, None));
        }
    }

    /// AISNAP-19 / RENDER-9 / TASK-134: 上限ちょうどの base64 は通る。
    #[test]
    fn aisnap19_interpret_accepts_base64_at_limit() {
        let head = &png_b64(1, 1)[..PNG_HEAD_BYTES / 3 * 4];
        let data = format!("{head}{}", "A".repeat(MAX_IMAGE_BASE64_BYTES - head.len()));
        assert!(matches!(
            interpret(200, &ok_body(&data)),
            ScreenshotOutcome::Success {
                width: 1,
                height: 1,
                ..
            }
        ));
    }

    /// AISNAP-19 / RENDER-9 / TASK-134: 上限を超える base64・幅・高さ・画素数は、デコードせずに TooLarge。
    #[test]
    fn aisnap19_interpret_rejects_oversized_image() {
        // 長さだけで断る（中身は base64 として不正でも、全体を見る前に止まる）。
        let long = "!".repeat(MAX_IMAGE_BASE64_BYTES + 1);
        assert_eq!(interpret(200, &ok_body(&long)), ScreenshotOutcome::TooLarge);
        for (w, h) in [
            (MAX_IMAGE_DIM + 1, 1),
            (1, MAX_IMAGE_DIM + 1),
            (MAX_IMAGE_DIM, MAX_IMAGE_PIXELS as u32 / MAX_IMAGE_DIM + 1),
            (u32::MAX, u32::MAX),
        ] {
            let body = ok_body(&png_b64(w, h));
            assert_eq!(
                interpret(200, &body),
                ScreenshotOutcome::TooLarge,
                "{w}x{h}"
            );
        }
    }
}
