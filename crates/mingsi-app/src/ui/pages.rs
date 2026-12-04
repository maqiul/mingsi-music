//! 内容区的骨架与各页的排布:提示条 → 大标题 → 正文。
//!
//! 页面自己不做数据判断,只把当前标签分发到对应的排版上;滚动容器挂在
//! `self.scroll` 上,所以切标签时要清零偏移,免得新页面停在老位置。

use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, Styled, div,
    prelude::*, px,
};
use gpui_widgets::{Button, theme};

use crate::events::{Command, ListKind};
use crate::state::Tab;

use super::Shell;
use super::buttons::Tool;
use super::icons::Glyph;
use super::signals::notice_of;
use super::tone::{eyebrow, muted_text, spaced, tone_bg, tone_color};
use super::{MONO, RAD_CTRL, fs, rad};

impl Shell {
    pub(super) fn content(&self, cx: &mut Context<Self>) -> AnyElement {
        // 从 `Shell::render` 到这一层,整条链必须是「弹性列 + `min_h_0`」,一级都不能断。
        // gpui 的 `div()` 默认是 Block,而 Block 容器不认 `flex-grow` / `flex-basis`:
        // 父级一旦忘了写 `.flex().flex_col()`,子项那句 `flex_1` 就是空话,它会长成内容
        // 那么高 —— 滚动视口等于内容,可滚范围永远是 0,滚轮把偏移写上去下一帧又被夹回 0,
        // 看上去就是「内容被切掉一截,但死活滚不动」。
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(self.notice_strip())
            .child(self.pinned_head(cx))
            .child(
                // 滚动区必须先 `.id()` 才能挂 overflow 与 scroll handle:
                // 这两个方法在 `StatefulInteractiveElement` 上,无状态的分不上。
                div()
                    .id("content-scroll")
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    // 详情态换一把把手。不能拿同一把共用:那样点开一张卡就得先把卡片墙归零,
                    // 而详情数据还在路上,那一帧画的仍是墙 —— 用户就看到「先跳顶部、再跳详情」两下。
                    // 分家之后墙全程停在原处,详情从自己的零开始,返回也直接落回走之前那一屏。
                    .track_scroll(if self.detail_open() {
                        &self.detail_scroll
                    } else {
                        &self.scroll
                    })
                    .overflow_y_scroll()
                    .px_8()
                    .pb_8()
                    // 这一层 `flex_none` 同样是滚动的前提。子项默认 `flex-shrink: 1`,
                    // 内容比视口高时 Taffy 会把它**压进**视口而不是溢出去(Taffy 不实现 CSS
                    // 那套 `min-height: auto`);压平了就没有溢出,滚轮依旧算不出可滚范围。
                    .child(div().flex_none().child(self.page(cx))),
            )
            .into_any_element()
    }

    /// 钉在滚动区之外的页头:只有歌单详情态有。退路键就在页头里 —— 页头既然已经不
    /// 跟着滚了,它也就跟着一起钉住,不必再去标题栏讨一个位置。
    ///
    /// 它不能待在滚动列里。页头一旦跟着列表走,滚到第 30 首时「这张歌单叫什么、
    /// 一共多少首、怎么整张播掉」就全没了 —— 而这些恰恰是边听边会回头看的信息。
    /// 挂到 `content()` 那一列的 `flex_none` 段上,视口高度被它先占掉一块,列表
    /// 从它下沿开始滚,反而比原先更清楚。
    ///
    /// `px_8` 是抄滚动区那一份:两边水平内边距不一致,页头就会和列表行错开半个身位。
    pub(super) fn pinned_head(&self, cx: &mut Context<Self>) -> AnyElement {
        if !self.detail_open() {
            return div().into_any_element();
        }
        div()
            .flex_none()
            .px_8()
            .child(self.detail_head(cx))
            .into_any_element()
    }

    /// 有事可说才占一行。常驻提示的下场是没人看,顺便把「下一步该干什么」挤没了。
    pub(super) fn notice_strip(&self) -> AnyElement {
        let Some((tone, text)) = notice_of(&self.state) else {
            return div().into_any_element();
        };
        div()
            .flex_none()
            .mx_8()
            .mt_4()
            .px_3()
            .py_2()
            .flex()
            .flex_row()
            .items_center()
            .gap_2p5()
            .rounded(rad(RAD_CTRL))
            .bg(tone_bg(tone))
            .text_color(tone_color(tone))
            .text_sm()
            .child(
                div()
                    .w(px(6.))
                    .h(px(6.))
                    .flex_none()
                    .rounded(px(3.))
                    .bg(theme::danger()),
            )
            .child(text)
            .into_any_element()
    }

    pub(super) fn page(&self, cx: &mut Context<Self>) -> AnyElement {
        match self.state.tab {
            Tab::Search => self.search_page(cx),
            Tab::Discover => self.discover_page(cx),
            Tab::Playlists => self.playlist_page(cx),
            Tab::Favorites => self.favorites_page(cx),
            Tab::History => self.history_page(cx),
        }
    }

    /// 页头三段:英文小标签 → 大标题 → 灰色副标题。标签是给扫读用的锚点,标题定字号,
    /// 副标题只说「这一页能干什么」。条数不写在这儿 —— 那些归列表上方的计数行。
    pub(super) fn head(&self, tab: Tab, title: &'static str, meta: String) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_1()
            .pt_5()
            .pb_5()
            .child(
                div()
                    .font_family(MONO)
                    .text_size(fs(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(muted_text())
                    .child(spaced(eyebrow(tab))),
            )
            .child(
                div()
                    .text_size(fs(28.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(theme::text_heading())
                    .child(title.to_string()),
            )
            .child(
                div()
                    .text_size(fs(13.))
                    .text_color(theme::text_tertiary())
                    .child(meta),
            )
            .into_any_element()
    }

    /// 列表上方的计数行:左边说这一列是什么,右边说多少条、从哪儿来。
    /// 表头列名就此省掉 —— 行的含义靠形状就能读出来,一排灰字列名反倒多占一行。
    ///
    /// 右侧不跟等宽字体:这里的中文会回退到另一套字形,字距散得比不等宽还难看。
    /// 等宽只留给会跳的纯数字 —— 序号、时长、时间、百分比。
    pub(super) fn list_label(&self, left: String, right: String) -> AnyElement {
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .px_1()
            .pb_2()
            .child(
                div()
                    .text_size(fs(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::text_heading())
                    .child(left),
            )
            .child(div().text_xs().text_color(muted_text()).child(right))
            .into_any_element()
    }

    /// 搜索页的输入行。参考稿把输入框放在正文里而不是顶栏:搜索是这一页的主操作,
    /// 缩在顶栏一角就和其他三页抢同一块地方,而那三页根本用不上它。
    ///
    /// 控件本体还是 `Shell::query` 那个实体,搬的只是它挂在哪个父节点上 ——
    /// 输入中的文本、光标位置、回车回调以实体为家,不跟着布局走。
    pub(super) fn search_field(&self, cx: &mut Context<Self>) -> AnyElement {
        let offline = !self.state.connected;
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_3()
            .pb_6()
            .child(
                // SearchInput 自带边框、圆角与前置图标,这里只给它一块弹性的槽 ——
                // 外面再套一层描边就是双框。
                div().flex_1().min_w_0().child(self.query.clone()),
            )
            .child(
                // 按钮不靠图形猜:这一排有的是地方,「搜索」两个字比一枚放大镜难认得多。
                // 搜索中直接置灰,控件库自己会把整颗键刷成静止色,比再叠一层提示老实。
                div().flex_none().child(
                    Button::new("搜索")
                        .id("do-search")
                        .large()
                        .primary()
                        .disabled(offline || self.state.searching)
                        .on_click(cx.listener(|this, _, _, cx| {
                            let query = this.query.read(cx).text(cx);
                            this.search(query, cx);
                        })),
                ),
            )
            .into_any_element()
    }

    pub(super) fn search_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let right = if self.state.query.is_empty() {
            "输入关键词,回车就搜".to_string()
        } else {
            let more = if self.state.has_more {
                " · 还有更多"
            } else {
                ""
            };
            format!(
                "“{}” · {} 个结果{more}",
                self.state.query,
                self.state.results.len()
            )
        };
        div()
            .flex()
            .flex_col()
            .child(self.head(Tab::Search, "搜索", "搜索歌曲与艺人".to_string()))
            .child(self.search_field(cx))
            .child(self.list_label("搜索结果".to_string(), right))
            .child(self.tracks(ListKind::Results, &self.state.results, cx))
            .into_any_element()
    }

    /// 歌单页有两种长相:没点开就是两摊卡片墙(上摊自建、下摊平台),点开就整页换成
    /// 那一张的曲目。曲目原先排在两摊卡片底下,等于被推到视口外 —— 卡片明明已经点着
    /// 了、人却看不到动静,只会当成「打不开」,所以这一页干脆让曲目把卡片墙顶掉。
    pub(super) fn playlist_page(&self, cx: &mut Context<Self>) -> AnyElement {
        // 开关走 `detail_open`:钉住的页头与这里的列表问的是同一件事,各判一次迟早跑偏。
        // 上一版拿标题当开关,而平台详情没回标题 ——
        // 于是卡片点着了,页面死活不换。
        if self.detail_open() {
            let owned = self.state.owned_id.is_some();
            // 页头不在这里,它由 `pinned_head` 钉在滚动区外面;这一层只剩列表本身。
            let col = div().flex().flex_col();
            let col = if owned {
                col.child(self.tracks(ListKind::Owned, &self.state.owned_tracks, cx))
            } else {
                col.child(self.tracks(ListKind::Playlist, &self.state.playlist_tracks, cx))
            };
            return col.into_any_element();
        }
        div()
            .flex()
            .flex_col()
            .child(self.head(
                Tab::Playlists,
                "歌单",
                "上摊是建在这台机器上的歌单,能建能改;下面那份来自平台,只读".to_string(),
            ))
            .child(self.list_label(
                "我的歌单".to_string(),
                format!("共 {} 张", self.state.owned_playlists.len()),
            ))
            .child(self.owned_cards(cx))
            .child(self.list_label(
                "平台歌单".to_string(),
                format!("只读 · 共 {} 个", self.state.playlists.len()),
            ))
            .child(self.playlist_cards(&self.state.playlists, cx))
            .into_any_element()
    }

    pub(super) fn favorites_page(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .child(self.head(
                Tab::Favorites,
                "我的收藏",
                "本机收藏的全部歌曲 · 想把平台那份搬过来,用右上角的「导入收藏」".to_string(),
            ))
            .child(self.list_label(
                format!("共 {} 首收藏", self.state.favorites.len()),
                "本机".to_string(),
            ))
            .child(self.tracks(ListKind::Favorites, &self.state.favorites, cx))
            .into_any_element()
    }

    /// 最近播放。行本体复用搜索页那一套,只有第三列换成「什么时候听过」——
    /// 这一页没人找专辑,而「刚播过」与「上周播过」才是这一列唯一的差别。
    pub(super) fn history_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let n = self.state.history.len();
        div()
            .flex()
            .flex_col()
            .child(
                self.head(
                    Tab::History,
                    "最近播放",
                    "这台机器上听过的一列,最新的在最前 · 反复听同一首只会把它排回最前,不占两行"
                        .to_string(),
                ),
            )
            .child(self.history_label(n, cx))
            .child(self.history_rows(cx))
            .into_any_element()
    }

    /// 计数行右边多一颗「清空」:这一页只可能犯这一个错,别处没有它。
    /// 空列表就不给键 —— 按下去只得到一句「本来就是空的」,那颗垃圾桶白占一块。
    fn history_label(&self, n: usize, cx: &mut Context<Self>) -> AnyElement {
        let count = format!("共 {n} 首听过");
        if n == 0 {
            return self.list_label(count, "本机".to_string());
        }
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .px_1()
            .pb_2()
            .child(
                div()
                    .text_size(fs(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::text_heading())
                    .child(count),
            )
            .child(self.tool(
                "clear-history",
                Tool::plain(Glyph::Trash, "清空最近播放", true),
                cx,
                |this, cx| this.send(Command::ClearHistory, cx),
            ))
            .into_any_element()
    }

    /// 这一列的快照是带着时间戳的,所以不能直接把 `&[Track]` 交给 `tracks`:那会把
    /// 时间丢掉。逐行剥开去复用同一个行渲染,两边以后改形状仍然一起改。
    fn history_rows(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.state.history.is_empty() {
            return self.empty_box(ListKind::History);
        }
        let mut col = div().flex().flex_col().gap_1p5();
        for (ix, item) in self.state.history.iter().enumerate() {
            col = col.child(self.track_row(ListKind::History, ix, &item.track, cx));
        }
        col.into_any_element()
    }
}
