#!/bin/sh
# Prepares the files that GoReleaser packs for Homebrew (.goreleaser.yaml):
# the program of each AppImage in dist/, where Cargo would put it, and the
# source of the FFmpeg that both are linked with, as vcpkg downloads it.
set -eu

port=$PWD/vendor/vcpkg/ports/ffmpeg
dist=$PWD/dist
# The AppImage that runs on the computer of the release.
own=$(echo "$dist"/*_amd64.AppImage)
chmod +x "$own"

# Unpacks the AppImage whose name ends in $1, for the processor that Rust calls
# $2. The AppImage for ARM does not run on x86-64, so the other one unpacks it.
unpack() {
    folder=target/$2-unknown-linux-gnu/release
    rm -rf "$folder/squashfs-root"
    mkdir -p "$folder"
    (cd "$folder" && TARGET_APPIMAGE=$(echo "$dist"/*_"$1".AppImage) "$own" --appimage-extract > /dev/null)
    cp "$folder/squashfs-root/usr/bin/ipkvm-os-services" "$folder"
}
unpack amd64 x86_64
unpack arm64 aarch64

version=$(jq -r .version "$port/vcpkg.json")
source=target/ffmpeg-source.tar.gz
curl --fail --silent --show-error --location --output "$source" \
    "https://github.com/ffmpeg/ffmpeg/archive/n$version.tar.gz"
echo "$(sed -n 's/^ *SHA512 //p' "$port/portfile.cmake")  $source" | sha512sum --check
