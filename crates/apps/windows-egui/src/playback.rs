//! 播放会话协调器：media-core 生产流程 + hls-runtime 会话 + libmpv 播放的
//! 应用层粘合（仅 UI 线程访问；媒体事件经通道轮询）。
//!
//! 状态机：
//! Idle → Connecting →（RTSP: Negotiating）→ WaitingForMedia → ProbingPayload
//!   → WaitingForHls →（HLS 就绪）→ Loading → Playing →（停止）→ Stopping → Idle
//!   播放中断 → Reconnecting（有限次数带退避）→ Connecting/…或 Error
//!   活动会话中 request_play → Stopping → 清理旧会话 → 最后请求的新会话
//!
//! 停止顺序：停播放器 → 停生产管线（RTP 离开组播 /
//! RTSP TEARDOWN）→ 关 HLS 会话（删分片与目录）→ Idle。
//!
//! 重连（保守策略）：
//! - 仅当流曾建立（Running/Playing）后中断才自动重连，上限 MAX_RETRIES 次；
//! - 每次重连为全新生产会话与全新 HLS 会话（旧行为不续写）；
//! - 达到上限进入明确错误状态；用户可随时停止取消重连。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use hls_player::{MpvPlayer, PlayerCommand, PlayerEvent};
use hls_runtime::HlsRuntime;
use media_core::config::TransportMode;
use media_core::{ProductionError, ProductionEvent, ProductionHandle, SourceConfig};

/// HLS 就绪等待超时。
const HLS_READY_TIMEOUT: Duration = Duration::from_secs(20);
/// 停止收敛超时（生产线程 + 会话清理）。
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// 就绪轮询间隔。
const READINESS_TICK: Duration = Duration::from_millis(200);
/// 自动重连次数上限（含退避；达到后进入 Error）。
const MAX_RETRIES: u32 = 3;
/// 重连退避。
const RECONNECT_BACKOFF: Duration = Duration::from_secs(2);
/// 连续稳定产出达到该时长后，才重置连续重连预算。
const RETRY_RESET_AFTER: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Connecting,
    /// RTSP 专用：DESCRIBE/SETUP/PLAY 协商中。
    Negotiating,
    WaitingForMedia,
    ProbingPayload,
    WaitingForHls,
    /// 播放器加载中（HLS 已就绪，等待首帧）
    Loading,
    Playing,
    /// 停止中（等待生产线程收敛与会话清理）
    Stopping,
    /// 流曾建立后中断：有限重连（带退避）
    Reconnecting,
    Error,
}

/// 用户选择的源。
#[derive(Clone)]
pub enum SourceSpec {
    /// RTP 组播/单播（rtp://host:port）
    Rtp { url: String },
    /// RTSP 单播（rtsp://…，含可选敏感授权参数；凭据经 rtspsrc 属性传入）
    Rtsp {
        url: String,
        transport: TransportMode,
        /// Some((user, pass))：认证凭据（不进 URL、不落日志）
        credentials: Option<(String, String)>,
    },
    /// 开发模式：直接播放已知 HLS URL。
    DevHls { url: String },
}

impl std::fmt::Debug for SourceSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rtp { url } => f.debug_struct("Rtp").field("url", url).finish(),
            Self::Rtsp {
                url,
                transport,
                credentials,
            } => f
                .debug_struct("Rtsp")
                .field("url", &media_core::util::sanitize_rtsp_url(url))
                .field("transport", transport)
                .field("credentials", &credentials.as_ref().map(|_| "<redacted>"))
                .finish(),
            Self::DevHls { .. } => f
                .debug_struct("DevHls")
                .field("url", &"<redacted>")
                .finish(),
        }
    }
}

pub struct Coordinator {
    /// 本机 HLS 服务：随协调器创建（应用启动即建），退出时停机。
    runtime: HlsRuntime,
    /// 会话根目录（运行时创建时取定，此后会话都在其下）。
    session_root: PathBuf,
    session: Option<hls_runtime::HlsSession>,
    production: Option<ProductionHandle>,
    /// 已收敛待 join 的生产句柄
    finished: Option<ProductionHandle>,

    /// 当前源请求（重连复用；URL 原样保留，展示经 media-core 脱敏）
    spec: Option<SourceSpec>,
    /// 换台目标：旧会话收敛后只启动最后一次请求。
    pending_start: Option<SourceSpec>,
    /// 已执行的自动重连次数
    retry: u32,
    /// 流是否曾建立（Running/Playing）——重连资格判定
    was_active: bool,
    /// 本轮连续稳定产出的起点；故障或停止时清除。
    active_since: Option<Instant>,
    /// 单调递增的 Running 代数，用于区分旧会话状态与重连后的恢复。
    running_sequence: u64,
    /// 下次重连时刻（退避）
    reconnect_at: Option<Instant>,

    pub phase: Phase,
    pub status: String,
    pub error: Option<String>,
    /// 待提交给播放器的 HLS URL（渲染上下文就绪后提交）
    pending_player_load: Option<String>,
    waiting_hls_since: Option<Instant>,
    stopping_since: Option<Instant>,
    stop_timeout_notified: bool,
    last_readiness_poll: Instant,
}

impl Coordinator {
    pub fn new() -> Self {
        // 端口 0 由系统分配，失败仅见于系统资源耗尽
        let session_root = hls_runtime::default_session_root();
        let runtime = HlsRuntime::new(session_root.clone())
            .expect("本机 HLS 服务启动失败 (127.0.0.1 随机端口)");
        Self {
            runtime,
            session_root,
            session: None,
            production: None,
            finished: None,
            spec: None,
            pending_start: None,
            retry: 0,
            was_active: false,
            active_since: None,
            running_sequence: 0,
            reconnect_at: None,
            phase: Phase::Idle,
            status: "空闲".into(),
            error: None,
            pending_player_load: None,
            waiting_hls_since: None,
            stopping_since: None,
            stop_timeout_notified: false,
            last_readiness_poll: Instant::now() - READINESS_TICK,
        }
    }

    /// 流是否曾建立（Running/Playing）——生命周期测试的重连资格判定入口。
    pub fn was_active(&self) -> bool {
        self.was_active
    }

    pub fn retry_count(&self) -> u32 {
        self.retry
    }

    pub fn running_sequence(&self) -> u64 {
        self.running_sequence
    }

    pub fn session_dir(&self) -> Option<&std::path::Path> {
        self.session.as_ref().map(|session| session.dir.as_path())
    }

    pub fn current_spec(&self) -> Option<&SourceSpec> {
        self.spec.as_ref()
    }

    pub fn has_pending_play(&self) -> bool {
        self.pending_start.is_some()
    }

    /// 从空闲状态启动任意受支持的源。
    pub fn start_spec(
        &mut self,
        spec: SourceSpec,
        player: &mut Option<MpvPlayer>,
    ) -> Result<(), String> {
        match spec {
            SourceSpec::Rtp { url } => self.start_rtp(url, player),
            SourceSpec::Rtsp {
                url,
                transport,
                credentials,
            } => self.start_rtsp(url, transport, credentials, player),
            SourceSpec::DevHls { url } => self.start_dev_hls(url, player),
        }
    }

    /// 请求播放；活动会话先完整停止，收敛后仅启动最后一次请求。
    pub fn request_play(
        &mut self,
        spec: SourceSpec,
        player: &mut Option<MpvPlayer>,
    ) -> Result<(), String> {
        if matches!(self.phase, Phase::Idle | Phase::Error) {
            self.pending_start = None;
            return self.start_spec(spec, player);
        }

        self.pending_start = Some(spec);
        self.retry = MAX_RETRIES;
        self.reconnect_at = None;
        self.was_active = false;
        self.active_since = None;
        if self.phase != Phase::Stopping {
            self.begin_stop(player, "");
        }
        self.error = None;
        self.status = "切换频道…".into();
        Ok(())
    }

    /// 启动 RTP 生产会话（要求 Idle/Error；播放器由调用方先就绪）。
    pub fn start_rtp(
        &mut self,
        url: String,
        _player: &mut Option<MpvPlayer>,
    ) -> Result<(), String> {
        let spec = SourceSpec::Rtp { url };
        self.prepare_start()?;
        self.launch_production(spec.clone())?;
        self.spec = Some(spec);
        Ok(())
    }

    /// 启动 RTSP 生产会话。
    pub fn start_rtsp(
        &mut self,
        url: String,
        transport: TransportMode,
        credentials: Option<(String, String)>,
        _player: &mut Option<MpvPlayer>,
    ) -> Result<(), String> {
        let spec = SourceSpec::Rtsp {
            url,
            transport,
            credentials,
        };
        self.prepare_start()?;
        self.launch_production(spec.clone())?;
        self.spec = Some(spec);
        Ok(())
    }

    /// 开发模式：直接播放已知 HLS URL（不经生产核心）。
    pub fn start_dev_hls(
        &mut self,
        url: String,
        _player: &mut Option<MpvPlayer>,
    ) -> Result<(), String> {
        if url.strip_prefix("http://").is_none_or(|rest| {
            rest.is_empty() || rest.chars().any(|c| c.is_whitespace() || c.is_control())
        }) {
            return Err("DevHls 仅支持有效的 http:// HLS URL".into());
        }
        self.prepare_start()?;
        self.spec = Some(SourceSpec::DevHls { url: url.clone() });
        self.was_active = false;
        self.active_since = None;
        self.retry = 0;
        self.reconnect_at = None;
        self.pending_player_load = Some(url);
        self.phase = Phase::Loading;
        self.status = "加载 HLS…".into();
        Ok(())
    }

    /// 按 SourceSpec 启动生产（每次都是全新 HLS 会话；重连复用同一入口）。
    fn launch_production(&mut self, spec: SourceSpec) -> Result<(), String> {
        let cfg = match &spec {
            SourceSpec::Rtp { url } => SourceConfig::from_url(url),
            SourceSpec::Rtsp { url, .. } => SourceConfig::from_url(&{
                // 保留原始 URL（含敏感授权参数）；Transport/凭据单独传入配置
                url.clone()
            }),
            SourceSpec::DevHls { .. } => {
                Err(ProductionError::InvalidConfig("DevHls 不经生产核心".into()))
            }
        }
        .map_err(|e| e.to_string())?;

        // RTSP：把 Transport 与凭据写进配置（from_url 只解析 URL；
        // 凭据经 rtspsrc user-id/user-pw 传入，不进 URL、不落日志）
        let cfg = match (&spec, cfg) {
            (
                SourceSpec::Rtsp {
                    transport,
                    credentials,
                    ..
                },
                SourceConfig::Rtsp(mut rcfg),
            ) => {
                rcfg.transport = *transport;
                if let Some((u, p)) = credentials {
                    rcfg.user_id = Some(u.clone());
                    rcfg.user_pw = Some(p.clone());
                }
                SourceConfig::Rtsp(rcfg)
            }
            (_, other) => other,
        };

        let session = self
            .runtime
            .open_session(&self.session_root)
            .map_err(|e| e.to_string())?;
        let target = media_core::HlsTarget {
            playlist_path: session.playlist_path.clone(),
            segment_pattern: session.segment_pattern.clone(),
            spec: media_core::HlsOutputSpec::default(),
        };
        let production = match media_core::start_production(cfg, target) {
            Ok(production) => production,
            Err(error) => {
                self.runtime.close_session(&session);
                return Err(error.to_string());
            }
        };
        self.session = Some(session);
        self.production = Some(production);
        self.phase = Phase::Connecting;
        self.status = "连接源…".into();
        Ok(())
    }

    fn prepare_start(&mut self) -> Result<(), String> {
        if self.phase != Phase::Idle && self.phase != Phase::Error {
            return Err("当前状态不可开始播放".into());
        }
        self.error = None;
        self.pending_start = None;
        self.was_active = false;
        self.active_since = None;
        self.retry = 0;
        self.reconnect_at = None;
        self.finish_join(); // 上一轮收尾
        Ok(())
    }

    /// 每帧轮询：生产事件、HLS 就绪、重连、停止收敛、播放器事件与待加载 URL。
    pub fn poll(&mut self, player: &mut Option<MpvPlayer>, now: Instant) {
        self.finish_join();

        // ---- 生产事件（先取空当前批次，避免持有句柄借用时修改状态）----
        let mut events = Vec::new();
        if let Some(production) = &self.production {
            while let Ok(event) = production.events.try_recv() {
                events.push(event);
            }
        }
        for event in events {
            self.on_production_event(event);
        }

        if self.retry > 0
            && self
                .active_since
                .is_some_and(|started| now.saturating_duration_since(started) >= RETRY_RESET_AFTER)
        {
            self.retry = 0;
            self.active_since = None;
            tracing::info!("播放已连续稳定，重置重连计数");
        }

        // ---- HLS 就绪 → 提交播放器 ----
        if self.phase == Phase::WaitingForHls
            && let Some(session) = &self.session
            && now.duration_since(self.last_readiness_poll) >= READINESS_TICK
        {
            self.last_readiness_poll = now;
            if session.check_ready() {
                self.pending_player_load = Some(session.playlist_url.clone());
                self.phase = Phase::Loading;
                self.status = "加载 HLS…".into();
            } else if let Some(started) = self.waiting_hls_since
                && now.duration_since(started) > HLS_READY_TIMEOUT
            {
                self.begin_stop(player, "HLS 就绪超时 (20s)");
            }
        }

        // ---- 播放器事件（先收集后处理，避免借用冲突）----
        let player_events: Vec<PlayerEvent> =
            player.as_mut().map(|p| p.poll_events()).unwrap_or_default();
        let render_err = player.as_mut().and_then(|p| p.take_render_error());
        for ev in player_events {
            match ev {
                PlayerEvent::Started => {
                    if self.phase == Phase::Loading {
                        self.phase = Phase::Playing;
                        self.status = "播放中".into();
                        self.was_active = true;
                        if self.active_since.is_none() {
                            self.active_since = Some(Instant::now());
                        }
                    }
                }
                PlayerEvent::Ended => {
                    if matches!(self.phase, Phase::Loading | Phase::Playing) {
                        // 源断流等自然结束：进入停止（中断类失败走重连判定）
                        self.begin_stop(player, "播放结束 (源已断流)");
                    }
                }
                PlayerEvent::Error(msg) => {
                    self.begin_stop(player, &format!("播放器错误: {msg}"));
                }
                PlayerEvent::SoftwareDecodeFallback(v) => {
                    self.status = format!("解码回退: 软件解码 (hwdec={v})");
                    tracing::info!("硬件解码回退到软件解码 (hwdec-current={v})");
                }
            }
        }
        if let Some(err) = render_err {
            self.begin_stop(player, &format!("渲染初始化失败: {err}"));
        }

        // ---- 待加载 URL 提交（渲染上下文就绪后）----
        if self.phase == Phase::Loading
            && let (Some(url), Some(p)) = (self.pending_player_load.take(), player.as_mut())
        {
            if p.has_render_ctx() {
                if let Err(e) = p.submit(PlayerCommand::Load { url }) {
                    self.begin_stop(player, &format!("加载失败: {e}"));
                }
            } else {
                self.pending_player_load = Some(url); // 下一帧重试
            }
        }

        // ---- 重连：等待生产收敛 + 退避到期后全新会话重启 ----
        if self.phase == Phase::Reconnecting {
            // 生产收敛（Stopped/Failed 已移入 finished）→ 关旧会话
            if self.production.is_none() {
                self.cleanup_session();
                // 停播放器（Failed 分支拿不到 player，统一在此处理；Stop 幂等）
                if let Some(p) = player {
                    let _ = p.submit(PlayerCommand::Stop);
                }
                self.pending_player_load = None;
                match (self.reconnect_at, &self.spec.clone()) {
                    (Some(at), Some(spec)) if now >= at => {
                        // 全新会话重启；start_* 内部 prepare_start 会重置新频道状态，需恢复重连上下文。
                        let saved_retry = self.retry;
                        let saved_was_active = self.was_active;
                        self.phase = Phase::Idle;
                        self.error = None;
                        let r = match spec {
                            SourceSpec::Rtp { url } => self.start_rtp(url.clone(), player),
                            SourceSpec::Rtsp {
                                url,
                                transport,
                                credentials,
                            } => self.start_rtsp(
                                url.clone(),
                                *transport,
                                credentials.clone(),
                                player,
                            ),
                            SourceSpec::DevHls { .. } => Err("DevHls 不重连".into()),
                        };
                        if r.is_ok() {
                            self.retry = saved_retry;
                            self.was_active = saved_was_active;
                        }
                        if let Err(e) = r {
                            self.fail(&format!("重连启动失败: {e}"));
                        }
                        self.reconnect_at = None;
                    }
                    (Some(_), Some(SourceSpec::Rtsp { url, .. })) => {
                        // 等待退避；展示脱敏摘要
                        self.status = format!(
                            "连接中断 — {} 后第 {}/{} 次重连 ({})",
                            RECONNECT_BACKOFF.as_secs(),
                            self.retry,
                            MAX_RETRIES,
                            media_core::util::sanitize_rtsp_url(url),
                        );
                    }
                    (Some(_), Some(SourceSpec::Rtp { .. })) => {
                        self.status = format!(
                            "连接中断 — {} 后第 {}/{} 次重连",
                            RECONNECT_BACKOFF.as_secs(),
                            self.retry,
                            MAX_RETRIES
                        );
                    }
                    _ => {
                        // 无 spec（异常路径）：回 Error
                        self.phase = Phase::Error;
                        self.reconnect_at = None;
                    }
                }
            }
        }

        // ---- 停止收敛 ----
        if self.phase == Phase::Stopping {
            match self.stopping_since {
                Some(started) if now.duration_since(started) > STOP_TIMEOUT => {
                    if self.production.is_none() {
                        self.finish_stop(player);
                    } else if !self.stop_timeout_notified {
                        tracing::warn!("停止收敛超时 (10s)，继续等待生产线程退出");
                        self.status = "旧源停止耗时较长，等待资源释放…".into();
                        self.stop_timeout_notified = true;
                    }
                }
                Some(_) => {
                    if self.production.is_none() {
                        self.finish_stop(player);
                    }
                }
                None => {
                    self.stopping_since = Some(now);
                }
            }
        }
    }

    fn finish_stop(&mut self, player: &mut Option<MpvPlayer>) {
        self.cleanup_session();
        self.stopping_since = None;
        self.stop_timeout_notified = false;
        if let Some(spec) = self.pending_start.take() {
            self.phase = Phase::Idle;
            self.error = None;
            if let Err(e) = self.start_spec(spec, player) {
                self.fail(&format!("切换启动失败: {e}"));
            }
        } else if self.error.is_some() {
            self.phase = Phase::Error;
        } else {
            self.phase = Phase::Idle;
            self.status = "已停止".into();
        }
    }

    fn on_production_event(&mut self, ev: ProductionEvent) {
        if self.phase == Phase::Stopping
            && !matches!(&ev, ProductionEvent::Stopped | ProductionEvent::Failed(_))
        {
            return;
        }
        match ev {
            ProductionEvent::Connecting => {
                self.phase = Phase::Connecting;
                self.status = "连接源…".into();
            }
            ProductionEvent::Negotiating => {
                self.phase = Phase::Negotiating;
                self.status = "RTSP 协商中 (DESCRIBE/SETUP/PLAY)…".into();
            }
            ProductionEvent::WaitingForMedia => {
                self.phase = Phase::WaitingForMedia;
                self.status = "等待媒体数据…".into();
            }
            ProductionEvent::FirstData => {
                self.status = "已收到数据".into();
            }
            ProductionEvent::ProbingPayload => {
                self.phase = Phase::ProbingPayload;
                self.status = "探测媒体格式…".into();
            }
            ProductionEvent::DescriptorReady(d) => {
                self.phase = Phase::WaitingForHls;
                self.waiting_hls_since = Some(Instant::now());
                let video = match d.video {
                    media_core::VideoCodec::H264 => "H.264",
                };
                let audio = match d.audio {
                    media_core::AudioCodec::Mp2 => "MP2",
                    media_core::AudioCodec::Aac => "AAC",
                };
                self.status = format!("已识别: {video} / {audio} — 等待 HLS 产出…");
            }
            ProductionEvent::Running => {
                self.was_active = true;
                self.running_sequence = self.running_sequence.wrapping_add(1);
                self.active_since = Some(Instant::now());
                self.status = "HLS 产出中…".into();
            }
            ProductionEvent::Failed(e) => {
                self.active_since = None;
                // 生产线程已收敛：移入待 join
                if let Some(p) = self.production.take() {
                    self.finished = Some(p);
                }
                if self.phase == Phase::Stopping {
                    if self.pending_start.is_some() {
                        self.error = None;
                        self.status = "切换频道…".into();
                    }
                    return;
                }
                // 有限重连：仅流曾建立后中断（用户停止走 user_stop → Stopping 分支不触发）
                if self.was_active
                    && self.retry < MAX_RETRIES
                    && self.spec.is_some()
                    && !matches!(self.spec, Some(SourceSpec::DevHls { .. }))
                {
                    self.retry += 1;
                    self.reconnect_at = Some(Instant::now() + RECONNECT_BACKOFF);
                    self.phase = Phase::Reconnecting;
                    self.status =
                        format!("连接中断 ({e}) — 准备重连 ({}/{})", self.retry, MAX_RETRIES);
                    tracing::warn!("生产中断，进入第 {}/{} 次重连", self.retry, MAX_RETRIES);
                } else {
                    self.error = Some(e.to_string());
                    self.phase = Phase::Stopping;
                    self.stopping_since = Some(Instant::now());
                }
            }
            ProductionEvent::Stopped => {
                if let Some(p) = self.production.take() {
                    self.finished = Some(p);
                }
            }
        }
    }

    /// 发起停止：停播放器 → 停生产 → 等收敛。取消未决重连。
    pub fn begin_stop(&mut self, player: &mut Option<MpvPlayer>, reason: &str) {
        if matches!(self.phase, Phase::Idle | Phase::Stopping) {
            return;
        }
        self.reconnect_at = None;
        self.active_since = None;
        if !reason.is_empty() {
            self.status = reason.into();
            if self.phase != Phase::Error {
                self.error = Some(reason.to_string());
            }
        }
        // 1. 停播放器
        if let Some(p) = player {
            let _ = p.submit(PlayerCommand::Stop);
        }
        self.pending_player_load = None;
        // 2. 停生产（组播离开/TEARDOWN + 管线拆除在线程内完成）
        if let Some(p) = &self.production {
            p.stop();
        }
        // 3. 等 Stopped/Failed 事件收敛（poll 中处理），随后关会话
        self.phase = Phase::Stopping;
        self.stopping_since = Some(Instant::now());
        self.stop_timeout_notified = false;
    }

    /// 用户点击停止（取消自动重连）。
    pub fn user_stop(&mut self, player: &mut Option<MpvPlayer>) {
        self.pending_start = None;
        if matches!(self.phase, Phase::Idle | Phase::Stopping) {
            return;
        }
        self.retry = MAX_RETRIES; // 取消重连资格
        self.begin_stop(player, "");
        self.error = None;
        self.status = "停止中…".into();
    }

    fn fail(&mut self, msg: &str) {
        self.error = Some(msg.to_string());
        self.active_since = None;
        self.phase = Phase::Error;
    }

    /// 收敛后的有界 join，避免线程收尾异常反噬 UI。
    fn finish_join(&mut self) {
        if let Some(p) = self.finished.take()
            && !p.join_with_timeout(Duration::from_secs(1))
        {
            tracing::warn!("生产线程收尾超时，已分离句柄");
        }
    }

    fn cleanup_session(&mut self) {
        if let Some(session) = self.session.take() {
            self.runtime.close_session(&session);
        }
    }

    /// 应用退出：停播放器与生产、关会话、停 HTTP（允许短阻塞）。
    pub fn shutdown(&mut self, player: &mut Option<MpvPlayer>) {
        self.pending_start = None;
        if let Some(p) = player {
            let _ = p.submit(PlayerCommand::Stop);
        }
        if let Some(p) = &self.production {
            p.stop();
        }
        if let Some(p) = self.production.take()
            && !p.join_with_timeout(Duration::from_secs(3))
        {
            tracing::error!("退出时生产线程未在 3s 内收敛，已分离句柄");
        }
        self.finish_join();
        self.cleanup_session();
        self.runtime.shutdown();
        if let Some(p) = player {
            p.dispose(None);
        }
    }
}

impl Default for Coordinator {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn running_preserves_retry_until_stable_period_elapses() {
        let mut coordinator = Coordinator::new();
        coordinator.retry = 1;
        coordinator.spec = Some(SourceSpec::Rtp {
            url: "rtp://127.0.0.1:5004".into(),
        });
        coordinator.on_production_event(ProductionEvent::Running);
        assert_eq!(coordinator.retry, 1);
        assert!(coordinator.active_since.is_some());

        let now = Instant::now() + RETRY_RESET_AFTER + Duration::from_secs(1);
        coordinator.poll(&mut None, now);
        assert_eq!(coordinator.retry, 0);
        assert!(coordinator.active_since.is_none());
    }

    #[test]
    fn exhausted_retry_finishes_as_error_after_cleanup() {
        let mut coordinator = Coordinator::new();
        coordinator.was_active = true;
        coordinator.retry = MAX_RETRIES;
        coordinator.spec = Some(SourceSpec::Rtp {
            url: "rtp://127.0.0.1:5004".into(),
        });
        coordinator
            .on_production_event(ProductionEvent::Failed(ProductionError::ReceiveTimeout(12)));
        assert_eq!(coordinator.phase, Phase::Stopping);
        coordinator.finish_stop(&mut None);
        assert_eq!(coordinator.phase, Phase::Error);
        assert!(coordinator.error.is_some());
    }

    #[test]
    fn invalid_start_does_not_replace_current_spec() {
        let mut coordinator = Coordinator::new();
        coordinator.phase = Phase::Playing;
        let original = SourceSpec::Rtp {
            url: "rtp://127.0.0.1:5004".into(),
        };
        coordinator.spec = Some(original.clone());
        assert!(
            coordinator
                .start_rtp("not-a-source".into(), &mut None)
                .is_err()
        );
        assert!(matches!(
            coordinator.current_spec(),
            Some(SourceSpec::Rtp { url }) if url == "rtp://127.0.0.1:5004"
        ));
    }

    #[test]
    fn dev_hls_rejects_non_http_and_debug_redacts_secrets() {
        let mut coordinator = Coordinator::new();
        assert!(
            coordinator
                .start_dev_hls("file:///tmp/private.m3u8".into(), &mut None)
                .is_err()
        );
        let spec = SourceSpec::Rtsp {
            url: "rtsp://url-user:url-pass@example.com/live?token=secret".into(),
            transport: TransportMode::Tcp,
            credentials: Some(("private-user".into(), "private-pass".into())),
        };
        let debug = format!("{spec:?}");
        for secret in [
            "url-user",
            "url-pass",
            "token=secret",
            "private-user",
            "private-pass",
        ] {
            assert!(!debug.contains(secret));
        }
    }
}
