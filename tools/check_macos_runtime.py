"""Run the bundled app with a fresh registry and one from another install."""
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

from macos_runtime import CODE_DIRS, load_commands


def check_code(contents):
    main = contents / "MacOS/softscreen"
    frameworks = contents / "Frameworks"
    subprocess.run(["codesign", "--verify", "--deep", "--strict", contents.parent], check=True)
    nested = (path for directory in CODE_DIRS.values() for path in (contents / directory).iterdir())
    for path in [main, *nested]:
        subprocess.run(["codesign", "--verify", "--strict", path], check=True)
        for command, value in load_commands(path):
            if command == "LC_RPATH":
                raise ValueError(f"Unexpected rpath in {path}: {value}")
            if command == "LC_ID_DYLIB" or not command.endswith("DYLIB"):
                continue
            if value.startswith(("/usr/lib/", "/System/Library/")):
                continue
            anchor = "@executable_path/" if path == main else "@loader_path/"
            target = (path.parent / value.removeprefix(anchor)).resolve()
            if not value.startswith(anchor) or target.parent != frameworks or not target.is_file():
                raise ValueError(f"Unexpected dependency in {path}: {value}")


def check(app, version):
    app = app.resolve()
    check_code(app / "Contents")
    with tempfile.TemporaryDirectory() as temporary:
        home = Path(temporary).resolve()
        previous = home / "Previous install" / app.name
        shutil.copytree(app, previous)
        env = {"HOME": str(home), "PATH": "/usr/bin:/bin", "G_DEBUG": "fatal-warnings",
               "GST_REGISTRY_UPDATE": "no", "GST_REGISTRY_FORK": "no",
               "GST_DEBUG": "GST_PLUGIN_LOADING:6", "GST_DEBUG_NO_COLOR": "1"}
        main = app / "Contents/MacOS/softscreen"
        if subprocess.check_output([main, "--version"], env=env, text=True).strip() != f"softscreen {version}":
            raise ValueError("Packaged macOS executable reports the wrong version")
        for bundle, other in ((previous, app), (app, previous)):
            plugins = bundle / "Contents/PlugIns"
            scanner = bundle / "Contents/Helpers/gst-plugin-scanner"
            for suffix in ("", "_1_0"):
                env["GST_PLUGIN_PATH" + suffix] = str(other / "Contents/PlugIns")
                env["GST_PLUGIN_SYSTEM_PATH" + suffix] = str(other / "Contents/PlugIns")
                env["GST_PLUGIN_SCANNER" + suffix] = str(other / "Contents/Helpers/gst-plugin-scanner")
            probe = subprocess.run([bundle / "Contents/MacOS/softscreen", "--check-media"],
                                   env=env, capture_output=True, text=True, timeout=90)
            if probe.returncode:
                raise RuntimeError(f"Packaged media check failed:\n{probe.stderr}")
            if {Path(line) for line in probe.stdout.splitlines()} != set(plugins.glob("*.dylib")):
                raise ValueError(f"Unexpected registered plugin paths:\n{probe.stdout}")
            if (f"Trying to spawn gst-plugin-scanner helper at {scanner}" not in probe.stderr
                    or "Plugin scanner child running" not in probe.stderr):
                raise RuntimeError(f"Bundled plugin scanner did not run:\n{probe.stderr}")
            if not (home / "Library/Caches/Softscreen/gstreamer-registry.bin").is_file():
                raise ValueError("Softscreen did not write the registry cache")


if __name__ == "__main__":
    check(Path(sys.argv[1]), sys.argv[2])
