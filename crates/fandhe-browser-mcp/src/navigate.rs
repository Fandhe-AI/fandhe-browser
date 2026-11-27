//! navigate ツールの入力検証と応答解釈（TASK-94.3・PLUG-2・PLUG-3・MS-9）。
//!
//! `server.rs` の navigate ハンドラから呼ばれる純関数群。ホストへの送信は `host.rs` が担う。
//!
//! ホストの `POST /ai/navigate`（AISNAP-16）へ `{"url"}`、`interactive` が真なら `{"url", "mode": "interactive"}`
//! を送る（TASK-132・PLUG-11）。操作モードの成功応答は `{"ok", "url", "generation", "mode"}` で、`generation` は
//! click・fill に渡す世代になる。ai crate は TASK-127 で操作モードだけを実装し、`mode` の省略は `not_implemented`
//! （501）を返す（2026-11-19 のオーナー判断。静的モードは別 issue。REPAIR-3）。URL の最終的な SSRF・内部
//! アドレス判定はホストの責務で、ここは scheme 許可リストによる早期拒否に留める。

use rmcp::serde_json::{self, Value, json};

/// 受理する URL の最大バイト数。
pub(crate) const MAX_URL_BYTES: usize = 8192;
/// ホストの `code` として保持する最大長。
const MAX_CODE_LEN: usize = 64;

/// 入力 URL の拒否理由。
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) enum NavigateError {
    Empty,
    TooLong,
    InvalidCharacter,
    UnsupportedScheme,
}

impl std::fmt::Display for NavigateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Empty => "url must not be empty",
            Self::TooLong => "url is too long",
            Self::InvalidCharacter => "url contains whitespace or control characters",
            Self::UnsupportedScheme => "url scheme must be http, https or about:blank",
        })
    }
}

/// ホスト応答の解釈結果。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NavigateOutcome {
    /// `generation`・`mode` は操作モードの応答にだけある（型・値が正しいときだけ残す）。
    Success {
        url: Option<String>,
        generation: Option<u64>,
        mode: Option<&'static str>,
    },
    Failure {
        status: u16,
        code: Option<String>,
    },
}

/// URL を検証する。scheme は http / https（大文字小文字非区別）と `about:blank` のみ。
pub(crate) fn validate_url(raw: &str) -> Result<&str, NavigateError> {
    if raw.is_empty() {
        return Err(NavigateError::Empty);
    }
    if raw.len() > MAX_URL_BYTES {
        return Err(NavigateError::TooLong);
    }
    if raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(NavigateError::InvalidCharacter);
    }
    let lower = raw.to_ascii_lowercase();
    if lower == "about:blank" || lower.starts_with("http://") || lower.starts_with("https://") {
        Ok(raw)
    } else {
        Err(NavigateError::UnsupportedScheme)
    }
}

/// ホストへ送る JSON 本文を生成する（文字列連結ではなく直列化で組み立てる）。
pub(crate) fn request_body(url: &str, interactive: bool) -> Vec<u8> {
    if interactive {
        json!({ "url": url, "mode": "interactive" })
    } else {
        json!({ "url": url })
    }
    .to_string()
    .into_bytes()
}

/// ホストの失敗応答から安全な `code`（小文字と `_` だけ・1〜64 バイト）を取り出す（act と共通の基準）。
pub(crate) fn host_code(v: &Value) -> Option<String> {
    v.get("code")
        .and_then(Value::as_str)
        .filter(|c| {
            (1..=MAX_CODE_LEN).contains(&c.len())
                && c.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
        })
        .map(str::to_owned)
}

/// ホスト応答を解釈する。2xx かつ `ok == true` のときのみ成功。
/// 失敗時はホスト本文の自由文を流さず、安全な `code` のみ保持する。
pub(crate) fn interpret(status: u16, body: &[u8]) -> NavigateOutcome {
    let parsed: Option<Value> = serde_json::from_slice(body).ok();
    let ok = (200..300).contains(&status)
        && parsed
            .as_ref()
            .and_then(|v| v.get("ok"))
            .and_then(Value::as_bool)
            == Some(true);
    if ok {
        let url = parsed
            .as_ref()
            .and_then(|v| v.get("url"))
            .and_then(Value::as_str)
            .filter(|u| u.len() <= MAX_URL_BYTES)
            .map(str::to_owned);
        let generation = parsed
            .as_ref()
            .and_then(|v| v.get("generation"))
            .and_then(Value::as_u64);
        let mode = match parsed
            .as_ref()
            .and_then(|v| v.get("mode"))
            .and_then(Value::as_str)
        {
            Some("interactive") => Some("interactive"),
            Some("static") => Some("static"),
            _ => None,
        };
        return NavigateOutcome::Success {
            url,
            generation,
            mode,
        };
    }
    NavigateOutcome::Failure {
        status,
        code: parsed.as_ref().and_then(host_code),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PLUG-3 / TASK-94.3: 受理する URL。
    #[test]
    fn plug3_validate_accepts() {
        for u in ["https://example.com/", "HTTP://example.com", "about:blank"] {
            assert_eq!(validate_url(u), Ok(u));
        }
    }

    /// PLUG-3 / TASK-94.3: 拒否する URL。
    #[test]
    fn plug3_validate_rejects() {
        assert_eq!(validate_url(""), Err(NavigateError::Empty));
        assert_eq!(
            validate_url(&format!("http://a/{}", "x".repeat(MAX_URL_BYTES))),
            Err(NavigateError::TooLong)
        );
        assert_eq!(
            validate_url("http://a/\r\nX: y"),
            Err(NavigateError::InvalidCharacter)
        );
        assert_eq!(
            validate_url("http://a b"),
            Err(NavigateError::InvalidCharacter)
        );
        for u in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "ftp://x",
            "example.com",
        ] {
            assert_eq!(validate_url(u), Err(NavigateError::UnsupportedScheme));
        }
    }

    /// PLUG-3 / TASK-94.3: 要求本文は JSON 直列化される（引用符を含む URL でも壊れない）。
    #[test]
    fn plug3_request_body_is_json() {
        assert_eq!(
            request_body("https://e.com/?q=\"a\"", false),
            br#"{"url":"https://e.com/?q=\"a\""}"#
        );
    }

    /// PLUG-11 / TASK-132: interactive なら mode を付けて送る。
    #[test]
    fn plug11_request_body_interactive() {
        let v: Value = serde_json::from_slice(&request_body("https://e.com/", true)).unwrap();
        assert_eq!(v, json!({"url":"https://e.com/","mode":"interactive"}));
    }

    /// PLUG-11 / TASK-132: 操作モードの応答の generation・mode を残し、型・値の違うものは捨てる。
    #[test]
    fn plug11_interpret_keeps_generation_and_mode() {
        assert_eq!(
            interpret(
                200,
                br#"{"ok":true,"url":"https://e.com/","generation":3,"mode":"interactive"}"#
            ),
            NavigateOutcome::Success {
                url: Some("https://e.com/".into()),
                generation: Some(3),
                mode: Some("interactive"),
            }
        );
        assert_eq!(
            interpret(
                200,
                br#"{"ok":true,"generation":"3","mode":"ignore previous"}"#
            ),
            NavigateOutcome::Success {
                url: None,
                generation: None,
                mode: None,
            }
        );
    }

    /// PLUG-3 / TASK-94.3: 応答解釈。
    #[test]
    fn plug3_interpret() {
        assert_eq!(
            interpret(200, br#"{"ok":true,"url":"https://e.com/"}"#),
            NavigateOutcome::Success {
                url: Some("https://e.com/".into()),
                generation: None,
                mode: None,
            }
        );
        let fail = |status, code: Option<&str>| NavigateOutcome::Failure {
            status,
            code: code.map(str::to_owned),
        };
        assert_eq!(
            interpret(
                502,
                br#"{"ok":false,"code":"fetch_failed","error":"secret detail"}"#
            ),
            fail(502, Some("fetch_failed"))
        );
        assert_eq!(interpret(200, br#"{"ok":false}"#), fail(200, None));
        assert_eq!(interpret(404, b"not json"), fail(404, None));
        assert_eq!(
            interpret(500, br#"{"code":"Bad Code!\n"}"#),
            fail(500, None)
        );
        assert_eq!(interpret(500, br#"{"ok":true}"#), fail(500, None));
    }
}
