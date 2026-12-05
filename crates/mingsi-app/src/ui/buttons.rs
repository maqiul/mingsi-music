//! 控制键与工具键:把「一颗键长什么样」收成一个描述符。
//!
//! [`Control`] 管那排圆键——播放条与抽屉里的传输键,一颗实心主键配几颗副键;
//! [`Tool`] 管标题栏和音量区那些只有图形的小方键,文字不进画面,只留给 Tooltip 念。
//! 外观参数打包成结构体传递,调用点就不用堆一排裸数字,也不会两颗键写得不一样。

use gpui::{
    AnyElement, Context, CursorStyle, ElementId, Hsla, InteractiveElement, IntoElement,
    ParentElement, SharedString, Styled, Window, div, prelude::*, px,
};
use gpui_widgets::{Tooltip, theme};

use super::icons::{Glyph, glyph, glyph_solid};
use super::{Shell, rad};

/// 一颗控制键的外观参数。四项打包传递,既让 `control` 的参数表留在 clippy 门槛之下,
/// 也让「主键 / 副键」这两种尺寸在调用点上直接说出来,而不是散落四个裸数字。
#[derive(Debug, Clone, Copy)]
pub(super) struct Control {
    pub(super) kind: Glyph,
    pub(super) size: f32,
    pub(super) fill: bool,
    pub(super) enabled: bool,
}

impl Control {
    /// 上一首 / 下一首那一类:纯图标、小一圈,禁用时只剩灰字。
    pub(super) fn side(kind: Glyph, enabled: bool) -> Self {
        Self {
            kind,
            size: 30.,
            fill: false,
            enabled,
        }
    }

    /// 播放 / 暂停:整排里唯一的实心圆,大一号。底色走中性抬升而不是品牌色 ——
    /// 这颗键永远在场,刷成主色就等于每屏都有一块大红,主色该留给进度条与选中态。
    pub(super) fn main(kind: Glyph, enabled: bool) -> Self {
        Self {
            kind,
            size: 44.,
            fill: true,
            enabled,
        }
    }
}

/// 一颗「只有图形」的小方键。`label` 不进画面,只给 Tooltip 念出来。
/// 没有实心那一档:主操作如今都长成带字的按钮(搜索页的「搜索」),
/// 纯图标键只负责顶栏、播放条上那些次级动作。
#[derive(Debug, Clone)]
pub(super) struct Tool {
    pub(super) kind: Glyph,
    pub(super) label: &'static str,
    pub(super) enabled: bool,
    /// 覆盖取色。收藏已点亮时要的是危险色,而不是默认的次级灰。
    pub(super) ink: Option<Hsla>,
    /// 把图形填实。只给「开关已经按下」的那一颗用 —— 光靠颜色分不开两种状态。
    pub(super) solid: bool,
}

impl Tool {
    /// 顶栏与侧栏那些次级键:灰图标,悬停只加一层浅底。
    pub(super) fn plain(kind: Glyph, label: &'static str, enabled: bool) -> Self {
        Self {
            kind,
            label,
            enabled,
            ink: None,
            solid: false,
        }
    }

    pub(super) fn tinted(mut self, color: Hsla) -> Self {
        self.ink = Some(color);
        self
    }

    pub(super) fn solid(mut self) -> Self {
        self.solid = true;
        self
    }
}

/// 标题栏按钮里的图标。gpui 的颜色在布局期就定死,悬停时改不动,所以关闭键那层
/// 「灰变白」只能叠两层,靠 `group_hover` 切 opacity(opacity 是绘制期才生效的)。
pub(super) fn win_glyph(kind: Glyph, group: SharedString, invert_on_hover: bool) -> AnyElement {
    let side = px(11.);
    let layer = |color: Hsla, suffix: &str, hover: bool| -> AnyElement {
        let mut d = div()
            .id(ElementId::Name(format!("{group}-{suffix}").into()))
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(glyph(kind, side.as_f32(), color));
        if hover {
            d = d.opacity(0.).group_hover(group.clone(), |s| s.opacity(1.));
        }
        d.into_any_element()
    };
    let mut box_ = div()
        .relative()
        .size(side)
        .child(layer(theme::text_secondary(), "base", false));
    if invert_on_hover {
        box_ = box_.child(layer(theme::white(), "hover", true));
    }
    box_.into_any_element()
}
impl Shell {
    /// 圆形控制键。`fill` 是主按钮(中性实心圆),其余是纯图标。
    /// 不用 `Button`:图标按钮没有标签可写,而 30px 的圆里也塞不下「上一首」三个字。
    /// 回调里带上 `Window`:最小化、最大化这类键只能从窗口本身发起,`Context` 隔着层拿不到。
    /// 用不上的调用点收个 `_` 就行,不值得为它再写第二副键。
    pub(super) fn control(
        &self,
        key: &'static str,
        spec: Control,
        cx: &mut Context<Self>,
        on: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        let Control {
            kind,
            size,
            fill,
            enabled,
        } = spec;
        let ink = if fill {
            theme::text_heading()
        } else if enabled {
            theme::text_secondary()
        } else {
            theme::text_disabled()
        };
        let btn = div()
            .id(key)
            .w(px(size))
            .h(px(size))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(size / 2.))
            .when(fill, |d| d.bg(theme::fill_secondary()))
            .when(enabled, |d| d.cursor(CursorStyle::PointingHand))
            .when(enabled && !fill, |d| {
                d.hover(|style| style.bg(theme::fill_quaternary()))
            })
            .when(enabled && fill, |d| {
                d.hover(|style| style.bg(theme::fill()))
            })
            .when(enabled, |d| {
                d.on_click(cx.listener(move |this, _, window, cx| on(this, window, cx)))
            });
        btn.child(glyph(kind, size * 0.5, ink)).into_any_element()
    }

    /// 图标方键 + Tooltip。顶栏那几颗键原来写的是文字:同一颗键上「搜索」两个字比
    /// 放大镜本身更难认,还占掉整排宽度。图形负责认,名字交给悬停说明。
    pub(super) fn tool(
        &self,
        key: &'static str,
        spec: Tool,
        cx: &mut Context<Self>,
        on: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        let Tool {
            kind,
            label,
            enabled,
            ink,
            solid,
        } = spec;
        let ink = ink.unwrap_or(if enabled {
            theme::text_secondary()
        } else {
            theme::text_disabled()
        });
        let size = 30.;
        let btn = div()
            .id(key)
            .w(px(size))
            .h(px(size))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(rad(8.))
            .when(enabled, |d| d.cursor(CursorStyle::PointingHand))
            .when(enabled, |d| {
                d.hover(|style| style.bg(theme::fill_quaternary()))
            })
            .when(enabled, |d| {
                d.on_click(cx.listener(move |this, _, _, cx| on(this, cx)))
            })
            // 填实与描边是两个不同的绘制入口,得到 AnyElement 才能合在一个分支里。
            .child(if solid {
                glyph_solid(kind, size * 0.52, ink).into_any_element()
            } else {
                glyph(kind, size * 0.52, ink).into_any_element()
            });
        Tooltip::new(label, btn).into_any_element()
    }
}
