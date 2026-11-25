// PR 題名用の commitlint 設定（#1655。scripts/lint-docs.sh pr-title から使う）。
//
// ルールは commitlint.config.mjs と同じ。コミット範囲の検査はマージコミット等を除外するため
// commitlint の defaultIgnores を使うが、PR 題名は squash マージで main のコミットになるため
// 除外を無効にする（「Merge ...」「Revert ...」等の題名も type と形式を検査する）。
import base from './commitlint.config.mjs';

export default {
  ...base,
  defaultIgnores: false,
  ignores: [],
};
