//! 应用主界面：源配置、状态栏、视频区域。
//!
//! 阶段 1 简化状态机（完整状态机在阶段 2/3 扩展）：
//! Idle → Loading → Playing →（停止/出错）→ Idle/Error。
//!
//! 线程模型（eframe 0.37）：
//! - `App::logic`：每帧事件轮询（含窗口隐藏时）；
//! - `App::ui`：构建 UI 与 PaintCallback；
//! - MpvPlayer 在 UI 线程创建与使用（RenderContext !Send）；
//! - mpv 回调（任意线程）只调 `egui::Context::request_repaint` 唤醒 UI；
//! - GL 全部操作发生在 egui PaintCallback 内（eframe 保证该处 GL current）。

use eframe::egui;
use hls_player::{MpvPlayer, PlayerCommand, PlayerEvent};
use std::ffi::c_void;
use std::sync::Arc;

/// 阶段 1 简化应用状态（完整状态机在阶段 2/3 扩展）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppPhase {
    Idle,
    Loading,
    Playing,
    Error,
}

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

pub struct ZapitApp {
    /// 开发模式 HLS URL（阶段 1 专用；阶段 2 起由 SourceConfig 取代）。
    dev_hls_url: String,
    phase: AppPhase,
    status_line: String,
    error_line: Option<String>,
    /// 强制软件解码（验证回退路径用）。
    force_sw_dec: bool,
    player: Option<MpvPlayer>,
    player_cell: Option<UiThreadCell>,
    waker: Option<Arc<dyn Fn() + Send + Sync>>,
    /// 开发模式：ZAPIT_AUTOPLAY 指定的 HLS URL，首次 ui() 时自动加载（阶段 1 验证用）。
    pending_autoplay: Option<String>,
    /// 待加载 URL：等渲染上下文就绪（has_render_ctx）后才提交 loadfile。
    /// vo=libmpv 要求 mpv_render_context_create 先于媒体加载，否则 vo 初始化失败。
    pending_load: Option<String>,
    /// 上次刷新媒体摘要的时刻（egui 时间，秒）。
    last_media_info_at: f64,
}

impl ZapitApp {
    pub fn new(_cc: &eframe::CreationContext<'_>) -> Self {
        // 开发模式自动播放（仅 http://；阶段 1 垂直验证用，阶段 2 移除）
        let pending_autoplay = std::env::var("ZAPIT_AUTOPLAY")
            .ok()
            .filter(|u| u.starts_with("http://"));
        if pending_autoplay.is_some() {
            tracing::info!("开发模式自动播放已启用 (URL 见环境变量，不记录到日志)");
        }
        // 开发模式强制软解（ZAPIT_FORCE_SW=1；验证软解回退路径）
        let force_sw_dec = std::env::var("ZAPIT_FORCE_SW").as_deref() == Ok("1");
        if force_sw_dec {
            tracing::info!("开发模式强制软件解码已启用");
        }
        Self {
            dev_hls_url: String::new(),
            phase: AppPhase::Idle,
            status_line: "空闲 (阶段 1 垂直验证壳)".to_string(),
            error_line: None,
            force_sw_dec,
            player: None,
            player_cell: None,
            waker: None,
            pending_autoplay,
            pending_load: None,
            last_media_info_at: 0.0,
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

    fn stop_player(&mut self) {
        if let Some(p) = &mut self.player {
            if let Err(e) = p.submit(PlayerCommand::Stop) {
                tracing::warn!("停止命令提交失败: {e}");
            }
        }
        self.phase = AppPhase::Idle;
        self.error_line = None;
        self.status_line = "已停止".into();
    }

    fn poll_player(&mut self) {
        let Some(p) = &mut self.player else {
            return;
        };
        // 先取出事件与渲染错误，结束可变借用后再处理（处理中需只读访问 player）
        let events: Vec<PlayerEvent> = p.poll_events();
        let render_err = p.take_render_error();

        for ev in events {
            match ev {
                PlayerEvent::Started => {
                    self.phase = AppPhase::Playing;
                    // 记录媒体信息（验证证据：编码与解码方式）
                    if let Some(p) = self.player.as_ref() {
                        let (video, audio, hwdec) = p.media_info();
                        tracing::info!(
                            "媒体就绪: video-codec={:?}, audio-codec={:?}, hwdec-current={:?}",
                            video,
                            audio,
                            hwdec
                        );
                        self.status_line = format!(
                            "播放中: {} / {} / 解码={}",
                            video.as_deref().unwrap_or("?"),
                            audio.as_deref().unwrap_or("?"),
                            hwdec.as_deref().unwrap_or("?")
                        );
                    } else {
                        self.status_line = "播放中".into();
                    }
                }
                PlayerEvent::Ended => {
                    if matches!(self.phase, AppPhase::Loading | AppPhase::Playing) {
                        self.phase = AppPhase::Idle;
                        self.status_line = "播放结束".into();
                    }
                }
                PlayerEvent::Error(msg) => {
                    self.phase = AppPhase::Error;
                    self.error_line = Some(msg);
                }
                PlayerEvent::SoftwareDecodeFallback(v) => {
                    self.status_line = format!("解码回退: 软件解码 (hwdec={v})");
                    tracing::info!("硬件解码回退到软件解码 (hwdec-current={v})");
                }
            }
        }
        if let Some(err) = render_err {
            self.phase = AppPhase::Error;
            self.error_line = Some(err);
        }
    }
}

impl eframe::App for ZapitApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_player();
        // 渲染上下文就绪后才提交加载（vo=libmpv 约束：render context 必须先于 loadfile）
        if let Some(url) = self.pending_load.take() {
            let render_ready = self
                .player
                .as_ref()
                .is_some_and(|p| p.has_render_ctx());
            if render_ready {
                match self
                    .player
                    .as_mut()
                    .map(|p| p.submit(PlayerCommand::Load { url }))
                {
                    Some(Ok(())) => {
                        self.phase = AppPhase::Loading;
                        self.status_line = "加载中...".into();
                    }
                    Some(Err(e)) => {
                        self.phase = AppPhase::Error;
                        self.error_line = Some(format!("加载失败: {e} (URL 已省略)"));
                    }
                    None => tracing::error!("加载时播放器实例缺失 (逻辑不可达)"),
                }
            } else {
                self.pending_load = Some(url); // 尚未就绪，下一帧重试
            }
        }
        // FileLoaded 时编码信息尚未就绪：播放中每秒刷新一次媒体摘要
        if self.phase == AppPhase::Playing {
            let now = ctx.input(|i| i.time);
            if now - self.last_media_info_at >= 1.0 {
                self.last_media_info_at = now;
                if let Some(p) = self.player.as_ref() {
                    let (video, audio, hwdec) = p.media_info();
                    if video.is_some() {
                        tracing::info!(
                            "媒体信息: video-codec={:?}, audio-codec={:?}, hwdec-current={:?}",
                            video,
                            audio,
                            hwdec
                        );
                        self.status_line = format!(
                            "播放中: {} / {} / 解码={}",
                            video.as_deref().unwrap_or("?"),
                            audio.as_deref().unwrap_or("?"),
                            hwdec.as_deref().unwrap_or("?")
                        );
                    }
                }
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // 开发模式：自动播放仅创建播放器实例；实际加载在 logic() 中等渲染上下文就绪
        if self.pending_autoplay.is_some() && self.player.is_none() {
            let url = self.pending_autoplay.take();
            if let Err(e) = self.ensure_player(ui.ctx()) {
                self.phase = AppPhase::Error;
                self.error_line = Some(format!("自动播放初始化失败: {e}"));
            } else {
                self.pending_load = url;
            }
        }

        // ---- 顶部控制条 ----
        egui::Panel::top("control_bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label("HLS URL (开发模式):");
                ui.add(
                    egui::TextEdit::singleline(&mut self.dev_hls_url)
                        .hint_text("http://127.0.0.1:PORT/token/index.m3u8")
                        .desired_width(420.0),
                );

                let can_start = matches!(self.phase, AppPhase::Idle | AppPhase::Error)
                    && self.dev_hls_url.trim().starts_with("http://");
                ui.add_enabled_ui(can_start, |ui| {
                    if ui.button("播放").clicked() {
                        match self.ensure_player(ui.ctx()) {
                            Ok(()) => {
                                // 同步软解开关（属性设置，可立即提交）；
                                // loadfile 延迟到 logic() 中渲染上下文就绪后提交
                                if let Some(p) = &mut self.player {
                                    if let Err(e) =
                                        p.submit(PlayerCommand::HwDec(!self.force_sw_dec))
                                    {
                                        tracing::warn!("同步解码开关失败: {e}");
                                    }
                                }
                                let url = self.dev_hls_url.trim().to_string();
                                self.pending_load = Some(url);
                                self.phase = AppPhase::Loading;
                                self.error_line = None;
                                self.status_line = "准备渲染上下文...".into();
                            }
                            Err(e) => {
                                self.phase = AppPhase::Error;
                                self.error_line = Some(format!("播放器初始化失败: {e}"));
                            }
                        }
                    }
                });

                let can_stop = matches!(self.phase, AppPhase::Loading | AppPhase::Playing);
                ui.add_enabled_ui(can_stop, |ui| {
                    if ui.button("停止").clicked() {
                        self.stop_player();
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
                let phase_text = match self.phase {
                    AppPhase::Idle => "Idle",
                    AppPhase::Loading => "Loading",
                    AppPhase::Playing => "Playing",
                    AppPhase::Error => "Error",
                };
                ui.label(format!("状态: {phase_text}"));
                ui.separator();
                if let Some(err) = &self.error_line {
                    ui.colored_label(egui::Color32::from_rgb(0xE5, 0x6C, 0x60), err);
                } else {
                    ui.label(&self.status_line);
                }
            });
        });

        // ---- 中央视频区（面板之后的剩余空间）----
        let rect = ui.available_rect_before_wrap();
        ui.allocate_rect(rect, egui::Sense::hover());
        ui.painter().rect_filled(rect, 0.0, egui::Color32::BLACK);

        let active = matches!(self.phase, AppPhase::Loading | AppPhase::Playing);
        if let (Some(cell), Some(waker)) = (self.player_cell, self.waker.clone()) {
            let cb = egui_glow::CallbackFn::new(move |info, painter| {
                // 整体捕获 UiThreadCell：若直接用 cell.0，精确字段捕获会绕过
                // Send/Sync 包装，把裸指针本身捕获进闭包（编译报 !Send）。
                let cell = cell;
                // SAFETY：见 UiThreadCell 文档（eframe glow 回调在 UI 线程执行）。
                let player = unsafe { &mut *(cell.0) };
                let gl: &glow::Context = painter.gl();
                // 所有阶段都挂载回调：保证渲染上下文在首次绘制时即创建，
                // 先于 loadfile（vo=libmpv 的硬性要求）。
                if !player.has_render_ctx() {
                    let glp = gl as *const glow::Context as *mut c_void;
                    if let Err(e) = player.init_gl(wgl_get_proc, glp, waker.clone()) {
                        tracing::error!("mpv 渲染上下文创建失败: {e}");
                        return;
                    }
                }
                if active {
                    // 回调 rect 即视频区域；from_bottom_px 直接是 GL 视口 y。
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
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                if matches!(self.phase, AppPhase::Error) {
                    "播放错误"
                } else {
                    "无信号"
                },
                egui::TextStyle::Heading.resolve(ui.style()),
                egui::Color32::from_gray(120),
            );
        }
    }

    fn on_exit(&mut self, gl: Option<&glow::Context>) {
        // 释放顺序：GL 对象 → 渲染上下文 → mpv（见 MpvPlayer::dispose）。
        if let Some(p) = &mut self.player {
            p.dispose(gl);
        }
        self.player = None;
        self.player_cell = None;
    }
}
