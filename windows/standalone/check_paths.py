"""Finds the paths of the build in the folder of a standalone MyNVR.

Compilers write the paths of the files they read into what they build, and on
Windows these often have the name of the account in them. This script searches
every file in the folder for the directories it is given, and fails with the
names of the files that have them.
"""

import argparse
import sys
from collections.abc import Iterator
from pathlib import Path

# these name C:\MyNVR as an example, which can also be the path of a build
SKIPPED = {Path("README.txt"), Path("app/windows/README.md")}
CHUNK_SIZE = 32 * 1024 * 1024
# bytes that continue the name of a directory, so that C:\Users\ann does not
# match C:\Users\anna
NAME_BYTES = frozenset(b"abcdefghijklmnopqrstuvwxyz0123456789_-")


def spellings(directory: str) -> set[bytes]:
    """Return the ways to write a directory in a file, in lower case."""
    parts = directory.replace("\\", "/").rstrip("/").split("/")
    encodings = ["utf-8", "utf-16-le"]
    if sys.platform == "win32":
        encodings.append("mbcs")
    # the double backslash is the escaped one of JSON and source code
    return {
        separator.join(parts).encode(encoding, "replace").lower()
        for separator in ("\\", "/", "\\\\")
        for encoding in encodings
    }


def chunks(path: Path, overlap: int) -> Iterator[bytes]:
    """Return a file in lower case, in parts that overlap."""
    tail = b""
    with path.open("rb") as file:
        while data := file.read(CHUNK_SIZE):
            data = tail + data.lower()
            yield data
            tail = data[-overlap:]
    # ends the last name in the file
    yield tail + b"\0"


def contains(data: bytes, needle: bytes) -> bool:
    """Tell whether the data has the directory, not just a longer name."""
    start = data.find(needle)
    while start != -1:
        end = start + len(needle)
        # at the end of a part, the next one tells
        if end < len(data) and data[end] not in NAME_BYTES:
            return True
        start = data.find(needle, end)
    return False


def main() -> None:
    """Search the folder of a standalone MyNVR for paths of the build."""
    parser = argparse.ArgumentParser(description=main.__doc__)
    parser.add_argument("folder", type=Path, help="the folder with MyNVR.exe")
    parser.add_argument("directories", nargs="+", help="the directories to find")
    arguments = parser.parse_args()
    # file names may have characters that the console cannot show
    sys.stderr.reconfigure(errors="backslashreplace")

    needles = set().union(*map(spellings, arguments.directories))
    # one more than the longest one, for the byte after it
    overlap = max(map(len, needles)) + 1
    count = 0
    found = []
    for path in sorted(arguments.folder.rglob("*")):
        name = path.relative_to(arguments.folder)
        if name in SKIPPED or not path.is_file():
            continue
        count += 1
        if any(
            contains(data, needle)
            for data in chunks(path, overlap)
            for needle in needles
        ):
            found.append(str(name))

    if found:
        sys.exit(
            f"{len(found)} files have a path of this build in them, one of "
            f"{', '.join(arguments.directories)}:\n    " + "\n    ".join(found)
        )
    print(f"    none in {count} files")


if __name__ == "__main__":
    main()
