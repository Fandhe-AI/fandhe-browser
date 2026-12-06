#!/usr/bin/env bash
# 検証ビルドの前提を整える（release.yml が共通ワークフロー crates-release.yml の build-setup-script に渡す）。
# 共通ワークフローの build ジョブ（ubuntu・macOS）と verify ジョブ（ubuntu）で、検証ビルドの直前に 1 回呼ばれる。
# 入力は共通ワークフローが渡す環境変数: CRATES_RELEASE_PACKAGES（この呼び出しの公開対象。空白区切り）・RUNNER_OS。
#   - 全体: CARGO_INCREMENTAL=0
#   - Servo ホストが対象のとき: release-host-env.sh で runner の前提を整える（Linux: apt・libclang〔LIBCLANG_PATH〕、
#     macOS: LLVM_OBJDUMP）。Linux はディスク対策で dev のデバッグ情報を line-tables-only に下げる（#1525）
# 値は GITHUB_ENV へ書き、同じジョブの後続ステップ（検証ビルド）に効かせる。.crate の照合はこれより前に済んでおり、
# ここで書く値はパッケージの中身に影響しない。出力文字列は英語（japanese-style.md）。
set -euo pipefail
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=./lib.sh
source "${DIR}/lib.sh"
# shellcheck source=./publish-crates.sh
source "${DIR}/publish-crates.sh"
reject_args "release-build-prepare.sh" "$@"
: "${CRATES_RELEASE_PACKAGES:?CRATES_RELEASE_PACKAGES is required}" "${RUNNER_OS:?RUNNER_OS is required}"
: "${GITHUB_ENV:?GITHUB_ENV is required}"

export_env() { # export_env KEY VALUE
  echo "$1=$2"
  echo "$1=$2" >>"${GITHUB_ENV}"
}

export_env CARGO_INCREMENTAL 0
case " ${CRATES_RELEASE_PACKAGES} " in
  *" ${HOST_CRATE} "*) ;;
  *)
    echo "no ${HOST_CRATE} in this build; no host prerequisites"
    exit 0
    ;;
esac
case "${RUNNER_OS}" in
  Linux)
    bash "${DIR}/release-host-env.sh" ubuntu
    export_env CARGO_PROFILE_DEV_DEBUG line-tables-only
    ;;
  macOS) bash "${DIR}/release-host-env.sh" macos ;;
  *)
    echo "error: ${HOST_CRATE} is built only on Linux and macOS (RUNNER_OS=${RUNNER_OS})" >&2
    exit 1
    ;;
esac
