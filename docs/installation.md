# Installation

Packages, portable archives, and a `SHA256SUMS` checksum file are available on the [Releases page](https://github.com/ryanpetris/softscreen/releases/latest).

Install Softscreen on the receiving device. On the sending device, either install Softscreen or cast directly from desktop Chrome or Brave.

## Supported Platforms

| Platform | Architecture | Minimum Version | Download |
| --- | --- | --- | --- |
| **Linux** | x86-64 | Arch Linux, Ubuntu 26.04, Debian 13, or compatible | `.pkg.tar.zst`, `.deb`, or `.tar.gz` |
| **Windows** | x86-64 | Windows 10 or 11 (1903+ for casting) | `.zip` |
| **macOS** | Apple Silicon (`arm64`) | macOS 13 or newer | `.zip` |
| **Android** | `arm64` | Android 10 or newer | `.apk` |

- [Linux](#linux)
- [Windows](#windows)
- [macOS](#macos)
- [Android](#android)
- [Local Network Discovery](#local-network-discovery)
- [Verifying Downloads](#verifying-downloads)

## Linux

### Distribution Packages

Native packages install `softscreen` on your `PATH`, add an application menu entry and icons, install documentation and third-party notices, and pull in required runtime libraries and GStreamer plugins (`base`, `good`, `bad`, `nice`, and `pipewire`). To upgrade later, download the newer package and run the same install command—your saved settings and receiver certificate are preserved.

- **Arch Linux** (built against glibc 2.43):

  ```sh
  sudo pacman -U softscreen-*-x86_64.pkg.tar.zst
  ```

  If pacman asks for a Vulkan driver, select the provider for your GPU. Select `vulkan-swrast` for software rendering.

- **Ubuntu 26.04 (`resolute`)**:

  ```sh
  sudo apt install ./softscreen_*resolute_amd64.deb
  ```

- **Debian 13 (`trixie`)**:

  ```sh
  sudo apt install ./softscreen_*trixie_amd64.deb
  ```

### Portable Archive (Other Distributions)

`softscreen-<version>-linux-amd64.tar.gz` contains the `softscreen` executable (built against glibc 2.43), desktop entry, icons, documentation, checksums, and third-party notices.

Make sure the [system requirements](#linux-requirements) below are installed on your distribution, then extract the archive and launch `./softscreen` from the extracted folder. On Ubuntu 26.04, install the runtime libraries with:

```sh
sudo apt install libvulkan1 mesa-vulkan-drivers libwayland-client0 libxkbcommon0 \
  libpipewire-0.3-0t64 libasound2t64 gstreamer1.0-plugins-base \
  gstreamer1.0-plugins-good gstreamer1.0-plugins-bad gstreamer1.0-nice \
  gstreamer1.0-pipewire
```

Then extract and launch Softscreen:

```sh
tar -xzf softscreen-<version>-linux-amd64.tar.gz
cd softscreen-<version>-linux-amd64
./softscreen
```

### Linux Requirements

Softscreen on Linux requires:

- **Display and graphics**: A graphical session and a Vulkan driver that supports low-latency mailbox presentation.
- **Screen capture on Wayland**: A running PipeWire server and a ScreenCast portal backend for your desktop environment (for example, `xdg-desktop-portal-gnome` on GNOME).
- **Screen capture on X11**: Softscreen can capture existing screens and windows directly when a portal does not provide them. Install the optional `zenity` package for the X11 screen and window chooser dialogs.
- **System libraries** (for the portable archive; distribution packages install these automatically): Vulkan loader (`libvulkan`), Wayland client (`libwayland-client`), `libxkbcommon`, PipeWire (`libpipewire-0.3`), ALSA (`libasound`), and GStreamer's `base`, `good`, `bad`, `nice`, and `pipewire` plugins.

### Launching

Open **Softscreen** from your application menu or run `softscreen` in a terminal. Run `softscreen --version` to print the installed version.

## Windows

1. Download `softscreen-<version>-windows-amd64.zip` from the [Releases page](https://github.com/ryanpetris/softscreen/releases/latest) and extract it to a folder of your choice (the archive includes the media runtime).
2. Run `softscreen.exe`. You can also run `softscreen --version` from a terminal to check the installed version.

Because `softscreen.exe` is not code-signed, Windows SmartScreen may display a **"Windows protected your PC"** prompt on first launch. Select **More info**, then **Run anyway**. Systems enforcing Smart App Control or strict code-signing policies may block unsigned executables.

### Windows Requirements

- **Graphics**: A GPU driver with Vulkan or DirectX 12 support and mailbox presentation (Softscreen automatically selects a compatible driver).
- **Casting**: Requires Windows 10 version 1903 or newer (or Windows 11).
- **Firewall**: Allow Softscreen on private networks if Windows Firewall prompts you so devices on your local network can connect.

## macOS

1. Download `softscreen-<version>-macos-arm64.zip` from the [Releases page](https://github.com/ryanpetris/softscreen/releases/latest) and unzip it (the bundle includes the media runtime).
2. Move `Softscreen.app` to your **Applications** folder (or `~/Applications`).
3. On first launch, macOS blocks the app because it is ad-hoc signed and not notarized. After trying to open it once, go to **System Settings > Privacy & Security** and click **Open Anyway**. Systems with policies requiring notarized apps cannot launch it.

Alternatively, you can clear the macOS quarantine flag from Terminal:

```sh
xattr -dr com.apple.quarantine /Applications/Softscreen.app
```

### macOS Permissions

- **Local Network**: Allow **Local Network** access if prompted so Softscreen can discover and connect to receivers on your network.
- **Screen Recording**: Casting from macOS requires **Screen Recording** permission under **System Settings > Privacy & Security > Screen & System Audio Recording**. Follow the prompt to relaunch Softscreen if macOS asks.

## Android

1. Download `softscreen-<version>-android-arm64.apk` from the [Releases page](https://github.com/ryanpetris/softscreen/releases/latest) (the APK includes the media runtime).
2. Open the APK on your phone or tablet to install it (allow installing from that source if Android prompts you), or install it from a computer with:

   ```sh
   adb install -r softscreen-<version>-android-arm64.apk
   ```

Open **Softscreen** from your app launcher.

### Updating and Reinstalling

- **In-place updates**: Official release APKs share the same signing key, so newer releases update in place and preserve your settings and receiver certificate.
- **Reinstalling after uninstall**: Uninstalling removes the app's private receiver identity, so a fresh install generates a new receiver certificate. Any desktop Chrome or Brave profile that previously trusted the device will need to remove the old trust entry and [trust the new certificate](usage.md#2-verify-and-trust-the-certificate-in-chrome-or-brave).
- **Graphics**: Requires a device with Vulkan support.

### Verifying the Android APK Signature

Official release APKs are signed with Softscreen's release key. To verify an APK before installing, run `apksigner` (from the Android SDK build-tools):

```sh
apksigner verify --min-sdk-version 29 --print-certs softscreen-<version>-android-arm64.apk
```

Confirm that the signer certificate's SHA-256 digest matches:

```text
972ed7102dc02bebe033d4e409751c05077efd66f95a10752532395414feebd9
```

## Local Network Discovery

Automatic discovery (**Nearby Receivers**) works out of the box on Linux, Windows, macOS, and Android with no extra software or background services to install. On Android, Softscreen advertises over Wi-Fi or Ethernet while in **Receive** mode.

Discovery relies on local network multicast. If your network blocks multicast, you can always connect manually by entering the receiver's address under **Receiver Address**.

## Verifying Downloads

Every release includes a `SHA256SUMS` file with SHA-256 checksums for all published packages and archives. To verify a downloaded file against `SHA256SUMS`:

- **Linux**: `sha256sum --ignore-missing -c SHA256SUMS`
- **macOS**: `shasum -a 256 --ignore-missing -c SHA256SUMS`
- **Windows (PowerShell)**: Run `Get-FileHash <downloaded-file> -Algorithm SHA256` and compare the hash with the matching line in `SHA256SUMS`.

---

Ready to start sharing? Continue to [Using Softscreen](usage.md).
