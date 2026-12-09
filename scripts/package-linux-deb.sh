#!/usr/bin/env bash
set -euo pipefail

# Packages Sweet IME for Debian / Ubuntu (.deb) with fcitx5 addon, IBus engine,
# settings app, system dictionary, themes, icons, and licenses under /usr.
#
# Usage: scripts/package-linux-deb.sh <arch> [output-deb]
# Example: scripts/package-linux-deb.sh x86_64 out/SweetIME-Linux-x86_64.deb

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=scripts/lib-package-linux.sh
source "$SCRIPT_DIR/lib-package-linux.sh"

ARCH="${1:-$(uname -m)}"
OUT="${2:-out/SweetIME-Linux-${ARCH}.deb}"

case "$ARCH" in
    x86_64|amd64)
        DEB_ARCH="amd64"
        MULTIARCH="x86_64-linux-gnu"
        ;;
    aarch64|arm64)
        DEB_ARCH="arm64"
        MULTIARCH="aarch64-linux-gnu"
        ;;
    *)
        echo "ERROR: unsupported architecture for .deb: $ARCH" >&2
        exit 1
        ;;
esac

RAW_VERSION="$(sweet_workspace_version)"
if [ -z "$RAW_VERSION" ]; then
    echo "ERROR: could not read workspace version from Cargo.toml" >&2
    exit 1
fi
# Debian sorts '~' before the release version (2.0.0~alpha.1 < 2.0.0).
DEB_VERSION="${RAW_VERSION//-/\~}"

STAGE_DIR="$(mktemp -d)"
trap 'rm -rf "$STAGE_DIR"' EXIT

DEB_ROOT="$STAGE_DIR/pkg"
mkdir -p "$DEB_ROOT/DEBIAN" "$(dirname "$OUT")"

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
sweet_ensure_system_dict "$STAGE_DIR"
sweet_stage_usr_tree "$DEB_ROOT" "lib/${MULTIARCH}"

# Compute shared-library dependencies from the staged ELF binaries.
SHLIB_WORK="$STAGE_DIR/shlib-work"
mkdir -p "$SHLIB_WORK/debian"
cat > "$SHLIB_WORK/debian/control" <<'EOF'
Source: sweet-ime

Package: sweet-ime
Architecture: any
EOF

DEB_DEPS="$(
    cd "$SHLIB_WORK"
    dpkg-shlibdeps -O \
        "$DEB_ROOT/usr/lib/${MULTIARCH}/fcitx5/sweetime.so" \
        "$DEB_ROOT/usr/lib/${MULTIARCH}/fcitx5/sweetui.so" \
        "$DEB_ROOT/usr/libexec/ibus-engine-sweetime" \
        "$DEB_ROOT/usr/bin/sweet-settings" \
        "$DEB_ROOT/usr/bin/sweet-server" \
        "$DEB_ROOT/usr/bin/sweet-core-server" \
        "$DEB_ROOT/usr/bin/sweet-zenz-pack" \
    | sed -n 's/^shlibs:Depends=//p'
)"
if [ -z "$DEB_DEPS" ]; then
    echo "ERROR: dpkg-shlibdeps produced empty Depends" >&2
    exit 1
fi

INSTALLED_SIZE="$(du -sk "$DEB_ROOT/usr" | cut -f1)"

cat > "$DEB_ROOT/DEBIAN/control" <<EOF
Package: sweet-ime
Version: ${DEB_VERSION}
Section: utils
Priority: optional
Architecture: ${DEB_ARCH}
Installed-Size: ${INSTALLED_SIZE}
Depends: ${DEB_DEPS}
Recommends: curl, libnotify-bin, xdg-utils
Suggests: fcitx5 | ibus
Maintainer: Sweet IME <https://github.com/frost-1256/sweet-ime>
Homepage: https://github.com/frost-1256/sweet-ime
Description: Japanese input method with live conversion and optional local AI
 Sweet IME is a Japanese input method for Linux supporting both fcitx5
 (with a custom animated candidate window) and IBus, backed by a Mozc +
 SudachiDict lattice converter and optional on-device zenz neural reranking.
EOF

cat > "$DEB_ROOT/DEBIAN/prerm" <<'EOF'
#!/bin/sh
set -e
if [ -x /usr/bin/sweet-core-server ]; then
    /usr/bin/sweet-core-server --shutdown >/dev/null 2>&1 || true
fi
EOF

cat > "$DEB_ROOT/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor >/dev/null 2>&1 || true
fi
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database -q /usr/share/applications >/dev/null 2>&1 || true
fi
EOF

cat > "$DEB_ROOT/DEBIAN/postrm" <<'EOF'
#!/bin/sh
set -e
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor >/dev/null 2>&1 || true
fi
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database -q /usr/share/applications >/dev/null 2>&1 || true
fi
EOF

chmod 644 "$DEB_ROOT/DEBIAN/control"
chmod 755 "$DEB_ROOT/DEBIAN/prerm" "$DEB_ROOT/DEBIAN/postinst" "$DEB_ROOT/DEBIAN/postrm"

dpkg-deb --root-owner-group -Zxz --build "$DEB_ROOT" "$OUT"
ls -lh "$OUT"
