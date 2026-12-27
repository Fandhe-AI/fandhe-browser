"""MCP の撮影ツールと `POST /ai/screenshot` で実際に撮り、10 マスの結果を記録する（#2048・AISNAP-19・RENDER-9・TASK-134）。

- `fandhe-browser launch` を 127.0.0.1 で起動し、両方の口で表示範囲・ページ全体を撮る。
  範囲・要素・画面サイズの指定を渡したときに断られるか（撮ってしまうか）もそのまま記録する
- ページ全体は 2 つ目の URL で撮り、断られたら 1 つ目で撮り直す（MCP の応答の大きさの上限。`fandhe-browser-mcp` の screenshot.rs）
- 計測だけで合否は決めない。撮れないマスは理由を残して続け、起動・MCP の初期化の失敗だけ終了コード 1

使い方: python3 -I shots.py <fandhe-browser> <fandhe-browser-mcp> <表示範囲の URL> <ページ全体の URL> <出力先>
出力: <出力先> に result.json・撮れた PNG・launch.log。標準出力に Step Summary 用の Markdown の表
"""

import base64
import json
import os
import queue
import struct
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path

# 撮る側（Servo ホスト）の待ちを含めた 1 回の呼び出しの期限（秒）
TIMEOUT = 120
PORT = 9399
# 読み取りの上限。HTTP の本文はページ全体の PNG の base64 が収まる大きさ、MCP の 1 行は MCP 側の上限
# （`crates/fandhe-browser-mcp/src/limit.rs` の 4 MiB）に包みの分を足した大きさ。超えたら解析せずに失敗として記録する
MAX_HTTP_BYTES = 64 * 1024 * 1024
MAX_MCP_LINE_CHARS = 8 * 1024 * 1024
# MCP の応答のキューの件数の上限。満ちたら読み手が待つ（溜め込まない）
MAX_MCP_QUEUE = 16
ADDR = f"127.0.0.1:{PORT}"
# 断られるかを確かめる指定（AI の口と MCP で同じものを渡す）
REFUSE_CASES = (
    ("clip", {"clip": {"x": 0, "y": 0, "width": 320, "height": 200}}),
    ("elem", {"selector": "p"}),
    ("size", {"width": 1024, "height": 768}),
)


def png_size(png: bytes) -> str:
    if png[:8] != b"\x89PNG\r\n\x1a\n" or len(png) < 24:
        raise ValueError("not a png")
    w, h = struct.unpack(">II", png[16:24])
    return f"{w}x{h}"


def save(out: Path, name: str, b64: str) -> str:
    png = base64.b64decode(b64)
    (out / name).write_bytes(png)
    return png_size(png)


def one_line(e: Exception) -> str:
    s = str(e).splitlines()[0][:200] if str(e) else ""
    return s or type(e).__name__


def read_capped(r) -> bytes:
    data = r.read(MAX_HTTP_BYTES + 1)
    if len(data) > MAX_HTTP_BYTES:
        raise RuntimeError(f"response exceeds {MAX_HTTP_BYTES} bytes")
    return data


def post(path: str, body: dict):
    req = urllib.request.Request(
        f"http://{ADDR}{path}",
        data=json.dumps(body).encode(),
        method="POST",
        headers={"content-type": "application/json"},
    )
    try:
        with urllib.request.urlopen(req, timeout=TIMEOUT) as r:
            return r.status, json.loads(read_capped(r))
    except urllib.error.HTTPError as e:
        try:
            return e.code, json.loads(read_capped(e) or b"{}")
        except ValueError:
            return e.code, {}


class Mcp:
    """`fandhe-browser-mcp` の stdio（1 行 1 メッセージの JSON-RPC）を呼ぶ。"""

    def __init__(self, exe: str):
        env = dict(os.environ, FANDHE_BROWSER_HOST_ADDR=ADDR)
        self.p = subprocess.Popen(
            [exe], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=env, text=True
        )
        self.q: "queue.Queue[dict]" = queue.Queue(maxsize=MAX_MCP_QUEUE)
        self.seq = 0
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self):
        try:
            while line := self.p.stdout.readline(MAX_MCP_LINE_CHARS + 1):
                if len(line) > MAX_MCP_LINE_CHARS:
                    # 行の残りは読まずに止める
                    return
                try:
                    m = json.loads(line)
                except ValueError:
                    continue
                # dict 以外は JSON-RPC の応答ではない。`null` は番兵と区別できず、ほかは rpc の m.get で落ちるので捨てる
                if isinstance(m, dict):
                    self.q.put(m)
        finally:
            # 番兵。子の終了・読み取りの打ち切りを待っている rpc へ知らせ、期限まで待たせない
            self.q.put(None)

    def send(self, msg: dict):
        self.p.stdin.write(json.dumps(msg) + "\n")
        self.p.stdin.flush()

    def rpc(self, method: str, params: dict) -> dict:
        self.seq += 1
        self.send({"jsonrpc": "2.0", "id": self.seq, "method": method, "params": params})
        while True:
            m = self.q.get(timeout=TIMEOUT)
            if m is None:
                self.q.put(None)  # 後の rpc もすぐ失敗させる
                raise RuntimeError("mcp stdout closed")
            if m.get("id") == self.seq:
                if "error" in m:
                    raise RuntimeError(f"rpc error {m['error'].get('code')} {m['error'].get('message', '')}")
                return m["result"]

    def call(self, name: str, args: dict) -> dict:
        """ツールを呼ぶ。`isError` の結果は例外にする（文言は先頭 200 字）。"""
        r = self.rpc("tools/call", {"name": name, "arguments": args})
        if r.get("isError"):
            raise RuntimeError(" ".join(c.get("text", "") for c in r.get("content", []))[:200])
        return r


def main() -> int:
    exe, mcp_exe, url_page, url_full, out_arg = sys.argv[1:6]
    out = Path(out_arg)
    out.mkdir(parents=True, exist_ok=True)
    result: dict = {}

    def step(key, fn):
        try:
            result[key] = {"ok": True, "detail": fn()}
        except Exception as e:  # noqa: BLE001 撮れなかったマスは理由を残して続ける
            result[key] = {"ok": False, "detail": one_line(e)}

    def full(key, fn):
        step(key, lambda: fn(url_full))
        result[key]["url"] = url_full
        if not result[key]["ok"]:
            result[key + "_first"] = dict(result[key])
            step(key, lambda: fn(url_page))
            result[key]["url"] = url_page

    log = open(out / "launch.log", "wb")
    profile = out.parent / "agent-screenshot-profile"
    launch = subprocess.Popen(
        [exe, "launch", "--port", str(PORT), "--profile-dir", str(profile)], stdout=log, stderr=subprocess.STDOUT
    )
    mcp = None
    try:
        for _ in range(60):
            try:
                urllib.request.urlopen(f"http://{ADDR}/json/version", timeout=2).close()
                break
            except OSError:
                if launch.poll() is not None:
                    print(f"error: launch exited with {launch.returncode}", file=sys.stderr)
                    return 1
                time.sleep(1)
        else:
            print("error: launch did not answer /json/version within 60s", file=sys.stderr)
            return 1

        # ---- AI 向けの撮影の口（POST /ai/navigate → POST /ai/screenshot）
        def ai_shot(url: str, body: dict, name: str) -> str:
            st, nav = post("/ai/navigate", {"url": url})
            if st != 200:
                raise RuntimeError(f"navigate {st} {nav.get('code', '')}")
            st, r = post("/ai/screenshot", body)
            if st != 200:
                raise RuntimeError(f"{st} {r.get('code', '')}")
            return save(out, name, r["data"])

        step("ai_view", lambda: ai_shot(url_page, {}, "ai-viewport.png"))
        full("ai_full", lambda u: ai_shot(u, {"full_page": True}, "ai-full-page.png"))
        def ai_probe(body: dict, name: str) -> str:
            # MCP 側（mcp_shot）と同じく表示範囲の URL を開いてから撮る
            st, nav = post("/ai/navigate", {"url": url_page})
            if st != 200:
                raise RuntimeError(f"navigate {st} {nav.get('code', '')}")
            st, r = post("/ai/screenshot", body)
            # 200 は「指定が効いたか確かめていない撮影」。画像は残す
            if st == 200 and "data" in r:
                return f"200 {save(out, name, r['data'])}"
            raise RuntimeError(f"{st} {r.get('code', '')}".strip())

        for col, body in REFUSE_CASES:
            step(f"ai_{col}", lambda b=body, c=col: ai_probe(b, f"ai-{c}.png"))
            result[f"ai_{col}"]["probe"] = True

        # ---- MCP の撮影ツール（initialize → navigate → screenshot）
        mcp = Mcp(mcp_exe)
        mcp.rpc(
            "initialize",
            {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "xos-measure", "version": "0"}},
        )
        mcp.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
        tools = mcp.rpc("tools/list", {})["tools"]
        result["mcp_tools"] = {"ok": True, "detail": ",".join(t["name"] for t in tools)}
        shot = next((t for t in tools if t["name"] == "screenshot"), None)
        props = (shot or {}).get("inputSchema", {}).get("properties", {})
        result["mcp_screenshot_args"] = {"ok": shot is not None, "detail": ",".join(props)}

        def mcp_shot(url: str, args: dict, name: str) -> str:
            mcp.call("navigate", {"url": url})
            r = mcp.call("screenshot", args)
            img = next(c for c in r["content"] if c.get("type") == "image")
            return save(out, name, img["data"])

        step("mcp_view", lambda: mcp_shot(url_page, {"full_page": False}, "mcp-viewport.png"))
        full("mcp_full", lambda u: mcp_shot(u, {"full_page": True}, "mcp-full-page.png"))
        for col, args in REFUSE_CASES:
            # 断られた理由はそのまま記録する（指定のせいかは detail で見る）
            step(f"mcp_{col}", lambda a=args, c=col: f"image {mcp_shot(url_page, a, f'mcp-{c}.png')}")
            result[f"mcp_{col}"]["probe"] = True
    except Exception as e:  # noqa: BLE001 MCP の初期化などの失敗
        result["error"] = {"ok": False, "detail": one_line(e)}
    finally:
        if mcp is not None:
            mcp.p.kill()
        launch.terminate()
        try:
            launch.wait(timeout=10)
        except subprocess.TimeoutExpired:
            launch.kill()
        log.close()

    (out / "result.json").write_text(json.dumps(result, indent=2, ensure_ascii=False) + "\n")
    print()  # Step Summary の直前の箇条書きと表を分ける
    print("| 口 | 表示範囲 | ページ全体 | 範囲 | 要素 | 画面サイズ |")
    print("| -- | -------- | ---------- | ---- | ---- | ---------- |")
    for row, label in (("mcp", "MCP の screenshot"), ("ai", "POST /ai/screenshot")):
        cells = []
        for col in ("view", "full", "clip", "elem", "size"):
            r = result.get(f"{row}_{col}")
            if r is None:
                cells.append("not run")
            elif "probe" in r:
                cells.append(f"{'captured' if r['ok'] else 'not captured'} ({r['detail']})")
            else:
                url = f" {r['url']}" if "url" in r else ""
                cells.append(f"{'ok' if r['ok'] else 'failed'} ({r['detail']}{url})")
        print(f"| {label} | " + " | ".join(cells) + " |")
    if "error" in result:
        print(f"\nerror: {result['error']['detail']}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
