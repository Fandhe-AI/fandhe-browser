//! レンダリングホストのプロトコル契約テスト（TASK-38・`PLUG-1`・`SEC-2`・`REPAIR-4`）。
//!
//! 本体（render crate）と Servo ホストは型を共有しないため、契約の正本は
//! `docs/design/render-host-protocol.schema.json` と `tests/fixtures/protocol/` の
//! ゴールデン fixture である。本テストはスキーマと fixture が食い違っていないことを、
//! 依存を足さずにテスト内の最小 JSON Schema 検証器で機械的に保証する。
//! プロトコル型・コーデックの実装は #989（クライアント）・#993（ホスト）の範囲で、
//! 本テストは外部入力の経路ではないため `expect` / `panic!` を使う。
//!
//! 操作モードのメソッド（`dom_snapshot`・`act`・`wait`。TASK-121・`RENDER-10`・`RENDER-11`・MS-10）の fixture は
//! `tests/fixtures/protocol/interactive/` に置く。本テストはスキーマとの整合と網羅を検証し、ホスト側・クライアント側の
//! 操作モードの契約テストが同じ fixture を読む（直下を読む既存の契約テストは操作モードでないホストが前提のため分けたまま。
//! 設計 `servo-host-design.md` §14.8・#1592）。
//!
//! 写しをスクリプトなしで描くメソッド（`load_frozen`・`inspect_dom` と `screenshot` の `doc_seq`。TASK-135・`CDP-8`）の
//! fixture は `tests/fixtures/protocol/frozen/` に置く（設計 `cdp-screenshot-frozen-render.md`。直下を読む契約テストの
//! クライアントはまだこのメソッドを知らないため分ける）。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::Value;

const SCHEMA_TEXT: &str = include_str!("../../../docs/design/render-host-protocol.schema.json");
const METHODS: [&str; 6] = [
    "load",
    "screenshot",
    "visibility",
    "bounding_box",
    "set_viewport",
    "shutdown",
];
/// 操作モードのメソッド（設計 §14。fixture は `interactive/`）。
const INTERACTIVE_METHODS: [&str; 4] = ["dom_snapshot", "act", "wait", "page_cookies"];
/// 写しを描くメソッド（TASK-135・`CDP-8`。fixture は `frozen/`）。
const FROZEN_METHODS: [&str; 3] = ["load_frozen", "inspect_dom", "measure_frozen"];
/// v1 の後に足した kind（操作モードのメソッド〔設計 §14.7〕と、`inspect_dom`・`screenshot` が返す）。
const INTERACTIVE_ERROR_KINDS: [&str; 4] =
    ["invalid_state", "stale", "not_actionable", "too_large"];
const ERROR_KINDS: [&str; 8] = [
    "unsupported",
    "invalid_request",
    "invalid_params",
    "not_loaded",
    "not_found",
    "timeout",
    "load_failed",
    "internal",
];

/// 検証器が解釈するキーワード（これ以外がスキーマに現れたらテストを失敗させる）。
const SUPPORTED: [&str; 15] = [
    "not",
    "type",
    "const",
    "enum",
    "required",
    "properties",
    "additionalProperties",
    "maxLength",
    "minLength",
    "minimum",
    "maximum",
    "items",
    "maxItems",
    "minItems",
    "$ref",
];
/// 注釈として素通りさせるキーワード。
const ANNOTATIONS: [&str; 7] = [
    "$schema",
    "$id",
    "title",
    "description",
    "$comment",
    "default",
    "examples",
];

fn schema() -> Value {
    serde_json::from_str(SCHEMA_TEXT).expect("schema must be valid JSON")
}

fn def<'a>(root: &'a Value, name: &str) -> &'a Value {
    root.get("$defs")
        .and_then(|d| d.get(name))
        .unwrap_or_else(|| panic!("schema has no $defs/{name}"))
}

fn pascal(snake: &str) -> String {
    snake
        .split('_')
        .map(|p| {
            let mut c = p.chars();
            c.next()
                .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
                .unwrap_or_default()
        })
        .collect()
}

fn resolve<'a>(root: &'a Value, r: &str) -> &'a Value {
    let name = r
        .strip_prefix("#/$defs/")
        .unwrap_or_else(|| panic!("unsupported $ref: {r}"));
    def(root, name)
}

/// JSON Schema の `const` 等価性。数値は表記ではなく値で比較する（1 と 1.0・1e0 は等価）。
fn json_const_eq(c: &Value, v: &Value) -> bool {
    match (c, v) {
        (Value::Number(a), Value::Number(b)) => match (a.as_f64(), b.as_f64()) {
            (Some(x), Some(y)) => x == y,
            _ => a == b,
        },
        _ => c == v,
    }
}

/// フレーム上限（バイト）。screenshot 応答だけ専用上限を使う（設計の limits 既定値）。
fn frame_limit(direction: &str, method: Option<&str>) -> usize {
    match (direction, method) {
        ("request", Some("load_frozen")) => 11_250_348,
        ("request", _) => 65536,
        ("response", Some("screenshot")) => 25_165_824,
        ("response", Some("dom_snapshot" | "inspect_dom" | "measure_frozen")) => 12_582_912,
        ("response", _) => 1_048_576,
        ("hello", _) => 16384,
        other => panic!("direction {other:?}"),
    }
}

/// 検証器が解釈する `pattern`。正規表現は解釈せず、既知の式だけを同じ意味の判定に置き換える。
fn pattern_matches(pattern: &str, s: &str) -> bool {
    match pattern {
        "^[a-z -]{1,64}$" => {
            (1..=64).contains(&s.len())
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || b == b'-' || b == b' ')
        }
        other => panic!("unsupported pattern {other} (validator must be extended)"),
    }
}

/// 最小検証器。違反を `path: 理由` の形で `errs` に積む。
fn validate(root: &Value, sch: &Value, v: &Value, path: &str, errs: &mut Vec<String>) {
    let Some(obj) = sch.as_object() else {
        panic!("schema node at {path} is not an object");
    };
    if let Some(r) = obj.get("$ref").and_then(Value::as_str) {
        validate(root, resolve(root, r), v, path, errs);
    }
    if let Some(c) = obj.get("const")
        && !json_const_eq(c, v)
    {
        errs.push(format!("{path}: const {c} expected"));
    }
    if let Some(Value::Array(e)) = obj.get("enum")
        && !e.contains(v)
    {
        errs.push(format!("{path}: not in enum"));
    }
    if let Some(t) = obj.get("type").and_then(Value::as_str) {
        let ok = match t {
            "object" => v.is_object(),
            "array" => v.is_array(),
            "string" => v.is_string(),
            "boolean" => v.is_boolean(),
            // JSON Schema の integer は小数部ゼロの数値（1.0・1e0）も含む。
            "integer" => {
                v.is_i64()
                    || v.is_u64()
                    || v.as_f64()
                        .is_some_and(|x| x.is_finite() && x.fract() == 0.0)
            }
            "number" => v.is_number(),
            other => panic!("unsupported type {other}"),
        };
        if !ok {
            errs.push(format!("{path}: type {t} expected"));
            return;
        }
    }
    if let Some(s) = v.as_str() {
        let n = s.chars().count() as u64;
        if let Some(m) = obj.get("maxLength").and_then(Value::as_u64)
            && n > m
        {
            errs.push(format!("{path}: maxLength {m} exceeded ({n})"));
        }
        if let Some(m) = obj.get("minLength").and_then(Value::as_u64)
            && n < m
        {
            errs.push(format!("{path}: minLength {m} not met ({n})"));
        }
        if let Some(p) = obj.get("pattern").and_then(Value::as_str)
            && !pattern_matches(p, s)
        {
            errs.push(format!("{path}: pattern {p} not matched"));
        }
    }
    if let Some(x) = v.as_f64().filter(|_| v.is_number()) {
        if let Some(m) = obj.get("minimum").and_then(Value::as_f64)
            && x < m
        {
            errs.push(format!("{path}: minimum {m} violated ({x})"));
        }
        if let Some(m) = obj.get("maximum").and_then(Value::as_f64)
            && x > m
        {
            errs.push(format!("{path}: maximum {m} violated ({x})"));
        }
    }
    if let Some(a) = v.as_array() {
        if let Some(m) = obj.get("maxItems").and_then(Value::as_u64)
            && a.len() as u64 > m
        {
            errs.push(format!("{path}: maxItems {m} exceeded"));
        }
        if let Some(m) = obj.get("minItems").and_then(Value::as_u64)
            && (a.len() as u64) < m
        {
            errs.push(format!("{path}: minItems {m} not met"));
        }
        // items は prefixItems より後の要素にだけ効く（draft 2020-12）。
        let prefix = obj
            .get("prefixItems")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        for (i, e) in a.iter().enumerate() {
            if let Some(sch) = prefix.get(i).or_else(|| obj.get("items")) {
                validate(root, sch, e, &format!("{path}[{i}]"), errs);
            }
        }
    }
    if let Some(o) = v.as_object() {
        if let Some(Value::Array(req)) = obj.get("required") {
            for k in req.iter().filter_map(Value::as_str) {
                if !o.contains_key(k) {
                    errs.push(format!("{path}: missing required {k}"));
                }
            }
        }
        let props = obj.get("properties").and_then(Value::as_object);
        for (k, val) in o {
            match props.and_then(|p| p.get(k)) {
                Some(ps) => validate(root, ps, val, &format!("{path}.{k}"), errs),
                None => match obj.get("additionalProperties") {
                    Some(Value::Bool(false)) => {
                        errs.push(format!("{path}: additional property {k} not allowed"));
                    }
                    Some(s @ Value::Object(_)) => {
                        validate(root, s, val, &format!("{path}.{k}"), errs);
                    }
                    _ => {}
                },
            }
        }
    }
    if let Some(n) = obj.get("not") {
        let mut e = Vec::new();
        validate(root, n, v, path, &mut e);
        if e.is_empty() {
            errs.push(format!("{path}: matches a forbidden (not) schema"));
        }
    }
    if let Some(Value::Array(alts)) = obj.get("oneOf") {
        let matched = alts
            .iter()
            .filter(|a| {
                let mut e = Vec::new();
                validate(root, a, v, path, &mut e);
                e.is_empty()
            })
            .count();
        if matched != 1 {
            errs.push(format!(
                "{path}: oneOf matched {matched} (exactly 1 expected)"
            ));
        }
    }
}

fn check(root: &Value, def_name: &str, v: &Value) -> Vec<String> {
    let mut errs = Vec::new();
    validate(root, def(root, def_name), v, "$", &mut errs);
    errs
}

struct Fixture {
    file: String,
    v: Value,
}

impl Fixture {
    fn s(&self, k: &str) -> Option<&str> {
        self.v.get(k).and_then(Value::as_str)
    }
}

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("protocol")
}

/// スキーマが定義する全メソッド（v1 の実装済みと操作モードと写しを描くメソッド）。
fn all_methods() -> impl Iterator<Item = &'static str> {
    METHODS
        .into_iter()
        .chain(INTERACTIVE_METHODS)
        .chain(FROZEN_METHODS)
}

fn load_fixtures() -> Vec<Fixture> {
    load_fixtures_in(&fixtures_dir())
}

fn load_interactive_fixtures() -> Vec<Fixture> {
    load_fixtures_in(&fixtures_dir().join("interactive"))
}

fn load_frozen_fixtures() -> Vec<Fixture> {
    load_fixtures_in(&fixtures_dir().join("frozen"))
}

fn load_fixtures_in(dir: &Path) -> Vec<Fixture> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).expect("fixtures dir must exist") {
        let p = e.expect("dir entry").path();
        if p.extension().and_then(|x| x.to_str()) != Some("json") {
            continue;
        }
        let text = std::fs::read_to_string(&p).expect("fixture readable");
        let file = p.file_name().expect("name").to_string_lossy().into_owned();
        let v: Value = serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("{file}: fixture is not valid JSON: {e}"));
        out.push(Fixture { file, v });
    }
    out.sort_by(|a, b| a.file.cmp(&b.file));
    out
}

/// fixture のメッセージ（`message` または `raw` をパースした結果）。raw が不正 JSON なら None。
fn message(f: &Fixture) -> Option<Value> {
    match (f.v.get("message"), f.s("raw")) {
        (Some(m), None) => Some(m.clone()),
        (None, Some(r)) => serde_json::from_str(r).ok(),
        _ => panic!("{}: exactly one of message / raw is required", f.file),
    }
}

/// fixture 1 件をスキーマで検証して違反一覧を返す。
fn violations(root: &Value, f: &Fixture) -> Vec<String> {
    let Some(m) = message(f) else {
        return vec!["$: not parseable as JSON".to_string()];
    };
    let dir = f
        .s("direction")
        .unwrap_or_else(|| panic!("{}: direction", f.file));
    let method = f.s("method");
    match dir {
        "hello" => check(root, "HelloEvent", &m),
        "request" => {
            let mut errs = check(root, "Request", &m);
            let mm = m.get("method").and_then(Value::as_str);
            if let Some(name) = method {
                assert_eq!(mm, Some(name), "{}: method mismatch", f.file);
            }
            if let Some(name) = mm.filter(|n| all_methods().any(|m| m == *n)) {
                // params 省略は空オブジェクトとして照合する（必須項目は省略でも強制する）。
                let empty = Value::Object(serde_json::Map::new());
                let p = m.get("params").unwrap_or(&empty);
                let d = format!("{}Params", pascal(name));
                errs.extend(check(root, &d, p));
            }
            errs
        }
        "response" => {
            let mut errs = check(root, "Response", &m);
            if let (Some(name), Some(r)) = (method, m.get("result")) {
                errs.extend(check(root, &format!("{}Result", pascal(name)), r));
            }
            errs
        }
        other => panic!("{}: unknown direction {other}", f.file),
    }
}

#[test]
fn plug1_schema_uses_only_supported_keywords() {
    fn walk(root: &Value, node: &Value, path: &str) {
        let obj = node
            .as_object()
            .unwrap_or_else(|| panic!("{path}: schema node must be an object"));
        for (k, v) in obj {
            let p = format!("{path}/{k}");
            match k.as_str() {
                "$defs" | "properties" => {
                    for (n, s) in v.as_object().unwrap_or_else(|| panic!("{p}: map")) {
                        walk(root, s, &format!("{p}/{n}"));
                    }
                }
                "items" => walk(root, v, &p),
                "additionalProperties" => {
                    if v.is_object() {
                        walk(root, v, &p);
                    }
                }
                "not" => walk(root, v, &p),
                "pattern" => {
                    pattern_matches(v.as_str().expect("pattern string"), "");
                }
                "oneOf" | "prefixItems" => {
                    for (i, s) in v.as_array().expect("array").iter().enumerate() {
                        walk(root, s, &format!("{p}/{i}"));
                    }
                }
                "$ref" => {
                    let r = v.as_str().expect("$ref string");
                    resolve(root, r);
                }
                k if SUPPORTED.contains(&k) || ANNOTATIONS.contains(&k) => {}
                other => panic!("{p}: unsupported keyword {other} (validator must be extended)"),
            }
        }
    }
    let root = schema();
    walk(&root, &root, "#");
}

#[test]
fn plug1_fixtures_match_schema() {
    let root = schema();
    let mut fixtures = load_fixtures();
    fixtures.extend(load_interactive_fixtures());
    fixtures.extend(load_frozen_fixtures());
    assert!(!fixtures.is_empty(), "no fixtures found");
    for f in &fixtures {
        let errs = violations(&root, f);
        match f
            .s("expect")
            .unwrap_or_else(|| panic!("{}: expect", f.file))
        {
            "valid" => assert!(
                errs.is_empty(),
                "{}: expected valid but got {errs:?}",
                f.file
            ),
            "invalid" => assert!(!errs.is_empty(), "{}: expected invalid but valid", f.file),
            other => panic!("{}: bad expect {other}", f.file),
        }
        if f.s("expected_host_action").is_some() {
            assert_eq!(
                f.s("expected_host_action"),
                Some("close_connection"),
                "{}: unknown expected_host_action",
                f.file
            );
            assert!(
                f.v.get("expected_response").is_none(),
                "{}: expected_host_action excludes expected_response",
                f.file
            );
        }
        if let Some(er) = f.v.get("expected_response") {
            let e = check(&root, "Response", er);
            assert!(e.is_empty(), "{}: expected_response invalid: {e:?}", f.file);
            assert!(
                er.get("error").is_some(),
                "{}: expected_response must be an error",
                f.file
            );
        }
    }
    eprintln!("checked {} fixtures", fixtures.len());
}

#[test]
fn plug1_fixture_coverage() {
    let fixtures = load_fixtures();
    assert!(fixtures.len() >= 40, "too few fixtures: {}", fixtures.len());
    let find = |dir: &str, method: &str, expect: &str| {
        fixtures.iter().any(|f| {
            f.s("direction") == Some(dir)
                && f.s("expect") == Some(expect)
                && f.s("method") == Some(method)
        })
    };
    for m in METHODS {
        assert!(find("request", m, "valid"), "no valid request for {m}");
        assert!(find("response", m, "valid"), "no valid result for {m}");
    }
    let kinds: BTreeSet<&str> = fixtures
        .iter()
        .filter_map(|f| f.v.get("message")?.get("error")?.get("kind")?.as_str())
        .collect();
    for k in ERROR_KINDS {
        assert!(kinds.contains(k), "error kind {k} is not covered");
    }
    let by = |name: &str| {
        fixtures
            .iter()
            .find(|f| f.file == name)
            .unwrap_or_else(|| panic!("missing fixture {name}"))
    };
    let unk = by("request-unknown-method.json");
    assert_eq!(unk.v["expected_response"]["error"]["kind"], "unsupported");
    assert_eq!(
        by("response-load-unknown-field.json").s("expect"),
        Some("valid")
    );
    assert_eq!(
        by("request-load-unknown-param.json").s("expect"),
        Some("invalid")
    );
    // 有効な id を導出できない要求には、無関係な id の応答を返さず接続を閉じる。
    for n in [
        "request-id-negative.json",
        "request-id-string.json",
        "request-truncated-json.json",
    ] {
        assert_eq!(
            by(n).s("expected_host_action"),
            Some("close_connection"),
            "{n}"
        );
    }
    // id が有効な不正 load には同じ id で invalid_params を返す。
    let frac = by("request-load-timeout-fractional.json");
    assert_eq!(frac.v["expected_response"]["id"], 1);
    assert_eq!(
        frac.v["expected_response"]["error"]["kind"],
        "invalid_params"
    );
    for n in [
        "request-load-no-params.json",
        "request-visibility-no-params.json",
        "request-bounding-box-no-params.json",
    ] {
        assert_eq!(by(n).s("expect"), Some("invalid"), "{n}");
    }
    assert_eq!(by("request-shutdown-ok.json").s("expect"), Some("valid"));
    assert_eq!(
        by("request-screenshot-no-params.json").s("expect"),
        Some("valid")
    );
    assert_eq!(
        by("response-result-null-error.json").s("expect"),
        Some("invalid")
    );
    assert_eq!(
        by("response-error-and-bad-result.json").s("expect"),
        Some("invalid")
    );
    // 数値表記の揺れ: 小数部ゼロは整数として有効、小数部ありは無効。
    for (n, e) in [
        ("request-id-float-notation.json", "valid"),
        ("request-load-timeout-float-notation.json", "valid"),
        ("request-load-timeout-fractional.json", "invalid"),
    ] {
        assert_eq!(by(n).s("expect"), Some(e), "{n}");
    }
    assert!(
        fixtures.iter().any(|f| f.s("raw").is_some()),
        "no raw fixture"
    );
}

#[test]
fn sec2_params_have_no_identity_surface() {
    const FORBIDDEN: [&str; 16] = [
        "user_agent",
        "useragent",
        "ua",
        "header",
        "cookie",
        "locale",
        "lang",
        "timezone",
        "tz",
        "tls",
        "proxy",
        "viewport",
        "screen",
        "width",
        "height",
        "device_scale",
    ];
    let root = schema();
    let defs = root["$defs"].as_object().expect("$defs");
    // 要求の中に入れ子で現れる定義（操作モード）も、閉じていて識別面を持たないことを確かめる。
    const NESTED_REQUEST_DEFS: [&str; 7] = [
        "PageRef",
        "ActExpect",
        "ClickAction",
        "FillAction",
        "SelectAction",
        "PressAction",
        "LoadCompleteCondition",
    ];
    let mut seen = 0;
    for (name, d) in defs
        .iter()
        .filter(|(n, _)| n.ends_with("Params") || NESTED_REQUEST_DEFS.contains(&n.as_str()))
    {
        if name.ends_with("Params") {
            seen += 1;
        }
        assert_eq!(
            d["additionalProperties"],
            Value::Bool(false),
            "{name} must be closed"
        );
        if let Some(props) = d.get("properties").and_then(Value::as_object) {
            // 例外は set_viewport の width・height だけ（RENDER-8・TASK-133・MS-12）。他のキーは同じ検査に通す。
            if name == "SetViewportParams" {
                let keys: BTreeSet<&str> = props.keys().map(String::as_str).collect();
                assert_eq!(keys, BTreeSet::from(["width", "height"]), "{name}");
                assert_eq!(d["required"], serde_json::json!(["width", "height"]));
                for k in ["width", "height"] {
                    assert_eq!(props[k]["minimum"], 1, "{name}.{k}");
                    assert_eq!(props[k]["maximum"], 16384, "{name}.{k}");
                }
                continue;
            }
            for p in props.keys() {
                let l = p.to_lowercase();
                for bad in FORBIDDEN {
                    assert!(
                        !l.contains(bad),
                        "{name}.{p} looks like identity surface ({bad})"
                    );
                }
            }
        }
    }
    assert_eq!(
        seen,
        all_methods().count(),
        "unexpected number of *Params defs"
    );
    for n in NESTED_REQUEST_DEFS {
        assert!(defs.contains_key(n), "schema has no $defs/{n}");
    }
}

#[test]
fn repair4_result_defs_allow_unknown_fields() {
    let root = schema();
    let mut names: Vec<String> = all_methods()
        .map(|m| format!("{}Result", pascal(m)))
        .collect();
    names.extend(
        [
            "Error",
            "Hello",
            "HelloLimits",
            "HelloEvent",
            "ResultResponse",
            "ErrorResponse",
            "PageInfo",
            "InspectedElement",
        ]
        .map(String::from),
    );
    for n in names {
        let ap = def(&root, &n).get("additionalProperties");
        assert!(
            matches!(ap, None | Some(Value::Bool(true))),
            "{n} must allow unknown fields, got {ap:?}"
        );
    }
}

#[test]
fn plug1_limits_defaults_are_consistent() {
    let root = schema();
    let lim = &def(&root, "HelloLimits")["properties"];
    let expect: [(&str, u64); 24] = [
        ("request_frame_bytes", 65536),
        ("response_frame_bytes", 1_048_576),
        ("hello_frame_bytes", 16384),
        ("screenshot_frame_bytes", 25_165_824),
        ("url_bytes", 2048),
        ("selector_bytes", 1024),
        ("error_message_bytes", 512),
        ("max_in_flight", 1),
        ("handshake_timeout_ms", 10000),
        ("load_timeout_default_ms", 30000),
        ("load_timeout_max_ms", 60000),
        ("screenshot_timeout_ms", 20000),
        ("query_timeout_ms", 5000),
        ("shutdown_grace_ms", 3000),
        ("dom_snapshot_html_bytes", 8_388_608),
        ("dom_snapshot_frame_bytes", 12_582_912),
        ("dom_snapshot_timeout_ms", 30000),
        ("act_timeout_ms", 10000),
        ("wait_timeout_max_ms", 60000),
        ("fill_text_bytes", 8192),
        ("load_frozen_html_bytes", 8_388_608),
        ("load_frozen_frame_bytes", 11_250_348),
        ("inspect_dom_frame_bytes", 12_582_912),
        ("inspect_dom_timeout_ms", 30000),
    ];
    for (k, v) in expect {
        assert_eq!(lim[k]["default"].as_u64(), Some(v), "limit {k}");
    }
    let d = |name: &str, p: &str, k: &str| def(&root, name)["properties"][p][k].as_u64();
    assert_eq!(d("LoadParams", "url", "maxLength"), Some(2048));
    assert_eq!(d("VisibilityParams", "selector", "maxLength"), Some(1024));
    assert_eq!(d("BoundingBoxParams", "selector", "maxLength"), Some(1024));
    assert_eq!(d("Error", "message", "maxLength"), Some(512));
    assert_eq!(d("LoadParams", "timeout_ms", "maximum"), Some(60000));
    assert_eq!(d("LoadParams", "timeout_ms", "default"), Some(30000));
    assert_eq!(
        d("ScreenshotResult", "data_base64", "maxLength"),
        Some(25_165_824)
    );
    // 操作モード（設計 §14.6）。スキーマの上限と申告の既定値を揃える。
    assert_eq!(d("DomSnapshotResult", "html", "maxLength"), Some(8_388_608));
    assert_eq!(d("FillAction", "text", "maxLength"), Some(8192));
    assert_eq!(d("WaitParams", "timeout_ms", "maximum"), Some(60000));
    assert_eq!(d("ActParams", "node", "maximum"), Some(199_999));
    // 写しを描くメソッド（TASK-135）。html は復号後 8 MiB の base64 の長さ、フレームはそれと要求の上限の和。
    let b64 = 8_388_608_u64.div_ceil(3) * 4;
    assert_eq!(d("LoadFrozenParams", "html", "maxLength"), Some(b64));
    assert_eq!(
        lim["load_frozen_frame_bytes"]["default"].as_u64(),
        Some(b64 + 65536)
    );
    assert_eq!(d("InspectDomResult", "elements", "maxItems"), Some(200_000));
}

/// 写しを描くメソッド（TASK-135・`CDP-8`）の fixture の網羅。メソッドごとの正常・不正な要求と正常な結果、
/// `screenshot` の `doc_seq` の正常・不正な要求、`invalid_state`・`stale` の応答を `frozen/` に揃える。
#[test]
fn cdp8_frozen_fixture_coverage() {
    let fixtures = load_frozen_fixtures();
    let find = |dir: &str, method: &str, expect: &str| {
        fixtures.iter().any(|f| {
            f.s("direction") == Some(dir)
                && f.s("expect") == Some(expect)
                && f.s("method") == Some(method)
                && (method != "screenshot" || f.v.pointer("/message/params/doc_seq").is_some())
        })
    };
    for m in FROZEN_METHODS.into_iter().chain(["screenshot"]) {
        assert!(find("request", m, "valid"), "no valid request for {m}");
        assert!(find("request", m, "invalid"), "no invalid request for {m}");
    }
    for m in FROZEN_METHODS {
        assert!(find("response", m, "valid"), "no valid result for {m}");
    }
    let kinds: BTreeSet<&str> = fixtures
        .iter()
        .filter_map(|f| f.v.get("message")?.get("error")?.get("kind")?.as_str())
        .collect();
    for k in ["invalid_state", "stale"] {
        assert!(kinds.contains(k), "error kind {k} is not covered");
    }
    let others: BTreeSet<String> = load_fixtures()
        .into_iter()
        .chain(load_interactive_fixtures())
        .map(|f| f.file)
        .collect();
    for f in &fixtures {
        assert!(!others.contains(&f.file), "{}: duplicated", f.file);
    }
}

/// 操作モード（TASK-121・`RENDER-10`・`RENDER-11`）の fixture の網羅。メソッドごとの正常な要求・結果と、
/// 操作モードだけが返す kind を `interactive/` に揃える。
#[test]
fn render10_interactive_fixture_coverage() {
    let fixtures = load_interactive_fixtures();
    let find = |dir: &str, method: &str, expect: &str| {
        fixtures.iter().any(|f| {
            f.s("direction") == Some(dir)
                && f.s("expect") == Some(expect)
                && f.s("method") == Some(method)
        })
    };
    for m in INTERACTIVE_METHODS {
        assert!(find("request", m, "valid"), "no valid request for {m}");
        assert!(find("request", m, "invalid"), "no invalid request for {m}");
        assert!(find("response", m, "valid"), "no valid result for {m}");
    }
    let kinds: BTreeSet<&str> = fixtures
        .iter()
        .filter_map(|f| f.v.get("message")?.get("error")?.get("kind")?.as_str())
        .collect();
    for k in INTERACTIVE_ERROR_KINDS {
        assert!(kinds.contains(k), "error kind {k} is not covered");
    }
    // 直下の fixture と名前が重ならない（実装時に直下へ移すため）。
    let top: BTreeSet<String> = load_fixtures().into_iter().map(|f| f.file).collect();
    for f in &fixtures {
        assert!(
            !top.contains(&f.file),
            "{}: duplicated in both dirs",
            f.file
        );
    }
}

/// Error.kind の列挙が、v1 の kind と操作モードの kind の和に一致する。
#[test]
fn plug1_error_kind_enum_matches_lists() {
    let root = schema();
    let got: BTreeSet<String> = def(&root, "Error")["properties"]["kind"]["enum"]
        .as_array()
        .expect("kind enum")
        .iter()
        .map(|v| v.as_str().expect("kind string").to_owned())
        .collect();
    let want: BTreeSet<String> = ERROR_KINDS
        .iter()
        .chain(INTERACTIVE_ERROR_KINDS.iter())
        .map(|k| (*k).to_owned())
        .collect();
    assert_eq!(got, want);
}

#[test]
fn plug1_fixture_messages_fit_frame_limits() {
    for f in load_fixtures()
        .into_iter()
        .chain(load_interactive_fixtures())
        .chain(load_frozen_fixtures())
    {
        let Some(m) = message(&f) else { continue };
        let limit = frame_limit(f.s("direction").unwrap_or("?"), f.s("method"));
        let len = serde_json::to_string(&m).expect("serialize").len();
        assert!(len <= limit, "{}: {len} bytes exceeds {limit}", f.file);
    }
}

#[test]
fn plug1_method_defs_are_paired() {
    let root = schema();
    let defs = root["$defs"].as_object().expect("$defs");
    for suffix in ["Params", "Result"] {
        let got: BTreeSet<String> = defs
            .keys()
            .filter(|k| k.ends_with(suffix) && k.as_str() != "ResultResponse")
            .cloned()
            .collect();
        let want: BTreeSet<String> = all_methods()
            .map(|m| format!("{}{suffix}", pascal(m)))
            .collect();
        assert_eq!(got, want, "*{suffix} defs must match the method list");
    }
}

#[test]
fn plug1_screenshot_response_uses_dedicated_frame_limit() {
    // 2 MiB の正常な screenshot 応答は通常の 1 MiB 上限を超えるが、専用の 24 MiB 上限には収まる。
    let data = "A".repeat(2 * 1024 * 1024);
    let m = serde_json::json!({
        "v": 1, "id": 3,
        "result": {"format": "png", "width": 1280, "height": 800, "data_base64": data}
    });
    let root = schema();
    let mut errs = Vec::new();
    validate(&root, &root["$defs"]["Response"], &m, "$", &mut errs);
    assert!(errs.is_empty(), "{errs:?}");
    let len = serde_json::to_string(&m).expect("serialize").len();
    assert!(len > frame_limit("response", Some("load")));
    assert!(len <= frame_limit("response", Some("screenshot")));
}
