#!/bin/sh
# Builds Cargo and puts it in Applications, where Launchpad, Spotlight and the Dock find it.
# Double-click this file, or run `./install.command <folder>` to install somewhere else.
# Run it again after a change to the code to update the app.
set -eu
cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PATH"
dest="${1:-/Applications}/Cargo.app"
# True when this runs in one of that Cargo's own tabs, where quitting Cargo would end it too.
inside() {
  pid=$$
  while [ "${pid:-1}" -gt 1 ]; do
    case "$(ps -o command= -p "$pid")" in "$dest/Contents/MacOS/Cargo"*) return 0 ;; esac
    pid=$(ps -o ppid= -p "$pid" | tr -d ' ')
  done
  return 1
}
# The wait for Cargo to close (below) needs someone at a Terminal window outside it.
if pgrep -f "$dest/Contents/MacOS/Cargo" >/dev/null && { ! [ -t 0 ] || inside; }; then
  echo "Cargo is open. Double-click install.command in Finder: it waits for you to quit Cargo, then opens the new one."
  exit 1
fi
cargo build --release
[ -f icon/Cargo.icns ] || icon/build.sh

# macOS keeps permissions (Full Disk Access, Screen Recording, the microphone) for a signature. A
# Developer ID certificate, when this Mac has one, is the same signature for every build; without
# one the app is signed for this Mac only, and macOS asks again after each update.
# Picked by its number: after a renewal two can share a name. No timestamp: that needs the internet.
signer=$(security find-identity -v -p codesigning | awk '/"Developer ID Application: / { print $2; exit }')
signer=${signer:--}

# Put together beside the old app, then swapped in, so a failed build leaves the old one.
stage=$(mktemp -d)
app="$stage/Cargo.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
# Never named Cargo: this folder is on the PATH of every tab (the terminal engine adds it, and
# `listen` is run from it), and on a disk that ignores case `cargo` typed in a tab would open
# this app in place of Rust's build tool.
cp target/release/terminal-beta "$app/Contents/MacOS/CargoTerminal"
cp icon/Cargo.icns "$app/Contents/Resources/Cargo.icns"
# The Record button's helper: Apple's on-device speech engine, which needs macOS 26, and the
# speaker labels (fetched by Swift the first time, so the first build needs the internet).
if swift build -c release --package-path listen && cp listen/.build/release/listen "$app/Contents/MacOS/listen"; then
  codesign --force --timestamp=none --sign "$signer" "$app/Contents/MacOS/listen"
elif [ -x "$dest/Contents/MacOS/listen" ]; then
  cp "$dest/Contents/MacOS/listen" "$app/Contents/MacOS/listen"
  echo "Kept the Record helper you had: the new one did not build (its first build needs the internet)."
else
  echo "Built without Record: it needs macOS 26, Xcode's Swift, and the internet for its first build."
fi
cat > "$app/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>Cargo</string>
  <key>CFBundleDisplayName</key><string>Cargo</string>
  <key>CFBundleExecutable</key><string>CargoTerminal</string>
  <key>CFBundleIconFile</key><string>Cargo</string>
  <key>CFBundleIdentifier</key><string>com.edwardguillen.cargo</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>CFBundleVersion</key><string>1</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSMicrophoneUsageDescription</key><string>Cargo records your microphone when you press Record and turns it into text. During a voice call it only shows how loud you are.</string>
  <key>NSAudioCaptureUsageDescription</key><string>Cargo shows how loud Claude is during a voice call. Nothing is recorded.</string>
</dict>
</plist>
PLIST
if ls "$app/Contents/MacOS" | grep -qix cargo; then
  echo "A file named cargo is in the app's program folder, which is on every tab's PATH. Rename it."
  exit 1
fi
# Signed last, so the icon and the settings above are part of the app.
codesign --force --timestamp=none --sign "$signer" "$app"
# Built while Cargo stays open; only the swap waits for it to close.
if pgrep -f "$dest/Contents/MacOS/Cargo" >/dev/null; then
  echo "Ready. Quit Cargo (Command-Q) and the new one goes in and opens."
  while pgrep -f "$dest/Contents/MacOS/Cargo" >/dev/null; do sleep 1; done
fi
rm -rf "$dest"
mv "$app" "$dest"
rmdir "$stage"
echo "Cargo is installed: $dest"
# Opened for him only in Applications; a test install in another folder stays closed.
if [ $# -eq 0 ]; then open "$dest"; fi
