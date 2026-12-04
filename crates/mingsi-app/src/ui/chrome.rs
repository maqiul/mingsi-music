//! 贴在窗口边框上的东西:标题栏、侧栏、导航。
//!
//! 标题栏兼作拖拽区,所以那一排工具键都得给热区让位置;侧栏是唯一的换页入口,
//! 计数角标直接从 [`crate::state::ViewState`] 现算,不另存一份,免得两边对不上。

use gpui::{
    AnyElement, Context, CursorStyle, Div, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Styled, WindowControlArea, div, prelude::*, px,
};
use gpui_widgets::{TitleBar, WindowIconKind, theme};

use crate::appearance;
use crate::events::Command;
use crate::state::Tab;

use super::buttons::{Tool, win_glyph};
use super::icons::{Glyph, glyph, tab_glyph};
use super::signals::refresh_of;
use super::tone::muted_text;
use super::{MONO, RAD_CTRL, SIDER, Shell, TITLE_BAR, TITLE_TOOLS, fs, rad};

impl Shell {
    /// 自绘标题栏。它同时就是顶栏:账号与工具键靠右、窗口三键在最末,
    /// 原来那行 60px 的独立顶栏就此省掉 —— 参考图也是一行解决,窗口高度全给内容。
    ///
    /// 搜索框不在这儿:它跟搜索这件事一起待在搜索页的正文里。顶栏是四页共用的,把
    /// 只属于一页的主操作摆进去,其余三页就得白养一块地方。
    ///
    /// 它只占侧栏右边那一格,不横跨整宽:标题栏自带一条下边框,横过去就把左侧那块
    /// 连续的面板切成「品牌」和「导航」两段。
    ///
    /// 拖拽、双击最大化、贴靠布局、系统右键菜单仍由操作系统处理(拖拽区挂的是
    /// `WindowControlArea::Drag`,按钮挂 Min/Max/Close),这里只负责画。
    ///
    /// 标题文字留空:品牌画在左边的侧栏顶上,这里再写一遍只会把右边那一排挤窄。
    pub(super) fn title_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let offline = !self.state.connected;
        // 刷新键的标签只剩一个用途:告诉悬停的人这颗键当前刷的是什么。
        // 先落成一个局部变量:`cx` 只能被用一次,塞进迭代器的 map 里就过不了 FnMut。
        let mut refresh: Option<AnyElement> = None;
        if let Some((label, cmd)) = refresh_of(&self.state) {
            refresh = Some(self.tool(
                "refresh",
                Tool::plain(Glyph::Refresh, label, !offline),
                cx,
                move |this, cx| this.send(cmd.clone(), cx),
            ));
        }
        // 退路键不住在这里:它跟着页头走,见 [`Shell::detail_head`]。
        // 万一以后还要往这一行里塞可点击的东西,记得走 `.extra()` 而不是
        // `.icon_element()` —— 后者也落在 Drag 区内但库里没给它挖 no-drag 洞,
        // 点击会被 Windows 的 HTCAPTION 吞掉,变成「按了只拖动窗口」。
        // 关闭键不直接拆窗口:先照存下的答案办,该问时才问一句,见 [`Shell::ask_close`]。
        // 句柄得先取出来交给闭包握着:回调真正发生时,手里只有 `App`,没有 `Context`。
        // 窗口一并交出去:「收进托盘」那一条要真的拆掉它,而拆窗口只能从窗口本身发起。
        let asker = cx.entity();
        TitleBar::new("")
            .id("shell-title-bar")
            .height(px(TITLE_BAR))
            .on_close(move |window, cx| {
                asker.update(cx, |this, cx| this.ask_close(window, cx));
            })
            .window_icons(|kind, group| match kind {
                WindowIconKind::Minimize => win_glyph(Glyph::WinMin, group, false),
                WindowIconKind::Maximize => win_glyph(Glyph::WinMax, group, false),
                WindowIconKind::Restore => win_glyph(Glyph::WinRestore, group, false),
                // 关闭键悬停底色是红的,灰字形压在上面看不清,所以只有它需要叠一层白字。
                WindowIconKind::Close => win_glyph(Glyph::WinClose, group, true),
            })
            // `extra_trailing` 在拖拽区之外、窗口键之前,正是参考图放账号那一排的位置。
            .extra_trailing(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .pr_2()
                    .flex_none()
                    .w(px(TITLE_TOOLS))
                    .child(self.account_chip(cx))
                    .children(refresh)
                    .child(self.tool(
                        "import",
                        Tool::plain(Glyph::Import, "导入收藏", !offline),
                        cx,
                        |this, cx| this.send(Command::ImportFavorites, cx),
                    ))
                    .child(self.tool(
                        "theme",
                        Tool::plain(
                            if self.dark { Glyph::Sun } else { Glyph::Moon },
                            appearance::toggle_label(self.dark),
                            true,
                        ),
                        cx,
                        |this, cx| this.toggle_theme(cx),
                    ))
                    // 齿轮键开的是设置弹窗,主题、播放、关闭三栏全在那一个方框里。
                    // 明暗切换仍留着单独一颗:它是用得最多的一项,不该藏进二级面板。
                    .child(self.tool(
                        "settings",
                        {
                            let tool = Tool::plain(Glyph::Settings, "设置", true);
                            if self.settings_open {
                                tool.tinted(theme::primary())
                            } else {
                                tool
                            }
                        },
                        cx,
                        |this, cx| this.toggle_settings(cx),
                    )),
            )
            .into_any_element()
    }

    pub(super) fn sider(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .w(px(SIDER))
            .flex_none()
            .flex()
            .flex_col()
            .bg(theme::bg_container())
            .border_r_1()
            .border_color(theme::split())
            .child(self.brand())
            .child(self.nav(cx))
            // 撑开中间,把状态压到底部:两段位置固定,用户才不用每帧重新找。
            .child(div().flex_1().min_h_0())
            .child(self.sider_foot())
            .into_any_element()
    }

    /// 侧栏顶端的品牌位。它和下面的导航、状态是同一块面板:背景连续、右边界线连续,
    /// 中间不插任何分隔 —— 参考图的左上角也是这么一整块,而不是浮在标题栏里的孤岛。
    /// 高度走 [`TITLE_BAR`],右边那条标题栏下边框才刚好在侧栏边界处停下,不会拐进左侧。
    ///
    /// 只写应用名一行。曾经这里下面还跟着音源名(「华为音乐」),但参考图里这一格只有品牌:
    /// 徽标加名字是一个整体,多一行小字就把整体拆成了两行,居中之后左右重量不均,反而怪。
    /// 音源状态也没丢 —— 侧栏底部那行「已连接 · huawei」一直在说这件事。
    pub(super) fn brand(&self) -> AnyElement {
        div()
            .h(px(TITLE_BAR))
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap_2p5()
            // 侧栏 232 宽,品牌内容只占一百出头:靠左会留下一大片空白,看着像没排完。
            // 居中之后这一块在侧栏里是对称的,和下面居左的导航反而是两回事 —— 导航是
            // 一叠要扫读的条目,品牌是一个整体徽标。
            // 这块顶到了窗口最上沿,已经不在标题栏的拖拽区里。标成 Drag,抓 logo 照样能
            // 拖窗口、双击最大化 —— 左上角是 Windows 里最好按的位置,不能白白浪费。
            .window_control_area(WindowControlArea::Drag)
            .child(
                div()
                    .w(px(28.))
                    .h(px(28.))
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .rounded(rad(8.))
                    .bg(theme::primary())
                    // 声波三竖条:不等高的圆头白条,读出来是「正在出声」而不是「一个播放键」。
                    // 尺寸与 `build.rs` 里画 exe 图标的那组比例一一对应(条宽 0.105、
                    // 间隙 0.075、三根高 0.32 / 0.54 / 0.39),两边共用一个造型才不会跑偏。
                    .child(wave_bar(9.).mr(px(2.)))
                    .child(wave_bar(15.).mr(px(2.)))
                    .child(wave_bar(11.)),
            )
            .child(
                div()
                    .text_base()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::text_heading())
                    .whitespace_nowrap()
                    .child(appearance::APP_NAME),
            )
            .into_any_element()
    }

    pub(super) fn nav(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut col = div()
            .flex()
            .flex_col()
            .gap_1()
            .px_3()
            // 品牌位占了最顶一行,导航就是它的下一段,自己补上顶部留白。
            .pt_1()
            .child(self.caption("音乐库"));
        for tab in Tab::ALL {
            col = col.child(self.nav_item(tab, cx));
        }
        col.into_any_element()
    }

    /// 分组小标。11px + 四级灰,占个位就行,不抢内容。
    pub(super) fn caption(&self, text: &'static str) -> AnyElement {
        div()
            .px_2()
            .pt_3()
            .pb_1()
            .text_size(fs(11.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(muted_text())
            .child(text)
            .into_any_element()
    }

    pub(super) fn nav_item(&self, tab: Tab, cx: &mut Context<Self>) -> AnyElement {
        let active = self.state.tab == tab;
        let item = div()
            .id(tab.index())
            .relative()
            .flex()
            .flex_row()
            .items_center()
            .gap_2p5()
            .px_3()
            .h(px(40.))
            .rounded(rad(RAD_CTRL))
            .cursor(CursorStyle::PointingHand)
            .text_size(fs(13.5))
            .on_click(cx.listener(move |this, _, _, cx| this.set_tab(tab, cx)));
        // 选中态不整条刷主色:主色只留给左边那根竖条和图标底块,条目底色走中性浅底。
        // 实心红把导航从「我在哪页」变成「这里有个活动」,视线全被一颗键吸走。
        // 悬停态只在没选中的时候挂,同一个元素设两次 hover 会被 gpui 的 debug_assert 抓住。
        let (item, icon_ink) = if active {
            (
                item.bg(theme::control_item_bg_hover())
                    .text_color(theme::text_heading())
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .top(px(11.))
                            .w(px(3.))
                            .h(px(18.))
                            .rounded(px(2.))
                            .bg(theme::primary()),
                    ),
                theme::primary(),
            )
        } else {
            (
                item.text_color(theme::text_secondary())
                    .hover(|style| style.bg(theme::control_item_bg_hover())),
                theme::text_secondary(),
            )
        };
        // 图标装进一颗圆角方块:一排光秃秃的图形间距怎么走全靠眼睛估,有了方块,
        // 文字基线就跟着方块的边对齐了。
        item.child(
            div()
                .w(px(28.))
                .h(px(28.))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .rounded(rad(8.))
                .bg(if active {
                    theme::primary_bg()
                } else {
                    theme::fill_quaternary()
                })
                .child(glyph(tab_glyph(tab), 16., icon_ink)),
        )
        .child(tab.label())
        .child(self.nav_count(tab))
        .into_any_element()
    }

    /// 导航项右侧的计数。没有数据就什么都不画,不摆一个刺眼的 0。
    /// 数字走等宽,一列计数才能右边缘对齐。
    pub(super) fn nav_count(&self, tab: Tab) -> AnyElement {
        let n = match tab {
            // 这一页有两摊:自己建的与平台下发的。只报一边,新建了三张却还显示平台那个数。
            Tab::Playlists => self.state.playlists.len() + self.state.owned_playlists.len(),
            Tab::Favorites => self.state.favorites.len(),
            Tab::History => self.state.history.len(),
            Tab::Search => self.state.results.len(),
            // 发现页的数数的是卡片而不是栏目:六栏一共八张,报「6」会让人以为是六个东西。
            Tab::Discover => self.state.discover.iter().map(|s| s.cards.len()).sum(),
        };
        if n == 0 {
            return div().into_any_element();
        }
        div()
            .ml_auto()
            .font_family(MONO)
            .text_xs()
            .text_color(muted_text())
            .child(n.to_string())
            .into_any_element()
    }

    /// 侧栏底部只剩音源状态。账号与主题都搬去了顶栏:这一行现在是纯信息,
    /// 再往里塞操作键,它就同时是状态栏和工具栏了,哪个都做不像。
    pub(super) fn sider_foot(&self) -> AnyElement {
        let dots = if self.state.connected {
            theme::success()
        } else {
            theme::danger()
        };
        let status = if self.state.connected {
            format!("已连接 · {}", self.state.source)
        } else {
            "未连接音源".to_string()
        };
        div()
            .flex_none()
            .px_4()
            .py_3()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .text_xs()
            .text_color(muted_text())
            .border_t_1()
            .border_color(theme::split())
            .child(
                div()
                    .w(px(6.))
                    .h(px(6.))
                    .flex_none()
                    .rounded(px(3.))
                    .bg(dots),
            )
            .child(status)
            .into_any_element()
    }
}

/// 品牌位里的一根声波条:定宽、圆头、纯白,三根只差高度。写成小函数是因为三根是一组,
/// 摊成三段链式代码就看不出这层关系了。返回 `Div` 而不是 `impl IntoElement` ——
/// 调用点还要在它后面接一条间距。
fn wave_bar(height: f32) -> Div {
    div()
        .w(px(3.))
        .h(px(height))
        .flex_none()
        .rounded(px(1.5))
        .bg(theme::white())
}
