//! 源配置模型（PLAN.md §4，阶段 2 实现 RTP；RTSP 属阶段 3）。

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

/// 负载模式：Auto 自动识别；显式指定仅减少容器猜测，不跳过编码验证。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PayloadMode {
    #[default]
    Auto,
    /// 显式声明 RTP/MPEG-TS（PT 期望 33；仍需 tsdemux caps 验证编码）。
    RtpMpegTs,
}

/// RTP 源配置。
#[derive(Debug, Clone)]
pub struct RtpSourceConfig {
    /// 组播（或单播测试）地址，来自 rtp://host:port。
    pub addr: SocketAddr,
    /// 可选接收网络接口（组播 join 使用的本地接口）。
    pub interface: Option<IpAddr>,
    /// 负载模式。
    pub payload_mode: PayloadMode,
    /// 等待首个 RTP 包的超时（默认 10s）。
    pub receive_timeout: Duration,
    /// 显式端口复用（多接收者同机场景；Windows 上对应 SO_REUSEADDR/REUSEADDR 语义差异由 OS 裁决）。
    pub reuse_addr: bool,
}

impl RtpSourceConfig {
    pub fn from_rtp_url(url: &str) -> Result<Self, crate::ProductionError> {
        let rest = url
            .strip_prefix("rtp://")
            .ok_or_else(|| crate::ProductionError::InvalidConfig(format!("非 rtp:// URL: 协议前缀不匹配")))?;
        // 地址段只取 host:port（阶段 3 RTSP 才有查询参数）
        let addr: SocketAddr = rest
            .parse()
            .map_err(|_| crate::ProductionError::InvalidConfig("rtp:// 地址需形如 host:port".into()))?;
        if addr.port() == 0 {
            return Err(crate::ProductionError::InvalidConfig("端口不能为 0".into()));
        }
        Ok(Self {
            addr,
            interface: None,
            payload_mode: PayloadMode::Auto,
            receive_timeout: Duration::from_secs(10),
            reuse_addr: true,
        })
    }
}

/// 源配置（阶段 3 增加 RTSP 变体）。
#[derive(Debug, Clone)]
pub enum SourceConfig {
    Rtp(RtpSourceConfig),
}

impl SourceConfig {
    /// URI scheme → 连接器选择的静态注册依据。
    pub fn from_url(url: &str) -> Result<Self, crate::ProductionError> {
        if url.starts_with("rtp://") {
            Ok(SourceConfig::Rtp(RtpSourceConfig::from_rtp_url(url)?))
        } else if url.starts_with("rtsp://") {
            Err(crate::ProductionError::InvalidConfig(
                "RTSP 属阶段 3，尚未实现".into(),
            ))
        } else {
            Err(crate::ProductionError::InvalidConfig(
                "不支持的协议（仅 rtp://，阶段 3 增加 rtsp://）".into(),
            ))
        }
    }
}
