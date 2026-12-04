//! hls-player 错误类型：Display 提供固定摘要，原始错误仅供受控诊断通道；
//! 应用层再映射为用户安全文案。

use thiserror::Error;

#[derive(Error)]
pub enum PlayerError {
    #[error("播放器初始化失败")]
    MpvInit(String),

    /// 仅日志面（渲染回调只记录日志，不展示该文本）。
    #[error("mpv OpenGL 渲染上下文创建失败: {0}")]
    RenderInit(String),

    /// 仅日志面（draw_video 错误只被上层记录）。
    #[error("GL 资源创建失败: {0}")]
    GlInit(String),

    #[error("加载播放源失败")]
    Load {
        #[source]
        source: libmpv2::Error,
    },

    #[error("播放器运行错误")]
    Runtime(String),
}

impl std::fmt::Debug for PlayerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MpvInit(value) => f
                .debug_tuple("MpvInit")
                .field(&diagnostics::redact_diagnostic_text(value))
                .finish(),
            Self::RenderInit(value) => f
                .debug_tuple("RenderInit")
                .field(&diagnostics::redact_diagnostic_text(value))
                .finish(),
            Self::GlInit(value) => f
                .debug_tuple("GlInit")
                .field(&diagnostics::redact_diagnostic_text(value))
                .finish(),
            Self::Load { source } => f
                .debug_struct("Load")
                .field(
                    "source",
                    &diagnostics::redact_diagnostic_text(&format!("{source:?}")),
                )
                .finish(),
            Self::Runtime(value) => f
                .debug_tuple("Runtime")
                .field(&diagnostics::redact_diagnostic_text(value))
                .finish(),
        }
    }
}

impl From<libmpv2::Error> for PlayerError {
    fn from(e: libmpv2::Error) -> Self {
        diagnostics::diag_error!("mpv 运行期错误: {e}");
        PlayerError::Runtime(e.to_string())
    }
}
