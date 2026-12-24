#!/usr/bin/env bash
set -euo pipefail

# PrismDesk macOS (Apple Silicon / Intel) 一键编译与 .app 打包脚本
# 用法：将本仓库复制到 Mac 后，在仓库根目录执行：
#   chmod +x scripts/build-macos.sh && ./scripts/build-macos.sh

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT_DIR"

echo "=== [1/4] 检查 Rust 工具链 ==="
if ! command -v cargo >/dev/null 2>&1; then
    echo "未检测到 Rust，正在通过 rustup 安装..."
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
    # shellcheck disable=SC1091
    source "$HOME/.cargo/env"
fi

echo "=== [2/4] 检查可选的应用内 FFmpeg ==="
if [ -n "${PRISMDESK_FFMPEG:-}" ]; then
    test -f "$PRISMDESK_FFMPEG" && test -x "$PRISMDESK_FFMPEG" || {
        echo "请提供独立可执行的 macOS FFmpeg 文件" >&2
        exit 1
    }
    codesign --verify --strict "$PRISMDESK_FFMPEG"
else
    echo "未指定 PRISMDESK_FFMPEG。应用仍支持原生 HEVC 和无损 RGB。"
fi

echo "=== [3/4] 编译原生 macOS Release 客户端与被控端 (Metal + Retina + CoreGraphics) ==="
cargo build --release -p prism-client -p prism-host

echo "=== [4/4] 打包 Retina 原生 PrismDesk.app ==="
APP_DIR="$ROOT_DIR/dist/PrismDesk.app"
rm -rf "$APP_DIR"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"

cp "$ROOT_DIR/target/release/PrismDesk" "$APP_DIR/Contents/MacOS/PrismDesk"
cp "$ROOT_DIR/target/release/prism-host" "$APP_DIR/Contents/MacOS/prism-host"
chmod +x "$APP_DIR/Contents/MacOS/PrismDesk" "$APP_DIR/Contents/MacOS/prism-host"
if [ -n "${PRISMDESK_FFMPEG:-}" ]; then
    /usr/bin/ditto "$PRISMDESK_FFMPEG" "$APP_DIR/Contents/MacOS/ffmpeg"
fi

if [ -f "$ROOT_DIR/assets/prismdesk.png" ] && command -v iconutil >/dev/null 2>&1; then
    ICONSET="$ROOT_DIR/dist/PrismDesk.iconset"
    rm -rf "$ICONSET" && mkdir -p "$ICONSET"
    sips -z 16 16     "$ROOT_DIR/assets/prismdesk.png" --out "$ICONSET/icon_16x16.png" >/dev/null
    sips -z 32 32     "$ROOT_DIR/assets/prismdesk.png" --out "$ICONSET/icon_16x16@2x.png" >/dev/null
    sips -z 32 32     "$ROOT_DIR/assets/prismdesk.png" --out "$ICONSET/icon_32x32.png" >/dev/null
    sips -z 64 64     "$ROOT_DIR/assets/prismdesk.png" --out "$ICONSET/icon_32x32@2x.png" >/dev/null
    sips -z 128 128   "$ROOT_DIR/assets/prismdesk.png" --out "$ICONSET/icon_128x128.png" >/dev/null
    sips -z 256 256   "$ROOT_DIR/assets/prismdesk.png" --out "$ICONSET/icon_128x128@2x.png" >/dev/null
    sips -z 256 256   "$ROOT_DIR/assets/prismdesk.png" --out "$ICONSET/icon_256x256.png" >/dev/null
    sips -z 512 512   "$ROOT_DIR/assets/prismdesk.png" --out "$ICONSET/icon_256x256@2x.png" >/dev/null
    sips -z 512 512   "$ROOT_DIR/assets/prismdesk.png" --out "$ICONSET/icon_512x512.png" >/dev/null
    iconutil -c icns "$ICONSET" -o "$APP_DIR/Contents/Resources/PrismDesk.icns"
    rm -rf "$ICONSET"
fi

cat > "$APP_DIR/Contents/Info.plist" << 'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>PrismDesk</string>
    <key>CFBundleDisplayName</key>
    <string>PrismDesk</string>
    <key>CFBundleIdentifier</key>
    <string>com.prismdesk.client</string>
    <key>CFBundleVersion</key>
    <string>1.0.0</string>
    <key>CFBundleShortVersionString</key>
    <string>1.0.0</string>
    <key>CFBundleExecutable</key>
    <string>PrismDesk</string>
    <key>CFBundleIconFile</key>
    <string>PrismDesk</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <false/>
</dict>
</plist>
EOF

echo ""
echo "编译打包完成！"
echo "  双击运行: open \"$APP_DIR\""
echo "  命令行运行: \"$ROOT_DIR/target/release/PrismDesk\""
