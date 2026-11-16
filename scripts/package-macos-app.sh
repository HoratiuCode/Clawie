#!/bin/bash
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
manifest="$root/rust-clawie/rust/Cargo.toml"
version="$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$manifest" | head -1)"
destination="${1:-$HOME/Documents/Clawie-$version.dmg}"
if [[ -e "$destination" ]]; then
  printf 'Destination already exists: %s\nChoose another path or move the existing file.\n' "$destination" >&2
  exit 1
fi
command -v cargo >/dev/null
command -v swiftc >/dev/null
command -v hdiutil >/dev/null
mkdir -p "$(dirname "$destination")"
build_dir="$(mktemp -d "${TMPDIR:-/tmp}/clawie-app.XXXXXXXX")"
trap 'rm -rf "$build_dir"' EXIT
app="$build_dir/contents/Clawie.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources" "$build_dir/Clawie.iconset"
cargo build --manifest-path "$manifest" --release -p rusty-claude-cli --bin claw
cp "$root/rust-clawie/rust/target/release/claw" "$app/Contents/MacOS/claw"
MACOSX_DEPLOYMENT_TARGET=12.0 swiftc -O "$root/macos/ClawieApp.swift" -o "$app/Contents/MacOS/Clawie" -framework AppKit -framework WebKit
for size in 16 32 128 256 512; do
  sips -z "$size" "$size" "$root/clawie-pixel-shrimp.png" --out "$build_dir/Clawie.iconset/icon_${size}x${size}.png" >/dev/null
  double=$((size * 2))
  sips -z "$double" "$double" "$root/clawie-pixel-shrimp.png" --out "$build_dir/Clawie.iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$build_dir/Clawie.iconset" -o "$app/Contents/Resources/Clawie.icns"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleName</key><string>Clawie</string>
<key>CFBundleDisplayName</key><string>Clawie</string>
<key>CFBundleIdentifier</key><string>com.clawie.webui</string>
<key>CFBundleExecutable</key><string>Clawie</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>$version</string>
<key>CFBundleVersion</key><string>$version</string>
<key>CFBundleIconFile</key><string>Clawie</string>
<key>LSMinimumSystemVersion</key><string>12.0</string>
<key>NSHighResolutionCapable</key><true/>
<key>NSAppTransportSecurity</key><dict><key>NSAllowsLocalNetworking</key><true/></dict>
</dict></plist>
PLIST
codesign --force --sign - "$app/Contents/MacOS/claw"
codesign --force --deep --sign - "$app"
codesign --verify --deep --strict "$app"
ln -s /Applications "$build_dir/contents/Applications"
hdiutil create -quiet -volname "Clawie $version" -srcfolder "$build_dir/contents" -format UDZO "$build_dir/Clawie.dmg"
cp -n "$build_dir/Clawie.dmg" "$destination"
if [[ ! -f "$destination" ]]; then printf 'Unable to create %s\n' "$destination" >&2; exit 1; fi
printf 'Created %s\n' "$destination"
