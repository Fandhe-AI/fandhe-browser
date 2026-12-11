//! Playwright / Puppeteer 接続互換のための最小ハンドラ群（TASK-43.3〔43.3a〜43.3m〕・`CDP-2`・`CDP-3`・`CDP-8`・`RENDER-8`・`RENDER-9`）。
//!
//! `protocol::builtin_handlers` から登録される（Puppeteer〔TASK-45〕との共用を含む）。値は fandhe-browser 自身の実値に限り、Chrome / Chromium を装わない
//! （`SEC-2`）。方針は `docs/design/{playwright,puppeteer}-compat.md`、接続スコープの状態は [`crate::conn_state`]。
//!
//! - `Browser.getVersion`・`Target.getTargetInfo`・`Target.setAutoAttach`（共用）。`Browser.setDownloadBehavior` は検証と
//!   接続スコープでの保持まで（ダウンロード実行系は未実装。`CDP-6`・`REPAIR-3`）
//! - `Target.createBrowserContext`（`disposeOnDetach:true` のみ。切断で破棄。`Target.disposeBrowserContext` は
//!   未実装）・`createTarget`・`closeTarget`・`getBrowserContexts`・`setDiscoverTargets`（`filter` は省略か `[{}]` のみ）、
//!   `Runtime.runIfWaitingForDebugger`。tab 擬似ターゲット（`type:"tab"`）は Puppeteer 経路用（`REPAIR-3`・`CDP-6`）
//! - セッション単位の有効フラグだけを持つ: `Page.enable`・`Page.setLifecycleEventsEnabled`・`Log.enable`・
//!   `Runtime.enable`・`Network.enable`・`Performance.enable`・`Audits.enable`（`REPAIR-3`。実効果は
//!   `Page.lifecycleEvent` の送出ゲートと `Network.*` の文書 3 イベントのみ）。`Page.getFrameTree` はメインフレームのみ。
//!   `Page.addScriptToEvaluateOnNewDocument` は空 `source` と `//# sourceURL=<URL>` の 1 行だけを受理し、他は拒否
//! - `Emulation`: `setFocusEmulationEnabled`・`setEmulatedMedia` は Playwright 既定値だけを受理して保持し、どこからも読まない
//!   （`REPAIR-3`）。`setUserAgentOverride` 等は `-32601`（`SEC-2`・`CDP-6`）。`setDeviceMetricsOverride`（既定の 2 組だけ。TASK-133・`RENDER-8`）・
//!   `clearDeviceMetricsOverride`・`setTouchEmulationEnabled`（`enabled:false` だけ）は描画層（Servo ホスト）へ渡し、
//!   ホストが無ければ `-32601`（決定記録 `docs/decisions/2026-11-25-device-metrics-exception.md`）
//! - `Page.captureScreenshot`（表示範囲と `fullPage`。PNG のみ。TASK-135・`CDP-8`・`RENDER-9`・MS-12）・`Page.getLayoutMetrics`（写しの位置と倍率 1）:
//!   受ける引数は実測の形だけで、画像を変える値は黙って無視せず断る

use std::sync::Arc;

use fandhe_browser_core::base64;
use fandhe_browser_core::blocking::run_blocking;
use fandhe_browser_core::render::{DEFAULT_VIEWPORT, FrozenArea, RenderError};
use fandhe_browser_core::state::NavigationState;
use serde_json::{Value, json};

use crate::conn_state::{
    AutoAttachKind, ConnStateError, DownloadBehavior, DownloadSettings, TabChildChange, TabDetach,
    validate_download_path,
};
use crate::discovery::{PRODUCT, PROTOCOL_VERSION};
use crate::page::MAIN_FRAME_MIME_TYPE;
use crate::protocol::{
    BoxFuture, CdpError, CdpEvent, CommandContext, CommandHandler, HandlerOutput,
};
use crate::target::{
    BrowserContextId, CdpStateError, SessionDomain, SessionId, TargetId, TargetInfo,
};

/// `Browser.getVersion`（`CDP-2`・TASK-43.3a）。
///
/// `protocolVersion`・`product`・`userAgent` のみ返す。`userAgent` は `/json/version` の
/// `User-Agent` と同じ `fandhe-browser/<版>`。`revision`・`jsVersion` は cdp crate から実値を
/// 参照できず、`/json/version` が `V8-Version` を出さない方針と同じく偽値を出さないため省く
/// （`SEC-2`・`REPAIR-3`）。`params` と `sessionId` は読まず、入力値を応答へ反映しない。
pub(crate) struct BrowserGetVersion;

impl CommandHandler for BrowserGetVersion {
    fn handle<'a>(
        &'a self,
        _ctx: CommandContext<'a>,
        _params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move { Ok(HandlerOutput::result(version_result())) })
    }
}

/// `Target.getTargetInfo`（`CDP-2`・TASK-43.3b）。
///
/// `targetId` 省略はブラウザ自身（`type:"browser"`・`attached:true`）。指定時は
/// [`crate::target::TargetRegistry`] の実値から組み立てる。`browserContextId` は所属 context の実値
/// （既存ページは既定 context。`CDP-2`）、`openerId` は実体がないため出さない。未知・不正な `targetId` は `-32602`。
pub(crate) struct TargetGetTargetInfo;

impl CommandHandler for TargetGetTargetInfo {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move {
            if ctx.session_id.is_some() {
                return Err(CdpError::UNSUPPORTED_PARAMS);
            }
            let info = match params.get("targetId") {
                None => browser_target_info(ctx.state.browser_id().as_str()),
                Some(v) => {
                    let s = v.as_str().ok_or(CdpError::INVALID_PARAMS)?;
                    let id = TargetId::parse(s).map_err(|_| CdpError::INVALID_PARAMS)?;
                    let registry = ctx.state.registry();
                    match registry.target_with_attached(&id) {
                        Some((t, attached)) => page_target_info(&t, attached),
                        // tab 擬似ターゲットの実値（読み取りのみ。#1334・`CDP-3`）。
                        None => {
                            let (t, attached) = registry
                                .tab_with_attached(&id)
                                .ok_or(CdpError::INVALID_PARAMS)?;
                            tab_target_info(&t, attached)
                        }
                    }
                }
            };
            Ok(HandlerOutput::result(json!({ "targetInfo": info })))
        })
    }
}

/// `Target.setAutoAttach`（`CDP-2`・`CDP-7`・TASK-43.3c）。
///
/// - `autoAttach:true`: この接続が未 attach の既存ターゲットすべてへ [`crate::target::TargetRegistry::attach`] し、
///   `Target.attachedToTarget`（flatten。`targetInfo` に所属 context の `browserContextId`〔TASK-43.3d〕）を応答の後に送出する。重複 attach せず、途中の失敗は巻き戻す
/// - `autoAttach:false`: この接続が attach したセッションを外して `Target.detachedFromTarget` を送出する。
///   所有は接続スコープで切断で解放し、接続なしの直接 dispatch は `NO_CONNECTION`
/// - `sessionId` 付き（子ターゲットの自動 attach。TASK-43.3l）: `autoAttach` と `waitForDebuggerOnStart` をセッションの状態として
///   保持して `{}` を返す。子ターゲット（iframe・worker・OOPIF）のモデルが無く attach は常に 0 件で、事実と一致する
///   応答（`REPAIR-3`・`CDP-6`。子のモデルを作ったら状態を読んで attach する: TASK-43・`CDP-2`）。未知・閉じたセッションは `INVALID_PARAMS`。状態はセッション・ターゲット・context の
///   消滅で消える。`conn_scoped` に触れないので直接 dispatch でも成功する
/// - `waitForDebuggerOnStart:true`（TASK-43.3g）: 保持する。止める対象は以後に attach される新しいターゲットで、既存ターゲットは
///   `waitingForDebugger:false`（Chromium と同じ）。停止は [`TargetCreateTarget`]、再開は `Runtime.runIfWaitingForDebugger`
/// - 拒否（`-32602`）: `autoAttach:true` で `flatten` が `true` 以外、受理表（[`parse_target_filter`]）にない `filter`
///   （黙って無視すると除外すべきターゲットまで attach する。`CDP-6`）
/// - tab 擬似ターゲット（`CDP-3`）: root は `filter` 省略でページを直接 attach し（Playwright 経路）、
///   `[{"type":"page","exclude":true},{}]`（Puppeteer 経路）ではページを除いて tab（`type:"tab"`）を attach する。
///   後者は `waitForDebuggerOnStart:true` のとき tab が `Target.createTarget` のページを止め、tab のセッションの
///   `Target.setAutoAttach`（`[{}]`・`flatten:true`）が子のページを attach して停止を子へ移す（子の
///   `Target.attachedToTarget` のエンベロープ `sessionId` は tab のセッション）。有効中に別種別の指定は
///   `UNSUPPORTED_PARAMS`（詳細は `docs/design/puppeteer-compat.md`）
pub(crate) struct TargetSetAutoAttach;

impl CommandHandler for TargetSetAutoAttach {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move {
            let auto_attach = params
                .get("autoAttach")
                .and_then(Value::as_bool)
                .ok_or(CdpError::INVALID_PARAMS)?;
            let form = parse_target_filter(params.get("filter"))?;
            let wait_for_debugger = match params.get("waitForDebuggerOnStart") {
                None => false,
                Some(Value::Bool(b)) => *b,
                Some(_) => return Err(CdpError::INVALID_PARAMS),
            };
            let flatten = match params.get("flatten") {
                None | Some(Value::Bool(false)) => false,
                Some(Value::Bool(true)) => true,
                Some(_) => return Err(CdpError::INVALID_PARAMS),
            };
            if let Some(sid) = ctx.session_id {
                // ページ側・tab 側のどちらのセッションでも `[{type:"page",exclude:true},{}]` は受理しない
                // （子に tab 型は無く、page を除くと子が 0 件になる形は未実装。`CDP-6`・`REPAIR-3`）。
                if form == TargetFilterForm::ExcludePageThenAll {
                    return Err(CdpError::UNSUPPORTED_PARAMS);
                }
                if auto_attach && !flatten {
                    return Err(CdpError::UNSUPPORTED_PARAMS);
                }
                if ctx.state.registry().is_tab_session(sid) {
                    return tab_child_auto_attach(&ctx, sid, auto_attach, wait_for_debugger);
                }
                // セッション付き（子ターゲットの自動 attach）: 状態を保持するだけで子は作らない。
                let state = auto_attach.then_some(wait_for_debugger);
                ctx.state
                    .registry()
                    .set_child_auto_attach(sid, state)
                    .map_err(|_| CdpError::INVALID_PARAMS)?;
                return Ok(HandlerOutput::result(json!({})));
            }
            // root で受理するのは「filter 省略（ページを直接 attach）」と
            // `[{type:"page",exclude:true},{}]`（tab を attach。Puppeteer 経路）だけ。`[{}]`（ページと tab の
            // 同時 attach）は未実装（`CDP-6`・`REPAIR-3`）。
            if form == TargetFilterForm::All {
                return Err(CdpError::UNSUPPORTED_PARAMS);
            }
            let conn = ctx.conn.ok_or(CdpError::NO_CONNECTION)?;
            let state = ctx.state;
            if !auto_attach {
                let mut out = HandlerOutput::result(json!({}));
                if state.conn_scoped().auto_attach_kind(conn) == Some(AutoAttachKind::Tabs) {
                    let tabs = state
                        .conn_scoped()
                        .disable_tab_auto_attach(conn, state.registry())
                        .map_err(conn_error)?;
                    for td in &tabs {
                        for ev in tab_detach_events(td) {
                            out = out.with_event(ev);
                        }
                    }
                    return Ok(out);
                }
                let detached = state
                    .conn_scoped()
                    .disable_auto_attach(conn, state.registry())
                    .map_err(conn_error)?;
                for (target_id, session_id) in &detached {
                    out = out.with_event(detached_event(target_id, session_id));
                }
                return Ok(out);
            }
            if !flatten {
                return Err(CdpError::UNSUPPORTED_PARAMS);
            }
            if form == TargetFilterForm::ExcludePageThenAll {
                // tab を root で attach する。ページは attach せず、tab のセッションの
                // `Target.setAutoAttach` が子として attach する（#1334・`CDP-3`）。
                let attached = state
                    .conn_scoped()
                    .enable_tab_auto_attach(conn, state.registry(), wait_for_debugger)
                    .map_err(conn_error)?;
                let mut out = HandlerOutput::result(json!({}));
                for (info, session_id) in &attached {
                    out = out.with_event(tab_attached_event(info, session_id, false));
                }
                return Ok(out);
            }
            // `waitForDebuggerOnStart` は以後に作られる新しいターゲットだけを止める指示で、
            // 既存ターゲットは止めない（このため下の既存ターゲット通知は `waitingForDebugger:false`）。
            // 新しいターゲットの停止は `Target.createTarget` が接続状態の値を参照して行う（#910）。
            let attached = state
                .conn_scoped()
                .enable_auto_attach(conn, state.registry(), wait_for_debugger)
                .map_err(conn_error)?;
            let mut out = HandlerOutput::result(json!({}));
            for (info, session_id) in &attached {
                out = out.with_event(attached_event(info, session_id, false));
            }
            Ok(out)
        })
    }
}

/// `Target.attachedToTarget`（flatten・ブラウザレベル）イベントを組み立てる。
///
/// `waiting_for_debugger` は `waitForDebuggerOnStart` で止めたターゲットを作成した接続にだけ `true`。
/// 後から自動 attach で追従する他接続には `false`（その接続のためには待たない。クライアントごとの
/// 待ちは持たない簡略化で、Chromium との差異。`REPAIR-3`）。
pub(crate) fn attached_event(
    info: &TargetInfo,
    session_id: &SessionId,
    waiting_for_debugger: bool,
) -> CdpEvent {
    CdpEvent {
        method: "Target.attachedToTarget",
        params: json!({
            "sessionId": session_id.as_str(),
            "targetInfo": page_target_info(info, true),
            "waitingForDebugger": waiting_for_debugger,
        }),
        session_id: None,
    }
}

/// `Target.detachedFromTarget`（flatten・ブラウザレベル）イベントを組み立てる。
pub(crate) fn detached_event(target_id: &TargetId, session_id: &SessionId) -> CdpEvent {
    CdpEvent {
        method: "Target.detachedFromTarget",
        params: json!({
            "sessionId": session_id.as_str(),
            "targetId": target_id.as_str(),
        }),
        session_id: None,
    }
}

/// `Target.targetCreated`（ブラウザレベル）イベントを組み立てる（#1324・`CDP-3`）。
/// `attached` はこの接続が attach する前の時点で、何らかのセッションが attach 中か。
/// 呼び出し元は discover 有効な接続への通知（`TargetSetDiscoverTargets`・`TargetCreateTarget`・
/// `protocol::auto_attach_events`）。
pub(crate) fn target_created_event(info: &TargetInfo, attached: bool) -> CdpEvent {
    CdpEvent {
        method: "Target.targetCreated",
        params: json!({ "targetInfo": page_target_info(info, attached) }),
        session_id: None,
    }
}

/// `Target.targetDestroyed`（ブラウザレベル）イベントを組み立てる（#1324・`CDP-3`）。
pub(crate) fn target_destroyed_event(target_id: &TargetId) -> CdpEvent {
    CdpEvent {
        method: "Target.targetDestroyed",
        params: json!({ "targetId": target_id.as_str() }),
        session_id: None,
    }
}

/// `Target.setAutoAttach` / `Target.setDiscoverTargets` の `filter` の受理する形（#1334・`CDP-6`・`REPAIR-3`）。
///
/// 一般の TargetFilter（先頭一致で include / exclude を評価する）は未実装で、実際のクライアントが送る形だけを
/// 完全一致で受理する。それ以外は黙って無視せず `UNSUPPORTED_PARAMS`（無視すると除外すべきターゲットまで
/// attach・通知するため）。一般形へ広げるときも呼び出し側が match で扱えるよう、真偽値でなく enum で返す
/// （`REPAIR-4`）。受理表は `docs/design/puppeteer-compat.md`「tab 擬似ターゲットと filter」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetFilterForm {
    /// 省略。CDP 既定の `[{type:browser,exclude:true},{type:tab,exclude:true},{}]` に相当（page を含み tab を除く）。
    Default,
    /// `[{}]` ちょうど（全種別。tab を含む）。
    All,
    /// `[{"type":"page","exclude":true},{}]` ちょうど（page を除き tab を含む。Puppeteer の root の自動 attach）。
    ExcludePageThenAll,
}

/// `filter` を受理表と照合する。照合は固定長の比較だけで、入力の大きさで処理量は増えない。
pub(crate) fn parse_target_filter(v: Option<&Value>) -> Result<TargetFilterForm, CdpError> {
    let Some(v) = v else {
        return Ok(TargetFilterForm::Default);
    };
    let is_empty_obj = |e: &Value| e.as_object().is_some_and(|o| o.is_empty());
    match v.as_array().map(Vec::as_slice) {
        Some([e]) if is_empty_obj(e) => Ok(TargetFilterForm::All),
        Some([first, last]) if is_empty_obj(last) => {
            let exclude_page = first.as_object().is_some_and(|o| {
                o.len() == 2
                    && o.get("type").and_then(Value::as_str) == Some("page")
                    && o.get("exclude").and_then(Value::as_bool) == Some(true)
            });
            if exclude_page {
                Ok(TargetFilterForm::ExcludePageThenAll)
            } else {
                Err(CdpError::UNSUPPORTED_PARAMS)
            }
        }
        _ => Err(CdpError::UNSUPPORTED_PARAMS),
    }
}

/// tab のセッション宛ての `Target.setAutoAttach`（#1334・`CDP-3`・`CDP-7`）。この接続が払い出した
/// tab のセッションだけを受け付け（他接続の ID は `INVALID_PARAMS`）、子のページを attach / 外して、
/// `Target.attachedToTarget` / `detachedFromTarget` をエンベロープ `sessionId` = tab のセッションで送る
/// （Puppeteer の `Connection` はこの `sessionId` を親として子セッションを作るため）。
fn tab_child_auto_attach(
    ctx: &CommandContext<'_>,
    tab_session: &SessionId,
    auto_attach: bool,
    wait_for_debugger: bool,
) -> Result<HandlerOutput, CdpError> {
    let conn = ctx.conn.ok_or(CdpError::NO_CONNECTION)?;
    let state = ctx.state;
    let change = state
        .conn_scoped()
        .set_tab_child_auto_attach(
            conn,
            state.registry(),
            tab_session,
            auto_attach,
            wait_for_debugger,
        )
        .map_err(|e| match e {
            ConnStateError::NotLive => CdpError::NO_CONNECTION,
            ConnStateError::Registry(
                CdpStateError::UnknownSession | CdpStateError::UnknownTarget,
            ) => CdpError::INVALID_PARAMS,
            ConnStateError::Registry(_) | ConnStateError::KindConflict => CdpError::SERVER_ERROR,
        })?;
    let mut out = HandlerOutput::result(json!({}));
    match change {
        TabChildChange::None => {}
        TabChildChange::Attached {
            info,
            session,
            waiting_for_debugger,
        } => {
            out = out.with_event(child_attached_event(
                &info,
                &session,
                waiting_for_debugger,
                tab_session,
            ));
        }
        TabChildChange::Detached { page, session } => {
            out = out.with_event(child_detached_event(&page, &session, tab_session));
        }
    }
    Ok(out)
}

/// tab のセッションの子のページを通知する `Target.attachedToTarget`。エンベロープの `sessionId` は
/// 親の tab のセッション（#1334）。
pub(crate) fn child_attached_event(
    info: &TargetInfo,
    session_id: &SessionId,
    waiting_for_debugger: bool,
    parent: &SessionId,
) -> CdpEvent {
    let mut ev = attached_event(info, session_id, waiting_for_debugger);
    ev.session_id = Some(parent.clone());
    ev
}

/// tab のセッションの子のページの `Target.detachedFromTarget`。エンベロープは親の tab のセッション（#1334）。
pub(crate) fn child_detached_event(
    target_id: &TargetId,
    session_id: &SessionId,
    parent: &SessionId,
) -> CdpEvent {
    let mut ev = detached_event(target_id, session_id);
    ev.session_id = Some(parent.clone());
    ev
}

/// root の `Target.attachedToTarget`（`type:"tab"`）。`info` はページの情報で、tab の ID は派生値（#1334）。
pub(crate) fn tab_attached_event(
    info: &TargetInfo,
    tab_session: &SessionId,
    waiting_for_debugger: bool,
) -> CdpEvent {
    CdpEvent {
        method: "Target.attachedToTarget",
        params: json!({
            "sessionId": tab_session.as_str(),
            "targetInfo": tab_target_info(info, true),
            "waitingForDebugger": waiting_for_debugger,
        }),
        session_id: None,
    }
}

/// tab の attach の解除通知（子のページ → tab の順。子の通知のエンベロープは tab のセッション。#1334・`CDP-7`）。
pub(crate) fn tab_detach_events(td: &TabDetach) -> Vec<CdpEvent> {
    let mut v = Vec::new();
    if let Some((page, child)) = &td.child {
        v.push(child_detached_event(page, child, &td.tab_session));
    }
    v.push(detached_event(&td.tab_id, &td.tab_session));
    v
}

/// `Target.targetCreated`（`type:"tab"`）。`attached` は tab にセッションが attach 中か（#1334・`CDP-3`）。
pub(crate) fn tab_created_event(info: &TargetInfo, attached: bool) -> CdpEvent {
    CdpEvent {
        method: "Target.targetCreated",
        params: json!({ "targetInfo": tab_target_info(info, attached) }),
        session_id: None,
    }
}

/// `Target.setDiscoverTargets`（`CDP-3`・`CDP-6`・`CDP-7`・`SEC-2`・`REPAIR-3`・TASK-45・TASK-46）。
///
/// Puppeteer の `connect()` が `Target.getBrowserContexts` の次に root へ送る（`{discover:true, filter:[{}]}`）。
/// 接続スコープで discover を有効にし、既存ターゲットの `Target.targetCreated` を応答の後に送る。以後の出現・消滅は
/// `Target.createTarget`・`Target.closeTarget` と、他経路（他接続の操作・context 破棄・`/json/*`）の分を
/// `protocol::auto_attach_events` が次のコマンドへ同伴して通知する（push 経路が無いため）。`discover:false` は状態を
/// 捨てて以後の送出を止める（`Target.targetDestroyed` は送らない。Chromium も同じ）。
///
/// - `filter`: 省略（ページのみ通知）か `[{}]`（ページと tab 擬似ターゲットを通知）だけ。それ以外は黙って
///   無視せず `UNSUPPORTED_PARAMS`（`CDP-6`）。`discover:false` でも同じ規則で検証する
/// - エラー: `discover`・`filter` 以外のキーと `sessionId` 付きは `UNSUPPORTED_PARAMS`、`discover` の欠落・非 bool と
///   params が object でない場合は `INVALID_PARAMS`、接続なし・切断済みは `NO_CONNECTION`。失敗時は状態を変えない
///
/// Chromium との差異:
/// - 既存ターゲットは応答より前ではなく応答の後に通知する（`DispatchOutcome` の規約。Puppeteer の `initialize()` は
///   通知の順序に依らず完了する。ソース読解による想定で未実測）
/// - 通知対象は既定 context と自接続所有 context のページだけ（他接続の context の存在を漏らさない）。
///   browser 型は通知せず、tab 型は `filter:[{}]` のときだけ通知する。`Target.targetInfoChanged` も送らない
/// - `targetInfo.attached` は通知時点の実値で、その後の変化は通知しない
pub(crate) struct TargetSetDiscoverTargets;

impl CommandHandler for TargetSetDiscoverTargets {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move {
            if ctx.session_id.is_some() {
                return Err(CdpError::UNSUPPORTED_PARAMS);
            }
            let Some(obj) = params.as_object() else {
                return Err(CdpError::INVALID_PARAMS);
            };
            if obj.keys().any(|k| k != "discover" && k != "filter") {
                return Err(CdpError::UNSUPPORTED_PARAMS);
            }
            let discover = obj
                .get("discover")
                .and_then(Value::as_bool)
                .ok_or(CdpError::INVALID_PARAMS)?;
            let include_tabs = match parse_target_filter(obj.get("filter"))? {
                TargetFilterForm::Default => false,
                TargetFilterForm::All => true,
                TargetFilterForm::ExcludePageThenAll => {
                    return Err(CdpError::UNSUPPORTED_PARAMS);
                }
            };
            let conn = ctx.conn.ok_or(CdpError::NO_CONNECTION)?;
            let state = ctx.state;
            let mut out = HandlerOutput::result(json!({}));
            if discover {
                let diff = state
                    .conn_scoped()
                    .enable_discover(conn, state.registry(), include_tabs)
                    .map_err(conn_error)?;
                // 消滅 → 新規（tab → ページ）の順（`auto_attach_events` と同じ。`CDP-3`・`CDP-7`）。
                for tid in &diff.destroyed {
                    out = out.with_event(target_destroyed_event(tid));
                }
                for (info, attached) in &diff.created_tabs {
                    out = out.with_event(tab_created_event(info, *attached));
                }
                for (info, attached) in &diff.created {
                    out = out.with_event(target_created_event(info, *attached));
                }
            } else {
                state
                    .conn_scoped()
                    .disable_discover(conn)
                    .map_err(conn_error)?;
            }
            Ok(out)
        })
    }
}

/// `Target.createBrowserContext`（`CDP-2`・`CDP-7`・TASK-43.3d・#909）。
///
/// 接続が所有する browser context を作り `{"browserContextId"}` を返す。所有する context は接続の
/// 切断で所属ターゲットごと破棄される（[`crate::conn_state`]。`CdpState::release_connection`）。
/// Playwright の `newContext()` が `{disposeOnDetach:true}` で送る。
///
/// 受理するのは `disposeOnDetach:true` のみ。省略・`false` は、解放手段の `Target.disposeBrowserContext` が
/// 未実装で永続 context を作ると枠が枯渇する（`CDP-7`）ため `UNSUPPORTED_PARAMS`。`proxyServer`・
/// `proxyBypassList`・`originsWithUniversalNetworkAccess` は未実装で、黙って無視するとクライアントが
/// proxy 経由と誤認する（取得経路・識別面に関わる。`CDP-6`・`SEC-2`・`REPAIR-3`）ため `UNSUPPORTED_PARAMS`。
/// `disposeOnDetach` が bool でなければ `INVALID_PARAMS`。`sessionId` 付きは `UNSUPPORTED_PARAMS`、
/// 接続なしは `NO_CONNECTION`。上限（[`crate::target::MAX_BROWSER_CONTEXTS`]）超過は `SERVER_ERROR`。
pub(crate) struct TargetCreateBrowserContext;

impl CommandHandler for TargetCreateBrowserContext {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move {
            if ctx.session_id.is_some() {
                return Err(CdpError::UNSUPPORTED_PARAMS);
            }
            for unsupported in [
                "proxyServer",
                "proxyBypassList",
                "originsWithUniversalNetworkAccess",
            ] {
                if params.get(unsupported).is_some() {
                    return Err(CdpError::UNSUPPORTED_PARAMS);
                }
            }
            match params.get("disposeOnDetach") {
                Some(Value::Bool(true)) => {}
                None | Some(Value::Bool(false)) => return Err(CdpError::UNSUPPORTED_PARAMS),
                Some(_) => return Err(CdpError::INVALID_PARAMS),
            }
            let conn = ctx.conn.ok_or(CdpError::NO_CONNECTION)?;
            let state = ctx.state;
            let id = state
                .conn_scoped()
                .create_owned_browser_context(conn, state.registry())
                .map_err(conn_error)?;
            Ok(HandlerOutput::result(
                json!({ "browserContextId": id.as_str() }),
            ))
        })
    }
}

/// `Target.getBrowserContexts`（`CDP-3`・`CDP-7`・`CDP-6`・`SEC-2`・`REPAIR-3`・TASK-45・TASK-46・#1323）。
///
/// Puppeteer の `connect()`（`_connectToCdpBrowser`）が接続直後に最初に root セッションへ送る
/// （params は省略される）。返すのは呼び出した接続が所有する非既定 context（`Target.createBrowserContext`
/// で作ったもの）だけで、作成順に `{"browserContextIds":[...]}` とする。既定 context
/// （`00000000000000000000000000000001`）は含めない（Chromium も返さず、Puppeteer は暗黙に扱う）。
///
/// Chromium との差異（`REPAIR-3`）: Chromium はブラウザ全体の context を返すが、本実装は接続ごとに
/// 分離し、他接続の context の存在を漏らさない（`Target.createTarget`・`Target.closeTarget` の
/// 「既定か自接続所有だけ」と揃える）。状態を変えない読み取りで、一律の成功ではない。
/// `sessionId` 付きと非空の params は `UNSUPPORTED_PARAMS`、params が object でなければ
/// `INVALID_PARAMS`、接続なし・切断済みは `NO_CONNECTION`。
pub(crate) struct TargetGetBrowserContexts;

impl CommandHandler for TargetGetBrowserContexts {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move {
            if ctx.session_id.is_some() {
                return Err(CdpError::UNSUPPORTED_PARAMS);
            }
            match params.as_object() {
                Some(o) if o.is_empty() => {}
                Some(_) => return Err(CdpError::UNSUPPORTED_PARAMS),
                None => return Err(CdpError::INVALID_PARAMS),
            }
            let conn = ctx.conn.ok_or(CdpError::NO_CONNECTION)?;
            let ids = ctx
                .state
                .conn_scoped()
                .owned_contexts(conn)
                .map_err(conn_error)?;
            let ids: Vec<&str> = ids.iter().map(|i| i.as_str()).collect();
            Ok(HandlerOutput::result(json!({ "browserContextIds": ids })))
        })
    }
}

/// `Target.closeTarget`（`CDP-2`・`CDP-7`・`SEC-2`・`REPAIR-3`・TASK-43.3h・#1028）。
///
/// Playwright は `newPage()` の初期化失敗時に `page._close()` でこれを送り、応答の成否は見ずに
/// `Target.detachedFromTarget` 等の close イベントを待つ。成功時は `{"success":true}` を返し、
/// 自接続が attach 済みのセッションごとに `Target.detachedFromTarget` を応答の後に送出する
/// （`DispatchOutcome` の規約どおり応答 → イベント）。他接続のセッションの通知は、その接続の
/// 次のコマンドに同伴する（push 経路が無いため。`ConnectionScoped::reconcile_auto_attach`）。
///
/// 閉じてよいのは既定 context か自接続が所有する context のターゲットだけ（判定は
/// `TargetRegistry::close_target_in_contexts`。`Target.createTarget` は作成先をこの 2 種に限るため
/// ターゲット単位の所有は持たない）。
/// 未知・他接続の context・ブラウザ自身の ID・不正な ID はすべて同じ固定文言の `INVALID_PARAMS`
/// にして存在を問い合わせる手段にしない。`sessionId` 付きは `UNSUPPORTED_PARAMS`、接続なしは
/// `NO_CONNECTION`。ブラウザ全体は終了しない。
///
/// discover 有効（[`TargetSetDiscoverTargets`]）で通知済みのターゲットなら、`Target.detachedFromTarget` の
/// 後に `Target.targetDestroyed` を送る（Chromium と同じ順。#1324・`CDP-3`）。
pub(crate) struct TargetCloseTarget;

impl CommandHandler for TargetCloseTarget {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move {
            if ctx.session_id.is_some() {
                return Err(CdpError::UNSUPPORTED_PARAMS);
            }
            let s = params
                .get("targetId")
                .and_then(Value::as_str)
                .ok_or(CdpError::INVALID_PARAMS)?;
            let id = TargetId::parse(s).map_err(|_| CdpError::INVALID_PARAMS)?;
            let state = ctx.state;
            // ブラウザ ID は registry を引く前に拒否する（TargetId と書式が同じで衝突し得る）。
            if id.as_str() == state.browser_id().as_str() {
                return Err(CdpError::INVALID_PARAMS);
            }
            let conn = ctx.conn.ok_or(CdpError::NO_CONNECTION)?;
            let closed = state
                .conn_scoped()
                .close_target(conn, state.registry(), &id)
                .map_err(|e| match e {
                    ConnStateError::NotLive => CdpError::NO_CONNECTION,
                    ConnStateError::Registry(_) | ConnStateError::KindConflict => {
                        CdpError::INVALID_PARAMS
                    }
                })?;
            state.navigations().forget(&id);
            let mut out = HandlerOutput::result(json!({ "success": true }));
            for sid in &closed.sessions {
                out = out.with_event(detached_event(&id, sid));
            }
            // tab 経路: 子のページ → tab の順（#1334）。
            for td in &closed.tabs {
                for ev in tab_detach_events(td) {
                    out = out.with_event(ev);
                }
            }
            if closed.announce_destroyed {
                out = out.with_event(target_destroyed_event(&id));
            }
            if closed.announce_tab_destroyed
                && let Some(tab_id) = &closed.tab_id
            {
                out = out.with_event(target_destroyed_event(tab_id));
            }
            Ok(out)
        })
    }
}

/// `Target.createTarget`（`CDP-2`・`CDP-5`・`CDP-6`・`CDP-7`・`SEC-2`・`REPAIR-3`・TASK-43.3e）。
///
/// Playwright の `newPage()`（`url:"about:blank"`・`browserContextId`）が送る。ページターゲットを作り
/// `{"targetId"}` を返す。呼び出し接続の自動 attach が有効なら同じロックで attach し、`Target.attachedToTarget` を
/// 応答より前に送出する（Playwright は応答時点でその targetId のページがある前提のため。
/// [`HandlerOutput::with_pre_event`]）。discover 有効な接続（[`TargetSetDiscoverTargets`]）では
/// `Target.targetCreated`（`attached:false`）をさらにその前に送る（Chromium と同じ順）。
/// `waitForDebuggerOnStart` が有効な接続ではターゲットを止めて `waitingForDebugger:true` で通知し、
/// `Runtime.runIfWaitingForDebugger`（[`RuntimeRunIfWaitingForDebugger`]）まで初期 `about:blank` 文書を確定しない。
///
/// - 受理: `url`（`"about:blank"` のみ。取得を伴わず SSRF の面を作らない）と `browserContextId`（省略時は既定
///   context。指定できるのは既定 context か自接続の context だけ）
/// - `UNSUPPORTED_PARAMS`: `url` が他の文字列、他のキー（`newWindow`・`background`・`width` 等）、`sessionId` 付き
/// - `INVALID_PARAMS`: `url` の欠落・型不正、`browserContextId` の型・書式不正・未知・他接続の context（未知と
///   権限外は同じ固定文言で存在を漏らさない）
/// - その他: 接続なしは `NO_CONNECTION`、上限（ターゲット・セッション）超過は巻き戻して何も作らず `SERVER_ERROR`
///
/// 未実装（`REPAIR-3`）: 任意 URL の読み込み、初期 `about:blank` 読み込み時の `Page.frameNavigated`、クライアント
/// ごとの待ち。既定 context のターゲットは作成接続の切断では閉じない（Chromium のタブと同じ。`Target.closeTarget`
/// で閉じ、上限 `MAX_TARGETS` が歯止め）。
pub(crate) struct TargetCreateTarget;

impl CommandHandler for TargetCreateTarget {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move {
            if ctx.session_id.is_some() {
                return Err(CdpError::UNSUPPORTED_PARAMS);
            }
            let Some(obj) = params.as_object() else {
                return Err(CdpError::INVALID_PARAMS);
            };
            if obj.keys().any(|k| k != "url" && k != "browserContextId") {
                return Err(CdpError::UNSUPPORTED_PARAMS);
            }
            let url = obj
                .get("url")
                .and_then(Value::as_str)
                .ok_or(CdpError::INVALID_PARAMS)?;
            if url != "about:blank" {
                return Err(CdpError::UNSUPPORTED_PARAMS);
            }
            let context = match obj.get("browserContextId") {
                None => None,
                Some(v) => {
                    let s = v.as_str().ok_or(CdpError::INVALID_PARAMS)?;
                    Some(BrowserContextId::parse(s).map_err(|_| CdpError::INVALID_PARAMS)?)
                }
            };
            let conn = ctx.conn.ok_or(CdpError::NO_CONNECTION)?;
            let state = ctx.state;
            let created = state
                .conn_scoped()
                .create_target(conn, state.registry(), context.as_ref(), url)
                .map_err(|e| match e {
                    ConnStateError::NotLive => CdpError::NO_CONNECTION,
                    ConnStateError::Registry(CdpStateError::UnknownBrowserContext) => {
                        CdpError::INVALID_PARAMS
                    }
                    ConnStateError::Registry(_) | ConnStateError::KindConflict => {
                        CdpError::SERVER_ERROR
                    }
                })?;
            // 止めたターゲットは `Runtime.runIfWaitingForDebugger` まで初期文書を確定しない。
            if !created.waiting_for_debugger {
                state
                    .navigations()
                    .commit_initial_blank(state.registry(), created.info.target_id());
            }
            let mut out =
                HandlerOutput::result(json!({ "targetId": created.info.target_id().as_str() }));
            // tab 経路（Puppeteer）の順は tab → ページの targetCreated → tab の attachedToTarget（#1334）。
            if created.announce_tab_created {
                out = out.with_pre_event(tab_created_event(&created.info, false));
            }
            if created.announce_created {
                out = out.with_pre_event(target_created_event(&created.info, false));
            }
            if let Some(sid) = &created.session {
                out = out.with_pre_event(if created.tab {
                    tab_attached_event(&created.info, sid, created.waiting_for_debugger)
                } else {
                    attached_event(&created.info, sid, created.waiting_for_debugger)
                });
            }
            Ok(out)
        })
    }
}

/// `Runtime.runIfWaitingForDebugger`（`CDP-2`・`SEC-2`・`REPAIR-3`・TASK-43.3e・#910）。
///
/// `waitForDebuggerOnStart` で止めたターゲットを、止めたセッション自身が再開する。再開で初期
/// `about:blank` 文書を確定し `{}` を返す。評価器が有効でセッションが `Runtime.enable` 済みなら、
/// 確定した初期文書の `Runtime.executionContextCreated`（main と保持中の `worldName`）を同伴する
/// （TASK-44.6・#1217。止めたセッションが離脱した場合の再開は告知先が無いので送らない）。止まっていないターゲットのセッションへは、Chromium と同じく
/// 何もせず `{}`（実際の no-op であり、ここでの成功は検出回避等の一律成功ではない）。`sessionId` 必須
/// （無ければ `UNSUPPORTED_PARAMS`）、未知・閉じたセッションは `INVALID_PARAMS`。
/// 止めたセッションが外れた場合の再開は `CdpState::resume_orphaned_paused`。
pub(crate) struct RuntimeRunIfWaitingForDebugger;

impl CommandHandler for RuntimeRunIfWaitingForDebugger {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        _params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move {
            let sid = ctx.session_id.ok_or(CdpError::UNSUPPORTED_PARAMS)?;
            let state = ctx.state;
            let registry = state.registry();
            if registry.session_target(sid).is_none() {
                // tab のセッション: この接続が払い出したものだけ。tab が止めていればページの初期 `about:blank` を
                // 確定する（Runtime のイベントは tab には無いので送らない）。子に停止を移した後は実際の no-op
                // （#1334・`CDP-3`・`CDP-7`）。
                let owned = ctx
                    .conn
                    .is_some_and(|c| state.conn_scoped().owns_tab_session(c, sid));
                // 他接続がページを閉じて registry から消えた tab セッションは所有記録が残っていても拒否する。
                if !owned || !registry.is_tab_session(sid) {
                    return Err(CdpError::INVALID_PARAMS);
                }
                if let Some(tid) = registry.resume_by_session(sid) {
                    state.navigations().commit_initial_blank(registry, &tid);
                }
                return Ok(HandlerOutput::result(json!({})));
            }
            let mut out = HandlerOutput::result(json!({}));
            if let Some(tid) = registry.resume_by_session(sid) {
                state.navigations().commit_initial_blank(registry, &tid);
                // 再開で確定した初期文書の main と保持中の `worldName` を告知する（前の文書は無いので
                // cleared は送らない）。Playwright の順序（`Runtime.enable` → `addScript(worldName)` →
                // 本メソッド）では、ここで utility world が先に告知される（TASK-44.6・#1217）。
                if registry.is_domain_enabled(sid, SessionDomain::Runtime) {
                    for ev in crate::runtime::current_document_events(state, sid, true) {
                        out = out.with_event(ev);
                    }
                }
            }
            Ok(out)
        })
    }
}

/// `Page.enable`（`CDP-2`・TASK-43.3i・#1037）。
///
/// `sessionId` 付きで、そのセッションに有効フラグを立てて `{}` を返す（冪等）。フラグは registry の
/// セッション表と同じロック・寿命で持つ（`conn_state` でなく `target.rs` に置く理由: 自動 attach 由来でない
/// セッションも扱え、セッション削除と同時に消えて TOCTOU が起きないため）。実効果は
/// `Page.lifecycleEvent` 送出ゲートの片方（もう片方は [`PageSetLifecycleEventsEnabled`]。43.3k・#1039）と、
/// `Page.domContentEventFired` の送出条件（#1322）。`Page.frameNavigated` 等の既存イベントの送出は変えない。
///
/// 差異（`REPAIR-3`）: 既存の `Page.frameNavigated`・`Page.loadEventFired` は `Page.enable` なしでも従来どおり
/// 送出する（Chromium は有効化後のみ。`Page.enable` を送らない既存の利用と Puppeteer 系の回帰を避けるため）。
/// この成功は実際の状態変更であり、検出回避の一律成功ではない（`SEC-2`）。
/// `sessionId` なしは `UNSUPPORTED_PARAMS`、未知・閉じたセッションは `INVALID_PARAMS`。
/// `params` にキーがあれば（`enableFileChooserOpenedEvent` を含む）黙って無視せず `UNSUPPORTED_PARAMS`
/// （フラグは立てない）。
pub(crate) struct PageEnable;

impl CommandHandler for PageEnable {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move {
            let sid = ctx.session_id.ok_or(CdpError::UNSUPPORTED_PARAMS)?;
            let obj = params.as_object().ok_or(CdpError::INVALID_PARAMS)?;
            if !obj.is_empty() {
                return Err(CdpError::UNSUPPORTED_PARAMS);
            }
            ctx.state
                .registry()
                .enable_page(sid)
                .map_err(|_| CdpError::INVALID_PARAMS)?;
            Ok(HandlerOutput::result(json!({})))
        })
    }
}

/// `Page.setLifecycleEventsEnabled`（`CDP-2`・TASK-43.3k・#1039）。
///
/// `sessionId` 付きで `{"enabled": bool}` を受け、セッションの lifecycle 有効フラグを設定して `{}` を返す
/// （true・false とも冪等）。実効果は `Page.navigate`（`page.rs`）の送出ゲート: `Page.enable` 済みかつ本フラグが
/// 有効なセッションにだけ、確定した遷移で `Page.lifecycleEvent`（`init`・`DOMContentLoaded`・`load`）を送る。
/// 検証順: `sessionId` なしは `UNSUPPORTED_PARAMS`、`params` が非オブジェクトは `INVALID_PARAMS`、
/// `enabled` 以外のキーは `UNSUPPORTED_PARAMS`（黙って無視しない）、`enabled` が無い・bool でないは
/// `INVALID_PARAMS`、未知・閉じたセッションは `INVALID_PARAMS`。いずれも状態を変えない。
/// 止めたターゲット（`Runtime.runIfWaitingForDebugger` より前）でも受理する（Playwright は再開前に送る）。
///
/// 差異（`REPAIR-3`）: 送る名前は `init`・`DOMContentLoaded`・`load` のみ（他は `page::lifecycle_event` の doc 参照）。
/// `DOMContentLoaded` は core が発火を記録した文書にだけ送る（#1322。条件は `page::navigation_events`）。
/// 有効化時に現在の文書の lifecycle を再送しない（Chromium は再送する）。送り先は `Page.navigate` を送った
/// セッションだけで、同じターゲットの他セッションへは送らない（セッション単位の配送は TASK-43・`CDP-2`）。
/// フラグは fetch・ヘッダ・UA・`navigator` に影響しない（`SEC-2`）。実際の状態変更であり一律成功ではない（`CDP-6`）。
pub(crate) struct PageSetLifecycleEventsEnabled;

impl CommandHandler for PageSetLifecycleEventsEnabled {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move {
            let sid = ctx.session_id.ok_or(CdpError::UNSUPPORTED_PARAMS)?;
            let obj = params.as_object().ok_or(CdpError::INVALID_PARAMS)?;
            if obj.keys().any(|k| k != "enabled") {
                return Err(CdpError::UNSUPPORTED_PARAMS);
            }
            let enabled = obj
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or(CdpError::INVALID_PARAMS)?;
            ctx.state
                .registry()
                .set_lifecycle_events(sid, enabled)
                .map_err(|_| CdpError::INVALID_PARAMS)?;
            Ok(HandlerOutput::result(json!({})))
        })
    }
}

/// `source` が `//# sourceURL=<URL>` の 1 行だけで、実行内容を持たないか（#1325・`CDP-3`・`SEC-2`）。
///
/// [`PageAddScriptToEvaluateOnNewDocument`] が Puppeteer の `//# sourceURL=pptr:internal` を空 `source` と同じ
/// no-op として受理するための判定。JS の `//` コメントは LineTerminator（`\n`・`\r`・U+2028・U+2029）で終わり、
/// その後ろは実行可能コードになるため、URL 部は ASCII 印字可能文字（0x21..=0x7E。空白を含まない）の許可リスト方式にし、
/// 改行・LS/PS・タブ・非 ASCII を一括で弾く。末尾改行・先頭空白・BOM・旧形式 `//@ sourceURL=` も不受理。
/// 長さは走査前に `MAX_SOURCE_URL_COMMENT_LEN` で検査し（`CDP-7`）、超過は新しいエラーコードを作らず
/// 「sourceURL だけの source ではない」として呼び出し側が `UNSUPPORTED_PARAMS`（-32602）にする。
/// CDP-7 の他の超過（-32000）と異なるのは意図的。
fn is_source_url_comment_only(source: &str) -> bool {
    if source.len() > crate::target::MAX_SOURCE_URL_COMMENT_LEN {
        return false;
    }
    match source.strip_prefix("//# sourceURL=") {
        Some(url) => !url.is_empty() && url.bytes().all(|b| (0x21..=0x7E).contains(&b)),
        None => false,
    }
}

/// `Page.addScriptToEvaluateOnNewDocument`（`CDP-2`・`CDP-3`・TASK-43.3l・TASK-45・TASK-46）。
///
/// Playwright の `newPage()` が `source:""`、Puppeteer の `newPage()` が `//# sourceURL=pptr:internal` で送る。
/// どちらも実行すべきスクリプトが無いので no-op が正しい応答になり、受理するのはこの 2 形だけ
/// （[`is_source_url_comment_only`]）。実行可能な内容を含む `source` は実行経路（`JS-4`・TASK-112）が無く、効いていないのに
/// 成功を返すと stealth 用のスクリプト注入として働くため `UNSUPPORTED_PARAMS` で拒否する（`SEC-2`・`CDP-6`）。
///
/// 検証順（失敗時は状態を変えない）:
/// 1. `sessionId` なしは `UNSUPPORTED_PARAMS`、`params` が非オブジェクトは `INVALID_PARAMS`
/// 2. `source`・`worldName` 以外のキー（`includeCommandLineAPI`・`runImmediately` 等）は `UNSUPPORTED_PARAMS`
/// 3. `source` が無い・文字列でないは `INVALID_PARAMS`。受理する 2 形以外の `source` は `UNSUPPORTED_PARAMS`
/// 4. `worldName` が文字列でない・NUL を含むは `INVALID_PARAMS`。長さ超過（`MAX_WORLD_NAME_LEN`）と
///    セッションあたりの登録数超過は `-32000`（`CDP-7`）。未知・閉じたセッションは `INVALID_PARAMS`
///
/// 応答は `{"identifier": "<10 進連番>"}` だけでイベントは送らない（identifier は registry 全体の連番。セッション ID と
/// 同じ性質で新しい情報漏えいは無い）。止めたターゲットでも受理する。非空の `worldName` はセッションごとに重複なしで
/// 8 件まで保持し、`Page.navigate` の確定と `Runtime.runIfWaitingForDebugger` の再開時にその名前の isolated world を
/// `Runtime.executionContextCreated` で告知する（TASK-44.6。超過は `-32000`。空文字・省略は main world の意味で保持しない）。
/// 差異（`REPAIR-3`）: 保持するのは件数と `worldName` だけで、`Page.removeScriptToEvaluateOnNewDocument` は未実装。
/// 目指す挙動は新文書でのページ JS 実行との連携（`JS-4`・TASK-112）。UA・ヘッダ・`navigator` には触れない。
pub(crate) struct PageAddScriptToEvaluateOnNewDocument;

impl CommandHandler for PageAddScriptToEvaluateOnNewDocument {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move {
            let sid = ctx.session_id.ok_or(CdpError::UNSUPPORTED_PARAMS)?;
            let obj = params.as_object().ok_or(CdpError::INVALID_PARAMS)?;
            if obj.keys().any(|k| k != "source" && k != "worldName") {
                return Err(CdpError::UNSUPPORTED_PARAMS);
            }
            let source = obj
                .get("source")
                .and_then(Value::as_str)
                .ok_or(CdpError::INVALID_PARAMS)?;
            if !source.is_empty() && !is_source_url_comment_only(source) {
                return Err(CdpError::UNSUPPORTED_PARAMS);
            }
            let mut world: Option<&str> = None;
            if let Some(w) = obj.get("worldName") {
                let w = w.as_str().ok_or(CdpError::INVALID_PARAMS)?;
                if w.contains('\0') {
                    return Err(CdpError::INVALID_PARAMS);
                }
                if w.len() > crate::target::MAX_WORLD_NAME_LEN {
                    return Err(CdpError::WORLD_NAME_TOO_LONG);
                }
                world = Some(w);
            }
            let id = ctx
                .state
                .registry()
                .add_init_script(sid, world)
                .map_err(|e| match e {
                    crate::target::CdpStateError::TooManyInitScripts { .. } => {
                        CdpError::INIT_SCRIPT_LIMIT_EXCEEDED
                    }
                    crate::target::CdpStateError::TooManyWorlds { .. } => CdpError::TOO_MANY_WORLDS,
                    crate::target::CdpStateError::IdExhausted => CdpError::SERVER_ERROR,
                    _ => CdpError::INVALID_PARAMS,
                })?;
            Ok(HandlerOutput::result(
                json!({ "identifier": id.to_string() }),
            ))
        })
    }
}

/// `Emulation.setFocusEmulationEnabled`（`CDP-2`・TASK-43.3m・#1041）。
///
/// `sessionId` 付きで `{"enabled": true}`（Playwright 既定値。AGENTS.md の CDP-6 例外）だけを受け、
/// 受理した印をセッション状態として保持して `{}` を返す（冪等）。検証順は [`PageSetLifecycleEventsEnabled`] と
/// 同じ: `sessionId` なしは `UNSUPPORTED_PARAMS`、`params` が非オブジェクトは `INVALID_PARAMS`、`enabled` 以外の
/// キーは `UNSUPPORTED_PARAMS`、`enabled` が無い・bool でないは `INVALID_PARAMS`、`enabled:false`（既定値以外）は
/// `UNSUPPORTED_PARAMS`、未知・閉じたセッションは `INVALID_PARAMS`。いずれも状態を変えない。止めたターゲット（`Runtime.runIfWaitingForDebugger` より前）でも
/// 受理する（Playwright は再開前に送る）。
///
/// 差異（`REPAIR-3`）: 保持値はどの API からも読まれず、今は観測できる効果が無い（フォーカス状態の
/// エミュレーションはしない）。将来は render（TASK-38.5）のフォーカス管理と接続する（別 issue）。
/// この成功は検証済みの値を実際に保持する状態変更で、検出回避のための一律成功ではない（`SEC-2`・`CDP-6`）。
/// UA・ヘッダ・`navigator`・画面・locale・タイムゾーンには触れない。
pub(crate) struct EmulationSetFocusEmulationEnabled;

impl CommandHandler for EmulationSetFocusEmulationEnabled {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move {
            let sid = ctx.session_id.ok_or(CdpError::UNSUPPORTED_PARAMS)?;
            let obj = params.as_object().ok_or(CdpError::INVALID_PARAMS)?;
            if obj.keys().any(|k| k != "enabled") {
                return Err(CdpError::UNSUPPORTED_PARAMS);
            }
            let enabled = obj
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or(CdpError::INVALID_PARAMS)?;
            // 既定値（true）以外は受理しない（CDP-6 例外は Playwright 既定値に限る）。
            if !enabled {
                return Err(CdpError::UNSUPPORTED_PARAMS);
            }
            ctx.state
                .registry()
                .set_focus_emulation(sid, enabled)
                .map_err(|_| CdpError::INVALID_PARAMS)?;
            Ok(HandlerOutput::result(json!({})))
        })
    }
}

/// `Emulation.setEmulatedMedia` で受理する media feature の Playwright 既定値（`playwright-core` 1.63.0 の
/// `newPage()` が送る 4 件。TASK-43.3m・#1041）。これ以外の name・value は受理しない。
const DEFAULT_MEDIA_FEATURES: [(&str, &str); 4] = [
    ("prefers-color-scheme", "light"),
    ("prefers-reduced-motion", "no-preference"),
    ("forced-colors", "none"),
    ("prefers-contrast", "no-preference"),
];

/// `Emulation.setEmulatedMedia` の `params` を検証し、Playwright 既定値と一致するときだけ `Ok` を返す。
///
/// トップレベルのキーは `media`・`features` の両方が必須（欠落・他のキーは `UNSUPPORTED_PARAMS`）。`media` は
/// 空文字のみ、`features` は既定の 4 件をちょうど 1 回ずつ（順不同）含む配列のみ受理する。型の不正は
/// `INVALID_PARAMS`、既定値以外・未知の name・重複・欠落・余分なキーは `UNSUPPORTED_PARAMS`。
/// 配列は 5 件以上を走査せず拒否する（無制限の走査を避ける）。
fn validate_default_emulated_media(obj: &serde_json::Map<String, Value>) -> Result<(), CdpError> {
    if obj.keys().any(|k| k != "media" && k != "features") {
        return Err(CdpError::UNSUPPORTED_PARAMS);
    }
    let media = obj
        .get("media")
        .ok_or(CdpError::UNSUPPORTED_PARAMS)?
        .as_str()
        .ok_or(CdpError::INVALID_PARAMS)?;
    let features = obj
        .get("features")
        .ok_or(CdpError::UNSUPPORTED_PARAMS)?
        .as_array()
        .ok_or(CdpError::INVALID_PARAMS)?;
    if !media.is_empty() {
        return Err(CdpError::UNSUPPORTED_PARAMS);
    }
    if features.len() > DEFAULT_MEDIA_FEATURES.len() {
        return Err(CdpError::UNSUPPORTED_PARAMS);
    }
    let mut seen = [false; DEFAULT_MEDIA_FEATURES.len()];
    for f in features {
        let fo = f.as_object().ok_or(CdpError::INVALID_PARAMS)?;
        let name = fo
            .get("name")
            .and_then(Value::as_str)
            .ok_or(CdpError::INVALID_PARAMS)?;
        let value = fo
            .get("value")
            .and_then(Value::as_str)
            .ok_or(CdpError::INVALID_PARAMS)?;
        if fo.len() != 2 {
            return Err(CdpError::UNSUPPORTED_PARAMS);
        }
        let idx = DEFAULT_MEDIA_FEATURES
            .iter()
            .position(|(n, v)| *n == name && *v == value)
            .ok_or(CdpError::UNSUPPORTED_PARAMS)?;
        let slot = seen.get_mut(idx).ok_or(CdpError::UNSUPPORTED_PARAMS)?;
        if *slot {
            return Err(CdpError::UNSUPPORTED_PARAMS);
        }
        *slot = true;
    }
    if seen.iter().all(|s| *s) {
        Ok(())
    } else {
        Err(CdpError::UNSUPPORTED_PARAMS)
    }
}

/// `Emulation.setEmulatedMedia`（`CDP-2`・TASK-43.3m・#1041）。
///
/// `sessionId` 付きで、Playwright 既定値（`media:""` と 4 件の既定 feature）だけを受理し、受理済みの印を
/// セッション状態に保持して `{}` を返す（冪等）。検証は `sessionId` なし（`UNSUPPORTED_PARAMS`）→ `params` が
/// 非オブジェクト（`INVALID_PARAMS`）→ 値の検証（[`validate_default_emulated_media`]）→ 未知・閉じたセッション
/// （`INVALID_PARAMS`）の順で、エラー時は状態を変えない。止めたターゲットでも受理する。
///
/// 差異（`REPAIR-3`）: 実際の media エミュレーションはしない。保持値は読まれず観測できる効果が無い。
/// 既定値以外（`print`・`prefers-color-scheme:dark` 等）は `-32602` で拒否する。将来は CSSOM の media 評価と
/// 接続する（別 issue）。この成功は検証済みの値を保持する状態変更で、一律成功ではない（`SEC-2`・`CDP-6`）。
/// UA・ヘッダ・`navigator`・画面・locale・タイムゾーンには触れない。
pub(crate) struct EmulationSetEmulatedMedia;

impl CommandHandler for EmulationSetEmulatedMedia {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move {
            let sid = ctx.session_id.ok_or(CdpError::UNSUPPORTED_PARAMS)?;
            let obj = params.as_object().ok_or(CdpError::INVALID_PARAMS)?;
            validate_default_emulated_media(obj)?;
            ctx.state
                .registry()
                .set_emulated_media_default(sid)
                .map_err(|_| CdpError::INVALID_PARAMS)?;
            Ok(HandlerOutput::result(json!({})))
        })
    }
}

/// `Emulation.setDeviceMetricsOverride` で受ける引数（決定記録 `docs/decisions/2026-11-25-device-metrics-exception.md`。
/// Playwright 1.63.0 と Puppeteer 25.12.0 が既定のビューポートの `newPage` で送る 2 つ。`RENDER-8`・`SEC-2`・TASK-133・MS-12）。
fn client_default_metrics() -> [(Value, (u32, u32)); 2] {
    [
        (
            json!({"mobile": false, "width": 1280, "height": 720, "screenWidth": 1280, "screenHeight": 720,
                "deviceScaleFactor": 1, "screenOrientation": {"angle": 0, "type": "landscapePrimary"}}),
            (1280, 720),
        ),
        (
            json!({"mobile": false, "width": 800, "height": 600, "deviceScaleFactor": 1,
                "screenOrientation": {"angle": 0, "type": "portraitPrimary"}}),
            (800, 600),
        ),
    ]
}

/// Emulation の大きさの指定の共通本体（`RENDER-8`・`SEC-2`・`CDP-2`・`CDP-3`・TASK-133）。
///
/// 描画層が無効（Servo ホスト未設定）なら引数を見ずに `-32601`（未実装と同じ）。`sessionId` なしは `UNSUPPORTED_PARAMS`、
/// 未知のセッションは `INVALID_PARAMS`。`size` が `None`（引数が受ける形でない）なら `UNSUPPORTED_PARAMS`。効かせるのは
/// 幅・高さだけで、プロファイルの描画全体（全ターゲット共通）の大きさになる。他の項目は保持しない。
fn apply_viewport(
    ctx: CommandContext<'_>,
    size: Option<(u32, u32)>,
) -> Result<HandlerOutput, CdpError> {
    require_host_session(&ctx)?;
    let (w, h) = size.ok_or(CdpError::UNSUPPORTED_PARAMS)?;
    match ctx.state.app_state().set_viewport(w, h) {
        Ok(()) => Ok(HandlerOutput::result(json!({}))),
        Err(RenderError::RenderingDisabled) => Err(CdpError::METHOD_NOT_FOUND),
        Err(_) => Err(CdpError::SERVER_ERROR),
    }
}

/// `Emulation.setDeviceMetricsOverride`: [`client_default_metrics`] の 2 つと完全に一致する引数だけ受ける（`RENDER-8`・`SEC-2`）。
pub(crate) struct EmulationSetDeviceMetricsOverride;

impl CommandHandler for EmulationSetDeviceMetricsOverride {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move {
            let size = client_default_metrics()
                .into_iter()
                .find_map(|(p, size)| (p == *params).then_some(size));
            apply_viewport(ctx, size)
        })
    }
}

/// `Emulation.clearDeviceMetricsOverride`: 引数なし（`{}`）だけ受け、既定の大きさ（1280x800）へ戻す（`RENDER-8`）。
pub(crate) struct EmulationClearDeviceMetricsOverride;

impl CommandHandler for EmulationClearDeviceMetricsOverride {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move {
            let empty = params.as_object().is_some_and(serde_json::Map::is_empty);
            apply_viewport(ctx, empty.then_some(DEFAULT_VIEWPORT))
        })
    }
}

/// `Emulation.setTouchEmulationEnabled`: `{enabled: false}` だけを、何もせず値を保持せずに受ける（Puppeteer が
/// `setDeviceMetricsOverride` と並べて送る。決定記録 2026-11-25-device-metrics-exception・`SEC-2`）。`enabled: true` は
/// `UNSUPPORTED_PARAMS`。描画層が無効なら `-32601`（大きさの指定と揃える）。
pub(crate) struct EmulationSetTouchEmulationEnabled;

impl CommandHandler for EmulationSetTouchEmulationEnabled {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move {
            require_host_session(&ctx)?;
            if *params != json!({"enabled": false}) {
                return Err(CdpError::UNSUPPORTED_PARAMS);
            }
            Ok(HandlerOutput::result(json!({})))
        })
    }
}

/// 描画層があり、`sessionId` が生きたセッションを指すことを確かめる（撮影・大きさの読み取りの前段。`RENDER-8`）。
/// 描画層が無ければ引数を見ずに `-32601`、`sessionId` なしは `UNSUPPORTED_PARAMS`、未知のセッションは `INVALID_PARAMS`。
/// 戻り値はセッションのターゲット。
pub(crate) fn require_host_session(ctx: &CommandContext<'_>) -> Result<TargetId, CdpError> {
    if !ctx.state.app_state().renderer().supports_viewport() {
        return Err(CdpError::METHOD_NOT_FOUND);
    }
    let sid = ctx.session_id.ok_or(CdpError::UNSUPPORTED_PARAMS)?;
    ctx.state
        .registry()
        .session_target(sid)
        .ok_or(CdpError::INVALID_PARAMS)
}

/// `Page.captureScreenshot` の引数を撮り方に直す（TASK-135・`CDP-8`・`RENDER-8`・`RENDER-9`）。受けるのは
/// Playwright 1.63.0・Puppeteer 25.12.0 の実測の形だけで、画像を変える値は `None`（呼び出し元が `UNSUPPORTED_PARAMS`）。
/// 返すのは撮る範囲。
///
/// - `format` は `"png"`、`optimizeForSpeed` は `false`、`fromSurface` は `true` だけ（どれも省略可。`quality` は受けない）
/// - `clip` は次の 2 つだけ
///   - 等倍で整数の範囲（大きさは 1 以上）。文書の座標のまま返し、今の表示範囲に収まるかは core が撮るときに見る。
///     収まる範囲は `captureBeyondViewport` で画像が変わらないため、どちらの値でも受ける（Puppeteer は `true` を付ける）
///   - 大きさが `null` のもの（`{x:0,y:0,width:null,height:null,scale:1}`）は、`captureBeyondViewport:false` のときだけ
///     ページ全体。Playwright の `fullPage` が送る（本体の JS は `body` の `scrollWidth` などを返さず、測る大きさが `null` になる）
/// - `captureBeyondViewport:true` は `clip` なしのときページ全体（Puppeteer の `fullPage`）
///
/// 大きさは変えない（`set_viewport` を呼ばない。`SEC-2`）。
fn screenshot_area(params: &Value) -> Option<FrozenArea> {
    let mut beyond = false;
    let mut clip = None;
    for (k, v) in params.as_object()? {
        match k.as_str() {
            "format" if *v == "png" => {}
            "optimizeForSpeed" if *v == false => {}
            "fromSurface" if *v == true => {}
            "captureBeyondViewport" => beyond = v.as_bool()?,
            "clip" => clip = Some(v),
            _ => return None,
        }
    }
    let Some(clip) = clip else {
        return Some(if beyond {
            FrozenArea::FullPage
        } else {
            FrozenArea::Viewport
        });
    };
    if !beyond && *clip == json!({"x": 0, "y": 0, "width": null, "height": null, "scale": 1}) {
        return Some(FrozenArea::FullPage);
    }
    let px = |key: &str| u32::try_from(clip.get(key)?.as_u64()?).ok();
    let (x, y, width, height) = (px("x")?, px("y")?, px("width")?, px("height")?);
    // 組み直した形と比べ、未知の項目と等倍以外を断る。
    if *clip != json!({"x": x, "y": y, "width": width, "height": height, "scale": 1})
        || width == 0
        || height == 0
    {
        return None;
    }
    Some(FrozenArea::Clip {
        x,
        y,
        width,
        height,
    })
}

/// 撮影が対象にする状態。既定の browser context は共有の状態（`None`）、ほかは自分のターゲットの状態（`PROF-7`・`RENDER-8`）。
/// まだ文書の無いターゲットは、文書の無い状態を返す。
fn shot_navigation(
    ctx: &CommandContext<'_>,
    target: &TargetId,
) -> Result<Option<Arc<NavigationState>>, CdpError> {
    let context = ctx
        .state
        .registry()
        .render_context(target)
        .map_err(|_| CdpError::INVALID_PARAMS)?;
    Ok(context.map(|_| ctx.state.navigations().get(target).unwrap_or_default()))
}

/// `Page.captureScreenshot`: 今の確定文書を PNG で撮り `{data: <base64>}` を返す（TASK-135・`CDP-8`・`RENDER-9`。
/// 設計 `docs/design/cdp-screenshot-frozen-render.md`「撮る流れ」の 1・10）。
///
/// 撮影は core の [`fandhe_browser_core::state::AppState::capture_frozen_screenshot_of`]（描画ゲートの 1 回の予約の中で、
/// 伏せた世代・操作モード・伏せる `textarea`・`select` や別の文書を含む文書を断り、伏せる `input` の値を空にした写しを
/// ページのスクリプトを走らせずに描いて撮る）を
/// 別スレッドで待つ。スクリプトが動く撮影（`AppState::capture_screenshot`）へは落とさない。既定の browser context の
/// セッションはプロファイルの今のページを撮り、ターゲットごとには撮り分けない（大きさの指定と同じくプロファイル全体。
/// `RENDER-8`）。ほかの browser context のセッションは、自分のターゲットの文書だけを撮る（`PROF-7`・TASK-116・MS-3）。
/// ページが無ければ `no document loaded`。断った・失敗したとき（`NotCapturable`・`Redacted`・`TooLarge`・`Stale`・
/// `Unsupported`〔写しを描けない・範囲を撮れない旧ホスト〕・`ViewportMismatch`〔照合の後に大きさが変わった〕・`Internal`〔http・https
/// 以外の URL（`about:blank` を含む）など〕）は、理由を分けずに固定文の `server error`（`-32000`）で、画像を返さない
/// （AGENTS.md「撮影の守りの範囲」）。
pub(crate) struct PageCaptureScreenshot;

impl CommandHandler for PageCaptureScreenshot {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move {
            let target = require_host_session(&ctx)?;
            let app = Arc::clone(ctx.state.app_state());
            let viewport = app.renderer().viewport().ok_or(CdpError::SERVER_ERROR)?;
            let area = screenshot_area(params).ok_or(CdpError::UNSUPPORTED_PARAMS)?;
            let own = shot_navigation(&ctx, &target)?;
            // 照合した大きさを渡し、描画層が撮影に使う大きさと同じロックの中で比べさせる（違えば撮らない。
            // 別の接続の `Emulation.setDeviceMetricsOverride` が間に挟まっても `clip` と違う画像を返さない）。
            let shot = run_blocking(move || {
                let nav = own.as_deref().unwrap_or(app.navigation());
                app.capture_frozen_screenshot_of(nav, area, Some(viewport))
            })
            .await
            .ok_or(CdpError::SERVER_ERROR)?;
            match shot {
                Ok(c) => {
                    let data = base64::encode(&c.screenshot.data).ok_or(CdpError::SERVER_ERROR)?;
                    Ok(HandlerOutput::result(json!({"data": data})))
                }
                Err(RenderError::RenderingDisabled) => Err(CdpError::METHOD_NOT_FOUND),
                Err(RenderError::PageNotLoaded) => Err(CdpError::NO_DOCUMENT),
                // 表示範囲からはみ出す `clip`。
                Err(RenderError::InvalidParams) => Err(CdpError::UNSUPPORTED_PARAMS),
                Err(_) => Err(CdpError::SERVER_ERROR),
            }
        })
    }
}

/// `Page.getLayoutMetrics`: 引数なし（`{}`）だけ受け、撮影と同じ写しの位置と、倍率 1 の定数を返す（TASK-135・`CDP-8`・#1874。
/// Playwright が表示範囲の撮影の前に `visualViewport` の `pageX`・`pageY`・`scale` を読む）。
///
/// 位置は [`fandhe_browser_core::state::AppState::frozen_scroll_of`] の値で、動かしていなければ 0。大きさ（`clientWidth`・
/// `clientHeight`・`contentSize`・`cssContentSize`）は、受理した画面の大きさを写さないため返さない（`SEC-2`・`CDP-6`。
/// AGENTS.md「CDP の stealth 系メソッド登録」）。
pub(crate) struct PageGetLayoutMetrics;

impl CommandHandler for PageGetLayoutMetrics {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move {
            let target = require_host_session(&ctx)?;
            if !params.as_object().is_some_and(serde_json::Map::is_empty) {
                return Err(CdpError::UNSUPPORTED_PARAMS);
            }
            let (own, app) = (
                shot_navigation(&ctx, &target)?,
                Arc::clone(ctx.state.app_state()),
            );
            let [x, y] = run_blocking(move || {
                app.frozen_scroll_of(own.as_deref().unwrap_or(app.navigation()))
            })
            .await
            .and_then(Result::ok)
            .ok_or(CdpError::SERVER_ERROR)?;
            let layout = json!({"pageX": x, "pageY": y});
            let visual = json!({"offsetX": 0, "offsetY": 0, "pageX": x, "pageY": y,
                "scale": 1, "zoom": 1});
            Ok(HandlerOutput::result(json!({
                "layoutViewport": layout, "visualViewport": visual,
                "cssLayoutViewport": layout, "cssVisualViewport": visual,
            })))
        })
    }
}
/// `Log.enable`・`Runtime.enable`・`Network.enable`（TASK-43.3j・#1038）・`Performance.enable`・`Audits.enable`（#1326）の共通本体（`CDP-2`・`CDP-3`）。
///
/// 検証順は [`PageEnable`] と同じ。`sessionId` なしは `UNSUPPORTED_PARAMS`、未知・閉じたセッションは
/// `INVALID_PARAMS`、`params` にキーがあれば黙って無視せず `UNSUPPORTED_PARAMS`（フラグは立てない）。
/// 成功時はセッションの有効フラグを立てて `{}` だけを返し、イベントは 0 件（`REPAIR-3`）。
/// 止めたターゲット（`Runtime.runIfWaitingForDebugger` より前）でも受理する。Playwright の `newPage()` が
/// 再開前に送るため。フラグは fetch・ヘッダ・UA に一切影響しない（`SEC-2`）。
fn enable_session_domain(
    ctx: CommandContext<'_>,
    params: &Value,
    d: SessionDomain,
) -> Result<HandlerOutput, CdpError> {
    let sid = ctx.session_id.ok_or(CdpError::UNSUPPORTED_PARAMS)?;
    let obj = params.as_object().ok_or(CdpError::INVALID_PARAMS)?;
    if !obj.is_empty() {
        return Err(CdpError::UNSUPPORTED_PARAMS);
    }
    ctx.state
        .registry()
        .enable_domain(sid, d)
        .map_err(|_| CdpError::INVALID_PARAMS)?;
    Ok(HandlerOutput::result(json!({})))
}

/// `Log.enable`（`CDP-2`・TASK-43.3j・#1038）。
///
/// セッションに有効フラグを立てて `{}` を返す（冪等）。差異（`REPAIR-3`）: `Log.entryAdded` は送らない。
/// 将来仕様は JS コンソール・fetch 失敗などのログ送出。この成功は実際の状態変更であり、
/// 検出回避の一律成功ではない（`SEC-2`・`CDP-6`）。検証は [`enable_session_domain`]。
pub(crate) struct LogEnable;

impl CommandHandler for LogEnable {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move { enable_session_domain(ctx, params, SessionDomain::Log) })
    }
}

/// `Runtime.enable`（`CDP-2`・TASK-43.3j・#1038・TASK-44.6・#1217）。
///
/// セッションに有効フラグを立てて `{}` を返す（冪等）。評価器（core の `ScriptContextHandle`）が有効で、
/// 今回の呼び出しで**初めて**有効化され、ターゲットが止まっておらず確定文書がある場合に限り、現在の文書の
/// main と作成済みの isolated world を `Runtime.executionContextCreated` として同伴する（`runtime.rs`）。
/// 2 回目以降・評価器が無効・止めたターゲット（文書なし）では 0 件（偽の `context.id` を見せない。
/// 止めたターゲットは [`RuntimeRunIfWaitingForDebugger`] の再開時に告知する）。
///
/// 差異（`REPAIR-3`）: `consoleAPICalled` は送らない。main world の contextId は告知するが、
/// そこへの評価（`Runtime.evaluate` の main world・`contextId` 省略）は仕様として固定文言の CDP エラーになる（評価できるのは isolated world。`runtime/evaluate.rs`・#1218）。実際の状態変更であり
/// 検出回避の一律成功ではない（`SEC-2`・`CDP-6`）。検証は [`enable_session_domain`] と同じ順。
pub(crate) struct RuntimeEnable;

impl CommandHandler for RuntimeEnable {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move {
            let sid = ctx.session_id.ok_or(CdpError::UNSUPPORTED_PARAMS)?;
            let obj = params.as_object().ok_or(CdpError::INVALID_PARAMS)?;
            if !obj.is_empty() {
                return Err(CdpError::UNSUPPORTED_PARAMS);
            }
            let newly = ctx
                .state
                .registry()
                .enable_domain(sid, SessionDomain::Runtime)
                .map_err(|_| CdpError::INVALID_PARAMS)?;
            let mut out = HandlerOutput::result(json!({}));
            if newly {
                for ev in crate::runtime::current_document_events(ctx.state, sid, false) {
                    out = out.with_event(ev);
                }
            }
            Ok(out)
        })
    }
}

/// `Network.enable`（`CDP-2`・TASK-43.3j・#1038）。
///
/// セッションに有効フラグを立てて `{}` を返す（冪等）。差異（`REPAIR-3`）: 有効化したセッションには、
/// `Page.navigate` が実際に取得した文書について `Network.requestWillBeSent`・`responseReceived`・
/// `loadingFinished` だけを送る（#1364・`CDP-4`。条件・順序・差異は `page::navigation_events`）。
/// `loadingFailed`・サブリソース・リダイレクト途中ホップは送らない（後続 issue で追跡）。バッファ系 params（`maxTotalBufferSize`・`maxResourceBufferSize`・
/// `maxPostDataSize`・`reportDirectSocketTraffic` 等）は未実装のため `UNSUPPORTED_PARAMS`。
/// フラグは fetch の挙動・ヘッダ・UA を何も変えない（`SEC-2`）。検証は [`enable_session_domain`]。
pub(crate) struct NetworkEnable;

impl CommandHandler for NetworkEnable {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move { enable_session_domain(ctx, params, SessionDomain::Network) })
    }
}

/// `Performance.enable`（`CDP-3`・#1326）。Puppeteer の `newPage()` が page session に送るため受理する。
///
/// セッションに有効フラグを立てて `{}` を返す（冪等）。フラグを保持するだけで、イベントも計測も行わない。
/// 差異（`REPAIR-3`）: `Performance.metrics` は送らず、`Performance.getMetrics`・`Performance.disable` は
/// 未実装で `-32601`。`timeDomain` 等の params は未実装のため `UNSUPPORTED_PARAMS`。
/// 実際に状態を変える成功であり、検出回避のための一律成功ではない。フラグは fetch・ヘッダ・UA・
/// `navigator`・画面を何も変えない（`SEC-2`・`CDP-6`）。検証は [`enable_session_domain`]。
pub(crate) struct PerformanceEnable;

impl CommandHandler for PerformanceEnable {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move { enable_session_domain(ctx, params, SessionDomain::Performance) })
    }
}

/// `Audits.enable`（`CDP-3`・#1326）。Puppeteer の `newPage()` が page session に送るため受理する。
///
/// セッションに有効フラグを立てて `{}` を返す（冪等）。フラグを保持するだけで、イベントも計測も行わない。
/// 差異（`REPAIR-3`）: `Audits.issueAdded` は送らず、`Audits.disable`・`Audits.checkContrast` 等は
/// 未実装で `-32601`。params は未実装のため非空なら `UNSUPPORTED_PARAMS`。
/// 実際に状態を変える成功であり、検出回避のための一律成功ではない。識別面には影響しない（`SEC-2`・`CDP-6`）。
/// 検証は [`enable_session_domain`]。
pub(crate) struct AuditsEnable;

impl CommandHandler for AuditsEnable {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move { enable_session_domain(ctx, params, SessionDomain::Audits) })
    }
}

/// `Page.getFrameTree`（`CDP-2`・TASK-43.3i・#1037）。
///
/// `sessionId` 付きで、メインフレームだけの `frameTree` を返す。`Page.enable` は前提にしない（Chromium と同じ）。
/// 読み取り専用で、遷移も状態作成もしない。`frame.id` は targetId（`Page.frameNavigated` と同じ値。TASK-43.3o・#1050）。
/// 止めたターゲットでも応答し、`url` は `about:blank`、`loaderId` は再開前後で同じ値
/// （[`crate::navigation::TargetNavigations::frame_snapshot`]）。
///
/// 差異（`REPAIR-3`）: `childFrames` は返さない（子フレームのモデルがない）。値を持たない
/// `securityOrigin`・`parentId`・`name` 等は偽の値で埋めず出さない。`mimeType` は固定値。遷移中・取得失敗後の
/// 値は `frame_snapshot` の doc を参照。`sessionId` なし・`params` にキーありは `UNSUPPORTED_PARAMS`、
/// 未知・閉じたセッションは `INVALID_PARAMS`。
pub(crate) struct PageGetFrameTree;

impl CommandHandler for PageGetFrameTree {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move {
            let sid = ctx.session_id.ok_or(CdpError::UNSUPPORTED_PARAMS)?;
            let obj = params.as_object().ok_or(CdpError::INVALID_PARAMS)?;
            if !obj.is_empty() {
                return Err(CdpError::UNSUPPORTED_PARAMS);
            }
            let state = ctx.state;
            let registry = state.registry();
            let tid = registry
                .session_target(sid)
                .ok_or(CdpError::INVALID_PARAMS)?;
            let snap = state
                .navigations()
                .frame_snapshot(registry, &tid)
                .ok_or(CdpError::INVALID_PARAMS)?;
            Ok(HandlerOutput::result(json!({
                "frameTree": {
                    "frame": {
                        "id": tid.as_str(),
                        "loaderId": snap.loader_id,
                        "url": snap.url,
                        "mimeType": MAIN_FRAME_MIME_TYPE,
                    },
                },
            })))
        })
    }
}

/// 接続状態の失敗を CDP エラーへ写す（入力値を含めない固定文言）。
fn conn_error(e: ConnStateError) -> CdpError {
    match e {
        ConnStateError::NotLive => CdpError::NO_CONNECTION,
        ConnStateError::Registry(_) => CdpError::SERVER_ERROR,
        // 有効な自動 attach と別種別の指定（先に `autoAttach:false` が要る。#1334）。
        ConnStateError::KindConflict => CdpError::UNSUPPORTED_PARAMS,
    }
}

/// `Browser.setDownloadBehavior`（`CDP-2`・`CDP-6`・`REPAIR-3`・TASK-43.3c）。
///
/// ダウンロード実行系（保存・`Browser.downloadWillBegin`・`downloadProgress` の送出）は未実装で、現状ダウンロードを
/// 行わない。実際に保証できる `deny`（`eventsEnabled` は省略・`true`・`false`）と `default`（`eventsEnabled` 省略または
/// `false`）だけを受理して保持する。`allow`・`allowAndName` と `default` + `eventsEnabled:true` は成功を装わず
/// `-32602`（`UNSUPPORTED_PARAMS`）で拒否する（Playwright の既定の `acceptDownloads` が送る `allowAndName` も拒否のまま）。
///
/// `deny` + `eventsEnabled:true`（TASK-43.3g）は Playwright の `newContext({acceptDownloads:false})` が送る組で、`deny` ではダウンロードが
/// 起きないためイベントは送出しない。`eventsEnabled` は型検証して保持するだけ。
///
/// - 検証: `downloadPath` を与えるなら絶対パス・`..` なし・NUL なし・長さ上限内。サーバーはそのパスに一切の
///   ファイル操作をしない（プロファイル境界・パストラバーサルを持ち込まない）
/// - スコープ: 接続スコープで、切断で破棄する（プロファイルへ永続化しない）。`browserContextId`（TASK-43.3d）を与えると
///   その context 単位で registry に保持し（context の破棄で消える）、文字列でない・書式不正・未知の ID は
///   `-32602`（`INVALID_PARAMS`）
/// - エラー: `sessionId` 付き（ブラウザドメインのコマンド）は拒否。接続なしは `NO_CONNECTION`
pub(crate) struct BrowserSetDownloadBehavior;

impl CommandHandler for BrowserSetDownloadBehavior {
    fn handle<'a>(
        &'a self,
        ctx: CommandContext<'a>,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<HandlerOutput, CdpError>> {
        Box::pin(async move {
            if ctx.session_id.is_some() {
                return Err(CdpError::UNSUPPORTED_PARAMS);
            }
            let context_id = match params.get("browserContextId") {
                None => None,
                Some(v) => {
                    let s = v.as_str().ok_or(CdpError::INVALID_PARAMS)?;
                    Some(BrowserContextId::parse(s).map_err(|_| CdpError::INVALID_PARAMS)?)
                }
            };
            let behavior = params
                .get("behavior")
                .and_then(Value::as_str)
                .and_then(DownloadBehavior::parse)
                .ok_or(CdpError::INVALID_PARAMS)?;
            let events_enabled = match params.get("eventsEnabled") {
                None => false,
                Some(Value::Bool(b)) => *b,
                Some(_) => return Err(CdpError::INVALID_PARAMS),
            };
            // 実行系が無く実際には保存もイベント送出もできないため、保証できない許可・イベント要求は
            // 成功を捏造せず拒否する（`CDP-6`・`REPAIR-3`）。受理するのは `deny`（`eventsEnabled` 不問。
            // ダウンロードが起きないので送出すべきイベントが無い）と、`eventsEnabled` なしの `default` のみ。
            let accepted = match behavior {
                DownloadBehavior::Deny => true,
                DownloadBehavior::Default => !events_enabled,
                _ => false,
            };
            if !accepted {
                return Err(CdpError::UNSUPPORTED_PARAMS);
            }
            // 不正な `downloadPath` は従来どおり拒否する。`deny` では保存しないためパスは保持しない。
            let download_path = match params.get("downloadPath") {
                None => None,
                Some(v) => {
                    let s = v.as_str().ok_or(CdpError::INVALID_PARAMS)?;
                    let p = validate_download_path(s).ok_or(CdpError::INVALID_PARAMS)?;
                    (behavior != DownloadBehavior::Deny).then_some(p)
                }
            };
            let conn = ctx.conn.ok_or(CdpError::NO_CONNECTION)?;
            let settings = DownloadSettings {
                behavior,
                download_path,
                events_enabled,
            };
            match context_id {
                // 存在確認と設定は registry の 1 回のロックで行う（破棄との競合を防ぐ）。
                Some(id) => ctx
                    .state
                    .registry()
                    .set_context_download(&id, settings)
                    .map_err(|_| CdpError::INVALID_PARAMS)?,
                None => ctx
                    .state
                    .conn_scoped()
                    .set_download(conn, settings)
                    .map_err(conn_error)?,
            }
            Ok(HandlerOutput::result(json!({})))
        })
    }
}

/// registry 上のターゲットの `targetInfo`。`browserContextId` は所属 context の実値
/// （Playwright の `CRBrowser._onAttachedToTarget` が必須とする。`CDP-2`）。`openerId` は実体がないため出さない。
fn page_target_info(t: &TargetInfo, attached: bool) -> Value {
    json!({
        "targetId": t.target_id().as_str(),
        "type": t.kind().as_str(),
        "title": t.url(),
        "url": t.url(),
        "attached": attached,
        "canAccessOpener": false,
        "browserContextId": t.browser_context_id().as_str(),
    })
}

/// ブラウザ自身の `targetInfo`。
/// tab 擬似ターゲットの `targetInfo`（#1334・`CDP-3`・`SEC-2`）。ページの実値（url・context）だけで組み立て、
/// `type:"tab"`・`targetId` は派生 ID。Chrome を装う値は載せない。
fn tab_target_info(page: &TargetInfo, attached: bool) -> Value {
    json!({
        "targetId": page.tab_id().as_str(),
        "type": "tab",
        "title": page.url(),
        "url": page.url(),
        "attached": attached,
        "canAccessOpener": false,
        "browserContextId": page.browser_context_id().as_str(),
    })
}

fn browser_target_info(browser_id: &str) -> Value {
    json!({
        "targetId": browser_id,
        "type": "browser",
        "title": "",
        "url": "",
        "attached": true,
        "canAccessOpener": false,
    })
}

/// `Browser.getVersion` の結果本体。定数のみから組み立てる。
fn version_result() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "product": PRODUCT,
        "userAgent": PRODUCT,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::{Authority, version_body};
    use crate::target::BrowserId;
    use fandhe_browser_core::render::{
        BoundingBox, ElementRef, ElementVisibility, ImageFormat, PageLoad, PageRef, Renderer,
        Screenshot, ScreenshotOptions,
    };

    #[test]
    fn sec2_browser_get_version_product_derives_from_core_user_agent() {
        let v = version_result();
        assert_eq!(v["product"], fandhe_browser_core::USER_AGENT);
        assert_eq!(v["userAgent"], fandhe_browser_core::USER_AGENT);
    }

    #[test]
    fn cdp2_browser_get_version_returns_real_values_only() {
        let v = version_result();
        let product = format!("fandhe-browser/{}", env!("CARGO_PKG_VERSION"));
        assert_eq!(
            v,
            json!({"protocolVersion": "1.3", "product": product, "userAgent": product})
        );
        assert!(v.get("revision").is_none() && v.get("jsVersion").is_none());
        let s = v.to_string();
        for bad in [
            "Chrome",
            "Chromium",
            "HeadlessChrome",
            "Mozilla",
            "AppleWebKit",
        ] {
            assert!(!s.contains(bad), "{bad} in {s}");
        }
    }

    #[test]
    fn cdp2_browser_get_version_matches_json_version() {
        let a = Authority::from_host_header(Some("127.0.0.1:9222")).unwrap();
        let b = BrowserId::parse("fixed-1").unwrap();
        let j: Value = serde_json::from_slice(&version_body(&a, &b).unwrap()).unwrap();
        let v = version_result();
        assert_eq!(v["product"], j["Browser"]);
        assert_eq!(v["userAgent"], j["User-Agent"]);
        assert_eq!(v["protocolVersion"], j["Protocol-Version"]);
    }

    #[test]
    fn cdp2_browser_target_info_has_real_values_only() {
        let v = json!({"targetInfo": browser_target_info("fixed-1")});
        assert_eq!(
            v,
            json!({"targetInfo": {"targetId": "fixed-1", "type": "browser", "title": "", "url": "", "attached": true, "canAccessOpener": false}})
        );
        let s = v.to_string();
        for bad in ["Chrome", "Chromium", "HeadlessChrome"] {
            assert!(!s.contains(bad), "{bad} in {s}");
        }
    }

    mod handlers {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use fandhe_browser_core::interactive::{
            HostDomSnapshot, InteractivePageId, build_interactive_document,
        };
        use fandhe_browser_core::render::{FrozenCapture, FrozenDom};
        use fandhe_browser_core::{AppState, NavigationResult};
        use fandhe_browser_profile::Profile;

        use super::*;
        use crate::conn_state::DownloadBehavior;
        use crate::protocol::{ConnId, Dispatcher};
        use crate::server::CdpState;
        use crate::target::{BrowserContextId, MAX_SESSIONS, SessionId, TargetKind};

        static COUNTER: AtomicUsize = AtomicUsize::new(0);

        /// 一時ディレクトリ（drop で再帰削除）。
        ///
        /// `new` が非 recursive の `create_dir`（既存パスなら失敗）で排他的に新規作成できた
        /// ディレクトリだけを保持するため、実行前から存在したパスを開いたり削除したりしない（PROF-1）。
        struct TempDir(std::path::PathBuf);

        impl TempDir {
            fn new() -> Self {
                let base = fandhe_browser_profile::test_base_dir();
                for _ in 0..64 {
                    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
                    let nanos = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.subsec_nanos())
                        .unwrap_or(0);
                    let candidate = base.join(format!(
                        "fandhe-cdp-compat-test-{}-{nanos}-{n}",
                        std::process::id()
                    ));
                    match std::fs::create_dir(&candidate) {
                        Ok(()) => return Self(candidate),
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                        Err(e) => panic!("create temp dir: {e}"),
                    }
                }
                panic!("failed to create a unique temp dir");
            }
        }

        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        fn state(dir: &TempDir) -> Arc<CdpState> {
            let profile = Arc::new(Profile::open(&dir.0).expect("profile open"));
            Arc::new(CdpState::new(Arc::new(AppState::with_disabled_renderer(
                profile,
            ))))
        }

        /// 接続 `conn`（None なら接続なし）で 1 リクエストを処理し、フレームを JSON で返す。
        async fn call(st: &Arc<CdpState>, conn: Option<ConnId>, text: &str) -> Vec<Value> {
            Dispatcher::builtin()
                .unwrap()
                .dispatch_on(st, conn, text)
                .await
                .into_frames()
                .iter()
                .map(|f| serde_json::from_str(f).unwrap())
                .collect()
        }

        fn err(code: i64, msg: &str, id: i64) -> Value {
            json!({"id": id, "error": {"code": code, "message": msg}})
        }

        fn auto_attach(id: i64, extra: &str) -> String {
            format!(r#"{{"id":{id},"method":"Target.setAutoAttach","params":{{{extra}}}}}"#)
        }

        fn dl(id: i64, extra: &str) -> String {
            format!(r#"{{"id":{id},"method":"Browser.setDownloadBehavior","params":{{{extra}}}}}"#)
        }

        fn open_conn(st: &Arc<CdpState>, n: u64) -> ConnId {
            let c = ConnId::new(n);
            st.open_connection(c);
            c
        }

        fn new_page(st: &Arc<CdpState>, url: &str) -> TargetId {
            st.registry().create_target(TargetKind::Page, url).unwrap()
        }

        const ON: &str = r#""autoAttach":true,"flatten":true"#;

        #[tokio::test]
        async fn cdp2_set_auto_attach_attaches_existing_targets_and_emits_events() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let t1 = new_page(&st, "about:blank");
            let t2 = new_page(&st, "https://example.test/");
            let req = auto_attach(
                7,
                r#""autoAttach":true,"waitForDebuggerOnStart":false,"flatten":true"#,
            );
            let f = call(&st, Some(c), &req).await;
            assert_eq!(f.len(), 3);
            assert_eq!(f[0], json!({"id": 7, "result": {}}));
            let expected = [(&t1, "about:blank"), (&t2, "https://example.test/")];
            for (ev, (t, url)) in f[1..].iter().zip(expected) {
                assert_eq!(ev["method"], "Target.attachedToTarget");
                assert!(ev.get("sessionId").is_none());
                let p = &ev["params"];
                assert_eq!(p["waitingForDebugger"], false);
                let sid = SessionId::parse(p["sessionId"].as_str().unwrap()).unwrap();
                assert_eq!(st.registry().session_target(&sid), Some(t.clone()));
                assert_eq!(
                    p["targetInfo"],
                    json!({
                        "targetId": t.as_str(), "type": "page", "title": url, "url": url,
                        "attached": true, "canAccessOpener": false,
                        "browserContextId": st.registry().default_browser_context().as_str()
                    })
                );
            }
            assert_eq!(st.registry().session_count(), 2);
        }

        #[tokio::test]
        async fn cdp2_set_auto_attach_is_idempotent() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let req = auto_attach(1, ON);
            assert_eq!(call(&st, Some(c), &req).await.len(), 1);
            new_page(&st, "about:blank");
            assert_eq!(call(&st, Some(c), &req).await.len(), 2);
            assert_eq!(call(&st, Some(c), &req).await.len(), 1);
            assert_eq!(st.registry().session_count(), 1);
        }

        #[tokio::test]
        async fn cdp2_set_auto_attach_rejects_bad_params_without_touching_registry() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            new_page(&st, "about:blank");
            let unsupported = err(-32602, "unsupported params", 1);
            let invalid = err(-32602, "invalid params", 1);
            let cases = [
                (
                    r#""autoAttach":true,"flatten":true,"filter":[{"type":"page","exclude":true}]"#,
                    &unsupported,
                ),
                (r#""autoAttach":true"#, &unsupported),
                (r#""autoAttach":true,"flatten":false"#, &unsupported),
                (r#""autoAttach":true,"flatten":"yes""#, &invalid),
                (r#""flatten":true"#, &invalid),
                (r#""autoAttach":"true","flatten":true"#, &invalid),
                (
                    r#""autoAttach":true,"flatten":true,"waitForDebuggerOnStart":1"#,
                    &invalid,
                ),
            ];
            for (extra, want) in cases {
                let f = call(&st, Some(c), &auto_attach(1, extra)).await;
                assert_eq!(f, vec![want.clone()], "{extra}");
            }
            // セッション付きは TASK-43.3l（#1040）で受理に変わった。未知のセッションは invalid params
            // （従来の unsupported params は「セッション付きは未実装」を意味しており、仕様の変更であって
            // 検査の弱体化ではない）。
            let with_session = r#"{"id":1,"method":"Target.setAutoAttach","sessionId":"S1","params":{"autoAttach":true,"flatten":true}}"#;
            assert_eq!(
                call(&st, Some(c), with_session).await,
                vec![
                    json!({"id":1,"sessionId":"S1","error":{"code":-32602,"message":"invalid params"}})
                ]
            );
            assert_eq!(
                call(&st, None, &auto_attach(1, ON)).await,
                vec![err(-32000, "no connection", 1)]
            );
            assert_eq!(st.registry().session_count(), 0);
        }

        #[tokio::test]
        async fn cdp2_set_auto_attach_false_detaches_and_emits_detached() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let t = new_page(&st, "about:blank");
            let foreign = st.registry().attach(&t).unwrap();
            let on = call(&st, Some(c), &auto_attach(1, ON)).await;
            let sid = on[1]["params"]["sessionId"].as_str().unwrap().to_owned();
            let off = call(&st, Some(c), &auto_attach(2, r#""autoAttach":false"#)).await;
            assert_eq!(off.len(), 2);
            assert_eq!(off[0], json!({"id": 2, "result": {}}));
            assert_eq!(
                off[1],
                json!({"method": "Target.detachedFromTarget", "params": {"sessionId": sid, "targetId": t.as_str()}})
            );
            assert_eq!(st.registry().session_count(), 1);
            assert_eq!(st.registry().session_target(&foreign), Some(t));
            let again = call(&st, Some(c), &auto_attach(3, r#""autoAttach":false"#)).await;
            assert_eq!(again.len(), 1);
        }

        #[tokio::test]
        async fn cdp7_set_auto_attach_session_limit_rolls_back_and_errors() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let t1 = new_page(&st, "about:blank");
            new_page(&st, "about:blank");
            for _ in 0..(MAX_SESSIONS - 1) {
                st.registry().attach(&t1).unwrap();
            }
            let before = st.registry().session_count();
            let f = call(&st, Some(c), &auto_attach(1, ON)).await;
            assert_eq!(f, vec![err(-32000, "server error", 1)]);
            assert_eq!(st.registry().session_count(), before);
        }

        #[tokio::test]
        async fn cdp7_reconcile_runs_on_error_paths_and_reports_vanished_sessions() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let t1 = new_page(&st, "about:blank");
            let on = call(&st, Some(c), &auto_attach(1, ON)).await;
            let sid = on[1]["params"]["sessionId"].as_str().unwrap().to_owned();
            // 未実装メソッドの応答（エラー）にも新ターゲットの attach が同伴する。
            let t2 = new_page(&st, "https://example.test/");
            let f = call(
                &st,
                Some(c),
                r#"{"id":2,"method":"Nope.nothing","params":{}}"#,
            )
            .await;
            assert_eq!(f.len(), 2);
            assert_eq!(f[0]["id"], 2);
            assert_eq!(f[1]["method"], "Target.attachedToTarget");
            assert_eq!(f[1]["params"]["targetInfo"]["targetId"], t2.as_str());
            // ターゲットが閉じられたら detachedFromTarget を送ってから所有記録を落とす。
            st.registry().close_target(&t1).unwrap();
            let f = call(
                &st,
                Some(c),
                r#"{"id":3,"method":"Nope.nothing","params":{}}"#,
            )
            .await;
            assert_eq!(f.len(), 2);
            assert_eq!(
                f[1],
                json!({"method": "Target.detachedFromTarget", "params": {"sessionId": sid, "targetId": t1.as_str()}})
            );
            assert_eq!(st.registry().session_count(), 1);
        }

        #[tokio::test]
        async fn cdp7_release_connection_frees_auto_attached_sessions_only() {
            let dir = TempDir::new();
            let st = state(&dir);
            let (c1, c2) = (open_conn(&st, 1), open_conn(&st, 2));
            new_page(&st, "about:blank");
            let req = auto_attach(1, ON);
            call(&st, Some(c1), &req).await;
            call(&st, Some(c2), &req).await;
            assert_eq!(st.registry().session_count(), 2);
            st.release_connection(c1);
            assert_eq!(st.registry().session_count(), 1);
            // 解放後の接続は状態を持てない。
            assert_eq!(
                call(&st, Some(c1), &req).await,
                vec![err(-32000, "no connection", 1)]
            );
            st.release_connection(c2);
            assert_eq!(st.registry().session_count(), 0);
        }

        #[tokio::test]
        async fn cdp2_set_download_behavior_stores_validated_settings_per_connection() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            assert_eq!(
                call(&st, Some(c), &dl(4, r#""behavior":"default""#)).await,
                vec![json!({"id":4,"result":{}})]
            );
            let s = st.conn_scoped().download(c).unwrap();
            assert_eq!(
                (s.behavior, s.download_path, s.events_enabled),
                (DownloadBehavior::Default, None, false)
            );
            assert_eq!(
                call(&st, Some(c), &dl(5, r#""behavior":"deny""#)).await,
                vec![json!({"id":5,"result":{}})]
            );
            let s = st.conn_scoped().download(c).unwrap();
            assert_eq!(
                (s.behavior, s.download_path, s.events_enabled),
                (DownloadBehavior::Deny, None, false)
            );
            st.release_connection(c);
            assert!(st.conn_scoped().download(c).is_none());
        }

        #[tokio::test]
        async fn cdp2_set_download_behavior_rejects_bad_params_and_keeps_previous() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            call(&st, Some(c), &dl(1, r#""behavior":"deny""#)).await;
            let tmp = std::env::temp_dir();
            let abs = serde_json::to_string(tmp.to_str().unwrap()).unwrap();
            let dotdot = serde_json::to_string(tmp.join("..").join("x").to_str().unwrap()).unwrap();
            let long = format!("\"{}\"", "a".repeat(5000));
            let invalid = err(-32602, "invalid params", 2);
            let unsupported = err(-32602, "unsupported params", 2);
            let cases: Vec<(String, Value)> = vec![
                (r#""behavior":"nope""#.into(), invalid.clone()),
                (r#""behavior":5"#.into(), invalid.clone()),
                (String::new(), invalid.clone()),
                // 実行系が無いため許可系・イベント有効は成功を装わず拒否する（CDP-6・REPAIR-3）。
                (r#""behavior":"allow""#.into(), unsupported.clone()),
                (
                    format!(
                        r#""behavior":"allowAndName","downloadPath":{abs},"eventsEnabled":true"#
                    ),
                    unsupported.clone(),
                ),
                (
                    r#""behavior":"allow","eventsEnabled":true"#.into(),
                    unsupported.clone(),
                ),
                (
                    r#""behavior":"default","eventsEnabled":true"#.into(),
                    unsupported.clone(),
                ),
                // パス検証（deny でも downloadPath を与えた場合は検証する）。
                (
                    r#""behavior":"deny","downloadPath":"relative/dir""#.into(),
                    invalid.clone(),
                ),
                (
                    format!(r#""behavior":"deny","downloadPath":{dotdot}"#),
                    invalid.clone(),
                ),
                (
                    r#""behavior":"deny","downloadPath":"/tmp/a\u0000b""#.into(),
                    invalid.clone(),
                ),
                (
                    format!(r#""behavior":"deny","downloadPath":{long}"#),
                    invalid.clone(),
                ),
                (
                    format!(r#""behavior":"deny","downloadPath":{abs},"eventsEnabled":"x""#),
                    invalid.clone(),
                ),
                // 書式は正しいが未知の browserContextId は invalid params（Chromium も失敗を返す）。
                (
                    r#""behavior":"deny","browserContextId":"X""#.into(),
                    invalid.clone(),
                ),
                (
                    r#""behavior":"deny","browserContextId":5"#.into(),
                    invalid.clone(),
                ),
                (
                    r#""behavior":"deny","browserContextId":"../x""#.into(),
                    invalid.clone(),
                ),
            ];
            for (extra, want) in cases {
                assert_eq!(
                    call(&st, Some(c), &dl(2, &extra)).await,
                    vec![want],
                    "{extra}"
                );
            }
            assert_eq!(
                st.conn_scoped().download(c).unwrap().behavior,
                DownloadBehavior::Deny
            );
            assert_eq!(
                call(&st, None, &dl(3, r#""behavior":"deny""#)).await,
                vec![err(-32000, "no connection", 3)]
            );
        }

        /// CDP-2・CDP-6・REPAIR-3: Playwright の `acceptDownloads:false` が送る `deny` + `eventsEnabled:true`
        /// を受理する。イベントは送出せず、`deny` では `downloadPath` を保持しない。
        #[tokio::test]
        async fn cdp2_set_download_behavior_accepts_deny_with_events_enabled() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            assert_eq!(
                call(
                    &st,
                    Some(c),
                    &dl(1, r#""behavior":"deny","eventsEnabled":true"#)
                )
                .await,
                vec![json!({"id":1,"result":{}})]
            );
            let s = st.conn_scoped().download(c).unwrap();
            assert_eq!(
                (s.behavior, s.download_path, s.events_enabled),
                (DownloadBehavior::Deny, None, true)
            );
            // 存在しない絶対パスでも成功し、パスは保持せず、ディレクトリも作らない。
            let missing = std::env::temp_dir().join("fandhe-cdp-no-such-dir-942");
            let p = serde_json::to_string(missing.to_str().unwrap()).unwrap();
            assert_eq!(
                call(
                    &st,
                    Some(c),
                    &dl(
                        2,
                        &format!(r#""behavior":"deny","downloadPath":{p},"eventsEnabled":false"#)
                    )
                )
                .await,
                vec![json!({"id":2,"result":{}})]
            );
            let s = st.conn_scoped().download(c).unwrap();
            assert_eq!(
                (s.behavior, s.download_path, s.events_enabled),
                (DownloadBehavior::Deny, None, false)
            );
            assert!(!missing.exists());
        }

        /// CDP-6: `deny` 受理後も `allow*` は拒否され、保持済みの設定は変わらない。
        #[tokio::test]
        async fn cdp6_set_download_behavior_rejects_allow_after_deny() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            call(
                &st,
                Some(c),
                &dl(1, r#""behavior":"deny","eventsEnabled":true"#),
            )
            .await;
            for b in ["allow", "allowAndName"] {
                let extra = format!(r#""behavior":"{b}","eventsEnabled":true"#);
                assert_eq!(
                    call(&st, Some(c), &dl(2, &extra)).await,
                    vec![err(-32602, "unsupported params", 2)],
                    "{b}"
                );
            }
            let s = st.conn_scoped().download(c).unwrap();
            assert_eq!(
                (s.behavior, s.download_path, s.events_enabled),
                (DownloadBehavior::Deny, None, true)
            );
        }

        /// CDP-2・CDP-7: `waitForDebuggerOnStart:true` を受理して保持する。既存ターゲットは
        /// `waitingForDebugger:false` で通知される（止める対象は以後の新ターゲットのみ）。
        #[tokio::test]
        async fn cdp2_set_auto_attach_accepts_wait_for_debugger_on_start() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            new_page(&st, "about:blank");
            let f = call(
                &st,
                Some(c),
                &auto_attach(
                    1,
                    r#""autoAttach":true,"waitForDebuggerOnStart":true,"flatten":true"#,
                ),
            )
            .await;
            assert_eq!(f.len(), 2);
            assert_eq!(f[0], json!({"id":1,"result":{}}));
            assert_eq!(f[1]["method"], "Target.attachedToTarget");
            assert_eq!(f[1]["params"]["waitingForDebugger"], false);
            assert!(st.conn_scoped().wait_for_debugger_on_start(c));
            // 再度の有効化は値を置き換える。
            call(
                &st,
                Some(c),
                &auto_attach(
                    2,
                    r#""autoAttach":true,"waitForDebuggerOnStart":false,"flatten":true"#,
                ),
            )
            .await;
            assert!(!st.conn_scoped().wait_for_debugger_on_start(c));
            call(
                &st,
                Some(c),
                &auto_attach(
                    3,
                    r#""autoAttach":true,"waitForDebuggerOnStart":true,"flatten":true"#,
                ),
            )
            .await;
            assert!(st.conn_scoped().wait_for_debugger_on_start(c));
            // autoAttach:false で戻る。
            call(&st, Some(c), &auto_attach(4, r#""autoAttach":false"#)).await;
            assert!(!st.conn_scoped().wait_for_debugger_on_start(c));
        }

        /// CDP-7: セッション上限で失敗した場合、`waitForDebuggerOnStart` の保持値は変わらない。
        #[tokio::test]
        async fn cdp7_set_auto_attach_failure_keeps_wait_for_debugger_value() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let t1 = new_page(&st, "about:blank");
            new_page(&st, "about:blank");
            for _ in 0..(MAX_SESSIONS - 1) {
                st.registry().attach(&t1).unwrap();
            }
            let f = call(
                &st,
                Some(c),
                &auto_attach(
                    1,
                    r#""autoAttach":true,"waitForDebuggerOnStart":true,"flatten":true"#,
                ),
            )
            .await;
            assert_eq!(f, vec![err(-32000, "server error", 1)]);
            assert!(!st.conn_scoped().wait_for_debugger_on_start(c));
        }

        fn create_ctx(id: i64) -> String {
            format!(
                r#"{{"id":{id},"method":"Target.createBrowserContext","params":{{"disposeOnDetach":true}}}}"#
            )
        }

        async fn make_context(st: &Arc<CdpState>, c: ConnId) -> BrowserContextId {
            let f = call(st, Some(c), &create_ctx(1)).await;
            BrowserContextId::parse(f[0]["result"]["browserContextId"].as_str().unwrap()).unwrap()
        }

        fn discover(id: i64, extra: &str) -> String {
            format!(r#"{{"id":{id},"method":"Target.setDiscoverTargets","params":{{{extra}}}}}"#)
        }

        fn created_ev(t: &TargetId, url: &str, attached: bool) -> Value {
            json!({"method":"Target.targetCreated","params":{"targetInfo":{
                "targetId": t.as_str(), "type":"page", "title": url, "url": url,
                "attached": attached, "canAccessOpener": false,
                "browserContextId": "00000000000000000000000000000001"}}})
        }

        fn destroyed_ev(t: &TargetId) -> Value {
            json!({"method":"Target.targetDestroyed","params":{"targetId": t.as_str()}})
        }

        fn ping(id: i64) -> String {
            format!(r#"{{"id":{id},"method":"Browser.getVersion"}}"#)
        }

        /// filter 省略（ページのみ通知。既存の page 経路のテストはこれで固定する）。tab を含む `[{}]` は
        /// `DISCOVER_ALL`（#1334）。
        const DISCOVER_ON: &str = r#""discover":true"#;
        const DISCOVER_ALL: &str = r#""discover":true,"filter":[{}]"#;

        #[tokio::test]
        async fn cdp3_set_discover_targets_announces_existing_targets_after_response() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let t1 = new_page(&st, "about:blank");
            let t2 = new_page(&st, "https://example.test/");
            let f = call(&st, Some(c), &discover(1, DISCOVER_ON)).await;
            assert_eq!(
                f,
                vec![
                    json!({"id":1,"result":{}}),
                    created_ev(&t1, "about:blank", false),
                    created_ev(&t2, "https://example.test/", false),
                ]
            );
        }

        #[tokio::test]
        async fn cdp3_set_discover_targets_reports_attached_for_attached_targets() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let t1 = new_page(&st, "about:blank");
            call(&st, Some(c), &auto_attach(1, ON)).await;
            let f = call(&st, Some(c), &discover(2, DISCOVER_ON)).await;
            assert_eq!(
                f,
                vec![
                    json!({"id":2,"result":{}}),
                    created_ev(&t1, "about:blank", true)
                ]
            );
        }

        #[tokio::test]
        async fn cdp3_set_discover_targets_is_idempotent_and_filter_may_be_omitted() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let t1 = new_page(&st, "about:blank");
            let f = call(&st, Some(c), &discover(1, r#""discover":true"#)).await;
            assert_eq!(
                f,
                vec![
                    json!({"id":1,"result":{}}),
                    created_ev(&t1, "about:blank", false)
                ]
            );
            let f = call(&st, Some(c), &discover(2, DISCOVER_ON)).await;
            assert_eq!(f, vec![json!({"id":2,"result":{}})]);
        }

        #[tokio::test]
        async fn cdp3_set_discover_targets_false_stops_events_and_reenable_replays() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let t1 = new_page(&st, "about:blank");
            call(&st, Some(c), &discover(1, DISCOVER_ON)).await;
            let f = call(&st, Some(c), &discover(2, r#""discover":false"#)).await;
            assert_eq!(f, vec![json!({"id":2,"result":{}})]);
            let _t2 = new_page(&st, "about:blank");
            st.registry().close_target(&t1).unwrap();
            assert_eq!(call(&st, Some(c), &ping(3)).await.len(), 1);
            // 再び有効にすると現存する全件を通知し直す。
            let f = call(&st, Some(c), &discover(4, DISCOVER_ON)).await;
            assert_eq!(f.len(), 2);
            assert_eq!(f[1]["method"], "Target.targetCreated");
        }

        #[tokio::test]
        async fn cdp3_create_target_emits_target_created_before_attached_and_response() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            call(&st, Some(c), &discover(1, DISCOVER_ON)).await;
            // discover だけ: [targetCreated, response]
            let f = call(
                &st,
                Some(c),
                r#"{"id":2,"method":"Target.createTarget","params":{"url":"about:blank"}}"#,
            )
            .await;
            assert_eq!(f.len(), 2);
            assert_eq!(f[0]["method"], "Target.targetCreated");
            assert_eq!(f[0]["params"]["targetInfo"]["attached"], false);
            let tid = f[1]["result"]["targetId"].as_str().unwrap().to_owned();
            assert_eq!(f[0]["params"]["targetInfo"]["targetId"], tid.as_str());
            // 自動 attach も有効: [targetCreated, attachedToTarget, response]
            call(&st, Some(c), &auto_attach(3, ON)).await;
            let f = call(
                &st,
                Some(c),
                r#"{"id":4,"method":"Target.createTarget","params":{"url":"about:blank"}}"#,
            )
            .await;
            assert_eq!(f.len(), 3);
            assert_eq!(f[0]["method"], "Target.targetCreated");
            assert_eq!(f[1]["method"], "Target.attachedToTarget");
            assert_eq!(f[2]["id"], 4);
            // 直後の reconcile で二重通知しない。
            assert_eq!(call(&st, Some(c), &ping(5)).await.len(), 1);
        }

        #[tokio::test]
        async fn cdp3_create_target_without_discover_emits_no_target_created() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let f = call(
                &st,
                Some(c),
                r#"{"id":1,"method":"Target.createTarget","params":{"url":"about:blank"}}"#,
            )
            .await;
            assert_eq!(f.len(), 1);
        }

        #[tokio::test]
        async fn cdp3_close_target_emits_target_destroyed_after_detached() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let t = new_page(&st, "about:blank");
            call(&st, Some(c), &auto_attach(1, ON)).await;
            call(&st, Some(c), &discover(2, DISCOVER_ON)).await;
            let f = call(
                &st,
                Some(c),
                &format!(
                    r#"{{"id":3,"method":"Target.closeTarget","params":{{"targetId":"{}"}}}}"#,
                    t.as_str()
                ),
            )
            .await;
            assert_eq!(f.len(), 3);
            assert_eq!(f[0], json!({"id":3,"result":{"success":true}}));
            assert_eq!(f[1]["method"], "Target.detachedFromTarget");
            assert_eq!(f[2], destroyed_ev(&t));
            assert_eq!(call(&st, Some(c), &ping(4)).await.len(), 1);
        }

        #[tokio::test]
        async fn cdp7_discover_notifies_other_connection_changes_once() {
            let dir = TempDir::new();
            let st = state(&dir);
            let a = open_conn(&st, 1);
            let b = open_conn(&st, 2);
            call(&st, Some(b), &discover(1, DISCOVER_ON)).await;
            let f = call(
                &st,
                Some(a),
                r#"{"id":1,"method":"Target.createTarget","params":{"url":"about:blank"}}"#,
            )
            .await;
            let tid = TargetId::parse(f[0]["result"]["targetId"].as_str().unwrap()).unwrap();
            let f = call(&st, Some(b), &ping(2)).await;
            assert_eq!(f.len(), 2);
            assert_eq!(f[1], created_ev(&tid, "about:blank", false));
            assert_eq!(call(&st, Some(b), &ping(3)).await.len(), 1);
            call(
                &st,
                Some(a),
                &format!(
                    r#"{{"id":2,"method":"Target.closeTarget","params":{{"targetId":"{}"}}}}"#,
                    tid.as_str()
                ),
            )
            .await;
            let f = call(&st, Some(b), &ping(4)).await;
            assert_eq!(f.len(), 2);
            assert_eq!(f[1], destroyed_ev(&tid));
            assert_eq!(call(&st, Some(b), &ping(5)).await.len(), 1);
        }

        #[tokio::test]
        async fn cdp7_discover_reenable_reports_destroyed_targets() {
            let dir = TempDir::new();
            let st = state(&dir);
            let a = open_conn(&st, 1);
            let t = new_page(&st, "about:blank");
            call(&st, Some(a), &discover(1, DISCOVER_ON)).await;
            // 他接続が閉じた後に discover:true を再送しても targetDestroyed が届く。
            st.registry().close_target(&t).unwrap();
            let f = call(&st, Some(a), &discover(2, DISCOVER_ON)).await;
            assert_eq!(f, vec![json!({"id":2,"result":{}}), destroyed_ev(&t)]);
            assert_eq!(call(&st, Some(a), &ping(3)).await.len(), 1);
        }

        #[tokio::test]
        async fn cdp3_discover_notifications_precede_handler_attached_events() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            call(&st, Some(c), &discover(1, DISCOVER_ON)).await;
            let _t = new_page(&st, "about:blank");
            let f = call(
                &st,
                Some(c),
                &auto_attach(
                    2,
                    r#""autoAttach":true,"waitForDebuggerOnStart":false,"flatten":true"#,
                ),
            )
            .await;
            let methods: Vec<&str> = f.iter().filter_map(|v| v["method"].as_str()).collect();
            assert_eq!(
                methods,
                vec!["Target.targetCreated", "Target.attachedToTarget"]
            );
        }

        #[tokio::test]
        async fn cdp7_discover_hides_other_connections_contexts() {
            let dir = TempDir::new();
            let st = state(&dir);
            let a = open_conn(&st, 1);
            let b = open_conn(&st, 2);
            let ctx = make_context(&st, b).await;
            let _hidden = st
                .registry()
                .create_target_in(&ctx, TargetKind::Page, "about:blank")
                .unwrap();
            let f = call(&st, Some(a), &discover(1, DISCOVER_ON)).await;
            assert_eq!(f, vec![json!({"id":1,"result":{}})]);
            // 所有者の B には通知される。
            let f = call(&st, Some(b), &discover(1, DISCOVER_ON)).await;
            assert_eq!(f.len(), 2);
            // B の切断で context ごと消えても A には何も届かない。
            st.release_connection(b);
            assert_eq!(call(&st, Some(a), &ping(2)).await.len(), 1);
        }

        #[tokio::test]
        async fn cdp7_discover_reports_registry_direct_changes() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            call(&st, Some(c), &discover(1, DISCOVER_ON)).await;
            let t = new_page(&st, "about:blank");
            let f = call(&st, Some(c), &ping(2)).await;
            assert_eq!(f.len(), 2);
            assert_eq!(f[1], created_ev(&t, "about:blank", false));
            st.registry().close_target(&t).unwrap();
            let f = call(&st, Some(c), &ping(3)).await;
            assert_eq!(f[1], destroyed_ev(&t));
        }

        #[tokio::test]
        async fn cdp3_set_discover_targets_rejects_bad_params_without_state_change() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let _t = new_page(&st, "about:blank");
            let unsupported = |id: i64| err(-32602, "unsupported params", id);
            let invalid = |id: i64| err(-32602, "invalid params", id);
            for (i, extra) in [
                r#""discover":true,"filter":[]"#,
                r#""discover":true,"filter":[{},{}]"#,
                r#""discover":true,"filter":[{"type":"page"}]"#,
                r#""discover":true,"filter":[{"exclude":true}]"#,
                r#""discover":true,"filter":{}"#,
                r#""discover":true,"filter":null"#,
                r#""discover":false,"filter":[{"type":"page"}]"#,
                r#""discover":true,"x":1"#,
            ]
            .iter()
            .enumerate()
            {
                let id = i as i64 + 1;
                let f = call(&st, Some(c), &discover(id, extra)).await;
                assert_eq!(f, vec![unsupported(id)], "{extra}");
            }
            for (id, extra) in [(20, r#""filter":[{}]"#), (21, r#""discover":"yes""#)] {
                let f = call(&st, Some(c), &discover(id, extra)).await;
                assert_eq!(f, vec![invalid(id)], "{extra}");
            }
            let f = call(
                &st,
                Some(c),
                r#"{"id":22,"method":"Target.setDiscoverTargets","params":[]}"#,
            )
            .await;
            assert_eq!(f, vec![invalid(22)]);
            let f = call(
                &st,
                Some(c),
                r#"{"id":23,"sessionId":"S1","method":"Target.setDiscoverTargets","params":{"discover":true}}"#,
            )
            .await;
            assert_eq!(
                f,
                vec![
                    json!({"id":23,"sessionId":"S1","error":{"code":-32602,"message":"unsupported params"}})
                ]
            );
            let f = call(&st, None, &discover(24, DISCOVER_ON)).await;
            assert_eq!(f, vec![err(-32000, "no connection", 24)]);
            // 拒否しても状態は変わらない（後続のコマンドに通知が付かない）。
            assert_eq!(call(&st, Some(c), &ping(30)).await.len(), 1);
        }

        #[tokio::test]
        async fn cdp7_set_discover_targets_after_release_returns_no_connection() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            st.release_connection(c);
            let f = call(&st, Some(c), &discover(1, DISCOVER_ON)).await;
            assert_eq!(f, vec![err(-32000, "no connection", 1)]);
        }

        #[tokio::test]
        async fn cdp7_discover_is_bounded_by_max_targets() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            for _ in 0..crate::target::MAX_TARGETS {
                new_page(&st, "about:blank");
            }
            let f = call(&st, Some(c), &discover(1, DISCOVER_ON)).await;
            assert_eq!(f.len(), 1 + crate::target::MAX_TARGETS);
            // 上限超過の createTarget は従来どおり失敗し、通知も増えない。
            let f = call(
                &st,
                Some(c),
                r#"{"id":2,"method":"Target.createTarget","params":{"url":"about:blank"}}"#,
            )
            .await;
            assert_eq!(f, vec![err(-32000, "server error", 2)]);
            assert_eq!(call(&st, Some(c), &ping(3)).await.len(), 1);
        }

        #[tokio::test]
        async fn cdp3_get_browser_contexts_returns_empty_without_contexts() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let f = call(
                &st,
                Some(c),
                r#"{"id":1,"method":"Target.getBrowserContexts"}"#,
            )
            .await;
            assert_eq!(f, vec![json!({"id":1,"result":{"browserContextIds":[]}})]);
            let f = call(
                &st,
                Some(c),
                r#"{"id":2,"method":"Target.getBrowserContexts","params":{}}"#,
            )
            .await;
            assert_eq!(f, vec![json!({"id":2,"result":{"browserContextIds":[]}})]);
        }

        #[tokio::test]
        async fn cdp3_get_browser_contexts_returns_created_context_ids() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            make_context(&st, c).await;
            make_context(&st, c).await;
            let f = call(
                &st,
                Some(c),
                r#"{"id":5,"method":"Target.getBrowserContexts"}"#,
            )
            .await;
            assert_eq!(
                f,
                vec![json!({"id":5,"result":{"browserContextIds":[
                    "00000000000000000000000000000002",
                    "00000000000000000000000000000003"
                ]}})]
            );
        }

        #[tokio::test]
        async fn cdp7_get_browser_contexts_excludes_other_connections_contexts() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c1 = open_conn(&st, 1);
            let c2 = open_conn(&st, 2);
            make_context(&st, c1).await;
            let f = call(
                &st,
                Some(c2),
                r#"{"id":1,"method":"Target.getBrowserContexts"}"#,
            )
            .await;
            assert_eq!(f, vec![json!({"id":1,"result":{"browserContextIds":[]}})]);
            let f = call(
                &st,
                Some(c1),
                r#"{"id":2,"method":"Target.getBrowserContexts"}"#,
            )
            .await;
            assert_eq!(
                f,
                vec![
                    json!({"id":2,"result":{"browserContextIds":["00000000000000000000000000000002"]}})
                ]
            );
        }

        #[tokio::test]
        async fn cdp7_get_browser_contexts_after_release_returns_no_connection() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            make_context(&st, c).await;
            st.release_connection(c);
            let f = call(
                &st,
                Some(c),
                r#"{"id":1,"method":"Target.getBrowserContexts"}"#,
            )
            .await;
            assert_eq!(f, vec![err(-32000, "no connection", 1)]);
        }

        #[tokio::test]
        async fn cdp2_get_browser_contexts_rejects_session_params_and_requires_connection() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let f = call(
                &st,
                Some(c),
                r#"{"id":1,"sessionId":"S1","method":"Target.getBrowserContexts"}"#,
            )
            .await;
            assert_eq!(
                f,
                vec![
                    json!({"id":1,"sessionId":"S1","error":{"code":-32602,"message":"unsupported params"}})
                ]
            );
            let f = call(
                &st,
                Some(c),
                r#"{"id":1,"method":"Target.getBrowserContexts","params":{"x":1}}"#,
            )
            .await;
            assert_eq!(f, vec![err(-32602, "unsupported params", 1)]);
            let f = call(
                &st,
                None,
                r#"{"id":1,"method":"Target.getBrowserContexts"}"#,
            )
            .await;
            assert_eq!(f, vec![err(-32000, "no connection", 1)]);
            assert_eq!(st.registry().browser_context_count(), 0);
        }

        #[tokio::test]
        async fn cdp2_create_browser_context_returns_id_and_registers_owned_context() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let f = call(&st, Some(c), &create_ctx(10)).await;
            assert_eq!(
                f,
                vec![
                    json!({"id":10,"result":{"browserContextId":"00000000000000000000000000000002"}})
                ]
            );
            let id = BrowserContextId::parse("00000000000000000000000000000002").unwrap();
            assert!(st.registry().has_browser_context(&id));
            assert_eq!(st.conn_scoped().owned_contexts(c), Ok(vec![id]));
            // 2 つ目は別 ID。
            let f = call(&st, Some(c), &create_ctx(11)).await;
            assert_eq!(
                f[0]["result"]["browserContextId"],
                "00000000000000000000000000000003"
            );
        }

        #[tokio::test]
        async fn cdp2_create_browser_context_rejects_unsupported_params() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let unsupported = err(-32602, "unsupported params", 1);
            let invalid = err(-32602, "invalid params", 1);
            let cases = [
                (
                    r#""disposeOnDetach":true,"proxyServer":"http://p:1""#,
                    &unsupported,
                ),
                (
                    r#""disposeOnDetach":true,"proxyBypassList":"a""#,
                    &unsupported,
                ),
                (
                    r#""disposeOnDetach":true,"originsWithUniversalNetworkAccess":[]"#,
                    &unsupported,
                ),
                ("", &unsupported),
                (r#""disposeOnDetach":false"#, &unsupported),
                (r#""disposeOnDetach":"true""#, &invalid),
                (r#""disposeOnDetach":1"#, &invalid),
            ];
            for (extra, want) in cases {
                let req = format!(
                    r#"{{"id":1,"method":"Target.createBrowserContext","params":{{{extra}}}}}"#
                );
                assert_eq!(
                    call(&st, Some(c), &req).await,
                    vec![want.clone()],
                    "{extra}"
                );
            }
            let with_session = r#"{"id":1,"method":"Target.createBrowserContext","sessionId":"S1","params":{"disposeOnDetach":true}}"#;
            assert_eq!(
                call(&st, Some(c), with_session).await,
                vec![
                    json!({"id":1,"sessionId":"S1","error":{"code":-32602,"message":"unsupported params"}})
                ]
            );
            assert_eq!(
                call(&st, None, &create_ctx(1)).await,
                vec![err(-32000, "no connection", 1)]
            );
            assert_eq!(st.registry().browser_context_count(), 0);
        }

        #[tokio::test]
        async fn cdp7_create_browser_context_limit_returns_server_error() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            for i in 0..crate::target::MAX_BROWSER_CONTEXTS {
                let f = call(&st, Some(c), &create_ctx(i as i64)).await;
                assert!(f[0].get("result").is_some(), "{i}");
            }
            assert_eq!(
                call(&st, Some(c), &create_ctx(99)).await,
                vec![err(-32000, "server error", 99)]
            );
            assert_eq!(
                st.registry().browser_context_count(),
                crate::target::MAX_BROWSER_CONTEXTS
            );
        }

        #[tokio::test]
        async fn cdp7_release_connection_disposes_owned_contexts_and_their_targets() {
            let dir = TempDir::new();
            let st = state(&dir);
            let (c1, c2) = (open_conn(&st, 1), open_conn(&st, 2));
            let keep = new_page(&st, "about:blank");
            let ctx = make_context(&st, c1).await;
            let t = st
                .registry()
                .create_target_in(&ctx, TargetKind::Page, "about:blank")
                .unwrap();
            // c2 は自動 attach で context 内のターゲットにも attach する。
            let on = call(&st, Some(c2), &auto_attach(1, ON)).await;
            assert_eq!(on.len(), 3);
            let sid = on
                .iter()
                .find(|e| e["params"]["targetInfo"]["targetId"] == t.as_str())
                .unwrap()["params"]["sessionId"]
                .as_str()
                .unwrap()
                .to_owned();
            st.release_connection(c1);
            assert!(!st.registry().has_browser_context(&ctx));
            assert!(st.registry().target(&t).is_none());
            assert!(st.registry().target(&keep).is_some());
            // c2 は次のコマンドで detach を通知される。
            let f = call(
                &st,
                Some(c2),
                r#"{"id":2,"method":"Nope.nothing","params":{}}"#,
            )
            .await;
            assert_eq!(f.len(), 2);
            assert_eq!(
                f[1],
                json!({"method": "Target.detachedFromTarget", "params": {"sessionId": sid, "targetId": t.as_str()}})
            );
            assert_eq!(st.registry().session_count(), 1);
        }

        #[tokio::test]
        async fn cdp2_target_info_includes_browser_context_id() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let existing = new_page(&st, "about:blank");
            let ctx = make_context(&st, c).await;
            let created = st
                .registry()
                .create_target_in(&ctx, TargetKind::Page, "about:blank")
                .unwrap();
            let default = st.registry().default_browser_context();
            for (t, want) in [(&existing, default.as_str()), (&created, ctx.as_str())] {
                let req = format!(
                    r#"{{"id":3,"method":"Target.getTargetInfo","params":{{"targetId":"{}"}}}}"#,
                    t.as_str()
                );
                let f = call(&st, Some(c), &req).await;
                assert_eq!(f[0]["result"]["targetInfo"]["browserContextId"], want);
            }
            let f = call(&st, Some(c), &auto_attach(4, ON)).await;
            assert_eq!(f.len(), 3);
            assert_eq!(
                f[1]["params"]["targetInfo"]["browserContextId"],
                default.as_str()
            );
            assert_eq!(
                f[2]["params"]["targetInfo"]["browserContextId"],
                ctx.as_str()
            );
            // ブラウザ自身の targetInfo には載せない。
            let f = call(
                &st,
                Some(c),
                r#"{"id":5,"method":"Target.getTargetInfo","params":{}}"#,
            )
            .await;
            assert!(
                f[0]["result"]["targetInfo"]
                    .get("browserContextId")
                    .is_none()
            );
        }

        /// CDP-2・CDP-6・REPAIR-3: Playwright の `newContext({acceptDownloads:false})` が送る
        /// `deny` + `eventsEnabled:true` + 絶対 `downloadPath` + `browserContextId` を受理し、context に保持する。
        #[tokio::test]
        async fn cdp2_set_download_behavior_with_browser_context_id_accepts_deny() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let ctx = make_context(&st, c).await;
            let missing = std::env::temp_dir().join("fandhe-cdp-no-such-dir-909");
            let p = serde_json::to_string(missing.to_str().unwrap()).unwrap();
            let extra = format!(
                r#""behavior":"deny","browserContextId":"{}","downloadPath":{p},"eventsEnabled":true"#,
                ctx.as_str()
            );
            assert_eq!(
                call(&st, Some(c), &dl(2, &extra)).await,
                vec![json!({"id":2,"result":{}})]
            );
            let s = st.registry().context_download(&ctx).unwrap();
            assert_eq!(
                (s.behavior, s.download_path, s.events_enabled),
                (DownloadBehavior::Deny, None, true)
            );
            // 接続単位の設定には影響しない。ディレクトリも作らない。
            assert!(st.conn_scoped().download(c).is_none());
            assert!(!missing.exists());
            // 破棄で設定も消える。
            st.release_connection(c);
            assert!(st.registry().context_download(&ctx).is_none());
        }

        #[tokio::test]
        async fn cdp6_set_download_behavior_with_browser_context_id_rejects_allow() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let ctx = make_context(&st, c).await;
            for b in ["allow", "allowAndName"] {
                let extra = format!(
                    r#""behavior":"{b}","browserContextId":"{}","eventsEnabled":true"#,
                    ctx.as_str()
                );
                assert_eq!(
                    call(&st, Some(c), &dl(2, &extra)).await,
                    vec![err(-32602, "unsupported params", 2)],
                    "{b}"
                );
            }
            assert!(st.registry().context_download(&ctx).is_none());
            // 破棄済み context への設定は invalid params。
            st.release_connection(c);
            let c2 = open_conn(&st, 2);
            let extra = format!(r#""behavior":"deny","browserContextId":"{}""#, ctx.as_str());
            assert_eq!(
                call(&st, Some(c2), &dl(3, &extra)).await,
                vec![err(-32602, "invalid params", 3)]
            );
        }

        #[tokio::test]
        async fn cdp2_set_download_behavior_is_isolated_between_connections() {
            let dir = TempDir::new();
            let st = state(&dir);
            let (c1, c2) = (open_conn(&st, 1), open_conn(&st, 2));
            call(&st, Some(c1), &dl(1, r#""behavior":"deny""#)).await;
            assert!(st.conn_scoped().download(c1).is_some());
            assert!(st.conn_scoped().download(c2).is_none());
        }

        fn close_req(id: i64, tid: &str) -> String {
            format!(
                r#"{{"id":{id},"method":"Target.closeTarget","params":{{"targetId":"{tid}"}}}}"#
            )
        }

        fn detached(t: &TargetId, s: &str) -> Value {
            json!({"method":"Target.detachedFromTarget","params":{"sessionId":s,"targetId":t.as_str()}})
        }

        #[tokio::test]
        async fn cdp2_close_target_returns_success_then_detaches_once() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let t = new_page(&st, "about:blank");
            let f = call(&st, Some(c), &auto_attach(1, ON)).await;
            let sid = f[1]["params"]["sessionId"].as_str().unwrap().to_owned();
            let f = call(&st, Some(c), &close_req(2, t.as_str())).await;
            assert_eq!(
                f,
                vec![
                    json!({"id":2,"result":{"success":true}}),
                    detached(&t, &sid)
                ]
            );
            assert!(st.registry().target(&t).is_none());
            assert_eq!(st.registry().session_count(), 0);
            // 二重送出しない。
            let f = call(&st, Some(c), r#"{"id":3,"method":"Browser.getVersion"}"#).await;
            assert_eq!(f.len(), 1);
            // 閉じたターゲットは getTargetInfo で引けない。
            let req = format!(
                r#"{{"id":4,"method":"Target.getTargetInfo","params":{{"targetId":"{}"}}}}"#,
                t.as_str()
            );
            assert_eq!(
                call(&st, Some(c), &req).await,
                vec![err(-32602, "invalid params", 4)]
            );
            // 接続・ブラウザ ID は使い続けられる。
            let f = call(&st, Some(c), r#"{"id":5,"method":"Target.getTargetInfo"}"#).await;
            assert_eq!(
                f[0]["result"]["targetInfo"]["targetId"],
                st.browser_id().as_str()
            );
            assert!(st.navigations().get(&t).is_none());
        }

        #[tokio::test]
        async fn cdp2_close_target_without_attach_emits_only_response() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let t = new_page(&st, "about:blank");
            let f = call(&st, Some(c), &close_req(1, t.as_str())).await;
            assert_eq!(f, vec![json!({"id":1,"result":{"success":true}})]);
        }

        #[tokio::test]
        async fn sec2_close_target_rejects_unknown_invalid_and_browser_id() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let t = new_page(&st, "about:blank");
            let bad = err(-32602, "invalid params", 1);
            let ghost = "FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF";
            for req in [
                close_req(1, ghost),
                close_req(1, "bad id!"),
                close_req(1, st.browser_id().as_str()),
                r#"{"id":1,"method":"Target.closeTarget","params":{"targetId":5}}"#.to_owned(),
                r#"{"id":1,"method":"Target.closeTarget","params":{}}"#.to_owned(),
            ] {
                assert_eq!(call(&st, Some(c), &req).await, vec![bad.clone()], "{req}");
            }
            assert!(st.registry().target(&t).is_some());
        }

        /// 新規構築直後の最初のページ ID がブラウザ ID と衝突せず、閉じられて
        /// `detachedFromTarget` が送られる一方、ブラウザ ID は拒否される（`CDP-2`・`SEC-2`）。
        #[tokio::test]
        async fn cdp2_close_target_first_page_on_fresh_state_is_closable() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let t = new_page(&st, "about:blank");
            assert_ne!(t.as_str(), st.browser_id().as_str());
            let f = call(&st, Some(c), &auto_attach(1, ON)).await;
            let sid = f[1]["params"]["sessionId"].as_str().unwrap().to_owned();
            assert_eq!(
                call(&st, Some(c), &close_req(2, t.as_str())).await,
                vec![
                    json!({"id":2,"result":{"success":true}}),
                    detached(&t, &sid)
                ]
            );
            assert!(st.registry().target(&t).is_none());
            assert_eq!(
                call(&st, Some(c), &close_req(3, st.browser_id().as_str())).await,
                vec![err(-32602, "invalid params", 3)]
            );
        }

        #[tokio::test]
        async fn cdp7_close_target_rejects_other_connections_context() {
            let dir = TempDir::new();
            let st = state(&dir);
            let (a, b) = (open_conn(&st, 1), open_conn(&st, 2));
            let ctx = make_context(&st, a).await;
            let t = st
                .registry()
                .create_target_in(&ctx, TargetKind::Page, "about:blank")
                .unwrap();
            assert_eq!(
                call(&st, Some(b), &close_req(1, t.as_str())).await,
                vec![err(-32602, "invalid params", 1)]
            );
            assert!(st.registry().target(&t).is_some());
            assert_eq!(
                call(&st, Some(a), &close_req(2, t.as_str())).await,
                vec![json!({"id":2,"result":{"success":true}})]
            );
            assert!(st.registry().target(&t).is_none());
        }

        #[tokio::test]
        async fn cdp7_close_target_notifies_other_connection_once() {
            let dir = TempDir::new();
            let st = state(&dir);
            let (a, b) = (open_conn(&st, 1), open_conn(&st, 2));
            let t = new_page(&st, "about:blank");
            call(&st, Some(a), &auto_attach(1, ON)).await;
            let fb = call(&st, Some(b), &auto_attach(1, ON)).await;
            let sb = fb[1]["params"]["sessionId"].as_str().unwrap().to_owned();
            let f = call(&st, Some(a), &close_req(2, t.as_str())).await;
            assert_eq!(f.len(), 2);
            let ver = r#"{"id":3,"method":"Browser.getVersion"}"#;
            let f = call(&st, Some(b), ver).await;
            assert_eq!(f.len(), 2);
            assert_eq!(f[1], detached(&t, &sb));
            assert_eq!(call(&st, Some(b), ver).await.len(), 1);
        }

        #[tokio::test]
        async fn cdp2_close_target_rejects_session_and_requires_connection() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let t = new_page(&st, "about:blank");
            let with_session = format!(
                r#"{{"id":1,"method":"Target.closeTarget","sessionId":"S1","params":{{"targetId":"{}"}}}}"#,
                t.as_str()
            );
            assert_eq!(
                call(&st, Some(c), &with_session).await,
                vec![
                    json!({"id":1,"sessionId":"S1","error":{"code":-32602,"message":"unsupported params"}})
                ]
            );
            assert_eq!(
                call(&st, None, &close_req(2, t.as_str())).await,
                vec![err(-32000, "no connection", 2)]
            );
            assert!(st.registry().target(&t).is_some());
        }

        // ---- Target.createTarget / Runtime.runIfWaitingForDebugger（TASK-43.3e・#910） ----

        fn create_req(id: i64, params: &str) -> String {
            format!(r#"{{"id":{id},"method":"Target.createTarget","params":{params}}}"#)
        }

        fn run_req(id: i64, sid: &str) -> String {
            format!(
                r#"{{"id":{id},"method":"Runtime.runIfWaitingForDebugger","sessionId":"{sid}"}}"#
            )
        }

        fn get_doc(id: i64, sid: &str) -> String {
            format!(r#"{{"id":{id},"method":"DOM.getDocument","sessionId":"{sid}"}}"#)
        }

        const BLANK: &str = r#"{"url":"about:blank"}"#;

        #[tokio::test]
        async fn cdp2_create_target_emits_attached_before_response() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            call(&st, Some(c), &auto_attach(1, ON)).await;
            let f = call(&st, Some(c), &create_req(2, BLANK)).await;
            // 応答より前に attachedToTarget。他にイベントは無い（二重 attach しない）。
            assert_eq!(f.len(), 2, "{f:?}");
            assert_eq!(f[0]["method"], "Target.attachedToTarget");
            assert!(f[0].get("id").is_none());
            assert_eq!(f[0]["params"]["waitingForDebugger"], false);
            let tid = f[1]["result"]["targetId"].as_str().unwrap().to_owned();
            assert_eq!(f[1]["id"], 2);
            assert_eq!(f[0]["params"]["targetInfo"]["targetId"], tid);
            assert_eq!(f[0]["params"]["targetInfo"]["type"], "page");
            assert_eq!(f[0]["params"]["targetInfo"]["url"], "about:blank");
            assert_eq!(
                f[0]["params"]["targetInfo"]["browserContextId"],
                st.registry().default_browser_context().as_str()
            );
            let sid = f[0]["params"]["sessionId"].as_str().unwrap().to_owned();
            // 止めていないので初期 about:blank 文書は確定済み。
            let d = call(&st, Some(c), &get_doc(3, &sid)).await;
            assert_eq!(d[0]["result"]["root"]["nodeName"], "#document", "{d:?}");
            // ブラウザ ID とは衝突しない。
            assert_ne!(tid, st.browser_id().as_str());
            // 次のコマンドでも二重に attach しない。
            let again = call(&st, Some(c), &auto_attach(4, ON)).await;
            assert_eq!(again, vec![json!({"id":4,"result":{}})]);
        }

        #[tokio::test]
        async fn cdp2_create_target_without_auto_attach_returns_only_response() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let f = call(&st, Some(c), &create_req(1, BLANK)).await;
            assert_eq!(f.len(), 1);
            let tid = TargetId::parse(f[0]["result"]["targetId"].as_str().unwrap()).unwrap();
            assert_eq!(f[0]["result"].as_object().unwrap().len(), 1);
            assert!(st.registry().target(&tid).is_some());
            assert_eq!(st.registry().session_count(), 0);
            assert!(st.navigations().get(&tid).unwrap().latest().is_some());
        }

        #[tokio::test]
        async fn cdp2_create_target_id_never_equals_browser_id() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let ctx = make_context(&st, c).await;
            let f = call(&st, Some(c), &create_req(2, BLANK)).await;
            let tid = f[0]["result"]["targetId"].as_str().unwrap();
            assert_ne!(tid, st.browser_id().as_str());
            assert_ne!(tid, ctx.as_str());
        }

        #[tokio::test]
        async fn cdp2_create_target_waits_for_debugger_until_run_if_waiting() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            call(
                &st,
                Some(c),
                &auto_attach(
                    1,
                    r#""autoAttach":true,"waitForDebuggerOnStart":true,"flatten":true"#,
                ),
            )
            .await;
            let f = call(&st, Some(c), &create_req(2, BLANK)).await;
            assert_eq!(f.len(), 2, "{f:?}");
            assert_eq!(f[0]["params"]["waitingForDebugger"], true);
            let sid = f[0]["params"]["sessionId"].as_str().unwrap().to_owned();
            let tid = TargetId::parse(f[1]["result"]["targetId"].as_str().unwrap()).unwrap();
            assert!(st.registry().is_paused(&tid));
            // 再開前は文書が無く、遷移も拒否される。
            assert_eq!(
                call(&st, Some(c), &get_doc(3, &sid)).await,
                vec![
                    json!({"id":3,"sessionId":sid,"error":{"code":-32000,"message":"document not available for target"}})
                ]
            );
            let nav = format!(
                r#"{{"id":4,"method":"Page.navigate","sessionId":"{sid}","params":{{"url":"about:blank"}}}}"#
            );
            assert_eq!(
                call(&st, Some(c), &nav).await,
                vec![
                    json!({"id":4,"sessionId":sid,"error":{"code":-32000,"message":"target is waiting for debugger"}})
                ]
            );
            // 再開で初期文書が確定する。
            assert_eq!(
                call(&st, Some(c), &run_req(5, &sid)).await,
                vec![json!({"id":5,"sessionId":sid,"result":{}})]
            );
            assert!(!st.registry().is_paused(&tid));
            let d = call(&st, Some(c), &get_doc(6, &sid)).await;
            assert_eq!(d[0]["result"]["root"]["nodeName"], "#document", "{d:?}");
            // 2 回目も成功（no-op）。
            assert_eq!(
                call(&st, Some(c), &run_req(7, &sid)).await,
                vec![json!({"id":7,"sessionId":sid,"result":{}})]
            );
        }

        #[tokio::test]
        async fn cdp2_create_target_without_wait_loads_immediately() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            call(
                &st,
                Some(c),
                &auto_attach(
                    1,
                    r#""autoAttach":true,"waitForDebuggerOnStart":false,"flatten":true"#,
                ),
            )
            .await;
            let f = call(&st, Some(c), &create_req(2, BLANK)).await;
            assert_eq!(f[0]["params"]["waitingForDebugger"], false);
            let tid = TargetId::parse(f[1]["result"]["targetId"].as_str().unwrap()).unwrap();
            assert!(!st.registry().is_paused(&tid));
            assert!(st.navigations().get(&tid).unwrap().latest().is_some());
        }

        #[tokio::test]
        async fn cdp2_run_if_waiting_validates_session_and_is_noop_on_running_target() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            new_page(&st, "about:blank");
            let f = call(&st, Some(c), &auto_attach(1, ON)).await;
            let sid = f[1]["params"]["sessionId"].as_str().unwrap().to_owned();
            assert_eq!(
                call(&st, Some(c), &run_req(2, &sid)).await,
                vec![json!({"id":2,"sessionId":sid,"result":{}})]
            );
            // 実際には何も確定しない（no-op）。
            assert!(st.navigations().len() == 0);
            assert_eq!(
                call(
                    &st,
                    Some(c),
                    r#"{"id":3,"method":"Runtime.runIfWaitingForDebugger"}"#
                )
                .await,
                vec![err(-32602, "unsupported params", 3)]
            );
            assert_eq!(
                call(&st, Some(c), &run_req(4, "NoSuch-1")).await,
                vec![
                    json!({"id":4,"sessionId":"NoSuch-1","error":{"code":-32602,"message":"invalid params"}})
                ]
            );
        }

        #[tokio::test]
        async fn cdp7_create_target_rejects_foreign_and_unknown_context() {
            let dir = TempDir::new();
            let st = state(&dir);
            let a = open_conn(&st, 1);
            let b = open_conn(&st, 2);
            let ctx_a = make_context(&st, a).await;
            let own = format!(
                r#"{{"url":"about:blank","browserContextId":"{}"}}"#,
                ctx_a.as_str()
            );
            // 他接続の context は拒否（表は変わらない）。
            assert_eq!(
                call(&st, Some(b), &create_req(2, &own)).await,
                vec![err(-32602, "invalid params", 2)]
            );
            assert_eq!(st.registry().target_count(), 0);
            // 自接続の context には作れ、所属 context が載る。
            let f = call(&st, Some(a), &create_req(3, &own)).await;
            let tid = TargetId::parse(f[0]["result"]["targetId"].as_str().unwrap()).unwrap();
            assert_eq!(
                st.registry().target(&tid).unwrap().browser_context_id(),
                &ctx_a
            );
            // 既定 context も指定できる。
            let def = format!(
                r#"{{"url":"about:blank","browserContextId":"{}"}}"#,
                st.registry().default_browser_context().as_str()
            );
            assert!(call(&st, Some(b), &create_req(4, &def)).await[0]["result"].is_object());
            // 未知・書式不正・型不正は同じ固定文言。
            for bad in [
                r#"{"url":"about:blank","browserContextId":"9999999999999999"}"#,
                r#"{"url":"about:blank","browserContextId":"bad id!"}"#,
                r#"{"url":"about:blank","browserContextId":5}"#,
            ] {
                assert_eq!(
                    call(&st, Some(a), &create_req(5, bad)).await,
                    vec![err(-32602, "invalid params", 5)],
                    "{bad}"
                );
            }
        }

        #[tokio::test]
        async fn cdp6_create_target_rejects_non_blank_url_extra_params_and_session() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            for p in [
                r#"{"url":"https://example.test/"}"#,
                r#"{"url":"file:///etc/passwd"}"#,
                r#"{"url":"about:blank","newWindow":true}"#,
                r#"{"url":"about:blank","width":100}"#,
                r#"{"url":"about:blank","background":false}"#,
            ] {
                assert_eq!(
                    call(&st, Some(c), &create_req(1, p)).await,
                    vec![err(-32602, "unsupported params", 1)],
                    "{p}"
                );
            }
            for p in ["{}", r#"{"url":5}"#] {
                assert_eq!(
                    call(&st, Some(c), &create_req(2, p)).await,
                    vec![err(-32602, "invalid params", 2)],
                    "{p}"
                );
            }
            assert_eq!(
                call(&st, None, &create_req(3, BLANK)).await,
                vec![err(-32000, "no connection", 3)]
            );
            let with_session = format!(
                r#"{{"id":4,"method":"Target.createTarget","sessionId":"S-1","params":{BLANK}}}"#
            );
            assert_eq!(
                call(&st, Some(c), &with_session).await,
                vec![
                    json!({"id":4,"sessionId":"S-1","error":{"code":-32602,"message":"unsupported params"}})
                ]
            );
            assert_eq!(st.registry().target_count(), 0);
        }

        #[tokio::test]
        async fn cdp7_create_target_limits_roll_back() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            // ターゲット上限。
            for _ in 0..crate::target::MAX_TARGETS {
                new_page(&st, "about:blank");
            }
            assert_eq!(
                call(&st, Some(c), &create_req(1, BLANK)).await,
                vec![err(-32000, "server error", 1)]
            );
            assert_eq!(st.registry().target_count(), crate::target::MAX_TARGETS);
            // セッション上限: ターゲットも作らない。
            let dir2 = TempDir::new();
            let st2 = state(&dir2);
            let c2 = open_conn(&st2, 1);
            let t = new_page(&st2, "about:blank");
            call(&st2, Some(c2), &auto_attach(1, ON)).await;
            while st2.registry().session_count() < MAX_SESSIONS {
                st2.registry().attach(&t).unwrap();
            }
            let before = st2.registry().target_count();
            assert_eq!(
                call(&st2, Some(c2), &create_req(2, BLANK)).await,
                vec![err(-32000, "server error", 2)]
            );
            assert_eq!(st2.registry().target_count(), before);
        }

        #[tokio::test]
        async fn cdp7_paused_target_resumes_when_creating_connection_releases() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            call(
                &st,
                Some(c),
                &auto_attach(
                    1,
                    r#""autoAttach":true,"waitForDebuggerOnStart":true,"flatten":true"#,
                ),
            )
            .await;
            let f = call(&st, Some(c), &create_req(2, BLANK)).await;
            let tid = TargetId::parse(f[1]["result"]["targetId"].as_str().unwrap()).unwrap();
            assert!(st.navigations().get(&tid).is_none());
            st.release_connection(c);
            // 既定 context のターゲットは残り、初期文書が確定する（永久停止しない）。
            assert!(st.registry().target(&tid).is_some());
            assert!(!st.registry().is_paused(&tid));
            assert!(st.navigations().get(&tid).unwrap().latest().is_some());
        }

        #[tokio::test]
        async fn cdp7_paused_target_resumes_when_auto_attach_disabled() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            call(
                &st,
                Some(c),
                &auto_attach(
                    1,
                    r#""autoAttach":true,"waitForDebuggerOnStart":true,"flatten":true"#,
                ),
            )
            .await;
            let f = call(&st, Some(c), &create_req(2, BLANK)).await;
            let tid = TargetId::parse(f[1]["result"]["targetId"].as_str().unwrap()).unwrap();
            call(&st, Some(c), &auto_attach(3, r#""autoAttach":false"#)).await;
            assert!(!st.registry().is_paused(&tid));
            assert!(st.navigations().get(&tid).unwrap().latest().is_some());
        }

        #[tokio::test]
        async fn cdp7_owned_context_target_is_disposed_on_release() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let ctx = make_context(&st, c).await;
            let p = format!(
                r#"{{"url":"about:blank","browserContextId":"{}"}}"#,
                ctx.as_str()
            );
            let f = call(&st, Some(c), &create_req(2, &p)).await;
            let tid = TargetId::parse(f[0]["result"]["targetId"].as_str().unwrap()).unwrap();
            st.release_connection(c);
            assert!(st.registry().target(&tid).is_none());
        }

        #[tokio::test]
        async fn cdp2_create_target_notifies_other_connection_without_waiting_and_closes() {
            let dir = TempDir::new();
            let st = state(&dir);
            let a = open_conn(&st, 1);
            let b = open_conn(&st, 2);
            call(&st, Some(b), &auto_attach(1, ON)).await;
            let f = call(&st, Some(a), &create_req(2, BLANK)).await;
            assert_eq!(f.len(), 1);
            let tid = f[0]["result"]["targetId"].as_str().unwrap().to_owned();
            // 他接続は次のコマンドで追従 attach（waitingForDebugger:false）。
            let g = call(&st, Some(b), &auto_attach(3, ON)).await;
            assert_eq!(g.len(), 2);
            assert_eq!(g[1]["method"], "Target.attachedToTarget");
            assert_eq!(g[1]["params"]["waitingForDebugger"], false);
            assert_eq!(g[1]["params"]["targetInfo"]["targetId"], tid);
            // 作成したターゲットは Target.closeTarget で閉じられる。
            let sid = g[1]["params"]["sessionId"].as_str().unwrap().to_owned();
            let _ = sid;
            let h = call(&st, Some(a), &close_req(4, &tid)).await;
            assert_eq!(h, vec![json!({"id":4,"result":{"success":true}})]);
        }

        #[tokio::test]
        async fn cdp2_create_target_close_emits_detached_for_own_session() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            call(&st, Some(c), &auto_attach(1, ON)).await;
            let f = call(&st, Some(c), &create_req(2, BLANK)).await;
            let sid = f[0]["params"]["sessionId"].as_str().unwrap().to_owned();
            let tid = TargetId::parse(f[1]["result"]["targetId"].as_str().unwrap()).unwrap();
            assert_eq!(
                call(&st, Some(c), &close_req(3, tid.as_str())).await,
                vec![
                    json!({"id":3,"result":{"success":true}}),
                    detached(&tid, &sid)
                ]
            );
        }
        #[tokio::test]
        async fn cdp1_commands_to_closed_session_are_rejected() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let t = new_page(&st, "about:blank");
            let f = call(&st, Some(c), &auto_attach(1, ON)).await;
            let sid = f[1]["params"]["sessionId"].as_str().unwrap().to_owned();
            call(&st, Some(c), &close_req(2, t.as_str())).await;
            for (i, m) in [
                ("DOM.getDocument", "{}"),
                ("Page.navigate", r#"{"url":"about:blank"}"#),
            ]
            .iter()
            .enumerate()
            {
                let req = format!(
                    r#"{{"id":{},"method":"{}","sessionId":"{sid}","params":{}}}"#,
                    10 + i,
                    m.0,
                    m.1
                );
                let id = 10 + i as i64;
                assert_eq!(
                    call(&st, Some(c), &req).await,
                    vec![
                        json!({"id":id,"sessionId":sid,"error":{"code":-32602,"message":"invalid params"}})
                    ],
                    "{}",
                    m.0
                );
            }
        }

        // ---- Page.enable / Page.getFrameTree（TASK-43.3i・#1037） ----

        fn sreq(id: i64, method: &str, sid: &str, params: &str) -> String {
            format!(r#"{{"id":{id},"method":"{method}","sessionId":"{sid}","params":{params}}}"#)
        }

        fn serr(code: i64, msg: &str, id: i64, sid: &str) -> Value {
            json!({"id": id, "sessionId": sid, "error": {"code": code, "message": msg}})
        }

        /// 自動 attach 済みのセッション付きで生きたページを作り、sessionId を返す。
        async fn attached_session(st: &Arc<CdpState>, c: ConnId) -> String {
            new_page(st, "about:blank");
            let f = call(st, Some(c), &auto_attach(1, ON)).await;
            f[1]["params"]["sessionId"].as_str().unwrap().to_owned()
        }

        /// セッションのターゲットの targetId 文字列（メインフレームの frame ID と一致するはずの値）。
        fn target_of(st: &Arc<CdpState>, sid: &str) -> String {
            let s = SessionId::parse(sid).unwrap();
            st.registry()
                .session_target(&s)
                .unwrap()
                .as_str()
                .to_owned()
        }

        #[tokio::test]
        async fn cdp2_page_enable_with_session_returns_empty_and_is_idempotent() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            let s = SessionId::parse(&sid).unwrap();
            assert!(!st.registry().is_page_enabled(&s));
            for id in [2, 3] {
                assert_eq!(
                    call(&st, Some(c), &sreq(id, "Page.enable", &sid, "{}")).await,
                    vec![json!({"id":id,"sessionId":sid,"result":{}})]
                );
            }
            assert!(st.registry().is_page_enabled(&s));
        }

        #[tokio::test]
        async fn cdp2_page_enable_rejects_missing_or_unknown_session() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            assert_eq!(
                call(&st, Some(c), r#"{"id":1,"method":"Page.enable"}"#).await,
                vec![err(-32602, "unsupported params", 1)]
            );
            assert_eq!(
                call(&st, Some(c), &sreq(2, "Page.enable", "NoSuch-1", "{}")).await,
                vec![serr(-32602, "invalid params", 2, "NoSuch-1")]
            );
        }

        #[tokio::test]
        async fn cdp2_page_enable_rejects_unknown_params() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            for (id, p) in [
                (2, r#"{"enableFileChooserOpenedEvent":true}"#),
                (3, r#"{"enableFileChooserOpenedEvent":false}"#),
            ] {
                assert_eq!(
                    call(&st, Some(c), &sreq(id, "Page.enable", &sid, p)).await,
                    vec![serr(-32602, "unsupported params", id, &sid)]
                );
            }
            assert!(
                !st.registry()
                    .is_page_enabled(&SessionId::parse(&sid).unwrap())
            );
        }

        // ---- Page.addScriptToEvaluateOnNewDocument・セッション付き Target.setAutoAttach（TASK-43.3l・#1040） ----

        #[tokio::test]
        async fn cdp2_add_script_empty_source_returns_increasing_identifiers() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            let s = SessionId::parse(&sid).unwrap();
            let m = "Page.addScriptToEvaluateOnNewDocument";
            let w = r#"{"source":"","worldName":"__playwright_utility_world_page@0123abcd"}"#;
            assert_eq!(
                call(&st, Some(c), &sreq(2, m, &sid, w)).await,
                vec![json!({"id":2,"sessionId":sid,"result":{"identifier":"1"}})]
            );
            assert_eq!(
                call(&st, Some(c), &sreq(3, m, &sid, r#"{"source":""}"#)).await,
                vec![json!({"id":3,"sessionId":sid,"result":{"identifier":"2"}})]
            );
            assert_eq!(st.registry().init_script_count(&s), 2);
        }

        #[tokio::test]
        async fn cdp2_add_script_is_accepted_on_paused_target() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let create =
                r#"{"id":1,"method":"Target.createTarget","params":{"url":"about:blank"}}"#;
            let _ = call(&st, Some(c), create).await;
            let sid = {
                let on = r#""autoAttach":true,"flatten":true,"waitForDebuggerOnStart":true"#;
                let f = call(&st, Some(c), &auto_attach(2, on)).await;
                f[1]["params"]["sessionId"].as_str().unwrap().to_owned()
            };
            let m = "Page.addScriptToEvaluateOnNewDocument";
            assert_eq!(
                call(&st, Some(c), &sreq(3, m, &sid, r#"{"source":""}"#)).await,
                vec![json!({"id":3,"sessionId":sid,"result":{"identifier":"1"}})]
            );
        }

        #[tokio::test]
        async fn cdp3_add_script_accepts_source_url_comment_only() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            let s = SessionId::parse(&sid).unwrap();
            let m = "Page.addScriptToEvaluateOnNewDocument";
            let w = r#"{"source":"//# sourceURL=pptr:internal","worldName":"__puppeteer_utility_world__25.12.0"}"#;
            assert_eq!(
                call(&st, Some(c), &sreq(2, m, &sid, w)).await,
                vec![json!({"id":2,"sessionId":sid,"result":{"identifier":"1"}})]
            );
            let p = r#"{"source":"//# sourceURL=pptr:internal"}"#;
            assert_eq!(
                call(&st, Some(c), &sreq(3, m, &sid, p)).await,
                vec![json!({"id":3,"sessionId":sid,"result":{"identifier":"2"}})]
            );
            assert_eq!(st.registry().init_script_count(&s), 2);
            // ちょうど 256 バイトは受理する。
            let ok = json!({"source": format!("//# sourceURL={}", "a".repeat(242))}).to_string();
            assert_eq!(
                call(&st, Some(c), &sreq(4, m, &sid, &ok)).await,
                vec![json!({"id":4,"sessionId":sid,"result":{"identifier":"3"}})]
            );
        }

        #[tokio::test]
        async fn sec2_add_script_rejects_non_comment_source_without_changing_state() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            let s = SessionId::parse(&sid).unwrap();
            let m = "Page.addScriptToEvaluateOnNewDocument";
            let too_long = format!("//# sourceURL={}", "a".repeat(243));
            let sources: Vec<&str> = vec![
                "//# sourceURL=",
                "//@ sourceURL=x",
                " //# sourceURL=x",
                "\u{feff}//# sourceURL=x",
                "//# sourceURL=x\n",
                "//# sourceURL=x\r",
                "//# sourceURL=x\nwindow.x=1",
                "//# sourceURL=x\rwindow.x=1",
                "//# sourceURL=x\u{2028}window.x=1",
                "//# sourceURL=x\u{2029}window.x=1",
                "//# sourceURL=a b",
                "//# sourceURL=a\tb",
                "//# sourceURL=あ",
                "//# sourceURL=a\u{0}b",
                "//# sourceURL=a\u{7f}",
                "//# sourceURL=x ",
                "//# SourceURL=x",
                "//#sourceURL=x",
                "/*# sourceURL=x */",
                "//# sourceMappingURL=x",
                "/*x*/",
                "window.x=1",
                &too_long,
            ];
            for (i, src) in sources.iter().enumerate() {
                let id = 10 + i as i64;
                let p = json!({ "source": src }).to_string();
                assert_eq!(
                    call(&st, Some(c), &sreq(id, m, &sid, &p)).await,
                    vec![serr(-32602, "unsupported params", id, &sid)],
                    "{src:?}"
                );
            }
            assert_eq!(st.registry().init_script_count(&s), 0);
        }

        #[test]
        fn cdp3_is_source_url_comment_only_cases() {
            let cases: [(&str, bool); 9] = [
                ("//# sourceURL=pptr:internal", true),
                ("//# sourceURL=x", true),
                // 同一行の `//` コメント内なので `;` 以降も実行されない
                ("//# sourceURL=x;alert(1)", true),
                ("", false),
                ("//# sourceURL=", false),
                ("//@ sourceURL=x", false),
                ("//# sourceURL=x\ny", false),
                ("//# sourceURL=x y", false),
                ("//# sourceURL=\u{2028}", false),
            ];
            for (src, want) in cases {
                assert_eq!(is_source_url_comment_only(src), want, "{src:?}");
            }
        }

        #[tokio::test]
        async fn cdp6_add_script_rejects_bad_params_without_changing_state() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            let s = SessionId::parse(&sid).unwrap();
            let m = "Page.addScriptToEvaluateOnNewDocument";
            let long = format!(r#"{{"source":"","worldName":"{}"}}"#, "a".repeat(257));
            let cases: Vec<(String, i64, &str)> = vec![
                (
                    r#"{"source":"","runImmediately":true}"#.into(),
                    -32602,
                    "unsupported params",
                ),
                (
                    r#"{"source":"","includeCommandLineAPI":true}"#.into(),
                    -32602,
                    "unsupported params",
                ),
                ("{}".into(), -32602, "invalid params"),
                (r#"{"source":1}"#.into(), -32602, "invalid params"),
                (
                    r#"{"source":"window.x=1"}"#.into(),
                    -32602,
                    "unsupported params",
                ),
                (
                    r#"{"source":"","worldName":1}"#.into(),
                    -32602,
                    "invalid params",
                ),
                (
                    r#"{"source":"","worldName":"a\u0000b"}"#.into(),
                    -32602,
                    "invalid params",
                ),
                (long, -32000, "world name too long"),
            ];
            for (i, (p, code, msg)) in cases.iter().enumerate() {
                let id = 10 + i as i64;
                assert_eq!(
                    call(&st, Some(c), &sreq(id, m, &sid, p)).await,
                    vec![serr(*code, msg, id, &sid)],
                    "{p}"
                );
            }
            // 非オブジェクトの params はディスパッチャが sessionId なしの invalid params にする。
            assert_eq!(
                call(&st, Some(c), &sreq(29, m, &sid, "[]")).await,
                vec![err(-32602, "invalid params", 29)]
            );
            assert_eq!(
                call(&st, Some(c), r#"{"id":30,"method":"Page.addScriptToEvaluateOnNewDocument","params":{"source":""}}"#).await,
                vec![err(-32602, "unsupported params", 30)]
            );
            assert_eq!(
                call(&st, Some(c), &sreq(31, m, "NoSuch-1", r#"{"source":""}"#)).await,
                vec![serr(-32602, "invalid params", 31, "NoSuch-1")]
            );
            assert_eq!(st.registry().init_script_count(&s), 0);
            // ちょうど 256 バイトは受理する。
            let ok = format!(r#"{{"source":"","worldName":"{}"}}"#, "a".repeat(256));
            assert_eq!(
                call(&st, Some(c), &sreq(32, m, &sid, &ok)).await,
                vec![json!({"id":32,"sessionId":sid,"result":{"identifier":"1"}})]
            );
        }

        #[tokio::test]
        async fn cdp7_add_script_rejects_over_session_limit() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            let s = SessionId::parse(&sid).unwrap();
            let m = "Page.addScriptToEvaluateOnNewDocument";
            for i in 0..crate::target::MAX_INIT_SCRIPTS_PER_SESSION {
                let f = call(&st, Some(c), &sreq(100, m, &sid, r#"{"source":""}"#)).await;
                assert_eq!(f[0]["result"]["identifier"], (i + 1).to_string());
            }
            assert_eq!(
                call(&st, Some(c), &sreq(200, m, &sid, r#"{"source":""}"#)).await,
                vec![serr(-32000, "too many init scripts", 200, &sid)]
            );
            assert_eq!(
                st.registry().init_script_count(&s),
                crate::target::MAX_INIT_SCRIPTS_PER_SESSION
            );
        }

        #[tokio::test]
        async fn cdp2_session_set_auto_attach_records_state_without_children() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            let s = SessionId::parse(&sid).unwrap();
            let sessions = st.registry().session_count();
            let m = "Target.setAutoAttach";
            let on = r#"{"autoAttach":true,"waitForDebuggerOnStart":true,"flatten":true}"#;
            assert_eq!(
                call(&st, Some(c), &sreq(2, m, &sid, on)).await,
                vec![json!({"id":2,"sessionId":sid,"result":{}})]
            );
            assert_eq!(st.registry().child_auto_attach(&s), Some(true));
            assert_eq!(st.registry().session_count(), sessions);
            let off_wait = r#"{"autoAttach":true,"waitForDebuggerOnStart":false,"flatten":true}"#;
            assert_eq!(
                call(&st, Some(c), &sreq(3, m, &sid, off_wait)).await,
                vec![json!({"id":3,"sessionId":sid,"result":{}})]
            );
            assert_eq!(st.registry().child_auto_attach(&s), Some(false));
            // 接続なしの直接 dispatch でもセッション検証が通れば成功する。
            assert_eq!(
                call(&st, None, &sreq(4, m, &sid, on)).await,
                vec![json!({"id":4,"sessionId":sid,"result":{}})]
            );
        }

        #[tokio::test]
        async fn cdp2_session_set_auto_attach_false_clears_state() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            let s = SessionId::parse(&sid).unwrap();
            let m = "Target.setAutoAttach";
            let _ = call(
                &st,
                Some(c),
                &sreq(2, m, &sid, r#"{"autoAttach":true,"flatten":true}"#),
            )
            .await;
            assert_eq!(st.registry().child_auto_attach(&s), Some(false));
            assert_eq!(
                call(&st, Some(c), &sreq(3, m, &sid, r#"{"autoAttach":false}"#)).await,
                vec![json!({"id":3,"sessionId":sid,"result":{}})]
            );
            assert_eq!(st.registry().child_auto_attach(&s), None);
        }

        #[tokio::test]
        async fn cdp2_session_set_auto_attach_rejects_filter_and_non_flatten() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            let s = SessionId::parse(&sid).unwrap();
            let m = "Target.setAutoAttach";
            let cases = [
                (
                    r#"{"autoAttach":true,"flatten":true,"filter":[{"type":"page"}]}"#,
                    "unsupported params",
                ),
                (
                    r#"{"autoAttach":true,"flatten":false}"#,
                    "unsupported params",
                ),
                (r#"{"autoAttach":true}"#, "unsupported params"),
                (r#"{"flatten":true}"#, "invalid params"),
            ];
            for (i, (p, msg)) in cases.iter().enumerate() {
                let id = 2 + i as i64;
                assert_eq!(
                    call(&st, Some(c), &sreq(id, m, &sid, p)).await,
                    vec![serr(-32602, msg, id, &sid)],
                    "{p}"
                );
            }
            assert_eq!(st.registry().child_auto_attach(&s), None);
        }

        #[tokio::test]
        async fn cdp7_session_state_is_dropped_on_release_connection() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            let s = SessionId::parse(&sid).unwrap();
            let _ = call(
                &st,
                Some(c),
                &sreq(
                    2,
                    "Target.setAutoAttach",
                    &sid,
                    r#"{"autoAttach":true,"flatten":true}"#,
                ),
            )
            .await;
            let _ = call(
                &st,
                Some(c),
                &sreq(
                    3,
                    "Page.addScriptToEvaluateOnNewDocument",
                    &sid,
                    r#"{"source":""}"#,
                ),
            )
            .await;
            assert_eq!(st.registry().child_auto_attach(&s), Some(false));
            assert_eq!(st.registry().init_script_count(&s), 1);
            st.release_connection(c);
            assert_eq!(st.registry().child_auto_attach(&s), None);
            assert_eq!(st.registry().init_script_count(&s), 0);
        }

        #[tokio::test]
        async fn cdp2_page_get_frame_tree_returns_main_frame_only() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            let tid = target_of(&st, &sid);
            let f = call(&st, Some(c), &sreq(2, "Page.getFrameTree", &sid, "{}")).await;
            assert_eq!(
                f,
                vec![
                    json!({"id":2,"sessionId":sid,"result":{"frameTree":{"frame":{
                    "id":tid,"loaderId":"2","url":"about:blank","mimeType":"text/html"}}}})
                ]
            );
            let frame = f[0]["result"]["frameTree"]["frame"].as_object().unwrap();
            for k in ["childFrames", "securityOrigin", "parentId"] {
                assert!(!frame.contains_key(k));
            }
            assert!(f[0]["result"]["frameTree"].get("childFrames").is_none());
            // 読み取り専用で状態を作らない。
            assert_eq!(st.navigations().len(), 0);
        }

        #[tokio::test]
        async fn cdp2_page_get_frame_tree_on_paused_target_keeps_loader_id_across_resume() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            call(
                &st,
                Some(c),
                &auto_attach(
                    1,
                    r#""autoAttach":true,"waitForDebuggerOnStart":true,"flatten":true"#,
                ),
            )
            .await;
            let f = call(&st, Some(c), &create_req(2, BLANK)).await;
            let sid = f[0]["params"]["sessionId"].as_str().unwrap().to_owned();
            let tid = target_of(&st, &sid);
            let tree = |id: i64, loader: &str, url: &str| {
                json!({"id":id,"sessionId":sid,"result":{"frameTree":{"frame":{
                    "id":tid,"loaderId":loader,"url":url,"mimeType":"text/html"}}}})
            };
            assert_eq!(
                call(&st, Some(c), &sreq(3, "Page.getFrameTree", &sid, "{}")).await,
                vec![tree(3, "2", "about:blank")]
            );
            assert_eq!(st.navigations().len(), 0);
            call(&st, Some(c), &run_req(4, &sid)).await;
            assert_eq!(
                call(&st, Some(c), &sreq(5, "Page.getFrameTree", &sid, "{}")).await,
                vec![tree(5, "2", "about:blank")]
            );
            let nav = call(
                &st,
                Some(c),
                &sreq(6, "Page.navigate", &sid, r#"{"url":"about:blank"}"#),
            )
            .await;
            assert_eq!(nav[0]["result"]["loaderId"], "4", "{nav:?}");
            assert_eq!(nav[1]["method"], "Page.frameNavigated");
            assert_eq!(nav[1]["params"]["frame"]["loaderId"], "4");
            assert_eq!(
                call(&st, Some(c), &sreq(7, "Page.getFrameTree", &sid, "{}")).await,
                vec![tree(7, "4", "about:blank")]
            );
        }

        #[tokio::test]
        async fn cdp2_page_get_frame_tree_rejects_missing_unknown_session_and_params() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            assert_eq!(
                call(&st, Some(c), r#"{"id":2,"method":"Page.getFrameTree"}"#).await,
                vec![err(-32602, "unsupported params", 2)]
            );
            assert_eq!(
                call(
                    &st,
                    Some(c),
                    &sreq(3, "Page.getFrameTree", "NoSuch-1", "{}")
                )
                .await,
                vec![serr(-32602, "invalid params", 3, "NoSuch-1")]
            );
            assert_eq!(
                call(
                    &st,
                    Some(c),
                    &sreq(4, "Page.getFrameTree", &sid, r#"{"x":1}"#)
                )
                .await,
                vec![serr(-32602, "unsupported params", 4, &sid)]
            );
        }

        const DOMAINS: [(&str, SessionDomain); 5] = [
            ("Log.enable", SessionDomain::Log),
            ("Runtime.enable", SessionDomain::Runtime),
            ("Network.enable", SessionDomain::Network),
            ("Performance.enable", SessionDomain::Performance),
            ("Audits.enable", SessionDomain::Audits),
        ];

        #[tokio::test]
        async fn cdp2_session_domain_enable_with_session_return_empty_and_are_idempotent() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            let s = SessionId::parse(&sid).unwrap();
            let mut id = 1;
            for (m, d) in DOMAINS {
                assert!(!st.registry().is_domain_enabled(&s, d));
                for _ in 0..2 {
                    id += 1;
                    assert_eq!(
                        call(&st, Some(c), &sreq(id, m, &sid, "{}")).await,
                        vec![json!({"id":id,"sessionId":sid,"result":{}})]
                    );
                }
                assert!(st.registry().is_domain_enabled(&s, d));
            }
        }

        #[tokio::test]
        async fn cdp2_session_domain_enable_reject_missing_or_unknown_session() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            for (m, _) in DOMAINS {
                assert_eq!(
                    call(&st, Some(c), &format!(r#"{{"id":1,"method":"{m}"}}"#)).await,
                    vec![err(-32602, "unsupported params", 1)]
                );
                assert_eq!(
                    call(&st, Some(c), &sreq(2, m, "NoSuch-1", "{}")).await,
                    vec![serr(-32602, "invalid params", 2, "NoSuch-1")]
                );
            }
        }

        #[tokio::test]
        async fn cdp2_network_enable_rejects_unimplemented_buffer_params() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            let s = SessionId::parse(&sid).unwrap();
            for (id, p) in [
                (2, r#"{"maxTotalBufferSize":1000}"#),
                (3, r#"{"maxResourceBufferSize":1000}"#),
                (4, r#"{"maxPostDataSize":1000}"#),
                (5, r#"{"reportDirectSocketTraffic":true}"#),
            ] {
                assert_eq!(
                    call(&st, Some(c), &sreq(id, "Network.enable", &sid, p)).await,
                    vec![serr(-32602, "unsupported params", id, &sid)]
                );
            }
            assert!(!st.registry().is_domain_enabled(&s, SessionDomain::Network));
        }

        #[tokio::test]
        async fn cdp2_log_and_runtime_enable_reject_non_empty_params() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            let s = SessionId::parse(&sid).unwrap();
            for (id, (m, d)) in [(2, DOMAINS[0]), (3, DOMAINS[1])] {
                assert_eq!(
                    call(&st, Some(c), &sreq(id, m, &sid, r#"{"x":1}"#)).await,
                    vec![serr(-32602, "unsupported params", id, &sid)]
                );
                assert!(!st.registry().is_domain_enabled(&s, d));
            }
        }

        #[tokio::test]
        async fn cdp3_performance_and_audits_enable_reject_non_empty_params() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            let s = SessionId::parse(&sid).unwrap();
            let mut id = 1;
            for (m, d) in [DOMAINS[3], DOMAINS[4]] {
                for p in [r#"{"x":1}"#, r#"{"timeDomain":"timeTicks"}"#] {
                    id += 1;
                    assert_eq!(
                        call(&st, Some(c), &sreq(id, m, &sid, p)).await,
                        vec![serr(-32602, "unsupported params", id, &sid)]
                    );
                }
                assert!(!st.registry().is_domain_enabled(&s, d));
            }
        }

        #[tokio::test]
        async fn cdp6_performance_and_audits_unimplemented_methods_stay_method_not_found() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            let mut id = 1;
            for enabled in [false, true] {
                if enabled {
                    for m in ["Performance.enable", "Audits.enable"] {
                        id += 1;
                        call(&st, Some(c), &sreq(id, m, &sid, "{}")).await;
                    }
                }
                for m in [
                    "Performance.getMetrics",
                    "Performance.disable",
                    "Audits.disable",
                    "Audits.checkContrast",
                ] {
                    id += 1;
                    assert_eq!(
                        call(&st, Some(c), &sreq(id, m, &sid, "{}")).await,
                        vec![serr(-32601, "method not implemented", id, &sid)],
                        "{m} enabled={enabled}"
                    );
                }
            }
        }

        #[tokio::test]
        async fn cdp7_performance_audits_flags_gone_after_close_target() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            let s = SessionId::parse(&sid).unwrap();
            let mut id = 1;
            for (m, d) in [DOMAINS[3], DOMAINS[4]] {
                id += 1;
                call(&st, Some(c), &sreq(id, m, &sid, "{}")).await;
                assert!(st.registry().is_domain_enabled(&s, d));
            }
            let t = target_of(&st, &sid);
            call(
                &st,
                Some(c),
                &format!(
                    r#"{{"id":50,"method":"Target.closeTarget","params":{{"targetId":"{t}"}}}}"#
                ),
            )
            .await;
            for (m, d) in [DOMAINS[3], DOMAINS[4]] {
                id += 1;
                assert_eq!(
                    call(&st, Some(c), &sreq(id, m, &sid, "{}")).await,
                    vec![serr(-32602, "invalid params", id, &sid)]
                );
                assert!(!st.registry().is_domain_enabled(&s, d));
            }
        }

        #[tokio::test]
        async fn cdp2_enables_accepted_on_paused_target_before_resume() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            call(
                &st,
                Some(c),
                &auto_attach(
                    1,
                    r#""autoAttach":true,"waitForDebuggerOnStart":true,"flatten":true"#,
                ),
            )
            .await;
            let f = call(&st, Some(c), &create_req(2, BLANK)).await;
            assert_eq!(f[0]["params"]["waitingForDebugger"], true, "{f:?}");
            let sid = f[0]["params"]["sessionId"].as_str().unwrap().to_owned();
            for (i, (m, _)) in DOMAINS.iter().enumerate() {
                let id = 10 + i as i64;
                assert_eq!(
                    call(&st, Some(c), &sreq(id, m, &sid, "{}")).await,
                    vec![json!({"id":id,"sessionId":sid,"result":{}})]
                );
            }
        }

        /// 評価器が無効な構成（`state` の既定）では、`Runtime.enable` 後でも Runtime イベントは出ない
        /// （有効な構成の順序は `runtime.rs` の `dispatch_tests`。TASK-44.6・#1217）。
        #[tokio::test]
        async fn cdp2_navigate_after_enables_emits_only_page_events() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            for (i, (m, _)) in DOMAINS.iter().enumerate() {
                call(&st, Some(c), &sreq(2 + i as i64, m, &sid, "{}")).await;
            }
            let nav = call(
                &st,
                Some(c),
                &sreq(9, "Page.navigate", &sid, r#"{"url":"about:blank"}"#),
            )
            .await;
            let methods: Vec<&str> = nav.iter().filter_map(|v| v["method"].as_str()).collect();
            assert_eq!(methods, ["Page.frameNavigated", "Page.loadEventFired"]);
        }

        // ---- Page.setLifecycleEventsEnabled（TASK-43.3k・#1039） ----

        #[tokio::test]
        async fn cdp2_set_lifecycle_events_enabled_toggles_flag() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            let s = SessionId::parse(&sid).unwrap();
            let m = "Page.setLifecycleEventsEnabled";
            assert_eq!(
                call(&st, Some(c), &sreq(2, m, &sid, r#"{"enabled":true}"#)).await,
                vec![json!({"id":2,"sessionId":sid,"result":{}})]
            );
            assert!(st.registry().is_lifecycle_events_enabled(&s));
            assert_eq!(
                call(&st, Some(c), &sreq(3, m, &sid, r#"{"enabled":false}"#)).await,
                vec![json!({"id":3,"sessionId":sid,"result":{}})]
            );
            assert!(!st.registry().is_lifecycle_events_enabled(&s));
        }

        #[tokio::test]
        async fn cdp2_set_lifecycle_events_enabled_rejects_invalid_params() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            let s = SessionId::parse(&sid).unwrap();
            let m = "Page.setLifecycleEventsEnabled";
            for (id, p) in [
                (2, "{}"),
                (3, r#"{"enabled":"true"}"#),
                (4, r#"{"enabled":1}"#),
                (5, r#"{"enabled":null}"#),
            ] {
                assert_eq!(
                    call(&st, Some(c), &sreq(id, m, &sid, p)).await,
                    vec![serr(-32602, "invalid params", id, &sid)],
                    "{p}"
                );
            }
            assert_eq!(
                call(&st, Some(c), &sreq(7, m, &sid, r#"{"enabled":true,"x":1}"#)).await,
                vec![serr(-32602, "unsupported params", 7, &sid)]
            );
            assert!(!st.registry().is_lifecycle_events_enabled(&s));
        }

        #[tokio::test]
        async fn cdp2_set_lifecycle_events_enabled_rejects_missing_or_unknown_session() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            assert_eq!(
                call(
                    &st,
                    Some(c),
                    r#"{"id":1,"method":"Page.setLifecycleEventsEnabled","params":{"enabled":true}}"#
                )
                .await,
                vec![err(-32602, "unsupported params", 1)]
            );
            assert_eq!(
                call(
                    &st,
                    Some(c),
                    &sreq(
                        2,
                        "Page.setLifecycleEventsEnabled",
                        "NoSuch-1",
                        r#"{"enabled":true}"#
                    )
                )
                .await,
                vec![serr(-32602, "invalid params", 2, "NoSuch-1")]
            );
        }

        #[tokio::test]
        async fn cdp2_set_lifecycle_events_enabled_accepted_on_paused_target() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            call(
                &st,
                Some(c),
                &auto_attach(
                    1,
                    r#""autoAttach":true,"waitForDebuggerOnStart":true,"flatten":true"#,
                ),
            )
            .await;
            let f = call(&st, Some(c), &create_req(2, BLANK)).await;
            assert_eq!(f[0]["params"]["waitingForDebugger"], true, "{f:?}");
            let sid = f[0]["params"]["sessionId"].as_str().unwrap().to_owned();
            assert_eq!(
                call(
                    &st,
                    Some(c),
                    &sreq(
                        10,
                        "Page.setLifecycleEventsEnabled",
                        &sid,
                        r#"{"enabled":true}"#
                    )
                )
                .await,
                vec![json!({"id":10,"sessionId":sid,"result":{}})]
            );
        }

        #[tokio::test]
        async fn cdp2_navigate_with_lifecycle_enabled_emits_lifecycle_events() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            call(&st, Some(c), &sreq(2, "Page.enable", &sid, "{}")).await;
            call(
                &st,
                Some(c),
                &sreq(
                    3,
                    "Page.setLifecycleEventsEnabled",
                    &sid,
                    r#"{"enabled":true}"#,
                ),
            )
            .await;
            let nav = call(
                &st,
                Some(c),
                &sreq(9, "Page.navigate", &sid, r#"{"url":"about:blank"}"#),
            )
            .await;
            let methods: Vec<&str> = nav.iter().filter_map(|v| v["method"].as_str()).collect();
            assert_eq!(
                methods,
                [
                    "Page.lifecycleEvent",
                    "Page.frameNavigated",
                    "Page.domContentEventFired",
                    "Page.lifecycleEvent",
                    "Page.loadEventFired",
                    "Page.lifecycleEvent"
                ]
            );
            // nav[0] は応答、以降がイベント（#1322 AC1）。
            assert_eq!(nav.len(), 7);
            let loader = nav[0]["result"]["loaderId"].as_str().unwrap();
            assert_eq!(nav[3]["method"], "Page.domContentEventFired");
            assert_eq!(nav[2]["params"]["frame"]["loaderId"], loader);
            let names: Vec<&str> = [&nav[1], &nav[4], &nav[6]]
                .iter()
                .map(|v| v["params"]["name"].as_str().unwrap())
                .collect();
            assert_eq!(names, ["init", "DOMContentLoaded", "load"]);
            for ev in [&nav[1], &nav[4], &nav[6]] {
                assert_eq!(ev["params"]["frameId"], target_of(&st, &sid).as_str());
                assert_eq!(ev["params"]["loaderId"], loader);
                assert_eq!(ev["sessionId"], sid.as_str());
            }
            assert_eq!(nav[3]["sessionId"], sid.as_str());
            // timestamp は非減少（#1322 AC2）。同種のペアは同じ値。
            let ts: Vec<f64> = [1usize, 3, 4, 5, 6]
                .iter()
                .map(|&i| nav[i]["params"]["timestamp"].as_f64().unwrap())
                .collect();
            assert!(ts.windows(2).all(|w| w[0] <= w[1]), "{ts:?}");
            assert_eq!(nav[3]["params"]["timestamp"], nav[4]["params"]["timestamp"]);
            assert_eq!(nav[5]["params"]["timestamp"], nav[6]["params"]["timestamp"]);
        }

        #[tokio::test]
        async fn cdp2_navigate_emits_no_lifecycle_unless_both_enabled() {
            let m = "Page.setLifecycleEventsEnabled";
            // (Page.enable を送る, lifecycle を true にする, 直後に false に戻す) の組。
            // lifecycleEvent は出ない。`Page.domContentEventFired` は `Page.enable` 済みのときだけ出る（#1322）。
            for (page_enable, lifecycle, disable_again) in [
                (false, true, false),
                (true, false, false),
                (true, true, true),
            ] {
                let dir = TempDir::new();
                let st = state(&dir);
                let c = open_conn(&st, 1);
                let sid = attached_session(&st, c).await;
                if page_enable {
                    call(&st, Some(c), &sreq(2, "Page.enable", &sid, "{}")).await;
                }
                if lifecycle {
                    call(&st, Some(c), &sreq(3, m, &sid, r#"{"enabled":true}"#)).await;
                }
                if disable_again {
                    call(&st, Some(c), &sreq(4, m, &sid, r#"{"enabled":false}"#)).await;
                }
                let nav = call(
                    &st,
                    Some(c),
                    &sreq(9, "Page.navigate", &sid, r#"{"url":"about:blank"}"#),
                )
                .await;
                let methods: Vec<&str> = nav.iter().filter_map(|v| v["method"].as_str()).collect();
                if page_enable {
                    assert_eq!(
                        methods,
                        [
                            "Page.frameNavigated",
                            "Page.domContentEventFired",
                            "Page.loadEventFired"
                        ]
                    );
                } else {
                    assert_eq!(methods, ["Page.frameNavigated", "Page.loadEventFired"]);
                }
            }
        }

        #[tokio::test]
        async fn cdp2_browser_level_navigate_emits_no_lifecycle() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            call(&st, Some(c), &sreq(2, "Page.enable", &sid, "{}")).await;
            call(
                &st,
                Some(c),
                &sreq(
                    3,
                    "Page.setLifecycleEventsEnabled",
                    &sid,
                    r#"{"enabled":true}"#,
                ),
            )
            .await;
            let nav = call(
                &st,
                Some(c),
                r#"{"id":9,"method":"Page.navigate","params":{"url":"about:blank"}}"#,
            )
            .await;
            let methods: Vec<&str> = nav.iter().filter_map(|v| v["method"].as_str()).collect();
            assert_eq!(methods, ["Page.frameNavigated", "Page.loadEventFired"]);
        }

        // ---- Emulation.setFocusEmulationEnabled・setEmulatedMedia（TASK-43.3m・#1041） ----

        const MEDIA_TRACE: &str = r#"{"media":"","features":[{"name":"prefers-color-scheme","value":"light"},{"name":"prefers-reduced-motion","value":"no-preference"},{"name":"forced-colors","value":"none"},{"name":"prefers-contrast","value":"no-preference"}]}"#;

        #[tokio::test]
        async fn cdp2_emulation_accepts_trace_values_and_is_idempotent() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            let s = SessionId::parse(&sid).unwrap();
            assert_eq!(st.registry().emulation_of(&s), None);
            for id in [2, 3] {
                assert_eq!(
                    call(
                        &st,
                        Some(c),
                        &sreq(
                            id,
                            "Emulation.setFocusEmulationEnabled",
                            &sid,
                            r#"{"enabled":true}"#
                        )
                    )
                    .await,
                    vec![json!({"id":id,"sessionId":sid,"result":{}})]
                );
            }
            for id in [4, 5] {
                assert_eq!(
                    call(
                        &st,
                        Some(c),
                        &sreq(id, "Emulation.setEmulatedMedia", &sid, MEDIA_TRACE)
                    )
                    .await,
                    vec![json!({"id":id,"sessionId":sid,"result":{}})]
                );
            }
            assert_eq!(
                st.registry().emulation_of(&s),
                Some(crate::target::SessionEmulation {
                    focus: Some(true),
                    media_default: true
                })
            );
            // `enabled:false` は既定値以外のため拒否され、直前の保持値（true）は変わらない。
            assert_eq!(
                call(
                    &st,
                    Some(c),
                    &sreq(
                        6,
                        "Emulation.setFocusEmulationEnabled",
                        &sid,
                        r#"{"enabled":false}"#,
                    ),
                )
                .await,
                vec![serr(-32602, "unsupported params", 6, &sid)]
            );
            assert_eq!(
                st.registry().emulation_of(&s).map(|e| e.focus),
                Some(Some(true))
            );
            // features は順不同で受理する。
            let reordered = r#"{"media":"","features":[{"name":"prefers-contrast","value":"no-preference"},{"name":"forced-colors","value":"none"},{"name":"prefers-reduced-motion","value":"no-preference"},{"name":"prefers-color-scheme","value":"light"}]}"#;
            assert_eq!(
                call(
                    &st,
                    Some(c),
                    &sreq(7, "Emulation.setEmulatedMedia", &sid, reordered)
                )
                .await,
                vec![json!({"id":7,"sessionId":sid,"result":{}})]
            );
        }

        #[tokio::test]
        async fn cdp2_emulation_focus_rejects_invalid_params_without_state_change() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            let s = SessionId::parse(&sid).unwrap();
            let m = "Emulation.setFocusEmulationEnabled";
            for (id, p, code, msg) in [
                (2, r#"{}"#, -32602, "invalid params"),
                (3, r#"{"enabled":"true"}"#, -32602, "invalid params"),
                (4, r#"{"enabled":1}"#, -32602, "invalid params"),
                (6, r#"{"enabled":true,"x":1}"#, -32602, "unsupported params"),
                // 既定値以外（false）は拒否し、状態を作らない。
                (7, r#"{"enabled":false}"#, -32602, "unsupported params"),
            ] {
                assert_eq!(
                    call(&st, Some(c), &sreq(id, m, &sid, p)).await,
                    vec![serr(code, msg, id, &sid)],
                    "{p}"
                );
            }
            assert_eq!(st.registry().emulation_of(&s), None);
        }

        #[tokio::test]
        async fn cdp2_emulated_media_rejects_non_default_values_without_state_change() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            let s = SessionId::parse(&sid).unwrap();
            let m = "Emulation.setEmulatedMedia";
            let f = |name: &str, value: &str| format!(r#"{{"name":"{name}","value":"{value}"}}"#);
            let d1 = f("prefers-color-scheme", "light");
            let d2 = f("prefers-reduced-motion", "no-preference");
            let d3 = f("forced-colors", "none");
            let d4 = f("prefers-contrast", "no-preference");
            let dark = f("prefers-color-scheme", "dark");
            let unknown = f("color-gamut", "p3");
            let extra = r#"{"name":"forced-colors","value":"none","x":1}"#;
            let cases: Vec<(String, i64, &str)> = vec![
                // 既定値以外の media
                (
                    format!(r#"{{"media":"print","features":[{d1},{d2},{d3},{d4}]}}"#),
                    -32602,
                    "unsupported params",
                ),
                // 既定値以外の value
                (
                    format!(r#"{{"media":"","features":[{dark},{d2},{d3},{d4}]}}"#),
                    -32602,
                    "unsupported params",
                ),
                // 未知の feature 名
                (
                    format!(r#"{{"media":"","features":[{unknown},{d2},{d3},{d4}]}}"#),
                    -32602,
                    "unsupported params",
                ),
                // 重複
                (
                    format!(r#"{{"media":"","features":[{d1},{d1},{d3},{d4}]}}"#),
                    -32602,
                    "unsupported params",
                ),
                // 欠落（3 件）
                (
                    format!(r#"{{"media":"","features":[{d1},{d2},{d3}]}}"#),
                    -32602,
                    "unsupported params",
                ),
                // 5 件
                (
                    format!(r#"{{"media":"","features":[{d1},{d2},{d3},{d4},{d1}]}}"#),
                    -32602,
                    "unsupported params",
                ),
                // 要素の余分なキー
                (
                    format!(r#"{{"media":"","features":[{d1},{d2},{extra},{d4}]}}"#),
                    -32602,
                    "unsupported params",
                ),
                // features の欠落・media の欠落・未知のトップレベルキー
                (r#"{"media":""}"#.to_owned(), -32602, "unsupported params"),
                (
                    format!(r#"{{"features":[{d1},{d2},{d3},{d4}]}}"#),
                    -32602,
                    "unsupported params",
                ),
                (
                    format!(r#"{{"media":"","features":[{d1},{d2},{d3},{d4}],"x":1}}"#),
                    -32602,
                    "unsupported params",
                ),
                // 型の不正
                (
                    format!(r#"{{"media":1,"features":[{d1},{d2},{d3},{d4}]}}"#),
                    -32602,
                    "invalid params",
                ),
                (
                    r#"{"media":"","features":"x"}"#.to_owned(),
                    -32602,
                    "invalid params",
                ),
                (
                    r#"{"media":"","features":[1,2,3,4]}"#.to_owned(),
                    -32602,
                    "invalid params",
                ),
                (
                    r#"{"media":"","features":[{"name":1,"value":"x"}]}"#.to_owned(),
                    -32602,
                    "invalid params",
                ),
            ];
            for (i, (p, code, msg)) in cases.iter().enumerate() {
                let id = 2 + i as i64;
                assert_eq!(
                    call(&st, Some(c), &sreq(id, m, &sid, p)).await,
                    vec![serr(*code, msg, id, &sid)],
                    "{p}"
                );
            }
            assert_eq!(st.registry().emulation_of(&s), None);
        }

        #[tokio::test]
        async fn cdp2_emulation_rejects_missing_or_unknown_session() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            for (m, p) in [
                ("Emulation.setFocusEmulationEnabled", r#"{"enabled":true}"#),
                ("Emulation.setEmulatedMedia", MEDIA_TRACE),
            ] {
                assert_eq!(
                    call(
                        &st,
                        Some(c),
                        &format!(r#"{{"id":1,"method":"{m}","params":{p}}}"#)
                    )
                    .await,
                    vec![err(-32602, "unsupported params", 1)],
                    "{m}"
                );
                assert_eq!(
                    call(&st, Some(c), &sreq(2, m, "NoSuch-1", p)).await,
                    vec![serr(-32602, "invalid params", 2, "NoSuch-1")],
                    "{m}"
                );
            }
        }

        #[tokio::test]
        async fn cdp2_emulation_accepted_on_paused_target() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            call(
                &st,
                Some(c),
                &auto_attach(
                    1,
                    r#""autoAttach":true,"waitForDebuggerOnStart":true,"flatten":true"#,
                ),
            )
            .await;
            let f = call(&st, Some(c), &create_req(2, BLANK)).await;
            assert_eq!(f[0]["params"]["waitingForDebugger"], true, "{f:?}");
            let sid = f[0]["params"]["sessionId"].as_str().unwrap().to_owned();
            assert_eq!(
                call(
                    &st,
                    Some(c),
                    &sreq(
                        10,
                        "Emulation.setFocusEmulationEnabled",
                        &sid,
                        r#"{"enabled":true}"#
                    )
                )
                .await,
                vec![json!({"id":10,"sessionId":sid,"result":{}})]
            );
            assert_eq!(
                call(
                    &st,
                    Some(c),
                    &sreq(11, "Emulation.setEmulatedMedia", &sid, MEDIA_TRACE)
                )
                .await,
                vec![json!({"id":11,"sessionId":sid,"result":{}})]
            );
        }

        /// `SEC-2`: 保持値は他の API の応答・イベントを変えない。
        #[tokio::test]
        async fn sec2_emulation_does_not_change_other_responses() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            let s = SessionId::parse(&sid).unwrap();
            let target_id = st.registry().session_target(&s).unwrap();
            let probe = |base: i64| {
                vec![
                    format!(r#"{{"id":{base},"method":"Browser.getVersion"}}"#),
                    format!(
                        r#"{{"id":{},"method":"Target.getTargetInfo","params":{{"targetId":"{}"}}}}"#,
                        base + 1,
                        target_id.as_str()
                    ),
                    sreq(base + 2, "Page.getFrameTree", &sid, "{}"),
                ]
            };
            let mut before = Vec::new();
            for t in probe(100) {
                before.push(call(&st, Some(c), &t).await);
            }
            call(
                &st,
                Some(c),
                &sreq(
                    2,
                    "Emulation.setFocusEmulationEnabled",
                    &sid,
                    r#"{"enabled":true}"#,
                ),
            )
            .await;
            call(
                &st,
                Some(c),
                &sreq(3, "Emulation.setEmulatedMedia", &sid, MEDIA_TRACE),
            )
            .await;
            let mut after = Vec::new();
            for t in probe(100) {
                after.push(call(&st, Some(c), &t).await);
            }
            assert_eq!(before, after);
            let nav = call(
                &st,
                Some(c),
                &sreq(9, "Page.navigate", &sid, r#"{"url":"about:blank"}"#),
            )
            .await;
            let methods: Vec<&str> = nav.iter().filter_map(|v| v["method"].as_str()).collect();
            assert_eq!(methods, ["Page.frameNavigated", "Page.loadEventFired"]);
        }

        // ---- Emulation の大きさの指定（TASK-133・決定記録 2026-11-25-device-metrics-exception） ----

        /// 受けた大きさを記録する描画層（`set_viewport` を受ける。他は使わない）。
        #[derive(Default)]
        struct ViewportRenderer(std::sync::Mutex<Vec<(u32, u32)>>);

        impl Renderer for ViewportRenderer {
            fn capture_screenshot(&self, _: &ScreenshotOptions) -> Result<Screenshot, RenderError> {
                Err(RenderError::RenderingDisabled)
            }
            fn element_visibility(&self, _: &ElementRef) -> Result<ElementVisibility, RenderError> {
                Err(RenderError::RenderingDisabled)
            }
            fn bounding_box(&self, _: &ElementRef) -> Result<BoundingBox, RenderError> {
                Err(RenderError::RenderingDisabled)
            }
            fn set_viewport(&self, width: u32, height: u32) -> Result<(), RenderError> {
                self.0.lock().unwrap().push((width, height));
                Ok(())
            }
            fn supports_viewport(&self) -> bool {
                true
            }
        }

        fn viewport_state(dir: &TempDir) -> (Arc<CdpState>, Arc<ViewportRenderer>) {
            let profile = Arc::new(Profile::open(&dir.0).expect("profile open"));
            let r = Arc::new(ViewportRenderer::default());
            let st = Arc::new(CdpState::new(Arc::new(AppState::new(profile, r.clone()))));
            (st, r)
        }

        const PW_METRICS: &str = r#"{"mobile":false,"width":1280,"height":720,"screenWidth":1280,"screenHeight":720,"deviceScaleFactor":1,"screenOrientation":{"angle":0,"type":"landscapePrimary"}}"#;
        const PPTR_METRICS: &str = r#"{"mobile":false,"width":800,"height":600,"deviceScaleFactor":1,"screenOrientation":{"angle":0,"type":"portraitPrimary"}}"#;

        /// `RENDER-8`・`SEC-2`・`CDP-2`・`CDP-3`: 2 つの引数だけを受けて幅・高さを描画層へ渡し、応答は `{}`。
        /// `clearDeviceMetricsOverride` は既定の 1280x800 へ戻す。`setTouchEmulationEnabled` は `{enabled:false}` を
        /// 何もせず受ける。
        #[tokio::test]
        async fn render8_device_metrics_accepts_client_defaults_only() {
            let dir = TempDir::new();
            let (st, r) = viewport_state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            let ok = |id: i64| json!({"id": id, "sessionId": sid, "result": {}});
            let m = "Emulation.setDeviceMetricsOverride";
            assert_eq!(
                call(&st, Some(c), &sreq(2, m, &sid, PW_METRICS)).await,
                [ok(2)]
            );
            assert_eq!(
                call(&st, Some(c), &sreq(3, m, &sid, PPTR_METRICS)).await,
                [ok(3)]
            );
            let clear = "Emulation.clearDeviceMetricsOverride";
            assert_eq!(
                call(&st, Some(c), &sreq(4, clear, &sid, "{}")).await,
                [ok(4)]
            );
            let touch = "Emulation.setTouchEmulationEnabled";
            assert_eq!(
                call(&st, Some(c), &sreq(5, touch, &sid, r#"{"enabled":false}"#)).await,
                [ok(5)]
            );
            assert_eq!(*r.0.lock().unwrap(), [(1280, 720), (800, 600), (1280, 800)]);

            // 2 つの引数以外（寸法・項目の欠けや追加・他の値）・`enabled:true`・セッションなしは断り、描画層へ渡さない。
            let bad = [
                (m, PW_METRICS.replace("1280,\"height\"", "1024,\"height\"")),
                (m, PW_METRICS.replace("\"mobile\":false", "\"mobile\":true")),
                (
                    m,
                    PW_METRICS.replace("\"deviceScaleFactor\":1", "\"deviceScaleFactor\":2"),
                ),
                (m, PW_METRICS.replace("landscapePrimary", "portraitPrimary")),
                (m, PPTR_METRICS.replace(",\"deviceScaleFactor\":1", "")),
                (
                    m,
                    PPTR_METRICS.replace("{\"mobile\"", "{\"scale\":1,\"mobile\""),
                ),
                (m, "{}".to_owned()),
                (clear, r#"{"x":1}"#.to_owned()),
                (touch, r#"{"enabled":true}"#.to_owned()),
                (touch, r#"{"enabled":false,"maxTouchPoints":1}"#.to_owned()),
                (touch, "{}".to_owned()),
            ];
            for (i, (method, params)) in bad.iter().enumerate() {
                let id = 10 + i64::try_from(i).unwrap();
                assert_eq!(
                    call(&st, Some(c), &sreq(id, method, &sid, params)).await,
                    [serr(-32602, "unsupported params", id, &sid)],
                    "{method} {params}"
                );
            }
            let no_session = format!(r#"{{"id":30,"method":"{m}","params":{PW_METRICS}}}"#);
            assert_eq!(
                call(&st, Some(c), &no_session).await,
                [json!({"id": 30, "error": {"code": -32602, "message": "unsupported params"}})]
            );
            assert_eq!(r.0.lock().unwrap().len(), 3);
        }

        /// `SEC-2`・#1790: 受ける大きさは、実測値と撮影画像の一致を実 Servo で固定した 2 つだけ
        /// （render の `sec2_real_host_measured_rect_matches_screenshot`）。
        #[test]
        fn sec2_accepted_metrics_are_the_sizes_checked_on_the_real_host() {
            let sizes = client_default_metrics().map(|(_, size)| size);
            assert_eq!(sizes, [(1280, 720), (800, 600)]);
        }

        /// `RENDER-8`・`CDP-6`: Servo ホストが無い（描画層が無効）なら、正しい引数でも `-32601`（未実装と同じ）。
        #[tokio::test]
        async fn render8_device_metrics_without_host_is_method_not_implemented() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            for (id, m, p) in [
                (2, "Emulation.setDeviceMetricsOverride", PW_METRICS),
                (3, "Emulation.setDeviceMetricsOverride", PPTR_METRICS),
                (4, "Emulation.clearDeviceMetricsOverride", "{}"),
                (
                    5,
                    "Emulation.setTouchEmulationEnabled",
                    r#"{"enabled":false}"#,
                ),
            ] {
                assert_eq!(
                    call(&st, Some(c), &sreq(id, m, &sid, p)).await,
                    vec![serr(-32601, "method not implemented", id, &sid)],
                    "{m}"
                );
            }
        }

        // ---- Page.captureScreenshot・Page.getLayoutMetrics（TASK-135・#1625・`CDP-8`・`RENDER-9`） ----

        /// 大きさを持ち、写しの撮影の範囲と大きさの指定を記録し、PNG の署名 8 バイトを返す描画層。
        ///
        /// `frozen_dom` を置くと、それを描画層が作った DOM として core の検査（木 A との比較）へ渡す。置かなければ
        /// 比較を呼ばない（偽の描画層は写しから DOM を作れない。比較そのものは core の S-6 と実ホストの試験が見る）。
        /// `frozen_error` を置くと、比較の後にそのエラーで失敗する。スクリプトが動く撮影は数えるだけで撮らない。
        struct ShotRenderer {
            size: std::sync::Mutex<(u32, u32)>,
            sets: AtomicUsize,
            shots: std::sync::Mutex<Vec<FrozenArea>>,
            /// 撮影の要求に載った文書。
            shot_html: std::sync::Mutex<Vec<String>>,
            /// 撮影の要求に載った、照合した大きさ。
            shot_viewports: std::sync::Mutex<Vec<Option<(u32, u32)>>>,
            /// 撮影の要求に載った browser context。
            shot_contexts: std::sync::Mutex<Vec<Option<String>>>,
            script_shots: AtomicUsize,
            frozen_dom: std::sync::Mutex<Option<FrozenDom>>,
            frozen_error: std::sync::Mutex<Option<RenderError>>,
        }

        impl ShotRenderer {
            fn new() -> Self {
                Self {
                    size: std::sync::Mutex::new((1280, 800)),
                    sets: AtomicUsize::new(0),
                    shots: std::sync::Mutex::new(Vec::new()),
                    shot_html: std::sync::Mutex::new(Vec::new()),
                    shot_viewports: std::sync::Mutex::new(Vec::new()),
                    shot_contexts: std::sync::Mutex::new(Vec::new()),
                    script_shots: AtomicUsize::new(0),
                    frozen_dom: std::sync::Mutex::new(None),
                    frozen_error: std::sync::Mutex::new(None),
                }
            }
        }

        impl Renderer for ShotRenderer {
            fn load(&self, page: &PageRef) -> Result<PageLoad, RenderError> {
                Ok(PageLoad::new(page.url()))
            }
            fn capture_screenshot(&self, _: &ScreenshotOptions) -> Result<Screenshot, RenderError> {
                self.script_shots.fetch_add(1, Ordering::SeqCst);
                Err(RenderError::Internal("script-running capture".to_owned()))
            }
            fn capture_frozen_screenshot(
                &self,
                capture: &FrozenCapture,
                check: &mut dyn FnMut(&FrozenDom) -> Result<(), RenderError>,
            ) -> Result<Screenshot, RenderError> {
                self.shots.lock().unwrap().push(capture.area);
                self.shot_html.lock().unwrap().push(capture.html.clone());
                self.shot_viewports.lock().unwrap().push(capture.viewport);
                let context = capture.context.clone();
                self.shot_contexts.lock().unwrap().push(context);
                // HostRenderer と同じく、http・https 以外の URL は送る前に断る（到達先の検査。`RENDER-3`）。
                if !capture.url.starts_with("http://") && !capture.url.starts_with("https://") {
                    return Err(RenderError::Internal("url rejected".to_owned()));
                }
                if let Some(dom) = self.frozen_dom.lock().unwrap().take() {
                    check(&dom)?;
                }
                if let Some(e) = self.frozen_error.lock().unwrap().take() {
                    return Err(e);
                }
                let (w, h) = *self.size.lock().unwrap();
                Ok(Screenshot::new(
                    ImageFormat::Png,
                    w,
                    h,
                    PNG_SIGNATURE.to_vec(),
                ))
            }
            fn element_visibility(&self, _: &ElementRef) -> Result<ElementVisibility, RenderError> {
                Err(RenderError::RenderingDisabled)
            }
            fn bounding_box(&self, _: &ElementRef) -> Result<BoundingBox, RenderError> {
                Err(RenderError::RenderingDisabled)
            }
            fn set_viewport(&self, width: u32, height: u32) -> Result<(), RenderError> {
                self.sets.fetch_add(1, Ordering::SeqCst);
                *self.size.lock().unwrap() = (width, height);
                Ok(())
            }
            fn supports_viewport(&self) -> bool {
                true
            }
            fn viewport(&self) -> Option<(u32, u32)> {
                Some(*self.size.lock().unwrap())
            }
        }

        const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        /// [`PNG_SIGNATURE`] の base64。
        const PNG_SIGNATURE_B64: &str = "iVBORw0KGgo=";

        /// Playwright 1.63.0・Puppeteer 25.12.0 が送った実測の引数（表示範囲・`fullPage`）。`PW_FULL` だけは本サーバーへ
        /// 送ったもの（本体の JS にレイアウトの大きさが無いため `null` になる）で、他は Chrome へ送ったもの。
        const PW_SHOT: &str = r#"{"format":"png","clip":{"x":0,"y":0,"width":1280,"height":720,"scale":1},"captureBeyondViewport":false}"#;
        const PW_FULL: &str = r#"{"format":"png","clip":{"x":0,"y":0,"width":null,"height":null,"scale":1},"captureBeyondViewport":false}"#;
        const PPTR_SHOT: &str = r#"{"format":"png","optimizeForSpeed":false,"fromSurface":true,"captureBeyondViewport":false}"#;
        const PPTR_FULL: &str = r#"{"format":"png","optimizeForSpeed":false,"fromSurface":true,"captureBeyondViewport":true}"#;

        /// 描画層つきの状態・セッションを作り、Playwright の既定の大きさ（1280x720）にして https のページを確定する
        /// （`about:blank` は撮れない。`cdp8_capture_screenshot_refuses_about_blank`）。
        async fn shot_session(dir: &TempDir) -> (Arc<CdpState>, Arc<ShotRenderer>, ConnId, String) {
            let profile = Arc::new(Profile::open(&dir.0).expect("profile open"));
            let r = Arc::new(ShotRenderer::new());
            let app = AppState::new(profile, r.clone()).with_interactive(true);
            let st = Arc::new(CdpState::new(Arc::new(app)));
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            let m = "Emulation.setDeviceMetricsOverride";
            call(&st, Some(c), &sreq(2, m, &sid, PW_METRICS)).await;
            commit_static(&st, "<p>a</p>");
            (st, r, c, sid)
        }

        /// `CDP-8`・`RENDER-9`・`RENDER-8`・`SEC-2`: 実測の 4 つの形と `{}` を受け、PNG を base64 で返す。Playwright・Puppeteer の
        /// `fullPage` はページ全体で撮り、大きさは変えない（撮影の前後で `set_viewport` を呼ばず、1280x720 のまま）。
        #[tokio::test]
        async fn cdp8_capture_screenshot_accepts_client_shapes_and_keeps_viewport() {
            let dir = TempDir::new();
            let (st, r, c, sid) = shot_session(&dir).await;
            let m = "Page.captureScreenshot";
            for (id, p) in [
                (10, PW_SHOT),
                (11, PPTR_SHOT),
                (12, PPTR_FULL),
                (13, "{}"),
                (14, PW_FULL),
            ] {
                assert_eq!(
                    call(&st, Some(c), &sreq(id, m, &sid, p)).await,
                    [json!({"id": id, "sessionId": sid, "result": {"data": PNG_SIGNATURE_B64}})],
                    "{p}"
                );
            }
            let (view, full) = (FrozenArea::Viewport, FrozenArea::FullPage);
            assert_eq!(*r.shots.lock().unwrap(), [view, view, full, view, full]);
            // どの形も照合した大きさ（`clip` の無い形でも今の大きさ）を描画層へ渡す。
            assert_eq!(*r.shot_viewports.lock().unwrap(), [Some((1280, 720)); 5]);
            assert_eq!(r.script_shots.load(Ordering::SeqCst), 0);
            assert_eq!(r.sets.load(Ordering::SeqCst), 1);
            assert_eq!(r.viewport(), Some((1280, 720)));
        }

        /// Playwright 1.63.0 の `page.screenshot({ clip })` が送る形（[`PW_SHOT`] と範囲だけ違う）。
        fn pw_clip(x: &str, y: &str, width: &str, height: &str) -> String {
            format!(
                r#"{{"format":"png","clip":{{"x":{x},"y":{y},"width":{width},"height":{height},"scale":1}},"captureBeyondViewport":false}}"#
            )
        }

        /// Puppeteer 25.12.0 の `page.screenshot({ clip })` が送る形。
        fn pptr_clip(x: &str, y: &str, width: &str, height: &str) -> String {
            format!(
                r#"{{"format":"png","optimizeForSpeed":false,"fromSurface":true,"clip":{{"x":{x},"y":{y},"width":{width},"height":{height},"scale":1}},"captureBeyondViewport":true}}"#
            )
        }

        /// `CDP-8`・`RENDER-8`・`SEC-2`: 表示範囲（1280x720）に収まる `clip` はその範囲で撮る（右下の端に接する
        /// 範囲まで。Playwright・Puppeteer の形）。大きさは変えず、照合した大きさを描画層へ渡す。
        #[tokio::test]
        async fn cdp8_capture_screenshot_accepts_clip_inside_viewport() {
            let dir = TempDir::new();
            let (st, r, c, sid) = shot_session(&dir).await;
            let m = "Page.captureScreenshot";
            for (id, p) in [
                (10, pw_clip("10", "20", "100", "50")),
                (11, pw_clip("1279", "719", "1", "1")),
                (12, pptr_clip("10", "20", "100", "50")),
                (13, pptr_clip("0", "0", "1280", "720")),
            ] {
                assert_eq!(
                    call(&st, Some(c), &sreq(id, m, &sid, &p)).await,
                    [json!({"id": id, "sessionId": sid, "result": {"data": PNG_SIGNATURE_B64}})],
                    "{p}"
                );
            }
            let area = |x, y, width, height| FrozenArea::Clip {
                x,
                y,
                width,
                height,
            };
            assert_eq!(
                *r.shots.lock().unwrap(),
                [
                    area(10, 20, 100, 50),
                    area(1279, 719, 1, 1),
                    area(10, 20, 100, 50),
                    FrozenArea::Viewport
                ]
            );
            assert_eq!(*r.shot_viewports.lock().unwrap(), [Some((1280, 720)); 4]);
            assert_eq!(r.sets.load(Ordering::SeqCst), 1);
        }

        /// `CDP-8`・`RENDER-3`・`SEC-2`: `about:blank` の写しは描画層が http・https 以外として断り（`HostRenderer` は
        /// `basic_api` の `frozen_refused_before_sending` で確かめる）、`-32000` の固定文で画像を返さない。
        /// `about:blank` 専用の描画経路は持たず、スクリプトが動く撮影へも落ちない。
        #[tokio::test]
        async fn cdp8_capture_screenshot_refuses_about_blank() {
            let dir = TempDir::new();
            let (st, r, c, sid) = shot_session(&dir).await;
            let nav = r#"{"url":"about:blank"}"#;
            call(&st, Some(c), &sreq(9, "Page.navigate", &sid, nav)).await;
            let m = "Page.captureScreenshot";
            for (id, p) in [(10, PW_SHOT), (11, PPTR_SHOT), (12, PPTR_FULL)] {
                assert_eq!(
                    call(&st, Some(c), &sreq(id, m, &sid, p)).await,
                    [serr(-32000, "server error", id, &sid)],
                    "{p}"
                );
            }
            let (view, full) = (FrozenArea::Viewport, FrozenArea::FullPage);
            assert_eq!(*r.shots.lock().unwrap(), [view, view, full]);
            assert_eq!(r.script_shots.load(Ordering::SeqCst), 0);
        }

        /// `CDP-8`・`SEC-2`・`CDP-6`: 写しを動かしていなければ、`getLayoutMetrics` は位置 0・倍率 1 だけを返し、
        /// `Emulation.setDeviceMetricsOverride` で受理した大きさ（1280x720・800x600）を応答へ写さない
        /// （AGENTS.md「CDP の stealth 系メソッド登録」）。動かした後は `runtime_evaluate_cases.rs` の `scrolled_boxes`。
        #[tokio::test]
        async fn cdp8_layout_metrics_returns_constants_without_accepted_viewport() {
            let dir = TempDir::new();
            let (st, r, c, sid) = shot_session(&dir).await;
            let layout = json!({"pageX": 0, "pageY": 0});
            let visual = json!({"offsetX": 0, "offsetY": 0, "pageX": 0, "pageY": 0,
                "scale": 1, "zoom": 1});
            let expected = |id: i64| {
                [json!({"id": id, "sessionId": sid, "result": {
                    "layoutViewport": layout, "visualViewport": visual,
                    "cssLayoutViewport": layout, "cssVisualViewport": visual}})]
            };
            let m = "Page.getLayoutMetrics";
            assert_eq!(
                call(&st, Some(c), &sreq(20, m, &sid, "{}")).await,
                expected(20)
            );
            let set = "Emulation.setDeviceMetricsOverride";
            call(&st, Some(c), &sreq(21, set, &sid, PPTR_METRICS)).await;
            assert_eq!(r.viewport(), Some((800, 600)));
            assert_eq!(
                call(&st, Some(c), &sreq(22, m, &sid, "{}")).await,
                expected(22)
            );
        }

        /// `CDP-8`・`RENDER-8`: 画像を変える引数（形式・画質・速度優先・表示範囲に収まらない `clip`・未知の
        /// 項目）は黙って無視せず `-32602` で断り、撮らない。
        #[tokio::test]
        async fn cdp8_capture_screenshot_rejects_params_that_change_the_image() {
            let dir = TempDir::new();
            let (st, r, c, sid) = shot_session(&dir).await;
            let m = "Page.captureScreenshot";
            let bad = [
                (m, r#"{"format":"jpeg"}"#.to_owned()),
                (m, r#"{"format":"webp"}"#.to_owned()),
                (m, r#"{"format":"png","quality":80}"#.to_owned()),
                (
                    m,
                    PPTR_SHOT.replace("\"optimizeForSpeed\":false", "\"optimizeForSpeed\":true"),
                ),
                (
                    m,
                    PPTR_SHOT.replace("\"fromSurface\":true", "\"fromSurface\":false"),
                ),
                (m, PW_SHOT.replace("\"height\":720", "\"height\":800")),
                (m, PW_SHOT.replace("\"x\":0", "\"x\":1")),
                (m, PW_SHOT.replace("\"scale\":1", "\"scale\":2")),
                (m, PW_SHOT.replace("\"width\":1280", "\"width\":1280.5")),
                (m, PW_SHOT.replace("\"width\":1280", "\"width\":null")),
                (m, PW_FULL.replace("\"y\":0", "\"y\":1")),
                // はみ出す・小数・大きさ 0 の範囲（画像の大きさが要求と食い違う）。
                (m, pw_clip("-1", "0", "100", "50")),
                (m, pw_clip("0", "-1", "100", "50")),
                (m, pw_clip("1181", "0", "100", "50")),
                (m, pw_clip("0", "671", "100", "50")),
                (m, pw_clip("4294967295", "0", "100", "50")),
                (m, pw_clip("10.5", "0", "100", "50")),
                (m, pw_clip("0", "0", "0", "50")),
                (m, pw_clip("0", "0", "100", "0")),
                (
                    m,
                    pw_clip("0", "0", "100", "50").replace("\"scale\":1", "\"scale\":1,\"z\":1"),
                ),
                (
                    m,
                    PW_FULL.replace(
                        "\"captureBeyondViewport\":false",
                        "\"captureBeyondViewport\":true",
                    ),
                ),
                // `captureBeyondViewport:true` でも、はみ出す範囲は撮らない。
                (m, pptr_clip("1181", "0", "100", "50")),
                (m, pptr_clip("0", "671", "100", "50")),
                (m, pptr_clip("0", "720", "100", "50")),
                (
                    m,
                    PPTR_SHOT.replace(
                        "\"captureBeyondViewport\":false",
                        "\"captureBeyondViewport\":\"yes\"",
                    ),
                ),
                (m, r#"{"captureBeyondViewport":false,"x":1}"#.to_owned()),
                ("Page.getLayoutMetrics", r#"{"x":1}"#.to_owned()),
            ];
            for (i, (method, params)) in bad.iter().enumerate() {
                let id = 10 + i64::try_from(i).unwrap();
                assert_eq!(
                    call(&st, Some(c), &sreq(id, method, &sid, params)).await,
                    [serr(-32602, "unsupported params", id, &sid)],
                    "{method} {params}"
                );
            }
            let no_session = format!(r#"{{"id":40,"method":"{m}","params":{PW_SHOT}}}"#);
            assert_eq!(
                call(&st, Some(c), &no_session).await,
                [err(-32602, "unsupported params", 40)]
            );
            assert!(r.shots.lock().unwrap().is_empty());
            assert_eq!(r.viewport(), Some((1280, 720)));
        }

        /// `CDP-8`・`CDP-6`: Servo ホストが無いと引数を見ずに `-32601`。ページが無いと `no document loaded`。
        #[tokio::test]
        async fn cdp8_capture_screenshot_without_host_or_page() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            for (id, m) in [(2, "Page.captureScreenshot"), (3, "Page.getLayoutMetrics")] {
                assert_eq!(
                    call(&st, Some(c), &sreq(id, m, &sid, "{}")).await,
                    [serr(-32601, "method not implemented", id, &sid)],
                    "{m}"
                );
            }

            let dir = TempDir::new();
            let profile = Arc::new(Profile::open(&dir.0).expect("profile open"));
            let r = Arc::new(ShotRenderer::new());
            let st = Arc::new(CdpState::new(Arc::new(AppState::new(profile, r.clone()))));
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            assert_eq!(
                call(
                    &st,
                    Some(c),
                    &sreq(4, "Page.captureScreenshot", &sid, PPTR_SHOT)
                )
                .await,
                [serr(-32000, "no document loaded", 4, &sid)]
            );
            assert!(r.shots.lock().unwrap().is_empty());
            assert_eq!(r.script_shots.load(Ordering::SeqCst), 0);
        }

        /// 確定文書を `html` に置き換える（`Page.navigate` が保存する静的モードの確定結果と同じ形）。
        fn commit_static(st: &CdpState, html: &str) {
            let nav = st.app_state().navigation();
            let g = nav.begin_navigation().unwrap();
            nav.commit_navigation(g, NavigationResult::new("https://a.example/", html))
                .unwrap();
        }

        /// `PROF-7`・TASK-116・MS-3、`CDP-8`・TASK-135: 既定以外の browser context のセッションは自分のページだけを撮り、
        /// 文書が無ければ画像を返さない。既定の browser context のセッションは、今までどおりプロファイルの今のページを撮る。
        #[tokio::test]
        async fn prof_7_capture_screenshot_does_not_cross_browser_contexts() {
            let dir = TempDir::new();
            let (st, r, c, default_sid) = shot_session(&dir).await;
            let m = "Page.captureScreenshot";
            let registry = st.registry();
            let other = registry.create_browser_context().unwrap();
            let tid = registry
                .create_target_in(&other, TargetKind::Page, "")
                .unwrap();
            let sid = registry.attach(&tid).unwrap();
            let sid = sid.as_str();

            let no_document = |id| [serr(-32000, "no document loaded", id, sid)];
            let req = |id| sreq(id, m, sid, PPTR_SHOT);
            assert_eq!(call(&st, Some(c), &req(10)).await, no_document(10));
            let nav = st.navigations().get_or_create(registry, &tid);
            let g = nav.begin_navigation().unwrap();
            assert_eq!(call(&st, Some(c), &req(11)).await, no_document(11));
            assert!(r.shots.lock().unwrap().is_empty());

            let own = NavigationResult::new("https://b.example/", "<p>other</p>");
            nav.commit_navigation(g, own).unwrap();
            for (id, sid) in [(12, sid), (13, &*default_sid)] {
                // 先頭が応答（自動 attach の通知が後ろに付くことがある）。
                let frames = call(&st, Some(c), &sreq(id, m, sid, PPTR_SHOT)).await;
                assert_eq!(frames[0]["result"], json!({"data": PNG_SIGNATURE_B64}));
            }
            assert_eq!(*r.shot_html.lock().unwrap(), ["<p>other</p>", "<p>a</p>"]);
            let contexts = [Some(other.as_str().to_owned()), None];
            assert_eq!(*r.shot_contexts.lock().unwrap(), contexts);
        }

        /// `PROF-7`・TASK-116・MS-3: 初期 `about:blank` から始めたターゲットの撮影も、その browser context の値を渡す。
        #[tokio::test]
        async fn prof_7_initial_blank_target_is_captured_in_its_browser_context() {
            let dir = TempDir::new();
            let (st, r, c, _) = shot_session(&dir).await;
            let registry = st.registry();
            let other = registry.create_browser_context().unwrap();
            let tid = registry
                .create_target_in(&other, TargetKind::Page, "")
                .unwrap();
            let sid = registry.attach(&tid).unwrap();
            assert!(st.navigations().commit_initial_blank(registry, &tid));
            let nav = st.navigations().get(&tid).unwrap();
            let g = nav.begin_navigation().unwrap();
            let own = NavigationResult::new("https://b.example/", "<p>other</p>");
            nav.commit_navigation(g, own).unwrap();

            let req = sreq(10, "Page.captureScreenshot", sid.as_str(), PPTR_SHOT);
            let frames = call(&st, Some(c), &req).await;
            assert_eq!(frames[0]["result"], json!({"data": PNG_SIGNATURE_B64}));
            let contexts = [Some(other.as_str().to_owned())];
            assert_eq!(*r.shot_contexts.lock().unwrap(), contexts);
        }

        /// `PROF-7`・TASK-116・MS-3: 閉じたターゲットの状態は、既定の browser context のものとして描かない。
        #[tokio::test]
        async fn prof_7_closed_target_state_is_not_drawn() {
            let dir = TempDir::new();
            let (st, r, _, _) = shot_session(&dir).await;
            let registry = st.registry();
            let tid = registry.create_target(TargetKind::Page, "").unwrap();
            registry.close_target(&tid).unwrap();
            let nav = st.navigations().get_or_create(registry, &tid);
            let g = nav.begin_navigation().unwrap();
            let own = NavigationResult::new("https://b.example/", "<p>closed</p>");
            nav.commit_navigation(g, own).unwrap();
            let app = st.app_state();
            let shot = app.capture_frozen_screenshot_of(&nav, FrozenArea::Viewport, None);
            assert!(matches!(shot, Err(RenderError::NotCapturable)));
            assert!(r.shots.lock().unwrap().is_empty());
        }

        /// `CDP-8`・`SEC-2`（AGENTS.md「撮影の守りの範囲」）: core が断る文書（伏せる `textarea`・`select`・iframe）は描画層へ届かず、
        /// 描画層の DOM が木 A と食い違う・別の文書を数えた・`Stale`・旧ホストの `Unsupported`・`Internal` のときも、
        /// 理由を分けない固定文の `-32000` で画像を返さない。どの場合もスクリプトが動く撮影へ落ちない。
        #[tokio::test]
        async fn cdp8_capture_screenshot_refusals_return_fixed_error_without_image() {
            let dir = TempDir::new();
            let (st, r, c, sid) = shot_session(&dir).await;
            let m = "Page.captureScreenshot";
            let refused = |id: i64| [serr(-32000, "server error", id, &sid)];

            // 描画層へ送る前に core が断る（流れ 4）。
            for (id, html) in [
                (10, r#"<textarea autocomplete="cc-number">4111</textarea>"#),
                (11, r#"<select autocomplete="cc-exp"></select>"#),
                (12, r#"<iframe src="https://b.example/"></iframe>"#),
            ] {
                commit_static(&st, html);
                assert_eq!(
                    call(&st, Some(c), &sreq(id, m, &sid, PPTR_SHOT)).await,
                    refused(id),
                    "{html}"
                );
            }
            assert!(r.shots.lock().unwrap().is_empty());

            // 描画層まで届いて断る（流れ 7・8）。
            commit_static(&st, "<p>a</p>");
            // 要素の欠けた DOM（木 A と食い違う）。
            *r.frozen_dom.lock().unwrap() = Some(FrozenDom::new(Vec::new(), 0, 0));
            assert_eq!(
                call(&st, Some(c), &sreq(20, m, &sid, PPTR_SHOT)).await,
                refused(20)
            );
            let errors = [
                RenderError::Stale,
                RenderError::Unsupported,
                RenderError::NotCapturable,
                RenderError::ViewportMismatch,
                RenderError::Internal("x".to_owned()),
            ];
            for (id, e) in (30..).zip(errors) {
                *r.frozen_error.lock().unwrap() = Some(e);
                assert_eq!(
                    call(&st, Some(c), &sreq(id, m, &sid, PPTR_SHOT)).await,
                    refused(id)
                );
            }
            assert_eq!(r.shots.lock().unwrap().len(), 6);
            assert_eq!(r.script_shots.load(Ordering::SeqCst), 0);

            // 断った後も、次の撮影は撮れる（断ったことを持ち越さない）。
            assert_eq!(
                call(&st, Some(c), &sreq(40, m, &sid, PPTR_SHOT)).await,
                [json!({"id": 40, "sessionId": sid, "result": {"data": PNG_SIGNATURE_B64}})]
            );
        }

        /// `CDP-8`・`AISNAP-16`・`AISNAP-17`（設計の S-6）: 操作モードの文書と伏せた世代は、中身が撮れる文書でも固定文の
        /// `-32000` で断り、描画層へ何も送らない。伏せた世代は静的な文書に印を付け、操作モードの断りと分けて確かめる。
        /// どちらも、次に確定した静的な文書は撮れる。
        #[tokio::test]
        async fn cdp8_capture_screenshot_refuses_interactive_and_redacted_generations() {
            let dir = TempDir::new();
            let (st, r, c, sid) = shot_session(&dir).await;
            let m = "Page.captureScreenshot";
            let (app, nav) = (st.app_state(), st.app_state().navigation());
            for (id, interactive) in [(10, true), (20, false)] {
                if interactive {
                    let page = InteractivePageId::new("s", 1).unwrap();
                    let html = r#"<p data-fandhe-n="0">a</p>"#.to_owned();
                    let snap = HostDomSnapshot::new(page, "https://a.example/", html, 1, "s1");
                    let sync = build_interactive_document(snap.unwrap()).unwrap();
                    let g = nav.begin_interactive_navigation().unwrap();
                    app.commit_interactive(g, sync).unwrap();
                } else {
                    nav.mark_redact_all(nav.current_generation()).unwrap();
                }
                assert_eq!(
                    call(&st, Some(c), &sreq(id, m, &sid, PPTR_SHOT)).await,
                    [serr(-32000, "server error", id, &sid)],
                    "interactive: {interactive}"
                );
                assert!(r.shots.lock().unwrap().is_empty());

                // 断ったことを持ち越さない。
                commit_static(&st, "<p>a</p>");
                let id = id + 1;
                assert_eq!(
                    call(&st, Some(c), &sreq(id, m, &sid, PPTR_SHOT)).await,
                    [json!({"id": id, "sessionId": sid, "result": {"data": PNG_SIGNATURE_B64}})]
                );
                assert_eq!(
                    std::mem::take(&mut *r.shots.lock().unwrap()),
                    [FrozenArea::Viewport]
                );
            }
            assert_eq!(r.script_shots.load(Ordering::SeqCst), 0);
        }

        /// `CDP-6`・`SEC-2`: 識別面・画面系のエミュレーションは受理しない（描画層が無い構成。描画層がある構成の
        /// `setDeviceMetricsOverride` は `render8_device_metrics_accepts_client_defaults_only`）。
        #[tokio::test]
        async fn cdp6_identity_and_screen_emulation_remain_method_not_implemented() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            for (id, m) in [
                (2, "Emulation.setUserAgentOverride"),
                (3, "Emulation.setLocaleOverride"),
                (4, "Emulation.setTimezoneOverride"),
                (5, "Emulation.setDeviceMetricsOverride"),
                (6, "Network.setUserAgentOverride"),
            ] {
                assert_eq!(
                    call(&st, Some(c), &sreq(id, m, &sid, "{}")).await,
                    vec![serr(-32601, "method not implemented", id, &sid)],
                    "{m}"
                );
            }
        }

        #[tokio::test]
        async fn cdp6_session_scoped_ua_override_and_disable_remain_method_not_implemented() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let sid = attached_session(&st, c).await;
            for (id, m) in [
                (2, "Network.setUserAgentOverride"),
                (3, "Log.disable"),
                (4, "Emulation.setUserAgentOverride"),
            ] {
                assert_eq!(
                    call(&st, Some(c), &sreq(id, m, &sid, "{}")).await,
                    vec![serr(-32601, "method not implemented", id, &sid)]
                );
            }
        }
        // ---- tab 擬似ターゲットと filter（#1334・`CDP-3`・`CDP-6`・`CDP-7`・`SEC-2`） ----

        /// Puppeteer の root の `Target.setAutoAttach`（`TargetManager.initialize`）の params。
        const PPTR_ROOT: &str = r#""waitForDebuggerOnStart":true,"flatten":true,"autoAttach":true,"filter":[{"type":"page","exclude":true},{}]"#;
        /// Puppeteer が tab のセッション・ページのセッションへ送る params。
        const PPTR_CHILD: &str =
            r#"{"waitForDebuggerOnStart":true,"flatten":true,"autoAttach":true,"filter":[{}]}"#;

        fn id32(n: u64) -> String {
            format!("{n:032X}")
        }

        fn page_info_json(t: u64, url: &str, attached: bool) -> Value {
            json!({
                "targetId": id32(t), "type":"page", "title": url, "url": url,
                "attached": attached, "canAccessOpener": false,
                "browserContextId": "00000000000000000000000000000001"})
        }

        fn tab_info_json(t: u64, url: &str, attached: bool) -> Value {
            json!({
                "targetId": id32(t | (1 << 62)), "type":"tab", "title": url, "url": url,
                "attached": attached, "canAccessOpener": false,
                "browserContextId": "00000000000000000000000000000001"})
        }

        fn create_blank(id: i64) -> String {
            format!(
                r#"{{"id":{id},"method":"Target.createTarget","params":{{"url":"about:blank"}}}}"#
            )
        }

        /// 実際の Puppeteer の送信順で `newPage` 直前まで進め、`(tab のセッション, ページのセッション)` を返す。
        async fn pptr_new_page(st: &Arc<CdpState>, c: ConnId) -> (String, String) {
            let f = call(st, Some(c), &discover(1, DISCOVER_ALL)).await;
            assert_eq!(f, vec![json!({"id":1,"result":{}})]);
            let f = call(st, Some(c), &auto_attach(2, PPTR_ROOT)).await;
            assert_eq!(f, vec![json!({"id":2,"result":{}})]);
            let f = call(st, Some(c), &create_blank(3)).await;
            let tab_sid = f[2]["params"]["sessionId"].as_str().unwrap().to_owned();
            let f = call(
                st,
                Some(c),
                &sreq(4, "Target.setAutoAttach", &tab_sid, PPTR_CHILD),
            )
            .await;
            let page_sid = f[1]["params"]["sessionId"].as_str().unwrap().to_owned();
            (tab_sid, page_sid)
        }

        #[tokio::test]
        async fn cdp3_puppeteer_tab_sequence_reaches_page_session() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let u = "about:blank";
            // getBrowserContexts → setDiscoverTargets([{}]) → root setAutoAttach（既存ターゲットなし）。
            let f = call(&st, Some(c), &discover(1, DISCOVER_ALL)).await;
            assert_eq!(f, vec![json!({"id":1,"result":{}})]);
            let f = call(&st, Some(c), &auto_attach(2, PPTR_ROOT)).await;
            assert_eq!(f, vec![json!({"id":2,"result":{}})]);
            assert_eq!(st.registry().session_count(), 0);
            // createTarget: 応答の前に tab → ページの targetCreated と tab の attachedToTarget（止める）。
            let f = call(&st, Some(c), &create_blank(3)).await;
            assert_eq!(
                f,
                vec![
                    json!({"method":"Target.targetCreated","params":{"targetInfo": tab_info_json(1, u, false)}}),
                    json!({"method":"Target.targetCreated","params":{"targetInfo": page_info_json(1, u, false)}}),
                    json!({"method":"Target.attachedToTarget","params":{
                        "sessionId": id32(1), "targetInfo": tab_info_json(1, u, true),
                        "waitingForDebugger": true}}),
                    json!({"id":3,"result":{"targetId": id32(1)}}),
                ]
            );
            let (tab, page) = (id32(1), id32(2));
            let page_id = TargetId::parse(&id32(1)).unwrap();
            assert!(st.registry().is_paused(&page_id));
            // tab のセッションの setAutoAttach: 子のページを attach し、エンベロープは tab のセッション。
            let f = call(
                &st,
                Some(c),
                &sreq(4, "Target.setAutoAttach", &tab, PPTR_CHILD),
            )
            .await;
            assert_eq!(
                f,
                vec![
                    json!({"id":4,"sessionId":tab,"result":{}}),
                    json!({"method":"Target.attachedToTarget","sessionId":tab,"params":{
                        "sessionId": page, "targetInfo": page_info_json(1, u, true),
                        "waitingForDebugger": true}}),
                ]
            );
            // 子へ移った後の tab の runIfWaitingForDebugger は実際の no-op（初期文書はまだ確定しない）。
            let f = call(
                &st,
                Some(c),
                &sreq(5, "Runtime.runIfWaitingForDebugger", &tab, "{}"),
            )
            .await;
            assert_eq!(f, vec![json!({"id":5,"sessionId":tab,"result":{}})]);
            assert!(st.registry().is_paused(&page_id));
            // ページのセッション: 子の自動 attach（0 件）と再開。
            let f = call(
                &st,
                Some(c),
                &sreq(6, "Target.setAutoAttach", &page, PPTR_CHILD),
            )
            .await;
            assert_eq!(f, vec![json!({"id":6,"sessionId":page,"result":{}})]);
            let f = call(
                &st,
                Some(c),
                &sreq(7, "Runtime.runIfWaitingForDebugger", &page, "{}"),
            )
            .await;
            assert_eq!(f, vec![json!({"id":7,"sessionId":page,"result":{}})]);
            assert!(!st.registry().is_paused(&page_id));
            // ページ系コマンドはページのセッションでは通り、tab のセッションでは未知のセッションとして拒否される。
            let f = call(&st, Some(c), &sreq(8, "Page.enable", &page, "{}")).await;
            assert_eq!(f, vec![json!({"id":8,"sessionId":page,"result":{}})]);
            for (id, m) in [
                (9, "Page.enable"),
                (10, "Page.getFrameTree"),
                (11, "Runtime.enable"),
            ] {
                let f = call(&st, Some(c), &sreq(id, m, &tab, "{}")).await;
                assert_eq!(f, vec![serr(-32602, "invalid params", id, &tab)], "{m}");
            }
            // 2 セッション（tab とページ）を消費する。
            assert_eq!(st.registry().session_count(), 2);
        }

        #[tokio::test]
        async fn cdp6_set_auto_attach_rejects_unsupported_filter_forms() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            new_page(&st, "about:blank");
            let bad = [
                r#"[]"#,
                r#"{}"#,
                r#"null"#,
                r#"[{}, {}]"#,
                r#"[{"type":"page","exclude":true}]"#,
                r#"[{"type":"page","exclude":false},{}]"#,
                r#"[{"type":"tab","exclude":true},{}]"#,
                r#"[{},{"type":"page","exclude":true}]"#,
                r#"[{"type":"page","exclude":true,"x":1},{}]"#,
                r#"[{"type":"page"},{}]"#,
            ];
            for (i, f) in bad.iter().enumerate() {
                let id = i as i64 + 1;
                let p = format!(r#""autoAttach":true,"flatten":true,"filter":{f}"#);
                assert_eq!(
                    call(&st, Some(c), &auto_attach(id, &p)).await,
                    vec![err(-32602, "unsupported params", id)],
                    "{f}"
                );
            }
            // root の `[{}]`（ページと tab の同時 attach）は未実装として拒否する。
            let p = r#""autoAttach":true,"flatten":true,"filter":[{}]"#;
            assert_eq!(
                call(&st, Some(c), &auto_attach(20, p)).await,
                vec![err(-32602, "unsupported params", 20)]
            );
            assert_eq!(st.registry().session_count(), 0);
            // 拒否は状態を変えない: どちらの経路も有効にできる。
            let f = call(&st, Some(c), &auto_attach(21, PPTR_ROOT)).await;
            assert_eq!(f.len(), 2);
            assert_eq!(st.registry().session_count(), 1);
            // tab のセッション・ページのセッションの `[{type:"page",exclude:true},{}]` も拒否する。
            let tab = f[1]["params"]["sessionId"].as_str().unwrap().to_owned();
            let exclude = r#"{"flatten":true,"autoAttach":true,"filter":[{"type":"page","exclude":true},{}]}"#;
            assert_eq!(
                call(
                    &st,
                    Some(c),
                    &sreq(22, "Target.setAutoAttach", &tab, exclude)
                )
                .await,
                vec![serr(-32602, "unsupported params", 22, &tab)]
            );
            let f = call(
                &st,
                Some(c),
                &sreq(23, "Target.setAutoAttach", &tab, PPTR_CHILD),
            )
            .await;
            let page = f[1]["params"]["sessionId"].as_str().unwrap().to_owned();
            assert_eq!(
                call(
                    &st,
                    Some(c),
                    &sreq(24, "Target.setAutoAttach", &page, exclude)
                )
                .await,
                vec![serr(-32602, "unsupported params", 24, &page)]
            );
            assert_eq!(st.registry().session_count(), 2);
        }

        #[tokio::test]
        async fn cdp7_tab_and_page_auto_attach_kinds_conflict_until_disabled() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            new_page(&st, "about:blank");
            let f = call(&st, Some(c), &auto_attach(1, PPTR_ROOT)).await;
            let tab = f[1]["params"]["sessionId"].as_str().unwrap().to_owned();
            let f = call(
                &st,
                Some(c),
                &sreq(2, "Target.setAutoAttach", &tab, PPTR_CHILD),
            )
            .await;
            let page = f[1]["params"]["sessionId"].as_str().unwrap().to_owned();
            // 有効中に別種別で有効化しても状態は変わらない。
            assert_eq!(
                call(&st, Some(c), &auto_attach(3, ON)).await,
                vec![err(-32602, "unsupported params", 3)]
            );
            assert_eq!(st.registry().session_count(), 2);
            // 無効化: 子のページ（エンベロープは tab のセッション）→ tab の順。
            let f = call(&st, Some(c), &auto_attach(4, r#""autoAttach":false"#)).await;
            assert_eq!(
                f,
                vec![
                    json!({"id":4,"result":{}}),
                    json!({"method":"Target.detachedFromTarget","sessionId":tab,"params":{
                        "sessionId": page, "targetId": id32(1)}}),
                    json!({"method":"Target.detachedFromTarget","params":{
                        "sessionId": tab, "targetId": id32(1 | (1 << 62))}}),
                ]
            );
            assert_eq!(st.registry().session_count(), 0);
            // 無効化後はページ経路を有効にできる。
            assert_eq!(call(&st, Some(c), &auto_attach(5, ON)).await.len(), 2);
            assert_eq!(st.registry().session_count(), 1);
        }

        #[tokio::test]
        async fn cdp7_tab_sessions_released_on_close_and_disconnect() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let (tab, page) = pptr_new_page(&st, c).await;
            assert_eq!(st.registry().session_count(), 2);
            // closeTarget(ページ): 子 → tab の detach の後に page → tab の targetDestroyed。
            let req = format!(
                r#"{{"id":9,"method":"Target.closeTarget","params":{{"targetId":"{}"}}}}"#,
                id32(1)
            );
            let f = call(&st, Some(c), &req).await;
            assert_eq!(
                f,
                vec![
                    json!({"id":9,"result":{"success":true}}),
                    json!({"method":"Target.detachedFromTarget","sessionId":tab,"params":{
                        "sessionId": page, "targetId": id32(1)}}),
                    json!({"method":"Target.detachedFromTarget","params":{
                        "sessionId": tab, "targetId": id32(1 | (1 << 62))}}),
                    json!({"method":"Target.targetDestroyed","params":{"targetId": id32(1)}}),
                    json!({"method":"Target.targetDestroyed","params":{"targetId": id32(1 | (1 << 62))}}),
                ]
            );
            assert_eq!(st.registry().session_count(), 0);
            // 切断: 次のページの tab と子のセッションも解放される。
            let (_t2, _p2) = pptr_new_page_again(&st, c).await;
            assert_eq!(st.registry().session_count(), 2);
            st.release_connection(c);
            assert_eq!(st.registry().session_count(), 0);
        }

        /// 既に discover・root の自動 attach が有効な接続で、もう 1 ページ作って子まで attach する。
        async fn pptr_new_page_again(st: &Arc<CdpState>, c: ConnId) -> (String, String) {
            let f = call(st, Some(c), &create_blank(30)).await;
            let tab_sid = f[2]["params"]["sessionId"].as_str().unwrap().to_owned();
            let f = call(
                st,
                Some(c),
                &sreq(31, "Target.setAutoAttach", &tab_sid, PPTR_CHILD),
            )
            .await;
            let page_sid = f[1]["params"]["sessionId"].as_str().unwrap().to_owned();
            (tab_sid, page_sid)
        }

        #[tokio::test]
        async fn cdp3_discover_filter_all_announces_tabs_and_default_hides_them() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let t = new_page(&st, "about:blank");
            let u = "about:blank";
            // 省略（既定）はページのみ。
            let f = call(&st, Some(c), &discover(1, DISCOVER_ON)).await;
            assert_eq!(
                f,
                vec![json!({"id":1,"result":{}}), created_ev(&t, u, false)]
            );
            // `[{}]` へ広げると tab だけが新規に通知される。
            let f = call(&st, Some(c), &discover(2, DISCOVER_ALL)).await;
            assert_eq!(
                f,
                vec![
                    json!({"id":2,"result":{}}),
                    json!({"method":"Target.targetCreated","params":{"targetInfo": tab_info_json(1, u, false)}}),
                ]
            );
            // 既定へ戻すと tab の記録は黙って捨てる（targetDestroyed を出さない）。
            let f = call(&st, Some(c), &discover(3, DISCOVER_ON)).await;
            assert_eq!(f, vec![json!({"id":3,"result":{}})]);
            st.registry().close_target(&t).unwrap();
            let f = call(&st, Some(c), &ping(4)).await;
            assert_eq!(f.len(), 2);
            assert_eq!(f[1], destroyed_ev(&t));
            // Chromium の `[{"type":"page","exclude":true},{}]` は discover では未実装として拒否する。
            let p = r#""discover":true,"filter":[{"type":"page","exclude":true},{}]"#;
            let f = call(&st, Some(c), &discover(5, p)).await;
            assert_eq!(f, vec![err(-32602, "unsupported params", 5)]);
        }

        #[tokio::test]
        async fn cdp7_tab_session_commands_require_owning_connection() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c1 = open_conn(&st, 1);
            let c2 = open_conn(&st, 2);
            new_page(&st, "about:blank");
            let f = call(&st, Some(c1), &auto_attach(1, PPTR_ROOT)).await;
            let tab = f[1]["params"]["sessionId"].as_str().unwrap().to_owned();
            // 他接続の tab のセッション宛ては、子の attach も再開も拒否する。
            assert_eq!(
                call(
                    &st,
                    Some(c2),
                    &sreq(2, "Target.setAutoAttach", &tab, PPTR_CHILD)
                )
                .await,
                vec![serr(-32602, "invalid params", 2, &tab)]
            );
            assert_eq!(
                call(
                    &st,
                    Some(c2),
                    &sreq(3, "Runtime.runIfWaitingForDebugger", &tab, "{}")
                )
                .await,
                vec![serr(-32602, "invalid params", 3, &tab)]
            );
            assert_eq!(st.registry().session_count(), 1);
            // 接続なしの直接 dispatch も同様（所有を確認できない）。
            assert_eq!(
                call(
                    &st,
                    None,
                    &sreq(4, "Runtime.runIfWaitingForDebugger", &tab, "{}")
                )
                .await,
                vec![serr(-32602, "invalid params", 4, &tab)]
            );
        }

        #[tokio::test]
        async fn cdp3_get_target_info_returns_tab_actual_values() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let _t = new_page(&st, "https://example.test/");
            let req = format!(
                r#"{{"id":1,"method":"Target.getTargetInfo","params":{{"targetId":"{}"}}}}"#,
                id32(1 | (1 << 62))
            );
            let f = call(&st, Some(c), &req).await;
            assert_eq!(
                f,
                vec![json!({"id":1,"result":{"targetInfo":
                    tab_info_json(1, "https://example.test/", false)}})]
            );
            // tab は registry のターゲットではない: closeTarget は未知の ID と同じ拒否（未実装）。
            let req = format!(
                r#"{{"id":2,"method":"Target.closeTarget","params":{{"targetId":"{}"}}}}"#,
                id32(1 | (1 << 62))
            );
            assert_eq!(
                call(&st, Some(c), &req).await,
                vec![err(-32602, "invalid params", 2)]
            );
            // `Target.getTargets`・`Target.attachToTarget` は未実装のまま。
            for (id, m) in [(3, "Target.getTargets"), (4, "Target.attachToTarget")] {
                let r = format!(r#"{{"id":{id},"method":"{m}","params":{{}}}}"#);
                assert_eq!(
                    call(&st, Some(c), &r).await,
                    vec![err(-32601, "method not implemented", id)],
                    "{m}"
                );
            }
        }

        #[tokio::test]
        async fn cdp2_playwright_default_filter_path_unchanged() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            let f = call(&st, Some(c), &auto_attach(1, ON)).await;
            assert_eq!(f, vec![json!({"id":1,"result":{}})]);
            let f = call(&st, Some(c), &create_blank(2)).await;
            assert_eq!(
                f,
                vec![
                    json!({"method":"Target.attachedToTarget","params":{
                        "sessionId": id32(1), "targetInfo": page_info_json(1, "about:blank", true),
                        "waitingForDebugger": false}}),
                    json!({"id":2,"result":{"targetId": id32(1)}}),
                ]
            );
            // tab のセッションは作らず、ページのセッションが 1 つだけ。
            assert_eq!(st.registry().session_count(), 1);
            assert!(
                !st.registry()
                    .is_tab_session(&SessionId::parse(&id32(1)).unwrap())
            );
        }

        #[tokio::test]
        async fn cdp7_vanished_tab_is_reported_child_first_on_next_command() {
            let dir = TempDir::new();
            let st = state(&dir);
            let c = open_conn(&st, 1);
            new_page(&st, "about:blank");
            let f = call(&st, Some(c), &auto_attach(1, PPTR_ROOT)).await;
            let tab = f[1]["params"]["sessionId"].as_str().unwrap().to_owned();
            let f = call(
                &st,
                Some(c),
                &sreq(2, "Target.setAutoAttach", &tab, PPTR_CHILD),
            )
            .await;
            let page = f[1]["params"]["sessionId"].as_str().unwrap().to_owned();
            // 他経路（registry 直接）で閉じると、次のコマンドに 子 → tab の順で同伴する。
            st.registry()
                .close_target(&TargetId::parse(&id32(1)).unwrap())
                .unwrap();
            let f = call(&st, Some(c), &ping(3)).await;
            assert_eq!(f.len(), 3);
            assert_eq!(
                f[1],
                json!({"method":"Target.detachedFromTarget","sessionId":tab,"params":{
                    "sessionId": page, "targetId": id32(1)}})
            );
            assert_eq!(
                f[2],
                json!({"method":"Target.detachedFromTarget","params":{
                    "sessionId": tab, "targetId": id32(1 | (1 << 62))}})
            );
            // 通知は 1 回だけ。
            assert_eq!(call(&st, Some(c), &ping(4)).await.len(), 1);
        }
    }
}
