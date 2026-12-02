# PrismDesk — 原画级（4:4:4）公网远程控制软件

**PrismDesk** 是一款纯 Rust 编写的高性能、低延迟、原画级远程控制软件，专为代码开发、设计审图、高刷办公与异地远控场景打造。

## 核心特性

- **真正原画画质（YUV 4:4:4 + 100% 无损模式）**
  - **HEVC 4:4:4 / H.264 4:4:4**：全链路强制 `yuv444p` + Full-Range BT.709，自动调用本机 GPU 硬件编码（NVIDIA NVENC `hevc_nvenc`/`h264_nvenc`，自动兜底 `libx265`/`libx264`），文字边缘和红蓝细节像素级锐利。
  - **Lossless RGB Tile（100% 像素无损）**：纯 Rust 实现的脏矩形分块 + Zstd 无损模式，静止画面 0 带宽，代码/UI 100% 比特无损，且不依赖任何外部编解码器。
  - **GPU 端 WGSL 色彩还原**：客户端通过 `wgpu`（DX12 / Vulkan / Metal）直接上传 YUV 4:4:4 三平面纹理并在 GPU 着色器中完成精确 BT.709 Full-Range -> RGB 转换，支持点对点锐利（Nearest）与平滑缩放（Linear）实时切换。
- **公网异地穿透与端到端加密（QUIC TLS 1.3）**
  - 自带轻量单文件公网服务器 **`prism-server`**，提供 9 位设备 ID 注册、STUN 公网地址探测、双端并发 UDP NAT 打洞（P2P 直连）。
  - 处于双向对称 NAT 无法直连时，自动无缝切换至 **`prism-server` 加密中继**；中继全程包裹在端到端 QUIC TLS 1.3 密文中，服务器无法窥探屏幕画面或按键。
- **跨平台主控端 + 原生 Windows 被控端**
  - **Windows 被控端 (`prism-host`)**：DXGI Desktop Duplication 显存桌面采集 + Windows `SendInput` 硬件扫描码键盘/绝对与相对鼠标注入（带断线自动释放按键防卡键机制）。
  - **跨平台主控端 (`prism-client`)**：支持 Windows / macOS / Linux，`winit` 物理键码自动映射 Windows Set-1 扫描码，自带实时延迟/帧率/码率/传输模式 HUD（`F9` 显示/隐藏，`F10` 相对鼠标，`F11` 全屏）。

## 目录结构

```text
crates/
├── prism-proto/   # 共享二进制协议、分片重组、纯 Rust 100% 无损 RGB Tile 编解码
├── prism-server/  # 公网信令、STUN 与端到端加密中继服务
├── prism-net/     # QUIC TLS 1.3 传输层（统一复用单 UDP 口处理直连、NAT 打洞与加密中继）
├── prism-host/    # Windows DXGI 桌面采集、NVENC/FFmpeg 4:4:4 硬编、SendInput 键鼠控制
└── prism-client/  # 跨平台 winit + wgpu (WGSL 4:4:4) + egui 桌面客户端
```

## 快速编译

```powershell
cargo build --release --workspace
```

编译产物位于 `target/release/`：
- `prism-server.exe`（可部署到任意有公网 IP 的 Linux / Windows 云服务器，开放 UDP `19444` 端口）
- `prism-host.exe`（运行在被控 Windows 电脑上）
- `prism-client.exe`（运行在 Windows / macOS / Linux 主控电脑上）

## 快速启动

### 1. 启动公网信令/中继服务器（或本地测试）

```powershell
.\target\release\prism-server.exe --bind 0.0.0.0:19444
```

### 2. 启动 Windows 被控端

```powershell
# 连接公网信令服（自动生成 9 位设备 ID 与密码）
.\target\release\prism-host.exe --server <你的服务器IP>:19444

# 或指定固定设备 ID 与密码
.\target\release\prism-host.exe --server 127.0.0.1:19444 --id 123456789 --password my-secret
```

### 3. 启动主控端

#### macOS 主控端（Apple Silicon / Intel）

将项目源码（或 `prismdesk-mac-src.zip`）复制到 Mac 后，在终端执行一键脚本：

```bash
chmod +x scripts/build-macos.sh && ./scripts/build-macos.sh
open dist/PrismDesk.app
```

- 自动启用 **Metal GPU 着色器渲染**、**Retina 高分屏点对点显示** 与 **Mac 键位适配（`⌘ ↔ Ctrl`）**
- 自动探测 Homebrew `ffmpeg`（`/opt/homebrew/bin/ffmpeg` 或 `/usr/local/bin/ffmpeg`）用于 HEVC/H.264 4:4:4 原画解码；即使未安装 `ffmpeg` 也可直接使用 `Lossless RGB` 100% 无损模式

#### Windows 主控端

```powershell
# 图形界面启动
.\target\release\prism-client.exe

# 或通过命令行直接自动连接
.\target\release\prism-client.exe --server 127.0.0.1:19444 --id 123456789 --password my-secret --codec hevc444 --auto-connect
```

## 快捷键（连接后）

- **`F9`**：显示 / 隐藏顶部原画监控与切换栏（HUD）
- **`F10`**：开启 / 关闭相对鼠标锁定模式（适用于 3D 建模、FPS 游戏）
- **`F11`**：切换无边框全屏 / 窗口模式
