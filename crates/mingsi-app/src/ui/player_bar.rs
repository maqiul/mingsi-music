//! 底部播放条,与它左边那块「正在播放」信息区。
//!
//! 信息区整块可点,点下去是进全屏播放器页;队列不挂在这上面 —— 它已经有自己的一颗键,
//! 两件事挤同一个热区,用户永远猜不到点下去会开出哪个。有东西可看才给热区,
//! 否则鼠标悬上去也不会变手型。
//!
//! 条本身通栏贴底,顶上那一条线就是进度条 —— 不再另外画一根死分隔线。四周空一圈、
//! 再拐四个圆角,它就变成一张浮在页面底部的卡片,正文看着像还没走完就被截断了。
//! 全屏播放器页用的是同一副长相 —— 分两副写就会碰上那个老毛病:一进播放器模式
//! 整条往上跳几像素、左右各缩进去一截。

use gpui::{
    AnyElement, Context, CursorStyle, FontWeight, InteractiveElement, IntoElement, ParentElement,
    Styled, div, prelude::*, px,
};
use gpui_widgets::theme;

use crate::events::Playing;

use super::cover::cover_mark;
use super::tone::{muted_text, preview_mark};
use super::{PLAYER_BAR, Shell, fs, rad};

impl Shell {
    pub(super) fn player_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let total = self
            .state
            .playing
            .as_ref()
            .and_then(|p| p.duration_seconds)
            .unwrap_or(0.0)
            .max(0.0);
        let has_song = self.state.playing.is_some();
        // 两行,但顺序换了:进度在顶上,控件在下。进度这条线现在兼作播放条与正文之间的
        // 分隔线 —— 未播的那一截就是原来那条线的颜色,已播的那一截走主色。一条线同时
        // 说「正文到此为止」和「这首歌走到哪儿」,底下那行 36 的进度尾巴就此省掉:
        // 它把播放条切成两截,正文看着像被页脚又截了一次。
        //
        // 播放器模式那一档必须留着透明:根上铺的是渐变,一刷上容器色就被截断在页脚上,
        // 看着又成了一张卡片。日常那一档根上本来就是纯色,照抄一份看不出痕迹,却能把
        // 正文漏到页脚这一带来那一截盖住 —— 否则曲目与传输键叠在一片,谁都读不动。
        div()
            .flex_none()
            .w_full()
            .h(px(PLAYER_BAR))
            .flex()
            .flex_col()
            .when(!self.player_page, |this| this.bg(theme::bg_layout()))
            .child(self.progress(total, has_song, cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .px_5()
                    .child(
                        // 左栏与右栏各占一半、中间按内容宽:传输键因此正落在整条的正中,
                        // 而收藏键紧跟信息走,不会被撑开的栏宽丢在一片空白右边。
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .child(self.now_playing(cx))
                            .child(self.favorite_key(has_song, cx))
                            .child(self.time_pair(total)),
                    )
                    .child(self.controls(has_song, cx))
                    .child(self.utilities(cx)),
            )
            .into_any_element()
    }

    /// 底部播放条左侧的在播区。有东西可看时整块都可点(再点一次收起),
    /// 空状态不响应 —— 开一个只会说「没有在播」的整屏页不算反馈。
    /// 队列不在这里:它已经有自己的一颗键了,把两件事叠在同一个热区上,
    /// 用户永远猜不到点下去会开出哪个。
    ///
    /// 进去时要把歌单抽屉一块收了。那一栏宽 420,是盖在正文之上的,留着它等于在
    /// 这一屏右边砌了堵墙:歌词栏被压掉半截,大封面也显得偏。反过来收起播放页时
    /// 不补开抽屉 —— 那一次用户要看的是列表,不是替他把上一栏翻出来。
    ///
    /// 宽度按内容走而不是钉死一格:钉死 300 时,短标题右边会留一大块空白,
    /// 紧跟其后的收藏键看上去就像浮在半空。信息栏封顶到 320,长名字与长艺人表
    /// 都在栏内截断,不许顶穿到收藏键那一片。
    pub(super) fn now_playing(&self, cx: &mut Context<Self>) -> AnyElement {
        let openable = self.state.playing.is_some() || !self.state.queue.items.is_empty();
        div()
            .id("now-playing-open")
            // 按内容走,但左半栏不够宽时允许缩。钉成 `flex_none` 的话,窗口一窄
            // 整块就顶出去叠在收藏键与时间上。
            .flex_initial()
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .min_w_0()
            .px_2()
            .py_1()
            .rounded(rad(8.))
            .when(openable, |d| {
                d.cursor(CursorStyle::PointingHand)
                    .hover(|style| style.bg(theme::fill_quaternary()))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.player_page = !this.player_page;
                        this.queue_open &= !this.player_page;
                        cx.notify();
                    }))
            })
            .child(self.now_playing_body())
            .into_any_element()
    }

    pub(super) fn now_playing_body(&self) -> AnyElement {
        let Some(p): Option<&Playing> = self.state.playing.as_ref() else {
            return div()
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .child(self.cover(0, 52., cover_mark(""), None, "player-empty"))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .min_w_0()
                        .child(
                            div()
                                .text_size(fs(14.))
                                .text_color(theme::text_tertiary())
                                .child("没有在播的曲目"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted_text())
                                .child("点列表里任意一行起播"),
                        ),
                )
                .into_any_element();
        };
        let preview = preview_mark(p.access);
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .min_w_0()
            .child(
                div()
                    .relative()
                    .flex_none()
                    .child(self.cover(
                        0,
                        52.,
                        cover_mark(&p.title),
                        p.cover_url.as_deref(),
                        &p.track_id,
                    ))
                    // 试听才挂的一枚红「试」,压在封面右上角。它不占艺人那一行的宽度:
                    // 那个角本来空着。封面是什么图我们管不了,所以底给实心红、字给白 ——
                    // 半透的浅红压在封面上等于没涂。
                    .when_some(preview, |d, mark| {
                        d.child(
                            div()
                                .absolute()
                                .top_0()
                                .right_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .h(px(16.))
                                .px_1()
                                .rounded(px(4.))
                                .bg(theme::danger())
                                .text_color(theme::Color::from_hex(0xFFFFFF).hsla())
                                .text_size(fs(10.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(mark),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    // 栏子自己也得能缩。外层那块是缩了的,栏子若不写这一句就照内容的
                    // 最大宽摆,块一缩它不缩,长艺人表就此顶穿到收藏键那一片上。
                    // 栏子有了确定宽度,里头那行艺人才拿得到可省的额度。
                    .flex_initial()
                    .min_w_0()
                    .max_w(px(320.))
                    .child(
                        div()
                            .text_size(fs(14.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::text_heading())
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(p.title.clone()),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .text_xs()
                            .text_color(theme::text_tertiary())
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(p.artists.clone()),
                    ),
            )
            .into_any_element()
    }
}
