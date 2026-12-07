#!/usr/bin/env bash
# crates.io 公開の呼び出し側の検査（`.github/workflows/release.yml` の guard ジョブと smoke ジョブが呼ぶ）。公開対象 9 件（本体
# workspace の 8 crate と別 workspace の Servo ホスト）は publish-crates.sh が正本。入力の検証・版の一致・既公開の判定・
# dry-run・公開・429 の再試行は Fandhe-AI/actions の共通ワークフロー `crates-release.yml` が担う。
# 使い方: scripts/release.sh <guard|is-published NAME|check-environment|index-path NAME|self-test>
#   guard     mode=publish のときだけ、共通ワークフローが持たない次の 3 つを確かめる（dry-run-only は何もしない）:
#               1. GITHUB_REF が refs/heads/main（未レビューのブランチ・タグから公開しない。未設定も失敗）
#               2. 公開対象 9 件のうち RELEASE_VERSION で公開済みのものは、すべてその .crate の .cargo_vcs_info.json の
#                  git.sha1 が GITHUB_SHA と一致する（別 commit の成果物を同じ版に混ぜない。読めない・欠落も失敗。
#                  本体とホストは共通ワークフローの別々の呼び出しで公開するため、9 件をまとめてここで見る）
#               3. check-environment
#   is-published NAME  NAME が RELEASE_VERSION で公開済みかを yes / no で出力する（smoke ジョブの判定用）
#   check-environment  Environment crates-io-release が required_reviewers の保護ルールと deployment branch policy を持つことを
#             GitHub API で確かめる（要 GITHUB_TOKEN〔actions: read〕・GITHUB_REPOSITORY。Environment が無いと publish ジョブの初回実行で
#             保護ルールなしに自動作成されるため、公開の前に止める）
#   self-test 合成 index・合成 .crate・合成 API 応答で上の判定を確認する（ネットワーク不要）
# 入力は環境変数（式を run に展開しない）: RELEASE_VERSION・RELEASE_MODE。
set -euo pipefail
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=./lib.sh
source "${DIR}/lib.sh"
# shellcheck source=./publish-crates.sh
source "${DIR}/publish-crates.sh"

SEMVER_RE='^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$'
INDEX_URL="${RELEASE_INDEX_URL:-https://index.crates.io}"

die() {
  echo "::error::$*" >&2
  exit 1
}

# index_path NAME: sparse index 上の相対パス（crates.io の規則）。
index_path() {
  local n="$1"
  case "${#n}" in
    1) echo "1/${n}" ;;
    2) echo "2/${n}" ;;
    3) echo "3/${n:0:1}/${n}" ;;
    *) echo "${n:0:2}/${n:2:2}/${n}" ;;
  esac
}

# fetch_index REL: index ファイルの本文を出力する。0=取得 3=存在しない（未公開） その他=エラー。
# RELEASE_INDEX_DIR を指定すると、ネットワークの代わりにそのディレクトリを index として読む（self-test 用）。
fetch_index() {
  local rel="$1" tmp code
  if [ -n "${RELEASE_INDEX_DIR:-}" ]; then
    [ -f "${RELEASE_INDEX_DIR}/${rel}" ] || return 3
    cat "${RELEASE_INDEX_DIR}/${rel}"
    return 0
  fi
  tmp="$(mktemp)"
  code="$(curl -sS --max-time 30 --retry 3 -o "${tmp}" -w '%{http_code}' "${INDEX_URL}/${rel}")" || {
    rm -f "${tmp}"
    return 2
  }
  case "${code}" in
    200) cat "${tmp}"; rm -f "${tmp}"; return 0 ;;
    404) rm -f "${tmp}"; return 3 ;;
    *) rm -f "${tmp}"; echo "error: unexpected HTTP ${code} from the crates.io index" >&2; return 2 ;;
  esac
}

# published NAME VERSION: yes / no を出力する。判定できなければ失敗（fail-closed）。
# yank 済みの版も再公開できないため公開済みとして扱う。
published() {
  local body rc=0
  body="$(fetch_index "$(index_path "$1")")" || rc=$?
  case "${rc}" in
    0) ;;
    3) echo no; return 0 ;;
    *) echo "error: could not read the crates.io index for $1" >&2; return 1 ;;
  esac
  # JSON として読めない・予期しない形は「未公開」ではなく判定不能として失敗に倒す
  local verdict
  verdict="$(printf '%s\n' "${body}" | jq -s -r --arg v "$2" 'if length == 0 then error("empty index") else any(.[]; .vers == $v) end' 2>/dev/null)" || {
    echo "error: could not parse the crates.io index entry for $1" >&2
    return 1
  }
  case "${verdict}" in
    true) echo yes ;;
    false) echo no ;;
    *) echo "error: unexpected index verdict for $1: '${verdict}'" >&2; return 1 ;;
  esac
}

# fetch_crate NAME VERSION DEST: 公開済みの .crate を取得する。RELEASE_CRATE_DIR があればそこから読む（self-test 用）。
fetch_crate() {
  if [ -n "${RELEASE_CRATE_DIR:-}" ]; then
    cp "${RELEASE_CRATE_DIR}/$1-$2.crate" "$3"
    return
  fi
  curl -fsSL --max-time 120 --retry 3 -o "$3" "https://static.crates.io/crates/$1/$1-$2.crate"
}

# crate_commit NAME VERSION: 公開済み .crate の .cargo_vcs_info.json にある git.sha1 を出力する。読めなければ失敗。
crate_commit() {
  local f sha
  f="$(mktemp)"
  if ! fetch_crate "$1" "$2" "${f}" 2>/dev/null; then
    rm -f "${f}"
    return 1
  fi
  sha="$(tar -xzOf "${f}" "$1-$2/.cargo_vcs_info.json" 2>/dev/null | jq -r '.git.sha1 // empty' 2>/dev/null)" || sha=""
  rm -f "${f}"
  [[ "${sha}" =~ ^[0-9a-f]{40}$ ]] || return 1
  echo "${sha}"
}

# check_environment: Environment crates-io-release の存在と required_reviewers・deployment branch policy を確かめる。
# 判定できない（権限不足・応答不正・通信失敗）場合も失敗に倒す。応答は GET /repos/{owner}/{repo}/environments/{name}
# の `protection_rules[]`（`type: required_reviewers` と `reviewers[]`）と `deployment_branch_policy`（null は全ブランチから
# 使える状態）。OIDC（Trusted Publishing）では crates.io が ref を見ず Environment 名を照合するため、この 2 つが公開の防御になる。
# 許可するブランチの中身（main だけであること）は同じ応答に無く、ここでは確かめない。RELEASE_ENV_FILE で応答を差し替えられる（self-test 用）。
check_environment() {
  local name=crates-io-release body tmp code
  if [ -n "${RELEASE_ENV_FILE:-}" ]; then
    [ -f "${RELEASE_ENV_FILE}" ] || die "Environment ${name} does not exist"
    body="$(cat "${RELEASE_ENV_FILE}")"
  else
    : "${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is required}" "${GITHUB_TOKEN:?GITHUB_TOKEN is required}"
    tmp="$(mktemp)"
    code="$(curl -sS --max-time 30 -o "${tmp}" -w '%{http_code}' \
      -H "Authorization: Bearer ${GITHUB_TOKEN}" -H "Accept: application/vnd.github+json" \
      -H "X-GitHub-Api-Version: 2022-11-28" \
      "${GITHUB_API_URL:-https://api.github.com}/repos/${GITHUB_REPOSITORY}/environments/${name}")" || {
      rm -f "${tmp}"
      die "could not query the Environment ${name} (network error)"
    }
    body="$(cat "${tmp}")"
    rm -f "${tmp}"
    case "${code}" in
      200) ;;
      404) die "Environment ${name} does not exist (or the token cannot see it); create it with required reviewers first" ;;
      *) die "could not read the Environment ${name} (HTTP ${code}); the token needs actions: read" ;;
    esac
  fi
  if ! printf '%s\n' "${body}" | jq -e '(.protection_rules // []) | any(.[]; .type == "required_reviewers" and ((.reviewers // []) | length) > 0)' >/dev/null 2>&1; then
    die "Environment ${name} has no required_reviewers protection rule (or the response is unreadable)"
  fi
  if ! printf '%s\n' "${body}" | jq -e '(.deployment_branch_policy // null) as $p | $p != null and ($p.protected_branches == true or $p.custom_branch_policies == true)' >/dev/null 2>&1; then
    die "Environment ${name} has no deployment branch policy (any branch could use it); restrict it to main first"
  fi
  echo "OK: Environment ${name} has a required_reviewers protection rule and a deployment branch policy"
}

in_list() { # in_list NEEDLE LIST...
  local n="$1" x
  shift
  for x in "$@"; do [ "${x}" = "${n}" ] && return 0; done
  return 1
}

guard() {
  : "${RELEASE_MODE:?RELEASE_MODE is required}"
  case "${RELEASE_MODE}" in
    dry-run-only)
      echo "guard: mode=dry-run-only; the publish-only checks are not needed"
      return 0
      ;;
    publish) ;;
    *) die "invalid mode: '${RELEASE_MODE}'" ;;
  esac
  : "${RELEASE_VERSION:?RELEASE_VERSION is required}"
  require_cmd jq "required by release.sh"
  # 実公開は main の commit からだけ許す（未レビューのブランチ・タグから公開しない）。未設定も失敗（fail-closed）
  [ "${GITHUB_REF:-}" = "refs/heads/main" ] \
    || die "mode=publish is allowed only from refs/heads/main (GITHUB_REF='${GITHUB_REF:-}')"
  [[ "${RELEASE_VERSION}" =~ ${SEMVER_RE} ]] || die "invalid version format: '${RELEASE_VERSION}' (expected semver, e.g. 0.1.0)"
  [[ "${GITHUB_SHA:-}" =~ ^[0-9a-f]{40}$ ]] || die "GITHUB_SHA is required to compare the commit of published crates"

  local c s got
  for c in "${RELEASE_CRATES[@]}"; do
    s="$(published "${c}" "${RELEASE_VERSION}")" || exit 1
    [ "${s}" = yes ] || continue
    got="$(crate_commit "${c}" "${RELEASE_VERSION}")" \
      || die "could not read the source commit of published ${c} ${RELEASE_VERSION} (.cargo_vcs_info.json)"
    [ "${got}" = "${GITHUB_SHA}" ] \
      || die "published ${c} ${RELEASE_VERSION} came from commit ${got}, not ${GITHUB_SHA}; resume from that commit"
  done
  check_environment
  echo "guard: ok (mode=publish)"
}

self_test() {
  require_cmd jq "required by self-test"
  local tmp fail=0
  tmp="$(mktemp -d)"
  trap 'rm -rf "${tmp:-}"' EXIT
  mkdir -p "${tmp}/index" "${tmp}/crates"
  local version=0.1.0 sha=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa

  echo '{"name":"crates-io-release","protection_rules":[{"id":1,"type":"required_reviewers","reviewers":[{"type":"User","reviewer":{"login":"o","id":1}}]},{"id":2,"type":"branch_policy"}],"deployment_branch_policy":{"protected_branches":false,"custom_branch_policies":true}}' >"${tmp}/env-ok.json"

  # run LABEL EXPECT(ok|fail) ARGS... : 環境を整えて release.sh を呼ぶ。出力は ${tmp}/out
  run() {
    local label="$1" expect="$2" rc=0
    shift 2
    # shellcheck disable=SC2086 # SELF_CMD はサブコマンドと引数を空白で区切って渡す
    ( cd "${ROOT_DIR}" && env RELEASE_INDEX_DIR="${tmp}/index" RELEASE_CRATE_DIR="${tmp}/crates" \
        RELEASE_ENV_FILE="${tmp}/env-ok.json" GITHUB_REF=refs/heads/main GITHUB_SHA="${sha}" \
        RELEASE_VERSION="${version}" RELEASE_MODE=publish "$@" bash "${DIR}/release.sh" ${SELF_CMD} ) >"${tmp}/out" 2>&1 || rc=$?
    if { [ "${expect}" = ok ] && [ "${rc}" -eq 0 ]; } || { [ "${expect}" = fail ] && [ "${rc}" -ne 0 ]; }; then
      echo "OK(self-test): ${label}"
    else
      echo "NG(self-test): ${label}: expected ${expect}, rc=${rc}" >&2
      sed 's/^/    /' "${tmp}/out" >&2
      fail=1
    fi
  }
  has() { # has LABEL PATTERN
    if grep -Eq "$2" "${tmp}/out"; then echo "OK(self-test): $1"; else echo "NG(self-test): $1: '$2' not in output" >&2; sed 's/^/    /' "${tmp}/out" >&2; fail=1; fi
  }
  mark() { # mark NAME [SHA]: 公開済みにする（index と、.cargo_vcs_info.json 入りの .crate を作る）
    local rel d="${tmp}/crates/src/$1-${version}"
    rel="$(index_path "$1")"
    mkdir -p "${tmp}/index/$(dirname "${rel}")" "${d}"
    echo '{"name":"'"$1"'","vers":"'"${version}"'","yanked":false}' >"${tmp}/index/${rel}"
    printf '{"git":{"sha1":"%s"},"path_in_vcs":"x"}\n' "${2:-${sha}}" >"${d}/.cargo_vcs_info.json"
    tar -czf "${tmp}/crates/$1-${version}.crate" -C "${tmp}/crates/src" "$1-${version}"
  }

  # --- guard ---
  SELF_CMD=guard
  # dry-run-only は ref・commit・Environment を見ない（ネットワークにも出ない）
  run "dry-run-only from a non-main ref" ok RELEASE_MODE=dry-run-only GITHUB_REF=refs/heads/feature RELEASE_ENV_FILE="${tmp}/absent.json"
  run "invalid mode" fail RELEASE_MODE=publish-now
  run "publish, nothing published" ok
  has "guard ok message" "guard: ok"
  run "publish from a non-main ref" fail GITHUB_REF=refs/heads/feature
  has "non-main message" "only from refs/heads/main"
  run "publish from a tag ref" fail GITHUB_REF=refs/tags/v0.1.0
  run "publish with GITHUB_REF unset" fail GITHUB_REF=
  run "publish with a bad version" fail RELEASE_VERSION=1.0
  run "publish without GITHUB_SHA" fail GITHUB_SHA=
  # index の JSON が壊れていたら未公開とみなさず失敗する
  mkdir -p "${tmp}/index/$(dirname "$(index_path fandhe-browser-mcp)")"
  echo 'not json' >"${tmp}/index/$(index_path fandhe-browser-mcp)"
  run "unparsable index entry" fail
  has "unparsable index message" "could not parse"
  rm -f "${tmp}/index/$(index_path fandhe-browser-mcp)"
  # 一部公開済み（同じ commit）なら通る
  mark fandhe-browser-profile
  mark fandhe-browser-js
  run "resume from the same commit" ok
  run "resume from another commit" fail GITHUB_SHA=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
  has "commit mismatch message" "came from commit"
  mark fandhe-browser-js cccccccccccccccccccccccccccccccccccccccc
  run "one published crate from another commit" fail
  mark fandhe-browser-js
  rm -f "${tmp}/crates/fandhe-browser-js-${version}.crate"
  run "published .crate unreadable" fail
  has "unreadable message" "could not read the source commit"
  printf '{"path_in_vcs":"x"}\n' >"${tmp}/crates/src/fandhe-browser-js-${version}/.cargo_vcs_info.json"
  tar -czf "${tmp}/crates/fandhe-browser-js-${version}.crate" -C "${tmp}/crates/src" "fandhe-browser-js-${version}"
  run "published .crate without git sha1" fail
  mark fandhe-browser-js
  # ホスト（別 workspace・別の呼び出しで公開）も同じ commit を要求する
  mark fandhe-browser-servo-host cccccccccccccccccccccccccccccccccccccccc
  run "published host from another commit" fail
  has "host commit mismatch" "published fandhe-browser-servo-host .* came from commit"
  mark fandhe-browser-servo-host
  run "host and workspace crates from the same commit" ok
  # Environment の保護ルールが無ければ、ref と commit が正しくても失敗する
  echo '{"name":"crates-io-release","protection_rules":[{"id":1,"type":"wait_timer","wait_timer":5}]}' >"${tmp}/env-norule.json"
  run "publish without required reviewers" fail RELEASE_ENV_FILE="${tmp}/env-norule.json"
  has "guard reaches the environment check" "no required_reviewers"

  # --- is-published（smoke ジョブの判定）---
  rm -rf "${tmp}/index" "${tmp}/crates"
  mkdir -p "${tmp}/index" "${tmp}/crates"
  SELF_CMD="is-published fandhe-browser-servo-host"
  run "is-published (no)" ok
  has "is-published prints no" "^no$"
  mark fandhe-browser-servo-host
  run "is-published (yes)" ok
  has "is-published prints yes" "^yes$"
  SELF_CMD="is-published not-a-crate"
  run "is-published rejects an unknown crate" fail

  # --- Environment の保護ルール検査（応答は GET environments/{name} の形）---
  SELF_CMD=check-environment
  echo '{"name":"crates-io-release","protection_rules":[{"id":1,"type":"required_reviewers","reviewers":[]}]}' >"${tmp}/env-empty.json"
  echo '{"name":"crates-io-release"}' >"${tmp}/env-none.json"
  echo '<html>' >"${tmp}/env-garbage.json"
  run "environment with required reviewers" ok
  run "environment with only a wait timer" fail RELEASE_ENV_FILE="${tmp}/env-norule.json"
  run "environment with empty reviewers" fail RELEASE_ENV_FILE="${tmp}/env-empty.json"
  run "environment without protection_rules" fail RELEASE_ENV_FILE="${tmp}/env-none.json"
  run "environment response unreadable" fail RELEASE_ENV_FILE="${tmp}/env-garbage.json"
  run "environment missing (404)" fail RELEASE_ENV_FILE="${tmp}/env-absent.json"
  run "environment check without a token" fail RELEASE_ENV_FILE= GITHUB_REPOSITORY=o/r GITHUB_TOKEN=
  # deployment branch policy（null は全ブランチから使える）
  jq -c '.deployment_branch_policy = null' "${tmp}/env-ok.json" >"${tmp}/env-nobranch.json"
  jq -c 'del(.deployment_branch_policy)' "${tmp}/env-ok.json" >"${tmp}/env-nobranchkey.json"
  jq -c '.deployment_branch_policy = {"protected_branches":false,"custom_branch_policies":false}' "${tmp}/env-ok.json" >"${tmp}/env-branchoff.json"
  jq -c '.deployment_branch_policy = {"protected_branches":true,"custom_branch_policies":false}' "${tmp}/env-ok.json" >"${tmp}/env-protected.json"
  run "environment without a branch policy" fail RELEASE_ENV_FILE="${tmp}/env-nobranch.json"
  has "branch policy message" "no deployment branch policy"
  run "environment without the branch policy key" fail RELEASE_ENV_FILE="${tmp}/env-nobranchkey.json"
  run "environment with both branch policy kinds off" fail RELEASE_ENV_FILE="${tmp}/env-branchoff.json"
  run "environment limited to protected branches" ok RELEASE_ENV_FILE="${tmp}/env-protected.json"

  [ "${fail}" -eq 0 ] || { echo "NG: release.sh self-test failed" >&2; exit 1; }
  echo "OK: release.sh self-test passed"
}

case "${1:-}" in
  guard) guard ;;
  is-published)
    : "${RELEASE_VERSION:?RELEASE_VERSION is required}"
    in_list "${2:?name required}" "${RELEASE_CRATES[@]}" || die "crate '$2' is not in the release list"
    published "$2" "${RELEASE_VERSION}"
    ;;
  check-environment) check_environment ;;
  index-path) index_path "${2:?name required}" ;;
  self-test) self_test ;;
  *) echo "usage: $(basename "$0") <guard|is-published NAME|check-environment|index-path NAME|self-test>" >&2; exit 2 ;;
esac
