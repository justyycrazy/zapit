//! zapit Windows 应用入口。
//!
//! 阶段 2 完整业务链：RTP/RTSP 源 → media-core 标准化 HLS →
//! hls-runtime 本机 HTTP → libmpv（只接收 HLS URL）→ OpenGL/egui 合成。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod playback;

fn main() -> eframe::Result<()> {
    // 开发运行时：build.rs 已把 GStreamer 插件复制到 exe 旁 gstreamer-plugins/。
    // 双击启动时无系统 PATH，需在 GStreamer 初始化前设置插件搜索路径。
    // SAFETY：进程启动早期、未创建任何线程前调用；单次设置不覆盖已有值时安全。
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let plugins = dir.join("gstreamer-plugins");
            if plugins.is_dir() && std::env::var_os("GST_PLUGIN_SYSTEM_PATH").is_none() {
                unsafe {
                    std::env::set_var("GST_PLUGIN_SYSTEM_PATH", &plugins);
                }
            }
        }
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,zapit=debug")),
        )
        .with_target(true)
        .init();

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("zapit")
            .with_inner_size([1150.0, 760.0])
            .with_min_inner_size([720.0, 480.0]),
        ..Default::default()
    };

    eframe::run_native(
        "zapit",
        native_options,
        Box::new(|cc| Ok(Box::new(app::ZapitApp::new(cc)))),
    )
}
