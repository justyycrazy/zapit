//! 应用主界面：IPTV 频道列表、播放状态机与 OpenGL 视频区域。
//!
//! 线程模型：
//! - 协调器/播放器在 UI 线程创建与使用（RenderContext !Send）；
//! - media-core 生产事件经通道在 logic() 轮询；
//! - mpv 回调（任意线程）只调 `egui::Context::request_repaint`；
//! - GL 全部操作发生在 egui PaintCallback 内（eframe 保证该处 GL current）。

use eframe::egui;
use hls_player::{MpvPlayer, PlayerCommand};
use media_core::config::TransportMode;
use rfd::FileDialog;
use serde::{Deserialize, Serialize};
use std::ffi::c_void;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows_egui::catalog::{ChannelCatalog, ChannelIndex};
use windows_egui::playback::{Coordinator, Phase, SourceSpec};
use windows_egui::user_error::UserError;

use crate::sonar;
use crate::theme;

const STORAGE_KEY: &str = "zapit.catalog.v1";

/// 窗口尺寸下限（逻辑像素），也是首次启动的窗口尺寸（无存盘几何时）。
/// 侧栏 252 + 状态栏 38 之外才是视频区，低于此值布局退化。
pub const MIN_WINDOW_SIZE: [f32; 2] = [720.0, 480.0];

/// 窗口客户区是否小于布局下限（留 0.5 逻辑像素余量给 DPI 取整）。
fn window_is_undersized(inner: egui::Rect) -> bool {
    inner.width() < MIN_WINDOW_SIZE[0] - 0.5 || inner.height() < MIN_WINDOW_SIZE[1] - 0.5
}

/// 窗口尺寸下限的两道检查。
///
/// 拖拽调整由 winit 的最小尺寸约束保证；但 eframe 从 app.ron 还原的几何不受
/// 该约束——上次在最小化状态退出时，egui-winit 0.37 存下的是最小化窗口的
/// 退化尺寸（64×64 @ 原点），下次启动视频矩形为空，渲染上下文建不出来，
/// 播放永远停在等待。因此打开时与尺寸变化时各检查一次，不足则抬到下限。
#[derive(Default)]
struct RenderBackoff {
    retry_after: Option<Instant>,
    error_active: bool,
}

impl RenderBackoff {
    fn permits_retry(&self) -> bool {
        self.retry_after.is_none_or(|until| Instant::now() >= until)
    }

    fn mark_failure(&mut self) -> bool {
        let first = !self.error_active;
        self.error_active = true;
        self.retry_after = Some(Instant::now() + Duration::from_secs(5));
        first
    }

    fn mark_success(&mut self) {
        self.retry_after = None;
        self.error_active = false;
    }
}

#[derive(Default)]
struct WindowSizeGuard {
    /// 上一帧的窗口客户区；None 表示尚未上报。
    last_inner: Option<egui::Rect>,
}

impl WindowSizeGuard {
    fn on_frame(&mut self, ctx: &egui::Context) {
        let (inner, minimized) = ctx.input(|i| (i.viewport().inner_rect, i.viewport().minimized));
        // 最小化时上报的是退化尺寸，不算数
        if minimized == Some(true) {
            return;
        }
        let Some(inner) = inner else {
            return;
        };
        // 尺寸没变就不重复检查，也避免平台拒绝调整时逐帧重发
        if self.last_inner == Some(inner) {
            return;
        }
        self.last_inner = Some(inner);
        if window_is_undersized(inner) {
            diagnostics::diag_info!("窗口尺寸小于布局下限，调整为下限");
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(MIN_WINDOW_SIZE.into()));
        }
    }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceKind {
    Rtp,
    Rtsp,
    DevHls,
}

fn dev_hls_enabled(debug_build: bool, diagnostics_enabled: bool) -> bool {
    debug_build || diagnostics_enabled
}

fn dev_hls_available() -> bool {
    dev_hls_enabled(cfg!(debug_assertions), diagnostics::enabled())
}

fn manual_field_label(ui: &mut egui::Ui, text: &str) {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(64.0, 20.0), egui::Sense::hover());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, ui.is_enabled(), text));
    ui.painter().text(
        rect.right_center(),
        egui::Align2::RIGHT_CENTER,
        text,
        egui::TextStyle::Body.resolve(ui.style()),
        ui.visuals().text_color(),
    );
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PersistedState {
    version: u32,
    catalog: ChannelCatalog,
    sidebar_visible: bool,
    expanded_groups: Vec<bool>,
}

#[derive(Serialize)]
struct PersistedStateRef<'a> {
    version: u32,
    catalog: &'a ChannelCatalog,
    sidebar_visible: bool,
    expanded_groups: &'a [bool],
}

struct RestoredState {
    catalog: ChannelCatalog,
    sidebar_visible: bool,
    expanded_groups: Vec<bool>,
}

impl RestoredState {
    fn empty() -> Self {
        Self {
            catalog: ChannelCatalog::empty(),
            sidebar_visible: true,
            expanded_groups: Vec::new(),
        }
    }
}

pub struct ZapitApp {
    source_kind: SourceKind,
    rtp_url: String,
    rtsp_url: String,
    rtsp_transport: TransportMode,
    rtsp_user: String,
    rtsp_pass: String,
    dev_hls_url: String,
    force_sw_dec: bool,
    player: Option<MpvPlayer>,
    player_cell: Option<UiThreadCell>,
    waker: Option<Arc<dyn Fn() + Send + Sync>>,
    coordinator: Coordinator,
    pending_autostart: Option<SourceSpec>,
    last_media_diag: Instant,
    media_overlay: hls_player::MediaInfo,
    render_backoff: Arc<std::sync::Mutex<RenderBackoff>>,
    catalog: ChannelCatalog,
    sidebar_visible: bool,
    expanded_groups: Vec<bool>,
    active_channel: Option<(ChannelIndex, usize)>,
    manual_mode: bool,
    show_manual: bool,
    pending_import: Option<ChannelCatalog>,
    import_error: Option<String>,
    window_size: WindowSizeGuard,
}

impl ZapitApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme::apply(&cc.egui_ctx);
        let (restored, restore_error) = restore_state(cc.storage);

        let auto_rtp = std::env::var("ZAPIT_RTP")
            .ok()
            .filter(|u| u.starts_with("rtp://"));
        let auto_rtsp = std::env::var("ZAPIT_RTSP")
            .ok()
            .filter(|u| u.starts_with("rtsp://"));
        let auto_hls = std::env::var("ZAPIT_AUTOPLAY")
            .ok()
            .filter(|u| u.starts_with("http://"))
            .filter(|_| dev_hls_available());
        let rtsp_transport = match std::env::var("ZAPIT_RTSP_TRANSPORT").as_deref() {
            Ok("tcp") | Ok("Tcp") | Ok("TCP") => TransportMode::Tcp,
            Ok("udp") | Ok("Udp") | Ok("UDP") => TransportMode::Udp,
            _ => TransportMode::Auto,
        };
        let force_sw_dec = std::env::var("ZAPIT_FORCE_SW").as_deref() == Ok("1");
        if auto_rtp.is_some() {
            diagnostics::diag_info!("调试模式: 自动启动 RTP 业务链 (URL 见环境变量, 不入日志)");
        }
        if auto_rtsp.is_some() {
            diagnostics::diag_info!("调试模式: 自动启动 RTSP 业务链 (URL 见环境变量, 不入日志)");
        }
        if auto_hls.is_some() {
            diagnostics::diag_info!("调试模式: 自动播放 HLS (URL 见环境变量, 不入日志)");
        }
        if force_sw_dec {
            diagnostics::diag_info!("调试模式: 强制软件解码");
        }

        let pending_autostart = if let Some(url) = &auto_rtp {
            Some(SourceSpec::Rtp { url: url.clone() })
        } else if let Some(url) = &auto_rtsp {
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
        let source_kind = match &pending_autostart {
            Some(SourceSpec::Rtsp { .. }) => SourceKind::Rtsp,
            Some(SourceSpec::DevHls { .. }) => SourceKind::DevHls,
            _ => SourceKind::Rtp,
        };

        Self {
            source_kind,
            rtp_url: auto_rtp.unwrap_or_default(),
            rtsp_url: auto_rtsp.unwrap_or_default(),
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
            media_overlay: hls_player::MediaInfo::default(),
            render_backoff: Arc::new(std::sync::Mutex::new(RenderBackoff::default())),
            catalog: restored.catalog,
            sidebar_visible: restored.sidebar_visible,
            expanded_groups: restored.expanded_groups,
            active_channel: None,
            manual_mode: false,
            show_manual: false,
            pending_import: None,
            import_error: restore_error,
            window_size: WindowSizeGuard::default(),
        }
    }

    fn ensure_player(&mut self, ctx: &egui::Context) -> Result<(), UserError> {
        if self.player.is_some() {
            return Ok(());
        }
        let ui_ctx = ctx.clone();
        let waker: Arc<dyn Fn() + Send + Sync> = Arc::new(move || ui_ctx.request_repaint());
        let mut player = MpvPlayer::new(waker.clone()).map_err(UserError::from)?;
        player
            .submit(PlayerCommand::HwDec(!self.force_sw_dec))
            .map_err(UserError::from)?;
        self.player = Some(player);
        if let Some(p) = self.player.as_mut() {
            self.player_cell = Some(UiThreadCell(p as *mut MpvPlayer));
        }
        self.waker = Some(waker);
        Ok(())
    }

    fn launch(&mut self, spec: SourceSpec, ctx: &egui::Context) -> bool {
        self.media_overlay = hls_player::MediaInfo::default();
        self.last_media_diag = Instant::now() - Duration::from_secs(5);
        self.render_backoff
            .lock()
            .expect("渲染退避锁")
            .mark_success();
        if let Err(e) = self.ensure_player(ctx) {
            self.coordinator.error = Some(e);
            return false;
        }
        if let Some(p) = &mut self.player
            && let Err(e) = p.submit(PlayerCommand::HwDec(!self.force_sw_dec))
        {
            diagnostics::diag_warn!("同步解码开关失败: {e}");
        }
        if let Err(e) = self.coordinator.request_play(spec, &mut self.player) {
            self.coordinator.error = Some(e);
            return false;
        }
        true
    }

    fn play_channel(&mut self, index: ChannelIndex, ctx: &egui::Context) {
        let Some(channel) = self.catalog.channel(index) else {
            return;
        };
        let source_index = channel.selected_source();
        if self.active_channel == Some((index, source_index))
            && !matches!(self.coordinator.phase, Phase::Idle | Phase::Error)
        {
            return;
        }
        let Some(spec) = self.catalog.selected_spec(index) else {
            return;
        };
        self.active_channel = Some((index, source_index));
        self.manual_mode = false;
        self.launch(spec, ctx);
    }

    fn apply_decoder_preference(&mut self) {
        if let Some(p) = &mut self.player
            && let Err(e) = p.submit(PlayerCommand::HwDec(!self.force_sw_dec))
        {
            diagnostics::diag_warn!("切换解码模式失败: {e}");
        }
    }

    fn choose_import(&mut self) {
        let Some(path) = FileDialog::new()
            .add_filter("JSON 频道列表", &["json"])
            .pick_file()
        else {
            return;
        };
        match std::fs::read_to_string(path) {
            Ok(input) => match ChannelCatalog::from_json(&input) {
                Ok(catalog) => {
                    self.pending_import = Some(catalog);
                    self.import_error = None;
                }
                Err(e) => self.import_error = Some(e.to_string()),
            },
            Err(_) => {
                self.import_error = Some("无法读取文件，请选择有效的 UTF-8 JSON 文件。".into());
            }
        }
    }

    fn replace_catalog(&mut self, catalog: ChannelCatalog) {
        self.coordinator.user_stop(&mut self.player);
        self.expanded_groups = (0..catalog.groups().len()).map(|i| i == 0).collect();
        self.catalog = catalog;
        self.active_channel = None;
        self.manual_mode = false;
        self.show_manual = false;
        self.import_error = None;
    }

    fn manual_spec(&self) -> SourceSpec {
        match self.source_kind {
            SourceKind::Rtp => SourceSpec::Rtp {
                url: self.rtp_url.trim().to_owned(),
            },
            SourceKind::Rtsp => {
                let username = self.rtsp_user.trim().to_owned();
                SourceSpec::Rtsp {
                    url: self.rtsp_url.trim().to_owned(),
                    transport: self.rtsp_transport,
                    credentials: (!username.is_empty())
                        .then_some((username, self.rtsp_pass.clone())),
                }
            }
            SourceKind::DevHls => SourceSpec::DevHls {
                url: self.dev_hls_url.trim().to_owned(),
            },
        }
    }

    fn manual_url_ok(&self) -> bool {
        match self.source_kind {
            SourceKind::Rtp => self.rtp_url.trim().starts_with("rtp://"),
            SourceKind::Rtsp => self.rtsp_url.trim().starts_with("rtsp://"),
            SourceKind::DevHls => self.dev_hls_url.trim().starts_with("http://"),
        }
    }

    fn show_sidebar(&mut self, root: &mut egui::Ui) {
        let ctx = root.ctx().clone();
        egui::Panel::left("channel_sidebar")
            .exact_size(252.0)
            .resizable(false)
            .frame(egui::Frame::default().fill(theme::PANEL_BG))
            .show(root, |ui| {
                let full_rect = ui.available_rect_before_wrap();
                ui.take_available_space();
                let footer_rect = egui::Rect::from_min_max(
                    egui::pos2(full_rect.left(), full_rect.bottom() - 52.0),
                    full_rect.max,
                );
                let content_rect = egui::Rect::from_min_max(
                    full_rect.min,
                    egui::pos2(full_rect.right(), footer_rect.top()),
                );
                let mut content_ui = ui.new_child(egui::UiBuilder::new().max_rect(content_rect));
                egui::Frame::default()
                    .fill(theme::PANEL_BG)
                    .inner_margin(egui::Margin::symmetric(16, 10))
                    .show(&mut content_ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("频道列表").size(20.0).strong());
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .add_sized([56.0, 32.0], theme::action_button("导入"))
                                        .clicked()
                                    {
                                        self.choose_import();
                                    }
                                },
                            );
                        });
                        ui.add_space(12.0);
                        if self.catalog.is_empty() {
                            ui.label(egui::RichText::new("频道列表为空").color(theme::MUTED));
                            return;
                        }

                        let mut play_request = None;
                        let mut source_request = None;
                        egui::ScrollArea::vertical()
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 3.0;
                                for (group_index, group) in self.catalog.groups().iter().enumerate()
                                {
                                    let expanded = self
                                        .expanded_groups
                                        .get_mut(group_index)
                                        .expect("分组状态与频道组数量不一致");
                                    let arrow = if *expanded { "▾" } else { "▸" };
                                    let group_response = ui.add(
                                        egui::Button::new("")
                                            .frame(false)
                                            .min_size(egui::vec2(ui.available_width(), 30.0)),
                                    );
                                    let group_rect = group_response.rect;
                                    ui.painter().text(
                                        group_rect.left_center(),
                                        egui::Align2::LEFT_CENTER,
                                        arrow,
                                        egui::FontId::monospace(10.0),
                                        theme::DIM,
                                    );
                                    ui.painter().text(
                                        group_rect.left_center() + egui::vec2(16.0, 0.0),
                                        egui::Align2::LEFT_CENTER,
                                        "#",
                                        egui::FontId::monospace(10.0),
                                        theme::DIM,
                                    );
                                    ui.painter().text(
                                        group_rect.left_center() + egui::vec2(26.0, 0.0),
                                        egui::Align2::LEFT_CENTER,
                                        group.name(),
                                        egui::FontId::proportional(13.0),
                                        theme::MUTED,
                                    );
                                    if group_response.clicked() {
                                        *expanded = !*expanded;
                                    }
                                    if !*expanded {
                                        continue;
                                    }
                                    ui.add_space(2.0);
                                    for (channel_index, channel) in
                                        group.channels().iter().enumerate()
                                    {
                                        let index = ChannelIndex::new(group_index, channel_index);
                                        let selected = self
                                            .active_channel
                                            .is_some_and(|(active, _)| active == index);
                                        let Some(channel_number) =
                                            self.catalog.channel_number(index)
                                        else {
                                            continue;
                                        };
                                        let channel_label =
                                            format!("{channel_number:03}  {}", channel.name());
                                        let text = if selected {
                                            egui::RichText::new(channel_label).strong()
                                        } else {
                                            egui::RichText::new(channel_label)
                                        };
                                        let response = ui.add(
                                            egui::Button::selectable(selected, text)
                                                .truncate()
                                                .corner_radius(egui::CornerRadius::same(1))
                                                .min_size(egui::vec2(ui.available_width(), 42.0)),
                                        );
                                        if selected {
                                            let rail = egui::Rect::from_min_size(
                                                response.rect.min + egui::vec2(1.0, 5.0),
                                                egui::vec2(2.0, response.rect.height() - 10.0),
                                            );
                                            ui.painter().rect_filled(rail, 0.0, theme::ACCENT);
                                        }
                                        if response.clicked() {
                                            play_request = Some(index);
                                        }
                                        let response = response.on_hover_text(channel.name());
                                        response.context_menu(|ui| {
                                            ui.label(
                                                egui::RichText::new("选择播放源")
                                                    .color(theme::MUTED),
                                            );
                                            ui.separator();
                                            egui::ScrollArea::vertical().max_height(280.0).show(
                                                ui,
                                                |ui| {
                                                    for (source_index, source) in
                                                        channel.sources().iter().enumerate()
                                                    {
                                                        let selected_source = channel
                                                            .selected_source()
                                                            == source_index;
                                                        let mark = if selected_source {
                                                            "✓"
                                                        } else {
                                                            " "
                                                        };
                                                        if ui
                                                            .add(egui::Button::selectable(
                                                                selected_source,
                                                                format!(
                                                                    "{mark}  {}    {}",
                                                                    source.name(),
                                                                    source.protocol()
                                                                ),
                                                            ))
                                                            .clicked()
                                                        {
                                                            source_request =
                                                                Some((index, source_index));
                                                            ui.close();
                                                        }
                                                    }
                                                },
                                            );
                                        });
                                    }
                                    ui.add_space(8.0);
                                }
                            });

                        if let Some((index, source_index)) = source_request {
                            if let Err(e) = self.catalog.select_source(index, source_index) {
                                self.import_error = Some(e.to_string());
                            } else {
                                self.play_channel(index, &ctx);
                            }
                        } else if let Some(index) = play_request {
                            self.play_channel(index, &ctx);
                        }
                    });

                let response = ui.put(footer_rect, theme::action_button("手动播放"));
                if response.clicked() {
                    self.show_manual = true;
                }
            });
    }

    fn show_bottom_bar(&mut self, root: &mut egui::Ui) {
        egui::Panel::bottom("status_bar")
            .exact_size(38.0)
            .resizable(false)
            .frame(
                egui::Frame::default()
                    .fill(theme::PANEL_BG)
                    .inner_margin(egui::Margin {
                        left: 16,
                        right: 4,
                        top: 4,
                        bottom: 4,
                    }),
            )
            .show(root, |ui| {
                ui.horizontal(|ui| {
                    let busy = !matches!(self.coordinator.phase, Phase::Idle | Phase::Error);
                    let stop_width = if busy { 72.0 } else { 0.0 };
                    let has_error = self.coordinator.error.is_some();
                    let status_color = if has_error {
                        theme::ERROR
                    } else if self.coordinator.phase == Phase::Playing {
                        theme::ACCENT
                    } else {
                        theme::MUTED
                    };
                    let phase_text = self.phase_label();
                    let phase_font = egui::TextStyle::Small.resolve(ui.style());
                    let phase_text_width = ui
                        .painter()
                        .layout_no_wrap(phase_text.to_owned(), phase_font, status_color)
                        .size()
                        .x;
                    let phase_width = 24.0 + phase_text_width;
                    let right_width = stop_width + 120.0 + phase_width;
                    let status_width = (ui.available_width() - right_width).max(120.0);
                    let (status_rect, _) = ui
                        .allocate_exact_size(egui::vec2(status_width, 28.0), egui::Sense::hover());
                    let mut status_ui = ui.new_child(egui::UiBuilder::new().max_rect(status_rect));
                    status_ui.horizontal(|ui| {
                        let (fold_icon, tooltip) = if self.sidebar_visible {
                            ("⟨", "收起左侧栏")
                        } else {
                            ("⟩", "展开左侧栏")
                        };
                        if ui
                            .add(
                                egui::Button::new(
                                    egui::RichText::new(fold_icon).color(theme::MUTED),
                                )
                                .frame(false)
                                .min_size(egui::vec2(22.0, 24.0)),
                            )
                            .on_hover_text(tooltip)
                            .clicked()
                        {
                            self.sidebar_visible = !self.sidebar_visible;
                        }
                        ui.add_space(2.0);
                    });
                    ui.allocate_ui_with_layout(
                        egui::vec2(right_width, 28.0),
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            let status_detail = self
                                .coordinator
                                .error
                                .map(|error| error.to_string())
                                .unwrap_or_else(|| self.coordinator.status.clone());
                            let phase_response = ui.allocate_ui_with_layout(
                                egui::vec2(phase_width, 28.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    let (dot_rect, _) = ui.allocate_exact_size(
                                        egui::vec2(8.0, 8.0),
                                        egui::Sense::hover(),
                                    );
                                    ui.painter().circle_filled(
                                        dot_rect.center(),
                                        3.0,
                                        status_color,
                                    );
                                    ui.label(
                                        egui::RichText::new(phase_text).small().color(status_color),
                                    );
                                },
                            );
                            phase_response.response.on_hover_text(status_detail);
                            ui.separator();
                            if ui
                                .checkbox(&mut self.force_sw_dec, "强制软件解码")
                                .changed()
                            {
                                self.apply_decoder_preference();
                            }
                            if busy && ui.button("停止").clicked() {
                                self.coordinator.user_stop(&mut self.player);
                            }
                        },
                    );
                });
            });
    }

    fn phase_label(&self) -> &'static str {
        if self.coordinator.error.is_some() && self.coordinator.phase == Phase::Idle {
            return "播放错误";
        }
        match self.coordinator.phase {
            Phase::Idle => "就绪",
            Phase::Connecting | Phase::Negotiating => "正在连接",
            Phase::WaitingForMedia => "等待数据",
            Phase::ProbingPayload => "识别格式",
            Phase::WaitingForHls => "准备播放",
            Phase::Loading => "等待画面",
            Phase::Playing => "正在播放",
            Phase::Stopping if self.coordinator.has_pending_play() => "正在换台",
            Phase::Stopping => "正在停止",
            Phase::Reconnecting => "正在重连",
            Phase::Error => "播放错误",
        }
    }

    fn show_video(&mut self, root: &mut egui::Ui) {
        let rect = root.available_rect_before_wrap();
        root.allocate_rect(rect, egui::Sense::hover());
        root.painter().rect_filled(rect, 0.0, egui::Color32::BLACK);
        if self.coordinator.phase != Phase::Playing {
            sonar::paint_background(root, rect);
        }

        let active = matches!(self.coordinator.phase, Phase::Loading | Phase::Playing);
        if let (Some(cell), Some(waker)) = (self.player_cell, self.waker.clone()) {
            let render_backoff = Arc::clone(&self.render_backoff);
            let cb = egui_glow::CallbackFn::new(move |info, painter| {
                let cell = cell;
                // SAFETY：见 UiThreadCell 文档（eframe glow 回调在 UI 线程执行）
                let player = unsafe { &mut *(cell.0) };
                let gl: &glow::Context = painter.gl();
                let can_retry = render_backoff.lock().expect("渲染退避锁").permits_retry();
                // 所有阶段都挂载回调：保证渲染上下文先于 loadfile（vo=libmpv 约束）
                if !player.has_render_ctx() && can_retry {
                    let glp = gl as *const glow::Context as *mut c_void;
                    match player.init_gl(wgl_get_proc, glp, waker.clone()) {
                        Ok(()) => render_backoff.lock().expect("渲染退避锁").mark_success(),
                        Err(error) => {
                            let first = render_backoff.lock().expect("渲染退避锁").mark_failure();
                            if first {
                                diagnostics::diag_error!("mpv 渲染上下文创建失败: {error}");
                            }
                            return;
                        }
                    }
                }
                let can_draw = render_backoff.lock().expect("渲染退避锁").permits_retry();
                if active && can_draw {
                    let vp = info.viewport_in_pixels();
                    let screen = info.screen_size_px;
                    match player.draw_video(
                        gl,
                        [
                            vp.left_px as f32,
                            vp.from_bottom_px as f32,
                            vp.width_px.max(1) as f32,
                            vp.height_px.max(1) as f32,
                        ],
                        [screen[0] as f32, screen[1] as f32],
                    ) {
                        Ok(()) => render_backoff.lock().expect("渲染退避锁").mark_success(),
                        Err(error) => {
                            let first = render_backoff.lock().expect("渲染退避锁").mark_failure();
                            if first {
                                diagnostics::diag_error!("视频渲染失败: {error}");
                            }
                        }
                    }
                }
            });
            root.painter().add(egui::PaintCallback {
                rect,
                callback: Arc::new(cb),
            });
        }

        if self.active_channel.is_some() || self.manual_mode {
            let (channel_number, channel_name, source_index) =
                if let Some((index, source_index)) = self.active_channel {
                    let number = self.catalog.channel_number(index);
                    let name = self.catalog.channel(index).map_or_else(
                        || "未知频道".to_owned(),
                        |channel| channel.name().to_owned(),
                    );
                    (number, name, source_index)
                } else {
                    (None, "手动播放".to_owned(), 0)
                };
            let protocol = match self.coordinator.current_spec() {
                Some(SourceSpec::Rtp { .. }) => "RTP",
                Some(SourceSpec::Rtsp { .. }) => "RTSP",
                Some(SourceSpec::DevHls { .. }) => "HLS",
                None => "--",
            };
            let media =
                (self.coordinator.phase == Phase::Playing).then(|| self.media_overlay.clone());
            sonar::paint_overlay(
                root,
                rect,
                sonar::OverlayContent {
                    channel_number,
                    channel_name: &channel_name,
                    protocol,
                    source_index,
                    media,
                    phase: self.coordinator.phase,
                    has_error: self.coordinator.error.is_some(),
                },
            );
        }

        let show_empty = self.coordinator.phase == Phase::Idle
            && self.active_channel.is_none()
            && !self.manual_mode
            && self.catalog.is_empty();
        if show_empty {
            let empty_rect = egui::Rect::from_center_size(
                rect.center(),
                egui::vec2(rect.width().min(400.0), 190.0),
            );
            root.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(empty_rect)
                    .layout(egui::Layout::top_down(egui::Align::Center)),
                |ui| {
                    ui.add_space(12.0);
                    ui.label(egui::RichText::new("开始观看").size(24.0).strong());
                    ui.add_space(8.0);
                    ui.label(egui::RichText::new("导入频道，或手动播放一个源").color(theme::MUTED));
                    ui.add_space(20.0);
                    if ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new("导入频道").color(theme::WINDOW_BG),
                            )
                            .fill(theme::ACCENT)
                            .min_size(egui::vec2(132.0, 34.0)),
                        )
                        .clicked()
                    {
                        self.choose_import();
                    }
                    ui.add_space(4.0);
                    if ui.add(egui::Button::new("手动播放").frame(false)).clicked() {
                        self.show_manual = true;
                    }
                },
            );
            return;
        }

        if self.coordinator.phase != Phase::Playing {
            let text = if self.coordinator.error.is_some() || self.coordinator.phase == Phase::Error
            {
                "播放失败"
            } else {
                match self.coordinator.phase {
                    Phase::Reconnecting => "信号中断，正在重连",
                    Phase::Loading => "正在等待画面",
                    Phase::Stopping if self.coordinator.has_pending_play() => "正在切换频道",
                    Phase::Stopping => "正在停止",
                    Phase::Idle if self.active_channel.is_some() || self.manual_mode => "已停止",
                    Phase::Idle if self.sidebar_visible => "从左侧栏选择一个频道",
                    Phase::Idle => "打开左侧栏，选择一个频道",
                    Phase::Error | Phase::Playing => "",
                    _ => "正在建立连接",
                }
            };
            root.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                text,
                egui::FontId::proportional(16.0),
                theme::MUTED,
            );
        }
    }

    fn show_manual_dialog(&mut self, ctx: &egui::Context) {
        if !self.show_manual {
            return;
        }
        let mut cancel = false;
        let mut requested = None;
        let body_height = 240.0;
        egui::Modal::new(egui::Id::unique("manual_play"))
            .frame(theme::modal_frame())
            .show(ctx, |ui| {
                ui.set_min_width(560.0);
                ui.set_max_width(560.0);
                ui.set_min_height(380.0);
                ui.set_max_height(380.0);
                ui.heading("手动播放");
                ui.add_space(12.0);
                egui::ScrollArea::vertical()
                    .max_height(body_height)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        egui::ComboBox::from_id_salt("manual_source_kind")
                            .selected_text(match self.source_kind {
                                SourceKind::Rtp => "RTP",
                                SourceKind::Rtsp => "RTSP",
                                SourceKind::DevHls => "HLS（调试）",
                            })
                            .width(180.0)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut self.source_kind, SourceKind::Rtp, "RTP");
                                ui.selectable_value(
                                    &mut self.source_kind,
                                    SourceKind::Rtsp,
                                    "RTSP",
                                );
                                if dev_hls_available() {
                                    ui.selectable_value(
                                        &mut self.source_kind,
                                        SourceKind::DevHls,
                                        "HLS（调试）",
                                    );
                                }
                            });
                        ui.add_space(8.0);
                        egui::Grid::new("manual_fields")
                            .num_columns(2)
                            .spacing([12.0, 10.0])
                            .show(ui, |ui| {
                                manual_field_label(ui, "地址");
                                let url = match self.source_kind {
                                    SourceKind::Rtp => &mut self.rtp_url,
                                    SourceKind::Rtsp => &mut self.rtsp_url,
                                    SourceKind::DevHls => &mut self.dev_hls_url,
                                };
                                ui.add(
                                    egui::TextEdit::singleline(url)
                                        .desired_width(ui.available_width()),
                                );
                                ui.end_row();
                                if self.source_kind == SourceKind::Rtsp {
                                    manual_field_label(ui, "传输方式");
                                    egui::ComboBox::from_id_salt("manual_transport")
                                        .selected_text(match self.rtsp_transport {
                                            TransportMode::Auto => "自动",
                                            TransportMode::Tcp => "TCP",
                                            TransportMode::Udp => "UDP",
                                        })
                                        .width(180.0)
                                        .show_ui(ui, |ui| {
                                            ui.selectable_value(
                                                &mut self.rtsp_transport,
                                                TransportMode::Auto,
                                                "自动",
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
                                    ui.end_row();
                                    manual_field_label(ui, "用户名");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.rtsp_user)
                                            .desired_width(320.0),
                                    );
                                    ui.end_row();
                                    manual_field_label(ui, "密码");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.rtsp_pass)
                                            .password(true)
                                            .desired_width(320.0),
                                    );
                                    ui.end_row();
                                    ui.label("");
                                    ui.label(
                                        egui::RichText::new(
                                            "RTSP URL 与凭据会明文保存在本机频道配置中，不会上传。请优先使用独立用户名和密码字段，避免把凭据写入地址。",
                                        )
                                        .small()
                                        .color(theme::MUTED),
                                    );
                                    ui.end_row();
                                }
                                if self.source_kind == SourceKind::DevHls {
                                    ui.label("");
                                    ui.label(
                                        egui::RichText::new("HLS 直接播放仅用于调试。")
                                            .small()
                                            .color(theme::MUTED),
                                    );
                                    ui.end_row();
                                }
                            });
                    });
                ui.add_space(18.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(
                            self.manual_url_ok(),
                            egui::Button::new(egui::RichText::new("播放").color(theme::WINDOW_BG))
                                .fill(theme::ACCENT),
                        )
                        .clicked()
                    {
                        requested = Some(self.manual_spec());
                    }
                    if ui.button("取消").clicked() {
                        cancel = true;
                    }
                });
            });
        if cancel {
            self.show_manual = false;
        }
        if let Some(spec) = requested {
            self.active_channel = None;
            self.manual_mode = true;
            if self.launch(spec, ctx) {
                self.show_manual = false;
            }
        }
    }

    fn show_import_dialog(&mut self, ctx: &egui::Context) {
        if self.pending_import.is_none() {
            return;
        }
        let has_existing = !self.catalog.is_empty();
        let mut confirm = false;
        let mut cancel = false;
        egui::Modal::new(egui::Id::unique("confirm_import"))
            .frame(theme::modal_frame())
            .show(ctx, |ui| {
                ui.set_min_width(430.0);
                ui.heading("导入频道");
                ui.add_space(8.0);
                if let Some(catalog) = &self.pending_import {
                    ui.label(format!(
                        "文件包含 {} 个频道组、{} 个频道。",
                        catalog.groups().len(),
                        catalog.channel_count()
                    ));
                }
                if has_existing {
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new("导入将替换当前列表，并停止当前播放。")
                            .color(theme::ACCENT),
                    );
                }
                ui.add_space(8.0);
                ui.label(
                    egui::RichText::new(
                        "RTSP URL 与可选凭据将明文保存在本机频道配置中，请按敏感信息保护导入文件。",
                    )
                    .small()
                    .color(theme::MUTED),
                );
                ui.add_space(18.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(
                            egui::Button::new(egui::RichText::new("导入").color(theme::WINDOW_BG))
                                .fill(theme::ACCENT),
                        )
                        .clicked()
                    {
                        confirm = true;
                    }
                    if ui.button("取消").clicked() {
                        cancel = true;
                    }
                });
            });
        if confirm {
            let catalog = self.pending_import.take().expect("已确认待导入频道列表");
            self.replace_catalog(catalog);
        } else if cancel {
            self.pending_import = None;
        }
    }

    fn show_import_error(&mut self, ctx: &egui::Context) {
        if self.import_error.is_none() {
            return;
        }
        let mut close = false;
        egui::Modal::new(egui::Id::unique("import_error"))
            .frame(theme::modal_frame())
            .show(ctx, |ui| {
                ui.set_min_width(430.0);
                ui.set_max_width(520.0);
                ui.heading("无法完成操作");
                ui.add_space(8.0);
                ui.label(self.import_error.as_deref().unwrap_or_default());
                ui.add_space(18.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("关闭").clicked() {
                        close = true;
                    }
                });
            });
        if close {
            self.import_error = None;
        }
    }
}

impl eframe::App for ZapitApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.window_size.on_frame(ctx);
        if let Some(spec) = self.pending_autostart.take() {
            self.manual_mode = true;
            self.launch(spec, ctx);
        }
        self.coordinator.poll(&mut self.player, Instant::now());
        if self.coordinator.phase == Phase::Playing {
            let now = Instant::now();
            if now.duration_since(self.last_media_diag) >= Duration::from_secs(5) {
                self.last_media_diag = now;
                if let Some(p) = &self.player {
                    let info = p.media_info();
                    self.media_overlay = info.clone();
                    diagnostics::diag_info!(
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
        if !matches!(
            self.coordinator.phase,
            Phase::Idle | Phase::Error | Phase::Playing
        ) {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn ui(&mut self, root: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if root.input(|i| i.key_pressed(egui::Key::Escape)) {
            if self.pending_import.is_some() {
                self.pending_import = None;
            } else if self.import_error.is_some() {
                self.import_error = None;
            } else if self.show_manual {
                self.show_manual = false;
            }
        }

        self.show_bottom_bar(root);
        if self.sidebar_visible {
            self.show_sidebar(root);
        }
        self.show_video(root);

        let ctx = root.ctx().clone();
        self.show_manual_dialog(&ctx);
        self.show_import_dialog(&ctx);
        self.show_import_error(&ctx);
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(
            storage,
            STORAGE_KEY,
            &PersistedStateRef {
                version: 1,
                catalog: &self.catalog,
                sidebar_visible: self.sidebar_visible,
                expanded_groups: &self.expanded_groups,
            },
        );
    }

    fn auto_save_interval(&self) -> Duration {
        Duration::from_secs(5)
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        theme::WINDOW_BG.to_normalized_gamma_f32()
    }

    fn on_exit(&mut self, _gl: Option<&glow::Context>) {
        if let Some(p) = &mut self.player {
            let _ = p.submit(PlayerCommand::Stop);
        }
        self.coordinator.shutdown(&mut self.player);
        self.player = None;
        self.player_cell = None;
    }
}

fn restore_state(storage: Option<&dyn eframe::Storage>) -> (RestoredState, Option<String>) {
    let Some(storage) = storage else {
        return (RestoredState::empty(), None);
    };
    if storage.get_string(STORAGE_KEY).is_none() {
        return (RestoredState::empty(), None);
    }
    let Some(state) = eframe::get_value::<PersistedState>(storage, STORAGE_KEY) else {
        return (
            RestoredState::empty(),
            Some("频道列表无法读取，已回退为空列表。你可以重新导入。".into()),
        );
    };
    if state.version != 1 {
        return (
            RestoredState::empty(),
            Some("频道列表版本不兼容，已回退为空列表。你可以重新导入。".into()),
        );
    }
    if let Err(e) = state.catalog.validate() {
        return (
            RestoredState::empty(),
            Some(format!("频道列表已失效：{e}。你可以重新导入。")),
        );
    }
    let expanded_groups = if state.expanded_groups.len() == state.catalog.groups().len() {
        state.expanded_groups
    } else {
        (0..state.catalog.groups().len()).map(|i| i == 0).collect()
    };
    (
        RestoredState {
            catalog: state.catalog,
            sidebar_visible: state.sidebar_visible,
            expanded_groups,
        },
        None,
    )
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use eframe::Storage as _;

    #[test]
    fn dev_hls_requires_a_debug_build_or_explicit_diagnostics() {
        assert!(!dev_hls_enabled(false, false));
        assert!(dev_hls_enabled(true, false));
        assert!(dev_hls_enabled(false, true));
        assert!(dev_hls_enabled(true, true));
    }

    #[derive(Default)]
    struct MemoryStorage {
        values: HashMap<String, String>,
    }

    impl eframe::Storage for MemoryStorage {
        fn get_string(&self, key: &str) -> Option<String> {
            self.values.get(key).cloned()
        }

        fn set_string(&mut self, key: &str, value: String) {
            self.values.insert(key.to_owned(), value);
        }

        fn remove_string(&mut self, key: &str) {
            self.values.remove(key);
        }

        fn flush(&mut self) {}
    }

    #[test]
    fn eframe_storage_roundtrip_restores_catalog_and_ui_preferences() {
        let input = r#"{
            "version":1,
            "groups":[{
                "name":"测试分组",
                "channels":[{
                    "name":"测试频道",
                    "sources":[
                        {"url":"rtp://239.255.0.1:1025"},
                        {"url":"rtsp://192.0.2.10/live"}
                    ]
                }]
            }]
        }"#;
        let mut catalog = ChannelCatalog::from_json(input).unwrap();
        catalog.select_source(ChannelIndex::new(0, 0), 1).unwrap();
        let expanded_groups = [false];
        let mut storage = MemoryStorage::default();
        eframe::set_value(
            &mut storage,
            STORAGE_KEY,
            &PersistedStateRef {
                version: 1,
                catalog: &catalog,
                sidebar_visible: false,
                expanded_groups: &expanded_groups,
            },
        );

        let (restored, error) = restore_state(Some(&storage));
        assert!(error.is_none());
        assert!(!restored.sidebar_visible);
        assert_eq!(restored.expanded_groups, [false]);
        assert_eq!(restored.catalog.channel_count(), 1);
        assert_eq!(
            restored
                .catalog
                .channel(ChannelIndex::new(0, 0))
                .unwrap()
                .selected_source(),
            1
        );
    }

    #[test]
    fn corrupt_eframe_storage_falls_back_to_empty_catalog() {
        let mut storage = MemoryStorage::default();
        storage.set_string(STORAGE_KEY, "not a persisted catalog".into());
        let (restored, error) = restore_state(Some(&storage));
        assert!(restored.catalog.is_empty());
        assert!(restored.sidebar_visible);
        assert!(error.is_some());
    }

    /// 跑一次 logic（eframe 在窗口最小化时也只跑这条路径）：喂入窗口状态，
    /// 返回本帧下发的视口命令。
    fn run_window_frame(
        guard: &mut WindowSizeGuard,
        ctx: &egui::Context,
        inner_rect: Option<egui::Rect>,
        minimized: bool,
    ) -> Vec<egui::ViewportCommand> {
        let mut input = egui::RawInput::default();
        input.viewports.insert(
            egui::ViewportId::ROOT,
            egui::ViewportInfo {
                inner_rect,
                minimized: Some(minimized),
                ..Default::default()
            },
        );
        ctx.run_logic(&input, |ctx| guard.on_frame(ctx))
            .viewport_commands
            .remove(&egui::ViewportId::ROOT)
            .unwrap_or_default()
    }

    fn rect(w: f32, h: f32) -> egui::Rect {
        egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h))
    }

    fn is_raise_to_minimum(cmds: &[egui::ViewportCommand]) -> bool {
        matches!(
            cmds,
            [egui::ViewportCommand::InnerSize(size)] if *size == egui::vec2(720.0, 480.0)
        )
    }

    #[test]
    fn undersized_window_is_detected_with_rounding_margin() {
        assert!(!window_is_undersized(rect(720.0, 480.0)));
        assert!(
            !window_is_undersized(rect(719.8, 480.0)),
            "DPI 取整余量内不算"
        );
        assert!(window_is_undersized(rect(64.0, 64.0)));
        assert!(window_is_undersized(rect(1280.0, 300.0)));
    }

    #[test]
    fn undersized_window_is_raised_to_minimum_on_open_and_on_resize() {
        let ctx = egui::Context::default();
        let mut guard = WindowSizeGuard::default();
        // 打开：还原出退化几何 → 抬到下限
        assert!(is_raise_to_minimum(&run_window_frame(
            &mut guard,
            &ctx,
            Some(rect(64.0, 64.0)),
            false
        )));
        // 调整生效后：不再下发
        assert!(run_window_frame(&mut guard, &ctx, Some(rect(720.0, 480.0)), false).is_empty());
        assert!(run_window_frame(&mut guard, &ctx, Some(rect(720.0, 480.0)), false).is_empty());
        // 之后尺寸再次跌破下限（如跨屏 DPI 变化）→ 再抬一次
        assert!(is_raise_to_minimum(&run_window_frame(
            &mut guard,
            &ctx,
            Some(rect(480.0, 320.0)),
            false
        )));
    }

    #[test]
    fn normal_or_unchanged_or_minimized_window_is_left_alone() {
        let ctx = egui::Context::default();
        let mut guard = WindowSizeGuard::default();
        // 尺寸尚未上报：跳过，且不算检查过
        assert!(run_window_frame(&mut guard, &ctx, None, false).is_empty());
        assert!(run_window_frame(&mut guard, &ctx, Some(rect(1280.0, 720.0)), false).is_empty());
        // 最小化时上报的退化尺寸不算数
        assert!(run_window_frame(&mut guard, &ctx, Some(rect(0.0, 0.0)), true).is_empty());

        let mut guard = WindowSizeGuard::default();
        assert!(run_window_frame(&mut guard, &ctx, None, false).is_empty());
        assert!(is_raise_to_minimum(&run_window_frame(
            &mut guard,
            &ctx,
            Some(rect(64.0, 64.0)),
            false
        )));
        // 平台拒绝调整（尺寸没变）：不逐帧重发
        assert!(run_window_frame(&mut guard, &ctx, Some(rect(64.0, 64.0)), false).is_empty());
    }
}
