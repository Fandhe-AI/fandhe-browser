"""本文付きの要求の経路（`--body-routes`・Issue #1421）の自己テスト。OS に依らず回る。

偽ホストで「落ちる・落ちない」を作り、`run_body_session` の記録、受け口、フラグのゲートと出力を確かめる。
実ホストの panic の有無の証跡にはならない（`REPAIR-3`）。
"""

from __future__ import annotations

import argparse
import http.server
import json
import sys
import tempfile
import threading
import unittest
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import in_sandbox  # noqa: E402
import measure  # noqa: E402
import page_templates as fixtures  # noqa: E402
from test_appcontainer import PORTS, FakeSession, _can_bind_alias, _inner, _main, _Rec  # noqa: E402
from test_in_sandbox import make_fake_host  # noqa: E402


class RunBodySessionTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="egress-body-")))
        self.enterContext(mock.patch.object(in_sandbox, "SETTLE_S", 0.05))

    def _host(self, exit_on: list[str]) -> str:
        host = make_fake_host(self.tmp, [])
        (self.tmp / "fake_host.config.json").write_text(json.dumps({"exit_on": exit_on}), encoding="utf-8")
        return str(host)

    def test_host_dying_on_the_body_page_is_recorded(self) -> None:
        host = self._host(["/body_fetch_post"])
        self.enterContext(mock.patch.object(in_sandbox, "SETTLE_S", 30.0))  # 落ちた時点で wait が返る
        rec = in_sandbox.run_body_session(host, {}, "http://127.0.0.1:1", "body_fetch_post")
        self.assertEqual((rec["before"]["ok"], rec["load"]["ok"], rec["alive_after_load"], rec["host_exit_rc"]),
                         (True, False, False, 3))
        self.assertNotIn("after", rec)

    def test_surviving_host_loads_after_and_exits_cleanly(self) -> None:
        host = self._host(["/body_fetch_post"])
        rec = in_sandbox.run_body_session(host, {}, "http://127.0.0.1:1", "body_form_post")
        self.assertEqual([rec[k]["ok"] for k in ("before", "load", "after")], [True, True, True])
        self.assertEqual(rec["alive_after_load"], True)
        self.assertEqual(rec["host_exit_rc"], 0)
        self.assertNotIn("error", rec)


class BodySinkTest(unittest.TestCase):
    def setUp(self) -> None:
        in_sandbox._PageHandler.body_posts = 0
        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), in_sandbox._PageHandler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)
        self.base = f"http://127.0.0.1:{self.server.server_address[1]}"

    def _post(self, path: str) -> int:
        req = urllib.request.Request(self.base + path, data=b"a=x", method="POST")
        try:
            with urllib.request.urlopen(req, timeout=5) as res:
                return res.status
        except urllib.error.HTTPError as exc:
            return exc.code

    def test_sink_counts_posts_and_other_paths_are_405(self) -> None:
        self.assertEqual(self._post(fixtures.BODY_SINK_PATH), 204)
        self.assertEqual(self._post("/ok"), 405)
        self.assertEqual(in_sandbox._PageHandler.body_posts, 1)


class BodyRoutesGateTest(unittest.TestCase):
    def _args(self) -> argparse.Namespace:
        ports = {k: 20000 + i for i, k in enumerate(("redirect", "img", "fetch", "ws", "internal", "udp_direct"))}
        return argparse.Namespace(mode="baseline", host=sys.executable, ports=json.dumps(ports), out=Path("o.json"),
                                  page_port=0, body_routes=True)

    def test_flag_is_windows_only(self) -> None:
        with mock.patch.object(in_sandbox.sys, "platform", "linux"), self.assertRaisesRegex(ValueError, "Windows"):
            in_sandbox.validate_args(self._args())
        with mock.patch.object(in_sandbox.sys, "platform", "win32"):
            in_sandbox.validate_args(self._args())

    def test_build_argv_adds_the_flag_only_when_requested(self) -> None:
        kw: dict[str, Any] = dict(host=Path("C:/h.exe"), ports={"img": 2001}, out_dir=Path("C:/o"),
                                  hosts_file=Path("hosts"), image=None, page_port=4000, platform_name="win32")
        self.assertNotIn("--body-routes", measure.build_argv("baseline", **kw))
        self.assertIn("--body-routes", measure.build_argv("baseline", body_routes_on=True, **kw))


@unittest.skipUnless(_can_bind_alias(), "127.0.0.2 is not bindable on this host")
class AppContainerBodyRoutesTest(unittest.TestCase):
    def test_flag_is_passed_and_timeout_extended(self) -> None:
        s = FakeSession(main=_main(_inner()))
        with mock.patch.object(s, "run", wraps=s.run) as run, tempfile.TemporaryDirectory() as td:
            measure.run_appcontainer_mode(host=Path("C:/h.exe"), ports=PORTS, recs={k: _Rec() for k in PORTS},
                                          out_dir=Path(td), page_port=4000, launcher=lambda **_: s,
                                          testnet_observe_on=True, body_routes_on=True)
        args, kw = run.call_args_list[-1].args, run.call_args_list[-1].kwargs
        self.assertIn("--body-routes", args[1])
        self.assertEqual(kw["timeout_s"], measure.appcontainer.DEFAULT_TIMEOUT_S + measure.TESTNET_EXTRA_S
                         + measure.BODY_ROUTES_EXTRA_S)


class BodyRoutesSummaryTest(unittest.TestCase):
    def test_block_renders_the_exit_code_and_posts(self) -> None:
        crashed = {"before": {"ok": True}, "load": {"ok": False, "kind": "host_error"}, "alive_after_load": False,
                   "host_exit_rc": 0xC0000409, "host_stderr_tail": "panicked at ```x```"}
        fine = {"before": {"ok": True}, "load": {"ok": True}, "alive_after_load": True, "after": {"ok": True},
                "host_exit_rc": 0}
        modes = {"baseline": {"inner": {"body_loads": {"body_fetch_post": fine}, "body_posts": 2}},
                 "appcontainer": {"inner": {"body_loads": {"body_fetch_post": crashed}, "body_posts": 0}}}
        text = "\n".join(measure.body_routes_block(modes))
        self.assertIn("| baseline | body_fetch_post | ok | ok | True | ok | 0 |", text)
        self.assertIn("| appcontainer | body_fetch_post | ok | host_error | False | - | "
                      f"{measure.fmt_rc(0xC0000409)} |", text)
        self.assertIn("- baseline: POST requests received at the sink: 2", text)
        self.assertNotIn("```x```", text)

    def test_block_is_empty_without_body_loads(self) -> None:
        self.assertEqual(measure.body_routes_block({"baseline": {"inner": {}}, "x": {}}), [])


if __name__ == "__main__":
    unittest.main()
