# MyNVR

MyNVR is my personal version of a network video recorder for IP cameras, with
AI object detection that runs locally. It runs natively on Windows, with an
icon next to the clock and its own app window.

## Based on Frigate

MyNVR is a modified version of [Frigate](https://github.com/blakeblackshear/frigate)
0.18.4, which is open source under the MIT License (see [LICENSE](LICENSE)).
MyNVR is not made, endorsed or supported by Frigate, Inc. As
[TRADEMARK.md](TRADEMARK.md) asks of derivative works, MyNVR has its own name
and logo, and does not use the Frigate name or logo to represent itself.

The name Frigate still appears where it names the original project: in the
license, in source code identifiers such as the `frigate` Python package and the
`FRIGATE_` environment variables, in links to the Frigate documentation, and for
the separate Frigate+ service.

## What MyNVR adds

- A native Windows port: no Docker or WSL. See [windows/README.md](windows/README.md).
- A standalone build, `MyNVR.exe`, that runs in the background with an icon next
  to the clock and opens the web UI in its own app window.
- An Export button on the History page, and selecting a section of the timeline
  to export by dragging across it.
- Faster startup when the size of each camera's detect stream is in the config.

## Using it

Build the standalone folder with `windows\build_standalone.ps1`, then double-click
`MyNVR.exe`. Its config and recordings are in `C:\ProgramData\MyNVR`.

For the configuration options, the
[Frigate documentation](https://docs.frigate.video) applies to MyNVR too.
