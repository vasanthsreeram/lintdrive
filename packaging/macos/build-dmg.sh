#!/bin/sh
# Builds LintDrive.app and LintDrive.dmg on a Mac.
#
#   packaging/macos/build-dmg.sh [OUTPUT_DIR]
#
# The app bundles the NFS server (lintdrive-juicefs) next to the desktop app,
# so a mount needs nothing else installed. Set LINTDRIVE_JUICEFS to a built
# lintdrive-juicefs to skip building it here (which needs Go, see nfs/build.sh).
#
# Signing: with no identity the app is ad-hoc signed, and macOS asks the person
# to allow it once (see docs/desktop.md). With LINTDRIVE_SIGN_IDENTITY set to a
# "Developer ID Application: ..." identity in the keychain, the app and disk
# image are signed with the hardened runtime. With LINTDRIVE_NOTARY_PROFILE set
# to a profile saved by `xcrun notarytool store-credentials`, the disk image is
# also notarized and stapled.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
out=${1:-"$root/target/macos"}
identity=${LINTDRIVE_SIGN_IDENTITY:-}
profile=${LINTDRIVE_NOTARY_PROFILE:-}
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)

cd "$root"
cargo build --locked --release -p lintdrive-desktop -p lintdrive-sync

juicefs=${LINTDRIVE_JUICEFS:-}
if [ -z "$juicefs" ]; then
  juicefs="$root/nfs/lintdrive-juicefs"
  [ -x "$juicefs" ] || "$root/nfs/build.sh" "$juicefs"
fi

app="$out/LintDrive.app"
rm -rf "$app" "$out/dmg" "$out/LintDrive.dmg"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp target/release/lintdrive-desktop "$app/Contents/MacOS/LintDrive"
cp target/release/lintdrive-sync "$app/Contents/MacOS/lintdrive-sync"
cp "$juicefs" "$app/Contents/MacOS/lintdrive-juicefs"
sed "s/@VERSION@/$version/g" "$here/Info.plist" > "$app/Contents/Info.plist"

# The icon is drawn from the fibre mark used on the website.
icon_work="$out/icon"
rm -rf "$icon_work" && mkdir -p "$icon_work/LintDrive.iconset"
if qlmanage -t -s 1024 -o "$icon_work" "$here/icon.svg" >/dev/null 2>&1 && [ -f "$icon_work/icon.svg.png" ]; then
  for size in 16 32 128 256 512; do
    sips -z $size $size "$icon_work/icon.svg.png" --out "$icon_work/LintDrive.iconset/icon_${size}x${size}.png" >/dev/null
    double=$((size * 2))
    sips -z $double $double "$icon_work/icon.svg.png" --out "$icon_work/LintDrive.iconset/icon_${size}x${size}@2x.png" >/dev/null
  done
  iconutil -c icns "$icon_work/LintDrive.iconset" -o "$app/Contents/Resources/LintDrive.icns"
else
  echo "warning: could not render the icon; the app uses the default icon" >&2
fi
rm -rf "$icon_work"

if [ -n "$identity" ]; then
  for binary in lintdrive-juicefs lintdrive-sync LintDrive; do
    codesign --force --options runtime --timestamp --sign "$identity" "$app/Contents/MacOS/$binary"
  done
  codesign --force --options runtime --timestamp --sign "$identity" "$app"
else
  codesign --force --deep --sign - "$app"
fi
codesign --verify --deep --strict "$app"

mkdir -p "$out/dmg"
cp -R "$app" "$out/dmg/"
ln -s /Applications "$out/dmg/Applications"
hdiutil create -quiet -volname LintDrive -srcfolder "$out/dmg" -ov -format UDZO "$out/LintDrive.dmg"
rm -rf "$out/dmg"

if [ -n "$identity" ]; then
  codesign --force --timestamp --sign "$identity" "$out/LintDrive.dmg"
  if [ -n "$profile" ]; then
    xcrun notarytool submit "$out/LintDrive.dmg" --keychain-profile "$profile" --wait
    xcrun stapler staple "$out/LintDrive.dmg"
  fi
fi
echo "built $out/LintDrive.dmg"
