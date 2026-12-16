// npm install 後の導入結果検証 CLI（TASK-43.1・#246、ビヘイビア CDP-2）。run.sh から呼ばれる。
// package.json・lockfile を置かない設計のため、一時 dir の node_modules/.package-lock.json を読み、
// 指定したパッケージだけが期待する版・integrity で入ったことを確認する。違反は exit 1（fail-closed）。
// 推移依存も含めて全部を並べる（@playwright/test なら playwright・playwright-core も。harness/playwright-connect/visual.sh）。
//
// 使い方: node verify-install.mjs <module-dir> <name> <version> <integrity> [<name> <version> <integrity> ...]

import { readFileSync } from "node:fs";
import path from "node:path";
import { verifyInstalledPackages } from "./lib.mjs";

const [dir, ...rest] = process.argv.slice(2);
if (!dir || rest.length === 0 || rest.length % 3 !== 0 || rest.some((v) => !v)) {
  console.error("usage: verify-install.mjs <module-dir> <name> <version> <integrity> [<name> <version> <integrity> ...]");
  process.exit(2);
}
const expected = [];
for (let i = 0; i < rest.length; i += 3) {
  expected.push({ name: rest[i], version: rest[i + 1], integrity: rest[i + 2] });
}
try {
  const lock = JSON.parse(readFileSync(path.join(dir, "node_modules", ".package-lock.json"), "utf8"));
  verifyInstalledPackages(lock, expected);
} catch (e) {
  console.error(`error: install verification failed: ${e.message}`);
  process.exit(1);
}
