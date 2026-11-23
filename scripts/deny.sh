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

# RUSTSEC-2026-0594 の ignore（servo-host/deny.toml）の前提を Cargo.lock で検査する。
# cargo-deny の ignore は advisory ID 単位で版にも feature にも絞れないため、ここで次を確かめる。
#   - cookie 0.16 系（webdriver 経由で上げられない）は private feature が無効（依存に aes-gcm・rand が無い）
#   - それ以外の cookie は修正版の 0.18.3 以上
# Cargo.lock は全ターゲットの依存をまとめて記録し、有効な optional 依存だけを載せる。
check_cookie_rustsec_2026_0594() {
  awk '
    function flush() {
      if (name != "cookie") return
      n = split(ver, v, ".")
      if (v[1] == 0 && v[2] == 16) {
        if (bad != "") { printf "cookie %s depends on%s (private feature enabled)\n", ver, bad; err = 1 }
      } else if (v[1] == 0 && (v[2] < 18 || (v[2] == 18 && v[3] < 3))) {
        printf "cookie %s is affected by RUSTSEC-2026-0594; update it to 0.18.3 or later\n", ver; err = 1
      }
    }
    /^\[\[package\]\]/ { flush(); name = ""; ver = ""; bad = ""; next }
    /^name = / { gsub(/"/, "", $3); name = $3 }
    /^version = / { gsub(/"/, "", $3); ver = $3 }
    /^ "(aes-gcm|rand)[ "]/ { d = $1; gsub(/[",]/, "", d); bad = bad " " d }
    END { flush(); exit err }
  ' "$1"
}

# 上の検査が崩れを検出できることを、合成した lock で毎回確かめる（最小の自己テスト）。
selftest_cookie_rustsec_2026_0594() {
  local tmp
  tmp="$(mktemp -d)"
  printf '[[package]]\nname = "cookie"\nversion = "0.16.2"\ndependencies = [\n "time",\n]\n\n[[package]]\nname = "cookie"\nversion = "0.18.3"\n' >"${tmp}/ok"
  printf '[[package]]\nname = "cookie"\nversion = "0.16.2"\ndependencies = [\n "aes-gcm",\n]\n' >"${tmp}/private"
  printf '[[package]]\nname = "cookie"\nversion = "0.18.2"\n' >"${tmp}/old"
  local rc=0
  check_cookie_rustsec_2026_0594 "${tmp}/ok" >/dev/null || rc=1
  check_cookie_rustsec_2026_0594 "${tmp}/private" >/dev/null && rc=1
  check_cookie_rustsec_2026_0594 "${tmp}/old" >/dev/null && rc=1
  rm -rf "${tmp}"
  if [ "${rc}" -ne 0 ]; then
    echo "error: self-test of the RUSTSEC-2026-0594 lock check failed" >&2
  fi
  return "${rc}"
}

deny_servo_host() {
  if [ ! -f servo-host/Cargo.toml ]; then
    echo "skip: servo-host/Cargo.toml is missing; servo-host deny skipped"
    return 0
  fi
  if [ ! -f servo-host/deny.toml ]; then
    echo "error: servo-host/Cargo.toml exists but servo-host/deny.toml is missing" >&2
    return 1
  fi
  ensure_cargo_deny
  echo "== cargo deny (servo-host)"
  # --config を明示し、deny.toml 欠落時に本体の設定へ暗黙に落ちないようにする
  cargo deny --manifest-path servo-host/Cargo.toml --config servo-host/deny.toml --locked \
    check advisories bans licenses sources
  echo "== RUSTSEC-2026-0594 ignore preconditions (servo-host/Cargo.lock)"
  selftest_cookie_rustsec_2026_0594
  if ! check_cookie_rustsec_2026_0594 servo-host/Cargo.lock >&2; then
    echo "error: revisit the RUSTSEC-2026-0594 ignore in servo-host/deny.toml" >&2
    return 1
  fi
}

if [ "${mode}" = "all" ]; then
  deny_main
fi
deny_servo_host
