#!/bin/sh
# Assembles raku-simulator.xpc and prints its path. The caller signs it.
#
#   bundle-simulator-service.sh <executable> <app Contents> <app bundle id>
set -eu

executable="$1"
contents="$2"
identifier="$3.simulator"
service="$contents/XPCServices/raku-simulator.xpc"

mkdir -p "$service/Contents/MacOS"
# Unlink first: a running service keeps its mapped file, where overwriting it
# in place would crash the process.
rm -f "$service/Contents/MacOS/raku-simulator-service"
cp "$executable" "$service/Contents/MacOS/raku-simulator-service"
chmod 755 "$service/Contents/MacOS/raku-simulator-service"
cat > "$service/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleExecutable</key>
	<string>raku-simulator-service</string>
	<key>CFBundleIdentifier</key>
	<string>$identifier</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>CFBundleName</key>
	<string>Raku Simulator</string>
	<key>CFBundlePackageType</key>
	<string>XPC!</string>
	<key>CFBundleShortVersionString</key>
	<string>1.0</string>
	<key>CFBundleVersion</key>
	<string>1</string>
	<key>LSMinimumSystemVersion</key>
	<string>13.0</string>
	<key>XPCService</key>
	<dict>
		<key>ServiceType</key>
		<string>Application</string>
		<key>RunLoopType</key>
		<string>NSRunLoop</string>
	</dict>
</dict>
</plist>
PLIST
xattr -cr "$service"
echo "$service"
