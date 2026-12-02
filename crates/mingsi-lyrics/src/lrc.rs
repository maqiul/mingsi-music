//! 通用 LRC 文本 ↔ [`LyricLine`]。
//!
//! 这是插件侧最常用的底座,也供测试直接构造歌词。支持:
//! - 行时间戳 `[mm:ss]` / `[mm:ss.f]` / `[mm:ss.ff]` / `[mm:ss.fff]`(分位数按小数位自动换算);
//! - 一行多个时间戳 `[t1][t2]文本`——同一段词在多个时刻各出现一次;
//! - 元数据标签 `[ti:] [ar:] [al:] [by:] [offset:]`(非时间戳行不当歌词);
//! - `[offset:±ms]` 全局平移;结果为负的时间钳到 0。
//!
//! 逐字轴 `words` 在 LRC 里没有对应语法,解析结果不含 `words`;序列化也只写行级时间。

use mingsi_proto::types::LyricLine;

/// LRC 头部的元数据。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LrcMeta {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub by: Option<String>,
    /// 全局时间偏移,毫秒。正值让歌词提前(时间减)、还是延后?遵循常见约定:`[offset:+N]` 让所有时间戳 +N 毫秒。
    pub offset_ms: i64,
}

enum Bracket<'a> {
    Timestamp(f64),
    Meta(&'a str, &'a str),
    Other,
}

/// 把 `mm:ss(.fff)` 解析成秒。分/秒必须纯数字,小数部分位数决定单位(2 位=百分秒,3 位=毫秒)。
fn parse_timestamp(inner: &str) -> Option<f64> {
    let inner = inner.trim();
    let (m_part, rest) = inner.split_once(':')?;
    if m_part.is_empty() || !m_part.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    // rest 形如 `ss`、`ss.fff`;少数写法是 `ss:fff`。
    let (s_part, frac) = match rest.split_once('.') {
        Some((s, f)) => (s, Some(f)),
        None => match rest.rsplit_once(':') {
            Some((s, f)) => (s, Some(f)),
            None => (rest, None),
        },
    };
    if s_part.is_empty() || !s_part.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let minutes: f64 = m_part.parse().ok()?;
    let seconds: f64 = s_part.parse().ok()?;
    let mut total = minutes * 60.0 + seconds;
    if let Some(f) = frac {
        if f.is_empty() || !f.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let denom = 10f64.powi(f.len() as i32);
        let v: f64 = f.parse().ok()?;
        total += v / denom;
    }
    Some(total)
}

fn classify(inner: &str) -> Bracket<'_> {
    if let Some(sec) = parse_timestamp(inner) {
        return Bracket::Timestamp(sec);
    }
    if let Some((k, v)) = inner.split_once(':') {
        return Bracket::Meta(k.trim(), v.trim());
    }
    Bracket::Other
}

impl LrcMeta {
    fn apply(&mut self, key: &str, value: &str) {
        let v = || Some(value.to_string()).filter(|s| !s.is_empty());
        match key {
            "ti" => self.title = v(),
            "ar" => self.artist = v(),
            "al" => self.album = v(),
            "by" => self.by = v(),
            "offset" => {
                let s = value.trim().trim_start_matches('+');
                if let Ok(n) = s.parse::<i64>() {
                    self.offset_ms = n;
                }
            }
            _ => {}
        }
    }
}

fn parse_inner(text: &str) -> (LrcMeta, Vec<LyricLine>) {
    let mut meta = LrcMeta::default();
    let mut raw: Vec<(f64, String)> = Vec::new();

    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        let mut cursor = line.trim_start();
        if !cursor.starts_with('[') {
            continue; // 纯文本标题/空行忽略
        }
        let mut times: Vec<f64> = Vec::new();
        loop {
            if !cursor.starts_with('[') {
                break;
            }
            let Some(close) = cursor.find(']') else { break };
            let inner = &cursor[1..close];
            match classify(inner) {
                Bracket::Timestamp(sec) => {
                    times.push(sec);
                    cursor = cursor[close + 1..].trim_start();
                }
                Bracket::Meta(k, val) if times.is_empty() => {
                    meta.apply(k, val);
                    break; // 元数据行不含歌词文本
                }
                _ => break,
            }
        }
        if times.is_empty() {
            continue;
        }
        let content = cursor.trim().to_string();
        for t in times {
            raw.push((t, content.clone()));
        }
    }

    let shift = meta.offset_ms as f64 / 1000.0;
    let mut lines: Vec<LyricLine> = raw
        .into_iter()
        .map(|(t, content)| LyricLine {
            time: (t + shift).max(0.0),
            text: content,
            translation: None,
            romanization: None,
            words: Vec::new(),
        })
        .collect();
    lines.sort_by(|a, b| {
        a.time
            .partial_cmp(&b.time)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    (meta, lines)
}

/// 解析 LRC 为时间升序的歌词行。
pub fn parse_lrc(text: &str) -> Vec<LyricLine> {
    parse_inner(text).1
}

/// 解析 LRC 并一并返回头部元数据。
pub fn parse_lrc_meta(text: &str) -> (LrcMeta, Vec<LyricLine>) {
    parse_inner(text)
}

/// 序列化为 LRC 文本(`[mm:ss.fff]文本`,每行一条)。
pub fn to_lrc(lines: &[LyricLine]) -> String {
    let mut out = String::new();
    for l in lines {
        let total_ms = (l.time.max(0.0) * 1000.0).round() as i64;
        let m = total_ms / 60_000;
        let s = (total_ms % 60_000) / 1000;
        let ms = total_ms % 1000;
        out.push_str(&format!("[{m:02}:{s:02}.{ms:03}]{}\n", l.text));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_basic_and_multi_timestamp() {
        let src = "[00:05.00]第一句\n[00:10.50][01:20.00]副歌\n";
        let lines = parse_lrc(src);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].time, 5.0);
        assert_eq!(lines[0].text, "第一句");
        // 副歌出现两次,分别 10.5 与 80.0
        let sub: Vec<f64> = lines
            .iter()
            .filter(|l| l.text == "副歌")
            .map(|l| l.time)
            .collect();
        assert_eq!(sub, vec![10.5, 80.0]);
    }

    #[test]
    fn fraction_digits_set_unit() {
        assert_eq!(parse_lrc("[00:01.5]x")[0].time, 1.5);
        assert_eq!(parse_lrc("[00:01.50]x")[0].time, 1.5);
        assert_eq!(parse_lrc("[00:01.500]x")[0].time, 1.5);
    }

    #[test]
    fn metadata_extracted_not_treated_as_lines() {
        let src = "[ti:晚风]\n[ar:某歌手]\n[offset:+500]\n[00:10.00]吹过\n";
        let (meta, lines) = parse_lrc_meta(src);
        assert_eq!(meta.title.as_deref(), Some("晚风"));
        assert_eq!(meta.artist.as_deref(), Some("某歌手"));
        assert_eq!(meta.offset_ms, 500);
        assert_eq!(lines.len(), 1, "元数据行不应产生歌词行");
        // offset +500ms → 10.0 变 10.5
        assert_eq!(lines[0].time, 10.5);
    }

    #[test]
    fn negative_after_offset_clamps_to_zero() {
        let src = "[offset:-20000]\n[00:05.00]早于0\n";
        let lines = parse_lrc(src);
        assert_eq!(lines[0].time, 0.0);
    }

    #[test]
    fn ignores_plain_header_and_bad_timestamps() {
        let src = "这是作者注释\n[not-a-time]乱写\n[00:60]非法秒\n[00:59]合法\n";
        let lines = parse_lrc(src);
        assert_eq!(lines.len(), 2, "60 秒按进位也解析为 60.0,59 一条");
        assert!(
            lines
                .iter()
                .all(|l| l.text != "乱写" && l.text != "这是作者注释")
        );
    }

    #[test]
    fn roundtrip_preserves_time_to_millisecond() {
        let lines = vec![
            LyricLine {
                time: 0.0,
                text: "a".into(),
                translation: None,
                romanization: None,
                words: vec![],
            },
            LyricLine {
                time: 75.123,
                text: "b".into(),
                translation: None,
                romanization: None,
                words: vec![],
            },
        ];
        let text = to_lrc(&lines);
        let back = parse_lrc(&text);
        assert_eq!(back.len(), 2);
        assert!((back[1].time - 75.123).abs() < 1e-3);
        assert_eq!(back[1].text, "b");
    }
}
