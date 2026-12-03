#!/usr/bin/env bash
#
# 実 Puppeteer の接続試験を、撮影まで実 Servo ホストで通す入口（#1793・CDP-3・CDP-8。手動・CI 対象外）。
# 環境変数 FANDHE_BROWSER_RENDER_HOST に Servo ホストのバイナリを渡す。サーバーは ../playwright-connect/real_host.rs。
# puppeteer-core（scripts/versions.sh の固定版）を mktemp -d へ install script なしで導入し、版と integrity を確かめる。
#
# 使い方: run.sh <PNG の保存先>
set -euo pipefail

if [ "$#" -ne 1 ]; then
  echo "usage: run.sh <shot-dir>" >&2
  exit 2
fi
mkdir -p "$1"
SHOT_DIR="$(cd "$1" && pwd)"
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
# shellcheck source=../../scripts/versions.sh
. scripts/versions.sh

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
(cd "$WORK" && PUPPETEER_SKIP_DOWNLOAD=1 npm install --no-save --no-audit --no-fund --ignore-scripts \
  "puppeteer-core@$PUPPETEER_VERSION" >/dev/null)
node harness/endpoint-swap/verify_install.mjs "$WORK" puppeteer-core "$PUPPETEER_VERSION" "$PUPPETEER_INTEGRITY" --allow-transitive

NODE_PATH="$WORK/node_modules" FANDHE_PUPPETEER_SHOT_DIR="$SHOT_DIR" \
  cargo run --locked -p fandhe-browser-cli --features fandhe-browser-cdp/test-support --example cdp_client_real_host -- puppeteer
