//! `POST /ai/act` の本体（TASK-128・`AISNAP-17`・`AISNAP-21`）。
//!
//! HTTP の受け口（Host・Origin・Content-Type の検査と応答）は [`crate::api`]。本モジュールは本文の検査と、
//! 操作（直前の取り直し → 写しの上での解決 → ホストへの操作）を行う。ブロッキングするため、呼び出し元は
//! スレッドへ移して呼ぶ（[`crate::blocking`]）。
//!
//! # 2026-11-19 のオーナー判断（TASK-128・#1617）
//!
//! - 最初は `click` と `fill` だけを入れる（段階導入）。`select`・`press` は #1632 で足した（`AISNAP-17`・
//!   TASK-128・MS-11。上限は core の `MAX_SELECT_VALUES` 等で、複製の前に確かめる。`press` のキーの一覧と、
//!   単一選択に 2 件以上の `select` はホストが検査して `invalid_params`）
//! - `sensitive`: `sensitive` の `fill`、または解決した時点で伏せる対象だった要素への操作があった世代では、以後
//!   その世代の間、すべての入力欄の値を要約・CDP に出さない（ホストの番号は取得ごとに変わり、次の取得で同じ
//!   要素を特定できないため）。印（core の `NavigationState::mark_redact_all`）は操作をホストへ送る前に付ける
//!   （失敗・時間切れでも途中まで入力されうるため）
//! - `busy`: 操作の実行中に来た `/ai/snapshot` の同期と別の操作は、待たせずに `busy`（409）
//!
//! # 2026-11-30 の利用者の判断（#1631）
//!
//! - 全部伏せた世代でも、伏せる対象でない欄の 3 つは出す: `type` が `submit`・`button`・`reset` の `input` の
//!   表示名、`checkbox`・`radio` の `checked`、`select` の選ばれた項目（core の `RedactAll`）。文字を打つ欄の値は
//!   今までどおり出さない。印を付けた `fill` の文字列は控え、表示名と控えのどちらかがもう一方を含むボタンが 1 つ
//!   でもあれば、その写しのボタンの表示名を全部出さない（ページが入力した欄の `type` を `button` へ書き換えた
//!   場合に備える。ページの番号の対応・自己申告には頼らない）。`fill` 以外（`press` の文字・`select` の値など、
//!   控えられない入力）で印を付けた世代は 3 つも出さない
//!
//! # spec に未記載の挙動（spec へは後追いで足す）
//!
//! - `/ai/snapshot` が操作モードの同期をしている間に来た操作も `busy`（同じ排他を読み側で取るため）
//! - 成功応答は `{"ok":true,"generation","navigated"}`。取り直し・ホストへの操作の失敗は `act_failed`（502）、
//!   ナビゲート結果が無ければ `no_navigation`（409。`/ai/snapshot` と同じ）
//!
//! # 既知の制約
//!
//! - 全部伏せた世代では、文字を打つ欄の値が消えるため、要約の名前・ref が伏せる前と変わりうる。控えた入力と
//!   照合が当たったとき・`fill` 以外で印を付けたときは、ボタンの表示名も消える。ページが値を変形して
//!   （反転・符号化など）表示名へ写した場合は照合では防げない（本文のテキストへ写すのと同じで、範囲外）
//! - 要求が固定するのはナビゲーション世代だけで、同じ世代の中でページが別の文書へ遷移していても、取り直した
//!   文書の上で解決して操作する（クライアントが見た文書とは照合しない）
//! - CDP からの見え方は [`crate::navigate`] の既知の制約と同じ（操作の結果はセッション付きの `DOM.*` から
//!   見えない。TASK-130）
//!
//! # 流れ
//!
//! 本文の検査 → 操作の排他（取れなければ `busy`）→ 確定結果の確認（無い・静的・世代違い）→ 直前の取り直し
//! （最小間隔によらない。`AISNAP-17`）→ 写しの上で一意に解決（`not_found`・`ambiguous`）→ 必要なら伏せる印 →
//! ホストへ操作 → 同期の記録を消す（成否によらず。次の `/ai/snapshot` で取り直させる）→ 操作の間に新しい
//! navigate が始まっていれば `stale`（#1637）。取り直し・ホストへの操作は確かめた世代に固定する（描画ゲートの中で
//! 別の世代・静的ページに変わっていれば送らずに `stale`）。`stale` の自動の再試行はしない（設計 §14.9 の未決。呼び出し元が `/ai/snapshot` を取り直して再度送る）。

use std::fmt;
use std::sync::TryLockError;

use fandhe_browser_core::NavigationGeneration;
use fandhe_browser_core::interactive::is_redaction_target;
use fandhe_browser_core::render::{
    ActAction, ActRequest, MAX_FILL_TEXT_BYTES, MAX_PRESS_KEY_BYTES, MAX_SELECT_VALUE_BYTES,
    MAX_SELECT_VALUES, RenderError,
};
use fandhe_browser_core::state::PageMode;
use serde_json::{Map, Value};

use crate::interactive::{
    MAX_TARGET_BYTES, ResolveError, SyncFailure, Target, resolve_target, sync_interactive_now_at,
};
use crate::plugin_api::AiState;

/// 本文の上限（バイト）。`select` の値（32 件 × 512 バイト = 16 KiB。JSON のエスケープで最大 6 倍）と対象の
/// 指定に余裕を足す（`fill` の 8192 バイトも収まる）。
pub const MAX_ACT_BODY_BYTES: usize = 128 * 1024;

/// 操作の成功結果。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ActOk {
    generation: NavigationGeneration,
    navigated: bool,
}

impl ActOk {
    /// 操作したページのナビゲーション世代。
    pub fn generation(&self) -> NavigationGeneration {
        self.generation
    }
    /// 操作で遷移が始まったか（最善努力。設計 §14.4）。
    pub fn navigated(&self) -> bool {
        self.navigated
    }
}

/// `POST /ai/act` の失敗（`AISNAP-17`・`AISNAP-21`）。[`Self::status_and_code`] が HTTP へ写す。
/// `Display` は固定の英文で、入力文字列・URL を含めない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ActError {
    /// 本文の不正（JSON・未知のキー・型・ref とセレクタの両方か無し・長さ・セレクタの構文）。
    InvalidParams,
    /// 未実装の操作（501）。#1632 で `select`・`press` を足した後は返さない（既存の呼び出し元の match のため残す）。
    NotImplemented,
    /// 別の操作の実行中。
    Busy,
    /// 直近のナビゲート結果が無い。
    NoNavigation,
    /// 確定結果が静的モード。
    NotInteractive,
    /// 世代が最新と違う・取得の後に対象が変わった。
    Stale,
    /// 一致する要素が無い。
    NotFound,
    /// 2 つ以上の要素が一致した。
    Ambiguous,
    /// 操作できない（不可視・`disabled`・隠れている・フォーカスが外れた・現在の文書が http(s) でない）。
    NotActionable,
    /// 新しいウィンドウ・ファイル選択を要求した。
    Unsupported,
    /// 描画層が無効。
    RenderingDisabled,
    /// ホストが破棄・再起動された（新しい navigate まで戻らない）。
    SessionLost,
    /// ページが操作モードの条件を満たさなくなった（`navigator.webdriver`。SEC-5）。
    Unavailable,
    /// 直前の取り直し・ホストへの操作に失敗した。
    Failed,
}

impl ActError {
    /// HTTP ステータスとエラーコード（2026-11-19 のオーナー判断の表。`no_navigation` は既存の `/ai/snapshot` と同じ）。
    pub fn status_and_code(self) -> (u16, &'static str) {
        match self {
            Self::InvalidParams => (400, "invalid_params"),
            Self::NotImplemented => (501, "not_implemented"),
            Self::NotFound => (404, "not_found"),
            Self::Busy => (409, "busy"),
            Self::NoNavigation => (409, "no_navigation"),
            Self::NotInteractive => (409, "not_interactive"),
            Self::Stale => (409, "stale"),
            Self::Ambiguous => (409, "ambiguous"),
            Self::NotActionable => (409, "not_actionable"),
            Self::Unsupported => (409, "unsupported"),
            Self::RenderingDisabled => (409, "rendering_disabled"),
            Self::SessionLost => (409, "session_lost"),
            Self::Unavailable => (409, "interactive_unavailable"),
            Self::Failed => (502, "act_failed"),
        }
    }

    fn from_sync(e: SyncFailure) -> Self {
        match e {
            SyncFailure::SessionLost => Self::SessionLost,
            SyncFailure::RenderingDisabled => Self::RenderingDisabled,
            SyncFailure::Stale => Self::Stale,
            SyncFailure::Unavailable => Self::Unavailable,
            _ => Self::Failed,
        }
    }

    fn from_render(e: &RenderError) -> Self {
        match e {
            RenderError::Stale | RenderError::PageNotLoaded => Self::Stale,
            // 現在の URL が http(s) でない文書（`about:blank` 等）は操作できない。
            RenderError::NotActionable | RenderError::InvalidState => Self::NotActionable,
            RenderError::Unsupported => Self::Unsupported,
            RenderError::InvalidParams => Self::InvalidParams,
            RenderError::SessionLost => Self::SessionLost,
            RenderError::RenderingDisabled => Self::RenderingDisabled,
            RenderError::NotInteractive => Self::NotInteractive,
            _ => Self::Failed,
        }
    }
}

impl fmt::Display for ActError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidParams => "invalid act parameters",
            Self::NotImplemented => "this action is not implemented yet",
            Self::Busy => "another operation is in progress",
            Self::NoNavigation => "no navigation has been performed yet",
            Self::NotInteractive => "page is not in interactive mode",
            Self::Stale => "page changed since the snapshot",
            Self::NotFound => "target not found",
            Self::Ambiguous => "target matches more than one element",
            Self::NotActionable => "target is not actionable",
            Self::Unsupported => "action requested an unsupported feature",
            Self::RenderingDisabled => "rendering is disabled",
            Self::SessionLost => "rendering host session was lost",
            Self::Unavailable => "page does not meet interactive mode requirements",
            Self::Failed => "failed to perform the action",
        })
    }
}

impl std::error::Error for ActError {}

/// 本文を検査した結果。`Debug` は入力文字列を出さない（[`ActAction`] の `Debug`）。
#[derive(Debug, PartialEq, Eq)]
struct Request {
    target: Target,
    generation: u64,
    action: ActAction,
}

/// 本文を検査する（副作用なし）。`{"ref" | "selector": <文字列>, "generation": <整数>, "action": {...}}`。
fn parse(body: &[u8]) -> Result<Request, ActError> {
    if body.len() > MAX_ACT_BODY_BYTES {
        return Err(ActError::InvalidParams);
    }
    let v: Value = serde_json::from_slice(body).map_err(|_| ActError::InvalidParams)?;
    let obj = v.as_object().ok_or(ActError::InvalidParams)?;
    only_keys(obj, &["ref", "selector", "generation", "action"])?;
    let target = match (obj.get("ref"), obj.get("selector")) {
        (Some(Value::String(r)), None) => Target::Ref(r.clone()),
        (None, Some(Value::String(s))) => Target::Selector(s.clone()),
        _ => return Err(ActError::InvalidParams),
    };
    if let Target::Ref(t) | Target::Selector(t) = &target
        && (t.is_empty() || t.len() > MAX_TARGET_BYTES)
    {
        return Err(ActError::InvalidParams);
    }
    let generation = obj
        .get("generation")
        .and_then(Value::as_u64)
        .ok_or(ActError::InvalidParams)?;
    let action = obj
        .get("action")
        .and_then(Value::as_object)
        .ok_or(ActError::InvalidParams)?;
    let action = match action.get("type").and_then(Value::as_str) {
        Some("click") => {
            only_keys(action, &["type"])?;
            ActAction::Click
        }
        Some("fill") => {
            only_keys(action, &["type", "text", "sensitive"])?;
            let text = action
                .get("text")
                .and_then(Value::as_str)
                .ok_or(ActError::InvalidParams)?;
            if text.len() > MAX_FILL_TEXT_BYTES {
                return Err(ActError::InvalidParams);
            }
            let sensitive = match action.get("sensitive") {
                None => false,
                Some(Value::Bool(b)) => *b,
                Some(_) => return Err(ActError::InvalidParams),
            };
            ActAction::Fill {
                text: text.to_owned(),
                sensitive,
            }
        }
        Some("select") => {
            only_keys(action, &["type", "values"])?;
            let values = action
                .get("values")
                .and_then(Value::as_array)
                .ok_or(ActError::InvalidParams)?;
            // 件数と長さを借用のまま確かめてから複製する。
            if values.is_empty() || values.len() > MAX_SELECT_VALUES {
                return Err(ActError::InvalidParams);
            }
            let values = values
                .iter()
                .map(|v| match v.as_str() {
                    Some(s) if s.len() <= MAX_SELECT_VALUE_BYTES => Ok(s.to_owned()),
                    _ => Err(ActError::InvalidParams),
                })
                .collect::<Result<_, _>>()?;
            ActAction::Select { values }
        }
        Some("press") => {
            only_keys(action, &["type", "key"])?;
            let key = action
                .get("key")
                .and_then(Value::as_str)
                .ok_or(ActError::InvalidParams)?;
            if key.is_empty() || key.len() > MAX_PRESS_KEY_BYTES {
                return Err(ActError::InvalidParams);
            }
            ActAction::Press {
                key: key.to_owned(),
            }
        }
        _ => return Err(ActError::InvalidParams),
    };
    Ok(Request {
        target,
        generation,
        action,
    })
}

fn only_keys(obj: &Map<String, Value>, allowed: &[&str]) -> Result<(), ActError> {
    if obj.keys().all(|k| allowed.contains(&k.as_str())) {
        Ok(())
    } else {
        Err(ActError::InvalidParams)
    }
}

/// `POST /ai/act` を処理する（ブロッキングする。呼び出し元はスレッドへ移す）。
pub fn act(state: &AiState, body: &[u8]) -> Result<ActOk, ActError> {
    let request = parse(body)?;
    let _guard = match state.operation_lock().try_write() {
        Ok(g) => g,
        Err(TryLockError::WouldBlock) => return Err(ActError::Busy),
        // 書き込みは `()` だけで壊れる状態が無いため、poison は回復して使う。
        Err(TryLockError::Poisoned(p)) => p.into_inner(),
    };
    let app = state.app();
    let nav = app.navigation();
    let generation = check_current(state, request.generation)?;
    // 直前の取り直し（最小間隔によらない。`AISNAP-17`）。失敗の扱いは `/ai/snapshot` と同じ（無効化を含む）。
    // 確かめた世代に固定し、その後に確定した新しいページは取り直さない（#1637）。
    let synced =
        sync_interactive_now_at(app, state.sync_tracker(), generation).map_err(ActError::from_sync);
    let result = synced.and_then(|()| {
        let (g, latest) = nav.latest_with_generation().ok_or(ActError::Stale)?;
        if g != generation {
            return Err(ActError::Stale);
        }
        let doc = latest.interactive().ok_or(ActError::Stale)?;
        let resolved = resolve_target(doc, &request.target).map_err(|e| match e {
            ResolveError::NotFound => ActError::NotFound,
            ResolveError::Ambiguous => ActError::Ambiguous,
            ResolveError::InvalidTarget => ActError::InvalidParams,
            _ => ActError::Failed,
        })?;
        let document = doc.document();
        let node = resolved.node();
        let tag = document.local_name(node).ok_or(ActError::Failed)?;
        let attrs = ["id", "name", "type"].map(|a| document.attribute(node, a));
        let req = ActRequest::new(
            doc.page().clone(),
            doc.snapshot(),
            resolved.number(),
            tag,
            attrs,
            request.action.clone(),
        )
        .map_err(|e| ActError::from_render(&e))?;
        let sensitive = matches!(
            request.action,
            ActAction::Fill {
                sensitive: true,
                ..
            }
        ) || is_redaction_target(doc, node);
        if sensitive {
            let input = match &request.action {
                ActAction::Fill { text, .. } => Some(text.as_str()),
                _ => None,
            };
            nav.mark_redact_all(generation, input)
                .map_err(|_| ActError::Stale)?;
        }
        let out = app.act_at(generation, &req).map_err(|e| {
            let err = ActError::from_render(&e);
            if err == ActError::SessionLost {
                // ホストが失われた。古い内容を今のページと取り違えないよう確定結果を無効にする（`AISNAP-20`）。
                let _ = nav.invalidate_interactive(generation);
            }
            err
        });
        // 成否によらず、次の `/ai/snapshot` で取り直させる（途中まで入力されうるため）。
        state.sync_tracker().clear();
        out
    });
    // `/ai/navigate` は操作の排他を取らず、描画ゲートより前に世代を進める。取り直し・解決・操作の間に新しい
    // navigate が始まっていたら、対象のページはもう最新でないため、成否によらず `stale` で返す（#1637）。
    if nav.current_generation() != generation {
        return Err(ActError::Stale);
    }
    let result = result?;
    Ok(ActOk {
        generation,
        navigated: result.navigated(),
    })
}

/// 確定結果が操作モードで、要求の世代が最新かを確かめる（[`crate::wait`] も使う）。
pub(crate) fn check_current(
    state: &AiState,
    requested: u64,
) -> Result<NavigationGeneration, ActError> {
    let nav = state.app().navigation();
    let Some((generation, latest)) = nav.latest_with_generation() else {
        return Err(if nav.interactive_lost() {
            ActError::SessionLost
        } else {
            ActError::NoNavigation
        });
    };
    if latest.mode() != PageMode::Interactive {
        return Err(ActError::NotInteractive);
    }
    if generation.get() != requested {
        return Err(ActError::Stale);
    }
    Ok(generation)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `AISNAP-17`・TASK-128・MS-11・2026-11-19 の判断・#1632: 本文の検査。ref とセレクタは片方だけ。
    #[test]
    fn aisnap17_parse_body() {
        let p = |s: &str| parse(s.as_bytes());
        assert_eq!(
            p(r##"{"selector":"#a","generation":3,"action":{"type":"click"}}"##),
            Ok(Request {
                target: Target::Selector("#a".into()),
                generation: 3,
                action: ActAction::Click
            })
        );
        assert_eq!(
            p(
                r#"{"ref":"e1","generation":1,"action":{"type":"fill","text":"hi","sensitive":true}}"#
            ),
            Ok(Request {
                target: Target::Ref("e1".into()),
                generation: 1,
                action: ActAction::Fill {
                    text: "hi".into(),
                    sensitive: true
                }
            })
        );
        let act = |body: &str| p(body).map(|r| r.action);
        assert_eq!(
            act(r#"{"ref":"e1","generation":1,"action":{"type":"select","values":["a","b"]}}"#),
            Ok(ActAction::Select {
                values: vec!["a".into(), "b".into()]
            })
        );
        assert_eq!(
            act(r#"{"ref":"e1","generation":1,"action":{"type":"press","key":"Enter"}}"#),
            Ok(ActAction::Press {
                key: "Enter".into()
            })
        );
        for body in [
            r#"{"ref":"e1","selector":"a","generation":1,"action":{"type":"click"}}"#,
            r#"{"generation":1,"action":{"type":"click"}}"#,
            r#"{"ref":"","generation":1,"action":{"type":"click"}}"#,
            r#"{"ref":"e1","action":{"type":"click"}}"#,
            r#"{"ref":"e1","generation":-1,"action":{"type":"click"}}"#,
            r#"{"ref":"e1","generation":1,"action":{"type":"click","x":1}}"#,
            r#"{"ref":"e1","generation":1,"action":{"type":"fill"}}"#,
            r#"{"ref":"e1","generation":1,"action":{"type":"fill","text":"a","sensitive":"yes"}}"#,
            r#"{"ref":"e1","generation":1,"action":{"type":"hover"}}"#,
            r#"{"ref":"e1","generation":1,"action":{"type":"select"}}"#,
            r#"{"ref":"e1","generation":1,"action":{"type":"select","values":[]}}"#,
            r#"{"ref":"e1","generation":1,"action":{"type":"select","values":"a"}}"#,
            r#"{"ref":"e1","generation":1,"action":{"type":"select","values":[1]}}"#,
            r#"{"ref":"e1","generation":1,"action":{"type":"select","values":["a"],"key":"x"}}"#,
            r#"{"ref":"e1","generation":1,"action":{"type":"press"}}"#,
            r#"{"ref":"e1","generation":1,"action":{"type":"press","key":""}}"#,
            r#"{"ref":"e1","generation":1,"action":{"type":"press","key":1}}"#,
            r#"{"ref":"e1","generation":1,"action":{"type":"press","key":"a","text":"x"}}"#,
            r#"{"ref":"e1","generation":1,"action":{"type":"click"},"x":1}"#,
            "[]",
        ] {
            assert_eq!(p(body), Err(ActError::InvalidParams), "{body}");
        }
        let long = format!(
            r#"{{"ref":"e1","generation":1,"action":{{"type":"fill","text":"{}"}}}}"#,
            "a".repeat(MAX_FILL_TEXT_BYTES + 1)
        );
        assert_eq!(p(&long), Err(ActError::InvalidParams));
        let long_ref = format!(
            r#"{{"ref":"{}","generation":1,"action":{{"type":"click"}}}}"#,
            "a".repeat(MAX_TARGET_BYTES + 1)
        );
        assert_eq!(p(&long_ref), Err(ActError::InvalidParams));
        // `select`・`press` の上限（core の上限と同じ値）。
        let select = |n: usize, len: usize| {
            let v = serde_json::to_string(&vec!["v".repeat(len); n]).unwrap();
            format!(r#"{{"ref":"e1","generation":1,"action":{{"type":"select","values":{v}}}}}"#)
        };
        let press = |n: usize| {
            format!(
                r#"{{"ref":"e1","generation":1,"action":{{"type":"press","key":"{}"}}}}"#,
                "k".repeat(n)
            )
        };
        for ok in [
            select(MAX_SELECT_VALUES, MAX_SELECT_VALUE_BYTES),
            press(MAX_PRESS_KEY_BYTES),
        ] {
            assert!(p(&ok).is_ok(), "{ok}");
        }
        for bad in [
            select(MAX_SELECT_VALUES + 1, 1),
            select(1, MAX_SELECT_VALUE_BYTES + 1),
            press(MAX_PRESS_KEY_BYTES + 1),
        ] {
            assert_eq!(p(&bad), Err(ActError::InvalidParams));
        }
        // 上限いっぱいの `select` を最大のエスケープで書いても本文の上限に収まる。
        let value = format!(r#""{}""#, "\\u0076".repeat(MAX_SELECT_VALUE_BYTES));
        let values = vec![value; MAX_SELECT_VALUES].join(",");
        let escaped = format!(
            r#"{{"ref":"e1","generation":1,"action":{{"type":"select","values":[{values}]}}}}"#
        );
        assert!(escaped.len() <= MAX_ACT_BODY_BYTES, "{}", escaped.len());
        assert!(p(&escaped).is_ok());
    }

    /// 2026-11-19 の判断の HTTP の表（`not_found` 404・状態は 409・失敗は 502）。
    #[test]
    fn aisnap21_status_table() {
        use ActError::*;
        assert_eq!(NotFound.status_and_code(), (404, "not_found"));
        assert_eq!(Busy.status_and_code(), (409, "busy"));
        assert_eq!(InvalidParams.status_and_code(), (400, "invalid_params"));
        assert_eq!(NotImplemented.status_and_code(), (501, "not_implemented"));
        assert_eq!(Failed.status_and_code(), (502, "act_failed"));
        for e in [
            NotInteractive,
            Stale,
            Ambiguous,
            NotActionable,
            Unsupported,
            RenderingDisabled,
            SessionLost,
            Unavailable,
        ] {
            assert_eq!(e.status_and_code().0, 409, "{e:?}");
        }
    }
}
