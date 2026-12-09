# ページ全体の撮影に使う文書の大きさの実測値を、CDP の操作側へ返すことを認める

- **判断日**: 2026-12-09（オーナー判断。yu-doly）
- **対象**: AGENTS.md「CDP の stealth 系メソッド登録」のうち、要素の矩形の例外が認める値と返す先
- **関連**: #1839・TASK-135・MS-12・`CDP-8`・`RENDER-9`・`SEC-2`
- **前の決定**: [2026-12-03-element-rect-exception.md](./2026-12-03-element-rect-exception.md)（本記録はその例外の (1) の返す値と (2) の返す先に、文書の大きさを 1 つ足す）・
  [2026-12-04-scroll-position-exception.md](./2026-12-04-scroll-position-exception.md)（「変えないもの」の `scrollWidth`・`scrollHeight` を本記録の範囲だけ改める）
- **契約**: [puppeteer-compat.md](../design/puppeteer-compat.md)「撮影」

## 決定

Puppeteer の `page.screenshot({ fullPage: true, captureBeyondViewport: false })` が、表示範囲だけの画像を成功として返さないようにするため、前の決定の 4 つの条件に加えて次をすべて満たす実装に限り、文書の大きさを返してよい。

- **実測値だけ**: ページのスクリプトを走らせない写しを受理した大きさで描き、その描画で読んだ `document.documentElement` の `scrollWidth`・`scrollHeight` だけを返す
- **返す先**: CDP の isolated world の `document.documentElement.scrollWidth`・`scrollHeight` に限る。ほかの要素（`body` を含む）の `scrollWidth`・`scrollHeight` は返さない（`undefined` のまま）
- **作った値を返さない**: 本体（core など）で値を組み立てること、測れないときに画面の大きさ・`html` の矩形などの代わりの値で埋めることはしない。測れなければ `undefined` にする
- **回帰テストで固定**: 次の 2 つを実 Servo で確かめる。テストの無い実装はこの例外に当たらない
  - 受理する 2 つの引数（1280x720・800x600）それぞれで、標準モードで横にはみ出さない文書について、返した `scrollWidth` が画面の幅と、`scrollHeight` がページ全体の撮影画像の高さと一致する
  - main world の評価から 2 つの値が読めない（ページのスクリプトから見える値は変えない）

Puppeteer は測った大きさで `Emulation.setDeviceMetricsOverride` を送る。サーバーは受理する 2 つの引数以外を `-32602` で断るため、文書が画面に収まらないときはエラー、収まるときは正しい画像になる。受理する引数は広げない。

## 変えないもの

- main world とページのスクリプトから読める経路に値を出すことは、従来どおり P0
- `innerWidth`・`innerHeight`・`screen.*`・`visualViewport` の幅・高さ、`Page.getLayoutMetrics` の大きさ（`contentSize` を含む）は返さない
- `Emulation.setDeviceMetricsOverride` が受理する 2 つの引数
- 撮影の守り。撮影を断る文書は、測ることも断る

## 例外で残ること

どれも承知の上で受け入れる。

- 文書の高さが分かる。操作側は `html` などの矩形から近い値をすでに読める。はみ出した内容（絶対配置など）の分だけ情報が増える
- Playwright 以外の CDP クライアントも同じ値を読める
- 2 つの値を読むと写しを測り直すため、CSS・画像の読み直しが 1 回増える見込み。Puppeteer だけでなく、`documentElement.scrollWidth` を測る Playwright の `fullPage: true` の撮影でも 1 回増える（読み直しの要求の出方は [2026-12-04 の決定記録](./2026-12-04-scroll-position-exception.md)「例外で残ること」と同じ）

## 理由

- Puppeteer は `captureBeyondViewport: false` のとき、isolated world で測った文書の大きさへ画面を変えてから撮る。値が無いと画面は変わらず、サーバーは通常の撮影と区別できない
- 前の決定が認める返す先に、文書の大きさは入っていない

## 当時の代替案

- **制約として文書に書くだけで閉じる**: 誤った画像が成功として返り続けるため採らない
- **`captureBeyondViewport: false` の撮影を断る**: 通常の撮影と同じ引数で届くため、サーバーでは見分けられない
- **`body` の値や `Page.getLayoutMetrics` の `contentSize` も返す**: Puppeteer の流れに要らないため広げない
