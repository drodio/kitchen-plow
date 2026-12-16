"""python3 exe-dev/test_start.py: start.sh resumes the kitchen saved for ~/work and starts one only when none is,
retries a failed open with a growing wait while the watcher runs, and logs to ~/start.log."""
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

START = Path(__file__).with_name("start.sh")


class Start(unittest.TestCase):
    def boot(self, saved, ls_fails=0, open_fails=0, watcher_exit=0, plow_fails=0, plow_api_base="http://plow.invalid"):
        """Runs start.sh with a logged-in Claude and a kitchen whose `ls` lists kitchens in `saved` (folders under
        HOME), and whose first `ls_fails` lists and `open_fails` opens fail, as do the first `plow_fails` plow
        installs. The watcher runs until the kitchen opens, or with `watcher_exit` it exits with that status after the first failed open. As on the VM, start.sh's output
        goes to a pipe nobody reads. Returns start.sh's exit status, the kitchen commands it ran, the waits it slept
        after sign-in and its ~/start.log."""
        td = tempfile.TemporaryDirectory()
        self.addCleanup(td.cleanup)
        root = Path(td.name).resolve()
        home, bin_ = root / "home", root / "bin"
        (home / "work").mkdir(parents=True)
        (home / "work/.kitchen.json").write_text("{}")
        # The folder any kitchen command made before sign-in, holding no kitchen.
        (home / ".plow/kitchen/kitchens").mkdir(parents=True)
        bin_.mkdir()
        log, sleeps = root / "kitchen.log", root / "sleeps"
        log.touch()
        listed = json.dumps({"kitchens": [{"cwd": str(home / f)} for f in saved]})
        fail = 'echo "no kitchen for you" >&2; exit 7'
        until = f"[ $(grep -c ^open {log}) -gt {1 if watcher_exit else open_fails} ]"
        stubs = {
            "plow": f"""echo plow >>{log}
[ $(grep -c ^plow {log}) -gt {plow_fails} ] || {{ {fail}; }}""",
            "claude": """echo '{"loggedIn": true}'""",
            "sleep": f'echo "$1" >>{sleeps}',
            # The watcher's path in the image; any other script runs on the real python3.
            "python3": f"""if [ "$1" = /opt/kitchen-exe/login-watch.py ]; then
  echo watcher >>{log}
  until {until}; do /bin/sleep 0.02; done; exit {watcher_exit}
fi
exec {sys.executable} "$@\"""",
            # A command fails while fewer than its failures are logged before it.
            "kitchen": f"""n=$(grep -c "^$1" {log})
echo "$*" >>{log}
case "$1" in
  ls) [ "$n" -lt {ls_fails} ] && {{ {fail}; }}; echo '{listed}';;
  open) [ "$n" -lt {open_fails} ] && {{ {fail}; }}; exit 0;;
esac""",
        }
        for name, body in stubs.items():
            (bin_ / name).write_text(f"#!/bin/sh\n{body}\n")
            (bin_ / name).chmod(0o755)
        env = {"PATH": f"{bin_}:/usr/bin:/bin", "HOME": str(home)}
        if plow_api_base:
            env["PLOW_API_BASE"] = plow_api_base
        unread, console = os.pipe()
        os.close(unread)
        try:
            run = subprocess.run(["bash", START], env=env, stdout=console, stderr=console, timeout=30)
        finally:
            os.close(console)
        start_log = (home / "start.log").read_text()
        lines = lambda p: p.read_text().splitlines() if p.exists() else []
        self.watcher_started = "watcher" in lines(log)
        ran = [line for line in lines(log) if line not in ("plow", "watcher")]
        return run.returncode, ran, [int(s) for s in lines(sleeps)], start_log

    def test_a_console_nobody_reads_still_gets_the_box_up(self):
        status, ran, _, log = self.boot(saved=["work"])
        self.assertEqual((status, ran), (0, ["ls", "open --resume --detach"]))
        self.assertTrue(self.watcher_started)
        self.assertIn("start.sh: boot", log)

    def test_boot_resumes_only_the_kitchen_saved_for_work(self):
        for saved, opened in [([], "open --detach"), (["elsewhere"], "open --detach"),
                              (["elsewhere", "work"], "open --resume --detach")]:
            with self.subTest(saved=saved):
                self.assertEqual(self.boot(saved)[:3], (0, ["ls", opened], []))

    def test_a_failed_open_is_logged_and_tried_again_with_a_growing_wait(self):
        status, ran, sleeps, log = self.boot(saved=["work"], open_fails=8)
        self.assertEqual((status, ran.count("open --resume --detach")), (0, 9))
        self.assertEqual(sleeps, [5, 10, 20, 40, 80, 160, 300, 300])
        self.assertEqual(log.count("no kitchen for you"), 8)
        self.assertEqual(log.count("(exit 7)"), 8)

    def test_a_failed_list_is_tried_again_before_choosing(self):
        self.assertEqual(self.boot(saved=["work"], ls_fails=1)[:3], (0, ["ls", "ls", "open --resume --detach"], [5]))

    def test_retries_end_with_the_watchers_status_when_it_exits(self):
        self.assertEqual(self.boot(saved=["work"], open_fails=1000, watcher_exit=5)[0], 5)

    def test_a_failed_plow_install_is_logged_and_tried_again(self):
        status, ran, sleeps, log = self.boot(saved=["work"], plow_fails=2)
        self.assertEqual((status, ran, sleeps), (0, ["ls", "open --resume --detach"], [5, 10]))
        self.assertEqual(log.count("(exit 7)"), 2)

    def test_a_missing_plow_api_base_ends_the_script_in_the_log(self):
        status, ran, _, log = self.boot(saved=["work"], plow_api_base=None)
        self.assertNotEqual(status, 0)
        self.assertEqual(ran, [])
        self.assertIn("PLOW_API_BASE", log)
        self.assertIn(f"exited with status {status}", log)


if __name__ == "__main__":
    unittest.main()
