//! 全屏播放器模式页:取色背景 + 左侧大封面与四行信息 + 右侧一栏连续滚动的歌词。
//!
//! 背景由封面平均色推出上亮下暗的渐变(见 [`crate::ui::tint`]),右边那一栏只放歌词。
//! 队列不在这里开页签 —— 播放条上早就有一颗专门的队列键,一个抽屉能做的事不必在
//! 顶行再摆两个开关。封面为什么占这么大一块:这一屏没有列表、没有侧栏,
//! 专辑图就是用户唯一能抓住的东西,缩成一块指甲盖等于把整页的理由扔了。
//! 唱盘以前在这儿,现在让位给封面 —— 一个不会转的黑胶只会把图顶小。

use std::time::Instant;

use gpui::{
    AnyElement, Context, CursorStyle, FontWeight, Hsla, ImgResourceLoader, InteractiveElement,
    IntoElement, ParentElement, Resource, ScrollDelta, ScrollEvent, Styled, Window,
    WindowControlArea, div, prelude::*, px,
};
use gpui_widgets::{Empty, theme};
use mingsi_proto::types::LyricLine;

use crate::events::Command;

use super::buttons::Control;
use super::cover::cover_mark;
use super::icons::Glyph;
use super::lyrics::{
    Rhythm, WORD_GAIN, emphasis, focus_line, focus_runs, focus_span, follow_scroll, karaoke,
    line_slide, mix, row_alpha, row_tops, scroll_ceiling, second_line, visible_rows, word_fill,
    word_lighten,
};
use super::tint::{average_rgb, fallback_page_colors, page_colors};
use super::{
    PLAYER_BAR, PLAYER_COVER, PLAYER_HEAD, PLAYER_PANE_W, PLAYER_SHELF, RAD_CARD, RAD_CTRL, Shell,
    fs, rad, trace_frame,
};

/// 正文与右栏自己那份内边距:播放页那一行的 `pb_6` 加右栏的 `py_2` 上下各一。
/// 舞台高度是从窗口高里减出来的,这两个数改了必须跟着改,否则最底那行会被切。
const STAGE_PAD: f32 = 24. + 16.;
/// 窗口被压得很矮时也给舞台留一点地方,不然减完成负数,行会全叠到画面上面去。
const MIN_STAGE: f32 = 160.;
/// 滚轮按「行」报增量时,一行折成多少像素。多数鼠标一次三行,合 90 —— 正好是
/// 一屏换两行的手感。
const WHEEL_LINE: f32 = 30.;
/// 每行歌词左右各留的内边距。判断「这一句会不会被放大挤到折行」时要把它从可用宽度里
/// 扣掉,所以它必须与行上那处 `.px()` 是同一个数。改一处就得改另一处。
const RUN_PAD: f32 = 12.;

/// 歌词舞台能吃到的像素高。绝对定位要在渲染当下就把每行的 y 报出来,量不到父节点
/// (gpui 没有「布局完成后回调」这一说),所以只能从窗口内容高往上减:页头、播放条、
/// 两道内边距。少算几像素只会让最底那行淡得早一点,不会把两行叠在一起。
fn stage_height(window: &Window) -> f32 {
    let h = window.viewport_size().height.as_f32();
    let inner = h - PLAYER_HEAD - PLAYER_BAR - STAGE_PAD;
    if inner.is_finite() {
        inner.max(MIN_STAGE)
    } else {
        MIN_STAGE
    }
}

/// 播放页左列要念的四行。缺的那行由调用方直接省掉 —— 四行全写「未知」等于没写。
/// 专辑在 `Playing` 里有,在队列快照里没有,所以只恢复出队列时那一行注定是空的。
pub(super) struct PlayerMeta {
    pub(super) title: String,
    pub(super) artists: String,
    pub(super) album: String,
    pub(super) source: String,
}

impl Shell {
    /// 封面平均色:取一次记一次。图片是异步加载的,这一帧还没到位就报 None,
    /// 而 `use_asset` 已经替本视图登记了依赖,加载完自然会再来一帧。
    pub(super) fn cover_average(
        &mut self,
        url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(f32, f32, f32)> {
        let url = url.trim();
        if url.is_empty() {
            return None;
        }
        if let Some(hit) = self.cover_tints.get(url) {
            return Some(*hit);
        }
        let resource = Resource::Uri(url.to_string().into());
        let image = window.use_asset::<ImgResourceLoader>(&resource, cx)?.ok()?;
        let size = image.size(0);
        let rgb = average_rgb(
            image.as_bytes(0)?,
            size.width.0.max(0) as usize,
            size.height.0.max(0) as usize,
        )?;
        self.cover_tints.insert(url.to_string(), rgb);
        Some(rgb)
    }

    /// 播放页左列那四行。在播优先,只恢复出队列时退回当前行;抽屉里已经这么算了,
    /// 这里不能另起一套,否则同一个队列在两处会报出不同的歌。
    pub(super) fn player_meta(&self) -> Option<PlayerMeta> {
        if let Some(p) = self.state.playing.as_ref() {
            return Some(PlayerMeta {
                title: p.title.clone(),
                artists: p.artists.clone(),
                album: p.album.clone(),
                source: if p.source.is_empty() {
                    String::new()
                } else {
                    self.state.source_name.clone()
                },
            });
        }
        let queue = &self.state.queue;
        let item = queue.current.and_then(|ix| queue.items.get(ix))?;
        // 队列项可能来自另一个音源:是当前源就说显示名,否则只能说那个 id。
        let source = if item.source.is_empty() {
            String::new()
        } else if item.source == self.state.source {
            self.state.source_name.clone()
        } else {
            item.source.clone()
        };
        Some(PlayerMeta {
            title: item.title.clone(),
            artists: item.artists.clone(),
            album: String::new(),
            source,
        })
    }

    /// 「播放器模式」:侧栏、列表、歌词面板整块换成一张大封面加一栏歌词。
    /// 底色跟着封面走,是因为这一屏除了封面没别的东西 —— 让页面染上封面的颜色,
    /// 大片空白才像是有意留的,而不是没画完。
    /// 渐变不在这一块上铺:它要盖住「正文 + 底部播放条」两块,所以由外壳算一次、
    /// 在更上层铺开。两处各铺一遍,接缝处必然错开一档。
    pub(super) fn page_tint(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Hsla, Hsla) {
        let cover = self
            .state
            .playing
            .as_ref()
            .and_then(|p| p.cover_url.clone());
        let tint = cover
            .as_deref()
            .and_then(|url| self.cover_average(url, window, cx));
        tint.map_or_else(fallback_page_colors, |rgb| page_colors(rgb, self.dark))
    }

    pub(super) fn player_page(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        // 页头与正文装在同一个定宽容器里,并整体居中。页头左端对齐封面、右端对齐歌词栏,
        // 两条外边距成对 —— 这三样东西才像同一页上的,而不是左右各自靠边的碎片。
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .items_center()
            .overflow_hidden()
            .text_color(theme::text())
            .child(
                div()
                    .w_full()
                    .max_w(px(PLAYER_SHELF))
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(self.player_head(cx))
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .flex()
                            .flex_row()
                            .justify_center()
                            .gap_12()
                            .px_6()
                            .pb_6()
                            .child(self.player_info())
                            .child(self.player_lyrics(window, cx)),
                    ),
            )
            .into_any_element()
    }

    /// 播放页顶行:左端一颗收起键加一句模式名,右端一颗缩小键。音质角标撤了 ——
    /// 播放条上已经有一枚,再在页顶右上角挂一个,页头就又变成「左一个右一个」。
    ///
    /// 缩小键排在页头右端而不是窗口那个角上:页头与正文同在一个定宽容器里,键贴到窗口边上
    /// 就成了唯一跑在容器外的东西,与左端那组不同宽也不同高。摆在这一行的尽头,
    /// 它跟的还是「这一页的右上角」—— 日常那一屏的窗口键也在标题栏右端,同一个读法。
    ///
    /// 这一行兼作整页唯一的拖窗区:这一屏不摆标题栏,不给它 Drag 就没有任何地方能把窗口
    /// 按住不松拖走。它走的是系统那套标题栏语义,所以空白处能拖、双击会最大化。
    /// 代价是 Drag 会吞掉它范围内的一切点击,左右两组键都得 `occlude` 挖个洞。
    pub(super) fn player_head(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex_none()
            .h(px(PLAYER_HEAD))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .px_6()
            .window_control_area(WindowControlArea::Drag)
            .child(
                div()
                    .occlude()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(self.control(
                        "player-close",
                        Control::side(Glyph::ChevronDown, true),
                        cx,
                        |this, _, cx| {
                            this.player_page = false;
                            cx.notify();
                        },
                    ))
                    .child(
                        div()
                            .text_size(fs(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::text_heading())
                            .child("播放器模式"),
                    ),
            )
            .child(
                div()
                    .occlude()
                    .flex()
                    .flex_row()
                    .items_center()
                    .child(self.control(
                        "player-min",
                        Control::side(Glyph::WinMin, true),
                        cx,
                        |_, window, _| window.minimize_window(),
                    )),
            )
            .into_any_element()
    }

    /// 左列:大封面 + 四行信息。封面按固定边长摆,不跟窗口伸缩 —— 它是这一屏的主角,
    /// 不是剩余空间里长出来的一块。四行按「标题 / 艺人 / 专辑 / 来源」递减字号与灰度
    /// 排下去,扫一眼就分得出主次;空着的那行直接不画。
    pub(super) fn player_info(&self) -> AnyElement {
        let (mark, cover_url, key) = match self.state.playing.as_ref() {
            Some(p) => (
                cover_mark(&p.title),
                p.cover_url.clone(),
                p.track_id.clone(),
            ),
            None => (cover_mark(""), None, "player-cover".to_string()),
        };
        div()
            .w(px(PLAYER_COVER))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .gap_5()
            .child(self.cover_shape(0, PLAYER_COVER, RAD_CARD, mark, cover_url.as_deref(), &key))
            .child(self.player_meta_block())
            .into_any_element()
    }

    /// 封面下面那四行。拿不到任何在播信息时只留一句话,不拿空标题顶位。
    fn player_meta_block(&self) -> AnyElement {
        let Some(meta) = self.player_meta() else {
            return div()
                .text_size(fs(15.))
                .text_color(theme::text_tertiary())
                .child("没有在播的曲目")
                .into_any_element();
        };
        div()
            .flex()
            .flex_col()
            .gap_1p5()
            .min_w_0()
            .child(
                div()
                    .text_size(fs(30.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(theme::text_heading())
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(meta.title),
            )
            .child(
                div()
                    .text_size(fs(16.))
                    .text_color(theme::text_secondary())
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(meta.artists),
            )
            .when(!meta.album.is_empty(), |d| {
                d.child(
                    div()
                        .text_size(fs(13.))
                        .text_color(theme::text_tertiary())
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(meta.album),
                )
            })
            .when(!meta.source.is_empty(), |d| {
                d.child(
                    div()
                        .text_size(fs(12.))
                        .text_color(theme::text_quaternary())
                        .child(meta.source),
                )
            })
            .into_any_element()
    }

    /// 右栏:就是歌词那一块。曲名与艺人不在这儿了 —— 它们跟着封面排在左列,
    /// 右栏只负责「逐行看词」这一件事。
    /// `overflow_hidden` 是硬底线:歌词是绝对定位铺出来的,窗口一矮,溢出的行会往上顶到
    /// 页头、往下钻到播放条底下,那一瞬整页就是两块各自飘着的东西。宁可切掉一行也吐不出去。
    /// 宽度也封顶:不限的话它会跟着窗口无限变宽,而歌词本身只有那么宽 ——
    /// 多出来的全成了封面与歌词之间的走廊,这就是整页看着被劈成两半的由来。
    /// 滚动事件不在这里挂:它属于舞台那一层,见 [`Shell::player_lyrics`]。
    pub(super) fn player_lyrics(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(playing) = self.state.playing.as_ref() else {
            return self.player_empty("没有在播的曲目", "点列表里任意一首起播,再回来看词。");
        };
        let lines: &[LyricLine] = playing.lyrics.as_slice();
        if lines.is_empty() {
            return self.player_empty("这首没有歌词", "带时间轴的词会在这里逐行滚出来。");
        }
        let rhythm = Rhythm::stage();
        let tops = row_tops(lines, rhythm);
        let view_h = stage_height(window);
        let focus = focus_line(view_h);
        let active = self.state.active_lyric_line();
        // 停在焦点行,只在换行那一下往上滑一格:位移压在 0.35 秒里才跑得出连续的动作。
        let here = self.state.lyric_now();
        let slide = active.map_or(0.0, |ix| line_slide(lines, ix, here));
        let follow = follow_scroll(&tops, active, slide);
        let bound = scroll_ceiling(&tops, view_h, focus);
        // 用户翻开了就先不抢:这一帧的偏移还在,亮度也抬一档。
        let now = Instant::now();
        let manual = self.lyric_follow.offset(now);
        let scroll = manual.unwrap_or(follow);
        let browsing = manual.is_some();
        let word = self.state.active_word();
        let (start, end) = visible_rows(&tops, scroll, view_h, focus);

        // 整块是「相对定位的台 + 每行绝对定位」。不用 flex 列是因为列布局只能给等高的行,
        // 而这一栏要看的就是「当前行比旁边大、比旁边亮」。
        let mut stage = div()
            .id("player-lyric-stage")
            .flex_1()
            .min_w_0()
            .h_full()
            .max_w(px(PLAYER_PANE_W))
            .relative()
            .overflow_hidden()
            .py_2()
            // 滚轮接管:往上滚看后面的词,停手五秒交还给播放时钟。`follow` 与 `bound`
            // 是这一帧算出来的,闭包里带着走,不必把排版结果再存一份到 Shell 上。
            .on_scroll(cx.listener(move |this, ev: &ScrollEvent, _, cx| {
                let delta = match ev.delta {
                    ScrollDelta::Pixels(point) => point.y.as_f32(),
                    ScrollDelta::Lines(point) => point.y * WHEEL_LINE,
                };
                if delta == 0.0 || !delta.is_finite() {
                    return;
                }
                this.lyric_follow
                    .nudge(follow, delta, bound, Instant::now());
                cx.notify();
            }));

        // TEMP 诊断:在唱那一字这一帧大出多少、整行被撑到多宽、它又被填到几分亮。查删。
        let mut peak = 0.0f32;
        let mut row_width = 0.0f32;
        let mut shine = 0.0f32;
        for ix in start..end {
            let height = tops[ix + 1] - tops[ix];
            // 槽高 0 的是空白行:它们不占地方,也没什么可画的。
            if height <= 0.0 {
                continue;
            }
            let Some(line) = lines.get(ix) else { continue };
            if line.text.trim().is_empty() {
                continue;
            }
            let is_active = active == Some(ix);
            let top = focus + tops[ix] - scroll;
            let alpha = row_alpha(tops[ix], height, scroll, view_h, focus, is_active, browsing);
            // 淡到看不见的行直接不画:留着一堆全透明的文本只是白搭一次文本排版。
            if alpha <= 0.01 {
                continue;
            }
            let secs = line.time;
            let ink = Hsla {
                a: alpha,
                ..theme::text_secondary()
            };
            let row = div()
                .id(("player-lyric", ix))
                .absolute()
                .left_0()
                .right_0()
                .top(px(top))
                .h(px(height))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .px(px(RUN_PAD))
                .rounded(rad(RAD_CTRL))
                .cursor(CursorStyle::PointingHand)
                .hover(|style| style.bg(theme::fill_quaternary()))
                .text_color(ink)
                .on_click(cx.listener(move |this, _, _, cx| this.send(Command::Seek { secs }, cx)));
            // 当前行:按逐字轴分成「已唱 / 未唱」两段染两种颜色,在唱那一字再逐帧长一号。
            // 副行不参与逐字:译文与拼音没有逐字时间轴,拿原文的切点去切它是瞎猜。
            let main = if is_active {
                let (text, sung) = karaoke(line, word);
                let cut = sung.min(text.len());
                let lit = Hsla {
                    a: alpha,
                    ..theme::text_heading()
                };
                // 放大只能按段做:gpui 的 `HighlightStyle` 没有 `font_size`,一个 `StyledText`
                // 内部改不了单个字的大小。增量来自 [`emphasis`]:正在涨的那个字与
                // 刚退回去的那个字各算一份,而不是在唱那一字整档到位。
                // 下一行的起点也要进去:行末那个字没人接手,得让它在换行前自己退干净。
                let ends = lines.get(ix + 1).map(|next| next.time);
                // 长到快贴边的句子不做尺寸放大,只做填色:一档增量一撑就折行,
                // 那比少一大字难看得多。汉字一个字正好一个 em,「字数 × 字号」就是基础宽度。
                let tight = text.chars().count() as f32 * rhythm.base + WORD_GAIN * 3.
                    > PLAYER_PANE_W - RUN_PAD * 2.;
                let marks = if tight {
                    Vec::new()
                } else {
                    emphasis(line, word, here, ends)
                };
                peak = marks.iter().fold(0.0f32, |acc, (_, gain)| acc.max(*gain));
                // 填色走的是这个字整段寿命,不钳速度:长音也在一路亮上去,
                // 一行里总有哪一处在动。只靠尺寸是不够的 —— 它涨完就停在那儿。
                shine = word_lighten(word_fill(line, word, here, ends));
                let fill = focus_span(line, word).map(|span| (span, shine));
                let runs = focus_runs(&text, cut, &marks, fill, rhythm.base);
                // 基础宽度 proxy:一个字算一个 em,拉丁字母会算少些。取 min 才量得准
                // 「排版到底动没」—— 这一段与上一段同宽,说明兄弟字没被挤着走。查删。
                row_width = runs
                    .iter()
                    .map(|run| {
                        text[run.range.clone()].chars().count() as f32 * run.size.min(rhythm.base)
                    })
                    .sum();
                row.font_weight(FontWeight::BOLD).child(
                    div()
                        .flex()
                        .flex_wrap()
                        // 基线对齐,不是垂直居中:居中的话被放大的那个字会往下坐一格,
                        // 整行就它没站在线上 —— 说不出来但一眼能看见的「怪」。
                        .items_baseline()
                        .justify_center()
                        .children(runs.into_iter().map(|run| {
                            let body = text[run.range].to_string();
                            // 正在唱那一字在暗与亮之间连续地走,其余段照旧整块染。
                            let tone = match run.glow {
                                Some(value) => mix(ink, lit, value),
                                None => {
                                    if run.lit {
                                        lit
                                    } else {
                                        ink
                                    }
                                }
                            };
                            div()
                                .flex_shrink_0()
                                .whitespace_nowrap()
                                .text_size(px(run.size))
                                .text_color(tone)
                                .child(body)
                                .into_any_element()
                        })),
                )
            } else {
                row.text_size(px(rhythm.base)).child(line.text.clone())
            };
            stage = stage.child(match second_line(line) {
                Some(text) => main.child(
                    div()
                        .text_size(px(rhythm.sub_size))
                        .text_color(Hsla {
                            a: (alpha * 0.75).clamp(0.0, 1.0),
                            ..theme::text_tertiary()
                        })
                        .child(text),
                ),
                None => main,
            });
        }
        // TEMP 诊断:这一帧画在哪儿、两帧隔了多久、这一段花了多久,以及平台眼中的前台/可见。
        // 查删。
        trace_frame(
            now,
            here,
            scroll,
            peak,
            row_width,
            shine,
            window.is_window_active(),
            window.is_visible(),
        );
        // 逐帧重画有两条腿:这一句预约「下一帧再画一次本视图」,[`super::ANIM`] 那条定时器
        // 负责把睡过去的帧循环叫醒。前者贴 vsync,后者保活 —— 只留前者就半秒一冻,
        // 只留后者就与刷新周期错拍。暂停或收起播放页时这里不再预约,而定时器那边
        // `lyric_hot()` 也会转慢,循环不用谁去拆。
        // 要画的值不来自相位,来自 `lyric_now()`:动画在这里只负责催帧。
        // 窗口不在前台也不预约:那时 gpui 本就把帧压到 30fps,白转一圈只会抢走解码与
        // 混音的 CPU。
        if self.state.audio_on && window.is_window_active() {
            window.request_animation_frame();
        }
        stage.into_any_element()
    }

    /// 播放页里那种「整块空着」的样子。空态得说清下一步做什么,只留一句话不算空态。
    pub(super) fn player_empty(&self, title: &'static str, desc: &'static str) -> AnyElement {
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .items_center()
            .justify_center()
            .child(Empty::new(title).description(desc))
            .into_any_element()
    }
}
