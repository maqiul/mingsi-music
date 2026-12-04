//! 不走表格的那摊浏览内容:歌单卡片墙。
//!
//! 卡片封面仍旧回到 [`crate::ui::cover`] 那套首字占位,远程图没到也不会留一块空洞。
//! 卡片本身是个整块点击区 —— 它只负责「摊开成一列歌」,行里的操作仍归表格那套行渲染。

use gpui::{
    AnyElement, Context, CursorStyle, InteractiveElement, IntoElement, ParentElement, Styled, div,
    point, prelude::*, px,
};
use gpui_widgets::{Empty, theme};
use mingsi_proto::types::Playlist;

use crate::events::Command;
use crate::state::Tab;

use super::Shell;
use super::cover::cover_mark;
use super::tone::muted_text;
use super::{MONO, RAD_CARD, rad};

impl Shell {
    pub(super) fn playlist_cards(
        &self,
        playlists: &[Playlist],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if playlists.is_empty() {
            return Empty::new("还没有读到歌单")
                .description("登录后用顶部的「刷新歌单」拉一次。")
                .into_any_element();
        }
        let mut row = div().flex().flex_row().flex_wrap().gap_4();
        for (ix, pl) in playlists.iter().enumerate() {
            let id = pl.id.clone();
            let kind = pl.kind;
            let here = self.state.open_playlist_id == pl.id;
            let count = pl
                .track_count
                .map(|n| n.to_string())
                .unwrap_or_else(|| "?".into());
            let card = div()
                .id(("playlist", ix))
                .w(px(176.))
                .flex()
                .flex_col()
                .gap_2()
                .p_2()
                .rounded(rad(RAD_CARD))
                .cursor(CursorStyle::PointingHand)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.picker_row = None;
                    this.state.detail_from = Some(Tab::Playlists);
                    // 详情从头排。归零的是详情那把把手,卡片墙不受影响 —— 点开不会先跳一下顶部,
                    // 返回也就落在走之前那一屏上。
                    this.detail_scroll.set_offset(point(px(0.), px(0.)));
                    this.send(
                        Command::OpenPlaylist {
                            id: id.clone(),
                            kind,
                        },
                        cx,
                    );
                }));
            // 展开中的那张垫一层浅底。选中与悬停只能挂一个:设两次 hover 会被 gpui 抓住。
            let card = if here {
                card.bg(theme::primary_bg())
            } else {
                card.hover(|style| style.bg(theme::fill_quaternary()))
            };
            row = row.child(
                card.child(self.cover(
                    ix,
                    152.,
                    cover_mark(&pl.name),
                    pl.cover_url.as_deref(),
                    &pl.id,
                ))
                .child(
                    div()
                        .text_sm()
                        .text_color(theme::text_heading())
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(pl.name.clone()),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .text_xs()
                        .text_color(muted_text())
                        // 数字走等宽、单位走正文:整串塞进等宽会把中文顶成另一套字形。
                        .child(div().font_family(MONO).child(count))
                        .child("首"),
                ),
            );
        }
        row.into_any_element()
    }
}
