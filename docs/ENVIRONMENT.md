# 开发环境与依赖安装（Windows x64）

本文描述从零搭建 zapit 开发/构建环境。机器特定路径放 `.cargo/config.toml`
（不入库），模板见下文第 4 节。

## 1. Rust 工具链

- Rust stable（edition 2024，要求 rustc ≥ 1.85）
- 验证：`rustc --version`
- 国内可配 rsproxy 镜像（`~/.cargo/config.toml` 的 `[source]`/`[registries]` 段）

## 2. GStreamer 1.28.x MSVC（运行时 + 开发文件）

1. 下载 GStreamer MSVC x86_64 安装包（`gstreamer-1.0-msvc-x86_64-1.28.x.msi`
   与同版本 `-devel` 包），默认安装到 `C:\Program Files\gstreamer\1.0\msvc_x86_64`。
2. 安装时选择 **Complete/Full**（需要 core/base/good/bad/libav 全部插件）：
   - 生产管线：core（appsrc/funnel）、good（rtp*、udp、rtsp*）、bad（tsdemux、
     hlssink2、h264parse、aacparse、mpegtsdemux）
   - 转码路径（MP2→AAC）：libav（avdec_mp2float、avenc_aac）
   - 本地模拟源（集成测试/联调）：openh264enc（bad）
3. 验证：`pkg-config --modversion gstreamer-1.0`（MSVC 包自带 pkg-config.exe）
4. gstreamer-rs 0.25 绑定通过 pkg-config 定位（见第 4 节 env 配置）。

版本对齐：本仓库在 GStreamer **1.28.9** 上开发验证；1.28.x 均可。

> **已知安装问题**：MSVC 安装包自带残缺的 `gstpython.dll`（依赖未安装
> 的 Python 绑定）。进程内插件注册扫描部分加载它会损坏堆（zapit 偶发
> 无声退出、测试偶发堆损坏的根因）。产品构建已由 build.rs 自动排除；
> 建议有管理员权限时把系统插件目录
> `C:\Program Files\gstreamer\1.0\msvc_x86_64\lib\gstreamer-1.0\gstpython.dll`
> 改名为 `.disabled`（门控测试脚本也会自动构造剔除副本）。

## 3. mpv-dev-lgpl（libmpv 开发包）

1. 下载 mpv 官方 **lgpl** 构建的 mpv-dev 包（x86_64），版本与本机锁定一致：
   **mpv 0.42.0**（libmpv API 2.x；`libmpv2` crate 7.0.1）。
2. 解压到仓库外固定目录，例如 `..\zapit-thirdparty\mpv-dev-lgpl\`：
   - `libmpv-2.dll`（运行时）
   - `include/mpv/*.h`、msvc 导入库（`mpv.lib`/`libmpv-2.lib`）
3. 构建时 `libmpv2-sys` 经 `MPV_DEV_DIR` 定位（见下节）；运行时 `libmpv-2.dll`
   需在 exe 同目录或 PATH（build.rs 不复制该 DLL，见 BUILD.md 分发说明）。
4. 必须使用 **lgpl** 构建（项目许可证合规要求，见 THIRD-PARTY-LICENSES.md）。

## 4. `.cargo/config.toml`（本机路径，不入库）

仓库 `.cargo/config.toml` 已 gitignore。新建模板：

```toml
# 本机开发环境变量（含机器特定路径，不入库）
[env]
# mpv-dev-lgpl 解压根目录（内含 libmpv-2.dll 与导入库）
MPV_DEV_DIR = "C:\\<你的路径>\\zapit-thirdparty\\mpv-dev-lgpl"
# GStreamer 1.28 MSVC 自带的 pkg-config（gstreamer-rs 构建脚本用）
PKG_CONFIG = "C:\\Program Files\\gstreamer\\1.0\\msvc_x86_64\\bin\\pkg-config.exe"
PKG_CONFIG_PATH = "C:\\Program Files\\gstreamer\\1.0\\msvc_x86_64\\lib\\pkgconfig"
```

## 5. 运行集成测试的前置条件

- **PATH 前置 GStreamer bin**（测试进程需加载 GStreamer DLL）：

  ```bash
  export PATH="/c/Program Files/gstreamer/1.0/msvc_x86_64/bin:$PATH"
  cargo test --workspace
  ```

- 模拟源插件：openh264enc、avenc_aac、avenc_mp2（上述 Complete 安装自带）。

## 6. 可选工具

- Git Bash（仓库脚本 `scripts/*.sh` 的运行环境）
- uv/Python 3（本地静态 HLS fixture 服务等开发辅助）
- VLC（对照组件验证，非构建必需）
