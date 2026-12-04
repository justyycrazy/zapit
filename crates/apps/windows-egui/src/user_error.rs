use hls_player::PlayerError;
use hls_runtime::HlsError;
use media_core::ProductionError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserError {
    InvalidSource,
    SourceBusy,
    Network,
    ReceiveTimeout,
    InvalidData,
    MissingMedia,
    UnsupportedMedia,
    Authentication,
    TransportNegotiation,
    Session,
    PreparationTimeout,
    MediaProcessing,
    LocalOutput,
    LocalService,
    PlayerInit,
    PlayerLoad,
    Playback,
    Render,
}

impl std::fmt::Display for UserError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::InvalidSource => "源地址或配置无效，请检查后重试。",
            Self::SourceBusy => "当前正在切换播放状态，请稍后重试。",
            Self::Network => "无法连接或接收源数据，请检查网络、端口占用和防火墙设置。",
            Self::ReceiveTimeout => "接收媒体数据超时，请检查源是否在线。",
            Self::InvalidData => "无法识别源数据格式。",
            Self::MissingMedia => "源已连接，但未收到可用的音视频数据。",
            Self::UnsupportedMedia => "源的媒体格式不受支持。",
            Self::Authentication => "认证失败，请检查用户名和密码。",
            Self::TransportNegotiation => "传输方式协商失败，请切换 TCP/UDP 后重试。",
            Self::Session => "无法建立播放会话，请检查源地址或稍后重试。",
            Self::PreparationTimeout => "准备播放超时，请检查源后重试。",
            Self::MediaProcessing => "媒体处理失败，请重试。",
            Self::LocalOutput => "无法写入本地播放数据，请检查临时目录权限和可用空间。",
            Self::LocalService => "无法初始化本地播放服务，请检查临时目录权限后重启。",
            Self::PlayerInit => "播放器初始化失败，请确认运行组件完整后重试。",
            Self::PlayerLoad => "无法加载播放内容，请检查源地址后重试。",
            Self::Playback => "播放中断，请重试。",
            Self::Render => "视频显示初始化失败，请重试或更新显卡驱动。",
        };
        f.write_str(message)
    }
}

impl From<&ProductionError> for UserError {
    fn from(error: &ProductionError) -> Self {
        match error {
            ProductionError::InvalidConfig(_) => Self::InvalidSource,
            ProductionError::MulticastJoin(_) | ProductionError::UdpBind(_) => Self::Network,
            ProductionError::ReceiveTimeout(_) | ProductionError::RtspTimeout(_) => {
                Self::ReceiveTimeout
            }
            ProductionError::RtpStructureInvalid(_) | ProductionError::TsStructureInvalid(_) => {
                Self::InvalidData
            }
            ProductionError::MissingStreams | ProductionError::PlayNoMedia(_) => Self::MissingMedia,
            ProductionError::UnsupportedContainer(_)
            | ProductionError::UnsupportedVideoCodec(_)
            | ProductionError::UnsupportedAudioCodec(_)
            | ProductionError::SdpUnsupported(_) => Self::UnsupportedMedia,
            ProductionError::RtspConnect(_) => Self::Network,
            ProductionError::AuthFailed(_) => Self::Authentication,
            ProductionError::RtspSession(_) => Self::Session,
            ProductionError::TransportNegotiationFailed(_) => Self::TransportNegotiation,
            ProductionError::PipelineBuild(_) | ProductionError::PipelineRuntime(_) => {
                Self::MediaProcessing
            }
            ProductionError::HlsOutput(_) => Self::LocalOutput,
        }
    }
}

impl From<ProductionError> for UserError {
    fn from(error: ProductionError) -> Self {
        Self::from(&error)
    }
}

impl From<&HlsError> for UserError {
    fn from(error: &HlsError) -> Self {
        match error {
            HlsError::Bind(_) | HlsError::Internal(_) => Self::LocalService,
            HlsError::SessionCreate(_) => Self::LocalOutput,
            HlsError::SessionNotFound => Self::Session,
        }
    }
}

impl From<HlsError> for UserError {
    fn from(error: HlsError) -> Self {
        Self::from(&error)
    }
}

impl From<&PlayerError> for UserError {
    fn from(error: &PlayerError) -> Self {
        match error {
            PlayerError::MpvInit(_) => Self::PlayerInit,
            PlayerError::RenderInit(_) | PlayerError::GlInit(_) => Self::Render,
            PlayerError::Load { .. } => Self::PlayerLoad,
            PlayerError::Runtime(_) => Self::Playback,
        }
    }
}

impl From<PlayerError> for UserError {
    fn from(error: PlayerError) -> Self {
        Self::from(&error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_production_error_has_a_safe_user_message() {
        let errors = vec![
            ProductionError::InvalidConfig("secret".into()),
            ProductionError::MulticastJoin("secret".into()),
            ProductionError::UdpBind("secret".into()),
            ProductionError::ReceiveTimeout(10),
            ProductionError::RtpStructureInvalid(8),
            ProductionError::TsStructureInvalid(8),
            ProductionError::MissingStreams,
            ProductionError::UnsupportedContainer("secret".into()),
            ProductionError::UnsupportedVideoCodec("secret".into()),
            ProductionError::UnsupportedAudioCodec("secret".into()),
            ProductionError::RtspConnect("secret".into()),
            ProductionError::AuthFailed("secret".into()),
            ProductionError::RtspSession("secret".into()),
            ProductionError::SdpUnsupported("secret".into()),
            ProductionError::TransportNegotiationFailed("secret".into()),
            ProductionError::PlayNoMedia(12),
            ProductionError::RtspTimeout("secret".into()),
            ProductionError::PipelineBuild("secret".into()),
            ProductionError::PipelineRuntime("secret".into()),
            ProductionError::HlsOutput("secret".into()),
        ];
        for error in errors {
            let message = UserError::from(&error).to_string();
            for forbidden in [
                "secret",
                "rtsp://",
                "http://",
                "GStreamer",
                "mpv",
                "HLS",
                "DevHls",
                "管线",
                "内部错误",
            ] {
                assert!(!message.contains(forbidden), "不安全文案: {message}");
            }
        }
    }

    #[test]
    fn runtime_and_player_errors_do_not_forward_payloads() {
        let errors = [
            UserError::from(&HlsError::Bind("secret".into())),
            UserError::from(&HlsError::SessionCreate(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "secret",
            ))),
            UserError::from(&HlsError::SessionNotFound),
            UserError::from(&HlsError::Internal("secret".into())),
            UserError::from(&PlayerError::MpvInit("secret".into())),
            UserError::from(&PlayerError::RenderInit("secret".into())),
            UserError::from(&PlayerError::GlInit("secret".into())),
            UserError::from(&PlayerError::Runtime("secret".into())),
        ];
        for error in errors {
            assert!(!error.to_string().contains("secret"));
        }
    }
}
