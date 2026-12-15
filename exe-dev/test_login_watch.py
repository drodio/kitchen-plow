"""python3 exe-dev/test_login_watch.py: the login watcher asks for a sign-in only on a real logout, and reports each
step to the owner's setup page on Plow."""
import http.server
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.error
from contextlib import contextmanager
from pathlib import Path
from unittest import mock

spec = importlib.util.spec_from_file_location("login_watch", Path(__file__).with_name("login-watch.py"))
w = importlib.util.module_from_spec(spec)
spec.loader.exec_module(w)


class LoginWatch(unittest.TestCase):
    def setUp(self):
        self.td = tempfile.TemporaryDirectory()
        self.addCleanup(self.td.cleanup)
        w.CREDS = Path(self.td.name) / ".credentials.json"

    def status(self, out):
        return mock.patch.object(w.subprocess, "run", return_value=mock.Mock(stdout=out))

    def anthropic(self, code):
        return mock.patch.object(w.urllib.request, "urlopen",
                                 side_effect=urllib.error.HTTPError(w.PROFILE, code, "x", {}, None))

    def creds(self, expires_in_s):
        w.CREDS.write_text(json.dumps({"claudeAiOauth": {"accessToken": "a",
                                                         "expiresAt": (time.time() + expires_in_s) * 1000}}))

    def test_only_a_real_logout_is_a_problem(self):
        with self.status('{"loggedIn": false}'):
            self.assertEqual("Claude is logged out", w.problem(w.logged_in()))
        self.creds(3600)
        with self.status('{"loggedIn": true}'), self.anthropic(401):
            self.assertEqual("Anthropic refused Claude's login", w.problem(w.logged_in()))
        with self.status('{"loggedIn": true}'), self.anthropic(500):
            self.assertIsNone(w.problem(w.logged_in()))  # Anthropic down is not a logout
        self.creds(-60)
        with self.status('{"loggedIn": true}'), self.anthropic(401):
            self.assertIsNone(w.problem(w.logged_in()))  # an expired access token is refreshed on next use
        with self.status("not json"):
            self.assertIsNone(w.problem(w.logged_in()))  # cannot tell: no sign-in on a guess

    def test_plow_ssh_link_asks_plow_once_and_prints_only_its_status(self):
        for answer, printed in [(204, "204"), (429, "429"), ((502, b'{"detail": "send failed"}'), "502")]:
            with self.subTest(answer=answer):
                calls = self.plow(**{"POST /v1/agents/me/ssh/notify": [answer]})
                run = subprocess.run([Path(__file__).with_name("plow-ssh-link")], capture_output=True, text=True,
                                     timeout=30)
                self.assertEqual((run.returncode, run.stdout, run.stderr), (0, printed + "\n", ""))
                self.assertEqual([("POST", "/v1/agents/me/ssh/notify", None, "Bearer proxied")], calls)

    def plow(self, **answers):
        """A fake Plow at PLOW_API_BASE. `answers` maps "METHOD /path" to the statuses it gives in turn, None for a
        dropped connection, (status, raw body), or a function of the requests so far that the request waits on for
        its status (then 204);
        `fetches` lists the fetch answers: None (not pasted yet), a secret, 410, "cut" (a 200 cut off mid-body), or a
        function of the requests so far
        giving one of those, asked until it isn't None.
        Returns the requests it got, as (method, path, body, Authorization header)."""
        calls, codes = [], iter(f"c{n}" for n in range(1, 100))
        fetches = answers.pop("fetches", [])

        class Plow(http.server.BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def answer(self, status, body=None):
                status, data = status if isinstance(status, tuple) else (status, b"" if body is None else
                                                                          json.dumps(body).encode())
                self.send_response(status)
                if status == 429:
                    self.send_header("Retry-After", "600")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_any(self):
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"] or 0)) or b"null")
                calls.append((self.command, self.path, body, self.headers["Authorization"]))
                key = f"{self.command} {self.path}"
                if answers.get(key):
                    status = answers[key].pop(0)
                    status = status(calls) if callable(status) else status
                    return status and self.answer(status)
                if self.path == "/v1/connectors/secret/connect-code":
                    code = next(codes)
                    return self.answer(200, {"code": code, "url": f"https://plow/connect/secret/{code}"})
                if self.path.endswith("/fetch"):
                    got = fetches.pop(0) if fetches else None
                    if callable(got):
                        got, waiting = got(calls), got
                        if got is None:
                            fetches.insert(0, waiting)
                    if got == "cut":
                        self.send_response(200)
                        self.send_header("Content-Length", "100")
                        self.end_headers()
                        return self.wfile.write(b'{"secr')
                    return self.answer(410) if got == 410 else self.answer(202) if got is None else \
                        self.answer(200, {"secret": got})
                return self.answer(204)

            do_PUT = do_POST = do_any

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Plow)
        threading.Thread(target=server.serve_forever, args=(0.05,), daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        env = mock.patch.dict(os.environ, {"PLOW_API_BASE": f"http://127.0.0.1:{server.server_port}/"})
        env.start()
        self.addCleanup(env.stop)
        return calls

    @contextmanager
    def signing_in(self, screens, sleep=None):
        """Everything but Plow for relogin(): each `claude auth login` gives the next Claude link, and each typed
        code the next of `screens`. Yields (what was logged, what was typed into claude, the mock stop())."""
        urls = (f"https://claude.ai/oauth/{n}" for n in range(1, 100))
        screens, logged, typed = iter(screens), [], []
        with mock.patch.object(w, "start", side_effect=lambda: (123, 45, next(urls))), \
                mock.patch.object(w, "stop") as stop, mock.patch.object(w, "POLL", 0.5), \
                mock.patch.object(w.time, "sleep", side_effect=sleep), \
                mock.patch.object(w.os, "write", side_effect=lambda fd, b: typed.append(b)), \
                mock.patch.object(w, "read_until", side_effect=lambda *a: next(screens)), \
                mock.patch.object(w, "log", side_effect=logged.append):
            yield logged, typed, stop

    @staticmethod
    def setup(calls):
        """The setup reports Plow got, as (state, login_url, secret_code), and for each time it was asked to text the
        owner, how many reports came before."""
        puts = [(i, (b["claude"]["state"], b["claude"]["login_url"], b["claude"]["secret_code"]))
                for i, (m, _, b, _) in enumerate(calls) if m == "PUT"]
        return [p for _, p in puts], [sum(j < i for j, _ in puts) for i, c in enumerate(calls) if "/notify" in c[1]]

    def once_reported(self, state, status):
        """An answer that waits until the sign-in reports `state`, or 5 s, then gives `status`."""
        def answer(calls):
            end = time.monotonic() + 5
            while time.monotonic() < end and state not in [p[0] for p in self.setup(calls)[0]]:
                time.sleep(0.01)
            return status
        return answer

    @staticmethod
    def after_notices(n):
        """A fetch answer: the code, once Plow was asked `n` times to text the owner, or after 3 s."""
        end = time.monotonic() + 3
        return lambda calls: " a#b\n" if sum(c[1].endswith("/notify") for c in calls) >= n or \
            time.monotonic() > end else None

    def test_sign_in_reports_progress_while_notices_are_retried_or_stalled(self):
        fetch = ("POST", "/v1/connectors/secret/connect-code/c1/fetch", {}, "Bearer proxied")
        for notices, fetches, asked in (([204], [None, "cut", " a#b\n"], 1), ([502], [" a#b\n"], 1),
                                        ([502, 204], [self.after_notices(2)], 2),
                                        ([self.once_reported("connected", 204)], [" a#b\n"], 1)):
            with self.subTest(notices=notices), self.signing_in([b"Login successful"]) as (logged, typed, _):
                calls = self.plow(**{"POST /v1/agents/me/setup/notify": list(notices)}, fetches=list(fetches))
                started = time.monotonic()
                self.assertTrue(w.relogin())
                self.assertLess(time.monotonic() - started, 4)  # a notice still out never held up the code
                puts, notices = self.setup(calls)
                self.assertEqual([("signed_out", None, None), ("awaiting_code", "https://claude.ai/oauth/1", "c1"),
                                  ("checking", None, None), ("connected", None, None)], puts)
                self.assertEqual([True] * asked, [n >= 2 for n in notices])
                fetched = [c for c in calls if c[1].endswith("/fetch")]
                self.assertEqual([fetch] * len(fetched), fetched)
                if not callable(fetches[0]):
                    self.assertEqual(len(fetches), len(fetched))
                self.assertEqual([b"a#b", b"\r"], typed)
                self.assertFalse([line for line in logged if "a#b" in line or "c1" in line or "oauth" in line])

    def test_a_bad_code_reports_a_fresh_login_and_secret_link_and_a_notice_still_due_goes_on(self):
        for statuses, good in (([204], "good"), ([502, 204], self.after_notices(2))):
            with self.subTest(statuses=statuses), self.signing_in([b"Error: bad code", b"Login successful"]):
                calls = self.plow(**{"POST /v1/agents/me/setup/notify": list(statuses)}, fetches=["bad", good])
                self.assertTrue(w.relogin())
                puts, notices = self.setup(calls)
                self.assertEqual([("signed_out", None, None), ("awaiting_code", "https://claude.ai/oauth/1", "c1"),
                                  ("checking", None, None), ("awaiting_code", "https://claude.ai/oauth/2", "c2"),
                                  ("checking", None, None), ("connected", None, None)], puts)
                self.assertEqual([True] * len(statuses), [n >= 2 for n in notices])

    def test_a_gone_secret_link_is_replaced_for_the_same_claude_login(self):
        url = "https://claude.ai/oauth/1"
        first, fresh = ("awaiting_code", url, "c1"), ("awaiting_code", url, "c2")
        for case, answers, fetches, accepted in (
                ("expired while waiting", {}, [None, 410, "a#b"], 2),
                ("gone when reported", {"PUT /v1/agents/me/setup": [204, 410]}, ["a#b"], 3)):
            with self.subTest(case=case), self.signing_in([b"Login successful"]):
                calls = self.plow(**answers, fetches=fetches)
                self.assertTrue(w.relogin())
                puts, notices = self.setup(calls)
                self.assertEqual([("signed_out", None, None), first, fresh, ("checking", None, None),
                                  ("connected", None, None)], puts)
                self.assertEqual([True], [n >= accepted for n in notices])  # after the first report Plow took

    def test_a_report_plow_couldnt_take_is_sent_again(self):
        for case, failures in (("503", [503, 503]), ("dropped connection", [None])):
            with self.subTest(case=case), mock.patch.object(w.time, "sleep") as sleep, mock.patch.object(w, "log"):
                calls = self.plow(**{"PUT /v1/agents/me/setup": list(failures)})
                self.assertIsNone(w.report("connected"))
                self.assertEqual([("connected", None, None)] * (len(failures) + 1), self.setup(calls)[0])
                self.assertEqual([mock.call(w.POLL)] * len(failures), sleep.call_args_list)

    def test_any_other_refusal_stops_the_watcher_with_a_nonzero_exit_logging_only_the_status(self):
        claude = Path(self.td.name) / "claude"  # logged out
        claude.write_text('#!/bin/sh\necho \'{"loggedIn": false}\'\n'), claude.chmod(0o755)
        for status in (401, 403, 404, 410, 422, 500):
            with self.subTest(status=status):
                self.plow(**{"PUT /v1/agents/me/setup": [status]})
                env = {**os.environ, "PATH": f"{self.td.name}:{os.environ['PATH']}", "HOME": self.td.name}
                ran = subprocess.run([sys.executable, str(Path(__file__).with_name("login-watch.py"))], env=env,
                                     capture_output=True, text=True, timeout=30)
                self.assertEqual(1, ran.returncode)
                self.assertIn(f"stopped: Plow refused PUT /v1/agents/me/setup (signed_out): HTTP {status}", ran.stderr)

    def test_five_bad_codes_report_failed_and_the_next_check_starts_over_signed_out(self):
        calls = self.plow(fetches=[f"bad{n}" for n in range(w.ATTEMPTS * 2)])
        # A pause after each typed code, and main's after the first sign-in; its pause after the second ends the test.
        sleep = [None] * (2 * w.ATTEMPTS + 1) + [KeyboardInterrupt]
        with self.signing_in([b"Error: bad code"] * w.ATTEMPTS * 2, sleep), \
                mock.patch.object(w, "logged_in", return_value=False), self.assertRaises(KeyboardInterrupt):
            w.main()
        states = [r[0] for r in self.setup(calls)[0]]
        one = ["signed_out"] + ["awaiting_code", "checking"] * w.ATTEMPTS + ["failed"]
        self.assertEqual(one + one, states)

    def test_the_first_confirmed_login_is_reported_connected_once(self):
        for said, reported in (([True, True], 1), ([None, True, True], 1), ([None, None], 0)):
            with self.subTest(said=said), mock.patch.object(w, "logged_in", side_effect=said), \
                    mock.patch.object(w, "refused", return_value=False), \
                    mock.patch.object(w.time, "sleep", side_effect=[None] * (len(said) - 1) + [KeyboardInterrupt]):
                calls = self.plow()
                self.assertRaises(KeyboardInterrupt, w.main)
                self.assertEqual([("connected", None, None)] * reported, self.setup(calls)[0])

    def test_the_notice_is_asked_once_and_again_only_on_502_or_no_answer(self):
        refused = w.PlowRefused
        for status, sent in ((204, True), (429, True), (502, False), (None, False), (404, refused), (409, refused),
                             (503, refused), ((200, b"<html>"), refused)):
            with self.subTest(status=status), mock.patch.object(w, "log"):
                calls = self.plow(**{"POST /v1/agents/me/setup/notify": [status]})
                self.assertRaises(refused, w.notify) if sent is refused else self.assertEqual(sent, w.notify())
                self.assertEqual([("POST", "/v1/agents/me/setup/notify", None, "Bearer proxied")], calls)

    def test_a_refused_notice_stops_the_sign_in_even_while_a_report_waits_out_a_503(self):
        for notice, reports, fetches in ((409, [], []),
                                         (self.once_reported("checking", 503), [204, 204] + [503] * 100, ["a#b"])):
            with self.subTest(notice=notice), self.signing_in([b"Login successful"]) as (_, _, stop):
                calls = self.plow(**{"POST /v1/agents/me/setup/notify": [notice], "PUT /v1/agents/me/setup": reports},
                                  fetches=fetches)
                self.assertRaises(w.PlowRefused, w.relogin)
                stop.assert_called_once_with(123, 45)  # the sign-in's claude ends however it stops
                self.assertNotIn(("connected", None, None), self.setup(calls)[0])

    def test_the_link_comes_whole_from_the_terminal_hyperlink(self):
        url = "https://claude.com/cai/oauth/authorize?code=true&client_id=x&state=abc"
        out = (b"Browser didn't open? Use the url below:\r\n\x1b]8;;" + url.encode() + b"\x07" + url[:40].encode()
               + b"\r\n" + url[40:].encode() + b"\x1b]8;;\x07\r\nPaste code here if prompted >")
        self.assertEqual(url, w.link_of(out))

if __name__ == "__main__":
    unittest.main()
