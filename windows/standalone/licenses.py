"""Writes the licenses folder of the standalone MyNVR.

MyNVR.exe, go2rtc.exe and the web UI are built from many libraries, and most of
their licenses ask to pass on the text of the license with the program. This
script collects the texts from the crates and npm packages that were used for
the build. licenses.toml has the ones that do not come with the software, such
as those of the libraries in go2rtc.exe. The script fails when it finds no text
for something, so that a new library does not go unnoticed.
"""

import argparse
import json
import re
import shutil
import subprocess
import sys
import textwrap
import tomllib
from dataclasses import dataclass
from fnmatch import fnmatchcase
from importlib.metadata import distributions
from pathlib import Path

WINDOWS = Path(__file__).resolve().parents[1]
CRATE = WINDOWS / "mynvr" / "Cargo.toml"
NODE_MODULES = WINDOWS.parent / "web" / "node_modules"
STORED_FILE = Path(__file__).with_name("licenses.toml")
STORED_LICENSES = tomllib.loads(STORED_FILE.read_text(encoding="utf-8"))["license"]

# files such as LICENSE-MIT, COPYING and ThirdPartyNotices.txt, but not the
# source code of a copyright icon
LICENSE_FILE = re.compile(r"licen[cs]e|copying|copyright|notice|patents", re.IGNORECASE)
CODE_SUFFIXES = {".cjs", ".js", ".json", ".map", ".mjs", ".py", ".pyc", ".rs", ".ts"}

# setup.ps1 downloads ffmpeg from BtbN/FFmpeg-Builds, which has moved here
FFMPEG_BUILDS = "https://github.com/FFmpeg-Builds/FFmpeg-Builds"


@dataclass
class Part:
    """Something in the folder with a license of its own."""

    kind: str
    name: str
    version: str
    license: str
    texts: list[str]

    @property
    def title(self) -> str:
        """Return the name with the version, if it has one."""
        return f"{self.name} {self.version}".strip()


def run(*command: str | Path) -> str:
    """Return the output of a program."""
    return subprocess.run(
        command, stdout=subprocess.PIPE, encoding="utf-8", check=True
    ).stdout


def is_license_file(path: Path) -> bool:
    """Tell by its name whether a file has license texts."""
    return (
        LICENSE_FILE.search(path.name) is not None
        and path.suffix.lower() not in CODE_SUFFIXES
    )


def license_texts(folder: Path) -> list[str]:
    """Return the license texts in the folder of a library.

    The ones in subfolders are for code that the library has from others.
    """
    files: list[Path] = []
    for root, folders, names in folder.walk():
        if "node_modules" in folders:
            # these are libraries of their own
            folders.remove("node_modules")
        files += filter(is_license_file, (root / name for name in names))
    return [
        file.read_text(encoding="utf-8-sig", errors="replace") for file in sorted(files)
    ]


def stored_texts(kind: str, name: str) -> list[str]:
    """Return the license texts for something from licenses.toml."""
    return [
        entry["text"]
        for entry in STORED_LICENSES
        if any(fnmatchcase(f"{kind} {name}", pattern) for pattern in entry["for"])
    ]


def rust_libraries(cargo: Path) -> list[Part]:
    """Return the libraries in MyNVR.exe and MyNVRConsole.exe."""
    options = ("--locked", "--manifest-path", CRATE)
    # lists the libraries that end up in the programs, but not where they are
    tree = run(
        cargo,
        "tree",
        *options,
        "--edges=normal,no-proc-macro",
        "--prefix=none",
        "--format={p}",
    )
    metadata = run(
        cargo,
        "metadata",
        *options,
        "--format-version=1",
        "--filter-platform=x86_64-pc-windows-msvc",
    )
    packages = {
        (package["name"], f"v{package['version']}"): package
        for package in json.loads(metadata)["packages"]
    }

    parts = []
    # the lines are like "log v0.4.29", some have more after the version
    for name, version in sorted({tuple(x.split()[:2]) for x in tree.splitlines()}):
        if name == "mynvr":
            continue
        package = packages[name, version]
        texts = license_texts(Path(package["manifest_path"]).parent)
        parts.append(
            Part(
                "rust",
                name,
                package["version"],
                package["license"] or "",
                texts or stored_texts("rust", name),
            )
        )
    return parts


def go_libraries(program: Path) -> list[Part]:
    """Return the libraries that Go has listed in a program it built."""
    # the list is plain text among the other bytes
    data = program.read_bytes().decode("latin-1")
    go = re.search(r"\xff Go buildinf:.{19}go([\d.]+)", data, re.DOTALL)
    modules = re.findall(r"\n(?:mod|dep|=>)\t(\S+)\t(v\S+)", data)
    if not go or not modules:
        sys.exit(f"{program} does not list its libraries")
    # the program has the list twice
    libraries = [*dict.fromkeys(modules), ("std", go[1])]
    return [
        Part("go", name, version, "", stored_texts("go", name))
        for name, version in libraries
    ]


def web_packages() -> list[Part]:
    """Return the npm packages that the web UI is built with."""
    lock = json.loads((NODE_MODULES / ".package-lock.json").read_text(encoding="utf-8"))
    parts = []
    for path, entry in lock["packages"].items():
        # Vite is only needed for the build, but adds some code of its own
        if entry.get("dev") and path != "node_modules/vite":
            continue
        folder = NODE_MODULES.parent / path
        package = json.loads((folder / "package.json").read_text(encoding="utf-8"))
        name = package["name"]
        parts.append(
            Part(
                "npm",
                name,
                package["version"],
                str(package.get("license", "")),
                license_texts(folder) or stored_texts("npm", name),
            )
        )
    return sorted(parts, key=lambda part: part.title)


def python_packages(site_packages: Path) -> list[Part]:
    """Return the Python packages without their license text in the folder."""
    parts = []
    for package in distributions(path=[str(site_packages)]):
        name = package.metadata["Name"]
        texts = stored_texts("python", name)
        files = (site_packages / file for file in package.files or [])
        if texts or not any(is_license_file(x) and x.is_file() for x in files):
            parts.append(Part("python", name, package.version, "", texts))
    return sorted(parts, key=lambda part: part.title.lower())


def files_in(folder: Path, kind: str) -> list[Part]:
    """Return the files in a folder, such as the fonts or the models."""
    names = sorted(
        file.relative_to(folder).as_posix()
        for file in folder.rglob("*")
        if file.is_file()
    )
    return [Part(kind, name, "", "", stored_texts(kind, name)) for name in names]


def write_texts(path: Path, introduction: str, parts: list[Part]) -> None:
    """Write a list of parts and their license texts, each text only once."""
    missing = [f"{part.kind} {part.title}" for part in parts if not part.texts]
    if missing:
        sys.exit(
            f"No license text was found for {', '.join(missing)}. Add it to "
            f"{STORED_FILE}"
        )

    titles: dict[str, list[str]] = {}
    texts: dict[str, str] = {}
    for part in parts:
        for text in part.texts:
            # the same text often only has its line breaks in other places
            key = " ".join(text.split())
            texts.setdefault(key, text)
            titles.setdefault(key, []).append(part.title)

    width = max(len(part.title) for part in parts) + 2
    lines = [introduction, ""]
    lines += [f"{part.title:{width}}{part.license}".rstrip() for part in parts]
    for key, text in texts.items():
        names = ", ".join(dict.fromkeys(titles[key]))
        names = textwrap.fill(names, 79, break_long_words=False, break_on_hyphens=False)
        lines += ["", "", "=" * 79, names, "=" * 79, "", text.strip("\r\n")]
    path.write_text("\n".join(lines) + "\n", encoding="utf-8", newline="\r\n")
    print(f"    {path.name}: {len(parts)} entries, {len(texts)} texts")


def write_ffmpeg_source(path: Path, ffmpeg: Path) -> None:
    """Write where the source code of ffmpeg is, which the GPL asks for."""
    version = run(ffmpeg, "-version").split()[2]
    # such as n8.1.4-4-g49be4137df-20261207: the commit, or only the tag before
    # it, and the day of the build
    match = re.fullmatch(r"(?:.+-g)?([\w.]+)-(\d{4})(\d\d)(\d\d)", version)
    if not match:
        sys.exit(f"{ffmpeg} is not from {FFMPEG_BUILDS}")
    commit, *date = match.groups()
    path.write_text(
        f"""\
ffmpeg.exe and ffprobe.exe in app\\windows\\bin\\ffmpeg are version
{version} of ffmpeg, unchanged from
{FFMPEG_BUILDS}. They are under the GNU General
Public License in LICENSE.txt there.

The source code of ffmpeg is at
https://github.com/FFmpeg/FFmpeg/tree/{commit}

The scripts that built it are the latest ones at
{FFMPEG_BUILDS}/commits/master/?until={"-".join(date)}
Those in the folder scripts.d name the source code of the libraries in ffmpeg.
""",
        encoding="utf-8",
        newline="\r\n",
    )
    print(f"    {path.name}: {version}")


def main() -> None:
    """Write the licenses folder into the folder of a standalone MyNVR."""
    parser = argparse.ArgumentParser(description=main.__doc__)
    parser.add_argument("folder", type=Path, help="the folder with MyNVR.exe")
    parser.add_argument("cargo", type=Path, help="the cargo.exe that built it")
    arguments = parser.parse_args()

    app = arguments.folder / "app"
    licenses = arguments.folder / "licenses"
    licenses.mkdir(exist_ok=True)

    write_texts(
        licenses / "rust-libraries.txt",
        "The Rust libraries in MyNVR.exe and MyNVRConsole.exe. The source code of each\n"
        "one is at https://crates.io/crates/ followed by its name.",
        rust_libraries(arguments.cargo),
    )
    rustc = arguments.cargo.with_name("rustc.exe")
    sysroot = Path(run(rustc, "--print", "sysroot").strip())
    shutil.copyfile(
        sysroot / "share" / "doc" / "rust" / "COPYRIGHT-library.html",
        licenses / "rust-standard-library.html",
    )
    write_texts(
        licenses / "go2rtc.txt",
        "go2rtc and the Go libraries in go2rtc.exe, which is unchanged from\n"
        'https://github.com/AlexxIT/go2rtc/releases. "std" is the library of Go itself.\n'
        "The source code of each one is at https://pkg.go.dev/ followed by its name.",
        go_libraries(app / "windows" / "bin" / "go2rtc" / "go2rtc.exe"),
    )
    write_texts(
        licenses / "web-ui.txt",
        "The fonts of the web UI and the npm packages that it is built with. Not all of\n"
        "the packages end up in it. The source code of each one is at\n"
        "https://www.npmjs.com/package/ followed by its name.",
        files_in(app / "web" / "dist" / "fonts", "font") + web_packages(),
    )
    write_texts(
        licenses / "python-packages.txt",
        "The Python packages in python\\Lib\\site-packages that do not have the text of\n"
        "their license in their own folder there, as the others do.",
        python_packages(arguments.folder / "python" / "Lib" / "site-packages"),
    )
    write_texts(
        licenses / "models.txt",
        "The detection models in app\\windows\\models.",
        files_in(app / "windows" / "models", "model"),
    )
    write_ffmpeg_source(
        licenses / "ffmpeg.txt",
        app / "windows" / "bin" / "ffmpeg" / "bin" / "ffmpeg.exe",
    )


if __name__ == "__main__":
    main()
