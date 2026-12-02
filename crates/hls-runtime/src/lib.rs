//! hls-runtime：HLS 会话与 HTTP 运行时。
//!
//! 职责边界：
//! - 不依赖 GUI、不依赖 GStreamer（只管理文件与 HTTP）；
//! - 仅监听 127.0.0.1 随机端口，使用不可预测会话路径；
//! - 播放列表 + 首批完整分片可访问后才报告就绪；
//! - 停止后清理分片、播放列表、临时目录与会话状态；
//! - 启动时在后台清理无主的遗留会话目录（上次被强杀/崩溃的实例留下的）。

pub mod error;
mod owner_lock;
pub mod server;
pub mod session;

pub use error::HlsError;
pub use server::HlsRuntime;
pub use session::{first_complete_segment_in, HlsSession};

use std::path::PathBuf;

/// 默认会话根目录：%TEMP%/zapit-hls/<uuid 会话>/
pub fn default_session_root() -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push("zapit-hls");
    p
}
