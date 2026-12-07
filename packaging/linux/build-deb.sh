#!/bin/sh
set -eu
arch=${1:?用法：build-deb.sh amd64或arm64 二进制文件 输出目录}
binary=${2:?缺少可执行文件}
out=${3:?缺少输出目录}
case "$arch" in
    amd64|arm64) ;;
    *) exit 2 ;;
esac
version=$(awk -F '"' '/^version = / {print $2; exit}' Cargo.toml)
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
install -Dm755 "$binary" "$stage/usr/bin/easicam"
install -Dm644 packaging/linux/easicam.desktop "$stage/usr/share/applications/easicam.desktop"
install -Dm644 docs/linux-testing.md "$stage/usr/share/doc/easicam-experimental/linux-testing.md"
mkdir -p "$stage/DEBIAN" "$out"
cat > "$stage/DEBIAN/control" <<CONTROL
Package: easicam-experimental
Version: $version~linux1
Architecture: $arch
Maintainer: EasiCam project <noreply@users.noreply.github.com>
Depends: python3 (>= 3.6), python3-gi, python3-gi-cairo, gir1.2-gtk-3.0, gir1.2-gstreamer-1.0, gstreamer1.0-plugins-base, gstreamer1.0-plugins-good
Description: Experimental EasiCam Linux USB presenter preview and snapshot tool
CONTROL
dpkg-deb -Zxz --root-owner-group --build "$stage" "$out/easicam-experimental_${version}_${arch}.deb"
