//! スクリーンショット取得コマンド `screenshot`（TASK-47.5・`CLI-1`・MS-5）。
//!
//! `screenshot [--full-page | --selector <CSS> | --clip <X,Y,W,H>] [--viewport <WxH>] [--timeout <SECONDS>] [--allowed-target <TARGET>]... [--] <URL> <OUTPUT>` はプロセス内で描画ホスト（`render_host` が解決する
//! `HostRenderer`）へ URL を 1 回読み込ませ、PNG を `OUTPUT` に書いて 1 行を stdout へ出し終了する（one-shot。理由は navigate.rs と同じで
//! 実行中の `launch` や直前の `navigate` のページは参照できない）。取得は描画ホストが行うので `navigate::fetch_page` は使わない（`CLI-1`。`cfg(target_os)` 分岐は置かない）。
//!
//! 副作用を最後に置く fail-fast の順に処理する（引数解析 → 出力先検証 → URL の事前検証〔SSRF 含む〕→ レンダラー解決 → load → capture → 排他的書き込み）。
//! 上書きは拒否する（`create_new` = O_EXCL / CREATE_NEW）。検証と書き込みの間の競合やシンボリックリンク経由の既存ファイル破壊を 3 OS で同じく防ぐ。
//! `--timeout` は `load` の上限だけを 1〜60 秒の 10 進整数で指定する（既定はホストの 30 秒。上限超過は丸めず usage エラー。`RENDER-4`・設計 §2.4）。
//!
//! # スタブについて（REPAIR-3）
//!
//! - 出力形式 `width=<W> height=<H> bytes=<N> url=<final_url>` は暫定（`CLI-3` の確定と合わせて見直す）。
//!   `--profile-dir`（TASK-47.6）はプロファイルを開いて `profile.lock` を保持するだけ。ページは描画ホストが取得するので、
//!   プロファイルの Cookie は付かない（`PROF-7`）
//! - `--full-page`（`RENDER-9`・TASK-134・MS-12）: ページ全体を撮る（既定はビューポート）。横にはみ出した部分は写らず、
//!   上限（高さ 16384・総画素数 33,554,432）超えは切り詰めず失敗する（設計 `servo-host-design.md` §2.3）
//! - `--selector <CSS>`（`RENDER-9`・TASK-134・MS-12）: 最初の一致要素の境界ボックスだけを撮る（`--full-page` とは排他）。
//!   セレクタは untrusted で、長さ 1〜1024 バイトを解析時に確かめ、表示に含めない。ホストが `hello` で対応を示さなければ代わりに撮らず失敗する
//! - `--clip X,Y,WIDTH,HEIGHT`（`RENDER-9`・TASK-134）: 文書の左上からの範囲だけを撮る（`--full-page`・`--selector` とは排他）。
//!   全ページの画像の外は断る。ホストが `screenshot.page_clip` を載せなければ代わりに撮らず失敗する
//! - `--viewport WIDTHxHEIGHT`（`RENDER-8`・`SEC-2`・TASK-133・MS-12）: 描く画面の大きさ（CSS px。既定 1280x800）。変えるのは
//!   幅と高さだけで、倍率・タッチ・UA は変えない。撮る範囲のオプションと併用でき、範囲はその大きさで組んだページから取る。
//!   ホストが `set_viewport` を載せなければ、既定でない大きさはページを開く前に失敗し、既定の大きさは撮った画像の
//!   大きさが違えば失敗する（後者は `--viewport` なしでも同じ。全ページ・要素・範囲の撮影は比べない）
//! - `--allowed-target <TARGET>`（`CLI-1`・`RENDER-3`・`SEC-2`・TASK-134・MS-12）: 既定で断る内側の宛先のうち、開いてよいものを
//!   1 件ずつ足す（[`take_allowed_target`]）。指定した起動では主フレームを一覧の中に限る。一覧はこの引数だけで決める
//! - 未対応: `--timeout=<N>` 形式・上書きオプション・stdout への出力（`-`）・スケール・`screenshot --help`
//! - DNS 名がプライベート IP へ解決される場合とリバインディングは `HostRenderer` の既知の制約（設計 `servo-host-design.md` §2.5・§13）

use std::fmt;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{MAIN_SEPARATOR, Path, PathBuf};

use fandhe_browser_core::render::{
    ImageFormat, PageRef, RenderError, Renderer, Screenshot, ScreenshotOptions,
};
use fandhe_browser_core::{AllowedTarget, AllowedTargets, check_main_frame_url};
use fandhe_browser_render::protocol::{
    MAX_IMAGE_DIM, MAX_LOAD_TIMEOUT_MS, MAX_URL_BYTES, ScreenshotParams, ViewportParams,
};

use super::navigate::NavigateError;
use super::profile::{self, ProfileSelection};
use super::{CommandArgs, CommandError, CommandOutcome, CommandSpec, UsageError};
use crate::render_host;

/// 登録表（[`super::COMMANDS`]）へ載せる仕様。
pub(crate) const SPEC: CommandSpec = CommandSpec {
    name: "screenshot",
    summary: "Render a URL once and save a PNG screenshot to a file",
    run,
};

/// `screenshot` の解析済みオプション。#287 のプロファイル指定の拡張点。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) struct ScreenshotCommandOptions {
    /// 描画対象 URL。
    pub(crate) url: String,
    /// 出力先ファイルパス（PNG）。
    pub(crate) output: PathBuf,
    /// プロファイルの選択（`--profile-dir`）。
    pub(crate) profile: ProfileSelection,
    /// ページ読み込み（`load`）の上限（ミリ秒。`--timeout` の秒数を変換済み）。
    /// `None` はホスト既定（30 秒）。スクリーンショット段階の上限には効かない。
    pub(crate) load_timeout_ms: Option<u32>,
    /// ページ全体を撮る（`--full-page`。`RENDER-9`）。`false` はビューポートだけ。
    pub(crate) full_page: bool,
    /// 撮る要素のセレクタ（`--selector`。`RENDER-9`）。長さは解析時に検証済み。`full_page` とは排他。
    pub(crate) selector: Option<String>,
    /// 撮る範囲 `[x, y, 幅, 高さ]`（`--clip`。`RENDER-9`）。値は解析時に検証済み。`full_page`・`selector` とは排他。
    pub(crate) clip: Option<[u32; 4]>,
    /// 描く画面の大きさ `(幅, 高さ)`（`--viewport`。`RENDER-8`）。値は解析時に検証済み。`None` は既定（1280x800）。
    pub(crate) viewport: Option<(u32, u32)>,
    /// 開いてよい内側の宛先（`--allowed-target`。`RENDER-3`・`SEC-2`・TASK-134・MS-12）。空なら従来どおり断る。
    pub(crate) allowed_targets: Vec<AllowedTarget>,
}

impl ScreenshotCommandOptions {
    /// 起動引数の一覧を core の型にする（`RENDER-3`・`SEC-2`・TASK-134・MS-12）。
    fn allowed_targets(&self) -> AllowedTargets {
        AllowedTargets::new(self.allowed_targets.iter().copied())
    }
}

/// `--allowed-target` のオプション名。
const ALLOWED_TARGET_OPTION: &str = "--allowed-target";
/// `--allowed-target` の値の名前（欠落エラーの表示用）。
const ALLOWED_TARGET_VALUE_NAME: &str = "TARGET";
/// `--allowed-target` の件数の上限。
const MAX_ALLOWED_TARGETS: usize = 16;
/// `--allowed-target` の値の長さの上限（バイト）。正しい値は最長でも 60 バイトに満たない。
const MAX_ALLOWED_TARGET_BYTES: usize = 128;

/// `--allowed-target <TARGET>` を 1 つ消費する（`CLI-1`・`CDP-8`・`RENDER-3`・`SEC-2`・TASK-134・MS-12）。該当しなければ `Ok(false)`。
/// `screenshot` と `launch` が共有する。
///
/// - 書式・入れられない宛先の判定: core の [`AllowedTarget::parse`]（`http(s)://<localhost|IP>:<port>`）
/// - エラー: 値の欠落・件数（[`MAX_ALLOWED_TARGETS`]）や長さ（[`MAX_ALLOWED_TARGET_BYTES`]）の超過・解釈できない値。
///   上限は解釈・確保の前に見る。値は表示しない
pub(super) fn take_allowed_target<'a>(
    arg: &str,
    iter: &mut impl Iterator<Item = &'a String>,
    targets: &mut Vec<AllowedTarget>,
) -> Result<bool, UsageError> {
    if arg != ALLOWED_TARGET_OPTION {
        return Ok(false);
    }
    let value = iter
        .next()
        .ok_or(UsageError::MissingArgument(ALLOWED_TARGET_VALUE_NAME))?;
    if value.starts_with('-') {
        return Err(UsageError::MissingArgument(ALLOWED_TARGET_VALUE_NAME));
    }
    let invalid = UsageError::InvalidOptionValue {
        option: ALLOWED_TARGET_OPTION,
    };
    if targets.len() >= MAX_ALLOWED_TARGETS || value.len() > MAX_ALLOWED_TARGET_BYTES {
        return Err(invalid);
    }
    targets.push(AllowedTarget::parse(value).map_err(|_| invalid)?);
    Ok(true)
}

/// `--selector` のオプション名。
const SELECTOR_OPTION: &str = "--selector";
/// `--full-page` のオプション名。
const FULL_PAGE_OPTION: &str = "--full-page";

/// `--selector <CSS>` を 1 つ消費する。該当しなければ `Ok(false)`。重複・値の欠落・長さの範囲外（1〜1024 バイト。
/// render の `ScreenshotParams::element` と同じ検査）は拒否する。値は表示しない（untrusted）。
fn take_selector<'a>(
    arg: &str,
    iter: &mut impl Iterator<Item = &'a String>,
    current: &mut Option<String>,
) -> Result<bool, UsageError> {
    if arg != SELECTOR_OPTION {
        return Ok(false);
    }
    if current.is_some() {
        return Err(UsageError::UnexpectedArgument(arg.to_string()));
    }
    let value = iter.next().ok_or(UsageError::MissingArgument("CSS"))?;
    if value.starts_with('-') {
        return Err(UsageError::MissingArgument("CSS"));
    }
    if ScreenshotParams::element(value).is_err() {
        return Err(UsageError::InvalidOptionValue {
            option: SELECTOR_OPTION,
        });
    }
    *current = Some(value.clone());
    Ok(true)
}

/// `--clip` のオプション名。
const CLIP_OPTION: &str = "--clip";
/// `--clip` の値の名前（欠落エラーの表示用）。
const CLIP_VALUE_NAME: &str = "X,Y,WIDTH,HEIGHT";

/// `--clip` の値を `[x, y, 幅, 高さ]` へ変換する（副作用なし・外部入力）。
///
/// - 書式: カンマ区切りの 4 つの 10 進整数（ASCII 数字だけ。`0` 以外の先頭ゼロ・符号・空白は拒否）
/// - 範囲: 幅・高さは 1 以上。`x + 幅`・`y + 高さ` は [`MAX_IMAGE_DIM`] 以下（全ページの画像の上限。桁あふれも拒否）
/// - ページの外かどうかはホストが見る（文書の大きさは撮るまで分からない）
fn parse_clip(value: &str) -> Result<[u32; 4], UsageError> {
    let invalid = UsageError::InvalidOptionValue {
        option: CLIP_OPTION,
    };
    let mut rect = [0u32; 4];
    let mut parts = value.split(',');
    for slot in &mut rect {
        let part = parts.next().ok_or(invalid.clone())?;
        let bytes = part.as_bytes();
        if bytes.is_empty()
            || !bytes.iter().all(u8::is_ascii_digit)
            || (bytes.len() > 1 && bytes.first() == Some(&b'0'))
        {
            return Err(invalid);
        }
        *slot = part.parse().map_err(|_| invalid.clone())?;
    }
    if parts.next().is_some() {
        return Err(invalid);
    }
    let [x, y, width, height] = rect;
    let fits =
        |start: u32, len: u32| len >= 1 && u64::from(start) + u64::from(len) <= MAX_IMAGE_DIM;
    if !fits(x, width) || !fits(y, height) {
        return Err(invalid);
    }
    Ok(rect)
}

/// 値を 1 つ取るオプション（`--clip`・`--viewport`）を 1 つ消費する。該当しなければ `Ok(false)`。重複指定・値の欠落は拒否する。
fn take_value<'a, T>(
    arg: &str,
    iter: &mut impl Iterator<Item = &'a String>,
    current: &mut Option<T>,
    (option, value_name): (&str, &'static str),
    parse: fn(&str) -> Result<T, UsageError>,
) -> Result<bool, UsageError> {
    if arg != option {
        return Ok(false);
    }
    if current.is_some() {
        return Err(UsageError::UnexpectedArgument(arg.to_string()));
    }
    let value = iter.next().ok_or(UsageError::MissingArgument(value_name))?;
    if value.starts_with('-') {
        return Err(UsageError::MissingArgument(value_name));
    }
    *current = Some(parse(value)?);
    Ok(true)
}

/// `--viewport` のオプション名。
const VIEWPORT_OPTION: &str = "--viewport";
/// `--viewport` の値の名前（欠落エラーの表示用）。
const VIEWPORT_VALUE_NAME: &str = "WIDTHxHEIGHT";

/// `--viewport` の値を `(幅, 高さ)` へ変換する（副作用なし・外部入力）。
///
/// - 書式: 小文字の `x` で区切った 2 つの 10 進整数（ASCII 数字だけ。先頭ゼロ・符号・空白は拒否）
/// - 範囲: render の [`ViewportParams::new`] と同じ（1 辺 1〜16384、総画素数 33,554,432 以下）。丸めず拒否する
fn parse_viewport(value: &str) -> Result<(u32, u32), UsageError> {
    let side = |part: &str| {
        let plain = part.bytes().all(|b| b.is_ascii_digit()) && !part.starts_with('0');
        plain.then(|| part.parse::<u32>().ok()).flatten()
    };
    value
        .split_once('x')
        .and_then(|(width, height)| Some((side(width)?, side(height)?)))
        .filter(|&(width, height)| ViewportParams::new(width, height).is_ok())
        .ok_or(UsageError::InvalidOptionValue {
            option: VIEWPORT_OPTION,
        })
}

/// 撮る範囲のオプション（`--full-page`・`--selector`・`--clip`）は 1 つだけ。2 つ目は先に現れた方と並べて拒否する。
fn claim_area(area: &mut Option<&'static str>, option: &'static str) -> Result<(), UsageError> {
    match *area {
        Some(first) => Err(UsageError::ConflictingOptions {
            first,
            second: option,
        }),
        None => {
            *area = Some(option);
            Ok(())
        }
    }
}

/// `--timeout` のオプション名。
const TIMEOUT_OPTION: &str = "--timeout";
/// `--timeout` の値の名前（欠落エラーの表示用）。
const TIMEOUT_VALUE_NAME: &str = "SECONDS";
/// `--timeout` の最大秒数。render プロトコルの上限（`MAX_LOAD_TIMEOUT_MS`）から導く。
const MAX_TIMEOUT_SECS: u32 = MAX_LOAD_TIMEOUT_MS / 1000;

/// `--timeout` の値（秒）を `load` の上限（ミリ秒）へ変換する（副作用なし・外部入力）。
///
/// ASCII 数字だけの 10 進整数で 1〜[`MAX_TIMEOUT_SECS`] のものだけ受け付ける。`+`・`-`・小数・空白・
/// 非 ASCII 数字・空文字は拒否し、`0` 以外の先頭ゼロも `--port` と揃えて拒否する。範囲外は丸めず拒否する。
fn parse_timeout_secs(value: &str) -> Result<u32, UsageError> {
    let invalid = UsageError::InvalidOptionValue {
        option: TIMEOUT_OPTION,
    };
    let bytes = value.as_bytes();
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return Err(invalid);
    }
    if bytes.len() > 1 && bytes.first() == Some(&b'0') {
        return Err(invalid);
    }
    match value.parse::<u32>() {
        Ok(secs) if (1..=MAX_TIMEOUT_SECS).contains(&secs) => Ok(secs.saturating_mul(1000)),
        _ => Err(invalid),
    }
}

/// `--timeout <SECONDS>` を 1 つ消費する。該当しなければ `Ok(false)`。重複指定・値の欠落は拒否する。
/// 書式の扱いは `--profile-dir`（[`profile::take_profile_dir`]）に揃える。
fn take_timeout<'a>(
    arg: &str,
    iter: &mut impl Iterator<Item = &'a String>,
    current: &mut Option<u32>,
) -> Result<bool, UsageError> {
    if arg != TIMEOUT_OPTION {
        return Ok(false);
    }
    if current.is_some() {
        return Err(UsageError::UnexpectedArgument(arg.to_string()));
    }
    let value = iter
        .next()
        .ok_or(UsageError::MissingArgument(TIMEOUT_VALUE_NAME))?;
    if value.starts_with('-') {
        // 後続のオプションを値として飲み込まない（`-5` などの符号つきも値の欠落として拒否する）。
        return Err(UsageError::MissingArgument(TIMEOUT_VALUE_NAME));
    }
    *current = Some(parse_timeout_secs(value)?);
    Ok(true)
}

/// `screenshot` の引数を解析する（副作用なし）。`--` より後ろはすべて位置引数として扱う。
pub(crate) fn parse_screenshot_args(
    args: &CommandArgs,
) -> Result<ScreenshotCommandOptions, UsageError> {
    let mut positionals: Vec<&String> = Vec::new();
    let mut only_positionals = false;
    let mut profile = ProfileSelection::OsDefault;
    let mut load_timeout_ms = None;
    let mut full_page = false;
    let mut selector = None;
    let mut clip = None;
    let mut viewport = None;
    let mut allowed_targets = Vec::new();
    // 先に指定された撮る範囲のオプション名。
    let mut area = None;
    let mut iter = args.as_slice().iter();
    while let Some(arg) = iter.next() {
        if only_positionals || !arg.starts_with('-') {
            positionals.push(arg);
            continue;
        }
        if profile::take_profile_dir(arg, &mut iter, &mut profile)? {
            continue;
        }
        if take_timeout(arg, &mut iter, &mut load_timeout_ms)?
            || take_allowed_target(arg, &mut iter, &mut allowed_targets)?
        {
            continue;
        }
        if take_selector(arg, &mut iter, &mut selector)? {
            claim_area(&mut area, SELECTOR_OPTION)?;
            continue;
        }
        let names = (VIEWPORT_OPTION, VIEWPORT_VALUE_NAME);
        if take_value(arg, &mut iter, &mut viewport, names, parse_viewport)? {
            continue;
        }
        let names = (CLIP_OPTION, CLIP_VALUE_NAME);
        if take_value(arg, &mut iter, &mut clip, names, parse_clip)? {
            claim_area(&mut area, CLIP_OPTION)?;
            continue;
        }
        match arg.as_str() {
            "--" => only_positionals = true,
            // 重複指定は他のオプションと揃えて拒否する。
            FULL_PAGE_OPTION if full_page => {
                return Err(UsageError::UnexpectedArgument(arg.clone()));
            }
            FULL_PAGE_OPTION => {
                claim_area(&mut area, FULL_PAGE_OPTION)?;
                full_page = true;
            }
            _ => return Err(UsageError::UnknownOption(arg.clone())),
        }
    }
    let mut pos = positionals.into_iter();
    let url = pos.next().ok_or(UsageError::MissingArgument("URL"))?;
    let output = pos.next().ok_or(UsageError::MissingArgument("OUTPUT"))?;
    if let Some(extra) = pos.next() {
        return Err(UsageError::UnexpectedArgument(extra.clone()));
    }
    Ok(ScreenshotCommandOptions {
        url: url.clone(),
        output: PathBuf::from(output),
        profile,
        load_timeout_ms,
        full_page,
        selector,
        clip,
        viewport,
        allowed_targets,
    })
}

/// 出力先パスの不備。パスは表示に含めない（端末出力の安全）。
#[derive(Debug)]
#[non_exhaustive]
pub(crate) enum OutputPathError {
    /// 空文字列。
    Empty,
    /// ファイル名を指していない（末尾が区切り文字・`..`・ルート等）。
    NotAFilePath,
    /// 親ディレクトリが存在しない。
    ParentNotFound,
    /// 親がディレクトリでない。
    ParentNotDirectory,
    /// 出力先がディレクトリとして存在する。
    IsDirectory,
    /// 出力先が既に存在する（ぶら下がりシンボリックリンクを含む）。
    AlreadyExists,
    /// 上記以外の I/O 失敗（権限等）。
    Io(io::Error),
}

impl fmt::Display for OutputPathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "output path is empty",
            Self::NotAFilePath => "output path does not name a file",
            Self::ParentNotFound => "output directory does not exist",
            Self::ParentNotDirectory => "output directory is not a directory",
            Self::IsDirectory => "output path is a directory",
            Self::AlreadyExists => "output file already exists",
            Self::Io(_) => "cannot access output path",
        })
    }
}

impl std::error::Error for OutputPathError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

/// 出力先パスを検証する。ファイルは作らない（書き込み時の `create_new` が最終防御）。
pub(crate) fn validate_output_path(path: &Path) -> Result<(), OutputPathError> {
    let text = path.as_os_str().to_string_lossy();
    if text.is_empty() {
        return Err(OutputPathError::Empty);
    }
    // `Path::file_name` は末尾の区切り文字を無視するため、文字列で明示的に拒否する。
    // Windows の `\\?\` 付きパス（verbatim）では `..` が通常の名前として解釈され `file_name` が
    // `Some("..")` を返すため、末尾の生セグメントも文字列で明示的に検査して 3 OS で揃える。
    let last_segment = text.rsplit(['/', MAIN_SEPARATOR]).next().unwrap_or("");
    if path.file_name().is_none()
        || last_segment == ".."
        || text.ends_with('/')
        || text.ends_with(MAIN_SEPARATOR)
    {
        return Err(OutputPathError::NotAFilePath);
    }
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    match std::fs::metadata(parent) {
        Ok(md) if md.is_dir() => {}
        Ok(_) => return Err(OutputPathError::ParentNotDirectory),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(OutputPathError::ParentNotFound);
        }
        Err(e) => return Err(OutputPathError::Io(e)),
    }
    match std::fs::symlink_metadata(path) {
        Ok(md) if md.is_dir() => Err(OutputPathError::IsDirectory),
        Ok(_) => Err(OutputPathError::AlreadyExists),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(OutputPathError::Io(e)),
    }
}

/// `screenshot` の失敗。入力値・ホスト由来の詳細文字列は表示に含めない。
#[derive(Debug)]
#[non_exhaustive]
pub(crate) enum ScreenshotError {
    /// URL の長さ・形式・SSRF 検査の失敗（文言は navigate と揃える）。
    Navigate(NavigateError),
    /// `about:blank` は描画対象の文書が無い。
    NoDocument,
    /// URL に userinfo（`user:pass@`）が含まれる。render プロトコルが拒否する入力のため事前に弾く。
    UserinfoNotAllowed,
    /// 出力先パスの不備。
    OutputPath(OutputPathError),
    /// 描画の失敗。
    Render(RenderError),
    /// `--full-page` を、全ページの撮影を `hello` に載せないホスト（旧版）に求めた（`RENDER-9`）。
    /// ビューポートで代わりに撮らない。
    FullPageUnsupported,
    /// `--selector` を、要素の撮影を `hello` に載せないホスト（旧版）に求めた（`RENDER-9`）。代わりに撮らない。
    ElementUnsupported,
    /// `--clip` を、`load` のページの範囲の撮影を `hello` に載せないホスト（旧版）に求めた（`RENDER-9`）。代わりに撮らない。
    ClipUnsupported,
    /// `--clip` の範囲が全ページの画像の外にはみ出した（ホストの `invalid_params`。`RENDER-9`）。
    ClipOutsidePage,
    /// `--viewport` を、大きさの指定を `hello` に載せないホスト（旧版）に求めた（`RENDER-8`）。既定の大きさで代わりに撮らない。
    /// 既定の大きさを求めたのに、そのホストが違う大きさで撮ったときも同じ。
    ViewportUnsupported,
    /// PNG 以外の形式が返った。
    UnsupportedFormat,
    /// ファイル書き込みの失敗。
    Write(io::Error),
}

/// ホスト未解決時の表示（CLI-1・RENDER-5）。`harness/cli-conformance` が完全一致で比較する。
/// 版は含めない（開発版で crates.io に無い版を案内しないため）。
const RENDER_HOST_NOT_FOUND_MESSAGE: &str = "rendering is not available (render host not found; set FANDHE_BROWSER_RENDER_HOST, or on macOS/Linux run 'cargo install fandhe-browser-servo-host --locked')";

/// ホストが `hello` の前に終了したときの表示（RENDER-3・TASK-38・#1539）。CLI の版はコンパイル時定数で、
/// 実行時の値（URL・パス・stderr）は含めない。Windows は `cargo install` の対象外のため案内しない。
const RENDER_HOST_EXITED_BEFORE_HELLO_MESSAGE: &str = concat!(
    "render host exited before completing startup; its version may not match this CLI (",
    env!("CARGO_PKG_VERSION"),
    "). Install the same version: on macOS/Linux run 'cargo install fandhe-browser-servo-host --version ",
    env!("CARGO_PKG_VERSION"),
    " --locked --force'; if FANDHE_BROWSER_RENDER_HOST is set, point it at the new binary"
);

/// 旧ホストに `--full-page` を求めたときの表示（`RENDER-9`）。版の不一致は起動前に別の文言で落ちるため、ここに届くのは
/// 版が同じで全ページの撮影を持たない古いビルドだけ。版は案内せず、ホストの入れ直しを促す。
const FULL_PAGE_UNSUPPORTED_MESSAGE: &str =
    "render host does not support full-page screenshots; reinstall or rebuild the render host";
/// 旧ホストに `--selector` を求めたときの表示（`RENDER-9`）。理由は [`FULL_PAGE_UNSUPPORTED_MESSAGE`] と同じ。
const ELEMENT_UNSUPPORTED_MESSAGE: &str =
    "render host does not support element screenshots; reinstall or rebuild the render host";
/// 旧ホストに `--clip` を求めたときの表示（`RENDER-9`）。理由は [`FULL_PAGE_UNSUPPORTED_MESSAGE`] と同じ。
const CLIP_UNSUPPORTED_MESSAGE: &str =
    "render host does not support clip screenshots; reinstall or rebuild the render host";
/// 旧ホストに `--viewport` を求めたときの表示（`RENDER-8`）。理由は [`FULL_PAGE_UNSUPPORTED_MESSAGE`] と同じ。
const VIEWPORT_UNSUPPORTED_MESSAGE: &str =
    "render host does not support setting the viewport size; reinstall or rebuild the render host";
/// `--clip` の範囲がページの外にはみ出したときの表示（`RENDER-9`）。
const CLIP_OUTSIDE_PAGE_MESSAGE: &str = "the clip area is outside the page";

impl fmt::Display for ScreenshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Navigate(e) => write!(f, "{e}"),
            Self::NoDocument => {
                f.write_str("screenshot requires a fetched document (about:blank has no content)")
            }
            Self::UserinfoNotAllowed => f.write_str("URL must not contain userinfo"),
            Self::OutputPath(e) => write!(f, "{e}"),
            Self::Render(e) => f.write_str(match e {
                RenderError::RenderingDisabled => RENDER_HOST_NOT_FOUND_MESSAGE,
                RenderError::HostExitedBeforeHello => RENDER_HOST_EXITED_BEFORE_HELLO_MESSAGE,
                RenderError::Timeout => "render timed out",
                RenderError::HostUnavailable => "render host is unavailable",
                RenderError::ProtocolMismatch => "render host protocol mismatch",
                RenderError::PageNotLoaded => "page could not be loaded for rendering",
                // 全ページの大きさ・PNG の上限超過（`RENDER-9`）。画像は切り詰めない。
                RenderError::TooLarge => {
                    "screenshot exceeds the size limit (the image is not truncated)"
                }
                // 要素の撮影（`--selector`。`RENDER-9`）。セレクタの値は出さない。
                RenderError::ElementNotFound => "no element matches the selector",
                RenderError::NotActionable => "the element has no visible area to capture",
                _ => "rendering failed",
            }),
            Self::FullPageUnsupported => f.write_str(FULL_PAGE_UNSUPPORTED_MESSAGE),
            Self::ElementUnsupported => f.write_str(ELEMENT_UNSUPPORTED_MESSAGE),
            Self::ClipUnsupported => f.write_str(CLIP_UNSUPPORTED_MESSAGE),
            Self::ViewportUnsupported => f.write_str(VIEWPORT_UNSUPPORTED_MESSAGE),
            Self::ClipOutsidePage => f.write_str(CLIP_OUTSIDE_PAGE_MESSAGE),
            Self::UnsupportedFormat => f.write_str("unsupported screenshot image format"),
            Self::Write(_) => f.write_str("failed to write screenshot file"),
        }
    }
}

impl std::error::Error for ScreenshotError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Navigate(e) => Some(e),
            Self::OutputPath(e) => Some(e),
            Self::Render(e) => Some(e),
            Self::Write(e) => Some(e),
            Self::NoDocument
            | Self::UserinfoNotAllowed
            | Self::UnsupportedFormat
            | Self::FullPageUnsupported
            | Self::ElementUnsupported
            | Self::ClipUnsupported
            | Self::ViewportUnsupported
            | Self::ClipOutsidePage => None,
        }
    }
}

/// 取得結果。将来の拡張に備え構造体にする（REPAIR-4）。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) struct ScreenshotOutput {
    /// リダイレクト後の最終 URL（ホストが userinfo 拒否で検証済み）。
    pub(crate) final_url: String,
    /// 画像の幅（ピクセル）。
    pub(crate) width: u32,
    /// 画像の高さ（ピクセル）。
    pub(crate) height: u32,
    /// 書き込んだ PNG のバイト数。
    pub(crate) bytes: usize,
}

impl ScreenshotOutput {
    /// 暫定の 1 行形式で書き出す（スタブ節参照）。出力パスは表示しない。
    pub(crate) fn write_line(&self, out: &mut impl Write) -> io::Result<()> {
        writeln!(
            out,
            "width={} height={} bytes={} url={}",
            self.width, self.height, self.bytes, self.final_url
        )
    }
}

/// URL の事前検証。長さ → `about:blank` → scheme・IP リテラル・localhost（SSRF 既定拒否）。
/// ネットワークには出ない。`allowed_targets` が空でなければ、主フレームとして一覧の中に限る
/// （core の `check_main_frame_url`。`RENDER-3`・`SEC-2`・TASK-134・MS-12）。
pub(crate) fn precheck_url(
    url: &str,
    allowed_targets: &AllowedTargets,
) -> Result<(), ScreenshotError> {
    if url.len() > MAX_URL_BYTES {
        return Err(ScreenshotError::Navigate(NavigateError::UrlTooLong {
            limit: MAX_URL_BYTES,
        }));
    }
    if url == "about:blank" {
        return Err(ScreenshotError::NoDocument);
    }
    check_main_frame_url(url, false, allowed_targets)
        .map_err(|e| ScreenshotError::Navigate(NavigateError::Fetch(e)))?;
    // render の `LoadParams` は authority 内の `@` を拒否する（userinfo 禁止）。同じ条件で事前に弾き、
    // ホスト起動後の汎用 `rendering failed` にしない。資格情報の値は表示しない。
    let lower = url.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("http://")
        .or_else(|| lower.strip_prefix("https://"))
        .unwrap_or("");
    if rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .contains('@')
    {
        return Err(ScreenshotError::UserinfoNotAllowed);
    }
    Ok(())
}

/// 中核。URL 検証 → load → capture。レンダラーを注入できる形にしてモックでテストする。
pub(crate) fn capture_with(
    renderer: &dyn Renderer,
    options: &ScreenshotCommandOptions,
) -> Result<(Screenshot, String), ScreenshotError> {
    precheck_url(&options.url, &options.allowed_targets())?;
    if let Some((width, height)) = options.viewport {
        renderer
            .set_viewport(width, height)
            .map_err(ScreenshotError::Render)?;
    }
    let load = renderer
        .load(&PageRef::new(options.url.clone()))
        .map_err(|e| match e {
            // `load` が `Unsupported` になるのは、大きさの指定に対応しないホストを `load` の送信前に断ったときだけ
            // （render の `with_require_viewport`）。
            RenderError::Unsupported if options.viewport.is_some() => {
                ScreenshotError::ViewportUnsupported
            }
            e => ScreenshotError::Render(e),
        })?;
    let mut shot_options = ScreenshotOptions::new().with_full_page(options.full_page);
    if let Some(selector) = &options.selector {
        shot_options = shot_options.with_selector(selector.clone());
    }
    if let Some(clip) = options.clip {
        shot_options = shot_options.with_clip(clip);
    }
    let shot = renderer
        .capture_screenshot(&shot_options)
        .map_err(|e| match e {
            // 静的モードの撮影で `Unsupported` になるのは、`hello` に全ページ・要素・範囲の撮影を載せないホストへ送らずに
            // 断ったときと、`set_viewport` を載せないホストが求めた大きさと違う大きさでビューポートを撮ったときだけ
            // （render の `MethodUnsupported`・`with_require_viewport`）。
            RenderError::Unsupported if options.full_page => ScreenshotError::FullPageUnsupported,
            RenderError::Unsupported if options.selector.is_some() => {
                ScreenshotError::ElementUnsupported
            }
            RenderError::Unsupported if options.clip.is_some() => ScreenshotError::ClipUnsupported,
            RenderError::Unsupported => ScreenshotError::ViewportUnsupported,
            // 範囲の値は解析時に検証済みで、範囲だけを求めるので、ここの `InvalidParams` はページの外へのはみ出し。
            RenderError::InvalidParams if options.clip.is_some() => {
                ScreenshotError::ClipOutsidePage
            }
            e => ScreenshotError::Render(e),
        })?;
    match shot.format {
        ImageFormat::Png => {}
        _ => return Err(ScreenshotError::UnsupportedFormat),
    }
    Ok((shot, load.final_url().to_string()))
}

/// PNG を排他的に書く（既存ファイルは上書きしない）。失敗時は自分が作ったファイルだけ削除する。
pub(crate) fn write_png(path: &Path, shot: &Screenshot) -> Result<usize, ScreenshotError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| match e.kind() {
            io::ErrorKind::AlreadyExists => {
                ScreenshotError::OutputPath(OutputPathError::AlreadyExists)
            }
            _ => ScreenshotError::Write(e),
        })?;
    let written = file.write_all(&shot.data).and_then(|()| file.sync_all());
    drop(file);
    match written {
        Ok(()) => Ok(shot.data.len()),
        Err(e) => {
            let _ = std::fs::remove_file(path);
            Err(ScreenshotError::Write(e))
        }
    }
}

/// サブコマンド `screenshot` のハンドラ。usage・出力先・URL の誤りではホストを起動しない。
fn run(args: CommandArgs) -> Result<CommandOutcome, CommandError> {
    let options = parse_screenshot_args(&args)?;
    validate_output_path(&options.output)
        .map_err(|e| CommandError::Screenshot(ScreenshotError::OutputPath(e)))?;
    // プロファイル指定の検証（終了コード 2）も副作用・ホスト起動の前に確定させる。
    profile::build_store(&options.profile)?;
    let allowed_targets = options.allowed_targets();
    precheck_url(&options.url, &allowed_targets)?;
    // `[rendering] egress_isolation` を読む。読まないと `required` が黙って無視される抜け穴になる
    // （RENDER-3・#1436）。`launch` と同じ設定ファイル（`FANDHE_BROWSER_CONFIG`）を使うため、
    // 不正な設定はここでも起動エラーになる（ホストを起動する前）。
    let config = crate::startup_config::load_startup_config()?;
    // 指定時のみ開き、コマンド終了までロックを保持する（出力ファイルの書き込みより前）。
    let _profile = profile::open_explicit(&options.profile)?;
    // `--timeout` は `load` の上限だけを変える（スクリーンショット段階の 20 秒は変えない）。
    // 一覧は主フレームの検査と egress プロキシ・ホストの読み込み検査へ届く（`HostRendererConfig::with_allowed_targets`）。
    let renderer = render_host::renderer_for_screenshot(
        None,
        options.load_timeout_ms,
        allowed_targets,
        config.rendering().egress_isolation(),
    )?;
    let (shot, final_url) = capture_with(&*renderer, &options)?;
    let bytes = write_png(&options.output, &shot)?;
    ScreenshotOutput {
        final_url,
        width: shot.width,
        height: shot.height,
        bytes,
    }
    .write_line(&mut io::stdout().lock())
    .map_err(CommandError::Output)?;
    Ok(CommandOutcome::Completed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::COMMANDS;
    use crate::server::tests::support::TempDir;
    use fandhe_browser_core::Error;
    use fandhe_browser_core::render::{
        BoundingBox, DisabledRenderer, ElementRef, ElementVisibility, PageLoad,
    };
    use std::sync::Mutex;

    fn args(v: &[&str]) -> CommandArgs {
        CommandArgs::new(v.iter().map(|s| s.to_string()).collect())
    }

    fn opts(url: &str) -> ScreenshotCommandOptions {
        ScreenshotCommandOptions {
            url: url.to_string(),
            output: PathBuf::from("out.png"),
            profile: ProfileSelection::OsDefault,
            load_timeout_ms: None,
            full_page: false,
            selector: None,
            clip: None,
            viewport: None,
            allowed_targets: Vec::new(),
        }
    }

    type LoadFn = fn() -> Result<PageLoad, RenderError>;
    type ShotFn = fn() -> Result<Screenshot, RenderError>;

    /// 呼び出しを記録するモック。
    struct Mock {
        load_result: LoadFn,
        shot_result: ShotFn,
        loads: Mutex<Vec<String>>,
        full_pages: Mutex<Vec<bool>>,
        selectors: Mutex<Vec<Option<String>>>,
        clips: Mutex<Vec<Option<[u32; 4]>>>,
        /// `set_viewport` の値と、その時点の `load` の回数。
        viewports: Mutex<Vec<(u32, u32, usize)>>,
    }

    impl Mock {
        fn ok() -> Self {
            Self::with(|| Ok(PageLoad::new("https://a.example/")))
        }
        fn with(load_result: LoadFn) -> Self {
            Self {
                load_result,
                shot_result: || {
                    Ok(Screenshot::new(
                        ImageFormat::Png,
                        2,
                        3,
                        vec![0x89, b'P', b'N', b'G', 1, 2, 3],
                    ))
                },
                loads: Mutex::new(Vec::new()),
                full_pages: Mutex::new(Vec::new()),
                selectors: Mutex::new(Vec::new()),
                clips: Mutex::new(Vec::new()),
                viewports: Mutex::new(Vec::new()),
            }
        }
    }

    impl Renderer for Mock {
        fn load(&self, page: &PageRef) -> Result<PageLoad, RenderError> {
            self.loads.lock().unwrap().push(page.url().to_string());
            (self.load_result)()
        }
        fn capture_screenshot(&self, o: &ScreenshotOptions) -> Result<Screenshot, RenderError> {
            self.full_pages.lock().unwrap().push(o.full_page);
            self.selectors.lock().unwrap().push(o.selector.clone());
            self.clips.lock().unwrap().push(o.clip);
            (self.shot_result)()
        }
        fn set_viewport(&self, width: u32, height: u32) -> Result<(), RenderError> {
            let loads = self.loads.lock().unwrap().len();
            self.viewports.lock().unwrap().push((width, height, loads));
            Ok(())
        }
        fn element_visibility(&self, _: &ElementRef) -> Result<ElementVisibility, RenderError> {
            Err(RenderError::ElementNotFound)
        }
        fn bounding_box(&self, _: &ElementRef) -> Result<BoundingBox, RenderError> {
            Err(RenderError::ElementNotFound)
        }
    }

    /// `CLI-1`: screenshot は登録表にちょうど 1 件ある。
    #[test]
    fn cli1_screenshot_is_registered_once() {
        assert_eq!(
            COMMANDS.iter().filter(|c| c.name == "screenshot").count(),
            1
        );
    }

    /// `CLI-1`: 引数解析の正常系。
    #[test]
    fn cli1_screenshot_parse_accepts_profile_dir() {
        let o = parse_screenshot_args(&args(&[
            "--profile-dir",
            "d",
            "https://a.example/",
            "o.png",
        ]))
        .expect("ok");
        assert_eq!(o.profile, ProfileSelection::Explicit("d".into()));
    }

    #[test]
    fn cli1_screenshot_parse_accepts_valid_forms() {
        let base = ScreenshotCommandOptions {
            url: "https://a.example/".into(),
            output: PathBuf::from("o.png"),
            profile: ProfileSelection::OsDefault,
            load_timeout_ms: None,
            full_page: false,
            selector: None,
            clip: None,
            viewport: None,
            allowed_targets: Vec::new(),
        };
        assert_eq!(
            parse_screenshot_args(&args(&["https://a.example/", "o.png"])).unwrap(),
            base
        );
        let dashed = parse_screenshot_args(&args(&["--", "https://a.example/", "-out.png"]));
        assert_eq!(dashed.unwrap().output, PathBuf::from("-out.png"));
    }

    /// `CLI-1`: 引数解析の異常系。
    #[test]
    fn cli1_screenshot_parse_rejects_invalid_forms() {
        assert_eq!(
            parse_screenshot_args(&args(&[])).unwrap_err(),
            UsageError::MissingArgument("URL")
        );
        assert_eq!(
            parse_screenshot_args(&args(&["https://a.example/"])).unwrap_err(),
            UsageError::MissingArgument("OUTPUT")
        );
        assert_eq!(
            parse_screenshot_args(&args(&["u", "o", "x"])).unwrap_err(),
            UsageError::UnexpectedArgument("x".into())
        );
        assert_eq!(
            parse_screenshot_args(&args(&["--bogus", "u", "o"])).unwrap_err(),
            UsageError::UnknownOption("--bogus".into())
        );
        assert_eq!(
            parse_screenshot_args(&args(&["--full-page=1", "u", "o"])).unwrap_err(),
            UsageError::UnknownOption("--full-page=1".into())
        );
        assert_eq!(
            parse_screenshot_args(&args(&["--full-page", "u", "--full-page", "o"])).unwrap_err(),
            UsageError::UnexpectedArgument("--full-page".into())
        );
    }

    /// `CLI-1`・`RENDER-9`: `--full-page` はどの位置でも受け、未指定はビューポートだけ。`--` より後ろは位置引数。
    #[test]
    fn cli1_screenshot_parse_full_page() {
        for form in [
            ["--full-page", "u", "o"],
            ["u", "--full-page", "o"],
            ["u", "o", "--full-page"],
        ] {
            let o = parse_screenshot_args(&args(&form)).expect("ok");
            assert!(o.full_page, "{form:?}");
            assert_eq!((o.url.as_str(), o.output.as_path()), ("u", Path::new("o")));
        }
        assert!(!parse_screenshot_args(&args(&["u", "o"])).unwrap().full_page);
        let o = parse_screenshot_args(&args(&["--", "--full-page", "o"])).expect("ok");
        assert_eq!(o.url, "--full-page");
        assert!(!o.full_page);
    }

    /// `CLI-1`・`RENDER-9`: `--selector` は値を 1 つ取り、長さ 1〜1024 バイトだけ受ける。重複・値の欠落・
    /// `--full-page` との同時指定（順序によらない）は usage エラー。
    #[test]
    fn render9_screenshot_parse_selector() {
        let selector_of = |v: &[&str]| parse_screenshot_args(&args(v)).map(|o| o.selector);
        let max = "a".repeat(1024);
        assert_eq!(selector_of(&["u", "o"]), Ok(None));
        assert_eq!(
            selector_of(&["--selector", "#a b", "u", "o"]),
            Ok(Some("#a b".to_owned()))
        );
        assert_eq!(
            selector_of(&["u", "o", "--selector", &max]),
            Ok(Some(max.clone()))
        );
        let invalid = UsageError::InvalidOptionValue {
            option: "--selector",
        };
        assert_eq!(
            selector_of(&["--selector", "", "u", "o"]),
            Err(invalid.clone())
        );
        let too_long = "a".repeat(1025);
        assert_eq!(
            selector_of(&["--selector", &too_long, "u", "o"]),
            Err(invalid)
        );
        for v in [
            &["u", "o", "--selector"][..],
            &["--selector", "--full-page", "u", "o"],
        ] {
            assert_eq!(
                selector_of(v),
                Err(UsageError::MissingArgument("CSS")),
                "{v:?}"
            );
        }
        assert_eq!(
            selector_of(&["--selector", "#a", "u", "--selector", "#b", "o"]),
            Err(UsageError::UnexpectedArgument("--selector".into()))
        );
        assert_eq!(
            selector_of(&["--full-page", "--selector", "#a", "u", "o"]),
            Err(UsageError::ConflictingOptions {
                first: "--full-page",
                second: "--selector"
            })
        );
        assert_eq!(
            selector_of(&["--selector", "#a", "u", "o", "--full-page"]),
            Err(UsageError::ConflictingOptions {
                first: "--selector",
                second: "--full-page"
            })
        );
    }

    fn clip_of(v: &[&str]) -> Result<Option<[u32; 4]>, UsageError> {
        parse_screenshot_args(&args(v)).map(|o| o.clip)
    }

    /// `CLI-1`・`RENDER-9`: `--clip` は 10 進整数 4 つを受け、境界（`y + 高さ` = 16384）を含む。未指定は `None`。
    #[test]
    fn render9_screenshot_parse_clip_accepts_valid_values() {
        assert_eq!(clip_of(&["u", "o"]), Ok(None));
        assert_eq!(
            clip_of(&["--clip", "0,0,640,200", "u", "o"]),
            Ok(Some([0, 0, 640, 200]))
        );
        assert_eq!(
            clip_of(&["u", "o", "--clip", "10,16383,1,1"]),
            Ok(Some([10, 16383, 1, 1]))
        );
        assert_eq!(
            clip_of(&["u", "--clip", "16383,0,1,16384", "o"]),
            Ok(Some([16383, 0, 1, 16384]))
        );
    }

    /// `CLI-1`・`RENDER-9`: 書式違反・大きさ 0・上限超え・桁あふれは丸めず `InvalidOptionValue`（終了コード 2）。
    #[test]
    fn render9_screenshot_parse_clip_rejects_invalid_values() {
        for bad in [
            "",
            "0,0,640",
            "0,0,640,200,1",
            "0,0,640,",
            ",0,640,200",
            "0,0,0,200",
            "0,0,640,0",
            "0,16384,640,1",
            "0,16000,640,385",
            "16384,0,1,1",
            "0,0,16385,1",
            "4294967295,0,1,1",
            "0,4294967296,1,1",
            "99999999999999999999,0,1,1",
            "+1,0,640,200",
            "0,-0,640,200",
            "01,0,640,200",
            "0, 0,640,200",
            "0,0,640.5,200",
            "0;0;640;200",
            "0x10,0,640,200",
            "\u{665},0,640,200",
        ] {
            let e = clip_of(&["--clip", bad, "u", "o"]).expect_err(bad);
            assert_eq!(
                e,
                UsageError::InvalidOptionValue { option: "--clip" },
                "{bad:?}"
            );
            let ce = CommandError::from(e);
            assert_eq!(
                ce.to_string(),
                "invalid value for option '--clip'; run 'fandhe-browser --help' for usage"
            );
            assert_eq!(
                format!("{:?}", ce.exit_code()),
                format!("{:?}", std::process::ExitCode::from(2))
            );
        }
    }

    /// `CLI-1`・`RENDER-9`: `--clip` の値の欠落・重複指定、`--full-page`・`--selector` との同時指定（順序によらない）は usage エラー。
    #[test]
    fn render9_screenshot_parse_clip_rejects_missing_duplicate_and_conflicts() {
        let missing = UsageError::MissingArgument("X,Y,WIDTH,HEIGHT");
        for v in [
            &["u", "o", "--clip"][..],
            &["--clip", "-1,0,1,1", "u", "o"],
            &["--clip", "--full-page", "u", "o"],
        ] {
            assert_eq!(clip_of(v), Err(missing.clone()), "{v:?}");
        }
        assert_eq!(
            clip_of(&["--clip", "0,0,1,1", "u", "--clip", "0,0,2,2", "o"]),
            Err(UsageError::UnexpectedArgument("--clip".into()))
        );
        assert_eq!(
            clip_of(&["--clip=0,0,1,1", "u", "o"]),
            Err(UsageError::UnknownOption("--clip=0,0,1,1".into()))
        );
        for (v, first, second) in [
            (
                &["--full-page", "--clip", "0,0,1,1", "u", "o"][..],
                "--full-page",
                "--clip",
            ),
            (
                &["--clip", "0,0,1,1", "u", "o", "--full-page"],
                "--clip",
                "--full-page",
            ),
            (
                &["--selector", "#a", "--clip", "0,0,1,1", "u", "o"],
                "--selector",
                "--clip",
            ),
            (
                &["--clip", "0,0,1,1", "--selector", "#a", "u", "o"],
                "--clip",
                "--selector",
            ),
        ] {
            assert_eq!(
                clip_of(v),
                Err(UsageError::ConflictingOptions { first, second }),
                "{v:?}"
            );
        }
        // `--` より後ろは位置引数。
        let o = parse_screenshot_args(&args(&["--", "--clip", "o"])).expect("ok");
        assert_eq!((o.url.as_str(), o.clip), ("--clip", None));
    }

    fn timeout_of(v: &[&str]) -> Result<Option<u32>, UsageError> {
        parse_screenshot_args(&args(v)).map(|o| o.load_timeout_ms)
    }

    /// `CLI-1`・#1301: `--timeout` の正常値（境界 1・60 を含む）は秒からミリ秒へ変換され、未指定は `None`。
    #[test]
    fn cli1_screenshot_timeout_accepts_valid_seconds() {
        for (given, ms) in [("1", 1_000), ("30", 30_000), ("60", 60_000), ("9", 9_000)] {
            let o =
                parse_screenshot_args(&args(&["--timeout", given, "https://a.example/", "o.png"]))
                    .expect(given);
            assert_eq!(o.load_timeout_ms, Some(ms), "{given}");
            assert_eq!(o.url, "https://a.example/");
        }
        assert_eq!(timeout_of(&["u", "o"]), Ok(None));
        // 位置引数の後ろ・`--profile-dir` との併用・`--` の直前でも解析できる。
        assert_eq!(timeout_of(&["u", "--timeout", "5", "o"]), Ok(Some(5_000)));
        assert_eq!(
            timeout_of(&["--profile-dir", "p", "--timeout", "7", "u", "o"]),
            Ok(Some(7_000))
        );
        assert_eq!(
            timeout_of(&["--timeout", "60", "--", "u", "o"]),
            Ok(Some(60_000))
        );
    }

    /// `CLI-1`・#1301: 範囲外・非数・符号・小数・空文字は丸めず `InvalidOptionValue`（終了コード 2）。
    #[test]
    fn cli1_screenshot_timeout_rejects_invalid_values() {
        for bad in [
            "0",
            "61",
            "100",
            "99999999999999999999",
            "abc",
            "10s",
            "+5",
            "5.0",
            "1.5",
            " 5",
            "5 ",
            "",
            "05",
            "00",
            "0x10",
            "\u{665}",
        ] {
            let e = timeout_of(&["--timeout", bad, "u", "o"]).expect_err(bad);
            assert_eq!(
                e,
                UsageError::InvalidOptionValue {
                    option: "--timeout"
                },
                "{bad:?}"
            );
            let ce = CommandError::from(e);
            assert_eq!(
                ce.to_string(),
                "invalid value for option '--timeout'; run 'fandhe-browser --help' for usage"
            );
            assert_eq!(
                format!("{:?}", ce.exit_code()),
                format!("{:?}", std::process::ExitCode::from(2))
            );
        }
    }

    /// `CLI-1`・#1301: 値の欠落（末尾・後続のオプション・符号つき）と重複指定、`--timeout=N` 形式は usage エラー。
    #[test]
    fn cli1_screenshot_timeout_rejects_missing_duplicate_and_equals_form() {
        let missing = UsageError::MissingArgument("SECONDS");
        for a in [
            vec!["u", "o", "--timeout"],
            vec!["--timeout", "--profile-dir", "p", "u", "o"],
            vec!["--timeout", "-5", "u", "o"],
            vec!["--timeout", "--", "u", "o"],
        ] {
            assert_eq!(timeout_of(&a), Err(missing.clone()), "{a:?}");
        }
        assert_eq!(
            timeout_of(&["--timeout", "5", "--timeout", "6", "u", "o"]),
            Err(UsageError::UnexpectedArgument("--timeout".into()))
        );
        assert_eq!(
            timeout_of(&["--timeout=5", "u", "o"]),
            Err(UsageError::UnknownOption("--timeout=5".into()))
        );
    }

    /// `CLI-1`・#1301: `--` より後ろの `--timeout` は位置引数として扱い、オプションとして解釈しない。
    #[test]
    fn cli1_screenshot_timeout_after_double_dash_is_positional() {
        let o = parse_screenshot_args(&args(&["--", "--timeout", "o.png"])).expect("ok");
        assert_eq!(o.url, "--timeout");
        assert_eq!(o.output, PathBuf::from("o.png"));
        assert_eq!(o.load_timeout_ms, None);
        // `--timeout` は OUTPUT、`5` は余分な位置引数になる（値としては消費されない）。
        assert_eq!(
            parse_screenshot_args(&args(&["--", "u", "--timeout", "5"])).unwrap_err(),
            UsageError::UnexpectedArgument("5".into())
        );
    }

    /// `CLI-1`: 存在しないディレクトリ配下は panic せずエラーになる。
    #[test]
    fn cli1_screenshot_output_parent_missing() {
        let dir = TempDir::new();
        let err = validate_output_path(&dir.owned.join("no-such").join("o.png")).unwrap_err();
        assert!(matches!(err, OutputPathError::ParentNotFound), "{err:?}");
        assert_eq!(err.to_string(), "output directory does not exist");
        let cmd = CommandError::Screenshot(ScreenshotError::OutputPath(err));
        assert_eq!(cmd.exit_code(), std::process::ExitCode::FAILURE);
    }

    /// `CLI-1`: 出力先パスのその他の不備。
    #[test]
    fn cli1_screenshot_output_path_rejections() {
        let dir = TempDir::new();
        let file = dir.owned.join("f.png");
        std::fs::write(&file, b"keep").unwrap();
        assert!(matches!(
            validate_output_path(&file.join("o.png")).unwrap_err(),
            OutputPathError::ParentNotDirectory
        ));
        assert!(matches!(
            validate_output_path(&dir.owned).unwrap_err(),
            OutputPathError::IsDirectory
        ));
        assert!(matches!(
            validate_output_path(&file).unwrap_err(),
            OutputPathError::AlreadyExists
        ));
        assert!(matches!(
            validate_output_path(Path::new("")).unwrap_err(),
            OutputPathError::Empty
        ));
        // Windows の verbatim パスへ `join("..")` すると `..` が正規化されて親ディレクトリになるため、
        // 文字列で連結して `..` 終端のパスを組み立てる。
        let dotdot = PathBuf::from(format!("{}{MAIN_SEPARATOR}..", dir.owned.display()));
        assert!(matches!(
            validate_output_path(&dotdot).unwrap_err(),
            OutputPathError::NotAFilePath
        ));
        let trailing = format!("{}{MAIN_SEPARATOR}x{MAIN_SEPARATOR}", dir.owned.display());
        assert!(matches!(
            validate_output_path(Path::new(&trailing)).unwrap_err(),
            OutputPathError::NotAFilePath
        ));
        // 空の親は `.` として扱い、cwd に無い名前は通る（書き込みはしない）。
        assert!(validate_output_path(Path::new("fandhe-cli-nonexistent-out.png")).is_ok());
        assert_eq!(std::fs::read(&file).unwrap(), b"keep");
    }

    /// `CLI-1`: ぶら下がりシンボリックリンクも既存扱いにする（unix のみ）。
    #[cfg(unix)]
    #[test]
    fn cli1_screenshot_output_dangling_symlink_is_rejected() {
        let dir = TempDir::new();
        let link = dir.owned.join("link.png");
        std::os::unix::fs::symlink(dir.owned.join("target-missing"), &link).unwrap();
        assert!(matches!(
            validate_output_path(&link).unwrap_err(),
            OutputPathError::AlreadyExists
        ));
    }

    /// `CLI-1`: 成功モックから final_url・寸法・バイト列が返り、ビューポートのみを要求する。
    #[test]
    fn cli1_screenshot_capture_with_returns_result_and_requests_viewport_only() {
        let mock = Mock::ok();
        let (shot, url) = capture_with(&mock, &opts("https://a.example/")).unwrap();
        assert_eq!(url, "https://a.example/");
        assert_eq!((shot.width, shot.height), (2, 3));
        assert_eq!(shot.data, vec![0x89, b'P', b'N', b'G', 1, 2, 3]);
        assert_eq!(*mock.full_pages.lock().unwrap(), vec![false]);
        assert_eq!(*mock.loads.lock().unwrap(), vec!["https://a.example/"]);
    }

    /// `CLI-1`・`RENDER-9`: `--full-page` はホストへ `full_page: true` を求める。
    #[test]
    fn cli1_screenshot_capture_with_requests_full_page() {
        let mock = Mock::ok();
        let o = ScreenshotCommandOptions {
            full_page: true,
            ..opts("https://a.example/")
        };
        capture_with(&mock, &o).unwrap();
        assert_eq!(*mock.full_pages.lock().unwrap(), vec![true]);
        assert_eq!(*mock.selectors.lock().unwrap(), vec![None]);
    }

    /// `CLI-1`・`RENDER-9`: `--selector` はホストへ要素の撮影だけを求める（全ページは求めない）。
    #[test]
    fn render9_screenshot_capture_with_requests_element() {
        let mock = Mock::ok();
        let o = ScreenshotCommandOptions {
            selector: Some("#a".to_owned()),
            ..opts("https://a.example/")
        };
        capture_with(&mock, &o).unwrap();
        assert_eq!(*mock.full_pages.lock().unwrap(), vec![false]);
        assert_eq!(*mock.selectors.lock().unwrap(), vec![Some("#a".to_owned())]);
    }

    fn viewport_of(v: &[&str]) -> Result<Option<(u32, u32)>, UsageError> {
        parse_screenshot_args(&args(v)).map(|o| o.viewport)
    }

    /// `CLI-1`・`RENDER-8`: `--viewport` は境界（1 辺 16384・総画素数 33,554,432）を含み、撮る範囲のオプションと併用できる。
    #[test]
    fn render8_screenshot_parse_viewport_accepts_valid_values() {
        assert_eq!(viewport_of(&["u", "o"]), Ok(None));
        assert_eq!(viewport_of(&["--", "--viewport", "o"]), Ok(None));
        for (argv, expected) in [
            ("--viewport 1x1 u o", (1, 1)),
            ("--viewport 16384x2048 u o", (16384, 2048)),
            ("--full-page u --viewport 2048x16384 o", (2048, 16384)),
            ("--viewport 390x844 --selector #a u o", (390, 844)),
            ("--clip 0,0,1,1 --viewport 390x844 u o", (390, 844)),
        ] {
            let argv: Vec<&str> = argv.split(' ').collect();
            assert_eq!(viewport_of(&argv), Ok(Some(expected)), "{argv:?}");
        }
    }

    /// `CLI-1`・`RENDER-8`: 書式違反・0・上限超え・桁あふれは丸めず `InvalidOptionValue`。値の欠落・重複・`=` 形式も拒否する。
    #[test]
    fn render8_screenshot_parse_viewport_rejects_invalid_values() {
        let option = "--viewport";
        let bad = "|x|390|390x|x844|1x1x1|1X1|1,1|1 x1|+1x1|1x-1|01x1|1.5x1|\u{661}x1|0x844|390x0|16385x1|1x16385|\
            16384x2049|4294967296x1";
        for bad in bad.split('|') {
            let got = viewport_of(&[option, bad, "u", "o"]);
            assert_eq!(
                got,
                Err(UsageError::InvalidOptionValue { option }),
                "{bad:?}"
            );
        }
        let missing = Err(UsageError::MissingArgument("WIDTHxHEIGHT"));
        assert_eq!(viewport_of(&["u", "o", option]), missing);
        assert_eq!(viewport_of(&[option, "--full-page", "u", "o"]), missing);
        assert_eq!(
            viewport_of(&[option, "1x1", option, "1x1", "u", "o"]),
            Err(UsageError::UnexpectedArgument(option.into()))
        );
        assert_eq!(
            viewport_of(&["--viewport=1x1", "u", "o"]),
            Err(UsageError::UnknownOption("--viewport=1x1".into()))
        );
    }

    /// `CLI-1`・`RENDER-8`: 大きさは `load` の前に 1 回だけ渡す。指定なしなら触らない。
    #[test]
    fn render8_screenshot_capture_with_sets_viewport_before_load() {
        let mock = Mock::ok();
        capture_with(&mock, &opts("https://a.example/")).unwrap();
        assert_eq!(*mock.viewports.lock().unwrap(), vec![]);

        let mock = Mock::ok();
        let o = ScreenshotCommandOptions {
            viewport: Some((390, 844)),
            ..opts("https://a.example/")
        };
        capture_with(&mock, &o).unwrap();
        assert_eq!(*mock.viewports.lock().unwrap(), vec![(390, 844, 0)]);
        assert_eq!(mock.loads.lock().unwrap().len(), 1);
    }

    /// `RENDER-8`: 旧ホストの拒否（`load` の `Unsupported`）は、大きさを指定したときだけ専用の文言にし、撮影へ進まない。
    #[test]
    fn render8_screenshot_viewport_unsupported_has_fixed_message() {
        for (viewport, expected) in [
            (Some((390, 844)), VIEWPORT_UNSUPPORTED_MESSAGE),
            (None, "rendering failed"),
        ] {
            let mock = Mock::with(|| Err(RenderError::Unsupported));
            let o = ScreenshotCommandOptions {
                viewport,
                ..opts("https://a.example/")
            };
            let err = capture_with(&mock, &o).unwrap_err();
            assert_eq!(err.to_string(), expected);
            assert_eq!(*mock.full_pages.lock().unwrap(), Vec::<bool>::new());
        }
    }

    /// `CLI-1`・`RENDER-9`: `--clip` はホストへ範囲だけを求める（全ページ・要素は求めない）。撮れた画像の大きさをそのまま返す。
    #[test]
    fn render9_screenshot_capture_with_requests_clip() {
        let mock = Mock {
            shot_result: || {
                Ok(Screenshot::new(
                    ImageFormat::Png,
                    640,
                    200,
                    vec![0x89, b'P'],
                ))
            },
            ..Mock::ok()
        };
        let o = ScreenshotCommandOptions {
            clip: Some([0, 0, 640, 200]),
            ..opts("https://a.example/")
        };
        let (shot, _) = capture_with(&mock, &o).unwrap();
        assert_eq!((shot.width, shot.height), (640, 200));
        assert_eq!(*mock.full_pages.lock().unwrap(), vec![false]);
        assert_eq!(*mock.selectors.lock().unwrap(), vec![None]);
        assert_eq!(*mock.clips.lock().unwrap(), vec![Some([0, 0, 640, 200])]);
    }

    /// `RENDER-9`: 撮影の失敗の表示。旧ホストへの `--full-page` は代わりに撮らず版の案内を出し、
    /// 上限超過は切り詰めないことを示す。範囲の指定なしの `Unsupported`（旧ホストの大きさ違い。`RENDER-8`）も版の案内を出す。
    #[test]
    fn render9_screenshot_capture_failures_have_fixed_messages() {
        let full = ScreenshotCommandOptions {
            full_page: true,
            ..opts("https://a.example/")
        };
        let viewport = opts("https://a.example/");
        let element = ScreenshotCommandOptions {
            selector: Some("#secret-token".to_owned()),
            ..opts("https://a.example/")
        };
        let clip = ScreenshotCommandOptions {
            clip: Some([0, 0, 640, 200]),
            ..opts("https://a.example/")
        };
        let unsupported = || Err(RenderError::Unsupported);
        let invalid_params = || Err(RenderError::InvalidParams);
        let too_large = || Err(RenderError::TooLarge);
        let not_found = || Err(RenderError::ElementNotFound);
        let not_actionable = || Err(RenderError::NotActionable);
        let cases: [(&ScreenshotCommandOptions, ShotFn, &str); 12] = [
            (&full, unsupported, FULL_PAGE_UNSUPPORTED_MESSAGE),
            (
                &clip,
                unsupported,
                "render host does not support clip screenshots; reinstall or rebuild the render host",
            ),
            (&clip, invalid_params, "the clip area is outside the page"),
            (
                &clip,
                too_large,
                "screenshot exceeds the size limit (the image is not truncated)",
            ),
            // 範囲なしの `InvalidParams` は従来どおり汎用の文言。
            (&viewport, invalid_params, "rendering failed"),
            (&element, unsupported, ELEMENT_UNSUPPORTED_MESSAGE),
            (&element, not_found, "no element matches the selector"),
            (
                &element,
                not_actionable,
                "the element has no visible area to capture",
            ),
            (
                &element,
                too_large,
                "screenshot exceeds the size limit (the image is not truncated)",
            ),
            (&viewport, unsupported, VIEWPORT_UNSUPPORTED_MESSAGE),
            (
                &full,
                too_large,
                "screenshot exceeds the size limit (the image is not truncated)",
            ),
            (
                &viewport,
                too_large,
                "screenshot exceeds the size limit (the image is not truncated)",
            ),
        ];
        for (o, shot, expected) in cases {
            let mock = Mock {
                shot_result: shot,
                ..Mock::ok()
            };
            let err = capture_with(&mock, o).unwrap_err();
            assert_eq!(err.to_string(), expected, "full_page={}", o.full_page);
            // 終了コードは usage（2）でなく 1。セレクタの値は表示に出さない。
            assert_eq!(
                format!("{:?}", CommandError::from(err).exit_code()),
                format!("{:?}", std::process::ExitCode::FAILURE)
            );
            assert!(!expected.contains("secret-token"));
        }
    }

    /// `CLI-1`: 無効レンダラーは成功を装わず固定文言で失敗する。
    #[test]
    fn cli1_screenshot_disabled_renderer_fails_closed() {
        let err = capture_with(&DisabledRenderer::new(), &opts("https://a.example/")).unwrap_err();
        assert!(matches!(
            err,
            ScreenshotError::Render(RenderError::RenderingDisabled)
        ));
        assert_eq!(err.to_string(), RENDER_HOST_NOT_FOUND_MESSAGE);
        assert!(RENDER_HOST_NOT_FOUND_MESSAGE.contains("cargo install fandhe-browser-servo-host"));
    }

    /// `CLI-1`: load 失敗の表示は固定文言で、Internal の詳細を含まない。
    #[test]
    fn cli1_screenshot_load_failures_have_fixed_messages() {
        let cases: [(LoadFn, &str); 4] = [
            (
                || Err(RenderError::HostExitedBeforeHello),
                RENDER_HOST_EXITED_BEFORE_HELLO_MESSAGE,
            ),
            (|| Err(RenderError::Timeout), "render timed out"),
            (
                || Err(RenderError::HostUnavailable),
                "render host is unavailable",
            ),
            (
                || Err(RenderError::Internal("/secret/path".into())),
                "rendering failed",
            ),
        ];
        for (f, expected) in cases {
            let err = capture_with(&Mock::with(f), &opts("https://a.example/")).unwrap_err();
            assert_eq!(err.to_string(), expected);
            assert!(!format!("{err:?}").contains("secret"));
        }
        let m = RENDER_HOST_EXITED_BEFORE_HELLO_MESSAGE;
        assert!(m.contains("cargo install fandhe-browser-servo-host"), "{m}");
        assert!(
            m.contains(&format!("--version {}", env!("CARGO_PKG_VERSION"))),
            "{m}"
        );
        assert!(
            m.contains("--force") && m.contains("FANDHE_BROWSER_RENDER_HOST"),
            "{m}"
        );
    }

    /// `CLI-1`: URL の事前検証に落ちたらレンダラーの load を呼ばない。
    #[test]
    fn cli1_screenshot_precheck_rejects_before_load() {
        let long = format!("https://a.example/{}", "a".repeat(MAX_URL_BYTES));
        let cases: Vec<(String, &str)> = vec![
            ("file:///etc/passwd".into(), "unsupported URL scheme"),
            ("http://127.0.0.1:9/".into(), "private or loopback"),
            ("not a url".into(), "invalid URL"),
            (long, "URL is too long (limit 2048 bytes)"),
            (
                "about:blank".into(),
                "screenshot requires a fetched document (about:blank has no content)",
            ),
        ];
        for (url, needle) in cases {
            let mock = Mock::ok();
            let err = capture_with(&mock, &opts(&url)).unwrap_err();
            assert!(err.to_string().contains(needle), "{url}: {err}");
            assert!(mock.loads.lock().unwrap().is_empty());
        }
        assert!(matches!(
            precheck_url("file:///etc/passwd", &AllowedTargets::default()).unwrap_err(),
            ScreenshotError::Navigate(NavigateError::Fetch(Error::DisallowedScheme { .. }))
        ));
        for url in [
            "https://user:pass@example.com/",
            "https://user@example.com/",
        ] {
            let mock = Mock::ok();
            let err = capture_with(&mock, &opts(url)).unwrap_err();
            assert!(matches!(err, ScreenshotError::UserinfoNotAllowed), "{err}");
            assert_eq!(err.to_string(), "URL must not contain userinfo");
            assert!(mock.loads.lock().unwrap().is_empty());
        }
        assert!(matches!(
            precheck_url("http://127.0.0.1:9/", &AllowedTargets::default()).unwrap_err(),
            ScreenshotError::Navigate(NavigateError::Fetch(Error::DisallowedAddress { .. }))
        ));
    }

    fn targets_of(v: &[&str]) -> Result<Vec<String>, UsageError> {
        let mut all = vec!["u", "o"];
        all.extend_from_slice(v);
        let o = parse_screenshot_args(&args(&all))?;
        Ok(o.allowed_targets.iter().map(ToString::to_string).collect())
    }

    /// `CLI-1`・`RENDER-3`・`SEC-2`・TASK-134・MS-12: `--allowed-target` は繰り返せ、core の正規形で持つ。未指定は空の一覧。
    #[test]
    fn render3_screenshot_parse_allowed_targets() {
        assert_eq!(targets_of(&[]), Ok(vec![]));
        assert_eq!(
            targets_of(&[
                "--allowed-target",
                "http://LOCALHOST:3000/",
                "--allowed-target",
                "https://[::1]:8443",
                "--allowed-target",
                "http://192.168.0.10:8080",
            ]),
            Ok(vec![
                "http://localhost:3000".to_owned(),
                "https://[::1]:8443".to_owned(),
                "http://192.168.0.10:8080".to_owned(),
            ])
        );
        let o = parse_screenshot_args(&args(&["--", "--allowed-target", "o"])).expect("ok");
        assert_eq!(o.url, "--allowed-target");
        assert!(o.allowed_targets.is_empty());
    }

    /// `CLI-1`・`RENDER-3`・`SEC-2`・TASK-134・MS-12: 入れられない宛先・ポートの無い指定・上限超えは起動前に usage エラー。
    #[test]
    fn render3_screenshot_parse_rejects_invalid_allowed_targets() {
        let invalid = Err(UsageError::InvalidOptionValue {
            option: "--allowed-target",
        });
        for bad in [
            "http://localhost",
            "http://127.0.0.1",
            "http://127.0.0.1:0",
            "http://127.0.0.1:3000-3001",
            "http://127.0.0.1:*",
            "http://*:3000",
            "http://0.0.0.0:3000",
            "http://[::]:3000",
            "http://169.254.169.254:80",
            "http://[fe80::1]:3000",
            "http://224.0.0.1:3000",
            "http://[::ffff:127.0.0.1]:3000",
            "http://example.com:3000",
            "http://app.localhost:3000",
            "ftp://127.0.0.1:21",
            "http://127.0.0.1:3000/path",
        ] {
            assert_eq!(targets_of(&["--allowed-target", bad]), invalid, "{bad}");
        }
        let long = format!(
            "http://127.0.0.1:{}3000",
            "0".repeat(MAX_ALLOWED_TARGET_BYTES)
        );
        assert_eq!(targets_of(&["--allowed-target", &long]), invalid);
        let many: Vec<&str> =
            ["--allowed-target", "http://127.0.0.1:3000"].repeat(MAX_ALLOWED_TARGETS + 1);
        assert_eq!(targets_of(&many), invalid);
        assert_eq!(
            targets_of(&many[2..]).map(|t| t.len()),
            Ok(MAX_ALLOWED_TARGETS)
        );
        for missing in [
            &["--allowed-target"][..],
            &["--allowed-target", "--full-page"],
        ] {
            assert_eq!(
                targets_of(missing),
                Err(UsageError::MissingArgument("TARGET"))
            );
        }
    }

    /// `CLI-1`・`RENDER-3`・`SEC-2`・TASK-134・MS-12: 一覧の宛先は撮れる。ポート違い・一覧外（公開先を含む）は読み込む前に断る。
    #[test]
    fn render3_screenshot_capture_is_limited_to_allowed_targets() {
        let mut options = opts("http://127.0.0.1:3000/");
        options.allowed_targets = vec![AllowedTarget::parse("http://127.0.0.1:3000").unwrap()];
        let mock = Mock::ok();
        capture_with(&mock, &options).expect("listed target");
        assert_eq!(*mock.loads.lock().unwrap(), ["http://127.0.0.1:3000/"]);
        for url in [
            "http://127.0.0.1:3001/",
            "https://127.0.0.1:3000/",
            "http://localhost:3000/",
            "https://a.example/",
        ] {
            options.url = url.to_owned();
            let mock = Mock::ok();
            let err = capture_with(&mock, &options).unwrap_err();
            assert!(
                matches!(
                    err,
                    ScreenshotError::Navigate(NavigateError::Fetch(
                        Error::DisallowedAddress { .. }
                    ))
                ),
                "{url}: {err:?}"
            );
            assert!(mock.loads.lock().unwrap().is_empty(), "{url}");
        }
    }

    /// `CLI-1`: 書き込みはバイト列どおりで、既存ファイルは上書きしない。
    #[test]
    fn cli1_screenshot_write_png_is_exclusive() {
        let dir = TempDir::new();
        let path = dir.owned.join("o.png");
        let shot = Screenshot::new(ImageFormat::Png, 2, 3, vec![1, 2, 3, 4]);
        assert_eq!(write_png(&path, &shot).unwrap(), 4);
        assert_eq!(std::fs::read(&path).unwrap(), vec![1, 2, 3, 4]);
        let other = Screenshot::new(ImageFormat::Png, 1, 1, vec![9]);
        let err = write_png(&path, &other).unwrap_err();
        assert!(matches!(
            err,
            ScreenshotError::OutputPath(OutputPathError::AlreadyExists)
        ));
        assert_eq!(std::fs::read(&path).unwrap(), vec![1, 2, 3, 4]);
    }

    /// `CLI-1`: 暫定出力行の形式。
    #[test]
    fn cli1_screenshot_write_line_format() {
        let out = ScreenshotOutput {
            final_url: "https://a.example/".into(),
            width: 2,
            height: 3,
            bytes: 7,
        };
        let mut buf = Vec::new();
        out.write_line(&mut buf).unwrap();
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "width=2 height=3 bytes=7 url=https://a.example/\n"
        );
    }
}
