//! 纯数据的应用状态与归约逻辑(不碰 gpui,因此可离线单测)。
//!
//! UI 侧只保留「看得见的东西」:列表、选中、进度、提示。播放队列、库、音源会话都留在
//! 引擎线程里,这里最多存它们的快照。所有 [`Event`] 的落地都收在 [`ViewState::apply`],
//! 于是「收到什么会变成什么画面」是一条可以逐条断言的规则,而不是散在回调里的口头约定。

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use mingsi_proto::types::{AuthState, AuthStatus, DiscoverSection, LyricLine, Playlist, Track};

use crate::events::{
    Event, HistoryItem, ListKind, NoticeLevel, OwnedPlaylist, PlayMode, Playing, Quality,
    QueueSnapshot, favorite_key,
};

/// 主区页签。默认落在发现页:一打开该先看见「有什么」,而不是一个空搜索框。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tab {
    #[default]
    Discover,
    Search,
    Playlists,
    Favorites,
    History,
}

impl Tab {
    /// 页签固定序,页签栏与下标换算都以它为准。发现排第一:它是「进来先看看有什么」,
    /// 搜索排第二:它是「已经知道要听什么」。
    pub const ALL: [Tab; 5] = [
        Tab::Discover,
        Tab::Search,
        Tab::Playlists,
        Tab::Favorites,
        Tab::History,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Tab::Discover => "发现",
            Tab::Search => "搜索",
            Tab::Playlists => "歌单",
            Tab::Favorites => "收藏",
            Tab::History => "最近播放",
        }
    }

    /// 页签栏要的下标。
    pub fn index(self) -> usize {
        Self::ALL.iter().position(|t| *t == self).unwrap_or(0)
    }

    /// 越界下标退回首页,不把 panic 留给控件回调。
    pub fn from_index(ix: usize) -> Tab {
        Self::ALL.get(ix).copied().unwrap_or_default()
    }

    pub fn labels() -> [&'static str; 5] {
        [
            Tab::Discover.label(),
            Tab::Search.label(),
            Tab::Playlists.label(),
            Tab::Favorites.label(),
            Tab::History.label(),
        ]
    }
}

/// 待交给界面的提示上限。再多也只留最近的,免得一次故障刷屏把界面挤没。
/// 界面那侧的容器另有自己的上限,这一条管的是「还没说出口」那一段。
pub const MAX_NOTICES: usize = 6;

/// 一条待显示的提示。只有内容与级别 —— 该在屏上待多久是界面那侧的事,
/// 状态模型替它记时刻只会让「什么时候消失」出现两个主人。
#[derive(Debug, Clone, PartialEq)]
pub struct Notice {
    pub level: NoticeLevel,
    pub message: String,
}

/// 手正按在进度条上时挂着的预览。
///
/// 拖动途中引擎仍在每秒报位置回来,那些值说的还是拖动前的地方 —— 照单全收,手柄就会
/// 在手指底下往回跳。`hold` 数的是被压掉的回显跳数:万一松手那一下没被接收到(把鼠标
/// 拖出窗外松掉),也不能让进度条永久冻在预览值上,压够跳数就放行。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DragProgress {
    /// 手柄所在的秒数。
    pub secs: f64,
    /// 已经压掉几跳回显。
    pub hold: u8,
}

/// 拖动中允许吃下的回显误差:引擎已经追上手柄,就没必要再压着。
const DRAG_SLACK: f64 = 3.0;
/// 最多压掉这么多跳回显,超了就放行。
const DRAG_HOLD_TICKS: u8 = 16;

/// 位置外推的上限,秒。引擎半秒一跳,只在这个窗口内把「已经过去多久」补到位置上;
/// 超过它就沿用最后一次采样 —— 再往外推就是在编,切歌、卡住都会让歌词自己跑起来。
/// 取值要比那一跳宽一截:贴死 500ms 时,样本只要晚到几十毫秒就先冻住、再随新样本猛跳一格,
/// 看着比不外推还卡。留出余量,正常播放就始终是外推在走,卡住才卡住。
const EXTRAPOLATE_CAP: f64 = 0.8;
/// 一次新样本落地后,画面用多久从旧那条轨迹挪到新这条。取引擎那一跳(500ms)的一半:
/// 台阶抹得平,显示又不会落后到听出来。
const LYRIC_BLEND: f64 = 0.25;
/// 两条轨迹差多少以内才算「同一段播放里的台阶」。引擎一跳 0.5s,加上线程与轮询的
/// 抖动也远够不着这里;差过这个数说明采样断了流(暂停了很久、掉线重来、一次长 seek),
/// 那是换轨不是台阶,得当场吸附。
const LYRIC_STEP_MAX: f64 = 1.5;

/// UI 状态快照。
#[derive(Debug, Clone, Default)]
pub struct ViewState {
    pub tab: Tab,
    // -- 连接与账号 --
    pub connected: bool,
    pub source: String,
    pub source_name: String,
    pub capabilities: Vec<String>,
    pub auth: AuthStatus,
    // -- 搜索 --
    pub query: String,
    pub results: Vec<Track>,
    pub searching: bool,
    pub has_more: bool,
    // -- 发现 --
    /// 首页推荐栏目 + 官方榜。引擎把两份拼成一串栏目发来,界面只按档位选排版。
    /// 没单独记「正在拉」这一位:空列表就是加载中的画面,而拉失败时它又能自然重试 ——
    /// 多一个旗子就多一个会被忘抹干净的地方。
    pub discover: Vec<DiscoverSection>,
    // -- 歌单 --
    pub playlists: Vec<Playlist>,
    pub open_playlist_id: String,
    pub open_playlist_name: String,
    pub playlist_tracks: Vec<Track>,
    /// 详情页头那行灰字与封面:由详情事件带回来,而不是让界面去名单里反查。
    /// 专辑与艺人根本不在 `playlists` 里,反查这条路对它们不通。
    pub open_playlist_subtitle: Option<String>,
    pub open_playlist_cover: Option<String>,
    /// 详情是从哪一页点开的。只有发现与歌单两页有详情,切走页签时页头得跟着让位,
    /// 但不能把展开的内容清掉 —— 回来还得看见原来那一张。
    pub detail_from: Option<Tab>,
    // -- 自建歌单 --
    /// 「我的歌单」名单,引擎每次改动后整份重发。
    pub owned_playlists: Vec<OwnedPlaylist>,
    /// 当前展开的自建歌单。两张卡片不能同时摊开,所以它和上面那份平台歌单 id 互斥。
    pub owned_id: Option<i64>,
    pub owned_name: String,
    pub owned_tracks: Vec<Track>,
    // -- 收藏 --
    pub favorites: Vec<Track>,
    /// 最近播放,最新的在前。整列都带着「什么时候播的」,所以它不并进上面那几份
    /// `Vec<Track>` 里 —— 拆成两份平行数组的话,一次重报就得指望两边下标永远对得上。
    pub history: Vec<HistoryItem>,
    /// 每一列里「哪些行已经点亮心形」。按列分存是因为引擎只报它手上那一列的已知集,
    /// 混成一份全局集合就会把「没报过」误读成「未收藏」。值为已收藏行的 key 集合。
    pub favorited: HashMap<ListKind, HashSet<String>>,
    /// 播放模式(随机 / 循环两颗开关的状态)。开机时引擎会主动报一次。
    pub mode: PlayMode,
    /// 想听的音质。只是偏好 —— 实际拿到哪一档看在播信息的角标,这里不代答。
    pub quality: Quality,
    // -- 在播 --
    pub playing: Option<Playing>,
    pub position: f64,
    /// 上一次位置是**什么时候**采到的。歌词的逐字扫过与行滚动要按亚秒走,
    /// 而引擎 500ms 才回一条 `Position`,不记时刻就只能半秒一抽。
    /// 没在播就是 None。
    pub position_at: Option<Instant>,
    /// 再上一次采样的位置与时刻。留着只为一次交叉淡化:新样本落地的当刻若当场换轨,
    /// 歌词就每半秒跳一下 —— 采样本身就是个台阶,还叠着线程与轮询的抖动。
    prev_position: f64,
    prev_at: Option<Instant>,
    /// 手按在进度条上时的拖动预览;没在拖就是 `None`。
    pub drag: Option<DragProgress>,
    /// 播放队列快照,由引擎在每次变化后整份发来。队列本体在引擎线程里,
    /// 界面只拿它画抽屉,因此不做增量、只做替换。
    pub queue: QueueSnapshot,
    /// 音频后端是否正在出声(暂停时 false)。
    pub audio_on: bool,
    pub volume: f32,
    // -- 登录 --
    pub login_url: Option<String>,
    pub login_scheme: String,
    // -- 反馈 --
    /// 还没交给界面显示的提示,由 `Shell` 每跳取走清空。在这里存的是话,不是画面。
    pub notices: Vec<Notice>,
}

impl ViewState {
    /// 起播一个可接受的缺省音量(与 mingsi-player 的初始音量一致)。
    pub fn new() -> Self {
        Self {
            volume: 1.0,
            auth: AuthStatus {
                state: AuthState::SignedOut,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// 手落在进度条上、以及拖动中的每一帧:只改显示,不动引擎。
    ///
    /// 一次拖动能交上来上百帧,而每一帧都意味着解码器要跳到新位置、把已缓冲的样本作废。
    /// 跳一次就是一次回源,按住不松手就变成了拿鼠标抽解码器。
    pub fn drag_to(&mut self, secs: f64) {
        let secs = if secs.is_finite() { secs.max(0.0) } else { 0.0 };
        self.drag = Some(DragProgress { secs, hold: 0 });
        // 拖动预览也是「刚知道的当前位置」,不盖章的话下一跳外推会从旧时刻起算,
        // 手柄停住的那一下歌词会往回跳一截。拖动是用户自己推的,得当场跟上,不淡化。
        self.stamp_position(secs, false);
    }

    /// 记下一次采样。`smooth` 为真就是把旧值降为「上一条轨迹」,留给 [`ViewState::eased`]
    /// 去淡化;为假就是硬切(换歌、用户拖到某一秒),两条轨迹重合成一个点,当场跟上。
    fn stamp_position(&mut self, secs: f64, smooth: bool) {
        let now = Instant::now();
        if smooth {
            self.prev_position = self.position;
            self.prev_at = self.position_at;
        } else {
            self.prev_position = secs;
            self.prev_at = Some(now);
        }
        self.position = secs;
        self.position_at = Some(now);
    }

    /// 松手:解除冻结,交出该发给引擎的秒数。没在拖就返回 `None`,免得把重复的 Seek 发出去。
    pub fn end_drag(&mut self) -> Option<f64> {
        self.drag.take().map(|drag| drag.secs)
    }

    /// 落地一条事件,返回是否发生了可见变化(无变化的事件直接丢弃,省一次重绘)。
    pub fn apply(&mut self, ev: Event) -> bool {
        match ev {
            Event::Connected {
                source,
                name,
                capabilities,
            } => {
                self.connected = true;
                self.source = source;
                self.source_name = name;
                self.capabilities = capabilities;
                true
            }
            Event::ConnectFailed { message } => {
                self.connected = false;
                self.push(NoticeLevel::Error, message);
                true
            }
            Event::SearchDone {
                query,
                tracks,
                has_more,
            } => {
                self.searching = false;
                self.query = query;
                self.has_more = has_more;
                self.results = tracks;
                self.tab = Tab::Search;
                true
            }
            Event::PlaylistsDone { playlists } => {
                self.playlists = playlists;
                true
            }
            Event::DiscoverDone { sections } => {
                // 整份替换。平台每次给的栏目不一定一样,逐栏合并会把已经下线的栏目留在屏上。
                if sections.is_empty() && !self.discover.is_empty() {
                    return false;
                }
                self.discover = sections;
                true
            }
            Event::PlaylistDone {
                id,
                name,
                tracks,
                subtitle,
                cover_url,
            } => {
                // 展开平台歌单就把自建那一列收起来,页面下半区只留一份曲目。
                self.owned_id = None;
                self.owned_name.clear();
                self.owned_tracks.clear();
                self.open_playlist_id = id;
                self.open_playlist_name = name;
                self.playlist_tracks = tracks;
                self.open_playlist_subtitle = subtitle;
                self.open_playlist_cover = cover_url;
                true
            }
            Event::OwnedPlaylists { items } => {
                // 名单是真相:展开中那张被删掉了,下半区就该跟着收起来,不能继续
                // 卖一份已经不存在的曲目。引擎只重发名单,这一条由归约自己圆。
                if self
                    .owned_id
                    .is_some_and(|id| !items.iter().any(|pl| pl.id == id))
                {
                    self.owned_id = None;
                    self.owned_name.clear();
                    self.owned_tracks.clear();
                }
                if self.owned_playlists == items {
                    return false;
                }
                self.owned_playlists = items;
                true
            }
            Event::OwnedPlaylistDone { id, name, tracks } => {
                self.open_playlist_id.clear();
                self.open_playlist_name.clear();
                self.playlist_tracks.clear();
                self.open_playlist_subtitle = None;
                self.open_playlist_cover = None;
                self.owned_id = Some(id);
                self.owned_name = name;
                self.owned_tracks = tracks;
                true
            }
            Event::PlaylistClosed => {
                // 两组展开字段一起清,页面回到卡片墙那一种长相。留着任何一半,
                // 下次进来都会直接落进一张根本没被点开的歌单里。
                self.detail_from = None;
                self.open_playlist_id.clear();
                self.open_playlist_name.clear();
                self.open_playlist_subtitle = None;
                self.open_playlist_cover = None;
                self.playlist_tracks.clear();
                self.owned_id = None;
                self.owned_name.clear();
                self.owned_tracks.clear();
                true
            }
            Event::FavoritesDone { tracks } => {
                self.favorites = tracks;
                true
            }
            Event::HistoryDone { items } => {
                self.history = items;
                true
            }
            Event::FavoriteFlags { list, keys } => {
                // 整列替换:这一列里没点到的行就是未收藏,旧账一律不作数。
                self.favorited.insert(list, keys.into_iter().collect());
                true
            }
            Event::FavoriteFlag { key, favorite } => {
                // 单行回执。收藏本身是全局属性,所以每一列里同一条都跟着变;
                // 未点亮的列里没有这个 key,remove 对它只是空操作。
                let mut changed = false;
                for set in self.favorited.values_mut() {
                    changed |= match favorite {
                        true => set.insert(key.clone()),
                        false => set.remove(&key),
                    };
                }
                changed
            }
            Event::Volume(volume) => {
                // 拖滑块时界面已经就地改过一次,引擎回声里那个同一个数不该再算一次重绘。
                if (self.volume - volume).abs() < f32::EPSILON {
                    return false;
                }
                self.volume = volume;
                true
            }
            Event::PlayMode(mode) => {
                if self.mode == mode {
                    return false;
                }
                self.mode = mode;
                true
            }
            Event::Quality(quality) => {
                if self.quality == quality {
                    return false;
                }
                self.quality = quality;
                true
            }
            Event::ImportDone {
                created,
                updated,
                total,
                remote_deleted,
            } => {
                let tail = if remote_deleted {
                    ", 远端集合已删除"
                } else {
                    ""
                };
                self.push(
                    NoticeLevel::Info,
                    format!("导入完成:共 {total} 条,新增 {created},更新 {updated}{tail}"),
                );
                true
            }
            Event::Playing(p) => {
                // 出声与否读快照里那一份:开机续上的「待播」也走这条路,但它没在响。
                // 拿「收到 Playing」当「在出声」,一启动播放键就画成了暂停。
                let sounding = p.audio_on;
                self.playing = Some(*p);
                // 换歌就是硬切:两条轨迹从同一个点起笔,不当场归零的话旧曲的尾巴会拽着一秒。
                self.stamp_position(0.0, false);
                // 换歌了,上一首按到一半的拖动就地作废:再提交就是把旧偏移按到新曲上。
                self.drag = None;
                self.audio_on = sounding;
                true
            }
            Event::Position { secs } => {
                if let Some(drag) = self.drag {
                    // 手还按着:差得远说明这条是没落地的旧回显,吃了它进度条就往回弹。
                    if (drag.secs - secs).abs() > DRAG_SLACK && drag.hold < DRAG_HOLD_TICKS {
                        self.drag = Some(DragProgress {
                            secs: drag.secs,
                            hold: drag.hold + 1,
                        });
                        return false;
                    }
                    // 引擎追上了(或压得太久),解冻,后面照常跟着它走。
                    self.drag = None;
                }
                // 数值没走动的 tick 不重绘:一秒一次的进度条之外还有歌词高亮,
                // 但重复设同值只会白白触发一轮布局。
                if (self.position - secs).abs() < 0.05 {
                    return false;
                }
                // 平滑接手:旧那条轨迹留在 `prev_*` 里,[`ViewState::lyric_now`] 在两条
                // 之间淡过去。当场换轨就是每半秒抽一下,字看着像在原地打颤。
                self.stamp_position(secs, true);
                true
            }
            Event::Stopped => {
                self.playing = None;
                self.position = 0.0;
                self.prev_position = 0.0;
                self.position_at = None;
                self.prev_at = None;
                self.drag = None;
                self.audio_on = false;
                true
            }
            Event::Queue(snapshot) => {
                // 队列快照是整份的:内容一样就不必换,免得每拍进度都带一轮抽屉重排。
                if self.queue == snapshot {
                    return false;
                }
                self.queue = snapshot;
                true
            }
            Event::Auth(status) => {
                // AuthStatus 没有 PartialEq,拿会画到界面上的字段比就够。
                // 到期时刻与「有没有落盘」如今也上了墙:静默续期后只动这两项也得重画。
                let same = status.state == self.auth.state
                    && status.account_key == self.auth.account_key
                    && status.display_name == self.auth.display_name
                    && status.expires_at == self.auth.expires_at
                    && status.ephemeral == self.auth.ephemeral;
                self.auth = status;
                !same
            }
            Event::FavoriteToggled(on) => match self.playing.as_mut() {
                Some(p) if p.favorite != on => {
                    p.favorite = on;
                    true
                }
                _ => false,
            },
            Event::LoginRequested { url, scheme, .. } => {
                self.login_url = Some(url);
                self.login_scheme = scheme;
                true
            }
            Event::LoginDone { .. } => {
                if self.login_url.is_none() {
                    return false;
                }
                self.login_url = None;
                self.login_scheme.clear();
                true
            }
            // 日志页撤了,状态模型里不再留第二份缓冲:插件日志留在宿主的环形缓冲里,
            // 同时照原样打到本进程 stderr。这里只认「它不引起重绘」。
            Event::PluginLog { .. } => false,
            Event::Notice { level, message } => {
                self.push(level, message);
                true
            }
        }
    }

    fn push(&mut self, level: NoticeLevel, message: String) {
        self.notices.push(Notice { level, message });
        if self.notices.len() > MAX_NOTICES {
            let cut = self.notices.len() - MAX_NOTICES;
            self.notices.drain(..cut);
        }
    }

    /// 取走待显示的提示。取走即清空:显示、计时、悬停暂停、关闭,都交给界面那侧的
    /// 容器去做,状态模型不重复记账。重复调用只会拿到空表,所以漏调一次只是晚一拍。
    pub fn take_notices(&mut self) -> Vec<Notice> {
        std::mem::take(&mut self.notices)
    }

    /// 某一列的曲目快照。最近播放不在这里:它的每一行都得带时间戳,
    /// 拿 `&[Track]` 表达不了,行渲染自己从 [`ViewState::history`] 按行取。
    pub fn list(&self, kind: ListKind) -> &[Track] {
        match kind {
            ListKind::Results => &self.results,
            ListKind::Favorites => &self.favorites,
            ListKind::Playlist => &self.playlist_tracks,
            ListKind::Owned => &self.owned_tracks,
            ListKind::History => &[],
        }
    }

    /// 某一行该不该点亮心形。这一列还没报过标记就当全部未点亮 —— 宁可不亮,不猜。
    pub fn is_favorited(&self, kind: ListKind, track: &Track) -> bool {
        self.favorited
            .get(&kind)
            .is_some_and(|keys| keys.contains(&favorite_key(track)))
    }

    /// 当前页签该显示哪份列表。歌单页展开的是自建那张时,下半区读它自己的曲目。
    pub fn current_list(&self) -> &[Track] {
        match self.tab {
            Tab::Search => &self.results,
            Tab::Favorites => &self.favorites,
            // 发现页只有点开详情才有一列曲目,否则是栏目卡片,没有可整列操作的列表。
            Tab::Discover => {
                if self.detail_from == Some(Tab::Discover) {
                    &self.playlist_tracks
                } else {
                    &[]
                }
            }
            Tab::Playlists => {
                if self.owned_id.is_some() {
                    &self.owned_tracks
                } else {
                    &self.playlist_tracks
                }
            }
            // 同一道理:历史那一列住在 `history` 里,这份只表「曲目列表」的接口照旧空着。
            Tab::History => &[],
        }
    }

    /// 登录态的人话标签,直接进状态栏。
    pub fn auth_label(&self) -> &'static str {
        match self.auth.state {
            AuthState::SignedIn => "已登录",
            AuthState::SignedOut => "未登录",
            AuthState::Expired => "登录已过期",
            _ => "状态未知",
        }
    }

    /// 播放进度 0~1,无时长时给 0(不猜)。
    pub fn progress_ratio(&self) -> f32 {
        let total = self
            .playing
            .as_ref()
            .and_then(|p| p.duration_seconds)
            .unwrap_or(0.0);
        if total <= 0.0 {
            return 0.0;
        }
        (self.position / total).clamp(0.0, 1.0) as f32
    }

    /// 当前应高亮的歌词行下标。歌词按时间升序才有意义,这里按「最后一行 time<=位置」二分。
    /// 走的是外推后的位置:引擎半秒才回一条,逐字扫过与行滚动要按帧走。
    /// 进度条不用这个值,它该老实地说最后一次采到的地方。
    pub fn active_lyric_line(&self) -> Option<usize> {
        let lines = self.playing.as_ref()?.lyrics.as_slice();
        active_line_at(lines, self.lyric_now())
    }

    /// 当前行内应高亮的字下标(逐字时间轴缺失时给 None,UI 退化成整行高亮)。
    pub fn active_word(&self) -> Option<usize> {
        let idx = self.active_lyric_line()?;
        let line = self.playing.as_ref()?.lyrics.get(idx)?;
        active_word_at(line, self.lyric_now())
    }

    /// 歌词该按哪儿画。两条轨迹:旧那次采样与本次采样各自外推出来的位置。
    /// 新样本落地的头 [`LYRIC_BLEND`] 秒里从旧轨淡到新轨 —— 采样是阶梯,而采样时刻
    /// 还带着引擎线程与轮询的抖动(几十到上百毫秒):当场换轨就是每半秒跳一下。
    /// 上限与坏数据都在 [`ViewState::extrapolate`] 那里钉,不在这处再写一遍。
    ///
    /// 暂停时不外推:那条命令是本地乐观翻新的,翻新的当下就停,而最后一次 `Position`
    /// 采样还在路上 —— 让它继续往前推,字会走在声音前面,而且一停就停不回来。
    pub fn lyric_now(&self) -> f64 {
        if !self.audio_on {
            return self.position;
        }
        let now = Instant::now();
        let Some(at) = self.position_at else {
            return self.position;
        };
        let age = now - at;
        // 只有 prev 真的是更早的一次采样才值得淡化。同一刻或更晚,说明这一记是硬切
        // (换歌、拖动、或调用方直接按位置),画面就得当场跟上去,不能被旧轨拖住。
        let Some(prev_at) = self.prev_at.filter(|before| *before < at) else {
            return Self::extrapolate(self.position, Some(age));
        };
        Self::eased(self.prev_position, now - prev_at, self.position, age)
    }

    /// 淡化本身,只吃「各自过去多久」而不吃 `Instant`:同样为了离线钉住。u 由新那条
    /// 轨迹的年岁算出:样本刚到时 u = 0,画面还在旧轨上;过了 [`LYRIC_BLEND`] 就完全是新轨。
    pub fn eased(prev: f64, prev_age: Duration, cur: f64, cur_age: Duration) -> f64 {
        let old = Self::extrapolate(prev, Some(prev_age));
        let next = Self::extrapolate(cur, Some(cur_age));
        // 差得太远就是断流之后的换轨,不是台阶:淡过去等于让字在半个 250ms 里横扫好几行,
        // 看着像快进,比当场跳到位更怪。
        if !(next - old).is_finite() || (next - old).abs() > LYRIC_STEP_MAX {
            return next;
        }
        Self::blend(old, next, cur_age.as_secs_f64() / LYRIC_BLEND)
    }

    /// 两条轨迹之间的一次线性过渡。`u` 钳在 0..=1;旧轨自己就是坏数时别把它拖进来。
    pub fn blend(prev: f64, next: f64, u: f64) -> f64 {
        if !prev.is_finite() || !u.is_finite() {
            return next;
        }
        if u <= 0.0 {
            return prev;
        }
        if u >= 1.0 {
            return next;
        }
        prev + (next - prev) * u
    }

    /// 外推本身,与「时刻从哪来」分开,便于离线钉住上限与 NaN。
    pub fn extrapolate(position: f64, since: Option<Duration>) -> f64 {
        let step = since.map_or(0.0, |d| d.as_secs_f64()).min(EXTRAPOLATE_CAP);
        let next = position + step;
        if next.is_finite() { next } else { position }
    }

    /// 时间标签 `m:ss`;负数与 NaN 一律当 0,不把 NaN 印到界面上。
    pub fn clock(secs: f64) -> String {
        let whole = if secs.is_finite() { secs.max(0.0) } else { 0.0 };
        let total = whole.round() as u64;
        format!("{}:{:02}", total / 60, total % 60)
    }
}

/// 二分定位当前行:返回最后一个 `time <= position` 的行号。
/// 第一行前有空白期时返回 None(还没开始唱)。
pub fn active_line_at(lines: &[LyricLine], position: f64) -> Option<usize> {
    if lines.is_empty() || lines.first().is_some_and(|l| l.time > position) {
        return None;
    }
    // partition_point:第一个 time > position 的下标,减一即当前行。
    let hit = lines.partition_point(|l| l.time <= position);
    hit.checked_sub(1)
}

/// 行内二分:最后一个 `time <= 位置` 的字。协议里 [`Word::time`] 是**绝对秒数**,
/// 所以直接拿播放位置比,不做行内偏移。第一个字之前返回 None(还没开口)。
pub fn active_word_at(line: &LyricLine, position: f64) -> Option<usize> {
    if line.words.is_empty() {
        return None;
    }
    line.words
        .partition_point(|w| w.time <= position)
        .checked_sub(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mingsi_proto::types::{DiscoverCard, DiscoverKind, Word};

    fn track(id: &str, title: &str) -> Track {
        Track {
            id: id.to_string(),
            title: title.to_string(),
            ..Default::default()
        }
    }

    fn line(time: f64, text: &str, words: Vec<Word>) -> LyricLine {
        LyricLine {
            time,
            text: text.to_string(),
            words,
            ..Default::default()
        }
    }

    fn playing_with(lyrics: Vec<LyricLine>) -> Playing {
        Playing {
            title: "曲".into(),
            duration_seconds: Some(200.0),
            lyrics,
            // 测试里默认的「收到一份 Playing」就是真在响的那一份;待播那一份另有测试钉。
            audio_on: true,
            ..Default::default()
        }
    }

    #[test]
    fn connected_and_search_flow() {
        let mut st = ViewState::new();
        assert!(!st.connected);
        assert!(st.apply(Event::Connected {
            source: "huawei".into(),
            name: "华为音乐".into(),
            capabilities: vec!["search".into()],
        }));
        assert_eq!(st.source_name, "华为音乐");
        assert!(st.apply(Event::Notice {
            level: NoticeLevel::Info,
            message: "旧提示".into(),
        }));
        st.searching = true;
        assert!(st.apply(Event::SearchDone {
            query: "周".into(),
            tracks: vec![track("1", "歌")],
            has_more: true,
        }));
        assert!(!st.searching, "搜索结果落地即解除 loading");
        assert_eq!(st.tab, Tab::Search);
        assert_eq!(st.results.len(), 1);
        assert!(st.has_more);
    }

    #[test]
    fn pending_notices_are_handed_over_once_and_in_order() {
        let mut st = ViewState::new();
        for (level, msg) in [
            (NoticeLevel::Info, "一"),
            (NoticeLevel::Warn, "二"),
            (NoticeLevel::Error, "三"),
        ] {
            st.apply(Event::Notice {
                level,
                message: msg.into(),
            });
        }
        let taken = st.take_notices();
        let got: Vec<_> = taken.iter().map(|n| n.message.as_str()).collect();
        assert_eq!(got, vec!["一", "二", "三"], "交给界面的序就是事件到的序");
        // 取走即清空:再说一遍就成了复读。
        assert!(st.notices.is_empty());
        assert!(st.take_notices().is_empty(), "取干净以后再取只是空表");
    }

    #[test]
    fn notices_are_capped_and_lists_split_by_tab() {
        let mut st = ViewState::new();
        for i in 0..(MAX_NOTICES + 5) {
            st.push(NoticeLevel::Warn, format!("n{i}"));
        }
        assert_eq!(st.notices.len(), MAX_NOTICES);
        assert_eq!(
            st.notices.last().unwrap().message,
            format!("n{}", MAX_NOTICES + 4)
        );

        st.results = vec![track("r", "结果")];
        st.favorites = vec![track("f", "收藏")];
        st.playlist_tracks = vec![track("p", "歌单")];
        st.owned_tracks = vec![track("o", "自建")];
        assert_eq!(st.list(ListKind::Results)[0].id, "r");
        assert_eq!(st.list(ListKind::Favorites)[0].id, "f");
        assert_eq!(st.list(ListKind::Playlist)[0].id, "p");
        assert_eq!(st.list(ListKind::Owned)[0].id, "o");
        st.tab = Tab::Favorites;
        assert_eq!(st.current_list().len(), 1);
        // 最近播放不挤进上面那几份 `Vec<Track>`:它的每一行都带着时间戳。
        st.tab = Tab::History;
        assert!(
            st.current_list().is_empty(),
            "历史那一列住在 history 里,不在曲目快照里"
        );
    }

    #[test]
    fn history_snapshot_is_replaced_whole() {
        let mut st = ViewState::new();
        assert!(st.history.is_empty());
        // 整份重报,不做增量:库里那一列本来就封顶两百行,比较两次快照的代价比省下的字节贵。
        st.apply(Event::HistoryDone {
            items: vec![
                HistoryItem {
                    track: track("b", "第二首播"),
                    played_at: 200,
                },
                HistoryItem {
                    track: track("a", "第一首播"),
                    played_at: 100,
                },
            ],
        });
        assert_eq!(st.history.len(), 2);
        assert_eq!(st.history[0].track.id, "b");
        assert_eq!(st.history[1].played_at, 100);
        // 清空后引擎报回一个空 vec,旧的那两行不能留在屏幕上。
        st.apply(Event::HistoryDone { items: vec![] });
        assert!(st.history.is_empty());
    }

    #[test]
    fn playlist_and_import_events_land_where_ui_can_read_them() {
        let mut st = ViewState::new();
        st.apply(Event::PlaylistsDone {
            playlists: vec![Playlist {
                id: "p1".into(),
                name: "我的".into(),
                ..Default::default()
            }],
        });
        st.apply(Event::PlaylistDone {
            id: "p1".into(),
            name: "我的".into(),
            tracks: vec![track("1", "a"), track("2", "b")],
            subtitle: Some("来自平台 · 只读".into()),
            cover_url: None,
        });
        assert_eq!(st.open_playlist_name, "我的");
        assert_eq!(
            st.open_playlist_subtitle.as_deref(),
            Some("来自平台 · 只读")
        );
        assert_eq!(st.playlist_tracks.len(), 2);
        st.apply(Event::ImportDone {
            created: 3,
            updated: 1,
            total: 4,
            remote_deleted: true,
        });
        let last = st.notices.last().unwrap().message.clone();
        assert!(
            last.contains("新增 3") && last.contains("更新 1") && last.contains("远端集合已删除")
        );
    }

    #[test]
    fn owned_playlist_collapses_the_platform_one_and_back() {
        let mut st = ViewState::new();
        st.tab = Tab::Playlists;
        st.apply(Event::PlaylistDone {
            id: "remote".into(),
            name: "平台那份".into(),
            tracks: vec![track("p", "平台曲目")],
            subtitle: None,
            cover_url: None,
        });
        st.apply(Event::OwnedPlaylistDone {
            id: 7,
            name: "我的".into(),
            tracks: vec![track("o1", "自建一"), track("o2", "自建二")],
        });
        assert_eq!(st.owned_id, Some(7));
        assert!(st.open_playlist_id.is_empty(), "两张卡片不能同时摊开");
        assert_eq!(st.current_list().len(), 2, "歌单页下半区该读到自建那份");
        // 再点回平台卡片,自建那一列收起。
        st.apply(Event::PlaylistDone {
            id: "remote".into(),
            name: "平台那份".into(),
            tracks: vec![track("p", "平台曲目")],
            subtitle: None,
            cover_url: None,
        });
        assert_eq!(st.owned_id, None);
        assert!(st.owned_name.is_empty());
        assert_eq!(st.current_list().len(), 1);
    }

    #[test]
    fn closing_a_playlist_sweeps_whichever_column_was_open() {
        let mut st = ViewState::new();
        st.tab = Tab::Playlists;
        st.detail_from = Some(Tab::Playlists);
        st.apply(Event::PlaylistDone {
            id: "remote".into(),
            name: "平台那份".into(),
            tracks: vec![track("p", "平台曲目")],
            subtitle: Some("来自平台 · 只读".into()),
            cover_url: Some("https://img/p.jpg".into()),
        });
        assert!(st.apply(Event::PlaylistClosed), "收起是看得见的变化");
        assert!(st.open_playlist_id.is_empty());
        assert!(st.open_playlist_name.is_empty());
        assert!(st.playlist_tracks.is_empty(), "不留一份没人点的曲目");
        assert!(st.open_playlist_subtitle.is_none());
        assert!(st.open_playlist_cover.is_none());
        assert_eq!(
            st.detail_from, None,
            "页头开关得跟着收起,否则卡片墙让不了位"
        );
        // 自建那一份同理:展开过再收,两组字段都得干净。
        st.apply(Event::OwnedPlaylistDone {
            id: 7,
            name: "我的".into(),
            tracks: vec![track("o1", "自建一")],
        });
        st.apply(Event::PlaylistClosed);
        assert_eq!(st.owned_id, None);
        assert!(st.owned_tracks.is_empty());
        assert!(
            st.current_list().is_empty(),
            "回到卡片墙,下半区不该还报一份曲目"
        );
    }

    /// 发现页:栏目整份替、空回不覆盖已有数据。
    #[test]
    fn discover_sections_replace_wholesale_and_an_empty_reply_is_harmless() {
        let mut st = ViewState::new();
        st.apply(Event::DiscoverDone {
            sections: vec![DiscoverSection {
                id: "c1".into(),
                title: "推荐歌单".into(),
                kind: DiscoverKind::Playlists,
                cards: vec![DiscoverCard::default()],
            }],
        });
        assert_eq!(st.discover.len(), 1);
        // 平台某次只回了一半:旧的那一栏不能因为一次空回应就被抹掉。
        st.apply(Event::DiscoverDone { sections: vec![] });
        assert_eq!(st.discover.len(), 1, "空回不该把已经拿到手的栏目抹掉");
        // 发现页本身没有一整列曲目,只有点开详情之后才有。
        st.tab = Tab::Discover;
        assert!(
            st.current_list().is_empty(),
            "卡片墙状态没有可整列操作的列表"
        );
        st.detail_from = Some(Tab::Discover);
        st.apply(Event::PlaylistDone {
            id: "album1".into(),
            name: "一张专辑".into(),
            tracks: vec![track("a1", "曲一")],
            subtitle: Some("歌手 · 2003".into()),
            cover_url: None,
        });
        assert_eq!(st.current_list().len(), 1, "从发现页点开的详情得占据这一页");
    }

    #[test]
    fn deleting_the_open_owned_playlist_closes_its_tracks() {
        let mut st = ViewState::new();
        st.apply(Event::OwnedPlaylistDone {
            id: 7,
            name: "我的".into(),
            tracks: vec![track("o1", "自建一")],
        });
        // 引擎删完只重发名单,不会另发一条「关账」事件 —— 展开中那张不见了得自己看出来。
        st.apply(Event::OwnedPlaylists {
            items: vec![OwnedPlaylist {
                id: 9,
                name: "另一张".into(),
                count: 3,
            }],
        });
        assert_eq!(st.owned_id, None, "被删的那张不能继续占着下半区");
        assert!(st.owned_tracks.is_empty());
        // 名单里的张数得能读到,卡片上那行「N 首」就靠它。
        assert_eq!(st.owned_playlists[0].count, 3);
        // 同样的名单再来一次不该骗出一轮重绘。
        let same = Event::OwnedPlaylists {
            items: vec![OwnedPlaylist {
                id: 9,
                name: "另一张".into(),
                count: 3,
            }],
        };
        assert!(!st.apply(same), "内容没变就不必重画");
    }

    #[test]
    fn playing_resets_position_and_stopped_clears() {
        let mut st = ViewState::new();
        st.apply(Event::Playing(Box::new(playing_with(vec![line(
            0.0,
            "第一行",
            vec![],
        )]))));
        assert!(st.audio_on);
        assert_eq!(st.position, 0.0);
        st.position = 30.0;
        assert!((st.progress_ratio() - 0.15).abs() < 1e-6);
        // 起播下一首要把位置拉回 0,否则进度条会倒着走。
        st.apply(Event::Playing(Box::new(playing_with(Vec::new()))));
        assert_eq!(st.position, 0.0);
        assert!(st.active_lyric_line().is_none(), "没有歌词就没有当前行");
        st.apply(Event::Stopped);
        assert!(st.playing.is_none() && !st.audio_on && st.position == 0.0);
    }

    #[test]
    fn queue_snapshot_replaces_whole_and_dedupes() {
        use crate::events::QueueItem;
        fn item(id: i64, title: &str) -> QueueItem {
            QueueItem {
                id,
                title: title.into(),
                artists: "艺人".into(),
                source: "huawei".into(),
                cover_url: None,
                duration_seconds: Some(200.0),
            }
        }
        let mut st = ViewState::new();
        let snap = QueueSnapshot {
            items: vec![item(1, "a"), item(2, "b")],
            current: Some(1),
        };
        assert!(st.apply(Event::Queue(snap.clone())));
        assert_eq!(st.queue.items.len(), 2);
        assert_eq!(st.queue.current, Some(1));
        // 同一份快照再来一次不重绘 —— 进度 tick 会带着它每拍都到。
        assert!(!st.apply(Event::Queue(snap)));
        assert!(st.apply(Event::Queue(QueueSnapshot::default())));
        assert!(st.queue.items.is_empty());
        assert_eq!(st.queue.current, None);
    }

    #[test]
    fn durationless_progress_does_not_invent_a_ratio() {
        let mut st = ViewState::new();
        st.playing = Some(Playing {
            duration_seconds: None,
            ..Default::default()
        });
        st.position = 42.0;
        assert_eq!(st.progress_ratio(), 0.0);
        // NaN 位置也不能漏进界面。
        st.position = f64::NAN;
        assert_eq!(ViewState::clock(st.position), "0:00");
    }

    #[test]
    fn stale_position_tick_is_dropped() {
        let mut st = ViewState::new();
        st.position = 10.0;
        assert!(
            !st.apply(Event::Position { secs: 10.02 }),
            "几乎不动的 tick 不重绘"
        );
        assert!(st.apply(Event::Position { secs: 12.0 }));
        assert_eq!(st.position, 12.0);
    }

    #[test]
    fn a_drag_holds_the_bar_until_the_engine_catches_up() {
        let mut st = ViewState::new();
        st.apply(Event::Playing(Box::new(playing_with(Vec::new()))));
        st.position = 10.0;
        // 手落到进度条上:显示跟到手柄,引擎那头的旧回显一律压住。
        st.drag_to(180.0);
        assert_eq!(st.position, 180.0);
        assert!(
            !st.apply(Event::Position { secs: 10.4 }),
            "旧回显不该把进度条拽回去"
        );
        assert_eq!(st.position, 180.0);
        // 松手交出目标,而且只交一次。
        assert_eq!(st.end_drag(), Some(180.0));
        assert_eq!(st.end_drag(), None, "没在拖就不该重发 Seek");
        // 解冻之后照常跟着引擎走。
        assert!(st.apply(Event::Position { secs: 179.2 }));
        assert_eq!(st.position, 179.2);
    }

    #[test]
    fn a_lost_mouse_up_does_not_freeze_the_bar_forever() {
        let mut st = ViewState::new();
        st.apply(Event::Playing(Box::new(playing_with(Vec::new()))));
        // 拖出窗外松手:这一下没被接到,冻结也得有个顶,不能把进度条永久钉死。
        st.drag_to(200.0);
        for i in 0..DRAG_HOLD_TICKS {
            assert!(!st.apply(Event::Position { secs: 20.0 }), "第 {i} 跳该压住");
        }
        assert!(st.apply(Event::Position { secs: 20.0 }), "压够了就该放行");
        assert_eq!(st.position, 20.0);
        assert!(st.drag.is_none());
    }

    #[test]
    fn a_new_track_voids_the_drag_in_progress() {
        let mut st = ViewState::new();
        st.drag_to(90.0);
        // 换歌:上一首按到一半的拖动得作废,否则引擎的 0:00 会被当成「旧回显」压掉。
        st.apply(Event::Playing(Box::new(playing_with(Vec::new()))));
        assert!(st.drag.is_none());
        assert!(st.apply(Event::Position { secs: 0.2 }));
        assert_eq!(st.position, 0.2);
    }

    #[test]
    fn auth_events_drive_label_and_login_card() {
        let mut st = ViewState::new();
        assert_eq!(st.auth_label(), "未登录");
        st.apply(Event::Auth(AuthStatus {
            state: AuthState::Expired,
            account_key: Some("huawei:u".into()),
            ..Default::default()
        }));
        assert_eq!(st.auth_label(), "登录已过期");
        assert!(st.apply(Event::LoginRequested {
            source: "huawei".into(),
            url: "https://oauth-login.example/authorize?state=1".into(),
            scheme: "hms".into(),
        }));
        assert!(st.login_url.as_deref().unwrap().contains("authorize"));
        assert_eq!(st.login_scheme, "hms");
        // 重复的同一状态不再触发重绘。
        let again = AuthStatus {
            state: AuthState::Expired,
            ..Default::default()
        };
        st.auth = again.clone();
        assert!(!st.apply(Event::Auth(again)));
        // 只换了到期日也该重画:静默续过一张 token 后,登录态一字未动,动的就是这一项。
        assert!(st.apply(Event::Auth(AuthStatus {
            state: AuthState::Expired,
            expires_at: Some("2026-12-08T07:34:21+00:00".into()),
            ..Default::default()
        })));
    }

    #[test]
    fn favorite_toggle_only_touches_the_flag() {
        let mut st = ViewState::new();
        st.apply(Event::Playing(Box::new(playing_with(Vec::new()))));
        st.position = 40.0;
        assert!(st.apply(Event::FavoriteToggled(true)));
        assert!(st.playing.as_ref().unwrap().favorite);
        // 关键:收藏不该把进度归零,也不该重画整张播放卡之外的状态。
        assert_eq!(st.position, 40.0);
        // 同一个值再来一次没有可见变化。
        assert!(!st.apply(Event::FavoriteToggled(true)));
        // 没有在播曲目时,收藏事件被丢弃。
        st.apply(Event::Stopped);
        assert!(!st.apply(Event::FavoriteToggled(false)));
    }

    #[test]
    fn favorite_flags_are_kept_per_column_and_patched_in_place() {
        let mut st = ViewState::new();
        let a = track("1", "甲");
        let b = track("2", "乙");
        // 列还没报过标记时一律算未收藏,不能让心形凭默认值撒谎。
        assert!(!st.is_favorited(ListKind::Results, &a));
        st.apply(Event::FavoriteFlags {
            list: ListKind::Results,
            keys: vec![favorite_key(&a)],
        });
        assert!(st.is_favorited(ListKind::Results, &a));
        assert!(!st.is_favorited(ListKind::Results, &b));
        // 另一列没报过,不受影响。
        assert!(!st.is_favorited(ListKind::Playlist, &a));
        // 整份重发会纠正旧账:这一次甲不在了,就是取消收藏落地后的画面。
        st.apply(Event::FavoriteFlags {
            list: ListKind::Results,
            keys: vec![favorite_key(&b)],
        });
        assert!(!st.is_favorited(ListKind::Results, &a));
        assert!(st.is_favorited(ListKind::Results, &b));
        // 单行回执:两列里同一条都得跟着灭,不然换个页签心形又亮回去。
        st.apply(Event::FavoriteFlags {
            list: ListKind::Playlist,
            keys: vec![favorite_key(&b)],
        });
        assert!(st.apply(Event::FavoriteFlag {
            key: favorite_key(&b),
            favorite: false,
        }));
        assert!(!st.is_favorited(ListKind::Results, &b));
        assert!(!st.is_favorited(ListKind::Playlist, &b));
        // 同值重复回执不重绘。
        assert!(!st.apply(Event::FavoriteFlag {
            key: favorite_key(&b),
            favorite: false,
        }));
    }

    #[test]
    fn volume_lands_and_dedupes() {
        let mut st = ViewState::new();
        assert_eq!(st.volume, 1.0, "起手的音量与内核一致");
        // 开机报回来的那一份就是它:不报的话,上次拧到的小音量会被 100% 悄悄盖掉。
        assert!(st.apply(Event::Volume(0.35)));
        assert_eq!(st.volume, 0.35);
        assert!(!st.apply(Event::Volume(0.35)), "同值不重绘");
    }

    #[test]
    fn play_mode_lands_and_dedupes() {
        let mut st = ViewState::new();
        assert_eq!(st.mode, PlayMode::Sequential);
        assert!(st.apply(Event::PlayMode(PlayMode::Shuffle)));
        assert_eq!(st.mode, PlayMode::Shuffle);
        assert!(!st.apply(Event::PlayMode(PlayMode::Shuffle)), "同值不重绘");
        // 四档绕一圈:单曲循环是真的一档,不再被压成列表循环报回来。
        assert!(st.apply(Event::PlayMode(PlayMode::ListLoop)));
        assert_eq!(st.mode.label(), "列表循环");
    }

    #[test]
    fn login_done_clears_the_modal_and_is_idempotent() {
        let mut st = ViewState::new();
        assert!(
            !st.apply(Event::LoginDone { succeeded: true }),
            "本来就没开就不算变化"
        );
        st.apply(Event::LoginRequested {
            source: "huawei".into(),
            url: "https://example/authorize".into(),
            scheme: "hms".into(),
        });
        assert!(st.apply(Event::LoginDone { succeeded: false }));
        assert!(st.login_url.is_none());
        assert!(st.login_scheme.is_empty());
    }

    /// 日志页已经撤了,插件日志不再进状态模型。这一条钉住它不会白催一次重绘:
    /// 一次登录能连发几十条,若还按「有变化」算,界面就得跟着空画几十帧。
    #[test]
    fn plugin_log_is_ignored_by_view_state() {
        let mut st = ViewState::new();
        assert!(!st.apply(Event::PluginLog {
            source: "huawei".into(),
            level: "warn".into(),
            message: "连接超时".into(),
        }));
    }

    #[test]
    fn active_line_binary_search_edges() {
        let lines = vec![
            line(10.0, "一", vec![]),
            line(20.0, "二", vec![]),
            line(30.0, "三", vec![]),
        ];
        assert_eq!(active_line_at(&lines, 5.0), None, "前奏期间不高亮");
        assert_eq!(active_line_at(&lines, 10.0), Some(0), "整点即生效");
        assert_eq!(active_line_at(&lines, 19.9), Some(0));
        assert_eq!(active_line_at(&lines, 25.0), Some(1));
        assert_eq!(active_line_at(&lines, 999.0), Some(2), "尾后停在最后一行");
        assert_eq!(active_line_at(&[], 1.0), None);
    }

    #[test]
    fn active_word_follows_absolute_word_times() {
        let words = vec![
            Word {
                time: 100.0,
                text: "明".into(),
            },
            Word {
                time: 101.0,
                text: "天".into(),
            },
            Word {
                time: 102.5,
                text: "见".into(),
            },
        ];
        let l = line(100.0, "明天见", words);
        assert_eq!(active_word_at(&l, 100.0), Some(0), "整点即生效");
        assert_eq!(active_word_at(&l, 102.0), Some(1));
        assert_eq!(active_word_at(&l, 103.0), Some(2), "尾后停在最后一个字");
        // 行首之前的位置不该报「正在唱第一个字」。
        assert_eq!(active_word_at(&l, 95.0), None);
        assert_eq!(active_word_at(&line(0.0, "无字", vec![]), 1.0), None);
    }

    #[test]
    fn active_word_tracks_position_through_state() {
        let mut st = ViewState::new();
        st.apply(Event::Playing(Box::new(playing_with(vec![line(
            5.0,
            "明天见",
            vec![
                Word {
                    time: 5.0,
                    text: "明".into(),
                },
                Word {
                    time: 7.0,
                    text: "天".into(),
                },
            ],
        )]))));
        st.position = 6.0;
        assert_eq!(st.active_lyric_line(), Some(0));
        assert_eq!(st.active_word(), Some(0));
        st.position = 8.5;
        assert_eq!(st.active_word(), Some(1));
    }

    #[test]
    fn extrapolation_only_leads_a_short_way() {
        // 半秒之内把「已经过去多久」补到位置上:引擎 500ms 才回一条,不补就是半秒一抽。
        assert_eq!(
            ViewState::extrapolate(10.0, Some(Duration::from_millis(250))),
            10.25
        );
        // 超出上限就沿用最后一次采样 —— 再往外推就是在编。解码卡住、引擎没回来,
        // 都不该让歌词自己跑起来。
        assert_eq!(
            ViewState::extrapolate(10.0, Some(Duration::from_secs(30))),
            10.8
        );
        // 没采到过就不假装有时刻。
        assert_eq!(ViewState::extrapolate(10.0, None), 10.0);
        // 坏位置不借外推洗成一个好看懂的数。
        assert!(
            ViewState::extrapolate(f64::NAN, Some(Duration::from_secs(1))).is_nan(),
            "NaN 进去只能是 NaN 出来,不能凭空变成一个能用的数"
        );
    }

    #[test]
    fn the_blend_hands_over_without_leaving_the_track() {
        // 两头都是钉住的:刚接到样本就在旧轨上,走完了就在新轨上。
        assert_eq!(ViewState::blend(10.0, 11.0, 0.0), 10.0);
        assert_eq!(ViewState::blend(10.0, 11.0, 1.0), 11.0);
        assert_eq!(ViewState::blend(10.0, 11.0, 0.5), 10.5);
        // u 越界与坏数都不许把值甩到两条轨迹之外。
        assert_eq!(ViewState::blend(10.0, 11.0, 9.0), 11.0);
        assert_eq!(ViewState::blend(10.0, 11.0, -3.0), 10.0);
        assert_eq!(ViewState::blend(10.0, 11.0, f64::NAN), 11.0);
        // 旧轨是坏数时就地放弃淡化,别把一栏词拖成 NaN。
        assert_eq!(ViewState::blend(f64::NAN, 11.0, 0.5), 11.0);
    }

    #[test]
    fn a_broken_sample_stream_snaps_instead_of_sliding() {
        // 台阶够小才淡化:一 tick 的量,淡到新轨上的全程都在能听出的范围内。
        let step = ViewState::eased(2.4, Duration::from_millis(400), 3.0, Duration::ZERO);
        assert!(step < 2.9, "小台阶没淡出去: {step}");
        // 差得远说明中间没采到样(暂停很久、掉线重来、一次长 seek),
        // 这时候淡过去等于让字横扫好几行,得像换歌一样当场到位。
        assert_eq!(
            ViewState::eased(0.0, Duration::from_millis(400), 30.0, Duration::ZERO),
            30.0
        );
        assert_eq!(
            ViewState::eased(180.0, Duration::from_millis(400), 12.0, Duration::ZERO),
            12.0
        );
    }

    #[test]
    fn lyric_clock_follows_the_sampled_moment() {
        let mut st = ViewState::new();
        // 没在播:位置就是位置,不编时间。
        assert_eq!(st.lyric_now(), 0.0);
        assert_eq!(st.position_at, None);
        st.apply(Event::Playing(Box::new(playing_with(vec![line(
            0.0,
            "晴",
            vec![],
        )]))));
        // 刚盖上章,外推量几乎为零:歌词不能跑到采样前面去。
        let lead = st.lyric_now() - st.position;
        assert!((0.0..0.1).contains(&lead), "起播那一刻就飘了: {lead}");
        // 位置前进了就得重新盖章,不然外推会从旧时刻起算,越推越野。
        st.apply(Event::Position { secs: 3.0 });
        assert!(st.position_at.is_some());
        // 但新样本落地的这一瞬,画面不能一把被拽到新位上:旧那条轨迹还在淡出期内。
        // 按引擎的真实步长摆:上一条是 400ms 前采到的 2.4,自己外推到了 2.8。
        st.prev_position = 2.4;
        st.prev_at = Some(Instant::now() - Duration::from_millis(400));
        let eased = st.lyric_now();
        assert!(eased < 2.95, "新样本一落地就换轨了: {eased}");
        // 淡到尽头就必须完全是新轨那一支,不能永远停在旧的那条上。
        assert!(
            (ViewState::eased(
                0.0,
                Duration::from_millis(700),
                3.0,
                Duration::from_millis(250)
            ) - 3.25)
                .abs()
                < 1e-9,
            "淡化走完了就该交权"
        );
        // 拖动预览也是「刚知道的当前位置」:手柄停住的那一下歌词不能往回跳。
        st.drag_to(12.0);
        assert!((0.0..0.1).contains(&(st.lyric_now() - 12.0)));
        // 停播之后没有「刚采到」这回事了,外推必须归零。
        st.apply(Event::Stopped);
        assert_eq!(st.position_at, None);
        assert_eq!(st.lyric_now(), 0.0);
    }

    #[test]
    fn a_paused_song_does_not_let_the_lyric_run_ahead() {
        let mut st = ViewState::new();
        st.apply(Event::Playing(Box::new(playing_with(vec![line(
            0.0,
            "晴",
            vec![],
        )]))));
        st.apply(Event::Position { secs: 30.0 });
        // 出声时外推在走:字要跟着声音往前滑。
        assert!(st.audio_on);
        assert!(st.position_at.is_some());
        // 暂停没有事件可等,播放键就地翻新 `audio_on`。那一刻之后采样不再前进,
        // 再外推就是字走在声音前面,而且永远停在「最后位置 + 上限」那个假地方。
        st.audio_on = false;
        assert_eq!(st.lyric_now(), 30.0);
        // 恢复播放就把外推接回来,不必等下一条 `Position`。
        st.audio_on = true;
        assert!(st.lyric_now() >= 30.0);
    }

    #[test]
    fn a_pending_song_does_not_light_the_pause_button() {
        let mut st = ViewState::new();
        // 开机那份待播:歌名与秒数都摆上去了,声音还没起。
        let pending = Playing {
            title: "曲".into(),
            duration_seconds: Some(200.0),
            audio_on: false,
            ..Default::default()
        };
        st.apply(Event::Playing(Box::new(pending)));
        st.apply(Event::Position { secs: 90.0 });
        assert!(st.playing.is_some(), "待播也得把歌名摆在播放条上");
        assert_eq!(st.position, 90.0);
        assert!(!st.audio_on, "什么都没响却报成出声,播放键就画成了暂停");
        // 歌词时钟跟着停住:待播那一首不许自己往前滑。
        assert_eq!(st.lyric_now(), 90.0);
        // 按下播放键后引擎重发那一份,才把出声接回来。
        st.apply(Event::Playing(Box::new(playing_with(Vec::new()))));
        assert!(st.audio_on);
    }

    #[test]
    fn clock_formats_minutes_and_guards_bad_input() {
        assert_eq!(ViewState::clock(0.0), "0:00");
        assert_eq!(ViewState::clock(65.4), "1:05");
        assert_eq!(ViewState::clock(600.0), "10:00");
        assert_eq!(ViewState::clock(-3.0), "0:00");
        assert_eq!(ViewState::clock(f64::INFINITY), "0:00");
    }

    #[test]
    fn tab_labels_are_unique_and_default_is_discover() {
        assert_eq!(Tab::default(), Tab::Discover);
        // 下标换算必须往返一致,否则页签栏一点就跳错页。
        for (ix, tab) in Tab::ALL.into_iter().enumerate() {
            assert_eq!(Tab::from_index(tab.index()), tab);
            assert_eq!(Tab::from_index(ix), tab);
        }
        assert_eq!(Tab::from_index(99), Tab::Discover, "越界退回首页");
        assert_eq!(Tab::labels().len(), Tab::ALL.len());
        let names: Vec<_> = Tab::ALL.iter().map(|t| t.label()).collect();
        assert_eq!(
            names,
            vec!["发现", "搜索", "歌单", "收藏", "最近播放"],
            "发现是「进来先看看」,得排在搜索前面"
        );
        assert_ne!(Tab::Search.label(), Tab::History.label(), "页签名不能撞车");
    }
}
