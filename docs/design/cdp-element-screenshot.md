# CDP の要素の撮影（`locator.screenshot()`）の設計（TASK-135）

**対象**: TASK-135 / `CDP-8` / `RENDER-8` / `RENDER-9` / `SEC-2` / MS-12
**状態**: 実装済み。画面の大きさの指定が無いとき（`viewport: null`）も、あるとき（既定の Playwright）も撮れる。画面の外の要素は、写しを動かして撮る（Mac と画面の無い Ubuntu で確認。#1874）
**関連**: #1790・[cdp-screenshot-frozen-render.md](./cdp-screenshot-frozen-render.md)（撮影の土台。以下「撮影の設計」）

## 目的

既定の画面サイズの Playwright で、`locator.screenshot()` を通す。Playwright は撮る前に要素の大きさと位置を本体へ尋ねるが、
本体は配置を計算しないため答えられない。Servo ホストで写しを測り、その実測値で答える。

## 前提

- 実測値を CDP の操作側へ返すには、AGENTS.md「CDP の stealth 系メソッド登録」（P0）に例外が要る。
  決定は `docs/decisions/2026-12-03-element-rect-exception.md`（#1851）。4 つの条件を 1 つでも外す変更は P0 になる
- 測るのは今の画面の大きさで、`FrozenCapture` に渡して撮影と同じ照合を通す。測る間に変わったら値を返さない
- 撮影の守り（AGENTS.md「撮影の守りの範囲」）は変えない。撮影を断る文書は、測定も断る
- 測るのは静的モードの確定文書の写しだけ。操作モードの文書は断る（今の撮影と同じ）

## 流れ

1. Playwright が isolated world で `getComputedStyle`・`getBoundingClientRect` を呼ぶ
2. core は、今の確定結果・画面の大きさの測定値を覚えていれば、それで答える。無ければ写しを測る（次の節）
3. Playwright が `requestAnimationFrame` で要素が動いていないかを見る。1 コマごとに写しを測り直し、覚えた値を置き換えてから呼び出す
4. `DOM.scrollIntoViewIfNeeded` は、要素が表示範囲（測ったときの画面の大きさ）に収まるときだけ成功にする。収まらなければ写しを動かす（「画面の外の要素」）。測った値は返さない
5. `DOM.getBoxModel` は実測値から 4 つの四角形を返す。`scrollX`・`scrollY` は写しの位置（動かしていなければ 0）
6. `Page.captureScreenshot` の `clip` で撮る

## 測る口

撮影の設計の「撮る流れ」の 2〜7 をそのまま使い、8 の `screenshot` を `measure_frozen` に替える。
予約から測定の終わりまで描画ゲートを持ち続け、伏せた世代・操作モード・伏せる `textarea`・`select`・iframe などは同じ関数で断る。
伏せる `input` は撮影と同じく値を空にした写しで測る。

```text
load_frozen { url, html } → inspect_dom → core の検査 → measure_frozen { doc_seq }
```

既存の `inspect_dom`・`screenshot` の応答には項目を足さない。応答が太ると、今撮れているページが上限で落ちるため。

### ホストと本体の間の型（D と E の契約）

メソッド名は `measure_frozen`。静的モードのホストだけが `hello` の `capabilities` に載せる。

```json
{ "v": 1, "id": 3, "method": "measure_frozen", "params": { "doc_seq": 3 } }
```

```json
{ "v": 1, "id": 3, "result": {
  "doc_seq": 3,
  "styles": [
    { "display": "block", "visibility": "visible", "cursor": "auto",
      "edges": [8, 8, 8, 8, 0, 0, 0, 0, 0, 0, 0, 0] },
    { "display": "none", "visibility": "visible", "cursor": "auto", "edges": null }
  ],
  "elements": [[0, 8, 8, 1264, 18.5], [1]]
} }
```

| 項目 | 型と決まり |
| ---- | ---------- |
| 要求の `doc_seq` | 必須。`load_frozen` の結果の値。今の文書と違えば `stale` |
| 応答の `doc_seq` | 測った文書の番号。測る前と後で変われば `stale` で、値を返さない |
| `elements` | `inspect_dom` の `elements` と同じ順・同じ件数。1 件は `[style, x, y, width, height]`。描かれない要素（`getClientRects()` が空）は `[style]` だけ |
| `style` | `styles` の添字（0 以上、件数未満の整数） |
| `x`・`y`・`width`・`height` | `getBoundingClientRect()` の値（CSS px）。有限の数。`width`・`height` は 0 以上 |
| `styles` | 同じ値の組は 1 件にまとめる。件数は `elements` の件数以下 |
| `display`・`visibility`・`cursor` | `getComputedStyle` の値。英小文字と `-`・空白の 1〜64 文字。外れる値（`cursor: url(…)` など）は `null` |
| `edges` | 幅 12 個（margin・border・padding の順に、それぞれ上・右・下・左。CSS px の有限の数。border・padding は 0 以上）。描かれない要素と、平行移動以外の変形（祖先の変形を含む）がかかる要素は `null` |

- 読み方: `inspect_dom` と同じく、ページが上書きできない prototype の関数を取り出して呼ぶ。固定のスクリプトで、ページ由来の値を連結しない
- ページの寿命: `screenshot` と同じく 1 回だけ答え、成否に関わらず `load_frozen` のページを閉じる
- 上限: 要素数 200,000・応答のフレーム 12 MiB・期限 30 秒。`inspect_dom` と同じ値を使い、`hello` の `limits` に項目を足さない。超えたら切り詰めず `too_large`
- 誤り: ページが無い `not_loaded`、`load_frozen` のページでない `invalid_state`（ページは閉じない）、`stale`・`too_large`・`timeout` は既存の意味のまま
- 本体は応答を信用しない。上の決まりから外れる値・`inspect_dom` と違う件数は、プロトコル違反としてホストを捨てる
- `capabilities` に `measure_frozen` が無い旧ホストには、`load_frozen` も送らず `Unsupported` にする

### 本体の中の口（E と F の契約）

```rust
// core::render（既定の実装は Err(RenderError::Unsupported)）
fn measure_frozen(
    &self,
    capture: &FrozenCapture, // area は Viewport。viewport は撮影と同じ照合に使う
    check: &mut dyn FnMut(&FrozenDom) -> Result<(), RenderError>,
) -> Result<FrozenLayout, RenderError>;

// core::state（覚えた値があればそれを返す。refresh = true は測り直す）
pub fn frozen_layout(&self, refresh: bool) -> Result<Arc<FrozenLayout>, RenderError>;
```

- `FrozenLayout` は、要素の並び（`FrozenDom` と同じ順）と、`measure_frozen` の応答を検証した値を持つ
- 覚えるのは最後の 1 件だけ。確定結果そのもの（同じ番号の世代でも別の状態なら別物）と画面の大きさが両方同じときだけ使う。使うたびに、伏せた世代と操作モードでないことを確かめ直す
- 同時に来た同じ測定は 1 本にまとめ、後から来た側は結果を待つ（isolated world の評価は 1 本のスレッドで直列のため、待ちは全セッションを止める）

## ページ内の API（F・G）

- 足す先は isolated world だけ。main world とページのスクリプトの実行環境には、JS の関数だけでなく Rust 側の口も渡さない
- 値は要素ごとに返す。全要素をまとめて JS へ渡すと、20,000 要素で応答の上限を超えた（試作）
- 評価環境の DOM と `FrozenLayout` の並びを比べ、合わなければ例外にする（`noscript` の読み方が違うため）。評価環境の DOM を変えた後も、変える前の値を返さず例外にする
- `createTreeWalker` は足さない。Playwright は撮影の準備でこれを使って `style` を差し込むため、足すと上の「DOM を変えた後」に当たる見込み（読解。未実測）
- `isConnected` も足す。Playwright は測る前に、要素が文書の中にあるかをこれで見る
- 最初の呼び出しは測定を**最大 3 秒**待つ。**この 3 秒は案で、未検証**。評価の期限 5 秒に収めるための値で、過ぎたら例外にし、測定は続けて次の呼び出しで使う。Playwright は例外をやり直さず、その操作を失敗にする（playwright-core 1.63.0 の読解。未実測）
- `requestAnimationFrame` は評価の期限の外で進める。コマ数の上限・間隔・1 回の呼び出し全体の期限を置く（値は G で測って決める）

## 断るもの・制約

| 場合 | 扱い |
| ---- | ---- |
| 表示範囲の外にある・はみ出す要素 | 写しを動かしても収まらなければ `DOM.scrollIntoViewIfNeeded` を断る（「画面の外の要素」）。動かさずに成功を返さない |
| `edges` が `null` の要素 | `DOM.getBoxModel` を断る。測れない値を作らない |
| 撮影を断る文書（伏せる `textarea`・`select`・iframe など） | 測定も断る |
| 画像が遅いページ | 測定が 3 秒を超えると、最初の呼び出しは失敗する（試作では 8 秒遅れる画像で 8.2 秒） |
| 測定と撮影の間のずれ | 別の描画なので、画像などの取り直しで矩形と画素がずれることがある。受け入れる |
| 画面の大きさが測定と撮影の間で変わる | 測った値は使い回さず、次の読み取りで測り直す。`clip` が新しい大きさに収まらなければ撮影を断る。収まれば、新しい大きさで描いた画像の同じ範囲が撮れる（別の接続が変えたとき） |

## 画面の外の要素（#1874）

`DOM.scrollIntoViewIfNeeded` で写しを実際に動かし、測り直してから撮る。位置を返すには AGENTS.md の例外が要る。
条件は[決定記録](../decisions/2026-12-04-scroll-position-exception.md)が正で、1 つでも外す変更は P0 になる。

### 動かす・覚える

1. 今の位置で要素が収まっていれば、動かさずに成功にする（今と同じ）
2. 画面より大きい要素は断る。それ以外は、要素が画面の中央に来る位置を求め、写しをそこへ動かして測り直す
3. 測り直した矩形が表示範囲に収まるときだけ成功にし、ホストが返した実際の位置を覚える。収まらなければ今と同じエラーで断り、位置は変えない

- 位置は、確定文書と画面の大きさの組に 1 つ。どちらかが変わるか、撮影を断る状態になれば 0 に戻す
- 位置は文書ごとに持ち、1 件だけの矩形の記憶とは分ける（別のページを測っても消えない）。矩形の記憶は、位置も同じときだけ使う
- 覚えた後の測定（`requestAnimationFrame` の測り直しを含む）と CDP の撮影は、写しを覚えた位置へ動かしてから行う。実際の位置が覚えた位置と違えば、値も画像も返さない

### 操作側に見えるもの

| 口 | 値 |
| -- | -- |
| isolated world の `scrollX`・`scrollY`、`Page.getLayoutMetrics` の `pageX`・`pageY` | 覚えた実測の位置。片方だけ 0 のままにしない。大きさは今までどおり返さない |
| `getBoundingClientRect`・`DOM.getBoxModel` | 覚えた位置での、表示範囲の左上からの値 |
| `Page.captureScreenshot` の `clip` | 文書の座標として受け、覚えた位置の表示範囲に収まるときだけ撮る |
| 要素を撮った後の `page.screenshot()` | 動いた位置の画面が写る。`fullPage` は変えない |
| main world とページのスクリプト | 位置を読む口は無い |
| `/ai/screenshot`・コマンドの撮影 | 位置は常に 0 |

### ホストへの要求

`measure_frozen` と、`load_frozen` のページの `screenshot` に、省略できる `scroll: [x, y]` を足す。

| 項目 | 型と決まり |
| ---- | ---------- |
| 要求の `scroll` | 0 以上の整数 2 つ（CSS px）。無ければ今と同じ。`full_page`・`selector` とは同時に指定できない |
| `measure_frozen` の応答の `scroll` | 動かした後に読んだ実際の位置。0 以上の有限の数 2 つ。要求に `scroll` があるときだけ返す |
| `screenshot` | 動かした後の実際の位置が要求と違えば、撮らずに `stale` |
| `capabilities` | `measure_frozen.scroll`・`screenshot.scroll`。両方そろわない旧ホストには `scroll` を送らず、今のエラーで断る |

- 動かし方: 固定のスクリプトに数値を引数で渡す。`scrollTo` はページが上書きできない記述子から取り出し、すぐに動く指定（`behavior: "instant"`）で呼ぶ。写しの URL は変えない（`:target` が変わるため）
- 覚えるのは整数の位置だけ。実際の位置が小数なら断る（`clip` が整数で、別の範囲になるため）
- Servo の `scrollX`・`scrollY` は小数を切り捨てる。端の位置が小数のときは、ホストが読んだ整数の位置へ動かし直し、返す位置と矩形を揃える
- `scroll` と、表示範囲の下へはみ出す `clip` の組は `invalid_params`（描画先を伸ばすと位置が変わるため）

### 断るもの・受け入れるもの

| 場合 | 扱い |
| ---- | ---- |
| 画面より大きい要素 | 断る。分けて撮らない |
| 内側だけスクロールする枠の中の要素 | 枠は動かさない。ページを動かしても収まらなければ断る |
| `position: fixed` などで、動かしても画面の外にある要素 | 断る |
| ページの高さが小数で、末尾の要素が 1px 未満はみ出す | 断る。実 Servo の文章だけのページ 20 個のうち 4 個で起きた |
| 既定の browser context に複数のタブがある | 撮影と `Page.getLayoutMetrics` は、最後に開いたページのもの（ターゲットごとに撮り分けない今の制約と同じ）。受け入れる |
| 測る間に文書・画面の大きさ・位置が変わる | やり直さずに断る |
| 測定と撮影の間に、別の接続が同じ文書を動かすか、画面の大きさを変える | `clip` が新しい位置に収まらなければ断る。収まれば別の場所が写ることがある。受け入れる |

### PR の切り方と確認

決定記録と本節 → `AGENTS.md`・`anti-bot-review.md` へ写す（以降のコードより先にマージ）→ ホスト → core → cdp と接続試験 → Ubuntu の実走後に対応表。

| # | PR | 確かめること |
| - | -- | ------------ |
| S-1 | ホスト | 実 Servo で、動かした後に測った矩形の大きさと場所が、撮影画像の実寸と画素に一致する。1280x720 と 800x600 の両方 |
| S-2 | ホスト | `scrollTo` などを上書きする HTML・横スクロール・`fixed`・`sticky`・内側だけスクロールする枠でも、返す位置と矩形が実際の描画と合う |
| S-3 | core | 動かす前に測った矩形と、覚えた位置と違う位置で測った矩形を返さない。文書・画面の大きさが変わった後と、撮影を断る状態になった後は位置が 0 になる |
| S-4 | core | 旧ホストに `scroll` を送らない。決まりから外れる応答はプロトコル違反にする |
| S-5 | cdp | 実 Servo で、main world の評価とページのスクリプトから位置が読めない |
| S-6 | cdp | 実 Playwright で、画面の外の要素が Mac と画面の無い Ubuntu の両方で要素の大きさの PNG になる。撮れない形は断る |

## 実装の PR の切り方

| PR | 内容 | 触るところ | 順番 |
| -- | ---- | ---------- | ---- |
| A | 決定記録（#1851） | `docs/decisions/` | 最初 |
| B | P0 の例外を写す | `AGENTS.md`・`docs/design/anti-bot-review.md` | A の後 |
| C | 本書 | `docs/design/` | A と並行 |
| D | ホスト: `measure_frozen`・スキーマ・契約 fixture | `servo-host/`・`docs/design/render-host-protocol.schema.json` | C の後。E と並行 |
| E | 本体: `measure_frozen` の型・`frozen_layout` と守り | core・render | C の後。D と並行 |
| F | isolated world の矩形と見た目の API | core | E の後。G と並行 |
| G | `requestAnimationFrame` のコマ | cdp | B と E の後。F と並行 |
| H | `DOM.getBoxModel`・`DOM.scrollIntoViewIfNeeded`・接続試験・対応表 | cdp・`harness/playwright-connect/` | F・G の後 |

契約 fixture（`crates/fandhe-browser-render/tests/fixtures/protocol/frozen/`）は D が足す。E は上の JSON を単体試験に使い、D の fixture を待たない。

## 確認

固定の待ち時間で「起きない」を確かめる試験は書かない。

| # | PR | 確かめること |
| - | -- | ------------ |
| M-1 | D | 実 Servo で、測った矩形が同じ要素の撮影画像の実寸と一致する。1280x720 と 800x600 の両方。本体の側は `sec2_real_host_measured_rect_matches_screenshot` |
| M-2 | D | ページが `getBoundingClientRect` などを上書きする HTML でも値が変わらない。`load` のページは `invalid_state`、2 回目は `not_loaded` |
| M-3 | E | 撮影を断る文書のすべてで、ホストに何も送らない。検査で断ったら `measure_frozen` を送らない。旧ホストにも何も送らない |
| M-4 | E | 覚えた値を、世代・画面の大きさが変わった後と、伏せた世代・操作モードになった後に返さない |
| M-5 | E | 件数・添字・数値・文字列の決まりから外れる応答を断る |
| M-6 | F | main world の評価とページのスクリプトから、API が見えない |
| M-7 | H | 実 Playwright の `locator.screenshot()` が `viewport: null` と既定の画面サイズの両方で通り、画像が要素の大きさになる。画面より大きい要素は失敗する |
| M-8 | H | **画面の無い Ubuntu**（`xos-measure.yml` の `suite=playwright-screenshot` に要素の撮影を足す）で、Playwright から要素だけを撮れる。確かめるまで #1790 は閉じない |

## 試作で分かったこと

macOS・実 Servo ホスト（dev ビルド）・playwright-core 1.63.0。試作のコードは残していない。Linux では試していない。

- 既定の画面サイズと `viewport: null` の両方で撮れた。1 回 0.8〜1.3 秒
- 測る時間は、小さいページ 0.17〜0.27 秒、5,000 要素 0.7 秒、20,000 要素 2.2 秒
- 毎回測り直す形は重いページで遅い（5,000 要素で 4.5 秒、2 秒遅れる画像で 13.2 秒）。そのため測定値を覚えて使い回す
- 描かれない要素（`title`）は「Element is not attached to the DOM」になる。Playwright は「見えない」と正しく判定した後、ページ内の `setTimeout` で待ってからやり直すが、本体はタイマーを進めないため
