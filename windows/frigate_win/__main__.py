"""Command line of the Windows runtime.

python -m frigate_win            start MyNVR, go2rtc and the gateway
pythonw -m frigate_win tray      the same in the background, with an icon next
                                 to the clock
python -m frigate_win stop       stop a running MyNVR
python -m frigate_win gateway    run only the gateway
"""

import argparse
import sys


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="frigate_win", description="Runs MyNVR on Windows."
    )
    commands = parser.add_subparsers(dest="command")
    run = commands.add_parser(
        "run", help="start MyNVR, go2rtc and the gateway (default)"
    )
    # how console_main starts the launcher
    run.add_argument("--stop-on-stdin-eof", action="store_true", help=argparse.SUPPRESS)
    commands.add_parser(
        "tray",
        help="start MyNVR in the background, with an icon next to the clock",
    )
    stop = commands.add_parser("stop", help="stop a running MyNVR")
    stop.add_argument(
        "--wait",
        type=int,
        default=180,
        metavar="SECONDS",
        help="how long to wait for MyNVR to stop (default 180)",
    )
    gateway = commands.add_parser("gateway", help="run only the gateway")
    gateway.add_argument(
        "--stop-on-stdin-eof", action="store_true", help=argparse.SUPPRESS
    )
    commands.add_parser("go2rtc-config", help="write the go2rtc config file")
    args = parser.parse_args(argv)

    if args.command == "gateway":
        from frigate_win.gateway import main as gateway_main

        gateway_main(args.stop_on_stdin_eof)
        return 0

    if args.command == "tray":
        from frigate_win.tray import main as tray_main

        return tray_main()

    if args.command == "stop":
        from frigate_win.launcher import stop_main

        return stop_main(args.wait)

    if args.command == "go2rtc-config":
        from frigate_win.go2rtc_config import main as go2rtc_config_main

        return go2rtc_config_main()

    from frigate_win.launcher import console_main
    from frigate_win.launcher import main as launcher_main

    if args.command == "run" and args.stop_on_stdin_eof:
        return launcher_main(stop_on_stdin_eof=True)

    return console_main()


if __name__ == "__main__":
    sys.exit(main())
