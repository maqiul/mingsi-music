//! UI 线程与播放引擎之间的消息表。
//!
//! 两边不共享状态,只传值:[`Command`] 由 UI 发、引擎线程消费;[`Event`] 由引擎(或宿主
//! 服务)发、UI 消费。这样做的原因是插件调用是**同步阻塞**的——`PluginClient` 走 stdio
//! 等 JSON-RPC 响应,一次搜索可能几百毫秒,一次登录能卡几分钟。把它放在 gpui 主线程里
//! 跑会直接冻结窗口,所以另起一条工作线程,UI 只等消息。
//!
//! 表里的负载都用协议类型(`Track` / `Playlist` / `LyricLine`),它们在 mingsi-proto 里
//! 已经是可序列化的纯数据,UI 侧只读不改。

use mingsi_proto::types::{
    Access, AuthStatus, DiscoverSection, LyricLine, Playlist, PlaylistKind, Track,
};

/// UI → 引擎。
#[derive(Debug, Clone)]
pub enum Command {
    /// 在已连上的源上搜一页。
    Search {
        query: String,
    },
    /// 拉一次歌单列表。
    LoadPlaylists,
    /// 拉一次发现页的栏目(首页推荐 + 官方榜)。
    LoadDiscover,
    /// 点开发现页某一栏的第 `index` 张卡。引擎按卡片档位分岔:曲目直接起播,
    /// 专辑/艺人/歌单/榜单读详情。界面不该知道哪一档对应哪一种调用。
    OpenDiscover {
        section: usize,
        index: usize,
    },
    /// 打开一个歌单的首页曲目。
    OpenPlaylist {
        id: String,
        kind: PlaylistKind,
    },
    /// 读一次自建歌单的名单。建、删、改名、加歌之后都得重发一次。
    LoadOwnedPlaylists,
    /// 新建一张自建歌单。名字空着就不该发出来。
    CreatePlaylist {
        name: String,
    },
    /// 新建一张歌单,顺手把某列的第 `index` 首收进去。
    /// 界面不知道新建出来的 id,所以「建单」与「加入」由界面分两条命令串不起来 ——
    /// 只能让引擎一个回合办完,否则用户还得再点一次加号。
    CreatePlaylistWith {
        name: String,
        list: ListKind,
        index: usize,
    },
    /// 改名。`id` 只能是自建的,平台那一份本端改不了。
    RenamePlaylist {
        id: i64,
        name: String,
    },
    /// 删一张自建歌单。只删名单,里面的曲目仍留在库里。
    DeletePlaylist {
        id: i64,
    },
    /// 打开一张自建歌单,把它当成「当前这一列」。
    OpenOwnedPlaylist {
        id: i64,
    },
    /// 收起展开中的那一张,回到歌单卡片墙。曲目快照也跟着清 —— 留在引擎里,
    /// 下次进这一页会先闪一份上一张的列表,像是没点开。
    ClosePlaylist,
    /// 把某列的第 `index` 首收进指定自建歌单。已在里面就报错,不静默去重 ——
    /// 不报错的话,用户会以为点成功了而歌单根本没收进去。
    AddToPlaylist {
        playlist: i64,
        list: ListKind,
        index: usize,
    },
    /// 从自建歌单里移走第 `position` 首。只断关系,曲目本身还留在库里。
    RemoveFromPlaylist {
        playlist: i64,
        position: usize,
    },
    /// 把当前上下文(搜索结果 / 收藏 / 刚打开的歌单)建队并从第 `index` 首起播。
    PlayFrom {
        list: ListKind,
        index: usize,
    },
    /// 把列表里第 `index` 首追加到队尾。不抢在播:排进去只是「等着」。
    Enqueue {
        list: ListKind,
        index: usize,
    },
    /// 收藏 / 取消收藏列表里的某一行(不限于在播那首)。
    ToggleFavoriteTrack {
        list: ListKind,
        index: usize,
    },
    /// 跳到队列里的第 `index` 首并立即播放。
    PlayQueueIndex {
        index: usize,
    },
    /// 删除队列里的第 `index` 首。
    RemoveFromQueue {
        index: usize,
    },
    /// 清空队列并停止播放。
    ClearQueue,
    /// 播放 / 暂停二选一。
    TogglePlay,
    Next,
    Prev,
    Seek {
        secs: f64,
    },
    Volume {
        value: f32,
    },
    /// 收藏 / 取消收藏当前在播的曲目。
    ToggleFavorite,
    /// 播放模式切到下一档。界面上只有一颗键,不是随机、循环两颗开关 ——
    /// 模式本身是个单值,摆两个开关等于暗示「可以既随机又循环」。
    CyclePlayMode,
    /// 音质切到另一档。只改下次解析地址时的偏好,不动手上这一首 ——
    /// 为了换个码率把正在听的位置丢掉,是笔划不来的账。
    CycleQuality,
    /// 从平台导入收藏到本地库(累积分页,末页才提交)。
    ImportFavorites,
    /// 列出本地收藏,用于「收藏」页签与建队。
    LoadFavorites,
    /// 列出最近播放。只读本机库,不等插件握手 —— 离线也该看得见自己听过什么。
    LoadHistory,
    /// 抹掉最近播放。清的是「听过」这件事,曲库里的歌一首不少。
    ClearHistory,
    /// 走一次 OAuth 登录(可能长时间阻塞,等宿主回填回调)。
    Login,
    /// 联网校验一次登录态。
    Verify,
    /// 退出登录:清内存会话 + 清宿主命名空间。
    Logout,
    /// 请求一次进度回显(定时器驱动,顺带触发自动切歌)。
    PingPosition,
}

/// 建队所依据的列表。引擎侧只保留最近一份,免得 UI 传整个数组回来。
/// 可哈希是因为收藏标记要按列分开存:一列一份,重读时就整列替换,不留旧账。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ListKind {
    Results,
    Favorites,
    Playlist,
    /// 自建歌单展开后那一列。与 `Playlist` 分开是因为后者只读(平台下发的),
    /// 行尾那键在两边干的不是一件事:那边只能「加入」,这边还能「移出」。
    Owned,
    /// 最近播放那一列。行尾的键与收藏页一样,但没有「从这一列移走」——
    /// 单行抹掉一次「听过」说不清是什么意思,要清就整列清。
    History,
}

/// 播放模式。四档都映射到播放器内核的同名档位上,界面那颗循环键点一下走一档。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlayMode {
    /// 顺序播完到队尾就停。
    #[default]
    Sequential,
    /// 列表循环。
    ListLoop,
    /// 单曲循环:反复放手上这一首。
    OneLoop,
    /// 随机,一轮内不重复。
    Shuffle,
}

impl PlayMode {
    /// 悬停说明与提示语里念的名字。
    pub fn label(self) -> &'static str {
        match self {
            PlayMode::Sequential => "顺序播放",
            PlayMode::ListLoop => "列表循环",
            PlayMode::OneLoop => "单曲循环",
            PlayMode::Shuffle => "随机播放",
        }
    }

    /// 播放条上那颗键每点一次走到的下一档。顺序在前,因为它是「什么都没开」的默认态;
    /// 然后按影响范围从小到大:整张列表循环、只绕手上这一首、最后才是会重洗队列的随机
    /// —— 动静最大那一档该放在需要明确点过去的位置。
    /// 顺序写在这里而不是写在界面里:档位是引擎的事实,不该由某个按钮的画法决定。
    pub fn next(self) -> Self {
        match self {
            PlayMode::Sequential => PlayMode::ListLoop,
            PlayMode::ListLoop => PlayMode::OneLoop,
            PlayMode::OneLoop => PlayMode::Shuffle,
            PlayMode::Shuffle => PlayMode::Sequential,
        }
    }

    /// 落盘用的稳定标识。刻意不用 [`PlayMode::label()`]:那是给人看的那一列字,
    /// 措辞一改就会让上一版存下的档位读不出来,用户的循环设置白丢。
    pub fn token(self) -> &'static str {
        match self {
            PlayMode::Sequential => "sequential",
            PlayMode::ListLoop => "list-loop",
            PlayMode::OneLoop => "one-loop",
            PlayMode::Shuffle => "shuffle",
        }
    }

    /// 把存下的标识收成一个档位。认不出的一律回默认那档:读不懂旧值顶多是设置回退,
    /// 弹窗报错才是给用户添堵。连字符与下划线、大小写都当同一个写法:手改过库的人
    /// 不该因为少打了一横就被静静地说「你没设过」。
    pub fn from_token(raw: &str) -> Self {
        let key: String = raw
            .chars()
            .filter(|ch| *ch != '-' && *ch != '_')
            .flat_map(char::to_lowercase)
            .collect();
        match key.as_str() {
            "listloop" => PlayMode::ListLoop,
            "oneloop" => PlayMode::OneLoop,
            "shuffle" => PlayMode::Shuffle,
            _ => PlayMode::Sequential,
        }
    }
}

/// 想听的音质。只有两档,因为音源侧就只认这两个值;摆第三档「高解析」是骗人的 ——
/// 平台给不出来的东西,菜单里写了也拿不到。
///
/// 它是「优先想要」而不是「已经在听」:能不能给无损取决于版权与会员,实际拿到哪一档
/// 由音源回话,那一份写在在播信息的角标上,不该由这颗键代答。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Quality {
    /// 有损。默认,谁都给得出来。
    #[default]
    Standard,
    /// 无损。拿不到时音源自己回落到能给的最高档。
    Lossless,
}

impl Quality {
    /// 透传给音源的标识。与华为音源的 `normalize_quality` 对得上。
    pub fn token(self) -> &'static str {
        match self {
            Quality::Standard => "standard",
            Quality::Lossless => "lossless",
        }
    }

    /// 胶囊上那两个字,也是提示语里念的名字。
    pub fn label(self) -> &'static str {
        match self {
            Quality::Standard => "标准",
            Quality::Lossless => "无损",
        }
    }

    /// 点一次换到另一档。两档没得排序,跳来跳去就是它。
    pub fn next(self) -> Self {
        match self {
            Quality::Standard => Quality::Lossless,
            Quality::Lossless => Quality::Standard,
        }
    }

    /// 把音源报回来的字符串收成一个档位。认不出的一律当标准:宁可少说,
    /// 也不能拿一个没听懂的词在界面上谎称无损。
    pub fn from_token(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "lossless" | "flac" | "sq" | "hires" | "hi-res" => Quality::Lossless,
            _ => Quality::Standard,
        }
    }
}

/// 一行曲目在收藏表里的身份。用「音源 id + 平台曲目 id」而不是本地录音行 id:
/// 界面手里只有平台 `Track`,它不该为了对个勾先去查一次本地库。
pub fn favorite_key(track: &Track) -> String {
    format!("{}:{}", track.source, track.id)
}

/// 一张自建歌单的元信息。曲目不在这儿:展开哪张才单独发一份
/// [`Event::OwnedPlaylistDone`],否则每次列名单都得把全部曲目读一遍。
/// `count` 跟着走,卡片上那行「N 首」就不必为它再跑一次库。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedPlaylist {
    pub id: i64,
    pub name: String,
    pub count: usize,
}

/// 引擎/宿主 → UI。
#[derive(Debug, Clone)]
pub enum Event {
    /// 插件握手成功,能力位已拿到。
    Connected {
        source: String,
        name: String,
        capabilities: Vec<String>,
    },
    /// 插件起不来或握手失败,UI 要给出人话。
    ConnectFailed {
        message: String,
    },
    SearchDone {
        query: String,
        tracks: Vec<Track>,
        has_more: bool,
    },
    PlaylistsDone {
        playlists: Vec<Playlist>,
    },
    /// 发现页的整页栏目。整份发:栏目本来就一次给全,做增量只会让某一栏凭空消失。
    DiscoverDone {
        sections: Vec<DiscoverSection>,
    },
    /// 展开一张卡片后的曲目。专辑、艺人、榜单都走这一条 —— 它们对界面来说
    /// 是同一件事:「一页只读曲目 + 一行来路说明」,不值得各发明一种事件。
    PlaylistDone {
        id: String,
        name: String,
        tracks: Vec<Track>,
        /// 页头那行灰字:歌单是来源说明,专辑是「歌手 · 年份」,艺人是流派。
        subtitle: Option<String>,
        /// 详情自带的封面地址;没有就留 None,由界面回落到占位块。
        cover_url: Option<String>,
    },
    /// 自建歌单的名单。整份发:量级是几十张,不值得做增量。
    OwnedPlaylists {
        items: Vec<OwnedPlaylist>,
    },
    /// 展开某张自建歌单后的曲目快照。
    OwnedPlaylistDone {
        id: i64,
        name: String,
        tracks: Vec<Track>,
    },
    /// 展开态被收起。平台与自建两组字段一起清,页面回到卡片墙那一种长相。
    PlaylistClosed,
    FavoritesDone {
        tracks: Vec<Track>,
    },
    /// 最近播放的快照。整份发,与收藏同一套做法:量级封顶两百行,不值得做增量。
    HistoryDone {
        items: Vec<HistoryItem>,
    },
    /// 导入结果:新增/更新条数与是否远端已删。
    ImportDone {
        created: usize,
        updated: usize,
        total: usize,
        remote_deleted: bool,
    },
    /// 在播快照整份重发一次。`url` 已脱敏,签名地址原文不上这道通道。
    /// 出声与否跟着这一份走:开机续上的那一首是「待播」,画面有歌而 `audio_on` 为 false。
    Playing(Box<Playing>),
    /// 播放队列的最新快照。只在队列内容或当前下标变化时发送。
    Queue(QueueSnapshot),
    /// 播放位置推进;引擎判定播完时会自行切歌。
    Position {
        secs: f64,
    },
    /// 停止/切歌后的空态。
    Stopped,
    Auth(AuthStatus),
    /// 在播曲目的收藏态变了。单独立一条是因为重发 [`Event::Playing`]
    /// 会把进度归零,而收藏不该打断播放。
    FavoriteToggled(bool),
    /// 某一列里哪些行已经是收藏。整份发来:界面只认「在这份里 = 已点亮」,
    /// 不然刚收藏的歌刷新一次就又变成未收藏,那颗心形就成了谎话。
    FavoriteFlags {
        list: ListKind,
        keys: Vec<String>,
    },
    /// 单行收藏态翻转的回执,让那一格当场变下去,不用等下一次整份。
    FavoriteFlag {
        key: String,
        favorite: bool,
    },
    /// 音量变了。开机时报一次是必需的:界面自己那份默认值是 100%,
    /// 不报就等于把用户上次拧到的小音量悄悄拧回去。
    Volume(f32),
    /// 播放模式变了(开机时也报一次,界面才不会停在默认值上)。
    PlayMode(PlayMode),
    /// 想要的音质变了。同样是开机报一次。
    Quality(Quality),
    /// 宿主收到了插件的开窗请求。
    LoginRequested {
        source: String,
        url: String,
        scheme: String,
    },
    /// 登录流程结束(成功、失败或取消),UI 可以收起登录卡。
    LoginDone {
        succeeded: bool,
    },
    PluginLog {
        source: String,
        level: String,
        message: String,
    },
    /// 一次操作的结论性提示(成功或失败),UI 直接进 toast。
    Notice {
        level: NoticeLevel,
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLevel {
    Info,
    Warn,
    Error,
}

/// 在播曲目快照,字段够 UI 画播放条与歌词。
#[derive(Debug, Clone, Default)]
pub struct Playing {
    pub title: String,
    pub artists: String,
    /// 专辑名。本地库里没有就留空串,由界面决定是省掉这一行还是补个占位符。
    pub album: String,
    pub source: String,
    pub track_id: String,
    pub cover_url: Option<String>,
    pub quality: String,
    pub access: Access,
    pub duration_seconds: Option<f64>,
    pub lyrics: Vec<LyricLine>,
    pub favorite: bool,
    /// 发这一份时是否真在出声。「屏幕上摆着一首歌」与「声音在响」是两件事:
    /// 开机续上的那一首(待播)与取流失败的落点都是 false。
    /// 漏了它,按钮就会在什么都没响的时候画成暂停。
    pub audio_on: bool,
}

/// 队列里的一项。字段是 UI 展示所需的全部内容,不含平台签名地址。
#[derive(Debug, Clone, PartialEq)]
pub struct QueueItem {
    /// 本地录音行 ID。同一首歌可能在不同音源下被合并到同一行,所以它是稳定的。
    pub id: i64,
    pub title: String,
    /// 已拼成一行的艺人文本。
    pub artists: String,
    pub source: String,
    pub cover_url: Option<String>,
    pub duration_seconds: Option<f64>,
}

/// 队列快照。`current` 是当前项在 `items` 里的下标。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QueueSnapshot {
    pub items: Vec<QueueItem>,
    pub current: Option<usize>,
}

/// 最近播放的一行。`played_at` 是 UNIX 毫秒 —— 界面拿它跟当下做一次减法就得出
/// 「3 分钟前」,不必为一句相对时间把日期库拖进应用层。
#[derive(Debug, Clone)]
pub struct HistoryItem {
    pub track: Track,
    pub played_at: i64,
}

impl Event {
    /// 便于出错处一行收敛。
    pub fn error(message: impl Into<String>) -> Self {
        Event::Notice {
            level: NoticeLevel::Error,
            message: message.into(),
        }
    }

    pub fn info(message: impl Into<String>) -> Self {
        Event::Notice {
            level: NoticeLevel::Info,
            message: message.into(),
        }
    }
}
