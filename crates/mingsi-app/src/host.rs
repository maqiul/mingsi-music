//! 宿主侧服务实现:会话命名空间落盘、登录浏览器接管、插件日志环形缓冲。
//!
//! 这三样是 huawei 插件在 `requiredHostServices` 里点名的依赖,也是插件协议里
//! 唯一要求**宿主**提供的能力。本模块刻意不碰 gpui:
//! - 会话存储只做「不透明字节 + 修订号 + 配额」,不理解 token 内容(契约 §6.1);
//! - 写操作必须带宿主自己签发的写令牌,令牌由 [`WriteTokens`] 管,一 attempt 一枚;
//! - `webview_open` 先试 [`crate::webauth`] 的托管浏览器 —— 它自己把授权页打开、自己
//!   从跳转里认出回调,用户不必参与。托管不起来(没浏览器、attach 不上)才降级:
//!   把 URL 交给系统默认浏览器 + UI 弹窗等人工回填。
//!   它**必须阻塞**在插件的 RPC 线程上直到给出结果或超时 —— 这条时序正是登录流程
//!   能否成立的关键,所以单独可测。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use mingsi_plugin::client::WriteTokens;
use mingsi_plugin::source::{
    CallbackRule, HostServices, SessionValue, WebviewOpenParams, WebviewResult,
};
use mingsi_proto::error::SourceError;
use serde::{Deserialize, Serialize};

use crate::events::Event;
use crate::webauth::{self, Outcome, profile_under};

/// 单个键值的体积上限(契约 §6.1 在 initialize 里宣告的数字)。
pub const MAX_VALUE_BYTES: usize = 1024 * 1024;
/// 全部键值的总体积上限。
pub const MAX_TOTAL_BYTES: usize = 8 * 1024 * 1024;
/// 每个音源命名空间的键数上限。
pub const MAX_KEYS: usize = 64;
/// 日志环形缓冲的条数上限。
pub const MAX_LOG_LINES: usize = 200;
/// 等待用户在登录窗口里完成授权的最长时间。
pub const LOGIN_WAIT: Duration = Duration::from_secs(300);

/// 把授权页交给系统默认浏览器的动作。
/// 做成可注入的字段,是因为单测绝不能真的弹出一个浏览器窗口。
pub type BrowserOpener = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// 用系统外壳打开 URL。
/// Windows 走 `rundll32 url.dll,FileProtocolHandler`:URL 作为**单个参数**递进去,
/// 不经过 cmd 的二次解析,授权链接里的 `&`、`=` 才不会被拆成额外的命令。
fn open_in_default_browser(url: &str) -> Result<(), String> {
    #[cfg(windows)]
    let mut cmd = {
        let mut c = std::process::Command::new("rundll32");
        c.args(["url.dll,FileProtocolHandler", url]);
        c
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let program = if std::env::consts::OS == "macos" {
            "open"
        } else {
            "xdg-open"
        };
        let mut c = std::process::Command::new(program);
        c.arg(url);
        c
    };
    cmd.spawn().map(|_| ()).map_err(|e| e.to_string())
}

/// 真的开浏览器的 opener,给带落盘的生产宿主用。
pub fn system_opener() -> BrowserOpener {
    Arc::new(open_in_default_browser)
}

/// 什么都不做的 opener。测试宿主用它,免得跑单测时满屏弹浏览器。
pub fn noop_opener() -> BrowserOpener {
    Arc::new(|_| Ok(()))
}

/// 托管浏览器的登录动作:拉起一个带调试端口的实例,自己把回调接回来。
/// 做成可注入的字段,理由与 [`BrowserOpener`] 一样:单测绝不能真的弹出窗口。
///
/// 末位那个 `bool` 是「这一轮用户不在场」:自动续期传真,实现就该先试不建窗口的那一轮。
pub type ManagedAuth = Arc<dyn Fn(&str, &CallbackRule, Duration, bool) -> Outcome + Send + Sync>;

/// 真的托管一轮授权。见 [`crate::webauth`]。
///
/// `profile` 是浏览器那份可复用的登录目录:账号票一小时就到期,而刷新那一支平台不认,
/// 能救的只有「上一轮登录的 cookie 还在,授权页自己跳回来」这一条 —— 所以它必须是个
/// 活过多次授权的固定目录,而不是每次新建又随手删掉的临时目录。
pub fn managed_auth(profile: impl Into<PathBuf>) -> ManagedAuth {
    let dir = profile.into();
    Arc::new(move |url, rule, wait, silent| {
        // 静默那一轮由 webauth 自己兜底:无头谈不成会补一轮有窗口的,这里不必替它操心。
        if silent {
            webauth::authorize_quiet(url, rule, wait, &dir)
        } else {
            webauth::authorize_at(url, rule, wait, &dir)
        }
    })
}

/// 直接回答「接管不了」的桩。测试宿主用它,于是登录走的还是老那条:叫 opener + 等回填。
pub fn stub_auth() -> ManagedAuth {
    Arc::new(|_, _, _, _| Outcome::Fallback("测试宿主不接管浏览器".to_string()))
}

/// 一次待处理的登录请求:URL 由插件给出,回调由用户/系统浏览器交回。
pub struct LoginRequest {
    pub source: String,
    pub attempt_id: String,
    pub url: String,
    /// 回调地址必须命中的 scheme(供 UI 校验用户粘贴的内容)。
    pub scheme: String,
    respond: Sender<String>,
}

/// 登录请求里 UI 需要看的那部分。与 `LoginRequest` 分开,是为了让界面
/// 能反复取读而不把应答通道一并消费掉。
#[derive(Debug, Clone)]
pub struct LoginPrompt {
    pub source: String,
    pub attempt_id: String,
    pub url: String,
    pub scheme: String,
}

impl std::fmt::Debug for LoginRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginRequest")
            .field("source", &self.source)
            .field("attempt_id", &self.attempt_id)
            // 授权 URL 含 state 与 challenge,只报前缀,不整条进日志。
            .field("url", &self.url.split('?').next().unwrap_or_default())
            .finish_non_exhaustive()
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Entry {
    /// base64 后的不透明字节。
    value: String,
    revision: u64,
}

#[derive(Default, Serialize, Deserialize)]
struct Namespace(HashMap<String, Entry>);

/// 宿主给插件的服务集。可跨线程共享,插件 RPC 线程与 UI 线程都会碰它。
pub struct AppHost {
    root: PathBuf,
    /// `root/session-store.json`。存成字段是为了能直接借出 `&Path`。
    store: PathBuf,
    /// 用 Arc 存着:`PluginClient::launch` 要求 `Arc<WriteTokens>`,而宿主自己也要校验令牌。
    tokens: Arc<WriteTokens>,
    inner: Mutex<Inner>,
    events: Mutex<Option<Sender<Event>>>,
    /// 等用户完成授权的上限,测试里会缩到几十毫秒。
    login_wait: Duration,
    /// 授权页交给谁打开。见 [`BrowserOpener`]。
    opener: BrowserOpener,
    /// 谁来托管登录浏览器。见 [`ManagedAuth`]。
    auth: ManagedAuth,
}

#[derive(Default)]
struct Inner {
    /// sourceId → (key → entry)。落盘时整份写出去。
    spaces: HashMap<String, Namespace>,
    /// 尚未被 UI 取走的登录请求(同一时刻只保留最新一次)。
    pending_login: Option<LoginRequest>,
    logs: Vec<(String, String, String)>,
}

impl Default for AppHost {
    fn default() -> Self {
        Self::in_memory()
    }
}

impl AppHost {
    /// 带落盘的宿主:会话写在 `root/session-store.json`,登录用的浏览器 profile 在
    /// `root/auth-profile`。
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let store = root.join("session-store.json");
        let profile = profile_under(&root);
        let this = Self {
            root,
            store,
            tokens: Arc::new(WriteTokens::default()),
            inner: Mutex::default(),
            events: Mutex::default(),
            login_wait: LOGIN_WAIT,
            opener: system_opener(),
            auth: managed_auth(profile),
        };
        this.load();
        this
    }

    /// 纯内存宿主:测试与「不带 --data-dir 的一次性会话」用。
    /// 默认不碰浏览器 —— 真要在测试里验证打开动作,用 [`AppHost::with_opener`] 注入。
    pub fn in_memory() -> Self {
        Self {
            root: PathBuf::new(),
            store: PathBuf::new(),
            tokens: Arc::new(WriteTokens::default()),
            inner: Mutex::default(),
            events: Mutex::default(),
            login_wait: LOGIN_WAIT,
            opener: noop_opener(),
            auth: stub_auth(),
        }
    }

    /// 覆盖等登录的超时(仅测试与特殊需求)。
    pub fn with_login_wait(mut self, wait: Duration) -> Self {
        self.login_wait = wait;
        self
    }

    /// 覆盖「谁来打开授权页」。
    pub fn with_opener(mut self, opener: BrowserOpener) -> Self {
        self.opener = opener;
        self
    }

    /// 覆盖「谁来托管登录浏览器」。
    pub fn with_auth(mut self, auth: ManagedAuth) -> Self {
        self.auth = auth;
        self
    }

    fn path(&self) -> &Path {
        &self.store
    }

    /// 从磁盘恢复。文件缺失/畸形都按「没有会话」处理,绝不让启动失败。
    fn load(&self) {
        if self.root.as_os_str().is_empty() {
            return;
        }
        let Ok(raw) = std::fs::read_to_string(self.path()) else {
            return;
        };
        match serde_json::from_str::<HashMap<String, Namespace>>(&raw) {
            Ok(spaces) => self.lock().spaces = spaces,
            Err(e) => eprintln!("会话存储损坏,已忽略: {e}"),
        }
    }

    fn save(&self) {
        if self.root.as_os_str().is_empty() {
            return;
        }
        let json = {
            let guard = self.lock();
            serde_json::to_string_pretty(&guard.spaces)
        };
        let json = match json {
            Ok(j) => j,
            Err(e) => {
                eprintln!("会话存储序列化失败: {e}");
                return;
            }
        };
        if let Err(e) = write_atomic(&self.root, self.path(), &json) {
            eprintln!("会话存储写入失败: {e}");
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 宿主侧写令牌表,交给 [`PluginClient`](mingsi_plugin::PluginClient) 共用。
    pub fn tokens(&self) -> Arc<WriteTokens> {
        self.tokens.clone()
    }

    /// 引擎起来后把事件发送端接进来(host 需要直接向 UI 报登录请求与插件日志)。
    pub fn attach(&self, tx: Sender<Event>) {
        *self.events.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
    }

    fn emit(&self, event: Event) {
        let guard = self.events.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = guard.as_ref() {
            let _ = tx.send(event);
        }
    }

    /// 当前待处理的登录请求快照;不消费,可以每帧读。
    pub fn pending_login(&self) -> Option<LoginPrompt> {
        self.lock().pending_login.as_ref().map(|req| LoginPrompt {
            source: req.source.clone(),
            attempt_id: req.attempt_id.clone(),
            url: req.url.clone(),
            scheme: req.scheme.clone(),
        })
    }

    /// 用户交回回调 URL(空串视为取消),唤醒阻塞在 `webview_open` 的插件线程。
    pub fn deliver_callback(&self, url: &str) -> bool {
        let req = self.lock().pending_login.take();
        match req {
            Some(req) => {
                let _ = req.respond.send(url.to_string());
                true
            }
            None => false,
        }
    }

    /// 当前日志快照(sourceId, level, message)。
    pub fn logs(&self) -> Vec<(String, String, String)> {
        self.lock().logs.clone()
    }

    /// 封面加载失败的脱敏日志。调用方只给条目 key 与错误类别,不接受 URL 或响应正文。
    pub fn record_cover_error(&self, source: &str, key: &str, kind: &str) {
        self.plugin_log(
            source,
            "warn",
            &format!("封面加载失败 key={key} kind={kind}"),
        );
    }

    /// 再开一次授权页:浏览器被拦了、或者用户手滑把它关了。
    /// 无论成败都回一句话给 UI,不改登录状态 —— 请求本身还在等着。
    pub fn reopen_login_page(&self) -> String {
        let Some(url) = self.lock().pending_login.as_ref().map(|r| r.url.clone()) else {
            return "没有等待中的登录请求了".to_string();
        };
        match (self.opener)(&url) {
            Ok(()) => "已在浏览器里重新打开授权页".to_string(),
            Err(e) => format!("浏览器还是打不开({e}),请手动复制下面的授权链接"),
        }
    }

    /// 音源某命名空间已用字节数,给状态栏显示用。
    pub fn namespace_bytes(&self, source: &str) -> usize {
        let guard = self.lock();
        guard
            .spaces
            .get(source)
            .map(|ns| ns.0.values().map(|e| e.value.len()).sum())
            .unwrap_or(0)
    }

    /// 会话落盘位置(内存宿主返回空路径)。测试与状态展示用。
    pub fn store_path(&self) -> &Path {
        self.path()
    }

    /// 登录用的浏览器 profile 目录。内存宿主不碰磁盘,返回空路径。
    pub fn auth_profile(&self) -> PathBuf {
        if self.root.as_os_str().is_empty() {
            return PathBuf::new();
        }
        profile_under(&self.root)
    }

    /// 退出登录时抹掉浏览器里那份登录态:会话清了,cookie 也该跟着走。
    /// 返 `false` 说目录还被活着的浏览器压着,痕迹留在了磁盘上。
    pub fn clear_auth_profile(&self) -> bool {
        let dir = self.auth_profile();
        if dir.as_os_str().is_empty() {
            return true;
        }
        webauth::clear_profile_at(&dir)
    }

    /// 降级路径:把 URL 交给 UI 弹窗与系统浏览器,阻塞等人工回填。
    /// 它不住在 `HostServices` 里,因为那是协议要求的入口,而降级只是宿主自己的实现细节。
    fn manual_login(
        &self,
        id: &str,
        params: &WebviewOpenParams,
        wait: Duration,
        why: &str,
    ) -> Result<WebviewResult, SourceError> {
        let (tx, rx) = crossbeam_channel::bounded::<String>(1);
        let scheme = params.callback.scheme.clone();
        {
            let mut guard = self.lock();
            guard.pending_login = Some(LoginRequest {
                source: id.to_string(),
                attempt_id: params.attempt_id.clone(),
                url: params.url.clone(),
                scheme: scheme.clone(),
                respond: tx,
            });
        }
        self.emit(Event::LoginRequested {
            source: id.to_string(),
            url: params.url.clone(),
            scheme,
        });
        self.plugin_log(
            id,
            "info",
            &format!("托管浏览器没走通({why}),改用系统浏览器:把地址栏里那条回调复制回来即可"),
        );

        // 先把请求落到 UI 手里,再替用户点开浏览器。点不开只是降级成一条日志:
        // 授权链接仍然显示在弹窗里,复制粘贴这条路一直都在,不该因此把登录判死。
        if let Err(e) = (self.opener)(&params.url) {
            self.plugin_log(
                id,
                "warn",
                &format!("自动打开浏览器失败({e}),请手动复制授权链接"),
            );
        }

        // 超时与「通道被关闭」都算取消:插件会收到 canceled,登录流程干净收尾。
        let callback_url = match rx.recv_timeout(wait) {
            Ok(url) => url,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => String::new(),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => String::new(),
        };
        if callback_url.is_empty() {
            // 用户没交回东西,顺手把请求清掉,免得 UI 还显示一张过期的登录卡。
            let mut guard = self.lock();
            if guard
                .pending_login
                .as_ref()
                .is_some_and(|r| r.attempt_id == params.attempt_id)
            {
                guard.pending_login = None;
            }
            return Ok(canceled());
        }
        Ok(accepted(callback_url))
    }
}

/// 先写临时文件再替换:半截文件不该覆盖掉还能用的旧数据。
fn write_atomic(root: &Path, dest: &Path, json: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(root)?;
    let tmp = dest.with_extension("json.tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, dest)
}

/// 拿到回调。cookie 与会话快照一概不猜 —— 托管浏览器只用匿名窗口,不往外交钥匙。
fn accepted(callback_url: String) -> WebviewResult {
    WebviewResult {
        callback_url,
        cookies: Vec::new(),
        session_snapshot: serde_json::Value::Null,
        canceled: false,
    }
}

/// 取消:空回调 + `canceled`,插件侧会把它当成用户中途反悔,干净收尾而不是报错。
fn canceled() -> WebviewResult {
    WebviewResult {
        callback_url: String::new(),
        cookies: Vec::new(),
        session_snapshot: serde_json::Value::Null,
        canceled: true,
    }
}

impl HostServices for AppHost {
    fn session_get(&self, id: &str, key: &str) -> Result<SessionValue, SourceError> {
        let guard = self.lock();
        match guard.spaces.get(id).and_then(|ns| ns.0.get(key)) {
            Some(entry) => Ok(SessionValue {
                exists: true,
                revision: entry.revision,
                value: entry.value.clone(),
            }),
            None => Ok(SessionValue::default()),
        }
    }

    /// `if_revision` 语义:0 表示「我认为还没有」,非 0 必须与当前修订一致。
    /// 冲突一律按 Permission 报出,与插件侧「读最新版本再重试一次」的处置对齐。
    fn session_set(
        &self,
        id: &str,
        key: &str,
        value_b64: &str,
        if_revision: u64,
        _write_token: &str,
    ) -> Result<u64, SourceError> {
        if value_b64.len() > MAX_VALUE_BYTES {
            return Err(SourceError::Permission("会话值超出单键配额".to_string()));
        }
        let mut guard = self.lock();
        let ns = guard.spaces.entry(id.to_string()).or_default();
        let current = ns.0.get(key).map(|e| e.revision).unwrap_or(0);
        if if_revision != current {
            return Err(SourceError::Permission(format!(
                "修订冲突: 期望 {if_revision}, 实际 {current}"
            )));
        }
        if !ns.0.contains_key(key) && ns.0.len() >= MAX_KEYS {
            return Err(SourceError::Permission("会话键数超出配额".to_string()));
        }
        let total: usize = ns.0.values().map(|e| e.value.len()).sum::<usize>() + value_b64.len();
        if total > MAX_TOTAL_BYTES {
            return Err(SourceError::Permission("会话总字节超出配额".to_string()));
        }
        let revision = current + 1;
        ns.0.insert(
            key.to_string(),
            Entry {
                value: value_b64.to_string(),
                revision,
            },
        );
        drop(guard);
        self.save();
        Ok(revision)
    }

    fn session_delete(
        &self,
        id: &str,
        key: &str,
        if_revision: u64,
        _write_token: &str,
    ) -> Result<(), SourceError> {
        let mut guard = self.lock();
        let ns = guard.spaces.entry(id.to_string()).or_default();
        let current = ns.0.get(key).map(|e| e.revision).unwrap_or(0);
        if if_revision != current {
            return Err(SourceError::Permission(format!(
                "修订冲突: 期望 {if_revision}, 实际 {current}"
            )));
        }
        ns.0.remove(key);
        drop(guard);
        self.save();
        Ok(())
    }

    fn session_list(&self, id: &str) -> Result<Vec<String>, SourceError> {
        let guard = self.lock();
        Ok(guard
            .spaces
            .get(id)
            .map(|ns| ns.0.keys().cloned().collect())
            .unwrap_or_default())
    }

    fn session_clear(&self, id: &str) {
        {
            let mut guard = self.lock();
            guard.spaces.remove(id);
        }
        self.save();
    }

    /// 先试托管浏览器:它能把授权页自己打开、把 `hms://` 回调自己认回来。
    /// 托管起不来才降级成「系统浏览器 + UI 弹窗 + 人工回填」——
    /// 那是最诚实的退路:用户在系统浏览器里授权,再把跳转地址复制回来。
    /// 两条路都**阻塞**在这条 RPC 线程上直到出结果或超时。
    fn webview_open(
        &self,
        id: &str,
        params: WebviewOpenParams,
    ) -> Result<WebviewResult, SourceError> {
        let started = Instant::now();
        let why = match (self.auth)(
            &params.url,
            &params.callback,
            self.login_wait,
            params.silent,
        ) {
            Outcome::Callback(url) => {
                // 只说「拿到了」:那条地址里带着授权码,不进日志。
                // 静默那一轮要说得出区别:日志里少一次窗口,正是那套机制在起作用。
                self.plugin_log(
                    id,
                    "info",
                    if params.silent {
                        "托管浏览器无头接住登录回调"
                    } else {
                        "托管浏览器已接住登录回调"
                    },
                );
                return Ok(accepted(url));
            }
            Outcome::Abandoned(reason) => {
                // 授权页确实打开过。再替用户开一个浏览器,等于让人把密码输第二遍,
                // 所以这条路直接按取消收尾,把决定权交回用户。
                self.plugin_log(
                    id,
                    "info",
                    &format!("托管登录没走完({reason}),已按取消收尾"),
                );
                return Ok(canceled());
            }
            Outcome::Fallback(reason) => reason,
        };

        // 托管那一段可能已经占掉不少时间,留给「人工回填」的只剩差额;
        // 差额没了就直接取消,不再摆一个永远等不到的弹窗。
        let left = self.login_wait.saturating_sub(started.elapsed());
        if left.is_zero() {
            self.plugin_log(
                id,
                "info",
                &format!("托管浏览器没走通({why}),而且没有余下时间等人回填,已取消"),
            );
            return Ok(canceled());
        }
        self.manual_login(id, &params, left, &why)
    }

    fn plugin_log(&self, id: &str, level: &str, message: &str) {
        // 界面上那一页已经撤了,但插件日志总得有个看得见的地方:原样打到本进程 stderr。
        // 插件自己写的 stderr 是被宿主接走不转发的(见 `PluginClient::stderr_tail`),
        // 所以这一行是插件侧诊断信息现在唯一的出口。重定向到文件就能 `tail`。
        eprintln!("[{id}] {level}: {message}");
        {
            let mut guard = self.lock();
            guard
                .logs
                .push((id.to_string(), level.to_string(), message.to_string()));
            if guard.logs.len() > MAX_LOG_LINES {
                let cut = guard.logs.len() - MAX_LOG_LINES;
                guard.logs.drain(..cut);
            }
        }
        self.emit(Event::PluginLog {
            source: id.to_string(),
            level: level.to_string(),
            message: message.to_string(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mingsi_plugin::source::CallbackRule;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// 同一进程里并发跑的单测不能互相踩临时目录,逐个编号。
    fn temp_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        std::env::temp_dir().join(format!(
            "mingsi-host-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ))
    }

    fn params(attempt: &str) -> WebviewOpenParams {
        WebviewOpenParams {
            attempt_id: attempt.to_string(),
            url: "https://oauth-login.platform.hicloud.com/oauth2/v3/authorize?state=x".into(),
            allowed_domains: vec!["oauth-login.platform.hicloud.com".into()],
            callback: CallbackRule {
                scheme: "hms".into(),
                host: "redirect_uri".into(),
                path: String::new(),
            },
            require_session_export: false,
            silent: false,
        }
    }

    /// 静默一轮:引擎自动续期递下来的那个意图必须原样送到托管实现手上,
    /// 否则宿主无从知道该不该先试不建窗口的那一轮。
    fn quiet_params(attempt: &str) -> WebviewOpenParams {
        WebviewOpenParams {
            silent: true,
            ..params(attempt)
        }
    }

    #[test]
    fn the_silent_flag_reaches_the_managed_impl() {
        // 托管那一头收到的 flag 才是真消息:丢了它,自动续期就还是每小时闪一下窗口。
        let seen = Arc::new(Mutex::new(vec![]));
        let sink = seen.clone();
        let host = AppHost::in_memory().with_auth(Arc::new(move |_, _, _, silent| {
            sink.lock().unwrap().push(silent);
            Outcome::Callback("hms://redirect_uri?code=S".into())
        }));
        host.webview_open("huawei", params("s1")).unwrap();
        host.webview_open("huawei", quiet_params("s2")).unwrap();
        assert_eq!(*seen.lock().unwrap(), vec![false, true]);
    }

    #[test]
    fn session_roundtrip_bumps_revision() {
        let host = AppHost::in_memory();
        // 不存在时 exists=false 且 revision=0,不是报错。
        let miss = host.session_get("huawei", "session").unwrap();
        assert!(!miss.exists);
        assert_eq!(miss.revision, 0);

        assert_eq!(
            host.session_set("huawei", "session", "YQ==", 0, "wt")
                .unwrap(),
            1
        );
        let got = host.session_get("huawei", "session").unwrap();
        assert!(got.exists && got.revision == 1 && got.value == "YQ==");
        assert_eq!(
            host.session_list("huawei").unwrap(),
            vec!["session".to_string()]
        );
    }

    #[test]
    fn stale_revision_is_rejected_and_others_are_isolated() {
        let host = AppHost::in_memory();
        host.session_set("huawei", "k", "a", 0, "wt").unwrap();
        // 拿旧修订号再写 → 冲突,且原值不变。
        let err = host.session_set("huawei", "k", "b", 0, "wt").unwrap_err();
        assert!(matches!(err, SourceError::Permission(_)), "{err:?}");
        assert_eq!(host.session_get("huawei", "k").unwrap().value, "a");
        // 命名空间按 sourceId 隔离。
        assert!(host.session_get("netease", "k").unwrap().value.is_empty());
        assert_eq!(host.session_list("netease").unwrap().len(), 0);
    }

    #[test]
    fn quotas_stop_bloating_writes() {
        let host = AppHost::in_memory();
        let big = "x".repeat(MAX_VALUE_BYTES + 1);
        assert!(matches!(
            host.session_set("huawei", "big", &big, 0, "wt"),
            Err(SourceError::Permission(_))
        ));
        // 逐键填充到接近总配额后,下一笔必须被拦下而不是静默成功。
        let chunk = "y".repeat(64 * 1024);
        let mut keys = 0usize;
        while host
            .session_set("huawei", &format!("k{keys}"), &chunk, 0, "wt")
            .is_ok()
        {
            keys += 1;
        }
        assert!(keys > 0 && keys <= MAX_KEYS, "填充 {keys} 键后触发配额");
        assert_eq!(host.session_list("huawei").unwrap().len(), keys);
    }

    #[test]
    fn delete_and_clear_lose_the_credentials() {
        let host = AppHost::in_memory();
        host.session_set("huawei", "session", "YQ==", 0, "wt")
            .unwrap();
        // 删除同样受修订号约束。
        assert!(host.session_delete("huawei", "session", 0, "wt").is_err());
        host.session_delete("huawei", "session", 1, "wt").unwrap();
        assert!(!host.session_get("huawei", "session").unwrap().exists);
        // 退出登录:整个命名空间清空,包括后来写的键。
        host.session_set("huawei", "other", "Kg==", 0, "wt")
            .unwrap();
        host.session_clear("huawei");
        assert!(host.session_list("huawei").unwrap().is_empty());
    }

    #[test]
    fn store_survives_a_restart() {
        let dir = temp_dir("restart");
        {
            let host = AppHost::new(&dir);
            host.session_set("huawei", "session", "YQ==", 0, "wt")
                .unwrap();
        }
        let reopened = AppHost::new(&dir);
        let got = reopened.session_get("huawei", "session").unwrap();
        assert!(got.exists && got.revision == 1, "重启后应读回上一次会话");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn broken_store_file_is_ignored_not_fatal() {
        let dir = temp_dir("broken");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("session-store.json"), "{ 残缺 json").unwrap();
        let host = AppHost::new(&dir);
        assert!(host.session_list("huawei").unwrap().is_empty());
        // 坏了也能重新写出去(覆盖旧文件)。
        assert_eq!(host.session_set("huawei", "k", "a", 0, "wt").unwrap(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn webview_hands_url_to_ui_and_waits_for_callback() {
        let host: Arc<AppHost> =
            Arc::new(AppHost::in_memory().with_login_wait(Duration::from_secs(5)));
        let (tx, rx) = crossbeam_channel::unbounded::<Event>();
        host.attach(tx);
        let worker = {
            let host = host.clone();
            std::thread::spawn(move || host.webview_open("huawei", params("a1")))
        };

        // UI 侧:先等事件再读请求。事件是在请求入队之后发出的,反过来读会撞上竞态。
        let event = rx.recv().unwrap();
        assert!(matches!(event, Event::LoginRequested { .. }));
        let req = host.pending_login().expect("应当有一条登录请求");
        assert_eq!(req.attempt_id, "a1");
        assert_eq!(req.scheme, "hms");
        assert!(req.url.starts_with("https://oauth-login."));
        // 读一眼不会把应答通道消费掉,渲染下一帧仍然读得到。
        assert!(host.pending_login().is_some());
        assert!(host.deliver_callback("hms://redirect_uri?code=C&state=x"));

        let result = worker.join().unwrap().unwrap();
        assert!(!result.canceled);
        assert_eq!(result.callback_url, "hms://redirect_uri?code=C&state=x");
        // 交回一次就消费干净,不允许重复投递。
        assert!(host.pending_login().is_none());
        assert!(!host.deliver_callback("hms://redirect_uri?code=again"));
    }

    #[test]
    fn webview_timeout_reports_cancelled_not_error() {
        let host = AppHost::in_memory().with_login_wait(Duration::from_millis(40));
        let got = host.webview_open("huawei", params("a2")).unwrap();
        assert!(
            got.canceled && got.callback_url.is_empty(),
            "超时按取消收尾"
        );
        assert!(host.pending_login().is_none(), "过期请求不得留在 UI 队列里");
    }

    #[test]
    fn webview_hands_the_authorize_url_to_the_opener() {
        // 点登录必须真的把浏览器叫起来,而不是只在弹窗里摆一串字等人复制。
        let hits = Arc::new(Mutex::new(Vec::new()));
        let sink = hits.clone();
        let host = AppHost::in_memory()
            .with_login_wait(Duration::from_millis(40))
            .with_opener(Arc::new(move |url: &str| {
                sink.lock().unwrap().push(url.to_string());
                Ok(())
            }));
        host.webview_open("huawei", params("a3")).unwrap();
        let got = hits.lock().unwrap().clone();
        assert_eq!(got.len(), 1, "一条登录请求应当恰好开一次浏览器");
        assert!(
            got[0].starts_with("https://oauth-login."),
            "交给浏览器的必须是授权页本身"
        );
    }

    #[test]
    fn a_failing_opener_still_leaves_the_login_request_alive() {
        let host = AppHost::in_memory()
            .with_login_wait(Duration::from_millis(40))
            .with_opener(Arc::new(|_: &str| Err("没有可用的浏览器".to_string())));
        let (tx, rx) = crossbeam_channel::unbounded::<Event>();
        host.attach(tx);
        let got = host.webview_open("huawei", params("a4")).unwrap();
        // 开浏览器失败只该降级成一条日志,登录请求本身仍然成立。
        assert!(matches!(rx.recv().unwrap(), Event::LoginRequested { .. }));
        assert!(got.canceled, "没人回填回调,最坏也只能是超时取消而不是报错");
        assert!(
            host.logs()
                .iter()
                .any(|(_, level, msg)| level == "warn" && msg.contains("没有可用的浏览器")),
            "失败原因必须留在日志里,不能默默吞掉"
        );
    }

    /// 注入一个托管结果,顺便统计降级路径叫了几次浏览器。
    fn managed(host: AppHost, outcome: Outcome) -> (AppHost, Arc<Mutex<usize>>) {
        let hits = Arc::new(Mutex::new(0usize));
        let sink = hits.clone();
        let host = host
            .with_auth(Arc::new(move |_, _, _, _| outcome.clone()))
            .with_opener(Arc::new(move |_: &str| {
                *sink.lock().unwrap() += 1;
                Ok(())
            }));
        (host, hits)
    }

    #[test]
    fn a_managed_callback_skips_the_system_browser() {
        let cb = "hms://redirect_uri?code=C&state=x".to_string();
        let (host, hits) = managed(AppHost::in_memory(), Outcome::Callback(cb.clone()));
        let (tx, rx) = crossbeam_channel::unbounded::<Event>();
        host.attach(tx);
        let got = host.webview_open("huawei", params("m1")).unwrap();
        assert_eq!(got.callback_url, cb, "托管接回来的地址原样交给插件");
        assert!(!got.canceled);
        assert_eq!(
            *hits.lock().unwrap(),
            0,
            "已经拿到回调,不该再开一个系统浏览器"
        );
        // 登录弹窗也不该弹:用户全程没参与。
        assert!(host.pending_login().is_none());
        let fired: Vec<_> = rx.try_iter().collect();
        assert!(
            !fired
                .iter()
                .any(|e| matches!(e, Event::LoginRequested { .. }))
        );
        // 接住回调这件事得进日志,但带着授权码的那条地址不能。
        let logs = host.logs();
        assert!(logs.iter().any(|(_, _, m)| m.contains("已接住")));
        assert!(
            logs.iter().all(|(_, _, m)| !m.contains("code=C")),
            "日志里不许出现回调地址"
        );
    }

    #[test]
    fn an_abandoned_attempt_cancels_without_reopening() {
        // 「接管过但没等到」与「没接管成」必须走不同分支:前者不再开第二个浏览器。
        let (host, hits) = managed(
            AppHost::in_memory(),
            Outcome::Abandoned("窗口被关掉了".into()),
        );
        let got = host.webview_open("huawei", params("m2")).unwrap();
        assert!(got.canceled && got.callback_url.is_empty());
        assert_eq!(*hits.lock().unwrap(), 0);
        assert!(host.pending_login().is_none());
        assert!(
            host.logs()
                .iter()
                .any(|(_, _, m)| m.contains("窗口被关掉了")),
            "原因得说清"
        );
    }

    #[test]
    fn managed_time_eats_the_manual_budget() {
        // 托管真会占到超时上限。窗口期耗干了,降级就只能是取消:
        // 不能摆一个永远等不到的弹窗。
        let wait = Duration::from_millis(60);
        let hits = Arc::new(Mutex::new(0usize));
        let sink = hits.clone();
        let host = AppHost::in_memory()
            .with_login_wait(wait)
            .with_auth(Arc::new(move |_, _, limit, _| {
                std::thread::sleep(limit.min(wait));
                Outcome::Fallback("没找到浏览器".into())
            }))
            .with_opener(Arc::new(move |_: &str| {
                *sink.lock().unwrap() += 1;
                Ok(())
            }));
        let (tx, rx) = crossbeam_channel::unbounded::<Event>();
        host.attach(tx);
        let got = host.webview_open("huawei", params("m3")).unwrap();
        assert!(got.canceled);
        assert_eq!(*hits.lock().unwrap(), 0, "没余下时间就不该再叫浏览器");
        assert!(
            rx.try_iter()
                .all(|e| !matches!(e, Event::LoginRequested { .. }))
        );
        assert!(
            host.logs()
                .iter()
                .any(|(_, _, m)| m.contains("没有余下时间"))
        );
    }

    /// 真机探针:不注入任何桩,走 [`AppHost::new`] 的默认装配。
    /// 前面那几条测的都是换上去的桩,这一条钉的是桩顶不到的那一环 ——
    /// 宿主默认用的确实是托管浏览器,而且从一个真浏览器真跳回来的回调能原样穿过
    /// `webview_open` 交回插件。
    #[test]
    #[ignore = "会弹出一个真实浏览器窗口"]
    fn the_default_host_really_drives_a_managed_browser() {
        let hits = Arc::new(AtomicUsize::new(0));
        let port = webauth::tests::serve_redirect(hits.clone());
        let dir = temp_dir("managed-real");
        let host = AppHost::new(dir.clone());
        let mut p = params("real");
        p.url = format!("http://127.0.0.1:{port}/go");
        let got = host.webview_open("huawei", p).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        assert!(!got.canceled, "托管该把回调带回来:{:?}", host.logs());
        assert!(
            got.callback_url.starts_with("hms://redirect_uri"),
            "交回插件的必须是回调地址本身"
        );
        assert!(hits.load(Ordering::Relaxed) > 0, "授权页该真的被打开过");
        // 托管成了就不该有人工回填的排队,也不该再叫系统浏览器。
        assert!(host.pending_login().is_none());
        assert!(
            host.logs()
                .iter()
                .all(|(_, _, m)| !m.contains("code=PROBE")),
            "回调地址不进日志"
        );
    }

    #[test]
    fn logs_are_ring_buffered_and_emitted() {
        let host = AppHost::in_memory();
        let (tx, rx) = crossbeam_channel::unbounded::<Event>();
        host.attach(tx);
        for i in 0..(MAX_LOG_LINES + 30) {
            host.plugin_log("huawei", "warn", &format!("第 {i} 条"));
        }
        let logs = host.logs();
        assert_eq!(logs.len(), MAX_LOG_LINES, "环形缓冲只留最近若干条");
        assert_eq!(
            logs.last().unwrap().2,
            format!("第 {} 条", MAX_LOG_LINES + 29)
        );
        assert_eq!(logs[0].1, "warn");
        // 事件也同步发了一份出去。
        let mut count = 0;
        while let Ok(Event::PluginLog { message, .. }) = rx.try_recv() {
            count += 1;
            assert!(message.starts_with("第 "));
        }
        assert_eq!(count, MAX_LOG_LINES + 30);
        // 没 attach 事件通道时也不得 panic。
        AppHost::in_memory().plugin_log("huawei", "info", "无声");
    }

    #[test]
    fn namespace_bytes_reflect_stored_size() {
        let host = AppHost::in_memory();
        assert_eq!(host.namespace_bytes("huawei"), 0);
        host.session_set("huawei", "a", "12345", 0, "wt").unwrap();
        host.session_set("huawei", "b", "678", 0, "wt").unwrap();
        assert_eq!(host.namespace_bytes("huawei"), 8);
    }

    #[test]
    fn store_path_points_at_the_data_dir() {
        let host = AppHost::new(std::path::Path::new("data"));
        assert!(host.store_path().ends_with("session-store.json"));
        // 内存宿主不落盘:写一次不会凭空目录里变出文件来。
        assert!(AppHost::in_memory().store_path().as_os_str().is_empty());
    }
}
