//! zapit Windows 应用入口。
//!
//! 完整业务链：RTP/RTSP 源 → media-core 标准化 HLS →
//! hls-runtime 本机 HTTP → libmpv（只接收 HLS URL）→ OpenGL/egui 合成。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod sonar;
mod theme;

/// 简单 UTC 时间戳（panic hook 内避免依赖 chrono）。
fn panic_timestamp() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    // 粗粒度即可：epoch 秒.毫秒（避免在 hook 内引入完整历法依赖）
    format!("epoch={secs}.{:03}", now.subsec_millis())
}

fn log_dir() -> Option<std::path::PathBuf> {
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let dir = std::path::PathBuf::from(local).join("Zapit").join("logs");
        if std::fs::create_dir_all(&dir).is_ok() {
            return Some(dir);
        }
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?.join("logs");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

fn panic_log_path() -> Option<std::path::PathBuf> {
    Some(log_dir()?.join("zapit-panic.log"))
}

fn panic_message(timestamp: &str, info: &str, backtrace: &str, detailed: bool) -> String {
    if detailed {
        let info = diagnostics::redact_diagnostic_text(info);
        let backtrace = diagnostics::redact_diagnostic_text(backtrace);
        format!("[{timestamp}] panic: {info}\nbacktrace:\n{backtrace}\n")
    } else {
        format!("[{timestamp}] 应用程序发生未处理错误。\n")
    }
}

fn main() {
    let diagnostics_enabled = diagnostics::init_from_env();
    // SAFETY：进程启动早期、未创建任何线程前设置；原生详细级别在日志回调安装后
    // 再由 ZAPIT_GST_DEBUG 控制，避免初始化早期输出绕过脱敏。
    unsafe {
        std::env::set_var("GST_DEBUG", "0");
    }
    // 开发运行时：build.rs 已把 GStreamer 插件复制到 exe 旁 gstreamer-plugins/。
    // 双击启动时无系统 PATH，需在 GStreamer 初始化前设置插件搜索路径。
    // SAFETY：进程启动早期、未创建任何线程前调用；单次设置不覆盖已有值时安全。
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let plugins = dir.join("gstreamer-plugins");
        if plugins.is_dir() && std::env::var_os("GST_PLUGIN_SYSTEM_PATH").is_none() {
            unsafe {
                std::env::set_var("GST_PLUGIN_SYSTEM_PATH", &plugins);
            }
        }
    }

    let log_dir = log_dir().unwrap_or_else(|| std::env::temp_dir().join("Zapit-logs"));
    let file_appender = tracing_appender::rolling::daily(log_dir, "zapit.log");
    let (file_writer, log_guard) = tracing_appender::non_blocking(file_appender);
    let _log_guard = log_guard;
    let filter = if diagnostics_enabled {
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
            tracing_subscriber::EnvFilter::new("info,zapit=debug,zapit::diagnostics=debug")
        })
    } else {
        tracing_subscriber::EnvFilter::new("off,zapit=info,windows_egui=info")
    };
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(diagnostics_enabled)
        .with_writer(move || {
            diagnostics::RedactingWriter::new(tracing_subscriber::fmt::writer::Tee::new(
                std::io::stdout(),
                file_writer.clone(),
            ))
        })
        .init();

    // panic 兜底落盘：偶发的进程无声退出（无 tracing 日志）需要现场证据。
    // tracing 订阅可能因 flush 时机丢失最后一条，这里直接追加写入文件
    // （落点见 `panic_log_path`）。
    std::panic::set_hook(Box::new(move |info| {
        let backtrace = if diagnostics_enabled {
            format!("{:?}", std::backtrace::Backtrace::force_capture())
        } else {
            String::new()
        };
        let msg = panic_message(
            &panic_timestamp(),
            &info.to_string(),
            &backtrace,
            diagnostics_enabled,
        );
        if diagnostics_enabled {
            diagnostics::diag_error!("{msg}");
        } else {
            tracing::error!("应用程序发生未处理错误");
        }
        if let Some(path) = panic_log_path()
            && let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
        {
            use std::io::Write;
            let _ = f.write_all(msg.as_bytes());
        }
    }));

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Zapit")
            .with_app_id("zapit")
            .with_inner_size(app::MIN_WINDOW_SIZE)
            .with_min_inner_size(app::MIN_WINDOW_SIZE),
        ..Default::default()
    };

    if let Err(error) = eframe::run_native(
        "Zapit",
        native_options,
        Box::new(|cc| Ok(Box::new(app::ZapitApp::new(cc)))),
    ) {
        if diagnostics_enabled {
            diagnostics::diag_error!("界面运行失败: {error:?}");
        } else {
            tracing::error!("界面运行失败");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_panic_message_omits_payload_and_backtrace() {
        let message = panic_message("epoch=1.000", "secret payload", "secret backtrace", false);
        assert!(!message.contains("secret"));
        assert!(!message.contains("backtrace"));
        assert!(message.contains("未处理错误"));
    }

    #[test]
    fn detailed_panic_message_retains_context_after_redaction() {
        let message = panic_message(
            "epoch=1.000",
            "failed http://user:pass@example.test/x?token=secret",
            r"C:\Users\name\private\file.ts",
            true,
        );
        for secret in ["user", "pass", "example.test", "secret", "name"] {
            assert!(!message.contains(secret), "脱敏残留 {secret}: {message}");
        }
        assert!(message.contains("backtrace:"));
        assert!(message.contains("<url>"));
        assert!(message.contains("<path>"));
    }
}
