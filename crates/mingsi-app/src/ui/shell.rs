//! 外壳骨架与运行时管道:建根视图、收事件、发命令。
//!
//! [`Shell::new`] 起一条轮询任务,引擎事件由 [`Shell::beat`] 一批取走;根视图只按
//! `queue_open` 与 `player_page` 两个开关决定中间那块摆列表还是摆全屏播放页。跨页面共用的
//! 小事——切标签、换主题、命令发不出去时的兜底提示——也住在这儿。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use chrono::Local;
use crossbeam_channel::Receiver;
use gpui::{
    App, Bounds, Context, FocusHandle, Focusable, InteractiveElement, IntoElement, ParentElement,
    Pixels, Render, ScrollHandle, Styled, TitlebarOptions, Window, WindowBackgroundAppearance,
    WindowBounds, WindowKind, WindowOptions, div, linear_color_stop, linear_gradient, point,
    prelude::*, px,
};
use gpui_widgets::{SearchInput, TextInput, ToastConfig, ToastHost, text_input::InputSize, theme};
use mingsi_proto::types::Track;

use crate::appearance::{self, LyricSpot, Prefs, WindowFrame};
use crate::engine::{EngineHandle, PREEMPTIVE_RELOGIN_SECONDS};
use crate::events::{Command, Event, NoticeLevel};
use crate::host::AppHost;
use crate::state::{MAX_NOTICES, Tab, ViewState};

use super::account::renew_line;
use super::lyric_window::{LyricAsk, lyric_bounds};
use super::lyrics::{SCALE_MAX, SCALE_MIN, Strip, bump_scale, strip_text};
use super::signals::clip_callback;
use super::tone::{artists_line, toast_items};
use super::{
    ANIM, CLIP_MAX, CLIP_TICKS, DesktopLyric, Follow, GEOMETRY_QUIET, PUMP, Settled, Shell,
    ShellConfig, font_scale, trace_sample,
};

impl Focusable for Shell {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 先量一下窗口停在哪儿。只动两个私有缓存与一个文件,不改状态也不 `notify`:
        // 渲染里起一轮重绘就是个死循环。
        self.note_frame(window);
        // 字号那一档换算成 rem 基准。gpui 里 `text_sm()`、`gap_2()`、`p_3()` 这些全部
        // 走 `rems()`,乘上这个数等于给整屏做一次网页缩放 —— 字与间距一起长,才不会
        // 出现「字大了、行距没变」那种挤成一团的样子。硬写的像素字号则由 `fs()` 接管,
        // 两者拿的是同一个系数。桌面歌词窗不在这里:它有自己的倍数,见 `lyric_window`。
        window.set_rem_size(px(16. * font_scale()));
        // 播放器模式的底色要一直铺到窗口最下沿 —— 底部播放条那一块也属于这一页。
        // 所以渐变在根上铺一次:正文与播放条各铺各的,接缝处必然错开一档。
        let page_bg = if self.player_page {
            Some(self.page_tint(window, cx))
        } else {
            None
        };
        // 中间那一块有两种长相:日常是「侧栏 + 列表」,开了播放器模式就整块
        // 换成大封面加歌词。两种情况下播放条都留着 —— 切歌键不能走丢;标题栏则只在
        // 日常那一侧,播放器模式拿页头当拖窗区,见 [`Shell::player_head`]。
        let body = if self.player_page {
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_row()
                .child(self.player_page(window, cx))
        } else {
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_row()
                .child(self.sider(cx))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        // 系统那条标题栏在深色主题下是浅的,留着就是一条割裂的白带。
                        .child(self.title_bar(cx))
                        // 主区不再需要一行工具栏:搜索与账号都在标题栏里了。
                        // 右侧那块常驻歌词也撤了:列表本该吃到整宽,想逐行看词就进播放器模式。
                        //
                        // `.flex().flex_col()` 不能省:正文那一层的 `flex_1` 只在弹性容器里
                        // 算数,父级是 Block 的话它就长成内容那么高,滚动视口等于内容,滚轮
                        // 永远滑不动。缘由记在 [`Shell::content`] 那一段。
                        .child(
                            div()
                                .flex_1()
                                .min_h_0()
                                .flex()
                                .flex_col()
                                .child(self.content(cx)),
                        ),
                )
        };
        // 抽屉也是浮层,但它得停在播放条上沿。遮罩是 `absolute().inset_0()`,吃的是
        // 父节点的边界:挂在根上就盖满整窗,把播放条右端的音量与百分比一并压住。
        // 所以挂进 body —— 父节点只到播放条上沿为止。`deferred` 仍然画在最上层,
        // 不跟着父节点的兄弟排座次。条件渲染 + 稳定 id 照旧,否则关闭钮的鼠标状态
        // 会在每帧重建时丢掉。
        let drawer = if self.queue_open {
            Some(self.queue_drawer(cx).into_any_element())
        } else {
            None
        };
        let body = body.when_some(drawer, |d, drawer| d.child(drawer));
        let root = div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::bg_layout())
            .when_some(page_bg, |d, (top, bottom)| {
                // 渐变从上往下走:gpui 的 0° 指向上,越大顺时针转,180° 就是顶到底。
                d.bg(linear_gradient(
                    180.,
                    linear_color_stop(top, 0.),
                    linear_color_stop(bottom, 1.),
                ))
            })
            .text_color(theme::text())
            .track_focus(&self.focus_handle(cx))
            // 侧栏从窗口最上沿一直画到播放条,标题栏只占右边那一格:左边那一竖条
            // (品牌 + 导航 + 状态)才是一整块面板,不会被标题栏的下边框横着切断。
            .child(body)
            .child(self.player_bar(cx))
            // 浮层得排在根视图最后一个子元素、滚动容器之外,否则会被裁剪或盖不住内容。
            .child(self.login_modal(cx))
            .child(self.name_modal(cx))
            .child(self.delete_modal(cx))
            .child(self.close_modal(cx))
            .child(self.settings_modal(cx));
        root.child(self.toast.clone())
    }
}
impl Shell {
    pub fn new(
        engine: EngineHandle,
        rx: Receiver<Event>,
        host: Arc<AppHost>,
        config: ShellConfig,
        cx: &mut Context<Self>,
    ) -> Self {
        let dark = config.prefs.dark;
        // 上次开着就要恢复。但开窗口留到第一拍:`Shell::new` 里根视图还没建完。
        let lyric_restore = config.prefs.desktop_lyric;
        // 文件里已有的两个窗口坐标拿来起手:那两组值不必再写一遍。
        let saved_frame = config.prefs.window;
        let saved_spot = config.prefs.lyric;
        // 回车搜索的回调只能在建控件时挂(`on_search` 吃的是 `self`),所以在这里就把
        // 实体句柄关进闭包。控件自己已经把当前文本递过来了,不必再回头读。
        let shell = cx.entity();
        let query = cx.new(move |cx| {
            SearchInput::new(cx)
                .placeholder("搜索歌曲、歌手或歌单名")
                // 用 large 那一档(40 高)。搜索框现在住在搜索页正文里,不再跟顶栏
                // 那些 30 的图标键争高低 —— 它是这一页的主操作,就该是页面上最大的一件控件。
                .size(InputSize::Large)
                .on_search(move |text, _, cx| {
                    let query = text.to_string();
                    shell.update(cx, |this, cx| this.search(query, cx));
                })
        });
        let callback = cx.new(|cx| TextInput::new(cx).placeholder("粘贴跳转回来的回调地址"));
        // 歌单名输入框。占位词写「新建」那一份就行:改名时弹窗里已经灌进了旧名字。
        let name_input = cx.new(|cx| TextInput::new(cx).placeholder("给歌单起个名字"));
        // 上限与状态那侧的待发表对齐:刷屏时屏幕上最多堆这么多条。
        let toast = cx.new(|cx| {
            ToastHost::new(cx).config(ToastConfig {
                max_count: MAX_NOTICES,
                ..ToastConfig::default()
            })
        });
        let mut this = Self {
            state: ViewState::new(),
            engine,
            host,
            rx,
            config,
            dark,
            query,
            callback,
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            detail_scroll: ScrollHandle::new(),
            account_open: false,
            countdown_shown: None,
            picker_row: None,
            naming: None,
            confirm_del: None,
            closing: false,
            settings_open: false,
            remember_close: false,
            name_input,
            queue_open: false,
            player_page: false,
            lyric_follow: Follow::default(),
            cover_tints: HashMap::new(),
            toast,
            pump: None,
            lyric_pump: None,
            clip_seen: None,
            clip_tick: 0,
            cover_errors: Arc::new(Mutex::new(HashSet::new())),
            lyric_win: None,
            lyric_restore,
            boot_pull: true,
            frame_settled: Settled::loaded(saved_frame),
            lyric_settled: Settled::loaded(saved_spot),
        };
        let executor = cx.background_executor().clone();
        this.pump = Some(cx.spawn(async move |this, cx| {
            loop {
                executor.timer(PUMP).await;
                let Some(shell) = this.upgrade() else { return };
                cx.update(|cx| shell.update(cx, |shell, cx| shell.beat(cx)));
            }
        }));
        // 逐帧心跳。开关不放在外面:那样就得从任务自己的回调里把它 drop 掉,
        // 等于在轮询途中拆掉正在跑的未来。于是让它自己每一跳问一句该用什么节奏 ——
        // 不逐帧的时候只是睡得久一点,一次空转都不占。
        let executor = cx.background_executor().clone();
        let mut steady = PUMP;
        this.lyric_pump = Some(cx.spawn(async move |this, cx| {
            loop {
                executor.timer(steady).await;
                let Some(shell) = this.upgrade() else { return };
                let hot = cx.update(|cx| {
                    shell.update(cx, |shell, cx| {
                        let hot = shell.lyric_hot();
                        if hot {
                            cx.notify();
                        }
                        hot
                    })
                });
                steady = if hot { ANIM } else { PUMP };
            }
        }));
        this
    }

    /// 歌词要不要逐帧推。播放器模式开着、正在出声、而且这一首确实有词,才要 ——
    /// 那时每一帧读到的位置都是新的,少画一帧就看得出纳。
    /// 其余场合交给 pump 的 120ms 心跳就够:整窗重画一次不便宜,不该空转。
    fn lyric_hot(&self) -> bool {
        self.player_page
            && self.state.audio_on
            && self
                .state
                .playing
                .as_ref()
                .is_some_and(|song| !song.lyrics.is_empty())
    }

    /// 倒计时那一行有没有跳出新的数字。见 [`Shell::beat`]。
    ///
    /// 只在菜单展开时算:合着的浮层没人看,不该为它每秒重画一次整窗。
    /// 已经进了提前量、或者远到不数秒的那几档没有会走的数字,自然也不催。
    fn countdown_ticked(&mut self) -> bool {
        let shown = if self.account_open {
            renew_line(
                self.state.auth.expires_at.as_deref(),
                Local::now(),
                PREEMPTIVE_RELOGIN_SECONDS,
            )
            .and_then(|line| line.clock)
        } else {
            None
        };
        // 只有「新数字且不是空」才催:菜单刚合上那一下也从 Some 变成了 None,
        // 但那时已经没人在看,重画一次纯属多余。
        let changed = shown.is_some() && shown != self.countdown_shown;
        self.countdown_shown = shown;
        changed
    }

    /// 一跳:抽干事件 → 跟随状态往前推一步 → 真有变化才重绘 → 把新提示说出口 → 兜剪贴板。
    pub(super) fn beat(&mut self, cx: &mut Context<Self>) {
        let mut changed = false;
        for ev in self.rx.try_iter() {
            // 起播一首新词就把翻阅作废:上一首滚到一半的位置按到新曲上,只会让开头几行在画面外。
            if matches!(ev, Event::Playing(_)) {
                self.lyric_follow.reset();
            }
            // TEMP 诊断:样本到的间隔与步长。查完删。
            if let Event::Position { secs } = &ev {
                trace_sample(*secs);
            }
            changed |= self.state.apply(ev);
        }
        // 手动翻阅到点就交还给播放时钟。这一步只能放在心跳里:渲染不该改状态,
        // 而暂停时再没有别的东西会催一次重绘 —— 不接这一跳,歌词就永远停在用户翻开的地方。
        if self.lyric_follow.expire(Instant::now()) {
            changed = true;
        }
        // 账号菜单里那行倒计时是自己走的,引擎与播放都不会为它发一条事件。
        // 菜单开着时由心跳补这一跳:数字换了才催重绘,没换就一次都不催。
        if self.countdown_ticked() {
            changed = true;
        }
        // 提示到点自己走:控件库的 ToastHost 自带计时器,宿主只负责把新的一条投进去。
        if changed {
            cx.notify();
        }
        // 开机落在哪一页,就把那一页的「进页补一次数据」补上。必须等 `connected`:
        // 引擎那侧插件还没握手回来。走 `set_tab` 而不是直接发命令,默认页与
        // 用户自己点进来的那一页才是同一个长相。
        if self.boot_pull && self.state.connected {
            self.boot_pull = false;
            self.set_tab(self.state.tab, cx);
        }
        // 第一拍才恢复桌面歌词:那时主窗已经开完,显示器坐标也是真的。
        if self.lyric_restore {
            self.lyric_restore = false;
            self.set_desktop_lyric(true, cx);
        }
        // 浮窗不算时间,只吃这一拍推过去的两句字;顺手确认它还在 —— 用户能从那边把它关掉。
        self.sync_lyric(cx);
        // 心跳是最后一道投递:直接改状态却绕过 `say` 的地方,最坏也只是晚一拍。
        self.flush_notices(cx);
        self.watch_clip(cx);
    }

    /// 把状态里攒下的提示投给 `ToastHost`。显示、到期、关闭都在容器里做,宿主不留第二份账。
    pub(super) fn flush_notices(&mut self, cx: &mut Context<Self>) {
        let items = toast_items(&self.state.take_notices());
        if items.is_empty() {
            return;
        }
        self.toast.update(cx, |host, cx| {
            for item in items {
                host.show(item, cx);
            }
        });
    }

    /// 落一条事件,并把因此产生的提示当场说出去。走这条路的提示不必等到下一拍心跳才浮现。
    pub(super) fn say(&mut self, ev: Event, cx: &mut Context<Self>) {
        if self.state.apply(ev) {
            cx.notify();
        }
        self.flush_notices(cx);
    }

    /// 浏览器拿不住 `hms://` 这种自定义协议 —— 授权完了要么报「找不到应用」,要么弹个
    /// 确认框。用户能做的最省事动作就是「复制地址栏」。既然都复制了,就不必再让他粘一次:
    /// 命中回调形状就直接交给插件,手动粘贴那条路仍然留着。
    ///
    /// 剪贴板是用户的隐私面,所以**只在弹窗开着时读**:弹窗一关就复位,平时一次都不碰。
    pub(super) fn watch_clip(&mut self, cx: &mut Context<Self>) {
        if self.state.login_url.is_none() {
            self.clip_seen = None;
            self.clip_tick = 0;
            return;
        }
        self.clip_tick += 1;
        if self.clip_tick < CLIP_TICKS {
            return;
        }
        self.clip_tick = 0;
        let scheme = self.state.login_scheme.clone();
        let raw = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .filter(|text| text.len() <= CLIP_MAX);
        // 第一次读只用来定基线:那之后才算「用户新复制了东西」。
        let seen = self.clip_seen.take();
        self.clip_seen = raw.clone();
        let Some(url) = clip_callback(raw.as_deref(), seen.as_deref(), &scheme) else {
            return;
        };
        self.submit_login(url, cx);
    }

    /// 指令队列是有界的,塞不进去就说一句,而不是默默丢掉用户的点击。
    pub(super) fn send(&mut self, cmd: Command, cx: &mut Context<Self>) {
        if !self.engine.send(cmd) {
            self.say(
                Event::Notice {
                    level: NoticeLevel::Warn,
                    message: "引擎正忙,这条指令先丢了".into(),
                },
                cx,
            );
        }
    }

    /// 托盘菜单交回来的播放控制。窗口已经收起来了也照样得能切歌:根视图与引擎都还活着。
    /// 走 `send` 而不是 `engine.send`,是为了塞不进队列时那句「引擎正忙」的提示。
    pub fn tray_command(&mut self, cmd: Command, cx: &mut Context<Self>) {
        self.send(cmd, cx);
    }

    /// 退出前的收尾。收引擎必须赶在拆窗口之前:窗口一没,Shell 的 pump 就再不会跑,
    /// 而插件子进程要靠工作线程退出时那一次 `shutdown` 带走。重复调用安全。
    pub fn prepare_exit(&mut self) {
        self.closing = false;
        self.engine.stop();
    }

    /// 用户交回回调 URL(空串表示放弃)。引擎那边正阻塞等这一条。
    pub(super) fn submit_login(&mut self, url: String, cx: &mut Context<Self>) {
        let message = if self.host.deliver_callback(&url) {
            if url.is_empty() {
                "已取消登录"
            } else {
                "回调已交给插件,正在换取凭据"
            }
        } else {
            "没有等待中的登录请求了"
        };
        self.say(Event::info(message), cx);
    }

    pub(super) fn set_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        self.state.tab = tab;
        self.scroll.set_offset(point(px(0.), px(0.)));
        // 进页面顺手补一次数据,省掉「先切页再找刷新键」。
        match tab {
            // 发现页一次要跑好几端点,拿「空不空」当门控:拉回来过一次就不再自动重拉,
            // 要刷新走右上角那颗。失败了仍然是空,下次进这一页能自然重试。
            Tab::Discover if self.state.discover.is_empty() => {
                self.engine.send(Command::LoadDiscover);
            }
            Tab::Playlists => {
                if self.state.playlists.is_empty() {
                    self.engine.send(Command::LoadPlaylists);
                }
                // 自建那一份读的是本机库,便宜,所以每次进页都重读一遍:
                // 在搜索页加过歌再回来看,卡片上的首数已经是新的了。
                self.engine.send(Command::LoadOwnedPlaylists);
            }
            Tab::Favorites if self.state.favorites.is_empty() => {
                self.engine.send(Command::LoadFavorites);
            }
            // 最近播放每次进页都重读:它每起播一次就会变。拿「空不空」当门控的话,
            // 刚听过的那首就永远看不见 —— 这一页存在的意义恰恰是它。
            Tab::History => {
                self.engine.send(Command::LoadHistory);
            }
            _ => {}
        }
        cx.notify();
    }

    /// 这一行是否正在播。快照里只有标题与艺人,那就按这两项对齐。
    pub(super) fn is_current(&self, track: &Track) -> bool {
        self.state
            .playing
            .as_ref()
            .is_some_and(|p| p.title == track.title && p.artists == artists_line(track))
    }

    /// 改一项偏好并落盘。落盘失败只提示一句,不拦住界面动作 ——
    /// 效果用户当场已经看到了,记不住是下一次启动的事。
    pub(super) fn tweak_prefs(&mut self, cx: &mut Context<Self>, tweak: impl FnOnce(&mut Prefs)) {
        tweak(&mut self.config.prefs);
        if let Err(e) = appearance::save_prefs(&self.config.data_dir, &self.config.prefs) {
            let message = format!("设置已生效,但没能记住它: {e}");
            self.say(
                Event::Notice {
                    level: NoticeLevel::Warn,
                    message,
                },
                cx,
            );
        }
    }

    /// 记下主窗口停在哪儿。渲染每一帧都会量一次,但只有「数字停下来」且
    /// 「与文件里那份不同」时才真的写盘,细节见 [`Settled`]。
    /// 写失败不提示:渲染里不能催重绘,而窗口下一次挪动自然还会再试。
    fn note_frame(&mut self, window: &Window) {
        // 最大化与全屏时 gpui 报的是「还原尺寸」,那正是下次退出最大化该回到的方框。
        let (maximized, bounds) = match window.window_bounds() {
            WindowBounds::Windowed(bounds) => (false, bounds),
            WindowBounds::Maximized(bounds) | WindowBounds::Fullscreen(bounds) => (true, bounds),
        };
        let frame = WindowFrame {
            x: bounds.origin.x.as_f32().round(),
            y: bounds.origin.y.as_f32().round(),
            width: bounds.size.width.as_f32().round(),
            height: bounds.size.height.as_f32().round(),
            maximized,
        };
        let Some(frame) = self
            .frame_settled
            .note(frame, Instant::now(), GEOMETRY_QUIET)
        else {
            return;
        };
        self.config.prefs.window = Some(frame);
        let _ = appearance::save_prefs(&self.config.data_dir, &self.config.prefs);
    }

    /// 记下歌词窗摆在哪儿。走 `tweak_prefs`:这一条是从心跳里叫的,能提示。
    fn note_lyric_spot(&mut self, spot: LyricSpot, cx: &mut Context<Self>) {
        let Some(spot) = self
            .lyric_settled
            .note(spot, Instant::now(), GEOMETRY_QUIET)
        else {
            return;
        };
        self.tweak_prefs(cx, move |prefs| prefs.lyric = Some(spot));
    }

    /// 切深浅:先把这一项写进偏好,再整份打到令牌上,最后催一轮重绘。顺序反了会先看到一帧旧配色。
    ///
    /// 为什么不再单独拿一个 `bool` 去 `apply`:令牌现在由明暗、主色、圆角、字号、动效五件事
    /// 共同派生,只递一个布尔就会把其余四项重置回默认 —— 那就是「切一下主题,设置里调的东西全部
    /// 默默跑回去」那种查半天的问题。
    pub(super) fn toggle_theme(&mut self, cx: &mut Context<Self>) {
        let dark = !self.dark;
        self.tweak_theme(cx, move |prefs| prefs.dark = dark);
    }

    /// 改主题类的偏好只走这一条:写进 `Prefs` 并落盘,再拿整份偏好重打一次令牌。
    /// 只改偏好不打令牌是「设了要重启才生效」,只打令牌不改偏好是「这一眼好看、下次又跑掉」。
    pub(super) fn tweak_theme(&mut self, cx: &mut Context<Self>, tweak: impl FnOnce(&mut Prefs)) {
        self.tweak_prefs(cx, tweak);
        appearance::apply(&self.config.prefs);
        // 标题栏那颗太阳/月亮与播放器模式的底色都读这一份,得跟着偏好走。
        self.dark = self.config.prefs.dark;
        // 令牌是进程级的,已经开着的窗口不会自己重画,得显式催一轮。
        cx.refresh_windows();
        cx.notify();
    }

    /// 开或关桌面歌词窗。开关同时落盘:下次启动直接恢复,不必每天再点一次。
    ///
    /// 记住的是「最后真正成了什么」而不是用户想要什么 —— 开不起来时文件里不该留个
    /// `true`,否则下次启动又白开一次。
    pub(super) fn set_desktop_lyric(&mut self, on: bool, cx: &mut Context<Self>) {
        if on {
            if self.lyric_win.is_none() {
                self.open_lyric_window(cx);
            }
        } else if let Some(win) = self.lyric_win.take() {
            // 只是请它关闭,不当场销毁:`remove_window` 就是置一个待关标记,
            // 由 gpui 在这一轮更新结束后收掉。
            let _ = win.update(cx, |_, window, _| window.remove_window());
        }
        let got = self.lyric_win.is_some();
        if self.config.prefs.desktop_lyric != got {
            self.tweak_prefs(cx, move |prefs| prefs.desktop_lyric = got);
        }
        // 入口键得跟着换实心/空心,不然点了看不出成没成。
        cx.notify();
    }

    /// 开那块透明置顶的窗口。失败只报一句提示:桌面上少一横条不该拖累主界面。
    fn open_lyric_window(&mut self, cx: &mut Context<Self>) {
        let shell = cx.entity();
        let scale = self.config.prefs.lyric_scale;
        // 用户上次拖到过哪儿就摆哪儿;没记过、或那个点已经不在任何屏幕上,才走底部居中。
        let bounds = lyric_bounds(self.config.prefs.lyric, cx);
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("桌面歌词".into()),
                    appears_transparent: true,
                    traffic_light_position: None,
                }),
                // PopUp 在 Windows 上就是 `WS_EX_TOOLWINDOW | WS_EX_TOPMOST`:
                // 常驻最上层,且不进任务栏 —— 一横条歌词挂到任务栏上只会碍事。
                kind: WindowKind::PopUp,
                // 真透明,而不是一个深色矩形布在桌面上。
                window_background: WindowBackgroundAppearance::Transparent,
                // 不抢焦点:开它那一刻用户可能正在主窗里打字。
                focus: false,
                show: true,
                // 拖动靠整窗的 `WindowControlArea::Drag`,而那条路要求窗口本身可动。
                is_movable: true,
                is_resizable: false,
                is_minimizable: false,
                ..Default::default()
            },
            move |_, cx| cx.new(|_| DesktopLyric::new(shell, scale)),
        );
        match opened {
            // 立刻推一次快照:等下一拍要空等满 120ms,开起来先是一片空不太好看。
            Ok(win) => {
                self.lyric_win = Some(win);
                self.sync_lyric(cx);
            }
            Err(e) => {
                let message = format!("桌面歌词开不起来: {e}");
                self.say(
                    Event::Notice {
                        level: NoticeLevel::Warn,
                        message,
                    },
                    cx,
                );
            }
        }
    }

    /// 把这一句字推给桌面歌词窗,顺手量一次它摆在哪儿。
    pub(super) fn sync_lyric(&mut self, cx: &mut Context<Self>) {
        let Some(win) = self.lyric_win else { return };
        let strip = self.strip_snapshot();
        let scale = self.config.prefs.lyric_scale;
        match win.update(cx, |view, window, cx| {
            view.sync(strip, scale, cx);
            // 拖动归系统那条路管,没有回调可挂,只能每一拍读一次。
            spot_of(window.bounds())
        }) {
            Ok(spot) => self.note_lyric_spot(spot, cx),
            Err(_) => {
                // 窗口已经不在(Alt+F4、或系统那一侧收掉了)。开关跟着落回文件,
                // 别让下次启动又在桌面上摆一块没人看的透片区。
                self.lyric_win = None;
                self.tweak_prefs(cx, |prefs| prefs.desktop_lyric = false);
                cx.notify();
            }
        }
    }

    /// 那块浮窗交回来的三个动作。它自己既不发命令也不写文件,出站只这一处。
    pub(super) fn strip_ask(&mut self, ask: LyricAsk, cx: &mut Context<Self>) {
        match ask {
            LyricAsk::Close => self.set_desktop_lyric(false, cx),
            LyricAsk::Smaller => self.bump_lyric_scale(false, cx),
            LyricAsk::Larger => self.bump_lyric_scale(true, cx),
        }
    }

    /// 拧一档字号并当场推过去。等下一拍要延后 120ms,按下去没反应的手感不值得留。
    fn bump_lyric_scale(&mut self, up: bool, cx: &mut Context<Self>) {
        let next = bump_scale(self.config.prefs.lyric_scale, up);
        self.apply_lyric_scale(next, cx);
    }

    /// 把歌词字号定到人给的数上。设置弹窗那根滑杆交的是绝对值而不是「再拧一档」,
    /// 所以钳范围与抹尾数这两件事得按同一套规矩再做一遍。
    pub(super) fn set_lyric_scale(&mut self, scale: f32, cx: &mut Context<Self>) {
        let next = if scale.is_finite() {
            (scale.clamp(SCALE_MIN, SCALE_MAX) * 10.).round() / 10.
        } else {
            appearance::DEFAULT_LYRIC_SCALE
        };
        self.apply_lyric_scale(next, cx);
    }

    /// 两条改字号的路共用的收尾:没变就不落盘也不重绘,免得按住不松时每一帧都在写文件。
    fn apply_lyric_scale(&mut self, next: f32, cx: &mut Context<Self>) {
        if (next - self.config.prefs.lyric_scale).abs() < 0.001 {
            return;
        }
        self.tweak_prefs(cx, move |prefs| prefs.lyric_scale = next);
        self.sync_lyric(cx);
    }

    /// 桌面歌词那一横条的内容。无在播曲目时退成一句水印,而不是空无一物。
    fn strip_snapshot(&self) -> Strip {
        let Some(playing) = self.state.playing.as_ref() else {
            let name = appearance::APP_NAME;
            return Strip {
                main: name.to_string(),
                sung: name.len(),
                ..Default::default()
            };
        };
        strip_text(
            &playing.lyrics,
            self.state.active_lyric_line(),
            self.state.active_word(),
            &playing.title,
            &playing.artists,
        )
    }

    /// 发搜索指令。空串不发了,引擎那边走一次空搜索只会回一个空结果。
    pub(super) fn search(&mut self, query: String, cx: &mut Context<Self>) {
        if query.trim().is_empty() {
            return;
        }
        self.state.searching = true;
        self.send(Command::Search { query }, cx);
    }
}

/// 窗口方框 → 歌词窗那一个点。只取左上角:那块窗的大小由两个常量定,
/// 存下来也会在下一句长短变化时被无视。
fn spot_of(bounds: Bounds<Pixels>) -> LyricSpot {
    LyricSpot {
        x: bounds.origin.x.as_f32().round(),
        y: bounds.origin.y.as_f32().round(),
    }
}
