//! 发现页:纵向一串栏目,每栏一排横向卡片。
//!
//! 栏目里装的是什么不由界面猜:音源在映射层就把平台那十几栏运营位归成了固定的几类
//! (推荐、排行榜、热点雷达、影视音乐、热门歌手),这里只按档位换一处形状 ——
//! 艺人是圆头像,其余是方封面。点开之后走哪条读取也不问界面,命令只带两个下标。

use gpui::{
    AnyElement, Context, CursorStyle, ElementId, InteractiveElement, IntoElement, ParentElement,
    Styled, div, point, prelude::*, px,
};
use gpui_widgets::{Empty, theme};
use mingsi_proto::types::{DiscoverCard, DiscoverKind, DiscoverSection};

use crate::events::{Command, ListKind};
use crate::state::Tab;

use super::RAD_CARD;
use super::Shell;
use super::cover::cover_mark;
use super::rad;
use super::tone::muted_text;

/// 卡片整宽与封面边长。与歌单页那一摊同尺寸,两页来回切不会觉得换了一套尺子。
const CARD_W: f32 = 176.;
const CARD_COVER: f32 = 152.;

impl Shell {
    pub(super) fn discover_page(&self, cx: &mut Context<Self>) -> AnyElement {
        // 点开一张卡就整页让位给它的曲目:与歌单页同一个规矩,两页讲的是同一件事。
        if self.detail_open() {
            return div()
                .flex()
                .flex_col()
                .child(self.tracks(ListKind::Playlist, &self.state.playlist_tracks, cx))
                .into_any_element();
        }
        if self.state.discover.is_empty() {
            return Empty::new("正在读平台首页")
                .description(
                    "进这一页会自动拉一次;没连上音源时先等它握手,或按右上角的「刷新发现」。",
                )
                .into_any_element();
        }
        let mut col = div().flex().flex_col().gap_6().child(self.head(
            Tab::Discover,
            "发现",
            "推荐 · 排行榜 · 热点雷达 · 影视音乐 · 热门歌手,点一张卡就把它摊开成一列歌".to_string(),
        ));
        for (sx, section) in self.state.discover.iter().enumerate() {
            col = col.child(self.discover_section(sx, section, cx));
        }
        col.into_any_element()
    }

    /// 一栏:一行「栏名 + 条数」,下面一排卡片。标签复用歌单页那一对,不另发明一种字号。
    fn discover_section(
        &self,
        sx: usize,
        section: &DiscoverSection,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut row = div().flex().flex_row().flex_wrap().gap_4();
        for (ix, card) in section.cards.iter().enumerate() {
            row = row.child(self.discover_card(sx, ix, card, section.kind, cx));
        }
        div()
            .flex()
            .flex_col()
            .child(self.list_label(section.title.clone(), format!("{} 张", section.cards.len())))
            .child(row)
            .into_any_element()
    }

    /// 一张卡。形状只有一处在变:艺人给圆头像,其余给方封面 —— 圆的一眼读得出「这是人」。
    fn discover_card(
        &self,
        sx: usize,
        ix: usize,
        card: &DiscoverCard,
        kind: DiscoverKind,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // 曲目卡的图挂在 `Track` 上,其余档位挂在卡片自己身上。
        let cover = card
            .cover_url
            .as_deref()
            .or_else(|| card.track.as_ref().and_then(|t| t.cover_url.as_deref()));
        let opened = self.state.detail_from == Some(Tab::Discover)
            && !card.target.id.is_empty()
            && self.state.open_playlist_id == card.target.id;
        // 带曲目的卡点开就是起播,不占详情页;其余档位才是「展开一张」。
        // 先算成一个 bool 再进监听器:那里只能捕获 'static 的值,借来的卡片进不去。
        let starts_now = card.track.is_some();
        let boxy = div()
            // 键得带上栏号:栏内下标会重,两栏各自的第 3 张共用一个键就会串悬停态。
            .id(ElementId::from(format!("discover-{sx}-{ix}")))
            .w(px(CARD_W))
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .rounded(rad(RAD_CARD))
            .cursor(CursorStyle::PointingHand)
            .text_color(theme::text_heading())
            .on_click(cx.listener(move |this, _, _, cx| {
                this.picker_row = None;
                if !starts_now {
                    this.state.detail_from = Some(Tab::Discover);
                    // 详情从头排。归零的是详情那把把手,卡片墙不受影响 —— 点开不会先跳一下顶部,
                    // 返回也就落在走之前那一屏上。
                    this.detail_scroll.set_offset(point(px(0.), px(0.)));
                }
                this.send(
                    Command::OpenDiscover {
                        section: sx,
                        index: ix,
                    },
                    cx,
                );
            }));
        // 选中与悬停只能挂一个:同一个元素设两次 hover 会被 gpui 的 debug_assert 抓住。
        let boxy = if opened {
            boxy.bg(theme::primary_bg())
        } else {
            boxy.hover(|style| style.bg(theme::fill_quaternary()))
        };
        // 圆角半径就是半径:给到边长的一半,方块就被夹成一个正圆。
        let radius = if kind == DiscoverKind::Artists {
            CARD_COVER / 2.
        } else {
            RAD_CARD
        };
        let sub = card
            .subtitle
            .clone()
            .or_else(|| card.track_count.map(|n| format!("{n} 首")))
            .unwrap_or_default();
        let boxy = boxy
            .child(self.cover_shape(
                ix,
                CARD_COVER,
                radius,
                cover_mark(&card.title),
                cover,
                &card.target.id,
            ))
            .child(
                div()
                    .text_sm()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(card.title.clone()),
            );
        if sub.is_empty() {
            return boxy.into_any_element();
        }
        // 第二行不走等宽:这里是「歌手 · 年份」与「12 首」混着来,而卡片是横排的,
        // 没有竖向对齐要对。等宽只留给需要成列比对的纯数字。
        boxy.child(
            div()
                .text_xs()
                .text_color(muted_text())
                .whitespace_nowrap()
                .text_ellipsis()
                .child(sub),
        )
        .into_any_element()
    }
}
