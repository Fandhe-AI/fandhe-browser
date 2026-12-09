# multi-instance-memory

fandhe-browser と Chromium ヘッドレスを N 個（既定 50）同時起動し、全プロセスの PSS を合算して
集約メモリを比較する計測ハーネス。TASK-81（Issue #319）、ビヘイビア `PERF-4`・`MEAS-6`、MS-6。
ID から SSOT（`docs/spec` の `04-behavior/`）を参照すること
（[spec-reference](../../.claude/rules/spec-reference.md)）。

**測定の実行と判定はオーナーが行う**（TASK-81 の担当は人間）。本ディレクトリはその準備（計測スクリプト）
までで、出力の `reduction_pct`・`reference_threshold_met` は参考値であり合否の確定ではない。

## 対象と判定基準

- 対象: fandhe-browser N 個 と Chromium ヘッドレス N 個の集約メモリ（`PERF-4`）
- 判定基準: 集約メモリが Chromium 比で **50% 以上削減**（`PERF-4`）
- 計測方法: `PERF-4`・`PERF-6` の計測方法に関する注記（2026-09-28）により、RSS の単純合算ではなく
  **PSS**（共有ページを按分する）で測る。JS 評価の子プロセス分離（`js-engine.md`、#503）でプロセスツリーに
  親子が並存しうるため。本スクリプトは `/proc/<pid>/smaps_rollup` の `Pss` を、起動した各インスタンスの
  プロセスツリー（子孫と同一プロセスグループ）全体で合算する。`rss_kib` は参考として併記する
- 2 条件（1 インスタンスの定義）:
  - `idle`: 起動し、CDP の `/json/version` の応答（fandhe・Chromium とも）を待ってから `--settle` 秒待ったアイドル状態
    （fandhe は JS 子プロセスが遅延起動のため未使用）。応答を待たないと、50 個の Chromium の起動途中（子プロセスが
    そろう前）を測り、値が起動の速さで大きく変わる
  - `loaded`: 全インスタンスで同一の**公開 URL**（`--url`。http(s) のみ）を読み込み、`--settle` 秒待った状態。
    両者とも CDP の `Page.navigate`（`navigate.mjs`）で遷移させる。Chromium は `about:blank` で起動し
    （idle・loaded で起動条件を揃える）、`--remote-debugging-port`（インスタンス i は 9400+i、127.0.0.1 限定）の
    page ターゲットへ `--page-target` モードで接続して遷移する。完了は `Page.navigate` 応答の `loaderId` と
    一致する `Page.lifecycleEvent`（`name=="load"`）で判定し、遅れて届く `about:blank` の load では解決しない。
    起動前に 9401..9400+N の使用中を拒否し（使用中は終了コード 2）、起動後は `/json/version` の応答元が
    今回起動したプロセスツリー所有の LISTEN ソケットであること（`/proc/<pid>/net/tcp` の inode と fd の照合）を
    確認する。fandhe 側の固定ポート 9333 も同じ所有確認を行う。
    `Page.navigate` が `result.errorText` を返した場合（DNS・TLS・接続失敗、fandhe では SSRF ガードによる拒否も）は
    `navigate.mjs` が非 0 で終了し、計測は失敗（終了コード 1）になる。エラーページの PSS を loaded として出さない
- **ページ JS（`--page-js <v8|boa>`、#957）**: fandhe-browser は既定でページ JS が無効
  （`[js] execute_page_scripts = false`）で、JS を含むページを `--url` に渡しても JS は動かず、JS 評価の子プロセス
  （同じバイナリを `FANDHE_BROWSER_JS_WORKER` マーカー付きで再実行するワーカー）も起動しない。`--page-js` を
  指定すると、インスタンスごとに `[js] engine = "<v8|boa>"` と `execute_page_scripts = true` だけの設定ファイルを
  作業ディレクトリに作り、`FANDHE_BROWSER_CONFIG` で渡す（host・netns・外向き経路の 3 経路とも同じ）。
  結果 JSON に `page_js_enabled`・`page_js_engine` を記録する。ページ JS を含む公開 URL を選ぶこと
  （JS が無いページではワーカーが起動せず、下記の確認で失敗する）
  - ワーカーは遅延起動でスクリプトの実行後に終了するため、`--settle` 後の `pss_kib` には映らない。
    子が生きている間のメモリは `peak_pss_kib` で見る（下記）
  - **loaded でワーカーの起動を確認する**: 各 fandhe インスタンスで (a) 標本化中に、リーダー以外のツリー内
    プロセスの `environ` に `FANDHE_BROWSER_JS_WORKER` キーを観測した（キーの有無のみ判定し値は読まない）、または
    (b) 区間内にリーダーが回収した子が増えた（`/proc/<pid>/stat` の `cminflt` の増加。子の種類は区別しないが、
    現在の fandhe の子プロセスはワーカーのみ）。どちらも確認できないインスタンスが 1 つでもあれば終了コード 1 にし、
    loaded の結果は出力しない。根拠は `results[].js_worker`（`confirmed_instances`・`observed_by_sampler`・
    `confirmed_by_reap_counter`）に残る。idle は遷移しないので子は起動せず、確認もしない（警告を出す）
  - `--page-js` のエンジンはバイナリに同梱されたものと一致させる（既定ビルドは V8 のみ。`boa` は
    `--no-default-features --features js-boa,plugin-registry` 等でビルドする）。不一致は起動失敗として、ログ末尾に出る

## 前提

- 数値引数（`-n`・`--settle`・`--poc1-*-kib`・`--dns` の各オクテット）は先頭ゼロなしの十進表記のみ受理する
  （`050`・`08` 等は bash 算術と `printf %d` で八進数扱いになるため使用エラー＝終了コード 2）。
  `--chromium-extra-args` に `--remote-debugging-*`・`--user-data-dir` は指定できない（検査した接続先とずれるため）

- 呼び出し側の環境変数 `FANDHE_BROWSER_CONFIG` は、設定されていれば空文字でも fandhe を測る前に終了コード 2 で
  拒否する（結果に記録されない設定が混ざるのを防ぐ。`--page-js` の有無にかかわらず `unset` してから実行する）
- **ピーク標本化**: 遷移の開始から `--settle` の終わりまで（idle は settle のみ）、全リーダーのプロセスツリーの
  PSS 合算を `--peak-interval-ms`（既定 50・範囲 10..1000）以上の間隔で標本化し、最大値を `peak_pss_kib` に
  記録する。間隔は**下限**で、実際の間隔は N が大きいほど長くなる（`peak_max_gap_ms` で確かめる）。標本化は
  間欠的なので、間隔より短命の子のピークは取りこぼしうる（2026-10-12 の単体確認では 10 ms 間隔で子の PSS 最大が
  約 17 MiB）。サンプラーは測定対象と同じマシンで CPU を使う。終了済みで回収待ちの子（ゾンビ）はメモリを持たない
  ので合算から外す。読めなかったプロセスのうち、消失・ゾンビ・終了処理中（`/proc/<pid>/stat` の flags の
  `PF_EXITING`）のものは合算から外して `peak_gone_reads` に数え、生存していて読めないものがあれば失敗（終了コード 1）にする
- **Linux 専用**（`/proc/<pid>/smaps_rollup`）。macOS・Windows では終了コード 2 で終わる
- bash・ps・awk・curl に加え、`loaded` 条件は node 22 以降（fandhe・Chromium 双方の遷移確認に使う）（npm 依存なし）
- fandhe-browser はリリースビルドを推奨（`cargo build --release -p fandhe-browser-cli`）。
  JS エンジン構成を変えた場合は構成を記録に残す
- Chromium/Chrome の実行ファイル（`--chromium-bin`）。sandbox が使えない環境（root 実行・コンテナ内・
  非特権 user namespace の制限）では `--chromium-extra-args "--no-sandbox"` が必要になる。指定した追加引数は
  結果 JSON の `chromium_extra_args`・`chromium_no_sandbox` に記録されるので、sandbox 無効で測った場合は
  レポートに明記する。共有ライブラリの不足は `ldd "$CHROMIUM_BIN" | grep 'not found'` で確認する
- 同一バイナリ・同一マシンで Chromium と同一セッションに測る（`MEAS-6` の前提は Linux 実機。
  リソース不足でスワップが起きると PSS 以外の指標に影響するため、空きメモリを事前に確認する）

### 実行前に確認する権限と環境

| 実行内容 | 必要な権限 |
| -------- | ---------- |
| idle・N=1 | 非特権で可 |
| idle・N>=2（fandhe 側は netns） | root、または非特権 user namespace。Ubuntu 23.10 以降は `kernel.apparmor_restrict_unprivileged_userns` 等で制限されうる。事前に `unshare -Urn true` で確認する |
| loaded（fandhe 側） | root 必須（veth・iptables・`ip_forward`） |

- `FANDHE_BIN` を渡した `self-test.sh` は netns の N=2 実行のため `unshare -Urn` を試す。失敗する環境では
  note を出して未検証扱いにする
- `sudo` では PATH が引き継がれず node が見つからない（`node (22+) is required`・終了コード 2）ことがある。
  `sudo env PATH="$(dirname "$(command -v node)"):$PATH" harness/multi-instance-memory/measure.sh ...` で渡す
- 作業ディレクトリは `${TMPDIR:-/tmp}/fandhe-mim.*`。Chromium の `TMPDIR` はその中（`t/<i>`）に向けるため、
  Chromium が作る `org.chromium.Chromium.*` も終了・失敗・中断時に作業ディレクトリごと削除される
  （作業ディレクトリ以外は削除しない）。`TMPDIR` が長いと Chromium の Unix ソケットのパス長上限（108 バイト）に
  近づくため、38 バイトを超える場合は警告を出す

## 起動失敗時の確認手順

対象プロセスが起動直後に終了した場合（sandbox 不可・共有ライブラリ不足など）、そのプロセスのログ末尾
（1 インスタンス 20 行・最大 3 インスタンス。残りは件数のみ。制御文字は除去）をエラー出力（stderr）に出す。

1. stderr の `--- last 20 lines of ... log ---` を読む。典型例: `No usable sandbox` は
   `--chromium-extra-args "--no-sandbox"` か user namespace の設定、`error while loading shared libraries` は
   不足ライブラリの導入
2. `-n 1 --conditions idle` で再現する
3. Chromium 単体で確認する: `"$CHROMIUM_BIN" --headless=new --no-sandbox --dump-dom about:blank`
4. 異常終了後の残留を確認する:
   `pgrep -af 'fandhe-browser|chrom'`・`ls -d "${TMPDIR:-/tmp}"/fandhe-mim.* "${TMPDIR:-/tmp}"/org.chromium.Chromium.*`

## ネットワーク分離（重要な制約）

`fandhe-browser` は待ち受けアドレスが `127.0.0.1:9333` 固定で、CLI 引数・環境変数による変更手段が
ない（`crates/fandhe-browser-cli/src/server.rs` の `DEFAULT_ADDR`。サブコマンドは TASK-47・`CLI-1`
で追加予定）。このため N>=2 のままでは 2 個目以降がポート衝突で起動できない。本ハーネスは各インスタンスを
別 network namespace に入れて衝突を避ける。

| `--net-mode` | 動作 |
| ------------ | ---- |
| `auto`（既定） | N=1 は `host`、N>=2 は `netns` |
| `netns` | `unshare -n`（root）または `unshare -Urn`（非特権 user namespace）で分離し、namespace 内で `lo` を上げて起動。準備確認は `nsenter` 経由 |
| `host` | N=1 のみ。起動前に 9333 の使用中を検査し、使用中なら終了コード 2 |

**loaded 条件の外向き経路**: 本番の `Page.navigate` は `FetchOptions::default()` で loopback・
プライベートアドレス・`file:` を SSRF ガードにより拒否する（`net::ERR_...` を `errorText` で返す）。
また netns は `lo` のみで外部へ出られない。このため loaded 条件（fandhe 側）の netns モードでは、
インスタンス i ごとに veth ペア（ホスト側 `fmh<i>`・netns 側 `fmp<i>`）を作り、`10.213.<i>.0/30`
（スクリプト冒頭の `EGRESS_BASE`。既存ネットワークと衝突する場合は書き換える）でホストと接続し、
ホスト側で NAT する。

- 追加物: `net.ipv4.ip_forward=1`（元が 0 なら終了時に戻す）・`iptables` の `nat POSTROUTING MASQUERADE` と
  `filter FORWARD` の ACCEPT 2 本（コメント `fandhe-mim` 付き）・veth・netns 内の `resolv.conf` 差し替え
  （mount namespace 内の bind mount。ホストのスタブリゾルバは netns から届かないため `--dns`、
  既定 `1.1.1.1` を使う）
- 後始末: `trap` が追加したルールを逆順に `-D` で削除し、veth を削除し、`ip_forward` を元に戻す。
  異常終了後は `iptables -S | grep fandhe-mim`・`ip link show type veth` で残留を確認する
- root 必須（非特権 user namespace では veth・iptables を扱えない）。idle のみの実行は従来どおり非特権でも可
- Chromium 側はホストのネットワークをそのまま使い、同じ公開 URL を取得する（両者で URL を共通にする）

`netns` の要件は root か、非特権 user namespace が許可された環境（Ubuntu 24.04 以降は既定で制限される
ことがあるため `sudo` で実行するか sysctl を確認する）。いずれも満たせない場合は終了コード 2 で止まる。
各インスタンスのプロファイルは `XDG_DATA_HOME` を個別の一時ディレクトリにして分離する。

## 実行方法

```bash
# 1. 準備: loaded 条件の対象として、固定内容の公開 URL を 1 つ決める
#    （Chromium・fandhe の全インスタンスが同じ URL を取得する。内容・サイズ・取得日時を記録に残す。
#      loopback・プライベートアドレス・file: は SSRF ガードで拒否されるため使えない）

# 2. 計測（loaded は veth/NAT のため root。sudo で実行。出力は JSON）
#    sudo では node の PATH を引き継ぐ（前提の節を参照）
sudo env PATH="$(dirname "$(command -v node)"):$PATH" harness/multi-instance-memory/measure.sh -n 50 \
  --fandhe-bin target/release/fandhe-browser \
  --chromium-bin /usr/bin/chromium --chromium-extra-args "--no-sandbox" \
  --url <公開 URL（例: https://example.com/）> \
  --poc1-chromium-kib <PoC-1 の Chromium 1 インスタンスあたり PSS (KiB)> \
  --poc1-fandhe-kib <PoC-1 の fandhe 1 インスタンスあたり PSS (KiB)> \
  --out result-50.json
```

- インスタンス数の上限は 1〜200（範囲外は終了コード 2）。まず `-n 2` や `-n 10` で通し確認してから `-n 50`
- 終了コード: 0 成功 / 1 計測失敗（起動後のプロセス消失・生存プロセスの smaps 読み取り不可・準備確認の
  タイムアウト）/ 2 使用エラー・前提不足
- fail-closed: 起動した N 個が計測直前に 1 つでも欠けていれば失敗にする（少ない数で測って削減率を過大に
  見せないため）
- 後始末: `trap` により正常終了・失敗・Ctrl-C のいずれでも、起動した全プロセスグループへ TERM/KILL を送り、
  一時ディレクトリを削除する。実行前後に `pgrep -af 'fandhe-browser|chrom'` で残留がないことを確認する

## 出力 JSON

| キー | 内容 |
| ---- | ---- |
| `results[]` | `target`（fandhe/chromium）・`condition`（idle/loaded）・`processes`（合算対象数）・`pss_kib`・`rss_kib`・`pss_per_instance_kib` |
| `results[].peak_pss_kib` | 標本化区間の PSS 合算の最大値と、settle 後の `pss_kib` の大きい方（常に `peak_pss_kib >= pss_kib`）。`pss_kib` の意味は変えていない |
| `results[].peak_processes` / `peak_samples` / `peak_window_ms` / `peak_max_gap_ms` | ピーク時のプロセス数・標本数・標本化区間の実測長・標本間隔の最大の実測値（取りこぼしの程度の目安） |
| `results[].peak_gone_reads` | 標本化中に読めなかったが、消失・ゾンビ・終了処理中だったため合算から外した読み取りの件数 |
| `results[].js_worker` | fandhe・loaded・`--page-js` のときだけ。ワーカー起動の確認結果（`confirmed_instances`・`observed_by_sampler`・`confirmed_by_reap_counter`） |
| `page_js_enabled` / `page_js_engine` | ページ JS の有効・無効と、エンジン（`"v8"`・`"boa"`。無効時は `null`） |
| `peak_interval_ms` | `--peak-interval-ms`（標本化の最小間隔） |
| `comparisons[]` | 条件ごとの `reduction_pct` = (1 - fandhe_pss / chromium_pss) x 100、`reference_threshold_met`（50% 以上か。参考値） |
| `comparisons[].poc1_extrapolation` | `--poc1-*-kib` 指定時のみ。PoC-1 の 1 インスタンスあたり値 x N の線形外挿値と、実測の乖離率（`*_delta_pct`。正は実測が外挿より大きい） |
| `chromium_extra_args` | Chromium に渡した追加引数の配列（`--skip-chromium` 時は `[]`） |
| `chromium_no_sandbox` | 追加引数に `--no-sandbox` を含むか（`--skip-chromium` 時は `false`）。sandbox 無効で測った場合はレポートに記載する |
| `environment` | カーネル・アーキテクチャ・CPU 数・総メモリ（ホスト名・IP は含めない） |

## PoC-1 線形外挿との比較方法

1. PoC-1（`docs/spec/03-poc`）の 1/5/10 インスタンス実測から、**PSS** の 1 インスタンスあたり値を
   Chromium・fandhe それぞれ取り出す。比較入力は PSS 専用で、RSS 値は渡さない（PoC-1 に PSS が無い
   場合は PoC-1 側を PSS で再計測するか、外挿比較を省いて報告に理由を書く）
2. `--poc1-chromium-kib`・`--poc1-fandhe-kib` を**両方**渡すと、`poc1_extrapolation` に N 倍の外挿値と乖離率が出る。
   基準値は正の有限値のみ受理し、0・負・非数は計測開始前に終了コード 2 で拒否する
3. 外挿より実測が小さい（負の乖離）場合は共有ページ按分の効果、大きい場合はインスタンス間の干渉
   （CPU・キャッシュ・メモリ圧迫）を疑う。評価はレポートに記述する

## 自己テスト

```bash
FANDHE_BIN=target/debug/fandhe-browser harness/multi-instance-memory/self-test.sh
```

小さな N（2）で偽バイナリを起動し、プロセスツリー走査・PSS 合算・JSON 出力・残留なしを確認する。
あわせて PoC-1 基準値・`--url`（loopback/private/`file:` 拒否）の入力検証、URL の JSON エスケープの
往復、`navigate.mjs` の `errorText` 非 0 終了を確認する。偽 Chromium・偽 fandhe で起動失敗時のログ末尾の出力
（20 行・3 インスタンスの上限・制御文字除去）、Chromium 一時ディレクトリの作業ディレクトリ内への配置と
正常終了・TERM 中断時の削除（無関係な `org.chromium.Chromium.*` は残る）、`chromium_extra_args` の記録も
確認する（いずれもオフライン・非 root）。`--page-js` の入力検証、呼び出し側の `FANDHE_BROWSER_CONFIG` の拒否、
設定ファイルの引き渡し（host・netns の idle）、ピーク記録、偽 fandhe（`fake_fandhe_cdp.mjs`）による JS ワーカー
確認（起動あり・なしで終了コード 0・1）も確認する。veth/NAT（root）の外向き経路は自己テストの対象外で、
実機でのオーナー実行時に確認する（3 経路は同じ環境変数の組み立てを使う）。
実バイナリ（N=1）と、可能なら netns の N=2 も確認する。CI には組み込まない。
`xos-measure.yml` が呼ぶ `ci-steps.sh`（`mim_refs` の検証で改行・重複を拒むこと、結果の JSON が 0 件のとき
`no results` を出して終了コード 1 になること。#1977）も確認する。
終了コード: 0 全検証済み / 1 失敗 / 3 Chromium 不在（Chromium 経路のみ未検証・他は合格。skip で 0 にしない）/ 4 Linux 以外。

## レポートテンプレート

```markdown
# TASK-81 50 インスタンス集約メモリ実測（PERF-4・MEAS-6）

- 実施日 / 実施者:
- 環境: カーネル / CPU 数 / 総メモリ / 分離方式（netns・root の有無）
- fandhe-browser: コミット / ビルド（release・feature） / バイナリサイズ
- Chromium: バージョン / 追加フラグ（JSON の `chromium_extra_args`。`--no-sandbox` なら明記）
- ページ: URL（fixture の内容・サイズ） / settle 秒数 / N
- ページ JS: 有効・無効 / エンジン（JSON の `page_js_enabled`・`page_js_engine`） / `peak_interval_ms` と `peak_max_gap_ms`

| 条件 | fandhe PSS (KiB) | fandhe ピーク PSS (KiB) | Chromium PSS (KiB) | 削減率 | 50% 以上 |
| ---- | ---------------- | ----------------------- | ------------------ | ------ | -------- |
| idle | | | | | |
| loaded | | | | | |

## PoC-1 線形外挿との差分

| 対象 | 外挿 (KiB) | 実測 (KiB) | 乖離率 | 考察 |
| ---- | ---------- | ---------- | ------ | ---- |

## 判定（オーナー）

- Conditional Go 条件 4 に対する判定:
- 備考（プロセス数・JS 子プロセスの有無・異常値）:
```
