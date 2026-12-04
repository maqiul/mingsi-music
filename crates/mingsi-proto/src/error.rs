//! 面向宿主上层的领域错误：把线格式错误码收敛成可决策的类型。

use thiserror::Error;

use crate::rpc::{ErrorKind, RpcError, RpcErrorCode};

#[derive(Debug, Error)]
pub enum SourceError {
    /// 需要登录或登录已失效。内层那句「为什么」(压根没登录过,还是平台判死了这张票)
    /// 要随 Display 一起打出去,不能只留下一句「需要登录」。
    #[error("需要登录: {0}")]
    Login(String),
    #[error("资源不存在")]
    NotFound(String),
    #[error("触发限流，请稍后重试")]
    RateLimit(String),
    #[error("该音源不支持此能力")]
    Unsupported(String),
    #[error("网络错误: {0}")]
    Network(String),
    /// 会员权益、地域限制或隐私限制
    #[error("无权限: {0}")]
    Permission(String),
    #[error("临时故障: {0}")]
    Transient(String),
    #[error("协议错误: {0}")]
    Protocol(String),
    #[error("已取消")]
    Canceled,
    #[error("音源不可用: {0}")]
    Unavailable(String),
    #[error("{0}")]
    Other(String),
}

impl SourceError {
    /// 与宿主约定一致：只按 `error.code` 分类，`message` 作为安全短句展示，
    /// `data` 不参与决策。未知码归入 Other，不猜测语义。
    pub fn from_rpc(err: RpcError) -> Self {
        let message = err.message;
        match RpcErrorCode::from_code(err.code) {
            Some(RpcErrorCode::Login) => Self::Login(message),
            Some(RpcErrorCode::NotFound) => Self::NotFound(message),
            Some(RpcErrorCode::RateLimit) => Self::RateLimit(message),
            Some(RpcErrorCode::Unsupported) => Self::Unsupported(message),
            Some(RpcErrorCode::Network) => Self::Network(message),
            Some(RpcErrorCode::Permission) => Self::Permission(message),
            Some(RpcErrorCode::Transient) => Self::Transient(message),
            Some(RpcErrorCode::Protocol) => Self::Protocol(message),
            Some(RpcErrorCode::Canceled) => Self::Canceled,
            Some(RpcErrorCode::Unavailable) => Self::Unavailable(message),
            Some(RpcErrorCode::MethodNotFound) => Self::Unsupported(message),
            Some(RpcErrorCode::InvalidParams) | Some(RpcErrorCode::Internal) | None => {
                Self::Other(message)
            }
        }
    }

    pub fn to_rpc(&self) -> RpcError {
        let code = match self {
            Self::Login(_) => RpcErrorCode::Login,
            Self::NotFound(_) => RpcErrorCode::NotFound,
            Self::RateLimit(_) => RpcErrorCode::RateLimit,
            Self::Unsupported(_) => RpcErrorCode::Unsupported,
            Self::Network(_) => RpcErrorCode::Network,
            Self::Permission(_) => RpcErrorCode::Permission,
            Self::Transient(_) => RpcErrorCode::Transient,
            Self::Protocol(_) => RpcErrorCode::Protocol,
            Self::Canceled => RpcErrorCode::Canceled,
            Self::Unavailable(_) => RpcErrorCode::Unavailable,
            Self::Other(_) => RpcErrorCode::Unavailable,
        };
        RpcError::new(code, self.to_string())
    }

    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Login(_) => ErrorKind::Login,
            Self::NotFound(_) => ErrorKind::NotFound,
            Self::RateLimit(_) => ErrorKind::RateLimit,
            Self::Unsupported(_) => ErrorKind::Unsupported,
            Self::Network(_) => ErrorKind::Network,
            Self::Permission(_) => ErrorKind::Permission,
            Self::Transient(_) => ErrorKind::Transient,
            Self::Protocol(_) => ErrorKind::Protocol,
            Self::Canceled => ErrorKind::Canceled,
            Self::Unavailable(_) => ErrorKind::Unavailable,
            Self::Other(_) => ErrorKind::Unknown,
        }
    }

    /// 播放链路容错：解析失败时是否直接跳下一首。
    /// 权限与不存在是曲目本身的问题，跳过合理；限流与网络是全局问题，
    /// 连续跳会把整个队列烧穿，应停下让用户处理。
    pub fn should_skip_track(&self) -> bool {
        !matches!(self, Self::RateLimit(_) | Self::Network(_) | Self::Canceled)
    }
}

impl From<RpcError> for SourceError {
    fn from(value: RpcError) -> Self {
        Self::from_rpc(value)
    }
}
