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
pub mod util;

pub use config::{PayloadMode, RtpSourceConfig, SourceConfig};
pub use descriptor::{
    plan_for, AudioCodec, HlsOutputSpec, NormalizationPlan, SourceDescriptor, VideoCodec,
};
pub use error::ProductionError;
pub use source::{start_production, HlsTarget, ProductionEvent, ProductionHandle};

/// 初始化 GStreamer（幂等；进程内使用，不依赖任何外部进程）。
pub fn ensure_gstreamer() -> Result<(), ProductionError> {
    ensure_plugin_path();
    gstreamer::init().map_err(|e| ProductionError::PipelineBuild(format!("GStreamer 初始化失败: {e}")))
}

/// 未显式配置插件路径时，探测常见位置并设置 GST_PLUGIN_SYSTEM_PATH。
///
/// 背景：当进程从 target 目录加载了本地副本的 libgstreamer（构建期把
/// 运行时 DLL 复制到 exe 旁），GStreamer 按 DLL 位置推导的插件目录会失效；
/// 显式指向插件目录（exe 旁 gstreamer-plugins/，或 GStreamer 安装根）修复之。
fn ensure_plugin_path() {
    if std::env::var_os("GST_PLUGIN_SYSTEM_PATH").is_some() {
        return;
    }
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("gstreamer-plugins"));
            if let Some(parent) = dir.parent() {
                candidates.push(parent.join("gstreamer-plugins"));
            }
        }
    }
    if let Ok(pc) = std::env::var("PKG_CONFIG_PATH") {
        // PKG_CONFIG_PATH = <安装根>\lib\pkgconfig → <安装根>\lib\gstreamer-1.0
        let p = std::path::PathBuf::from(pc);
        if let Some(root) = p.parent().and_then(|l| l.parent()) {
            candidates.push(root.join("lib").join("gstreamer-1.0"));
        }
    }
    for c in candidates {
        if c.is_dir() {
            // SAFETY：进程内一次性环境设置，发生在 GStreamer 初始化与
            // 生产线程创建之前；进程范围内单次写入。
            unsafe {
                std::env::set_var("GST_PLUGIN_SYSTEM_PATH", &c);
            }
            return;
        }
    }
}
