"""Tests for the icon next to the clock in windows/frigate_win/tray.py."""

import ctypes
import struct
import subprocess as sp
import sys
import threading
import unittest
from collections.abc import Callable
from ctypes import wintypes
from typing import Any
from unittest.mock import MagicMock, patch

from frigate.const import IS_WINDOWS

# stands in for a launcher, which stops when its stdin closes, and fails
# after a minute if a test never closes it
LAUNCHER = (
    "import os, sys, threading\n"
    "threading.Timer(60, os._exit, (9,)).start()\n"
    "sys.stdin.buffer.read()\n"
    "os._exit(0)\n"
)


@unittest.skipUnless(IS_WINDOWS, "the icon only runs on Windows")
class TestTrayIcon(unittest.TestCase):
    def setUp(self) -> None:
        # imported here because windows/ is only on the path of a Windows install
        from frigate_win import tray

        self.tray = tray
        # what the icon asked of the notification area, instead of showing it
        self.calls: list[tuple[int, int, str, str]] = []
        self.errors: list[str] = []

        def notify_icon(message: int, data: Any) -> bool:
            self.calls.append((message, data.uFlags, data.szTip, data.szInfoTitle))
            return True

        def show_error(text: str, hwnd: int | None = None) -> None:
            self.errors.append(text)

        for name, replacement in (
            ("notify_icon", notify_icon),
            ("show_error", show_error),
        ):
            patcher = patch.object(tray, name, replacement)
            patcher.start()
            self.addCleanup(patcher.stop)

        self.open_web_ui = self.start_patch("open_web_ui")
        self.open_log = self.start_patch("open_log")

    def start_patch(self, name: str) -> MagicMock:
        patcher = patch.object(self.tray, name)
        self.addCleanup(patcher.stop)
        return patcher.start()

    def start_launcher(self, script: str = LAUNCHER) -> "sp.Popen[bytes]":
        process = sp.Popen([sys.executable, "-c", script], stdin=sp.PIPE)

        def end() -> None:
            if process.poll() is None:
                process.kill()

            process.wait()
            assert process.stdin is not None
            process.stdin.close()

        self.addCleanup(end)
        return process

    def run_icon(
        self, process: "sp.Popen[bytes]", act: Callable[[int], None] | None = None
    ) -> int:
        """Run an icon, act on its window from another thread, return the exit code."""
        icon = self.tray.TrayIcon(process)
        done = threading.Event()

        def act_when_shown() -> None:
            while icon.hwnd is None and not done.wait(0.05):
                pass

            hwnd = icon.hwnd

            if hwnd is not None and act is not None:
                act(hwnd)

        thread = threading.Thread(target=act_when_shown, daemon=True)
        thread.start()

        try:
            returncode = icon.run()
        finally:
            done.set()

        thread.join(30)
        self.assertFalse(thread.is_alive())
        return returncode

    @staticmethod
    def post(hwnd: int, message: int, wparam: int = 0, lparam: int = 0) -> None:
        import win32gui

        win32gui.PostMessage(hwnd, message, wparam, lparam)

    def messages(self) -> list[int]:
        return [message for message, _, _, _ in self.calls]

    def test_stop_from_the_menu(self) -> None:
        tray = self.tray
        process = self.start_launcher()
        returncode = self.run_icon(
            process, lambda hwnd: self.post(hwnd, tray.WM_COMMAND, tray.ID_STOP)
        )

        self.assertEqual(returncode, 0)
        self.assertEqual(
            self.messages(),
            [
                tray.NIM_ADD,
                tray.NIM_SETVERSION,
                tray.NIM_MODIFY,
                tray.NIM_MODIFY,
                tray.NIM_DELETE,
            ],
        )
        # the notification, then the icon while MyNVR stops
        self.assertEqual(self.calls[2][3], "MyNVR is running")
        self.assertTrue(self.calls[2][1] & tray.NIF_INFO)
        self.assertEqual(self.calls[3][2], "MyNVR is stopping...")
        self.assertEqual(self.errors, [])

    def test_clicks_open_the_web_ui(self) -> None:
        tray = self.tray

        def act(hwnd: int) -> None:
            # a double click opens it once
            self.post(hwnd, tray.WM_TRAY_ICON, 0, tray.NIN_SELECT)
            self.post(hwnd, tray.WM_TRAY_ICON, 0, tray.NIN_SELECT)
            self.post(hwnd, tray.WM_TRAY_ICON, 0, tray.NIN_BALLOONUSERCLICK)
            self.post(hwnd, tray.WM_COMMAND, tray.ID_OPEN)
            self.post(hwnd, tray.WM_COMMAND, tray.ID_LOG)
            self.post(hwnd, tray.WM_COMMAND, tray.ID_STOP)

        self.assertEqual(self.run_icon(self.start_launcher(), act), 0)
        self.assertEqual(self.open_web_ui.call_count, 3)
        self.assertEqual(self.open_log.call_count, 1)

    def test_closing_the_window_stops_frigate(self) -> None:
        # as taskkill without /f does
        process = self.start_launcher()
        returncode = self.run_icon(
            process, lambda hwnd: self.post(hwnd, self.tray.WM_CLOSE)
        )

        self.assertEqual(returncode, 0)
        self.assertIn(self.tray.NIM_DELETE, self.messages())

    def test_failure_of_the_launcher_is_shown(self) -> None:
        returncode = self.run_icon(self.start_launcher("import sys\nsys.exit(3)\n"))

        self.assertEqual(returncode, 3)
        self.assertEqual(len(self.errors), 1)
        self.assertIn("exit code 3", self.errors[0])

    def test_stop_from_elsewhere_exits_quietly(self) -> None:
        # as after "MyNVRConsole.exe stop"
        returncode = self.run_icon(self.start_launcher("import sys\nsys.exit(0)\n"))

        self.assertEqual(returncode, 0)
        self.assertEqual(self.errors, [])

    def test_end_of_the_session_waits_for_frigate_to_stop(self) -> None:
        import win32gui

        tray = self.tray
        process = self.start_launcher()
        results: list[object] = []

        def act(hwnd: int) -> None:
            results.append(win32gui.SendMessage(hwnd, tray.WM_QUERYENDSESSION, 0, 0))
            results.append(win32gui.SendMessage(hwnd, tray.WM_ENDSESSION, 1, 0))
            # the launcher had stopped before the window answered
            results.append(process.poll())

        self.assertEqual(self.run_icon(process, act), 0)
        self.assertEqual(results, [1, 0, 0])

    def test_menu(self) -> None:
        tray = self.tray
        user32 = ctypes.WinDLL("user32")
        user32.GetMenuItemCount.argtypes = [wintypes.HMENU]
        user32.GetMenuStringW.argtypes = [
            wintypes.HMENU,
            wintypes.UINT,
            wintypes.LPWSTR,
            ctypes.c_int,
            wintypes.UINT,
        ]
        user32.GetMenuState.argtypes = [wintypes.HMENU, wintypes.UINT, wintypes.UINT]
        user32.GetMenuDefaultItem.argtypes = [
            wintypes.HMENU,
            wintypes.UINT,
            wintypes.UINT,
        ]
        user32.DestroyMenu.argtypes = [wintypes.HMENU]
        by_position = 0x400

        def items(menu: int) -> list[tuple[str, bool]]:
            """The text of each item and whether it is grayed, "-" for a separator."""
            result = []

            for position in range(user32.GetMenuItemCount(menu)):
                text = ctypes.create_unicode_buffer(64)
                user32.GetMenuStringW(menu, position, text, len(text), by_position)
                state = user32.GetMenuState(menu, position, by_position)

                # Windows reports separators as grayed
                if state & tray.MF_SEPARATOR:
                    result.append(("-", False))
                else:
                    result.append((text.value, bool(state & tray.MF_GRAYED)))

            return result

        icon = tray.TrayIcon(self.start_launcher())
        menu = icon.create_menu()

        try:
            self.assertEqual(
                items(menu),
                [
                    ("Open MyNVR", False),
                    ("Open the log", False),
                    ("-", False),
                    ("Stop MyNVR", False),
                ],
            )
            self.assertEqual(user32.GetMenuDefaultItem(menu, 0, 0), tray.ID_OPEN)
        finally:
            user32.DestroyMenu(menu)

        icon.stopping = True
        menu = icon.create_menu()

        try:
            self.assertEqual(items(menu), [("MyNVR is stopping...", True)])
        finally:
            user32.DestroyMenu(menu)

    def test_icon_image(self) -> None:
        tray = self.tray
        size = 16
        bits = tray.camera_icon_bits(size, (1, 2, 3))
        mask_stride = 4

        self.assertEqual(len(bits), 40 + size * size * 4 + size * mask_stride)
        self.assertEqual(
            struct.unpack_from("<IiiHH", bits), (40, size, 2 * size, 1, 32)
        )

        def pixel(x: int, y: int) -> bytes:
            # the rows are stored from the bottom up
            offset = 40 + ((size - 1 - y) * size + x) * 4
            return bits[offset : offset + 4]

        def masked(x: int, y: int) -> bool:
            offset = 40 + size * size * 4 + (size - 1 - y) * mask_stride
            return bool(bits[offset + x // 8] & (0x80 >> (x % 8)))

        # in the body of the camera, and in a corner, which is transparent
        self.assertEqual(pixel(5, 8), bytes((3, 2, 1, 255)))
        self.assertFalse(masked(5, 8))
        self.assertEqual(pixel(0, 0)[3], 0)
        self.assertTrue(masked(0, 0))

        icon = tray.create_icon(size, tray.RUNNING_COLOR)
        self.assertTrue(icon)
        tray._user32.DestroyIcon(icon)

    def test_layout_of_notifyicondata(self) -> None:
        if ctypes.sizeof(ctypes.c_void_p) != 8:
            self.skipTest("the size is for 64 bit Windows")

        self.assertEqual(ctypes.sizeof(self.tray.NOTIFYICONDATAW), 976)


@unittest.skipUnless(IS_WINDOWS, "the icon only runs on Windows")
class TestTrayMain(unittest.TestCase):
    def test_starting_again_opens_the_web_ui(self) -> None:
        from frigate_win import tray

        with (
            patch.object(tray, "_use_physical_pixels"),
            patch.object(tray, "launcher_running", return_value=True),
            patch.object(tray, "open_web_ui") as open_web_ui,
            patch.object(tray, "start_hidden") as start_hidden,
        ):
            self.assertEqual(tray.main(), 0)

        open_web_ui.assert_called_once_with()
        start_hidden.assert_not_called()

    def test_tray_command(self) -> None:
        from frigate_win.__main__ import main

        with patch("frigate_win.tray.main", return_value=0) as tray_main:
            self.assertEqual(main(["tray"]), 0)

        tray_main.assert_called_once_with()


if __name__ == "__main__":
    unittest.main()


@unittest.skipUnless(IS_WINDOWS, "the icon only runs on Windows")
class TestAppWindow(unittest.TestCase):
    def setUp(self) -> None:
        from frigate_win import tray
        from frigate_win.settings import read_gateway_settings

        self.tray = tray
        self.read_settings = read_gateway_settings

    def test_local_internal_port_is_opened_without_tls(self) -> None:
        for internal in (5000, "127.0.0.1:5001", "0.0.0.0:5002"):
            settings = self.read_settings(
                {"networking": {"listen": {"internal": internal}}}
            )
            port = settings.internal_port
            self.assertEqual(
                self.tray.app_window_url(settings), f"http://127.0.0.1:{port}"
            )

    def test_internal_port_elsewhere_opens_the_web_ui(self) -> None:
        settings = self.read_settings(
            {"networking": {"listen": {"internal": "10.0.0.5:5000"}}}
        )
        self.assertEqual(self.tray.app_window_url(settings), settings.web_ui_url)

    def test_command_has_no_certificate_flag(self) -> None:
        settings = self.read_settings({})
        command = self.tray.app_window_command("chrome.exe", settings)

        self.assertEqual(command[1], "--app=http://127.0.0.1:5000")
        self.assertIn("--no-first-run", command)
        self.assertFalse(any("certificate" in arg for arg in command))

    def test_opens_at_once_when_frigate_is_up(self) -> None:
        settings = self.read_settings({})

        with (
            patch.object(self.tray, "web_ui_ready", return_value=True),
            patch.object(self.tray, "_open_window") as open_window,
            patch.object(self.tray, "read_gateway_settings", return_value=settings),
        ):
            self.tray.open_web_ui()

        open_window.assert_called_once_with(settings)

    def test_waits_for_frigate_and_opens_one_window(self) -> None:
        settings = self.read_settings({})
        ready = threading.Event()
        opened = threading.Event()

        with (
            patch.object(
                self.tray, "web_ui_ready", side_effect=lambda _: ready.is_set()
            ),
            patch.object(
                self.tray, "_open_window", side_effect=lambda _: opened.set()
            ) as open_window,
            patch.object(self.tray, "read_gateway_settings", return_value=settings),
            patch.object(self.tray, "WEB_UI_CHECK_SECONDS", 0.01),
        ):
            # clicks while MyNVR starts
            self.tray.open_web_ui()
            self.tray.open_web_ui()
            self.assertFalse(opened.wait(0.1))

            ready.set()
            self.assertTrue(opened.wait(5))
            # the waiting thread lets go once the window opened
            self.assertTrue(self.tray._waiting_to_open.acquire(timeout=5))
            self.tray._waiting_to_open.release()

        open_window.assert_called_once_with(settings)

    def test_ready_only_when_frigate_answers(self) -> None:
        settings = self.read_settings({"networking": {"listen": {"internal": 59999}}})
        self.assertFalse(self.tray.web_ui_ready(settings))

        elsewhere = self.read_settings(
            {"networking": {"listen": {"internal": "10.0.0.5:5000"}}}
        )
        self.assertTrue(self.tray.web_ui_ready(elsewhere))
