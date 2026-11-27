//! wait_for ツールの入力検証と応答解釈（TASK-132・PLUG-11・AISNAP-18・MS-11）。
//!
//! `server.rs` の wait_for ハンドラから呼ばれる純関数群。ホストへの送信は `host.rs` が担う。
//! ホスト（ai crate）の `POST /ai/wait` へ `{"generation", "condition", "timeout_ms"}` を送り、成功応答
//! `{"ok": true, "generation"}` を MCP の結果へ写す。条件は `selector_present`・`text_present` だけを出す
//! （`load_complete` はホストが断る。#1653・設計 `servo-host-design.md` §14.5）。
//!
//! 上限はホストの検査（ai の `MAX_TARGET_BYTES`・core の `MAX_WAIT_TIMEOUT_MS`）と同じ値で、ホストへ送る前に断る。
//! セレクタの構文はホストが検査する（ここは長さだけ）。条件の文字列は結果・エラーに出さない。

use std::time::Duration;

use rmcp::serde_json::{self, Value, json};

use crate::act::MAX_TARGET_BYTES;
use crate::navigate::host_code;

/// `timeout_ms` の上限（core の `MAX_WAIT_TIMEOUT_MS` と同じ。AISNAP-18）。
pub(crate) const MAX_WAIT_TIMEOUT_MS: u32 = 60_000;
/// 待つ長さに足す余裕。ホストは期限の後も取得 1 回分（`dom_snapshot` の 30 秒。本体はそれに 5 秒の余裕を足して待つ）
/// で返りうるため、それに伏せ・照合の分の 10 秒を足す（設計 §14.5・§14.6）。
const WAIT_EXTRA: Duration = Duration::from_secs(45);

/// 入力の拒否理由。`Display` は固定の英語文言で、入力の値を含めない。
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) enum WaitParamError {
    /// `selector` と `text` の両方か、どちらも無い。
    ConditionChoice,
    /// `selector`・`text` が空か長すぎる。
    ConditionLength,
    /// `timeout_ms` が 1〜60,000 の外。
    TimeoutRange,
}

impl std::fmt::Display for WaitParamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ConditionChoice => "exactly one of selector or text is required",
            Self::ConditionLength => "selector or text must be 1 to 1024 bytes",
            Self::TimeoutRange => "timeout_ms must be 1 to 60000",
        })
    }
}

/// 待つ条件。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Condition<'a> {
    /// CSS セレクタに一致する要素が現れる（`selector_present`）。
    Selector(&'a str),
    /// 本文テキストに部分一致する（`text_present`）。
    Text(&'a str),
}

/// ホスト応答の解釈結果。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WaitOutcome {
    Success { generation: u64 },
    Failure { status: u16, code: Option<String> },
}

/// 条件を検証する。`selector` と `text` のどちらか一方だけを受け、長さは 1〜[`MAX_TARGET_BYTES`] バイト。
pub(crate) fn validate_condition<'a>(
    selector: Option<&'a str>,
    text: Option<&'a str>,
) -> Result<Condition<'a>, WaitParamError> {
    let condition = match (selector, text) {
        (Some(s), None) => Condition::Selector(s),
        (None, Some(t)) => Condition::Text(t),
        _ => return Err(WaitParamError::ConditionChoice),
    };
    let (Condition::Selector(v) | Condition::Text(v)) = &condition;
    if (1..=MAX_TARGET_BYTES).contains(&v.len()) {
        Ok(condition)
    } else {
        Err(WaitParamError::ConditionLength)
    }
}

/// `timeout_ms` を検証する（1〜[`MAX_WAIT_TIMEOUT_MS`]）。
pub(crate) fn validate_timeout(timeout_ms: u64) -> Result<u32, WaitParamError> {
    u32::try_from(timeout_ms)
        .ok()
        .filter(|n| (1..=MAX_WAIT_TIMEOUT_MS).contains(n))
        .ok_or(WaitParamError::TimeoutRange)
}

/// ホストへの要求の期限（待つ長さ + [`WAIT_EXTRA`]）。既定の 90 秒では 60 秒の待機と取得 1 回分を覆えない。
pub(crate) fn request_timeout(timeout_ms: u32) -> Duration {
    Duration::from_millis(u64::from(timeout_ms)) + WAIT_EXTRA
}

/// ホストへ送る JSON 本文を生成する（文字列連結ではなく直列化で組み立てる）。
pub(crate) fn request_body(condition: &Condition<'_>, generation: u64, timeout_ms: u32) -> Vec<u8> {
    let condition = match condition {
        Condition::Selector(s) => json!({ "type": "selector_present", "selector": s }),
        Condition::Text(t) => json!({ "type": "text_present", "text": t }),
    };
    json!({ "generation": generation, "condition": condition, "timeout_ms": timeout_ms })
        .to_string()
        .into_bytes()
}

/// ホスト応答を解釈する。2xx かつ `ok == true` で、`generation` が整数のときだけ成功（fail-closed）。
/// 失敗時はホスト本文の自由文を流さず、安全な `code`（`timeout`・`stale` 等）のみ保持する。
pub(crate) fn interpret(status: u16, body: &[u8]) -> WaitOutcome {
    let parsed: Option<Value> = serde_json::from_slice(body).ok();
    if (200..300).contains(&status)
        && let Some(v) = parsed.as_ref()
        && v.get("ok").and_then(Value::as_bool) == Some(true)
        && let Some(generation) = v.get("generation").and_then(Value::as_u64)
    {
        return WaitOutcome::Success { generation };
    }
    WaitOutcome::Failure {
        status,
        code: parsed.as_ref().and_then(host_code),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PLUG-11 / TASK-132: 条件は selector か text のどちらか一方で、1〜1024 バイト。
    #[test]
    fn plug11_validate_condition() {
        assert_eq!(
            validate_condition(Some("#a"), None),
            Ok(Condition::Selector("#a"))
        );
        assert_eq!(
            validate_condition(None, Some("Done")),
            Ok(Condition::Text("Done"))
        );
        assert_eq!(
            validate_condition(Some("#a"), Some("x")),
            Err(WaitParamError::ConditionChoice)
        );
        assert_eq!(
            validate_condition(None, None),
            Err(WaitParamError::ConditionChoice)
        );
        assert_eq!(
            validate_condition(None, Some("")),
            Err(WaitParamError::ConditionLength)
        );
        let over = "a".repeat(MAX_TARGET_BYTES + 1);
        assert_eq!(
            validate_condition(Some(&over), None),
            Err(WaitParamError::ConditionLength)
        );
    }

    /// PLUG-11 / AISNAP-18: timeout_ms は 1〜60,000。要求の期限は待つ長さに 45 秒を足す。
    #[test]
    fn plug11_validate_timeout_and_request_timeout() {
        assert_eq!(validate_timeout(1), Ok(1));
        assert_eq!(validate_timeout(60_000), Ok(60_000));
        for bad in [0, 60_001, u64::from(u32::MAX) + 1] {
            assert_eq!(validate_timeout(bad), Err(WaitParamError::TimeoutRange));
        }
        assert_eq!(request_timeout(60_000), Duration::from_secs(105));
        assert_eq!(request_timeout(1), Duration::from_millis(45_001));
    }

    /// PLUG-11 / TASK-132: 要求本文は ai の `POST /ai/wait` の形で、引用符を含んでも壊れない。
    #[test]
    fn plug11_request_body_shape() {
        let sel: Value =
            serde_json::from_slice(&request_body(&Condition::Selector("a[href=\"x\"]"), 3, 500))
                .unwrap();
        assert_eq!(
            sel,
            json!({"generation":3,"timeout_ms":500,
                "condition":{"type":"selector_present","selector":"a[href=\"x\"]"}})
        );
        let text: Value =
            serde_json::from_slice(&request_body(&Condition::Text("OK"), 1, 60_000)).unwrap();
        assert_eq!(
            text,
            json!({"generation":1,"timeout_ms":60000,
                "condition":{"type":"text_present","text":"OK"}})
        );
    }

    /// PLUG-11 / TASK-132: 応答解釈。成功は generation の型まで確かめ、失敗は code だけを残す。
    #[test]
    fn plug11_interpret() {
        assert_eq!(
            interpret(200, br#"{"ok":true,"generation":4}"#),
            WaitOutcome::Success { generation: 4 }
        );
        let fail = |status, code: Option<&str>| WaitOutcome::Failure {
            status,
            code: code.map(str::to_owned),
        };
        assert_eq!(
            interpret(409, br#"{"code":"timeout","message":"SECRET"}"#),
            fail(409, Some("timeout"))
        );
        assert_eq!(
            interpret(200, br#"{"ok":true,"generation":"4"}"#),
            fail(200, None)
        );
        assert_eq!(
            interpret(500, br#"{"ok":true,"generation":4}"#),
            fail(500, None)
        );
        assert_eq!(interpret(502, b"not json"), fail(502, None));
    }
}
