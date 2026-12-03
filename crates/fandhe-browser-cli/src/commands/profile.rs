//! 全コマンド共通のプロファイル保管場所指定 `--profile-dir <PATH>`（TASK-47.6・`CLI-1`・MS-5）。
//!
//! `launch`・`navigate`・`query`・`screenshot` が同じ解析ヘルパ [`take_profile_dir`] を通り、4 コマンドで同一書式
//! （サブコマンド名の後ろ・別引数の値）を受け付ける。パスの検証と保管は profile crate に委譲し、cli では自作しない（`PROF-1`・`PROF-4`）。
//!
//! - 字句検証（空・`..` 畳み込み後のファイルシステムルート・symlink の後の `..`・既存の共有ディレクトリ）は
//!   `ExplicitStore::new` が副作用の前に行う。[`ProfileOptionError::InvalidPath`]（終了コード 2）
//! - 祖先 symlink の拒否・排他ロック・0700・Windows の `%LOCALAPPDATA%` 限定は `Profile::open` が行う。
//!   [`ProfileOptionError::Open`]（終了コード 1）
//!
//! 名前は `--profile` でなく `--profile-dir`。core の `cssom_profile`（`PLUG-8`・TASK-100）がブラウザ挙動プロファイルの
//! `--profile chrome|safari` を cli の契約として予約しているため、`--profile` は未知のオプションのまま残す。
//! one-shot コマンドは指定があるときだけ [`open_explicit`] でプロファイルを開き、コマンド終了まで
//! `profile.lock` を保持する。指定が無ければ OS 既定のプロファイルにも触れない。
//! `navigate` と `query` は [`run_with_fetcher`] で、そのプロファイルの Cookie も使う（`PROF-7`・TASK-116・MS-3）。
//!
//! # スタブについて（REPAIR-3）
//!
//! - `screenshot` と `query --file` はプロファイルのロックを保持するだけで、Cookie は使わない
//! - 設定ファイルの `[profile] root` は未配線（`startup_config` が拒否）。優先順位は `--profile-dir` > 設定 > OS 既定の予定（TASK-60.4）
//! - 名前によるプロファイル選択は `XOS-9`・TASK-62

use std::fmt;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;

use fandhe_browser_core::{FetchOptions, Fetcher};
use fandhe_browser_profile::{
    ExplicitStore, OverridableStore, Profile, ProfileError, ProfileStore,
};

use super::navigate::NavigateError;
use super::{CommandError, UsageError};
use crate::server::UNSUPPORTED_OS_MESSAGE;

/// 全コマンド共通のオプション名。
pub(crate) const PROFILE_DIR_OPTION: &str = "--profile-dir";
/// 値の位置引数名（usage エラー表示用）。
const VALUE_NAME: &str = "PATH";
/// Cookie を保存できなかったときの文言。値・サイト・パスは含めない。
const COOKIES_NOT_SAVED: &str = "failed to save cookies to the profile";

/// プロファイルの選択方法。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) enum ProfileSelection {
    /// OS 既定のプロファイルルート。
    OsDefault,
    /// `--profile-dir` で明示指定された保管場所（未検証。検証は [`build_store`]）。
    Explicit(PathBuf),
}

/// 各コマンドの解析ループから呼ぶ。`arg` が `--profile-dir` なら値を `iter` から消費して
/// `current` に設定し `true` を返す。それ以外は何もせず `false`（副作用なし・パスの検証もしない）。
pub(crate) fn take_profile_dir<'a>(
    arg: &str,
    iter: &mut impl Iterator<Item = &'a String>,
    current: &mut ProfileSelection,
) -> Result<bool, UsageError> {
    if arg != PROFILE_DIR_OPTION {
        return Ok(false);
    }
    if matches!(current, ProfileSelection::Explicit(_)) {
        return Err(UsageError::UnexpectedArgument(arg.to_string()));
    }
    let value = iter.next().ok_or(UsageError::MissingArgument(VALUE_NAME))?;
    if value.starts_with('-') {
        // 後続のオプションを値として飲み込まない。
        return Err(UsageError::MissingArgument(VALUE_NAME));
    }
    if value.is_empty() {
        return Err(UsageError::InvalidOptionValue {
            option: PROFILE_DIR_OPTION,
        });
    }
    *current = ProfileSelection::Explicit(PathBuf::from(value));
    Ok(true)
}

/// プロファイル指定の失敗。入力のパスは表示に含めない（端末出力の安全・情報漏えい防止）。
#[derive(Debug)]
#[non_exhaustive]
pub(crate) enum ProfileOptionError {
    /// パスの検証に失敗した（終了コード 2）。
    InvalidPath { reason: &'static str },
    /// プロファイルを開けなかった（終了コード 1）。
    Open(ProfileError),
    /// 保存済みの Cookie を開けなかった（終了コード 1）。
    OpenCookies(fandhe_browser_core::Error),
    /// コマンドは成功したが、Cookie を保存できなかった（終了コード 1）。
    SaveCookies(fandhe_browser_core::Error),
}

impl ProfileOptionError {
    /// 利用者の入力（パス）が原因の検証エラーか。終了コード 2 に写す。
    pub(crate) fn is_validation(&self) -> bool {
        matches!(self, Self::InvalidPath { .. })
    }
}

impl fmt::Display for ProfileOptionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath { reason } => write!(f, "invalid profile directory: {reason}"),
            Self::Open(ProfileError::Locked { .. }) => f.write_str("profile is already in use"),
            Self::Open(ProfileError::Unsupported { .. }) => f.write_str(UNSUPPORTED_OS_MESSAGE),
            Self::Open(ProfileError::InvalidLayout { reason, .. }) => {
                write!(f, "invalid profile directory: {reason}")
            }
            Self::Open(_) => f.write_str("failed to open profile"),
            Self::OpenCookies(_) => f.write_str("failed to open the profile cookies"),
            Self::SaveCookies(_) => f.write_str(COOKIES_NOT_SAVED),
        }
    }
}

impl std::error::Error for ProfileOptionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidPath { .. } => None,
            Self::Open(e) => Some(e),
            Self::OpenCookies(e) | Self::SaveCookies(e) => Some(e),
        }
    }
}

/// 選択からストアを作る。`Explicit` は `ExplicitStore::new` で検証する（失敗時は何も作らない）。
pub(crate) fn build_store(
    selection: &ProfileSelection,
) -> Result<OverridableStore, ProfileOptionError> {
    match selection {
        ProfileSelection::OsDefault => Ok(OverridableStore::new(None)),
        ProfileSelection::Explicit(path) => {
            let explicit = ExplicitStore::new(path.clone()).map_err(|e| match e {
                ProfileError::InvalidLayout { reason, .. } => {
                    ProfileOptionError::InvalidPath { reason }
                }
                ProfileError::Io(_) => ProfileOptionError::InvalidPath {
                    reason: "cannot access profile directory",
                },
                _ => ProfileOptionError::InvalidPath {
                    reason: "invalid profile directory",
                },
            })?;
            Ok(OverridableStore::new(Some(explicit)))
        }
    }
}

/// one-shot コマンド用。明示指定があるときだけプロファイルを開いて返す（呼び出し側が終了まで保持する）。
/// `OsDefault` は OS 既定に触れず `Ok(None)`。
pub(crate) fn open_explicit(
    selection: &ProfileSelection,
) -> Result<Option<Profile>, ProfileOptionError> {
    if matches!(selection, ProfileSelection::OsDefault) {
        return Ok(None);
    }
    let store = build_store(selection)?;
    store
        .open_or_create()
        .map(Some)
        .map_err(ProfileOptionError::Open)
}

/// one-shot コマンドの取得と出力 `work` を実行する。
///
/// 明示指定があるときだけ、そのプロファイルの Cookie を送り、受け取った Cookie を保存する（`PROF-7`・TASK-116・MS-3）。
/// `work` が失敗しても、終わる前に保存を確かめる（途中のリダイレクトで受け取ることがある）。保存だけが失敗したら
/// [`ProfileOptionError::SaveCookies`]。両方なら `work` の失敗を返し、保存の失敗は stderr に警告を出す。
pub(crate) fn run_with_fetcher(
    selection: &ProfileSelection,
    options: FetchOptions,
    work: impl AsyncFnOnce(&Fetcher) -> Result<(), CommandError>,
) -> Result<(), CommandError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(NavigateError::Runtime)?;
    // ロックを終了まで保持する（Windows の取得器はプロファイルを持たない）。
    let profile = open_explicit(selection)?.map(Arc::new);
    let fetcher = match &profile {
        Some(p) => Fetcher::with_profile(options.with_session_cookies(true), Arc::clone(p))
            .map_err(ProfileOptionError::OpenCookies)?,
        None => Fetcher::new(options).map_err(NavigateError::from)?,
    };
    runtime.block_on(async {
        let done = work(&fetcher).await;
        match (done, fetcher.save_cookies().await) {
            (Ok(()), Err(e)) => Err(ProfileOptionError::SaveCookies(e).into()),
            (Err(e), Err(_)) => {
                let _ = writeln!(io::stderr(), "warning: {COOKIES_NOT_SAVED}");
                Err(e)
            }
            (done, Ok(())) => done,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::server::tests::support::TempDir;

    fn parse(v: &[&str]) -> Result<ProfileSelection, UsageError> {
        let owned: Vec<String> = v.iter().map(|s| s.to_string()).collect();
        let mut iter = owned.iter();
        let mut sel = ProfileSelection::OsDefault;
        while let Some(a) = iter.next() {
            take_profile_dir(a, &mut iter, &mut sel)?;
        }
        Ok(sel)
    }

    #[test]
    fn cli1_profile_dir_parse_forms() {
        assert_eq!(parse(&[]), Ok(ProfileSelection::OsDefault));
        assert_eq!(
            parse(&["--profile-dir", "p"]),
            Ok(ProfileSelection::Explicit(PathBuf::from("p")))
        );
        assert_eq!(
            parse(&["--profile-dir"]),
            Err(UsageError::MissingArgument("PATH"))
        );
        assert_eq!(
            parse(&["--profile-dir", "-x"]),
            Err(UsageError::MissingArgument("PATH"))
        );
        assert_eq!(
            parse(&["--profile-dir", ""]),
            Err(UsageError::InvalidOptionValue {
                option: "--profile-dir"
            })
        );
        assert_eq!(
            parse(&["--profile-dir", "a", "--profile-dir", "b"]),
            Err(UsageError::UnexpectedArgument("--profile-dir".into()))
        );
    }

    #[test]
    fn cli1_profile_dir_ignores_other_args() {
        let owned: Vec<String> = Vec::new();
        let mut iter = owned.iter();
        let mut sel = ProfileSelection::OsDefault;
        assert_eq!(take_profile_dir("--all", &mut iter, &mut sel), Ok(false));
        assert_eq!(sel, ProfileSelection::OsDefault);
    }

    #[test]
    fn prof1_filesystem_root_is_rejected_as_validation_error() {
        let root = std::path::absolute("/").expect("absolute");
        let err = build_store(&ProfileSelection::Explicit(root)).expect_err("root rejected");
        assert!(err.is_validation(), "{err}");
        assert_eq!(
            err.to_string(),
            "invalid profile directory: explicit profile root must not be the filesystem root"
        );
    }

    #[test]
    fn prof1_error_display_does_not_echo_path() {
        let marker = "uniq-marker-zzz";
        let err = build_store(&ProfileSelection::Explicit(PathBuf::from(format!(
            "/{marker}/.."
        ))))
        .expect_err("root rejected");
        assert!(!err.to_string().contains(marker), "{err}");
    }

    #[test]
    fn prof1_os_default_opens_nothing() {
        assert!(matches!(
            open_explicit(&ProfileSelection::OsDefault),
            Ok(None)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn prof1_symlink_then_dotdot_is_rejected() {
        let t = TempDir::new();
        let other = t.owned.join("other");
        std::fs::create_dir(&other).expect("mkdir");
        let link = t.owned.join("link");
        std::os::unix::fs::symlink(&other, &link).expect("symlink");
        let err = build_store(&ProfileSelection::Explicit(link.join("..").join("p")))
            .expect_err("rejected");
        assert!(err.is_validation(), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn prof1_existing_shared_dir_is_rejected() {
        use std::os::unix::fs::PermissionsExt;
        let t = TempDir::new();
        std::fs::set_permissions(&t.owned, std::fs::Permissions::from_mode(0o777)).expect("chmod");
        let err = build_store(&ProfileSelection::Explicit(t.owned.clone())).expect_err("shared");
        assert!(err.is_validation(), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn prof1_ancestor_symlink_is_rejected_on_open_and_creates_nothing() {
        let t = TempDir::new();
        let other = t.owned.join("other");
        std::fs::create_dir(&other).expect("mkdir");
        let link = t.owned.join("link");
        std::os::unix::fs::symlink(&other, &link).expect("symlink");
        let err = open_explicit(&ProfileSelection::Explicit(link.join("p")))
            .expect_err("symlink rejected");
        assert!(matches!(err, ProfileOptionError::Open(_)), "{err}");
        assert!(!err.is_validation());
        assert!(!other.join("p").exists());
    }

    #[cfg(unix)]
    #[test]
    fn prof1_dotdot_folding_to_valid_root_is_accepted_without_side_dirs() {
        let t = TempDir::new();
        let p = t.owned.join("new").join("..").join("p");
        let profile = open_explicit(&ProfileSelection::Explicit(p))
            .expect("opens")
            .expect("some");
        assert!(t.owned.join("p").join("profile.lock").exists());
        assert!(!t.owned.join("new").exists());
        drop(profile);
    }

    /// 期限つきの Cookie を発行し、受け取った Cookie（無ければ `-`）を本文に返すサーバー。URL を返す。
    #[cfg(unix)]
    fn serve_cookie_echo() -> String {
        use std::io::{BufRead, BufReader};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/", listener.local_addr().expect("addr"));
        std::thread::spawn(move || {
            for mut s in listener.incoming().flatten() {
                let cookie = BufReader::new(&s)
                    .lines()
                    .map_while(Result::ok)
                    .take_while(|line| !line.is_empty())
                    .filter_map(|line| line.strip_prefix("cookie: ").map(str::to_string))
                    .last();
                let body = cookie.as_deref().unwrap_or("-");
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nSet-Cookie: keep=dummy; Max-Age=3600\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        url
    }

    /// `before` の後に `url` を開き、`done` で終わる。開いた本文と、コマンドの結果を返す。
    #[cfg(unix)]
    fn open_page(
        selection: &ProfileSelection,
        url: &str,
        before: impl FnOnce(),
        done: Result<(), CommandError>,
    ) -> (String, Result<(), CommandError>) {
        let options = FetchOptions::new().with_allow_private_network_access(true);
        let mut body = String::new();
        let result = run_with_fetcher(selection, options, async |fetcher| {
            before();
            let page = fetcher.get(url).await.expect("page");
            body = page.body_text_lossy();
            done
        });
        (body, result)
    }

    /// `PROF-7`（TASK-116・MS-3）: 指定したプロファイルの Cookie は、次に実行したコマンドでも送る（前のコマンドが失敗していても）。
    /// 別のプロファイルと、指定なしでは送らない。
    #[cfg(unix)]
    #[test]
    fn prof_7_one_shot_commands_share_cookies_only_within_profile() {
        let (a, b, url) = (TempDir::new(), TempDir::new(), serve_cookie_echo());
        let selection = |t: &TempDir| ProfileSelection::Explicit(t.path.clone());

        let failed = Err(UsageError::MissingArgument("x").into());
        assert_eq!(open_page(&selection(&a), &url, || {}, failed).0, "-");
        for (selection, want) in [
            (selection(&a), "keep=dummy"),
            (selection(&b), "-"),
            (ProfileSelection::OsDefault, "-"),
        ] {
            let (sent, result) = open_page(&selection, &url, || {}, Ok(()));
            assert_eq!((sent.as_str(), result.is_ok()), (want, true));
        }
    }

    /// `PROF-7`（TASK-116・MS-3）: Cookie を保存できなければ失敗で終わる。コマンド自体の失敗があれば、そちらを返す。
    #[cfg(unix)]
    #[test]
    fn prof_7_one_shot_command_reports_unsaved_cookies() {
        let failed = || NavigateError::UrlTooLong { limit: 1 }.into();
        for (done, want) in [
            (Ok(()), "failed to save cookies to the profile"),
            (Err(failed()), "URL is too long (limit 1 bytes)"),
        ] {
            let t = TempDir::new();
            let selection = ProfileSelection::Explicit(t.path.clone());
            let file = t.path.join("cookies").join("cookies.toml");
            let block = || {
                std::fs::remove_file(&file).expect("remove");
                std::os::unix::fs::symlink(t.owned.join("outside"), &file).expect("symlink");
            };
            let (_, result) = open_page(&selection, &serve_cookie_echo(), block, done);
            assert_eq!(result.expect_err("not saved").to_string(), want);
        }
    }

    #[cfg(unix)]
    #[test]
    fn prof4_second_open_of_same_dir_is_locked() {
        let t = TempDir::new();
        let sel = ProfileSelection::Explicit(t.path.clone());
        let _first = open_explicit(&sel).expect("first").expect("some");
        let err = open_explicit(&sel).expect_err("locked");
        assert!(matches!(err, ProfileOptionError::Open(_)));
        assert_eq!(err.to_string(), "profile is already in use");
        assert!(!err.is_validation());
    }
}
