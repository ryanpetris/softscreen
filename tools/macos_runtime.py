"""Stage the pinned Apple Silicon media runtime inside Softscreen.app."""
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess

from gstreamer_sources import provenance

ROOT = Path(__file__).resolve().parents[1]
SDK = Path("/Library/Frameworks/GStreamer.framework/Versions/1.0")
CONTENTS = "Softscreen.app/Contents"
CODE_DIRS = {"lib": "Frameworks", "lib/gstreamer-1.0": "PlugIns",
             "libexec/gstreamer-1.0": "Helpers"}
RUNTIME = "https://gstreamer.freedesktop.org/data/pkg/osx/1.28.9/gstreamer-1.0-1.28.9-universal.pkg"
RUNTIME_SHA256 = "05d27c8e9b4374bbcf1788cf1604bb4b1a4bdcbdc13bc37b67d3a225c8aa86a6"


def inventory():
    components = json.loads((ROOT / "packaging/macos/gstreamer-1.28.9.json").read_bytes())
    records = []
    for name, component in components.items():
        files = []
        for path, digest in component["files"].items():
            directory, filename = path.rsplit("/", 1)
            files.append({"file": f"{CONTENTS}/{CODE_DIRS[directory]}/{filename}",
                          "upstream_file": path, "upstream_sha256": digest})
        notices = [{"file": f"notices/gstreamer/{name}/{filename}", "sha256": digest}
                   for filename, digest in component["notices"].items()]
        records.append({"name": name, **provenance(name, component["version"]), "package": RUNTIME,
                        "package_sha256": RUNTIME_SHA256, "files": files, "notices": notices})
    return records


def load_commands(path):
    output = subprocess.check_output(["otool", "-arch", "arm64", "-l", path], text=True)
    commands = re.findall(r"^\s*cmd (LC_\w+)\n\s*cmdsize \d+\n\s*(?:name|path) (.+) \(offset \d+\)$",
                          output, flags=re.MULTILINE)
    if not any(command == "LC_LOAD_DYLIB" for command, _ in commands):
        raise ValueError(f"No arm64 library load commands found in {path}")
    return commands


def relocate(path, frameworks, main):
    args = []
    expected = []
    for command, value in load_commands(path):
        if command == "LC_RPATH":
            args.extend(["-delete_rpath", value])
            continue
        if command == "LC_ID_DYLIB":
            new = "@loader_path/" + path.name
            args.extend(["-id", new])
        elif command.endswith("DYLIB"):
            if value.startswith(("/usr/lib/", "/System/Library/")):
                new = value
            else:
                name = Path(value).name
                if value != "@rpath/" + name or not (frameworks / name).is_file():
                    raise ValueError(f"{path.name} requires an unbundled library: {value}")
                anchor = "@executable_path" if path == main else "@loader_path"
                new = anchor + "/" + os.path.relpath(frameworks / name, path.parent)
                args.extend(["-change", value, new])
        else:
            new = value
        expected.append((command, new))
    if args:
        subprocess.run(["install_name_tool", *args, path], check=True)
    if load_commands(path) != expected:
        raise ValueError(f"Unexpected Mach-O load commands after relocating {path}")


def verified(path, digest):
    data = path.read_bytes()
    if hashlib.sha256(data).hexdigest() != digest:
        raise ValueError(f"{path.name} differs from the pinned GStreamer 1.28.9 package")
    return data


def stage(root, executable, sdk=SDK):
    frameworks = root / CONTENTS / "Frameworks"
    records = inventory()
    binaries = []
    for record in records:
        for item in record["files"]:
            destination = root / item["file"]
            source = sdk / item["upstream_file"]
            verified(source, item["upstream_sha256"])
            destination.parent.mkdir(parents=True, exist_ok=True)
            subprocess.run(["lipo", source, "-thin", "arm64", "-output", destination], check=True)
            destination.chmod(0o755)
            binaries.append(destination)

        for item in record["notices"]:
            destination = root / item["file"]
            source = sdk / "share/licenses" / record["name"] / destination.name
            if record["name"] == "gst-plugins-good-1.0":
                source = ROOT / "packaging/notices" / destination.name
            destination.parent.mkdir(parents=True, exist_ok=True)
            destination.write_bytes(verified(source, item["sha256"]))

    for path in [*binaries, executable]:
        relocate(path, frameworks, executable)
    return binaries, records


def check_archive(archive, prefix):
    records = json.loads(archive.read(prefix + "dependencies.json"))["bundled"]
    by_name = {record["name"]: record for record in records}
    expected = set()
    for record in inventory():
        if by_name.get(record["name"]) != record:
            raise ValueError(f"Incorrect macOS runtime inventory for {record['name']}")
        expected.update(prefix + item["file"] for item in record["files"])
    code_dirs = tuple(f"{prefix}{CONTENTS}/{directory}/" for directory in CODE_DIRS.values())
    payload = {item.filename for item in archive.infolist()
               if not item.is_dir() and item.filename.startswith(code_dirs)}
    if payload != expected:
        raise ValueError(f"Unexpected macOS runtime files: {sorted(payload ^ expected)}")
    for path in sorted(expected):
        with archive.open(path) as stream:
            header = stream.read(16)
        filetype = 6 if path.endswith(".dylib") else 2
        if (header[:8] != b"\xcf\xfa\xed\xfe\x0c\x00\x00\x01" or int.from_bytes(header[12:16], "little") != filetype
                or archive.getinfo(path).external_attr >> 16 != 0o100755):
            raise ValueError(f"Expected executable arm64 Mach-O in archive: {path}")
