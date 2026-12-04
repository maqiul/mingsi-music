//! 设置弹窗:把散在各界面的偏好收到同一个方框里,再加四组新的主题配置。
//!
//! 原先这些开关各住各的地方——明暗在标题栏、桌面歌词在播放条、关闭那一条在托盘菜单里。
//! 收拢不是为了撤掉那些入口(常用的东西藏进二级面板只会招人烦),而是给「调一次就够」的那几项
//! 找一个人都找得到的地方。新加的主色、圆角、字号、动效本来就没有旧入口,只能从这里进。
//!
//! 写偏好只有两条路:主题那四组走 `Shell::tweak_theme`(改完立刻把整份偏好重打到令牌上),
//! 其余走 `Shell::tweak_prefs`(只管落盘)。四组配置若在界面里各算各的,就会出现「按钮变了、
//! 卡片没变」那种两张皮,所以这一层一个派生数都不自己算。

use gpui::{
    AnyElement, Context, CursorStyle, ElementId, InteractiveElement, IntoElement, ParentElement,
    Styled, div, prelude::*, px,
};
use gpui_widgets::theme::Color;
use gpui_widgets::{Button, Modal, Segmented, Slider, SliderColors, Switch, theme};

use crate::appearance::{Accent, CloseAction, FONT_STEPS, Radius};
use crate::tray;

use super::Shell;
use super::lyrics::{SCALE_MAX, SCALE_MIN, SCALE_STEP};
use super::{MONO, RAD_CARD, RAD_CTRL, rad};

/// 关闭那三档在界面上的说法。顺序就是弹窗里那一排从左到右的顺序,也是 `Segmented`
/// 拿到的下标顺序 —— 两处共用一份,免得改个文案就把下标错位。
/// 第一格必须是「每次都问」:认不出当前档位时兜底亮的就是它,换成别的是在替人做主。
pub(super) const CLOSES: [(CloseAction, &str); 3] = [
    (CloseAction::Ask, "每次都问"),
    (CloseAction::Stow, "收进托盘"),
    (CloseAction::Quit, "退出程序"),
];

impl Shell {
    /// 标题栏那颗齿轮键。开着再点就关掉,与另外几个浮层同一个写法。
    pub(super) fn toggle_settings(&mut self, cx: &mut Context<Self>) {
        self.settings_open = !self.settings_open;
        cx.notify();
    }

    /// 收掉弹窗。遮罩、Esc、右上角那颗叉与「完成」键都落到这里:四条路该有同一种收尾,
    /// 否则就会有三条留下一个「明明关了却还占着开关」的状态。
    pub(super) fn dismiss_settings(&mut self, cx: &mut Context<Self>) {
        if !self.settings_open {
            return;
        }
        self.settings_open = false;
        cx.notify();
    }

    /// 弹窗本体。没开时就是一枚占位空 div,与另外四个弹窗同一个写法。
    pub(super) fn settings_modal(&self, cx: &mut Context<Self>) -> AnyElement {
        if !self.settings_open {
            return div().into_any_element();
        }
        // 先把要画的这几项拷出来:构造期间 `self` 只是被读,回调要的句柄另有其人。
        let prefs = &self.config.prefs;
        let dark = prefs.dark;
        let accent = prefs.accent;
        let radius = prefs.radius;
        let font_step = prefs.font_step();
        let motion = prefs.motion;
        let lyric_on = prefs.desktop_lyric;
        let lyric_scale = prefs.lyric_scale;
        // 没有托盘就没有「收进托盘」这一档:选了它等于把人送进一个不存在的地方。
        let tray_on = tray::available(cx);
        let shown = close_rows(tray_on);
        let close_active = shown
            .iter()
            .position(|(action, _)| *action == prefs.close_action)
            .unwrap_or(0);
        // 字号那一排给的是四个数,不是「小/中/大」:用户想知道自己调到了多少。
        let font_items: Vec<String> = FONT_STEPS.iter().map(|v| format!("{v:.0}")).collect();
        // 关闭回调发生时手里只有 `App`,没有 `Context`,所以实体句柄得提前握好。
        let mask = cx.entity();

        // 控件先在这里摆好再交给 `group`:三组各是一堆行,若全写在链式 `.child()` 里,
        // 缩进会一路叠到六七层,反而看不出哪一行属于哪一组。
        let mode = Segmented::new(vec!["浅色", "深色"], usize::from(dark))
            .id("theme-mode")
            .on_select(cx.listener(|this, on: &usize, _, cx| {
                this.tweak_theme(cx, |prefs| prefs.dark = *on == 1);
            }));
        let radius_seg = Segmented::new(Radius::ALL.iter().map(|r| r.label()), radius.index())
            .id("theme-radius")
            .on_select(cx.listener(|this, on: &usize, _, cx| {
                let Some(pick) = Radius::ALL.get(*on).copied() else {
                    return;
                };
                this.tweak_theme(cx, |prefs| prefs.radius = pick);
            }));
        let font_seg = Segmented::new(font_items, font_step)
            .id("theme-font")
            .on_select(cx.listener(|this, on: &usize, _, cx| {
                this.tweak_theme(cx, |prefs| prefs.set_font_step(*on));
            }));
        let motion_sw = Switch::new(motion)
            .id("theme-motion")
            .on_change(cx.listener(|this, on: &bool, _, cx| {
                let on = *on;
                this.tweak_theme(cx, move |prefs| prefs.motion = on);
            }));
        let lyric_sw = Switch::new(lyric_on).id("lyric-on").on_change(cx.listener(
            |this, on: &bool, _, cx| {
                let on = *on;
                this.set_desktop_lyric(on, cx);
            },
        ));
        let lyric_slide = slider_row(lyric_scale, cx);
        let close_seg = Segmented::new(shown.iter().map(|(_, label)| *label), close_active)
            .id("close-action")
            .on_select(cx.listener(move |this, on: &usize, _, cx| {
                let Some((pick, _)) = shown.get(*on).copied() else {
                    return;
                };
                this.pick_close(pick, cx);
            }));
        // 没有托盘时那一档不给,这句要说清楚为什么少了一格。
        let close_note = if tray_on {
            "关闭键的去处"
        } else {
            "没有托盘,那一档给不出"
        };

        Modal::new("设置")
            .id("settings")
            .width(px(560.))
            .on_close(move |_, cx| {
                mask.update(cx, |this, cx| this.dismiss_settings(cx));
            })
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap_4()
                    // -- 外观 --
                    .child(group(
                        "外观",
                        vec![
                            row("形态", "", mode),
                            row("主色", "选中项与进度条跟着走", accent_row(accent, cx)),
                            row("圆角", "卡片与控件一起变", radius_seg),
                            row("字号", "整屏一起放大", font_seg),
                            row("动效", "关掉后一帧到位", motion_sw),
                        ],
                    ))
                    // -- 播放 --
                    .child(group(
                        "播放",
                        vec![
                            row("桌面歌词", "桌面上那一横条", lyric_sw),
                            row("歌词字号", "只影响那一行", lyric_slide),
                        ],
                    ))
                    // -- 关闭 --
                    .child(group("关闭", vec![row("点关闭时", close_note, close_seg)])),
            )
            .footer(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    // 没有一个「保存」键就要说一句为什么:改完已经落了盘,不让人找那颗键。
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::text_tertiary())
                            .child("改完立刻生效,也会记住"),
                    )
                    .child(
                        Button::new("完成")
                            .id("settings-done")
                            .small()
                            .primary()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.dismiss_settings(cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    /// 设置里改「点关闭时该怎么办」的唯一出口。它顺手把托盘菜单上那个勾画准 ——
    /// 那一行说的就是当前档位,两边对不上比不告诉他还糟。
    /// 走 `tweak_prefs` 而不是 `tweak_theme`:这一项不参与令牌派生,重打一次主题没意义。
    fn pick_close(&mut self, action: CloseAction, cx: &mut Context<Self>) {
        tray::set_ask(cx, action == CloseAction::Ask);
        if self.config.prefs.close_action == action {
            return;
        }
        self.tweak_prefs(cx, move |prefs| prefs.close_action = action);
        cx.notify();
    }
}

/// 弹窗里「点关闭时」那一排实际摆出来的档。抽成纯函数是为了能离线测:少一格或多一格
/// 都是画面上看不出来的错,而下标错位会把「退出」办成「收起」。
pub(super) fn close_rows(tray_on: bool) -> Vec<(CloseAction, &'static str)> {
    CLOSES
        .iter()
        .filter(|(action, _)| tray_on || *action != CloseAction::Stow)
        .copied()
        .collect()
}

/// 一组设置:上面一句小灰字标题,下面一块浅底圆角卡片。
/// 这不是装饰 —— 侧栏「音乐库」那一组、账号页那块链接底,用的都是同一种「浅底 + 圆角 + 细边」。
/// 把行裸贴在白底上,设置页就会长得像另一个应用的窗口。
fn group(title: &'static str, rows: Vec<AnyElement>) -> AnyElement {
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .px_1()
                .text_xs()
                .text_color(theme::text_tertiary())
                .child(title),
        )
        .child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap_3()
                .p_4()
                .rounded(rad(RAD_CARD))
                .bg(theme::bg_layout())
                .border_1()
                .border_color(theme::border_secondary())
                .children(rows),
        )
        .into_any_element()
}

/// 一行:左边标题与说明各占一行、吃掉剩余宽度,右边控件按自身宽度贴右。
/// 说明不能塞进窄柱:中文长句在 104 里要换两三行,行高被左侧撑起来,
/// 八行叠在一起就把弹窗顶出了屏幕。
fn row(label: &'static str, note: &'static str, control: impl IntoElement) -> AnyElement {
    div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_4()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_0p5()
                .child(
                    div()
                        .text_sm()
                        .text_color(theme::text_heading())
                        .child(label),
                )
                .when(!note.is_empty(), |d| {
                    d.child(
                        div()
                            .text_xs()
                            .text_color(theme::text_tertiary())
                            .child(note),
                    )
                }),
        )
        .child(div().flex_none().child(control))
        .into_any_element()
}

/// 歌词字号那一行右边:一根滑杆加一个倍数。滑杆给的是定宽而不是撑满 ——
/// 同一列里别的控件都按内容宽,唯一撑满的那根会把右边缘推歪。
fn slider_row(scale: f32, cx: &mut Context<Shell>) -> AnyElement {
    div()
        .w(px(240.))
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .gap_3()
        .child(
            div().flex_1().min_w_0().child(
                Slider::new("lyric-scale", scale)
                    .range(SCALE_MIN, SCALE_MAX)
                    .step(SCALE_STEP)
                    .label("桌面歌词字号")
                    .colors(
                        SliderColors::new()
                            .rail(theme::split())
                            .track(theme::primary()),
                    )
                    // 松手才落盘:按住一路拖会交上来几十个中间值,
                    // 每一个都去开一次文件毫无意义。
                    .on_commit(cx.listener(|this, at: &f32, _, cx| {
                        let at = *at;
                        this.set_lyric_scale(at, cx);
                    })),
            ),
        )
        .child(
            div()
                .flex_none()
                .font_family(MONO)
                .text_xs()
                .text_color(theme::text_tertiary())
                .whitespace_nowrap()
                .child(format!("{scale:.1} 倍")),
        )
        .into_any_element()
}

/// 主色那一排色块。选中那颗靠外面套一层浅底方框认,而不是靠描边 ——
/// 侧栏与播放条上的「当前项」都是这么画的。描主色也不行:选中主色本身时看不见。
fn accent_row(active: Accent, cx: &mut Context<Shell>) -> AnyElement {
    let mut line = div().flex().flex_row().items_center().gap_2();
    for accent in Accent::ALL {
        let ink = Color::from_hex(accent.hex()).hsla();
        let picked = accent == active;
        line = line.child(
            div()
                .id(ElementId::Name(format!("accent-{}", accent.token()).into()))
                .w(px(34.))
                .h(px(34.))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .rounded(rad(RAD_CTRL))
                .cursor(CursorStyle::PointingHand)
                .when(picked, |d| d.bg(theme::fill_quaternary()))
                .child(
                    div()
                        .w(px(24.))
                        .h(px(24.))
                        .flex_none()
                        .rounded(rad(RAD_CTRL))
                        .bg(ink)
                        .border_1()
                        .border_color(theme::border_secondary()),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.tweak_theme(cx, move |prefs| prefs.accent = accent);
                })),
        );
    }
    line.into_any_element()
}
