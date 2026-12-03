"""Package the macOS app bundle, documentation, and notices."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import plistlib
import shutil
import struct
import subprocess
import tempfile
import time
import zipfile

from check_macos_runtime import check as check_runtime
import dependency_notices
import macos_runtime
from version import version

MACOS_TARGET = "aarch64-apple-darwin"


def icns(png):
    """Wrap a 1024-pixel PNG in an Apple icon file. macOS scales it down for smaller sizes."""
    entry = b"ic10" + struct.pack(">I", 8 + len(png)) + png
    return b"icns" + struct.pack(">I", 8 + len(entry)) + entry


def write_archive(root, archive, epoch):
    # Zip timestamps start in 1980 and carry no time zone.
    stamp = time.gmtime(max(epoch, 315532800))[:6]
    with zipfile.ZipFile(archive, "w") as bundle:
        for path in sorted(path for path in root.rglob("*") if path.is_file()):
            entry = zipfile.ZipInfo(f"{root.name}/{path.relative_to(root).as_posix()}", stamp)
            entry.create_system = 3
            entry.external_attr = (0o100755 if path.stat().st_mode & 0o111 else 0o100644) << 16
            entry.compress_type = zipfile.ZIP_DEFLATED
            bundle.writestr(entry, path.read_bytes())


def package(binary, output):
    release = version()
    name = f"softscreen-{release}-macos-arm64"
    epoch = int(os.environ.get("SOURCE_DATE_EPOCH") or time.time())
    output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output) as temporary:
        root = Path(temporary) / name
        app = root / "Softscreen.app"
        executable = app / "Contents/MacOS/softscreen"
        executable.parent.mkdir(parents=True)
        (app / "Contents/Resources").mkdir()
        shutil.copyfile(binary, executable)
        executable.chmod(0o755)
        info = plistlib.loads(Path("packaging/macos/Info.plist").read_bytes())
        info["CFBundleShortVersionString"] = info["CFBundleVersion"] = release
        (app / "Contents/Info.plist").write_bytes(plistlib.dumps(info))
        (app / "Contents/Resources/Softscreen.icns").write_bytes(
            icns(Path("packaging/icons/app-macos-1024.png").read_bytes()))
        binaries, components = macos_runtime.stage(root, executable)
        for path in binaries:
            subprocess.run(["codesign", "--force", "--sign", "-", path], check=True)
        subprocess.run(["codesign", "--force", "--sign", "-", app], check=True)
        check_runtime(app, release)
        for source in ("LICENSE", "README.md"):
            shutil.copyfile(source, root / source)
        shutil.copytree("docs", root / "docs")
        (root / "VERSION").write_text(release + "\n", encoding="ascii")
        dependency_notices.record(root, MACOS_TARGET)
        inventory_path = root / "dependencies.json"
        inventory = json.loads(inventory_path.read_bytes())
        inventory["bundled"].extend(components)
        inventory_path.write_text(json.dumps(inventory, indent=2) + "\n", encoding="utf-8")
        files = sorted(path for path in root.rglob("*") if path.is_file())
        (root / "SHA256SUMS").write_text("".join(
            f"{hashlib.sha256(path.read_bytes()).hexdigest()}  ./{path.relative_to(root).as_posix()}\n"
            for path in files), encoding="utf-8")

        archive = Path(temporary) / f"{name}.zip"
        write_archive(root, archive, epoch)
        archive.replace(output / archive.name)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    package(args.binary, args.output)
