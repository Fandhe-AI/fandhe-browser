//! `Runtime.evaluate`・`releaseObject`（TASK-44.7）・`callFunctionOn`（TASK-44.8）と RemoteObject の最小表現
//! （`CDP-2`・`CDP-6`・`CDP-7`・`SEC-2`・`REPAIR-3`・`JS-6`・`PERF-7`・MS-4）。
//!
//! 親 [`super`] の表（[`super::ExecutionContextTable`]）で解決した評価コンテキスト（core の `ScriptContextHandle`）上で
//! 式を評価し RemoteObject に整える（呼び出し元は `protocol::builtin_handlers_with`）。`DOM.describeNode`・`resolveNode` は子モジュール `dom_node`、
//! `getBoxModel`・`scrollIntoViewIfNeeded` は `element_box` が同じ経路で実装する。
//! - ハンドル表は JS 内: `helper.js` をコンテキストごとに 1 回注入し（`__fandheCdpHelper`。freeze 済み）、式の評価・
//!   整形・`objectId`（`<contextId>.<n>`）の払い出しと解放をそこで行う。core は完了値が文字列のときだけ成功なので、
//!   ヘルパーは常に JSON 文字列（封筒）を返す。epoch は注入ごとの番号で、不一致・ヘルパー消失なら contextId を失効させる。
//! - インジェクション対策: 式・設定値を JS ソースへ連結せず、JSON 文字列リテラル 1 個にして渡しヘルパー内で
//!   `JSON.parse` する（[`js_string_literal`]）。封筒は core の上限内の文字列だけを解析し、RemoteObject は許可リストの
//!   項目から Rust 側で組み立て直す（[`remote_object`]）。CDP エラーは固定文言で、入力・JS・core の `Display` を反映しない。
//! - 検証順: 引数の形（`UNSUPPORTED_PARAMS`・`INVALID_PARAMS`）→ 式の 1 MiB 上限（`EXPRESSION_TOO_LARGE`。評価器を
//!   起動しない）→ セッション・ターゲット・評価器・確定文書 → contextId の解決（世代違いは `EXECUTION_CONTEXT_STALE`）。
//! - 差異（`REPAIR-3`）: main world は親の「差異」参照（ページ JS のヒープは無く偽の値は返さない。ページスクリプトは動かさないので
//!   ヘルパーが退避する組込みは改竄されない。`SEC-2`）。
//!   `awaitPromise: true` は別の評価で microtask checkpoint を 1 回流して決着を読み、pending なら `PROMISE_NOT_SETTLED`
//!   （評価は最大 3 回で `timeout` の最大 3 倍）。isolated world の `requestAnimationFrame` は、この待ちの中で写しを測り直しながら
//!   1 コマずつ進める（`EvalSite::draw_frame`。#1790）。`userGesture`・`silent` は型だけ検査し効果は無い。`getProperties` は配列だけ
//!   （子モジュール `get_properties`）。`releaseObjectGroup`・未知キーは成功を装わず `-32601`・`UNSUPPORTED_PARAMS`。`returnByValue` の関数・symbol・循環は
//!   `VALUE_NOT_SERIALIZABLE`、結果は 1,000,000 UTF-16 単位まで（`EVALUATION_RESULT_TOO_LARGE`）。isolated world は 8 個まで
//!   作れるが、core の scope あたり 4 コンテキストを超える初回評価は `EVALUATION_RESOURCE_LIMIT`。UA・`navigator` 等の識別面には触れない。

use std::sync::Arc;
use std::time::{Duration, Instant};

use fandhe_browser_core::blocking::run_blocking;
use fandhe_browser_core::{
    DEFAULT_SCRIPT_EVAL_TIMEOUT, IsolatedLayout, MAX_SCRIPT_CONTEXT_SOURCE_BYTES,
    NavigationGeneration, NavigationResult, NavigationScope, NavigationState, RestartCause,
    ScriptContextError, ScriptContextKey, ScriptContextLimit, ScriptEvalOptions, UnavailableReason,
};
use serde_json::{Map, Value, json};

mod call_function_on;
mod dom_node;
mod element_box;
mod get_properties;

pub(crate) use call_function_on::RuntimeCallFunctionOn;
pub(crate) use dom_node::{DomDescribeNode, DomResolveNode};
pub(crate) use element_box::ElementBox;
pub(crate) use get_properties::RuntimeGetProperties;

use super::{ContextError, ContextLookupError, ContextView, MAX_CONTEXT_ID, World};
use crate::protocol::{BoxFuture, CdpError, CommandContext, CommandHandler, HandlerOutput};
use crate::server::CdpState;
use crate::target::{SessionId, TargetId};

/// 評価ヘルパー（コンテキストごとに 1 回注入する関数式）。
const HELPER_JS: &str = include_str!("helper.js");

/// コンテキスト内のハンドル（リモートオブジェクト）数の既定上限。
const DEFAULT_MAX_HANDLES: usize = 4096;
/// 封筒（結果の JSON 文字列）の長さの既定上限（UTF-16 単位。エンジンの天井 1,048,576 未満）。
const DEFAULT_MAX_RESULT_LEN: usize = 1_000_000;
/// 式の長さの既定上限（バイト。core のソース上限と同じ値）。
const DEFAULT_MAX_EXPRESSION_BYTES: usize = MAX_SCRIPT_CONTEXT_SOURCE_BYTES;
/// ヘルパーが切り詰める説明文の長さ（UTF-16 単位）。
const MAX_DESCRIPTION_UNITS: usize = 4096;
/// Rust 側で再検査する説明文のバイト長（UTF-16 単位 × 最大 3 バイト）。
const MAX_DESCRIPTION_BYTES: usize = MAX_DESCRIPTION_UNITS * 3;
/// Rust 側で再検査する `className` のバイト長（ヘルパーは 256 UTF-16 単位で切る）。
const MAX_CLASS_NAME_BYTES: usize = 256 * 3;
/// `unserializableValue`（bigint）の最大バイト長。
const MAX_UNSERIALIZABLE_BYTES: usize = 1024;
/// 1 コンテキストが同時に保持できる `awaitPromise` の待機スロット数の上限（`SEC-2`）。
const MAX_AWAITING_SLOTS: usize = 64;
/// 1 コンテキストが貯められる `requestAnimationFrame` のコールバック数の上限（`SEC-2`）。
const MAX_FRAME_CALLBACKS: usize = 1024;
/// 1 回の呼び出しが進めるコマ数の上限（Playwright が待つのは 2 コマ）。
const MAX_FRAMES: u32 = 10;
/// この時間を過ぎたら次のコマを始めない。始めた測定は、描画層の期限まで待つ。
const FRAMES_DEADLINE: Duration = Duration::from_secs(10);
/// 写しを測れなかったときの例外の文言（理由は分けない）。
const FRAME_FAILED: &str = "animation frame could not be drawn";
/// `objectId` の最大バイト長。
const MAX_OBJECT_ID_BYTES: usize = 64;
/// ハンドル番号・例外 ID の上限（JS の安全整数）。
const MAX_HANDLE_ID: u64 = (1 << 53) - 1;

/// `exceptionDetails.text` の固定文言（JS 由来の文言は使わない）。
const EXCEPTION_TEXT: &str = "uncaught exception";

/// 評価の上限（ハンドラが持つ。テストから差し替えられるよう値で保持する。`PageNavigate::new(fetch)` と同じ流儀）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EvalLimits {
    /// 1 回の評価のタイムアウト（core が 60 秒で頭打ちにする）。
    pub(crate) timeout: Duration,
    /// コンテキスト内のハンドル数の上限。
    pub(crate) max_handles: usize,
    /// 結果（封筒）の長さの上限（UTF-16 単位）。
    pub(crate) max_result_len: usize,
    /// 式の長さの上限（バイト）。
    pub(crate) max_expression_bytes: usize,
}

impl Default for EvalLimits {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_SCRIPT_EVAL_TIMEOUT,
            max_handles: DEFAULT_MAX_HANDLES,
            max_result_len: DEFAULT_MAX_RESULT_LEN,
            max_expression_bytes: DEFAULT_MAX_EXPRESSION_BYTES,
        }
    }
}

impl EvalLimits {
    /// タイムアウトだけを差し替えた値（結合テストの時間短縮用）。
    #[cfg(feature = "test-support")]
    pub(crate) fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

// ---------------------------------------------------------------------------
// ソースの組み立て（連結しない: 可変データは JSON 文字列リテラル 1 個だけ）
// ---------------------------------------------------------------------------

/// `payload` を JSON にし、それを JS の文字列リテラル 1 個にする。ヘルパーが `JSON.parse` で戻す。
/// U+2028・U+2029 は古いエンジンで文字列リテラルを壊すため `\u` エスケープへ置き換える
/// （JSON 文字列の外には現れないので置換は安全）。
fn js_string_literal(payload: &Value) -> String {
    Value::String(payload.to_string())
        .to_string()
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// ヘルパーの注入ソース（`(関数式)(設定のリテラル)`）。完了値は `{"kind":"installed","epoch":E}`。
/// `frame_callbacks` が 0 なら `requestAnimationFrame` を定義しない。
fn install_source(epoch: u64, limits: &EvalLimits, frame_callbacks: usize) -> String {
    let cfg = json!({
        "epoch": epoch,
        "maxHandles": limits.max_handles,
        "maxResultLength": limits.max_result_len,
        "maxDescriptionLength": MAX_DESCRIPTION_UNITS,
        "maxUnserializableLength": MAX_UNSERIALIZABLE_BYTES,
        "maxAwaiting": MAX_AWAITING_SLOTS,
        "maxFrameCallbacks": frame_callbacks,
    });
    format!("{}({})", HELPER_JS.trim(), js_string_literal(&cfg))
}

/// ヘルパー呼び出しの共通の包み。ヘルパーが無い（コンテキストが作り直された）ときは `reset` を返す。
fn helper_call_source(method: &str, payload: &Value) -> String {
    format!(
        "typeof __fandheCdpHelper === \"object\" ? __fandheCdpHelper.{method}({}) : \"{{\\\"kind\\\":\\\"reset\\\"}}\"",
        js_string_literal(payload)
    )
}

/// 式の評価ソース。可変のデータ（epoch・式・returnByValue）はすべてリテラルの中に入る。
fn evaluate_source(
    epoch: u64,
    expression: &str,
    return_by_value: bool,
    await_promise: bool,
) -> String {
    helper_call_source(
        "evaluate",
        &json!({
            "epoch": epoch,
            "expression": expression,
            "returnByValue": return_by_value,
            "awaitPromise": await_promise,
        }),
    )
}

/// `awaitPromise` の 1 段目（microtask checkpoint）の評価ソース。
fn checkpoint_source(epoch: u64) -> String {
    helper_call_source("checkpoint", &json!({ "epoch": epoch }))
}

/// `requestAnimationFrame` のコールバックを 1 コマ分呼ぶ評価ソース。
fn frame_source(epoch: u64) -> String {
    helper_call_source("frame", &json!({ "epoch": epoch }))
}

/// コマを進める間の状態。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Frames {
    /// コマ待ちのコールバックがあれば、次のコマを進める。
    Run,
    /// 上限か期限に達した。未決着のまま終える。
    Limit,
    /// 断った。この文言の例外で終える。
    Refused(&'static str),
}

/// `awaitPromise` の 2 段目（スロットの読み出しと削除）の評価ソース。
fn settle_source(epoch: u64, slot: u64, return_by_value: bool, frames: Frames) -> String {
    let error = match frames {
        Frames::Refused(e) => Some(e),
        _ => None,
    };
    helper_call_source(
        "settle",
        &json!({
            "epoch": epoch,
            "slot": slot,
            "returnByValue": return_by_value,
            "stopFrames": frames != Frames::Run,
            "frameError": error,
        }),
    )
}

/// 待機スロットだけを捨てる評価ソース（決着を読めなかったときの後始末。冪等）。
fn drop_slot_source(epoch: u64, slot: u64) -> String {
    helper_call_source("dropSlot", &json!({ "epoch": epoch, "slot": slot }))
}

/// 直近の評価が払い出したハンドルの回収ソース（返却できない結果のハンドルを残さない。`SEC-2`）。
fn discard_source(epoch: u64) -> String {
    helper_call_source("discard", &json!({ "epoch": epoch }))
}

/// ハンドルの解放ソース。
fn release_source(epoch: u64, handle: u64) -> String {
    helper_call_source("release", &json!({ "epoch": epoch, "handle": handle }))
}

// ---------------------------------------------------------------------------
// objectId
// ---------------------------------------------------------------------------

/// `"<contextId>.<n>"` を厳密にパースする。64 バイト以下・`.` はちょうど 1 個・両側は先頭ゼロなしの
/// ASCII 10 進数字だけ（符号・空白・非 ASCII 数字は不可）・contextId は `1..=MAX_CONTEXT_ID`・
/// n は `1..=2^53−1`。
fn parse_object_id(s: &str) -> Option<(u64, u64)> {
    if s.len() > MAX_OBJECT_ID_BYTES {
        return None;
    }
    let (ctx, handle) = s.split_once('.')?;
    let ctx = parse_decimal(ctx, MAX_CONTEXT_ID)?;
    let handle = parse_decimal(handle, MAX_HANDLE_ID)?;
    Some((ctx, handle))
}

/// 先頭ゼロなしの ASCII 10 進数字を `1..=max` の値として読む。
fn parse_decimal(s: &str, max: u64) -> Option<u64> {
    let first = s.as_bytes().first()?;
    if *first == b'0' || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: u64 = s.parse().ok()?;
    (1..=max).contains(&n).then_some(n)
}

// ---------------------------------------------------------------------------
// 封筒と RemoteObject
// ---------------------------------------------------------------------------

/// ヘルパーが返す JSON 文字列（封筒）を解析した値。
#[derive(Debug, PartialEq)]
enum Envelope {
    Installed {
        epoch: u64,
    },
    Reset,
    InternalError,
    HandleLimit,
    ResultTooLarge,
    NotSerializable,
    Value {
        result: Value,
    },
    Exception {
        id: u64,
        exception: Value,
    },
    Released {
        found: bool,
    },
    /// `awaitPromise` で Promise を待機スロットに入れた（#1219）。
    Awaiting {
        slot: u64,
    },
    /// microtask checkpoint を流した（#1219）。
    Checkpointed,
    /// checkpoint の後も Promise が未決着（#1219）。
    NotSettled,
    /// Promise が未決着で、コマ待ちのコールバックがある（#1790）。
    FramePending,
    /// `this` または引数のハンドルが無い（`callFunctionOn`。#1219）。
    ObjectNotFound,
    /// `functionDeclaration` が関数に評価されなかった（`callFunctionOn`。#1219）。
    NotFunction,
    /// ハンドルのノードの初期の文書順番号（`DOM.describeNode`。#1348）。
    Order {
        order: u64,
    },
    /// ハンドルの値が DOM ノードでない（`DOM.describeNode`。#1348）。
    NotNode,
    /// ノードが初期の ID 空間に無い（確定後に作られた・木に属さない。`DOM.describeNode`/`resolveNode`。#1348）。
    NodeUnavailable,
    /// 配列の自身のプロパティの素材（`Runtime.getProperties`。#1876）。
    Properties {
        result: Vec<Value>,
    },
    /// 対象の値は `Runtime.getProperties` の範囲外（#1876）。
    NotSupported,
}

/// 封筒を解析する。解析失敗・未知の `kind`・欠落は `SERVER_ERROR`（成功を装わない）。
fn parse_envelope(text: &str) -> Result<Envelope, CdpError> {
    let v: Value = serde_json::from_str(text).map_err(|_| CdpError::SERVER_ERROR)?;
    let kind = v
        .get("kind")
        .and_then(Value::as_str)
        .ok_or(CdpError::SERVER_ERROR)?;
    let field = |name: &str| v.get(name).cloned().ok_or(CdpError::SERVER_ERROR);
    let safe_id = |name: &str| {
        v.get(name)
            .and_then(Value::as_u64)
            .filter(|n| (1..=MAX_HANDLE_ID).contains(n))
            .ok_or(CdpError::SERVER_ERROR)
    };
    Ok(match kind {
        "installed" => Envelope::Installed {
            epoch: safe_id("epoch")?,
        },
        "reset" => Envelope::Reset,
        "internalError" => Envelope::InternalError,
        "handleLimit" => Envelope::HandleLimit,
        "resultTooLarge" => Envelope::ResultTooLarge,
        "notSerializable" => Envelope::NotSerializable,
        "value" => Envelope::Value {
            result: field("result")?,
        },
        "exception" => Envelope::Exception {
            id: safe_id("exceptionId")?,
            exception: field("exception")?,
        },
        "awaiting" => Envelope::Awaiting {
            slot: safe_id("slot")?,
        },
        "checkpointed" => Envelope::Checkpointed,
        "notSettled" => Envelope::NotSettled,
        "framePending" => Envelope::FramePending,
        "objectNotFound" => Envelope::ObjectNotFound,
        "notFunction" => Envelope::NotFunction,
        "order" => Envelope::Order {
            order: v
                .get("order")
                .and_then(Value::as_u64)
                .filter(|n| (1..=u64::from(u32::MAX)).contains(n))
                .ok_or(CdpError::SERVER_ERROR)?,
        },
        "notNode" => Envelope::NotNode,
        "nodeUnavailable" => Envelope::NodeUnavailable,
        "properties" => Envelope::Properties {
            result: v
                .get("result")
                .and_then(Value::as_array)
                .cloned()
                .ok_or(CdpError::SERVER_ERROR)?,
        },
        "notSupported" => Envelope::NotSupported,
        "released" => Envelope::Released {
            found: v
                .get("found")
                .and_then(Value::as_bool)
                .ok_or(CdpError::SERVER_ERROR)?,
        },
        _ => return Err(CdpError::SERVER_ERROR),
    })
}

/// `type` の許可リスト（CDP の RemoteObject.type のうち本実装が返すもの）。
const TYPES: [&str; 8] = [
    "object",
    "function",
    "undefined",
    "string",
    "number",
    "boolean",
    "symbol",
    "bigint",
];

/// `subtype` の許可リスト（`function` は CDP の列挙に無いため `type: "function"` で表す）。
const SUBTYPES: [&str; 9] = [
    "array", "null", "node", "regexp", "date", "map", "set", "error", "promise",
];

/// `unserializableValue` として許す number の値。
const UNSERIALIZABLE_NUMBERS: [&str; 4] = ["NaN", "Infinity", "-Infinity", "-0"];

/// `^-?[0-9]+n$`（bigint の `unserializableValue`）か。
fn is_bigint_literal(s: &str) -> bool {
    if s.len() > MAX_UNSERIALIZABLE_BYTES {
        return false;
    }
    let Some(body) = s.strip_suffix('n') else {
        return false;
    };
    let digits = body.strip_prefix('-').unwrap_or(body);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// ヘルパーが返した RemoteObject の素材を、許可リストの項目だけから CDP の RemoteObject に組み立て直す。
/// 型と項目の組み合わせが矛盾する・長さが上限を超える素材は `SERVER_ERROR`（ヘルパーの故障。
/// 成功を装わない）。`handle` は `objectId`（`"<context_id>.<n>"`）へ変換する。
fn remote_object(raw: &Value, context_id: u64) -> Result<Value, CdpError> {
    let obj = raw.as_object().ok_or(CdpError::SERVER_ERROR)?;
    let ty = obj
        .get("type")
        .and_then(Value::as_str)
        .filter(|t| TYPES.contains(t))
        .ok_or(CdpError::SERVER_ERROR)?;
    let text_field = |name: &str, max: usize| -> Result<Option<&str>, CdpError> {
        match obj.get(name) {
            None => Ok(None),
            Some(v) => v
                .as_str()
                .filter(|s| s.len() <= max)
                .map(Some)
                .ok_or(CdpError::SERVER_ERROR),
        }
    };
    let subtype = match text_field("subtype", 16)? {
        Some(s) if SUBTYPES.contains(&s) => Some(s),
        Some(_) => return Err(CdpError::SERVER_ERROR),
        None => None,
    };
    let class_name = text_field("className", MAX_CLASS_NAME_BYTES)?;
    let description = text_field("description", MAX_DESCRIPTION_BYTES)?;
    let unserializable = text_field("unserializableValue", MAX_UNSERIALIZABLE_BYTES)?;
    let handle = match obj.get("handle") {
        None => None,
        Some(v) => Some(
            v.as_u64()
                .filter(|n| (1..=MAX_HANDLE_ID).contains(n))
                .ok_or(CdpError::SERVER_ERROR)?,
        ),
    };
    let value = obj.get("value");

    // 型ごとの項目の組み合わせ（矛盾は拒否する）。
    let valid = match ty {
        "undefined" => value.is_none() && unserializable.is_none() && handle.is_none(),
        "boolean" => {
            value.is_some_and(Value::is_boolean) && unserializable.is_none() && handle.is_none()
        }
        "string" => {
            value.is_some_and(Value::is_string) && unserializable.is_none() && handle.is_none()
        }
        "number" => {
            handle.is_none()
                && match (value, unserializable) {
                    (Some(v), None) => v.is_number(),
                    (None, Some(u)) => UNSERIALIZABLE_NUMBERS.contains(&u),
                    _ => false,
                }
        }
        "bigint" => {
            handle.is_none() && value.is_none() && unserializable.is_some_and(is_bigint_literal)
        }
        "symbol" | "function" => value.is_none() && unserializable.is_none() && handle.is_some(),
        // object: null（値が null）・ハンドル付き・値渡しのいずれか。
        _ => {
            unserializable.is_none()
                && match (subtype, handle, value) {
                    (Some("null"), None, Some(v)) => v.is_null(),
                    (_, Some(_), None) => subtype != Some("null"),
                    (st, None, Some(_)) => st != Some("null"),
                    _ => false,
                }
        }
    };
    if !valid {
        return Err(CdpError::SERVER_ERROR);
    }

    let mut out = Map::new();
    out.insert("type".to_owned(), json!(ty));
    if let Some(s) = subtype {
        out.insert("subtype".to_owned(), json!(s));
    }
    if let Some(s) = class_name {
        out.insert("className".to_owned(), json!(s));
    }
    if let Some(v) = value {
        out.insert("value".to_owned(), v.clone());
    }
    if let Some(s) = unserializable {
        out.insert("unserializableValue".to_owned(), json!(s));
    }
    if let Some(s) = description {
        out.insert("description".to_owned(), json!(s));
    }
    if let Some(n) = handle {
        out.insert("objectId".to_owned(), json!(format!("{context_id}.{n}")));
    }
    Ok(Value::Object(out))
}

// ---------------------------------------------------------------------------
// core のエラーの写像
// ---------------------------------------------------------------------------

/// core の評価エラーを固定文言の CDP エラーへ写す。2 つ目の値は「そのコンテキストが作り直された
/// （状態が失われた）ので contextId を失効させる」印。`Display` は使わない（長さ・時間を含むため）。
fn map_script_error(e: &ScriptContextError) -> (CdpError, bool) {
    match e {
        ScriptContextError::Unavailable {
            reason: UnavailableReason::Disabled,
        } => (CdpError::EXECUTION_CONTEXTS_UNAVAILABLE, false),
        ScriptContextError::NotFound => (CdpError::EXECUTION_CONTEXT_STALE, false),
        ScriptContextError::LimitExceeded { limit } => (
            match limit {
                ScriptContextLimit::SourceBytes { .. } => CdpError::EXPRESSION_TOO_LARGE,
                ScriptContextLimit::ResultBytes { .. } => CdpError::EVALUATION_RESULT_TOO_LARGE,
                _ => CdpError::EVALUATION_RESOURCE_LIMIT,
            },
            false,
        ),
        ScriptContextError::Timeout { .. } => (CdpError::EVALUATION_TIMED_OUT, false),
        ScriptContextError::ResourceLimit => (CdpError::EVALUATION_RESOURCE_LIMIT, false),
        ScriptContextError::EngineRestarted { cause } => (
            match cause {
                RestartCause::Timeout => CdpError::EVALUATION_TIMED_OUT,
                RestartCause::ResourceLimit => CdpError::EVALUATION_RESOURCE_LIMIT,
                _ => CdpError::EXECUTION_CONTEXT_RESET,
            },
            true,
        ),
        // `Unavailable`（Disabled 以外）・`EvaluationFailed`（ユーザーの式はヘルパーの try の内側で動くため、
        // ラッパー自体の故障）・将来の種別。
        _ => (CdpError::SERVER_ERROR, false),
    }
}

// ---------------------------------------------------------------------------
// 共通の評価経路
// ---------------------------------------------------------------------------

/// 確定文書の確認と contextId の解決の結果。
struct Located {
    scope: NavigationScope,
    generation: NavigationGeneration,
    doc: Arc<NavigationResult>,
    nav: Arc<NavigationState>,
    /// 解決した評価コンテキスト。`contextId` 省略時はセッションの現在の文書の main world（無ければ作る。
    /// イベントは送らない。Chromium と同じく `Runtime.enable` なしでも評価できる。#1347）。
    view: ContextView,
}

impl Located {
    /// このページの写しを測る口。
    fn layout(&self, state: &CdpState) -> IsolatedLayout {
        IsolatedLayout::new(state.app_state(), Arc::clone(&self.nav))
    }

    /// 測る API（`getBoundingClientRect`・`requestAnimationFrame` など）を足す world か。main world とページのスクリプトには
    /// 足さない（`SEC-2`）。描画層が無ければ isolated world にも足さない。
    fn measurable(&self, state: &CdpState) -> bool {
        matches!(self.view.world, World::Isolated(_))
            && state.app_state().renderer().viewport().is_some()
    }
}

/// 確定文書の確認と contextId の解決の失敗。呼び出し側が自分の検証順に合わせて CDP エラーへ写す。
enum LocateError {
    /// 確定文書が無い・世代が食い違う。
    Document,
    /// contextId の解決に失敗した。
    Lookup(ContextLookupError),
    /// `contextId` 省略時の main world の用意に失敗した（ID 枯渇など。`ContextError::to_cdp` で写す）。
    Create(ContextError),
}

/// 確定文書を確認し（世代は current → latest → current の順に読み、食い違えば文書なし）、`context_id` が
/// あれば現在の世代に照らして解決する。遷移の開始・確定と同じゲートの中で行い、ゲートは戻る前に手放す
/// （core の評価を await する間は持ち越さない。競合は core の `NotFound` → `EXECUTION_CONTEXT_STALE` で受ける）。
fn locate(
    state: &CdpState,
    sid: &SessionId,
    tid: &TargetId,
    context_id: Option<u64>,
) -> Result<Located, LocateError> {
    let nav = state.navigations().get(tid).ok_or(LocateError::Document)?;
    if state.registry().render_context(tid).is_err() {
        return Err(LocateError::Document);
    }
    let _gate = crate::page::lock_gate(state.commit_gate());
    let before = nav.current_generation();
    let doc = nav.latest();
    let after = nav.current_generation();
    let doc = match doc {
        Some(d) if before == after => d,
        _ => return Err(LocateError::Document),
    };
    let view = match context_id {
        // 省略時は現在の文書の main world。`document_contexts` は main が無いときだけ作る（冪等）。
        // isolated world は作らず（`include_init_worlds = false`）、イベントも送らない（#1347・`CDP-2`）。
        None => state
            .registry()
            .document_contexts(sid, after, false)
            .map_err(LocateError::Create)?
            .into_iter()
            .find(|v| v.world == World::Main)
            .ok_or(LocateError::Create(ContextError::StaleDocument))?,
        Some(id) => state
            .registry()
            .resolve_context(sid, id, after)
            .map_err(LocateError::Lookup)?,
    };
    Ok(Located {
        scope: nav.scope(),
        generation: after,
        doc,
        view,
        nav,
    })
}

/// 1 回の評価を core へ出し、結果の文字列（封筒）を返す。評価環境は最初の評価が作るため、測る API の有無をここで決める。
async fn run_script(
    state: &CdpState,
    key: ScriptContextKey,
    located: &Located,
    source: &str,
    timeout: Duration,
) -> Result<String, ScriptContextError> {
    let opts = ScriptEvalOptions::default().with_timeout(timeout);
    let contexts = state.app_state().script_contexts();
    let doc = Arc::clone(&located.doc);
    let output = if located.measurable(state) {
        let layout = located.layout(state);
        contexts
            .evaluate_isolated(key, doc, source, &opts, layout)
            .await
    } else {
        contexts.evaluate(key, doc, source, &opts).await
    };
    output.map(fandhe_browser_core::ScriptEvalOutput::into_value)
}

/// コンテキストの評価ヘルパーを用意し、その epoch を返す。未注入なら epoch を払い出して注入し、結果を
/// 表へ記録する。記録済みの値と応答の epoch が違えば（並行した注入の競合）リセットとして失効させる。
async fn ensure_helper(
    state: &CdpState,
    sid: &SessionId,
    view: &ContextView,
    located: &Located,
    key: ScriptContextKey,
    limits: &EvalLimits,
) -> Result<u64, CdpError> {
    if let Some(e) = view.helper_epoch {
        return Ok(e);
    }
    let registry = state.registry();
    let epoch = registry
        .allocate_helper_epoch()
        .map_err(super::ContextError::to_cdp)?;
    let frame_callbacks = if located.measurable(state) {
        MAX_FRAME_CALLBACKS
    } else {
        0
    };
    let text = run_script(
        state,
        key,
        located,
        &install_source(epoch, limits, frame_callbacks),
        limits.timeout,
    )
    .await
    .map_err(|e| map_script_error(&e).0)?;
    let Envelope::Installed { epoch: got } = parse_envelope(&text)? else {
        return Err(CdpError::SERVER_ERROR);
    };
    let recorded = registry
        .record_helper_epoch(sid, view.id, located.generation, got)
        .map_err(ContextLookupError::to_cdp)?;
    if recorded != got {
        registry.invalidate_context(sid, view.id);
        return Err(CdpError::EXECUTION_CONTEXT_RESET);
    }
    Ok(recorded)
}

/// 任意の bool パラメータ（無ければ `false`。bool 以外は `INVALID_PARAMS`）。
fn bool_param(obj: &Map<String, Value>, name: &str) -> Result<bool, CdpError> {
    match obj.get(name) {
        None => Ok(false),
        Some(v) => v.as_bool().ok_or(CdpError::INVALID_PARAMS),
    }
}

/// 1 回の評価呼び出しの文脈（`Runtime.evaluate`・`Runtime.callFunctionOn` が共有する）。
/// 評価の実行・失効の記録・封筒から応答への変換・`awaitPromise` の決着をここへ集める。
struct EvalSite<'a> {
    state: &'a CdpState,
    sid: &'a SessionId,
    view: &'a ContextView,
    located: &'a Located,
    key: ScriptContextKey,
    epoch: u64,
    limits: &'a EvalLimits,
}

impl EvalSite<'_> {
    /// 1 回の評価を出す。core のエラーは固定文言へ写し、コンテキストが作り直された印があれば失効させる。
    async fn run(&self, source: &str) -> Result<String, CdpError> {
        run_script(
            self.state,
            self.key,
            self.located,
            source,
            self.limits.timeout,
        )
        .await
        .map_err(|e| {
            let (err, invalidate) = map_script_error(&e);
            if invalidate {
                self.state
                    .registry()
                    .invalidate_context(self.sid, self.view.id);
            }
            err
        })
    }

    /// 呼び出しの結果（封筒）を応答にする。`Awaiting` なら決着を読んでから変換する。
    /// 解析・検証に失敗した結果は通知できないため、確保済みハンドルを回収する（`SEC-2`）。
    async fn conclude(&self, text: &str, return_by_value: bool) -> Result<HandlerOutput, CdpError> {
        let settled;
        let mut text = text;
        if let Ok(Envelope::Awaiting { slot }) = parse_envelope(text) {
            settled = self.settle_awaited(slot, return_by_value).await?;
            text = &settled;
        }
        let outcome = self.envelope_output(text);
        if matches!(&outcome, Err(CdpError::SERVER_ERROR)) {
            // ベストエフォート。回収自体の失敗は元のエラーを優先する。
            let _ = self.run(&discard_source(self.epoch)).await;
        }
        outcome
    }

    /// `awaitPromise` の決着: checkpoint（microtask を流す）→ settle（スロットを読んで削除）の 2 評価。
    /// 反応ジョブは JS の呼び出しフレームが残る間は走らないため、評価を分ける（core `script_context` の申し送り）。
    /// 未決着でコマ待ちのコールバックがあれば、コマを 1 つ進めて繰り返す。
    /// どこかで失敗したらスロットを捨てる（残さない）。
    async fn settle_awaited(&self, slot: u64, return_by_value: bool) -> Result<String, CdpError> {
        let result = async {
            let started = Instant::now();
            let mut drawn = 0;
            let mut frames = Frames::Run;
            loop {
                self.step(&checkpoint_source(self.epoch)).await?;
                let source = settle_source(self.epoch, slot, return_by_value, frames);
                let text = self.run(&source).await?;
                if !matches!(parse_envelope(&text), Ok(Envelope::FramePending)) {
                    return Ok(text);
                }
                if drawn >= MAX_FRAMES || started.elapsed() >= FRAMES_DEADLINE {
                    frames = Frames::Limit;
                } else if let Err(e) = self.draw_frame().await {
                    frames = Frames::Refused(e);
                } else {
                    drawn += 1;
                    self.step(&frame_source(self.epoch)).await?;
                }
            }
        }
        .await;
        if result.is_err() {
            let _ = self.run(&drop_slot_source(self.epoch, slot)).await;
        }
        result
    }

    /// 値を返さない評価（checkpoint・frame）を 1 回出す。
    async fn step(&self, source: &str) -> Result<(), CdpError> {
        match parse_envelope(&self.run(source).await?)? {
            Envelope::Checkpointed => Ok(()),
            Envelope::Reset => {
                self.state
                    .registry()
                    .invalidate_context(self.sid, self.view.id);
                Err(CdpError::EXECUTION_CONTEXT_RESET)
            }
            _ => Err(CdpError::SERVER_ERROR),
        }
    }

    /// コマを 1 つ描く: 写しを測り直し、覚えた値を置き換える（`CDP-8`・#1790。設計
    /// `docs/design/cdp-element-screenshot.md`）。評価の期限の外で待つ。エラーは JS の例外の固定文言。
    async fn draw_frame(&self) -> Result<(), &'static str> {
        let layout = self.located.layout(self.state);
        let doc = Arc::clone(&self.located.doc);
        // 測定が 1 コマの長さより長いため、コマの間に待ちは足さない。
        match run_blocking(move || layout.measure(&doc, true)).await {
            Some(Ok(_)) => Ok(()),
            _ => Err(FRAME_FAILED),
        }
    }

    /// 封筒を CDP の応答へ変換する（`Runtime.evaluate`・`Runtime.callFunctionOn` 共通）。
    fn envelope_output(&self, text: &str) -> Result<HandlerOutput, CdpError> {
        let view_id = self.view.id;
        match parse_envelope(text)? {
            Envelope::Value { result } => Ok(HandlerOutput::result(
                json!({ "result": remote_object(&result, view_id)? }),
            )),
            Envelope::Exception { id, exception } => {
                let ro = remote_object(&exception, view_id)?;
                Ok(HandlerOutput::result(json!({
                    "result": ro,
                    "exceptionDetails": {
                        "exceptionId": id,
                        "text": EXCEPTION_TEXT,
                        "lineNumber": 0,
                        "columnNumber": 0,
                        "exception": ro,
                    },
                })))
            }
            Envelope::Reset => {
                self.state.registry().invalidate_context(self.sid, view_id);
                Err(CdpError::EXECUTION_CONTEXT_RESET)
            }
            Envelope::HandleLimit => Err(CdpError::TOO_MANY_REMOTE_OBJECTS),
            Envelope::ResultTooLarge => Err(CdpError::EVALUATION_RESULT_TOO_LARGE),
            Envelope::NotSerializable => Err(CdpError::VALUE_NOT_SERIALIZABLE),
            Envelope::NotSettled => Err(CdpError::PROMISE_NOT_SETTLED),
            Envelope::ObjectNotFound => Err(CdpError::REMOTE_OBJECT_NOT_FOUND),
            Envelope::NotFunction => Err(CdpError::NOT_A_FUNCTION),
            Envelope::InternalError
            | Envelope::Installed { .. }
            | Envelope::Released { .. }
            | Envelope::Awaiting { .. }
            | Envelope::Checkpointed
            | Envelope::FramePending
            | Envelope::Order { .. }
            | Envelope::NotNode
            | Envelope::NodeUnavailable
            | Envelope::Properties { .. }
            | Envelope::NotSupported => Err(CdpError::SERVER_ERROR),
        }
    }
}

// ---------------------------------------------------------------------------
// Runtime.evaluate
// ---------------------------------------------------------------------------

/// `Runtime.evaluate`（`CDP-2`・`CDP-6`・`CDP-7`・`SEC-2`・`REPAIR-3`・TASK-44.7・#1218）。
///
/// main・isolated world の contextId（省略時は main）の上で式を評価し、`{"result": RemoteObject}`、JS の例外は成功応答の中の
/// `exceptionDetails`（`result` は例外の RemoteObject）で返す。タイムアウト・資源上限は例外を装わず
/// `-32000` の固定文言で返す。検証順・差異は本モジュールのドキュメント参照。
pub(crate) struct RuntimeEvaluate {
    limits: EvalLimits,
}

impl RuntimeEvaluate {
    /// 上限を指定して作る（組込みは [`EvalLimits::default`]）。
    pub(crate) fn new(limits: EvalLimits) -> Self {
        Self { limits }
    }
}

impl CommandHandler for RuntimeEvaluate {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move {
            let sid = ctx.session_id.ok_or(CdpError::UNSUPPORTED_PARAMS)?;
            let obj = params.as_object().ok_or(CdpError::INVALID_PARAMS)?;
            if obj.keys().any(|k| {
                !matches!(
                    k.as_str(),
                    "expression"
                        | "contextId"
                        | "returnByValue"
                        | "awaitPromise"
                        | "silent"
                        | "userGesture"
                )
            }) {
                return Err(CdpError::UNSUPPORTED_PARAMS);
            }
            let expression = obj
                .get("expression")
                .and_then(Value::as_str)
                .ok_or(CdpError::INVALID_PARAMS)?;
            let context_id = match obj.get("contextId") {
                None => None,
                Some(v) => Some(
                    v.as_u64()
                        .filter(|n| (1..=MAX_CONTEXT_ID).contains(n))
                        .ok_or(CdpError::INVALID_PARAMS)?,
                ),
            };
            let return_by_value = bool_param(obj, "returnByValue")?;
            let await_promise = bool_param(obj, "awaitPromise")?;
            // `userGesture`・`silent` は受け入れるが効果は無い（ユーザー活性化の概念を持たない。
            // `REPAIR-3`・#1357）。型だけ検査し、値は評価へ渡さない。
            bool_param(obj, "silent")?;
            bool_param(obj, "userGesture")?;
            if expression.len() > self.limits.max_expression_bytes {
                return Err(CdpError::EXPRESSION_TOO_LARGE);
            }
            let state = ctx.state;
            let registry = state.registry();
            let tid = registry
                .session_target(sid)
                .ok_or(CdpError::INVALID_PARAMS)?;
            if registry.is_paused(&tid) {
                return Err(CdpError::TARGET_WAITING_FOR_DEBUGGER);
            }
            if !state.evaluator_enabled() {
                return Err(CdpError::EXECUTION_CONTEXTS_UNAVAILABLE);
            }
            let located = locate(state, sid, &tid, context_id).map_err(|e| match e {
                LocateError::Document => CdpError::TARGET_DOCUMENT_UNAVAILABLE,
                LocateError::Lookup(l) => l.to_cdp(),
                LocateError::Create(c) => c.to_cdp(),
            })?;
            let view = located.view.clone();
            let key = ScriptContextKey::new(located.scope, located.generation, view.id);
            let epoch = ensure_helper(state, sid, &view, &located, key, &self.limits).await?;
            let site = EvalSite {
                state,
                sid,
                view: &view,
                located: &located,
                key,
                epoch,
                limits: &self.limits,
            };
            let source = evaluate_source(epoch, expression, return_by_value, await_promise);
            let text = site.run(&source).await?;
            site.conclude(&text, return_by_value).await
        })
    }
}

// ---------------------------------------------------------------------------
// Runtime.releaseObject
// ---------------------------------------------------------------------------

/// `Runtime.releaseObject`（`CDP-2`・`CDP-6`・`CDP-7`・`SEC-2`・TASK-44.7・#1218）。
///
/// `objectId`（`"<contextId>.<n>"`）のハンドルを解放して `{}` を返す。他セッション・未知の contextId・
/// ヘルパー未注入・解放済みは `REMOTE_OBJECT_NOT_FOUND`（存在を区別して漏らさない。
/// ヘルパー未注入では評価器を起動しない）。検証順は本モジュールのドキュメント参照。
pub(crate) struct RuntimeReleaseObject;

impl CommandHandler for RuntimeReleaseObject {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move {
            let sid = ctx.session_id.ok_or(CdpError::UNSUPPORTED_PARAMS)?;
            let obj = params.as_object().ok_or(CdpError::INVALID_PARAMS)?;
            if obj.keys().any(|k| k != "objectId") {
                return Err(CdpError::UNSUPPORTED_PARAMS);
            }
            let object_id = obj
                .get("objectId")
                .and_then(Value::as_str)
                .ok_or(CdpError::INVALID_PARAMS)?;
            let (context_id, handle) =
                parse_object_id(object_id).ok_or(CdpError::INVALID_PARAMS)?;
            let state = ctx.state;
            let registry = state.registry();
            let tid = registry
                .session_target(sid)
                .ok_or(CdpError::INVALID_PARAMS)?;
            if !state.evaluator_enabled() {
                return Err(CdpError::EXECUTION_CONTEXTS_UNAVAILABLE);
            }
            let located = locate(state, sid, &tid, Some(context_id)).map_err(|e| match e {
                LocateError::Document => CdpError::TARGET_DOCUMENT_UNAVAILABLE,
                LocateError::Lookup(ContextLookupError::UnknownContext) => {
                    CdpError::REMOTE_OBJECT_NOT_FOUND
                }
                LocateError::Lookup(l) => l.to_cdp(),
                LocateError::Create(c) => c.to_cdp(),
            })?;
            // ヘルパー未注入ならハンドルが存在し得ないので、評価器を起動せず「無い」とする。
            let view = located.view.clone();
            let epoch = view.helper_epoch.ok_or(CdpError::REMOTE_OBJECT_NOT_FOUND)?;
            let key = ScriptContextKey::new(located.scope, located.generation, view.id);
            let timeout = DEFAULT_SCRIPT_EVAL_TIMEOUT;
            let text = match run_script(
                state,
                key,
                &located,
                &release_source(epoch, handle),
                timeout,
            )
            .await
            {
                Ok(t) => t,
                Err(e) => {
                    let (err, invalidate) = map_script_error(&e);
                    if invalidate {
                        registry.invalidate_context(sid, view.id);
                    }
                    return Err(err);
                }
            };
            match parse_envelope(&text)? {
                Envelope::Released { found: true } => Ok(HandlerOutput::result(json!({}))),
                Envelope::Released { found: false } => Err(CdpError::REMOTE_OBJECT_NOT_FOUND),
                Envelope::Reset => {
                    registry.invalidate_context(sid, view.id);
                    Err(CdpError::EXECUTION_CONTEXT_RESET)
                }
                _ => Err(CdpError::SERVER_ERROR),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cdp7_default_limits_are_concrete_values() {
        let l = EvalLimits::default();
        assert_eq!(l.timeout, Duration::from_secs(5));
        assert_eq!(l.max_handles, 4096);
        assert_eq!(l.max_result_len, 1_000_000);
        assert_eq!(l.max_expression_bytes, 1_048_576);
    }

    /// 連結していないこと: 組み立てたソースが固定の前置き + リテラル + 固定の後置きと一致し、リテラルを
    /// 戻すと元のペイロード・式に一致する。
    #[test]
    fn sec2_expression_is_never_concatenated_into_source() {
        let nasty = [
            "1+1",
            "\")",
            "'",
            "\\",
            "`${1}`",
            "</script>",
            "a\nb\r\nc",
            "x\u{2028}y\u{2029}z",
            "nul\u{0}byte",
            "\"); throw 1; (\"",
            "'); throw 1; ('",
            "日本語 😀",
        ];
        for expr in nasty {
            let src = evaluate_source(7, expr, true, false);
            let payload = json!({"epoch": 7, "expression": expr, "returnByValue": true, "awaitPromise": false});
            let lit = js_string_literal(&payload);
            let want = format!(
                "typeof __fandheCdpHelper === \"object\" ? __fandheCdpHelper.evaluate({lit}) : \"{{\\\"kind\\\":\\\"reset\\\"}}\""
            );
            assert_eq!(src, want, "{expr:?}");
            // リテラルは 1 個の JSON 文字列で、素の U+2028・U+2029 を含まない。
            assert!(!lit.contains('\u{2028}') && !lit.contains('\u{2029}'));
            let inner: String = serde_json::from_str(&lit).expect("literal is a JSON string");
            let back: Value = serde_json::from_str(&inner).expect("inner is JSON");
            assert_eq!(back, payload);
            assert_eq!(back["expression"], expr);
            // 式がリテラルの外（固定の前置き・後置き）に現れない。
            let prefix = "typeof __fandheCdpHelper === \"object\" ? __fandheCdpHelper.evaluate(";
            assert!(src.starts_with(prefix));
            if expr.len() > 3 {
                assert!(!prefix.contains(expr));
            }
        }
    }

    #[test]
    fn sec2_install_source_is_helper_plus_one_literal() {
        let limits = EvalLimits::default();
        let src = install_source(3, &limits, 0);
        assert!(src.starts_with("// ") || src.starts_with("(function"));
        let cfg = json!({
            "epoch": 3,
            "maxHandles": 4096,
            "maxResultLength": 1_000_000,
            "maxDescriptionLength": 4096,
            "maxUnserializableLength": 1024,
            "maxAwaiting": 64,
            "maxFrameCallbacks": 0,
        });
        assert!(src.ends_with(&format!("({})", js_string_literal(&cfg))));
        assert!(src.starts_with(HELPER_JS.trim()));
    }

    #[test]
    fn cdp7_object_id_parse_is_strict() {
        assert_eq!(parse_object_id("1.1"), Some((1, 1)));
        assert_eq!(parse_object_id("7.3"), Some((7, 3)));
        assert_eq!(
            parse_object_id("9007199254740991.9007199254740991"),
            Some((MAX_CONTEXT_ID, MAX_HANDLE_ID))
        );
        let long = format!("1.{}", "1".repeat(63));
        for bad in [
            "",
            "1",
            "1.",
            ".1",
            "01.1",
            "1.01",
            "+1.1",
            "-1.1",
            "1.1.1",
            " 1.1",
            "1.1 ",
            "a.1",
            "1.1x",
            "0.1",
            "1.0",
            "9007199254740992.1",
            "1.9007199254740992",
            "١.1",
            "1.١",
            long.as_str(),
        ] {
            assert_eq!(parse_object_id(bad), None, "{bad:?}");
        }
        assert_eq!(long.len(), 65);
    }

    #[test]
    fn cdp2_envelope_parse_maps_each_kind() {
        assert_eq!(
            parse_envelope(r#"{"kind":"installed","epoch":4}"#),
            Ok(Envelope::Installed { epoch: 4 })
        );
        assert_eq!(parse_envelope(r#"{"kind":"reset"}"#), Ok(Envelope::Reset));
        assert_eq!(
            parse_envelope(r#"{"kind":"handleLimit"}"#),
            Ok(Envelope::HandleLimit)
        );
        assert_eq!(
            parse_envelope(r#"{"kind":"released","found":true}"#),
            Ok(Envelope::Released { found: true })
        );
        assert_eq!(
            parse_envelope(
                r#"{"kind":"exception","exceptionId":2,"exception":{"type":"undefined"}}"#
            ),
            Ok(Envelope::Exception {
                id: 2,
                exception: json!({"type":"undefined"})
            })
        );
        assert_eq!(
            parse_envelope(r#"{"kind":"order","order":5}"#),
            Ok(Envelope::Order { order: 5 })
        );
        assert_eq!(
            parse_envelope(r#"{"kind":"notNode"}"#),
            Ok(Envelope::NotNode)
        );
        assert_eq!(
            parse_envelope(r#"{"kind":"nodeUnavailable"}"#),
            Ok(Envelope::NodeUnavailable)
        );
        for bad in [
            r#"{"kind":"order","order":0}"#,
            r#"{"kind":"order","order":4294967296}"#,
            r#"{"kind":"order","order":"5"}"#,
            r#"{"kind":"order"}"#,
            "",
            "not json",
            "[]",
            r#"{"kind":"unknown"}"#,
            r#"{"kind":"installed"}"#,
            r#"{"kind":"installed","epoch":0}"#,
            r#"{"kind":"value"}"#,
            r#"{"kind":"released","found":1}"#,
            r#"{"kind":"exception","exceptionId":0,"exception":{}}"#,
        ] {
            assert_eq!(parse_envelope(bad), Err(CdpError::SERVER_ERROR), "{bad:?}");
        }
    }

    #[test]
    fn cdp2_remote_object_primitives_and_unserializable_values() {
        let ro = |v: Value| remote_object(&v, 7);
        assert_eq!(
            ro(json!({"type":"number","value":2})),
            Ok(json!({"type":"number","value":2}))
        );
        assert_eq!(
            ro(json!({"type":"string","value":"a"})),
            Ok(json!({"type":"string","value":"a"}))
        );
        assert_eq!(
            ro(json!({"type":"boolean","value":true})),
            Ok(json!({"type":"boolean","value":true}))
        );
        assert_eq!(
            ro(json!({"type":"undefined"})),
            Ok(json!({"type":"undefined"}))
        );
        assert_eq!(
            ro(json!({"type":"object","subtype":"null","value":null})),
            Ok(json!({"type":"object","subtype":"null","value":null}))
        );
        for u in ["NaN", "-0", "Infinity", "-Infinity"] {
            assert_eq!(
                ro(json!({"type":"number","unserializableValue":u})),
                Ok(json!({"type":"number","unserializableValue":u}))
            );
        }
        assert_eq!(
            ro(json!({"type":"bigint","unserializableValue":"12n"})),
            Ok(json!({"type":"bigint","unserializableValue":"12n"}))
        );
        assert_eq!(
            ro(json!({"type":"bigint","unserializableValue":"-5n"})),
            Ok(json!({"type":"bigint","unserializableValue":"-5n"}))
        );
    }

    #[test]
    fn cdp2_remote_object_handle_becomes_object_id() {
        let v = remote_object(
            &json!({"type":"object","subtype":"array","className":"Array","description":"Array(2)","handle":3}),
            7,
        );
        assert_eq!(
            v,
            Ok(
                json!({"type":"object","subtype":"array","className":"Array","description":"Array(2)","objectId":"7.3"})
            )
        );
        assert_eq!(
            remote_object(
                &json!({"type":"function","className":"Function","description":"function f(){}","handle":1}),
                9
            ),
            Ok(
                json!({"type":"function","className":"Function","description":"function f(){}","objectId":"9.1"})
            )
        );
        // 値渡しのオブジェクト（objectId なし）。
        assert_eq!(
            remote_object(
                &json!({"type":"object","className":"Object","value":{"a":[1]}}),
                9
            ),
            Ok(json!({"type":"object","className":"Object","value":{"a":[1]}}))
        );
    }

    #[test]
    fn sec2_remote_object_rejects_malformed_material() {
        let long_desc = "a".repeat(MAX_DESCRIPTION_BYTES + 1);
        let long_class = "a".repeat(MAX_CLASS_NAME_BYTES + 1);
        let cases = [
            json!(1),
            json!({}),
            json!({"type":"evil"}),
            json!({"type":"object","subtype":"function","handle":1}),
            json!({"type":"object","subtype":"bogus","handle":1}),
            json!({"type":"number","unserializableValue":"1e5"}),
            json!({"type":"number","value":1,"unserializableValue":"NaN"}),
            json!({"type":"number","value":"1"}),
            json!({"type":"bigint","unserializableValue":"12"}),
            json!({"type":"bigint","unserializableValue":"n"}),
            json!({"type":"object","handle":0}),
            json!({"type":"object","handle":9007199254740992u64}),
            json!({"type":"object","handle":-1}),
            json!({"type":"object","handle":1,"value":1}),
            json!({"type":"object"}),
            json!({"type":"object","subtype":"null"}),
            json!({"type":"object","subtype":"null","value":1}),
            json!({"type":"string"}),
            json!({"type":"undefined","value":1}),
            json!({"type":"function","value":1,"handle":1}),
            json!({"type":"function"}),
            json!({"type":"object","handle":1,"description":long_desc}),
            json!({"type":"object","handle":1,"className":long_class}),
            json!({"type":"object","handle":1,"description":5}),
        ];
        for c in cases {
            assert_eq!(remote_object(&c, 1), Err(CdpError::SERVER_ERROR), "{c}");
        }
    }

    #[test]
    fn sec2_remote_object_drops_unknown_fields() {
        let v = remote_object(
            &json!({"type":"string","value":"a","evil":"x","preview":{"a":1}}),
            1,
        );
        assert_eq!(v, Ok(json!({"type":"string","value":"a"})));
    }

    #[test]
    fn cdp7_script_errors_map_to_fixed_cdp_errors() {
        use fandhe_browser_core::ScriptContextLimit as L;
        let d = Duration::from_secs(5);
        let m = |e: ScriptContextError| map_script_error(&e);
        assert_eq!(
            m(ScriptContextError::Unavailable {
                reason: UnavailableReason::Disabled
            }),
            (CdpError::EXECUTION_CONTEXTS_UNAVAILABLE, false)
        );
        for r in [
            UnavailableReason::EngineCreation,
            UnavailableReason::ContextInit,
            UnavailableReason::SpawnFailed,
            UnavailableReason::Terminated,
        ] {
            assert_eq!(
                m(ScriptContextError::Unavailable { reason: r }),
                (CdpError::SERVER_ERROR, false)
            );
        }
        assert_eq!(
            m(ScriptContextError::NotFound),
            (CdpError::EXECUTION_CONTEXT_STALE, false)
        );
        assert_eq!(
            m(ScriptContextError::LimitExceeded {
                limit: L::SourceBytes { len: 2, limit: 1 }
            }),
            (CdpError::EXPRESSION_TOO_LARGE, false)
        );
        assert_eq!(
            m(ScriptContextError::LimitExceeded {
                limit: L::ResultBytes { len: 2, limit: 1 }
            }),
            (CdpError::EVALUATION_RESULT_TOO_LARGE, false)
        );
        for l in [
            L::ContextsPerScope { limit: 4 },
            L::LiveContexts { limit: 16 },
            L::Queue { capacity: 64 },
            L::TrackedScopes { limit: 1 },
        ] {
            assert_eq!(
                m(ScriptContextError::LimitExceeded { limit: l }),
                (CdpError::EVALUATION_RESOURCE_LIMIT, false)
            );
        }
        assert_eq!(
            m(ScriptContextError::Timeout { limit: d }),
            (CdpError::EVALUATION_TIMED_OUT, false)
        );
        assert_eq!(
            m(ScriptContextError::ResourceLimit),
            (CdpError::EVALUATION_RESOURCE_LIMIT, false)
        );
        assert_eq!(
            m(ScriptContextError::EngineRestarted {
                cause: RestartCause::Timeout
            }),
            (CdpError::EVALUATION_TIMED_OUT, true)
        );
        assert_eq!(
            m(ScriptContextError::EngineRestarted {
                cause: RestartCause::ResourceLimit
            }),
            (CdpError::EVALUATION_RESOURCE_LIMIT, true)
        );
        assert_eq!(
            m(ScriptContextError::EngineRestarted {
                cause: RestartCause::Crashed
            }),
            (CdpError::EXECUTION_CONTEXT_RESET, true)
        );
        assert_eq!(
            m(ScriptContextError::EvaluationFailed {
                message: "x".into()
            }),
            (CdpError::SERVER_ERROR, false)
        );
    }

    #[test]
    fn cdp7_error_messages_are_fixed_strings() {
        assert_eq!(
            CdpError::EXPRESSION_TOO_LARGE.message,
            "expression too large"
        );
        assert_eq!(
            CdpError::EVALUATION_TIMED_OUT.message,
            "evaluation timed out"
        );
        assert_eq!(
            CdpError::EVALUATION_RESOURCE_LIMIT.message,
            "evaluation resource limit exceeded"
        );
        assert_eq!(
            CdpError::EVALUATION_RESULT_TOO_LARGE.message,
            "evaluation result too large"
        );
        assert_eq!(
            CdpError::TOO_MANY_REMOTE_OBJECTS.message,
            "too many remote objects"
        );
        assert_eq!(
            CdpError::REMOTE_OBJECT_NOT_FOUND.message,
            "remote object not found"
        );
        assert_eq!(
            CdpError::VALUE_NOT_SERIALIZABLE.message,
            "value could not be returned by value"
        );
        assert_eq!(
            CdpError::EXECUTION_CONTEXT_RESET.message,
            "execution context was reset"
        );
    }
}

/// ディスパッチャ経由の単体テスト（評価器が無効な構成。検証順・固定文言・評価器を起動しないこと）。
/// 実エンジンでの評価は `tests/runtime_evaluate_{v8,boa}.rs`。
#[cfg(test)]
mod dispatch_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use fandhe_browser_core::{AppState, ScriptContextHandle};
    use fandhe_browser_profile::Profile;

    use super::*;
    use crate::protocol::Dispatcher;
    use crate::target::TargetKind;

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new() -> Self {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            Self(fandhe_browser_profile::test_base_dir().join(format!(
                "fandhe-cdp-evaluate-test-{}-{n}",
                std::process::id()
            )))
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn state(dir: &TempDir) -> Arc<CdpState> {
        let profile = Arc::new(Profile::open(&dir.0).expect("profile open"));
        let app = AppState::with_disabled_renderer(profile)
            .with_script_contexts(ScriptContextHandle::disabled());
        Arc::new(CdpState::new(Arc::new(app)))
    }

    fn dispatcher() -> Dispatcher {
        Dispatcher::from_handlers(vec![
            (
                "Runtime.evaluate",
                Box::new(RuntimeEvaluate::new(EvalLimits::default())),
            ),
            ("Runtime.releaseObject", Box::new(RuntimeReleaseObject)),
            (
                "Runtime.callFunctionOn",
                Box::new(RuntimeCallFunctionOn::new(EvalLimits::default())),
            ),
        ])
        .unwrap()
    }

    /// 確定済みの初期 `about:blank` を持つページとセッション。
    fn page_session(st: &Arc<CdpState>) -> (TargetId, SessionId) {
        let reg = st.registry();
        let tid = reg.create_target(TargetKind::Page, "about:blank").unwrap();
        let sid = reg.attach(&tid).unwrap();
        assert!(st.navigations().commit_initial_blank(reg, &tid));
        (tid, sid)
    }

    /// 応答 1 件（`sessionId` は任意）。
    async fn call(
        st: &Arc<CdpState>,
        sid: Option<&SessionId>,
        method: &str,
        params: &str,
    ) -> Value {
        let sid_field = sid
            .map(|s| format!(r#","sessionId":"{}""#, s.as_str()))
            .unwrap_or_default();
        let text = format!(r#"{{"id":1,"method":"{method}"{sid_field},"params":{params}}}"#);
        let frames = dispatcher().dispatch(st, &text).await.into_frames();
        assert_eq!(frames.len(), 1, "{frames:?}");
        serde_json::from_str(&frames[0]).unwrap()
    }

    fn error(v: &Value) -> (i64, &str) {
        (
            v["error"]["code"].as_i64().unwrap(),
            v["error"]["message"].as_str().unwrap(),
        )
    }

    fn worker_spawns(st: &Arc<CdpState>) -> u64 {
        st.app_state().script_contexts().stats().worker_spawns()
    }

    /// `CDP-6`・#1345: `executionContextId` 経路の検証順（評価器が無効な構成。評価器は起動しない）。
    #[tokio::test]
    async fn cdp6_call_function_on_execution_context_validates_params_in_order() {
        let dir = TempDir::new();
        let st = state(&dir);
        let (_, sid) = page_session(&st);
        let m = "Runtime.callFunctionOn";
        // sessionId なし。
        let v = call(
            &st,
            None,
            m,
            r#"{"functionDeclaration":"function(){}","executionContextId":1}"#,
        )
        .await;
        assert_eq!(error(&v), (-32602, "unsupported params"));
        // 排他の誤り（両方・どちらも無し）。
        for params in [
            r#"{"functionDeclaration":"function(){}","objectId":"1.1","executionContextId":1}"#,
            r#"{"functionDeclaration":"function(){}"}"#,
        ] {
            let v = call(&st, Some(&sid), m, params).await;
            assert_eq!(error(&v), (-32602, "invalid params"), "{params}");
        }
        // 1 MiB 超の functionDeclaration は評価器を起動せず拒否する。
        let big = "x".repeat(1024 * 1024 + 1);
        let params = format!(r#"{{"functionDeclaration":"{big}","executionContextId":1}}"#);
        let v = call(&st, Some(&sid), m, &params).await;
        assert_eq!(error(&v), (-32000, "expression too large"));
        // 未知セッション。
        let v = call(
            &st,
            Some(&SessionId::parse("NOPE").unwrap()),
            m,
            r#"{"functionDeclaration":"function(){}","executionContextId":1}"#,
        )
        .await;
        assert_eq!(error(&v), (-32602, "invalid params"));
        // 正しい入力は評価器が無効なので固定のエラー。
        let v = call(
            &st,
            Some(&sid),
            m,
            r#"{"functionDeclaration":"function(){}","executionContextId":1}"#,
        )
        .await;
        assert_eq!(error(&v), (-32000, "execution contexts unavailable"));
        assert_eq!(worker_spawns(&st), 0);
    }

    #[tokio::test]
    async fn cdp6_evaluate_validates_params_in_order() {
        let dir = TempDir::new();
        let st = state(&dir);
        let (_, sid) = page_session(&st);
        let m = "Runtime.evaluate";
        let unsupported = (-32602, "unsupported params");
        let invalid = (-32602, "invalid params");
        // sessionId なし。
        let v = call(&st, None, m, r#"{"expression":"1","contextId":1}"#).await;
        assert_eq!(error(&v), unsupported);
        // 未知キーは型の誤りより先。
        let v = call(
            &st,
            Some(&sid),
            m,
            r#"{"expression":1,"generatePreview":true}"#,
        )
        .await;
        assert_eq!(error(&v), unsupported);
        for p in [
            r#"{}"#,
            r#"{"expression":1}"#,
            r#"{"expression":"1","contextId":"1"}"#,
            r#"{"expression":"1","contextId":0}"#,
            r#"{"expression":"1","contextId":-1}"#,
            r#"{"expression":"1","contextId":1.5}"#,
            r#"{"expression":"1","contextId":9007199254740992}"#,
            r#"{"expression":"1","returnByValue":"yes"}"#,
            r#"{"expression":"1","awaitPromise":1}"#,
            r#"{"expression":"1","silent":null}"#,
            r#"{"expression":"1","userGesture":"true"}"#,
            r#"{"expression":"1","userGesture":1}"#,
            r#"{"expression":"1","userGesture":null}"#,
        ] {
            let v = call(&st, Some(&sid), m, p).await;
            assert_eq!(error(&v), invalid, "{p}");
        }
        // awaitPromise: true は受理され（#1219）、サイズ検査に進む。
        let big = "1".repeat(1_048_577);
        let p = format!(r#"{{"expression":"{big}","contextId":1,"awaitPromise":true}}"#);
        let v = call(&st, Some(&sid), m, &p).await;
        assert_eq!(error(&v), (-32000, "expression too large"));
        // userGesture は bool なら受理され（#1357）、サイズ検査・評価器の無効判定まで進む。
        for ug in ["true", "false"] {
            let p = format!(r#"{{"expression":"{big}","contextId":1,"userGesture":{ug}}}"#);
            let v = call(&st, Some(&sid), m, &p).await;
            assert_eq!(error(&v), (-32000, "expression too large"), "{ug}");
            let p = format!(r#"{{"expression":"1","contextId":1,"userGesture":{ug}}}"#);
            let v = call(&st, Some(&sid), m, &p).await;
            assert_eq!(
                error(&v),
                (-32000, "execution contexts unavailable"),
                "{ug}"
            );
        }
        // 未知キーは型の誤りより先、他の未知キーは従来どおり拒否。
        for p in [
            r#"{"expression":"1","userGesture":1,"generatePreview":true}"#,
            r#"{"expression":"1","includeCommandLineAPI":true}"#,
            r#"{"expression":"1","timeout":1000}"#,
            r#"{"expression":"1","uniqueContextId":"x"}"#,
            r#"{"expression":"1","objectGroup":"g"}"#,
        ] {
            let v = call(&st, Some(&sid), m, p).await;
            assert_eq!(error(&v), unsupported, "{p}");
        }
        // 未知のセッション。
        let ghost = SessionId::parse("NOPE").unwrap();
        let v = call(&st, Some(&ghost), m, r#"{"expression":"1","contextId":1}"#).await;
        assert_eq!(error(&v), invalid);
        assert_eq!(worker_spawns(&st), 0);
    }

    #[tokio::test]
    async fn cdp7_oversize_expression_is_rejected_without_starting_the_evaluator() {
        let dir = TempDir::new();
        let st = state(&dir);
        let (_, sid) = page_session(&st);
        let big = "1".repeat(1_048_577);
        let p = format!(r#"{{"expression":"{big}","contextId":1}}"#);
        let v = call(&st, Some(&sid), "Runtime.evaluate", &p).await;
        assert_eq!(
            v["error"],
            json!({"code": -32000, "message": "expression too large"})
        );
        // 上限ちょうどは大きさの検査を通り、次の検査（評価器が無効）に進む。
        let ok = "1".repeat(1_048_576);
        let p = format!(r#"{{"expression":"{ok}","contextId":1}}"#);
        let v = call(&st, Some(&sid), "Runtime.evaluate", &p).await;
        assert_eq!(error(&v), (-32000, "execution contexts unavailable"));
        assert_eq!(worker_spawns(&st), 0);
    }

    #[tokio::test]
    async fn sec2_evaluate_is_unavailable_when_evaluator_disabled() {
        let dir = TempDir::new();
        let st = state(&dir);
        let (_, sid) = page_session(&st);
        let v = call(
            &st,
            Some(&sid),
            "Runtime.evaluate",
            r#"{"expression":"1","contextId":1}"#,
        )
        .await;
        assert_eq!(
            v,
            json!({"id":1,"sessionId":sid.as_str(),"error":{"code":-32000,"message":"execution contexts unavailable"}})
        );
        assert_eq!(worker_spawns(&st), 0);
    }

    #[tokio::test]
    async fn cdp6_release_object_validates_params_in_order() {
        let dir = TempDir::new();
        let st = state(&dir);
        let (_, sid) = page_session(&st);
        let m = "Runtime.releaseObject";
        let unsupported = (-32602, "unsupported params");
        let invalid = (-32602, "invalid params");
        let v = call(&st, None, m, r#"{"objectId":"1.1"}"#).await;
        assert_eq!(error(&v), unsupported);
        let v = call(
            &st,
            Some(&sid),
            m,
            r#"{"objectId":"1.1","objectGroup":"g"}"#,
        )
        .await;
        assert_eq!(error(&v), unsupported);
        for p in [
            r#"{}"#,
            r#"{"objectId":1}"#,
            r#"{"objectId":""}"#,
            r#"{"objectId":"1"}"#,
            r#"{"objectId":"01.1"}"#,
            r#"{"objectId":"1.0"}"#,
            r#"{"objectId":"-1.1"}"#,
            r#"{"objectId":"1.1.1"}"#,
        ] {
            let v = call(&st, Some(&sid), m, p).await;
            assert_eq!(error(&v), invalid, "{p}");
        }
        let ghost = SessionId::parse("NOPE").unwrap();
        let v = call(&st, Some(&ghost), m, r#"{"objectId":"1.1"}"#).await;
        assert_eq!(error(&v), invalid);
        // 書式が正しく、評価器が無効。
        let v = call(&st, Some(&sid), m, r#"{"objectId":"1.1"}"#).await;
        assert_eq!(error(&v), (-32000, "execution contexts unavailable"));
        assert_eq!(worker_spawns(&st), 0);
    }
}
