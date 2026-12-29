#!/bin/bash
# 打包 Meeting Transcriber.app：图标集 + Info.plist + 释放版二进制 + CAM++ 模型 + ad-hoc 签名。
# 用法：bash scripts/build-app.sh
# 前置：已执行 cargo build --release（需要代理环境变量，见 README）。
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
APP="$ROOT/dist/Meeting Transcriber.app"
CONTENTS="$APP/Contents"
MACOS="$CONTENTS/MacOS"
RES="$CONTENTS/Resources"
BIN="$ROOT/target/release/MeetingTranscriber"
SRC_ICON="$ROOT/assets/icon-1024.png"
MODEL="$ROOT/assets/campplus.onnx"

[ -x "$BIN" ] || { echo "缺少 release 二进制：$BIN（先跑 cargo build --release）" >&2; exit 1; }
[ -f "$SRC_ICON" ] || { echo "缺少图标源图：$SRC_ICON" >&2; exit 1; }
[ -f "$MODEL" ] || { echo "缺少模型：$MODEL" >&2; exit 1; }

WORK="$(mktemp -d /tmp/mt-pkg.XXXXXX)"
trap 'mv "$WORK" "$HOME/Desktop/_待删除/mt-pkg-$(date +%s)" 2>/dev/null || true' EXIT
ICONSET="$WORK/MeetingTranscriber.iconset"
mkdir -p "$ICONSET"

# 源图 1254×1254 先归一化为 1024×1024，再生成 macOS 图标集
BASE="$WORK/base-1024.png"
sips -z 1024 1024 "$SRC_ICON" --out "$BASE" >/dev/null
for spec in "16 icon_16x16" "32 icon_16x16@2x" "32 icon_32x32" "64 icon_32x32@2x" \
            "128 icon_128x128" "256 icon_128x128@2x" "256 icon_256x256" "512 icon_256x256@2x" \
            "512 icon_512x512" "1024 icon_512x512@2x"; do
  set -- $spec
  sips -z "$1" "$1" "$BASE" --out "$ICONSET/$2.png" >/dev/null
done
ICNS="$WORK/MeetingTranscriber.icns"
iconutil -c icns "$ICONSET" -o "$ICNS"

rm -rf "$APP"
mkdir -p "$MACOS" "$RES"
cp "$BIN" "$MACOS/MeetingTranscriber"
cp "$MODEL" "$RES/campplus.onnx"
cp "$ICNS" "$RES/MeetingTranscriber.icns"

cat > "$CONTENTS/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>zh_CN</string>
    <key>CFBundleDisplayName</key>
    <string>Meeting Transcriber</string>
    <key>CFBundleExecutable</key>
    <string>MeetingTranscriber</string>
    <key>CFBundleIconFile</key>
    <string>MeetingTranscriber</string>
    <key>CFBundleIdentifier</key>
    <string>com.thiswind.meeting-transcriber</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>Meeting Transcriber</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>1.0.0</string>
    <key>CFBundleVersion</key>
    <string>1</string>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.productivity</string>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSPrincipalClass</key>
    <string>NSApplication</string>
    <key>NSMicrophoneUsageDescription</key>
    <string>需要使用内置麦克风录制会议音频，以便实时转写并生成会议记录。</string>
</dict>
</plist>
PLIST

codesign --force --deep --sign - "$APP"
codesign --verify --deep --strict "$APP"
echo "已打包：$APP"
ls -l "$MACOS" "$RES"
