#!/usr/bin/env bash
# crates.io 公開対象 crate の正本（#1531）。source して使う（直接実行しない）。
# 使用元: scripts/check-publish-ready.sh（allowlist 検査）・scripts/release.sh（公開済みの判定・commit の照合）・
# scripts/release-install.sh・scripts/release-build-prepare.sh。
# `.github/workflows/release.yml` の inputs.crate の choice 選択肢は、この一覧と一致させる
# （一致は check-publish-ready.sh が検査する）。
#
# 公開対象は 9 件: 本体 workspace の member 8 crate（PUBLIC_CRATES）と、別 workspace の Servo ホスト
# （HOST_CRATE。#1543・RENDER-1）。公開そのものは release.yml が Fandhe-AI/actions の共通ワークフローを
# 本体（workspace-dir `.`）とホスト（workspace-dir `servo-host`）の 2 回に分けて呼んで行う。

# 依存の下位から並べる（profile・js -> core -> ai・cdp・render -> cli）。mcp は他の workspace crate に
# 依存しない独立 crate。本体の公開順は共通ワークフローが依存関係から求める（この並びは使わない）。
# shellcheck disable=SC2034 # source した側で参照する
PUBLIC_CRATES=(
  fandhe-browser-profile
  fandhe-browser-js
  fandhe-browser-core
  fandhe-browser-ai
  fandhe-browser-cdp
  fandhe-browser-render
  fandhe-browser-cli
  fandhe-browser-mcp
)

# Servo ホスト（別 workspace・MPL-2.0 隔離。本体の crate に依存せず、本体の crate もホストに依存しない）。
# PUBLIC_CRATES に入れないのは、member ではないことを check-publish-ready.sh が別途検査するため。
# release.yml はホストを本体の公開の後に公開する。
# shellcheck disable=SC2034 # source した側で参照する
HOST_CRATE=fandhe-browser-servo-host
# shellcheck disable=SC2034
HOST_MANIFEST=servo-host/Cargo.toml

# 全件（本体の 8 crate の後ろにホスト）。
# shellcheck disable=SC2034
RELEASE_CRATES=("${PUBLIC_CRATES[@]}" "${HOST_CRATE}")
