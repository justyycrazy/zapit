//! 应用主界面：源配置、状态机、视频区域（阶段 2 完整业务链）。
//!
//! 状态机（Coordinator 驱动，PLAN.md §8）：
//! Idle → Connecting → WaitingForMedia → ProbingPayload → WaitingForHls
//!   → Loading → Playing → Stopping → Idle/Error
//!
//! 线程模型：
//! - 协调器/播放器在 UI 线程创建与使用（RenderContext !Send）；
//! - media-core 生产事件经通道在 logic() 轮询；
//! - mpv 回调（任意线程）只调 `egui::Context::request_repaint`；
//! - GL 全部操作发生在 egui PaintCallback 内（eframe 保证该处 GL current）。


use eframe::egui;
use hls_player::{MpvPlayer, PlayerCommand};
use windows_egui::playback::{Coordinator, Phase, SourceSpec};
use media_core::config::TransportMode;
use std::ffi::c_void;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// UI 线程专用裸指针包装：PaintCallback 闭包捕获用。
///
/// # SAFETY（unsafe 边界：egui 回调签名与线程约束）
/// - `egui_glow::CallbackFn` 要求闭包 `Send + Sync`，但 `MpvPlayer`（含
///   `RenderContext`）是 `!Send`；eframe glow 后端在 **UI 线程**执行回调，
///   因此跨线程访问实际不会发生。
/// - 指针指向 `ZapitApp.player`，其生命周期覆盖所有回调（回调 Arc 与
///   每帧绘制列表同生共死，先于 App 析构执行完毕）。
/// - 本包装不跨线程发送；仅在 UI 线程解引用。
#[derive(Clone, Copy)]
struct UiThreadCell(*mut MpvPlayer);
unsafe impl Send for UiThreadCell {}
unsafe impl Sync for UiThreadCell {}

// ---- WGL GL 函数解析（mpv get_proc_address 回调所需）----
// glow 0.17 的 Context 不再暴露 get_proc_address；mpv 需要按名称解析 GL 函数，
// 这里走 Win32 原生路径：wglGetProcAddress + opengl32.dll 导出表回退
// （覆盖 GL 1.0/1.1 核心函数，wglGetProcAddress 对它们返回 NULL）。
// 调用点在 PaintCallback 内，GL 上下文 current，wglGetProcAddress 有效。

#[link(name = "opengl32")]
unsafe extern "system" {
    fn wglGetProcAddress(name: *const i8) -> *mut c_void;
}

unsafe extern "system" {
    fn GetProcAddress(module: *mut c_void, name: *const i8) -> *mut c_void;
    fn GetModuleHandleA(name: *const i8) -> *mut c_void;
}

fn wgl_get_proc(_ctx: *mut c_void, name: &str) -> *mut c_void {
    let Ok(c_name) = std::ffi::CString::new(name) else {
        return std::ptr::null_mut();
    };
    // SAFETY：FFI 调用；C 字符串以 NUL 结尾且在调用期间存活。
    let p = unsafe { wglGetProcAddress(c_name.as_ptr()) };
    if !p.is_null() {
        return p;
    }
    // SAFETY：同上；模块句柄为系统常驻 DLL。
    let module = unsafe { GetModuleHandleA(c"opengl32.dll".as_ptr()) };
    if module.is_null() {
        return std::ptr::null_mut();
    }
    unsafe { GetProcAddress(module, c_name.as_ptr()) }
}

/// 源类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceKind {
    Rtp,
    Rtsp,
    DevHls,
}

pub struct ZapitApp {
    source_kind: SourceKind,
    /// RTP 源地址（rtp://host:port）
    rtp_url: String,
    /// RTSP 源地址（rtsp://…，可含敏感授权参数）
    rtsp_url: String,
    /// RTSP Transport 选择（Auto/Tcp/Udp）
    rtsp_transport: TransportMode,
    /// RTSP 认证凭据（仅内存；经 rtspsrc user-id/user-pw 传入，不进 URL/日志）
    rtsp_user: String,
    rtsp_pass: String,
    /// 开发模式 HLS URL
    dev_hls_url: String,
    force_sw_dec: bool,
    player: Option<MpvPlayer>,
    player_cell: Option<UiThreadCell>,
    waker: Option<Arc<dyn Fn() + Send + Sync>>,
    coordinator: Coordinator,
    /// 待执行的自动启动（ZAPIT_RTP / ZAPIT_RTSP / ZAPIT_AUTOPLAY；首次 logic 落地）
    pending_autostart: Option<SourceSpec>,
    /// 上次媒体诊断记录时刻
    last_media_diag: Instant,
}

impl ZapitApp {
    pub fn new(_cc: &eframe::CreationContext<'_>) -> Self {
        // 开发模式入口（阶段 2/3 自动化与链路验证用）
        let auto_rtp = std::env::var("ZAPIT_RTP")
            .ok()
            .filter(|u| u.starts_with("rtp://"));
        let auto_rtsp = std::env::var("ZAPIT_RTSP")
            .ok()
            .filter(|u| u.starts_with("rtsp://"));
        let auto_hls = std::env::var("ZAPIT_AUTOPLAY")
            .ok()
            .filter(|u| u.starts_with("http://"));
        let rtsp_transport = match std::env::var("ZAPIT_RTSP_TRANSPORT").as_deref() {
            Ok("tcp") | Ok("Tcp") | Ok("TCP") => TransportMode::Tcp,
            Ok("udp") | Ok("Udp") | Ok("UDP") => TransportMode::Udp,
            _ => TransportMode::Auto,
        };
        let force_sw_dec = std::env::var("ZAPIT_FORCE_SW").as_deref() == Ok("1");
        if auto_rtp.is_some() {
            tracing::info!("开发模式: 自动启动 RTP 业务链 (URL 见环境变量, 不入日志)");
        }
        if auto_rtsp.is_some() {
            tracing::info!("开发模式: 自动启动 RTSP 业务链 (URL 见环境变量, 不入日志)");
        }
        if auto_hls.is_some() {
            tracing::info!("开发模式: 自动播放 HLS (URL 见环境变量, 不入日志)");
        }
        if force_sw_dec {
            tracing::info!("开发模式: 强制软件解码");
        }

        let pending_autostart = if let Some(url) = &auto_rtp {
            Some(SourceSpec::Rtp { url: url.clone() })
        } else if let Some(url) = &auto_rtsp {
            // 凭据可经 ZAPIT_RTSP_USER/ZAPIT_RTSP_PASS 提供（环境变量，不入日志）
            let credentials = match (
                std::env::var("ZAPIT_RTSP_USER"),
                std::env::var("ZAPIT_RTSP_PASS"),
            ) {
                (Ok(u), Ok(p)) if !u.is_empty() => Some((u, p)),
                _ => None,
            };
            Some(SourceSpec::Rtsp {
                url: url.clone(),
                transport: rtsp_transport,
                credentials,
            })
        } else {
            auto_hls
                .as_ref()
                .map(|url| SourceSpec::DevHls { url: url.clone() })
        };

        // 源类型下拉与环境变量自动启动的源同步（此前固定 Rtp：
        // ZAPIT_RTSP/ZAPIT_AUTOPLAY 启动时下拉仍停在 RTP，状态与实际源不一致）
        let source_kind = match &pending_autostart {
            Some(SourceSpec::Rtsp { .. }) => SourceKind::Rtsp,
            Some(SourceSpec::DevHls { .. }) => SourceKind::DevHls,
            _ => SourceKind::Rtp,
        };

        Self {
            source_kind,
            rtp_url: auto_rtp.clone().unwrap_or_default(),
            rtsp_url: auto_rtsp.clone().unwrap_or_default(),
            rtsp_transport,
            rtsp_user: String::new(),
            rtsp_pass: String::new(),
            dev_hls_url: auto_hls.unwrap_or_default(),
            force_sw_dec,
            player: None,
            player_cell: None,
            waker: None,
            coordinator: Coordinator::new(),
            pending_autostart,
            last_media_diag: Instant::now() - Duration::from_secs(5),
        }
    }

    fn ensure_player(&mut self, ctx: &egui::Context) -> Result<(), String> {
        if self.player.is_some() {
            return Ok(());
        }
        let ui_ctx = ctx.clone();
        let waker: Arc<dyn Fn() + Send + Sync> = Arc::new(move || ui_ctx.request_repaint());
        let mut player = MpvPlayer::new(waker.clone()).map_err(|e| e.to_string())?;
        player
            .submit(PlayerCommand::HwDec(!self.force_sw_dec))
            .map_err(|e| e.to_string())?;
        self.player = Some(player);
        if let Some(p) = self.player.as_mut() {
            self.player_cell = Some(UiThreadCell(p as *mut MpvPlayer));
        }
        self.waker = Some(waker);
        Ok(())
    }

    /// 执行启动（播放器已就绪）；失败写入协调器错误。
    fn launch(&mut self, spec: SourceSpec, _ctx: &egui::Context) {
        let r = match &spec {
            SourceSpec::Rtp { url } => {
                self.coordinator.start_rtp(url.clone(), &mut self.player)
            }
            SourceSpec::Rtsp {
                url,
                transport,
                credentials,
            } => self.coordinator.start_rtsp(
                url.clone(),
                *transport,
                credentials.clone(),
                &mut self.player,
            ),
            SourceSpec::DevHls { url } => {
                self.coordinator
                    .start_dev_hls(url.clone(), &mut self.player)
            }
        };
        if let Err(e) = r {
            self.coordinator.error = Some(format!("启动失败: {e}"));
        }
    }
}

impl eframe::App for ZapitApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // 自动启动（首次 logic；ui() 首绘前渲染回调尚需挂载）
        if let Some(spec) = self.pending_autostart.take() {
            if let Err(e) = self.ensure_player(ctx) {
                tracing::error!("自动启动播放器初始化失败: {e}");
            } else {
                self.launch(spec, ctx);
            }
        }
        self.coordinator
            .poll(&mut self.player, Instant::now());
        // 播放中每 5 秒记录一次媒体诊断（分辨率/帧率/码率——排查画面异常用）
        if self.coordinator.phase == Phase::Playing {
            let now = Instant::now();
            if now.duration_since(self.last_media_diag) >= Duration::from_secs(5) {
                self.last_media_diag = now;
                if let Some(p) = &self.player {
                    let info = p.media_info();
                    tracing::info!(
                        "媒体诊断: codec={:?}, 分辨率={:?}x{:?}, fps={:?}, 码率={:?}, hwdec={:?}",
                        info.video_codec,
                        info.video_width,
                        info.video_height,
                        info.video_fps,
                        info.video_bitrate,
                        info.hwdec
                    );
                }
            }
            ctx.request_repaint_after(Duration::from_millis(500));
        }
        // 活动阶段需周期性驱动状态机：egui 无事件时不重绘、logic() 不被调用，
        // 没有周期重绘会让协调器停在中间状态（如 HLS 就绪检测永不推进）。
        // Playing 由 mpv 渲染回调唤醒，无需此处请求。
        if !matches!(
            self.coordinator.phase,
            Phase::Idle | Phase::Error | Phase::Playing
        ) {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // ---- 顶部控制条 ----
        egui::Panel::top("control_bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                egui::ComboBox::from_id_salt("source_kind")
                    .selected_text(match self.source_kind {
                        SourceKind::Rtp => "RTP",
                        SourceKind::Rtsp => "RTSP",
                        SourceKind::DevHls => "HLS (dev)",
                    })
                    .width(90.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.source_kind, SourceKind::Rtp, "RTP");
                        ui.selectable_value(&mut self.source_kind, SourceKind::Rtsp, "RTSP");
                        ui.selectable_value(&mut self.source_kind, SourceKind::DevHls, "HLS (dev)");
                    });

                let (url, hint) = match self.source_kind {
                    SourceKind::Rtp => (&mut self.rtp_url, "rtp://239.61.4.176:1025"),
                    SourceKind::Rtsp => (&mut self.rtsp_url, "rtsp://host:554/path"),
                    SourceKind::DevHls => (
                        &mut self.dev_hls_url,
                        "http://127.0.0.1:PORT/token/index.m3u8",
                    ),
                };
                ui.add(
                    egui::TextEdit::singleline(url)
                        .hint_text(hint)
                        .desired_width(360.0),
                );

                // RTSP Transport 选择（仅 RTSP 模式显示）
                if self.source_kind == SourceKind::Rtsp {
                    egui::ComboBox::from_id_salt("rtsp_transport")
                        .selected_text(match self.rtsp_transport {
                            TransportMode::Auto => "Transport: Auto",
                            TransportMode::Tcp => "Transport: TCP",
                            TransportMode::Udp => "Transport: UDP",
                        })
                        .width(120.0)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.rtsp_transport,
                                TransportMode::Auto,
                                "Auto",
                            );
                            ui.selectable_value(
                                &mut self.rtsp_transport,
                                TransportMode::Tcp,
                                "TCP",
                            );
                            ui.selectable_value(
                                &mut self.rtsp_transport,
                                TransportMode::Udp,
                                "UDP",
                            );
                        });

                    // 认证凭据输入（仅内存；服务器 401 时 rtspsrc 无法交互询问）
                    ui.label("用户:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.rtsp_user)
                            .hint_text("用户名（无认证可留空）")
                            .desired_width(110.0),
                    );
                    ui.label("密码:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.rtsp_pass)
                            .password(true)
                            .hint_text("密码")
                            .desired_width(110.0),
                    );
                }

                let idle = matches!(
                    self.coordinator.phase,
                    Phase::Idle | Phase::Error
                );
                let url_ok = match self.source_kind {
                    SourceKind::Rtp => self.rtp_url.trim().starts_with("rtp://"),
                    SourceKind::Rtsp => self.rtsp_url.trim().starts_with("rtsp://"),
                    SourceKind::DevHls => self.dev_hls_url.trim().starts_with("http://"),
                };
                ui.add_enabled_ui(idle && url_ok, |ui| {
                    if ui.button("播放").clicked() {
                        match self.ensure_player(ui.ctx()) {
                            Ok(()) => {
                                if let Some(p) = &mut self.player {
                                    if let Err(e) =
                                        p.submit(PlayerCommand::HwDec(!self.force_sw_dec))
                                    {
                                        tracing::warn!("同步解码开关失败: {e}");
                                    }
                                }
                                let spec = match self.source_kind {
                                    SourceKind::Rtp => SourceSpec::Rtp {
                                        url: self.rtp_url.trim().to_string(),
                                    },
                                    SourceKind::Rtsp => SourceSpec::Rtsp {
                                        url: self.rtsp_url.trim().to_string(),
                                        transport: self.rtsp_transport,
                                        credentials: {
                                            let u = self.rtsp_user.trim().to_string();
                                            let p = self.rtsp_pass.clone();
                                            (!u.is_empty()).then_some((u, p))
                                        },
                                    },
                                    SourceKind::DevHls => SourceSpec::DevHls {
                                        url: self.dev_hls_url.trim().to_string(),
                                    },
                                };
                                self.launch(spec, ui.ctx());
                            }
                            Err(e) => {
                                self.coordinator.error = Some(format!("播放器初始化失败: {e}"));
                            }
                        }
                    }
                });

                let busy = self.coordinator.phase != Phase::Idle
                    && self.coordinator.phase != Phase::Error;
                ui.add_enabled_ui(busy, |ui| {
                    if ui.button("停止").clicked() {
                        self.coordinator.user_stop(&mut self.player);
                    }
                });

                if ui.checkbox(&mut self.force_sw_dec, "强制软解").changed() {
                    if let Some(p) = &mut self.player {
                        if let Err(e) = p.submit(PlayerCommand::HwDec(!self.force_sw_dec)) {
                            tracing::warn!("切换解码模式失败: {e}");
                        }
                    }
                }
            });
        });

        // ---- 底部状态栏 ----
        egui::Panel::bottom("status_bar").show(ui, |ui| {
            ui.separator();
            ui.horizontal(|ui| {
                ui.label(format!("状态: {:?}", self.coordinator.phase));
                ui.separator();
                if let Some(err) = &self.coordinator.error {
                    ui.colored_label(egui::Color32::from_rgb(0xE5, 0x6C, 0x60), err);
                } else {
                    ui.label(&self.coordinator.status);
                }
            });
        });

        // ---- 中央视频区 ----
        let rect = ui.available_rect_before_wrap();
        ui.allocate_rect(rect, egui::Sense::hover());
        ui.painter().rect_filled(rect, 0.0, egui::Color32::BLACK);

        let active = matches!(
            self.coordinator.phase,
            Phase::Loading | Phase::Playing
        );
        if let (Some(cell), Some(waker)) = (self.player_cell, self.waker.clone()) {
            let cb = egui_glow::CallbackFn::new(move |info, painter| {
                // 整体捕获 UiThreadCell：避免精确字段捕获裸指针（编译报 !Send）
                let cell = cell;
                // SAFETY：见 UiThreadCell 文档（eframe glow 回调在 UI 线程执行）
                let player = unsafe { &mut *(cell.0) };
                let gl: &glow::Context = painter.gl();
                // 所有阶段都挂载回调：保证渲染上下文先于 loadfile（vo=libmpv 约束）
                if !player.has_render_ctx() {
                    let glp = gl as *const glow::Context as *mut c_void;
                    if let Err(e) = player.init_gl(wgl_get_proc, glp, waker.clone()) {
                        tracing::error!("mpv 渲染上下文创建失败: {e}");
                        return;
                    }
                }
                if active {
                    let vp = info.viewport_in_pixels();
                    let screen = info.screen_size_px;
                    if let Err(e) = player.draw_video(
                        gl,
                        [
                            vp.left_px as f32,
                            vp.from_bottom_px as f32,
                            vp.width_px.max(1) as f32,
                            vp.height_px.max(1) as f32,
                        ],
                        [screen[0] as f32, screen[1] as f32],
                    ) {
                        tracing::error!("视频渲染失败: {e}");
                    }
                }
            });
            ui.painter().add(egui::PaintCallback {
                rect,
                callback: Arc::new(cb),
            });
        }

        if !active {
            let text = if self.coordinator.phase == Phase::Error {
                "播放错误"
            } else if self.coordinator.phase == Phase::Reconnecting {
                "重连中…"
            } else if matches!(
                self.coordinator.phase,
                Phase::Connecting
                    | Phase::Negotiating
                    | Phase::WaitingForMedia
                    | Phase::ProbingPayload
                    | Phase::WaitingForHls
                    | Phase::Stopping
            ) {
                "处理中…"
            } else {
                "无信号"
            };
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                text,
                egui::TextStyle::Heading.resolve(ui.style()),
                egui::Color32::from_gray(120),
            );
        }
    }

    fn on_exit(&mut self, gl: Option<&glow::Context>) {
        // 释放顺序（PLAN.md §12）：播放器停止与 GL/mpv 释放 → 生产收敛 → 会话/HTTP
        if let Some(p) = &mut self.player {
            let _ = p.submit(PlayerCommand::Stop);
        }
        self.coordinator.shutdown(&mut self.player);
        self.player = None;
        self.player_cell = None;
    }
}
