//! 编排层的领域类型。

use std::fmt;

pub use mingsi_library::RecordingId;
use mingsi_library::{Recording, SourceRef};
use mingsi_lyrics::Lyrics;
use mingsi_proto::types::{Access, Track};

pub use mingsi_proto::types::PlaylistKind;

// ---------------------------------------------------------------------------
// 播放模式
// ---------------------------------------------------------------------------

/// 队列播放模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlayMode {
    /// 顺序播,到队尾停止。
    #[default]
    Sequential,
    /// 列表循环。
    ListLoop,
    /// 单曲循环。
    OneLoop,
    /// 随机(一轮内不重复,放完重新洗牌)。
    Shuffle,
}

// ---------------------------------------------------------------------------
// 队列条目
// ---------------------------------------------------------------------------

/// 队列里的一项:来自本地录音行的展示快照。真正取流时再回查来源。
#[derive(Debug, Clone)]
pub struct QueueEntry {
    pub recording_id: RecordingId,
    pub title: String,
    pub artists: Vec<String>,
    pub cover_url: Option<String>,
    pub duration_seconds: Option<f64>,
}

impl QueueEntry {
    pub fn from_recording(r: &Recording) -> QueueEntry {
        QueueEntry {
            recording_id: r.id,
            title: r.title.clone(),
            artists: r.artists.clone(),
            cover_url: r.cover_url.clone(),
            duration_seconds: r.duration_seconds,
        }
    }
}

/// 从曲库来源行重建一个平台 `Track`,供 [`PlayableSource::resolve`](crate::PlayableSource::resolve) 使用。
/// `resolve` 会按音源身份重写 `source`,这里填上即可。
pub(crate) fn track_from_source_ref(src: &SourceRef) -> Track {
    Track {
        source: src.source.clone(),
        id: src.platform_track_id.clone(),
        title: src.raw_title.clone(),
        artists: src.raw_artists.clone(),
        album: None,
        cover_url: src.cover_url.clone(),
        duration_seconds: src.duration_seconds,
        version: src.version.clone(),
    }
}

// ---------------------------------------------------------------------------
// 正在播放
// ---------------------------------------------------------------------------

/// 当前正在播放的曲目及其已解析信息。
///
/// 含签名 `url`,**只驻内存**,故手写 `Debug` 脱敏。歌词随曲目一起缓存,
/// 播放位置交给 [`crate::Lyrics`] 做时间轴查询。
#[derive(Clone, Default)]
pub struct NowPlaying {
    pub recording_id: RecordingId,
    /// 在队列中的下标。
    pub index: usize,
    pub source_id: String,
    pub platform_track_id: String,
    pub title: String,
    pub cover_url: Option<String>,
    pub url: String,
    pub quality: String,
    pub access: Access,
    pub duration_seconds: Option<f64>,
    pub lyrics: Option<Lyrics>,
}

impl fmt::Debug for NowPlaying {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NowPlaying")
            .field("recording_id", &self.recording_id)
            .field("index", &self.index)
            .field("source_id", &self.source_id)
            .field("platform_track_id", &self.platform_track_id)
            .field("title", &self.title)
            .field("url", &"<redacted>")
            .field("quality", &self.quality)
            .field("access", &self.access)
            .field("duration_seconds", &self.duration_seconds)
            .field(
                "has_lyrics",
                &self.lyrics.as_ref().is_some_and(|l| !l.is_empty()),
            )
            .finish()
    }
}

// ---------------------------------------------------------------------------
// 确定性洗牌
// ---------------------------------------------------------------------------

/// 一个极小的 splitmix64 发生器,用于随机播放模式。不引外部依赖;测试可设定种子复现。
pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        Rng(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// `[0, n)` 内均匀取值;n==0 返回 0(调用方保证非空)。
    pub(crate) fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            return 0;
        }
        (self.next_u64() % n as u64) as usize
    }

    /// Fisher–Yates 原地洗牌。
    pub(crate) fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = self.below(i + 1);
            items.swap(i, j);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shuffle_is_a_permutation() {
        let mut rng = Rng::new(42);
        let mut v: Vec<usize> = (0..10).collect();
        rng.shuffle(&mut v);
        let mut sorted = v.clone();
        sorted.sort_unstable();
        assert_eq!(
            sorted,
            (0..10).collect::<Vec<_>>(),
            "洗牌必须还是原来那批元素"
        );
    }

    #[test]
    fn same_seed_same_order() {
        let a: Vec<usize> = {
            let mut v: Vec<usize> = (0..8).collect();
            Rng::new(7).shuffle(&mut v);
            v
        };
        let b: Vec<usize> = {
            let mut v: Vec<usize> = (0..8).collect();
            Rng::new(7).shuffle(&mut v);
            v
        };
        assert_eq!(a, b);
    }

    #[test]
    fn below_stays_in_range() {
        let mut rng = Rng::new(123);
        for _ in 0..1000 {
            assert!(rng.below(5) < 5);
        }
        assert_eq!(rng.below(0), 0);
    }
}
