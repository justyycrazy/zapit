//! media-core 错误分类（PLAN.md §6 错误清单；阶段 3 补齐 RTSP 分类）。
//!
//! 错误可能携带 rtspsrc 调试文本（含 URL）：出站前一律经 `redacted()` 脱敏。

use thiserror::Error;

use crate::util::redact_rtsp_urls;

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

    #[error("RTSP 连接失败（DNS/TCP）: {0}")]
    RtspConnect(String),

    #[error("认证或授权失败: {0}")]
    AuthFailed(String),

    #[error("RTSP 会话失败（DESCRIBE/SETUP/PLAY）: {0}")]
    RtspSession(String),

    #[error("SDP 不存在或不受支持: {0}")]
    SdpUnsupported(String),

    #[error("UDP/TCP Transport 协商失败: {0}")]
    TransportNegotiationFailed(String),

    #[error("RTSP PLAY 成功但无 RTP 数据（{0}s 超时）")]
    PlayNoMedia(u64),

    #[error("RTSP Session 超时: {0}")]
    RtspTimeout(String),

    #[error("生产管线构建失败: {0}")]
    PipelineBuild(String),

    #[error("生产管线运行失败: {0}")]
    PipelineRuntime(String),

    #[error("HLS 输出失败: {0}")]
    HlsOutput(String),
}

impl ProductionError {
    /// 对错误文本中的 rtsp:// URL 做脱敏（保留各变体类型不变）。
    pub fn redacted(self) -> Self {
        fn r(m: &str) -> String {
            redact_rtsp_urls(m)
        }
        match self {
            ProductionError::InvalidConfig(m) => ProductionError::InvalidConfig(r(&m)),
            ProductionError::MulticastJoin(m) => ProductionError::MulticastJoin(r(&m)),
            ProductionError::UdpBind(m) => ProductionError::UdpBind(r(&m)),
            ProductionError::UnsupportedContainer(m) => {
                ProductionError::UnsupportedContainer(r(&m))
            }
            ProductionError::UnsupportedVideoCodec(m) => {
                ProductionError::UnsupportedVideoCodec(r(&m))
            }
            ProductionError::UnsupportedAudioCodec(m) => {
                ProductionError::UnsupportedAudioCodec(r(&m))
            }
            ProductionError::RtspConnect(m) => ProductionError::RtspConnect(r(&m)),
            ProductionError::AuthFailed(m) => ProductionError::AuthFailed(r(&m)),
            ProductionError::RtspSession(m) => ProductionError::RtspSession(r(&m)),
            ProductionError::SdpUnsupported(m) => ProductionError::SdpUnsupported(r(&m)),
            ProductionError::TransportNegotiationFailed(m) => {
                ProductionError::TransportNegotiationFailed(r(&m))
            }
            ProductionError::RtspTimeout(m) => ProductionError::RtspTimeout(r(&m)),
            ProductionError::PipelineBuild(m) => ProductionError::PipelineBuild(r(&m)),
            ProductionError::PipelineRuntime(m) => ProductionError::PipelineRuntime(r(&m)),
            ProductionError::HlsOutput(m) => ProductionError::HlsOutput(r(&m)),
            // 非文本变体原样返回
            other => other,
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacted_preserves_variant_and_masks_url() {
        let e = ProductionError::RtspConnect(
            "could not connect to rtsp://admin:pw@cam:554/x?tok=1".into(),
        );
        let r = e.redacted();
        match r {
            ProductionError::RtspConnect(m) => {
                assert!(!m.contains("admin:pw") && !m.contains("tok=1"));
                assert!(m.contains("rtsp://cam:554/x"));
            }
            other => panic!("变体类型改变: {other:?}"),
        }
    }

    #[test]
    fn redacted_keeps_non_text_variants() {
        let e = ProductionError::MissingStreams;
        assert_eq!(e.clone().redacted(), e);
    }
}
