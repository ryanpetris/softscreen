"""Build the arm64 native library, notices, and Android packages."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess

import dependency_notices
from gstreamer_sources import SDK_VERSION, provenance
from version import version

ROOT = Path(__file__).resolve().parents[1]
ANDROID = ROOT / "android"
BUILD = ANDROID / "build"
TARGET = "aarch64-linux-android"
# Each Rust sys crate needs its C API exported from the same GStreamer runtime.
GST_APIS = ("glib-2.0", "gobject-2.0", "gio-2.0", "gstreamer-1.0", "gstreamer-base-1.0",
            "gstreamer-video-1.0", "gstreamer-app-1.0", "gstreamer-rtp-1.0", "gstreamer-sdp-1.0",
            "gstreamer-webrtc-1.0")
GST_COMPONENTS = ("gstreamer-1.0", "gst-android-1.0", "gst-plugins-base-1.0", "gst-plugins-good-1.0",
                  "gst-plugins-bad-1.0", "glib", "libffi", "libiconv", "libnice", "libsrtp",
                  "libvpx", "openh264", "openssl", "opus", "orc", "pcre2", "proxy-libintl",
                  "vo-aacenc", "zlib")
# The r30 toolchain's aosp_manifest_16134705.xml pins both LLVM repositories.
NDK_LIBCXX = {
    "name": "Android NDK libc++", "version": "30.0.16248370",
    "license": "Apache-2.0 WITH LLVM-exception", "package": "https://github.com/android/ndk/releases/tag/r30",
    "source": "https://android.googlesource.com/toolchain/llvm-project/+/9f872551d3c681d06fd303b36f16ed5c274735eb",
    "patches": "https://android.googlesource.com/toolchain/llvm_android/+/9e20ac0b949feedcfe3da791189310f6ebcbc7a8/patches/",
}


def build_gstreamer():
    root = os.environ.get("GSTREAMER_ROOT_ANDROID")
    if not root:
        raise SystemExit(f"Set GSTREAMER_ROOT_ANDROID to the extracted GStreamer {SDK_VERSION} universal Android SDK")
    sdk = Path(root).resolve() / "arm64"
    versions = sdk / "share/versions.txt"
    if not versions.is_file() or f"gstreamer-1.0 {SDK_VERSION}" not in versions.read_text().splitlines():
        raise SystemExit(f"Expected GStreamer {SDK_VERSION} in GSTREAMER_ROOT_ANDROID/arm64")
    work = BUILD / "gstreamer"
    work.mkdir(parents=True, exist_ok=True)
    ndk = Path(os.environ["ANDROID_NDK_HOME"]).resolve()
    subprocess.run([ndk / "ndk-build", "NDK_PROJECT_PATH=.", "APP_ABI=arm64-v8a", "APP_PLATFORM=android-29",
                    f"APP_BUILD_SCRIPT={ANDROID / 'src/main/jni/Android.mk'}", f"GSTREAMER_ROOT={sdk}",
                    "GSTREAMER_EXTRA_DEPS=" + " ".join(GST_APIS), "GSTREAMER_JAVA_SRC_DIR=java",
                    f"NDK_LIBS_OUT={BUILD / 'native'}"], cwd=work, check=True)

    # The SDK's .pc files link individual static archives. Rust must use the
    # shared library that owns the plugin registry initialized by the Activity.
    pcdir = work / "pkgconfig"
    pcdir.mkdir(exist_ok=True)
    for name in GST_APIS:
        fields = (sdk / "lib/pkgconfig" / f"{name}.pc").read_text().splitlines()
        metadata = [line for line in fields if line.startswith(("Name:", "Description:", "Version:"))]
        metadata.append("Libs: -L${pcfiledir}/../../native/arm64-v8a -lgstreamer_android")
        (pcdir / f"{name}.pc").write_text("\n".join(metadata) + "\n")
    return sdk, {**os.environ, f"PKG_CONFIG_PATH_{TARGET}": str(pcdir),
                 f"PKG_CONFIG_LIBDIR_{TARGET}": str(pcdir), f"PKG_CONFIG_ALLOW_CROSS_{TARGET}": "1",
                 f"PKG_CONFIG_SYSROOT_DIR_{TARGET}": "/"}


def record_native_notices(assets, sdk, inventory):
    def copy(path, folder):
        destination = assets / "notices" / folder / path.name
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(path, destination)
        return {"file": destination.relative_to(assets).as_posix(),
                "sha256": hashlib.sha256(destination.read_bytes()).hexdigest()}

    versions = dict(line.split(maxsplit=1) for line in (sdk / "share/versions.txt").read_text().splitlines())
    for name in GST_COMPONENTS:
        # Cerbero omits the Good plugins' license directory in the universal SDK.
        if name == "gst-plugins-good-1.0":
            paths = [ROOT / "packaging/notices/GStreamer-plugins-good-COPYING.txt"]
        else:
            paths = sorted((sdk / "share/licenses" / name).iterdir())
        if not paths:
            raise SystemExit(f"Missing Android SDK notices for {name}")
        inventory["bundled"].append({"name": name, **provenance(name, versions[name]),
                                     "notices": [copy(path, f"gstreamer/{name}") for path in paths]})

    ndk = Path(os.environ["ANDROID_NDK_HOME"])
    properties = dict(line.split(" = ", 1) for line in (ndk / "source.properties").read_text().splitlines())
    if properties["Pkg.Revision"] != NDK_LIBCXX["version"]:
        raise ValueError(f"No libc++ source recorded for Android NDK {properties['Pkg.Revision']}")
    inventory["bundled"].append({**NDK_LIBCXX, "notices": [copy(ndk / "NOTICE.toolchain", "android-ndk")]})
    (assets / "dependencies.json").write_text(json.dumps(inventory, indent=2) + "\n")


def native(release):
    sdk, env = build_gstreamer()
    subprocess.run(["cargo", "ndk", "-t", "arm64-v8a", "-P", "29", "--link-libcxx-shared", "-o", BUILD / "native",
                    "rustc", "--locked", "--release", "--lib", "--crate-type", "cdylib"], env=env, check=True)
    assets = BUILD / "assets"
    if assets.exists():
        shutil.rmtree(assets)
    assets.mkdir(parents=True)
    dependency_notices.record(assets, TARGET)
    inventory = json.loads((assets / "dependencies.json").read_text())
    for crate in inventory["crates"]:
        if not crate["notices"]:
            raise SystemExit(f"Missing dependency notice: {crate['name']} {crate['version']}")
    if not inventory["rust_notices"]:
        raise SystemExit("Missing Rust notices")
    record_native_notices(assets, sdk, inventory)
    for name in ("LICENSE", "README.md"):
        shutil.copyfile(name, assets / name)
    (assets / "VERSION").write_text(release + "\n", encoding="ascii")
    shutil.copytree("docs", assets / "docs")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("variant", choices=["native", "release", "debug"])
    args = parser.parse_args()
    os.chdir(ROOT)
    release = version()
    if args.variant == "native":
        native(release)
        return
    debug = args.variant == "debug"
    subprocess.run([ANDROID / "gradlew", "-p", ANDROID,
                    "assembleDebug" if debug else "assembleRelease"], check=True)
    directory = BUILD / "outputs/apk" / args.variant
    entry = json.loads((directory / "output-metadata.json").read_text())["elements"]
    if len(entry) != 1:
        raise SystemExit(f"Expected one {args.variant} APK")
    source = directory / entry[0]["outputFile"]
    suffix = "-debug" if debug else ""
    output = ROOT / "build/release" / f"softscreen-{release}-android-arm64{suffix}.apk"
    output.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(source, output)
    print(output)


if __name__ == "__main__":
    main()
