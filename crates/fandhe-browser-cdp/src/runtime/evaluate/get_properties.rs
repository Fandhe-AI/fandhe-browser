//! `Runtime.getProperties`（ビヘイビア `CDP-3`・`CDP-6`・`CDP-7`・`SEC-2`・`REPAIR-3`、MS-4・#1876）。
//!
//! Puppeteer の `page.$$()` が、一致した要素を詰めた配列のハンドルへ `{objectId, ownProperties: true}` で送り、
//! 応答の `result` のうち `enumerable` で `value` のある項目を要素のハンドルとして読む。この範囲だけを実装する。
//! - 対象は穴・アクセサの無い配列だけ。添字の要素と `length` を `PropertyDescriptor` で返す。
//!   それ以外の値は `PROPERTIES_UNSUPPORTED`（成功を装わない）。要素数が `maxHandles` を超えると
//!   `EVALUATION_RESULT_TOO_LARGE`。添字以外の自身のプロパティ・symbol・`internalProperties`・`privateProperties`
//!   は返さない（自身のプロパティは件数を確かめる前に全件を写さないと列挙できないため）
//! - 引数は `objectId` と `ownProperties: true` だけ。`ownProperties` の省略・`false`（プロトタイプをたどる）と
//!   ほかのキーは `UNSUPPORTED_PARAMS`
//! - 検証順・ハンドルの所在の扱いは `Runtime.releaseObject` と同じ（他セッション・未注入は `REMOTE_OBJECT_NOT_FOUND`）

use serde_json::{Map, Value, json};

use super::{
    ContextLookupError, Envelope, EvalLimits, EvalSite, LocateError, discard_source,
    helper_call_source, locate, parse_envelope, parse_object_id, remote_object,
};
use crate::protocol::{BoxFuture, CdpError, CommandContext, CommandHandler, HandlerOutput};
use fandhe_browser_core::ScriptContextKey;

/// プロパティ名の最大バイト長（添字の 10 進表記か `length`）。
const MAX_PROPERTY_NAME_BYTES: usize = 16;

/// 配列のプロパティを読むヘルパー呼び出しのソース（可変データはリテラル 1 個だけ）。
fn get_properties_source(epoch: u64, handle: u64) -> String {
    helper_call_source(
        "getProperties",
        &json!({ "epoch": epoch, "handle": handle }),
    )
}

/// 引数を検証し、`objectId` の `(contextId, ハンドル番号)` を返す。
fn parse_params(params: &Value) -> Result<(u64, u64), CdpError> {
    let obj = params.as_object().ok_or(CdpError::INVALID_PARAMS)?;
    if obj
        .keys()
        .any(|k| !matches!(k.as_str(), "objectId" | "ownProperties"))
    {
        return Err(CdpError::UNSUPPORTED_PARAMS);
    }
    match obj.get("ownProperties") {
        Some(Value::Bool(true)) => {}
        None | Some(Value::Bool(false)) => return Err(CdpError::UNSUPPORTED_PARAMS),
        Some(_) => return Err(CdpError::INVALID_PARAMS),
    }
    let object_id = obj
        .get("objectId")
        .and_then(Value::as_str)
        .ok_or(CdpError::INVALID_PARAMS)?;
    parse_object_id(object_id).ok_or(CdpError::INVALID_PARAMS)
}

/// ヘルパーの素材 1 件を `PropertyDescriptor` に組み立て直す。形の崩れた素材は `SERVER_ERROR`。
fn property_descriptor(raw: &Value, context_id: u64) -> Result<Value, CdpError> {
    let obj = raw.as_object().ok_or(CdpError::SERVER_ERROR)?;
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| s.len() <= MAX_PROPERTY_NAME_BYTES)
        .ok_or(CdpError::SERVER_ERROR)?;
    let value = remote_object(obj.get("value").ok_or(CdpError::SERVER_ERROR)?, context_id)?;
    let flag = |k: &str| {
        obj.get(k)
            .and_then(Value::as_bool)
            .ok_or(CdpError::SERVER_ERROR)
    };
    let mut out = Map::new();
    out.insert("name".to_owned(), json!(name));
    out.insert("value".to_owned(), value);
    out.insert("writable".to_owned(), json!(flag("writable")?));
    out.insert("configurable".to_owned(), json!(flag("configurable")?));
    out.insert("enumerable".to_owned(), json!(flag("enumerable")?));
    out.insert("isOwn".to_owned(), json!(true));
    Ok(Value::Object(out))
}

/// 封筒を応答にする。
fn properties_output(envelope: Envelope, context_id: u64) -> Result<HandlerOutput, CdpError> {
    match envelope {
        Envelope::Properties { result } => {
            let list = result
                .iter()
                .map(|p| property_descriptor(p, context_id))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(HandlerOutput::result(json!({ "result": list })))
        }
        Envelope::ObjectNotFound => Err(CdpError::REMOTE_OBJECT_NOT_FOUND),
        Envelope::NotSupported => Err(CdpError::PROPERTIES_UNSUPPORTED),
        Envelope::HandleLimit => Err(CdpError::TOO_MANY_REMOTE_OBJECTS),
        Envelope::ResultTooLarge => Err(CdpError::EVALUATION_RESULT_TOO_LARGE),
        _ => Err(CdpError::SERVER_ERROR),
    }
}

/// `Runtime.getProperties`（`CDP-3`・`CDP-6`・#1876）。範囲と差異は本モジュールのドキュメント参照。
pub(crate) struct RuntimeGetProperties {
    limits: EvalLimits,
}

impl RuntimeGetProperties {
    /// 上限を指定して作る（組込みは [`EvalLimits::default`]）。
    pub(crate) fn new(limits: EvalLimits) -> Self {
        Self { limits }
    }
}

impl CommandHandler for RuntimeGetProperties {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move {
            let sid = ctx.session_id.ok_or(CdpError::UNSUPPORTED_PARAMS)?;
            let (context_id, handle) = parse_params(params)?;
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
            let site = EvalSite {
                state,
                sid,
                view: &view,
                located: &located,
                key,
                epoch,
                limits: &self.limits,
            };
            let text = site.run(&get_properties_source(epoch, handle)).await?;
            let outcome = match parse_envelope(&text) {
                Ok(Envelope::Reset) => {
                    registry.invalidate_context(sid, view.id);
                    return Err(CdpError::EXECUTION_CONTEXT_RESET);
                }
                Ok(e) => properties_output(e, view.id),
                Err(e) => Err(e),
            };
            if matches!(&outcome, Err(CdpError::SERVER_ERROR)) {
                // 通知できない要素のハンドルを回収する（ベストエフォート。元のエラーを優先する）。
                let _ = site.run(&discard_source(epoch)).await;
            }
            outcome
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cdp6_get_properties_params_accept_only_what_puppeteer_sends() {
        assert_eq!(
            parse_params(&json!({"objectId": "3.7", "ownProperties": true})),
            Ok((3, 7))
        );
        let cases = [
            (json!([]), CdpError::INVALID_PARAMS),
            (json!({"objectId": "3.7"}), CdpError::UNSUPPORTED_PARAMS),
            (
                json!({"objectId": "3.7", "ownProperties": false}),
                CdpError::UNSUPPORTED_PARAMS,
            ),
            (
                json!({"objectId": "3.7", "ownProperties": 1}),
                CdpError::INVALID_PARAMS,
            ),
            (
                json!({"objectId": "3.7", "ownProperties": true, "generatePreview": false}),
                CdpError::UNSUPPORTED_PARAMS,
            ),
            (
                json!({"objectId": "3.7", "ownProperties": true, "accessorPropertiesOnly": true}),
                CdpError::UNSUPPORTED_PARAMS,
            ),
            (json!({"ownProperties": true}), CdpError::INVALID_PARAMS),
            (
                json!({"objectId": "03.7", "ownProperties": true}),
                CdpError::INVALID_PARAMS,
            ),
        ];
        for (params, want) in cases {
            assert_eq!(parse_params(&params), Err(want), "{params}");
        }
    }

    #[test]
    fn cdp3_properties_envelope_becomes_property_descriptors() {
        let env = Envelope::Properties {
            result: vec![
                json!({"name": "0", "value": {"type": "object", "subtype": "node", "className": "HTMLDivElement", "description": "div", "handle": 5}, "writable": true, "configurable": true, "enumerable": true}),
                json!({"name": "length", "value": {"type": "number", "value": 1}, "writable": true, "configurable": false, "enumerable": false}),
            ],
        };
        let out = properties_output(env, 4).unwrap();
        assert_eq!(
            out,
            HandlerOutput::result(json!({"result": [
                {"name": "0", "value": {"type": "object", "subtype": "node", "className": "HTMLDivElement", "description": "div", "objectId": "4.5"}, "writable": true, "configurable": true, "enumerable": true, "isOwn": true},
                {"name": "length", "value": {"type": "number", "value": 1}, "writable": true, "configurable": false, "enumerable": false, "isOwn": true},
            ]}))
        );
    }

    #[test]
    fn sec2_malformed_property_material_is_a_server_error() {
        for bad in [
            json!({"name": "0", "value": {"type": "number", "value": 1}, "writable": true, "configurable": true}),
            json!({"name": 0, "value": {"type": "number", "value": 1}, "writable": true, "configurable": true, "enumerable": true}),
            json!({"name": "01234567890123456", "value": {"type": "number", "value": 1}, "writable": true, "configurable": true, "enumerable": true}),
            json!({"name": "0", "value": {"type": "evil"}, "writable": true, "configurable": true, "enumerable": true}),
            json!({"name": "0", "writable": true, "configurable": true, "enumerable": true}),
        ] {
            let env = Envelope::Properties {
                result: vec![bad.clone()],
            };
            assert_eq!(
                properties_output(env, 4),
                Err(CdpError::SERVER_ERROR),
                "{bad}"
            );
        }
        assert_eq!(
            properties_output(Envelope::NotSupported, 4),
            Err(CdpError::PROPERTIES_UNSUPPORTED)
        );
    }
}
