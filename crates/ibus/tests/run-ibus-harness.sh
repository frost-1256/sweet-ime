#!/bin/sh
# Runs ibus_harness.py against a private ibus-daemon (own D-Bus session, own
# config and cache directories) with the installed engine.
#
#   crates/ibus/tests/run-ibus-harness.sh <install prefix> [system.dict]
#
# Needs ibus-daemon, dbus-run-session and python3 with PyGObject and the IBus
# GObject introspection data (Debian: ibus, dbus, python3-gi,
# gir1.2-ibus-1.0).
set -eu

prefix=$(readlink -f "$1")
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

mkdir -p "$tmp/config/sweet-ime" "$tmp/cache" "$tmp/data"
cat > "$tmp/config/sweet-ime/keymap.txt" <<KEYMAP
#! version 3
Kanji ime_toggle
LeftAlt ime_off
RightAlt ime_on
Enter commit
Escape cancel
Space convert
Tab suggest
F7 katakana
KEYMAP

export XDG_CONFIG_HOME="$tmp/config" XDG_CACHE_HOME="$tmp/cache" XDG_DATA_HOME="$tmp/data"
export IBUS_COMPONENT_PATH="$prefix/share/ibus/component"
if [ "$#" -gt 1 ]; then
    export SWEET_IME_DICT="$(readlink -f "$2")"
else
    unset SWEET_IME_DICT
fi
# The engine would start the settings app to check GitHub for updates.
export SWEET_NO_UPDATE_CHECK=1
export GSETTINGS_BACKEND=memory
unset WAYLAND_DISPLAY DISPLAY

if [ -n "${SWEET_TEST_DBUS_CONFIG:-}" ]; then
    set -- --config-file="$SWEET_TEST_DBUS_CONFIG"
else
    set --
fi
dbus-run-session "$@" -- sh -c '
    ibus-daemon --config=disable --panel=disable --emoji-extension=disable --cache=none --replace --verbose \
        >"$1/ibus.log" 2>&1 &
    pid=$!
    python3 "$2/ibus_harness.py"
    status=$?
    kill $pid 2>/dev/null
    wait "$pid" 2>/dev/null || :
    if [ -x "$3/bin/sweet-core-server" ]; then
        "$3/bin/sweet-core-server" --shutdown >/dev/null 2>&1 || :
    fi
    [ $status -eq 0 ] || { echo "--- ibus-daemon log"; tail -60 "$1/ibus.log"; }
    exit $status
' sh "$tmp" "$here" "$prefix"
