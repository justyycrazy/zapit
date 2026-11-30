//! hls-player：libmpv HLS 播放器与 OpenGL 渲染集成。
//!
//! 约束（PLAN.md §7）：
//! - 对上只接受 HLS URL（字符串），不接触 RTP/RTSP/GStreamer 对象；
//! - 视频渲染走 libmpv OpenGL Render API → 应用自有 FBO → 调用方合成；
//! - `RenderContext` 为 `!Send`：创建与渲染必须都在 GL 上下文所在线程（UI 线程）；
//! - mpv 回调只投递唤醒信号（`set_wakeup_callback` / `set_update_callback`），
//!   不在回调线程做任何 GL 或 mpv 调用。
//!
//! unsafe 使用清单（全 crate 仅以下两处，属必要 FFI/GL 边界）：
//! 1. `init_gl` 中对 `RenderContext<'a>` 的生命周期延长（见结构体 SAFETY 注释）；
//! 2. glow/libmpv2 内部的 FFI 调用（经 `unsafe {}` 块显式标注）。

pub mod error;
pub mod gl;

pub use error::PlayerError;
use gl::{VideoBlit, VideoTarget};

use glow::HasContext;
use libmpv2::{
    events::{Event, PropertyData},
    render::{OpenGLInitParams, RenderContext, RenderParam, RenderParamApiType},
    Format, Mpv,
};
use std::ffi::c_void;
use std::sync::Arc;

/// GL 函数解析入口（由 GUI 提供；`user_ctx` 通常为 `&glow::Context` 的裸指针）。
pub type GlGetProc = fn(user_ctx: *mut c_void, name: &str) -> *mut c_void;

/// `hwdec-current` 属性的观察 id。
const HWDEC_OBSERVE_ID: u64 = 1;

/// UI → 播放器命令。
#[derive(Debug, Clone)]
pub enum PlayerCommand {
    /// 加载 HLS URL（替换当前播放）。
    Load { url: String },
    /// 停止播放并复位。
    Stop,
    /// 暂停/恢复。
    Pause(bool),
    /// 硬件解码开关（false = 强制软件解码，用于验证回退路径）。
    HwDec(bool),
}

/// 播放器 → UI 事件。
#[derive(Debug, Clone)]
pub enum PlayerEvent {
    /// 文件已加载（开始解码输出）。
    Started,
    /// 播放结束（含被 stop 命令终止）。
    Ended,
    /// 运行期错误（技术上下文；调用方负责 URL 脱敏展示）。
    Error(String),
    /// 实际解码回退到软件（hwdec-current 变为 "no"）。
    SoftwareDecodeFallback(String),
}

/// 媒体信息快照（诊断用）。
#[derive(Debug, Clone, Default)]
pub struct MediaInfo {
    pub video_codec: Option<String>,
    pub video_width: Option<i64>,
    pub video_height: Option<i64>,
    pub video_fps: Option<f64>,
    pub video_bitrate: Option<i64>,
    pub audio_codec: Option<String>,
    pub hwdec: Option<String>,
}

/// libmpv 播放器：`Mpv` 与 `RenderContext` 的受管组合。
///
/// # SAFETY（unsafe 边界 1：自引用结构）
/// `RenderContext<'a>` 借用堆上的 `Box<Mpv>`。为把两者存入同一结构体，
/// 构造时把借用伪造为 `'static`（`std::mem::transmute`）。安全性由以下不变式保证：
/// 1. `Box<Mpv>` 堆分配，地址终身稳定，永不移出；
/// 2. 字段声明顺序保证 Drop 顺序为 `render_ctx` → `mpv`（Rust 按声明序析构）；
/// 3. 本类型整体 `!Send`（受 `RenderContext` 约束），只在创建它的线程使用与析构；
/// 4. 外部拿不到 `&mut Box<Mpv>`（字段私有），避免移动/替换底层对象。
pub struct MpvPlayer {
    render_ctx: Option<RenderContext<'static>>,
    mpv: Option<Box<Mpv>>,
    target: Option<VideoTarget>,
    blit: Option<VideoBlit>,
    /// GL 初始化失败信息（UI 轮询读取；回调线程无法直接返回错误）。
    render_error: Option<String>,
}

impl MpvPlayer {
    /// 创建 mpv 实例（嵌入模式）。`waker` 在 mpv 有新事件/新帧时被调用（任意线程），
    /// 只允许做非阻塞唤醒（如 `egui::Context::request_repaint`）。
    pub fn new(waker: Arc<dyn Fn() + Send + Sync>) -> Result<Self, PlayerError> {
        let mut mpv = Mpv::with_initializer(|init| {
            init.set_property("config", false)?;
            init.set_property("load-scripts", false)?;
            // 嵌入渲染模式：视频输出交给 render API，而不是自建窗口
            init.set_property("vo", "libmpv")?;
            // mpv 内部日志走 stderr（tracing 文件捕获）。demux/lavf 用于诊断
            // HLS 分段、时间戳与丢包问题；ao/vo 用于诊断输出问题。
            // debug 构档打开逐包细节（排查分段/时间戳问题用）；
            // release 构档收敛为 info，避免日志噪声。
            // （注意：msg-level 只能设置一次——第二次 set 会整体覆盖第一组）
            init.set_property("terminal", true)?;
            let msg_level = if cfg!(debug_assertions) {
                "all=info,cplayer=info,demux=debug,lavf=info,ao=debug,vo=debug"
            } else {
                "all=info,cplayer=info,demux=info,lavf=info"
            };
            init.set_property("msg-level", msg_level)?;
            Ok(())
        })
        .map_err(|e| PlayerError::MpvInit(e.to_string()))?;

        mpv.set_property("hwdec", "auto-safe")
            .map_err(|e| PlayerError::MpvInit(e.to_string()))?;
        mpv.set_property("keep-open", "no")
            .map_err(|e| PlayerError::MpvInit(e.to_string()))?;
        // 嵌入模式：不接管用户输入与屏上控制
        let _ = mpv.set_property("input-default-bindings", false);
        let _ = mpv.set_property("input-vo-keyboard", false);
        let _ = mpv.set_property("osc", false);

        mpv.observe_property("hwdec-current", Format::String, HWDEC_OBSERVE_ID)
            .map_err(|e| PlayerError::MpvInit(e.to_string()))?;
        mpv.set_wakeup_callback(move || waker());

        Ok(Self {
            render_ctx: None,
            mpv: Some(Box::new(mpv)),
            target: None,
            blit: None,
            render_error: None,
        })
    }

    /// 创建 mpv OpenGL 渲染上下文。必须在 GL 上下文 current 的线程调用
    /// （mpv 会在创建期间经 `get_proc` 解析 GL 函数）。
    pub fn init_gl(
        &mut self,
        get_proc: GlGetProc,
        user_ctx: *mut c_void,
        redraw_waker: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<(), PlayerError> {
        if self.render_ctx.is_some() {
            return Ok(());
        }
        let Some(mpv) = self.mpv.as_deref() else {
            return Err(PlayerError::MpvInit("mpv 已销毁".into()));
        };
        let ctx = mpv
            .create_render_context([
                RenderParam::ApiType(RenderParamApiType::OpenGl),
                RenderParam::InitParams(OpenGLInitParams {
                    get_proc_address: gl_get_proc_trampoline,
                    ctx: (get_proc, user_ctx),
                }),
            ])
            .map_err(|e| {
                let msg = format!("{e}");
                self.render_error = Some(msg.clone());
                PlayerError::RenderInit(msg)
            })?;
        // SAFETY：见结构体文档（自引用不变式 1–4）。
        let mut ctx: RenderContext<'static> = unsafe { std::mem::transmute(ctx) };
        ctx.set_update_callback(move || redraw_waker());
        self.render_ctx = Some(ctx);
        Ok(())
    }

    /// 渲染上下文是否已就绪。
    pub fn has_render_ctx(&self) -> bool {
        self.render_ctx.is_some()
    }

    /// 取走并清除 GL 初始化错误（如有）。
    pub fn take_render_error(&mut self) -> Option<String> {
        self.render_error.take()
    }

    /// 读取当前媒体摘要（视频编码、分辨率/帧率、音频编码、实际解码方式）。
    /// 任意属性不可用时对应项为空。
    pub fn media_info(&self) -> MediaInfo {
        let Some(mpv) = self.mpv.as_deref() else {
            return MediaInfo::default();
        };
        let get_s = |name: &str| mpv.get_property::<String>(name).ok();
        MediaInfo {
            video_codec: get_s("video-codec"),
            video_width: mpv.get_property::<i64>("width").ok(),
            video_height: mpv.get_property::<i64>("height").ok(),
            video_fps: mpv.get_property::<f64>("container-fps").ok(),
            video_bitrate: mpv.get_property::<i64>("video-bitrate").ok(),
            audio_codec: get_s("audio-codec"),
            hwdec: get_s("hwdec-current"),
        }
    }

    /// 提交播放命令（当前实现为 UI 线程同步执行；
    /// mpv 的 loadfile/stop 本身非阻塞，不会长时间卡 UI）。
    pub fn submit(&mut self, cmd: PlayerCommand) -> Result<(), PlayerError> {
        let Some(mpv) = self.mpv.as_deref() else {
            return Err(PlayerError::Runtime("播放器未初始化".into()));
        };
        match cmd {
            PlayerCommand::Load { url } => {
                mpv.command("loadfile", &[url.as_str()])
                    .map_err(|source| PlayerError::Load { source })?;
                mpv.set_property("pause", false)?;
            }
            PlayerCommand::Stop => {
                mpv.command("stop", &[])?;
            }
            PlayerCommand::Pause(p) => {
                mpv.set_property("pause", p)?;
            }
            PlayerCommand::HwDec(on) => {
                mpv.set_property("hwdec", if on { "auto-safe" } else { "no" })?;
            }
        }
        Ok(())
    }

    /// 轮询并清空 mpv 事件（UI 线程每帧调用；`timeout=0` 保证非阻塞）。
    pub fn poll_events(&mut self) -> Vec<PlayerEvent> {
        let mut out = Vec::new();
        let Some(mpv) = self.mpv.as_deref() else {
            return out;
        };
        loop {
            let Some(ev) = mpv.wait_event(0.0) else {
                break;
            };
            match ev {
                Ok(Event::FileLoaded) => out.push(PlayerEvent::Started),
                Ok(Event::EndFile(reason)) => {
                    if reason as u32
                        == libmpv2_sys::mpv_end_file_reason_MPV_END_FILE_REASON_ERROR
                    {
                        out.push(PlayerEvent::Error(
                            "mpv 播放中断（EndFile reason=error）".into(),
                        ));
                    } else {
                        out.push(PlayerEvent::Ended);
                    }
                }
                Ok(Event::Shutdown) => out.push(PlayerEvent::Ended),
                Ok(Event::PropertyChange {
                    name,
                    change,
                    ..
                }) if name == "hwdec-current" => {
                    if let PropertyData::Str(v) = change {
                        if v == "no" {
                            out.push(PlayerEvent::SoftwareDecodeFallback(v.to_string()));
                        }
                    }
                }
                Ok(_) => {}
                Err(e) => out.push(PlayerEvent::Error(e.to_string())),
            }
        }
        out
    }

    /// 渲染一帧视频到指定屏幕矩形（像素，GL 坐标原点在左下）。
    ///
    /// 必须在 GL 上下文 current 的线程调用。内部流程：
    /// mpv → 自有 FBO 纹理（按需重建尺寸）→ 恢复调用方帧缓冲 → quad 采样绘制。
    pub fn draw_video(
        &mut self,
        gl: &glow::Context,
        rect_px: [f32; 4],
        fb_size: [f32; 2],
    ) -> Result<(), PlayerError> {
        let Some(rc) = self.render_ctx.as_ref() else {
            return Ok(());
        };
        let w = rect_px[2].max(1.0) as i32;
        let h = rect_px[3].max(1.0) as i32;

        unsafe {
            let prev_fb = gl.get_parameter_i32(glow::FRAMEBUFFER_BINDING);
            let prev_scissor = gl.is_enabled(glow::SCISSOR_TEST);
            gl.disable(glow::SCISSOR_TEST);

            let needs_rebuild =
                self.target.as_ref().is_none_or(|t| t.size != (w, h));
            if needs_rebuild {
                if let Some(old) = self.target.take() {
                    old.delete(gl);
                }
                self.target = Some(VideoTarget::create(gl, w, h)?);
            }
            let Some(target) = self.target.as_ref() else {
                return Err(PlayerError::GlInit("视频目标缺失".into()));
            };

            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(target.fbo));
            gl.viewport(0, 0, w, h);
            // flip=false：mpv 以纹理朝向写入 FBO（v=0 = 画面顶部）；
            // blit quad 的 UV 映射据此翻转（见 gl.rs QUAD_VERTS）。
            let render_res = rc.render::<c_void>(target.fbo.0.get() as i32, w, h, false);

            // 恢复调用方帧缓冲与视口，再把视频纹理画到屏幕矩形。
            let prev_fb_h = if prev_fb == 0 {
                None
            } else {
                Some(glow::NativeFramebuffer(
                    std::num::NonZeroU32::new(prev_fb as u32).expect("FB 绑定为非零 id"),
                ))
            };
            gl.bind_framebuffer(glow::FRAMEBUFFER, prev_fb_h);
            gl.viewport(
                0,
                0,
                fb_size[0].max(1.0) as i32,
                fb_size[1].max(1.0) as i32,
            );
            // 懒创建合成 quad（首次渲染时；此时 GL current）。
            if self.blit.is_none() {
                self.blit = Some(VideoBlit::new(gl)?);
            }
            let blit_res = match self.blit.as_ref() {
                Some(blit) => blit.draw(gl, &target.texture, rect_px, fb_size),
                None => Ok(()),
            };

            if prev_scissor {
                gl.enable(glow::SCISSOR_TEST);
            }
            render_res?;
            blit_res?;
        }
        Ok(())
    }

    /// 显式释放 GL 资源与 mpv 实例（顺序：GL 对象 → 渲染上下文 → mpv）。
    /// 在 GL 上下文仍存活时调用（eframe `App::on_exit`）。
    pub fn dispose(&mut self, gl: Option<&glow::Context>) {
        if let Some(gl) = gl {
            if let Some(t) = self.target.take() {
                t.delete(gl);
            }
            if let Some(b) = self.blit.take() {
                b.delete(gl);
            }
        }
        // 先释放渲染上下文（见结构体 SAFETY 不变式 2）。
        self.render_ctx = None;
        self.mpv = None;
    }
}

/// `OpenGLInitParams` 要求固定签名的函数指针；此 trampoline 解包我们打包的
/// `(GlGetProc, user_ctx)` 二元组并转发。
fn gl_get_proc_trampoline(ctx: &(GlGetProc, *mut c_void), name: &str) -> *mut c_void {
    (ctx.0)(ctx.1, name)
}
