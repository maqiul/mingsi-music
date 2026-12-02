//! 播放时刻 → 当前行 / 当前字。
//!
//! 前提:`lines` 按 `time` 升序、每行 `words` 按绝对 `time` 升序。[`Lyrics::new`]
//! 负责排序保证这一点;裸函数 [`active_line`] / [`active_word`] 按契约假定已排序。

use std::cmp::Ordering;

use mingsi_proto::types::LyricLine;

/// 浮点比较容差:秒级时间戳转毫秒再转回常有 1e-9 抖动,避免边界误判。
const EPS: f64 = 1e-6;

/// 升序数组里,最后一个满足 `key[i] <= t` 的下标;`t` 早于首元素返回 None。
fn last_at_or_before(
    len: usize,
    mut le: impl FnMut(usize) -> bool,
    before_first: bool,
) -> Option<usize> {
    if len == 0 || before_first {
        return None;
    }
    let (mut lo, mut hi) = (0usize, len);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if le(mid) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    Some(lo - 1)
}

/// 播放到 `t` 秒应高亮的行下标。
pub fn active_line(lines: &[LyricLine], t: f64) -> Option<usize> {
    last_at_or_before(
        lines.len(),
        |i| lines[i].time <= t + EPS,
        lines.first().is_some_and(|f| t + EPS < f.time),
    )
}

/// 一行内播放到 `t` 秒应高亮的字下标(`words[].time` 为绝对秒数)。
/// 该行没有逐字轴时返回 None。
pub fn active_word(line: &LyricLine, t: f64) -> Option<usize> {
    last_at_or_before(
        line.words.len(),
        |i| line.words[i].time <= t + EPS,
        line.words.first().is_some_and(|f| t + EPS < f.time),
    )
}

/// 当前播放位置快照:行下标、行内已播秒数、该行总时长。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Progress {
    pub index: usize,
    pub line_elapsed: f64,
    /// 到下一行起点的间隔;末行取自身 `line_elapsed`(进度按整行计)。
    pub line_total: f64,
}

impl Progress {
    /// 行内进度 0.0~1.0。
    pub fn fraction(&self) -> f64 {
        if self.line_total <= 0.0 {
            0.0
        } else {
            (self.line_elapsed / self.line_total).clamp(0.0, 1.0)
        }
    }
}

/// 一份排序好的歌词,供播放器按帧查询。
#[derive(Debug, Clone, Default)]
pub struct Lyrics {
    lines: Vec<LyricLine>,
}

impl Lyrics {
    /// 接收任意顺序的行,内部按 `time` 稳定排序。
    pub fn new(mut lines: Vec<LyricLine>) -> Self {
        lines.sort_by(|a, b| a.time.partial_cmp(&b.time).unwrap_or(Ordering::Equal));
        Self { lines }
    }

    pub fn lines(&self) -> &[LyricLine] {
        &self.lines
    }

    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    pub fn active_index(&self, t: f64) -> Option<usize> {
        active_line(&self.lines, t)
    }

    pub fn active(&self, t: f64) -> Option<&LyricLine> {
        self.active_index(t).map(|i| &self.lines[i])
    }

    /// 当前行进度。无当前行(早于首行或空)返回 None。
    pub fn progress(&self, t: f64) -> Option<Progress> {
        let index = self.active_index(t)?;
        let start = self.lines[index].time;
        let line_elapsed = (t - start).max(0.0);
        let line_total = match self.lines.get(index + 1) {
            Some(next) => (next.time - start).max(0.0),
            None => line_elapsed,
        };
        Some(Progress {
            index,
            line_elapsed,
            line_total,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mingsi_proto::types::Word;

    fn line(time: f64, text: &str) -> LyricLine {
        LyricLine {
            time,
            text: text.into(),
            translation: None,
            romanization: None,
            words: Vec::new(),
        }
    }

    fn word(time: f64, text: &str) -> Word {
        Word {
            time,
            text: text.into(),
        }
    }

    fn sample() -> Vec<LyricLine> {
        vec![
            line(0.0, "第一行"),
            line(10.5, "第二行"),
            line(20.0, "第三行"),
        ]
    }

    #[test]
    fn empty_and_before_start_have_no_active_line() {
        assert_eq!(active_line(&[], 5.0), None);
        let l = sample();
        assert_eq!(active_line(&l, -1.0), None);
        assert_eq!(active_line(&l, -0.0001), None);
    }

    #[test]
    fn picks_latest_line_at_or_before_time() {
        let l = sample();
        assert_eq!(active_line(&l, 0.0), Some(0));
        assert_eq!(active_line(&l, 5.0), Some(0));
        assert_eq!(active_line(&l, 10.5), Some(1), "正好命中行起点算该行");
        assert_eq!(active_line(&l, 19.9), Some(1));
        assert_eq!(active_line(&l, 20.0), Some(2));
        assert_eq!(active_line(&l, 999.0), Some(2), "超时取末行");
    }

    #[test]
    fn unsorted_input_is_normalized_by_lyrics() {
        let mut shuffled = sample();
        shuffled.reverse();
        let lyrics = Lyrics::new(shuffled);
        assert_eq!(lyrics.active_index(11.0), Some(1));
        assert_eq!(lyrics.active(11.0).unwrap().text, "第二行");
    }

    #[test]
    fn word_lookup_uses_absolute_seconds() {
        let mut l = line(10.0, "明天");
        // 绝对秒数,不是行内偏移:10.0 起、10.4 第二个字。
        l.words = vec![word(10.0, "明"), word(10.4, "天")];
        assert_eq!(active_word(&l, 9.9), None);
        assert_eq!(active_word(&l, 10.0), Some(0));
        assert_eq!(active_word(&l, 10.3), Some(0));
        assert_eq!(active_word(&l, 10.5), Some(1));
        assert_eq!(active_word(&line(0.0, "无字"), 5.0), None);
    }

    #[test]
    fn progress_fraction() {
        let lyrics = Lyrics::new(sample());
        let p = lyrics.progress(15.75).unwrap();
        assert_eq!(p.index, 1);
        // 第二行 10.5→20.0 共 9.5 秒,播了 5.25 秒 → 0.5526...
        assert!(
            (p.fraction() - (5.25 / 9.5)).abs() < 1e-6,
            "实际 {}",
            p.fraction()
        );
        // 末行无下一行,进度按整行计。
        let last = lyrics.progress(25.0).unwrap();
        assert_eq!(last.index, 2);
        assert_eq!(last.fraction(), 1.0);
        assert!(lyrics.progress(-5.0).is_none());
    }
}
