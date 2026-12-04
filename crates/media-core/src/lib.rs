//! media-core：RTP/RTSP 源接入、负载探测与标准化 HLS 生产核心。
//!
//! 职责边界：
//! - 本 crate 不依赖 egui / eframe / libmpv；
//! - 对外只暴露稳定应用层接口（SourceConfig → 事件流 → HLS 文件产出），
//!   不泄漏 GStreamer 对象、RTP socket 或原始帧。
//!
//! 数据流：
//! SourceConfig → RtpConnector（组播加入/接收/预探测缓存）
//!   → PayloadProber（RTP 头 + MPEG-TS 结构）
//!   → 标准化管线（appsrc 重放 → rtpmp2tdepay → tsdemux caps 验证编码
//!   → H.264 直拷 + MP2→AAC-LC → hlssink2）
//!
//! 线程模型：单一生产线程（连接/探测/推送/总线轮询）；pad-added 回调在
//! demux/rtspsrc 流线程内同步完成链接并写共享状态；Stop 经 AtomicBool 生效。

pub mod config;
pub mod descriptor;
pub mod error;
pub mod pipeline;
pub mod probe;
pub mod source;
pub mod util;

pub use config::{PayloadMode, RtpSourceConfig, SourceConfig};
pub use descriptor::{
    AudioCodec, HlsOutputSpec, NormalizationPlan, SourceDescriptor, VideoCodec, plan_for,
};
pub use error::ProductionError;
pub use source::{HlsTarget, ProductionEvent, ProductionHandle, start_production};

/// 初始化 GStreamer（幂等；进程内使用，不依赖任何外部进程）。
pub fn ensure_gstreamer() -> Result<(), ProductionError> {
    ensure_plugin_path();
    gstreamer::init()
        .map_err(|e| ProductionError::PipelineBuild(format!("GStreamer 初始化失败: {e}")))?;
    install_diagnostic_log_handler();
    Ok(())
}

fn install_diagnostic_log_handler() {
    static INIT: std::sync::Once = std::sync::Once::new();
    static HANDLER: std::sync::OnceLock<gstreamer::log::DebugLogFunction> =
        std::sync::OnceLock::new();
    INIT.call_once(|| {
        gstreamer::log::remove_default_log_function();
        let handler = gstreamer::log::add_log_function(
            |category, level, file, function, line, _object, message| {
                let message = message
                    .get()
                    .map(|text| text.to_string())
                    .unwrap_or_default();
                let category = category.name();
                match level {
                    gstreamer::DebugLevel::Error => diagnostics::diag_error!(
                        "[GStreamer/{category}] {file}:{function}:{line} {message}"
                    ),
                    gstreamer::DebugLevel::Warning => diagnostics::diag_warn!(
                        "[GStreamer/{category}] {file}:{function}:{line} {message}"
                    ),
                    gstreamer::DebugLevel::Info => diagnostics::diag_info!(
                        "[GStreamer/{category}] {file}:{function}:{line} {message}"
                    ),
                    _ => diagnostics::diag_debug!(
                        "[GStreamer/{category}] {file}:{function}:{line} {message}"
                    ),
                }
            },
        );
        // 日志回调与 GStreamer 全局状态同生命周期，进程退出时统一回收。
        let _ = HANDLER.set(handler);
        if diagnostics::enabled()
            && let Ok(levels) = std::env::var("ZAPIT_GST_DEBUG")
        {
            gstreamer::log::set_threshold_from_string(&levels, true);
        }
    });
}

/// 未显式配置插件路径时，探测构建脚本定向复制的 `gstreamer-plugins/` 并
/// 设置 GST_PLUGIN_SYSTEM_PATH。
///
/// 探测与平台无关，按 exe 位置依次看三处（都是 Windows 开发构建的产物
/// 布局）：exe 旁（分发的 zapit.exe——进程从 target 目录加载了本地副本的
/// libgstreamer 时，按 DLL 位置推导的插件目录会失效）；exe 的上一级
/// （`target/<profile>/deps/` 下的测试二进制）；沿 exe 向上找到的 `build`
/// 目录的上一级（cargo 把测试二进制放在 `target/<profile>/build/…/out/`
/// 时即 `target/<profile>/`，与 build.rs 定位 OUT_DIR 的方式对称）。都不
/// 存在则不设置，沿用 GStreamer 默认搜索路径（Linux 发行版包的常态；自行
/// 构建到自定义前缀时默认路径在 GStreamer 构建期已确定）。不从构建期变量
/// （如 `PKG_CONFIG_PATH`）推导——那是开发环境才有的变量，且会把搜索路径
/// 指向全量系统插件目录。
fn ensure_plugin_path() {
    if std::env::var_os("GST_PLUGIN_SYSTEM_PATH").is_some() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Some(dir) = exe.parent() {
        candidates.push(dir.join("gstreamer-plugins"));
        if let Some(parent) = dir.parent() {
            candidates.push(parent.join("gstreamer-plugins"));
        }
        if let Some(build) = dir
            .ancestors()
            .find(|a| a.file_name().is_some_and(|n| n == "build"))
            && let Some(profile) = build.parent()
        {
            candidates.push(profile.join("gstreamer-plugins"));
        }
    }
    for c in candidates {
        if c.is_dir() {
            // SAFETY：进程内一次性环境设置，发生在 GStreamer 初始化与
            // 生产线程创建之前；进程范围内单次写入。
            let mut paths = vec![c.clone()];
            if let Some(parent) = c.parent() {
                let test_plugins = parent.join("gstreamer-test-plugins");
                if test_plugins.is_dir() {
                    paths.push(test_plugins);
                }
            }
            unsafe {
                match std::env::join_paths(paths) {
                    Ok(value) => std::env::set_var("GST_PLUGIN_SYSTEM_PATH", value),
                    Err(_) => std::env::set_var("GST_PLUGIN_SYSTEM_PATH", &c),
                }
            }
            return;
        }
    }
}
