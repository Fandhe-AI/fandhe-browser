#!/usr/bin/env bash
# ドキュメント／設定ファイル系 lint（CI の lint-docs ジョブと同等）。
# 使い方: scripts/lint-docs.sh <md|yaml|editorconfig|commits|pr-title|self-test>
set -euo pipefail
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=./lib.sh
source "${DIR}/lib.sh"

usage() {
  echo "usage: $(basename "$0") <md|yaml|editorconfig|commits|pr-title|self-test>" >&2
  exit 2
}

[ "$#" -eq 1 ] || usage

lint_md() {
  npx --yes "markdownlint-cli@${MARKDOWNLINT_VERSION}" --ignore-path .markdownlintignore "**/*.md"
}

# yamllint は Python 製のため npx で賄えない。導入済みの実体（brew / pip）を優先し、
# uvx があれば固定版のワンショット実行で代替する。いずれも無ければ fail-closed で
# 導入方法を案内して失敗する（silent skip は CI との false-green 乖離になるため行わない）。
lint_yaml() {
  if command -v yamllint >/dev/null 2>&1; then
    yamllint .
  elif command -v uvx >/dev/null 2>&1; then
    uvx "yamllint==${YAMLLINT_VERSION}" .
  else
    echo "error: yamllint not found. Install: brew install yamllint / pip install yamllint==${YAMLLINT_VERSION}" >&2
    exit 1
  fi
}

lint_editorconfig() {
  npx --yes "editorconfig-checker@${EC_NPM_VERSION}"
}

# main からの分岐点以降のコミットを CI（lint-docs の commitlint ステップ）と同じ extends 構成で
# 検証する。origin/main が未取得の環境では範囲を決められないためスキップする。
# `git rev-parse --verify --quiet` は「参照が存在しない」場合に終了コード 1 を返す。これだけを
# skip 条件にし、それ以外の失敗（`fatal: detected dubious ownership` 等は典型的に 128）は
# エラーを表示して非 0 終了する（fail-closed。無音 skip で実エラーを見逃さない）。
lint_commits() {
  local out st base
  if out="$(git rev-parse --verify --quiet refs/remotes/origin/main 2>&1 >/dev/null)"; then
    st=0
  else
    st=$?
  fi
  if [ "${st}" -eq 1 ]; then
    skip "origin/main is not fetched; commitlint skipped"
  elif [ "${st}" -ne 0 ]; then
    printf '%s\n' "${out}" >&2
    echo "error: failed to resolve origin/main (git rev-parse exit=${st})" >&2
    exit 1
  fi
  base="$(git merge-base origin/main HEAD)" || {
    echo "error: git merge-base failed" >&2
    exit 1
  }
  npx --yes -p "@commitlint/cli@${COMMITLINT_VERSION}" -p "@commitlint/config-conventional@${COMMITLINT_CONFIG_VERSION}" \
    commitlint --extends @commitlint/config-conventional --from "${base}" --to HEAD
}

# PR 題名（環境変数 PR_TITLE）を commits と同じ extends 構成で検証する（#1655）。設定は
# commitlint.pr-title.config.mjs（ルールは commitlint.config.mjs と同じで、defaultIgnores を無効にしたもの）。
# squash マージで PR 題名が main のコミットになるため。CI では ci.yml の lint-docs から呼ぶ（題名は API で取得）。
# 空・未設定は検査対象が無いため、CR・LF を含む値は 1 行の題名でないため失敗にする（fail-closed）。説明文が日本語かは検査しない（マージする人が見る）。
# 終了コード（#1702）: 0 は合格、PR_TITLE_INVALID（3）は題名の形式違反（題名を直せば通る）、それ以外の 0 以外は
# 検査ツールの実行失敗（題名が渡らない・npm の取得失敗・設定の読み込み失敗など。題名を直しても通らず、再実行で直る）。
# ci.yml の lint-docs はこの終了コードで案内を分ける。判別は commitlint の --strict（エラーは 3・警告だけは 2・
# ツールの失敗は 1）に頼る。警告だけ（2）は --strict を付ける前と同じく合格にする。
PR_TITLE_INVALID=3
lint_pr_title() {
  local rc
  if [ -z "${PR_TITLE:-}" ]; then
    echo "error: PR_TITLE is empty (the title was not passed to the check)" >&2
    exit 1
  fi
  # 改行を含む題名は commitlint が本文つきの複数行メッセージとして通すため、渡す前に断る
  case "${PR_TITLE}" in
    *$'\n'* | *$'\r'*)
      echo "error: PR_TITLE must be a single line" >&2
      exit "${PR_TITLE_INVALID}"
      ;;
  esac
  rc=0
  printf '%s\n' "${PR_TITLE}" | npx --yes -p "@commitlint/cli@${COMMITLINT_VERSION}" -p "@commitlint/config-conventional@${COMMITLINT_CONFIG_VERSION}" \
    commitlint --config commitlint.pr-title.config.mjs --extends @commitlint/config-conventional --verbose --strict || rc=$?
  case "${rc}" in
    0 | 2) exit 0 ;;
    3) exit "${PR_TITLE_INVALID}" ;;
    *)
      echo "error: commitlint failed to run (exit=${rc})" >&2
      # 3 を返すと形式違反と区別できないため、ツールの失敗は 1 に揃える
      exit 1
      ;;
  esac
}

# pr-title の終了コードの判別の自己テスト（#1702）。npx を偽物に差し替えて、形式違反とツールの失敗を
# 取り違えないことを確かめる。最後に実物の commitlint（要ネットワーク）で --strict の終了コードの前提を確かめる。
self_test() {
  local fake fails=0 rc
  fake="$(mktemp -d)"
  trap 'rm -rf "${fake}"' RETURN
  cat >"${fake}/npx" <<'FAKE'
#!/usr/bin/env bash
cat >/dev/null
exit "${FAKE_NPX_RC}"
FAKE
  chmod +x "${fake}/npx"
  # 期待する終了コード・題名・偽 npx の終了コード
  expect() {
    local want="$1" title="$2" npx_rc="$3"
    rc=0
    PATH="${fake}:${PATH}" PR_TITLE="${title}" FAKE_NPX_RC="${npx_rc}" bash "${DIR}/lint-docs.sh" pr-title >/dev/null 2>&1 || rc=$?
    if [ "${rc}" -ne "${want}" ]; then
      echo "NG(self-test): title=$(printf '%q' "${title}") npx=${npx_rc} -> exit ${rc} (want ${want})" >&2
      fails=$((fails + 1))
    fi
  }
  expect 0 'ci: ok' 0
  expect 0 'ci: ok' 2                          # 警告だけは合格
  expect "${PR_TITLE_INVALID}" 'update stuff' 3 # commitlint のエラー
  expect "${PR_TITLE_INVALID}" $'ci: a\nb' 0   # 複数行
  expect 1 '' 0                                # 題名が渡らない（取得失敗）
  expect 1 'ci: ok' 1                          # npm の取得失敗・設定の読み込み失敗
  expect 1 'ci: ok' 9                          # commitlint の引数の誤り
  expect 1 'ci: ok' 127                        # npx が無い
  # 実物の commitlint で --strict の終了コードの前提を確かめる
  rc=0
  PR_TITLE='update stuff' bash "${DIR}/lint-docs.sh" pr-title >/dev/null 2>&1 || rc=$?
  if [ "${rc}" -ne "${PR_TITLE_INVALID}" ]; then
    echo "NG(self-test): real commitlint 'update stuff' -> exit ${rc} (want ${PR_TITLE_INVALID})" >&2
    fails=$((fails + 1))
  fi
  rc=0
  PR_TITLE='ci: ok' bash "${DIR}/lint-docs.sh" pr-title >/dev/null 2>&1 || rc=$?
  if [ "${rc}" -ne 0 ]; then
    echo "NG(self-test): real commitlint 'ci: ok' -> exit ${rc} (want 0)" >&2
    fails=$((fails + 1))
  fi
  if [ "${fails}" -ne 0 ]; then
    echo "error: self-test failed (${fails})" >&2
    exit 1
  fi
  echo "OK: self-test passed"
}

case "$1" in
  md) lint_md ;;
  yaml) lint_yaml ;;
  editorconfig) lint_editorconfig ;;
  commits) lint_commits ;;
  pr-title) lint_pr_title ;;
  self-test) self_test ;;
  *) usage ;;
esac
