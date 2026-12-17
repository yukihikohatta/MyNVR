"""Starts and supervises MyNVR, go2rtc and the gateway on Windows.

This replaces s6-overlay from the container image. The services run as child
processes and their output goes to s6 style logs. go2rtc is health checked
and restarted when it stops responding, and when MyNVR exits the whole stack
is restarted, which is what the container's restart policy does after
MyNVR halts the container.

The launcher and the services run in a console without a window. The console
MyNVR is started from only shows their output, so closing it stops MyNVR
gracefully instead of ending every process in it, see console_main. MyNVR.exe
shows an icon next to the clock instead of a console, see tray.py.
"""

import ctypes
import os
import queue
import re
import signal
import subprocess as sp
import sys
import threading
import time
import urllib.request
from ctypes import wintypes
from typing import IO

import pywintypes
import win32api
import win32con
import win32event
import win32job
import win32security
import winerror

from frigate.const import (
    CACHE_DIR,
    CONFIG_DIR,
    FFMPEG_DIR,
    GO2RTC_CONFIG_PATH,
    INSTALL_DIR,
    LOG_DIR,
    SHM_DIR,
    STOPPING_FLAG_PATH,
)
from frigate.util.windows import (
    call_when_stdin_closes,
    create_kill_on_close_job,
    kill_children_on_exit,
)
from frigate_win.logs import ServiceLog, archive_log
from frigate_win.settings import load_config, read_gateway_settings

GO2RTC_BINARY = f"{INSTALL_DIR}/windows/bin/go2rtc/go2rtc.exe"
GO2RTC_OVERRIDE_BINARY = f"{CONFIG_DIR}/go2rtc.exe"
GO2RTC_HOMEKIT_CONFIG = f"{CONFIG_DIR}/go2rtc_homekit.yml"
GO2RTC_HEALTHCHECK_URL = "http://127.0.0.1:1984/api/streams"

# timeout-kill of the s6 services
FRIGATE_STOP_SECONDS = 120
GO2RTC_STOP_SECONDS = 30
GATEWAY_STOP_SECONDS = 15

# a run shorter than this counts as a failed start for the restart backoff
MIN_HEALTHY_RUN_SECONDS = 30
MAX_RESTART_DELAY_SECONDS = 60

CREATE_SUSPENDED = 0x00000004

# lines of output the console may fall behind by, for example while text is
# selected in it, before it skips lines
CONSOLE_BACKLOG_LINES = 1000

# names of the kernel objects that find a running launcher, in the Global
# namespace when the launcher may create it, so a launcher running as a
# scheduled task can be stopped from a user session
INSTANCE_MUTEX = "MyNVRWindowsLauncher"
STOP_EVENT = "MyNVRWindowsLauncherStop"
NAMESPACES = ("Global\\", "Local\\")
SYNCHRONIZE = 0x00100000
EVENT_MODIFY_STATE = 0x0002

_ntdll = ctypes.WinDLL("ntdll")
_ntdll.NtResumeProcess.argtypes = [wintypes.HANDLE]
_ntdll.NtResumeProcess.restype = ctypes.c_long
_kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)


def python_executable() -> str:
    """The console Python, also when the launcher runs under pythonw."""
    directory, name = os.path.split(sys.executable)

    if name.lower() == "pythonw.exe":
        console = os.path.join(directory, "python.exe")

        if os.path.isfile(console):
            return console

    return sys.executable


def ensure_console() -> None:
    """Make sure there is a console the services share, hidden if created.

    Console programs started without one each open a console window, and the
    launcher stops go2rtc with a console control event, which needs a shared
    console. console_main starts the launcher in a console already, this is
    for a launcher started some other way.
    """
    # fails without a console, unlike GetConsoleWindow also for one that has
    # no window
    if _kernel32.GetConsoleCP():
        return

    if _kernel32.AllocConsole():
        window = _kernel32.GetConsoleWindow()

        if window:
            ctypes.WinDLL("user32").ShowWindow(window, 0)  # SW_HIDE


class Service:
    """A supervised child process and everything it starts."""

    def __init__(
        self, name: str, log: ServiceLog, stop_seconds: int, stop_with_stdin: bool
    ) -> None:
        self.name = name
        self.log = log
        self.stop_seconds = stop_seconds
        self.stop_with_stdin = stop_with_stdin
        self.process: sp.Popen | None = None
        self.started = 0.0
        self.returncode: int | None = None
        self._job: pywintypes.HANDLEType | None = None
        self._reader: threading.Thread | None = None

    def start(self, args: list[str], env: dict[str, str], cwd: str) -> bool:
        try:
            # suspended until it is in the job object, so nothing it starts
            # can escape the job
            process = sp.Popen(
                args,
                cwd=cwd,
                env=env,
                stdin=sp.PIPE if self.stop_with_stdin else sp.DEVNULL,
                stdout=sp.PIPE,
                stderr=sp.STDOUT,
                creationflags=sp.CREATE_NEW_PROCESS_GROUP | CREATE_SUSPENDED,
            )
        except OSError as e:
            self.log.write(f"[ERROR] Unable to start {self.name}: {e}")
            return False

        # subprocess keeps the process handle in a private attribute on Windows
        handle = int(process._handle)  # type: ignore[attr-defined]

        try:
            self._job = create_kill_on_close_job()
            win32job.AssignProcessToJobObject(self._job, handle)
        except pywintypes.error as e:
            self.log.write(f"[WARNING] Unable to put {self.name} in a job object: {e}")

        _ntdll.NtResumeProcess(handle)
        self.process = process
        self.returncode = None
        self.started = time.monotonic()
        self._reader = threading.Thread(
            target=self._read_output,
            args=(process,),
            name=f"{self.name}_log",
            daemon=True,
        )
        self._reader.start()
        return True

    def _read_output(self, process: sp.Popen) -> None:
        # started with stdout=PIPE
        assert process.stdout is not None

        for line in iter(process.stdout.readline, b""):
            self.log.write(line.decode("utf-8", errors="replace"))

    def running(self) -> bool:
        if self.process is None:
            return False

        code = self.process.poll()

        if code is None:
            return True

        self.returncode = code
        return False

    def uptime(self) -> float:
        return time.monotonic() - self.started

    def stop(self) -> None:
        process = self.process

        if process is None:
            return

        if process.poll() is None:
            if self.stop_with_stdin:
                # started with stdin=PIPE
                assert process.stdin is not None

                try:
                    process.stdin.close()
                except OSError:
                    pass
            else:
                try:
                    win32api.GenerateConsoleCtrlEvent(
                        win32con.CTRL_BREAK_EVENT, process.pid
                    )
                except pywintypes.error:
                    pass

            try:
                process.wait(self.stop_seconds)
            except sp.TimeoutExpired:
                self.log.write(
                    f"[WARNING] {self.name} did not stop within {self.stop_seconds} seconds, killing it"
                )

        # end the process and anything it started that is still running
        if self._job is not None:
            try:
                win32job.TerminateJobObject(self._job, 1)
            except pywintypes.error:
                pass

            self._job.Close()
            self._job = None

        try:
            process.wait(10)
        except sp.TimeoutExpired:
            process.kill()

        self.returncode = process.returncode

        if self._reader is not None:
            self._reader.join(5)

        self.process = None


class Launcher:
    def __init__(self, echo: bool) -> None:
        self.stop_event = threading.Event()
        self.python = python_executable()
        self.logs: dict[str, ServiceLog] = {}

        for name in ("frigate", "go2rtc", "nginx"):
            error = archive_log(LOG_DIR, name)
            self.logs[name] = ServiceLog(LOG_DIR, name, echo)

            if error is not None:
                self.logs[name].write(
                    f"[WARNING] Unable to keep the log of the previous run: {error}"
                )
        self.frigate = Service(
            "MyNVR", self.logs["frigate"], FRIGATE_STOP_SECONDS, True
        )
        self.go2rtc = Service("go2rtc", self.logs["go2rtc"], GO2RTC_STOP_SECONDS, False)
        self.gateway = Service(
            "gateway", self.logs["nginx"], GATEWAY_STOP_SECONDS, True
        )
        self.go2rtc_unhealthy = threading.Event()
        self.env = self._environment()
        # when go2rtc and the gateway may be started again, and their failures
        self._next_start = {"go2rtc": 0.0, "gateway": 0.0}
        self._failures = {"go2rtc": 0, "gateway": 0}

    def _environment(self) -> dict[str, str]:
        env = dict(os.environ)
        # MyNVR reads its config and other files with the default encoding
        env["PYTHONUTF8"] = "1"
        env["PYTHONUNBUFFERED"] = "1"
        # the launcher stops MyNVR and the gateway by closing their stdin
        env["FRIGATE_STOP_ON_STDIN_EOF"] = "1"
        paths = [INSTALL_DIR, f"{INSTALL_DIR}/windows"]

        if env.get("PYTHONPATH"):
            paths.append(env["PYTHONPATH"])

        env["PYTHONPATH"] = os.pathsep.join(paths)
        return env

    def request_stop(self, *_: object) -> None:
        self.stop_event.set()

    def run(self) -> int:
        self._prepare()
        threading.Thread(
            target=self._healthcheck, name="go2rtc_healthcheck", daemon=True
        ).start()
        quick_failures = 0

        while not self.stop_event.is_set():
            self._start_stack()
            self._supervise()
            run_time = self.frigate.uptime()
            self._stop_stack()

            if self.stop_event.is_set():
                break

            if run_time < MIN_HEALTHY_RUN_SECONDS:
                quick_failures += 1
                delay = min(MAX_RESTART_DELAY_SECONDS, 2**quick_failures)
            else:
                quick_failures = 0
                delay = 1

            self.logs["frigate"].write(f"[INFO] Restarting MyNVR in {delay} seconds...")
            self.stop_event.wait(delay)

        for log in self.logs.values():
            log.close()

        return 0

    def _prepare(self) -> None:
        for directory in (CONFIG_DIR, CACHE_DIR, SHM_DIR, LOG_DIR):
            os.makedirs(directory, exist_ok=True)

        # used by the healthcheck, left over if the last run did not stop cleanly
        try:
            os.remove(STOPPING_FLAG_PATH)
        except FileNotFoundError:
            pass

    def _ffmpeg_version_major(self) -> str | None:
        """LIBAVFORMAT_VERSION_MAJOR of the ffmpeg MyNVR will use."""
        ffmpeg_config = load_config().get("ffmpeg") or {}
        path = str(ffmpeg_config.get("path", "default"))
        base = path if re.match(r"^[A-Za-z]:[\\/]", path) else FFMPEG_DIR
        binary = f"{base}/bin/ffmpeg.exe"

        try:
            output = sp.run(
                [binary, "-version"], capture_output=True, timeout=30, check=False
            ).stdout.decode(errors="replace")
        except (OSError, sp.TimeoutExpired) as e:
            self.logs["frigate"].write(f"[WARNING] Unable to run {binary}: {e}")
            return None

        match = re.search(r"libavformat\W+(\d+)", output)
        return match.group(1) if match else None

    def _start_stack(self) -> None:
        self._next_start = {"go2rtc": 0.0, "gateway": 0.0}
        self._failures = {"go2rtc": 0, "gateway": 0}
        version = self._ffmpeg_version_major()

        if version is not None:
            self.env["LIBAVFORMAT_VERSION_MAJOR"] = version

        self._start_go2rtc()
        self.logs["frigate"].write("[INFO] Starting MyNVR...")
        self.frigate.start([self.python, "-u", "-m", "frigate"], self.env, INSTALL_DIR)
        self._start_gateway()

    def _schedule_restart(self, name: str, service: Service | None) -> None:
        """Back off when a service keeps failing to start."""
        if (
            service is not None
            and service.process is not None
            and (service.uptime() >= MIN_HEALTHY_RUN_SECONDS)
        ):
            self._failures[name] = 0
        else:
            self._failures[name] += 1

        delay = min(MAX_RESTART_DELAY_SECONDS, 2 ** self._failures[name])
        self._next_start[name] = time.monotonic() + delay

    def _start_go2rtc(self) -> None:
        log = self.logs["go2rtc"]

        try:
            result = sp.run(
                [self.python, "-m", "frigate_win.go2rtc_config"],
                cwd=INSTALL_DIR,
                env=self.env,
                capture_output=True,
                timeout=120,
                check=False,
            )
        except (OSError, sp.TimeoutExpired) as e:
            log.write(f"[ERROR] Unable to create the go2rtc config: {e}")
            return

        for line in (
            (result.stdout + result.stderr).decode(errors="replace").splitlines()
        ):
            log.write(line)

        if result.returncode != 0 or not os.path.isfile(GO2RTC_CONFIG_PATH):
            log.write(
                "[ERROR] Unable to create the go2rtc config, go2rtc was not started"
            )
            return

        binary = GO2RTC_BINARY

        if os.path.isfile(GO2RTC_OVERRIDE_BINARY):
            binary = GO2RTC_OVERRIDE_BINARY
            log.write(
                f"[WARN] Using go2rtc binary from '{binary}' instead of the embedded one"
            )

        log.write("[INFO] Starting go2rtc...")
        # the HomeKit config is first, so go2rtc writes changes there
        self.go2rtc.start(
            [
                binary,
                f"-config={GO2RTC_HOMEKIT_CONFIG}",
                f"-config={GO2RTC_CONFIG_PATH}",
            ],
            self.env,
            CONFIG_DIR,
        )

    def _start_gateway(self) -> None:
        self.gateway.start(
            [self.python, "-u", "-m", "frigate_win", "gateway", "--stop-on-stdin-eof"],
            self.env,
            INSTALL_DIR,
        )

    def _supervise(self) -> None:
        """Watch the services until MyNVR exits or the launcher stops."""
        while not self.stop_event.wait(0.5):
            if not self.frigate.running():
                self.logs["frigate"].write(
                    f"[INFO] Service MyNVR exited with code {self.frigate.returncode}"
                )
                return

            now = time.monotonic()

            if self.go2rtc_unhealthy.is_set():
                self.go2rtc_unhealthy.clear()
                self.go2rtc.stop()
                self._start_go2rtc()
            elif not self.go2rtc.running():
                if self.go2rtc.process is not None:
                    self.logs["go2rtc"].write(
                        f"[ERROR] go2rtc exited with code {self.go2rtc.returncode}"
                    )
                    self._schedule_restart("go2rtc", self.go2rtc)
                    self.go2rtc.stop()
                elif now >= self._next_start["go2rtc"]:
                    self._start_go2rtc()

                    if not self.go2rtc.running():
                        self._schedule_restart("go2rtc", None)

            if not self.gateway.running():
                if self.gateway.process is not None:
                    self.logs["nginx"].write(
                        f"[ERROR] The gateway exited with code {self.gateway.returncode}"
                    )
                    self._schedule_restart("gateway", self.gateway)
                    self.gateway.stop()
                elif now >= self._next_start["gateway"]:
                    self._start_gateway()

    def _stop_stack(self) -> None:
        # in the reverse order of the s6 service dependencies
        self.gateway.stop()

        if self.frigate.process is not None:
            self.logs["frigate"].write("[INFO] Stopping MyNVR...")

        self.frigate.stop()
        self.go2rtc.stop()

    def _healthcheck(self) -> None:
        """The go2rtc-healthcheck service."""
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

        # give go2rtc some time to start before pinging it
        if self.stop_event.wait(10):
            return

        self.logs["go2rtc"].write("[INFO] Starting go2rtc healthcheck service...")

        while not self.stop_event.wait(30):
            if not self.go2rtc.running() or self.go2rtc.uptime() < 10:
                continue

            try:
                with opener.open(GO2RTC_HEALTHCHECK_URL, timeout=10) as response:
                    response.read()
            except Exception:
                if self.go2rtc.running():
                    self.logs["go2rtc"].write(
                        "[ERROR] The go2rtc service is not responding to ping, restarting..."
                    )
                    self.go2rtc_unhealthy.set()


def _security_attributes() -> pywintypes.SECURITY_ATTRIBUTESType:
    """Full access for SYSTEM, administrators and the user running the launcher."""
    user = win32security.GetTokenInformation(
        win32security.OpenProcessToken(
            win32api.GetCurrentProcess(), win32security.TOKEN_QUERY
        ),
        win32security.TokenUser,
    )[0]
    attributes = win32security.SECURITY_ATTRIBUTES()
    attributes.SECURITY_DESCRIPTOR = win32security.ConvertStringSecurityDescriptorToSecurityDescriptor(
        f"D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{win32security.ConvertSidToStringSid(user)})",
        win32security.SDDL_REVISION_1,
    )
    return attributes


def _single_instance() -> tuple[pywintypes.HANDLEType, pywintypes.HANDLEType] | None:
    """Hold a named mutex so only one launcher runs.

    Returns the mutex and the stop event in the same namespace, or None when a
    launcher is already running.
    """
    attributes = _security_attributes()

    for namespace in NAMESPACES:
        try:
            mutex = win32event.CreateMutex(
                attributes, False, namespace + INSTANCE_MUTEX
            )
        except pywintypes.error:
            # creating Global objects needs SeCreateGlobalPrivilege
            continue

        if win32api.GetLastError() == winerror.ERROR_ALREADY_EXISTS:
            mutex.Close()
            return None

        try:
            stop = win32event.CreateEvent(
                attributes, True, False, namespace + STOP_EVENT
            )
        except pywintypes.error:
            mutex.Close()
            continue

        # a stop requested before this launcher started is stale
        win32event.ResetEvent(stop)
        return mutex, stop

    return None


def _wait_for_stop_event(stop: pywintypes.HANDLEType, launcher: "Launcher") -> None:
    while not launcher.stop_event.is_set():
        if win32event.WaitForSingleObject(stop, 1000) == win32event.WAIT_OBJECT_0:
            launcher.logs["frigate"].write("[INFO] Stop requested")
            launcher.request_stop()
            return


def launcher_running() -> bool:
    """Whether a launcher runs, or is still stopping."""
    for namespace in NAMESPACES:
        try:
            win32event.OpenMutex(SYNCHRONIZE, False, namespace + INSTANCE_MUTEX).Close()
            return True
        except pywintypes.error:
            pass

    return False


def stop_main(wait_seconds: int) -> int:
    """Ask a running launcher to stop MyNVR and wait until it has."""
    signaled = False

    for namespace in NAMESPACES:
        try:
            stop = win32event.OpenEvent(
                EVENT_MODIFY_STATE, False, namespace + STOP_EVENT
            )
        except pywintypes.error as e:
            if e.winerror == winerror.ERROR_ACCESS_DENIED:
                print(
                    "Access denied, stop MyNVR from an administrator prompt",
                    file=sys.stderr,
                )
                return 1
            continue

        win32event.SetEvent(stop)
        stop.Close()
        signaled = True

    if not signaled:
        print("MyNVR is not running", file=sys.stderr)
        return 1

    print("Stopping MyNVR...", flush=True)
    deadline = time.monotonic() + wait_seconds

    while launcher_running():
        if time.monotonic() > deadline:
            print("MyNVR is still stopping", file=sys.stderr)
            return 1

        time.sleep(0.5)

    print("MyNVR stopped", flush=True)
    return 0


def main(stop_on_stdin_eof: bool = False) -> int:
    """Run the launcher, normally in the console console_main created for it."""
    ensure_console()
    echo = sys.stdout is not None
    instance = _single_instance()

    if instance is None:
        if echo:
            print("MyNVR is already running or still stopping", file=sys.stderr)
        return 1

    mutex, stop = instance

    # services die with the launcher, even when it is killed
    kill_children_on_exit()
    launcher = Launcher(echo)
    signal.signal(signal.SIGINT, launcher.request_stop)
    signal.signal(signal.SIGBREAK, launcher.request_stop)
    threading.Thread(
        target=_wait_for_stop_event,
        args=(stop, launcher),
        name="stop_event",
        daemon=True,
    ).start()

    if stop_on_stdin_eof:

        def stdin_closed() -> None:
            if not launcher.stop_event.is_set():
                launcher.logs["frigate"].write("[INFO] Stop requested")
                launcher.request_stop()

        # console_main closes stdin, or exits, to stop MyNVR
        call_when_stdin_closes(stdin_closed)

    if echo:
        print(
            f"Starting MyNVR. The web UI will be at {read_gateway_settings().web_ui_url}, "
            "press Ctrl+C or close this window to stop.",
            flush=True,
        )

    try:
        return launcher.run()
    finally:
        stop.Close()
        mutex.Close()


def _queue_lines(stream: IO[bytes], lines: "queue.Queue[bytes | None]") -> None:
    with stream:
        for line in iter(stream.readline, b""):
            try:
                lines.put_nowait(line)
            except queue.Full:
                # the console blocks writing while text is selected in it, which
                # must not hold up the launcher, the log files have every line
                pass

    lines.put(None)


def _print_lines(lines: "queue.Queue[bytes | None]") -> None:
    while (line := lines.get()) is not None:
        try:
            sys.stdout.write(line.decode("utf-8", errors="replace"))
            sys.stdout.flush()
        except (OSError, ValueError):
            pass


def launcher_command() -> list[str]:
    """The command that runs a launcher which stops when its stdin closes."""
    return [
        python_executable(),
        "-u",
        "-m",
        "frigate_win",
        "run",
        "--stop-on-stdin-eof",
    ]


def start_hidden(args: list[str], show_output: bool) -> "sp.Popen[bytes]":
    """Start a launcher in a new console without a window.

    The services share that console, so none of them opens a window. The stdin
    of the launcher is a pipe, closing it stops the launcher.
    """
    return sp.Popen(
        args,
        env=dict(os.environ, PYTHONUTF8="1"),
        stdin=sp.PIPE,
        stdout=sp.PIPE if show_output else sp.DEVNULL,
        stderr=sp.STDOUT if show_output else sp.DEVNULL,
        creationflags=sp.CREATE_NO_WINDOW,
    )


def run_with_console(args: list[str]) -> int:
    """Run a launcher in a new console without a window and show its output.

    Ctrl+C and Ctrl+Break close the stdin of the launcher, which stops it.
    Returns the exit code of the launcher.
    """
    show_output = sys.stdout is not None

    if show_output and hasattr(sys.stdout, "reconfigure"):
        # a redirected stdout uses a code page, which may lack some characters
        sys.stdout.reconfigure(errors="replace")

    try:
        process = start_hidden(args, show_output)
    except OSError as e:
        if show_output:
            print(f"Unable to start MyNVR: {e}", file=sys.stderr)
        return 1

    # started with stdin=PIPE
    stdin = process.stdin
    assert stdin is not None

    def request_stop(*_: object) -> None:
        try:
            stdin.close()
        except OSError:
            pass

    handlers = {
        signum: signal.signal(signum, request_stop)
        for signum in (signal.SIGINT, signal.SIGBREAK)
    }
    threads: list[threading.Thread] = []

    if show_output:
        lines: queue.Queue[bytes | None] = queue.Queue(CONSOLE_BACKLOG_LINES)
        threads = [
            threading.Thread(
                target=_queue_lines,
                args=(process.stdout, lines),
                name="console_read",
                daemon=True,
            ),
            threading.Thread(
                target=_print_lines, args=(lines,), name="console_write", daemon=True
            ),
        ]

        for thread in threads:
            thread.start()

    try:
        # wait in steps, which lets the signal handlers run
        while True:
            try:
                returncode = process.wait(0.5)
                break
            except sp.TimeoutExpired:
                pass
    finally:
        for signum, handler in handlers.items():
            signal.signal(signum, handler)

        # also when the launcher exited by itself
        request_stop()

    for thread in threads:
        thread.join(5)

    return returncode


def console_main() -> int:
    """Start the launcher in a console of its own and show its output.

    Closing a console window ends every process attached to it within a few
    seconds, too soon for MyNVR to stop cleanly. Only this process stays in
    the console MyNVR is started from. The launcher stops MyNVR when this
    process closes its stdin after Ctrl+C, and also when this process exits
    because its window was closed or it was ended.
    """
    return run_with_console(launcher_command())
