//! 华为逐字歌词 `.hmrc` 文档解析。
//!
//! 华为的逐字轴不是 LRC 也不是 TTML,而是自成一行的紧凑格式(对齐参考实现 `parseHMRC`):
//!
//! ```text
//! [行起始毫秒,行时长毫秒]<字相对行首偏移毫秒,字时长毫秒>文本<偏移,时长>文本
//! ```
//!
//! 行首之后的尾串还可能挂一段 `^` 引导的内容:外语歌挂译文、粤语歌挂罗马音。
//! 靠脚本判定——汉字尾挂在全拉丁行上是译文,反之是罗马音。
//!
//! 协议里 [`Word::time`] 与 [`LyricLine::time`] 都是**绝对秒数**,所以这里统一除以 1000,
//! 字的秒数还要加上所在行的起始偏移。

use mingsi_proto::types::{LyricLine, Word};

/// 解析 `.hmrc` 文本为统一歌词行。无法识别的行直接跳过,不报错。
pub fn parse_hmrc(raw: &str) -> Vec<LyricLine> {
    let mut out = Vec::new();
    for line in raw.replace("\r\n", "\n").lines() {
        let line = line.trim();
        if line.is_empty() || !line.starts_with('[') {
            continue;
        }
        // 元数据行([ti:] 标题 / [ar:] 艺人 ...)不参与时间轴。
        if ["[ti:", "[ar:", "[al:", "[by:", "[offset:"]
            .iter()
            .any(|p| line.starts_with(p))
        {
            continue;
        }
        let Some(close) = line.find(']') else {
            continue;
        };
        let Some((start_ms, _duration_ms)) = pair(&line[1..close]) else {
            continue;
        };
        let mut rest = &line[close + 1..];

        // `^` 之后是尾串:先去掉可能残留的字标记再判定脚本。
        let mut romanization = String::new();
        let mut translation = String::new();
        if let Some(caret) = rest.find('^') {
            let tail = strip_word_markers(rest[caret + 1..].trim());
            rest = &rest[..caret];
            if has_han(&tail) && !has_han(&word_text(rest)) {
                translation = tail;
            } else {
                romanization = tail;
            }
        }

        let mut words: Vec<Word> = Vec::new();
        let mut body = String::new();
        while let Some(open) = rest.find('<') {
            let Some(relative_close) = rest[open..].find('>') else {
                break;
            };
            let Some((offset_ms, _len_ms)) = pair(&rest[open + 1..open + relative_close]) else {
                break;
            };
            let mut tail = &rest[open + relative_close + 1..];
            let chunk = match tail.find('<') {
                Some(next) => {
                    let head = &tail[..next];
                    tail = &tail[next..];
                    head
                }
                None => std::mem::take(&mut tail),
            };
            rest = tail;
            if chunk.is_empty() {
                continue;
            }
            words.push(Word {
                time: (start_ms + offset_ms) / 1000.0,
                text: chunk.to_string(),
            });
            body.push_str(chunk);
        }

        let body = body.trim();
        if body.is_empty() {
            continue;
        }
        out.push(LyricLine {
            time: start_ms / 1000.0,
            text: body.to_string(),
            translation: (!translation.is_empty()).then_some(translation),
            romanization: (!romanization.is_empty()).then_some(romanization),
            words,
        });
    }
    out
}

/// 读 `a,b` 形式的毫秒对。
fn pair(raw: &str) -> Option<(f64, f64)> {
    let mut parts = raw.split(',');
    let first = parts.next()?.trim().parse::<f64>().ok()?;
    let second = parts.next()?.trim().parse::<f64>().ok()?;
    if parts.next().is_some() || !first.is_finite() || !second.is_finite() {
        return None;
    }
    Some((first, second))
}

/// 去掉 `<偏移,时长>` 字标记,只留可读文本。
fn strip_word_markers(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        rest = &rest[open + 1..];
        match rest.find('>') {
            Some(close) => {
                let inner = &rest[..close];
                // 只有形如 `<数字,数字>` 的片段才算字标记,普通尖括号原样保留。
                if inner.contains(',') && pair(inner).is_some() {
                    rest = &rest[close + 1..];
                } else {
                    out.push('<');
                }
            }
            None => break,
        }
    }
    out.push_str(rest);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 取行内文本(去掉所有 `<…>`),用于判定脚本。
fn word_text(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        rest = &rest[open + 1..];
        match rest.find('>') {
            Some(close) => rest = &rest[close + 1..],
            None => break,
        }
    }
    out.push_str(rest);
    out
}

/// 是否含汉字(CJK 统一表意文字基本区 + 扩展 A)。
fn has_han(text: &str) -> bool {
    text.chars()
        .any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c) || ('\u{3400}'..='\u{4DBF}').contains(&c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_line_and_words_as_absolute_seconds() {
        let lines = parse_hmrc("[12000,4000]<0,300>晴<300,500>空");
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].time, 12.0);
        assert_eq!(lines[0].text, "晴空");
        assert_eq!(lines[0].words.len(), 2);
        assert_eq!(lines[0].words[0].time, 12.0);
        assert_eq!(lines[0].words[1].time, 12.3, "字时间是行首偏移的绝对秒数");
        assert_eq!(lines[0].words[1].text, "空");
    }

    #[test]
    fn skips_metadata_and_malformed_rows() {
        let lines =
            parse_hmrc("[ti:示例曲]\n[ar:示例艺人]\n没有方括号的行\n[bad]文本\n[0,100]<0,10>\n");
        assert!(lines.is_empty(), "元数据与畸形行都不产出");
    }

    #[test]
    fn latin_tail_is_romanization_and_han_tail_is_translation() {
        let rom = parse_hmrc("[0,100]<0,10>偏<10,10>偏 ^pian pian");
        assert_eq!(rom[0].romanization.as_deref(), Some("pian pian"));
        assert_eq!(rom[0].translation, None);
        assert_eq!(rom[0].text, "偏偏", "尾串不能混进主词");

        let tra = parse_hmrc("[0,100]<0,10>Hello<10,10> world ^你好 世界");
        assert_eq!(tra[0].translation.as_deref(), Some("你好 世界"));
        assert_eq!(tra[0].romanization, None);
    }

    #[test]
    fn strips_word_markers_from_tail() {
        let lines = parse_hmrc("[0,100]<0,10>词<10,10>曲 ^<0,79>作<79,79>词");
        assert_eq!(lines[0].romanization.as_deref(), Some("作词"));
    }
}
