//! form: `<select>` の選択中の `<option>` と値の解決（`CORE-5` (4)・`AISNAP-12`・`COMPAT-1`・TASK-114・MS-3）。
//!
//! HTML Standard の `select` の selectedness setting algorithm を、属性だけで決まる初期状態（dirtiness なし）について再現する。
//! 利用者の操作・スクリプトで変わった選択状態は扱わない（JS 実行側の範囲）。

use super::{Children, Document, HTML_NAMESPACE_URI, NodeData, NodeId};
use crate::selector::html_local_name_eq;
use std::num::IntErrorKind;

/// 選択中の `<option>` 1 件。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SelectedOption {
    /// `<option>` 要素。
    pub node: NodeId,
    /// `value` 属性、無ければテキスト（ASCII 空白を除いて畳んだもの）。
    pub value: String,
    /// `disabled` 属性を持つか、`disabled` の `<optgroup>` の中にある。フォームの送信値からは外す。
    pub disabled: bool,
}

impl Document {
    /// HTML の `<select>` で選択中の `<option>` を文書順で返す。
    ///
    /// - 対象: `select` の子孫の `option`（`optgroup` 内を含む。入れ子の `select` の中は数えない）
    /// - 単一選択: `selected` 属性付きのうち最後の 1 件。無く、表示行数が 1 なら最初の disabled でない `option`
    /// - `multiple`: `selected` 属性付きのすべて（既定の選択はしない）
    /// - `select` でない・範囲外の `id` は空
    pub fn selected_options(&self, select: NodeId) -> Vec<SelectedOption> {
        self.selected_option_entries(select)
            .into_iter()
            .map(|(node, disabled)| SelectedOption {
                node,
                value: self.option_value(node),
                disabled,
            })
            .collect()
    }

    /// [`Self::selected_options`] と同じ決まりで、選択中の `<option>` 要素だけを文書順で返す。
    /// 値（子孫テキストの連結）を作らないため、走査量を自前で抑えたい呼び出し元（ai の名前付け）向け。
    pub fn selected_option_nodes(&self, select: NodeId) -> Vec<NodeId> {
        self.selected_option_entries(select)
            .into_iter()
            .map(|(node, _)| node)
            .collect()
    }

    /// 選択中の `<option>` と disabled かどうか（決まりは [`Self::selected_options`]）。
    fn selected_option_entries(&self, select: NodeId) -> Vec<(NodeId, bool)> {
        if !self.is_html_element_named(select, "select") {
            return Vec::new();
        }
        let multiple = self.attribute(select, "multiple").is_some();
        let options = self.list_of_options(select);
        let mut chosen: Vec<(NodeId, bool)> = options
            .iter()
            .copied()
            .filter(|(o, _)| self.attribute(*o, "selected").is_some())
            .collect();
        if !multiple {
            if chosen.len() > 1 {
                chosen.drain(..chosen.len() - 1);
            }
            if chosen.is_empty() && self.select_display_size(select, multiple) == 1 {
                chosen.extend(options.iter().copied().find(|(_, disabled)| !disabled));
            }
        }
        chosen
    }

    /// `select` の list of options（`option` と disabled かどうか）を文書順で返す。
    /// 子を事前に全件確保せず、`Children` のスタックで辿る（入れ子の `select` は降りない）。
    /// 歩数は [`Document::descendants`] と同じく `node_count` までで、壊れた arena でも止まる。
    fn list_of_options(&self, select: NodeId) -> Vec<(NodeId, bool)> {
        let mut out = Vec::new();
        let mut remaining_steps = self.node_count();
        // 各段: 子のイテレータと、その段が disabled の optgroup の中か。
        let mut stack: Vec<(Children<'_>, bool)> = vec![(self.children(select), false)];
        while let Some((top, in_disabled_group)) = stack.last_mut() {
            let in_disabled_group = *in_disabled_group;
            let Some(node) = top.next() else {
                stack.pop();
                continue;
            };
            let Some(rest) = remaining_steps.checked_sub(1) else {
                break;
            };
            remaining_steps = rest;
            if self.is_html_element_named(node, "option") {
                let disabled = in_disabled_group || self.attribute(node, "disabled").is_some();
                out.push((node, disabled));
            } else if self.is_html_element_named(node, "optgroup") {
                let disabled = in_disabled_group || self.attribute(node, "disabled").is_some();
                stack.push((self.children(node), disabled));
            } else if self.is_element(node) && !self.is_html_element_named(node, "select") {
                stack.push((self.children(node), in_disabled_group));
            }
        }
        out
    }

    /// `select` の表示行数（display size）。`size` が 0 より大きい整数ならその値、無ければ `multiple` で 4・それ以外で 1。
    fn select_display_size(&self, select: NodeId, multiple: bool) -> u64 {
        let parsed = self.attribute(select, "size").and_then(|v| {
            // HTML の非負整数の解析規則（先頭の ASCII 空白と `+` を許し、続く数字だけを読む）。
            let v = v.trim_start_matches(['\t', '\n', '\x0C', '\r', ' ']);
            let v = v.strip_prefix('+').unwrap_or(v);
            let digits = v.find(|c: char| !c.is_ascii_digit()).unwrap_or(v.len());
            // 数字だけなので失敗は空か桁あふれ。桁あふれは大きな正の数として飽和させる。
            match v.get(..digits)?.parse::<u64>() {
                Ok(n) => Some(n),
                Err(e) if *e.kind() == IntErrorKind::PosOverflow => Some(u64::MAX),
                Err(_) => None,
            }
        });
        match parsed {
            Some(n) if n > 0 => n,
            _ if multiple => 4,
            _ => 1,
        }
    }

    /// `option` の値: `value` 属性、無ければテキスト（`script` の中を除く子孫の Text を連結し、ASCII 空白を除いて畳む）。
    /// 歩数は `node_count` まで（[`Self::list_of_options`] と同じ）。
    fn option_value(&self, option: NodeId) -> String {
        if let Some(v) = self.attribute(option, "value") {
            return v.to_string();
        }
        let mut text = String::new();
        let mut remaining_steps = self.node_count();
        let mut stack = vec![self.children(option)];
        while let Some(top) = stack.last_mut() {
            let Some(node) = top.next() else {
                stack.pop();
                continue;
            };
            let Some(rest) = remaining_steps.checked_sub(1) else {
                break;
            };
            remaining_steps = rest;
            match self.node_data(node) {
                Some(NodeData::Text { contents }) => text.push_str(contents),
                Some(NodeData::Element { name, .. }) if &*name.local != "script" => {
                    stack.push(self.children(node));
                }
                _ => {}
            }
        }
        text.split(['\t', '\n', '\x0C', '\r', ' '])
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn is_html_element_named(&self, id: NodeId, name: &str) -> bool {
        self.namespace_url(id) == Some(HTML_NAMESPACE_URI)
            && self
                .local_name(id)
                .is_some_and(|n| html_local_name_eq(n, name))
    }
}

#[cfg(test)]
mod tests {
    use crate::parse::{ParseOptions, parse_document};
    use crate::query::query_selector_str;

    /// `html` の `#s` の選択中の option の `(value, disabled)` を返す。
    fn selected(html: &str) -> Vec<(String, bool)> {
        let parsed = parse_document(html, &ParseOptions::default()).expect("parse");
        let doc = &parsed.document;
        let select = query_selector_str(doc, doc.root(), "#s")
            .expect("selector")
            .expect("#s");
        doc.selected_options(select)
            .into_iter()
            .map(|o| (o.value, o.disabled))
            .collect()
    }

    fn values(html: &str) -> Vec<String> {
        selected(html).into_iter().map(|(v, _)| v).collect()
    }

    /// CORE-5 (4): `selected` 属性の option を選び、`value` が無ければ空白を畳んだテキストを値にする。
    #[test]
    fn core_5_selected_attribute_and_text_value() {
        assert_eq!(
            values(
                "<select id=s><option value=a>A</option><option selected>  東京\n  都 </option></select>"
            ),
            ["東京 都"]
        );
        assert_eq!(
            values(
                "<select id=s><option value=a>A</option><option value='' selected>B</option></select>"
            ),
            [""]
        );
    }

    /// CORE-5 (4): 単一選択で `selected` が複数なら最後の 1 件。
    #[test]
    fn core_5_single_select_keeps_last_selected() {
        assert_eq!(
            values(
                "<select id=s><option value=a selected>A<option value=b>B<option value=c selected>C</select>"
            ),
            ["c"]
        );
    }

    /// CORE-5 (4): 選択なしの単一選択は最初の disabled でない option。すべて disabled・option なしは空。
    #[test]
    fn core_5_single_select_defaults_to_first_enabled_option() {
        assert_eq!(
            values("<select id=s><option value=a>A<option value=b>B</select>"),
            ["a"]
        );
        assert_eq!(
            values(
                "<select id=s><option value=a disabled>A<optgroup disabled><option value=b>B</optgroup><option value=c>C</select>"
            ),
            ["c"]
        );
        assert!(values("<select id=s><option disabled>A</select>").is_empty());
        assert!(values("<select id=s></select>").is_empty());
    }

    /// CORE-5 (4): 表示行数が 2 以上の単一選択は既定の選択をしない（`size` の解析を含む）。
    #[test]
    fn core_5_display_size_above_one_has_no_default() {
        assert!(values("<select id=s size=3><option value=a>A</select>").is_empty());
        assert!(values("<select id=s size=' +2px'><option value=a>A</select>").is_empty());
        assert_eq!(
            values("<select id=s size=0><option value=a>A</select>"),
            ["a"]
        );
        assert_eq!(
            values("<select id=s size=x><option value=a>A</select>"),
            ["a"]
        );
    }

    /// CORE-5 (4): `u64` を超える `size` は大きな正の数として扱い、既定の選択をしない。
    #[test]
    fn core_5_display_size_overflow_saturates() {
        assert!(
            values("<select id=s size=99999999999999999999999><option value=a>A</select>")
                .is_empty()
        );
    }

    /// CORE-5 (4): `multiple` は `selected` 付きをすべて文書順で返し、既定の選択はしない。
    #[test]
    fn core_5_multiple_returns_all_selected() {
        assert_eq!(
            values(
                "<select id=s multiple><option value=a selected>A<optgroup label=g><option value=b>B<option value=c selected>C</optgroup></select>"
            ),
            ["a", "c"]
        );
        assert!(values("<select id=s multiple size=1><option value=a>A</select>").is_empty());
    }

    /// CORE-5 (4): `optgroup` 内の option を数え、disabled の optgroup 内の選択は `disabled` を立てる。
    #[test]
    fn core_5_optgroup_options_and_disabled_flag() {
        assert_eq!(
            selected(
                "<select id=s><optgroup label=g disabled><option value=a selected>A</optgroup></select>"
            ),
            [("a".to_string(), true)]
        );
        assert_eq!(
            selected(
                "<select id=s><optgroup label=g><option value=b selected disabled>B</optgroup></select>"
            ),
            [("b".to_string(), true)]
        );
    }

    /// CORE-5 (4): `selected_option_nodes` は `selected_options` と同じ `<option>` を返す。
    #[test]
    fn core_5_selected_option_nodes_match_selected_options() {
        let parsed = parse_document(
            "<select id=s multiple><option id=a selected>A<option>B<option id=c selected>C</select>",
            &ParseOptions::default(),
        )
        .expect("parse");
        let doc = &parsed.document;
        let find = |sel: &str| {
            query_selector_str(doc, doc.root(), sel)
                .expect("selector")
                .expect(sel)
        };
        let select = find("#s");
        let nodes: Vec<_> = doc
            .selected_options(select)
            .into_iter()
            .map(|o| o.node)
            .collect();
        assert_eq!(doc.selected_option_nodes(select), [find("#a"), find("#c")]);
        assert_eq!(doc.selected_option_nodes(select), nodes);
    }

    /// CORE-5 (4): 子が自身を指す壊れた arena でも、option の列挙と値の連結は `node_count` 歩で止まる。
    #[test]
    fn core_5_corrupted_cyclic_arena_walk_terminates() {
        let mut parsed = parse_document(
            "<select id=s><optgroup id=g><option id=o>A<b id=b>B</b></option></optgroup></select>",
            &ParseOptions::default(),
        )
        .expect("parse");
        let doc = &mut parsed.document;
        let find = |doc: &crate::dom::Document, sel: &str| {
            query_selector_str(doc, doc.root(), sel)
                .expect("selector")
                .expect(sel)
        };
        let (select, group, option, b) = (
            find(doc, "#s"),
            find(doc, "#g"),
            find(doc, "#o"),
            find(doc, "#b"),
        );
        doc.nodes[group.index()].children.push(group);
        doc.nodes[b.index()].children.push(b);

        let options = doc.selected_option_nodes(select);
        assert_eq!(options.first(), Some(&option));
        assert!(options.len() <= doc.node_count());
        let value = doc.option_value(option);
        assert!(value.starts_with("ABB"), "{value}");
        assert!(value.len() <= doc.node_count(), "{value}");
    }

    /// CORE-5 (4): `select` でない要素は空。
    #[test]
    fn core_5_non_select_is_empty() {
        assert!(values("<div id=s><option selected value=a>A</option></div>").is_empty());
    }
}
