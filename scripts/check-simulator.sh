#!/bin/sh
# Checks the simulator service against a temporary iOS simulator.
#
#   scripts/check-simulator.sh [udid]
#
# Pass the UDID of a booted device to reuse it; the checks shut it down and
# boot it again. Otherwise this creates one, boots it, and deletes it
# afterwards. A second temporary device is always created but never booted. RAKU_CODESIGN_IDENTITY signs with the
# hardened runtime, the way a release build does.
set -eu
cd "$(dirname "$0")/.."

target="${CARGO_TARGET_DIR:-target}"
identity="${RAKU_CODESIGN_IDENTITY:--}"
work=$(mktemp -d "${TMPDIR:-/tmp}/raku-simulator.XXXXXX")
created=""
cleanup() {
  for device in $created; do
    xcrun simctl shutdown "$device" >/dev/null 2>&1 || true
    xcrun simctl delete "$device" >/dev/null 2>&1 || true
  done
}
trap cleanup EXIT INT TERM

cargo build -p raku-simulator-service --bin raku-simulator-service
cargo build -p raku-simulator --example live_check --example view_check

app="$work/RakuSimulatorCheck.app"
mkdir -p "$app/Contents/MacOS"
for check in live_check view_check; do
  cp "$target/debug/examples/$check" "$app/Contents/MacOS/$check"
done
cat > "$app/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>sh.raku.simulator-check</string>
<key>CFBundleName</key><string>RakuSimulatorCheck</string>
<key>CFBundleExecutable</key><string>live_check</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>LSUIElement</key><true/>
</dict></plist>
PLIST
service=$(scripts/bundle-simulator-service.sh \
  "$target/debug/raku-simulator-service" "$app/Contents" sh.raku.simulator-check)
codesign --force --options runtime --sign "$identity" "$service"
codesign --force --options runtime --sign "$identity" "$app/Contents/MacOS/view_check"
codesign --force --options runtime --sign "$identity" "$app"

udid="${1:-}"
runtime=$(xcrun simctl list runtimes available --json | plutil -extract runtimes json -o - - |
    tr '{' '\n' | sed -n 's/.*"identifier" *: *"\(com.apple.CoreSimulator.SimRuntime.iOS[^"]*\)".*/\1/p' | sort | tail -1)
create() {
  xcrun simctl create "$1" com.apple.CoreSimulator.SimDeviceType.iPhone-17-Pro "$runtime"
}
spare=$(create "Raku Check spare")
created="$spare"
if [ -z "$udid" ]; then
  udid=$(create "Raku Check")
  created="$created $udid"
  xcrun simctl bootstatus "$udid" -b >/dev/null
fi

"$app/Contents/MacOS/live_check" "$udid" "$work"
"$app/Contents/MacOS/view_check" "$udid" "$work" "$spare"
echo "Screens: $work"
