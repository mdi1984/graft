#!/bin/sh
# Builds Graft.app for macOS, signs it and packs it into a disk image in
# dist/: Graft-<version>-mac-<arch>.dmg, plus its SHA-256.
#
#   tools/package-macos.sh              # Apple silicon (what this Mac builds)
#   tools/package-macos.sh --universal  # Apple silicon and Intel in one app
#                                       # (needs: rustup target add x86_64-apple-darwin)
#
# CI runs the two halves apart, so the signing key is never on a machine that
# compiled other people's crates (see .github/workflows/macos.yml):
#   tools/package-macos.sh --app        # only build dist/mac/Graft.app
#   tools/package-macos.sh --image      # only sign that app and pack it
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
#   GRAFT_NOTARY_KEY     instead of a profile: the file of an App Store Connect
#                        API key, with GRAFT_NOTARY_KEY_ID and
#                        GRAFT_NOTARY_ISSUER (what CI uses).
#   GRAFT_BUNDLE_ID      the app's bundle identifier.
set -eu

cd "$(dirname "$0")/.."

targets=aarch64-apple-darwin
build=yes
image=yes
for option in "$@"; do
    case "$option" in
        --universal) targets="aarch64-apple-darwin x86_64-apple-darwin" ;;
        --app) image=no ;;
        --image) build=no ;;
        *) echo "Unknown option $option" >&2; exit 1 ;;
    esac
done
# The oldest macOS the app runs on; Info.plist says the same.
export MACOSX_DEPLOYMENT_TARGET=11.0
identity="${GRAFT_SIGN_IDENTITY:--}"
bundle_id="${GRAFT_BUNDLE_ID:-io.github.pendelinp.graft}"
target_dir="${CARGO_TARGET_DIR:-target}"
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
[ -n "$version" ] || { echo "No version in Cargo.toml" >&2; exit 1; }

work="dist/mac"
app="$work/Graft.app"

if [ "$build" = yes ]; then
    rm -rf "$work"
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
    <key>LSMinimumSystemVersion</key><string>$MACOSX_DEPLOYMENT_TARGET</string>
    <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSHumanReadableCopyright</key><string>MIT License</string>
</dict>
</plist>
EOF
    plutil -lint "$app/Contents/Info.plist" >/dev/null
fi
[ "$image" = yes ] || { echo "Built $app"; exit 0; }

# "arm64", or "universal" for an app with both.
arch=$(lipo -archs "$app/Contents/MacOS/graft")
case "$arch" in *" "*) arch=universal ;; esac
dmg="dist/Graft-$version-mac-$arch.dmg"
rm -f "$dmg" "$dmg.sha256"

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
# hdiutil fails now and then with "Resource busy", most of all on CI.
for try in 1 2 3 4 5; do
    hdiutil create -quiet -volname Graft -srcfolder "$stage" -ov -format UDZO "$dmg" && break
    [ "$try" -lt 5 ] || { echo "Could not make the disk image" >&2; exit 1; }
    sleep 3
done
rm -rf "$stage"
if [ "$identity" != "-" ]; then
    codesign --force --timestamp --sign "$identity" "$dmg"
fi
if [ -n "${GRAFT_NOTARY_KEY:-}" ]; then
    set -- --key "$GRAFT_NOTARY_KEY" --key-id "$GRAFT_NOTARY_KEY_ID" --issuer "$GRAFT_NOTARY_ISSUER"
elif [ -n "${GRAFT_NOTARY_PROFILE:-}" ]; then
    set -- --keychain-profile "$GRAFT_NOTARY_PROFILE"
else
    set --
fi
if [ $# -gt 0 ]; then
    # notarytool's own timeout starts after the upload; before that it can hang
    # for good (an hour on CI, while connecting). So it is stopped from outside
    # and tried again. It ends well even when Apple refuses: stapling then fails.
    limit="${GRAFT_NOTARY_LIMIT:-1200}" # seconds for one try
    for try in 1 2 3; do
        perl -e 'alarm shift; exec @ARGV or die "$!\n"' "$limit" \
            xcrun notarytool submit "$dmg" "$@" --wait --timeout 15m && break
        [ "$try" -lt 3 ] || { echo "Apple's notary service did not answer" >&2; exit 1; }
        echo "Notarization try $try failed or took over $limit seconds; trying again" >&2
        sleep 10
    done
    xcrun stapler staple "$dmg"
    spctl --assess --type open --context context:primary-signature --verbose=2 "$dmg"
fi
(cd dist && shasum -a 256 "$(basename "$dmg")" > "$(basename "$dmg").sha256")

echo "Built $dmg"
