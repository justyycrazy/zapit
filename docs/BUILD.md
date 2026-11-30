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
- `build.rs` **定向复制** GStreamer DLL 到 `target/<profile>/`：
  - 插件：白名单（代码实际使用的元素 + rtspsrc/hlssink2 运行时隐含
    依赖 + 测试模拟源元件，共 21 个），天然排除残缺的 `gstpython.dll`
    （堆损坏根因，见已知问题 1）；
  - bin 运行时库：以 zapit 直接链接的 gst 核心库 + 白名单插件的
    **PE 导入表依赖闭包**计算子集（35 个），不会漏依赖；
  - 历史全量复制的多余 DLL 会在下次构建时自动清理；
  - **维护**：代码新增 GStreamer 元素时，用 `gst-inspect-1.0 <元素名>`
    反查宿主 DLL 并同步 build.rs 的 `PLUGIN_ALLOWLIST`（缺漏会在运行
    时报"创建元素失败"，回补即可）；
  - `main.rs` 把 `GST_PLUGIN_SYSTEM_PATH` 指向 exe 旁插件目录——
    双击启动无需系统 PATH。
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

1. **无声退出与测试堆损坏——根因已定位并缓解（gstpython.dll）**：
   GStreamer MSVC 安装包自带残缺的 `gstpython.dll`（依赖未安装的
   Python 绑定）。Windows 上 GStreamer 插件注册扫描在进程内执行，
   部分加载该插件会损坏扫描进程的堆：zapit 启动扫描 build.rs 复制的
   插件目录 → 偶发无声退出（无 WER 记录）；测试二进制扫描安装目录 →
   偶发 `STATUS_HEAP_CORRUPTION`。对照实验（作废注册表缓存强制扫描
   ×10）：含该插件损坏 3 次，剔除后 0 次（其余 270 个插件完全相同）。
   缓解：build.rs 改为白名单复制（该插件天然不在名单；测试门控脚本
   与 lifecycle 测试均预置定向插件目录的 `GST_PLUGIN_SYSTEM_PATH`）。
   修复后 zapit 启动循环 20/20 存活、门控 11/11 通过。可选的环境级措施
   （需管理员）：将系统插件目录中的该文件改名 `.disabled`。
   取证设施保留：WER LocalDumps 钩子（注册表
   `HKCU:\...\Windows Error Reporting\LocalDumps\zapit.exe`）+
   panic hook（exe 旁 `zapit-panic.log`）；若再现崩溃，转储用
   Debugging Tools 的 cdb 分析（`cdb -c "g; !analyze -v; q"`）。
2. **门控集成套件不得在单进程内整跑**：多套 gst-rtsp-server /
   生产线程同进程交叉时，整套运行会挂死或 `STATUS_HEAP_CORRUPTION`
   （2026-11-30 实测两形态皆有）；逐用例独立进程运行则全部稳定通过。
   已固化为 `scripts/run_gated_tests.sh`（每用例一次 cargo 调用，
   端口 attach 失败自动换端口重试）。模拟源的随机端口在 pick→close→bind
   之间存在被系统抢占窗口，重试机制同时消除该偶发失败。
3. **联调环境**：共享组播组（如 `239.61.4.176:1025`）上可能同时存在
   现网真实流——本地模拟发送端必须使用独立组播组或单播地址，否则两路
   TS 交织导致解析混乱。
3. **联调环境**：共享组播组（如 `239.61.4.176:1025`）上可能同时存在
   现网真实流——本地模拟发送端必须使用独立组播组或单播地址，否则两路
   TS 交织导致解析混乱。
