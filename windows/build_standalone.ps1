<#
.SYNOPSIS
Builds a standalone MyNVR for Windows: a folder with MyNVR.exe that runs on
computers without Python, Git or this checkout.

.DESCRIPTION
Copies the Python that .venv was created with, the packages installed in .venv,
MyNVR and its Windows runtime, ffmpeg, go2rtc, the bundled detection models
and the built web UI into the MyNVR folder of the output directory. Then it
compiles the Python files and builds MyNVR.exe, which runs MyNVR in the
background with an icon next to the clock, and MyNVRConsole.exe, which runs it
in a console, from the Rust crate in windows\mynvr. The licenses of the
libraries in the programs and the web UI go into the licenses folder. An earlier
build in the output directory is replaced.

The folder is meant to be passed on, so the script keeps the paths of this
computer, which often have the name of the account in them, out of it. It stops
when a file in the folder has one anyway.

Run windows\setup.ps1 first: this script uses what it set up and downloads
nothing.

.PARAMETER Output
The directory to build the MyNVR folder in. Default: dist in the checkout.

.PARAMETER Zip
Also pack the folder into MyNVR-<version>-windows-x64.zip in the output
directory.

.EXAMPLE
powershell -ExecutionPolicy Bypass -File windows\build_standalone.ps1 -Zip
#>
[CmdletBinding()]
param(
    [string]$Output = "",
    [switch]$Zip
)

$ErrorActionPreference = "Stop"

$Repo = Split-Path -Parent $PSScriptRoot
$Bin = Join-Path $PSScriptRoot "bin"
$Venv = Join-Path $Repo ".venv"
$SitePackages = Join-Path $Venv "Lib\site-packages"
if (-not $Output) {
    $Output = Join-Path $Repo "dist"
}
$Output = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Output)
$Folder = Join-Path $Output "MyNVR"
$FolderPython = Join-Path $Folder "python"
$FolderApp = Join-Path $Folder "app"
# the tools of Windows, not the ones that Git for Windows may put first on PATH
$Robocopy = Join-Path $env:SystemRoot "System32\robocopy.exe"
$Tar = Join-Path $env:SystemRoot "System32\tar.exe"
# the longest path Windows allows unless long paths are enabled
$MaxPath = 259

function Write-Step([string]$Message) {
    Write-Host "==> $Message" -ForegroundColor Cyan
}

function Write-Utf8File([string]$Path, [string[]]$Lines) {
    # Windows PowerShell writes a byte order mark, which Python does not expect
    [IO.File]::WriteAllLines($Path, $Lines, (New-Object Text.UTF8Encoding $false))
}

function New-WorkDirectory {
    $path = Join-Path ([IO.Path]::GetTempPath()) ("frigate-build-" + [Guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Path $path | Out-Null
    return $path
}

# Windows PowerShell turns what a native program writes to stderr into errors
# that "Stop" would make fatal, so native programs run with "Continue" and are
# checked by their exit code.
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

function Invoke-Robocopy([string]$Source, [string]$Destination, [string[]]$Options) {
    $ErrorActionPreference = "Continue"
    # /R and /W give up on a locked file after two tries instead of a million,
    # the other options leave only errors in the output
    & $Robocopy $Source $Destination @Options /R:2 /W:1 /NP /NJH /NJS /NDL /NFL /NC /NS |
        Where-Object { $_.Trim() } | ForEach-Object { Write-Host "    $_" }
    # exit codes below 8 mean success
    if ($LASTEXITCODE -ge 8) {
        throw "Copying $Source to $Destination failed, robocopy exit code $LASTEXITCODE"
    }
}

function Get-Match([string]$Path, [string]$Pattern) {
    $match = Select-String -LiteralPath $Path -Pattern $Pattern | Select-Object -First 1
    if ($match) {
        return $match.Matches[0].Groups[1].Value.Trim()
    }
    return $null
}

function Get-Cargo {
    $cargo = Get-Command cargo -ErrorAction SilentlyContinue
    $cargo = if ($cargo) { $cargo.Source } else { Join-Path $env:USERPROFILE ".cargo\bin\cargo.exe" }
    if (-not (Test-Path -LiteralPath $cargo)) {
        throw "cargo was not found. Install Rust from https://rustup.rs"
    }
    return $cargo
}

function Test-Setup {
    Write-Step "Setup"
    $required = [ordered]@{
        "The .venv virtual environment" = (Join-Path $Venv "pyvenv.cfg")
        "frigate\version.py" = (Join-Path $Repo "frigate\version.py")
        "The web UI" = (Join-Path $Repo "web\dist\index.html")
        "ffmpeg" = (Join-Path $Bin "ffmpeg\bin\ffmpeg.exe")
        "go2rtc" = (Join-Path $Bin "go2rtc\go2rtc.exe")
        "The detection models" = (Join-Path $PSScriptRoot "models\cpu_model.tflite")
    }
    foreach ($item in $required.GetEnumerator()) {
        if (-not (Test-Path -LiteralPath $item.Value)) {
            throw "$($item.Key) was not found at $($item.Value). Run windows\setup.ps1 first."
        }
    }
    # setup.ps1 only installs them again when it also builds the web UI again
    if (-not (Test-Path (Join-Path $Repo "web\node_modules\.package-lock.json"))) {
        throw "web\node_modules was not found, which has the licenses of the libraries in the web UI. Run 'npm ci' in web, for example with windows\bin\node\npm.cmd."
    }

    $script:Version = Get-Match (Join-Path $Repo "frigate\version.py") '^VERSION = "(.+)"$'
    if (-not $script:Version) {
        throw "frigate\version.py has no version. Run windows\setup.ps1 again."
    }
    $base = Get-Match (Join-Path $Repo "Makefile") '^VERSION = (.+)$'
    $commit = Get-NativeOutput "git.exe" @("-C", $Repo, "log", "-1", "--pretty=format:%h")
    if ($commit -and $script:Version -ne "$base-$commit") {
        throw "frigate\version.py is for $script:Version, but the checkout is at $commit. Run windows\setup.ps1 again, which also builds the web UI for it."
    }

    $stamp = Join-Path $Bin "web-ui-version.txt"
    $built = if (Test-Path $stamp) { "$(Get-Content $stamp -Raw)".Trim() } else { "" }
    if ($built -ne $script:Version) {
        Write-Warning "web\dist was not built by setup.ps1 for $script:Version and may be out of date"
    }

    $config = Join-Path $Venv "pyvenv.cfg"
    $script:PythonHome = Get-Match $config '^home\s*=\s*(.+)$'
    $venvVersion = Get-Match $config '^version\s*=\s*(.+)$'
    if (-not $script:PythonHome) {
        throw "$config names no Python. Run windows\setup.ps1 again."
    }
    $basePython = Join-Path $script:PythonHome "python.exe"
    if (-not (Test-Path -LiteralPath $basePython) -or -not (Test-Path (Join-Path $script:PythonHome "Lib\os.py"))) {
        throw "The Python that .venv was created with is not at $script:PythonHome anymore. Run windows\setup.ps1 again."
    }
    $script:PythonVersion = Get-NativeOutput $basePython @("-I", "-c", "import sys; print('%d.%d.%d' % sys.version_info[:3])")
    if ($venvVersion -and $script:PythonVersion -ne $venvVersion) {
        throw ".venv was created with Python $venvVersion, but $basePython is $script:PythonVersion now. Run windows\setup.ps1 again."
    }
    $parts = $script:PythonVersion.Split(".")
    $script:PythonTag = "$($parts[0])$($parts[1])"

    Write-Host "    MyNVR $script:Version, Python $script:PythonVersion from $script:PythonHome"
}

function Test-PathLength {
    # The longest path in the folder is a file of a Python package, often the
    # .pyc file of a module: __pycache__\<name>.cpython-313.pyc next to
    # <name>.py is 25 characters longer
    $pyc = "__pycache__\".Length + ".cpython-$script:PythonTag".Length + 1
    $skip = Join-Path $SitePackages "tensorflow\include"
    $longest = 0
    foreach ($file in Get-ChildItem -LiteralPath $SitePackages -Recurse -File -Force) {
        if ($file.DirectoryName.EndsWith("\__pycache__") -or $file.FullName.StartsWith("$skip\")) {
            continue
        }
        $length = $file.FullName.Length - $SitePackages.Length
        if ($file.Extension -eq ".py") {
            $length += $pyc
        }
        $longest = [Math]::Max($longest, $length)
    }

    $length = (Join-Path $FolderPython "Lib\site-packages").Length + $longest
    if ($length -gt $MaxPath) {
        throw "Paths in $Folder would be up to $length characters long, Windows allows $MaxPath unless long paths are enabled. Pass a shorter -Output, such as C:\MyNVRBuild."
    }
}

function Remove-EarlierBuild {
    # Removing files that a running MyNVR uses would leave it, and this
    # build, broken
    $running = @(Get-CimInstance Win32_Process | Where-Object {
        $_.ExecutablePath -and $_.ExecutablePath.StartsWith("$Folder\", [StringComparison]::OrdinalIgnoreCase)
    })
    if ($running) {
        throw "MyNVR runs from the earlier build in $Folder ($(($running.Name | Sort-Object -Unique) -join ', ')). Stop it and try again."
    }

    Write-Host "    removing the earlier build"
    $empty = New-WorkDirectory
    try {
        # Mirroring an empty directory also removes paths too long for
        # Remove-Item. Robocopy lists every file it removes this way, so its
        # output is only shown for the files it could not remove.
        $output = & $Robocopy $empty $Folder /MIR /MT:16 /R:2 /W:1 /NP /NJH /NJS /NDL /NFL /NC /NS
        $exitCode = $LASTEXITCODE
    } finally {
        Remove-Item -LiteralPath $empty
    }

    # A file that robocopy cannot remove, such as one that another program has
    # open, does not change its exit code
    if (Get-ChildItem -LiteralPath $Folder -Force | Select-Object -First 1) {
        $errors = $output | Select-String "ERROR" -Context 0, 1 | Select-Object -First 5 | ForEach-Object {
            # without the time robocopy puts first
            $_.Line -replace "^.*?ERROR", "    ERROR"
            "    $($_.Context.PostContext)"
        }
        throw ((@("Unable to remove the earlier build in $Folder (robocopy exit code $exitCode). Close the programs that use files in it and try again.") + $errors) -join "`n")
    }
}

function Clear-Folder {
    Write-Step "Folder"
    if (Test-Path -LiteralPath $Folder) {
        $earlier = (Test-Path (Join-Path $FolderPython "python.exe")) -and (Test-Path (Join-Path $FolderApp "frigate"))
        if ($earlier) {
            Remove-EarlierBuild
        } elseif (Get-ChildItem -LiteralPath $Folder -Force | Select-Object -First 1) {
            throw "$Folder is not empty and not an earlier build. Remove it or pass another -Output."
        }
    }

    New-Item -ItemType Directory -Force -Path $FolderPython, $FolderApp | Out-Null
    Write-Host "    $Folder"
}

function Copy-Python {
    Write-Step "Python $script:PythonVersion"
    $files = @("python.exe", "pythonw.exe", "python3.dll", "python$script:PythonTag.dll", "vcruntime140.dll", "vcruntime140_1.dll", "LICENSE.txt")
    Invoke-Robocopy $script:PythonHome $FolderPython $files
    foreach ($file in $files) {
        if (-not (Test-Path (Join-Path $FolderPython $file))) {
            throw "$file was not found in $script:PythonHome"
        }
    }

    # without tkinter, IDLE and the tests of Python
    Invoke-Robocopy (Join-Path $script:PythonHome "DLLs") (Join-Path $FolderPython "DLLs") @("/E", "/XF", "_tkinter.pyd", "tcl*.dll", "tk*.dll")
    $lib = Join-Path $script:PythonHome "Lib"
    $skip = "site-packages", "test", "idlelib", "tkinter", "turtledemo" | ForEach-Object { Join-Path $lib $_ }
    Invoke-Robocopy $lib (Join-Path $FolderPython "Lib") (@("/E", "/MT:16", "/XD", "__pycache__") + $skip)
}

function Copy-Packages {
    Write-Step "Python packages"
    $target = Join-Path $FolderPython "Lib\site-packages"
    # The .pyc files are compiled again later. tensorflow\include only has the
    # C++ headers for building TensorFlow extensions.
    Invoke-Robocopy $SitePackages $target @("/E", "/MT:16", "/XD", "__pycache__", (Join-Path $SitePackages "tensorflow\include"), "/XF", "frigate-windows.pth")
    # lets Python import frigate and frigate_win from the app folder, like the
    # file of the same name in .venv does from the checkout
    Write-Utf8File (Join-Path $target "frigate-windows.pth") @("..\..\..\app", "..\..\..\app\windows")
}

function Copy-MyNVR {
    Write-Step "MyNVR"
    # the folders of the checkout that MyNVR and frigate_win use, under the
    # same paths, which frigate.const finds relative to the frigate package
    Invoke-Robocopy (Join-Path $Repo "frigate") (Join-Path $FolderApp "frigate") @("/E", "/MT:16", "/XD", "__pycache__", (Join-Path $Repo "frigate\test"))
    foreach ($part in "migrations", "web\dist", "windows\frigate_win", "windows\bin\ffmpeg", "windows\bin\go2rtc", "windows\models") {
        Invoke-Robocopy (Join-Path $Repo $part) (Join-Path $FolderApp $part) @("/E", "/MT:16", "/XD", "__pycache__")
    }

    Copy-Item (Join-Path $PSScriptRoot "README.md") (Join-Path $FolderApp "windows\README.md")
    Copy-Item (Join-Path $PSScriptRoot "standalone\README.txt") (Join-Path $Folder "README.txt")
    Copy-Item (Join-Path $Repo "LICENSE") (Join-Path $Folder "LICENSE.txt")
}

function Build-Launchers {
    Write-Step "MyNVR.exe and MyNVRConsole.exe"
    # Both are built from the Rust crate in windows\mynvr. MyNVR.exe has no
    # console and shows an icon next to the clock, MyNVRConsole.exe runs MyNVR
    # in a console. They start the Python in the folder for MyNVR's core.
    $manifest = Join-Path $PSScriptRoot "mynvr\Cargo.toml"

    # The programs name the source files of the libraries in their error
    # messages, which are in the user profile. rustc replaces the start of these
    # paths, and uses the last option that matches.
    $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE ".cargo" }
    $remap = "$($env:USERPROFILE)=user", "$Repo=mynvr", "$cargoHome=cargo" | ForEach-Object { "--remap-path-prefix=$_" }
    # Unlike RUSTFLAGS, CARGO_ENCODED_RUSTFLAGS can have paths with spaces. Cargo
    # only uses one of them, so the flags that are already set go in there too.
    $separator = [string][char]0x1f
    $encoded = $env:CARGO_ENCODED_RUSTFLAGS
    $flags = if ($encoded) { $encoded.Split([char]0x1f) } else { "$env:RUSTFLAGS".Split(" ") | Where-Object { $_ } }
    $env:CARGO_ENCODED_RUSTFLAGS = (@($flags) + $remap | Where-Object { $_ }) -join $separator
    try {
        Invoke-Checked (Get-Cargo) @("build", "--release", "--locked", "--manifest-path", $manifest)
    } finally {
        # $null removes the variable
        $env:CARGO_ENCODED_RUSTFLAGS = $encoded
    }

    foreach ($name in "MyNVR.exe", "MyNVRConsole.exe") {
        Copy-Item (Join-Path $PSScriptRoot "mynvr\target\release\$name") (Join-Path $Folder $name)
    }
}

function Add-Licenses {
    Write-Step "Licenses"
    # With the Python of .venv, because the one in the folder would leave .pyc
    # files with the path of this build that Build-Bytecode does not replace
    Invoke-Checked (Join-Path $Venv "Scripts\python.exe") @("-I", (Join-Path $PSScriptRoot "standalone\licenses.py"), $Folder, (Get-Cargo))
}

function Build-Bytecode {
    Write-Step "Compiling the Python files"
    # Hash based .pyc files stay valid when copying or unzipping the folder
    # changes the modification times that the default .pyc files compare. -s
    # keeps the path of this build out of them. The syntax warnings would be
    # about the code of some packages, such as escape sequences in strings.
    # -B keeps Python from writing .pyc files for the modules it starts with:
    # these have the path of this build, and compileall skips them as up to date.
    $ErrorActionPreference = "Continue"
    & (Join-Path $FolderPython "python.exe") -B -I -W ignore::SyntaxWarning -m compileall -q -j 0 --invalidation-mode checked-hash -s $Folder (Join-Path $FolderPython "Lib") $FolderApp
    if ($LASTEXITCODE -ne 0) {
        # files that are not Python 3, which some packages ship as templates
        # or examples, cannot be imported anyway
        Write-Host "    the files above were not compiled"
    }
}

function Test-Folder {
    Write-Step "Checking that MyNVR loads from the folder"
    # -I keeps the checkout, PYTHONPATH and the working directory out of
    # sys.path
    $check = @'
import importlib, os, sys
root = os.path.normcase(sys.argv[1]) + os.sep
for name in sys.argv[2:]:
    path = os.path.normcase(importlib.import_module(name).__file__)
    if not path.startswith(root):
        sys.exit(name + ' was loaded from ' + path)
print('    loaded ' + ', '.join(sys.argv[2:]))
'@
    $modules = @("frigate.app", "frigate_win.go2rtc_config", "numpy", "cv2", "openvino", "onnxruntime", "ai_edge_litert.interpreter", "win32api")
    Invoke-Checked (Join-Path $FolderPython "python.exe") (@("-B", "-I", "-c", $check, $Folder) + $modules)
}

function Test-BuildPaths {
    Write-Step "Searching the folder for paths of this computer"
    $script = Join-Path $PSScriptRoot "standalone\check_paths.py"
    Invoke-Checked (Join-Path $Venv "Scripts\python.exe") @("-I", $script, $Folder, $env:USERPROFILE, $Repo, $Folder)
}

function New-Zip {
    Write-Step "Zip file"
    $path = Join-Path $Output "MyNVR-$script:Version-windows-x64.zip"
    if (Test-Path -LiteralPath $path) {
        Remove-Item -LiteralPath $path
    }
    # tar.exe writes a zip file when the name ends with .zip
    Invoke-Checked $Tar @("-a", "-c", "-f", $path, "-C", $Output, "MyNVR")
    Write-Host ("    {0}, {1:N1} GB" -f $path, ((Get-Item -LiteralPath $path).Length / 1GB))
}

Test-Setup
Test-PathLength
Clear-Folder
Copy-Python
Copy-Packages
Copy-MyNVR
Build-Launchers
Add-Licenses
Build-Bytecode
Test-Folder
Test-BuildPaths

if ($Zip) {
    New-Zip
}

$size = (Get-ChildItem -LiteralPath $Folder -Recurse -File -Force | Measure-Object -Property Length -Sum).Sum
Write-Host ""
Write-Host ("MyNVR {0} is in {1}, {2:N1} GB. Start it with:" -f $script:Version, $Folder, ($size / 1GB)) -ForegroundColor Green
Write-Host "    $(Join-Path $Folder 'MyNVR.exe')"
Write-Host "The folder runs on other computers with 64 bit Windows 10 or 11 as well. See"
Write-Host "README.txt in it."
