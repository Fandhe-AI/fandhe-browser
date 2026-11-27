//! バイト列の base64 符号化（RFC 4648 §4。標準の文字表・`=` の詰め物つき・改行なし。`RENDER-9`・TASK-134・MS-12・#1624）。
//!
//! 撮影した画像を JSON の文字列で返すために使う（ai の撮影の口・TASK-135 の CDP の撮影が呼ぶ予定）。
//! `base64` クレートは足さない（依存最小。dependency-policy）。復号は持たない（render の受信側にだけある）。servo-host の
//! 同じ処理（`servo-host/src/screenshot.rs`）は別 workspace のため共有しない。

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn symbol(index: u32) -> char {
    ALPHABET
        .get((index & 0x3f) as usize)
        .map_or('A', |b| char::from(*b))
}

/// `data` を base64 の文字列にする。出力の長さが確保できる上限（`isize::MAX` バイト）を超える場合は、確保の前に
/// `None`（撮影の画像は render が 18 MiB で断るため、実際には届かない）。
pub fn encode(data: &[u8]) -> Option<String> {
    let len = data.len().div_ceil(3).checked_mul(4)?;
    if isize::try_from(len).is_err() {
        return None;
    }
    let mut out = String::with_capacity(len);
    for chunk in data.chunks(3) {
        let b0 = u32::from(chunk.first().copied().unwrap_or(0));
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(symbol(n >> 18));
        out.push(symbol(n >> 12));
        out.push(if chunk.len() > 1 { symbol(n >> 6) } else { '=' });
        out.push(if chunk.len() > 2 { symbol(n) } else { '=' });
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::encode;

    /// RFC 4648 §10 の試験ベクタ。
    #[test]
    fn render9_encode_matches_rfc4648_test_vectors() {
        for (input, want) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(encode(input.as_bytes()).as_deref(), Some(want), "{input:?}");
        }
    }

    /// 文字表の末尾（`+`・`/`）と上位ビットのバイト。
    #[test]
    fn render9_encode_uses_plus_and_slash_for_high_values() {
        assert_eq!(encode(&[0xfb, 0xff]).as_deref(), Some("+/8="));
        assert_eq!(encode(&[0xff, 0xff, 0xff]).as_deref(), Some("////"));
        assert_eq!(encode(&[0x00, 0x00, 0x00]).as_deref(), Some("AAAA"));
    }
}
