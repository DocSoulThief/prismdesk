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

echo "=== [2/4] 检查 FFmpeg（用于 HEVC / H.264 4:4:4 原画解码）==="
if ! command -v ffmpeg >/dev/null 2>&1 && [ ! -x /opt/homebrew/bin/ffmpeg ] && [ ! -x /usr/local/bin/ffmpeg ]; then
    if command -v brew >/dev/null 2>&1; then
        echo "正在通过 Homebrew 安装 ffmpeg..."
        brew install ffmpeg
    else
        echo "提示：未检测到 Homebrew/ffmpeg。你仍可立即使用 100% 无损 RGB 模式；"
        echo "如需 HEVC/H.264 4:4:4 视频流，建议安装: brew install ffmpeg"
    fi
fi

echo "=== [3/4] 编译原生 macOS Release 客户端 (Metal + Retina 4:4:4) ==="
cargo build --release -p prism-client

echo "=== [4/4] 打包 Retina 原生 PrismDesk.app ==="
APP_DIR="$ROOT_DIR/dist/PrismDesk.app"
rm -rf "$APP_DIR"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"

cp "$ROOT_DIR/target/release/PrismDesk" "$APP_DIR/Contents/MacOS/PrismDesk"
chmod +x "$APP_DIR/Contents/MacOS/PrismDesk"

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
    <string>0.2.3</string>
    <key>CFBundleShortVersionString</key>
    <string>0.2.3</string>
    <key>CFBundleExecutable</key>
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
