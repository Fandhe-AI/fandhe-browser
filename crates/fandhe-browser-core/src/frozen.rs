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

use std::collections::HashMap;

use crate::dom::{Document, NodeId};
use crate::interactive::{
    MAX_INTERACTIVE_DEPTH, MAX_INTERACTIVE_ELEMENTS, MAX_INTERACTIVE_HTML_BYTES, Sensitivity,
    sensitivity,
};
use crate::parse::{ParseOptions, parse_document};
use crate::render::{FrozenDom, FrozenElement, RenderError};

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
            "input" | "textarea" | "select" => {
                sensitivity(document, id, name) != Sensitivity::Plain
            }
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

    /// `CDP-8`・S-5: 伏せる対象の各型・判定できない長さ・別の文書・`shadowrootmode`・`noscript` の中の欄・上限超えを断る。
    /// 値の有無・`display: none` は問わない。
    #[test]
    fn cdp8_inspect_copy_truth_table() {
        let long = format!(r#"<input autocomplete="{}">"#, "x ".repeat(1024));
        let deep = "<div>".repeat(MAX_INTERACTIVE_DEPTH + 1);
        let many = "<i></i>".repeat(MAX_INTERACTIVE_ELEMENTS);
        let cases: Vec<(&str, Option<&str>)> = vec![
            ("<p>a</p><input name=q>", None),
            ("<input type=PASSWORD>", NC),
            (r#"<input style="display:none" type="password">"#, NC),
            (r#"<input autocomplete="username current-password">"#, NC),
            (r#"<input autocomplete="new-password">"#, NC),
            (r#"<input autocomplete="one-time-code">"#, NC),
            (r#"<textarea autocomplete="cc-number"></textarea>"#, NC),
            (r#"<select autocomplete="cc-exp"></select>"#, NC),
            (&long, NC),
            ("<iframe></iframe>", NC),
            ("<frameset><frame></frameset>", NC),
            ("<object></object>", NC),
            ("<embed>", NC),
            ("<svg><iframe></iframe></svg>", NC),
            (
                "<svg><foreignObject><input type=password></foreignObject></svg>",
                NC,
            ),
            ("<svg><input type=password></svg>", NC),
            (
                "<head><noscript><input type=password></noscript></head>",
                NC,
            ),
            (
                r#"<div><template shadowrootmode="closed"><p>x</p></template></div>"#,
                NC,
            ),
            (r#"<template shadowrootmode="bogus"></template>"#, NC),
            ("<template><input type=password></template>", None),
            ("<noscript><input type=password></noscript>", NC),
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
}
