# zapit

Windows 原生 IPTV / RTSP 播放器（Rust）。RTP/RTSP 源在本机经 GStreamer 标准化为
HLS（H.264 直拷 + AAC-LC 48kHz/立体声，MPEG-TS 分片），本机 HTTP 服务只暴露
HLS，libmpv 只接收 HLS URL，经 OpenGL Render API 合成到 egui（eframe）界面。

## 环境要求

| 依赖 | 版本 | 用途 |
|------|------|------|
| Rust | ≥ 1.100（MSRV，即各 crate 的 `rust-version`） | 构建 |
| GStreamer | 1.28.x MSVC（运行时 + 开发文件） | 源接入与 HLS 生产 |
| mpv-dev-lgpl | mpv 0.42.0（libmpv API 2.x，lgpl 构建） | 播放 |

安装步骤、`.cargo/config.toml` 模板与已知安装问题见
[docs/ENVIRONMENT.md](docs/ENVIRONMENT.md)。仓库不假定任何依赖的安装位置：
机器特定路径只写在本机的 `.cargo/config.toml`（不入库）。

## 构建与测试

```bash
cargo build --workspace      # 产物 target/debug/zapit.exe
cargo test --workspace       # 单元测试 + 默认运行的集成测试（需 GStreamer bin 在 PATH）
bash scripts/run_gated_tests.sh   # 逐用例独立进程运行标了 #[ignore] 的 GStreamer 集成测试
```

构建产物、运行方式、测试说明与已知问题见 [docs/BUILD.md](docs/BUILD.md)。

## 文档

| 文档 | 内容 |
|------|------|
| [docs/ENVIRONMENT.md](docs/ENVIRONMENT.md) | 开发环境与依赖安装 |
| [docs/BUILD.md](docs/BUILD.md) | 构建、运行、测试、已知行为与已知问题 |
| [docs/NAS.md](docs/NAS.md) | 在 NAS（Linux）上复用生产核心 |
| [docs/PLAN.md](docs/PLAN.md) | 需求、验收状态与测试资产 |
| [docs/CLEAN-ENV-CHECKLIST.md](docs/CLEAN-ENV-CHECKLIST.md) | 干净环境分发验证清单 |
| [docs/THIRD-PARTY-LICENSES.md](docs/THIRD-PARTY-LICENSES.md) | 第三方组件许可证与合规要求 |

## 许可证

自有代码以 MIT 许可发布；第三方组件（GStreamer、libmpv 等）的许可证与
分发合规要求见 [THIRD-PARTY-LICENSES.md](docs/THIRD-PARTY-LICENSES.md)。
