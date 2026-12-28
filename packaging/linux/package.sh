#!/usr/bin/env bash
# Builds the AppImage from the release build and the staged libdrmtap.
# `cargo xtask package` runs it in two steps and writes the notices into the
# AppDir between them:
#   package.sh deploy    copies the program, libdrmtap and the libraries they
#                        need into target/release/appdir
#   package.sh appimage  packs target/release/appdir into an AppImage in
#                        target/release/bundle/appimage
set -euo pipefail
umask 022
cd "$(dirname "$0")/../.."
version=$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -1)
output="$PWD/target/release/bundle"
appdir="$PWD/target/release/appdir"
bundled="$appdir/usr/lib/ipkvm-os-services"
cache="${XDG_CACHE_HOME:-$HOME/.cache}/ipkvm-os-services-packaging"
machine=$(uname -m)
arch=$(dpkg --print-architecture)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

case "${1:-}" in
  deploy)
    rm -rf "$appdir"
    mkdir -p "$bundled"
    install -m755 packaging/linux/drmtap/drmtap-helper "$bundled/"
    library=$(find packaging/linux/drmtap -name "libdrmtap.so.0.*" | head -1)
    install -m644 "$library" "$bundled/libdrmtap.so.0"
    # What packs the AppImage, and the runtime at its start, whose version is in
    # the notices too (xtask/src/notices/appimage.rs). Each is a fixed release,
    # and a cached copy is checked as well.
    sums=$(grep -e "-$machine" <<'EOF'
c20cd71e3a4e3b80c3483cef793cda3f4e990aca14014d23c544ca3ce1270b4d  linuxdeploy-x86_64.AppImage
620095110d693282b8ebeb244a95b5e911cf8f65f76c88b4b47d16ae6346fcff  linuxdeploy-aarch64.AppImage
2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d  runtime-x86_64
00cbdfcf917cc6c0ff6d3347d59e0ca1f7f45a6df1a428a0d6d8a78664d87444  runtime-aarch64
EOF
    )
    mkdir -p "$cache"
    if ! (cd "$cache" && sha256sum --check --status <<< "$sums" 2> /dev/null); then
      curl -fL --retry 3 --output-dir "$cache" --remote-name-all \
        "https://github.com/linuxdeploy/linuxdeploy/releases/download/1-alpha-20251107-1/linuxdeploy-$machine.AppImage" \
        "https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-$machine"
      (cd "$cache" && sha256sum --check --quiet <<< "$sums")
    fi
    chmod +x "$cache/linuxdeploy-$machine.AppImage"
    ;;
  appimage)
    mkdir -p "$output/appimage"
    ;;
  *)
    echo "usage: $0 deploy|appimage" >&2
    exit 2
    ;;
esac

cat > "$work/ipkvm-os-services.desktop" <<'EOF'
[Desktop Entry]
Type=Application
Name=IP-KVM OS Services
Exec=ipkvm-os-services
Icon=ipkvm-os-services
Categories=Utility;
Terminal=false
EOF
export APPIMAGE_EXTRACT_AND_RUN=1
export LDAI_RUNTIME_FILE="$cache/runtime-$machine"
export OUTPUT="$output/appimage/IP-KVM-OS-Services_${version}_$arch.AppImage"
arguments=(
  --appdir "$appdir" --executable target/release/ipkvm-os-services
  --deploy-deps-only "$bundled"
  --desktop-file "$work/ipkvm-os-services.desktop"
  --icon-file packaging/icons/icon.png --icon-filename ipkvm-os-services
  # The host supplies VAAPI and EGL/GLES alongside its GPU driver.
  --exclude-library 'libva*' --exclude-library 'libEGL*'
  --exclude-library 'libGLES*'
)
if [[ "$1" == appimage ]]; then
  arguments+=(--output appimage)
fi
"$cache/linuxdeploy-$machine.AppImage" --appimage-extract-and-run "${arguments[@]}"

# The AppImage runs on glibc 2.35 and newer, as the documentation says. A
# bundled library that needs a newer one would raise that minimum, so the
# build fails instead. Weak symbols do not count.
minimum=2.35
newest=$({ find "$appdir/usr" -type f \( -name '*.so*' -o -perm -u+x \) -exec objdump -T {} + 2>/dev/null || true; } |
    awk '$2 != "w" && match($0, /GLIBC_2\.[0-9]+/) { print substr($0, RSTART + 6, RLENGTH - 6) }' |
    sort -V | tail -1)
if [[ "$(printf '%s\n%s\n' "$newest" "$minimum" | sort -V | tail -1)" != "$minimum" ]]; then
    echo "the AppImage needs glibc $newest, more than the minimum $minimum in the documentation" >&2
    exit 1
fi
