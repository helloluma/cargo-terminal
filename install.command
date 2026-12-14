#!/bin/sh
# Builds Cargo and puts it in Applications, where Launchpad, Spotlight and the Dock find it.
# Double-click this file, or run `./install.command <folder>` to install somewhere else.
# Run it again after a change to the code to update the app.
set -eu
cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PATH"
dest="${1:-/Applications}/Cargo.app"
if pgrep -f "$dest/Contents/MacOS/Cargo" >/dev/null; then
  echo "Cargo is open. Quit it, then run this again."
  exit 1
fi
cargo build --release
[ -f icon/Cargo.icns ] || icon/build.sh

# Put together beside the old app, then swapped in, so a failed build leaves the old one.
stage=$(mktemp -d)
app="$stage/Cargo.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
# The file inside is "Cargo" only here: on the PATH that name belongs to Rust's build tool.
cp target/release/terminal-beta "$app/Contents/MacOS/Cargo"
cp icon/Cargo.icns "$app/Contents/Resources/Cargo.icns"
cat > "$app/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>Cargo</string>
  <key>CFBundleDisplayName</key><string>Cargo</string>
  <key>CFBundleExecutable</key><string>Cargo</string>
  <key>CFBundleIconFile</key><string>Cargo</string>
  <key>CFBundleIdentifier</key><string>com.edwardguillen.cargo</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>CFBundleVersion</key><string>1</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
# Signed for this Mac only, so the icon and the settings above are part of the app.
codesign --force --sign - "$app"
rm -rf "$dest"
mv "$app" "$dest"
rmdir "$stage"
echo "Cargo is installed: $dest"
