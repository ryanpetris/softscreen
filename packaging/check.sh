#!/usr/bin/env bash
# Install and remove the package in a fresh runtime container.
set -euo pipefail
kind=$1
version=$SOFTSCREEN_VERSION
unset DISPLAY WAYLAND_DISPLAY

require_absent() {
  if "$@" >/dev/null 2>&1; then
    echo 'Expected softscreen to be absent from the package database' >&2
    exit 1
  fi
}

case "$kind" in
  arch)
    require_absent pacman -Qq softscreen
    pacman -Syu --noconfirm --needed python vulkan-swrast
    # The base image skips package documentation to save space.
    sed -i '/^NoExtract.*usr\/share\/doc\/\*/a NoExtract = !usr/share/doc/softscreen/*' /etc/pacman.conf
    pacman -U --noconfirm /input.pkg.tar.zst
    python3 tools/check_linux_package.py "$kind" "$version"
    pacman -R --noconfirm softscreen
    require_absent pacman -Qq softscreen
    ;;
  trixie|resolute)
    require_absent dpkg-query -W softscreen
    export DEBIAN_FRONTEND=noninteractive
    apt-get update
    # The Ubuntu base image filters package documentation.
    apt-get install -y --no-install-recommends \
      -o 'DPkg::Options::=--path-include=/usr/share/doc/softscreen/*' \
      python3 gstreamer1.0-tools /input.deb
    python3 tools/check_linux_package.py "$kind" "$version"
    apt-get purge -y softscreen
    require_absent dpkg-query -W softscreen
    ;;
  tar)
    export DEBIAN_FRONTEND=noninteractive
    apt-get update
    apt-get install -y --no-install-recommends python3 libvulkan1 mesa-vulkan-drivers \
      libwayland-client0 libxkbcommon0 libpipewire-0.3-0t64 libasound2t64 \
      gstreamer1.0-tools gstreamer1.0-plugins-base gstreamer1.0-plugins-good \
      gstreamer1.0-plugins-bad gstreamer1.0-nice gstreamer1.0-pipewire
    python3 tools/check_release_archive.py /input.tar.gz "$version"
    work=$(mktemp -d)
    tar -xzf /input.tar.gz -C "$work" --strip-components=1
    (cd "$work" && python3 /src/tools/check_linux_package.py "$kind" "$version")
    rm -r "$work"
    test ! -e "$work"
    exit
    ;;
  *)
    echo "Unknown package type: $kind" >&2
    exit 1
    ;;
esac

for path in /usr/bin/softscreen /usr/share/doc/softscreen /usr/share/licenses/softscreen \
    /usr/share/applications/dev.petris.softscreen.desktop \
    /usr/share/icons/hicolor/512x512/apps/dev.petris.softscreen.png \
    /usr/share/icons/hicolor/scalable/apps/dev.petris.softscreen.svg; do
  if [ -e "$path" ]; then
    echo "Package removal left $path" >&2
    exit 1
  fi
done
