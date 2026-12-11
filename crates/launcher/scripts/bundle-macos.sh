#!/usr/bin/env bash
# Builds the launcher and the streaming helper in release mode and assembles Sloplight.app.
# The bundle declares the Local Network / Bonjour usage macOS requires for
# LAN connections and mDNS discovery.
# The helper's libraries come from libs/macos if setup-deps.sh downloaded them, or else
# from the Nix dev shell.
set -euo pipefail
cd "$(dirname "$0")/.."
TARGET=../../target
LIBS=$(cd ../.. && pwd)/libs/macos
if [ -d "$LIBS" ]; then
  export FFMPEG_DIR="$LIBS" LIBRARY_PATH="$LIBS/lib"
fi
cargo build --release -p sloplight -p stream-helper
APP=${APP:-$TARGET/Sloplight.app}
[ -e "$APP" ] && chmod -R u+w "$APP"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources" "$APP/Contents/Helpers"
cp $TARGET/release/sloplight "$APP/Contents/MacOS/sloplight"
cat > "$APP/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>Sloplight</string>
  <key>CFBundleDisplayName</key><string>Sloplight</string>
  <key>CFBundleIdentifier</key><string>com.sloplight.launcher</string>
  <key>CFBundleVersion</key><string>0.1.0</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleExecutable</key><string>sloplight</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSLocalNetworkUsageDescription</key>
  <string>Sloplight finds and talks to Apollo, Sunshine and GeForce Experience hosts on your local network.</string>
  <key>NSBonjourServices</key>
  <array><string>_nvstream._tcp</string></array>
</dict>
</plist>
PLIST
# An app of its own: a bare executable gets the launcher's settings from macOS, like its
# treatment of the notch
HELPER="$APP/Contents/Helpers/SloplightStream.app"
mkdir -p "$HELPER/Contents/MacOS" "$HELPER/Contents/Resources"
cp $TARGET/release/sloplight-stream "$HELPER/Contents/MacOS/"
cp ../stream-helper/assets/moonlight.icns "$HELPER/Contents/Resources/"
cp ../stream-helper/assets/Info.plist "$HELPER/Contents/"
if [ -d "$LIBS" ]; then
  mkdir "$HELPER/Contents/Frameworks"
  cp "$LIBS"/lib/lib{avcodec,avutil,opus}.*.dylib "$LIBS"/lib/lib{SDL3,SDL3_ttf}.dylib "$HELPER/Contents/Frameworks/"
  install_name_tool -add_rpath @executable_path/../Frameworks "$HELPER/Contents/MacOS/sloplight-stream"
else
  # (it asks where a library is if it can't find it)
  for BINARY in "$APP/Contents/MacOS/sloplight" "$HELPER/Contents/MacOS/sloplight-stream"; do
    dylibbundler --bundle-deps --create-dir --install-path @executable_path/../Frameworks/ \
      --fix-file "$BINARY" --dest-dir "$(dirname "$BINARY")/../Frameworks/" <<< quit
  done
fi
# Local Network grants are tied to the signing identity, and an ad-hoc one changes with every build
IDENTITY=-
if [ -z "${CI:-}" ]; then
  IDENTITY=sloplight-dev
  if ! security find-identity -p codesigning | grep -q "\"$IDENTITY\""; then
    TMP=$(mktemp -d)
    trap 'rm -rf "$TMP"' EXIT
    printf '[req]\ndistinguished_name = dn\nx509_extensions = ext\nprompt = no\n[dn]\nCN = %s\n[ext]\nbasicConstraints = critical,CA:false\nkeyUsage = critical,digitalSignature\nextendedKeyUsage = critical,codeSigning\n' "$IDENTITY" > "$TMP/req.cnf"
    # LibreSSL: OpenSSL 3 defaults to AES-encrypted PKCS#12, which `security import` rejects
    /usr/bin/openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -keyout "$TMP/key.pem" -out "$TMP/cert.pem" -config "$TMP/req.cnf" 2>/dev/null
    # empty passphrase trips a MAC mismatch on import
    /usr/bin/openssl pkcs12 -export -passout pass:sloplight -name "$IDENTITY" -inkey "$TMP/key.pem" -in "$TMP/cert.pem" -out "$TMP/id.p12"
    security import "$TMP/id.p12" -k "$HOME/Library/Keychains/login.keychain-db" -P sloplight -T /usr/bin/codesign
  fi
fi
codesign --force --deep --timestamp=none --sign "$IDENTITY" "$APP"
# Register both bundles so Launch Services picks up the identifiers and plist keys.
LSREGISTER=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
"$LSREGISTER" -f "$HELPER" >/dev/null 2>&1 || true
"$LSREGISTER" -f "$APP" >/dev/null 2>&1 || true
echo "Built $APP"
echo "Run:  open $APP      (macOS asks for Local Network access on first use)"
