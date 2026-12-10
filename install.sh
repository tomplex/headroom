#!/bin/sh -e
# Build Headroom, put it in ~/Applications, and start it now and at every login.
cd "$(dirname "$0")"
cargo tauri build
app="$HOME/Applications/Headroom.app"
plist="$HOME/Library/LaunchAgents/com.tom.headroom.plist"
domain="gui/$(id -u)"

pkill -x headroom || true
while pgrep -x headroom >/dev/null; do sleep 0.2; done
mkdir -p "$HOME/Applications"
rm -rf "$app"
cp -R target/release/bundle/macos/Headroom.app "$app"

# Through `open`, never the binary itself: the raw binary dies in the PNG
# decoder while Tauri loads the app icon (tauri-apps/tauri#7351, #11912).
cat > "$plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>com.tom.headroom</string>
  <key>ProgramArguments</key><array><string>/usr/bin/open</string><string>$app</string></array>
  <key>RunAtLoad</key><true/>
</dict></plist>
PLIST
launchctl bootout "$domain" "$plist" 2>/dev/null || true
launchctl bootstrap "$domain" "$plist" || open "$app"
echo "Headroom installed: $app (starts at login)"
