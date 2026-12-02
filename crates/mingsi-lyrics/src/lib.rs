//! 歌词内核(对齐统一 LyricLine 设计 §6.8)。
//!
//! 宿主不懂任何平台私有格式:TTML / `.hmrc` 等一律由**插件**解析成协议统一的
//! [`LyricLine`],宿主只在这个结构上做展示与同步。本 crate 就是宿主侧那套纯逻辑:
//!
//! - [`timing`] —— 按播放秒数找当前行 / 当前字(`words` 里是**绝对秒数**,不是行内偏移)。
//! - [`lrc`]   —— 通用 LRC 的解析与序列化(给插件和测试用的公共底座)。
//! - [`merge`] —— 把译文 / 罗马音按时间对齐挂到主词行上。
//!
//! 无外部依赖,纯计算,可离线单测。

pub mod lrc;
pub mod merge;
pub mod timing;

pub use lrc::{parse_lrc, to_lrc};
pub use merge::{MergeStats, attach_translation};
pub use timing::{Lyrics, active_line, active_word};
