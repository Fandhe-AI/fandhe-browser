#!/usr/bin/env bash
# 検証ビルドの成果物のスモーク（release.yml が共通ワークフロー crates-release.yml の build-check-script に渡す）。
# 共通ワークフローの build ジョブ（ubuntu・macOS）で、パッケージ化した crate の検証ビルドの直後に呼ばれる。
# 入力は共通ワークフローが渡す環境変数: CRATES_RELEASE_PACKAGES（この呼び出しの公開対象。空白区切り）・
# CRATES_RELEASE_TARGET_DIR（検証ビルドの target。絶対パス）。
#   - fandhe-browser-cli が対象: 検証ビルドされた `fandhe-browser` を release-smoke.sh で確かめる（ホストなし）
#   - Servo ホストが対象: 検証ビルドされた `fandhe-browser-servo-host --selftest` の出力が `selftest ok:` で始まる
# 対象なのにバイナリが見つからなければ失敗する（0 件で通さない）。出力文字列は英語（japanese-style.md）。
set -euo pipefail
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=./lib.sh
source "${DIR}/lib.sh"
# shellcheck source=./publish-crates.sh
source "${DIR}/publish-crates.sh"
reject_args "release-build-check.sh" "$@"
: "${CRATES_RELEASE_PACKAGES:?CRATES_RELEASE_PACKAGES is required}"
target="${CRATES_RELEASE_TARGET_DIR:?CRATES_RELEASE_TARGET_DIR is required}"
[[ "${target}" == /* ]] && [ -d "${target}" ] || {
  echo "error: CRATES_RELEASE_TARGET_DIR is not an absolute directory: ${target}" >&2
  exit 1
}

# built_bin NAME: target 内の debug ビルドの実行ファイルを 1 つ出力する。無ければ失敗。
# 検証ビルドの出力位置は対象の件数（展開した 1 件の build / 複数件の cargo package）と cargo の版で変わり得るため探す。
built_bin() {
  local bin
  bin="$(find "${target}" -type f -name "$1" -path '*/debug/*' ! -path '*/deps/*' | sort | head -1)"
  if [ -z "${bin}" ] || [ ! -x "${bin}" ]; then
    echo "error: verified binary $1 not found under ${target}" >&2
    return 1
  fi
  echo "${bin}"
}

ran=0
case " ${CRATES_RELEASE_PACKAGES} " in
  *" fandhe-browser-cli "*)
    bin="$(built_bin fandhe-browser)"
    bash "${DIR}/release-smoke.sh" "${bin}"
    ran=1
    ;;
esac
case " ${CRATES_RELEASE_PACKAGES} " in
  *" ${HOST_CRATE} "*)
    bin="$(built_bin "${HOST_CRATE}")"
    out="$("${bin}" --selftest)"
    case "${out}" in
      "selftest ok:"*) echo "OK: ${out}" ;;
      *)
        echo "error: host --selftest: unexpected output: ${out}" >&2
        exit 1
        ;;
    esac
    ran=1
    ;;
esac
[ "${ran}" -eq 1 ] || echo "no binary to smoke in this build (packages: ${CRATES_RELEASE_PACKAGES})"
