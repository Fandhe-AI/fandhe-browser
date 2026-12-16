---
paths:
  - ".github/workflows/xos-measure.yml"
  - ".github/workflows/main-red-notify.yml"
description: >
  required に含めない補助 workflow（手動計測の xos-measure.yml・main の CI の失敗通知の main-red-notify.yml）の扱い。
  ci.md から分けた。ジョブ構成と required checks・3 OS CI は ci.md を読む。
---

# CI・ローカル検証規約（required に含めない補助 workflow）

`.claude/rules/ci.md` の「手動計測 workflow（`xos-measure.yml`。required に含めない）」と「main の CI の失敗通知（`main-red-notify.yml`。required に含めない）」を分けた。ジョブ構成と required checks・3 OS CI は同ファイルを読む。

## 手動計測 workflow（`xos-measure.yml`。required に含めない）

- `on: workflow_dispatch` のみ。`ci.yml` とは別 workflow で、PR・push では動かない。人間担当の計測 TASK-49（#292。CLI コンフォーマンステスト `harness/cli-conformance/`）と TASK-59（#294。PoC-1 代表タスク `harness/compat-practical/repeat_core.sh`）を 3 OS の GitHub ホステッドランナーで実行する。suite `egress-isolation`（#1387・TASK-38。`harness/egress-isolation/` を macOS・Windows で実測。ubuntu は対象外）と suite `egress-host`（#1437・TASK-38。render の `real_host` の `render3_egress_*` を隔離下で実行。ubuntu〔bubblewrap を apt で導入。ubuntu-latest の 2 エントリ matrix〔ubuntu: 既定のまま・ubuntu-noaa: AppArmor の userns 制限を sysctl で 0 にして測る。ubuntu-22.04 は Servo 0.7.0 の freetype 要件〔2.12 以上。22.04 は 2.11.1〕でビルドできず使わない〔run 41813316652〕。6.7 未満のカーネルはホステッドでは測れない〔ubuntu-latest は 7.0 系。run 41813316652・41813309725〕。#1487〕・macOS。Windows は対象外）も同 workflow にある（オーナー承認 2026-10-29: 実機の代替）。結果は Step Summary とアーティファクトに出すだけで、合否・OS 間の差の判定は人間が行う
- ここの check-run は required に登録しない（PR で pending のままになりマージできなくなる）。ジョブ名・構成の変更で ruleset の更新は要らない。`ci.yml` には手を入れない（`ci.yml` のジョブ追加・改名は ruleset の更新を伴う）。起動例は `gh workflow run xos-measure.yml -f suite=cli-conformance`

## main の CI の失敗通知（`main-red-notify.yml`。required に含めない）

- `on: workflow_run`（`CI` の `completed`・`branches: [main]`）のみ。ジョブの `if` で `ci.yml` の workflow ID（`366508015`）・`push`・`main`・同じリポジトリの run に限る。Fandhe-AI/actions の `main-red-issue` が、`ci.yml` の main への push の**最新の run** を見て、success 以外（failure・cancelled・timed_out など）なら Issue（ラベル `main-red:366508015`）を起票し、success になったら close する。新しい push に取り消された古い run は通知しない
- macOS・Windows は main への push で初めてネイティブ実行されるため（`ci.md` の「3 OS CI」）、OS 固有の失敗はこの Issue で気づく。直し方は従来どおり修正 PR
- `workflow_run` は既定ブランチの定義で動き、check-run も既定ブランチの commit に付く（PR の HEAD に出ない）。品質ゲートではないため required に登録せず、ruleset の更新も要らない。`ci.yml` に非 required の補助ジョブを足さないため別 workflow にしている（`xos-measure.yml` と同じ扱い）
- 権限はジョブに `actions: read`・`contents: read`・`issues: write` だけ（最上位は `permissions: {}`）。checkout はしない。`concurrency` は付けない（同じ group の待機枠の置き換えで新しい run の完了通知が取り消されるため）
- `ci.yml` の `name:` を変えたら `workflows:` と `workflow-name` を、`ci.yml` を作り直して ID が変わったら `if` と `workflow-id` を同時に直す（直さないと黙って起動しなくなる）
