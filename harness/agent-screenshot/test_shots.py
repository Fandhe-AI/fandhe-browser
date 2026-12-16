"""shots.py の結合テスト。偽の HTTP の口（127.0.0.1:9399）と、途中で終わる MCP の代わりで main() を通す。"""

import base64
import contextlib
import io
import json
import shutil
import struct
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


class MainTest(unittest.TestCase):
    def test_probes_navigate_first_and_mcp_exit_fails_fast(self):
        Fake.calls = []
        srv = ThreadingHTTPServer(("127.0.0.1", shots.PORT), Fake)
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        self.addCleanup(srv.server_close)
        self.addCleanup(srv.shutdown)
        tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, tmp)
        launch = tmp / "launch.sh"
        launch.write_text("#!/bin/sh\nexec sleep 60\n")
        launch.chmod(0o755)
        # MCP の代わり: initialize を 1 行読んで応答せずに終わる（途中で落ちた MCP）
        mcp_exe = tmp / "mcp.sh"
        mcp_exe.write_text("#!/bin/sh\nread line\n")
        mcp_exe.chmod(0o755)
        argv = ["shots.py", str(launch), str(mcp_exe), URL_PAGE, URL_FULL, str(tmp / "out")]
        # 番兵が無いと rpc は期限切れまで待つ。期限を縮めて、その場合も早く落とす
        with mock.patch.object(shots, "TIMEOUT", 5), mock.patch.object(sys, "argv", argv):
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
