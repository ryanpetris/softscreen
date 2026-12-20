"""Check release archive contents."""
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import plistlib
import re
import subprocess
import sys
import tarfile
import zipfile

DOCUMENTS = {"README.md", "docs/building.md", "docs/installation.md", "docs/protocol.md",
             "docs/usage.md", "DEPENDENCIES.md", "dependencies.json", "VERSION"}
DESKTOP = "dev.petris.softscreen"
PORTABLE = DOCUMENTS | {"softscreen", "LICENSE", "SHA256SUMS",
                        f"{DESKTOP}.desktop", f"{DESKTOP}.png", f"{DESKTOP}.svg"}


def check_elf(header):
    if header[:6] != b"\x7fELF\x02\x01" or header[18:20] != b"\x3e\x00":
        raise ValueError("Distribution packages require a Linux x86-64 executable")


def check(path, version):
    prefix = f"softscreen-{version}-linux-amd64"
    with tarfile.open(path, "r:gz") as archive:
        files = {}
        seen = set()
        for member in archive:
            name = PurePosixPath(member.name)
            if not name.parts or name.parts[0] != prefix or ".." in name.parts or name in seen:
                raise ValueError(f"Unexpected archive path: {member.name}")
            seen.add(name)
            relative = str(name.relative_to(prefix))
            mode = 0o755 if member.isdir() or relative == "softscreen" else 0o644
            if not (member.isdir() or member.isfile()) or member.mode != mode:
                raise ValueError(f"Unexpected archive type or mode: {member.name}")
            if member.isfile():
                files[relative] = member
        if not PORTABLE <= files.keys():
            raise ValueError(f"Missing archive files: {sorted(PORTABLE - files.keys())}")
        if any(not name.startswith("notices/") for name in files.keys() - PORTABLE):
            raise ValueError("Unexpected files in the archive")
        if archive.extractfile(files["VERSION"]).read() != version.encode("ascii") + b"\n":
            raise ValueError("Archive version does not match SOFTSCREEN_VERSION")
        check_elf(archive.extractfile(files["softscreen"]).read(20))
        checksums = "".join(
            f"{hashlib.sha256(archive.extractfile(files[name]).read()).hexdigest()}  ./{name}\n"
            for name in sorted(files.keys() - {"SHA256SUMS"}, key=PurePosixPath)
        )
        if archive.extractfile(files["SHA256SUMS"]).read().decode("utf-8") != checksums:
            raise ValueError("Archive checksums do not match its payload")
        return int(files["VERSION"].mtime)


def check_notices(read, target):
    inventory = json.loads(read("dependencies.json"))
    components = inventory["bundled"]
    crates = inventory["crates"]
    rust = inventory["rust_notices"]
    bundled = {component["name"] for component in components}
    required = {"Inter", "Phosphor Icons"}
    if target == "x86_64-unknown-linux-gnu":
        required.add("PipeWire SPA headers")
    elif target == "aarch64-linux-android":
        from gstreamer_sources import provenance
        from package_android import GST_COMPONENTS, NDK_LIBCXX
        required.update(GST_COMPONENTS, [NDK_LIBCXX["name"]])
        for item in components:
            name = item["name"]
            if name in GST_COMPONENTS:
                expected = {"name": name, **provenance(name, item["version"])}
            elif name == NDK_LIBCXX["name"]:
                expected = NDK_LIBCXX
            else:
                continue
            if item != {**expected, "notices": item["notices"]}:
                raise ValueError(f"Incorrect Android dependency inventory for {name}")
    if len(bundled) != len(components):
        raise ValueError("Duplicate bundled dependency names")
    if inventory["target"] != target or not crates or not rust or not required <= bundled:
        raise ValueError("Incomplete dependency inventory or incorrect target")
    lock = inventory["web_lock"]
    if lock["file"] != "notices/web/package-lock.json":
        raise ValueError("Missing sender lockfile")
    packages = json.loads(read(lock["file"]))["packages"]
    javascript = inventory["javascript"]
    expected = {p for p, data in packages.items() if p and not data.get("dev")}
    expected.update(("node_modules/vite", "node_modules/rolldown"))
    if expected != {entry["location"] for entry in javascript}:
        raise ValueError("JavaScript inventory differs from the sender lockfile")
    for entry in javascript:
        package = packages[entry["location"]]
        if any(entry[key] != package[key] for key in ("version", "integrity", "resolved", "license")):
            raise ValueError(f"Incorrect locked dependency: {entry['name']}")
    notices = [*rust, lock]
    for component in crates + components + javascript:
        if not component["notices"]:
            raise ValueError(f"Missing dependency notice: {component['name']}")
        notices.extend(component["notices"])
    for notice in notices:
        name = notice["file"]
        if not name.startswith("notices/") or ".." in PurePosixPath(name).parts or "\\" in name:
            raise ValueError(f"Unexpected notice path: {name}")
        if hashlib.sha256(read(name)).hexdigest() != notice["sha256"]:
            raise ValueError(f"Incorrect notice contents: {name}")
    return {notice["file"] for notice in notices}


def check_pe(stream):
    header = stream.read(64)
    if len(header) != 64 or header[:2] != b"MZ":
        raise ValueError("Expected a Windows PE executable")
    # The DOS header points to the PE signature, COFF header, and optional header.
    stream.seek(int.from_bytes(header[60:64], "little"))
    header = stream.read(94)
    machine = int.from_bytes(header[4:6], "little")
    characteristics = int.from_bytes(header[22:24], "little")
    executable_image, dll = 0x0002, 0x2000
    optional_magic = int.from_bytes(header[24:26], "little")
    subsystem = int.from_bytes(header[92:94], "little")
    if (header[:4] != b"PE\0\0" or (machine, optional_magic, subsystem) != (0x8664, 0x20B, 2)
            or not characteristics & executable_image or characteristics & dll):
        raise ValueError("Expected a Windows x86-64 GUI executable")


def check_android(archive, names):
    from package_android import NDK_LIBCXX

    libraries = {"lib/arm64-v8a/" + name for name in
                 ("libsoftscreen.so", "libgstreamer_android.so", "libc++_shared.so")}
    if {name for name in names if name.startswith("lib/")} != libraries:
        raise ValueError("Expected the Softscreen, GStreamer, and C++ arm64 libraries")
    if not {"AndroidManifest.xml", "classes.dex"} <= names:
        raise ValueError("Missing APK manifest or classes")
    for name in libraries:
        with archive.open(name) as stream:
            header = stream.read(20)
        if header[:6] != b"\x7fELF\x02\x01" or header[16:20] != b"\x03\x00\xb7\x00":
            raise ValueError(f"Expected an Android arm64 shared library: {name}")
    runtime = archive.read("lib/arm64-v8a/libgstreamer_android.so")
    ndk = Path(os.environ["ANDROID_HOME"]) / "ndk" / NDK_LIBCXX["version"]
    readelf = ndk / "toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-readelf"
    report = subprocess.check_output([readelf, "--dyn-syms", "--elf-output-style=JSON", "-"],
                                     input=runtime)
    expected = set("coreelements app webrtc nice dtls srtp rtpmanager rtp vpx opus "
                   "audioconvert audioresample videoconvertscale videorate "
                   "openh264 videoparsersbad voaacenc audioparsers mpegtsmux".split())
    registered = set()
    for entry in json.loads(report)[0]["DynamicSymbols"]:
        symbol = entry["Symbol"]
        if symbol["Type"]["Name"] == "Function" and symbol["Section"]["Name"] != "Undefined":
            match = re.fullmatch(r"gst_plugin_([A-Za-z0-9_]+)_register", symbol["Name"]["Name"])
            if match:
                registered.add(match[1])
    if registered != expected:
        raise ValueError(f"Android GStreamer plugins missing {sorted(expected - registered)}, "
                         f"unexpected {sorted(registered - expected)}")


def check_zip(path, version):
    with zipfile.ZipFile(path) as archive:
        members = archive.infolist()
        if len({member.filename for member in members}) != len(members):
            raise ValueError("Duplicate archive member names")
        names = {member.filename for member in members if not member.is_dir()}
        required = DOCUMENTS | {"LICENSE"}
        if path.suffix == ".apk":
            prefix, target = "assets/", "aarch64-linux-android"
            check_android(archive, names)
        elif path.stem.endswith("-windows-amd64"):
            prefix, target = f"softscreen-{version}-windows-amd64/", "x86_64-pc-windows-msvc"
            import windows_runtime
            windows_runtime.check_archive({n.removeprefix(prefix) for n in names},
                                          lambda n: archive.read(prefix + n))
            with archive.open(prefix + "softscreen.exe") as stream:
                check_pe(stream)
        elif path.stem.endswith("-macos-arm64"):
            prefix, target = f"softscreen-{version}-macos-arm64/", "aarch64-apple-darwin"
            from macos_runtime import check_archive
            check_archive(archive, prefix)
            bundle = "Softscreen.app/Contents/"
            binary = prefix + bundle + "MacOS/softscreen"
            required |= {bundle + "Resources/Softscreen.icns", bundle + "_CodeSignature/CodeResources"}
            info = plistlib.loads(archive.read(prefix + bundle + "Info.plist"))
            if info["CFBundleIdentifier"] != "dev.petris.softscreen":
                raise ValueError("Incorrect macOS bundle identifier")
            if info["CFBundleExecutable"] != "softscreen" or info["CFBundleVersion"] != version:
                raise ValueError("Incorrect macOS bundle executable or version")
            if info["LSMinimumSystemVersion"] != "13.0" or not info.get("NSScreenCaptureUsageDescription"):
                raise ValueError("Incorrect macOS deployment target or missing screen capture purpose")
            services = {"_softscreen._tcp", "_googlecast._tcp", "_airplay._tcp"}
            if not services <= set(info["NSBonjourServices"]):
                raise ValueError("Missing Bonjour service for receiver discovery")
            with archive.open(binary) as stream:
                header = stream.read(16)
            mh_execute = b"\x02\x00\x00\x00"
            filetype = header[12:16]
            mode = archive.getinfo(binary).external_attr >> 16
            if (header[:8] != b"\xcf\xfa\xed\xfe\x0c\x00\x00\x01" or filetype != mh_execute
                    or not mode & 0o111):
                raise ValueError("Expected an executable macOS arm64 binary")
        else:
            raise ValueError(f"Unknown release archive: {path.name}")

        files = {name.removeprefix(prefix) for name in names if name.startswith(prefix)}
        if path.suffix == ".zip":
            required.add("SHA256SUMS")
            if len(files) != len(names):
                raise ValueError("Unexpected files outside the archive root")
        if not required <= files:
            raise ValueError(f"Missing archive files: {sorted(required - files)}")
        docs = {name for name in files if name.startswith("docs/")}
        if docs != {name for name in DOCUMENTS if name.startswith("docs/")}:
            raise ValueError("Unexpected documentation files in the archive")
        notices = check_notices(lambda name: archive.read(prefix + name), target)
        if {name for name in files if name.startswith("notices/")} != notices:
            raise ValueError("Archive notice files do not match the dependency inventory")
        if archive.read(prefix + "VERSION") != version.encode("ascii") + b"\n":
            raise ValueError("Archive version does not match SOFTSCREEN_VERSION")
        if path.suffix == ".zip":
            checksums = sorted(
                f"{hashlib.sha256(archive.read(prefix + name)).hexdigest()}  ./{name}"
                for name in files - {"SHA256SUMS"}
            )
            if sorted(archive.read(prefix + "SHA256SUMS").decode("utf-8").splitlines()) != checksums:
                raise ValueError("Archive checksums do not match its payload")
    print(f"Checked {path.name}")


if __name__ == "__main__":
    archive, version = sys.argv[1:]
    path = Path(archive)
    if path.suffix in {".zip", ".apk"}:
        check_zip(path, version)
    else:
        print(check(path, version))
