//! スクリーンショットの PNG エンコードと base64 化（Servo 非依存の純関数群）。
//!
//! 役割: `page::ServoHandler::screenshot` が Servo から得た RGBA 画素列を、stdio プロトコルの
//! `screenshot` 結果（`{format, width, height, data_base64}`）へ変換する層（`RENDER-3`・TASK-38.3・
//! #232。設計 §2.2・§2.4）。Servo を import しないので、単体テストだけで上限・エンコードを検証できる。
//!
//! 上限の方針（無制限確保による DoS を防ぐ）: 寸法は最大 [`MAX_DIMENSION`]、PNG は
//! [`MAX_PNG_BYTES`]（エンコード中の書き込みでも検査する）、base64 は確保の前に長さを計算して
//! 応答フレームの上限から逆算した値と比べる。超過は成功を装わず [`ScreenshotError`] で返す
//! （`REPAIR-3`）。v1 は一時ファイルを返さず base64 inline のみ（設計 §2.4）。
//! base64 は本体の厳密デコーダ（`host_renderer/base64.rs`）が受理する形式（標準アルファベット・
//! `=` パディング・改行なし）で出力する。

use std::io::{self, Write};
use std::time::Duration;

use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder};

use crate::server::{
    ErrorKind, MAX_SCREENSHOT_FRAME_BYTES, MAX_VIEWPORT_PIXELS, SCREENSHOT_TIMEOUT_MS,
    ScreenshotResult,
};

/// PNG バイト列の上限（16 MiB。設計 §2.4）。
pub(crate) const MAX_PNG_BYTES: usize = 16 * 1024 * 1024;
/// 画像の幅・高さの上限（スキーマ `ScreenshotResult.width/height` の maximum）。
pub(crate) const MAX_DIMENSION: u32 = 16_384;
/// `screenshot` の待機上限（20 秒。`RENDER-4`）。
pub(crate) const SCREENSHOT_TIMEOUT: Duration = Duration::from_millis(SCREENSHOT_TIMEOUT_MS);
/// 応答 JSON の外枠（`{"v":1,"id":..,"result":{..}}`）に見込む余裕バイト数。
const RESPONSE_ENVELOPE_RESERVE: usize = 256;
/// 上限超過を示す `io::Error` のメッセージ（エンコーダ越しに上限超過を見分けるための目印）。
const LIMIT_MESSAGE: &str = "png size limit exceeded";

/// スクリーンショット生成の失敗。上限の超過は `too_large`（切り詰めない。`RENDER-9`）、他は `internal`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) enum ScreenshotError {
    /// 寸法が 0・上限超過、または画素列の長さと一致しない。
    InvalidDimensions,
    /// PNG または base64 が上限を超えた。
    TooLarge,
    /// PNG エンコーダが失敗した。
    Encode,
}

impl ScreenshotError {
    /// プロトコルの `error.kind` への対応。
    pub(crate) fn kind(self) -> ErrorKind {
        match self {
            Self::TooLarge => ErrorKind::TooLarge,
            Self::InvalidDimensions | Self::Encode => ErrorKind::Internal,
        }
    }
}

/// 全ページ撮影の大きさ（`RENDER-9`・TASK-134・MS-12）。幅は描画の幅のまま、高さは文書の高さ（CSS px。倍率 1 のため
/// 画素と同じ）を切り上げ、描画の高さより低ければ描画の高さにする。高さ・総画素数が上限を超えたら `None`
/// （描画先を伸ばす前に断り、切り詰めない）。有限でない `doc_height` も `None`。
pub(crate) fn full_page_size(viewport: (u32, u32), doc_height: f64) -> Option<(u32, u32)> {
    let (width, min_height) = viewport;
    // `f64::max` は NaN を捨てるため、先に有限かを見る。
    let height = doc_height.ceil().max(f64::from(min_height));
    if !doc_height.is_finite() || height > f64::from(MAX_DIMENSION) {
        return None;
    }
    // 上の検査で 1..=16,384 に収まっているため切り捨ては起きない。
    let height = height as u32;
    (u64::from(width) * u64::from(height) <= MAX_VIEWPORT_PIXELS).then_some((width, height))
}

/// 要素の撮影の範囲（`RENDER-9`・TASK-134・MS-12）。描画先の高さを `canvas_height` にして撮り、`(x, y)` から
/// `width`x`height` を切り出す（画素。倍率 1 のため CSS px と同じ）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ElementClip {
    pub canvas_height: u32,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// 要素の境界ボックスか要求の `clip`。`(x, y, width, height)`（ビューポート相対の CSS px。`layout::parse_bounding_box`・
/// `request::clip_rect` で有限・幅と高さは 0 以上に検証済み）から撮影の範囲を決める。外側の画素まで含むよう端を整数へ丸める。スクロールしないため、描画先の左右・上へ
/// はみ出した部分は写らず、下へはみ出した部分は描画先を伸ばして写す（[`full_page_size`] と同じく幅は変えない）。
/// 大きさ 0、または写る部分が無ければ `not_actionable`（[`ErrorKind::EmptyElement`]）、伸ばす高さ・総画素数が上限を
/// 超えたら `too_large`（伸ばす前に断り、切り詰めない）。
pub(crate) fn element_clip(
    viewport: (u32, u32),
    rect: (f64, f64, f64, f64),
) -> Result<ElementClip, ErrorKind> {
    let (vw, vh) = viewport;
    let (x, y, w, h) = rect;
    let left = x.floor().max(0.0);
    let top = y.floor().max(0.0);
    let right = (x + w).ceil().min(f64::from(vw));
    let bottom = (y + h).ceil();
    if !(w > 0.0 && h > 0.0 && right > left && bottom > top) {
        return Err(ErrorKind::EmptyElement);
    }
    if bottom > f64::from(MAX_DIMENSION) {
        return Err(ErrorKind::TooLarge);
    }
    // ここまでで 0 <= left < right <= vw、0 <= top < bottom <= 16,384 のため切り捨ては起きない。
    let canvas_height = (bottom as u32).max(vh);
    if u64::from(vw) * u64::from(canvas_height) > MAX_VIEWPORT_PIXELS {
        return Err(ErrorKind::TooLarge);
    }
    Ok(ElementClip {
        canvas_height,
        x: left as u32,
        y: top as u32,
        width: (right - left) as u32,
        height: (bottom - top) as u32,
    })
}

/// 上限を超える書き込みを拒否する出力先（エンコード中の確保量を抑える）。
struct LimitedWriter {
    buf: Vec<u8>,
    limit: usize,
}

impl Write for LimitedWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.buf.len().saturating_add(data.len()) > self.limit {
            return Err(io::Error::other(LIMIT_MESSAGE));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// RGBA8 の画素列を PNG にエンコードする。
pub(crate) fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, ScreenshotError> {
    if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(ScreenshotError::InvalidDimensions);
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or(ScreenshotError::InvalidDimensions)?;
    if expected != rgba.len() {
        return Err(ScreenshotError::InvalidDimensions);
    }
    let mut sink = LimitedWriter {
        buf: Vec::new(),
        limit: MAX_PNG_BYTES,
    };
    match PngEncoder::new(&mut sink).write_image(rgba, width, height, ExtendedColorType::Rgba8) {
        Ok(()) => Ok(sink.buf),
        Err(image::ImageError::IoError(e)) if e.to_string() == LIMIT_MESSAGE => {
            Err(ScreenshotError::TooLarge)
        }
        Err(_) => Err(ScreenshotError::Encode),
    }
}

/// `n` バイトの base64（パディング付き）の長さ。オーバーフローなら `None`。
pub(crate) fn base64_encoded_len(n: usize) -> Option<usize> {
    n.div_ceil(3).checked_mul(4)
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn symbol(index: u32) -> char {
    ALPHABET
        .get((index & 0x3f) as usize)
        .map_or('A', |b| char::from(*b))
}

/// 標準アルファベット・`=` パディング・改行なしで base64 化する。
///
/// 出力長を確保の前に計算し、`max_len` を超えるなら `TooLarge`。
pub(crate) fn encode_base64(input: &[u8], max_len: usize) -> Result<String, ScreenshotError> {
    let len = base64_encoded_len(input.len()).ok_or(ScreenshotError::TooLarge)?;
    if len > max_len {
        return Err(ScreenshotError::TooLarge);
    }
    let mut out = String::with_capacity(len);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk.first().copied().unwrap_or(0));
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(symbol(n >> 18));
        out.push(symbol(n >> 12));
        out.push(if chunk.len() > 1 { symbol(n >> 6) } else { '=' });
        out.push(if chunk.len() > 2 { symbol(n) } else { '=' });
    }
    Ok(out)
}

/// RGBA 画素列から `screenshot` の結果（PNG の base64）を作る。
pub(crate) fn build_result(
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<ScreenshotResult, ScreenshotError> {
    let png = encode_png(width, height, rgba)?;
    if png.len() > MAX_PNG_BYTES {
        return Err(ScreenshotError::TooLarge);
    }
    let max_b64 = MAX_SCREENSHOT_FRAME_BYTES
        .checked_sub(RESPONSE_ENVELOPE_RESERVE)
        .ok_or(ScreenshotError::TooLarge)?;
    let data_base64 = encode_base64(&png, max_b64)?;
    Ok(ScreenshotResult {
        width,
        height,
        data_base64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 4x3 の合成画像。画素ごとに異なる既知の値を持つ。
    fn sample() -> Vec<u8> {
        let mut v = Vec::new();
        for y in 0..3u8 {
            for x in 0..4u8 {
                v.extend_from_slice(&[x * 60, y * 100, x * 10 + y, 255 - x]);
            }
        }
        v
    }

    fn decode_b64(s: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let mut acc = 0u32;
        let mut bits = 0;
        for c in s.bytes().filter(|c| *c != b'=') {
            let v = ALPHABET.iter().position(|a| *a == c).expect("alphabet") as u32;
            acc = (acc << 6) | v;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((acc >> bits) as u8);
                acc &= (1 << bits) - 1;
            }
        }
        out
    }

    /// RENDER-3: 出力は有効な PNG で、デコードすると入力の画素列と一致する。
    #[test]
    fn encode_png_roundtrips_pixels() {
        let rgba = sample();
        let png = encode_png(4, 3, &rgba).expect("encode");
        assert_eq!(&png[..8], &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]);
        let img = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
            .expect("decode")
            .to_rgba8();
        assert_eq!((img.width(), img.height()), (4, 3));
        assert_eq!(img.as_raw(), &rgba);
    }

    /// RENDER-3: 結果の寸法と base64 が PNG と対応する。
    #[test]
    fn build_result_matches_png() {
        let rgba = sample();
        let r = build_result(4, 3, &rgba).expect("result");
        assert_eq!((r.width, r.height), (4, 3));
        assert_eq!(decode_b64(&r.data_base64), encode_png(4, 3, &rgba).unwrap());
    }

    #[test]
    fn base64_matches_rfc4648_vectors() {
        for (i, o) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(encode_base64(i.as_bytes(), 100).unwrap(), o);
        }
    }

    #[test]
    fn base64_output_is_strict_for_all_byte_values() {
        let input: Vec<u8> = (0..=255u8).collect();
        let s = encode_base64(&input, 1000).unwrap();
        assert_eq!(s.len() % 4, 0);
        assert!(s.bytes().all(|c| ALPHABET.contains(&c) || c == b'='));
        assert!(!s.trim_end_matches('=').contains('='));
        assert_eq!(decode_b64(&s), input);
    }

    #[test]
    fn base64_len_and_limit_are_checked_before_allocation() {
        assert_eq!(base64_encoded_len(0), Some(0));
        assert_eq!(base64_encoded_len(1), Some(4));
        assert_eq!(base64_encoded_len(2), Some(4));
        assert_eq!(base64_encoded_len(3), Some(4));
        assert_eq!(base64_encoded_len(usize::MAX), None);
        assert_eq!(encode_base64(&[0; 3], 3), Err(ScreenshotError::TooLarge));
        assert!(encode_base64(&[0; 3], 4).is_ok());
    }

    #[test]
    fn invalid_dimensions_are_rejected() {
        let px = [0u8; 4];
        assert_eq!(
            encode_png(0, 1, &px),
            Err(ScreenshotError::InvalidDimensions)
        );
        assert_eq!(
            encode_png(1, 0, &px),
            Err(ScreenshotError::InvalidDimensions)
        );
        assert_eq!(
            encode_png(MAX_DIMENSION + 1, 1, &px),
            Err(ScreenshotError::InvalidDimensions)
        );
        assert_eq!(
            encode_png(2, 1, &px),
            Err(ScreenshotError::InvalidDimensions)
        );
    }

    #[test]
    fn limited_writer_enforces_limit() {
        let mut w = LimitedWriter {
            buf: Vec::new(),
            limit: 4,
        };
        assert_eq!(w.write(&[1, 2, 3, 4]).unwrap(), 4);
        assert!(w.write(&[5]).is_err());
        assert_eq!(w.buf, vec![1, 2, 3, 4]);
    }

    /// RENDER-9・TASK-134: 全ページの高さは切り上げ、描画の高さを下限にする。幅は描画の幅のまま。
    /// 高さ 16,384・総画素数 2^25 の上限ちょうどは通し、1 を超えたら `None`（伸ばす前に断る）。
    #[test]
    fn render9_full_page_size_checks_limits_before_resize() {
        assert_eq!(full_page_size((1280, 800), 3000.0), Some((1280, 3000)));
        assert_eq!(full_page_size((1280, 800), 2999.2), Some((1280, 3000)));
        assert_eq!(full_page_size((1280, 800), 0.0), Some((1280, 800)));
        assert_eq!(full_page_size((1280, 800), 640.0), Some((1280, 800)));
        assert_eq!(full_page_size((1280, 800), 16_384.0), Some((1280, 16_384)));
        assert_eq!(full_page_size((1280, 800), 16_384.5), None);
        assert_eq!(full_page_size((1280, 800), 36_000.0), None);
        assert_eq!(full_page_size((1280, 800), f64::INFINITY), None);
        assert_eq!(full_page_size((1280, 800), f64::NAN), None);
        // 総画素数: 2048 x 16,384 = 2^25 は通し、幅 2049 は超える。
        assert_eq!(full_page_size((2048, 800), 16_384.0), Some((2048, 16_384)));
        assert_eq!(full_page_size((2049, 800), 16_384.0), None);
    }

    /// RENDER-9・TASK-134: 要素の範囲は外側の画素まで丸め、下へはみ出す分だけ描画先を伸ばす。左右・上へはみ出た分は
    /// 切り、写る部分が無い・大きさ 0 は `not_actionable`、高さ・総画素数の上限超えは `too_large`（伸ばす前に断る）。
    #[test]
    fn render9_element_clip_rounds_out_and_checks_limits() {
        let clip = |r| element_clip((1280, 800), r);
        let ok = |canvas_height, x, y, width, height| {
            Ok(ElementClip {
                canvas_height,
                x,
                y,
                width,
                height,
            })
        };
        assert_eq!(clip((10.0, 20.0, 100.0, 50.0)), ok(800, 10, 20, 100, 50));
        assert_eq!(clip((10.5, 20.5, 100.0, 50.0)), ok(800, 10, 20, 101, 51));
        // 下へはみ出す: 描画先を要素の下端まで伸ばす。
        assert_eq!(
            clip((0.0, 700.0, 1280.0, 300.0)),
            ok(1000, 0, 700, 1280, 300)
        );
        // 左右・上へはみ出す: 描画先の中だけを切り出す。
        assert_eq!(clip((-50.0, -10.0, 100.0, 30.0)), ok(800, 0, 0, 50, 20));
        assert_eq!(clip((1200.0, 0.0, 200.0, 10.0)), ok(800, 1200, 0, 80, 10));
        for r in [
            (10.0, 20.0, 0.0, 50.0),
            (10.0, 20.0, 100.0, 0.0),
            (1280.0, 0.0, 10.0, 10.0),
            (-20.0, 0.0, 10.0, 10.0),
            (0.0, -20.0, 10.0, 10.0),
        ] {
            assert_eq!(clip(r), Err(ErrorKind::EmptyElement), "{r:?}");
        }
        assert_eq!(
            clip((0.0, 16_000.0, 10.0, 384.0)),
            ok(16_384, 0, 16_000, 10, 384)
        );
        assert_eq!(clip((0.0, 16_000.0, 10.0, 384.5)), Err(ErrorKind::TooLarge));
        assert_eq!(clip((0.0, 0.0, 10.0, f64::MAX)), Err(ErrorKind::TooLarge));
        // 総画素数: 2048 x 16,384 = 2^25 は通し、幅 2049 は超える。
        let tall = (0.0, 0.0, 10.0, 16_384.0);
        assert!(element_clip((2048, 800), tall).is_ok());
        assert_eq!(element_clip((2049, 800), tall), Err(ErrorKind::TooLarge));
    }

    /// RENDER-9・TASK-134: PNG・base64 の上限超過は `too_large`（`internal` と分ける）。他は `internal`。
    #[test]
    fn errors_map_to_kinds_and_timeout_is_20s() {
        assert_eq!(ScreenshotError::TooLarge.kind(), ErrorKind::TooLarge);
        for e in [ScreenshotError::InvalidDimensions, ScreenshotError::Encode] {
            assert_eq!(e.kind(), ErrorKind::Internal);
        }
        assert_eq!(SCREENSHOT_TIMEOUT, Duration::from_secs(20));
        assert_eq!(MAX_PNG_BYTES, 16_777_216);
    }
}
