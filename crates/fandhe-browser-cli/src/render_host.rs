//! cli の描画実装の選択（TASK-38・`RENDER-3`・`PLUG-1`・設計 §2.6・§3.5）。
//!
//! `main::run_main` が起動時に 1 度だけ呼び、core の `AppState::new` へ渡す `Renderer` を決める。ホストバイナリが解決できた
//! ときだけ render の `HostRenderer` を返し、未設定なら core の `DisabledRenderer`（常に `RenderingDisabled`）を返す。
//! `HostRenderer` は構築時にホストを起動せず、初回の描画要求で遅延起動する。
//!
//! 解決・検証の後に、ホストの `--version` を上限付きで 1 回だけ実行して CLI との版の一致を確かめる（`version` モジュール）。
//! 遅延起動とは別の短命プロセスで、`HostProcess` と同じ egress 隔離の下で動く（プロキシなし・送信先なし。`required` で
//! 隔離できなければ実行しない）。ページ読み込み経路の起動引数（`--stdio`）は変えない。
//!
//! `load` の上限（`HostRendererConfig::with_load_timeout_ms`・設計 `servo-host-design.md` §2.4）と許す宛先の一覧
//! （`HostRendererConfig::with_allowed_targets`。`RENDER-3`・`SEC-2`・TASK-134・MS-12）は `screenshot --timeout`・`--allowed-target`
//! （TASK-47.5・`CLI-1`）だけが [`renderer_for_screenshot`] 経由で渡す。他の入口は `None`（ホスト既定の 30 秒）と空の一覧。
//!
//! # スタブについて（REPAIR-3）
//!
//! `[rendering] egress_isolation`（`best-effort` 既定・`required`。`RENDER-3`）は設定から `HostProcessConfig` へ渡す。
//! 設定ファイルからのホストパス指定は未配線（設定キーが core の `Config` に未定義）。呼び出し側（`main`）は `configured` に
//! `None` を渡し、ホストパスは環境変数 `FANDHE_BROWSER_RENDER_HOST`・本体の隣の `fandhe-browser-servo-host` の順で解決される。
//! 設定キーを追加したら `main` がその値をここへ渡す。

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use fandhe_browser_core::render::{DisabledRenderer, Renderer};
use fandhe_browser_core::{AllowedTargets, EgressIsolationMode};
use fandhe_browser_render::host_process::{
    EgressIsolationUnavailable, EgressIsolationWarning, HostBinary, HostProcessConfig,
    HostProcessError, HostVersionRunConfig, IsolationProbe, egress_isolation_warning_message,
    probe_system, resolve_host_binary_from_process,
};
use fandhe_browser_render::host_renderer::{HostRenderer, HostRendererConfig};

use crate::server::StartupError;

mod version;
pub(crate) use version::HostVersionError;

/// プロセス環境（環境変数・実行ファイルの隣）からホストを解決して描画実装を選ぶ。
///
/// `configured` は設定ファイル由来のホストパス（絶対パスのみ許可。PATH 探索はしない）。
///
/// `egress` は `[rendering] egress_isolation`（`RENDER-3`・#1436）。`required` で隔離できない環境
/// なら、ホストを起動する前に（サーバーの bind より前に）起動エラーにする。
pub(crate) fn renderer_from_process(
    configured: Option<&Path>,
    egress: EgressIsolationMode,
) -> Result<Arc<dyn Renderer>, StartupError> {
    renderer_from_process_inner(
        configured,
        None,
        AllowedTargets::default(),
        egress,
        IsolationProbe::System,
        false,
    )
}

/// [`renderer_from_process`] に `load` の上限（ミリ秒）と許す宛先の一覧を渡す版。`screenshot` が呼ぶ。
///
/// - `load_timeout_ms`: 1〜`MAX_LOAD_TIMEOUT_MS` で、範囲は呼び出し側の引数解析が検証済み（範囲外は `load` 時に render 側が拒否する）。
///   `None` はホスト既定
/// - `allowed_targets`: 起動引数 `--allowed-target` だけから作った一覧（`CLI-1`・`RENDER-3`・`SEC-2`・TASK-134・MS-12）
/// - 画面の大きさの変更に対応しない旧ホストは、`--viewport` で既定（1280x800）でない大きさを求めたときだけ、既定の大きさで
///   代わりに撮らず断る。指定なし・既定と同じ大きさは旧ホストでも撮れるため、`--viewport` の有無を受け取らず常に有効にする
///   （`RENDER-8`・TASK-133・MS-12）
pub(crate) fn renderer_for_screenshot(
    configured: Option<&Path>,
    load_timeout_ms: Option<u32>,
    allowed_targets: AllowedTargets,
    egress: EgressIsolationMode,
) -> Result<Arc<dyn Renderer>, StartupError> {
    renderer_from_process_inner(
        configured,
        load_timeout_ms,
        allowed_targets,
        egress,
        IsolationProbe::System,
        true,
    )
}

/// AI API 用（一覧なし）と CDP 用（一覧あり）の描画実装の組。
pub(crate) type RendererPair = (Arc<dyn Renderer>, Arc<dyn Renderer>);

/// 一覧つきの `launch` の描画実装の組（AI API 用の一覧なし, CDP 用の一覧あり）を作る（`CDP-8`・`RENDER-3`・`SEC-2`・TASK-134・MS-12）。
///
/// ホストの解決・隔離の判定・版の照合は 1 回だけ行い、警告の通知先を 2 つで共有する（`Unisolated` の警告を 1 回に抑える）。
pub(crate) fn renderers_for_listed_launch(
    configured: Option<&Path>,
    allowed_targets: AllowedTargets,
    egress: EgressIsolationMode,
) -> Result<RendererPair, StartupError> {
    renderers_for_listed_launch_inner(configured, allowed_targets, egress, IsolationProbe::System)
}

/// [`renderers_for_listed_launch`] の本体。`version_probe` は [`renderer_from_process_inner`] と同じ注入点。
fn renderers_for_listed_launch_inner(
    configured: Option<&Path>,
    allowed_targets: AllowedTargets,
    egress: EgressIsolationMode,
    version_probe: IsolationProbe,
) -> Result<RendererPair, StartupError> {
    let warning = isolation_warning_sink();
    let version_config = HostVersionRunConfig::new(egress)
        .with_isolation_probe(version_probe)
        .with_isolation_warning(Arc::clone(&warning));
    let resolved = resolve_host_binary_from_process(configured);
    let plain = select_renderer_checked_with(
        resolved.clone(),
        egress,
        probe_system,
        |b| version::check_host_version(b, &version_config),
        None,
        AllowedTargets::default(),
        |binary| production_config(binary, egress, Arc::clone(&warning)),
    )?;
    // 判定と照合は上で済んでいる（失敗ならここへ来ない。`Disabled` なら両方とも無効レンダラー）。
    let listed = select_renderer_with(
        resolved,
        |binary| production_config(binary, egress, warning),
        None,
        allowed_targets,
    )?;
    Ok((plain, listed))
}

/// 2 つの公開入口の共通部。`version_probe` は版の検査の隔離可否の判定元で、本番は `System`
/// （テストだけが実環境の bwrap の有無に左右されないよう差し替える）。
///
/// 警告の通知先は版の検査と `HostProcess` で共有し、`best-effort` で隔離できないときの
/// 「隔離なしで動く」警告を 1 回に抑える（起動時と初回の描画時の二重表示を避ける。#1553）。
/// `require_viewport` は `HostProcessConfig::with_require_viewport` へ渡す。
fn renderer_from_process_inner(
    configured: Option<&Path>,
    load_timeout_ms: Option<u32>,
    allowed_targets: AllowedTargets,
    egress: EgressIsolationMode,
    version_probe: IsolationProbe,
    require_viewport: bool,
) -> Result<Arc<dyn Renderer>, StartupError> {
    let warning = isolation_warning_sink();
    let version_config = HostVersionRunConfig::new(egress)
        .with_isolation_probe(version_probe)
        .with_isolation_warning(Arc::clone(&warning));
    select_renderer_checked_with(
        resolve_host_binary_from_process(configured),
        egress,
        probe_system,
        |b| version::check_host_version(b, &version_config),
        load_timeout_ms,
        allowed_targets,
        |binary| production_config(binary, egress, warning).with_require_viewport(require_viewport),
    )
}

/// 警告の通知先の型（版の検査と `HostProcess` が共有する）。
type WarningSink = Arc<dyn Fn(EgressIsolationWarning) + Send + Sync>;

/// 警告を stderr へ英語 1 行で出す共有の通知先。`Unisolated`（隔離なしで動く）は最初の 1 回だけ、
/// それ以外（`TmpfsUnlimited`）は毎回通す（`HostProcess` が 1 インスタンスにつき 1 回に絞っている）。
fn isolation_warning_sink() -> WarningSink {
    dedup_unisolated(Arc::new(|warning| {
        eprintln!("warning: {}", egress_isolation_warning_message(warning));
    }))
}

/// `inner` を包み、`Unisolated` だけを 1 回に抑える（純粋な部分。件数をテストで固定する）。
fn dedup_unisolated(inner: WarningSink) -> WarningSink {
    let reported = AtomicBool::new(false);
    Arc::new(move |warning| {
        let suppress = matches!(warning, EgressIsolationWarning::Unisolated(_))
            && reported.swap(true, Ordering::SeqCst);
        if !suppress {
            inner(warning);
        }
    })
}

/// 本番の `HostProcessConfig`。各種既定値のまま、egress 隔離の水準と警告の出力先だけを足す。
/// 警告（`best-effort` で隔離できず隔離なしで起動するとき）は共有の通知先（stderr へ英語 1 行）へ渡す。
fn production_config(
    binary: HostBinary,
    egress: EgressIsolationMode,
    warning: WarningSink,
) -> HostProcessConfig {
    HostProcessConfig::new(binary)
        .with_egress_isolation(egress)
        .with_isolation_warning(warning)
}

/// [`select_renderer_with`] に egress 隔離の前倒し判定を足した本番の入口。
///
/// ホストが解決でき、かつ `required` のときだけ `probe`（本番は `probe_system`。結果はキャッシュ
/// 済み）を呼び、隔離できなければ [`StartupError::RenderIsolation`]。`HostProcess` の起動時にも
/// 同じ判定が走る（二重の防御）。`probe` はテストが実コマンドを呼ばないための注入点。
///
/// 続けて、ホストが解決できたときだけ `check_version`（本番は `version::check_host_version`）で
/// ホストの版が CLI と一致するか確かめ、不一致・検証不能なら [`StartupError::RenderHostVersion`]
/// （`RENDER-3`・`SEC-2`・#1540）。`probe` が先なのは、隔離できない `required` 環境でホストを一切
/// 実行しないため。`Disabled`・不正パスでは呼ばない（未検証のバイナリを実行しない）。
#[cfg(test)]
pub(crate) fn select_renderer_checked(
    resolved: Result<HostBinary, HostProcessError>,
    egress: EgressIsolationMode,
    probe: impl FnOnce() -> Result<(), EgressIsolationUnavailable>,
    check_version: impl FnOnce(&HostBinary) -> Result<(), HostVersionError>,
    load_timeout_ms: Option<u32>,
) -> Result<Arc<dyn Renderer>, StartupError> {
    select_renderer_checked_with(
        resolved,
        egress,
        probe,
        check_version,
        load_timeout_ms,
        AllowedTargets::default(),
        |binary| production_config(binary, egress, isolation_warning_sink()),
    )
}

/// [`select_renderer_checked`] に許す宛先の一覧と子プロセス設定の作り方を足した版（本番の設定は版の検査と警告の通知先を共有する）。
///
/// 版の検査が隔離できないと報告した場合（`required` の防御。先行の `probe` と同じ理由）は
/// [`StartupError::RenderIsolation`] に写し、利用者へ既存の隔離エラーと同じ文言を出す。
fn select_renderer_checked_with(
    resolved: Result<HostBinary, HostProcessError>,
    egress: EgressIsolationMode,
    probe: impl FnOnce() -> Result<(), EgressIsolationUnavailable>,
    check_version: impl FnOnce(&HostBinary) -> Result<(), HostVersionError>,
    load_timeout_ms: Option<u32>,
    allowed_targets: AllowedTargets,
    make_config: impl FnOnce(HostBinary) -> HostProcessConfig,
) -> Result<Arc<dyn Renderer>, StartupError> {
    if resolved.is_ok() && egress == EgressIsolationMode::Required {
        probe().map_err(StartupError::RenderIsolation)?;
    }
    if let Ok(binary) = &resolved {
        check_version(binary).map_err(|e| match e {
            HostVersionError::IsolationUnavailable(r) => StartupError::RenderIsolation(r),
            other => StartupError::RenderHostVersion(other),
        })?;
    }
    select_renderer_with(resolved, make_config, load_timeout_ms, allowed_targets)
}

/// 解決結果から描画実装を選ぶ（環境に触れない純粋な部分。テストから直接呼ぶ）。
///
/// - 解決成功: `HostRenderer`（ホストは起動しない。プライベートネットワーク拒否の既定のまま）
/// - 未設定（`Disabled`）: 無効レンダラー
/// - 不正なパスなどその他の失敗: 起動エラー。下位の候補や無効レンダラーへ黙って落とさない（fail-closed）
///
/// `make_config` はテストが一時ディレクトリや短いタイムアウトを差し込むための注入点で、
/// 本番は `HostProcessConfig::new`（各種既定値のまま。cli では緩めない）。
#[cfg(test)]
pub(crate) fn select_renderer(
    resolved: Result<HostBinary, HostProcessError>,
    make_config: impl FnOnce(HostBinary) -> HostProcessConfig,
) -> Result<Arc<dyn Renderer>, StartupError> {
    select_renderer_with(resolved, make_config, None, AllowedTargets::default())
}

/// [`select_renderer`] に `load` の上限（ミリ秒。`None` はホスト既定）と許す宛先の一覧を足した版。
pub(crate) fn select_renderer_with(
    resolved: Result<HostBinary, HostProcessError>,
    make_config: impl FnOnce(HostBinary) -> HostProcessConfig,
    load_timeout_ms: Option<u32>,
    allowed_targets: AllowedTargets,
) -> Result<Arc<dyn Renderer>, StartupError> {
    match resolved {
        Ok(binary) => Ok(Arc::new(HostRenderer::new(host_renderer_config(
            make_config(binary),
            load_timeout_ms,
            allowed_targets,
        )))),
        Err(HostProcessError::Disabled) => Ok(Arc::new(DisabledRenderer::new())),
        Err(e) => Err(StartupError::RenderHost(e)),
    }
}

/// 子プロセス設定・`load` の上限・許す宛先の一覧から `HostRenderer` の設定を作る（テストが設定値を直接確かめられるよう分離）。
fn host_renderer_config(
    process: HostProcessConfig,
    load_timeout_ms: Option<u32>,
    allowed_targets: AllowedTargets,
) -> HostRendererConfig {
    HostRendererConfig::new(process)
        .with_load_timeout_ms(load_timeout_ms)
        .with_allowed_targets(allowed_targets)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::tests::support::{FixedStore, TempDir};
    use crate::server::{RENDER_HOST_INVALID_MESSAGE, open_app_state_with};
    use fandhe_browser_core::NavigationResult;
    use fandhe_browser_core::PageScriptHandle;
    use fandhe_browser_core::render::{RenderError, ScreenshotOptions};
    use fandhe_browser_render::host_process::{InvalidBinaryReason, resolve_host_binary};
    use std::ffi::OsStr;

    fn commit_page(app: &fandhe_browser_core::AppState) {
        let g = app.navigation().begin_navigation().unwrap();
        app.navigation()
            .commit_navigation(g, NavigationResult::new("https://example.com/", "<p>x</p>"))
            .unwrap();
    }

    /// `RENDER-3`: 未設定ならホストを起動せず、描画は `RenderingDisabled` になる。
    #[test]
    fn render3_unset_host_yields_rendering_disabled() {
        let renderer = select_renderer(Err(HostProcessError::Disabled), HostProcessConfig::new)
            .expect("disabled is not an error");
        let dir = TempDir::new();
        let app = open_app_state_with(
            &FixedStore(dir.path.clone()),
            PageScriptHandle::disabled(),
            fandhe_browser_core::ScriptContextHandle::disabled(),
            renderer,
            false,
            &[],
            &fandhe_browser_core::AllowedTargets::default(),
        )
        .unwrap();
        commit_page(&app);
        let err = app
            .capture_screenshot(&ScreenshotOptions::default())
            .unwrap_err();
        assert!(matches!(err, RenderError::RenderingDisabled), "{err:?}");
    }

    /// `RENDER-3`・`PLUG-1`: 相対パスは設定・環境変数のどちらでも起動エラーで、PATH 探索はしない。
    /// 表示は固定文言で入力値を含まない。
    #[test]
    fn render3_relative_host_path_is_startup_error_without_path() {
        let cases = [
            resolve_host_binary(Some(Path::new("fandhe-browser-servo-host")), None, None),
            resolve_host_binary(None, Some(OsStr::new("relative/host")), None),
        ];
        for resolved in cases {
            let err = select_renderer(resolved, HostProcessConfig::new)
                .err()
                .expect("relative path must be rejected");
            assert!(matches!(
                err,
                StartupError::RenderHost(HostProcessError::InvalidHostBinary(
                    InvalidBinaryReason::NotAbsolute
                ))
            ));
            let shown = err.to_string();
            assert_eq!(shown, RENDER_HOST_INVALID_MESSAGE);
            assert!(!shown.contains("relative"));
        }
    }

    /// `RENDER-3`: ホストパスが与えられると `AppState` 経由の描画呼び出しがホストの起動に届く。
    /// 構築時には起動しない（遅延起動）。偽ホストは hello を返さず終了するため `HostExitedBeforeHello`。
    /// unix 限定なのは偽実行ファイル（シェルスクリプト）の仕組みが unix 依存のため
    /// （3 OS での完全な往復は #237・TASK-38.8a）。
    #[cfg(unix)]
    #[test]
    fn render3_host_is_spawned_lazily_and_reached_via_app_state() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new();
        let root = tmp.owned.join("host");
        std::fs::create_dir(&root).unwrap();
        let script = root.join("fake-host");
        // HostProcess の cwd は temp_root 配下の専用ディレクトリ。その親に到達印を残す。
        std::fs::write(&script, "#!/bin/sh\n: > ../reached\nexit 0\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let temp_root = tmp.owned.join("work");
        std::fs::create_dir(&temp_root).unwrap();

        let resolved = resolve_host_binary(Some(&script), None, None);
        let renderer = select_renderer(resolved, |b| {
            // 偽ホストは WorkDir の親（隔離すると `/tmp` ごと隠れる）へ到達印を書くため、実環境の
            // bwrap の有無で挙動が変わらないよう隔離なしに固定する（#1485。本テストは遅延起動の確認）。
            HostProcessConfig::new(b)
                .with_temp_root(temp_root.clone())
                .with_isolation_probe(
                    fandhe_browser_render::host_process::IsolationProbe::Unavailable(
                        EgressIsolationUnavailable::SandboxToolNotFound,
                    ),
                )
                .with_isolation_warning(Arc::new(|_| {}))
        })
        .expect("host resolves");
        let app = open_app_state_with(
            &FixedStore(tmp.path.clone()),
            PageScriptHandle::disabled(),
            fandhe_browser_core::ScriptContextHandle::disabled(),
            renderer,
            false,
            &[],
            &fandhe_browser_core::AllowedTargets::default(),
        )
        .unwrap();
        commit_page(&app);
        let reached = temp_root.join("reached");
        assert!(
            !reached.exists(),
            "host must not start before a render call"
        );

        let err = app
            .capture_screenshot(&ScreenshotOptions::default())
            .unwrap_err();
        assert!(matches!(err, RenderError::HostExitedBeforeHello), "{err:?}");
        assert!(reached.exists(), "host must have been spawned");
    }

    /// `RENDER-3`・#1436: `required` で隔離できなければ、ホストを起動せず起動エラー（英語・パスなし）。
    #[test]
    fn render3_required_without_isolation_is_startup_error() {
        let binary = resolve_host_binary(Some(&std::env::current_exe().unwrap()), None, None)
            .expect("absolute existing path resolves");
        let err = select_renderer_checked(
            Ok(binary),
            EgressIsolationMode::Required,
            || Err(EgressIsolationUnavailable::SandboxToolNotFound),
            |_| panic!("version check must not run"),
            None,
        )
        .err()
        .expect("required must refuse");
        assert!(matches!(
            err,
            StartupError::RenderIsolation(EgressIsolationUnavailable::SandboxToolNotFound)
        ));
        assert_eq!(
            err.to_string(),
            "render host egress isolation is required but unavailable: \
             sandbox tool (bwrap or sandbox-exec) was not found"
        );
    }

    /// `RENDER-3`・#1436: `best-effort` は判定を呼ばず（隔離できなくても）`HostRenderer` を返す。
    /// `required` でも未設定ホスト（`Disabled`）なら判定を呼ばず無効レンダラー。
    #[test]
    fn render3_best_effort_and_disabled_skip_the_probe() {
        let binary = resolve_host_binary(Some(&std::env::current_exe().unwrap()), None, None)
            .expect("absolute existing path resolves");
        let never = || -> Result<(), EgressIsolationUnavailable> { panic!("probe must not run") };
        select_renderer_checked(
            Ok(binary),
            EgressIsolationMode::BestEffort,
            never,
            |_| Ok(()),
            None,
        )
        .expect("best-effort starts regardless");
        let page = fandhe_browser_core::render::PageRef::new("https://a.example/");
        let disabled = select_renderer_checked(
            Err(HostProcessError::Disabled),
            EgressIsolationMode::Required,
            never,
            |_| panic!("version check must not run"),
            None,
        )
        .expect("disabled is not an error");
        assert!(matches!(
            disabled.load(&page),
            Err(RenderError::RenderingDisabled)
        ));
    }

    /// `RENDER-3`・#1436: `required` で隔離できる環境（probe が Ok）なら通常どおり `HostRenderer`。
    #[test]
    fn render3_required_with_isolation_available_builds_renderer() {
        let binary = resolve_host_binary(Some(&std::env::current_exe().unwrap()), None, None)
            .expect("absolute existing path resolves");
        select_renderer_checked(
            Ok(binary),
            EgressIsolationMode::Required,
            || Ok(()),
            |_| Ok(()),
            None,
        )
        .expect("required with isolation available");
    }

    /// `RENDER-3`・#1540: 版の検査が失敗したら `RenderHostVersion` の起動エラー（不正パスでは呼ばれない）。
    #[test]
    fn render3_version_check_failure_is_startup_error() {
        let binary = resolve_host_binary(Some(&std::env::current_exe().unwrap()), None, None)
            .expect("absolute existing path resolves");
        let err = select_renderer_checked(
            Ok(binary),
            EgressIsolationMode::BestEffort,
            || Ok(()),
            |_| {
                Err(HostVersionError::Mismatch {
                    host: "9.9.9".into(),
                })
            },
            None,
        )
        .err()
        .expect("mismatch must refuse");
        assert!(matches!(
            err,
            StartupError::RenderHostVersion(HostVersionError::Mismatch { .. })
        ));
        assert!(err.to_string().contains("the render host is 9.9.9"));
        let relative = resolve_host_binary(Some(Path::new("relative-host")), None, None);
        assert!(matches!(
            select_renderer_checked(
                relative,
                EgressIsolationMode::BestEffort,
                || Ok(()),
                |_| panic!("version check must not run"),
                None,
            ),
            Err(StartupError::RenderHost(_))
        ));
    }

    /// 偽ホストを作る（`--version` に版を返し、起動引数を記録する）。ETXTBSY のやり直しは呼び出し側。
    #[cfg(unix)]
    fn recording_host(dir: &Path, version: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("fake-host");
        let log = dir.join("args.log");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho \"$@\" >> '{}'\necho 'fandhe-browser-servo-host {version}'\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    /// `RENDER-3`・#1540: 本番の 2 つの入口が実際に版を検査する。一致なら `--version` を 1 回だけ実行し、
    /// ホスト本体（`--stdio`）は描画要求まで起動しない。
    #[cfg(unix)]
    #[test]
    fn render3_production_entrypoints_check_host_version() {
        let ok_ver = env!("CARGO_PKG_VERSION");
        for with_timeout in [false, true] {
            let tmp = TempDir::new();
            let host = recording_host(&tmp.owned, ok_ver);
            let call = |p: &Path| {
                let mut last = None;
                for _ in 0..20 {
                    // 隔離の有無は実環境の bwrap に左右させない（隔離下の観測は render 側のテストが持つ）。
                    let r = renderer_from_process_inner(
                        Some(p),
                        with_timeout.then_some(1_000),
                        AllowedTargets::default(),
                        EgressIsolationMode::BestEffort,
                        IsolationProbe::Unavailable(
                            EgressIsolationUnavailable::SandboxToolNotFound,
                        ),
                        false,
                    );
                    if matches!(
                        r,
                        Err(StartupError::RenderHostVersion(
                            HostVersionError::SpawnFailed(std::io::ErrorKind::ExecutableFileBusy)
                        ))
                    ) {
                        std::thread::sleep(std::time::Duration::from_millis(50));
                        continue;
                    }
                    last = Some(r);
                    break;
                }
                last.expect("retries exhausted")
            };
            call(&host).expect("matching version builds a renderer");
            let log = std::fs::read_to_string(tmp.owned.join("args.log")).unwrap();
            assert_eq!(log, "--version\n", "with_timeout={with_timeout}");

            let bad = TempDir::new();
            let bad_host = recording_host(&bad.owned, "0.0.0-other");
            let err = call(&bad_host).err().expect("mismatch must fail");
            assert!(
                matches!(
                    err,
                    StartupError::RenderHostVersion(HostVersionError::Mismatch { ref host })
                        if host == "0.0.0-other"
                ),
                "{err:?}"
            );
        }
    }

    /// `CDP-8`・`RENDER-3`: 一覧つきの `launch` の組は、版の照合（`--version`）を 1 回だけ行う。
    #[cfg(unix)]
    #[test]
    fn cdp8_listed_launch_checks_host_version_once() {
        let tmp = TempDir::new();
        let host = recording_host(&tmp.owned, env!("CARGO_PKG_VERSION"));
        let targets = AllowedTargets::new([fandhe_browser_core::AllowedTarget::parse(
            "http://127.0.0.1:8080",
        )
        .unwrap()]);
        let mut result = None;
        for _ in 0..20 {
            let r = renderers_for_listed_launch_inner(
                Some(&host),
                targets.clone(),
                EgressIsolationMode::BestEffort,
                IsolationProbe::Unavailable(EgressIsolationUnavailable::SandboxToolNotFound),
            );
            // 書いた直後のスクリプトの実行は ETXTBSY で失敗し得る（上の試験と同じ再試行）。
            if matches!(
                r,
                Err(StartupError::RenderHostVersion(
                    HostVersionError::SpawnFailed(std::io::ErrorKind::ExecutableFileBusy)
                ))
            ) {
                std::thread::sleep(std::time::Duration::from_millis(50));
                continue;
            }
            result = Some(r);
            break;
        }
        result
            .expect("retries exhausted")
            .expect("matching version builds both renderers");
        let log = std::fs::read_to_string(tmp.owned.join("args.log")).unwrap();
        assert_eq!(log, "--version\n");
    }

    /// `RENDER-3`・#1553: 版の検査が「隔離できない」と報告したら、既存の隔離エラーと同じ文言の起動エラーになる。
    #[test]
    fn render3_version_isolation_unavailable_maps_to_render_isolation_error() {
        let binary = resolve_host_binary(Some(&std::env::current_exe().unwrap()), None, None)
            .expect("absolute existing path resolves");
        let err = select_renderer_checked(
            Ok(binary),
            EgressIsolationMode::Required,
            || Ok(()),
            |_| {
                Err(HostVersionError::IsolationUnavailable(
                    EgressIsolationUnavailable::SandboxToolNotFound,
                ))
            },
            None,
        )
        .err()
        .expect("must refuse");
        assert!(matches!(
            err,
            StartupError::RenderIsolation(EgressIsolationUnavailable::SandboxToolNotFound)
        ));
        assert_eq!(
            err.to_string(),
            "render host egress isolation is required but unavailable: \
             sandbox tool (bwrap or sandbox-exec) was not found"
        );
    }

    /// `RENDER-3`・#1553: 共有の通知先は `Unisolated` を 1 回に抑え、`TmpfsUnlimited` は毎回通す。
    #[test]
    fn render3_unisolated_warning_is_reported_once_across_version_check_and_host() {
        use fandhe_browser_render::host_process::TmpfsUnlimitedReason;
        use std::sync::Mutex;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let shared = dedup_unisolated(Arc::new(move |w| sink.lock().unwrap().push(w)));
        let unisolated =
            EgressIsolationWarning::Unisolated(EgressIsolationUnavailable::UnsupportedPlatform);
        let tmpfs = EgressIsolationWarning::TmpfsUnlimited(TmpfsUnlimitedReason::SizeUnsupported);
        shared(unisolated); // 版の検査
        shared(unisolated); // HostProcess
        shared(tmpfs);
        shared(tmpfs);
        assert_eq!(*seen.lock().unwrap(), vec![unisolated, tmpfs, tmpfs]);
    }

    /// `RENDER-3`・#1436: 設定ファイルの `[rendering] egress_isolation` が cli の起動設定から読める。
    #[test]
    fn render3_egress_isolation_is_read_from_startup_config() {
        use crate::startup_config::load_startup_config_from;
        let dir = TempDir::new();
        let path = dir.owned.join("c.toml");
        std::fs::write(&path, "[rendering]\negress_isolation = \"required\"\n").unwrap();
        let config = load_startup_config_from(Some(path.clone().into_os_string())).expect("ok");
        assert_eq!(
            config.rendering().egress_isolation(),
            EgressIsolationMode::Required
        );
        std::fs::write(&path, "[rendering]\negress_isolation = \"strict\"\n").unwrap();
        assert!(load_startup_config_from(Some(path.into_os_string())).is_err());
        assert_eq!(
            load_startup_config_from(None)
                .expect("unset")
                .rendering()
                .egress_isolation(),
            EgressIsolationMode::BestEffort
        );
    }

    /// `CLI-1`・`RENDER-4`: `load` の上限は `HostRendererConfig` まで届く。未指定は `None`（ホスト既定）。
    /// `HostRendererConfig` に getter が無いため、`Debug` 出力で設定値を確かめる。
    #[test]
    fn cli1_load_timeout_reaches_host_renderer_config() {
        let binary = || {
            resolve_host_binary(Some(&std::env::current_exe().unwrap()), None, None)
                .expect("absolute existing path resolves")
        };
        for (given, shown) in [
            (None, "load_timeout_ms: None"),
            (Some(1_000), "load_timeout_ms: Some(1000)"),
            (Some(30_000), "load_timeout_ms: Some(30000)"),
            (Some(60_000), "load_timeout_ms: Some(60000)"),
        ] {
            let config =
                host_renderer_config(HostProcessConfig::new(binary()), given, Default::default());
            let text = format!("{config:?}");
            assert!(text.contains(shown), "{text}");
        }
    }

    /// `CLI-1`・`RENDER-3`・`SEC-2`・TASK-134・MS-12: 一覧は `HostRenderer` の主フレームの検査まで届く。
    /// 一覧外（公開先・ポート違い）の `load` はホストを起動する前に断る。
    #[test]
    fn render3_allowed_targets_reach_host_renderer() {
        let binary = resolve_host_binary(Some(&std::env::current_exe().unwrap()), None, None)
            .expect("absolute existing path resolves");
        let list = AllowedTargets::new([fandhe_browser_core::AllowedTarget::parse(
            "http://127.0.0.1:3000",
        )
        .unwrap()]);
        let renderer =
            select_renderer_with(Ok(binary), HostProcessConfig::new, None, list).unwrap();
        for url in ["https://example.com/", "http://127.0.0.1:3001/"] {
            let page = fandhe_browser_core::render::PageRef::new(url);
            assert!(
                matches!(renderer.load(&page), Err(RenderError::Internal(r)) if r == "url rejected"),
                "{url}"
            );
        }
    }

    /// `CLI-1`: 上限つきの選択でも、未設定は無効レンダラー・不正パスは起動エラーのまま（fail-closed）。
    #[test]
    fn cli1_select_renderer_with_keeps_resolution_semantics() {
        let disabled = select_renderer_with(
            Err(HostProcessError::Disabled),
            HostProcessConfig::new,
            Some(60_000),
            AllowedTargets::default(),
        )
        .expect("disabled is not an error");
        let page = fandhe_browser_core::render::PageRef::new("https://a.example/");
        assert!(matches!(
            disabled.load(&page),
            Err(RenderError::RenderingDisabled)
        ));
        let relative = resolve_host_binary(Some(Path::new("relative-host")), None, None);
        assert!(matches!(
            select_renderer_with(
                relative,
                HostProcessConfig::new,
                Some(60_000),
                AllowedTargets::default()
            ),
            Err(StartupError::RenderHost(
                HostProcessError::InvalidHostBinary(InvalidBinaryReason::NotAbsolute)
            ))
        ));
    }
}
