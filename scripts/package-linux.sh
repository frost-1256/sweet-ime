#!/usr/bin/env bash
set -euo pipefail

# Packages Sweet IME for Linux (fcitx5 addon, IBus engine, settings app, dictionary, themes,
# icons, licenses, and an installer script) into a portable .tar.gz archive.
#
# Usage: scripts/package-linux.sh <arch> [output-tarball]
# Example: scripts/package-linux.sh x86_64 out/SweetIME-Linux-x86_64.tar.gz

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=scripts/lib-package-linux.sh
source "$SCRIPT_DIR/lib-package-linux.sh"

ARCH="${1:-$(uname -m)}"
OUT="${2:-out/SweetIME-Linux-${ARCH}.tar.gz}"
PREFIX="/usr/local"
BUILD_DIR="${BUILD_DIR:-target/fcitx5-cmake}"
IBUS_BUILD_DIR="${IBUS_BUILD_DIR:-target/ibus-cmake}"
STAGE_DIR="$(mktemp -d)"
trap 'rm -rf "$STAGE_DIR"' EXIT

PKG_ROOT="$STAGE_DIR/sweet-ime-linux-${ARCH}"
mkdir -p "$PKG_ROOT" "$(dirname "$OUT")"

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"

# Build system.dict if not already present (e.g. restored from CI cache).
sweet_ensure_system_dict "$STAGE_DIR"

# Build the fcitx5 addon via CMake.
# Use bare "sweet-settings" so execvp resolves it via PATH regardless of --prefix.
cmake -S crates/fcitx5 -B "$BUILD_DIR" \
    -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_INSTALL_PREFIX="$PREFIX" \
    -DCMAKE_INSTALL_LIBDIR=lib \
    -DSWEET_DATADIR="${PREFIX}/share/sweet-ime" \
    -DSWEET_SETTINGS:STRING="sweet-settings"
if ! grep -qx 'SWEET_SETTINGS:STRING=sweet-settings' "$BUILD_DIR/CMakeCache.txt"; then
    echo "SWEET_SETTINGS must stay a bare name for PATH lookup" >&2
    grep '^SWEET_SETTINGS' "$BUILD_DIR/CMakeCache.txt" >&2
    exit 1
fi
cmake --build "$BUILD_DIR" -j"$(nproc)"
DESTDIR="$PKG_ROOT" cmake --install "$BUILD_DIR"

cmake -S crates/ibus -B "$IBUS_BUILD_DIR" \
    -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_INSTALL_PREFIX="$PREFIX" \
    -DCMAKE_INSTALL_LIBEXECDIR=libexec \
    -DSWEET_DATADIR="${PREFIX}/share/sweet-ime" \
    -DSWEET_SETTINGS:STRING=sweet-settings
cmake --build "$IBUS_BUILD_DIR" -j"$(nproc)"
DESTDIR="$PKG_ROOT" cmake --install "$IBUS_BUILD_DIR"

# Flatten DESTDIR/$PREFIX into $PKG_ROOT/files so install.sh can target any prefix.
mkdir -p "$PKG_ROOT/files"
cp -a "$PKG_ROOT/${PREFIX#/}/." "$PKG_ROOT/files/"
rm -rf "$PKG_ROOT/usr"

# Build settings app, zenz packer, HTTP server, and sandboxed core server.
cargo build --release --locked --bin sweet-settings --bin sweet-zenz-pack --bin sweet-server --bin sweet-core-server
install -Dm755 "$CARGO_TARGET_DIR/release/sweet-settings" "$PKG_ROOT/files/bin/sweet-settings"
install -Dm755 "$CARGO_TARGET_DIR/release/sweet-zenz-pack" "$PKG_ROOT/files/bin/sweet-zenz-pack"
install -Dm755 "$CARGO_TARGET_DIR/release/sweet-server" "$PKG_ROOT/files/bin/sweet-server"
install -Dm755 "$CARGO_TARGET_DIR/release/sweet-core-server" "$PKG_ROOT/files/bin/sweet-core-server"

# Dictionary, fcitx5 themes, desktop entry, helper script, licenses.
install -Dm644 data/system.dict "$PKG_ROOT/files/share/sweet-ime/system.dict"
"$CARGO_TARGET_DIR/release/sweet-settings" --write-fcitx-themes "$PKG_ROOT/files/share/fcitx5/themes"
install -Dm644 crates/settings/sweet-settings.desktop "$PKG_ROOT/files/share/applications/sweet-settings.desktop"
install -Dm755 scripts/get-zenz.sh "$PKG_ROOT/files/share/sweet-ime/get-zenz.sh"
install -Dm644 LICENSE "$PKG_ROOT/files/share/sweet-ime/licenses/sweet-ime.txt"
install -Dm644 assets/licenses/english-words.txt "$PKG_ROOT/files/share/sweet-ime/licenses/english-words.txt"
install -Dm644 assets/licenses/sudachidict.txt "$PKG_ROOT/files/share/sweet-ime/licenses/sudachidict.txt"
install -Dm644 assets/licenses/gemoji.txt "$PKG_ROOT/files/share/sweet-ime/licenses/gemoji.txt"
install -Dm644 assets/licenses/emoji-data.txt "$PKG_ROOT/files/share/sweet-ime/licenses/emoji-data.txt"
install -Dm644 assets/licenses/lucide.txt "$PKG_ROOT/files/share/sweet-ime/licenses/lucide.txt"
install -Dm644 assets/licenses/libcrux-ml-dsa.txt "$PKG_ROOT/files/share/sweet-ime/licenses/libcrux-ml-dsa.txt"
install -Dm644 assets/licenses/wayland-protocols.txt "$PKG_ROOT/files/share/sweet-ime/licenses/wayland-protocols.txt"
if [ -f third_party/mozc-data/src/data/dictionary_oss/README.txt ]; then
    install -Dm644 third_party/mozc-data/src/data/dictionary_oss/README.txt \
        "$PKG_ROOT/files/share/sweet-ime/licenses/dictionary-oss.txt"
fi
if [ ! -f "$PKG_ROOT/files/lib/fcitx5/sweetui.so" ] || [ ! -f "$PKG_ROOT/files/share/fcitx5/addon/sweetui.conf" ]; then
    echo "ERROR: sweetui.so or sweetui.conf missing from staged package" >&2
    exit 1
fi

# Release builds keep line tables (debug = 1), which make up most of each ELF
# file. Drop them, but keep the symbol table so backtraces still name functions.
strip --strip-debug \
    "$PKG_ROOT"/files/lib/fcitx5/*.so \
    "$PKG_ROOT/files/libexec/ibus-engine-sweetime" \
    "$PKG_ROOT/files/bin/sweet-settings" \
    "$PKG_ROOT/files/bin/sweet-server" \
    "$PKG_ROOT/files/bin/sweet-core-server" \
    "$PKG_ROOT/files/bin/sweet-zenz-pack"

# Resolve the dictionary and settings app relative to the installed engine,
# including when install.sh is run with a custom prefix.
mv "$PKG_ROOT/files/libexec/ibus-engine-sweetime" "$PKG_ROOT/files/libexec/ibus-engine-sweetime.bin"
cat > "$PKG_ROOT/files/libexec/ibus-engine-sweetime" <<'EOF'
#!/bin/sh
set -eu
prefix=$(CDPATH= cd -- "$(/usr/bin/dirname -- "$0")/.." && pwd -P)
export SWEET_IME_DICT="${SWEET_IME_DICT:-$prefix/share/sweet-ime/system.dict}"
export PATH="$prefix/bin${PATH:+:$PATH}"
exec "$prefix/libexec/ibus-engine-sweetime.bin" "$@"
EOF

cat > "$PKG_ROOT/install.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail

export PATH="/usr/sbin:/usr/bin:/sbin:/bin"

PREFIX="/usr/local"
CUSTOM_PREFIX=0
ADDON_DIR=""
IBUS_COMPONENT_DIR=""
UNINSTALL=0

require_arg() {
    if [ "$1" -lt 2 ]; then
        echo "Missing value for option: $2" >&2
        exit 1
    fi
}

validate_dir_arg() {
    local name="$1" val="$2"
    if [ -z "$val" ] || [ "$val" = "/" ]; then
        echo "Invalid ${name}: '${val}'" >&2
        exit 1
    fi
    case "$val" in
        *$'\n'*|*$'\r'*)
            echo "Invalid ${name}: control characters are not allowed" >&2
            exit 1
            ;;
    esac
}

while [ $# -gt 0 ]; do
    case "$1" in
        --prefix)
            require_arg $# "$1"
            PREFIX="${2%/}"
            CUSTOM_PREFIX=1
            shift 2
            ;;
        --addon-dir)
            require_arg $# "$1"
            ADDON_DIR="${2%/}"
            shift 2
            ;;
        --ibus-component-dir)
            require_arg $# "$1"
            IBUS_COMPONENT_DIR="${2%/}"
            shift 2
            ;;
        --uninstall)
            UNINSTALL=1
            shift
            ;;
        -h|--help)
            echo "Usage: $0 [--prefix /usr/local] [--addon-dir DIR] [--ibus-component-dir DIR] [--uninstall]"
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            exit 1
            ;;
    esac
done

validate_dir_arg "--prefix" "$PREFIX"
if [ -n "$ADDON_DIR" ]; then
    validate_dir_arg "--addon-dir" "$ADDON_DIR"
fi
if [ -n "$IBUS_COMPONENT_DIR" ]; then
    validate_dir_arg "--ibus-component-dir" "$IBUS_COMPONENT_DIR"
fi

SCRIPT_DIR="$(cd "$(/usr/bin/dirname "$0")" && pwd)"
if [ -z "$ADDON_DIR" ] && [ "$CUSTOM_PREFIX" -eq 0 ]; then
    if [ -x /usr/bin/pkg-config ]; then
        FCITX_LIBDIR="$(/usr/bin/pkg-config --variable=libdir Fcitx5Core 2>/dev/null || true)"
        if [ -n "$FCITX_LIBDIR" ]; then
            ADDON_DIR="${FCITX_LIBDIR}/fcitx5"
        fi
    fi
    if [ -z "$ADDON_DIR" ]; then
        for candidate in \
            /usr/lib/x86_64-linux-gnu/fcitx5 \
            /usr/lib/aarch64-linux-gnu/fcitx5 \
            /usr/lib64/fcitx5 \
            /usr/lib/fcitx5; do
            if [ -d "$candidate" ]; then
                ADDON_DIR="$candidate"
                break
            fi
        done
    fi
fi
if [ -z "$ADDON_DIR" ]; then
    ADDON_DIR="${PREFIX}/lib/fcitx5"
fi

# IBus does not use XDG_DATA_DIRS to discover component XML. For the
# default prefix, use the system IBus component directory when available.
if [ -z "$IBUS_COMPONENT_DIR" ] && [ "$PREFIX" = /usr/local ]; then
    if [ -x /usr/bin/pkg-config ]; then
        IBUS_DATADIR="$(/usr/bin/pkg-config --variable=pkgdatadir ibus-1.0 2>/dev/null || true)"
        case "$IBUS_DATADIR" in
            /*) IBUS_COMPONENT_DIR="$IBUS_DATADIR/component" ;;
        esac
    fi
    if [ -z "$IBUS_COMPONENT_DIR" ] && [ -d /usr/share/ibus/component ]; then
        IBUS_COMPONENT_DIR=/usr/share/ibus/component
    fi
fi
IBUS_COMPONENT_DIR="${IBUS_COMPONENT_DIR:-$PREFIX/share/ibus/component}"

root_only() {
    local owner mode
    [ -d "$1" ] && [ ! -L "$1" ] || return 1
    read -r owner mode < <(stat -c '%u %a' -- "$1") || return 1
    [ "$owner" -eq 0 ] && [ $((8#$mode & 8#022)) -eq 0 ]
}
trusted_dir_chain() {
    local path="$1" parent
    case "$path" in
        /*) ;;
        *) path="$(pwd -P)/$path" ;;
    esac
    parent=$(dirname -- "$path")
    if [ "$parent" != "$path" ]; then
        trusted_dir_chain "$parent" || return 1
    fi
    root_only "$path"
}
trusted_existing_prefix() {
    local path="$1"
    case "$path" in
        /*) ;;
        *) path="$(pwd -P)/$path" ;;
    esac
    while [ ! -e "$path" ] && [ ! -L "$path" ] && [ "$path" != "/" ]; do
        path=$(dirname -- "$path")
    done
    trusted_dir_chain "$path"
}

if [ "$(id -u)" -eq 0 ]; then
    for check_dir in "$PREFIX" "$ADDON_DIR" "$IBUS_COMPONENT_DIR"; do
        if ! trusted_existing_prefix "$check_dir"; then
            echo "Refusing to operate as root on non-root-controlled path: $check_dir" >&2
            exit 1
        fi
    done
fi

if [ "$UNINSTALL" -eq 1 ]; then
    if [ -x "${PREFIX}/bin/sweet-core-server" ] && [ ! -L "${PREFIX}/bin/sweet-core-server" ]; then
        if [ "$(id -u)" -eq 0 ]; then
            if [ -n "${SUDO_USER:-}" ] && [ "$SUDO_USER" != root ] && command -v runuser >/dev/null 2>&1; then
                runuser -u "$SUDO_USER" -- "${PREFIX}/bin/sweet-core-server" --shutdown >/dev/null 2>&1 || true
            fi
        else
            "${PREFIX}/bin/sweet-core-server" --shutdown >/dev/null 2>&1 || true
        fi
    fi
    rm -f -- "${ADDON_DIR}/sweetime.so" \
        "${ADDON_DIR}/sweetui.so" \
        "${IBUS_COMPONENT_DIR}/sweetime.xml" \
        "${PREFIX}/libexec/ibus-engine-sweetime" \
        "${PREFIX}/libexec/ibus-engine-sweetime.bin" \
        "${PREFIX}/bin/sweet-settings" \
        "${PREFIX}/bin/sweet-server" \
        "${PREFIX}/bin/sweet-core-server" \
        "${PREFIX}/bin/sweet-zenz-pack" \
        "${PREFIX}/share/fcitx5/addon/sweetime.conf" \
        "${PREFIX}/share/fcitx5/addon/sweetui.conf" \
        "${PREFIX}/share/fcitx5/inputmethod/sweetime.conf" \
        "${PREFIX}/share/applications/sweet-settings.desktop"
    rm -rf -- "${PREFIX}/share/sweet-ime" "${PREFIX}/share/fcitx5/themes"/sweet-ime-*
    # The settings app registers the server's login startup for the user
    # who ran it. Remove that entry when it starts this installation's server.
    if [ -n "${SUDO_USER:-}" ] && [ "$SUDO_USER" != root ]; then
        USER_HOME="$(getent passwd "$SUDO_USER" 2>/dev/null | cut -d: -f6 || true)"
        USER_CONFIG="${USER_HOME:+$USER_HOME/.config}"
    else
        USER_CONFIG="${XDG_CONFIG_HOME:-${HOME:+$HOME/.config}}"
    fi
    SERVER_ENTRY="${USER_CONFIG:+$USER_CONFIG/autostart/sweet-ime-server.desktop}"
    # The settings app writes the resolved path of the server it ships with.
    REAL_PREFIX="$(realpath -m -- "$PREFIX")"
    if [ -n "$SERVER_ENTRY" ]; then
        if [ "$(id -u)" -eq 0 ] && [ -n "${SUDO_USER:-}" ] && [ "$SUDO_USER" != root ] && command -v runuser >/dev/null 2>&1; then
            runuser -u "$SUDO_USER" -- bash -c '
                entry="$1"; real_p="$2"; raw_p="$3"
                if [ -f "$entry" ] && [ ! -L "$entry" ] &&
                    grep -qxF -e "TryExec=${real_p}/bin/sweet-server" -e "TryExec=${raw_p}/bin/sweet-server" -- "$entry"; then
                    rm -f -- "$entry"
                fi
            ' _ "$SERVER_ENTRY" "$REAL_PREFIX" "$PREFIX" || true
        elif [ -f "$SERVER_ENTRY" ] && [ ! -L "$SERVER_ENTRY" ] &&
            grep -qxF -e "TryExec=${REAL_PREFIX}/bin/sweet-server" \
                -e "TryExec=${PREFIX}/bin/sweet-server" -- "$SERVER_ENTRY"; then
            rm -f -- "$SERVER_ENTRY"
        fi
    fi
    echo "Sweet IME uninstalled from ${PREFIX} (addon dir: ${ADDON_DIR})."
    exit 0
fi

component_tmp=""
conf_tmp=""
trap 'rm -f -- "$component_tmp" "$conf_tmp"' EXIT

install -Dm755 -- "$SCRIPT_DIR/files/lib/fcitx5/sweetime.so" "${ADDON_DIR}/sweetime.so"
if [ -f "$SCRIPT_DIR/files/lib/fcitx5/sweetui.so" ]; then
    install -Dm755 -- "$SCRIPT_DIR/files/lib/fcitx5/sweetui.so" "${ADDON_DIR}/sweetui.so"
fi
mkdir -p -- "${PREFIX}/share"
own_dir() {
    case "$1" in
        sweet-ime|sweet-ime/*|fcitx5/themes/sweet-ime-*) return 0 ;;
        *) return 1 ;;
    esac
}
secure_dir() {
    local rel="$1" dst="$2"
    [ "$(id -u)" -eq 0 ] || return 0
    if ! own_dir "$rel" && [ "$CUSTOM_PREFIX" -ne 0 ]; then
        return 0
    fi
    if ! trusted_dir_chain "$(dirname -- "$dst")"; then
        echo "Refusing to install into non-root-controlled directory: $dst" >&2
        exit 1
    fi
    [ -d "$dst" ] && [ ! -L "$dst" ] || return 0
    if own_dir "$rel"; then
        chown -h root:root -- "$dst"
        chmod 755 -- "$dst"
    else
        if [ "$(stat -c %u -- "$dst")" -ne 0 ]; then
            chown -h root:root -- "$dst"
        fi
        chmod go-w -- "$dst"
    fi
}
# The share directory itself is the parent of everything below.
if [ -L "${PREFIX}/share" ]; then
    echo "Refusing to follow symlinked share directory: ${PREFIX}/share" >&2
    exit 1
fi
secure_dir "" "${PREFIX}/share"
share_src="$SCRIPT_DIR/files/share"
find "$share_src" -mindepth 1 -path "$share_src/ibus" -prune -o \
    \( -type d -o -type f \) -printf '%P\0' |
    while IFS= read -r -d '' rel; do
        src="$share_src/$rel"
        dst="${PREFIX}/share/$rel"
        if [ -d "$src" ]; then
            # A symlink in place of one of our directories is replaced, not
            # followed as root, when root controls the whole parent path.
            if [ -L "$dst" ]; then
                if own_dir "$rel" && trusted_dir_chain "$(dirname -- "$dst")"; then
                    rm -f -- "$dst"
                else
                    echo "Refusing to follow symlinked directory: $dst" >&2
                    exit 1
                fi
            fi
            if [ -d "$dst" ] && [ ! -L "$dst" ]; then
                secure_dir "$rel" "$dst"
            elif [ ! -e "$dst" ]; then
                install -d -m755 -- "$dst"
            fi
        elif [ -x "$src" ]; then
            install -m755 -- "$src" "$dst"
        else
            install -m644 -- "$src" "$dst"
        fi
    done

install -Dm755 -- "$SCRIPT_DIR/files/libexec/ibus-engine-sweetime.bin" "${PREFIX}/libexec/ibus-engine-sweetime.bin"
install -Dm755 -- "$SCRIPT_DIR/files/libexec/ibus-engine-sweetime" "${PREFIX}/libexec/ibus-engine-sweetime"
# IBus parses exec as a shell command line. Escape the prefix for both
# GLib shell parsing and XML before substituting it in the component.
xml_prefix=${PREFIX//&/'&amp;'}
xml_prefix=${xml_prefix//</'&lt;'}
xml_prefix=${xml_prefix//>/'&gt;'}
ibus_path=${xml_prefix//\'/\'\\\'\'}
component="$SCRIPT_DIR/files/share/ibus/component/sweetime.xml"
component_xml=$(<"$component")
component_xml=${component_xml//\/usr\/local\/libexec\/ibus-engine-sweetime/\'"$ibus_path"\/libexec\/ibus-engine-sweetime\'}
# ibus-setup splits the setup field on whitespace without parsing quotes.
# For a prefix with whitespace, the engine's own Settings menu still works.
if [[ "$PREFIX" != *[[:space:]]* ]]; then
    component_xml=${component_xml//<setup>sweet-settings<\/setup>/<setup>"$xml_prefix"\/bin\/sweet-settings<\/setup>}
else
    component_xml=${component_xml//<setup>sweet-settings<\/setup>/}
fi
mkdir -p -- "$IBUS_COMPONENT_DIR"
component_tmp=$(mktemp "$IBUS_COMPONENT_DIR/.sweetime.xml.XXXXXX")
printf '%s\n' "$component_xml" > "$component_tmp"
chmod 644 -- "$component_tmp"
mv -fT -- "$component_tmp" "$IBUS_COMPONENT_DIR/sweetime.xml"
component_tmp=""

# The settings app reads this to update with the same locations. Create a new
# file and rename it, so a symlink in a user-writable custom prefix is
# replaced instead of followed as root.
conf_dir="${PREFIX}/share/sweet-ime"
conf_tmp=$(mktemp "${conf_dir}/.install.conf.XXXXXX")
printf 'PREFIX=%s\nADDON_DIR=%s\nIBUS_COMPONENT_DIR=%s\n' "$PREFIX" "$ADDON_DIR" "$IBUS_COMPONENT_DIR" > "$conf_tmp"
chmod 644 -- "$conf_tmp"
mv -fT -- "$conf_tmp" "${conf_dir}/install.conf"
conf_tmp=""
# Replace the binaries last: if an earlier step fails, the old settings
# binary keeps reporting the old version and the update can be retried.
install -Dm755 -- "$SCRIPT_DIR/files/bin/sweet-zenz-pack" "${PREFIX}/bin/sweet-zenz-pack"
install -Dm755 -- "$SCRIPT_DIR/files/bin/sweet-server" "${PREFIX}/bin/sweet-server"
install -Dm755 -- "$SCRIPT_DIR/files/bin/sweet-core-server" "${PREFIX}/bin/sweet-core-server"
install -Dm755 -- "$SCRIPT_DIR/files/bin/sweet-settings" "${PREFIX}/bin/sweet-settings"

echo "Sweet IME installed to ${PREFIX} (fcitx5 addon: ${ADDON_DIR}/sweetime.so)."
echo "Restart fcitx5 (fcitx5 -r) and add Sweet IME in fcitx5-configtool."
echo "For IBus, log out and back in, then add Japanese (Sweet IME) in your input settings."
EOF
chmod +x "$PKG_ROOT/install.sh"

# Record root ownership so a root-side extraction never hands the installed
# files to the build machine's user ID.
tar -C "$STAGE_DIR" --owner=0 --group=0 --numeric-owner \
    -czf "$OUT" "$(basename "$PKG_ROOT")"
ls -lh "$OUT"
