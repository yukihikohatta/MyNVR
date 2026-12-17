<#
.SYNOPSIS
Sets up this checkout to run MyNVR natively on Windows.

.DESCRIPTION
Creates the .venv virtual environment with Python 3.13, installs the Python
requirements, downloads ffmpeg, go2rtc and Node.js into windows\bin, prepares
the bundled detection models in windows\models and builds the web UI. Steps
whose result already exists are skipped, so the script can be run again after
an update: the Python requirements are installed again and the web UI is built
again when the checked out commit changed. Every download is checked against a
pinned SHA-256 hash, or against the checksum file its publisher releases with
it.

.PARAMETER Python
Python 3.13 interpreter used to create the virtual environment. By default the
py launcher is asked for 3.13, then python on PATH is tried.

.PARAMETER Force
Download and build everything again, even when it already exists.

.PARAMETER SkipWebBuild
Do not build the web UI, for example when web\dist was built elsewhere.

.PARAMETER AddFirewallRules
Allow the web UI (8971), RTSP restreams (8554) and WebRTC (8555) through the
Windows firewall on private networks. Needs an elevated PowerShell.

.EXAMPLE
powershell -ExecutionPolicy Bypass -File windows\setup.ps1
#>
[CmdletBinding()]
param(
    [string]$Python = "",
    [switch]$Force,
    [switch]$SkipWebBuild,
    [switch]$AddFirewallRules
)

$ErrorActionPreference = "Stop"
# Invoke-WebRequest is very slow while it draws a progress bar
$ProgressPreference = "SilentlyContinue"
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

$Repo = Split-Path -Parent $PSScriptRoot
$Bin = Join-Path $PSScriptRoot "bin"
$Models = Join-Path $PSScriptRoot "models"
$Venv = Join-Path $Repo ".venv"
$VenvPython = Join-Path $Venv "Scripts\python.exe"

$Go2rtcUrl = "https://github.com/AlexxIT/go2rtc/releases/download/v1.9.14/go2rtc_win64.zip"
$Go2rtcSha256 = "dd4167d75cb04abe618855b7c71f8658bd009f60c1a71835d134d2c11c939907"
$NodeUrl = "https://nodejs.org/dist/v24.23.0/node-v24.23.0-win-x64.zip"
$NodeSha256 = "7f8cb5585b380e593928948c25f94dedea987f5f5a8d51fbbf3b2a1511cc8772"
# the newest 8.1 build, verified against the checksums released with it
$FfmpegRelease = "https://github.com/BtbN/FFmpeg-Builds/releases/download/latest"
$FfmpegZip = "ffmpeg-n8.1-latest-win64-gpl-8.1.zip"

$CoralModels = "https://github.com/google-coral/test_data/raw/release-frogfish"
$CpuModelSha256 = "90bb33a634e041914cc1819aa5df99818e6c396c4d2db952c0fd7a9cffc4724f"
$EdgeTpuModelSha256 = "4a2be2bbb614e576d56dcb914fa52752bf0f13411512710d355d97faa1b35641"
$AudioModelUrl = "https://www.kaggle.com/api/v1/models/google/yamnet/tfLite/classification-tflite/1/download"
$AudioModelSha256 = "10c95ea3eb9a7bb4cb8bddf6feb023250381008177ac162ce169694d05c317de"
$SsdModelUrl = "http://download.tensorflow.org/models/object_detection/ssdlite_mobilenet_v2_coco_2018_05_09.tar.gz"
$SsdModelSha256 = "542445cce834dbfbb7df1991425d475e85a2d7ec68c60a4f262bb18aac10c8b2"
$CocoLabelsUrl = "https://github.com/openvinotoolkit/open_model_zoo/raw/master/data/dataset_classes/coco_91cl_bkgr.txt"
$CocoLabelsSha256 = "e428f6bc489647c67d776c41995a0b66e351bf850ebb11d21994164c9a2b5d44"

function Write-Step([string]$Message) {
    Write-Host "==> $Message" -ForegroundColor Cyan
}

function Write-Skip([string]$Message) {
    Write-Host "    $Message, skipping" -ForegroundColor DarkGray
}

function Write-Utf8File([string]$Path, [string[]]$Lines) {
    # Windows PowerShell writes a byte order mark, which Python does not expect
    [IO.File]::WriteAllLines($Path, $Lines, (New-Object Text.UTF8Encoding $false))
}

function New-WorkDirectory {
    # each download gets its own new, empty directory
    $path = Join-Path ([IO.Path]::GetTempPath()) ("frigate-setup-" + [Guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Path $path | Out-Null
    return $path
}

function Get-VerifiedFile([string]$Url, [string]$Directory, [string]$Sha256) {
    $name = [IO.Path]::GetFileName(([Uri]$Url).AbsolutePath)
    if ($name -eq "download" -or [string]::IsNullOrEmpty($name)) {
        $name = "download.bin"
    }
    $path = Join-Path $Directory $name
    Write-Host "    downloading $Url"
    Invoke-WebRequest -Uri $Url -OutFile $path -UseBasicParsing

    $actual = (Get-FileHash -Path $path -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actual -ne $Sha256.ToLowerInvariant()) {
        throw "SHA-256 of $Url is $actual, expected $Sha256"
    }

    return $path
}

function Expand-TarGz([string]$Archive, [string]$Destination) {
    # tar.exe ships with Windows 10 1803 and later. GNU tar from Git for Windows
    # may come first on PATH, and it reads "C:\..." as a remote host.
    $tar = Join-Path $env:SystemRoot "System32\tar.exe"
    if (-not (Test-Path $tar)) {
        throw "$tar was not found, Windows 10 1803 or later is required"
    }
    New-Item -ItemType Directory -Force -Path $Destination | Out-Null
    & $tar -xzf $Archive -C $Destination
    if ($LASTEXITCODE -ne 0) {
        throw "Unable to extract $Archive"
    }
}

# Windows PowerShell turns what a native program writes to stderr, such as pip
# and npm warnings, into errors that "Stop" would make fatal, so native programs
# run with "Continue" and are checked by their exit code.
function Invoke-Checked([string]$FilePath, [string[]]$Arguments) {
    $ErrorActionPreference = "Continue"
    & $FilePath @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "$FilePath $($Arguments -join ' ') failed with exit code $LASTEXITCODE"
    }
}

function Get-NativeOutput([string]$FilePath, [string[]]$Arguments) {
    $ErrorActionPreference = "Continue"
    $output = & $FilePath @Arguments 2>$null
    if ($LASTEXITCODE -ne 0 -or -not $output) {
        return $null
    }
    return ($output | Select-Object -Last 1).ToString().Trim()
}

function Find-Python {
    if ($Python) {
        return $Python
    }

    $launcher = Get-Command py.exe -ErrorAction SilentlyContinue
    if ($launcher) {
        $path = Get-NativeOutput $launcher.Source @("-3.13", "-c", "import sys; print(sys.executable)")
        if ($path) {
            return $path
        }
    }

    $python = Get-Command python.exe -ErrorAction SilentlyContinue
    if ($python) {
        $version = Get-NativeOutput $python.Source @("-c", "import sys; print('%d.%d' % sys.version_info[:2])")
        if ($version -eq "3.13") {
            return $python.Source
        }
    }

    throw "Python 3.13 was not found. Install it from https://www.python.org/downloads/windows/ or pass -Python"
}

function Install-PythonEnvironment {
    Write-Step "Python environment"
    if (-not (Get-Command git.exe -ErrorAction SilentlyContinue)) {
        throw "git is required to install the py3nvml requirement, install Git for Windows first"
    }

    if ((Test-Path $VenvPython) -and -not $Force) {
        Write-Skip "$Venv exists"
    } else {
        $interpreter = Find-Python
        $bits = Get-NativeOutput $interpreter @("-c", "import struct; print(struct.calcsize('P') * 8)")
        if ($bits -ne "64") {
            throw "$interpreter is a 32 bit Python, MyNVR needs the 64 bit build"
        }
        Write-Host "    creating $Venv with $interpreter"
        Invoke-Checked $interpreter @("-m", "venv", "--clear", $Venv)
    }

    Invoke-Checked $VenvPython @("-m", "pip", "install", "--upgrade", "pip")
    Invoke-Checked $VenvPython @("-m", "pip", "install", "-r", (Join-Path $PSScriptRoot "requirements-windows.txt"))
    Invoke-Checked $VenvPython @("-m", "pip", "install", "--no-deps", "-r", (Join-Path $PSScriptRoot "requirements-windows-nodeps.txt"))

    # lets "python -m frigate" and "python -m frigate_win.go2rtc_config" run
    # from anywhere
    $sitePackages = Get-NativeOutput $VenvPython @("-c", "import sysconfig; print(sysconfig.get_paths()['purelib'])")
    Write-Utf8File (Join-Path $sitePackages "frigate-windows.pth") @($Repo, $PSScriptRoot)
}

function Write-VersionFiles {
    Write-Step "Version"
    $version = (Select-String -Path (Join-Path $Repo "Makefile") -Pattern '^VERSION = (.+)$').Matches[0].Groups[1].Value.Trim()
    $commit = Get-NativeOutput "git.exe" @("-C", $Repo, "log", "-1", "--pretty=format:%h")
    if (-not $commit) {
        $commit = "windows"
    }

    $script:FrigateVersion = "$version-$commit"
    Write-Utf8File (Join-Path $Repo "frigate\version.py") @("VERSION = `"$script:FrigateVersion`"")
    Write-Utf8File (Join-Path $Repo "web\.env") @("VITE_GIT_COMMIT_HASH=$commit")
    Write-Host "    $script:FrigateVersion"
}

function Install-Ffmpeg {
    Write-Step "ffmpeg"
    $target = Join-Path $Bin "ffmpeg"
    if ((Test-Path (Join-Path $target "bin\ffmpeg.exe")) -and -not $Force) {
        Write-Skip "$target exists"
        return
    }

    $work = New-WorkDirectory
    try {
        $checksums = Join-Path $work "checksums.sha256"
        Invoke-WebRequest -Uri "$FfmpegRelease/checksums.sha256" -OutFile $checksums -UseBasicParsing
        $line = Get-Content $checksums | Where-Object { $_ -match "\s\*?$([Regex]::Escape($FfmpegZip))$" } | Select-Object -First 1
        if (-not $line) {
            throw "$FfmpegZip is not listed in the ffmpeg release checksums"
        }

        $zip = Get-VerifiedFile "$FfmpegRelease/$FfmpegZip" $work ($line -split "\s+")[0]
        Expand-Archive -Path $zip -DestinationPath (Join-Path $work "x")
        $build = Get-ChildItem (Join-Path $work "x") -Directory | Select-Object -First 1

        if (Test-Path $target) {
            Remove-Item -Recurse -Force $target
        }
        New-Item -ItemType Directory -Force -Path (Join-Path $target "bin") | Out-Null
        Copy-Item (Join-Path $build.FullName "bin\ffmpeg.exe"), (Join-Path $build.FullName "bin\ffprobe.exe") (Join-Path $target "bin")
        Copy-Item (Join-Path $build.FullName "LICENSE.txt") $target
    } finally {
        Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
    }
}

function Install-Go2rtc {
    Write-Step "go2rtc"
    $target = Join-Path $Bin "go2rtc"
    if ((Test-Path (Join-Path $target "go2rtc.exe")) -and -not $Force) {
        Write-Skip "$target exists"
        return
    }

    $work = New-WorkDirectory
    try {
        $zip = Get-VerifiedFile $Go2rtcUrl $work $Go2rtcSha256
        Expand-Archive -Path $zip -DestinationPath (Join-Path $work "x")
        New-Item -ItemType Directory -Force -Path $target | Out-Null
        Copy-Item (Join-Path $work "x\go2rtc.exe") $target -Force
    } finally {
        Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
    }
}

function Install-Node {
    Write-Step "Node.js (only used to build the web UI)"
    $target = Join-Path $Bin "node"
    if ((Test-Path (Join-Path $target "node.exe")) -and -not $Force) {
        Write-Skip "$target exists"
        return
    }

    $work = New-WorkDirectory
    try {
        $zip = Get-VerifiedFile $NodeUrl $work $NodeSha256
        Expand-Archive -Path $zip -DestinationPath (Join-Path $work "x")
        $build = Get-ChildItem (Join-Path $work "x") -Directory | Select-Object -First 1

        if (Test-Path $target) {
            Remove-Item -Recurse -Force $target
        }
        Move-Item $build.FullName $target
    } finally {
        Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
    }
}

function Install-Models {
    Write-Step "Models"
    New-Item -ItemType Directory -Force -Path $Models | Out-Null
    Copy-Item (Join-Path $Repo "labelmap.txt"), (Join-Path $Repo "audio-labelmap.txt") $Models -Force

    $tflite = @(
        @{ Name = "cpu_model.tflite"; Url = "$CoralModels/ssdlite_mobiledet_coco_qat_postprocess.tflite"; Sha256 = $CpuModelSha256 },
        @{ Name = "edgetpu_model.tflite"; Url = "$CoralModels/ssdlite_mobiledet_coco_qat_postprocess_edgetpu.tflite"; Sha256 = $EdgeTpuModelSha256 }
    )
    foreach ($model in $tflite) {
        $target = Join-Path $Models $model.Name
        if ((Test-Path $target) -and -not $Force) {
            Write-Skip "$($model.Name) exists"
            continue
        }

        $work = New-WorkDirectory
        try {
            $file = Get-VerifiedFile $model.Url $work $model.Sha256
            Move-Item $file $target -Force
        } finally {
            Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
        }
    }

    $audio = Join-Path $Models "cpu_audio_model.tflite"
    if ((Test-Path $audio) -and -not $Force) {
        Write-Skip "cpu_audio_model.tflite exists"
    } else {
        $work = New-WorkDirectory
        try {
            $archive = Join-Path $work "yamnet.tar.gz"
            Write-Host "    downloading $AudioModelUrl"
            Invoke-WebRequest -Uri $AudioModelUrl -OutFile $archive -UseBasicParsing
            Expand-TarGz $archive (Join-Path $work "x")
            $model = Join-Path $work "x\1.tflite"
            $actual = (Get-FileHash -Path $model -Algorithm SHA256).Hash.ToLowerInvariant()
            if ($actual -ne $AudioModelSha256) {
                throw "SHA-256 of the YAMNet model is $actual, expected $AudioModelSha256"
            }
            Move-Item $model $audio -Force
        } finally {
            Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
        }
    }

    Install-OpenVinoModel
}

function Install-OpenVinoModel {
    $target = Join-Path $Models "openvino-model"
    if ((Test-Path (Join-Path $target "ssdlite_mobilenet_v2.xml")) -and -not $Force) {
        Write-Skip "openvino-model exists"
        return
    }

    $work = New-WorkDirectory
    # the converter is kept apart from the downloaded files
    $scripts = New-WorkDirectory
    try {
        New-Item -ItemType Directory -Force -Path $target | Out-Null
        $archive = Get-VerifiedFile $SsdModelUrl $work $SsdModelSha256
        $models = Join-Path $work "models"
        Expand-TarGz $archive $models

        # the Docker build converts the model with this script, which expects
        # it under /models
        $converter = Join-Path $scripts "build_ov_model.py"
        $forward = { param($path) $path.Replace("\", "/") }
        $script = Get-Content -Raw (Join-Path $Repo "docker\main\build_ov_model.py")
        $script = $script.Replace('"/models/ssdlite_mobilenet_v2_coco_2018_05_09"', ('r"' + (& $forward (Join-Path $models "ssdlite_mobilenet_v2_coco_2018_05_09")) + '"'))
        $script = $script.Replace('"/models/ssdlite_mobilenet_v2.xml"', ('r"' + (& $forward (Join-Path $target "ssdlite_mobilenet_v2.xml")) + '"'))
        if ($script.Contains('"/models/')) {
            throw "docker\main\build_ov_model.py changed, update its paths in setup.ps1"
        }
        Write-Utf8File $converter @($script)
        Write-Host "    converting the SSDLite MobileNet v2 model to OpenVINO IR"
        Invoke-Checked $VenvPython @("-I", $converter)

        $labels = Get-VerifiedFile $CocoLabelsUrl $work $CocoLabelsSha256
        # as in the Docker build, trucks are reported as cars
        $text = (Get-Content -Raw $labels).Replace("truck", "car")
        [IO.File]::WriteAllText((Join-Path $target "coco_91cl_bkgr.txt"), $text, (New-Object Text.UTF8Encoding $false))
    } finally {
        Remove-Item -Recurse -Force $work, $scripts -ErrorAction SilentlyContinue
    }
}

function Build-WebUi {
    Write-Step "Web UI"
    $web = Join-Path $Repo "web"
    # the version the UI was built for, kept outside web\dist which is served
    $stamp = Join-Path $Bin "web-ui-version.txt"
    $built = if (Test-Path $stamp) { "$(Get-Content $stamp -Raw)".Trim() } else { "" }
    if ((Test-Path (Join-Path $web "dist\index.html")) -and $built -eq $script:FrigateVersion -and -not $Force) {
        Write-Skip "web\dist was built for $built"
        return
    }

    $node = Join-Path $Bin "node"
    $env:Path = "$node;$env:Path"
    Push-Location $web
    try {
        Invoke-Checked (Join-Path $node "npm.cmd") @("ci")
        Invoke-Checked (Join-Path $node "npm.cmd") @("run", "build")
    } finally {
        Pop-Location
    }

    # the same post processing as the Docker build
    $workers = Join-Path $web "dist\BASE_PATH\monacoeditorwork"
    if (Test-Path $workers) {
        Move-Item (Join-Path $workers "*") (Join-Path $web "dist\assets") -Force
        Remove-Item -Recurse -Force (Join-Path $web "dist\BASE_PATH")
    }

    Write-Utf8File $stamp @($script:FrigateVersion)
}

function Add-FirewallRules {
    Write-Step "Firewall rules"
    $principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw "Adding firewall rules needs an elevated PowerShell"
    }

    $rules = @(
        @{ Name = "MyNVR web UI"; Protocol = "TCP"; Port = 8971 },
        @{ Name = "MyNVR RTSP restream"; Protocol = "TCP"; Port = 8554 },
        @{ Name = "MyNVR WebRTC (TCP)"; Protocol = "TCP"; Port = 8555 },
        @{ Name = "MyNVR WebRTC (UDP)"; Protocol = "UDP"; Port = 8555 }
    )
    foreach ($rule in $rules) {
        if (Get-NetFirewallRule -DisplayName $rule.Name -ErrorAction SilentlyContinue) {
            Write-Skip "$($rule.Name) exists"
            continue
        }

        New-NetFirewallRule -DisplayName $rule.Name -Direction Inbound -Action Allow `
            -Protocol $rule.Protocol -LocalPort $rule.Port -Profile Private | Out-Null
        Write-Host "    allowed $($rule.Protocol) $($rule.Port) on private networks"
    }
}

Install-PythonEnvironment
Write-VersionFiles
Install-Ffmpeg
Install-Go2rtc
Install-Models

if ($SkipWebBuild) {
    Write-Step "Web UI"
    Write-Skip "-SkipWebBuild was given"
} else {
    Install-Node
    Build-WebUi
}

if ($AddFirewallRules) {
    Add-FirewallRules
}

Write-Host ""
Write-Host "MyNVR is set up. Build its programs with Rust (https://rustup.rs):" -ForegroundColor Green
Write-Host "    cargo build --release --manifest-path windows\mynvr\Cargo.toml"
Write-Host "Then start it with:"
Write-Host "    windows\mynvr\target\release\MyNVRConsole.exe"
Write-Host "Then open https://localhost:8971 and sign in as admin with the password"
Write-Host "printed in the MyNVR log. See windows\README.md for details."
