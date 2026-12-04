//! 歌词排版的纯函数们:行槽高度、连续滚动、边缘渐隐、逐字分段、以及手动翻阅的恢复。
//!
//! 这里没有一样东西碰界面:全是「给它歌词 + 一个秒数,它还你该画哪几行、各在哪儿、
//! 多亮、多大」。于是滚动是否连续、尾句会不会自己飘走、用户翻开的歌词几秒后交还给
//! 播放时钟,这些最容易在真机上出问题的规矩,全部能离线钉住。
//!
//! **槽高与字号解耦**是这一套的地基:行的高度只由「有没有副行」决定,字号在槽内变。
//! 一旦让字号决定槽高,累计偏移就得靠文本测量,而 gpui 不向外提供测字接口
//! (`TextSystem::layout_line` 要自己拼 `FontRun`,不值得为排版背上它)。参考稿同样是
//! 每行固定 48 + 每条副行 26,所以长句不会把后面的行推着抖。

use std::ops::Range;
use std::time::{Duration, Instant};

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

/// 当前行内的播放进度 0~1。下一行的时间就是当前行的结束时间。
/// 最后一行、或时间轴非递增(坏数据)时给 0:让尾句停在焦点线上,
/// 而不是在结尾的长静音里慢慢飘出画面。
pub fn line_fraction(lines: &[LyricLine], active: usize, position: f64) -> f32 {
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
    (((position - start) / span) as f32).clamp(0.0, 1.0)
}

/// 跟着播放走到哪儿了:把歌词条往上推多少像素。行 i 的屏幕位置就是
/// `focus_line(view_h) + tops[i] - scroll`,所以这里只管推进,不管焦点在哪。
///
/// 在当前行与下一行之间按 `frac` 插值,所以句子是一路滑过去的,而不是每跳到下一行
/// 猛地位移一次 —— 引擎 500ms 才回一条位置,不插值的话屏幕就是半秒一抽。
/// 还没开口(`active` 是 None)时返回 0,第一行正好落在焦点线上。
pub fn follow_scroll(tops: &[f32], active: Option<usize>, frac: f32) -> f32 {
    let Some(a) = active else {
        return 0.0;
    };
    // `tops` 恒比行数长一,所以这两处越界只在畸形输入下发生。
    let here = tops.get(a).copied().unwrap_or(0.0);
    let next = tops.get(a + 1).copied().unwrap_or(here);
    here + (next - here) * frac.clamp(0.0, 1.0)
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
const WORD_GAIN: f32 = 4.0;

/// 一行里连续同字号同亮度的那一截词。视图一段一个 inline `div`,各带自己的 `size`。
/// 不带 `Copy`:`Range` 只能 `Clone`。
#[derive(Debug, Clone, PartialEq)]
pub struct Run {
    /// 段在文本里的字节区间,恒落在字符边界上。
    pub range: Range<usize>,
    /// 这一段的字号,只有正在唱那一段加过一档。
    pub size: f32,
    /// 唱过了没有:唱过的染亮色,还没唱到的留暗色。
    pub lit: bool,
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

/// 当前行该拆成几段来画。
///
/// 拆段是因为 gpui 的 `HighlightStyle` 只有颜色、字重、斜体、底色,**没有 `font_size`**,
/// 一个文本块内部改不了单个字的大小。拆到段而不是拆到字:除在唱那一段其余都是基础字号,
/// 一行通常就三段(已唱 / 在唱 / 未唱),元素层数少一层,重排也少一处。
///
/// `focus` 是 None(没有逐字轴、还没开口、那一字是空串)时退成「已唱 / 未唱」两段。
pub fn focus_runs(text: &str, sung: usize, focus: Option<Range<usize>>, base: f32) -> Vec<Run> {
    let len = text.len();
    let sung = boundary(text, sung);
    // 两个切点:在唱那一字的头与尾。下标可能来自另一句(换歌的那一两帧,时钟还留着
    // 上一首的句号),所以一律钳到「已唱」以内。
    let (head, tail) = match focus {
        Some(span) => {
            let head = boundary(text, span.start).min(sung);
            (head, boundary(text, span.end).clamp(head, sung))
        }
        None => (sung, sung),
    };
    let mut runs: Vec<Run> = Vec::new();
    let mut from = 0usize;
    // 按止点依次排开;空段不进,相邻同规格的并进上一段,于是 None 那一支正好合成两段。
    for (to, size, lit) in [
        (head, base, true),
        (tail, base + WORD_GAIN, true),
        (sung, base, true),
        (len, base, false),
    ] {
        if to == from {
            continue;
        }
        match runs.last_mut() {
            Some(last) if last.size == size && last.lit == lit => last.range.end = to,
            _ => runs.push(Run {
                range: from..to,
                size,
                lit,
            }),
        }
        from = to;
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
