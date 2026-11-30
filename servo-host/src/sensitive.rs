//! 操作モードで `sensitive` の `fill` をした要素の記憶（`AISNAP-17`・#1631。設計 `docs/design/servo-host-design.md` §14.3・§14.4）。
//!
//! 役割: `page::ServoHandler::act` が `sensitive` の `fill` を入力の前に覚え、`dom_snapshot` がその要素の番号を
//! 応答の `sensitive` で返す。要素は Servo が要素ごとに振る ID（`JSValue::Element`。要素が文書にある間は変わらない）で
//! 覚えるため、取得のたびに番号が振り直されても同じ要素を指せる。本体はこれを使って、伏せる欄を要素ごとに
//! 絞れるか判断する（`nodes` の数が `remembered` と同じときだけ。違えば今までどおり全部伏せる）。
//!
//! - 覚えた要素は `load`（新しい文書）でだけ忘れる。ページから始まる遷移では忘れない。遷移した先の文書には
//!   覚えた要素が無く、`nodes` が `remembered` より少なくなる（本体は全部伏せに戻る）
//! - 覚えられる数は [`MAX_SENSITIVE_ELEMENTS`] まで。超えた分は覚えずに `remembered` だけを数える（同じく全部伏せに戻る）
//! - `sensitive` の `fill` が失敗したら、`remembered` だけをもう 1 つ足す（入力が別の欄へこぼれうるため。同じく全部伏せに戻る）。
//!   ページがフォーカスを移して戻し、`fill` が成功した場合のこぼれは見分けられない（既知の制約）
//! - 番号との対応はページの JS の中の直列化の結果（自己申告）で決まる。ページは対応を偽れるため、本体はこの答えを
//!   伏せる欄を広げる側にだけ使う前提で扱う

use std::collections::HashSet;

/// 覚える要素の数の上限。超えた要素は覚えず数だけを数える（本体は全部伏せに戻る）。
pub(crate) const MAX_SENSITIVE_ELEMENTS: usize = 256;

/// `sensitive` の `fill` をした要素の ID の集合。`load` で空にする。
#[derive(Debug, Default)]
pub(crate) struct SensitiveElements {
    ids: HashSet<String>,
    /// 覚えるよう求められた別々の要素の数（上限を超えて覚えなかった分を含む。飽和する）。
    remembered: u64,
}

/// `dom_snapshot` の応答の `sensitive`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SensitiveReport {
    /// 覚えるよう求められた別々の要素の数。
    pub remembered: u64,
    /// この取得で見つかった、覚えた要素の番号（昇順）。
    pub nodes: Vec<u64>,
}

impl SensitiveElements {
    /// 要素を覚える。同じ要素は 2 度数えない。上限を超えたら覚えずに数だけを足す。
    pub(crate) fn remember(&mut self, id: &str) {
        if self.ids.contains(id) {
            return;
        }
        if self.ids.len() < MAX_SENSITIVE_ELEMENTS {
            self.ids.insert(id.to_owned());
        }
        self.remembered = self.remembered.saturating_add(1);
    }

    /// 要素を特定せずに数だけを足す（`sensitive` の `fill` が失敗したとき）。入力が途中でフォーカスの移った先
    /// （別の欄）へ入りうるため、以後 `load` まで `nodes` の数が `remembered` に届かなくする（本体は全部伏せに戻る）。
    pub(crate) fn count_unlocated(&mut self) {
        self.remembered = self.remembered.saturating_add(1);
    }

    /// すべて忘れる（`load` が呼ぶ）。
    pub(crate) fn clear(&mut self) {
        self.ids.clear();
        self.remembered = 0;
    }

    /// 取得の要素 ID（番号の順）から、覚えた要素の番号を集める。
    pub(crate) fn report(&self, element_ids: &[String]) -> SensitiveReport {
        let nodes = element_ids
            .iter()
            .enumerate()
            .filter(|(_, id)| self.ids.contains(id.as_str()))
            .map(|(n, _)| n as u64)
            .collect();
        SensitiveReport {
            remembered: self.remembered,
            nodes,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    /// AISNAP-17・#1631: 覚えた要素を、取得のたびに振り直される番号で返す。並びが変わっても同じ要素を指す。
    #[test]
    fn reports_numbers_of_remembered_elements_across_snapshots() {
        let mut s = SensitiveElements::default();
        s.remember("pw");
        s.remember("pw");
        assert_eq!(
            s.report(&ids(&["html", "q", "pw"])),
            SensitiveReport {
                remembered: 1,
                nodes: vec![2]
            }
        );
        // 前に要素が足されて番号が変わった取得。
        assert_eq!(s.report(&ids(&["html", "new", "q", "pw"])).nodes, vec![3]);
    }

    /// AISNAP-17・#1631: 覚えた要素が文書から消えた（遷移の後など）ときは、番号の数が `remembered` より少ない。
    #[test]
    fn missing_element_leaves_fewer_nodes_than_remembered() {
        let mut s = SensitiveElements::default();
        s.remember("pw");
        s.remember("otp");
        let r = s.report(&ids(&["html", "pw"]));
        assert_eq!((r.remembered, r.nodes), (2, vec![1]));
    }

    /// AISNAP-17・#1631: 上限を超えた要素と失敗した `fill` は、覚えず数だけを足す（番号の数が `remembered` に届かない）。
    /// `load` で空になる。
    #[test]
    fn overflow_counts_without_remembering_and_clear_resets() {
        let mut s = SensitiveElements::default();
        let all: Vec<String> = (0..=MAX_SENSITIVE_ELEMENTS)
            .map(|i| format!("e{i}"))
            .collect();
        for id in &all {
            s.remember(id);
        }
        let r = s.report(&all);
        assert_eq!(r.remembered, MAX_SENSITIVE_ELEMENTS as u64 + 1);
        assert_eq!(r.nodes.len(), MAX_SENSITIVE_ELEMENTS);
        s.clear();
        s.remember("pw");
        s.count_unlocated();
        assert_eq!(
            s.report(&ids(&["pw"])),
            SensitiveReport {
                remembered: 2,
                nodes: vec![0]
            }
        );
        s.clear();
        assert_eq!(
            s.report(&all),
            SensitiveReport {
                remembered: 0,
                nodes: vec![]
            }
        );
    }
}
