#!/bin/sh
# Builds a release binary and wraps it in "target/DB Viewer.app".
#   --install    replaces /Applications/DB Viewer.app with it
#   --universal  builds for Apple silicon and Intel and merges them (used by CI)
# VERSION overrides the version from Cargo.toml.
set -e
cd "$(dirname "$0")"
VERSION="${VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)}"
APP="target/DB Viewer.app"
rm -rf "$APP" && mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
if [ "$1" = "--universal" ]; then
  cargo build --release --target aarch64-apple-darwin
  cargo build --release --target x86_64-apple-darwin
  lipo -create -output "$APP/Contents/MacOS/dbviewer" \
    target/aarch64-apple-darwin/release/dbviewer target/x86_64-apple-darwin/release/dbviewer
else
  cargo build --release
  cp target/release/dbviewer "$APP/Contents/MacOS/dbviewer"
fi
cp build/darwin/icons.icns "$APP/Contents/Resources/AppIcon.icns"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>DB Viewer</string>
  <key>CFBundleDisplayName</key><string>DB Viewer</string>
  <key>CFBundleIdentifier</key><string>nl.bigbridge.dbviewer</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundleExecutable</key><string>dbviewer</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleVersion</key><string>$VERSION</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>LSMinimumSystemVersion</key><string>12.0</string>
</dict></plist>
PLIST
# SIGN_IDENTITY overrides the identity from scripts/setup-signing.sh; "-" signs ad hoc
name="DB Viewer Code Signing"
id="${SIGN_IDENTITY:-}"
if [ -n "$id" ]; then
  name="$id"
else
  # by hash: signing by name fails when the keychain holds two certificates with that name
  id=$(security find-identity -v -p codesigning 2>/dev/null | awk -v n="\"$name\"" 'index($0, n) { print $2; exit }')
fi
if [ -z "$id" ] || [ "$id" = "-" ]; then
  echo "Signing ad hoc. Run scripts/setup-signing.sh once so the Keychain stops asking after each rebuild."
  id="-"
else
  echo "Signing with \"$name\""
fi
if ! out=$(codesign --force --deep -s "$id" "$APP" 2>&1); then
  echo "$out" >&2
  exit 1
fi
echo "Built $APP ($VERSION)"
if [ "$1" = "--install" ]; then
  rm -rf "/Applications/DB Viewer.app"
  cp -R "$APP" /Applications/
  /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f "/Applications/DB Viewer.app"
  echo "Installed to /Applications"
fi
