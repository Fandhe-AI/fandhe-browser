#!/usr/bin/env bash
# crates.io 公開可否の検査（#1531。`make check-publish-ready`・`make ci` に含む）。旧 check-publish-private の置き換え。
#
# 全 member crate が「公開 allowlist の 8 crate」か「publish = false」のどちらかであることを保証する
# （新規 crate が黙って公開可能にならない fail-closed）。9 件目の公開対象 Servo ホスト（別 workspace。#1543）は
# member であってはならず、description・repository・license（ルートと同じ）・readme を要求する。公開 crate には次を要求する。
#   - publish が制限されていない（`publish.workspace = true` で `[workspace.package]` の true を継承）
#   - description・repository・license・readme がある（crates.io は description 欠落を拒否する）
#   - path 依存（通常・build・dev すべて）に `=<依存先の version>` の version がある
#   - 公開 crate の version が互いに一致する（共通版の方針）
# また servo-host の version がルートの version と一致すること（#1540。cli の起動前検査が完全一致を要求する）。
# さらに cli と servo-host の `[profile.release]` がルート `Cargo.toml` と一致すること（`cargo install` は
# ルートの profile を読まないため複製している。panic = "abort" 前提の維持）を検査する。
#
# `.github/workflows/release.yml` については、crate の choice 選択肢が公開対象 9 件と一致することと、共通ワークフローの
# 呼び出しの形（`Fandhe-AI/actions` の参照が `@latest`・`auth: oidc`・呼び出しジョブの permissions が
# `contents: read` と `id-token: write` の 2 つだけ・ほかのジョブに id-token と書き込み権限が無い・secret を渡さない）を
# 検査する。呼び出しジョブの permissions はそのまま共通ワークフローの publish ジョブの権限になるため。
#
# 使い方: scripts/check-publish-ready.sh [--self-test]
#   引数なし: 実際の workspace を検査する（要 cargo・jq）
#   --self-test: 合成した cargo metadata に対する判定だけを確認する（要 jq。cargo 不要）
# 出力文字列は英語（japanese-style.md）。
set -euo pipefail
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=./lib.sh
source "${DIR}/lib.sh"

# 公開 allowlist の正本は publish-crates.sh（release.yml・release.sh と共有）。
# shellcheck source=./publish-crates.sh
source "${DIR}/publish-crates.sh"

# metadata_problems <cargo metadata --no-deps の JSON>: 違反を 1 行ずつ標準出力へ出す（無ければ空）。
metadata_problems() {
  local allow_json
  allow_json="$(printf '%s\n' "${PUBLIC_CRATES[@]}" | jq -R . | jq -sc .)"
  printf '%s\n' "$1" | jq -r --argjson allow "${allow_json}" --arg host "${HOST_CRATE}" '
    . as $m
    | ($m.packages | map({key: .name, value: .version}) | from_entries) as $ver
    | ($m.packages | map(.name)) as $names
    | (
        ( $m.packages[] as $p
          | if ($allow | index($p.name)) != null then
              ( if $p.publish != null then "\($p.name): publish is restricted (public crates must inherit publish = true)" else empty end,
                if ($p.description // "") == "" then "\($p.name): description is missing" else empty end,
                if ($p.repository // "") == "" then "\($p.name): repository is missing" else empty end,
                if ($p.license // "") == "" then "\($p.name): license is missing" else empty end,
                if ($p.readme // "") == "" then "\($p.name): readme is missing" else empty end,
                ( $p.dependencies[] | select(.path != null)
                  | select(.req != "=" + ($ver[.name] // "?"))
                  | "\($p.name): path dependency \(.name) must carry version =\($ver[.name] // "?") (found \(.req))" )
              )
            else
              ( if $p.publish != [] then "\($p.name): not in the public allowlist; set publish = false" else empty end )
            end ),
        ( $allow[] | select(. as $n | ($names | index($n)) == null) | "\(.): allowlisted crate is not a workspace member" ),
        ( $names[] | select(. == $host) | "\(.): must not be a workspace member (separate workspace; see licensing.md)" ),
        ( [ $m.packages[] | select(.name as $n | ($allow | index($n)) != null) | .version ] | unique
          | if length > 1 then "public crates do not share one version: \(join(", "))" else empty end )
      )'
}

# host_metadata_problems <servo-host の cargo metadata --no-deps の JSON> <ルートの license>:
# Servo ホスト（別 workspace の単一 package）の公開メタデータの違反を 1 行ずつ出力する（無ければ空。#1543）。
# license はオーナー判断でルートと同じ（MIT OR Apache-2.0）。path 依存は別 workspace からは公開できず、
# 本体への依存は隔離（RENDER-1）にも反するため禁止する。
host_metadata_problems() {
  printf '%s\n' "$1" | jq -r --arg host "${HOST_CRATE}" --arg lic "$2" '
    (.packages // []) as $pk
    | if ($pk | length) != 1 or $pk[0].name != $host then
        "\($host): expected exactly one package named \($host) in servo-host/Cargo.toml"
      else
        $pk[0] as $p
        | ( if $p.publish != null then "\($host): publish is restricted" else empty end,
            if ($p.description // "") == "" then "\($host): description is missing" else empty end,
            if ($p.repository // "") == "" then "\($host): repository is missing" else empty end,
            if ($p.license // "") == "" then "\($host): license is missing"
            elif $p.license != $lic then "\($host): license \($p.license) differs from the workspace license \($lic)" else empty end,
            if ($p.readme // "") == "" then "\($host): readme is missing" else empty end,
            ( $p.dependencies[] | select(.path != null)
              | "\($host): path dependency \(.name) is not allowed (separate workspace)" ) )
      end'
}

# host_version_problems <root Cargo.toml> <servo-host Cargo.toml>: Servo ホストの [package] version が
# ルート [workspace.package] の version と一致するか（#1540。cli の起動前検査は両者の完全一致を要求する。
# 別 workspace のため自動では揃わず、ずれるとリリース済みの組でも描画系が全面的に起動拒否になる）。
section_version() { # $1=Cargo.toml $2=節見出し（完全一致）: 節内の最初の version 値
  awk -v sec="$2" '$0 == sec { f = 1; next } /^\[/ { f = 0 } f' "$1" \
    | grep -E '^version[[:space:]]*=' | head -1 | sed -E 's/^[^"]*"([^"]*)".*/\1/' || true
}
# section_value <Cargo.toml> <節見出し> <キー>: 節内の文字列値（license 用）。
section_value() {
  awk -v sec="$2" '$0 == sec { f = 1; next } /^\[/ { f = 0 } f' "$1" \
    | grep -E "^$3[[:space:]]*=" | head -1 | sed -E 's/^[^"]*"([^"]*)".*/\1/' || true
}
host_version_problems() {
  local root host
  root="$(section_version "$1" '[workspace.package]')"
  host="$(section_version "$2" '[package]')"
  if [ -z "${root}" ] || [ -z "${host}" ]; then
    echo "cannot read versions (root='${root}', servo-host='${host}')"
  elif [ "${root}" != "${host}" ]; then
    echo "servo-host version ${host} differs from the workspace version ${root} (the CLI requires an exact match; see docs/design/servo-host-design.md)"
  fi
}

# release_profile <Cargo.toml>: `[profile.release]` 節をコメント・空白を除いて並べ替えて出力する。
release_profile() {
  awk '/^\[profile\.release\]/ { f = 1; next } /^\[/ { f = 0 } f' "$1" \
    | sed 's/#.*//; s/[[:space:]]//g; /^$/d' | sort
}

# profile_problems <root Cargo.toml> <crate の Cargo.toml> <ラベル>: 不一致・欠落を出力する。
profile_problems() {
  local root cli
  root="$(release_profile "$1")"
  cli="$(release_profile "$2")"
  if [ -z "${root}" ]; then
    echo "root Cargo.toml has no [profile.release] section"
  elif [ -z "${cli}" ]; then
    echo "$3 has no [profile.release] section (cargo install ignores the workspace root profile)"
  elif [ "${root}" != "${cli}" ]; then
    echo "[profile.release] of $3 differs from the root Cargo.toml"
  fi
}

# job_problems <release.yml>: 権限・auth・environment をジョブごとに確かめる。行単位の読み取りで YAML は解釈しないため、
# ブロック形式（2 空白のジョブ見出し・4 空白のキー・6 空白の値）だけを正しい形として扱い、それ以外は違反に倒す。
# 共通ワークフローの呼び出しジョブ（`uses:` が crates-release.yml）の permissions はそのまま publish ジョブの権限になる。
#   - トップレベルの permissions は `permissions: {}` の 1 行だけ（無いのも違反）
#   - `jobs:` 配下で 2 空白の行（コメントを除く）は `  <名前>:` の形のジョブ見出しだけ（末尾のコメント・引用符も違反）
#   - 全ジョブがブロック形式の `permissions:` を持つ（`write-all`・`read-all`・`{...}` などの 1 行の値は違反）。値は
#     許可リストだけ: `contents: read`（全ジョブ）・`actions: read`（呼び出しでないジョブ）・`id-token: write`（呼び出し
#     ジョブ）。呼び出しジョブはちょうど `contents: read` と `id-token: write` の 2 つ
#   - 呼び出しジョブは `with:` の `auth: oidc` と `environment: crates-io-release` をちょうど 1 行ずつ持つ。`auth:` の値は
#     `oidc` だけ。`environment:` はこの形だけで、ジョブレベル（4 空白）や呼び出しでないジョブには置けない
#   - `id-token` を含む行は、呼び出しジョブの permissions の `id-token: write` だけ（コメント行も対象にして例外を作らない）。
#     書き込みを表す値（`write`・`"write"`・`write-all`）も同じ行だけ
job_problems() {
  awk -v f="$1" '
    function flush() {
      if (job == "") return
      if (!hasperm) {
        print f ": job " job " has no permissions block (every job must declare its permissions)"
      } else if (caller && (pn != 2 || pc != 1 || pi != 1)) {
        print f ": job " job " must grant exactly contents: read and id-token: write (auth: oidc)"
      }
      if (caller) {
        if (auth != 1) print f ": job " job " must pass auth: oidc exactly once"
        if (envn != 1) print f ": job " job " must pass environment: crates-io-release exactly once"
      } else {
        if (pi > 0) print f ": id-token: write is allowed only in a job that calls crates-release.yml (found in job " job ")"
        if (envn > 0) print f ": environment is allowed only in the with: of a job that calls crates-release.yml (found in job " job ")"
      }
      if (pa > 0 && caller) print f ": job " job " must grant exactly contents: read and id-token: write (auth: oidc)"
    }
    BEGIN { job = ""; injobs = 0; topn = 0 }
    {
      line = $0
      if (line ~ /^jobs:[[:space:]]*$/) { injobs = 1; next }
      if (!injobs && line ~ /^permissions/) {
        if (line ~ /^permissions: \{\}$/) topn++
        else print f ": the top-level permissions must be exactly permissions: {}"
      }
      if (injobs && line ~ /^  [^ #]/) {
        if (line !~ /^  [a-z][a-z0-9_-]*:$/) {
          print f ": unexpected line at the job level (a job header must be exactly two spaces, a plain name and a colon)"
          next
        }
        flush()
        job = substr(line, 3, length(line) - 3)
        caller = 0; hasperm = 0; inperm = 0; pn = 0; pc = 0; pi = 0; pa = 0; auth = 0; envn = 0
        next
      }
      if (inperm) {
        if (line ~ /^      [^ #]/) {
          pn++
          if (line ~ /^      contents: read$/) { pc++; next }
          if (line ~ /^      actions: read$/) { pa++; next }
          if (line ~ /^      id-token: write$/) { pi++; next }
          print f ": job " job ": permission not in the allowlist (contents: read, actions: read, id-token: write)"
        } else if (line !~ /^[[:space:]]*(#.*)?$/) {
          inperm = 0
        }
      }
      if (job != "" && line ~ /^    permissions/) {
        hasperm = 1
        if (line ~ /^    permissions:$/) inperm = 1
        else print f ": job " job ": permissions must be a block of allowlisted entries (no one-line value)"
      }
      if (job != "" && line ~ /^    uses: Fandhe-AI\/actions\/\.github\/workflows\/crates-release\.yml@/) caller = 1
      if (line ~ /id-token/) {
        print f ": id-token may appear only as the id-token: write permission of a job that calls crates-release.yml"
      }
      if (line ~ /:[[:space:]]*["\047]?write/ || line ~ /write-all/) {
        print f ": write permissions must not appear (only id-token: write in a crates-release.yml caller)"
      }
      if (line ~ /^[[:space:]]+auth:/) {
        if (line ~ /^      auth: oidc$/) auth++
        else print f ": auth must be oidc"
      }
      if (line ~ /environment:/) {
        if (line ~ /^      environment: crates-io-release$/) envn++
        else print f ": environment may appear only as environment: crates-io-release in the with: of a crates-release.yml call"
      }
    }
    END {
      flush()
      if (topn != 1) print f ": the top-level permissions must be exactly permissions: {}"
    }
  ' "$1"
}

# workflow_problems <release.yml>: inputs.crate の choice 選択肢が公開対象（RELEASE_CRATES の 9 件）と一致するか。
# 一覧の転記漏れ（公開できない crate・存在しない crate が選べる状態）を防ぐ。
# あわせて共通ワークフローの呼び出しの形を確かめる: `Fandhe-AI/actions/` の参照はすべて `@latest` で、
# `crates-release.yml` の呼び出しが 1 件以上あること、ジョブごとの権限・auth・environment（job_problems）、secret を
# 渡さない・参照しないこと（auth: oidc では crates.io のトークンを使わない。コメント行も対象）。
workflow_problems() {
  local c listed
  [ -f "$1" ] || { echo "$1 does not exist"; return; }
  for c in "${RELEASE_CRATES[@]}"; do
    grep -Eq "^ +- ${c}$" "$1" || echo "$1: crate choice is missing ${c}"
  done
  listed="$(grep -Ec '^ +- fandhe-browser-[a-z-]+$' "$1" || true)"
  if [ "${listed}" != "${#RELEASE_CRATES[@]}" ]; then
    echo "$1: expected ${#RELEASE_CRATES[@]} crate choices, found ${listed}"
  fi
  grep -Eq '^ +uses: Fandhe-AI/actions/\.github/workflows/crates-release\.yml@latest$' "$1" \
    || echo "$1: no crates-release.yml call using @latest"
  if grep -E 'Fandhe-AI/actions/' "$1" | grep -Evq '@latest$'; then
    echo "$1: every Fandhe-AI/actions reference must use @latest"
  fi
  job_problems "$1" | sort -u
  grep -Eq 'secrets:[[:space:]]*inherit' "$1" && echo "$1: secrets: inherit must not be used"
  grep -Eq 'secrets' "$1" && echo "$1: secrets must not be passed or referenced (auth: oidc uses no registry token)"
  grep -Eq 'CARGO_REGISTRY_TOKEN' "$1" && echo "$1: CARGO_REGISTRY_TOKEN must not appear (auth: oidc uses no registry token)"
  # environment は crates-io-release だけ（別名だと保護ルールの無い Environment が自動作成され、guard の検査とも食い違う）
  grep -Eq '^ +environment: crates-io-release$' "$1" || echo "$1: environment: crates-io-release is missing"
  if grep -E 'environment:' "$1" | grep -Evq '^ +environment: crates-io-release$'; then
    echo "$1: environment must be crates-io-release"
  fi
  return 0
}

self_test() {
  require_cmd jq "required by --self-test"
  local fail=0 tmp base out
  tmp="$(mktemp -d)"
  trap 'rm -rf "${tmp:-}"' EXIT

  # 全 allowlist crate が正しい合成 metadata。private crate 1 件を含む。
  base="$(printf '%s\n' "${PUBLIC_CRATES[@]}" | jq -R '{
      name: ., version: "0.1.0", publish: null, description: "d", repository: "r",
      license: "MIT OR Apache-2.0", readme: "README.md",
      dependencies: [{name: "fandhe-browser-profile", req: "=0.1.0", path: "/p"}, {name: "serde", req: "=1.0.1", path: null}]
    }' | jq -sc '{packages: (. + [{name: "tool", version: "0.1.0", publish: [], dependencies: [{name: "fandhe-browser-core", req: "*", path: "/p"}]}])}')"

  expect() { # $1=ラベル $2=期待する出力の部分一致（空なら出力なしを期待） $3=metadata JSON
    local label="$1" want="$2" got
    got="$(metadata_problems "$3")"
    if [ -z "${want}" ]; then
      if [ -n "${got}" ]; then echo "NG(self-test): ${label}: unexpected: ${got}" >&2; fail=1; else echo "OK(self-test): ${label}"; fi
    elif [[ "${got}" == *"${want}"* ]]; then
      echo "OK(self-test): ${label}"
    else
      echo "NG(self-test): ${label}: expected '${want}', got '${got}'" >&2; fail=1
    fi
  }

  expect "valid" "" "${base}"
  expect "missing description" "fandhe-browser-cli: description is missing" \
    "$(printf '%s' "${base}" | jq -c '(.packages[] | select(.name == "fandhe-browser-cli") | .description) = null')"
  expect "missing repository" "fandhe-browser-js: repository is missing" \
    "$(printf '%s' "${base}" | jq -c '(.packages[] | select(.name == "fandhe-browser-js") | .repository) = ""')"
  expect "missing readme" "fandhe-browser-ai: readme is missing" \
    "$(printf '%s' "${base}" | jq -c '(.packages[] | select(.name == "fandhe-browser-ai") | .readme) = null')"
  expect "publish = false on public crate" "fandhe-browser-mcp: publish is restricted" \
    "$(printf '%s' "${base}" | jq -c '(.packages[] | select(.name == "fandhe-browser-mcp") | .publish) = []')"
  expect "path dep without version" "path dependency fandhe-browser-profile must carry version" \
    "$(printf '%s' "${base}" | jq -c '(.packages[] | select(.name == "fandhe-browser-core") | .dependencies[0].req) = "*"')"
  expect "new crate silently publishable" "fandhe-browser-new: not in the public allowlist" \
    "$(printf '%s' "${base}" | jq -c '.packages += [{name: "fandhe-browser-new", version: "0.1.0", publish: null, dependencies: []}]')"
  expect "allowlisted crate removed" "fandhe-browser-render: allowlisted crate is not a workspace member" \
    "$(printf '%s' "${base}" | jq -c '.packages |= map(select(.name != "fandhe-browser-render"))')"
  expect "host leaked into the workspace" "fandhe-browser-servo-host: must not be a workspace member" \
    "$(printf '%s' "${base}" | jq -c '.packages += [{name: "fandhe-browser-servo-host", version: "0.1.0", publish: [], dependencies: []}]')"
  expect "version skew" "do not share one version" \
    "$(printf '%s' "${base}" | jq -c '(.packages[] | select(.name == "fandhe-browser-cdp") | .version) = "0.2.0"')"

  # profile 比較
  printf '[profile.release]\n# c\npanic = "abort"\nopt-level = "z"\n\n[profile.dev]\nx = 1\n' >"${tmp}/root.toml"
  printf '[package]\nname = "x"\n[profile.release]\nopt-level = "z"   # c\npanic = "abort"\n' >"${tmp}/same.toml"
  printf '[profile.release]\nopt-level = 3\npanic = "abort"\n' >"${tmp}/diff.toml"
  printf '[package]\nname = "x"\n' >"${tmp}/none.toml"
  out="$(profile_problems "${tmp}/root.toml" "${tmp}/same.toml" fandhe-browser-cli)"
  if [ -z "${out}" ]; then echo "OK(self-test): profile same"; else echo "NG(self-test): profile same: ${out}" >&2; fail=1; fi
  out="$(profile_problems "${tmp}/root.toml" "${tmp}/diff.toml" fandhe-browser-servo-host)"
  if [[ "${out}" == *"[profile.release] of fandhe-browser-servo-host differs"* ]]; then echo "OK(self-test): profile differs"; else echo "NG(self-test): profile differs: '${out}'" >&2; fail=1; fi
  out="$(profile_problems "${tmp}/root.toml" "${tmp}/none.toml" fandhe-browser-cli)"
  if [[ "${out}" == *"has no [profile.release]"* ]]; then echo "OK(self-test): profile missing"; else echo "NG(self-test): profile missing: '${out}'" >&2; fail=1; fi

  # servo-host 版の一致（#1540）
  printf '[workspace.package]\nversion = "0.1.0"\n[workspace.dependencies]\nversion = "9"\n' >"${tmp}/rootv.toml"
  printf '[package]\nname = "h"\nversion = "0.1.0"\n' >"${tmp}/hostok.toml"
  printf '[package]\nname = "h"\nversion = "0.2.0"\n' >"${tmp}/hostng.toml"
  out="$(host_version_problems "${tmp}/rootv.toml" "${tmp}/hostok.toml")"
  if [ -z "${out}" ]; then echo "OK(self-test): host version same"; else echo "NG(self-test): host version same: ${out}" >&2; fail=1; fi
  out="$(host_version_problems "${tmp}/rootv.toml" "${tmp}/hostng.toml")"
  if [[ "${out}" == *"differs"* ]]; then echo "OK(self-test): host version differs"; else echo "NG(self-test): host version differs: '${out}'" >&2; fail=1; fi
  out="$(host_version_problems "${tmp}/rootv.toml" "${tmp}/none.toml")"
  if [[ "${out}" == *"cannot read"* ]]; then echo "OK(self-test): host version missing"; else echo "NG(self-test): host version missing: '${out}'" >&2; fail=1; fi

  # servo-host のメタデータ（別 workspace の単一 package）
  local hostmeta lic=$'MIT OR Apache-2.0'
  hostmeta='{"packages":[{"name":"fandhe-browser-servo-host","version":"0.1.0","publish":null,"description":"d","repository":"r","license":"MIT OR Apache-2.0","readme":"README.md","dependencies":[{"name":"servo","req":"=0.7.0","path":null}]}]}'
  hexpect() { # $1=ラベル $2=期待する部分一致（空なら出力なし） $3=metadata JSON
    local got
    got="$(host_metadata_problems "$3" "${lic}")"
    if [ -z "$2" ]; then
      if [ -n "${got}" ]; then echo "NG(self-test): $1: unexpected: ${got}" >&2; fail=1; else echo "OK(self-test): $1"; fi
    elif [[ "${got}" == *"$2"* ]]; then
      echo "OK(self-test): $1"
    else
      echo "NG(self-test): $1: expected '$2', got '${got}'" >&2; fail=1
    fi
  }
  hexpect "host valid" "" "${hostmeta}"
  hexpect "host missing description" "description is missing" "$(printf '%s' "${hostmeta}" | jq -c '.packages[0].description = null')"
  hexpect "host missing readme" "readme is missing" "$(printf '%s' "${hostmeta}" | jq -c '.packages[0].readme = null')"
  hexpect "host missing repository" "repository is missing" "$(printf '%s' "${hostmeta}" | jq -c '.packages[0].repository = ""')"
  hexpect "host missing license" "license is missing" "$(printf '%s' "${hostmeta}" | jq -c '.packages[0].license = null')"
  hexpect "host license differs" "differs from the workspace license" "$(printf '%s' "${hostmeta}" | jq -c '.packages[0].license = "MPL-2.0"')"
  hexpect "host publish = false" "publish is restricted" "$(printf '%s' "${hostmeta}" | jq -c '.packages[0].publish = []')"
  hexpect "host wrong name" "expected exactly one package" "$(printf '%s' "${hostmeta}" | jq -c '.packages[0].name = "other"')"
  hexpect "host path dependency" "path dependency fandhe-browser-core is not allowed" \
    "$(printf '%s' "${hostmeta}" | jq -c '.packages[0].dependencies += [{name: "fandhe-browser-core", req: "=0.1.0", path: "/p"}]')"

  # release.yml の choice 選択肢と呼び出しの形（合成 yml）
  local y c pin=0123456789abcdef0123456789abcdef01234567
  # 呼び出しジョブ 2 つ（release・release-host）と、呼び出しでないジョブ（guard）を持つ形
  {
    echo "        options:"
    echo "          - all"
    for c in "${RELEASE_CRATES[@]}"; do echo "          - ${c}"; done
    echo "permissions: {}"
    echo "jobs:"
    echo "  guard:"
    echo "    permissions:"
    echo "      contents: read"
    echo "      actions: read"
    echo "    env:"
    echo "      GITHUB_TOKEN: \${{ github.token }}"
    for c in release release-host; do
      echo "  ${c}:"
      echo "    # このジョブの permissions が publish ジョブの権限になる"
      echo "    permissions:"
      echo "      contents: read"
      echo "      id-token: write"
      echo "    uses: Fandhe-AI/actions/.github/workflows/crates-release.yml@latest"
      echo "    with:"
      echo "      auth: oidc"
      echo "      environment: crates-io-release"
    done
  } >"${tmp}/rel-ok.yml"
  out="$(workflow_problems "${tmp}/rel-ok.yml")"
  if [ -z "${out}" ]; then echo "OK(self-test): workflow choices valid"; else echo "NG(self-test): workflow choices valid: ${out}" >&2; fail=1; fi
  grep -v -- '- fandhe-browser-servo-host$' "${tmp}/rel-ok.yml" >"${tmp}/rel-nohost.yml"
  out="$(workflow_problems "${tmp}/rel-nohost.yml")"
  if [[ "${out}" == *"missing fandhe-browser-servo-host"* ]]; then echo "OK(self-test): workflow choice without the host"; else echo "NG(self-test): workflow choice without the host: '${out}'" >&2; fail=1; fi
  y="$(cat "${tmp}/rel-ok.yml")"$'\n'"          - fandhe-browser-extra"
  printf '%s\n' "${y}" >"${tmp}/rel-extra.yml"
  out="$(workflow_problems "${tmp}/rel-extra.yml")"
  if [[ "${out}" == *"expected ${#RELEASE_CRATES[@]} crate choices"* ]]; then echo "OK(self-test): workflow choice with an extra entry"; else echo "NG(self-test): workflow choice with an extra entry: '${out}'" >&2; fail=1; fi
  # wcheck LABEL WANT: rel-mut.yml の検査結果に WANT が含まれるか
  wcheck() {
    out="$(workflow_problems "${tmp}/rel-mut.yml")"
    if [[ "${out}" == *"$2"* ]]; then echo "OK(self-test): $1"; else echo "NG(self-test): $1: '${out}'" >&2; fail=1; fi
  }
  # wexpect LABEL WANT SED: rel-ok.yml を sed で書き換えた yml の検査結果に WANT が含まれるか
  wexpect() {
    sed -e "$3" "${tmp}/rel-ok.yml" >"${tmp}/rel-mut.yml"
    wcheck "$1" "$2"
  }
  # wawk LABEL WANT AWK: rel-ok.yml を awk で書き換えた yml（行の挿入・ジョブを絞った削除。sed の a\ は
  # 先頭の空白の扱いが BSD と GNU で違うため awk を使う）の検査結果に WANT が含まれるか
  wawk() {
    awk "$3" "${tmp}/rel-ok.yml" >"${tmp}/rel-mut.yml"
    wcheck "$1" "$2"
  }
  wexpect "workflow pins a full SHA" "no crates-release.yml call using @latest" "s/@latest/@${pin}/"
  wexpect "workflow uses a short SHA" "no crates-release.yml call using @latest" "s/@latest/@0123456/"
  wexpect "workflow uses @main" "no crates-release.yml call using @latest" "s/@latest/@main/"
  wexpect "workflow with id-token on a non-caller job" "allowed only in a job that calls crates-release.yml (found in job guard)" \
    "s/^      actions: read$/      id-token: write/"
  wawk "workflow with id-token at the top level" "id-token may appear only as the id-token: write permission" \
    '{ print } /^permissions: \{\}$/ { print "# id-token: write" }'
  wexpect "workflow with id-token in a comment" "id-token may appear only as the id-token: write permission" \
    "s/publish ジョブの権限になる/publish ジョブの権限になる（id-token）/"
  wexpect "workflow without id-token on the callers" "job release must grant exactly contents: read and id-token: write" \
    "/^      id-token: write$/d"
  wawk "workflow without id-token on the second caller" "job release-host must grant exactly contents: read and id-token: write" \
    '/^  release-host:$/ { h = 1 } h && /^      id-token: write$/ { next } { print }'
  wawk "workflow with an extra permission on a caller" "job release must grant exactly contents: read and id-token: write" \
    '{ print } /^      id-token: write$/ { print "      actions: read" }'
  wawk "workflow with a duplicated id-token on a caller" "job release must grant exactly contents: read and id-token: write" \
    '{ print } /^      id-token: write$/ { print }'
  wexpect "workflow with id-token: none on a caller" "id-token may appear only as the id-token: write permission" \
    "s/^      id-token: write$/      id-token: none/"
  wexpect "workflow with flow-style permissions on a caller" "job release must grant exactly contents: read and id-token: write" \
    "s/^    permissions:$/    permissions: read-all/"
  wawk "workflow with a caller without permissions" "job release has no permissions block" \
    '/^  release:$/ { r = 1 } /^  release-host:$/ { r = 0 } r && /^    permissions:$|^      contents: read$|^      id-token: write$/ { next } { print }'
  wexpect "workflow with contents: write" "write permissions must not appear" "s/contents: read/contents: write/"
  wexpect "workflow with a quoted write" "write permissions must not appear" 's/^      actions: read$/      actions: "write"/'
  wexpect "workflow with write-all on the jobs" "write permissions must not appear" "s/^    permissions:$/    permissions: write-all/"
  wexpect "workflow without the top-level permissions" "the top-level permissions must be exactly permissions: {}" \
    "/^permissions: {}$/d"
  wexpect "workflow with write-all at the top level" "the top-level permissions must be exactly permissions: {}" \
    "s/^permissions: {}$/permissions: write-all/"
  wawk "workflow with a non-caller without permissions" "job guard has no permissions block" \
    '/^  guard:$/ { g = 1 } /^  release:$/ { g = 0 } g && /^    permissions:$|^      contents: read$|^      actions: read$/ { next } { print }'
  wexpect "workflow with a permission outside the allowlist" "permission not in the allowlist" \
    "s/^      actions: read$/      pull-requests: read/"
  wawk "workflow with actions: read on a caller" "job release must grant exactly contents: read and id-token: write" \
    '/^  release:$/ { r = 1 } /^  release-host:$/ { r = 0 } { print } r && /^      id-token: write$/ { print "      actions: read" }'
  wexpect "workflow with a commented job header" "unexpected line at the job level" "s/^  release-host:$/  release-host: # x/"
  wexpect "workflow with a quoted job header" "unexpected line at the job level" 's/^  release-host:$/  "release-host":/'
  wawk "workflow with a job-level environment" "environment may appear only as environment: crates-io-release in the with:" \
    '{ print } /^  guard:$/ { print "    environment: crates-io-release" }'
  wawk "workflow with an environment in a non-caller job" "environment is allowed only in the with: of a job that calls crates-release.yml (found in job guard)" \
    '{ print } /^    env:$/ { print "      environment: crates-io-release" }'
  wawk "workflow without environment on the second caller" "job release-host must pass environment: crates-io-release exactly once" \
    '/^  release-host:$/ { h = 1 } h && /^      environment: crates-io-release$/ { next } { print }'
  wawk "workflow with secrets after a hash" "secrets must not be passed or referenced" \
    '{ print } /^    env:$/ { print "      X: \"#\" ${{ secrets.OTHER }}" }'
  wexpect "workflow with auth: token" "auth must be oidc" "s/^      auth: oidc$/      auth: token/"
  wexpect "workflow without auth" "job release must pass auth: oidc exactly once" "/^      auth: oidc$/d"
  wawk "workflow with a registry token passed" "secrets must not be passed or referenced" \
    '{ print } END { print "    secrets:"; print "      CARGO_REGISTRY_TOKEN: ${{ secrets.CARGO_REGISTRY_TOKEN }}" }'
  wawk "workflow with the registry token name in a comment" "CARGO_REGISTRY_TOKEN must not appear" \
    '{ print } END { print "    # CARGO_REGISTRY_TOKEN" }'
  wexpect "workflow with secrets: inherit" "secrets: inherit must not be used" "\$a\\
    secrets: inherit"
  wexpect "workflow with another environment" "environment must be crates-io-release" "s/environment: crates-io-release/environment: release-x/"
  wexpect "workflow with a second call not using @latest" "every Fandhe-AI/actions reference must use @latest" "\$a\\
    uses: Fandhe-AI/actions/.github/workflows/crates-release.yml@${pin}"

  [ "${fail}" -eq 0 ] || { echo "NG: check-publish-ready self-test failed" >&2; exit 1; }
  echo "OK: check-publish-ready self-test passed"
}

main() {
  if [ "$#" -eq 1 ] && [ "$1" = "--self-test" ]; then
    self_test
    return
  fi
  reject_args "check-publish-ready.sh [--self-test]" "$@"
  if ! has_cargo || ! has_members; then skip "no Cargo.toml or no member crate; check-publish-ready skipped"; fi
  require_cmd jq "required by check-publish-ready"
  local meta host_meta problems=""
  # JSON は標準出力のみ。cargo の警告（cli の [profile.release] 等）は標準エラーへ出るため混ぜない。
  meta="$(cargo metadata --no-deps --format-version 1)" || {
    echo "error: cargo metadata failed" >&2
    exit 1
  }
  # ホストは別 workspace（`--no-deps` なので依存は解決しない）
  host_meta="$(cargo metadata --no-deps --format-version 1 --manifest-path "${HOST_MANIFEST}")" || {
    echo "error: cargo metadata failed for ${HOST_MANIFEST}" >&2
    exit 1
  }
  problems="$(metadata_problems "${meta}")" || {
    echo "error: jq failed to evaluate publish settings" >&2
    exit 1
  }
  # 各検査の出力を改行で区切って連結する（改行が無いと別の検査の行が 1 行に繋がる）
  local more
  more="$(profile_problems Cargo.toml crates/fandhe-browser-cli/Cargo.toml fandhe-browser-cli)"
  [ -z "${more}" ] || problems+=$'\n'"${more}"
  more="$(profile_problems Cargo.toml "${HOST_MANIFEST}" "${HOST_CRATE}")"
  [ -z "${more}" ] || problems+=$'\n'"${more}"
  more="$(host_metadata_problems "${host_meta}" "$(section_value Cargo.toml '[workspace.package]' license)")" || {
    echo "error: jq failed to evaluate servo-host publish settings" >&2
    exit 1
  }
  [ -z "${more}" ] || problems+=$'\n'"${more}"
  more="$(host_version_problems Cargo.toml "${HOST_MANIFEST}")"
  [ -z "${more}" ] || problems+=$'\n'"${more}"
  more="$(workflow_problems .github/workflows/release.yml)"
  [ -z "${more}" ] || problems+=$'\n'"${more}"
  if [ -n "${problems}" ]; then
    echo "NG: crates.io publish readiness violations:" >&2
    printf '%s\n' "${problems}" >&2
    exit 1
  fi
  echo "OK: ${#RELEASE_CRATES[@]} release crates (${#PUBLIC_CRATES[@]} workspace members + ${HOST_CRATE}) are publish-ready; all other members set publish = false"
}

main "$@"
