#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/.."
work=$(mktemp -d "${TMPDIR:-/tmp}/intendant-picker.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
xcrun swiftc -swift-version 5 -target "$(uname -m)-apple-macosx14.0" -warnings-as-errors \
  macos-app/tests/account-picker/main.swift macos-app/AccountPicker.swift \
  -framework Cocoa -framework WebKit -framework LocalAuthentication -o "$work/tests"
"$work/tests"
