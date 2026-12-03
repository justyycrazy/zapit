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
| libmpv2 / libmpv2-sys | 7.0.1 / 4.0.1 | LGPL-2.1 | libmpv FFI 绑定（以 crate 清单为准） |
| eframe / egui / egui_glow | 0.37 | MIT OR Apache-2.0 | GUI 框架与 GL 后端 |
| glow | 0.17 | MIT | OpenGL 封装 |
| rfd | 0.15 | MIT | Windows 原生频道文件选择器 |
| serde / serde_json | 1.x | MIT OR Apache-2.0 | 频道列表持久化与 JSON 导入 |
| tiny_http | 0.12 | MIT OR Apache-2.0 | HLS 本机 HTTP 服务 |
| crossbeam-channel | 0.5 | MIT OR Apache-2.0 | 事件通道 |
| socket2 | 0.6 | MIT OR Apache-2.0 | UDP socket 选项与跨平台绑定 |
| thiserror | 2.0 | MIT OR Apache-2.0 | 错误派生 |
| tracing / tracing-subscriber | 0.1 / 0.3 | MIT | 日志 |
| tracing-appender | 0.2 | MIT | 滚动、非阻塞文件日志 |
| uuid | 1.x (v4) | MIT OR Apache-2.0 | 会话令牌 |

## 运行时第三方（非 Rust，动态链接/加载）

| 组件 | 版本基准 | 许可证 | 合规要求 |
|------|---------|--------|---------|
| **GStreamer 运行时与生产插件**（core/base/good/bad） | 1.28.9 MSVC | LGPL-2.0-or-later（安装包声明） | 动态链接；许可原文见 `LGPL-2.0-or-later.txt`；测试专用 ugly/x264 不进入分发包 |
| **GStreamer gst-libav 与随包 FFmpeg**（gstlibav.dll、avcodec-61.dll 等） | GStreamer 1.28.9 配套 FFmpeg 7.1 | LGPL-2.1-or-later（安装包声明） | 动态链接；许可原文见 `LGPL-2.1.txt` |
| **libmpv（mpv-dev-lgpl）** | 0.42.0 | LGPL-2.1+（官方 lgpl 构建；内嵌 FFmpeg LGPL） | 动态链接；随分发附许可证文本与源码获取途径 |
| **FFmpeg（libmpv 内嵌）** | 8.x（Lavf63.21.100） | LGPL-2.1+ | 随 libmpv 分发，不单独修改 |
| **GLib / GIO / GObject** | 随 GStreamer 运行时 | LGPL-2.0-or-later（安装包声明） | 动态链接；许可原文见 `LGPL-2.0-or-later.txt` |
| **proxy-libintl（intl-8.dll）** | 随 GStreamer 运行时 | LGPL-2.0-or-later（安装包声明） | 动态链接；许可原文见 `LGPL-2.0-or-later.txt` |
| **OpenSSL libcrypto（libcrypto-3-x64.dll）** | 3.5.0 | Apache-2.0 | 许可证见 `Apache-2.0.txt`；https://www.openssl.org/ |
| **zlib（z-1.dll）** | 随 GStreamer 运行时 | zlib License | 许可证见 `zlib-LICENSE.txt`；https://zlib.net/ |
| **bzip2（bz2.dll）** | 1.0.8（安装包原文） | bzip2/libbzip2 License | 许可证见 `bzip2-COPYING.txt`；https://sourceware.org/bzip2/ |
| **PCRE2（pcre2-8-0.dll）** | 随 GStreamer 运行时 | BSD-3-Clause WITH PCRE2-exception | 许可证见 `PCRE2-LICENCE.txt`；https://www.pcre.org/ |
| **ORC（orc-0.4-0.dll）** | 随 GStreamer 运行时 | BSD-2-Clause（另含 Mersenne Twister BSD-3-Clause） | 许可证见 `ORC-COPYING.txt`；https://gstreamer.freedesktop.org/projects/orc.html |
| **libffi（ffi-7.dll）** | 随 GStreamer 运行时 | MIT | 许可证见 `libffi-LICENSE.txt`；https://sourceware.org/libffi/ |
| Windows 系统组件（opengl32.dll、D3D11 等） | 系统自带 | 随 Windows 许可 | 不分发 |

## 系统前置条件（不随包分发）

| 组件 | 用途 | 获取途径 |
|------|------|---------|
| Microsoft Visual C++ 2015–2022 Redistributable x64（`vcruntime140.dll`） | `zapit.exe` 与生产 DLL 的 MSVC 运行库 | https://learn.microsoft.com/cpp/windows/latest-supported-vc-redist |
| Vulkan Loader（`vulkan-1.dll`） | `libmpv-2.dll` 的静态导入；即使走 OpenGL 也须能解析 | 显卡驱动或 https://vulkan.lunarg.com/ |

干净目标机必须具备上述两项，或在分发评估后另行随包附带并补充其许可材料。

## 合规要点（本项目采取的措施）

1. **生产分发不使用 GPL 组件**：libmpv 采用官方 `mpv-dev-lgpl`（GPL 组件剔除）；
   GStreamer 的 x264/ugly 与模拟源插件只用于开发测试，由独立测试插件目录加载，
   不进入 `scripts/package_windows.ps1` 生成的分发 staging。其他组件分别使用
   LGPL、Apache-2.0、MIT、BSD 和 zlib 等许可，逐项见上表及随包文本。
2. **动态与静态链接边界**：GStreamer 和 libmpv C 库以动态链接方式使用，可用
   兼容版本替换；`libmpv2`/`libmpv2-sys` Rust 绑定 crate 以 LGPL-2.1 静态链接进
   `zapit.exe`，不能以“未静态链接 LGPL 组件”表述。静态绑定部分的修改与重新
   链接通过完整源码、`Cargo.lock` 和 `scripts/package_windows.ps1` 的重新构建
   流程完成；上述说明不构成对 LGPL 第 6 条合规性的法律保证。
3. **未修改上游**：GStreamer/libmpv/FFmpeg 均按官方原样使用；如未来
   打补丁，需按 LGPL 提供对应源码。
4. **分发清单**：随程序分发需附：MIT 许可证文本（自有代码）+
   LGPL-2.0-or-later 文本（GStreamer/GLib/proxy-libintl）+
   LGPL-2.1 文本（libmpv/FFmpeg）+ 由 cargo-about 0.9.3 按 `about.toml`
   生成的直接与传递 Rust 依赖完整声明（`RUST-THIRD-PARTY-LICENSES.json`，
   本机路径及 registry 目录已规范化；`-SkipBuild` 还会按 `name@version`
   比较声明与 cargo tree 依赖集合，过期声明会被拒绝），并注明各组件的源码获取地址：
   - GStreamer: https://gitlab.freedesktop.org/gstreamer/gstreamer
   - mpv: https://github.com/mpv-player/mpv
   - FFmpeg: https://ffmpeg.org
   - Rust crates: crates.io 对应版本页面
   - 其他运行时组件：见上表链接及仓库 `licenses/` 中的对应全文；GLib 项目为
     https://www.gtk.org/ 与 https://gitlab.gnome.org/GNOME/glib。打包脚本会把
     仓库 `licenses/` 的全部文本复制到 staging 的 `licenses/`。
