//! 操作モードの確定結果の部品（TASK-124・`AISNAP-20`・`AISNAP-21`。設計 `docs/design/servo-host-design.md` §14）。
//!
//! 役割: Servo ホストの DOM の取得結果（[`HostDomSnapshot`]。render crate の `HostRenderer` が作る）から、
//! 本体が保存する確定結果（[`InteractiveDocument`]）を組み立てる。番号（`data-fandhe-n`）の検査と外し、
//! 「本体の文書順の要素 → ホストの番号」の対応表、要素数・深さ・長さの上限をここで扱う（§14.3・確定条件 1・4）。
//!
//! - HTML はスクリプトが有効な扱いでパースする（ホストと同じく `noscript` の中身を生のテキストにする。§14.3）。
//!   ここでパースした [`Document`] をそのまま保持し、対応表はその [`NodeId`] に結びつける。再パースすると
//!   要素の並びが変わりうるため、利用側（ai・cdp）は保持した文書を使う
//! - 番号は先頭 0 なしの十進で、0 以上 `element_count` 未満・重複なし。違反は同期失敗（[`SyncError`]）。
//!   番号の無い要素（パーサーが補った要素）は対応表に載らず、操作の対象にならない
//! - スクリプトは実行しない。パースと直列化だけを行い、遷移・`meta refresh` を起こす経路は無い（試作 (12)）
//! - 伏せる値の第 2 層（ホストが伏せずに返した値を本体でも消す。`AISNAP-20`・TASK-125）を保存の前に行う
//!   （2026-11-19 のオーナー判断で core の 1 か所に置く）。保存する文書と HTML の両方から消すため、要約（ai）・
//!   CDP の `DOM.*`・要素の指定はどれも消した後の写しを見る。条件はホストの第 1 層（`servo-host/src/dom.rs`）と
//!   同じ: `input` の `type=password`、`autocomplete` のトークンが `current-password`・`new-password`・
//!   `one-time-code`・`cc-*` の `input`・`textarea`・`select`。伏せる対象を特定できない（`autocomplete` が
//!   [`MAX_AUTOCOMPLETE_BYTES`] を超える）ときは、すべての `input`・`textarea`・`select` の値を消す
//! - `sensitive` の操作があった世代（[`RedactAll`]）も値を全部消すが、伏せる対象でない欄の 3 つだけは残す
//!   （2026-11-30 の利用者の判断。`AISNAP-17`・#1631）: `type` が `submit`・`button`・`reset` の `input` の
//!   `value`（表示名）、`checkbox`・`radio` の `checked`、`select` の選ばれた項目。種類は写しの `type` 属性で
//!   決める。表示名は、その世代で入力した文字列（本体が送った値）を含む・その先頭と一致するなら消す（ページが
//!   入力した欄の `type` を `button` へ書き換えると、入力した値がそのまま表示名になるため）。文字を打つ欄の値は
//!   今までどおりすべて消す

use std::collections::HashMap;
use std::fmt;

use crate::dom::{Document, NodeId};
use crate::parse::{ParseOptions, parse_document};

/// `dom_snapshot` の HTML の上限（UTF-8 のバイト。8 MiB。`RENDER-11`）。
pub const MAX_INTERACTIVE_HTML_BYTES: usize = 8 * 1024 * 1024;
/// 要素数の上限（`RENDER-11`）。
pub const MAX_INTERACTIVE_ELEMENTS: usize = 200_000;
/// 深さの上限（`RENDER-11`）。
pub const MAX_INTERACTIVE_DEPTH: usize = 512;
/// URL の上限（バイト）。
pub const MAX_INTERACTIVE_URL_BYTES: usize = 2048;
/// `session`・`snapshot` の上限（バイト）。
pub const MAX_INTERACTIVE_ID_BYTES: usize = 64;

/// 伏せる対象を判定する `autocomplete` の長さの上限（バイト）。超えたら判定せず、すべての入力欄の値を消す。
pub const MAX_AUTOCOMPLETE_BYTES: usize = 1024;

/// [`RedactAll`] が控える入力の数の上限。超えた世代では、全部伏せの間に残す 3 つも消す。
pub const MAX_REDACT_INPUTS: usize = 16;

/// `sensitive` の操作があった世代の伏せ方（`AISNAP-17`・TASK-128・#1631）。core の `NavigationState` が世代ごとに
/// 持ち、その世代で `/ai/act` が入力した文字列を控える（全部伏せの間に残すボタンの表示名との照合に使う）。
/// `Debug` は数だけを出す。
#[derive(Clone, Default)]
pub struct RedactAll {
    inputs: Vec<String>,
    /// [`Self::add_input`] を呼んだ回数（保存の前に、古い控えで組み立てた結果を拒むのに使う）。
    added: usize,
    /// 控えきれなかった（残す 3 つも消す）。
    overflow: bool,
}

impl fmt::Debug for RedactAll {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedactAll")
            .field("inputs", &self.inputs.len())
            .field("added", &self.added)
            .field("overflow", &self.overflow)
            .finish()
    }
}

impl RedactAll {
    /// 入力した文字列を控える。上限（[`MAX_REDACT_INPUTS`]）を超えたら控えず、以後は残す 3 つも消す。
    pub fn add_input(&mut self, text: &str) {
        self.added = self.added.saturating_add(1);
        let text = normalize_input(text);
        if text.is_empty() {
            return;
        }
        if self.inputs.len() < MAX_REDACT_INPUTS {
            self.inputs.push(text);
        } else {
            self.overflow = true;
        }
    }

    /// 入力を控えられない操作（`fill` 以外。`press` の文字・`select` の値など）で印を付けたときに呼ぶ。以後その
    /// 世代では残す 3 つも消す（照合できない入力が `type` の書き換えで表示名に出るのを防ぐ）。
    pub fn add_unrecorded(&mut self) {
        self.added = self.added.saturating_add(1);
        self.overflow = true;
    }

    /// [`Self::add_input`]・[`Self::add_unrecorded`] を呼んだ回数。
    pub fn added(&self) -> usize {
        self.added
    }

    /// 表示名と控えた入力のどちらかがもう一方を含むか（`maxlength` で切れた・途中でフォーカスが移って一部だけ
    /// 入った場合を含む）。`str::contains` は長さに比例する。
    fn leaks_into(&self, value: &str) -> bool {
        let v = normalize_input(value);
        !v.is_empty()
            && self
                .inputs
                .iter()
                .any(|s| s.contains(v.as_str()) || v.contains(s.as_str()))
    }
}

/// 照合の前に入力と表示名をそろえる。`input` の値の正規化（改行を除く・前後の ASCII 空白を除く）と、HTML の
/// パースが NUL を U+FFFD に置き換えるのに合わせる。
fn normalize_input(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(c, '\r' | '\n'))
        .map(|c| if c == '\0' { '\u{fffd}' } else { c })
        .collect::<String>()
        .trim_matches(|c| matches!(c, '\t' | '\x0c' | ' '))
        .to_owned()
}

const NUMBER_ATTR: &str = "data-fandhe-n";

/// ページ識別子（ホストの起動ごとに変わる `session` と文書番号 `doc_seq`。§14.2）。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct InteractivePageId {
    session: String,
    doc_seq: u64,
}

impl InteractivePageId {
    /// 作る（`session` は 1〜64 バイト）。
    pub fn new(session: &str, doc_seq: u64) -> Result<Self, SyncError> {
        if session.is_empty() || session.len() > MAX_INTERACTIVE_ID_BYTES {
            return Err(SyncError::Malformed);
        }
        Ok(Self {
            session: session.to_owned(),
            doc_seq,
        })
    }
    /// ホストの起動ごとに変わる値。
    pub fn session(&self) -> &str {
        &self.session
    }
    /// 文書番号。
    pub fn doc_seq(&self) -> u64 {
        self.doc_seq
    }
}

/// ホストの DOM の取得結果（render の `HostRenderer` が作り、[`build_interactive_document`] へ渡す）。
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HostDomSnapshot {
    page: InteractivePageId,
    url: String,
    html: String,
    element_count: u64,
    snapshot: String,
}

impl fmt::Debug for HostDomSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // URL・HTML はページの内容（入力値を含みうる）なので長さだけを出す。
        f.debug_struct("HostDomSnapshot")
            .field("page", &self.page)
            .field("url_len", &self.url.len())
            .field("html_len", &self.html.len())
            .field("element_count", &self.element_count)
            .finish_non_exhaustive()
    }
}

impl HostDomSnapshot {
    /// 作る。URL（http / https・2048 バイト以下）・HTML（8 MiB 以下）・`snapshot`（1〜64 バイト）を検査する
    /// （確定条件 4。ホストの応答は untrusted）。
    pub fn new(
        page: InteractivePageId,
        url: &str,
        html: String,
        element_count: u64,
        snapshot: &str,
    ) -> Result<Self, SyncError> {
        let lower: String = url.chars().take(8).collect::<String>().to_ascii_lowercase();
        if url.len() > MAX_INTERACTIVE_URL_BYTES
            || !(lower.starts_with("http://") || lower.starts_with("https://"))
        {
            return Err(SyncError::BadUrl);
        }
        if html.len() > MAX_INTERACTIVE_HTML_BYTES {
            return Err(SyncError::TooLarge);
        }
        if snapshot.is_empty() || snapshot.len() > MAX_INTERACTIVE_ID_BYTES {
            return Err(SyncError::Malformed);
        }
        Ok(Self {
            page,
            url: url.to_owned(),
            html,
            element_count,
            snapshot: snapshot.to_owned(),
        })
    }
}

/// 同期の失敗（`AISNAP-20`「同期に失敗したら古い内容を返さずエラー」）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SyncError {
    /// HTML が 8 MiB を超える。
    TooLarge,
    /// 要素数が 200,000 を超える。
    TooManyElements,
    /// 深さが 512 を超える。
    TooDeep,
    /// 番号の形・範囲が不正（先頭 0・十進以外・`element_count` 以上）。
    BadNumber,
    /// 同じ番号が 2 つ以上ある。
    DuplicateNumber,
    /// URL が http / https でない・長すぎる。
    BadUrl,
    /// その他の形の不正（パース・直列化の失敗を含む）。
    Malformed,
}

impl fmt::Display for SyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooLarge => "interactive document is too large",
            Self::TooManyElements => "interactive document has too many elements",
            Self::TooDeep => "interactive document is too deep",
            Self::BadNumber => "interactive document has an invalid element number",
            Self::DuplicateNumber => "interactive document has a duplicated element number",
            Self::BadUrl => "interactive document url is not allowed",
            Self::Malformed => "interactive document is malformed",
        })
    }
}

impl std::error::Error for SyncError {}

/// 操作モードの確定結果の中身（§14.3・§14.4）。番号を外した文書と、要素 → ホストの番号の対応表を持つ。
#[non_exhaustive]
pub struct InteractiveDocument {
    page: InteractivePageId,
    revision: u64,
    snapshot: String,
    document: Document,
    numbers: HashMap<NodeId, u32>,
}

impl fmt::Debug for InteractiveDocument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InteractiveDocument")
            .field("page", &self.page)
            .field("revision", &self.revision)
            .field("numbered", &self.numbers.len())
            .finish_non_exhaustive()
    }
}

impl InteractiveDocument {
    /// 入力欄の値を全部伏せた（[`RedactAll`] の残す 3 つを除く）写しと、その HTML を作る（ノード ID・番号・取得の
    /// 識別子・版は保つ）。core の `NavigationState::mark_redact_all` が、印と同じロックの中で保存済みの結果を
    /// 置き換えるのに使う（`AISNAP-17`・TASK-128）。
    pub(crate) fn redacted_all(
        &self,
        url: &str,
        redact: &RedactAll,
    ) -> Result<InteractiveSync, SyncError> {
        let mut document = self.document.duplicate();
        let elements: Vec<NodeId> = document
            .descendants(document.root())
            .filter(|id| document.local_name(*id).is_some())
            .collect();
        redact_values(&mut document, &elements, Some(redact)).map_err(|_| SyncError::Malformed)?;
        let html = document
            .serialize_html()
            .map_err(|_| SyncError::Malformed)?
            .into_html();
        Ok(InteractiveSync {
            url: url.to_owned(),
            html,
            document: InteractiveDocument {
                page: self.page.clone(),
                revision: self.revision,
                snapshot: self.snapshot.clone(),
                document,
                numbers: self.numbers.clone(),
            },
            all_redacted: true,
            redact_inputs: redact.added(),
        })
    }

    /// 取得した時点のページ識別子。
    pub fn page(&self) -> &InteractivePageId {
        &self.page
    }
    /// 版（同じナビゲーション世代の中で、同期のたびに 1 上がる。最初は 1）。
    pub fn revision(&self) -> u64 {
        self.revision
    }
    /// ホストの取得の識別子（`act` に付ける）。
    pub fn snapshot(&self) -> &str {
        &self.snapshot
    }
    /// 番号を外した文書（スクリプトが有効な扱いでパース済み。利用側は再パースせずこれを使う）。
    pub fn document(&self) -> &Document {
        &self.document
    }
    /// 要素に対応するホストの番号。番号の無い要素は `None`（操作の対象にしない）。
    pub fn host_number(&self, element: NodeId) -> Option<u32> {
        self.numbers.get(&element).copied()
    }

    pub(crate) fn with_revision(mut self, revision: u64) -> Self {
        self.revision = revision;
        self
    }
}

/// 検査済みの同期の結果（[`InteractiveDocument`] と、保存用の番号なし HTML・URL）。`Debug` は長さだけを出す。
#[non_exhaustive]
pub struct InteractiveSync {
    pub(crate) url: String,
    pub(crate) html: String,
    pub(crate) document: InteractiveDocument,
    /// すべての入力欄の値を消したか（[`build_interactive_document_with`] の `redact_all`、または
    /// 伏せる対象を判定できなかった場合）。`sensitive` の操作があった世代の差し替えに要る（`AISNAP-17`）。
    pub(crate) all_redacted: bool,
    /// 組み立てに使った [`RedactAll::added`]（使わなければ 0）。
    pub(crate) redact_inputs: usize,
}

impl fmt::Debug for InteractiveSync {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InteractiveSync")
            .field("url_len", &self.url.len())
            .field("html_len", &self.html.len())
            .field("document", &self.document)
            .finish()
    }
}

impl InteractiveSync {
    /// 取得した時点のページ識別子。
    pub fn page(&self) -> &InteractivePageId {
        self.document.page()
    }
    /// 取得した時点の URL（保存される URL と同じ）。
    pub fn url(&self) -> &str {
        &self.url
    }
    /// 保存される写し（差し替えの前に ref・セレクタを試すときに使う。TASK-125）。
    pub fn document(&self) -> &InteractiveDocument {
        &self.document
    }
}

/// ホストの取得結果を検査し、番号を外した文書と対応表を作る（§14.3・確定条件 1・4）。
pub fn build_interactive_document(snapshot: HostDomSnapshot) -> Result<InteractiveSync, SyncError> {
    build_interactive_document_with(snapshot, None)
}

/// [`build_interactive_document`] に、入力欄の値を全部伏せるかを足したもの（`AISNAP-17`・TASK-128）。
///
/// `sensitive` の操作があった世代では `redact_all` にその世代の [`RedactAll`] を渡す（2026-11-19 のオーナー判断。
/// ホストの番号は取得ごとに変わり、次の取得で同じ要素を特定できないため、その世代の間は全部伏せる。残す 3 つは
/// 2026-11-30 の利用者の判断）。呼び出し元は ai の同期。
pub fn build_interactive_document_with(
    snapshot: HostDomSnapshot,
    redact_all: Option<&RedactAll>,
) -> Result<InteractiveSync, SyncError> {
    let options = ParseOptions::default().with_scripting_enabled(true);
    let mut document = parse_document(&snapshot.html, &options)
        .map_err(|_| SyncError::Malformed)?
        .document;
    let elements: Vec<NodeId> = document
        .descendants(document.root())
        .filter(|id| document.local_name(*id).is_some())
        .collect();
    if elements.len() > MAX_INTERACTIVE_ELEMENTS {
        return Err(SyncError::TooManyElements);
    }
    // ホストは `template` の中身を出さない（§14.3）。中身があれば応答の不正として扱う（`descendants` は
    // 中身を巡回しないが直列化は出力するため、番号や上限の検査を通らない要素が保存 HTML に残るのを防ぐ）。
    if elements.iter().any(|&id| {
        document
            .template_contents(id)
            .is_some_and(|c| document.children(c).next().is_some())
    }) {
        return Err(SyncError::Malformed);
    }
    let mut depth: HashMap<NodeId, usize> = HashMap::with_capacity(elements.len());
    let mut numbers: HashMap<NodeId, u32> = HashMap::new();
    let mut seen = std::collections::HashSet::new();
    for &id in &elements {
        let d = document
            .parent(id)
            .and_then(|p| depth.get(&p).copied())
            .unwrap_or(0)
            .saturating_add(1);
        if d > MAX_INTERACTIVE_DEPTH {
            return Err(SyncError::TooDeep);
        }
        depth.insert(id, d);
        if let Some(raw) = document.attribute(id, NUMBER_ATTR) {
            let n = parse_number(raw, snapshot.element_count)?;
            if !seen.insert(n) {
                return Err(SyncError::DuplicateNumber);
            }
            numbers.insert(id, n);
        }
    }
    for &id in numbers.keys() {
        document
            .remove_attribute(id, NUMBER_ATTR)
            .map_err(|_| SyncError::Malformed)?;
    }
    let all_redacted =
        redact_values(&mut document, &elements, redact_all).map_err(|_| SyncError::Malformed)?;
    let html = document
        .serialize_html()
        .map_err(|_| SyncError::Malformed)?
        .into_html();
    Ok(InteractiveSync {
        url: snapshot.url,
        html,
        document: InteractiveDocument {
            page: snapshot.page,
            revision: 1,
            snapshot: snapshot.snapshot,
            document,
            numbers,
        },
        all_redacted,
        redact_inputs: redact_all.map_or(0, RedactAll::added),
    })
}

/// 写しの要素が、伏せる値の第 2 層の対象か（`input`・`textarea`・`select` で、`type=password`・`autocomplete` の
/// 該当値、または判定できない長さ）。`/ai/act` が、解決した時点で伏せる対象だった要素を操作したかを判定する
/// （`AISNAP-17`・TASK-128）。
pub fn is_redaction_target(doc: &InteractiveDocument, node: NodeId) -> bool {
    let document = doc.document();
    let name = match document.local_name(node) {
        Some("input") => "input",
        Some("textarea") => "textarea",
        Some("select") => "select",
        _ => return false,
    };
    sensitivity(document, node, name) != Sensitivity::Plain
}

/// 入力欄の伏せる区分。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sensitivity {
    Plain,
    Sensitive,
    /// 判定できない（すべての入力欄を消す）。
    Unknown,
}

fn sensitivity(document: &Document, id: NodeId, name: &str) -> Sensitivity {
    if name == "input"
        && document
            .attribute(id, "type")
            .is_some_and(|t| t.eq_ignore_ascii_case("password"))
    {
        return Sensitivity::Sensitive;
    }
    let Some(ac) = document.attribute(id, "autocomplete") else {
        return Sensitivity::Plain;
    };
    if ac.len() > MAX_AUTOCOMPLETE_BYTES {
        return Sensitivity::Unknown;
    }
    // ホストの第 1 層は JS の `/\s+/` で分ける。`char::is_whitespace` に U+FEFF を足すと、その上位集合になる
    // （U+00A0・U+3000 などの区切りでも伏せる）。
    let hit = ac
        .split(|c: char| c.is_whitespace() || c == '\u{feff}')
        .filter(|t| !t.is_empty())
        .any(|t| {
            let t = t.to_ascii_lowercase();
            t == "current-password"
                || t == "new-password"
                || t == "one-time-code"
                || t.starts_with("cc-")
        });
    if hit {
        Sensitivity::Sensitive
    } else {
        Sensitivity::Plain
    }
}

/// 伏せる値の第 2 層（モジュールの doc）。`input` は `value`・`checked`、`textarea` は中身、`select` は配下の
/// `option` の `selected` を消す。名前空間は問わない（ホストより広く消す側に倒す）。SVG・MathML の中の
/// `textarea` は子要素ごと外れるが、外れた要素は木から辿れないため対応表に残っても使われない。
///
/// `force_all` があれば全部消す。ただし伏せる対象でない欄の 3 つ（モジュールの doc）は残す（伏せる対象を判定
/// できないとき・控えがあふれたときは残さない）。すべて消したかを返す。
fn redact_values(
    document: &mut Document,
    elements: &[NodeId],
    force_all: Option<&RedactAll>,
) -> crate::error::Result<bool> {
    let fields: Vec<(NodeId, &'static str)> = elements
        .iter()
        .filter_map(|&id| {
            let name = match document.local_name(id)? {
                "input" => "input",
                "textarea" => "textarea",
                "select" => "select",
                _ => return None,
            };
            Some((id, name))
        })
        .collect();
    let kinds: Vec<Sensitivity> = fields
        .iter()
        .map(|&(id, name)| sensitivity(document, id, name))
        .collect();
    let unknown = kinds.contains(&Sensitivity::Unknown);
    let all = force_all.is_some() || unknown;
    let keep = force_all.filter(|r| !unknown && !r.overflow);
    // `input` の `type`（ASCII 小文字）と、残してよいボタンか。
    let types: Vec<String> = fields
        .iter()
        .map(|&(id, name)| match name {
            "input" => document
                .attribute(id, "type")
                .map(str::to_ascii_lowercase)
                .unwrap_or_default(),
            _ => String::new(),
        })
        .collect();
    let buttons: Vec<bool> = types
        .iter()
        .zip(&kinds)
        .map(|(ty, &kind)| {
            kind == Sensitivity::Plain && matches!(ty.as_str(), "submit" | "button" | "reset")
        })
        .collect();
    // 1 つでも控えた入力が写っていたら、写しのボタンの表示名を全部消す（当たったものだけ消すと、画面のキーパッド
    // 等で消えたボタンから入力が割れる）。
    let keep_buttons = keep.is_some_and(|r| {
        !fields.iter().zip(&buttons).any(|(&(id, _), &button)| {
            button
                && document
                    .attribute(id, "value")
                    .is_some_and(|v| r.leaks_into(v))
        })
    });
    for (((&(id, name), kind), ty), button) in fields.iter().zip(kinds).zip(types).zip(buttons) {
        if !all && kind == Sensitivity::Plain {
            continue;
        }
        let keep = keep.filter(|_| kind == Sensitivity::Plain);
        match name {
            "input" => {
                let keep_value = keep_buttons && button;
                if !keep_value {
                    document.remove_attribute(id, "value")?;
                }
                if !(keep.is_some() && matches!(ty.as_str(), "checkbox" | "radio")) {
                    document.remove_attribute(id, "checked")?;
                }
            }
            "textarea" => {
                document.set_text_content(id, "")?;
            }
            _ if keep.is_some() => {}
            _ => {
                let options: Vec<NodeId> = document
                    .descendants(id)
                    .filter(|&o| document.local_name(o) == Some("option"))
                    .collect();
                for o in options {
                    document.remove_attribute(o, "selected")?;
                }
            }
        }
    }
    Ok(all)
}

/// 先頭 0 なしの十進（`"0"` は可）で、`element_count` 未満の番号。
fn parse_number(raw: &str, element_count: u64) -> Result<u32, SyncError> {
    let ok = !raw.is_empty()
        && raw.bytes().all(|b| b.is_ascii_digit())
        && (raw == "0" || !raw.starts_with('0'));
    if !ok {
        return Err(SyncError::BadNumber);
    }
    let n: u32 = raw.parse().map_err(|_| SyncError::BadNumber)?;
    if u64::from(n) >= element_count || n as usize >= MAX_INTERACTIVE_ELEMENTS {
        return Err(SyncError::BadNumber);
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(html: &str, count: u64) -> HostDomSnapshot {
        HostDomSnapshot::new(
            InteractivePageId::new("s", 1).unwrap(),
            "https://example.com/",
            html.to_owned(),
            count,
            "s1",
        )
        .unwrap()
    }

    /// AISNAP-20・確定条件 1: 番号を外した HTML を保存し、要素 → 番号の対応表を作る。番号の無い要素は載らない。
    #[test]
    fn aisnap20_builds_table_and_strips_numbers() {
        let html = r#"<html data-fandhe-n="0"><head data-fandhe-n="1"></head><body data-fandhe-n="2"><p data-fandhe-n="3">x</p><table data-fandhe-n="4"><tr data-fandhe-n="5"><td data-fandhe-n="6">c</td></tr></table></body></html>"#;
        let s = build_interactive_document(snap(html, 7)).unwrap();
        assert!(!s.html.contains("data-fandhe-n"), "{}", s.html);
        let doc = &s.document;
        assert_eq!(doc.revision(), 1);
        assert_eq!(doc.snapshot(), "s1");
        let d = doc.document();
        let by_tag = |tag: &str| {
            d.descendants(d.root())
                .find(|id| d.local_name(*id) == Some(tag))
                .unwrap()
        };
        assert_eq!(doc.host_number(by_tag("p")), Some(3));
        assert_eq!(doc.host_number(by_tag("td")), Some(6));
        // パーサーが補った tbody には番号が無い。
        assert_eq!(doc.host_number(by_tag("tbody")), None);
        assert!(d.attribute(by_tag("p"), NUMBER_ATTR).is_none());
    }

    /// 確定条件 1: 番号の形・範囲・重複の違反は同期失敗。
    #[test]
    fn aisnap20_rejects_bad_numbers() {
        for (html, count, want) in [
            (r#"<p data-fandhe-n="01">a</p>"#, 10, SyncError::BadNumber),
            (r#"<p data-fandhe-n="-1">a</p>"#, 10, SyncError::BadNumber),
            (r#"<p data-fandhe-n="1e1">a</p>"#, 10, SyncError::BadNumber),
            (r#"<p data-fandhe-n="10">a</p>"#, 10, SyncError::BadNumber),
            (r#"<p data-fandhe-n="">a</p>"#, 10, SyncError::BadNumber),
            (
                r#"<p data-fandhe-n="3">a</p><p data-fandhe-n="3">b</p>"#,
                10,
                SyncError::DuplicateNumber,
            ),
        ] {
            assert_eq!(
                build_interactive_document(snap(html, count)).err(),
                Some(want),
                "{html}"
            );
        }
    }

    /// RENDER-11: 深さ 512 を超える文書は同期失敗。noscript の中身はスクリプトが有効な扱い（生のテキスト）。
    #[test]
    fn render11_depth_limit_and_noscript_as_text() {
        let deep = "<div>".repeat(MAX_INTERACTIVE_DEPTH + 2);
        assert_eq!(
            build_interactive_document(snap(&deep, 0)).err(),
            Some(SyncError::TooDeep)
        );
        // noscript の中に仕込んだ同名の属性は要素にならず、番号にならない。
        let html =
            r#"<body data-fandhe-n="0"><noscript><p data-fandhe-n="0">x</p></noscript></body>"#;
        let s = build_interactive_document(snap(html, 1)).unwrap();
        let d = s.document.document();
        assert!(
            d.descendants(d.root())
                .all(|id| d.local_name(id) != Some("p"))
        );
    }

    /// 確定条件 4: URL の scheme・長さ、HTML の長さ、snapshot を作る時点で検査する。
    #[test]
    fn host_snapshot_validation() {
        let page = || InteractivePageId::new("s", 1).unwrap();
        assert_eq!(
            HostDomSnapshot::new(page(), "about:blank", String::new(), 0, "s1").err(),
            Some(SyncError::BadUrl)
        );
        assert_eq!(
            HostDomSnapshot::new(
                page(),
                "https://e/",
                "a".repeat(MAX_INTERACTIVE_HTML_BYTES + 1),
                0,
                "s1"
            )
            .err(),
            Some(SyncError::TooLarge)
        );
        assert_eq!(
            HostDomSnapshot::new(page(), "https://e/", String::new(), 0, "").err(),
            Some(SyncError::Malformed)
        );
        assert!(InteractivePageId::new("", 0).is_err());
        let s = HostDomSnapshot::new(page(), "https://secret.example/?q=1", "pw".into(), 0, "s1")
            .unwrap();
        assert!(!format!("{s:?}").contains("secret"));
    }

    /// template の中身に要素があれば同期失敗（番号・上限の検査を迂回させない）。要素数の上限と深さの境界。
    #[test]
    fn render11_template_contents_and_limits() {
        let html = r#"<body data-fandhe-n="0"><template data-fandhe-n="1"><p data-fandhe-n="01">x</p></template></body>"#;
        assert_eq!(
            build_interactive_document(snap(html, 2)).err(),
            Some(SyncError::Malformed)
        );
        let empty = r#"<body data-fandhe-n="0"><template data-fandhe-n="1"></template></body>"#;
        assert!(build_interactive_document(snap(empty, 2)).is_ok());
        let many = "<i></i>".repeat(MAX_INTERACTIVE_ELEMENTS);
        assert_eq!(
            build_interactive_document(snap(&many, 0)).err(),
            Some(SyncError::TooManyElements)
        );
        // 祖先の html・body の 2 段を含めて深さちょうど 512 は通る。
        let ok = "<div>".repeat(MAX_INTERACTIVE_DEPTH - 2);
        assert!(build_interactive_document(snap(&ok, 0)).is_ok());
        let s = build_interactive_document(snap("<p>secret-text</p>", 0)).unwrap();
        assert!(!format!("{s:?}").contains("secret-text"));
    }

    /// AISNAP-17・TASK-128: `sensitive` の操作があった世代では、文字を打つ欄の値を消す（2026-11-19 の判断）。
    /// 伏せる対象かの判定は第 2 層と同じ条件。
    #[test]
    fn aisnap17_redact_all_clears_every_field_and_reports_it() {
        let html = concat!(
            "<input id=q value=plain-value>",
            "<input id=pw type=password value=x>",
            "<textarea id=tb>plain-text</textarea>",
            "<select id=ln><option value=x selected>Ja</option></select>",
        );
        let plain = build_interactive_document(snap(html, 0)).unwrap();
        assert!(!plain.all_redacted);
        assert!(plain.html.contains("plain-value"));
        let all =
            build_interactive_document_with(snap(html, 0), Some(&RedactAll::default())).unwrap();
        assert!(all.all_redacted);
        for v in ["plain-value", "plain-text"] {
            assert!(!all.html.contains(v), "{v}: {}", all.html);
        }
        // `select` の選ばれた項目は残す（2026-11-30 の利用者の判断。#1631）。
        assert!(all.html.contains("selected"), "{}", all.html);
        let d = all.document();
        let by_id = |id: &str| {
            d.document()
                .descendants(d.document().root())
                .find(|&n| d.document().attribute(n, "id") == Some(id))
                .unwrap()
        };
        assert!(is_redaction_target(d, by_id("pw")));
        assert!(!is_redaction_target(d, by_id("q")));
        assert!(!is_redaction_target(d, by_id("tb")));
    }

    /// AISNAP-17・#1631・2026-11-30 の利用者の判断: 全部伏せの間も、伏せる対象でない欄の 3 つ（ボタンの表示名・
    /// checkbox と radio の `checked`・`select` の選ばれた項目）は残す。文字を打つ欄・伏せる対象の欄は消す。
    #[test]
    fn aisnap17_redact_all_keeps_three_kinds() {
        let html = concat!(
            "<input id=sb type=SUBMIT value=Send>",
            "<input id=bt type=button value=Go>",
            "<input id=rs type=reset value=Clear>",
            "<input id=cb type=checkbox value=cb-value checked>",
            "<input id=rd type=radio value=rd-value checked>",
            "<select id=ln><option value=x>Ja</option><option value=y selected>En</option></select>",
            "<input id=q value=plain-value>",
            "<input id=hd type=hidden value=hidden-value>",
            "<input id=sp type=\"submit \" value=spaced-value>",
            "<textarea id=tb>plain-text</textarea>",
            "<input id=np type=checkbox autocomplete=new-password checked>",
            "<input id=cs type=submit autocomplete=cc-number value=cc-value>",
            "<select id=ex autocomplete=cc-exp><option selected>12</option></select>",
        );
        let s =
            build_interactive_document_with(snap(html, 0), Some(&RedactAll::default())).unwrap();
        assert!(s.all_redacted);
        let d = &s.document.document;
        let by_id = |id: &str| {
            d.descendants(d.root())
                .find(|&n| d.attribute(n, "id") == Some(id))
                .unwrap()
        };
        let value = |id: &str| d.attribute(by_id(id), "value");
        let checked = |id: &str| d.attribute(by_id(id), "checked").is_some();
        let selected = |id: &str| {
            d.descendants(by_id(id))
                .filter(|&o| d.attribute(o, "selected").is_some())
                .count()
        };
        assert_eq!(
            (value("sb"), value("bt"), value("rs")),
            (Some("Send"), Some("Go"), Some("Clear"))
        );
        assert_eq!((checked("cb"), checked("rd")), (true, true));
        assert_eq!(selected("ln"), 1);
        // checkbox・radio の値、文字を打つ欄、`type` の判定できない欄、伏せる対象の欄は消す。
        for id in ["cb", "rd", "q", "hd", "sp", "cs"] {
            assert_eq!(value(id), None, "{id}");
        }
        assert_eq!(d.text_content(by_id("tb")).as_deref(), Some(""));
        assert!(!checked("np"));
        assert_eq!(selected("ex"), 0);
    }

    /// AISNAP-17・#1631: 入力した欄の `type` をページが書き換えても（`password` → `button` 等）、表示名と控えた入力の
    /// どちらかがもう一方を含めば、写しのボタンの表示名を全部消す（当たったものだけ消すと、キーパッド等で入力が
    /// 割れる）。改行・前後の空白・NUL は `input` の値とパースに合わせてそろえて照合する。
    #[test]
    fn aisnap17_redact_all_hides_button_values_that_carry_inputs() {
        let mut redact = RedactAll::default();
        redact.add_input(" s3cret\npw\0 ");
        let others = "<input id=go type=button value=Go><input id=cb type=checkbox checked>";
        for carried in [
            "<input type=button value=s3cretpw&#xfffd;>",
            "<input type=submit value=s3cr>",
            "<input type=submit value=etpw>",
            "<input type=reset value=\"x s3cretpw\u{fffd} y\">",
        ] {
            let html = format!("{carried}{others}");
            let s = build_interactive_document_with(snap(&html, 0), Some(&redact)).unwrap();
            assert!(
                !s.html.contains("value=") && s.html.contains("checked"),
                "{}",
                s.html
            );
            assert_eq!(s.redact_inputs, 1);
        }
        // キーパッド: 入力 `4711` に対し、どのボタンが当たったかを残さない。
        let mut pin = RedactAll::default();
        pin.add_input("4711");
        let keypad: String = (0..10)
            .map(|n| format!("<input type=button value={n}>"))
            .collect();
        let s = build_interactive_document_with(snap(&keypad, 0), Some(&pin)).unwrap();
        assert!(!s.html.contains("value="), "{}", s.html);
        let s = build_interactive_document_with(snap(others, 0), Some(&redact)).unwrap();
        assert!(s.html.contains("value=\"Go\""), "{}", s.html);
        assert!(!format!("{redact:?}").contains("s3cret"));
    }

    /// AISNAP-17・#1631: 伏せる対象を判定できないとき・控えがあふれたとき・入力を控えられない操作（`press` 等）で
    /// 印を付けたときは、残す 3 つも消す。
    #[test]
    fn aisnap17_redact_all_keeps_nothing_when_unknown_or_overflowed() {
        let html = "<input type=submit value=Send><input type=checkbox checked>";
        let mut full = RedactAll::default();
        for i in 0..=MAX_REDACT_INPUTS {
            full.add_input(&format!("in-{i}"));
        }
        let mut pressed = RedactAll::default();
        pressed.add_input("typed");
        pressed.add_unrecorded();
        assert_eq!(pressed.added(), 2);
        let long = "x ".repeat(MAX_AUTOCOMPLETE_BYTES);
        let unknown = format!("{html}<input autocomplete=\"{long}\">");
        for (html, redact) in [
            (html.to_owned(), full),
            (html.to_owned(), pressed),
            (unknown, RedactAll::default()),
        ] {
            let s = build_interactive_document_with(snap(&html, 0), Some(&redact)).unwrap();
            assert!(
                !s.html.contains("Send") && !s.html.contains("checked"),
                "{}",
                s.html
            );
        }
        // 上限ちょうどは残す。
        let mut at = RedactAll::default();
        for i in 0..MAX_REDACT_INPUTS {
            at.add_input(&format!("in-{i}"));
        }
        let s = build_interactive_document_with(snap(html, 0), Some(&at)).unwrap();
        assert!(
            s.html.contains("Send") && s.html.contains("checked"),
            "{}",
            s.html
        );
    }

    /// AISNAP-20・TASK-125: ホストが伏せずに返した値を、保存する文書と HTML の両方から消す（第 2 層）。
    /// 伏せる対象でない入力欄の現在値は残す。
    #[test]
    fn aisnap20_redacts_sensitive_values_before_saving() {
        let html = concat!(
            "<input id=q value=plain-value>",
            "<input id=pw type=PassWord value=pw-secret>",
            "<input id=cc autocomplete=\"section-a billing CC-Number\" value=cc-secret>",
            "<input id=otp autocomplete=one-time-code value=otp-secret>",
            "<input id=np autocomplete=new-password type=checkbox checked value=np-secret>",
            "<textarea id=ta autocomplete=current-password>ta-secret</textarea>",
            "<textarea id=tb>plain-text</textarea>",
            "<select id=ex autocomplete=cc-exp><option value=a>1</option><option value=b selected>12</option></select>",
            "<select id=ln><option value=x selected>Ja</option></select>",
        );
        let s = build_interactive_document(snap(html, 0)).unwrap();
        for secret in [
            "pw-secret",
            "cc-secret",
            "otp-secret",
            "np-secret",
            "ta-secret",
        ] {
            assert!(!s.html.contains(secret), "{secret}: {}", s.html);
        }
        assert!(
            s.html.contains("plain-value") && s.html.contains("plain-text"),
            "{}",
            s.html
        );
        let d = &s.document.document;
        let by_id = |id: &str| {
            d.descendants(d.root())
                .find(|&n| d.attribute(n, "id") == Some(id))
                .unwrap()
        };
        assert_eq!(d.attribute(by_id("q"), "value"), Some("plain-value"));
        assert_eq!(d.attribute(by_id("np"), "checked"), None);
        assert_eq!(d.text_content(by_id("ta")).as_deref(), Some(""));
        let selected = |sel: &str| {
            d.descendants(by_id(sel))
                .filter(|&o| d.attribute(o, "selected").is_some())
                .count()
        };
        assert_eq!((selected("ex"), selected("ln")), (0, 1));
    }

    /// AISNAP-20・TASK-125: `autocomplete` の区切りはホストの `/\s+/` と同じく ASCII 以外の空白も認める
    /// （U+00A0・U+000B・U+3000・U+FEFF）。伏せた欄も対応表には残る（操作の対象にできる）。
    #[test]
    fn aisnap20_autocomplete_separators_match_host() {
        for sep in ["&nbsp;", "\u{a0}", "\u{b}", "\u{3000}", "\u{feff}", "\t"] {
            let html = format!(
                "<input data-fandhe-n=\"0\" autocomplete=\"section-a{sep}current-password\" value=sep-secret>"
            );
            let s = build_interactive_document(snap(&html, 1)).unwrap();
            assert!(!s.html.contains("sep-secret"), "{sep:?}: {}", s.html);
            let d = &s.document.document;
            let input = d
                .descendants(d.root())
                .find(|&n| d.local_name(n) == Some("input"))
                .unwrap();
            assert_eq!(s.document.host_number(input), Some(0));
        }
    }

    /// TASK-125: 判定の上限ちょうど（1024 バイト）は判定し、超えたら（1025 バイト）すべての入力欄の値を消す。
    #[test]
    fn aisnap20_autocomplete_length_boundary() {
        let field = |len: usize| {
            let ac = "a".repeat(len);
            let html = format!("<input value=plain-value><input autocomplete=\"{ac}\" value=v2>");
            build_interactive_document(snap(&html, 0)).unwrap().html
        };
        assert!(field(MAX_AUTOCOMPLETE_BYTES).contains("plain-value"));
        assert!(!field(MAX_AUTOCOMPLETE_BYTES + 1).contains("plain-value"));
    }

    /// AISNAP-20・TASK-125: 伏せる対象を特定できない（`autocomplete` が上限を超える）ときは、すべての入力欄の値を消す。
    #[test]
    fn aisnap20_unknown_sensitivity_clears_all_fields() {
        let long = "x ".repeat(MAX_AUTOCOMPLETE_BYTES);
        let html = format!(
            "<input id=q value=plain-value><input autocomplete=\"{long}\" value=v2><textarea>plain-text</textarea><select><option selected>Ja</option></select>"
        );
        let s = build_interactive_document(snap(&html, 0)).unwrap();
        assert!(
            !s.html.contains("plain-value") && !s.html.contains("v2"),
            "{}",
            s.html
        );
        assert!(
            !s.html.contains("plain-text") && !s.html.contains("selected"),
            "{}",
            s.html
        );
    }

    #[test]
    fn interactive_document_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<InteractiveDocument>();
    }
}
