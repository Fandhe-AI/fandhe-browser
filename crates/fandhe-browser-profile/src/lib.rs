//! プロファイル（ユーザーデータディレクトリ）の分離を担う crate。
//!
//! `fandhe-browser-cli`（TASK-41 で追加予定）が `Profile::open(root)` で開き、構築した `AppState` を cdp / ai のサーバーへ渡す。
//! データディレクトリ分離＋advisory lock＋パーミッション 700 で別プロファイル・別プロセスとのデータ混線を防ぐ
//! （`PROF-1`・`PROF-6`、TASK-50、MS-3「基盤層・JS エンジン・プロファイル・OS 差異吸収層」）。
//! 実装済みの範囲は次のとおり（REPAIR-3: 実装済みを装う公開 API・ダミー実装は置かない）。
//!
//! - ルートと 4 種別ディレクトリの作成・Unix の `0o700`（TASK-50（50.1））。パストラバーサル防止（`PROF-4`、TASK-50（50.2））は
//!   字句検査の二重防御に加え、Unix ではハンドル基準の `openat` + `NOFOLLOW`（`Profile::create_file_in`）。
//! - `profile.lock`（`File::try_lock`。`fs2` は不採用）による二重 open の拒否（`PROF-1`、TASK-50（50.3）・TASK-54（54.3））。
//!   `tests/lock_cross_platform.rs` が 3 OS で別プロセス競合を確認（`Profile::open` 経由は Unix 限定）。
//! - 権限・データ隔離の確認（TASK-50（50.4））。並行時の分離は `PROF-6` で成立し、`PROF-2`（TASK-51）は `tests/isolation.rs`、
//!   `PROF-3`（TASK-52）は `tests/concurrent_isolation.rs` が確認する。`Profile::delete`（`PROF-5`、TASK-53（53.2））。
//! - `ProfileStore`（`XOS-7`、TASK-60（60.2））・`OsDefaultStore`（TASK-60（60.3））・`ExplicitStore`/`OverridableStore`
//!   （`PROF-1`、TASK-60（60.4））、`to_long_path`（`XOS-8`、TASK-61（61.1））、名前正規化の ASCII 部分（`XOS-9`、TASK-62（62.1））。
//! - Windows のアクセス制限（`XOS-7`〜`XOS-10`）: `%LOCALAPPDATA%` 配下のルートだけ `Profile::open` が成功し、新規ルートは保護付き DACL
//!   を読み戻し検証、既存ルートは所有者・DACL を検証（許可外は `InvalidLayout`、配下外は `Unsupported`）。作成・open は親ハンドル起点の
//!   NT API（`unsafe` は `win32` に限る。限界は `local_root.rs`）で、`create_file_in` もハードリンク数・所有者・DACL を検証する。
//! - 未実装: `ProfileStore::delete` から `Profile::delete` への接続、非 ASCII の名前エンコードと正規化の組み込み、
//!   Windows の任意パス許可（ACL 明示設定）・ハンドル基準の走査・`Profile::delete`。

pub mod normalize;
pub mod profile;
pub mod store;
mod test_base;

// Windows の実装と、他 OS では単体テストだけが使う（未使用警告をモジュール単位の
// `allow` で消さず、コンパイル対象を cfg で絞る）。
#[cfg(any(windows, test))]
mod local_root;
// Windows 限定。Win32/NT 呼び出しと `unsafe` を置く唯一のモジュール。
#[cfg(windows)]
mod win32;
// unix・Windows の `Profile::open` と単体テストが使う。それ以外の OS では未使用。
#[cfg(any(unix, windows, test))]
mod lock;

pub use normalize::{MAX_REGISTRY_ENTRIES, NameRegistry, NormalizedName, normalize_name};
pub use profile::{
    DataKind, Profile, ProfileError, SafeComponent, assert_within_root, sanitize_component,
};
pub use store::{
    APP_DIR_NAME, ExplicitStore, LongPath, LongPathKind, OsDefaultStore, OverridableStore,
    ProfileStore, ResolvedRoot, RootSource, to_long_path,
};
#[doc(hidden)]
pub use test_base::test_base_dir;
