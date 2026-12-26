#!/bin/sh
# Prepares the files that GoReleaser packs for Homebrew (.goreleaser.yaml):
# the program of the AppImage in dist/, where Cargo would put it, and the
# source of the FFmpeg that it is linked with, as vcpkg downloads it.
set -eu

port=$PWD/vendor/vcpkg/ports/ffmpeg
appimage=$(echo "$PWD"/dist/*.AppImage)
rm -rf target/x86_64-unknown-linux-gnu/release
mkdir -p target/x86_64-unknown-linux-gnu/release
cd target/x86_64-unknown-linux-gnu/release

"$appimage" --appimage-extract > /dev/null
cp squashfs-root/usr/bin/ipkvm-os-services .

version=$(jq -r .version "$port/vcpkg.json")
curl --fail --silent --show-error --location --output ffmpeg-source.tar.gz \
    "https://github.com/ffmpeg/ffmpeg/archive/n$version.tar.gz"
echo "$(sed -n 's/^ *SHA512 //p' "$port/portfile.cmake")  ffmpeg-source.tar.gz" | sha512sum --check
