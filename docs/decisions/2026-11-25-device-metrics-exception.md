<!-- 決定記録。AGENTS.md（ai-review が base の版を読む）と docs/design/anti-bot-review.md「CDP-6 の継続監視」へは、本記録のマージ後に別の PR で写す。写すまでは AGENTS.md の現行の基準（`Emulation.setDeviceMetricsOverride` の受理は P0）が正 -->

# 既定のビューポートの画面サイズの CDP を、送られる 2 つの引数に限って受け付ける

- **判断日**: 2026-11-25（開発者 yu-doly の判断）
- **対象**: AGENTS.md「CDP の stealth 系メソッド登録」のうち、`Emulation.setDeviceMetricsOverride` と `Emulation.setTouchEmulationEnabled` の扱い
- **関連**: #1623・#1689・#1691・TASK-133・MS-12・`RENDER-8`・`SEC-2`・`CDP-2`・`CDP-3`
- **実測**: [viewport-default-trace.md](../design/viewport-default-trace.md)（2026-11-25・Playwright 1.63.0・Puppeteer 25.12.0）

## 決定

ステルスの規約に、次の範囲に限る例外を作る。

- `Emulation.setDeviceMetricsOverride` は、次の 2 つの引数と完全に一致する場合だけ受理する
  - Playwright（既定のビューポート 1280x720）: `{mobile: false, width: 1280, height: 720, screenWidth: 1280, screenHeight: 720, deviceScaleFactor: 1, screenOrientation: {angle: 0, type: "landscapePrimary"}}`
  - Puppeteer（既定のビューポート 800x600）: `{mobile: false, width: 800, height: 600, deviceScaleFactor: 1, screenOrientation: {angle: 0, type: "portraitPrimary"}}`
- 効かせてよいのは `width`・`height` だけで、Servo ホストの描画と撮影の大きさにする。他の項目は受理して無視し、値は保持しない
- これ以外の引数（他の寸法・項目の欠けや追加・他の値）は `-32602`。Servo ホストが未設定なら `-32601`
- `Emulation.setTouchEmulationEnabled` は `{enabled: false}` に限り受理して何もしない（値を保持しない）。`enabled: true` は `-32602`
- 撮影画像の実寸が描画の大きさになるのは認める。受理した値を API の応答のフィールドへ写すこと、UA・ヘッダ・`navigator`・本体の JS へ反映することはしない。
  ページから見える画面の値（`innerWidth`・`screen.*`）は実描画の値と一致させ、別の値を報告する経路を作らない。端末名のプリセットは設けない
- 例外を使う実装は、2 つの引数それぞれで描画・撮影の実寸とページから見える画面の値が一致すること、
  2 つの引数以外と `enabled: true` が拒否されることを回帰テストで固定する。テストの無い実装はこの例外に当たらない

## 変えないもの

- `Emulation.setUserAgentOverride`・`setLocaleOverride`・`setTimezoneOverride` と `Network.setUserAgentOverride` は `-32601` のまま
- 任意の寸法の指定（`RENDER-8` が目指す、上下限の内側の幅・高さ）はこの例外に含まない。ページから見える画面の寸法が変わるため、入れるときは `SEC-2` への影響の評価と合わせて別に決める
- `RENDER-8` の本文が受理するとする倍率 `0`・画面サイズ `0`・他の `screenOrientation` も含めない。どちらのクライアントも既定のビューポートでは送らない
- `setTouchEmulationEnabled` の `{enabled: false}` は何もしない受理のため、見た目・指紋を変えないという他の約束は変わらない

## 理由

- 実際のクライアント（Playwright・Puppeteer）が既定のビューポートの `newPage` で送り、受け付けないと `newPage` が失敗する（`-32601`）。
  TASK-133 の受け入れ条件は、`CDP-2`・`CDP-3` の適合条件から `viewport: null`・`defaultViewport: null` を外して接続試験が通ること
- Puppeteer は `setDeviceMetricsOverride` と `setTouchEmulationEnabled` を `Promise.all` で並べて送るため、片方だけ受理しても `newPage` は失敗する。そのため対象が 2 メソッドになる
- 必要なのは送られる値だけで、任意の寸法はこの理由の範囲を超える

## 当時の代替案

- **`RENDER-8` の範囲（1 以上 16,384 以下の任意の寸法）で例外にする**: ページから見える画面の寸法を CDP クライアントが切り替えられるようになり、`SEC-2` への影響の評価が別に要るため採らない
- **`viewport: null`・`defaultViewport: null` の前提のまま受け付けない**: 既定のビューポートの Playwright・Puppeteer が動かないため採らない
- **AGENTS.md の基準を同じ PR で変える**: ai-review は base の AGENTS.md で読み、例外の追加そのものを P0 として止めた（#1691）。本記録を先に入れ、AGENTS.md へは別の PR で写す
