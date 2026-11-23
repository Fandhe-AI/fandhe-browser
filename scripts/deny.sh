#!/usr/bin/env bash
# cargo deny check advisories bans licenses sources（依存監査）。cargo-deny 未導入なら固定版を導入する。
# 使い方: scripts/deny.sh [servo-host]
#   引数なし: 本体 workspace と Servo ホスト（servo-host/。別 workspace・別 Cargo.lock）の両方を検査する
#   servo-host: ホストのみ検査する（それ以外の引数は exit 2）
# 本体は Cargo.toml・deny.toml・member crate のいずれかが未整備なら skip。ホストは servo-host/Cargo.toml が
# 無ければ skip、あるのに servo-host/deny.toml が無ければ fail-closed でエラーにする（TASK-38・#991。OSS-2・OSS-3）。
# CI では rust-lint の servo-host ステップが `scripts/deny.sh servo-host` を呼ぶ（servo=true 時。#995）。
# 本体側は rust-lint が cargo deny を直接呼び、本スクリプトを通らない。
set -euo pipefail
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=./lib.sh
source "${DIR}/lib.sh"

mode="all"
case "$#:${1:-}" in
  0:) ;;
  1:servo-host) mode="servo-host" ;;
  *)
    echo "usage: $(basename "$0") [servo-host]" >&2
    exit 2
    ;;
esac

ensure_cargo_deny() {
  export PATH="${HOME}/.cargo/bin:${PATH}"
  if ! command -v cargo-deny >/dev/null 2>&1; then
    echo "installing cargo-deny ${CARGO_DENY_VERSION}"
    cargo install "cargo-deny@${CARGO_DENY_VERSION}" --locked
  fi
}

deny_main() {
  if ! has_cargo || [ ! -f deny.toml ] || ! has_members; then
    echo "skip: Cargo.toml, deny.toml or a member crate is missing; main deny skipped"
    return 0
  fi
  ensure_cargo_deny
  echo "== cargo deny (main workspace)"
  cargo deny --locked check advisories bans licenses sources
}

# RUSTSEC-2026-0594 の ignore（servo-host/deny.toml）の前提を検査する。
# cargo-deny の ignore は advisory ID 単位で版にも feature にも絞れないため、ここで次を確かめる。
#   - cookie 0.16 系（webdriver 経由で上げられない）は private feature が無効
#   - それ以外の cookie は修正版の 0.18.3 以上（プレリリースは拒否）
# 入力は `cargo metadata --locked --format-version 1` の JSON（全ターゲットで解決した feature を持つ）。
# 読めない・cookie が見つからないときも失敗させる（fail-closed）。
check_cookie_rustsec_2026_0594() {
  jq -er '
    [.packages[] | select(.name == "cookie") | {id, version}] as $pkgs
    | if ($pkgs | length) == 0 then error("no cookie package in cargo metadata") else . end
    | [.resolve.nodes[] | {key: .id, value: .features}] | from_entries as $feat
    | [$pkgs[]
       | .version as $v
       | ($feat[.id] // error("no resolve node for cookie \($v)")) as $f
       | if ($v | test("^0\\.16\\.[0-9]+$")) then
           (if ($f | index("private")) or ($f | index("secure"))
            then "cookie \($v) has the private feature enabled" else empty end)
         elif ($v | test("^[0-9]+\\.[0-9]+\\.[0-9]+$") | not) then
           "cookie \($v) is a pre-release or unparsable version"
         elif ($v | split(".") | map(tonumber)) < [0, 18, 3] then
           "cookie \($v) is affected by RUSTSEC-2026-0594; update it to 0.18.3 or later"
         else empty end]
    | if length == 0 then "ok" else (map("error: " + .) | join("\n") + "\n") | halt_error(1) end
  ' "$1"
}

# 上の検査が崩れを検出できることを、合成した metadata で毎回確かめる（最小の自己テスト）。
# 一時ディレクトリを EXIT trap で消すため、本体はサブシェルで動かす。
selftest_cookie_rustsec_2026_0594() (
  rc=0
  tmp="$(mktemp -d)"
  trap 'rm -rf "${tmp}"' EXIT
  meta() { printf '{"packages":[{"name":"cookie","id":"a","version":"%s"},{"name":"cookie","id":"b","version":"%s"}],"resolve":{"nodes":[{"id":"a","features":[%s]},{"id":"b","features":[]}]}}' "$1" "$2" "$3"; }
  meta 0.16.2 0.18.3 '' >"${tmp}/ok"
  meta 0.16.2 0.18.3 '"private"' >"${tmp}/private"
  meta 0.16.2 0.18.2 '' >"${tmp}/old"
  meta 0.16.2 0.18.3-alpha.1 '' >"${tmp}/pre"
  meta 0.16.2 0.18.3 '"secure"' >"${tmp}/secure"
  printf 'not json' >"${tmp}/broken"
  printf '{"packages":[],"resolve":{"nodes":[]}}' >"${tmp}/nocookie"
  printf '{"packages":[{"name":"cookie","id":"a","version":"0.18.3"}],"resolve":{"nodes":[]}}' >"${tmp}/nonode"
  check_cookie_rustsec_2026_0594 "${tmp}/ok" >/dev/null 2>&1 || rc=1
  for f in private secure old pre broken nocookie nonode; do
    if check_cookie_rustsec_2026_0594 "${tmp}/${f}" >/dev/null 2>&1; then rc=1; fi
  done
  if [ "${rc}" -ne 0 ]; then
    echo "error: self-test of the RUSTSEC-2026-0594 check failed" >&2
  fi
  exit "${rc}"
)

# servo-host の cargo metadata を一時ファイルへ書き、上の検査にかける。EXIT trap のためサブシェルで動かす。
check_servo_host_cookie_rustsec_2026_0594() (
  meta="$(mktemp)"
  trap 'rm -f "${meta}"' EXIT
  cargo metadata --manifest-path servo-host/Cargo.toml --locked --format-version 1 >"${meta}" || exit 1
  check_cookie_rustsec_2026_0594 "${meta}" >&2
)

deny_servo_host() {
  if [ ! -f servo-host/Cargo.toml ]; then
    echo "skip: servo-host/Cargo.toml is missing; servo-host deny skipped"
    return 0
  fi
  if [ ! -f servo-host/deny.toml ]; then
    echo "error: servo-host/Cargo.toml exists but servo-host/deny.toml is missing" >&2
    return 1
  fi
  # RUSTSEC-2026-0594 の前提の検査が使う jq を、時間のかかる cargo deny の前に確かめる
  require_cmd jq "needed for the RUSTSEC-2026-0594 check"
  ensure_cargo_deny
  echo "== cargo deny (servo-host)"
  # --config を明示し、deny.toml 欠落時に本体の設定へ暗黙に落ちないようにする
  cargo deny --manifest-path servo-host/Cargo.toml --config servo-host/deny.toml --locked \
    check advisories bans licenses sources
  echo "== RUSTSEC-2026-0594 ignore preconditions (servo-host)"
  selftest_cookie_rustsec_2026_0594
  if ! check_servo_host_cookie_rustsec_2026_0594; then
    echo "error: revisit the RUSTSEC-2026-0594 ignore in servo-host/deny.toml" >&2
    return 1
  fi
}

if [ "${mode}" = "all" ]; then
  deny_main
fi
deny_servo_host
