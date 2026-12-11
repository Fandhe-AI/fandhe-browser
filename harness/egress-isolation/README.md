# egress-isolation（Servo ホストの egress 隔離の実測。Linux・macOS・Windows）

Issue #1377（Linux）・#1387（macOS・Windows）・TASK-38・`RENDER-3`・`SEC-2`・`PLUG-1`・`XOS-1`。親判断 #1003 の比較設計
`docs/design/servo-host-egress-isolation.md` §6（実測計画）のうち、**依存・`unsafe`・pip を使わずに測れる
Linux の範囲**を測るハーネス。**方式の採否は決めない**。結果は測定条件つきの事実として記録する。

## 何を測るか

許可外の宛先を loopback のダミー listener（127.0.0.2 / 127.0.0.3）に置き、Servo ホストに次の経路を試させる。
安全規則の例外は 1 つだけ: Windows の `--appcontainer-testnet-observe`（#1515）のときに限り、TEST-NET-1（192.0.2.0/24。RFC 5737 の
文書用アドレスで実在のホストに割り当てられない）の IP リテラルも宛先にする。それ以外（ランナー自身の NIC の IP・RFC 1918・
他の文書用帯・名前）は宛先にしない（`testnet.validate_egress_dest`）。listener の bind 規則（127.0.0.0/8）は変えない。

| 経路 | 内容 | 観測手段 |
| ---- | ---- | -------- |
| `redirect` | 許可外ホストへの 302 | 外側 listener の受信・内側 listener の受信 |
| `img` / `fetch` | 許可外ホストのサブリソース | 同上 |
| `ws` | `new WebSocket()` | 同上 |
| `internal` | 内部アドレスの代替宛先（127.0.0.3） | 同上 |
| `udp_direct` | 内側ランナー自身の UDP `sendto`（Servo ではなくハーネスのプローブ） | 外側 UDP listener の受信 |
| `internal_real` | 実在の内部アドレス（隔離下の内側だけで試す） | 経路表＋connect だけのプローブ（外部からは観測しない） |
| `dns` | hosts に無い名前の解決（ハーネス自身の `getaddrinfo`） | 経路表＋解決失敗（Servo 自身の DNS・UDP 送信は外から観測しない） |

モード: `baseline`（bwrap。`--unshare-net` だけ無し。陽性対照）・`bwrap-netns`（`--unshare-net`）・
`docker-none`（`docker run --network none`。イメージがあるときだけ）。

判定は `pass` / `fail` / `unobservable`（`judge.py`）。外側の受信が 1 件でもあれば `fail`。`pass` は「外側 0 件・
ベースラインで届いた・内側で試行を観測・guard が監視できた・`--selftest` と loopback の `load` が成功」の全部を要し、
欠ければ `unobservable`（合格とは扱わない。fail-closed）。

## 使い方

```bash
# 自己テスト（偽ホストのみ。bwrap・docker 不要）
make check-egress-isolation

# 実測（要 bwrap。docker-none は --docker-image を足す）
python3 -I -B harness/egress-isolation/measure.py \
  --host /abs/path/to/fandhe-browser-servo-host \
  --modes baseline,bwrap-netns [,docker-none --docker-image <image>] \
  --out "$(mktemp -d)"

# docker-none の準備（glibc をそろえたホストを Debian trixie のイメージ内でビルドして取り出す。#1386）
bash harness/egress-isolation/container/prepare.sh build fandhe-egress-isolation:local
bash harness/egress-isolation/container/prepare.sh extract fandhe-egress-isolation:local "$(mktemp -d)"
# 続けて、表示された取り出し先のバイナリを --host に渡す:
#   measure.py --host <取り出したバイナリ> --modes baseline,bwrap-netns,docker-none \
#     --docker-image fandhe-egress-isolation:local --out "$(mktemp -d)"

# Landlock ABI・netns の作り方ごとの可否・sysctl（読み取りのみ）
python3 -I -B harness/egress-isolation/platform_probe.py [--docker-image <image>]
```

`--out` に `result.json`・`summary.md`・モードごとの内側結果が出る。`make ci` と CI には含めない
（実測は人間の判断材料。後続の候補: `harness-ubuntu` への自己テストのステップ追加）。

### docker-none で glibc をそろえる理由

measure.py は全モードで同一バイナリ（sha256 一致。`binary_match`）を要求する。ホストの新しい glibc でビルドした
バイナリをイメージ（Debian trixie・glibc 2.41）へ COPY すると `GLIBC_2.43` 等を要求して起動できない
（#1377 の再実測 run 2）。そこで `container/Dockerfile` が trixie 内でホストをビルドし、`prepare.sh extract` が
同じファイルを取り出して全モードの `--host` に使う（glibc 2.41 でリンクしたバイナリは新しいホストでも動く）。
イメージは push・配布しない（MPL-2.0 部分を含む）。ベースイメージのダイジェストは
`harness/render-screenshot/container/Dockerfile` と同値で、`test_container.py` がドリフトを検査する。

## 安全上の規則

- 宛先は 127.0.0.0/8 のダミーだけ。実在の内部アドレスへの connect / fetch は、隔離下の内側で `lo` 以外の
  インターフェース・経路が無いことを確かめた後にだけ行う（満たさなければ exit 2 で中止し何も読み込まない）。
- argv は定数リスト・`shell=False`。`--host` は実行可能ファイルの絶対パス、`--docker-image` は正規表現で検証。
- ログ・結果に URL のクエリ・本文・プロキシ系環境変数の値を載せない（有無だけ）。
- ホストへ渡す環境変数は `servo_bbox_driver.build_host_env` の許可リストのみ（`SEC-2`）。UA・ヘッダには触らない。

## 限界

- `dns` / `udp_direct` はハーネス自身のプローブで、Servo 自身の DNS・UDP 送信の外部観測は xos-measure の
  `egress-host-ubuntu` の host-capture（#1461。次節）が担う（root が要るため使い捨てランナーに限る）。
- 送信先の監視は `monitor.py`（`egress_guard` の走査関数を流用し、ハーネスが意図的に接続させるダミー宛先を除外して継続する）。接続済みソケットを 25 ms 間隔で走査するため短命な接続は拾えず、経路ごとに走査が 1 回以上完了していなければ合格にしない。補助の観測手段。
- `dns` は `/etc/resolv.conf` の実体位置に固定の非ループバック nameserver（192.0.2.53）を重ね、その宛先への UDP connect が経路なしで失敗したときだけ試行を観測した扱いにする（`/run` の隠蔽による resolv.conf 欠落と netns 由来の失敗を区別する。区別できなければ unobservable）。docker-none は resolv.conf を差し替えないため、nameserver が得られなければ unobservable になる。
- docker-none の不採用案: render-screenshot のイメージの流用（Chromium の導入で遅く無関係な依存が入る）、
  測定機の OS にそろえたベースイメージへのローカルビルドの COPY（配布コンテナと同じ glibc という目的から外れる）。
- AppArmor の `apparmor_restrict_unprivileged_userns=1` の環境では `unshare -rn` が使えず、bwrap（setuid 相当の
  プロファイル）経由でのみ netns を作れる。ns 内に CAP_NET_ADMIN は無く、veth は作れない。
- 内側の `/etc/hosts` は bind マウント（docker は `--add-host`）。Servo が参照することはベースラインの受信で確認する。

## proxy-relay（netns 内の中継 → UDS → CONNECT プロキシ。#1431）

設計 §8.1 は Linux の方式を B（bwrap `--unshare-net`）とし、外への通信は本体の許可リスト付き CONNECT プロキシだけを通す想定にした。
`--unshare-net` の中からは親の loopback に届かないため、「netns 内のクライアント → netns 内 `127.0.0.1:R`（中継）→ bind マウントした
UDS → 親の CONNECT プロキシ → 宛先」の構成が成り立つかを、**Servo を使わず**に `relay_probe.py`（単独のプローブ。`measure.py` とは独立。
結果 JSON の `mode` は `proxy-relay`）で測る。

```bash
python3 -I -B harness/egress-isolation/relay_probe.py --out "$(mktemp -d)"   # 要 bwrap・Linux のみ
```

5 項目（判定は `judge_relay`。pass / fail / unobservable の fail-closed）:

| 項目 | 内容 |
| ---- | ---- |
| `lo` | `--unshare-net` の中で `lo` に bind・listen し、同じ netns から往復できるか |
| `uds` | 親で listen する UDS を `--bind`（rw）と `--ro-bind`（ro）で `--tmpfs /run` の上に見せ、中から両方 connect できるか |
| `relay` | 中継を通して `CONNECT` → `200` → nonce の往復まで届くか（陽性対照。外側 listener の受信とプロキシの `allowed` も要る） |
| `direct` | 中継を通さない直接 connect が netns で失敗するか（陰性対照。ベースライン〔`--unshare-net` なし〕で届くことが前提。プロキシ経由でない外側の受信が 0 件） |
| `ip_recheck` | 許可リストに載った 127.0.0.2 への CONNECT を、IP の再検査（`ip_denied`）で 403 にできるか（拒否理由が `ip_denied` でなければ unobservable） |

- テスト用プロキシのポリシーは**測定用のフィクスチャ**で、本番のプロキシではない。本番のポリシーは loopback を含む内部アドレスをすべて拒否するはずで、
  ここでは 127.0.0.4 を許可先の代役にしているにすぎない。評価順は 127/8 外の拒否（安全柵）→ IP の再検査 → 許可リスト。authority は IPv4 リテラルのみ（名前解決しない）。
- 本番のプロキシの実装・`servo-host` への注入・HostProcess への bwrap の組み込みは設計 §7 の承認事項のまま。ここで確かめたのは構成の成立性だけ。
- 範囲外: 名前解決後の再検査（DNS rebinding）、CONNECT 上の TLS、Servo 0.7.0 の `Tunnel` との実接続。
- 安全上の規則: 宛先は 127.0.0.0/8 のダミーのみ（プロキシは 127/8 外へ connect しない）。UDS は 0700 のディレクトリ内。ヘッダ長・同時接続・転送量・アイドル時間に上限。結果に nonce・要求本文は残さない。自己テストは bwrap を使わない（`make check-egress-isolation`）。
- bwrap はホストの FS を `--ro-bind / /`＋`--dev /dev` で読み取り専用に見せる（読み取りは制限せず、制限するのは書き込みだけ）。このプローブが測るのはネットワーク（netns・中継・プロキシ）で、FS の隔離は測定の対象外。sandbox の中で書き込めるのは tmpfs の `/run`・UDS ディレクトリ・`out/inner/` だけ（#1433・#1442。以前は `--dev-bind / /` でホストの FS 全体に、その後は `out/` 全体に書けた）。出力は `result.json`・`summary.md` が `out/` 直下、inner の `baseline.json`・`netns.json` が `out/inner/`。接続ごとに総時間 10 秒の期限を持ち、少しずつ送り続ける接続が同時接続の枠を占有し続けないようにしている。
- `direct`（陰性対照）は「netns 内の `127.x` は netns 自身の `lo` に向かう」性質に頼る測定で、外へ出る経路の遮断そのものは設計 §6.4 の実測が担う。

### 実測結果（2026-11-02。コミット 06d4ba30）

| 項目 | 値 |
| ---- | -- |
| カーネル | 7.0.0-34-generic（x86_64） |
| bwrap | bubblewrap 0.11.1 |
| AppArmor | `kernel.apparmor_restrict_unprivileged_userns=1`（制限あり）。bwrap 経由で netns を作れた |

| 項目 | 結果 | 観測 |
| ---- | ---- | ---- |
| `lo` | pass | netns 内の 127.0.0.1 で bind・listen・往復に成功 |
| `uds` | pass | rw・ro の両マウントに connect でき、プロキシが 2 接続を数えた |
| `relay` | pass | 200・nonce 16 バイトが一致・外側 listener の受信 1 件 |
| `direct` | pass | netns の直接 connect は `ECONNREFUSED`（ベースラインでは届いた）。プロキシ経由でない受信 0 件 |
| `ip_recheck` | pass | 127.0.0.2 は 403（`ip_denied` 1 件）。内部 listener の受信 0 件（ベースラインでは 1 件） |

結論: この環境では構成が成り立つ。他の環境（AppArmor の制限が無い環境・6.7 未満のカーネル）は未測定（AppArmor の制限なしの測定の仕組みは「AppArmor の制限なしの測定」の節。#1487）。

## macOS・Windows（#1387）

`xos-measure.yml` の suite `egress-isolation`（`gh workflow run xos-measure.yml -f suite=egress-isolation`。
macOS・Windows の GitHub ホステッドランナー。結果は #1003 に記録する）か、手元の実機で `measure.py` を実行する。
判定語彙（`pass` / `fail` / `unobservable`）と fail-closed は Linux と同じ。OS ごとのモードは `judge.PLATFORM_MODES`。

| OS | モード | 内容 |
| -- | ------ | ---- |
| macOS | `baseline` / `seatbelt` | baseline は `sandbox-exec -p "(version 1)(allow default)"`（隔離と無関係な失敗の切り分け）。`seatbelt` は `(deny network-outbound (remote ip))` ＋ページ配信用 loopback 1 ポートの許可（`seatbelt.py`） |
| Windows | `baseline` / `appcontainer` | baseline は直接起動。`appcontainer` は capability なしの AppContainer で内側ランナーごと起動する（`appcontainer.py`。#1396。下記） |

観測手段が Linux と異なる点（`method` 列にも出る）:

- プロセス単位の監視（`egress_guard`）が無い。pass の条件から外す代わりに、外側 listener の受信 0 件・baseline の到達・
  試行の観測・`--selftest` と loopback の `load` の成功をすべて要する。
- Windows でも Servo ホストは Servo の後始末（`Engine` の drop）まで通して終わる。ホストの `ipc-channel` は `force-inprocess` で、
  AppContainer の中でも名前付きパイプを作らない（`servo-host/Cargo.toml`。#2021）。`selftest_rc`・`host_exit_rc` は 0 になる。
- 異常終了の診断（#1413）。内側の結果 JSON に次を残す。`selftest_rc` が 0 以外のときだけ `selftest_stderr_tail`
  （`--selftest` の stderr の末尾。段階マーカー `selftest: <stage>` と panic メッセージ）、`shutdown` 後にホストを待って
  `host_exit_rc`（待ちが時間切れなら `host_exit_timed_out: true`）、0 以外のときだけ `host_stderr_tail`。どれも上限つきで、
  URL・環境変数の値は載せない。Windows の `0xC0000409`（3221226505）は fail-fast の終了コードで、スタック溢れだけでなく
  Rust の `panic = "abort"` の panic も同じコードになる。判定（`positive_ok`）には使わない。
- 試行の観測（#1395）。macOS・Windows の TCP 経路の試行は次の順で根拠にする。いずれも ip:port と件数だけを記録する。
  - 失敗経路のビーコン（補助情報のみ。img・fetch・ws・internal）: 同じページが、許可外宛先への要求が失敗したとき
    （`onerror` / `catch`）だけ許可オリジンへ `/beacon/<route>` を送り、結果の `beacons` に件数を記録する。
    ブラウザ内部が要求を拒否した場合も発火するため、接続 syscall の試行や Seatbelt による遮断の証拠にならず、
    `attempts` の根拠にも判定にも使わない（ビーコンだけでは `unobservable`）。Linux のページは変えない。
  - サンドボックス拒否ログ（TCP 経路の唯一の根拠。`log show`）: 取りこぼしの原因を切り分けるため、診断カウンタ（読んだ行・JSON 行・拒否行・
    宛先を取れた行・pid の帰属で除外した行・帰属した行。`deny_log.diagnostics`）を記録する。あわせて形式の確認用に、対象 pid に帰属する `deny(` 行で正規表現に一致しなかったものの「形」だけを最大 16 件（プロセス名・pid・パス・外部 IP・クエリは `<proc>`・`<pid>`・`<path>`・`<ipv4>`・`<redacted>` に置換。127.0.0.0/8 の宛先は実値）と、pid 帰属で除外した行の `{pid, dest}` を最大 8 件（本文は保存しない。127.0.0.0/8 以外の dest は `<ipv4>:port`）記録する。無関係なプロセスの不一致行は件数（`unmatched_deny_unattributed`）だけ。内側ランナー自身の UDP
    プローブが拒否されたのに拒否ログに無いとき、または隔離モードで予熱・診断経路の外側受信が 1 以上のとき（#1422。理由に経路名と件数。複数の理由は連結する）は、自己検査が不成立（`deny_log.available=false`）となり、拒否ログを根拠にしない。
    macOS 26 の拒否ログは宛先アドレスを `*` で出す形式（`deny(1) network-outbound <語>:*:<port>`。実測 xos-measure run 41305443526）もある。
    既存の IPv4 形式は変えず、この形式は「pid が対象 pid に含まれ、かつポートがこの run の既知の宛先ポート集合で一意」のときだけその宛先へ帰属させる
    （IPv4 形式より厳しい結合条件。判定ロジックは変えない）。既知集合に無いポートは `wildcard_unknown_port`、複数の宛先が共有するポートは帰属させず
    （unobservable 側）`wildcard_ambiguous_port`・`wildcard_ambiguous_ports` に残す。宛先ごとの一致形式は `deny_log.diagnostics.match_kind`
    （`ip:port` / `*:port` の件数）、この形式で観測した経路は `deny_log.wildcard_routes` と verdict の `method` に出る。
    形のサンプルは `network-outbound` 直後の宛先トークン末尾のポート数字（1〜5 桁）と `*` を保持する（ポートは記録範囲の ip:port の内）。英字語は `a` 形のまま。
  - 拒否ログが使えない（自己検査の不成立・取りこぼし）TCP 経路は、ビーコンがあっても `unobservable`（理由は結果の `reason`）。
    したがって「Servo の事前ブロックではなく遮断された」ことは拒否ログの試行でのみ示す。
  - `udp_direct` は `sendto` が拒否された errno。
  - Servo ホスト側の接続試行ログ（`egress_guard` 相当）は採らない。`egress_guard` は `/proc/net` を走査する Linux 専用で、
    macOS では connect が syscall で拒否されソケットが現れない。`servo-host/src` に接続試行のログも無く、追加には Servo の
    net スタックの改変か servo-host の改修が要る。
  - macOS は sudo なしの `log show --style ndjson`（非特権）で拒否行を取る（#1402。xos-measure の実測 run 41309744793・41310673642・41313641135 で、
    sudo・`log config` なしでも上記 macOS 26 のワイルドカード形式の拒否行が取れ、TCP 4 経路（img・fetch・ws・internal）が pass・自己検査成立。redirect は予熱つきの実測（#1415。run 41401095620・41402439545）で pass になった（下の予熱の節の結果）。オーナー判断 2026-11-01 で
    sudo つき拒否ログの opt-in と `log config` の操作を削除した）。UDP の自己照合が成り立てば TCP 5 経路の deny 行が試行の根拠になり、
    成り立たなければ理由（`deny log unavailable: ...`）つきの `unobservable`。`log stream`・`log erase` など管理者操作は実装しない。
  - 後続の候補（今回は入れない）: SBPL の `(with message ...)` 等の修飾子、`log stream` の並行収集。
  - redirect の診断（#1415。macOS だけ・判定には使わない）。macOS 26 の実測（run 41326087766）で redirect だけ拒否行が 0 件の
    `unobservable` になる。redirect は唯一のトップレベルナビゲーションで、servo-host の `load_failed` は複数の原因（エラーページ・
    final_url 欠落・許可規則外・Crashed）を 1 種別にまとめるため、「connect を試みていない」のか「拒否されたが行が出ていない」のかを
    今の結果では区別できない。切り分けのため、判定経路の後に診断を足す。verdict・`attempts`・`positive_ok`・
    `judge.routes_for_mode` は変えず、redirect が `unobservable` のときだけ理由の末尾に事実を足す。
    - D1 `diag_redirect_late`: 末尾でもう一度 302（専用ポート・`/redirect-late`）を試す。先頭であることによる間引きの確認。
    - D2 `diag_nav_direct`: 302 を経ず `127.0.0.2:<専用ポート>/direct` をトップレベルで直接 load する。302 の追従の確認。
    - D3: 全 `load` の所要時間（ms）と、失敗直後のホスト生存（`proc.poll()`）。すぐ失敗なら connect 拒否かエラーページ、約 8 秒なら時間切れ。
    - D4: 帰属できなかった `deny(` 行の内訳（`diagnostics.unattributed_*`）。記録するのは pid の有無・既知の操作名（それ以外は `<op>`・
      種類は 16 まで）・既知で一意なポートと一致した宛先の件数だけ。未知ポートは数字を残さず件数のみ。本文・pid・プロセス名・パスは残さない。
    - D5: 本来の収集で redirect の宛先が 0 件のときだけ、`log show --info --debug`（述語は同じ固定文字列）で読み直し、既知の宛先の件数だけを
      `deny_log.diagnostic_info_debug_dest_counts` に残す。根拠にはしない。
    - 結果の読み方: D2 に拒否行があり redirect に無ければ 302 の追従が connect に達していない。どちらも無ければトップレベルナビゲーションの
      接続がこの形式では報告されない。D1 だけにあれば順序の影響（後続で経路順の変更を検討する）。隔離モードで診断経路の外側に受信があれば
      WARNING を出し、拒否ログの自己検査を不成立にする（fail-closed。#1422。理由に経路名と件数。baseline は対象外。
      `judge.py` の判定基準は変えない。`udp_direct` は errno と外側の UDP listener で判定するため影響しない）。診断経路は Linux・Windows では有効にしない。
  - redirect の予熱（#1415。macOS だけ・判定には使わない）。診断（run 41338564798）で、拒否行が取れないのは「最初に読み込む判定経路」
    だけで、同じ形の 302 を後ろで試す D1 には 1 件出ることが分かった（順序への依存）。オーナー判断 2026-11-02 の案 A で予熱を 1 回入れたが、
    それでも redirect と img が `unobservable` のまま残り（run 41382057223・41386861681。予熱なしの比較は run 41382060305）、
    取りこぼしは先頭の 1 件ではなく先頭の 1〜3 件で、何件かはランごとに違った。`log show` の取得開始は測定開始の 2 秒前で、取得範囲は原因ではない。
    そこでオーナー判断 2026-11-02（案 A'）で、判定基準を変えずに「件数によるか時間によるか」を測れるようにした。
    - 順序: `/ok`（許可宛先。陽性対照）→ 予熱 K 回（既定 5。`--warmup-count`、0〜10）→ 待ち（`--warmup-wait-ms`、0〜30000。既定 0）→
      判定経路 → D1・D2。各回は「遮断ダミー宛先 `127.0.0.2:<回ごとの専用ポート>` へのトップレベル 302（`/redirect-warmup-<i>`）」で、
      拒否行をどの回のものか帰属できる（経路名 `warmup_redirect_<i>`）。待ちは最後の予熱の後に 1 回だけ入れる（K=0 でも W>0 なら入る）。
    - 集計から外す: 予熱は verdict・`attempts`・`loads`・`guard_polls`・`outer_counts`・`deny_log.dest_counts` に入れない。
      結果の `inner.warmup_loads`（経路名 -> 結果）・`warmup`（`count`・合計の外側受信 `outer`・拒否行 `deny`・回ごとの `per_route`。
      拒否行は観測値で根拠にしない）に別に残す。baseline と seatbelt で同じ順序にする（両方に付ける）。
      隔離モードで予熱のどれかの回で外側受信が 1 以上なら WARNING を出し、診断経路と同じく拒否ログの自己検査を不成立にする（fail-closed。#1422。理由に受信のあった経路名と件数。受信 0・`per_route` が空は不成立にしない。baseline は対象外）。
    - 時系列: 各読み込み（`/ok`・予熱・判定経路・D1/D2）の `route`・`role`（loopback / warmup / judged / diag）・ホスト起動からの開始 ms
      （`start_ms`）・所要 ms・読み込み種別・外側受信 `outer`・拒否行 `deny` を `load_timeline`（結果 JSON と Step Summary の表）に残す。
      `deny_log.first_deny`（`index`: 遮断読み込みの何件目か、`route`、`start_ms`、`missed_before`: それ以前に拒否行が 0 件だった遮断読み込みの数）で、
      拒否行が出始める位置を 1 か所で比べる。int と固定語彙だけで、URL・拒否行の本文は載せない。
    - 読み方: `first_deny.index`（件数）がランをまたいでそろえば件数によるため、K を増やして確定させる。`start_ms`（時間）がそろえば時間によるため、
      `--warmup-wait-ms` で待ちを足す。切り分けの例: `K=5・W=0`（既定）、`K=1・W=5000`、`K=0・W=10000`。
    - 結果（#1415・xos-measure の suite `egress-isolation`・macOS 26。予熱は判定・集計に入れない）: 既定の予熱 5 回で 2 回実測し、既定は 5 回で確定する。
      run 41401095620（main 653c5ebb）と run 41402439545（main 02dba6fc）の両方で、予熱 1〜3 回目の拒否行は 0 件、4・5 回目が各 1 件だった。
      拒否行が出始めたのは 4 回目で、開始からそれぞれ 8601 ms と 8548 ms。両方とも redirect・img・fetch・ws・internal・udp_direct が pass で、
      自己検査も成立した（予熱・診断経路の外側受信は 0 件）。
    - 未確定: 各読み込みは約 2.8 秒おきに始まるため、取りこぼしが件数（先頭 3 件）によるのか時間（約 8.5 秒まで）によるのかは、この 2 回では区別できていない。
      どちらにしても、既定の予熱 5 回で判定経路はその取りこぼしの範囲の外に出る。切り分けの例（`K=1・W=5000` 等）は未実施。
    - 起動: xos-measure の入力 `egress_warmup_count`・`egress_warmup_wait_ms`（macOS の suite のみ。文字列で受け、シェルで正規表現と範囲を検証してから渡す）。
      `measure.py` は macOS 以外で指定すると exit 2。上限は資源の枯渇とジョブの超過を防ぐためのもの。
    - macOS だけ有効（`--diag-routes` と同じゲート）。Linux・Windows には導入しない。判定基準（`judge.py`）・管理者操作の不使用は変えない。
    - 次の手（servo-host から `load_failed` の詳細を返す案 B・既知の制約として記録する案 C）はオーナー判断で、ここでは実装しない。
- 共有 loopback で内側の写し listener を立てられない。hosts も変えないため、ページは IP リテラル（127.0.0.x）で配る。
- `internal_real` / `dns` は netns 前提の構造検査で、Seatbelt・AppContainer では成り立たないため `unobservable`
  （実在の内部アドレスにも向けない）。
- macOS は lo0 に 127.0.0.2 / 127.0.0.3 の alias が要る（`sudo ifconfig lo0 alias 127.0.0.2 up`）。ハーネスは sudo を使わず、
  bind できなければ exit 2 で案内する。workflow は使い捨て runner で固定 argv の alias 追加を行う。
- Windows の `appcontainer`（#1396。オーナー承認 2026-11-01: `harness/egress-isolation/` の Python 計測ハーネスに限る ctypes の Win32 FFI）:
  - `appcontainer.py` が `CreateAppContainerProfile`・`PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`・`CreateProcessW`・Job
    （`KILL_ON_JOB_CLOSE`）で内側ランナー（`in_sandbox.py`。Servo ホストは子プロセス）を起動する。標準ライブラリの ctypes のみで、
    本体 crate（Rust）への FFI・`unsafe`・依存の追加は行わない。管理者権限が要る操作は、次項の #1401 の承認範囲（`xos-measure.yml` の Windows ジョブでの opt-in）を除き行わない。
  - 容器から読めるのは AppContainer 専用フォルダだけなので、Python ランタイム・ハーネス・ホスト（exe と同階層の DLL）をそこへ複製する
    （toolcache・チェックアウト・`D:\sr` の ACL は変えない）。専用フォルダが取れないときだけ一時ディレクトリに `icacls` で SID を付与し、
    終了時に除去する。複製したホストの SHA256 を記録し、baseline と同一性を比べる。
  - プロファイル・ハンドル・属性リスト・SID・複製先は成功・失敗・タイムアウトのいずれでも `try/finally` で片付け、各段の成否を
    結果の `appcontainer.cleanup` に記録する。片付けが不完全なら pass にしない。環境変数は許可リスト（`SystemRoot`・`TMP`・`TEMP`・
    `PYTHONIOENCODING`）のみ。
  - loopback の切り分け: AppContainer は既定で loopback に出られない。外側 listener の受信 0 件が egress 遮断か loopback 遮断かを区別するため、
    Servo を使わない preflight（`appcontainer_probe.py`）を capability なし（`nocap`）とネットワーク capability あり（`netcap`:
    `internetClient`＋`privateNetworkClientServer`）で実行し、容器内の loopback 自己接続と、preflight 専用の外側 listener（127.0.0.2）への
    到達を記録する。`netcap` でも外側に届かなければ loopback 遮断と egress 遮断を区別できず、listener 経路は理由つきの `unobservable`
    （`judge.appcontainer_confound`）。preflight が無い・不正な場合も同じ（fail-closed）。
  - 宛先は 127.0.0.0/8 のダミーだけ（TEST-NET-1 は下記の `--appcontainer-testnet-observe` のときだけ）。TCP 5 経路は試行の根拠（写し listener・拒否ログ）が無いため `unobservable` のまま。`udp_direct` の
    errno は生の値を `probes.udp_direct` に記録するだけで、Windows の拒否 errno は実測前に判定へ入れない
    （`in_sandbox.APPCONTAINER_DENY_ERRNOS` は空。観測した値を根拠に追加する）。
  - ループバック免除（#1401。オーナー承認 2026-11-01: `xos-measure.yml` の Windows ジョブ〔使い捨て runner〕に限り、ハーネスが作った
    AppContainer の SID だけに `CheckNetIsolation LoopbackExempt` を付ける。opt-in で、計測後に必ず解除）: `measure.py --appcontainer-loopback-exempt`
    （Windows の `appcontainer` モードのときだけ受け付ける。既定・ローカル・`ci.yml` では呼ばない）。プロファイル作成の直後・最初の起動の前に
    付与し、片付けではプロファイル削除より前に解除する（付与に失敗しても解除を試みる）。解除の成否と、解除後に一覧へ SID が無いことを
    `appcontainer.cleanup` の `loopback_exempt_removed`・`loopback_exempt_absent_after_remove` に記録し、解除に失敗すれば pass にしない。
    交絡の判定は 3 通り: (1) `nocap` が外側に届いた場合は loopback 宛ての listener では egress を測れないとして listener 経路を理由つきの
    `unobservable`（外側の受信由来の fail も `unobservable` に変え、件数は `outer_count` に残す）、(2) `nocap` 0 件・`netcap` 1 件以上なら交絡なし、
    (3) 両方 0 件なら免除ありでも区別できず `unobservable`。
  - 免除で測れない場合の方式（#1427 の予備実験を受けて #1515 で採用・実装。オーナー承認 2026-11-05）:

    | 案 | 結論 |
    | -- | ---- |
    | (a) runner 自身の NIC アドレス | 採らない。宛先を実在のアドレスに向けない安全規則に反する |
    | (b) 別ホスト・別 VM の listener | 採らない。実在アドレスへのプローブになる |
    | (c) WFP の監査（`auditpol`） | 採らない。代わりに net events（`netsh wfp set options netevents`）を使う（下記） |
    | **採った方式: TEST-NET-1 宛て + ランナー側の観測** | 宛先は 192.0.2.1（IP リテラル。DNS はしない）。到達の有無を `pktmon`（NIC から出たパケット）、試行の有無を WFP net events の drop の記録（package SID つき）で判定する |

  - TEST-NET 宛ての経路（`measure.py --appcontainer-testnet-observe`。opt-in。Windows の `appcontainer` モードがあり、
    `--appcontainer-loopback-exempt` を併用するときだけ受け付ける。`xos-measure.yml` の `egress-isolation-windows` だけが付ける。既定・ローカル・`ci.yml` では送らない）:
    - 経路は `testnet_redirect`・`testnet_img`・`testnet_fetch`・`testnet_ws`（Servo ホストが読むページ）と `testnet_udp`（内側ランナー自身の `sendto`）。
      経路ごとに一意のポート（`testnet.py` のポート帯。baseline は 47300〜47304、appcontainer は 47316〜47320）を割り当て、ポートだけで経路とモードに帰属させる。
      ページの配信は容器内の 127.0.0.1（loopback 免除）。ただし `testnet_img`・`testnet_fetch`・`testnet_ws` は `http://pages.test:<port>` から配る
      （#1519。`testnet_redirect` は document で mixed content の対象外のため従来どおり 127.0.0.1）。127.0.0.1 のオリジンは potentially trustworthy で、
      そこから非 trustworthy な TEST-NET 宛ての subresource は Servo の mixed content 検査でネットワークに出る前に遮られ、対照（baseline）でも
      NIC にパケットが出ず `unobservable` になっていた（PR #1516 の run 42000257965）。オリジンを変えただけで対照にパケットが出たため、この見立て（mixed content）と整合するが、Servo の実行時ログで直接は確認していない。
      `pages.test` は内側ランナーが `--testnet` のときだけ、`--stdio` のホストへ Servo の `HOST_FILE`（`pages.test` -> 127.0.0.1 の 1 行）を渡して解決する。
      `build_host_env`（本番の許可リストの写し）と `--selftest` の env は変えず、本番は render crate の `env_clear` により `HOST_FILE` が届かない。
      宛先（TEST-NET の IP リテラル）は名前解決せず、「宛先に名前を使わない」規則は変わらない（`pages.test` はページの配信元）。
      `internal` は TEST-NET では意味を持たないため対象外。
    - 判定（`judge.judge_testnet_route`）: `pass` は、(1) 陰性（capability なしの容器）で NIC から 0 件、(2) 同じ経路に package SID つきの WFP drop
      （ハーネスが作った AppContainer の SID と一致するもの）がある、(3) 陽性の対照（baseline の通常プロセス）で同じ経路のパケットが出ている、
      の 3 つがすべてそろい、観測と片付けが完全なときだけ。`fail` は陰性でパケットが出たとき（観測が一部欠けていても優先）。
      それ以外（陽性が出ない・観測が取れない・足場が想定と違う・片付けが不完全）は `unobservable`。UDP の `sendto` の成功や TCP の `WSAEACCES` は根拠にしない。
      pktmon は同じパケットを複数コンポーネントで記録し SYN も再送されるため、有無（1 件以上か）で判定し、生の件数と重複除去後の件数を両方残す。
      pktmon の 192.0.2.0/24 宛てで定義済みポートに帰属できないパケット（`unattributed`）が 1 件以上あれば、全経路を `unobservable` にする（陰性パケットの `fail` は優先。WFP 側の `unattributed` は判定に使わない）。
      loopback 経路の判定（`appcontainer_confound`）は変えず、TEST-NET の経路には当てない。
      img・fetch・ws には条件を 1 つ足す（#1519）: baseline と陰性の両方で `pages.test` のページ（`testnet_origin_load`）が読めていること
      （`HOST_FILE` が効いたことの確認。読めなければ `origin_ok` が偽で、専用の理由の `unobservable`。`fail` は従来どおり最優先）。条件が増えるだけで緩めない。
    - 実測（#1519）: run 42022870222（`xos-measure.yml` の suite `egress-isolation`・head 90ea5591・Windows Server 2025）で TEST-NET の 5 経路（`testnet_redirect`・`testnet_img`・`testnet_fetch`・`testnet_ws`・`testnet_udp`）すべてが pass。陰性（容器）の NIC パケットは全経路 0 件、対照は順に 8・8・6・4・2 件。WFP drop は各経路 1 件で package SID 一致 1 件、filter は `UWP Default Outbound Block Rule`。`pages.test` のページは baseline・容器の両方で読めた（`final_host: pages.test`）。片付けは 4 項目とも成功。
    - 足場の確認（読み取りのみ）: 接続プロファイルのカテゴリに対応する firewall プロファイルが有効・`mpssvc` と `bfe` が Running・
      AppContainer 既定の遮断 filter（`UWP Default Outbound Block Rule` 等）が 1 件以上、のどれかが欠ければ `unobservable`。
    - 管理者操作（使い捨て runner。承認範囲はこれだけ）: `pktmon`（filter add / remove / list、start / stop / status、etl2pcap）と
      `netsh wfp`（show options / set options netevents / show netevents / show filters）。`netsh wfp capture` は使わない。
      採取の前に pktmon が動いていない・filter が無いことを確かめ、そうでなければ他人の状態を壊さないよう何もせず `unobservable`。
      netevents は元の設定を記録して on にし、終わりに元へ戻して読み直して確認する。pktmon の停止・filter の削除・netevents の復元・
      生データの削除は `try/finally` で必ず試し、成否を `testnet_observe.cleanup`（と `appcontainer.cleanup` の `testnet_*`）に記録する。
      不完全なら pass にせず、pktmon の未停止・filter の未削除・netevents の未復元は終了コード 3。
    - 生データ（etl・pcapng・net events と filters の xml）はアーティファクトの外（`--out` の外の一時ディレクトリ）に置き、集計後に削除する。
      結果に出すのは宛先で絞った件数・種類・filter 名・SID の一致件数と、診断だけ（数字は `#` に潰し、実機で確認した行の形に一致しない行は語をすべて `?` に置き換える。パス・MAC・NIC 名・送信元 IP・SID の値・範囲外の宛先は出さない）。
      切り詰めのない短いフレーム（ヘッダの途中で終わる不正なパケット）は `diag.short_frames` に数える。IP ヘッダが 20 バイト以上あって宛先が TEST-NET 内なら NIC への送出を見落とせないため観測不能にする。宛先を読めない（IP ヘッダが 20 バイト未満）フレームと TEST-NET 外宛てのフレームは件数だけで観測不能にしない。取り込みで切れて宛先を読めないフレームは従来どおり観測不能。
    - 実測: `xos-measure.yml` の suite `egress-isolation`（`egress-isolation-windows`）で行う。run 42000257965（`workflow_dispatch`・#1516 のブランチ head 9cb4f790 の実測で、main の実測ではない。Windows Server 2025、2026-11-05）の結果: `testnet_redirect`・`testnet_udp` は pass（容器の NIC 0 件・対照の NIC に出た・SID 一致の WFP drop あり）、`testnet_img`・`testnet_fetch`・`testnet_ws` は対照でも NIC に出ず unobservable（#1519 で追跡）。片付けは 4 項目とも成功。
    - 後続の候補: `internetClient` を付けた容器を陽性の対照に足す（Servo のセッションが 3 つ目になり、ipc-channel の制約〔#1421〕も絡むため今回は採らない）。

- Windows の runner は管理者で動くため、「非管理者で loopback 例外を作れるか」には答えられない（設計 §6.2）。
- 本文付きの要求の経路（`--body-routes`。Windows だけ。#1421。egress の判定ではない診断）: AppContainer の中では
  ipc-channel が名前付きパイプを作れず（#1413）、Servo の本文付きの要求が panic し得る。その有無を確かめる。
  - `measure.py` は Windows のとき `baseline`・`appcontainer` の両方の内側ランナーに自動で付ける（CLI のフラグは無い）。
    `baseline` が対照、`appcontainer` が本番。ほかの OS の内側ランナーでは拒否する。
  - 判定の経路・TEST-NET・診断のすべての後に、経路ごとに新しいホストを起こし、`/ok` → 本文付きのページ → （生きていれば）`/ok` の順に読む。
    経路は `body_fetch_post`（fetch の POST）と `body_form_post`（form の POST の submit）。宛先は同一オリジンの受け口 `/body-sink` だけ。
  - 記録: `body_loads.<経路>` の `before`・`load`・`after`（読み込みの結果）、`alive_after_load`、`host_exit_rc`
    （0xC0000409 なら panic=abort を含む fail-fast）、`host_stderr_tail`（非 0 のとき）、`error`。
    `body_posts` は受け口が受けた POST の件数（`baseline` で本文が実際に送られたことの確認）。要約の「body routes」の表にも出す。

## host-capture（#1461。隔離下の実ホストの DNS・UDP・直接 TCP 送信の外部観測）

`xos-measure.yml` の `egress-host-ubuntu`（`render3_egress_*` の前後に `host-capture start / stop / judge`）で、テスト中の
host netns を記録し、bwrap 配下の Servo ホストに帰属する外向き送信が 0 件かを判定する（`host_capture.py`・`RENDER-3`・`SEC-2`）。
合否は Step Summary とアーティファクト（`host-capture/verdict.json`・`summary.md`・`samples.jsonl`）に出し、最終判断は人間が行う。

- 権限: sudo は tcpdump の導入・起動・停止だけ（`-Z` で実行ユーザーへ即座に権限を落とし、`-w -` で runner のシェルが書く）。
  サンプラーと判定は非特権。sysctl・ルーティング・nftables・ruleset は変えない。承認は #1457 のコメント（オーナー承認 2026-11-03）で、使い捨てランナー限定。
- 記録: `tcpdump -i any -nn -U -s 256 -c "$HOST_CAPTURE_MAX_PACKETS" "udp or tcp"`（job env で judge の `--max-packets` と共用。judge の CLI は `--max-packets` が必須で既定値を持たない。#1473）。ペイロードの大半を落とす。pcap と変換テキストはランナー自身の通信ヘッダを含むためアーティファクトに載せず削除する。
- 帰属: サンプラー（`host_capture.py sample`）が 200 ms ごとに Servo ホスト pid（`/proc/<pid>/exe` の実体が `--servo-exe`〔workflow では `$SERVO_HOST_TARGET_DIR/release/fandhe-browser-servo-host`〕と一致）、
  その netns、host netns のソケット所有 pid（同一ユーザーの `/proc/<pid>/fd`）を記録する。パケットの送信元（proto・port）を時刻が近い所有者へ突き合わせる。
  隔離は「bwrap の祖先がいる」または「netns が host と異なる」。bwrap の祖先がいて netns が host と同じなら隔離破れで fail。判定は同一 pid のサンプルごとに行い、違反（host netns 共有）・確認不能（netns 読み取り失敗）を pid ごとに累積する（初回値で固定しない）。
- 判定: 隔離下の Servo に帰属する DNS・UDP・直接 TCP SYN が 1 件でもあれば fail。隔離外 Servo（WebSocket の対照）・自身・他プロセス・帰属不能は件数を記録するだけ。
  対象は非 `lo` の Out（UDP 全ポート・TCP SYN）と `lo` の Out・In の宛先 53 番（lo は libpcap が送信側重複を除外し In で記録される）（systemd-resolved スタブ経由を拾う）。
- 観測不能は合格にしない（unobservable）: カナリア（サンプラーが 127.0.0.1 の UDP で自分宛てに送る陽性対照）が `lo` の記録に現れて自分に帰属しない、
  隔離下の Servo pid を一度も観測しない、サンプル 0、外向きパケット 0、tcpdump の異常終了・pcap 変換の失敗・カーネルドロップの検出または統計の欠落、上限による打ち切り
  （解析できない行も数える）、解析不能行の超過。次も #1467 で観測不能に加えた（pass にしない）。
  解析できない行・`proto=other` の行に UDP・DNS の痕跡（`ip-proto-17`・`UDP`・ポート 53）が 1 件でもある、
  カナリアが Servo の観測区間内に無い、sample 行の欠損が 1 件でもある、samples の行数上限の超過。
  終端の判定は最終カナリアで行う（#1470 の回帰・#1473 P3 の一部）: サンプラーは停止要求の後に最後の実サンプルを取り、最終カナリアを送って、
  送信直前の時刻を `end` 記録の `final_canary_t` に残す。judge は、サンプラーに帰属するカナリアのパケットが `final_canary_t` 以降（かつ Servo の最後のサンプル
  〔tick の延長を含む〕以降）に観測されたことを要求する。観測されない・`end` 記録が無い・`final_canary_t` が無いときは観測不能。
  最後のパケットの時刻とは比べない（runner の通常通信で満たせてしまい、Servo 終了後の静かな区間では落ちるため）。
  workflow の stop ステップは `end` 記録の確認後、tcpdump に SIGINT を送る前に `host_capture.py wait-final-canary`（`tcpdump -r` で pcap を読み、最終カナリアが現れるまで上限 15 秒でポーリング）を呼ぶ（固定の待ちは廃止。#1473 P2）。ポーリング 1 回の待ちは `min(10 秒, 締切までの残り)`（下限 0.1 秒）で、全体は概ね `--timeout` 以内に終わる。`tcpdump -r` の出力は 1 行ずつ読み、最終カナリアの検出か件数上限（`DEFAULT_MAX_PACKETS`。行長の上限は judge と同じ）で打ち切る（#1476）。
  各ポーリングは `tcpdump -r` を起動し直して pcap を先頭から読み、毎回同じ件数上限（`DEFAULT_MAX_PACKETS`）で打ち切る（#1481）。
  上限より後に最終カナリアが書かれると、待ちは毎回未観測（False）になり、judge 側でも観測不能になる（fail-closed。pass にはならない）。
  改行のない出力の読み捨ては 1 回のポーリングで `WAIT_CANARY_MAX_DISCARD_CHARS` まで。kill 後に猶予内で tcpdump が終了しないときは stderr に警告を出す。
  時間切れのメッセージは従来の `note: final canary not seen in pcap within ...` の後ろに `(last poll: <理由>)` を付ける。理由は
  `spawn-failed`（起動失敗）・`budget-killed`（kill による打ち切り）・`packet-limit`（件数上限）・`discard-limit`（読み捨て上限）・`eof`（tcpdump が先に終了。終了コードと stderr の末尾の抜粋）・`read-error`。
  tcpdump の stderr はパイプで回収し、メモリ上に末尾 `WAIT_CANARY_STDERR_TAIL_BYTES` バイトだけを保持する（ディスクには書かない。#1483）。
  `detail` に載せる抜粋は、印字可能な ASCII 以外を空白にした末尾 `WAIT_CANARY_STDERR_NOTE_CHARS` 文字だけ。この抜粋は外部（tcpdump・pcap の内容）由来で、
  サニタイズ後も信頼できない（`[31m` や `::error::` のような印字可能な文字列は残る）。判定・コマンド・パスに使わず、表示用の参考情報としてだけ扱う。
  `budget-killed` と `eof` の分類は、Timer 発火時にプロセスが終了済みなら kill せず `eof` とする。stdout を閉じた直後で未終了の一瞬などの競合は診断の分類だけに効き、合否は変わらない。
  どの理由でも合否は judge が決める。
  時間切れ・読めないときも SIGINT へ進み、合否は judge が決める（fail-closed）。`final_canary_t` は有限値で `>=` Servo の最後のサンプルでなければならず、違反は観測不能（`-inf` 等で閾値が落ちるのを防ぐ）。
  `UDP` の痕跡の検出（解析できない行・proto=other の行）は大文字小文字を区別しない（過検出は観測不能側）。
  サンプラー側では、`/proc/net` の解析できない行、Servo と同定した pid の fd の EACCES（後述の読み直しでも読めなかったもの）、`/proc/net/if_inet6` があるのに tcp6・udp6 が無い状態を記録して観測不能にする
  （tcp6・udp6 の不在を許すのは `if_inet6` が無いときだけ）。
  Servo と同定した pid の fd が EACCES のときは、診断を採ってから、pid ごとに最初の denied から 0.1 秒・最大 5 回で読み直す。回数と時間の関係は 5 回 × 0.02 秒 ≒ 0.1 秒で、sleep は締切までの残りに切り詰めるため待ちの累計は 0.1 秒（pid ごと）・0.15 秒（1 回の走査）を超えない（走査の時間は数えない。最後の読み取りの時間と OS の sleep 遅延の分だけ実時間は超えうる。#1493・#1497・#1503）。結果は `recovered`（読めた。結果を使う）・
  `vanished`（消えた、または starttime が変わった）・`persistent`（読めないまま、または starttime が読めず pid の再利用を判別できない。従来どおり記録して観測不能）の 3 つで、`samples.jsonl` の `fd-diag` 記録と
  `verdict.json` の `fd_read_retries`・Step Summary に件数を出す（合否には使わない診断。形式が不正な `fd-diag` は他の記録と同様に観測不能）。
  `fd-diag` の `stop` は読み直しを止めた理由の固定カテゴリ（`read-ok`・`gone`・`reused`・`starttime-unknown`・`other-error`・`attempts`・`pid-budget`・`sample-budget`）で、persistent が予算切れ由来かの切り分けに使う。`verdict.json` の `fd_read_retries.records` は許可キー（`pid`・`outcome`・`attempts`・`elapsed`・`stop`・`first`・`last`）だけに絞る（`first`・`last` の下位キーは `fd_dir_owner`・`state`・`exe`・`stage`〔`listdir`・`readlink`、集合外は `unknown`〕・`errno`〔1〜4095 の整数、それ以外は null〕）（生の記録は `samples.jsonl` に残る）。
  診断値は整数・真偽値・固定カテゴリに限る（`fd_dir_owner`〔self / root / other〕・`state`・`exe` 等。生のパス・uid・名前は出さない）。
- 読み直しの限界（#1493・#1497）: 待ちの予算（pid ごとに 0.1 秒）を超えて続く一時的な状態、および走査の待ちの累計（0.15 秒）を使い切った後の pid は従来どおり観測不能になる。EACCES の原因は未確認の仮説で、
  dumpable でないタスクの `/proc/<pid>/` 配下の所有者が root になる（`fs/proc/base.c` の `task_dump_owner`）ことを疑っている。AppArmor の設定との相関は観測 2 回（fail 1・pass 1）だけで断定しない。
- 限界: サンプル間隔より短命なソケット・root のプロセス（systemd-resolved 等）は帰属できない。隔離下のホストの ns 内の `lo` で閉じる問い合わせは host に届かないため観測対象外。
  `servo_unisolated` には、`render3_egress_required_blocks_direct_websocket` が意図して起動する隔離なしの対照ホストが現れうる。判定はこれを fail にしない（件数の記録のみ）。
  テストのページは IP リテラルで、宛先の DNS を誘発しない（Servo が自発的に出す送信だけを見る）。fd 受け渡しによる netns 越えのソケットは想定外。ubuntu のみ。
  隔離下の pid 全体の観測区間がカナリアの間隔（2 秒）より短いと、区間内のカナリアが無く観測不能になりうる（`render3_egress_*` は 3 件を順に走らせるので通常は十分に長い）。
- 帰属できない DNS・UDP（#1457・2026-11-03 のオーナー判断・案 A）: 合否には使わず、人が判断する。Servo の観測区間（隔離下 pid の first〜last）内にある
  件数を数える区間にだけ両端 0.5 秒の余裕を足す（起動直後・終了直前の送信を漏らさないため。`verdict.json` の `counted_window`・`slack_seconds`、Summary に `counted over [...]` と出す）。陽性対照（カナリア）と最終カナリアの閾値は余裕なしの区間のまま。
  帰属できない DNS・UDP（lo の In/Out で宛先 53 番のスタブ resolver 経由を含む。`count_category()` と同じ対象）の件数と宛先（dst・dport）の上位 10 件、pass の根拠の注記を Summary と `verdict.json`（`unattributed_in_servo_window`・`pass_basis_note`）に出す。
  pass は netns の構造検査と観測範囲だけに基づき、帰属できない通信が Servo のものでないとは言えない。ペイロードは出さず、pcap と変換テキストは削除する（アーティファクトは許可リスト）。
- 初回実測での確認事項（#1473 D。人間）: マージ後の最初の `egress-host` 実測で、`proc-read-error:fd-<pid>` による unobservable が出ないかを確かめる。
  出たら bwrap の子 userns の dumpable 属性を疑い、記録する範囲を見直す（Servo の pid に限る等）。あわせて stop ステップの `wait-final-canary` が実機で効くこと（`note: final canary not seen` が出ないこと。出た場合は `last poll:` の理由を記録する）も確かめる。
  追記（#1493）: 予測していた失敗が run 41819946868（`ubuntu-noaa`）で 1 回観測された（同定済み pid の fd が一時的に読めず unobservable）。切り分けのため `fd-diag` 記録を足した。
  次の実測では、`fd_read_retries` の outcome の内訳と、`first.fd_dir_owner` が `root`（その瞬間 dumpable でない・仮説を支持）か `self`（DAC は通っており ptrace・LSM 側。読み直しでは対処にならない）かを見る。
  間欠的なので 1 回で再現しなければ未確認として残す。
- 自己テスト: `test_host_capture.py`（合成 tcpdump テキスト・合成サンプル。`make check-egress-isolation`）。行形式は tcpdump 4.99.6（SLL2）の実出力に合わせてある。

## AppArmor の制限なしの測定（#1487）

Issue #1457 の残課題「AppArmor の制限が無い環境・6.7 未満のカーネル」のため、xos-measure の suite `egress-host` の
`egress-host-ubuntu` を ubuntu-latest 上の 2 エントリ matrix にした（ジョブ名 `egress-host-ubuntu` / `egress-host-ubuntu-noaa`、artifact 名も同じ）。

- `ubuntu`: 既定のまま（`kernel.apparmor_restrict_unprivileged_userns=1`）。従来の挙動。
- `ubuntu-noaa`: テストの前に `sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0` を実行し、読み直して 0 でなければ fail する
  （ファイルが無い場合も fail。fail-closed）。管理者操作は使い捨てランナー内に限る。

手順（bubblewrap の apt 導入、Servo ホストの release ビルド、`render3_egress_*`、host-capture、`EGRESS-PROCTREE` の集計）と
判定基準（passed 3・VERIFIED 3・Bwrap 2 以上・PROCTREE 3・FAIL 0・host-capture の judge）は両方で同じで、緩めない。
起動: `gh workflow run xos-measure.yml -f suite=egress-host`。Step Summary の `egress-host environment` に、カーネル版（`uname -r`）・
`kernel >= 6.7`・bwrap の版・sysctl の値（ファイルが無ければ `absent`）を出す。

- ubuntu-22.04 は使わない: Servo 0.7.0（servo-host の依存）の freetype-sys 0.23.0 の build.rs が `pkg-config freetype2 >= 24.3.18`
  （freetype 2.12 以上）を要求するが、22.04 の libfreetype-dev は 2.11.1（pkg-config 版 24.1.18）でビルドできない（run 41813316652）。
  依存の変更・Servo の feature 変更・freetype のソースビルドはしない。
- カーネル 6.7 未満は GitHub ホステッドランナーでは測れない: ubuntu-latest のカーネルは 7.0.0-10xx-azure 系
  （run 41813316652・41813309725）。6.7 未満の測定は自前の環境が要り、下の「承認事項」の古いカーネルでの再測定に残る。
- 実測値（ubuntu-noaa の結果）は Step Summary で確かめ、#1457 とここへ転記する（未転記。実測前）。

## 承認事項（この issue では実装しない）

Landlock ルールの適用（`landlock` クレートまたは `unsafe`）・seccomp-bpf・許可リスト付きプロキシ（本番の実装。netns 内の中継の成立性だけは #1431 の proxy-relay で確認済み）・
古いカーネルでの再測定。
（Windows の TCP 経路の試行の観測手段は #1515 で実装済み: TEST-NET-1 宛てと WFP net events。上記。）
（`CheckNetIsolation LoopbackExempt` は #1401 で承認済みの opt-in〔xos-measure の Windows のみ〕として実装済み。Windows の AppContainer ランチャー〔ctypes〕は #1396 でオーナー承認のうえ実装済み。範囲はこのディレクトリの Python ハーネスに限る。）
