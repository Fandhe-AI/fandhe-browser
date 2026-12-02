//! 子プロセスのヒープ外メモリに OS 側の上限を掛ける（`JS-1`・`TASK-29`。設計書 §5。OWASP A04 対策）。
//! [`super::v8_engine`] の `MAX_ISOLATE_HEAP_BYTES`（128 MiB）は V8 のヒープにしか効かないため、「OS による制限＋親の監視」で多層防御する。
//! - 子側・起動直後: OS のプロセス単位メモリ上限を自分へ設定する（[`enforce_child_memory_limit`]。`worker_main` から呼ぶ）。失敗なら評価前に終了（fail-closed）
//! - 子側・Isolate 生成時: backing store の合計が [`MAX_ARRAY_BUFFER_ALLOCATION_BYTES`] を超える確保を拒否するアロケータ
//!   （[`new_bounded_array_buffer_allocator`]）。**既知の抜け穴（実測済み。REPAIR-3）**: resizable `ArrayBuffer`・growable `SharedArrayBuffer` は
//!   `Reallocate` 経由で、`v8` crate の `RustAllocatorVtable` に再確保フックが無く回避できる（フックが入れば再評価する）
//! - 子側・Context 生成直後: WebAssembly を無効化する（`V8Engine::new_with_heap_limit`。検証に失敗したら Isolate 生成を `BindingFailed` で失敗させる）。
//!   wasm のメモリは上記アロケータを通らないため経路ごと塞ぐ。多層防御として [`configure_wasm_max_mem_pages_flag`] も設定する。
//!   Web 互換の制約: `WebAssembly` は常に `undefined`（wasm が必要になれば TASK-30 以降でユーザーへ再確認する）
//! - 親側・子の寿命のあいだ: 使用量を定期監視し超過で kill する（[`read_child_rss_bytes`]。`MemoryMonitor`）。`ResourceLimitExceeded` への分類と
//!   子の作り直しは **3 OS 共通で最終的にこの監視が担う**。[`RSS_POLL_INTERVAL`] の分だけ後追いで、単発の取得失敗は fail-open、
//!   [`super::process_engine::MAX_CONSECUTIVE_PROBE_FAILURES`] 回連続なら fail-closed（子を kill し以後の評価は `EngineUnavailable`）
//!
//! # OS ごとの強制の強さ（実装済みを装わない。REPAIR-3）
//! - Linux: `RLIMIT_DATA`（[`LINUX_RLIMIT_DATA_CEILING_BYTES`]＝2 GiB。[`MAX_CHILD_RSS_BYTES`] とは別の値）は最終防衛線にとどまる
//!   （V8 の `CodeRange` 予約だけで数百 MiB を消費し、256 MiB では V8 が起動できない）。`oom_score_adj`（[`prefer_child_as_oom_victim`]）は優先度のヒントで、書き込み失敗は警告のみで続行
//! - Windows: Job Object の `JOB_OBJECT_LIMIT_PROCESS_MEMORY`（[`WINDOWS_PROCESS_MEMORY_LIMIT_BYTES`]＝384 MiB）は超過時に確保が失敗するだけで子は終了しない
//!   （`windows-sys` 直呼び。unsafe は `windows_job`・`read_rss_windows` に限定）。親の監視はコミット量（`PrivateUsage`）を見る。本番値への到達と `ArrayBuffer` 以外の確保は未検証
//! - macOS: OS 側の手段が無く（`setrlimit` は `EINVAL`）、[`enforce_child_memory_limit`] は何もせず成功を返す（fail-closed にすると子が起動できない）。
//!   アロケータ・wasm 無効化は部分的な防御で、唯一の防衛線は親の RSS 監視。`ps` は `PATH` に依存せず絶対パス（[`PS_ABSOLUTE_PATH`]）で起動する

#[cfg(feature = "js-v8")]
use std::alloc::{Layout, alloc, alloc_zeroed, dealloc};
#[cfg(feature = "js-v8")]
use std::ffi::c_void;
#[cfg(target_os = "macos")]
use std::io::Read;
#[cfg(target_os = "linux")]
use std::path::Path;
#[cfg(feature = "js-v8")]
use std::ptr::NonNull;
#[cfg(feature = "js-v8")]
use std::sync::Arc;
#[cfg(feature = "js-v8")]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
#[cfg(target_os = "macos")]
use std::time::Instant;

/// [`super::v8_engine`] の `MAX_ISOLATE_HEAP_BYTES`（V8 の Isolate ヒープ
/// 上限。128 MiB）に加えて、ヒープ外メモリ（`ArrayBuffer` の backing
/// store・wasm メモリ・V8 自身のコード領域や snapshot・Rust ホスト
/// バイナリの通常の確保）に許容する上乗せ分（バイト）。
///
/// 128 MiB という値の根拠: 本対応の実装時に、子プロセス（デバッグ
/// ビルド）を実際に起動し、ハンドシェイク直後・トリビアルなスクリプト
/// 評価後の RSS を `ps`／`/proc/<pid>/status` で測定したところ、いずれも
/// 10〜25 MiB 程度であった（`tests/v8_worker.rs` の各ケースを実行し
/// ながら計測。Isolate 起動・snapshot 展開・永続 Context 生成に伴う
/// **常駐**メモリのオーバーヘッドは実測で 25 MiB を大きく下回る。ただし
/// これは RSS＝実際に触れた物理メモリの話であり、仮想アドレス予約
/// （`VmData`）は別の話である。後者は本モジュールのドキュメントコメント
/// 「OS ごとの強制の強さ」節が説明するとおり、Linux の `RLIMIT_DATA` の
/// 実効値を大きく左右する）。128 MiB はこの RSS 実測値の約 5〜8 倍の
/// 余裕を持たせており、本 crate が現時点でサポートする単純なスクリプト
/// 評価・DOM 風バインディングが誤って上限に触れることを避けつつ、
/// 際限のない確保だけは確実に止めることを狙った値である。
const HEAP_EXTERNAL_ALLOWANCE_BYTES: u64 = 128 * 1024 * 1024;

/// RSS しきい値の算出に使う「エンジンのヒープ上限」の基準値（バイト）。
/// V8 は Isolate ヒープ上限（`v8_engine::MAX_ISOLATE_HEAP_BYTES`）を使う。
/// boa（`js-boa` のみ）には専用のヒープ上限 API が無いため、同じ 128 MiB を
/// 基準にして V8 と同じ監視しきい値（320 MiB）にそろえる（`TASK-32.2`）。
#[cfg(feature = "js-v8")]
const CHILD_HEAP_BASELINE_BYTES: u64 = super::v8_engine::MAX_ISOLATE_HEAP_BYTES as u64;
#[cfg(not(feature = "js-v8"))]
const CHILD_HEAP_BASELINE_BYTES: u64 = 128 * 1024 * 1024;

/// 親が子の RSS を監視する際のしきい値（バイト）。V8 の Isolate ヒープ
/// 上限（[`super::v8_engine`] の `MAX_ISOLATE_HEAP_BYTES`。128 MiB）と
/// [`HEAP_EXTERNAL_ALLOWANCE_BYTES`]（128 MiB）の合計 256 MiB に対し、
/// RSS には共有ライブラリ・コード領域・スレッドスタックなど V8 の
/// ヒープ／backing store 以外の分も乗るため、誤検知を避ける余裕として
/// 64 MiB を上乗せする（合計 320 MiB）。`ResourceLimitExceeded` への
/// 分類・子の作り直しは 3 OS 共通で最終的にこのしきい値に基づく親側の
/// 監視が担う（モジュール冒頭のドキュメントコメント参照）。
/// [`RSS_POLL_INTERVAL`] のドキュメントコメントが説明する「後追い」の
/// 限界とあわせて運用する。
///
/// [`LINUX_RLIMIT_DATA_CEILING_BYTES`]・[`WINDOWS_PROCESS_MEMORY_LIMIT_BYTES`]
/// とは意図的に値を分離している（Linux は本モジュールのドキュメント
/// コメント「OS ごとの強制の強さ」節の実測結果を参照。Windows は
/// [`WINDOWS_PROCESS_MEMORY_LIMIT_BYTES`] のドキュメントコメントが説明
/// するとおり、本しきい値より 64 MiB 大きい値にしている）。
pub(crate) const MAX_CHILD_RSS_BYTES: u64 =
    CHILD_HEAP_BASELINE_BYTES + HEAP_EXTERNAL_ALLOWANCE_BYTES + 64 * 1024 * 1024;

/// 親が子のメモリ使用量をポーリングする間隔。50〜100 ミリ秒の範囲で、
/// 監視の追随性（短いほど検出が速い）と監視自体のコスト（`ps` の起動を
/// 伴う macOS では特に、短すぎると監視自体が負荷になる）の折衷として
/// 75 ミリ秒を選んだ。
///
/// 3 OS 共通の値にしている（Windows の監視は `GetProcessMemoryInfo`
/// （psapi.dll の直接呼び出し。プロセス起動を伴わない）のため、起動コストを
/// 理由に間隔を変える必要が無い。[`read_rss_windows`] 参照）。
pub(crate) const RSS_POLL_INTERVAL: Duration = Duration::from_millis(75);

/// Linux の `RLIMIT_DATA`（soft/hard 両方）に設定したい上限（バイト。2 GiB）。[`MAX_CHILD_RSS_BYTES`]（320 MiB）とは意図的に値を分離している。
/// V8 の `CodeRange` 仮想アドレス予約だけでアーキテクチャによっては数百 MiB に達し、256 MiB のような小さい値には設定できない
/// （実測の最大値は x86_64 で約 762 MiB。その約 2.7 倍の安全マージン）。「厳密なヒープ外メモリの上限」ではなく、際限のない確保・
/// プロセス全体の膨張を食い止める最終防衛線で、通常の攻撃的なスクリプトはこの上限の手前で親側の RSS 監視（[`MAX_CHILD_RSS_BYTES`]）に捕まる。
///
/// **これは「引き上げたい」上限であり、実際に設定する値ではない**。Linux の子は親の `RLIMIT_DATA` を継承し、親の hard limit が本値より
/// 小さい環境（コンテナ・systemd の `LimitDATA=` 等）では、非特権プロセスは hard limit を引き上げられない（`CAP_SYS_RESOURCE` が必要）。
/// そのため実際の値は [`compute_rlimit_data_target`] が「既存の hard limit と本値の小さいほう」として計算し（既存が無制限なら本値）、
/// 既存の hard limit を下げる方向にしか変更しない（非特権プロセスでも常に成功する）。
#[cfg(target_os = "linux")]
const LINUX_RLIMIT_DATA_CEILING_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// [`enforce_via_rlimit_data`] が実際に `RLIMIT_DATA` の soft/hard 両方に設定する値を、既存の hard limit（`getrlimit` で取得した
/// [`rustix::process::Rlimit::maximum`]）から計算する（`setrlimit` を呼ばずに単体テストできる純粋関数）。
///
/// - 既存の hard limit が無制限（`None`）なら [`LINUX_RLIMIT_DATA_CEILING_BYTES`] をそのまま使う
/// - [`LINUX_RLIMIT_DATA_CEILING_BYTES`] 以上なら、そこまで**下げる**（際限のない膨張を防ぐ設計に合わせるため）
/// - それより小さいなら既存の hard limit をそのまま使う（引き上げない。非特権プロセスでも `setrlimit` が成功することを最優先する）
///
/// **既存の hard limit が V8 の `CodeRange` 予約（実測で x86_64 約 762 MiB）すら満たせないほど小さい環境**: そのまま設定すると V8 初期化が
/// `RLIMIT_DATA` 到達でクラッシュし、子は `Hello` を送らずに終了する。これは意図的な挙動（fail-closed。実装済みを装わない。REPAIR-3）で、
/// 環境自体が V8 に必要なメモリを許さない場合の動作は保証できない。親（`super::process_engine::spawn_worker`）はこれをハンドシェイク失敗として
/// 検出して `JsEngineError::EngineUnavailable` に変換する（`ResourceLimitExceeded` を検出したと偽らない）。
#[cfg(target_os = "linux")]
fn compute_rlimit_data_target(existing_hard_limit: Option<u64>) -> u64 {
    match existing_hard_limit {
        Some(hard) => hard.min(LINUX_RLIMIT_DATA_CEILING_BYTES),
        None => LINUX_RLIMIT_DATA_CEILING_BYTES,
    }
}

/// Linux カーネルが受け付ける `oom_score_adj` の最大値（`JS-1`・
/// `TASK-29`）。子はこのプロセスの中で untrusted な JS を
/// 評価するため、システム全体がメモリ逼迫した際、OOM killer が親
/// （ホスト）より先にこの子を殺す対象として選ぶよう、最大値まで
/// 引き上げる。
///
/// **これは「際限のない確保への上限」ではなく「複数プロセスのうち
/// どれを殺すかの優先度ヒント」である**（実装済みを装わない。
/// REPAIR-3）。実際の上限は引き続き [`LINUX_RLIMIT_DATA_CEILING_BYTES`]
/// （`RLIMIT_DATA`）・[`MAX_ARRAY_BUFFER_ALLOCATION_BYTES`]（`ArrayBuffer`
/// アロケータ）・[`MAX_CHILD_RSS_BYTES`]（親側の RSS 監視）が担う。
/// `oom_score_adj` の引き上げは非特権プロセスでも常に許される操作
/// （`CAP_SYS_RESOURCE` が必要なのは引き下げのみ）であるため、
/// [`prefer_child_as_oom_victim`] は失敗要因が procfs 側の環境要因に
/// 限られる。
#[cfg(target_os = "linux")]
const LINUX_OOM_SCORE_ADJ_VALUE: i32 = 1000;

/// 指定した `path`（子プロセス自身の `/proc/self/oom_score_adj` を想定）
/// へ `value` を書き込む（[`prefer_child_as_oom_victim`] の I/O 部分を
/// 純粋に近い形へ切り出し、単体テストで一時ファイルに対して検証できる
/// ようにする）。
///
/// `create` は付けない（procfs に実在しないファイルを新規作成しては
/// ならないため。単体テストは事前に空ファイルを用意してから呼ぶ）。
/// 書き込みに失敗しても、別のパス（旧 `/proc/self/oom_adj`）や別の値への
/// 再試行は行わない（受入基準「フォールバックしない」。既知の制限として
/// 呼び出し元が警告を出して続行する。理由は
/// [`prefer_child_as_oom_victim`] のドキュメントコメント参照）。
#[cfg(target_os = "linux")]
fn write_oom_score_adj(path: &Path, value: i32) -> Result<(), String> {
    use std::fs::OpenOptions;
    use std::io::Write;

    let mut file = OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|err| format!("failed to open {path:?} to set oom_score_adj to {value}: {err}"))?;
    file.write_all(value.to_string().as_bytes())
        .map_err(|err| format!("failed to write oom_score_adj={value} to {path:?}: {err}"))
}

/// 子プロセス自身を OOM killer の優先対象にする（起動直後・V8 初期化前に
/// `super::worker::worker_main` から呼ぶ契約。`JS-1`・`TASK-29`）。
/// `/proc/self/oom_score_adj` へ
/// [`LINUX_OOM_SCORE_ADJ_VALUE`]（1000）を書き込む。
///
/// 失敗した場合は `Err` を返すのみで、[`enforce_child_memory_limit`]
/// とは異なり fail-closed にはしない（呼び出し元が警告を出して評価の
/// 準備を続行する）。**理由**: `oom_score_adj` の引き上げは非特権でも
/// 常に許されるため、現実的な失敗要因は procfs が未マウント・読み取り
/// 専用などの環境要因に限られる。これは「際限のない確保を防ぐ」上限
/// ではなく「逼迫時にどちらを殺すか」のヒントに過ぎず、失敗しても
/// `RLIMIT_DATA`・`ArrayBuffer` アロケータ・親の RSS 監視という他の防御は
/// 一切影響を受けない。fail-closed にすると、procfs が使えない特殊な
/// サンドボックス環境で子プロセスが常に起動できなくなるだけで、
/// セキュリティ上の得は無い（`enforce_child_memory_limit` の macOS 分岐
/// と同じ判断。モジュール冒頭のドキュメントコメント参照）。
#[cfg(target_os = "linux")]
pub(crate) fn prefer_child_as_oom_victim() -> Result<(), String> {
    write_oom_score_adj(
        Path::new("/proc/self/oom_score_adj"),
        LINUX_OOM_SCORE_ADJ_VALUE,
    )
}

/// Windows の Job Object `ProcessMemoryLimit`（コミットメモリ上限。バイト）。working set の trim ではなく、コミットチャージの上限を課す
/// `JOB_OBJECT_LIMIT_PROCESS_MEMORY` を使う。
///
/// **[`MAX_CHILD_RSS_BYTES`]（親側の監視しきい値。320 MiB）とは意図的に別の値にし、64 MiB の余裕を載せている**（合計 384 MiB）。
/// この制限は上限を超えてもプロセスを終了させず、その先の確保（`VirtualAlloc`/`HeapAlloc` 相当）を失敗させるだけで、V8 の既定の
/// `ArrayBuffer::Allocator` は GC を挟んで再試行したうえで catchable な `RangeError: Array buffer allocation failed` を投げる。
/// 本値を 320 MiB に揃えると、確保失敗時のコミット量（親側が見る `PrivateUsage`）が 320 MiB 以下にとどまって `>` 判定を満たさず、
/// `ResourceLimitExceeded` に分類されないまま Context が生き残る（際限のない確保を許す回帰）。64 MiB の余裕（テストが使う 1 チャンク
/// 10 MiB より大きい）があれば、OS が確保を拒み始めた後もコミット量は [`MAX_CHILD_RSS_BYTES`] を確実に上回り、親側の監視
/// （応答直後の同期確認・継続監視のいずれか）が検出できる。
///
/// 親側の監視も Windows では `GetProcessMemoryInfo` の `PrivateUsage`（コミット量。[`read_rss_windows`]）を見るため、子側の OS 強制と
/// 同じ指標になる。ただし天井に達しても確保が失敗するだけで、プロセスの終了・`ResourceLimitExceeded` への分類・子の作り直しは
/// 親側の監視が担う（実装済みを装わない。REPAIR-3）。OS が確保を拒否する経路は、テスト専用に下げた上限
/// （[`clamp_test_windows_process_memory_limit_bytes`]）を使う結合テスト（`tests/v8_worker.rs` の
/// `js_1_windows_job_object_process_memory_limit_rejects_commit_beyond_lowered_limit`）で検証している。本番値 384 MiB そのものへの到達は未検証。
#[cfg(target_os = "windows")]
const WINDOWS_PROCESS_MEMORY_LIMIT_BYTES: usize = (MAX_CHILD_RSS_BYTES + 64 * 1024 * 1024) as usize;

/// テスト専用に下げられる Job Object 上限の下限（バイト。32 MiB）。
///
/// 安全上の不変条件ではなく、`0` のような無意味な値が
/// `SetInformationJobObject` へ渡らないようにするための「動作可能な
/// 最小値」（`v8_engine::MIN_TEST_HEAP_LIMIT_BYTES` と同じ位置づけ）。
#[cfg(target_os = "windows")]
const MIN_TEST_WINDOWS_PROCESS_MEMORY_LIMIT_BYTES: usize = 32 * 1024 * 1024;

/// テスト専用の Job Object 上限の要求値を、`[下限, 本番値]` へクランプする
/// （`JS-1`・`TASK-29`）。
///
/// **下げることしかできない**: 本番値
/// （[`WINDOWS_PROCESS_MEMORY_LIMIT_BYTES`]。384 MiB）を超える要求は本番値へ
/// 丸められる。親（`super::process_engine::spawn_worker`）と子
/// （`super::worker::worker_main`）の両方が独立に呼ぶ多層防御であり、
/// テスト用の上書きで安全機構を緩められる経路を作らない。
#[cfg(target_os = "windows")]
pub(crate) fn clamp_test_windows_process_memory_limit_bytes(requested: usize) -> usize {
    requested.clamp(
        MIN_TEST_WINDOWS_PROCESS_MEMORY_LIMIT_BYTES,
        WINDOWS_PROCESS_MEMORY_LIMIT_BYTES,
    )
}

/// [`new_bounded_array_buffer_allocator`] が拒否するまでに確保できる `ArrayBuffer` backing store の合計バイト数。
///
/// [`HEAP_EXTERNAL_ALLOWANCE_BYTES`]（128 MiB）と同じ値にしている理由: この定数は「V8 の Isolate ヒープ上限（128 MiB）に加えて許容する
/// ヒープ外メモリの上乗せ分」で、`ArrayBuffer` の backing store はその主要な内訳の 1 つである。同じ予算を `ArrayBuffer` 専用の強制上限に
/// 使うことで、[`super::v8_engine::MAX_ISOLATE_HEAP_BYTES`]（128 MiB）＋本定数（128 MiB）＝256 MiB が [`MAX_CHILD_RSS_BYTES`]
/// （親側の RSS 監視しきい値。320 MiB）を 64 MiB 下回る。この 64 MiB は V8 自身のコード領域・snapshot・Rust ホストバイナリの通常の確保等
/// （この上限の対象外）に割り当てる余裕である。
#[cfg(feature = "js-v8")]
pub(crate) const MAX_ARRAY_BUFFER_ALLOCATION_BYTES: usize = HEAP_EXTERNAL_ALLOWANCE_BYTES as usize;

/// [`new_bounded_array_buffer_allocator`] が確保に使うアラインメント
/// （バイト）。`Float64Array`・SIMD 演算等が要求しうる最大アラインメント
/// を満たすため、一般的な malloc 実装が保証する 16 バイトに合わせる。
#[cfg(feature = "js-v8")]
const ARRAY_BUFFER_ALLOCATION_ALIGN: usize = 16;

/// wasm の 1 ページのバイト数（V8 の仕様で固定。64 KiB）。
#[cfg(feature = "js-v8")]
const WASM_MEMORY_PAGE_BYTES: u64 = 64 * 1024;

/// wasm の単一メモリインスタンスに許す最大ページ数（`--wasm-max-mem-pages=<N>`。[`configure_wasm_max_mem_pages_flag`] 参照）。
/// [`HEAP_EXTERNAL_ALLOWANCE_BYTES`]（128 MiB）と同じ予算を割り当てる（`HEAP_EXTERNAL_ALLOWANCE_BYTES / WASM_MEMORY_PAGE_BYTES`＝2048 ページ）。
///
/// **多層防御としてのみ機能する**: WebAssembly は無効化している（`v8_engine::V8Engine::new_with_heap_limit` が Context 生成直後に
/// `WebAssembly` グローバルを上書きする）。この上書きは戻り値の確認・上書き後の読み出し直しの両方で成否を検証し、検証に失敗すれば
/// Isolate 生成自体を失敗させる（fail-closed。`v8_engine::V8Engine::new_context_with_wasm_disabled` 参照）ため、通常運用で失敗が
/// 見逃されることはない。本フラグは、それでも無制限の wasm メモリ確保という抜け穴を残さないための保険である。
#[cfg(feature = "js-v8")]
const WASM_MAX_MEM_PAGES: u64 = HEAP_EXTERNAL_ALLOWANCE_BYTES / WASM_MEMORY_PAGE_BYTES;

/// [`WASM_MAX_MEM_PAGES`] を V8 のフラグとして設定する（V8 152.2.0 の
/// `v8/src/flags/flag-definitions.h` に定義された `wasm_max_mem_pages`
/// フラグに対応。コマンドライン形式は `--wasm-max-mem-pages=<N>`）。
///
/// **`v8::V8::initialize_platform` より前に呼ぶ契約**（フラグは V8 の
/// 初期化前にしか反映されない。`super::v8_engine::ensure_v8_initialized`
/// 参照）。
///
/// WebAssembly を無効化する主たる対策（`v8_engine::V8Engine::
/// new_with_heap_limit` の `WebAssembly` グローバル上書き）とは独立した
/// 多層防御である（[`WASM_MAX_MEM_PAGES`] のドキュメントコメント参照）。
/// V8 152.2.0 には WebAssembly のグローバル露出そのものを切り替える
/// 単一フラグ（`--no-expose-wasm` 等）が存在しない（実機で確認済み）
/// ため、単一メモリインスタンスへの上限という、対応前から存在した
/// 手段をそのまま残す。
#[cfg(feature = "js-v8")]
pub(crate) fn configure_wasm_max_mem_pages_flag() {
    v8::V8::set_flags_from_string(&format!("--wasm-max-mem-pages={WASM_MAX_MEM_PAGES}"));
}

/// [`enforce_child_memory_limit`] が成功した際に返すガード。
///
/// Windows では Win32 の Job Object はハンドルへの参照が無くなると
/// 閉じられ、`AssignProcessToJobObject` で設定した `ProcessMemoryLimit`
/// が維持される保証が無くなる。呼び出し元（`super::worker::worker_main`）
/// は、このガードを子プロセスの寿命いっぱい（`worker_main` 関数の
/// スコープの終わりまで）保持しなければならない。
///
/// Linux（`setrlimit`）・macOS（何もしない）では追加のハンドルを必要と
/// しないため、このガードは中身を持たないユニット型として振る舞う。
#[must_use = "drop するとメモリ上限が失われる場合がある（Windows）。プロセスの寿命いっぱい保持すること"]
pub(crate) struct ChildMemoryLimitGuard {
    #[cfg(target_os = "windows")]
    _job: windows_job::JobHandle,
}

/// 子プロセス自身に OS のメモリ上限を設定する（起動直後・V8 初期化前に
/// 呼ぶ契約。`super::worker::worker_main` 参照）。戻り値の
/// [`ChildMemoryLimitGuard`] は、呼び出し元が子プロセスの寿命いっぱい
/// 保持しなければならない（ドキュメントコメント参照）。
///
/// `windows_process_memory_limit_override` は Windows 専用のテスト用上書き
/// （`JS-1`。`None` なら本番値。`Some` は本番値以下へクランプ
/// される。他 OS では無視する）。
///
/// 失敗した場合は fail-closed（呼び出し元は評価を始めずに終了する）。
/// 親（`super::process_engine`）はハンドシェイク未達として検出し、
/// `EngineUnavailable` へ変換する。OS ごとの強制の強さはモジュール冒頭
/// の表を参照（macOS は常に成功を返し、実際の防御は行わない）。
pub(crate) fn enforce_child_memory_limit(
    windows_process_memory_limit_override: Option<usize>,
) -> Result<ChildMemoryLimitGuard, String> {
    #[cfg(target_os = "linux")]
    {
        // Windows の Job Object 上限の上書きは Linux では使わない。
        let _ = windows_process_memory_limit_override;
        enforce_via_rlimit_data()?;
        Ok(ChildMemoryLimitGuard {})
    }
    #[cfg(target_os = "windows")]
    {
        // テスト専用の上書きは下げる方向にだけ効く（呼び出し側でもクランプ済み
        // だが、ここでも再度クランプして本番値を超えられないようにする）。
        let limit_bytes = windows_process_memory_limit_override
            .map(clamp_test_windows_process_memory_limit_bytes)
            .unwrap_or(WINDOWS_PROCESS_MEMORY_LIMIT_BYTES);
        let job = windows_job::create_and_assign(limit_bytes)?;
        Ok(ChildMemoryLimitGuard { _job: job })
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        // macOS 等: OS 側の強制手段が無い（モジュール冒頭の表・実機検証
        // 参照）。ここで `RLIMIT_DATA` 等を試みても確実に失敗するだけで
        // あり、fail-closed にすると当該 OS で子プロセスが常に起動でき
        // なくなってしまうため、何もせず成功を返す。
        let _ = windows_process_memory_limit_override;
        Ok(ChildMemoryLimitGuard {})
    }
}

/// boa 専用の `RLIMIT_DATA` 上限（バイト。1 GiB）。boa には V8 の `CodeRange`
/// 予約が無いため、V8 用の 2 GiB（[`LINUX_RLIMIT_DATA_CEILING_BYTES`]）より
/// 厳しくできる。boa にはヒープ・合計バッファ量の上限 API が無く（`HostHooks`
/// の `max_buffer_size` は 1 回の確保の上限しか決められない）、128 MiB 未満の
/// `ArrayBuffer` を保持し続けた合計は、確保時に効くプロセス単位の上限でしか
/// 抑えられない。親側の RSS 監視（[`MAX_CHILD_RSS_BYTES`]・75 ms 間隔）が
/// 先に kill する想定で、本値は監視が間に合わない場合の最終防衛線である
/// （親の監視との重なりで正常系が確保失敗にならないよう、RSS しきい値の
/// 3 倍強を確保している）。
#[cfg(all(feature = "js-boa", target_os = "linux"))]
const LINUX_BOA_RLIMIT_DATA_CEILING_BYTES: u64 = 1024 * 1024 * 1024;

/// boa 子プロセス専用の追加メモリ上限（`JS-1`・`TASK-32.2`）。
/// [`enforce_child_memory_limit`] の後に呼ぶ。
///
/// - Linux: `RLIMIT_DATA` を [`LINUX_BOA_RLIMIT_DATA_CEILING_BYTES`] まで下げる
///   （既存の上限より緩くはしない）。合計確保量に確保時点で効く
/// - Windows: Job Object のコミット上限（[`WINDOWS_PROCESS_MEMORY_LIMIT_BYTES`]）
///   が既に確保時点で合計に効くため何もしない
/// - macOS: boa 自体を無効にしている（`engine_trait::create_boa_engine`）ため
///   到達しない。何もしない
#[cfg(all(feature = "js-boa", not(target_os = "macos")))]
pub(crate) fn tighten_child_memory_limit_for_boa() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
        let existing = getrlimit(Resource::Data);
        // soft・hard それぞれ独立に「既存値と上限の小さい方」へ下げる。
        // soft が上限より既に厳しい場合に引き上げて防御を弱めない。
        // `None`（無制限）は上限値で置き換える。
        let tighten = |existing: Option<u64>| {
            existing.map_or(LINUX_BOA_RLIMIT_DATA_CEILING_BYTES, |v| {
                v.min(LINUX_BOA_RLIMIT_DATA_CEILING_BYTES)
            })
        };
        let current = tighten(existing.current);
        // soft は hard を超えられないため hard も同時に下げる側へ揃える。
        let maximum = tighten(existing.maximum).max(current);
        setrlimit(
            Resource::Data,
            Rlimit {
                current: Some(current),
                maximum: Some(maximum),
            },
        )
        .map_err(|err| format!("failed to tighten RLIMIT_DATA to {current} bytes for boa: {err}"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(())
    }
}

/// Linux: `RLIMIT_DATA` の soft/hard 両方を、既存の hard limit を超えない値（[`compute_rlimit_data_target`]）に設定する。
/// `rustix::process::getrlimit`・`setrlimit` は safe API のため `unsafe` を追加しない。既存の hard limit を取得せず固定値
/// [`LINUX_RLIMIT_DATA_CEILING_BYTES`] へ引き上げようとすると、親が既により厳しい hard limit を設定している環境で、非特権プロセスに
/// 許されない引き上げを試みて `setrlimit` が失敗し、子が評価を始めずに終了してしまう。
#[cfg(target_os = "linux")]
fn enforce_via_rlimit_data() -> Result<(), String> {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

    let existing = getrlimit(Resource::Data);
    let target = compute_rlimit_data_target(existing.maximum);
    let limit = Rlimit {
        current: Some(target),
        maximum: Some(target),
    };
    setrlimit(Resource::Data, limit).map_err(|err| {
        format!(
            "failed to set RLIMIT_DATA to {target} bytes (existing hard limit: \
             {:?}): {err}",
            existing.maximum
        )
    })
}

/// Windows: Job Object の作成・`ProcessMemoryLimit` の設定・自プロセスの割り当てを Win32 API を直接呼んで行う。
///
/// `win32job =2.0.3` の安全な公開 API では `JOB_OBJECT_LIMIT_PROCESS_MEMORY`/`ProcessMemoryLimit` を設定できない
/// （`ExtendedLimitInfo` が内部に持つ `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` が `pub(crate)` のため）。そのため
/// `windows-sys` で Win32 API を直接呼ぶ（依存・unsafe の追加はこの用途に限定）。`unsafe` はいずれも最小の
/// ブロックにし、`// SAFETY:` を付す。
#[cfg(target_os = "windows")]
mod windows_job {
    use std::ptr;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
        JOBOBJECT_BASIC_LIMIT_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    /// Job Object のハンドルを保持し、`Drop` で `CloseHandle` する
    /// （[`super::ChildMemoryLimitGuard`] がこれを子プロセスの寿命
    /// いっぱい保持する）。
    pub(super) struct JobHandle(HANDLE);

    impl Drop for JobHandle {
        fn drop(&mut self) {
            // SAFETY: `self.0` は `CreateJobObjectW` が返した有効な
            // HANDLE であり、`JobHandle` はこの型を通じてのみ生成される
            // （`create_and_assign` 参照）ため、二重に close されることは
            // ない。プロセス終了時に一度だけ呼ばれる。
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    /// 匿名の Job Object を作成し、`ProcessMemoryLimit`（コミットメモリ
    /// 上限）を `limit_bytes` に設定したうえで、現在のプロセスをその
    /// Job へ割り当てる。
    ///
    /// コミットチャージの上限を課す `JOB_OBJECT_LIMIT_PROCESS_MEMORY` を使う（working set の trim ではない。モジュール冒頭の
    /// 「OS ごとの強制の強さ」参照）。
    pub(super) fn create_and_assign(limit_bytes: usize) -> Result<JobHandle, String> {
        // SAFETY: 第 1 引数（セキュリティ属性）・第 2 引数（名前）に
        // null を渡し、名前無しの匿名 Job を作る（本プロセス専用であり
        // 他プロセスから `OpenJobObject` で参照される想定が無いため）。
        // 戻り値の HANDLE は失敗時に null になり、直後に検査する。
        let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if handle.is_null() {
            return Err(format!(
                "CreateJobObjectW failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        // 生成直後に `JobHandle` へ包む: これ以降の早期 return（`?`）でも
        // `Drop` が `CloseHandle` を呼び、ハンドルをリークしない。
        let job = JobHandle(handle);

        // `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`（と
        // `JOBOBJECT_BASIC_LIMIT_INFORMATION`）は `Default` を実装して
        // いる（数値フィールドのみの POD 構造体）ため、`unsafe` な
        // ゼロ初期化は不要（承認された unsafe の範囲を Win32 呼び出しに
        // 限定する）。フィールド構文で必要な 2 箇所だけを埋め、残りは
        // `..Default::default()` に任せる（clippy
        // `field_reassign_with_default` 対応）。
        let info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
            BasicLimitInformation: JOBOBJECT_BASIC_LIMIT_INFORMATION {
                LimitFlags: JOB_OBJECT_LIMIT_PROCESS_MEMORY,
                ..Default::default()
            },
            ProcessMemoryLimit: limit_bytes,
            ..Default::default()
        };

        // SAFETY: `job.0` は直前で作成した有効な Job ハンドル。`info` は
        // 正しいサイズで初期化済みのローカル変数であり、この呼び出しの
        // 間だけ有効な参照として渡す（呼び出し後は使わない）。
        let ok = unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            return Err(format!(
                "SetInformationJobObject failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        // SAFETY: `GetCurrentProcess` は疑似ハンドル（`CloseHandle` 不要。
        // プロセスの生存期間中ずっと有効）を返す。`job.0` は有効な Job
        // ハンドル。
        let ok = unsafe { AssignProcessToJobObject(job.0, GetCurrentProcess()) };
        if ok == 0 {
            return Err(format!(
                "AssignProcessToJobObject failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        Ok(job)
    }
}

/// [`new_rust_allocator`](v8::new_rust_allocator) に渡す、`ArrayBuffer`
/// backing store の確保量をカウントする内部状態。
///
/// `Arc` で包んで [`new_bounded_array_buffer_allocator`] から
/// `Arc::into_raw` で渡し、V8 がこのアロケータ（延いては Isolate）を
/// 破棄する際に呼ぶ `drop` vtable 関数（[`bounded_array_buffer_drop`]）
/// で `Arc::from_raw` により復元して解放する。`Send + Sync` は
/// `AtomicUsize` と `usize` のみで構成されるため自動的に満たされ、
/// `new_rust_allocator` が要求する `T: Sized + Send + Sync + 'static`
/// 境界を満たす。
#[cfg(feature = "js-v8")]
struct BoundedArrayBufferAllocatorState {
    /// 現在確保済みの合計バイト数。
    allocated_bytes: AtomicUsize,
    /// 確保を拒否し始める上限（バイト）。
    limit_bytes: usize,
}

/// `counter` に `additional` バイトを加算しても `limit` を超えない場合に
/// 限り、実際に加算する（`compare_exchange_weak` によるリトライで、
/// 複数スレッドからの同時呼び出しでも競合を起こさない。`RustAllocatorVtable`
/// のドキュメントコメントが「アロケータはスレッドセーフでなければ
/// ならない」と要求しているため）。加算後の合計が `usize` で表現できない
/// 場合（オーバーフロー）も拒否する。
#[cfg(feature = "js-v8")]
fn try_reserve(counter: &AtomicUsize, additional: usize, limit: usize) -> bool {
    let mut current = counter.load(Ordering::Relaxed);
    loop {
        let Some(new_total) = current.checked_add(additional) else {
            return false;
        };
        if new_total > limit {
            return false;
        }
        match counter.compare_exchange_weak(current, new_total, Ordering::AcqRel, Ordering::Relaxed)
        {
            Ok(_) => return true,
            Err(observed) => current = observed,
        }
    }
}

/// [`try_reserve`] で加算した分を減算する（`free` から呼ぶ）。
#[cfg(feature = "js-v8")]
fn release_reservation(counter: &AtomicUsize, amount: usize) {
    // `fetch_sub` は `amount` がカウンタの現在値を超えると（V8 の契約
    // 違反や本関数のバグにより）アンダーフローして wrap するが、
    // `try_update` と `saturating_sub` を使い、万一そのような呼び出しが
    // あっても 0 未満にはならず fail-closed（カウンタが 0 に留まり、以後の
    // 確保はより厳しく制限される側に倒れる）にする（V8 の契約はこれを
    // 防ぐはずだが、契約違反時にも安全側に倒す多層防御）。
    let _ = counter.try_update(Ordering::AcqRel, Ordering::Relaxed, |current| {
        Some(current.saturating_sub(amount))
    });
}

/// `len == 0` の確保要求に対して返す、非 null かつ整列済みのダミー
/// ポインタ（`std::alloc::alloc`／`alloc_zeroed` はサイズ 0 の `Layout`
/// を渡すと未定義動作になるため、実際の確保を行わずに済ませる）。
/// `NonNull::dangling` は確保を伴わない安全な操作であり、このポインタを
/// 通じて実際にメモリを読み書きすることは無い契約（`len == 0` の
/// backing store には触れる場所が無い）ため、`free` 側でも対応する
/// `len == 0` の分岐でこのポインタを `dealloc` しない。
#[cfg(feature = "js-v8")]
fn zero_length_allocation() -> *mut c_void {
    NonNull::<u8>::dangling().as_ptr() as *mut c_void
}

/// `len` バイトを [`ARRAY_BUFFER_ALLOCATION_ALIGN`] 揃えで確保する
/// （`zeroed` が `true` なら `alloc_zeroed`、そうでなければ `alloc`）。
/// 上限超過・`Layout` 生成失敗（`len` が大きすぎて整列後のサイズが
/// `isize::MAX` を超える等）・OS 側の確保失敗のいずれでも `null` を
/// 返す（V8 はこれを `RangeError: Array buffer allocation failed` に
/// 変換する。呼び出し元の 2 つの vtable 関数から共有するロジックを
/// ここへ集約する）。
#[cfg(feature = "js-v8")]
fn bounded_alloc(
    state: &BoundedArrayBufferAllocatorState,
    len: usize,
    zeroed: bool,
) -> *mut c_void {
    if len == 0 {
        return zero_length_allocation();
    }
    let Ok(layout) = Layout::from_size_align(len, ARRAY_BUFFER_ALLOCATION_ALIGN) else {
        return std::ptr::null_mut();
    };
    if !try_reserve(&state.allocated_bytes, len, state.limit_bytes) {
        return std::ptr::null_mut();
    }
    // SAFETY: `layout` has a non-zero size (`len != 0`, checked above) and
    // `ARRAY_BUFFER_ALLOCATION_ALIGN` is a compile-time constant power of
    // two, so `layout` is a valid `Layout` for `alloc`/`alloc_zeroed`. The
    // returned pointer (if non-null) is freed exactly once, by
    // `bounded_array_buffer_free` reconstructing the identical `Layout`
    // from the same `len` (see that function's SAFETY comment).
    let ptr = unsafe {
        if zeroed {
            alloc_zeroed(layout)
        } else {
            alloc(layout)
        }
    };
    if ptr.is_null() {
        // OS 側の確保自体が失敗した。カウンタへ加算した分を戻す。
        release_reservation(&state.allocated_bytes, len);
    }
    ptr as *mut c_void
}

/// [`v8::RustAllocatorVtable::allocate`] の実体: ゼロ初期化した
/// `len` バイトを確保する。
///
/// # SAFETY
/// V8 は `handle` として、[`new_bounded_array_buffer_allocator`] が
/// `v8::new_rust_allocator` に渡した生ポインタ（`Arc::into_raw` の
/// 戻り値）を指す参照を渡す。そのポインタは、対応する `Allocator` が
/// 破棄されて [`bounded_array_buffer_drop`] が呼ばれるまで有効であり、
/// V8 はその期間中いつでも本関数を呼びうる（`allocate`/
/// `allocate_uninitialized`/`free` の呼び出し順序に制約は無い）ため、
/// `&BoundedArrayBufferAllocatorState` として参照する操作は常に安全。
/// パニックしうる処理は含まない（`extern "C"` 境界を越えて巻き戻ると
/// 未定義動作になるため）。
#[cfg(feature = "js-v8")]
unsafe extern "C" fn bounded_array_buffer_allocate(
    handle: &BoundedArrayBufferAllocatorState,
    len: usize,
) -> *mut c_void {
    bounded_alloc(handle, len, true)
}

/// [`v8::RustAllocatorVtable::allocate_uninitialized`] の実体:
/// ゼロ初期化しない `len` バイトを確保する。
///
/// # SAFETY
/// [`bounded_array_buffer_allocate`] の SAFETY コメントと同じ。
#[cfg(feature = "js-v8")]
unsafe extern "C" fn bounded_array_buffer_allocate_uninitialized(
    handle: &BoundedArrayBufferAllocatorState,
    len: usize,
) -> *mut c_void {
    bounded_alloc(handle, len, false)
}

/// [`v8::RustAllocatorVtable::free`] の実体: `bounded_array_buffer_allocate`／
/// `bounded_array_buffer_allocate_uninitialized` が返したポインタを解放し、
/// カウンタから `len` を減算する。
///
/// # SAFETY
/// V8 の `Allocator` 契約により、`data`・`len` は同じアロケータの
/// `Allocate`／`AllocateUninitialized` が過去に返した・受け取ったポインタ
/// と長さの組が、変更されずにそのまま渡される（`BackingStore` が
/// 内部で保持する）。したがって `Layout::from_size_align(len,
/// ARRAY_BUFFER_ALLOCATION_ALIGN)` は確保時と同一の `Layout` を再現し、
/// `dealloc` は確保時と対になる呼び出しになる。`len == 0` の場合は
/// `bounded_array_buffer_allocate{,_uninitialized}` が実際には確保して
/// いない（[`zero_length_allocation`] 参照）ため、対応してここでも
/// `dealloc` を呼ばない。`handle` の有効性は
/// [`bounded_array_buffer_allocate`] の SAFETY コメントと同じ。
#[cfg(feature = "js-v8")]
unsafe extern "C" fn bounded_array_buffer_free(
    handle: &BoundedArrayBufferAllocatorState,
    data: *mut c_void,
    len: usize,
) {
    if len == 0 {
        return;
    }
    let Ok(layout) = Layout::from_size_align(len, ARRAY_BUFFER_ALLOCATION_ALIGN) else {
        // 確保時に同じ計算が成功しているはずであり、原理的に到達しない
        // （`bounded_alloc` は `Layout` 生成に失敗したら確保自体を行わない
        // ため、その場合は `free` が呼ばれることも無い）。パニックせず、
        // 何もせずに返す（`extern "C"` 境界内でパニックしないため）。
        return;
    };
    // SAFETY: 上記のとおり、`data` は同じ `len` で行われた確保の戻り値
    // そのものであり、`layout` はその確保時と同一である。
    unsafe { dealloc(data as *mut u8, layout) };
    release_reservation(&handle.allocated_bytes, len);
}

/// [`v8::RustAllocatorVtable::drop`] の実体: `handle` の所有権を取り戻して
/// 解放する。
///
/// # SAFETY
/// `handle` は [`new_bounded_array_buffer_allocator`] が `Arc::into_raw`
/// で生成した生ポインタであり、V8 はこの `drop` をちょうど 1 回、
/// `Allocator`（延いてはこの `handle`）を破棄するときにだけ呼ぶ
/// （`v8::new_rust_allocator` の契約）。`Arc::from_raw` は「`into_raw` で
/// 得たポインタを、対応する 1 回だけ `from_raw` に渡す」契約を満たす
/// ことが呼び出し元の責務であり、本関数がその唯一の呼び出し箇所である
/// ため、二重解放・use-after-free は起こらない。
#[cfg(feature = "js-v8")]
unsafe extern "C" fn bounded_array_buffer_drop(handle: *const BoundedArrayBufferAllocatorState) {
    // SAFETY: 上記のとおり。
    let state = unsafe { Arc::from_raw(handle) };
    drop(state);
}

/// [`bounded_array_buffer_allocate`]・[`bounded_array_buffer_allocate_uninitialized`]・
/// [`bounded_array_buffer_free`]・[`bounded_array_buffer_drop`] をまとめた
/// vtable。`'static` な単一のインスタンスを全 Isolate で共有する
/// （`handle` 側だけが Isolate ごとに異なる）。
#[cfg(feature = "js-v8")]
static BOUNDED_ARRAY_BUFFER_ALLOCATOR_VTABLE: v8::RustAllocatorVtable<
    BoundedArrayBufferAllocatorState,
> = v8::RustAllocatorVtable {
    allocate: bounded_array_buffer_allocate,
    allocate_uninitialized: bounded_array_buffer_allocate_uninitialized,
    free: bounded_array_buffer_free,
    drop: bounded_array_buffer_drop,
};

/// `ArrayBuffer` backing store の確保量を [`MAX_ARRAY_BUFFER_ALLOCATION_BYTES`] までに制限する `v8::Allocator` を新規生成する
/// （`v8::CreateParams::array_buffer_allocator` へ渡す契約。呼び出し元: `super::v8_engine::V8Engine::new_with_heap_limit`）。
/// 承認された `unsafe` は `v8::new_rust_allocator` の呼び出し 1 か所と、4 つの vtable 関数の内部（`std::alloc` の
/// `alloc`/`alloc_zeroed`/`dealloc`・`Arc::from_raw` による handle の復元）に限定される。
///
/// # 既知の抜け穴（実装済みを装わない。REPAIR-3。実機で確認済み）
///
/// **resizable `ArrayBuffer`（`new ArrayBuffer(len, { maxByteLength })`）と growable `SharedArrayBuffer` は、この上限の対象にならない**。
/// `maxByteLength` を指定した時点で、V8 は本アロケータの `Allocate`／`AllocateUninitialized`／`Free` を経由しない別の確保方式
/// （`maxByteLength` 分の仮想アドレス空間を先行予約する `kReservation` 相当）を使う。`v8` crate 152.2.0 の `RustAllocatorVtable` には
/// その方式が経由する `Reallocate` のフックが無く、検出も拒否もできない（190 MiB の resizable `ArrayBuffer`・growable `SharedArrayBuffer` が
/// [`MAX_ARRAY_BUFFER_ALLOCATION_BYTES`] を超えて成功することを実測した）。resizable ではない通常の `ArrayBuffer`／`SharedArrayBuffer` と
/// `ArrayBuffer.prototype.transfer` は上限が効く（`tests/v8_worker.rs` の回帰テスト参照）。
///
/// V8 152.2.0 にはこれらを無効化するフラグが無く、**macOS ではこの経路からのメモリ膨張は親側の RSS 監視（[`MAX_CHILD_RSS_BYTES`]）だけが
/// 検出する**（Linux・Windows は OS 側の `RLIMIT_DATA`・`ProcessMemoryLimit` が別途効く）。**再評価の条件**: `v8` crate の
/// `RustAllocatorVtable` に `Reallocate` 相当のフックが加わるか、予約型確保を制御する手段・フラグが入った場合。
#[cfg(feature = "js-v8")]
pub(crate) fn new_bounded_array_buffer_allocator() -> v8::UniqueRef<v8::Allocator> {
    let state = Arc::new(BoundedArrayBufferAllocatorState {
        allocated_bytes: AtomicUsize::new(0),
        limit_bytes: MAX_ARRAY_BUFFER_ALLOCATION_BYTES,
    });
    // SAFETY: `Arc::into_raw(state)` produces a pointer that stays valid
    // (the `Arc`'s heap allocation is not freed) until exactly one
    // matching `Arc::from_raw` call reclaims it. That call is
    // `bounded_array_buffer_drop`, which V8 guarantees to call exactly
    // once when the returned `Allocator` is destroyed (see its own SAFETY
    // comment). `BOUNDED_ARRAY_BUFFER_ALLOCATOR_VTABLE` is `'static` and
    // its four functions match the handle type
    // (`BoundedArrayBufferAllocatorState`) exactly, satisfying
    // `new_rust_allocator`'s documented contract ("the caller must ensure
    // that `handle` is valid and matches what `vtable` expects").
    unsafe { v8::new_rust_allocator(Arc::into_raw(state), &BOUNDED_ARRAY_BUFFER_ALLOCATOR_VTABLE) }
}

/// [`read_child_rss_bytes`] が受け取る、子プロセスを指し示す値。
///
/// Windows だけ Linux/macOS と異なり pid ではなく `HANDLE` を使う（ハンドルは std の `Child` から `AsRawHandle` で得る）。
/// `GetProcessMemoryInfo` は pid ではなくハンドルを要求する Win32 API であり、`OpenProcess` で pid からハンドルを作り直す
/// （追加の unsafe 呼び出しが要る）よりも、呼び出し元が既に持っている `std::process::Child` のハンドルをそのまま使うほうが
/// 単純で、承認された unsafe の範囲にも収まる。
#[cfg(target_os = "windows")]
pub(crate) type ChildMemoryProbe = windows_sys::Win32::Foundation::HANDLE;
#[cfg(not(target_os = "windows"))]
pub(crate) type ChildMemoryProbe = u32;

/// 子プロセスのメモリ使用量（バイト）を取得する（親側の監視。`super::process_engine::send_evaluate_and_await` から評価の応答待ちの
/// あいだ定期的に呼ばれる）。Linux は RSS（`/proc/<pid>/status` の `VmRSS`）、macOS は RSS（`ps` の `rss`）、
/// **Windows はコミット量（`GetProcessMemoryInfo` の `PrivateUsage`）**を見る（working set では OS 側のコミット上限を捉えられないため）。
///
/// 取得に失敗した場合は `None` を返す（単発の判断としては fail-open。取得失敗のたびに子を kill すると、`/proc` や `ps`・
/// `GetProcessMemoryInfo` が一時的に応答しないだけで正常な評価まで打ち切ってしまうため）。ただし呼び出し元
/// （`super::process_engine::MemoryMonitor`）が連続失敗を数え、[`super::process_engine::MAX_CONSECUTIVE_PROBE_FAILURES`] 回連続で
/// `None` が続けば fail-closed に切り替える（`ps` を起動できない場合に上限が事実上なくなるのを防ぐ。単発は fail-open、繰り返しは
/// fail-closed の 2 段構え）。
pub(crate) fn read_child_rss_bytes(probe: ChildMemoryProbe) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        read_rss_linux(probe)
    }
    #[cfg(target_os = "macos")]
    {
        read_rss_macos(probe)
    }
    #[cfg(target_os = "windows")]
    {
        read_rss_windows(probe)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = probe;
        None
    }
}

/// Linux: `/proc/<pid>/status` の `VmRSS` 行（キロバイト単位）を読む。
#[cfg(target_os = "linux")]
fn read_rss_linux(pid: u32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            // 例: "VmRSS:	   10384 kB"
            let kib: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kib.saturating_mul(1024));
        }
    }
    None
}

/// `ps` の起動から終了まで待つ上限時間。通常の `ps -o rss= -p <pid>` は数十ミリ秒で完了するが、期限を設けず `Child::wait`
/// （`output()` 相当）で待つと、システムが極端に高負荷で `ps` 自体がハングした場合に監視スレッドが無期限にブロックし、
/// [`super::process_engine::MemoryMonitor::stop_and_join`] の期限付き待ちだけでは detach された監視スレッドがいつまでも残る。
/// 500 ミリ秒は通常の `ps` 実行時間に対して十分な余裕を持たせつつ、ハング時の影響を短く抑える値である。
#[cfg(target_os = "macos")]
const PS_TIMEOUT: Duration = Duration::from_millis(500);

/// `ps` の絶対パス。`PATH` に `ps` が無い・別の実行ファイルが先に見つかる等の環境差に左右されないよう、macOS が標準で `ps` を置く場所を
/// 直接指定する。この経路に `ps` が存在しない環境（通常の macOS では起こらない）では `spawn()` 自体が失敗し、[`read_rss_macos`] は
/// `None` を返す（呼び出し元の [`super::process_engine::MemoryMonitor`] が連続失敗を数え、fail-closed に倒す）。
#[cfg(target_os = "macos")]
const PS_ABSOLUTE_PATH: &str = "/bin/ps";

/// macOS: `ps -o rss= -p <pid>` の出力（キロバイト単位）を読む。
///
/// **コストに関する既知の制限（`JS-6`・`PERF-7`・TASK-113）**:
/// 1 回ごとにプロセスを起動するため、Linux（`/proc` 読み取り）・Windows
/// （`GetProcessMemoryInfo`）より桁違いに重い。応答直後の同期確認
/// （`process_engine::apply_post_response_rss_check`）が評価ごとにこれを呼ぶので、
/// macOS のページ JS 実行の往復遅延の主因である疑いがある（帰属は
/// `tests/v8_worker.rs` の `[js-roundtrip-diag]` 行で計測する）。
/// 解消案は `proc_pidinfo(PROC_PIDTASKINFO)` による FFI 読み取りだが、`libc` の
/// 直接依存と `unsafe` の新規追加が要るため、オーナー承認待ちで未実装。
///
/// macOS には Linux の `/proc` に相当する軽量な読み取り経路が無いため、外部コマンド
/// を都度起動する（モジュール冒頭の表が説明するとおり、macOS では本関数
/// が唯一の防衛線であるため、コストより確実性を優先する）。`ps` は
/// [`PS_ABSOLUTE_PATH`]（絶対パス）で起動し、`PATH` の設定には依存しない。
///
/// `ps` の起動から終了までを [`PS_TIMEOUT`] の期限付きで待つ（期限なしの
/// `Command::output` は使わない。理由は [`PS_TIMEOUT`] のドキュメント
/// コメント参照）。期限を過ぎたら `ps` プロセスを `kill` してから `wait`
/// し、`None` を返す（fail-open。呼び出し元のドキュメントコメント参照）。
#[cfg(target_os = "macos")]
fn read_rss_macos(pid: u32) -> Option<u64> {
    let mut child = std::process::Command::new(PS_ABSOLUTE_PATH)
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;

    // 待ちは 1 ms から倍々に伸ばし 10 ms で頭打ちにする。固定 10 ms だと
    // 数 ms で終わる `ps` でも毎回 10 ms 近く余計に待つため（`JS-6`・`PERF-7`）。
    // `ps` の起動コスト自体はこれでは消えない。
    let deadline = Instant::now() + PS_TIMEOUT;
    let mut exit_status = None;
    let mut step = Duration::from_millis(1);
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_status = Some(status);
                break;
            }
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                std::thread::sleep(step.min(remaining));
                step = (step * 2).min(Duration::from_millis(10));
            }
            Err(_) => break,
        }
    }
    let Some(exit_status) = exit_status else {
        // 期限内に終わらなかった。`ps` を待たずに諦める（fail-open）が、
        // プロセスは残さない。
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    if !exit_status.success() {
        return None;
    }

    let mut stdout = child.stdout.take()?;
    let mut text = String::new();
    stdout.read_to_string(&mut text).ok()?;
    let kib: u64 = text.trim().parse().ok()?;
    Some(kib.saturating_mul(1024))
}

/// Windows: `GetProcessMemoryInfo`（`psapi.dll`）で `PrivateUsage`（コミット量。バイト単位）を読む。Win32 API を直接呼ぶため
/// プロセス起動コストが無く、子側の OS 強制（[`WINDOWS_PROCESS_MEMORY_LIMIT_BYTES`]。コミット量の上限）と同じ指標を見られる。
///
/// `probe` は `std::process::Child` から `std::os::windows::io::AsRawHandle::as_raw_handle` で得たハンドルを想定する。
/// 呼び出し元（`super::process_engine`）が `Child` の生存を保証する。
#[cfg(target_os = "windows")]
fn read_rss_windows(probe: ChildMemoryProbe) -> Option<u64> {
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };

    let mut counters = PROCESS_MEMORY_COUNTERS_EX {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };

    // SAFETY: `probe` は呼び出し元が保証する、生きている（または直前まで
    // 生きていた）子プロセスの有効なハンドル。`GetProcessMemoryInfo` は
    // 拡張版（`_EX`）フィールドを埋めるために `cb` に拡張構造体の
    // サイズを渡す契約であり（Win32 の標準的な作法）、`counters` は
    // その分の領域を持つローカル変数へのポインタとして、この呼び出しの
    // 間だけ有効な可変参照を渡す。
    let ok = unsafe {
        GetProcessMemoryInfo(
            probe,
            (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
            counters.cb,
        )
    };
    if ok == 0 {
        return None;
    }
    Some(counters.PrivateUsage as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// TASK-32.2: RSS しきい値は V8・boa のどちらのビルドでも
    /// 同じ 320 MiB であること（boa は V8 と同じ基準でそろえる）。
    #[test]
    fn js_1_child_rss_threshold_is_320_mib_for_every_bundled_engine() {
        assert_eq!(MAX_CHILD_RSS_BYTES, 320 * 1024 * 1024);
    }

    /// RSS しきい値（320 MiB）・`ArrayBuffer` 確保の合計上限（128 MiB）が、ドキュメントコメントが説明する根拠どおりの具体値であること。
    /// ヒープ上限＋本上限が RSS しきい値を 64 MiB 下回ることも確認する（`MAX_ARRAY_BUFFER_ALLOCATION_BYTES`
    /// のドキュメントコメントが説明する予算配分）。
    #[cfg(feature = "js-v8")]
    #[test]
    fn js_1_memory_budget_constants_match_documented_values() {
        assert_eq!(MAX_CHILD_RSS_BYTES, 320 * 1024 * 1024);
        assert_eq!(MAX_ARRAY_BUFFER_ALLOCATION_BYTES, 128 * 1024 * 1024);
        assert_eq!(WASM_MAX_MEM_PAGES, 2048);
        let heap_plus_array_buffer =
            super::super::v8_engine::MAX_ISOLATE_HEAP_BYTES + MAX_ARRAY_BUFFER_ALLOCATION_BYTES;
        assert_eq!(
            heap_plus_array_buffer as u64,
            MAX_CHILD_RSS_BYTES - 64 * 1024 * 1024
        );
    }

    /// テスト専用の [`BoundedArrayBufferAllocatorState`] を作る（`Arc` へは
    /// 包まない。単体テストは vtable 関数を直接呼ぶだけであり、
    /// `v8::new_rust_allocator` を経由しないため `Arc::into_raw`／
    /// `Arc::from_raw` の対応関係を気にする必要が無い）。
    #[cfg(feature = "js-v8")]
    fn test_allocator_state(limit_bytes: usize) -> BoundedArrayBufferAllocatorState {
        BoundedArrayBufferAllocatorState {
            allocated_bytes: AtomicUsize::new(0),
            limit_bytes,
        }
    }

    /// 上限以下の確保は成功し、カウンタが確保量ぶん増え、`free` で確保量ぶん減ることを確認する。
    #[test]
    #[cfg(feature = "js-v8")]
    fn js_1_bounded_array_buffer_allocator_tracks_allocate_and_free() {
        let state = test_allocator_state(1024);

        // SAFETY: `state` は本テスト内でのみ参照され、`allocate`／`free`
        // の呼び出しは他のどのスレッドとも競合しない。`len`（64）は
        // `state.limit_bytes`（1024）を超えない。
        let ptr = unsafe { bounded_array_buffer_allocate(&state, 64) };
        assert!(!ptr.is_null(), "allocation within the limit must succeed");
        assert_eq!(state.allocated_bytes.load(Ordering::SeqCst), 64);

        // SAFETY: `ptr` は直前の `bounded_array_buffer_allocate(&state, 64)`
        // の戻り値そのものであり、`len` も同じ 64 を渡している。
        unsafe { bounded_array_buffer_free(&state, ptr, 64) };
        assert_eq!(
            state.allocated_bytes.load(Ordering::SeqCst),
            0,
            "free must return the reserved bytes to the counter"
        );
    }

    /// 上限をちょうど使い切る確保は成功し、さらに 1 バイトでも超える確保は拒否される（境界値）。
    /// 拒否された確保はカウンタを変化させないことも確認する。
    #[test]
    #[cfg(feature = "js-v8")]
    fn js_1_bounded_array_buffer_allocator_rejects_allocation_exceeding_the_limit() {
        let state = test_allocator_state(128);

        // SAFETY: 上記テストと同様、単一スレッドからの呼び出しであり
        // `len` は `state.limit_bytes` と一致する（境界値）。
        let ptr = unsafe { bounded_array_buffer_allocate_uninitialized(&state, 128) };
        assert!(
            !ptr.is_null(),
            "an allocation exactly at the limit must succeed"
        );
        assert_eq!(state.allocated_bytes.load(Ordering::SeqCst), 128);

        // SAFETY: 直前の確保の戻り値・長さと対応する解放。
        unsafe { bounded_array_buffer_free(&state, ptr, 128) };
        assert_eq!(state.allocated_bytes.load(Ordering::SeqCst), 0);

        // SAFETY: `len`（129）は解放されない（`null` が返るため）。
        let rejected = unsafe { bounded_array_buffer_allocate(&state, 129) };
        assert!(
            rejected.is_null(),
            "an allocation exceeding the limit by even 1 byte must be rejected"
        );
        assert_eq!(
            state.allocated_bytes.load(Ordering::SeqCst),
            0,
            "a rejected allocation must not change the counter"
        );
    }

    /// `len == 0` の確保はカウンタを変化させず、非 null のポインタを返す（`std::alloc` の
    /// サイズ 0 `Layout` を避ける分岐。`free` に `len == 0` で渡しても
    /// panic せず、カウンタも変化しないこと）。
    #[test]
    #[cfg(feature = "js-v8")]
    fn js_1_bounded_array_buffer_allocator_handles_zero_length_without_counting() {
        let state = test_allocator_state(0);

        // SAFETY: `len == 0` は実際の確保を行わない特別扱いであり、
        // `state.limit_bytes`（0）にも抵触しない。
        let ptr = unsafe { bounded_array_buffer_allocate(&state, 0) };
        assert!(
            !ptr.is_null(),
            "a zero-length allocation must return a non-null sentinel pointer"
        );
        assert_eq!(state.allocated_bytes.load(Ordering::SeqCst), 0);

        // SAFETY: `len == 0` で確保したポインタを、同じ `len == 0` で
        // 解放する。
        unsafe { bounded_array_buffer_free(&state, ptr, 0) };
        assert_eq!(state.allocated_bytes.load(Ordering::SeqCst), 0);
    }

    /// 上限に達した後でも、解放してから再度確保すれば成功する（カウンタが漏れなく戻ることの
    /// 確認。`tests/v8_worker.rs` の結合テストが確認する「GC を挟んだ
    /// 繰り返し確保」の土台となる単体レベルの保証）。
    #[test]
    #[cfg(feature = "js-v8")]
    fn js_1_bounded_array_buffer_allocator_can_reallocate_after_freeing() {
        let state = test_allocator_state(64);

        for _ in 0..5 {
            // SAFETY: 各イテレーションで直前の確保を解放してから次を
            // 行うため、常に高々 1 つの生存中の確保しか無い。
            let ptr = unsafe { bounded_array_buffer_allocate(&state, 64) };
            assert!(
                !ptr.is_null(),
                "re-allocation after freeing must succeed repeatedly, not just once"
            );
            assert_eq!(state.allocated_bytes.load(Ordering::SeqCst), 64);

            // SAFETY: 直前の確保の戻り値・長さと対応する解放。
            unsafe { bounded_array_buffer_free(&state, ptr, 64) };
            assert_eq!(state.allocated_bytes.load(Ordering::SeqCst), 0);
        }
    }

    /// Windows の `ProcessMemoryLimit` は `MAX_CHILD_RSS_BYTES`（320 MiB）
    /// と**同じ値にしてはならない**（`JOB_OBJECT_LIMIT_PROCESS_MEMORY` は
    /// 上限到達時にプロセスを終了させず確保を失敗させるだけのため、
    /// 同じ値だと親側の監視が `>` 判定を満たせず検出できない回帰が
    /// 起こる。[`WINDOWS_PROCESS_MEMORY_LIMIT_BYTES`] のドキュメント
    /// コメント参照）。64 MiB の余裕を載せた 384 MiB であることを固定
    /// する。
    #[cfg(target_os = "windows")]
    #[test]
    fn js_1_windows_process_memory_limit_has_margin_over_the_monitoring_threshold() {
        assert_eq!(WINDOWS_PROCESS_MEMORY_LIMIT_BYTES, 384 * 1024 * 1024);
        assert!(WINDOWS_PROCESS_MEMORY_LIMIT_BYTES as u64 > MAX_CHILD_RSS_BYTES);
    }

    /// テスト専用の Job Object 上限は本番値（384 MiB）を
    /// 超えられず、下限（32 MiB）を下回らず、範囲内はそのまま通ること。
    #[cfg(target_os = "windows")]
    #[test]
    fn js_1_clamp_test_windows_process_memory_limit_bytes_only_lowers() {
        assert_eq!(
            clamp_test_windows_process_memory_limit_bytes(usize::MAX),
            384 * 1024 * 1024
        );
        assert_eq!(
            clamp_test_windows_process_memory_limit_bytes(0),
            32 * 1024 * 1024
        );
        assert_eq!(
            clamp_test_windows_process_memory_limit_bytes(112 * 1024 * 1024),
            112 * 1024 * 1024
        );
    }

    /// Linux の `RLIMIT_DATA` 上限が実測に
    /// 基づく 2 GiB であること（本モジュールのドキュメントコメント
    /// 「OS ごとの強制の強さ」節の実測値の約 2.7 倍の安全マージン）。
    #[cfg(target_os = "linux")]
    #[test]
    fn js_1_linux_rlimit_data_ceiling_matches_the_documented_value() {
        assert_eq!(LINUX_RLIMIT_DATA_CEILING_BYTES, 2 * 1024 * 1024 * 1024);
    }

    /// `compute_rlimit_data_target` が、既存の hard limit の 3 パターン
    /// （無制限・上限より大きい・上限より小さい）それぞれで、期待どおりの
    /// 具体値を返し、既存の hard limit を超える値を返さないこと。
    #[cfg(target_os = "linux")]
    #[test]
    fn js_1_compute_rlimit_data_target_never_exceeds_the_existing_hard_limit() {
        // 既存の hard limit が無制限（`None`）: 本来の上限（2 GiB）を
        // そのまま使う。
        assert_eq!(
            compute_rlimit_data_target(None),
            LINUX_RLIMIT_DATA_CEILING_BYTES
        );

        // 既存の hard limit が本来の上限より大きい（例: 4 GiB）:
        // 本来の上限（2 GiB）まで下げる。既存の hard limit をそのまま
        // 使うと、本モジュールが前提とする「際限のない膨張だけは防ぐ」
        // という設計より緩い上限になってしまうため。
        let larger_hard_limit = 4 * 1024 * 1024 * 1024;
        assert_eq!(
            compute_rlimit_data_target(Some(larger_hard_limit)),
            LINUX_RLIMIT_DATA_CEILING_BYTES
        );

        // 既存の hard limit が本来の上限より小さい（例: 512 MiB。
        // コンテナ・systemd 等で既により厳しい制限がある環境を模す）:
        // 既存の hard limit をそのまま使う（引き上げない。非特権
        // プロセスでも `setrlimit` が確実に成功することを優先する）。
        let smaller_hard_limit = 512 * 1024 * 1024;
        assert_eq!(
            compute_rlimit_data_target(Some(smaller_hard_limit)),
            smaller_hard_limit
        );

        // 既存の hard limit がちょうど本来の上限と同じ場合: そのまま
        // 使う（境界値）。
        assert_eq!(
            compute_rlimit_data_target(Some(LINUX_RLIMIT_DATA_CEILING_BYTES)),
            LINUX_RLIMIT_DATA_CEILING_BYTES
        );
    }

    /// 現在のプロセス自身の RSS を取得できる
    /// こと（`read_child_rss_bytes` が実プラットフォームで実際に機能する
    /// ことの最小限の確認。子プロセスを起動する結合テストは
    /// `tests/v8_worker.rs` 側で行う）。
    ///
    /// Windows は `ChildMemoryProbe` が pid ではなく `HANDLE` であり、
    /// 本テストのために新たな `unsafe` 呼び出し（例:
    /// `GetCurrentProcess`）を追加することは承認された unsafe の範囲外
    /// になるため、本テストは Windows では実行しない。Windows での
    /// `read_rss_windows`（`GetProcessMemoryInfo`）の確認は、実際に
    /// 子プロセスを起動する `tests/v8_worker.rs` の結合テスト
    /// （既存の生産コード経路である `child_memory_probe` を通す）で行う。
    #[cfg(not(target_os = "windows"))]
    #[test]
    fn js_1_read_child_rss_bytes_reports_a_nonzero_value_for_the_current_process() {
        let pid = std::process::id();
        let rss = read_child_rss_bytes(pid);
        assert!(
            rss.is_some_and(|bytes| bytes > 0),
            "expected a nonzero RSS for the current process, got: {rss:?}"
        );
    }

    /// `ps` のハングで監視が詰まらないことの回帰テスト（可能な範囲で）: macOS の
    /// `ps` 呼び出しが、通常のケース（現在のプロセス自身。必ず存在する
    /// pid）で [`PS_TIMEOUT`]（500 ミリ秒）に対して十分な余裕を持って
    /// 完了すること。`ps` がハングする状況そのものは決定的に再現でき
    /// ないため、通常時に期限内で戻ることの確認に留める。
    #[cfg(target_os = "macos")]
    #[test]
    fn js_1_read_rss_macos_returns_well_within_the_timeout_for_a_live_process() {
        let pid = std::process::id();
        let started = Instant::now();
        let rss = read_rss_macos(pid);
        let elapsed = started.elapsed();
        assert!(
            rss.is_some_and(|bytes| bytes > 0),
            "expected a nonzero RSS for the current process, got: {rss:?}"
        );
        assert!(
            elapsed < PS_TIMEOUT,
            "expected `ps` to complete well within PS_TIMEOUT ({PS_TIMEOUT:?}) for a live \
             process, took: {elapsed:?}"
        );
    }

    /// `JS-1`・`TASK-29`: [`LINUX_OOM_SCORE_ADJ_VALUE`] が
    /// カーネルの `oom_score_adj` 最大値（1000）であること。
    #[cfg(target_os = "linux")]
    #[test]
    fn js_1_linux_oom_score_adj_value_is_the_kernel_maximum() {
        assert_eq!(LINUX_OOM_SCORE_ADJ_VALUE, 1000);
    }

    /// `JS-1`・`TASK-29`: [`write_oom_score_adj`] が既存の
    /// ファイルへ値をそのまま書き込むこと。実際の `/proc/self/oom_score_adj`
    /// には書き込まない（`cargo test` のランナー自身の設定を変えて
    /// しまうため）。`std::env::temp_dir()` 配下に pid とテスト名を含む
    /// 一意なパスで空ファイルを用意してから書き込む。
    #[cfg(target_os = "linux")]
    #[test]
    fn js_1_write_oom_score_adj_writes_the_value_to_the_given_path() {
        let path = std::env::temp_dir().join(format!(
            "fandhe-browser-js-oom-score-adj-test-{}-writes.tmp",
            std::process::id()
        ));
        std::fs::write(&path, "")
            .unwrap_or_else(|err| panic!("failed to create the test fixture file {path:?}: {err}"));

        let result = write_oom_score_adj(&path, 1000);

        // 成否に関わらず片付ける（best effort）。
        let read_back = std::fs::read_to_string(&path).ok();
        let _ = std::fs::remove_file(&path);

        assert!(result.is_ok(), "expected Ok, got: {result:?}");
        assert_eq!(
            read_back.as_deref(),
            Some("1000"),
            "expected the file to contain the written value"
        );
    }

    /// `JS-1`・`TASK-29`: 書き込み先の親ディレクトリが
    /// 存在しない場合は `Err` になり、メッセージにそのパスを含むこと。
    /// ファイルが新規作成されないこと（`create` を付けていないこと）も
    /// あわせて確認する。
    #[cfg(target_os = "linux")]
    #[test]
    fn js_1_write_oom_score_adj_reports_an_error_for_a_missing_path() {
        let path = std::env::temp_dir()
            .join(format!(
                "fandhe-browser-js-oom-score-adj-test-{}-missing-dir",
                std::process::id()
            ))
            .join("oom_score_adj");

        let result = write_oom_score_adj(&path, 1000);

        assert!(result.is_err(), "expected Err, got: {result:?}");
        let message = result.unwrap_err();
        assert!(
            message.contains(&format!("{path:?}")),
            "expected the error message to mention the path {path:?}, got: {message}"
        );
        assert!(
            !path.exists(),
            "write_oom_score_adj must not create a new file (no `create` option)"
        );
    }
}
