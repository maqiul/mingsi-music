//! 自建歌单的那几件专属东西:卡片墙、「加入歌单」选单、建单与改名弹窗、删单确认。
//!
//! 写操作**只落在本机库**,不写回平台 —— 平台侧「往已有歌单里加歌」没有可用端点,
//! 与其摆一颗点了没反应的键,不如把这条线收在本地。界面上也不出现「本地」二字:
//! 对用户来说这就是「我的歌单」,存在哪儿是实现细节。

use gpui::{
    AnyElement, Context, CursorStyle, FontWeight, InteractiveElement, IntoElement, ParentElement,
    Styled, div, point, prelude::*, px,
};
use gpui_widgets::{Button, Modal, Popover, theme};

use crate::events::{Command, ListKind};
use crate::state::Tab;

use super::Shell;
use super::cover::cover_mark;
use super::icons::{Glyph, glyph, glyph_solid};
use super::tone::{muted_text, spaced};
use super::{MONO, RAD_CARD, fs, rad};

/// 弹窗正在建哪一张。`id` 为空表示新建;`row` 只在从行尾选单里点「新建歌单」时才有值,
/// 意思是「建完顺手把这一行收进去」。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Naming {
    pub(super) id: Option<i64>,
    pub(super) row: Option<(ListKind, usize)>,
}

/// 选单宽度。比账号那颗宽一点:歌单名常常五六个字,后面还要跟首数。
const PICKER_W: f32 = 224.;

/// 详情态页头要展示的那一张。自建与平台那两份互斥,所以至多一个来源能填进这里。
/// 跟着 `open_card` 一起放宽到 `pub(super)`:否则就是「更私有的类型出现在更公开的签名上」。
pub(super) struct OpenCard {
    title: String,
    count: usize,
    /// 来路那一小句:「存在本机」还是「来自平台 · 只读」。
    /// 从发现页点开时它装的是详情自己带的副标题(歌手 · 年份 / 流派),所以得是 String。
    meta: String,
    /// 占位封面的取色序号、远程图地址与缓存键。
    tint: usize,
    cover_url: Option<String>,
    cover_key: String,
    /// 「播放全部」要从哪一列里取行。
    list: ListKind,
    /// 自建那一份能改名能删,平台那一份不能。
    owned: bool,
}

impl Shell {
    // -- 卡片墙 -------------------------------------------------------------

    /// 「我的歌单」卡片墙,末尾跟一张「新建」。自建单没有封面可取,
    /// 就把歌单名第一个字垫在着色块上 —— 和曲目封面同一套画法,不会出现第二种占位样式。
    pub(super) fn owned_cards(&self, cx: &mut Context<Self>) -> AnyElement {
        let open = self.state.owned_id;
        let mut row = div().flex().flex_row().flex_wrap().gap_4();
        for (ix, pl) in self.state.owned_playlists.iter().enumerate() {
            let id = pl.id;
            let here = open == Some(id);
            let card = div()
                .id(("owned-playlist", ix))
                .w(px(176.))
                .flex()
                .flex_col()
                .gap_2()
                .p_2()
                .rounded(rad(RAD_CARD))
                .cursor(CursorStyle::PointingHand)
                .text_color(theme::text_heading())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.picker_row = None;
                    this.state.detail_from = Some(Tab::Playlists);
                    // 详情从头排。归零的是详情那把把手,卡片墙不受影响 —— 点开不会先跳一下顶部,
                    // 返回也就落在走之前那一屏上。
                    this.detail_scroll.set_offset(point(px(0.), px(0.)));
                    this.send(Command::OpenOwnedPlaylist { id }, cx);
                }));
            // 选中态与悬停态只能挂一个:同一个元素设两次 hover 会被 gpui 的 debug_assert 抓住。
            let card = if here {
                card.bg(theme::primary_bg())
            } else {
                card.hover(|style| style.bg(theme::fill_quaternary()))
            };
            row = row.child(
                card.child(self.cover(ix, 152., cover_mark(&pl.name), None, &id.to_string()))
                    .child(
                        div()
                            .text_sm()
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
                            .child(div().font_family(MONO).child(pl.count.to_string()))
                            .child("首"),
                    ),
            );
        }
        row.child(self.new_card(cx)).into_any_element()
    }

    /// 排在末尾的那张「新建」。它不是歌单,所以只有一块虚位和一个加号 ——
    /// 与卡片同宽同高,一眼看得出是这一排里的同一个槽位。
    fn new_card(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("new-playlist")
            .w(px(176.))
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .rounded(rad(RAD_CARD))
            .cursor(CursorStyle::PointingHand)
            .border_1()
            .border_color(theme::border_secondary())
            .hover(|style| style.bg(theme::fill_quaternary()))
            .on_click(cx.listener(|this, _, _, cx| {
                this.open_naming(
                    Naming {
                        id: None,
                        row: None,
                    },
                    cx,
                );
            }))
            .child(
                div()
                    .w(px(152.))
                    .h(px(152.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(rad(RAD_CARD))
                    .bg(theme::fill_quaternary())
                    .text_color(theme::text_secondary())
                    .child(glyph(Glyph::Plus, 26., theme::text_secondary())),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(theme::text_heading())
                    .child("新建歌单"),
            )
            .child(div().text_xs().text_color(muted_text()).child("先起个名字"))
            .into_any_element()
    }

    // -- 行尾「加入歌单」选单 -------------------------------------------------

    /// 行尾那颗加号键 + 挂在它上面的选单。
    ///
    /// 触发键自己接管点击:整行都能点着起播,而 `Popover` 给触发元素加的那层
    /// 只会切换展开态、不会掐掉冒泡。所以这里自己 `stop_propagation` 再翻状态,
    /// `on_open_change` 只留给「点了选单外面」那一路收口用。
    pub(super) fn playlist_picker(
        &self,
        list: ListKind,
        ix: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let open = self.picker_row == Some((list, ix));
        let shell = cx.entity().clone();
        // 开着的那颗不靠填实表功 —— ListPlus 全是线段,填了就成一团。换个色、垫层底就够。
        let trigger = self
            .key_box(
                ("row-playlist", ix),
                Glyph::ListPlus,
                if open { theme::primary() } else { muted_text() },
                false,
            )
            .when(open, |d| d.bg(theme::fill_tertiary()))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.picker_row = if open { None } else { Some((list, ix)) };
                cx.notify();
            }));
        div()
            .flex_none()
            .child(
                Popover::new(
                    ("playlist-menu", ix),
                    trigger,
                    self.playlist_menu(list, ix, cx),
                )
                .open(open)
                .width(px(PICKER_W))
                .on_open_change(move |open, _, cx| {
                    // 2 参回调拿不到 `Context<Shell>`,走实体句柄回写。
                    shell.update(cx, |this, _| {
                        this.picker_row = if *open { Some((list, ix)) } else { None };
                    });
                }),
            )
            .into_any_element()
    }

    /// 选单内容:先列已有的歌单,末尾给「新建歌单」。
    /// 已经在其中的那一条不置灰 —— 库里会报错并提示「已在歌单中」,
    /// 静默吞掉反而让人以为点坏了。
    fn playlist_menu(&self, list: ListKind, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let mut col = div().flex().flex_col().gap_1();
        if self.state.owned_playlists.is_empty() {
            col = col.child(
                div()
                    .px_1()
                    .pb_1()
                    .text_xs()
                    .text_color(muted_text())
                    .child("还没有歌单,先建一张。"),
            );
        }
        for (n, pl) in self.state.owned_playlists.iter().enumerate() {
            let id = pl.id;
            let label = format!("{} · {} 首", pl.name, pl.count);
            col = col.child(
                Button::new(label)
                    // Button 的 id 走 SharedString 而不是 ElementId,元组顶不上去。
                    .id(format!("pick-playlist-{n}"))
                    .small()
                    .block()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.picker_row = None;
                        this.send(
                            Command::AddToPlaylist {
                                playlist: id,
                                list,
                                index: ix,
                            },
                            cx,
                        );
                        cx.notify();
                    })),
            );
        }
        col.child(
            Button::new("新建歌单…")
                .id("pick-playlist-new")
                .small()
                .block()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.picker_row = None;
                    // 把「哪一行」一起带进弹窗:建完当场收进去,不用回来再点一次加号。
                    this.open_naming(
                        Naming {
                            id: None,
                            row: Some((list, ix)),
                        },
                        cx,
                    );
                })),
        )
        .into_any_element()
    }

    // -- 展开中的那一张 ------------------------------------------------------

    /// 详情态开着没开着。页头钉不钉、卡片墙让不让位,都问这一个开关 ——
    /// 两处各判一次迟早跑偏。
    ///
    /// 判据是「从哪一页点开的」而不是「现在在哪一页」:专辑与艺人的详情住在发现页,
    /// 拿当前页签当开关,从发现页点开就会把歌单页那摊卡片顶掉 —— 用户根本没离开过这一页。
    pub(super) fn detail_open(&self) -> bool {
        self.state.detail_from == Some(self.state.tab) && self.open_card().is_some()
    }

    /// 详情态的整页页头:左边封面(它左侧贴着退路键)、中间名字与来路、右边操作键。
    /// 平台那一份只读,所以它只有「播放全部」;自建的多了改名与删除两颗。
    pub(super) fn detail_head(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(card) = self.open_card() else {
            return div().into_any_element();
        };
        let mut actions = div().flex().flex_row().items_center().gap_2();
        let list = card.list;
        actions = actions.child(
            Button::new("播放全部")
                .id("detail-play-all")
                .small()
                .primary()
                // 三角是填实的:描边版在红色底上只会读成一圈空心三角,跟参考稿那种
                // 「一个实心三角 + 四个字」差一口气。颜色得自己抹,图标不继承按钮文字色。
                .icon_element(glyph_solid(Glyph::Play, 13., theme::white()))
                .disabled(card.count == 0)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.send(Command::PlayFrom { list, index: 0 }, cx);
                })),
        );
        if card.owned {
            let id = self.state.owned_id.unwrap_or_default();
            actions = actions
                .child(self.row_key(
                    "detail-rename",
                    Glyph::Pencil,
                    muted_text(),
                    false,
                    cx,
                    move |this, cx| {
                        this.open_naming(
                            Naming {
                                id: Some(id),
                                row: None,
                            },
                            cx,
                        );
                    },
                ))
                .child(self.row_key(
                    "detail-delete",
                    Glyph::ListX,
                    theme::danger(),
                    false,
                    cx,
                    move |this, cx| {
                        // 删除是这一页唯一不可逆的动作,先问一句再动手。
                        this.confirm_del = Some((id, this.state.owned_name.clone()));
                        cx.notify();
                    },
                ));
        }
        // 退路键和封面并成一组:它管的是「这一页从哪儿来」,和封面说的是同一件事,
        // 中间留 8px 就够 —— 再宽就散成两个各不相干的零件。键用行内小方键那一套尺寸
        // (26 见方包一枚 13 的箭头):默认按钮自带左右内边距,一颗只有图标的键会被
        // 撑成一片空白,箭头反倒显得比实际小一圈。
        let back = self.row_key(
            "playlist-back",
            Glyph::ChevronLeft,
            muted_text(),
            false,
            cx,
            |this, cx| {
                // 不在这里归零:卡片墙与详情各拿各的把手,墙根本没动过。
                this.send(Command::ClosePlaylist, cx);
            },
        );
        div()
            .flex()
            .flex_row()
            .items_end()
            .gap_5()
            .pt_3()
            .pb_6()
            .child(
                div()
                    .flex()
                    .flex_row()
                    // 箭头顶对齐,不跟着整行走底边:贴在封面下沿会被读成封面的一部分
                    // (像一个角标),贴在上沿才是「这一页从这儿进、也从这儿退」。
                    .items_start()
                    .gap_2()
                    .flex_none()
                    .child(back)
                    .child(self.cover_shape(
                        card.tint,
                        112.,
                        RAD_CARD,
                        cover_mark(&card.title),
                        card.cover_url.as_deref(),
                        &card.cover_key,
                    )),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .font_family(MONO)
                            .text_size(fs(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(muted_text())
                            .child(spaced(if card.owned {
                                "my playlist"
                            } else {
                                "platform playlist"
                            })),
                    )
                    .child(
                        div()
                            .text_size(fs(24.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme::text_heading())
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(card.title.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .text_sm()
                            .text_color(theme::text_tertiary())
                            // 数字走等宽、单位走正文:整串塞进等宽会把中文顶成另一套字形。
                            // 计数不收缩,长的那一串才让位:榜单副标题动辄上百字,不截就会一路铺到
                            // 右边操作键底下,把「播放全部」压成半截。
                            .child(
                                div()
                                    .font_family(MONO)
                                    .flex_none()
                                    .child(card.count.to_string()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .child(format!("首 · {}", card.meta)),
                            ),
                    ),
            )
            .child(actions)
            .into_any_element()
    }

    /// 把「展开中那一张」的两套来源并成一份展示要素。名单里找不到就退回无封面:
    /// 平台重拉过一次不该让页头突然空掉,标题与曲目还在手上。`pages.rs` 也拿它当
    /// 展开态的开关,所以这一份必须是两边都读得到的。
    pub(super) fn open_card(&self) -> Option<OpenCard> {
        if let Some(id) = self.state.owned_id {
            let tint = self
                .state
                .owned_playlists
                .iter()
                .position(|pl| pl.id == id)
                .unwrap_or(0);
            return Some(OpenCard {
                title: self.state.owned_name.clone(),
                count: self.state.owned_tracks.len(),
                meta: "存在本机".to_string(),
                tint,
                cover_url: None,
                cover_key: id.to_string(),
                list: ListKind::Owned,
                owned: true,
            });
        }
        // 判据只能是 id。详情端点不一定回标题(平台那份 shell 里名字字段是缺过的),
        // 拿名字当开关,后果就是卡片明明点着了、页面却纹丝不动。
        if self.state.open_playlist_id.is_empty() {
            return None;
        }
        let found = self
            .state
            .playlists
            .iter()
            .position(|pl| pl.id == self.state.open_playlist_id);
        // 标题缺了就退回卡片上那一个:用户点的就是那一张,页头写的就该是它。
        let title = if self.state.open_playlist_name.is_empty() {
            found
                .map(|ix| self.state.playlists[ix].name.clone())
                .unwrap_or_else(|| "未命名歌单".to_string())
        } else {
            self.state.open_playlist_name.clone()
        };
        Some(OpenCard {
            title,
            count: self.state.playlist_tracks.len(),
            // 详情自带的副标题优先:专辑页该写「歌手 · 年份」而不是重复一句「只读」。
            meta: self
                .state
                .open_playlist_subtitle
                .clone()
                .unwrap_or_else(|| "来自平台 · 只读".to_string()),
            tint: found.unwrap_or(0),
            // 封面同理:专辑与艺人根本不在歌单名单里,只反查这条路对它们不通。
            cover_url: self
                .state
                .open_playlist_cover
                .clone()
                .or_else(|| found.and_then(|ix| self.state.playlists[ix].cover_url.clone())),
            cover_key: self.state.open_playlist_id.clone(),
            list: ListKind::Playlist,
            owned: false,
        })
    }

    // -- 弹窗 ---------------------------------------------------------------

    /// 打开建单 / 改名弹窗,并把当前名字灌进输入框。
    pub(super) fn open_naming(&mut self, naming: Naming, cx: &mut Context<Self>) {
        let seed = match naming.id {
            Some(id) => self
                .state
                .owned_playlists
                .iter()
                .find(|pl| pl.id == id)
                .map(|pl| pl.name.clone())
                .unwrap_or_default(),
            None => String::new(),
        };
        self.picker_row = None;
        self.naming = Some(naming);
        self.name_input.update(cx, |input, cx| {
            input.set_text_silent(seed, cx);
        });
        cx.notify();
    }

    /// 把输入框里的名字交出去。空名不发 —— 引擎那边也会拦,但那一趟白跑。
    pub(super) fn submit_name(&mut self, cx: &mut Context<Self>) {
        let Some(naming) = self.naming.take() else {
            return;
        };
        let name = self.name_input.read(cx).text().trim().to_string();
        if name.is_empty() {
            return;
        }
        match naming.id {
            Some(id) => self.send(Command::RenamePlaylist { id, name }, cx),
            None => match naming.row {
                Some((list, index)) => {
                    self.send(Command::CreatePlaylistWith { name, list, index }, cx)
                }
                None => self.send(Command::CreatePlaylist { name }, cx),
            },
        }
        cx.notify();
    }

    /// 建单 / 改名弹窗。没开就返回空 div —— 和登录弹窗同一个套路。
    pub(super) fn name_modal(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(naming) = self.naming else {
            return div().into_any_element();
        };
        let title = if naming.id.is_some() {
            "重命名歌单"
        } else if naming.row.is_some() {
            "新建歌单并加入"
        } else {
            "新建歌单"
        };
        let on_ok = cx.entity();
        let on_close = cx.entity();
        let on_cancel = cx.entity();
        Modal::new(title)
            .width(px(420.))
            .on_close(move |_, cx| {
                on_close.update(cx, |this, cx| this.close_naming(cx));
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme::text_secondary())
                            .child("歌单名只在这台机器上,平台那边看不到。"),
                    )
                    .child(self.name_input.clone()),
            )
            .footer(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .child(Button::new("取消").id("cancel-naming").small().on_click(
                        move |_, _, cx| {
                            on_cancel.update(cx, |this, cx| this.close_naming(cx));
                        },
                    ))
                    .child(
                        Button::new("确定")
                            .id("submit-naming")
                            .small()
                            .primary()
                            .on_click(move |_, _, cx| {
                                on_ok.update(cx, |this, cx| this.submit_name(cx));
                            }),
                    ),
            )
            .into_any_element()
    }

    fn close_naming(&mut self, cx: &mut Context<Self>) {
        self.naming = None;
        cx.notify();
    }

    /// 删单确认。名字写在正文里,免得删错一张才发现 —— 曲目虽然还在库里,名单可找不回来。
    pub(super) fn delete_modal(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some((id, name)) = self.confirm_del.clone() else {
            return div().into_any_element();
        };
        let on_ok = cx.entity();
        let on_no = cx.entity();
        let on_close = cx.entity();
        Modal::new("删除歌单")
            .width(px(400.))
            .on_close(move |_, cx| {
                on_close.update(cx, |this, cx| this.cancel_del(cx));
            })
            .child(
                div()
                    .text_sm()
                    .text_color(theme::text_secondary())
                    .child(format!(
                        "要删掉「{name}」吗?里面的曲目仍然留在库里,收藏过的也还在收藏里。"
                    )),
            )
            .footer(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .child(Button::new("不删").id("cancel-delete").small().on_click(
                        move |_, _, cx| {
                            on_no.update(cx, |this, cx| this.cancel_del(cx));
                        },
                    ))
                    .child(
                        Button::new("删除")
                            .id("submit-delete")
                            .small()
                            .danger()
                            .on_click(move |_, _, cx| {
                                on_ok.update(cx, |this, cx| this.confirm_delete(id, cx));
                            }),
                    ),
            )
            .into_any_element()
    }

    fn cancel_del(&mut self, cx: &mut Context<Self>) {
        self.confirm_del = None;
        cx.notify();
    }

    fn confirm_delete(&mut self, id: i64, cx: &mut Context<Self>) {
        self.confirm_del = None;
        self.send(Command::DeletePlaylist { id }, cx);
        cx.notify();
    }
}
