//! `DOM.getBoxModel`・`DOM.scrollIntoViewIfNeeded`（`CDP-8`・`SEC-2`・TASK-135・MS-12。設計
//! `docs/design/cdp-element-screenshot.md`）。
//!
//! Playwright の `locator.screenshot()` が撮る前に送る。答えは Servo ホストで写しを測った値から作り、測れない要素は断る。
//! - 値は撮影に使う写しのもの。評価環境で変えた DOM は、撮影と同じく反映しない（`REPAIR-3`）。
//! - `scrollIntoViewIfNeeded` は、画面の外の要素なら写しを動かす（#1874）。動かした後に測った矩形が表示範囲に収まるときだけ
//!   成功し、本体の文書は動かさない。位置を返してよい先は AGENTS.md の例外が決める

use std::sync::Arc;

use fandhe_browser_core::blocking::run_blocking;
use fandhe_browser_core::render::{BoundingBox, RenderError};
use serde_json::{Value, json};

use super::dom_node::node_order;
use super::{EvalLimits, parse_object_id};
use crate::playwright_compat::require_host_session;
use crate::protocol::{BoxFuture, CdpError, CommandContext, CommandHandler, HandlerOutput};

/// 要素の実測値で答えるコマンド。引数は `objectId` だけを受ける。
#[derive(Clone, Copy)]
pub(crate) enum ElementBox {
    /// `DOM.getBoxModel`
    Model,
    /// `DOM.scrollIntoViewIfNeeded`
    ScrollIntoView,
}

impl CommandHandler for ElementBox {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move {
            require_host_session(&ctx)?;
            let (context_id, handle) = parse_params(params)?;
            let limits = EvalLimits::default();
            let (_, located, order) = node_order(&ctx, context_id, handle, &limits).await?;
            let (layout, doc) = (located.layout(ctx.state), Arc::clone(&located.doc));
            let what = *self;
            let (layout, index) = run_blocking(move || match what {
                Self::Model => layout.measure_element(&doc, order),
                Self::ScrollIntoView => layout.scroll_into_view(&doc, order),
            })
            .await
            .ok_or(CdpError::SERVER_ERROR)?
            .map_err(|e| match e {
                RenderError::ElementNotFound => CdpError::NO_LAYOUT_OBJECT,
                // 測る間に文書・画面の大きさ・位置が変わったとき（`Stale`）も、やり直さずに断る。
                _ => CdpError::ELEMENT_BOX_UNAVAILABLE,
            })?;
            let rect = layout.rect(index).ok_or(CdpError::NO_LAYOUT_OBJECT)?;
            let result = match what {
                Self::Model => {
                    let edges = layout.style(index).and_then(|s| s.edges);
                    box_model(rect, edges.ok_or(CdpError::ELEMENT_BOX_UNAVAILABLE)?)
                }
                Self::ScrollIntoView if layout.in_viewport(index) == Some(true) => json!({}),
                Self::ScrollIntoView => return Err(CdpError::SCROLL_UNSUPPORTED),
            };
            Ok(HandlerOutput::result(result))
        })
    }
}

/// `objectId` を（contextId, ハンドル番号）にする。
fn parse_params(params: &Value) -> Result<(u64, u64), CdpError> {
    let obj = params.as_object().ok_or(CdpError::INVALID_PARAMS)?;
    if obj.keys().any(|k| k != "objectId") {
        return Err(CdpError::UNSUPPORTED_PARAMS);
    }
    obj.get("objectId")
        .and_then(Value::as_str)
        .and_then(parse_object_id)
        .ok_or(CdpError::INVALID_PARAMS)
}

/// border box の矩形と辺の幅（margin・border・padding の順に、上・右・下・左）から `BoxModel` を作る。
fn box_model(r: BoundingBox, edges: [f64; 12]) -> Value {
    let [mt, mr, mb, ml, bt, br, bb, bl, pt, pr, pb, pl] = edges;
    // 各辺を内側へ動かした四角形（左上から時計回りの 4 点）。
    let quad = |t: f64, right: f64, b: f64, l: f64| {
        let (x0, y0) = (r.x + l, r.y + t);
        let (x1, y1) = (r.x + r.width - right, r.y + r.height - b);
        [x0, y0, x1, y0, x1, y1, x0, y1]
    };
    json!({ "model": {
        "content": quad(bt + pt, br + pr, bb + pb, bl + pl),
        "padding": quad(bt, br, bb, bl),
        "border": quad(0.0, 0.0, 0.0, 0.0),
        "margin": quad(-mt, -mr, -mb, -ml),
        "width": r.width.round() as i64,
        "height": r.height.round() as i64,
    }})
}
