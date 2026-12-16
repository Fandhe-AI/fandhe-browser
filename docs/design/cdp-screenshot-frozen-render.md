# CDP の撮影をスクリプトを止めた描画で行う設計（TASK-135）

**対象**: TASK-135 / `CDP-8` / `RENDER-8` / `RENDER-9` / `RENDER-11` / `SEC-2` / MS-12
**状態**: 設計（実装は本書のマージ後に、下の「実装の PR の切り方」の順で行う）
**関連 Issue**: #1625（元の issue）・#1756・#1757・#1762・#1765（2026-11-28 に保留で閉じた前の案）

## 目的

Playwright・Puppeteer の `page.screenshot()` が送る `Page.captureScreenshot` を受けられるようにする。
撮影の守りは AGENTS.md「撮影の守りの範囲」のまま変えず、狭めない。
つまり、ページが検査を妨害しても、伏せる対象の値・中身を確かめられない文書・伏せた世代を撮らない。
伏せる対象の `input` は、写しの中で値を空にしてから描く（下の「伏せる欄を空にする」。`RENDER-9`・#1964）。

## 前の案を閉じた理由と、本書の出発点

前の案（#1762）は、ページのスクリプトが動いたままの文書を、ページと同じ環境で動く直列化で検査してから撮っていた。
AI レビューの重い指摘は 2 つで、どちらも「ページのスクリプトが動く」ことが根だった。

- 検査の結果を、ページが改変できる経路（ページと同じ環境の直列化）で作っている
- 検査の後に、同じ文書の中でページが欄を足す・値を変えると、撮る画素が検査と食い違う

決まりを狭める案（#1765）は基準を緩めるものと判断された。そこで本書は、撮る文書でページのスクリプトを
一度も走らせない形から設計する（#1756 の最後のコメント。2026-11-28 のオーナー判断）。

## Servo 0.8.0 でスクリプトを止めて描けるか

結論: 描ける。次の 3 つを組み合わせる。どれも Servo の公開 API か、Web の標準の挙動で、Servo のソースは改変しない（[licensing](../../.claude/rules/licensing.md)）。

| 部品 | 使うもの | ソース（`servo` 0.8.0 系）で確かめたこと |
| ---- | -------- | ------------ |
| 文書の中身を本体から渡す | `WebViewDelegate::load_web_resource` の `WebResourceLoad::intercept`（ホストが既に読み込み先の検査 `guard.rs` で使う口） | 主フレームの文書の要求（`is_for_main_frame`）にも呼ばれ、応答のヘッダ・本文を埋め込み側が丸ごと決められる |
| ページのスクリプトを止める | 応答ヘッダ `Content-Security-Policy: sandbox allow-same-origin`（`allow-scripts` を付けない） | Servo は CSP の `sandbox` から文書の sandboxing flag を作り、`SANDBOXED_SCRIPTS_BROWSING_CONTEXT_FLAG` が立つと、`script` 要素（classic・module）とイベントハンドラ属性を走らせない |
| ホストの検査だけは走らせる | `WebView::evaluate_javascript` | 埋め込み側の評価は「スクリプトを走らせてよいか」の確認を通らずに動く。ページのスクリプトが一度も走らない環境なので、ページが直列化を差し替えることもできない（HTML だけで作れる上書きは T-3） |

- 差し替えた応答には `Content-Type: text/html; charset=utf-8` も付ける。Servo は `Content-Type` の charset を `<meta charset>` の先読みより先に採る
  （`dom/servoparser/encoding.rs`）。本体と同じ UTF-8 で読ませ、文字コードの違いで本体とホストの木が食い違うのを防ぐ（T-12）
- 実機の確認: 捨て用の作業木で、上の 2 つ目（応答ヘッダ）と 1 つ目＋2 つ目（差し替えた応答のヘッダ）の両方を実 Servo 0.8.0 で試した。
  結果は「実機の確認の結果」の節に書く
- `allow-same-origin` は付ける。付けないと文書の origin が opaque になり（HTML の標準の挙動）、CORS を使う読み込み（`crossorigin` 付きの画像・フォント）の
  結果が変わって描画が変わりうる。
  スクリプトが止まっている限り、同じ origin のままでも文書から何かを読み書きする主体がいない
- sandboxing flag は入れ子の閲覧文脈へ引き継がれる。ただし iframe などは下の検査で断るため、引き継ぎには頼らない
- `noscript` の中身は、実機では sandbox の文書でもテキストのままだった（下の結果）。ただしこれに頼らず、検査はどちらに転んでも欄を見落とさない形にする（下の T-4）
- 前例: 埋め込み側の差し替えで CSP の `sandbox` を付ける使い方の、上流での前例は確かめていない。
  上流の変更で効かなくなったときは、下の試験 S-1 が落ちる（T-11）

### 実機の確認の結果

2026-11-30、`servo =0.8.0`（macOS）で、servo-host の結合試験（`stdio_server`）の形を使って試した。fixture は、パース中のスクリプト・
`document.write`・`body` の `onload`・画像の `onerror`・`setTimeout`・module のスクリプトが、それぞれ印の要素を足すページ。
読み込みの後に `visibility`（ホストの `evaluate_javascript`）で印の有無を見た。

| 読み込み方 | 印の要素 | 静的な要素の `visibility` | `screenshot` |
| ---------- | -------- | ------------------------- | ------------ |
| 対照（ヘッダなし） | 6 つとも有る | 答える | 撮れる |
| 応答ヘッダ `Content-Security-Policy: sandbox allow-same-origin` | 6 つとも無い | 答える | 撮れる |
| 主フレームの要求を差し替え、同じヘッダと本文を返す | 6 つとも無い | 答える | 撮れる |

- `noscript` の中の要素は、3 つとも DOM に無かった（中身はテキストのまま）
- 試作のコードは捨て用の作業木に置き、本リポには入れていない。同じ確認を実装の PR 1 の試験（S-1）として固める

## 撮る流れ

撮るのは静的モード（CDP の `Page.navigate` が使うモード）の、本体が持つ今の確定文書（`NavigationResult` の URL と HTML。
ページ内 JS を本体で走らせた後の DOM を含む。`JS-4`）だけにする。操作モード（`AISNAP-16`）の文書は撮らずに断る（下の「やらないこと」）。

すべての手順を、描画ゲートの 1 回の予約の中で続けて行う（今の `AppState::capture_screenshot` と同じ予約）。

1. cdp: `Page.captureScreenshot` の引数を検査する（#1756 の表のまま。PNG・表示範囲に収まる `clip`・Playwright と Puppeteer の `fullPage`）。
   ブロッキングの処理は `spawn_blocking` で呼ぶ
2. core: 予約を取り、今の世代とモードを確かめる。伏せた世代（#1742）は断る。操作モードは断る
3. core: 今の確定文書の HTML を写しとして取り出す（上限 8 MiB。`RENDER-11` の `dom_snapshot` と同じ）。以後はこの写しだけを使う
4. core: 写しの伏せる欄を空にし（下の「伏せる欄を空にする」）、パースして木 A を作り、検査する（下の「検査」）。断るなら、ホストへ何も送らない
5. render → ホスト: `load_frozen { url, html }` を送る。ホストは今のページを閉じ、新しい WebView で `url` を読み込む。
   HTML は base64 で送る。主フレームの文書の要求はすべて差し替える（`url` と一致する最初の要求は写しの HTML と上の 2 つのヘッダ、
   それ以外は空の応答）。
   読み込みの後は、この WebView からの遷移をすべて断る。結果は `doc_seq`
6. render → ホスト: `inspect_dom` で、ホストが作った DOM の要素の並び（名前・名前空間・属性の名前と値）と、別の文書（iframe など）・
   ホストから見える shadow root の数を取る。木は prototype の getter を取り出して呼んで読む（T-3）。
   この要求は `load_frozen` で作ったページにだけ答え、それ以外は `invalid_state` にする（ページが動く文書の検査を、撮影の許可に使わせない）
7. core: 6 の並びが木 A の並びと一致しなければ断る。6 の数が 0 でなければ断る
8. render → ホスト: `screenshot { doc_seq, full_page }`。ホストは撮る前と後に今の文書の番号を比べ、違えば `stale` で画像を返さない
9. ホストは撮った後にこの WebView を閉じる。core は描画ゲートの「読み込み済みの世代」を無効にし、次の描画系の呼び出しで読み込み直させる
   （5 で今のページを閉じるため。5 以降でどう終わっても同じ。下の箇条）
10. cdp: PNG を base64 で返す。断った・失敗したときは画像を返さず、固定の英文のエラーにする

- 5〜8 のどこかで失敗したら、画像を返さない。スクリプトが動く今の静的モードの撮影（`load` → `screenshot`）へ黙って落とさない
- 5 以降でどう終わっても（断る・`stale`・期限切れ・ホストの異常終了）、ホストはこの WebView を閉じ、core は「読み込み済みの世代」を無効にする。
  欠けると、後の `element_visibility` などが、スクリプトの止まった文書に答えてしまう
- `load_frozen`・`inspect_dom` を `hello` の `capabilities` に載せない旧ホストには何も送らず、未対応（core の `Unsupported`、cdp は `-32000`）にする
- 本書の範囲では、ホストが本体の写しを描くのは `load_frozen` だけにする。設計 `servo-host-design.md` §3.4（ホストが自分で取得する）は、
  ほかの描画系の口では変えない。`load_frozen` でも、主フレームの文書のほかの読み込み（CSS・画像・フォント）は従来どおりホストが自分で取得する
  - 例外: Servo 0.9.0 からは、`<link rel=icon>` の無い http(s) の文書で Servo が同じ origin の `/favicon.ico` を自ら取りに行く
    （servo/servo#49513。止める pref は無い）。ページに参照が無くても対象へ Cookie と写しの URL の Referer 付きの通信が出るため、
    `load_frozen` のページでは写しの URL と同じ origin の `/favicon.ico` の画像の要求をホストが空の応答で終え、通信を出さない（`servo-host/src/page.rs` の `frozen_blocks`）
  - 副作用: 要求から自動取得と明示の参照は見分けられないため、写しのページが同じ URL を `<img>`・CSS で明示しても、写しの撮影では描かれない。
    通常の撮影（`load`）は塞がない

### 検査（4 と 7）

次のどれかがあれば、撮らずに断る。伏せる対象の判定は、スナップショットの第 2 層と同じ関数（`crates/fandhe-browser-core/src/interactive.rs` の
`sensitivity`）を使い、別の判定を作らない。

- 値・選択の属性（`value`・`checked`）が残る、伏せる対象の `input`（`type=password`、`autocomplete` が `current-password`・`new-password`・
  `one-time-code`・`cc-*`）。見えるかどうか（`display: none` など）は問わない。下の「伏せる欄を空にする」を通った写しには残らない
- 伏せる対象の `textarea`・`select`。値の有無は問わない（空にしたことを 7 で確かめられないため。下の節）
- 伏せる対象を判定できない欄（`autocomplete` が上限を超える）
- 別の文書を描く要素（`iframe`・`frame`・`object`・`embed`、名前空間は問わない）
- shadow root を作る宣言（`template` の `shadowrootmode`。値は問わない）と、ホストが数えた shadow root
- 4 では、写しの大きさ・要素数・深さが `RENDER-11` の上限を超える文書
- 伏せる欄を空にすると quirks mode が変わる写し（下の「伏せる欄を空にする」の前と後で描き方が変わるため）

4 は本体の写しにかけ、7 はホストが実際に作った DOM が 4 で検査した木と同じであることを確かめる。7 で検査をやり直す形にしないのは、
ホストから見えない木があるため（closed の shadow root は `el.shadowRoot` が null を返す）。宣言的な shadow root は作られた時点で
`template` が木から消えるので、木 A との食い違いとして捕まる。直列化と再パースが往復しない場合（`dom/serialize.rs` の既知の非往復ケース）も、
食い違えば断る（余分に断るだけで、見落とさない）。

- 木 A は、ホストと同じく `noscript` の中身をテキストとして読む（`ParseOptions` の `scripting_enabled = true`。実機の結果と同じ）
- 4 は、それとは別に `scripting_enabled = false` でもパースし、`noscript` の中身を要素として検査する。ホストの扱いが変わって
  `noscript` の中身を要素として描いても、見落とさない（その場合は 7 の比較でも断る）

### 伏せる欄を空にする（3 と 4 の間）

core は、検査の前に、写しの中の伏せる対象の `input` から `value`・`checked` を外し、`textarea` の中身を消す
（`crates/fandhe-browser-core/src/frozen.rs` の `blank_copy`。判定は上と同じ `sensitivity`）。4 の検査・5 で送る HTML・7 で比べる木 A は、
どれも空にした後の写しから作る。描画ゲートの同じ予約の中で行う。

- 通すのは `input` だけ。値・選択は属性にあり、ホストが作った DOM の属性を 7 で木 A と比べるので、空で描かれることを照合で確かめられる
- `checked` も外すのは、スナップショットの第 2 層（`interactive::redact_values`）と同じく、checkbox・radio の選択も伏せる値として扱うため
- `textarea` は空にしても断る。7 の並びは要素の名前と属性だけで、中身のテキストを比べないため
- `select` は断る。選んだ項目は `selected` の無い先頭の `option` でも描かれ、属性を外しても値が出ないことを確かめられないため
- 測る口（`Runtime.evaluate` の矩形。`DomBridge::match_elements`）は、値を空にする前の木の要素を木 A と比べるので、
  伏せる `input` の `value`・`checked` は比べない（`frozen.rs` の `blanked_element`）。比べるのは属性だけで、値はどこにも返さない

AGENTS.md「撮影の守りの範囲」の例外（写しの撮影で伏せる欄の値を空にして描く場合）の条件に合わせた形で、守りを狭めない。
撮った後に画素を塗る形・スタイルで文字を隠す形は採らない。

## 妨害の例と守り

ページのスクリプトは、本体のページ内 JS（`JS-4`）としてだけ走る。ホストの `load_frozen` の文書では一度も走らない。

| # | ページの妨害 | 守り |
| - | ------------ | ---- |
| T-1 | 検査の後に、欄を足す・値を書き換える・欄の種類を変える | ホストの文書ではスクリプトが走らず、DOM を変える主体がいない。本体では、検査も描画も同じ写しを使う（手順 3）ため、写しを取った後の本体の DOM の変化は撮る画素に届かない |
| T-2 | 撮る瞬間まで遅らせる（タイマー・`requestAnimationFrame`・読み込みの完了待ち） | ホストの文書ではタイマーを仕掛けるスクリプト自体が走らない。全ページの撮影で描画先の高さを伸ばして起きる `resize` にも、応じるハンドラが無い |
| T-3 | 検査の直列化を欺く（`document.childNodes` の差し替え・プロトタイプの改変・名前付きの要素による上書き） | ホストの文書の環境にはページのスクリプトが一度も入らない。HTML だけで作れる上書き（`<form name=childNodes>` など。今の Servo は未対応だが標準にはある）にも頼られないよう、`inspect_dom` は prototype の getter を取り出して呼ぶ。本体の検査は Rust の木を読み、ページ内 JS から差し替えられない |
| T-4 | スクリプトの有無で変わる中身（`noscript` の中の欄） | 4 は `noscript` の中身を要素としても検査する。ホストが要素として描けば、7 の比較でも断る |
| T-5 | 別の文書の中に欄を置く（`iframe`・`object`・`embed`） | 別の文書を描く要素がある文書は断る（4 と 7）。数はホストが数え、ページの申告に頼らない |
| T-6 | 直列化に出ない木に欄を置く（宣言的な shadow DOM。closed を含む） | `shadowrootmode` の宣言がある文書は 4 で断る。ホストのパースでだけ root ができても、`template` が木から消えるため 7 の比較で断る |
| T-7 | 読み込みの後に別の文書へ移る（`meta refresh`・リンク） | `load_frozen` の WebView からの遷移はすべて断る。撮る前と後の `doc_seq` が違えば画像を返さない |
| T-8 | 欄を CSS で隠して検査を逃れ、撮るときだけ見せる（アニメーション・メディアクエリ） | 伏せる `input` は見えるかどうかを問わず値を空にして描き、`textarea`・`select` は欄があれば断る。CSS は欄も値も作れない |
| T-9 | 主フレームの差し替えを外させ、スクリプトが動く本物の文書を読ませる（URL の正規化・リダイレクト） | `load_frozen` の間は、主フレームの文書の要求をすべて差し替える（一致しない要求は空の応答）。差し替えた写しを返したことをホストが確かめてから `doc_seq` を返す |
| T-10 | サブリソース（CSS・画像・フォント）から何かを走らせる | CSS・画像はスクリプトを走らせない。SVG の画像も画像の文脈ではスクリプトが走らない。読み込み先の制限は従来どおり（`RENDER-3`・`RENDER-10`） |
| T-11 | Servo の版上げで CSP の `sandbox` が効かなくなる | 下の試験 S-1 が落ちる。`servo` は `=x.y.z` で固定し、版上げの PR では servo-host の試験が CI で走る（`servo=true`） |
| T-12 | 本体とホストで文書の読み方を食い違わせる（`<meta charset>` で別の文字コードを指定し、本体では無害・ホストでは欄になる列を置く） | 差し替えた応答の `charset=utf-8` を `meta` の先読みより先に採らせる。食い違いが残っても、7 で木 A と比べて断る |

ページが欄を使わずに、自分の文字・絵として値を描くことは、どの撮影の形でも止められない。本書はこれを新しく守りの外にするものではない。
呼び出し元が入れた値は、伏せた世代（#1742）として断るまま変えない。

## 表示範囲と全ページ

- 大きさは今の描画の大きさ（既定 1280×800。`Emulation.setDeviceMetricsOverride` の例外で受けた 2 つの大きさ。`RENDER-8`）
- 表示範囲の撮影: `clip` なし、または今の描画の大きさと等倍で一致する `clip` だけを受ける（#1756 の表のまま）
- Puppeteer の `fullPage`（`clip` なしの `captureBeyondViewport: true`）: ホストの `full_page`（`servo-host-design.md` §2.3。幅はそのまま、高さを文書の高さまで伸ばして戻す）。
  スクリプトが止まっているため、伸ばす・戻すで起きる `resize` でページが変わらない
- Playwright の `fullPage`（幅・高さが `null` の `clip`）: 同じくホストの `full_page` で撮る。Playwright は文書の大きさを isolated world で
  `body` と `documentElement` の `scrollWidth` などの最大値として測って `clip` に入れる。本体が返すのは `documentElement` の 2 つだけで、
  `body` などは `undefined` のため最大値が `NaN`（JSON では `null`）になる。大きさはホストが実際の文書から決める
  - `documentElement` の値を読むと写しを 1 回測る（最大 3 秒待つ。測れなければ `undefined`）。撮る画像は変わらない
- Puppeteer の `fullPage` に `captureBeyondViewport: false` を付けたとき: 測った `documentElement` の大きさで
  `Emulation.setDeviceMetricsOverride` を送る。受理した 2 組以外は断るため、ページ全体の画像かエラーになる
  （[puppeteer-compat.md](./puppeteer-compat.md)。#1839）
- 範囲の撮影（Playwright・Puppeteer の `clip`）: 表示範囲に収まる、等倍で整数の `clip` を受け、ホストの `clip`（`servo-host-design.md` §2.3）で切り出す。
  はみ出す・小数の `clip` は断る。ホストが切る・丸めると画像の大きさが要求と食い違うため（Playwright は表示範囲へ切り詰めてから送る。
  Puppeteer は切り詰めず、`captureBeyondViewport: true` を付けて送る）
- 位置: 写しの URL から fragment を外して読み込み、位置 0 から描く。`autofocus` によるスクロールは sandbox が止める。
  `Page.getLayoutMetrics` は写しの位置と倍率 1 だけを返す（位置は [cdp-element-screenshot.md](./cdp-element-screenshot.md) の「画面の外の要素」。受けた大きさを応答に写さない。AGENTS.md「CDP の stealth 系メソッド登録」）
- 上限: `RENDER-9` の上限（寸法・総画素数）を伸ばす前に検査する（今のホストのまま）

## 試験の方針

固定の待ち時間で「起きない」を確かめる試験は書かない。止まったことは、同じ fixture をスクリプトが動く読み込みで描いた対照と比べ、
読み込みの完了までに必ず起きる効果（パース中のスクリプト・`document.write`・`load` のハンドラ・画像の `error` のハンドラ）で確かめる。

| # | 層 | 試験 |
| - | -- | ---- |
| S-1 | servo-host（実 Servo。`stdio_server`） | スクリプトの全形（classic・module・`document.write`・`onload`・`onerror`）を含む fixture を `load_frozen` で描くと、どの効果も DOM に無く、`evaluate_javascript` による検査は答える。同じ fixture を `load` で描いた対照では全部の効果がある |
| S-2 | servo-host（実 Servo と単体） | `load_frozen` の後に読み込みが終わった時点で、ループバックのサーバーに主フレームの文書の要求が 1 件も届いていない（差し替えが外れたら落ちる）。`meta refresh` などの遷移は、`load_frozen` の WebView の遷移を常に断る判定の単体試験と、撮る前後の `doc_seq` の比較で確かめる（移らないことを待って確かめる試験は書かない） |
| S-3 | servo-host（実 Servo） | iframe・shadow root の数が出る。closed の宣言的 shadow root の中の要素が並びに出ない（core の比較で断る材料）。名前付きの要素があっても並びが変わらない。`<meta charset>` 付きの写しが UTF-8 で読まれる。`load` で作ったページへの `inspect_dom` は `invalid_state` |
| S-4 | servo-host（実 Servo） | 全ページの撮影で、`resize` のハンドラを持つ fixture の DOM が変わらず、撮影の後に元の大きさへ戻る |
| S-5 | core（単体） | 検査の真理値表（伏せる対象の各型と値の有無・判定できない長さ・別の文書の要素・`shadowrootmode`・`noscript` の中の欄・上限超え）と、木 A との比較（一致・要素の欠け・属性の違い・名前空間の違い）。空にした写し（`value`・`checked`・`textarea` の中身）と、測る口が空にする前の木を木 A と突き合わせられること |
| S-6 | core（偽の描画層） | 伏せた世代・操作モード・検査で断る文書・木 A との食い違い・`stale` で、ホストの撮影が呼ばれない（`stale` は画像を返さない）。失敗のとき、スクリプトが動く撮影へ落ちず、読み込み済みの世代が無効になる |
| S-7 | render（偽のホスト） | `load_frozen` → `inspect_dom` → `screenshot` の順と `doc_seq` の受け渡し。旧ホストには何も送らず `Unsupported` |
| S-8 | cdp・接続試験 | #1756 の引数の表と、Playwright・Puppeteer の接続試験の `screenshot` 段階（偽の描画層）。断ったときは `-32000` で画像が無い |
| S-9 | cli（実 Servo。`cdp_real_host`） | Playwright の大きさで、値を入れたパスワード欄のあるログイン画面が、欄を空にした画面と同じ画像になる。伏せる `textarea`・`select`・判定できない欄の文書は `-32000` |

## 実装の PR の切り方

[pr-scope](../../.claude/rules/pr-scope.md) の目安（試験込み +300 行前後）で、単独に検証が閉じる層で分ける。
使える経路に要る守りは同じ PR に入れる。どの PR も、cdp の口（PR 5）が入るまでは利用者から使えない。

| PR | 範囲 | 守りと試験 |
| -- | ---- | ---------- |
| 1 | servo-host: `load_frozen`（主フレームの差し替え・`Content-Type` の `charset=utf-8`・CSP の `sandbox`・遷移を断る・新しい WebView・どう終わっても閉じる）。要求フレームの上限をこの要求の分だけ広げる（HTML は base64 で送り、上限は 8 MiB の base64 の長さ 4 × ⌈8 MiB ÷ 3⌉ バイトに要求の残りの定数を足した大きさ。確保の前に検査） | S-1・S-2 |
| 2 | servo-host: `inspect_dom`（`load_frozen` のページだけに答える・要素の並び・prototype の getter で読む）と `screenshot` の `doc_seq`（前と後の比較・`stale`）。プロトコルのスキーマ・fixture | S-3・S-4 |
| 3 | render: プロトコルの型と `HostRenderer` の `load_frozen` → `inspect_dom` → 検査の呼び返し → `screenshot` を 1 つのロックで続ける口。旧ホストの `Unsupported` | S-7 |
| 4 | core: 写しの検査（`sensitivity` を使う・2 通りのパース）と木 A との比較、`AppState` の撮影の口（予約・伏せた世代・操作モード・写し・失敗のときも含む読み込み済みの世代の無効化） | S-5・S-6 |
| 5 | cdp: `Page.captureScreenshot`・`Page.getLayoutMetrics`（#1756 の形）と接続試験の `screenshot` 段階。#1625 を閉じる | S-8 |

PR 1・2 はホストの中で閉じ、本体からはまだ呼ばれない。PR 3 は 1・2 の後、PR 4 は 3 の後、PR 5 は 4 の後に入れる。

## やらないこと

- AGENTS.md「撮影の守りの範囲」の変更（変えない・狭めない）
- 操作モードの文書の撮影（ページのスクリプトが動いている文書を、止めて描き直すと画素が今の画面と変わる。別に設計する）
- CLI の `screenshot`・`POST /ai/screenshot` を本書の流れへ移すかの決定（`docs/decisions/2026-12-10-local-app-and-mcp-capture.md` で決めた）
- 要素の撮影（`DOM.getBoxModel`。Playwright はその前に本体の JS に無い `getComputedStyle` などを呼ぶ）、JPEG・WebP、
  `Page.getLayoutMetrics` の大きさ（#1756 の「やらないこと」のまま）
- 伏せる `textarea`・`select` の撮影（空にしたことをホストとの照合で確かめられない）
