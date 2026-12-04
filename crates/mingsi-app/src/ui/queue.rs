//! 右侧「播放列表」抽屉:[`Shell::queue_drawer`] 组装外壳,
//! `queue_head` / `queue_rows` 负责往里填内容。
//!
//! 抽屉只装队列。上半块那块「大封面 + 传输键 + 进度条」已经撤了 —— 播放条天天把这三件
//! 事摆在屏幕底下,抽屉再摆一份就是同一屏两套播放器,谁改了样式都得去两边对账。
//! 行的画法只此一处,所以改动不必再去第二个地方核对;抽屉与播放条都只读
//! [`crate::state::ViewState::queue`],以引擎快照为唯一真相。

use gpui::{
    AnyElement, App, Context, CursorStyle, FontWeight, InteractiveElement, IntoElement,
    MouseButton, ParentElement, Styled, div, prelude::*, px,
};
use gpui_widgets::{Drawer, Empty, theme};

use crate::events::Command;
use crate::state::ViewState;

use super::Shell;
use super::cover::cover_mark;
use super::icons::{Glyph, glyph};
use super::tone::muted_text;
use super::{MONO, RAD_CTRL, fs, rad};

impl Shell {
    /// 右侧「播放列表」抽屉:头部一行计数与清空,底下就是队列。
    /// 抽屉是值组件,由根视图按 [`Self::queue_open`] 条件渲染;这里的点击只发命令,
    /// 队列本身由引擎快照报回。
    pub(super) fn queue_drawer(&self, cx: &mut Context<Self>) -> Drawer {
        let shell = cx.entity();
        Drawer::new("播放列表")
            .id("queue-drawer")
            .width(px(420.))
            .on_close(move |_, cx| {
                shell.update(cx, |this, cx| {
                    this.queue_open = false;
                    cx.notify();
                });
            })
            .child(self.queue_head(cx))
            .child(self.queue_rows(cx))
    }

    /// 队列段的头部:「队列 · N 首」加一颗清空。
    pub(super) fn queue_head(&self, cx: &mut Context<Self>) -> AnyElement {
        let queue = &self.state.queue;
        let has_queue = !queue.items.is_empty();
        let list_head = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .pt_3()
            .pb_1()
            .child(
                div()
                    .text_size(fs(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::text_heading())
                    .child(format!("队列 · {} 首", queue.items.len())),
            )
            .child(
                div()
                    .id("queue-clear")
                    .px_2()
                    .py_1()
                    .rounded(rad(RAD_CTRL))
                    .text_size(fs(12.))
                    .text_color(if has_queue {
                        theme::text_tertiary()
                    } else {
                        theme::text_disabled()
                    })
                    .when(has_queue, |d| {
                        d.cursor(CursorStyle::PointingHand).hover(|style| {
                            style
                                .text_color(theme::danger())
                                .bg(theme::fill_quaternary())
                        })
                    })
                    .when(has_queue, |d| {
                        d.on_click(cx.listener(|this, _, _, cx| this.send(Command::ClearQueue, cx)))
                    })
                    .child("清空"),
            );
        list_head.into_any_element()
    }

    /// 队列的每一行:整行可点(跳到那一首),行尾一颗删除键。只画行,不管头部,
    /// 也不管自己是被抽屉装着还是被播放页装着。
    pub(super) fn queue_rows(&self, cx: &mut Context<Self>) -> AnyElement {
        let queue = &self.state.queue;
        let mut rows = div().flex().flex_col().gap_0p5();
        if queue.items.is_empty() {
            rows = rows.child(
                Empty::new("队列是空的").description("从任意列表里点一首,整个列表都会排进来。"),
            );
        } else {
            for (ix, item) in queue.items.iter().enumerate() {
                let here = queue.current == Some(ix);
                let duration = item
                    .duration_seconds
                    .map(ViewState::clock)
                    .unwrap_or_else(|| "--:--".to_string());
                // 快照里的 source 是插件 id,界面上用它的中文名。
                let source_label = if item.source == self.state.source {
                    self.state.source_name.as_str()
                } else {
                    item.source.as_str()
                };
                let subtitle = if item.source.is_empty() {
                    item.artists.clone()
                } else {
                    format!("{} · {source_label}", item.artists)
                };
                let del = div()
                    .id(("queue-del", ix))
                    .w(px(24.))
                    .h(px(24.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(rad(RAD_CTRL))
                    .cursor(CursorStyle::PointingHand)
                    .hover(|style| style.bg(theme::danger_bg()))
                    // 删键嵌在整行都可点的行里:按下就地拦住,行上的 click 才不会一起发。
                    .on_mouse_down(MouseButton::Left, |_, _, cx: &mut App| {
                        cx.stop_propagation()
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.send(Command::RemoveFromQueue { index: ix }, cx)
                    }))
                    .child(glyph(Glyph::Trash, 13., theme::text_tertiary()));
                rows = rows.child(
                    div()
                        .id(("queue-row", ix))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2p5()
                        .px_2()
                        .py_1p5()
                        .rounded(rad(RAD_CTRL))
                        .cursor(CursorStyle::PointingHand)
                        .when(here, |d| d.bg(theme::primary_bg()))
                        .hover(|style| style.bg(theme::fill_quaternary()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.send(Command::PlayQueueIndex { index: ix }, cx)
                        }))
                        .child(self.index_cell(ix, here))
                        .child(self.cover(
                            ix,
                            40.,
                            cover_mark(&item.title),
                            item.cover_url.as_deref(),
                            &item.id.to_string(),
                        ))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_size(fs(13.))
                                        .text_color(theme::text())
                                        .when(here, |d| {
                                            d.font_weight(FontWeight::MEDIUM)
                                                .text_color(theme::text_heading())
                                        })
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .child(item.title.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(fs(12.))
                                        .text_color(muted_text())
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .child(subtitle),
                                ),
                        )
                        .child(
                            div()
                                .flex_none()
                                .font_family(MONO)
                                .text_size(fs(12.))
                                .text_color(muted_text())
                                .child(duration),
                        )
                        .child(del),
                );
            }
        }

        rows.into_any_element()
    }
}
