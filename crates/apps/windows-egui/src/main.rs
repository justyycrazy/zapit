//! zapit Windows 应用入口。
//!
//! 阶段 1：libmpv + egui glow 垂直验证壳。
//! 开发模式允许直接输入已知 HLS URL（绕过 media-core，仍只经 hls-player 播放），
//! 该入口在阶段 4 收口前保留，仅用于渲染链验证。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;

fn main() -> eframe::Result<()> {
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
