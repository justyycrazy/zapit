//! hls-runtime：HLS 会话与 HTTP 运行时。
//!
//! 职责边界（PLAN.md §9）：
//! - 不依赖 GUI、不依赖 GStreamer（只管理文件与 HTTP）；
//! - 仅监听 127.0.0.1 随机端口，使用不可预测会话路径；
//! - 播放列表 + 首批完整分片可访问后才报告就绪；
//! - 停止后清理分片、播放列表、临时目录与会话状态。
//!
//! 计划模块（阶段 2 落地）：
//! - `session`    — 会话目录创建与令牌路径
//! - `http`       — 127.0.0.1 静态文件服务（m3u8/ts，Content-Type 正确）
//! - `readiness`  — 就绪条件检测（首片完整 + 播放列表有效）
//! - `cleanup`    — 过期分片滚动删除与会话清理

/// 占位：阶段 2 起替换为真实实现。
#[derive(Debug, thiserror::Error)]
#[error("hls-runtime 尚未实现（计划阶段 2）")]
pub struct NotImplemented;
