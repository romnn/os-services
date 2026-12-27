#!/bin/sh
# Prepares the artifacts of build.yml in dist/ for GoReleaser (.goreleaser.yaml),
# and fails when a file is missing.
set -eu

# GoReleaser would leave out a missing installer without a word.
ls dist/linux-x86_64/*.AppImage dist/linux-arm64/*.AppImage \
    dist/windows-x86_64/*.exe dist/windows-arm64/*.exe

# Unpacks the archive of the artifact $1 for the target $2, with the command
# where Cargo would put it.
unpack() {
    release=target/$2/release
    rm -rf "$release/tree"
    mkdir -p "$release/tree"
    tar -xzf dist/"$1"/*.tar.gz -C "$release/tree"
    mv "$release/tree/bin/ipkvm-os-services" "$release"
    rmdir "$release/tree/bin"
}
unpack linux-x86_64 x86_64-unknown-linux-gnu
unpack linux-arm64 aarch64-unknown-linux-gnu
unpack macos-x86_64 x86_64-apple-darwin
unpack macos-arm64 aarch64-apple-darwin

# The source of the FFmpeg that the programs are linked with, as vcpkg
# downloads it.
port=vendor/vcpkg/ports/ffmpeg
version=$(jq -r .version "$port/vcpkg.json")
source=target/ffmpeg-source.tar.gz
curl --fail --silent --show-error --location --output "$source" \
    "https://github.com/ffmpeg/ffmpeg/archive/n$version.tar.gz"
echo "$(sed -n 's/^ *SHA512 //p' "$port/portfile.cmake")  $source" | sha512sum --check
