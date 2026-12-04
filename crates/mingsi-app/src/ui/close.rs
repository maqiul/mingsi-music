//! 关闭键上那一句「你要收起来,还是要退出」。
//!
//! 播放器软件的关闭键天生有两义:人要么是想让桌面干净一点,要么是不想听了。
//! 默认哪一头都得罪另一半人,所以这里两个都给,而且默认每次都问 —— 用户明确要的就是
//! 「问我一句」。但问第三十遍就不是问,是拦路:所以弹窗里多给了一格勾选,叫「记住我的选择」。
//!
//! 记住之后那个弹窗再也不会出现,改回来的入口就只剩托盘菜单里那项「关闭时先问我」——
//! 窗口已经收起来了,人也只剩那里还能点得到,于是它得带个勾,如实画出当前是哪一档。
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

use gpui::{AnyElement, Context, IntoElement, ParentElement, Styled, Window, div, px};
use gpui_widgets::{Button, Checkbox, Modal, theme};

use crate::appearance::CloseAction;
use crate::tray;
use crate::ui::Shell;

impl Shell {
    /// 用户按下了标题栏那颗关闭键。记住过就照那一次办,没记住才问。
    /// 覆盖掉 `TitleBar` 默认的 `window.remove_window()` 正是这一处的意义。
    pub(super) fn ask_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !tray::available(cx) {
            // 没有托盘可去,问也是白问:照用户按下的字面意思退出。
            self.exit_app(cx);
            return;
        }
        match self.config.prefs.close_action {
            // 记过的那两条不开口:每次重新问一遍,就是把人钉在一个他已经答过的弹窗上。
            CloseAction::Stow => self.stow(window, cx),
            CloseAction::Quit => self.exit_app(cx),
            // 只有还在问的这一档才弹窗。勾选每次都从不勾开始:上一次的勾选不该活到下一次。
            CloseAction::Ask => {
                self.remember_close = false;
                self.closing = true;
                cx.notify();
            }
        }
    }

    /// 收进托盘:拆掉窗口。图标、根视图与两条 pump 都由托盘那份强引用留着,
    /// 于是窗口没了、歌还在放。弹窗里那颗键与「已经记住了」那条路都走这里。
    fn stow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_close(cx);
        window.remove_window();
    }

    /// 收掉弹窗。三条路里有两条也要先走它:弹窗的开关是 Shell 的状态,
    /// 不管窗口接下来是被拆掉还是留在原地,都不该留下一个「下次开还开着」的开关。
    /// 那一格勾选跟着一起清 —— 它只对当前这一次提问有效。
    fn dismiss_close(&mut self, cx: &mut Context<Self>) {
        self.closing = false;
        self.remember_close = false;
        cx.notify();
    }

    /// 勾了「记住我的选择」才把刚刚这一头落盘。它只管写偏好,不管收弹窗与办事 ——
    /// 后两件事在「勾了」与「没勾」两条路上都要走,分开放才不用各写一遍。
    /// 落盘走 `Shell::tweak_prefs`:那是 `Prefs` 唯一的出口,绕开它就会在下一轮
    /// 量回窗口位置时被整份盖掉。
    fn keep_choice(&mut self, action: CloseAction, cx: &mut Context<Self>) {
        if !self.remember_close {
            return;
        }
        // 先把托盘上那个勾摘掉再说:从这一刻起「每次都问」不再是事实。
        tray::set_ask(cx, false);
        self.tweak_prefs(cx, move |prefs| prefs.close_action = action);
    }

    /// 收引擎、摘图标、让 gpui 收摊。这几件事必须在拆窗口之前做完 ——
    /// 窗口一没,再没人替我们记着「还有个插件子进程等着收」。
    /// `App::quit` 只是立一个标记,真正的收摊等当前这一轮回调跑完才开始,所以在这儿调安全。
    fn exit_app(&mut self, cx: &mut Context<Self>) {
        self.closing = false;
        self.remember_close = false;
        tray::hide_icon(cx);
        self.prepare_exit();
        cx.quit();
    }

    /// 托盘菜单里那项「关闭时先问我」落地的地方:不管此前记的是哪一头,一律退回「问」。
    /// 它不翻牌 —— 从「直接退出」一把跳到「直接收进托盘」是替人做主,而这一项只负责
    /// 把选择权还回去。已经在问了就不必再写一次盘。
    pub fn ask_close_again(&mut self, cx: &mut Context<Self>) {
        // 先把勾画准:菜单那一行说的就是当前档位,与这一轮盘写得成写不成无关。
        tray::set_ask(cx, true);
        if self.config.prefs.close_action == CloseAction::Ask {
            return;
        }
        self.tweak_prefs(cx, |prefs| prefs.close_action = CloseAction::Ask);
        cx.notify();
    }

    /// 那个问句本体。没开时就是一枚占位空 div,与另外三个弹窗同一个写法。
    pub(super) fn close_modal(&self, cx: &mut Context<Self>) -> AnyElement {
        if !self.closing {
            return div().into_any_element();
        }
        // 每个闭包都得自己握住一份实体句柄:`Entity` 不是 `Copy`,于是一口气取五份。
        let mask = cx.entity();
        let cancel = cx.entity();
        let stow = cx.entity();
        let quit = cx.entity();
        let check = cx.entity();
        Modal::new("关闭窗口")
            .width(px(420.))
            .on_close(move |_, cx| {
                mask.update(cx, |this, cx| this.dismiss_close(cx));
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(div().text_sm().text_color(theme::text_secondary()).child(
                        "要收进托盘,还是退出程序?收进托盘之后窗口就没了,歌还在放着 —— \
                             点通知区那颗图标,窗口会带着上次那个位置和同一份列表回来。",
                    ))
                    .child(
                        Checkbox::new("记住我的选择,以后不再问", self.remember_close)
                            .id("remember-close")
                            .on_change(move |checked, _, cx| {
                                check.update(cx, |this, cx| {
                                    this.remember_close = *checked;
                                    cx.notify();
                                });
                            }),
                    )
                    // 退路得写在明面上:这一勾按下去弹窗就再也不出现,不说清去哪儿改
                    // 等于把人关在自己选的牢里。
                    .child(div().text_xs().text_color(theme::text_tertiary()).child(
                        "勾上就照这一次的执行。想改回来,托盘菜单里有一项「关闭时先问我」。",
                    )),
            )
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
                                quit.update(cx, |this, cx| {
                                    this.keep_choice(CloseAction::Quit, cx);
                                    this.exit_app(cx);
                                });
                            }),
                    )
                    .child(
                        // 主键留给「收进托盘」:按关闭键的人多半只是想腾个桌面。
                        Button::new("收进托盘")
                            .id("hide-close")
                            .small()
                            .primary()
                            .on_click(move |_, window, cx| {
                                stow.update(cx, |this, cx| {
                                    this.keep_choice(CloseAction::Stow, cx);
                                    this.stow(window, cx);
                                });
                            }),
                    ),
            )
            .into_any_element()
    }
}
