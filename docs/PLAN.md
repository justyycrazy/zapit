# 实施计划归档

> 本文是 zapit 实施计划的**归档**：按当前实现整理的阶段划分与提交对照、
> 架构落地情况、计划外扩展、偏差记录、验收对照与遗留事项。
> 构建/运行见 [BUILD.md](BUILD.md)，依赖安装见
> [ENVIRONMENT.md](ENVIRONMENT.md)，后续复用见 [NAS.md](NAS.md)。

## 一、项目目标与核心原则（未变）

构建可移植媒体生产核心：RTP 组播 / RTSP 单播输入 → 自动识别 → 统一规格
HLS → 本机 HTTP → libmpv 消费 → OpenGL/egui 合成。Windows 应用内置生产
核心、可脱离 NAS 独立运行；NAS 与后续客户端复用同一生产核心。

不可违反约束（全部遵守）：

- 所有客户端只消费 HLS；生产侧与播放侧只传 HLS URL；
- 不用独立 FFmpeg 进程、WebView/Tauri/Electron、CPU RGBA 主路线；
- 不采用每客户端一个转码进程的架构；
- 自有代码 MIT，参考架构不复制代码，媒体组件用可审计的 LGPL 构建；
- 敏感 RTSP URL（token/凭据）不进源码、日志、UI、测试与提交记录。

## 二、实施阶段与提交对照

| 阶段 | 内容 | 提交 | 状态 |
|------|------|------|------|
| 0 | 环境评估与实施计划（Rust/GStreamer 1.28.9 MSVC/libmpv-dev-lgpl 0.42.0） | `5af0c60`（工作区骨架） | 完成 |
| 1 | libmpv+egui glow 垂直验证（HLS 播放、FBO 渲染、音画同步、fixture） | `3b1d3fa` | 完成 |
| 2 | 公共核心与 RTP 业务链（组播→HLS→播放完整链） | `5a99069` | 完成 |
| 3 | RTSP 单播接入、脱敏与有限重连 | `894fd5f` | 完成 |
| 3.x | 401 独立凭据（`706af38`）、SETUP URL 保留 token query（`e5d248e`）、AAC ES 直推扩展（`fdd0e19`） | 同上 | 完成 |
| — | ES 马赛克修复：funnel 前聚合（`283a689`）→ 强制 AU 对齐+真实源验证（`ad2df18`） | 同上 | 完成 |
| 4 | 生命周期自动化测试、UI 源同步、panic 落盘与文档 | `8c9d9e7` | 完成 |
| 4.x | 门控回归逐进程固化与多 slice AU 回归用例（`68294d6`）、gstpython.dll 剔除与插件白名单分发（`7f44f68`）、IPTV 频道列表与深海冷机界面（`45c2c41`） | 同上 | 完成 |

## 三、当前支持的输入形态

| 形态 | 描述符 | 管线路径 | 状态 |
|------|--------|---------|------|
| RTP 组播/单播 MPEG-TS（H.264+MP2） | `mpeg-ts-in-rtp` | appsrc 重放 → rtpmp2tdepay → tsdemux → H.264 直拷 + MP2→AAC 转码 | 已验证（真实组播源） |
| RTP/RTSP MPEG-TS（H.264+AAC） | 同上（音频经 caps 确认） | tsdemux → aacparse → **达标（LC/48k/2ch）直通；否则解码转码归一 48k/2ch** | 门控回归（直通 + 兜底两形态） |
| RTSP MPEG-TS（H.264+MP2） | 同上 | rtspsrc（内部解负载）→ tsdemux（共用尾部） | 已验证（本地模拟，门控测试） |
| RTSP H.264+AAC ES | `rtp-es-rtsp` | rtspsrc → rtph264depay/rtpmp4gdepay → **SPS 门控** / aacparse → adts capsfilter → queue → **条件归一（达标直通 / 否则转码）** → funnel → hlssink2 | 已验证（真实源受控采样 126 段；条件归一门控回归） |
| 其他（H265/PCMA/加密等） | — | 结构化报错 + fakesink 兜底 | 分类错误已实现 |

计划外扩展：原计划明确"H.264+AAC ES 首版应报不支持"，应用户要求扩展为
支持（`fdd0e19`），并因此发现和修复了多 slice 源的 mini-PES 缺陷链（见五）。

## 四、统一 HLS 输出规格（未变）

MPEG-TS 分片；H.264 直接复制；AAC-LC 48kHz/立体声/192kb/s——48kHz/
立体声由转码尾部 capsfilter 强制（44.1kHz/单声道源回归
`rtsp_mp2_44100_mono_normalized` 锁定），192kb/s 固定；MP2 源经
avdec_mp2float→avenc_aac 转码；**TS 与 ES 中的 AAC 按同一机制条件归一**：
达标（AAC-LC 48k/2ch）直通、否则解码转码归一（回归
`rtsp_aac_ts_passthrough`/`rtsp_aac_ts_transcoded` 与
`rtsp_es_aac_passthrough`/`rtsp_es_aac_transcoded`），保证**任何源、
任何容器**的输出音频规格一致——客户端解码器只需覆盖 AAC-LC；
目标 2s 分片、滚动 5 片；hlssink2(splitmuxsink) 分段。**超出原计划
的实现保证**：分段切点对齐 IDR，段首含 SPS/PPS（真实源实测 118/118
段对齐）——这是 ES 马赛克修复（`ad2df18`）的产物，原计划仅要求
"切片落在关键帧"。

## 五、关键实现决策与偏差记录

| # | 事项 | 原计划 | 实际实现 | 依据提交 |
|---|------|--------|---------|---------|
| 1 | H.264+AAC ES | 首版报"不支持" | 支持直推；AAC 条件归一与 TS 路径同一机制（原为"直 copy 参数随源"，后统一） | `fdd0e19` |
| 2 | 多 slice H.264（每帧 4-5 slice） | 未预见 | ES 分支强制 `alignment=au` 聚合：每 PES=完整帧+完整 PTS、分段对齐 IDR；修复 mpv/ffmpeg 丢包与马赛克 | `283a689`→`ad2df18` |
| 3 | token 型 RTSP 服务 | 未预见 | before-send 信号重写 SETUP URI 保留原 query；独立凭据经 rtspsrc 属性传入 | `e5d248e`、`706af38` |
| 4 | 状态机相位 | ResolvingSource/BuildingPipeline/Ready 独立相位 | 合并进 Connecting/ProbingPayload/Loading；新增 Error 相位 | `894fd5f` |
| 5 | 重连耗尽语义 | "进入明确错误状态" | 最多 3 次重连，连续稳定 30 秒才重置计数；耗尽并清理后进入 Error，可直接重启 | 本轮生命周期 5 用例 |
| 6 | 动态 pad 链接 | 未预见细节 | pad-added 回调内同步链接（异步决策 → NOT_LINKED）；动态管线停在 PAUSED 等数据流后再确认 PLAYING | 阶段 2/3 |
| 7 | hlssink2 滚动删除旧分片失败 | 上游 post ERROR，总线错误一律致命 | 细分降级为告警：后果仅是旧分片残留（m3u8 已不引用），对播放无影响、会话继续；其余总线错误仍致命。回归 `rtsp_fragment_delete_survives` | `—` |
| 8 | TS 中 AAC（真实组播源实测 AAC-LC 48k/2ch） | 计划外：原按"MP2 hint 门控"直接报不支持 | 条件归一：达标（LC/48k/2ch）直通（零代损零转码），否则解码转码归一——输出规格恒定，老平台解码器只需覆盖 AAC-LC；音频编码由 tsdemux caps 现场确认（描述符 hint 不再先行门控） | `—` |
| 9 | 中途加入组播的播放失败（真实源 CCTV3 实测：GOP ~1.6s、每 PES 单帧、PTS+DTS） | 未预见：h264parse 在 byte-stream 输入、首个 buffer 无 SPS 时丢弃全部 slice 并永久停止消费（GStreamer 1.28 实测）；同时 hlssink2 内 mpegtsmux 聚合器在视频首帧前不消费音频，音频队列默认 1s 限制填满后反压 tsdemux（单线程顺序推 pad）→ 视频数据进不来 → IDR 永远到不了 → 活锁 | **SPS 门控**：tsdemux 视频 pad 上丢弃首个含 SPS 的 AU 之前的帧（标准播放器的关键帧起播），h264parse 首个输入即带 SPS；**三个音频/视频队列统一放开 time/buffers 限制、以 32MB 字节上限约束**（AAC 每帧 21ms，默认 1s 仅容 47 帧）。修复后 CCTV3 10/10、CCTV1 10/10 | `—` |
| 10 | 部分源起播 ~2s 后进程 abort（全源扫描 268 源实测 8 源 100% 崩溃：湖北/广东/黑龙江卫视、党建双路，`splitmuxsink.c handle_mq_input: g_assert(!ctx->is_reference)`） | 未预见：这类编码器把 2 帧打包进单个 PES（PES 头仅一对 PTS/DTS），h264parse 拆 AU 后第二帧只有 DTS 无 PTS；B 帧延迟 Δ=PTS−DTS>0 时 splitmuxsink 的 DTS 闸门按 IDR 扣住状态，PTS 缺失 buffer 令 `running_time_dts=MIN(PTS,DTS)=无效` **跳过闸门**提前进入 WAITING_GOP_COLLECT，又在 `check_completed_gop` 的 DTS 守卫处带 WAITING 状态返回（上游缺陷），下一个视频 buffer 即触发断言 abort（Δ=0 的源如 CCTV1 首帧即可安全入睡，不受影响） | h264parse src pad（全部视频形态的唯一汇聚点）探针：按最近一次 PTS/DTS 双有效帧的差值 Δ **无条件补 PTS=DTS+Δ**（恒定 Δ 流得到精确显示时间轴；Δ=0 流与 muxer 缺 PTS 缺省语义一致；Δ 必须无条件补——Δ 在 0 与延迟间跳变的流会在 Δ 恰滚到 0 时复发）。修复后 8 源全部稳定出片，全量复扫 268 源 0 崩溃 0 活锁 | `—` |

## 六、验收标准对照（16 条）

| # | 标准 | 状态 | 证据 |
|---|------|------|------|
| 1 | Windows 脱离 NAS 独立收 RTP/RTSP | ✅ 已验证 | 真实组播源（阶段2）+ 真实 RTSP 源受控采样 |
| 2 | 双输入共用同一标准化核心 | ✅ 已验证 | 共用 hlssink2 分支，测试覆盖 |
| 3 | 支持格式自动识别并展示 | ✅ 已验证 | DescriptorReady 事件 → UI 显示 |
| 4 | 不支持的容器/SDP/编码明确报错 | ✅ 已验证 | 结构化错误分类 + 兜底 fakesink；负路径门控测试 |
| 5 | PLAY 成功但无媒体超时退出 | ✅ 已验证 | PlayNoMedia 分类；阶段3 真实服务 token 过期场景人工复现 + 门控测试 |
| 6 | TCP/UDP 失败原因可区分 | ✅ 已验证 | TransportNegotiationFailed 分类；401/461 门控测试，401 另经真实服务人工复现 |
| 7 | H.264+AAC-LC MPEG-TS HLS | ✅ 已验证 | 采样段 PES/规格分析 |
| 8 | 视频未转码、旧分片不积累 | ✅ 已验证 | ES 直拷路径 + 滚动 5 片 |
| 9 | 播放器只收本机 HLS URL | ✅ 已验证 | 架构边界 + 随机端口/UUID 令牌 |
| 10 | OpenGL Render API→FBO→egui | ✅ 已验证 | 阶段1 垂直验证 + 全部 e2e 截图 |
| 11 | 硬解失败软解回退+日志 | ✅ 已验证 | hwdec-current 观察 + SoftwareDecodeFallback 事件 |
| 12 | 停止/重连/切换不叠加资源 | ✅ 已验证 | lifecycle 5/5 + pipeline 弱引用销毁回归；RTSP 目录逐轮清理 |
| 13 | 不泄露完整敏感 URL | ✅ 已验证 | 共享 diagnostics + 用户错误映射 + mpv/GStreamer 受控日志 + staging 敏感标记检查 |
| 14 | 无 WebView/FFmpeg 进程/每客户端转码 | ✅ 已验证 | 架构约束 |
| 15 | 不用 CPU RGBA 主路线 | ✅ 已验证 | 仅 FBO 合成路线 |
| 16 | 测试如实区分三类状态 | ✅ 已验证 | 门控测试标 `#[ignore]`（默认不运行、不虚报）；本文即对照 |
| — | 干净环境分发验证 | ⏳ 待执行 | 清单见 [CLEAN-ENV-CHECKLIST.md](CLEAN-ENV-CHECKLIST.md)，需目标机 |

## 七、测试资产

| 套件 | 数量 | 说明 |
|------|------|------|
| diagnostics 单元 | 7 | URL/凭据/token/路径脱敏、非 ASCII 与字段顺序、跨 Write 边界及幂等性 |
| hls-player 单元 | 2 | 播放命令与错误 Debug 的 URL 脱敏 |
| media-core 单元 | 55 + 1 门控 | 默认 55 通过；另有 pipeline 弱引用销毁门控。覆盖配置/脱敏/错误分类/RTP 断流与端口/线程有界退出等 |
| media-core `tests/rtsp.rs` | 18 | 真实 gst-rtsp-server 全链、精确负路径、AU/规格归一，以及 **Running 后媒体停止但控制连接保持 → RtspTimeout**；标 `#[ignore]`，经 `scripts/run_gated_tests.sh` 逐用例运行（Linux 上为 17 个：分片删除降级用例依赖 Windows 文件共享语义） |
| media-core `tests/production.rs` | 1 | RTP 全链；标 `#[ignore]`，同一脚本运行 |
| 门控回归记录 | Windows 20/20；Linux 19/19 | Windows 2026-12-04 逐进程全量通过（18 RTSP + production + pipeline 销毁）；Linux 2026-12-03 同口径通过（17 RTSP + 同两项）。Linux 默认测试 hls-runtime 12、media-core 52 通过；分片删除告警不含路径 |
| hls-runtime 单元 | 12 | 会话/令牌/就绪检测、归属锁、遗留目录清理及 200/404/405 响应头指纹检查 |
| windows-egui 单元 | 26 | 频道表 12 + 协调器 4 + 用户错误 2（lib 18）；窗口尺寸 5 + 调试入口 1 + panic 输出 2（bin 8） |
| windows-egui `tests/lifecycle.rs` | 5 | 连续启停/换台/真实断流恢复/永久离线 3 次耗尽/连续闪断耗尽；断言新 Running 代数与会话目录清理，默认必跑 |
| release 生命周期 | 5/5 | 本轮 remap 变体复验通过，165.48s |
| release 路径与许可守卫 | 50 PE + 文本 / 11 文件 | remap 后 `C:\Users\` 命中 0；licenses 含运行时原文及 cargo-about 全依赖 JSON；失败回滚保持旧包哈希不变；registry 归一、SkipBuild 过期拒绝、奇数偏移 UTF-16 与层级 config 守卫、24h 临时目录清理及 debug 变体均通过 |
| staging 端到端 | 120s | 2026-12-04 诊断模式模拟 RTP：21 样本，优雅退出、0 残留/转储/错误、最大分片年龄 1s，线程 +0%、内存 +17%；完整 URL/会话 UUID/用户路径 0 命中 |
| 隔离 staging 冒烟 | 90s + 缺 DLL 负路径 | 不显式指定 exe，summary 确认默认路径为 `target/dist/windows-release/zapit.exe`；移走直接导入的 `gstapp-1.0-0.dll` 后按预期失败，随后恢复 |
| 受控采样 | 126 段 | 真实 ES 源 5 分钟基线（分片结构与段首对齐统计的证据来源） |

已知环境问题：测试二进制首次执行偶发 `STATUS_HEAP_CORRUPTION`（GStreamer
插件注册扫描阶段，重跑自愈）与 zapit 偶发无声退出疑似同源——根因与缓解
见 BUILD.md 已知问题 1（需要转储取证时，WER LocalDumps 的开启方法也在那里）。

## 八、遗留与后续

**遗留（已知未解决）**：

1. 原生层崩溃偶发无声退出：启动期堆损坏的根因已定位并缓解（见 BUILD.md
   已知问题 1）；2026-12-02 仍出现一次原生库 `abort()` 崩溃，无日志、原因
   未定位。panic hook 只覆盖 Rust panic，原生层取证靠 WER LocalDumps 转储，
   开启步骤见 BUILD.md 已知问题 1；
2. UI 细节：错误态文案与重连倒计时的展示优化空间；
3. 干净环境验证：清单就绪待目标机执行。

**搁置（用户决策）**：

- 短期 token 续期：无连续可用真实源做验证，方案讨论未立项（部署侧负责
  续期、zapit 读 URL 提供文件的思路已讨论，未实现）。

**后续路线（未变，见 NAS.md）**：

1. NAS Docker 服务：复用 media-core + hls-runtime（不含 libmpv/egui）；
2. Android TV：仅消费标准 HLS，服务发现 UDP 广播 + 手动地址；
3. Web 客户端：浏览器原生 HLS 或 hls.js。

## 九、最终架构（实现后回看）

与原计划一致，一句话概括：

> RTP 与 RTSP 分别由独立连接器处理，经统一负载探测和标准化计划进入同一
> GStreamer HLS 生产核心；Windows 用 libmpv + OpenGL FBO + egui glow 消费
> 本机 HLS；NAS 与 Android TV 未来复用这一单向业务链。

实际新增的关键节点：ES 形态的 **AU 对齐强制层**（capsfilter
`alignment=au, stream-format=byte-stream`）——它是真实世界多 slice 编码器
兼容性的基石，也是本项目从"规格正确"到"任意源可用"之间差距的实证。
