//! 托管浏览器登录:应用自己拉起一个带调试端口的浏览器,从协议事件里认出回调。
//!
//! 为什么要托管:`webview_open` 最原始的做法是把授权页丢给系统默认浏览器,再求人
//! 把地址栏里那条 `hms://redirect_uri?...` 复制回来。这条路能走通,但把最难的一步
//! 留给了用户 —— 多数人不知道协议跳转在桌面浏览器里长什么样。
//!
//! 本模块的做法是**托管**系统里的 Edge/Chrome,而不是内嵌一个 webview:
//! 1. 用一次性 `--user-data-dir` + `--remote-debugging-port=0` + 隐身开关起一个进程;
//! 2. 轮读该目录下的 `DevToolsActivePort` 拿到实际端口;
//! 3. 读 `/json/list`,挑出我们那个 `about:blank` 页的 CDP websocket 地址;
//! 4. 连上去,先装好 `Page.enable` 与 `Fetch.enable`(拦所有 Document 响应),**等应答到齐**
//!    才 `Page.navigate` —— 顺序反了就会漏掉第一跳,而第一跳往往就是回调;
//! 5. 读事件流,认出回调就把浏览器收尾关掉,拿着地址返回。
//!
//! 两条纪律:
//! - 临时 profile 目录一定要删干净,那是我们塞进用户磁盘的东西;
//! - 回调地址里带着授权码,只交给插件,不进日志、不落盘。
//!
//! 网络与进程交互的部分不适合离线测,所以拆成两截:上面那些判定全是纯函数
//! ([`browser_candidates`]、[`browser_args`]、[`parse_devtools_port`]、[`pick_target`]、
//! [`ws_endpoint_ok`]、[`matches_callback`]、[`callback_from_event`]、[`navigate_error_allows`]),
//! 在下面 `tests` 里逐条钉住;剩下一个 `authorize` 负责按顺序把它们串起来。

use std::io::Read;
use std::io::Write;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tungstenite::WebSocket;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Error, Message};

use mingsi_plugin::source::CallbackRule;

/// 覆盖浏览器路径的环境变量名。装在非标准位置的人不必改代码。
pub const BROWSER_ENV: &str = "MINGSI_AUTH_BROWSER";
/// 起始页。挑 `about:blank` 是因为它一定属于我们这个新窗口,不会和残留标签页认错。
pub const BLANK: &str = "about:blank";
/// 等 `DevToolsActivePort` 出现的上限:浏览器冷启动慢于 15s 基本就是起不来了。
const PORT_WAIT: Duration = Duration::from_secs(15);
/// 等调试接口里出现目标页的上限。attach 这一段失败还能干净降级,所以不能拖满整个登录窗口。
const TARGET_WAIT: Duration = Duration::from_secs(10);
/// 起浏览器与读调试接口时的轮询节拍。
const TICK: Duration = Duration::from_millis(50);
/// websocket 读的超时,也就是主循环的心跳:够短,用户叉掉窗口或跳转完成时能立刻反应;
/// 够长,不至于把 CPU 点着。
const READ_TICK: Duration = Duration::from_millis(250);
/// 单次 HTTP 响应的体积上限。`/json/list` 正常只有几 KB,超过 1 MiB 就是不对。
const HTTP_CAP: usize = 1 << 20;

// CDP 命令的 id:只有我们等应答的那几条需要互不相同,放行命令的应答不读,固定一枚即可。
const ID_PAGE_ENABLE: i64 = 1;
const ID_FETCH_ENABLE: i64 = 2;
const ID_NAVIGATE: i64 = 3;
const ID_CONTINUE: i64 = 4;
const ID_CLOSE: i64 = 999_999;

/// 一轮托管登录的结局。
///
/// 区分「没接管成」和「接管了但没等到」是必要的:前者该降级给系统浏览器 + 人工回填,
/// 后者再替用户开一个浏览器,等于逼人家把账号密码输第二遍。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// 拿到了回调地址,登录可以继续。
    Callback(String),
    /// 托管没开始就散了(没有浏览器、起不来、attach 不上),调用方该降级。
    Fallback(String),
    /// 托管确实打开了授权页,但没能等到回调(用户关了窗口、页面报错、时间到)。
    Abandoned(String),
}

impl Outcome {
    /// 一句话说明,给宿主写日志用。
    /// 拿到回调时**不回显地址**,只说一句结论。
    pub fn reason(&self) -> &str {
        match self {
            Outcome::Callback(_) => "已接住回调",
            Outcome::Fallback(s) | Outcome::Abandoned(s) => s,
        }
    }
}

/// 托管一轮授权。
///
/// **阻塞**调用线程直到出结果 —— 调用方是插件的 RPC 线程,阻塞正是协议要求的时序:
/// 插件要拿着这条结果才能继续换 token。
pub fn authorize(url: &str, rule: &CallbackRule, wait: Duration) -> Outcome {
    let Some(exe) = find_browser() else {
        return Outcome::Fallback("本机没找到 Edge 或 Chrome".to_string());
    };
    let mut browser = match Browser::new(&exe) {
        Ok(b) => b,
        Err(e) => return Outcome::Fallback(e),
    };
    let until = Instant::now() + wait;

    // 端口与目标页都拿不到,说明这套调试接口对我们不可用。此时窗口还停在 about:blank,
    // 授权页压根没打开过 —— 关掉它降级,用户不会察觉少了一步。
    let Some(port) = browser.wait_port(sooner(until, Instant::now() + PORT_WAIT)) else {
        return Outcome::Fallback("没拿到浏览器的调试端口".to_string());
    };
    let Some(target) = wait_target(port, sooner(until, Instant::now() + TARGET_WAIT)) else {
        return Outcome::Fallback("调试接口里没有我们的那个空白页".to_string());
    };
    // 参考实现同款校验:调试端口没有鉴权,能确认的只有「它一定在本机这个端口上」。
    if !ws_endpoint_ok(&target, port) {
        return Outcome::Fallback("调试接口报的地址不是本机端口,已放弃".to_string());
    }
    let mut ws = match connect(&target) {
        Ok(ws) => ws,
        Err(e) => return Outcome::Fallback(e),
    };
    if let Err(e) = enable(&mut ws, until) {
        return Outcome::Fallback(e);
    }

    // 命令一发,页面就开始动。往后的失败都不能再降级重开,只能按取消收尾。
    if let Err(e) = call(
        &mut ws,
        &json!({"id": ID_NAVIGATE, "method": "Page.navigate", "params": {"url": url}}),
    ) {
        return Outcome::Abandoned(e);
    }
    drive(&mut ws, &mut browser, rule, until)
}

// -- 纯函数:找浏览器 ----------------------------------------------------

/// 浏览器候选路径(纯函数,顺序照参考实现):
/// 环境变量覆盖 → 各安装根下的 Edge、Chrome → PATH。
///
/// Edge 排在 Chrome 前面:它是 Windows 自带的那一个,不该要求用户为了登录先装个浏览器。
/// `roots` 由调用方按 PROGRAMFILES / PROGRAMFILES(X86) / LOCALAPPDATA 的顺序递进来。
pub fn browser_candidates(
    override_exe: Option<&str>,
    roots: &[&Path],
    path: Option<&str>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(exe) = override_exe.map(str::trim).filter(|s| !s.is_empty()) {
        out.push(PathBuf::from(exe));
    }
    for root in roots {
        for rel in [
            Path::new("Microsoft")
                .join("Edge")
                .join("Application")
                .join("msedge.exe"),
            Path::new("Google")
                .join("Chrome")
                .join("Application")
                .join("chrome.exe"),
        ] {
            out.push(root.join(rel));
        }
    }
    out.extend(look_path(path, path_names()));
    out
}

/// PATH 里要试的名字。
pub fn path_names() -> &'static [&'static str] {
    if cfg!(windows) {
        &["msedge.exe", "chrome.exe"]
    } else {
        &[
            "microsoft-edge",
            "microsoft-edge-stable",
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
        ]
    }
}

/// 在 PATH 的每一项下面找同名文件(纯函数:PATH 由参数给,不读环境)。
pub fn look_path(dirs: Option<&str>, names: &[&str]) -> Vec<PathBuf> {
    let Some(path) = dirs else { return Vec::new() };
    let sep = if cfg!(windows) { ';' } else { ':' };
    names
        .iter()
        .flat_map(move |name| {
            path.split(sep)
                .filter(|d| !d.is_empty())
                .map(move |d| PathBuf::from(d).join(name))
        })
        .collect()
}

/// 真的去找一个能用的浏览器可执行文件。
fn find_browser() -> Option<PathBuf> {
    let over = std::env::var(BROWSER_ENV).ok();
    let roots: Vec<Option<PathBuf>> = ["PROGRAMFILES", "PROGRAMFILES(X86)", "LOCALAPPDATA"]
        .iter()
        .map(|k| std::env::var_os(k).map(PathBuf::from))
        .collect();
    let owned: Vec<&Path> = roots.iter().filter_map(Option::as_deref).collect();
    let path = std::env::var_os("PATH").map(|p| p.to_string_lossy().into_owned());
    // PATH 那一档先拆出来,等把 macOS 的应用包路径插进去再接回末尾。
    let mut candidates = browser_candidates(over.as_deref(), &owned, None);
    candidates.extend(macos_app_bundles());
    candidates.extend(look_path(path.as_deref(), path_names()));
    candidates.into_iter().find(|c| c.is_file())
}

/// macOS 上浏览器住在 `.app` 包里,既不在 PROGRAMFILES 那类根下,也很少出现在 PATH
/// 里。Windows 那套相对路径在这里一个都对不上,所以单独列一份。
fn macos_app_bundles() -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        [
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect()
    }
    #[cfg(not(target_os = "macos"))]
    Vec::new()
}

/// 隐身开关按浏览器挑:Edge 认 `--inprivate`,Chrome 认 `--incognito`。
/// 传错了对面不报错,只是老老实实把痕迹写进 profile —— 那就白忙一场。
pub fn private_flag(exe: &Path) -> &'static str {
    let stem = exe
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if stem.eq_ignore_ascii_case("msedge") {
        "--inprivate"
    } else {
        "--incognito"
    }
}

/// 起浏览器的参数。
///
/// 临时 profile 是「托管」的前提,两个原因都硬:复用已有实例时,浏览器只会往老窗口里
/// 塞一个标签页然后自己退出,我们既拿不到属于我们的调试端口,也没法把它单独关掉;
/// 而新版 Chrome/Edge 对默认 profile 直接不受理 `--remote-debugging-port`。
/// `--remote-debugging-port=0` 让浏览器自己挑一个空闲端口,免得撞车。
/// 我们连 websocket 时不带 `Origin` 头,所以 Chrome 111+ 那道「只允许已知来源」的检查
/// 不会拦我们,也就无需 `--remote-allow-origins` 这种拿安全换方便的东西。
pub fn browser_args(exe: &Path, profile: &Path) -> Vec<String> {
    vec![
        format!("--user-data-dir={}", profile.display()),
        "--remote-debugging-port=0".to_string(),
        "--remote-debugging-address=127.0.0.1".to_string(),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--disable-sync".to_string(),
        "--disable-background-networking".to_string(),
        "--disable-extensions".to_string(),
        private_flag(exe).to_string(),
        "--new-window".to_string(),
        BLANK.to_string(),
    ]
}

// -- 纯函数:认端口、认页、认回调 ----------------------------------------

/// `DevToolsActivePort` 的第一行是端口。第二行是某个页的 ws path,我们不用它 ——
/// 那个页未必是我们要驱动的那一个。
pub fn parse_devtools_port(raw: &str) -> Option<u16> {
    let head = raw.lines().next().map(str::trim).unwrap_or_default();
    match head.parse::<u16>() {
        Ok(p) if p > 0 => Some(p),
        _ => None,
    }
}

/// 从 `/json/list` 的 JSON 里挑出我们那个空白页的 websocket 调试地址。
pub fn pick_target(body: &str) -> Option<String> {
    let list = serde_json::from_str::<Value>(body).ok()?;
    let found = list.as_array()?.iter().find(|t| is_our_page(t))?;
    found
        .get("webSocketDebuggerUrl")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn is_our_page(target: &Value) -> bool {
    target.get("type").and_then(Value::as_str) == Some("page")
        && target.get("url").and_then(Value::as_str) == Some(BLANK)
}

/// 调试地址必须是指向本机该端口的明文 websocket。
/// 调试接口本身没有任何鉴权,这条检查是我们唯一能做的自证。
pub fn ws_endpoint_ok(endpoint: &str, port: u16) -> bool {
    let Some(rest) = endpoint.strip_prefix("ws://127.0.0.1:") else {
        return false;
    };
    let head = rest.split('/').next().unwrap_or_default();
    head.parse::<u16>().ok() == Some(port)
}

/// 把 URL 切成 (scheme, host, path),全按分隔符走,不做百分号解码。
/// 协议回调就那么一种形状,引一个 URL 解析库不值当。
fn split_url(raw: &str) -> Option<(&str, &str, &str)> {
    let (scheme, rest) = raw.split_once("://")?;
    if scheme.is_empty() || rest.is_empty() {
        return None;
    }
    let cut = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..cut];
    let tail = &rest[cut..];
    let path_end = tail.find(['?', '#']).unwrap_or(tail.len());
    Some((scheme, host_only(authority), &tail[..path_end]))
}

/// 从 authority 里剥掉 userinfo 与端口,只留主机名。
pub fn host_only(authority: &str) -> &str {
    let host = authority.rsplit('@').next().unwrap_or(authority);
    match host.rsplit_once(':') {
        Some((head, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => head,
        _ => host,
    }
}

/// 这条地址是不是插件声明的回调?只做粗筛 —— 一次性、state、过期那些严格校验在插件里。
/// scheme 与 host 按协议习惯忽略大小写,`CallbackRule.path` 是前缀匹配。
pub fn matches_callback(raw: &str, rule: &CallbackRule) -> bool {
    if rule.scheme.is_empty() {
        return false;
    }
    let Some((scheme, host, path)) = split_url(raw.trim()) else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case(&rule.scheme) || !host.eq_ignore_ascii_case(&rule.host) {
        return false;
    }
    rule.path.is_empty() || path == rule.path || path.starts_with(&rule.path)
}

/// 从一条 CDP 事件里认回调。三种形状,按拦截器实际报上来的优先级排:
/// 1. `Fetch.requestPaused` 的响应头 `location` —— 服务端 302 去协议地址的那一条;
/// 2. `Fetch.requestPaused` 的请求地址本身就是回调 —— 浏览器把协议跳转报成被拦下的请求;
/// 3. `Page.frameRequestedNavigation` —— 协议跳转不走网络层,浏览器只报「框架要去这儿」。
pub fn callback_from_event(method: &str, params: &Value, rule: &CallbackRule) -> Option<String> {
    let hit = |candidate: &str| {
        if matches_callback(candidate, rule) {
            Some(candidate.to_string())
        } else {
            None
        }
    };
    match method {
        "Fetch.requestPaused" => header_location(params)
            .and_then(hit)
            .or_else(|| {
                params
                    .get("request")
                    .and_then(|r| r.get("url"))
                    .and_then(Value::as_str)
                    .and_then(hit)
            })
            .or_else(|| {
                params
                    .get("requestUrl")
                    .and_then(Value::as_str)
                    .and_then(hit)
            }),
        "Page.frameRequestedNavigation" => params.get("url").and_then(Value::as_str).and_then(hit),
        _ => None,
    }
}

/// 被拦请求响应头里的 `location`(名字大小写由浏览器决定,只能忽略大小写比)。
pub fn header_location(params: &Value) -> Option<&str> {
    params
        .get("responseHeaders")
        .and_then(Value::as_array)?
        .iter()
        .find(|h| {
            h.get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.eq_ignore_ascii_case("location"))
        })
        .and_then(|h| h.get("value"))
        .and_then(Value::as_str)
}

/// `navigate` 的 `errorText` 只允许两种:空(正常)与 `net::ERR_ABORTED` ——
/// 后者正是我们自己把跳转拦下来的痕迹。别的都说明页面真没打开。
pub fn navigate_error_allows(text: &str) -> bool {
    let t = text.trim();
    t.is_empty() || t.eq_ignore_ascii_case("net::ERR_ABORTED")
}

/// 拦截规则:所有 Document 的响应。宽到 `urlPattern: "*"` 是有意的 ——
/// 我们事先不知道授权会经过几个域名,但跳转一定落在文档上。
pub fn fetch_enable() -> Value {
    json!({
        "id": ID_FETCH_ENABLE,
        "method": "Fetch.enable",
        "params": { "patterns": [{
            "urlPattern": "*",
            "resourceType": "Document",
            "requestStage": "Response",
        }] },
    })
}

// -- 脏活:进程、socket、事件循环 ---------------------------------------

/// 我们托管起来的那个浏览器进程与它的临时 profile。
struct Browser {
    dir: PathBuf,
    child: Child,
}

impl Browser {
    fn new(exe: &Path) -> Result<Self, String> {
        let dir = profile_dir();
        std::fs::create_dir_all(&dir).map_err(|e| format!("建不出临时配置目录:{e}"))?;
        let spawned = Command::new(exe)
            .args(browser_args(exe, &dir))
            // 三个标准流全部接到空设备上:浏览器是 GUI 进程,留着继承的句柄反而可能
            // 让我们这边的读操作永远等不到结束。
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        match spawned {
            Ok(child) => Ok(Self { dir, child }),
            Err(e) => {
                std::fs::remove_dir_all(&dir).ok();
                Err(format!("浏览器起不来:{e}"))
            }
        }
    }

    /// 进程还在不在。用户直接叉掉窗口是最常见的退出原因。
    fn alive(&mut self) -> bool {
        match self.child.try_wait() {
            Ok(Some(_)) => false,
            // 问不到状态时按「还在」处理:真正的收尾由 socket 与截止时间兜住。
            _ => true,
        }
    }

    /// 轮读 `DevToolsActivePort`。端口只有浏览器自己知道,所以只能等文件出现。
    fn wait_port(&mut self, until: Instant) -> Option<u16> {
        let file = self.dir.join("DevToolsActivePort");
        while Instant::now() < until {
            // 文件可能被读到半截(浏览器正在写),解析失败就下一跳再来。
            if let Ok(raw) = std::fs::read_to_string(&file)
                && let Some(port) = parse_devtools_port(&raw)
            {
                return Some(port);
            }
            if !self.alive() {
                return None;
            }
            std::thread::sleep(TICK);
        }
        None
    }
}

impl Drop for Browser {
    /// 收尾无条件执行:临时 profile 是我们塞进用户磁盘的东西,不管这轮成功没成功都得带走。
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
        // 刚杀掉的进程可能还压着几个文件句柄,给两次重试的机会,拿不到就算了。
        for _ in 0..3 {
            if std::fs::remove_dir_all(&self.dir).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(80));
        }
    }
}

/// 每次登录一个独立的临时 profile 目录。同进程内并发用序号隔开。
fn profile_dir() -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    std::env::temp_dir().join(format!(
        "mingsi-auth-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

fn sooner(a: Instant, b: Instant) -> Instant {
    a.min(b)
}

type Ws = WebSocket<MaybeTlsStream<TcpStream>>;

/// 一次读的结果:拿到一条 JSON 消息、这一跳没东西、连接没了。
enum Tick {
    Msg(Value),
    Idle,
    Gone,
}

fn connect(endpoint: &str) -> Result<Ws, String> {
    let (ws, _resp) = tungstenite::connect(endpoint).map_err(|e| format!("调试接口连不上:{e}"))?;
    if let MaybeTlsStream::Plain(sock) = ws.get_ref() {
        // 读超时是主循环唯一的节拍来源:每跳醒一次,看截止时间与进程状态。
        sock.set_read_timeout(Some(READ_TICK)).ok();
    }
    Ok(ws)
}

fn call(ws: &mut Ws, payload: &Value) -> Result<(), String> {
    ws.send(Message::Text(payload.to_string().into()))
        .map_err(|e| format!("调试命令发不出去:{e}"))
}

fn next_message(ws: &mut Ws) -> Tick {
    match ws.read() {
        Ok(Message::Text(txt)) => match serde_json::from_str::<Value>(txt.as_str()) {
            Ok(v) => Tick::Msg(v),
            // 不是 JSON 的消息与我们的流程无关,当作空跳过去。
            Err(_) => Tick::Idle,
        },
        // ping/pong 由 tungstenite 自己回,二进制消息我们不需要。
        Ok(_) => Tick::Idle,
        // 超时算空跳:tungstenite 把已经读到的半截帧留在内部缓冲里,下一跳接着读,不丢字节。
        Err(Error::Io(e))
            if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            Tick::Idle
        }
        Err(_) => Tick::Gone,
    }
}

/// 装好 `Page.enable` 与 `Fetch.enable`,并且**拿到应答才算完**。
/// 这两条必须在 `Page.navigate` 之前生效,不然回调那一跳根本不会被拦下来。
fn enable(ws: &mut Ws, until: Instant) -> Result<(), String> {
    call(ws, &json!({"id": ID_PAGE_ENABLE, "method": "Page.enable"}))?;
    wait_ack(ws, ID_PAGE_ENABLE, until)?;
    call(ws, &fetch_enable())?;
    wait_ack(ws, ID_FETCH_ENABLE, until)?;
    Ok(())
}

fn wait_ack(ws: &mut Ws, want: i64, until: Instant) -> Result<(), String> {
    while Instant::now() < until {
        match next_message(ws) {
            Tick::Gone => return Err("调试连接先断了".to_string()),
            Tick::Idle => {}
            Tick::Msg(v) => {
                if v.get("id").and_then(Value::as_i64) != Some(want) {
                    continue;
                }
                return match v.get("error") {
                    Some(e) => Err(format!(
                        "浏览器拒绝了调试命令:{}",
                        e.get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("未知原因")
                    )),
                    None => Ok(()),
                };
            }
        }
    }
    Err("浏览器没回应调试命令".to_string())
}

/// 事件循环:认回调、放行别的请求,直到拿到结果、浏览器没了、或者时间到。
fn drive(ws: &mut Ws, browser: &mut Browser, rule: &CallbackRule, until: Instant) -> Outcome {
    loop {
        if Instant::now() >= until {
            return Outcome::Abandoned("等够了时间也没见着回调".to_string());
        }
        if !browser.alive() {
            return Outcome::Abandoned("授权窗口被关掉了".to_string());
        }
        let v = match next_message(ws) {
            Tick::Msg(v) => v,
            Tick::Idle => continue,
            Tick::Gone => return Outcome::Abandoned("浏览器那边先断了连接".to_string()),
        };
        // navigate 的应答里带着真失败:报错就不是「我们自己拦停」能解释的了。
        if v.get("id").and_then(Value::as_i64) == Some(ID_NAVIGATE) {
            let text = v
                .get("result")
                .and_then(|r| r.get("errorText"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !navigate_error_allows(text) {
                return Outcome::Abandoned(format!("授权页没打开:{text}"));
            }
        }
        let Some(method) = v.get("method").and_then(Value::as_str) else {
            continue;
        };
        let params = v.get("params").cloned().unwrap_or(Value::Null);
        if let Some(callback) = callback_from_event(method, &params, rule) {
            politely_close(ws);
            return Outcome::Callback(callback);
        }
        // 认不出回调的拦停必须放行,不然页面就卡在那儿了。
        if method == "Fetch.requestPaused"
            && let Some(id) = params.get("requestId").and_then(Value::as_str)
        {
            let _ = call(
                ws,
                &json!({"id": ID_CONTINUE, "method": "Fetch.continueRequest", "params": {"requestId": id}}),
            );
        }
    }
}

/// 客客气气地让浏览器自己退(它会顺手把 profile 写完),再由 [`Browser`] 的 Drop 补刀。
fn politely_close(ws: &mut Ws) {
    let _ = call(ws, &json!({"id": ID_CLOSE, "method": "Browser.close"}));
}

/// 判定「头部 + 由 Content-Length 指明的正文」读齐了没;齐了返回 (正文起点, 长度)。
///
/// 为什么不等 EOF:实测 Chrome 对 `Connection: close` 完全不理,
/// 回完 200 就把连接握着不放,读到超时也等不到结束 —— 只能自己按长度收。
pub fn body_ready(raw: &[u8]) -> Option<(usize, usize)> {
    let sep = find_sub(raw, b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&raw[..sep]);
    let len = head.lines().skip(1).find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("content-length")
            .then(|| value.trim().parse::<usize>().ok())
            .flatten()
    })?;
    let start = sep + 4;
    (raw.len() >= start + len).then_some((start, len))
}

/// 子串首次出现的位置。只用来找固定长度的分隔符,不引依赖。
fn find_sub(hay: &[u8], needle: &[u8]) -> Option<usize> {
    (!needle.is_empty() && hay.len() >= needle.len())
        .then(|| hay.windows(needle.len()).position(|w| w == needle))?
}

/// 读调试接口的一次 JSON 响应。
///
/// 手写 HTTP 而不是引客户端库:目标永远是 `127.0.0.1` 上的一个调试端口,
/// 走 socket 直连顺带保证了不会被系统代理把地址带出去。
fn http_get(port: u16, path: &str) -> Result<String, String> {
    let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
    let mut sock =
        TcpStream::connect_timeout(&addr, Duration::from_secs(3)).map_err(|e| e.to_string())?;
    sock.set_read_timeout(Some(Duration::from_secs(3))).ok();
    sock.set_nodelay(true).ok();
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: */*\r\nConnection: close\r\n\r\n"
    );
    sock.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut buf = [0u8; 8 * 1024];
    let mut raw: Vec<u8> = Vec::new();
    let (start, len) = loop {
        if let Some(done) = body_ready(&raw) {
            break done;
        }
        match sock.read(&mut buf) {
            // 对方真关了又还没读齐:没给 Content-Length 的响应我们接不了。
            Ok(0) => return Err("调试接口没给出完整的响应".to_string()),
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.len() > HTTP_CAP {
                    return Err("调试接口返回过大".to_string());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.to_string()),
        }
    };
    let status = String::from_utf8_lossy(&raw[..start])
        .lines()
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .unwrap_or_default()
        .to_string();
    if status != "200" {
        return Err(format!("调试接口返回 {status}"));
    }
    Ok(String::from_utf8_lossy(&raw[start..start + len]).into_owned())
}

/// 轮询 `/json/list`,直到我们那个空白页出现在可调试列表里。
fn wait_target(port: u16, until: Instant) -> Option<String> {
    while Instant::now() < until {
        if let Ok(body) = http_get(port, "/json/list")
            && let Some(target) = pick_target(&body)
        {
            return Some(target);
        }
        std::thread::sleep(TICK);
    }
    None
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    use std::net::TcpListener;
    use std::sync::Arc;

    fn rule() -> CallbackRule {
        CallbackRule {
            scheme: "hms".into(),
            host: "redirect_uri".into(),
            path: String::new(),
        }
    }

    #[test]
    fn browser_lookup_prefers_env_then_installed_roots_then_path() {
        // PATH 的分隔符跟着平台走:实现里 Windows 认 ';',其余认 ':'。
        // 两个目录名也分开给,免得在 Unix 上把 "C:/tools;C:/other" 当成一个破目录。
        let sep = if cfg!(windows) { ';' } else { ':' };
        let last_dir = if cfg!(windows) {
            "C:/other"
        } else {
            "/opt/other"
        };
        let first_dir = if cfg!(windows) {
            "C:/tools"
        } else {
            "/opt/tools"
        };
        let path = format!("{first_dir}{sep}{last_dir}");
        let c = browser_candidates(
            Some("D:/portable/msedge.exe"),
            &[
                Path::new("C:/Program Files"),
                Path::new("C:/Users/u/AppData/Local"),
            ],
            Some(&path),
        );
        assert_eq!(
            c[0],
            PathBuf::from("D:/portable/msedge.exe"),
            "环境变量覆盖必须排第一"
        );
        assert_eq!(
            c[1],
            PathBuf::from("C:/Program Files/Microsoft/Edge/Application/msedge.exe")
        );
        assert_eq!(
            c[2],
            PathBuf::from("C:/Program Files/Google/Chrome/Application/chrome.exe")
        );
        assert!(
            c.iter().any(|p| p.starts_with("C:/Users/u/AppData/Local")
                && p.to_string_lossy().ends_with("chrome.exe")),
            "三个安装根都要扫到"
        );
        assert_eq!(
            c.last().and_then(|p| p.parent()),
            Some(Path::new(last_dir)),
            "PATH 排在最后"
        );
    }

    #[test]
    fn blank_env_override_is_ignored() {
        let c = browser_candidates(Some("   "), &[], None);
        assert!(c.is_empty(), "一串空白不该被当成浏览器路径");
    }

    #[test]
    fn path_lookup_skips_empty_entries_and_keeps_name_order() {
        // 名字不带后缀:加不加 .exe 由 path_names() 决定,这个函数只负责拆项与拼接。
        let sep = if cfg!(windows) { ';' } else { ':' };
        let input = format!("A{sep}{sep}B");
        let c = look_path(Some(&input), &["msedge", "chrome"]);
        assert_eq!(c.len(), 4, "两个空项之间不该产出候选");
        assert_eq!(c[0], PathBuf::from("A").join("msedge"));
        assert_eq!(c[1], PathBuf::from("B").join("msedge"));
        assert!(look_path(None, &["chrome"]).is_empty());
    }

    #[test]
    fn edge_gets_inprivate_and_everything_else_incognito() {
        assert_eq!(private_flag(Path::new("C:/x/msedge.EXE")), "--inprivate");
        assert_eq!(private_flag(Path::new("C:/x/chrome.exe")), "--incognito");
        assert_eq!(private_flag(Path::new("/usr/bin/firefox")), "--incognito");
    }

    #[test]
    fn browser_args_isolated_profile_and_private_and_blank_start() {
        let args = browser_args(Path::new("/x/msedge.exe"), Path::new("/tmp/prof"));
        let joined = args.join(" ");
        assert!(
            joined.contains("--user-data-dir=/tmp/prof"),
            "临时 profile 是托管的前提"
        );
        assert!(
            args.contains(&"--remote-debugging-port=0".to_string()),
            "让浏览器自己挑端口"
        );
        assert!(args.contains(&"--remote-debugging-address=127.0.0.1".to_string()));
        assert!(args.contains(&"--inprivate".to_string()));
        assert_eq!(
            args.last().map(String::as_str),
            Some(BLANK),
            "起始页必须是我们的空白页"
        );
    }

    #[test]
    fn devtools_port_is_the_first_line() {
        assert_eq!(
            parse_devtools_port("9333\n/devtools/browser/abc\n"),
            Some(9333)
        );
        assert_eq!(parse_devtools_port("  9333 "), Some(9333));
        assert_eq!(parse_devtools_port(""), None);
        assert_eq!(parse_devtools_port("notaport\n"), None);
        assert_eq!(parse_devtools_port("0\n"), None, "端口 0 没法连");
        assert_eq!(parse_devtools_port("70000\n"), None, "超出 u16 的不算端口");
    }

    #[test]
    fn target_is_the_blank_page_socket() {
        let json = r#"[
            {"type":"iframe","url":"about:blank","webSocketDebuggerUrl":"ws://127.0.0.1:1/iframe"},
            {"type":"page","url":"https://example.com","webSocketDebuggerUrl":"ws://127.0.0.1:1/other"},
            {"type":"page","url":"about:blank","webSocketDebuggerUrl":"ws://127.0.0.1:1/ours"}
        ]"#;
        assert_eq!(pick_target(json).as_deref(), Some("ws://127.0.0.1:1/ours"));
        // 只有别的页 / 畸形 JSON / 缺字段,都不该给出目标。
        assert_eq!(pick_target(r#"[{"type":"page","url":"https://a"}]"#), None);
        assert_eq!(pick_target("{ 残缺"), None);
        assert_eq!(pick_target("[]"), None);
    }

    #[test]
    fn only_a_plain_local_endpoint_on_our_port_is_trusted() {
        assert!(ws_endpoint_ok("ws://127.0.0.1:9333/devtools/page/A", 9333));
        assert!(
            !ws_endpoint_ok("ws://127.0.0.1:9334/devtools/page/A", 9333),
            "报上来的端口不是我们的就不连"
        );
        assert!(
            !ws_endpoint_ok("ws://127.0.0.1:9333/devtools/page/A", 9334),
            "反过来对不上也拒"
        );
        assert!(
            !ws_endpoint_ok("ws://localhost:9333/devtools/page/A", 9333),
            "主机名可被解析到别处"
        );
        assert!(
            !ws_endpoint_ok("wss://127.0.0.1:9333/devtools/page/A", 9333),
            "调试接口是明文"
        );
        assert!(!ws_endpoint_ok(
            "ws://evil.example:9333/devtools/page/A",
            9333
        ));
        assert!(
            ws_endpoint_ok("ws://127.0.0.1:9333", 9333),
            "没有 path 也接受,浏览器给什么我们连什么"
        );
    }

    #[test]
    fn url_split_and_host_stripping() {
        assert_eq!(host_only("redirect_uri"), "redirect_uri");
        assert_eq!(host_only("user:pw@127.0.0.1:8123"), "127.0.0.1");
        assert_eq!(host_only("example.com"), "example.com");
        assert_eq!(host_only("v1:beta"), "v1:beta", "端口位不是数字就原样留着");
        let (scheme, host, path) = split_url("hms://redirect_uri?code=A&state=B").unwrap();
        assert_eq!((scheme, host, path), ("hms", "redirect_uri", ""));
        let (_, host, path) = split_url("https://user@a.example:8443/callback/x?q=1#f").unwrap();
        assert_eq!((host, path), ("a.example", "/callback/x"));
        assert!(split_url("没有协议").is_none());
        assert!(split_url("://只有分隔符").is_none());
    }

    #[test]
    fn callback_rule_matching() {
        let r = rule();
        assert!(matches_callback("hms://redirect_uri?code=A&state=B", &r));
        assert!(
            matches_callback("HMS://REDIRECT_URI#frag", &r),
            "scheme 与 host 忽略大小写"
        );
        assert!(
            matches_callback("  hms://redirect_uri  ", &r),
            "地址首尾空白无害"
        );
        assert!(
            !matches_callback("https://redirect_uri?code=A", &r),
            "scheme 必须对得上"
        );
        assert!(!matches_callback("hms://evil.example?code=A", &r));
        assert!(
            !matches_callback("hms://redirect_uri.extra?code=A", &r),
            "主机名要整段相等"
        );
        assert!(!matches_callback("随便一串字", &r));

        // path 前缀匹配:声明了前缀就得落在前缀里。
        let with_path = CallbackRule {
            scheme: "hms".into(),
            host: "redirect_uri".into(),
            path: "/done".into(),
        };
        assert!(matches_callback(
            "hms://redirect_uri/done?code=A",
            &with_path
        ));
        assert!(matches_callback(
            "hms://redirect_uri/done/extra",
            &with_path
        ));
        assert!(!matches_callback("hms://redirect_uri/other", &with_path));
        assert!(!matches_callback("hms://redirect_uri?code=A", &with_path));

        // 没给 scheme 的规则不该匹配任何东西,免得空配置把每条跳转都当回调。
        assert!(!matches_callback(
            "hms://redirect_uri",
            &CallbackRule::default()
        ));
    }

    #[test]
    fn all_three_event_shapes_yield_the_callback() {
        let r = rule();
        let cb = "hms://redirect_uri?code=A&state=B";
        let by_header = json!({ "responseHeaders": [
            {"name": "Cache-Control", "value": "no-cache"},
            {"name": "Location", "value": cb}
        ] });
        assert_eq!(
            callback_from_event("Fetch.requestPaused", &by_header, &r).as_deref(),
            Some(cb)
        );
        let by_request = json!({ "request": { "url": cb }, "requestId": "7" });
        assert_eq!(
            callback_from_event("Fetch.requestPaused", &by_request, &r).as_deref(),
            Some(cb)
        );
        let by_navigation = json!({ "url": cb, "frameId": "F" });
        assert_eq!(
            callback_from_event("Page.frameRequestedNavigation", &by_navigation, &r).as_deref(),
            Some(cb)
        );
    }

    #[test]
    fn ordinary_events_do_not_look_like_a_callback() {
        let r = rule();
        // 被拦下的是普通文档:认不出回调,但带得走 requestId 用于放行。
        let page = json!({
            "requestId": "42",
            "request": { "url": "https://oauth-login.platform.hicloud.com/oauth2/v3/authorize?state=x" },
            "responseHeaders": [{ "name": "content-type", "value": "text/html" }]
        });
        assert_eq!(callback_from_event("Fetch.requestPaused", &page, &r), None);
        assert_eq!(
            page.get("requestId").and_then(Value::as_str),
            Some("42"),
            "放行要靠这个 id"
        );
        // 别的 method 一律不看。
        let same = json!({ "url": "hms://redirect_uri?code=A" });
        assert_eq!(
            callback_from_event("Page.navigatedWithinDocument", &same, &r),
            None
        );
        // 缺字段的宽容:不能因为形状不对就崩。
        assert_eq!(
            callback_from_event("Fetch.requestPaused", &Value::Null, &r),
            None
        );
        assert_eq!(header_location(&json!({ "responseHeaders": [] })), None);
    }

    #[test]
    fn navigate_only_tolerates_our_own_abort() {
        assert!(navigate_error_allows(""));
        assert!(navigate_error_allows("   "));
        assert!(
            navigate_error_allows("net::ERR_ABORTED"),
            "协议跳转被拦停就是这个"
        );
        assert!(navigate_error_allows("Net::Err_Aborted"));
        assert!(!navigate_error_allows("net::ERR_NAME_NOT_RESOLVED"));
    }

    #[test]
    fn interceptor_watches_every_document_response() {
        let cmd = fetch_enable();
        assert_eq!(cmd["method"], "Fetch.enable");
        assert_eq!(cmd["id"], ID_FETCH_ENABLE);
        let pattern = &cmd["params"]["patterns"][0];
        assert_eq!(pattern["urlPattern"], "*");
        assert_eq!(pattern["resourceType"], "Document");
        assert_eq!(
            pattern["requestStage"], "Response",
            "要看的是响应,才知道 302 去了哪儿"
        );
    }

    #[test]
    fn outcome_reason_never_echoes_the_callback() {
        // 回调里带着授权码:日志只说一句结论。
        let hit = Outcome::Callback("hms://redirect_uri?code=SECRET&state=x".into());
        assert!(!hit.reason().contains("SECRET"));
        assert_eq!(
            Outcome::Fallback("没有浏览器".into()).reason(),
            "没有浏览器"
        );
        assert_eq!(
            Outcome::Abandoned("窗口被关掉".into()).reason(),
            "窗口被关掉"
        );
    }

    /// 真机探针:把整条托管链路跑一遍 —— 起浏览器、拿端口、连调试接口、
    /// 装拦截器、导航、从一个真实的 302 里认回回调、把临时 profile 带走。
    ///
    /// 它会在桌面上真的弹出一个隐窗口,所以默认 `#[ignore]`;要跑:
    /// `cargo test -p mingsi-app --lib webauth -- --ignored --nocapture`。
    #[test]
    #[ignore = "会弹出一个真实浏览器窗口"]
    fn managed_login_catches_a_real_redirect() {
        let hits = Arc::new(AtomicUsize::new(0));
        let port = serve_redirect(hits.clone());
        let url = format!("http://127.0.0.1:{port}/go");
        let outcome = authorize(&url, &rule(), Duration::from_secs(60));
        println!("探针服务被访问了 {} 次", hits.load(Ordering::Relaxed));
        match &outcome {
            // 探针里的 code 不是真授权码,这里允许进输出。
            Outcome::Callback(cb) => {
                println!("接回来了: {cb}");
                assert!(
                    cb.starts_with("hms://redirect_uri"),
                    "接回来的应是回调,而不是 {cb}"
                );
            }
            other => panic!("托管链路没走通({}): {}", url, other.reason()),
        }
    }

    #[test]
    fn http_body_is_judged_by_length_not_by_eof() {
        let mut raw =
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 5\r\n\r\n"
                .to_vec();
        let start = raw.len();
        assert_eq!(body_ready(&raw), None, "头到了,正文还没到");
        raw.extend_from_slice(b"[{]");
        assert_eq!(body_ready(&raw), None, "正文短了一截就还不能算完");
        raw.extend_from_slice(b"{}");
        assert_eq!(
            body_ready(&raw),
            Some((start, 5)),
            "够了就按 Content-Length 收"
        );
        // 多出的字节(对方又发了一条响应)不影响这一条的边界。
        raw.extend_from_slice(b"HTTP/1.1 200 OK\r\n\r\n");
        assert_eq!(body_ready(&raw), Some((start, 5)));
    }

    #[test]
    fn http_body_ready_stays_quiet_on_things_it_cannot_trust() {
        // 没读完头部、没 Content-Length、长度写坏了,一律说「不知道」。
        assert_eq!(
            body_ready(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n"),
            None
        );
        assert_eq!(
            body_ready(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nabc"),
            None
        );
        assert_eq!(
            body_ready(b"HTTP/1.1 200 OK\r\nContent-Length: abc\r\n\r\n"),
            None
        );
        // 头名大小写不靠运气。
        let with_lower = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nhi";
        assert_eq!(body_ready(with_lower), Some((with_lower.len() - 2, 2)));
        assert_eq!(find_sub(b"abc", b""), None);
        assert_eq!(find_sub(b"a\r\nb", b"\r\n"), Some(1));
    }

    /// 只回 302 的 loopback 服务。用真 HTTP 跳转而不是手构事件,
    /// 是为了让浏览器替我们验证一遍拦截与识别的真实形状。
    ///
    /// 不只本模块用:宿主侧也要拿它验一遍「默认装配真的接上了托管浏览器」。
    ///
    /// 它得一直挂着不收摊:真实的授权端点回完一跳并不会把 socket 关掉,
    /// 提前收摊只会让浏览器的重试吃到一个 ERR_CONNECTION_REFUSED,那就测不出链路了。
    pub(crate) fn serve_redirect(hits: Arc<AtomicUsize>) -> u16 {
        use std::io::ErrorKind;

        let listener =
            TcpListener::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            let resp = "HTTP/1.1 302 Found\r\nLocation: hms://redirect_uri?code=PROBE&state=x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let until = Instant::now() + Duration::from_secs(60);
            while Instant::now() < until {
                match listener.accept() {
                    Ok((mut sock, _)) => {
                        hits.fetch_add(1, Ordering::Relaxed);
                        // 得先把请求读干净再回话:对一个还有未读数据的 socket 直接 close,
                        // Windows 发的是 RST 而不是 FIN,浏览器只会报 ERR_CONNECTION_RESET。
                        sock.set_read_timeout(Some(Duration::from_millis(300))).ok();
                        let mut req: Vec<u8> = Vec::new();
                        let mut chunk = [0u8; 512];
                        while find_sub(&req, b"\r\n\r\n").is_none() {
                            match sock.read(&mut chunk) {
                                Ok(0) => break,
                                Ok(n) => req.extend_from_slice(&chunk[..n]),
                                Err(_) => break,
                            }
                        }
                        let _ = sock.write_all(resp.as_bytes());
                        let _ = sock.flush();
                        let _ = sock.shutdown(std::net::Shutdown::Write);
                    }
                    Err(e)
                        if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
                    {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => return,
                }
            }
        });
        port
    }
}
