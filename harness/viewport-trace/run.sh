#!/usr/bin/env bash
#
# Playwright・Puppeteer が既定のビューポートで送る画面サイズまわりの CDP を集める（TASK-133・#1623、
# ビヘイビア RENDER-8・CDP-2・CDP-3・MS-12）。手動専用（npm レジストリへ出る。CI には組み込まない）。
#
# 1. playwright-core・puppeteer-core を scripts/versions.sh の版で別々の mktemp -d へ npm install --no-save --ignore-scripts
#    する（リポに package.json・lockfile・node_modules は残さない。ブラウザ本体は取得しない）。最上位の版・integrity は
#    harness/endpoint-swap/verify_install.mjs が検証し、導入された全パッケージは結果の meta に残す
# 2. 接続先ごと・ライブラリごとに接続先を新しく起動し、trace.mjs を実行して止める
#    - fandhe-browser: cdp crate の examples/trace_server（一時プロファイル・127.0.0.1 の空きポート）
#    - chromium（--chromium 指定時のみ）: 一時プロファイルの headless Chromium。fandhe-browser では未実装の応答で
#      止まる段階の先（goto・selector）でも追加の送信が無いかを確かめるための参照
# 3. 結果は results/<library>-<target>.jsonl（既存があれば --force が要る）
# --self-test は 1 の導入の後に self-test.mjs を実行して終わる（中継に使う ws を導入済みの puppeteer-core から引くため）
#
# 使い方: run.sh [--chromium <実行ファイル>] [--force] | run.sh --self-test（Linux・macOS のみ）
# SEC-2: UA・ヘッダ・フィンガープリントは変えない。Chromium は既定の UA のまま headless で起動する。
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
# shellcheck source=../../scripts/versions.sh
. "$REPO_ROOT/scripts/versions.sh"

# Unix 専用。trace_server の非 Unix 向けの実装は起動直後に終了する（Windows の Profile::open が未対応。XOS-7・#295）ため、
# 導入・ビルドの前に止める。
case "$(uname -s)" in
  MINGW* | MSYS* | CYGWIN*) echo "error: run.sh is Unix-only (trace_server does not run on Windows)" >&2; exit 2 ;;
esac

CHROMIUM=""
FORCE=()
SELF_TEST=0
while [ $# -gt 0 ]; do
  case "$1" in
    --chromium) [ $# -ge 2 ] || { echo "error: --chromium requires a value" >&2; exit 2; }; CHROMIUM="$2"; shift 2 ;;
    --force) FORCE=(--force); shift ;;
    --self-test) SELF_TEST=1; shift ;;
    *) echo "error: unknown argument: $1" >&2; exit 2 ;;
  esac
done
if [ -n "$CHROMIUM" ]; then
  # スラッシュの無い値は PATH から探す。解決したパスを検証と起動の両方に使う（別の実行ファイルを起動しないため）
  resolved="$(command -v -- "$CHROMIUM" 2>/dev/null || true)"
  if [ -z "$resolved" ] || [ -d "$resolved" ] || ! [ -x "$resolved" ]; then
    echo "error: chromium executable not found or not executable: $CHROMIUM" >&2
    exit 2
  fi
  case "$resolved" in /*) ;; *) resolved="$PWD/$resolved" ;; esac
  CHROMIUM="$resolved"
fi
for cmd in node npm cargo; do
  command -v "$cmd" >/dev/null 2>&1 || { echo "error: $cmd not found" >&2; exit 1; }
done

WORK="$(mktemp -d)"
PID=""
stop_target() {
  if [ -n "$PID" ]; then
    kill "$PID" 2>/dev/null || true
    wait "$PID" 2>/dev/null || true
    PID=""
  fi
}
cleanup() {
  stop_target
  rm -rf "$WORK"
}
trap cleanup EXIT

install_lib() { # $1=package $2=version $3=integrity $4=verify の追加フラグ
  local dir="$WORK/$1"
  mkdir -p "$dir"
  (cd "$dir" && PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1 PUPPETEER_SKIP_DOWNLOAD=1 npm install --no-save --no-audit --no-fund --ignore-scripts "$1@$2" >/dev/null)
  # shellcheck disable=SC2086
  node "$REPO_ROOT/harness/endpoint-swap/verify_install.mjs" "$dir" "$1" "$2" "$3" $4 >"$dir/packages.json"
}
install_lib playwright-core "$PLAYWRIGHT_VERSION" "$PLAYWRIGHT_INTEGRITY" ""
install_lib puppeteer-core "$PUPPETEER_VERSION" "$PUPPETEER_INTEGRITY" --allow-transitive
if [ "$SELF_TEST" = 1 ]; then
  node "$SCRIPT_DIR/self-test.mjs" --ws-module-dir "$WORK/puppeteer-core"
  exit 0
fi

(cd "$REPO_ROOT" && cargo build -p fandhe-browser-cdp --example trace_server)
TARGET_DIR="$(cd "$REPO_ROOT" && cargo metadata --format-version 1 --no-deps \
  | node -e 'let s="";process.stdin.on("data",d=>s+=d).on("end",()=>console.log(JSON.parse(s).target_directory))')"

# 接続先を起動して ENDPOINT に http://127.0.0.1:<port> を入れる。$1=fandhe-browser|chromium
start_target() {
  local log="$WORK/$1.out"
  : >"$log"
  ENDPOINT=""
  if [ "$1" = "fandhe-browser" ]; then
    # trace_server の一時プロファイルは temp_dir 配下に作られる。SIGTERM 停止では自前の削除に届かないため $WORK 配下へ向ける
    mkdir -p "$WORK/tmp"
    TMPDIR="$WORK/tmp" "$TARGET_DIR/debug/examples/trace_server" >"$log" 2>"$WORK/$1.err" &
    PID=$!
    for _ in $(seq 1 100); do
      ENDPOINT="$(sed -n 's/^listening \(127\.0\.0\.1:[0-9][0-9]*\)$/http:\/\/\1/p' "$log" | head -n 1)"
      [ -n "$ENDPOINT" ] && return 0
      sleep 0.1
    done
  else
    # ポートは Chromium 自身に割り当てさせ、専用プロファイルの DevToolsActivePort（1 行目がポート）から読む
    # （空きポートを先に調べてから渡すと、その間に別プロセスが同じポートを取り得るため）
    local profile port
    profile="$(mktemp -d "$WORK/chromium.XXXXXX")"
    "$CHROMIUM" --headless=new --remote-debugging-address=127.0.0.1 --remote-debugging-port=0 --user-data-dir="$profile" \
      --no-first-run --no-default-browser-check about:blank >"$log" 2>&1 &
    PID=$!
    for _ in $(seq 1 100); do
      port="$(head -n 1 "$profile/DevToolsActivePort" 2>/dev/null || true)"
      if [[ "$port" =~ ^[1-9][0-9]{0,4}$ ]]; then
        ENDPOINT="http://127.0.0.1:$port"
        return 0
      fi
      sleep 0.1
    done
  fi
  echo "error: $1 did not become ready" >&2
  return 1
}

TARGETS=(fandhe-browser)
[ -z "$CHROMIUM" ] || TARGETS+=(chromium)
mkdir -p "$SCRIPT_DIR/results"
for target in "${TARGETS[@]}"; do
  for lib in playwright puppeteer; do
    if [ "$lib" = playwright ]; then pkg=playwright-core ver="$PLAYWRIGHT_VERSION"; else pkg=puppeteer-core ver="$PUPPETEER_VERSION"; fi
    out="$SCRIPT_DIR/results/$lib-$target.jsonl"
    start_target "$target"
    node "$SCRIPT_DIR/trace.mjs" --library "$lib" --target "$target" --endpoint "$ENDPOINT" \
      --module-dir "$WORK/$pkg" --ws-module-dir "$WORK/puppeteer-core" --version "$ver" --packages-file "$WORK/$pkg/packages.json" --out "$out" ${FORCE[@]+"${FORCE[@]}"}
    stop_target
    echo "trace written: $out"
  done
done
