#!/usr/bin/env bash
#
# 公式の toHaveScreenshot() で見た目の比較を実 Servo ホストで回す入口（#2047・CDP-8・RENDER-9。手動・CI 対象外）。
# 呼び出し元は Makefile の test-playwright-visual。@playwright/test（exact 固定版）を mktemp -d へ導入し、
# 推移依存の playwright・playwright-core と合わせた 3 つだけが指定の版・integrity で入ったことを検証してから、
# cli の example（real_host.rs の playwright-visual）で 3 段を回す。install script は実行せず、ブラウザ本体も取得しない。
# 要 node/npm/cargo・ネットワーク、FANDHE_BROWSER_RENDER_HOST（ホストのバイナリ）。
#
# 使い方: visual.sh <版> <playwright-core の integrity> <playwright の integrity> <@playwright/test の integrity> <画像の保存先>
set -euo pipefail

if [ "$#" -ne 5 ]; then
  echo "usage: visual.sh <playwright-version> <core-integrity> <playwright-integrity> <test-integrity> <shot-dir>" >&2
  exit 2
fi
PW_VERSION="$1"
if ! [[ "$PW_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "error: playwright version must be exact x.y.z: $PW_VERSION" >&2
  exit 2
fi
for integrity in "$2" "$3" "$4"; do
  if ! [[ "$integrity" =~ ^sha512-[A-Za-z0-9+/]+=*$ ]]; then
    echo "error: integrity must be an sha512 SRI string" >&2
    exit 2
  fi
done
for cmd in node npm cargo; do
  command -v "$cmd" >/dev/null 2>&1 || { echo "error: $cmd not found" >&2; exit 1; }
done
mkdir -p "$5"
SHOT_DIR="$(cd "$5" && pwd)"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
WORK="$(mktemp -d)"
cleanup() { rm -rf "$WORK"; }
trap cleanup EXIT

(cd "$WORK" && PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1 npm install --no-save --no-audit --no-fund --ignore-scripts \
  "@playwright/test@$PW_VERSION" >/dev/null)
node "$SCRIPT_DIR/../playwright-trace/verify-install.mjs" "$WORK" \
  @playwright/test "$PW_VERSION" "$4" playwright "$PW_VERSION" "$3" playwright-core "$PW_VERSION" "$2"

cd "$REPO_ROOT"
FANDHE_PLAYWRIGHT_MODULE_DIR="$WORK" FANDHE_PLAYWRIGHT_SHOT_DIR="$SHOT_DIR" \
  cargo run --locked -p fandhe-browser-cli --features fandhe-browser-cdp/test-support --example cdp_client_real_host -- playwright-visual
echo "images: $SHOT_DIR/baseline.png $SHOT_DIR/changed-actual.png $SHOT_DIR/changed-diff.png"
