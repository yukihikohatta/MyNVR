"""An icon next to the clock for MyNVR running in the background.

MyNVR.exe runs this in pythonw.exe, which has no console. It starts the
launcher in a console without a window, like console_main does, and the
services share that console, so none of them opens a window. Clicking the icon
opens the web UI in a window of its own, and its menu also opens the log and
stops MyNVR, by closing the stdin of the launcher. The icon stays until the
launcher has stopped, then this process exits.
"""

import ctypes
import itertools
import os
import struct
import subprocess as sp
import threading
import time
import traceback
import urllib.request
import winreg
from ctypes import wintypes
from typing import Any

import pywintypes
import win32api
import win32event
import winerror

from frigate.const import DATA_DIR, LOG_DIR
from frigate_win.launcher import launcher_command, launcher_running, start_hidden
from frigate_win.settings import GatewaySettings, read_gateway_settings

# held while an icon runs, so that starting MyNVR.exe again opens the web UI
# instead of a second MyNVR
TRAY_MUTEX = "Local\\MyNVRWindowsTray"

# how long signing out or shutting down waits for MyNVR to stop
END_SESSION_STOP_SECONDS = 30

# above the default of 0x280, so that Windows asks this process to end before
# the services when it signs out or shuts down
SHUTDOWN_LEVEL = 0x300

# browsers that open a page as an app, in a window without tabs or an address
# bar. Chrome comes first because it plays H.265 recordings with the decoder of
# the graphics card, which Edge on Windows 10 does only with the HEVC Video
# Extensions from the Microsoft Store.
APP_BROWSERS = ("chrome.exe", "msedge.exe")
APP_PATHS_KEY = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\App Paths"
APP_WINDOW_PROFILE_DIR = f"{DATA_DIR}/app-windows"
# how often to ask whether MyNVR has started, and for how long, before the
# window opens anyway
WEB_UI_CHECK_SECONDS = 1
WEB_UI_WAIT_SECONDS = 180
# held while a window waits for MyNVR to start
_waiting_to_open = threading.Lock()

RUNNING_COLOR = (59, 130, 246)
STOPPING_COLOR = (156, 163, 175)

# the items of the menu
ID_OPEN = 1
ID_LOG = 2
ID_STOP = 3

WM_NULL = 0x0000
WM_DESTROY = 0x0002
WM_CLOSE = 0x0010
WM_QUERYENDSESSION = 0x0011
WM_ENDSESSION = 0x0016
WM_CONTEXTMENU = 0x007B
WM_COMMAND = 0x0111
WM_USER = 0x0400
WM_APP = 0x8000
# from the icon, and from the thread that waits for the launcher
WM_TRAY_ICON = WM_APP + 1
WM_LAUNCHER_EXITED = WM_APP + 2

NIN_SELECT = WM_USER
NIN_KEYSELECT = WM_USER + 1
NIN_BALLOONUSERCLICK = WM_USER + 5
NIM_ADD = 0
NIM_MODIFY = 1
NIM_DELETE = 2
NIM_SETVERSION = 4
NOTIFYICON_VERSION_4 = 4
NIF_MESSAGE = 0x01
NIF_ICON = 0x02
NIF_TIP = 0x04
NIF_INFO = 0x10
NIF_REALTIME = 0x40
NIF_SHOWTIP = 0x80
NIIF_RESPECT_QUIET_TIME = 0x80

MF_STRING = 0x0000
MF_GRAYED = 0x0001
MF_SEPARATOR = 0x0800
TPM_LEFTALIGN = 0x0000
TPM_RIGHTBUTTON = 0x0002
TPM_RIGHTALIGN = 0x0008
TPM_BOTTOMALIGN = 0x0020

SM_MENUDROPALIGNMENT = 40
SM_CXSMICON = 49
MB_ICONERROR = 0x10
MB_SETFOREGROUND = 0x10000
SW_SHOWNORMAL = 1
WS_EX_TOOLWINDOW = 0x80
MSGFLT_ALLOW = 1
ICON_RESOURCE_VERSION = 0x00030000
DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 = -4

LRESULT = ctypes.c_ssize_t
WNDPROC = ctypes.WINFUNCTYPE(
    LRESULT, wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM
)


class WNDCLASSW(ctypes.Structure):
    _fields_ = [
        ("style", wintypes.UINT),
        ("lpfnWndProc", WNDPROC),
        ("cbClsExtra", ctypes.c_int),
        ("cbWndExtra", ctypes.c_int),
        ("hInstance", wintypes.HINSTANCE),
        ("hIcon", wintypes.HICON),
        ("hCursor", wintypes.HANDLE),
        ("hbrBackground", wintypes.HBRUSH),
        ("lpszMenuName", wintypes.LPCWSTR),
        ("lpszClassName", wintypes.LPCWSTR),
    ]


class GUID(ctypes.Structure):
    _fields_ = [
        ("Data1", wintypes.DWORD),
        ("Data2", wintypes.WORD),
        ("Data3", wintypes.WORD),
        ("Data4", ctypes.c_ubyte * 8),
    ]


class NOTIFYICONDATAW(ctypes.Structure):
    _fields_ = [
        ("cbSize", wintypes.DWORD),
        ("hWnd", wintypes.HWND),
        ("uID", wintypes.UINT),
        ("uFlags", wintypes.UINT),
        ("uCallbackMessage", wintypes.UINT),
        ("hIcon", wintypes.HICON),
        ("szTip", wintypes.WCHAR * 128),
        ("dwState", wintypes.DWORD),
        ("dwStateMask", wintypes.DWORD),
        ("szInfo", wintypes.WCHAR * 256),
        # in a union with uTimeout
        ("uVersion", wintypes.UINT),
        ("szInfoTitle", wintypes.WCHAR * 64),
        ("dwInfoFlags", wintypes.DWORD),
        ("guidItem", GUID),
        ("hBalloonIcon", wintypes.HICON),
    ]


# own instances, so that the declarations below do not change the functions
# that other modules get from ctypes.windll
_user32 = ctypes.WinDLL("user32", use_last_error=True)
_shell32 = ctypes.WinDLL("shell32", use_last_error=True)
_kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)


def _declare(function: Any, restype: Any, *argtypes: Any) -> None:
    function.restype = restype
    function.argtypes = argtypes


_declare(_user32.RegisterClassW, wintypes.ATOM, ctypes.POINTER(WNDCLASSW))
_declare(_user32.UnregisterClassW, wintypes.BOOL, wintypes.LPCWSTR, wintypes.HINSTANCE)
_declare(
    _user32.CreateWindowExW,
    wintypes.HWND,
    wintypes.DWORD,
    wintypes.LPCWSTR,
    wintypes.LPCWSTR,
    wintypes.DWORD,
    ctypes.c_int,
    ctypes.c_int,
    ctypes.c_int,
    ctypes.c_int,
    wintypes.HWND,
    wintypes.HMENU,
    wintypes.HINSTANCE,
    wintypes.LPVOID,
)
_declare(_user32.DestroyWindow, wintypes.BOOL, wintypes.HWND)
_declare(
    _user32.DefWindowProcW,
    LRESULT,
    wintypes.HWND,
    wintypes.UINT,
    wintypes.WPARAM,
    wintypes.LPARAM,
)
_declare(
    _user32.GetMessageW,
    wintypes.BOOL,
    ctypes.POINTER(wintypes.MSG),
    wintypes.HWND,
    wintypes.UINT,
    wintypes.UINT,
)
_declare(_user32.TranslateMessage, wintypes.BOOL, ctypes.POINTER(wintypes.MSG))
_declare(_user32.DispatchMessageW, LRESULT, ctypes.POINTER(wintypes.MSG))
_declare(
    _user32.PostMessageW,
    wintypes.BOOL,
    wintypes.HWND,
    wintypes.UINT,
    wintypes.WPARAM,
    wintypes.LPARAM,
)
_declare(_user32.PostQuitMessage, None, ctypes.c_int)
_declare(_user32.RegisterWindowMessageW, wintypes.UINT, wintypes.LPCWSTR)
_declare(
    _user32.ChangeWindowMessageFilterEx,
    wintypes.BOOL,
    wintypes.HWND,
    wintypes.UINT,
    wintypes.DWORD,
    wintypes.LPVOID,
)
_declare(_user32.CreatePopupMenu, wintypes.HMENU)
_declare(
    _user32.AppendMenuW,
    wintypes.BOOL,
    wintypes.HMENU,
    wintypes.UINT,
    ctypes.c_size_t,
    wintypes.LPCWSTR,
)
_declare(
    _user32.SetMenuDefaultItem,
    wintypes.BOOL,
    wintypes.HMENU,
    wintypes.UINT,
    wintypes.UINT,
)
_declare(
    _user32.TrackPopupMenuEx,
    wintypes.BOOL,
    wintypes.HMENU,
    wintypes.UINT,
    ctypes.c_int,
    ctypes.c_int,
    wintypes.HWND,
    wintypes.LPVOID,
)
_declare(_user32.DestroyMenu, wintypes.BOOL, wintypes.HMENU)
_declare(_user32.SetForegroundWindow, wintypes.BOOL, wintypes.HWND)
_declare(_user32.GetSystemMetrics, ctypes.c_int, ctypes.c_int)
_declare(_user32.GetDoubleClickTime, wintypes.UINT)
_declare(
    _user32.MessageBoxW,
    ctypes.c_int,
    wintypes.HWND,
    wintypes.LPCWSTR,
    wintypes.LPCWSTR,
    wintypes.UINT,
)
_declare(
    _user32.CreateIconFromResourceEx,
    wintypes.HICON,
    ctypes.c_char_p,
    wintypes.DWORD,
    wintypes.BOOL,
    wintypes.DWORD,
    ctypes.c_int,
    ctypes.c_int,
    wintypes.UINT,
)
_declare(_user32.DestroyIcon, wintypes.BOOL, wintypes.HICON)
_declare(
    _user32.ShutdownBlockReasonCreate, wintypes.BOOL, wintypes.HWND, wintypes.LPCWSTR
)
_declare(_user32.ShutdownBlockReasonDestroy, wintypes.BOOL, wintypes.HWND)
_declare(
    _shell32.Shell_NotifyIconW,
    wintypes.BOOL,
    wintypes.DWORD,
    ctypes.POINTER(NOTIFYICONDATAW),
)
_declare(_kernel32.GetModuleHandleW, wintypes.HMODULE, wintypes.LPCWSTR)
_declare(
    _kernel32.SetProcessShutdownParameters,
    wintypes.BOOL,
    wintypes.DWORD,
    wintypes.DWORD,
)

# each icon registers a window class of its own
_class_numbers = itertools.count(1)


def _in_camera(u: float, v: float) -> bool:
    """Whether a point of the unit square, y downward, is in the camera glyph."""
    # the body, a rectangle with rounded corners
    left, top, right, bottom, radius = 0.04, 0.22, 0.66, 0.78, 0.12

    if left <= u <= right and top <= v <= bottom:
        dx = max(left + radius - u, 0.0, u - right + radius)
        dy = max(top + radius - v, 0.0, v - bottom + radius)

        if dx * dx + dy * dy <= radius * radius:
            return True

    # the lens, a trapezoid that widens to the right, its corners clockwise
    corners = ((0.6, 0.4), (0.96, 0.2), (0.96, 0.8), (0.6, 0.6))
    return all(
        (x2 - x1) * (v - y1) - (y2 - y1) * (u - x1) >= 0
        for (x1, y1), (x2, y2) in zip(corners, corners[1:] + corners[:1])
    )


def camera_icon_bits(size: int, color: tuple[int, int, int]) -> bytes:
    """The camera glyph as an icon image, as CreateIconFromResourceEx takes it.

    That is a BITMAPINFOHEADER of twice the height, the 32 bit pixels with
    their alpha from the bottom row up, and the 1 bit AND mask, which is set
    where the image is transparent.
    """
    # per pixel in each direction, for smooth edges
    samples = 4
    red, green, blue = color
    mask_stride = (size + 31) // 32 * 4
    pixels = bytearray()
    mask = bytearray()

    for y in reversed(range(size)):
        mask_row = bytearray(mask_stride)

        for x in range(size):
            covered = sum(
                _in_camera(
                    (x + (i + 0.5) / samples) / size, (y + (j + 0.5) / samples) / size
                )
                for i in range(samples)
                for j in range(samples)
            )
            alpha = round(255 * covered / samples**2)
            pixels += bytes((blue, green, red, alpha))

            if not alpha:
                mask_row[x // 8] |= 0x80 >> (x % 8)

        mask += mask_row

    header = struct.pack(
        "<IiiHHIIiiII",
        40,
        size,
        2 * size,
        1,
        32,
        0,
        len(pixels) + len(mask),
        0,
        0,
        0,
        0,
    )
    return header + bytes(pixels) + bytes(mask)


def create_icon(size: int, color: tuple[int, int, int]) -> int:
    """An icon of the camera glyph, for DestroyIcon to free."""
    bits = camera_icon_bits(size, color)
    icon = _user32.CreateIconFromResourceEx(
        bits, len(bits), True, ICON_RESOURCE_VERSION, size, size, 0
    )

    if not icon:
        raise ctypes.WinError(ctypes.get_last_error())

    return int(icon)


def notify_icon(message: int, data: NOTIFYICONDATAW) -> bool:
    """Add, change or remove the icon next to the clock."""
    return bool(_shell32.Shell_NotifyIconW(message, ctypes.byref(data)))


def show_error(text: str, hwnd: int | None = None) -> None:
    _user32.MessageBoxW(hwnd, text, "MyNVR", MB_ICONERROR | MB_SETFOREGROUND)


def find_app_browser() -> str | None:
    """The path of a browser that can show a page as an app, Chrome first."""
    for exe in APP_BROWSERS:
        for root in (winreg.HKEY_CURRENT_USER, winreg.HKEY_LOCAL_MACHINE):
            try:
                path = winreg.QueryValue(root, f"{APP_PATHS_KEY}\\{exe}")
            except OSError:
                continue

            path = path.strip('"')

            if os.path.isfile(path):
                return path

    return None


def app_window_profile_dir(browser: str) -> str:
    """The profile of the app window in this browser, as each keeps its own."""
    name = os.path.splitext(os.path.basename(browser))[0].lower()
    return os.path.normpath(f"{APP_WINDOW_PROFILE_DIR}/{name}")


def app_window_url(settings: GatewaySettings) -> str:
    """The address the app window opens: the internal port, if it is local.

    That port has no TLS, so the window needs no exception for the self signed
    certificate of the external port, which Chrome and Edge would only take as
    a command line flag that shows a warning bar. It also has no login, so it
    is used only while it is bound to loopback or every address, which this
    computer reaches on loopback too.
    """
    internal = next(listener for listener in settings.listeners if listener.internal)
    host = internal.hosts[0]

    if host in ("0.0.0.0", "localhost") or host.startswith("127."):
        return f"http://127.0.0.1:{internal.port}{settings.base_path}"

    return settings.web_ui_url


def app_window_command(browser: str, settings: GatewaySettings) -> list[str]:
    """The command that opens the web UI in a window of its own.

    The window has a profile of its own in each browser, so it neither mixes
    with the browser the user has open nor shares its tabs.
    """
    return [
        browser,
        f"--app={app_window_url(settings)}",
        f"--user-data-dir={app_window_profile_dir(browser)}",
        "--no-first-run",
        "--no-default-browser-check",
    ]


def web_ui_ready(settings: GatewaySettings) -> bool:
    """Whether MyNVR answers on the internal port, as it does once started.

    The gateway starts first and answers with an error until then, which a page
    opened in the meantime does not recover from.
    """
    url = app_window_url(settings)

    if not url.startswith("http://127.0.0.1:"):
        # only the internal port can be asked without a login
        return True

    try:
        with urllib.request.urlopen(
            f"{url}/api/version", timeout=WEB_UI_CHECK_SECONDS
        ) as response:
            return bool(response.status == 200)
    except (OSError, ValueError):
        return False


def _open_when_ready(settings: GatewaySettings) -> None:
    deadline = time.monotonic() + WEB_UI_WAIT_SECONDS

    try:
        while not web_ui_ready(settings) and time.monotonic() < deadline:
            time.sleep(WEB_UI_CHECK_SECONDS)

        _open_window(settings)
    finally:
        _waiting_to_open.release()


def open_web_ui() -> None:
    """Open the web UI, at once if MyNVR is up or else as soon as it is.

    Opening it again while it waits does nothing, so clicks while MyNVR
    starts open one window.
    """
    settings = read_gateway_settings()

    if web_ui_ready(settings):
        _open_window(settings)
        return

    if not _waiting_to_open.acquire(blocking=False):
        return

    # not a daemon, so that MyNVR.exe started again while MyNVR starts
    # still opens the window before it exits
    threading.Thread(
        target=_open_when_ready, args=(settings,), name="open_web_ui"
    ).start()


def _open_window(settings: GatewaySettings) -> None:
    """Open the web UI in a window of its own, or the default browser."""
    browser = find_app_browser()

    if browser is not None:
        try:
            sp.Popen(
                app_window_command(browser, settings),
                stdin=sp.DEVNULL,
                stdout=sp.DEVNULL,
                stderr=sp.DEVNULL,
                close_fds=True,
            )
            return
        except OSError:
            # the default browser below still works
            pass

    url = settings.web_ui_url

    try:
        os.startfile(url)
    except OSError as e:
        show_error(f"Unable to open {url}: {e}")


def open_log() -> None:
    """Open the log of MyNVR in Notepad, which shows it as it is now."""
    path = os.path.normpath(f"{LOG_DIR}/frigate/current")
    notepad = os.path.join(
        os.environ.get("SystemRoot", "C:\\Windows"), "System32", "notepad.exe"
    )

    try:
        win32api.ShellExecute(0, "open", notepad, f'"{path}"', None, SW_SHOWNORMAL)
    except pywintypes.error as e:
        show_error(f"Unable to open {path}: {e.strerror}")


class TrayIcon:
    """The icon of a launcher, with a hidden window that gets its messages."""

    def __init__(self, process: "sp.Popen[bytes]") -> None:
        self.process = process
        self.stopping = False
        self.hwnd: int | None = None
        # kept as long as the window may call it
        self._procedure = WNDPROC(self._window_procedure)
        self._class_name = f"MyNVRTrayIcon{next(_class_numbers)}"
        self._taskbar_created = _user32.RegisterWindowMessageW("TaskbarCreated")
        self._last_open = 0.0
        self._error_shown = False
        # while running and while stopping
        self._icons: dict[bool, int] = {}

    def run(self) -> int:
        """Show the icon until the launcher has exited, return its exit code."""
        instance = _kernel32.GetModuleHandleW(None)
        window_class = WNDCLASSW(
            lpfnWndProc=self._procedure,
            hInstance=instance,
            lpszClassName=self._class_name,
        )
        size = _user32.GetSystemMetrics(SM_CXSMICON) or 16

        try:
            for stopping, color in ((False, RUNNING_COLOR), (True, STOPPING_COLOR)):
                self._icons[stopping] = create_icon(size, color)

            if not _user32.RegisterClassW(ctypes.byref(window_class)):
                raise ctypes.WinError(ctypes.get_last_error())

            # never shown, it gets the messages of the icon and of Windows
            hwnd = _user32.CreateWindowExW(
                WS_EX_TOOLWINDOW,
                self._class_name,
                "MyNVR",
                0,
                0,
                0,
                0,
                0,
                None,
                None,
                instance,
                None,
            )

            if not hwnd:
                raise ctypes.WinError(ctypes.get_last_error())

            self.hwnd = hwnd
            # from Explorer, also when this process runs as administrator
            _user32.ChangeWindowMessageFilterEx(
                hwnd, self._taskbar_created, MSGFLT_ALLOW, None
            )
            self._add_icon()
            self._notify(
                "MyNVR is running",
                "Click here, or the camera icon next to the clock, to open MyNVR. "
                "Right-click the icon to stop it.",
            )
            threading.Thread(
                target=self._wait_for_launcher,
                args=(hwnd,),
                name="launcher_wait",
                daemon=True,
            ).start()
            message = wintypes.MSG()

            while _user32.GetMessageW(ctypes.byref(message), None, 0, 0) > 0:
                _user32.TranslateMessage(ctypes.byref(message))
                _user32.DispatchMessageW(ctypes.byref(message))
        finally:
            if self.hwnd:
                _user32.DestroyWindow(self.hwnd)

            _user32.UnregisterClassW(self._class_name, instance)

            for icon in self._icons.values():
                _user32.DestroyIcon(icon)

            self._icons.clear()

        # the launcher has exited, unless the loop ended some other way
        self._close_stdin()
        return self.process.wait()

    def stop(self) -> None:
        """Ask the launcher to stop MyNVR, the icon stays until it has."""
        if self.stopping:
            return

        self.stopping = True
        self._close_stdin()
        notify_icon(NIM_MODIFY, self._icon_data(NIF_ICON | NIF_TIP | NIF_SHOWTIP))

    def _close_stdin(self) -> None:
        # started with stdin=PIPE
        assert self.process.stdin is not None

        try:
            self.process.stdin.close()
        except OSError:
            pass

    def _wait_for_launcher(self, hwnd: int) -> None:
        self.process.wait()
        _user32.PostMessageW(hwnd, WM_LAUNCHER_EXITED, 0, 0)

    def _window_procedure(
        self, hwnd: int, message: int, wparam: int, lparam: int
    ) -> int:
        try:
            result = self._handle(message, wparam, lparam)
        except Exception:
            result = None

            # once, as the message box lets further messages in
            if not self._error_shown:
                self._error_shown = True
                show_error(f"Error in the icon of MyNVR:\n\n{traceback.format_exc()}")

        if result is None:
            return int(_user32.DefWindowProcW(hwnd, message, wparam, lparam))

        return result

    def _handle(self, message: int, wparam: int, lparam: int) -> int | None:
        """Handle a message of the window, None for the default handling."""
        if message == WM_TRAY_ICON:
            # NOTIFYICON_VERSION_4: the event is in the low word of lparam, and
            # where it happened on the screen in wparam
            event = lparam & 0xFFFF

            if event in (NIN_SELECT, NIN_KEYSELECT):
                self._open_on_click()
            elif event == WM_CONTEXTMENU:
                x = ctypes.c_short(wparam & 0xFFFF).value
                y = ctypes.c_short((wparam >> 16) & 0xFFFF).value
                self._show_menu(x, y)
            elif event == NIN_BALLOONUSERCLICK:
                open_web_ui()

            return 0

        if message == WM_COMMAND:
            self._run_command(wparam & 0xFFFF)
            return 0

        if message == WM_LAUNCHER_EXITED:
            self._launcher_exited()
            return 0

        if self._taskbar_created and message == self._taskbar_created:
            # Explorer started again, without the icons it had
            self._add_icon()
            return 0

        if message == WM_CLOSE:
            # as from taskkill without /f: stop MyNVR, then exit
            self.stop()
            return 0

        if message == WM_QUERYENDSESSION:
            # what Windows shows if it waits for this process to stop MyNVR
            _user32.ShutdownBlockReasonCreate(self.hwnd, "Stopping MyNVR")
            return 1

        if message == WM_ENDSESSION:
            if wparam:
                # Windows may end this process once this returns
                self.stop()

                try:
                    self.process.wait(END_SESSION_STOP_SECONDS)
                except sp.TimeoutExpired:
                    pass

            _user32.ShutdownBlockReasonDestroy(self.hwnd)
            return 0

        if message == WM_DESTROY:
            notify_icon(NIM_DELETE, self._icon_data(0))
            self.hwnd = None
            _user32.PostQuitMessage(0)
            return 0

        return None

    def _open_on_click(self) -> None:
        # the second click of a double click selects the icon again
        now = time.monotonic()

        if now - self._last_open >= _user32.GetDoubleClickTime() / 1000:
            self._last_open = now
            open_web_ui()

    def create_menu(self) -> int:
        """The menu of the icon, for DestroyMenu to free."""
        menu = _user32.CreatePopupMenu()

        if not menu:
            raise ctypes.WinError(ctypes.get_last_error())

        if self.stopping:
            _user32.AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, "MyNVR is stopping...")
        else:
            _user32.AppendMenuW(menu, MF_STRING, ID_OPEN, "Open MyNVR")
            _user32.AppendMenuW(menu, MF_STRING, ID_LOG, "Open the log")
            _user32.AppendMenuW(menu, MF_SEPARATOR, 0, None)
            _user32.AppendMenuW(menu, MF_STRING, ID_STOP, "Stop MyNVR")
            # in bold, what clicking the icon does
            _user32.SetMenuDefaultItem(menu, ID_OPEN, 0)

        return int(menu)

    def _show_menu(self, x: int, y: int) -> None:
        menu = self.create_menu()

        try:
            # the menu only closes on a click elsewhere when its window is in
            # the foreground
            _user32.SetForegroundWindow(self.hwnd)
            align = (
                TPM_RIGHTALIGN
                if _user32.GetSystemMetrics(SM_MENUDROPALIGNMENT)
                else TPM_LEFTALIGN
            )
            # the chosen item comes as WM_COMMAND
            _user32.TrackPopupMenuEx(
                menu, align | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON, x, y, self.hwnd, None
            )
            _user32.PostMessageW(self.hwnd, WM_NULL, 0, 0)
        finally:
            _user32.DestroyMenu(menu)

    def _run_command(self, command: int) -> None:
        if command == ID_OPEN:
            open_web_ui()
        elif command == ID_LOG:
            open_log()
        elif command == ID_STOP:
            self.stop()

    def _launcher_exited(self) -> None:
        returncode = self.process.wait()

        # it exits by itself after "stop" with 0, otherwise it failed
        if returncode and not self.stopping:
            notify_icon(NIM_DELETE, self._icon_data(0))
            show_error(
                f"MyNVR stopped with exit code {returncode}. Its log is in "
                f"{os.path.normpath(LOG_DIR)}.",
                self.hwnd,
            )

        _user32.DestroyWindow(self.hwnd)

    def _icon_data(self, flags: int) -> NOTIFYICONDATAW:
        data = NOTIFYICONDATAW()
        data.cbSize = ctypes.sizeof(NOTIFYICONDATAW)
        data.hWnd = self.hwnd
        data.uID = 1
        data.uFlags = flags
        data.uCallbackMessage = WM_TRAY_ICON
        data.hIcon = self._icons[self.stopping]
        data.szTip = "MyNVR is stopping..." if self.stopping else "MyNVR is running"
        return data

    def _add_icon(self) -> None:
        data = self._icon_data(NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP)

        # fails while Explorer does not run, which sends TaskbarCreated when it
        # starts
        if notify_icon(NIM_ADD, data):
            data.uVersion = NOTIFYICON_VERSION_4
            notify_icon(NIM_SETVERSION, data)

    def _notify(self, title: str, text: str) -> None:
        data = self._icon_data(NIF_INFO | NIF_REALTIME)
        data.szInfoTitle = title
        data.szInfo = text
        data.dwInfoFlags = NIIF_RESPECT_QUIET_TIME
        notify_icon(NIM_MODIFY, data)


def _use_physical_pixels() -> None:
    """Draw the icon and the menu sharp on displays scaled above 100%."""
    try:
        function = _user32.SetProcessDpiAwarenessContext
    except AttributeError:
        # Windows 10 before version 1703
        return

    _declare(function, wintypes.BOOL, wintypes.HANDLE)
    function(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)


def main() -> int:
    """Start MyNVR in the background with its icon, or open the running one."""
    _use_physical_pixels()
    mutex = win32event.CreateMutex(None, False, TRAY_MUTEX)

    try:
        if (
            win32api.GetLastError() == winerror.ERROR_ALREADY_EXISTS
            or launcher_running()
        ):
            # what starting MyNVR.exe again does
            open_web_ui()
            return 0

        _kernel32.SetProcessShutdownParameters(SHUTDOWN_LEVEL, 0)

        try:
            process = start_hidden(launcher_command(), show_output=False)
        except OSError as e:
            show_error(f"Unable to start MyNVR: {e}")
            return 1

        return TrayIcon(process).run()
    finally:
        mutex.Close()
