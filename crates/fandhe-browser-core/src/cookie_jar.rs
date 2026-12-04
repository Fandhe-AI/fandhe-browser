//! cookie_jar: 文書の読み込みで使う Cookie の保管（`PROF-7`・`CORE-5` (8)・TASK-116・MS-3）。
//!
//! メモリ上に持ち、[`CookieJar::open`] で作ったときは期限のある Cookie をプロファイルの
//! `cookies/cookies.toml` にも保存する。呼び出し元は `fetch` だけ。
//!
//! - 発行したオリジン（scheme・host・port）にだけ返す。`Domain` 属性は無視する
//! - Cookie の値は秘密情報。ログ・エラー・`Debug` に出さない。値をログに出す
//!   `CookieStore::store_response_cookies` は使わない（`clippy.toml` で禁止）
//! - 応答は信頼できない外部入力。大きさと件数の上限を、覚える前に検査する

use std::ffi::OsStr;
use std::io::{self, Read};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use cookie_store::{Cookie, CookieExpiration, CookieStore, RawCookie};
use fandhe_browser_profile::{DataKind, Profile, ProfileError};
use reqwest::Url;
use reqwest::header::{HeaderMap, HeaderValue, SET_COOKIE};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::render::RenderError;

/// `Set-Cookie` 1 行の上限（名前と値 4096 バイト・属性 1024 バイト）。超えた Cookie は覚えない。
const MAX_SET_COOKIE_BYTES: usize = 4096 + 1024;
/// 1 オリジンの Cookie の上限。超えた分は覚えない。
const MAX_COOKIES_PER_ORIGIN: usize = 50;
/// 覚えるオリジンの上限。超えたら、最も長く使っていないオリジンを忘れる。
const MAX_ORIGINS: usize = 200;
/// `cookies/` の中のファイル名。
const FILE_NAME: &str = "cookies.toml";
/// 1 オリジンの保存の上限。超えるオリジンは保存しない（ほかのオリジンの分を押し出さない）。
const MAX_SAVED_ORIGIN_BYTES: usize = 40 * 1024;
/// 保存するファイルの上限。
const MAX_FILE_BYTES: usize = MAX_ORIGINS * MAX_SAVED_ORIGIN_BYTES;

/// オリジンごとの Cookie。末尾ほど最近使ったもの。値を出さないため `Debug` は実装しない。
#[derive(Default)]
pub(crate) struct CookieJar {
    stores: Vec<(String, CookieStore)>,
    /// 結果を覚えてよい要求の目印（[`Self::mark`]）。入れ替え・消去で、そのオリジンの分を外す。
    marks: Vec<(String, Weak<()>)>,
    /// 保存先へ書く処理と、その進み具合。`None` ならメモリだけ。
    file: Option<(Arc<WriteFile>, Arc<Saving>)>,
}

/// ログインの保存（[`crate::state::AppState::save_interactive_login`]）で残した Cookie の数（`PROF-7`・TASK-139・MS-11）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct SavedLogin {
    /// ファイルに残した数。
    pub saved: usize,
    /// 期限が無く、メモリだけに残した数。
    pub memory_only: usize,
}

/// ログインの消去（[`crate::state::AppState::clear_saved_login`]）で消した Cookie の数（`PROF-7`・TASK-139・MS-11）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ClearedLogin {
    /// 消した数。メモリだけにあった分を含む。
    pub cleared: usize,
}

/// ログインの保存・消去の失敗（`PROF-7`・TASK-139・MS-11）。Cookie の値を含まない。
///
/// [`LoginError::NotWritten`] のほかは、何も変えていない。
#[derive(Debug)]
#[non_exhaustive]
pub enum LoginError {
    /// 許していないオリジン、またはオリジンの正規の表記でない。
    NotAllowed,
    /// Cookie をファイルに保存しない構成（`--profile-dir` なし・Windows）。
    NotPersistent,
    /// 描画層の失敗。待つ間にページか、保存済みの Cookie（入れ替え・消去）が変わったら [`RenderError::Stale`]。
    Render(RenderError),
    /// 今のページのオリジンが、頼まれたものと違う。
    OriginMismatch,
    /// 保存できる Cookie が無い。
    NoCookies,
    /// 件数・長さ・大きさの上限を超えた。
    TooLarge,
    /// メモリは変えたが、ファイルに書き終わっていない。もう一度呼べばやり直す。
    NotWritten(Error),
}

impl std::fmt::Display for LoginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAllowed => f.write_str("origin is not allowed"),
            Self::NotPersistent => f.write_str("cookies are not saved to a profile"),
            Self::Render(e) => e.fmt(f),
            Self::OriginMismatch => f.write_str("current page has a different origin"),
            Self::NoCookies => f.write_str("page has no cookies to save"),
            Self::TooLarge => f.write_str("cookies exceed the size limit"),
            Self::NotWritten(e) => write!(f, "cookies are not written to the profile: {e}"),
        }
    }
}

impl std::error::Error for LoginError {}

/// ファイルの中身を置き換える処理。
pub(crate) type WriteFile = dyn Fn(&str) -> io::Result<()> + Send + Sync;

/// 保存に失敗したときに呼ぶ処理。Cookie の値もパスも渡さない。
pub(crate) type SaveFailureHook = dyn Fn() + Send + Sync;

/// 保存中か、取得器が残っているプロファイルの [`Saving`]。[`CookieJar::open`] が、書き終わっていない中身を引き継ぐ。
static OPEN: Mutex<Vec<(Weak<Profile>, Weak<Saving>)>> = Mutex::new(Vec::new());

/// 保存の進み具合。書くスレッドは同時に 1 つで、書くのを待つ中身は最新の 1 つだけ持つ。
pub(crate) struct Saving {
    state: Mutex<SaveState>,
    finished: Condvar,
}

struct SaveState {
    /// 保存する最新の中身。
    latest: Arc<str>,
    /// 最後の書き込みの失敗。`writing` が偽でこれも `None` なら、`latest` はファイルにある。
    failed: Option<io::ErrorKind>,
    writing: bool,
    /// 保存に失敗したことの通知先。
    on_failure: Option<Arc<SaveFailureHook>>,
    /// 通知済みか。保存できたら偽に戻す。
    notified: bool,
}

impl Saving {
    /// `saved` は今のファイルの中身。
    pub(crate) fn new(saved: &str) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(SaveState {
                latest: saved.into(),
                failed: None,
                writing: false,
                on_failure: None,
                notified: false,
            }),
            finished: Condvar::new(),
        })
    }

    /// `profile` の保存の進み具合。前の取得器のものが残っていれば、それを使う。
    fn of(profile: &Arc<Profile>) -> Result<Arc<Self>> {
        let key = Arc::downgrade(profile);
        let open = || OPEN.lock().unwrap_or_else(PoisonError::into_inner);
        let known = open()
            .iter()
            .filter(|(profile, _)| profile.ptr_eq(&key))
            .find_map(|(_, saving)| saving.upgrade());
        if let Some(saving) = known {
            return Ok(saving);
        }
        // 残っていなければ書き込みは終わっていて、ファイルが最新。
        let saving = Self::new(&read_file(profile)?);
        let mut open = open();
        open.retain(|(_, saving)| saving.strong_count() > 0);
        open.push((key, Arc::downgrade(&saving)));
        Ok(saving)
    }

    fn state(&self) -> MutexGuard<'_, SaveState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 書き終わるまで、長くても `limit` まで呼び出し元のスレッドを止め、保存できたかを返す。
    ///
    /// 時間切れは [`Error::Timeout`] で、保存は続く。書き込みの失敗は [`Error::Io`]。
    pub(crate) fn wait(&self, limit: Duration) -> Result<()> {
        let (state, _) = self
            .finished
            .wait_timeout_while(self.state(), limit, |state| state.writing)
            .unwrap_or_else(PoisonError::into_inner);
        if state.writing {
            return Err(Error::Timeout { limit });
        }
        state
            .failed
            .map_or(Ok(()), |kind| Err(Error::Io(kind.into())))
    }

    /// 最新の中身を書くまで続ける（専用のスレッドで動かす）。失敗したら、次の保存まで試し直さない。
    fn run(&self, write: Arc<WriteFile>) {
        loop {
            let text = Arc::clone(&self.state().latest);
            let result = write(&text);
            let mut state = self.state();
            if state.latest == text {
                // 待っていた側がすぐプロファイルを開き直せるよう、先に手放す。
                drop(write);
                state.writing = false;
                return self.finish(state, result.err());
            }
        }
    }

    /// 保存の結果を残す。失敗が続く間は、最初の 1 回だけ通知する。
    fn finish(&self, mut state: MutexGuard<'_, SaveState>, error: Option<io::Error>) {
        state.failed = error.map(|error| error.kind());
        let failed = state.failed.is_some();
        let first = failed && !state.notified;
        state.notified = failed;
        let hook = state.on_failure.clone().filter(|_| first);
        self.finished.notify_all();
        // 通知先が止まっても、取得と保存を止めない。
        drop(state);
        if let Some(hook) = hook {
            hook();
        }
    }
}

/// 保存したファイルの中身。大きすぎる・UTF-8 でないファイルは空とみなす。
fn read_file(profile: &Profile) -> Result<String> {
    let file = profile
        .create_file_in(DataKind::Cookies, OsStr::new(FILE_NAME))
        .map_err(|error| Error::Io(into_io(error)))?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_FILE_BYTES {
        return Ok(String::new());
    }
    Ok(String::from_utf8(bytes).unwrap_or_default())
}

/// プロファイル境界の違反（リンクへの差し替え等）は、入出力の失敗と区別できるよう `InvalidData` にする。
fn into_io(error: ProfileError) -> io::Error {
    match error {
        ProfileError::Io(source) => source,
        other => io::Error::new(io::ErrorKind::InvalidData, other),
    }
}

/// 保存するファイルの形。並びは [`CookieJar`] と同じ（末尾ほど最近使ったオリジン）。
#[derive(Default, Serialize, Deserialize)]
struct CookieFile {
    #[serde(default)]
    cookie: Vec<SavedCookie>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct SavedCookie {
    origin: String,
    /// `;` を含むことがあるため `set_cookie` に混ぜない（混ぜると送る範囲が広がる）。
    path: String,
    /// `Path` と `Max-Age` を除いた `Set-Cookie` の形。期限は絶対時刻（`Expires`）で持つ。
    set_cookie: String,
}

impl CookieJar {
    /// `profile` に保存した Cookie を読み込み、以後の変更も保存する。
    ///
    /// 壊れたファイル・大きすぎるファイルは読まずに空から始める。開けない・読めないときは、
    /// 空で上書きしないよう `Err` を返す。
    /// 前の取得器の保存がまだ終わっていなければ、ファイルではなくその中身を引き継ぐ。
    pub(crate) fn open(profile: Arc<Profile>) -> Result<Self> {
        let saving = Saving::of(&profile)?;
        let write = move |text: &str| {
            profile
                .replace_file_in(DataKind::Cookies, OsStr::new(FILE_NAME), text.as_bytes())
                .map_err(into_io)
        };
        Ok(Self::with_file(saving, Arc::new(write)))
    }

    /// `saving` の中身から始め、以後の変更を `write` で保存する。
    pub(crate) fn with_file(saving: Arc<Saving>, write: Arc<WriteFile>) -> Self {
        let mut jar = Self::default();
        let text = Arc::clone(&saving.state().latest);
        // 構文エラーは該当行（Cookie の値）を含むため、出さずに捨てる。
        for saved in toml::from_str::<CookieFile>(&text)
            .unwrap_or_default()
            .cookie
        {
            jar.restore(saved);
        }
        jar.file = Some((write, saving));
        jar
    }

    /// 保存した 1 件を、応答で受け取ったときと同じ検査を通して戻す。合わなければ捨てる。
    fn restore(&mut self, saved: SavedCookie) {
        let Ok(url) = Url::parse(&saved.origin) else {
            return;
        };
        if !matches!(url.scheme(), "http" | "https") || !saved.path.starts_with('/') {
            return;
        }
        let Ok(mut raw) = RawCookie::parse(saved.set_cookie) else {
            return;
        };
        raw.set_path(saved.path);
        let mut store = self.take(&url).unwrap_or_default();
        insert_raw(&mut store, raw, &url);
        self.put(&url, store);
    }

    /// 保存する中身。期限のある Cookie だけで、期限切れは含めない。
    fn to_toml(&self) -> String {
        let mut file = String::new();
        for (origin, store) in &self.stores {
            let (_, text) = origin_toml(origin, store);
            if text.len() <= MAX_SAVED_ORIGIN_BYTES {
                file.push_str(&text);
            }
        }
        file
    }

    /// 前の中身から変わったか、前の保存に失敗していれば、別のスレッドで保存を始める。
    pub(crate) fn save(&self) -> Option<Arc<Saving>> {
        let (write, saving) = self.file.as_ref()?;
        let text = self.to_toml();
        let mut state = saving.state();
        let changed = *state.latest != *text;
        if changed {
            state.latest = text.into();
        }
        if !state.writing {
            if !changed && state.failed.is_none() {
                return None;
            }
            let (write, worker) = (Arc::clone(write), Arc::clone(saving));
            let spawned = std::thread::Builder::new()
                .name("fandhe-cookie-save".to_owned())
                .spawn(move || worker.run(write));
            if let Err(error) = spawned {
                saving.finish(state, Some(error));
            } else {
                state.writing = true;
                state.failed = None;
            }
        }
        Some(Arc::clone(saving))
    }

    /// 保存に失敗したときに `hook` を呼ぶ。失敗が続く間は最初の 1 回だけ。
    pub(crate) fn on_save_failure(&self, hook: Arc<SaveFailureHook>) {
        if let Some((_, saving)) = &self.file {
            saving.state().on_failure = Some(hook);
        }
    }

    /// ファイルに保存するか。
    pub(crate) fn is_saved(&self) -> bool {
        self.file.is_some()
    }

    /// `url` のオリジンの Cookie を、操作モードのページの `set_cookies` に入れ替える（`PROF-7`・TASK-139・MS-11）。
    ///
    /// エラーなら何も変えない。ファイルへは [`Self::save`] で書く。送れない・`url` に合わない Cookie は写さない。
    pub(crate) fn replace(
        &mut self,
        set_cookies: &[String],
        url: &Url,
    ) -> std::result::Result<SavedLogin, LoginError> {
        if set_cookies.len() > MAX_COOKIES_PER_ORIGIN
            || set_cookies.iter().any(|c| c.len() > MAX_SET_COOKIE_BYTES)
        {
            return Err(LoginError::TooLarge);
        }
        let mut store = CookieStore::default();
        // 名前と `Path` が同じなら後から入れたものが残るため、逆順に入れて先のものを残す。
        for text in set_cookies.iter().rev() {
            insert_copied(&mut store, text, url);
        }
        let origin = url.origin().ascii_serialization();
        let (saved, text) = origin_toml(&origin, &store);
        let all = store.iter_unexpired().count();
        if all == 0 {
            return Err(LoginError::NoCookies);
        }
        if text.len() > MAX_SAVED_ORIGIN_BYTES {
            return Err(LoginError::TooLarge);
        }
        self.clear(&origin);
        self.put(url, store);
        Ok(SavedLogin {
            saved,
            memory_only: all.saturating_sub(saved),
        })
    }

    /// `origin` の Cookie を消し、消した数を返す。ファイルからは [`Self::save`] で消す。
    ///
    /// 先に送った要求の応答が後から届いても、書き戻さない。
    pub(crate) fn clear(&mut self, origin: &str) -> usize {
        self.marks.retain(|(key, _)| key != origin);
        let index = self.stores.iter().position(|(key, _)| key == origin);
        index.map_or(0, |i| self.stores.remove(i).1.iter_unexpired().count())
    }

    /// `origin` へ要求を送る前に取り、結果を覚えるまで持つ目印。
    pub(crate) fn mark(&mut self, origin: &str) -> Arc<()> {
        self.marks.retain(|(_, mark)| mark.strong_count() > 0);
        let mark = Arc::new(());
        self.marks.push((origin.to_owned(), Arc::downgrade(&mark)));
        mark
    }

    /// `mark` を取った後に、そのオリジンの入れ替え・消去が無いか。あれば、結果を覚えてはいけない。
    pub(crate) fn is_current(&self, mark: &Arc<()>) -> bool {
        self.marks
            .iter()
            .any(|(_, m)| m.as_ptr() == Arc::as_ptr(mark))
    }

    /// `url` からの応答の `Set-Cookie` を覚える。不正・上限超過の Cookie は黙って捨てる。
    /// `mark` を取った後に入れ替え・消去があれば、全部捨てる。
    ///
    /// ファイルへの書き込みは待たない。書き終わりを待つなら、戻り値の [`Saving::wait`] を使う。
    /// `Set-Cookie` が無くても、前の保存に失敗していれば保存し直す（待たせないため、戻り値は `None`）。
    pub(crate) fn store(
        &mut self,
        headers: &HeaderMap,
        url: &Url,
        mark: &Arc<()>,
    ) -> Option<Arc<Saving>> {
        if !headers.contains_key(SET_COOKIE) || !self.is_current(mark) {
            let (_, saving) = self.file.as_ref()?;
            let failed = saving.state().failed.is_some();
            if failed {
                self.save();
            }
            return None;
        }
        let mut store = self.take(url).unwrap_or_default();
        for value in headers.get_all(SET_COOKIE) {
            insert(&mut store, value, url);
        }
        self.put(url, store);
        self.save()
    }

    /// `url` へ送る `Cookie` ヘッダの値。無ければ `None`。
    ///
    /// `cross_origin` は、別のオリジンを経由したリダイレクトか。真なら `SameSite=Strict` を送らない。
    pub(crate) fn header(&mut self, url: &Url, cross_origin: bool) -> Option<HeaderValue> {
        let store = self.take(url)?;
        let mut cookies = store.matches(url);
        cookies.retain(|c| !(cross_origin && c.same_site().is_some_and(|s| s.is_strict())));
        // パスの長い順（RFC 6265 5.4）。同じ長さは名前順にして決定的にする。
        cookies.sort_by(|a, b| (b.path.len(), a.name()).cmp(&(a.path.len(), b.name())));
        let pairs: Vec<String> = cookies
            .iter()
            .map(|c| format!("{}={}", c.name(), c.value()))
            .collect();
        self.put(url, store);
        if pairs.is_empty() {
            return None;
        }
        let mut value = HeaderValue::from_str(&pairs.join("; ")).ok()?;
        value.set_sensitive(true);
        Some(value)
    }

    fn take(&mut self, url: &Url) -> Option<CookieStore> {
        let origin = url.origin().ascii_serialization();
        let index = self.stores.iter().position(|(key, _)| *key == origin)?;
        Some(self.stores.remove(index).1)
    }

    fn put(&mut self, url: &Url, store: CookieStore) {
        if store.iter_unexpired().next().is_none() {
            return;
        }
        if self.stores.len() >= MAX_ORIGINS {
            self.stores.remove(0);
        }
        self.stores
            .push((url.origin().ascii_serialization(), store));
    }
}

/// 1 オリジンの保存する中身と、その件数。期限のある Cookie だけで、期限切れは含めない。
fn origin_toml(origin: &str, store: &CookieStore) -> (usize, String) {
    let mut cookie: Vec<_> = store
        .iter_unexpired()
        .filter_map(|cookie| {
            let CookieExpiration::AtUtc(expires) = cookie.expires else {
                return None;
            };
            let mut raw = RawCookie::clone(cookie);
            raw.unset_path();
            // 残すと、読み込むたびに期限が延びる。
            raw.set_max_age(None);
            raw.set_expires(expires);
            Some(SavedCookie {
                origin: origin.to_owned(),
                path: cookie.path.to_string(),
                set_cookie: raw.to_string(),
            })
        })
        .collect();
    if cookie.is_empty() {
        return (0, String::new());
    }
    // 変わったかを中身で比べるため、並びを決める。
    cookie.sort();
    let count = cookie.len();
    (
        count,
        toml::to_string(&CookieFile { cookie }).unwrap_or_default(),
    )
}

/// 操作モードのページの Cookie を 1 件写す。`url` へ送れないものは写さない。
fn insert_copied(store: &mut CookieStore, text: &str, url: &Url) {
    let Ok(mut raw) = RawCookie::parse(text) else {
        return;
    };
    // `Path` の中の `;` は属性の区切りと見分けられず、読み直すと送る範囲が広がる。
    if raw.to_string() != text {
        return;
    }
    raw.unset_domain();
    // 期限は絶対時刻の `Expires` だけを使う。`Max-Age` は、写すたびに期限が延びる。
    raw.set_max_age(None);
    let name = raw.name().to_ascii_lowercase();
    let secure = raw.secure() == Some(true);
    if (name.starts_with("__secure-") && !secure)
        || (name.starts_with("__host-") && !(secure && raw.path() == Some("/")))
    {
        return;
    }
    // 1 件でもヘッダに書けないと、そのオリジンの Cookie が全部送られない。
    let pair = format!("{}={}", raw.name(), raw.value());
    let matches = Cookie::try_from_raw_cookie(&raw, url).is_ok_and(|c| c.matches(url));
    if matches && HeaderValue::from_str(&pair).is_ok() {
        insert_raw(store, raw, url);
    }
}

fn insert(store: &mut CookieStore, value: &HeaderValue, url: &Url) {
    if value.len() > MAX_SET_COOKIE_BYTES {
        return;
    }
    let Ok(text) = std::str::from_utf8(value.as_bytes()) else {
        return;
    };
    if let Ok(raw) = RawCookie::parse(text) {
        insert_raw(store, raw, url);
    }
}

fn insert_raw(store: &mut CookieStore, mut raw: RawCookie<'_>, url: &Url) {
    raw.unset_domain();
    let secure = raw.secure() == Some(true);
    let same_site_none = raw.same_site().is_some_and(|s| s.is_none());
    if (secure && url.scheme() != "https") || (same_site_none && !secure) {
        return;
    }
    let Ok(cookie) = Cookie::try_from_raw_cookie(&raw, url) else {
        return;
    };
    let known = cookie
        .domain
        .as_cow()
        .is_some_and(|host| store.contains(&host, &cookie.path, cookie.name()));
    if !known && store.iter_any().count() >= MAX_COOKIES_PER_ORIGIN {
        // cookie_store は期限切れを残すため、ここで捨てて空きを作る。
        let live = store.iter_unexpired().cloned().map(Ok::<_, ()>);
        let Ok(live) = CookieStore::from_cookies(live, false) else {
            return;
        };
        *store = live;
        if store.iter_any().count() >= MAX_COOKIES_PER_ORIGIN {
            return;
        }
    }
    // 期限切れの Cookie は既存の削除として働き、`Err` は「覚えるものが無い」だけ。
    let _ = store.insert(cookie.into_owned(), url);
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    fn url(url: &str) -> Url {
        Url::parse(url).expect("valid url")
    }

    fn jar_with(set_cookies: &[&str], from: &str) -> CookieJar {
        let mut jar = CookieJar::default();
        set(&mut jar, set_cookies, from);
        jar
    }

    const LONG: Duration = Duration::from_secs(30);

    fn set(jar: &mut CookieJar, set_cookies: &[&str], from: &str) {
        if let Some(saving) = start_set(jar, set_cookies, from) {
            saving.wait(LONG).expect("saved");
        }
    }

    fn start_set(jar: &mut CookieJar, set_cookies: &[&str], from: &str) -> Option<Arc<Saving>> {
        let mut headers = HeaderMap::new();
        for value in set_cookies {
            headers.append(SET_COOKIE, HeaderValue::from_str(value).expect("header"));
        }
        let mark = jar.mark(&url(from).origin().ascii_serialization());
        jar.store(&headers, &url(from), &mark)
    }

    fn sent(jar: &mut CookieJar, to: &str) -> Option<String> {
        sent_after(jar, to, false)
    }

    fn sent_after(jar: &mut CookieJar, to: &str, cross_origin: bool) -> Option<String> {
        jar.header(&url(to), cross_origin)
            .map(|v| v.to_str().expect("ascii").to_string())
    }

    /// `PROF-7`: 発行したオリジンにだけ返す（`Domain` を指定しても広がらない）。
    #[test]
    fn prof_7_cookie_is_returned_only_to_issuing_origin() {
        for domain in ["", "; Domain=example.com", "; Domain=other.test"] {
            let mut jar = jar_with(&[&format!("sid=a{domain}")], "https://app.example.com/");
            for other in [
                "http://app.example.com/",
                "https://app.example.com:8443/",
                "https://example.com/",
                "https://x.app.example.com/",
                "https://other.test/",
            ] {
                assert_eq!(sent(&mut jar, other), None, "{domain} {other}");
            }
            assert_eq!(
                sent(&mut jar, "https://app.example.com/x").as_deref(),
                Some("sid=a")
            );
        }
        for origin in ["http://127.0.0.1:8080/", "http://[::1]:8080/"] {
            let mut jar = jar_with(&["sid=a"], origin);
            assert_eq!(sent(&mut jar, origin).as_deref(), Some("sid=a"), "{origin}");
        }
    }

    /// `PROF-7`: `Secure` は https の応答からだけ覚える。`SameSite=None` は `Secure` が要る。
    #[test]
    fn prof_7_secure_and_same_site_none_rules() {
        for http in ["http://example.com/", "http://127.0.0.1/"] {
            let mut jar = jar_with(
                &["a=1; Secure", "b=2; SameSite=None", "c=3; HttpOnly"],
                http,
            );
            assert_eq!(sent(&mut jar, http).as_deref(), Some("c=3"), "{http}");
        }
        let https = "https://example.com/";
        let mut jar = jar_with(&["a=1; Secure", "b=2; SameSite=None; Secure"], https);
        assert_eq!(sent(&mut jar, https).as_deref(), Some("a=1; b=2"));
    }

    /// `PROF-7`: `Path` に合う要求にだけ、長い順で返す。
    #[test]
    fn prof_7_path_is_respected() {
        let mut jar = jar_with(&["a=root; Path=/", "b=in; Path=/in"], "https://e.test/");
        let cases = [
            ("/", "a=root"),
            ("/inner", "a=root"),
            ("/in/x", "b=in; a=root"),
        ];
        for (path, expected) in cases {
            let to = format!("https://e.test{path}");
            assert_eq!(sent(&mut jar, &to).as_deref(), Some(expected), "{path}");
        }
    }

    /// `PROF-7`: 別のオリジンを経由したら `SameSite=Strict` は送らない。
    #[test]
    fn prof_7_same_site_strict_is_withheld_after_cross_origin_redirect() {
        let set_cookies = ["a=1; SameSite=Strict", "b=2; SameSite=Lax", "c=3"];
        let mut jar = jar_with(&set_cookies, "https://e.test/");
        let to = "https://e.test/";
        assert_eq!(sent(&mut jar, to).as_deref(), Some("a=1; b=2; c=3"));
        assert_eq!(sent_after(&mut jar, to, true).as_deref(), Some("b=2; c=3"));
    }

    /// `PROF-7`: 期限切れは覚えず、期限切れの `Set-Cookie` は既存を消す。極端な値でも落ちない。
    #[test]
    fn prof_7_expiry_and_deletion() {
        let e = "https://e.test/";
        let past = "Expires=Thu, 01 Jan 1970 00:00:00 GMT";
        for expired in ["Max-Age=0", "Max-Age=-1", past] {
            let mut jar = jar_with(&["sid=a; Max-Age=3600"], e);
            assert_eq!(sent(&mut jar, e).as_deref(), Some("sid=a"));
            set(&mut jar, &[&format!("sid=; {expired}")], e);
            assert_eq!(sent(&mut jar, e), None, "{expired}");
        }
        let mut jar = jar_with(&["sid=a; Max-Age=99999999999999999999"], e);
        assert_eq!(sent(&mut jar, e).as_deref(), Some("sid=a"));
    }

    /// `PROF-7`: 大きさ・件数・オリジンの数に上限がある。
    #[test]
    fn prof_7_limits_are_enforced() {
        let e = "https://e.test/";
        let big = format!("big={}", "x".repeat(MAX_SET_COOKIE_BYTES));
        let mut jar = jar_with(&[&big], e);
        assert_eq!(sent(&mut jar, e), None);

        for i in 0..MAX_COOKIES_PER_ORIGIN + 5 {
            set(&mut jar, &[&format!("c{i}=1")], e);
        }
        let header = sent(&mut jar, e).expect("cookies");
        assert_eq!(header.split("; ").count(), MAX_COOKIES_PER_ORIGIN);
        // 上限でも既存は更新でき、消せば空きができる。
        set(&mut jar, &["c0=; Max-Age=0", "new=1", "c1=2"], e);
        let header = sent(&mut jar, e).expect("cookies");
        assert!(
            header.contains("new=1") && header.contains("c1=2"),
            "{header}"
        );
        assert_eq!(header.split("; ").count(), MAX_COOKIES_PER_ORIGIN);

        for i in 0..MAX_ORIGINS {
            set(&mut jar, &["a=1"], &format!("https://h{i}.test/"));
        }
        assert_eq!(jar.stores.len(), MAX_ORIGINS);
        assert_eq!(sent(&mut jar, e), None);
        assert_eq!(sent(&mut jar, "https://h0.test/").as_deref(), Some("a=1"));
    }

    /// `PROF-7`・`SEC-2`: 送るヘッダの `Debug` に値が出ない。
    #[test]
    fn prof_7_header_debug_does_not_expose_value() {
        let mut jar = jar_with(&["sid=secret-value"], "https://e.test/");
        let header = jar.header(&url("https://e.test/"), false).expect("header");
        assert_eq!(format!("{header:?}"), "Sensitive");
    }

    /// `PROF-7`（TASK-139・MS-11）: 操作モードの Cookie は、今のオリジンに縛って前の分と入れ替える。
    #[test]
    fn prof_7_replace_binds_cookies_to_origin() {
        let root = TempRoot::new("replace");
        let mut jar = root.open();
        let e = "https://app.e.test/in/x";
        set(&mut jar, &["old=1; Max-Age=3600"], e);
        let expires = "Expires=Fri, 31 Dec 2094 00:00:00 GMT";
        let cookies = [
            format!(
                "sid=first; HttpOnly; SameSite=Strict; Secure; Path=/; Domain=app.e.test; Max-Age=9; {expires}"
            ),
            format!("sid=second; Path=/; Domain=e.test; {expires}"),
            format!("wide=1; Path=/; Domain=e.test; {expires}"),
            "age=1; Path=/; Max-Age=3600".to_owned(),
            "__Secure-a=1; Path=/".to_owned(),
            "__Host-b=1; Secure; Path=/in".to_owned(),
            "elsewhere=1; Path=/other".to_owned(),
            "bad=\u{1}; Path=/".to_owned(),
            "split=1; SameSite=Strict; Secure; Path=/;SameSite=Lax".to_owned(),
        ];
        let in_flight = jar.mark("https://app.e.test");
        let saved = jar.replace(&cookies, &url(e)).expect("replaced");
        assert!(!jar.is_current(&in_flight));
        assert_eq!((saved.saved, saved.memory_only), (2, 1));
        assert_eq!(
            sent(&mut jar, e).as_deref(),
            Some("age=1; sid=first; wide=1")
        );
        for other in ["https://e.test/in/x", "https://x.app.e.test/in/x"] {
            assert_eq!(sent(&mut jar, other), None, "{other}");
        }
        jar.save().expect("saving").wait(LONG).expect("saved");
        let text = root.text();
        assert_eq!(text.matches("[[cookie]]").count(), 2);
        assert!(text.contains("sid=first; HttpOnly; SameSite=Strict; Secure; Expires="));
    }

    /// `PROF-7`（TASK-139・MS-11）: 保存できる大きさを超えたら、一部だけを残さず全体を断る。
    #[test]
    fn prof_7_replace_refuses_oversized_login() {
        let e = "https://e.test/";
        let mut jar = jar_with(&["old=1"], e);
        let cookies: Vec<_> = (0..11)
            .map(|i| {
                let value = "x".repeat(4000);
                format!("c{i}={value}; Expires=Fri, 31 Dec 2094 00:00:00 GMT")
            })
            .collect();
        let refused = jar.replace(&cookies, &url(e));
        assert!(matches!(refused, Err(LoginError::TooLarge)));
        assert_eq!(sent(&mut jar, e).as_deref(), Some("old=1"));
    }

    /// 試験ごとのプロファイルの置き場所（drop で消す）。
    struct TempRoot(std::path::PathBuf);

    impl TempRoot {
        fn new(name: &str) -> Self {
            let dir = format!("fandhe-cookie-jar-{}-{name}", std::process::id());
            Self(fandhe_browser_profile::test_base_dir().join(dir))
        }

        fn open(&self) -> CookieJar {
            let profile = Profile::open(&self.0).expect("open profile");
            CookieJar::open(Arc::new(profile)).expect("open jar")
        }

        fn file(&self) -> std::path::PathBuf {
            self.0.join("cookies").join(FILE_NAME)
        }

        fn text(&self) -> String {
            std::fs::read_to_string(self.file()).expect("read cookie file")
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// `PROF-7`（TASK-116・MS-3）: 開き直すと、期限のある Cookie だけが残る。別のプロファイルには出ない。
    #[test]
    fn prof_7_persistent_cookies_survive_reopen() {
        let root = TempRoot::new("reopen");
        let e = "https://e.test/a;b/login";
        let mut jar = root.open();
        set(
            &mut jar,
            &[
                "session=1; Path=/",
                "keep=\"q\\'%3B\"; Path=/; Max-Age=3600; Secure; HttpOnly; SameSite=Strict",
                "narrow=1; Max-Age=3600",
            ],
            e,
        );
        set(&mut jar, &["other=1; Max-Age=3600"], "http://127.0.0.1:81/");
        drop(jar);

        let mut jar = root.open();
        let keep = "keep=\"q\\'%3B\"";
        assert_eq!(sent(&mut jar, "https://e.test/").as_deref(), Some(keep));
        assert_eq!(sent_after(&mut jar, "https://e.test/", true), None);
        // 既定のパス `/a;b` は、`;` を含んでも広がらない。
        assert_eq!(sent(&mut jar, "https://e.test/a").as_deref(), Some(keep));
        assert_eq!(sent(&mut jar, e), Some(format!("narrow=1; {keep}")));
        assert_eq!(
            sent(&mut jar, "http://127.0.0.1:81/").as_deref(),
            Some("other=1")
        );
        assert_eq!(sent(&mut jar, "http://127.0.0.1/"), None);
        let text = root.text();
        assert!(!text.contains("session"), "{text}");

        assert_eq!(sent(&mut TempRoot::new("reopen-other").open(), e), None);
    }

    /// `PROF-7`（TASK-116・MS-3）: 期限は絶対時刻で保存し、期限切れは読み込まない。
    #[test]
    fn prof_7_saved_expiry_is_absolute() {
        let root = TempRoot::new("expiry");
        let e = "https://e.test/";
        set(&mut root.open(), &["sid=a; Max-Age=3600; Path=/"], e);
        let text = root.text();
        assert!(!text.contains("Max-Age"), "{text}");
        let (head, rest) = text.split_once("Expires=").expect("expires");
        let (_, tail) = rest.split_once(" GMT").expect("gmt");
        assert_eq!(sent(&mut root.open(), e).as_deref(), Some("sid=a"));

        let expired = format!("{head}Expires=Thu, 01 Jan 1970 00:00:00 GMT{tail}");
        std::fs::write(root.file(), expired).expect("write");
        assert_eq!(sent(&mut root.open(), e), None);
    }

    /// `PROF-7`（TASK-116・MS-3）: 読み込んだ Cookie のログアウトもファイルに残る。
    #[test]
    fn prof_7_deletion_is_saved() {
        let root = TempRoot::new("deletion");
        let e = "https://e.test/";
        set(&mut root.open(), &["sid=a; Max-Age=3600"], e);
        set(&mut root.open(), &["sid=; Max-Age=0"], e);
        assert_eq!(root.text(), "");
        assert_eq!(sent(&mut root.open(), e), None);
    }

    /// `PROF-7`（TASK-116・MS-3）: 書き込みが止まっている間の変更は待たずに受け付け、最後の中身が残る。
    #[test]
    fn prof_7_last_contents_win_while_write_is_stalled() {
        let (started, has_started) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let released = Mutex::new(released);
        let file = Arc::new(Mutex::new(String::new()));
        let written = Arc::clone(&file);
        let write = move |text: &str| {
            let _ = started.send(());
            let released = released.lock().expect("lock").recv_timeout(LONG);
            *written.lock().expect("lock") = text.to_owned();
            released.map_err(io::Error::other)
        };
        let mut jar = CookieJar::with_file(Saving::new(""), Arc::new(write));
        let e = "https://e.test/";
        start_set(&mut jar, &["sid=a; Max-Age=3600"], e).expect("saving");
        has_started.recv_timeout(LONG).expect("started");
        // ログアウト後の中身は、書き込みを始める前と同じ空。
        start_set(&mut jar, &["sid=b; Max-Age=3600"], e).expect("saving");
        let saving = start_set(&mut jar, &["sid=; Max-Age=0"], e).expect("saving");
        assert_eq!(*file.lock().expect("lock"), "");
        release.send(()).expect("release");
        has_started.recv_timeout(LONG).expect("started");
        assert!(file.lock().expect("lock").contains("sid=a"));
        release.send(()).expect("release");
        saving.wait(LONG).expect("saved");
        assert_eq!(*file.lock().expect("lock"), "");
        // 間の `sid=b` は書かない。
        assert!(has_started.try_recv().is_err());
    }

    /// `PROF-7`（TASK-116・MS-3）: 保存中に同じプロファイルを開き直しても、消した Cookie は戻らず、ファイルにも残らない。
    #[test]
    fn prof_7_reopen_while_saving_keeps_latest_cookies() {
        let root = TempRoot::new("reopen-saving");
        let e = "https://e.test/";
        set(&mut root.open(), &["sid=old; Max-Age=3600"], e);

        let profile = Arc::new(Profile::open(&root.0).expect("open profile"));
        let (release, released) = mpsc::channel::<()>();
        let released = Mutex::new(released);
        let target = Arc::clone(&profile);
        let write = move |text: &str| {
            let released = released.lock().expect("lock").recv_timeout(LONG);
            released.map_err(io::Error::other)?;
            target
                .replace_file_in(DataKind::Cookies, OsStr::new(FILE_NAME), text.as_bytes())
                .map_err(into_io)
        };
        let saving = Saving::of(&profile).expect("saving");
        let mut jar = CookieJar::with_file(saving, Arc::new(write));
        let saving = start_set(&mut jar, &["sid=; Max-Age=0"], e).expect("saving");
        drop(jar);

        let mut jar = CookieJar::open(Arc::clone(&profile)).expect("reopen");
        assert!(root.text().contains("sid=old"), "save is still stalled");
        assert_eq!(sent(&mut jar, e), None);
        // 止まっている保存の後に、開き直した側の変更が書かれる。
        let next = start_set(&mut jar, &["new=1; Max-Age=3600"], e).expect("saving");
        let stalled = saving.wait(Duration::ZERO);
        assert!(matches!(stalled, Err(Error::Timeout { .. })), "{stalled:?}");
        release.send(()).expect("release");
        release.send(()).expect("release");
        next.wait(LONG).expect("saved");
        let text = root.text();
        assert!(text.contains("new=1") && !text.contains("sid"), "{text}");
    }

    /// `PROF-7`（TASK-116・MS-3）: 境界の違反で保存に失敗しても、開き直した側が中身を引き継いで保存し直せる。
    #[cfg(unix)]
    #[test]
    fn prof_7_failed_save_is_retried_after_reopen() {
        let root = TempRoot::new("reopen-failed");
        let e = "https://e.test/";
        let profile = Arc::new(Profile::open(&root.0).expect("open profile"));
        let mut jar = CookieJar::open(Arc::clone(&profile)).expect("open jar");
        std::fs::remove_file(root.file()).expect("remove");
        std::os::unix::fs::symlink(root.0.join("outside"), root.file()).expect("symlink");
        let saving = start_set(&mut jar, &["sid=a; Max-Age=3600"], e).expect("saving");
        let error = saving.wait(LONG).expect_err("link is rejected");
        assert!(
            matches!(&error, Error::Io(source) if source.kind() == io::ErrorKind::InvalidData),
            "{error:?}"
        );

        let mut reopened = CookieJar::open(profile).expect("reopen");
        drop((jar, saving));
        assert_eq!(sent(&mut reopened, e).as_deref(), Some("sid=a"));
        std::fs::remove_file(root.file()).expect("remove link");
        let retry = reopened.save().expect("retry");
        retry.wait(LONG).expect("saved");
        assert!(root.text().contains("sid=a"));
        assert!(reopened.save().is_none());
    }

    /// `PROF-7`（TASK-116・MS-3）: 保存の失敗は続く間に 1 回だけ通知し、保存できた後の失敗はまた通知する。
    #[test]
    fn prof_7_save_failure_is_notified_once_until_saved() {
        let (notified, notices) = std::sync::mpsc::channel();
        let full = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let is_full = Arc::clone(&full);
        let write = move |_: &str| match is_full.load(std::sync::atomic::Ordering::SeqCst) {
            true => Err(io::ErrorKind::StorageFull.into()),
            false => Ok(()),
        };
        let mut jar = CookieJar::with_file(Saving::new(""), Arc::new(write));
        jar.on_save_failure(Arc::new(move || notified.send(()).expect("send")));
        for (name, fails) in [("a", true), ("b", true), ("c", false), ("d", true)] {
            full.store(fails, std::sync::atomic::Ordering::SeqCst);
            let cookie = format!("{name}=1; Max-Age=3600");
            let saving = start_set(&mut jar, &[&cookie], "https://e.test/").expect("saving");
            assert_eq!(saving.wait(LONG).is_err(), fails, "{name}");
        }
        // 書くスレッドが終わると通知先が閉じ、数え終わる。
        drop(jar);
        assert_eq!(notices.iter().count(), 2);
    }

    /// `PROF-7`（TASK-116・MS-3）: 壊れたファイル・大きすぎるファイルは空から始め、次の保存で直る。
    #[test]
    fn prof_7_broken_file_starts_empty() {
        let root = TempRoot::new("broken");
        let e = "https://e.test/";
        set(&mut root.open(), &["sid=a; Max-Age=3600"], e);
        let good = root.text();
        let big = format!("{good}#{}", "x".repeat(MAX_FILE_BYTES));
        let mut not_utf8 = good.clone().into_bytes();
        not_utf8.extend(b"#\xff");
        let cut = good.as_bytes()[..good.len() - 4].to_vec();
        for broken in [big.into_bytes(), not_utf8, cut] {
            std::fs::write(root.file(), broken).expect("write");
            let mut jar = root.open();
            assert_eq!(sent(&mut jar, e), None);
            set(&mut jar, &["new=1; Max-Age=3600"], e);
            drop(jar);
            assert_eq!(sent(&mut root.open(), e).as_deref(), Some("new=1"));
        }
    }

    /// `PROF-7`（TASK-116・MS-3）: 上限を超えるオリジンは保存せず、ほかのオリジンの分は残る。
    #[test]
    fn prof_7_oversized_origin_is_not_saved() {
        let root = TempRoot::new("size");
        let mut jar = root.open();
        set(&mut jar, &["sid=a; Max-Age=3600"], "https://e.test/");
        let big = "x".repeat(4000);
        for i in 0..MAX_SAVED_ORIGIN_BYTES / big.len() + 1 {
            let value = format!("c{i}={big}; Max-Age=3600");
            set(&mut jar, &[&value], "https://big.test/");
        }
        drop(jar);
        let mut jar = root.open();
        assert_eq!(sent(&mut jar, "https://big.test/"), None);
        assert_eq!(sent(&mut jar, "https://e.test/").as_deref(), Some("sid=a"));
    }

    /// `PROF-5`・`PROF-7`（TASK-53・TASK-116・MS-3）: ファイルは本人だけが読め、プロファイルを消すと消える。
    #[cfg(unix)]
    #[test]
    fn prof_5_prof_7_cookie_file_is_private_and_deleted_with_profile() {
        use std::os::unix::fs::PermissionsExt;

        let root = TempRoot::new("delete");
        let e = "https://e.test/";
        set(&mut root.open(), &["sid=a; Max-Age=3600"], e);
        let mode = std::fs::metadata(root.file())
            .expect("metadata")
            .permissions();
        assert_eq!(mode.mode() & 0o777, 0o600);
        Profile::open(&root.0)
            .expect("open")
            .delete()
            .expect("delete");
        assert!(!root.file().exists());
        assert_eq!(sent(&mut root.open(), e), None);
    }

    /// `PROF-7`（TASK-116・MS-3）: 保存先を開けないときは、空で上書きせずエラーにする。
    #[test]
    fn prof_7_unreadable_file_is_an_error() {
        let root = TempRoot::new("unreadable");
        let profile = Arc::new(Profile::open(&root.0).expect("open"));
        std::fs::create_dir(root.file()).expect("create dir");
        assert!(matches!(CookieJar::open(profile), Err(Error::Io(_))));
    }
}
