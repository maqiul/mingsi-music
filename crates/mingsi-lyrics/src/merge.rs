//! 译文 / 罗马音按时间对齐合并。
//!
//! 很多平台把主词、译文、罗马音分成了三份独立歌词返回。宿主展示时希望它们并排,
//! 于是需要一个「按时间把 secondary 的文本贴到 primary 每行对应槽位」的操作。
//! 对齐靠最近邻时间匹配 + 容差,容忍两份歌词行数与时间戳的细微错位。

use std::cmp::Ordering;

use mingsi_proto::types::LyricLine;

/// 一次合并的结果统计。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MergeStats {
    /// 成功贴上文本的主词行数。
    pub matched: usize,
    /// 没有任何主词行认领的 secondary 行数(时间对不上或超容差)。
    pub unmatched: usize,
    /// secondary 总行数。
    pub total_secondary: usize,
}

/// 升序 `times` 中距 `t` 最近的下标。空数组返回 None。
fn nearest(times: &[f64], t: f64) -> Option<usize> {
    if times.is_empty() {
        return None;
    }
    let mut lo = 0usize;
    let mut hi = times.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if times[mid] < t {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    // lo = 第一个 >= t 的下标;与它和前一个比较谁更近。
    Some(match lo {
        0 => 0,
        i if i >= times.len() => times.len() - 1,
        i => {
            if (times[i] - t).abs() <= (t - times[i - 1]).abs() {
                i
            } else {
                i - 1
            }
        }
    })
}

/// 把 `secondary` 的文本按时间贴到 `primary` 每行。`tolerance` 为可接受的最大时间差(秒)。
fn attach(
    primary: &[LyricLine],
    secondary: &[LyricLine],
    tolerance: f64,
    slot: &mut dyn FnMut(&mut LyricLine, &str),
) -> (Vec<LyricLine>, MergeStats) {
    // 带原始下标排序,既支持 secondary 乱序,又能标记谁被认领。
    let mut order: Vec<(f64, usize)> = secondary
        .iter()
        .enumerate()
        .map(|(i, l)| (l.time, i))
        .collect();
    order.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(Ordering::Equal));
    let times: Vec<f64> = order.iter().map(|x| x.0).collect();

    let mut used = vec![false; secondary.len()];
    let mut matched = 0usize;
    let out = primary
        .iter()
        .cloned()
        .map(|mut line| {
            if let Some(pos) = nearest(&times, line.time) {
                let oi = order[pos].1;
                if (secondary[oi].time - line.time).abs() <= tolerance {
                    slot(&mut line, &secondary[oi].text);
                    used[oi] = true;
                    matched += 1;
                }
            }
            line
        })
        .collect();

    (
        out,
        MergeStats {
            matched,
            unmatched: used.iter().filter(|u| !**u).count(),
            total_secondary: secondary.len(),
        },
    )
}

/// 按时间对齐把译文贴到 `primary` 每行的 `translation` 字段。
pub fn attach_translation(
    primary: &[LyricLine],
    translation: &[LyricLine],
    tolerance: f64,
) -> (Vec<LyricLine>, MergeStats) {
    attach(primary, translation, tolerance, &mut |line, text| {
        line.translation = Some(text.to_string())
    })
}

/// 按时间对齐把罗马音贴到 `primary` 每行的 `romanization` 字段。
pub fn attach_romanization(
    primary: &[LyricLine],
    romanization: &[LyricLine],
    tolerance: f64,
) -> (Vec<LyricLine>, MergeStats) {
    attach(primary, romanization, tolerance, &mut |line, text| {
        line.romanization = Some(text.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(time: f64, text: &str) -> LyricLine {
        LyricLine {
            time,
            text: text.into(),
            translation: None,
            romanization: None,
            words: Vec::new(),
        }
    }

    #[test]
    fn nearest_within_tolerance() {
        let primary = vec![line(0.0, "hello"), line(10.0, "world")];
        // 译文第二行 10.2,容差 0.5 → 命中;第一行 0.1 命中。
        let trans = vec![line(0.1, "你好"), line(10.2, "世界")];
        let (out, stats) = attach_translation(&primary, &trans, 0.5);
        assert_eq!(out[0].translation.as_deref(), Some("你好"));
        assert_eq!(out[1].translation.as_deref(), Some("世界"));
        assert_eq!(stats.matched, 2);
        assert_eq!(stats.unmatched, 0);
    }

    #[test]
    fn outside_tolerance_leaves_field_empty() {
        let primary = vec![line(0.0, "a")];
        let trans = vec![line(5.0, "far")];
        let (out, stats) = attach_translation(&primary, &trans, 0.5);
        assert_eq!(out[0].translation, None);
        assert_eq!(stats.matched, 0);
        assert_eq!(stats.unmatched, 1, "没被认领的译文计入 unmatched");
    }

    #[test]
    fn handles_unsorted_secondary() {
        let primary = vec![line(10.0, "world"), line(0.0, "hello")];
        let trans = vec![line(10.1, "世界"), line(0.1, "你好")];
        let (out, _) = attach_translation(&primary, &trans, 0.5);
        assert_eq!(out[0].translation.as_deref(), Some("世界"));
        assert_eq!(out[1].translation.as_deref(), Some("你好"));
    }

    #[test]
    fn romanization_uses_its_own_slot() {
        let primary = vec![line(0.0, "汉字")];
        let rom = vec![line(0.0, "hàn zì")];
        let (out, _) = attach_romanization(&primary, &rom, 0.2);
        assert_eq!(out[0].romanization.as_deref(), Some("hàn zì"));
        assert_eq!(out[0].translation, None);
    }

    #[test]
    fn empty_secondary_is_noop() {
        let primary = vec![line(0.0, "a"), line(1.0, "b")];
        let (out, stats) = attach_translation(&primary, &[], 0.5);
        assert_eq!(out.len(), 2);
        assert_eq!(stats.matched, 0);
        assert_eq!(stats.total_secondary, 0);
    }
}
