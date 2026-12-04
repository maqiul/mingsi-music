//! 桌面歌词窗:一块透明、置顶、整条都能拖着走的横条。
//!
//! 这块视图不算时间,也不碰引擎:两句字由主窗每一拍推过来(见 `Shell::sync_lyric`),
//! 三个动作一律回主窗落地。这不是洁癖 —— 命令通道只有一个消费者,设置文件也只该有一个
//! 写的人,第二块屏幕各自另起一套,早晚有一边的状态会被对掉。
//!
//! 取色是这一层唯一不看主题令牌的地方:浮在桌面上,背后可能是深色的视频也可能是白色的
//! 文档,跟着深浅走总会有一边糊掉。所以固定亮墨 + 一层淡底,靠那层底撑住对比。

use gpui::{
    AnyElement, App, Bounds, Context, CursorStyle, Entity, FontWeight, HighlightStyle, Hsla,
    InteractiveElement, IntoElement, ParentElement, Pixels, Render, StatefulInteractiveElement,
    Styled, StyledText, Window, WindowControlArea, black, div, point, prelude::*, px, size, white,
};

use crate::appearance::LyricSpot;

use super::icons::{Glyph, glyph};
use super::lyrics::{Rhythm, Strip};
use super::visible_at;
use super::{DesktopLyric, Shell, rad};

/// 窗口宽。整块窗口都是拖拽区,宁可宽一点也别窄:窄了长句要被省略号吃掉,
/// 而 gpui 既没有「按内容自动改窗口大小」,也没有事后改大小的接口。
const WIN_W: f32 = 760.;
/// 窗口高。按字号上限那一档算出来的:两行字加内边距、再加顶上那排工具键仍然装得下。
/// 字号再往上拧就只是把那点余量吃掉,不会把字切掉。
const WIN_H: f32 = 150.;
/// 离屏幕下沿留多少。贴到底就被任务栏压掉一行,那是最难看的一种失败。
const WIN_GAP: f32 = 24.;
/// 工具键的边长。比播放条那排 30 小一号:这一条本来就浮在别人脸上,不该比主界面还粗壮。
const TOOL: f32 = 26.;
/// 淡底的常态不透明度与悬停时的那一档。悬停抬一点是为了让人看清「这就是能拖的那块」。
const PLATE: f32 = 0.34;
const PLATE_HOVER: f32 = 0.55;

/// 亮墨。`alpha` 是这一层唯一的变量:已唱的走满,未唱与副行各退一档。
fn ink(alpha: f32) -> Hsla {
    Hsla {
        a: alpha,
        ..white()
    }
}

/// 那层托底的暗色。
fn plate(hovered: bool) -> Hsla {
    Hsla {
        a: if hovered { PLATE_HOVER } else { PLATE },
        ..black()
    }
}

/// 桌面歌词窗能替用户做的三件事。全部回主窗落地:那块窗口既不碰引擎,也不写设置文件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LyricAsk {
    /// 关掉并记住「下次别开」。
    Close,
    Smaller,
    Larger,
}

/// 摆在主屏可视区的底部居中 —— 除非用户上次把它拖到过别处。拿不到显示器信息就退回整屏居中 ——
/// 宁可摆在中间,也不要开到一个够不着的坐标上,那等于丢了这块窗口。
pub(super) fn lyric_bounds(spot: Option<LyricSpot>, cx: &App) -> Bounds<Pixels> {
    let want = size(px(WIN_W), px(WIN_H));
    // 记住的那个点还得在某块屏幕上:拔掉一台副屏之后,旧的坐标可能落在虚空里。
    if let Some(spot) = spot.filter(|spot| spot.usable() && visible_at(spot.x, spot.y, cx)) {
        return Bounds::new(point(px(spot.x), px(spot.y)), want);
    }
    let Some(display) = cx.primary_display() else {
        return Bounds::centered(None, want, cx);
    };
    // `visible_bounds` 已经把任务栏那一条扣掉了,所以这里只管往上让一点距离。
    let area = display.visible_bounds();
    let x = area.origin.x.as_f32() + (area.size.width.as_f32() - WIN_W) / 2.0;
    let y = area.origin.y.as_f32() + area.size.height.as_f32() - WIN_H - WIN_GAP;
    Bounds::new(point(px(x), px(y)), want)
}

impl DesktopLyric {
    pub(super) fn new(shell: Entity<Shell>, scale: f32) -> Self {
        Self {
            shell,
            strip: Strip::default(),
            scale,
            hovered: false,
        }
    }

    /// 主窗每拍推一次。只在内容真的变了才要求重绘:这一条平时静止不动,
    /// 没变化的那几拍没必要再走一遍排版。
    pub(super) fn sync(&mut self, strip: Strip, scale: f32, cx: &mut Context<Self>) {
        if self.strip == strip && (self.scale - scale).abs() < 0.001 {
            return;
        }
        self.strip = strip;
        self.scale = scale;
        cx.notify();
    }

    /// 一颗工具键。不套 `buttons::Tool`:那套取色走主题令牌,而这一块的颜色必须
    /// 无视深浅主题都站得住。
    fn tool(&self, key: &'static str, kind: Glyph, ask: LyricAsk) -> AnyElement {
        let shell = self.shell.clone();
        div()
            .id(key)
            .w(px(TOOL))
            .h(px(TOOL))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(rad(8.))
            .cursor(CursorStyle::PointingHand)
            .hover(|style| style.bg(ink(0.18)))
            .on_click(move |_, _, cx| {
                shell.update(cx, |shell, cx| shell.strip_ask(ask, cx));
            })
            .child(glyph(kind, TOOL * 0.52, ink(0.88)))
            .into_any_element()
    }
}

impl Render for DesktopLyric {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rhythm = Rhythm::strip().scaled(self.scale);
        // 已唱的那一截染满白,剩下的留半透明:与播放页同一套切法,同一个数(`Strip::sung`)。
        let cut = self.strip.sung.min(self.strip.main.len());
        let mut main = StyledText::new(self.strip.main.clone());
        if cut > 0 {
            main = main.with_highlights([(
                0..cut,
                HighlightStyle {
                    color: Some(ink(1.0)),
                    ..Default::default()
                },
            )]);
        }
        let sub = self.strip.sub.clone();
        div()
            .id("desktop-lyric")
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            // 整块都是拖拽区:这块窗口没有标题栏,想挪它只能抓着字那一行拖。
            .window_control_area(WindowControlArea::Drag)
            // 没在播就整条淡下去:留一句亮白的应用名,会让人以为歌停了而浮窗还挂着。
            .opacity(if self.strip.live { 1.0 } else { 0.5 })
            .text_color(ink(0.55))
            .on_hover(cx.listener(|this, on: &bool, _, cx| {
                if this.hovered != *on {
                    this.hovered = *on;
                    cx.notify();
                }
            }))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_1()
                    .max_w(px(WIN_W - 40.))
                    .px_4()
                    .py_3()
                    .rounded(rad(16.))
                    .bg(plate(self.hovered))
                    .child(
                        div()
                            .w_full()
                            .text_center()
                            .text_size(px(rhythm.base))
                            .font_weight(FontWeight::BOLD)
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(main),
                    )
                    .when_some(sub, |d, text| {
                        d.child(
                            div()
                                .w_full()
                                .text_center()
                                .text_size(px(rhythm.sub_size))
                                .text_color(ink(0.7))
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(text),
                        )
                    }),
            )
            // 悬停才吐工具排:平时桌面上只该留着字。`.occlude()` 是在 Drag 区里挖一个
            // 不拖动的洞,否则那三颗键按下去只会把整块窗口拖走,一次也点不着。
            .when(self.hovered, |d| {
                d.child(
                    div()
                        .occlude()
                        .absolute()
                        .top(px(8.))
                        .right(px(8.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .child(self.tool("lyric-smaller", Glyph::WinMin, LyricAsk::Smaller))
                        .child(self.tool("lyric-larger", Glyph::Plus, LyricAsk::Larger))
                        .child(self.tool("lyric-close", Glyph::WinClose, LyricAsk::Close)),
                )
            })
    }
}
