//! media-core 错误分类（PLAN.md §6 错误清单，阶段 2 覆盖 RTP 部分）。

use thiserror::Error;

/// 生产核心错误：保留来源上下文，UI 层负责中文摘要与脱敏。
#[derive(Debug, Error, PartialEq, Clone)]
pub enum ProductionError {
    #[error("地址或配置非法: {0}")]
    InvalidConfig(String),

    #[error("网络接口或组播加入失败: {0}")]
    MulticastJoin(String),

    #[error("UDP 绑定失败: {0}")]
    UdpBind(String),

    #[error("RTP 接收超时（{0}s 内无数据）")]
    ReceiveTimeout(u64),

    #[error("RTP 结构不成立（{0} 个包内无有效 RTP 头）")]
    RtpStructureInvalid(u32),

    #[error("容器无法识别（{0} 个 RTP 包内无 MPEG-TS 结构）")]
    TsStructureInvalid(u32),

    #[error("缺少必要的流信息（等待音视频流超时）")]
    MissingStreams,

    #[error("不支持的容器: {0}")]
    UnsupportedContainer(String),

    #[error("不支持的视频编码: {0}")]
    UnsupportedVideoCodec(String),

    #[error("不支持的音频编码: {0}")]
    UnsupportedAudioCodec(String),

    #[error("生产管线构建失败: {0}")]
    PipelineBuild(String),

    #[error("生产管线运行失败: {0}")]
    PipelineRuntime(String),

    #[error("HLS 输出失败: {0}")]
    HlsOutput(String),
}

impl From<gstreamer::glib::Error> for ProductionError {
    fn from(e: gstreamer::glib::Error) -> Self {
        ProductionError::PipelineRuntime(format!("{e}"))
    }
}

impl From<gstreamer::glib::BoolError> for ProductionError {
    fn from(e: gstreamer::glib::BoolError) -> Self {
        ProductionError::PipelineBuild(format!("{e}"))
    }
}

impl From<gstreamer::PadLinkError> for ProductionError {
    fn from(e: gstreamer::PadLinkError) -> Self {
        ProductionError::PipelineBuild(format!("pad 链接失败: {e}"))
    }
}
