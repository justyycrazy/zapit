# 干净环境验证清单

在一台未配置过开发环境的 Windows 10/11 x64 机器上，按序逐项验证。
任何一项失败都视为分发缺陷，需修 BUILD/ENVIRONMENT 文档或打包后重测。

## 0. 打包形态

干净机器只需要（不需要 Rust 工具链、pkg-config、开发头文件）：

```
zapit.exe
libmpv-2.dll            # 取自 mpv-dev-lgpl
gstreamer-plugins\      # build.rs 复制的插件目录（随 target 目录分发）
（GStreamer bin DLL，与 exe 同目录或系统 PATH）*
```

\* 视打包方式：若把 GStreamer 完整安装到目标机默认路径，DLL 经系统 PATH
   解析；若做便携包，把 GStreamer bin DLL 一并复制到 exe 目录（build.rs
   在开发机构建时已复制到 target 目录）。

## 1. 冷启动

- [ ] 双击 `zapit.exe` 打开窗口（无控制台窗口闪退；release 为 windows_subsystem=windows）
- [ ] 无 DLL 缺失弹窗（gstapp/gstreamer-1.0-0/libmpv-2 等）
- [ ] 退出后 `%TEMP%\zapit-hls\` 无遗留会话目录
- [ ] 强杀进程后重启：遗留会话目录被后台清理（日志出现“已清理遗留会话目录”），
      起播不受影响。目录须超过 60 秒未改动才会被清——强杀后一分钟内重启时
      不会出现该日志（目录留到下次启动），需等满一分钟再重启验证；
      不播放只打开窗口也会清理

## 2. dev-HLS 路径（不依赖任何源）

- [ ] 本地起静态 HLS 服务（任一 http.server），UI 选 "HLS (dev)"，
      粘贴 URL 播放：画面渲染方向正确、无花屏
- [ ] 停止按钮：状态回 Idle，播放器与网络连接收敛

## 3. RTP 组播源

- [ ] 干净网络环境起一个组播源（或局域网现网源），UI 选 RTP、粘贴
      `rtp://host:port`：DescriptorReady → HLS 产出 → Playing
- [ ] 音视频规格符合输出要求（H.264 直拷、AAC-LC 48k 立体声、2s 分片）
- [ ] 停止后离开组播（抓包/源侧确认 IGMP leave）

## 4. RTSP 单播源

- [ ] UI 选 RTSP、粘贴 URL（含 token 型 URL）：Negotiating → WaitingForMedia
      → Running → Playing
- [ ] 画面完整无马赛克（段首 IDR 对齐 + AU 聚合修复的验收点）
- [ ] TCP / UDP / Auto 三种 Transport 各跑一次
- [ ] 401 场景：填入凭据后成功；错误凭据给出"认证或授权失败"分类
- [ ] 461 / 拒绝 / 无媒体：各自给出明确分类错误（不裸奔底层文本）
- [ ] 中途掐断源：自动重连 ≤3 次带退避；恢复后回到播放；永久离线进入 Error

## 5. 启停循环

- [ ] 同一源连续 启动→停止 ×5：无句柄/端口泄漏（任务管理器观察），无
      `%TEMP%` 遗留
- [ ] 运行中直接关闭窗口：进程干净退出（这一步同时验证 panic hook 无误报）
- [ ] 窗口尺寸：拖拽缩小不低于 720×480；播放中最小化后直接关闭 → 重启，
      窗口不小于 720×480 且可正常起播

## 6. 安全与日志

- [ ] RTSP token 型 URL 的展示为脱敏文本（UI 状态栏/错误信息不含完整 token）
- [ ] stdout 重定向采集的应用日志（tracing + libmpv）与 panic 日志
      （`%LOCALAPPDATA%\Zapit\logs\zapit-panic.log`，仅 panic 时产生）不出现完整凭据/token
- [ ] 防火墙首次弹窗：仅允许本机回环监听即可运行（127.0.0.1 随机端口）

## 7. 许可证核对（若对外分发）

- [ ] 附 MIT 许可证文本（自有代码）
- [ ] 附 LGPL-2.1 文本 + GStreamer/libmpv/FFmpeg 源码获取地址
      （见 THIRD-PARTY-LICENSES.md）
- [ ] `libmpv-2.dll` 为官方 lgpl 构建（核对文件属性/来源）
