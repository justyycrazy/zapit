//! hls-runtime 错误类型。

use thiserror::Error;

#[derive(Debug, Error)]
pub enum HlsError {
    #[error("HTTP 服务绑定失败: {0}")]
    Bind(String),

    #[error("会话创建失败: {0}")]
    SessionCreate(#[source] std::io::Error),

    #[error("会话不存在或已关闭")]
    SessionNotFound,

    #[error("内部错误: {0}")]
    Internal(String),
}
