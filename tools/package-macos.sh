#!/bin/sh
# Builds Graft.app for macOS, signs it and packs it into a disk image in
# dist/: Graft-<version>-mac-<arch>.dmg, plus its SHA-256.
#
#   tools/package-macos.sh              # Apple silicon (what this Mac builds)
#   tools/package-macos.sh --universal  # Apple silicon and Intel in one app
#                                       # (needs: rustup target add x86_64-apple-darwin)
#
# Signing, from the environment:
#   GRAFT_SIGN_IDENTITY  a "Developer ID Application: ..." identity from
#                        `security find-identity -v -p codesigning`. Without
#                        it the app is signed ad hoc: it runs here, but on
#                        other Macs only after "Open Anyway" in System
#                        Settings > Privacy & Security.
#   GRAFT_NOTARY_PROFILE a notarytool keychain profile (create one once with
#                        `xcrun notarytool store-credentials`). With it the
#                        disk image is notarized and stapled, so it opens on
#                        any Mac without warnings.
#   GRAFT_BUNDLE_ID      the app's bundle identifier.
set -eu

cd "$(dirname "$0")/.."

arch=arm64
targets=aarch64-apple-darwin
if [ "${1:-}" = "--universal" ]; then
    arch=universal
    targets="aarch64-apple-darwin x86_64-apple-darwin"
fi
identity="${GRAFT_SIGN_IDENTITY:--}"
bundle_id="${GRAFT_BUNDLE_ID:-io.github.pendelinp.graft}"
target_dir="${CARGO_TARGET_DIR:-target}"
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
[ -n "$version" ] || { echo "No version in Cargo.toml" >&2; exit 1; }

work="dist/mac"
app="$work/Graft.app"
dmg="dist/Graft-$version-mac-$arch.dmg"
rm -rf "$work" "$dmg"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"

# The program: one build per architecture, joined into one file.
binaries=""
for target in $targets; do
    cargo build --release --locked -p graft --target "$target"
    binaries="$binaries $target_dir/$target/release/graft"
done
# shellcheck disable=SC2086 # one argument per binary
lipo -create $binaries -output "$app/Contents/MacOS/graft"

# The icon, from the same SVG as Windows' .ico.
cargo run --quiet --locked -p icon-gen -- --iconset "$work/Graft.iconset"
iconutil -c icns "$work/Graft.iconset" -o "$app/Contents/Resources/graft.icns"
rm -rf "$work/Graft.iconset"
cp LICENSE "$app/Contents/Resources/LICENSE"

cat > "$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>Graft</string>
    <key>CFBundleDisplayName</key><string>Graft</string>
    <key>CFBundleIdentifier</key><string>$bundle_id</string>
    <key>CFBundleExecutable</key><string>graft</string>
    <key>CFBundleIconFile</key><string>graft</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$version</string>
    <key>CFBundleVersion</key><string>$version</string>
    <key>LSMinimumSystemVersion</key><string>11.0</string>
    <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSHumanReadableCopyright</key><string>MIT License</string>
</dict>
</plist>
EOF
plutil -lint "$app/Contents/Info.plist" >/dev/null

# Hardened runtime and a timestamp: what notarization asks for.
if [ "$identity" = "-" ]; then
    codesign --force --sign - "$app"
else
    codesign --force --options runtime --timestamp --sign "$identity" "$app"
fi
codesign --verify --strict --verbose=2 "$app"

# The disk image: the app and a link to Applications to drag it onto.
stage="$work/image"
mkdir -p "$stage"
cp -R "$app" "$stage/"
ln -s /Applications "$stage/Applications"
hdiutil create -quiet -volname Graft -srcfolder "$stage" -ov -format UDZO "$dmg"
rm -rf "$stage"
if [ "$identity" != "-" ]; then
    codesign --force --timestamp --sign "$identity" "$dmg"
fi
if [ -n "${GRAFT_NOTARY_PROFILE:-}" ]; then
    xcrun notarytool submit "$dmg" --keychain-profile "$GRAFT_NOTARY_PROFILE" --wait
    xcrun stapler staple "$dmg"
fi
(cd dist && shasum -a 256 "$(basename "$dmg")" > "$(basename "$dmg").sha256")

echo "Built $dmg"
