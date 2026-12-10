#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
if [[ $(uname -s) != Darwin ]]; then
    echo "Build with Xcode Command Line Tools on macOS 15 or later." >&2
    exit 1
fi
export MACOSX_DEPLOYMENT_TARGET=15.0
export CARGO_TARGET_DIR="$root/target"
dictionary=${1:-"$root/data/system.dict"}
mozc=${MOZC_DATA:-"$root/third_party/mozc-data/src/data/dictionary_oss"}
test -s "$dictionary"
test -f "$mozc/README.txt"

version=$(sed -n 's/^version = "\([^"]*\)"$/\1/p' Cargo.toml)
bundle_version=${version%%[-+]*}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
payload="$work/payload"
app="$payload/Sweet IME.app"
resources="$app/Contents/Resources"
settings="$resources/Sweet IME Settings.app"
settings_resources="$settings/Contents/Resources"
mkdir -p "$app/Contents/MacOS" "$settings/Contents/MacOS" "$settings_resources/licenses"
cp macos/Info.plist "$app/Contents/Info.plist"
cp macos/Settings.plist "$settings/Contents/Info.plist"
for plist in "$app/Contents/Info.plist" "$settings/Contents/Info.plist"; do
    plutil -replace CFBundleVersion -string "$bundle_version" "$plist"
    plutil -replace CFBundleShortVersionString -string "$bundle_version" "$plist"
    plutil -lint "$plist"
done
for lang in ja en; do
    mkdir -p "$resources/${lang}.lproj"
    cp "macos/${lang}.lproj/InfoPlist.strings" "$resources/${lang}.lproj/InfoPlist.strings"
    plutil -lint "$resources/${lang}.lproj/InfoPlist.strings"
done
cp "$dictionary" "$resources/system.dict"
cp LICENSE "$settings_resources/licenses/sweet-ime.txt"
cp "$mozc/README.txt" "$settings_resources/licenses/dictionary-oss.txt"
cp assets/licenses/{english-words,sudachidict,gemoji,emoji-data,lucide,libcrux-ml-dsa}.txt "$settings_resources/licenses/"
cp scripts/get-zenz.sh "$settings_resources/"

iconset="$work/SweetIME.iconset"
mkdir "$iconset"
for size in 16 32 128 256 512; do
    cp "assets/icon/sweet-ime-${size}.png" "$iconset/icon_${size}x${size}.png"
    cp "assets/icon/sweet-ime-$((size * 2)).png" "$iconset/icon_${size}x${size}@2x.png"
done
iconutil -c icns "$iconset" -o "$resources/SweetIME.icns"
cp "$resources/SweetIME.icns" "$settings_resources/"

# Generate a monochrome template TIFF (16x16 @1x + 32x32 @2x) for the macOS
# input source menu bar icon. Using SweetIME.icns directly renders as a solid
# white/black square because macOS treats menu icons as alpha templates.
xcrun swift - "$resources/SweetIMEMenuIcon.tiff" <<'SWIFT'
import AppKit

func renderRep(scale: Int) -> NSBitmapImageRep {
    let pt = 16
    let px = pt * scale
    let rep = NSBitmapImageRep(
        bitmapDataPlanes: nil,
        pixelsWide: px,
        pixelsHigh: px,
        bitsPerSample: 8,
        samplesPerPixel: 4,
        hasAlpha: true,
        isPlanar: false,
        colorSpaceName: .deviceRGB,
        bytesPerRow: 0,
        bitsPerPixel: 0
    )!
    rep.size = NSSize(width: pt, height: pt)
    NSGraphicsContext.saveGraphicsState()
    let ctx = NSGraphicsContext(bitmapImageRep: rep)!
    NSGraphicsContext.current = ctx
    ctx.shouldAntialias = true
    let badge = NSRect(x: 1, y: 1, width: 14, height: 14)
    NSColor.black.setFill()
    NSBezierPath(roundedRect: badge, xRadius: 3, yRadius: 3).fill()
    ctx.cgContext.setBlendMode(.destinationOut)
    let font = NSFont(name: "HiraginoSans-W6", size: 10.5) ?? NSFont.boldSystemFont(ofSize: 10.5)
    let attrs: [NSAttributedString.Key: Any] = [.font: font, .foregroundColor: NSColor.black]
    let glyph = NSAttributedString(string: "あ", attributes: attrs)
    let size = glyph.size()
    let origin = NSPoint(
        x: (CGFloat(pt) - size.width) / 2.0,
        y: (CGFloat(pt) - size.height) / 2.0 - 0.5
    )
    glyph.draw(at: origin)
    NSGraphicsContext.restoreGraphicsState()
    return rep
}

let outPath = CommandLine.arguments[1]
let reps = [renderRep(scale: 1), renderRep(scale: 2)]
guard let data = NSBitmapImageRep.tiffRepresentationOfImageReps(in: reps) else {
    fputs("Failed to encode SweetIMEMenuIcon.tiff\n", stderr)
    exit(1)
}
try data.write(to: URL(fileURLWithPath: outPath))
SWIFT
test -s "$resources/SweetIMEMenuIcon.tiff"

cargo build --locked --release --target aarch64-apple-darwin --target x86_64-apple-darwin \
    -p sweet-macos -p sweet-settings -p sweet-zenz -p sweet-server -p sweet-core-server
for arch in arm64 x86_64; do
    rust_arch=$arch
    [[ $arch != arm64 ]] || rust_arch=aarch64
    target="$rust_arch-apple-darwin"
    binaries="$CARGO_TARGET_DIR/$target/release"
    xcrun swiftc -O -swift-version 5 -target "$arch-apple-macos$MACOSX_DEPLOYMENT_TARGET" \
        -import-objc-header macos/bridging.h \
        macos/main.swift macos/InputController.swift macos/CandidatePanel.swift \
        -Xlinker "$binaries/libsweet_macos.a" -o "$work/SweetIME-$arch" \
        -framework AppKit -framework Carbon -framework CoreFoundation -framework InputMethodKit \
        -framework Security -framework SwiftUI \
        -liconv -lc -lm
    cp "$binaries/sweet-settings" "$work/sweet-settings-$arch"
    cp "$binaries/sweet-zenz-pack" "$work/sweet-zenz-pack-$arch"
    cp "$binaries/sweet-server" "$work/sweet-server-$arch"
    cp "$binaries/sweet-core-server" "$work/sweet-core-server-$arch"
done

lipo -create "$work"/SweetIME-{arm64,x86_64} -output "$app/Contents/MacOS/SweetIME"
lipo -create "$work"/sweet-core-server-{arm64,x86_64} -output "$app/Contents/MacOS/sweet-core-server"
lipo -create "$work"/sweet-settings-{arm64,x86_64} -output "$settings/Contents/MacOS/sweet-settings"
lipo -create "$work"/sweet-zenz-pack-{arm64,x86_64} -output "$settings/Contents/MacOS/sweet-zenz-pack"
lipo -create "$work"/sweet-server-{arm64,x86_64} -output "$settings/Contents/MacOS/sweet-server"
for exe in "$app/Contents/MacOS/SweetIME" "$app/Contents/MacOS/sweet-core-server" "$settings/Contents/MacOS/"*; do
    chmod +x "$exe"
    lipo "$exe" -verify_arch arm64 x86_64
done

identity=${MACOS_CODESIGN_IDENTITY:--}
sign_args=(--force --sign "$identity")
if [[ $identity != - ]]; then
    sign_args+=(--options runtime --timestamp)
fi
codesign "${sign_args[@]}" "$app/Contents/MacOS/sweet-core-server"
codesign "${sign_args[@]}" "$settings/Contents/MacOS/sweet-zenz-pack"
codesign "${sign_args[@]}" "$settings/Contents/MacOS/sweet-server"
codesign "${sign_args[@]}" "$settings"
codesign "${sign_args[@]}" "$app"
codesign --verify --deep --strict "$app"

mkdir -p "$root/out"
archive="$root/out/SweetIME-macOS.zip"
cp macos/install.sh "$payload/Install Sweet IME.command"
chmod +x "$payload/Install Sweet IME.command"
ditto -c -k "$payload" "$work/SweetIME-macOS.zip"
mv -f "$work/SweetIME-macOS.zip" "$archive"
printf '%s\n' "$archive"
