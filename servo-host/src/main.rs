//! Servo ホスト（`fandhe-browser-servo-host`）のエントリポイント。
//!
//! 本体の workspace から分離した別 workspace に置く子プロセス用バイナリで、Servo
//! （MPL-2.0）を本体の依存グラフへ入れないための隔離境界（RENDER-1・TASK-38）。
//!
//! 実装範囲:
//! - `--version`: 版を表示して成功終了する。
//! - `--selftest`: Servo の初期化・小さな `data:` ページの読み込み完了・終了までを行い、成功時のみ終了コード 0 を返す
//!   （RENDER-3。設計 §1.4・§2.6・§2.7）。ネットワークへは出ない。呼び出し元は開発者と CI のみ。
//! - `--stdio`: 本体 render crate から起動される stdio サーバー（`server`）。`load`・`screenshot`・`visibility`・`bounding_box` を
//!   `page::ServoHandler` で実装する。`--egress-proxy-port <port>`（macOS の隔離中と、隔離なしの unix 向け）・`--egress-relay-uds <path>`
//!   （Linux 向け。netns 内の `relay` が `127.0.0.1` で待ち受けて UDS へ転送）のどちらか 1 つを足すと、Servo の proxy pref を
//!   `http://127.0.0.1:<port>` に向ける（`args` が検証。RENDER-3・SEC-2。設計 §2.6）。
//! - `--stdio ... --allowed-target <url>`（0 組以上。egress の指定が必須）: 起動時に許す宛先の一覧。読み込みの検査（`guard`）が
//!   主フレームを一覧に限り、一覧の内側の宛先は scheme まで照合する（`allowed`。RENDER-3・SEC-2・TASK-134）。
//! - `--stdio --interactive`: 上に加えて操作モードのメソッド（`dom_snapshot`。TASK-122）を受け付ける。egress の指定が必須
//!   （`args`。設計 §14.1）。DOM の直列化のスクリプトと結果の解釈は Servo 非依存の `dom` が担う。
//! - それ以外: 標準エラーに示し、非ゼロで終了する（固定の許可リスト。SEC-2）。
//!
//! 分担: Servo と描画コンテキストの生成・破棄は `engine`、WebView の生成・読み込み・フレーム待機は `page`（RENDER-3・RENDER-4）、
//! PNG エンコードと base64 化は `screenshot`、可視性・境界ボックスのスクリプトと結果解釈は `layout`（どちらも Servo 非依存）が担う。

mod act;
mod allowed;
mod args;
mod dom;
mod engine;
mod guard;
mod layout;
mod page;
#[cfg(unix)]
mod relay;
mod screenshot;
mod sensitive;
mod server;

use std::process::ExitCode;
use std::time::{Duration, Instant};

use args::{Command, Egress};
use engine::{Engine, EngineError, LoopbackProxy};
use server::ServeOutcome;
use servo::ServoUrl;

/// ページ読み込み完了を待つ上限。超過は失敗として扱い、成功を装わない。
const SELFTEST_TIMEOUT: Duration = Duration::from_secs(60);
/// セルフテストで読み込むページ。`data:` のためネットワークアクセスは発生しない。
const SELFTEST_URL: &str = "data:text/html,<h1>selftest</h1>";

/// `--stdio` の終了コード: プロトコル違反（応答なしで終了した）。
const EXIT_PROTOCOL_VIOLATION: u8 = 2;

/// 引数に応じて `--version`・`--selftest`・`--stdio` を処理し、他は失敗終了する。
fn main() -> ExitCode {
    // 非 UTF-8 の引数で panic しないよう `args_os` で受け、変換できなければ Usage と同じ失敗にする。
    let args: Result<Vec<String>, _> = std::env::args_os()
        .skip(1)
        .map(std::ffi::OsString::into_string)
        .collect();
    let parsed = args
        .map_err(|_| args::ArgError::Usage)
        .and_then(|a| args::parse(&a));
    match parsed {
        Ok(Command::Version) => {
            println!("fandhe-browser-servo-host {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Ok(Command::Selftest) => run_selftest(),
        Ok(Command::Stdio(egress, targets)) => {
            guard::set_allowed_targets(targets);
            run_stdio(egress, false)
        }
        Ok(Command::StdioInteractive(egress)) => run_stdio(egress, true),
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// stdio サーバーを標準入出力で動かし、終了理由を終了コードへ対応づける。
///
/// stdout はフレーム専用（`println!` 等を stdio 経路に置かない）。ログは stderr のみ。
/// `Engine`（Servo）は hello の送信後、最初の `load` で作る（ハンドシェイクの 10 秒以内に
/// hello を出すため）。Servo 自身が stdout へ書き出すリスクは設計 §2.1 を参照。
/// `interactive` は `--interactive`（操作モードのメソッドを受け付ける。設計 §14.1）。
fn run_stdio(egress: Egress, interactive: bool) -> ExitCode {
    // 中継は hello の前に起動する。プロセス終了まで保持する。
    #[cfg(unix)]
    let mut _relay = None;
    let proxy = match egress {
        Egress::None => None,
        Egress::ProxyPort(port) => Some(LoopbackProxy::new(port)),
        #[cfg(unix)]
        Egress::RelayUds(path) => match relay::start(path) {
            Ok(r) => {
                let proxy = LoopbackProxy::new(r.port());
                _relay = Some(r);
                Some(proxy)
            }
            Err(e) => {
                eprintln!("error: cannot start egress relay: {e}");
                return ExitCode::FAILURE;
            }
        },
    };
    // Servo を作る前に stdout をフレーム専用の fd へ移す。
    let frames = match frame_output() {
        Ok(w) => w,
        Err(e) => {
            eprintln!("error: cannot prepare frame output: {e}");
            return ExitCode::FAILURE;
        }
    };
    // `handler` が `Engine` を持ち、関数の終わりで drop して Servo の後始末を通す。
    let mut handler = page::ServoHandler::new(proxy, interactive);
    // Unix: stderr はロックを持ち続けない。Servo の `alert()` は stderr をロックしてから stdout に書くため、
    // 持ち続けるとページのスクリプトが止まる。
    // Windows: stdout を付け替えずロックを持ち続けるので、stderr も同じくロックを持つ。stderr だけ外すと、
    // スクリプトが stderr を持ったまま stdout で止まり、ログを書こうとしたホストごと止まる（時間切れで済まない）。
    #[cfg(unix)]
    let mut log = std::io::stderr();
    #[cfg(not(unix))]
    let mut log = std::io::stderr().lock();
    let outcome = server::serve(std::io::stdin(), frames, &mut handler, &mut log);
    match outcome {
        ServeOutcome::Shutdown | ServeOutcome::InputClosed => ExitCode::SUCCESS,
        ServeOutcome::ProtocolViolation(_) => ExitCode::from(EXIT_PROTOCOL_VIOLATION),
        ServeOutcome::Io(_) => ExitCode::FAILURE,
    }
}

/// フレームを書く先を用意する（設計 §2.1）。
///
/// Unix: fd 1 を複製してフレーム専用にし、fd 1 自体は `/dev/null` へ付け替える。Servo 0.7.0・0.8.0 は `alert()` の
/// 文字列（ページ由来）を stdout へ無条件に書くため、付け替えないとフレームの流れに混ざる。捨てる先にするのは、
/// ページ由来の文字列をログにも残さないため。Servo を作る前（最初の `load` より前）に 1 回だけ呼ぶ。
/// Windows: 付け替えず stdout のままにする（既知の制約。`alert()` を呼ぶページは読み込みが時間切れになりうる）。
fn frame_output() -> std::io::Result<Box<dyn std::io::Write>> {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        let frames = std::io::stdout().as_fd().try_clone_to_owned()?;
        let sink = std::fs::OpenOptions::new().write(true).open("/dev/null")?;
        rustix::stdio::dup2_stdout(&sink)?;
        Ok(Box::new(std::fs::File::from(frames)))
    }
    #[cfg(not(unix))]
    {
        Ok(Box::new(std::io::stdout().lock()))
    }
}

/// `--selftest` の進行段階を stderr に 1 行出す。
///
/// AppContainer 内の異常終了（0xC0000409）で panic メッセージが残らない場合でも、最後に出た段階から
/// 死んだ位置を絞れるようにする。egress 隔離ハーネス（`harness/egress-isolation/`）が末尾を回収する。
/// stdout の `selftest ok:` と終了コードの契約には影響しない。
fn selftest_stage(stage: &str) {
    eprintln!("selftest: {stage}");
}

/// `--selftest` を実行して終了コードへ写す。
fn run_selftest() -> ExitCode {
    let engine = match Engine::new(None) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("error: selftest failed: {e}");
            return ExitCode::FAILURE;
        }
    };
    selftest_stage("engine created");
    match selftest_run(&engine).and_then(|elapsed| {
        selftest_teardown_checks(engine)?;
        Ok(elapsed)
    }) {
        Ok(elapsed) => {
            println!("selftest ok: page load completed in {elapsed:?}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("error: selftest failed: {message}");
            ExitCode::FAILURE
        }
    }
}

/// `data:` ページの読み込み完了を待ち、WebView を破棄して所要時間を返す。
///
/// 失敗（URL 解析・タイムアウト）は `Err`。WebView の生成と読み込み待ちは `page::navigate` を使う。
fn selftest_run(engine: &Engine) -> Result<Duration, String> {
    let url = ServoUrl::parse(SELFTEST_URL).map_err(|e| format!("invalid selftest url: {e}"))?;
    let start = Instant::now();
    let webview = page::navigate(
        engine,
        url,
        start + SELFTEST_TIMEOUT,
        Default::default(),
        engine::VIEWPORT,
        None,
    )
    .map_err(|e| format!("page load did not complete within {SELFTEST_TIMEOUT:?}: {e:?}"))?;
    let elapsed = start.elapsed();
    selftest_stage("page loaded");
    drop(webview);
    selftest_stage("webview dropped");
    Ok(elapsed)
}

/// 1 プロセス 1 回の制約: 2 回目の生成は panic せず `AlreadyCreated` で拒否される。
fn selftest_second_engine() -> Result<(), String> {
    match Engine::new(None) {
        Err(EngineError::AlreadyCreated) => {}
        Err(e) => return Err(format!("unexpected error on second engine: {e}")),
        Ok(_) => return Err("second engine creation was not rejected".to_string()),
    }
    selftest_stage("second engine rejected");
    Ok(())
}

/// Engine を破棄して描画コンテキストの解放漏れと二重生成の拒否を確かめる。
fn selftest_teardown_checks(engine: Engine) -> Result<(), String> {
    let weak_context = engine.context_weak();
    // Servo の Drop が終了を待つ。
    drop(engine);
    selftest_stage("engine dropped");
    if weak_context.upgrade().is_some() {
        return Err("rendering context leaked after engine drop".to_string());
    }
    selftest_second_engine()
}
