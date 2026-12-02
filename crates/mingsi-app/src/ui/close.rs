//! 关闭键上那一句「你要收起来,还是要退出」。
//!
//! 播放器软件的关闭键天生有两义:人要么是想让桌面干净一点,要么是不想听了。
//! 默认哪一头都得罪另一半人,所以这里两个都给,而且每次都问 —— 用户明确要的就是
//! 「问我一句」,而不是替他记住一个之后再也改不了的选择。
//!
//! 三条路各自落在哪儿:
//!
//! - **收进托盘**走 [`crate::tray`] 那条「真的拆掉窗口」的路,不是最小化。图标、根视图
//!   与两条 pump 都由托盘那份强引用留着,所以窗口没了、歌还在放。
//! - **退出程序**走 [`Shell::prepare_exit`]:先收引擎,让工作线程有机会把插件子进程
//!   一起带走,再交给 gpui 收摊。
//! - **取消**只是把弹窗收掉,什么都不做。
//!
//! 托盘没建起来时(桌面环境不提供通知区)这一句不问:「收进托盘」收不出任何东西来,
//! 问了反而把人引到一个不存在的地方,于是关闭键退回直接退出。

use gpui::{AnyElement, Context, IntoElement, ParentElement, Styled, div, px};
use gpui_widgets::{Button, Modal, theme};

use crate::tray;
use crate::ui::Shell;

impl Shell {
    /// 用户按下了标题栏那颗关闭键。问一句就完事:窗口一动不动,动的是 [`Shell::closing`]。
    /// 覆盖掉 `TitleBar` 默认的 `window.remove_window()` 正是这一处的意义。
    pub(super) fn ask_close(&mut self, cx: &mut Context<Self>) {
        if !tray::available(cx) {
            // 没有托盘可去,问也是白问:照用户按下的字面意思退出。
            self.exit_app(cx);
            return;
        }
        self.closing = true;
        cx.notify();
    }

    /// 收掉弹窗。三条路里有两条也要先走它:弹窗的开关是 Shell 的状态,
    /// 不管窗口接下来是被拆掉还是留在原地,都不该留下一个「下次开还开着」的开关。
    fn dismiss_close(&mut self, cx: &mut Context<Self>) {
        self.closing = false;
        cx.notify();
    }

    /// 收引擎、摘图标、让 gpui 收摊。这几件事必须在拆窗口之前做完 ——
    /// 窗口一没,再没人替我们记着「还有个插件子进程等着收」。
    /// `App::quit` 只是立一个标记,真正的收摊等当前这一轮回调跑完才开始,所以在这儿调安全。
    fn exit_app(&mut self, cx: &mut Context<Self>) {
        self.closing = false;
        tray::hide_icon(cx);
        self.prepare_exit();
        cx.quit();
    }

    /// 那个问句本体。没开时就是一枚占位空 div,与另外三个弹窗同一个写法。
    pub(super) fn close_modal(&self, cx: &mut Context<Self>) -> AnyElement {
        if !self.closing {
            return div().into_any_element();
        }
        // 每个闭包都得自己握住一份实体句柄:`Entity` 不是 `Copy`,于是一口气取四份。
        let mask = cx.entity();
        let cancel = cx.entity();
        let stow = cx.entity();
        let quit = cx.entity();
        Modal::new("关闭窗口")
            .width(px(420.))
            .on_close(move |_, cx| {
                mask.update(cx, |this, cx| this.dismiss_close(cx));
            })
            .child(div().text_sm().text_color(theme::text_secondary()).child(
                "要收进托盘,还是退出程序?收进托盘之后窗口就没了,歌还在放着 —— \
                         点通知区那颗图标,窗口会带着上次那个位置和同一份列表回来。",
            ))
            .footer(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .child(Button::new("取消").id("cancel-close").small().on_click(
                        move |_, _, cx| {
                            cancel.update(cx, |this, cx| this.dismiss_close(cx));
                        },
                    ))
                    .child(
                        Button::new("退出程序")
                            .id("quit-close")
                            .small()
                            .danger()
                            .on_click(move |_, _, cx| {
                                quit.update(cx, |this, cx| this.exit_app(cx));
                            }),
                    )
                    .child(
                        // 主键留给「收进托盘」:按关闭键的人多半只是想腾个桌面。
                        Button::new("收进托盘")
                            .id("hide-close")
                            .small()
                            .primary()
                            .on_click(move |_, window, cx| {
                                stow.update(cx, |this, cx| this.dismiss_close(cx));
                                window.remove_window();
                            }),
                    ),
            )
            .into_any_element()
    }
}
