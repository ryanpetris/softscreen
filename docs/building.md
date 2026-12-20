# Building Softscreen from Source

This guide explains how to compile Softscreen from source and build release packages for Linux, Windows, macOS, and Android.

## Contents

- [Web Sender Prerequisites](#web-sender-prerequisites)
- [TV Streaming Plugins](#tv-streaming-plugins)
- [Linux](#linux)
- [Windows](#windows)
- [macOS](#macos)
- [Android](#android)
- [Build Versioning](#build-versioning)
- [Building Linux Packages with Containers](#building-linux-packages-with-containers)

## Web Sender Prerequisites

Cargo builds the embedded browser sender with Vite and bundles it into the Softscreen binary. Before your first Cargo or Gradle build on any platform, install **Node.js 24 or later** (with `npm`) and run once from the repository root:

```sh
npm --prefix web ci
```

Containerized Linux package builds run this step automatically. See [web/README.md](../web/README.md) for standalone web sender commands.

## TV Streaming Plugins

Google Cast uses VP8 and Opus. DLNA video requires `mpegtsmux`, `h264parse`, and either `openh264enc` or `x264enc`. DLNA audio requires `aacparse` and either `fdkaacenc` or `voaacenc`. Both TV backends use `videorate`.

## Linux

### Prerequisites

- **Rust** (official releases use Rust `1.99.1` via `rustup`).
- **Node.js 24+** and **Python 3**.
- A C compiler, `libclang`, `pkg-config`, and development libraries for ALSA, PipeWire, and GStreamer along with GStreamer runtime plugins.

**Debian and Ubuntu:**

```sh
sudo apt-get install build-essential libclang-dev pkg-config libasound2-dev \
  libpipewire-0.3-dev libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev \
  libgstreamer-plugins-bad1.0-dev gstreamer1.0-tools gstreamer1.0-plugins-base \
  gstreamer1.0-plugins-good gstreamer1.0-plugins-bad gstreamer1.0-nice \
  gstreamer1.0-pipewire
```

**Arch Linux:**

```sh
sudo pacman -S --needed base-devel clang pkgconf alsa-lib libpipewire gstreamer \
  gst-plugins-base-libs gst-plugins-bad-libs gst-plugins-base gst-plugins-good \
  gst-plugins-bad libnice gst-plugin-pipewire
```

### Build and Run

From the repository root, verify that the required GStreamer plugins are installed and launch Softscreen in a graphical session:

```sh
python3 tools/check_gstreamer.py
cargo run --release
```

To build a release executable or run the test suites:

```sh
cargo build --locked --release
cargo test --locked
npm --prefix web test
```

## Windows

Build on a Windows x86-64 machine.

### Prerequisites

- Visual Studio Build Tools with the MSVC C++ toolset and Windows SDK.
- **Node.js 24+** and **Python 3**.
- **Rust** with the `x86_64-pc-windows-msvc` target and `llvm-tools` / `rust-docs` components (official releases use Rust `1.99.1`).
- **GStreamer 1.28.9 MSVC**: Download `gstreamer-1.0-msvc-x86_64-1.28.9.exe` from the [official GStreamer Windows packages](https://gstreamer.freedesktop.org/data/pkg/windows/1.28.9/msvc/) and select **Runtime and development headers**.

### Build and Package

The PowerShell commands below assume GStreamer is installed in `%LOCALAPPDATA%\GStreamer` (adjust `$sdk` if you installed it elsewhere). The packaging script bundles the GStreamer runtime and pinned Microsoft C++ runtime DLLs into `build/release/softscreen-<version>-windows-amd64.zip`. Pass `--sdk <path>` to `tools/package_windows.py` if GStreamer is not on `Path`.

```powershell
$sdk = Join-Path $env:LOCALAPPDATA 'GStreamer'
$env:Path = "$sdk\bin;$env:Path"
$env:PKG_CONFIG = "$sdk\bin\pkg-config.exe"
$env:PKG_CONFIG_PATH = "$sdk\lib\pkgconfig"
$version = if ($env:SOFTSCREEN_VERSION) { $env:SOFTSCREEN_VERSION } else { "0.0.0" }
rustup target add x86_64-pc-windows-msvc
rustup component add llvm-tools rust-docs
cargo build --locked --release --target x86_64-pc-windows-msvc
python -X utf8 tools/package_windows.py target/x86_64-pc-windows-msvc/release/softscreen.exe build/release
python -X utf8 tools/check_release_archive.py "build/release/softscreen-${version}-windows-amd64.zip" $version
```

## macOS

Build on an Apple Silicon Mac.

### Prerequisites

- Xcode Command Line Tools, **Node.js 24+**, and **Python 3**.
- **Rust** with the `aarch64-apple-darwin` target (official releases use Rust `1.99.1`).
- **GStreamer 1.28.9**: Download both `gstreamer-1.0-1.28.9-universal.pkg` and `gstreamer-1.0-devel-1.28.9-universal.pkg` from the [official GStreamer macOS packages](https://gstreamer.freedesktop.org/data/pkg/osx/1.28.9/) and install them in their default location.

### Build and Package

Build the release binary, package and ad-hoc sign `Softscreen.app` into `build/release/softscreen-<version>-macos-arm64.zip`, and verify the archive:

```sh
sdk=/Library/Frameworks/GStreamer.framework/Versions/1.0
export PATH="$sdk/bin:$PATH"
export PKG_CONFIG="$sdk/bin/pkg-config"
export PKG_CONFIG_PATH="$sdk/lib/pkgconfig"
rustup target add aarch64-apple-darwin
MACOSX_DEPLOYMENT_TARGET=13.0 cargo build --locked --release --target aarch64-apple-darwin
python3 tools/package_macos.py target/aarch64-apple-darwin/release/softscreen build/release
python3 tools/check_release_archive.py "build/release/softscreen-${SOFTSCREEN_VERSION:-0.0.0}-macos-arm64.zip" "${SOFTSCREEN_VERSION:-0.0.0}"
```

*(Note: Softscreen checks at runtime for macOS virtual display support used by **Extend**, so directly built bundles are intended for direct distribution rather than the Mac App Store.)*

## Android

Android APKs are built on Linux.

### Prerequisites

- JDK 17 or newer, **Node.js 24+**, Python 3, and `pkg-config`.
- Android SDK with `ANDROID_HOME` set (`sdkmanager` on your `PATH`) and the following packages installed:

  ```sh
  sdkmanager "platform-tools" "platforms;android-36" "build-tools;36.0.0" "ndk;30.0.16248370"
  ```

- **Rust `1.99.1`** with the `aarch64-linux-android` target and `cargo-ndk` `4.1.2`:

  ```sh
  rustup toolchain install 1.99.1 --profile minimal --target aarch64-linux-android
  export RUSTUP_TOOLCHAIN=1.99.1
  cargo install cargo-ndk --version 4.1.2 --locked
  ```

- **GStreamer 1.28.9 Android SDK**: Download the official universal archive, verify its checksum, and extract `arm64/*` (`GSTREAMER_ROOT_ANDROID` points to the directory containing `arm64/`):

  ```sh
  archive=gstreamer-1.0-android-universal-1.28.9.tar.xz
  export GSTREAMER_ROOT_ANDROID="$PWD/build/gstreamer-1.28.9"
  mkdir -p "$GSTREAMER_ROOT_ANDROID"
  curl -fL "https://gstreamer.freedesktop.org/data/pkg/android/1.28.9/$archive" -o "build/$archive"
  echo "04ca3f41c8fc7359c4f92f3705ffee0533890b1f5ea94a49509f1ede0d241a53  build/$archive" | sha256sum -c -
  tar -xJf "build/$archive" -C "$GSTREAMER_ROOT_ANDROID" --wildcards 'arm64/*'
  ```

### Debug APK (Quick Testing)

To build a debug-signed APK (`build/release/softscreen-<version>-android-arm64-debug.apk`) ready for `adb install` without creating a keystore:

```sh
python3 tools/package_android.py debug
```

### Release APK

Build and verify the unsigned release APK (`build/release/softscreen-<version>-android-arm64.apk`):

```sh
python3 tools/package_android.py release
python3 tools/check_release_archive.py "build/release/softscreen-${SOFTSCREEN_VERSION:-0.0.0}-android-arm64.apk" "${SOFTSCREEN_VERSION:-0.0.0}"
```

Android requires release APKs to be signed before installation. Create a keystore once with `keytool` if you don't already have one, then verify alignment and sign with `apksigner` (from `$ANDROID_HOME/build-tools/36.0.0/`):

```sh
apk="build/release/softscreen-${SOFTSCREEN_VERSION:-0.0.0}-android-arm64.apk"
signed="build/release/softscreen-${SOFTSCREEN_VERSION:-0.0.0}-android-arm64-signed.apk"
build_tools="$ANDROID_HOME/build-tools/36.0.0"
"$build_tools/zipalign" -c -P 16 4 "$apk"
keytool -genkeypair -v -keystore my-release.jks -alias softscreen -keyalg RSA -keysize 2048 -validity 10000
"$build_tools/apksigner" sign --ks my-release.jks --v4-signing-enabled false --out "$signed" "$apk"
"$build_tools/apksigner" verify --verbose "$signed"
```

Keep and reuse the same keystore if you want future self-signed builds to update an installed copy in place.

## Build Versioning

Source manifests default to version `0.0.0`. Set `SOFTSCREEN_VERSION` to `MAJOR.MINOR.PATCH` (no `v` prefix or leading zeroes) to embed a version into the executable and packages.

Optional environment variables:

- `SOURCE_DATE_EPOCH`: Unix timestamp in seconds for reproducible package timestamps.
- `SOFTSCREEN_HOMEPAGE`: Package homepage URL override (defaults to `https://github.com/ryanpetris/softscreen`).

For Android builds, `versionCode` is calculated from `SOFTSCREEN_VERSION` as `MAJOR * 1,000,000 + MINOR * 1,000 + PATCH` (for example, `0.3.4` becomes `3004`, and `0.0.0` uses `1`). `MINOR` and `PATCH` may each be up to `999`, and `versionCode` cannot exceed `2,100,000,000`.

## Building Linux Packages with Containers

Linux x86-64 release packages can be built and verified inside clean containers, writing finished artifacts to `build/release/`.

### Prerequisites

- Bash, Python 3, and `just`
- [Docker](https://docs.docker.com/engine/install/) (or Podman by setting `DOCKER=podman`)

**Debian and Ubuntu:**

```sh
sudo apt-get install just python3
```

**Arch Linux:**

```sh
sudo pacman -S just python
```

### Packaging Recipes

Run all recipes from the repository root (run `just` with no arguments to list available recipes):

```sh
export SOFTSCREEN_VERSION=1.2.3
just check-package-host-tar
export HOST_ARCHIVE="build/release/softscreen-$SOFTSCREEN_VERSION-linux-amd64.tar.gz"
just check-package-arch
just DEB_DISTRIBUTION=resolute check-package-deb
unset HOST_ARCHIVE
just DEB_DISTRIBUTION=trixie check-package-deb
```

To build packages without running the verification containers, use `package-host-tar`, `package-host-arch`, and `package-host-deb`.

Available Linux targets:

- **Portable tar archive** (`package-host-tar`): Builds on Ubuntu 26.04 (glibc 2.43) and produces `build/release/softscreen-<version>-linux-amd64.tar.gz`, containing the executable, desktop entry, icons, documentation, checksums, and third-party notices.
- **Arch Linux** (`package-host-arch`): Repackages the portable archive into `build/release/softscreen-<version>-1-x86_64.pkg.tar.zst`. Accepts `HOST_ARCHIVE`.
- **Ubuntu 26.04** (`DEB_DISTRIBUTION=resolute package-host-deb`): Repackages the portable archive into `build/release/softscreen_<version>-1.resolute_amd64.deb`. Accepts `HOST_ARCHIVE`.
- **Debian 13** (`DEB_DISTRIBUTION=trixie package-host-deb`): Compiles against Debian 13 libraries into `build/release/softscreen_<version>-1.trixie_amd64.deb`. Does not accept `HOST_ARCHIVE`.

### What Package Verification Checks

Each `check-package-*` recipe installs or extracts the built artifact in a fresh disposable container and verifies:

- Complete file list, file permissions, and desktop entry metadata.
- Third-party dependency inventory (`dependencies.json`), bundled notices, and SHA-256 hashes.
- Expected Linux x86-64 binary linkage, loadable runtime libraries, and required GStreamer plugins.
- Headless creation of the media elements and PipeWire capture sources by the packaged executable.
- `softscreen --version` output matching `SOFTSCREEN_VERSION`.
- Clean uninstall with no leftover packaged files.
