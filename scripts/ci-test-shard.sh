#!/usr/bin/env bash
#
# ubuntu の `cargo test --workspace --all-features` を 2 つのジョブ（.github/workflows/ci.yml の
# `rust-test-ubuntu`・`rust-test-ubuntu-engines`）で分けて実行するための、テスト対象の振り分け。
# 1 ジョブでは PR の CI の最長（504〜707 秒。うちテストの実行が約 430 秒）だったため、
# JS エンジン別の結合テストを別ジョブへ出して並列にする（オーナー判断 2026-11-30。
# .claude/rules/github-actions.md「必須チェックとジョブ名」の例外 3）。
#
# 振り分けの規則（`cargo metadata --no-deps` の target から毎回作る。手書きの一覧を持たない）:
#   engines: kind が test（結合テスト）で `test = true`、名前が `_boa`・`_v8` で終わるか
#            `boa_`・`v8_` で始まる（`^(boa|v8)_|_(boa|v8)$`）もの
#   main:    それ以外のすべて。lib（`--lib`）・`test = true` の bin・example・bench と、engines に
#            当たらない結合テスト、doc test（`--doc`。cargo は `--doc` を他の対象指定と混ぜられないため
#            別に呼ぶ）。新しく足した結合テストは名前で engines に当たらない限り main に入るため、
#            どちらのジョブからも漏れない（fail-closed）
#   どちらにも入れないもの: `test = false` の結合テスト（`real_host` など。既定の `cargo test` も
#            実行しない）・`test = false` の example・bench（既定の `cargo test` はビルドだけ）
# 振り分けは名前だけで決めるため、同じ名前の結合テストが複数の crate にあっても（`state` など）同じ
# ジョブに入り、`--test <name>` は該当する crate すべてで実行される。
#
# feature の解決を変えないため、パッケージの選択（`-p`）は使わず、`--workspace --all-features` に
# target の選択（`--lib`・`--test` 等）を足して呼ぶ。`-p` で選ぶと workspace 全体で統一されていた
# 依存の feature（serde・tokio 等）が変わり、cache の依存を作り直して別の構成を検査することになる。
# 両ジョブは先に既定の `cargo test --workspace --all-features --no-run` で全 target をビルドする
# （ci.yml のステップ。example のビルド確認と、別 crate のバイナリを使うテストのため）。
#
# lib が `test = false` のとき・engines が 0 件のときは、規則の見直しが要るため失敗する。
# 要 jq・cargo。
#
# 使い方:
#   scripts/ci-test-shard.sh list <main|engines>   cargo test に渡す target の選択を 1 行 1 引数で出す
#   scripts/ci-test-shard.sh run <main|engines>    上の選択で cargo test を実行する（main は doc test も）
#   scripts/ci-test-shard.sh --self-test           合成の metadata で振り分けを検証する
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=./lib.sh
source "${DIR}/lib.sh"

usage() {
  echo "usage: scripts/ci-test-shard.sh {list|run} {main|engines} | --self-test" >&2
  exit 2
}

# partition <metadata.json> <shard>: cargo test の target 選択の引数を 1 行ずつ出す。
partition() {
  local metadata="$1" shard="$2" out
  # Windows の jq の CRLF 出力に備えて CR を落とす（ci-prune-target.sh と同じ扱い）。
  out="$(jq -r --arg shard "${shard}" '
    def engine: test("^(boa|v8)_|_(boa|v8)$");
    def libkind: any(.[]; . == "lib" or . == "rlib" or . == "dylib" or . == "cdylib" or . == "staticlib" or . == "proc-macro");
    [.packages[].targets[]] as $t
    | if ([$t[] | select(.kind | libkind) | select(.test != true)] | length) > 0 then
        error("lib target with test = false is not supported by the shard rules")
      else . end
    | if $shard == "engines" then
        [$t[] | select((.kind | index("test")) and .test == true and (.name | engine)) | "--test=\(.name)"]
        | if length == 0 then error("no engine test target matched") else . end
      else
        ["--lib"]
        + [$t[] | select((.kind | index("bin")) and .test == true) | "--bin=\(.name)"]
        + [$t[] | select((.kind | index("example")) and .test == true) | "--example=\(.name)"]
        + [$t[] | select((.kind | index("bench")) and .test == true) | "--bench=\(.name)"]
        + [$t[] | select((.kind | index("test")) and .test == true and ((.name | engine) | not))
            | "--test=\(.name)"]
      end
    | unique_by(.) | .[]
  ' "${metadata}" | tr -d '\r')" || return 1
  printf '%s\n' "${out}"
}

if [ "${1:-}" = "--self-test" ]; then
  [ "$#" -eq 1 ] || usage
  require_cmd jq "required by ci-test-shard.sh --self-test"
  tmp="$(mktemp -d)"
  trap 'rm -rf -- "${tmp}"' EXIT
  ng=0
  cat > "${tmp}/ok.json" <<'JSON'
{"packages":[
 {"name":"a","targets":[
  {"name":"a","kind":["lib"],"test":true},
  {"name":"build-script-build","kind":["custom-build"],"test":false},
  {"name":"js_shim_boa","kind":["test"],"test":true},
  {"name":"page_runner_v8","kind":["test"],"test":true},
  {"name":"boa_worker","kind":["test"],"test":true},
  {"name":"v8_worker","kind":["test"],"test":true},
  {"name":"state","kind":["test"],"test":true},
  {"name":"aboard","kind":["test"],"test":true},
  {"name":"page_v8_mid","kind":["test"],"test":true},
  {"name":"no_engine","kind":["test"],"test":true},
  {"name":"real_host_v8","kind":["test"],"test":false},
  {"name":"spike","kind":["example"],"test":true},
  {"name":"tool","kind":["example"],"test":false},
  {"name":"tested_bench","kind":["bench"],"test":true},
  {"name":"plain_bench","kind":["bench"],"test":false}]},
 {"name":"b","targets":[
  {"name":"b","kind":["lib"],"test":true},
  {"name":"b-cli","kind":["bin"],"test":true},
  {"name":"b-tool","kind":["bin"],"test":false},
  {"name":"state","kind":["test"],"test":true},
  {"name":"runtime_evaluate_boa","kind":["test"],"test":true}]}]}
JSON
  expect_main=$'--bench=tested_bench\n--bin=b-cli\n--example=spike\n--lib\n--test=aboard\n--test=no_engine\n--test=page_v8_mid\n--test=state'
  expect_engines=$'--test=boa_worker\n--test=js_shim_boa\n--test=page_runner_v8\n--test=runtime_evaluate_boa\n--test=v8_worker'
  got="$(partition "${tmp}/ok.json" main)"
  if [ "${got}" != "${expect_main}" ]; then
    printf 'NG(self-test): main shard mismatch\n--- expected\n%s\n--- got\n%s\n' "${expect_main}" "${got}" >&2
    ng=1
  fi
  got="$(partition "${tmp}/ok.json" engines)"
  if [ "${got}" != "${expect_engines}" ]; then
    printf 'NG(self-test): engines shard mismatch\n--- expected\n%s\n--- got\n%s\n' "${expect_engines}" "${got}" >&2
    ng=1
  fi
  # lib の test = false と、engines が 0 件は失敗する（fail-closed）。
  jq '.packages[0].targets[0].test = false' "${tmp}/ok.json" > "${tmp}/lib-off.json"
  if partition "${tmp}/lib-off.json" main >/dev/null 2>&1; then
    echo "NG(self-test): lib with test = false unexpectedly accepted" >&2
    ng=1
  fi
  jq '.packages |= map(.targets |= map(select((.name | test("boa|v8")) | not)))' "${tmp}/ok.json" > "${tmp}/no-engine.json"
  if partition "${tmp}/no-engine.json" engines >/dev/null 2>&1; then
    echo "NG(self-test): empty engines shard unexpectedly accepted" >&2
    ng=1
  fi
  # 不正な引数は終了コード 2。
  for bad in "list" "list other" "run" "list main extra"; do
    # shellcheck disable=SC2086 # 引数の分割を意図している
    if (bash "${BASH_SOURCE[0]}" ${bad} >/dev/null 2>&1); then
      echo "NG(self-test): invalid arguments unexpectedly accepted: ${bad}" >&2
      ng=1
    fi
  done
  if [ "${ng}" -ne 0 ]; then
    echo "NG: ci-test-shard.sh self-test failed" >&2
    exit 1
  fi
  echo "OK: ci-test-shard.sh self-test passed"
  exit 0
fi

[ "$#" -eq 2 ] || usage
mode="$1"
shard="$2"
case "${shard}" in
  main | engines) ;;
  *) usage ;;
esac
case "${mode}" in
  list | run) ;;
  *) usage ;;
esac

require_cmd jq "required by ci-test-shard.sh"
require_cmd cargo "required by ci-test-shard.sh"
tmp="$(mktemp -d)"
trap 'rm -rf -- "${tmp}"' EXIT
cargo metadata --no-deps --format-version 1 > "${tmp}/metadata.json"
selection="$(partition "${tmp}/metadata.json" "${shard}")"
args=()
while IFS= read -r a; do
  [ -n "${a}" ] && args+=("${a}")
done <<< "${selection}"
if [ "${#args[@]}" -eq 0 ]; then
  echo "error: empty test selection for shard ${shard}" >&2
  exit 1
fi

if [ "${mode}" = "list" ]; then
  printf '%s\n' "${args[@]}"
  exit 0
fi

log "shard ${shard}: cargo test --workspace --all-features ${args[*]}"
cargo test --workspace --all-features "${args[@]}"
if [ "${shard}" = "main" ]; then
  cargo test --workspace --all-features --doc
fi
