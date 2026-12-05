//! 图标:24x24 视格里的描边图形,数据取自 Lucide。
//!
//! 为什么不自己画:一套图标认得出认不出,靠的是统一 —— 同一个视格、同一根笔画粗细、
//! 同一个圆头圆角。手绘时这些全凭自觉,画到第十枚就各自跑偏;抄 Lucide 的原文,一致性是
//! 现成的,换图标也只是换一行字符串。每个变体存的就是该图标在 lucide.dev 上返回的元素,
//! 一字未改;只有 `<svg>` 外壳不带,那上面的视格与描边约定是整套共用的,在渲染处钉死。
//!
//! 渲染走 `PathBuilder` 的描边样式:圆头 + 圆角,对应 SVG 的 `stroke-linecap/linejoin`。
//! 描边轮廓算完再按 non-zero 填充,所以笔画互相重叠、自交都不会打出空洞 —— 这一点跟旧的
//! 画法正相反:那边为了填色,「线身 + 箭头」必须手工并成一个多边形,这边照抄就行。
//! 圆头还兜得住退化线段,于是 `M3 5h.01` 能渲染成一个圆点,列表图标那几个点就是这么画的。

use std::sync::LazyLock;

use gpui::{
    FillOptions, FillRule, Hsla, IntoElement, LineCap, LineJoin, PathBuilder, PathStyle, Pixels,
    Point, StrokeOptions, Styled, canvas, point, px,
};

use crate::state::Tab;

/// 已实现的图标。名字说的是界面上的用途,不是图形本身 ——
/// `Queue` 与 `List` 是两种列表,`Prev`/`Next` 用的是快进快退那对图形。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Glyph {
    Play,
    Pause,
    Prev,
    Next,
    Search,
    Compass,
    Refresh,
    Import,
    Sun,
    Moon,
    Settings,
    List,
    Queue,
    Lyric,
    Heart,
    Plus,
    Shuffle,
    Repeat,
    RepeatOne,
    ListOrdered,
    ListPlus,
    ListX,
    Pencil,
    History,
    User,
    ChevronDown,
    ChevronLeft,
    Trash,
    WinMin,
    WinMax,
    WinRestore,
    WinClose,
}

/// 全集。顺序必须与上面声明的顺序一致:描边缓存按下标存放,错一位就会画成别人的图形,
/// 漏一个就会画成空白。两条都有单测钉住。
const ALL_GLYPHS: [Glyph; 32] = [
    Glyph::Play,
    Glyph::Pause,
    Glyph::Prev,
    Glyph::Next,
    Glyph::Search,
    Glyph::Compass,
    Glyph::Refresh,
    Glyph::Import,
    Glyph::Sun,
    Glyph::Moon,
    Glyph::Settings,
    Glyph::List,
    Glyph::Queue,
    Glyph::Lyric,
    Glyph::Heart,
    Glyph::Plus,
    Glyph::Shuffle,
    Glyph::Repeat,
    Glyph::RepeatOne,
    Glyph::ListOrdered,
    Glyph::ListPlus,
    Glyph::ListX,
    Glyph::Pencil,
    Glyph::History,
    Glyph::User,
    Glyph::ChevronDown,
    Glyph::ChevronLeft,
    Glyph::Trash,
    Glyph::WinMin,
    Glyph::WinMax,
    Glyph::WinRestore,
    Glyph::WinClose,
];

impl Glyph {
    /// 全集,供单测遍历。新增变体忘了登记就会在这里漏测。
    #[cfg(test)]
    pub const ALL: [Glyph; ALL_GLYPHS.len()] = ALL_GLYPHS;

    /// 图标原文,抄自 `lucide.dev/api/icons/<名字>` 返回的 SVG 内部。
    /// 属性名保持 Lucide 的写法,所以这里存的是元素本身而不是重画一遍的几何。
    fn svg(self) -> &'static str {
        match self {
            Glyph::Play => {
                r#"<path d="M5 5a2 2 0 0 1 3.008-1.728l11.997 6.998a2 2 0 0 1 .003 3.458l-12 7A2 2 0 0 1 5 19z"/>"#
            }
            Glyph::Pause => {
                r#"<rect x="14" y="3" width="5" height="18" rx="1"/><rect x="5" y="3" width="5" height="18" rx="1"/>"#
            }
            Glyph::Prev => {
                r#"<path d="M17.971 4.285A2 2 0 0 1 21 6v12a2 2 0 0 1-3.029 1.715l-9.997-5.998a2 2 0 0 1-.003-3.432z"/><path d="M3 20V4"/>"#
            }
            Glyph::Next => {
                r#"<path d="M21 4v16"/><path d="M6.029 4.285A2 2 0 0 0 3 6v12a2 2 0 0 0 3.029 1.715l9.997-5.998a2 2 0 0 0 .003-3.432z"/>"#
            }
            Glyph::Search => r#"<path d="m21 21-4.34-4.34"/><circle cx="11" cy="11" r="8"/>"#,
            // 罗盘:一个圆盘面加一根指针。发现页那一栏栏目就是「拿着指针去翻」的意思。
            Glyph::Compass => {
                r#"<circle cx="12" cy="12" r="10"/><polygon points="16.24 7.76 14.12 14.12 7.76 16.24 9.88 9.88 16.24 7.76"/>"#
            }
            Glyph::Refresh => {
                r#"<path d="M3 12a9 9 0 0 1 9-9 9.75 9.75 0 0 1 6.74 2.74L21 8"/><path d="M21 3v5h-5"/><path d="M21 12a9 9 0 0 1-9 9 9.75 9.75 0 0 1-6.74-2.74L3 16"/><path d="M8 16H3v5"/>"#
            }
            Glyph::Import => {
                r#"<path d="M12 15V3"/><path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><path d="m7 10 5 5 5-5"/>"#
            }
            // 太阳:一个圆心加八道光芒。光芒是四条正交 + 四条对角,每条只有一格长。
            Glyph::Sun => {
                r#"<circle cx="12" cy="12" r="4"/><path d="M12 2v2"/><path d="M12 20v2"/><path d="m4.93 4.93 1.41 1.41"/><path d="m17.66 17.66 1.41 1.41"/><path d="M2 12h2"/><path d="M20 12h2"/><path d="m6.34 17.66-1.41 1.41"/><path d="m19.07 4.93-1.41 1.41"/>"#
            }
            Glyph::Moon => {
                r#"<path d="M20.985 12.486a9 9 0 1 1-9.473-9.472c.405-.022.617.46.402.803a6 6 0 0 0 8.268 8.268c.344-.215.825-.004.803.401"/>"#
            }
            // lucide `settings`:一个齿轮盘面加一个圆心。齿轮的八个轮齿是一笔弧一笔弧接出来的,
            // 所以这一段比别的图标长得多 —— 原文一个字符都不能改,改了就会读出错的图形。
            Glyph::Settings => {
                r#"<path d="M9.671 4.136a2.34 2.34 0 0 1 4.659 0 2.34 2.34 0 0 0 3.319 1.915 2.34 2.34 0 0 1 2.33 4.033 2.34 2.34 0 0 0 0 3.831 2.34 2.34 0 0 1-2.33 4.033 2.34 2.34 0 0 0-3.319 1.915 2.34 2.34 0 0 1-4.659 0 2.34 2.34 0 0 0-3.32-1.915 2.34 2.34 0 0 1-2.33-4.033 2.34 2.34 0 0 0 0-3.831A2.34 2.34 0 0 1 6.35 6.051a2.34 2.34 0 0 0 3.319-1.915"/><circle cx="12" cy="12" r="3"/>"#
            }
            // 歌单:左三个点右三条线。点靠圆头从零长度线段画出来,见模块开头。
            Glyph::List => {
                r#"<path d="M3 5h.01"/><path d="M3 12h.01"/><path d="M3 19h.01"/><path d="M8 5h13"/><path d="M8 12h13"/><path d="M8 19h13"/>"#
            }
            // 播放队列:三条线 + 一个音符。和「歌单」的差别就在音符上 —— 这键念的是
            // 「正排着队要播的这些」,不是库里的一份歌单。
            Glyph::Queue => {
                r#"<path d="M16 5H3"/><path d="M11 12H3"/><path d="M11 19H3"/><path d="M21 16V5"/><circle cx="18" cy="16" r="3"/>"#
            }
            // 桌面歌词:一个音符。跟「队列」那枚区分得开 —— 那一枚右边是三根横线加一个
            // 音符,这一枚只有一根符杆两个圈,拿的是「词在响」而不是「排在队」。
            Glyph::Lyric => {
                r#"<path d="M9 18V5l12-2v13"/><circle cx="6" cy="18" r="3"/><circle cx="18" cy="16" r="3"/>"#
            }
            Glyph::Heart => {
                r#"<path d="M2 9.5a5.5 5.5 0 0 1 9.591-3.676.56.56 0 0 0 .818 0A5.49 5.49 0 0 1 22 9.5c0 2.29-1.5 4-3 5.5l-5.492 5.313a2 2 0 0 1-3 .019L5 15c-1.5-1.5-3-3.2-3-5.5"/>"#
            }
            Glyph::Plus => r#"<path d="M5 12h14"/><path d="M12 5v14"/>"#,
            Glyph::Shuffle => {
                r#"<path d="m18 14 4 4-4 4"/><path d="m18 2 4 4-4 4"/><path d="M2 18h1.973a4 4 0 0 0 3.3-1.7l5.454-8.6a4 4 0 0 1 3.3-1.7H22"/><path d="M2 6h1.972a4 4 0 0 1 3.6 2.2"/><path d="M22 18h-6.041a4 4 0 0 1-3.3-1.8l-.359-.45"/>"#
            }
            Glyph::Repeat => {
                r#"<path d="m17 2 4 4-4 4"/><path d="M3 11v-1a4 4 0 0 1 4-4h14"/><path d="m7 22-4-4 4-4"/><path d="M21 13v1a4 4 0 0 1-4 4H3"/>"#
            }
            // 单曲循环:回环箭头里夹一个「1」。跟列表循环只差那一笔,所以两颗键不能同时亮。
            Glyph::RepeatOne => {
                r#"<path d="m17 2 4 4-4 4"/><path d="M3 11v-1a4 4 0 0 1 4-4h14"/><path d="m7 22-4-4 4-4"/><path d="M21 13v1a4 4 0 0 1-4 4H3"/><path d="M11 10h1v4"/>"#
            }
            // 顺序播放:序号 1、2、3 加三条线。用「有编号的列表」表示按队列原样走一遍。
            Glyph::ListOrdered => {
                r#"<path d="M11 5h10"/><path d="M11 12h10"/><path d="M11 19h10"/><path d="M4 4h1v5"/><path d="M4 9h2"/><path d="M6.5 20H3.4c0-1 2.6-1.925 2.6-3.5a1.5 1.5 0 0 0-2.6-1.02"/>"#
            }
            // 加入歌单:三条线右边一个加号。跟「播放队列」那枚只差在加号与音符 ——
            // 一个存的是以后随时能翻出来听的名单,一个只是眼下排着队等播的。
            Glyph::ListPlus => {
                r#"<path d="M16 5H3"/><path d="M11 12H3"/><path d="M16 19H3"/><path d="M18 9v6"/><path d="M21 12h-6"/>"#
            }
            // 从歌单移出:同样的三条线,右边换成一个叉。
            Glyph::ListX => {
                r#"<path d="M16 5H3"/><path d="M11 12H3"/><path d="M16 19H3"/><path d="m15.5 9.5 5 5"/><path d="m20.5 9.5-5 5"/>"#
            }
            Glyph::Pencil => {
                r#"<path d="M21.174 6.812a1 1 0 0 0-3.986-3.987L3.842 16.174a2 2 0 0 0-.5.83l-1.321 4.352a.5.5 0 0 0 .623.622l4.353-1.32a2 2 0 0 0 .83-.497z"/><path d="m15 5 4 4"/>"#
            }
            // lucide `history`:一个逆时针回去的箭头 + 一根短时针。
            Glyph::History => {
                r#"<path d="M3 12a9 9 0 1 0 9-9 9.75 9.75 0 0 0-6.74 2.74L3 8"/><path d="M3 3v5h5"/><path d="M12 7v5l4 2"/>"#
            }
            Glyph::User => {
                r#"<path d="M19 21v-2a4 4 0 0 0-4-4H9a4 4 0 0 0-4 4v2"/><circle cx="12" cy="7" r="4"/>"#
            }
            Glyph::ChevronDown => r#"<path d="m6 9 6 6 6-6"/>"#,
            Glyph::ChevronLeft => r#"<path d="m15 18-6-6 6-6"/>"#,
            Glyph::Trash => {
                r#"<path d="M10 11v6"/><path d="M14 11v6"/><path d="M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6"/><path d="M3 6h18"/><path d="M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2"/>"#
            }
            Glyph::WinMin => r#"<path d="M5 12h14"/>"#,
            Glyph::WinMax => r#"<rect width="18" height="18" x="3" y="3" rx="2"/>"#,
            Glyph::WinRestore => {
                r#"<rect width="14" height="14" x="8" y="8" rx="2" ry="2"/><path d="M4 16c-1.1 0-2-.9-2-2V4c0-1.1.9-2 2-2h10c1.1 0 2 .9 2 2"/>"#
            }
            Glyph::WinClose => r#"<path d="M18 6 6 18"/><path d="m6 6 12 12"/>"#,
        }
    }
}

// -- 尺寸常量,单位都是「视格」(整幅 24x24)。 --
const VIEW: f32 = 24.0;
/// Lucide 整套图标共用的笔画粗细。跟着视格一起缩放,图标在任何尺寸上观感才一致。
const STROKE: f32 = 2.0;
/// 笔画下限,单位是像素。缩到窗口三键那么大时 2/24 不到一像素,再薄就被抗锯齿摊成
/// 一片灰影了,不如宁可稍微粗一点。
const STROKE_MIN: f32 = 1.0;

/// 一段描边。坐标一律已经换算成视格内的**绝对**值,渲染时再乘缩放。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Seg {
    /// 抬笔,起一条新子路径
    Move((f32, f32)),
    Line((f32, f32)),
    Quad {
        ctrl: (f32, f32),
        to: (f32, f32),
    },
    Cubic {
        c1: (f32, f32),
        c2: (f32, f32),
        to: (f32, f32),
    },
    /// 椭圆弧:`r` 是两轴半径,`rot` 是长轴旋转角(度)
    Arc {
        r: (f32, f32),
        rot: f32,
        large: bool,
        sweep: bool,
        to: (f32, f32),
    },
    /// 把当前子路径首尾连成环
    Close,
}

/// 一个图标的全部笔画。原文是常量,解析一次存下来:图标每帧都要重画,
/// 没道理反复去扫那些字符串。下标就是枚举的判别值,靠 `ALL_GLYPHS` 对齐。
static SEGMENTS: LazyLock<[Vec<Seg>; ALL_GLYPHS.len()]> = LazyLock::new(|| {
    std::array::from_fn(|index| {
        let kind = ALL_GLYPHS[index];
        parse_svg(kind.svg())
    })
});

pub(super) fn segs(kind: Glyph) -> &'static [Seg] {
    &SEGMENTS[kind as usize]
}

/// 画一个图标(描边)。盒子由调用方给宽高,内部按短边等比缩放,所以正圆按钮里不会变形。
pub fn glyph(kind: Glyph, size: f32, color: Hsla) -> impl IntoElement {
    draw(kind, size, color, false)
}

/// 同一个图标的**填实**版。只给「状态已经打开」的记号用:13px 上一圈空心红心,
/// 跟没点亮的灰心根本分不出差别,而实心一眼就顶出来。
pub fn glyph_solid(kind: Glyph, size: f32, color: Hsla) -> impl IntoElement {
    draw(kind, size, color, true)
}

/// 视格里的**坐标**换成屏幕坐标:缩放完还得补上盒子原点,不然整枚图标会画到窗口左上角。
pub(super) fn place(origin: Point<Pixels>, unit: f32, p: (f32, f32)) -> Point<Pixels> {
    point(origin.x + px(p.0 * unit), origin.y + px(p.1 * unit))
}

/// 视格里的**长度**换成屏幕长度:只缩放,绝不补原点。
/// 半径、控制点差这类量的是「多长」,起点在哪儿与它无关;一旦加上原点,16px 的图标就会
/// 拿着几百像素的半径去画弧,一笔甩满整屏。
pub(super) fn span(unit: f32, v: (f32, f32)) -> Point<Pixels> {
    point(px(v.0 * unit), px(v.1 * unit))
}

/// 两种长相共用同一套笔画与换算,只是在「描边 / 填实」上分叉。
/// 填实走 non-zero:同一枚图标的几段子路径常常套在一起,even-odd 会把重叠处挖空。
fn draw(kind: Glyph, size: f32, color: Hsla, solid: bool) -> impl IntoElement {
    canvas(
        |bounds, _, _| bounds,
        move |bounds, _, window, _| {
            let unit = bounds.size.width.as_f32().min(bounds.size.height.as_f32()) / VIEW;
            let origin = bounds.origin;
            let at = |p: (f32, f32)| place(origin, unit, p);
            let style = if solid {
                PathStyle::Fill(FillOptions {
                    fill_rule: FillRule::NonZero,
                })
            } else {
                PathStyle::Stroke(StrokeOptions {
                    line_width: (STROKE * unit).max(STROKE_MIN),
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    miter_limit: 4.0,
                })
            };
            let mut path = PathBuilder::default().with_style(style);
            for seg in segs(kind) {
                match *seg {
                    Seg::Move(p) => path.move_to(at(p)),
                    Seg::Line(p) => path.line_to(at(p)),
                    // `curve_to` 是「终点在前、控制点在后」,跟 SVG 的写法相反。
                    Seg::Quad { ctrl, to } => path.curve_to(at(to), at(ctrl)),
                    Seg::Cubic { c1, c2, to } => {
                        path.cubic_bezier_to(at(to), at(c1), at(c2));
                    }
                    // 半径走长度换算,终点走坐标换算,两者不能混;旋转角是度数,原样递过去。
                    Seg::Arc {
                        r,
                        rot,
                        large,
                        sweep,
                        to,
                    } => path.arc_to(span(unit, r), px(rot), large, sweep, at(to)),
                    Seg::Close => path.close(),
                }
            }
            if let Ok(built) = path.build() {
                window.paint_path(built, color);
            }
        },
    )
    .w(px(size))
    .h(px(size))
    .flex_shrink_0()
}

/// 导航项该配哪个图形。与 `Tab::label` 一样是纯映射,单测里能逐条钉住。
pub fn tab_glyph(tab: Tab) -> Glyph {
    match tab {
        Tab::Search => Glyph::Search,
        Tab::Discover => Glyph::Compass,
        Tab::Playlists => Glyph::List,
        Tab::Favorites => Glyph::Heart,
        Tab::History => Glyph::History,
    }
}

// -- 从这往下是够用的最小 SVG 读取器:只认 Lucide 实际用到的那些写法。 --

/// 一个元素:标签名 + 尖括号里属性那一段原文。
struct El<'a> {
    tag: &'a str,
    attrs: &'a str,
}

impl<'a> El<'a> {
    /// 取属性值。要求属性名前面不是字母或短横,否则 `stroke-width` 里的 `width`
    /// 会被当成矩形的宽读进来。
    fn attr(&self, key: &str) -> Option<&'a str> {
        let needle = format!(r#"{key}=""#);
        let mut rest = self.attrs;
        while let Some(at) = rest.find(&needle) {
            let body = &rest[at + needle.len()..];
            let named = rest[..at]
                .chars()
                .next_back()
                .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '-'));
            if named && let Some(end) = body.find('"') {
                return Some(&body[..end]);
            }
            rest = body;
        }
        None
    }

    fn num(&self, key: &str) -> Option<f32> {
        self.attr(key)?.trim().parse().ok()
    }
}

/// 拆出元素列表。`<svg>` 外壳和认不出的标签直接跳过 —— 外壳上只有整套共用的
/// 视格与描边约定,那些数字渲染处已经写死了。
fn elements(svg: &str) -> Vec<El<'_>> {
    let mut out = Vec::new();
    let mut rest = svg;
    while let Some(open) = rest.find('<') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('>') else { break };
        let inner = after[..close].trim();
        rest = &after[close + 1..];
        let end = inner
            .find(|c: char| c == '/' || c.is_ascii_whitespace())
            .unwrap_or(inner.len());
        let tag = &inner[..end];
        if matches!(
            tag,
            "path" | "rect" | "circle" | "line" | "polyline" | "polygon"
        ) {
            out.push(El {
                tag,
                attrs: &inner[end..],
            });
        }
    }
    out
}

/// 把一段图标原文读成笔画序列。
/// 不认识的元素直接跳过,所以这里不会 panic,也不会替抄错的属性编出图形。
pub(super) fn parse_svg(svg: &str) -> Vec<Seg> {
    let mut out = Vec::new();
    for el in elements(svg) {
        match el.tag {
            "path" => {
                if let Some(d) = el.attr("d") {
                    parse_path(d, &mut out);
                }
            }
            "rect" => {
                let (Some(x), Some(y), Some(w), Some(h)) =
                    (el.num("x"), el.num("y"), el.num("width"), el.num("height"))
                else {
                    continue;
                };
                // SVG 规定只写 rx 时圆角在两个方向上同值,并且都不能超过边长一半。
                let rx = el.num("rx").unwrap_or_default();
                let ry = el.num("ry").unwrap_or(rx);
                round_rect(x, y, w, h, rx, ry, &mut out);
            }
            "circle" => {
                let (Some(cx), Some(cy), Some(r)) = (el.num("cx"), el.num("cy"), el.num("r"))
                else {
                    continue;
                };
                circle(cx, cy, r, &mut out);
            }
            "line" => {
                let (Some(x1), Some(y1), Some(x2), Some(y2)) =
                    (el.num("x1"), el.num("y1"), el.num("x2"), el.num("y2"))
                else {
                    continue;
                };
                out.push(Seg::Move((x1, y1)));
                out.push(Seg::Line((x2, y2)));
            }
            "polyline" | "polygon" => {
                let Some(points) = el.attr("points") else {
                    continue;
                };
                let mut sc = Scan::new(points);
                let mut first = true;
                while let Some(p) = sc.pair() {
                    if first {
                        out.push(Seg::Move(p));
                        first = false;
                    } else {
                        out.push(Seg::Line(p));
                    }
                }
                if el.tag == "polygon" && !first {
                    out.push(Seg::Close);
                }
            }
            _ => {}
        }
    }
    out
}

/// 整圆拆成两个半圆弧。起点取三点钟方向,`sweep` 走屏幕上的顺时针。
/// 半圈正好 180°,这时 `large` 取哪边都是同一段弧,统一填 true 与常见转换库一致。
fn circle(cx: f32, cy: f32, r: f32, out: &mut Vec<Seg>) {
    let right = (cx + r, cy);
    let left = (cx - r, cy);
    let arc = |out: &mut Vec<Seg>, to: (f32, f32)| {
        out.push(Seg::Arc {
            r: (r, r),
            rot: 0.0,
            large: true,
            sweep: true,
            to,
        })
    };
    out.push(Seg::Move(right));
    arc(out, left);
    arc(out, right);
    out.push(Seg::Close);
}

/// 圆角矩形。`rx`/`ry` 都是 0 时退化成四条直线 —— 不写圆角就别硬塞零半径弧。
fn round_rect(x: f32, y: f32, w: f32, h: f32, rx: f32, ry: f32, out: &mut Vec<Seg>) {
    let (rx, ry) = (rx.min(w / 2.0), ry.min(h / 2.0));
    let (x2, y2) = (x + w, y + h);
    if rx <= 0.0 || ry <= 0.0 {
        out.push(Seg::Move((x, y)));
        out.push(Seg::Line((x2, y)));
        out.push(Seg::Line((x2, y2)));
        out.push(Seg::Line((x, y2)));
        out.push(Seg::Close);
        return;
    }
    let arc = |out: &mut Vec<Seg>, to: (f32, f32)| {
        out.push(Seg::Arc {
            r: (rx, ry),
            rot: 0.0,
            large: false,
            sweep: true,
            to,
        })
    };
    out.push(Seg::Move((x + rx, y)));
    out.push(Seg::Line((x2 - rx, y)));
    arc(out, (x2, y + ry));
    out.push(Seg::Line((x2, y2 - ry)));
    arc(out, (x2 - rx, y2));
    out.push(Seg::Line((x + rx, y2)));
    arc(out, (x, y2 - ry));
    out.push(Seg::Line((x, y + ry)));
    arc(out, (x + rx, y));
    out.push(Seg::Close);
}

/// 上一条曲线指令的最后一个控制点。`S`/`T` 要拿它做镜像才能接得平滑。
#[derive(Debug, Clone, Copy, PartialEq)]
enum Prev {
    None,
    Curve((f32, f32)),
}

/// 以当前落点为对称中心反出上一个控制点;前面不是曲线就落在当前点上(等于一条折线)。
fn mirror(prev: Prev, cur: (f32, f32)) -> (f32, f32) {
    match prev {
        Prev::Curve(p) => (2.0 * cur.0 - p.0, 2.0 * cur.1 - p.1),
        Prev::None => cur,
    }
}

/// 游标:在 `d` 属性上一格一格地读命令字母与数字。
struct Scan<'a> {
    src: &'a str,
    bytes: &'a [u8],
    i: usize,
}

impl<'a> Scan<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            i: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.i).copied()
    }

    /// 跳过参数之间的空白与逗号。
    fn skip_sep(&mut self) {
        while matches!(self.peek(), Some(c) if c.is_ascii_whitespace() || c == b',') {
            self.i += 1;
        }
    }

    /// 这一条指令的参数读完了没有:下一个有效字符是字母(新指令)或者已经到串尾。
    fn done(&mut self) -> bool {
        self.skip_sep();
        !matches!(self.peek(), Some(c) if !c.is_ascii_alphabetic())
    }

    /// 读一个数。SVG 允许省掉分隔符,负号和第二个小数点都能断词,
    /// 所以 `9.591-3.676` 是两个数,`.56.56` 也是两个数。科学计数法 Lucide 用不到。
    fn number(&mut self) -> Option<f32> {
        self.skip_sep();
        let start = self.i;
        if matches!(self.peek(), Some(b'+') | Some(b'-')) {
            self.i += 1;
        }
        let mut digits = 0;
        let mut dots = 0;
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                digits += 1;
            } else if c == b'.' && dots == 0 {
                dots += 1;
            } else {
                break;
            }
            self.i += 1;
        }
        if digits == 0 {
            self.i = start;
            return None;
        }
        self.src[start..self.i].parse().ok()
    }

    /// 弧线的两个标志位只能写 0 或 1,而且常紧贴着相邻数字,所以按单个字符读。
    fn flag(&mut self) -> Option<bool> {
        self.skip_sep();
        match self.peek() {
            Some(b'0') => {
                self.i += 1;
                Some(false)
            }
            Some(b'1') => {
                self.i += 1;
                Some(true)
            }
            _ => None,
        }
    }

    fn pair(&mut self) -> Option<(f32, f32)> {
        let x = self.number()?;
        let y = self.number()?;
        Some((x, y))
    }
}

fn plus(p: (f32, f32), base: (f32, f32)) -> (f32, f32) {
    (p.0 + base.0, p.1 + base.1)
}

/// 解析一段 `d`。绝对与相对两套写法都收,统一换成绝对坐标追加进 `out`。
/// 读到读不下去的地方就整体收尾:原文是抄来的常量,真读坏了该由单测报出来,
/// 而不是靠猜把后面的数字安到别的参数上。
pub(super) fn parse_path(d: &str, out: &mut Vec<Seg>) {
    let mut sc = Scan::new(d);
    // 当前落点与子路径起点:相对指令以落点为基准,`z` 回到起点。
    let mut cur = (0.0, 0.0);
    let mut start = (0.0, 0.0);
    let mut prev = Prev::None;
    loop {
        sc.skip_sep();
        let Some(cmd) = sc.peek().filter(|c| c.is_ascii_alphabetic()) else {
            break;
        };
        sc.i += 1;
        let rel = cmd.is_ascii_lowercase();
        let mut up = cmd.to_ascii_uppercase();
        loop {
            // `z` 一个参数都不带,得在「参数读完了」的判断之前落一次:那一判靠的是
            // 下一个字符是不是字母,而 `z` 后面紧跟的往往就是下一个命令字母或者串尾。
            if up == b'Z' {
                out.push(Seg::Close);
                prev = Prev::None;
                cur = start;
                break;
            }
            if sc.done() {
                break;
            }
            // 相对写法每一组参数都要以「上一组读完之后的落点」为基准,所以基准在圈里算。
            let base = if rel { cur } else { (0.0, 0.0) };
            match up {
                b'M' | b'L' => {
                    let Some(to) = sc.pair() else { return };
                    let to = plus(to, base);
                    if up == b'M' {
                        out.push(Seg::Move(to));
                        start = to;
                        // 命令字母只写一次,后面裸着的坐标对按规范当成隐式直线。
                        up = b'L';
                    } else {
                        out.push(Seg::Line(to));
                    }
                    prev = Prev::None;
                    cur = to;
                }
                b'H' | b'V' => {
                    let Some(n) = sc.number() else { return };
                    // 这一条只动一个轴,另一个轴保持落点原值;绝对写法里 n 就是新坐标,
                    // 相对写法里 n 是位移 —— 不能套 `plus`,那会把没动的轴再加一遍。
                    let to = if up == b'H' {
                        (if rel { cur.0 + n } else { n }, cur.1)
                    } else {
                        (cur.0, if rel { cur.1 + n } else { n })
                    };
                    out.push(Seg::Line(to));
                    prev = Prev::None;
                    cur = to;
                }
                b'C' => {
                    let (Some(c1), Some(c2), Some(to)) = (sc.pair(), sc.pair(), sc.pair()) else {
                        return;
                    };
                    let (c1, c2, to) = (plus(c1, base), plus(c2, base), plus(to, base));
                    out.push(Seg::Cubic { c1, c2, to });
                    prev = Prev::Curve(c2);
                    cur = to;
                }
                b'S' => {
                    let (Some(c2), Some(to)) = (sc.pair(), sc.pair()) else {
                        return;
                    };
                    // 第一个控制点是上一条曲线终点的镜像,原文里不写。
                    let c1 = mirror(prev, cur);
                    let (c2, to) = (plus(c2, base), plus(to, base));
                    out.push(Seg::Cubic { c1, c2, to });
                    prev = Prev::Curve(c2);
                    cur = to;
                }
                b'Q' => {
                    let (Some(ctrl), Some(to)) = (sc.pair(), sc.pair()) else {
                        return;
                    };
                    let (ctrl, to) = (plus(ctrl, base), plus(to, base));
                    out.push(Seg::Quad { ctrl, to });
                    prev = Prev::Curve(ctrl);
                    cur = to;
                }
                b'T' => {
                    let Some(to) = sc.pair() else { return };
                    let ctrl = mirror(prev, cur);
                    let to = plus(to, base);
                    out.push(Seg::Quad { ctrl, to });
                    prev = Prev::Curve(ctrl);
                    cur = to;
                }
                b'A' => {
                    let (Some(rx), Some(ry), Some(rot)) = (sc.number(), sc.number(), sc.number())
                    else {
                        return;
                    };
                    let (Some(large), Some(sweep)) = (sc.flag(), sc.flag()) else {
                        return;
                    };
                    let Some(to) = sc.pair() else { return };
                    let to = plus(to, base);
                    out.push(Seg::Arc {
                        r: (rx, ry),
                        rot,
                        large,
                        sweep,
                        to,
                    });
                    prev = Prev::None;
                    cur = to;
                }
                b'Z' => unreachable!("`z` 在参数判断之前就处理了"),
                // 认不得的指令:整体收工。硬读下去只会把后面的数字当成参数,越错越远。
                _ => return,
            }
        }
    }
}
