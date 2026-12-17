"""Tests for the Windows launcher in windows/frigate_win."""

import importlib.util
import io
import os
import signal
import sys
import tempfile
import threading
import time
import unittest
from contextlib import redirect_stderr
from types import ModuleType
from typing import Any
from unittest.mock import patch

from frigate.const import INSTALL_DIR, IS_WINDOWS


@unittest.skipUnless(IS_WINDOWS, "the Windows launcher only runs on Windows")
class TestLauncherLogs(unittest.TestCase):
    def test_log_of_previous_run_is_kept(self) -> None:
        # imported here because windows/ is only on the path of a Windows install
        from frigate_win import launcher

        with tempfile.TemporaryDirectory() as log_dir:
            os.makedirs(os.path.join(log_dir, "frigate"))

            with open(os.path.join(log_dir, "frigate", "current"), "w") as f:
                f.write("last run\n")

            with patch.object(launcher, "LOG_DIR", log_dir):
                instance = launcher.Launcher(echo=False)

            try:
                instance.logs["frigate"].write("this run")
            finally:
                for log in instance.logs.values():
                    log.close()

            with open(os.path.join(log_dir, "frigate", "previous")) as f:
                self.assertEqual(f.read(), "last run\n")

            with open(os.path.join(log_dir, "frigate", "current")) as f:
                lines = f.read().splitlines()

            self.assertEqual(len(lines), 1)
            self.assertTrue(lines[0].endswith("  this run"))


@unittest.skipUnless(IS_WINDOWS, "the Windows launcher only runs on Windows")
class TestLauncherConsole(unittest.TestCase):
    def test_ctrl_c_closes_stdin_of_the_launcher(self) -> None:
        from frigate_win import launcher

        # stands in for a launcher, which stops when its stdin closes
        script = (
            "import sys\n"
            "print('started', flush=True)\n"
            "sys.stdin.buffer.read()\n"
            "print('stopping', flush=True)\n"
            "sys.exit(3)\n"
        )
        output = io.StringIO()
        test_handler = signal.getsignal(signal.SIGINT)

        def press_ctrl_c() -> None:
            deadline = time.monotonic() + 30

            while "started" not in output.getvalue() and time.monotonic() < deadline:
                time.sleep(0.1)

            # only while run_with_console handles it, never in the test runner
            if signal.getsignal(signal.SIGINT) is not test_handler:
                signal.raise_signal(signal.SIGINT)

        threading.Thread(target=press_ctrl_c, daemon=True).start()

        with patch("sys.stdout", output):
            returncode = launcher.run_with_console([sys.executable, "-c", script])

        self.assertEqual(returncode, 3)
        self.assertEqual(output.getvalue().splitlines(), ["started", "stopping"])


@unittest.skipUnless(IS_WINDOWS, "MyNVR.exe only runs on Windows")
class TestFrigateExe(unittest.TestCase):
    """The script of MyNVR.exe and MyNVRConsole.exe, standalone/frigate_exe.py."""

    def load(self) -> ModuleType:
        path = os.path.join(INSTALL_DIR, "windows", "standalone", "frigate_exe.py")
        spec = importlib.util.spec_from_file_location("frigate_exe", path)
        assert spec is not None and spec.loader is not None
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        return module

    def run_frigate_exe(self, own_console: bool, **main: object) -> tuple[int, bool]:
        """Return the exit code of MyNVR.exe and whether it waited for Enter."""
        frigate_exe = self.load()

        with (
            patch("frigate_win.__main__.main", **main),
            patch.object(
                frigate_exe, "console_opened_for_this", return_value=own_console
            ),
            patch("builtins.input") as prompt,
        ):
            exit_code = frigate_exe.run()

        return exit_code, prompt.called

    def test_exit_code_of_frigate_win(self) -> None:
        self.assertEqual(self.run_frigate_exe(True, return_value=0), (0, False))

    def test_error_keeps_a_console_of_its_own_open(self) -> None:
        self.assertEqual(self.run_frigate_exe(True, return_value=3), (3, True))

    def test_error_in_the_console_of_a_shell_exits_at_once(self) -> None:
        self.assertEqual(self.run_frigate_exe(False, return_value=3), (3, False))

    def test_exception_is_printed(self) -> None:
        output = io.StringIO()

        with redirect_stderr(output):
            result = self.run_frigate_exe(True, side_effect=RuntimeError("broken"))

        self.assertEqual(result, (1, True))
        self.assertIn("RuntimeError: broken", output.getvalue())

    def run_windowless(self, argv: list[str], **main: object) -> tuple[int, Any]:
        """Run MyNVR.exe, which has no console, return the exit code and main."""
        frigate_exe = self.load()

        with (
            patch("sys.argv", argv),
            patch("frigate_win.__main__.main", **main) as frigate_win_main,
            patch.object(frigate_exe, "windowless", return_value=True),
            patch.object(frigate_exe, "show_error") as show_error,
            patch("builtins.input") as prompt,
        ):
            exit_code = frigate_exe.run()

        self.assertFalse(prompt.called)
        self.errors = [call.args[0] for call in show_error.call_args_list]
        return exit_code, frigate_win_main

    def test_windowless_starts_the_icon(self) -> None:
        exit_code, main = self.run_windowless(["MyNVR.exe"], return_value=0)

        self.assertEqual(exit_code, 0)
        main.assert_called_once_with(["tray"])
        self.assertEqual(self.errors, [])

    def test_windowless_passes_commands_on(self) -> None:
        exit_code, main = self.run_windowless(["MyNVR.exe", "stop"], return_value=1)

        self.assertEqual(exit_code, 1)
        main.assert_called_once_with(["stop"])

    def test_windowless_shows_exceptions_in_a_message_box(self) -> None:
        exit_code, _ = self.run_windowless(
            ["MyNVR.exe"], side_effect=RuntimeError("broken")
        )

        self.assertEqual(exit_code, 1)
        self.assertEqual(len(self.errors), 1)
        self.assertIn("RuntimeError: broken", self.errors[0])


if __name__ == "__main__":
    unittest.main()
