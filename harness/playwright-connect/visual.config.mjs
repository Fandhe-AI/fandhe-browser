// visual.spec.mjs を回す @playwright/test の設定（#2047）。visual.mjs が runner に渡す。
// 基準の画像と結果は visual.mjs が作る作業ディレクトリ（FANDHE_VISUAL_WORK）に書き、リポの中に残さない。
// 比較は toHaveScreenshot() の既定のまま（閾値 0.2・許す差 0 画素）。実ホストは最初の撮影でプロセスを起動するため期限を延ばす。

const work = process.env.FANDHE_VISUAL_WORK;
if (!work) throw new Error("FANDHE_VISUAL_WORK is not set");

export default {
  testDir: ".",
  testMatch: "visual.spec.mjs",
  snapshotPathTemplate: `${work}/snapshots/{arg}{ext}`,
  outputDir: `${work}/results`,
  workers: 1,
  retries: 0,
  reporter: "list",
  timeout: 180_000,
  expect: { timeout: 60_000 },
};
