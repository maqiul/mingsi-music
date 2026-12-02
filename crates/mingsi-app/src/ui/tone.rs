//! 提示色调与文案格式化:把级别归成三档色,把数据拼成人能读的一句话。
//!
//! 这里全是纯函数——不碰 `Shell`,不碰 gpui,所以每个都能离线断言。角标颜色、
//! 时长显示、权限措辞这类「看一眼就知道对不对」的规则集中放在这儿,免得散在各页面里。

use gpui::Hsla;
use gpui_widgets::{TagColor, ToastItem, theme};
use mingsi_proto::types::{Access, Track};

use crate::events::{NoticeLevel, Playing};
use crate::state::{Notice, Tab, ViewState};

/// 界面只分三档配色,插件爱写 error/E/error 都归到这儿。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Info,
    Warning,
    Danger,
}

/// 提示级别 → 档位。错误绝不能被画成一条 info。
pub fn tone_of(level: NoticeLevel) -> Tone {
    match level {
        NoticeLevel::Info => Tone::Info,
        NoticeLevel::Warn => Tone::Warning,
        NoticeLevel::Error => Tone::Danger,
    }
}

/// 档位取色(前景)。三档必须互不相同,否则用户分不出严重度。
pub fn tone_color(tone: Tone) -> Hsla {
    match tone {
        Tone::Info => theme::text_secondary(),
        Tone::Warning => theme::warning(),
        Tone::Danger => theme::danger(),
    }
}

/// 提示条的底色。与前景同族,才看得出「这一条是同一个意思」。
pub fn tone_bg(tone: Tone) -> Hsla {
    match tone {
        Tone::Info => theme::info_bg(),
        Tone::Warning => theme::warning_bg(),
        Tone::Danger => theme::danger_bg(),
    }
}

/// 弱文字的统一入口。控件库最淡的那档 `text_quaternary` 在浅底上几乎看不见,
/// 而界面里这些字(分组小标、计数、时长、表头)都是要被人读的,所以走三级灰。
pub(super) fn muted_text() -> Hsla {
    theme::text_tertiary()
}

/// 一条提示 → 一个 toast。控件只给了三个构造后的方法,映射收在一处便于断言。
pub fn toast_for(level: NoticeLevel, message: &str) -> ToastItem {
    let item = ToastItem::new(message.to_string());
    match tone_of(level) {
        Tone::Info => item,
        Tone::Warning => item.warning(),
        Tone::Danger => item.danger(),
    }
}

/// 一条提示 → 一个 toast。显示与计时都交给 `ToastHost`,宿主只把内容递过去。
/// 级别到档位的映射收在一处,单测里能逐条钉住。
pub fn toast_items(notices: &[Notice]) -> Vec<ToastItem> {
    notices
        .iter()
        .map(|n| toast_for(n.level, &n.message))
        .collect()
}

/// 艺人行:多个艺人用 ` / ` 连,与曲库里的写法一致;一个都没有时别留空白。
pub fn artists_line(track: &Track) -> String {
    let names: Vec<&str> = track.artists.iter().map(|a| a.name.as_str()).collect();
    if names.is_empty() {
        return "未知艺人".to_string();
    }
    names.join(" / ")
}

/// 时长标签;没有时长就说「未知」,不假报 0:00。
pub fn duration_label(track: &Track) -> String {
    match track.duration_seconds {
        Some(secs) if secs.is_finite() && secs > 0.0 => ViewState::clock(secs),
        _ => "未知".to_string(),
    }
}

/// 专辑行。没有专辑就只留一个破折号 —— 拿「未知专辑」填位会把整列刷成同一个词,
/// 反倒像是数据坏了。
pub fn album_line(track: &Track) -> String {
    track
        .album
        .as_ref()
        .map(|a| a.title.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "—".to_string())
}

/// 序号。统一补到两位,列表长到三位数时再自然展开 —— 对齐靠等宽字体,
/// 不靠补零,所以这里只管「别看成一列 1、2、3 的乱序」。
pub fn index_label(ix: usize) -> String {
    let n = ix + 1;
    if n < 10 {
        format!("0{n}")
    } else {
        n.to_string()
    }
}

// -- 相对时间的档位。拿两个绝对毫秒做一次减法,不解析、不引日历。 --
const MIN: i64 = 60_000;
const HOUR: i64 = 60 * MIN;
const DAY: i64 = 24 * HOUR;
/// 一个月按 30 天、一年按 12 个月算。这一行字要说的是数量级,拿平均长度就够,
/// 为它去算闰月闰年是把一个灰字副行当主操作使。
const MONTH: i64 = 30 * DAY;
const YEAR: i64 = 12 * MONTH;

/// 相对时间。它只回答数量级:一屏二十行都在说「3 分钟前」,比二十个
/// `14:32` 好读,而准点数要把时区与日历拖进来 —— 为一列灰字不值。
/// 时间戳在未来(系统时钟往回走过)也算「刚刚」:宁可说得新,不说一个负数。
pub fn played_label(played_at: i64, now: i64) -> String {
    let span = now - played_at;
    if span < MIN {
        return "刚刚".to_string();
    }
    if span < HOUR {
        return format!("{} 分钟前", span / MIN);
    }
    if span < DAY {
        return format!("{} 小时前", span / HOUR);
    }
    if span < MONTH {
        return format!("{} 天前", span / DAY);
    }
    if span < YEAR {
        return format!("{} 个月前", span / MONTH);
    }
    format!("{} 年前", span / YEAR)
}

/// 来源角标上的一个字。音源 id 是英文,取首字母大写;空串也得有个东西顶着。
pub fn source_badge(source: &str) -> String {
    source
        .trim()
        .chars()
        .next()
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_else(|| "?".to_string())
}

/// 页头那行英文小标签。中文标题看形状就能认出是哪页,这一行是给扫读用的锚点。
pub fn eyebrow(tab: Tab) -> &'static str {
    match tab {
        Tab::Search => "SEARCH",
        Tab::Discover => "DISCOVER",
        Tab::Playlists => "PLAYLISTS",
        Tab::Favorites => "LIBRARY",
        Tab::History => "RECENT",
    }
}

/// 把字拉开成 eyebrow 那种字距。gpui 的 `TextStyle` 没有 letter-spacing,所以只能在
/// 字符之间垫空格;词与词之间多垫一个,才读得出那是两个词而不是一个长词。
pub fn spaced(text: &str) -> String {
    text.to_uppercase()
        .split_whitespace()
        .map(|word| {
            word.chars()
                .flat_map(|c| [' ', c])
                .skip(1)
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("  ")
}

/// 权限角标的人话。
pub fn access_label(access: Access) -> &'static str {
    match access {
        Access::Full => "完整",
        Access::Preview => "试听",
        _ => "未知",
    }
}

/// 在播曲目的音质角标。试听与完整必须一眼分开——那是「为什么只播了 30 秒」的答案。
pub fn quality_badge(playing: &Playing) -> (String, TagColor) {
    let access = access_label(playing.access);
    let color = match playing.access {
        Access::Preview => TagColor::Warning,
        Access::Full => TagColor::Default,
        _ => TagColor::Orange,
    };
    let quality = playing.quality.trim();
    if quality.is_empty() {
        return (access.to_string(), color);
    }
    (format!("{quality} · {access}"), color)
}
