//! 插件侧服务循环：把入站 `source.*` 路由到一个 [`Source`] 实现。
//!
//! 用 Rust 写音源插件时只需要实现 [`Source`]，再调 [`serve_stdio`]。

use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use mingsi_proto::error::SourceError;
use mingsi_proto::rpc::{Id, RpcError, RpcErrorCode};
use mingsi_proto::types::*;

use crate::source::{
    Call, DetailParams, ImportParams, LyricsParams, PageParams, PlaylistListParams, ResolveParams,
    SearchParams, Source,
};
use crate::transport::{CancellationToken, Connection, Dispatcher};

pub struct PluginDispatcher {
    source: Arc<dyn Source>,
}

impl PluginDispatcher {
    pub fn new(source: Arc<dyn Source>) -> Self {
        Self { source }
    }
}

impl Dispatcher for PluginDispatcher {
    fn dispatch(
        &self,
        id: &Id,
        name: &str,
        params: Value,
        cancel: CancellationToken,
        conn: &Arc<Connection>,
    ) {
        let outcome = self.route(name, params, &cancel, conn);
        let _ = conn.respond(id, outcome);
    }

    fn on_notification(&self, name: &str, params: Value, conn: &Arc<Connection>) {
        match name {
            // 协议 §2：收到 shutdown 应尽快退出，通知不需要响应。
            method::SHUTDOWN => self.source.on_shutdown(),
            // `initialized` 是握手后宿主服务已就绪的第一个信号，也是插件唯一能拿到
            // 宿主通道而不靠入参的时机（用来读回持久化会话）。这里另起线程，
            // 因为反向调用会阻塞，绝不能占住读线程。
            method::INITIALIZED => {
                let source = self.source.clone();
                let conn = conn.clone();
                std::thread::spawn(move || {
                    let call = Call::new(params, CancellationToken::new(), conn);
                    source.on_ready(&call);
                });
            }
            _ => {}
        }
    }
}

impl PluginDispatcher {
    fn route(
        &self,
        name: &str,
        params: Value,
        cancel: &CancellationToken,
        conn: &Arc<Connection>,
    ) -> Result<Value, RpcError> {
        let call = Call::new(params.clone(), cancel.clone(), conn.clone());
        let result: Result<Value, SourceError> = match name {
            method::INITIALIZE => self
                .handle_initialize(&params)
                .map(|r| serde_json::to_value(r).unwrap()),
            method::AUTH_STATUS => self.source.auth_status().and_then(ser),
            method::AUTH_VERIFY => self.source.auth_verify().and_then(ser),
            method::AUTH_LOGIN => de(&params)
                .and_then(|p| self.source.auth_login(&call, p))
                .and_then(ser),
            method::AUTH_LOGOUT => self
                .source
                .auth_logout()
                .map(|_| Value::Object(Default::default())),
            method::AUTH_PERSIST_SESSION => de(&params)
                .and_then(|p: PersistParams| {
                    self.source
                        .auth_persist_session(&p.operation_id, &p.write_token)
                })
                .and_then(|persisted| ser(json!({ "persisted": persisted }))),
            method::CATALOG_SEARCH => de(&params)
                .and_then(|p: SearchParams| self.source.search(p))
                .and_then(ser),
            method::CATALOG_PLAYLISTS => de(&params)
                .and_then(|p: PlaylistListParams| self.source.playlists(p))
                .and_then(ser),
            method::CATALOG_PLAYLIST_DETAIL => de(&params)
                .and_then(|p: DetailParams| self.source.playlist_detail(p))
                .and_then(ser),
            method::CATALOG_ALBUM_DETAIL => de(&params)
                .and_then(|p: DetailParams| self.source.album_detail(p))
                .and_then(ser),
            method::CATALOG_ARTIST_DETAIL => de(&params)
                .and_then(|p: DetailParams| self.source.artist_detail(p))
                .and_then(ser),
            method::CATALOG_HISTORY => de(&params)
                .and_then(|p: PageParams| self.source.platform_history(p))
                .and_then(ser),
            method::CATALOG_DISCOVER => de(&params)
                .and_then(|p: PageParams| self.source.discover(p))
                .and_then(ser),
            method::LIBRARY_IMPORT => de(&params)
                .and_then(|p: ImportParams| self.source.import(p))
                .and_then(ser),
            method::LIBRARY_RESOLVE => de(&params)
                .and_then(|p: ResolveParams| self.source.resolve(p))
                .and_then(|r| ser_playback(&r)),
            method::LYRICS_GET => de(&params)
                .and_then(|p: LyricsParams| self.source.lyrics(p))
                .and_then(ser),
            method::MANAGE_REPORT_HISTORY => (|| {
                let track: Track = params
                    .get("track")
                    .map(|t| serde_json::from_value(t.clone()))
                    .transpose()
                    .map_err(|e| SourceError::Protocol(e.to_string()))?
                    .unwrap_or_default();
                let seconds = params
                    .get("listenedSeconds")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as u32;
                self.source.report_history(track, seconds)
            })()
            .map(|_| Value::Object(Default::default())),
            _ => Err(SourceError::Unsupported(format!("未实现的方法 {name}"))),
        };

        // 未实现的方法必须回 -32601，参数错误回 -32602（协议 §9）。
        result.map_err(|e| match e {
            SourceError::Unsupported(ref m) if m.starts_with("未实现的方法") => {
                RpcError::new(RpcErrorCode::MethodNotFound, m.clone())
            }
            other => other.to_rpc(),
        })
    }

    fn handle_initialize(&self, params: &Value) -> Result<InitializeResult, SourceError> {
        let p: InitializeParams = serde_json::from_value(params.clone())
            .map_err(|e| SourceError::Protocol(e.to_string()))?;

        // 版本无交集就明确拒绝并给出版本信息，不猜旧版本降级（协议 §13）。
        if p.protocol_version.max < PROTOCOL_VERSION || p.protocol_version.min > PROTOCOL_VERSION {
            return Err(SourceError::Protocol(format!(
                "协议版本不兼容：宿主支持 {}-{}，本插件需要 {PROTOCOL_VERSION}",
                p.protocol_version.min, p.protocol_version.max
            )));
        }

        let mut descriptor = self.source.descriptor(&p.assigned_id);
        // SDK 用 assignedId 覆盖 Descriptor.id，作者不必也不该自己填。
        descriptor.id = p.assigned_id.clone();

        let required = self.source.required_host_services();
        for need in &required {
            if !p.host_services.contains(need) {
                return Err(SourceError::Protocol(format!(
                    "本插件需要宿主服务 {need:?}，但宿主未提供"
                )));
            }
        }

        Ok(InitializeResult {
            protocol_version: PROTOCOL_VERSION,
            descriptor,
            required_host_services: required,
        })
    }
}

fn ser<T: serde::Serialize>(value: T) -> Result<Value, SourceError> {
    serde_json::to_value(value).map_err(|e| SourceError::Protocol(e.to_string()))
}

/// 播放地址只能在线传给宿主，绝不落库、不入队列、不进日志。
/// 单独走一个函数，是为了让「序列化 Playback」只有一处发生。
fn ser_playback(playback: &Playback) -> Result<Value, SourceError> {
    serde_json::to_value(playback).map_err(|e| SourceError::Protocol(e.to_string()))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistParams {
    #[serde(default)]
    operation_id: String,
    #[serde(default)]
    write_token: String,
}

fn de<T: DeserializeOwned>(params: &Value) -> Result<T, SourceError> {
    serde_json::from_value(params.clone()).map_err(|e| SourceError::Protocol(e.to_string()))
}

// ---------------------------------------------------------------------------
// Call 上的宿主服务助手
// ---------------------------------------------------------------------------

impl Call {
    pub fn session_get(&self, key: &str) -> Result<Option<(String, u64)>, SourceError> {
        let v = self.host(method::HOST_SESSION_GET, json!({ "key": key }))?;
        if !v.get("exists").and_then(|b| b.as_bool()).unwrap_or(false) {
            return Ok(None);
        }
        Ok(Some((
            v.get("value")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string(),
            v.get("revision").and_then(|r| r.as_u64()).unwrap_or(0),
        )))
    }

    /// `if_revision` 传 0 表示仅创建；覆盖用上一次 get 返回的 revision。
    pub fn session_set(
        &self,
        key: &str,
        value_b64: &str,
        if_revision: u64,
        write_token: &str,
    ) -> Result<u64, SourceError> {
        let v = self.host(
            method::HOST_SESSION_SET,
            json!({ "key": key, "value": value_b64, "ifRevision": if_revision, "writeToken": write_token }),
        )?;
        Ok(v.get("revision").and_then(|r| r.as_u64()).unwrap_or(0))
    }

    pub fn session_delete(
        &self,
        key: &str,
        if_revision: u64,
        write_token: &str,
    ) -> Result<(), SourceError> {
        self.host(
            method::HOST_SESSION_DELETE,
            json!({ "key": key, "ifRevision": if_revision, "writeToken": write_token }),
        )?;
        Ok(())
    }

    /// 请宿主开一轮登录。`silent` 从 [`crate::source::LoginParams`] 原样转达:
    /// 置真就是宿主自己发起的一轮,应当尽量不弹窗口,谈不成再弹——
    /// 插件看不见浏览器是怎么起的,只能把这个意图带过去。
    pub fn open_login_window(
        &self,
        attempt_id: &str,
        url: &str,
        allowed_domains: Vec<String>,
        callback: crate::source::CallbackRule,
        silent: bool,
    ) -> Result<crate::source::WebviewResult, SourceError> {
        let params = json!({
            "attemptId": attempt_id,
            "url": url,
            "allowedDomains": allowed_domains,
            "callback": callback,
            "silent": silent,
        });
        // 登录等人，60 秒明显不够；关窗即取消。
        let v = self
            .conn
            .request(
                method::HOST_WEBVIEW_OPEN,
                params,
                std::time::Duration::from_secs(600),
            )
            .map_err(crate::source::map_transport)?;
        serde_json::from_value(v).map_err(|e| SourceError::Protocol(e.to_string()))
    }

    /// 宿主只取 level/message，fields 尚未处理——不要塞凭据或临时 URL。
    pub fn log(&self, level: &str, message: &str) {
        let _ = self.host(
            method::HOST_LOG,
            json!({ "level": level, "message": message }),
        );
    }
}

/// 在 stdin/stdout 上把一个 [`Source`] 服务起来。
///
/// 插件身份 `id` 由宿主在 `initialize.assignedId` 里传入，探测与正式启用是同一个值，
/// 所以插件二进制不需要在启动时知道自己被装成了什么 id。
pub fn serve_stdio(source: Arc<dyn Source>) -> std::io::Result<()> {
    let dispatcher = PluginDispatcher::new(source);
    // 这里用 "p" 前缀避免与宿主的 "h" 前缀撞号（协议 §3）。
    // stdout 只输出协议帧；调试信息一律走 stderr。
    let conn = Connection::start(std::io::stdin(), std::io::stdout(), dispatcher, "p");
    // 读/写跑在阻塞的普通线程上，主线程只能等待，否则进程立刻退出把管道关掉。
    while conn.is_alive() {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    Ok(())
}
