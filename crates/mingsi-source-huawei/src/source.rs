//! [`HuaweiSource`]:把华为音乐的只读核心 + 账号侧接口接到插件网关,并如实上报身份与账号态。
//!
//! 三条主线都收在这个文件里:
//! - **握手**:[`Descriptor`] 逐字段复刻上游身份,能力位与实际实现同步——搜索/取流/歌词/歌单/
//!   导入全部落地,因此如实声明 `playlist` / `import` / `loginKinds:["webview"]`;
//! - **会话**:[`SessionStore`] 是内存快照,[`Source::on_ready`] 从宿主读回上次会话,
//!   [`Source::auth_login`] 走 OAuth/PKCE 换新会话并按宿主下发的写令牌落盘;
//! - **目录**:`search` / `playlists` / `playlist_detail` / `album_detail` / `artist_detail`
//!   / `discover` / `platform_history` / `import` 全部委托给 [`HuaweiApi`],本层只做参数
//!   拆解与协议装配。

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use mingsi_plugin::source::{
    Call, CallbackRule, DetailParams, ImportParams, LoginParams, LyricsParams, PageParams,
    PlaylistListParams, ResolveParams, SearchParams, Source,
};
use mingsi_proto::error::SourceError;
use mingsi_proto::types::{
    AccessLevel, Album, AlbumDetail, Artist, ArtistDetail, AuthResult, AuthState, AuthStatus,
    Capabilities, CollectionKind, DESCRIPTOR_SCHEMA_VERSION, Descriptor, DiscoverPage, HostService,
    ImportPage, LyricLine, Page, Playback, Playlist, PlaylistDetail, PlaylistKind, Track,
};
use uuid::Uuid;

use crate::api::{API_BASE, Http, HuaweiApi, PlaylistPage};
use crate::auth::Attempt;
use crate::session::{LOGIN_DOMAINS, SESSION_KEY, Session, SessionStore};

/// 缺省清晰度。上游按 quality 字符串取流,空值时回落到标准档。
const DEFAULT_QUALITY: &str = "standard";
/// 榜单清单的档位。实测只有 1=官方榜能给全十几个榜,2..6/8 都回空列表。
const OFFICIAL_CHART_TYPE: u32 = 1;
/// 发现页补的那一栏热门歌手给几张卡。卡片墙一排放得下,多了界面也懒得滚。
const DISCOVER_ARTIST_CARDS: u32 = 20;
/// 首次读登录态最多等 `on_ready` 多久。宿主会话读取是本机 RPC,正常应在毫秒级返回。
const READY_WAIT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct ReadyState {
    done: Mutex<bool>,
    changed: Condvar,
}

/// 华为音乐音源。持有网关与一条反向调用宿主的通道快照,可安全跨线程共享。
pub struct HuaweiSource {
    api: HuaweiApi,
    /// `on_ready` / `auth_login` 时留下的通道,供宿主稍后补发写令牌时用
    /// ([`Source::auth_persist_session`])。持有它等于多持有一个连接引用。
    host: Mutex<Option<Call>>,
    /// 只在显式验收环境打开。普通运行绝不为了排查而多写一套日志。
    acceptance: bool,
    /// 生产装配等待 `on_ready` 恢复会话后再读首次登录态;测试装配默认不等待。
    ready: Arc<ReadyState>,
    await_ready: bool,
}

impl HuaweiSource {
    pub fn new(http: impl Http + 'static) -> Self {
        Self::with_store(http, Arc::new(SessionStore::new()))
    }

    pub fn with_store(http: impl Http + 'static, store: Arc<SessionStore>) -> Self {
        Self::with_base_store(http, API_BASE, store)
    }

    /// 指定业务域(镜像/测试)。
    pub fn with_base_store(
        http: impl Http + 'static,
        base: &str,
        store: Arc<SessionStore>,
    ) -> Self {
        Self {
            api: HuaweiApi::with_base(http, base, store),
            host: Mutex::new(None),
            acceptance: false,
            ready: Arc::new(ReadyState::default()),
            await_ready: false,
        }
    }

    /// 验收 trace 总开关。由 `build_from_env` 读取环境变量,普通 `build` 保持关闭。
    pub(crate) fn with_acceptance(mut self, enabled: bool) -> Self {
        self.acceptance = enabled;
        self
    }

    /// 生产入口启用:第一次 `auth_status` 必须等宿主会话恢复,不能先报一个假的未登录。
    pub(crate) fn with_await_ready(mut self, enabled: bool) -> Self {
        self.await_ready = enabled;
        self
    }

    /// 会话仓库,测试与上层装配用。
    pub fn store(&self) -> &Arc<SessionStore> {
        self.api.store()
    }

    fn channel(&self) -> std::sync::MutexGuard<'_, Option<Call>> {
        self.host.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn mark_ready(&self) {
        let mut done = self.ready.done.lock().unwrap_or_else(|e| e.into_inner());
        *done = true;
        self.ready.changed.notify_all();
    }

    /// 等 `on_ready` 把宿主会话灌完。超时后仍继续运行,但由验收日志明确留下痕迹。
    fn wait_ready(&self) -> bool {
        if !self.await_ready {
            return true;
        }
        let done = self.ready.done.lock().unwrap_or_else(|e| e.into_inner());
        let (done, timeout) = self
            .ready
            .changed
            .wait_timeout_while(done, READY_WAIT, |ready| !*ready)
            .unwrap_or_else(|e| e.into_inner());
        let ready = *done;
        drop(done);
        if !ready && timeout.timed_out() {
            self.host_log("warn", "[acceptance] plugin.ready wait timed out");
        }
        ready
    }

    /// 验收日志只走已有宿主日志通道。先克隆再释放锁,避免持锁做反向 RPC。
    fn host_log(&self, level: &str, message: &str) {
        if !self.acceptance {
            return;
        }
        let Some(call) = self.channel().as_ref().map(Call::detached) else {
            return;
        };
        call.log(level, message);
    }

    /// 记录一次操作的结论。错误只报类别,不把可能带 URL/凭据的 message 写进日志。
    fn trace_result<T>(
        &self,
        op: &str,
        started: Instant,
        result: &Result<T, SourceError>,
        detail: impl FnOnce(&T) -> String,
    ) {
        if !self.acceptance {
            return;
        }
        let elapsed_ms = started.elapsed().as_millis();
        let session = self.store().session().is_some_and(|s| s.usable());
        match result {
            Ok(value) => self.host_log(
                "info",
                &format!(
                    "[acceptance] {op} ok elapsed_ms={elapsed_ms} session={session} {}",
                    detail(value)
                ),
            ),
            Err(error) => {
                self.host_log(
                    "error",
                    &acceptance_error_line(op, elapsed_ms, session, error),
                );
            }
        }
    }

    /// 只凭本机那份会话判登录态,一次网都不出。
    ///
    /// 两条判据都算数:平台当面回绝过,以及手上任一张票的到期时刻已经走过去(看最短的那一张)。
    /// 后一条不必联网就能说清,省得开机那一屏拿「已登录」把用户骗到第一次播放才报错。
    fn local_state(&self) -> AuthState {
        let store = self.store();
        match store.session().filter(|s| s.usable()) {
            None => AuthState::SignedOut,
            Some(session) if store.expired() || session.is_expired(Utc::now()) => {
                AuthState::Expired
            }
            Some(_) => AuthState::SignedIn,
        }
    }

    /// 由当前会话快照拼鉴权状态。`state` 由调用方决定(本地推断还是联网校验)。
    fn status(&self, state: AuthState) -> AuthStatus {
        let store = self.store();
        let session = store.session().filter(|s| s.usable());
        match (state, session) {
            (_, None) => AuthStatus {
                state: AuthState::SignedOut,
                ..Default::default()
            },
            (state, Some(session)) => AuthStatus {
                state,
                account_key: Some(session.account_key()),
                // 报的是两张票里短的那一张:音乐票那串写着七天,账号票一小时过完业务就全废。
                // 拿七天交给宿主,等于明知还剩六天却让用户一按播放就撞 990000。
                // 能把时刻读出来就归一成 RFC3339,宿主才能算出还剩多久;读不出来就原样给。
                expires_at: session
                    .earliest_expiry()
                    .map(|at| at.to_rfc3339())
                    .or_else(|| {
                        (!session.expire_time.is_empty()).then(|| session.expire_time.clone())
                    }),
                last_verified_at: store.verified_at(),
                // revision 为 0 说明只活在内存里,还没成功写进宿主。
                ephemeral: Some(store.revision() == 0),
                display_name: None,
            },
        }
    }

    /// 把宿主读回的会话灌进内存。任何异常值都降级成「未登录」,绝不带着坏凭据继续跑。
    fn apply_host_session(&self, fetched: Option<(String, u64)>) {
        match fetched.and_then(|(raw, revision)| Session::import(&raw).map(|s| (s, revision))) {
            Some((session, revision)) => self.store().set(Some(session), revision),
            None => self.store().clear(),
        }
    }

    /// 回调地址 → 音乐会话:授权码换 access_token,再换音乐 token,最后联网验一次。
    ///
    /// 中途失败要区分:业务/凭据问题清空内存快照;网络类故障保留凭据,让宿主重试。
    fn exchange_session(
        &self,
        attempt: &Attempt,
        callback_url: &str,
    ) -> Result<Session, SourceError> {
        // accept 会把授权码记在尝试里,exchange_form 取一次即销毁 verifier。
        let started = Instant::now();
        let accepted = attempt.accept(callback_url);
        self.trace_result("login.callback", started, &accepted, |_| "accepted".into());
        accepted?;

        let started = Instant::now();
        let form = attempt.exchange_form();
        self.trace_result("login.form", started, &form, |_| "ready".into());
        let form = form?;

        let started = Instant::now();
        let access = self.api.exchange_access_token(&form);
        // 详情里带的是响应字段形状与换回来的期限,不含任何凭据值:平台到底下发了什么,
        // 只能靠这样一行留证——它直接决定了往后能不能静默续命。
        self.trace_result("login.access_token", started, &access, |tokens| {
            format!(
                "shape=[{}] access_expire_at={}",
                tokens.shape, tokens.access_expire_at
            )
        });
        let access = access?;

        let started = Instant::now();
        let session = self.api.login_ex_raw(&access.access_token);
        self.trace_result(
            "login.music_session",
            started,
            &session,
            |(created, shape)| {
                format!("shape=[{}] music_expireTime={}", shape, created.expire_time)
            },
        );
        let (session, _music_shape) = session?;
        // 账号两张票连同各自的寿命一并抄下:续期看的是 `access_expire_at`,不是音乐票那串七天后的 `expireTime`。
        let session = Session {
            access_token: access.access_token,
            refresh_token: access.refresh_token,
            access_expire_at: access.access_expire_at,
            refresh_expire_at: access.refresh_expire_at,
            ..session
        };

        // 先入内存,validate_session 才带得上 token。
        let revision = self.store().revision();
        self.store().set(Some(session.clone()), revision);
        let started = Instant::now();
        let verified = self.api.validate_session();
        self.trace_result("login.validate", started, &verified, |_| "verified".into());
        if let Err(e) = verified {
            if matches!(e, SourceError::Login(_)) {
                self.store().clear();
                return Err(SourceError::Login(
                    "登录后账号校验未通过,请重试".to_string(),
                ));
            }
            // 校验请求本身失败(网络/限流)不影响已拿到的凭据,按成功处理。
        } else {
            self.store().mark_verified();
        }
        Ok(session)
    }

    /// 落盘到宿主。冲突时读回最新版本号再试一次;失败只影响 `persisted`,不影响本次登录。
    fn persist_session(
        &self,
        call: &Call,
        session: &Session,
        write_token: &str,
    ) -> Result<u64, SourceError> {
        let started = Instant::now();
        let result = (|| {
            let value = session.export()?;
            let revision = self.store().revision();
            match call.session_set(SESSION_KEY, &value, revision, write_token) {
                Ok(revision) => Ok(revision),
                Err(SourceError::Permission(_)) | Err(SourceError::Protocol(_)) => {
                    let latest = call
                        .session_get(SESSION_KEY)?
                        .map(|(_, revision)| revision)
                        .unwrap_or(0);
                    call.session_set(SESSION_KEY, &value, latest, write_token)
                }
                Err(e) => Err(e),
            }
        })();
        self.trace_result("session.persist", started, &result, |revision| {
            format!("revision={revision}")
        });
        result
    }
}

impl Source for HuaweiSource {
    fn descriptor(&self, assigned_id: &str) -> Descriptor {
        Descriptor {
            schema_version: DESCRIPTOR_SCHEMA_VERSION,
            // id 由 SDK 用 assignedId 覆盖,这里填的只是占位。
            id: assigned_id.to_string(),
            name: "华为音乐".to_string(),
            short_name: Some("华".to_string()),
            accent: Some("#C7000B".to_string()),
            capabilities: Capabilities {
                search: true,
                playlist: true,
                import: true,
                resolve: true,
                lyrics: true,
                discover: true,
                // 收藏与歌单都能导入;榜单只作为歌单档位出现,没有独立集合。
                collections: vec![CollectionKind::Favorites, CollectionKind::Playlist],
                max_page_size: Some(50),
                login_kinds: vec!["webview".to_string()],
                // 搜索与免费曲取流匿名可用,需要登录的方法会直接返回 Login 错误,
                // 上游 descriptor 没有等价字段,这里如实留空。
                login_required: Vec::new(),
            },
            // 忠实复刻上游媒体域名后缀策略。
            resource_domains: vec![
                ".dbankcdn.cn".to_string(),
                ".tingmall.com".to_string(),
                ".kuke.com".to_string(),
            ],
        }
    }

    fn required_host_services(&self) -> Vec<HostService> {
        // 会话要落盘、登录要开窗口、故障要能进宿主日志——与参考实现同一组依赖。
        vec![HostService::Session, HostService::Webview, HostService::Log]
    }

    fn on_ready(&self, call: &Call) {
        let started = Instant::now();
        // 通道快照先存下:即便宿主没有会话,后续 persistSession 也还有路可走。
        *self.channel() = Some(call.detached());
        if !self.store().loaded() {
            match call.session_get(SESSION_KEY) {
                Ok(found) => self.apply_host_session(found),
                Err(e) => {
                    call.log("warn", &format!("读取宿主会话失败,按未登录处理: {e}"));
                    self.store().clear();
                }
            }
        }
        let session = self.store().session().is_some_and(|s| s.usable());
        self.mark_ready();
        self.host_log(
            "info",
            &format!(
                "[acceptance] plugin.ready ok elapsed_ms={} session_restored={session} ephemeral={}",
                started.elapsed().as_millis(),
                self.store().revision() == 0
            ),
        );
    }

    fn auth_status(&self) -> Result<AuthStatus, SourceError> {
        self.wait_ready();
        let started = Instant::now();
        let result = {
            let state = self.local_state();
            Ok(self.status(state))
        };
        self.trace_result("auth.status", started, &result, |status| {
            format!("state={:?} ephemeral={:?}", status.state, status.ephemeral)
        });
        result
    }

    fn auth_verify(&self) -> Result<AuthStatus, SourceError> {
        // 开机自动校验可能在 `on_ready` 把会话读回来之前就跑到,不等一下就等于白跑一次。
        self.wait_ready();
        let started = Instant::now();
        let result = (|| {
            if self.store().session().is_none() {
                return Ok(AuthStatus {
                    state: AuthState::SignedOut,
                    ..Default::default()
                });
            }
            let status = match self.api.validate_session() {
                Ok(()) => {
                    self.store().mark_verified();
                    AuthState::SignedIn
                }
                // 平台当面说这份凭据不行(401/403):判过期,界面该催一次重登。
                Err(SourceError::Login(_)) => AuthState::Expired,
                // 答了话却没让过(业务码不对、响应不像话):说不准是限流、灰度还是这一问
                // 本身不合,拿它断言凭据死了,就过头了。真机里见过一份确定有效的会话:开机头
                // 两问都吃 990000,隔几百毫秒界面自己发的同一问却读出了 12 条歌单。所以
                // 这类回话只当没探着,沿用本机那份判断——真要是凭据死了,401 会把快照
                // 当场改成过期,不需要靠业务码去猜。真正的码留在日志里供人回溯。
                Err(SourceError::Other(msg)) | Err(SourceError::Protocol(msg)) => {
                    self.host_log("warn", &format!("auth.verify 被业务侧挡回: {msg}"));
                    self.local_state()
                }
                // 断网、超时、限流这些什么也没说明:沿用本机那份判断,不拿一次抖动改口。
                Err(_) => self.local_state(),
            };
            Ok(self.status(status))
        })();
        self.trace_result("auth.verify", started, &result, |status| {
            format!("state={:?} ephemeral={:?}", status.state, status.ephemeral)
        });
        result
    }

    fn auth_login(&self, call: &Call, params: LoginParams) -> Result<AuthResult, SourceError> {
        let started = Instant::now();
        let result: Result<AuthResult, SourceError> = (|| {
            if !params.kind.is_empty() && params.kind != "webview" {
                return Err(SourceError::Unsupported(format!(
                    "华为音乐只支持 webview 登录,收到 {}",
                    params.kind
                )));
            }
            *self.channel() = Some(call.detached());
            self.host_log(
                "info",
                &format!("[acceptance] login started silent={}", params.silent),
            );

            let attempt = Attempt::new();
            let attempt_id = if params.attempt_id.is_empty() {
                format!("huawei-{}", Uuid::new_v4().simple())
            } else {
                params.attempt_id.clone()
            };
            let rule = CallbackRule {
                scheme: "hms".to_string(),
                host: "redirect_uri".to_string(),
                path: String::new(),
            };
            let domains = LOGIN_DOMAINS.iter().map(|d| d.to_string()).collect();
            let view = match call.open_login_window(
                &attempt_id,
                &attempt.authorize_url(),
                domains,
                rule,
                params.silent,
            ) {
                Ok(view) => view,
                Err(error) => {
                    let session = self.store().session().is_some_and(|s| s.usable());
                    self.host_log(
                        "error",
                        &acceptance_error_line(
                            "login.window",
                            started.elapsed().as_millis(),
                            session,
                            &error,
                        ),
                    );
                    return Err(error);
                }
            };
            self.host_log(
                "info",
                &format!(
                    "[acceptance] login.window ok elapsed_ms={} canceled={}",
                    started.elapsed().as_millis(),
                    view.canceled
                ),
            );
            if view.canceled {
                return Ok(failed_login(
                    SourceError::Other("已取消登录".to_string()),
                    self.status(self.local_state()),
                ));
            }
            let session = match self.exchange_session(&attempt, &view.callback_url) {
                Ok(session) => session,
                // 用户取消、回调被拒、兑换失败都按「未登录」收尾,把分类交给宿主展示。
                Err(error) => {
                    let session = self.store().session().is_some_and(|s| s.usable());
                    self.host_log(
                        "error",
                        &acceptance_error_line(
                            "login.exchange",
                            started.elapsed().as_millis(),
                            session,
                            &error,
                        ),
                    );
                    return Ok(failed_login(error, self.status(self.local_state())));
                }
            };
            let revision = self
                .persist_session(call, &session, &params.write_token)
                .ok();
            let persisted = revision.is_some();
            // 落盘失败时把 revision 归 0:会话只在内存里,authStatus.ephemeral 要如实反映这一点。
            self.store().set(Some(session), revision.unwrap_or(0));
            Ok(AuthResult {
                succeeded: true,
                persisted,
                status: self.status(AuthState::SignedIn),
                error_code: None,
                error_message: None,
            })
        })();
        self.trace_result("login", started, &result, |auth| {
            format!(
                "succeeded={} persisted={} state={:?}",
                auth.succeeded, auth.persisted, auth.status.state
            )
        });
        result
    }

    fn auth_logout(&self) -> Result<(), SourceError> {
        let started = Instant::now();
        let result = {
            // 落盘清理由宿主负责(它持有命名空间与 `session_clear`),插件只保证内存里不再留凭据。
            self.store().clear();
            Ok(())
        };
        self.trace_result("auth.logout", started, &result, |_| "cleared".into());
        result
    }

    fn auth_persist_session(
        &self,
        _operation_id: &str,
        write_token: &str,
    ) -> Result<bool, SourceError> {
        let started = Instant::now();
        let result = (|| {
            let call = self
                .channel()
                .as_ref()
                .map(Call::detached)
                .ok_or_else(|| SourceError::Unavailable("宿主通道尚未就绪".to_string()))?;
            let session = self
                .store()
                .session()
                .filter(|s| s.usable())
                .ok_or_else(|| SourceError::Login("没有可持久化的会话".to_string()))?;
            let revision = self.persist_session(&call, &session, write_token)?;
            self.store().set(Some(session), revision);
            Ok(true)
        })();
        self.trace_result("auth.persist_session", started, &result, |persisted| {
            format!("persisted={persisted}")
        });
        result
    }

    fn search(&self, params: SearchParams) -> Result<Page<Track>, SourceError> {
        let started = Instant::now();
        let result = self
            .api
            .search_with_diagnostics(&params.query, &params.cursor, params.limit);
        self.trace_result("search", started, &result, |(page, diagnostics)| {
            format!("{} {}", page_trace(page), diagnostics.trace_line())
        });
        result.map(|(page, _)| page)
    }

    fn playlists(&self, params: PlaylistListParams) -> Result<Page<Playlist>, SourceError> {
        let started = Instant::now();
        let result = (|| {
            // 榜单不挂在收藏里,是平台官方榜:匿名可读,所以要抢在「需要先登录」之前分岔。
            if params.kind == Some(PlaylistKind::Chart) {
                return self
                    .api
                    .chart_lists(OFFICIAL_CHART_TYPE, &params.cursor, params.limit);
            }
            let mut items = self.api.playlists()?;
            // 平台一次给全量,档位筛选在本地做;因此不存在后续页。
            if let Some(want) = params.kind {
                items.retain(|list| list.kind == want);
            }
            Ok(Page {
                items,
                next_cursor: String::new(),
                has_more: false,
            })
        })();
        self.trace_result("playlists", started, &result, page_trace);
        result
    }

    fn playlist_detail(&self, params: DetailParams) -> Result<PlaylistDetail, SourceError> {
        let started = Instant::now();
        let result = (|| {
            let kind = params.r#ref.playlist_kind.unwrap_or_default();
            let endpoint = endpoint_for(kind)?;
            let got: PlaylistPage = self.api.playlist_tracks(
                &params.r#ref.id,
                endpoint,
                &params.cursor,
                params.limit,
            )?;
            Ok(PlaylistDetail {
                playlist: Playlist {
                    source: String::new(),
                    id: params.r#ref.id,
                    kind,
                    name: got.name.unwrap_or_default(),
                    description: got.description,
                    cover_url: got.cover_url,
                    track_count: got.total,
                },
                tracks: got.page.items,
                next_cursor: got.page.next_cursor,
                has_more: got.page.has_more,
                truncated: false,
                // 收录歌单与官方榜都是公开内容,匿名可读;自建歌单必须有会话。
                access: match endpoint {
                    "collected" | "chart" => AccessLevel::Anonymous,
                    _ => AccessLevel::Login,
                },
            })
        })();
        self.trace_result("playlist.detail", started, &result, |detail| {
            format!(
                "kind={:?} items={} has_more={} cursor={} access={:?}",
                detail.playlist.kind,
                detail.tracks.len(),
                detail.has_more,
                trace_cursor(&detail.next_cursor),
                detail.access
            )
        });
        result
    }

    fn album_detail(&self, params: DetailParams) -> Result<AlbumDetail, SourceError> {
        let started = Instant::now();
        let result = (|| {
            let got = self
                .api
                .album_detail(&params.r#ref.id, &params.cursor, params.limit)?;
            // 专辑那一页的副标题:歌手名配发行年份,两个都拿得到才拼一行。
            let year = crate::mapping::release_year(got.meta.release_date.as_deref());
            let subtitle = match (got.meta.subtitle, year) {
                (Some(artist), Some(year)) => Some(format!("{artist} · {year}")),
                (artist, year) => artist.or(year),
            };
            Ok(AlbumDetail {
                album: Album {
                    id: Some(params.r#ref.id),
                    title: got.meta.title.unwrap_or_default(),
                    cover_url: got.meta.cover_url,
                },
                subtitle,
                description: got.meta.description,
                track_count: got.meta.count,
                tracks: got.page.items,
                next_cursor: got.page.next_cursor,
                has_more: got.page.has_more,
                truncated: false,
                access: AccessLevel::Anonymous,
            })
        })();
        self.trace_result("album.detail", started, &result, |detail| {
            format!(
                "title_len={} items={} has_more={} cursor={}",
                detail.album.title.chars().count(),
                detail.tracks.len(),
                detail.has_more,
                trace_cursor(&detail.next_cursor)
            )
        });
        result
    }

    fn artist_detail(&self, params: DetailParams) -> Result<ArtistDetail, SourceError> {
        let started = Instant::now();
        let result = (|| {
            let got = self
                .api
                .artist_detail(&params.r#ref.id, &params.cursor, params.limit)?;
            // 专辑那一档本端一次拿完,没给游标;拿空游标 + has_more=false 实话实说。
            Ok(ArtistDetail {
                artist: Artist {
                    id: Some(params.r#ref.id),
                    name: got.meta.title.unwrap_or_default(),
                    cover_url: got.meta.cover_url,
                },
                subtitle: got.meta.subtitle,
                description: got.meta.description,
                track_count: got.meta.count,
                tracks: got.tracks.items,
                albums: got.albums,
                next_tracks_cursor: got.tracks.next_cursor,
                next_albums_cursor: String::new(),
                has_more_tracks: got.tracks.has_more,
                has_more_albums: false,
                truncated: false,
            })
        })();
        self.trace_result("artist.detail", started, &result, |detail| {
            format!(
                "name_len={} tracks={} albums={} has_more={} cursor={}",
                detail.artist.name.chars().count(),
                detail.tracks.len(),
                detail.albums.len(),
                detail.has_more_tracks,
                trace_cursor(&detail.next_tracks_cursor)
            )
        });
        result
    }

    fn discover(&self, params: PageParams) -> Result<DiscoverPage, SourceError> {
        let started = Instant::now();
        let result = (|| {
            // 首页一次给完一切,没有第二页:给了游标就是请求越界,回空而不是重抽一次。
            if !params.cursor.trim().is_empty() {
                return Ok(DiscoverPage {
                    sections: Vec::new(),
                    next_cursor: String::new(),
                    has_more: false,
                });
            }
            let mut page = self.api.discover()?;
            // 首页那几栏里没有艺人卡,而艺人详情总得有个入口,所以补一栏热门歌手。
            // 这一枪失败不该把整页拖掉:首页已经读到了就照给。
            match self.api.top_artists(DISCOVER_ARTIST_CARDS) {
                Ok(section) if !section.cards.is_empty() => page.sections.push(section),
                Ok(_) => self.host_log("warn", "热门歌手栏回空,已略过"),
                Err(e) => self.host_log(
                    "warn",
                    &format!("热门歌手栏读取失败,已略过: {:?}", e.kind()),
                ),
            }
            Ok(page)
        })();
        self.trace_result("discover", started, &result, |page| {
            let cards = page
                .sections
                .iter()
                .map(|section| section.cards.len())
                .sum::<usize>();
            format!("sections={} cards={cards}", page.sections.len())
        });
        result
    }

    fn platform_history(&self, params: PageParams) -> Result<Page<Track>, SourceError> {
        let started = Instant::now();
        let result = (|| {
            if !params.cursor.trim().is_empty() {
                // 平台只给一次快照,第二页明确为空,免得宿主反复请求。
                return Ok(Page {
                    items: Vec::new(),
                    next_cursor: String::new(),
                    has_more: false,
                });
            }
            self.api.history()
        })();
        self.trace_result("history", started, &result, page_trace);
        result
    }

    fn import(&self, params: ImportParams) -> Result<ImportPage, SourceError> {
        let started = Instant::now();
        let result = (|| {
            let page = match params.collection.kind {
                CollectionKind::Favorites => self.api.favorites(&params.cursor, params.limit)?,
                CollectionKind::Playlist => {
                    let kind = params.collection.playlist_kind.unwrap_or_default();
                    let endpoint = endpoint_for(kind)?;
                    let id = params
                        .collection
                        .id
                        .as_deref()
                        .filter(|id| !id.trim().is_empty())
                        .ok_or_else(|| SourceError::Protocol("导入歌单缺少 id".to_string()))?;
                    self.api
                        .playlist_tracks(id, endpoint, &params.cursor, params.limit)?
                        .page
                }
            };
            Ok(ImportPage {
                tracks: page.items,
                next_cursor: page.next_cursor,
                // 平台没有「这一页不完整」的信号;远端删除也只能由宿主确认后判定。
                partial: false,
                remote_deleted: false,
            })
        })();
        self.trace_result("import", started, &result, |page| {
            format!(
                "items={} cursor={} partial={} remote_deleted={}",
                page.tracks.len(),
                trace_cursor(&page.next_cursor),
                page.partial,
                page.remote_deleted
            )
        });
        result
    }

    fn resolve(&self, params: ResolveParams) -> Result<Playback, SourceError> {
        let started = Instant::now();
        let result = (|| {
            let quality = normalize_quality(&params.quality)?;
            self.api
                .song_url(&params.track.id, quality, params.track.duration_seconds)
        })();
        self.trace_result("resolve", started, &result, |playback| {
            format!(
                "quality={} access={:?} duration={:?} has_url={}",
                playback.quality,
                playback.access,
                playback.duration_seconds,
                !playback.url.is_empty()
            )
        });
        result
    }

    fn lyrics(&self, params: LyricsParams) -> Result<Vec<LyricLine>, SourceError> {
        let started = Instant::now();
        let result = (|| {
            let id = params
                .track_id()
                .ok_or_else(|| SourceError::Protocol("歌词请求缺少曲目 id".to_string()))?;
            self.api.lyric(id)
        })();
        self.trace_result("lyrics", started, &result, |lines| {
            let words = lines.iter().map(|line| line.words.len()).sum::<usize>();
            format!("lines={} words={words}", lines.len())
        });
        result
    }
}

/// 登录失败的统一收尾:把领域错误翻译成宿主可直接展示的 `AuthResult`。
///
/// 登录态照本机那份快照报,不写死「未登录」:用户只是把授权窗关掉时,手里那份
/// 七天有效的凭据原样没动;抹成未登录会让界面跟实际能力对不上。
fn failed_login(error: SourceError, status: AuthStatus) -> AuthResult {
    let rpc = error.to_rpc();
    AuthResult {
        succeeded: false,
        persisted: false,
        status,
        error_code: Some(rpc.code),
        error_message: Some(rpc.message),
    }
}

/// 验收错误行只包含错误类别。底层 message 可能带媒体签名地址,绝不能原样透出。
fn acceptance_error_line(op: &str, elapsed_ms: u128, session: bool, error: &SourceError) -> String {
    format!(
        "[acceptance] {op} failed elapsed_ms={elapsed_ms} session={session} kind={:?}",
        error.kind()
    )
}

/// 游标只允许十进制数字出现在验收日志里;空值记为 none,异常值记为 invalid。
fn trace_cursor(raw: &str) -> String {
    if raw.is_empty() {
        "none".to_string()
    } else {
        raw.parse::<u64>()
            .map(|n| n.to_string())
            .unwrap_or_else(|_| "invalid".to_string())
    }
}

fn page_trace<T>(page: &Page<T>) -> String {
    format!(
        "items={} has_more={} cursor={}",
        page.items.len(),
        page.has_more,
        trace_cursor(&page.next_cursor)
    )
}

/// 协议档位 → 平台端点。榜单在协议里就是一个歌单档位,对应公开的榜单详情接口。
fn endpoint_for(kind: PlaylistKind) -> Result<&'static str, SourceError> {
    match kind {
        PlaylistKind::Owned => Ok("owned"),
        PlaylistKind::Favorite => Ok("collected"),
        PlaylistKind::Chart => Ok("chart"),
    }
}

/// 华为只认两个档位(参考实现同构):空值回落 standard,常见别名收敛,
/// 其余直接拒——宁可不播,也不能把「hires」悄悄当成标准档交付。
fn normalize_quality(raw: &str) -> Result<&'static str, SourceError> {
    let q = raw.trim().to_ascii_lowercase();
    match q.as_str() {
        "" | "standard" | "normal" | "mp3" | "hq" => Ok(DEFAULT_QUALITY),
        "lossless" | "flac" | "sq" | "hires" | "hi-res" => Ok("lossless"),
        _ => Err(SourceError::Unsupported(format!(
            "华为音乐不支持该清晰度: {raw}(只认 standard / lossless)"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{
        ALBUM_DETAIL_PATH, ARTIST_DETAIL_PATH, ARTIST_SONGS_PATH, ARTIST_TOP_PATH, CHART_ALL_PATH,
        CHART_DETAIL_PATH, FAVORITE_ALL_PATH, FILE_PATH, HISTORY_PATH, LOGIN_EX_PATH,
        MUSICLIST_DETAIL_PATH, PAGE_DETAIL_PATH, PLAYLIST_DETAIL_PATH, SEARCH_PATH,
    };
    use crate::session::TOKEN_ENDPOINT;
    use mingsi_proto::types::{Access, CollectionRef, DiscoverKind, EntityRef};
    use serde_json::{Value, json};
    use std::collections::HashMap;

    struct StubHttp {
        posts: HashMap<String, Value>,
    }

    impl StubHttp {
        fn new(posts: Vec<(&str, Value)>) -> Self {
            Self {
                posts: posts.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
            }
        }
        fn lookup(&self, url: &str) -> Result<Value, SourceError> {
            self.posts
                .get(url)
                .cloned()
                // GET 带 query,按路径前缀匹配。
                .or_else(|| {
                    self.posts
                        .iter()
                        .find(|(k, _)| url.starts_with(k.as_str()))
                        .map(|(_, v)| v.clone())
                })
                .ok_or_else(|| SourceError::NotFound(format!("桩无 {url}")))
        }
    }

    impl Http for StubHttp {
        fn post_json(
            &self,
            url: &str,
            _body: &Value,
            _token: Option<&str>,
        ) -> Result<Value, SourceError> {
            self.lookup(url)
        }
        fn get_json(&self, url: &str, _token: Option<&str>) -> Result<Value, SourceError> {
            self.lookup(url)
        }
        fn post_form(&self, url: &str, _form: &[(String, String)]) -> Result<Value, SourceError> {
            self.lookup(url)
        }
        fn get_text(&self, url: &str) -> Result<String, SourceError> {
            Err(SourceError::NotFound(format!("桩无文本 {url}")))
        }
    }

    fn ok_envelope(payload: Value) -> Value {
        let mut obj = payload.as_object().cloned().unwrap_or_default();
        obj.insert("resultCode".into(), json!("000000"));
        json!({ "result": obj })
    }

    fn source_with(posts: Vec<(&str, Value)>) -> HuaweiSource {
        HuaweiSource::with_base_store(StubHttp::new(posts), "", Arc::new(SessionStore::new()))
    }

    /// 一律回 401/403 的网络桩(Http 层把它们归成 [`SourceError::Login`])。
    struct Unauthorized;
    impl Http for Unauthorized {
        fn post_json(&self, _u: &str, _b: &Value, _t: Option<&str>) -> Result<Value, SourceError> {
            Err(SourceError::Login("接口返回未授权".into()))
        }
        fn get_json(&self, _u: &str, _t: Option<&str>) -> Result<Value, SourceError> {
            Err(SourceError::Login("接口返回未授权".into()))
        }
        fn post_form(&self, _u: &str, _f: &[(String, String)]) -> Result<Value, SourceError> {
            Err(SourceError::Login("接口返回未授权".into()))
        }
        fn get_text(&self, _u: &str) -> Result<String, SourceError> {
            Err(SourceError::Login("接口返回未授权".into()))
        }
    }

    /// 装一个已登录的源(会话已在内存,revision 非 0 表示落过盘)。
    fn signed_source(posts: Vec<(&str, Value)>) -> HuaweiSource {
        signed_source_with(StubHttp::new(posts))
    }

    fn signed_source_with(http: impl Http + 'static) -> HuaweiSource {
        let src = HuaweiSource::with_base_store(http, "", Arc::new(SessionStore::new()));
        src.store().set(
            Some(Session {
                token: "tok".to_string(),
                sns_user_id: "u1".to_string(),
                expire_time: "2030-01-01T00:00:00Z".to_string(),
                ..Default::default()
            }),
            4,
        );
        src
    }

    /// 把「从现在起 N 秒后」写成平台那种 UTC 紧凑串(负数即已经过了 N 秒)。
    fn stamp_from_now(secs: i64) -> String {
        (Utc::now() + chrono::Duration::seconds(secs))
            .format("%Y%m%d%H%M%S")
            .to_string()
    }

    #[test]
    fn acceptance_trace_is_opt_in() {
        let src = source_with(vec![]);
        assert!(!src.acceptance, "普通 build 不应写验收日志");
        assert!(src.with_acceptance(true).acceptance);
    }

    #[test]
    fn production_wait_skips_until_ready_marked() {
        let src = source_with(vec![]);
        assert!(src.wait_ready(), "测试装配不等待宿主回调");
        let src = src.with_await_ready(true);
        assert!(!*src.ready.done.lock().unwrap());
        src.mark_ready();
        assert!(src.wait_ready());
    }

    #[test]
    fn acceptance_error_and_cursor_trace_are_sanitized() {
        let secret = "TOKEN-SECRET";
        let line = acceptance_error_line(
            "resolve",
            12,
            true,
            &SourceError::Network(secret.to_string()),
        );
        assert!(!line.contains(secret));
        assert!(line.contains("kind=Network"));

        assert_eq!(trace_cursor(""), "none");
        assert_eq!(trace_cursor("42"), "42");
        assert_eq!(trace_cursor("signature=TOKEN-SECRET"), "invalid");
        let page = Page::<Track> {
            items: Vec::new(),
            next_cursor: "signature=TOKEN-SECRET".to_string(),
            has_more: true,
        };
        let detail = page_trace(&page);
        assert!(!detail.contains(secret));
        assert!(detail.contains("cursor=invalid"));
    }

    #[test]
    fn descriptor_declares_full_capability_set() {
        let src = source_with(vec![]);
        let d = src.descriptor("huawei");
        assert_eq!(d.name, "华为音乐");
        assert_eq!(d.short_name.as_deref(), Some("华"));
        assert_eq!(d.accent.as_deref(), Some("#C7000B"));
        assert_eq!(
            d.resource_domains,
            vec![".dbankcdn.cn", ".tingmall.com", ".kuke.com"]
        );
        assert_eq!(d.badge(), "华");
        let cap = &d.capabilities;
        assert_eq!(cap.max_page_size, Some(50));
        assert!(
            cap.search && cap.resolve && cap.lyrics && cap.playlist && cap.import && cap.discover,
            "六项能力都已实现: {cap:?}"
        );
        assert_eq!(cap.login_kinds, vec!["webview".to_string()]);
        assert_eq!(
            cap.collections,
            vec![CollectionKind::Favorites, CollectionKind::Playlist]
        );
        assert_eq!(
            src.required_host_services(),
            vec![HostService::Session, HostService::Webview, HostService::Log]
        );
    }

    #[test]
    fn auth_status_reads_local_snapshot_only() {
        let src = source_with(vec![]);
        let out = src.auth_status().unwrap();
        assert_eq!(out.state, AuthState::SignedOut);
        assert_eq!(out.account_key, None);

        let src = signed_source(vec![]);
        let in_ = src.auth_status().unwrap();
        assert_eq!(in_.state, AuthState::SignedIn);
        assert_eq!(in_.account_key.as_deref(), Some("huawei:u1"));
        assert_eq!(in_.expires_at.as_deref(), Some("2030-01-01T00:00:00Z"));
        assert_eq!(in_.ephemeral, Some(false), "revision=4 表示已经落过盘");
        // 状态快照绝不能带出 token。
        assert!(!format!("{in_:?}").contains("tok"));
    }

    #[test]
    fn a_platform_deadline_already_past_says_expired_without_the_network() {
        // 第七天一过:手上那份的到期时刻已经走过去,不必联网就该改口「已过期」。
        let src = source_with(vec![]);
        src.store().set(
            Some(Session {
                token: "music".into(),
                sns_user_id: "u1".into(),
                expire_time: stamp_from_now(-60),
                refresh_token: "rt".into(),
                ..Default::default()
            }),
            9,
        );
        let status = src.auth_status().unwrap();
        assert_eq!(status.state, AuthState::Expired);
        assert_eq!(
            status.account_key.as_deref(),
            Some("huawei:u1"),
            "过期也得留住是谁的账号"
        );
        assert_eq!(status.ephemeral, Some(false));
        // 归一成 RFC3339,宿主才算得出还剩几天。
        assert!(
            status
                .expires_at
                .as_deref()
                .is_some_and(|v| v.ends_with("+00:00"))
        );

        // 还剩一整天的,照旧是已登录,不该提前把人吓下线。
        src.store().set(
            Some(Session {
                token: "music".into(),
                sns_user_id: "u1".into(),
                expire_time: stamp_from_now(24 * 3600),
                refresh_token: "rt".into(),
                ..Default::default()
            }),
            9,
        );
        assert_eq!(src.auth_status().unwrap().state, AuthState::SignedIn);
    }

    #[test]
    fn a_dead_account_ticket_says_expired_even_when_the_music_one_reads_seven_days() {
        use chrono::DateTime;
        // 实测过的那一档:音乐票写着七天,账号票一小时就死,之后业务端点一律 990000。
        // 本机判断与交给宿主的到期时刻都得跟短的那一张,否则界面拿着「还剩六天」骗人。
        let dead_at = Utc::now().timestamp() - 60;
        let src = source_with(vec![]);
        src.store().set(
            Some(Session {
                token: "music".into(),
                sns_user_id: "u1".into(),
                expire_time: stamp_from_now(7 * 24 * 3600),
                access_token: "at".into(),
                access_expire_at: dead_at,
                ..Default::default()
            }),
            9,
        );
        let status = src.auth_status().unwrap();
        assert_eq!(status.state, AuthState::Expired, "账号票过了点就该改口");
        let shown = DateTime::parse_from_rfc3339(status.expires_at.as_deref().unwrap())
            .expect("到期时刻该已归一成 RFC3339");
        assert_eq!(
            shown.timestamp(),
            dead_at,
            "报给宿主的必须是那张已死的账号票,不是七天后的音乐票"
        );
    }

    #[test]
    fn a_startup_verify_renews_an_expired_token_instead_of_giving_up() {
        // 开机校验撞上到期:手里有 refresh_token 就先静默换一张,再把状态报成已登录。
        let src = HuaweiSource::with_base_store(
            StubHttp::new(vec![
                (
                    TOKEN_ENDPOINT,
                    json!({ "access_token": "at-new", "refresh_token": "rt-new" }),
                ),
                (
                    LOGIN_EX_PATH,
                    ok_envelope(json!({
                        "token": "music-new",
                        "snsUserID": "u1",
                        "expireTime": stamp_from_now(7 * 24 * 3600),
                    })),
                ),
                (
                    FAVORITE_ALL_PATH,
                    ok_envelope(json!({ "favoriteInfos": [] })),
                ),
            ]),
            "",
            Arc::new(SessionStore::new()),
        );
        src.store().set(
            Some(Session {
                token: "music-old".into(),
                sns_user_id: "u1".into(),
                expire_time: stamp_from_now(-60),
                refresh_token: "rt-old".into(),
                ..Default::default()
            }),
            9,
        );
        assert_eq!(src.auth_status().unwrap().state, AuthState::Expired);

        let status = src.auth_verify().unwrap();
        assert_eq!(status.state, AuthState::SignedIn, "续上了就不该再报过期");
        assert_eq!(src.store().token().as_deref(), Some("music-new"));
        assert_eq!(src.store().session().unwrap().refresh_token, "rt-new");
        assert_eq!(
            src.store().revision(),
            0,
            "宿主那份还旧着,等它带写令牌补一刀"
        );
        assert_eq!(src.auth_status().unwrap().state, AuthState::SignedIn);
    }

    #[test]
    fn an_expired_token_with_nothing_to_renew_on_stays_expired() {
        // 老快照没拿到 refresh_token:续不动就照实说过期,但凭据得留着让宿主认得出账号。
        let src = HuaweiSource::with_base_store(Unauthorized, "", Arc::new(SessionStore::new()));
        src.store().set(
            Some(Session {
                token: "music".into(),
                sns_user_id: "u1".into(),
                expire_time: stamp_from_now(-60),
                ..Default::default()
            }),
            5,
        );
        assert_eq!(src.auth_status().unwrap().state, AuthState::Expired);
        assert_eq!(src.auth_verify().unwrap().state, AuthState::Expired);
        assert!(src.store().token().is_some());
    }

    #[test]
    fn auth_persisted_flag_is_ephemeral_before_write() {
        let src = source_with(vec![]);
        src.store().set(
            Some(Session {
                token: "t".into(),
                sns_user_id: "u".into(),
                expire_time: String::new(),
                ..Default::default()
            }),
            0,
        );
        let status = src.auth_status().unwrap();
        assert_eq!(status.ephemeral, Some(true), "revision=0 即只在内存");
        assert_eq!(status.expires_at, None, "平台没给过期时间就不编");
    }

    #[test]
    fn auth_verify_maps_four_outcomes() {
        let posts = vec![(
            FAVORITE_ALL_PATH,
            ok_envelope(json!({ "favoriteInfos": [] })),
        )];
        let src = signed_source(posts.clone());
        assert_eq!(src.auth_verify().unwrap().state, AuthState::SignedIn);
        assert!(src.store().verified_at().is_some());

        // 401/403 由 Http 层归成 Login → 明确过期,凭据仍留着让宿主提示重新登录。
        let expired = signed_source_with(Unauthorized);
        let status = expired.auth_verify().unwrap();
        assert_eq!(status.state, AuthState::Expired);
        assert_eq!(
            status.account_key.as_deref(),
            Some("huawei:u1"),
            "过期也要留住账号标识"
        );

        // 接口根本没答话(断网、桩里没这条路径)什么也没说明:不改口,凭据也留住。
        let flaky = signed_source(vec![]);
        let status = flaky.auth_verify().unwrap();
        assert_eq!(
            status.state,
            AuthState::SignedIn,
            "没探着不等于凭据失效,别拿抖动去改口"
        );
        assert!(flaky.store().token().is_some());

        // 平台答了话却没让过(业务码不对):不能拿它断言凭据死了。真机里有效会话也会
        // 在开机头几问碰上 990000,所以这一路只当没探着,本机判断与凭据都不动。
        let refused = signed_source(vec![(
            FAVORITE_ALL_PATH,
            json!({ "result": { "resultCode": "100001" } }),
        )]);
        let status = refused.auth_verify().unwrap();
        assert_eq!(
            status.state,
            AuthState::SignedIn,
            "业务码挡回不等于凭据失效,不该把界面改成「未知」"
        );
        assert!(refused.store().token().is_some(), "被挡回也不该丢凭据");
        assert!(
            refused.store().verified_at().is_none(),
            "没让过就不能算验成"
        );

        // 无会话时不必联网。
        let fresh = source_with(posts);
        assert_eq!(fresh.auth_verify().unwrap().state, AuthState::SignedOut);
    }

    #[test]
    fn a_rejected_business_call_taints_the_local_snapshot() {
        // 不用等用户点「校验登录态」:任何一次业务请求撞上 401,本地快照当场就该改口。
        let src = signed_source_with(Unauthorized);
        assert_eq!(src.auth_status().unwrap().state, AuthState::SignedIn);

        let err = src.api.favorites("", 10).unwrap_err();
        assert!(
            matches!(err, SourceError::Login(_)),
            "应原样透出未授权: {err}"
        );
        assert_eq!(src.auth_status().unwrap().state, AuthState::Expired);
        assert!(
            src.store().token().is_some(),
            "标过期不该丢凭据,重登前它还可能被平台重新认下"
        );
    }

    #[test]
    fn logout_clears_memory_snapshot() {
        let src = signed_source(vec![]);
        src.auth_logout().unwrap();
        assert!(src.store().token().is_none());
        assert!(src.store().loaded(), "读过了就要留住 loaded 标记");
        assert_eq!(src.auth_status().unwrap().state, AuthState::SignedOut);
    }

    #[test]
    fn on_ready_restore_accepts_good_and_broken_payloads() {
        let src = source_with(vec![]);
        let session = Session {
            token: "t".into(),
            sns_user_id: "u".into(),
            expire_time: String::new(),
            ..Default::default()
        };
        src.apply_host_session(Some((session.export().unwrap(), 9)));
        assert_eq!(src.store().revision(), 9);
        assert_eq!(src.store().session().unwrap().sns_user_id, "u");

        // 畸形/缺失一律当没登录,并留下 loaded 标记避免反复重试。
        src.apply_host_session(Some(("@@broken@@".to_string(), 3)));
        assert!(src.store().token().is_none());
        assert_eq!(src.store().revision(), 0);
        src.apply_host_session(None);
        assert!(!src.store().session().is_some_and(|s| s.usable()));
        assert!(src.store().loaded());
    }

    #[test]
    fn login_exchange_chains_code_to_session() {
        let src = source_with(vec![
            (
                crate::session::TOKEN_ENDPOINT,
                json!({ "access_token": "at" }),
            ),
            (
                LOGIN_EX_PATH,
                ok_envelope(json!({ "token": "mt", "snsUserID": "u9", "expireTime": "later" })),
            ),
            (
                FAVORITE_ALL_PATH,
                ok_envelope(json!({ "favoriteInfos": [] })),
            ),
        ]);
        let attempt = Attempt::new();
        // state 是 base64url,授权 URL 里原样出现,直接从 URL 取回来拼回调。
        let state = attempt
            .authorize_url()
            .split("state=")
            .nth(1)
            .unwrap()
            .split('&')
            .next()
            .unwrap()
            .to_string();
        let session = src
            .exchange_session(
                &attempt,
                &format!("hms://redirect_uri?code=C&state={state}"),
            )
            .unwrap();
        assert_eq!(session.account_key(), "huawei:u9");
        assert_eq!(src.store().session().unwrap().token, "mt");
        assert!(src.store().verified_at().is_some(), "校验通过要记下时刻");

        // 回调不合法时不碰会话。
        let err = src
            .exchange_session(&attempt, "hms://redirect_uri?code=C&state=wrong")
            .unwrap_err();
        assert!(matches!(
            err,
            SourceError::Permission(_) | SourceError::Protocol(_)
        ));
    }

    #[test]
    fn login_exchange_clears_session_when_platform_rejects_it() {
        struct Rejected;
        impl Http for Rejected {
            fn post_json(
                &self,
                url: &str,
                _b: &Value,
                _t: Option<&str>,
            ) -> Result<Value, SourceError> {
                if url.ends_with(LOGIN_EX_PATH) {
                    return Ok(
                        json!({ "result": { "resultCode": "000000", "token": "mt", "snsUserID": "u" } }),
                    );
                }
                Err(SourceError::Login("未授权".into()))
            }
            fn get_json(&self, _u: &str, _t: Option<&str>) -> Result<Value, SourceError> {
                Err(SourceError::Login("未授权".into()))
            }
            fn post_form(&self, _u: &str, _f: &[(String, String)]) -> Result<Value, SourceError> {
                Ok(json!({ "access_token": "at" }))
            }
            fn get_text(&self, _u: &str) -> Result<String, SourceError> {
                Err(SourceError::NotFound("无".into()))
            }
        }
        let src = HuaweiSource::with_base_store(Rejected, "", Arc::new(SessionStore::new()));
        let attempt = Attempt::new();
        let state = attempt
            .authorize_url()
            .split("state=")
            .nth(1)
            .unwrap()
            .split('&')
            .next()
            .unwrap()
            .to_string();
        let err = src
            .exchange_session(
                &attempt,
                &format!("hms://redirect_uri?code=C&state={state}"),
            )
            .unwrap_err();
        assert!(matches!(err, SourceError::Login(_)));
        assert!(src.store().token().is_none(), "账号校验不过不能留着坏凭据");
    }

    #[test]
    fn persist_without_host_channel_is_reported_not_panic() {
        let src = signed_source(vec![]);
        let err = src.auth_persist_session("op-1", "wt").unwrap_err();
        assert!(matches!(err, SourceError::Unavailable(_)), "{err:?}");

        // 没跑过 on_ready / auth_login 时同样是无可用通道,而不是 panic。
        let fresh = source_with(vec![]);
        assert!(matches!(
            fresh.auth_persist_session("op-1", "wt"),
            Err(SourceError::Unavailable(_))
        ));
    }

    #[test]
    fn playlists_filter_locally_and_never_paginates() {
        let payload = ok_envelope(json!({ "favoriteInfos": [
            { "contentID": "a", "contentName": "自建", "contentType": 5 },
            { "contentID": "b", "contentName": "收录", "contentType": 4 },
            { "contentID": "c", "contentName": "榜单", "contentType": 7 }
        ]}));
        let src = signed_source(vec![(FAVORITE_ALL_PATH, payload)]);
        let all = src.playlists(PlaylistListParams::default()).unwrap();
        assert_eq!(all.items.len(), 3);
        assert!(
            !all.has_more && all.next_cursor.is_empty(),
            "一次给全量,不给游标"
        );
        let owned = src
            .playlists(PlaylistListParams {
                kind: Some(PlaylistKind::Owned),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(owned.items.len(), 1);
        assert_eq!(owned.items[0].name, "自建");
    }

    #[test]
    fn playlist_detail_routes_and_labels_access() {
        let owned = ok_envelope(json!({
            "playListInfoEx": { "playListName": "我的自建", "playListSongInfoList": [
                { "contentID": "1", "contentName": "自建曲" } ] }
        }));
        let src = signed_source(vec![(PLAYLIST_DETAIL_PATH, owned)]);
        let got = src
            .playlist_detail(detail(PlaylistKind::Owned, "p1"))
            .unwrap();
        assert_eq!(got.playlist.name, "我的自建");
        assert_eq!(got.playlist.kind, PlaylistKind::Owned);
        assert_eq!(got.tracks[0].title, "自建曲");
        assert_eq!(got.access, AccessLevel::Login);

        let collected = ok_envelope(json!({
            "musicListInfoEx": { "musicListName": "收录", "songSimpleInfos": [
                { "contentID": "2", "contentName": "收录曲" } ] }
        }));
        let src = source_with(vec![(MUSICLIST_DETAIL_PATH, collected)]);
        let got = src
            .playlist_detail(detail(PlaylistKind::Favorite, "l2"))
            .unwrap();
        assert_eq!(got.tracks[0].title, "收录曲");
        assert_eq!(got.access, AccessLevel::Anonymous);

        // 榜单详情也是公开内容,而且未登录就能读。
        let chart = ok_envelope(json!({
            "chartInfoEx": { "chartInfo": { "contentID": "M1", "contentName": "热歌榜",
                "totalCount": "30", "picture": { "bigImgURL": "https://p1.dbankcdn.cn/c.jpg" } },
              "songSimpleInfos": [ { "contentID": "3", "contentName": "榜首曲" } ] }
        }));
        let src = source_with(vec![(CHART_DETAIL_PATH, chart)]);
        let got = src
            .playlist_detail(detail(PlaylistKind::Chart, "M1"))
            .unwrap();
        assert_eq!(got.playlist.name, "热歌榜");
        assert_eq!(
            got.playlist.cover_url.as_deref(),
            Some("https://p1.dbankcdn.cn/c.jpg")
        );
        assert_eq!(got.playlist.track_count, Some(30));
        assert_eq!(got.tracks[0].title, "榜首曲");
        assert_eq!(got.access, AccessLevel::Anonymous);

        assert_eq!(
            endpoint_for(PlaylistKind::default()).unwrap(),
            "owned",
            "未标注档位时按自建处理"
        );
        assert_eq!(endpoint_for(PlaylistKind::Chart).unwrap(), "chart");
    }

    #[test]
    fn import_covers_favorites_and_playlist_collections() {
        let src = signed_source(vec![(
            FAVORITE_ALL_PATH,
            ok_envelope(json!({ "favoriteInfos": [
                { "contentID": "9", "contentName": "收藏曲" } ] })),
        )]);
        let page = src
            .import(ImportParams {
                collection: CollectionRef {
                    kind: CollectionKind::Favorites,
                    id: None,
                    playlist_kind: None,
                },
                run_id: "run-1".to_string(),
                cursor: String::new(),
                limit: 20,
            })
            .unwrap();
        assert_eq!(page.tracks[0].title, "收藏曲");
        assert!(!page.partial && !page.remote_deleted);

        let src = signed_source(vec![(
            PLAYLIST_DETAIL_PATH,
            ok_envelope(json!({ "playListInfoEx": { "playListSongInfoList": [
                { "contentID": "1", "contentName": "歌单曲" } ] } })),
        )]);
        let page = src
            .import(ImportParams {
                collection: CollectionRef {
                    kind: CollectionKind::Playlist,
                    id: Some("p1".to_string()),
                    playlist_kind: Some(PlaylistKind::Owned),
                },
                run_id: "run-1".to_string(),
                cursor: String::new(),
                limit: 20,
            })
            .unwrap();
        assert_eq!(page.tracks[0].title, "歌单曲");

        // 缺 id 的歌单集合是参数错误,不是「不支持」。
        let err = src
            .import(ImportParams {
                collection: CollectionRef {
                    kind: CollectionKind::Playlist,
                    id: None,
                    playlist_kind: None,
                },
                run_id: "run-1".to_string(),
                ..Default::default()
            })
            .unwrap_err();
        assert!(matches!(err, SourceError::Protocol(_)), "{err:?}");
    }

    #[test]
    fn history_is_a_single_snapshot() {
        let src = signed_source(vec![(
            HISTORY_PATH,
            ok_envelope(json!({ "contentSimpleInfos": [
                { "contentID": "8", "contentName": "历史曲" } ] })),
        )]);
        let first = src.platform_history(PageParams::default()).unwrap();
        assert_eq!(first.items[0].title, "历史曲");
        let second = src
            .platform_history(PageParams {
                cursor: "1".to_string(),
                ..Default::default()
            })
            .unwrap();
        assert!(
            second.items.is_empty() && !second.has_more,
            "快照没有第二页"
        );
    }

    #[test]
    fn search_flows_through_gateway() {
        let src = source_with(vec![(
            SEARCH_PATH,
            ok_envelope(json!({ "hasNextPage": false, "songSimpleInfos": [
                { "contentID": "5", "contentName": "曲", "artistName": "手" } ] })),
        )]);
        let page = src
            .search(SearchParams {
                query: "q".to_string(),
                cursor: String::new(),
                limit: 20,
            })
            .unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].title, "曲");
        assert_eq!(page.items[0].artists[0].name, "手");
    }

    #[test]
    fn resolve_defaults_empty_quality() {
        let src = source_with(vec![(
            FILE_PATH,
            ok_envelope(json!({ "fileURL": "https://a.tingmall.com/x.mp3" })),
        )]);
        let track = Track {
            id: "5".to_string(),
            ..Default::default()
        };
        let pb = src
            .resolve(ResolveParams {
                track,
                quality: String::new(),
            })
            .unwrap();
        assert_eq!(pb.url, "https://a.tingmall.com/x.mp3");
        assert_eq!(pb.quality, DEFAULT_QUALITY, "空 quality 回落标准档");
    }

    #[test]
    fn resolve_rejects_unknown_quality_and_classifies_by_duration() {
        let src = source_with(vec![(
            FILE_PATH,
            ok_envelope(
                json!({ "fileURL": "https://a.tingmall.com/x.mp3", "songInfo": { "duration": 60 } }),
            ),
        )]);
        let err = src
            .resolve(ResolveParams {
                track: Track {
                    id: "5".to_string(),
                    ..Default::default()
                },
                quality: "dolby".to_string(),
            })
            .unwrap_err();
        assert!(matches!(err, SourceError::Unsupported(_)));

        // 库里的参照时长与取到的 60s 差得太远 → 定为试听。
        let pb = src
            .resolve(ResolveParams {
                track: Track {
                    id: "5".to_string(),
                    duration_seconds: Some(300.0),
                    ..Default::default()
                },
                quality: "SQ".to_string(),
            })
            .unwrap();
        assert_eq!(pb.access, Access::Preview);
        assert_eq!(pb.evidence, Some(json!("duration-short")));
    }

    #[test]
    fn lyrics_requires_an_id() {
        let src = source_with(vec![]);
        let err = src.lyrics(LyricsParams::default()).unwrap_err();
        assert!(matches!(err, SourceError::Protocol(_)));
    }

    fn detail(kind: PlaylistKind, id: &str) -> DetailParams {
        DetailParams {
            r#ref: EntityRef {
                source: String::new(),
                kind: "playlist".to_string(),
                id: id.to_string(),
                playlist_kind: Some(kind),
            },
            section: None,
            cursor: String::new(),
            limit: 20,
        }
    }

    #[test]
    fn quality_aliases_converge() {
        assert_eq!(normalize_quality("  Lossless ").unwrap(), "lossless");
        assert_eq!(normalize_quality("hi-res").unwrap(), "lossless");
        assert_eq!(normalize_quality("HQ").unwrap(), "standard");
        assert!(matches!(
            normalize_quality("dolby"),
            Err(SourceError::Unsupported(_))
        ));
    }

    /// 榜单清单走公开端点:没登录也能拿到,而且不会被「需要先登录」拦下。
    #[test]
    fn chart_list_is_readable_without_login() {
        let src = source_with(vec![(
            CHART_ALL_PATH,
            ok_envelope(json!({ "chartSimpleInfos": [
                { "chartSimpleInfo": { "contentID": "M1", "contentName": "热歌榜" } },
                { "chartSimpleInfo": { "contentID": "M2", "contentName": "新歌榜" } }
            ] })),
        )]);
        let page = src
            .playlists(PlaylistListParams {
                kind: Some(PlaylistKind::Chart),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(page.items.len(), 2);
        assert!(page.items.iter().all(|p| p.kind == PlaylistKind::Chart));
        // 没给榜单一栏时仍然只读收藏,不能被前面的分岔带偏。
        let unsigned = source_with(vec![]);
        assert!(matches!(
            unsigned.playlists(PlaylistListParams::default()),
            Err(SourceError::Login(_))
        ));
    }

    /// 把实体引用包成 `DetailParams`。`kind` 只供日志,本端靠 id 选端点。
    fn entity(kind: &str, id: &str) -> DetailParams {
        DetailParams {
            r#ref: EntityRef {
                source: String::new(),
                kind: kind.to_string(),
                id: id.to_string(),
                playlist_kind: None,
            },
            section: None,
            cursor: String::new(),
            limit: 20,
        }
    }

    #[test]
    fn album_detail_carries_head_info_without_a_session() {
        let src = source_with(vec![(
            ALBUM_DETAIL_PATH,
            ok_envelope(json!({ "albumInfoEx": {
                "albumInfo": { "contentID": "M35", "contentName": "专辑名", "subTitle": "歌手甲",
                    "releaseDate": "20030730160000", "totalCount": "12", "description": "简介" },
                "songSimpleInfos": [ { "contentID": "s1", "contentName": "曲一", "duration": 200 } ]
            } })),
        )]);
        let got = src.album_detail(entity("album", "M35")).unwrap();
        assert_eq!(got.album.title, "专辑名");
        assert_eq!(got.album.id.as_deref(), Some("M35"));
        assert_eq!(
            got.subtitle.as_deref(),
            Some("歌手甲 · 2003"),
            "歌手名配年份"
        );
        assert_eq!(got.description.as_deref(), Some("简介"));
        assert_eq!(got.track_count, Some(12));
        assert_eq!(got.tracks.len(), 1);
        assert_eq!(got.access, AccessLevel::Anonymous);

        // id 空与超长都不该发出去:平台只会回一句看不懂的 400。
        assert!(matches!(
            src.album_detail(entity("album", "")),
            Err(SourceError::Protocol(_))
        ));
        let too_long = "x".repeat(201);
        assert!(matches!(
            src.album_detail(entity("album", &too_long)),
            Err(SourceError::Protocol(_))
        ));
    }

    #[test]
    fn artist_detail_needs_both_calls_and_paginates_on_songs() {
        let src = source_with(vec![
            (
                ARTIST_DETAIL_PATH,
                ok_envelope(json!({ "artistInfoEx": { "artistInfo": {
                    "contentID": "ar1", "contentName": "歌手乙", "subTitle": "流行", "songNum": 31
                }, "albumSimpleInfos": [ { "contentID": "al1", "albumName": "专辑一" } ] } })),
            ),
            (
                ARTIST_SONGS_PATH,
                ok_envelope(json!({ "songSimpleInfos": [
                    { "contentID": "s2", "contentName": "代表作", "duration": 100 }
                ], "hasNextPage": "true" })),
            ),
        ]);
        let got = src.artist_detail(entity("artist", "ar1")).unwrap();
        assert_eq!(got.artist.name, "歌手乙");
        assert_eq!(got.subtitle.as_deref(), Some("流行"));
        assert_eq!(got.track_count, Some(31), "艺人名下只有 songNum");
        assert_eq!(got.albums.len(), 1);
        assert_eq!(got.tracks.len(), 1);
        assert!(got.has_more_tracks);
        assert_eq!(got.next_tracks_cursor, "1");
        assert!(!got.has_more_albums, "专辑一次拿完,不谎报还有下页");
    }

    #[test]
    fn discover_appends_artist_column() {
        let page_payload = json!({ "columnInfoExs": [
            { "columnInfo": { "contentID": "c1", "contentName": "推荐歌单" },
              "contentSimpleInfos": [ { "contentType": 4, "contentID": "p1", "contentName": "歌单一" } ] }
        ] });
        let top = json!({ "contentSimpleInfos": [
            { "contentType": 3, "contentID": "ar1", "contentName": "歌手一" }
        ] });
        let src = source_with(vec![
            (PAGE_DETAIL_PATH, ok_envelope(page_payload.clone())),
            (ARTIST_TOP_PATH, ok_envelope(top)),
        ]);
        let got = src.discover(PageParams::default()).unwrap();
        assert_eq!(got.sections.len(), 2, "首页 + 补的一栏热门歌手");
        assert_eq!(got.sections[1].kind, DiscoverKind::Artists);

        // 歌手那一枪失败不能拖掉整页:首页已经读到了就照给。
        let src = source_with(vec![(PAGE_DETAIL_PATH, ok_envelope(page_payload))]);
        let got = src.discover(PageParams::default()).unwrap();
        assert_eq!(got.sections.len(), 1);
        // 首页一次给完:带了游标就是越界,回空而不是重抽一次。
        let again = src
            .discover(PageParams {
                cursor: "1".to_string(),
                limit: 0,
            })
            .unwrap();
        assert!(again.sections.is_empty());
    }
}
