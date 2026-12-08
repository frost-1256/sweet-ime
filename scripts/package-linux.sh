#!/usr/bin/env bash
set -euo pipefail

# Packages Sweet IME for Linux (fcitx5 addon, IBus engine, settings app, dictionary, themes,
# icons, licenses, and an installer script) into a portable .tar.gz archive.
#
# Usage: scripts/package-linux.sh <arch> [output-tarball]
# Example: scripts/package-linux.sh x86_64 out/SweetIME-Linux-x86_64.tar.gz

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
if [ ! -f data/system.dict ]; then
    echo "Building data/system.dict..."
    cargo build --release --locked --bin sweet-dictc
    SUDACHI_VER="20261015"
    SUDACHI_DIR="$STAGE_DIR/sudachidict"
    mkdir -p "$SUDACHI_DIR"
    lexicons=(small_lex core_lex notcore_lex)
    downloads=()
    for name in "${lexicons[@]}"; do
        downloads+=(--output "$STAGE_DIR/$name.zip" --url
            "https://sudachi.s3.ap-northeast-1.amazonaws.com/sudachidict-raw/v1/$SUDACHI_VER/$name.zip")
    done
    curl -q -fsSL --parallel --parallel-max 3 --fail-early --retry 2 \
        --proto '=https' --proto-redir '=https' "${downloads[@]}"
    for name in "${lexicons[@]}"; do
        case "$name" in
            small_lex) want=981b78cdc532ce058b34c76cd9acd3c9a6c771cc0ce528d7de92424b21172125 ;;
            core_lex) want=e9ac06222f0ce401a0fef9b129e61e93d59e3ff395a1b037f498962ee5b8ad8b ;;
            notcore_lex) want=16072d75abe6a048947aacbcecfe1ab65a200965a9f1ddb7ceab366348fa21f2 ;;
        esac
        got=$(/usr/bin/sha256sum "$STAGE_DIR/${name}.zip" | /usr/bin/cut -d' ' -f1)
        if [ "$got" != "$want" ]; then
            echo "ERROR: ${name}.zip has SHA-256 $got, expected $want" >&2
            exit 1
        fi
        /usr/bin/unzip -q "$STAGE_DIR/${name}.zip" -d "$SUDACHI_DIR"
    done
    mkdir -p data
    "$CARGO_TARGET_DIR/release/sweet-dictc" \
        third_party/mozc-data/src/data/dictionary_oss \
        "$STAGE_DIR/system.dict.tmp" \
        "$SUDACHI_DIR"
    mv "$STAGE_DIR/system.dict.tmp" data/system.dict
fi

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
export PATH="$prefix/bin:$PATH"
exec "$prefix/libexec/ibus-engine-sweetime.bin" "$@"
EOF

cat > "$PKG_ROOT/install.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail

PREFIX="/usr/local"
CUSTOM_PREFIX=0
ADDON_DIR=""
IBUS_COMPONENT_DIR=""
UNINSTALL=0

while [ $# -gt 0 ]; do
    case "$1" in
        --prefix)
            PREFIX="$2"
            CUSTOM_PREFIX=1
            shift 2
            ;;
        --addon-dir)
            ADDON_DIR="$2"
            shift 2
            ;;
        --ibus-component-dir)
            IBUS_COMPONENT_DIR="$2"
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

if [ "$UNINSTALL" -eq 1 ]; then
    if [ -x "${PREFIX}/bin/sweet-core-server" ]; then
        "${PREFIX}/bin/sweet-core-server" --shutdown >/dev/null 2>&1 || true
    fi
    /usr/bin/rm -f "${ADDON_DIR}/sweetime.so" \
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
    /usr/bin/rm -rf "${PREFIX}/share/sweet-ime" "${PREFIX}/share/fcitx5/themes"/sweet-ime-*
    # The settings app registers the server's login startup for the user
    # who ran it. Remove that entry when it starts this installation's server.
    if [ -n "${SUDO_USER:-}" ] && [ "$SUDO_USER" != root ]; then
        USER_HOME="$(/usr/bin/getent passwd "$SUDO_USER" 2>/dev/null | /usr/bin/cut -d: -f6 || true)"
        USER_CONFIG="${USER_HOME:+$USER_HOME/.config}"
    else
        USER_CONFIG="${XDG_CONFIG_HOME:-${HOME:+$HOME/.config}}"
    fi
    SERVER_ENTRY="${USER_CONFIG:+$USER_CONFIG/autostart/sweet-ime-server.desktop}"
    # The settings app writes the resolved path of the server it ships with.
    REAL_PREFIX="$(/usr/bin/realpath -m -- "$PREFIX")"
    if [ -n "$SERVER_ENTRY" ] && [ -f "$SERVER_ENTRY" ] &&
        /bin/grep -qxF -e "TryExec=${REAL_PREFIX}/bin/sweet-server" \
            -e "TryExec=${PREFIX}/bin/sweet-server" "$SERVER_ENTRY"; then
        /usr/bin/rm -f "$SERVER_ENTRY"
    fi
    echo "Sweet IME uninstalled from ${PREFIX} (addon dir: ${ADDON_DIR})."
    exit 0
fi

/usr/bin/install -Dm755 "$SCRIPT_DIR/files/lib/fcitx5/sweetime.so" "${ADDON_DIR}/sweetime.so"
if [ -f "$SCRIPT_DIR/files/lib/fcitx5/sweetui.so" ]; then
    /usr/bin/install -Dm755 "$SCRIPT_DIR/files/lib/fcitx5/sweetui.so" "${ADDON_DIR}/sweetui.so"
fi
/bin/mkdir -p "${PREFIX}/share"
# Install each file as a new root-owned inode. `cp -a` would keep the owner
# recorded in the archive, and it would truncate system.dict in place while
# running fcitx5 instances still have it mapped.
#
# An earlier archive install could leave directories owned by a non-root
# user, who could then replace entries in them. When installing as root,
# make Sweet IME's own directories root-owned, and in the default prefix also
# give shared directories back to root without group or other write access.
# A custom prefix may be a user's home, so its shared directories are left as
# they are.
#
# A directory is changed only when its ancestors are root-owned and writable by
# root alone, so no one else can swap the path between the check and the
# change. find lists parents first, so each parent is secured before its
# children are checked.
own_dir() {
    case "$1" in
        sweet-ime|sweet-ime/*|fcitx5/themes/sweet-ime-*) return 0 ;;
        *) return 1 ;;
    esac
}
root_only() {
    local owner mode
    [ -d "$1" ] && [ ! -L "$1" ] || return 1
    read -r owner mode < <(/usr/bin/stat -c '%u %a' -- "$1") || return 1
    [ "$owner" -eq 0 ] && [ $((8#$mode & 8#022)) -eq 0 ]
}
trusted_dir_chain() {
    local path="$1" parent
    case "$path" in
        /*) ;;
        *) path="$(pwd -P)/$path" ;;
    esac
    parent=$(/usr/bin/dirname -- "$path")
    if [ "$parent" != "$path" ]; then
        trusted_dir_chain "$parent" || return 1
    fi
    root_only "$path"
}
secure_dir() {
    local rel="$1" dst="$2"
    [ "$(/usr/bin/id -u)" -eq 0 ] || return 0
    if ! own_dir "$rel" && [ "$CUSTOM_PREFIX" -ne 0 ]; then
        return 0
    fi
    if ! trusted_dir_chain "$(/usr/bin/dirname -- "$dst")"; then
        echo "Skipping ownership changes for $dst: its parent path is not controlled by root." >&2
        return 0
    fi
    [ -d "$dst" ] && [ ! -L "$dst" ] || return 0
    if own_dir "$rel"; then
        /usr/bin/chown -h root:root -- "$dst"
        /usr/bin/chmod 755 -- "$dst"
    else
        if [ "$(/usr/bin/stat -c %u -- "$dst")" -ne 0 ]; then
            /usr/bin/chown -h root:root -- "$dst"
        fi
        /usr/bin/chmod go-w -- "$dst"
    fi
}
# The share directory itself is the parent of everything below.
secure_dir "" "${PREFIX}/share"
share_src="$SCRIPT_DIR/files/share"
/usr/bin/find "$share_src" -mindepth 1 -path "$share_src/ibus" -prune -o \
    \( -type d -o -type f \) -printf '%P\0' |
    while IFS= read -r -d '' rel; do
        src="$share_src/$rel"
        dst="${PREFIX}/share/$rel"
        if [ -d "$src" ]; then
            # A symlink in place of one of our directories is replaced, not
            # followed as root, when root controls the whole parent path.
            if own_dir "$rel" && [ -L "$dst" ] \
                && trusted_dir_chain "$(/usr/bin/dirname -- "$dst")"; then
                /usr/bin/rm -f -- "$dst"
            fi
            if [ -d "$dst" ] && [ ! -L "$dst" ]; then
                secure_dir "$rel" "$dst"
            elif [ ! -e "$dst" ]; then
                /usr/bin/install -d -m755 "$dst"
            fi
        elif [ -x "$src" ]; then
            /usr/bin/install -m755 "$src" "$dst"
        else
            /usr/bin/install -m644 "$src" "$dst"
        fi
    done

/usr/bin/install -Dm755 "$SCRIPT_DIR/files/libexec/ibus-engine-sweetime.bin" "${PREFIX}/libexec/ibus-engine-sweetime.bin"
/usr/bin/install -Dm755 "$SCRIPT_DIR/files/libexec/ibus-engine-sweetime" "${PREFIX}/libexec/ibus-engine-sweetime"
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
/bin/mkdir -p "$IBUS_COMPONENT_DIR"
component_tmp=$(/usr/bin/mktemp "$IBUS_COMPONENT_DIR/.sweetime.xml.XXXXXX")
printf '%s\n' "$component_xml" > "$component_tmp"
/usr/bin/chmod 644 "$component_tmp"
/bin/mv -fT "$component_tmp" "$IBUS_COMPONENT_DIR/sweetime.xml"

# The settings app reads this to update with the same locations. Create a new
# file and rename it, so a symlink in a user-writable custom prefix is
# replaced instead of followed as root.
conf_dir="${PREFIX}/share/sweet-ime"
conf_tmp=$(/usr/bin/mktemp "${conf_dir}/.install.conf.XXXXXX")
printf 'PREFIX=%s\nADDON_DIR=%s\nIBUS_COMPONENT_DIR=%s\n' "$PREFIX" "$ADDON_DIR" "$IBUS_COMPONENT_DIR" > "$conf_tmp"
/usr/bin/chmod 644 "$conf_tmp"
/bin/mv -f "$conf_tmp" "${conf_dir}/install.conf"
# Replace the binaries last: if an earlier step fails, the old settings
# binary keeps reporting the old version and the update can be retried.
/usr/bin/install -Dm755 "$SCRIPT_DIR/files/bin/sweet-zenz-pack" "${PREFIX}/bin/sweet-zenz-pack"
/usr/bin/install -Dm755 "$SCRIPT_DIR/files/bin/sweet-server" "${PREFIX}/bin/sweet-server"
/usr/bin/install -Dm755 "$SCRIPT_DIR/files/bin/sweet-core-server" "${PREFIX}/bin/sweet-core-server"
/usr/bin/install -Dm755 "$SCRIPT_DIR/files/bin/sweet-settings" "${PREFIX}/bin/sweet-settings"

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
