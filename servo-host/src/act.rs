//! 操作モードの `act`・`wait` で評価する固定のスクリプトと、結果の解釈（TASK-126・`RENDER-10`・`AISNAP-18`。
//! 設計 `docs/design/servo-host-design.md` §14.4・§14.5）。
//!
//! 役割: `page` の `ServoHandler` が、要素の照合・`select` の選択肢の引き当て・待機の条件を
//! `evaluate_javascript` で調べ、`select` の選択肢を設定するためのスクリプトを作る。値（要素 ID・照合値・`values`・セレクタ・テキスト）は
//! `serde_json` で JSON のリテラルにしてから固定の関数式へ渡し、連結しない（確定条件 8）。スクリプトはページの
//! グローバルへ書き込まない。ページは prototype や `window.webdriverElement` を書き換えられるため、結果は自己申告
//! として扱う（照合・フォーカスの確認は、操作してよいかの判定にだけ使う。設計 §14.4）。
//!
//! 入力文字・キーはスクリプトに入れない（入力イベントで渡す。`page` 側）。

use serde_json::{Value, json};
use servo::{JSValue, Key};

use crate::server::{ActExpect, WaitCondition};

/// 照合の結果（[`expect_script`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExpectOutcome {
    /// 照合値が一致し、`disabled` でない。
    Ok,
    /// 要素が消えた、または照合値が違う（`stale`）。
    Stale,
    /// `disabled`（`not_actionable`）。
    Disabled,
}

/// 番号の要素を `window.webdriverElement(id)` で引き直し、照合値と `disabled` を調べるスクリプト。
pub(crate) fn expect_script(element_id: &str, expect: &ActExpect) -> String {
    let e = json!({
        "tag": expect.tag,
        "id": expect.id,
        "name": expect.name,
        "type": expect.r#type,
    });
    format!(
        "(function(id,e){{var el=(typeof window.webdriverElement==='function')?window.webdriverElement(id):null;\
if(!el||!el.isConnected)return 'stale';\
if(el.localName!==e.tag)return 'stale';\
var ks=['id','name','type'];for(var i=0;i<ks.length;i++){{var k=ks[i];if(e[k]!==null&&el.getAttribute(k)!==e[k])return 'stale';}}\
if(el.matches&&el.matches(':disabled'))return 'disabled';\
return 'ok';}})({},{})",
        Value::from(element_id),
        e
    )
}

/// [`expect_script`] の結果を解釈する。想定外の値は `Stale`（推測で操作しない）。
pub(crate) fn parse_expect(v: &JSValue) -> ExpectOutcome {
    match v {
        JSValue::String(s) if s == "ok" => ExpectOutcome::Ok,
        JSValue::String(s) if s == "disabled" => ExpectOutcome::Disabled,
        _ => ExpectOutcome::Stale,
    }
}

/// `select` の選択肢を `values` にするスクリプト。結果は `ok`・`stale`（要素が無い）・`not_select`（`select` でない）・
/// `missing`（一致する選択肢が無い）・`disabled`（選ぶ選択肢が `:disabled`）・`multi`（単一選択に 2 つ以上）。
///
/// Servo 0.7.0 の WebDriver の `ElementClick` は、単一選択の `select` の `option` を押しても選択を変えない
/// （`servo-script` の `handle_element_click` の Step 8.6.3 は `multiple` のときだけ切り替える）。そこで選択肢は
/// スクリプトで設定し、`input`・`change` を出す。このイベントはスクリプトが作るため `isTrusted` は `false`
/// （既知の制約。設計 §14.4）。複数選択では `values` に含まれる選択肢だけを選んだ状態にする。
pub(crate) fn select_script(select_id: &str, values: &[String]) -> String {
    format!(
        "(function(id,vs){{var el=(typeof window.webdriverElement==='function')?window.webdriverElement(id):null;\
if(!el)return 'stale';if(el.localName!=='select')return 'not_select';\
if(!el.multiple&&vs.length!==1)return 'multi';\
var o=el.options,has=function(v){{for(var i=0;i<o.length;i++){{if(o[i].value===v)return true;}}return false;}};\
for(var j=0;j<vs.length;j++){{if(!has(vs[j]))return 'missing';}}\
for(var d=0;d<o.length;d++){{if(vs.indexOf(o[d].value)>=0&&o[d].matches(':disabled'))return 'disabled';}}\
if(el.multiple){{for(var k=0;k<o.length;k++){{o[k].selected=vs.indexOf(o[k].value)>=0;}}}}\
else{{for(var m=0;m<o.length;m++){{if(o[m].value===vs[0]){{o[m].selected=true;break;}}}}}}\
el.dispatchEvent(new Event('input',{{bubbles:true}}));el.dispatchEvent(new Event('change',{{bubbles:true}}));\
return 'ok';}})({},{})",
        Value::from(select_id),
        Value::from(values.to_vec())
    )
}

/// 文書に伏せる対象の入力欄があれば `'refused'` を返す JS の文（`AISNAP-18`・TASK-130 の指摘 S-8・MS-11）。
/// `load_complete` 以外の条件を評価するたびに先に走らせる（待機中に欄が増えた・変わった場合も断る）。判定は core の
/// 第 2 層（`fandhe_browser_core::interactive` の伏せる対象）にそろえる: 名前空間によらず `type` 属性で見る（長さが
/// `password` と同じ 8 のときだけ小文字にして比べる。長い値を変換しない）。
/// `autocomplete` は UTF-8 で 1024 バイトを超えれば判定できないとして断る（UTF-16 で 1024 を超える値は展開せずに断り、
/// UTF-8 にできない値も断る）。区切りは JS の `\s` に U+0085 を足したもの。走査は全件の一覧を作らずにノードを 1 つずつ
/// たどり、たどったノード（種類を問わない。コメント等も数える）が 1,000,000（要素の上限の 5 倍）を超えるか、要素が core の
/// `MAX_INTERACTIVE_ELEMENTS`（200,000）を超えたら判定できないとして断る（待機中に増えたノードにも上限を効かせる）。判定は独立した関数の中で行い、条件の引数の束縛に触れない。ページと同じ JS の環境で動くため、
/// ページが DOM の API を差し替えると見落としうる（既知の制約。本体は直前の取り直しの写しで先に判定する）。
const REFUSE_IF_REDACTED: &str = "if((function(){var w=document.createTreeWalker(document,4294967295),c=0,m=0;while(w.nextNode()){if(++c>1000000)return true;var e=w.currentNode;if(e.nodeType!==1)continue;if(++m>200000)return true;var l=e.localName;if(l!=='input'&&l!=='textarea'&&l!=='select')continue;var y=e.getAttribute('type');if(l==='input'&&typeof y==='string'&&y.length===8&&y.toLowerCase()==='password')return true;var a=String(e.getAttribute('autocomplete')||'');if(a.length>1024)return true;var n;try{n=unescape(encodeURIComponent(a)).length;}catch(x){return true;}if(n>1024)return true;var t=a.toLowerCase().split(/[\\s\\u0085]+/);for(var j=0;j<t.length;j++){var k=t[j];if(k==='current-password'||k==='new-password'||k==='one-time-code'||k.indexOf('cc-')===0)return true;}}return false;})())return 'refused';";

/// `body` の文字列が大きすぎれば `'refused'` を返す JS の文（`text_present` の前に走らせる。資源の上限）。`innerText` で
/// 本文全体を文字列にする前に、テキストノードの長さ（UTF-16 のコード単位。複製しない）を 524,288（512 Ki）まで
/// 足し、超えたら判定できないとして断る。たどるノード（種類を問わない）の数も 1,000,000 までにする。変数 `b` は
/// `document.body`。表示されない `script`・`style`・`noscript`（計算した `display` が `none`）の中の文字は
/// `innerText` に入らないため数えない（埋め込みの JSON・スクリプトが大きいだけの文書を断らない）。ただし `body` 自体が
/// 描画されていない（矩形が無い）ときは `innerText` が `textContent` と同じになるため、すべての文字を数える。
///
/// 上限は `innerText` を作る文字列の大きさから決める（core の `MAX_INTERACTIVE_HTML_BYTES`〔8 MiB〕のバイト数に
/// 収める）。`innerText` は表示上の変換で元より長くなりうる: `text-transform` の大文字化は 1 コード単位を最大 3
/// コード単位に展開し（Unicode の SpecialCasing）、ブロックの区切りの改行・セルの区切りは要素 1 つにつき最大 2
/// （要素は [`REFUSE_IF_REDACTED`] が 200,000 までに抑える）。よって `innerText` は最大 3 × 524,288 + 400,000
/// = 1,972,864 コード単位（数えない `script` 等は `innerText` に入らない）。UTF-16 では 2 倍の 3,945,728 バイト、UTF-8（Servo の内部の文字列。1 コード単位あたり
/// 最大 3 バイト）では 5,918,592 バイトで、どちらも 8 MiB（8,388,608 バイト）に収まる。
const REFUSE_IF_TEXT_TOO_LARGE: &str = "if((function(){var r=b.getClientRects().length>0,w=document.createTreeWalker(b,4294967295),c=0,n=0;while(w.nextNode()){if(++c>1000000)return true;var t=w.currentNode;if(t.nodeType!==3&&t.nodeType!==4)continue;var p=t.parentNode;if(r&&p&&p.nodeType===1){var q=p.localName;if((q==='script'||q==='style'||q==='noscript')&&getComputedStyle(p).display==='none')continue;}n+=t.length;if(n>524288)return true;}return false;})())return 'refused';";

/// 待機の条件を 1 回調べるスクリプト（真偽値を返す。`load_complete` は `page` が読み込みの状態で判定する）。
/// `text_present` は `body` の `innerText` だけを見る（フォームの値を含めない。S-8）。伏せる対象の欄がある文書では、
/// どちらも評価せずに断る。`body` の文字列が上限を超える文書の `text_present` も断る（[`REFUSE_IF_TEXT_TOO_LARGE`]）。
pub(crate) fn condition_script(c: &WaitCondition) -> Option<String> {
    Some(match c {
        WaitCondition::SelectorPresent(s) => format!(
            "(function(s){{try{{{REFUSE_IF_REDACTED}return document.querySelector(s)!==null;}}catch(e){{return 'invalid';}}}})({})",
            Value::from(s.as_str())
        ),
        WaitCondition::SelectorAbsent(s) => format!(
            "(function(s){{try{{{REFUSE_IF_REDACTED}return document.querySelector(s)===null;}}catch(e){{return 'invalid';}}}})({})",
            Value::from(s.as_str())
        ),
        WaitCondition::TextPresent(t) => format!(
            "(function(t){{{REFUSE_IF_REDACTED}var b=document.body;if(!b)return false;{REFUSE_IF_TEXT_TOO_LARGE}return String(b.innerText||'').indexOf(t)>=0;}})({})",
            Value::from(t.as_str())
        ),
        WaitCondition::LoadComplete => return None,
    })
}

/// 条件スクリプトの結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConditionOutcome {
    Met,
    NotYet,
    /// セレクタの構文が不正（`invalid_params`）。
    Invalid,
    /// 伏せる対象の入力欄がある文書（`unsupported`。S-8）。
    Refused,
}

pub(crate) fn parse_condition(v: &JSValue) -> ConditionOutcome {
    match v {
        JSValue::Boolean(true) => ConditionOutcome::Met,
        JSValue::String(s) if s == "invalid" => ConditionOutcome::Invalid,
        JSValue::String(s) if s == "refused" => ConditionOutcome::Refused,
        _ => ConditionOutcome::NotYet,
    }
}

/// `press` で受け付ける名前つきのキー（スキーマの「固定の一覧」。編集・移動・確定に使うものだけ）。
const NAMED_KEYS: &[&str] = &[
    "Enter",
    "Tab",
    "Escape",
    "Backspace",
    "Delete",
    "ArrowUp",
    "ArrowDown",
    "ArrowLeft",
    "ArrowRight",
    "Home",
    "End",
    "PageUp",
    "PageDown",
];

/// `press` の `key` を解釈する。[`NAMED_KEYS`] の名前か 1 文字。それ以外は `None`（`invalid_params`）。
pub(crate) fn parse_key(key: &str) -> Option<Key> {
    if NAMED_KEYS.contains(&key) {
        return key.parse().ok();
    }
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if !c.is_control() => Some(Key::Character(c.to_string())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expect(tag: &str) -> ActExpect {
        ActExpect {
            tag: tag.to_owned(),
            id: None,
            name: Some("q\"');alert(1)//".to_owned()),
            r#type: None,
        }
    }

    /// `RENDER-10`・確定条件 8: 値は JSON のリテラルとして渡し、スクリプトに生で連結しない。
    #[test]
    fn scripts_embed_values_as_json_literals() {
        let s = expect_script("id\"'</script>", &expect("input"));
        assert!(s.contains(r#""id\"'</script>""#), "{s}");
        assert!(s.contains(r#""name":"q\"');alert(1)//""#), "{s}");
        let o = select_script("x", &["v\"".to_owned()]);
        assert!(o.ends_with(r#"("x",["v\""])"#), "{o}");
        let c = condition_script(&WaitCondition::SelectorPresent("a\"b".into())).unwrap();
        assert!(c.ends_with(r#"("a\"b")"#), "{c}");
        assert!(condition_script(&WaitCondition::LoadComplete).is_none());
    }

    /// `RENDER-10`: 想定外の結果は推測で操作しない側（`stale`・未成立）に倒す。
    #[test]
    fn results_are_parsed_fail_closed() {
        assert_eq!(
            parse_expect(&JSValue::String("ok".into())),
            ExpectOutcome::Ok
        );
        assert_eq!(
            parse_expect(&JSValue::String("disabled".into())),
            ExpectOutcome::Disabled
        );
        assert_eq!(parse_expect(&JSValue::Boolean(true)), ExpectOutcome::Stale);
        assert_eq!(
            parse_condition(&JSValue::Boolean(true)),
            ConditionOutcome::Met
        );
        assert_eq!(
            parse_condition(&JSValue::Boolean(false)),
            ConditionOutcome::NotYet
        );
        assert_eq!(
            parse_condition(&JSValue::String("refused".into())),
            ConditionOutcome::Refused
        );
        assert_eq!(
            parse_condition(&JSValue::String("invalid".into())),
            ConditionOutcome::Invalid
        );
    }

    /// `RENDER-10`: `press` は固定の一覧のキー名か 1 文字だけを受け付ける。
    #[test]
    fn keys_are_named_or_single_characters() {
        assert_eq!(parse_key("Enter"), Some(Key::Named(servo::NamedKey::Enter)));
        assert_eq!(parse_key("a"), Some(Key::Character("a".into())));
        assert_eq!(parse_key("あ"), Some(Key::Character("あ".into())));
        assert_eq!(parse_key("ab"), None);
        assert_eq!(parse_key("Unidentified"), None);
        assert_eq!(parse_key("F1"), None);
        assert_eq!(parse_key("\u{7}"), None);
        assert_eq!(parse_key("Tab"), Some(Key::Named(servo::NamedKey::Tab)));
        assert_eq!(parse_key("NotAKey"), None);
    }
}
