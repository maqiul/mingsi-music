//! 歌曲表格:数据行、序号位与空态。
//!
//! 四个页面共用这一套行渲染,所以「当前在播」的卡片、时长列、来源角标只改一次,
//! 搜索、歌单、收藏就一起跟着变。空态按 [`crate::events::ListKind`] 分话术,
//! 没搜到和还没登录不是一回事,不该写成同一句。

use gpui::{
    AnyElement, Context, CursorStyle, Div, ElementId, FontWeight, Hsla, InteractiveElement,
    IntoElement, MouseButton, ParentElement, Stateful, Styled, div, prelude::*, px,
};
use gpui_widgets::{Empty, theme};
use mingsi_proto::types::Track;

use crate::events::{Command, ListKind, favorite_key};

use super::Shell;
use super::cover::cover_mark;
use super::icons::{Glyph, glyph, glyph_solid};
use super::tone::{
    album_line, artists_line, duration_label, index_label, muted_text, played_label, source_badge,
};
use super::{MONO, RAD_CARD, fs, rad, wall_ms};

impl Shell {
    pub(super) fn tracks(
        &self,
        kind: ListKind,
        tracks: &[Track],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if tracks.is_empty() {
            return self.empty_box(kind);
        }
        // 行与行之间留一道缝:每行都能单独点,挤成一坨就看不出「这一行是个整体」。
        let mut col = div().flex().flex_col().gap_1p5();
        for (ix, track) in tracks.iter().enumerate() {
            col = col.child(self.track_row(kind, ix, track, cx));
        }
        col.into_any_element()
    }

    pub(super) fn track_row(
        &self,
        kind: ListKind,
        ix: usize,
        track: &Track,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let here = self.is_current(track);
        let row = div()
            .id(("track", ix))
            .flex()
            .flex_row()
            .items_center()
            .gap_4()
            .px_3()
            .h(px(64.))
            .rounded(rad(RAD_CARD))
            .cursor(CursorStyle::PointingHand)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.send(
                    Command::PlayFrom {
                        list: kind,
                        index: ix,
                    },
                    cx,
                );
            }));
        // 在播行整行抬成一张主色浅底卡片,标题跟着染色 —— 不靠表头、不靠勾选框,
        // 扫一眼就知道放的是哪首。悬停态只在没在播时挂,设两次会被 gpui 抓住。
        let row = if here {
            row.bg(theme::primary_bg())
        } else {
            row.hover(|style| style.bg(theme::control_item_bg_hover()))
        };
        row.child(self.index_cell(ix, here))
            .child(self.cover(
                ix,
                48.,
                cover_mark(&track.title),
                track.cover_url.as_deref(),
                &track.id,
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        div()
                            .text_size(fs(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if here {
                                theme::primary()
                            } else {
                                theme::text_heading()
                            })
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(track.title.clone()),
                    )
                    .child(
                        div()
                            .text_size(fs(12.))
                            .text_color(theme::text_tertiary())
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(artists_line(track)),
                    ),
            )
            .child(
                div()
                    .w(px(180.))
                    .flex_none()
                    .text_sm()
                    .text_color(theme::text_tertiary())
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(self.meta_cell(kind, ix, track)),
            )
            .child(
                div()
                    .w(px(52.))
                    .flex_none()
                    .font_family(MONO)
                    .text_sm()
                    .text_color(theme::text_tertiary())
                    .child(duration_label(track)),
            )
            .child(self.source_cell(&track.source))
            .child(self.row_actions(kind, ix, track, cx))
            .into_any_element()
    }

    /// 第三列那行灰字。别的列都写专辑;最近播放那一列写「什么时候听过」——
    /// 这一页没人找专辑,而时间才是它与其他几列唯一的差别。
    /// 拿不到那一行(名单刚被重报过)就留一个破折号,不拿旧时间充数。
    fn meta_cell(&self, kind: ListKind, ix: usize, track: &Track) -> String {
        match kind {
            ListKind::History => self.state.history.get(ix).map_or_else(
                || "—".to_string(),
                |item| played_label(item.played_at, wall_ms()),
            ),
            _ => album_line(track),
        }
    }

    /// 行尾的几颗小键。整行都能点着起播,这些键却只管「排一脚」、「记一笔」、「收进哪张单」,
    /// 所以按下时必须先把事件掐掉,不然一起发的就是「从这首起播」。
    /// 也不套 Tooltip:一屏三十行就是六十个悬停层,而这两个图形本身就够认。
    fn row_actions(
        &self,
        kind: ListKind,
        ix: usize,
        track: &Track,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let fav = self.state.is_favorited(kind, track);
        // 闭合回调得自己活过这一帧,所以身份现在就算好拿进去,不带 `track` 的引用。
        let fav_key = favorite_key(track);
        div()
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .child(self.row_key(
                ("row-enqueue", ix),
                Glyph::Plus,
                muted_text(),
                false,
                cx,
                move |this, cx| {
                    this.send(
                        Command::Enqueue {
                            list: kind,
                            index: ix,
                        },
                        cx,
                    );
                },
            ))
            .child(self.row_key(
                ("row-favorite", ix),
                Glyph::Heart,
                if fav { theme::danger() } else { muted_text() },
                // 已收藏的那行把心填实:13px 上一圈红线与一圈灰线几乎同重。
                fav,
                cx,
                move |this, cx| {
                    // 就地先把这一格刷下去,不等引擎一个来回:心形点下去不亮就是卡。
                    let slot = this.state.favorited.entry(kind).or_default();
                    if fav {
                        slot.remove(&fav_key);
                    } else {
                        slot.insert(fav_key.clone());
                    }
                    this.send(
                        Command::ToggleFavoriteTrack {
                            list: kind,
                            index: ix,
                        },
                        cx,
                    );
                    cx.notify();
                },
            ))
            // 自建歌单展开的那一列给一颗「移出」,其余各列给一颗「加入歌单」。
            // 已经站在歌单里再把同一首收进另一张不是常事,所以一行只留三颗键,
            // 四颗灰图标会把这一排挤得读不出来。
            .child(if kind == ListKind::Owned {
                match self.state.owned_id {
                    Some(id) => self.row_key(
                        ("row-unlist", ix),
                        Glyph::ListX,
                        theme::danger(),
                        false,
                        cx,
                        move |this, cx| {
                            this.send(
                                Command::RemoveFromPlaylist {
                                    playlist: id,
                                    position: ix,
                                },
                                cx,
                            );
                        },
                    ),
                    None => div().into_any_element(),
                }
            } else {
                self.playlist_picker(kind, ix, cx)
            })
            .into_any_element()
    }

    /// 行内小方键的样子本体:尺寸、圆角、悬停底、掐冒泡。不带点击回调 ——
    /// 普通的键在 [`Self::row_key`] 里补,带选单的那颗要自己占着点击去翻弹层。
    /// 调用方还想给它加「开着」的底色,在返回值上接着链 `.bg()` 就行。
    pub(super) fn key_box(
        &self,
        key: impl Into<ElementId>,
        kind: Glyph,
        ink: Hsla,
        solid: bool,
    ) -> Stateful<Div> {
        div()
            .id(key)
            .w(px(26.))
            .h(px(26.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(rad(7.))
            .cursor(CursorStyle::PointingHand)
            .hover(|style| style.bg(theme::fill_quaternary()))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(if solid {
                glyph_solid(kind, 13., ink).into_any_element()
            } else {
                glyph(kind, 13., ink).into_any_element()
            })
    }

    /// 行内的小方键。比顶栏那颗矮一截,不然 64 高的行里会顶出一块灰底。
    /// `solid` 把那枚图形填实,只给「状态已经开着」的记号用。
    pub(super) fn row_key(
        &self,
        key: impl Into<ElementId>,
        kind: Glyph,
        ink: Hsla,
        solid: bool,
        cx: &mut Context<Self>,
        on: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        self.key_box(key, kind, ink, solid)
            .on_click(cx.listener(move |this, _, _, cx| on(this, cx)))
            .into_any_element()
    }

    /// 序号位。在播那行不写灰数字,换成主色实心圆里的白色序号 —— 列表长的时候,
    /// 一眼扫下去只有一个圆是亮的。数字走等宽,一列序号才对齐得上。
    pub(super) fn index_cell(&self, ix: usize, here: bool) -> AnyElement {
        let label = index_label(ix);
        if !here {
            return div()
                .w(px(28.))
                .flex_none()
                .font_family(MONO)
                .text_sm()
                .text_color(muted_text())
                .child(label)
                .into_any_element();
        }
        div()
            .w(px(28.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w(px(22.))
                    .h(px(22.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(11.))
                    .bg(theme::primary())
                    .child(
                        div()
                            .font_family(MONO)
                            .text_size(fs(10.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::white())
                            .child(label),
                    ),
            )
            .into_any_element()
    }

    /// 来源角标。一个音源不值得占一整列文字,缩成一字方块顶在行尾就够认了。
    pub(super) fn source_cell(&self, source: &str) -> AnyElement {
        div()
            .w(px(22.))
            .h(px(22.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(rad(5.))
            .bg(theme::fill_quaternary())
            .text_size(fs(11.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme::text_secondary())
            .child(source_badge(source))
            .into_any_element()
    }

    pub(super) fn empty_box(&self, kind: ListKind) -> AnyElement {
        let (title, desc) = match kind {
            ListKind::Results => ("还没有搜索结果", "在上方输入关键词,回车发起第一次搜索。"),
            ListKind::Favorites => (
                "收藏是空的",
                "在播放条上点「收藏」,或用「导入收藏」把平台那份搬过来。",
            ),
            ListKind::Playlist => ("这个歌单还没有曲目", "换一张卡片试试。"),
            ListKind::Owned => (
                "这张歌单还是空的",
                "在任意列表里点行尾的加号,就能把歌收进来。",
            ),
            ListKind::History => (
                "还没有听过的记录",
                "随便播一首,这一列就会自己长出来;想从零开始,点计数行右边那颗垃圾桶。",
            ),
        };
        Empty::new(title).description(desc).into_any_element()
    }
}
