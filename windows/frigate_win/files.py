"""File helpers for serving media on Windows."""

import io
import msvcrt
import os
import re

import pywintypes
import win32file

# Windows device names, which open a device in any directory
_RESERVED_NAMES = frozenset(
    ["con", "prn", "aux", "nul", "conin$", "conout$"]
    + [f"com{i}" for i in range(10)]
    + [f"lpt{i}" for i in range(10)]
)
_INVALID_CHARS = re.compile(r'[\x00-\x1f\\:*?"<>|]')
# an 8.3 short name, which is another name for a file with a long name
_SHORT_NAME = re.compile(r"~\d")

_ERRORS = {
    2: FileNotFoundError,  # ERROR_FILE_NOT_FOUND
    3: FileNotFoundError,  # ERROR_PATH_NOT_FOUND
    5: PermissionError,  # ERROR_ACCESS_DENIED
    32: PermissionError,  # ERROR_SHARING_VIOLATION
}


def open_shared(path: str) -> io.BufferedReader:
    """Open a file for reading without preventing it from being deleted.

    Files opened with open() cannot be deleted on Windows until they are
    closed, so MyNVR could not clean up a recording while it is streamed.
    """
    try:
        handle = win32file.CreateFile(
            path,
            win32file.GENERIC_READ,
            win32file.FILE_SHARE_READ
            | win32file.FILE_SHARE_WRITE
            | win32file.FILE_SHARE_DELETE,
            None,
            win32file.OPEN_EXISTING,
            win32file.FILE_ATTRIBUTE_NORMAL | win32file.FILE_FLAG_SEQUENTIAL_SCAN,
            None,
        )
    except pywintypes.error as e:
        raise _ERRORS.get(e.winerror, OSError)(e.winerror, e.strerror, path) from e

    fd = msvcrt.open_osfhandle(handle.Detach(), os.O_RDONLY | os.O_BINARY)
    return open(fd, "rb")


def safe_join(root: str, relative_path: str) -> str | None:
    """Join a normalized URL path under root, or return None if it is unsafe.

    nginx resolves "." and ".." before a request reaches a location, so they
    are rejected here. Names Windows would resolve differently than they read
    are rejected too: device names, alternate data streams, short names and
    names ending in a dot or a space.
    """
    parts = []

    for part in relative_path.split("/"):
        if part in ("", "."):
            continue

        if part == ".." or _INVALID_CHARS.search(part) or _SHORT_NAME.search(part):
            return None

        if part[-1] in ". " or part.split(".")[0].strip().lower() in _RESERVED_NAMES:
            return None

        parts.append(part)

    return "/".join([root.rstrip("/"), *parts])
