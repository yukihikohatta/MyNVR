"""Tests for the Windows implementations in frigate/util/windows.py."""

import os
import subprocess as sp
import sys
import unittest

from frigate.const import IS_WINDOWS

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.dirname(__file__)))


@unittest.skipUnless(IS_WINDOWS, "only runs on Windows")
class TestCallWhenStdinCloses(unittest.TestCase):
    def test_python_children_start_while_stdin_is_watched(self) -> None:
        script = (
            "import subprocess, sys, threading\n"
            "from frigate.util.windows import call_when_stdin_closes\n"
            "closed = threading.Event()\n"
            "call_when_stdin_closes(closed.set)\n"
            "subprocess.run([sys.executable, '-c', 'pass'], check=True, timeout=30)\n"
            "print('child ran', flush=True)\n"
            "print('stdin closed' if closed.wait(30) else 'stdin open', flush=True)\n"
        )
        process = sp.Popen(
            [sys.executable, "-c", script],
            cwd=REPO_ROOT,
            stdin=sp.PIPE,
            stdout=sp.PIPE,
            stderr=sp.STDOUT,
        )

        try:
            self.assertEqual(process.stdout.readline().strip(), b"child ran")
            process.stdin.close()
            self.assertEqual(process.stdout.readline().strip(), b"stdin closed")
        finally:
            process.kill()
            process.communicate()


if __name__ == "__main__":
    unittest.main()
