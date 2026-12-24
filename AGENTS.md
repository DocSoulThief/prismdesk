# PrismDesk 工程导航

跨会话交接见 [开发状态与测试基线](docs/PROJECT_STATUS.md)，面向用户的操作说明见 [README](README.md)。
前者记录最近一次验证时的环境和样本。判断当前版本时，结合工作区差异、最新部署回执和实际运行状态。

- 动态帧率和编码从 `crates/prism-host/src/refresh.rs`、`encoder.rs` 查起。
- 缩放和输入反馈从 `crates/prism-client/src/renderer.rs`、`response.rs` 查起。
- 双端帧率分采集、解码、提交显示三个阶段。保留采样条件、方向和原始计数，方便复测。
- 交接记录只写测试方法、结果和证据位置。配对口令、签名凭据和包含连接信息的原始主机输出留在本机。
