"""Record the Cargo and sender dependencies and copy their license files."""
import hashlib
import json
from pathlib import Path
import re
import shutil
import subprocess

LINUX_TARGET = "x86_64-unknown-linux-gnu"

DESKTOP_RUNTIME = {
    LINUX_TARGET: "Install the distribution's GStreamer runtime and its base, good, bad, "
                  "libnice, and PipeWire plugins.",
    "aarch64-apple-darwin": "`Softscreen.app` includes the Apple Silicon GStreamer 1.28.9 runtime.",
}

# Crates that ship no notices and share their upstream repository's fallback
# directory under `packaging/notices/crates/`.
SHARED_NOTICES = {
    **dict.fromkeys(("ecolor", "egui-wgpu", "egui-winit", "emath", "epaint"), "egui"),
    **dict.fromkeys((
        "block2", "dispatch2", "objc-sys", "objc2-app-kit", "objc2-audio-toolbox",
        "objc2-core-audio", "objc2-core-audio-types",
        "objc2-core-foundation", "objc2-core-graphics", "objc2-core-media", "objc2-core-video",
        "objc2-encode", "objc2-foundation", "objc2-io-kit", "objc2-metal", "objc2-quartz-core",
        "objc2-screen-capture-kit",
    ), "objc2"),
}


def record(output, target=LINUX_TARGET):
    rust = subprocess.check_output(["rustc", "--version", "--verbose"], text=True).strip()
    host = re.search(r"^host: (\S+)$", rust, re.MULTILINE)[1]
    # Build scripts and proc macros run on the host, so their dependencies
    # resolve for the host platform rather than the target.
    metadata = json.loads(subprocess.check_output([
        "cargo", "metadata", "--locked", "--format-version", "1",
        "--filter-platform", target, "--filter-platform", host,
    ]))
    tree = subprocess.check_output([
        "cargo", "tree", "--locked", "--color", "never", "--target", target, "--edges", "normal,build",
        "--prefix", "none", "--format", "{p}\t{f}",
    ], text=True)
    selected = {}
    for line in tree.splitlines():
        package, features = line.removesuffix(" (*)").split("\t", 1)
        name, version, *_ = package.split()
        selected.setdefault((name, version.removeprefix("v")), set()).update(
            filter(None, features.split(",")))

    def copy(source, name):
        destination = output / "notices" / name
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(source, destination)
        return {"file": destination.relative_to(output).as_posix(),
                "sha256": hashlib.sha256(destination.read_bytes()).hexdigest()}

    notice_sources = Path("packaging/notices")
    crates = []
    names = set()
    for package in sorted(metadata["packages"], key=lambda p: (p["name"], p["version"])):
        key = (package["name"], package["version"])
        if key not in selected or package["id"] == metadata["resolve"]["root"]:
            continue
        root = Path(package["manifest_path"]).parent
        names.add(package["name"])
        prefix = f"crates/{package['name']}-{package['version']}"
        paths = {path for path in root.iterdir() if path.is_file() and path.name.upper().startswith(
            ("LICENSE", "LICENCE", "COPYING", "NOTICE", "UNLICENSE"))}
        if package["name"] == "ring":
            paths.update(root.glob("src/polyfill/once_cell/LICENSE-*"))
            paths.add(root / "third_party/fiat/LICENSE")
        if package["license_file"]:
            paths.add(root / package["license_file"])
        texts = [copy(path, f"{prefix}/{path.relative_to(root)}") for path in sorted(paths)]
        if not texts:
            project = SHARED_NOTICES.get(package["name"], package["name"])
            texts = [copy(path, f"{prefix}/{path.name}")
                     for path in sorted((notice_sources / "crates" / project).glob("*"))]
        if not texts:
            raise ValueError(f"Missing license files for {package['name']} {package['version']}")
        vcs = root / ".cargo_vcs_info.json"
        crates.append({
            **{key: package[key] for key in ("name", "version", "license", "authors", "repository", "source")},
            "features": sorted(selected[key]),
            "notices": texts,
            "vcs": json.loads(vcs.read_text()) if vcs.is_file() else None,
        })

    sysroot = Path(subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip())
    rust_docs = sysroot / "share/doc/rust"
    rust_notices = [copy(path, "rust/" + str(path.relative_to(rust_docs)))
                    for path in sorted(rust_docs.glob("COPYRIGHT*.html"))
                    + sorted((rust_docs / "licenses").glob("*")) if path.is_file()]
    bundled = [
        {"name": "Inter", "license": "OFL-1.1",
         "notices": [copy(Path("assets/Inter-LICENSE.txt"), "inter/LICENSE.txt")]},
        {"name": "Phosphor Icons", "license": "MIT", "version": "2.1",
         "notices": [copy(Path("assets/Phosphor-LICENSE.txt"), "phosphor/LICENSE.txt")]},
    ]
    if "pipewire" in names:
        bundled.append({"name": "PipeWire SPA headers", "license": "MIT",
                        "notices": [copy(notice_sources / "PipeWire-COPYING.txt", "pipewire-spa/COPYING")]})
    if not rust_notices:
        raise ValueError("Missing Rust toolchain license files")
    web = Path("web")
    lock = web / "package-lock.json"
    javascript = []
    for location, entry in sorted(json.loads(lock.read_bytes())["packages"].items()):
        # Vite emits its modulepreload polyfill and Rolldown's module wrapper.
        if not location or (entry.get("dev") and location not in {
            "node_modules/vite", "node_modules/rolldown",
        }):
            continue
        directory = web / location
        package = json.loads((directory / "package.json").read_bytes())
        if package["version"] != entry["version"]:
            raise ValueError(f"{location} differs from the sender lockfile. Run npm ci in web/.")
        licenses = [copy(path, f"web/{location}/{path.name}") for path in sorted(directory.iterdir())
                    if path.is_file() and path.name.upper().startswith(
                        ("LICENSE", "LICENCE", "COPYING", "NOTICE", "THIRD-PARTY-LICENSE"))]
        if not licenses:
            raise ValueError(f"Missing license files for {location}")
        javascript.append({"name": package["name"], "location": location,
                           **{key: entry[key] for key in ("version", "resolved", "integrity", "license")},
                           "notices": licenses})
    inventory = {"target": target, "rustc": rust, "crates": crates, "bundled": bundled,
                 "rust_notices": rust_notices, "javascript": javascript,
                 "web_lock": copy(lock, "web/package-lock.json")}
    (output / "dependencies.json").write_text(json.dumps(inventory, indent=2) + "\n")
    (output / "DEPENDENCIES.md").write_text(
        "# Dependency inventory\n\n"
        "`dependencies.json` lists the selected Rust dependencies, including build dependencies, "
        "the sender's JavaScript dependencies and bundler helpers, and bundled fonts and native code. "
        "`notices/` contains their license files and the sender's npm lockfile.\n"
        + ("\n" + DESKTOP_RUNTIME[target] + "\n" if target in DESKTOP_RUNTIME else "")
    )
