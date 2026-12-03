# NAS 复用说明

## 架构边界（不可破坏的约定）

单向业务链的模块边界是 NAS 复用的前提（各模块之间不传递 GStreamer
私有对象、原始帧或 RTP Socket）：

```
┌─ 生产侧（可部署于 NAS 或任意主机）──────────────┐   ┌─ 播放侧（zapit）─┐
│ 源接入(RTP/RTSP) → 识别 → 标准化 HLS ── HTTP 服务 │──→│ 只拿 HLS URL     │
└──────────────────────────────────────────────┘   └──────────────────┘
              唯一边界：HLS over HTTP（URL 字符串）
```

- 生产侧与播放侧之间**只传 HLS URL**，不传 RTP 数据、原始帧或 GStreamer 对象；
- Windows 内置生产核心（media-core）不依赖 NAS 即可独立运行；
- 播放侧（hls-player）只接收字符串 URL，天然可与任何符合规范的 HLS 源协作。

## 复用形态一：zapit 只作播放端（零改动）

NAS 上已有任意 HLS 服务（或用 NAS 上的工具从 RTSP/RTP 转 HLS）时，
zapit 用 dev-HLS 模式直接播放该 URL 即可，无需任何代码改动。

## 复用形态二：生产核心部署到 NAS

`media-core` 是生产核心（连接器/识别/标准化管线），与 Windows UI 无关。
把它跑在 NAS 上的要点：

1. **运行时**：NAS 需安装 GStreamer 1.28+（Linux 发行版包管理器提供）。
   `media-core::ensure_gstreamer` 在未设置 `GST_PLUGIN_SYSTEM_PATH` 时会按
   exe 位置探测构建脚本定向复制的 `gstreamer-plugins/`（exe 旁、其上一级、
   以及 cargo 测试二进制所在的 `target/<profile>/`），探测本身与平台无关；
   发行版安装下这些候选都不存在，沿用
   系统默认搜索路径，无需设置。自行构建 GStreamer 到非系统前缀时默认搜索
   路径在构建期已确定，同样无需设置；确需替换时显式设置
   `GST_PLUGIN_SYSTEM_PATH`（该变量是替换默认搜索路径而非追加）。
2. **构建**：Rust 交叉编译目标按 NAS 平台选择（如
   `aarch64-unknown-linux-gnu`），pkg-config 交叉配置 GStreamer；
   `libmpv`/egui 等播放侧依赖**不在** NAS 侧构建（只编 media-core +
   hls-runtime）。
3. **暴露面**：复用 `hls-runtime`（127.0.0.1 随机端口 → NAS 上需改为
   监听 LAN 地址；`HlsRuntime::new(root)` 已参数化，监听地址参数化是
   阶段后可选项）或直接暴露会话目录给 NAS 已有的 HTTP 服务。
4. **凭据安全**：RTSP token/凭据经环境变量或配置注入 NAS 侧进程，
   遵循同样的"不落盘不落日志"约束；短期 token（如 URL 内嵌 20 分钟
   有效期）的续期属部署侧责任，zapit 侧方案尚未立项。
5. **会话根目录**：`HlsRuntime::new(root)` 启动时一次性清理无主的遗留目录
   （见下方 `.owner`），`root` 须位于本地文件系统。`default_session_root()`
   取系统临时目录下的 `zapit-hls/`（Linux 即 `/tmp/zapit-hls/`）：`/tmp`
   全机共享，而会话目录名就是访问令牌——非容器部署且多用户时把 `TMPDIR`
   指向仅服务用户可访问的目录，或用 `HlsRuntime::new` 自行传入私有目录；
   容器内 `/tmp` 私有，无需处理。

## 复用形态三：LAN 内标准对接（推荐目标）

zapit（播放）与生产核心（NAS）各自独立进程，通过 LAN 内 HLS over HTTP
对接。此形态下两边可独立升级：NAS 侧只保证 HLS 规范输出
（H.264 直拷 + AAC-LC 48kHz/立体声/192k、2s 分片、段首 IDR/SPS/PPS 对齐——
见本仓库管线实现的验收口径）。

## 目录与接口参考（生产侧输出）

- 会话目录：`<root>/<uuid>/`
  - `index.m3u8`（滚动窗口 + MEDIA_SEQUENCE）
  - `seg%05d.ts`（MPEG-TS 分片）
  - `.owner`（归属锁：运行时持有的 std 文件锁，Windows 为 LockFileEx、Unix 为
    flock；hls-runtime 启动时据此在后台清理无主的遗留目录，所有平台一致。
    会话根目录须位于本地文件系统）
- HTTP：`http://<host>:<port>/<uuid>/index.m3u8`（端口随机 + UUID 令牌）
- 生命周期：`open_session` → 生产 → `close_session`（目录随之清理）
