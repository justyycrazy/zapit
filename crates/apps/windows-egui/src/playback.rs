//! 播放会话协调器：media-core 生产流程 + hls-runtime 会话 + libmpv 播放的
//! 应用层粘合（仅 UI 线程访问；媒体事件经通道轮询）。
//!
//! 状态机（PLAN.md §8）：
//! Idle → Connecting → WaitingForMedia → ProbingPayload → WaitingForHls
//!   →（HLS 就绪）→ Loading → Playing →（停止）→ Stopping → Idle
//!
//! 停止顺序（PLAN.md §12）：停播放器 → 停生产管线（含组播离开）→
//! 关 HLS 会话（删分片与目录）→ Idle。

use std::time::{Duration, Instant};

use eframe::egui;
use hls_player::{MpvPlayer, PlayerCommand, PlayerEvent};
use hls_runtime::HlsRuntime;
use media_core::{ProductionEvent, ProductionHandle, SourceConfig};

/// HLS 就绪等待超时。
const HLS_READY_TIMEOUT: Duration = Duration::from_secs(20);
/// 停止收敛超时（生产线程 + 会话清理）。
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// 就绪轮询间隔。
const READINESS_TICK: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Connecting,
    WaitingForMedia,
    ProbingPayload,
    WaitingForHls,
    /// 播放器加载中（HLS 已就绪，等待首帧）
    Loading,
    Playing,
    /// 停止中（等待生产线程收敛与会话清理）
    Stopping,
    Error,
}

/// 用户选择的源。
#[derive(Debug, Clone)]
pub enum SourceSpec {
    /// RTP 组播/单播（rtp://host:port）
    Rtp { url: String },
    /// 开发模式：直接播放已知 HLS URL（阶段 1 保留）
    DevHls { url: String },
}

pub struct Coordinator {
    runtime: Option<HlsRuntime>,
    session: Option<hls_runtime::HlsSession>,
    production: Option<ProductionHandle>,
    /// 已收敛待 join 的生产句柄
    finished: Option<ProductionHandle>,

    pub phase: Phase,
    pub status: String,
    pub error: Option<String>,
    /// 待提交给播放器的 HLS URL（渲染上下文就绪后提交）
    pending_player_load: Option<String>,
    waiting_hls_since: Option<Instant>,
    stopping_since: Option<Instant>,
    last_readiness_poll: Instant,
}

impl Coordinator {
    pub fn new() -> Self {
        Self {
            runtime: None,
            session: None,
            production: None,
            finished: None,
            phase: Phase::Idle,
            status: "空闲".into(),
            error: None,
            pending_player_load: None,
            waiting_hls_since: None,
            stopping_since: None,
            last_readiness_poll: Instant::now() - READINESS_TICK,
        }
    }

    fn runtime_mut(&mut self) -> &mut HlsRuntime {
        if self.runtime.is_none() {
            self.runtime = Some(
                HlsRuntime::new(hls_runtime::default_session_root())
                    .expect("HTTP 服务启动失败 (127.0.0.1 随机端口)"),
            );
        }
        self.runtime.as_mut().expect("runtime 已初始化")
    }

    /// 启动 RTP 生产会话（要求 Idle/Error；播放器由调用方先就绪）。
    pub fn start_rtp(
        &mut self,
        url: String,
        _player: &mut Option<MpvPlayer>,
    ) -> Result<(), String> {
        self.prepare_start()?;
        let cfg = SourceConfig::from_url(&url).map_err(|e| e.to_string())?;
        let session = self
            .runtime_mut()
            .open_session(&hls_runtime::default_session_root())
            .map_err(|e| e.to_string())?;
        let target = media_core::HlsTarget {
            playlist_path: session.playlist_path.clone(),
            segment_pattern: session.segment_pattern.clone(),
            spec: media_core::HlsOutputSpec::default(),
        };
        let production = media_core::start_production(cfg, target).map_err(|e| e.to_string())?;
        self.session = Some(session);
        self.production = Some(production);
        self.phase = Phase::Connecting;
        self.status = "连接源…".into();
        Ok(())
    }

    /// 开发模式：直接播放已知 HLS URL（不经生产核心）。
    pub fn start_dev_hls(
        &mut self,
        url: String,
        _player: &mut Option<MpvPlayer>,
    ) -> Result<(), String> {
        self.prepare_start()?;
        self.pending_player_load = Some(url);
        self.phase = Phase::Loading;
        self.status = "加载 HLS…".into();
        Ok(())
    }

    fn prepare_start(&mut self) -> Result<(), String> {
        if self.phase != Phase::Idle && self.phase != Phase::Error {
            return Err("当前状态不可开始播放".into());
        }
        self.error = None;
        self.finish_join(); // 上一轮收尾
        Ok(())
    }

    /// 每帧轮询：生产事件、HLS 就绪、停止收敛、播放器事件与待加载 URL。
    pub fn poll(&mut self, player: &mut Option<MpvPlayer>, now: Instant) {
        self.finish_join();

        // ---- 生产事件（借用分离：先取事件再处理）----
        loop {
            let ev = match self.production.as_ref() {
                Some(p) => p.events.try_recv(),
                None => break,
            };
            match ev {
                Ok(ev) => self.on_production_event(ev),
                Err(_) => break,
            }
        }

        // ---- HLS 就绪 → 提交播放器 ----
        if self.phase == Phase::WaitingForHls {
            if let Some(session) = &self.session {
                if now.duration_since(self.last_readiness_poll) >= READINESS_TICK {
                    self.last_readiness_poll = now;
                    if session.check_ready() {
                        self.pending_player_load = Some(session.playlist_url.clone());
                        self.phase = Phase::Loading;
                        self.status = "加载 HLS…".into();
                    } else if let Some(started) = self.waiting_hls_since {
                        if now.duration_since(started) > HLS_READY_TIMEOUT {
                            self.begin_stop(player, "HLS 就绪超时 (20s)");
                        }
                    }
                }
            }
        }

        // ---- 播放器事件（先收集后处理，避免借用冲突）----
        let player_events: Vec<PlayerEvent> = player
            .as_mut()
            .map(|p| p.poll_events())
            .unwrap_or_default();
        let render_err = player.as_mut().and_then(|p| p.take_render_error());
        for ev in player_events {
            match ev {
                PlayerEvent::Started => {
                    if self.phase == Phase::Loading {
                        self.phase = Phase::Playing;
                        self.status = "播放中".into();
                    }
                }
                PlayerEvent::Ended => {
                    if matches!(self.phase, Phase::Loading | Phase::Playing) {
                        // 源断流等自然结束：整体停止并清理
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
        if self.phase == Phase::Loading {
            if let (Some(url), Some(p)) = (self.pending_player_load.take(), player.as_mut()) {
                if p.has_render_ctx() {
                    if let Err(e) = p.submit(PlayerCommand::Load { url }) {
                        self.begin_stop(player, &format!("加载失败: {e}"));
                    }
                } else {
                    self.pending_player_load = Some(url); // 下一帧重试
                }
            }
        }

        // ---- 停止收敛 ----
        if self.phase == Phase::Stopping {
            match self.stopping_since {
                Some(started) if now.duration_since(started) > STOP_TIMEOUT => {
                    // 超时兜底：强制收场（生产线程事件若迟到则随 finish_join 处理）
                    tracing::warn!("停止收敛超时 (10s)，强制回 Idle");
                    self.cleanup_session();
                    self.phase = Phase::Idle;
                    self.status = "已停止".into();
                    self.stopping_since = None;
                }
                Some(_) => {
                    // production 已收敛（被移入 finished）即可关会话回 Idle
                    if self.production.is_none() {
                        self.cleanup_session();
                        self.phase = Phase::Idle;
                        if self.error.is_none() && self.status.is_empty() {
                            self.status = "已停止".into();
                        }
                        self.stopping_since = None;
                    }
                }
                None => {
                    self.stopping_since = Some(now);
                }
            }
        }
    }

    fn on_production_event(&mut self, ev: ProductionEvent) {
        match ev {
            ProductionEvent::Connecting => {
                self.phase = Phase::Connecting;
                self.status = "连接源…".into();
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
                self.status = "HLS 产出中…".into();
            }
            ProductionEvent::Failed(e) => {
                // 失败事件作为收敛信号：移入待 join 并进入 Stopping 清理
                self.error = Some(e.to_string());
                self.phase = Phase::Stopping;
                self.stopping_since = Some(Instant::now());
                if let Some(p) = self.production.take() {
                    self.finished = Some(p);
                }
            }
            ProductionEvent::Stopped => {
                // 生产线程已收敛：移入待 join（Stopping 分支随后关会话）
                if let Some(p) = self.production.take() {
                    self.finished = Some(p);
                }
            }
        }
    }

    /// 发起停止：停播放器 → 停生产 → 等收敛。
    pub fn begin_stop(&mut self, player: &mut Option<MpvPlayer>, reason: &str) {
        if matches!(self.phase, Phase::Idle | Phase::Stopping) {
            return;
        }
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
        // 2. 停生产（组播离开 + 管线拆除在线程内完成）
        if let Some(p) = &self.production {
            p.stop();
        }
        // 3. 等 Stopped/Failed 事件收敛（poll 中处理），随后关会话
        self.phase = Phase::Stopping;
        self.stopping_since = Some(Instant::now());
    }

    /// 用户点击停止。
    pub fn user_stop(&mut self, player: &mut Option<MpvPlayer>) {
        if matches!(self.phase, Phase::Idle | Phase::Stopping) {
            return;
        }
        self.begin_stop(player, "");
        self.error = None;
        self.status = "停止中…".into();
    }

    fn fail(&mut self, msg: &str) {
        self.error = Some(msg.to_string());
        self.phase = Phase::Error;
    }

    /// 收敛后的 join（线程即将退出，join 不会长阻塞）。
    fn finish_join(&mut self) {
        if let Some(p) = self.finished.take() {
            p.join();
        }
    }

    fn cleanup_session(&mut self) {
        if let (Some(rt), Some(session)) = (&self.runtime, self.session.take()) {
            rt.close_session(&session);
        }
    }

    /// 应用退出：停播放器与生产、关会话、停 HTTP（允许短阻塞）。
    pub fn shutdown(&mut self, player: &mut Option<MpvPlayer>) {
        if let Some(p) = player {
            let _ = p.submit(PlayerCommand::Stop);
        }
        if let Some(p) = &self.production {
            p.stop();
        }
        if self.production.is_some() {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                let converged = match self.production.as_ref().map(|p| p.events.try_recv()) {
                    Some(Ok(ProductionEvent::Stopped)) | Some(Ok(ProductionEvent::Failed(_))) => {
                        true
                    }
                    Some(Err(_)) => true, // 通道已关（线程退出）
                    _ => false,
                };
                if converged {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if let Some(p) = self.production.take() {
                p.join();
            }
        }
        self.finish_join();
        self.cleanup_session();
        if let Some(rt) = self.runtime.take() {
            rt.shutdown();
        }
        if let Some(p) = player {
            p.dispose(None);
        }
    }
}
