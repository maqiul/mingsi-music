//! 曲库领域类型与跨平台身份判定。
//!
//! 核心不变量（曲库设计 §3）：**一首录音一行**。同一段旋律在多个平台、多个账号下
//! 的条目都作为「来源」挂在同一条 `recording` 下。收藏 / 歌单 / 队列只引用 `recording.id`，
//! 因此换源、换账号、甚至某平台下架都不会丢收藏。
//!
//! 判定「是不是同一首」走 `match_key`（归一化标题 + 排序后的归一化艺人名），再用
//! [`TrackVersion::conflicts_with`] 做版本互斥校验——现场版与录音室版绝不能合并成一行。

use mingsi_proto::types::{Album, Artist, LyricLine, Track, TrackVersion};

/// 本地录音行 ID。所有上层结构（收藏/歌单/队列）只存这个。
pub type RecordingId = i64;
/// 本地歌单 ID。
pub type PlaylistId = i64;

/// 一条本地录音（曲库里的「一行」）。展示字段取自首次入库的那个来源。
#[derive(Debug, Clone)]
pub struct Recording {
    pub id: RecordingId,
    pub title: String,
    /// 归一化排序后的艺人名，用于展示与去重。
    pub artists: Vec<String>,
    pub album: Option<String>,
    pub cover_url: Option<String>,
    pub duration_seconds: Option<f64>,
    pub version: Option<TrackVersion>,
    /// RFC3339。
    pub created_at: String,
}

/// 挂在录音下的一个平台来源。唯一键是 `(source, platform_track_id)`。
#[derive(Debug, Clone)]
pub struct SourceRef {
    pub recording_id: RecordingId,
    /// 平台身份，如 `huawei`。
    pub source: String,
    /// 该平台侧的曲目 ID。
    pub platform_track_id: String,
    /// 平台原始标题（未归一化，展示时可优先用 recording.title）。
    pub raw_title: String,
    pub raw_artists: Vec<Artist>,
    pub cover_url: Option<String>,
    pub duration_seconds: Option<f64>,
    pub version: Option<TrackVersion>,
    pub first_seen_at: String,
    pub last_seen_at: String,
}

/// 本地歌单元信息。
#[derive(Debug, Clone, PartialEq)]
pub struct Playlist {
    pub id: PlaylistId,
    pub name: String,
    pub kind: mingsi_proto::types::PlaylistKind,
    pub description: Option<String>,
    pub cover_url: Option<String>,
    pub created_at: String,
}

/// 最近播放的一行。时间戳是 UNIX 毫秒(见 [`crate::schema`])，界面拿它跟当下做一次
/// 减法就能写出「3 分钟前」；`plays` 只说「听过几次」，列表按最后一次排。
#[derive(Debug, Clone)]
pub struct HistoryEntry {
    pub recording: Recording,
    pub played_at: i64,
    pub plays: i64,
}

/// 一份缓存下来的歌词。`lines` 为空是有效信息:「问过,真的没词」。
/// 多久之内算新鲜不在曲库的管辖范围——那是取词那一方(编排层)的策略,
/// 这里只把当初抓它的时刻一并交出去。
#[derive(Debug, Clone)]
pub struct CachedLyric {
    pub lines: Vec<LyricLine>,
    /// UNIX 毫秒。
    pub fetched_at: i64,
}

// ---------------------------------------------------------------------------
// 身份归一化
// ---------------------------------------------------------------------------

/// 归一化一段文本用于匹配：trim、小写、折叠空白、去掉边缘的装饰性括号内容之外
/// 的标点。保守起见只做「大小写 + 空白 + 少量符号」层面的收敛，语义级合并交给版本标记。
pub fn normalize(text: &str) -> String {
    let lowered = text.trim().to_lowercase();
    let mut out = String::with_capacity(lowered.len());
    let mut prev_space = false;
    for ch in lowered.chars() {
        if ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
            continue;
        }
        // 丢弃对匹配无意义的符号；连字符与撇号保留（会影响艺人名）。
        if matches!(
            ch,
            ',' | '.' | '、' | '。' | '·' | '．' | '；' | ';' | '：' | ':'
        ) {
            continue;
        }
        out.push(ch);
        prev_space = false;
    }
    out.trim().to_string()
}

/// 把艺人名归一化并排序，消除「A、B」与「B、A」的差异。
fn normalized_artist_key(artists: &[Artist]) -> String {
    let mut names: Vec<String> = artists.iter().map(|a| normalize(&a.name)).collect();
    names.retain(|n| !n.is_empty());
    names.sort();
    names.join("\u{1}")
}

/// 计算一首曲目的匹配键。标题为空则退化为空串（调用方据此拒绝入库或单独成行）。
pub fn match_key(title: &str, artists: &[Artist]) -> String {
    let t = normalize(title);
    if t.is_empty() {
        return String::new();
    }
    // 用不可能出现在歌名里的分隔符拼接，避免歧义碰撞。
    format!("{t}\u{0}{}", normalized_artist_key(artists))
}

/// 由平台 `Track` 生成 recording 的展示艺人名（原始名，按传入顺序，仅去空）。
fn display_artists(artists: &[Artist]) -> Vec<String> {
    artists
        .iter()
        .map(|a| a.name.trim().to_string())
        .filter(|n| !n.is_empty())
        .collect()
}

impl Recording {
    /// 从一条平台曲目派生新录音的展示字段。`id` 由入库后回填。
    pub fn from_track(track: &Track, now: &str) -> Recording {
        Recording {
            id: 0,
            title: track.title.trim().to_string(),
            artists: display_artists(&track.artists),
            album: track
                .album
                .as_ref()
                .map(|a: &Album| a.title.trim().to_string())
                .filter(|s| !s.is_empty()),
            cover_url: track.cover_url.clone(),
            duration_seconds: track.duration_seconds,
            version: track.version.clone(),
            created_at: now.to_string(),
        }
    }
}

/// 判断新来的 track 能否并入已有录音：匹配键相等且版本不互斥。
///
/// 时长差只作提示、不否决合并——同一首歌不同平台码率/淡入淡出会让秒数略有出入。
pub fn can_merge(
    track: &Track,
    recording_key: &str,
    existing_version: Option<&TrackVersion>,
) -> bool {
    if recording_key.is_empty() || match_key(&track.title, &track.artists) != recording_key {
        return false;
    }
    // 缺标记一律按「全 false 的默认版本」参与比较。否则一条未标 live 的录音
    // 会把现场版也吸进来——正是用户要求「现场版与录音室版不该合并」要避免的。
    let incoming = track.version.clone().unwrap_or_default();
    let existing = existing_version.cloned().unwrap_or_default();
    !existing.conflicts_with(&incoming)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mingsi_proto::types::Artist;

    fn artist(name: &str) -> Artist {
        Artist {
            id: None,
            name: name.into(),
            cover_url: None,
        }
    }

    #[test]
    fn normalize_collapses_case_space_and_punctuation() {
        assert_eq!(normalize("  Hello,   World！ "), "hello world！");
        assert_eq!(normalize("夜曲"), "夜曲");
        assert_eq!(normalize("A、B"), "ab");
    }

    #[test]
    fn artist_order_does_not_change_key() {
        let k1 = match_key("现场", &[artist("甲"), artist("乙")]);
        let k2 = match_key("现场", &[artist("乙"), artist("甲")]);
        assert_eq!(k1, k2);
    }

    #[test]
    fn title_case_and_spacing_share_key() {
        assert_eq!(
            match_key("Bohemian Rhapsody", &[artist("Queen")]),
            match_key("bohemian   rhapsody", &[artist("QUEEN")])
        );
    }

    #[test]
    fn empty_title_yields_empty_key() {
        assert_eq!(match_key("   ", &[artist("x")]), "");
    }

    #[test]
    fn merge_rejects_conflicting_version_markers() {
        let studio = Track {
            title: "Route".into(),
            artists: vec![artist("YT")],
            version: None,
            ..Default::default()
        };
        let key = match_key("Route", &[artist("YT")]);
        // 已有一行标了 live，新来的没标 → 互斥，不能并。
        let live = TrackVersion {
            live: Some(true),
            ..Default::default()
        };
        assert!(!can_merge(&studio, &key, Some(&live)));
        assert!(can_merge(&studio, &key, None));
        // 空键永不匹配。
        assert!(!can_merge(&studio, "", None));
    }
}
