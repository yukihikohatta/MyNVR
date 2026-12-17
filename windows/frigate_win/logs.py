"""Service logs written in the format s6-log uses in the container.

MyNVR's log API reads LOG_DIR/<service>/current and expects each line to
start with a "YYYY-MM-DD HH:MM:SS.nnnnnnnnn" timestamp followed by two spaces.
"""

import os
import sys
import threading
import time

# s6-log is configured with s10000000 n0: start over after 10MB, keep nothing
MAX_LOG_BYTES = 10_000_000


def s6_timestamp() -> str:
    """Return the current local time like s6-log's T directive."""
    now = time.time_ns()
    seconds, nanos = divmod(now, 1_000_000_000)
    return f"{time.strftime('%Y-%m-%d %H:%M:%S', time.localtime(seconds))}.{nanos:09d}"


class ServiceLog:
    """Timestamped log file for one service, optionally echoed to the console."""

    def __init__(self, log_dir: str, name: str, echo: bool = True) -> None:
        self.name = name
        self.dir = os.path.join(log_dir, name)
        os.makedirs(self.dir, exist_ok=True)
        self.path = os.path.join(self.dir, "current")
        self.echo = echo
        self._lock = threading.Lock()
        self._file = open(self.path, "a", encoding="utf-8", newline="\n")

    def write(self, line: str) -> None:
        stamped = f"{s6_timestamp()}  {line.rstrip()}"

        with self._lock:
            try:
                self._file.write(f"{stamped}\n")
                self._file.flush()

                if self._file.tell() >= MAX_LOG_BYTES:
                    # the log API may hold the file open, which prevents
                    # renaming it on Windows, so start over in place
                    self._file.seek(0)
                    self._file.truncate()
            except (OSError, ValueError):
                pass

        if self.echo:
            try:
                print(stamped, file=sys.stdout, flush=True)
            except OSError:
                # nothing shows the output anymore, its console was closed
                self.echo = False
            except ValueError:
                pass

    def close(self) -> None:
        with self._lock:
            try:
                self._file.close()
            except OSError:
                pass


def archive_log(log_dir: str, name: str) -> OSError | None:
    """Keep the log of the previous run as "previous" and start a new one.

    Must be called before the log is opened, since Windows cannot rename an
    open file. Returns the error when the log could not be renamed.
    """
    current = os.path.join(log_dir, name, "current")

    if not os.path.isfile(current):
        return None

    try:
        os.replace(current, os.path.join(log_dir, name, "previous"))
    except OSError as e:
        return e

    return None
