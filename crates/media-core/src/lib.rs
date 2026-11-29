//! media-core：RTP/RTSP 源接入、负载探测与标准化 HLS 生产核心。
//!
//! 职责边界（PLAN.md §11）：
//! - 本 crate 不依赖 egui / eframe / libmpv；
//! - 对外只暴露稳定应用层接口（SourceConfig → 事件流 → HLS URL 就绪），
//!   不泄漏 GStreamer 对象、RTP socket 或原始帧。
//!
//! 计划模块（阶段 2 落地）：
//! - `config`      — SourceConfig / TransportMode / PayloadMode
//! - `source`      — SourceConnector trait + 静态注册表；RtpConnector、RtspConnector
//! - `probe`       — PayloadProber trait + 注册表；RTP/MPEG-TS 探测与预探测缓存重放
//! - `descriptor`  — SourceDescriptor / NormalizationPlan
//! - `pipeline`    — GStreamer 标准化生产管线（H.264 直拷 + MP2→AAC-LC + hlssink2）

/// 占位：阶段 2 起替换为真实实现。
#[derive(Debug, thiserror::Error)]
#[error("media-core 尚未实现（计划阶段 2）")]
pub struct NotImplemented;
