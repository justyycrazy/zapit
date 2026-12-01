# 第三方许可证清单

本项目自有代码以 **MIT** 许可发布（workspace `license = "MIT"`）。
项目边界内使用的第三方组件与许可证如下。

> 说明：Rust 生态多数 crate 采用 `MIT OR Apache-2.0` 双许可。本清单基于
> 各组件官方仓库/文档整理；发布前请在干净环境复核（见
> CLEAN-ENV-CHECKLIST.md 的许可证核对项），并可用 `cargo tree` /
> crates.io 逐项确认。

## 直接依赖（Rust）

| 组件 | 版本 | 许可证 | 用途 |
|------|------|--------|------|
| gstreamer-rs（gstreamer / gstreamer-app / gstreamer-rtsp / gstreamer-rtsp-server） | 0.25 | MIT OR Apache-2.0 | GStreamer 绑定 |
| libmpv2 / libmpv2-sys | 7.0.1 / 4.0.1 | MIT | libmpv FFI 绑定 |
| eframe / egui / egui_glow | 0.37 | MIT OR Apache-2.0 | GUI 框架与 GL 后端 |
| glow | 0.17 | MIT | OpenGL 封装 |
| rfd | 0.15 | MIT | Windows 原生频道文件选择器 |
| serde / serde_json | 1.x | MIT OR Apache-2.0 | 频道列表持久化与 JSON 导入 |
| tiny_http | 0.12 | MIT OR Apache-2.0 | HLS 本机 HTTP 服务 |
| crossbeam-channel | 0.5 | MIT OR Apache-2.0 | 事件通道 |
| thiserror | 2.0 | MIT OR Apache-2.0 | 错误派生 |
| tracing / tracing-subscriber | 0.1 / 0.3 | MIT | 日志 |
| uuid | 1.x (v4) | MIT OR Apache-2.0 | 会话令牌 |

## 运行时第三方（非 Rust，动态链接/加载）

| 组件 | 版本基准 | 许可证 | 合规要求 |
|------|---------|--------|---------|
| **GStreamer 运行时与插件**（core/base/good/bad/libav） | 1.28.9 MSVC | LGPL-2.1+（libav 内嵌 FFmpeg 亦为 LGPL 构建/GPL 插件未启用） | 动态链接；随分发附许可证文本与源码获取途径 |
| **libmpv（mpv-dev-lgpl）** | 0.42.0 | LGPL-2.1+（官方 lgpl 构建；内嵌 FFmpeg LGPL） | 动态链接；随分发附许可证文本与源码获取途径 |
| **FFmpeg（libmpv 内嵌）** | 8.x（Lavf63.21.100） | LGPL-2.1+ | 随 libmpv 分发，不单独修改 |
| Windows 系统组件（opengl32.dll、D3D11 等） | 系统自带 | 随 Windows 许可 | 不再分发 |

## 合规要点（本项目采取的措施）

1. **只用 lgpl 构建**：libmpv 采用官方 `mpv-dev-lgpl`（GPL 组件剔除），
   满足"自有代码 MIT、避免引入 GPL 传染"的项目约束。
2. **动态链接**：GStreamer 与 libmpv 均为运行时动态加载，未静态链接
   LGPL 组件。
3. **未修改上游**：GStreamer/libmpv/FFmpeg 均按官方原样使用；如未来
   打补丁，需按 LGPL 提供对应源码。
4. **分发清单**：随程序分发需附：MIT 许可证文本（自有代码）+
   LGPL-2.1 文本（GStreamer/libmpv/FFmpeg）+ 上述 Rust crate 的许可
   声明（MIT 与 Apache-2.0 文本），并注明各组件的源码获取地址：
   - GStreamer: https://gitlab.freedesktop.org/gstreamer/gstreamer
   - mpv: https://github.com/mpv-player/mpv
   - FFmpeg: https://ffmpeg.org
   - Rust crates: crates.io 对应版本页面
