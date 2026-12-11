# egress プロキシは一覧が無いときも `localhost` をループバックに固定する

- **判断日**: 2026-12-11（開発担当の判断）
- **対象**: render の egress プロキシ（`crates/fandhe-browser-render/src/egress_proxy/server.rs` の `localhost_addrs`）と
  core の取得（`crates/fandhe-browser-core/src/fetch.rs` の `SafeResolver`・`check_network_target_url_with_targets`）
  の `localhost` の扱い
- **関連**: #1983・#1957・`RENDER-3`・`SEC-2`・TASK-134・MS-12
- **前の決定**: [2026-12-10-local-app-and-mcp-capture.md](2026-12-10-local-app-and-mcp-capture.md)
  （一覧の `localhost` は名前解決せず `127.0.0.1`・`::1` に固定する）

## 背景

起動時に許す宛先の一覧（`--allowed-target`）を指定しない起動でも、egress プロキシは `localhost` を OS の名前解決に
回さずループバックに固定している。一覧の `localhost` に限った前の決定より広いため、この扱いでよいかを決める。

今の扱い（2026-12-11 の main）:

| 検査点 | `localhost`（大文字小文字を問わない） | `localhost.`・`*.localhost` |
| --- | --- | --- |
| egress プロキシ | 一覧の有無によらずループバックに固定 | OS の名前解決 |
| core の取得（`SafeResolver`） | 一覧にあるときだけ固定。無ければ OS の名前解決 | OS の名前解決 |
| core の文字列の検査（render へ渡す URL） | 一覧に一致しなければ、名前解決せずに断る | 一覧によらず、名前解決せずに断る |

- 名前解決をする 2 つの検査点（egress プロキシ・`SafeResolver`）は、一覧に一致しなければ、解決した先が内側のアドレスなら断る
- 内側を許す設定（`allow_private_network_access`）では、3 つの検査点とも断らない

## 決定

今の扱いを保つ。egress プロキシは、一覧が無いときも `localhost` をループバックに固定する。

## 理由

- OS の hosts に依らない方が安全側に倒れる。hosts で `localhost` を外のアドレスへ向けても、プロキシが外へ出ない
- hosts が `localhost` をループバックへ向けている通常の環境では、内側を断る起動の拒否の結果は変わらない。
  固定した先はループバックで、一覧に無ければ断る。報告するアドレスだけが OS の解決結果と違いうる
- 内側を許す設定では、`localhost` は一覧が無くても手元に届く。これは設定どおりの挙動で、解決先が OS で変わらない分だけ
  予測しやすい
- core の `SafeResolver` は、一覧に `localhost` が無ければ OS の解決結果を使う。hosts が `localhost` を公開アドレスへ
  向けた環境では、core はその公開アドレスへ取得しうる（外への取得で、内側へは届かない）。この差は今は揃えない

## 変えないもの

- 一覧の `localhost` は名前がちょうど `localhost` のときだけ一致する。`localhost.`・`*.localhost` は一覧にあっても書けず、
  一致しない
- 一覧を指定しない起動で内側のアドレスを断ること
- 回帰テスト: `render_3_localhost_is_fixed_without_resolver`・`render_3_localhost_is_fixed_with_empty_list`・
  `render_3_localhost_is_fixed_and_denied_without_list`
  （`crates/fandhe-browser-render/tests/egress_proxy.rs`）、`render_3_safe_resolver_fixes_only_listed_localhost`
  （`crates/fandhe-browser-core/src/fetch.rs`）
