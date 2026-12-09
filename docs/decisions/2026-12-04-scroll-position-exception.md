<!-- 決定記録。AGENTS.md「CDP の stealth 系メソッド登録」の行と docs/design/anti-bot-review.md「CDP-6 の継続監視」へは、本記録のマージ後に別の PR で写す。写すまでは AGENTS.md の現行の基準が正 -->

# 画面の外の要素の撮影に使うスクロール位置の実測値を、CDP の操作側へ返すことを認める

- **判断日**: 2026-12-04（オーナー判断）
- **対象**: AGENTS.md「CDP の stealth 系メソッド登録」のうち、要素の矩形の例外が認める値と返す先
- **関連**: #1874・#1807・#1790・TASK-135・MS-12・`CDP-8`・`RENDER-9`・`SEC-2`
- **前の決定**: [2026-12-03-element-rect-exception.md](./2026-12-03-element-rect-exception.md)（本記録はその例外に、スクロール位置を 1 つ足す）
- **契約**: [cdp-element-screenshot.md](../design/cdp-element-screenshot.md)「画面の外の要素」

## 決定

Playwright の `locator.screenshot()` で画面の外の要素を撮るため、前の決定の 4 つの条件に加えて次をすべて満たす実装に限り、スクロール位置を返してよい。

- **実測値だけ**: ページのスクリプトを走らせない写しを実際に動かし、その写しで測った位置だけを返す。要求しただけの位置・計算で作った位置は返さない
- **返す先**: CDP の isolated world の `scrollX`・`scrollY` と、`Page.getLayoutMetrics` の `pageX`・`pageY` に限る
- **位置を変える口**: `DOM.scrollIntoViewIfNeeded` だけ。動かした後に測り直した矩形が表示範囲に収まるときだけ、成功を返して位置を覚える。
  測り直しと撮影は、覚えた位置を写しに再現するだけにする
- **古い値を返さない**: 確定文書か画面の大きさが変わるか、撮影を断る状態になれば 0 に戻す。動かす前に測った矩形は返さない
- **回帰テストで固定**: 次の 2 つを実 Servo で確かめる。テストの無い実装はこの例外に当たらない
  - 受理する 2 つの引数（1280x720・800x600）それぞれで、動かした後に測った矩形の大きさと場所が、撮影画像の実寸と画素に一致する
  - main world の評価から位置が読めない

## 写す文

次の PR で、この 2 つをそのまま足す。コードより先にマージする（ai-review は base の AGENTS.md で判定するため）。

`AGENTS.md`「CDP の stealth 系メソッド登録」の行の末尾（「…へ受理した値を写す変更は従来どおり P0 で指摘する」の後。1 行のまま続ける）:

```text
。例外として、上の 4 つを満たす実装に限り、(1) の返す値と (2) の返す先に、次のスクロール位置を加えてよい（2026-12-04 オーナー判断。#1874・`CDP-8`・`RENDER-9`・TASK-135・MS-12。[決定記録](docs/decisions/2026-12-04-scroll-position-exception.md)）: 写しを実際に動かし、その写しで測った位置。返す先は CDP の isolated world の `scrollX`・`scrollY` と、`Page.getLayoutMetrics` の `pageX`・`pageY` に限る。位置を変える口は `DOM.scrollIntoViewIfNeeded` だけで、動かした後に測り直した矩形が表示範囲に収まるときだけ成功を返して位置を覚える（測り直しと撮影は、覚えた位置を写しに再現するだけ）。要求しただけの位置・計算で作った位置は返さない。確定文書か画面の大きさが変わるか、撮影を断る状態になれば 0 に戻し、動かす前に測った矩形は返さない。この追加に当たるのは、受理する 2 つの引数それぞれで、動かした後に測った矩形の大きさと場所が撮影画像の実寸と画素に一致することと、main world の評価から位置が読めないことを、実 Servo の回帰テストで固定した実装に限る。この追加の条件を 1 つでも満たさない実装、位置を main world とページのスクリプトから読める経路に出す変更、`visualViewport` の幅・高さ、`Page.getLayoutMetrics` の大きさ、`scrollWidth`・`scrollHeight` を返す変更、`DOM.scrollIntoViewIfNeeded` で本体の文書・操作モードの文書を動かす変更は従来どおり P0 で指摘する
```

`docs/design/anti-bot-review.md`「CDP-6 の継続監視」の、2026-12-03 の補足の箇条書きの後:

```text
補足（2026-12-04 オーナー判断。[決定記録](../decisions/2026-12-04-scroll-position-exception.md)・#1874・`CDP-8`・`RENDER-9`・TASK-135・MS-12）: 画面の外の要素を撮るため、直前の補足をすべて満たす実装に限り、写しを実際に動かして測ったスクロール位置も返してよい。

- 返す先は CDP の isolated world の `scrollX`・`scrollY` と、`Page.getLayoutMetrics` の `pageX`・`pageY` に限る。main world とページのスクリプトから読める経路、`visualViewport` の幅・高さ、`Page.getLayoutMetrics` の大きさ、`scrollWidth`・`scrollHeight` は例外に含めない
- 位置を変える口は `DOM.scrollIntoViewIfNeeded` だけ。動かした後に測り直した矩形が表示範囲に収まるときだけ成功を返して位置を覚える（測り直しと撮影は、覚えた位置を写しに再現するだけ）。要求しただけの位置・計算で作った位置は返さない。この口で本体の文書・操作モードの文書は動かさない
- 確定文書か画面の大きさが変わるか、撮影を断る状態になれば 0 に戻す。動かす前に測った矩形は返さない
- 受理する 2 つの引数それぞれで、動かした後に測った矩形の大きさと場所が撮影画像の実寸と画素に一致することと、main world の評価から位置が読めないことを、実 Servo の回帰テストで固定する
```

## 変えないもの

- main world とページのスクリプトから読める経路に位置を出すことは、従来どおり P0
- `visualViewport` の幅・高さ、`Page.getLayoutMetrics` の大きさ、`scrollWidth`・`scrollHeight` は返さない（`documentElement` の `scrollWidth`・`scrollHeight` は [2026-12-09 の決定](./2026-12-09-document-size-exception.md)の範囲で返してよい）
- `DOM.scrollIntoViewIfNeeded` が動かすのは、撮影と測定のための写しだけ。本体の文書と操作モードの文書は動かさない
- 撮影の守り。撮影を断る文書は、動かすことも測ることも断る
- Puppeteer の要素の撮影は未対応のまま（#1875）。この例外で足りるようにはならない

## 例外で残ること

どれも承知の上で受け入れる。

- ページの端まで動かした位置は「ページの高さ − 画面の高さ」になり、受理した画面の高さを逆算できる。操作側は `html` などの矩形から同じ値をすでに読める
- Playwright 以外の CDP クライアントも同じ値を読める
- 動かして測り直すたびに写しを読み直すため、`scrollIntoViewIfNeeded` 1 回につき CSS・画像の読み直しが 1 回増える見込み。
  実 Servo 0.8.0 では、`no-store` は取り直し、`no-cache`・指定なしは更新の確認の要求になり、`max-age` の期限内は要求が出ない。
  位置を動かすこと自体では増えず（`loading=lazy` の画像も最初に取得する）、動かした位置はサーバーに見えない

## Servo を上げるとき

`loading=lazy` の画像の取得などから、動かした位置がサーバーに見えないかを確かめる。見えるなら、この例外を見直す。

## 理由

- Playwright は、撮る範囲を「要素の矩形 + `scrollX`・`scrollY`」で計算する。動かした後の本当の位置を返さないと、別の場所が撮れる
- 前の決定が認める返す先に、スクロール位置は入っていない

## 当時の代替案

- **位置 0 のまま成功を返す**: 動かさずに成功を返すことになるため採らない
- **画面の外の要素を断り続ける**: 例外は増えないが、ページの下の方の要素が撮れないため採らない
- **Puppeteer の要素の撮影にも広げる**: 測った値を返す口がさらに要る（[puppeteer-compat.md](../design/puppeteer-compat.md)「要素の撮影が未対応の理由」）ため採らない
