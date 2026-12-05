//! gpui 外壳:把 [`ViewState`] 画成界面,把点击翻译成 [`Command`]。
//!
//! 版式走「侧栏 + 页头三段式 + 曲目列表 + 底部通栏播放条」。所谓版式不是
//! 像素复刻,而是把一套可复用的尺度钉住:页头用小字英文标签起头、大字标题其次、灰色
//! 副标题收尾;间距走 8px 网格;圆角分三档;序号、时长、时间、百分比这些纯数字一律等宽
//! —— 数字对齐了,一屏才看得出是排过版的。带中文的句子不塞进等宽,否则字形会散。
//! 主色只留给选中项、在播行、进度条与收藏这几处,余下全走中性。
//!
//! 分层是刻意的:归约规则在 [`crate::state::ViewState::apply`],线程与插件调用在
//! [`crate::engine::EngineHandle`],配色与明暗在 [`crate::appearance`],这里既不认识
//! `PluginClient`,也不判断一条事件该怎么落地。于是换皮不动逻辑,逻辑改动全部有离线单测兜着。
//!
//! 事件是**轮询**取的:pump 任务每隔 [`PUMP`] 醒一次,用 `try_iter` 抽干通道。插件调用可能
//! 阻塞几秒到几分钟,若在 gpui 主线程上等通道,窗口直接冻住;而 crossbeam 的 `Receiver`
//! 没有 async 接口,所以定时抽干是最省事、且不会跨线程碰 `App` 的做法。
//!
//! 色值一个都不写死:所有取色走 `theme::*()` 语义令牌,深浅两套由 [`crate::appearance`]
//! 重新派生。因此本文件里出现的具体数字只有尺寸,没有颜色。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossbeam_channel::Receiver;
use gpui::{
    App, Bounds, Entity, FocusHandle, Pixels, ScrollHandle, Task, WindowBounds, WindowHandle,
    WindowOptions, point, px, size,
};
use gpui_widgets::{SearchInput, TextInput, ToastHost, theme};

use crate::appearance::{
    APP_NAME, DEFAULT_FONT_SIZE, DEFAULT_RADIUS, LyricSpot, Prefs, WindowFrame,
};
use crate::engine::EngineHandle;
use crate::events::{Event, ListKind};
use crate::host::AppHost;
use crate::state::ViewState;
use lyrics::{Follow, Strip};
use playlist::Naming;

/// 取事件的间隔。比引擎的 tick(500ms)密,进度条看着才不卡。
/// 播放器模式里的歌词不按它走:那一栏要逐帧,见 [`ANIM`]。
pub const PUMP: Duration = Duration::from_millis(120);
/// 播放器模式下催重绘的心跳,取本机实测的帧间隔(约 10ms,100Hz 屏)。
///
/// 为什么光靠 `Window::request_animation_frame()` 不够:那个调用在 gpui 的 Windows 平台层
/// 只落下一次回调,并没有把窗口重新排进合成器的帧队列(`schedule_frame` 是空的)。
/// 真机取数是「每次被叫醒连画三帧就停住」,要等下一条 Position 的 notify 才再接上 ——
/// 于是画面每半秒冻一次,然后一帧把半秒的位移一次补完,看着就是「卡顿 ↔ 忽然变快」。
/// 这里补一条定时器把它顶住:定时器和 vsync 对不齐不要紧,gpui 自己会把两次绘制夹到
/// 刷新周期上,画不出比屏幕更多的帧。
pub const ANIM: Duration = Duration::from_millis(10);

// TEMP 诊断:歌词卡顿的现场取数。设了环境变量 `MINGSI_LYRIC_TRACE` 才打,没设就一句
// 不说。一个报「两帧之间隔了多久、这一帧画到哪儿」,一个报「位置样本隔多久到一条、
// 值跳了多少」。前者定帧率,后者定台阶。拿到数就把这一整段删掉。
thread_local! {
    static FRAME_PREV: std::cell::Cell<Option<Instant>> = const {
        std::cell::Cell::new(None)
    };
    static SAMPLE_PREV: std::cell::Cell<Option<(Instant, f64)>> = const {
        std::cell::Cell::new(None)
    };
}

/// 设了诊断变量才该干活。钉一次:每帧去查一回环境变量不值得。
fn traced() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("MINGSI_LYRIC_TRACE").is_some())
}

/// 两条日志得能对上时间,所以都打同一个起点以来的毫秒数。
fn trace_clock(now: Instant) -> f64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let start = *START.get_or_init(|| now);
    (now - start).as_secs_f64() * 1000.0
}

/// 一帧:距上一帧多久、这一帧把歌词推到了哪儿、歌词那一块自己花了多久、在唱那一字此刻
/// 大出多少、整行的排版宽度走了多少、那一字被填到几分亮,以及平台怎么看这个窗口(在前台吗、
/// 还在被呈现吗)。后两项决定 33ms 那道闸门吃没吃。`row` 是为了回答另一个问题:字变大时
/// 兄弟字有没有被挤着走;`fill` 回答的是:尺寸不动的那几帧里,有没有别的东西在动。
// 参数多是因为这一行就是要一次看完所有量:拆成结构体只是为了一枚临时探针多建一个类型。
#[allow(clippy::too_many_arguments)]
pub(super) fn trace_frame(
    start: Instant,
    here: f64,
    scroll: f32,
    gain: f32,
    row: f32,
    fill: f32,
    act: bool,
    vis: bool,
) {
    if !traced() {
        return;
    }
    let now = Instant::now();
    let cost = (now - start).as_secs_f64() * 1000.0;
    let gap = FRAME_PREV.with(|cell| {
        let prev = cell.replace(Some(now));
        prev.map(|at| (now - at).as_secs_f64() * 1000.0)
    });
    eprintln!(
        "t={:.0} frame gap={gap:?} cost={cost:.2} act={act} vis={vis} here={here:.3} scroll={scroll:.2} gain={gain:.2} row={row:.2} fill={fill:.3}",
        trace_clock(now)
    );
}

/// 一条位置样本:隔多久到、比上一条前进了多少。两条相减就知道画面一把要跳多少。
pub(super) fn trace_sample(secs: f64) {
    if !traced() {
        return;
    }
    let now = Instant::now();
    let note = SAMPLE_PREV.with(|cell| {
        let prev = cell.replace(Some((now, secs)));
        prev.map(|(at, last)| ((now - at).as_secs_f64() * 1000.0, secs - last))
    });
    eprintln!(
        "t={:.0} sample secs={secs:.3} note={note:?}",
        trace_clock(now)
    );
}

/// 此刻的墙钟毫秒。只为一行「3 分钟前」而不把日期库拖进应用层,所以它不能是
/// `Instant`:那个从进程起步算,跟库里存的绝对时间根本不在一个原点上。
/// 读不到就退到 0:那一刻每一行都会算成「刚刚」,说错了的是时钟,不是这张名单。
pub(super) fn wall_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

// -- 尺寸(单位 px)。集中在这里,免得各分区各写一套然后渐渐跑偏。 --
const SIDER: f32 = 240.;
/// 自绘标题栏的高度。它同时就是顶栏:账号与工具键全排在这一行里,
/// 所以这里比控件库默认的 36 高出一截 —— 30 的图标键加上下留白才不显得挤。
/// 侧栏顶上的品牌位也按这个高度对齐,两边的分隔线才落在同一条水平线上。
const TITLE_BAR: f32 = 48.;
/// 播放条的高度。也是两行,但进度在顶上:那一条线兼作播放条与正文之间的分隔线,
/// 所以不再另外画一根死线。顶行就是 `Slider` 自己报的那 32(`control_size` 10 上下各
/// 撞 11 的内边距),剩下的 68 全给信息与控制 —— 进度条横到整宽,才看得出
/// 「这首歌走到哪儿了」是这一屏的头等信息。通栏贴底、不四周留白也不拐圆角,
/// 两种页面长相共用同一个数,切页才不跳高度。
const PLAYER_BAR: f32 = 100.;
/// 播放页大封面的边长。整屏就靠这一张图撑,小到认不出专辑就白做了。
const PLAYER_COVER: f32 = 360.;
/// 播放页正文的最大宽度。页头与正文共用这个上限并整体居中:窗口再宽,
/// 封面与歌词也不会被拉成两个各自靠边的孤岛,左右外边距永远是一对。
const PLAYER_SHELF: f32 = 1040.;
/// 播放页歌词栏的宽度上限。歌词本身只有那么宽,不限宽的话窗口一宽,
/// 多出来的全变成封面与歌词之间的空白走廊。
const PLAYER_PANE_W: f32 = 560.;
/// 播放页顶行高:返回键、「播放器模式」与音质角标都排在这一行里。
const PLAYER_HEAD: f32 = 52.;
/// 取色最多看多少个像素点。封面常见 300x300,抽到两千点已经够稳,又不必每帧啃满九万。
const TINT_SAMPLES: usize = 2048;

// -- 圆角三档:卡片、控件、封面。以前各处随手写 8,现在同一类东西必须是同一个数。
// 这三个数是基准值(默认档位下就是最终像素),画到界面上之前一律过 `rad()`。 --
const RAD_CARD: f32 = 14.;
const RAD_CTRL: f32 = 10.;
const RAD_COVER: f32 = 8.;

/// 字号那一档相对默认档的倍数。只管算术,好让它能离线测:数坏掉(非有限或 0)就当没改过,
/// 宁可不放大,也不能把正文算成一个认不出来的数。
fn font_factor(size: f32) -> f32 {
    if size.is_finite() && size > 0. {
        size / DEFAULT_FONT_SIZE
    } else {
        1.
    }
}

/// 圆角那一档相对默认档的倍数。0 是合法值(直角档),所以只挡非有限数;
/// 分母是默认档那个 10,永远不会是 0。
fn radius_factor(radius: f32) -> f32 {
    if radius.is_finite() {
        radius / DEFAULT_RADIUS
    } else {
        1.
    }
}

/// 当前字号档的系数。偏好存的是绝对像素,而换算只需要一个系数,
/// 所以从令牌回读而不是从 `Prefs` 传:一屏之上有十几个调用点,逐个传参早晚会漏。
pub(super) fn font_scale() -> f32 {
    font_factor(theme::with(|t| t.font_size))
}

/// 硬编码的像素字号 → 当前档位的字号。界面上那些 `text_size(px(14.))` 是照着默认档排的,
/// 换档时整批跟着缩放。默认档下系数是 1,画面上一个像素都不动。
/// 歌词那几处不吃它:它们另有自己的倍数,再乘一次就是双重放大。
pub(super) fn fs(size: f32) -> Pixels {
    px(size * font_scale())
}

/// 基准圆角 → 当前档位的圆角。写成 `rad(RAD_CARD)` 仍然说得清是哪一档,
/// 而直角档能把每个数都压成 0 —— 真直角,不是「看着像直角」。
pub(super) fn rad(base: f32) -> Pixels {
    px(base * radius_factor(theme::with(|t| t.border_radius)))
}

/// 纯数字走等宽。时间、序号、百分比全用它,一屏的数字才能竖向对齐;
/// 带中文的短句不走 —— 等宽字体里的中文会回退,字距反而更乱。
/// 系统里真没有这款字体时 DirectWrite 会退回默认字体,不会把字换成空白。
const MONO: &str = "Consolas";
/// 顶栏右侧那一排的总宽:账号胶囊(吃掉余量)+ 四颗 30 的图标键 + 四段 8 的间距 + 8 的右内边距。
/// 之所以要算成一个常量而不是交给内容自己撑开:`TitleBar` 的 `extra_trailing` 外壳只有
/// `flex_shrink_0` 没有宽度,量不到内容的 max-content;胶囊又必须留一个定死的槽位,
/// 否则「刷新」键在有/无之间切换时,整排会跟着左右抖。
/// 搜索框搬去搜索页之后,顶栏的宽度下限只剩这一排加窗口三键:侧栏 240 + 256 + 138 ≈ 634。
const TITLE_TOOLS: f32 = 96. + 4. * 30. + 4. * 8. + 8.;
/// 登录弹窗开着时,每隔多少个 pump 跳读一次剪贴板。一跳 120ms,4 跳就是约 480ms ——
/// 比人手快,又不至于把剪贴板链敲得太密。
const CLIP_TICKS: u32 = 4;
/// 剪贴板文本的长度上限。回调地址用不了 4 KiB,超长的一律不认 —— 免得一整篇文档
/// 被当成回调读进来,也免每半秒拷一次大对象。
const CLIP_MAX: usize = 4096;
/// 主窗口开起来的大小。三段式布局加上歌词面板,1060 宽已经偏挤;
/// 再窄就该把歌词隐掉而不是挤扁列表。
const MAIN_W: f32 = 1180.;
const MAIN_H: f32 = 760.;
/// 窗口停下多久之后才把新位置写下去。拖动一路都是几十个坐标,
/// 每帧开一次文件纯磨磁盘;等它静下来,用户察觉不到,崩了也丢不了什么。
const GEOMETRY_QUIET: Duration = Duration::from_millis(1500);

/// 上次那个方框 → 这次开主窗口的方式。没记过、或记下的坐标已经不在任何屏幕上
/// (拔掉一台副屏之后就会这样),都退回居中:把窗口开进虚空等于把应用弄丢了一回。
pub fn main_window_bounds(frame: Option<WindowFrame>, cx: &App) -> WindowBounds {
    let fallback = Bounds::centered(None, size(px(MAIN_W), px(MAIN_H)), cx);
    let Some(frame) = frame.filter(WindowFrame::usable) else {
        return WindowBounds::Windowed(fallback);
    };
    if !visible_at(frame.x, frame.y, cx) {
        return WindowBounds::Windowed(fallback);
    }
    // `Bounds::new` 不吃 `usable` 那一层检查,坐标在这里已经量过一遍了。
    let bounds = Bounds::new(
        point(px(frame.x), px(frame.y)),
        size(px(frame.width), px(frame.height)),
    );
    if frame.maximized {
        WindowBounds::Maximized(bounds)
    } else {
        WindowBounds::Windowed(bounds)
    }
}

/// 主窗口开起来该是什么样子。首次开窗与「从托盘里重开」共用这一条:两处各写一份
/// 标题栏与节流设置,迟早分叉。
pub fn main_window_options(frame: Option<WindowFrame>, cx: &App) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(main_window_bounds(frame, cx)),
        // 关掉平台那道默认节流:窗口不被认为在前台时,它把帧钉到 33ms(约 30fps)。
        // 对播放器模式这一刀是错的 —— 歌词是连续位移,30fps 一眼就是一顿一顿。
        // 真机取数:四分半里有四分落在 28-42ms 一档,而绘制本身不花钱。
        // 节奏改由应用自己拿:只在开着播放页且正在出声时逐帧催,见 [`ANIM`] 与 `Shell::lyric_hot`;
        // 窗口一最小化平台就不再要帧,那条路自然不转。
        // 省电那一档(low_power_frame_interval)与高温那一档留着不动。
        inactive_frame_interval: None,
        // 系统标题栏在深色主题下仍然是浅的,整块顶部会割裂。这里隐掉它,
        // 由 `ui` 里的 TitleBar 自绘;拖拽、双击最大化、贴靠布局仍然归系统管,
        // 靠的是命中测试区域(WindowControlArea),不是自己写的拖动逻辑。
        ..gpui_widgets::transparent_titlebar_options(APP_NAME)
    }
}

/// 这个左上角还能不能在任何一块屏幕上摸到东西。两边各留 60×30 的余量:
/// 只剩一个边框在外面,窗口既拖不动也点不着,与丢了没区别。
pub(super) fn visible_at(x: f32, y: f32, cx: &App) -> bool {
    cx.displays().into_iter().any(|display| {
        let area = display.bounds();
        let left = area.origin.x.as_f32();
        let top = area.origin.y.as_f32();
        x + 60. > left
            && x < left + area.size.width.as_f32() - 60.
            && y + 30. > top
            && y < top + area.size.height.as_f32() - 30.
    })
}

/// 「量到静下来的值才写」的节流器。主窗口与歌词窗各养一份,算法共用。
///
/// 为什么不直接每拍写:拖动窗口是一路几十个坐标,而设置文件是整份重写的。
/// 但也不能只在退出时写 —— 窗口能被进程被杀的方式收掉。
#[derive(Debug)]
pub struct Settled<T> {
    /// 最近量到的那一个值。`None` = 这一轮还没量到过。
    latest: Option<T>,
    /// 已经写下去的那一个值。与 `latest` 相同就说明文件不欠着。
    saved: Option<T>,
    /// 最早允许落盘的时刻。
    due: Instant,
}

impl<T: Copy + PartialEq> Settled<T> {
    /// 以文件里已有的值起手:那一个值不必再写一遍。
    pub fn loaded(value: Option<T>) -> Self {
        Self {
            latest: None,
            saved: value,
            due: Instant::now(),
        }
    }

    /// 喂进一个刚量到的值。该落盘就把它返回,并把下一轮推开 `quiet`;否则 `None`。
    pub fn note(&mut self, value: T, now: Instant, quiet: Duration) -> Option<T> {
        if self.latest != Some(value) {
            // 数字还在动:先不写,也把静下来的时刻往后推。
            self.latest = Some(value);
            self.due = now + quiet;
            return None;
        }
        if now < self.due || self.saved == Some(value) {
            return None;
        }
        self.saved = Some(value);
        self.due = now + quiet;
        Some(value)
    }
}

/// 外壳的启动配置:设置往哪儿落、开起来是什么偏好。
/// 存的是整份 [`Prefs`] 而不是一个 `dark`:桌面歌词窗的开关与字号也要落同一个文件,
/// 只传一个 bool 就得在 Shell 里再养一份偏好,两边一打架就开始丢东西。
#[derive(Debug, Clone)]
pub struct ShellConfig {
    pub data_dir: PathBuf,
    pub prefs: Prefs,
}

/// 根视图:要「看得见」的东西都在 [`ViewState`] 里,这里只多出两个输入框与三条出站依赖。
pub struct Shell {
    state: ViewState,
    engine: EngineHandle,
    host: Arc<AppHost>,
    rx: Receiver<Event>,
    config: ShellConfig,
    dark: bool,
    query: Entity<SearchInput>,
    callback: Entity<TextInput>,
    focus: FocusHandle,
    /// 主区的滚动位置。切页时归零,否则从长长的列表跳到搜索页会落在半截处。
    /// 它只管卡片墙与各种列表,详情那一列另用一个把手。
    scroll: ScrollHandle,
    /// 详情态那一列曲目的滚动位置。它和卡片墙必须分家:共用一个把手,点开一张卡就得先把墙
    /// 归零 —— 于是「跳到顶部」与「跳进详情」连着放两帧,页面看着抽了一下。分开之后墙一路
    /// 停在原处,详情从自己的零开始,返回也直接落回走之前那一屏。
    detail_scroll: ScrollHandle,
    /// 顶栏账号胶囊的气泡菜单是否展开。`Popover` 是受控组件,得有人替它记住。
    account_open: bool,
    /// 菜单里那行倒计时上一次画出去的秒数。心跳本来只在状态真变了才重画,而倒计时
    /// 是自己往前走的,引擎与播放都不会为它发事件——于是由这一格替它补那一秒一跳。
    /// 菜单一合上就作废:不在眼前的数字不该占心跳。
    countdown_shown: Option<String>,
    /// 行尾「加入歌单」的选单开在哪一行。同一时刻只允许一个开着,
    /// 否则长列表往下翻会留下一堆没人收的浮层。
    picker_row: Option<(ListKind, usize)>,
    /// 建单 / 改名弹窗。开着时记着建的是哪一张。
    naming: Option<Naming>,
    /// 删单确认弹窗。存 `id + 名字`:确认框里得把名字写给用户看。
    confirm_del: Option<(i64, String)>,
    /// 「关闭时要不要问一句」那个弹窗是否开着。只在托盘真的建起来时才会开,
    /// 没托盘时问「收进哪儿」是句空话,见 `Shell::ask_close`。
    closing: bool,
    /// 「设置」弹窗是否开着。主题、播放、关闭三栏都挤在那一个方框里,
    /// 见 `settings`。入口只有标题栏那颗齿轮键。
    settings_open: bool,
    /// 弹窗里那格「记住我的选择」勾了没有。它只是一个本轮待提交的勾选:
    /// 每次开弹窗都从不勾开始 —— 把上一次的勾选留到下一次,等于替人记着他没打算记的事。
    remember_close: bool,
    /// 歌单名输入框。新建与改名共用一个实体 —— 两者本来就不会同时开着。
    name_input: Entity<TextInput>,
    /// 右侧「播放列表」抽屉是否展开。`Drawer` 是值组件,开关状态只能由宿主记。
    queue_open: bool,
    /// 全屏「播放器模式」是否开着。它盖住标题栏以下、播放条以上的整块区域。
    player_page: bool,
    /// 歌词栏的手动翻阅状态:滚了多少、什么时候交还给播放时钟。播放页与桌面歌词窗
    /// 共用一份 —— 同一套「翻开了就先别抢」的规矩不该有两个主人。
    lyric_follow: Follow,
    /// 封面取色结果:url → 平均色。取一次就记住,别让每帧都去啃几万像素。
    /// 存的是原始 RGB 而不是底色:底色跟明暗主题走,切主题时得能重新算。
    cover_tints: HashMap<String, (f32, f32, f32)>,
    /// 轻提示容器。控件库自己管显示、到期、悬停暂停与上限,宿主只把新提示投进去。
    toast: Entity<ToastHost>,
    /// pump 任务必须存字段:gpui 在 Task 被 drop 时取消它。
    pump: Option<Task<()>>,
    /// 歌词逐帧重画的心跳。平台层不会自续帧循环,得有人一直把窗口叫醒,见 [`ANIM`]。
    /// 它不需要开关:每一跳自己问一次「现在该不该逐帧」,不该就睡回 [`PUMP`] 那一档。
    lyric_pump: Option<Task<()>>,
    /// 登录弹窗期间上一条看过的剪贴板文本。用来判定「用户刚刚复制了新东西」,
    /// 弹窗不在时置空。见 [`clip_callback`]。
    clip_seen: Option<String>,
    /// 距下次读剪贴板还差多少跳。与 [`CLIP_TICKS`] 配合做节流。
    clip_tick: u32,
    /// 封面加载失败只报一次。键是 source + 条目 key + 错误类别,不含 URL。
    cover_errors: Arc<Mutex<HashSet<(String, String, String)>>>,
    /// 桌面歌词窗。`WindowHandle` 本身不持所有权,窗口被人换掉(Alt+F4)就只会让
    /// `update` 报 Err —— 那里就是把这里清回 `None` 并改回偏好的地方,见 [`Shell::sync_lyric`]。
    lyric_win: Option<WindowHandle<DesktopLyric>>,
    /// 启动时要不要把桌面歌词恢复出来。开窗口这件事留到第一拍再做:根视图还没建完
    /// 就催 gpui 再开一块,顺序上说不通。
    lyric_restore: bool,
    /// 开机那一页的数据要不要补拉一次。默认页是发现页,它得联网才有卡片;而音源是
    /// 引擎线程握手回来的,建 `Shell` 那会儿还没连上,当场发 `LoadDiscover` 只会换来
    /// 一句「音源未连接」。于是留个开关,等 `connected` 落地再走一次 [`Shell::set_tab`]。
    boot_pull: bool,
    /// 主窗口方框的落盘节流。拖动没有回调可挂(那条路归系统),只能每帧量一次。
    frame_settled: Settled<WindowFrame>,
    /// 歌词窗那个点的同一套节流。
    lyric_settled: Settled<LyricSpot>,
}

/// 桌面歌词窗的视图:一块透明、置顶、整条可拖的横条,只画当前这一句。
///
/// 它不算时间也不碰引擎 —— 两句字由主窗推进来,三个动作又一律回主窗落地。
/// 排版取色在 [`lyric_window`],内容拼装是 [`lyrics::strip_text`] 那个纯函数。
pub struct DesktopLyric {
    /// 主窗实体。存实体而不是 `WindowHandle<Shell>`:动作要落在 Shell 的状态上。
    /// 反过来不会构成循环引用 —— 主窗拿的是一个不保命的 `WindowHandle`。
    shell: Entity<Shell>,
    /// 这一条要画的字。由 [`Shell::sync_lyric`] 每拍推一次。
    strip: Strip,
    /// 字号倍数。用户按 ＋/－ 改,主窗落盘后再推回来 —— 视图自己不养偏好。
    scale: f32,
    /// 指针在不在这块窗口上。平时桌面上只留字,悬停才把工具排吐出来。
    hovered: bool,
}

mod account;
mod browse;
mod buttons;
mod chrome;
mod close;
mod cover;
mod discover;
mod icons;
mod lyric_window;
mod lyrics;
mod pages;
mod player_bar;
mod player_page;
mod playlist;
mod queue;
mod settings;
mod shell;
mod signals;
mod table;
#[cfg(test)]
mod tests;
mod tint;
mod tone;
mod transport;
