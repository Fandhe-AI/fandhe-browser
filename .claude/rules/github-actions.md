---
paths:
  - ".github/workflows/**"
  - ".github/actions/**"
description: >
  GitHub Actions のワークフローを追加・変更する際の方針。runner（public リポジトリ）、必須チェックと
  ジョブ名、発火条件・concurrency・paths の扱い、新規ジョブ追加チェックリスト、キャッシュ方針（上限・key 設計・保存条件）、
  所要時間の計測方法と棚卸し結果を規定する。
---

# GitHub Actions 編集ルール

ジョブ構成・3 OS の実行時機・docs-only 判定の詳細は [ci](./ci.md)、ローカルのコマンド定義は [makefile](./makefile.md)、
lefthook との重複回避は [git-hooks](./git-hooks.md) を参照する。本ファイルは「追加・変更時に守ること」を扱う。

## runner 方針

- 本リポジトリは **public**。runner は GitHub-hosted（`ubuntu-latest`・`macos-latest`・`windows-latest`）を使う。軽量の job だけは下記の別枠で `gha-light-public` も可
- public リポジトリで self-hosted runner を使うと、fork PR 経由で任意コードが実行されるリスクがある。新規に使わない（下記の review ジョブの例外と、軽量の job の `gha-light-public` の別枠を除く）
- 現在 self-hosted を使う箇所は `ai-review.yml` が呼ぶ reusable workflow（`ai-review-multi.yml`）の review ジョブ（provider: codex・antigravity・local LLM）のみ。provider ごとの専用 runner（非 root・sudo なし・docker.sock なし・PAT なし・1 ランナー 1 provider。ラベルは provider 名、local LLM は `llm`）で、資格情報を扱うため例外とする（組織承認済み。codex は 2026-08-07、antigravity は 2026-12-05、local LLM は 2026-12-06）。fork PR は reusable workflow 側が fail-closed で拒否する。適用条件・例外が及ばない範囲は Fandhe-AI/actions の `ai-review/docs/runner-exception.md` に従い、ここへ書き写さない。この self-hosted の例外は review ジョブに閉じる。`preflight`・`post_feedback`・集約の `ai-review-gate` は、この例外の対象ではなく、既定ではホステッド（wrapper の `post-feedback-runner: ubuntu-latest`）で動かす。別枠の限定的な許可として、この 3 ジョブに限り wrapper の `post-feedback-runner: gha-light-public`（preflight と post_feedback）と `gate-runner: gha-light-public`（gate）で、資格情報を持たない軽量のセルフホストランナーの public 用（light-public）へ載せてよい（組織承認済み 2026-12-09。条件は Fandhe-AI/actions の `docs/runner-policy.md` §3 に従い、ここへ書き写さない）。wrapper に書く runner 宣言はこの 2 つの値だけで、wrapper に `runs-on`・`runner`・`runner-label` など他の runner 宣言を足さない（組織 runner 方針: 同 `docs/runner-policy.md`）。review ジョブの例外・上記の wrapper の別枠とは別の限定的な許可として、軽量の job（条件は同 `docs/runner-policy.md` §3 に従い、ここへ書き写さない。要点: ビルド・テスト・Docker・sudo・apt を使わず、`GITHUB_TOKEN` 以外の secrets を受け取らず、影響の大きい書き込みをしない）の `runs-on` は、単独のラベル `runs-on: gha-light-public` と書いて、資格情報を持たない軽量のセルフホストランナーの public 用（light-public）へ載せてよい（組織承認済み 2026-12-10）。`self-hosted` などほかのセルフホストのラベル・配列（`[self-hosted, gha-light-public]`）は従来どおり禁止
- macOS・Windows は OS 固有の挙動を検証するための例外（`ci.yml` の `*-macos`・`*-windows`・`bench-competitor.yml`・手動計測専用の `xos-measure.yml`）。PR ではすべて skipped（main への push・`workflow_dispatch` だけで実行。2026-12-08 の利用者の決定）。macOS・Windows のジョブを PR で走らせると、枠待ちで CI が詰まりマージできない PR が出るため避ける

## 必須チェックとジョブ名

- ruleset `main-protection` の required status checks（2026-12-07 時点）: `changes`・`lint-docs`・`rust-lint`・`rust-test-{ubuntu,macos,windows}`・`rust-test-ubuntu-engines`・`rust-features-{ubuntu,macos}`・`rust-features-ubuntu-{engines,boa}`・`rust-features-windows-{default,engines,boa}`・`harness-{ubuntu,macos,windows}`・`servo-host-{ubuntu,macos,windows}`・`cross-target-check`・`ai-review / ai-review-gate`。計 22 件（`{...}` は展開して数える。うち `ci.yml` が 21 件。`ai-review / ai-review-gate` は GitHub Actions〔integration_id 15368〕に束縛した ai-review の集約ジョブ 1 本で、`ai-review.yml` が呼ぶ `ai-review-multi.yml` の中にある。2026-12-07 に ruleset を確認）。以下は経緯で、`ai-review.yml` を multi へ切り替える前の数（`codex / preflight`・`codex / review`・`codex / post_feedback` の 3 件を含む計 25 件）で書いた箇所がある。`servo-host-ubuntu`（#995）と `servo-host-macos`・`servo-host-windows`（#999。main・`workflow_dispatch` のみで PR は skipped）の ruleset への登録は各ジョブのマージ時にオーナーが行う（登録まで自動マージが止まるのは想定内）。`rust-features-windows` の 3 分割（2026-10-12）で 1 件 → 3 件に差し替える。`rust-features-ubuntu` の 3 分割（下記の例外 1。オーナー判断 2026-11-28）で `rust-features-ubuntu-engines`・`rust-features-ubuntu-boa` の 2 件を足す（追加後に計 25 件・うち `ci.yml` が 21 件。追加前は 23 件・うち `ci.yml` が 19 件。いずれも `windows-servo-prereqs` を含む当時の数。`rust-features-ubuntu` は既存の名前のまま残す。2 件は分割の PR〔#1764〕のマージ直後の 2026-11-28 に追加した）。`windows-servo-prereqs` は廃止し（下記の例外 2。オーナー判断 2026-11-30。[ci](./ci.md)「ジョブ構成と required checks」）、ジョブを消す PR（#1778）のマージの直前に外した（外す前は計 25 件・うち `ci.yml` が 21 件。外した後は 24 件・うち `ci.yml` が 20 件）。`rust-test-ubuntu` の 2 分割（下記の例外 3。オーナー判断 2026-11-30）で `rust-test-ubuntu-engines` の 1 件を足した（追加前は 24 件・うち `ci.yml` が 20 件、追加後が上記の 25 件・うち `ci.yml` が 21 件。`rust-test-ubuntu` は既存の名前のまま残す。分割の PR〔#1796〕のマージの後、2026-11-30 に追加した）。branch protection（旧方式）は未設定
- 集約ジョブ（`ci-complete` 等）は無い。出る check-run をすべて required にする構成のため、**ジョブ名・`name:` を変える／ジョブを足す／消すときは ruleset の required checks を同時に更新する**（ユーザー判断事項。Claude は ruleset を変更しない。例外は次の 3 件だけで、いずれも実施済み）
  - 例外 1（オーナー判断 2026-11-28。組織の CI 方針 Fandhe-AI/actions#227。実施済み）: `ci.yml` の `rust-features-ubuntu` を Windows と同じ feature 構成の組で 3 ジョブ（`rust-features-ubuntu`〔既存の名前のまま〕・`rust-features-ubuntu-engines`・`rust-features-ubuntu-boa`）に分ける変更（#1764）に限り、足した 2 つの context `rust-features-ubuntu-engines`・`rust-features-ubuntu-boa` を、その変更のマージ直後（2026-11-28）にエージェント（Claude）が ruleset `main-protection` の required status checks に追加した。追加は既存の `ci.yml` の context と同じ `integration_id`（GitHub Actions・15368）で行い、追加の前に分割のマージ commit の main への push の CI で 2 件の check-run が success であることを確かめた。追加したのはこの 2 件だけで、ほかの context の削除・改名、strict・bypass など ruleset のほかの設定は変えていない（追加後の required は `windows-servo-prereqs` を含む当時の数で 25 件、strict は無効・bypass は 0 件のまま）。この例外はこの 2 件の追加だけに使い終えており、これ以外の required checks の変更・ジョブの追加と改名は、従来どおりユーザー判断事項で、Claude は ruleset を変更しない
  - 例外 2（オーナー判断 2026-11-30。実施済み）: `ci.yml` から `windows-servo-prereqs` を消す変更（同じ 5 つの前提検証のステップを `servo-host-windows` が持つため。[ci](./ci.md)「ジョブ構成と required checks」）に限り、その context `windows-servo-prereqs` を、その変更の PR（#1778）のマージの直前にエージェント（Claude）が ruleset `main-protection` の required status checks から外した。外したのはこの 1 件だけで、ほかの context の追加・削除・改名、strict・bypass など ruleset のほかの設定は変えていない（外した後の required は 24 件、strict は無効・bypass は 0 件のまま）。この例外はこの 1 件の削除だけに使い終えており、これ以外の required checks の変更・ジョブの削除は、従来どおりユーザー判断事項で、Claude は ruleset を変更しない
  - 例外 3（オーナー判断 2026-11-30。組織の CI 方針 Fandhe-AI/actions#227。実施済み）: `ci.yml` の `rust-test-ubuntu` の `cargo test --workspace --all-features` を 2 ジョブ（`rust-test-ubuntu`〔既存の名前のまま。clippy・lib・bin・doc test と、JS エンジン別でない結合テスト〕・`rust-test-ubuntu-engines`〔名前が `_boa`・`_v8` で終わるか `boa_`・`v8_` で始まる結合テスト〕）に分ける変更（#1796）に限り、足した 1 つの context `rust-test-ubuntu-engines` を、その変更のマージの後（2026-11-30）にエージェント（Claude）が ruleset `main-protection` の required status checks に追加した。追加の前に、分割のマージ commit の main への push の CI で `rust-test-ubuntu-engines` の check-run が success（GitHub Actions・15368）であることを確かめ、追加の後に取り直した ruleset と保存した値の差分が 1 件の追加だけで、required が 25 件、strict は無効・bypass は 0 件のままであることを確かめた。この例外はこの 1 件の追加だけに使い終えている。以下は当時の手順の記録で、同じ手順で別の context を足してよいという許可ではない。追加は既存の `ci.yml` の context と同じ `integration_id`（GitHub Actions・15368）で、追加だけ（ほかの context の削除・改名、strict・bypass など ruleset のほかの設定は変えない。追加後の required は 25 件、strict は無効・bypass は 0 件のまま）。手順: (1) 更新の直前に現行の ruleset を保存する（更新は ruleset 全体を置き換えるため、保存した値の required の配列に 1 件を足しただけのものを送る） (2) 追加の前に、分割のマージ commit（取り消されたときは後続の commit）の main への push の CI で `rust-test-ubuntu-engines` の check-run が success であることを確かめる (3) 更新後に取り直し、保存した ruleset との差分が 1 件の追加だけであることを機械的に比べて確かめる (4) 想定外の差分は元に戻してユーザーへ報告し、追加できなかったときもすぐ報告する。main の CI で `rust-test-ubuntu-engines` が success にならず、その日のうちに直せないときは、ユーザーへ報告したうえで分割の PR を revert して 1 ジョブに戻す（非 required の期間を残さない）。これ以外の required checks の変更・ジョブの追加と改名は、従来どおりユーザー判断事項で、Claude は ruleset を変更しない
- **ai-review の必須は集約ジョブ `ai-review / ai-review-gate`（integration_id 15368）1 本だけ**（オーナー決定 2026-12-06・12-07）。provider ごとの `ai-review / codex / *`・`ai-review / antigravity / *`・`ai-review / local-llm / *` は必須に入れない（provider の追加・削除は `Fandhe-AI/actions` 側の変更だけで起き、列挙すると追随のたびに ruleset の PUT が要るため。gate は codex・antigravity が通り、かつ local LLM が最後まで完走して P0/P1 を出していないときに成功する。local LLM が時間切れ・接続不可・失敗・取り消し等で完走しなかったときは「未実施」として通す）。「出る check-run をすべて required にする」前項の規則は、`ci.yml` と、`ai-review.yml` では gate に当てはまり、この provider 別だけが例外。autoMerge の G0（implement-issue-tree）は PR HEAD の全 check-run が required であることを要求するが、provider 別は implement-issue-tree の args `coveredChecks` で「gate が代表するチェック」として宣言し、G0 の判定から外す（Fandhe-AI/agent-cli-skills#1126）。それ以外のジョブを `coveredChecks` で外さない
  - autoMerge で実行するときの宣言: `"externalChecks": []` と `"coveredChecks": [{"gate": {"app": "github-actions", "context": "ai-review / ai-review-gate"}, "covers": ["ai-review / codex / *", "ai-review / antigravity / *", "ai-review / local-llm / *"]}]`（`externalChecks` は ruleset の required のうち integration_id が 15368 以外の context。現在は無い。外部 App を足したらこの宣言にも足す）
  - 除外が効く条件: gate が required に App ID 束縛で載り、HEAD で success し、PR が `.github` を変えていないとき。どれかを満たさなければ従来どおり辞退する（fail-closed）。宣言の無い実行と、`coveredChecks` を持たない版の implement-issue-tree（スキルは `update-external.yml` の「エージェントスキルを最新に更新」PR で入る）でも止まる
  - 除外の根拠は人の判断: gate（`ai-review-multi.yml@latest` の中）は codex・antigravity を `needs` で集約し、local LLM（`ai-review / local-llm / *`）は `needs` に入れず、gate のステップが同じ run の local LLM の結果（総括レビュー末尾の隠しマーカー）を最大 30 分待って読む。local LLM が完走して P0/P1 を出したときだけ gate を落とし、それ以外（時間切れ・失敗・取り消し・skipped・結果が読めない・codex と antigravity の終了後 30 分以内に結果が出ない）は未実施として通すため、`ai-review / local-llm / *` 自体は required にせず gate が代表する。gate の `needs` の中身は呼び出し先の版で変わり、G0 は検出できない。その変更は Fandhe-AI/actions 側のレビューと `multi-gate.test.mjs` で扱う
- required にするジョブでは matrix・reusable workflow 呼び出し（`caller / callee` 形式の名前）を使わない（skipped の matrix は展開されず check 名が変わる）。例外は ai-review の集約ジョブ `ai-review / ai-review-gate` 1 本（上記。`ai-review.yml` は fork PR では呼び出しごと skipped になり gate は報告されず、fork PR はマージできない）
- 非 required の補助ジョブを `ci.yml` に足さない。上記の例外 1 の 2 ジョブ（`rust-features-ubuntu-engines`・`rust-features-ubuntu-boa`）は補助ジョブではなく、分割の PR（#1764）のマージ直後に required へ追加済みのジョブ。例外 3 の `rust-test-ubuntu-engines` も補助ジョブではなく、分割の PR（#1796）のマージの後に required へ追加済みのジョブ（マージから追加までの間だけ非 required だった。分割の PR は head SHA で success を確かめて手動でマージし、追加までの間にほかの PR はマージしていない）。それ以外の非 required のジョブを `ci.yml` に足す変更は、従来どおり指摘の対象

## 発火条件

- `ci.yml` は `pull_request` と `push`（`main` のみ）と `workflow_dispatch`。push を default ブランチに限り、同一コミットの二重実行を避ける
- `concurrency` は PR 単位で `cancel-in-progress: true`（`ci.yml`・`ai-review.yml`）。`ci.yml` の main への push は 1 つの group（`ci-CI-refs/heads/main`）で `cancel-in-progress: false`（実行 1 本＋最新 1 本の待ち。連続マージでも実行中の commit の 3 OS の結果を残す。2026-12-08 の利用者の決定）、`workflow_dispatch` は run ごとに一意の group で取り消さない（push と同じ group にすると、手動実行と main の push の run が互いに取り消し合う。詳細は [ci](./ci.md)「3 OS CI」）。release・定期実行・update-external のように途中キャンセルが危険なものは `false`
- **required check を含む workflow に workflow 単位の `paths` / `paths-ignore` を付けない**（フィルタで起動しないと check が pending のままマージ不能になる）。変更検知はジョブ内（`changes` ジョブ + `scripts/ci-changes.sh`）で行い、下流ジョブの skipped は required を満たす
- draft PR のスキップは現状行っていない。導入する場合は `ready_for_review` も `pull_request.types` に含め、required の `changes` が skipped にならないかを確認する
- `xos-measure.yml` は `workflow_dispatch` のみ（人間担当の計測 TASK-49・TASK-59 を 3 OS の GitHub ホステッドランナーで実行する手動専用。required に含めず、PR・push・schedule では動かさない。非 required の補助ジョブを `ci.yml` に足せないための別 workflow。詳細は [ci](./ci.md)「手動計測 workflow」）
- schedule: `update-external.yml` は毎日 1 回（約 2 分）、`bench-competitor.yml` は毎週月曜 1 回（3 OS）。頻度を上げない。`ci.yml` に `schedule` を足さない（全ジョブが cron で走る）
- `main-red-notify.yml` は `workflow_run`（`CI` の `completed`・`branches: [main]`）のみ。ジョブの `if` で `ci.yml` の workflow ID・`push`・`main`・同じリポジトリに限り、main の CI の最新の push の run が success 以外なら Issue を起票し、success で close する（Fandhe-AI/actions の `main-red-issue`）。`workflow_run` は既定ブランチの定義で動き check-run も PR の HEAD に付かないため、required に含めず ruleset の更新も要らない。`concurrency` は付けない（完了通知を取りこぼすため）。`ci.yml` の `name:` や workflow ID が変わったら `workflows:`・`if`・`workflow-id`・`workflow-name` を同時に直す（詳細は [ci](./ci.md)「main の CI の失敗通知」）
- `servohost-cache-prune.yml`（#2035 で追加する）は `workflow_run`（`CI` の `completed`・`branches: [main]`）のみで、ジョブの `if` は `main-red-notify.yml` と同じ。main の古い servohost の cache を消す（後述「キャッシュ方針」の servohost の例外）。`actions: write` を持つため、runner は GitHub ホステッドの `ubuntu-latest`（`gh` 入り）にし、checkout しない。required に含めない

## 新規ジョブ・ワークフロー追加チェックリスト

1. 既存ワークフローへのジョブ追加を優先する（ワークフロー数を増やさない）。ただし required 化が要るため ruleset 更新が前提（更新はユーザー判断事項で、Claude は ruleset を変更しない。上記「必須チェックとジョブ名」の例外は 3 件とも実施済み。required への追加は、先に登録すると、そのジョブを持たない open PR で required が pending のまま残るため、マージの後に行い、open PR は main を取り込んだ push で新しいジョブを報告する）。required にしない用途（手動計測の `xos-measure.yml`・失敗通知の `main-red-notify.yml`・古い servohost の削除の `servohost-cache-prune.yml`〔#2035 で追加する〕）は、`ci.yml` に非 required の補助ジョブを足さないため別 workflow にする
2. 不要な `needs` を作らない。`changes` への依存のみとし、直列チェーンにしない。PR のクリティカルパスは `rust-features-ubuntu{,-engines,-boa}`（`rust-test-ubuntu` の 2 分割〔#1796〕の PR の run で最長は `rust-features-ubuntu-boa` 533 秒。分割後の PR の run は 1 件だけで、件数を増やして見直す）。分割前の最長は `rust-test-ubuntu`（504〜707 秒。3 分割後の 2026-11-28〜30 の `rust=true` で成功した PR の run 20 件で、20 件中 18 件の最長。`cargo test` のステップは 2026-11-28〜30 の `rust-test-ubuntu` が成功した PR の run 31 件で 461〜666 秒で、うちテストのビルドが約 80 秒、残りは 1 本ずつ直列に走るテストのバイナリの実行）で、分割後は同じ PR の run で `rust-test-ubuntu` 437 秒（clippy 20・ビルド 81・テスト 312）・`rust-test-ubuntu-engines` 314 秒（ビルド 82・テスト 203）。3 分割した `rust-features-ubuntu{,-engines,-boa}` は同じ 20 件で 348〜609 秒（分割前の `rust-features-ubuntu` は 868〜1226 秒で最長だった。2026-11-28 時点の直近の成功した PR 8 件）
3. 各ステップは `if: ${{ !cancelled() }}` で独立に走らせ、1 回の実行で全指摘を得る（既存方針）
4. 検査コマンドは `make <target>` か `scripts/*.sh` を呼ぶ。CI 独自にロジックを書かない（ツール版は `scripts/versions.sh`）
5. checkout は `persist-credentials: false`。`fetch-depth: 0` は差分・commit 範囲が要る `changes`・`lint-docs` のみ
6. ubuntu の Rust ジョブは `actions/cache/restore` + `actions/cache/save`（保存は main のみ。`target` は `scripts/ci-prune-target.sh` で workspace 成果物を除いてから保存。macOS・Windows のジョブは cache なし〔後述「キャッシュ方針」の「cache は ubuntu だけ」。#2031〕。prune は save と同じ条件〔main かつ exact hit でない〕のときだけ走らせ、PR と exact hit の main では省く）と `CARGO_INCREMENTAL=0`・`CARGO_PROFILE_DEV_DEBUG=line-tables-only`（3 OS 共通）。key・保存条件は後述「キャッシュ方針」に従う
7. action はコミット SHA で固定し（`# vX.Y.Z` コメント付き）、新規 action は安易に追加しない（cache は `actions/cache`〔`/restore`・`/save` を含む〕、toolchain は `dtolnay/rust-toolchain` のみ）。`permissions` は最小権限で明示し、`timeout-minutes` を必ず設定する
8. `run:` に `${{ }}` を直接埋め込まず `env:` 経由で渡す。secrets を PR ログへ出さない
9. lefthook と同じ検査を CI に足さない／CI にある検査をフックに足さない（[git-hooks](./git-hooks.md)）
10. 所要時間の目安: PR の `ci.yml` 全体は約 11 分以内、`lint-docs`・`changes`・`rust-lint` は 30 秒未満。超える見込みなら PR 本文に理由を書く

## キャッシュ方針

GitHub Actions の cache はリポジトリ単位で上限があり、超えると最終アクセスが古いものから追い出される（7 日間アクセスが無いものは削除）。
本リポジトリの上限は **10GB**（Org 設定も 10GB）。Org の Actions 予算は **$0（超過時停止）** のため、10GB を超える上限は使えない（上限を上げると 10GB を超えた時点で cache が読み取り専用になる）。上限・予算の変更はユーザー判断事項。

### cache は ubuntu だけ（2026-12-14。#2031）

- cargo cache を持つのは ubuntu のジョブだけ。macOS・Windows のジョブ（PR では skipped で main・`workflow_dispatch` だけで走る）は cache を持たない。1 世代が 10GB を超え（ルート系 6.63GB + 溜まった servohost 5.14GB）、main の run のたびに何かが追い出されて、PR が使う servohost も消えていたため
- macOS・Windows の cache（計約 4.8GB）は PR に効かず、main でも効果は小さかった（Windows の 3 件は 0〜2 分）。main の所要時間は cache を持たない `servo-host-windows`（2447〜3371 秒）が決める。cache なしで最長の `rust-features-macos`（1757 秒）もこれを超えない
- 見積もり（圧縮後）: 1 世代 4.93GB（ルート系 R 1.83GB・servohost S 3.10GB）。ルートの lock の交代で新旧が並ぶ山は S + 2R = 6.76GB。古い servohost は main の CI が終わった後に消すため（#2035 で入れる。下記「保存は main のみ」の servohost の例外）、servo-host の lock の交代では CI の run の間だけ 2S + R = 8.03GB、rustc の更新など全 key の交代では 2S + 2R = 9.86GB が並び、消した後は S + 2R 以下に戻る。上限を超えた分は LRU で古い世代から追い出され、新しい世代は残る
- macOS・Windows に cache を戻す・ubuntu に cache 種別を足すときは、上の山（S + 2R）が 10GB に余裕をもって収まるかを見積もる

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
- 例外: Servo ホストの cache（`servo-host-ubuntu`。種別 `servohost`）だけは、別 workspace のため `hashFiles('servo-host/Cargo.lock')`（単一ファイルで glob の問題は無い）で hash し、path は `servo-host/target`。ubuntu のみ（`servo-host-macos`・`servo-host-windows` は cache なし）・保存は main のみ・保存前に `scripts/ci-prune-target.sh --workspace-root servo-host` を呼ぶ。release の成果物は `RUNNER_TEMP` に出して cache しない。圧縮後サイズは 3,112,680,683 B（約 3.1GB。run 38779636655・2026-10-15）。servohost を足した後の 1 世代の合計は 14 件・10,202,200,444 B（約 10.2GB。2026-10-15 に cache 一覧 API で確認）で、上限 10GB にほぼ達している（足す前は約 7.1GB）。同日の時点で現行の key 種別 14 件はすべてそろい、追い出しによる miss は見つかっていない。ただし余裕が無く、cache 種別の追加や key 切り替えで追い出しが始まりうるため、対策（servohost を registry のみにする・`servo-host/target` をさらに prune する等）はオーナー判断の事項とする（#1029）
  - 2026-12-14（#2031）から、main では restore-keys を使わない（PR は部分復元を続ける）。部分復元した target を新しい key で保存し直すと、cargo が古い版の成果物を消さないため `servo-host/Cargo.lock` が変わるたびに溜まり、圧縮後 3.10GB の素の大きさが 5.14GB まで膨らんでいた（run 48717794890）。servo-host の lock が変わった main は cache なしで組み立てる（40〜49 分。`timeout-minutes` 75 の内側）
  - main の古い servohost は、CI（`ci.yml`）が main への push で終わった後に別 workflow の `servohost-cache-prune.yml`（`workflow_run`）が消す（workflow は #2035 で追加する。入るまでは古い servohost は LRU の追い出しか 7 日の失効まで残る）。main（`refs/heads/main`）の cache のうち接頭辞 `rust-Linux-servohost-` で作成が最も新しい 1 件を残し、残りを id で消す。一覧の key がすべて接頭辞で始まることを確かめ、外れた key が 1 件でもあれば何も消さずに失敗する。`actions: write` はこの workflow のジョブだけに付け、`servo-host-ubuntu` は `contents: read` のまま（`actions: write` はリポジトリの全 cache を消せ、`ci.yml` のジョブに付けると同じリポジトリの PR のコードもその権限で動くため）。`workflow_run` は既定ブランチの定義で動き、checkout もしないので、PR のコードはこの権限で動かない。ジョブを `ci.yml` に足さないのは、非 required の補助ジョブを足さない方針（「必須チェックとジョブ名」）のため。削除が保存の後になるので、servo-host の lock の交代では CI の run の間だけ新旧の servohost が並ぶ（山は上記「cache は ubuntu だけ」）。判断は #2031（2026-12-14。課金なし・検査を減らさずに山を 10GB 以内に収める手として選んだ）
- 例外: `rust-lint` の cargo-deny 導入 cache（約 5MB・版のみの key で作り直しが起きない）は `actions/cache` のままでよい

### サイズ削減

- `target` は保存前に `scripts/ci-prune-target.sh` で workspace メンバーの成果物を除く（依存 crate の成果物だけ残す）。同スクリプトは最後に cache 対象の展開後サイズ（`du -sh`）を出す
- Rust ジョブ（Windows を含む 3 OS）は `CARGO_INCREMENTAL=0` と `CARGO_PROFILE_DEV_DEBUG=line-tables-only`（workspace メンバーを含む全体の debuginfo を行番号のみにする。release・bench には影響しない）。依存 crate は `Cargo.toml` の `[profile.dev.package."*"]` でも同じ値に固定済み（ローカル開発と共用）で衝突しないが、メンバーまで行番号のみにするのは env だけのため env は維持する。Windows ではこれに加えて PDB 生成・リンク時間の短縮にもなる（効果は `workflow_dispatch` で計測する）
- target を cache しても効果が無いジョブは registry のみにする（`cross-target-check`：v8 の prebuilt がターゲットごとに約 150MB あり、check のみで再ビルドが速いため）
- 新しい cache を足す前に、既存の cache 種別（test・features・harness・cross）と共有できないかを確認し、足す場合は 1 世代の合計が上記の目標に収まるかを見積もる（Windows の 3 種は追い出し許容のオーナー判断のうえ導入した。サイズは上記「cache 予算」の通り）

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

## 計測方法

```bash
gh run list --workflow ci.yml --limit 30 --json databaseId,conclusion,createdAt,updatedAt,event
gh run view <run-id> --json jobs --jq '.jobs[]|[.name,.conclusion,.startedAt,.completedAt]|@tsv'
gh api repos/Fandhe-AI/fandhe-browser/actions/runs/<run-id>/jobs --paginate   # ステップ単位
```

## 棚卸し結果（2026-10-11 計測。`ci.yml` の 2 行は 2026-11-28 に再計測）

| ワークフロー | トリガー | 実測 | 備考 |
| ------------ | -------- | ---- | ---- |
| `ci.yml`（PR） | pull_request | 2026-11-21〜28: 中央値 15.1 分・p90 20.5 分（成功 224 件）。2026-10-11: 中央値 11.0 分・最大 12.5 分（20 件） | 2026-11-28 の直近の成功 8 件のジョブ別: `rust-features-ubuntu` 868〜1226 秒（最長。うち `[default] cargo test（既定 feature）` 280〜390 秒・`core 両エンジン同梱` 166〜236 秒・`core js-boa` 130〜204 秒・`ai 登録機構 off` 88〜148 秒）、`rust-test-ubuntu` 496〜702 秒、`harness-ubuntu` 283〜381 秒、`servo-host-ubuntu` 193〜243 秒、`cross-target-check` 95〜138 秒、docs だけの PR は全体で約 23 秒。これを受けて同日に `rust-features-ubuntu` を 3 ジョブへ分割した（#1764）。分割後の 2026-11-28〜30 の `rust=true` で成功した PR の run 20 件のジョブ別: `rust-test-ubuntu` 504〜707 秒（中央値 616 秒。20 件中 18 件で最長）、`rust-features-ubuntu` 389〜609 秒（中央値 439 秒）、`rust-features-ubuntu-engines` 348〜504 秒（中央値 445 秒）、`rust-features-ubuntu-boa` 382〜530 秒（中央値 426 秒）、`harness-ubuntu` 268〜394 秒。run の最初のジョブの開始から最後のジョブの完了までは、同じ期間の 22 件で 538〜1201 秒（中央値 666 秒。1000 秒を超えた 3 件は `native=true` の `rust-test-windows`）。これを受けて 2026-11-30 に `rust-test-ubuntu` の `cargo test` を 2 ジョブへ分けた（#1796。例外 3）。分割の PR の run（1 件）のジョブ別: `rust-features-ubuntu-boa` 533 秒（最長）、`rust-features-ubuntu` 490 秒、`rust-test-ubuntu` 437 秒、`harness-ubuntu` 374 秒、`rust-features-ubuntu-engines` 353 秒、`rust-test-ubuntu-engines` 314 秒で、run の最初のジョブの開始から最後の完了まで 549 秒。以下は 2026-10-11 の記録: `servo=true` の PR は `servo-host-ubuntu`（Servo のコールドビルド。cache ありで約 2.5 分〔run 38803361812 など〕、cache なしで約 30 分〔run 38748905100〕。#1029）は cache なしのときに最長になる。 最長は `rust-features-ubuntu` 約 12 分（clippy と test を 14 ステップで直列実行）、次いで `rust-test-ubuntu` 約 7 分。docs-only は `changes` + `lint-docs` のみで約 30 秒 |
| `ci.yml`（main push） | push | 2026-11-21〜28: 中央値 53.4 分・p90 66.8 分（成功 22 件。同期間に取り消し 37 件）。2026-10-11: 中央値 22.6 分・最大 30.9 分（6 件） | 2026-11-28 の直近の成功 8 件のジョブ別: `servo-host-windows` 2383〜3982 秒（最長。dev ビルド 842〜1505 秒・release ビルド 1124〜1924 秒・ATL の検証 168〜640 秒）、`servo-host-macos` 1809〜2962 秒、`servo-host-ubuntu` 1223〜1471 秒、`rust-features-macos` 682〜1263 秒、`rust-features-ubuntu` 878〜1235 秒、`rust-test-windows` 851〜1084 秒。main の所要時間は servo-host の 3 ジョブが決めている。`rust-test-ubuntu` の 2 分割（#1796）の後の main の push の run（1 件）では `rust-test-ubuntu` 344 秒・`rust-test-ubuntu-engines` 360 秒（分割前の 2026-11-28〜30 の成功した main の push の run 6 件では `rust-test-ubuntu` 507〜726 秒）で、main の所要時間には影響しない。以下は 2026-10-11 の記録: 3 OS 実行。`servo-host-ubuntu` は release ビルド（毎回コールドで約 15 分）を含み、cache ありで 17〜22 分（run 38794320825・38805174165）、cache なしで 49 分（run 38779636655。timeout 75 分の根拠。#1029）。分割前は Windows の `rust-features-windows` が最長（main push で cache なし 31.8 分、cache ありで 16.1 分・17.2 分、`workflow_dispatch` で 15.2 分）。オーナー判断（2026-10-12）で 15 分以内にするため `rust-features-windows-{default,engines,boa}` の 3 ジョブへ分割した（cache だけでは 15〜17 分で、cache が外れると約 32 分に戻るため）。分割の根拠は cache 導入前の試作での計測（cache なしで 7.9 分・8.5 分・6.9 分。run 38158384892）。分割後の cache ありの所要時間は、main push の 2 件で `default` 6.6 分・8.7 分、`engines` 5.3 分・4.3 分、`boa` 4.1 分・3.2 分（run 38201432465・38246355255。2026-10-12）で、15 分以内に収まった |
| `ci.yml`（`servo-host-{macos,windows}`） | push（main）・dispatch | macOS 10〜12.5 分・Windows 34 分（`workflow_dispatch`・各 1〜2 件。run 38842938258・38847207875） | cache なしのコールドビルド。Windows は ANGLE（`no-wgl`）の C++ ビルドを含み、dev ビルドだけで約 24 分。dev の `timeout-minutes` は実測 × 約 1.5 で macOS 20 分・Windows 55 分（#999）。#1279 で release ビルドを足し、ジョブ全体の `workflow_dispatch` 実測（macOS 35.3 分・Windows 57.6 分。run 40396545036）× 約 1.5 で macOS 55 分・Windows 90 分に変更。2026-11-04 に main push の実測（26〜48 分・1 件 timeout。run 41711653563）を受けて macOS を 75 分に上げた |
| `ai-review.yml` | pull_request | 約 1〜2 分 | |
| `main-red-notify.yml` | workflow_run（`CI` の main への push の完了） | 未計測（導入後に記入） | `ci.yml` の main への push の run ごとに 1 回・`gha-light-public`・`timeout-minutes: 5`・required に含めない |
| `servohost-cache-prune.yml`（#2035 で追加する） | workflow_run（`CI` の main への push の完了） | 未計測（導入後に記入） | `ci.yml` の main への push の run ごとに 1 回・`ubuntu-latest`・`timeout-minutes: 5`・required に含めない |
| `update-external.yml` | schedule・dispatch | 約 2 分 | 日次 |
| `bench-competitor.yml` | schedule・dispatch | 約 2〜3 分 | 週次・3 OS。対象バイナリ未配線のため skipped が多い |
| `xos-measure.yml` | workflow_dispatch | 未計測（初回実行後に記入） | 手動のみ・3 OS・cache なし。timeout は cli-conformance が ubuntu 75・macOS 80・Windows 90 分、egress-isolation（#1387）が macOS 55・Windows 90 分、egress-host（#1437）が ubuntu 75（ubuntu・ubuntu-noaa の両エントリ）・macOS 60 分、compat-practical が 150 分（`repeat` 最大 5 回 × run_core.sh の全体期限 1200 秒）。実測で見直す |
| `release.yml` | workflow_dispatch | 旧構成（自前の verify・verify-macos・publish）の 8 crate の dry-run + 公開（run 42331194122）は verify 約 2 分・verify-macos 約 2.6 分・publish 約 26 分・smoke-macos 約 2.4 分。共通ワークフロー呼び出しへの移行後（Fandhe-AI/actions#414）は未計測 | 手動のみ・required に含めない。crates.io 公開（8 crate と Servo ホストの 9 件。#1543）。本体は Fandhe-AI/actions の `crates-release.yml` の呼び出し（`@latest`。`auth: oidc`。呼び出しジョブの `permissions` は `contents: read` と `id-token: write` だけ）。`timeout-minutes`: `guard` 10 分、共通ワークフローの `build`（ubuntu・macOS）・`verify` は本体・ホストとも 90 分（ホストの dev コールドビルド約 30 分〔`servo-host-ubuntu` cache なし 29 分 53 秒〕の約 3 倍）、`precheck`（dry-run のときだけ）は共通ワークフローの 30 分、`publish` は本体 321 分（8 件の公開と事後照合の予算 約 261 分〔共通ワークフローの設計 §6.5 の式。OIDC のトークンの取り直し 90 秒 × 8 件を含む〕に 429 の待ち 60 分）・ホスト 55 分（共通ワークフローの既定）、`smoke-macos` 120 分（ホストの release ビルド約 24 分で、遅延により 55 分で timeout した前例がある〔run 41711653563〕）・`smoke-ubuntu` 75 分（`egress-host-ubuntu` と同じ）。詳細は [ci](./ci.md)「公開」 |

`rust-features-ubuntu` を複数ジョブに分割すると required checks の追加（ruleset 更新）が要るため、ユーザー判断としていた。2026-11-28 にオーナーが、Windows と同じ feature 構成の組（既定の組 / エンジン / boa）での 3 分割と、足す 2 件の required への追加を決めた（オーナー判断 2026-11-28。組織の CI 方針 Fandhe-AI/actions#227。手順は「必須チェックとジョブ名」の例外）。既定の組は既存の名前 `rust-features-ubuntu` のまま残し、ステップ（名前・コマンド・`if`）は分割前と同じものを 3 ジョブへ配分するだけで、検査の範囲と起動条件は変えない。ubuntu の features の cache は容量の上限に近いため 3 ジョブで 1 個の key を共有し、保存は `rust-features-ubuntu` だけが行う。2026-11-30 にオーナーが、`rust-test-ubuntu` の `cargo test` の 2 分割（JS エンジン別の結合テストを `rust-test-ubuntu-engines` へ出す）と、足す 1 件の required への追加を決め、同日に実施した（オーナー判断 2026-11-30。#1796。手順は「必須チェックとジョブ名」の例外 3）。分け方は target の選択（`--lib`・`--test <name>` など）で、`-p` によるパッケージの選択は使わない（`-p` で選ぶと workspace 全体で揃っていた依存の feature が変わり、cache の依存を作り直し、別の構成を検査することになるため）。振り分けは `cargo metadata` の target から毎回作り（手書きの一覧を持たない）、JS エンジン別に当たらない結合テストはすべて `rust-test-ubuntu` に入る（新しいテストがどちらのジョブからも漏れない）。両ジョブとも同じ `cargo test --workspace --all-features --no-run` で全 target をビルドしてから担当分を実行し、実行するテストの和集合（検査の範囲）と起動条件は分割前と変えない。clippy と `real_host` の明示 clippy は `rust-test-ubuntu` に残す。cache は `test-v6` を 2 ジョブで共有し、保存は `rust-test-ubuntu` だけ（ubuntu の features と同じ扱い。新しい cache 種別を足さない）。これ以外のジョブの分割（servo-host の各ジョブ・`rust-features-macos` など）は、従来どおりユーザー判断とする。
