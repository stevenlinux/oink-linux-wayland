#!/usr/bin/env bash
# Assemble an Oink AppImage from a release binary.
#
#   packaging/linux/build-appimage.sh <path-to-release-oink> [output.AppImage]
#
# Requires mksquashfs (squashfs-tools) and an AppImage type-2 runtime. Set
# OINK_APPIMAGE_RUNTIME to a local runtime-x86_64, or let the script download
# the official one through the mirror in OINK_APPIMAGE_MIRROR.
set -euo pipefail

binary=${1:?usage: build-appimage.sh <path-to-release-oink> [output.AppImage]}
repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$repo/Cargo.toml" | head -1)
case "$(uname -m)" in
    x86_64) runtime_name=runtime-x86_64; appimage_arch=amd64 ;;
    aarch64|arm64) runtime_name=runtime-aarch64; appimage_arch=aarch64 ;;
    *) echo "unsupported architecture: $(uname -m)" >&2; exit 1 ;;
esac
output=${2:-Oink_${version}_${appimage_arch}.AppImage}
mirror=${OINK_APPIMAGE_MIRROR:-https://ghfast.top/https://github.com}

runtime=${OINK_APPIMAGE_RUNTIME:-}
if [[ -z "$runtime" ]]; then
    runtime="$repo/packaging/linux/$runtime_name"
    if [[ ! -f "$runtime" ]]; then
        echo "downloading AppImage runtime" >&2
        curl -L --fail -o "$runtime" \
            "$mirror/AppImage/type2-runtime/releases/download/continuous/$runtime_name"
    fi
fi
if [[ ! -f "$runtime" ]]; then
    echo "missing AppImage runtime: $runtime" >&2
    exit 1
fi
command -v mksquashfs >/dev/null || {
    echo "mksquashfs missing: install squashfs-tools" >&2
    exit 1
}
[[ -x "$binary" ]] || {
    echo "not an executable: $binary" >&2
    exit 1
}

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
appdir="$work/Oink.AppDir"
mkdir -p "$appdir/usr/bin" "$appdir/usr/lib/oink" \
    "$appdir/usr/share/applications" "$appdir/usr/share/icons/hicolor/256x256/apps"

install -m 0755 "$binary" "$appdir/usr/bin/oink"
install -m 0644 "$repo/packaging/linux/71-oink-input.rules" "$appdir/usr/lib/oink/"
install -m 0755 "$repo/packaging/linux/install-input-permissions.sh" "$appdir/usr/lib/oink/"

icon="$repo/apps/oink/src-tauri/icons/128x128@2x.png"
install -m 0644 "$icon" "$appdir/oink.png"
ln -s oink.png "$appdir/.DirIcon"
install -m 0644 "$icon" "$appdir/usr/share/icons/hicolor/256x256/apps/oink.png"

cat > "$appdir/AppRun" <<'EOF'
#!/bin/sh
HERE="$(dirname "$(readlink -f "$0")")"
export PATH="$HERE/usr/bin:$PATH"
exec "$HERE/usr/bin/oink" "$@"
EOF
chmod 0755 "$appdir/AppRun"

cat > "$appdir/oink.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Oink
Comment=Share keyboard, mouse, clipboard and files between computers
Exec=oink
Icon=oink
Terminal=false
Categories=Utility;Network;
StartupWMClass=oink-ui
X-AppImage-Version=$version
EOF
install -m 0644 "$appdir/oink.desktop" "$appdir/usr/share/applications/oink.desktop"

mksquashfs "$appdir" "$work/oink.squashfs" -root-owned -noappend -comp gzip -quiet >/dev/null
cat "$runtime" "$work/oink.squashfs" > "$output"
chmod 0755 "$output"
echo "built $output"
