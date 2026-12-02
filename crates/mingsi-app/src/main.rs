//! mingsi-app 入口:定位插件 → 起引擎线程 → 开一个 gpui 窗口。
//!
//! 这里只做进程级的决定(命令行、数据目录、退出码),一行业务逻辑都不放:窗口里的
//! 一切都在 [`mingsi_app::ui::Shell`],播放与插件在 [`mingsi_app::engine`]。

// 发行版按 GUI 子系统链接:双击桌面图标不该附带一个黑控制台。调试版留控制台,
// 因为验收日志走 stderr,重定向到文件或直接在终端里看都依赖它。标准流被显式
// 重定向时(测试脚本把 stderr 指到日志文件),GUI 子系统下的写入照样落到那个文件。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::future::Future;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll, Waker};
use std::time::Duration;

use gpui::{App, AppContext, Result, WindowOptions, http_client};
use mingsi_app::engine::{EngineConfig, EngineHandle};
use mingsi_app::ui::{Shell, ShellConfig, main_window_bounds};
use mingsi_app::{appearance, cache, plugins};

/// 等用户完成 OAuth 授权的上限。宿主侧的阻塞窗口也用它。
const LOGIN_WAIT: Duration = Duration::from_secs(300);
/// 单张封面最大 8 MiB,防止异常响应把图片缓存撑爆。
const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;

/// GPUI 的 HttpClient 是异步接口,minreq 是阻塞接口。用一次性工作线程桥接,
/// Future 只在结果到达时被唤醒;不占 GPUI 后台执行器,也不引入第二套 TLS 栈。
///
/// 这一条也就是应用里唯一的图片通道(`gpui` 的 `ImageAssetLoader` 只认它),
/// 所以封面缓存垫在这儿:命中就连线程都不开。缓存键把签名参数剔掉了,
/// 同一个 CDN 对象明天换个签名也仍是同一份。
struct MinreqHttpClient {
    /// 封面缓存目录。
    covers: PathBuf,
}

impl http_client::HttpClient for MinreqHttpClient {
    fn user_agent(&self) -> Option<&http_client::http::header::HeaderValue> {
        None
    }

    fn proxy(&self) -> Option<&http_client::Url> {
        None
    }

    fn send(
        &self,
        request: http_client::Request<http_client::AsyncBody>,
    ) -> Pin<Box<dyn Future<Output = Result<http_client::Response<http_client::AsyncBody>>> + Send>>
    {
        let result = Arc::new(Mutex::new(None));
        let waker: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));
        let worker_result = result.clone();
        let worker_waker = waker.clone();
        let covers = self.covers.clone();
        let spawned = std::thread::Builder::new()
            .name("mingsi-image-http".to_string())
            .spawn(move || {
                let outcome = send_blocking(request, &covers);
                *worker_result.lock().unwrap_or_else(|e| e.into_inner()) = Some(outcome);
                if let Some(waker) = worker_waker
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                {
                    waker.wake();
                }
            });
        if spawned.is_err() {
            return Box::pin(async {
                Err(std::io::Error::other("图片请求线程启动失败").into())
            });
        }
        Box::pin(BlockingHttpFuture { result, waker })
    }
}

struct BlockingHttpFuture {
    result: Arc<Mutex<Option<Result<http_client::Response<http_client::AsyncBody>>>>>,
    waker: Arc<Mutex<Option<Waker>>>,
}

impl Future for BlockingHttpFuture {
    type Output = Result<http_client::Response<http_client::AsyncBody>>;

    fn poll(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        if let Some(result) = self.result.lock().unwrap_or_else(|e| e.into_inner()).take() {
            return Poll::Ready(result);
        }
        *self.waker.lock().unwrap_or_else(|e| e.into_inner()) = Some(cx.waker().clone());
        // 工作线程可能刚好在存 waker 之前完成;再查一次,避免丢唤醒。
        if let Some(result) = self.result.lock().unwrap_or_else(|e| e.into_inner()).take() {
            return Poll::Ready(result);
        }
        Poll::Pending
    }
}

fn send_blocking(
    request: http_client::Request<http_client::AsyncBody>,
    covers: &Path,
) -> Result<http_client::Response<http_client::AsyncBody>> {
    let method = request.method().clone();
    let url = request.uri().to_string();
    // 只给 GET 认缓存:带体的请求不是图片加载器会发出来的东西。
    let key = (method == http_client::Method::GET)
        .then(|| cache::cache_key(&url))
        .flatten();
    if let Some(key) = key.as_deref()
        && let Some(bytes) = cache::read(covers, key)
    {
        return Ok(from_disk(bytes));
    }
    let mut outgoing =
        minreq::Request::new(to_minreq_method(&method), url.clone()).with_timeout(20);
    for (name, value) in request.headers() {
        if let Ok(value) = value.to_str() {
            outgoing = outgoing.with_header(name.as_str(), value);
        }
    }
    let body = request_body(&request)?;
    if !body.is_empty() {
        outgoing = outgoing.with_body(body);
    }
    let incoming = outgoing
        .send()
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    // 响应头下边要整个走掉,要用的那一项先抄下来。
    let content_type = incoming.headers.get("content-type").cloned();
    let bytes = incoming.as_bytes().to_vec();
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(std::io::Error::other("图片响应超出体积上限").into());
    }
    let status = http_client::StatusCode::from_u16(
        incoming
            .status_code
            .try_into()
            .map_err(|_| std::io::Error::other("图片响应状态码不合法"))?,
    )
    .map_err(|_| std::io::Error::other("图片响应状态码不合法"))?;
    // 存盘赶在把体交给调用方之前:响应头那个 `HashMap` 下边就要被走掉。
    // 失败的响应一律不存 —— 403 页也是一段字节,存下来就等于把「没图」缓存成永久。
    if status.is_success()
        && let Some(key) = key.as_deref()
        && cache::worth_caching(&url, content_type.as_deref())
    {
        cache::write(covers, key, &bytes);
        // 每个新对象只走一回这条路径,所以预算检查就放在这儿现扫目录。
        cache::prune(covers, cache::COVER_BUDGET);
    }
    let mut response = http_client::Response::builder().status(status);
    for (name, value) in incoming.headers {
        response = response.header(name, value);
    }
    Ok(response
        .body(http_client::AsyncBody::from(bytes))
        .map_err(std::io::Error::other)?)
}

/// 把盘上的一份缓存冒充成一次成功的响应。gpui 的图片加载器只看状态码与体,
/// 一个字节都不读响应头 —— 所以这里不编造 `content-type`:原始那一个没跟着缓存,
/// 现造一个 `image/jpeg` 反而是句假话。
fn from_disk(bytes: Vec<u8>) -> http_client::Response<http_client::AsyncBody> {
    http_client::Response::builder()
        .status(http_client::StatusCode::OK)
        .body(http_client::AsyncBody::from(bytes))
        .expect("一个固定状态码加一段自有字节构不出非法响应")
}

fn request_body(request: &http_client::Request<http_client::AsyncBody>) -> Result<Vec<u8>> {
    match &request.body().0 {
        http_client::Inner::Empty => Ok(Vec::new()),
        http_client::Inner::Bytes(cursor) => {
            let mut cursor = cursor.clone();
            let mut bytes = Vec::new();
            cursor.read_to_end(&mut bytes)?;
            Ok(bytes)
        }
        http_client::Inner::AsyncReader(_) => {
            Err(std::io::Error::other("GPUI 图片请求不支持流式请求体").into())
        }
    }
}

fn to_minreq_method(method: &http_client::Method) -> minreq::Method {
    match method.as_str() {
        "GET" => minreq::Method::Get,
        "HEAD" => minreq::Method::Head,
        "POST" => minreq::Method::Post,
        "PUT" => minreq::Method::Put,
        "PATCH" => minreq::Method::Patch,
        "DELETE" => minreq::Method::Delete,
        "OPTIONS" => minreq::Method::Options,
        "TRACE" => minreq::Method::Trace,
        "CONNECT" => minreq::Method::Connect,
        custom => minreq::Method::Custom(custom.to_string()),
    }
}

const USAGE: &str = "\
用法: mingsi-app [选项]
  --data-dir <目录>   曲库与会话的落盘目录(默认取系统数据目录下的 mingsi-music)
  --plugin-dir <目录> 指定音源插件所在目录(默认在可执行文件同级与其上级找)
  --source <id>       要启动的音源 id(默认 huawei)
  -h, --help          显示本帮助
";

struct Args {
    data_dir: PathBuf,
    plugin_dir: Option<PathBuf>,
    source: String,
}

fn main() {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(None) => {
            print!("{USAGE}");
            return;
        }
        Ok(Some(a)) => a,
        Err(e) => {
            eprintln!("参数有误: {e}\n\n{USAGE}");
            std::process::exit(2);
        }
    };

    // 插件找不到就直接退出:没有音源,窗口里能做的事只有报错,不如把话说清楚。
    let located = match plugins::locate(&args.source, args.plugin_dir.as_deref()) {
        Ok(found) => found,
        Err(e) => {
            eprintln!("找不到音源插件: {e}");
            std::process::exit(1);
        }
    };

    gpui_platform::application()
        .with_http_client(Arc::new(MinreqHttpClient {
            covers: args.data_dir.join(cache::COVER_DIR),
        }))
        .run(|cx: &mut App| {
            // 输入框的 Ctrl+A/C/V、方向键等快捷键必须注册一次,否则能打字但编辑键全废。
            gpui_widgets::text_input::bind_keys(cx);

            // 配色要先打到主题上再开窗:晚一步,首帧就是控件库默认的浅蓝。
            let prefs = appearance::load_prefs(&args.data_dir);
            appearance::apply(prefs.dark);

            let cfg = EngineConfig {
                data_dir: args.data_dir.clone(),
                plugin: located,
                login_wait: LOGIN_WAIT,
            };
            // 引擎线程先起:插件握手与后续 RPC 都不占 UI 线程。
            let (engine, events) = EngineHandle::start(cfg);
            let host = engine.host().clone();

            // 三段式布局加上歌词面板,1060 宽已经偏挤;再窄就该把歌词隐掉而不是挤扁列表。
            // 记过位置就回到上次那一格,没记过或那块屏幕已经不在了才居中。
            // 读 `.window` 必须赶在 `prefs` 被 `ShellConfig` 端走之前。
            let window_bounds = main_window_bounds(prefs.window, cx);
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(window_bounds),
                    // 关掉平台那道默认节流:窗口不被认为在前台时,它把帧钉到 33ms(约 30fps)。
                    // 对播放器模式这一刀是错的 —— 歌词是连续位移,30fps 一眼就是一顿一顿。
                    // 真机取数:四分半里有四分落在 28-42ms 一档,而绘制本身不花钱。
                    // 节奏改由应用自己拿:只在开着播放页且正在出声时逐帧催,见 ui::ANIM
                    // 与 Shell::lyric_hot;窗口一最小化平台就不再要帧,那条路自然不转。
                    // 省电那一档(low_power_frame_interval)与高温那一档留着不动。
                    inactive_frame_interval: None,
                    // 系统标题栏在深色主题下仍然是浅的,整块顶部会割裂。这里隐掉它,
                    // 由 `ui` 里的 TitleBar 自绘;拖拽、双击最大化、贴靠布局仍然归系统管,
                    // 靠的是命中测试区域(WindowControlArea),不是自己写的拖动逻辑。
                    ..gpui_widgets::transparent_titlebar_options(appearance::APP_NAME)
                },
                |_, cx| {
                    cx.new(|cx| {
                        Shell::new(
                            engine,
                            events,
                            host,
                            ShellConfig {
                                data_dir: args.data_dir,
                                prefs,
                            },
                            cx,
                        )
                    })
                },
            )
            .expect("开窗口失败");
            cx.activate(true);
        });
}

fn parse_args<I, S>(raw: I) -> Result<Option<Args>, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut data_dir = None;
    let mut plugin_dir = None;
    let mut source = None;
    let mut iter = raw.into_iter().map(Into::into);

    while let Some(arg) = iter.next() {
        // `--data-dir=value` 与 `--data-dir value` 都收,命令行手打和脚本调用都方便。
        let (key, inline) = match arg.split_once('=') {
            Some((k, v)) => (k.to_string(), Some(v.to_string())),
            None => (arg.clone(), None),
        };
        let mut take_value = |what: &str| -> Result<String, String> {
            match inline.clone().or_else(|| iter.next()) {
                Some(v) if !v.is_empty() => Ok(v),
                _ => Err(format!("{key} 需要一个{what}")),
            }
        };
        match key.as_str() {
            "-h" | "--help" => return Ok(None),
            "--data-dir" => data_dir = Some(PathBuf::from(take_value("目录")?)),
            "--plugin-dir" => plugin_dir = Some(PathBuf::from(take_value("目录")?)),
            "--source" => source = Some(take_value("音源 id")?),
            other if other.starts_with('-') => return Err(format!("不认识参数 {other}")),
            other => return Err(format!("多余的参数 {other}")),
        }
    }

    Ok(Some(Args {
        data_dir: data_dir.unwrap_or_else(default_data_dir),
        plugin_dir,
        source: source.unwrap_or_else(|| "huawei".to_string()),
    }))
}

/// 数据目录兜底:Windows 取 `%APPDATA%`,类 Unix 取 XDG 或 `$HOME/.local/share`,
/// 再不行就在当前目录建一个,总之不硬编用户路径。
fn default_data_dir() -> PathBuf {
    #[cfg(windows)]
    let base = std::env::var_os("APPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")));
    base.unwrap_or_else(|| PathBuf::from("."))
        .join("mingsi-music")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(items: &[&str]) -> Result<Option<Args>, String> {
        parse_args(items.iter().copied())
    }

    #[test]
    fn memory_request_body_is_forwarded() {
        let request = http_client::Request::builder()
            .uri("https://example.com/image")
            .body(http_client::AsyncBody::from(b"abc".to_vec()))
            .unwrap();
        assert_eq!(request_body(&request).unwrap(), b"abc");
    }

    #[test]
    fn standard_methods_map_to_minreq() {
        assert_eq!(
            to_minreq_method(&http_client::Method::GET),
            minreq::Method::Get
        );
        assert_eq!(
            to_minreq_method(&http_client::Method::POST),
            minreq::Method::Post
        );
        assert_eq!(
            to_minreq_method(&http_client::Method::PATCH),
            minreq::Method::Patch
        );
    }

    #[test]
    fn defaults_are_sane() {
        let args = parse(&[]).unwrap().expect("空参数应该给一份默认值");
        assert_eq!(args.source, "huawei");
        assert!(args.plugin_dir.is_none());
        assert!(args.data_dir.ends_with("mingsi-music"));
    }

    #[test]
    fn both_value_styles_are_accepted() {
        let spaced = parse(&["--source", "netease", "--data-dir", "D:/tmp/m"])
            .unwrap()
            .unwrap();
        assert_eq!(spaced.source, "netease");
        assert_eq!(spaced.data_dir, PathBuf::from("D:/tmp/m"));

        let glued = parse(&["--data-dir=D:/tmp/x"]).unwrap().unwrap();
        assert_eq!(glued.data_dir, PathBuf::from("D:/tmp/x"));
    }

    #[test]
    fn help_short_circuits_and_bad_input_is_reported() {
        assert!(parse(&["--help"]).unwrap().is_none());
        // 缺值、拼错、多余位置参数都要给非零退出,不要带着半截配置起窗口。
        assert!(parse(&["--data-dir"]).is_err());
        assert!(parse(&["--nope"]).is_err());
        assert!(parse(&["huawei"]).is_err());
    }
}
