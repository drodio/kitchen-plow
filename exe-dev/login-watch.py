"""Keeps Claude Code logged in on a Kitchen box through the owner's Plow setup page: see README.md.
The owner pastes the login code on that page, never in a text; it is typed into `claude` only, never logged."""
import fcntl
import http.client
import json
import os
import pty
import re
import select
import struct
import subprocess
import sys
import termios
import threading
import time
import urllib.error
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

CREDS = Path.home() / ".claude" / ".credentials.json"
PROFILE = "https://api.anthropic.com/api/oauth/profile"
EVERY = 15
ATTEMPTS = 5
CODE_WAIT = 24 * 3600
POLL = 5
GONE = object()  # a secret link that expired or was spent
ANSI = re.compile(rb"\x1b\][^\x07]*\x07|\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b[()][0-9A-Za-z]")
OSC_LINK = re.compile(rb"\x1b\]8;[^;]*;(https://[^\x07\x1b]+)(?:\x07|\x1b\\)")


def log(msg):
    print(time.strftime("%H:%M:%S"), "login-watch:", msg, file=sys.stderr, flush=True)


class PlowRefused(Exception):
    """Plow refused a setup report or notice in a way trying again can't fix: the watcher stops, loudly."""


def call(path, method, body):
    """Plow's open answer to a JSON `body`, or none; the VM's proxy at PLOW_API_BASE adds the agent's credential.
    A 4xx or 5xx raises urllib.error.HTTPError, an OSError."""
    return urllib.request.urlopen(urllib.request.Request(
        os.environ["PLOW_API_BASE"].rstrip("/") + path, method=method,
        data=None if body is None else json.dumps(body).encode(),
        headers={"Authorization": "Bearer proxied", "Accept": "application/json", "Content-Type": "application/json"}),
        timeout=30)


def api(path, method, body):
    """(status, JSON answer or None) from Plow. An answer cut off mid-body is an OSError, as a dropped call is."""
    with call(path, method, body) as r:
        try:
            body = r.read()
        except http.client.IncompleteRead:
            raise OSError("Plow's answer was cut off") from None  # its path may carry a secret link's code
        return r.status, json.loads(body) if body else None


def fetch_secret(code):
    """The owner's pasted secret, once; None until they paste it; GONE after."""
    try:
        status, body = api(f"/v1/connectors/secret/connect-code/{code}/fetch", "POST", {})
    except urllib.error.HTTPError as e:
        if e.code == 410:
            return GONE
        raise OSError(f"secret fetch failed: HTTP {e.code}") from None
    return body["secret"] if status == 200 else None


def status_of(path, method, body):
    """Plow's HTTP status for a call, its answer unread; an OSError when it can't reach Plow."""
    try:
        with call(path, method, body) as r:
            return r.status
    except urllib.error.HTTPError as e:
        return e.code


def report(state, login_url=None, secret_code=None):
    """Puts the box's Claude sign-in state on the owner's setup page; each report replaces the last. Sent again every
    POLL seconds while it can't reach Plow or Plow answers 503. GONE when Plow says the reported secret link is gone;
    any other refusal raises PlowRefused. Plow may echo what was sent in an error, so only the status is logged."""
    body = {"claude": {"state": state, "login_url": login_url, "secret_code": secret_code}}
    while True:
        try:
            status = status_of("/v1/agents/me/setup", "PUT", body)
            if status != 503:
                break
            log(f"PUT /v1/agents/me/setup ({state}): HTTP 503, trying again")
        except OSError as e:
            log(f"PUT /v1/agents/me/setup ({state}): {e}, trying again")
        notice_refused()
        time.sleep(POLL)
    if status == 410 and secret_code:
        return GONE
    if status != 204:
        raise PlowRefused(f"PUT /v1/agents/me/setup ({state}): HTTP {status}")


def offer(url):
    """The code of a fresh one-time secret link, which the owner's code is pasted into on the setup page, reported
    with Claude's login `url` as awaiting_code; minted again while Plow calls the new one gone."""
    while True:
        code = api("/v1/connectors/secret/connect-code", "POST", {})[1]["code"]
        if report("awaiting_code", url, code) is not GONE:
            return code
        log("the new secret link was already gone: minting another")


def notify():
    """Asks Plow once to text the owner the setup page's link from its main number. True once it did, now or lately
    (429); False when it should be asked again (a 502, the text did not go out, or Plow unreachable)."""
    try:
        status = status_of("/v1/agents/me/setup/notify", "POST", None)
    except OSError as e:
        log(f"POST /v1/agents/me/setup/notify: {e}, asking again")
        return False
    if status == 502:
        log("POST /v1/agents/me/setup/notify: HTTP 502, asking again")
        return False
    if status == 429:
        log("Plow texted the owner the setup link lately: not again")
    elif status != 204:
        raise PlowRefused(f"POST /v1/agents/me/setup/notify: HTTP {status}")
    return True


NOTICES = ThreadPoolExecutor(max_workers=1)
notice_over = threading.Event()  # set when the sign-in ends
notice = None  # the sign-in's request for the setup text, a Future, once its first awaiting_code report is in


def keep_notifying():
    """Asks Plow to text the owner the setup page's link, one request at a time, again POLL seconds after each
    retryable answer, until Plow has sent it or the sign-in ends."""
    while not notify() and not notice_over.wait(POLL):
        pass


def notice_refused():
    """Raises the notice's PlowRefused, once it has stopped with one."""
    if notice and notice.done():
        notice.result()


def read_until(fd, done, seconds):
    """Collect pty output until done(output) or the time runs out."""
    buf, end = b"", time.time() + seconds
    while time.time() < end:
        if select.select([fd], [], [], 1)[0]:
            try:
                chunk = os.read(fd, 4096)
            except OSError:
                break
            if not chunk:
                break
            buf += chunk
            if done(buf):
                break
    return buf


def flat(buf):
    return ANSI.sub(b"", buf).replace(b" ", b"").lower()


def link_of(buf):
    m = OSC_LINK.search(buf)  # the terminal hyperlink carries the whole URL, never wrapped
    if m:
        return m.group(1).decode()
    m = re.search(r"https://claude\.(?:com|ai)/\S*oauth\S+", ANSI.sub(b"", buf).decode(errors="replace"))
    return m.group(0) if m else None


def start():
    """A fresh `claude auth login` in a wide pty: (pid, fd, its authorize link). The caller stop()s it."""
    pid, fd = pty.fork()
    if pid == 0:
        os.environ["TERM"] = "xterm"
        os.execvp("claude", ["claude", "auth", "login"])
    try:
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 50, 500, 0, 0))
        url = link_of(read_until(fd, lambda b: link_of(b) and b"pastecode" in flat(b), 60))
        if url:
            return pid, fd, url
        raise RuntimeError("claude printed no login link")
    except BaseException:
        stop(pid, fd)
        raise


def stop(pid, fd):
    """End a login's claude, reap it and close its pty."""
    try:
        os.kill(pid, 9)
    except ProcessLookupError:
        pass
    os.waitpid(pid, 0)
    os.close(fd)


def wait_for_code(secret_code, url):
    """The code the owner pastes on the setup page into secret link `secret_code`, polled every POLL seconds for up
    to CODE_WAIT; None after that. A link Plow calls expired or spent is replaced and reported with the same `url`."""
    end = time.time() + CODE_WAIT
    while time.time() < end:
        notice_refused()
        try:
            got = fetch_secret(secret_code)
            if got is GONE:
                secret_code = offer(url)
                log("secret link expired: reported a fresh one")
                continue
            if got is not None:
                return got.strip()
        except OSError as e:
            log(f"waiting for the code failed ({e})")
        time.sleep(POLL)
    return None


def relogin():
    """One sign-in: up to ATTEMPTS codes, each with a fresh `claude auth login` and secret link, every step reported
    to the setup page. True once Claude is logged in."""
    global notice
    report("signed_out")
    notice_over.clear()
    try:
        for _ in range(ATTEMPTS):
            pid, fd, url = start()
            try:
                secret_code = offer(url)
                notice = notice or NOTICES.submit(keep_notifying)  # after the first report, so the page has the link
                code = wait_for_code(secret_code, url)
                if not code:
                    return False
                # The code, then Enter on its own: in one write the Enter lands inside the pasted text.
                os.write(fd, code.encode())
                time.sleep(1)
                os.write(fd, b"\r")
                report("checking")
                screen = flat(read_until(fd, lambda b: any(w in flat(b) for w in (b"loginsuccessful", b"error")), 90))
            finally:
                stop(pid, fd)
            if b"loginsuccessful" in screen:
                report("connected")
                return True
            log("that code did not log in")
        report("failed")
        return False
    finally:
        notice_over.set()
        ended, notice = notice, None
        if ended:
            ended.result()


def logged_in():
    """True or False as `claude auth status` says; None when it can't tell."""
    try:
        out = subprocess.run(["claude", "auth", "status"], capture_output=True, text=True, timeout=60).stdout
        said = json.loads(out).get("loggedIn")
        return said if isinstance(said, bool) else None
    except (OSError, ValueError, AttributeError, subprocess.SubprocessError):
        return None


def refused():
    """True only on Anthropic's 401 to the saved token: an expired token or no network proves nothing."""
    try:
        oauth = json.loads(CREDS.read_text())["claudeAiOauth"]
        if oauth.get("expiresAt", 0) <= time.time() * 1000:
            return False
        req = urllib.request.Request(PROFILE, headers={"Authorization": "Bearer " + oauth["accessToken"],
                                                       "anthropic-beta": "oauth-2025-04-20"})
        urllib.request.urlopen(req, timeout=20).close()
        return False
    except urllib.error.HTTPError as e:
        return e.code == 401
    except (OSError, ValueError, KeyError, TypeError):
        return False


def problem(said):
    """Why Claude needs a sign-in, given what `claude auth status` `said`; None when it doesn't."""
    if said is False:  # never ask for a sign-in on a guess
        return "Claude is logged out"
    if refused():
        return "Anthropic refused Claude's login"
    return None


def main():
    connected = False  # reported since this watcher started, or since its last sign-in began
    while True:
        said = logged_in()
        why = problem(said)
        if why:
            log(f"{why}: asking the owner to sign in on the setup page")
            connected = False
            try:
                connected = relogin()
                log("logged in" if connected else "not logged in yet; checking again")
            except (OSError, RuntimeError) as e:
                log(f"sign-in failed ({e}); checking again")
        elif said and not connected:
            report("connected")  # a sign-in whose last report was lost, such as to a reboot, still shows as done
            connected = True
        time.sleep(EVERY)


if __name__ == "__main__":
    try:
        main()
    except PlowRefused as e:
        log(f"stopped: Plow refused {e}")
        sys.exit(1)
