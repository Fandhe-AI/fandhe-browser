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
# --servo-release: main の push で [servo-host-release]（3 OS の release ビルドとサイズ記録）を走らせるかを判定し、
#   `servo_release=true|false` と `servo_release_reason=` の 2 行を出す（.claude/rules/ci.md「3 OS CI」の例外）。入力は環境変数
#   CI_SR_EVENT・CI_SR_BASE_SHA（直近で成功した main の push の run の head SHA）・CI_SR_BASE_CREATED_AT（その run の作成時刻）・
#   CI_SR_HEAD_SHA・CI_SR_NOW（epoch 秒。省略時は現在。自己テスト用）で、cwd の git で基点..HEAD の差分を取る。
#   false は push で、基点が今の週（UTC・月曜始まり）の run かつ HEAD の祖先で、差分にホストのビルドに効くパス
#   （servo-host/*・rust-toolchain.toml・.cargo/*・.github/workflows/ci.yml・本スクリプト）が無いときだけ。ほかはすべて true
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

# 1 行 1 パスの入力のうち、Servo ホストの release ビルドに効くパスだけを出力する（--servo-release）。
# ルートの Cargo.lock・crates/* はホスト（別 workspace・path 依存なし）のビルドに入らないため含めない。
servo_release_filter() {
  local path
  while IFS= read -r path || [ -n "$path" ]; do
    path="${path%$'\r'}"
    case "$path" in
      servo-host/* | rust-toolchain.toml | .cargo/* | .github/workflows/ci.yml | scripts/ci-changes.sh)
        printf '%s\n' "$path"
        ;;
      *) ;;
    esac
  done
}

# YYYY-MM-DDTHH:MM:SSZ（UTC）から、月曜始まりの週の通し番号（1970-01-05 の週が 1）を出す。形式違いは 1 を返す。
# GNU date の -d を使わないのは、自己テストを macOS のローカル（make check-ci-changes）でも回すため。
utc_week_of() {
  [[ "$1" =~ ^([0-9]{4})-([0-9]{2})-([0-9]{2})T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$ ]] || return 1
  local y=$((10#${BASH_REMATCH[1]})) m=$((10#${BASH_REMATCH[2]})) d=$((10#${BASH_REMATCH[3]})) doy doe
  [ "$y" -ge 1970 ] && [ "$m" -ge 1 ] && [ "$m" -le 12 ] && [ "$d" -ge 1 ] && [ "$d" -le 31 ] || return 1
  # days_from_civil（H. Hinnant）。1970-01-01 が 0 日目
  y=$((y - (m <= 2 ? 1 : 0)))
  doy=$(((153 * (m > 2 ? m - 3 : m + 9) + 2) / 5 + d - 1))
  doe=$(((y % 400) * 365 + (y % 400) / 4 - (y % 400) / 100 + doy))
  echo $((((y / 400) * 146097 + doe - 719468 + 3) / 7))
}

# --servo-release の判定本体。入力は冒頭の CI_SR_* と cwd の git。2 行（servo_release=・servo_release_reason=）を出す。
# 判定の経過（基点・週・効くパス）は stderr に出す。理由の文字列は GITHUB_OUTPUT に 1 行で入るよう、パス名を含めない。
servo_release_decide() {
  local event="${CI_SR_EVENT:-}" base="${CI_SR_BASE_SHA:-}" created="${CI_SR_BASE_CREATED_AT:-}"
  local head="${CI_SR_HEAD_SHA:-}" now="${CI_SR_NOW:-}" base_week now_week files hits count
  sr_out() { printf 'servo_release=%s\nservo_release_reason=%s\n' "$1" "$2"; }
  if [ "$event" != push ]; then
    [[ "$event" =~ ^[a-z_]+$ ]] || event=unknown
    sr_out true "event=$event (always build)"
    return 0
  fi
  if [[ ! "$base" =~ ^[0-9a-f]{40}$ ]] || [[ ! "$head" =~ ^[0-9a-f]{40}$ ]]; then
    sr_out true "no valid base or head SHA (fail-closed)"
    return 0
  fi
  if ! base_week="$(utc_week_of "$created")"; then
    sr_out true "invalid base created_at (fail-closed)"
    return 0
  fi
  [ -n "$now" ] || now="$(date -u +%s)"
  if [[ ! "$now" =~ ^[0-9]+$ ]]; then
    sr_out true "invalid now (fail-closed)"
    return 0
  fi
  now_week=$(((now / 86400 + 3) / 7))
  echo "servo-release: base=$base created_at=$created base_week=$base_week now_week=$now_week head=$head" >&2
  if [ "$base_week" != "$now_week" ]; then
    sr_out true "first successful push of the week (base ${base:0:12} is from an earlier week)"
    return 0
  fi
  if ! git merge-base --is-ancestor "$base" "$head" 2>/dev/null; then
    sr_out true "base ${base:0:12} is missing or not an ancestor of head (fail-closed)"
    return 0
  fi
  if ! files="$(git -c core.quotepath=false diff --no-renames --name-only "$base" "$head")"; then
    sr_out true "git diff failed (fail-closed)"
    return 0
  fi
  if [ -z "$files" ]; then
    sr_out true "no changed files since base ${base:0:12} (fail-closed)"
    return 0
  fi
  hits="$(printf '%s\n' "$files" | servo_release_filter)"
  if [ -n "$hits" ]; then
    count="$(printf '%s\n' "$hits" | wc -l | tr -d ' ')"
    echo "servo-release: host build inputs changed since base:" >&2
    printf '%s\n' "$hits" | sed 's/^/  /' >&2
    sr_out true "$count host build input(s) changed since base ${base:0:12}"
    return 0
  fi
  sr_out false "no host build input changed since base ${base:0:12} (same week)"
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
  self_test_servo_release || fail=1
  if [ "$fail" -ne 0 ]; then
    echo "NG: ci-changes.sh self-test failed" >&2
    return 1
  fi
  echo "OK: ci-changes.sh self-test passed"
}

# --servo-release の自己テスト。一時ディレクトリに git リポジトリを作り、基点..HEAD の差分の判定まで通す。
# 今（CI_SR_NOW）は 2026-12-05T12:00:00Z（土曜）に固定する。同じ週は 2026-11-30（月）〜12-06（日）。
self_test_servo_release() {
  local fail=0 repo c_docs c_host c_readme c_side now=1796472000
  expect_paths() { # $1=ケース名 $2=期待（効くパスの改行区切り。空=無し） $3=入力
    local got
    got="$(printf '%s' "$3" | servo_release_filter)"
    if [ "$got" = "$2" ]; then
      echo "OK(self-test): servo-release paths $1"
    else
      echo "NG(self-test): servo-release paths $1 expected '$2' but got '$got'" >&2
      fail=1
    fi
  }
  expect_paths "docs only" "" $'README.md\ndocs/a.md'
  expect_paths "core src (not a host build input)" "" $'crates/fandhe-browser-core/src/lib.rs'
  expect_paths "root Cargo.lock / Cargo.toml (separate workspace)" "" $'Cargo.lock\nCargo.toml'
  expect_paths "render crate (no path dep from host)" "" $'crates/fandhe-browser-render/src/lib.rs'
  expect_paths "other workflow / script" "" $'.github/workflows/release.yml\nscripts/ci-test-shard.sh'
  expect_paths "host src / lock / README" $'servo-host/src/main.rs\nservo-host/Cargo.lock\nservo-host/README.md' \
    $'servo-host/src/main.rs\nservo-host/Cargo.lock\nservo-host/README.md'
  expect_paths "toolchain / root .cargo" $'rust-toolchain.toml\n.cargo/config.toml' $'rust-toolchain.toml\n.cargo/config.toml'
  expect_paths "ci.yml / classifier itself" $'.github/workflows/ci.yml\nscripts/ci-changes.sh' \
    $'.github/workflows/ci.yml\nscripts/ci-changes.sh'
  expect_paths "mixed with docs, CRLF" "servo-host/src/page.rs" $'docs/a.md\r\nservo-host/src/page.rs\r\n'

  local week now_week=$(((now / 86400 + 3) / 7))
  week="$(utc_week_of 2026-11-30T00:00:00Z)"
  [ "$week" = "$now_week" ] || { echo "NG(self-test): week of Monday 00:00 differs from now" >&2; fail=1; }
  week="$(utc_week_of 2026-12-06T23:59:59Z)"
  [ "$week" = "$now_week" ] || { echo "NG(self-test): week of Sunday 23:59 differs from now" >&2; fail=1; }
  week="$(utc_week_of 2026-11-29T23:59:59Z)"
  [ "$week" = $((now_week - 1)) ] || { echo "NG(self-test): previous Sunday is not the previous week" >&2; fail=1; }
  week="$(utc_week_of 2029-01-01T00:00:00Z)"
  [ "$week" = 3079 ] || { echo "NG(self-test): week of 2029-01-01 expected 3079 but got $week" >&2; fail=1; }

  repo="$(mktemp -d)"
  # 異常終了の経路でも一時リポジトリを消す（自分自身を解除して後続の関数の return では発火させない）
  trap 'rm -rf "${repo:-}"; trap - RETURN' RETURN
  # フックの中などで継承した GIT_DIR 等が実リポジトリを指していても、一時リポジトリだけを触る
  sr_git() { env -u GIT_DIR -u GIT_INDEX_FILE -u GIT_WORK_TREE -u GIT_OBJECT_DIRECTORY \
    GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 git -C "$repo" -c user.name=ci -c user.email=ci@example.invalid \
    -c commit.gpgsign=false -c core.hooksPath=/dev/null -c init.defaultBranch=main "$@"; }
  sr_commit() { # $1=追加するファイル。HEAD の SHA を出す
    mkdir -p "$repo/$(dirname "$1")" && echo x >> "$repo/$1" && sr_git add -A >/dev/null \
      && sr_git commit -q -m "add $1" && sr_git rev-parse HEAD
  }
  if ! sr_git init -q || ! c_docs="$(sr_commit docs/a.md)" || ! c_host="$(sr_commit servo-host/src/main.rs)" \
    || ! c_readme="$(sr_commit README.md)" || ! sr_git checkout -q -b side "$c_host" \
    || ! c_side="$(sr_commit crates/x/src/lib.rs)"; then
    echo "NG(self-test): servo-release: failed to build the temporary git repository" >&2
    rm -rf "$repo"
    return 1
  fi
  expect_sr() { # $1=ケース名 $2=期待値（true|false） $3=event $4=base $5=created_at $6=head
    local got
    got="$( (cd "$repo" && unset GIT_DIR GIT_INDEX_FILE GIT_WORK_TREE GIT_OBJECT_DIRECTORY && CI_SR_EVENT="$3" CI_SR_BASE_SHA="$4" CI_SR_BASE_CREATED_AT="$5" CI_SR_HEAD_SHA="$6" \
      CI_SR_NOW="$now" servo_release_decide 2>/dev/null) | head -n 1)"
    if [ "$got" = "servo_release=$2" ]; then
      echo "OK(self-test): servo-release $1 -> $got"
    else
      echo "NG(self-test): servo-release $1 expected 'servo_release=$2' but got '$got'" >&2
      fail=1
    fi
  }
  local same=2026-12-01T03:00:00Z last_week=2026-11-29T23:59:59Z
  expect_sr "no host input since base (same week)" false push "$c_host" "$same" "$c_readme"
  expect_sr "host input since base" true push "$c_docs" "$same" "$c_readme"
  expect_sr "first push of the week" true push "$c_host" "$last_week" "$c_readme"
  expect_sr "workflow_dispatch always builds" true workflow_dispatch "$c_host" "$same" "$c_readme"
  expect_sr "workflow_dispatch without base" true workflow_dispatch "" "" "$c_readme"
  expect_sr "pull_request is not decided here" true pull_request "$c_host" "$same" "$c_readme"
  expect_sr "no base (API failed)" true push "" "" "$c_readme"
  expect_sr "malformed base SHA" true push "${c_host:0:12}" "$same" "$c_readme"
  expect_sr "malformed created_at" true push "$c_host" "2026-12-01 03:00:00" "$c_readme"
  expect_sr "base missing from history" true push "0123456789abcdef0123456789abcdef01234567" "$same" "$c_readme"
  expect_sr "base not an ancestor" true push "$c_side" "$same" "$c_readme"
  expect_sr "same SHA (empty diff)" true push "$c_readme" "$same" "$c_readme"
  local lines
  lines="$(cd "$repo" && unset GIT_DIR GIT_INDEX_FILE GIT_WORK_TREE GIT_OBJECT_DIRECTORY && CI_SR_EVENT=push CI_SR_BASE_SHA="$c_host" CI_SR_BASE_CREATED_AT="$same" \
    CI_SR_HEAD_SHA="$c_readme" CI_SR_NOW="$now" servo_release_decide 2>/dev/null | grep -c '^servo_release')"
  [ "$lines" = 2 ] || { echo "NG(self-test): servo-release output is not 2 lines ($lines)" >&2; fail=1; }
  rm -rf "$repo"
  return "$fail"
}

main() {
  case "${1:-}" in
    --self-test)
      self_test
      ;;
    --servo-release)
      servo_release_decide
      ;;
    "")
      classify
      ;;
    *)
      echo "usage: $0 [--self-test | --servo-release]  (file list on stdin; --servo-release reads CI_SR_* instead)" >&2
      exit 2
      ;;
  esac
}

main "$@"
