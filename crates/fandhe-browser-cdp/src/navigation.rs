//! ターゲット別の遷移状態表 [`TargetNavigations`]（TASK-42（42.2・42.4）・#658、ビヘイビア `CDP-1`・`SEC-2`・MS-4）。
//!
//! `Page.navigate`（[`crate::page`]）が書き込み、`DOM.getDocument`（[`crate::dom`]）が
//! `sessionId` 付きで読む。ターゲット別の遷移状態の所有者をここ 1 か所にし、
//! `CdpState`（[`crate::server::CdpState`]）が保持する。crate 内部専用で公開 API は変えない。
//!
//! 保持件数はレジストリに登録済みのターゲット数以下（上限 `MAX_TARGETS`）。閉じたターゲットの
//! 状態は次の [`TargetNavigations::get_or_create`] で破棄し、作成・遷移・閉鎖の繰り返しで
//! 取得済み HTML が無制限に蓄積しないようにする（`SEC-2`）。

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use fandhe_browser_core::{NavigationScope, NavigationState, ScriptContextHandle};

use crate::target::{TargetId, TargetRegistry};

/// `Page.getFrameTree` が返すメインフレームの現在状態（43.3i・#1037。将来の拡張に備え構造体にする。`REPAIR-4`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MainFrameSnapshot {
    /// 現在の文書 URL。
    pub(crate) url: String,
    /// 現在の文書の `loaderId`（世代の hex。`Page.navigate`・`Page.frameNavigated` と同じ書式）。
    pub(crate) loader_id: String,
}

/// 初期 `about:blank` を確定済みの新規状態を作る（begin + clear）。
/// `commit_initial_blank` と初期 `loaderId` の導出が同じ手順を共有し、値の食い違いを防ぐ。
fn new_committed_blank_state(context: Option<String>) -> Option<NavigationState> {
    let nav = NavigationState::in_context(context);
    nav.begin_navigation()
        .and_then(|g| nav.clear_navigation(g))
        .ok()?;
    Some(nav)
}

/// 初期 `about:blank` 確定後の `loaderId`（まだ状態を持たない止めたターゲットの `Page.getFrameTree` 用）。
fn initial_blank_loader_id() -> Option<String> {
    let nav = new_committed_blank_state(None)?;
    Some(format!("{:x}", nav.current_generation().get()))
}

/// ターゲット別の遷移状態表（`CDP-1` のターゲット境界）。
///
/// 別ターゲットへの `Page.navigate` が他ターゲットの HTML・URL を上書きしないよう分離する。
pub(crate) struct TargetNavigations {
    inner: Mutex<HashMap<TargetId, Arc<NavigationState>>>,
    /// 評価コンテキストのハンドル（`AppState::script_contexts()` の clone）。表からターゲットの状態を
    /// 外すたびに、その scope の世代記録とコンテキストを `release_scope` で解放する
    /// （core の追跡 scope 数が上限に達しないようにする。`CDP-7`・TASK-44.6・#1217）。
    script_contexts: ScriptContextHandle,
}

impl TargetNavigations {
    pub(crate) fn new(script_contexts: ScriptContextHandle) -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            script_contexts,
        }
    }

    /// 表から外した状態の scope を解放する。ロック（registry・本表）を手放してから呼ぶ。
    fn release_all(&self, removed: Vec<Arc<NavigationState>>) {
        for nav in removed {
            self.release_scope(nav.scope());
        }
    }

    /// `scope` の評価コンテキストを解放する（常に `Ok` の API。失敗しても遷移系は止めない）。
    pub(crate) fn release_scope(&self, scope: NavigationScope) {
        let _ = self.script_contexts.release_scope(scope);
    }

    /// 閉じたターゲットの状態を表から外して解放する（`CdpState::release_connection` の末尾から呼び、
    /// コンテキストの破棄で消えたターゲットの scope を即時に解放する）。
    pub(crate) fn prune(&self, registry: &TargetRegistry) {
        let removed = {
            let mut m = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            Self::drain_closed(&mut m, registry)
        };
        self.release_all(removed);
    }

    /// 閉じたターゲットの状態を取り除いて返す（ロックは呼び出し側が保持）。
    fn drain_closed(
        m: &mut HashMap<TargetId, Arc<NavigationState>>,
        registry: &TargetRegistry,
    ) -> Vec<Arc<NavigationState>> {
        let closed: Vec<TargetId> = m
            .keys()
            .filter(|id| registry.target(id).is_none())
            .cloned()
            .collect();
        closed.iter().filter_map(|id| m.remove(id)).collect()
    }

    /// 閉じたターゲットの状態を破棄したうえで、`tid` の状態を返す（なければ作る）。
    ///
    /// `tid` がレジストリに無い場合は表へ挿入せず、表に載らない切り離された状態を返す
    /// （セッション解決と挿入の間にターゲットが閉じられても、件数が生存ターゲット数を超えない）。その状態は
    /// ブラウザコンテキストを持たず、描画層では描けない（`PROF-7`）。
    pub(crate) fn get_or_create(
        &self,
        registry: &TargetRegistry,
        tid: &TargetId,
    ) -> Arc<NavigationState> {
        let (removed, state) = {
            let mut m = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            let removed = Self::drain_closed(&mut m, registry);
            let state = match registry.render_context(tid) {
                Err(_) => Arc::new(NavigationState::new()),
                Ok(context) => Arc::clone(
                    m.entry(tid.clone())
                        .or_insert_with(|| Arc::new(NavigationState::in_context(context))),
                ),
            };
            (removed, state)
        };
        self.release_all(removed);
        state
    }

    /// 新規ターゲットの初期 `about:blank` 文書を確定する（`Target.createTarget`・`Runtime.runIfWaitingForDebugger`
    /// から呼ばれる。#910・`CDP-2`）。取得を伴わない。
    ///
    /// 登録済みのターゲットで、遷移状態がまだ無いときだけ確定して `true` を返す。既に状態がある
    /// （`Page.navigate` が先に走った等）・未登録のターゲットは何もせず `false`（遷移を中断しない。表にも入れない）。
    pub(crate) fn commit_initial_blank(&self, registry: &TargetRegistry, tid: &TargetId) -> bool {
        let (removed, committed) = {
            let mut m = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            let removed = Self::drain_closed(&mut m, registry);
            let committed = match registry.render_context(tid) {
                Ok(context) if !m.contains_key(tid) => match new_committed_blank_state(context) {
                    Some(nav) => {
                        m.insert(tid.clone(), Arc::new(nav));
                        true
                    }
                    None => false,
                },
                _ => false,
            };
            (removed, committed)
        };
        self.release_all(removed);
        committed
    }

    /// `tid` のメインフレームの現在状態を読み取り専用で返す（`Page.getFrameTree`。43.3i・#1037・`CDP-2`）。
    ///
    /// 未登録のターゲットは `None`（呼び出し側が `invalid params` に写す）。状態を作らず
    /// `commit_initial_blank` も呼ばない。`url` は registry の値（止めたターゲットでは `about:blank`）、
    /// `loader_id` は遷移状態の現在世代の hex。状態が無い（止めた）ターゲットは
    /// 再開時に `commit_initial_blank` が作る世代と同じ値を返し、再開の前後で変わらない。
    ///
    /// 簡易実装（`REPAIR-3`）: 遷移中（begin 後・確定前）や取得失敗後は「進行中または失敗した世代」を返し、
    /// `url` も registry の値（直前の URL、失敗時は試行した URL）になる。Chromium は確定済みの直前文書を返す。
    /// また `url` と世代は別々に読むため、確定の瞬間に食い違う組を一瞬観測し得る。
    pub(crate) fn frame_snapshot(
        &self,
        registry: &TargetRegistry,
        tid: &TargetId,
    ) -> Option<MainFrameSnapshot> {
        let url = registry.target(tid)?.url().to_string();
        let loader_id = match self.get(tid) {
            Some(nav) => format!("{:x}", nav.current_generation().get()),
            None => initial_blank_loader_id()?,
        };
        Some(MainFrameSnapshot { url, loader_id })
    }

    /// 読み取り専用。表に無ければ `None`（作成しない）。
    pub(crate) fn get(&self, tid: &TargetId) -> Option<Arc<NavigationState>> {
        let m = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        m.get(tid).map(Arc::clone)
    }

    /// 閉じられたターゲットの状態を破棄し、その scope を解放する。
    pub(crate) fn forget(&self, tid: &TargetId) {
        let removed = {
            let mut m = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            m.remove(tid)
        };
        if let Some(nav) = removed {
            self.release_scope(nav.scope());
        }
    }

    /// [`Self::forget`] に加え、表に載っていない（切り離された）状態 `detached` の scope も解放する。
    /// 遷移中にターゲットが閉じられた場合、`get_or_create` が返した状態が表に無く `forget` では
    /// scope が残るため（`navigate_gated` が世代を記録済み）。
    pub(crate) fn forget_with(&self, tid: &TargetId, detached: &NavigationState) {
        self.forget(tid);
        self.release_scope(detached.scope());
    }

    /// 保持しているターゲット数。
    pub(crate) fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

impl fmt::Debug for TargetNavigations {
    /// HTML・URL は出さず件数だけを出す。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TargetNavigations")
            .field("targets", &self.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::target::{MAX_TARGETS, TargetKind};

    #[test]
    fn cdp2_commit_initial_blank_commits_once_and_skips_unknown_or_existing() {
        let reg = TargetRegistry::new();
        let t = reg.create_target(TargetKind::Page, "about:blank").unwrap();
        let n = TargetNavigations::new(ScriptContextHandle::disabled());
        assert!(n.commit_initial_blank(&reg, &t));
        assert!(n.get(&t).unwrap().latest().is_some());
        // 2 回目は何もしない。
        assert!(!n.commit_initial_blank(&reg, &t));
        // 既に状態がある（get_or_create 済み）ターゲットは中断しない。
        let t2 = reg.create_target(TargetKind::Page, "about:blank").unwrap();
        let st = n.get_or_create(&reg, &t2);
        assert!(!n.commit_initial_blank(&reg, &t2));
        assert!(st.latest().is_none());
        // 未登録のターゲットは表へ入れない。
        let ghost = TargetId::parse("ghost-1").unwrap();
        assert!(!n.commit_initial_blank(&reg, &ghost));
        assert_eq!(n.len(), 2);
    }

    #[test]
    fn cdp1_get_does_not_create_and_get_or_create_is_stable() {
        let reg = TargetRegistry::new();
        let t = reg.create_target(TargetKind::Page, "about:blank").unwrap();
        let n = TargetNavigations::new(ScriptContextHandle::disabled());
        assert!(n.get(&t).is_none());
        assert_eq!(n.len(), 0);
        let a = n.get_or_create(&reg, &t);
        let b = n.get_or_create(&reg, &t);
        assert!(Arc::ptr_eq(&a, &b));
        assert!(Arc::ptr_eq(&a, &n.get(&t).unwrap()));
        assert_eq!(n.len(), 1);
    }

    #[test]
    fn cdp1_closed_target_state_is_pruned() {
        let reg = TargetRegistry::new();
        let t1 = reg.create_target(TargetKind::Page, "about:blank").unwrap();
        let t2 = reg.create_target(TargetKind::Page, "about:blank").unwrap();
        let n = TargetNavigations::new(ScriptContextHandle::disabled());
        n.get_or_create(&reg, &t1);
        n.get_or_create(&reg, &t2);
        assert_eq!(n.len(), 2);
        reg.close_target(&t1).unwrap();
        n.get_or_create(&reg, &t2);
        assert_eq!(n.len(), 1);
        assert!(n.get(&t1).is_none());
        assert!(n.get(&t2).is_some());
    }

    #[test]
    fn cdp1_unregistered_target_is_not_inserted() {
        let reg = TargetRegistry::new();
        let t = reg.create_target(TargetKind::Page, "about:blank").unwrap();
        reg.close_target(&t).unwrap();
        let n = TargetNavigations::new(ScriptContextHandle::disabled());
        let _detached = n.get_or_create(&reg, &t);
        assert_eq!(n.len(), 0);
        assert!(n.get(&t).is_none());
    }

    #[test]
    fn sec2_len_is_bounded_by_max_targets_across_churn() {
        let reg = TargetRegistry::new();
        let n = TargetNavigations::new(ScriptContextHandle::disabled());
        for _ in 0..3 {
            let ids: Vec<TargetId> = (0..MAX_TARGETS)
                .map(|_| reg.create_target(TargetKind::Page, "about:blank").unwrap())
                .collect();
            for id in &ids {
                n.get_or_create(&reg, id);
            }
            assert_eq!(n.len(), MAX_TARGETS);
            for id in &ids {
                reg.close_target(id).unwrap();
            }
        }
        let t = reg.create_target(TargetKind::Page, "about:blank").unwrap();
        n.get_or_create(&reg, &t);
        assert_eq!(n.len(), 1);
    }

    #[test]
    fn cdp2_initial_blank_loader_id_matches_commit_initial_blank() {
        let reg = TargetRegistry::new();
        let t = reg.create_target(TargetKind::Page, "about:blank").unwrap();
        let n = TargetNavigations::new(ScriptContextHandle::disabled());
        assert!(n.commit_initial_blank(&reg, &t));
        let committed = format!("{:x}", n.get(&t).unwrap().current_generation().get());
        assert_eq!(committed, "2");
        assert_eq!(initial_blank_loader_id().as_deref(), Some("2"));
    }

    #[test]
    fn cdp2_frame_snapshot_uses_registry_url_and_generation() {
        use fandhe_browser_core::NavigationResult;
        let reg = TargetRegistry::new();
        let t = reg.create_target(TargetKind::Page, "about:blank").unwrap();
        let n = TargetNavigations::new(ScriptContextHandle::disabled());
        // 状態なし（止めたターゲット相当）。状態は作らない。
        let snap = n.frame_snapshot(&reg, &t).unwrap();
        assert_eq!(
            snap,
            MainFrameSnapshot {
                url: "about:blank".into(),
                loader_id: "2".into()
            }
        );
        assert_eq!(n.len(), 0);
        // 確定後も同じ値。
        assert!(n.commit_initial_blank(&reg, &t));
        assert_eq!(n.frame_snapshot(&reg, &t).unwrap().loader_id, "2");
        // 取得を伴う遷移の確定後は、その URL と世代。
        let t2 = reg.create_target(TargetKind::Page, "about:blank").unwrap();
        let st = n.get_or_create(&reg, &t2);
        let g = st.begin_navigation().unwrap();
        st.commit_navigation(g, NavigationResult::new("https://a.test/", ""))
            .unwrap();
        reg.set_target_url(&t2, "https://a.test/").unwrap();
        assert_eq!(
            n.frame_snapshot(&reg, &t2).unwrap(),
            MainFrameSnapshot {
                url: "https://a.test/".into(),
                loader_id: "1".into()
            }
        );
        // 未登録のターゲットは None。
        let ghost = TargetId::parse("ghost-1").unwrap();
        assert!(n.frame_snapshot(&reg, &ghost).is_none());
        assert_eq!(n.len(), 2);
    }

    #[test]
    fn cdp1_debug_shows_count_only() {
        let n = TargetNavigations::new(ScriptContextHandle::disabled());
        assert_eq!(format!("{n:?}"), "TargetNavigations { targets: 0 }");
    }
}
