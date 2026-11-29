//! hls-player 错误类型：保留来源与上下文，不吞错。

use thiserror::Error;

#[derive(Debug, Error)]
pub enum PlayerError {
    #[error("libmpv 初始化失败: {0}")]
    MpvInit(String),

    #[error("mpv OpenGL 渲染上下文创建失败: {0}")]
    RenderInit(String),

    #[error("GL 资源创建失败: {0}")]
    GlInit(String),

    #[error("加载播放源失败")]
    Load {
        #[source]
        source: libmpv2::Error,
    },

    #[error("mpv 运行期错误: {0}")]
    Runtime(String),
}

impl From<libmpv2::Error> for PlayerError {
    fn from(e: libmpv2::Error) -> Self {
        PlayerError::Runtime(e.to_string())
    }
}
