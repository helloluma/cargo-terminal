#!/bin/sh
# Draws the icon and builds Cargo.icns from it.
set -eu
cd "$(dirname "$0")"
swift icon.swift Cargo.png
rm -rf Cargo.iconset && mkdir Cargo.iconset
for size in 16 32 128 256 512; do
  sips -z $size $size Cargo.png --out "Cargo.iconset/icon_${size}x${size}.png" >/dev/null
  sips -z $((size * 2)) $((size * 2)) Cargo.png --out "Cargo.iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns Cargo.iconset -o Cargo.icns
rm -rf Cargo.iconset
