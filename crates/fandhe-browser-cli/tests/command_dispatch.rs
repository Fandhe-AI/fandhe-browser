//! サブコマンドディスパッチの実バイナリ結合テスト（TASK-47.1・Issue #282・`CLI-1`・MS-5）。
//!
//! 未登録コマンドは usage エラー（終了コード 2）でサーバーを起動せず、`--help` は
//! 終了コード 0 で usage を stdout に出すことを確かめる。回帰でサーバーが起動しても実環境の
//! プロファイルへ書かないよう子の `HOME` 等を一時ディレクトリへ差し替え、締め切り付きで待機する。

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(60);

struct Outcome {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn run(tag: &str, args: &[&str]) -> Outcome {
    run_with_config(tag, args, None)
}

/// `config` を設定ファイルとして書き、`FANDHE_BROWSER_CONFIG` で渡して起動する。
fn run_with_config(tag: &str, args: &[&str], config: Option<&str>) -> Outcome {
    run_with_host(tag, args, config, None)
}

/// `render_host` があれば `FANDHE_BROWSER_RENDER_HOST` で渡し、なければ外して起動する。
fn run_with_host(
    tag: &str,
    args: &[&str],
    config: Option<&str>,
    render_host: Option<&std::path::Path>,
) -> Outcome {
    let home: PathBuf =
        std::env::temp_dir().join(format!("fandhe-cli-dispatch-{}-{tag}", std::process::id()));
    std::fs::create_dir_all(&home).expect("home dir can be created");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fandhe-browser"));
    match config {
        Some(content) => {
            let file = home.join("fandhe-browser.toml");
            std::fs::write(&file, content).expect("config file can be written");
            cmd.env("FANDHE_BROWSER_CONFIG", &file);
        }
        None => {
            cmd.env_remove("FANDHE_BROWSER_CONFIG");
        }
    }
    match render_host {
        Some(host) => {
            cmd.env("FANDHE_BROWSER_RENDER_HOST", host);
        }
        None => {
            cmd.env_remove("FANDHE_BROWSER_RENDER_HOST");
        }
    }
    let mut child = cmd
        .args(args)
        .env("HOME", &home)
        .env("XDG_DATA_HOME", &home)
        .env("LOCALAPPDATA", &home)
        .env("APPDATA", &home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("binary can be spawned");
    let start = Instant::now();
    loop {
        match child.try_wait().expect("try_wait works") {
            Some(_) => break,
            None if start.elapsed() > DEADLINE => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_dir_all(&home);
                panic!("binary did not exit within {DEADLINE:?} (server may have started)");
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    let output = child.wait_with_output().expect("output can be collected");
    let _ = std::fs::remove_dir_all(&home);
    Outcome {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

#[test]
fn cli1_unknown_subcommand_exits_with_usage_error() {
    let out = run("unknown", &["definitely-not-a-command"]);
    assert_eq!(out.code, Some(2), "stderr: {}", out.stderr);
    assert_eq!(
        out.stderr.trim(),
        "error: unknown command 'definitely-not-a-command'; run 'fandhe-browser --help' for usage"
    );
    assert!(!out.stderr.contains("DevTools listening"));
}

#[test]
fn cli1_help_flag_prints_usage_and_exits_zero() {
    let out = run("help", &["--help"]);
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert!(
        out.stdout.starts_with("Usage: fandhe-browser"),
        "stdout: {}",
        out.stdout
    );
    assert!(!out.stderr.contains("DevTools listening"));
}

#[test]
fn cli1_version_flags_print_version_and_exit_zero() {
    let expected = format!("fandhe-browser {}\n", env!("CARGO_PKG_VERSION"));
    for (tag, flag) in [("version-long", "--version"), ("version-short", "-V")] {
        let out = run(tag, &[flag]);
        assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
        assert_eq!(out.stdout, expected);
        assert_eq!(out.stderr, "");
        assert!(!out.stderr.contains("DevTools listening"));
    }
}

#[test]
fn cli1_version_after_command_is_unknown_option() {
    let out = run("launch-version", &["launch", "--version"]);
    assert_eq!(out.code, Some(2), "stderr: {}", out.stderr);
    assert_eq!(
        out.stderr.trim(),
        "error: unknown option '--version'; run 'fandhe-browser --help' for usage"
    );
}

#[test]
fn cli1_launch_with_extra_argument_exits_with_usage_error() {
    let out = run("launch-extra", &["launch", "extra"]);
    assert_eq!(out.code, Some(2), "stderr: {}", out.stderr);
    assert_eq!(
        out.stderr.trim(),
        "error: unexpected argument 'extra'; run 'fandhe-browser --help' for usage"
    );
    assert!(!out.stderr.contains("DevTools listening"));
}

#[test]
fn cli1_launch_with_unknown_option_exits_with_usage_error() {
    let out = run("launch-bogus", &["launch", "--bogus"]);
    assert_eq!(out.code, Some(2), "stderr: {}", out.stderr);
    assert_eq!(
        out.stderr.trim(),
        "error: unknown option '--bogus'; run 'fandhe-browser --help' for usage"
    );
}

const UNBUNDLED_ENGINE_CONFIG: &str = "[js]\nengine = \"quickjs\"\n";

#[test]
fn cli1_launch_startup_failure_returns_error() {
    let out = run_with_config("launch-fail", &["launch"], Some(UNBUNDLED_ENGINE_CONFIG));
    assert_eq!(out.code, Some(1), "stderr: {}", out.stderr);
    assert!(out.stderr.contains("\"quickjs\""), "stderr: {}", out.stderr);
    assert!(!out.stderr.contains("DevTools listening"));
}

#[test]
fn cli1_launch_and_no_args_share_startup_path() {
    let launch = run_with_config("same-launch", &["launch"], Some(UNBUNDLED_ENGINE_CONFIG));
    let bare = run_with_config("same-bare", &[], Some(UNBUNDLED_ENGINE_CONFIG));
    assert_eq!(launch.code, bare.code);
    assert_eq!(launch.stderr, bare.stderr);
}

#[test]
fn cli1_navigate_without_url_exits_with_usage_error() {
    let out = run("nav-missing", &["navigate"]);
    assert_eq!(out.code, Some(2), "stderr: {}", out.stderr);
    assert_eq!(
        out.stderr.trim(),
        "error: missing required argument 'URL'; run 'fandhe-browser --help' for usage"
    );
    assert!(!out.stderr.contains("DevTools listening"));
}

#[test]
fn cli1_navigate_invalid_url_exits_with_error() {
    let out = run("nav-invalid", &["navigate", "not-a-url"]);
    assert_eq!(out.code, Some(1), "stderr: {}", out.stderr);
    assert_eq!(out.stderr.trim(), "error: invalid URL");
    assert!(out.stdout.is_empty());
    assert!(!out.stderr.contains("DevTools listening"));
}

#[test]
fn cli1_navigate_rejects_loopback_by_default() {
    let out = run("nav-loopback", &["navigate", "http://127.0.0.1:9/"]);
    assert_eq!(out.code, Some(1), "stderr: {}", out.stderr);
    assert!(out.stderr.contains("not allowed"), "stderr: {}", out.stderr);
    assert!(out.stdout.is_empty());
}

#[test]
fn cli1_query_without_arguments_exits_with_usage_error() {
    let out = run("query-none", &["query"]);
    assert_eq!(out.code, Some(2), "stderr: {}", out.stderr);
    assert_eq!(
        out.stderr.trim(),
        "error: missing required argument 'URL'; run 'fandhe-browser --help' for usage"
    );
    assert!(!out.stderr.contains("DevTools listening"));
}

#[test]
fn cli1_query_without_selector_exits_with_usage_error() {
    let out = run("query-nosel", &["query", "https://a.example/"]);
    assert_eq!(out.code, Some(2), "stderr: {}", out.stderr);
    assert_eq!(
        out.stderr.trim(),
        "error: missing required argument 'SELECTOR'; run 'fandhe-browser --help' for usage"
    );
}

#[test]
fn cli1_query_conflicting_options_exit_with_usage_error() {
    let out = run(
        "query-conflict",
        &[
            "query",
            "--all",
            "--attr",
            "href",
            "https://a.example/",
            "a",
        ],
    );
    assert_eq!(out.code, Some(2), "stderr: {}", out.stderr);
    assert_eq!(
        out.stderr.trim(),
        "error: options '--all' and '--attr' cannot be used together; run 'fandhe-browser --help' for usage"
    );
}

#[test]
fn cli1_query_unknown_option_exits_with_usage_error() {
    let out = run(
        "query-bogus",
        &["query", "--bogus", "https://a.example/", "a"],
    );
    assert_eq!(out.code, Some(2), "stderr: {}", out.stderr);
    assert_eq!(
        out.stderr.trim(),
        "error: unknown option '--bogus'; run 'fandhe-browser --help' for usage"
    );
}

#[test]
fn cli1_query_invalid_url_exits_with_error() {
    let out = run("query-invalid", &["query", "not-a-url", "h1"]);
    assert_eq!(out.code, Some(1), "stderr: {}", out.stderr);
    assert_eq!(out.stderr.trim(), "error: invalid URL");
    assert!(out.stdout.is_empty());
}

#[test]
fn cli1_query_rejects_loopback_by_default() {
    let out = run("query-loopback", &["query", "http://127.0.0.1:9/", "h1"]);
    assert_eq!(out.code, Some(1), "stderr: {}", out.stderr);
    assert!(out.stderr.contains("not allowed"), "stderr: {}", out.stderr);
    assert!(out.stdout.is_empty());
}
/// screenshot 用の出力先ディレクトリ（テストごとに作り、`Drop` で削除する）。
struct OutDir(PathBuf);

impl OutDir {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("fandhe-cli-shot-{}-{tag}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("out dir can be created");
        Self(dir)
    }

    fn file(&self, name: &str) -> String {
        self.0.join(name).to_string_lossy().into_owned()
    }
}

impl Drop for OutDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn cli1_screenshot_without_arguments_exits_with_usage_error() {
    let out = run("shot-none", &["screenshot"]);
    assert_eq!(out.code, Some(2), "stderr: {}", out.stderr);
    assert_eq!(
        out.stderr.trim(),
        "error: missing required argument 'URL'; run 'fandhe-browser --help' for usage"
    );
    assert!(out.stdout.is_empty());
}

#[test]
fn cli1_screenshot_without_output_exits_with_usage_error() {
    let out = run("shot-noout", &["screenshot", "https://a.example/"]);
    assert_eq!(out.code, Some(2), "stderr: {}", out.stderr);
    assert_eq!(
        out.stderr.trim(),
        "error: missing required argument 'OUTPUT'; run 'fandhe-browser --help' for usage"
    );
}

#[test]
fn cli1_screenshot_invalid_url_exits_with_error_before_host_resolution() {
    let dir = OutDir::new("invalid");
    let target = dir.file("out.png");
    let out = run("shot-invalid", &["screenshot", "not-a-url", &target]);
    assert_eq!(out.code, Some(1), "stderr: {}", out.stderr);
    // ホスト解決（未設定なら "rendering is not available"）より前に URL 検証で止まる。
    assert_eq!(out.stderr.trim(), "error: invalid URL");
    assert!(out.stdout.is_empty());
    assert!(!std::path::Path::new(&target).exists());
}

#[test]
fn cli1_screenshot_rejects_loopback_by_default() {
    let dir = OutDir::new("loopback");
    let target = dir.file("out.png");
    let out = run(
        "shot-loopback",
        &["screenshot", "http://127.0.0.1:9/", &target],
    );
    assert_eq!(out.code, Some(1), "stderr: {}", out.stderr);
    assert!(out.stderr.contains("not allowed"), "stderr: {}", out.stderr);
    assert!(out.stdout.is_empty());
    assert!(!std::path::Path::new(&target).exists());
}

#[test]
fn cli1_screenshot_rejects_existing_output_before_host_resolution() {
    let dir = OutDir::new("exists");
    let target = dir.file("out.png");
    std::fs::write(&target, b"keep").expect("existing file can be written");
    let out = run(
        "shot-exists",
        &["screenshot", "https://a.example/", &target],
    );
    assert_eq!(out.code, Some(1), "stderr: {}", out.stderr);
    assert_eq!(out.stderr.trim(), "error: output file already exists");
    assert!(out.stdout.is_empty());
    // 既存ファイルは上書きされない。
    assert_eq!(std::fs::read(&target).expect("file remains"), b"keep");
}

#[test]
fn cli1_screenshot_output_is_validated_before_url() {
    // 出力先不備と URL 不備が重なるときは出力先の検証が先に報告される。
    let dir = OutDir::new("order");
    let target = dir.file("out.png");
    std::fs::write(&target, b"keep").expect("existing file can be written");
    let out = run("shot-order", &["screenshot", "not-a-url", &target]);
    assert_eq!(out.code, Some(1), "stderr: {}", out.stderr);
    assert_eq!(out.stderr.trim(), "error: output file already exists");
}

#[test]
fn cli1_screenshot_is_wired_and_reports_rendering_unavailable_without_host() {
    // 検証を通る入力ではレンダラ解決まで到達する（登録表 → run の接続）。
    // ホスト未設定では描画不可を英語で報告し、出力ファイルを作らない。
    let dir = OutDir::new("nohost");
    let target = dir.file("out.png");
    let out = run(
        "shot-nohost",
        &["screenshot", "https://a.example/", &target],
    );
    assert_eq!(out.code, Some(1), "stderr: {}", out.stderr);
    assert_eq!(
        out.stderr.trim(),
        "error: rendering is not available (render host not found; set FANDHE_BROWSER_RENDER_HOST, or on macOS/Linux run 'cargo install fandhe-browser-servo-host --locked')"
    );
    assert!(out.stdout.is_empty());
    assert!(!std::path::Path::new(&target).exists());
}

/// `CLI-1`・`RENDER-3`・`SEC-2`・TASK-134・MS-12: `--allowed-target` の宛先は URL の検査を通ってホストの解決まで届く。
/// ポート違い・一覧外は URL の検査で断り、入れられない宛先・ポート無しは usage エラー（終了コード 2）で、どれもファイルを作らない。
#[test]
fn render3_screenshot_allowed_target_is_checked_before_host_resolution() {
    let dir = OutDir::new("allowed");
    let target = dir.file("out.png");
    let listed = ["--allowed-target", "http://127.0.0.1:3000"];
    let cases: [(&[&str], &str, i32, &str); 5] = [
        (
            &listed,
            "http://127.0.0.1:3000/",
            1,
            "rendering is not available",
        ),
        (&listed, "http://127.0.0.1:3001/", 1, "not allowed"),
        (&listed, "https://a.example/", 1, "not allowed"),
        (
            &["--allowed-target", "http://169.254.169.254:80"],
            "http://169.254.169.254/",
            2,
            "invalid value for option '--allowed-target'",
        ),
        (
            &["--allowed-target", "http://localhost"],
            "http://localhost/",
            2,
            "invalid value for option '--allowed-target'",
        ),
    ];
    for (i, (options, url, code, needle)) in cases.into_iter().enumerate() {
        let mut args = vec!["screenshot"];
        args.extend_from_slice(options);
        args.extend([url, target.as_str()]);
        let out = run(&format!("shot-allowed-{i}"), &args);
        assert_eq!(out.code, Some(code), "{url}: {}", out.stderr);
        assert!(out.stderr.contains(needle), "{url}: {}", out.stderr);
        assert!(!std::path::Path::new(&target).exists());
    }
}

#[test]
fn cli1_screenshot_full_page_duplicate_is_rejected_before_host_resolution() {
    // `--full-page`（RENDER-9）の重複指定は usage エラー（終了コード 2）で、ホストを解決せずファイルを作らない。
    let dir = OutDir::new("fullpage");
    let target = dir.file("out.png");
    let out = run(
        "shot-fullpage",
        &[
            "screenshot",
            "--full-page",
            "--full-page",
            "https://a.example/",
            &target,
        ],
    );
    assert_eq!(out.code, Some(2), "stderr: {}", out.stderr);
    assert_eq!(
        out.stderr.trim(),
        "error: unexpected argument '--full-page'; run 'fandhe-browser --help' for usage"
    );
    assert!(out.stdout.is_empty());
    assert!(!std::path::Path::new(&target).exists());
}

#[test]
fn cli1_screenshot_timeout_out_of_range_is_rejected_before_host_resolution() {
    // `--timeout` は 1〜60 秒。範囲外は丸めず usage エラー（終了コード 2）で拒否し、ファイルを作らない（#1301）。
    let dir = OutDir::new("timeout");
    for (tag, value) in [("zero", "0"), ("over", "61"), ("text", "abc")] {
        let target = dir.file(&format!("{tag}.png"));
        let out = run(
            &format!("shot-timeout-{tag}"),
            &[
                "screenshot",
                "--timeout",
                value,
                "https://a.example/",
                &target,
            ],
        );
        assert_eq!(out.code, Some(2), "stderr: {}", out.stderr);
        assert_eq!(
            out.stderr.trim(),
            "error: invalid value for option '--timeout'; run 'fandhe-browser --help' for usage"
        );
        assert!(out.stdout.is_empty());
        assert!(!std::path::Path::new(&target).exists());
    }
}

#[test]
fn cli1_screenshot_valid_timeout_reaches_host_resolution() {
    // 有効な `--timeout` は引数解析を通り、ホスト未設定の環境では従来どおり描画不可で失敗する（#1301）。
    let dir = OutDir::new("timeout-ok");
    let target = dir.file("out.png");
    let out = run(
        "shot-timeout-ok",
        &[
            "screenshot",
            "--timeout",
            "60",
            "https://a.example/",
            &target,
        ],
    );
    assert_eq!(out.code, Some(1), "stderr: {}", out.stderr);
    assert_eq!(
        out.stderr.trim(),
        "error: rendering is not available (render host not found; set FANDHE_BROWSER_RENDER_HOST, or on macOS/Linux run 'cargo install fandhe-browser-servo-host --locked')"
    );
    assert!(!std::path::Path::new(&target).exists());
}

#[test]
fn render9_screenshot_selector_with_full_page_is_rejected_before_host_resolution() {
    // `--selector` と `--full-page`（RENDER-9・#1624）は排他。usage エラー（終了コード 2）で、ホストを解決せずファイルを作らない。
    let dir = OutDir::new("selector-full");
    let target = dir.file("out.png");
    let out = run(
        "shot-selector-full",
        &[
            "screenshot",
            "--full-page",
            "--selector",
            "#a",
            "https://a.example/",
            &target,
        ],
    );
    assert_eq!(out.code, Some(2), "stderr: {}", out.stderr);
    assert_eq!(
        out.stderr.trim(),
        "error: options '--full-page' and '--selector' cannot be used together; run 'fandhe-browser --help' for usage"
    );
    assert!(out.stdout.is_empty());
    assert!(!std::path::Path::new(&target).exists());
}

#[test]
fn render8_render9_screenshot_size_errors_are_rejected_before_host_resolution() {
    // `--clip`（RENDER-9・#1950）の不正値と `--full-page` との同時指定は usage エラー（終了コード 2）で、
    // ホストを解決せずファイルを作らない。
    let dir = OutDir::new("clip-usage");
    let target = dir.file("out.png");
    // `--viewport`（RENDER-8・TASK-133）の範囲外・書式の誤りも同じ。
    let bad_viewport =
        "error: invalid value for option '--viewport'; run 'fandhe-browser --help' for usage";
    let cases: [(&str, &[&str], &str); 5] = [
        (
            "shot-viewport-zero",
            &["--viewport", "0x844", "https://a.example/"],
            bad_viewport,
        ),
        (
            "shot-viewport-pixels",
            &["--viewport", "16384x2049", "https://a.example/"],
            bad_viewport,
        ),
        (
            "shot-viewport-format",
            &["--viewport", "390,844", "https://a.example/"],
            bad_viewport,
        ),
        (
            "shot-clip-overflow",
            &["--clip", "0,16000,640,385", "https://a.example/"],
            "error: invalid value for option '--clip'; run 'fandhe-browser --help' for usage",
        ),
        (
            "shot-clip-full",
            &["--full-page", "--clip", "0,0,640,200", "https://a.example/"],
            "error: options '--full-page' and '--clip' cannot be used together; run 'fandhe-browser --help' for usage",
        ),
    ];
    for (name, options, expected) in cases {
        let mut argv = vec!["screenshot"];
        argv.extend_from_slice(options);
        argv.push(&target);
        let out = run(name, &argv);
        assert_eq!(out.code, Some(2), "{name} stderr: {}", out.stderr);
        assert_eq!(out.stderr.trim(), expected, "{name}");
        assert!(out.stdout.is_empty());
        assert!(!std::path::Path::new(&target).exists());
    }
}

#[test]
fn render9_screenshot_clip_reaches_host_resolution() {
    // 正しい `--clip` は引数解析を通り、ホスト未設定の環境では描画不可で失敗する。
    let dir = OutDir::new("clip-ok");
    let target = dir.file("out.png");
    let out = run(
        "shot-clip-ok",
        &[
            "screenshot",
            "--clip",
            "0,0,640,200",
            "https://a.example/",
            &target,
        ],
    );
    assert_eq!(out.code, Some(1), "stderr: {}", out.stderr);
    assert_eq!(
        out.stderr.trim(),
        "error: rendering is not available (render host not found; set FANDHE_BROWSER_RENDER_HOST, or on macOS/Linux run 'cargo install fandhe-browser-servo-host --locked')"
    );
    assert!(!std::path::Path::new(&target).exists());
}

/// 本文を `printf` の書式（8 進表記の長さ 4 バイト（リトルエンディアン）＋ `%s`）と引数にする。
#[cfg(unix)]
fn printf_frame(message: &serde_json::Value) -> String {
    let body = message.to_string();
    let len = u32::try_from(body.len()).expect("len").to_le_bytes();
    // 単一引用符の中に `'` は書けないため、いったん閉じて `\'` を挟む（長さは置き換える前の本文で数える）。
    let body = body.replace('\'', r"'\''");
    let len: String = len.iter().map(|b| format!("\\{b:03o}")).collect();
    format!("printf '{len}%s' '{body}'\n")
}

/// 大きさの指定（`set_viewport`）を `hello` に載せない同じ版の偽ホストを作る。`load`・`screenshot` の順の要求に成功を返す
/// （応答は先に書いておく。`set_viewport` を送られると応答の種類が合わず失敗する）。画像の大きさは `(width, height)` で返す。
#[cfg(unix)]
fn host_without_viewport(dir: &OutDir, (width, height): (u32, u32)) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let mut hello: serde_json::Value = serde_json::from_str(include_str!(
        "../../fandhe-browser-render/tests/fixtures/protocol/hello-ok.json"
    ))
    .expect("fixture");
    hello["message"]["data"]["capabilities"]
        .as_array_mut()
        .expect("capabilities")
        .retain(|c| c != "set_viewport");
    let load = serde_json::json!({
        "v": 1, "id": 1, "result": { "final_url": "https://a.example/", "status": 200 }
    });
    let shot = serde_json::json!({
        "v": 1, "id": 2,
        "result": { "format": "png", "width": width, "height": height, "data_base64": "iVBORw0KGgo=" }
    });
    let frames: String = [&hello["message"], &load, &shot]
        .into_iter()
        .map(printf_frame)
        .collect();
    let host = PathBuf::from(dir.file("fake-host"));
    std::fs::write(
        &host,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'fandhe-browser-servo-host {}'; exit 0; fi\n{frames}exec cat >/dev/null\n",
            env!("CARGO_PKG_VERSION")
        ),
    )
    .expect("fake host can be written");
    std::fs::set_permissions(&host, std::fs::Permissions::from_mode(0o755))
        .expect("fake host can be made executable");
    host
}

/// `RENDER-8`・TASK-133・MS-12: 大きさの指定に対応しない旧ホストでも、既定の大きさ（`--viewport` なし・既定と同じ値）の撮影は通る。
#[cfg(unix)]
#[test]
fn render8_screenshot_default_viewport_works_with_old_host() {
    let dir = OutDir::new("default-viewport-old-host");
    let host = host_without_viewport(&dir, (1280, 800));
    for (i, options) in [&[][..], &["--viewport", "1280x800"]]
        .into_iter()
        .enumerate()
    {
        let target = dir.file(&format!("out{i}.png"));
        let mut args = vec!["screenshot"];
        args.extend(options);
        args.extend(["https://a.example/", target.as_str()]);
        let out = run_with_host_retrying_busy("shot-default-viewport-old-host", &args, &host);
        assert_eq!(out.code, Some(0), "{options:?} stderr: {}", out.stderr);
        assert!(
            out.stdout.starts_with("width=1280 height=800 "),
            "{options:?} {}",
            out.stdout
        );
        assert!(std::path::Path::new(&target).exists());
    }
}

/// `RENDER-8`・TASK-133・MS-12: 旧ホストが既定と違う大きさで撮ったら、成功にせず失敗する（ファイルも作らない）。
/// 全ページの撮影は大きさを比べない。
#[cfg(unix)]
#[test]
fn render8_screenshot_default_viewport_fails_when_old_host_size_differs() {
    let dir = OutDir::new("default-viewport-other-size");
    let host = host_without_viewport(&dir, (1024, 768));
    for (i, options) in [&[][..], &["--viewport", "1280x800"], &["--full-page"]]
        .into_iter()
        .enumerate()
    {
        let target = dir.file(&format!("out{i}.png"));
        let mut args = vec!["screenshot"];
        args.extend(options);
        args.extend(["https://a.example/", target.as_str()]);
        let out = run_with_host_retrying_busy("shot-default-viewport-other-size", &args, &host);
        let exists = std::path::Path::new(&target).exists();
        if options.contains(&"--full-page") {
            assert_eq!(out.code, Some(0), "{options:?} stderr: {}", out.stderr);
            assert!(exists);
            continue;
        }
        assert_eq!(out.code, Some(1), "{options:?} stdout: {}", out.stdout);
        assert_eq!(
            out.stderr.lines().last().unwrap_or_default(),
            "error: render host does not support setting the viewport size; reinstall or rebuild the render host"
        );
        assert!(out.stdout.is_empty());
        assert!(!exists);
    }
}

/// 偽ホストの応答の本文に `'` が入っても、`sh` の `printf` がそのままのフレームを書く。
#[cfg(unix)]
#[test]
fn printf_frame_escapes_single_quotes() {
    let message = serde_json::json!({ "title": "it's 'quoted'" });
    let out = std::process::Command::new("sh")
        .args(["-c", &printf_frame(&message)])
        .output()
        .expect("sh");
    assert!(out.status.success());
    let body = message.to_string();
    let mut frame = u32::try_from(body.len())
        .expect("len")
        .to_le_bytes()
        .to_vec();
    frame.extend(body.as_bytes());
    assert_eq!(out.stdout, frame);
}

/// `RENDER-8`・TASK-133・MS-12: 大きさの指定を `hello` に載せない同じ版のホストには、既定の大きさで代わりに撮らず断る。
#[cfg(unix)]
#[test]
fn render8_screenshot_viewport_is_refused_by_old_host() {
    let dir = OutDir::new("viewport-old-host");
    let host = host_without_viewport(&dir, (1280, 800));
    let target = dir.file("out.png");
    let out = run_with_host_retrying_busy(
        "shot-viewport-old-host",
        &[
            "screenshot",
            "--viewport",
            "390x844",
            "https://a.example/",
            &target,
        ],
        &host,
    );
    assert_eq!(out.code, Some(1), "stderr: {}", out.stderr);
    assert_eq!(
        out.stderr.lines().last().unwrap_or_default(),
        "error: render host does not support setting the viewport size; reinstall or rebuild the render host"
    );
    assert!(out.stdout.is_empty());
    assert!(!std::path::Path::new(&target).exists());
}

#[test]
fn cli1_screenshot_full_page_reaches_host_resolution() {
    // `--full-page`（RENDER-9・#1624）は引数解析を通り、ホスト未設定の環境では描画不可で失敗する。
    let dir = OutDir::new("fullpage-ok");
    let target = dir.file("out.png");
    let out = run(
        "shot-fullpage-ok",
        &["screenshot", "--full-page", "https://a.example/", &target],
    );
    assert_eq!(out.code, Some(1), "stderr: {}", out.stderr);
    assert_eq!(
        out.stderr.trim(),
        "error: rendering is not available (render host not found; set FANDHE_BROWSER_RENDER_HOST, or on macOS/Linux run 'cargo install fandhe-browser-servo-host --locked')"
    );
    assert!(!std::path::Path::new(&target).exists());
}

// --- TASK-48.1（#290・`CLI-2`）: セットアップ専用コマンド `setup` ---

#[test]
fn cli2_setup_with_extra_argument_exits_with_usage_error() {
    let out = run("setup-extra", &["setup", "extra"]);
    assert_eq!(out.code, Some(2), "stderr: {}", out.stderr);
    assert_eq!(
        out.stderr.trim(),
        "error: unexpected argument 'extra'; run 'fandhe-browser --help' for usage"
    );
}

/// 判定（0 か 1）は環境依存で固定しない。判定の正しさは偽ディレクトリ木の単体テストが担保する。
#[test]
fn cli2_setup_reports_prerequisites_with_consistent_exit_code() {
    let out = run("setup-real", &["setup"]);
    match out.code {
        Some(0) => {
            let ok = out
                .stdout
                .starts_with("no OS-specific prerequisites are checked on ")
                || out
                    .stdout
                    .lines()
                    .all(|l| l.starts_with("ok ") || l.starts_with("skipped "));
            assert!(ok, "stdout: {}", out.stdout);
        }
        Some(1) => assert!(
            out.stderr
                .starts_with("error: missing OS-specific build prerequisites: "),
            "stderr: {}",
            out.stderr
        ),
        other => panic!("unexpected exit code {other:?}: {}", out.stderr),
    }
}

// --- TASK-47.6（#287・`CLI-1`・`PROF-1`）: 全コマンド共通の `--profile-dir` ---

#[test]
fn cli1_profile_dir_filesystem_root_is_validation_error() {
    let out = run(
        "profile-root",
        &["navigate", "--profile-dir", "/", "about:blank"],
    );
    assert_eq!(out.code, Some(2), "{}", out.stderr);
    assert!(
        out.stderr.contains("invalid profile directory"),
        "{}",
        out.stderr
    );
    assert!(out.stdout.is_empty(), "{}", out.stdout);
}

#[test]
fn cli1_profile_dir_without_value_is_usage_error() {
    let out = run("profile-missing", &["query", "--profile-dir"]);
    assert_eq!(out.code, Some(2), "{}", out.stderr);
    assert!(out.stderr.contains("'PATH'"), "{}", out.stderr);
}

#[test]
fn cli1_profile_alias_remains_unknown_option() {
    let out = run(
        "profile-alias",
        &["navigate", "--profile", "x", "about:blank"],
    );
    assert_eq!(out.code, Some(2), "{}", out.stderr);
    assert!(out.stderr.contains("unknown option"), "{}", out.stderr);
}

/// 祖先に symlink を含まない一時ディレクトリの基点（`PROF-1`・`PROF-4`）。
///
/// `--profile-dir` は祖先の symlink を `Profile::open` が拒否する。macOS の `temp_dir()` は
/// `/var/folders/...`（`/var` は `/private/var` への symlink）を返すため、`--profile-dir` に渡す
/// パスは `canonicalize` した実体パスを基点にする。
#[cfg(unix)]
fn real_temp_dir() -> PathBuf {
    std::fs::canonicalize(std::env::temp_dir()).expect("temp_dir can be canonicalized")
}

#[cfg(unix)]
#[test]
fn prof1_profile_dir_creates_profile_and_runs_navigate() {
    let parent = real_temp_dir().join(format!("fandhe-cli-prof-ok-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&parent);
    std::fs::create_dir(&parent).expect("parent");
    let dir = parent.join("p");
    let dir_arg = dir.to_str().expect("utf8 path");
    let out = run(
        "profile-ok",
        &["navigate", "--profile-dir", dir_arg, "about:blank"],
    );
    let lock_exists = dir.join("profile.lock").exists();
    let _ = std::fs::remove_dir_all(&parent);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(out.stdout.trim(), "url=about:blank");
    assert!(lock_exists);
}

#[cfg(unix)]
#[test]
fn prof1_profile_dir_symlink_then_dotdot_is_rejected() {
    let parent = real_temp_dir().join(format!("fandhe-cli-prof-ln-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&parent);
    std::fs::create_dir(&parent).expect("parent");
    let other = parent.join("other");
    std::fs::create_dir(&other).expect("other");
    let link = parent.join("link");
    std::os::unix::fs::symlink(&other, &link).expect("symlink");
    let arg = format!("{}/../p", link.display());
    let out = run(
        "profile-ln",
        &["navigate", "--profile-dir", &arg, "about:blank"],
    );
    let created = parent.join("p").exists();
    let _ = std::fs::remove_dir_all(&parent);
    assert_eq!(out.code, Some(2), "{}", out.stderr);
    assert!(!created);
}

#[test]
fn cli3_launch_invalid_port_exits_with_usage_error() {
    let out = run("port-bad", &["launch", "--port", "65536"]);
    assert_eq!(out.code, Some(2), "{}", out.stderr);
    assert_eq!(
        out.stderr.trim(),
        "error: invalid value for option '--port'; run 'fandhe-browser --help' for usage"
    );
}

#[test]
fn cli3_launch_port_without_value_exits_with_usage_error() {
    let out = run("port-missing", &["launch", "--port"]);
    assert_eq!(out.code, Some(2), "{}", out.stderr);
    assert_eq!(
        out.stderr.trim(),
        "error: missing required argument 'PORT'; run 'fandhe-browser --help' for usage"
    );
}

/// ポート 0 で `launch` を実起動し、stderr の 1 行目と使用中のプロファイルのパスを `check` に渡す。
/// `#[cfg(unix)]` の理由: Windows は既定プロファイルルートが `%LOCALAPPDATA%` 配下
/// （`...\AppData\Local` 終端）に限られ、一時ディレクトリでは起動できないため
/// （既存の `prof1_*` と同じ制約。3 OS 共通検査を飛ばす意図ではない）。
#[cfg(unix)]
fn with_launched(tag: &str, check: impl FnOnce(&str, &str) + std::panic::UnwindSafe) {
    use std::io::{BufRead, BufReader};
    use std::sync::mpsc;

    let home = real_temp_dir().join(format!("fandhe-cli-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir(&home).expect("home dir");
    let profile = home.join("p");
    let mut child = Command::new(env!("CARGO_BIN_EXE_fandhe-browser"))
        .args(["launch", "--port", "0", "--profile-dir"])
        .arg(&profile)
        .env_remove("FANDHE_BROWSER_CONFIG")
        .env_remove("FANDHE_BROWSER_RENDER_HOST")
        .env("HOME", &home)
        .env("XDG_DATA_HOME", &home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("binary can be spawned");
    let stderr = child.stderr.take().expect("stderr piped");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = BufReader::new(stderr).read_line(&mut line);
        let _ = tx.send(line);
    });
    let line = rx.recv_timeout(DEADLINE);
    let result = std::panic::catch_unwind(|| {
        let line = line.expect("startup line within deadline");
        check(line.trim(), profile.to_str().expect("utf8 path"));
    });
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&home);
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

/// `CLI-3`（#823）: ポート 0 で実起動し、stderr の 1 行に実ポートが出て `/json/version` に応答する。
#[cfg(unix)]
#[test]
fn cli3_launch_port_zero_announces_assigned_port() {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    with_launched("port0", |line, _| {
        let rest = line
            .strip_prefix("DevTools listening on ws://127.0.0.1:")
            .unwrap_or_else(|| panic!("unexpected line: {line}"));
        let (port, id) = rest
            .split_once("/devtools/browser/")
            .unwrap_or_else(|| panic!("unexpected line: {line}"));
        let port: u16 = port.parse().expect("numeric port");
        assert_ne!(port, 0);
        assert_eq!(id.len(), 32, "{id}");
        assert!(
            id.bytes()
                .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b)),
            "{id}"
        );
        let mut conn = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        conn.set_read_timeout(Some(Duration::from_secs(10))).ok();
        write!(
            conn,
            "GET /json/version HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        )
        .expect("send");
        let mut resp = String::new();
        conn.read_to_string(&mut resp).expect("read");
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        assert!(resp.contains(id), "{resp}");
    });
}

/// `PROF-4`・`PROF-7`（TASK-116・MS-3）: サーバーが使っているプロファイルは、単発のコマンドでは開けない
/// （同時に開くと、保存した Cookie を互いに上書きする）。
#[cfg(unix)]
#[test]
fn prof_4_prof_7_one_shot_cannot_share_profile_with_server() {
    with_launched("shared", |line, profile| {
        assert!(line.starts_with("DevTools listening on "), "{line}");
        for args in [
            &["navigate", "--profile-dir", profile, "about:blank"][..],
            &["query", "--profile-dir", profile, "about:blank", "p"],
        ] {
            let out = run("shared-one-shot", args);
            assert_eq!(out.code, Some(1), "{args:?}");
            assert_eq!(out.stderr.trim(), "error: profile is already in use");
        }
    });
}

/// `query --file` の結合テスト用に一時 fixture ディレクトリを作る（呼び出し側が削除する）。
fn query_file_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("fandhe-cli-qfile-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("fixture dir");
    dir
}

/// #824・`PERF-7`: ローカル HTML を読み、結果を stdout に出して終了コード 0 で終わる。
#[test]
fn cli1_query_file_prints_result_and_exits_zero() {
    let dir = query_file_dir("ok");
    let page = dir.join("page.html");
    std::fs::write(&page, "<html><body><h1>Title</h1></body></html>\n").expect("fixture");
    let out = run(
        "qfile-ok",
        &["query", "--file", page.to_str().expect("utf8"), "h1"],
    );
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(out.stdout, "\"Title\"\n");
    assert_eq!(out.stderr, "");
}

#[test]
fn cli1_query_file_missing_exits_with_error() {
    let dir = query_file_dir("missing");
    let missing = dir.join("nope.html");
    let out = run(
        "qfile-missing",
        &["query", "--file", missing.to_str().expect("utf8"), "h1"],
    );
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(out.code, Some(1), "{}", out.stderr);
    assert_eq!(out.stderr.trim(), "error: could not read input file");
}

#[test]
fn cli1_query_file_directory_exits_with_error() {
    let dir = query_file_dir("dir");
    let out = run(
        "qfile-dir",
        &["query", "--file", dir.to_str().expect("utf8"), "h1"],
    );
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(out.code, Some(1), "{}", out.stderr);
    assert_eq!(out.stderr.trim(), "error: input path is not a regular file");
}

#[test]
fn cli1_query_file_without_value_exits_with_usage_error() {
    let out = run("qfile-novalue", &["query", "h1", "--file"]);
    assert_eq!(out.code, Some(2), "{}", out.stderr);
    assert_eq!(
        out.stderr.trim(),
        "error: missing required argument 'PATH'; run 'fandhe-browser --help' for usage"
    );
}

/// `RENDER-3`・#1539: ホストが `hello` の前に終了したら、版を揃える案内を最終行に出して失敗する。
#[cfg(unix)]
#[test]
fn render3_screenshot_reports_host_exit_before_hello_with_version_hint() {
    use std::os::unix::fs::PermissionsExt;
    let dir = OutDir::new("exit-before-hello");
    let host = std::path::Path::new(&dir.file("fake-host")).to_path_buf();
    // 版の検査（#1540）は通し、`hello` 前に終了する経路を引き続き通す。
    std::fs::write(
        &host,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'fandhe-browser-servo-host {}'; exit 0; fi\nexit 1\n",
            env!("CARGO_PKG_VERSION")
        ),
    )
    .expect("fake host can be written");
    std::fs::set_permissions(&host, std::fs::Permissions::from_mode(0o755))
        .expect("fake host can be made executable");
    let target = dir.file("out.png");
    let out = run_with_host_retrying_busy(
        "shot-exit-before-hello",
        &["screenshot", "https://a.example/", &target],
        &host,
    );
    assert_eq!(out.code, Some(1), "stderr: {}", out.stderr);
    // 隔離できない環境では先に warning 行が出るため、最終行で比較する。
    let last = out.stderr.lines().last().unwrap_or_default();
    let version = env!("CARGO_PKG_VERSION");
    assert_eq!(
        last,
        format!(
            "error: render host exited before completing startup; its version may not match this CLI ({version}). Install the same version: on macOS/Linux run 'cargo install fandhe-browser-servo-host --version {version} --locked --force'; if FANDHE_BROWSER_RENDER_HOST is set, point it at the new binary"
        )
    );
    assert!(out.stdout.is_empty());
    assert!(!std::path::Path::new(&target).exists());
}

/// 書き込み直後の偽ホスト実行が ETXTBSY（`failed to start`）になる場合に限り、やり直して実行する。
#[cfg(unix)]
fn run_with_host_retrying_busy(tag: &str, args: &[&str], host: &std::path::Path) -> Outcome {
    let mut out = run_with_host(tag, args, None, Some(host));
    for _ in 0..20 {
        if !out.stderr.contains("(failed to start)") {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
        out = run_with_host(tag, args, None, Some(host));
    }
    out
}

/// 版の不一致を報告する偽ホストを作る（`--version` に別の版を返す）。
#[cfg(unix)]
fn mismatched_host(dir: &OutDir) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let host = PathBuf::from(dir.file("fake-host"));
    std::fs::write(
        &host,
        "#!/bin/sh\necho 'fandhe-browser-servo-host 0.0.0-other'\n",
    )
    .expect("fake host can be written");
    std::fs::set_permissions(&host, std::fs::Permissions::from_mode(0o755))
        .expect("fake host can be made executable");
    host
}

/// `RENDER-3`・#1540: ホストの版が CLI と違えば `screenshot` は描画前に失敗し、両方の版を示す。
#[cfg(unix)]
#[test]
fn render3_screenshot_fails_on_host_version_mismatch() {
    let dir = OutDir::new("version-mismatch-shot");
    let host = mismatched_host(&dir);
    let target = dir.file("out.png");
    let out = run_with_host_retrying_busy(
        "shot-version-mismatch",
        &["screenshot", "https://a.example/", &target],
        &host,
    );
    assert_eq!(out.code, Some(1), "stderr: {}", out.stderr);
    let version = env!("CARGO_PKG_VERSION");
    let last = out.stderr.lines().last().unwrap_or_default();
    assert_eq!(
        last,
        format!(
            "error: render host version mismatch: this CLI is {version} but the render host is 0.0.0-other. Install the same version: on macOS/Linux run 'cargo install fandhe-browser-servo-host --version {version} --locked --force'; if FANDHE_BROWSER_RENDER_HOST is set, point it at the new binary"
        )
    );
    assert!(out.stdout.is_empty());
    assert!(!std::path::Path::new(&target).exists());
}

/// `RENDER-3`・#1540: `launch` も版の不一致ではサーバーを起動せず（bind の前に）失敗する。
#[cfg(unix)]
#[test]
fn render3_launch_fails_on_host_version_mismatch_before_serving() {
    let dir = OutDir::new("version-mismatch-launch");
    let host = mismatched_host(&dir);
    let out =
        run_with_host_retrying_busy("launch-version-mismatch", &["launch", "--port", "0"], &host);
    assert_eq!(out.code, Some(1), "stderr: {}", out.stderr);
    assert!(
        out.stderr.contains("render host version mismatch"),
        "{}",
        out.stderr
    );
    assert!(!out.stderr.contains("listening"), "{}", out.stderr);
}
