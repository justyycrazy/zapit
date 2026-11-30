# 构建与运行

## 工作区布局

| crate | 职责 |
|-------|------|
| `crates/media-core` | 生产核心：RTP/RTSP 接入 → 格式识别 → 标准化 HLS 管线（H.264 直拷 + AAC-LC 48kHz/立体声/192k，MPEG-TS 分片） |
| `crates/hls-runtime` | 本机 HTTP 服务（127.0.0.1 随机端口 + 会话令牌），对外只暴露 HLS |
| `crates/hls-player` | libmpv（只接收 HLS URL）+ OpenGL Render API → FBO |
| `crates/apps/windows-egui` | Windows 应用：lib（Coordinator 状态机）+ bin（zapit，egui UI） |

## 构建

```bash
cargo build -p windows-egui          # 产物 target/<profile>/zapit.exe
cargo build --release                # 发布构建（thin LTO）
```

- 前置条件见 [ENVIRONMENT.md](ENVIRONMENT.md)。
- `build.rs` 会把 GStreamer bin DLL 与 `lib/gstreamer-1.0` 插件复制到
  `target/<profile>/`（`gstreamer-plugins/`），并在 `main.rs` 里把
  `GST_PLUGIN_SYSTEM_PATH` 指向 exe 旁插件目录——双击启动无需系统 PATH。
- **分发注意**：`libmpv-2.dll` 不由 build.rs 复制，需随 exe 分发（取自
  mpv-dev-lgpl 包）。

## 运行

直接运行 `zapit.exe`，在 UI 选择源类型（RTP / RTSP / dev-HLS）并输入 URL。
RTSP 凭据在输入框填写（密码掩码，不进 URL、不落日志）。

### 环境变量（自动化/联调入口）

| 变量 | 作用 |
|------|------|
| `ZAPIT_RTP=rtp://host:port` | 启动即自动接入 RTP 源 |
| `ZAPIT_RTSP=rtsp://…` | 启动即自动接入 RTSP 源（UI 源下拉同步为 RTSP） |
| `ZAPIT_RTSP_TRANSPORT=tcp\|udp` | 强制 RTSP 传输（缺省 auto） |
| `ZAPIT_RTSP_USER` / `ZAPIT_RTSP_PASS` | RTSP 认证凭据（仅内存，不落盘不落日志） |
| `ZAPIT_AUTOPLAY=http://…` | 开发模式：直接播放已知 HLS URL |
| `ZAPIT_FORCE_SW=1` | 强制 libmpv 软件解码（验证回退路径） |

### 日志

- tracing：stderr，`RUST_LOG` 过滤（缺省 `info,zapit=debug`）；
- libmpv 内部日志：走进程 stderr（`terminal=true`，msg-level 见
  `hls-player/src/lib.rs`）；
- panic 兜底：exe 旁 `zapit-panic.log`（追加写，含 backtrace）。

## 测试

```bash
export PATH="/c/Program Files/gstreamer/1.0/msvc_x86_64/bin:$PATH"
cargo test --workspace
```

- `media-core` 单元 + 集成测试（RTP 组播重放、RTSP 全链/负路径，本地
  gst-rtsp-server 模拟源）；
- `hls-runtime` 单元测试；
- `windows-egui` 生命周期集成测试（`tests/lifecycle.rs`）：连续启停 /
  切换源 / 中断重连 / 重试上限——无头驱动 Coordinator（播放器传 `None`），
  依赖本地 gst-rtsp-server 模拟源，全程约 2 分钟。

## 已知行为

- HLS 会话目录：`%TEMP%\zapit-hls\<uuid>\`（停止/退出时清理；进程被强杀
  时遗留属预期）；
- HLS 播放地址为随机端口 + 会话 UUID，令牌不可预测；
- 敏感 URL 约束：RTSP token/凭据不进源码、日志、UI 展示（展示经
  `sanitize_rtsp_url` 脱敏）与提交记录。

## 已知问题与排查

1. **偶发无声退出**：后台运行的 zapit 极少数情况下无任何日志消失（约
   十次一遇）。诊断钩子：WER LocalDumps（按用户注册表
   `HKCU:\Software\Microsoft\Windows\Windows Error Reporting\LocalDumps\zapit.exe`，
   DumpType=2，DumpFolder 指向仓库外任一目录）——复现即有转储可分析。
   panic hook（exe 旁 `zapit-panic.log`，运行时生成）覆盖 Rust panic
   路径；无声退出为原生层崩溃，两者互补。
2. **门控集成套件不得在单进程内整跑**：多套 gst-rtsp-server /
   生产线程同进程交叉时，整套运行会挂死或 `STATUS_HEAP_CORRUPTION`
   （2026-11-30 实测两形态皆有）；逐用例独立进程运行则全部稳定通过。
   已固化为 `scripts/run_gated_tests.sh`（每用例一次 cargo 调用，
   端口 attach 失败自动换端口重试）。模拟源的随机端口在 pick→close→bind
   之间存在被系统抢占窗口，重试机制同时消除该偶发失败。
3. **联调环境**：共享组播组（如 `239.61.4.176:1025`）上可能同时存在
   现网真实流——本地模拟发送端必须使用独立组播组或单播地址，否则两路
   TS 交织导致解析混乱。
