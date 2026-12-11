//! 写しの撮影の検査（TASK-135・`CDP-8`・#1625。設計 `docs/design/cdp-screenshot-frozen-render.md`「検査（4 と 7）」）。
//!
//! 役割: [`crate::state::AppState::capture_frozen_screenshot`] が、本体の確定文書の写しを描画層へ送る前に検査し（流れ 4）、
//! 描画層が写しから作った DOM（[`FrozenDom`]）が本体の木 A と同じかを比べる（流れ 7）。どちらも断るときは
//! [`RenderError::NotCapturable`]（上限超えは [`RenderError::TooLarge`]）。
//!
//! - 伏せる対象の判定は操作モードの第 2 層と同じ `interactive::sensitivity` を使う（別の判定を作らない）
//! - 木 A はホストと同じく `noscript` の中身をテキストとして読む（`scripting_enabled = true`）。別に `false` でもパースして
//!   検査し、ホストが `noscript` の中身を要素として描いても見落とさない（T-4。その場合は 7 の比較でも断る）
//! - 7 で検査をやり直さず木 A との一致を求めるのは、ホストから見えない木（closed の shadow root）があるため
//! - 伏せる欄の値は検査の前に [`blank_copy`] で空にし、検査・比較・描画はすべて空にした後の写しで行う
//! - 伏せる欄のうち通すのは、値・選択の属性が無いことを木 A とホストとの照合で確かめられる `input` だけ（`RENDER-9`・#1964）。
//!   中身を照合が比べない `textarea`、選んだ項目が描かれうる `select`、判定できない欄は断る

use std::borrow::Cow;
use std::collections::HashMap;

use crate::dom::{Document, NodeId};
use crate::interactive::{
    MAX_INTERACTIVE_DEPTH, MAX_INTERACTIVE_ELEMENTS, MAX_INTERACTIVE_HTML_BYTES, Sensitivity,
    sensitivity,
};
use crate::parse::{ParseOptions, parse_document};
use crate::render::{FrozenDom, FrozenElement, RenderError};

/// 写しの中の伏せる欄の値を空にした HTML を返す（`RENDER-9`・`AISNAP-19`・`CDP-8`・TASK-134・MS-12・#1963）。
///
/// - 対象: 伏せる判定（スナップショットと同じ `sensitivity`）が `Plain` でない `input` の `value`・`checked` と `textarea` の中身
///   （`checked` は操作モードの第 2 層 `redact_values` と同じく外す。checkbox・radio の選択も描かない）
/// - 戻り値: 空にする値が無ければ `html` のまま、あれば木を直してシリアライズし直した HTML
/// - エラー: 上限超えは [`RenderError::TooLarge`]、直すと quirks mode が変われば [`RenderError::NotCapturable`]
/// - 前提: 写しではスクリプトが走らない。往復で現れる欄は空にしないため、撮影の経路は戻り値の方を検査して描く
pub fn blank_copy(html: &str) -> Result<BlankedCopy<'_>, RenderError> {
    if html.len() > MAX_INTERACTIVE_HTML_BYTES {
        return Err(RenderError::TooLarge);
    }
    let mut document = parse(html, true)?;
    let targets: Vec<NodeId> = document
        .descendants(document.root())
        .filter(|&id| match document.local_name(id) {
            Some(name @ ("input" | "textarea")) => {
                sensitivity(&document, id, name) != Sensitivity::Plain
                    && (has_blanked_attr(&document, id) || document.children(id).next().is_some())
            }
            _ => false,
        })
        .collect();
    if targets.is_empty() {
        return Ok(BlankedCopy {
            html: Cow::Borrowed(html),
        });
    }
    for id in targets {
        document
            .remove_attribute(id, "value")
            .and_then(|_| document.remove_attribute(id, "checked"))
            .and_then(|_| document.set_text_content(id, ""))
            .map_err(|_| RenderError::NotCapturable)?;
    }
    let blanked = document
        .serialize_html()
        .map_err(|_| RenderError::TooLarge)?
        .into_html();
    if parse(&blanked, true)?.quirks_mode() != document.quirks_mode() {
        return Err(RenderError::NotCapturable);
    }
    Ok(BlankedCopy {
        html: Cow::Owned(blanked),
    })
}

/// [`blank_copy`] の結果（`RENDER-9`・`AISNAP-19`・`CDP-8`・TASK-134・MS-12・#1963。REPAIR-4 で拡張できる形）。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BlankedCopy<'a> {
    /// 伏せる欄の値を空にした後の HTML。空にする値が無ければ入力を借りたまま。
    pub html: Cow<'a, str>,
}

impl BlankedCopy<'_> {
    /// HTML を借用で返す。
    pub fn as_str(&self) -> &str {
        &self.html
    }

    /// HTML を取り出す。
    pub fn into_html(self) -> String {
        self.html.into_owned()
    }
}

/// [`blank_copy`] が伏せる `input` から外す属性。
const BLANKED_ATTRS: [&str; 2] = ["value", "checked"];

fn has_blanked_attr(document: &Document, id: NodeId) -> bool {
    BLANKED_ATTRS
        .iter()
        .any(|a| document.attribute(id, a).is_some())
}

/// 測る口が、値を空にする前の木の要素を木 A と突き合わせる形（`CDP-8`・`RENDER-9`・`AISNAP-19`・TASK-134・MS-12・#1964）。
///
/// [`frozen_element`] から、伏せる `input` の [`blank_copy`] が外す属性を除く。木 A は空にした後の写しから作るため、
/// 除かないと値の入ったログイン画面で要素の矩形が取れない。照合は属性を比べるだけで、値はどこにも返さない。
pub(crate) fn blanked_element(document: &Document, id: NodeId) -> FrozenElement {
    let mut element = frozen_element(document, id);
    if document.local_name(id) == Some("input")
        && sensitivity(document, id, "input") != Sensitivity::Plain
    {
        element
            .attrs
            .retain(|(name, _)| !BLANKED_ATTRS.contains(&name.as_str()));
    }
    element
}

/// 写しを検査し、木 A の要素の並びを返す（流れ 4）。断る文書なら描画層へ何も送らせない。
pub(crate) fn inspect_copy(html: &str) -> Result<Vec<FrozenElement>, RenderError> {
    if html.len() > MAX_INTERACTIVE_HTML_BYTES {
        return Err(RenderError::TooLarge);
    }
    let tree_a = parse(html, true)?;
    let elements = check_document(&tree_a)?;
    check_document(&parse(html, false)?)?;
    Ok(elements
        .into_iter()
        .map(|id| frozen_element(&tree_a, id))
        .collect())
}

/// 描画層が作った DOM が木 A と同じで、別の文書・shadow root が無いかを確かめる（流れ 7）。
pub(crate) fn compare(tree_a: &[FrozenElement], dom: &FrozenDom) -> Result<(), RenderError> {
    if dom.frames != 0 || dom.shadow_roots != 0 || dom.elements != tree_a {
        return Err(RenderError::NotCapturable);
    }
    Ok(())
}

/// 写しの検査（流れ 4）と、描画層が作った DOM と木 A の比較（流れ 7）を続けて行う（TASK-135・`CDP-8`）。
///
/// [`crate::state::AppState::capture_frozen_screenshot`] は 4 を描画層へ送る前に、7 を描画層の `check` の中で分けて呼ぶ。
/// 本関数は同じ 2 つを 1 回で呼ぶ入口で、render の実ホストの結合試験（`tests/real_host.rs`）が、木 A の形と実 Servo の
/// `inspect_dom` の形（属性の修飾名など）のずれを CI で見つけるために使う。ずれるとどの撮影も
/// [`RenderError::NotCapturable`] になる（漏れる向きではない）。
pub fn check_copy(html: &str, dom: &FrozenDom) -> Result<(), RenderError> {
    compare(&inspect_copy(html)?, dom)
}

fn parse(html: &str, scripting_enabled: bool) -> Result<Document, RenderError> {
    let options = ParseOptions::default().with_scripting_enabled(scripting_enabled);
    // 回復するパースが失敗するのはノード数などの上限に当たったときだけ。
    parse_document(html, &options)
        .map(|p| p.document)
        .map_err(|_| RenderError::TooLarge)
}

/// 主フレームの要素（`template` の中身を除く前順）を上限の中で集め、断る要素が無いかを見る。
fn check_document(document: &Document) -> Result<Vec<NodeId>, RenderError> {
    let mut elements = Vec::new();
    let mut depth: HashMap<NodeId, usize> = HashMap::new();
    for id in document.descendants(document.root()) {
        let Some(name) = document.local_name(id) else {
            continue;
        };
        if elements.len() >= MAX_INTERACTIVE_ELEMENTS {
            return Err(RenderError::TooLarge);
        }
        let d = document
            .parent(id)
            .and_then(|p| depth.get(&p).copied())
            .unwrap_or(0)
            .saturating_add(1);
        if d > MAX_INTERACTIVE_DEPTH {
            return Err(RenderError::TooLarge);
        }
        depth.insert(id, d);
        // 名前空間は問わない（SVG・MathML の中の同じ名前も断る側に倒す）。
        let refused = match name {
            // 伏せる `input` は、空にしたこと（値・選択の属性が無い）を木 A に残し、7 でホストの属性と比べる。
            "input" => match sensitivity(document, id, name) {
                Sensitivity::Plain => false,
                Sensitivity::Sensitive => has_blanked_attr(document, id),
                Sensitivity::Unknown => true,
            },
            "textarea" | "select" => sensitivity(document, id, name) != Sensitivity::Plain,
            "iframe" | "frame" | "object" | "embed" => true,
            // 宣言的な shadow root（値は問わない。closed はホストから数えられない）。
            "template" => document.attribute(id, "shadowrootmode").is_some(),
            _ => false,
        };
        if refused {
            return Err(RenderError::NotCapturable);
        }
        elements.push(id);
    }
    Ok(elements)
}

/// ホストの `inspect_dom` と同じ形（名前空間 URI・localName・属性の修飾名と値）にする。
pub(crate) fn frozen_element(document: &Document, id: NodeId) -> FrozenElement {
    let namespace = document
        .namespace_url(id)
        .filter(|ns| !ns.is_empty())
        .map(str::to_owned);
    let attrs = document
        .attributes(id)
        .iter()
        .map(|a| {
            let local = &*a.name.local;
            let name = match a.name.prefix.as_deref() {
                Some(p) => format!("{p}:{local}"),
                None => local.to_owned(),
            };
            (name, a.value.clone())
        })
        .collect();
    FrozenElement::new(
        namespace,
        document.local_name(id).unwrap_or_default(),
        attrs,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const HTML_NS: &str = "http://www.w3.org/1999/xhtml";

    /// 断った理由（`RenderError` は `PartialEq` を持たないため `Debug` の名前で比べる）。
    fn refused(html: &str) -> Option<String> {
        inspect_copy(html).err().map(|e| format!("{e:?}"))
    }

    const NC: Option<&str> = Some("NotCapturable");
    const BIG: Option<&str> = Some("TooLarge");

    /// `CDP-8`・`RENDER-9`・S-5・#1964: 伏せる `input` は値・選択の属性が無ければ通し、残っていれば断る。伏せる `textarea`・`select`・
    /// 判定できない長さ・別の文書・`shadowrootmode`・`noscript` の中の値の残る欄・上限超えは断る。`display: none` は問わない。
    #[test]
    fn cdp8_inspect_copy_truth_table() {
        let long = format!(r#"<input autocomplete="{}">"#, "x ".repeat(1024));
        let deep = "<div>".repeat(MAX_INTERACTIVE_DEPTH + 1);
        let many = "<i></i>".repeat(MAX_INTERACTIVE_ELEMENTS);
        let cases: Vec<(&str, Option<&str>)> = vec![
            ("<p>a</p><input name=q>", None),
            ("<input type=PASSWORD>", None),
            (r#"<input autocomplete="username current-password">"#, None),
            ("<input type=PASSWORD value=s>", NC),
            (r#"<input type=password value="">"#, NC),
            (
                r#"<input style="display:none" type="password" value=s>"#,
                NC,
            ),
            (r#"<input autocomplete="new-password" value=s>"#, NC),
            (r#"<input autocomplete="one-time-code" value=s>"#, NC),
            (
                r#"<input type=checkbox autocomplete="cc-type" checked>"#,
                NC,
            ),
            (r#"<textarea autocomplete="cc-number"></textarea>"#, NC),
            (r#"<select autocomplete="cc-exp"></select>"#, NC),
            (&long, NC),
            ("<iframe></iframe>", NC),
            ("<frameset><frame></frameset>", NC),
            ("<object></object>", NC),
            ("<embed>", NC),
            ("<svg><iframe></iframe></svg>", NC),
            (
                "<svg><foreignObject><input type=password value=s></foreignObject></svg>",
                NC,
            ),
            ("<svg><input type=password value=s></svg>", NC),
            (
                "<head><noscript><input type=password value=s></noscript></head>",
                NC,
            ),
            (
                r#"<div><template shadowrootmode="closed"><p>x</p></template></div>"#,
                NC,
            ),
            (r#"<template shadowrootmode="bogus"></template>"#, NC),
            ("<template><input type=password value=s></template>", None),
            ("<noscript><input type=password value=s></noscript>", NC),
            ("<noscript><input type=password></noscript>", None),
            ("<noscript><iframe></iframe></noscript>", NC),
            (&deep, BIG),
            (&many, BIG),
        ];
        for (html, want) in cases {
            assert_eq!(
                refused(html).as_deref(),
                want,
                "{}",
                &html[..html.len().min(80)]
            );
        }
        let big = "a".repeat(MAX_INTERACTIVE_HTML_BYTES + 1);
        assert_eq!(refused(&big).as_deref(), BIG);
    }

    /// `CDP-8`・S-5: 木 A は `noscript` の中身をテキストとして読み、名前空間・修飾名つきの属性をホストと同じ形にする。
    #[test]
    fn cdp8_tree_a_matches_host_shape() {
        let tree = inspect_copy(
            r##"<p id=a class="b">x</p><noscript><b>y</b></noscript><svg xmlns:xlink="http://www.w3.org/1999/xlink"><use xlink:href="#c"/></svg>"##,
        )
        .unwrap();
        let names: Vec<&str> = tree.iter().map(|e| e.local_name.as_str()).collect();
        assert_eq!(
            names,
            ["html", "head", "body", "p", "noscript", "svg", "use"]
        );
        assert_eq!(tree[3].namespace.as_deref(), Some(HTML_NS));
        assert_eq!(
            tree[3].attrs,
            [("id".into(), "a".into()), ("class".into(), "b".into())]
        );
        assert_eq!(
            tree[5].namespace.as_deref(),
            Some("http://www.w3.org/2000/svg")
        );
        assert_eq!(
            tree[5].attrs,
            [("xmlns:xlink".into(), "http://www.w3.org/1999/xlink".into())]
        );
        assert_eq!(tree[6].attrs, [("xlink:href".into(), "#c".into())]);
    }

    /// `CDP-8`・S-5: 木 A との比較。一致だけを通し、要素の欠け・属性の違い・名前空間の違い・別の文書・shadow root を断る。
    #[test]
    fn cdp8_compare_requires_identical_tree() {
        let tree = inspect_copy("<p id=a>x</p>").unwrap();
        let ok = FrozenDom::new(tree.clone(), 0, 0);
        assert!(compare(&tree, &ok).is_ok());

        let mut missing = tree.clone();
        missing.pop();
        let mut attr = tree.clone();
        attr[3].attrs[0].1 = "b".into();
        let mut ns = tree.clone();
        ns[3].namespace = None;
        let mut extra = tree.clone();
        extra.push(FrozenElement::new(
            Some(HTML_NS.into()),
            "input",
            vec![("type".into(), "password".into())],
        ));
        for dom in [
            FrozenDom::new(missing, 0, 0),
            FrozenDom::new(attr, 0, 0),
            FrozenDom::new(ns, 0, 0),
            FrozenDom::new(extra, 0, 0),
            FrozenDom::new(tree.clone(), 1, 0),
            FrozenDom::new(tree.clone(), 0, 1),
        ] {
            assert!(
                matches!(compare(&tree, &dom), Err(RenderError::NotCapturable)),
                "{dom:?}"
            );
        }
    }

    /// `RENDER-9`・`AISNAP-19`・`CDP-8`・TASK-134・#1963: 伏せる欄（判定できない欄を含む）の `value` と `textarea` の中身だけを
    /// 空にし、ほかの欄・文書はそのまま。空にする値が無ければ同じ文字列を返す。
    #[test]
    fn render9_blank_copy_empties_sensitive_values() {
        let long = "x ".repeat(1024);
        let html = format!(
            r#"<!DOCTYPE html><input type=password value=S1><input autocomplete="one-time-code" value="S2"><textarea autocomplete="cc-number">S3</textarea><input autocomplete="{long}" value=S4><textarea autocomplete="new-password">
S5</textarea><input type=radio autocomplete=cc-type checked><input name=q value=keep><textarea>keep2</textarea><script>document.querySelector('input').value='S6'</script>"#
        );
        let blanked = blank_copy(&html).unwrap().into_html();
        for secret in ["S1", "S2", "S3", "S4", "S5"] {
            assert!(!blanked.contains(secret), "{secret}: {blanked}");
        }
        for kept in [
            "value=\"keep\"",
            ">keep2</textarea>",
            "value='S6'",
            "<!DOCTYPE html>",
        ] {
            assert!(blanked.contains(kept), "{kept}: {blanked}");
        }
        assert!(blanked.contains("<input type=\"password\">"), "{blanked}");
        assert!(
            blanked.contains("<input type=\"radio\" autocomplete=\"cc-type\">"),
            "{blanked}"
        );
        // 空にした写しをもう一度通しても変わらない（値の残りが無い）。
        assert!(matches!(
            blank_copy(&blanked).unwrap().html,
            Cow::Borrowed(_)
        ));

        for plain in [
            "<p>a</p><input name=q value=v><textarea>t</textarea>",
            "<input type=password><textarea autocomplete=cc-number></textarea>",
            "<template><input type=password value=s></template>",
        ] {
            assert!(
                matches!(blank_copy(plain).unwrap().html, Cow::Borrowed(s) if s == plain),
                "{plain}"
            );
        }
    }

    /// `RENDER-9`・#1963: 直すと quirks mode が変わる写し（識別子つきの古い DOCTYPE）は断り、変わらない写しは空にする。
    /// 上限を超える写しは読まずに断る。
    #[test]
    fn render9_blank_copy_refuses_changed_quirks_mode() {
        let legacy = r#"<!DOCTYPE HTML PUBLIC "-//W3C//DTD HTML 4.01 Transitional//EN"><input type=password value=s>"#;
        assert!(matches!(
            blank_copy(legacy),
            Err(RenderError::NotCapturable)
        ));
        let quirks = blank_copy("<input type=password value=s>").unwrap();
        assert_eq!(
            quirks.as_str(),
            "<html><head></head><body><input type=\"password\"></body></html>"
        );
        let big = "a".repeat(MAX_INTERACTIVE_HTML_BYTES + 1);
        assert!(matches!(blank_copy(&big), Err(RenderError::TooLarge)));
    }

    /// `CDP-8`・`RENDER-9`・#1964: 値を空にする前の木を [`blanked_element`] で読むと、空にした後の木 A と同じ並びになる
    /// （測る口が値の入ったログイン画面の要素を突き合わせられる）。ふつうの欄の値は比べたまま。
    #[test]
    fn render9_blanked_element_matches_tree_a() {
        let login = "<form><input name=user value=alice><input type=password value=secret>\
            <input type=checkbox autocomplete=cc-type checked></form>";
        let blanked = blank_copy(login).unwrap();
        let tree_a = inspect_copy(blanked.as_str()).unwrap();
        let original = parse(login, true).unwrap();
        let read: Vec<FrozenElement> = original
            .descendants(original.root())
            .filter(|&id| original.local_name(id).is_some())
            .map(|id| blanked_element(&original, id))
            .collect();
        assert_eq!(read, tree_a);
        let attrs = |e: &FrozenElement| e.attrs.clone();
        assert_eq!(
            attrs(&tree_a[4]),
            [
                ("name".into(), "user".into()),
                ("value".into(), "alice".into())
            ]
        );
        assert_eq!(attrs(&tree_a[5]), [("type".into(), "password".into())]);
        assert_eq!(
            attrs(&tree_a[6]),
            [
                ("type".into(), "checkbox".into()),
                ("autocomplete".into(), "cc-type".into())
            ]
        );
    }
}
