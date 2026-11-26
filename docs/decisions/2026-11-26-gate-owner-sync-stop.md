<!-- 決定記録。AGENTS.md「受け入れた危険の台帳」の行へ同じ PR で写す。ai-review は base の AGENTS.md を読むため、両者が食い違えば AGENTS.md を正とする -->

# 描画ゲートを使い終わった持ち主が行う操作モードのホストの停止に期限が無いことを受け入れる

- **判断日**: 2026-11-26（開発担当の判断）
- **対象**: 描画ゲート（`RenderGate`）の持ち主が、ゲートを持つ間に登録された停止を引き継いで行う同期の停止（main に元からある設計。`AISNAP-16`・`AISNAP-18`・TASK-129・TASK-130・MS-11）
- **関連**: #1709・#1711（codex の指摘 4706439426）・#1714（閉じた）・#1641・#1649

## 決定

- 受け入れる経路: main に今ある同期の停止の道（`with_page`・`with_interactive`・`load_interactive`）と、#1711 で足す期限つきの道
  （`AppState::dom_snapshot_at_until` → `RenderGate::with_interactive_until` が、期限の後にゲートを取れて `Busy` を返すときに、
  保留中の停止を引き継ぐ場合だけ）が、ゲートを離した後の `drain_released`、またはゲートを持つ間の `take_release_locked` から `HostRenderer::release_interactive` を同期に呼ぶこと
- 時間: 停止全体に期限は無い。中身は #1649 の行（[2026-11-24](2026-11-24-interactive-host-stop-accepted-risks.md)）に書いた
  期限のある処理・期限の無い処理の現行の形に限る。実測は停止を含む静的な `Page.navigate` で 54 ms（#1641。macOS・debug）
- 影響を受ける呼び出し元（main の時点）: ai の `GET /ai/snapshot`（`dom_snapshot_at`）・`POST /ai/navigate`（`load_interactive`）・
  `POST /ai/act`（`act_at`）だけ。どれも ai の `run_blocking` が要求ごとに作るスレッドで動き、CDP と AI API の `current_thread` の
  ランタイムは止めない。CDP は `with_page` を呼ばない（CDP が停止に入るのは `Page.navigate` の #1649 の経路だけ）。
  `with_page` を通る `AppState` の静的な描画系と `AppState::wait`、#1711 の `dom_snapshot_at_until` は、本体のコードに呼び出し元が無い
- 影響: その呼び出しの戻り（期限つきの `Busy` を含む）が停止の時間だけ遅れる。停止の間はゲートを持つため、ほかのゲートの利用者も同じだけ待つ
- #1649 の行（CDP の `Page.navigate` の例外）は広げない

## 受け入れの外に残すもの

- 停止にかかる時間を延ばす変更・止まる範囲を広げる変更
- 上の呼び出し元を増やす変更（`current_thread` のランタイムのスレッドからゲートの持ち主を呼ぶ変更を含む）

## 理由と採らない案

- **停止を引き継がず保留に残す**（期限つきの `Busy` では止めない）: 旧ホストが次のゲートの利用まで残る。#1711 の 4 巡目で重い指摘を受けて戻した
- **停止を別スレッドで行う**: 2026-11-23 の同期の判断（#1641）に反する。旧ホストの回収前に次のホストが起動しうる（同時に動くホストは 1 つの制約）
