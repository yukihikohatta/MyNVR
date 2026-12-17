import argparse
import faulthandler
import multiprocessing as mp
import os
import signal
import sys
import threading
import time

import ruamel.yaml
from pydantic import ValidationError

from frigate.app import FrigateApp
from frigate.config import FrigateConfig
from frigate.const import IS_WINDOWS
from frigate.log import setup_logging
from frigate.util.config import find_config_file


def watch_stdin_for_stop() -> None:
    """Request a graceful shutdown when stdin is closed.

    Windows has no SIGTERM that a supervisor can deliver, so the Windows
    launcher keeps a pipe open on stdin and closes it to stop Frigate. The
    SIGINT raised here runs uvicorn's handler, which unwinds FrigateApp.start()
    into FrigateApp.stop() just like Ctrl+C does.
    """
    from frigate.util.windows import call_when_stdin_closes

    def request_stop() -> None:
        # repeat in case the first one lands before uvicorn has installed its
        # handler; a later one makes uvicorn stop waiting on open connections
        while True:
            signal.raise_signal(signal.SIGINT)
            time.sleep(15)

    call_when_stdin_closes(request_stop)


def main() -> None:
    if IS_WINDOWS:
        from frigate.util.windows import kill_children_on_exit

        # Windows does not end child processes with their parent, so tie the
        # manager, the Frigate processes and ffmpeg to this process
        kill_children_on_exit()

        # before any child process starts, see watch_stdin_for_stop
        if os.environ.get("FRIGATE_STOP_ON_STDIN_EOF") == "1":
            watch_stdin_for_stop()

        # Windows only supports spawn, which also re-imports this module in
        # each child, so the manager is created here rather than at import.
        manager = mp.get_context("spawn").Manager()
    else:
        # Fork this manager so the forkserver does not start until the first
        # worker process, after the config has applied environment_vars.
        manager = mp.get_context("fork").Manager()
    faulthandler.enable()

    # Setup the logging thread
    setup_logging(manager)

    threading.current_thread().name = "frigate"
    stop_event = mp.Event()

    # send stop event on SIGINT
    signal.signal(signal.SIGINT, lambda sig, frame: stop_event.set())

    # Make sure we exit cleanly on SIGTERM.
    signal.signal(signal.SIGTERM, lambda sig, frame: sys.exit())

    # sys.platform instead of IS_WINDOWS, which tells mypy that SIGBREAK exists
    if sys.platform == "win32":
        # Ctrl+Break in a console behaves like Ctrl+C
        signal.signal(signal.SIGBREAK, lambda sig, frame: stop_event.set())

    # Parse the cli arguments.
    parser = argparse.ArgumentParser(
        prog="Frigate",
        description="An NVR with realtime local object detection for IP cameras.",
    )
    parser.add_argument("--validate-config", action="store_true")
    args = parser.parse_args()

    # Load the configuration.
    try:
        config = FrigateConfig.load(install=True)
    except ValidationError as e:
        print("*************************************************************")
        print("*************************************************************")
        print("***    Your config file is not valid!                     ***")
        print("***    Please check the docs at                           ***")
        print("***    https://docs.frigate.video/configuration/          ***")
        print("*************************************************************")
        print("*************************************************************")
        print("***    Config Validation Errors                           ***")
        print("*************************************************************\n")
        # Attempt to get the original config file for line number tracking
        config_path = find_config_file()
        with open(config_path) as f:
            yaml_config = ruamel.yaml.YAML()
            yaml_config.preserve_quotes = True
            full_config = yaml_config.load(f)

        for error in e.errors():
            error_path = error["loc"]

            current = full_config
            line_number = "Unknown"
            last_line_number = "Unknown"

            try:
                for i, part in enumerate(error_path):
                    key: int | str = (
                        int(part) if isinstance(part, str) and part.isdigit() else part
                    )

                    if isinstance(current, ruamel.yaml.comments.CommentedMap):
                        current = current[key]
                    elif isinstance(current, list):
                        if isinstance(key, int):
                            current = current[key]

                    if hasattr(current, "lc"):
                        last_line_number = current.lc.line

                    if i == len(error_path) - 1:
                        if hasattr(current, "lc"):
                            line_number = current.lc.line
                        else:
                            line_number = last_line_number

            except Exception as traverse_error:
                print(f"Could not determine exact line number: {traverse_error}")

            if current != full_config:
                print(f"Line #  : {line_number}")
                print(f"Key     : {' -> '.join(map(str, error_path))}")
                print(f"Value   : {error.get('input', '-')}")
            print(f"Message : {error.get('msg', error.get('type', 'Unknown'))}\n")

        print("*************************************************************")
        print("***    End Config Validation Errors                       ***")
        print("*************************************************************")

        # attempt to start Frigate in recovery mode
        try:
            config = FrigateConfig.load(install=True, safe_load=True)
            print("Starting Frigate in safe mode.")
        except ValidationError:
            print("Unable to start Frigate in safe mode.")
            sys.exit(1)
    if args.validate_config:
        print("*************************************************************")
        print("*** Your config file is valid.                            ***")
        print("*************************************************************")
        sys.exit(0)

    # Run the main application.
    FrigateApp(config, manager, stop_event).start()


if __name__ == "__main__" and IS_WINDOWS:
    mp.set_start_method("spawn", force=True)
    main()
elif __name__ == "__main__":
    mp.set_forkserver_preload(
        [
            # Standard library and core dependencies
            "sqlite3",
            # Third-party libraries commonly used in Frigate
            "numpy",
            "cv2",
            "peewee",
            "zmq",
            "ruamel.yaml",
            # Frigate core modules
            "frigate.camera.maintainer",
        ]
    )
    mp.set_start_method("forkserver", force=True)
    main()
