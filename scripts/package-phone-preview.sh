#!/bin/bash
set -euo pipefail
# Build a separate Apple silicon test app from the two trusted Mac host
# binaries. No installation, updater checkout, keychain changes or notarization.
# Usage: scripts/package-phone-preview.sh path/to/unpacked/phone-host [new-output-dir]
cd "$(dirname "$0")/.."
host=${1:?Pass a directory containing the intendant and intendant-runtime binaries}
root=${2:-target/phone-preview}
[[ "$(uname -m)" == arm64 && -x "$host/intendant" && -x "$host/intendant-runtime" ]] || {
  echo "Expected Apple silicon and both executable host binaries." >&2
  exit 1
}
if [[ -e "$root" ]]; then
  echo "Choose a new output directory. $root already exists." >&2
  exit 1
fi
mkdir -p "$root"
cache=${SWIFT_MODULE_CACHE_PATH:-"$root/swift-cache"}
swiftc -target arm64-apple-macosx14.0 -module-cache-path "$cache" \
  macos-app/tests/phone-preview/main.swift macos-app/BackendSupervisor.swift -o "$root/check-preview"
"$root/check-preview"
app="$root/Intendant Phone Host.app"
mac="$app/Contents/MacOS"
res="$app/Contents/Resources"
lib="$app/Contents/Frameworks"
mkdir -p "$mac" "$res" "$lib"
swiftc -target arm64-apple-macosx14.0 -module-cache-path "$cache" \
  -o "$mac/Intendant" macos-app/main.swift macos-app/BackendSupervisor.swift \
  macos-app/UpdateChecker.swift macos-app/AgentViewModel.swift macos-app/AgentViewTransport.swift macos-app/AgentView.swift \
  -framework Cocoa -framework WebKit
cp "$host/intendant" "$mac/intendant-bin"
cp "$host/intendant-runtime" "$mac/intendant-runtime"
cp macos-app/AppIcon.icns LICENSE "$res/"
# Use the libvpx ABI required by this host build.
cp /opt/homebrew/opt/libvpx/LICENSE "$res/libvpx-LICENSE"
cp /opt/homebrew/opt/libvpx/lib/libvpx.12.dylib "$lib/"
chmod u+w "$lib/libvpx.12.dylib"
install_name_tool -id '@executable_path/../Frameworks/libvpx.12.dylib' "$lib/libvpx.12.dylib"
for file in "$mac/"*; do
  if otool -L "$file" | grep -q '/opt/homebrew/opt/libvpx/lib/libvpx.12.dylib'; then
    install_name_tool -change /opt/homebrew/opt/libvpx/lib/libvpx.12.dylib '@executable_path/../Frameworks/libvpx.12.dylib' "$file"
  fi
done
sed -n '/^<?xml version=/,/^<\/plist>/p' scripts/bundle-macos.sh | sed '/^<\/plist>/q' | sed -e 's/${APP_VERSION}/0.2.0-alpha.7-phone.3/g' -e 's/${MACOS_MIN_VERSION}/14.0/g' -e 's/${BUNDLE_ID}/dev.intendant.phone-host-preview/g' > "$app/Contents/Info.plist"
plutil -replace CFBundleDisplayName -string 'Intendant Phone Host' "$app/Contents/Info.plist"
plutil -replace CFBundleName -string 'Intendant Phone Host' "$app/Contents/Info.plist"
plutil -replace CFBundleVersion -string 3 "$app/Contents/Info.plist"
plutil -lint "$app/Contents/Info.plist"
for bin in "$lib"/*.dylib "$mac"/intendant-*; do codesign --force --sign - "$bin"; done
codesign --force --sign - "$app"
codesign --verify --deep --strict --verbose=2 "$app"
if otool -L "$mac"/* | grep -E '[[:space:]]/(opt|Users|usr/local)/' ; then exit 1; fi
"$mac/intendant-bin" --version
ditto -c -k --keepParent "$app" "$root/Intendant-Mac-test.zip"
