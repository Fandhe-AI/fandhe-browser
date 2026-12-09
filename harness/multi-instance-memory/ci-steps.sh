#!/usr/bin/env bash
#
# xos-measure.yml の multi-instance-memory ジョブが呼ぶ入力検証と集計（#1896・#1977。PERF-4・MEAS-6）。
#   refs           環境変数 MIM_REFS（40 桁の SHA を空白区切りで 0〜5 個）を検証し、1 行に 1 件ずつ出す。
#                  改行を含む入力は拒む（read が 1 行目しか読まず、後ろを黙って捨てるため）。
#                  重複も拒む（同じ SHA の worktree は 2 つ作れず、ビルドの途中で落ちるため）
#   summary <dir>  <dir>/*.json の results を Markdown の表で出す。JSON が 0 件なら `no results` と出して終了コード 1
# 終了コード: 0 成功 / 1 入力の拒否・結果なし・使用エラー
set -euo pipefail

die() { echo "error: $*" >&2; exit 1; }

case "${1:-}" in
  refs)
    [[ "${MIM_REFS:-}" != *[$'\n\r']* ]] || die "mim_refs must be a single line"
    read -r -a refs <<<"${MIM_REFS:-}"
    [ "${#refs[@]}" -le 5 ] || die "mim_refs accepts at most 5 commits"
    [ "${#refs[@]}" -gt 0 ] || exit 0
    for r in "${refs[@]}"; do
      [[ "$r" =~ ^[0-9a-f]{40}$ ]] || die "mim_refs must be 40-hex SHAs (got: $r)"
    done
    dup="$(printf '%s\n' "${refs[@]}" | sort | uniq -d)"
    [ -z "$dup" ] || die "mim_refs has duplicate SHAs: $dup"
    printf '%s\n' "${refs[@]}"
    ;;
  summary)
    dir="${2:-}"
    [ -n "$dir" ] || die "usage: ci-steps.sh summary <dir>"
    shopt -s nullglob
    files=("$dir"/*.json)
    if [ "${#files[@]}" -eq 0 ]; then
      echo "no results (0 result JSON files in ${dir})"
      exit 1
    fi
    echo "| 対象 | 条件 | PSS KiB | RSS KiB | プロセス数 |"
    echo "| ---- | ---- | ------- | ------- | ---------- |"
    for f in "${files[@]}"; do
      jq -r --arg f "$(basename "$f" .json)" \
        '.results[] | "| \($f) | \(.condition) | \(.pss_kib) | \(.rss_kib) | \(.processes) |"' "$f"
    done
    ;;
  *) die "usage: ci-steps.sh refs | summary <dir>" ;;
esac
