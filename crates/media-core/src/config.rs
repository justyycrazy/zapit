//! 源配置模型（RTP + RTSP）。
//!
//! RTSP URL 可能含账号/会话授权参数：内存中保留服务器要求的原始 URL
//! （不重排/删除/重编码查询参数）；展示与日志一律经 `util::sanitize_rtsp_url` 脱敏。

use std::time::Duration;

use crate::util::sanitize_rtsp_url;

/// 负载模式：Auto 自动识别；显式指定仅减少容器猜测，不跳过编码验证。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PayloadMode {
    #[default]
    Auto,
    /// 显式声明 RTP/MPEG-TS（PT 期望 33；仍需 tsdemux caps 验证编码）。
    RtpMpegTs,
}

/// RTSP Transport 配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransportMode {
    /// rtspsrc 默认：TCP 与 UDP 均可，由服务器协商。
    #[default]
    Auto,
    /// 强制 RTP/RTCP interleaved over TCP。
    Tcp,
    /// 强制独立 RTP/RTCP UDP 传输。
    Udp,
}

impl TransportMode {
    /// rtspsrc `protocols` 属性值（GstRTSPLowerTrans flags 昵称）。
    pub fn protocols_str(self) -> &'static str {
        match self {
            TransportMode::Auto => "udp+tcp",
            TransportMode::Tcp => "tcp",
            TransportMode::Udp => "udp",
        }
    }
}

/// RTP 源配置。
#[derive(Debug, Clone)]
pub struct RtpSourceConfig {
    /// 组播（或单播测试）地址，来自 rtp://host:port。
    pub addr: std::net::SocketAddr,
    /// 可选接收网络接口（组播 join 使用的本地接口）。
    pub interface: Option<std::net::IpAddr>,
    /// 负载模式。
    pub payload_mode: PayloadMode,
    /// 等待首个 RTP 包的超时（默认 10s）。
    pub receive_timeout: Duration,
    /// 播放中最后一个 RTP 包后的断流超时（默认 12s）。
    pub media_timeout: Duration,
    /// 端口复用（SO_REUSEADDR）：组播地址默认开启——同机多个接收者（如两个
    /// 实例同看一组）可绑同一端口，各自收到完整数据；单播地址默认关闭——
    /// 同端口已有接收者时绑定立即失败，而不是两边都"正常"却只有一边收到
    /// 数据（单播只会投递给其中一个接收者）。
    pub reuse_addr: bool,
}

impl RtpSourceConfig {
    /// 地址是否为组播地址。
    pub fn is_multicast(&self) -> bool {
        self.addr.ip().is_multicast()
    }

    pub fn from_rtp_url(url: &str) -> Result<Self, crate::ProductionError> {
        let rest = url.strip_prefix("rtp://").ok_or_else(|| {
            crate::ProductionError::InvalidConfig("非 rtp:// URL: 协议前缀不匹配".into())
        })?;
        let addr: std::net::SocketAddr = rest.parse().map_err(|_| {
            crate::ProductionError::InvalidConfig("rtp:// 地址需形如 host:port".into())
        })?;
        if addr.port() == 0 {
            return Err(crate::ProductionError::InvalidConfig("端口不能为 0".into()));
        }
        if !addr.is_ipv4() {
            return Err(crate::ProductionError::InvalidConfig(
                "RTP 当前仅支持 IPv4 地址".into(),
            ));
        }
        Ok(Self {
            addr,
            interface: None,
            payload_mode: PayloadMode::Auto,
            receive_timeout: Duration::from_secs(10),
            media_timeout: Duration::from_secs(12),
            reuse_addr: addr.ip().is_multicast(),
        })
    }
}

/// RTSP 源配置。
#[derive(Clone)]
pub struct RtspSourceConfig {
    /// 服务器要求的原始 RTSP URL（可能含敏感授权参数；仅内存保留，不落日志）。
    pub url: String,
    /// 传输方式：Auto/Tcp/Udp。
    pub transport: TransportMode,
    /// 负载模式（显式 RtpMpegTs 仅减少容器猜测）。
    pub payload_mode: PayloadMode,
    /// PLAY 成功后等待实际 RTP 数据的超时（默认 12s）。
    pub media_timeout: Duration,
    /// 认证用户名（经 rtspsrc user-id/user-pw 传入，不进 URL、不落日志）。
    /// 服务器 401 时 rtspsrc 无法交互询问；VLC 可弹窗，这里需要显式提供。
    pub user_id: Option<String>,
    /// 认证密码。
    pub user_pw: Option<String>,
}

fn validate_rtsp_authority(rest: &str) -> Result<(), &'static str> {
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    if host_port.is_empty() {
        return Err("缺少主机");
    }

    let valid_port = |port: &str| {
        !port.is_empty()
            && port.bytes().all(|b| b.is_ascii_digit())
            && port.parse::<u16>().is_ok_and(|port| port != 0)
    };
    let host = if let Some(bracketed) = host_port.strip_prefix('[') {
        let Some(end) = bracketed.find(']') else {
            return Err("的 IPv6 主机缺少右方括号");
        };
        let host = &bracketed[..end];
        if host.parse::<std::net::Ipv6Addr>().is_err() {
            return Err("的 IPv6 主机非法");
        }
        let suffix = &bracketed[end + 1..];
        if !suffix.is_empty() && !suffix.strip_prefix(':').is_some_and(&valid_port) {
            return Err("端口非法");
        }
        host
    } else if host_port.matches(':').count() > 1 {
        return Err("的 IPv6 主机必须使用方括号");
    } else if let Some((host, port)) = host_port.rsplit_once(':') {
        if !valid_port(port) {
            return Err("端口非法");
        }
        host
    } else {
        host_port
    };

    if host.is_empty() {
        return Err("缺少主机");
    }
    if host
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '\\' | '[' | ']' | '@'))
    {
        return Err("主机非法");
    }
    Ok(())
}

impl std::fmt::Debug for RtspSourceConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtspSourceConfig")
            .field("url", &sanitize_rtsp_url(&self.url))
            .field("transport", &self.transport)
            .field("payload_mode", &self.payload_mode)
            .field("media_timeout", &self.media_timeout)
            .field("user_id", &self.user_id.as_ref().map(|_| "<redacted>"))
            .field("user_pw", &self.user_pw.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl RtspSourceConfig {
    pub fn from_rtsp_url(url: &str) -> Result<Self, crate::ProductionError> {
        let rest = url.strip_prefix("rtsp://").ok_or_else(|| {
            crate::ProductionError::InvalidConfig("非 rtsp:// URL: 协议前缀不匹配".into())
        })?;
        validate_rtsp_authority(rest).map_err(|reason| {
            crate::ProductionError::InvalidConfig(format!(
                "RTSP 地址{reason}: {}",
                sanitize_rtsp_url(url)
            ))
        })?;
        Ok(Self {
            url: url.to_string(),
            transport: TransportMode::Auto,
            payload_mode: PayloadMode::Auto,
            media_timeout: Duration::from_secs(12),
            user_id: None,
            user_pw: None,
        })
    }

    /// 脱敏摘要（UI/日志安全）。
    pub fn display(&self) -> String {
        sanitize_rtsp_url(&self.url)
    }
}

/// 源配置。
#[derive(Debug, Clone)]
pub enum SourceConfig {
    Rtp(RtpSourceConfig),
    Rtsp(RtspSourceConfig),
}

impl SourceConfig {
    /// URI scheme → 连接器选择的静态注册依据。
    pub fn from_url(url: &str) -> Result<Self, crate::ProductionError> {
        if url.starts_with("rtp://") {
            Ok(SourceConfig::Rtp(RtpSourceConfig::from_rtp_url(url)?))
        } else if url.starts_with("rtsp://") {
            Ok(SourceConfig::Rtsp(RtspSourceConfig::from_rtsp_url(url)?))
        } else {
            Err(crate::ProductionError::InvalidConfig(
                "不支持的协议（支持 rtp:// 与 rtsp://）".into(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rtp_url() {
        let cfg = SourceConfig::from_url("rtp://239.255.0.1:1025").expect("合法 rtp URL");
        let SourceConfig::Rtp(r) = cfg else {
            panic!("应为 RTP 变体");
        };
        assert_eq!(r.addr.to_string(), "239.255.0.1:1025");
    }

    #[test]
    fn multicast_url_enables_port_reuse() {
        let cfg = RtpSourceConfig::from_rtp_url("rtp://239.255.0.1:1025").expect("合法 rtp URL");
        assert!(cfg.is_multicast());
        assert!(cfg.reuse_addr, "组播地址默认复用端口");
    }

    #[test]
    fn unicast_url_disables_port_reuse() {
        let cfg = RtpSourceConfig::from_rtp_url("rtp://127.0.0.1:5004").expect("合法 rtp URL");
        assert!(!cfg.is_multicast());
        assert!(!cfg.reuse_addr, "单播地址默认不复用端口");
    }

    #[test]
    fn parses_rtsp_url_with_credentials() {
        let cfg = SourceConfig::from_url("rtsp://admin:secret123@192.0.2.10:554/cam?token=abc")
            .expect("合法 rtsp URL");
        let SourceConfig::Rtsp(r) = cfg else {
            panic!("应为 RTSP 变体");
        };
        // 原始 URL 在内存保留（服务器要求的形态）
        assert_eq!(r.url, "rtsp://admin:secret123@192.0.2.10:554/cam?token=abc");
        // 脱敏摘要不含凭据与查询参数
        let d = r.display();
        assert!(!d.contains("secret123"));
        assert!(!d.contains("token=abc"));
        assert!(d.starts_with("rtsp://192.0.2.10:554/cam"));
    }

    #[test]
    fn rejects_rtsp_without_host() {
        assert!(SourceConfig::from_url("rtsp://").is_err());
        assert!(SourceConfig::from_url("rtsp://?token=1").is_err());
    }

    #[test]
    fn rejects_ipv6_rtp_until_supported() {
        assert!(RtpSourceConfig::from_rtp_url("rtp://[::1]:5004").is_err());
    }

    #[test]
    fn rejects_empty_or_invalid_rtsp_host() {
        for url in [
            "rtsp://:554/x",
            "rtsp://user:pw@/x",
            "rtsp://user:pw@:554/x",
            "rtsp://host:0/x",
            "rtsp://host:not-a-port/x",
            "rtsp://::1/x",
        ] {
            assert!(SourceConfig::from_url(url).is_err(), "应拒绝 {url}");
        }
        assert!(SourceConfig::from_url("rtsp://[::1]:554/x").is_ok());
    }

    #[test]
    fn debug_redacts_rtsp_credentials_and_query() {
        let mut cfg = RtspSourceConfig::from_rtsp_url(
            "rtsp://url-user:url-pass@example.com:554/live?token=secret",
        )
        .expect("合法 RTSP URL");
        cfg.user_id = Some("private-user".into());
        cfg.user_pw = Some("private-pass".into());
        let debug = format!("{cfg:?}");
        for secret in [
            "url-user",
            "url-pass",
            "token=secret",
            "private-user",
            "private-pass",
        ] {
            assert!(!debug.contains(secret), "Debug 泄漏 {secret}: {debug}");
        }
    }

    #[test]
    fn rejects_unknown_scheme() {
        assert!(SourceConfig::from_url("http://example.com/x").is_err());
        assert!(SourceConfig::from_url("udp://1.2.3.4:5").is_err());
    }
}
