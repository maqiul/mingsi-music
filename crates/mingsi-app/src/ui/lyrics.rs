//! 歌词排版的纯函数们:行槽高度、换行滑行、边缘渐隐、逐字分段、以及手动翻阅的恢复。
//!
//! 这里没有一样东西碰界面:全是「给它歌词 + 一个秒数,它还你该画哪几行、各在哪儿、
//! 多亮、多大」。于是换行滑得开滑不开、尾句会不会自己飘走、用户翻开的歌词几秒后交还给
//! 播放时钟,这些最容易在真机上出问题的规矩,全部能离线钉住。
//!
//! **槽高与字号解耦**是这一套的地基:行的高度只由「有没有副行」决定,字号在槽内变。
//! 一旦让字号决定槽高,累计偏移就得靠文本测量,而 gpui 不向外提供测字接口
//! (`TextSystem::layout_line` 要自己拼 `FontRun`,不值得为排版背上它)。参考稿同样是
//! 每行固定 48 + 每条副行 26,所以长句不会把后面的行推着抖。

use std::ops::Range;
use std::time::{Duration, Instant};

use gpui::Hsla;
use mingsi_proto::types::LyricLine;

/// 非当前行的基础可见度。0.38 是扫读够用的下限 —— 再低就成了「背景纹理」而不是歌词。
const INACTIVE: f32 = 0.38;
/// 用户手动翻阅时非当前行的可见度。这时候他正是在读旁边那几行,
/// 压到 0.38 等于把他刚要看的字糊掉。
const INACTIVE_MANUAL: f32 = 0.68;
/// 焦点线以上留多少空白:整屏高度的这个比例处放当前行,视线不用压得太低。
const FOCUS_RATIO: f32 = 0.32;
/// 上边缘渐隐带的高度比例。参考稿取 0.16。
const FADE_TOP: f32 = 0.16;
/// 下边缘渐隐带的高度比例。比上沿宽一点,因为下边接着播放条,切得急会更显眼。
const FADE_BOTTOM: f32 = 0.20;

/// 一行歌词占多大一块、字该画多大。`row` 是主行槽高,`sub` 是一条副行(译文或拼音)的槽高。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rhythm {
    pub row: f32,
    pub sub: f32,
    /// 主行的字号。当前行也不另加尺寸,只有正在唱那一字会在它上面再大一号。
    pub base: f32,
    /// 副行字号。
    pub sub_size: f32,
}

impl Rhythm {
    /// 播放器模式那一档。槽高留得比字面所需宽一点:主行 28 的行高约 39,
    /// 副行 15 的约 21,56 + 28 装得下还留得住气口。
    pub const fn stage() -> Self {
        Self {
            row: 56.,
            sub: 28.,
            base: 20.,
            sub_size: 15.,
        }
    }

    /// 桌面歌词那一档:窗口只有两三条行高,字号得自己说话。
    /// 这里只用得上两个字号 —— 那一横条只画当前一句,没有槽高可累加;
    /// `row`/`sub` 是为可能的多行留的位,与 [`Rhythm::stage`] 同一套含义。
    pub const fn strip() -> Self {
        Self {
            row: 44.,
            sub: 22.,
            base: 18.,
            sub_size: 13.,
        }
    }

    /// 整体缩放。字号与槽高一起乘,比例才不会跟着用户拧的档位跑偏。
    /// 下限兜在 0.5:再小就只是把字揉成一团,不如按住不让。
    pub fn scaled(self, k: f32) -> Self {
        let k = if k.is_finite() {
            k.clamp(0.5, 2.5)
        } else {
            1.0
        };
        Self {
            row: self.row * k,
            sub: self.sub * k,
            base: self.base * k,
            sub_size: self.sub_size * k,
        }
    }
}

/// 一行下面的那句补充。译文优先,其次拼音;都是空白就当没有。
/// 拿原文自己顶位会把同一句刷两遍,看上去像渲染出了毛病。
pub fn second_line(line: &LyricLine) -> Option<String> {
    [line.translation.as_deref(), line.romanization.as_deref()]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|text| !text.is_empty())
        .map(str::to_string)
}

/// 这一行自己占多高。空行占零:间奏里那一串空白会把整条歌词推着往下滑,
/// 而屏幕上只是同一段留白,读不出任何信息。
fn slot(line: &LyricLine, r: Rhythm) -> f32 {
    if line.text.trim().is_empty() {
        return 0.0;
    }
    if second_line(line).is_some() {
        r.row + r.sub
    } else {
        r.row
    }
}

/// 每一行的顶边 y,从 0 起累加。多返回一项作总高,于是「第 i 行的高度」
/// 就是 `tops[i + 1] - tops[i]`,不必再回去看内容。
/// 空行不占位,所以这里的下标与 `lines` 的下标是同一套。
pub fn row_tops(lines: &[LyricLine], r: Rhythm) -> Vec<f32> {
    let mut tops = Vec::with_capacity(lines.len() + 1);
    let mut y = 0.0;
    tops.push(y);
    for line in lines {
        y += slot(line, r);
        tops.push(y);
    }
    tops
}

/// smoothstep:两端速度都是 0,起与落都不带刀口。喂 NaN 给 0 —— 坏数据不许把动画甩出范围。
fn ease01(t: f32) -> f32 {
    if t.is_nan() || t <= 0.0 {
        return 0.0;
    }
    let t = t.min(1.0);
    t * t * (3.0 - 2.0 * t)
}

/// 换行滑行的时长(秒)。一段位移摊满整行六七秒,屏幕上是每秒 8 像素的慢爬:
/// 落在整像素栅格上就是「停几十毫秒、跳一格」,比干脆不动更像卡顿 —— 前台实测
/// 每 80~200ms 才挪动一个像素。压进 0.35 秒则是 160 像素每秒,眼睛读得出「在滑」。
/// 其余时间歌词是停着的,一动不动反倒干净。
pub const GLIDE_SECONDS: f32 = 0.35;

/// 当前行的滑行比例 0~1:换行之后在 [`GLIDE_SECONDS`] 里从 0 缓动到 1,此后一直是 1。
/// 下一行的时间就是当前行的结束时间。最后一行、或时间轴非递增(坏数据)时给 0:
/// 让尾句停在焦点线上,而不是在结尾的长静音里慢慢飘出画面。
///
/// 缓动取 smoothstep:两端速度都是 0,起滑与落定都不带刀口。
pub fn line_slide(lines: &[LyricLine], active: usize, position: f64) -> f32 {
    let Some(start) = lines.get(active).map(|l| l.time) else {
        return 0.0;
    };
    let Some(next) = lines.get(active + 1).map(|l| l.time) else {
        return 0.0;
    };
    let span = next - start;
    // 拿 `partial_cmp` 而不是一句取反的比较大点:时间轴上出现 NaN 时也该走这一支,
    // 而取反的写法区分不出「比 0 小」和「根本没法比」。
    if span.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater) {
        return 0.0;
    }
    let gone = (position - start) as f32;
    // 同一个 `partial_cmp` 写法:还没到行首(或数据里混进了 NaN)都停在行首不动。
    if gone.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater) {
        return 0.0;
    }
    // 滑行必须赶在本行结束前跑完,否则换行时还剩一截没走,那一下就是硬跳。
    // 说唱里半秒一句,窗口就跟着缩到 0.2 秒 —— 位移不变,速度自己上去。
    let window = GLIDE_SECONDS.min(span as f32 * 0.5);
    ease01(gone / window)
}

/// 跟着播放走到哪儿了:把歌词条往上推多少像素。行 i 的屏幕位置就是
/// `focus_line(view_h) + tops[i] - scroll`,所以这里只管推进,不管焦点在哪。
///
/// `slide` 出自 [`line_slide`]:停在当前行的行顶,只在换行那一小段里向下一行滑。
/// 滑满到的正是下一行的行顶,而下一行起步也从那里开始 —— 两段数值在边界上相接,
/// 所以换行不生跳变。播放位置在边界上来回抖几十毫秒,抖掉的也只是不到一个像素。
/// 还没开口(`active` 是 None)时返回 0,第一行正好落在焦点线上。
pub fn follow_scroll(tops: &[f32], active: Option<usize>, slide: f32) -> f32 {
    let Some(a) = active else {
        return 0.0;
    };
    // `tops` 恒比行数长一,所以这两处越界只在畸形输入下发生。
    let here = tops.get(a).copied().unwrap_or(0.0);
    let next = tops.get(a + 1).copied().unwrap_or(here);
    here + (next - here) * slide.clamp(0.0, 1.0)
}

/// 当前行行顶该落在视口里的哪一条水平线上。
pub fn focus_line(view_h: f32) -> f32 {
    (view_h * FOCUS_RATIO).max(0.0)
}

/// 手动翻阅之后,多久把歌词交还给播放时钟。参考稿取 5 秒,滚动期间还会一再往后推。
pub const RESUME_AFTER: Duration = Duration::from_secs(5);

/// 歌词栏的跟随状态。用户滚过就接管,到点自己松手。
///
/// 播放页与桌面歌词窗共用这一个结构:同一份「翻开了就先别抢」的规矩不该分两处实现,
/// 否则总有一处会慢半拍。
#[derive(Debug, Default)]
pub struct Follow {
    /// 用户自己滚出来的偏移;没在手动翻就是 None。
    offset: Option<f32>,
    /// 什么时候交还给播放时钟。
    resume: Option<Instant>,
}

impl Follow {
    /// 滚轮来了一下。`from` 是这一帧正在用的滚动量 —— 手动过就用已有偏移,没手动过就用
    /// 播放推出来的那个位置,于是「抓起来」的那一下总是从眼下的地方开始,不会先跳一格。
    /// `max` 是允许的偏移上限,`delta` 向下滚为正。
    pub fn nudge(&mut self, from: f32, delta: f32, max: f32, now: Instant) {
        let base = self.offset.unwrap_or(from);
        let next = (base + delta).clamp(0.0, max.max(0.0));
        self.offset = Some(next);
        self.resume = Some(now + RESUME_AFTER);
    }

    /// 这一帧该用哪个手动偏移。没手动过、或已经到点该交还给播放时钟,都给 `None`。
    /// 纯读:渲染路径不该改状态,交还那一下由 [`Follow::expire`] 在心跳里做。
    pub fn offset(&self, now: Instant) -> Option<f32> {
        match (self.offset, self.resume) {
            (Some(offset), Some(at)) if now < at => Some(offset),
            _ => None,
        }
    }

    /// 到点了就把偏移丢掉。返回是否真的丢掉了东西 —— 丢了就说明画面要重绘一次,
    /// 否则暂停中翻看歌词的人,永远等不到歌词自己走回当前行。
    pub fn expire(&mut self, now: Instant) -> bool {
        if self.offset.is_none() {
            return false;
        }
        if self.resume.is_some_and(|at| now < at) {
            return false;
        }
        self.offset = None;
        self.resume = None;
        true
    }

    /// 换歌了就作废:上一首滚到一半的偏移按到新曲上,只会让开头几行跑到画面外面。
    pub fn reset(&mut self) {
        self.offset = None;
        self.resume = None;
    }
}

/// 手动偏移的天花板:最远只能把**最后一行真有字的**推到焦点线那里,再多滚就是滚空白。
/// 整条歌词比可视区还短时给 0 —— 一屏装得下的东西不必滚。
/// 末尾那些空白行(间奏)不算数:它们的槽高是 0,拿它们定上限等于允许把整首词滚出画面。
pub fn scroll_ceiling(tops: &[f32], view_h: f32, focus: f32) -> f32 {
    let Some(&total) = tops.last() else {
        return 0.0;
    };
    // 焦点线以下能装下整条歌词,就没有可滚的余地。
    if focus + total <= view_h {
        return 0.0;
    }
    // 从后往前找最后一行有高度的。`tops` 比行数长一,所以 `len` 那一项越界,
    // 真正的最后一行是 `len - 1`,它的顶边就是 `tops[len - 1]`。
    let len = tops.len().saturating_sub(1);
    for ix in (0..len).rev() {
        if tops[ix + 1] - tops[ix] > 0.0 {
            return tops[ix].max(0.0);
        }
    }
    0.0
}

/// 该画哪几行:可视带在内容坐标里是 `[scroll - focus, scroll + view_h - focus]`,
/// 凡与这条带有重叠的都算。空行(槽高 0)不进区间,由调用方按高度自己跳过。
/// 焦点线以上是留白也是可视区的一部分,所以带子的上沿必须减去 `focus` ——
/// 只按 `scroll` 起算会把停在焦点线上方那几行漏掉,滚回去时它们就从无到有地闪出来。
pub fn visible_rows(tops: &[f32], scroll: f32, view_h: f32, focus: f32) -> (usize, usize) {
    let len = tops.len().saturating_sub(1);
    if len == 0 {
        return (0, 0);
    }
    let total = tops.last().copied().unwrap_or(0.0);
    let band_top = (scroll - focus).max(0.0);
    let band_bottom = (scroll + view_h - focus).clamp(band_top, total);
    let mut start = len;
    let mut end = 0usize;
    for ix in 0..len {
        let height = tops[ix + 1] - tops[ix];
        if height <= 0.0 {
            continue;
        }
        if tops[ix + 1] > band_top && tops[ix] < band_bottom {
            start = start.min(ix);
            end = end.max(ix + 1);
        }
    }
    if end <= start {
        return (0, 0);
    }
    (start, end)
}

/// 一行该有多亮:上下边缘渐隐 × (当前行全亮 / 其余压暗)。
///
/// 边缘带里的字是直接淡出画面的,不是被切一刀 —— 切口的硬边在一栏滚动的歌词上
/// 比在静止列表上难看得多。
pub fn row_alpha(
    top: f32,
    height: f32,
    scroll: f32,
    view_h: f32,
    focus: f32,
    active: bool,
    manual: bool,
) -> f32 {
    let center = focus + top - scroll + height / 2.0;
    let above = center / (view_h * FADE_TOP);
    let below = (view_h - center) / (view_h * FADE_BOTTOM);
    let fade = above.min(below).clamp(0.0, 1.0);
    let base = if active {
        1.0
    } else if manual {
        INACTIVE_MANUAL
    } else {
        INACTIVE
    };
    (base * fade).clamp(0.0, 1.0)
}

/// 当前行按「已经唱到哪儿」切成两段:返回整行文本与**已唱的字节数**。
///
/// 拼的是 `words` 自己的文本,不按字符数去切 `line.text` —— 上游的分词粒度不一定是
/// 汉字,拿下标硬切会把一个词组劈成两半。切点也就据此算:字节数天然落在字符边界上,
/// 交给 `StyledText::with_highlights` 正好是它要的那个数。
///
/// 没有逐字轴时整行算已唱:界面退化成「当前行整行亮」,而不是当前行整行暗。
/// 时间轴与文本对不上(一个字都拼不出来)时也整行亮 —— 宁可亮过头,也不要一行空白。
pub fn karaoke(line: &LyricLine, active_word: Option<usize>) -> (String, usize) {
    if line.words.is_empty() {
        let len = line.text.len();
        return (line.text.clone(), len);
    }
    let mut text = String::with_capacity(line.text.len());
    let mut sung = 0usize;
    for (ix, word) in line.words.iter().enumerate() {
        text.push_str(&word.text);
        if active_word.is_some_and(|at| ix <= at) {
            sung = text.len();
        }
    }
    if text.is_empty() {
        let len = line.text.len();
        return (line.text.clone(), len);
    }
    (text, sung)
}

/// 正在唱的那一字比同行其余字大多少像素。只加一档:一行里只有一个字在长,
/// 大过了头整行会被挤得左右抖。
pub const WORD_GAIN: f32 = 4.0;
/// 一档增量流完所用的最短时间(秒)。说唱里半个字一闪,再快就只剩闪烁了。
pub const WORD_LIFE_MIN: f32 = 0.12;
/// 一档增量流完所用的最长时间(秒)。长音不该拿一整句去涨,过了这一格就算顶格。
pub const WORD_LIFE_MAX: f32 = 0.6;
/// 正在唱那一字起唱时已有的亮度。留个底:从全暗涨上去,头几帧看不出有新字开口,
/// 而它同时正在长 —— 两件事对不上,动画就散了。
pub const WORD_GLOW_FROM: f32 = 0.35;

/// 把可能来自坏时钟的数收拾进 0~1。NaN 一律当作「还没开始」,不许把动画甩出范围。
fn unit(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// 一个字把那一档接过来该用多久:取它实际被唱时长的一半,再钳在一上下限里。
///
/// 以前这是一个写死的常数(0.18 秒),于是每个字都是「啪一下涨满、然后死住」——
/// 实测约三分之二的帧里字号一点也没变。跟字长才能做到匀速接力:眼睛看到的一直是
/// 「在长」,而不是一下一下的脉冲。
///
/// 只取一半是为了让峰值落在字正中间:交接跨在两个字界两侧,各占一半 ——
/// 既不提前(那个字还没出口),也不拖后(眼睛已经看到下一个字了)。取满整段的话,
/// 正在唱那一字只在自己后半段才大起来,整条质量始终追在歌声后面一格,看着就是「慢半拍」。
fn word_life(held: f32) -> f32 {
    (held.max(0.0) * 0.5).clamp(WORD_LIFE_MIN, WORD_LIFE_MAX)
}

/// 正在唱那一字的寿命尽头,也就是它该把档交出去的那一刻:下一个字的起唱时刻。
/// 行末那个字没有下一个字,拿 `ends_at` 顶上;连 `ends_at` 也没有(最后一行)就只
/// 给它一个上限,不猜这首歌什么时候完。
fn word_hand(line: &LyricLine, at: usize, ends_at: Option<f64>) -> f64 {
    let start = line.words[at].time;
    line.words
        .get(at + 1)
        .map(|next| next.time)
        .or(ends_at)
        .unwrap_or(start + WORD_LIFE_MAX as f64)
}

/// 一档增量在本字身上走到哪儿了:0 刚起唱,1 已经整档接到手上。字号只由它派生。
///
/// 字号与亮度共用一条进度派生出来的两个数,它们是同一件事的两面 ——
/// 「这个字正在被唱出来」。交接处不留缝:本字的寿命尽头就是下一个字的起唱时刻。
pub fn word_progress(
    line: &LyricLine,
    active: Option<usize>,
    position: f64,
    ends_at: Option<f64>,
) -> f32 {
    let Some(at) = active else {
        return 0.0;
    };
    let Some(word) = line.words.get(at) else {
        return 0.0;
    };
    // 两次取时钟可能差出几微秒,`age` 因此会是极小的负数,`unit` 那一头按 0 吃。
    let age = (position - word.time) as f32;
    let held = (word_hand(line, at, ends_at) - word.time) as f32;
    unit(age / word_life(held))
}

/// 正在唱那一字被填到几分亮:走的是它整段被唱的时长,**不钳速度**。
///
/// 字号那一头钳了上限,长音涨完就停住;亮度这一头不钳,长音也就一路在亮 ——
/// 一行里始终有一处在动,「流动感」是靠这个而不是靠尺寸撑出来的。
pub fn word_fill(
    line: &LyricLine,
    active: Option<usize>,
    position: f64,
    ends_at: Option<f64>,
) -> f32 {
    let Some(at) = active else {
        return 0.0;
    };
    let Some(word) = line.words.get(at) else {
        return 0.0;
    };
    let held = (word_hand(line, at, ends_at) - word.time) as f32;
    if held <= 0.0 {
        // 两个字挤在同一时刻:没有过程可走,直接给到位。
        return 1.0;
    }
    unit((position - word.time) as f32 / held)
}

/// 填色进度换算成亮度系数:起唱先给个底,再一路涨到整亮。
pub fn word_lighten(fill: f32) -> f32 {
    WORD_GLOW_FROM + (1.0 - WORD_GLOW_FROM) * unit(fill)
}

/// 两个颜色的线性插值。gpui 不替我们混色,而逐字填色得在暗与亮之间连续地走。
/// 这里两端是同一主题里的暗色与亮色,色相差得不远,直插不会绕出怪色。
pub fn mix(from: Hsla, to: Hsla, t: f32) -> Hsla {
    let t = unit(t);
    let lerp = |a: f32, b: f32| a + (b - a) * t;
    Hsla {
        h: lerp(from.h, to.h),
        s: lerp(from.s, to.s),
        l: lerp(from.l, to.l),
        a: lerp(from.a, to.a),
    }
}

/// 一行里连续同字号同亮度的那一截词。视图一段一个 inline `div`,各带自己的 `size`。
/// 不带 `Copy`:`Range` 只能 `Clone`。
#[derive(Debug, Clone, PartialEq)]
pub struct Run {
    /// 段在文本里的字节区间,恒落在字符边界上。
    pub range: Range<usize>,
    /// 这一段的字号:基础值,或叠上 [`emphasis`] 给某一字的那一档增量。
    pub size: f32,
    /// 唱过了没有:唱过的染亮色,还没唱到的留暗色。
    pub lit: bool,
    /// 正在唱那一字才有的填色进度:0 是刚开口,1 是该让位了。`None` 是普通段,
    /// 照 `lit` 整亮或整暗。以前这个字也是一开口就整档刷亮 —— 一行里同时有
    /// 两件事在跳,眼睛只看得见跳,看不见流。
    pub glow: Option<f32>,
}

/// 把一个可能落在字符中间的下标往前挪到最近的边界:`&text[a..b]` 切在 UTF-8 中间是直接 panic。
/// 0 恒是边界,所以这个循环一定会停。
fn boundary(text: &str, at: usize) -> usize {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// 正在唱的那一字在 [`karaoke`] 拼出来的文本里占哪几个字节。
///
/// 走的是 `words` 自己的文本而不是 `line.text` 的下标:上游的分词粒度不一定是汉字,
/// 两者的字节偏移并不保证相等。没有逐字轴、还没开口、或那一字是空串,都给 None。
pub fn focus_span(line: &LyricLine, active: Option<usize>) -> Option<Range<usize>> {
    let at = active?;
    let mut start = 0usize;
    for (ix, word) in line.words.iter().enumerate() {
        let end = start + word.text.len();
        if ix == at {
            // 空串的字撑不出一段可看的文本,交给调用方退化成「只按颜色切」。
            return (end > start).then_some(start..end);
        }
        start = end;
    }
    None
}

/// 上一字自己最高能涨到哪儿:时长够就顶格,不够就从够着的地方退。
/// 说唱里一个字只唱 0.05 秒,它那一档本来就不该满;硬要满就会先「啪」地补一下。
fn word_peak(held: f64) -> f32 {
    let held = held.max(0.0) as f32;
    WORD_GAIN * (held / word_life(held)).min(1.0)
}

/// 当前行里正在「涨」与正在「退」的那一两个词:字节区间 + 此刻该叠上去的字号增量。
///
/// 这是一条**匀速接力**的三角波,不是「涨满就死住」的脉冲:上一字让出多少,本字就拿走多少,
/// 两者相加恒是一档 —— 那一档的尺寸从不在同一帧里凭空消失,也不会在顶格上干等。
/// 交接在本字的前半段走完,所以本字被唱到的大部分时间里它正是最大的那一个。
/// 逐字轴只给起点(每个字那个 `time` 是绝对秒数),所以上一个字唱到哪儿结束的,取的就是
/// 这一个字的起点 —— 于是涨与退共用同一个进度。上一字的顶格高度按它自己占的时长算:
/// 字太短、够不着顶也不是 bug,退回去时从够着的地方退,不会先「啪」地补一下。
///
/// 没有逐字轴、还没开口、下标越界、字自身是空串,都给空表 —— 视图退化成「只按颜色切」。
/// 增量小到看不出(0.01px)的段直接不进:留着一个字号相同的段只是多包一层 div。
///
/// `ends_at` 是下一行的起点,只用来处理行末那个字:它没有下一个字来接手,而换行之后
/// 整行退出逐字排版,不自己退回去就会在换行那一帧从顶格直落基础字号。
pub fn emphasis(
    line: &LyricLine,
    active: Option<usize>,
    position: f64,
    ends_at: Option<f64>,
) -> Vec<(Range<usize>, f32)> {
    let Some(at) = active else {
        return Vec::new();
    };
    let Some(word) = line.words.get(at) else {
        return Vec::new();
    };
    let u = word_progress(line, active, position, ends_at);
    let mut marks: Vec<(Range<usize>, f32)> = Vec::new();
    if let Some(span) = focus_span(line, Some(at)) {
        let mut grow = WORD_GAIN * u;
        // 行末那一字没人接手,还得赶在这一行结束前退干净:剩下的时长不够一段接力时就开始收,
        // 退到 0 那一刻正好是换行 —— 屏幕上只是这一行淡下去,没有尺寸突变。
        if let (Some(end), true) = (ends_at, at + 1 == line.words.len()) {
            let left = (end - position) as f32;
            grow = grow.min(WORD_GAIN * unit(left / word_life((end - word.time) as f32)));
        }
        marks.push((span, grow));
    }
    if let Some(prev) = at.checked_sub(1).and_then(|ix| line.words.get(ix)) {
        let back = word_peak(word.time - prev.time) * (1.0 - u);
        if let Some(span) = focus_span(line, Some(at - 1)) {
            marks.push((span, back));
        }
    }
    marks.retain(|(_, gain)| *gain > 0.01);
    marks
}

/// 当前行该拆成几段来画。
///
/// 拆段是因为 gpui 的 `HighlightStyle` 只有颜色、字重、斜体、底色,**没有 `font_size`**,
/// 一个文本块内部改不了单个字的大小。切点只取「已唱点」、[`emphasis`] 给的段界与
/// `fill` 那一字的头尾,其余地方不切 —— 一行通常三到四段,元素层数少一层,重排也少一处。
///
/// `marks` 是空表(没有逐字轴、还没开口、那一字是空串)时退成「已唱 / 未唱」两段。
/// `fill` 是正在唱那一字的字节区间加它该填到几分亮;不传就没人被单独涂色。
pub fn focus_runs(
    text: &str,
    sung: usize,
    marks: &[(Range<usize>, f32)],
    fill: Option<(Range<usize>, f32)>,
    base: f32,
) -> Vec<Run> {
    let len = text.len();
    let sung = boundary(text, sung);
    // 先把记号收拾成「必定落在字符边界上、必定在已唱区间之内」的样子。下标可能来自
    // 另一首(换歌的那一两帧,时钟还留着上一句的句号),所以先挪到边界再钳。
    let marks: Vec<(usize, usize, f32)> = marks
        .iter()
        .filter(|(_, gain)| gain.is_finite() && *gain > 0.0)
        .map(|(span, gain)| {
            let head = boundary(text, span.start).min(sung);
            (head, boundary(text, span.end).clamp(head, sung), *gain)
        })
        .filter(|(head, tail, _)| tail > head)
        .collect();
    // 填色那一段不能钳到已唱区间里:它的意义就是「这一个字正在被填」,得整段单独成段。
    let fill = fill.and_then(|(span, value)| {
        let head = boundary(text, span.start);
        let tail = boundary(text, span.end).max(head);
        (tail > head).then_some((head, tail, unit(value)))
    });
    // 切点:行首、已唱点、行尾,再上每一段的头与尾。
    let mut cuts: Vec<usize> = vec![0, sung, len];
    cuts.extend(marks.iter().flat_map(|(head, tail, _)| [*head, *tail]));
    cuts.extend(fill.map(|(head, tail, _)| [head, tail]).unwrap_or_default());
    cuts.sort_unstable();
    cuts.dedup();
    let mut runs: Vec<Run> = Vec::new();
    // 逐段量字号;没被任何一段覆盖的地方就是基础值。相邻同规格的再并上去,
    // 于是空表那一支正好合成两段。
    for pair in cuts.windows(2) {
        let (from, to) = (pair[0], pair[1]);
        let gain = marks
            .iter()
            .filter(|(head, tail, _)| *head <= from && to <= *tail)
            .fold(0.0f32, |acc, &(_, _, each)| f32::max(acc, each));
        let glow = fill
            .filter(|(head, tail, _)| *head <= from && to <= *tail)
            .map(|(_, _, value)| value);
        let (size, lit) = (base + gain, from < sung);
        match runs.last_mut() {
            Some(last) if last.size == size && last.lit == lit && last.glow == glow => {
                last.range.end = to;
            }
            _ => runs.push(Run {
                range: from..to,
                size,
                lit,
                glow,
            }),
        }
    }
    runs
}

/// 桌面歌词那一横条要画的东西。
///
/// 它做成纯函数的返回值而不是视图字段,是为了能离线钉住:「没词时顶歌名」这种退路,
/// 真机上得先凑出一首不带时间轴的歌才看得见,而拼错一次就是一块飘在桌上的空白。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Strip {
    /// 主行文本。有逐字轴时是 `words` 拼出来的那一份。
    pub main: String,
    /// `main` 里已经唱掉的字节数。也是 [`karaoke`] 的切点。
    pub sung: usize,
    /// 副行:译文或拼音。没有就整个不占行。
    pub sub: Option<String>,
    /// 屏幕上有没有一首真歌。假的时候整条淡下去,只当个水印。
    pub live: bool,
}

/// 桌面歌词那一横条该写什么。
///
/// 有词就按逐字轴切当前行;没词(这首不带时间轴、或还没唱到第一句)就拿歌名顶上去 ——
/// 桌面上飘着一块什么都没有的透片区,只会让人以为程序挂在那里了。
/// 切法与播放页共用 [`karaoke`],同一句在两块屏幕上才会切在同一个字上。
pub fn strip_text(
    lines: &[LyricLine],
    active: Option<usize>,
    word: Option<usize>,
    title: &str,
    artists: &str,
) -> Strip {
    if let Some(line) = active.and_then(|ix| lines.get(ix))
        && !line.text.trim().is_empty()
    {
        let (main, sung) = karaoke(line, word);
        return Strip {
            main,
            sung,
            sub: second_line(line),
            live: true,
        };
    }
    Strip {
        main: title.to_string(),
        // 顶上去的歌名没有逐字轴,整句算已唱:一句被剖成两色的标题只会让人以为是渲染坏了。
        sung: title.len(),
        sub: Some(artists.to_string()).filter(|s| !s.trim().is_empty()),
        live: true,
    }
}

/// 桌面歌词字号档位的下限。顶到 [`Rhythm::scaled`] 的 2.5 时两行字加内边距仍然装得下
/// 那块固定窗口,下限卡在 0.5 是因为再小就只剩一排像素,读不出内容。
pub const SCALE_MIN: f32 = 0.5;
/// 上限。与 [`Rhythm::scaled`] 钳的同一个数 —— 两处各钳一套,早晚会对不上。
pub const SCALE_MAX: f32 = 2.5;
/// 一颗 ＋/－ 按多少。十档走完一整程,手感上三下就能从「指甲盖」到「横幅」。
pub const SCALE_STEP: f32 = 0.1;

/// 拧一档字号。先钳回区间再谈加减:文件里存进来的数什么都可能是。
/// 结果抹到小数点后一位,不然连加十次 0.1 会漂成 1.40000001 这种东西。
pub fn bump_scale(current: f32, up: bool) -> f32 {
    let now = if current.is_finite() {
        current.clamp(SCALE_MIN, SCALE_MAX)
    } else {
        1.0
    };
    let next = if up {
        now + SCALE_STEP
    } else {
        now - SCALE_STEP
    };
    (next.clamp(SCALE_MIN, SCALE_MAX) * 10.).round() / 10.
}
