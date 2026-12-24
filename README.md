# PrismDesk — 原画级（4:4:4）公网远程控制软件

**PrismDesk** 是一款纯 Rust 编写的高性能、低延迟、原画级远程控制软件，专为代码开发、设计审图、高刷办公与异地远控场景打造。

## 核心特性

- **真正原画画质（YUV 4:4:4 + 100% 无损模式）**
  - **HEVC 4:4:4 / H.264 4:4:4** 适合阅读代码和彩色细线。可用模式取决于主机编码能力。HEVC 硬件优先模式采用 4:2:0，适合连续动态画面。连接后可在工具栏查看实际选用的编码和本地解码输出。
  - **Lossless RGB Tile（100% 像素无损）**：纯 Rust 实现的脏矩形分块 + Zstd 无损模式，静止画面 0 带宽，代码/UI 100% 比特无损，且不依赖任何外部编解码器。
  - **GPU 显示** 支持 YUV、RGBA 和 BGRA 解码输出。物理像素 1:1 时使用最近邻采样，缩小时多点采样以保留细线，放大时收窄笔画边缘的过渡区。解码后的像素格式与传输时的色度采样可以不同。
- **公网异地穿透与端到端加密（QUIC TLS 1.3）**
  - 自带轻量单文件公网服务器 **`prism-server`**，提供 9 位设备 ID 注册、STUN 公网地址探测、双端并发 UDP NAT 打洞（P2P 直连）。
  - 处于双向对称 NAT 无法直连时，自动无缝切换至 **`prism-server` 加密中继**；中继全程包裹在端到端 QUIC TLS 1.3 密文中，服务器无法窥探屏幕画面或按键。
- **跨平台主控端 + 原生 Windows 被控端**
  - **Windows 被控端 (`prism-host`)**：DXGI Desktop Duplication 显存桌面采集 + Windows `SendInput` 硬件扫描码键盘/绝对与相对鼠标注入（带断线自动释放按键防卡键机制）。
  - **跨平台主控端 (`prism-client`)**：支持 Windows / macOS / Linux，`winit` 物理键码自动映射 Windows Set-1 扫描码，自带实时延迟/帧率/码率/传输模式 HUD（`F9` 显示/隐藏，`F10` 相对鼠标，`F11` 全屏）。

## 动态帧率

连接后可在顶部工具栏选择「动态帧率」或手动设置 30、60、90、120、144 FPS 上限。新连接和没有保存帧率偏好的旧 60 FPS 连接默认启用动态模式。旧连接的其他手动档位会保留。

- 动态上限跟随控制端窗口所在的屏幕，最高 144 FPS，读不到刷新率时默认 60 FPS。只调整视频流，不改变两端显示器硬件刷新率。
- 桌面静止时减少重复画面，画面变化时立即按当前上限采集。实际帧率受被控端画面更新、编解码性能和网络影响。静止时显示 0 FPS 属正常现象。
- 新版双端会根据丢包、延迟变化和发送积压调整码率与帧率，网络稳定后逐步恢复。手动模式只调整码率。旧主机可跟随控制端屏幕设置上限，不支持网络调帧。
- 打开「画质」菜单可比较主机输出、客户端解码、提交显示三个帧率。提交显示只统计新画面，不含界面重绘，也不代表面板实测刷新率。

## 真彩和响应时间

- 阅读代码、彩色小字或图表时，在「画质」选择 4:4:4。Windows 支持的 NVENC 路径输出全范围 BT.709。Mac 配有支持 libx264 的 FFmpeg 时可发送 H.264 4:4:4。连接请求指定的真彩编码不可用时，主机会优先选择另一种可用的 4:4:4 编码。菜单会显示实际选中的编码，并记住用户手动选择的档位。
- 连续动态画面可选「HEVC 4:2:0（硬件优先）」，Mac 走 VideoToolbox。Windows 桌面长时间静止时，GPU 采集启动 240 毫秒后仍无首帧就并行准备备用采集。发出首帧前确定采集路径，避免交替发送两套编码器的参考帧。
- 「连接至首帧提交」从开始建连计到客户端首次提交画面。网络 RTT 单独测量。「操作至后续帧估计」在按键、点击、滚动之后按序发送时间标记，匹配主机时间戳更晚的第一张已提交画面。最近 32 个匹配样本用于统计中位数和 P95，超过 750 毫秒未匹配的样本不计入。该估计无法确认画面内容是操作触发的，也不包含面板显示延迟。

## 显示与缩放

连接后打开工具栏的「显示」菜单。本地缩放不会修改远端系统设置。

- **完整显示** 保留全部画面。两端屏幕比例不同时会留黑边，点击黑边不会传到远端。
- **铺满窗口** 等比例放大并裁切边缘。将鼠标移到画面边缘可连续平移。
- **物理像素 1:1** 让一个视频像素对应一个本地物理像素。按 `F8` 可在此模式和完整显示之间切换。Mac 可使用触控板捏合，以指针所在位置为中心缩放。

新版 Windows 主机可以提供驱动验证过的分辨率。选择「按本机屏幕比例匹配」会临时更改远端桌面，正常断开时主机会尝试恢复原设置。自动匹配默认关闭。旧版主机只能手动请求切换，无法回报切换结果。Mac 被控端使用本地缩放。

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
- 可通过 `PRISMDESK_FFMPEG=/path/to/ffmpeg ./scripts/build-macos.sh` 将已签名、独立可运行的 FFmpeg 放进应用。编解码优先使用应用内副本，打包脚本不会在系统安装 FFmpeg。没有 FFmpeg 时可使用原生 HEVC 和无损 RGB。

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

## 使用限制与开源协议

本项目基于 **MIT License + 禁止 Claude 蒸馏附加条款** 发布，详见 [LICENSE](LICENSE)。

> **禁止 Claude 蒸馏声明（No Claude Distillation）**：  
> 严禁将本仓库的任何源代码、文档、提交记录、Issue 或衍生数据用于 Anthropic Claude 模型（及任何 Claude 衍生模型/服务）的训练、微调、对齐或知识蒸馏。
