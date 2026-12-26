# MyNVR on Windows

This directory runs MyNVR natively on Windows, without Docker or WSL.

- `setup.ps1` sets up a checkout: the Python environment, ffmpeg, go2rtc, the
  bundled detection models and the web UI.
- `mynvr` is the Windows runtime, written in Rust. It builds `MyNVR.exe` and
  `MyNVRConsole.exe`. Their launcher starts and supervises MyNVR and go2rtc,
  which s6-overlay does in the container image. Their gateway takes the place
  of nginx: it serves the web UI, checks authentication, proxies the API,
  websockets and streams, and serves recordings as HLS.
- `frigate_win` has the Python helper that writes the go2rtc config.
- `requirements-windows.txt` and `requirements-windows-nodeps.txt` are the
  Python requirements. The first file lists how they differ from the Docker
  image.
- `build_standalone.ps1` builds a folder with `MyNVR.exe` that runs MyNVR
  on computers without Python or a checkout (see
  [Standalone folder](#standalone-folder)). `standalone` has the README of
  that folder.

MyNVR is a modified version of Frigate. The Frigate project does not support
it, so please do not report problems with it to the Frigate maintainers.

## Requirements

- Windows 10 or Windows 11, 64 bit.
- [Python 3.13](https://www.python.org/downloads/windows/), 64 bit.
- [Git for Windows](https://git-scm.com/download/win). One Python requirement is
  installed from GitHub, and the version shown in the UI comes from git.
- About 5 GB of disk space for the installation, plus the space for recordings.
- An internet connection while `setup.ps1` runs.

A GPU is not required. When the GPU supports it, video is decoded with Direct3D
11, which works with Intel, AMD and NVIDIA GPUs.

## Setup

Run this from the root of the checkout:

```powershell
powershell -ExecutionPolicy Bypass -File windows\setup.ps1
```

The script:

1. Creates the `.venv` virtual environment and installs the Python
   requirements into it.
2. Writes `frigate\version.py` and `web\.env` with the version and commit.
3. Downloads ffmpeg 8.1 (the GPL build from BtbN/FFmpeg-Builds) into
   `windows\bin\ffmpeg` and go2rtc into `windows\bin\go2rtc`.
4. Prepares the models the container image bundles in `windows\models`: the
   TFLite and Edge TPU object models, the YAMNet audio model, and the SSDLite
   MobileNet v2 model converted for OpenVINO.
5. Downloads Node.js into `windows\bin\node` and builds the web UI into
   `web\dist`.

Every download is checked against a pinned SHA-256 hash, or against the
checksum file its publisher releases with it. Steps that are already done are
skipped, so the script can be run again at any time.

| Parameter           | Meaning                                                                                                                  |
| ------------------- | ------------------------------------------------------------------------------------------------------------------------ |
| `-Python <path>`    | The Python 3.13 interpreter to create `.venv` with. By default the `py` launcher is asked for 3.13, then `python` on PATH. |
| `-Force`            | Download and build everything again.                                                                                     |
| `-SkipWebBuild`     | Do not build the web UI, for example when `web\dist` was built elsewhere.                                                |
| `-AddFirewallRules` | Allow ports 8971, 8554 and 8555 through Windows Firewall on private networks. Needs an elevated PowerShell.              |

## Running

Build the programs once, and again after changing `windows\mynvr`. This needs
Rust from <https://rustup.rs>:

```powershell
cargo build --release --manifest-path windows\mynvr\Cargo.toml
```

Then start MyNVR:

```powershell
windows\mynvr\target\release\MyNVRConsole.exe
```

The web UI is at <https://localhost:8971>, and on the same port of this
computer's address from other devices once the firewall allows it. The
certificate is self-signed, so browsers warn about it until it is replaced (see
[Certificates](#certificates)).

On the first start MyNVR saves a default config, creates the `admin` user and
prints its password in the log, both in the console and in
`C:\ProgramData\MyNVR\shm\logs\frigate\current`. Sign in with it, then add
cameras in the UI or in `C:\ProgramData\MyNVR\config\config.yml`.

To stop MyNVR, press Ctrl+C in its console or close the console window, or
run this from another prompt:

```powershell
windows\mynvr\target\release\MyNVRConsole.exe stop
```

`stop` waits up to 180 seconds for MyNVR to finish (`--wait <seconds>`
changes that). When MyNVR runs elevated or as a scheduled task, run `stop`
from an elevated prompt.

MyNVR finishes the recording segments it is writing before it exits, which
takes a few seconds. The console only shows the output of MyNVR, which runs
without a window of its own, so after the console window is closed MyNVR
still stops this way in the background. Until it has, starting it again fails
with "MyNVR is already running or still stopping".

To run MyNVR in the background instead, without a console, start
`MyNVR.exe`:

```powershell
windows\mynvr\target\release\MyNVR.exe
```

It shows a camera icon next to the clock. Clicking the icon opens the web UI,
and its menu also opens the log and stops MyNVR. Running the command again
while MyNVR runs opens the web UI. When Windows signs out, restarts or shuts
down, the icon asks MyNVR to stop and waits up to 30 seconds for it.

Restarting from the UI works as in Docker: MyNVR exits and the launcher
starts it again. The launcher also restarts MyNVR when it crashes, and
go2rtc when it stops responding.

Windows must not go to sleep while MyNVR records. Set "Sleep" to "Never" in
the power settings.

## Where files are

Everything MyNVR writes is in `C:\ProgramData\MyNVR` unless an environment
variable moves it. The variables must be set for the process that starts
`MyNVR.exe` or `MyNVRConsole.exe`.

| Container path                  | Windows default                 | Variable             |
| ------------------------------- | ------------------------------- | -------------------- |
| (all of the below)              | `C:\ProgramData\MyNVR`        | `FRIGATE_DATA_DIR`   |
| `/config`                       | `C:\ProgramData\MyNVR\config` | `FRIGATE_CONFIG_DIR` |
| `/media/frigate`                | `C:\ProgramData\MyNVR\media`  | `FRIGATE_MEDIA_DIR`  |
| `/tmp/cache`                    | `C:\ProgramData\MyNVR\cache`  | `FRIGATE_CACHE_DIR`  |
| `/dev/shm`                      | `C:\ProgramData\MyNVR\shm`    | `FRIGATE_SHM_DIR`    |
| `/etc/letsencrypt/live/frigate` | `C:\ProgramData\MyNVR\certs`  | `FRIGATE_CERT_DIR`   |

For example, to keep recordings on another drive:

```powershell
$env:FRIGATE_MEDIA_DIR = "D:\MyNVR\media"
windows\mynvr\target\release\MyNVRConsole.exe
```

Logs are in `C:\ProgramData\MyNVR\shm\logs\<service>\current`, where the
services are `frigate`, `go2rtc` and `nginx` (the gateway). The log of the
previous run is kept next to it as `previous`. The UI shows the same logs.

Other variables:

| Variable                | Default                     | Meaning                                                                                              |
| ----------------------- | --------------------------- | ---------------------------------------------------------------------------------------------------- |
| `CONFIG_FILE`           | `<config dir>\config.yml`   | The config file, as in Docker.                                                                       |
| `FRIGATE_SHM_SIZE_MB`   | 1/8 of the RAM, 512 to 4096 | Memory budget for camera frame buffers. Windows backs them with the page file instead of `/dev/shm`. |
| `FRIGATE_ZMQ_BASE_PORT` | `5550`                      | First of the eight loopback ports that MyNVR's processes talk over.                               |
| `FRIGATE_MODEL_DIR`     | `windows\models`            | Where the bundled models are.                                                                        |
| `FRIGATE_FFMPEG_DIR`    | `windows\bin\ffmpeg`        | The bundled ffmpeg.                                                                                  |
| `FRIGATE_WEB_DIR`       | `web\dist`                  | The built web UI.                                                                                    |
| `FRIGATE_BASE_PATH`     | (none)                      | Serve the UI under a path, as in Docker.                                                             |

## Network ports

| Port      | Bound to       | Use                                                    |
| --------- | -------------- | ------------------------------------------------------ |
| 8971      | all interfaces | Web UI and API, with authentication and TLS            |
| 5000      | 127.0.0.1      | Web UI and API without authentication                  |
| 8554      | all interfaces | RTSP restreams (go2rtc)                                |
| 8555      | all interfaces | WebRTC, TCP and UDP (go2rtc)                           |
| 1984      | 127.0.0.1      | go2rtc API                                             |
| 5001-5002 | 127.0.0.1      | MyNVR API and websocket, behind the gateway          |
| 5550-5557 | 127.0.0.1      | Communication between MyNVR's processes              |

In Docker port 5000 is only reachable when it is published, so here it is bound
to loopback. Anyone who can reach it has full access to MyNVR without signing
in. If an integration needs it from another computer, set the address it binds:

```yaml
networking:
  listen:
    internal: 0.0.0.0:5000
```

The gateway speaks HTTP/1.1 only, and port 8971 accepts TLS 1.3 only, like the
nginx config of the container image. Windows 10 itself does not support TLS
1.3, so programs that use the TLS support of Windows, such as PowerShell's
`Invoke-WebRequest` and the `curl.exe` that comes with Windows, cannot connect
to port 8971 there. Browsers bring their own TLS support and are not affected.

## Configuration notes

Configs written for Docker mostly work unchanged. The differences:

- **Paths.** Container paths of bundled files, such as `/cpu_model.tflite`,
  `/labelmap.txt` or `/openvino-model/ssdlite_mobilenet_v2.xml`, are found in
  `windows\models`. Other files need Windows paths. Write them with forward
  slashes, such as `C:/Models/yolo.onnx`: in double quoted YAML strings a
  backslash starts an escape sequence.
- **ffmpeg.** One ffmpeg build is bundled and used for every `ffmpeg.path`
  version, including `default`, `5.0` and `7.0`. To use another build, set
  `ffmpeg.path` to the directory that contains `bin\ffmpeg.exe`, such as
  `C:/ffmpeg`.
- **Hardware decoding.** `preset-d3d11va` decodes with Direct3D 11 on any GPU,
  and is selected automatically when it works. Configs from Linux that use
  `preset-vaapi` decode with Direct3D 11 as well. `preset-intel-qsv-h264` and
  `preset-intel-qsv-h265` use Intel Quick Sync. `preset-nvidia` uses NVDEC
  (untested). `ffmpeg.gpu` selects the DirectX adapter by its index. The
  Hardware Info dialog on the System page lists the adapters with their index.
- **Detectors.** The `cpu` detector runs TFLite models with ai-edge-litert. The
  `openvino` detector runs on the CPU, and with `device: GPU` on an Intel GPU.
  The `onnx` detector runs on the CPU (untested). The `edgetpu` detector needs
  the [Edge TPU runtime for Windows](https://coral.ai/docs/accelerator/get-started/)
  so that `edgetpu.dll` can be loaded (untested). The TensorRT, Hailo, RKNN,
  MemryX and other Linux only detectors are not available.
- **Shared memory.** The shared memory warnings of Docker do not apply. See
  `FRIGATE_SHM_SIZE_MB` above.

## Certificates

On the first start the gateway creates a self-signed certificate,
`fullchain.pem` and `privkey.pem` in `C:\ProgramData\MyNVR\certs`. Replace
both files with your own certificate and key in PEM format. The gateway loads
the new certificate within a minute, without a restart. `tls.enabled: false` in
the config serves port 8971 over plain HTTP.

## Starting MyNVR with Windows

A scheduled task can start MyNVR at boot, before anyone signs in. Run this
in an elevated PowerShell from the root of the checkout:

```powershell
$repo = (Get-Location).Path
$action = New-ScheduledTaskAction -Execute "$repo\windows\mynvr\target\release\MyNVR.exe" -Argument "run" -WorkingDirectory $repo
$trigger = New-ScheduledTaskTrigger -AtStartup
$settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) -RestartCount 3 -RestartInterval (New-TimeSpan -Minutes 1) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
$principal = New-ScheduledTaskPrincipal -UserId "SYSTEM" -LogonType ServiceAccount -RunLevel Highest
Register-ScheduledTask -TaskName "MyNVR" -Action $action -Trigger $trigger -Settings $settings -Principal $principal
```

Stop it with `windows\mynvr\target\release\MyNVRConsole.exe stop` from an elevated
prompt, which waits until MyNVR has stopped. `Stop-ScheduledTask` may end the
processes before MyNVR finishes the recordings it is writing. The files the
task creates belong to SYSTEM, so to run MyNVR by hand afterwards, use an
elevated prompt.

To remove the task, stop MyNVR and run
`Unregister-ScheduledTask -TaskName "MyNVR"`.

## Updating

Update the checkout, then run `setup.ps1` again. It installs changed Python
requirements and builds the web UI again when the commit changed. After
changing web UI sources without committing them, run it with `-Force` or
delete `web\dist`.

## Standalone folder

`build_standalone.ps1` turns the setup into a folder that runs MyNVR on
computers without Python, Git or a checkout, such as the computer that records
the cameras. Run `setup.ps1` first, then:

```powershell
powershell -ExecutionPolicy Bypass -File windows\build_standalone.ps1 -Zip
```

The script downloads nothing. It copies the Python that `.venv` was created
with, the packages in `.venv`, MyNVR, ffmpeg, go2rtc, the models and the web
UI into `dist\MyNVR`, compiles the Python files, and builds `MyNVR.exe` and
`MyNVRConsole.exe` from `windows\mynvr` with cargo. `-Zip` also
packs the folder into `dist\MyNVR-<version>-windows-x64.zip`, and
`-Output <directory>` builds in another directory than `dist`. The folder takes
about 3 GB, the zip file about 1 GB. Building again replaces the earlier build,
so stop MyNVR first if it runs from it.

The `licenses` folder in it gets the license texts of the libraries in the
programs and the web UI, mostly from the packages that they are built from.
`windows\standalone\licenses.toml` has the texts that do not come with the
software, such as those for go2rtc. The script stops when a text is missing, for
example after an update of go2rtc, and names the libraries to add there.

The script keeps the paths of the computer that builds the folder, such as
`C:\Users\<account>`, out of the programs and the compiled Python files. At the
end it searches all files in the folder for the user profile, the checkout and
the folder itself. When a file has one of these paths, the script names the file
and stops before it writes the zip file. The folder stays there to look at, but
do not pass it on.

Copy or unzip the folder to a short path, such as `C:\MyNVR`. Some files of
the Python packages have long paths, and Windows limits paths to 260 characters
unless long paths are enabled. Then double-click `MyNVR.exe`: MyNVR runs in
the background with an icon next to the clock, with the Python in the folder.
[Running](#running) applies with `C:\MyNVR\MyNVRConsole.exe` in place of
`windows\mynvr\target\release\MyNVRConsole.exe`, for example
`C:\MyNVR\MyNVRConsole.exe stop`. When MyNVR exits with an error, the
console window of `MyNVRConsole.exe` stays open until Enter is pressed, and
`MyNVR.exe` shows the error in a message box. MyNVR keeps its data in
`C:\ProgramData\MyNVR` (see [Where files are](#where-files-are)), so to
update, stop MyNVR and replace the folder.

For the scheduled task in
[Starting MyNVR with Windows](#starting-mynvr-with-windows), create the
action like this:

```powershell
$action = New-ScheduledTaskAction -Execute "C:\MyNVR\MyNVR.exe" -Argument "run" -WorkingDirectory "C:\MyNVR"
```

The first time MyNVR starts, Windows Firewall asks whether to allow
`MyNVRConsole.exe` and `go2rtc.exe`, and allowing them on private networks opens
their ports. MyNVR started by a scheduled task cannot ask, so add the rules
that `setup.ps1 -AddFirewallRules` adds from an elevated PowerShell:

```powershell
New-NetFirewallRule -DisplayName "MyNVR (TCP)" -Direction Inbound -Action Allow -Protocol TCP -LocalPort 8971,8554,8555 -Profile Private
New-NetFirewallRule -DisplayName "MyNVR (UDP)" -Direction Inbound -Action Allow -Protocol UDP -LocalPort 8555 -Profile Private
```

Frigate's [TRADEMARK.md](../TRADEMARK.md) does not allow distributing a
modified version of Frigate under its name or with its logo. That is why MyNVR
has its own name and logo.

## Limitations

- The System page shows no network bandwidth per camera. GPU usage comes from
  the Windows GPU performance counters, like in Task Manager, except for
  cameras with an NVIDIA preset, where it comes from NVML, which is untested on
  Windows.
- When Windows shuts down, MyNVR may be ended without finishing the
  recording segments it is writing. The icon of `MyNVR.exe` asks
  MyNVR to stop first and waits up to 30 seconds, but Windows may end the
  services sooner. Stop MyNVR first with `MyNVRConsole.exe stop` when you can.
- Only one MyNVR can run on a computer at a time.
