"""python3 exe-dev/test_start.py: start.sh resumes the kitchen saved for ~/work and starts one only when none is,
retries a failed open with a growing wait, and logs to ~/start.log."""
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

START = Path(__file__).with_name("start.sh")


class Start(unittest.TestCase):
    def boot(self, saved, ls_fails=0, open_fails=0):
        """Runs start.sh with a logged-in Claude and a kitchen whose `ls` lists kitchens in `saved` (folders under
        HOME), and whose first `ls_fails` lists and `open_fails` opens fail. Returns start.sh's exit status, the
        kitchen commands it ran, the waits it slept after sign-in and its ~/start.log."""
        td = tempfile.TemporaryDirectory()
        self.addCleanup(td.cleanup)
        root = Path(td.name).resolve()
        home, bin_ = root / "home", root / "bin"
        (home / "work").mkdir(parents=True)
        (home / "work/.kitchen.json").write_text("{}")
        # The folder any kitchen command made before sign-in, holding no kitchen.
        (home / ".kitchen/kitchens").mkdir(parents=True)
        bin_.mkdir()
        log, sleeps = root / "kitchen.log", root / "sleeps"
        log.touch()
        listed = json.dumps({"kitchens": [{"cwd": str(home / f)} for f in saved]})
        # A command fails while fewer than its failures are logged before it.
        fail = 'echo "no kitchen for you" >&2; exit 7'
        stubs = {
            "plow": "exit 0",
            "claude": """echo '{"loggedIn": true}'""",
            "sleep": f'echo "$1" >>{sleeps}',
            # The watcher's path in the image; any other script runs on the real python3.
            "python3": f'[ "$1" = /opt/kitchen-exe/login-watch.py ] && exit 0; exec {sys.executable} "$@"',
            "kitchen": f"""n=$(grep -c "^$1" {log} 2>/dev/null)
echo "$*" >>{log}
case "$1" in
  ls) [ "$n" -lt {ls_fails} ] && {{ {fail}; }}; echo '{listed}';;
  open) [ "$n" -lt {open_fails} ] && {{ {fail}; }}; exit 0;;
esac""",
        }
        for name, body in stubs.items():
            (bin_ / name).write_text(f"#!/bin/sh\n{body}\n")
            (bin_ / name).chmod(0o755)
        env = {"PATH": f"{bin_}:/usr/bin:/bin", "HOME": str(home), "PLOW_API_BASE": "http://plow.invalid"}
        run = subprocess.run(["sh", START], env=env, capture_output=True, timeout=30)
        lines = lambda p: p.read_text().splitlines() if p.exists() else []
        start_log = (home / "start.log").read_text()
        self.assertEqual(run.stdout.decode(), start_log)
        return run.returncode, lines(log), [int(s) for s in lines(sleeps)], start_log

    def test_first_boot_starts_a_kitchen_even_when_the_kitchens_folder_exists(self):
        self.assertEqual(self.boot(saved=[])[:3], (0, ["ls", "open --detach"], []))

    def test_a_kitchen_saved_elsewhere_is_not_resumed(self):
        self.assertEqual(self.boot(saved=["elsewhere"])[:3], (0, ["ls", "open --detach"], []))

    def test_a_reboot_resumes_the_saved_kitchen(self):
        status, ran, _, log = self.boot(saved=["elsewhere", "work"])
        self.assertEqual((status, ran), (0, ["ls", "open --resume --detach"]))
        self.assertIn("start.sh: kitchen open", log)

    def test_a_failed_open_is_logged_and_tried_again_with_a_growing_wait(self):
        status, ran, sleeps, log = self.boot(saved=["work"], open_fails=8)
        self.assertEqual((status, ran.count("open --resume --detach")), (0, 9))
        self.assertEqual(sleeps, [5, 10, 20, 40, 80, 160, 300, 300])
        self.assertEqual(log.count("no kitchen for you"), 8)
        self.assertEqual(log.count("ERROR: the kitchen did not open (exit 7); trying again in 5s"), 1, log)
        self.assertTrue(log.rstrip().endswith("start.sh: kitchen open"), log)

    def test_a_failed_list_is_tried_again_before_choosing(self):
        self.assertEqual(self.boot(saved=["work"], ls_fails=1)[:3], (0, ["ls", "ls", "open --resume --detach"], [5]))

if __name__ == "__main__":
    unittest.main()
