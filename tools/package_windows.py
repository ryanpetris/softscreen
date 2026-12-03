"""Package the Windows executable, media runtime, documentation, and notices."""
import argparse
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
import zipfile

import dependency_notices
import windows_runtime
from version import version

TARGET = "x86_64-pc-windows-msvc"


def package(binary, output, sdk):
    release = version()
    name = f"softscreen-{release}-windows-amd64"
    epoch = int(os.environ.get("SOURCE_DATE_EPOCH") or time.time())
    # ZIP dates cannot precede 1980.
    date = time.gmtime(max(epoch, 315532800))[:6]
    output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output) as temporary:
        root = Path(temporary) / name
        root.mkdir()
        shutil.copyfile(binary, root / "softscreen.exe")
        for source in ("LICENSE", "README.md"):
            shutil.copyfile(source, root / source)
        shutil.copytree("docs", root / "docs")
        (root / "VERSION").write_bytes(f"{release}\n".encode("ascii"))
        dependency_notices.record(root, TARGET)
        windows_runtime.bundle(root, sdk)
        files = sorted(path for path in root.rglob("*") if path.is_file())
        (root / "SHA256SUMS").write_bytes("".join(
            f"{hashlib.sha256(path.read_bytes()).hexdigest()}  ./{path.relative_to(root).as_posix()}\n"
            for path in files).encode("utf-8"))
        archive = Path(temporary) / f"{name}.zip"
        with zipfile.ZipFile(archive, "w") as zipped:
            for path in sorted(root.rglob("*")):
                if path.is_file():
                    member = zipfile.ZipInfo(path.relative_to(root.parent).as_posix(), date)
                    member.create_system = 0
                    zipped.writestr(member, path.read_bytes(), compress_type=zipfile.ZIP_DEFLATED)
        if os.name == "nt":
            from check_windows_package import check
            check(archive, release)
        archive.replace(output / archive.name)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--sdk", type=Path, help="root of the official MSVC x64 development SDK")
    args = parser.parse_args()
    if args.sdk is None:
        args.sdk = Path(subprocess.check_output([
            os.environ.get("PKG_CONFIG", "pkg-config"), "--variable=prefix", "gstreamer-1.0",
        ], text=True).strip())
    package(args.binary, args.output, args.sdk)
