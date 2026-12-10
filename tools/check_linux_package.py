"""Check package contents and runtime libraries without opening a window."""
import configparser
import ctypes
import os
from pathlib import Path
import subprocess
import sys

from check_release_archive import DESKTOP, DOCUMENTS, PORTABLE, check_elf, check_notices
import check_gstreamer


def run(*command):
    return subprocess.check_output(command, text=True).strip()


def check_files(listed, expected):
    if listed != expected:
        raise ValueError(f"Missing package files: {sorted(expected - listed)}; "
                         f"unexpected package files: {sorted(listed - expected)}")
    for path in listed:
        if not path.is_file() or path.is_symlink():
            raise ValueError(f"Expected a regular package file: {path}")


def check(kind, version):
    if kind == "tar":
        doc = Path.cwd()
        binary = doc / "softscreen"
        desktop = doc / f"{DESKTOP}.desktop"
        listed = {path for path in doc.rglob("*") if not path.is_dir()}
        expected = {doc / name for name in PORTABLE}
    else:
        doc = Path("/usr/share/doc/softscreen")
        binary = Path("/usr/bin/softscreen")
        desktop = Path(f"/usr/share/applications/{DESKTOP}.desktop")
        expected = {doc / name for name in DOCUMENTS} | {
            binary, desktop,
            Path(f"/usr/share/icons/hicolor/512x512/apps/{DESKTOP}.png"),
            Path(f"/usr/share/icons/hicolor/scalable/apps/{DESKTOP}.svg"),
        }
        if kind == "arch":
            listing = run("pacman", "-Qlq", "softscreen")
            installed = run("pacman", "-Q", "softscreen")
            if installed != f"softscreen {version}-1":
                raise ValueError(f"Unexpected package version: {installed}")
            expected.add(Path("/usr/share/licenses/softscreen/LICENSE"))
        else:
            listing = run("dpkg-query", "-L", "softscreen")
            installed = run("dpkg-query", "-W", "-f=${Version}", "softscreen")
            if installed != f"{version}-1~{kind}":
                raise ValueError(f"Unexpected package version: {installed}")
            expected.update(doc / name for name in ("copyright", "changelog.Debian.gz"))
        listed = {Path(line) for line in listing.splitlines() if not Path(line).is_dir()}

    notices = check_notices(lambda name: (doc / name).read_bytes(), "x86_64-unknown-linux-gnu")
    check_files(listed, expected | {doc / name for name in notices})

    if (doc / "VERSION").read_text() != version + "\n":
        raise ValueError("Incorrect contents in VERSION")
    launcher = configparser.ConfigParser(delimiters=("=",), interpolation=None, default_section="")
    launcher.optionxform = str
    launcher.read(desktop, encoding="utf-8")
    entry = launcher["Desktop Entry"]
    if (entry.get("Exec"), entry.get("Icon"), entry.get("StartupWMClass")) != (
        "softscreen", DESKTOP, DESKTOP
    ):
        raise ValueError("Incorrect desktop entry")
    with binary.open("rb") as stream:
        check_elf(stream.read(20))
    if not os.access(binary, os.X_OK):
        raise ValueError("The packaged binary must be executable")
    linked = run("ldd", str(binary))
    if "not found" in linked:
        raise ValueError(f"Unexpected runtime linkage:\n{linked}")
    for library in ("libvulkan.so.1", "libwayland-client.so.0", "libxkbcommon.so.0",
                    "libpipewire-0.3.so.0", "libasound.so.2"):
        ctypes.CDLL(library)
    check_gstreamer.check()
    run(str(binary), "--check-media")
    if run(str(binary), "--version") != f"softscreen {version}":
        raise ValueError("The executable version does not match the release")
    print(f"Checked {kind}: softscreen {version}, {len(listed)} files, and runtime libraries")


if __name__ == "__main__":
    check(*sys.argv[1:])
