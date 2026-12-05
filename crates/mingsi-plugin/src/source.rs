//! 音源能力契约：插件要实现什么、宿主提供什么。
//!
//! 这是上游 Go 版 `source.Source` 接口的 Rust 投影。方法一律返回 `Result<_, SourceError>`，
//! 未实现的能力走默认实现返回 [`SourceError::Unsupported`]，宿主据此隐藏入口而不是崩掉。

use std::sync::Arc;

use serde_json::Value;

use mingsi_proto::error::SourceError;
use mingsi_proto::rpc::Id;
use mingsi_proto::types::*;

use crate::transport::{CancellationToken, Connection, TransportError};

/// 一次调用的上下文。持有连接是为了在 handler 内部**反向调用宿主**——
/// 典型场景是 `auth_login` 里嵌套 `host.webview.open`，所以这里直接暴露类型化助手。
pub struct Call {
    pub params: Value,
    pub cancel: CancellationToken,
    pub(crate) conn: Arc<Connection>,
}

impl Call {
    pub fn new(params: Value, cancel: CancellationToken, conn: Arc<Connection>) -> Self {
        Self {
            params,
            cancel,
            conn,
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub fn reply(&self, id: &Id, outcome: Result<Value, SourceError>) {
        let mapped = outcome.map_err(|e| e.to_rpc());
        let _ = self.conn.respond(id, mapped);
    }

    /// 反向调用宿主。默认 60 秒预算，登录窗口一类的长调用由调用方自己放宽。
    pub fn host(&self, method: &str, params: Value) -> Result<Value, SourceError> {
        self.conn
            .request(method, params, crate::transport::DEFAULT_TIMEOUT)
            .map_err(map_transport)
    }

    /// 复制一个**只用来反向调用宿主**的上下文：不带原入参，也不共享原取消令牌。
    ///
    /// 存在理由：只有 [`Source::auth_login`] 与 [`Source::on_ready`] 能拿到 `Call`，
    /// 而宿主可能在之后的 `source.auth.persistSession` 才下发新的写令牌。插件把这份快照
    /// 存起来即可在那个时机继续调用 `host.*`。代价是多持有一个连接引用，进程退出前
    /// 不必显式释放（连接断开后请求自然失败）。
    pub fn detached(&self) -> Call {
        Call::new(Value::Null, CancellationToken::new(), self.conn.clone())
    }
}

pub(crate) fn map_transport(e: TransportError) -> SourceError {
    match e {
        TransportError::Remote(err) => SourceError::from_rpc(err),
        TransportError::Timeout => SourceError::Canceled,
        TransportError::Closed => SourceError::Unavailable("宿主连接已断开".into()),
        TransportError::Protocol(m) => SourceError::Protocol(m),
        TransportError::Io(e) => SourceError::Network(e.to_string()),
    }
}

// ---------------------------------------------------------------------------
// 参数
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginParams {
    pub kind: String,
    pub attempt_id: String,
    /// 宿主在本次调用前签发,仅本次可用,插件不得保留或复用。
    pub write_token: String,
    /// 宿主在说「这一次不必用户在场」:引擎自动续期时置真,托管浏览器会先试无头一轮。
    /// 插件能做的只有把它原样带到 `host.webview.open` 里去。
    #[serde(default)]
    pub silent: bool,
}

#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchParams {
    pub query: String,
    #[serde(default)]
    pub cursor: String,
    #[serde(default)]
    pub limit: u32,
}

#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PageParams {
    #[serde(default)]
    pub cursor: String,
    #[serde(default)]
    pub limit: u32,
}

#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistListParams {
    #[serde(default)]
    pub kind: Option<PlaylistKind>,
    #[serde(default)]
    pub cursor: String,
    #[serde(default)]
    pub limit: u32,
}

#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DetailParams {
    pub r#ref: EntityRef,
    #[serde(default)]
    pub section: Option<String>,
    #[serde(default)]
    pub cursor: String,
    #[serde(default)]
    pub limit: u32,
}

#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportParams {
    pub collection: CollectionRef,
    /// 宿主生成的关联 ID，插件不决定提交。
    pub run_id: String,
    #[serde(default)]
    pub cursor: String,
    #[serde(default)]
    pub limit: u32,
}

#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolveParams {
    pub track: Track,
    #[serde(default)]
    pub quality: String,
}

/// `source.lyrics.get` 的入参。SDK 已修正为从 `{ref:{...}}` 拆包，
/// 同时兼容裸 TrackRef，所以这里两个字段都可选。
#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LyricsParams {
    #[serde(default)]
    pub r#ref: Option<EntityRef>,
    #[serde(default)]
    pub id: Option<String>,
}

impl LyricsParams {
    pub fn track_id(&self) -> Option<&str> {
        self.r#ref
            .as_ref()
            .map(|r| r.id.as_str())
            .or(self.id.as_deref())
    }
}

// ---------------------------------------------------------------------------
// 音源能力
// ---------------------------------------------------------------------------

/// 一个音源。宿主按 descriptor 声明的能力集决定调用哪些方法。
#[allow(unused_variables)]
pub trait Source: Send + Sync + 'static {
    /// 握手期返回。**不得联网、不得弹窗**，否则导入探测与启用会超时。
    fn descriptor(&self, assigned_id: &str) -> Descriptor;

    /// 握手期声明依赖的宿主服务，必须是宿主提供集合的子集。
    fn required_host_services(&self) -> Vec<HostService> {
        Vec::new()
    }

    // --- 鉴权 ---

    /// 本地快照，不联网。
    fn auth_status(&self) -> Result<AuthStatus, SourceError> {
        Ok(AuthStatus {
            state: AuthState::SignedOut,
            ..Default::default()
        })
    }

    /// 联网校验。401/403 → Expired；网络错误 → Unknown 且保留凭据。
    fn auth_verify(&self) -> Result<AuthStatus, SourceError> {
        self.auth_status()
    }

    fn auth_login(&self, call: &Call, params: LoginParams) -> Result<AuthResult, SourceError> {
        Err(SourceError::Unsupported("该音源不支持登录".into()))
    }

    fn auth_logout(&self) -> Result<(), SourceError> {
        Err(SourceError::Unsupported("未实现".into()))
    }

    fn auth_persist_session(
        &self,
        operation_id: &str,
        write_token: &str,
    ) -> Result<bool, SourceError> {
        Err(SourceError::Unsupported("未实现".into()))
    }

    // --- 目录 ---

    fn search(&self, params: SearchParams) -> Result<Page<Track>, SourceError> {
        Err(SourceError::Unsupported("不支持搜索".into()))
    }

    fn playlists(&self, params: PlaylistListParams) -> Result<Page<Playlist>, SourceError> {
        Err(SourceError::Unsupported("不支持歌单列表".into()))
    }

    fn playlist_detail(&self, params: DetailParams) -> Result<PlaylistDetail, SourceError> {
        Err(SourceError::Unsupported("不支持歌单详情".into()))
    }

    fn album_detail(&self, params: DetailParams) -> Result<AlbumDetail, SourceError> {
        Err(SourceError::Unsupported("不支持专辑详情".into()))
    }

    fn artist_detail(&self, params: DetailParams) -> Result<ArtistDetail, SourceError> {
        Err(SourceError::Unsupported("不支持艺人详情".into()))
    }

    fn platform_history(&self, params: PageParams) -> Result<Page<Track>, SourceError> {
        Err(SourceError::Unsupported("不支持历史".into()))
    }

    /// 发现页:平台首页的推荐栏目。没有就明说,宿主会把那一页整页藏掉。
    fn discover(&self, params: PageParams) -> Result<DiscoverPage, SourceError> {
        Err(SourceError::Unsupported("不支持发现页".into()))
    }

    // --- 库 ---

    fn import(&self, params: ImportParams) -> Result<ImportPage, SourceError> {
        Err(SourceError::Unsupported("不支持导入".into()))
    }

    fn resolve(&self, params: ResolveParams) -> Result<Playback, SourceError> {
        Err(SourceError::Unsupported("不支持播放解析".into()))
    }

    /// 没有歌词要返回空数组，不要用错误表达「这首没词」。
    fn lyrics(&self, params: LyricsParams) -> Result<Vec<LyricLine>, SourceError> {
        Err(SourceError::Unsupported("不支持歌词".into()))
    }

    // --- 兼容（当前壳不主动写平台数据）---

    fn report_history(&self, track: Track, listened_seconds: u32) -> Result<(), SourceError> {
        Err(SourceError::Unsupported("未实现".into()))
    }

    /// 进程收到 `shutdown` 时调用，用于清理插件自己创建的任务。
    fn on_shutdown(&self) {}

    /// 宿主发完 `initialized` 后在独立线程上调用。
    ///
    /// 这是 `auth_login` 之外唯一能拿到 [`Call`] 的时机，适用于把上次持久化的
    /// 会话从宿主读回内存。默认空实现。注意：这里可以反向调用宿主（已不在读线程），
    /// 但不要长阻塞，失败自行降级成未登录。
    fn on_ready(&self, _call: &Call) {}
}

// ---------------------------------------------------------------------------
// 宿主侧服务
// ---------------------------------------------------------------------------

/// 宿主提供给插件的服务。命名空间由插件身份决定，插件无法选择其它源的会话。
pub trait HostServices: Send + Sync + 'static {
    fn session_get(&self, id: &str, key: &str) -> Result<SessionValue, SourceError>;
    fn session_set(
        &self,
        id: &str,
        key: &str,
        value_b64: &str,
        if_revision: u64,
        write_token: &str,
    ) -> Result<u64, SourceError>;
    fn session_delete(
        &self,
        id: &str,
        key: &str,
        if_revision: u64,
        write_token: &str,
    ) -> Result<(), SourceError>;
    fn session_list(&self, id: &str) -> Result<Vec<String>, SourceError>;

    /// 退出登录时由宿主清空整个命名空间。
    fn session_clear(&self, id: &str);

    fn webview_open(
        &self,
        id: &str,
        params: WebviewOpenParams,
    ) -> Result<WebviewResult, SourceError>;

    fn plugin_log(&self, id: &str, level: &str, message: &str);
}

#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
pub struct SessionValue {
    pub exists: bool,
    pub revision: u64,
    /// base64。不透明字节，宿主不理解内容。
    #[serde(default)]
    pub value: String,
}

#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebviewOpenParams {
    pub attempt_id: String,
    pub url: String,
    /// 精确域名或 `*.example.org`。
    #[serde(default)]
    pub allowed_domains: Vec<String>,
    pub callback: CallbackRule,
    #[serde(default)]
    pub require_session_export: bool,
    /// 由插件从 [`LoginParams::silent`] 原样转达:能静默就别让窗口闪一下。
    #[serde(default)]
    pub silent: bool,
}

#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CallbackRule {
    #[serde(default)]
    pub scheme: String,
    #[serde(default)]
    pub host: String,
    /// 前缀匹配。
    #[serde(default)]
    pub path: String,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebviewResult {
    #[serde(default)]
    pub callback_url: String,
    /// 当前宿主不导出浏览器存储，固定空。
    #[serde(default)]
    pub cookies: Vec<Value>,
    #[serde(default)]
    pub session_snapshot: Value,
    #[serde(default)]
    pub canceled: bool,
}

impl CallbackRule {
    /// 命中规则：scheme/host 忽略大小写，path 前缀匹配，至少一个字段非空。
    pub fn matches(&self, url: &str) -> bool {
        if self.scheme.is_empty() && self.host.is_empty() && self.path.is_empty() {
            return false;
        }
        let Some((scheme, rest)) = url.split_once("://") else {
            // 形如 `myapp:/oauth2redirect` 的无 // 写法
            let Some((a, b)) = url.split_once(':') else {
                return false;
            };
            return self.field_ok(&self.scheme, a, true) && self.path_matches(&format!("/{b}"));
        };
        let authority_and_path = rest;
        let (authority, raw_path) = match authority_and_path.split_once('/') {
            Some((a, p)) => (a, format!("/{p}")),
            None => (rest, "/".to_string()),
        };
        let path = raw_path.split(['?', '#']).next().unwrap_or("/").to_string();
        // 回调地址一般不带端口，带了也不该因此判负。
        let host = authority.split(':').next().unwrap_or(authority);
        self.field_ok(&self.scheme, scheme, true)
            && self.field_ok(&self.host, host, false)
            && self.path_matches(&path)
    }

    fn path_matches(&self, path: &str) -> bool {
        self.path.is_empty() || path.starts_with(&self.path)
    }

    fn field_ok(&self, want: &str, got: &str, strip_slashes: bool) -> bool {
        if want.is_empty() {
            return true;
        }
        let norm = |s: &str| -> String {
            if strip_slashes {
                s.trim_end_matches('/').to_ascii_lowercase()
            } else {
                s.to_ascii_lowercase()
            }
        };
        norm(want) == norm(got)
    }
}

/// 域名白名单：精确匹配或 `*.example.org` 形式的后缀匹配。
pub fn domain_allowed(allowed: &[String], host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    allowed.iter().any(|pattern| {
        let p = pattern.trim().to_ascii_lowercase();
        if let Some(suffix) = p.strip_prefix("*.") {
            host == suffix || host.ends_with(&format!(".{suffix}"))
        } else {
            host == p
        }
    })
}
