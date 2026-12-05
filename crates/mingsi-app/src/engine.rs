//! 播放引擎:一条工作线程,把「UI 指令」翻译成「插件调用 + 播放编排」,再翻回事件。
//!
//! 为什么必须另起线程:`PluginClient` 走 stdio 等 JSON-RPC 响应,一次搜索几百毫秒、
//! 一次登录能阻塞到用户扫完码为止(见 [`crate::host`] 的 `webview_open`)。这些调用
//! 放进 gpui 主线程会直接冻结窗口,所以引擎独占 `Player` 与客户端,只通过
//! [`Command`]/[`Event`] 两条通道与 UI 换值。
//!
//! 依赖被拆成两个 trait,好让本模块**不拉子进程也能测**:
//! - [`PlayableSource`](mingsi_player::PlayableSource):搜索 / 取流 / 歌词,由 `Player` 的注册表持有;
//! - [`SourceExtras`]:歌单 / 导入 / 账号,只有 `PluginClient` 才有的那批方法。
//!
//! 生产环境两者都是同一个 `Arc<PluginClient>`;测试里换成假源即可跑完整条链路。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use mingsi_library::{HISTORY_CAP, Importer, Library, Recording, RecordingId};
use mingsi_player::{AudioSink, PlayMode as PlayerMode, PlayableSource, Player, PlayerError};
use mingsi_plugin::PluginClient;
use mingsi_plugin::source::{HostServices, ImportParams};
use mingsi_proto::error::SourceError;
use mingsi_proto::types::{
    Access, AlbumDetail, Artist, ArtistDetail, AuthResult, AuthState, AuthStatus, CollectionKind,
    CollectionRef, Descriptor, DiscoverCard, DiscoverKind, DiscoverPage, DiscoverSection,
    EntityRef, ImportPage, Page, Playlist, PlaylistDetail, PlaylistKind, Track,
};

use crate::audio::RodioSink;
use crate::cache;
use crate::events::{
    Command, Event, HistoryItem, ListKind, NoticeLevel, OwnedPlaylist, PlayMode, Playing, Quality,
    QueueItem, QueueSnapshot, favorite_key,
};
use crate::host::AppHost;
use crate::plugins::Located;
use crate::session::{
    KEY_MODE, KEY_QUALITY, KEY_RESUME, KEY_VOLUME, Resume, Session, format_volume,
};
use crate::sink::ClockSink;

/// 引擎空转时的心跳:顺带推进进度、判定播完切歌。
pub const TICK: Duration = Duration::from_millis(500);
/// 搜索一页条数。上游页面的常态量级,再多 UI 也懒得滚。
pub const SEARCH_PAGE: u32 = 30;
/// 歌单列表一页条数。
pub const PLAYLIST_PAGE: u32 = 50;
/// 歌单详情首页曲目条数。
pub const DETAIL_PAGE: u32 = 100;
/// 发现页一次取多少张卡。平台按栏返回,这个值只当上限传给插件。
pub const DISCOVER_PAGE: u32 = 30;
/// 导入快照每页条数。
pub const IMPORT_PAGE: u32 = 100;
/// 导入页数硬上限:超过就中止,不给失控的分页把库撑爆。
pub const MAX_IMPORT_PAGES: usize = 50;
/// 指令队列容量。队列满说明引擎正卡在一次长调用里,新指令直接退回而不是无限堆。
pub const COMMAND_QUEUE: usize = 64;
/// 两次自动重登之间的最短间隔。冷却从「上一次试过」算起而不是「上一次成了」算起:
/// 重登成了却仍然放不出来,说明问题不在这张票,再弹只是把用户留在同一个循环里。
pub const AUTO_LOGIN_COOLDOWN: Duration = Duration::from_secs(600);
/// 到期前多久主动去谈一次重登。平台给账号 `access_token` 的寿命实测只有一小时,而刷新
/// 那一支它硬要 `client_secret` —— 所以每小时都得重新走一次授权。托管浏览器用的是
/// 持久 profile,正常情况几秒就自己跳回来,不必等到播放撞上 990000 才发现。
/// 十五分钟这个数:够跑完一趟带人工兼顾的授权,也不至于在整张票还剩一半时就白弹窗口。
pub const PREEMPTIVE_RELOGIN_SECONDS: i64 = 900;
/// 进度落盘的节流步长(秒)。心跳每 500ms 一跳,照那个频率写就是每秒两次同样的行;
/// 一半的播放会话超过五分钟,攒到 5 秒再写的代价是崩溃时最多丢 5 秒。
pub const RESUME_SAVE_STEP: i64 = 5;
/// 自动切歌连着多少首放不出来就认输。失败的那首跳过去以后,下一跳心跳自然试再下一首,
/// 所以这个数等于「愿意为一条坏队列空转几跳」的预算:八跳四秒,够跨过几首下架的歌,
/// 也不至于在断网时把整条队列干瞪眼刷一遍。
pub const MAX_AUTO_SKIP: usize = 8;
/// 开机自动校验发现登录已过期时的提示。说清代价,不然用户只会觉得收藏无故空了。
const AUTH_EXPIRED_HINT: &str = "登录已过期,重新登录后才能刷新收藏与历史";
/// 校验答「说不准」时的提示。不能催重登——这一档里有一半只是接口拒了一次,账号本身可能还是对的。
const AUTH_UNKNOWN_HINT: &str =
    "登录态没能确认,收藏与播放可能读不全;可在账号页点「校验登录态」重试";

/// 插件独有、`Player` 用不到的那批音源方法。
///
/// 存在理由与 [`PlayableSource`] 相同:让引擎面向接口编程,离线单测无需子进程。
pub trait SourceExtras: Send + Sync {
    /// 握手拿到的身份与能力位。
    fn descriptor(&self) -> Descriptor;
    /// 能力位里点开的名字,供 UI 决定哪些按钮可用。
    fn supports(&self, capability: &str) -> bool;

    fn playlists(&self, cursor: &str, limit: u32) -> Result<Page<Playlist>, SourceError>;
    fn playlist_detail(
        &self,
        r#ref: EntityRef,
        cursor: &str,
        limit: u32,
    ) -> Result<PlaylistDetail, SourceError>;
    /// 平台官方榜。它不挂在收藏里,与 `playlists` 是两条路,所以单独开一个入口。
    fn charts(&self, cursor: &str, limit: u32) -> Result<Page<Playlist>, SourceError>;
    /// 发现页栏目(首页推荐)。
    fn discover(&self, cursor: &str, limit: u32) -> Result<DiscoverPage, SourceError>;
    /// 专辑详情。故意不给默认实现:新增方法时编译器会把漏掉的 impl 一个个指出来,
    /// 而默认回 Unsupported 只会把缺口藏成「界面点了没反应」。
    fn album_detail(
        &self,
        r#ref: EntityRef,
        cursor: &str,
        limit: u32,
    ) -> Result<AlbumDetail, SourceError>;
    fn artist_detail(
        &self,
        r#ref: EntityRef,
        cursor: &str,
        limit: u32,
    ) -> Result<ArtistDetail, SourceError>;
    fn import(&self, params: ImportParams) -> Result<ImportPage, SourceError>;

    fn auth_status(&self) -> Result<AuthStatus, SourceError>;
    fn auth_verify(&self) -> Result<AuthStatus, SourceError>;
    /// 谈一轮登录。`silent` 在说「用户不在场」:真时宿主该先试不建窗口的无头一轮,
    /// 谈不成再弹窗口。手动登录递假——那一次用户本来就在等一个窗口。
    fn auth_login(&self, kind: &str, silent: bool) -> Result<AuthResult, SourceError>;
    fn auth_logout(&self) -> Result<(), SourceError>;

    /// 请插件把内存里那份会话补写到宿主。
    ///
    /// 插件静默续过期的 token 后,宿主那份还是旧的;不补这一刀,下次开机又得重续一遍。
    /// 默认答「没写成」:不实现这项的音源与离线桩都不该被当成已落盘。
    fn auth_persist(&self) -> Result<bool, SourceError> {
        Ok(false)
    }

    /// 线程退出前收尾(真实客户端会发 shutdown 并等子进程)。
    fn shutdown(&self) {}
}

impl SourceExtras for PluginClient {
    fn descriptor(&self) -> Descriptor {
        self.descriptor.clone()
    }
    fn supports(&self, capability: &str) -> bool {
        PluginClient::supports(self, capability)
    }
    fn playlists(&self, cursor: &str, limit: u32) -> Result<Page<Playlist>, SourceError> {
        PluginClient::playlists(self, None, cursor, limit)
    }
    fn playlist_detail(
        &self,
        r#ref: EntityRef,
        cursor: &str,
        limit: u32,
    ) -> Result<PlaylistDetail, SourceError> {
        PluginClient::playlist_detail(self, r#ref, cursor, limit)
    }
    fn charts(&self, cursor: &str, limit: u32) -> Result<Page<Playlist>, SourceError> {
        PluginClient::playlists(self, Some(PlaylistKind::Chart), cursor, limit)
    }
    fn discover(&self, cursor: &str, limit: u32) -> Result<DiscoverPage, SourceError> {
        PluginClient::discover(self, cursor, limit)
    }
    fn album_detail(
        &self,
        r#ref: EntityRef,
        cursor: &str,
        limit: u32,
    ) -> Result<AlbumDetail, SourceError> {
        PluginClient::album_detail(self, r#ref, cursor, limit)
    }
    fn artist_detail(
        &self,
        r#ref: EntityRef,
        cursor: &str,
        limit: u32,
    ) -> Result<ArtistDetail, SourceError> {
        PluginClient::artist_detail(self, r#ref, None, cursor, limit)
    }
    fn import(&self, params: ImportParams) -> Result<ImportPage, SourceError> {
        PluginClient::import(self, params)
    }
    fn auth_status(&self) -> Result<AuthStatus, SourceError> {
        PluginClient::auth_status(self)
    }
    fn auth_verify(&self) -> Result<AuthStatus, SourceError> {
        PluginClient::auth_verify(self)
    }
    fn auth_login(&self, kind: &str, silent: bool) -> Result<AuthResult, SourceError> {
        PluginClient::auth_login(self, kind, silent)
    }
    fn auth_logout(&self) -> Result<(), SourceError> {
        PluginClient::auth_logout(self)
    }
    fn auth_persist(&self) -> Result<bool, SourceError> {
        PluginClient::auth_persist_session(self)
    }
    fn shutdown(&self) {
        PluginClient::shutdown(self)
    }
}

/// 引擎装配参数。
#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// 曲库与会话存储的落盘目录。
    pub data_dir: PathBuf,
    /// 已定位好的插件([`crate::plugins::locate`] 的产物)。
    pub plugin: Located,
    /// 等用户完成 OAuth 授权的上限。
    pub login_wait: Duration,
}

/// UI 侧持有的引擎句柄。可克隆地发指令,关闭时收线程。
pub struct EngineHandle {
    /// Option:置 None 即掉掉发送端,工作线程的 `recv_timeout` 会拿到 Disconnected。
    tx: Option<Sender<Command>>,
    host: Arc<AppHost>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl EngineHandle {
    /// 起引擎:开目录、拉插件进线程、连通道。
    ///
    /// 插件起不来**不会**让本函数失败——UI 仍应能起来看到错误提示,所以失败以
    /// [`Event::ConnectFailed`] 的形式回流,引擎继续处理其余指令。
    pub fn start(cfg: EngineConfig) -> (Self, Receiver<Event>) {
        let host = Arc::new(AppHost::new(&cfg.data_dir).with_login_wait(cfg.login_wait));
        let (cmd_tx, cmd_rx) = crossbeam_channel::bounded(COMMAND_QUEUE);
        let (ev_tx, ev_rx) = unbounded();
        host.attach(ev_tx.clone());
        let worker_host = host.clone();
        let plugin = cfg.plugin.clone();
        let data_dir = cfg.data_dir.clone();
        let join = std::thread::Builder::new()
            .name("mingsi-engine".to_string())
            .spawn(move || {
                let mut player = new_player(&data_dir);
                // 先喂偏好,再恢复队列:切到随机时 `set_mode` 会顺手洗一遍队列,
                // 顺序颠倒过来就等于拿旧模式洗了一次,再拿新模式什么也不做。
                let session = Session::read(player.library());
                apply_prefs(&mut player, &session);
                // 上次退出的队列还在库里:先恢复,UI 一打开就能看到它。
                let _ = player.restore_queue();
                let source: Option<Arc<dyn SourceExtras>> = match launch(&plugin, &worker_host) {
                    Ok(client) => {
                        let client: Arc<PluginClient> = Arc::new(client);
                        player.register_source(client.clone() as Arc<dyn PlayableSource>);
                        Some(client)
                    }
                    Err(message) => {
                        let _ = ev_tx.send(Event::ConnectFailed { message });
                        None
                    }
                };
                let worker = Worker {
                    player,
                    source,
                    host: worker_host,
                    source_id: plugin.manifest.id.clone(),
                    results: Vec::new(),
                    playlist_tracks: Vec::new(),
                    discover: Vec::new(),
                    favorite_ids: Vec::new(),
                    favorites: Vec::new(),
                    history_ids: Vec::new(),
                    history: Vec::new(),
                    owned_id: None,
                    owned_name: String::new(),
                    owned_ids: Vec::new(),
                    owned_tracks: Vec::new(),
                    audio_on: false,
                    // 上次退出停下的那一秒。开机只把它画出来,不出声。
                    resume: session.resume,
                    // 三项偏好的当前值就是刚喂进去的那一份,库里已是最新,不必标脏。
                    dirty_prefs: false,
                    saved_secs: session.resume.map_or(0, |item| item.secs.floor() as i64),
                    length_fixed_for: None,
                    auto_skips: 0,
                    login_reply: None,
                    auto_login_at: None,
                    auth_expires_at: None,
                    cmd: cmd_rx,
                    tx: ev_tx,
                };
                worker.run();
            })
            .expect("引擎线程起不来");
        (
            Self {
                tx: Some(cmd_tx),
                host,
                join: Some(join),
            },
            ev_rx,
        )
    }

    /// 宿主服务(UI 取登录请求、回填回调都走这里;插件日志那一页撤了,内容留在宿主缓冲与 stderr)。
    pub fn host(&self) -> &Arc<AppHost> {
        &self.host
    }

    /// 发一条指令。返回 false 表示队列已满或引擎已关(引擎正卡在长调用里)。
    pub fn send(&self, cmd: Command) -> bool {
        match &self.tx {
            Some(tx) => tx.try_send(cmd).is_ok(),
            None => false,
        }
    }

    /// 关引擎。先掐断指令通道,等工作线程自然退出。
    ///
    /// 正常情况几百毫秒内返回;只有在登录阻塞期间调用会等到那次 RPC 结束或超时——
    /// 宁可慢,也要保证插件子进程被 `PluginClient::shutdown` 收掉,不留孤儿。
    pub fn shutdown(mut self) {
        self.stop();
    }

    /// 就地收引擎:给 `Drop` 与 UI 里的「关闭」按钮用(它们只有 `&mut`)。
    pub fn stop(&mut self) {
        // 掐掉发送端 —— 工作线程下一跳就拿到 Disconnected,自然退出并收尾插件进程。
        drop(self.tx.take());
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// 调用方忘了 `shutdown` 也要收干净:窗口退出路径上有可能是直接 drop。
/// `shutdown` 已把字段取走,这里再跑一次就为空操作,不会重复 join。
impl Drop for EngineHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 装一台播放器:优先接真实输出设备;曲库打不开就退回内存库(不把启动搞死)。
fn new_player(data_dir: &Path) -> Player {
    let library = open_library(data_dir);
    // 没声音是使用者最先察觉的事,但设备可能正被别的程序独占,甚至一台都没有。
    // 开不出来就退回墙钟:进度与歌词照走,界面不至于像卡住了。
    let sink: Box<dyn AudioSink> =
        match RodioSink::with_cache(Some(data_dir.join(cache::AUDIO_DIR))) {
            Ok(sink) => Box::new(sink),
            Err(e) => {
                eprintln!("音频设备没开起来({e}),这次运行只走墙钟:有进度,没声音。");
                Box::new(ClockSink::new())
            }
        };
    Player::with_sink(library, sink)
}

fn open_library(data_dir: &Path) -> Library {
    // 首次运行时目录根本不存在,SQLite 不会代你建父目录,不先建好就只能退到内存库。
    if let Err(e) = std::fs::create_dir_all(data_dir) {
        eprintln!("数据目录建不出来({data_dir:?}): {e}");
    }
    let path = data_dir.join("library.db");
    match Library::open(&path) {
        Ok(lib) => lib,
        Err(e) => {
            eprintln!("曲库打不开({path:?}): {e},改用内存库继续");
            Library::open_in_memory().expect("内存库不该失败")
        }
    }
}

/// 界面那一档 → 内核那一档。四档一一对应,是 [`Worker::ui_mode`] 的反向。
fn to_player_mode(mode: PlayMode) -> PlayerMode {
    match mode {
        PlayMode::Sequential => PlayerMode::Sequential,
        PlayMode::ListLoop => PlayerMode::ListLoop,
        PlayMode::OneLoop => PlayerMode::OneLoop,
        PlayMode::Shuffle => PlayerMode::Shuffle,
    }
}

/// 把存下的偏好装进播放器。`None` 的一律不碰:内核那份默认值就是第一次运行的答案,
/// 替用户写一行库等于做了一个他没做过的决定。
fn apply_prefs(player: &mut Player, session: &Session) {
    if let Some(volume) = session.volume {
        player.set_volume(volume);
    }
    if let Some(mode) = session.mode {
        player.set_mode(to_player_mode(mode));
    }
    if let Some(quality) = session.quality {
        player.set_quality(quality.token());
    }
}

fn launch(plugin: &Located, host: &Arc<AppHost>) -> Result<PluginClient, String> {
    PluginClient::launch(
        &plugin.manifest,
        plugin.command.clone(),
        host.clone() as Arc<dyn HostServices>,
        host.tokens(),
    )
    .map_err(|e| e.to_string())
}

/// 能力位翻成 UI 能读的名单(顺序固定,便于断言)。
pub fn capability_names(desc: &Descriptor) -> Vec<String> {
    [
        "search", "playlist", "discover", "import", "resolve", "lyrics",
    ]
    .into_iter()
    .filter(|name| desc.capabilities.supports(name))
    .map(str::to_string)
    .collect()
}

/// 官方榜那一栏。卡片点开走的还是 `playlist_detail`,所以 `target.kind` 写 playlist
/// 而把档位钉在 `Chart` —— 平台侧榜单与普通歌单是两个端点,宿主的路由只认实体档位。
fn charts_section(items: &[Playlist]) -> Option<DiscoverSection> {
    let cards: Vec<DiscoverCard> = items
        .iter()
        .map(|pl| DiscoverCard {
            title: pl.name.clone(),
            subtitle: pl.description.clone(),
            cover_url: pl.cover_url.clone(),
            target: EntityRef {
                source: pl.source.clone(),
                kind: "playlist".to_string(),
                id: pl.id.clone(),
                playlist_kind: Some(PlaylistKind::Chart),
            },
            track: None,
            track_count: pl.track_count,
        })
        .collect();
    (!cards.is_empty()).then_some(DiscoverSection {
        id: "charts".to_string(),
        title: "排行榜".to_string(),
        kind: DiscoverKind::Charts,
        cards,
    })
}

/// 官方榜并进发现页。音源通常已经带了一栏「排行榜」,再挂一栏同类的就成了页上两个
/// 讲同一件事的分区,所以能并就并(按目标去重);
/// 那一栏没回来时才自己立一栏,免得榜单整块丢了。
fn merge_charts(sections: &mut Vec<DiscoverSection>, items: &[Playlist]) {
    let Some(extra) = charts_section(items) else {
        return;
    };
    if let Some(home) = sections
        .iter_mut()
        .find(|section| section.kind == DiscoverKind::Charts)
    {
        for card in extra.cards {
            let dupe = home.cards.iter().any(|kept| {
                kept.target.kind == card.target.kind && kept.target.id == card.target.id
            });
            if dupe {
                continue;
            }
            home.cards.push(card);
        }
        return;
    }
    sections.push(extra);
}

/// 生成一次导入快照的 runId:毫秒 + 进程内自增,同一次运行内绝不重复。
fn next_run_id() -> String {
    static RUN_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed);
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    format!("fav-{ms:x}-{seq:x}")
}

/// 自动重登的两个由头。动作一样,措辞不一样:「已经被平台判死」与「眼看就要到期」
/// 对用户是两件不同的事,后者不该说得像出了故障。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutoLogin {
    /// 播放刚撞上判死。
    Expired,
    /// 到期前的主动补一次。
    Preemptive,
}

/// 引擎线程内部状态。除 `run` 之外全是一步一令的纯方法,便于逐条测试。
struct Worker {
    player: Player,
    /// 插件独有能力的入口;`None` 表示插件没起来。
    source: Option<Arc<dyn SourceExtras>>,
    host: Arc<AppHost>,
    source_id: String,
    // -- 引擎侧的列表快照:UI 只回传「点第几首」,数据留在这里 --
    results: Vec<Track>,
    playlist_tracks: Vec<Track>,
    /// 发现页那几栏。点开一张卡时要从这儿找回它的档位与引用 ——
    /// UI 只回传「点第几栏第几张」,数据留在引擎。
    discover: Vec<DiscoverSection>,
    favorite_ids: Vec<RecordingId>,
    favorites: Vec<Track>,
    // -- 最近播放。与收藏一样两份都留:建队要录音 ID,画行要平台曲目 --
    history_ids: Vec<RecordingId>,
    history: Vec<HistoryItem>,
    // -- 展开中的自建歌单。ID 与曲目两份都留:建队用的是 ID,画行用的是曲目,
    // 拿其中一份去反查另一份都得重跑一遍库 --
    owned_id: Option<i64>,
    owned_name: String,
    owned_ids: Vec<RecordingId>,
    owned_tracks: Vec<Track>,
    /// 用户意图:是否在出声。暂停时 sink 也跟着停表。
    audio_on: bool,
    /// 上次退出停下的位置。`Some` 且尚未被消费时,播放条画的是这一首(待播,不出声)。
    resume: Option<Resume>,
    /// 音量/模式/音质有没有改动过。改动在下一次心跳合并成一次写,不为一格滑块写三行。
    dirty_prefs: bool,
    /// 最近一次写进库里的秒数(取整)。拿它做减法才知道位置有没有走出节流窗。
    saved_secs: i64,
    /// 已经为哪一首补报过解码器的真实总长。同一首只补一次,免得心跳反复重发快照。
    length_fixed_for: Option<RecordingId>,
    /// 自动切歌连着失败了几首。真的放出来一首就归零,连到 [`MAX_AUTO_SKIP`] 才认输停车。
    auto_skips: usize,
    /// 自动登录线程的回执箱。`Some` = 那一趟还没收场:期间不再开第二场,也不让手动那一次插进来。
    login_reply: Option<LoginReply>,
    /// 上一次自动重登的时刻。冷却窗没过就不再重试。
    auto_login_at: Option<Instant>,
    /// 插件报的登录到期时刻(unix 秒)。没登录、读不出期限、或那串不是 RFC3339 都是
    /// `None`——宁可不提前动手,也不要拿猜出来的时刻去弹浏览器。
    auth_expires_at: Option<i64>,
    cmd: Receiver<Command>,
    tx: Sender<Event>,
}

/// 「换一首就有望成」的那类失败:只有这一首自己取不到流。
///
/// 其余的错都不是「这一首坏了」:要登录与音源没注册是整条队列一起坏,库写不进去与
/// 下标越界更是换多少首都一样。拿着它们往后试只会白刷网络,该停下就得停下说一声。
pub fn broken_track_error(err: &PlayerError) -> bool {
    matches!(
        err,
        PlayerError::Source(_) | PlayerError::NoSource(_) | PlayerError::NoPlayableStream(_)
    )
}

/// 自动登录那一趟的结果:插件报的成败,加上它那句话,再加上新票的到期时刻。
/// 到期时刻必须带回来:不记下来,下一跳心跳只会拿旧的那个数字再弹一次窗口。
struct AutoLoginOutcome {
    succeeded: bool,
    message: String,
    /// 插件原样回的那串到期时刻(通常为 RFC3339)。没登录或平台没说就是 `None`。
    expires_at: Option<String>,
}

/// 自动登录的回执箱:线程往里放一句,心跳取走。箱里空着就是还没谈完。
type LoginReply = Arc<Mutex<Option<AutoLoginOutcome>>>;

/// 自动登录线程的回执守卫:无论走到哪条路都得往箱里放一句。
///
/// `auth_login` 跨越子进程、网络、宿主锁,半路 panic 而不留话,回执箱就永远挂着 ——
/// 此后既不自动重登,手动那颗钮也被挡住。漏下的那一句由 `Drop` 补上。
struct LoginReport {
    reply: LoginReply,
    /// 已经写过就置真,`Drop` 里不再补一句失败。
    handed: bool,
}

/// 回执箱只许写一次,拿不到锁也不能 panic:锁被占住只能说明写的人还在路上。
fn reply_slot(reply: &LoginReply) -> std::sync::MutexGuard<'_, Option<AutoLoginOutcome>> {
    reply
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl LoginReport {
    /// 把结果写进回执箱,`Drop` 就不再补失败。
    fn finish(mut self, succeeded: bool, message: String, expires_at: Option<String>) {
        self.handed = true;
        *reply_slot(&self.reply) = Some(AutoLoginOutcome {
            succeeded,
            message,
            expires_at,
        });
    }
}

impl Drop for LoginReport {
    fn drop(&mut self) {
        if self.handed {
            return;
        }
        *reply_slot(&self.reply) = Some(AutoLoginOutcome {
            succeeded: false,
            message: "登录线程提前断了".to_string(),
            expires_at: None,
        });
    }
}

impl Worker {
    fn run(mut self) {
        self.announce();
        // 上次退出不知是多少天前,快照里那个「已登录」早就不一定作数:开机顺手联网认一次。
        self.probe_auth();
        // 队列跟着连接一起报一次,抽屉打开时不会先空一拍。
        self.emit_queue();
        // 播放模式同理:开关的状态得在第一次画面上就是对的,而不是默认值。
        self.emit_prefs();
        // 上次听到哪一秒:只画出来,不出声。
        self.emit_resume();
        // 自建歌单只读本机库,不等插件握手:卡片得一开机就在那儿,不能因为音源慢就空着。
        self.load_owned_playlists();
        loop {
            match self.cmd.recv_timeout(TICK) {
                Ok(cmd) => self.handle(cmd),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => self.tick(),
            }
        }
        // 退出补写:指令通道一断,循环里再没有下一次心跳,节流窗里没赶上的改动
        // 就只剩这一跳能落下去了。
        self.persist();
        if let Some(src) = &self.source {
            src.shutdown();
        }
    }

    /// 起播即报身份与登录态。登录态失败按 Unknown 报,不阻塞界面。
    ///
    /// 它同时是「到期时刻」的第一次记账:上次退出留下的会话还有效时,开机这一读就知道还剩多久,
    /// 不必等用户点了播放、票在半路烂掉才发现。
    fn announce(&mut self) {
        // 克隆一份而不是借:借着的 `src` 还压在 `self.source` 上,底下那些改 `self` 的调用就过不了借用检查。
        let Some(src) = self.source.clone() else {
            self.emit(Event::ConnectFailed {
                message: "没有可用的音源插件,搜索与播放都不可用".to_string(),
            });
            return;
        };
        let desc = src.descriptor();
        self.emit(Event::Connected {
            source: desc.id.clone(),
            name: desc.name.clone(),
            capabilities: capability_names(&desc),
        });
        match src.auth_status() {
            Ok(status) => self.publish_auth(status),
            Err(e) => self.emit(Event::error(format!("登录态读取失败: {e}"))),
        }
    }

    /// 把登录态推给界面,顺带记下平台说的那个到期时刻。
    ///
    /// 凡是拿到 `AuthStatus` 要往外送的地方都得走这一道:漏记一次,提前重登就只能拿旧数字判断——
    /// 要么该弹的时候哑着不出声,要么对着已经换过的新票白弹一次窗口。
    fn publish_auth(&mut self, status: AuthStatus) {
        self.auth_expires_at = expiry_secs(status.expires_at.as_deref());
        self.emit(Event::Auth(status));
    }

    fn emit(&self, event: Event) {
        let _ = self.tx.send(event);
    }

    /// 后台跑一次登录态校验,结果回流成事件。
    ///
    /// 单独占一条线程是因为这一枪最长能耗掉插件那侧一整轮 HTTP 超时,
    /// 压在引擎主循环上等于开机头几秒点不动;而界面此刻拿本机快照画着并不算错,
    /// 晚半秒改口没有代价。插件的请求分派本就是并发的(见 transport 的 `spawn_handler`),
    /// 这一枪也不会挡住用户随后发出的第一次搜索。
    fn probe_auth(&self) {
        let Some(src) = &self.source else {
            return;
        };
        // 读快照这一步 announce 刚做过,一次本地往返,不为难。
        if !worth_probing(&src.auth_status()) {
            return;
        }
        let src = src.clone();
        let tx = self.tx.clone();
        let spawned = std::thread::Builder::new()
            .name("mingsi-auth-probe".to_string())
            .spawn(move || {
                for event in auth_probe_events(src.as_ref()) {
                    let _ = tx.send(event);
                }
            });
        // 线程起不来就当这次没校过:账号页上那颗手动校验按钮还在。
        if spawned.is_err() {
            self.notice(
                NoticeLevel::Warn,
                "登录态自动校验没跑起来,可在账号页手动校验",
            );
        }
    }

    fn notice(&self, level: NoticeLevel, message: impl Into<String>) {
        self.emit(Event::Notice {
            level,
            message: message.into(),
        });
    }

    /// 取插件入口;没连上时给一句人话,不让调用方各自处理 `None`。
    fn need_source(&self) -> Option<Arc<dyn SourceExtras>> {
        match &self.source {
            Some(s) => Some(s.clone()),
            None => {
                self.notice(NoticeLevel::Warn, "音源未连接,这个操作先做不了");
                None
            }
        }
    }

    fn handle(&mut self, cmd: Command) {
        match cmd {
            Command::Search { query } => self.search(query),
            Command::LoadPlaylists => self.load_playlists(),
            Command::LoadDiscover => self.load_discover(),
            Command::OpenDiscover { section, index } => self.open_discover(section, index),
            Command::OpenPlaylist { id, kind } => self.open_playlist(id, kind),
            Command::LoadOwnedPlaylists => self.load_owned_playlists(),
            Command::CreatePlaylist { name } => self.create_playlist(name),
            Command::CreatePlaylistWith { name, list, index } => {
                self.create_with_track(name, list, index)
            }
            Command::RenamePlaylist { id, name } => self.rename_playlist(id, name),
            Command::DeletePlaylist { id } => self.delete_playlist(id),
            Command::OpenOwnedPlaylist { id } => self.open_owned(id),
            Command::ClosePlaylist => self.close_playlist(),
            Command::AddToPlaylist {
                playlist,
                list,
                index,
            } => self.add_to_playlist(playlist, list, index),
            Command::RemoveFromPlaylist { playlist, position } => {
                self.remove_from_playlist(playlist, position)
            }
            Command::PlayFrom { list, index } => self.play_from(list, index),
            Command::Enqueue { list, index } => self.enqueue_one(list, index),
            Command::ToggleFavoriteTrack { list, index } => self.toggle_favorite_track(list, index),
            Command::PlayQueueIndex { index } => self.play_queue_index(index),
            Command::RemoveFromQueue { index } => self.remove_from_queue(index),
            Command::ClearQueue => self.clear_queue(),
            Command::TogglePlay => self.toggle_play(),
            Command::Next => self.step(true),
            Command::Prev => self.step(false),
            Command::Seek { secs } => self.seek(secs),
            Command::Volume { value } => {
                self.player.set_volume(value);
                self.dirty_prefs = true;
            }
            Command::ToggleFavorite => self.toggle_favorite(),
            Command::CyclePlayMode => self.cycle_mode(),
            Command::CycleQuality => self.cycle_quality(),
            Command::ImportFavorites => self.import_favorites(),
            Command::LoadFavorites => self.reload_favorites(),
            Command::LoadHistory => self.reload_history(),
            Command::ClearHistory => self.clear_history(),
            Command::Login => self.login(),
            Command::Verify => self.verify(),
            Command::Logout => self.logout(),
            Command::PingPosition => self.tick(),
        }
    }

    // -- 目录 ---------------------------------------------------------------

    fn search(&mut self, query: String) {
        let q = query.trim().to_string();
        if q.is_empty() {
            self.notice(NoticeLevel::Warn, "搜索词不能为空");
            return;
        }
        // 未连接时先给一句人话,不要把注册表的内部错误抛到界面上。
        let Some(_src) = self.need_source() else {
            return;
        };
        match self
            .player
            .search_page(&self.source_id, &q, "", SEARCH_PAGE)
        {
            Ok(page) => {
                let has_more = page.has_more;
                self.results = page.items.clone();
                self.emit(Event::SearchDone {
                    query: q,
                    tracks: page.items,
                    has_more,
                });
                // 列表一到手就得知道哪些行已经是收藏,不然行上的心形只能从默认值开始猜。
                self.probe_favorites(ListKind::Results);
            }
            Err(e) => self.notice(NoticeLevel::Error, format!("搜索「{q}」失败: {e}")),
        }
    }

    fn load_playlists(&mut self) {
        let Some(src) = self.need_source() else {
            return;
        };
        match src.playlists("", PLAYLIST_PAGE) {
            Ok(page) => self.emit(Event::PlaylistsDone {
                playlists: page.items,
            }),
            Err(e) => self.notice(NoticeLevel::Error, format!("歌单列表读取失败: {e}")),
        }
    }

    fn open_playlist(&mut self, id: String, kind: PlaylistKind) {
        let Some(src) = self.need_source() else {
            return;
        };
        let r#ref = EntityRef {
            source: self.source_id.clone(),
            kind: "playlist".to_string(),
            id: id.clone(),
            playlist_kind: Some(kind),
        };
        match src.playlist_detail(r#ref, "", DETAIL_PAGE) {
            Ok(detail) => {
                let name = detail.playlist.name.clone();
                // 平台把详情壳换了键位时,这一句会返回「成功但零条」。不喊一声的话,
                // 用户看到的就只是「点了没反应»,排查得从他那头开始猜。
                if detail.tracks.is_empty() {
                    let which = match kind {
                        PlaylistKind::Owned => "自建",
                        PlaylistKind::Favorite => "收录",
                        PlaylistKind::Chart => "榜单",
                    };
                    let shown = if name.is_empty() {
                        "这份歌单"
                    } else {
                        name.as_str()
                    };
                    self.notice(
                        NoticeLevel::Warn,
                        format!("「{shown}」平台没有回曲目(档位:{which})"),
                    );
                }
                self.playlist_tracks = detail.tracks.clone();
                self.emit(Event::PlaylistDone {
                    id,
                    name,
                    subtitle: detail.playlist.description.clone(),
                    cover_url: detail.playlist.cover_url.clone(),
                    tracks: detail.tracks,
                });
                self.probe_favorites(ListKind::Playlist);
            }
            Err(e) => self.notice(NoticeLevel::Error, format!("歌单详情读取失败: {e}")),
        }
    }

    /// 拉一次发现页:音源给栏目 + 官方榜拼成一串。榜单不另起一栏,见 [`merge_charts`]。
    ///
    /// 榜单单独一枪是因为它来自另一个端点,而且它对这一页不是必需的:
    /// 拿不到只是排行榜少几张卡,不能因为榜挂了就把整页推荐报成读不出来。
    fn load_discover(&mut self) {
        let Some(src) = self.need_source() else {
            return;
        };
        let mut sections = match src.discover("", DISCOVER_PAGE) {
            Ok(page) => page.sections,
            Err(e) => {
                self.notice(NoticeLevel::Error, format!("发现页读取失败: {e}"));
                return;
            }
        };
        match src.charts("", PLAYLIST_PAGE) {
            Ok(page) => merge_charts(&mut sections, &page.items),
            Err(e) => self.notice(NoticeLevel::Warn, format!("官方榜读取失败,已略过: {e}")),
        }
        if sections.is_empty() {
            self.notice(NoticeLevel::Warn, "平台没有回任何一栏推荐");
            return;
        }
        self.discover = sections.clone();
        self.emit(Event::DiscoverDone { sections });
    }

    /// 点开发现页的一张卡。只看卡片自己带的档位来决定走哪一条读取,不看它来自哪一栏 ——
    /// 引擎不猜,界面就不必为每一种组合再写一条 if。
    fn open_discover(&mut self, section: usize, index: usize) {
        // 整栏先抄一份:后面要拿它起播,而起播需要 `&mut self`。
        let Some(found) = self.discover.get(section).cloned() else {
            self.notice(NoticeLevel::Warn, "这一栏已经不在了,回到发现页重新拉一次");
            return;
        };
        let Some(card) = found.cards.get(index).cloned() else {
            self.notice(
                NoticeLevel::Warn,
                "这一张卡片已经不在了,回到发现页重新拉一次",
            );
            return;
        };
        // 曲目档没有详情页:点的就是「从这一首开始播」,与搜索结果里一行一个意思。
        if found.kind == DiscoverKind::Tracks {
            let tracks: Vec<Track> = found.cards.iter().filter_map(|c| c.track.clone()).collect();
            let slots = self.ingest_all(&tracks);
            // 起播点按「目标那一格有没有入库成功」找,不能直接拿 `index` 当队列下标:
            // 有条目入库失败时两者就会错开,结果是播到别人那首歌上。
            let start = slots
                .iter()
                .enumerate()
                .skip(index)
                .find_map(|(ix, slot)| slot.is_some().then_some(ix))
                .unwrap_or(0);
            let name = card.title.clone();
            self.start_queue(slots.into_iter().flatten().collect(), start, &name);
            return;
        }
        // 未连接时先给一句人话。三条读取分支自己也会查,但那样就得等一次子进程报错才知道。
        if self.need_source().is_none() {
            return;
        }
        let r#ref = EntityRef {
            source: self.source_id.clone(),
            ..card.target
        };
        match r#ref.kind.as_str() {
            "album" => self.open_album(r#ref),
            "artist" => self.open_artist(r#ref),
            // 榜单与普通歌单共用一个档位,区别只在 `playlist_kind`:那一项由映射层钉好。
            _ => self.open_playlist(
                r#ref.id,
                r#ref.playlist_kind.unwrap_or(PlaylistKind::Favorite),
            ),
        }
    }

    /// 展开一张专辑。落回与歌单详情同一个事件:对界面来说都是「一页只读曲目」,
    /// 多发明一种事件就得为它多画一套页头。
    fn open_album(&mut self, r#ref: EntityRef) {
        let Some(src) = self.need_source() else {
            return;
        };
        let id = r#ref.id.clone();
        match src.album_detail(r#ref, "", DETAIL_PAGE) {
            Ok(detail) => {
                let name = detail.album.title.clone();
                if detail.tracks.is_empty() {
                    self.notice(NoticeLevel::Warn, format!("「{name}」平台没有回曲目"));
                }
                self.playlist_tracks = detail.tracks.clone();
                self.emit(Event::PlaylistDone {
                    id,
                    name,
                    subtitle: detail.subtitle,
                    cover_url: detail.album.cover_url,
                    tracks: detail.tracks,
                });
                self.probe_favorites(ListKind::Playlist);
            }
            Err(e) => self.notice(NoticeLevel::Error, format!("专辑详情读取失败: {e}")),
        }
    }

    /// 展开一位艺人。只拿代表作那一列:专辑那份界面现在没有位置放。
    fn open_artist(&mut self, r#ref: EntityRef) {
        let Some(src) = self.need_source() else {
            return;
        };
        let id = r#ref.id.clone();
        match src.artist_detail(r#ref, "", DETAIL_PAGE) {
            Ok(detail) => {
                let name = detail.artist.name.clone();
                if detail.tracks.is_empty() {
                    self.notice(NoticeLevel::Warn, format!("「{name}」平台没有回代表作"));
                }
                self.playlist_tracks = detail.tracks.clone();
                self.emit(Event::PlaylistDone {
                    id,
                    name,
                    subtitle: detail.subtitle,
                    cover_url: detail.artist.cover_url,
                    tracks: detail.tracks,
                });
                self.probe_favorites(ListKind::Playlist);
            }
            Err(e) => self.notice(NoticeLevel::Error, format!("艺人详情读取失败: {e}")),
        }
    }

    // -- 播放 ---------------------------------------------------------------

    /// 把一份列表变成可建队的录音 ID:搜索结果与歌单曲目要先入库(去重由曲库负责)。
    fn ids_for(&mut self, list: ListKind) -> Vec<RecordingId> {
        if list == ListKind::Favorites {
            return self.favorite_ids.clone();
        }
        // 自建歌单展开时就已从库里读出 ID,不再拿平台曲目反查。
        if list == ListKind::Owned {
            return self.owned_ids.clone();
        }
        // 最近播放也是本机已有的一行,拿曲目反查一次入库只是白写。
        if list == ListKind::History {
            return self.history_ids.clone();
        }
        let tracks = match list {
            ListKind::Playlist => self.playlist_tracks.clone(),
            _ => self.results.clone(),
        };
        self.ingest_all(&tracks).into_iter().flatten().collect()
    }

    /// 逐条入库,返回与输入等长的一份 ID 表(入库失败的那一格是 `None`)。
    ///
    /// 保留空位而不是直接丢掉:界面报回来的是「我点了这一行」,而行号是按屏幕上的
    /// 列表数的。丢了失败那一条,后面的行号就集体往回爬一位,点第 20 首会播第 19 首。
    fn ingest_all(&mut self, tracks: &[Track]) -> Vec<Option<RecordingId>> {
        let mut slots = Vec::with_capacity(tracks.len());
        let mut skipped = 0usize;
        for track in tracks {
            match self.player.ingest(track) {
                Ok(rid) => slots.push(Some(rid)),
                Err(_) => {
                    skipped += 1;
                    slots.push(None);
                }
            }
        }
        if skipped > 0 {
            self.notice(
                NoticeLevel::Warn,
                format!("{skipped} 条曲目无法入库,已跳过"),
            );
        }
        slots
    }

    fn play_from(&mut self, list: ListKind, index: usize) {
        let ids = self.ids_for(list);
        self.start_queue(ids, index, "这个列表");
    }

    /// 建队并从第 `index` 首起播。空列表先给一句人话 —— 点了没反应是最难查的错。
    fn start_queue(&mut self, ids: Vec<RecordingId>, index: usize, label: &str) {
        if ids.is_empty() {
            self.notice(NoticeLevel::Warn, format!("「{label}」里还没有可播的曲目"));
            return;
        }
        let start = index.min(ids.len() - 1);
        match self.player.play_queue(&ids, start) {
            Ok(()) => {
                self.audio_on = true;
                self.emit_playing();
            }
            Err(e) => self.play_failed(&e),
        }
        // 建队已发生,即使取流失败,队列也要给 UI。
        self.emit_queue();
    }

    /// 起播失败的分类:需要登录时不只刷新状态,还自己重走一次 PKCE(托管浏览器那条路
    /// 全程不用碰键盘),而不是把「去登录」这颗按钮丢给用户。
    fn report_play_error(&mut self, err: &PlayerError) {
        self.notice(NoticeLevel::Error, err.to_string());
        if matches!(err, PlayerError::NeedsLogin { .. }) {
            self.refresh_status();
            self.auto_login(AutoLogin::Expired);
        }
    }

    /// 用户亲手点下去的那一次起播没成。
    ///
    /// 报一句就停在原地是最坏的处理:播放条还挂着上一首,列表里另有几十首能听的,
    /// 而 `tick` 见不到在播的曲目就什么都不会做 —— 用户只能回列表重新挑。所以只要
    /// 失败的原因是「这一首坏了」,就把连败额度武装起来,交给下一跳心跳替用户往后试,
    /// 与自动切歌同一条路。其余的错往后试也不会变好,照实说一句就完。
    fn play_failed(&mut self, err: &PlayerError) {
        if !broken_track_error(err) {
            return self.report_play_error(err);
        }
        self.auto_skips = 1;
        self.notice(NoticeLevel::Warn, format!("这首放不出来,先跳下一首: {err}"));
    }

    fn toggle_play(&mut self) {
        if self.player.now_playing().is_none() {
            // 没有在播就从头起播队列,和用户在其它播放器里点播放键的预期一致。
            return self.resume_from_queue();
        }
        if self.audio_on {
            self.player.pause();
            self.audio_on = false;
            let secs = self.player.position_secs();
            self.emit(Event::Position { secs });
        } else {
            self.player.resume();
            self.audio_on = true;
        }
    }

    fn resume_from_queue(&mut self) {
        // 播放条上写着哪一首,按下播放键就该起播那一首。两者可能对不上:
        // 上次退出时正在别的列表里听,恢复回来的队列落点却是队首。以续播点为准,
        // 顺便让 `play_at` 把新落点落库,下次开机就一致了。
        let target = self.resume.and_then(|resume| {
            self.player
                .queue()
                .iter()
                .position(|entry| entry.recording_id == resume.recording_id)
        });
        let outcome = match target {
            Some(index) if self.player.current_index() != Some(index) => self.player.play_at(index),
            _ => self.player.play(),
        };
        match outcome {
            Ok(()) => {
                self.audio_on = true;
                self.emit_playing();
                self.seek_saved();
            }
            Err(e) => self.play_failed(&e),
        }
        self.emit_queue();
    }

    /// 起播成功后跳到上次那一秒。只在「待播的那首正好是现在起播的这首」时才跳 ——
    /// 把用户从他挑的歌里拽到别处的秒数,是一笔糊涂账。真的用上或真的作废了才取走,
    /// 起播没成功就留着,下一次按播放键还能接着那一秒。
    fn seek_saved(&mut self) {
        let Some(resume) = self.resume else {
            return;
        };
        let Some(rid) = self.player.now_playing().map(|np| np.recording_id) else {
            return;
        };
        self.resume = None;
        if rid != resume.recording_id {
            return;
        }
        self.player.seek(resume.secs);
        let secs = self.player.position_secs();
        self.saved_secs = secs.floor() as i64;
        self.emit(Event::Position { secs });
    }

    fn step(&mut self, forward: bool) {
        let outcome = if forward {
            self.player.next()
        } else {
            self.player.prev()
        };
        match outcome {
            Ok(()) => {
                // 顺序模式走到队尾的 next() 是「停止」而非「换一首」,按实际情况报。
                if self.player.now_playing().is_none() {
                    self.audio_on = false;
                    self.emit(Event::Stopped);
                } else {
                    self.audio_on = true;
                    self.emit_playing();
                }
            }
            Err(e) => self.report_play_error(&e),
        }
        self.emit_queue();
    }

    fn seek(&mut self, secs: f64) {
        let Some(rid) = self.player.now_playing().map(|np| np.recording_id) else {
            return;
        };
        let secs = if secs.is_finite() { secs.max(0.0) } else { 0.0 };
        self.player.seek(secs);
        let actual = self.player.position_secs();
        self.emit(Event::Position { secs: actual });
        // 拖动是一次明确的决定,不走节流:用户很可能跳完就把窗口关了。
        self.saved_secs = actual.floor() as i64;
        self.write_resume(Resume {
            recording_id: rid,
            secs: actual,
        });
    }

    /// 心跳:先收自动登录的回执,再落盘,再处理「播完自动切歌」,最后回显位置。
    fn tick(&mut self) {
        // 回执排在最前面:队列能不能接着放、登录卡能不能收起,全看这一句。
        self.collect_auto_login();
        // 心跳顺带盯一眼到期时刻:等播放撞上判死再谈,用户已经先听见了一段没声的空白。
        self.renew_before_it_bites();
        // 落盘排在切歌之前:没歌在播时用户照样会拧音量、换模式,那一次的改动不该拖到退出才写。
        self.persist();
        if self.player.now_playing().is_none() {
            // 一首都没起来,手上却还压着「往后试」的额度:那是手动起播撞上坏歌留下的账,
            // 见 [`Worker::play_failed`]。不补这一跳,播放条会一直挂着上一首直到永远。
            if self.auto_skips > 0 && self.player.queue_len() > 0 {
                self.recover_next();
            }
            return;
        }
        match self.player.poll_finished() {
            Ok(true) => {
                self.report_advance();
                return;
            }
            // 位置还在走,说明这一首确实放出来了:连败计数归零。
            Ok(false) => self.auto_skips = 0,
            Err(e) => {
                self.auto_skip(&e);
                return;
            }
        }
        // 解码器报的真实总长比快照晚到一步:起播那一刻手上只有平台那个数。
        self.republish_length();
        if self.audio_on {
            let secs = self.player.position_secs();
            self.emit(Event::Position { secs });
        }
    }

    /// 真实总长与快照里那一条对不上时补发一次快照。同一首只补一次:
    /// 解码器报过数就不再改口,反复重发只会让界面白重绘。
    fn republish_length(&mut self) {
        // 先把要比的两个数取出来,免得拿着 `self.player` 的借用去改 `self` 的另一个字段。
        let Some(np) = self.player.now_playing() else {
            return;
        };
        let (rid, meta) = (np.recording_id, np.duration_seconds);
        let Some(real) = self.player.duration_secs() else {
            return;
        };
        if self.length_fixed_for == Some(rid) {
            return;
        }
        // 两边本就对得上(或者只差一帧):没什么可补的。
        if meta.is_some_and(|held| (held - real).abs() < 1.0) {
            return;
        }
        self.length_fixed_for = Some(rid);
        self.emit_playing();
    }

    /// 切歌切完了该报什么。落在真能响的一首上就亮播放态;顺序模式走到队尾是「停下」
    /// 而不是「换一首」,播放条凭空清空,这一句得说。
    fn report_advance(&mut self) {
        self.auto_skips = 0;
        if self.player.now_playing().is_none() {
            self.notice(NoticeLevel::Info, "队列放到最后一首,已经停下了");
            self.audio_on = false;
            self.emit(Event::Stopped);
        } else {
            self.audio_on = true;
            self.emit_playing();
        }
        // 自动切歌后当前下标变了,抽屉里的高亮要跟上。
        self.emit_queue();
    }

    /// 队列里还有歌、手上却一首都没起来时的那一次「往后试一首」。
    /// 与自动切歌共用同一套计数与封顶,只是这一回连「刚放完的旧轨」都没有可依赖,
    /// 得由心跳主动推一把。
    fn recover_next(&mut self) {
        match self.player.next() {
            Ok(()) => self.report_advance(),
            Err(e) => self.auto_skip(&e),
        }
    }

    /// 播完自动切歌时那一首没放出来。**不能一键停车**:一次失败就把整条队列判死,
    /// 播放条静默清空,用户只能回列表重新挑 —— 而队列里通常还有一大半是能播的。
    ///
    /// 跳过去就行:`next()` 已经把落点挪到失败那首之后,而 `now_playing` 仍是刚放完的
    /// 旧轨、照样被判为「已放完」,于是下一跳心跳自然再往后试一首。连败到封顶才认输。
    fn auto_skip(&mut self, err: &PlayerError) {
        // 不是「这一首坏了」就没什么可跳的:继续往后试只会白刷网络。计数也得跟着清掉,
        // 否则心跳会拿着额度一直撞同一堵墙,toast 刷成一片。
        if !broken_track_error(err) {
            self.auto_skips = 0;
            self.report_play_error(err);
            self.player.stop();
            self.audio_on = false;
            self.emit(Event::Stopped);
            return;
        }
        self.auto_skips += 1;
        let message = err.to_string();
        eprintln!("自动切歌第 {} 次失败: {message}", self.auto_skips);
        if self.auto_skips < MAX_AUTO_SKIP {
            // 只在头一次点名:同一场故障刷八条 toast 只会盖住界面。
            if self.auto_skips == 1 {
                self.notice(
                    NoticeLevel::Warn,
                    format!("这首放不出来,先跳下一首: {message}"),
                );
            }
            return;
        }
        self.auto_skips = 0;
        self.notice(
            NoticeLevel::Error,
            format!("连着 {MAX_AUTO_SKIP} 首都放不出来,已停止播放: {message}"),
        );
        self.player.stop();
        self.audio_on = false;
        self.emit(Event::Stopped);
    }

    fn emit_playing(&self) {
        match self.snapshot() {
            Some(p) => self.emit(Event::Playing(Box::new(p))),
            None => self.emit(Event::Stopped),
        }
    }

    /// 在播快照。艺人、专辑取本地录音行(平台原名留在来源里),收藏态查本地表。
    fn snapshot(&self) -> Option<Playing> {
        let np = self.player.now_playing()?;
        let rid = np.recording_id;
        let recording = self.player.library().get_recording(rid).ok().flatten();
        let artists = recording
            .as_ref()
            .map(|rec| rec.artists.join(" / "))
            .unwrap_or_default();
        let album = recording
            .as_ref()
            .and_then(|rec| rec.album.clone())
            .unwrap_or_default();
        let lyrics = np
            .lyrics
            .as_ref()
            .map(|l| l.lines().to_vec())
            .unwrap_or_default();
        let favorite = self.player.is_favorite(rid).unwrap_or(false);
        Some(Playing {
            title: np.title.clone(),
            artists,
            album,
            source: np.source_id.clone(),
            track_id: np.platform_track_id.clone(),
            cover_url: np.cover_url.clone(),
            quality: np.quality.clone(),
            access: np.access,
            // 以解码器报出的真实总长为先:曲库那一条是平台说的,平台会说谎。
            duration_seconds: self.player.duration_secs(),
            lyrics,
            favorite,
            // 这份快照是「整张」的:连出声与否一起报,UI 不再拿「收到 Playing」当出声。
            // 否则取流失败那一支就正相反 —— 引擎知道没响,界面却亮着暂停图标。
            audio_on: self.audio_on,
        })
    }

    /// 当前队列 → UI 快照。艺人是库里拼好的一行;来源取该录音的首个平台来源。
    /// 时长也顺带从那个来源拿:录音行是去重后的公共信息,早先入库时平台还没报时长,
    /// 那一列就永远空着 —— 只靠它会整列时长全报 `--:--`,而来源行每次搜索都会被刷新。
    fn queue_snapshot(&self) -> QueueSnapshot {
        let items = self
            .player
            .queue()
            .iter()
            .map(|entry| {
                let first = self
                    .player
                    .library()
                    .sources_of(entry.recording_id)
                    .ok()
                    .and_then(|refs| refs.into_iter().next());
                let source = first
                    .as_ref()
                    .map(|src| src.source.clone())
                    .unwrap_or_default();
                QueueItem {
                    id: entry.recording_id,
                    title: entry.title.clone(),
                    artists: if entry.artists.is_empty() {
                        "未知艺人".to_string()
                    } else {
                        entry.artists.join(" / ")
                    },
                    source,
                    cover_url: entry.cover_url.clone(),
                    duration_seconds: entry
                        .duration_seconds
                        .or_else(|| first.as_ref().and_then(|src| src.duration_seconds)),
                }
            })
            .collect();
        QueueSnapshot {
            items,
            current: self.player.current_index(),
        }
    }

    fn emit_queue(&self) {
        self.emit(Event::Queue(self.queue_snapshot()));
    }

    /// 抽屉里点某一首。越界只警告,不动当下在播的那首。
    fn play_queue_index(&mut self, index: usize) {
        match self.player.play_at(index) {
            Ok(()) => {
                self.audio_on = true;
                self.emit_playing();
            }
            Err(e) => self.play_failed(&e),
        }
        self.emit_queue();
    }

    /// 删一首。删的是在播曲目时,按播放器给出的落点续播;空队列则停下来。
    fn remove_from_queue(&mut self, index: usize) {
        match self.player.remove_at(index) {
            Ok(true) => {
                if self.player.queue_len() == 0 {
                    self.audio_on = false;
                    self.emit(Event::Stopped);
                } else {
                    match self.player.play_current() {
                        Ok(()) => {
                            self.audio_on = true;
                            self.emit_playing();
                        }
                        Err(e) => {
                            self.audio_on = false;
                            self.play_failed(&e);
                            // 落点取流失败也算「没在播了」,别让界面继续亮着播放态。
                            self.emit_playing();
                        }
                    }
                }
            }
            Ok(false) => {}
            Err(e) => self.report_play_error(&e),
        }
        self.emit_queue();
    }

    fn clear_queue(&mut self) {
        match self.player.clear_queue() {
            Ok(()) => {
                self.audio_on = false;
                self.emit(Event::Stopped);
                self.emit_queue();
            }
            Err(e) => self.report_play_error(&e),
        }
    }

    /// 追加到队尾。刻意不碰 `audio_on`:排进去只是「等着」,在播的那首一句台词都不改,
    /// 只把队列重报一次,抽屉里当场就能看到多出来的一行。
    fn enqueue_one(&mut self, list: ListKind, index: usize) {
        let Some(track) = self.track_at(list, index) else {
            self.notice(NoticeLevel::Warn, "这一行已经不在列表里了");
            return;
        };
        let rid = match self.player.ingest(&track) {
            Ok(rid) => rid,
            Err(e) => {
                self.notice(NoticeLevel::Error, format!("曲目入库失败: {e}"));
                return;
            }
        };
        if let Err(e) = self.player.enqueue(rid) {
            self.notice(NoticeLevel::Error, format!("加入队列失败: {e}"));
            return;
        }
        self.notice(NoticeLevel::Info, format!("已加入队列:{}", track.title));
        self.emit_queue();
    }

    // -- 播放模式 -----------------------------------------------------------

    /// 播放模式往下一档。界面只说「切」,切到哪一档由 [`PlayMode::next`] 定。
    /// 只发一条命令、只改一个单值,所以不会出现「随机和循环同时亮」那种界面画不出来的状态。
    fn cycle_mode(&mut self) {
        let next = self.ui_mode().next();
        // 切到随机时播放器会顺手重洗一轮;切回顺序则不洗,把剩下的按原序放完。
        self.player.set_mode(to_player_mode(next));
        self.dirty_prefs = true;
        self.emit(Event::PlayMode(next));
        self.notice(NoticeLevel::Info, format!("播放模式:{}", next.label()));
    }

    /// 把播放器内部的模式报成界面那一档。内核与界面四档一一对应,不再把单曲循环挤成列表循环:
    /// 两者对听的人来说是两件事 —— 一个是整张专辑连着放,一个是咬着这一首不放。
    fn ui_mode(&self) -> PlayMode {
        match self.player.mode() {
            PlayerMode::Shuffle => PlayMode::Shuffle,
            PlayerMode::ListLoop => PlayMode::ListLoop,
            PlayerMode::OneLoop => PlayMode::OneLoop,
            PlayerMode::Sequential => PlayMode::Sequential,
        }
    }

    /// 开机时主动报一次:界面得知道现在旋钮停在哪儿,不能等用户按了才有值。
    fn emit_mode(&self) {
        let mode = self.ui_mode();
        self.emit(Event::PlayMode(mode));
    }

    // -- 音质 ---------------------------------------------------------------

    /// 换一档想听的音质。只改偏好,手上这一首不动:内核每次起播都会重新解析地址,
    /// 所以新档位从下一首开始生效 —— 为换个码率把正在听的位置弄丢不值得。
    fn cycle_quality(&mut self) {
        let next = self.ui_quality().next();
        self.player.set_quality(next.token());
        self.dirty_prefs = true;
        self.emit(Event::Quality(next));
        self.notice(
            NoticeLevel::Info,
            format!("音质:{}(从下一首生效)", next.label()),
        );
    }

    /// 当前偏好。内核存的是字符串,这里收成一个档位;认不出的当标准处理。
    fn ui_quality(&self) -> Quality {
        Quality::from_token(self.player.quality())
    }

    fn emit_quality(&self) {
        let quality = self.ui_quality();
        self.emit(Event::Quality(quality));
    }

    /// 开机把三样偏好一并报给界面:滑块、模式键、音质胶囊都得在第一次画面上就是对的,
    /// 而不是各自那一份默认值。
    fn emit_prefs(&self) {
        self.emit(Event::Volume(self.player.volume()));
        self.emit_mode();
        self.emit_quality();
    }

    // -- 会话落盘 ---------------------------------------------------------

    /// 上次听到哪一秒,开机就把它摆到播放条上。刻意不出声:一打开窗口就响是打扰,
    /// 而且用户这一次可能根本不想听那一首。
    ///
    /// 顺序有讲究:`Playing` 会把界面那份进度归零,所以必须在前,`Position` 在后。
    fn emit_resume(&mut self) {
        let Some(resume) = self.resume else {
            return;
        };
        // 队列恢复后那一首已经不在了(被移出曲库,或上次退在别的列表里):没什么可续的。
        let queued = self
            .player
            .queue()
            .iter()
            .any(|entry| entry.recording_id == resume.recording_id);
        if !queued {
            self.resume = None;
            return;
        }
        let Some(playing) = self.pending_playing(resume.recording_id) else {
            self.resume = None;
            return;
        };
        self.emit(Event::Playing(Box::new(playing)));
        self.emit(Event::Position { secs: resume.secs });
    }

    /// 待播那一条的快照。此刻播放器里没有 `NowPlaying`,取流都还没发生,所以
    /// `access` 只能说「还不知道」,歌词也只能空着 —— 真按下播放键,起播成功的那一份
    /// 会整张盖掉它。
    fn pending_playing(&self, rid: RecordingId) -> Option<Playing> {
        let entry = self
            .player
            .queue()
            .iter()
            .find(|item| item.recording_id == rid)?;
        let recording = self.player.library().get_recording(rid).ok().flatten();
        let source = self
            .player
            .library()
            .sources_of(rid)
            .ok()
            .and_then(|list| list.into_iter().next());
        // 艺人不记在会话里,每次从库里拼:队列那一行本来就带着它,没必要再存一份会过时的。
        let artists = if entry.artists.is_empty() {
            recording
                .as_ref()
                .map(|rec| rec.artists.join(" / "))
                .unwrap_or_default()
        } else {
            entry.artists.join(" / ")
        };
        Some(Playing {
            title: entry.title.clone(),
            artists,
            album: recording
                .as_ref()
                .and_then(|rec| rec.album.clone())
                .unwrap_or_default(),
            source: source
                .as_ref()
                .map(|src| src.source.clone())
                .unwrap_or_default(),
            track_id: source
                .as_ref()
                .map(|src| src.platform_track_id.clone())
                .unwrap_or_default(),
            cover_url: entry.cover_url.clone(),
            quality: self.player.quality().to_string(),
            access: Access::Unknown,
            duration_seconds: entry.duration_seconds,
            lyrics: Vec::new(),
            favorite: self.player.is_favorite(rid).unwrap_or(false),
            // 待播就是待播:开机那一首还没取流、还没出声,按钮得指着「按下去才响」。
            audio_on: false,
        })
    }

    /// 落盘一次:偏好了就写三项,位置则只在走出节流窗时才写。
    /// 挂在心跳与退出两处,于是每次写库前面最多攒着半秒的改动。
    fn persist(&mut self) {
        if self.dirty_prefs {
            self.flush_prefs();
        }
        let Some(rid) = self.player.now_playing().map(|np| np.recording_id) else {
            return;
        };
        // 暂停时位置根本不动,再写一遍也是同一个数。
        if !self.audio_on {
            return;
        }
        let secs = self.player.position_secs().floor() as i64;
        if (secs - self.saved_secs).abs() < RESUME_SAVE_STEP {
            return;
        }
        self.saved_secs = secs;
        self.write_resume(Resume {
            recording_id: rid,
            secs: secs as f64,
        });
    }

    /// 把三项偏好写回库。失败不吭声:界面已经按新值画上了,为一次写盘的毛病去回滚
    /// 用户的设置反而更骗人。
    fn flush_prefs(&mut self) {
        self.dirty_prefs = false;
        let library = self.player.library();
        let _ = library.set_pref(KEY_VOLUME, &format_volume(self.player.volume()));
        let _ = library.set_pref(KEY_MODE, self.ui_mode().token());
        let _ = library.set_pref(KEY_QUALITY, self.ui_quality().token());
    }

    /// 写位置。存的就是「录音 ID + 秒」两个数,队列本身仍归内核管。
    fn write_resume(&self, resume: Resume) {
        let _ = self.player.library().set_pref(KEY_RESUME, &resume.encode());
    }

    // -- 收藏 ---------------------------------------------------------------

    fn toggle_favorite(&mut self) {
        match self.player.favorite_current() {
            Ok(Some(on)) => self.emit(Event::FavoriteToggled(on)),
            Ok(None) => self.notice(NoticeLevel::Warn, "没有在播的曲目,收藏不了"),
            Err(e) => self.notice(NoticeLevel::Error, format!("收藏失败: {e}")),
        }
    }

    /// 收藏 / 取消收藏列表里的某一行(不限于在播那首)。
    ///
    /// 心形点下去必须当场变,所以先回一条 [`Event::FavoriteFlag`];点到的正好是在播那首时
    /// 再补一条 [`Event::FavoriteToggled`] —— 播放条上那颗心是另一份状态,不补就会慢一拍。
    fn toggle_favorite_track(&mut self, list: ListKind, index: usize) {
        let Some(track) = self.track_at(list, index) else {
            self.notice(NoticeLevel::Warn, "这一行已经不在列表里了");
            return;
        };
        let key = favorite_key(&track);
        let rid = match self.player.ingest(&track) {
            Ok(rid) => rid,
            Err(e) => {
                self.notice(NoticeLevel::Error, format!("曲目入库失败: {e}"));
                return;
            }
        };
        let on = match self.player.toggle_favorite(rid) {
            Ok(on) => on,
            Err(e) => {
                self.notice(NoticeLevel::Error, format!("收藏失败: {e}"));
                return;
            }
        };
        self.emit(Event::FavoriteFlag { key, favorite: on });
        if self.player.now_playing().map(|np| np.recording_id) == Some(rid) {
            self.emit(Event::FavoriteToggled(on));
        }
        // 取消收藏的那一行会当场从收藏页消失:列表与 ID 都得跟着瘦一圈,再整列重报一次。
        if list == ListKind::Favorites && !on {
            self.favorites.remove(index);
            self.favorite_ids.retain(|id| *id != rid);
            let tracks = self.favorites.clone();
            self.emit(Event::FavoritesDone { tracks });
            self.probe_favorites(ListKind::Favorites);
        }
        let verb = if on { "已收藏" } else { "已取消收藏" };
        self.notice(NoticeLevel::Info, format!("{verb}:{}", track.title));
    }

    /// 快照导入 → 末页提交 → 把结果标成本地收藏 → 重读收藏列表。
    ///
    /// 中途任何一页出错都不提交,库保持原样(协议 §8 的快照语义)。
    fn import_favorites(&mut self) {
        let Some(src) = self.need_source() else {
            return;
        };
        let run_id = next_run_id();
        let collection = CollectionRef {
            kind: CollectionKind::Favorites,
            id: None,
            playlist_kind: None,
        };
        let mut importer = Importer::new(
            self.player.library(),
            run_id.clone(),
            self.source_id.clone(),
            collection.clone(),
        );
        let mut cursor = String::new();
        let mut pages = 0usize;
        loop {
            let params = ImportParams {
                collection: collection.clone(),
                run_id: run_id.clone(),
                cursor: cursor.clone(),
                limit: IMPORT_PAGE,
            };
            let page = match src.import(params) {
                Ok(page) => page,
                Err(e) => {
                    self.notice(NoticeLevel::Error, format!("导入失败: {e}"));
                    return;
                }
            };
            let next = page.next_cursor.clone();
            let finished = next.is_empty();
            if let Err(e) = importer.push_page(&page) {
                self.notice(NoticeLevel::Error, format!("导入中断: {e}"));
                return;
            }
            pages += 1;
            if finished {
                break;
            }
            if pages >= MAX_IMPORT_PAGES {
                self.notice(
                    NoticeLevel::Error,
                    format!("收藏分页超过 {MAX_IMPORT_PAGES} 页,已中止且未提交"),
                );
                return;
            }
            cursor = next;
        }
        let remote_deleted = importer.remote_deleted();
        let (stats, ids) = match importer.commit() {
            Ok(done) => done,
            Err(e) => {
                self.notice(NoticeLevel::Error, format!("导入提交失败: {e}"));
                return;
            }
        };
        // 快照就是「平台侧的收藏」,所以逐条补标;已是收藏的不重复动。
        let mut marked = 0usize;
        for rid in &ids {
            if !self.player.is_favorite(*rid).unwrap_or(false)
                && self.player.toggle_favorite(*rid).unwrap_or(false)
            {
                marked += 1;
            }
        }
        self.emit(Event::ImportDone {
            created: stats.created,
            updated: stats.updated,
            total: stats.total,
            remote_deleted,
        });
        if marked > 0 {
            self.notice(NoticeLevel::Info, format!("新增 {marked} 条本地收藏"));
        }
        self.reload_favorites();
    }

    fn reload_favorites(&mut self) {
        let recs = match self.player.library().list_favorites() {
            Ok(recs) => recs,
            Err(e) => {
                self.notice(NoticeLevel::Error, format!("本地收藏读取失败: {e}"));
                return;
            }
        };
        let mut ids = Vec::with_capacity(recs.len());
        let mut tracks = Vec::with_capacity(recs.len());
        for rec in &recs {
            ids.push(rec.id);
            if let Some(track) = self.track_of(rec) {
                tracks.push(track);
            }
        }
        self.favorite_ids = ids;
        self.favorites = tracks.clone();
        self.emit(Event::FavoritesDone { tracks });
        self.probe_favorites(ListKind::Favorites);
    }

    /// 最近播放:库里读出录音行,再给每一行配一条能起播的平台曲目。
    /// 拿不到来源的行(那些从没进过 source_ref 的旧数据)直接跳过 ——
    /// 画一行点不开的歌,不如让那一行没出现过。
    fn reload_history(&mut self) {
        let entries = match self.player.library().list_history(HISTORY_CAP) {
            Ok(entries) => entries,
            Err(e) => {
                self.notice(NoticeLevel::Error, format!("最近播放读取失败: {e}"));
                return;
            }
        };
        let mut ids = Vec::with_capacity(entries.len());
        let mut items = Vec::with_capacity(entries.len());
        for entry in &entries {
            if let Some(track) = self.track_of(&entry.recording) {
                ids.push(entry.recording.id);
                items.push(HistoryItem {
                    track,
                    played_at: entry.played_at,
                });
            }
        }
        self.history_ids = ids;
        self.history = items.clone();
        self.emit(Event::HistoryDone { items });
        self.probe_favorites(ListKind::History);
    }

    /// 清空最近播放。只抹本机那一张名单,库里那一行、平台那一首都不动。
    fn clear_history(&mut self) {
        match self.player.library().clear_history() {
            Ok(0) => self.notice(NoticeLevel::Info, "最近播放本来就是空的"),
            Ok(n) => {
                self.history.clear();
                self.history_ids.clear();
                self.emit(Event::HistoryDone { items: Vec::new() });
                self.notice(NoticeLevel::Info, format!("已清空最近播放,清掉 {n} 条"));
            }
            Err(e) => self.notice(NoticeLevel::Error, format!("最近播放清不掉: {e}")),
        }
    }

    /// 本地录音行 + 首个平台来源 → 一条可起播的 Track(起播要靠平台 ID)。
    fn track_of(&self, rec: &Recording) -> Option<Track> {
        let sources = self.player.library().sources_of(rec.id).ok()?;
        let src = sources.first()?;
        Some(Track {
            // 库里那行来源为空是旧数据(宿主开始改写 source 之前入库的),
            // 空着画出来就是一个「?」,拿当前连的这一个顶上。
            source: if src.source.trim().is_empty() {
                self.source_id.clone()
            } else {
                src.source.clone()
            },
            id: src.platform_track_id.clone(),
            title: rec.title.clone(),
            artists: src.raw_artists.clone(),
            album: None,
            cover_url: rec.cover_url.clone(),
            duration_seconds: rec.duration_seconds,
            version: rec.version.clone(),
        })
    }

    /// 按列取下标那一行。引擎留着三份列表快照,UI 只回传「点第几首」,所以越界是真有可能
    /// 发生的(列表刚被一次新搜索换掉),交回调用方给一句人话。
    fn track_at(&self, list: ListKind, index: usize) -> Option<Track> {
        let tracks = match list {
            ListKind::Results => &self.results,
            ListKind::Playlist => &self.playlist_tracks,
            ListKind::Favorites => &self.favorites,
            ListKind::Owned => &self.owned_tracks,
            // 历史那一列存的是「曲目 + 什么时候播的」,取行时剥掉外层那层壳就行,
            // 不值得为它先拷一份 `Vec<Track>` 出来。
            ListKind::History => return self.history.get(index).map(|item| item.track.clone()),
        };
        tracks.get(index).cloned()
    }

    /// 报一列里哪些行已经是收藏。整份发、不做增量:界面只认「在这份里 = 已点亮」,
    /// 于是任何一次重读列表都能把心形的状态一次性纠正过来。
    fn probe_favorites(&self, list: ListKind) {
        let keys = match list {
            // 收藏页整列都是收藏,不必再逐行问一遍库。
            ListKind::Favorites => self.favorites.iter().map(favorite_key).collect(),
            // 历史那一列的曲目就在手上,逐行问库与收藏页同构,只是不能假亮。
            ListKind::History => self
                .history
                .iter()
                .filter(|item| self.is_favorited(&item.track))
                .map(|item| favorite_key(&item.track))
                .collect(),
            other => {
                let tracks = match other {
                    ListKind::Playlist => &self.playlist_tracks,
                    ListKind::Owned => &self.owned_tracks,
                    _ => &self.results,
                };
                tracks
                    .iter()
                    .filter(|track| self.is_favorited(track))
                    .map(favorite_key)
                    .collect()
            }
        };
        self.emit(Event::FavoriteFlags { list, keys });
    }

    /// 一行曲目是否已收藏。本地库还查不到这行(从没入过库)就算未收藏,不当错误报。
    fn is_favorited(&self, track: &Track) -> bool {
        let Ok(Some(rid)) = self
            .player
            .library()
            .recording_for_source(&track.source, &track.id)
        else {
            return false;
        };
        self.player.is_favorite(rid).unwrap_or(false)
    }

    // -- 自建歌单 ---------------------------------------------------------

    /// 列出库里的歌单并算好张数。只读本机库,不碰插件 —— 未登录、离线都得有东西可看。
    /// 非自建的行按 kind 过滤掉,免得将来有了平台镜像就混进这张名单里。
    fn load_owned_playlists(&mut self) {
        let list = match self.player.library().list_playlists() {
            Ok(list) => list,
            Err(e) => {
                self.notice(NoticeLevel::Error, format!("歌单读取失败: {e}"));
                return;
            }
        };
        let mut items: Vec<OwnedPlaylist> = Vec::new();
        for meta in list.into_iter().filter(|pl| pl.kind == PlaylistKind::Owned) {
            let count = self
                .player
                .library()
                .playlist_recording_ids(meta.id)
                .map(|ids| ids.len())
                .unwrap_or(0);
            items.push(OwnedPlaylist {
                id: meta.id,
                name: meta.name,
                count,
            });
        }
        self.emit(Event::OwnedPlaylists { items });
    }

    /// 改过歌单之后把它推回界面:名单重发一次(张数变了),展开中的那张重读一次。
    /// 与其在引擎里手工补上刚加的那一行,不如回库读 —— 顺序、去重、缺行
    /// 都由库说了算,界面拿到的永远是真相而不是「以为的增量」。
    fn refresh_owned(&mut self, id: i64) {
        self.load_owned_playlists();
        if self.owned_id == Some(id) {
            self.open_owned(id);
        }
    }

    /// 收起展开中的那一张。两组字段一起清,不留一份「上一张的曲目」在引擎里 ——
    /// 留在里面的下场是:下次进这一页先闪一屏旧列表,看上去像卡片没点开。
    fn close_playlist(&mut self) {
        self.playlist_tracks.clear();
        self.owned_id = None;
        self.owned_name.clear();
        self.owned_ids.clear();
        self.owned_tracks.clear();
        self.emit(Event::PlaylistClosed);
    }

    /// 新建一张空歌单。不强迫建立时就挑一首:先有名字、再往里加更顺手,
    /// 库里也允许空单存在,否则用户连「先把坑挖好」都做不到。
    fn create_playlist(&mut self, name: String) {
        self.new_playlist(&name, None);
    }

    /// 建一张新歌单,顺手把某列那一行收进去。选单里点「新建歌单」走的是这一条:
    /// 用户想的是「把这首放进一个新单」,不该拆成两次点击。
    fn create_with_track(&mut self, name: String, list: ListKind, index: usize) {
        self.new_playlist(&name, Some((list, index)));
    }

    /// 建单、刷名单、可选地收一首、再展开 —— 两条建单命令的公共段。
    /// 名字空着或者库报错就只说一句:调用方拿到手能做的也只有提示用户。
    fn new_playlist(&mut self, raw: &str, row: Option<(ListKind, usize)>) {
        let name = raw.trim().to_string();
        if name.is_empty() {
            self.notice(NoticeLevel::Warn, "歌单名不能是空的");
            return;
        }
        match self
            .player
            .library()
            .create_playlist(&name, PlaylistKind::Owned)
        {
            Ok(id) => {
                self.notice(NoticeLevel::Info, format!("已新建歌单「{name}」"));
                // 建完就展开它:新名字当场能在页头上看到,下一步往哪儿加也一目了然。
                self.load_owned_playlists();
                if let Some((list, index)) = row {
                    // 单子已经建成了,这一首挂不上去也只是少一首,不必把整张单回滚掉。
                    if let Some(track) = self.track_at(list, index) {
                        self.add_track(id, &track);
                    }
                }
                self.open_owned(id);
            }
            Err(e) => self.notice(NoticeLevel::Error, format!("新建歌单失败: {e}")),
        }
    }

    fn rename_playlist(&mut self, id: i64, name: String) {
        let name = name.trim().to_string();
        if name.is_empty() {
            self.notice(NoticeLevel::Warn, "歌单名不能是空的");
            return;
        }
        match self.player.library().rename_playlist(id, &name) {
            Ok(()) => {
                self.notice(NoticeLevel::Info, format!("歌单已改名为「{name}」"));
                self.refresh_owned(id);
            }
            Err(e) => self.notice(NoticeLevel::Error, format!("改名失败: {e}")),
        }
    }

    /// 删一张歌单。只删掉名单本身:里面那些歌作为录音行仍然留在库里,
    /// 收藏过的也还在收藏里 —— 删歌单不该连带把别人收录的东西搞没了。
    fn delete_playlist(&mut self, id: i64) {
        match self.player.library().delete_playlist(id) {
            Ok(()) => {
                if self.owned_id == Some(id) {
                    self.owned_id = None;
                    self.owned_name.clear();
                    self.owned_ids.clear();
                    self.owned_tracks.clear();
                }
                self.notice(NoticeLevel::Info, "歌单已删除,里面的曲目还在库里");
                self.load_owned_playlists();
            }
            Err(e) => self.notice(NoticeLevel::Error, format!("删除失败: {e}")),
        }
    }

    /// 展开一张歌单:元信息、曲目 ID、平台曲目三份一起读,当成「当前这一列」。
    fn open_owned(&mut self, id: i64) {
        let meta = match self.player.library().get_playlist(id) {
            Ok(Some(meta)) => meta,
            Ok(None) => {
                self.notice(NoticeLevel::Warn, "这张歌单已经不在了");
                self.owned_id = None;
                self.owned_name.clear();
                self.owned_ids.clear();
                self.owned_tracks.clear();
                self.load_owned_playlists();
                return;
            }
            Err(e) => {
                self.notice(NoticeLevel::Error, format!("歌单读取失败: {e}"));
                return;
            }
        };
        let ids = match self.player.library().playlist_recording_ids(id) {
            Ok(ids) => ids,
            Err(e) => {
                self.notice(NoticeLevel::Error, format!("歌单曲目读取失败: {e}"));
                return;
            }
        };
        let tracks = self.tracks_of(&ids);
        self.owned_id = Some(id);
        self.owned_name = meta.name.clone();
        self.owned_ids = ids;
        self.owned_tracks = tracks.clone();
        self.emit(Event::OwnedPlaylistDone {
            id,
            name: meta.name,
            tracks,
        });
        self.probe_favorites(ListKind::Owned);
    }

    /// 录音 ID → 可起播的平台曲目。库里少了一行(单曲被删)不能把整张歌单锁死,
    /// 所以读不出的就跳过;两边下标因此会错开 —— 只有已故行会错,而它们本来就不该出现。
    fn tracks_of(&self, ids: &[RecordingId]) -> Vec<Track> {
        ids.iter()
            .filter_map(|&rid| {
                self.player
                    .library()
                    .get_recording(rid)
                    .ok()
                    .flatten()
                    .and_then(|rec| self.track_of(&rec))
            })
            .collect()
    }

    /// 把某列那一行收进指定歌单。
    fn add_to_playlist(&mut self, playlist: i64, list: ListKind, index: usize) {
        let Some(track) = self.track_at(list, index) else {
            self.notice(NoticeLevel::Warn, "这一行已经不在列表里了");
            return;
        };
        self.add_track(playlist, &track);
        // 改过就回库重读这一列:顺序、去重、缺行都由库说了算,界面拿到的永远是真相。
        self.refresh_owned(playlist);
    }

    /// 把一首挂到歌单上。先入库再建关系:歌单表只引用 recording.id,
    /// 刚搜出来还没落地的行根本挂不上去。失败只说一句 —— 调用方看得见的是提示,
    /// 不是一个还得再判一次的结果。
    fn add_track(&mut self, playlist: i64, track: &Track) {
        let rid = match self.player.ingest(track) {
            Ok(rid) => rid,
            Err(e) => {
                self.notice(NoticeLevel::Error, format!("曲目入库失败: {e}"));
                return;
            }
        };
        if let Err(e) = self.player.library().add_to_playlist(playlist, rid, None) {
            self.notice(NoticeLevel::Error, format!("加入歌单失败: {e}"));
            return;
        }
        self.notice(NoticeLevel::Info, format!("已加入歌单:{}", track.title));
    }

    /// 按位置移出一首。只断歌单与录音行的关系,曲目本身还在库里。
    fn remove_from_playlist(&mut self, playlist: i64, position: usize) {
        match self
            .player
            .library()
            .remove_from_playlist(playlist, position)
        {
            Ok(_) => {
                self.refresh_owned(playlist);
                self.notice(NoticeLevel::Info, "已从歌单移出");
            }
            Err(e) => self.notice(NoticeLevel::Error, format!("移出失败: {e}")),
        }
    }

    // -- 账号 ---------------------------------------------------------------

    fn login(&mut self) {
        let Some(src) = self.need_source() else {
            return;
        };
        // 自动那场还没收场时不再开第二场:回调只有一个,后到的凭据会把前一份顶掉。
        if self.login_reply.is_some() {
            return self.notice(
                NoticeLevel::Info,
                "已经在等你完成登录了,先把当前这个窗口走完",
            );
        }
        let desc = src.descriptor();
        let kind = desc
            .capabilities
            .login_kinds
            .first()
            .cloned()
            .unwrap_or_else(|| "webview".to_string());
        self.notice(
            NoticeLevel::Info,
            format!("正在打开登录窗口({kind}),请完成授权"),
        );
        // 手动这一场人在等窗口,所以 silent 递假:无头那一轮万一谈不下来还要多耗十几秒。
        let outcome = src.auth_login(&kind, false);
        let (succeeded, message) = match outcome {
            Ok(r) => {
                self.publish_auth(r.status.clone());
                (r.succeeded, login_message(&r))
            }
            Err(e) => {
                self.refresh_status();
                (false, format!("登录失败: {e}"))
            }
        };
        // 无论成败都收起登录卡:插件已经把窗口让出来了,留着只会误导。
        self.emit(Event::LoginDone { succeeded });
        self.notice(
            if succeeded {
                NoticeLevel::Info
            } else {
                NoticeLevel::Error
            },
            message,
        );
    }

    /// 凭据被平台判死、或者眼看就要到期时,引擎自己再去谈一次登录。
    ///
    /// 另起线程而不是像手动那条一样直接调 `auth_login`:那一枪最长挂满 `LOGIN_WAIT`(300 秒),
    /// 压在主循环上等于三分钟里搜索、暂停、切歌全点不动。结果写进回执箱,由下一次心跳收。
    fn auto_login(&mut self, why: AutoLogin) {
        // 已经有人在谈了:同时开两个授权窗口只会让用户不知道该扫哪一个。
        if self.login_reply.is_some() {
            return;
        }
        if self
            .auto_login_at
            .is_some_and(|at| at.elapsed() < AUTO_LOGIN_COOLDOWN)
        {
            return;
        }
        let Some(src) = self.source.clone() else {
            return;
        };
        // 音源不受理登录(纯离线桩那一类)时,开了也只会白弹一个窗口。
        let Some(kind) = src.descriptor().capabilities.login_kinds.first().cloned() else {
            return;
        };
        let reply = Arc::new(Mutex::new(None));
        self.login_reply = Some(reply.clone());
        self.auto_login_at = Some(Instant::now());
        self.notice(
            NoticeLevel::Info,
            match why {
                AutoLogin::Expired => {
                    format!("登录失效了,正在自动静默续期({kind}),谈不成会弹授权窗口,完成后接着放")
                }
                AutoLogin::Preemptive => format!(
                    "登录快到期,正在自动静默续期({kind}),浏览器里还留着登录态,通常不用你动手"
                ),
            },
        );
        let tx = self.tx.clone();
        let spawned = std::thread::Builder::new()
            .name("mingsi-auto-login".to_string())
            .spawn(move || {
                let report = LoginReport {
                    reply,
                    handed: false,
                };
                // 自动这一场用户不在场:递 silent 真,宿主才会先去碰那个不建窗口的浏览器。
                let outcome = src.auth_login(&kind, true);
                let (succeeded, message, expires_at) = match &outcome {
                    Ok(r) => {
                        // 登录态直接用插件刚返回的这一份,再问一次 `auth_status` 只是多一趟往返。
                        let _ = tx.send(Event::Auth(r.status.clone()));
                        (r.succeeded, login_message(r), r.status.expires_at.clone())
                    }
                    Err(e) => (false, e.to_string(), None),
                };
                report.finish(succeeded, message, expires_at);
            });
        // 线程起不来就当场认失败:回执箱得立刻摘掉,否则永远收不到货。
        if spawned.is_err() {
            self.login_reply = None;
            self.notice(NoticeLevel::Warn, "自动重新登录没跑起来,可在账号页手动登录");
        }
    }

    /// 收一次自动登录的回执。还没谈完就一句都不说,界面继续顶着旧的登录卡。
    fn collect_auto_login(&mut self) {
        let taken = match &self.login_reply {
            Some(reply) => reply_slot(reply).take(),
            None => return,
        };
        let Some(outcome) = taken else {
            return;
        };
        self.login_reply = None;
        self.finish_auto_login(outcome.succeeded, outcome.message, outcome.expires_at);
    }

    /// 自动登录那一场收场:收起登录卡,票换回来了就把队列推回去。
    fn finish_auto_login(&mut self, succeeded: bool, message: String, expires_at: Option<String>) {
        // 新票的到期时刻得当场记下:不记就还是拿旧的那个数字判定「快到期」,十分钟后白弹一次。
        self.auth_expires_at = expiry_secs(expires_at.as_deref());
        // 与手动那一条同一个说法:窗口已经让出来了,登录卡就该收起。
        self.emit(Event::LoginDone { succeeded });
        if !succeeded {
            self.refresh_status();
            return self.notice(
                NoticeLevel::Warn,
                format!("自动重新登录没成功,可在账号页手动登录: {message}"),
            );
        }
        self.notice(NoticeLevel::Info, format!("已自动重新登录,{message}"));
        // 票换回来了由引擎把队列推回去,不该再让用户按一下播放键。
        if self.player.now_playing().is_none() && !self.player.queue().is_empty() {
            self.resume_from_queue();
        }
    }

    /// 票快到期而歌正在放:提前一趟把窗口弹在用户还没听见沉默之前。
    ///
    /// 只在真的出声时提前谈——挂着不播的时候弹浏览器纯属打扰,而那张票反正还没用上。
    /// 时刻未知(读不出、没登录、已经过去了)也不动:宁可等播放撞上判死由
    /// [`Worker::report_play_error`] 兜底,也不要凭一个猜出来的数字去开窗口。
    /// 该不该真的弹、隔多久能再弹,全在 [`Worker::auto_login`] 那几道闸里。
    fn renew_before_it_bites(&mut self) {
        let Some(at) = self.auth_expires_at else {
            return;
        };
        // 账上记的是绝对时刻,要的不就是还剩下的那截。
        let left = at - Utc::now().timestamp();
        if left <= 0 || left >= PREEMPTIVE_RELOGIN_SECONDS {
            return;
        }
        if self.player.now_playing().is_none() {
            return;
        }
        self.auto_login(AutoLogin::Preemptive);
    }

    fn verify(&mut self) {
        let Some(src) = self.need_source() else {
            return;
        };
        match src.auth_verify() {
            Ok(status) => {
                self.publish_auth(status);
                self.notice(NoticeLevel::Info, "已联网校验登录态");
            }
            Err(e) => self.notice(NoticeLevel::Error, format!("登录态校验失败: {e}")),
        }
    }

    fn logout(&mut self) {
        let Some(src) = self.need_source() else {
            return;
        };
        match src.auth_logout() {
            Ok(()) => {
                // 命名空间由宿主清空,插件里的内存会话随 logout 一起丢掉。
                self.host.session_clear(&self.source_id);
                // 浏览器里那份登录态也得跟着抹:不清它,下一次授权会免密跳回同一个账号,
                // 「退出登录」就成了只删了会话文件、换个号都做不到的假动作。
                self.host.clear_auth_profile();
                self.publish_auth(AuthStatus {
                    state: AuthState::SignedOut,
                    ..Default::default()
                });
                self.notice(NoticeLevel::Info, "已退出登录");
            }
            Err(e) => self.notice(NoticeLevel::Error, format!("退出登录失败: {e}")),
        }
    }

    fn refresh_status(&mut self) {
        // 还没连上音源时没有状态可查,静默跳过(连接失败已经另有提示)。
        let Some(src) = self.source.clone() else {
            return;
        };
        if let Ok(status) = src.auth_status() {
            self.publish_auth(status);
        }
    }
}

/// 这次开机值不值得联网认一次。
///
/// 判据从「快照说已登录」放宽到「手上还留着凭据」:已登录可能已经到期,
/// 而被本地判成过期的那一档还有救——插件若攥着 refresh_token,校验时会先静默续一张。
/// 未登录连账号标识都没有,未知则是快照本身读失败,都已另有提示,不必再问。
fn worth_probing(snapshot: &Result<AuthStatus, SourceError>) -> bool {
    match snapshot {
        Ok(status) => {
            status.account_key.is_some()
                && matches!(status.state, AuthState::SignedIn | AuthState::Expired)
        }
        Err(_) => false,
    }
}

/// 跑一次联网校验,把它该引起的界面变化摊成事件。
///
/// 校验给了什么结论就转述什么:仍然有效只刷状态,过期顺带递一句重登提示,
/// 说不准也得上墙——顶着旧的「已登录」不放,用户看见的就是一个什么也没坏却永远空着的收藏。
/// 拿不准那一档该不该报由音源定:只有平台答了话却没让过才会走到这儿,断网抖动沿用本机判断。
/// 校验这一枪本身失败(插件没起来)才真的什么都不说。
fn auth_probe_events(src: &dyn SourceExtras) -> Vec<Event> {
    let Ok(status) = src.auth_verify() else {
        return Vec::new();
    };
    match status.state {
        AuthState::SignedIn => vec![Event::Auth(reconcile_persisted(src, status))],
        AuthState::Expired => vec![
            Event::Auth(status),
            Event::Notice {
                level: NoticeLevel::Warn,
                message: AUTH_EXPIRED_HINT.to_string(),
            },
        ],
        AuthState::Unknown => vec![
            Event::Auth(status),
            Event::Notice {
                level: NoticeLevel::Info,
                message: AUTH_UNKNOWN_HINT.to_string(),
            },
        ],
        // 未登录:本机快照本来就这么说,没有新东西要报。
        _ => Vec::new(),
    }
}

/// 内存那份比宿主新就补一次落盘,并把「只在内存里」这个说法改回来。
///
/// 不补这一下,下次开机读回的还是旧 token:轻则再续一次,
/// 重则平台已经轮换掉了旧的 refresh_token,用户白白被踢回去重登。
/// 补写要宿主现签写令牌,失败就照旧报——内存那份仍然能用,下次还有机会。
fn reconcile_persisted(src: &dyn SourceExtras, mut status: AuthStatus) -> AuthStatus {
    if status.ephemeral != Some(true) {
        return status;
    }
    if src.auth_persist().unwrap_or(false) {
        status.ephemeral = Some(false);
    }
    status
}

/// 把插件报的到期时刻折成 unix 秒。读不出来就给 `None`——不知道还剩多久,就别提前弹浏览器。
///
/// 音源那侧给的是 RFC3339(见 huawei 的 `status()`,它已经把两张票里较短的那个归一过了),
/// 可插件与宿主之间只当一串字符传:留空、缺时区、写成毫秒都可能,这些一律当成「没说」。
fn expiry_secs(raw: Option<&str>) -> Option<i64> {
    DateTime::parse_from_rfc3339(raw?)
        .ok()
        .map(|at| at.timestamp())
}

/// 登录结果的补充说明:插件给了错误短句就用它,否则按 succeeded/persisted 组合描述。
fn login_message(r: &AuthResult) -> String {
    if !r.succeeded {
        return r
            .error_message
            .clone()
            .unwrap_or_else(|| "登录未完成".to_string());
    }
    if r.persisted {
        "登录成功,会话已保存".to_string()
    } else {
        "登录成功,但会话未能持久化(下次启动需要重新登录)".to_string()
    }
}

/// 由 `Artist` 列表拼一行展示文本(空列表给「未知歌手」而不是空字符串)。
pub fn artist_line(artists: &[Artist]) -> String {
    let joined = artists
        .iter()
        .map(|a| a.name.as_str())
        .collect::<Vec<_>>()
        .join(" / ");
    if joined.trim().is_empty() {
        "未知歌手".to_string()
    } else {
        joined
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mingsi_proto::types::{Access, AccessLevel, Album, Capabilities, Playback};
    use std::sync::Mutex;

    /// 假音源:所有返回值都由测试摆好,并记下被调过什么。
    struct Fake {
        desc: Descriptor,
        tracks: Vec<Track>,
        has_more: bool,
        playlists: Vec<Playlist>,
        detail: PlaylistDetail,
        // -- 发现页三件:卡片柱、官方榜、两张详情页 --
        discover: Vec<DiscoverSection>,
        charts: Vec<Playlist>,
        /// 让榜单那一枪故意失败,用来钉「榜挂了不能拖下整页」。
        charts_err: bool,
        /// 让这些平台曲目 id 的解析故意失败。用来钉「一首坏了不能把整条队列判死」。
        resolve_fail: Vec<String>,
        /// 置真之后解析一律回「要登录」。得是共享的:测试要在自动登录回来后把它收掉。
        login_dead: Arc<Mutex<bool>>,
        album: AlbumDetail,
        artist: ArtistDetail,
        pages: Vec<ImportPage>,
        status: AuthStatus,
        /// 补写宿主那一枪能不能成。默认 false,与不实现这项的音源一致。
        persist_ok: bool,
        login: Arc<Mutex<Option<AuthResult>>>,
        login_err: Arc<Mutex<bool>>,
        calls: Arc<Mutex<Vec<String>>>,
        imported: Arc<Mutex<usize>>,
    }

    impl Default for Fake {
        fn default() -> Self {
            Self {
                desc: Descriptor {
                    id: "huawei".into(),
                    name: "华为音乐".into(),
                    capabilities: Capabilities {
                        search: true,
                        playlist: true,
                        discover: true,
                        import: true,
                        resolve: true,
                        lyrics: true,
                        login_kinds: vec!["webview".into()],
                        ..Default::default()
                    },
                    ..Default::default()
                },
                tracks: Vec::new(),
                has_more: false,
                playlists: Vec::new(),
                detail: detail_of(Playlist::default(), Vec::new()),
                discover: Vec::new(),
                charts: Vec::new(),
                charts_err: false,
                resolve_fail: Vec::new(),
                login_dead: Arc::new(Mutex::new(false)),
                album: album_of("一张专辑", vec![track("a1", "专辑曲")]),
                artist: artist_of("一位艺人", vec![track("t1", "艺人曲")]),
                pages: Vec::new(),
                status: AuthStatus {
                    state: AuthState::SignedOut,
                    ..Default::default()
                },
                persist_ok: false,
                login: Arc::new(Mutex::new(None)),
                login_err: Arc::new(Mutex::new(false)),
                calls: Arc::new(Mutex::new(Vec::new())),
                imported: Arc::new(Mutex::new(0)),
            }
        }
    }

    impl Fake {
        fn note(&self, what: &str) {
            self.calls.lock().unwrap().push(what.to_string());
        }
        /// 拿调用流水的共享句柄(把 `Fake` 交给我们之前先取)。
        fn trace(&self) -> Arc<Mutex<Vec<String>>> {
            self.calls.clone()
        }
    }

    /// 读一份调用流水快照。
    fn trace_of(log: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
        log.lock().unwrap().clone()
    }

    /// `PlaylistDetail` 没有 Default,这里给一份只带名单与曲目的构造。
    fn detail_of(pl: Playlist, tracks: Vec<Track>) -> PlaylistDetail {
        PlaylistDetail {
            playlist: pl,
            tracks,
            next_cursor: String::new(),
            has_more: false,
            truncated: false,
            access: AccessLevel::Anonymous,
        }
    }

    /// 专辑详情同理:字段摆好,测试只改它要断言的那几个。
    fn album_of(title: &str, tracks: Vec<Track>) -> AlbumDetail {
        AlbumDetail {
            album: Album {
                id: Some("al1".into()),
                title: title.into(),
                cover_url: None,
            },
            tracks,
            subtitle: Some("歌手 · 2003".into()),
            description: None,
            track_count: Some(1),
            next_cursor: String::new(),
            has_more: false,
            truncated: false,
            access: AccessLevel::Anonymous,
        }
    }

    fn artist_of(name: &str, tracks: Vec<Track>) -> ArtistDetail {
        ArtistDetail {
            artist: Artist {
                id: Some("ar1".into()),
                name: name.into(),
                ..Default::default()
            },
            tracks,
            subtitle: Some("流行".into()),
            description: None,
            track_count: Some(1),
            albums: Vec::new(),
            next_tracks_cursor: String::new(),
            next_albums_cursor: String::new(),
            has_more_tracks: false,
            has_more_albums: false,
            truncated: false,
        }
    }

    fn track(id: &str, title: &str) -> Track {
        Track {
            source: "huawei".into(),
            id: id.into(),
            title: title.into(),
            artists: vec![Artist {
                name: "歌手".into(),
                ..Default::default()
            }],
            duration_seconds: Some(60.0),
            ..Default::default()
        }
    }

    /// 把 unix 秒写成音源那种 RFC3339。引擎读的就是这一串,折不出数等于音源没说。
    fn rfc_at(secs: i64) -> String {
        DateTime::<Utc>::from_timestamp(secs, 0)
            .unwrap()
            .to_rfc3339()
    }

    impl PlayableSource for Fake {
        fn id(&self) -> &str {
            &self.desc.id
        }
        fn supports(&self, capability: &str) -> bool {
            self.desc.capabilities.supports(capability)
        }
        fn search(
            &self,
            query: &str,
            _cursor: &str,
            _limit: u32,
        ) -> Result<Page<Track>, SourceError> {
            self.note(&format!("search:{query}"));
            Ok(Page {
                items: self.tracks.clone(),
                next_cursor: if self.has_more {
                    "c2".into()
                } else {
                    String::new()
                },
                has_more: self.has_more,
            })
        }
        fn resolve(&self, track: &Track, _quality: &str) -> Result<Playback, SourceError> {
            self.note(&format!("resolve:{}", track.id));
            if *self.login_dead.lock().unwrap() {
                return Err(SourceError::Login("凭据已失效,请重新登录".into()));
            }
            if self.resolve_fail.iter().any(|bad| bad == &track.id) {
                return Err(SourceError::Other(format!("{} 拿不到地址", track.id)));
            }
            Ok(Playback {
                url: "https://cdn.example.org/a.mp3?sign=x".into(),
                quality: "standard".into(),
                duration_seconds: track.duration_seconds,
                access: Access::Full,
                ..Default::default()
            })
        }
        fn lyrics(&self, _id: &str) -> Result<Vec<mingsi_proto::types::LyricLine>, SourceError> {
            Ok(Vec::new())
        }
    }

    impl SourceExtras for Fake {
        fn descriptor(&self) -> Descriptor {
            self.desc.clone()
        }
        fn supports(&self, capability: &str) -> bool {
            self.desc.capabilities.supports(capability)
        }
        fn playlists(&self, _c: &str, _l: u32) -> Result<Page<Playlist>, SourceError> {
            self.note("playlists");
            Ok(Page {
                items: self.playlists.clone(),
                next_cursor: String::new(),
                has_more: false,
            })
        }
        fn playlist_detail(
            &self,
            r#ref: EntityRef,
            _c: &str,
            _l: u32,
        ) -> Result<PlaylistDetail, SourceError> {
            self.note(&format!("detail:{}", r#ref.id));
            Ok(self.detail.clone())
        }
        fn charts(&self, _c: &str, _l: u32) -> Result<Page<Playlist>, SourceError> {
            self.note("charts");
            if self.charts_err {
                return Err(SourceError::Other("榜单端点故意为坏".into()));
            }
            Ok(Page {
                items: self.charts.clone(),
                next_cursor: String::new(),
                has_more: false,
            })
        }
        fn discover(&self, _c: &str, _l: u32) -> Result<DiscoverPage, SourceError> {
            self.note("discover");
            Ok(DiscoverPage {
                sections: self.discover.clone(),
                next_cursor: String::new(),
                has_more: false,
            })
        }
        fn album_detail(
            &self,
            r#ref: EntityRef,
            _c: &str,
            _l: u32,
        ) -> Result<AlbumDetail, SourceError> {
            self.note(&format!("album:{}", r#ref.id));
            Ok(self.album.clone())
        }
        fn artist_detail(
            &self,
            r#ref: EntityRef,
            _c: &str,
            _l: u32,
        ) -> Result<ArtistDetail, SourceError> {
            self.note(&format!("artist:{}", r#ref.id));
            Ok(self.artist.clone())
        }
        fn import(&self, _params: ImportParams) -> Result<ImportPage, SourceError> {
            let mut guard = self.imported.lock().unwrap();
            let idx = *guard;
            *guard += 1;
            drop(guard);
            self.note(&format!("import:{idx}"));
            self.pages
                .get(idx)
                .cloned()
                .ok_or_else(|| SourceError::NotFound("没有更多页".into()))
        }
        fn auth_status(&self) -> Result<AuthStatus, SourceError> {
            self.note("status");
            Ok(self.status.clone())
        }
        fn auth_verify(&self) -> Result<AuthStatus, SourceError> {
            self.note("verify");
            Ok(self.status.clone())
        }
        fn auth_persist(&self) -> Result<bool, SourceError> {
            self.note("persist");
            Ok(self.persist_ok)
        }
        fn auth_login(&self, kind: &str, silent: bool) -> Result<AuthResult, SourceError> {
            // 流水里留下 loud/quiet:手动与自动各自该递哪一个,测试钉得住才有意义。
            self.note(&format!(
                "login:{kind}:{}",
                if silent { "quiet" } else { "loud" }
            ));
            if *self.login_err.lock().unwrap() {
                return Err(SourceError::Canceled);
            }
            let outcome = self
                .login
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| SourceError::Other("没有结果".into()))?;
            // 谈成了就把「要登录」那句收掉:换到新票就不该再被判死。
            if outcome.succeeded {
                *self.login_dead.lock().unwrap() = false;
            }
            Ok(outcome)
        }
        fn auth_logout(&self) -> Result<(), SourceError> {
            self.note("logout");
            Ok(())
        }
    }

    /// 造一栏发现页卡片。只有曲目档需要带 `Track`,其余档位只带一个能点开的引用。
    fn section_of(id: &str, title: &str, kind: DiscoverKind, n: usize) -> DiscoverSection {
        let slot = match kind {
            DiscoverKind::Tracks => "track",
            DiscoverKind::Albums => "album",
            DiscoverKind::Artists => "artist",
            _ => "playlist",
        };
        let cards = (0..n)
            .map(|ix| DiscoverCard {
                title: format!("{title}-{ix}"),
                subtitle: None,
                cover_url: None,
                target: EntityRef {
                    source: "huawei".into(),
                    kind: slot.to_string(),
                    id: match kind {
                        DiscoverKind::Albums => "al1".into(),
                        DiscoverKind::Artists => "ar1".into(),
                        _ => format!("pl{ix}"),
                    },
                    playlist_kind: (kind == DiscoverKind::Charts).then_some(PlaylistKind::Chart),
                },
                track: (kind == DiscoverKind::Tracks)
                    .then(|| track(&format!("d{ix}"), &format!("曲-{ix}"))),
                track_count: None,
            })
            .collect();
        DiscoverSection {
            id: id.to_string(),
            title: title.to_string(),
            kind,
            cards,
        }
    }

    fn playlist(id: &str, name: &str) -> Playlist {
        Playlist {
            source: "huawei".into(),
            id: id.into(),
            name: name.into(),
            kind: PlaylistKind::Owned,
            ..Default::default()
        }
    }

    /// 直接组装一台引擎(不起线程),返回 worker 与事件接收端。
    fn harness(fake: Option<Fake>) -> (Worker, Receiver<Event>, Arc<AppHost>, Sender<Command>) {
        harness_with(Library::open_in_memory().unwrap(), fake)
    }

    /// 库从外面递进来:想测「上次退出留下了什么、这次读到什么」,就得让同一份库被装配两次。
    fn harness_with(
        library: Library,
        fake: Option<Fake>,
    ) -> (Worker, Receiver<Event>, Arc<AppHost>, Sender<Command>) {
        let (cmd_tx, cmd_rx) = unbounded();
        let (ev_tx, ev_rx) = unbounded();
        let host = Arc::new(AppHost::in_memory());
        host.attach(ev_tx.clone());
        let mut player = Player::with_sink(library, Box::new(ClockSink::new()));
        let source: Option<Arc<dyn SourceExtras>> = match fake {
            Some(f) => {
                let arc: Arc<Fake> = Arc::new(f);
                player.register_source(arc.clone() as Arc<dyn PlayableSource>);
                Some(arc as Arc<dyn SourceExtras>)
            }
            None => None,
        };
        let worker_host = host.clone();
        let worker = Worker {
            player,
            source,
            host: worker_host,
            source_id: "huawei".to_string(),
            results: Vec::new(),
            playlist_tracks: Vec::new(),
            discover: Vec::new(),
            favorite_ids: Vec::new(),
            favorites: Vec::new(),
            history_ids: Vec::new(),
            history: Vec::new(),
            owned_id: None,
            owned_name: String::new(),
            owned_ids: Vec::new(),
            owned_tracks: Vec::new(),
            audio_on: false,
            // 内存库里没存过会话:测试从一张白纸起步,要模拟「上次退出」就自己先 set_pref。
            resume: None,
            dirty_prefs: false,
            saved_secs: 0,
            length_fixed_for: None,
            auto_skips: 0,
            login_reply: None,
            auto_login_at: None,
            auth_expires_at: None,
            cmd: cmd_rx,
            tx: ev_tx,
        };
        (worker, ev_rx, host, cmd_tx)
    }

    /// 把库落在指定目录里装配一台引擎:跨过一次重启就得读同一个文件。
    fn harness_at(
        dir: &Path,
        fake: Option<Fake>,
    ) -> (Worker, Receiver<Event>, Arc<AppHost>, Sender<Command>) {
        harness_with(open_library(dir), fake)
    }

    /// 把已经产生的事件全收走。
    fn drain(rx: &Receiver<Event>) -> Vec<Event> {
        rx.try_iter().collect()
    }

    /// 等一条后台线程把事情办完。假源是当场返回的,正常情况下几十毫秒就够。
    fn wait_until(done: impl Fn() -> bool) {
        for _ in 0..200 {
            if done() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("后台线程没在一秒内办完");
    }

    /// 流水里谈过几次登录。
    fn login_calls(log: &[String]) -> usize {
        log.iter().filter(|c| c.starts_with("login:")).count()
    }

    /// 跳几次心跳把自动登录的回执收掉。假源当场就返回,一秒收不到就是哪里挂住了。
    fn wait_reply(worker: &mut Worker) {
        for _ in 0..200 {
            worker.collect_auto_login();
            if worker.login_reply.is_none() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("自动登录的回执没在一秒内落地");
    }

    fn find<T>(events: Vec<Event>, pick: impl Fn(Event) -> Option<T>) -> Option<T> {
        events.into_iter().find_map(pick)
    }

    fn is_playing(ev: Event) -> Option<Playing> {
        match ev {
            Event::Playing(p) => Some(*p),
            _ => None,
        }
    }

    fn is_notice(ev: Event) -> Option<(NoticeLevel, String)> {
        match ev {
            Event::Notice { level, message } => Some((level, message)),
            _ => None,
        }
    }

    fn is_queue(ev: Event) -> Option<QueueSnapshot> {
        match ev {
            Event::Queue(q) => Some(q),
            _ => None,
        }
    }

    #[test]
    fn announce_reports_descriptor_and_status() {
        let (mut worker, rx, _, _) = harness(Some(Fake::default()));
        worker.announce();
        let events = drain(&rx);
        let connected = find(events.clone(), |ev| match ev {
            Event::Connected {
                source,
                name,
                capabilities,
            } => Some((source, name, capabilities)),
            _ => None,
        })
        .expect("应报握手成功");
        assert_eq!(connected.0, "huawei");
        assert_eq!(connected.1, "华为音乐");
        assert_eq!(
            connected.2,
            vec![
                "search", "playlist", "discover", "import", "resolve", "lyrics"
            ]
        );
        assert!(
            find(events, |ev| match ev {
                Event::Auth(s) => Some(s.state),
                _ => None,
            }) == Some(AuthState::SignedOut)
        );
    }

    #[test]
    fn a_missing_source_degrades_instead_of_crashing() {
        let (mut worker, rx, _, _) = harness(None);
        worker.announce();
        worker.handle(Command::Search {
            query: "周".into()
        });
        worker.handle(Command::LoadPlaylists);
        worker.handle(Command::Login);
        worker.tick();
        let events = drain(&rx);
        assert!(
            find(events.clone(), |ev| match ev {
                Event::ConnectFailed { message } => Some(message),
                _ => None,
            })
            .is_some()
        );
        // 其余指令收敛成警告,不产生半截状态。
        let notices = events
            .into_iter()
            .filter_map(is_notice)
            .filter(|(lv, _)| *lv == NoticeLevel::Warn)
            .count();
        assert_eq!(notices, 3, "三条指令各一句警告");
        assert!(worker.results.is_empty());
    }

    #[test]
    fn search_lands_results_and_keeps_has_more() {
        let fake = Fake {
            tracks: vec![track("1", "晴天"), track("2", "稻香")],
            has_more: true,
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Search {
            query: "  周杰伦  ".into(),
        });
        let events = drain(&rx);
        let done = find(events, |ev| match ev {
            Event::SearchDone {
                query,
                tracks,
                has_more,
            } => Some((query, tracks, has_more)),
            _ => None,
        })
        .expect("应有搜索结果");
        assert_eq!(done.0, "周杰伦", "首尾空白应被裁掉");
        assert_eq!(done.1.len(), 2);
        assert!(done.2);
        assert_eq!(worker.results.len(), 2);
    }

    #[test]
    fn empty_query_is_refused_without_touching_the_source() {
        let (mut worker, rx, _, _) = harness(Some(Fake::default()));
        worker.handle(Command::Search {
            query: "   ".into(),
        });
        let events = drain(&rx);
        assert!(
            find(events.clone(), |ev| match ev {
                Event::SearchDone { .. } => Some(()),
                _ => None,
            })
            .is_none()
        );
        assert!(events.iter().any(|e| matches!(
            e,
            Event::Notice {
                level: NoticeLevel::Warn,
                ..
            }
        )));
    }

    #[test]
    fn playlist_flow_list_then_open() {
        let fake = Fake {
            playlists: vec![playlist("p1", "我的")],
            detail: detail_of(playlist("p1", "我的"), vec![track("9", "歌")]),
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::LoadPlaylists);
        worker.handle(Command::OpenPlaylist {
            id: "p1".into(),
            kind: PlaylistKind::Owned,
        });
        let events = drain(&rx);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::PlaylistsDone { playlists } if playlists.len() == 1))
        );
        let opened = find(events, |ev| match ev {
            Event::PlaylistDone {
                id,
                name,
                tracks,
                subtitle,
                cover_url,
            } => Some((id, name, tracks, subtitle, cover_url)),
            _ => None,
        })
        .expect("应有歌单详情");
        assert_eq!((opened.0.as_str(), opened.1.as_str()), ("p1", "我的"));
        assert_eq!(opened.2.len(), 1);
        assert_eq!(worker.playlist_tracks.len(), 1);
    }

    /// 榜单那一栏是由 `Page<Playlist>` 拼出来的,卡片得把档位钉在 Chart 上 ——
    /// 否则点开走的是普通歌单端点,平台会回一句查无此单。
    #[test]
    fn charts_section_pins_cards_on_the_chart_kind() {
        let items = vec![playlist("c1", "热歌榜"), playlist("c2", "新歌榜")];
        let section = charts_section(&items).expect("非空名单应拼出一栏");
        assert_eq!(section.kind, DiscoverKind::Charts);
        assert_eq!(section.cards.len(), 2);
        assert_eq!(section.cards[0].target.kind, "playlist");
        assert_eq!(
            section.cards[0].target.playlist_kind,
            Some(PlaylistKind::Chart)
        );
        assert_eq!(section.cards[0].title, "热歌榜");
        assert!(
            charts_section(&[]).is_none(),
            "一张都没有就不该留一个空栏在页上"
        );
    }

    #[test]
    fn load_discover_appends_the_chart_column_last() {
        let fake = Fake {
            discover: vec![section_of("reco", "推荐歌单", DiscoverKind::Playlists, 2)],
            charts: vec![playlist("c1", "热歌榜")],
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::LoadDiscover);
        let events = drain(&rx);
        let done = find(events, |ev| match ev {
            Event::DiscoverDone { sections } => Some(sections),
            _ => None,
        })
        .expect("应回到发现页");
        assert_eq!(done.len(), 2, "推荐栏后面得跟上官方榜");
        assert_eq!(done[1].kind, DiscoverKind::Charts);
        // 引擎自己留一份快照:点开卡片时 UI 只回传两个下标。
        assert_eq!(worker.discover.len(), 2);
    }

    /// 首页已经带了排行榜那一栏时,官方榜得并进去而不是另起一栏:
    /// 发现页上的分类是固定的那几类,多一栏同类的分区就是把同一件事讲两遍。
    #[test]
    fn official_charts_fold_into_the_existing_chart_column() {
        let fake = Fake {
            discover: vec![
                section_of("reco", "推荐", DiscoverKind::Playlists, 2),
                section_of("charts", "排行榜", DiscoverKind::Charts, 1),
            ],
            charts: vec![playlist("c1", "热歌榜"), playlist("c9", "古典热播日榜")],
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::LoadDiscover);
        let events = drain(&rx);
        let done = find(events, |ev| match ev {
            Event::DiscoverDone { sections } => Some(sections),
            _ => None,
        })
        .expect("应回到发现页");
        assert_eq!(done.len(), 2, "官方榜不该另起一栏");
        assert_eq!(done[1].title, "排行榜", "并进来得留住原栏名,不能整栏换掉");
        assert_eq!(done[1].cards.len(), 3, "原本那一张加官方榜两张");
    }

    /// 榜单读取失败不能把整页拖下:推荐栏已经拿到手了,少一栏比什么都没有强。
    #[test]
    fn a_failed_chart_leaves_the_rest_of_the_page_alone() {
        let fake = Fake {
            discover: vec![section_of("reco", "推荐歌单", DiscoverKind::Playlists, 2)],
            charts_err: true,
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::LoadDiscover);
        let events = drain(&rx);
        let done = find(events.clone(), |ev| match ev {
            Event::DiscoverDone { sections } => Some(sections),
            _ => None,
        })
        .expect("榜单挂了也要有发现页");
        assert_eq!(done.len(), 1);
        assert!(
            events.iter().any(|e| matches!(
                e,
                Event::Notice {
                    level: NoticeLevel::Warn,
                    ..
                }
            )),
            "跳过那一枪得说一声,不能默默少一栏"
        );
    }

    /// 按卡片自带的档位分开处理:专辑走专辑端点,艺人走艺人端点,榜单走歌单详情。
    #[test]
    fn open_discover_routes_by_the_cards_own_kind() {
        let fake = Fake {
            discover: vec![
                section_of("a", "专辑", DiscoverKind::Albums, 1),
                section_of("b", "艺人", DiscoverKind::Artists, 1),
                section_of("c", "榜单", DiscoverKind::Charts, 1),
            ],
            detail: detail_of(playlist("p1", "我的"), vec![track("9", "歌")]),
            ..Default::default()
        };
        let trace = fake.trace();
        let (mut worker, rx, _, _) = harness(Some(fake));
        // 先拉一次发现页:卡片快照是引擎手里的,UI 只回传两个下标。
        worker.handle(Command::LoadDiscover);
        drain(&rx);
        worker.handle(Command::OpenDiscover {
            section: 0,
            index: 0,
        });
        worker.handle(Command::OpenDiscover {
            section: 1,
            index: 0,
        });
        worker.handle(Command::OpenDiscover {
            section: 2,
            index: 0,
        });
        let events = drain(&rx);
        let names: Vec<_> = events
            .iter()
            .filter_map(|ev| match ev {
                Event::PlaylistDone { name, subtitle, .. } => {
                    Some((name.clone(), subtitle.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            names,
            vec![
                ("一张专辑".to_string(), Some("歌手 · 2003".to_string())),
                ("一位艺人".to_string(), Some("流行".to_string())),
                ("我的".to_string(), None),
            ],
            "三份详情都该落回同一个事件"
        );
        let log = trace_of(&trace);
        assert!(log.contains(&"album:al1".to_string()), "实际调用: {log:?}");
        assert!(log.contains(&"artist:ar1".to_string()));
        assert!(log.contains(&"detail:pl0".to_string()));
    }

    /// 点开一张不存在的卡(平台重拉过、下标失效)只提示,不拿空数据去盖现有列表。
    #[test]
    fn opening_a_stale_card_only_warns() {
        let fake = Fake {
            discover: vec![section_of("a", "专辑", DiscoverKind::Albums, 2)],
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::LoadDiscover);
        drain(&rx);
        worker.handle(Command::OpenDiscover {
            section: 0,
            index: 7,
        });
        let events = drain(&rx);
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, Event::PlaylistDone { .. })),
            "没找到卡片就不能发详情事件"
        );
        assert!(events.iter().any(|e| matches!(e, Event::Notice { .. })));
    }

    #[test]
    fn opening_a_track_card_starts_whole_column() {
        let fake = Fake {
            discover: vec![section_of("hot", "热门歌曲", DiscoverKind::Tracks, 3)],
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::LoadDiscover);
        drain(&rx);
        worker.handle(Command::OpenDiscover {
            section: 0,
            index: 1,
        });
        let events = drain(&rx);
        let playing = find(events, is_playing).expect("曲目卡应直接起播");
        assert_eq!(playing.title, "曲-1");
        assert_eq!(worker.player.current_index(), Some(1));
        assert!(worker.audio_on);
    }

    #[test]
    fn play_from_results_ingests_and_starts_the_clock() {
        let mut tracks = vec![track("1", "晴天"), track("2", "稻香")];
        tracks[1].cover_url = Some("https://p1.dbankcdn.cn/cover.jpg".to_string());
        let fake = Fake {
            tracks,
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Search {
            query: "周".into()
        });
        drain(&rx);
        worker.handle(Command::PlayFrom {
            list: ListKind::Results,
            index: 1,
        });
        let events = drain(&rx);
        let playing = find(events.clone(), is_playing).expect("应起播");
        assert_eq!(playing.title, "稻香");
        assert_eq!(playing.source, "huawei");
        assert_eq!(playing.track_id, "2");
        assert_eq!(
            playing.cover_url.as_deref(),
            Some("https://p1.dbankcdn.cn/cover.jpg")
        );
        assert_eq!(playing.duration_seconds, Some(60.0));
        assert!(!playing.favorite);
        assert!(worker.audio_on);
        assert_eq!(worker.player.current_index(), Some(1));
        // 起播后位置从 0 开始走。
        worker.tick();
        let ticks = drain(&rx);
        let secs = find(ticks, |ev| match ev {
            Event::Position { secs } => Some(secs),
            _ => None,
        });
        assert!(secs.is_some());
        assert!(secs.unwrap_or_default() < 1.0);
    }

    #[test]
    fn playing_an_empty_list_only_warns() {
        let (mut worker, rx, _, _) = harness(Some(Fake::default()));
        worker.handle(Command::PlayFrom {
            list: ListKind::Results,
            index: 0,
        });
        let events = drain(&rx);
        assert!(
            find(events.clone(), |ev| match ev {
                Event::Playing(_) => Some(()),
                _ => None,
            })
            .is_none()
        );
        assert!(events.iter().any(|e| matches!(
            e,
            Event::Notice {
                level: NoticeLevel::Warn,
                ..
            }
        )));
    }

    #[test]
    fn pause_freezes_the_clock_and_resume_continues() {
        let fake = Fake {
            tracks: vec![track("1", "晴天")],
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Search { query: "q".into() });
        worker.handle(Command::PlayFrom {
            list: ListKind::Results,
            index: 0,
        });
        drain(&rx);
        std::thread::sleep(Duration::from_millis(60));
        worker.handle(Command::TogglePlay);
        let paused = drain(&rx);
        let at_pause = find(paused, |ev| match ev {
            Event::Position { secs } => Some(secs),
            _ => None,
        })
        .expect("暂停要回显位置");
        assert!(!worker.audio_on);
        std::thread::sleep(Duration::from_millis(80));
        worker.tick();
        let again = drain(&rx);
        // 暂停中心跳不再推位置,界面沿用暂停那一刻的值。
        assert!(
            again.iter().all(|ev| !matches!(ev, Event::Position { .. })),
            "暂停中还在发位置事件,进度条会自己动"
        );
        assert!(
            (worker.player.position_secs() - at_pause).abs() < 0.02,
            "暂停期间位置不动"
        );
        worker.handle(Command::TogglePlay);
        assert!(worker.audio_on);
    }

    #[test]
    fn finished_stream_advances_to_the_next_track() {
        let mut fake = Fake {
            // 50 毫秒的「曲目」:睡过它就能观察到自动切歌。
            tracks: vec![track("1", "短一"), track("2", "短二")],
            ..Default::default()
        };
        for t in &mut fake.tracks {
            t.duration_seconds = Some(0.05);
        }
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Search { query: "q".into() });
        worker.handle(Command::PlayFrom {
            list: ListKind::Results,
            index: 0,
        });
        let first = find(drain(&rx), is_playing).expect("第一首在播");
        assert_eq!(first.title, "短一");
        std::thread::sleep(Duration::from_millis(150));
        worker.tick();
        let second = find(drain(&rx), is_playing).expect("应切到第二首");
        assert_eq!(second.title, "短二");
        assert_eq!(worker.player.current_index(), Some(1));
    }

    #[test]
    fn a_broken_track_is_skipped_instead_of_parking_the_queue() {
        let mut fake = Fake {
            tracks: vec![track("1", "短一"), track("2", "坏了"), track("3", "短三")],
            resolve_fail: vec!["2".into()],
            ..Default::default()
        };
        for t in &mut fake.tracks {
            t.duration_seconds = Some(0.05);
        }
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.player.set_mode(PlayerMode::Sequential);
        worker.handle(Command::Search { query: "q".into() });
        worker.handle(Command::PlayFrom {
            list: ListKind::Results,
            index: 0,
        });
        drain(&rx);
        std::thread::sleep(Duration::from_millis(150));
        // 第一跳撞上坏的那首:只能点名,不能停车。
        worker.tick();
        let events = drain(&rx);
        assert!(
            !events.iter().any(|e| matches!(e, Event::Stopped)),
            "一首坏了不能把播放条清空"
        );
        assert!(events.iter().any(|e| matches!(
            e,
            Event::Notice {
                level: NoticeLevel::Warn,
                ..
            }
        )));
        assert_eq!(
            worker.player.current_index(),
            Some(1),
            "落点已经往后挪了一首"
        );
        assert_eq!(worker.auto_skips, 1);
        // 下一跳接着往后试:坏的那首留在身后,第三首该正常响起来。
        worker.tick();
        let events = drain(&rx);
        let third = find(events, is_playing).expect("该切到第三首");
        assert_eq!(third.title, "短三");
        assert_eq!(worker.auto_skips, 0, "放出来一首,连败计数就该归零");
    }

    #[test]
    fn only_a_broken_track_is_worth_trying_the_next_one() {
        // 武装「往后试」的门槛得钉住:越界与库错误换多少首都一样,试下去只是白刷网络。
        assert!(broken_track_error(&PlayerError::Source(
            SourceError::Other("拿不到地址".into())
        )));
        assert!(broken_track_error(&PlayerError::NoPlayableStream(1)));
        assert!(!broken_track_error(&PlayerError::NeedsLogin {
            source_id: "huawei".into(),
            reason: String::new(),
        }));
        assert!(!broken_track_error(&PlayerError::QueueIndexOutOfBounds(9)));
        assert!(!broken_track_error(&PlayerError::QueueEmpty));
    }

    #[test]
    fn a_broken_first_track_is_not_the_end_of_the_queue() {
        // 现场:点开列表第一首就取流失败。旧写法只报一句就停,而心跳见不到在播的曲目
        // 就什么都不会做 —— 后面那几十首再能听,也不会有人替用户试一次。
        let mut fake = Fake {
            tracks: vec![track("1", "坏了"), track("2", "短二")],
            resolve_fail: vec!["1".into()],
            ..Default::default()
        };
        for t in &mut fake.tracks {
            t.duration_seconds = Some(0.05);
        }
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.player.set_mode(PlayerMode::Sequential);
        worker.handle(Command::Search { query: "q".into() });
        worker.handle(Command::PlayFrom {
            list: ListKind::Results,
            index: 0,
        });
        let events = drain(&rx);
        assert!(
            events.iter().any(|e| matches!(
                e,
                Event::Notice {
                    level: NoticeLevel::Warn,
                    ..
                }
            )),
            "坏在队首也得点名"
        );
        assert_eq!(worker.auto_skips, 1, "该把「往后试」的额度武装起来");
        // 下一跳心跳替用户往后试:第二首该自己响起来,而不是等人回列表重新挑。
        worker.tick();
        let second = find(drain(&rx), is_playing).expect("该切到第二首");
        assert_eq!(second.title, "短二");
        assert_eq!(worker.auto_skips, 0);
        assert!(worker.audio_on);
    }

    #[test]
    fn a_broken_head_gives_up_on_the_budget_and_then_stays_put() {
        // 整条队列都坏,而且坏在队首:额度用完必须认输,认输之后心跳不能再空转 ——
        // 不然每一跳都去撞一遍网络,那句提示也能刷到无穷。
        let count = MAX_AUTO_SKIP + 4;
        let mut fake = Fake {
            tracks: (0..count)
                .map(|i| track(&format!("t{i}"), &format!("曲{i}")))
                .collect(),
            resolve_fail: (0..count).map(|i| format!("t{i}")).collect(),
            ..Default::default()
        };
        for t in &mut fake.tracks {
            t.duration_seconds = Some(0.05);
        }
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.player.set_mode(PlayerMode::Sequential);
        worker.handle(Command::Search { query: "q".into() });
        worker.handle(Command::PlayFrom {
            list: ListKind::Results,
            index: 0,
        });
        drain(&rx);
        let mut stopped = 0;
        for _ in 0..MAX_AUTO_SKIP * 2 {
            worker.tick();
            stopped += drain(&rx)
                .iter()
                .filter(|e| matches!(e, Event::Stopped))
                .count();
        }
        assert_eq!(stopped, 1, "认输只许说一次,之后心跳该彻底歇下来");
        assert_eq!(worker.auto_skips, 0);
    }

    #[test]
    fn a_broken_queue_parks_once_the_skip_budget_is_spent() {
        // 头一首能播,后面全坏:连着跳满预算才许停车。预算没用完就停车等于把
        // 一整条队列判死;用完了还不认输,断网时心跳就会拿着队列一直空转。
        let count = MAX_AUTO_SKIP + 2;
        let mut fake = Fake {
            tracks: (0..count)
                .map(|i| track(&format!("t{i}"), &format!("曲{i}")))
                .collect(),
            resolve_fail: (1..count).map(|i| format!("t{i}")).collect(),
            ..Default::default()
        };
        for t in &mut fake.tracks {
            t.duration_seconds = Some(0.05);
        }
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.player.set_mode(PlayerMode::Sequential);
        worker.handle(Command::Search { query: "q".into() });
        worker.handle(Command::PlayFrom {
            list: ListKind::Results,
            index: 0,
        });
        drain(&rx);
        std::thread::sleep(Duration::from_millis(150));
        for _ in 1..MAX_AUTO_SKIP {
            worker.tick();
            let events = drain(&rx);
            assert!(
                !events.iter().any(|e| matches!(e, Event::Stopped)),
                "预算没用完就不许停车"
            );
        }
        worker.tick();
        let events = drain(&rx);
        assert!(
            events.iter().any(|e| matches!(e, Event::Stopped)),
            "连着 {} 首都放不出来就该认输",
            MAX_AUTO_SKIP
        );
        assert!(worker.player.now_playing().is_none());
        assert_eq!(worker.auto_skips, 0, "认输以后计数归零");
    }

    #[test]
    fn the_end_of_a_sequential_queue_says_so() {
        let mut fake = Fake {
            tracks: vec![track("1", "短一"), track("2", "短二")],
            ..Default::default()
        };
        for t in &mut fake.tracks {
            t.duration_seconds = Some(0.05);
        }
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.player.set_mode(PlayerMode::Sequential);
        worker.handle(Command::Search { query: "q".into() });
        worker.handle(Command::PlayFrom {
            list: ListKind::Results,
            index: 1,
        });
        drain(&rx);
        std::thread::sleep(Duration::from_millis(150));
        worker.tick();
        let events = drain(&rx);
        assert!(
            events.iter().any(|e| matches!(e, Event::Stopped)),
            "放到队尾就该停下"
        );
        assert!(events.iter().any(|e| matches!(
            e,
            Event::Notice {
                level: NoticeLevel::Info,
                ..
            }
        )));
    }

    #[test]
    fn play_from_announces_the_queue_with_source_and_artists() {
        let fake = Fake {
            tracks: vec![track("1", "晴天"), track("2", "稻香")],
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Search { query: "q".into() });
        drain(&rx);
        worker.handle(Command::PlayFrom {
            list: ListKind::Results,
            index: 1,
        });
        let queue = find(drain(&rx), is_queue).expect("建队后应报队列快照");
        assert_eq!(queue.items.len(), 2);
        let titles: Vec<_> = queue.items.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(titles, vec!["晴天", "稻香"]);
        assert_eq!(queue.items[0].source, "huawei");
        assert_eq!(queue.items[0].artists, "歌手");
        assert_eq!(queue.items[0].duration_seconds, Some(60.0));
        assert_eq!(queue.current, Some(1));
    }

    #[test]
    fn queue_index_command_jumps_and_out_of_bounds_only_warns() {
        let fake = Fake {
            tracks: vec![track("1", "一"), track("2", "二"), track("3", "三")],
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Search { query: "q".into() });
        worker.handle(Command::PlayFrom {
            list: ListKind::Results,
            index: 0,
        });
        drain(&rx);
        worker.handle(Command::PlayQueueIndex { index: 2 });
        let events = drain(&rx);
        assert_eq!(find(events.clone(), is_playing).unwrap().title, "三");
        assert_eq!(find(events, is_queue).unwrap().current, Some(2));
        // 越界只报一句错,在播的那首不能被动。
        worker.handle(Command::PlayQueueIndex { index: 9 });
        let events = drain(&rx);
        assert!(find(events.clone(), is_playing).is_none());
        assert!(events.iter().any(|e| matches!(
            e,
            Event::Notice {
                level: NoticeLevel::Error,
                ..
            }
        )));
        assert_eq!(worker.player.current_index(), Some(2));
        assert!(worker.audio_on);
    }

    #[test]
    fn removing_a_non_current_entry_keeps_playback_and_shifts_current() {
        let fake = Fake {
            tracks: vec![track("1", "一"), track("2", "二"), track("3", "三")],
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Search { query: "q".into() });
        worker.handle(Command::PlayFrom {
            list: ListKind::Results,
            index: 1,
        });
        drain(&rx);
        worker.handle(Command::RemoveFromQueue { index: 0 });
        let events = drain(&rx);
        assert!(
            find(events.clone(), is_playing).is_none(),
            "删的又不是在播的,不该重起播"
        );
        let queue = find(events, is_queue).expect("删除后应报队列快照");
        let titles: Vec<_> = queue.items.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(titles, vec!["二", "三"]);
        assert_eq!(queue.current, Some(0), "当前项跟着左移一格");
        assert!(worker.audio_on);
        assert_eq!(worker.player.now_playing().unwrap().title, "二");
    }

    #[test]
    fn removing_the_current_entry_lands_on_the_next_one() {
        let fake = Fake {
            tracks: vec![track("1", "一"), track("2", "二"), track("3", "三")],
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Search { query: "q".into() });
        worker.handle(Command::PlayFrom {
            list: ListKind::Results,
            index: 1,
        });
        drain(&rx);
        worker.handle(Command::RemoveFromQueue { index: 1 });
        let events = drain(&rx);
        assert_eq!(find(events.clone(), is_playing).unwrap().title, "三");
        let queue = find(events, is_queue).unwrap();
        assert_eq!(queue.items.len(), 2);
        assert_eq!(queue.current, Some(1));
        assert!(worker.audio_on);
    }

    #[test]
    fn clearing_the_queue_stops_and_reports_empty() {
        let fake = Fake {
            tracks: vec![track("1", "一"), track("2", "二")],
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Search { query: "q".into() });
        worker.handle(Command::PlayFrom {
            list: ListKind::Results,
            index: 0,
        });
        drain(&rx);
        worker.handle(Command::ClearQueue);
        let events = drain(&rx);
        assert!(events.iter().any(|e| matches!(e, Event::Stopped)));
        let queue = find(events, is_queue).expect("清空后应报一次空队列");
        assert!(queue.items.is_empty());
        assert_eq!(queue.current, None);
        assert!(!worker.audio_on);
        assert!(worker.player.now_playing().is_none());
    }

    #[test]
    fn remove_out_of_bounds_is_a_warning_and_leaves_the_queue_alone() {
        let fake = Fake {
            tracks: vec![track("1", "一")],
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Search { query: "q".into() });
        worker.handle(Command::PlayFrom {
            list: ListKind::Results,
            index: 0,
        });
        drain(&rx);
        worker.handle(Command::RemoveFromQueue { index: 5 });
        let events = drain(&rx);
        assert!(events.iter().any(|e| matches!(
            e,
            Event::Notice {
                level: NoticeLevel::Error,
                ..
            }
        )));
        assert!(!events.iter().any(|e| matches!(e, Event::Stopped)));
        assert!(worker.audio_on);
        let queue = find(events, is_queue).unwrap();
        assert_eq!(queue.items.len(), 1);
        assert_eq!(queue.current, Some(0));
    }

    #[test]
    fn enqueue_appends_a_row_without_touching_the_playing_one() {
        let fake = Fake {
            tracks: vec![track("1", "一"), track("2", "二"), track("3", "三")],
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Search { query: "q".into() });
        worker.handle(Command::PlayFrom {
            list: ListKind::Results,
            index: 0,
        });
        drain(&rx);
        worker.handle(Command::Enqueue {
            list: ListKind::Results,
            index: 1,
        });
        let events = drain(&rx);
        // 在播的那首一句台词都不改:不重播 Playing,也不 Stopped。
        assert!(find(events.clone(), is_playing).is_none());
        assert!(!events.iter().any(|e| matches!(e, Event::Stopped)));
        let queue = find(events, is_queue).expect("追加后应报一次队列");
        let titles: Vec<_> = queue.items.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(titles, vec!["一", "二", "三", "二"], "只往队尾接一节");
        assert_eq!(queue.current, Some(0), "落点还在原来那首");
        assert!(worker.audio_on);
    }

    #[test]
    fn enqueue_into_an_empty_queue_lines_up_but_stays_paused() {
        let fake = Fake {
            tracks: vec![track("1", "一"), track("2", "二")],
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Search { query: "q".into() });
        drain(&rx);
        worker.handle(Command::Enqueue {
            list: ListKind::Results,
            index: 1,
        });
        let events = drain(&rx);
        let queue = find(events, is_queue).expect("排好队就得报上来");
        assert_eq!(queue.items.len(), 1);
        assert_eq!(queue.current, Some(0), "只是排好了等着");
        assert!(worker.player.now_playing().is_none(), "没起播");
        assert!(!worker.audio_on, "不能替用户把声音开出来");
    }

    #[test]
    fn enqueue_a_row_that_slipped_away_only_warns() {
        let fake = Fake {
            tracks: vec![track("1", "一")],
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Search { query: "q".into() });
        drain(&rx);
        worker.handle(Command::Enqueue {
            list: ListKind::Results,
            index: 7,
        });
        let events = drain(&rx);
        assert!(events.iter().any(|e| matches!(
            e,
            Event::Notice {
                level: NoticeLevel::Warn,
                ..
            }
        )));
        assert!(
            !events.iter().any(|e| matches!(e, Event::Queue(_))),
            "什么也没加,就不该报队列"
        );
        assert_eq!(worker.player.queue_len(), 0);
    }

    #[test]
    fn favoriting_a_row_reports_the_flag_and_survives_a_reload() {
        let fake = Fake {
            tracks: vec![track("1", "一"), track("2", "二")],
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Search { query: "q".into() });
        let events = drain(&rx);
        // 列表一到手就附带一份收藏标记,行上的心形不用从默认值开始猜。
        let flags = find(events, |ev| match ev {
            Event::FavoriteFlags { list, keys } => Some((list, keys)),
            _ => None,
        })
        .expect("搜索结果应伴随收藏标记");
        assert_eq!(flags.0, ListKind::Results);
        assert!(flags.1.is_empty(), "还没收藏过");
        worker.handle(Command::ToggleFavoriteTrack {
            list: ListKind::Results,
            index: 1,
        });
        let events = drain(&rx);
        let key = favorite_key(&worker.results[1]);
        assert!(events.iter().any(|e| matches!(
            e,
            Event::FavoriteFlag { key: k, favorite: true } if *k == key
        )));
        assert!(worker.is_favorited(&worker.results[1].clone()), "已落库");
        // 重读收藏列:那一行应当就在里面,标记也跟着整列重报。
        worker.handle(Command::LoadFavorites);
        let events = drain(&rx);
        let done = find(events.clone(), |ev| match ev {
            Event::FavoritesDone { tracks } => Some(tracks),
            _ => None,
        })
        .expect("应报收藏列表");
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].title, "二");
        let flags = find(events, |ev| match ev {
            Event::FavoriteFlags { list, keys } => Some((list, keys)),
            _ => None,
        })
        .unwrap();
        assert_eq!(flags.0, ListKind::Favorites);
        assert_eq!(flags.1, vec![favorite_key(&done[0])]);
    }

    #[test]
    fn unfavoriting_a_row_drops_it_from_the_favorites_column() {
        let fake = Fake {
            tracks: vec![track("1", "一"), track("2", "二")],
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Search { query: "q".into() });
        worker.handle(Command::ToggleFavoriteTrack {
            list: ListKind::Results,
            index: 0,
        });
        worker.handle(Command::ToggleFavoriteTrack {
            list: ListKind::Results,
            index: 1,
        });
        worker.handle(Command::LoadFavorites);
        drain(&rx);
        // 收藏列的次序由库里定,测试不猜:拿实际那一行的平台 id 去对后续断言。
        let gone = worker.favorites[0].id.clone();
        worker.handle(Command::ToggleFavoriteTrack {
            list: ListKind::Favorites,
            index: 0,
        });
        let events = drain(&rx);
        let done = find(events.clone(), |ev| match ev {
            Event::FavoritesDone { tracks } => Some(tracks),
            _ => None,
        })
        .expect("收藏列变了就要重报");
        let ids: Vec<_> = done.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(done.len(), 1);
        assert!(!ids.contains(&gone.as_str()), "取消的那行当场从列里消失");
        assert_eq!(worker.favorites.len(), 1);
        assert_eq!(worker.favorite_ids.len(), 1);
        let left = worker
            .player
            .library()
            .recording_for_source("huawei", ids[0])
            .unwrap()
            .expect("留下的那行应还在库里");
        assert_eq!(worker.favorite_ids, vec![left]);
        assert!(
            events.iter().any(|e| matches!(
                e,
                Event::FavoriteFlags { list: ListKind::Favorites, keys } if keys.len() == 1
            )),
            "整列重报一次,留下的那行仍得是亮着"
        );
    }

    #[test]
    fn favoriting_the_playing_row_also_moves_the_player_bar_heart() {
        let fake = Fake {
            tracks: vec![track("1", "一"), track("2", "二")],
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Search { query: "q".into() });
        worker.handle(Command::PlayFrom {
            list: ListKind::Results,
            index: 0,
        });
        drain(&rx);
        worker.handle(Command::ToggleFavoriteTrack {
            list: ListKind::Results,
            index: 0,
        });
        let events = drain(&rx);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::FavoriteFlag { favorite: true, .. }))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::FavoriteToggled(true))),
            "在播那首的心形得跟着变,不然得等下一次重发 Playing"
        );
        // 另一行则只动列,不该把在播状态带出来。
        drain(&rx);
        worker.handle(Command::ToggleFavoriteTrack {
            list: ListKind::Results,
            index: 1,
        });
        let events = drain(&rx);
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, Event::FavoriteToggled(true)))
        );
    }

    #[test]
    fn mode_cycles_through_the_four_positions() {
        let (mut worker, rx, _, _) = harness(Some(Fake::default()));
        worker.emit_mode();
        assert_eq!(
            find(drain(&rx), |ev| match ev {
                Event::PlayMode(m) => Some(m),
                _ => None,
            }),
            Some(PlayMode::Sequential)
        );
        // 一颗键走四拍:顺序 → 列表循环 → 单曲循环 → 随机 → 顺序。每拍只报一条,
        // 界面上不会出现「随机与循环同时亮」这种画不出来的状态。
        for expect in [
            PlayMode::ListLoop,
            PlayMode::OneLoop,
            PlayMode::Shuffle,
            PlayMode::Sequential,
        ] {
            worker.handle(Command::CyclePlayMode);
            assert_eq!(
                find(drain(&rx), |ev| match ev {
                    Event::PlayMode(m) => Some(m),
                    _ => None,
                }),
                Some(expect),
                "该走到 {expect:?} 那一档"
            );
        }
        // 四拍回到原点:循环一圈等于没切。
        assert_eq!(worker.player.mode(), PlayerMode::Sequential);
    }

    #[test]
    fn quality_switches_from_the_next_track_on() {
        let (mut worker, rx, _, _) = harness(Some(Fake::default()));
        worker.emit_quality();
        assert_eq!(
            find(drain(&rx), |ev| match ev {
                Event::Quality(q) => Some(q),
                _ => None,
            }),
            Some(Quality::Standard),
            "开机就该报一次当前档位,界面不能停在默认值上"
        );
        worker.handle(Command::CycleQuality);
        assert_eq!(
            find(drain(&rx), |ev| match ev {
                Event::Quality(q) => Some(q),
                _ => None,
            }),
            Some(Quality::Lossless)
        );
        // 改的是解析地址时用的偏好,手上这一首不会被重新起播。
        assert_eq!(worker.player.quality(), "lossless");
    }

    #[test]
    fn next_at_the_end_of_a_sequential_queue_stops() {
        let fake = Fake {
            tracks: vec![track("1", "一")],
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Search { query: "q".into() });
        worker.handle(Command::PlayFrom {
            list: ListKind::Results,
            index: 0,
        });
        drain(&rx);
        worker.handle(Command::Next);
        let events = drain(&rx);
        assert!(
            events.iter().any(|e| matches!(e, Event::Stopped)),
            "顺序模式到尾应停止"
        );
        assert!(!worker.audio_on);
    }

    #[test]
    fn seek_and_volume_are_bounded() {
        let fake = Fake {
            tracks: vec![track("1", "一")],
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Search { query: "q".into() });
        worker.handle(Command::PlayFrom {
            list: ListKind::Results,
            index: 0,
        });
        drain(&rx);
        worker.handle(Command::Seek { secs: f64::NAN });
        // 墙钟在走,只能断定「回到零点附近」,不能拿精确零值卡它。
        assert!(
            worker.player.position_secs() < 0.5,
            "NaN 不该漏进播放器: {:?}",
            worker.player.position_secs()
        );
        // 上面那次 seek 也发过一条 Position,不先抽干就会拿旧的那条当结论。
        drain(&rx);
        worker.handle(Command::Seek { secs: 20.0 });
        let events = drain(&rx);
        let jumped = find(events, |ev| match ev {
            Event::Position { secs } => Some(secs),
            _ => None,
        })
        .expect("拖动后应回显位置");
        assert!((jumped - 20.0).abs() < 0.5, "应落在拖动目标附近: {jumped}");
        worker.handle(Command::Volume { value: 9.0 });
        assert_eq!(worker.player.volume(), 1.0);
    }

    #[test]
    fn favorite_toggle_flips_the_local_flag_only() {
        let fake = Fake {
            tracks: vec![track("1", "一")],
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Search { query: "q".into() });
        worker.handle(Command::PlayFrom {
            list: ListKind::Results,
            index: 0,
        });
        drain(&rx);
        worker.handle(Command::ToggleFavorite);
        let events = drain(&rx);
        assert_eq!(
            find(events, |ev| match ev {
                Event::FavoriteToggled(on) => Some(on),
                _ => None,
            }),
            Some(true)
        );
        assert!(
            worker
                .player
                .is_favorite(worker.player.now_playing().unwrap().recording_id)
                .unwrap()
        );
        // 再点一次取消。
        worker.handle(Command::ToggleFavorite);
        assert_eq!(
            find(drain(&rx), |ev| match ev {
                Event::FavoriteToggled(on) => Some(on),
                _ => None,
            }),
            Some(false)
        );
    }

    #[test]
    fn favorite_without_playback_is_a_warning() {
        let (mut worker, rx, _, _) = harness(Some(Fake::default()));
        worker.handle(Command::ToggleFavorite);
        assert!(drain(&rx).iter().any(|e| matches!(
            e,
            Event::Notice {
                level: NoticeLevel::Warn,
                ..
            }
        )));
    }

    #[test]
    fn import_walks_pages_then_marks_favorites() {
        let mut fake = Fake::default();
        let calls = fake.trace();
        fake.pages = vec![
            ImportPage {
                tracks: vec![track("a", "甲"), track("b", "乙")],
                next_cursor: "p2".into(),
                ..Default::default()
            },
            ImportPage {
                tracks: vec![track("c", "丙")],
                next_cursor: String::new(),
                ..Default::default()
            },
        ];
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::ImportFavorites);
        let events = drain(&rx);
        let done = find(events.clone(), |ev| match ev {
            Event::ImportDone {
                created,
                updated,
                total,
                remote_deleted,
            } => Some((created, updated, total, remote_deleted)),
            _ => None,
        })
        .expect("应有导入结果");
        assert_eq!((done.0, done.1, done.2), (3, 0, 3), "全是新增");
        assert!(!done.3);
        // 两页都取过,第二页带着游标。
        let log = trace_of(&calls);
        assert!(log.contains(&"import:0".to_string()) && log.contains(&"import:1".to_string()));
        // 快照里的三条都成了本地收藏,收藏列表随之刷新。
        assert_eq!(worker.favorite_ids.len(), 3);
        assert_eq!(worker.favorites.len(), 3);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::FavoritesDone { tracks } if tracks.len() == 3))
        );
    }

    #[test]
    fn import_failure_leaves_the_library_untouched() {
        // 只给一页且带 nextCursor:下一页直接报错,快照不完整,不该提交。
        let fake = Fake {
            pages: vec![ImportPage {
                tracks: vec![track("a", "甲")],
                next_cursor: "p2".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::ImportFavorites);
        let events = drain(&rx);
        assert!(events.iter().any(|e| matches!(
            e,
            Event::Notice {
                level: NoticeLevel::Error,
                ..
            }
        )));
        assert_eq!(
            worker.player.library().list_favorites().unwrap().len(),
            0,
            "未提交则库不变"
        );
        assert!(worker.favorite_ids.is_empty());
    }

    #[test]
    fn favorites_can_be_queued_without_reingesting() {
        let fake = Fake {
            tracks: vec![track("a", "甲"), track("b", "乙")],
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Search { query: "q".into() });
        worker.handle(Command::PlayFrom {
            list: ListKind::Results,
            index: 0,
        });
        worker.handle(Command::ToggleFavorite);
        drain(&rx);
        worker.handle(Command::LoadFavorites);
        let events = drain(&rx);
        let favs = find(events, |ev| match ev {
            Event::FavoritesDone { tracks } => Some(tracks),
            _ => None,
        })
        .expect("应列出本地收藏");
        assert_eq!(favs.len(), 1);
        assert_eq!(worker.favorite_ids.len(), 1);
        // 从收藏建队:直接用已存的录音 ID,不再走入库。
        worker.handle(Command::PlayFrom {
            list: ListKind::Favorites,
            index: 0,
        });
        let playing = find(drain(&rx), is_playing).expect("应能起播");
        assert_eq!(playing.title, "甲");
        assert_eq!(playing.source, "huawei");
    }

    #[test]
    fn history_records_a_play_and_clears_whole_column() {
        let fake = Fake {
            tracks: vec![track("a", "甲"), track("b", "乙")],
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Search { query: "q".into() });
        drain(&rx);
        // 记账挂在「真的响了」那条路上,不是挂在点击上:所以得先起播,再问历史。
        worker.handle(Command::PlayFrom {
            list: ListKind::Results,
            index: 1,
        });
        drain(&rx);
        worker.handle(Command::LoadHistory);
        let items = history_done(drain(&rx));
        assert_eq!(items.len(), 1, "只播过一首就该只有一行");
        assert_eq!(items[0].track.title, "乙");
        // 再播另一首:同一首反复播不占两行,不同的歌才各占一行,后播的在前。
        worker.handle(Command::PlayFrom {
            list: ListKind::Results,
            index: 1,
        });
        worker.handle(Command::PlayFrom {
            list: ListKind::Results,
            index: 0,
        });
        drain(&rx);
        worker.handle(Command::LoadHistory);
        let items = history_done(drain(&rx));
        assert_eq!(items.len(), 2, "反复播同一首不能长出第三行");
        assert_eq!(items[0].track.title, "甲");
        // 从这一列建队读的是已存的录音 ID,不必拿曲目反查入库。
        worker.handle(Command::PlayFrom {
            list: ListKind::History,
            index: 1,
        });
        let playing = find(drain(&rx), is_playing).expect("历史行也应能起播");
        assert_eq!(playing.title, "乙");
        // 清空:整列报空,下次再读也还是空 —— 曲库里的歌一首不少。
        worker.handle(Command::ClearHistory);
        let items = history_done(drain(&rx));
        assert!(items.is_empty(), "清空后该报回一个空列");
        worker.handle(Command::LoadHistory);
        assert!(history_done(drain(&rx)).is_empty());
    }

    /// 从一堆事件里拣出那份最近播放快照。测的是「引擎报没报」,不预设它报在第几个。
    fn history_done(events: Vec<Event>) -> Vec<HistoryItem> {
        events
            .into_iter()
            .find_map(|ev| match ev {
                Event::HistoryDone { items } => Some(items),
                _ => None,
            })
            .expect("引擎没报最近播放的快照")
    }

    #[test]
    fn login_success_reports_signed_in_and_closes_the_card() {
        let fake = Fake {
            login: Arc::new(Mutex::new(Some(AuthResult {
                succeeded: true,
                persisted: true,
                status: AuthStatus {
                    state: AuthState::SignedIn,
                    ..Default::default()
                },
                error_code: None,
                error_message: None,
            }))),
            ..Default::default()
        };
        let calls = fake.trace();
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Login);
        let events = drain(&rx);
        assert_eq!(
            find(events.clone(), |ev| match ev {
                Event::Auth(s) => Some(s.state),
                _ => None,
            }),
            Some(AuthState::SignedIn)
        );
        assert_eq!(
            find(events.clone(), |ev| match ev {
                Event::LoginDone { succeeded } => Some(succeeded),
                _ => None,
            }),
            Some(true)
        );
        // 用的是 descriptor 里声明的登录方式;而用户主动点的这一场必须是有窗口的。
        assert!(trace_of(&calls).contains(&"login:webview:loud".to_string()));
    }

    #[test]
    fn login_failure_still_closes_the_card_and_refreshes_status() {
        let fake = Fake {
            login_err: Arc::new(Mutex::new(true)),
            ..Default::default()
        };
        let calls = fake.trace();
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Login);
        let events = drain(&rx);
        assert_eq!(
            find(events.clone(), |ev| match ev {
                Event::LoginDone { succeeded } => Some(succeeded),
                _ => None,
            }),
            Some(false)
        );
        let notices: Vec<_> = events.into_iter().filter_map(is_notice).collect();
        assert!(
            notices.iter().any(|(l, _)| *l == NoticeLevel::Error),
            "失败要说清楚: {notices:?}"
        );
        let log = trace_of(&calls);
        assert!(
            log.iter().any(|c| c == "status"),
            "失败后应刷新登录态: {log:?}"
        );
    }

    /// 一张被平台判死的票该换来一次新的授权,而不是一句「请你去登录」。
    /// 谈的过程在另一条线程上,所以只能等流水里出现那一枪。
    #[test]
    fn a_dead_ticket_reopens_the_auth_window_on_its_own() {
        let fake = Fake {
            tracks: vec![track("t1", "要登录的歌")],
            login_dead: Arc::new(Mutex::new(true)),
            login: Arc::new(Mutex::new(Some(AuthResult {
                succeeded: true,
                persisted: true,
                status: AuthStatus {
                    state: AuthState::SignedIn,
                    ..Default::default()
                },
                error_code: None,
                error_message: None,
            }))),
            ..Default::default()
        };
        let dead = fake.login_dead.clone();
        let calls = fake.trace();
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Search { query: "q".into() });
        worker.handle(Command::PlayFrom {
            list: ListKind::Results,
            index: 0,
        });
        let events = drain(&rx);
        assert!(
            events.iter().any(|e| matches!(
                e,
                Event::Notice { message, .. } if message.contains("自动静默续期")
            )),
            "判死当场就该自己去谈一次: {events:?}"
        );
        // 自动那一场递的是「用户不在场」:丢了它,宿主只会无条件弹窗口。
        wait_until(|| trace_of(&calls).contains(&"login:webview:quiet".to_string()));
        // 谈的过程中不许再开第二场,也不许手动那一次插进来:回调只有一个,多一个窗口就多一份顶替。
        worker.auto_login(AutoLogin::Expired);
        worker.handle(Command::Login);
        assert_eq!(login_calls(&trace_of(&calls)), 1);
        let events = drain(&rx);
        assert!(
            events.iter().any(|e| matches!(
                e,
                Event::Notice { message, .. } if message.contains("先把当前这个窗口走完")
            )),
            "手动那一次得被挡住: {events:?}"
        );
        // 回执由心跳收:收下之后假源也该换到新票了。
        wait_reply(&mut worker);
        assert!(!*dead.lock().unwrap(), "谈成了就不该还被判死");
        let events = drain(&rx);
        assert_eq!(
            find(events.clone(), |ev| match ev {
                Event::LoginDone { succeeded } => Some(succeeded),
                _ => None,
            }),
            Some(true)
        );
        let playing = find(events, is_playing).expect("票换回来了就该接着放");
        assert_eq!(playing.title, "要登录的歌");
    }

    /// 自动重登失败后不能接着再试:一次授权要用户扫一次码,连弹几个窗口只是骚扰。
    #[test]
    fn a_failed_auto_login_waits_out_the_cooldown_before_trying_again() {
        let fake = Fake {
            tracks: vec![track("t1", "要登录的歌")],
            login_dead: Arc::new(Mutex::new(true)),
            login: Arc::new(Mutex::new(Some(AuthResult {
                succeeded: false,
                persisted: false,
                status: AuthStatus {
                    state: AuthState::Expired,
                    ..Default::default()
                },
                error_code: None,
                error_message: Some("用户取消了授权".to_string()),
            }))),
            ..Default::default()
        };
        let calls = fake.trace();
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.auto_login(AutoLogin::Expired);
        wait_reply(&mut worker);
        let events = drain(&rx);
        assert_eq!(
            find(events.clone(), |ev| match ev {
                Event::LoginDone { succeeded } => Some(succeeded),
                _ => None,
            }),
            Some(false)
        );
        let notices: Vec<_> = events.into_iter().filter_map(is_notice).collect();
        assert!(
            notices
                .iter()
                .any(|(_, m)| m.contains("可在账号页手动登录") && m.contains("用户取消了授权")),
            "失败了得说清下一步与原因: {notices:?}"
        );
        // 回执已经收下,但冷却窗没过:再撞一次也不重开。
        assert!(worker.login_reply.is_none());
        worker.auto_login(AutoLogin::Expired);
        assert_eq!(login_calls(&trace_of(&calls)), 1);
        assert!(worker.auto_login_at.is_some(), "试过就得记账");
    }

    /// 不受理登录的音源(纯离线桩那一类)不能白弹一个窗口。
    #[test]
    fn a_source_that_takes_no_login_is_not_asked_to_authenticate() {
        let mut fake = Fake::default();
        fake.desc.capabilities.login_kinds.clear();
        let calls = fake.trace();
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.auto_login(AutoLogin::Expired);
        assert!(drain(&rx).is_empty(), "不该弹窗口也不该说一句空话");
        assert!(worker.login_reply.is_none(), "没起跑就不能占着回执箱");
        assert_eq!(login_calls(&trace_of(&calls)), 0);
    }

    /// 音源回的那串到期时刻得能折成一个能算减法的数。折不动就当它没说。
    #[test]
    fn an_expiry_string_becomes_a_countdown_or_nothing_at_all() {
        assert_eq!(expiry_secs(None), None);
        assert_eq!(expiry_secs(Some("")), None);
        assert_eq!(expiry_secs(Some("an hour or so")), None);
        // 同一个瞬间写成两个时区,折出来的秒数必须一模一样:提前量算的是差,不是局部时间。
        assert_eq!(
            expiry_secs(Some("2026-12-05T08:30:00+08:00")),
            expiry_secs(Some("2026-12-05T00:30:00Z"))
        );
        assert!(expiry_secs(Some("2026-12-05T00:30:00Z")).is_some());
    }

    /// 票只剩十分钟而歌正在放:引擎不等播放撞上判死,自己先去谈一次重登。
    #[test]
    fn a_ticket_about_to_expire_while_playing_is_renewed_early() {
        let at = Utc::now().timestamp() + 600;
        let fake = Fake {
            tracks: vec![track("t1", "正在放的歌")],
            status: AuthStatus {
                state: AuthState::SignedIn,
                expires_at: Some(rfc_at(at)),
                ..Default::default()
            },
            login: Arc::new(Mutex::new(Some(AuthResult {
                succeeded: true,
                persisted: true,
                status: AuthStatus {
                    state: AuthState::SignedIn,
                    expires_at: Some(rfc_at(at + 3600)),
                    ..Default::default()
                },
                error_code: None,
                error_message: None,
            }))),
            ..Default::default()
        };
        let calls = fake.trace();
        let (mut worker, rx, _, _) = harness(Some(fake));
        // 开场那一读就该把到期时刻记进账上,否则心跳永远有个盲区。
        worker.announce();
        assert_eq!(worker.auth_expires_at, Some(at));
        worker.handle(Command::Search { query: "q".into() });
        worker.handle(Command::PlayFrom {
            list: ListKind::Results,
            index: 0,
        });
        assert!(worker.player.now_playing().is_some(), "得先真的有歌在放");
        drain(&rx);
        worker.tick();
        let events = drain(&rx);
        assert!(
            events.iter().any(|e| matches!(
                e,
                Event::Notice { message, .. } if message.contains("登录快到期")
            )),
            "还剩十分钟就该提前去谈: {events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(
                e,
                Event::Notice { message, .. } if message.contains("登录失效")
            )),
            "票还没死,措辞不该说得像出了故障: {events:?}"
        );
        wait_until(|| trace_of(&calls).contains(&"login:webview:quiet".to_string()));
    }

    /// 还有大半张票、或者根本没在放:都不该把浏览器弹出来。提前谈只在两头都成立时才成立。
    #[test]
    fn a_fresh_ticket_and_an_idle_player_both_leave_the_browser_alone() {
        let far = Utc::now().timestamp() + 3600;
        let calls = {
            let fake = Fake {
                tracks: vec![track("t1", "正在放的歌")],
                status: AuthStatus {
                    state: AuthState::SignedIn,
                    expires_at: Some(rfc_at(far)),
                    ..Default::default()
                },
                ..Default::default()
            };
            let calls = fake.trace();
            let (mut worker, rx, _, _) = harness(Some(fake));
            worker.announce();
            worker.handle(Command::Search { query: "q".into() });
            worker.handle(Command::PlayFrom {
                list: ListKind::Results,
                index: 0,
            });
            assert!(worker.player.now_playing().is_some());
            worker.tick();
            drain(&rx);
            assert_eq!(login_calls(&trace_of(&calls)), 0, "票还多得是,弹什么窗口");
            calls
        };
        // 快到期但一首都没在放:等用户真要点开什么再说。
        let fake = Fake {
            tracks: vec![track("t1", "正在放的歌")],
            status: AuthStatus {
                state: AuthState::SignedIn,
                expires_at: Some(rfc_at(Utc::now().timestamp() + 120)),
                ..Default::default()
            },
            ..Default::default()
        };
        let idle_calls = fake.trace();
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.announce();
        assert_eq!(login_calls(&trace_of(&calls)), 0);
        worker.tick();
        assert!(worker.login_reply.is_none(), "没在放歌就不该占着回执箱");
        assert!(
            drain(&rx)
                .iter()
                .all(|e| !matches!(e, Event::Notice { .. }))
        );
        assert_eq!(login_calls(&trace_of(&idle_calls)), 0);
    }

    #[test]
    fn logout_clears_the_host_namespace() {
        let (mut worker, rx, host, _) = harness(Some(Fake::default()));
        let token = host.tokens().issue("huawei");
        host.session_set("huawei", "session", "aGk=", 0, &token)
            .unwrap();
        assert!(host.namespace_bytes("huawei") > 0);
        worker.handle(Command::Logout);
        let events = drain(&rx);
        assert_eq!(
            find(events, |ev| match ev {
                Event::Auth(s) => Some(s.state),
                _ => None,
            }),
            Some(AuthState::SignedOut)
        );
        assert_eq!(host.namespace_bytes("huawei"), 0, "退出后不该留凭据");
        assert!(host.session_list("huawei").unwrap().is_empty());
    }

    #[test]
    fn verify_echoes_whatever_the_source_says() {
        let fake = Fake {
            status: AuthStatus {
                state: AuthState::Expired,
                ..Default::default()
            },
            ..Default::default()
        };
        let calls = fake.trace();
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Verify);
        let events = drain(&rx);
        assert_eq!(
            find(events, |ev| match ev {
                Event::Auth(s) => Some(s.state),
                _ => None,
            }),
            Some(AuthState::Expired)
        );
        assert!(trace_of(&calls).contains(&"verify".to_string()));
    }

    #[test]
    fn startup_probe_runs_whenever_credentials_are_still_on_hand() {
        let live = Ok(AuthStatus {
            state: AuthState::SignedIn,
            account_key: Some("huawei:u1".into()),
            ..Default::default()
        });
        assert!(worth_probing(&live), "登着才值得联网认一次");

        // 本地判过期的更该问:插件手里若有 refresh_token,这一枪能把它救回来。
        let expired = Ok(AuthStatus {
            state: AuthState::Expired,
            account_key: Some("huawei:u1".into()),
            ..Default::default()
        });
        assert!(worth_probing(&expired), "过期不等于没救");

        for (state, key) in [
            (AuthState::SignedOut, Some("huawei:u1")),
            (AuthState::Expired, None),
            (AuthState::Unknown, Some("huawei:u1")),
        ] {
            let snapshot = Ok(AuthStatus {
                state,
                account_key: key.map(str::to_string),
                ..Default::default()
            });
            assert!(!worth_probing(&snapshot), "{state:?} 配 {key:?} 不该去白跑");
        }
        assert!(!worth_probing(&Err(SourceError::Other(
            "插件没起来".into()
        ))));
    }

    #[test]
    fn a_renewed_session_gets_written_back_before_it_is_reported() {
        // 校验把 token 续上了,内存那份就与宿主不一致:得趁有写令牌补一刀。
        let fake = Fake {
            status: AuthStatus {
                state: AuthState::SignedIn,
                account_key: Some("huawei:u1".into()),
                ephemeral: Some(true),
                ..Default::default()
            },
            persist_ok: true,
            ..Default::default()
        };
        let events = auth_probe_events(&fake);
        assert_eq!(events.len(), 1);
        assert!(
            matches!(&events[0], Event::Auth(s) if s.ephemeral == Some(false)),
            "补写成了就不能再说只在内存里"
        );
        assert!(trace_of(&fake.calls).contains(&"persist".to_string()));

        // 补写失败也不能谎报落盘:凭据还能用,下次还有机会。
        let stale = Fake {
            status: AuthStatus {
                state: AuthState::SignedIn,
                ephemeral: Some(true),
                ..Default::default()
            },
            ..Default::default()
        };
        let events = auth_probe_events(&stale);
        assert!(matches!(&events[0], Event::Auth(s) if s.ephemeral == Some(true)));

        // 本来就落过盘的,一枚令牌都不该多签。
        let tidy = Fake {
            status: AuthStatus {
                state: AuthState::SignedIn,
                ephemeral: Some(false),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(auth_probe_events(&tidy).len(), 1);
        assert!(!trace_of(&tidy.calls).contains(&"persist".to_string()));
    }

    #[test]
    fn startup_probe_relays_only_confirmed_states() {
        // 过期:改口 + 一句人话,不然用户只会觉得收藏无故空了。
        let fake = Fake {
            status: AuthStatus {
                state: AuthState::Expired,
                ..Default::default()
            },
            ..Default::default()
        };
        let events = auth_probe_events(&fake);
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0],
            Event::Auth(s) if s.state == AuthState::Expired
        ));
        assert!(matches!(
            &events[1],
            Event::Notice {
                level: NoticeLevel::Warn,
                ..
            }
        ));

        // 仍然有效:只刷状态,不打扰。
        let fake = Fake {
            status: AuthStatus {
                state: AuthState::SignedIn,
                ..Default::default()
            },
            ..Default::default()
        };
        let events = auth_probe_events(&fake);
        assert_eq!(events.len(), 1);
        assert!(matches!(&events[0], Event::Auth(s) if s.state == AuthState::SignedIn));

        // 说不准也要如实上墙:顶着旧的「已登录」就是骗人,但提示得留有余地。
        let fake = Fake {
            status: AuthStatus {
                state: AuthState::Unknown,
                ..Default::default()
            },
            ..Default::default()
        };
        let events = auth_probe_events(&fake);
        assert_eq!(events.len(), 2);
        assert!(matches!(&events[0], Event::Auth(s) if s.state == AuthState::Unknown));
        assert!(matches!(
            &events[1],
            Event::Notice {
                level: NoticeLevel::Info,
                ..
            }
        ));

        // 未登录没有新东西要说,一句提示都不该弹。
        let fake = Fake {
            status: AuthStatus {
                state: AuthState::SignedOut,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(auth_probe_events(&fake).is_empty());
    }

    #[test]
    fn capability_names_follow_the_descriptor() {
        let mut desc = Descriptor {
            capabilities: Capabilities {
                search: true,
                resolve: true,
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(capability_names(&desc), vec!["search", "resolve"]);
        desc.capabilities = Capabilities::default();
        assert!(capability_names(&desc).is_empty());
    }

    #[test]
    fn run_ids_are_unique_within_a_process() {
        let a = next_run_id();
        let b = next_run_id();
        assert_ne!(a, b);
        assert!(a.starts_with("fav-") && b.starts_with("fav-"));
    }

    #[test]
    fn artist_line_falls_back_when_there_is_none() {
        assert_eq!(artist_line(&[]), "未知歌手");
        assert_eq!(
            artist_line(&[
                Artist {
                    name: "甲".into(),
                    ..Default::default()
                },
                Artist {
                    name: "乙".into(),
                    ..Default::default()
                }
            ]),
            "甲 / 乙"
        );
    }

    #[test]
    fn engine_handle_sends_and_shuts_down_cleanly() {
        // 用真线程跑一遍假源:验证通道与线程收尾,不留悬线程。
        let (cmd_tx, cmd_rx) = unbounded::<Command>();
        let (ev_tx, ev_rx) = unbounded();
        let host = Arc::new(AppHost::in_memory());
        host.attach(ev_tx.clone());
        let arc = Arc::new(Fake::default());
        let mut player = Player::with_sink(
            Library::open_in_memory().unwrap(),
            Box::new(ClockSink::new()),
        );
        player.register_source(arc.clone() as Arc<dyn PlayableSource>);
        let worker = Worker {
            player,
            source: Some(arc as Arc<dyn SourceExtras>),
            host,
            source_id: "huawei".to_string(),
            results: Vec::new(),
            playlist_tracks: Vec::new(),
            discover: Vec::new(),
            favorite_ids: Vec::new(),
            favorites: Vec::new(),
            history_ids: Vec::new(),
            history: Vec::new(),
            owned_id: None,
            owned_name: String::new(),
            owned_ids: Vec::new(),
            owned_tracks: Vec::new(),
            audio_on: false,
            // 内存库里没存过会话:测试从一张白纸起步,要模拟「上次退出」就自己先 set_pref。
            resume: None,
            dirty_prefs: false,
            saved_secs: 0,
            length_fixed_for: None,
            auto_skips: 0,
            login_reply: None,
            auto_login_at: None,
            auth_expires_at: None,
            cmd: cmd_rx,
            tx: ev_tx,
        };
        let join = std::thread::spawn(move || worker.run());
        assert!(cmd_tx.send(Command::LoadPlaylists).is_ok());
        std::thread::sleep(Duration::from_millis(120));
        drop(cmd_tx);
        join.join().expect("线程应正常退出");
        let events = drain(&ev_rx);
        assert!(events.iter().any(|e| matches!(e, Event::Connected { .. })));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::PlaylistsDone { .. }))
        );
    }

    /// 从事件里抓出自建歌单的名单。
    fn owned_list(events: Vec<Event>) -> Vec<OwnedPlaylist> {
        find(events, |ev| match ev {
            Event::OwnedPlaylists { items } => Some(items),
            _ => None,
        })
        .expect("改过歌单就该重发一次名单")
    }

    /// 从事件里抓开展开中的那一列。
    fn owned_done(events: &[Event]) -> Option<(i64, &str, &Vec<Track>)> {
        events.iter().find_map(|ev| match ev {
            Event::OwnedPlaylistDone { id, name, tracks } => Some((*id, name.as_str(), tracks)),
            _ => None,
        })
    }

    #[test]
    fn creating_a_playlist_lands_in_the_library_and_opens_it() {
        let (mut worker, rx, _, _) = harness(Some(Fake::default()));
        worker.handle(Command::CreatePlaylist {
            name: " 夜里听的 ".into(),
        });
        let events = drain(&rx);
        // 名字两头空白得削掉再入库,否则名单里会出现一对看不出差别的双份。
        let (_, name, tracks) = owned_done(&events).expect("建完应把它展开");
        assert_eq!(name, "夜里听的");
        assert!(tracks.is_empty(), "新建就是空单,库里也允许它存在");
        let listed = owned_list(events);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].count, 0);
    }

    #[test]
    fn an_empty_name_never_reaches_the_library() {
        let (mut worker, rx, _, _) = harness(Some(Fake::default()));
        worker.handle(Command::CreatePlaylist { name: "   ".into() });
        let events = drain(&rx);
        assert!(owned_done(&events).is_none(), "空名不该建出一张看不见的单");
        assert!(events.iter().any(|e| matches!(
            e,
            Event::Notice {
                level: NoticeLevel::Warn,
                ..
            }
        )));
    }

    #[test]
    fn adding_a_row_rereads_the_column_from_the_library() {
        let fake = Fake {
            tracks: vec![track("1", "晴天"), track("2", "稻香")],
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Search {
            query: "周".into()
        });
        drain(&rx);
        worker.handle(Command::CreatePlaylist {
            name: "通勤".into(),
        });
        let id = owned_done(&drain(&rx)).expect("先建一张").0;
        worker.handle(Command::AddToPlaylist {
            playlist: id,
            list: ListKind::Results,
            index: 1,
        });
        let events = drain(&rx);
        let (_, _, tracks) = owned_done(&events).expect("加完要重发这一列");
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].title, "稻香");
        // 卡片上的首数回库重读,不是在界面里手工补一行。
        assert_eq!(owned_list(events.clone())[0].count, 1);
        assert_eq!(worker.owned_ids.len(), 1, "建队用的 ID 也要跟上");
        // 同一首再加一次:库里会报错,界面得听见动静,不能默默吐掉。
        worker.handle(Command::AddToPlaylist {
            playlist: id,
            list: ListKind::Results,
            index: 1,
        });
        let again = drain(&rx);
        assert!(
            again.iter().any(|e| matches!(
                e,
                Event::Notice {
                    level: NoticeLevel::Error,
                    ..
                }
            )),
            "重复加一个就该说句话"
        );
    }

    #[test]
    fn creating_from_a_row_adds_it_in_the_same_round() {
        // 界面拿不到新建的 id,所以「建单 + 加入」分两条命令串不起来 —— 得一个回合办完。
        let fake = Fake {
            tracks: vec![track("1", "晴天")],
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Search {
            query: "周".into()
        });
        drain(&rx);
        worker.handle(Command::CreatePlaylistWith {
            name: "单曲循环".into(),
            list: ListKind::Results,
            index: 0,
        });
        let events = drain(&rx);
        let (_, _, tracks) = owned_done(&events).expect("应展开新单");
        assert_eq!(tracks.len(), 1, "建完当场就该有这一首");
        assert_eq!(tracks[0].title, "晴天");
    }

    #[test]
    fn removing_a_row_and_deleting_the_playlist_close_the_column() {
        let fake = Fake {
            tracks: vec![track("1", "晴天"), track("2", "稻香")],
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::Search {
            query: "周".into()
        });
        drain(&rx);
        worker.handle(Command::CreatePlaylist {
            name: "随手".into(),
        });
        let id = owned_done(&drain(&rx)).expect("先建一张").0;
        worker.handle(Command::AddToPlaylist {
            playlist: id,
            list: ListKind::Results,
            index: 0,
        });
        worker.handle(Command::AddToPlaylist {
            playlist: id,
            list: ListKind::Results,
            index: 1,
        });
        drain(&rx);
        worker.handle(Command::RemoveFromPlaylist {
            playlist: id,
            position: 0,
        });
        let events = drain(&rx);
        let (_, _, tracks) = owned_done(&events).expect("移出后该重发这一列");
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].title, "稻香", "移的是位置 0");
        worker.handle(Command::DeletePlaylist { id });
        let events = drain(&rx);
        assert!(owned_list(events).is_empty(), "删完名单里不该再剩这张");
        assert_eq!(worker.owned_id, None, "删的是展开中那张,这一列就该收起");
        assert!(worker.owned_tracks.is_empty());
    }

    #[test]
    fn closing_the_open_column_sweeps_both_sources() {
        let fake = Fake {
            tracks: vec![track("1", "晴天")],
            detail: detail_of(playlist("p1", "平台单"), vec![track("9", "歌")]),
            ..Default::default()
        };
        let (mut worker, rx, _, _) = harness(Some(fake));
        worker.handle(Command::OpenPlaylist {
            id: "p1".into(),
            kind: PlaylistKind::Owned,
        });
        drain(&rx);
        assert_eq!(worker.playlist_tracks.len(), 1, "平台那一份该在手上");
        worker.handle(Command::ClosePlaylist);
        let events = drain(&rx);
        assert!(
            events.iter().any(|e| matches!(e, Event::PlaylistClosed)),
            "收起要有回执,界面才知道该回到卡片墙"
        );
        assert!(
            worker.playlist_tracks.is_empty(),
            "不留一份没人点的曲目在引擎里"
        );

        // 自建那一份同理:展开、收起,连建队用的 ID 一起清。
        worker.handle(Command::Search {
            query: "周".into()
        });
        drain(&rx);
        worker.handle(Command::CreatePlaylist {
            name: "收起我".into(),
        });
        let id = owned_done(&drain(&rx)).expect("先建一张").0;
        worker.handle(Command::AddToPlaylist {
            playlist: id,
            list: ListKind::Results,
            index: 0,
        });
        drain(&rx);
        assert_eq!(worker.owned_ids.len(), 1);
        worker.handle(Command::ClosePlaylist);
        drain(&rx);
        assert_eq!(worker.owned_id, None);
        assert!(worker.owned_tracks.is_empty());
        assert!(worker.owned_ids.is_empty(), "建队用的 ID 也得跟着收");
    }

    #[test]
    fn a_fresh_data_dir_is_created_rather_than_falling_back_to_memory() {
        // 首启时 --data-dir 往往还不存在。SQLite 不会代你建父目录,不先建就只能退到内存库,
        // 用户明天打开软件会发现收藏全空 —— 所以进库前先建目录,并把库真的落在里面。
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir()
            .join(format!("mingsi-app-lib-{stamp}"))
            .join("nested");
        std::fs::remove_dir_all(&dir).ok();
        let lib = open_library(&dir);
        assert!(
            dir.join("library.db").exists(),
            "曲库应落在请求的目录里,而不是退回内存"
        );
        drop(lib);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_row_ingested_before_source_stamping_still_names_a_source() {
        // 宿主开始把 source 改写成插件 id 之前入库的行,库里那一格存的是空串。
        // 空串画到界面上就是一个「?」,看着像数据坏了 —— 拿当前连的这一个顶上。
        let (mut worker, _rx, _host, _tx) = harness(None);
        let mut blank = track("legacy-1", "旧数据");
        blank.source = String::new();
        let rid = worker.player.ingest(&blank).unwrap();
        let rec = worker
            .player
            .library()
            .get_recording(rid)
            .unwrap()
            .expect("入库该有一条录音行");
        let built = worker.track_of(&rec).expect("旧行也要能拼出可起播的曲目");
        assert_eq!(built.source, "huawei", "空来源要落回当前音源 id");
    }

    #[test]
    fn preference_changes_reach_the_library_on_the_next_beat() {
        let (mut worker, rx, _, _) = harness(None);
        // 什么都没动过就不该往库里写行:首启那次心跳也得留着一张白纸。
        worker.tick();
        drain(&rx);
        assert_eq!(
            Session::read(worker.player.library()),
            Session::default(),
            "没改过设置就不能凭空长出四行"
        );
        // 拧音量、换模式、切音质:三条各只标一次脏,由下一次心跳合并成一回写。
        worker.handle(Command::Volume { value: 0.4 });
        worker.handle(Command::CyclePlayMode);
        worker.handle(Command::CycleQuality);
        drain(&rx);
        worker.tick();
        let session = Session::read(worker.player.library());
        assert_eq!(session.volume, Some(0.4));
        assert_eq!(session.mode, Some(PlayMode::ListLoop));
        assert_eq!(session.quality, Some(Quality::Lossless));
        assert_eq!(session.resume, None, "没有在播,位置那条不该凭空长出来");
        assert!(!worker.dirty_prefs, "写完就该回到干净态");
    }

    #[test]
    fn a_restarted_engine_shows_the_last_spot_without_making_sound() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("mingsi-app-resume-{stamp}"));
        std::fs::remove_dir_all(&dir).ok();
        let two = || {
            Some(Fake {
                tracks: vec![track("a", "甲"), track("b", "乙")],
                ..Default::default()
            })
        };
        // 上一次运行:播第二首,拖到半首,然后关掉窗口。
        {
            let (mut worker, rx, _, _) = harness_at(&dir, two());
            worker.handle(Command::Search { query: "q".into() });
            drain(&rx);
            worker.handle(Command::PlayFrom {
                list: ListKind::Results,
                index: 1,
            });
            drain(&rx);
            worker.handle(Command::Seek { secs: 30.0 });
            let saved = Session::read(worker.player.library())
                .resume
                .expect("拖过一次就该留下位置");
            assert_eq!(saved.secs.round() as i64, 30);
        }
        // 这一次运行:同一份库。队列与位置都读回来了,但另一头不该有人出声。
        {
            let (mut worker, rx, _, _) = harness_at(&dir, two());
            // 真实启动路径里这两步排在引擎线程的开头。
            worker.player.restore_queue().unwrap();
            let session = Session::read(worker.player.library());
            worker.resume = session.resume;
            worker.emit_prefs();
            worker.emit_resume();
            let playing = find(drain(&rx), is_playing).expect("待播那一首也得画在播放条上");
            assert_eq!(playing.title, "乙");
            assert!(!worker.audio_on, "一打开窗口就自己响是打扰");
            // 按下播放键,才真的从那一秒接着。
            worker.handle(Command::TogglePlay);
            let events = drain(&rx);
            assert!(worker.audio_on);
            assert!(find(events, is_playing).is_some());
            assert_eq!(worker.player.position_secs().round() as i64, 30);
            assert!(worker.resume.is_none(), "续播点只能用一次");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_play_button_follows_the_resume_row_not_the_queue_spot() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("mingsi-app-mismatch-{stamp}"));
        std::fs::remove_dir_all(&dir).ok();
        let two = || {
            Some(Fake {
                tracks: vec![track("a", "甲"), track("b", "乙")],
                ..Default::default()
            })
        };
        // 上一次运行:播第二首,拖到半首。
        {
            let (mut worker, rx, _, _) = harness_at(&dir, two());
            worker.handle(Command::Search { query: "q".into() });
            drain(&rx);
            worker.handle(Command::PlayFrom {
                list: ListKind::Results,
                index: 1,
            });
            drain(&rx);
            worker.handle(Command::Seek { secs: 30.0 });
            Session::read(worker.player.library())
                .resume
                .expect("拖过一次就该留下位置");
        }
        // 这一次运行:库里队列落点却不巧停在队首(上次退在别的列表里就会这样)。
        {
            let (mut worker, rx, _, _) = harness_at(&dir, two());
            worker.player.library().set_queue_current(0).unwrap();
            worker.player.restore_queue().unwrap();
            let session = Session::read(worker.player.library());
            worker.resume = session.resume;
            worker.emit_prefs();
            worker.emit_resume();
            let playing = find(drain(&rx), is_playing).expect("待播那一首也得画在播放条上");
            assert_eq!(playing.title, "乙");
            assert_eq!(
                worker.player.current_index(),
                Some(0),
                "故意让落点与待播那条不一致"
            );
            // 按下播放键:放的必须是播放条上那一首,而且接着上次那一秒。
            worker.handle(Command::TogglePlay);
            let now = find(drain(&rx), is_playing).expect("按下播放键要起播");
            assert_eq!(now.title, "乙", "不能把用户拽到另一首去");
            assert_eq!(worker.player.position_secs().round() as i64, 30);
            assert_eq!(worker.player.current_index(), Some(1), "落点应当跟过去");
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}
