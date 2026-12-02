//! 明思音乐的桌面应用外壳。
//!
//! 这一层不做机制,只做装配:把
//! - [`mingsi_plugin`] 的音源插件子进程(huawei),
//! - [`mingsi_player`] 的播放编排,
//! - [`mingsi_library`] 的曲库与快照导入,
//! - [`mingsi_lyrics`] 的歌词时间轴
//!
//! 接到一个 gpui 窗口上,并补上插件协议要求**宿主**提供的三样服务:会话存储、登录窗口、日志。
//!
//! 分层是刻意的,好处全在「能离线测」:
//! - [`host`] —— [`HostServices`](mingsi_plugin::source::HostServices) 的实现。落盘、配额、
//!   修订冲突、`webview_open` 阻塞等回调、日志环形缓冲,都不依赖窗口。
//! - [`engine`] —— 一条工作线程独占 `Player` 与插件客户端。插件调用是同步阻塞的(一次登录
//!   能等几分钟),放进 UI 线程会冻结窗口,所以两侧只经 [`events`] 里的消息表换值。
//! - [`state`] —— 纯数据的状态归约:把事件流折叠成「该画什么」,顺带做省帧判定。
//! - [`sink`] —— 按墙钟走秒的音频输出,让进度与歌词在没接真实设备前也能端到端跑。
//! - [`audio`] —— 真实输出:rodio 出声 + 边下边播的下载窗口,失败时退回 [`sink`] 的墙钟。
//! - [`plugins`] —— 按 `source.json` 布局发现插件目录,并留出开发期直接指向
//!   `target/debug` 里二进制名的兜底。
//! - [`ui`] —— gpui 根视图。只读 [`state`]、只发 [`events::Command`],不碰任何机制。
//! - [`tray`] —— 系统托盘。窗口被收起来之后进程还得留在桌面上,于是它握着根视图的
//!   强引用,并把托盘上的点击翻译成指令与一次重开。
//! - [`appearance`] —— 品牌主色与深浅两套形态的切换、落盘。界面各处只读语义令牌,不写色值。
//! - [`session`] —— 播放会话的落盘形状(音量、模式、音质、上次那一秒)。键名只在这儿定义一次。
//! - [`cache`] —— 磁盘缓存底座:带签名的 URL 怎么算出一个不随签名变的稳定键、目录怎么压回体积预算。
//! - [`webauth`] —— 托管浏览器登录:自己拉起一个带调试端口的 Edge/Chrome,从 CDP 事件里
//!   认出 `hms://` 回调。认不出来才退回系统浏览器 + 人工回填。
//!
//! 安全边界照协议文档执行:带签名的播放地址与导出的会话只走内存,不落库、不进日志;
//! 会话存储对宿主而言是不透明字节,写操作必须带宿主自己签发的一次性令牌。

pub mod appearance;
pub mod audio;
pub mod cache;
pub mod engine;
pub mod events;
pub mod host;
pub mod plugins;
pub mod session;
pub mod sink;
pub mod state;
pub mod tray;
pub mod ui;
pub mod webauth;
