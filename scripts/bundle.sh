#!/bin/bash
# Builds target/Laras-rs.app: the release binary plus an Info.plist, signed.
# Signing with the same identity every time keeps the audio recording permission
# from being asked again after each build.
# SIGN_IDENTITY picks the certificate; the release build on GitHub passes "-" (ad-hoc),
# because it has no certificate.
set -euo pipefail
cd "$(dirname "$0")/.."

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
SIGN_IDENTITY="${SIGN_IDENTITY:-Apple Development}"

cargo build --release

APP="target/Laras-rs.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp target/release/laras-rs "$APP/Contents/MacOS/laras-rs"
cp assets/AppIcon.icns "$APP/Contents/Resources/AppIcon.icns"

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key><string>com.aldryandimas.LarasRs</string>
    <key>CFBundleName</key><string>Laras</string>
    <key>CFBundleIconFile</key><string>AppIcon</string>
    <key>CFBundleExecutable</key><string>laras-rs</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleVersion</key><string>$VERSION</string>
    <key>CFBundleShortVersionString</key><string>$VERSION</string>
    <key>LSMinimumSystemVersion</key><string>15.4</string>
    <key>LSUIElement</key><true/>
    <key>NSAudioCaptureUsageDescription</key>
    <string>Laras changes the volume of individual apps by capturing their audio.</string>
</dict>
</plist>
PLIST

codesign --force --sign "$SIGN_IDENTITY" "$APP"
codesign --verify --verbose "$APP"
echo "built $APP $VERSION"
