---
paths:
  - ".github/workflows/ci.yml"
  - ".github/workflows/servohost-cache-prune.yml"
description: >
  キャッシュ方針（cache は ubuntu だけ・入れる前に効果を測る・key 設計・保存は main のみ・サイズ削減・計測方法・PR での確認・実測）。
  cache を使う workflow（ci.yml・servohost-cache-prune.yml）の編集時に読み込む。github-actions.md から分けた。
---

# GitHub Actions 編集ルール（キャッシュ方針）

`.claude/rules/github-actions.md` の「キャッシュ方針」を分けた。cache を使う workflow（`ci.yml`・`servohost-cache-prune.yml`）の編集時に読み込まれる。ほかの workflow に cache を足すときも本ファイルを読む。runner 方針・必須チェック・発火条件・追加チェックリスト・所要時間の計測は同ファイルを読む。

## キャッシュ方針

GitHub Actions の cache はリポジトリ単位で上限があり、超えると最終アクセスが古いものから追い出される（7 日間アクセスが無いものは削除）。
本リポジトリの上限は **10GB**（Org 設定も 10GB）。Org の Actions 予算は **$0（超過時停止）** のため、10GB を超える上限は使えない（上限を上げると 10GB を超えた時点で cache が読み取り専用になる）。上限・予算の変更はユーザー判断事項。

### cache は ubuntu だけ（2026-12-14。#2031）

- cargo cache を持つのは ubuntu のジョブだけ。macOS・Windows のジョブ（PR では skipped で main・`workflow_dispatch` だけで走る）は cache を持たない。1 世代が 10GB を超え（ルート系 6.63GB + 溜まった servohost 5.14GB）、main の run のたびに何かが追い出されて、PR が使う servohost も消えていたため
- macOS・Windows の cache（計約 4.8GB）は PR に効かず、main でも効果は小さかった（Windows の 3 件は 0〜2 分）。release を別ジョブへ分ける前（#2068 より前）の main の所要時間は、cache を持たない `servo-host-windows`（2447〜3371 秒）が決め、cache なしで最長の `rust-features-macos`（1757 秒）もこれを超えなかった。分けた後の main の push の run 1 件（52075007825。2026-12-27。1 回だけの計測）では、最長のジョブは cache を持たない `servo-host-release-windows`（2191 秒）で、`servo-host-windows` は 1751 秒、`rust-features-macos` は 1741 秒
- 見積もり（圧縮後）: 1 世代 4.93GB（ルート系 R 1.83GB・servohost S 3.10GB）。ルートの lock の交代で新旧が並ぶ山は S + 2R = 6.76GB。古い servohost は main の CI が終わった後に消すため（#2035 で入れる。下記「保存は main のみ」の servohost の例外）、servo-host の lock の交代では CI の run の間だけ 2S + R = 8.03GB、rustc の更新など全 key の交代では 2S + 2R = 9.86GB が並び、消した後は S + 2R 以下に戻る。上限を超えた分は LRU で古い世代から追い出され、新しい世代は残る
- macOS・Windows に cache を戻す・ubuntu に cache 種別を足すときは、定常の山 S + 2R と、交代の間の山 2S + 2R の両方が 10GB に余裕をもって収まるかを見積もる

以下の段落は ubuntu だけにする前の経緯を含む。

目標は「1 世代（全 cache 種別の合計。現状約 6〜7GB）を常時 10GB 以内に収め、追い出されても main の最新 cache に hit し続ける」こと。key 切り替え（`Cargo.lock`・rustc・`-vN` の変更）で新旧 2 世代が並ぶと古い世代が LRU で追い出されるが、新世代が保存された後なのでミスにはならない（2026-10-11 の実測で追い出しによる miss は 0 件。下記「実測」）。毎回読まれる main の最新 cache は LRU で最後まで残るため、この状態を保てていれば上限を上げる必要はない。新しい cache 種別の追加で常時 10GB を超える構成は避ける。ただし Windows の cache 追加（test・features・harness の 3 種）で 1 世代が 10GB に近づく、または超える場合に古い cache が追い出されることは、オーナー判断（2026-10-11）として許容する（追い出されても main の最新 cache が残ればよい）。Windows 3 種のサイズは `workflow_dispatch` の計測で features 912MB・test 500MB・harness 376MB（圧縮後。合計約 1.8GB）で、Linux・macOS の 1 世代（約 7.1GB）と合わせても 10GB 以内に収まる見込み（`windows-latest` の `Windows` が key に入るため Linux・macOS とは別の cache）。2026-10-12 に Windows の features を 3 ジョブへ分割したため、features の cache は 1 個（912MB）から 3 個（`features-default-v1`・`features-engines-v1`・`features-boa-v1`）になる。3 個のサイズは main で `features-default-v1` 491MB・`features-engines-v1` 453MB・`features-boa-v1` 343MB（圧縮後。合計約 1.3GB。2026-10-12 に cache 一覧 API で確認）で、分割前の 912MB から約 0.4GB 増えた。同じ時点で Windows の 5 個（test 502MB・harness 375MB を含む）は合計約 2.2GB、3 OS の全 13 個は合計約 6.3GB で、10GB 以内に収まっている。2026-11-28 時点の main の cache は 14 件・9.92GB（servohost 3.10GB・Linux の features 0.99GB を含む）で上限にほぼ達しているため、同日の ubuntu の features の 3 分割（`rust-features-ubuntu{,-engines,-boa}`）では Windows と違い cache を分けず、3 ジョブで 1 個（`features-v4`）を共有して保存は `rust-features-ubuntu` だけにする。保存する target は既定の組（既定 feature・`[plugin-registry]`・`js-v8` 単独・cli エンジンなし check）の分だけになり（分割前の `features-v3` から `-vN` を上げた）、`-engines`・`-boa` は共有の依存を復元し、それぞれの構成に固有の依存だけをビルドする。分割後の 3 ジョブの所要時間と cache のサイズは main マージ後に計測して本節に記入する。

### 入れる前に効果を測る

- cache を足す・残す前に、ログで効果を確かめる（hit したジョブで依存 crate の `Compiling` が出ないこと、restore にかかった秒数とコールドビルドとの差）。効果が無いものは入れない（例: `cross-target-check` は target を cache しても効果が薄いため registry のみ。後述「サイズ削減」）
- 本リポジトリの cache を使うジョブは GitHub-hosted runner（毎回空の環境）で動く。self-hosted runner ではツールチェーン・`CARGO_HOME`・`CARGO_TARGET_DIR` 等がジョブをまたいで残り、GitHub の cache が復元時間だけかかって無意味になることがある（Org の実例: mirror-ui は pnpm cache の復元に 1 ジョブ平均 75 秒かけて `downloaded 0` だったため撤去。team-hub は `Swatinem/rust-cache` が runner の `CARGO_TARGET_DIR` を保存できず registry しか保存しておらず、後処理が共有 `CARGO_HOME` の crate を消していたため撤去）

### key 設計

- 形式は `rust-<runner.os>-<種別>-vN-<rustc cachekey>-<hashFiles('Cargo.lock')>`（`cross` は registry のみのため rustc を含めない）。restore-keys は `rust-<runner.os>-<種別>-vN-<rustc cachekey>-` までにする（servohost は main では restore-keys を使わない。下記「保存は main のみ」の servohost の例外）
- lockfile は **ルートの `Cargo.lock` だけ** を hash する。`hashFiles('**/Cargo.lock')` は `.agents/skills/**/samples` 等の無関係な lockfile まで拾い、依存が変わらないのに全 cache を作り直す（2026-10-11 に #859 のスキル追加で約 7.1GB の新世代が作られ、旧世代が LRU で追い出された）
- rustc 版（`dtolnay/rust-toolchain` の出力 `cachekey`。step に `id: toolchain` を付ける）を key に含め、restore-keys も同じ rustc に限る。`rust-toolchain.toml` は `stable` 追従のため、含めないと stable 更新後に古い rustc の target を exact hit で復元し続け、再保存もされず依存を毎回ビルドし直す
- key・restore-keys に SHA・run_id・日付などの一意値を入れない（毎回 miss して保存し、cache を食い潰す）
- cache 内容（path・ビルド条件・prune の仕方・`Cargo.toml` の `[profile]`）を変えたら `-vN` を上げる。restore-keys に旧 `-vN` を残さない。key に `Cargo.toml` のハッシュは入らないため、`[profile]` の変更は `-vN` で切り替えないと既存 key に exact hit したまま依存を毎回再ビルドし、再保存もされない（2026-10-11 に `[profile.dev.package."*"]` の追加で test `v5` → `v6`・features / harness `v2` → `v3`。依存のビルドスクリプト・proc-macro が行番号付きに変わり、それらに依存する crate の `-C metadata` も連鎖して変わるため。registry のみの cross は上げない）

### 保存は main のみ

- 復元は `actions/cache/restore`（全イベント）、保存は `actions/cache/save` を `if: ${{ success() && github.ref == 'refs/heads/main' && steps.cache.outputs.cache-hit != 'true' }}` で行う。`actions/cache`（post で自動保存）を Rust の大きな cache に使わない
- PR が保存した cache はその PR（`refs/pull/<n>/merge`）からしか読めず、main の cache と同内容の重複になって main の cache を追い出す。PR は main の cache を読むだけにする
- トレードオフ: `Cargo.lock` を変える PR は、2 回目以降の push でも main の旧 lock の cache から部分復元し、変わった依存だけ毎回ビルドし直す（2026-10-11 の実測では依存が同じ PR の部分復元と exact hit で依存の再コンパイルは 0 件・所要時間差は誤差の範囲）
- 取り消された（タイムアウト・手動の取り消し）main の run は保存しない。新しい key の cache は、その後最初に完走した main の run が保存する（main への push の concurrency は 2026-12-08 から `cancel-in-progress: false` で、新しい push は実行中の run を取り消さない）
- 例外: Servo ホストの cache（`servo-host-ubuntu`。種別 `servohost`）だけは、別 workspace のため `hashFiles('servo-host/Cargo.lock')`（単一ファイルで glob の問題は無い）で hash し、path は `servo-host/target`。ubuntu のみ（`servo-host-macos`・`servo-host-windows` は cache なし）・保存は main のみ・保存前に `scripts/ci-prune-target.sh --workspace-root servo-host` を呼ぶ。release の成果物は `RUNNER_TEMP` に出して cache しない。release ビルドを行う `servo-host-release-{ubuntu,macos,windows}` は cache の復元も保存もしない（ubuntu も。servohost の大半は dev の `servo-host/target` で release は読まず、path が同じでないと復元できないため、crate は毎回取得する。2026-12-27）。圧縮後サイズは 3,112,680,683 B（約 3.1GB。run 38779636655・2026-10-15）。servohost を足した後の 1 世代の合計は 14 件・10,202,200,444 B（約 10.2GB。2026-10-15 に cache 一覧 API で確認）で、上限 10GB にほぼ達している（足す前は約 7.1GB）。同日の時点で現行の key 種別 14 件はすべてそろい、追い出しによる miss は見つかっていない。ただし余裕が無く、cache 種別の追加や key 切り替えで追い出しが始まりうるため、対策（servohost を registry のみにする・`servo-host/target` をさらに prune する等）はオーナー判断の事項とする（#1029）
  - 2026-12-14（#2031）から、main では restore-keys を使わない（PR は部分復元を続ける）。部分復元した target を新しい key で保存し直すと、cargo が古い版の成果物を消さないため `servo-host/Cargo.lock` が変わるたびに溜まり、圧縮後 3.10GB の素の大きさが 5.14GB まで膨らんでいた（run 48717794890）。servo-host の lock が変わった main は cache なしで組み立てる（40〜49 分。`timeout-minutes` 75 の内側）
  - main の古い servohost は、CI（`ci.yml`）が main への push で終わった後に別 workflow の `servohost-cache-prune.yml`（`workflow_run`）が消す（workflow は #2035 で追加する。入るまでは古い servohost は LRU の追い出しか 7 日の失効まで残る）。main（`refs/heads/main`）の cache のうち接頭辞 `rust-Linux-servohost-` で作成が最も新しい 1 件を残し、残りを id で消す。一覧の key がすべて接頭辞で始まることを確かめ、外れた key が 1 件でもあれば何も消さずに失敗する。`actions: write` はこの workflow のジョブだけに付け、`servo-host-ubuntu` は `contents: read` のまま（`actions: write` はリポジトリの全 cache を消せ、`ci.yml` のジョブに付けると同じリポジトリの PR のコードもその権限で動くため）。`workflow_run` は既定ブランチの定義で動き、checkout もしないので、PR のコードはこの権限で動かない。ジョブを `ci.yml` に足さないのは、非 required の補助ジョブを足さない方針（`github-actions.md` の「必須チェックとジョブ名」）のため。削除が保存の後になるので、servo-host の lock の交代では CI の run の間だけ新旧の servohost が並ぶ（山は上記「cache は ubuntu だけ」）。判断は #2031（2026-12-14。課金なし・検査を減らさずに山を 10GB 以内に収める手として選んだ）
- 例外: `rust-lint` の cargo-deny 導入 cache（約 5MB・版のみの key で作り直しが起きない）は `actions/cache` のままでよい

### Windows に cache があった頃の経緯

[ci](./ci.md)「3 OS CI」から移した。Windows は prune が「想定外の crate / target 名」で fail したため除外していたが、Windows の jq の CRLF 出力が原因と推定し、`scripts/ci-prune-target.sh` で CR を落とす形に直して cache を入れた（修正後に Windows で prune が通ることを `workflow_dispatch` で確認した。原因は jq の CRLF 出力と推定で、CRLF 出力自体は直接観測していない。Windows ジョブの timeout は cache 導入後も変えない）。`scripts/ci-prune-target.sh --self-test`（CRLF の jq と Windows の成果物名を Linux 上で模擬。`make check-ci-changes` に含む）で回帰を防ぐ（`--workspace-root` 指定で別 workspace の成果物だけを prune し、cwd 側の `target` が不変なことも検証する）。

### サイズ削減

- `target` は保存前に `scripts/ci-prune-target.sh` で workspace メンバーの成果物を除く（依存 crate の成果物だけ残す）。同スクリプトは最後に cache 対象の展開後サイズ（`du -sh`）を出す
- Rust ジョブ（Windows を含む 3 OS）は `CARGO_INCREMENTAL=0` と `CARGO_PROFILE_DEV_DEBUG=line-tables-only`（workspace メンバーを含む全体の debuginfo を行番号のみにする。release・bench には影響しない）。依存 crate は `Cargo.toml` の `[profile.dev.package."*"]` でも同じ値に固定済み（ローカル開発と共用）で衝突しないが、メンバーまで行番号のみにするのは env だけのため env は維持する。Windows ではこれに加えて PDB 生成・リンク時間の短縮にもなる（効果は `workflow_dispatch` で計測する）
- target を cache しても効果が無いジョブは registry のみにする（`cross-target-check`：v8 の prebuilt がターゲットごとに約 150MB あり、check のみで再ビルドが速いため）
- 新しい cache を足す前に、既存の ubuntu の cache 種別（test・features・harness・servohost・cross）と共有できないかを確認し、足す場合は上記「cache は ubuntu だけ」の山が 10GB に収まるかを見積もる（Windows の 3 種を追い出し許容のオーナー判断で入れ、#2031 で外した経緯は上記「cache は ubuntu だけ」の後の段落）

### 計測方法

```bash
gh api repos/Fandhe-AI/fandhe-browser/actions/cache/usage                       # 合計サイズ・件数
gh cache list -R Fandhe-AI/fandhe-browser -L 100                                # key・サイズ・ref の一覧
gh api --paginate "repos/Fandhe-AI/fandhe-browser/actions/caches?per_page=100" \
  --jq '.actions_caches[]|[.key,.size_in_bytes,.ref,.created_at,.last_accessed_at]|@tsv'
gh run view <run-id> --log | grep -E "Cache restored from key|Cache not found|Cache saved with key|Cache Size|cache size \(uncompressed\)" -A4
gh cache delete <id> -R Fandhe-AI/fandhe-browser                                # 不要になった cache の削除
```

- exact hit は `Cache restored from key: <primary key>`（save step は skipped）、部分復元は restore-keys 側の key、miss は `Cache not found`
- 追い出しの有無は cache 一覧で「7 日以内に作られた main の key が消えているか」と、miss の key が以前存在したかで判定する
- 効いているかは、hit したジョブのログで依存 crate の `Compiling` が出ていないこと（workspace メンバーのみ）で確認する
- cache は全 PR・main で共有する状態のため、`gh cache delete` は一覧で対象（key・ref・最終アクセス）を確認してから行う

### PR での確認

ワークフローの cache を追加・変更する PR では、次を確認したことを PR 本文に書く。

- 効果を測った（上記「入れる前に効果を測る」。restore 秒数・依存の再ビルド有無）
- 保存は main への push のみ（PR は restore だけ）
- key はルートの `Cargo.lock` と rustc 版から作り、SHA・run_id 等の一意値を含まない。restore-keys で部分復元できる
- 1 世代の合計サイズ（1 件のサイズ × 種別 × OS）を見積もり、10GB に余裕をもって収まる

### 実測（2026-10-11）

| 項目 | 変更前 |
| ---- | ------ |
| 1 世代の内訳（圧縮後） | Linux: test 1.63GB・features 1.29GB・harness 0.49GB・cross 0.07GB／macOS: test 1.52GB・features 1.32GB・harness 0.49GB（計約 7.1GB）＋ cargo-deny 5MB |
| 使用量 | 最大 12.3GB（2 世代）→ LRU 追い出し後 9.3GB・9 件 |
| ヒット率（CI 52 run・restore 301 件） | exact 約 279 件・部分復元 約 20 件（世代交代直後）・miss 2 件（key 種別の新設時のみ）。追い出しによる miss は 0 件（旧世代は追い出されたが、新世代の作成後だった） |
| 無駄な保存 | `**/Cargo.lock` による無関係な世代交代 1 回（約 7.1GB）、PR scope の保存 4 件（約 3.5GB。main の保存前に始まった PR の重複を含む） |

| 項目 | 変更後（PR #865 の CI。いずれも cache なしのコールドビルド） |
| ---- | ------ |
| key | `rust-Linux-test-v5-20260928b940-1e44cdd8…`（rustc 1.99.0 + ルート `Cargo.lock`。`.agents` のサンプルを拾っていた旧 key の hash `68f04b0b…` から、依存不変の本来の hash に戻った） |
| target の展開後サイズ（debuginfo 既定 → `line-tables-only`） | test 2.3G → 2.0G・features 5.7G → 4.5G・harness 1.8G → 1.6G（registry 約 90MB は共通） |
| コールドビルドの所要時間（既定 → `line-tables-only`） | rust-test-ubuntu 550 → 506 秒・rust-features-ubuntu 1201 → 901 秒・harness-ubuntu 113 → 118 秒（cache hit 時は従来それぞれ約 430・700・85 秒） |
| PR の保存 | なし（save step は skipped） |

圧縮後の世代サイズと main での exact hit は main マージ後に cache 一覧で確認する（#865 マージ後の 2026-10-11 時点の使用量は 2.67GB・8 件）。
