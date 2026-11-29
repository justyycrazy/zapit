//! media-core：RTP/RTSP 源接入、负载探测与标准化 HLS 生产核心。
//!
//! 职责边界（PLAN.md §11）：
//! - 本 crate 不依赖 egui / eframe / libmpv；
//! - 对外只暴露稳定应用层接口（SourceConfig → 事件流 → HLS 文件产出），
//!   不泄漏 GStreamer 对象、RTP socket 或原始帧。
//!
//! 数据流（PLAN.md §四）：
//! SourceConfig → RtpConnector（组播加入/接收/预探测缓存）
//!   → PayloadProber（RTP 头 + MPEG-TS 结构）
//!   → 标准化管线（appsrc 重放 → rtpmp2tdepay → tsdemux caps 验证编码
//!   → H.264 直拷 + MP2→AAC-LC → hlssink2）
//!
//! 线程模型：单一生产线程（连接/探测/推送/总线轮询），pad-added 回调
//! 仅经 channel 转交线程处理；Stop 经 AtomicBool + 关闭 socket 生效。

pub mod config;
pub mod descriptor;
pub mod error;
pub mod pipeline;
pub mod probe;
pub mod source;

pub use config::{PayloadMode, RtpSourceConfig, SourceConfig};
pub use descriptor::{
    plan_for, AudioCodec, HlsOutputSpec, NormalizationPlan, SourceDescriptor, VideoCodec,
};
pub use error::ProductionError;
pub use source::{start_production, HlsTarget, ProductionEvent, ProductionHandle};

/// 初始化 GStreamer（幂等；进程内使用，不依赖任何外部进程）。
pub fn ensure_gstreamer() -> Result<(), ProductionError> {
    gstreamer::init().map_err(|e| ProductionError::PipelineBuild(format!("GStreamer 初始化失败: {e}")))
}
