//! JSON-RPC 2.0 信封与错误码分类。

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 请求 ID。协议约定宿主侧用 `h:N`、插件侧用 `p:N` 字符串，避免双向撞号。
/// 同时容忍数字 ID，便于对接其它实现。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Id {
    Str(String),
    Num(i64),
}

impl Id {
    pub fn next_host(seq: u64) -> Self {
        Id::Str(format!("h:{seq}"))
    }

    pub fn next_plugin(seq: u64) -> Self {
        Id::Str(format!("p:{seq}"))
    }
}

impl std::fmt::Display for Id {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Id::Str(s) => f.write_str(s),
            Id::Num(n) => write!(f, "{n}"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub jsonrpc: &'static str,
    pub id: Id,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl Request {
    pub fn new(id: Id, method: impl Into<String>, params: Value) -> Self {
        let params = if params.is_null() { None } else { Some(params) };
        Self {
            jsonrpc: "2.0",
            id,
            method: method.into(),
            params,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Notification {
    pub jsonrpc: &'static str,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl Notification {
    pub fn new(method: impl Into<String>, params: Value) -> Self {
        let params = if params.is_null() { None } else { Some(params) };
        Self {
            jsonrpc: "2.0",
            method: method.into(),
            params,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub jsonrpc: &'static str,
    pub id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl Response {
    pub fn ok(id: Id, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: Id, error: RpcError) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(error),
        }
    }
}

/// 对端送来的消息。
///
/// 判别必须手工做，不能用 `#[serde(untagged)]`：`Response` 的 `result`/`error` 都是可选的，
/// 一个只带 `id` + `method` 的请求会被 untagged 按顺序先匹配成「两者皆空的响应」，
/// 于是整条双向调用直接哑火。这里按 JSON-RPC 2.0 的字段规则分派：
/// 有 `method` 且有 `id` 是请求，有 `method` 无 `id` 是通知，无 `method` 有 `id` 是响应。
#[derive(Debug, Clone)]
pub enum Incoming {
    Request(Request),
    Response {
        id: Id,
        outcome: Result<Value, RpcError>,
    },
    Notification(Notification),
}

#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error("JSON 解析失败: {0}")]
    Json(#[from] serde_json::Error),
    #[error("消息既无 method 也无 id，不是合法 JSON-RPC 消息")]
    Undiscriminated,
    #[error("响应缺少 id")]
    ResponseWithoutId,
}

/// 判别用的宽松视图。字段全可选，靠存在性分派。
#[derive(Debug, Default, Deserialize)]
struct Shape {
    #[serde(default)]
    id: Option<Id>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    params: Option<Value>,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<RpcError>,
}

impl Incoming {
    pub fn parse(raw: &str) -> Result<Self, ParseError> {
        let shape: Shape = serde_json::from_str(raw)?;
        match (shape.id, shape.method) {
            (Some(id), Some(method)) => Ok(Incoming::Request(Request {
                jsonrpc: "2.0",
                id,
                method,
                params: shape.params,
            })),
            (None, Some(method)) => Ok(Incoming::Notification(Notification {
                jsonrpc: "2.0",
                method,
                params: shape.params,
            })),
            (Some(id), None) => {
                let outcome = match shape.error {
                    Some(err) => Err(err),
                    None => Ok(shape.result.unwrap_or(Value::Null)),
                };
                Ok(Incoming::Response { id, outcome })
            }
            (None, None) => Err(ParseError::Undiscriminated),
        }
    }
}

/// 标准 JSON-RPC 错误对象。协议文档 §9 明确 `data.kind` / `retryAfterMs` 不参与宿主分类，
/// 因此这里只保留 code 与 message，`data` 原样透传以便日志排查。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: RpcErrorCode, message: impl Into<String>) -> Self {
        Self {
            code: code as i64,
            message: message.into(),
            data: None,
        }
    }

    pub fn kind(&self) -> ErrorKind {
        RpcErrorCode::from_code(self.code).map_or(ErrorKind::Unknown, |c| c.kind())
    }
}

/// 展示为 `[code] message`。`data` 可能含平台细节，不进 Display，
/// 需要时由调用方按需读 `err.data` 记日志。
impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

/// 分类表取自 `SOURCE_PLUGIN_PROTOCOL.md` §9 (宿主 `plugin/source.go:classify` 的实际映射)。
///
/// 注意: `PLUGIN_GUIDE.md` §9 给的是另一套对应关系(-32002/-32003 互换、-32005 当作
/// 「未实现」、-32007 当作「写冲突」), 两份文档互相矛盾。本实现以协议文档为准,
/// 因为 §16 声明该表对应当前可互操作的宿主代码, 且核对日期更新。
#[repr(i64)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcErrorCode {
    /// 登录需要 / 写令牌无效
    Login = -32001,
    NotFound = -32002,
    RateLimit = -32003,
    Unsupported = -32004,
    Network = -32005,
    Permission = -32006,
    Transient = -32007,
    /// 协议错误，宿主也用于会话 revision 冲突
    Protocol = -32008,
    Canceled = -32009,
    Unavailable = -32010,
    MethodNotFound = -32601,
    InvalidParams = -32602,
    Internal = -32603,
}

impl RpcErrorCode {
    pub fn from_code(code: i64) -> Option<Self> {
        Some(match code {
            -32001 => Self::Login,
            -32002 => Self::NotFound,
            -32003 => Self::RateLimit,
            -32004 => Self::Unsupported,
            -32005 => Self::Network,
            -32006 => Self::Permission,
            -32007 => Self::Transient,
            -32008 => Self::Protocol,
            -32009 => Self::Canceled,
            -32010 => Self::Unavailable,
            -32601 => Self::MethodNotFound,
            -32602 => Self::InvalidParams,
            -32603 => Self::Internal,
            _ => return None,
        })
    }

    pub fn kind(self) -> ErrorKind {
        match self {
            Self::Login => ErrorKind::Login,
            Self::NotFound => ErrorKind::NotFound,
            Self::RateLimit => ErrorKind::RateLimit,
            Self::Unsupported => ErrorKind::Unsupported,
            Self::Network => ErrorKind::Network,
            Self::Permission => ErrorKind::Permission,
            Self::Transient => ErrorKind::Transient,
            Self::Protocol => ErrorKind::Protocol,
            Self::Canceled => ErrorKind::Canceled,
            Self::Unavailable => ErrorKind::Unavailable,
            Self::MethodNotFound | Self::InvalidParams | Self::Internal => ErrorKind::Protocol,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Login,
    NotFound,
    RateLimit,
    Unsupported,
    Network,
    Permission,
    Transient,
    Protocol,
    Canceled,
    Unavailable,
    Unknown,
}

impl ErrorKind {
    /// UI 决策：是否值得自动跳下一首、是否提示重新登录。
    pub fn retryable(self) -> bool {
        matches!(self, Self::Transient | Self::RateLimit | Self::Network)
    }

    pub fn needs_login(self) -> bool {
        matches!(self, Self::Login)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_with_empty_result_is_not_mistaken_for_response() {
        // untagged 判别会在这里出错：Response 的 result/error 皆可选。
        let raw = r#"{"jsonrpc":"2.0","id":"h:1","method":"initialize","params":{}}"#;
        assert!(matches!(
            Incoming::parse(raw).unwrap(),
            Incoming::Request(_)
        ));
    }

    #[test]
    fn notification_has_no_id() {
        let raw = r#"{"jsonrpc":"2.0","method":"initialized","params":{"generation":1}}"#;
        let Incoming::Notification(n) = Incoming::parse(raw).unwrap() else {
            panic!("expected notification");
        };
        assert_eq!(n.method, "initialized");
    }

    #[test]
    fn response_carries_error_outcome() {
        let raw = r#"{"jsonrpc":"2.0","id":"p:3","error":{"code":-32001,"message":"需要登录"}}"#;
        let Incoming::Response { id, outcome } = Incoming::parse(raw).unwrap() else {
            panic!("expected response");
        };
        assert_eq!(id, Id::Str("p:3".into()));
        let err = outcome.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Login);
    }

    #[test]
    fn numeric_id_from_other_implementations_is_accepted() {
        let raw = r#"{"jsonrpc":"2.0","id":7,"result":{"ok":true}}"#;
        let Incoming::Response { id, outcome } = Incoming::parse(raw).unwrap() else {
            panic!("expected response");
        };
        assert_eq!(id, Id::Num(7));
        assert_eq!(outcome.unwrap()["ok"], true);
    }

    #[test]
    fn bare_object_is_rejected() {
        assert!(matches!(
            Incoming::parse("{}").unwrap_err(),
            ParseError::Undiscriminated
        ));
    }

    #[test]
    fn error_code_taxonomy_follows_protocol_doc_section_9() {
        assert_eq!(
            RpcErrorCode::from_code(-32002).unwrap().kind(),
            ErrorKind::NotFound
        );
        assert_eq!(
            RpcErrorCode::from_code(-32004).unwrap().kind(),
            ErrorKind::Unsupported
        );
        assert_eq!(
            RpcErrorCode::from_code(-32010).unwrap().kind(),
            ErrorKind::Unavailable
        );
        assert!(RpcErrorCode::from_code(-32003).unwrap().kind().retryable());
        assert!(!RpcErrorCode::from_code(-32006).unwrap().kind().retryable());
        assert_eq!(RpcErrorCode::from_code(-31337), None);
    }
}
