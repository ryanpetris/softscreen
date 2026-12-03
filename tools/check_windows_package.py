"""Run the extracted app in a clean Windows process and check its plugin paths."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import zipfile

from check_release_archive import check_zip
from windows_runtime import FILES


def check(path, version):
    check_zip(path, version)
    with tempfile.TemporaryDirectory(prefix="Softscreen archive ") as temporary:
        work = Path(temporary)
        root = work / f"softscreen-{version}-windows-amd64"
        with zipfile.ZipFile(path) as archive:
            archive.extractall(work)
        system = Path(os.environ["SystemRoot"])
        env = {key: os.environ[key] for key in ("SystemRoot", "SystemDrive", "WINDIR") if key in os.environ}
        env.update(PATH=str(system / "System32"), TEMP=str(work), TMP=str(work),
                   LOCALAPPDATA=str(work / "local"), APPDATA=str(work / "roaming"),
                   USERPROFILE=str(work))
        # A developer's GStreamer plugin path must not shadow the packaged ICE plugin.
        foreign = work / "other plugins"
        foreign.mkdir()
        (foreign / "gstnice.dll").write_bytes((root / "plugins/gstnice.dll").read_bytes())
        env.update(GST_PLUGIN_PATH_1_0=str(foreign), GST_PLUGIN_SYSTEM_PATH_1_0=str(foreign),
                   GST_PLUGIN_SCANNER_1_0=str(work / "missing-scanner.exe"))
        exe = root / "softscreen.exe"

        def run(argument):
            result = subprocess.run([exe, argument], env=env, cwd=work, text=True,
                                    encoding="utf-8", capture_output=True, timeout=90)
            if result.returncode:
                raise RuntimeError(f"{argument} exited with {result.returncode}: {result.stderr}")
            return result

        if run("--version").stdout.strip() != f"softscreen {version}":
            raise ValueError("Unexpected version from the extracted executable")
        expected = {root / p for p in FILES if p.startswith("plugins/")}
        env.update(GST_DEBUG="GST_PLUGIN_LOADING:6", GST_DEBUG_NO_COLOR="1")
        media = run("--check-media")
        if "Got EXIT packet from child" not in media.stderr:
            raise ValueError("The packaged plugin scanner did not complete a scan")
        if {Path(line) for line in media.stdout.splitlines()} != expected:
            raise ValueError("The plugin registry differs from the packaged plugins")
    print("Loaded Softscreen and its packaged Windows media factories")


if __name__ == "__main__":
    check(Path(sys.argv[1]), sys.argv[2])
