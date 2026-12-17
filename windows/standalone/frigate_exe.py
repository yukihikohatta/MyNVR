"""The script in MyNVR.exe and MyNVRConsole.exe of the standalone folder.

windows\\build_standalone.ps1 builds both the way pip builds the commands it
installs: a script launcher of distlib, a shebang line that names the Python in
the folder, and a zip file with this script as __main__.py. The launcher of
MyNVRConsole.exe runs "python\\python.exe MyNVRConsole.exe <arguments>", and
this script runs frigate_win with them, so "MyNVRConsole.exe stop" works like
"python -m frigate_win stop".

MyNVR.exe is a program without a console, like the GUI commands that pip
installs, and runs pythonw.exe. Without arguments it starts MyNVR in the
background with an icon next to the clock, "python -m frigate_win tray".
"""

import ctypes
import os
import sys
import traceback

MB_ICONERROR = 0x10


def windowless() -> bool:
    """Whether this runs in pythonw.exe, for MyNVR.exe, without a console."""
    return os.path.basename(sys.executable).lower() == "pythonw.exe"


def console_opened_for_this() -> bool:
    """Whether the console was opened for MyNVRConsole.exe, by a double click.

    Only the launcher and Python are attached to such a console. A console that
    MyNVRConsole.exe was started in also has the shell attached.
    """
    processes = (ctypes.c_uint32 * 4)()
    count: int = ctypes.windll.kernel32.GetConsoleProcessList(processes, len(processes))
    return 0 < count <= 2


def show_error(message: str) -> None:
    ctypes.windll.user32.MessageBoxW(None, message, "MyNVR", MB_ICONERROR)


def run() -> int:
    args = sys.argv[1:]

    if windowless() and not args:
        args = ["tray"]

    try:
        # imported here so that a broken folder is reported like other errors
        from frigate_win.__main__ import main

        exit_code = main(args)
    except Exception:
        if windowless():
            # there is no console to print to
            show_error(f"Unable to run MyNVR:\n\n{traceback.format_exc()}")
            return 1

        traceback.print_exc()
        exit_code = 1

    if exit_code and not windowless() and console_opened_for_this():
        # the console closes when MyNVRConsole.exe exits, keep the messages readable
        try:
            input("\nPress Enter to close this window.")
        except (EOFError, KeyboardInterrupt):
            pass

    return exit_code


if __name__ == "__main__":
    sys.exit(run())
