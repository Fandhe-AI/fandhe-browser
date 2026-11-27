//! click・fill ツールの入力検証と応答解釈（TASK-132・PLUG-11・MS-11）。
//!
//! `server.rs` の click・fill ハンドラから呼ばれる純関数群。ホストへの送信は `host.rs` が担う。
//! ホスト（ai crate）の `POST /ai/act`（AISNAP-17）へ `{"ref" | "selector", "generation", "action"}` を送り、
//! 成功応答 `{"ok": true, "generation", "navigated"}` を MCP の結果へ写す。
//!
//! 上限はホストの検査（ai の `MAX_TARGET_BYTES`・core の `MAX_FILL_TEXT_BYTES`）と同じ値で、ホストへ送る前に
//! 断る（PLUG-11「引数は長さ・型を検証する」）。`fill` の文字列はエラー・結果に出さない（AISNAP-16〜21 の共通条件）。
//! `select`・`press` のツールは後続（TASK-132 の 2 本目以降）。

use rmcp::serde_json::{self, Value, json};

use crate::navigate::host_code;

/// `ref`・`selector` の最大バイト数（ai の `MAX_TARGET_BYTES` と同じ）。
pub(crate) const MAX_TARGET_BYTES: usize = 1024;
/// `fill` の文字列の最大バイト数（core の `MAX_FILL_TEXT_BYTES` と同じ）。
pub(crate) const MAX_FILL_TEXT_BYTES: usize = 8192;

/// 入力の拒否理由。`Display` は固定の英語文言で、入力の値を含めない。
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) enum ActParamError {
    /// `ref` と `selector` の両方か、どちらも無い。
    TargetChoice,
    /// `ref`・`selector` が空か長すぎる。
    TargetLength,
    /// `fill` の文字列が長すぎる。
    TextTooLong,
}

impl std::fmt::Display for ActParamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::TargetChoice => "exactly one of ref or selector is required",
            Self::TargetLength => "ref or selector must be 1 to 1024 bytes",
            Self::TextTooLong => "text must be at most 8192 bytes",
        })
    }
}

/// 操作の対象（`/ai/snapshot` の `ref` か CSS セレクタ）。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Target<'a> {
    Ref(&'a str),
    Selector(&'a str),
}

/// 操作の種類。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Action<'a> {
    Click,
    Fill { text: &'a str, sensitive: bool },
}

/// ホスト応答の解釈結果。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ActOutcome {
    Success { generation: u64, navigated: bool },
    Failure { status: u16, code: Option<String> },
}

/// 対象を検証する。`ref` と `selector` のどちらか一方だけを受け、長さは 1〜[`MAX_TARGET_BYTES`] バイト。
pub(crate) fn validate_target<'a>(
    r#ref: Option<&'a str>,
    selector: Option<&'a str>,
) -> Result<Target<'a>, ActParamError> {
    let target = match (r#ref, selector) {
        (Some(r), None) => Target::Ref(r),
        (None, Some(s)) => Target::Selector(s),
        _ => return Err(ActParamError::TargetChoice),
    };
    let (Target::Ref(t) | Target::Selector(t)) = &target;
    if (1..=MAX_TARGET_BYTES).contains(&t.len()) {
        Ok(target)
    } else {
        Err(ActParamError::TargetLength)
    }
}

/// `fill` の文字列を検証する（空は許す。欄を空にする操作のため）。
pub(crate) fn validate_text(text: &str) -> Result<&str, ActParamError> {
    if text.len() <= MAX_FILL_TEXT_BYTES {
        Ok(text)
    } else {
        Err(ActParamError::TextTooLong)
    }
}

/// ホストへ送る JSON 本文を生成する（文字列連結ではなく直列化で組み立てる）。
pub(crate) fn request_body(target: &Target<'_>, generation: u64, action: &Action<'_>) -> Vec<u8> {
    let action = match action {
        Action::Click => json!({ "type": "click" }),
        Action::Fill { text, sensitive } => {
            json!({ "type": "fill", "text": text, "sensitive": sensitive })
        }
    };
    let mut body = json!({ "generation": generation, "action": action });
    let (key, value) = match target {
        Target::Ref(r) => ("ref", *r),
        Target::Selector(s) => ("selector", *s),
    };
    if let Some(o) = body.as_object_mut() {
        o.insert(key.to_owned(), json!(value));
    }
    body.to_string().into_bytes()
}

/// ホスト応答を解釈する。2xx かつ `ok == true` で、`generation`・`navigated` の型が正しいときだけ成功（fail-closed）。
/// 失敗時はホスト本文の自由文を流さず、安全な `code` のみ保持する。
pub(crate) fn interpret(status: u16, body: &[u8]) -> ActOutcome {
    let parsed: Option<Value> = serde_json::from_slice(body).ok();
    if (200..300).contains(&status)
        && let Some(v) = parsed.as_ref()
        && v.get("ok").and_then(Value::as_bool) == Some(true)
        && let Some(generation) = v.get("generation").and_then(Value::as_u64)
        && let Some(navigated) = v.get("navigated").and_then(Value::as_bool)
    {
        return ActOutcome::Success {
            generation,
            navigated,
        };
    }
    ActOutcome::Failure {
        status,
        code: parsed.as_ref().and_then(host_code),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PLUG-11 / TASK-132: 対象は ref か selector のどちらか一方で、1〜1024 バイト。
    #[test]
    fn plug11_validate_target() {
        assert_eq!(validate_target(Some("e1"), None), Ok(Target::Ref("e1")));
        assert_eq!(
            validate_target(None, Some("#a")),
            Ok(Target::Selector("#a"))
        );
        let max = "a".repeat(MAX_TARGET_BYTES);
        assert_eq!(
            validate_target(None, Some(&max)),
            Ok(Target::Selector(&max))
        );
        assert_eq!(
            validate_target(Some("e1"), Some("#a")),
            Err(ActParamError::TargetChoice)
        );
        assert_eq!(
            validate_target(None, None),
            Err(ActParamError::TargetChoice)
        );
        assert_eq!(
            validate_target(Some(""), None),
            Err(ActParamError::TargetLength)
        );
        let over = "a".repeat(MAX_TARGET_BYTES + 1);
        assert_eq!(
            validate_target(Some(&over), None),
            Err(ActParamError::TargetLength)
        );
    }

    /// PLUG-11 / TASK-132: fill の文字列は 8192 バイトまで（空は許す）。
    #[test]
    fn plug11_validate_text() {
        assert_eq!(validate_text(""), Ok(""));
        let max = "a".repeat(MAX_FILL_TEXT_BYTES);
        assert_eq!(validate_text(&max), Ok(max.as_str()));
        let over = "a".repeat(MAX_FILL_TEXT_BYTES + 1);
        assert_eq!(validate_text(&over), Err(ActParamError::TextTooLong));
    }

    /// PLUG-11 / TASK-132: 要求本文は ai の `POST /ai/act` の形で、引用符を含んでも壊れない。
    #[test]
    fn plug11_request_body_shape() {
        let click: Value =
            serde_json::from_slice(&request_body(&Target::Ref("e3"), 7, &Action::Click)).unwrap();
        assert_eq!(
            click,
            json!({"ref":"e3","generation":7,"action":{"type":"click"}})
        );
        let fill = Action::Fill {
            text: "a\"b",
            sensitive: true,
        };
        let fill: Value =
            serde_json::from_slice(&request_body(&Target::Selector("#q"), 1, &fill)).unwrap();
        assert_eq!(
            fill,
            json!({"selector":"#q","generation":1,
                "action":{"type":"fill","text":"a\"b","sensitive":true}})
        );
    }

    /// PLUG-11 / TASK-132: 応答解釈。成功は型まで確かめ、失敗は code だけを残す。
    #[test]
    fn plug11_interpret() {
        assert_eq!(
            interpret(200, br#"{"ok":true,"generation":4,"navigated":true}"#),
            ActOutcome::Success {
                generation: 4,
                navigated: true
            }
        );
        let fail = |status, code: Option<&str>| ActOutcome::Failure {
            status,
            code: code.map(str::to_owned),
        };
        assert_eq!(
            interpret(409, br#"{"code":"stale","message":"SECRET"}"#),
            fail(409, Some("stale"))
        );
        assert_eq!(
            interpret(200, br#"{"ok":true,"generation":"4","navigated":true}"#),
            fail(200, None)
        );
        assert_eq!(
            interpret(200, br#"{"ok":true,"generation":4}"#),
            fail(200, None)
        );
        assert_eq!(
            interpret(500, br#"{"ok":true,"generation":4,"navigated":false}"#),
            fail(500, None)
        );
        assert_eq!(interpret(502, b"not json"), fail(502, None));
    }
}
