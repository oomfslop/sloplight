#!/usr/bin/env bash
# Downloads the streaming helper's libraries for macOS 13 and later into libs/macos,
# for builds without Nix.
set -euo pipefail
cd "$(dirname "$0")/../../.."
rm -rf libs/macos
mkdir -p libs/macos
TMP=$(mktemp -d)
trap 'hdiutil detach -quiet "$TMP/ttf" 2>/dev/null || true; rm -rf "$TMP"' EXIT

curl -sSLf -o "$TMP/deps.zip" https://github.com/moonlight-stream/moonlight-qt-deps/releases/download/v19/macos-universal.zip
unzip -q "$TMP/deps.zip" -d libs/macos

curl -sSLf -o "$TMP/ttf.dmg" https://github.com/libsdl-org/SDL_ttf/releases/download/release-3.2.2/SDL3_ttf-3.2.2.dmg
hdiutil attach -quiet -nobrowse -readonly -mountpoint "$TMP/ttf" "$TMP/ttf.dmg"
TTF=libs/macos/lib/libSDL3_ttf.dylib
cp "$TMP/ttf/SDL3_ttf.xcframework/macos-arm64_x86_64/SDL3_ttf.framework/Versions/A/SDL3_ttf" "$TTF"
chmod u+w "$TTF"
install_name_tool -id @rpath/libSDL3_ttf.dylib -change @rpath/SDL3.framework/Versions/A/SDL3 @rpath/libSDL3.dylib "$TTF"
codesign --force --sign - "$TTF"

cd libs/macos/lib
for LIB in lib*.*.dylib; do
  ln -sf "$LIB" "${LIB%%.*}.dylib"
done
