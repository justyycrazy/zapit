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
cargo build -p windows-egui          # 开发构建，产物 target/<profile>/zapit.exe
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/package_windows.ps1
# 默认用动态 remap 构建、cargo-about 生成 Rust 声明，在临时目录扫描后原子替换；
# -SkipBuild 会校验声明与 cargo tree 一致；超过 24 小时的受管临时目录会清理；
# 正式分发目录：target/dist/windows-release（不是整个 target/release）
```

- 前置条件见 [ENVIRONMENT.md](ENVIRONMENT.md)。
- `build.rs` **定向复制** GStreamer DLL 到 `target/<profile>/`（仅 Windows
  目标；交叉编译到其他平台时不做任何事）：
  - 安装根不写死：依次取 `PKG_CONFIG_PATH` 中含 `gstreamer-1.0.pc` 的目录
    的上两级、安装包自动设置的 `GSTREAMER_1_0_ROOT_MSVC_X86_64`；都找不到
    则告警并跳过复制（此时运行需自行把 GStreamer bin 加进 PATH）；
  - 插件分目录：16 个生产插件复制到 `gstreamer-plugins/`，5 个模拟源/回归
    插件复制到 `gstreamer-test-plugins/`；均排除残缺的 `gstpython.dll`；
  - bin 运行时库：分别计算生产、生产+测试的 **PE 导入表依赖闭包**。
    target 保留开发测试全集，`zapit-runtime-manifest.txt` 只记录生产子集；
    打包脚本据此生成 staging，不把 x264 或其测试专用依赖带入正式包；
  - 历史全量复制的多余 DLL 会在下次构建时自动清理；
  - **维护**：代码新增 GStreamer 元素时，用 `gst-inspect-1.0 <元素名>`
    反查宿主 DLL，并按用途同步 `RUNTIME_PLUGIN_ALLOWLIST` 或
    `TEST_PLUGIN_ALLOWLIST`（缺漏会在运行时报"创建元素失败"）；
  - `main.rs` 把 `GST_PLUGIN_SYSTEM_PATH` 指向 exe 旁插件目录——
    双击启动无需系统 PATH。
- **分发注意**：`libmpv-2.dll` 在开发构建时由 hls-player 的 build.rs 从
  `MPV_DEV_DIR` 复制到 `target/<profile>/`，**对外分发**仍须随 exe 携带
  （取自 mpv-dev-lgpl 包）；MSVC 导入库 `mpv.lib` 用
  `scripts/gen_mpv_import_lib.ps1` 生成（见 ENVIRONMENT.md）。
- **目标机前置条件（不随包）**：Microsoft Visual C++ 2015–2022 x64
  Redistributable（提供 `vcruntime140.dll`）与 Vulkan Loader（`vulkan-1.dll`，
  通常随显卡驱动安装）。即使使用 OpenGL，`libmpv-2.dll` 也静态导入后者；
  链接见 THIRD-PARTY-LICENSES.md，干净机必须按清单实测。

## 运行

直接运行 `zapit.exe`，默认进入 IPTV 频道界面：

- 侧栏右上角“导入”选择 JSON 频道列表；左侧栏按“频道组 → 频道”组织。
- 左键点击频道即播放，第一次使用第一个源；右键频道可查看并切换源，选择会记住。
- 底部左侧的尖括号按钮隐藏/恢复频道侧栏：展开时朝左，隐藏时朝右；频道组可单独展开或折叠。
- 快速连续选台时只有最后一次选择生效；旧会话完全停止后才启动新频道。
- 底部“停止”只停止当前会话，不删除频道或清除选源记录。
- 侧栏底部的通栏“手动播放”按钮保留 RTP / RTSP / HLS（调试）地址输入、RTSP Transport 与独立凭据；底部状态栏可强制软件解码，状态点与状态文字位于其右侧并以竖线分隔。

频道列表、每频道选源、侧栏显隐与分组展开状态保存在当前用户的
`%APPDATA%\Zapit\data\app.ron`，重启后恢复，但不会自动恢复播放。
**URL 与可选凭据也会保存在该本地文件中**，请按敏感信息保护它；这些信息不会
显示在频道界面或写入应用日志。没有系统凭据库或云端同步。

### 频道列表 JSON 格式

首版格式 `version: 1`，结构为“频道组 → 频道 → 源”：

```json
{
  "version": 1,
  "groups": [
    {
      "name": "央视频道",
      "channels": [
        {
          "name": "CCTV-1 综合",
          "sources": [
            {
              "name": "首选源",
              "url": "rtp://239.255.0.1:1025"
            },
            {
              "name": "备用源",
              "url": "rtsp://192.0.2.10:554/live",
              "transport": "tcp"
            }
          ]
        }
      ]
    }
  ]
}
```

字段规则：

| 字段 | 规则 |
|------|------|
| `version` | 必填，当前仅支持 `1`；未知字段会被拒绝 |
| `groups[].name` | 必填，组名不能重复 |
| `channels[].name` | 必填，同组内不能重复 |
| `sources[]` | 每个频道至少一个源；缺省源名自动显示“源 N”，同频道源名不能重复 |
| `sources[].url` | 必填，仅支持 `rtp://` 或 `rtsp://`；不在频道界面展示 |
| `sources[].transport` | 仅 RTSP 可用：`auto`（默认）、`tcp`、`udp` |
| `sources[].username` / `password` | 可选 RTSP 独立凭据；填写密码时必须有非空用户名 |

整个文件通过解析和语义校验后才显示导入确认；错误会定位到具体
`groups[i].channels[j].sources[k]`，不回显敏感 URL。导入采用**整体替换**而非
合并：确认后替换当前列表并停止播放，校验或取消不会影响原频道列表。

### 开发模式（环境变量自动化/联调入口）

| 变量 | 作用 |
|------|------|
| `ZAPIT_RTP=rtp://host:port` | 启动即自动接入 RTP 源 |
| `ZAPIT_RTSP=rtsp://…` | 启动即自动接入 RTSP 源（手动播放表单同步为 RTSP） |
| `ZAPIT_RTSP_TRANSPORT=tcp\|udp` | 强制 RTSP 传输（缺省 auto） |
| `ZAPIT_RTSP_USER` / `ZAPIT_RTSP_PASS` | RTSP 认证凭据（仅内存，不落盘不落日志） |
| `ZAPIT_AUTOPLAY=http://…` | 直接播放已知 HLS URL，仅 debug 构建或诊断模式可用 |
| `ZAPIT_FORCE_SW=1` | 强制 libmpv 软件解码（验证回退路径） |
| `ZAPIT_DIAGNOSTICS=1` | 显式开启详细技术诊断；敏感信息仍统一脱敏 |
| `ZAPIT_GST_DEBUG=级别列表` | 诊断模式下设置 GStreamer 详细级别，经脱敏回调输出 |

### 日志

- tracing 同时写 **stdout** 与 `%LOCALAPPDATA%\Zapit\logs\zapit.log.<日期>`
  （每日滚动、非阻塞写入）。默认只保留应用级安全事件，不显示模块 target，也
  不继承 `RUST_LOG`；release 无控制台时同样保留文件；
- `ZAPIT_DIAGNOSTICS=1` 才开启模块、媒体管线等详细技术日志，并允许经 `RUST_LOG`
  调整级别；最终 stdout/文件 Writer 还会整行脱敏，第三方 tracing 事件也不能
  绕过。两种模式都在启动时把 `GST_DEBUG` 设为 `0`，避免初始化早期直写；
  诊断模式可用 `ZAPIT_GST_DEBUG` 在脱敏回调安装后设置原生详细级别；
- libmpv 使用 `terminal=false`，不直写 stdout/stderr。默认不订阅技术日志；诊断
  模式经 `mpv_request_log_messages` 接收事件，再由共享脱敏器写入 tracing。
  `[vo/libmpv] mpv_render_context_render() not being called or stuck.` 是 mpv VO
  的 200 ms 看门狗：嵌入方超过 200 ms 没调用 `mpv_render_context_render()` 取帧，
  就丢弃该帧并打印，不是错误。起播瞬间及窗口最小化期间的少量同类消息属预期；
- panic 兜底写入 `%LOCALAPPDATA%\Zapit\logs\zapit-panic.log`（追加写，该目录建
  不出来时回落到 exe 旁）。默认只记通用崩溃说明；诊断模式才包含脱敏后的 panic
  信息与 backtrace。任何模式都不输出完整凭据、token、HTTP/HLS URL 或私人路径。

## 测试

```bash
export PATH="$(cygpath -u "$GSTREAMER_1_0_ROOT_MSVC_X86_64")/bin:$PATH"   # Git Bash，见 ENVIRONMENT.md
cargo test --workspace          # 单元测试 + 默认运行的集成测试
bash scripts/run_gated_tests.sh      # GStreamer 集成套件（逐用例独立进程）
```

- `media-core`、`hls-runtime`、`windows-egui` 的单元测试默认运行；
- `media-core` 的 GStreamer 集成测试（`tests/rtsp.rs` 18 个、
  `tests/production.rs` 1 个）及 pipeline 销毁回归一律标 `#[ignore]`——默认
  `cargo test` 只编译不运行。经 `scripts/run_gated_tests.sh` 逐用例独立进程
  运行（原因见已知问题 2），日志在 `target/gated-logs/`；
- 测试同时加载 `gstreamer-plugins/` 与 `gstreamer-test-plugins/`：
  `media_core::ensure_gstreamer` 按测试二进制位置拼接 `GST_PLUGIN_SYSTEM_PATH`。
  目录不存在时退回系统默认搜索路径（门控脚本会先检查并提示先构建），
  lifecycle 测试直接失败并提示先构建；
- `windows-egui` 生命周期集成测试（`tests/lifecycle.rs`）共 5 个：连续启停 /
  换台 / 断流后恢复 / 永久离线 3 次重连耗尽 / 连续闪断耗尽。测试先确认 HLS
  产出，再观察真实 Reconnecting 与新 Running 代数，并检查会话目录清理；
  无头驱动 Coordinator（播放器传 `None`），串行运行约 3 分钟。

### 长跑与真实源脚本

两个脚本仅适用于 **Windows + Git Bash + PowerShell**，不驱动 Linux GUI：
- `bash scripts/soak.sh [秒数] [rtp://地址]`：模拟源长跑或真实 RTP 观察，采集内存、
  句柄、线程、分片新鲜度和退出收敛。默认资源门禁为样本≥10、句柄/线程增幅
  ≤25%、内存增幅≤50%；可用 `ZAPIT_SOAK_SAMPLE_EVERY`、`ZAPIT_SOAK_MIN_SAMPLES`
  及 `ZAPIT_SOAK_MAX_{HANDLE,THREAD,PRIV}_GROWTH_PCT` 调整。正式 staging 验证
  使用 `ZAPIT_SOAK_ISOLATE_STAGING=1 bash scripts/soak.sh 90`，默认被测对象为
  `target/dist/windows-release/zapit.exe`；可用 `ZAPIT_ZAPIT_EXE` 显式覆盖。
  仅 zapit 子进程使用系统 PATH 并清除 `GST*`，模拟源仍保留开发环境，实际 exe
  路径写入 `watcher.log` 与 `summary.txt`；验收须同时记录正向 PASS 与故意移走
  一个核心 DLL 后的预期失败，恢复后再复核完整性；
- `bash scripts/sample_real_source.sh <RTSP_URL> [秒数]`：受控真实 RTSP 采样，
  经 Windows PID 管理进程并保留每次重启日志。URL 中凭据/token 仅经环境传给
  被测进程，调用者仍需保护命令历史和采样目录。

## 已知行为

- 窗口尺寸下限 720×480：首次启动（无存盘几何）即以此尺寸打开；拖拽与
  程序化调整都受 winit 最小尺寸约束；此外打开时与尺寸变化时各检查一次，
  客户区不足即抬到下限（见已知问题 5）；
- 本机 HLS HTTP 服务随应用启动创建、退出时停止（127.0.0.1 随机端口；没有
  会话时任何请求都是 404）；
- HLS 会话目录：`%TEMP%\zapit-hls\<uuid>\`（停止/退出时清理），内含 `.owner`
  归属锁（std 文件锁，所有平台一致）。应用启动时及运行中每分钟清理无主目录——
  仅处理 32 位十六进制 UUID 会话目录，且锁未被任何进程持有、目录超过 60 秒
  未改动；上次被强杀/崩溃或暂时删除失败的目录由此回收。宽限期内仍保留；
- RTP 端口复用（SO_REUSEADDR）：组播地址默认开启，同机多个实例可同看一组
  （各自绑同一端口、各收各的数据）；单播地址默认关闭，同端口已有接收者时
  第二个实例立即报“UDP 绑定失败”（单播只会投递给其中一个接收者，复用会
  让另一边悄悄无数据）；
- RTP/RTSP 播放中连续 12 秒无媒体数据会判定断流；曾建立的会话最多自动
  重连 3 次（2 秒退避），连续稳定产出 30 秒后才重置重连计数，耗尽进入 Error；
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
   缓解：build.rs 改为白名单复制（该插件天然不在名单；`media_core::ensure_gstreamer`
   在 GStreamer 初始化前把 `GST_PLUGIN_SYSTEM_PATH` 指向定向插件目录，见“测试”
   一节）。
   修复后 zapit 启动循环 20/20 存活、门控 11/11 通过。可选的环境级措施
   （需管理员）：将系统插件目录中的该文件改名 `.disabled`。
   若需再做崩溃取证：Rust panic 看“日志”一节的 panic 日志；原生层崩溃
   （如原生库调用 `abort()`——2026-12-02 出现过一次，事件日志只有一行记录，
   没有转储就查不到调用方）panic hook 抓不到，只能靠 WER LocalDumps 的
   转储，用时临时开启（需管理员，用完删除）：

   ```powershell
   New-Item -ItemType Directory -Force "$env:LOCALAPPDATA\Zapit\dumps" | Out-Null
   $k = "HKLM\SOFTWARE\Microsoft\Windows\Windows Error Reporting\LocalDumps\zapit.exe"
   reg add $k /v DumpFolder /t REG_EXPAND_SZ /d "%LOCALAPPDATA%\Zapit\dumps" /f
   reg add $k /v DumpType /t REG_DWORD /d 2 /f      # 2 = 完整转储
   # 取证结束：
   reg delete $k /f
   ```

   转储用 Debugging Tools 的 cdb 分析（`cdb -c "g; !analyze -v; q"`）。
2. **门控集成套件不得在单进程内整跑**：多套 gst-rtsp-server /
   生产线程同进程交叉时，整套运行会挂死或 `STATUS_HEAP_CORRUPTION`
   （2026-11-30 实测两形态皆有）；逐用例独立进程运行则全部稳定通过。
   已固化为 `scripts/run_gated_tests.sh`（每用例一次 cargo 调用，
   端口 attach 失败自动换端口重试）。模拟源随机端口历史上的偶发
   `spawn_rtsp_server: attach 重试超时`（高密度测试下可达 30%）根因是
   **用 UDP socket 探测端口、而 gst-rtsp-server 监听的是 TCP**：UDP 空闲
   不代表同号 TCP 空闲，且 Windows 分配器短时间内倾向复用同号，重试次次
   撞同一被占端口。已修正为 RTSP 用 TCP 探测（`pick_free_tcp_port`）、
   RTP 源保留 UDP 探测；修正后连跑 15/15 零 attach 失败。
3. **联调环境**：共享组播组上可能同时存在现网真实流——本地模拟发送端
   必须使用不与现网重合的组播组（源码与文档里的样例地址用
   `239.255.0.1:1025`、单播 `192.0.2.10` 这类保留地址）或直接用单播地址，
   否则两路 TS 交织导致解析混乱。
4. **播放期间周期性 `GLib-GObject-CRITICAL`——根因已定位并修复
   （gstgio.dll 未入白名单）**：hlssink2 内部 sink 由运行时按名创建
   `giostreamsink`（宿主 `gstgio.dll`，创建结果不检查返回值）；白名单
   缺失该插件时创建得到 NULL，每个分片开始时 splitmuxsink 发射
   `format-location`，hlssink2 的处理器对 NULL 调
   `g_object_set(sink->giostreamsink, "stream", …)` → 每分片一次
   CRITICAL（非致命）。两层上游回退兜住了功能：splitmuxsink 改用默认
   multifilesink + location 模板写出，播放不受影响——但此前全部分片
   实际走的是这条回退路径而非 hlssink2 设计的 giostreamsink 路径。
   取证：cdb 在 `g_logv` 上挂 CRITICAL 条件断点抓调用栈（三次同栈，
   object=NULL），gst-inspect 定向插件路径确认元素缺失，A/B 单变量
   （同一探针同一源，仅切换插件目录）复现/消除。修复：白名单加入
   `gstgio.dll`（其 gio/gmodule 运行时依赖由 DLL 闭包自动带出）。
5. **最小化状态退出后，下次启动窗口退化且永远停在“正在等…”——根因已定位
   并修复（窗口尺寸下限检查）**：egui-winit 0.37 保存窗口几何时，最小化的
   窗口读到的是退化尺寸（实测 `0×0` 或 `64×64`，位置为原点或 −32000）且
   `is_maximized()` 为 false，该几何被原样写入 app.ron；eframe 还原它时不受
   `min_inner_size` 约束。窗口小于侧栏（252）+ 状态栏（38）的布局下限后视频
   矩形为空，而 egui_glow 只执行 `rect.is_positive()` 的绘制回调，mpv 渲染
   上下文（在回调里懒创建）建不出来，协调器“等渲染上下文再 loadfile”无限
   重试。修复：`WindowSizeGuard` 在打开时与尺寸变化时检查客户区，小于
   720×480 即发 `InnerSize(720×480)`（最小化期间上报的退化尺寸不算数；尺寸
   未变不重复下发）。修复后实测：存盘 `64×64` 启动 0.35 s 内抬到 720×480 并
   正常起播；程序化 `SetWindowPos(400×300)` / `(1000×100)` 均被抬回下限。
   按设计接受的残留：最小化状态退出仍会存下退化几何，下次启动以 720×480
   非最大化打开，需手动最大化。
