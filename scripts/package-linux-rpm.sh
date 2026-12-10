#!/usr/bin/env bash
set -euo pipefail

# Packages Sweet IME for RPM-based Linux distributions such as Fedora 41+ (.rpm)
# with fcitx5 addon, IBus engine, settings app, system dictionary, themes, icons,
# and licenses under /usr (with /usr/lib64/fcitx5 for 64-bit RPM distributions).
#
# Usage: scripts/package-linux-rpm.sh <arch> [output-rpm]
# Example: scripts/package-linux-rpm.sh x86_64 out/SweetIME-Linux-x86_64.rpm

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=scripts/lib-package-linux.sh
source "$SCRIPT_DIR/lib-package-linux.sh"

ARCH="${1:-$(uname -m)}"
OUT="${2:-out/SweetIME-Linux-${ARCH}.rpm}"

case "$ARCH" in
    x86_64|amd64)
        RPM_ARCH="x86_64"
        ;;
    aarch64|arm64)
        RPM_ARCH="aarch64"
        ;;
    *)
        echo "ERROR: unsupported architecture for .rpm: $ARCH" >&2
        exit 1
        ;;
esac

RAW_VERSION="$(sweet_workspace_version)"
if [ -z "$RAW_VERSION" ]; then
    echo "ERROR: could not read workspace version from Cargo.toml" >&2
    exit 1
fi
# RPM sorts '~' before the release version (2.0.0~alpha.1 < 2.0.0).
RPM_VERSION="${RAW_VERSION//-/\~}"

STAGE_DIR="$(mktemp -d)"
trap 'rm -rf "$STAGE_DIR"' EXIT

STAGE_ROOT="$STAGE_DIR/stage"
RPM_TOP="$STAGE_DIR/rpmbuild"
mkdir -p "$STAGE_ROOT" "$RPM_TOP"/{BUILD,BUILDROOT,RPMS,SOURCES,SPECS,SRPMS} "$(dirname "$OUT")"

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
sweet_ensure_system_dict "$STAGE_DIR"
sweet_stage_usr_tree "$STAGE_ROOT" "lib64"

cat > "$RPM_TOP/SPECS/sweet-ime.spec" <<EOF
%global debug_package %{nil}
%global _build_id_links none
%global __os_install_post %{nil}
%global __provides_exclude_from ^/usr/lib64/fcitx5/.*\\.so$
%define _binary_payload w2.xzdio

Name:           sweet-ime
Version:        ${RPM_VERSION}
Release:        1
Summary:        Japanese input method with live conversion and optional local AI
License:        MIT AND Apache-2.0 AND BSD-3-Clause AND ISC
URL:            https://github.com/frost-1256/sweet-ime
Recommends:     curl
Recommends:     libnotify
Recommends:     xdg-utils
Suggests:       (fcitx5 or ibus)

%description
Sweet IME is a Japanese input method for Linux supporting both fcitx5
(with a custom animated candidate window) and IBus, backed by a Mozc +
SudachiDict lattice converter and optional on-device zenz neural reranking.

%install
rm -rf %{buildroot}
mkdir -p %{buildroot}/usr
cp -a "\$SWEET_STAGE_ROOT/usr/." %{buildroot}/usr/

%preun
if [ -x /usr/bin/sweet-core-server ]; then
    /usr/bin/sweet-core-server --shutdown >/dev/null 2>&1 || true
fi

%post
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor >/dev/null 2>&1 || true
fi
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database -q /usr/share/applications >/dev/null 2>&1 || true
fi

%postun
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor >/dev/null 2>&1 || true
fi
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database -q /usr/share/applications >/dev/null 2>&1 || true
fi

%files
%defattr(-,root,root,-)
/usr/bin/sweet-settings
/usr/bin/sweet-zenz-pack
/usr/bin/sweet-server
/usr/bin/sweet-core-server
/usr/libexec/ibus-engine-sweetime
/usr/lib64/fcitx5/sweetime.so
/usr/lib64/fcitx5/sweetui.so
/usr/share/applications/sweet-settings.desktop
/usr/share/fcitx5/addon/sweetime.conf
/usr/share/fcitx5/addon/sweetui.conf
/usr/share/fcitx5/inputmethod/sweetime.conf
/usr/share/fcitx5/themes/sweet-ime-*
/usr/share/ibus/component/sweetime.xml
/usr/share/icons/hicolor/*/apps/sweet-ime.png
/usr/share/sweet-ime
EOF

SWEET_STAGE_ROOT="$STAGE_ROOT" rpmbuild -bb \
    --target "$RPM_ARCH" \
    --define "_topdir $RPM_TOP" \
    --define "_libdir /usr/lib64" \
    --define "_libexecdir /usr/libexec" \
    "$RPM_TOP/SPECS/sweet-ime.spec"

BUILT_RPM="$(find "$RPM_TOP/RPMS" -name '*.rpm' -type f | head -n 1)"
if [ -z "$BUILT_RPM" ] || [ ! -f "$BUILT_RPM" ]; then
    echo "ERROR: rpmbuild did not produce an .rpm file" >&2
    exit 1
fi
cp -f "$BUILT_RPM" "$OUT"
ls -lh "$OUT"
