//! 播放页取色:封面平均色 → 上亮下暗的渐变底色。
//!
//! 只算一次、算完就记下来;像素采样有上限,透明像素不参与平均。拿不到封面时
//! 退回主题色,不能因为一张图没加载完就把整页刷白。彩度刻意压得很低:
//! 这一屏要靠字读得清,不是靠背色好看。

use gpui::Hsla;
use gpui_widgets::theme;

use super::TINT_SAMPLES;

/// RGB(各通道 0.0~1.0)→ HSL。注意色相跟的是 gpui 的约定,归在 0.0~1.0,
/// 不是网上抄来的那套 0~360 —— 直接拿来当 `Hsla.h` 用会把整页颜色拧成灰。
pub fn rgb_to_hsl(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;
    let delta = max - min;
    // 三通道一样高就是灰色:色相没有定义,饱和度归零,剩下的活交给亮度。
    if delta <= f32::EPSILON {
        return (0.0, 0.0, l.clamp(0.0, 1.0));
    }
    let s = if l > 0.5 {
        delta / (2.0 - max - min)
    } else {
        delta / (max + min)
    };
    // 哪个通道最高,色相就落在哪一段;负角加一圈,否则红到品红那段会算出负数。
    let h = if max == r {
        ((g - b) / delta + if b > g { 6.0 } else { 0.0 }) / 6.0
    } else if max == g {
        ((b - r) / delta + 2.0) / 6.0
    } else {
        ((r - g) / delta + 4.0) / 6.0
    };
    (h, s.clamp(0.0, 1.0), l.clamp(0.0, 1.0))
}

/// 封面的平均色。`bytes` 是 RGBA 四字节一像素( gpui 解码出来就是这个次序)。
/// 取样点数封顶 [`TINT_SAMPLES`]:底色本来就不必精确,为它每帧啃九万次加法不划算。
/// 全透明(或压根没像素)时报不出颜色,返回 None 让调用方退回主题底色。
pub fn average_rgb(bytes: &[u8], width: usize, height: usize) -> Option<(f32, f32, f32)> {
    let total = width.checked_mul(height)?;
    if total == 0 {
        return None;
    }
    if bytes.len() < total.checked_mul(4)? {
        return None;
    }
    // 步长向上取整:取样点一定不超过上限,又均匀铺满整张图,不会只盯着左上角。
    let step = total.div_ceil(TINT_SAMPLES).max(1);
    let (mut r, mut g, mut b, mut hit) = (0f64, 0f64, 0f64, 0f64);
    let mut ix = 0usize;
    while ix < total {
        let at = ix * 4;
        let px = &bytes[at..at + 4];
        // 透明像素一律不算:专辑图上常见的黑底 alpha=0,加进平均只会把底色拽黑。
        if px[3] > 32 {
            r += f64::from(px[0]);
            g += f64::from(px[1]);
            b += f64::from(px[2]);
            hit += 1.0;
        }
        ix += step;
    }
    if hit == 0.0 {
        return None;
    }
    Some((
        (r / hit) as f32 / 255.0,
        (g / hit) as f32 / 255.0,
        (b / hit) as f32 / 255.0,
    ))
}

/// 播放页背景的两个端点(上、下)。原则有三条:
/// 一是**压到足够暗 / 抬到足够亮**,让主题文字始终读得清 —— 取的是整张封面的平均色,
/// 遇上大红大绿的封面原样铺上去,整页就成了一根荧光棒;
/// 二是**彩度只留一点点**:这一屏要的是「这张封面影响了背色」,不是「背色把封面抢了」,
/// 更重的彩度会把歌词那一屏字拖到读不清;
/// 三是**上下拉开足够距离**,否则渐变看不出来,只剩一个平铺的死色。
/// 深浅两套分开钉,切主题时不会串味。
pub fn page_colors(rgb: (f32, f32, f32), dark: bool) -> (Hsla, Hsla) {
    let (h, s, l) = rgb_to_hsl(rgb.0, rgb.1, rgb.2);
    if dark {
        (
            Hsla {
                h,
                s: s.min(0.30),
                l: (0.10 + l * 0.10).clamp(0.10, 0.20),
                a: 1.0,
            },
            Hsla {
                h,
                s: s.min(0.34),
                l: (0.04 + l * 0.04).clamp(0.04, 0.08),
                a: 1.0,
            },
        )
    } else {
        (
            Hsla {
                h,
                s: s.min(0.22),
                l: (0.97 - l * 0.03).clamp(0.94, 0.97),
                a: 1.0,
            },
            Hsla {
                h,
                s: s.min(0.26),
                l: (0.86 + l * 0.02).clamp(0.86, 0.88),
                a: 1.0,
            },
        )
    }
}

/// 没有封面可取时的底色:沿用主题那两块背景,至少不会和其余界面打架。
pub(super) fn fallback_page_colors() -> (Hsla, Hsla) {
    (theme::bg_container(), theme::bg_layout())
}
