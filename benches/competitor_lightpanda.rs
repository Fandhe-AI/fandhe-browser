//! Lightpanda 比較ベンチ本体（TASK-84。TASK-84.1・TASK-84.2・TASK-84.4・TASK-84.5）。
//! `docs/spec/03-poc/browser-landscape-2026`（PoC-13）の Node.js 計測を移植し、Lightpanda と fandhe-browser を対象に
//! バイナリサイズ（`PERF-1`）・cold start（`PERF-3`）・アイドル RSS（`PERF-6`）・MCP トークン削減率（`AISNAP-1`）を計測する。
//! `cargo bench -p fandhe-browser-cli --bench competitor_lightpanda` で実行し、結果 JSON を stdout へ出す（出力は英語）。
//!
//! 環境変数（対象ごとに `LIGHTPANDA_` / `FANDHE_BROWSER_` 接頭辞）:
//! - `<PREFIX>_BIN`: 実行ファイルパス。未設定の対象は panic せず理由を stderr へ出して skip する（CI は fandhe 側を渡さない）
//! - `<PREFIX>_SERVE_ARGS`: cold start / RSS の起動引数（空白区切り・`{port}` 展開。既定は `serve --port {port} --log-level error` 相当）
//! - `<PREFIX>_MCP_ARGS`: MCP トークン計測の引数（既定 `mcp`）
//! - `COMPETITOR_BENCH_TRIALS`: 試行回数（既定 5・上限 20。不正値は JSON を出さず終了コード `1`。[`trial_count`]）
//! - `CHROMIUM_IDLE_RSS_KB`: `PERF-6` の基準値（Chromium のプロセスツリー全体の RSS。KB の正整数・上限 104,857,600）。未設定なら
//!   `"perf6"` は `"skipped"`（実測せず数値を仮定しない。`REPAIR-3`）、不正値は計測せず終了コード `1`（[`chromium_baseline_kb`]）
//!
//! `"perf6"` は `idleRssKb` と基準値を `PERF-6`（Chromium 比 85% 以上削減。`support::PERF6_TARGET_PCT`）と比べる（`support::perf6_comparison`）。
//! unix はプロセスツリー全体の RSS 合計だが、windows は `tasklist` で直接の子しか読めず範囲が食い違うため `"unsupported"`（TASK-84.5）。
//! `AISNAP-1` の `goto` は SSRF・TOCTOU を避け、本ベンチが `127.0.0.1` で起動する静的サーバー（`measure::FixtureServer`）の自作 fixture
//! （`support::FIXTURE_TABLE` の 5 類型。PoC-13 との対応は `support::FIXTURE_KINDS`）だけを渡す。対象プロセス自身の通信は保証外。成功判定は
//! `support::FIXTURE_MARKERS`（`<h1>` が `html`・`tree` の両方に含まれる。`tree` 側は WAI-ARIA 前提で実機未確認）。
//! 終了コード: `Outcome::Error` があれば `1`、`Skipped`・`Unsupported` のみなら `0`（`"below_target"` は計測結果で失敗ではない）。
//! 外部依存は `std` のみ。計測ロジックは `measure.rs`、結合テストは `measure_tests.rs`（`#[path]` 取り込み・`harness = false`）に置く。

#[path = "competitor_lightpanda/measure.rs"]
mod measure;
#[path = "competitor_lightpanda/support.rs"]
mod support;

use std::path::PathBuf;

use measure::Target;

/// 試行回数の既定値・上限（無制限ループ・無制限プロセス起動を避ける。
/// coding-rust.md「長さ・件数を上限検証」）。
const DEFAULT_TRIALS: usize = 5;
const MAX_TRIALS: usize = 20;

/// `CHROMIUM_IDLE_RSS_KB`（外部入力）に許す上限（100GiB 相当。
/// coding-rust.md「長さ・件数を上限検証してからアロケーションに使う」の
/// 精神を数値入力にも適用。TASK-84.2）。
const MAX_CHROMIUM_IDLE_RSS_KB: u64 = 104_857_600;

/// `<PREFIX>_SERVE_ARGS` / `<PREFIX>_MCP_ARGS`（外部入力）に許す上限。
/// `split_args` へ渡す前にバイト数・分割後の引数個数を検証し、巨大な
/// 環境変数によるメモリ過剰消費を防ぐ。
const MAX_ARGS_ENV_BYTES: usize = 4 * 1024;
const MAX_ARGS_COUNT: usize = 64;

/// `<PREFIX>_SERVE_ARGS` / `<PREFIX>_MCP_ARGS` を読み取り、上限検証してから
/// `split_args` へ渡す（外部入力。coding-rust.md「長さ・件数を上限検証」）。
fn args_from_env(env_prefix: &str, var_suffix: &str, default: &str) -> Result<Vec<String>, String> {
    let var_name = format!("{env_prefix}_{var_suffix}");
    let raw = std::env::var_os(&var_name);
    support::parse_args_env_value(
        &var_name,
        raw.as_deref(),
        default,
        MAX_ARGS_ENV_BYTES,
        MAX_ARGS_COUNT,
    )
}

/// `<PREFIX>_BIN` を読み取り、[`support::resolve_bin_value`]（純粋関数。
/// 単体テストは `support.rs` 側に置く）へ委譲する薄いラッパー。
fn resolve_bin_env(env_prefix: &str) -> (Option<PathBuf>, Option<String>) {
    let var_name = format!("{env_prefix}_BIN");
    let raw = std::env::var_os(&var_name);
    support::resolve_bin_value(&var_name, raw.as_deref())
}

impl Target {
    /// 環境変数から 1 対象分の設定を構築する（`measure::Target` の唯一の
    /// コンストラクタ。テスト側は対象バイナリを模したローカルプロセス用に
    /// フィールドを直接組み立てるため、この関数を経由しない）。
    fn from_env(
        name: &'static str,
        env_prefix: &str,
        default_serve: &str,
        default_mcp: &str,
    ) -> Self {
        let (bin, bin_error) = resolve_bin_env(env_prefix);
        let serve_args = args_from_env(env_prefix, "SERVE_ARGS", default_serve);
        let mcp_args = args_from_env(env_prefix, "MCP_ARGS", default_mcp);
        let serve_args_error = serve_args.as_ref().err().cloned();
        let mcp_args_error = mcp_args.as_ref().err().cloned();
        Self {
            name,
            bin,
            bin_error,
            serve_args: serve_args.unwrap_or_default(),
            mcp_args: mcp_args.unwrap_or_default(),
            serve_args_error,
            mcp_args_error,
        }
    }
}

/// 試行回数を環境変数から読み取る（`COMPETITOR_BENCH_TRIALS`）。
///
/// 未設定なら [`DEFAULT_TRIALS`]。範囲外・不正値は黙って既定値へ
/// フォールバックせず `Err` にする（[`support::parse_trial_count`]
/// 参照。誤設定に気づけないまま意図しない試行回数で計測しないことが、
/// 「外部入力を fail-closed に扱う」（coding-rust.md）の趣旨に合う）。
fn trial_count() -> Result<usize, String> {
    support::parse_trial_count(
        std::env::var_os("COMPETITOR_BENCH_TRIALS").as_deref(),
        DEFAULT_TRIALS,
        MAX_TRIALS,
    )
}

/// `CHROMIUM_IDLE_RSS_KB` を環境変数から読み取る（`PERF-6` 比較の基準値。
/// TASK-84.2）。
///
/// 未設定なら `Ok(None)`（`measure::run_all` が各対象の `"perf6"` を
/// `skipped` にする）。不正値（非 UTF-8・非数値・`0`・上限超過）は
/// [`trial_count`] と同じ fail-closed 方針で `Err` にする（推奨する実測対象:
/// レンダリング無効の fandhe-browser と比較する Chromium ヘッドレス
/// 1 インスタンスのプロセスツリー全体のアイドル RSS。参考値は PoC-1 の
/// 約 79.4MB〔約 81306 KB〕。判断記録: `docs/design/perf-6-decision.md`）。
fn chromium_baseline_kb() -> Result<Option<u64>, String> {
    support::parse_chromium_baseline_kb(
        std::env::var_os("CHROMIUM_IDLE_RSS_KB").as_deref(),
        MAX_CHROMIUM_IDLE_RSS_KB,
    )
}

fn main() -> std::process::ExitCode {
    let trials = match trial_count() {
        Ok(trials) => trials,
        Err(e) => {
            // 計測を一切試みる前の設定エラーであり、`measure::run_all` が
            // 生成する計測結果 JSON の対象がない。モジュールドキュメントの
            // 終了コード契約（計測結果 JSON を伴う 0/1）とは別に、起動時の
            // 設定エラーとして stderr へ出し非ゼロで終了する。
            eprintln!("competitor_lightpanda: invalid configuration: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let chromium_idle_rss_kb = match chromium_baseline_kb() {
        Ok(v) => v,
        Err(e) => {
            // trial_count と同じ契約: 計測を一切試みる前の設定エラーとして
            // JSON を出さず非ゼロで終了する（record.sh 側が「不正な基準値では
            // 履歴を汚さない」ことをこの終了コードで判定する。TASK-84.2）。
            eprintln!("competitor_lightpanda: invalid configuration: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let targets = [
        Target::from_env(
            "lightpanda",
            "LIGHTPANDA",
            "serve --port {port} --log-level error",
            "mcp",
        ),
        Target::from_env(
            "fandhe-browser",
            "FANDHE_BROWSER",
            "serve --port {port}",
            "mcp",
        ),
    ];

    let (body, exit_code) = measure::run_all(&targets, trials, chromium_idle_rss_kb);

    // 終了コードを決める前に必ず JSON を出力する（モジュールドキュメントの
    // 終了コード契約参照。呼び出し側が失敗時も結果 JSON を取得できるようにする）。
    print!("{body}");

    std::process::ExitCode::from(exit_code)
}
