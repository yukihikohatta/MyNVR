"""Windows implementations of facilities Frigate gets from Linux.

Only import this module on Windows.
"""

import _winapi
import ctypes
import logging
import msvcrt
import os
import signal
import subprocess as sp
import threading
from collections.abc import Callable

import psutil
import win32api
import win32job

logger = logging.getLogger(__name__)

ERROR_SHARING_VIOLATION = 32
ERROR_NO_DATA = 232
ERROR_PIPE_CONNECTED = 535
ERROR_PIPE_LISTENING = 536

PIPE_ACCESS_OUTBOUND = 0x00000002
PIPE_TYPE_BYTE = 0x00000000
PIPE_READMODE_BYTE = 0x00000000
PIPE_WAIT = 0x00000000
PIPE_NOWAIT = 0x00000001
PIPE_UNLIMITED_INSTANCES = 255

# process creation flags for subprocesses that should not receive the console
# Ctrl+C sent to Frigate, the equivalent of start_new_session on Linux
NEW_PROCESS_GROUP = sp.CREATE_NEW_PROCESS_GROUP


def priority_class_for_nice(nice: int) -> int:
    """Map a Linux nice value onto the closest Windows priority class."""
    if nice <= 0:
        return psutil.NORMAL_PRIORITY_CLASS
    if nice <= 10:
        return psutil.BELOW_NORMAL_PRIORITY_CLASS
    return psutil.IDLE_PRIORITY_CLASS


def set_nice(nice: int, pid: int | None = None) -> None:
    """Apply a Linux style nice value to a process."""
    try:
        psutil.Process(pid).nice(priority_class_for_nice(nice))
    except psutil.Error as e:
        logger.debug("Unable to set process priority: %s", e)


# job object of this process, kept open for the life of the process
_child_job = None


def create_kill_on_close_job():
    """Create a job object that kills its processes when its handle closes."""
    job = win32job.CreateJobObject(None, "")
    info = win32job.QueryInformationJobObject(
        job, win32job.JobObjectExtendedLimitInformation
    )
    info["BasicLimitInformation"]["LimitFlags"] |= (
        win32job.JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
    )
    win32job.SetInformationJobObject(
        job, win32job.JobObjectExtendedLimitInformation, info
    )
    return job


def kill_children_on_exit() -> None:
    """Terminate the descendants of this process when it exits.

    Windows does not stop child processes when their parent dies, so an
    ffmpeg started by a process that was terminated would keep running.
    The process joins a job object whose only handle it holds, and the
    job kills every process left in it once that handle is closed.
    """
    global _child_job

    if _child_job is not None:
        return

    try:
        job = create_kill_on_close_job()
        win32job.AssignProcessToJobObject(job, win32api.GetCurrentProcess())
    except Exception as e:
        logger.debug("Unable to create the job object for child processes: %s", e)
        return

    _child_job = job


def ignore_console_interrupts() -> None:
    """Leave Ctrl+C and Ctrl+Break handling to Frigate's main process.

    The console delivers these to every attached process. Child processes stop
    through the shared stop event that the main process sets.
    """
    signal.signal(signal.SIGINT, signal.SIG_IGN)
    signal.signal(signal.SIGBREAK, signal.SIG_IGN)


def call_when_stdin_closes(callback: Callable[[], None]) -> None:
    """Call callback from a new thread once the pipe on stdin is closed.

    Windows has no SIGTERM that a parent process can send, so the Windows
    launcher keeps a pipe open on stdin of the processes it starts and closes
    it to stop them gracefully. Call this before starting any child process.
    """
    # Windows gives each child process a duplicate of the standard handles,
    # and a Python child cannot finish starting while this thread has a read
    # pending on the same pipe. Only this thread keeps the pipe, the process
    # and its children get NUL as stdin.
    pipe = os.dup(0)
    null = os.open(os.devnull, os.O_RDONLY)
    os.dup2(null, 0)
    os.close(null)
    win32api.SetStdHandle(win32api.STD_INPUT_HANDLE, msvcrt.get_osfhandle(0))

    def wait_for_eof() -> None:
        try:
            while os.read(pipe, 1024):
                pass
        except OSError:
            pass
        finally:
            os.close(pipe)

        callback()

    threading.Thread(target=wait_for_eof, name="stdin_watch", daemon=True).start()


def is_file_in_use(path: str) -> bool:
    """Return True when another handle to the file is open.

    Opening without any sharing fails with a sharing violation while ffmpeg
    still has a segment open for writing. This replaces the psutil open_files()
    scan, which is documented as unreliable on Windows.
    """
    try:
        handle = _winapi.CreateFile(
            path,
            _winapi.GENERIC_READ,
            0,
            _winapi.NULL,
            _winapi.OPEN_EXISTING,
            0,
            _winapi.NULL,
        )
    except OSError as e:
        return getattr(e, "winerror", None) == ERROR_SHARING_VIOLATION

    _winapi.CloseHandle(handle)
    return False


def short_path(path: str) -> str:
    """Return the 8.3 form of a path that contains spaces, when available.

    Several ffmpeg command lines are built as strings and split on whitespace,
    so a binary path containing spaces must be reduced to a single token.
    """
    if " " not in path:
        return path

    buffer = ctypes.create_unicode_buffer(32768)
    length = ctypes.windll.kernel32.GetShortPathNameW(path, buffer, len(buffer))

    if 0 < length < len(buffer):
        return buffer.value.replace("\\", "/")

    return path


class NamedPipeWriter:
    """Write-only named pipe server used in place of the birdseye FIFO.

    It keeps the FIFO behavior birdseye relies on: writes are skipped while no
    reader is attached, writes block while one is, and a reader that goes away
    causes the pipe to be recreated so the next reader starts on a frame
    boundary.
    """

    def __init__(self, name: str, buffer_size: int) -> None:
        self.name = name
        self.buffer_size = buffer_size
        self.handle: int | None = None
        self.connected = False
        self._create()

    def _create(self) -> None:
        self.close()

        try:
            self.handle = _winapi.CreateNamedPipe(
                self.name,
                PIPE_ACCESS_OUTBOUND,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_NOWAIT,
                PIPE_UNLIMITED_INSTANCES,
                self.buffer_size,
                0,
                0,
                _winapi.NULL,
            )
        except OSError as e:
            logger.warning("Unable to create the pipe %s: %s", self.name, e)
            self.handle = None

        self.connected = False

    def _poll_connection(self) -> bool:
        try:
            _winapi.ConnectNamedPipe(self.handle, False)
        except OSError as e:
            code = getattr(e, "winerror", None)

            if code == ERROR_PIPE_LISTENING:
                return False

            if code != ERROR_PIPE_CONNECTED:
                # ERROR_NO_DATA means a reader connected and left before a
                # frame was written; start over with a fresh instance
                self._create()
                return False

            # a reader is attached, so switch to blocking writes
            try:
                _winapi.SetNamedPipeHandleState(
                    self.handle, PIPE_READMODE_BYTE | PIPE_WAIT, None, None
                )
            except OSError:
                self._create()
                return False

            self.connected = True
            return True

        return False

    def write(self, data: bytes) -> bool:
        """Write data if a reader is attached. Returns True if it was written."""
        if self.handle is None:
            self._create()

            if self.handle is None:
                return False

        if not self.connected and not self._poll_connection():
            return False

        view = memoryview(data)
        try:
            while len(view) > 0:
                written, _ = _winapi.WriteFile(self.handle, view, False)
                view = view[written:]
        except (BrokenPipeError, OSError):
            logger.debug("Recreating the birdseye pipe because the reader left")
            self._create()
            return False

        return True

    def close(self) -> None:
        if self.handle is not None:
            try:
                _winapi.CloseHandle(self.handle)
            except OSError:
                pass

            self.handle = None
            self.connected = False
