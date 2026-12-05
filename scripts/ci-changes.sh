#!/usr/bin/env bash
# PR の変更ファイル一覧から CI の重いジョブ群を走らせる必要があるかを判定する正本スクリプト（.claude/rules/ci.md「docs-only 判定」・
# XOS-1・REPAIR-5・REPAIR-6）。呼び出し元は ci.yml の changes ジョブ。push（main）・workflow_dispatch・merge_group の全実行扱いと
# git diff 失敗時の fail-closed はワークフロー側で扱い、本スクリプトは「ファイル一覧 -> rust= / harness= / servo= / native=」の純粋な判定だけを担う。
# 使い方: printf '%s\n' docs/a.md crates/x/src/lib.rs | scripts/ci-changes.sh / scripts/ci-changes.sh --self-test（ローカルで検証できる）
# 入力: 標準入力に 1 行 1 パス（ルート相対。1 行も無ければ 4 軸すべて true）。出力: `rust=` `harness=` `servo=` `native=`（各 true|false）の
#   4 行（GITHUB_OUTPUT へ追記できる形式）。macOS・Windows ジョブを pull_request で走らせるかはワークフロー側が決める（.claude/rules/ci.md「3 OS CI」）。
# 判定（fail-closed。どれにも当てはまらないパスは rust=true）:
#   1. ビルド・検査に影響しうるパス（crates・Cargo.*・.github・scripts・Makefile・deny.toml・rust-toolchain.toml・benches・tests・
#      Dockerfile・compose.yaml）-> rust=true
#   2. harness/ 配下 -> harness=true。Rust から読まれないと確認済みのディレクトリ（binary-size・render-screenshot・cold-start・
#      multi-instance-memory・container-memory・cli-conformance・endpoint-swap・egress-isolation）以外は rust=true も立てる
#   3. docs 扱いの allowlist（*.md・docs/・.claude/・.agents/・LICENSE-*・NOTICE・skills-lock.json・lint 設定ファイル類）-> 変えない。4. 上記以外 -> rust=true
#   5. servo（独立の軸。TASK-38・RENDER-1・servo-host-design.md §6.1）: servo-host/*・crates/fandhe-browser-render/*・
#      docs/design/render-host-protocol*・scripts/*・.github/*・rust-toolchain.toml、cdp_real_host にリンクされる crate
#      （core・js・profile・ai・cdp）の src・Cargo.toml と cdp_real_host 自身 -> servo=true。servo-host/* だけの変更は
#      rust=false（別 workspace・別 Cargo.lock でルート Cargo.toml が exclude。分離は check-servo-host-isolation.sh が検証）
#   6. native（独立の軸。pull_request で rust-test-macos・rust-test-windows まで走らせるか）: crates/fandhe-browser-profile/ または
#      .cargo/ 配下の変更、または環境変数 CI_CHANGES_RS_DIFF_FILE の diff（`git diff -U0 -- '*.rs'`）の追加・削除行に単語境界つき
#      （POSIX 文字クラスで表現）の windows / unix / target_os / target_family を含むとき true（cfg( 行分割でも拾うため過検出は安全側）。
#      diff が指定されて読めなければ true（fail-closed）、未指定ならパス判定のみ（自己テスト用）
# bash の case の `*` は `/` もまたぐため、`*.md` は任意階層、`docs/*` は docs/spec（submodule）を含む docs/ 配下全体に一致する。
set -euo pipefail

# 追加・削除行に OS 分岐のキーワードを含むかを diff ファイルから判定する（native 軸 6b）。
# $1: unified diff のパス。ヘッダー行（+++ / ---）は対象外。読めない場合は 2 を返す。
diff_has_os_cfg() {
  [ -r "$1" ] || return 2
  local rc=0
  grep -E '^[+-]' -- "$1" | grep -vE '^(\+\+\+|---)' \
    | grep -qE '(^|[^[:alnum:]_])(windows|unix)([^[:alnum:]_]|$)|target_os|target_family' || rc=$?
  # grep -q: 0=一致 1=不一致 それ以外=エラー（fail-closed のため 2 に寄せる）
  case "$rc" in 0) return 0 ;; 1) return 1 ;; *) return 2 ;; esac
}

# 1 行 1 パスの入力を判定して `rust=` / `harness=` / `servo=` / `native=` を出力する。
classify() {
  local rust=false harness=false servo=false native=false seen=false path
  while IFS= read -r path || [ -n "$path" ]; do
    # 末尾の CR を除去（Windows 由来の改行混入対策）。空行は無視する
    path="${path%$'\r'}"
    [ -n "$path" ] || continue
    seen=true
    case "$path" in
      # docs/design/ はテスト・ビルドが include_str! / read_to_string で読む（host-api.schema.json・
      # mcp-token-reduction-report.md 等）ため、*.md・docs/* より前で rust 扱いにする
      crates/* | Cargo.* | .github/* | scripts/* | Makefile | deny.toml | \
        rust-toolchain.toml | benches/* | tests/* | Dockerfile | compose.yaml | \
        docs/design/*)
        rust=true
        ;;
      # Rust のテスト・ビルドから読まれないと確認済みの harness ディレクトリだけを harness のみ扱い
      # にする。それ以外の harness/ 配下（compat_fixtures・playwright-trace 等の include_str! 入力、
      # workspace メンバーの wpt_subset_runner、未知の新規ディレクトリ）は rust も true（fail-closed）
      harness/binary-size/* | harness/render-screenshot/* | harness/cold-start/* | \
        harness/multi-instance-memory/* | harness/container-memory/* | harness/cli-conformance/* | \
        harness/endpoint-swap/* | harness/egress-isolation/*)
        harness=true
        ;;
      harness/*)
        rust=true
        harness=true
        ;;
      # servo-host/ は別 workspace で本体のビルド・テストは読まないため rust・harness は変えない
      # （servo 軸は下の 2 つ目の case で立てる）。未知のパスは従来どおり rust=true の *) に落ちるが、
      # servo-host/ だけはここで先に受けて rust=false を保つ
      # 例外: servo-host/deny.toml は make check-deny-license-reject（rust-lint）が読むため rust=true にする
      # （rust=false だと deny.toml だけの変更で canary が走らない fail-open になる）
      servo-host/deny.toml)
        rust=true
        ;;
      servo-host/*)
        ;;
      *.md | docs/* | .claude/* | .agents/* | LICENSE-* | NOTICE | \
        skills-lock.json | .markdownlint.jsonc | .yamllint | .editorconfig-checker.json | \
        commitlint.config.mjs | lefthook.yml)
        ;;
      *)
        rust=true
        ;;
    esac
    # servo 軸（独立判定）。servo-host/ はホスト本体、render crate は IPC 契約・fixture の置き場、
    # render-host-protocol* はプロトコル仕様・スキーマ、scripts/.github は CI と判定スクリプト自身、
    # rust-toolchain.toml はホストも使う toolchain の単一真実源（設計 §1.3）
    case "$path" in
      servo-host/* | crates/fandhe-browser-render/* | docs/design/render-host-protocol* | \
        scripts/* | .github/* | rust-toolchain.toml | .cargo/*)
        servo=true
        ;;
      # cdp_real_host（cli の結合テスト。servo-host-ubuntu が実行）にリンクされる crate の src・Cargo.toml と、
      # このテストが読むファイル。cli は bin だけでテストに src が入らないため、テストと Cargo.toml に限る。
      # 各 crate のほかのテスト・benches・examples・README は通しの挙動に入らないため立てない
      crates/fandhe-browser-core/src/* | crates/fandhe-browser-core/profiles/* | \
        crates/fandhe-browser-core/Cargo.toml | crates/fandhe-browser-js/src/* | \
        crates/fandhe-browser-js/Cargo.toml | crates/fandhe-browser-profile/src/* | \
        crates/fandhe-browser-profile/Cargo.toml | crates/fandhe-browser-ai/src/* | \
        crates/fandhe-browser-ai/Cargo.toml | crates/fandhe-browser-cdp/src/* | \
        crates/fandhe-browser-cdp/Cargo.toml | crates/fandhe-browser-cdp/tests/script_harness/fixture.rs | \
        crates/fandhe-browser-cli/tests/cdp_real_host* | crates/fandhe-browser-cli/Cargo.toml)
        servo=true
        ;;
      *) ;;
    esac
    # native 軸（独立判定）。profile crate はパス・ロック・FS 依存で OS 差が出やすい
    case "$path" in
      crates/fandhe-browser-profile/* | .cargo/*) native=true ;;
      *) ;;
    esac
  done
  if [ "$seen" = false ]; then
    rust=true
    harness=true
    servo=true
    native=true
  fi
  if [ -n "${CI_CHANGES_RS_DIFF_FILE:-}" ] && [ "$native" = false ]; then
    local drc=0
    diff_has_os_cfg "$CI_CHANGES_RS_DIFF_FILE" || drc=$?
    # 0=一致 2=読めない（fail-closed）-> native=true。1=不一致は据え置き
    [ "$drc" -eq 1 ] || native=true
  fi
  printf 'rust=%s\nharness=%s\nservo=%s\nnative=%s\n' "$rust" "$harness" "$servo" "$native"
}

# 自己テスト。期待値は「rust=<値> harness=<値> servo=<値>」の 1 行表記で比較する
# （native は expect_native で別に検証する。expect では native 行を除いて比較）。
self_test() {
  local fail=0
  expect() { # $1=ケース名 $2=期待値 $3=入力（改行区切り）
    local got
    got="$(printf '%s' "$3" | classify | grep -v '^native=' | tr '\n' ' ' | sed 's/ $//')"
    if [ "$got" = "$2" ]; then
      echo "OK(self-test): $1 -> $got"
    else
      echo "NG(self-test): $1 expected '$2' but got '$got'" >&2
      fail=1
    fi
  }
  expect_native() { # $1=ケース名 $2=期待 native 値 $3=入力パス $4=diff 内容（空=diff 未指定、__missing__=読めない diff）
    local got dfile="" tmp
    tmp="$(mktemp)"
    case "$4" in
      "") ;;
      __missing__) dfile="$tmp.absent" ;;
      *) printf '%s\n' "$4" > "$tmp"; dfile="$tmp" ;;
    esac
    got="$(printf '%s' "$3" | CI_CHANGES_RS_DIFF_FILE="$dfile" classify | grep '^native=' )"
    rm -f "$tmp"
    if [ "$got" = "native=$2" ]; then
      echo "OK(self-test): native $1 -> $got"
    else
      echo "NG(self-test): native $1 expected 'native=$2' but got '$got'" >&2
      fail=1
    fi
  }
  expect "docs-only" "rust=false harness=false servo=false" $'README.md\ndocs/setup/a.md\ndocs/spec'
  expect "docs/design json is rust" "rust=true harness=false servo=false" $'docs/design/host-api.schema.json'
  expect "docs/design md is rust" "rust=true harness=false servo=false" $'docs/design/x.md'
  expect "docs-only (all allowlist kinds)" "rust=false harness=false servo=false" \
    $'CLAUDE.md\n.claude/rules/ci.md\n.agents/skills/a/SKILL.md\nLICENSE-MIT\nNOTICE\nLICENSE-THIRD-PARTY.md\nskills-lock.json\n.markdownlint.jsonc\n.yamllint\n.editorconfig-checker.json\ncommitlint.config.mjs\nlefthook.yml'
  expect "md at any depth" "rust=false harness=false servo=false" $'a/b/c/d.md'
  expect "harness-only (known dirs)" "rust=false harness=true servo=false" \
    $'harness/binary-size/README.md\nharness/cold-start/measure.sh\nharness/multi-instance-memory/measure.sh\nharness/container-memory/measure.sh\nharness/cli-conformance/run.sh\nharness/endpoint-swap/run.sh\nharness/egress-isolation/self-test.sh\nharness/render-screenshot/RUNBOOK.md'
  expect "harness + docs" "rust=false harness=true servo=false" $'docs/a.md\nharness/cold-start/measure.sh'
  expect "harness fixture read by Rust" "rust=true harness=true servo=false" $'harness/compat_fixtures/a.html'
  expect "harness trace read by Rust" "rust=true harness=true servo=false" $'harness/playwright-trace/results/newpage-trace.jsonl'
  expect "harness workspace member" "rust=true harness=true servo=false" $'harness/wpt_subset_runner/src/main.rs'
  expect "unknown harness dir is rust (fail-closed)" "rust=true harness=true servo=false" $'harness/new-thing/run.sh'
  expect "crates change (mcp src)" "rust=true harness=false servo=false" $'crates/fandhe-browser-mcp/src/lib.rs'
  expect "md under crates is rust" "rust=true harness=false servo=false" $'crates/fandhe-browser-core/README.md'
  expect "mixed (docs + crates + harness)" "rust=true harness=true servo=false" $'docs/a.md\ncrates/a/src/lib.rs\nharness/cold-start/run.sh'
  expect "Makefile" "rust=true harness=false servo=false" $'Makefile'
  expect "deny.toml" "rust=true harness=false servo=false" $'deny.toml'
  expect "core profiles data (in core lib)" "rust=true harness=false servo=true" $'crates/fandhe-browser-core/profiles/chrome.json'
  # cdp_real_host にリンクされる crate の src・Cargo.toml と、テスト自身は servo（#1889）
  expect "cdp src (screenshot)" "rust=true harness=false servo=true" $'crates/fandhe-browser-cdp/src/page.rs'
  expect "cdp src (element metrics)" "rust=true harness=false servo=true" $'crates/fandhe-browser-cdp/src/dom.rs'
  expect "core src" "rust=true harness=false servo=true" $'crates/fandhe-browser-core/src/render.rs'
  expect "js / profile / ai src" "rust=true harness=false servo=true" \
    $'crates/fandhe-browser-js/src/lib.rs\ncrates/fandhe-browser-profile/src/lib.rs\ncrates/fandhe-browser-ai/src/api.rs'
  expect "cdp Cargo.toml" "rust=true harness=false servo=true" $'crates/fandhe-browser-cdp/Cargo.toml'
  expect "cdp fixture read by cdp_real_host" "rust=true harness=false servo=true" \
    $'crates/fandhe-browser-cdp/tests/script_harness/fixture.rs'
  expect "cdp_real_host test" "rust=true harness=false servo=true" $'crates/fandhe-browser-cli/tests/cdp_real_host.rs'
  expect "cdp_real_host login case" "rust=true harness=false servo=true" \
    $'crates/fandhe-browser-cli/tests/cdp_real_host/login.rs'
  expect "cli Cargo.toml" "rust=true harness=false servo=true" $'crates/fandhe-browser-cli/Cargo.toml'
  # cli の src（bin だけで cdp_real_host にリンクされない）と、各 crate のほかのテスト・benches・examples は servo でない
  expect "cli src is not servo" "rust=true harness=false servo=false" $'crates/fandhe-browser-cli/src/main.rs'
  expect "other cli test is not servo" "rust=true harness=false servo=false" \
    $'crates/fandhe-browser-cli/tests/command_dispatch.rs'
  expect "cdp other tests are not servo" "rust=true harness=false servo=false" \
    $'crates/fandhe-browser-cdp/tests/script_harness/runner.rs\ncrates/fandhe-browser-cdp/tests/a.rs'
  expect "core tests / examples are not servo" "rust=true harness=false servo=false" \
    $'crates/fandhe-browser-core/tests/a.rs\ncrates/fandhe-browser-core/examples/a.rs'
  expect "ai benches are not servo" "rust=true harness=false servo=false" $'crates/fandhe-browser-ai/benches/a.rs'
  expect "benches" "rust=true harness=false servo=false" $'benches/a/self-test.sh'
  expect "tests" "rust=true harness=false servo=false" $'tests/a.rs'
  expect "Dockerfile / compose.yaml" "rust=true harness=false servo=false" $'Dockerfile\ncompose.yaml'
  expect "unknown path is rust (fail-closed)" "rust=true harness=false servo=false" $'unknown.txt'
  expect "not in allowlist (.editorconfig)" "rust=true harness=false servo=false" $'.editorconfig'
  expect "CRLF input" "rust=false harness=false servo=false" $'README.md\r\ndocs/a.md\r\n'
  expect "no trailing newline" "rust=true harness=false servo=false" $'docs/a.md\ncrates/a.rs'
  expect ".github change" "rust=true harness=false servo=true" $'.github/workflows/ci.yml'
  expect "Cargo.lock" "rust=true harness=false servo=false" $'Cargo.lock'
  expect "servo-host only (rust=false; host is separate workspace)" "rust=false harness=false servo=true" $'servo-host/Cargo.toml\nservo-host/src/main.rs\nservo-host/Cargo.lock'
  expect "servo-host deny.toml is rust (canary reads it)" "rust=true harness=false servo=true" $'servo-host/deny.toml'
  expect "servo-host main.rs only" "rust=false harness=false servo=true" $'servo-host/src/main.rs'
  expect "servo-host README only" "rust=false harness=false servo=true" $'servo-host/README.md'
  expect "servo-host + docs" "rust=false harness=false servo=true" $'servo-host/src/main.rs\ndocs/a.md'
  expect "servo-host + core crate" "rust=true harness=false servo=true" $'servo-host/src/main.rs\ncrates/fandhe-browser-core/src/lib.rs'
  expect "servo-host + harness" "rust=false harness=true servo=true" $'servo-host/src/main.rs\nharness/cold-start/measure.sh'
  expect "render crate" "rust=true harness=false servo=true" $'crates/fandhe-browser-render/src/lib.rs'
  expect "render protocol fixture" "rust=true harness=false servo=true" $'crates/fandhe-browser-render/tests/fixtures/protocol/hello-ok.json'
  expect "render-host-protocol schema" "rust=true harness=false servo=true" $'docs/design/render-host-protocol.schema.json'
  expect "render-host-protocol md" "rust=true harness=false servo=true" $'docs/design/render-host-protocol.md'
  expect "servo-host-design md is not servo" "rust=true harness=false servo=false" $'docs/design/servo-host-design.md'
  expect "scripts" "rust=true harness=false servo=true" $'scripts/ci-changes.sh'
  expect "rust-toolchain.toml" "rust=true harness=false servo=true" $'rust-toolchain.toml'
  expect ".cargo/config.toml (affects servo-host too)" "rust=true harness=false servo=true" $'.cargo/config.toml'
  expect "servo-host/.cargo/config.toml is servo only" "rust=false harness=false servo=true" $'servo-host/.cargo/config.toml'
  expect_native "servo-host/.cargo/config.toml is not native" false $'servo-host/.cargo/config.toml' ""
  expect "empty input runs all (fail-closed)" "rust=true harness=true servo=true" ''
  expect "blank lines only run all" "rust=true harness=true servo=true" $'\n\n'
  local rs=$'crates/fandhe-browser-core/src/lib.rs'
  expect_native "profile crate path" true $'crates/fandhe-browser-profile/src/lib.rs' ""
  expect_native "profile crate test path" true $'crates/fandhe-browser-profile/tests/a.rs' $'+let x = 1;'
  expect_native ".cargo/config.toml" true $'.cargo/config.toml' ""
  expect_native "no cfg in diff" false "$rs" $'--- a/x.rs\n+++ b/x.rs\n@@ -1 +1 @@\n-let a = 1;\n+let a = 2;'
  expect_native "cfg(windows added" true "$rs" $'+#[cfg(windows)]'
  expect_native "cfg(unix removed" true "$rs" $'-#[cfg(unix)]'
  expect_native "cfg(not(windows" true "$rs" $'+#[cfg(not(windows))]'
  expect_native "cfg(not(unix" true "$rs" $'+#[cfg(not(unix))]'
  expect_native "cfg(any(unix, ...))" true "$rs" $'+#[cfg(any(unix, target_os = "wasi"))]'
  expect_native "target_os in code" true "$rs" $'+if cfg!(target_os = "macos") {}'
  expect_native "target_family" true "$rs" $'+#[cfg(target_family = "unix")]'
  expect_native "multi-line cfg: windows on its own line" true "$rs" $'+    windows,'
  expect_native "multi-line cfg: unix on its own line" true "$rs" $'-    unix,\n+    any(target_os = "x"),'
  expect_native "multi-line cfg: only cfg(any( line changed" false "$rs" $'+#[cfg(any(\n+    feature = "a",'
  expect_native "windows word in unchanged context only" false "$rs" $' cfg(windows) context\n--- a/windows.rs\n+++ b/windows.rs'
  expect_native "windows word without cfg" false "$rs" $'+// Windows notes'
  expect_native "diff unreadable (fail-closed)" true "$rs" __missing__
  expect_native "diff not provided, no profile" false "$rs" ""
  expect_native "empty input runs all" true "" ""
  expect_native "docs only" false $'README.md' $'+let x = 1;'
  if [ "$fail" -ne 0 ]; then
    echo "NG: ci-changes.sh self-test failed" >&2
    return 1
  fi
  echo "OK: ci-changes.sh self-test passed"
}

main() {
  case "${1:-}" in
    --self-test)
      self_test
      ;;
    "")
      classify
      ;;
    *)
      echo "usage: $0 [--self-test]  (file list on stdin)" >&2
      exit 2
      ;;
  esac
}

main "$@"
