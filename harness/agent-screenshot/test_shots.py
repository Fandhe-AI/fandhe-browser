"""shots.py の結合テスト（AISNAP-19・RENDER-9・TASK-134）。偽の HTTP の口（127.0.0.1 の空きポート）と、途中で終わる MCP の代わりで main() を通す。"""

import base64
import contextlib
import io
import json
import shutil
import struct
import subprocess
import sys
import tempfile
import threading
import unittest
from unittest import mock
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import shots  # noqa: E402

PNG = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR" + struct.pack(">II", 8, 6)
URL_PAGE = "http://example.test/page"
URL_FULL = "http://example.test/full"
# 偽の子プロセス（3 OS で動くよう sys.executable で起動する）。MCP の代わりは initialize を 1 行読んで応答せずに終わる
FAKES = {
    "launch": "import time; time.sleep(60)",
    "mcp": "import sys; sys.stdin.readline()",
    # dict でない JSON の行を先に出してから、1 つ目の rpc（id 1）に応答する
    "mcp-noisy": "import sys; sys.stdin.readline(); "
    "print('null', '[]', '1', '{\"jsonrpc\": \"2.0\", \"id\": 1, \"result\": {\"ok\": true}}', sep='\\n')",
}
REAL_POPEN = subprocess.Popen


def fake_popen(cmd, **kw):
    return REAL_POPEN([sys.executable, "-c", FAKES[cmd[0]]], **kw)


class Fake(BaseHTTPRequestHandler):
    calls: list = []

    def log_message(self, *a):
        pass

    def _send(self, body: dict):
        data = json.dumps(body).encode()
        self.send_response(200)
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        self._send({})

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        Fake.calls.append((self.path, body))
        self._send({"data": base64.b64encode(PNG).decode()} if self.path == "/ai/screenshot" else {})


class McpTest(unittest.TestCase):
    def test_rpc_skips_non_dict_lines(self):
        """AISNAP-19・RENDER-9・TASK-134: dict でない行（`null` など）を終わりの番兵や応答と取り違えない。"""
        with mock.patch.object(shots, "TIMEOUT", 5), mock.patch.object(shots.subprocess, "Popen", fake_popen):
            mcp = shots.Mcp("mcp-noisy")
            # 後片付けは逆順に走る（kill → wait → パイプを閉じる）
            self.addCleanup(mcp.p.stdout.close)
            self.addCleanup(mcp.p.stdin.close)
            self.addCleanup(mcp.p.wait)
            self.addCleanup(mcp.p.kill)
            self.assertEqual(mcp.rpc("initialize", {}), {"ok": True})


class MainTest(unittest.TestCase):
    def test_probes_navigate_first_and_mcp_exit_fails_fast(self):
        """AISNAP-19・RENDER-9・TASK-134: AI の口の拒否の確認は表示範囲の URL で撮り、MCP の終了で rpc がすぐ失敗する。"""
        Fake.calls = []
        srv = ThreadingHTTPServer(("127.0.0.1", 0), Fake)
        port = srv.server_address[1]
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        self.addCleanup(srv.server_close)
        self.addCleanup(srv.shutdown)
        tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, tmp)
        argv = ["shots.py", "launch", "mcp", URL_PAGE, URL_FULL, str(tmp / "out")]
        # 番兵が無いと rpc は期限切れまで待つ。期限を縮めて、その場合も早く落とす
        with mock.patch.object(shots, "PORT", port), mock.patch.object(shots, "ADDR", f"127.0.0.1:{port}"), \
                mock.patch.object(shots, "TIMEOUT", 5), mock.patch.object(sys, "argv", argv), \
                mock.patch.object(shots.subprocess, "Popen", fake_popen):
            with contextlib.redirect_stdout(io.StringIO()):
                rc = shots.main()

        result = json.loads((tmp / "out" / "result.json").read_text())
        self.assertEqual(rc, 1)
        self.assertEqual(result["error"]["detail"], "mcp stdout closed")
        # 拒否の確認（範囲・要素・画面サイズ）はどれも直前に表示範囲の URL を開いている
        probes = [b for _, b in shots.REFUSE_CASES]
        for i, (path, body) in enumerate(Fake.calls):
            if path == "/ai/screenshot" and body in probes:
                self.assertEqual(Fake.calls[i - 1], ("/ai/navigate", {"url": URL_PAGE}), body)
                probes.remove(body)
        self.assertEqual(probes, [])


if __name__ == "__main__":
    unittest.main()
