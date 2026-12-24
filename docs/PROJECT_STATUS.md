# PrismDesk 开发状态与测试基线

最近更新于 2026-12-14，时间按北京时间记录。当前目标是在阅读代码时保持小字和彩边清晰，在滚动与拖动时降低卡顿和操作反馈延迟。

## 下一次从哪里继续

1. 补测 Windows 被控、Mac 控制时的持续动态画面。上次 7 秒内桌面静止，真彩只收到 1 帧，无法据此判断连续帧率。
2. 在相同分辨率、帧率上限和网络条件下，对比彩色小字、连续滚动、停顿后首次操作三种场景。分别记录编码、位深与色度、首帧、帧间隔 P95、收到和解码的帧数。
3. 按控制端窗口所在屏幕的像素比例复核 Mac 终端小字和鼠标坐标。分开记录 macOS 逻辑分辨率、物理像素、视频尺寸和视口尺寸。

## 技术决策

| 环节 | 已有行为与原因 | 从哪里查 |
| --- | --- | --- |
| 帧率 | 动态模式跟随控制端屏幕，最高 144 FPS。静止时可为零。手动模式保留帧率上限，网络调节只改码率。 | `prism-host/src/refresh.rs`、`prism-client/src/network.rs` |
| 真彩 | 保留 4:4:4 的彩色细节。Windows 可用 NVENC，Mac 通过应用包内的签名 FFmpeg 运行 libx264。硬件优先的 HEVC 走 4:2:0。验收时检查实际码流。 | `prism-host/src/encoder.rs`、`scripts/build-macos.sh` |
| 缩放 | 物理像素 1:1 对应视频像素和本地物理像素。流在采集端缩小后，本地放大无法恢复原有细节。 | `prism-host/src/mac_sck.m`、`prism-client/src/renderer.rs` |
| 操作反馈 | 有序控制流用时间标记匹配后续提交帧，最近 32 个匹配样本计算中位数和 P95。超过 750 毫秒的未匹配样本会被舍弃。实际操作生效和面板亮起的时间仍需单独测量。 | `prism-client/src/response.rs` |

表中的 Rust 包位于 `crates/` 下。Mac 打包沿用应用内 FFmpeg，不安装到系统。Windows GUI 的 Cargo 目标名为 `PrismDesk`。

## 历史双端基线

2026-12-14 的双端发布记录为 `20261214-165048-3bba6cc9`，协议为 `prismdesk-v3`。当时 Windows 通过 44 项、Mac 通过 43 项测试。下表取自同次发布的真彩实测，两个方向各采样 7 秒。

| 被控端 → 控制端 | 实际码流 | 视频尺寸 | 解码成功 / 收到 | 首次解码 |
| --- | --- | --- | --- | --- |
| Mac → Windows | H.264 4:4:4 全范围 BT.709 | 2560×1664 | 351 / 351 | 333 ms |
| Windows → Mac | HEVC 4:4:4 全范围 BT.709 | 2560×1440 | 1 / 1 | 630 ms |

原始证据保存在本机 `dist/prismdesk-deployments/20261214-165048-3bba6cc9/`，Git 忽略该目录。`verification.json` 记录测试与限制，`source-sha256.txt` 对应发布时的源文件，`receipt.json` 和 `mac-receipt.json` 记录落盘版本。开发中的未提交文件也参与了构建，仅凭 Git 提交号无法还原这次发布。

## 本地快速复测

在仓库根目录执行，依赖本地 Cargo 缓存和图形设备。Python 脚本只用标准库，可直接运行，也可使用独立虚拟环境。

```powershell
cargo test --workspace --locked --offline --quiet -- --include-ignored --skip probe_live_host
python scripts/check_stream.py
```

第一条包含 GPU 测试。第二条构建本地 Release 程序，临时启用仅监听回环地址的只读合成画面，运行先前跳过的 `probe_live_host`，要求收到有效载荷非空的关键帧，结束后关闭测试主机。它只检查本机链路，不部署应用。

2026-12-14 晚间 Windows 复测通过 43 项加 1 项。回环首帧为 1920×1080 HEVC。此次未重新部署或重跑 Mac 端全套测试。

后续交接沿用日期、变更、验证范围、证据位置和未解决问题这五项，区分本地测试、双端测量和已部署版本。
