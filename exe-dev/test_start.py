"""python3 exe-dev/test_start.py: start.sh resumes the kitchen saved for ~/work and starts one only when none is."""
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

START = Path(__file__).with_name("start.sh")


class Start(unittest.TestCase):
    def boot(self, saved, ls_status=0, open_status=0):
        """Runs start.sh with a logged-in Claude and a kitchen whose `ls` lists kitchens in `saved` (folders under
        HOME). Returns start.sh's exit status and the kitchen commands it ran."""
        td = tempfile.TemporaryDirectory()
        self.addCleanup(td.cleanup)
        root = Path(td.name).resolve()
        home, bin_ = root / "home", root / "bin"
        (home / "work").mkdir(parents=True)
        (home / "work/.kitchen.json").write_text("{}")
        # The folder any kitchen command made before sign-in, holding no kitchen.
        (home / ".kitchen/kitchens").mkdir(parents=True)
        bin_.mkdir()
        log = root / "kitchen.log"
        listed = json.dumps({"kitchens": [{"cwd": str(home / f)} for f in saved]})
        stubs = {
            "plow": "exit 0",
            "claude": """echo '{"loggedIn": true}'""",
            # The watcher's path in the image; any other script runs on the real python3.
            "python3": f'[ "$1" = /opt/kitchen-exe/login-watch.py ] && exit 0; exec {sys.executable} "$@"',
            "kitchen": f"""echo "$*" >>{log}
case "$1" in ls) echo '{listed}'; exit {ls_status};; open) exit {open_status};; esac""",
        }
        for name, body in stubs.items():
            (bin_ / name).write_text(f"#!/bin/sh\n{body}\n")
            (bin_ / name).chmod(0o755)
        env = {"PATH": f"{bin_}:/usr/bin:/bin", "HOME": str(home), "PLOW_API_BASE": "http://plow.invalid"}
        run = subprocess.run(["sh", START], env=env, capture_output=True, timeout=30)
        return run.returncode, log.read_text().splitlines() if log.exists() else []

    def test_first_boot_starts_a_kitchen_even_when_the_kitchens_folder_exists(self):
        self.assertEqual(self.boot(saved=[]), (0, ["ls", "open --detach"]))

    def test_a_kitchen_saved_elsewhere_is_not_resumed(self):
        self.assertEqual(self.boot(saved=["elsewhere"]), (0, ["ls", "open --detach"]))

    def test_a_reboot_resumes_the_saved_kitchen(self):
        self.assertEqual(self.boot(saved=["elsewhere", "work"]), (0, ["ls", "open --resume --detach"]))

    def test_a_failed_list_or_resume_ends_the_script_with_an_error(self):
        self.assertEqual(self.boot(saved=["work"], ls_status=3), (3, ["ls"]))
        self.assertEqual(self.boot(saved=["work"], open_status=4), (4, ["ls", "open --resume --detach"]))


if __name__ == "__main__":
    unittest.main()
