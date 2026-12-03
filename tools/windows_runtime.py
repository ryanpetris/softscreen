"""Bundle the pinned MSVC x64 media runtime."""
import hashlib
import io
import json
from pathlib import Path
import shutil
import subprocess
import urllib.request
import zipfile

from gstreamer_sources import SDK_VERSION, provenance

ROOT = Path(__file__).resolve().parents[1]
COMPONENTS = json.loads((ROOT / "packaging/windows/runtime.json").read_bytes())
FILES = {path: digest for files in COMPONENTS.values() for path, digest in files.items()}
CRT = "Microsoft Visual C++ Runtime"
CRT_DIGEST = "4aaf54db0bfc9435f7c3660e1a00237a4b556042bfeea64bde44c2e0194e6ee5"
CRT_PACKAGE = {"version": "14.44.35211", "package_sha256": CRT_DIGEST,
               "package": ("https://download.visualstudio.microsoft.com/download/pr/45d3b8dd-bced-4b37-9974-142f748d710c/"
                           f"{CRT_DIGEST}/Microsoft.VC.14.44.17.14.CRT.Redist.X64.base.vsix")}
# These DLLs ship with Windows 10 and 11. The VC redistributable is app-local.
SYSTEM = set("""
advapi32 avrt bcrypt bcryptprimitives combase comdlg32 crypt32 d3d11 dnsapi dwmapi dxgi gdi32 imm32
iphlpapi kernel32 mmdevapi ntdll ole32 oleaut32 setupapi shell32 shlwapi user32
uxtheme ws2_32
""".split())


def verify_imports(root):
    readobj = shutil.which("llvm-readobj")
    if not readobj:
        host = next(line.split()[1] for line in subprocess.check_output(
            ["rustc", "-vV"], text=True).splitlines() if line.startswith("host:"))
        sysroot = subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip()
        readobj = Path(sysroot) / "lib/rustlib" / host / "bin/llvm-readobj.exe"
        if not readobj.is_file():
            raise ValueError("Install llvm-readobj or run rustup component add llvm-tools")
    pending = {"softscreen.exe", "gst-plugin-scanner.exe", *(p for p in FILES if p.startswith("plugins/"))}
    seen = set()
    while pending:
        path = pending.pop()
        if path in seen:
            continue
        seen.add(path)
        headers = subprocess.check_output([readobj, "--coff-imports", path], cwd=root, text=True).splitlines()
        if "Format: COFF-x86-64" not in headers:
            raise ValueError(f"Expected an x64 PE image: {path}")
        # LLVM lists ordinary imports and delay imports under the same Name field.
        for line in headers:
            if not line.startswith("  Name: "):
                continue
            dll = line.split()[-1].lower()
            if dll in FILES:
                pending.add(dll)
            elif not (dll.startswith(("api-ms-win-", "ext-ms-win-")) or dll.removesuffix(".dll") in SYSTEM):
                raise ValueError(f"{path} imports an unaccounted DLL: {dll}")
    if seen != FILES.keys() | {"softscreen.exe"}:
        raise ValueError(f"Unreferenced Windows runtime files: {sorted(FILES.keys() - seen)}")


def bundle(root, sdk):
    versions = dict(line.split(maxsplit=1) for line in (sdk / "share/versions.txt").read_text().splitlines())
    if versions["gstreamer-1.0"] != SDK_VERSION:
        raise ValueError(f"Expected the official GStreamer {SDK_VERSION} MSVC x64 SDK")
    inventory = json.loads((root / "dependencies.json").read_bytes())
    (root / "plugins").mkdir()
    with urllib.request.urlopen(CRT_PACKAGE["package"], timeout=60) as response:
        archive = response.read()
    if hashlib.sha256(archive).hexdigest() != CRT_DIGEST:
        raise ValueError("Incorrect Microsoft VC redistributable checksum")
    with zipfile.ZipFile(io.BytesIO(archive)) as z:
        crt = {name: z.read(f"Contents/VC/Redist/MSVC/14.44.35112/x64/Microsoft.VC143.CRT/{name}")
               for name in COMPONENTS[CRT]}
    for path, digest in FILES.items():
        if path in crt:
            data = crt[path]
        else:
            directory = sdk / "bin"
            if path.startswith("plugins/"):
                directory = sdk / "lib/gstreamer-1.0"
            elif path.endswith(".exe"):
                directory = sdk / "libexec/gstreamer-1.0"
            data = (directory / Path(path).name).read_bytes()
        if hashlib.sha256(data).hexdigest() != digest:
            raise ValueError(f"Incorrect pinned runtime file: {path}")
        (root / path).write_bytes(data)
    verify_imports(root)

    for component, files in COMPONENTS.items():
        if component == CRT:
            licenses = [ROOT / "packaging/notices/VC-Redist-LICENSE.rtf"]
        elif component == "gst-plugins-good-1.0":
            licenses = [ROOT / "packaging/notices/GStreamer-plugins-good-COPYING.txt"]
        else:
            licenses = sorted((sdk / "share/licenses" / component).rglob("*"))
        notices = []
        for license in licenses:
            if license.is_file():
                relative = f"notices/windows/{component}/{license.name}"
                (root / relative).parent.mkdir(parents=True, exist_ok=True)
                data = license.read_bytes()
                (root / relative).write_bytes(data)
                notices.append({"file": relative, "sha256": hashlib.sha256(data).hexdigest()})
        if not notices:
            raise ValueError(f"Missing runtime license: {component}")
        origin = CRT_PACKAGE if component == CRT else provenance(component, versions[component])
        inventory["bundled"].append({"name": component, **origin, "files": files, "notices": notices})
    (root / "dependencies.json").write_text(json.dumps(inventory, indent=2) + "\n", encoding="utf-8")


def check_archive(files, read):
    if {p for p in files if p.lower().endswith((".exe", ".dll")) or p.startswith("plugins/")} != (
            FILES.keys() | {"softscreen.exe"}):
        raise ValueError("Unexpected Windows executable, DLL, or plugin set")
    inventory = {item["name"]: item for item in json.loads(read("dependencies.json"))["bundled"]}
    for component, paths in COMPONENTS.items():
        item = inventory[component]
        origin = CRT_PACKAGE if component == CRT else provenance(component, item["version"])
        if item != {"name": component, **origin, "files": paths, "notices": item["notices"]}:
            raise ValueError(f"Incorrect Windows dependency inventory for {component}")
    for path, digest in FILES.items():
        if hashlib.sha256(read(path)).hexdigest() != digest:
            raise ValueError(f"Incorrect pinned Windows runtime file: {path}")
