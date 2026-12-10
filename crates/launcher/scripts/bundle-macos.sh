#!/usr/bin/env bash
# Builds sloplight in release mode and assembles Sloplight.app.
# The bundle declares the Local Network / Bonjour usage macOS requires for
# LAN connections and mDNS discovery, and embeds the streaming helper
# (the Moonlight.app from `nix build '.?submodules=1'`) when it exists.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --release
TARGET=../../target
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
HELPER_SRC=${HELPER_SRC:-../../result/Applications/Moonlight.app}
if [ -d "$HELPER_SRC" ]; then
  # Dereference the Nix store symlinks so the bundle is self-contained
  cp -RL "$HELPER_SRC" "$APP/Contents/Helpers/Moonlight.app"
  chmod -R u+w "$APP/Contents/Helpers/Moonlight.app"  # copies from the Nix store are read-only
  # Give the helper its own identity so Launch Services doesn't apply the installed
  # Moonlight.app's per-app settings (notably the notch "safe area" compatibility mode).
  HELPER_PLIST="$APP/Contents/Helpers/Moonlight.app/Contents/Info.plist"
  /usr/libexec/PlistBuddy -c "Set :CFBundleIdentifier com.sloplight.helper" "$HELPER_PLIST"
  /usr/libexec/PlistBuddy -c "Delete :NSPrefersDisplaySafeAreaCompatibilityMode" "$HELPER_PLIST" 2>/dev/null || true
  # false = full-screen Space sits below the camera housing unscaled (true only makes macOS
  # scale the whole output down to fit below it).
  /usr/libexec/PlistBuddy -c "Add :NSPrefersDisplaySafeAreaCompatibilityMode bool false" "$HELPER_PLIST"
  echo "Embedded streaming helper from $HELPER_SRC"
else
  echo "No helper at $HELPER_SRC (run nix build at the repository root first); the app will look for Moonlight.app elsewhere"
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
"$LSREGISTER" -f "$APP/Contents/Helpers/Moonlight.app" >/dev/null 2>&1 || true
"$LSREGISTER" -f "$APP" >/dev/null 2>&1 || true
echo "Built $APP"
echo "Run:  open $APP      (macOS asks for Local Network access on first use)"
