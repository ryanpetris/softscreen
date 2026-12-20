<p align="center">
  <img src="packaging/icons/app.svg" width="112" alt="Softscreen logo">
</p>

<h1 align="center">Softscreen</h1>

<p align="center">
  <strong>Turn your computer, phone, or tablet into a wireless display.</strong>
</p>

<p align="center">
  Softscreen is a lightweight, local-network screen sharing app for Linux, Windows, macOS, and Android.
  Share your screen, a single window, or a temporary extended display between Softscreen devices—or cast straight from desktop Chrome or Brave—with no cloud, no accounts, and controls that stay out of your way.
</p>

<p align="center">
  <a href="https://github.com/ryanpetris/softscreen/releases/latest"><img src="https://img.shields.io/github/v/release/ryanpetris/softscreen?label=latest" alt="Latest release"></a>
  <img src="https://img.shields.io/badge/platform-Linux%20%7C%20Windows%20%7C%20macOS%20%7C%20Android-informational" alt="Platform: Linux, Windows, macOS, and Android">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue" alt="MIT license"></a>
</p>

<p align="center">
  <a href="https://github.com/ryanpetris/softscreen/releases/latest"><b>Download</b></a>
  &nbsp;|&nbsp;
  <a href="#installation">Installation</a>
  &nbsp;|&nbsp;
  <a href="#quick-start">Quick Start</a>
  &nbsp;|&nbsp;
  <a href="#documentation">Documentation</a>
</p>

## Why Softscreen?

Most screen-sharing tools route through remote servers, require accounts, or bundle heavy remote-desktop suites. Softscreen is built for one thing: **fast, private screen sharing directly over your local network**.

- **Direct and private**: Between Softscreen peers, signaling uses HTTPS over your local Wi-Fi or Ethernet, and media travels directly over encrypted WebRTC.
- **Cross-platform, plus browser casting**: Run Softscreen in **Cast** or **Receive** mode on Linux, Windows, macOS (Apple Silicon), and Android, or cast directly from desktop Chrome or Brave with no app install on the sending computer.
- Native Linux, Windows, macOS, and Android senders include [Google Cast and DLNA streaming](docs/usage.md#casting-to-a-tv). DLNA streams may be unencrypted.
- **PIN-protected by default**: Receivers display a six-digit PIN so only senders you approve can connect, or turn PIN protection off for instant sharing on a trusted network.
- **Tuned playback modes**: Switch live between **Fast** (lowest latency for interactive use and games), **Balanced** (synced audio and video), and **Smooth** (extra audio buffering for movies), with optional playback audio.
- **Wireless extended display**: Add a temporary virtual display on supported Linux Wayland desktops and macOS so you can drag windows onto another screen.
- **Controls that stay out of the way**: Use the compact header bar when you want quick access, or switch to edge-to-edge **Immersive** and fullscreen modes with auto-hiding controls.
- **Flexible scaling, zoom, and pan**: Choose **Fit**, **Fill**, **Stretch**, pixel-sharp **Integer**, or **1:1** scaling, rotate in 90° steps or mirror, and zoom or pan whenever you want a closer look.
- **One-click frame copy and live stats**: Copy a full-resolution frame straight to your clipboard without UI overlays, and toggle a compact stats overlay to monitor FPS, playback timing, bitrate, and packet loss.

## Installation

Download the latest package for your platform from the [Releases page](https://github.com/ryanpetris/softscreen/releases/latest):

- **Linux (x86-64)**:
  - **Arch Linux**: `sudo pacman -U softscreen-*-x86_64.pkg.tar.zst`
  - **Ubuntu 26.04**: `sudo apt install ./softscreen_*resolute_amd64.deb`
  - **Debian 13**: `sudo apt install ./softscreen_*trixie_amd64.deb`
  - **Other distributions**: Extract `softscreen-<version>-linux-amd64.tar.gz` and run `./softscreen`.
- **Windows (10 & 11, x86-64)**: Extract `softscreen-<version>-windows-amd64.zip` and run `softscreen.exe`.
- **macOS (13+, Apple Silicon)**: Unzip `softscreen-<version>-macos-arm64.zip`, drag `Softscreen.app` into **Applications**, and allow it in **System Settings > Privacy & Security** on first launch.
- **Android (10+, arm64)**: Open `softscreen-<version>-android-arm64.apk` on your device to install it, or run `adb install -r softscreen-<version>-android-arm64.apk`.

See the [Installation Guide](docs/installation.md) for system requirements, permissions, and download verification.

## Quick Start

Connect both devices to the same local Wi-Fi or Ethernet network. Softscreen opens in **Cast** by default and remembers your last mode.

### Cast Between Two Softscreen Apps

1. Open Softscreen on the receiver, select **Receive**, and read its network address and six-digit **Connection PIN**.
2. Select **Cast** on the sender. Choose the receiver under **Nearby Receivers**, or enter its address under **Receiver Address** and select **Connect**.
3. **Verify and share**: Enter the six-digit PIN if prompted, choose a source (and optionally turn on **Include Playback Audio**), and select **Start Sharing**.

Once connected, your screen appears on the receiver automatically—no action is needed at the receiving device.

### Cast from Desktop Chrome or Brave

1. Select **Receive** on the receiver, then [export, verify, and import its certificate](docs/usage.md#casting-from-chrome-or-brave) into your sending Chrome or Brave profile.
2. **Open the receiver URL**: Enter the receiver's address (`IP:port`) or open the full URL from **Receiver** > **Browser Setup** > **Browser Link**.
3. **Verify and share**: Enter the six-digit PIN if prompted, click **Share**, and choose a tab, window, or screen.

### Everyday Controls

| Action | Linux & Windows | macOS | Android |
| --- | --- | --- | --- |
| Show / hide controls | Header bar, or move mouse in Immersive / fullscreen | Header bar, or move mouse in fullscreen | Tap the screen |
| Toggle fullscreen | `F11` | `F11` | Always fullscreen |
| Copy frame to clipboard | `Ctrl+C` | `Cmd+C` | Copy button (or `Ctrl+C`) |
| Zoom in / out / reset | Scroll wheel, `Ctrl++` / `Ctrl+-` / `Ctrl+0` | Scroll wheel, `Cmd++` / `Cmd+-` / `Cmd+0` | Pinch to zoom |
| Pan zoomed video | Click and drag | Click and drag | Drag with one finger |
| Close menus / dialog / panel / fullscreen | `Esc` | `Esc` | **Back** |

For full details on receiver setup, browser casting, playback modes, layouts, scaling, stats, and settings, see [Using Softscreen](docs/usage.md).

## Documentation

- [Installation Guide](docs/installation.md) — Supported platforms, packages, permissions, and download verification
- [Using Softscreen](docs/usage.md) — Receiver setup, app and browser casting, playback modes, layouts, scaling, stats, shortcuts, and settings
- [Building from Source](docs/building.md) — Compiling Softscreen and building packages yourself
- [Protocol Specification](docs/protocol.md) — Softscreen v1 signaling, security model, and media transport

## License

Softscreen (with viewer code adapted from Softsink) is licensed under the [MIT License](LICENSE). Release packages include third-party license notices in `notices/` and `DEPENDENCIES.md`.
