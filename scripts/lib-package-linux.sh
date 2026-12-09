#!/usr/bin/env bash
# Shared helpers for Linux package scripts (tar.gz / deb / rpm).

sweet_workspace_version() {
    awk '
        /^\[workspace\.package\]/ { in_ws = 1; next }
        /^\[/ { in_ws = 0 }
        in_ws && /^version[[:space:]]*=[[:space:]]*"/ {
            sub(/^[^"]*"/, "")
            sub(/".*$/, "")
            print
            exit
        }
    ' Cargo.toml
}

sweet_ensure_system_dict() {
    local stage_dir="$1"
    if [ -f data/system.dict ]; then
        return 0
    fi
    echo "Building data/system.dict..."
    cargo build --release --locked --bin sweet-dictc
    local sudachi_ver="20261015"
    local sudachi_dir="$stage_dir/sudachidict"
    mkdir -p "$sudachi_dir"
    local lexicons=(small_lex core_lex notcore_lex)
    local downloads=()
    local name want got
    for name in "${lexicons[@]}"; do
        downloads+=(--output "$stage_dir/$name.zip" --url
            "https://sudachi.s3.ap-northeast-1.amazonaws.com/sudachidict-raw/v1/$sudachi_ver/$name.zip")
    done
    curl -q -fsSL --parallel --parallel-max 3 --fail-early --retry 2 \
        --proto '=https' --proto-redir '=https' "${downloads[@]}"
    for name in "${lexicons[@]}"; do
        case "$name" in
            small_lex) want=981b78cdc532ce058b34c76cd9acd3c9a6c771cc0ce528d7de92424b21172125 ;;
            core_lex) want=e9ac06222f0ce401a0fef9b129e61e93d59e3ff395a1b037f498962ee5b8ad8b ;;
            notcore_lex) want=16072d75abe6a048947aacbcecfe1ab65a200965a9f1ddb7ceab366348fa21f2 ;;
        esac
        got=$(/usr/bin/sha256sum "$stage_dir/${name}.zip" | /usr/bin/cut -d' ' -f1)
        if [ "$got" != "$want" ]; then
            echo "ERROR: ${name}.zip has SHA-256 $got, expected $want" >&2
            exit 1
        fi
        /usr/bin/unzip -q "$stage_dir/${name}.zip" -d "$sudachi_dir"
    done
    mkdir -p data
    "$CARGO_TARGET_DIR/release/sweet-dictc" \
        third_party/mozc-data/src/data/dictionary_oss \
        "$stage_dir/system.dict.tmp" \
        "$sudachi_dir"
    mv "$stage_dir/system.dict.tmp" data/system.dict
}

# Builds and stages a complete /usr installation tree under `stage_root`,
# placing fcitx5 addons in `stage_root/usr/${fcitx_libdir_rel}/fcitx5`.
sweet_stage_usr_tree() {
    local stage_root="$1"
    local fcitx_libdir_rel="$2"
    local build_dir="${USR_BUILD_DIR:-target/fcitx5-cmake-usr}"
    local ibus_build_dir="${USR_IBUS_BUILD_DIR:-target/ibus-cmake-usr}"

    export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"

    # Build the fcitx5 addon and IBus engine configured for /usr.
    cmake -S crates/fcitx5 -B "$build_dir" \
        -DCMAKE_BUILD_TYPE=Release \
        -DCMAKE_INSTALL_PREFIX=/usr \
        -DCMAKE_INSTALL_LIBDIR="$fcitx_libdir_rel" \
        -DSWEET_DATADIR=/usr/share/sweet-ime \
        -DSWEET_SETTINGS:STRING=/usr/bin/sweet-settings
    cmake --build "$build_dir" -j"$(nproc)"
    DESTDIR="$stage_root" cmake --install "$build_dir"

    cmake -S crates/ibus -B "$ibus_build_dir" \
        -DCMAKE_BUILD_TYPE=Release \
        -DCMAKE_INSTALL_PREFIX=/usr \
        -DCMAKE_INSTALL_LIBEXECDIR=libexec \
        -DSWEET_DATADIR=/usr/share/sweet-ime \
        -DSWEET_SETTINGS:STRING=/usr/bin/sweet-settings
    cmake --build "$ibus_build_dir" -j"$(nproc)"
    DESTDIR="$stage_root" cmake --install "$ibus_build_dir"

    # Build settings app, zenz packer, HTTP server, and sandboxed core server.
    cargo build --release --locked \
        --bin sweet-settings \
        --bin sweet-zenz-pack \
        --bin sweet-server \
        --bin sweet-core-server

    install -Dm755 "$CARGO_TARGET_DIR/release/sweet-settings" "$stage_root/usr/bin/sweet-settings"
    install -Dm755 "$CARGO_TARGET_DIR/release/sweet-zenz-pack" "$stage_root/usr/bin/sweet-zenz-pack"
    install -Dm755 "$CARGO_TARGET_DIR/release/sweet-server" "$stage_root/usr/bin/sweet-server"
    install -Dm755 "$CARGO_TARGET_DIR/release/sweet-core-server" "$stage_root/usr/bin/sweet-core-server"

    # Dictionary, fcitx5 themes, desktop entry, helper script, licenses.
    install -Dm644 data/system.dict "$stage_root/usr/share/sweet-ime/system.dict"
    "$CARGO_TARGET_DIR/release/sweet-settings" --write-fcitx-themes "$stage_root/usr/share/fcitx5/themes"
    install -Dm644 crates/settings/sweet-settings.desktop "$stage_root/usr/share/applications/sweet-settings.desktop"
    install -Dm755 scripts/get-zenz.sh "$stage_root/usr/share/sweet-ime/get-zenz.sh"
    install -Dm644 LICENSE "$stage_root/usr/share/sweet-ime/licenses/sweet-ime.txt"
    install -Dm644 assets/licenses/english-words.txt "$stage_root/usr/share/sweet-ime/licenses/english-words.txt"
    install -Dm644 assets/licenses/sudachidict.txt "$stage_root/usr/share/sweet-ime/licenses/sudachidict.txt"
    install -Dm644 assets/licenses/gemoji.txt "$stage_root/usr/share/sweet-ime/licenses/gemoji.txt"
    install -Dm644 assets/licenses/emoji-data.txt "$stage_root/usr/share/sweet-ime/licenses/emoji-data.txt"
    install -Dm644 assets/licenses/lucide.txt "$stage_root/usr/share/sweet-ime/licenses/lucide.txt"
    install -Dm644 assets/licenses/libcrux-ml-dsa.txt "$stage_root/usr/share/sweet-ime/licenses/libcrux-ml-dsa.txt"
    install -Dm644 assets/licenses/wayland-protocols.txt "$stage_root/usr/share/sweet-ime/licenses/wayland-protocols.txt"
    if [ -f third_party/mozc-data/src/data/dictionary_oss/README.txt ]; then
        install -Dm644 third_party/mozc-data/src/data/dictionary_oss/README.txt \
            "$stage_root/usr/share/sweet-ime/licenses/dictionary-oss.txt"
    fi

    local addon_dir="$stage_root/usr/${fcitx_libdir_rel}/fcitx5"
    if [ ! -f "$addon_dir/sweetime.so" ] || [ ! -f "$addon_dir/sweetui.so" ] \
        || [ ! -f "$stage_root/usr/share/fcitx5/addon/sweetui.conf" ]; then
        echo "ERROR: sweetime.so, sweetui.so, or sweetui.conf missing from staged package" >&2
        exit 1
    fi

    # Drop DWARF line tables while keeping the symbol table for readable backtraces.
    strip --strip-debug \
        "$addon_dir"/*.so \
        "$stage_root/usr/libexec/ibus-engine-sweetime" \
        "$stage_root/usr/bin/sweet-settings" \
        "$stage_root/usr/bin/sweet-server" \
        "$stage_root/usr/bin/sweet-core-server" \
        "$stage_root/usr/bin/sweet-zenz-pack"
    chmod 0755 "$addon_dir"/*.so
}
