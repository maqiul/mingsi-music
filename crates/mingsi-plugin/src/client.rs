//! 宿主侧：拉起插件子进程、完成握手、按能力发起 `source.*` 调用。

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use mingsi_proto::error::SourceError;
use mingsi_proto::rpc::{Id, RpcError, RpcErrorCode};
use mingsi_proto::types::*;

use crate::manifest::{Manifest, ResolvedCommand};
use crate::source::{
    DetailParams, HostServices, ImportParams, LoginParams, PageParams, PlaylistListParams,
    ResolveParams, SearchParams, WebviewOpenParams,
};
use crate::transport::{CancellationToken, Connection, DEFAULT_TIMEOUT};

pub const HOST_VERSION: &str = "1.0";

/// 握手宣告的会话存储上限。协议文档 §6.1 说宿主当前没逐项落实总量与键数配额，
/// 这里选择落实：既然在 initialize 里宣告了，就不该让插件超出。
pub const SESSION_VALUE_BYTES: u64 = 1024 * 1024;
pub const SESSION_TOTAL_BYTES: u64 = 8 * 1024 * 1024;
pub const SESSION_KEYS: u32 = 64;

const STDERR_TAIL_BYTES: usize = 8 * 1024;
/// 登录前签发，绑定本次 attempt。协议 §6.1 记录宿主当前只记 10 分钟有效期、
/// 未做一次性消费，这里额外做到「一次登录 attempt 一个令牌，用完即撤」。
const WRITE_TOKEN_TTL: Duration = Duration::from_secs(600);

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("无法启动音源进程: {0}")]
    Spawn(std::io::Error),
    #[error("握手失败: {0}")]
    Handshake(String),
    #[error("音源拒绝: {0}")]
    Rejected(#[from] SourceError),
    #[error("清单错误: {0}")]
    Manifest(#[from] crate::manifest::ManifestError),
}

/// 写令牌登记表。宿主在 `auth.login` / `persistSession` 前签发，
/// `host.session.set` / `delete` 必须带上，否则按 -32001 拒绝。
#[derive(Default)]
pub struct WriteTokens {
    entries: Mutex<std::collections::HashMap<String, (String, Instant)>>,
}

impl WriteTokens {
    pub fn issue(&self, source_id: &str) -> String {
        let token = format!("wt-{}-{}", source_id, uuid::Uuid::new_v4());
        self.entries
            .lock()
            .unwrap()
            .insert(token.clone(), (source_id.to_string(), Instant::now()));
        self.prune();
        token
    }

    /// 校验归属与时效，但不消费——`auth.login` 期间插件可能要连续写多个 key。
    /// attempt 结束时由 [`WriteTokens::revoke`] 统一撤销。
    pub fn validate(&self, source_id: &str, token: &str) -> bool {
        let guard = self.entries.lock().unwrap();
        match guard.get(token) {
            Some((owner, born)) => owner == source_id && born.elapsed() < WRITE_TOKEN_TTL,
            None => false,
        }
    }

    pub fn revoke(&self, token: &str) {
        self.entries.lock().unwrap().remove(token);
    }

    fn prune(&self) {
        let mut guard = self.entries.lock().unwrap();
        guard.retain(|_, (_, born)| born.elapsed() < WRITE_TOKEN_TTL);
    }
}

/// 宿主给插件的分派器：把 `host.*` 转成 [`HostServices`] 调用。
struct HostDispatcher {
    source_id: String,
    services: Arc<dyn HostServices>,
    tokens: Arc<WriteTokens>,
    webview_auth: Arc<WebviewGate>,
}

/// 记录哪些 attemptId currently 被允许开登录窗口，防止插件乱开。
/// 协议 §6.2 记录宿主当前未按 attemptId 追踪窗口授权，这里补上。
#[derive(Default)]
pub struct WebviewGate {
    allowed: Mutex<std::collections::HashSet<String>>,
}

impl WebviewGate {
    pub fn grant(&self, attempt_id: &str) {
        self.allowed.lock().unwrap().insert(attempt_id.to_string());
    }

    pub fn take(&self, attempt_id: &str) -> bool {
        self.allowed.lock().unwrap().remove(attempt_id)
    }
}

impl crate::transport::Dispatcher for HostDispatcher {
    fn dispatch(
        &self,
        id: &Id,
        name: &str,
        params: Value,
        _cancel: CancellationToken,
        conn: &Arc<Connection>,
    ) {
        let outcome = self.route(name, params);
        let _ = conn.respond(id, outcome);
    }
}

impl HostDispatcher {
    fn route(&self, name: &str, params: Value) -> Result<Value, RpcError> {
        // 所有宿主服务都绑定当前插件身份，插件不得在参数里选择其它源的命名空间。
        let p: Value = params;
        let token = p.get("writeToken").and_then(|v| v.as_str()).unwrap_or("");
        let need_token = |allow: bool| -> Result<(), RpcError> {
            if allow {
                Ok(())
            } else {
                Err(RpcError::new(RpcErrorCode::Login, "写令牌无效或已过期"))
            }
        };

        match name {
            method::HOST_SESSION_GET => {
                let key = want_str(&p, "key")?;
                let v = self
                    .services
                    .session_get(&self.source_id, key)
                    .map_err(|e| e.to_rpc())?;
                serde_json::to_value(v).map_err(|e| rpc_protocol(e.to_string()))
            }
            method::HOST_SESSION_SET => {
                need_token(self.tokens.validate(&self.source_id, token))?;
                let key = want_str(&p, "key")?;
                let value = want_str(&p, "value")?;
                let if_revision = p.get("ifRevision").and_then(|v| v.as_u64()).unwrap_or(0);
                let revision = self
                    .services
                    .session_set(&self.source_id, key, value, if_revision, token)
                    .map_err(|e| e.to_rpc())?;
                Ok(json!({ "revision": revision }))
            }
            method::HOST_SESSION_DELETE => {
                need_token(self.tokens.validate(&self.source_id, token))?;
                let key = want_str(&p, "key")?;
                let if_revision = p.get("ifRevision").and_then(|v| v.as_u64()).unwrap_or(0);
                self.services
                    .session_delete(&self.source_id, key, if_revision, token)
                    .map_err(|e| e.to_rpc())?;
                Ok(json!({}))
            }
            method::HOST_SESSION_LIST => self
                .services
                .session_list(&self.source_id)
                .map(|keys| json!({ "keys": keys }))
                .map_err(|e| e.to_rpc()),
            method::HOST_WEBVIEW_OPEN => {
                let params: WebviewOpenParams =
                    serde_json::from_value(p).map_err(|e| rpc_protocol(e.to_string()))?;
                if !self.webview_auth.take(&params.attempt_id) {
                    return Err(RpcError::new(
                        RpcErrorCode::Protocol,
                        "attemptId 未经宿主授权，拒绝开窗",
                    ));
                }
                self.services
                    .webview_open(&self.source_id, params)
                    .and_then(|r| {
                        serde_json::to_value(r).map_err(|e| SourceError::Protocol(e.to_string()))
                    })
                    .map_err(|e| e.to_rpc())
            }
            method::HOST_WEBVIEW_CLOSE => Ok(json!({})),
            method::HOST_LOG => {
                let level = p.get("level").and_then(|v| v.as_str()).unwrap_or("info");
                let message = p.get("message").and_then(|v| v.as_str()).unwrap_or("");
                self.services.plugin_log(&self.source_id, level, message);
                Ok(json!({}))
            }
            other => Err(RpcError::new(
                RpcErrorCode::MethodNotFound,
                format!("宿主没有 {other} 服务"),
            )),
        }
    }
}

fn rpc_protocol(msg: String) -> RpcError {
    RpcError::new(RpcErrorCode::Protocol, msg)
}

fn want_str<'a>(p: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    p.get(key)
        .and_then(|v| v.as_str())
        .ok_or_else(|| RpcError::new(RpcErrorCode::InvalidParams, format!("缺少 {key}")))
}

/// 一个在跑的音源进程。
pub struct PluginClient {
    pub id: String,
    pub descriptor: Descriptor,
    conn: Arc<Connection>,
    child: Arc<Mutex<Child>>,
    stderr_tail: Arc<Mutex<Vec<u8>>>,
    tokens: Arc<WriteTokens>,
    webview_auth: Arc<WebviewGate>,
    generation: u64,
}

impl PluginClient {
    /// 启动 + 握手 + `initialized`。失败时负责把子进程收掉。
    pub fn launch(
        manifest: &Manifest,
        cmd: ResolvedCommand,
        host: Arc<dyn HostServices>,
        tokens: Arc<WriteTokens>,
    ) -> Result<Self, ClientError> {
        let mut command = Command::new(&cmd.program);
        command
            .args(&cmd.args)
            .current_dir(&cmd.cwd)
            // 不经 shell，不做变量展开（协议 §2.1）。
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .envs(&cmd.env);
        #[cfg(windows)]
        {
            // CREATE_NO_WINDOW：宿主按 GUI 子系统发布时自己没控制台，而插件是控制台
            // 子系统程序，Windows 会替它另开一个黑窗口。三个标准流已经全部接上管道，
            // 那个窗口除了占一块屏幕没有别的用处；第三方插件我们改不了它的链接方式，
            // 所以这一道得在拉起侧兜住。
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = command.spawn().map_err(ClientError::Spawn)?;
        let stdin = child.stdin.take().expect("piped");
        let stdout = child.stdout.take().expect("piped");
        let mut stderr = child.stderr.take().expect("piped");

        let stderr_tail: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        {
            // 必须持续排空 stderr，否则插件写满管道缓冲区后会永久阻塞。
            let tail = stderr_tail.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match stderr.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let mut ring = tail.lock().unwrap();
                            ring.extend_from_slice(&buf[..n]);
                            if ring.len() > STDERR_TAIL_BYTES {
                                let cut = ring.len() - STDERR_TAIL_BYTES;
                                ring.drain(..cut);
                            }
                        }
                    }
                }
            });
        }

        let webview_auth = Arc::new(WebviewGate::default());
        let dispatcher = HostDispatcher {
            source_id: manifest.id.clone(),
            services: host,
            tokens: tokens.clone(),
            webview_auth: webview_auth.clone(),
        };
        let conn = Connection::start(stdout, stdin, dispatcher, "h");

        let mut this = Self {
            id: manifest.id.clone(),
            descriptor: Descriptor::default(),
            conn,
            child: Arc::new(Mutex::new(child)),
            stderr_tail,
            tokens,
            webview_auth,
            generation: 1,
        };

        match this.handshake() {
            Ok(descriptor) => {
                this.descriptor = descriptor;
                Ok(this)
            }
            Err(e) => {
                this.kill();
                Err(e)
            }
        }
    }

    fn handshake(&self) -> Result<Descriptor, ClientError> {
        let params = json!({
            "protocolVersion": { "min": PROTOCOL_VERSION, "max": PROTOCOL_VERSION },
            "assignedId": self.id,
            "hostServices": ["session", "webview", "log"],
            "limits": {
                "sessionValueBytes": SESSION_VALUE_BYTES,
                "sessionTotalBytes": SESSION_TOTAL_BYTES,
                "sessionKeys": SESSION_KEYS,
            },
            "hostVersion": HOST_VERSION,
        });

        // 握手应立即响应，插件不该在此期间联网或弹窗，所以预算比默认短得多。
        let raw = self
            .conn
            .request(method::INITIALIZE, params, Duration::from_secs(25))
            .map_err(|e| self.handshake_failure(&e))?;

        let result: InitializeResult = serde_json::from_value(raw)
            .map_err(|e| ClientError::Handshake(format!("initialize 响应结构不合法: {e}")))?;

        if result.protocol_version != PROTOCOL_VERSION {
            return Err(ClientError::Handshake(format!(
                "音源要求协议版本 {}，宿主只实现 {PROTOCOL_VERSION}",
                result.protocol_version
            )));
        }
        // id 由插件作者维护，宿主以清单 id 为准；不一致就拒绝加载。
        if result.descriptor.id != self.id {
            return Err(ClientError::Handshake(format!(
                "descriptor.id `{}` 与分配的 `{}` 不一致",
                result.descriptor.id, self.id
            )));
        }
        if result.descriptor.name.trim().is_empty() {
            return Err(ClientError::Handshake(
                "descriptor.name 为空，无法展示".into(),
            ));
        }

        self.conn
            .notify(
                method::INITIALIZED,
                json!({ "generation": self.generation }),
            )
            .map_err(|e| self.handshake_failure(&e))?;

        Ok(result.descriptor)
    }

    fn handshake_failure(&self, e: &crate::transport::TransportError) -> ClientError {
        // 协议 §2：握手失败时可能显示 stderr 首行。
        let tail = self.stderr_tail.lock().unwrap().clone();
        let first_line = String::from_utf8_lossy(&tail)
            .lines()
            .next()
            .unwrap_or("")
            .to_string();
        if first_line.is_empty() {
            ClientError::Handshake(e.to_string())
        } else {
            ClientError::Handshake(format!("{e}｜插件日志: {first_line}"))
        }
    }

    pub fn supports(&self, capability: &str) -> bool {
        self.descriptor.capabilities.supports(capability)
    }

    pub fn resource_domains(&self) -> &[String] {
        &self.descriptor.resource_domains
    }

    pub fn page_size(&self, requested: u32) -> u32 {
        match self.descriptor.capabilities.max_page_size {
            Some(max) if max > 0 => requested.min(max),
            _ => requested,
        }
    }

    fn call(&self, name: &str, params: Value, timeout: Duration) -> Result<Value, SourceError> {
        self.conn
            .request(name, params, timeout)
            .map_err(|e| match e {
                crate::transport::TransportError::Remote(err) => SourceError::from_rpc(err),
                crate::transport::TransportError::Timeout => SourceError::Canceled,
                crate::transport::TransportError::Closed => {
                    SourceError::Unavailable("音源进程已退出".into())
                }
                crate::transport::TransportError::Protocol(m) => SourceError::Protocol(m),
                crate::transport::TransportError::Io(e) => SourceError::Network(e.to_string()),
            })
    }

    fn call_default(&self, name: &str, params: Value) -> Result<Value, SourceError> {
        self.call(name, params, DEFAULT_TIMEOUT)
    }

    // --- 鉴权 ---

    pub fn auth_status(&self) -> Result<AuthStatus, SourceError> {
        self.call_default(method::AUTH_STATUS, json!({}))
            .and_then(from_value)
    }

    pub fn auth_verify(&self) -> Result<AuthStatus, SourceError> {
        self.call_default(method::AUTH_VERIFY, json!({}))
            .and_then(from_value)
    }

    /// 令牌随本次调用下传;返回后立刻撤销,插件不能留用。
    /// 登录由插件内部反向调用 `host.webview.open`,所以这里先授权该 attemptId,
    /// 并把整体预算放宽——用户扫码可能超过 60 秒。
    ///
    /// `silent` 只是一句提示:「这一轮引擎自己发起,用户不在场」。宿主拿它去决定
    /// 托管浏览器要不要先试无头一轮;不受理登录托管的音源收到也无害。
    pub fn auth_login(&self, kind: &str, silent: bool) -> Result<AuthResult, SourceError> {
        let attempt_id = format!("login-{}", uuid::Uuid::new_v4());
        let token = self.tokens.issue(&self.id);
        self.webview_auth.grant(&attempt_id);
        let params = LoginParams {
            kind: kind.to_string(),
            attempt_id: attempt_id.clone(),
            write_token: token.clone(),
            silent,
        };
        let result = self
            .call(
                method::AUTH_LOGIN,
                json!({
                    "kind": params.kind,
                    "attemptId": params.attempt_id,
                    "writeToken": params.write_token,
                    "silent": params.silent,
                }),
                Duration::from_secs(600),
            )
            .and_then(from_value::<AuthResult>);
        self.tokens.revoke(&token);
        // 用户直接关窗时插件可能没机会走到这里，回收残留授权。
        self.webview_auth.take(&attempt_id);
        result
    }

    pub fn auth_logout(&self) -> Result<(), SourceError> {
        self.call_default(method::AUTH_LOGOUT, json!({}))?;
        Ok(())
    }

    /// 请插件把内存里那份会话补写到宿主。
    ///
    /// 存在理由:插件自己静默续过期的 token 之后,宿主那份还是旧的,而插件手上没有写令牌——
    /// 只能由宿主现签一枚随这次调用下传,回来就撤销。不报成功就当没写成,下次重试一样能补上。
    pub fn auth_persist_session(&self) -> Result<bool, SourceError> {
        let token = self.tokens.issue(&self.id);
        let result = self
            .call(
                method::AUTH_PERSIST_SESSION,
                json!({
                    "operationId": format!("persist-{}", uuid::Uuid::new_v4()),
                    "writeToken": token,
                }),
                Duration::from_secs(60),
            )
            .and_then(from_value::<Value>)
            .map(|v| v.get("persisted").and_then(Value::as_bool).unwrap_or(false));
        self.tokens.revoke(&token);
        result
    }

    // --- 目录 ---

    pub fn search(
        &self,
        query: &str,
        cursor: &str,
        limit: u32,
    ) -> Result<Page<Track>, SourceError> {
        if !self.supports("search") {
            return Err(SourceError::Unsupported("该音源不支持搜索".into()));
        }
        let params = SearchParams {
            query: query.to_string(),
            cursor: cursor.to_string(),
            limit: self.page_size(limit),
        };
        let raw = self.bind_and_call_raw(method::CATALOG_SEARCH, &params)?;
        let page: Page<Track> = from_value(raw)?;
        Ok(self.stamp_page(self.check_page_invariants(page, cursor)?))
    }

    pub fn playlists(
        &self,
        kind: Option<PlaylistKind>,
        cursor: &str,
        limit: u32,
    ) -> Result<Page<Playlist>, SourceError> {
        let params = PlaylistListParams {
            kind,
            cursor: cursor.to_string(),
            limit: self.page_size(limit),
        };
        let raw = self.bind_and_call_raw(method::CATALOG_PLAYLISTS, &params)?;
        let page: Page<Playlist> = from_value(raw)?;
        Ok(self.stamp_playlists(self.check_page_invariants(page, cursor)?))
    }

    pub fn playlist_detail(
        &self,
        r#ref: EntityRef,
        cursor: &str,
        limit: u32,
    ) -> Result<PlaylistDetail, SourceError> {
        let params = DetailParams {
            r#ref,
            section: None,
            cursor: cursor.to_string(),
            limit: self.page_size(limit),
        };
        let detail: PlaylistDetail =
            self.bind_and_call(method::CATALOG_PLAYLIST_DETAIL, &params)?;
        Ok(self.stamp_detail(detail))
    }

    pub fn album_detail(
        &self,
        r#ref: EntityRef,
        cursor: &str,
        limit: u32,
    ) -> Result<AlbumDetail, SourceError> {
        let params = DetailParams {
            r#ref,
            section: None,
            cursor: cursor.to_string(),
            limit: self.page_size(limit),
        };
        let detail: AlbumDetail = self.bind_and_call(method::CATALOG_ALBUM_DETAIL, &params)?;
        Ok(self.stamp_album_detail(detail))
    }

    pub fn artist_detail(
        &self,
        r#ref: EntityRef,
        section: Option<String>,
        cursor: &str,
        limit: u32,
    ) -> Result<ArtistDetail, SourceError> {
        let params = DetailParams {
            r#ref,
            section,
            cursor: cursor.to_string(),
            limit: self.page_size(limit),
        };
        let detail: ArtistDetail = self.bind_and_call(method::CATALOG_ARTIST_DETAIL, &params)?;
        Ok(self.stamp_artist_detail(detail))
    }

    /// 发现页:平台首页的推荐栏目。匿名可读,所以不看能力位也不拦未登录 ——
    /// 插件自己不支持时会回 [`SourceError::Unsupported`],宿主据此收起那一页。
    pub fn discover(&self, cursor: &str, limit: u32) -> Result<DiscoverPage, SourceError> {
        let params = PageParams {
            cursor: cursor.to_string(),
            limit: self.page_size(limit),
        };
        let page: DiscoverPage = self.bind_and_call(method::CATALOG_DISCOVER, &params)?;
        Ok(self.stamp_discover(page))
    }

    pub fn platform_history(&self, cursor: &str, limit: u32) -> Result<Page<Track>, SourceError> {
        let params = PageParams {
            cursor: cursor.to_string(),
            limit: self.page_size(limit),
        };
        let raw = self.bind_and_call_raw(method::CATALOG_HISTORY, &params)?;
        let page: Page<Track> = from_value(raw)?;
        Ok(self.stamp_page(self.check_page_invariants(page, cursor)?))
    }

    pub fn import(&self, params: ImportParams) -> Result<ImportPage, SourceError> {
        if !self.supports("import") {
            return Err(SourceError::Unsupported("该音源不支持导入".into()));
        }
        let requested = params.cursor.clone();
        let page: ImportPage = self.bind_and_call(method::LIBRARY_IMPORT, &params)?;
        self.check_import_invariants(&page, &requested)?;
        Ok(self.stamp_import_page(page))
    }

    /// 导入页里的曲目同样要重写成当前插件身份，否则宿主按 source 找不到挂载对象。
    fn stamp_import_page(&self, mut page: ImportPage) -> ImportPage {
        for track in &mut page.tracks {
            track.source = self.id.clone();
        }
        page
    }

    /// 播放解析。返回的 URL 只在内存里，宿主不写日志、不入队列。
    pub fn resolve(&self, track: &Track, quality: &str) -> Result<Playback, SourceError> {
        if !self.supports("resolve") {
            return Err(SourceError::Unsupported("该音源不支持播放解析".into()));
        }
        let params = ResolveParams {
            track: self.stamp_source(track.clone()),
            quality: quality.to_string(),
        };
        let raw = self.bind_and_call_raw(method::LIBRARY_RESOLVE, &params)?;
        let playback: Playback = from_value(raw)?;
        // 媒体域逐次校验：解析出的地址必须落在 descriptor.resourceDomains 内。
        if !self.descriptor.allows_media_url(&playback.url)
            && !self.descriptor.resource_domains.is_empty()
        {
            return Err(SourceError::Permission(
                "音源返回的播放地址不在其声明的媒体域内，已拒绝加载".into(),
            ));
        }
        Ok(playback)
    }

    pub fn lyrics(&self, track_id: &str) -> Result<Vec<LyricLine>, SourceError> {
        if !self.supports("lyrics") {
            return Err(SourceError::Unsupported("该音源不提供歌词".into()));
        }
        let raw = self.call_default(
            method::LYRICS_GET,
            json!({ "ref": { "source": self.id, "kind": "track", "id": track_id } }),
        )?;
        from_value(raw)
    }

    /// 宿主把目录结果里的 source 重写为当前插件身份（协议 §8）。
    fn stamp_source(&self, mut track: Track) -> Track {
        track.source = self.id.clone();
        track
    }

    /// 一批曲目一次性改写。插件返回的 `source` 一律是空串 —— 它不知道自己被宿主
    /// 登记成了什么 id,这一格只能由宿主来填。
    fn stamp_tracks(&self, tracks: &mut [Track]) {
        for track in tracks {
            track.source = self.id.clone();
        }
    }

    pub fn stamp_page(&self, mut page: Page<Track>) -> Page<Track> {
        self.stamp_tracks(&mut page.items);
        page
    }

    /// 歌单详情里的曲目同样要改写:宿主拿 `source` 找挂载对象、算收藏键,界面还拿它
    /// 画行尾那格来源角标。漏了这一句,展开的每一行角标就只剩一个「?」,
    /// 起播还会报「音源未注册」。
    fn stamp_detail(&self, mut detail: PlaylistDetail) -> PlaylistDetail {
        detail.playlist.source = self.id.clone();
        self.stamp_tracks(&mut detail.tracks);
        detail
    }

    /// 歌单列表那一份同理:卡片上的空 source 不该漏到宿主手里。
    fn stamp_playlists(&self, mut page: Page<Playlist>) -> Page<Playlist> {
        for playlist in &mut page.items {
            playlist.source = self.id.clone();
        }
        page
    }

    /// 专辑详情:只有曲目需要改写来源,`Album` 本身不带 source 字段。
    fn stamp_album_detail(&self, mut detail: AlbumDetail) -> AlbumDetail {
        self.stamp_tracks(&mut detail.tracks);
        detail
    }

    /// 艺人详情同理,而且它连 `source` 字段都没有。
    fn stamp_artist_detail(&self, mut detail: ArtistDetail) -> ArtistDetail {
        self.stamp_tracks(&mut detail.tracks);
        detail
    }

    /// 发现页有两处要盖章:卡片里那条可直接起播的 Track,以及点开时要回填的引用来源。
    fn stamp_discover(&self, mut page: DiscoverPage) -> DiscoverPage {
        for section in &mut page.sections {
            for card in &mut section.cards {
                card.target.source = self.id.clone();
                if let Some(track) = card.track.as_mut() {
                    track.source = self.id.clone();
                }
            }
        }
        page
    }

    fn bind_and_call<T: serde::de::DeserializeOwned>(
        &self,
        name: &str,
        params: &impl serde::Serialize,
    ) -> Result<T, SourceError> {
        from_value(self.bind_and_call_raw(name, params)?)
    }

    fn bind_and_call_raw(
        &self,
        name: &str,
        params: &impl serde::Serialize,
    ) -> Result<Value, SourceError> {
        let body =
            serde_json::to_value(params).map_err(|e| SourceError::Protocol(e.to_string()))?;
        self.call_default(name, body)
    }

    /// 分页不变量（协议 §14 列为必测）：有后续页必须给不同的非空 cursor。
    fn check_cursor(
        &self,
        has_more: bool,
        next_cursor: &str,
        requested_cursor: &str,
    ) -> Result<(), SourceError> {
        if !has_more {
            return Ok(());
        }
        if next_cursor.is_empty() {
            return Err(SourceError::Protocol(format!(
                "音源 {} 声明 hasMore 却没给 nextCursor，继续会死循环",
                self.id
            )));
        }
        if next_cursor == requested_cursor {
            return Err(SourceError::Protocol(format!(
                "音源 {} 返回的 nextCursor 与请求 cursor 相同，分页没有进展",
                self.id
            )));
        }
        Ok(())
    }

    fn check_page_invariants<T>(
        &self,
        page: Page<T>,
        requested_cursor: &str,
    ) -> Result<Page<T>, SourceError> {
        self.check_cursor(page.has_more, &page.next_cursor, requested_cursor)?;
        Ok(page)
    }

    /// 导入分页不变量：`ImportPage` 没有 `hasMore`，非空 `nextCursor` 本身即
    /// 「还有下一页」的信号（协议 §8）。因此只需保证它与本次请求的 cursor 不同，
    /// 否则快照遍历原地踏步、会死循环。
    fn check_import_invariants(
        &self,
        page: &ImportPage,
        requested_cursor: &str,
    ) -> Result<(), SourceError> {
        if !page.next_cursor.is_empty() && page.next_cursor == requested_cursor {
            return Err(SourceError::Protocol(format!(
                "音源 {} 返回的 nextCursor 与请求 cursor 相同，导入分页没有进展",
                self.id
            )));
        }
        Ok(())
    }

    pub fn stderr_tail(&self) -> String {
        String::from_utf8_lossy(&self.stderr_tail.lock().unwrap()).into_owned()
    }

    /// 协议 §2 的关闭顺序：shutdown 通知 → 关 stdin → 等 2 秒 → kill 直接子进程。
    /// 不承诺整棵后代进程树回收，插件应自行结束自己创建的任务。
    pub fn shutdown(&self) {
        let _ = self.conn.notify(method::SHUTDOWN, json!({}));
        self.conn.close();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Ok(Some(_)) = self.child.lock().unwrap().try_wait() {
                break;
            }
            if Instant::now() >= deadline {
                self.kill();
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn kill(&self) {
        let _ = self.child.lock().unwrap().kill();
        let _ = self.child.lock().unwrap().wait();
    }

    pub fn is_running(&self) -> bool {
        self.conn.is_alive() && matches!(self.child.lock().unwrap().try_wait(), Ok(None) | Err(_))
    }
}

impl Drop for PluginClient {
    fn drop(&mut self) {
        // 保证不留孤儿进程。
        let _ = self.child.lock().unwrap().kill();
    }
}

fn from_value<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, SourceError> {
    serde_json::from_value(value).map_err(|e| SourceError::Protocol(format!("响应结构不合法: {e}")))
}
