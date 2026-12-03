# 开发环境与依赖安装（Windows x64）

本文描述从零搭建 zapit 开发/构建环境。机器特定路径（GStreamer 与 mpv-dev
的安装位置）只写在本机的 `.cargo/config.toml`（不入库，模板见第 4 节）；
仓库的代码与脚本不假定安装位置。

## 1. Rust 工具链

- Rust stable（edition 2024；要求 rustc ≥ 1.100，即 workspace 的
  `rust-version`，各 crate 继承）
- 验证：`rustc --version`
- 国内可配 rsproxy 镜像（`~/.cargo/config.toml` 的 `[source]`/`[registries]` 段）

## 2. GStreamer 1.28.x MSVC（运行时 + 开发文件）

1. 下载 GStreamer MSVC x86_64 安装包（`gstreamer-1.0-msvc-x86_64-1.28.x.msi`
   与同版本 `-devel` 包）。安装位置随意：安装包会把安装根写入环境变量
   `GSTREAMER_1_0_ROOT_MSVC_X86_64`，仓库脚本按它定位（默认装在
   `C:\Program Files\gstreamer\1.0\msvc_x86_64`）。
2. 安装时选择 **Complete/Full**（需要 core/base/good/bad/libav 全部插件）：
   - 生产管线：core（appsrc/funnel）、good（rtp*、udp、rtsp*）、bad（tsdemux、
     hlssink2、h264parse、aacparse、mpegtsdemux）
   - 转码路径（MP2→AAC）：libav（avdec_mp2float、avenc_aac）
   - 本地模拟源（集成测试/联调）：openh264enc（bad）
3. 验证：`pkg-config --modversion gstreamer-1.0`（MSVC 包自带 pkg-config.exe）
4. gstreamer-rs 0.25 绑定通过 pkg-config 定位（见第 4 节 env 配置）。zapit 的
   build.rs 以 `PKG_CONFIG_PATH` 中含 `gstreamer-1.0.pc` 的目录（找不到再看
   上述环境变量）确定安装根，把运行时所需 DLL 定向复制到 `target/<profile>/`。

版本对齐：本仓库在 GStreamer **1.28.9** 上开发验证；1.28.x 均可。

> **已知安装问题**：MSVC 安装包自带残缺的 `gstpython.dll`（依赖未安装
> 的 Python 绑定）。进程内插件注册扫描部分加载它会损坏堆（zapit 偶发
> 无声退出、测试偶发堆损坏的根因）。仓库的构建脚本按白名单复制生产插件到
> `gstreamer-plugins/`、测试插件到 `gstreamer-test-plugins/`，应用与测试
> 只加载对应子集，不扫描安装目录。可选的环境级措施（需管理员）：把安装目录下的
> `lib\gstreamer-1.0\gstpython.dll` 改名为 `.disabled`。

## 3. mpv-dev-lgpl（libmpv 开发包）

1. 下载 mpv 官方 **lgpl** 构建的 mpv-dev 包（x86_64），版本与本仓库锁定一致：
   **mpv 0.42.0**（libmpv API 2.x；`libmpv2` crate 7.0.1）。
2. 解压到仓库外目录（下称 `MPV_DEV_DIR`，见第 4 节），例如
   `..\zapit-thirdparty\mpv-dev-lgpl\`：
   - `libmpv-2.dll`（运行时）
   - `include/mpv/*.h`（libmpv 头文件）
   - `libmpv.dll.a`——MinGW 导入库，MSVC 工具链用不上，见下一步
3. **生成 MSVC 导入库**（一次性；需要 Visual Studio / Build Tools 的
   “使用 C++ 的桌面开发”工作负载）：

   ```powershell
   powershell -ExecutionPolicy Bypass -File scripts\gen_mpv_import_lib.ps1 -MpvDevDir <MPV_DEV_DIR>
   ```

   脚本经 vswhere 定位 `dumpbin.exe`/`lib.exe`，从 `libmpv-2.dll` 的导出表
   生成 `<MPV_DEV_DIR>\msvc-lib\{mpv.def, mpv.lib}`；`hls-player` 的 build.rs
   从这里链接。
4. 运行时：开发构建会把 `libmpv-2.dll` 复制到 `target/<profile>/`，`cargo run`
   可直接加载；**对外分发**仍须随 exe 携带（见 BUILD.md 分发说明）。
5. 必须使用 **lgpl** 构建（项目许可证合规要求，见 THIRD-PARTY-LICENSES.md）。

## 4. `.cargo/config.toml`（本机路径，不入库）

仓库 `.cargo/config.toml` 已 gitignore。新建模板（路径按实际安装位置填写）：

```toml
# 本机开发环境变量（含机器特定路径，不入库）
[env]
# mpv-dev-lgpl 解压根目录（内含 libmpv-2.dll 与 msvc-lib\ 导入库）
MPV_DEV_DIR = "D:\\path\\to\\zapit-thirdparty\\mpv-dev-lgpl"
# GStreamer 1.28 MSVC 自带的 pkg-config（gstreamer-rs 构建脚本用）
PKG_CONFIG = "<GStreamer 安装目录>\\bin\\pkg-config.exe"
PKG_CONFIG_PATH = "<GStreamer 安装目录>\\lib\\pkgconfig"
```

GStreamer 装在默认位置时，`<GStreamer 安装目录>` 即
`C:\Program Files\gstreamer\1.0\msvc_x86_64`。

## 5. 运行集成测试的前置条件

- **测试进程要能加载 GStreamer DLL**。Windows 安装包不把 bin 加进 PATH，
  按安装包自动设置的安装根临时前置（Git Bash 写法，其他 shell 自行换算）：

  ```bash
  export PATH="$(cygpath -u "$GSTREAMER_1_0_ROOT_MSVC_X86_64")/bin:$PATH"
  cargo test --workspace
  ```

- **定向插件目录**：`media_core::ensure_gstreamer` 按测试二进制位置拼接
  `target/<profile>/gstreamer-plugins/` 与 `gstreamer-test-plugins/` 到
  `GST_PLUGIN_SYSTEM_PATH`（规避 gstpython.dll；生产应用只加载生产目录）。
  目录由 windows-egui 的 build.rs 生成，所以只跑 `cargo test -p media-core`
  之前也要先 `cargo build --workspace`；目录不存在时退回系统默认搜索路径。
- **GStreamer 集成套件**（`tests/rtsp.rs`、`tests/production.rs`）标了
  `#[ignore]`，逐用例独立进程运行：

  ```bash
  bash scripts/run_gated_tests.sh      # 自行按 GSTREAMER_1_0_ROOT_MSVC_X86_64 补 PATH
  ```

- 模拟源插件：openh264enc、avenc_aac、avenc_mp2（上述 Complete 安装自带）。

## 6. 目标机运行前置条件

开发环境已有这些组件，但不能据此假定目标机也有：

- `vcruntime140.dll`：由 Microsoft Visual C++ 2015–2022 x64 Redistributable 提供；
- `vulkan-1.dll`：由显卡驱动或 Vulkan Loader 提供，`libmpv-2.dll` 静态导入它。

两项不随 staging 附带，官方来源见 THIRD-PARTY-LICENSES.md。打包环境的 PATH
不能用于证明分发完整性；staging 验证使用
`ZAPIT_SOAK_ISOLATE_STAGING=1 bash scripts/soak.sh 90`，默认测试
`target/dist/windows-release/zapit.exe`，
可用 `ZAPIT_ZAPIT_EXE` 覆盖，路径会写入日志。另需执行无 VC++、无 Vulkan 的
干净虚拟机矩阵。

## 7. 可选工具

- Git Bash（仓库脚本 `scripts/*.sh` 的运行环境）
- uv/Python 3（本地静态 HLS fixture 服务等开发辅助）
- VLC（对照组件验证，非构建必需）
- cargo-about 0.9.3（打包时生成完整 Rust 依赖声明）：
  `cargo install cargo-about --locked --version 0.9.3 --features cli`；接受列表与
  Windows target 见仓库 `about.toml`，打包脚本使用 `--frozen --fail` 严格生成。
