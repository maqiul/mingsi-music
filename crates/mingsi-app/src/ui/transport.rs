//! 播放条上的控制区:中间的传输键、紧随信息的收藏键与时间、右边那排工具键,
//! 以及贴在播放条顶上的通栏进度。
//!
//! 拆成四颗函数是因为进度不住在控件那一行里:它得通栏、左右都不让位,否则就
//! 不是一条能当分隔线用的线。进度是这一屏的头等信息,挤在中间那一列里就读不出它有多长。
//! 拖动只先就地改显示,松手那一下才把 `Command::Seek` 交给引擎:一路上每帧都跳一次,
//! 解码器会被抽得顾此失彼,进度条还会被自己那一拍迟到的回声拽回去。
//! 没歌在播时除了队列键全都置灰 —— 队列就算空也得有个地方看得出它空。

use gpui::{
    AnyElement, Context, CursorStyle, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};
use gpui_widgets::{Slider, SliderColors, Tooltip, theme};

use crate::events::{Command, PlayMode, Quality};
use crate::state::ViewState;

use super::Shell;
use super::buttons::{Control, Tool};
use super::icons::Glyph;
use super::tone::muted_text;
use super::{MONO, rad};

impl Shell {
    /// 中间那三颗传输键。主键走中性实心而不是品牌色:这颗键永远在场,
    /// 刷成红色就等于每屏挂一块大红,主色该留给进度条与选中态。
    ///
    /// 自己不留弹性,左右两栏各占一半 —— 这样这一块正好落在整条的正中,
    /// 而不是「信息栏多宽」决定播放键偏多少。
    pub(super) fn controls(&self, has_song: bool, cx: &mut Context<Self>) -> AnyElement {
        let audio_on = has_song && self.state.audio_on;
        let toggle = if audio_on { Glyph::Pause } else { Glyph::Play };
        div()
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .child(self.control(
                "prev",
                Control::side(Glyph::Prev, has_song),
                cx,
                |this, _, cx| this.send(Command::Prev, cx),
            ))
            .child(
                // 先就地翻转图标,再让引擎落定:等一个来回的话按钮会显得迟钝。
                self.control(
                    "toggle",
                    Control::main(toggle, has_song),
                    cx,
                    |this, _, cx| {
                        this.state.audio_on = !this.state.audio_on;
                        this.send(Command::TogglePlay, cx);
                        cx.notify();
                    },
                ),
            )
            .child(self.control(
                "next",
                Control::side(Glyph::Next, has_song),
                cx,
                |this, _, cx| this.send(Command::Next, cx),
            ))
            .into_any_element()
    }

    /// 收藏键。它管的是「这一首」,所以紧贴信息区,不塞进右边那排全局工具里 ——
    /// 和音量、队列混在一排,就看不出它点下去改的是谁。
    pub(super) fn favorite_key(&self, has_song: bool, cx: &mut Context<Self>) -> AnyElement {
        let fav = self.state.playing.as_ref().is_some_and(|p| p.favorite);
        // 点亮与否靠「实心 / 空心」说,颜色只是补一句:这一排里「已收藏」三个字既挤又没必要。
        // 单靠颜色不够 —— 15px 上一圈红线和一圈灰线,扫一眼是分不出来的。
        let spec = if fav {
            Tool::plain(Glyph::Heart, "取消收藏", has_song)
                .tinted(theme::danger())
                .solid()
        } else {
            Tool::plain(Glyph::Heart, "收藏", has_song)
        };
        div()
            .flex_none()
            .child(self.tool("favorite", spec, cx, |this, cx| {
                this.send(Command::ToggleFavorite, cx);
            }))
            .into_any_element()
    }

    /// 通栏进度,它同时就是播放条与正文之间那条分隔线。底槽以 `split()` 上色:
    /// 未播的那一截看上去就是原来那根线,已播的那一截才是主色 —— 一根线兼说两件事。
    ///
    /// 它不再夹带两端的时间:线一旦摆下两块 46 宽的字,「正文到此为止」这个作用就没了。
    /// 时间跟着左栏的在播信息走,见 [`Shell::time_pair`]。
    pub(super) fn progress(
        &self,
        total: f64,
        has_song: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let position = self.state.position.max(0.0);
        // `on_commit` 要的是 `Fn(&f32, &mut Window, &mut App)`,拿不到 `Context<Self>`,
        // 所以先把实体句柄夹进闭包 —— 与搜索框那个回车回调同一套。
        let shell = cx.entity();
        div()
            .flex_none()
            .w_full()
            .child(
                Slider::new("progress", position as f32)
                    .range(0.0, if total > 0.0 { total as f32 } else { 1.0 })
                    .label("播放进度")
                    .disabled(!has_song || total <= 0.0)
                    .colors(
                        SliderColors::new()
                            .rail(theme::split())
                            .track(theme::primary()),
                    )
                    .on_change(cx.listener(|this, secs: &f32, _, cx| {
                        // 只改显示,不碰引擎:手按住不抖就能交上来上百帧,每一帧都够解码器跳一次。
                        this.state.drag_to(*secs as f64);
                        cx.notify();
                    }))
                    // 一次交互结束才提交:鼠标松开、键盘调一下、无障碍设一下各一次。
                    // 挂在滑杆自己身上而不是根节点:控件是在窗口级监听松开的,
                    // 指针跑出那条线也接得住;而根节点那只全局的 `on_mouse_up` 接不住键盘。
                    .on_commit(move |secs, _, cx| {
                        let secs = *secs as f64;
                        shell.update(cx, |this, cx| this.commit_seek(secs, cx));
                    }),
            )
            .into_any_element()
    }

    /// 交一次拖动:解除冻结,把终值发给引擎。
    ///
    /// 还得过 `end_drag` 这一道门:换歌会把按到一半的拖动作废(`Playing` 里清 `drag`),
    /// 那一刻再提交就是把旧曲的偏移按到新曲上。没在拖就是重复提交,不重发 Seek。
    pub(super) fn commit_seek(&mut self, secs: f64, cx: &mut Context<Self>) {
        if self.state.end_drag().is_none() {
            return;
        }
        let secs = if secs.is_finite() {
            secs.max(0.0)
        } else {
            self.state.position
        };
        self.send(Command::Seek { secs }, cx);
        cx.notify();
    }

    /// 已播 / 总长。走等宽:比例字体的「1:09」和「1:11」宽度不同,每秒跳一次会把
    /// 紧跟其后的控件推着左右抖。没歌时就是一句「0:00 / 0:00」,不藏 ——
    /// 一藏,起播那一下左栏会横跳一截。
    pub(super) fn time_pair(&self, total: f64) -> AnyElement {
        let position = self.state.position.max(0.0);
        div()
            .flex_none()
            .font_family(MONO)
            .text_xs()
            .text_color(muted_text())
            .whitespace_nowrap()
            .child(format!(
                "{} / {}",
                ViewState::clock(position),
                ViewState::clock(total)
            ))
            .into_any_element()
    }

    /// 右端工具排:音质、播放模式、队列、音量。都是「整条播放条」级别的操作,与当前这首歌无关,
    /// 所以它们不像传输键那样跟着在播状态置灰。
    ///
    /// 与左栏同样吃满剩余宽度、内容靠右,传输键才不会被左边的标题长短推着左右跑。
    /// 音量轨道不涂主色:它和进度条同屏,两块红只会互相抢 —— 主色留给「正在走的那条」。
    pub(super) fn utilities(&self, cx: &mut Context<Self>) -> AnyElement {
        let percent = (self.state.volume * 100.0).round() as i32;
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_row()
            .items_center()
            .justify_end()
            .gap_2p5()
            .child(self.quality_key(cx))
            .child(self.play_mode_key(cx))
            .child(self.lyric_key(cx))
            // 队列单独一颗键,且永远可点:它管的不是「这一首」,和切歌播放不是一回事;
            // 空队列也得有个地方能看出「是空的」。
            .child(self.control(
                "queue-open",
                Control::side(Glyph::Queue, true),
                cx,
                |this, _, cx| {
                    this.queue_open = !this.queue_open;
                    cx.notify();
                },
            ))
            .child(
                div().w(px(96.)).flex_none().child(
                    Slider::new("volume", self.state.volume * 100.0)
                        .range(0.0, 100.0)
                        .label("音量")
                        .colors(
                            SliderColors::new()
                                .rail(theme::fill())
                                .track(theme::text_tertiary()),
                        )
                        .on_change(cx.listener(|this, value: &f32, _, cx| {
                            this.state.volume = (*value / 100.0).clamp(0.0, 1.0);
                            this.send(
                                Command::Volume {
                                    value: this.state.volume,
                                },
                                cx,
                            );
                            cx.notify();
                        })),
                ),
            )
            .child(
                // 百分比留出点余量:音量为满值时手柄就压在轨道右端,贴太近会叠字。
                div()
                    .w(px(44.))
                    .flex_none()
                    .font_family(MONO)
                    .text_right()
                    .text_xs()
                    .text_color(muted_text())
                    .child(format!("{percent}%")),
            )
            .into_any_element()
    }

    /// 播放模式:一颗键,点一下换下一档。引擎里模式本来就是一个单值,摆成两颗互不相干的
    /// 开关,等于暗示可以「既随机又循环」,那是错的。
    ///
    /// 面上只放图形,四档分别是「有编号的列表」、一对回环箭头、夹着「1」的回环箭头、
    /// 交叉的两条线;完整说法与「点一下会怎样」交给悬停 —— 这一排本来就都是靠悬停说清自己的小方键。
    /// 档位名留在 [`crate::events::PlayMode::label`] 里,那里是事实的家;提示语只多说一句
    /// 这一档到底意味着什么。
    ///
    /// 只有非默认档才上主色:顺序是「什么都没开」,不该有东西在亮。
    fn play_mode_key(&self, cx: &mut Context<Self>) -> AnyElement {
        let (kind, label) = match self.state.mode {
            PlayMode::Sequential => (Glyph::ListOrdered, "顺序播放,播到队尾就停(点击切换)"),
            PlayMode::ListLoop => (Glyph::Repeat, "列表循环,到队尾回头接着放(点击切换)"),
            PlayMode::OneLoop => (Glyph::RepeatOne, "单曲循环,反复放这一首(点击切换)"),
            PlayMode::Shuffle => (Glyph::Shuffle, "随机播放,一轮内不重复(点击切换)"),
        };
        let spec = Tool::plain(kind, label, true);
        let spec = if self.state.mode == PlayMode::Sequential {
            spec
        } else {
            spec.tinted(theme::primary())
        };
        self.tool("play-mode", spec, cx, |this, cx| {
            this.send(Command::CyclePlayMode, cx);
        })
    }

    /// 桌面歌词:开关一颗键,状态写在窗口在不在上,不另存一份布尔。
    ///
    /// 它跟队列键一样永远可点 —— 浮窗开着而歌正好停了是正常状态,键置灰只会让人以为浮窗坏了。
    /// 开着时上主色并实心,与播放模式那一档「非默认才亮」共用一套说法。
    fn lyric_key(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = self.lyric_win.is_some();
        let spec = if on {
            Tool::plain(Glyph::Lyric, "关掉桌面歌词", true)
                .tinted(theme::primary())
                .solid()
        } else {
            Tool::plain(Glyph::Lyric, "桌面歌词", true)
        };
        self.tool("desktop-lyric", spec, cx, move |this, cx| {
            this.set_desktop_lyric(!on, cx);
        })
    }

    /// 音质:一枚带字的小胶囊,不用图标。「标准 / 无损」说的是码率,画成两个长得差
    /// 不多的符号谁也别想扫一眼就分开;字本身最短也最准。
    ///
    /// 它只说「想听哪一档」,不说「正在听哪一档」—— 后者由音源回话,写在左栏的角标上。
    /// 点下去不重起手上这首:换档从下一首生效,正在听的位置不该因为切个码率就丢。
    fn quality_key(&self, cx: &mut Context<Self>) -> AnyElement {
        let lossless = self.state.quality == Quality::Lossless;
        let label = self.state.quality.label();
        let btn = div()
            .id("quality")
            .flex_none()
            .h(px(30.))
            .px_2()
            .flex()
            .items_center()
            .justify_center()
            .rounded(rad(8.))
            .text_xs()
            .cursor(CursorStyle::PointingHand)
            .text_color(if lossless {
                theme::primary()
            } else {
                theme::text_secondary()
            })
            .hover(|style| style.bg(theme::fill_quaternary()))
            .on_click(cx.listener(|this, _, _, cx| {
                // 先就地翻一档,提示与颜色当场对上;引擎那一头落定后才报回来。
                this.state.quality = this.state.quality.next();
                this.send(Command::CycleQuality, cx);
                cx.notify();
            }))
            .child(label);
        Tooltip::new("优先音质,从下一首生效(点击切换)", btn).into_any_element()
    }
}
